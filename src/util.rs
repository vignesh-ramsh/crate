use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::links::Disposition;

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn http_date(unix_secs: u64) -> String {
    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(unix_secs))
}

/// 256 bits from the OS CSPRNG, base64url without padding (43 chars).
pub fn random_token() -> String {
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn looks_like_token(s: &str) -> bool {
    s.len() == 43
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data.as_ref()))
}

/// RFC 5987 `attr-char` set: everything else is percent-encoded.
const ATTR_CHAR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

/// Path-segment encoding used for the cosmetic filename suffix in URLs.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub fn url_segment(name: &str) -> String {
    utf8_percent_encode(name, SEGMENT).to_string()
}

/// `Content-Disposition` with an ASCII fallback and a UTF-8 `filename*`.
pub fn content_disposition(kind: Disposition, name: &str) -> String {
    let kind = match kind {
        Disposition::Attachment => "attachment",
        Disposition::Inline => "inline",
    };
    let fallback: String = name
        .chars()
        .map(|c| {
            if (c.is_ascii_graphic() || c == ' ') && !matches!(c, '"' | '\\' | '%' | ';') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(name, ATTR_CHAR);
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Keeps only the final component of a client-supplied name, drops control
/// characters and caps the length. The name is metadata only; it never
/// touches the filesystem.
pub fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut out: String = base
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if out.len() > 255 {
        let mut cut = 255;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    if out.is_empty() || out == "." || out == ".." {
        "file".to_owned()
    } else {
        out
    }
}

/// Accepts a client content type only if it is a plain `type/subtype[; params]`
/// token string; otherwise guesses from the file name.
pub fn content_type_for(client: Option<&str>, name: &str) -> String {
    if let Some(ct) = client.map(str::trim) {
        let ok = !ct.is_empty()
            && ct.len() <= 127
            && ct.contains('/')
            && ct.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
        if ok {
            return ct.to_ascii_lowercase();
        }
    }
    mime_guess::from_path(name)
        .first_or_octet_stream()
        .essence_str()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let t = random_token();
        assert!(looks_like_token(&t));
        assert_ne!(t, random_token());
        assert!(!looks_like_token("short"));
    }

    #[test]
    fn disposition_is_safe() {
        let cd = content_disposition(Disposition::Attachment, "pay\"slip;€.pdf");
        assert_eq!(
            cd,
            "attachment; filename=\"pay_slip__.pdf\"; filename*=UTF-8''pay%22slip%3B%E2%82%AC.pdf"
        );
    }

    #[test]
    fn filenames() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("C:\\x\\a.pdf"), "a.pdf");
        assert_eq!(sanitize_filename("a\nb.txt"), "ab.txt");
        assert_eq!(sanitize_filename(".."), "file");
    }

    #[test]
    fn content_types() {
        assert_eq!(
            content_type_for(Some("application/pdf"), "x"),
            "application/pdf"
        );
        assert_eq!(
            content_type_for(Some("bad\r\nvalue"), "x.pdf"),
            "application/pdf"
        );
        assert_eq!(content_type_for(None, "noext"), "application/octet-stream");
    }
}
