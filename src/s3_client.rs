use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode, header};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    ensure_rustls_provider,
    remote_files::{
        DownloadProgress, DownloadSink, MAX_FILE_DOWNLOAD_BYTES, RemoteFileEntry,
        read_reqwest_body_into_sink,
    },
    xml_util::parse_xml,
};

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        k_pad[..32].copy_from_slice(&hashed);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let is_unreserved = byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved || (!encode_slash && *byte == b'/') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn normalize_s3_prefix(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    let mut stack: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop();
        } else {
            stack.push(seg);
        }
    }
    if stack.is_empty() {
        String::new()
    } else {
        format!("{}/", stack.join("/"))
    }
}

pub(crate) fn normalize_s3_key(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    let mut stack: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop();
        } else {
            stack.push(seg);
        }
    }
    stack.join("/")
}

fn host_header_value(url: &Url) -> Result<String> {
    let host = url.host_str().context("Host URL S3 tidak valid.")?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn build_s3_endpoint_url(
    bucket: &str,
    region: &str,
    endpoint: &str,
    path_style: bool,
    key_or_empty: &str,
) -> Result<(Url, String)> {
    let encoded_key = aws_uri_encode(key_or_empty.trim_start_matches('/'), false);
    if endpoint.trim().is_empty() {
        let clean_region = if region.trim().is_empty() {
            "us-east-1"
        } else {
            region.trim()
        };
        if path_style {
            let mut url = Url::parse(&format!("https://s3.{clean_region}.amazonaws.com/"))?;
            let path = if encoded_key.is_empty() {
                format!("/{bucket}")
            } else {
                format!("/{bucket}/{encoded_key}")
            };
            url.set_path(&path);
            let canonical_uri = path;
            Ok((url, canonical_uri))
        } else {
            let mut url = Url::parse(&format!("https://{bucket}.s3.{clean_region}.amazonaws.com/"))?;
            let path = if encoded_key.is_empty() {
                "/".to_string()
            } else {
                format!("/{encoded_key}")
            };
            url.set_path(&path);
            Ok((url, path))
        }
    } else {
        let mut base = Url::parse(endpoint.trim()).context("URL endpoint S3 tidak valid.")?;
        ensure!(
            matches!(base.scheme(), "http" | "https"),
            "Endpoint S3 harus menggunakan http:// atau https://."
        );
        let base_path = base.path().trim_end_matches('/').to_string();
        if path_style {
            let path = if encoded_key.is_empty() {
                format!("{base_path}/{bucket}")
            } else {
                format!("{base_path}/{bucket}/{encoded_key}")
            };
            base.set_path(&path);
            Ok((base, path))
        } else {
            let orig_host = base.host_str().context("Host endpoint S3 tidak valid.")?.to_string();
            base.set_host(Some(&format!("{bucket}.{orig_host}")))?;
            let path = if encoded_key.is_empty() {
                if base_path.is_empty() {
                    "/".to_string()
                } else {
                    format!("{base_path}/")
                }
            } else {
                format!("{base_path}/{encoded_key}")
            };
            base.set_path(&path);
            Ok((base, path))
        }
    }
}

struct SignedHeadersOutput {
    amz_date: String,
    payload_hash: String,
    authorization: String,
    full_url: String,
}

#[allow(clippy::too_many_arguments)]
fn sign_s3_request_at(
    method: &str,
    base_url: &Url,
    canonical_uri: &str,
    query_params: &[(&str, &str)],
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    access_key: &str,
    secret_key: &str,
    session_token: &str,
    region: &str,
    now: DateTime<Utc>,
) -> Result<SignedHeadersOutput> {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let payload_hash = sha256_hex(payload);
    let host = host_header_value(base_url)?;

    let mut encoded_query: Vec<(String, String)> = query_params
        .iter()
        .map(|(k, v)| (aws_uri_encode(k, true), aws_uri_encode(v, true)))
        .collect();
    encoded_query.sort();
    let canonical_query = encoded_query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let mut hdrs: Vec<(String, String)> = vec![
        ("host".to_string(), host),
        ("x-amz-content-sha256".to_string(), payload_hash.clone()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if !session_token.trim().is_empty() {
        hdrs.push(("x-amz-security-token".to_string(), session_token.trim().to_string()));
    }
    for (k, v) in extra_headers {
        hdrs.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    hdrs.sort_by(|a, b| a.0.cmp(&b.0));

    let canonical_headers = hdrs
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let signed_headers = hdrs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method,
        if canonical_uri.is_empty() { "/" } else { canonical_uri },
        canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let clean_region = if region.trim().is_empty() {
        "us-east-1"
    } else {
        region.trim()
    };
    let scope = format!("{date_stamp}/{clean_region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_secret = format!("AWS4{secret_key}");
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, clean_region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    let mut final_url = base_url.clone();
    if canonical_query.is_empty() {
        final_url.set_query(None);
    } else {
        final_url.set_query(Some(&canonical_query));
    }

    Ok(SignedHeadersOutput {
        amz_date,
        payload_hash,
        authorization,
        full_url: final_url.to_string(),
    })
}

fn parse_iso_date(raw: &str) -> (Option<String>, u64) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, 0);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let utc = dt.with_timezone(&Utc);
        let ms = utc.timestamp_millis().max(0) as u64;
        return (Some(utc.format("%Y-%m-%d %H:%M UTC").to_string()), ms);
    }
    (Some(trimmed.to_string()), 0)
}

pub(crate) fn parse_s3_list_objects_v2(
    xml: &str,
    prefix: &str,
) -> Result<(Vec<RemoteFileEntry>, bool)> {
    let doc = parse_xml(xml).context("Respons XML ListObjectsV2 S3 tidak dapat dibaca.")?;
    let truncated = doc
        .child_text("IsTruncated")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let normalized_prefix = normalize_s3_prefix(prefix);

    let mut entries = Vec::new();

    for cp in doc.children_named("CommonPrefixes") {
        let Some(sub_prefix) = cp.child_text("Prefix") else {
            continue;
        };
        let rel = sub_prefix
            .strip_prefix(&normalized_prefix)
            .unwrap_or(sub_prefix)
            .trim_end_matches('/');
        if rel.is_empty() {
            continue;
        }
        entries.push(RemoteFileEntry {
            name: rel.to_string(),
            path: normalize_s3_prefix(sub_prefix),
            is_dir: true,
            size: 0,
            modified: None,
            modified_ms: 0,
            permissions: None,
        });
    }

    for item in doc.children_named("Contents") {
        let Some(key) = item.child_text("Key") else {
            continue;
        };
        if key == normalized_prefix {
            continue;
        }
        let rel = key
            .strip_prefix(&normalized_prefix)
            .unwrap_or(key);
        if rel.is_empty() {
            continue;
        }
        // If object key ends with '/', represent as folder unless already present
        if rel.ends_with('/') {
            let folder_name = rel.trim_end_matches('/');
            if !entries.iter().any(|e| e.is_dir && e.name == folder_name) {
                entries.push(RemoteFileEntry {
                    name: folder_name.to_string(),
                    path: normalize_s3_prefix(key),
                    is_dir: true,
                    size: 0,
                    modified: None,
                    modified_ms: 0,
                    permissions: None,
                });
            }
            continue;
        }
        let size = item
            .child_text("Size")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let (modified, modified_ms) = item
            .child_text("LastModified")
            .map(parse_iso_date)
            .unwrap_or((None, 0));
        entries.push(RemoteFileEntry {
            name: rel.to_string(),
            path: key.to_string(),
            is_dir: false,
            size,
            modified,
            modified_ms,
            permissions: None,
        });
    }

    Ok((entries, truncated))
}

pub(crate) fn parse_s3_error(body: &str, status_code: u16) -> String {
    if let Ok(doc) = parse_xml(body) {
        let code = doc.child_text("Code").unwrap_or("").trim();
        let msg = doc.child_text("Message").unwrap_or("").trim();
        let friendly = match code {
            "InvalidAccessKeyId" => "Access Key ID S3 tidak valid.",
            "SignatureDoesNotMatch" => "Secret Access Key atau Region S3 tidak cocok.",
            "AccessDenied" => "Akses ke bucket/objek S3 ditolak (AccessDenied).",
            "NoSuchBucket" => "Bucket S3 tidak ditemukan.",
            "NoSuchKey" => "Objek S3 tidak ditemukan.",
            _ => "",
        };
        if !friendly.is_empty() {
            return if msg.is_empty() {
                friendly.to_string()
            } else {
                format!("{friendly} ({msg})")
            };
        }
        if !code.is_empty() || !msg.is_empty() {
            return format!("S3 Error ({code}): {msg}");
        }
    }
    format!("Server S3 mengembalikan HTTP {status_code}.")
}

pub(crate) struct S3Session {
    client: reqwest::Client,
    bucket: String,
    region: String,
    endpoint: String,
    access_key: String,
    secret_key: String,
    session_token: String,
    path_style: bool,
    pub(crate) root_path: String,
}

impl S3Session {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn connect(
        bucket: String,
        region: String,
        endpoint: String,
        access_key: String,
        secret_key: String,
        session_token: String,
        path_style: bool,
        insecure_tls: bool,
        initial_prefix: &str,
    ) -> Result<Self> {
        ensure_rustls_provider();
        let bucket = bucket.trim().to_string();
        ensure!(!bucket.is_empty(), "Nama bucket S3 wajib diisi.");
        ensure!(
            !access_key.trim().is_empty() && !secret_key.is_empty(),
            "Access Key ID dan Secret Access Key S3 wajib diisi."
        );
        let region = if region.trim().is_empty() {
            "us-east-1".to_string()
        } else {
            region.trim().to_string()
        };
        let endpoint = endpoint.trim().to_string();
        // Force path-style when custom endpoint has no host prefixing or when bucket contains dots with HTTPS
        let effective_path_style = path_style || bucket.contains('.');

        let client = crate::tls_util::build_reqwest_client(
            insecure_tls,
            Duration::from_secs(15),
            Duration::from_secs(120),
        )?;

        let root_path = normalize_s3_prefix(initial_prefix);
        let session = Self {
            client,
            bucket,
            region,
            endpoint,
            access_key: access_key.trim().to_string(),
            secret_key,
            session_token: session_token.trim().to_string(),
            path_style: effective_path_style,
            root_path: root_path.clone(),
        };

        let _ = session.list_with_limit(&root_path, 1).await?;
        Ok(session)
    }

    async fn send_signed(
        &self,
        method: Method,
        object_key: &str,
        query_params: &[(&str, &str)],
        extra_headers: &[(&str, &str)],
        payload: Vec<u8>,
    ) -> Result<reqwest::Response> {
        let (url, canonical_uri) = build_s3_endpoint_url(
            &self.bucket,
            &self.region,
            &self.endpoint,
            self.path_style,
            object_key,
        )?;
        let signed = sign_s3_request_at(
            method.as_str(),
            &url,
            &canonical_uri,
            query_params,
            extra_headers,
            &payload,
            &self.access_key,
            &self.secret_key,
            &self.session_token,
            &self.region,
            Utc::now(),
        )?;

        let mut builder = self
            .client
            .request(method, &signed.full_url)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.payload_hash)
            .header(header::AUTHORIZATION, &signed.authorization);
        if !self.session_token.is_empty() {
            builder = builder.header("x-amz-security-token", &self.session_token);
        }
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        builder = builder.body(payload);

        builder
            .send()
            .await
            .context("Gagal menghubungi endpoint Amazon S3.")
    }

    async fn list_with_limit(
        &self,
        prefix: &str,
        max_keys: usize,
    ) -> Result<(String, Vec<RemoteFileEntry>, bool)> {
        let clean_prefix = normalize_s3_prefix(prefix);
        let max_str = max_keys.to_string();
        let mut params = vec![
            ("delimiter", "/"),
            ("list-type", "2"),
            ("max-keys", max_str.as_str()),
        ];
        if !clean_prefix.is_empty() {
            params.push(("prefix", clean_prefix.as_str()));
        }
        let resp = self
            .send_signed(Method::GET, "", &params, &[], Vec::new())
            .await?;
        let status = resp.status();
        let body = resp.text().await.context("Gagal membaca respons S3.")?;
        if !status.is_success() {
            bail!("{}", parse_s3_error(&body, status.as_u16()));
        }
        let (entries, truncated) = parse_s3_list_objects_v2(&body, &clean_prefix)?;
        Ok((clean_prefix, entries, truncated))
    }

    pub(crate) async fn list(&self, prefix: &str) -> Result<(String, Vec<RemoteFileEntry>, bool)> {
        self.list_with_limit(prefix, 1000).await
    }

    async fn list_flat_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let clean_prefix = normalize_s3_prefix(prefix);
        let mut params = vec![("list-type", "2"), ("max-keys", "1000")];
        if !clean_prefix.is_empty() {
            params.push(("prefix", clean_prefix.as_str()));
        }
        let resp = self
            .send_signed(Method::GET, "", &params, &[], Vec::new())
            .await?;
        let status = resp.status();
        let body = resp.text().await.context("Gagal membaca daftar kunci S3.")?;
        if !status.is_success() {
            bail!("{}", parse_s3_error(&body, status.as_u16()));
        }
        let doc = parse_xml(&body)?;
        let mut keys = Vec::new();
        for item in doc.children_named("Contents") {
            if let Some(k) = item.child_text("Key") {
                keys.push(k.to_string());
            }
        }
        Ok(keys)
    }

    pub(crate) async fn download_into_sink(
        &self,
        key: &str,
        offset: u64,
        progress: Option<&DownloadProgress>,
        sink: &mut DownloadSink,
    ) -> Result<()> {
        let clean_key = normalize_s3_key(key);
        ensure!(!clean_key.is_empty(), "Key objek S3 tidak boleh kosong.");
        let mut attempt_offset = offset;
        for attempt in 0..2 {
            let range_val = (attempt_offset > 0).then(|| format!("bytes={attempt_offset}-"));
            let extra_headers: Vec<(&str, &str)> = match &range_val {
                Some(v) => vec![("range", v.as_str())],
                None => Vec::new(),
            };
            let resp = self
                .send_signed(Method::GET, &clean_key, &[], &extra_headers, Vec::new())
                .await?;
            let status = resp.status();
            if attempt == 0 && attempt_offset > 0 && status == StatusCode::RANGE_NOT_SATISFIABLE {
                sink.reset_to_zero().await?;
                if let Some(p) = progress {
                    p.set_loaded(0);
                }
                attempt_offset = 0;
                continue;
            }
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                bail!("{}", parse_s3_error(&text, status.as_u16()));
            }
            if attempt_offset > 0 && status == StatusCode::OK {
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
                "Gagal mengunduh objek S3.",
            )
            .await;
        }
        anyhow::bail!("Gagal melanjutkan unduhan S3.");
    }

    pub(crate) async fn upload_with_progress(
        &self,
        prefix: &str,
        file_name: &str,
        data: &[u8],
        progress: Option<&DownloadProgress>,
    ) -> Result<String> {
        let clean_prefix = normalize_s3_prefix(prefix);
        let full_key = format!("{clean_prefix}{}", file_name.trim_matches('/'));
        let resp = self
            .send_signed(Method::PUT, &full_key, &[], &[], data.to_vec())
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("{}", parse_s3_error(&text, status.as_u16()));
        }
        if let Some(p) = progress {
            p.set_loaded(data.len() as u64);
        }
        Ok(full_key)
    }

    pub(crate) async fn mkdir(&self, path: &str) -> Result<()> {
        let folder_key = normalize_s3_prefix(path);
        ensure!(!folder_key.is_empty(), "Nama folder S3 tidak boleh kosong.");
        let resp = self
            .send_signed(Method::PUT, &folder_key, &[], &[], Vec::new())
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("{}", parse_s3_error(&text, status.as_u16()));
        }
        Ok(())
    }

    async fn copy_single_object(&self, from_key: &str, to_key: &str) -> Result<()> {
        let encoded_source = format!("/{}/{}", self.bucket, aws_uri_encode(from_key, false));
        let resp = self
            .send_signed(
                Method::PUT,
                to_key,
                &[],
                &[("x-amz-copy-source", &encoded_source)],
                Vec::new(),
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("{}", parse_s3_error(&text, status.as_u16()));
        }
        Ok(())
    }

    async fn delete_single_object(&self, key: &str) -> Result<()> {
        let resp = self
            .send_signed(Method::DELETE, key, &[], &[], Vec::new())
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("{}", parse_s3_error(&text, status.as_u16()));
        }
        Ok(())
    }

    pub(crate) async fn rename(&self, from: &str, to: &str, is_dir: bool) -> Result<()> {
        if !is_dir {
            let from_key = normalize_s3_key(from);
            let to_key = normalize_s3_key(to);
            self.copy_single_object(&from_key, &to_key).await?;
            self.delete_single_object(&from_key).await?;
            return Ok(());
        }

        let from_prefix = normalize_s3_prefix(from);
        let to_prefix = normalize_s3_prefix(to);
        ensure!(
            !from_prefix.is_empty() && !to_prefix.is_empty(),
            "Path folder S3 tidak valid."
        );
        let keys = self.list_flat_keys(&from_prefix).await?;
        if keys.is_empty() {
            // Virtual folder without marker key: just create target folder marker
            return self.mkdir(&to_prefix).await;
        }
        for key in &keys {
            let rel = key.strip_prefix(&from_prefix).unwrap_or("");
            let dst_key = format!("{to_prefix}{rel}");
            self.copy_single_object(key, &dst_key).await?;
        }
        for key in &keys {
            self.delete_single_object(key).await?;
        }
        Ok(())
    }

    pub(crate) async fn delete(&self, path: &str, is_dir: bool) -> Result<()> {
        if !is_dir {
            let key = normalize_s3_key(path);
            return self.delete_single_object(&key).await;
        }
        let prefix = normalize_s3_prefix(path);
        ensure!(!prefix.is_empty(), "Path folder S3 tidak valid.");
        let keys = self.list_flat_keys(&prefix).await?;
        for key in &keys {
            self.delete_single_object(key).await?;
        }
        let _ = self.delete_single_object(&prefix).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use url::Url;

    use super::{
        build_s3_endpoint_url, normalize_s3_key, normalize_s3_prefix, parse_s3_error,
        parse_s3_list_objects_v2, sign_s3_request_at,
    };

    #[test]
    fn matches_aws_sigv4_reference_test_vector() {
        // Official AWS SigV4 GetObject Example:
        // GET https://examplebucket.s3.amazonaws.com/test.txt
        // Date: Fri, 24 May 2013 00:00:00 GMT
        // Payload: empty
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap();
        let now = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let signed = sign_s3_request_at(
            "GET",
            &url,
            "/test.txt",
            &[],
            &[("Range", "bytes=0-9")],
            b"",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "",
            "us-east-1",
            now,
        )
        .unwrap();

        assert_eq!(signed.amz_date, "20130524T000000Z");
        assert_eq!(
            signed.payload_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn builds_aws_and_custom_s3_endpoints() {
        let (u1, uri1) = build_s3_endpoint_url("my-bucket", "ap-southeast-1", "", false, "a/b c.txt").unwrap();
        assert_eq!(u1.as_str(), "https://my-bucket.s3.ap-southeast-1.amazonaws.com/a/b%20c.txt");
        assert_eq!(uri1, "/a/b%20c.txt");

        let (u2, uri2) =
            build_s3_endpoint_url("assets", "auto", "http://127.0.0.1:9000", true, "dir/f.bin").unwrap();
        assert_eq!(u2.as_str(), "http://127.0.0.1:9000/assets/dir/f.bin");
        assert_eq!(uri2, "/assets/dir/f.bin");

        assert_eq!(normalize_s3_prefix("/a/b/../c/"), "a/c/");
        assert_eq!(normalize_s3_prefix("/"), "");
        assert_eq!(normalize_s3_key("/a/../b.txt"), "b.txt");
    }

    #[test]
    fn parses_s3_list_objects_v2_and_errors() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
          <Name>demo</Name>
          <Prefix>logs/</Prefix>
          <IsTruncated>true</IsTruncated>
          <CommonPrefixes><Prefix>logs/2026/</Prefix></CommonPrefixes>
          <Contents>
            <Key>logs/</Key>
            <Size>0</Size>
          </Contents>
          <Contents>
            <Key>logs/app.log</Key>
            <LastModified>2026-12-09T04:15:30.000Z</LastModified>
            <Size>5120</Size>
          </Contents>
        </ListBucketResult>"#;

        let (entries, truncated) = parse_s3_list_objects_v2(xml, "logs/").unwrap();
        assert!(truncated);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].name, "2026");
        assert_eq!(entries[0].path, "logs/2026/");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].name, "app.log");
        assert_eq!(entries[1].size, 5120);
        assert!(entries[1].modified_ms > 0);

        let err_xml = "<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>";
        let msg = parse_s3_error(err_xml, 404);
        assert!(msg.contains("Bucket S3 tidak ditemukan"));
    }
}
