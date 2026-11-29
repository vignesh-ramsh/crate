//! `POST /v1/files` (multipart), `GET /v1/files`, `GET|DELETE /v1/files/{id}`,
//! `POST /v1/files/{id}/thumbnails`.

use axum::{
    extract::{multipart::Field, Multipart, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    Json,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{
    app::AppState,
    error::{AppError, AppResult},
    media,
    paths::{self, Visibility},
    storage::{Layout, TempGuard},
    store::{FileKind, FileMeta, ThumbStatus},
    util,
};

#[derive(Debug, Serialize)]
pub struct FileView {
    #[serde(flatten)]
    pub meta: FileMeta,
    /// Public files only: permanent URL (thumbnail for images/videos).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Public files only: explicit original.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_url: Option<String>,
}

impl FileView {
    pub fn new(meta: FileMeta, st: &AppState) -> Self {
        let (public_url, original_url) = if meta.visibility == Visibility::Public {
            let base = format!(
                "{}/p/{}/{}",
                st.cfg.public_base_url,
                meta.id,
                util::url_segment(&meta.name)
            );
            (Some(base.clone()), Some(format!("{base}?original=1")))
        } else {
            (None, None)
        };
        Self {
            meta,
            public_url,
            original_url,
        }
    }
}

/// Uses the sniffed type for media; otherwise the client's type (sanitised)
/// or a guess from the file name.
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

struct Staged {
    guard: TempGuard,
    tmp: std::path::PathBuf,
    name: String,
    client_ct: Option<String>,
    head: Vec<u8>,
    size: u64,
    sha256: String,
}

/// Multipart fields: `path` (required), `private` (0/1, default 1), `file`.
/// The file part is streamed to disk and hashed on the fly; memory use is
/// constant regardless of file size. Unknown parts are rejected.
pub async fn upload(
    State(st): State<AppState>,
    headers: HeaderMap,
    mut mp: Multipart,
) -> AppResult<(StatusCode, Json<FileView>)> {
    // The request size is a close upper bound of the file size.
    let incoming = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .unwrap_or(0);
    if incoming > st.cfg.upload.max_file_size.saturating_add(64 * 1024) {
        return Err(AppError::PayloadTooLarge(format!(
            "file exceeds {} bytes",
            st.cfg.upload.max_file_size
        )));
    }
    check_free_space(&st, incoming)?;
    let mut path: Option<String> = None;
    let mut private: Option<String> = None;
    let mut staged: Option<Staged> = None;

    while let Some(field) = mp.next_field().await.map_err(bad_multipart)? {
        match field.name() {
            Some("path") if path.is_none() => path = Some(small_text(field).await?),
            Some("private") if private.is_none() => private = Some(small_text(field).await?),
            Some("file") if staged.is_none() => staged = Some(stage_file(&st, field).await?),
            Some(n @ ("path" | "private" | "file")) => {
                return Err(AppError::BadRequest(format!("duplicate '{n}' part")));
            }
            other => {
                return Err(AppError::BadRequest(format!(
                    "unexpected part {:?}",
                    other.unwrap_or("")
                )));
            }
        }
    }

    let mut staged = staged.ok_or_else(|| AppError::BadRequest("missing 'file' part".into()))?;
    let path = paths::normalize_path(path.as_deref().unwrap_or(""))?;
    let visibility = Visibility::from_optional_flag(private.as_deref())?;
    let (kind, content_type) = classify(&staged.head, staged.client_ct.as_deref(), &staged.name);

    let meta = FileMeta {
        id: paths::new_id(),
        visibility,
        path,
        name: staged.name.clone(),
        content_type,
        size: staged.size,
        sha256: staged.sha256.clone(),
        created_at: util::now_secs(),
        kind,
        thumbnail: st.thumbs.initial_status(kind),
    };
    let dest = st.layout.commit(staged.tmp.clone(), meta.rel_uri()).await?;
    staged.guard.disarm();

    let m = meta.clone();
    if let Err(e) = st.store.run(move |s| s.put_file(&m)).await {
        Layout::remove_quiet(dest).await;
        return Err(e.into());
    }
    tracing::info!(id = %meta.id, size = meta.size, vis = meta.visibility.as_str(), kind = ?meta.kind, "file stored");
    st.thumbs.spawn_eager(&st, &meta);
    Ok((StatusCode::CREATED, Json(FileView::new(meta, &st))))
}

async fn stage_file(st: &AppState, mut field: Field<'_>) -> AppResult<Staged> {
    let name = util::sanitize_filename(field.file_name().unwrap_or("file"));
    let client_ct = field.content_type().map(str::to_owned);
    let tmp = st.layout.new_tmp_path();
    let guard = TempGuard::new(tmp.clone());
    let mut out = Layout::create_file(&tmp).await?;
    let mut hasher = Sha256::new();
    let mut head = Vec::with_capacity(media::SNIFF_LEN);
    let mut size: u64 = 0;
    let max = st.cfg.upload.max_file_size;
    while let Some(chunk) = field.chunk().await.map_err(bad_multipart)? {
        size += chunk.len() as u64;
        if size > max {
            return Err(AppError::PayloadTooLarge(format!(
                "file exceeds {max} bytes"
            )));
        }
        if head.len() < media::SNIFF_LEN {
            let take = (media::SNIFF_LEN - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
        }
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.sync_all().await?;
    Ok(Staged {
        guard,
        tmp,
        name,
        client_ct,
        head,
        size,
        sha256: hex::encode(hasher.finalize()),
    })
}

async fn small_text(mut field: Field<'_>) -> AppResult<String> {
    let mut buf = Vec::new();
    while let Some(c) = field.chunk().await.map_err(bad_multipart)? {
        buf.extend_from_slice(&c);
        if buf.len() > 1024 {
            return Err(AppError::BadRequest("text field too long".into()));
        }
    }
    String::from_utf8(buf).map_err(|_| AppError::BadRequest("text field is not UTF-8".into()))
}

fn bad_multipart(e: axum::extract::multipart::MultipartError) -> AppError {
    AppError::BadRequest(format!("invalid multipart body: {e}"))
}

async fn load(st: &AppState, id: String) -> AppResult<FileMeta> {
    if !paths::is_file_id(&id) {
        return Err(AppError::NotFound);
    }
    st.store
        .run(move |s| s.get_file(&id))
        .await?
        .ok_or(AppError::NotFound)
}

pub async fn get(State(st): State<AppState>, Path(id): Path<String>) -> AppResult<Json<FileView>> {
    let meta = load(&st, id).await?;
    Ok(Json(FileView::new(meta, &st)))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    path: String,
    private: Option<String>,
    #[serde(default)]
    recursive: bool,
    limit: Option<usize>,
}

pub async fn list(
    State(st): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Vec<FileView>>> {
    let path = paths::normalize_path(&q.path)?;
    let vis = Visibility::from_optional_flag(q.private.as_deref())?;
    let limit = q.limit.unwrap_or(1000).clamp(1, 10_000);
    let rows = st
        .store
        .run(move |s| s.list_files(vis, &path, q.recursive, limit))
        .await?;
    Ok(Json(
        rows.into_iter().map(|m| FileView::new(m, &st)).collect(),
    ))
}

/// Removes metadata first (so no link can resolve any more), then the bytes
/// and all thumbnails.
pub async fn delete(State(st): State<AppState>, Path(id): Path<String>) -> AppResult<StatusCode> {
    if !paths::is_file_id(&id) {
        return Err(AppError::NotFound);
    }
    let meta = st
        .store
        .run(move |s| s.delete_file(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    Layout::remove_quiet(st.layout.abs(&meta.rel_uri())).await;
    st.thumbs.remove_all(&st.layout, &meta).await;
    tracing::info!(id = %meta.id, "file deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// Drops all thumbnails of a file and renders the default size again
/// (e.g. after changing thumbnail settings, or to retry a failed render).
pub async fn regenerate_thumbnails(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<FileView>> {
    let meta = load(&st, id).await?;
    if !st.thumbs.enabled_for(meta.kind) {
        return Err(AppError::BadRequest("this file has no thumbnails".into()));
    }
    st.thumbs.remove_all(&st.layout, &meta).await;
    let fid = meta.id.clone();
    let meta = st
        .store
        .run(move |s| s.set_thumbnail(&fid, ThumbStatus::Pending))
        .await?
        .ok_or(AppError::NotFound)?;
    let size = st.thumbs.default_size().to_owned();
    let _ = st.thumbs.ensure(&st, &meta, &size).await;
    let meta = load(&st, meta.id).await?;
    Ok(Json(FileView::new(meta, &st)))
}
