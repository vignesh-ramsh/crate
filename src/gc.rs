//! Background housekeeping: expired tokens, abandoned resumable uploads and
//! orphaned staging files.

use std::time::Duration;

use crate::{app::AppState, storage::Layout, util};

pub fn spawn(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(st.cfg.gc_interval_secs.max(1)));
        loop {
            tick.tick().await;
            run_once(&st).await;
        }
    })
}

pub async fn run_once(st: &AppState) {
    let now = util::now_secs();
    match st.store.run(move |s| s.gc(now)).await {
        Ok(report) => {
            let uploads = report.expired_uploads.len();
            for u in report.expired_uploads {
                if u.file_id.is_none() {
                    Layout::remove_quiet(st.layout.upload_path(&u.id)).await;
                }
            }
            if report.tokens_removed > 0 || uploads > 0 {
                tracing::info!(tokens = report.tokens_removed, uploads, "gc");
            }
        }
        Err(e) => tracing::warn!(error = format!("{e:#}"), "gc failed"),
    }
    // A multipart upload never legitimately stays in tmp/ for a day.
    let swept = st.layout.sweep_tmp(Duration::from_secs(86_400)).await;
    if swept > 0 {
        tracing::info!(files = swept, "gc swept staging files");
    }
}
