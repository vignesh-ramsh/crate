//! Durable metadata on top of `redb` (embedded, pure-Rust, ACID, single file).
//!
//! | table        | key                                  | value             |
//! |--------------|--------------------------------------|-------------------|
//! | `files`      | file id                              | [`FileMeta`]      |
//! | `path_index` | `<visibility>/<logical path>/<id>`   | empty             |
//! | `uploads`    | upload id                            | [`UploadSession`] |
//!
//! Temporary download links are *not* here: they live in Redis/Valkey with a
//! native TTL (see [`crate::links`]).
//!
//! All methods block; async callers go through [`Store::run`].

use std::{path::Path, sync::Arc};

use anyhow::Context;
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::paths::{self, Visibility};

const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const PATH_INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("path_index");
const UPLOADS: TableDefinition<&str, &[u8]> = TableDefinition::new("uploads");

/// Detected from the file's magic bytes, never from the client's claims.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    Image,
    Video,
    #[default]
    Other,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThumbStatus {
    /// Not an image/video, or thumbnails are disabled.
    #[default]
    None,
    Pending,
    Ready,
    /// Generation failed (corrupt/unsupported media). Originals still work.
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    pub id: String,
    pub visibility: Visibility,
    pub path: String,
    pub name: String,
    pub content_type: String,
    pub size: u64,
    pub sha256: String,
    pub created_at: u64,
    #[serde(default)]
    pub kind: FileKind,
    #[serde(default)]
    pub thumbnail: ThumbStatus,
}

impl FileMeta {
    pub fn rel_uri(&self) -> String {
        paths::relative_file_uri(self.visibility, &self.path, &self.id)
    }

    pub fn thumb_rel_uri(&self, size: &str) -> String {
        paths::relative_thumb_uri(self.visibility, &self.path, &self.id, size)
    }

    fn index_key(&self) -> String {
        format!("{}/{}/{}", self.visibility.as_str(), self.path, self.id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadSession {
    pub id: String,
    pub visibility: Visibility,
    pub path: String,
    pub name: String,
    pub content_type: String,
    pub length: u64,
    pub offset: u64,
    pub expected_sha256: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
    /// Set once the upload has been finalised into a stored file.
    pub file_id: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    db: Arc<Database>,
}

fn enc<T: Serialize>(v: &T) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::to_vec(v)?)
}

fn dec<T: DeserializeOwned>(b: &[u8]) -> anyhow::Result<T> {
    serde_json::from_slice(b).context("corrupt metadata record")
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let db = Database::create(path).with_context(|| format!("opening {}", path.display()))?;
        let w = db.begin_write()?;
        {
            w.open_table(FILES)?;
            w.open_table(PATH_INDEX)?;
            w.open_table(UPLOADS)?;
        }
        w.commit()?;
        Ok(Self { db: Arc::new(db) })
    }

    /// Runs a blocking store operation on Tokio's blocking pool.
    pub async fn run<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let s = self.clone();
        tokio::task::spawn_blocking(move || f(&s))
            .await
            .context("store task panicked")?
    }

    // ---- files ------------------------------------------------------------

    pub fn put_file(&self, meta: &FileMeta) -> anyhow::Result<()> {
        let w = self.db.begin_write()?;
        {
            w.open_table(FILES)?
                .insert(meta.id.as_str(), enc(meta)?.as_slice())?;
            w.open_table(PATH_INDEX)?
                .insert(meta.index_key().as_str(), [].as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    pub fn get_file(&self, id: &str) -> anyhow::Result<Option<FileMeta>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(FILES)?;
        let v = t.get(id)?;
        v.map(|v| dec(v.value())).transpose()
    }

    /// Read-modify-write of a file's thumbnail status. No-op if the file was
    /// deleted in the meantime.
    pub fn set_thumbnail(&self, id: &str, status: ThumbStatus) -> anyhow::Result<Option<FileMeta>> {
        let w = self.db.begin_write()?;
        let out = {
            let mut t = w.open_table(FILES)?;
            let current = t.get(id)?.map(|v| dec::<FileMeta>(v.value())).transpose()?;
            match current {
                Some(mut m) => {
                    m.thumbnail = status;
                    t.insert(id, enc(&m)?.as_slice())?;
                    Some(m)
                }
                None => None,
            }
        };
        w.commit()?;
        Ok(out)
    }

    pub fn delete_file(&self, id: &str) -> anyhow::Result<Option<FileMeta>> {
        let w = self.db.begin_write()?;
        let meta = {
            let mut files = w.open_table(FILES)?;
            let removed = files.remove(id)?;
            match removed {
                Some(v) => {
                    let meta: FileMeta = dec(v.value())?;
                    drop(v);
                    w.open_table(PATH_INDEX)?
                        .remove(meta.index_key().as_str())?;
                    Some(meta)
                }
                None => None,
            }
        };
        w.commit()?;
        Ok(meta)
    }

    /// Lists files under a logical path (direct children unless `recursive`)
    /// with a prefix range scan on `path_index`.
    pub fn list_files(
        &self,
        vis: Visibility,
        path: &str,
        recursive: bool,
        limit: usize,
    ) -> anyhow::Result<Vec<FileMeta>> {
        let prefix = format!("{}/{}/", vis.as_str(), path);
        // Every allowed key character sorts below DEL (0x7f).
        let end = format!("{prefix}\u{7f}");
        let r = self.db.begin_read()?;
        let index = r.open_table(PATH_INDEX)?;
        let files = r.open_table(FILES)?;
        let mut out = Vec::new();
        for entry in index.range(prefix.as_str()..end.as_str())? {
            let (k, _) = entry?;
            let rest = &k.value()[prefix.len()..];
            if !recursive && rest.contains('/') {
                continue;
            }
            let id = rest.rsplit('/').next().unwrap_or_default();
            if let Some(v) = files.get(id)? {
                out.push(dec(v.value())?);
            }
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    // ---- resumable uploads -----------------------------------------------

    pub fn put_upload(&self, s: &UploadSession) -> anyhow::Result<()> {
        let w = self.db.begin_write()?;
        w.open_table(UPLOADS)?
            .insert(s.id.as_str(), enc(s)?.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Inserts a new session unless `max` sessions already exist (atomic).
    pub fn create_upload(&self, s: &UploadSession, max: usize) -> anyhow::Result<bool> {
        let w = self.db.begin_write()?;
        let created = {
            let mut t = w.open_table(UPLOADS)?;
            if t.len()? as usize >= max {
                false
            } else {
                t.insert(s.id.as_str(), enc(s)?.as_slice())?;
                true
            }
        };
        w.commit()?;
        Ok(created)
    }

    pub fn get_upload(&self, id: &str) -> anyhow::Result<Option<UploadSession>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(UPLOADS)?;
        let v = t.get(id)?;
        v.map(|v| dec(v.value())).transpose()
    }

    pub fn delete_upload(&self, id: &str) -> anyhow::Result<bool> {
        let w = self.db.begin_write()?;
        let existed = w.open_table(UPLOADS)?.remove(id)?.is_some();
        w.commit()?;
        Ok(existed)
    }

    /// Atomically records the finished file and marks the session complete.
    pub fn complete_upload(&self, s: &UploadSession, meta: &FileMeta) -> anyhow::Result<()> {
        let w = self.db.begin_write()?;
        {
            w.open_table(FILES)?
                .insert(meta.id.as_str(), enc(meta)?.as_slice())?;
            w.open_table(PATH_INDEX)?
                .insert(meta.index_key().as_str(), [].as_slice())?;
            w.open_table(UPLOADS)?
                .insert(s.id.as_str(), enc(s)?.as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// Removes expired upload sessions and returns them (for file cleanup).
    pub fn expire_uploads(&self, now: u64) -> anyhow::Result<Vec<UploadSession>> {
        let w = self.db.begin_write()?;
        let expired = {
            let mut uploads = w.open_table(UPLOADS)?;
            let mut expired = Vec::new();
            for entry in uploads.iter()? {
                let (_, v) = entry?;
                let s: UploadSession = dec(v.value())?;
                if now > s.expires_at {
                    expired.push(s);
                }
            }
            for s in &expired {
                uploads.remove(s.id.as_str())?;
            }
            expired
        };
        w.commit()?;
        Ok(expired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("meta.redb")).unwrap();
        (dir, s)
    }

    fn meta(id: &str, path: &str) -> FileMeta {
        FileMeta {
            id: id.into(),
            visibility: Visibility::Private,
            path: path.into(),
            name: "a.txt".into(),
            content_type: "text/plain".into(),
            size: 1,
            sha256: String::new(),
            created_at: 0,
            kind: FileKind::Other,
            thumbnail: ThumbStatus::None,
        }
    }

    #[test]
    fn list_direct_and_recursive() {
        let (_d, s) = store();
        let a = paths::new_id();
        let b = paths::new_id();
        let c = paths::new_id();
        s.put_file(&meta(&a, "payroll")).unwrap();
        s.put_file(&meta(&b, "payroll/payslips")).unwrap();
        s.put_file(&meta(&c, "payrollx")).unwrap();
        assert_eq!(
            s.list_files(Visibility::Private, "payroll", false, 100)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.list_files(Visibility::Private, "payroll", true, 100)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            s.list_files(Visibility::Public, "payroll", true, 100)
                .unwrap()
                .len(),
            0
        );
        s.delete_file(&a).unwrap();
        assert_eq!(
            s.list_files(Visibility::Private, "payroll", false, 100)
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn thumbnail_status_and_session_cap() {
        let (_d, s) = store();
        let a = paths::new_id();
        s.put_file(&meta(&a, "x")).unwrap();
        let m = s.set_thumbnail(&a, ThumbStatus::Ready).unwrap().unwrap();
        assert_eq!(m.thumbnail, ThumbStatus::Ready);
        assert!(s
            .set_thumbnail(&paths::new_id(), ThumbStatus::Ready)
            .unwrap()
            .is_none());

        let mk = |id: String| UploadSession {
            id,
            visibility: Visibility::Private,
            path: "x".into(),
            name: "n".into(),
            content_type: "t".into(),
            length: 1,
            offset: 0,
            expected_sha256: None,
            created_at: 0,
            expires_at: 10,
            file_id: None,
        };
        assert!(s.create_upload(&mk(paths::new_id()), 1).unwrap());
        assert!(!s.create_upload(&mk(paths::new_id()), 1).unwrap());
        assert_eq!(s.expire_uploads(11).unwrap().len(), 1);
    }
}
