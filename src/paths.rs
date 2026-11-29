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

/// File and upload ids are UUIDv4 rendered as 32 lowercase hex characters.
pub fn is_file_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
