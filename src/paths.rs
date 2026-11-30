//! Logical path validation and the on-disk layout.
//!
//! A *logical path* is what the client sends (`payroll/payslips/2026`). It is
//! at most [`MAX_DEPTH`] segments and every segment matches
//! `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. That whitelist alone rules out `..`,
//! hidden files, absolute paths, NUL bytes, backslashes and URL-encoding
//! tricks, so a validated path can be joined onto the storage root safely.
//!
//! The *physical path* of a stored file adds one directory named after the
//! first two hex characters of its id (256 buckets per logical folder).
//! Thumbnails sit next to the original:
//!
//! ```text
//! <root>/private/payroll/payslips/2026/f7/f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d
//! <root>/private/payroll/payslips/2026/f7/f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d.md.jpg
//! ```

use serde::{Deserialize, Serialize};

use crate::error::AppError;

pub const MAX_DEPTH: usize = 3;
pub const MAX_SEGMENT_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Private => "private",
        }
    }

    /// Parses the `private` flag (`0`/`1`, `false`/`true`).
    /// Callers default to [`Visibility::Private`] when the flag is absent.
    pub fn from_flag(s: &str) -> Result<Self, AppError> {
        match s.trim() {
            "1" | "true" => Ok(Visibility::Private),
            "0" | "false" => Ok(Visibility::Public),
            _ => Err(AppError::BadRequest("'private' must be 0 or 1".into())),
        }
    }

    pub fn from_optional_flag(s: Option<&str>) -> Result<Self, AppError> {
        match s.map(str::trim) {
            None | Some("") => Ok(Visibility::Private),
            Some(v) => Self::from_flag(v),
        }
    }
}

/// Validates and normalises a logical path. Leading/trailing slashes are
/// ignored; anything else that is not on the whitelist is rejected.
pub fn normalize_path(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err(AppError::BadRequest("'path' is required".into()));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.len() > MAX_DEPTH {
        return Err(AppError::BadRequest(format!(
            "'path' may have at most {MAX_DEPTH} segments"
        )));
    }
    for seg in &segments {
        validate_segment(seg)?;
    }
    Ok(segments.join("/"))
}

fn validate_segment(seg: &str) -> Result<(), AppError> {
    let bad = |why: &str| {
        Err(AppError::BadRequest(format!(
            "invalid path segment '{seg}': {why}"
        )))
    };
    if seg.is_empty() {
        return Err(AppError::BadRequest(
            "'path' contains an empty segment".into(),
        ));
    }
    if seg.len() > MAX_SEGMENT_LEN {
        return bad("too long");
    }
    if !seg.as_bytes()[0].is_ascii_alphanumeric() {
        return bad("must start with a letter or digit");
    }
    if !seg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return bad("only A-Z a-z 0-9 . _ - are allowed");
    }
    // A segment that looks like a file id could collide with a stored file name.
    if is_file_id(seg) {
        return bad("32-character hex names are reserved");
    }
    Ok(())
}

/// Parses a UUIDv4 in simple (32 hex) or hyphenated (8-4-4-4-12) form, in any letter case, and
/// returns the canonical form: 32 lowercase hex characters. Anything else (including UUIDs of
/// other versions, and md5/sha-style hex) is `None`.
pub fn parse_file_id(s: &str) -> Option<String> {
    let hex: String = match s.len() {
        32 => s.to_ascii_lowercase(),
        36 => {
            let b = s.as_bytes();
            if [8, 13, 18, 23].iter().any(|&i| b[i] != b'-') {
                return None;
            }
            s.replace('-', "").to_ascii_lowercase()
        }
        _ => return None,
    };
    let b = hex.as_bytes();
    let ok = b.len() == 32
        && b.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        && b[12] == b'4'
        && matches!(b[16], b'8' | b'9' | b'a' | b'b');
    ok.then_some(hex)
}

/// True for the canonical file-id form produced by [`new_id`].
pub fn is_file_id(s: &str) -> bool {
    parse_file_id(s).is_some_and(|canon| canon == s)
}

/// Words that are routes under `/v1/files/`. An id that starts with one (as its first path
/// segment) could never be reached by the catch-all serve route, so it is refused.
pub const RESERVED_VERBS: [&str; 7] = [
    "info",
    "list",
    "link",
    "revoke",
    "status",
    "thumbnails",
    "upload",
];
pub const MAX_FOREIGN_ID_BYTES: usize = 512;

/// What a caller's `id` turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub enum CallerId {
    /// No `id` given (or an empty one).
    None,
    /// A UUIDv4: becomes the file id itself.
    FileId(String),
    /// Anything else: stored as the caller's own (foreign) id, next to a generated file id.
    Foreign(String),
}

/// Frappe-style ids such as `/private/files/vp.jpeg` are fine: a foreign id is an opaque string
/// that never touches the filesystem, so slashes, spaces and Unicode are all allowed. It is
/// matched exactly (case-sensitive, leading slash significant).
pub fn classify_caller_id(raw: Option<&str>) -> Result<CallerId, AppError> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Ok(CallerId::None);
    };
    if let Some(fid) = parse_file_id(raw) {
        return Ok(CallerId::FileId(fid));
    }
    if raw.len() > MAX_FOREIGN_ID_BYTES {
        return Err(AppError::BadRequest(format!(
            "'id' may be at most {MAX_FOREIGN_ID_BYTES} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(AppError::BadRequest(
            "'id' must not contain control characters".into(),
        ));
    }
    if raw.trim() != raw {
        return Err(AppError::BadRequest(
            "'id' must not start or end with whitespace".into(),
        ));
    }
    let first = raw.trim_start_matches('/').split('/').next().unwrap_or("");
    if RESERVED_VERBS.contains(&first) {
        return Err(AppError::BadRequest(format!(
            "'id' must not start with the reserved word '{first}' ({})",
            RESERVED_VERBS.join(", ")
        )));
    }
    Ok(CallerId::Foreign(raw.to_owned()))
}

/// Like [`normalize_path`], but the root (`""`, `/`) is allowed. For browsing.
pub fn normalize_folder(raw: &str) -> Result<String, AppError> {
    if raw.trim().trim_matches('/').is_empty() {
        return Ok(String::new());
    }
    normalize_path(raw)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Path of a stored file relative to the storage root, using `/` separators.
/// Also used verbatim as the suffix of the Nginx `X-Accel-Redirect` URI.
pub fn relative_file_uri(vis: Visibility, path: &str, id: &str) -> String {
    debug_assert!(is_file_id(id));
    format!("{}/{}/{}/{}", vis.as_str(), path, &id[0..2], id)
}

/// Path of a thumbnail relative to the storage root. `size` is a configured
/// size name (validated `[a-z0-9]{1,16}` at startup).
pub fn relative_thumb_uri(vis: Visibility, path: &str, id: &str, size: &str) -> String {
    format!("{}.{size}.jpg", relative_file_uri(vis, path, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_paths() {
        assert_eq!(
            normalize_path("payroll/payslips/2026").unwrap(),
            "payroll/payslips/2026"
        );
        assert_eq!(normalize_path("/a/").unwrap(), "a");
        assert_eq!(
            normalize_path("Reports_v2/q1.final").unwrap(),
            "Reports_v2/q1.final"
        );
    }

    #[test]
    fn rejects_bad_paths() {
        for p in [
            "",
            "/",
            "a/b/c/d",
            "../etc",
            "a/../b",
            "a/./b",
            ".hidden",
            "a//b",
            "a/b c",
            "a\\b",
            "a/%2e%2e",
            "-rf",
            "a/\0",
            "é",
            "a/f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d",
        ] {
            assert!(normalize_path(p).is_err(), "should reject {p:?}");
        }
        assert!(normalize_path(&"a".repeat(65)).is_err());
    }

    #[test]
    fn layout_is_sharded() {
        let id = "f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d";
        assert_eq!(
            relative_file_uri(Visibility::Private, "payroll/payslips/2026", id),
            "private/payroll/payslips/2026/f7/f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d"
        );
        assert_eq!(
            relative_thumb_uri(Visibility::Public, "a", id, "md"),
            "public/a/f7/f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d.md.jpg"
        );
        assert!(is_file_id(&new_id()));
    }

    #[test]
    fn file_id_forms() {
        let canon = "f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d";
        assert_eq!(parse_file_id(canon).as_deref(), Some(canon));
        assert_eq!(
            parse_file_id("F74D3A8C-9E0B-4F6A-8D2C-1E5B7A9F0C3D").as_deref(),
            Some(canon)
        );
        assert_eq!(
            parse_file_id("f74d3a8c-9e0b-4f6a-8d2c-1e5b7a9f0c3d").as_deref(),
            Some(canon)
        );
        // not v4: version nibble, variant nibble, md5-style hex, wrong separators, wrong length
        assert_eq!(parse_file_id("f74d3a8c9e0b1f6a8d2c1e5b7a9f0c3d"), None);
        assert_eq!(parse_file_id("f74d3a8c9e0b4f6a0d2c1e5b7a9f0c3d"), None);
        assert_eq!(parse_file_id("d41d8cd98f00b204e9800998ecf8427e"), None);
        assert_eq!(parse_file_id("f74d3a8c_9e0b_4f6a_8d2c_1e5b7a9f0c3d"), None);
        assert_eq!(parse_file_id("f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3"), None);
        assert!(is_file_id(canon) && !is_file_id("F74D3A8C9E0B4F6A8D2C1E5B7A9F0C3D"));
        assert!(is_file_id(&new_id()));
    }

    #[test]
    fn caller_ids() {
        use CallerId::{FileId, Foreign};
        assert_eq!(classify_caller_id(Option::None).unwrap(), CallerId::None);
        assert_eq!(classify_caller_id(Some("")).unwrap(), CallerId::None);
        assert_eq!(
            classify_caller_id(Some("F74D3A8C-9E0B-4F6A-8D2C-1E5B7A9F0C3D")).unwrap(),
            FileId("f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d".into())
        );
        // Frappe file_url values, spaces, Unicode, non-v4 UUID/hex shapes, 43-char token lookalikes: all fine
        for ok in [
            "/private/files/vp.jpeg",
            "/files/My File (1).pdf",
            "files/x.jpg",
            "अब.pdf",
            "INV-2026/0042",
            "d41d8cd98f00b204e9800998ecf8427e",
            "123e4567-e89b-12d3-a456-426614174000",
            &"a".repeat(43),
            "https://example.com/a.png",
        ] {
            assert_eq!(
                classify_caller_id(Some(ok)).unwrap(),
                Foreign(ok.into()),
                "{ok}"
            );
        }
        for bad in [
            "info",
            "list/x",
            "/status/abc",
            "//upload/1",
            " lead",
            "trail ",
            "a\nb",
            "a\0b",
        ] {
            assert!(
                classify_caller_id(Some(bad)).is_err(),
                "should reject {bad:?}"
            );
        }
        assert!(classify_caller_id(Some(&"x".repeat(513))).is_err());
        assert_eq!(
            classify_caller_id(Some("information/x")).unwrap(),
            Foreign("information/x".into())
        );
    }

    #[test]
    fn folders() {
        assert_eq!(normalize_folder("").unwrap(), "");
        assert_eq!(normalize_folder("/").unwrap(), "");
        assert_eq!(normalize_folder("/payroll").unwrap(), "payroll");
        assert_eq!(normalize_folder("payroll/").unwrap(), "payroll");
        assert!(normalize_folder("../x").is_err());
    }

    #[test]
    fn private_flag() {
        assert_eq!(
            Visibility::from_optional_flag(None).unwrap(),
            Visibility::Private
        );
        assert_eq!(
            Visibility::from_optional_flag(Some("0")).unwrap(),
            Visibility::Public
        );
        assert_eq!(
            Visibility::from_optional_flag(Some("1")).unwrap(),
            Visibility::Private
        );
        assert!(Visibility::from_optional_flag(Some("yes")).is_err());
    }
}
