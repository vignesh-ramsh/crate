use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, MatchedPath, Request, State},
    http::{header, request::Parts, Method},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::{
    api::{downloads, files, tus},
    config::Config,
    error::AppError,
    storage::Layout,
    store::Store,
    util,
};

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub layout: Arc<Layout>,
    keys: Arc<Vec<[u8; 32]>>,
    pub busy: BusySet,
}

impl AppState {
    pub fn new(cfg: Config) -> anyhow::Result<Self> {
        let layout = Layout::init(&cfg.storage_root)?;
        let store = Store::open(&layout.meta_db)?;
        Ok(Self {
            keys: Arc::new(cfg.key_hashes()),
            cfg: Arc::new(cfg),
            store,
            layout: Arc::new(layout),
            busy: BusySet::default(),
        })
    }

    /// Constant-time comparison of SHA-256(key) against every configured hash.
    fn verify_key(&self, key: &str) -> bool {
        let h = Sha256::digest(key.as_bytes());
        let mut ok = subtle::Choice::from(0);
        for k in self.keys.iter() {
            ok |= k.as_slice().ct_eq(h.as_slice());
        }
        ok.into()
    }
}

pub fn build_router(state: AppState) -> Router {
    let api = Router::new()
        .route("/v1/files", post(files::upload).get(files::list))
        .route("/v1/files/{id}", get(files::get).delete(files::delete))
        .route("/v1/files/{id}/links", post(downloads::create_link))
        .route("/v1/uploads", post(tus::create).options(tus::options))
        .route(
            "/v1/uploads/{id}",
            axum::routing::head(tus::head)
                .patch(tus::patch)
                .delete(tus::delete),
        )
        // Upload size is enforced while streaming, not by buffering limits.
        .layer(DefaultBodyLimit::disable())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ));

    let public = Router::new()
        .route("/d/{token}", get(downloads::download))
        .route("/d/{token}/{*name}", get(downloads::download))
        .route("/p/{id}", get(downloads::public_file))
        .route("/p/{id}/{*name}", get(downloads::public_file))
        .route("/healthz", get(|| async { "ok" }));

    api.merge(public)
        .layer(
            TraceLayer::new_for_http()
                // Log the route template, never the raw URI (it contains tokens).
                .make_span_with(|req: &Request| {
                    let route = req
                        .extensions()
                        .get::<MatchedPath>()
                        .map(|m| m.as_str())
                        .unwrap_or("-");
                    tracing::info_span!("http", method = %req.method(), route = %route)
                })
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .with_state(state)
}

async fn require_api_key(State(st): State<AppState>, req: Request, next: Next) -> Response {
    // tus clients probe capabilities with an unauthenticated OPTIONS.
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|k| st.verify_key(k.trim()));
    if ok {
        next.run(req).await
    } else {
        AppError::Unauthorized.into_response()
    }
}

/// Identifies the client that redeems a download link: SHA-256 of
/// (IP, User-Agent), or of the User-Agent alone when `link.bind_ip = false`.
pub struct ClientFingerprint(pub String);

impl FromRequestParts<AppState> for ClientFingerprint {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let ip = if st.cfg.trust_proxy_headers {
            parts
                .headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        } else {
            None
        }
        .or_else(|| {
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip().to_string())
        })
        .unwrap_or_default();
        let ua = parts
            .headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ip = if st.cfg.link.bind_ip { ip.as_str() } else { "" };
        Ok(ClientFingerprint(util::sha256_hex(format!("{ip}\n{ua}"))))
    }
}

/// Per-upload mutual exclusion so two PATCHes cannot interleave writes.
#[derive(Clone, Default)]
pub struct BusySet(Arc<Mutex<HashSet<String>>>);

impl BusySet {
    pub fn try_acquire(&self, id: &str) -> Option<BusyGuard> {
        let mut set = self.0.lock().unwrap_or_else(|e| e.into_inner());
        set.insert(id.to_owned()).then(|| BusyGuard {
            set: self.clone(),
            id: id.to_owned(),
        })
    }
}

pub struct BusyGuard {
    set: BusySet,
    id: String,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.set
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}
