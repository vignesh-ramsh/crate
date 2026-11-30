//! Temporary download links in Redis / Valkey.
//!
//! One hash per link, keyed by the SHA-256 of the token (the token itself is
//! never stored, so a Redis dump contains no usable URLs):
//!
//! ```text
//! <prefix>link:<sha256(token)>   HASH  data=<LinkRecord json>  once=0|1  [fp=<client fingerprint>]
//!                                TTL   = link TTL; after a bound claim = resume window
//! ```
//!
//! Expiry is Redis's native key TTL: there is nothing to garbage-collect.
//! Redemption is a single Lua script, so check-and-claim is atomic even with
//! many app instances sharing one Redis.

use redis::{aio::ConnectionManager, AsyncCommands, Script};
use serde::{Deserialize, Serialize};

use crate::config::OneTimeMode;

/// Which rendition of the file a link serves. Fixed when the link is
/// created: a thumbnail link can never be turned into an original download.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "variant", rename_all = "lowercase")]
pub enum Variant {
    Original,
    Thumbnail { size: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    #[default]
    Attachment,
    Inline,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkRecord {
    pub file_id: String,
    #[serde(flatten)]
    pub variant: Variant,
    /// Chosen when the link was created; `None` = show in the browser when the type is safe to.
    #[serde(default)]
    pub disposition: Option<Disposition>,
    pub one_time: bool,
    pub expires_at: u64,
}

/// Returns the record if the request may be served, nil otherwise.
/// KEYS[1] link key. ARGV: mode ("strict"|"bound"), fingerprint, window secs, consume ("1"|"0").
const REDEEM_LUA: &str = r#"
local v = redis.call('HMGET', KEYS[1], 'data', 'once', 'fp')
local data, once, fp = v[1], v[2], v[3]
if not data then return false end
if once ~= '1' then return data end
if fp then
  if fp == ARGV[2] then return data end
  return false
end
if ARGV[4] ~= '1' then return data end
if ARGV[1] == 'strict' then
  redis.call('DEL', KEYS[1])
  return data
end
redis.call('HSET', KEYS[1], 'fp', ARGV[2])
redis.call('EXPIRE', KEYS[1], tonumber(ARGV[3]))
return data
"#;

#[derive(Clone)]
pub struct LinkStore {
    conn: ConnectionManager,
    prefix: String,
    redeem: Script,
}

impl LinkStore {
    pub async fn connect(url: &str, prefix: &str) -> anyhow::Result<Self> {
        let client =
            redis::Client::open(url).map_err(|e| anyhow::anyhow!("invalid redis_url: {e}"))?;
        // Bounded timeouts: a hung Redis must fail requests fast (503), not stall them.
        let config = redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(std::time::Duration::from_secs(2))
            .set_response_timeout(std::time::Duration::from_secs(2))
            .set_number_of_retries(2);
        // The manager retries forever on its own; fail startup fast instead.
        let mut conn = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ConnectionManager::new_with_config(client, config),
        )
        .await
        .map_err(|_| anyhow::anyhow!("cannot connect to Redis/Valkey: timed out"))?
        .map_err(|e| anyhow::anyhow!("cannot connect to Redis/Valkey: {e}"))?;
        let _: String = redis::cmd("PING").query_async(&mut conn).await?;
        Ok(Self {
            conn,
            prefix: prefix.to_owned(),
            redeem: Script::new(REDEEM_LUA),
        })
    }

    fn key(&self, hash: &str) -> String {
        format!("{}link:{hash}", self.prefix)
    }

    pub async fn put(&self, hash: &str, rec: &LinkRecord, ttl_secs: u64) -> redis::RedisResult<()> {
        let key = self.key(hash);
        let data = serde_json::to_string(rec).expect("serialisable");
        let mut conn = self.conn.clone();
        redis::pipe()
            .atomic()
            .hset_multiple(
                &key,
                &[
                    ("data", data.as_str()),
                    ("once", if rec.one_time { "1" } else { "0" }),
                ],
            )
            .ignore()
            .expire(&key, ttl_secs as i64)
            .ignore()
            .query_async(&mut conn)
            .await
    }

    /// See the module docs. `consume = false` (HEAD) never claims or deletes.
    pub async fn redeem(
        &self,
        hash: &str,
        mode: OneTimeMode,
        fingerprint: &str,
        window_secs: u64,
        consume: bool,
    ) -> redis::RedisResult<Option<LinkRecord>> {
        let mut conn = self.conn.clone();
        let data: Option<String> = self
            .redeem
            .key(self.key(hash))
            .arg(match mode {
                OneTimeMode::Strict => "strict",
                OneTimeMode::Bound => "bound",
            })
            .arg(fingerprint)
            .arg(window_secs)
            .arg(if consume { "1" } else { "0" })
            .invoke_async(&mut conn)
            .await?;
        // A record we cannot parse is treated as absent (fail closed).
        Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
    }

    /// Read-only look at a link, for the status endpoint: never claims or consumes it.
    /// Returns the record, whether a client has claimed it, and the seconds left.
    pub async fn inspect(&self, hash: &str) -> redis::RedisResult<Option<(LinkRecord, bool, i64)>> {
        let mut conn = self.conn.clone();
        let key = self.key(hash);
        let (fields, ttl): (Vec<Option<String>>, i64) = redis::pipe()
            .cmd("HMGET")
            .arg(&key)
            .arg("data")
            .arg("fp")
            .cmd("TTL")
            .arg(&key)
            .query_async(&mut conn)
            .await?;
        let Some(data) = fields.first().cloned().flatten() else {
            return Ok(None);
        };
        let claimed = fields.get(1).is_some_and(|f| f.is_some());
        Ok(serde_json::from_str(&data)
            .ok()
            .map(|rec| (rec, claimed, ttl.max(0))))
    }

    pub async fn revoke(&self, hash: &str) -> redis::RedisResult<bool> {
        let mut conn = self.conn.clone();
        let n: i64 = conn.del(self.key(hash)).await?;
        Ok(n > 0)
    }

    pub async fn ping(&self) -> redis::RedisResult<()> {
        let mut conn = self.conn.clone();
        let _: String = redis::cmd("PING").query_async(&mut conn).await?;
        Ok(())
    }
}
