//! Metadata store on top of `redb` (embedded, pure-Rust, ACID, single file).
//!
//! Tables (all values are JSON):
//!
//! | table        | key                                  | value           |
//! |--------------|--------------------------------------|-----------------|
//! | `files`      | file id                              | [`FileMeta`]    |
//! | `path_index` | `<visibility>/<logical path>/<id>`   | empty           |
//! | `tokens`     | SHA-256(token) hex                   | [`TokenRecord`] |
//! | `uploads`    | upload id                            | [`UploadSession`] |
//!
//! Only the *hash* of a download token is stored, so a copy of the database
//! does not contain usable links. redb has a single writer, so "check then
//! claim" for a one-time token inside one write transaction is race-free.
//!
//! All methods block; async callers go through [`Store::run`].

use std::{path::Path, sync::Arc};

use anyhow::Context;
use redb::{Database, ReadableTable, TableDefinition};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::paths::{self, Visibility};

const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const PATH_INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("path_index");
const TOKENS: TableDefinition<&str, &[u8]> = TableDefinition::new("tokens");
const UPLOADS: TableDefinition<&str, &[u8]> = TableDefinition::new("uploads");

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
}

impl FileMeta {
    pub fn rel_uri(&self) -> String {
        paths::relative_file_uri(self.visibility, &self.path, &self.id)
    }

    fn index_key(&self) -> String {
        format!("{}/{}/{}", self.visibility.as_str(), self.path, self.id)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    #[default]
    Attachment,
    Inline,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub file_id: String,
    pub disposition: Disposition,
    /// The link must be *first used* before this instant.
    pub expires_at: u64,
    pub claim: Option<Claim>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub fingerprint: String,
    pub claimed_at: u64,
    /// The claiming client may re-request (resume) until this instant.
    pub until: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum ClaimPolicy {
    Strict,
    Bound { window_secs: u64 },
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

#[derive(Debug, Default)]
pub struct GcReport {
    pub tokens_removed: usize,
    pub expired_uploads: Vec<UploadSession>,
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
            w.open_table(TOKENS)?;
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

    /// Lists files under a logical path. Non-recursive by default (direct
    /// children only). Uses a prefix range scan on `path_index`.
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

    // ---- tokens -----------------------------------------------------------

    pub fn put_token(&self, hash: &str, rec: &TokenRecord) -> anyhow::Result<()> {
        let w = self.db.begin_write()?;
        w.open_table(TOKENS)?.insert(hash, enc(rec)?.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Redeems a download token.
    ///
    /// * unclaimed + not expired → `consume` decides: claim it (bound) or
    ///   delete it (strict). With `consume = false` (HEAD) it is only checked.
    /// * claimed → allowed only for the same fingerprint inside the window.
    ///
    /// Returns `None` for unknown, expired, consumed or foreign tokens; the
    /// caller answers all of these with the same 404.
    pub fn claim_token(
        &self,
        hash: &str,
        fingerprint: &str,
        now: u64,
        policy: ClaimPolicy,
        consume: bool,
    ) -> anyhow::Result<Option<TokenRecord>> {
        // Fast path: already claimed by this client. Read-only, no fsync.
        {
            let r = self.db.begin_read()?;
            let t = r.open_table(TOKENS)?;
            let Some(v) = t.get(hash)? else {
                return Ok(None);
            };
            let rec: TokenRecord = dec(v.value())?;
            match &rec.claim {
                Some(c) => {
                    let ok = c.fingerprint == fingerprint && now <= c.until;
                    return Ok(ok.then_some(rec));
                }
                None if now > rec.expires_at => return Ok(None),
                None if !consume => return Ok(Some(rec)),
                None => {}
            }
        }

        // Slow path: first use. Re-check inside the single-writer transaction
        // so two concurrent first requests cannot both win.
        let w = self.db.begin_write()?;
        let result = {
            let mut t = w.open_table(TOKENS)?;
            let current = t
                .get(hash)?
                .map(|v| dec::<TokenRecord>(v.value()))
                .transpose()?;
            match current {
                Some(mut rec) if rec.claim.is_none() && now <= rec.expires_at => match policy {
                    ClaimPolicy::Strict => {
                        t.remove(hash)?;
                        Some(rec)
                    }
                    ClaimPolicy::Bound { window_secs } => {
                        rec.claim = Some(Claim {
                            fingerprint: fingerprint.to_owned(),
                            claimed_at: now,
                            until: now.saturating_add(window_secs),
                        });
                        t.insert(hash, enc(&rec)?.as_slice())?;
                        Some(rec)
                    }
                },
                _ => None,
            }
        };
        w.commit()?;
        Ok(result)
    }

    // ---- uploads ----------------------------------------------------------

    pub fn put_upload(&self, s: &UploadSession) -> anyhow::Result<()> {
        let w = self.db.begin_write()?;
        w.open_table(UPLOADS)?
            .insert(s.id.as_str(), enc(s)?.as_slice())?;
        w.commit()?;
        Ok(())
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

    // ---- housekeeping -----------------------------------------------------

    pub fn gc(&self, now: u64) -> anyhow::Result<GcReport> {
        let mut report = GcReport::default();
        let w = self.db.begin_write()?;
        {
            let mut tokens = w.open_table(TOKENS)?;
            let mut dead = Vec::new();
            for entry in tokens.iter()? {
                let (k, v) = entry?;
                let rec: TokenRecord = dec(v.value())?;
                let expired = match &rec.claim {
                    Some(c) => now > c.until,
                    None => now > rec.expires_at,
                };
                if expired {
                    dead.push(k.value().to_owned());
                }
            }
            for k in &dead {
                tokens.remove(k.as_str())?;
            }
            report.tokens_removed = dead.len();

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
            report.expired_uploads = expired;
        }
        w.commit()?;
        Ok(report)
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
    fn token_lifecycle() {
        let (_d, s) = store();
        let rec = TokenRecord {
            file_id: "f".into(),
            disposition: Disposition::Attachment,
            expires_at: 100,
            claim: None,
        };
        let bound = ClaimPolicy::Bound { window_secs: 50 };

        s.put_token("h", &rec).unwrap();
        assert!(
            s.claim_token("h", "fp1", 10, bound, false)
                .unwrap()
                .is_some(),
            "HEAD does not claim"
        );
        assert!(
            s.claim_token("h", "fp1", 10, bound, true)
                .unwrap()
                .is_some(),
            "first GET claims"
        );
        assert!(
            s.claim_token("h", "fp1", 30, bound, true)
                .unwrap()
                .is_some(),
            "same client resumes"
        );
        assert!(
            s.claim_token("h", "fp2", 30, bound, true)
                .unwrap()
                .is_none(),
            "other client refused"
        );
        assert!(
            s.claim_token("h", "fp1", 61, bound, true)
                .unwrap()
                .is_none(),
            "window closed"
        );

        s.put_token("s", &rec).unwrap();
        assert!(s
            .claim_token("s", "fp1", 10, ClaimPolicy::Strict, true)
            .unwrap()
            .is_some());
        assert!(
            s.claim_token("s", "fp1", 10, ClaimPolicy::Strict, true)
                .unwrap()
                .is_none(),
            "strict is single use"
        );

        s.put_token("e", &rec).unwrap();
        assert!(
            s.claim_token("e", "fp1", 101, bound, true)
                .unwrap()
                .is_none(),
            "unused link expired"
        );
        assert_eq!(s.gc(200).unwrap().tokens_removed, 2);
    }
}
