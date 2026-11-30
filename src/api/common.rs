//! Things the endpoints share: turning what a caller typed into a file, the response shape, and the
//! one place where a finished upload becomes an active file.

use std::path::PathBuf;

use serde::Serialize;

use crate::{
    app::AppState,
    error::{AppError, AppResult},
    media,
    paths::{self, Visibility},
    storage::Layout,
    store::{FileKind, FileMeta, FileStatus, Reserve, UploadSession},
    util,
};

/// A file as every endpoint returns it. The shape is the same for every file: `foreign_id` is
/// `null` when the caller gave none, and the URL fields are `null` where they do not apply.
#[derive(Debug, Serialize)]
pub struct FileView {
    #[serde(flatten)]
    pub meta: FileMeta,
    /// Public files only: permanent URL (a thumbnail for images/videos).
    pub public_url: Option<String>,
    /// Public files only: permanent URL of the original.
    pub original_url: Option<String>,
    /// Only in listings that asked for `thumbs=true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
}

impl FileView {
    pub fn new(meta: FileMeta, st: &AppState) -> Self {
        let (public_url, original_url) = if meta.visibility == Visibility::Public {
            let base = public_base(st, &meta);
            (Some(base.clone()), Some(format!("{base}?original=true")))
        } else {
            (None, None)
        };
        Self {
            meta,
            public_url,
            original_url,
            thumbnail_url: None,
        }
    }
}

/// `<base>/v1/files/<file id>/<name>`: the permanent URL of a public file. It never contains the
/// caller's own id (that could be a business identifier).
pub fn public_base(st: &AppState, meta: &FileMeta) -> String {
    format!(
        "{}/v1/files/{}/{}",
        st.cfg.public_base_url,
        meta.id,
        util::url_segment(&meta.name)
    )
}

/// If `x` is one of our own URLs (`<public_base_url>/v1/files/...`), the part after `/v1/files/`
/// without query or fragment; otherwise `x` unchanged. A foreign id that merely looks like a URL
/// (e.g. an external link) is therefore left alone.
pub fn strip_our_url<'a>(x: &'a str, public_base_url: &str) -> &'a str {
    let prefix = format!("{public_base_url}/v1/files/");
    match x.strip_prefix(&prefix) {
        Some(rest) => rest.split(['?', '#']).next().unwrap_or(rest),
        None => x,
    }
}

/// The token in `x`, if its first path segment has the shape of one (the rest is the cosmetic name).
pub fn token_in(x: &str) -> Option<&str> {
    let head = x.split('/').next()?;
    util::looks_like_token(head).then_some(head)
}

pub async fn find_active(st: &AppState, ident: &str) -> AppResult<Option<FileMeta>> {
    let ident = ident.to_owned();
    Ok(st.store.run(move |s| s.find_active(&ident)).await?)
}

/// Resolves the id part of a serve URL: the whole value (file id or the caller's own id), or, when
/// it has a `/name` suffix, its first segment as a file id. Returns the file only if it is public.
pub async fn find_public(st: &AppState, x: &str) -> AppResult<Option<FileMeta>> {
    let mut candidates = vec![x.to_owned()];
    if let Some((head, _)) = x.split_once('/') {
        if let Some(fid) = paths::parse_file_id(head) {
            candidates.push(fid);
        }
    }
    for c in candidates {
        if let Some(m) = find_active(st, &c).await? {
            return Ok(Some(m).filter(|m| m.visibility == Visibility::Public));
        }
    }
    Ok(None)
}

pub fn flag(v: &Option<String>) -> bool {
    matches!(
        v.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Magic bytes decide what an image/video is; otherwise the client's type (sanitised) or a guess.
pub fn classify(head: &[u8], client_ct: Option<&str>, name: &str) -> (FileKind, String) {
    match media::sniff(head) {
        Some((kind, mime)) => (kind, mime.to_owned()),
        None => (FileKind::Other, util::content_type_for(client_ct, name)),
    }
}

/// Refuses work that would leave less than `min_free_bytes` on the vault disk.
pub fn check_free_space(st: &AppState, incoming: u64) -> AppResult<()> {
    let free = fs4::available_space(&st.layout.root)?;
    if free.saturating_sub(incoming) < st.cfg.upload.min_free_bytes {
        tracing::warn!(free, incoming, "upload refused: low disk space");
        return Err(AppError::InsufficientStorage);
    }
    Ok(())
}

/// Splits a caller's `id` into the file id to use and the foreign id to remember.
pub fn ids_for_new_file(raw: Option<&str>) -> AppResult<(String, Option<String>)> {
    Ok(match paths::classify_caller_id(raw)? {
        paths::CallerId::None => (paths::new_id(), None),
        paths::CallerId::FileId(f) => (f, None),
        paths::CallerId::Foreign(s) => (paths::new_id(), Some(s)),
    })
}

pub fn reserve_error(r: Reserve) -> Option<AppError> {
    match r {
        Reserve::Ok => None,
        Reserve::FileIdTaken => Some(AppError::Conflict(
            "a file with this id already exists".into(),
        )),
        Reserve::ForeignTaken => Some(AppError::Conflict(
            "a file with this id already exists".into(),
        )),
        Reserve::TooMany => Some(AppError::Unavailable(
            "too many unfinished uploads, retry later".into(),
        )),
    }
}

/// Gives up a reserved upload: releases its ids and removes the partial bytes.
pub async fn release(st: &AppState, id: &str, part: PathBuf) {
    let id = id.to_owned();
    if let Err(e) = st.store.run(move |s| s.abort_upload(&id)).await {
        tracing::warn!(
            error = format!("{e:#}"),
            "could not release upload reservation"
        );
    }
    Layout::remove_quiet(part).await;
}

/// The last byte of a reserved upload is in `part`: verify, move into place, activate.
/// Both the multipart and the resumable upload end here.
pub async fn finalize(
    st: &AppState,
    session: UploadSession,
    part: PathBuf,
    sha256: String,
    head: Vec<u8>,
) -> AppResult<FileMeta> {
    if session
        .expected_sha256
        .as_ref()
        .is_some_and(|e| *e != sha256)
    {
        release(st, &session.id, part).await;
        return Err(AppError::Conflict(
            "sha256 mismatch, upload discarded".into(),
        ));
    }
    let (kind, content_type) = classify(&head, Some(&session.content_type), &session.name);
    let meta = FileMeta {
        id: session.id.clone(),
        foreign_id: session.foreign_id.clone(),
        status: FileStatus::Active,
        visibility: session.visibility,
        path: session.path.clone(),
        name: session.name.clone(),
        content_type,
        size: session.length,
        sha256,
        created_at: util::now_secs(),
        kind,
        thumbnail: st.thumbs.initial_status(kind),
        deleted_at: None,
    };
    let dest = match st.layout.commit(part.clone(), meta.rel_uri()).await {
        Ok(d) => d,
        Err(e) => {
            release(st, &session.id, part).await;
            return Err(e.into());
        }
    };
    let (s, m) = (session.clone(), meta.clone());
    if let Err(e) = st.store.run(move |db| db.complete_upload(&s, &m)).await {
        Layout::remove_quiet(dest).await;
        release(st, &session.id, part).await;
        return Err(e.into());
    }
    tracing::info!(file_id = %meta.id, size = meta.size, vis = meta.visibility.as_str(), kind = ?meta.kind, "file stored");
    st.thumbs.spawn_eager(st, &meta);
    Ok(meta)
}
