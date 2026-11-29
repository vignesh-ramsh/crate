//! Resumable / chunked uploads implementing the tus 1.0.0 core protocol plus
//! the `creation`, `termination` and `expiration` extensions, so stock
//! clients (tus-js-client, Uppy, tus-py-client, ...) work unchanged.
//!
//! ```text
//! POST   /v1/uploads        Upload-Length, Upload-Metadata  -> 201 Location
//! HEAD   /v1/uploads/{id}   -> Upload-Offset (where to resume)
//! PATCH  /v1/uploads/{id}   Upload-Offset + bytes           -> 204 Upload-Offset
//! DELETE /v1/uploads/{id}   abort
//! ```
//!
//! `Upload-Metadata` keys (values base64): `path` (required), `private`
//! (`0`/`1`, default `1`), `filename`, `filetype`, `sha256` (optional
//! end-to-end check). When the last byte arrives the upload is hashed,
//! verified, moved into the vault and the response carries `Crate-File-Id`.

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

use crate::{
    api::files::{check_free_space, classify},
    app::AppState,
    error::{AppError, AppResult},
    media,
    paths::{self, Visibility},
    storage::Layout,
    store::{FileMeta, UploadSession},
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
fn tus(r: AppResult<Response>) -> Response {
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

async fn load_session(st: &AppState, id: &str) -> AppResult<UploadSession> {
    if !paths::is_file_id(id) {
        return Err(AppError::NotFound);
    }
    let id = id.to_owned();
    let s = st
        .store
        .run(move |s| s.get_upload(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    if util::now_secs() > s.expires_at {
        return Err(AppError::NotFound);
    }
    Ok(s)
}

pub async fn options(State(st): State<AppState>) -> Response {
    tus(finish(
        base(StatusCode::NO_CONTENT)
            .header("tus-version", TUS_VERSION)
            .header("tus-extension", TUS_EXTENSIONS)
            .header("tus-max-size", st.cfg.upload.max_file_size),
    ))
}

pub async fn create(State(st): State<AppState>, headers: HeaderMap) -> Response {
    tus(create_inner(st, headers).await)
}

async fn create_inner(st: AppState, h: HeaderMap) -> AppResult<Response> {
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
    let name = util::sanitize_filename(
        md.get("filename")
            .or(md.get("name"))
            .map(String::as_str)
            .unwrap_or("file"),
    );
    let content_type = util::content_type_for(
        md.get("filetype")
            .or(md.get("content_type"))
            .map(String::as_str),
        &name,
    );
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
    let mut session = UploadSession {
        id: paths::new_id(),
        visibility,
        path,
        name,
        content_type,
        length,
        offset: 0,
        expected_sha256,
        created_at: now,
        expires_at: now + st.cfg.upload.session_ttl_secs,
        file_id: None,
    };
    let part = st.layout.upload_path(&session.id);
    Layout::create_file(&part).await?.sync_all().await?;
    let (s, max) = (session.clone(), st.cfg.upload.max_pending_sessions);
    if !st.store.run(move |db| db.create_upload(&s, max)).await? {
        Layout::remove_quiet(part).await;
        return Err(AppError::Unavailable(
            "too many unfinished uploads, retry later".into(),
        ));
    }

    // A zero-length upload is complete on creation.
    let file_id = if length == 0 {
        Some(finalize(&st, &mut session).await?.id)
    } else {
        None
    };

    let mut b = base(StatusCode::CREATED)
        .header(
            header::LOCATION,
            format!("{}/v1/uploads/{}", st.cfg.public_base_url, session.id),
        )
        .header("upload-offset", session.offset)
        .header("upload-expires", util::http_date(session.expires_at));
    if let Some(fid) = file_id {
        b = b.header("crate-file-id", fid);
    }
    finish(b)
}

pub async fn head(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    tus(async {
        check_version(&headers)?;
        let s = load_session(&st, &id).await?;
        let mut b = base(StatusCode::OK)
            .header("upload-offset", s.offset)
            .header("upload-length", s.length)
            .header("upload-expires", util::http_date(s.expires_at))
            .header(header::CACHE_CONTROL, "no-store");
        if let Some(fid) = &s.file_id {
            b = b.header("crate-file-id", fid.as_str());
        }
        finish(b)
    }
    .await)
}

pub async fn patch(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    tus(patch_inner(st, id, headers, body).await)
}

async fn patch_inner(st: AppState, id: String, h: HeaderMap, body: Body) -> AppResult<Response> {
    check_version(&h)?;
    if h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) != Some(OFFSET_CT) {
        return Err(AppError::UnsupportedMediaType(format!(
            "Content-Type must be {OFFSET_CT}"
        )));
    }
    let client_offset = header_u64(&h, "upload-offset")?
        .ok_or_else(|| AppError::BadRequest("Upload-Offset required".into()))?;

    // Lock first, then read the session, so the offset we check is current.
    let _guard = st.busy.try_acquire(&id).ok_or(AppError::Locked)?;
    let mut session = load_session(&st, &id).await?;
    if session.file_id.is_some() {
        return Err(AppError::Conflict("upload already completed".into()));
    }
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
    let s = session.clone();
    st.store.run(move |db| db.put_upload(&s)).await?;

    if interrupted {
        return Err(AppError::BadRequest(format!(
            "body interrupted, resume from {}",
            session.offset
        )));
    }

    let file_id = if session.offset == session.length {
        Some(finalize(&st, &mut session).await?.id)
    } else {
        None
    };

    let mut b = base(StatusCode::NO_CONTENT)
        .header("upload-offset", session.offset)
        .header("upload-expires", util::http_date(session.expires_at));
    if let Some(fid) = file_id {
        b = b.header("crate-file-id", fid);
    }
    finish(b)
}

/// Hash, verify, move into the vault, and record metadata + session state in
/// one transaction.
async fn finalize(st: &AppState, session: &mut UploadSession) -> AppResult<FileMeta> {
    let part = st.layout.upload_path(&session.id);
    let p = part.clone();
    let (sha256, head) =
        tokio::task::spawn_blocking(move || -> std::io::Result<(String, Vec<u8>)> {
            use std::io::Read;
            let mut f = std::fs::File::open(p)?;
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
        .map_err(|e| AppError::Internal(e.into()))??;

    if let Some(expected) = &session.expected_sha256 {
        if *expected != sha256 {
            let id = session.id.clone();
            st.store.run(move |db| db.delete_upload(&id)).await?;
            Layout::remove_quiet(part).await;
            return Err(AppError::Conflict(
                "sha256 mismatch, upload discarded".into(),
            ));
        }
    }

    let (kind, content_type) = classify(&head, Some(&session.content_type), &session.name);
    let meta = FileMeta {
        id: paths::new_id(),
        visibility: session.visibility,
        path: session.path.clone(),
        name: session.name.clone(),
        content_type,
        size: session.length,
        sha256,
        created_at: util::now_secs(),
        kind,
        thumbnail: st.thumbs.initial_status(kind),
    };
    let dest = st.layout.commit(part, meta.rel_uri()).await?;
    session.file_id = Some(meta.id.clone());
    let (s, m) = (session.clone(), meta.clone());
    if let Err(e) = st.store.run(move |db| db.complete_upload(&s, &m)).await {
        Layout::remove_quiet(dest).await;
        return Err(e.into());
    }
    tracing::info!(id = %meta.id, upload = %session.id, size = meta.size, kind = ?meta.kind, "resumable upload finalised");
    st.thumbs.spawn_eager(st, &meta);
    Ok(meta)
}

pub async fn delete(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    tus(async {
        check_version(&headers)?;
        let _guard = st.busy.try_acquire(&id).ok_or(AppError::Locked)?;
        let s = load_session(&st, &id).await?;
        let sid = s.id.clone();
        st.store.run(move |db| db.delete_upload(&sid)).await?;
        if s.file_id.is_none() {
            Layout::remove_quiet(st.layout.upload_path(&s.id)).await;
        }
        finish(base(StatusCode::NO_CONTENT))
    }
    .await)
}
