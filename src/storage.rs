//! Filesystem side of the vault.
//!
//! ```text
//! <root>/                    0750
//!   public/<path>/<aa>/<id>          files 0640, dirs 0750 (readable by nginx group)
//!   public/<path>/<aa>/<id>.<size>.jpg   thumbnails
//!   private/<path>/<aa>/<id>   (<aa> = first two hex chars of <id>)
//!   .crate/                  0700 (never exposed to nginx)
//!     meta.redb              metadata
//!     tmp/                   multipart uploads being received
//!     uploads/               resumable (tus) uploads in progress
//! ```
//!
//! Files are always written to `.crate/` first, fsynced, then `rename(2)`d into
//! place (atomic on one filesystem) and the parent directory is fsynced. A
//! reader can never observe a partially written file.

use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::paths;

pub const DIR_MODE: u32 = 0o750;
pub const FILE_MODE: u32 = 0o640;

#[derive(Debug, Clone)]
pub struct Layout {
    pub root: PathBuf,
    pub meta_db: PathBuf,
    tmp: PathBuf,
    uploads: PathBuf,
}

fn mkdirs(p: &Path, mode: u32) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(mode).create(p)?;
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
}

impl Layout {
    pub fn init(root: &Path) -> io::Result<Self> {
        let internal = root.join(".crate");
        let layout = Layout {
            root: root.to_path_buf(),
            meta_db: internal.join("meta.redb"),
            tmp: internal.join("tmp"),
            uploads: internal.join("uploads"),
        };
        mkdirs(root, DIR_MODE)?;
        mkdirs(&root.join("public"), DIR_MODE)?;
        mkdirs(&root.join("private"), DIR_MODE)?;
        mkdirs(&internal, 0o700)?;
        mkdirs(&layout.tmp, 0o700)?;
        mkdirs(&layout.uploads, 0o700)?;
        Ok(layout)
    }

    pub fn new_tmp_path(&self) -> PathBuf {
        self.tmp.join(format!("{}.part", paths::new_id()))
    }

    pub fn upload_path(&self, upload_id: &str) -> PathBuf {
        self.uploads.join(format!("{upload_id}.part"))
    }

    /// `rel_uri` must come from [`paths::relative_file_uri`] (validated segments only).
    pub fn abs(&self, rel_uri: &str) -> PathBuf {
        self.root.join(rel_uri)
    }

    pub async fn create_file(path: &Path) -> io::Result<tokio::fs::File> {
        tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(path)
            .await
    }

    /// Moves a fully written, fsynced staging file to its final location.
    pub async fn commit(&self, staged: PathBuf, rel_uri: String) -> io::Result<PathBuf> {
        let dest = self.abs(&rel_uri);
        tokio::task::spawn_blocking(move || -> io::Result<PathBuf> {
            let parent = dest.parent().expect("file uri always has a parent");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(DIR_MODE)
                .create(parent)?;
            if dest.exists() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination exists",
                ));
            }
            fs::set_permissions(&staged, fs::Permissions::from_mode(FILE_MODE))?;
            fs::rename(&staged, &dest)?;
            fs::File::open(parent)?.sync_all()?;
            Ok(dest)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub async fn remove_quiet(path: PathBuf) {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(path = %path.display(), error = %e, "failed to remove file"),
        }
    }

    /// Deletes staging files left behind by crashed requests.
    pub async fn sweep_tmp(&self, older_than: Duration) -> usize {
        let dir = self.tmp.clone();
        tokio::task::spawn_blocking(move || {
            let cutoff = SystemTime::now() - older_than;
            let mut n = 0;
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let old = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .map(|t| t < cutoff)
                        .unwrap_or(false);
                    if old && fs::remove_file(e.path()).is_ok() {
                        n += 1;
                    }
                }
            }
            n
        })
        .await
        .unwrap_or(0)
    }
}

/// Deletes a staging file on drop unless [`TempGuard::disarm`] was called.
pub struct TempGuard(Option<PathBuf>);

impl TempGuard {
    pub fn new(p: PathBuf) -> Self {
        Self(Some(p))
    }
    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}
