use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlNode {
    pub name: String,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    pub fn child(&self, local_name: &str) -> Option<&XmlNode> {
        self.children
            .iter()
            .find(|node| node.name.eq_ignore_ascii_case(local_name))
    }

    pub fn children_named<'a>(&'a self, local_name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children
            .iter()
            .filter(move |node| node.name.eq_ignore_ascii_case(local_name))
    }

    #[cfg(test)]
    pub fn descendant(&self, local_name: &str) -> Option<&XmlNode> {
        if self.name.eq_ignore_ascii_case(local_name) {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.descendant(local_name) {
                return Some(found);
            }
        }
        None
    }

    pub fn child_text(&self, local_name: &str) -> Option<&str> {
        self.child(local_name).map(|node| node.text.as_str())
    }
}

fn strip_namespace(raw: &str) -> &str {
    match raw.rsplit_once(':') {
        Some((_, local)) if !local.is_empty() => local,
        _ => raw,
    }
}

pub fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            if let Some(ch) = decode_entity(entity) {
                out.push(ch);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn parse_xml(input: &str) -> Result<XmlNode> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    while pos < bytes.len() {
        if bytes[pos] != b'<' {
            let next_lt = input[pos..]
                .find('<')
                .map(|off| pos + off)
                .unwrap_or(bytes.len());
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&decode_xml_entities(&input[pos..next_lt]));
            }
            pos = next_lt;
            continue;
        }

        if input[pos..].starts_with("<!--") {
            let Some(end_off) = input[pos + 4..].find("-->") else {
                bail!("Komentar XML tidak ditutup dengan benar.");
            };
            pos = pos + 4 + end_off + 3;
            continue;
        }

        if input[pos..].starts_with("<![CDATA[") {
            let Some(end_off) = input[pos + 9..].find("]]>") else {
                bail!("Bagian CDATA XML tidak ditutup dengan benar.");
            };
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&input[pos + 9..pos + 9 + end_off]);
            }
            pos = pos + 9 + end_off + 3;
            continue;
        }

        if input[pos..].starts_with("<?") {
            let Some(end_off) = input[pos + 2..].find("?>") else {
                bail!("Deklarasi XML tidak valid.");
            };
            pos = pos + 2 + end_off + 2;
            continue;
        }

        if input[pos..].starts_with("<!") {
            let Some(end_idx) = find_tag_end(bytes, pos + 2) else {
                bail!("Deklarasi DOCTYPE/markup XML tidak ditutup.");
            };
            pos = end_idx + 1;
            continue;
        }

        let Some(end_idx) = find_tag_end(bytes, pos + 1) else {
            bail!("Tag XML tidak ditutup.");
        };
        let raw_tag = input[pos + 1..end_idx].trim();
        pos = end_idx + 1;

        if raw_tag.is_empty() {
            continue;
        }

        if let Some(closing) = raw_tag.strip_prefix('/') {
            let closing_name = strip_namespace(closing.trim());
            let Some(popped) = stack.pop() else {
                continue;
            };
            if !popped.name.eq_ignore_ascii_case(closing_name) {
                bail!(
                    "Tag penutup XML </{closing_name}> tidak cocok dengan <{}>.",
                    popped.name
                );
            }
            if let Some(parent) = stack.last_mut() {
                parent.children.push(popped);
            } else if root.is_none() {
                root = Some(popped);
            }
            continue;
        }

        let self_closing = raw_tag.ends_with('/');
        let tag_body = raw_tag.strip_suffix('/').unwrap_or(raw_tag).trim();
        let name_token = tag_body
            .split(|ch: char| ch.is_ascii_whitespace())
            .next()
            .unwrap_or("");
        if name_token.is_empty() {
            continue;
        }
        let local_name = strip_namespace(name_token).to_string();
        let node = XmlNode {
            name: local_name,
            text: String::new(),
            children: Vec::new(),
        };

        if self_closing {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(node);
            } else if root.is_none() {
                root = Some(node);
            }
        } else {
            stack.push(node);
        }
    }

    if !stack.is_empty() {
        bail!("Dokumen XML tidak lengkap (ada tag yang belum ditutup).");
    }
    root.ok_or_else(|| anyhow::anyhow!("Dokumen XML kosong."))
}

#[cfg(test)]
mod tests {
    use super::{decode_xml_entities, parse_xml};

    #[test]
    fn parses_webdav_namespaced_multistatus_and_self_closing() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <!-- webdav response -->
        <D:multistatus xmlns:D="DAV:" xmlns:oc="http://owncloud.org/ns">
          <D:response>
            <D:href>/remote.php/dav/files/alice/folder%201/</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype><D:collection/></D:resourcetype>
                <D:getlastmodified>Mon, 01 Dec 2026 10:00:00 GMT</D:getlastmodified>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/remote.php/dav/files/alice/a&amp;b.txt</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype/>
                <D:getcontentlength>42</D:getcontentlength>
              </D:prop>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let root = parse_xml(xml).unwrap();
        assert_eq!(root.name, "multistatus");
        let responses: Vec<_> = root.children_named("response").collect();
        assert_eq!(responses.len(), 2);
        assert_eq!(
            responses[0].child_text("href"),
            Some("/remote.php/dav/files/alice/folder%201/")
        );
        assert!(responses[0].descendant("collection").is_some());
        assert_eq!(
            responses[1].child_text("href"),
            Some("/remote.php/dav/files/alice/a&b.txt")
        );
        assert!(responses[1].descendant("collection").is_none());
        assert_eq!(
            responses[1].descendant("getcontentlength").map(|n| n.text.as_str()),
            Some("42")
        );
    }

    #[test]
    fn parses_s3_xml_with_cdata_quotes_and_numeric_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
          <Name attr="x>y">my-bucket</Name>
          <IsTruncated>false</IsTruncated>
          <Contents>
            <Key><![CDATA[dir/hello&#x20;world & more.txt]]></Key>
            <Size>1024</Size>
          </Contents>
          <CommonPrefixes>
            <Prefix>sub&#32;dir/</Prefix>
          </CommonPrefixes>
        </ListBucketResult>"#;

        let root = parse_xml(xml).unwrap();
        assert_eq!(root.child_text("Name"), Some("my-bucket"));
        assert_eq!(root.child_text("IsTruncated"), Some("false"));
        let contents = root.child("Contents").unwrap();
        assert_eq!(
            contents.child_text("Key"),
            Some("dir/hello&#x20;world & more.txt")
        );
        assert_eq!(contents.child_text("Size"), Some("1024"));
        assert_eq!(
            root.child("CommonPrefixes").unwrap().child_text("Prefix"),
            Some("sub dir/")
        );
        assert_eq!(
            decode_xml_entities("&lt;tag&gt; &quot;hi&quot; &apos;ok&apos; &#65;&#x42;"),
            "<tag> \"hi\" 'ok' AB"
        );
    }
}
