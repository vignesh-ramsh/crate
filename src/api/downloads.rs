//! Link issuing (`POST /v1/files/{id}/links`) and file delivery
//! (`GET /d/{token}`, `GET /p/{id}`).
//!
//! In `x-accel` mode the app never touches file bytes on download: it
//! authorises the request and replies with an empty body plus
//! `X-Accel-Redirect: /_vault/<visibility>/<path>/<aa>/<bb>/<id>`. Nginx then
//! serves the file from an `internal` location with sendfile, byte ranges,
//! ETag/Last-Modified and If-Range, which is what makes resume and media
//! streaming work.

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
    config::{Delivery, LinkMode},
    error::{AppError, AppResult},
    paths::{self, Visibility},
    store::{ClaimPolicy, Disposition, FileMeta, TokenRecord},
    util,
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRequest {
    ttl_secs: Option<u64>,
    disposition: Option<Disposition>,
}

#[derive(Debug, Serialize)]
pub struct LinkResponse {
    url: String,
    expires_at: u64,
    ttl_secs: u64,
    mode: &'static str,
}

/// Body (optional JSON): `{"ttl_secs": 300, "disposition": "attachment"|"inline"}`.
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

    let fid = id.clone();
    let meta = st
        .store
        .run(move |s| s.get_file(&fid))
        .await?
        .ok_or(AppError::NotFound)?;

    let token = util::random_token();
    let hash = util::sha256_hex(&token);
    let expires_at = util::now_secs() + ttl;
    let rec = TokenRecord {
        file_id: id,
        disposition: req.disposition.unwrap_or_default(),
        expires_at,
        claim: None,
    };
    st.store.run(move |s| s.put_token(&hash, &rec)).await?;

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
        mode: match lc.mode {
            LinkMode::Strict => "strict",
            LinkMode::Bound => "bound",
        },
    }))
}

/// `GET|HEAD /d/{token}[/{name}]`. Every failure is the same 404 so a caller
/// cannot tell unknown, expired, consumed and foreign tokens apart.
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
    let hash = util::sha256_hex(token);
    let consume = req.method() != Method::HEAD;
    let policy = match st.cfg.link.mode {
        LinkMode::Strict => ClaimPolicy::Strict,
        LinkMode::Bound => ClaimPolicy::Bound {
            window_secs: st.cfg.link.resume_window_secs,
        },
    };
    let now = util::now_secs();
    let rec = st
        .store
        .run(move |s| s.claim_token(&hash, &fp.0, now, policy, consume))
        .await?
        .ok_or(AppError::NotFound)?;
    let file_id = rec.file_id.clone();
    let meta = st
        .store
        .run(move |s| s.get_file(&file_id))
        .await?
        .ok_or(AppError::NotFound)?;
    deliver(&st, &meta, rec.disposition, "private, no-store", req).await
}

#[derive(Debug, Deserialize)]
pub struct PublicQuery {
    #[serde(default)]
    inline: Option<String>,
}

/// `GET|HEAD /p/{id}[/{name}]`: permanent, cacheable URL for public files.
/// Private files are indistinguishable from missing ones here.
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
    let disp = if matches!(q.inline.as_deref(), Some("1" | "true")) {
        Disposition::Inline
    } else {
        Disposition::Attachment
    };
    deliver(&st, &meta, disp, "public, max-age=3600", req).await
}

async fn deliver(
    st: &AppState,
    meta: &FileMeta,
    disp: Disposition,
    cache: &'static str,
    req: Request,
) -> AppResult<Response> {
    let ctype = HeaderValue::from_str(&meta.content_type)
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let cdisp = HeaderValue::from_str(&util::content_disposition(disp, &meta.name))
        .map_err(|e| AppError::Internal(e.into()))?;

    let mut resp = match st.cfg.delivery {
        Delivery::XAccel => {
            let target = format!("{}/{}", st.cfg.internal_prefix, meta.rel_uri());
            Response::builder()
                .status(StatusCode::OK)
                .header("x-accel-redirect", target)
                .body(Body::empty())
                .map_err(|e| AppError::Internal(e.into()))?
        }
        Delivery::Direct => {
            let path = st.layout.abs(&meta.rel_uri());
            let res = ServeFile::new(path)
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
