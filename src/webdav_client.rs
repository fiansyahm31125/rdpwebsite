use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode, header};
use url::Url;

use crate::{
    ensure_rustls_provider,
    remote_files::{
        DownloadProgress, DownloadSink, MAX_FILE_DOWNLOAD_BYTES, RemoteFileEntry,
        read_reqwest_body_into_sink,
    },
    sftp_client::{join_posix_path, normalize_posix_path},
    xml_util::parse_xml,
};

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:displayname/>
    <D:resourcetype/>
    <D:getcontentlength/>
    <D:getlastmodified/>
  </D:prop>
</D:propfind>"#;

pub(crate) fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        let is_unreserved = byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn percent_decode_str(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn resolve_webdav_url(base_url: &Url, rel_path: &str, as_dir: bool) -> Result<Url> {
    let clean = normalize_posix_path(rel_path);
    let base_path = base_url.path().trim_end_matches('/');
    let mut full_path = base_path.to_string();

    for seg in clean.trim_start_matches('/').split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        full_path.push('/');
        full_path.push_str(&percent_encode_segment(seg));
    }

    if as_dir && !full_path.ends_with('/') {
        full_path.push('/');
    } else if full_path.is_empty() {
        full_path.push('/');
    }

    let mut target = base_url.clone();
    target.set_path(&full_path);
    target.set_query(None);
    target.set_fragment(None);
    Ok(target)
}

fn parse_webdav_date(raw: &str) -> (Option<String>, u64) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, 0);
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        let utc = dt.with_timezone(&Utc);
        let ms = utc.timestamp_millis().max(0) as u64;
        return (Some(utc.format("%Y-%m-%d %H:%M UTC").to_string()), ms);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let utc = dt.with_timezone(&Utc);
        let ms = utc.timestamp_millis().max(0) as u64;
        return (Some(utc.format("%Y-%m-%d %H:%M UTC").to_string()), ms);
    }
    (Some(trimmed.to_string()), 0)
}

pub(crate) fn parse_webdav_multistatus(
    xml: &str,
    base_url: &Url,
    current_dir: &str,
) -> Result<Vec<RemoteFileEntry>> {
    let doc = parse_xml(xml).context("Respons XML WebDAV tidak dapat dibaca.")?;
    let clean_dir = normalize_posix_path(current_dir);
    let base_prefix = base_url.path().trim_end_matches('/');

    let current_decoded_path = if clean_dir == "/" {
        String::new()
    } else {
        clean_dir.trim_start_matches('/').to_string()
    };

    let mut entries = Vec::new();
    for response in doc.children_named("response") {
        let Some(href_raw) = response.child_text("href") else {
            continue;
        };
        let href_path = if let Ok(abs) = Url::parse(href_raw.trim()) {
            abs.path().to_string()
        } else {
            href_raw
                .trim()
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .to_string()
        };
        let decoded_path = percent_decode_str(&href_path);
        let trimmed_decoded = decoded_path.trim_end_matches('/');

        let rel_decoded = if !base_prefix.is_empty() {
            let decoded_base = percent_decode_str(base_prefix);
            let base_trimmed = decoded_base.trim_end_matches('/');
            if trimmed_decoded == base_trimmed {
                ""
            } else if let Some(rest) = trimmed_decoded.strip_prefix(base_trimmed) {
                rest.trim_start_matches('/')
            } else {
                trimmed_decoded.trim_start_matches('/')
            }
        } else {
            trimmed_decoded.trim_start_matches('/')
        };

        // Skip the directory itself
        if rel_decoded == current_decoded_path {
            continue;
        }

        let Some(name) = rel_decoded
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
        else {
            continue;
        };

        let mut is_dir = href_raw.trim().ends_with('/');
        let mut size: u64 = 0;
        let mut modified: Option<String> = None;
        let mut modified_ms: u64 = 0;

        for propstat in response.children_named("propstat") {
            let status = propstat.child_text("status").unwrap_or("200");
            if !status.contains(" 200 ") && !status.starts_with("200") {
                continue;
            }
            if let Some(prop) = propstat.child("prop") {
                if prop
                    .child("resourcetype")
                    .and_then(|rt| rt.child("collection"))
                    .is_some()
                {
                    is_dir = true;
                }
                if let Some(len_txt) = prop.child_text("getcontentlength")
                    && let Ok(parsed) = len_txt.trim().parse::<u64>()
                {
                    size = parsed;
                }
                if let Some(mod_txt) = prop.child_text("getlastmodified") {
                    let (label, ms) = parse_webdav_date(mod_txt);
                    modified = label;
                    modified_ms = ms;
                }
            }
        }

        entries.push(RemoteFileEntry {
            name: name.to_string(),
            path: join_posix_path(&clean_dir, name),
            is_dir,
            size: if is_dir { 0 } else { size },
            modified,
            modified_ms,
            permissions: None,
        });
    }

    Ok(entries)
}

pub(crate) struct WebDavSession {
    client: reqwest::Client,
    base_url: Url,
    auth_header: Option<String>,
    pub(crate) root_path: String,
}

impl WebDavSession {
    pub(crate) async fn connect(
        raw_url: &str,
        username: &str,
        password: &str,
        insecure_tls: bool,
    ) -> Result<Self> {
        ensure_rustls_provider();
        let trimmed_url = raw_url.trim();
        let mut parsed = Url::parse(trimmed_url)
            .context("URL WebDAV tidak valid. Gunakan format https://host/dav/")?;
        ensure!(
            matches!(parsed.scheme(), "http" | "https"),
            "URL WebDAV harus menggunakan http:// atau https://."
        );
        if parsed.path().is_empty() {
            parsed.set_path("/");
        }
        parsed.set_query(None);
        parsed.set_fragment(None);

        let client = crate::tls_util::build_reqwest_client(
            insecure_tls,
            Duration::from_secs(15),
            Duration::from_secs(120),
        )?;

        let auth_header = if !username.trim().is_empty() || !password.is_empty() {
            let token = BASE64.encode(format!("{}:{}", username.trim(), password));
            Some(format!("Basic {token}"))
        } else {
            None
        };

        let session = Self {
            client,
            base_url: parsed,
            auth_header,
            root_path: "/".to_string(),
        };
        let _ = session.list("/").await?;
        Ok(session)
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(auth) = &self.auth_header {
            req.header(header::AUTHORIZATION, auth)
        } else {
            req
        }
    }

    fn map_http_error(status: StatusCode, action: &str) -> anyhow::Error {
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                anyhow::anyhow!("Autentikasi WebDAV ditolak (HTTP {}). Periksa username/password.", status.as_u16())
            }
            StatusCode::NOT_FOUND => {
                anyhow::anyhow!("Path WebDAV tidak ditemukan (404).")
            }
            StatusCode::CONFLICT => {
                anyhow::anyhow!("Konflik WebDAV saat {action} (folder induk belum ada atau tujuan bentrok).")
            }
            StatusCode::PRECONDITION_FAILED => {
                anyhow::anyhow!("Tujuan sudah ada saat {action}.")
            }
            other => anyhow::anyhow!("Server WebDAV mengembalikan HTTP {} saat {action}.", other.as_u16()),
        }
    }

    pub(crate) async fn list(&self, path: &str) -> Result<(String, Vec<RemoteFileEntry>)> {
        let dir = normalize_posix_path(path);
        let url = resolve_webdav_url(&self.base_url, &dir, true)?;
        let method = Method::from_bytes(b"PROPFIND")?;
        let req = self
            .apply_auth(self.client.request(method, url))
            .header("Depth", "1")
            .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
            .body(PROPFIND_BODY);

        let resp = req
            .send()
            .await
            .context("Gagal menghubungi server WebDAV. Periksa URL dan koneksi.")?;
        let status = resp.status();
        if status != StatusCode::MULTI_STATUS && !status.is_success() {
            return Err(Self::map_http_error(status, "membaca folder"));
        }
        let xml = resp
            .text()
            .await
            .context("Gagal membaca respons daftar WebDAV.")?;
        let entries = parse_webdav_multistatus(&xml, &self.base_url, &dir)?;
        Ok((dir, entries))
    }

    pub(crate) async fn download_into_sink(
        &self,
        path: &str,
        offset: u64,
        progress: Option<&DownloadProgress>,
        sink: &mut DownloadSink,
    ) -> Result<()> {
        let url = resolve_webdav_url(&self.base_url, path, false)?;
        let mut attempt_offset = offset;
        for attempt in 0..2 {
            let mut req = self.apply_auth(self.client.get(url.clone()));
            if attempt_offset > 0 {
                req = req.header(header::RANGE, format!("bytes={attempt_offset}-"));
            }
            let resp = req.send().await.context("Gagal mengunduh file WebDAV.")?;
            if attempt == 0 && attempt_offset > 0 && resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                sink.reset_to_zero().await?;
                if let Some(p) = progress {
                    p.set_loaded(0);
                }
                attempt_offset = 0;
                continue;
            }
            if !resp.status().is_success() {
                return Err(Self::map_http_error(resp.status(), "mengunduh file"));
            }
            if attempt_offset > 0 && resp.status() == StatusCode::OK {
                sink.reset_to_zero().await?;
                if let Some(p) = progress {
                    p.set_loaded(0);
                }
            }
            return read_reqwest_body_into_sink(
                resp,
                MAX_FILE_DOWNLOAD_BYTES,
                progress,
                sink,
                "Gagal membaca data file WebDAV.",
            )
            .await;
        }
        anyhow::bail!("Gagal melanjutkan unduhan WebDAV.");
    }

    pub(crate) async fn upload_with_progress(
        &self,
        dir: &str,
        file_name: &str,
        data: &[u8],
        progress: Option<&DownloadProgress>,
    ) -> Result<String> {
        let full_path = join_posix_path(&normalize_posix_path(dir), file_name);
        let url = resolve_webdav_url(&self.base_url, &full_path, false)?;
        let resp = self
            .apply_auth(self.client.put(url))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(data.to_vec())
            .send()
            .await
            .context("Gagal mengunggah file ke WebDAV.")?;
        if !resp.status().is_success() {
            return Err(Self::map_http_error(resp.status(), "mengunggah file"));
        }
        if let Some(p) = progress {
            p.set_loaded(data.len() as u64);
        }
        Ok(full_path)
    }

    pub(crate) async fn mkdir(&self, path: &str) -> Result<()> {
        let url = resolve_webdav_url(&self.base_url, path, true)?;
        let method = Method::from_bytes(b"MKCOL")?;
        let resp = self
            .apply_auth(self.client.request(method, url))
            .send()
            .await
            .context("Gagal membuat folder WebDAV.")?;
        if !resp.status().is_success() {
            return Err(Self::map_http_error(resp.status(), "membuat folder"));
        }
        Ok(())
    }

    pub(crate) async fn rename(&self, from: &str, to: &str, is_dir: bool) -> Result<()> {
        let src_url = resolve_webdav_url(&self.base_url, from, is_dir)?;
        let dst_url = resolve_webdav_url(&self.base_url, to, is_dir)?;
        let method = Method::from_bytes(b"MOVE")?;
        let resp = self
            .apply_auth(self.client.request(method, src_url))
            .header("Destination", dst_url.as_str())
            .header("Overwrite", "F")
            .send()
            .await
            .context("Gagal mengganti nama item WebDAV.")?;
        if !resp.status().is_success() {
            return Err(Self::map_http_error(resp.status(), "mengubah nama"));
        }
        Ok(())
    }

    pub(crate) async fn delete(&self, path: &str, is_dir: bool) -> Result<()> {
        let url = resolve_webdav_url(&self.base_url, path, is_dir)?;
        let resp = self
            .apply_auth(self.client.delete(url))
            .send()
            .await
            .context("Gagal menghapus item WebDAV.")?;
        if !resp.status().is_success() {
            return Err(Self::map_http_error(resp.status(), "menghapus item"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{parse_webdav_multistatus, resolve_webdav_url};

    #[test]
    fn resolves_webdav_urls_without_traversal() {
        let base = Url::parse("https://cloud.example.com/remote.php/dav/files/alice/").unwrap();
        let u1 = resolve_webdav_url(&base, "/docs/my report.pdf", false).unwrap();
        assert_eq!(
            u1.as_str(),
            "https://cloud.example.com/remote.php/dav/files/alice/docs/my%20report.pdf"
        );
        let u2 = resolve_webdav_url(&base, "/../../../etc/passwd", false).unwrap();
        assert_eq!(
            u2.as_str(),
            "https://cloud.example.com/remote.php/dav/files/alice/etc/passwd"
        );
        let dir = resolve_webdav_url(&base, "/backups", true).unwrap();
        assert_eq!(
            dir.as_str(),
            "https://cloud.example.com/remote.php/dav/files/alice/backups/"
        );
    }

    #[test]
    fn parses_multistatus_and_skips_current_directory() {
        let base = Url::parse("https://dav.example.com/dav/").unwrap();
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/dav/projects/</D:href>
            <D:propstat>
              <D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/projects/sub%20folder/</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype><D:collection/></D:resourcetype>
                <D:getlastmodified>Tue, 08 Dec 2026 09:00:00 GMT</D:getlastmodified>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/projects/spec%20v1.pdf</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype/>
                <D:getcontentlength>20480</D:getcontentlength>
                <D:getlastmodified>2026-12-08T10:00:00Z</D:getlastmodified>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let entries = parse_webdav_multistatus(xml, &base, "/projects").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "sub folder");
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].path, "/projects/sub folder");
        assert_eq!(entries[1].name, "spec v1.pdf");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 20480);
        assert!(entries[1].modified_ms > 0);
    }
}
