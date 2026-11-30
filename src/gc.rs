//! Background housekeeping: abandoned resumable uploads, orphaned staging files, idle rate-limiter
//! buckets, and the **purge** of soft-deleted files. (Links expire on their own in Redis.)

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
                Layout::remove_quiet(st.layout.upload_path(&u.id)).await;
            }
            if n > 0 {
                tracing::info!(uploads = n, "gc removed expired uploads");
            }
        }
        Err(e) => tracing::warn!(error = format!("{e:#}"), "gc failed"),
    }
    purge(st, now).await;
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

/// Permanently removes files that were soft-deleted more than `purge.retention_days` ago:
/// the original, every thumbnail, then the metadata row (in that order, so a crash in between just
/// leaves the row to be retried on the next run).
pub async fn purge(st: &AppState, now: u64) {
    if !st.cfg.purge.enabled {
        return;
    }
    let cutoff = now.saturating_sub(st.cfg.purge.retention_days.saturating_mul(86_400));
    const BATCH: usize = 200;
    for _ in 0..50 {
        let due = match st.store.run(move |s| s.due_for_purge(cutoff, BATCH)).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "purge failed");
                return;
            }
        };
        let n = due.len();
        for meta in due {
            Layout::remove_quiet(st.layout.abs(&meta.rel_uri())).await;
            st.thumbs.remove_all(&st.layout, &meta).await;
            let id = meta.id.clone();
            match st.store.run(move |s| s.purge(&id)).await {
                Ok(_) => tracing::info!(file_id = %meta.id, "file purged"),
                Err(e) => tracing::warn!(error = format!("{e:#}"), "purge failed"),
            }
        }
        if n < BATCH {
            return;
        }
    }
}
