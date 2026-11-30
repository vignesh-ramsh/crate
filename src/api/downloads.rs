//! Temporary links and file delivery.
//!
//! * `POST   /v1/files/link/{id}`      create a temporary link (or return the permanent URL of a public file)
//! * `DELETE /v1/files/revoke/{x}`     revoke a link (`x` = token or the link's URL)
//! * `GET    /v1/files/status/{x}`     look at a link without using it (API key required)
//! * `GET    /v1/files/{x}`            serve: `x` = token, URL, or the id of a PUBLIC file
//!
//! A private file can only be reached through a temporary link; its id alone yields the same generic
//! 404 as a missing file. In `x-accel` mode the app never touches file bytes on download: it
//! authorises the request and answers with an empty body plus `X-Accel-Redirect`; Nginx then sends the
//! file from an `internal` location (sendfile, Range, ETag, If-Range).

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

use super::common::{self, find_active, find_public, flag, strip_our_url, token_in};
use crate::{
    app::{AppState, ClientFingerprint},
    config::Delivery,
    error::{AppError, AppResult},
    links::{Disposition, LinkRecord, Variant},
    media::{self, ThumbError},
    store::FileMeta,
    util,
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRequest {
    /// Lifetime of an unused link (default `link.default_ttl_secs`, at most `link.max_ttl_secs`).
    ttl_secs: Option<u64>,
    /// Single use (`true`) or reusable until it expires (`false`). Default `link.one_time`.
    one_time: Option<bool>,
    /// `true` = the original file. Default: a thumbnail for images/videos, the file itself otherwise.
    original: Option<bool>,
    /// Thumbnail size name (default `thumbnail.default_size`).
    size: Option<String>,
    /// `inline` or `attachment`. Default: show in the browser when the type is safe to.
    disposition: Option<Disposition>,
}

#[derive(Debug, Serialize)]
pub struct LinkResponse {
    url: String,
    /// `true` for the permanent URL of a public file: no expiry, no one-time, cannot be revoked.
    permanent: bool,
    expires_at: Option<u64>,
    ttl_secs: Option<u64>,
    one_time: bool,
    /// `thumbnail` or `original`
    variant: &'static str,
    /// Thumbnail size; `null` for the original.
    size: Option<String>,
    file_id: String,
    foreign_id: Option<String>,
}

fn thumb_err(e: ThumbError, st: &AppState) -> AppError {
    match e {
        ThumbError::NotApplicable => {
            AppError::BadRequest("this file has no thumbnails; use \"original\": true".into())
        }
        ThumbError::UnknownSize => AppError::BadRequest(format!(
            "unknown size, available: {}",
            st.thumbs.size_names().join(", ")
        )),
        ThumbError::Failed => AppError::Conflict(
            "thumbnail could not be generated for this file; use \"original\": true".into(),
        ),
        ThumbError::Internal(e) => AppError::Internal(e),
    }
}

/// Stores a temporary link and returns its URL and expiry. The rendition (thumbnail or original) is
/// fixed here and can not be changed by whoever holds the URL.
pub async fn mint_link(
    st: &AppState,
    meta: &FileMeta,
    variant: Variant,
    ttl: u64,
    one_time: bool,
    disposition: Option<Disposition>,
) -> AppResult<(String, u64)> {
    let token = util::random_token();
    let expires_at = util::now_secs() + ttl;
    let rec = LinkRecord {
        file_id: meta.id.clone(),
        variant,
        disposition,
        one_time,
        expires_at,
    };
    st.links.put(&util::sha256_hex(&token), &rec, ttl).await?;
    // The trailing file name is cosmetic (nice for wget/curl -O) and ignored.
    Ok((
        format!(
            "{}/v1/files/{}/{}",
            st.cfg.public_base_url,
            token,
            util::url_segment(&meta.name)
        ),
        expires_at,
    ))
}

fn permanent_url(
    st: &AppState,
    meta: &FileMeta,
    variant: &Variant,
    disposition: Option<Disposition>,
) -> String {
    let base = common::public_base(st, meta);
    let mut query: Vec<String> = Vec::new();
    match variant {
        Variant::Original if st.thumbs.enabled_for(meta.kind) => query.push("original=true".into()),
        Variant::Thumbnail { size } if size != st.thumbs.default_size() => {
            query.push(format!("size={size}"))
        }
        _ => {}
    }
    if disposition == Some(Disposition::Attachment) {
        query.push("dwn=true".into());
    }
    if query.is_empty() {
        base
    } else {
        format!("{base}?{}", query.join("&"))
    }
}

/// `POST /v1/files/link/{id}`. Body (optional JSON, see [`LinkRequest`]).
///
/// A public file gets its **permanent URL** unless the body asks for a TTL or for one-time
/// behaviour (either key, any value); then, like for private files, a temporary link is created.
pub async fn create_link(
    State(st): State<AppState>,
    Path(ident): Path<String>,
    body: Bytes,
) -> AppResult<Json<LinkResponse>> {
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
    let meta = find_active(&st, &ident).await?.ok_or(AppError::NotFound)?;

    let variant = match (req.original.unwrap_or(false), req.size.clone()) {
        (true, Some(_)) => {
            return Err(AppError::BadRequest(
                "size only applies to thumbnails".into(),
            ))
        }
        (true, None) => Variant::Original,
        (false, Some(size)) => Variant::Thumbnail { size },
        (false, None) if st.thumbs.enabled_for(meta.kind) => Variant::Thumbnail {
            size: st.thumbs.default_size().to_owned(),
        },
        (false, None) => Variant::Original,
    };
    // Render now, so a one-time link is never burnt on a failed render.
    if let Variant::Thumbnail { size } = &variant {
        st.thumbs
            .ensure(&st, &meta, size)
            .await
            .map_err(|e| thumb_err(e, &st))?;
    }
    let (variant_name, size) = match &variant {
        Variant::Original => ("original", None),
        Variant::Thumbnail { size } => ("thumbnail", Some(size.clone())),
    };

    let permanent = meta.visibility == crate::paths::Visibility::Public
        && req.ttl_secs.is_none()
        && req.one_time.is_none();
    let (url, permanent_flag, expires_at, ttl_secs, one_time) = if permanent {
        (
            permanent_url(&st, &meta, &variant, req.disposition),
            true,
            None,
            None,
            false,
        )
    } else {
        let (url, exp) = mint_link(&st, &meta, variant, ttl, one_time, req.disposition).await?;
        (url, false, Some(exp), Some(ttl), one_time)
    };
    Ok(Json(LinkResponse {
        url,
        permanent: permanent_flag,
        expires_at,
        ttl_secs,
        one_time,
        variant: variant_name,
        size,
        file_id: meta.id,
        foreign_id: meta.foreign_id,
    }))
}

/// `DELETE /v1/files/revoke/{x}`: `x` is the token or the whole link URL (percent-encoded in a path).
pub async fn revoke(State(st): State<AppState>, Path(x): Path<String>) -> AppResult<StatusCode> {
    let x = strip_our_url(&x, &st.cfg.public_base_url);
    if let Some(token) = token_in(x) {
        if st.links.revoke(&util::sha256_hex(token)).await? {
            return Ok(StatusCode::NO_CONTENT);
        }
    }
    if find_public(&st, x).await?.is_some() {
        return Err(AppError::BadRequest(
            "a permanent public URL cannot be revoked; delete the file instead".into(),
        ));
    }
    Err(AppError::NotFound)
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    valid: bool,
    permanent: bool,
    one_time: bool,
    /// One-time links: a client has opened it (only that client can use it again, until it expires).
    claimed: bool,
    variant: &'static str,
    size: Option<String>,
    disposition: Option<Disposition>,
    expires_at: Option<u64>,
    expires_in_secs: Option<u64>,
    file_id: String,
    foreign_id: Option<String>,
}

/// `GET /v1/files/status/{x}`: check a link without using it up (needs the API key). Unknown, expired,
/// revoked and deleted-file links all answer 404.
pub async fn status(
    State(st): State<AppState>,
    Path(x): Path<String>,
) -> AppResult<Json<StatusResponse>> {
    let x = strip_our_url(&x, &st.cfg.public_base_url);
    if let Some(token) = token_in(x) {
        if let Some((rec, claimed, ttl)) = st.links.inspect(&util::sha256_hex(token)).await? {
            let meta = find_active(&st, &rec.file_id)
                .await?
                .ok_or(AppError::NotFound)?;
            let (variant, size) = match &rec.variant {
                Variant::Original => ("original", None),
                Variant::Thumbnail { size } => ("thumbnail", Some(size.clone())),
            };
            return Ok(Json(StatusResponse {
                valid: true,
                permanent: false,
                one_time: rec.one_time,
                claimed,
                variant,
                size,
                disposition: rec.disposition,
                expires_at: Some(util::now_secs() + ttl as u64),
                expires_in_secs: Some(ttl as u64),
                file_id: meta.id,
                foreign_id: meta.foreign_id,
            }));
        }
    }
    let meta = find_public(&st, x).await?.ok_or(AppError::NotFound)?;
    let thumb = st.thumbs.enabled_for(meta.kind);
    Ok(Json(StatusResponse {
        valid: true,
        permanent: true,
        one_time: false,
        claimed: false,
        variant: if thumb { "thumbnail" } else { "original" },
        size: thumb.then(|| st.thumbs.default_size().to_owned()),
        disposition: None,
        expires_at: None,
        expires_in_secs: None,
        file_id: meta.id,
        foreign_id: meta.foreign_id,
    }))
}

#[derive(Debug, Deserialize)]
pub struct ServeQuery {
    /// `true`/`1`: force a download (`Content-Disposition: attachment`).
    dwn: Option<String>,
    /// Public ids only: `true`/`1` = the original instead of the thumbnail. (A temporary link has its
    /// rendition fixed when it was created.)
    original: Option<String>,
    /// Public ids only: thumbnail size.
    size: Option<String>,
}

/// `GET|HEAD /v1/files/{x}`: serve a file. No API key.
///
/// `x` is a temporary link (token, optionally followed by a cosmetic `/name`, or the full URL), or the
/// id of a **public** file (file id or the caller's own id, optionally followed by `/name`). Every
/// failure is the same generic 404: unknown, expired, used, opened by another client, deleted, private.
/// Without `dwn`, images, video, audio, PDF and plain text are shown in the browser; anything else
/// (HTML, SVG, ...) is always sent as a download.
pub async fn serve(
    State(st): State<AppState>,
    fp: ClientFingerprint,
    Path(x): Path<String>,
    Query(q): Query<ServeQuery>,
    req: Request,
) -> AppResult<Response> {
    let x = strip_our_url(&x, &st.cfg.public_base_url).to_owned();
    let dwn = flag(&q.dwn);

    if let Some(token) = token_in(&x) {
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
            .await?;
        // A value that has the shape of a token but is not one may still be someone's own id: fall through.
        if let Some(rec) = rec {
            let meta = find_active(&st, &rec.file_id)
                .await?
                .ok_or(AppError::NotFound)?;
            let disp = if dwn {
                Disposition::Attachment
            } else {
                rec.disposition.unwrap_or(Disposition::Inline)
            };
            return match &rec.variant {
                Variant::Original => {
                    deliver_original(&st, &meta, disp, "private, no-store", req).await
                }
                Variant::Thumbnail { size } => {
                    let rel = st
                        .thumbs
                        .ensure(&st, &meta, size)
                        .await
                        .map_err(|_| AppError::NotFound)?;
                    deliver_thumb(&st, &meta, size, &rel, disp, "private, no-store", req).await
                }
            };
        }
    }

    // Public file by id. A private file looks exactly like a missing one, API key or not.
    let meta = find_public(&st, &x).await?.ok_or(AppError::NotFound)?;
    const CACHE: &str = "public, max-age=3600";
    let disp = if dwn {
        Disposition::Attachment
    } else {
        Disposition::Inline
    };
    if flag(&q.original) || (q.size.is_none() && !st.thumbs.enabled_for(meta.kind)) {
        return deliver_original(&st, &meta, disp, CACHE, req).await;
    }
    let size = q
        .size
        .unwrap_or_else(|| st.thumbs.default_size().to_owned());
    let rel = st
        .thumbs
        .ensure(&st, &meta, &size)
        .await
        .map_err(|e| match e {
            ThumbError::Failed => {
                AppError::Conflict("thumbnail unavailable; add original=true".into())
            }
            other => thumb_err(other, &st),
        })?;
    deliver_thumb(&st, &meta, &size, &rel, disp, CACHE, req).await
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
