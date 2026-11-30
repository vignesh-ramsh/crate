//! Durable metadata on top of `redb` (embedded, pure-Rust, ACID, single file).
//!
//! | table      | key                                   | value                         |
//! |------------|---------------------------------------|-------------------------------|
//! | `files`    | file id                               | [`FileMeta`] (active/deleted) |
//! | `uploads`  | file id                               | [`UploadSession`] (in flight) |
//! | `foreign`  | caller's own id                       | file id                       |
//! | `by_path`  | `<path>\0<name>\0<file id>`           | empty (active files only)     |
//! | `folders`  | `<parent path>\0<child name>`         | public/private file counts    |
//! | `trash`    | `<deleted_at, 20 digits>:<file id>`   | empty (soft-deleted files)    |
//!
//! Lifecycle of an id: **reserved** when an upload starts (`uploads` + `foreign`), **active** once the
//! last byte is stored (`files` + `by_path` + `folders`), **deleted** after a soft delete (the row stays
//! in `files` and `trash` until the purge job removes it; the caller's `foreign` id is released at once,
//! the file id stays taken because its bytes are still on disk).
//!
//! Temporary download links are not here: they live in Redis/Valkey (see [`crate::links`]).
//! All methods block; async callers go through [`Store::run`].

use std::{ops::Bound, path::Path, sync::Arc};

use anyhow::Context;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use redb::{Database, ReadableTable, ReadableTableMetadata, Table, TableDefinition};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::paths::{self, Visibility};

const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const UPLOADS: TableDefinition<&str, &[u8]> = TableDefinition::new("uploads");
const FOREIGN: TableDefinition<&str, &[u8]> = TableDefinition::new("foreign");
const BY_PATH: TableDefinition<&str, &[u8]> = TableDefinition::new("by_path");
const FOLDERS: TableDefinition<&str, &[u8]> = TableDefinition::new("folders");
const TRASH: TableDefinition<&str, &[u8]> = TableDefinition::new("trash");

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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    /// Upload in progress. Only ever shown in the response that creates an upload.
    Uploading,
    Active,
    /// Soft-deleted: invisible everywhere, bytes kept until the purge job runs.
    Deleted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    #[serde(rename = "file_id")]
    pub id: String,
    /// The caller's own id (e.g. Frappe's `/private/files/vp.jpeg`), if one was given.
    pub foreign_id: Option<String>,
    pub status: FileStatus,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
}

impl FileMeta {
    pub fn rel_uri(&self) -> String {
        paths::relative_file_uri(self.visibility, &self.path, &self.id)
    }

    pub fn thumb_rel_uri(&self, size: &str) -> String {
        paths::relative_thumb_uri(self.visibility, &self.path, &self.id, size)
    }

    fn path_key(&self) -> String {
        format!("{}\0{}\0{}", self.path, self.name, self.id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadSession {
    /// The file id the finished file will have (reserved from the start).
    pub id: String,
    pub foreign_id: Option<String>,
    pub visibility: Visibility,
    pub path: String,
    pub name: String,
    pub content_type: String,
    pub length: u64,
    pub offset: u64,
    pub expected_sha256: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
}

impl UploadSession {
    /// The shape returned while the upload is still running.
    pub fn as_meta(&self) -> FileMeta {
        FileMeta {
            id: self.id.clone(),
            foreign_id: self.foreign_id.clone(),
            status: FileStatus::Uploading,
            visibility: self.visibility,
            path: self.path.clone(),
            name: self.name.clone(),
            content_type: self.content_type.clone(),
            size: self.length,
            sha256: self.expected_sha256.clone().unwrap_or_default(),
            created_at: self.created_at,
            kind: FileKind::Other,
            thumbnail: ThumbStatus::None,
            deleted_at: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reserve {
    Ok,
    FileIdTaken,
    ForeignTaken,
    TooMany,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cursor {
    Folder(String),
    File(String),
}

impl Cursor {
    pub fn encode(&self) -> String {
        let raw = match self {
            Cursor::Folder(n) => format!("d{n}"),
            Cursor::File(k) => format!("f{k}"),
        };
        URL_SAFE_NO_PAD.encode(raw)
    }

    pub fn decode(s: &str) -> Option<Cursor> {
        let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(s).ok()?).ok()?;
        let (kind, rest) = raw.split_at_checked(1)?;
        match kind {
            "d" => Some(Cursor::Folder(rest.to_owned())),
            "f" => Some(Cursor::File(rest.to_owned())),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct ListPage {
    pub folders: Vec<Folder>,
    pub files: Vec<FileMeta>,
    pub next_cursor: Option<Cursor>,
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

fn counts(b: &[u8]) -> (u64, u64) {
    let rd = |i: usize| {
        b.get(i..i + 8)
            .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
            .unwrap_or(0)
    };
    (rd(0), rd(8))
}

/// Adjusts the file counters of every folder on the way to `path` (`a/b/c` touches `a`, `a/b`, `a/b/c`).
fn folders_adjust(
    t: &mut Table<&str, &[u8]>,
    path: &str,
    vis: Visibility,
    delta: i64,
) -> anyhow::Result<()> {
    let segs: Vec<&str> = if path.is_empty() {
        vec![]
    } else {
        path.split('/').collect()
    };
    for i in 0..segs.len() {
        let key = format!("{}\0{}", segs[..i].join("/"), segs[i]);
        let (mut public, mut private) = t
            .get(key.as_str())?
            .map(|v| counts(v.value()))
            .unwrap_or((0, 0));
        let slot = if vis == Visibility::Public {
            &mut public
        } else {
            &mut private
        };
        *slot = slot.saturating_add_signed(delta);
        if public == 0 && private == 0 {
            t.remove(key.as_str())?;
        } else {
            let mut buf = [0u8; 16];
            buf[..8].copy_from_slice(&public.to_le_bytes());
            buf[8..].copy_from_slice(&private.to_le_bytes());
            t.insert(key.as_str(), buf.as_slice())?;
        }
    }
    Ok(())
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let db = Database::create(path).with_context(|| format!("opening {}", path.display()))?;
        let w = db.begin_write()?;
        {
            w.open_table(FILES)?;
            w.open_table(UPLOADS)?;
            w.open_table(FOREIGN)?;
            w.open_table(BY_PATH)?;
            w.open_table(FOLDERS)?;
            w.open_table(TRASH)?;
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

    // ---- reading ----------------------------------------------------------

    /// Any status (active or soft-deleted).
    pub fn get_file(&self, id: &str) -> anyhow::Result<Option<FileMeta>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(FILES)?;
        let v = t.get(id)?;
        v.map(|v| dec(v.value())).transpose()
    }

    pub fn get_active(&self, id: &str) -> anyhow::Result<Option<FileMeta>> {
        Ok(self
            .get_file(id)?
            .filter(|m| m.status == FileStatus::Active))
    }

    pub fn foreign_to_file_id(&self, foreign: &str) -> anyhow::Result<Option<String>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(FOREIGN)?;
        let v = t.get(foreign)?;
        Ok(v.map(|v| String::from_utf8_lossy(v.value()).into_owned()))
    }

    /// Resolves what a caller typed: a file id (any UUIDv4 spelling) or their own id.
    pub fn find_active(&self, ident: &str) -> anyhow::Result<Option<FileMeta>> {
        if let Some(fid) = paths::parse_file_id(ident) {
            return self.get_active(&fid);
        }
        match self.foreign_to_file_id(ident)? {
            Some(fid) => self.get_active(&fid),
            None => Ok(None),
        }
    }

    /// Like [`find_active`](Self::find_active) but also finds an upload that is still running.
    pub fn find_upload(&self, ident: &str) -> anyhow::Result<Option<UploadSession>> {
        let fid = match paths::parse_file_id(ident) {
            Some(f) => Some(f),
            None => self.foreign_to_file_id(ident)?,
        };
        match fid {
            Some(f) => self.get_upload(&f),
            None => Ok(None),
        }
    }

    pub fn get_upload(&self, id: &str) -> anyhow::Result<Option<UploadSession>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(UPLOADS)?;
        let v = t.get(id)?;
        v.map(|v| dec(v.value())).transpose()
    }

    /// Browsing: the immediate sub-folders (by name) and then the files (by name) of `path`.
    /// `vis = None` merges the public and private trees. Pages are `limit` entries long.
    pub fn list(
        &self,
        path: &str,
        vis: Option<Visibility>,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> anyhow::Result<ListPage> {
        enum Item {
            Folder(String),
            File(String, FileMeta),
        }
        let lo = format!("{path}\0");
        let hi = format!("{path}\u{1}");
        let want = limit + 1;
        let mut items: Vec<Item> = Vec::new();
        let r = self.db.begin_read()?;

        if !matches!(cursor, Some(Cursor::File(_))) {
            let from = match cursor {
                Some(Cursor::Folder(name)) => format!("{path}\0{name}"),
                _ => lo.clone(),
            };
            let start = if matches!(cursor, Some(Cursor::Folder(_))) {
                Bound::Excluded(from.as_str())
            } else {
                Bound::Included(from.as_str())
            };
            let folders = r.open_table(FOLDERS)?;
            for e in folders.range::<&str>((start, Bound::Excluded(hi.as_str())))? {
                let (k, v) = e?;
                let (public, private) = counts(v.value());
                let visible = match vis {
                    None => public + private > 0,
                    Some(Visibility::Public) => public > 0,
                    Some(Visibility::Private) => private > 0,
                };
                if visible {
                    items.push(Item::Folder(k.value()[lo.len()..].to_owned()));
                    if items.len() >= want {
                        break;
                    }
                }
            }
        }
        if items.len() < want {
            let from = match cursor {
                Some(Cursor::File(k)) => k.clone(),
                _ => lo.clone(),
            };
            let start = if matches!(cursor, Some(Cursor::File(_))) {
                Bound::Excluded(from.as_str())
            } else {
                Bound::Included(from.as_str())
            };
            let by_path = r.open_table(BY_PATH)?;
            let files = r.open_table(FILES)?;
            for e in by_path.range::<&str>((start, Bound::Excluded(hi.as_str())))? {
                let (k, _) = e?;
                let key = k.value();
                let id = key.rsplit('\0').next().unwrap_or_default();
                let Some(v) = files.get(id)? else { continue };
                let meta: FileMeta = dec(v.value())?;
                if meta.status != FileStatus::Active || vis.is_some_and(|v| v != meta.visibility) {
                    continue;
                }
                items.push(Item::File(key.to_owned(), meta));
                if items.len() >= want {
                    break;
                }
            }
        }

        let mut page = ListPage::default();
        let more = items.len() > limit;
        items.truncate(limit);
        for it in &items {
            match it {
                Item::Folder(name) => page.folders.push(Folder {
                    name: name.clone(),
                    path: if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    },
                }),
                Item::File(_, m) => page.files.push(m.clone()),
            }
        }
        if more {
            page.next_cursor = match items.last() {
                Some(Item::Folder(n)) => Some(Cursor::Folder(n.clone())),
                Some(Item::File(k, _)) => Some(Cursor::File(k.clone())),
                None => None,
            };
        }
        Ok(page)
    }

    // ---- uploads ----------------------------------------------------------

    /// Claims the file id and the caller's own id for a new upload, atomically. Nothing is written
    /// when either is already taken (by an active file, a running upload, or, for the file id, a
    /// soft-deleted file whose bytes are still on disk).
    pub fn reserve(&self, s: &UploadSession, max_sessions: usize) -> anyhow::Result<Reserve> {
        let w = self.db.begin_write()?;
        {
            let files = w.open_table(FILES)?;
            let mut uploads = w.open_table(UPLOADS)?;
            let mut foreign = w.open_table(FOREIGN)?;
            if files.get(s.id.as_str())?.is_some() || uploads.get(s.id.as_str())?.is_some() {
                return Ok(Reserve::FileIdTaken);
            }
            if let Some(f) = &s.foreign_id {
                if foreign.get(f.as_str())?.is_some() {
                    return Ok(Reserve::ForeignTaken);
                }
            }
            if uploads.len()? as usize >= max_sessions {
                return Ok(Reserve::TooMany);
            }
            uploads.insert(s.id.as_str(), enc(s)?.as_slice())?;
            if let Some(f) = &s.foreign_id {
                foreign.insert(f.as_str(), s.id.as_bytes())?;
            }
        }
        w.commit()?;
        Ok(Reserve::Ok)
    }

    /// Records progress of a running upload. `false` if it was aborted in the meantime.
    pub fn update_upload(&self, id: &str, offset: u64, expires_at: u64) -> anyhow::Result<bool> {
        let w = self.db.begin_write()?;
        let found = {
            let mut t = w.open_table(UPLOADS)?;
            let cur = t
                .get(id)?
                .map(|v| dec::<UploadSession>(v.value()))
                .transpose()?;
            match cur {
                Some(mut s) => {
                    s.offset = offset;
                    s.expires_at = expires_at;
                    t.insert(id, enc(&s)?.as_slice())?;
                    true
                }
                None => false,
            }
        };
        w.commit()?;
        Ok(found)
    }

    /// Aborts an upload and releases both ids.
    pub fn abort_upload(&self, id: &str) -> anyhow::Result<Option<UploadSession>> {
        let w = self.db.begin_write()?;
        let s = {
            let mut uploads = w.open_table(UPLOADS)?;
            let removed = uploads
                .remove(id)?
                .map(|v| dec::<UploadSession>(v.value()))
                .transpose()?;
            if let Some(s) = &removed {
                if let Some(f) = &s.foreign_id {
                    w.open_table(FOREIGN)?.remove(f.as_str())?;
                }
            }
            removed
        };
        w.commit()?;
        Ok(s)
    }

    /// The last byte is stored: the file becomes active and appears in listings.
    pub fn complete_upload(&self, s: &UploadSession, meta: &FileMeta) -> anyhow::Result<()> {
        let w = self.db.begin_write()?;
        {
            w.open_table(UPLOADS)?.remove(s.id.as_str())?;
            w.open_table(FILES)?
                .insert(meta.id.as_str(), enc(meta)?.as_slice())?;
            w.open_table(BY_PATH)?
                .insert(meta.path_key().as_str(), [].as_slice())?;
            folders_adjust(&mut w.open_table(FOLDERS)?, &meta.path, meta.visibility, 1)?;
        }
        w.commit()?;
        Ok(())
    }

    /// Removes expired upload sessions (releasing their ids) and returns them for file cleanup.
    pub fn expire_uploads(&self, now: u64) -> anyhow::Result<Vec<UploadSession>> {
        let w = self.db.begin_write()?;
        let expired = {
            let mut uploads = w.open_table(UPLOADS)?;
            let mut foreign = w.open_table(FOREIGN)?;
            let mut expired = Vec::new();
            for e in uploads.iter()? {
                let (_, v) = e?;
                let s: UploadSession = dec(v.value())?;
                if now > s.expires_at {
                    expired.push(s);
                }
            }
            for s in &expired {
                uploads.remove(s.id.as_str())?;
                if let Some(f) = &s.foreign_id {
                    foreign.remove(f.as_str())?;
                }
            }
            expired
        };
        w.commit()?;
        Ok(expired)
    }

    // ---- changing files ---------------------------------------------------

    /// Thumbnail bookkeeping. Does nothing for files that are deleted or unknown.
    pub fn set_thumbnail(&self, id: &str, status: ThumbStatus) -> anyhow::Result<Option<FileMeta>> {
        let w = self.db.begin_write()?;
        let out = {
            let mut t = w.open_table(FILES)?;
            let current = t.get(id)?.map(|v| dec::<FileMeta>(v.value())).transpose()?;
            match current {
                Some(mut m) if m.status == FileStatus::Active => {
                    m.thumbnail = status;
                    t.insert(id, enc(&m)?.as_slice())?;
                    Some(m)
                }
                _ => None,
            }
        };
        w.commit()?;
        Ok(out)
    }

    /// Soft delete: the row stays (marked deleted, queued for the purge job); the file disappears from
    /// listings and lookups, and the caller's own id is free for reuse straight away.
    pub fn soft_delete(&self, id: &str, now: u64) -> anyhow::Result<Option<FileMeta>> {
        let w = self.db.begin_write()?;
        let out = {
            let mut files = w.open_table(FILES)?;
            let current = files
                .get(id)?
                .map(|v| dec::<FileMeta>(v.value()))
                .transpose()?;
            match current {
                Some(mut m) if m.status == FileStatus::Active => {
                    w.open_table(BY_PATH)?.remove(m.path_key().as_str())?;
                    folders_adjust(&mut w.open_table(FOLDERS)?, &m.path, m.visibility, -1)?;
                    if let Some(f) = &m.foreign_id {
                        let mut foreign = w.open_table(FOREIGN)?;
                        let owned = foreign
                            .get(f.as_str())?
                            .is_some_and(|v| v.value() == m.id.as_bytes());
                        if owned {
                            foreign.remove(f.as_str())?;
                        }
                    }
                    m.status = FileStatus::Deleted;
                    m.deleted_at = Some(now);
                    files.insert(id, enc(&m)?.as_slice())?;
                    w.open_table(TRASH)?
                        .insert(format!("{now:020}:{id}").as_str(), [].as_slice())?;
                    Some(m)
                }
                _ => None,
            }
        };
        w.commit()?;
        Ok(out)
    }

    /// Soft-deleted files whose retention is over (`deleted_at <= cutoff`), oldest first.
    pub fn due_for_purge(&self, cutoff: u64, limit: usize) -> anyhow::Result<Vec<FileMeta>> {
        let r = self.db.begin_read()?;
        let trash = r.open_table(TRASH)?;
        let files = r.open_table(FILES)?;
        let end = format!("{cutoff:020}:\u{7f}");
        let mut out = Vec::new();
        for e in trash.range::<&str>((Bound::Unbounded, Bound::Included(end.as_str())))? {
            let (k, _) = e?;
            let id = k
                .value()
                .split_once(':')
                .map(|(_, id)| id)
                .unwrap_or_default();
            if let Some(v) = files.get(id)? {
                out.push(dec(v.value())?);
            }
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Final removal of a soft-deleted file's metadata (the caller removes the bytes first).
    pub fn purge(&self, id: &str) -> anyhow::Result<bool> {
        let w = self.db.begin_write()?;
        let removed = {
            let mut files = w.open_table(FILES)?;
            let cur = files
                .get(id)?
                .map(|v| dec::<FileMeta>(v.value()))
                .transpose()?;
            match cur {
                Some(m) if m.status == FileStatus::Deleted => {
                    files.remove(id)?;
                    let key = format!("{:020}:{id}", m.deleted_at.unwrap_or(0));
                    w.open_table(TRASH)?.remove(key.as_str())?;
                    true
                }
                _ => false,
            }
        };
        w.commit()?;
        Ok(removed)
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

    fn session(path: &str, name: &str, vis: Visibility, foreign: Option<&str>) -> UploadSession {
        UploadSession {
            id: paths::new_id(),
            foreign_id: foreign.map(str::to_owned),
            visibility: vis,
            path: path.into(),
            name: name.into(),
            content_type: "text/plain".into(),
            length: 1,
            offset: 1,
            expected_sha256: None,
            created_at: 0,
            expires_at: 100,
        }
    }

    /// reserve + complete in one go
    fn add(s: &Store, path: &str, name: &str, vis: Visibility, foreign: Option<&str>) -> FileMeta {
        let sess = session(path, name, vis, foreign);
        assert_eq!(s.reserve(&sess, 100).unwrap(), Reserve::Ok);
        let mut m = sess.as_meta();
        m.status = FileStatus::Active;
        s.complete_upload(&sess, &m).unwrap();
        m
    }

    #[test]
    fn ids_are_unique_and_released_correctly() {
        let (_d, s) = store();
        let a = add(
            &s,
            "hr",
            "a.pdf",
            Visibility::Private,
            Some("/private/files/a.pdf"),
        );
        assert_eq!(
            s.find_active("/private/files/a.pdf").unwrap().unwrap().id,
            a.id
        );
        assert!(
            s.find_active("private/files/a.pdf").unwrap().is_none(),
            "leading slash is significant"
        );
        assert_eq!(
            s.find_active(&a.id.to_uppercase()).unwrap().unwrap().id,
            a.id,
            "file id in any case"
        );

        // same foreign id again, and the same file id again
        let dup = session(
            "hr",
            "b.pdf",
            Visibility::Private,
            Some("/private/files/a.pdf"),
        );
        assert_eq!(s.reserve(&dup, 100).unwrap(), Reserve::ForeignTaken);
        let mut same = session("hr", "b.pdf", Visibility::Private, None);
        same.id = a.id.clone();
        assert_eq!(s.reserve(&same, 100).unwrap(), Reserve::FileIdTaken);

        // a running upload holds its ids too, and abort releases them
        let up = session("hr", "c.pdf", Visibility::Private, Some("mine"));
        assert_eq!(s.reserve(&up, 100).unwrap(), Reserve::Ok);
        assert_eq!(s.find_upload("mine").unwrap().unwrap().id, up.id);
        assert!(
            s.find_active("mine").unwrap().is_none(),
            "unfinished uploads are not files"
        );
        assert_eq!(
            s.reserve(&session("x", "y", Visibility::Private, Some("mine")), 100)
                .unwrap(),
            Reserve::ForeignTaken
        );
        assert!(s.abort_upload(&up.id).unwrap().is_some());
        assert_eq!(
            s.reserve(&session("x", "y", Visibility::Private, Some("mine")), 100)
                .unwrap(),
            Reserve::Ok
        );

        // soft delete frees the foreign id but keeps the file id taken
        assert!(s.soft_delete(&a.id, 50).unwrap().is_some());
        assert!(s.find_active("/private/files/a.pdf").unwrap().is_none());
        assert!(s.get_active(&a.id).unwrap().is_none());
        assert_eq!(
            s.get_file(&a.id).unwrap().unwrap().status,
            FileStatus::Deleted
        );
        let again = session(
            "hr",
            "a2.pdf",
            Visibility::Private,
            Some("/private/files/a.pdf"),
        );
        assert_eq!(
            s.reserve(&again, 100).unwrap(),
            Reserve::Ok,
            "foreign id reusable after delete"
        );
        let mut reuse = session("hr", "z", Visibility::Private, None);
        reuse.id = a.id.clone();
        assert_eq!(
            s.reserve(&reuse, 100).unwrap(),
            Reserve::FileIdTaken,
            "file id stays reserved until purge"
        );
        assert!(
            s.soft_delete(&a.id, 60).unwrap().is_none(),
            "deleting twice finds nothing"
        );
        assert!(s
            .set_thumbnail(&a.id, ThumbStatus::Ready)
            .unwrap()
            .is_none());
    }

    #[test]
    fn session_cap_and_expiry() {
        let (_d, s) = store();
        assert_eq!(
            s.reserve(&session("a", "1", Visibility::Private, Some("x")), 1)
                .unwrap(),
            Reserve::Ok
        );
        assert_eq!(
            s.reserve(&session("a", "2", Visibility::Private, None), 1)
                .unwrap(),
            Reserve::TooMany
        );
        let expired = s.expire_uploads(101).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(
            s.reserve(&session("a", "3", Visibility::Private, Some("x")), 1)
                .unwrap(),
            Reserve::Ok,
            "ids released"
        );
    }

    #[test]
    fn purge_queue() {
        let (_d, s) = store();
        let a = add(&s, "a", "1", Visibility::Private, None);
        let b = add(&s, "a", "2", Visibility::Private, None);
        s.soft_delete(&a.id, 1000).unwrap();
        s.soft_delete(&b.id, 2000).unwrap();
        assert!(s.due_for_purge(999, 10).unwrap().is_empty());
        let due = s.due_for_purge(1500, 10).unwrap();
        assert_eq!(
            due.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
            vec![a.id.clone()]
        );
        assert_eq!(s.due_for_purge(5000, 10).unwrap().len(), 2);
        assert_eq!(s.due_for_purge(5000, 1).unwrap().len(), 1);
        assert!(s.purge(&a.id).unwrap());
        assert!(!s.purge(&a.id).unwrap());
        assert!(s.get_file(&a.id).unwrap().is_none());
        assert_eq!(s.due_for_purge(5000, 10).unwrap().len(), 1);
        let c = add(&s, "a", "3", Visibility::Private, None);
        assert!(!s.purge(&c.id).unwrap(), "active files are never purged");
    }

    #[test]
    fn browsing() {
        let (_d, s) = store();
        add(&s, "payroll/payslips", "jan.pdf", Visibility::Private, None);
        add(
            &s,
            "payroll/payslips/2026",
            "feb.pdf",
            Visibility::Private,
            None,
        );
        add(
            &s,
            "payroll/employee-pics",
            "vp.jpg",
            Visibility::Public,
            None,
        );
        add(&s, "payroll", "readme.txt", Visibility::Private, None);
        add(&s, "payroll", "A.txt", Visibility::Public, None);
        add(&s, "other", "x", Visibility::Private, None);

        let root = s.list("", None, None, 100).unwrap();
        assert_eq!(
            root.folders
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["other", "payroll"]
        );
        assert!(root.files.is_empty());

        let p = s.list("payroll", None, None, 100).unwrap();
        assert_eq!(
            p.folders
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["payroll/employee-pics", "payroll/payslips"]
        );
        assert_eq!(
            p.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["A.txt", "readme.txt"],
            "by name"
        );

        // visibility filter applies to folders as well
        let pubonly = s
            .list("payroll", Some(Visibility::Public), None, 100)
            .unwrap();
        assert_eq!(
            pubonly
                .folders
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["employee-pics"]
        );
        assert_eq!(pubonly.files.len(), 1);
        let privonly = s
            .list("payroll", Some(Visibility::Private), None, 100)
            .unwrap();
        assert_eq!(
            privonly
                .folders
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["payslips"]
        );

        // paging walks folders, then files, without repeats
        let mut seen = Vec::new();
        let mut cur: Option<Cursor> = None;
        loop {
            let page = s.list("payroll", None, cur.as_ref(), 1).unwrap();
            seen.extend(page.folders.iter().map(|f| format!("d:{}", f.name)));
            seen.extend(page.files.iter().map(|f| format!("f:{}", f.name)));
            match page.next_cursor {
                Some(c) => cur = Some(Cursor::decode(&c.encode()).unwrap()),
                None => break,
            }
        }
        assert_eq!(
            seen,
            ["d:employee-pics", "d:payslips", "f:A.txt", "f:readme.txt"]
        );

        // deleting the last file of a folder removes the folder from the listing
        let only = s
            .list("payroll/employee-pics", None, None, 10)
            .unwrap()
            .files
            .remove(0);
        s.soft_delete(&only.id, 1).unwrap();
        let p = s.list("payroll", None, None, 100).unwrap();
        assert_eq!(
            p.folders
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["payslips"]
        );
        assert!(s
            .list("payroll/employee-pics", None, None, 10)
            .unwrap()
            .files
            .is_empty());
        assert!(Cursor::decode("!!").is_none());
    }
}
