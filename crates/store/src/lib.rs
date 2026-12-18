//! `SQLite` persistence (rusqlite, bundled, WAL).
//!
//! One `Mutex<Connection>` serializes all access: writes are infrequent
//! (refresh cycle, token/override edits) and reads are small, so a
//! single connection is enough for the MVP. A read-only connection pool
//! can replace the mutex later without changing this API. Subscription
//! tokens are stored only as SHA-256 hashes; the plaintext exists once,
//! in the return value of [`Store::issue_token`].

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tvs_mobile_core::{AdultStatus, Source, SourceGroup};
use tvs_mobile_probe::{Liveness, ProbeResult, Vantage};

/// Current unix time in seconds.
#[must_use]
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// SHA-256 of `data`, lowercase hex.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Random lowercase hex string of `bytes` random bytes.
///
/// # Errors
/// Returns a message when the OS RNG fails.
pub fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0_u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| format!("rng: {e}"))?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// Constant-time equality for equal-length strings (hash comparison).
#[must_use]
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Serialize, Deserialize)]
struct SnapshotSource {
    name: String,
    api_url: String,
    status: String,
    #[serde(default)]
    detail_url: Option<String>,
    #[serde(default)]
    site_type: Option<i64>,
    #[serde(default)]
    override_status: Option<String>,
}

/// Metadata for one subscription token. Never carries the plaintext.
#[derive(Debug, Clone)]
pub struct TokenInfo {
    /// Row id.
    pub id: i64,
    /// Scope the token may read: `family`, `adult`, or `all`.
    pub scope: String,
    /// Masked display form derived from the stored hash.
    pub masked: String,
    /// Creation time, unix seconds.
    pub created_at: i64,
    /// Last successful use, unix seconds, when known.
    pub last_used_at: Option<i64>,
    /// Revocation time, unix seconds; `None` while active.
    pub revoked_at: Option<i64>,
}

/// One seed source list, from config file or the admin-managed
/// `seeds` table. `format`/`tier` keep their config spellings
/// (`libretv|lunatv|tvbox|plain`, `non_adult|adult|mixed|unknown`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedRecord {
    /// Unique seed name (referenced by other seeds' `subtract`).
    pub name: String,
    /// Seed document URL.
    pub url: String,
    /// Payload format spelling.
    pub format: String,
    /// Tier spelling.
    pub tier: String,
    /// Name of the seed to diff against, when set.
    pub subtract: Option<String>,
    /// Disabled seeds are kept but not fetched.
    pub enabled: bool,
}

/// Where a merged seed came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedSource {
    /// Declared in the config file.
    Config,
    /// Managed through the admin API (stored in `SQLite`).
    Db,
}

impl SeedSource {
    /// API spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Db => "db",
        }
    }
}

/// Merge config seeds with DB seeds: a DB seed with the same name
/// overrides the config one (so the admin UI can retarget a config
/// seed without editing the file). Order: config order first
/// (overridden in place), then DB-only seeds in DB order.
#[must_use]
pub fn merge_seeds(config: &[SeedRecord], db: &[SeedRecord]) -> Vec<(SeedRecord, SeedSource)> {
    let mut out: Vec<(SeedRecord, SeedSource)> = Vec::new();
    for seed in config {
        match db.iter().find(|d| d.name == seed.name) {
            Some(over) => out.push((over.clone(), SeedSource::Db)),
            None => out.push((seed.clone(), SeedSource::Config)),
        }
    }
    for seed in db {
        if !config.iter().any(|c| c.name == seed.name) {
            out.push((seed.clone(), SeedSource::Db));
        }
    }
    out
}

/// One recorded background job outcome.
#[derive(Debug, Clone)]
pub struct JobInfo {
    /// Job name, e.g. `refresh`.
    pub name: String,
    /// Last run time, unix seconds.
    pub last_run_at: i64,
    /// Human-readable outcome detail.
    pub detail: String,
}

/// The store. See the module docs for the single-connection rationale.
#[derive(Debug)]
pub struct Store {
    conn: Mutex<Connection>,
    /// Last `last_used_at` write per token id, for throttling: a
    /// subscription fetch must not take the global write lock's
    /// database write path more than once a minute per token.
    token_touch: Mutex<HashMap<i64, i64>>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS snapshot (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    groups_json TEXT NOT NULL,
    saved_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS probe_results (
    api_url TEXT NOT NULL,
    vantage TEXT NOT NULL,
    ok INTEGER NOT NULL,
    latency_ms INTEGER,
    bandwidth_bps INTEGER,
    throughput_bps INTEGER,
    ttfb_ms INTEGER,
    error TEXT,
    checked_at INTEGER NOT NULL,
    PRIMARY KEY (api_url, vantage)
);
CREATE TABLE IF NOT EXISTS liveness (
    api_url TEXT NOT NULL,
    vantage TEXT NOT NULL,
    state TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (api_url, vantage)
);
CREATE TABLE IF NOT EXISTS overrides (
    api_url TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tokens (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL,
    hash TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    revoked_at INTEGER
);
CREATE TABLE IF NOT EXISTS seeds (
    name TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    format TEXT NOT NULL,
    tier TEXT NOT NULL DEFAULT 'unknown',
    subtract TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
    name TEXT PRIMARY KEY,
    last_run_at INTEGER NOT NULL,
    detail TEXT NOT NULL
);
";

fn liveness_name(state: Liveness) -> &'static str {
    match state {
        Liveness::Ok => "ok",
        Liveness::Suspect => "suspect",
        Liveness::Unreachable => "unreachable",
    }
}

fn liveness_of(name: &str) -> Liveness {
    match name {
        "suspect" => Liveness::Suspect,
        "unreachable" => Liveness::Unreachable,
        _ => Liveness::Ok,
    }
}

impl Store {
    /// Open (creating if needed) the database at `path`, WAL mode.
    ///
    /// # Errors
    /// Returns a message when the database cannot be opened or migrated.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("open db: {e}"))?;
        Self::init(conn)
    }

    /// In-memory store for tests.
    ///
    /// # Errors
    /// Returns a message when initialization fails.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open db: {e}"))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| format!("wal: {e}"))?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| format!("synchronous: {e}"))?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| format!("schema: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
            token_touch: Mutex::new(HashMap::new()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("store mutex poisoned")
    }

    /// Read a meta value.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>, String> {
        self.lock()
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|e| format!("meta get: {e}"))
    }

    /// Write a meta value.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn meta_set(&self, key: &str, value: &str) -> Result<(), String> {
        self.lock()
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|e| format!("meta set: {e}"))?;
        Ok(())
    }

    /// Persist the aggregated groups as the current snapshot. Member
    /// overrides are stored alongside the classified status so groups
    /// rebuild exactly; the override is set on each source before it
    /// re-enters a group.
    ///
    /// # Errors
    /// Returns a message on serialization or database failure.
    pub fn save_snapshot(&self, groups: &[SourceGroup], now: i64) -> Result<(), String> {
        let snapshot: Vec<Vec<SnapshotSource>> = groups
            .iter()
            .map(|group| {
                group
                    .members()
                    .iter()
                    .map(|source| SnapshotSource {
                        name: source.name().to_owned(),
                        api_url: source.api_url().to_owned(),
                        status: source.classified_status().as_str().to_owned(),
                        detail_url: source.detail_url().map(str::to_owned),
                        site_type: source.site_type(),
                        override_status: source.manual_override().map(|s| s.as_str().to_owned()),
                    })
                    .collect()
            })
            .collect();
        let json = serde_json::to_string(&snapshot).map_err(|e| format!("snapshot json: {e}"))?;
        self.lock()
            .execute(
                "INSERT INTO snapshot (id, groups_json, saved_at) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET groups_json = excluded.groups_json,
                     saved_at = excluded.saved_at",
                params![json, now],
            )
            .map_err(|e| format!("snapshot save: {e}"))?;
        Ok(())
    }

    /// Load the persisted snapshot, if any, with its save time.
    ///
    /// # Errors
    /// Returns a message on database or parse failure.
    pub fn load_snapshot(&self) -> Result<Option<(Vec<SourceGroup>, i64)>, String> {
        let row: Option<(String, i64)> = self
            .lock()
            .query_row(
                "SELECT groups_json, saved_at FROM snapshot WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("snapshot load: {e}"))?;
        let Some((json, saved_at)) = row else {
            return Ok(None);
        };
        let snapshot: Vec<Vec<SnapshotSource>> =
            serde_json::from_str(&json).map_err(|e| format!("snapshot parse: {e}"))?;
        let groups = snapshot
            .into_iter()
            .map(|members| {
                SourceGroup::new(
                    members
                        .into_iter()
                        .map(|member| {
                            let status = AdultStatus::from_name(&member.status)
                                .unwrap_or(AdultStatus::Unknown);
                            let mut source = Source::new(member.name, member.api_url, status);
                            source.set_detail_url(member.detail_url);
                            source.set_site_type(member.site_type);
                            // Override is set before the source re-enters
                            // its group, per the core contract.
                            source.set_manual_override(
                                member
                                    .override_status
                                    .as_deref()
                                    .and_then(AdultStatus::from_name),
                            );
                            source
                        })
                        .collect(),
                )
            })
            .collect();
        Ok(Some((groups, saved_at)))
    }

    /// Record one probe result and advance its liveness state machine.
    /// Returns the new liveness state.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn record_probe(&self, result: &ProbeResult, now: i64) -> Result<Liveness, String> {
        let conn = self.lock();
        let previous: Option<String> = conn
            .query_row(
                "SELECT state FROM liveness WHERE api_url = ?1 AND vantage = ?2",
                params![result.api_url, result.vantage.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("liveness load: {e}"))?;
        let state = liveness_of(previous.as_deref().unwrap_or("ok")).advance(result.ok);
        conn.execute(
            "INSERT INTO probe_results
                 (api_url, vantage, ok, latency_ms, bandwidth_bps, throughput_bps,
                  ttfb_ms, error, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(api_url, vantage) DO UPDATE SET
                 ok = excluded.ok, latency_ms = excluded.latency_ms,
                 bandwidth_bps = excluded.bandwidth_bps,
                 throughput_bps = excluded.throughput_bps,
                 ttfb_ms = excluded.ttfb_ms, error = excluded.error,
                 checked_at = excluded.checked_at",
            params![
                result.api_url,
                result.vantage.0,
                i64::from(result.ok),
                result
                    .latency_ms
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                result
                    .bandwidth_bps
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                result
                    .throughput_bps
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                result.ttfb_ms.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                result.error,
                now,
            ],
        )
        .map_err(|e| format!("probe save: {e}"))?;
        conn.execute(
            "INSERT INTO liveness (api_url, vantage, state, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(api_url, vantage) DO UPDATE SET
                 state = excluded.state, updated_at = excluded.updated_at",
            params![result.api_url, result.vantage.0, liveness_name(state), now],
        )
        .map_err(|e| format!("liveness save: {e}"))?;
        Ok(state)
    }

    /// Latest probe results at one vantage point.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn probe_results(&self, vantage: &str) -> Result<Vec<ProbeResult>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT api_url, ok, latency_ms, bandwidth_bps, throughput_bps,
                        ttfb_ms, error
                 FROM probe_results WHERE vantage = ?1",
            )
            .map_err(|e| format!("probe query: {e}"))?;
        let rows = stmt
            .query_map([vantage], |row| {
                Ok(ProbeResult {
                    api_url: row.get(0)?,
                    vantage: Vantage(vantage.to_owned()),
                    ok: row.get::<_, i64>(1)? != 0,
                    latency_ms: row
                        .get::<_, Option<i64>>(2)?
                        .map(|v| u64::try_from(v).unwrap_or(0)),
                    bandwidth_bps: row
                        .get::<_, Option<i64>>(3)?
                        .map(|v| u64::try_from(v).unwrap_or(0)),
                    throughput_bps: row
                        .get::<_, Option<i64>>(4)?
                        .map(|v| u64::try_from(v).unwrap_or(0)),
                    ttfb_ms: row
                        .get::<_, Option<i64>>(5)?
                        .map(|v| u64::try_from(v).unwrap_or(0)),
                    error: row.get(6)?,
                })
            })
            .map_err(|e| format!("probe query: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("probe rows: {e}"))
    }

    /// Liveness states at one vantage point, by `api_url`.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn liveness_map(&self, vantage: &str) -> Result<HashMap<String, Liveness>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT api_url, state FROM liveness WHERE vantage = ?1")
            .map_err(|e| format!("liveness query: {e}"))?;
        let rows = stmt
            .query_map([vantage], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("liveness query: {e}"))?;
        let mut out = HashMap::new();
        for row in rows {
            let (url, state) = row.map_err(|e| format!("liveness rows: {e}"))?;
            out.insert(url, liveness_of(&state));
        }
        Ok(out)
    }

    /// Set or clear the manual override for one `api_url`.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn set_override(
        &self,
        api_url: &str,
        status: Option<AdultStatus>,
        now: i64,
    ) -> Result<(), String> {
        let conn = self.lock();
        match status {
            Some(status) => conn.execute(
                "INSERT INTO overrides (api_url, status, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(api_url) DO UPDATE SET status = excluded.status,
                     updated_at = excluded.updated_at",
                params![api_url, status.as_str(), now],
            ),
            None => conn.execute("DELETE FROM overrides WHERE api_url = ?1", [api_url]),
        }
        .map_err(|e| format!("override save: {e}"))?;
        Ok(())
    }

    /// All manual overrides by `api_url`.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn overrides(&self) -> Result<HashMap<String, AdultStatus>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT api_url, status FROM overrides")
            .map_err(|e| format!("override query: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("override query: {e}"))?;
        let mut out = HashMap::new();
        for row in rows {
            let (url, status) = row.map_err(|e| format!("override rows: {e}"))?;
            if let Some(status) = AdultStatus::from_name(&status) {
                out.insert(url, status);
            }
        }
        Ok(out)
    }

    /// Issue a subscription token for `scope` (`family`/`adult`/`all`).
    /// Returns the row id and the plaintext token, shown exactly once;
    /// only its SHA-256 hash is stored.
    ///
    /// # Errors
    /// Returns a message for an unknown scope, RNG, or database failure.
    pub fn issue_token(&self, scope: &str, now: i64) -> Result<(i64, String), String> {
        if !matches!(scope, "family" | "adult" | "all") {
            return Err(format!("unknown token scope {scope:?}"));
        }
        let token = format!("tvs_{}", random_hex(24)?);
        let conn = self.lock();
        conn.execute(
            "INSERT INTO tokens (scope, hash, created_at) VALUES (?1, ?2, ?3)",
            params![scope, sha256_hex(token.as_bytes()), now],
        )
        .map_err(|e| format!("token issue: {e}"))?;
        Ok((conn.last_insert_rowid(), token))
    }

    /// Verify a presented token for exactly `scope`. Hash comparison is
    /// constant-time over every active token of that scope.
    ///
    /// # Errors
    /// Returns a message on database failure.
    ///
    /// # Panics
    /// Panics if an internal mutex is poisoned.
    pub fn verify_token(&self, token: &str, scope: &str, now: i64) -> Result<bool, String> {
        let presented = sha256_hex(token.as_bytes());
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, hash FROM tokens
                 WHERE scope = ?1 AND revoked_at IS NULL",
            )
            .map_err(|e| format!("token query: {e}"))?;
        let rows = stmt
            .query_map([scope], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("token query: {e}"))?;
        let mut matched: Option<i64> = None;
        for row in rows {
            let (id, hash) = row.map_err(|e| format!("token rows: {e}"))?;
            if ct_eq(&presented, &hash) {
                matched = Some(id);
            }
        }
        drop(stmt);
        if let Some(id) = matched {
            let due = {
                let mut touch = self.token_touch.lock().expect("token touch mutex");
                if touch.get(&id).is_some_and(|last| now - last < 60) {
                    false
                } else {
                    touch.insert(id, now);
                    true
                }
            };
            if due {
                conn.execute(
                    "UPDATE tokens SET last_used_at = ?1 WHERE id = ?2",
                    params![now, id],
                )
                .map_err(|e| format!("token touch: {e}"))?;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Token metadata list (masked, no plaintext or full hash).
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn list_tokens(&self) -> Result<Vec<TokenInfo>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, scope, hash, created_at, last_used_at, revoked_at
                 FROM tokens ORDER BY id",
            )
            .map_err(|e| format!("token list: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let hash: String = row.get(2)?;
                Ok(TokenInfo {
                    id: row.get(0)?,
                    scope: row.get(1)?,
                    masked: format!("tvs_••••{}", &hash[..4.min(hash.len())]),
                    created_at: row.get(3)?,
                    last_used_at: row.get(4)?,
                    revoked_at: row.get(5)?,
                })
            })
            .map_err(|e| format!("token list: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("token rows: {e}"))
    }

    /// Revoke a token by id. Returns whether an active token was revoked.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn revoke_token(&self, id: i64, now: i64) -> Result<bool, String> {
        let changed = self
            .lock()
            .execute(
                "UPDATE tokens SET revoked_at = ?1
                 WHERE id = ?2 AND revoked_at IS NULL",
                params![now, id],
            )
            .map_err(|e| format!("token revoke: {e}"))?;
        Ok(changed > 0)
    }

    /// Admin-managed seeds, in creation order.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn list_seeds(&self) -> Result<Vec<SeedRecord>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT name, url, format, tier, subtract, enabled
                 FROM seeds ORDER BY created_at, name",
            )
            .map_err(|e| format!("seed query: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SeedRecord {
                    name: row.get(0)?,
                    url: row.get(1)?,
                    format: row.get(2)?,
                    tier: row.get(3)?,
                    subtract: row.get(4)?,
                    enabled: row.get::<_, i64>(5)? != 0,
                })
            })
            .map_err(|e| format!("seed query: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("seed rows: {e}"))
    }

    /// Insert or replace an admin-managed seed by name.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn upsert_seed(&self, seed: &SeedRecord, now: i64) -> Result<(), String> {
        self.lock()
            .execute(
                "INSERT INTO seeds (name, url, format, tier, subtract, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(name) DO UPDATE SET url = excluded.url,
                     format = excluded.format, tier = excluded.tier,
                     subtract = excluded.subtract, enabled = excluded.enabled",
                params![
                    seed.name,
                    seed.url,
                    seed.format,
                    seed.tier,
                    seed.subtract,
                    i64::from(seed.enabled),
                    now
                ],
            )
            .map_err(|e| format!("seed save: {e}"))?;
        Ok(())
    }

    /// Delete an admin-managed seed. Returns false when absent.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn delete_seed(&self, name: &str) -> Result<bool, String> {
        let changed = self
            .lock()
            .execute("DELETE FROM seeds WHERE name = ?1", [name])
            .map_err(|e| format!("seed delete: {e}"))?;
        Ok(changed > 0)
    }

    /// Record a job outcome.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn record_job(&self, name: &str, detail: &str, now: i64) -> Result<(), String> {
        self.lock()
            .execute(
                "INSERT INTO jobs (name, last_run_at, detail) VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET last_run_at = excluded.last_run_at,
                     detail = excluded.detail",
                params![name, now, detail],
            )
            .map_err(|e| format!("job save: {e}"))?;
        Ok(())
    }

    /// Recorded job outcomes.
    ///
    /// # Errors
    /// Returns a message on database failure.
    pub fn jobs(&self) -> Result<Vec<JobInfo>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT name, last_run_at, detail FROM jobs ORDER BY name")
            .map_err(|e| format!("job query: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(JobInfo {
                    name: row.get(0)?,
                    last_run_at: row.get(1)?,
                    detail: row.get(2)?,
                })
            })
            .map_err(|e| format!("job query: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("job rows: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(name: &str, url: &str, status: AdultStatus) -> SourceGroup {
        SourceGroup::single(Source::new(name, url, status))
    }

    #[test]
    fn snapshot_roundtrip_preserves_override_and_fields() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.load_snapshot().unwrap().is_none());
        let mut source = Source::new("clean", "https://a.invalid/api", AdultStatus::Unknown);
        source.set_detail_url(Some("https://a.invalid/".to_owned()));
        source.set_site_type(Some(0));
        source.set_manual_override(Some(AdultStatus::NonAdult));
        let groups = vec![
            SourceGroup::single(source),
            group("adult", "https://b.invalid/api", AdultStatus::AdultOnly),
        ];
        store.save_snapshot(&groups, 100).unwrap();
        let (loaded, saved_at) = store.load_snapshot().unwrap().unwrap();
        assert_eq!(saved_at, 100);
        assert_eq!(loaded, groups);
        assert!(loaded[0].family().is_some());
    }

    #[test]
    fn override_roundtrip_and_clear() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_override("https://a.invalid/api", Some(AdultStatus::Mixed), 1)
            .unwrap();
        assert_eq!(
            store.overrides().unwrap().get("https://a.invalid/api"),
            Some(&AdultStatus::Mixed)
        );
        store
            .set_override("https://a.invalid/api", None, 2)
            .unwrap();
        assert_eq!(store.overrides().unwrap().len(), 0);
    }

    #[test]
    fn token_issue_verify_scope_and_revoke() {
        let store = Store::open_in_memory().unwrap();
        let (id, token) = store.issue_token("family", 10).unwrap();
        assert!(store.verify_token(&token, "family", 11).unwrap());
        // Scope isolation: a family token never reads adult/all.
        assert!(!store.verify_token(&token, "adult", 11).unwrap());
        assert!(!store.verify_token(&token, "all", 11).unwrap());
        assert!(!store.verify_token("tvs_wrong", "family", 11).unwrap());
        let listed = store.list_tokens().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].masked.contains(&token[4..12]));
        assert_eq!(listed[0].last_used_at, Some(11));
        // Throttled: a use 30s later does not rewrite last_used_at;
        // after a minute it does.
        assert!(store.verify_token(&token, "family", 41).unwrap());
        assert_eq!(store.list_tokens().unwrap()[0].last_used_at, Some(11));
        assert!(store.verify_token(&token, "family", 71).unwrap());
        assert_eq!(store.list_tokens().unwrap()[0].last_used_at, Some(71));
        assert!(store.revoke_token(id, 12).unwrap());
        assert!(!store.verify_token(&token, "family", 13).unwrap());
        assert!(!store.revoke_token(id, 14).unwrap());
        assert!(store.issue_token("bogus", 15).is_err());
    }

    #[test]
    fn seed_crud_and_merge_override() {
        let store = Store::open_in_memory().unwrap();
        let seed = |name: &str, url: &str| SeedRecord {
            name: name.to_owned(),
            url: url.to_owned(),
            format: "lunatv".to_owned(),
            tier: "unknown".to_owned(),
            subtract: None,
            enabled: true,
        };
        store
            .upsert_seed(&seed("a", "https://a.invalid/x"), 1)
            .unwrap();
        store
            .upsert_seed(&seed("b", "https://b.invalid/x"), 2)
            .unwrap();
        store
            .upsert_seed(&seed("a", "https://a2.invalid/x"), 3)
            .unwrap();
        let listed = store.list_seeds().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].url, "https://a2.invalid/x");
        let config = vec![
            seed("a", "https://config.invalid/x"),
            seed("c", "https://c.invalid/x"),
        ];
        let merged = merge_seeds(&config, &listed);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].0.url, "https://a2.invalid/x");
        assert_eq!(merged[0].1, SeedSource::Db);
        assert_eq!(merged[1].1, SeedSource::Config);
        assert_eq!(merged[2].0.name, "b");
        assert!(store.delete_seed("a").unwrap());
        assert!(!store.delete_seed("a").unwrap());
        assert_eq!(store.list_seeds().unwrap().len(), 1);
    }

    #[test]
    fn probe_record_advances_liveness() {
        let store = Store::open_in_memory().unwrap();
        let mut result = ProbeResult {
            api_url: "https://a.invalid/api".to_owned(),
            vantage: Vantage("oci".to_owned()),
            ok: false,
            latency_ms: None,
            bandwidth_bps: None,
            throughput_bps: None,
            ttfb_ms: None,
            error: Some("down".to_owned()),
        };
        assert_eq!(store.record_probe(&result, 1).unwrap(), Liveness::Suspect);
        assert_eq!(
            store.record_probe(&result, 2).unwrap(),
            Liveness::Unreachable
        );
        result.ok = true;
        result.error = None;
        result.latency_ms = Some(42);
        assert_eq!(store.record_probe(&result, 3).unwrap(), Liveness::Ok);
        let results = store.probe_results("oci").unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].ok);
        assert_eq!(results[0].latency_ms, Some(42));
        assert_eq!(
            store
                .liveness_map("oci")
                .unwrap()
                .get("https://a.invalid/api"),
            Some(&Liveness::Ok)
        );
        // Other vantages stay untouched.
        assert_eq!(store.probe_results("home").unwrap().len(), 0);
    }

    #[test]
    fn meta_and_jobs_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        store.meta_set("admin_token_hash", "abc").unwrap();
        assert_eq!(
            store.meta_get("admin_token_hash").unwrap().as_deref(),
            Some("abc")
        );
        store.record_job("refresh", "ok: 3 groups", 5).unwrap();
        let jobs = store.jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].detail, "ok: 3 groups");
    }
}
