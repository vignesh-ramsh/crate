//! crate-vault: a small file storage server.
//!
//! * the Rust app owns **writes, metadata and authorisation**;
//! * Nginx owns **reads** (via `X-Accel-Redirect`), so downloads get
//!   sendfile, Range/resume and streaming for free.
//!
//! See `docs/ARCHITECTURE.md` for the full design.

pub mod api;
pub mod app;
pub mod config;
pub mod error;
pub mod gc;
pub mod links;
pub mod media;
pub mod net;
pub mod paths;
pub mod storage;
pub mod store;
pub mod util;

pub use app::{build_router, AppState};
pub use config::Config;
