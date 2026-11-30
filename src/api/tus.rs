//! Resumable (chunked) uploads: the tus 1.0.0 protocol (core + creation + termination + expiration),
//! so stock clients (tus-js-client, Uppy, tus-py-client, ...) work unchanged.
//!
//! ```text
//! POST   /v1/files              Tus-Resumable, Upload-Length, Upload-Metadata  -> 201 Location
//! HEAD   /v1/files/upload/{id}  -> Upload-Offset (where to resume)
//! PATCH  /v1/files/upload/{id}  Upload-Offset + bytes                          -> 204 Upload-Offset
//! DELETE /v1/files/upload/{id}  abort
//! ```
//!
//! `Upload-Metadata` keys (values base64): `path` (required), `private` (`0`/`1`, default `1`), `id`
//! (the caller's own id, optional), `filename`, `filetype`, `sha256` (optional end-to-end check).
//!
//! The file id (and the caller's own id) is reserved when the upload is created, so a duplicate is
//! refused with 409 right away, and an interrupted client can resume knowing only its own id. The file
//! is invisible (not listed, not served) until the last byte arrives; the final response carries
//! `Crate-File-Id`.

use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use super::common::{
    self, check_free_space, find_active, ids_for_new_file, reserve_error, FileView,
};
use crate::{
    app::AppState,
    error::{AppError, AppResult},
    media,
    paths::{self, Visibility},
    storage::Layout,
    store::UploadSession,
    util,
};

const TUS_VERSION: &str = "1.0.0";
const TUS_EXTENSIONS: &str = "creation,termination,expiration";
const OFFSET_CT: &str = "application/offset+octet-stream";

fn base(status: StatusCode) -> axum::http::response::Builder {
    Response::builder()
        .status(status)
        .header("tus-resumable", TUS_VERSION)
}

fn finish(b: axum::http::response::Builder) -> AppResult<Response> {
    b.body(Body::empty())
        .map_err(|e| AppError::Internal(e.into()))
}

/// Errors from tus endpoints also carry the protocol headers.
pub fn wrap(r: AppResult<Response>) -> Response {
    r.unwrap_or_else(|e| {
        let mut resp = e.into_response();
        let h = resp.headers_mut();
        h.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
        h.insert("tus-version", HeaderValue::from_static(TUS_VERSION));
        resp
    })
}

fn check_version(h: &HeaderMap) -> AppResult<()> {
    match h.get("tus-resumable") {
        Some(v) if v == TUS_VERSION => Ok(()),
        _ => Err(AppError::PreconditionFailed(
            "Tus-Resumable: 1.0.0 required".into(),
        )),
    }
}

fn header_u64(h: &HeaderMap, name: &str) -> AppResult<Option<u64>> {
    h.get(name)
        .map(|v| v.to_str().ok().and_then(|s| s.trim().parse::<u64>().ok()))
        .map(|v| v.ok_or_else(|| AppError::BadRequest(format!("invalid {name} header"))))
        .transpose()
}

fn parse_metadata(raw: Option<&HeaderValue>) -> AppResult<HashMap<String, String>> {
    let mut out = HashMap::new();
    let Some(raw) = raw else { return Ok(out) };
    let raw = raw
        .to_str()
        .map_err(|_| AppError::BadRequest("invalid Upload-Metadata".into()))?;
    for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once(' ').unwrap_or((pair, ""));
        let bytes = STANDARD
            .decode(v.trim())
            .map_err(|_| AppError::BadRequest(format!("Upload-Metadata '{k}' is not base64")))?;
        let v = String::from_utf8(bytes)
            .map_err(|_| AppError::BadRequest(format!("Upload-Metadata '{k}' is not UTF-8")))?;
        out.insert(k.to_owned(), v);
    }
    Ok(out)
}

/// The running upload for a file id or the caller's own id (expired ones count as gone).
async fn load_session(st: &AppState, ident: &str) -> AppResult<Option<UploadSession>> {
    let i = ident.to_owned();
    let s = st.store.run(move |db| db.find_upload(&i)).await?;
    Ok(s.filter(|s| util::now_secs() <= s.expires_at))
}

/// `OPTIONS /v1/files`: capability discovery (no API key needed).
pub async fn options(State(st): State<AppState>) -> Response {
    wrap(finish(
        base(StatusCode::NO_CONTENT)
            .header("tus-version", TUS_VERSION)
            .header("tus-extension", TUS_EXTENSIONS)
            .header("tus-max-size", st.cfg.upload.max_file_size),
    ))
}

/// Creates an upload (called by `POST /v1/files` when `Tus-Resumable` is present).
pub async fn create(st: AppState, h: HeaderMap) -> AppResult<Response> {
    check_version(&h)?;
    if h.contains_key("upload-defer-length") {
        return Err(AppError::BadRequest(
            "Upload-Defer-Length is not supported".into(),
        ));
    }
    let length = header_u64(&h, "upload-length")?
        .ok_or_else(|| AppError::BadRequest("Upload-Length required".into()))?;
    if length > st.cfg.upload.max_file_size {
        return Err(AppError::PayloadTooLarge(format!(
            "file exceeds {} bytes",
            st.cfg.upload.max_file_size
        )));
    }
    check_free_space(&st, length)?;
    let md = parse_metadata(h.get("upload-metadata"))?;
    let path = paths::normalize_path(md.get("path").map(String::as_str).unwrap_or(""))?;
    let visibility = Visibility::from_optional_flag(md.get("private").map(String::as_str))?;
    let (file_id, foreign_id) = ids_for_new_file(md.get("id").map(String::as_str))?;
    let name = util::sanitize_filename(
        md.get("filename")
            .or(md.get("name"))
            .map(String::as_str)
            .unwrap_or("file"),
    );
    let content_type = md
        .get("filetype")
        .or(md.get("content_type"))
        .cloned()
        .unwrap_or_default();
    let expected_sha256 = match md.get("sha256") {
        Some(s) if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Some(s.to_ascii_lowercase())
        }
        Some(_) => {
            return Err(AppError::BadRequest(
                "sha256 metadata must be 64 hex chars".into(),
            ))
        }
        None => None,
    };

    let now = util::now_secs();
    let session = UploadSession {
        id: file_id,
        foreign_id,
        visibility,
        path,
        name,
        content_type,
        length,
        offset: 0,
        expected_sha256,
        created_at: now,
        expires_at: now + st.cfg.upload.session_ttl_secs,
    };
    let (s, max) = (session.clone(), st.cfg.upload.max_pending_sessions);
    if let Some(e) = reserve_error(st.store.run(move |db| db.reserve(&s, max)).await?) {
        return Err(e);
    }
    let part = st.layout.upload_path(&session.id);
    let created = async { Layout::create_file(&part).await?.sync_all().await }.await;
    if let Err(e) = created {
        common::release(&st, &session.id, part).await;
        return Err(e.into());
    }

    // A zero-length upload is complete on creation.
    let meta = if length == 0 {
        common::finalize(
            &st,
            session.clone(),
            part,
            util::sha256_hex(b""),
            Vec::new(),
        )
        .await?
    } else {
        session.as_meta()
    };
    let body =
        serde_json::to_vec(&FileView::new(meta, &st)).map_err(|e| AppError::Internal(e.into()))?;
    base(StatusCode::CREATED)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::LOCATION,
            format!("{}/v1/files/upload/{}", st.cfg.public_base_url, session.id),
        )
        .header("upload-offset", 0)
        .header("upload-expires", util::http_date(session.expires_at))
        .header("crate-file-id", &session.id)
        .body(Body::from(body))
        .map_err(|e| AppError::Internal(e.into()))
}

/// `HEAD /v1/files/upload/{id}`: how much does the server already have?
pub async fn head(
    State(st): State<AppState>,
    Path(ident): Path<String>,
    headers: HeaderMap,
) -> Response {
    wrap(
        async {
            check_version(&headers)?;
            let b = if let Some(s) = load_session(&st, &ident).await? {
                base(StatusCode::OK)
                    .header("upload-offset", s.offset)
                    .header("upload-length", s.length)
                    .header("upload-expires", util::http_date(s.expires_at))
                    .header("crate-file-id", s.id)
            } else {
                // Finished already: report it as completely uploaded.
                let m = find_active(&st, &ident).await?.ok_or(AppError::NotFound)?;
                base(StatusCode::OK)
                    .header("upload-offset", m.size)
                    .header("upload-length", m.size)
                    .header("crate-file-id", m.id)
            };
            finish(b.header(header::CACHE_CONTROL, "no-store"))
        }
        .await,
    )
}

/// `PATCH /v1/files/upload/{id}`: append a chunk at `Upload-Offset`.
pub async fn patch(
    State(st): State<AppState>,
    Path(ident): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    wrap(patch_inner(st, ident, headers, body).await)
}

async fn patch_inner(st: AppState, ident: String, h: HeaderMap, body: Body) -> AppResult<Response> {
    check_version(&h)?;
    if h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) != Some(OFFSET_CT) {
        return Err(AppError::UnsupportedMediaType(format!(
            "Content-Type must be {OFFSET_CT}"
        )));
    }
    let client_offset = header_u64(&h, "upload-offset")?
        .ok_or_else(|| AppError::BadRequest("Upload-Offset required".into()))?;

    let Some(first) = load_session(&st, &ident).await? else {
        return Err(if find_active(&st, &ident).await?.is_some() {
            AppError::Conflict("upload already completed".into())
        } else {
            AppError::NotFound
        });
    };
    // Lock first, then read the session again, so the offset we check is current.
    let _guard = st.busy.try_acquire(&first.id).ok_or(AppError::Locked)?;
    let id = first.id.clone();
    let mut session = st
        .store
        .run(move |db| db.get_upload(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    if client_offset != session.offset {
        return Err(AppError::Conflict(format!(
            "Upload-Offset mismatch, server is at {}",
            session.offset
        )));
    }

    let part = st.layout.upload_path(&session.id);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part)
        .await?;
    // Drop any bytes written after the last committed offset (e.g. crash mid-chunk).
    file.set_len(session.offset).await?;
    file.seek(std::io::SeekFrom::Start(session.offset)).await?;

    let remaining = session.length - session.offset;
    let mut written: u64 = 0;
    let mut interrupted = false;
    let mut stream = body.into_data_stream();
    while let Some(next) = stream.next().await {
        match next {
            Ok(chunk) => {
                if written + chunk.len() as u64 > remaining {
                    // Roll back this request entirely; the client is confused.
                    file.set_len(session.offset).await?;
                    return Err(AppError::BadRequest("chunk exceeds Upload-Length".into()));
                }
                file.write_all(&chunk).await?;
                written += chunk.len() as u64;
            }
            Err(_) => {
                // Connection dropped: keep what arrived so the client can resume.
                interrupted = true;
                break;
            }
        }
    }
    file.sync_data().await?;
    drop(file);

    session.offset += written;
    session.expires_at = util::now_secs() + st.cfg.upload.session_ttl_secs;
    let (id, off, exp) = (session.id.clone(), session.offset, session.expires_at);
    if !st
        .store
        .run(move |db| db.update_upload(&id, off, exp))
        .await?
    {
        return Err(AppError::NotFound); // aborted while we were writing
    }
    if interrupted {
        return Err(AppError::BadRequest(format!(
            "body interrupted, resume from {}",
            session.offset
        )));
    }

    let mut b = base(StatusCode::NO_CONTENT)
        .header("upload-offset", session.offset)
        .header("upload-expires", util::http_date(session.expires_at));
    if session.offset == session.length {
        let (sha256, head) = hash_part(part.clone()).await?;
        let meta = common::finalize(&st, session, part, sha256, head).await?;
        b = b.header("crate-file-id", meta.id);
    }
    finish(b)
}

/// SHA-256 of the whole file plus its first bytes (for type detection).
async fn hash_part(part: std::path::PathBuf) -> AppResult<(String, Vec<u8>)> {
    tokio::task::spawn_blocking(move || -> std::io::Result<(String, Vec<u8>)> {
        use std::io::Read;
        let mut f = std::fs::File::open(part)?;
        let mut head = vec![0u8; media::SNIFF_LEN];
        let mut n = 0;
        while n < head.len() {
            match f.read(&mut head[n..])? {
                0 => break,
                k => n += k,
            }
        }
        head.truncate(n);
        let mut h = Sha256::new();
        h.update(&head);
        std::io::copy(&mut f, &mut h)?;
        Ok((hex::encode(h.finalize()), head))
    })
    .await
    .map_err(|e| AppError::Internal(e.into()))?
    .map_err(Into::into)
}

/// `DELETE /v1/files/upload/{id}`: abort; the ids are free again.
pub async fn delete(
    State(st): State<AppState>,
    Path(ident): Path<String>,
    headers: HeaderMap,
) -> Response {
    wrap(
        async {
            check_version(&headers)?;
            let s = load_session(&st, &ident).await?.ok_or(AppError::NotFound)?;
            let _guard = st.busy.try_acquire(&s.id).ok_or(AppError::Locked)?;
            common::release(&st, &s.id, st.layout.upload_path(&s.id)).await;
            finish(base(StatusCode::NO_CONTENT))
        }
        .await,
    )
}
