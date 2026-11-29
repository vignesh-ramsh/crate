//! Link issuing (`POST /v1/files/{id}/links`), revocation, and file delivery
//! (`GET /d/{token}`, `GET /p/{id}`).
//!
//! In `x-accel` mode the app never touches file bytes on download: it
//! authorises the request and replies with an empty body plus
//! `X-Accel-Redirect: /_vault/<visibility>/<path>/<aa>/<file>`. Nginx serves
//! the file from an `internal` location (sendfile, Range, ETag, If-Range).
//!
//! Images and videos are delivered as **thumbnails by default**. The original
//! must be asked for explicitly: `"variant": "original"` when creating a
//! link, or `?original=1` on a public URL. The variant is stored inside the
//! link, so a thumbnail link can never be turned into an original download.

use std::collections::HashMap;

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::Response,
    Json,
};
use serde::{Deserialize, Serialize};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
    app::{AppState, ClientFingerprint},
    config::Delivery,
    error::{AppError, AppResult},
    links::{Disposition, LinkRecord, Variant},
    media::{self, ThumbError},
    paths::{self, Visibility},
    store::FileMeta,
    util,
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRequest {
    ttl_secs: Option<u64>,
    /// Single-use (`true`) or reusable until expiry (`false`). Defaults to
    /// `link.one_time`; only honoured when `link.allow_override = true`.
    one_time: Option<bool>,
    /// `"thumbnail"` (default for images/videos) or `"original"`.
    variant: Option<String>,
    /// Thumbnail size name (default `thumbnail.default_size`).
    size: Option<String>,
    disposition: Option<Disposition>,
}

#[derive(Debug, Serialize)]
pub struct LinkResponse {
    url: String,
    expires_at: u64,
    ttl_secs: u64,
    one_time: bool,
    #[serde(flatten)]
    variant: Variant,
}

fn thumb_err(e: ThumbError, st: &AppState) -> AppError {
    match e {
        ThumbError::NotApplicable => {
            AppError::BadRequest("this file has no thumbnails; use variant=original".into())
        }
        ThumbError::UnknownSize => AppError::BadRequest(format!(
            "unknown size, available: {}",
            st.thumbs.size_names().join(", ")
        )),
        ThumbError::Failed => AppError::Conflict(
            "thumbnail could not be generated for this file; use variant=original".into(),
        ),
        ThumbError::Internal(e) => AppError::Internal(e),
    }
}

/// Body (optional JSON):
/// `{"ttl_secs":300, "one_time":true, "variant":"thumbnail"|"original", "size":"md", "disposition":"inline"}`
pub async fn create_link(
    State(st): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> AppResult<Json<LinkResponse>> {
    if !paths::is_file_id(&id) {
        return Err(AppError::NotFound);
    }
    let req: LinkRequest = if body.iter().all(u8::is_ascii_whitespace) {
        LinkRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| AppError::BadRequest(format!("invalid JSON body: {e}")))?
    };
    let lc = &st.cfg.link;
    let ttl = req.ttl_secs.unwrap_or(lc.default_ttl_secs);
    if ttl == 0 || ttl > lc.max_ttl_secs {
        return Err(AppError::BadRequest(format!(
            "ttl_secs must be in 1..={}",
            lc.max_ttl_secs
        )));
    }
    let one_time = match req.one_time {
        Some(v) if v != lc.one_time && !lc.allow_override => {
            return Err(AppError::BadRequest(
                "one_time is fixed by server configuration".into(),
            ))
        }
        Some(v) => v,
        None => lc.one_time,
    };

    let fid = id.clone();
    let meta = st
        .store
        .run(move |s| s.get_file(&fid))
        .await?
        .ok_or(AppError::NotFound)?;

    let variant = match (req.variant.as_deref(), req.size) {
        (Some("original"), None) => Variant::Original,
        (Some("original"), Some(_)) => {
            return Err(AppError::BadRequest(
                "size only applies to thumbnails".into(),
            ))
        }
        (Some("thumbnail"), size) | (None, size @ Some(_)) => Variant::Thumbnail {
            size: size.unwrap_or_else(|| st.thumbs.default_size().to_owned()),
        },
        (None, None) if st.thumbs.enabled_for(meta.kind) => Variant::Thumbnail {
            size: st.thumbs.default_size().to_owned(),
        },
        (None, None) => Variant::Original,
        (Some(_), _) => {
            return Err(AppError::BadRequest(
                "variant must be 'thumbnail' or 'original'".into(),
            ))
        }
    };
    // Generate now, so a one-time link is never burnt on a failed render.
    if let Variant::Thumbnail { size } = &variant {
        st.thumbs
            .ensure(&st, &meta, size)
            .await
            .map_err(|e| thumb_err(e, &st))?;
    }
    let disposition = req.disposition.unwrap_or(match variant {
        Variant::Thumbnail { .. } => Disposition::Inline,
        Variant::Original => Disposition::Attachment,
    });

    let token = util::random_token();
    let expires_at = util::now_secs() + ttl;
    let rec = LinkRecord {
        file_id: id,
        variant: variant.clone(),
        disposition,
        one_time,
        expires_at,
    };
    st.links.put(&util::sha256_hex(&token), &rec, ttl).await?;

    Ok(Json(LinkResponse {
        // The trailing file name is cosmetic (nice for wget/curl -O) and ignored.
        url: format!(
            "{}/d/{}/{}",
            st.cfg.public_base_url,
            token,
            util::url_segment(&meta.name)
        ),
        expires_at,
        ttl_secs: ttl,
        one_time,
        variant,
    }))
}

/// `DELETE /v1/links/{token}`: revoke a link before it expires.
pub async fn revoke_link(
    State(st): State<AppState>,
    Path(token): Path<String>,
) -> AppResult<StatusCode> {
    if !util::looks_like_token(&token) || !st.links.revoke(&util::sha256_hex(&token)).await? {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `GET|HEAD /d/{token}[/{name}]`. Every failure is the same 404 so a caller
/// cannot tell unknown, expired, used, foreign and deleted apart.
pub async fn download(
    State(st): State<AppState>,
    fp: ClientFingerprint,
    Path(params): Path<HashMap<String, String>>,
    req: Request,
) -> AppResult<Response> {
    let token = params.get("token").map(String::as_str).unwrap_or_default();
    if !util::looks_like_token(token) {
        return Err(AppError::NotFound);
    }
    let lc = &st.cfg.link;
    let consume = req.method() != Method::HEAD;
    let rec = st
        .links
        .redeem(
            &util::sha256_hex(token),
            lc.one_time_mode,
            &fp.0,
            lc.resume_window_secs,
            consume,
        )
        .await?
        .ok_or(AppError::NotFound)?;
    let file_id = rec.file_id.clone();
    let meta = st
        .store
        .run(move |s| s.get_file(&file_id))
        .await?
        .ok_or(AppError::NotFound)?;
    match &rec.variant {
        Variant::Original => {
            deliver_original(&st, &meta, rec.disposition, "private, no-store", req).await
        }
        Variant::Thumbnail { size } => {
            let rel = st
                .thumbs
                .ensure(&st, &meta, size)
                .await
                .map_err(|_| AppError::NotFound)?;
            deliver_thumb(
                &st,
                &meta,
                size,
                &rel,
                rec.disposition,
                "private, no-store",
                req,
            )
            .await
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PublicQuery {
    original: Option<String>,
    size: Option<String>,
    inline: Option<String>,
}

fn flag(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1" | "true"))
}

/// `GET|HEAD /p/{id}[/{name}]`: permanent, cacheable URL for public files.
/// Images/videos: thumbnail (`?size=` to choose), original only with
/// `?original=1`. Private files are indistinguishable from missing ones.
pub async fn public_file(
    State(st): State<AppState>,
    Path(params): Path<HashMap<String, String>>,
    Query(q): Query<PublicQuery>,
    req: Request,
) -> AppResult<Response> {
    let id = params.get("id").cloned().unwrap_or_default();
    if !paths::is_file_id(&id) {
        return Err(AppError::NotFound);
    }
    let meta = st
        .store
        .run(move |s| s.get_file(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    if meta.visibility != Visibility::Public {
        return Err(AppError::NotFound);
    }
    const CACHE: &str = "public, max-age=3600";
    if flag(&q.original) || (q.size.is_none() && !st.thumbs.enabled_for(meta.kind)) {
        let disp = if flag(&q.inline) {
            Disposition::Inline
        } else {
            Disposition::Attachment
        };
        return deliver_original(&st, &meta, disp, CACHE, req).await;
    }
    let size = q
        .size
        .unwrap_or_else(|| st.thumbs.default_size().to_owned());
    if !st.thumbs.is_size(&size) {
        return Err(thumb_err(ThumbError::UnknownSize, &st));
    }
    let rel = st
        .thumbs
        .ensure(&st, &meta, &size)
        .await
        .map_err(|e| match e {
            ThumbError::Failed => {
                AppError::Conflict("thumbnail unavailable; add ?original=1".into())
            }
            other => thumb_err(other, &st),
        })?;
    deliver_thumb(&st, &meta, &size, &rel, Disposition::Inline, CACHE, req).await
}

async fn deliver_original(
    st: &AppState,
    meta: &FileMeta,
    disp: Disposition,
    cache: &'static str,
    req: Request,
) -> AppResult<Response> {
    deliver(
        st,
        &meta.rel_uri(),
        &meta.content_type,
        &meta.name,
        disp,
        cache,
        req,
    )
    .await
}

async fn deliver_thumb(
    st: &AppState,
    meta: &FileMeta,
    size: &str,
    rel: &str,
    disp: Disposition,
    cache: &'static str,
    req: Request,
) -> AppResult<Response> {
    let stem = meta
        .name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.name);
    deliver(
        st,
        rel,
        "image/jpeg",
        &format!("{stem}_{size}.jpg"),
        disp,
        cache,
        req,
    )
    .await
}

async fn deliver(
    st: &AppState,
    rel_uri: &str,
    content_type: &str,
    filename: &str,
    disp: Disposition,
    cache: &'static str,
    req: Request,
) -> AppResult<Response> {
    // Never let a browser render active content (HTML, SVG, XML...) inline.
    let disp = if disp == Disposition::Inline && media::safe_inline(content_type) {
        Disposition::Inline
    } else {
        Disposition::Attachment
    };
    let ctype = HeaderValue::from_str(content_type)
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let cdisp = HeaderValue::from_str(&util::content_disposition(disp, filename))
        .map_err(|e| AppError::Internal(e.into()))?;

    let mut resp = match st.cfg.delivery {
        Delivery::XAccel => Response::builder()
            .status(StatusCode::OK)
            .header(
                "x-accel-redirect",
                format!("{}/{}", st.cfg.internal_prefix, rel_uri),
            )
            .body(Body::empty())
            .map_err(|e| AppError::Internal(e.into()))?,
        Delivery::Direct => {
            let res = ServeFile::new(st.layout.abs(rel_uri))
                .oneshot(req)
                .await
                .map_err(|e| AppError::Internal(anyhow::anyhow!("{e}")))?;
            if res.status() == StatusCode::NOT_FOUND {
                return Err(AppError::NotFound);
            }
            res.map(Body::new)
        }
    };
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, ctype);
    h.insert(header::CONTENT_DISPOSITION, cdisp);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    Ok(resp)
}
