use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use axum::{
    extract::{DefaultBodyLimit, FromRequestParts, MatchedPath, Request, State},
    http::{header, request::Parts, Method},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, head, post},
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
    links::LinkStore,
    media::Thumbnailer,
    net::{self, Class, Guards},
    storage::Layout,
    store::Store,
    util,
};

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub links: LinkStore,
    pub layout: Arc<Layout>,
    pub thumbs: Arc<Thumbnailer>,
    pub guards: Arc<Guards>,
    keys: Arc<Vec<[u8; 32]>>,
    pub busy: BusySet,
}

impl AppState {
    pub async fn new(cfg: Config) -> anyhow::Result<Self> {
        let layout = Layout::init(&cfg.storage_root)?;
        let store = Store::open(&layout.meta_db)?;
        let links = LinkStore::connect(&cfg.redis_url, &cfg.redis_prefix).await?;
        Ok(Self {
            keys: Arc::new(cfg.key_hashes()),
            thumbs: Arc::new(Thumbnailer::new(cfg.thumbnail.clone())),
            guards: Arc::new(Guards::new(&cfg)),
            cfg: Arc::new(cfg),
            store,
            links,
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
    // Management API: IP allowlist + rate limit (upload class), then the API key.
    // (Layers run bottom-up: the guard runs before the key check, so wrong keys are throttled too.)
    let api = Router::new()
        // Upload bodies are size-checked while streaming, so their buffering limit is lifted;
        // every other route keeps a small JSON limit.
        .route(
            "/v1/files",
            post(files::create)
                .options(tus::options)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/v1/files/info/{*id}", get(files::info))
        .route("/v1/files/list", get(files::list))
        .route(
            "/v1/files/thumbnails/{*id}",
            post(files::regenerate_thumbnails),
        )
        .route(
            "/v1/files/link/{*id}",
            post(downloads::create_link).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/v1/files/revoke/{*x}", delete(downloads::revoke))
        .route("/v1/files/status/{*x}", get(downloads::status))
        .route(
            "/v1/files/upload/{*id}",
            head(tus::head)
                .patch(tus::patch)
                .delete(tus::delete)
                .layer(DefaultBodyLimit::disable()),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ))
        .route_layer(middleware::from_fn_with_state(
            (state.clone(), Class::Upload),
            net::guard,
        ));

    // `/v1/files/{x}`: GET/HEAD serve a file (no key, download class); DELETE soft-deletes (key, API class).
    let by_id = get(downloads::serve)
        .layer(middleware::from_fn_with_state(
            (state.clone(), Class::Download),
            net::guard,
        ))
        .merge(
            delete(files::delete)
                .layer(middleware::from_fn_with_state(
                    state.clone(),
                    require_api_key,
                ))
                .layer(middleware::from_fn_with_state(
                    (state.clone(), Class::Upload),
                    net::guard,
                )),
        );
    let delivery = Router::new().route("/v1/files/{*x}", by_id);

    let health = Router::new().route("/healthz", get(healthz));

    api.merge(delivery)
        .merge(health)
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

async fn healthz(State(st): State<AppState>) -> Response {
    match st.links.ping().await {
        Ok(()) => "ok".into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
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
        let ip = req
            .extensions()
            .get::<net::ClientIp>()
            .map(|c| c.0.to_string())
            .unwrap_or_default();
        tracing::warn!(%ip, "rejected request with missing or invalid API key");
        AppError::Unauthorized.into_response()
    }
}

/// Identifies the client redeeming a one-time link: SHA-256 of
/// (client IP, User-Agent), or of the User-Agent alone when `link.bind_ip = false`.
pub struct ClientFingerprint(pub String);

impl FromRequestParts<AppState> for ClientFingerprint {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let ip = net::resolve_client_ip(&parts.headers, &parts.extensions, &st.cfg.trusted_proxies);
        let ua = parts
            .headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ip = if st.cfg.link.bind_ip {
            ip.to_string()
        } else {
            String::new()
        };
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
