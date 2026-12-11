//! V-max Server storage: one SQLite file (WAL) in the data folder.
//!
//! Holds accounts, browser sessions (hashed tokens), invites (hashed tokens), encrypted provider
//! keys, the model-call ledger used for budgets, conversation titles, runtime settings and the
//! admin action log. Nothing here is readable by the agent: the data folder is never mounted into
//! a sandbox.

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;

pub struct Db(Mutex<Connection>);

/// A valid link: (kind, username, role, user id for a password reset).
pub type Invite = (String, String, String, Option<i64>);

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Start of the current calendar month (UTC), as a unix time.
pub fn month_start() -> i64 {
    use chrono::{Datelike, TimeZone};
    let n = chrono::Utc::now();
    chrono::Utc
        .with_ymd_and_hms(n.year(), n.month(), 1, 0, 0, 0)
        .single()
        .map(|t| t.timestamp())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub name: String,
    pub role: String,
    pub active: bool,
    pub key_mode: String,
    pub budget_usd: Option<f64>,
    pub created: i64,
    pub last_login: Option<i64>,
}

impl User {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS users (
  id INTEGER PRIMARY KEY,
  username TEXT NOT NULL UNIQUE COLLATE NOCASE,
  name TEXT NOT NULL DEFAULT '',
  role TEXT NOT NULL DEFAULT 'member',
  active INTEGER NOT NULL DEFAULT 1,
  pw_hash TEXT,
  key_mode TEXT NOT NULL DEFAULT 'org',
  budget_usd REAL,
  created INTEGER NOT NULL,
  last_login INTEGER
);
CREATE TABLE IF NOT EXISTS web_sessions (
  token_hash TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created INTEGER NOT NULL,
  expires INTEGER NOT NULL,
  ip TEXT
);
CREATE TABLE IF NOT EXISTS invites (
  token_hash TEXT PRIMARY KEY,
  kind TEXT NOT NULL,              -- 'invite' (new account) or 'reset' (set a new password)
  username TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'member',
  user_id INTEGER,
  created_by INTEGER,
  created INTEGER NOT NULL,
  expires INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS keys (
  owner INTEGER NOT NULL,          -- 0 = organisation key, otherwise a user id
  provider TEXT NOT NULL,
  nonce BLOB NOT NULL,
  ct BLOB NOT NULL,
  hint TEXT NOT NULL,
  updated INTEGER NOT NULL,
  PRIMARY KEY (owner, provider)
);
CREATE TABLE IF NOT EXISTS ledger (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  user_id INTEGER NOT NULL,
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  key_mode TEXT NOT NULL,
  status INTEGER NOT NULL,
  ms INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  cache_write_tokens INTEGER NOT NULL DEFAULT 0,
  cost_usd REAL NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS ledger_user_ts ON ledger(user_id, ts);
CREATE TABLE IF NOT EXISTS conversations (
  id TEXT NOT NULL,
  user_id INTEGER NOT NULL,
  project TEXT NOT NULL DEFAULT '',
  title TEXT NOT NULL DEFAULT '',
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  PRIMARY KEY (user_id, id)
);
CREATE TABLE IF NOT EXISTS cli_tokens (
  id INTEGER PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  name TEXT NOT NULL DEFAULT '',
  created INTEGER NOT NULL,
  expires INTEGER NOT NULL,
  last_used INTEGER
);
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_log (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  actor TEXT NOT NULL,
  action TEXT NOT NULL,
  target TEXT NOT NULL DEFAULT '',
  detail TEXT NOT NULL DEFAULT ''
);
"#;

fn user_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: r.get(0)?,
        username: r.get(1)?,
        name: r.get(2)?,
        role: r.get(3)?,
        active: r.get::<_, i64>(4)? != 0,
        key_mode: r.get(5)?,
        budget_usd: r.get(6)?,
        created: r.get(7)?,
        last_login: r.get(8)?,
    })
}

const USER_COLS: &str =
    "id, username, name, role, active, key_mode, budget_usd, created, last_login";

pub fn valid_username(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 64
        && u.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
        && !u.starts_with(['.', '-'])
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let c = Connection::open(path)?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;",
        )?;
        c.execute_batch(SCHEMA)?;
        // Columns added after 0.11 (ignored when they exist).
        let _ = c.execute("ALTER TABLE users ADD COLUMN sso_sub TEXT", []);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [
                path.to_path_buf(),
                path.with_extension("db-wal"),
                path.with_extension("db-shm"),
            ] {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
        }
        Ok(Db(Mutex::new(c)))
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ── settings ──

    pub fn setting(&self, key: &str) -> Option<Value> {
        self.c()
            .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn set_setting(&self, key: &str, v: &Value) -> Result<()> {
        self.c().execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, v.to_string()],
        )?;
        Ok(())
    }

    // ── users ──

    pub fn user_count(&self) -> Result<i64> {
        Ok(self
            .c()
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?)
    }

    pub fn create_user(
        &self,
        username: &str,
        name: &str,
        role: &str,
        pw_hash: &str,
        key_mode: &str,
    ) -> Result<i64> {
        if !valid_username(username) {
            return Err(anyhow!(
                "usernames use letters, digits and . _ - @ (up to 64 characters)"
            ));
        }
        let c = self.c();
        c.execute(
            "INSERT INTO users(username, name, role, pw_hash, key_mode, created) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![username, name, role, pw_hash, key_mode, now()],
        )
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => {
                anyhow!("the username '{username}' is taken")
            }
            e => e.into(),
        })?;
        Ok(c.last_insert_rowid())
    }

    pub fn user(&self, id: i64) -> Result<Option<User>> {
        Ok(self
            .c()
            .query_row(
                &format!("SELECT {USER_COLS} FROM users WHERE id=?1"),
                [id],
                user_from,
            )
            .optional()?)
    }

    pub fn user_by_name(&self, username: &str) -> Result<Option<(User, Option<String>)>> {
        Ok(self
            .c()
            .query_row(
                &format!("SELECT {USER_COLS}, pw_hash FROM users WHERE username=?1"),
                [username],
                |r| Ok((user_from(r)?, r.get::<_, Option<String>>(9)?)),
            )
            .optional()?)
    }

    pub fn users(&self) -> Result<Vec<User>> {
        let c = self.c();
        let mut st = c.prepare(&format!(
            "SELECT {USER_COLS} FROM users ORDER BY username COLLATE NOCASE"
        ))?;
        let v = st
            .query_map([], user_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn active_admins(&self) -> Result<i64> {
        Ok(self.c().query_row(
            "SELECT COUNT(*) FROM users WHERE role='admin' AND active=1",
            [],
            |r| r.get(0),
        )?)
    }

    /// The single-sign-on subject an account is bound to, if any.
    pub fn sso_sub(&self, id: i64) -> Option<String> {
        self.c()
            .query_row("SELECT sso_sub FROM users WHERE id=?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn bind_sso(&self, id: i64, sub: &str) -> Result<()> {
        self.c().execute(
            "UPDATE users SET sso_sub=?1 WHERE id=?2 AND sso_sub IS NULL",
            params![sub, id],
        )?;
        Ok(())
    }

    /// Forget sign-in bindings (one account, or all), so the next single sign-on binds afresh.
    /// For moving to another sign-in provider; matching is then by email address.
    pub fn clear_sso(&self, id: Option<i64>) -> Result<usize> {
        Ok(match id {
            Some(i) => self
                .c()
                .execute("UPDATE users SET sso_sub=NULL WHERE id=?1", [i])?,
            None => self.c().execute("UPDATE users SET sso_sub=NULL", [])?,
        })
    }

    pub fn set_password(&self, id: i64, pw_hash: &str) -> Result<()> {
        let c = self.c();
        c.execute(
            "UPDATE users SET pw_hash=?1 WHERE id=?2",
            params![pw_hash, id],
        )?;
        // A new password signs out every browser.
        c.execute("DELETE FROM web_sessions WHERE user_id=?1", [id])?;
        Ok(())
    }

    pub fn update_user(&self, id: i64, patch: &Value) -> Result<()> {
        let c = self.c();
        if let Some(n) = patch["name"].as_str() {
            c.execute(
                "UPDATE users SET name=?1 WHERE id=?2",
                params![n.trim(), id],
            )?;
        }
        if let Some(r) = patch["role"].as_str() {
            if !matches!(r, "admin" | "member") {
                return Err(anyhow!("role must be admin or member"));
            }
            c.execute("UPDATE users SET role=?1 WHERE id=?2", params![r, id])?;
        }
        if let Some(a) = patch["active"].as_bool() {
            c.execute(
                "UPDATE users SET active=?1 WHERE id=?2",
                params![a as i64, id],
            )?;
            if !a {
                c.execute("DELETE FROM web_sessions WHERE user_id=?1", [id])?;
                c.execute("DELETE FROM cli_tokens WHERE user_id=?1", [id])?;
            }
        }
        if let Some(k) = patch["key_mode"].as_str() {
            if !matches!(k, "org" | "own") {
                return Err(anyhow!("key_mode must be org or own"));
            }
            c.execute("UPDATE users SET key_mode=?1 WHERE id=?2", params![k, id])?;
        }
        if let Some(b) = patch.get("budget_usd") {
            let v = if b.is_null() {
                None
            } else {
                Some(
                    b.as_f64()
                        .filter(|x| *x >= 0.0)
                        .ok_or_else(|| anyhow!("budget must be a number ≥ 0 or empty"))?,
                )
            };
            c.execute("UPDATE users SET budget_usd=?1 WHERE id=?2", params![v, id])?;
        }
        Ok(())
    }

    pub fn touch_login(&self, id: i64) {
        let _ = self.c().execute(
            "UPDATE users SET last_login=?1 WHERE id=?2",
            params![now(), id],
        );
    }

    // ── browser sessions ──

    pub fn add_web_session(&self, token_hash: &str, user: i64, ttl: i64, ip: &str) -> Result<()> {
        let c = self.c();
        c.execute("DELETE FROM web_sessions WHERE expires < ?1", [now()])?;
        c.execute(
            "INSERT INTO web_sessions(token_hash, user_id, created, expires, ip) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![token_hash, user, now(), now() + ttl, ip],
        )?;
        Ok(())
    }

    pub fn web_session_user(&self, token_hash: &str) -> Result<Option<User>> {
        Ok(self
            .c()
            .query_row(
                &format!(
                    "SELECT u.{} FROM web_sessions s JOIN users u ON u.id = s.user_id \
                     WHERE s.token_hash=?1 AND s.expires > ?2 AND u.active = 1",
                    USER_COLS.replace(", ", ", u.")
                ),
                params![token_hash, now()],
                user_from,
            )
            .optional()?)
    }

    pub fn drop_web_session(&self, token_hash: &str) {
        let _ = self
            .c()
            .execute("DELETE FROM web_sessions WHERE token_hash=?1", [token_hash]);
    }

    // ── invites and password resets ──

    #[allow(clippy::too_many_arguments)]
    pub fn add_invite(
        &self,
        token_hash: &str,
        kind: &str,
        username: &str,
        role: &str,
        user_id: Option<i64>,
        by: i64,
        ttl: i64,
    ) -> Result<()> {
        let c = self.c();
        // One outstanding link per account: a new one replaces the old.
        c.execute(
            "DELETE FROM invites WHERE username=?1 COLLATE NOCASE OR expires < ?2",
            params![username, now()],
        )?;
        c.execute(
            "INSERT INTO invites(token_hash, kind, username, role, user_id, created_by, created, expires) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![token_hash, kind, username, role, user_id, by, now(), now() + ttl],
        )?;
        Ok(())
    }

    /// (kind, username, role, user_id) for a valid link.
    pub fn invite(&self, token_hash: &str) -> Result<Option<Invite>> {
        Ok(self
            .c()
            .query_row(
                "SELECT kind, username, role, user_id FROM invites WHERE token_hash=?1 AND expires > ?2",
                params![token_hash, now()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?)
    }

    pub fn drop_invite(&self, token_hash: &str) {
        let _ = self
            .c()
            .execute("DELETE FROM invites WHERE token_hash=?1", [token_hash]);
    }

    pub fn invites(&self) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT substr(token_hash, 1, 12), kind, username, role, created, expires FROM invites WHERE expires > ?1 ORDER BY created DESC",
        )?;
        let v = st
            .query_map([now()], |r| {
                Ok(
                    json!({"id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?,
                          "username": r.get::<_, String>(2)?, "role": r.get::<_, String>(3)?,
                          "created": r.get::<_, i64>(4)?, "expires": r.get::<_, i64>(5)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn revoke_invite(&self, id_prefix: &str) -> Result<bool> {
        if id_prefix.len() < 12 || !id_prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(false);
        }
        Ok(self.c().execute(
            "DELETE FROM invites WHERE substr(token_hash, 1, 12) = ?1",
            [id_prefix],
        )? > 0)
    }

    // ── terminal tokens (`vmax login --server`) ──

    pub fn add_cli_token(&self, token_hash: &str, user: i64, name: &str, ttl: i64) -> Result<()> {
        let c = self.c();
        c.execute("DELETE FROM cli_tokens WHERE expires < ?1", [now()])?;
        c.execute(
            "INSERT INTO cli_tokens(token_hash, user_id, name, created, expires) VALUES(?1,?2,?3,?4,?5)",
            params![token_hash, user, name, now(), now() + ttl],
        )?;
        Ok(())
    }

    /// The active account a terminal token belongs to (and marks it used).
    pub fn cli_token_user(&self, token_hash: &str) -> Option<User> {
        let c = self.c();
        let u = c
            .query_row(
                &format!(
                    "SELECT u.{} FROM cli_tokens t JOIN users u ON u.id = t.user_id \
                     WHERE t.token_hash=?1 AND t.expires > ?2 AND u.active = 1",
                    USER_COLS.replace(", ", ", u.")
                ),
                params![token_hash, now()],
                user_from,
            )
            .optional()
            .ok()
            .flatten()?;
        let _ = c.execute(
            "UPDATE cli_tokens SET last_used=?1 WHERE token_hash=?2 AND (last_used IS NULL OR last_used < ?1 - 300)",
            params![now(), token_hash],
        );
        Some(u)
    }

    pub fn cli_tokens(&self, user: i64) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT id, name, created, expires, last_used FROM cli_tokens WHERE user_id=?1 AND expires > ?2 ORDER BY created DESC",
        )?;
        let v = st
            .query_map(params![user, now()], |r| {
                Ok(json!({"id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "created": r.get::<_, i64>(2)?,
                          "expires": r.get::<_, i64>(3)?, "last_used": r.get::<_, Option<i64>>(4)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn drop_cli_token(&self, user: i64, id: i64) -> Result<bool> {
        Ok(self.c().execute(
            "DELETE FROM cli_tokens WHERE user_id=?1 AND id=?2",
            params![user, id],
        )? > 0)
    }

    pub fn drop_cli_token_by_hash(&self, token_hash: &str) -> bool {
        self.c()
            .execute("DELETE FROM cli_tokens WHERE token_hash=?1", [token_hash])
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    // ── keys (encrypted by the caller) ──

    pub fn put_key(
        &self,
        owner: i64,
        provider: &str,
        nonce: &[u8],
        ct: &[u8],
        hint: &str,
    ) -> Result<()> {
        self.c().execute(
            "INSERT INTO keys(owner, provider, nonce, ct, hint, updated) VALUES(?1,?2,?3,?4,?5,?6) \
             ON CONFLICT(owner, provider) DO UPDATE SET nonce=excluded.nonce, ct=excluded.ct, hint=excluded.hint, updated=excluded.updated",
            params![owner, provider, nonce, ct, hint, now()],
        )?;
        Ok(())
    }

    pub fn key(&self, owner: i64, provider: &str) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(self
            .c()
            .query_row(
                "SELECT nonce, ct FROM keys WHERE owner=?1 AND provider=?2",
                params![owner, provider],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn drop_key(&self, owner: i64, provider: &str) -> Result<bool> {
        Ok(self.c().execute(
            "DELETE FROM keys WHERE owner=?1 AND provider=?2",
            params![owner, provider],
        )? > 0)
    }

    /// [(provider, hint, updated)] for one owner. Never the key itself.
    pub fn key_hints(&self, owner: i64) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT provider, hint, updated FROM keys WHERE owner=?1 ORDER BY provider")?;
        let v = st
            .query_map([owner], |r| {
                Ok(
                    json!({"provider": r.get::<_, String>(0)?, "hint": r.get::<_, String>(1)?,
                          "updated": r.get::<_, i64>(2)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    // ── ledger ──

    #[allow(clippy::too_many_arguments)]
    pub fn add_call(
        &self,
        user: i64,
        provider: &str,
        model: &str,
        key_mode: &str,
        status: u16,
        ms: u64,
        u: &vmax_core::types::Usage,
        cost: f64,
    ) {
        let _ = self.c().execute(
            "INSERT INTO ledger(ts, user_id, provider, model, key_mode, status, ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![now(), user, provider, model, key_mode, status, ms as i64, u.input_tokens as i64,
                    u.output_tokens as i64, u.cache_read_tokens as i64, u.cache_write_tokens as i64, cost],
        );
    }

    /// Spend on the organisation's keys since `since` (calls on a user's own key don't count).
    pub fn org_spend(&self, user: i64, since: i64) -> f64 {
        self.c()
            .query_row(
                "SELECT COALESCE(SUM(cost_usd), 0) FROM ledger WHERE user_id=?1 AND ts >= ?2 AND key_mode='org'",
                params![user, since],
                |r| r.get(0),
            )
            .unwrap_or(0.0)
    }

    /// Per-user totals since `since`: {user_id: {calls, cost_usd, org_cost_usd, tokens}}.
    pub fn spend_by_user(&self, since: i64) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT user_id, COUNT(*), COALESCE(SUM(cost_usd),0), \
                    COALESCE(SUM(CASE WHEN key_mode='org' THEN cost_usd ELSE 0 END),0), \
                    COALESCE(SUM(input_tokens + output_tokens),0), \
                    COALESCE(SUM(CASE WHEN status >= 400 THEN 1 ELSE 0 END),0) \
             FROM ledger WHERE ts >= ?1 GROUP BY user_id",
        )?;
        let v = st
            .query_map([since], |r| {
                Ok(
                    json!({"user_id": r.get::<_, i64>(0)?, "calls": r.get::<_, i64>(1)?,
                          "cost_usd": r.get::<_, f64>(2)?, "org_cost_usd": r.get::<_, f64>(3)?,
                          "tokens": r.get::<_, i64>(4)?, "errors": r.get::<_, i64>(5)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    /// Totals per model since `since`, most expensive first.
    pub fn spend_by_model(&self, since: i64) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT provider || '/' || model AS m, COUNT(*), COALESCE(SUM(cost_usd),0), \
                    COALESCE(SUM(input_tokens + output_tokens),0) \
             FROM ledger WHERE ts >= ?1 GROUP BY m ORDER BY 3 DESC",
        )?;
        let v = st
            .query_map([since], |r| {
                Ok(
                    json!({"model": r.get::<_, String>(0)?, "calls": r.get::<_, i64>(1)?,
                          "cost_usd": r.get::<_, f64>(2)?, "tokens": r.get::<_, i64>(3)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn spend_by_day(&self, since: i64, user: Option<i64>) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT date(ts, 'unixepoch') AS d, COUNT(*), COALESCE(SUM(cost_usd),0) FROM ledger \
             WHERE ts >= ?1 AND (?2 IS NULL OR user_id = ?2) GROUP BY d ORDER BY d",
        )?;
        let v = st
            .query_map(params![since, user], |r| {
                Ok(
                    json!({"day": r.get::<_, String>(0)?, "calls": r.get::<_, i64>(1)?,
                          "cost_usd": r.get::<_, f64>(2)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    // ── conversations ──

    pub fn upsert_conversation(&self, user: i64, id: &str, project: &str) {
        let _ = self.c().execute(
            "INSERT INTO conversations(id, user_id, project, created, updated) VALUES(?1,?2,?3,?4,?4) \
             ON CONFLICT(user_id, id) DO UPDATE SET updated=excluded.updated",
            params![id, user, project, now()],
        );
    }

    /// Set the title from the first message, if there is none yet.
    pub fn title_conversation(&self, user: i64, id: &str, text: &str) {
        let t: String = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(80)
            .collect();
        let _ = self.c().execute(
            "UPDATE conversations SET title=?1, updated=?4 WHERE user_id=?2 AND id=?3 AND title=''",
            params![t, user, id, now()],
        );
        let _ = self.c().execute(
            "UPDATE conversations SET updated=?3 WHERE user_id=?1 AND id=?2",
            params![user, id, now()],
        );
    }

    pub fn rename_conversation(&self, user: i64, id: &str, title: &str) -> Result<bool> {
        let t: String = title.trim().chars().take(120).collect();
        Ok(self.c().execute(
            "UPDATE conversations SET title=?1 WHERE user_id=?2 AND id=?3",
            params![t, user, id],
        )? > 0)
    }

    pub fn forget_conversation(&self, user: i64, id: &str) -> Result<bool> {
        Ok(self.c().execute(
            "DELETE FROM conversations WHERE user_id=?1 AND id=?2",
            params![user, id],
        )? > 0)
    }

    pub fn conversations(&self, user: i64) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT id, project, title, created, updated FROM conversations WHERE user_id=?1 ORDER BY updated DESC LIMIT 200",
        )?;
        let v = st
            .query_map([user], |r| {
                Ok(
                    json!({"id": r.get::<_, String>(0)?, "project": r.get::<_, String>(1)?,
                          "title": r.get::<_, String>(2)?, "created": r.get::<_, i64>(3)?,
                          "updated": r.get::<_, i64>(4)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn conversation_project(&self, user: i64, id: &str) -> Option<String> {
        self.c()
            .query_row(
                "SELECT project FROM conversations WHERE user_id=?1 AND id=?2",
                params![user, id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// A consistent copy of the whole database (safe while the server runs).
    pub fn backup_to(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        self.c()
            .execute("VACUUM INTO ?1", [tmp.to_string_lossy().to_string()])?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    // ── admin log ──

    pub fn log(&self, actor: &str, action: &str, target: &str, detail: &str) {
        let _ = self.c().execute(
            "INSERT INTO admin_log(ts, actor, action, target, detail) VALUES(?1,?2,?3,?4,?5)",
            params![now(), actor, action, target, detail],
        );
    }

    pub fn admin_log(&self, limit: i64) -> Result<Vec<Value>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT ts, actor, action, target, detail FROM admin_log ORDER BY id DESC LIMIT ?1",
        )?;
        let v = st
            .query_map([limit], |r| {
                Ok(
                    json!({"ts": r.get::<_, i64>(0)?, "actor": r.get::<_, String>(1)?,
                          "action": r.get::<_, String>(2)?, "target": r.get::<_, String>(3)?,
                          "detail": r.get::<_, String>(4)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_sessions_and_ledger() {
        let d = tempfile::tempdir().unwrap();
        let db = Db::open(&d.path().join("t.db")).unwrap();
        let id = db.create_user("ana", "Ana", "admin", "h", "org").unwrap();
        assert!(db.create_user("ANA", "", "member", "h", "org").is_err());
        assert!(db.create_user("../x", "", "member", "h", "org").is_err());
        db.add_web_session("t1", id, 60, "1.2.3.4").unwrap();
        assert_eq!(db.web_session_user("t1").unwrap().unwrap().username, "ana");
        db.update_user(id, &json!({"active": false})).unwrap();
        assert!(db.web_session_user("t1").unwrap().is_none());
        let u = vmax_core::types::Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        };
        db.add_call(id, "anthropic", "m", "org", 200, 10, &u, 1.5);
        db.add_call(id, "anthropic", "m", "own", 200, 10, &u, 4.0);
        assert!((db.org_spend(id, 0) - 1.5).abs() < 1e-9);
        db.upsert_conversation(id, "s1", "app");
        db.title_conversation(id, "s1", "  fix   the tests  please ");
        db.title_conversation(id, "s1", "second message");
        assert_eq!(
            db.conversations(id).unwrap()[0]["title"],
            "fix the tests please"
        );
    }
}
