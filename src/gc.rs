//! Background housekeeping: abandoned resumable uploads, orphaned staging
//! files and idle rate-limiter buckets. (Links expire on their own in Redis.)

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
    match st.store.run(move |s| s.expire_uploads(now)).await {
        Ok(expired) => {
            let n = expired.len();
            for u in expired {
                if u.file_id.is_none() {
                    Layout::remove_quiet(st.layout.upload_path(&u.id)).await;
                }
            }
            if n > 0 {
                tracing::info!(uploads = n, "gc removed expired uploads");
            }
        }
        Err(e) => tracing::warn!(error = format!("{e:#}"), "gc failed"),
    }
    // A multipart upload or thumbnail render never legitimately stays in tmp/ for a day.
    let swept = st.layout.sweep_tmp(Duration::from_secs(86_400)).await;
    if swept > 0 {
        tracing::info!(files = swept, "gc swept staging files");
    }
    for l in [&st.guards.upload_limit, &st.guards.download_limit]
        .into_iter()
        .flatten()
    {
        l.prune_idle();
    }
}
