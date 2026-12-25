//! First-contour repositories.
//!
//! Only the tables the gateway needs first: `key_value` (settings),
//! `provider_connections` (credential selection), `api_keys` (auth) and
//! `combos` (routing). Every query names explicit columns so a database that
//! the Node server extended via later migrations keeps working.

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

use crate::error::Result;

/// A row in `provider_connections` (auth/selection-relevant columns only).
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionRow {
    pub id: String,
    pub provider: String,
    pub auth_type: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub priority: i64,
    pub is_active: bool,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_at: Option<String>,
    pub api_key: Option<String>,
    /// Pinned egress for this account, encrypted at rest (`enc:v1:`).
    ///
    /// `None` means "no proxy configured". The gateway never falls back to a
    /// direct connection when a proxy is configured but unusable.
    pub proxy_url: Option<String>,
    /// Whether `proxy_url` is in force. `0` is an explicit operator choice to
    /// ignore the stored URL without deleting it.
    pub proxy_enabled: bool,
    pub provider_specific_data: Option<String>,
}

fn map_connection(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConnectionRow> {
    Ok(ConnectionRow {
        id: row.get("id")?,
        provider: row.get("provider")?,
        auth_type: row.get("auth_type")?,
        name: row.get("name")?,
        email: row.get("email")?,
        priority: row.get::<_, Option<i64>>("priority")?.unwrap_or(0),
        is_active: row.get::<_, Option<i64>>("is_active")?.unwrap_or(0) != 0,
        access_token: row.get("access_token")?,
        refresh_token: row.get("refresh_token")?,
        expires_at: row.get("expires_at")?,
        api_key: row.get("api_key")?,
        proxy_url: row.get("proxy_url")?,
        proxy_enabled: row.get::<_, Option<i64>>("proxy_enabled")?.unwrap_or(1) != 0,
        provider_specific_data: row.get("provider_specific_data")?,
    })
}

const CONNECTION_COLUMNS: &str = "id, provider, auth_type, name, email, priority, \
    is_active, access_token, refresh_token, expires_at, api_key, proxy_url, \
    proxy_enabled, provider_specific_data";

/// Fetch a connection by id.
pub fn get_connection(conn: &Connection, id: &str) -> Result<Option<ConnectionRow>> {
    let row = conn
        .query_row(
            &format!("SELECT {CONNECTION_COLUMNS} FROM provider_connections WHERE id = ?1"),
            params![id],
            map_connection,
        )
        .optional()?;
    Ok(row)
}

/// List active connections, highest priority first.
///
/// Deliberate repository API. The gateway reaches active connections via
/// the gateway's startup scan, but a db crate exposing its own
/// priority-ordered query is normal shape, not an internal leftover.
#[allow(dead_code)]
pub fn list_active_connections(
    conn: &Connection,
    provider: Option<&str>,
) -> Result<Vec<ConnectionRow>> {
    let (sql, bind_provider) = match provider {
        Some(_) => (
            format!(
                "SELECT {CONNECTION_COLUMNS} FROM provider_connections \
                 WHERE is_active = 1 AND provider = ?1 \
                 ORDER BY priority DESC, id ASC"
            ),
            true,
        ),
        None => (
            format!(
                "SELECT {CONNECTION_COLUMNS} FROM provider_connections \
                 WHERE is_active = 1 ORDER BY priority DESC, id ASC"
            ),
            false,
        ),
    };

    let mut statement = conn.prepare(&sql)?;
    let rows = if bind_provider {
        statement.query_map(params![provider], map_connection)?
    } else {
        statement.query_map([], map_connection)?
    };
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// Insert or replace a connection row.
pub fn upsert_connection(conn: &Connection, row: &ConnectionRow) -> Result<()> {
    conn.execute(
        "INSERT INTO provider_connections (
            id, provider, auth_type, name, email, priority, is_active,
            access_token, refresh_token, expires_at, api_key,
            proxy_url, proxy_enabled, provider_specific_data,
            created_at, updated_at
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, datetime('now'), datetime('now')
        ) ON CONFLICT(id) DO UPDATE SET
            provider = excluded.provider,
            auth_type = excluded.auth_type,
            name = excluded.name,
            email = excluded.email,
            priority = excluded.priority,
            is_active = excluded.is_active,
            access_token = excluded.access_token,
            refresh_token = excluded.refresh_token,
            expires_at = excluded.expires_at,
            api_key = excluded.api_key,
            proxy_url = excluded.proxy_url,
            proxy_enabled = excluded.proxy_enabled,
            provider_specific_data = excluded.provider_specific_data,
            updated_at = datetime('now')",
        params![
            row.id,
            row.provider,
            row.auth_type,
            row.name,
            row.email,
            row.priority,
            i64::from(row.is_active),
            row.access_token,
            row.refresh_token,
            row.expires_at,
            row.api_key,
            row.proxy_url,
            i64::from(row.proxy_enabled),
            row.provider_specific_data,
        ],
    )?;
    Ok(())
}

pub fn update_connection_tokens(
    conn: &Connection,
    id: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE provider_connections
         SET access_token = ?1, refresh_token = ?2,
             expires_at = COALESCE(?3, expires_at),
             updated_at = datetime('now')
         WHERE id = ?4",
        params![access_token, refresh_token, expires_at, id],
    )?;
    Ok(())
}

/// A row in `api_keys`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiKeyRow {
    pub id: String,
    pub name: String,
    pub key: String,
    pub allowed_models: String,
    pub no_log: bool,
}

fn map_api_key(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRow> {
    Ok(ApiKeyRow {
        id: row.get("id")?,
        name: row.get("name")?,
        key: row.get("key")?,
        allowed_models: row
            .get::<_, Option<String>>("allowed_models")?
            .unwrap_or_else(|| "[]".to_string()),
        no_log: row.get::<_, Option<i64>>("no_log")?.unwrap_or(0) != 0,
    })
}

pub fn api_key_hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// Marker prefix for a `key` column that carries no credential material.
///
/// A hash-issued row cannot leave `key` blank: the column is `NOT NULL` and
/// `auth.rs`'s "is there a usable key?" gate requires `TRIM(key) <> ''`, or a
/// freshly issued row would read as "no keys exist" and open the gateway. It
/// must not be the secret, the digest or the display prefix either — anything
/// stored in the column is readable by whoever holds a copy of the file, and
/// `API_KEY_MATCH` would happily compare a stored value back verbatim. So the
/// column holds this marker plus the row id (which `api_keys.key` indexes
/// uniquely, since `id` is the primary key) and the predicate refuses the whole
/// shape.
const HASH_ONLY_MARKER: &str = "hash-only:";

/// The credential predicate every `api_keys` lookup shares.
///
/// `?1` is the presented bearer token, `?2` its SHA-256 ([`api_key_hash`]),
/// `?3` [`HASH_ONLY_MARKER`]. A stored value is only ever accepted as a
/// credential through the `key_hash` branch, which needs the secret itself;
/// the `key = ?1` branch exists for rows the frozen JS server wrote with a
/// plaintext secret and excludes everything derived or opaque:
///
/// * `key <> ?3 || id` — the marker a hash-issued row carries.
/// * `key IS NOT key_hash` — a digest mirrored into `key` (which is what a
///   pre-fix build wrote, and what the rekey plan in `docs/research/mission-
///   2026-10/04-security-retention.md` §2b would write). `IS NOT` rather than
///   `<>` so a legacy row with no `key_hash` at all is not silently dropped.
/// * `key NOT LIKE 'enc:v1:%'` — a field-encrypted `key` is ciphertext, which
///   is not a credential in any language, and `ApiKeySummary::is_encrypted`
///   already reports such rows as unusable by this gateway.
///
/// One query, one round trip: the hash branch is indexed by `key_hash` in
/// practice and the plaintext branch by `key`, so neither degrades to a scan
/// of the whole table for the common case.
const API_KEY_MATCH: &str = "key_hash = ?2 \
    OR (key = ?1 AND key <> ?3 || id AND key IS NOT key_hash \
        AND key NOT LIKE 'enc:v1:%')";

/// Fetch an API key by its secret value or SHA-256 hash (the auth hot path).
///
/// Deliberate repository API: auth goes through `find_usable_api_key`
/// (revocation-aware), while this stays the plain lookup.
#[allow(dead_code)]
pub fn get_api_key_by_key(conn: &Connection, key: &str) -> Result<Option<ApiKeyRow>> {
    let row = conn
        .query_row(
            &format!(
                "SELECT id, name, key, allowed_models, no_log FROM api_keys WHERE {API_KEY_MATCH}"
            ),
            params![key, api_key_hash(key), HASH_ONLY_MARKER],
            map_api_key,
        )
        .optional()?;
    Ok(row)
}

/// Insert an API key.
pub fn insert_api_key(conn: &Connection, row: &ApiKeyRow) -> Result<()> {
    conn.execute(
        "INSERT INTO api_keys (id, name, key, allowed_models, no_log, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'))",
        params![
            row.id,
            row.name,
            row.key,
            row.allowed_models,
            i64::from(row.no_log)
        ],
    )?;
    Ok(())
}

/// A dashboard-created API key, mirroring what the JS server stores for an
/// operator key: the full secret is returned only at issuance, while the row
/// stores its SHA-256 hash for authentication and a prefix for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewApiKey {
    pub id: String,
    pub name: String,
    /// The plaintext secret. Returned once at issuance and **never written**:
    /// [`insert_full_api_key`] persists only the hash (see
    /// [`HASH_ONLY_MARKER`]).
    pub key: String,
    pub key_prefix: String,
    pub key_hash: String,
    pub allowed_models: String,
    pub scopes: String,
}

/// Insert a full operator key. Unspecified columns take the same defaults the
/// JS dashboard writes, so the key works on both sides.
///
/// The secret is written **once**, as `key_hash`. The `key` column gets the
/// [`HASH_ONLY_MARKER`] placeholder instead of a second copy of the digest:
/// mirroring the digest into `key` used to make it a working bearer token,
/// because `API_KEY_MATCH`'s plaintext branch compared a stored column value
/// back verbatim — a backup, a copied `storage.sqlite`, a log or a support
/// export then carried a live credential.
pub fn insert_full_api_key(conn: &Connection, row: &NewApiKey) -> Result<()> {
    conn.execute(
        "INSERT INTO api_keys (
            id, name, key, machine_id, allowed_models, no_log, created_at,
            revoked_at, expires_at, last_used_at, key_prefix, scopes,
            allowed_combos, stream_default_mode, allowed_quotas,
            disable_non_public_models, usage_limit_enabled, is_active,
            max_sessions, is_banned, key_hash, allow_usage_command,
            chaos_mode_enabled, cache_default_mode, model_access_mode,
            compression_enabled
        ) VALUES (
            ?1, ?2, ?3, NULL, ?4, 0, datetime('now'),
            NULL, NULL, NULL, ?5, ?6,
            '[\"combo/*\"]', 'legacy', '[]',
            0, 0, 1,
            0, 0, ?7, 1,
            0, 'legacy', 'all',
            1
        )",
        params![
            row.id,
            row.name,
            format!("{HASH_ONLY_MARKER}{}", row.id),
            row.allowed_models,
            row.key_prefix,
            row.scopes,
            row.key_hash,
        ],
    )?;
    Ok(())
}

/// An API key as the dashboard lists it: metadata only, never the secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeySummary {
    pub id: String,
    pub name: String,
    pub key_prefix: Option<String>,
    /// Whether the stored secret is `enc:v1:`-encrypted (the plaintext `key`
    /// branch of the credential predicate skips such rows, so they only
    /// authenticate through their own `key_hash`).
    pub is_encrypted: bool,
    pub created_at: Option<String>,
    pub revoked_at: Option<String>,
    pub expires_at: Option<String>,
    pub last_used_at: Option<String>,
    pub is_active: bool,
}

fn map_key_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeySummary> {
    Ok(ApiKeySummary {
        id: row.get("id")?,
        name: row.get("name")?,
        key_prefix: row.get("key_prefix")?,
        is_encrypted: row.get::<_, i64>("is_encrypted")? != 0,
        created_at: row.get("created_at")?,
        revoked_at: row.get("revoked_at")?,
        expires_at: row.get("expires_at")?,
        last_used_at: row.get("last_used_at")?,
        is_active: row.get::<_, Option<i64>>("is_active")?.unwrap_or(1) != 0,
    })
}

const KEY_SUMMARY_COLUMNS: &str = "id, name, key_prefix, \
    CASE WHEN key LIKE 'enc:v1:%' THEN 1 ELSE 0 END AS is_encrypted, \
    created_at, revoked_at, expires_at, last_used_at, is_active";

/// List every API key, newest first. Secrets are never selected — only a
/// derived encrypted flag.
pub fn list_api_keys(conn: &Connection) -> Result<Vec<ApiKeySummary>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {KEY_SUMMARY_COLUMNS} FROM api_keys ORDER BY created_at DESC, id ASC"
    ))?;
    let rows = statement.query_map([], map_key_summary)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// Fetch one key's summary by id. Secrets are never selected.
pub fn get_api_key_summary(conn: &Connection, id: &str) -> Result<Option<ApiKeySummary>> {
    let row = conn
        .query_row(
            &format!("SELECT {KEY_SUMMARY_COLUMNS} FROM api_keys WHERE id = ?1"),
            params![id],
            map_key_summary,
        )
        .optional()?;
    Ok(row)
}

/// Revoke (`true`) or restore (`false`) an API key. Returns whether the row
/// exists. Revocation takes effect immediately: authentication reads the
/// table on every request.
pub fn touch_api_key(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE api_keys SET last_used_at = datetime('now') WHERE id = ?1",
        params![id],
    )?;
    Ok(())
}

pub fn set_api_key_revoked(conn: &Connection, id: &str, revoked: bool) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE api_keys SET revoked_at = CASE WHEN ?1 THEN datetime('now') ELSE NULL END \
         WHERE id = ?2",
        params![revoked, id],
    )?;
    Ok(changed > 0)
}

type UsableKeyRow = (String, String, Option<String>, String, String, String, i64);

/// An API key that passed every usability gate (the auth hot path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsableKey {
    pub id: String,
    pub name: String,
    pub scopes: String,
    pub allowed_models: String,
    pub allowed_combos: String,
    pub no_log: bool,
}

/// Fetch an API key by its secret value, honouring the kill switches.
///
/// Unlike [`get_api_key_by_key`], a row only matches when it is not revoked,
/// not banned, active, and unexpired. Expiry is checked in Rust because the
/// table mixes SQLite (`"2026-09-17 13:00:00"`) and ISO-8601 spellings.
///
/// The credential half of the predicate is [`API_KEY_MATCH`]: the secret is
/// matched by its SHA-256, and the plaintext `key` branch only serves legacy
/// JS rows — never a digest, a marker or a ciphertext lifted out of the file.
pub fn find_usable_api_key(conn: &Connection, key: &str) -> Result<Option<UsableKey>> {
    let row: Option<UsableKeyRow> = conn
        .query_row(
            &format!(
                "SELECT id, name, expires_at, \
                        COALESCE(scopes, '[\"manage\"]'), \
                        COALESCE(allowed_models, '[]'), \
                        COALESCE(allowed_combos, '[\"combo/*\"]'), \
                        COALESCE(no_log, 0) \
                 FROM api_keys \
                 WHERE ({API_KEY_MATCH}) AND revoked_at IS NULL \
                   AND COALESCE(is_banned, 0) = 0 AND COALESCE(is_active, 1) = 1"
            ),
            params![key, api_key_hash(key), HASH_ONLY_MARKER],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, name, expires_at, scopes, allowed_models, allowed_combos, no_log)) = row else {
        return Ok(None);
    };
    let now = unix_now();
    match timestamp_expired(expires_at.as_deref(), now) {
        Ok(false) => {}
        Ok(true) | Err(()) => return Ok(None),
    }
    Ok(Some(UsableKey {
        id,
        name,
        scopes,
        allowed_models,
        allowed_combos,
        no_log: no_log != 0,
    }))
}

/// Seconds since the unix epoch, or `0` for a clock that predates it.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Whether an `expires_at` value is already past.
///
/// `None` (no expiry) and an empty value count as valid; malformed non-empty
/// values are rejected instead of silently extending a key's lifetime.
fn timestamp_expired(expires_at: Option<&str>, now_unix: u64) -> std::result::Result<bool, ()> {
    let Some(text) = expires_at else {
        return Ok(false);
    };
    if text.trim().is_empty() {
        return Ok(false);
    }
    parse_db_timestamp(text)
        .map(|expiry| expiry <= now_unix)
        .ok_or(())
}

/// Parse the two timestamp spellings this database holds — SQLite
/// `"YYYY-MM-DD HH:MM:SS"` and ISO-8601 (`"...)T...Z"`, offsets, fractions)
/// — into unix seconds. Returns `None` when the text does not match either.
fn parse_db_timestamp(text: &str) -> Option<u64> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Offset suffix: `Z`, `+hh:mm`, `+hhmm`, `+hh`, or nothing (assume UTC —
    // both writers store UTC).
    let (clock, offset_secs) = if let Some(stripped) = time.strip_suffix(['Z', 'z']) {
        (stripped, 0)
    } else if let Some(at) = time.rfind(['+', '-']) {
        let (clock, zone) = time.split_at(at);
        (clock, parse_zone_offset(zone)?)
    } else {
        (time, 0)
    };
    let mut clock_parts = clock.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let second: i64 = clock_parts.next()?.split('.').next()?.parse().ok()?;
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let adjusted = if month <= 2 { year - 1 } else { year };
    let era = adjusted.div_euclid(400);
    let year_of_era = adjusted.rem_euclid(400);
    let month_prime = (month + 9).rem_euclid(12);
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146097 + day_of_era - 719468;
    let stamp = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    u64::try_from(stamp).ok()
}

/// Parse a `Z`/`±hh[:mm]` zone suffix into seconds east of UTC.
fn parse_zone_offset(zone: &str) -> Option<i64> {
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = zone[1..].chars().filter(|ch| *ch != ':').collect();
    let (hours, minutes) = match digits.len() {
        2 => (digits.parse::<i64>().ok()?, 0),
        4 => (
            digits[..2].parse::<i64>().ok()?,
            digits[2..].parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

/// One model of the capability table, merged with its measured context.
///
/// `real_context` comes from `model_context_overrides` — a window the router
/// measured on the platform itself. It wins over the declared `limit_context`
/// because the platform is the authority on what it accepts.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCapabilityRow {
    pub provider: String,
    pub model_id: String,
    /// Native tool calling.
    pub tool_call: Option<bool>,
    /// Reasoning / thinking mode.
    pub reasoning: Option<bool>,
    /// Takes images.
    pub attachment: Option<bool>,
    /// Declared context window.
    pub limit_context: Option<i64>,
    /// Declared output limit.
    pub limit_output: Option<i64>,
    /// Model family, when the platform names one.
    pub family: Option<String>,
    /// Measured context window.
    pub real_context: Option<i64>,
    /// Ladder class: `frontier`, `fast` or `fallback`.
    pub tier: Option<String>,
}

impl ModelCapabilityRow {
    /// `provider/model` — the key the capability store is indexed by.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider, self.model_id)
    }
}

/// Read every model's capabilities, joined with the measured context.
///
/// A database that has no capability table (or an unreadable one) yields an
/// empty list: the router then behaves exactly as it did before the table
/// existed.
pub fn list_model_capabilities(conn: &Connection) -> Vec<ModelCapabilityRow> {
    let sql = "SELECT c.provider AS provider, \
                      c.model_id AS model_id, \
                      c.tool_call AS tool_call, \
                      c.reasoning AS reasoning, \
                      c.attachment AS attachment, \
                      c.limit_context AS limit_context, \
                      c.limit_output AS limit_output, \
                      c.family AS family, \
                      o.real_context AS real_context, \
                      (SELECT t.override_value FROM model_capability_overrides t \
                         WHERE t.provider = c.provider \
                           AND t.model_id = c.model_id \
                           AND t.override_key = 'tier') AS tier \
               FROM model_capabilities c \
               LEFT JOIN model_context_overrides o \
                 ON o.provider = c.provider AND o.model_id = c.model_id";
    let mut statement = match conn.prepare(sql) {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let rows = statement.query_map([], |row| {
        Ok(ModelCapabilityRow {
            provider: row.get("provider")?,
            model_id: row.get("model_id")?,
            tool_call: row.get("tool_call")?,
            reasoning: row.get("reasoning")?,
            attachment: row.get("attachment")?,
            limit_context: row.get("limit_context")?,
            limit_output: row.get("limit_output")?,
            family: row.get("family")?,
            real_context: row.get("real_context")?,
            tier: row.get("tier")?,
        })
    });
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

/// One measured probe of a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderProbeRow {
    /// Provider id.
    pub provider: String,
    /// The URL that was probed.
    pub url: String,
    /// The HTTP status, when the platform answered at all.
    pub status: Option<i64>,
    /// The reason, as the gateway classifies it (`served`, `needs_key`, …).
    pub reason: String,
    /// A short excerpt of the answer.
    pub body_excerpt: String,
    /// When the probe ran (SQLite timestamp).
    pub probed_at: String,
}

/// Store (or refresh) the probe of one provider.
pub fn upsert_provider_probe(conn: &Connection, row: &ProviderProbeRow) -> Result<()> {
    conn.execute(
        "INSERT INTO provider_probes (provider, url, status, reason, body_excerpt, probed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'))
         ON CONFLICT(provider) DO UPDATE SET
             url = excluded.url,
             status = excluded.status,
             reason = excluded.reason,
             body_excerpt = excluded.body_excerpt,
             probed_at = datetime('now')",
        params![
            row.provider,
            row.url,
            row.status,
            row.reason,
            row.body_excerpt
        ],
    )?;
    Ok(())
}

/// Read every stored probe.
pub fn list_provider_probes(conn: &Connection) -> Vec<ProviderProbeRow> {
    let mut statement = match conn.prepare(
        "SELECT provider, url, status, reason, body_excerpt, probed_at
         FROM provider_probes",
    ) {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let rows = statement.query_map([], |row| {
        Ok(ProviderProbeRow {
            provider: row.get("provider")?,
            url: row.get("url")?,
            status: row.get("status")?,
            reason: row.get("reason")?,
            body_excerpt: row.get("body_excerpt")?,
            probed_at: row.get("probed_at")?,
        })
    });
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

/// The probe of one provider, if it was ever measured.
pub fn get_provider_probe(conn: &Connection, provider: &str) -> Option<ProviderProbeRow> {
    list_provider_probes(conn)
        .into_iter()
        .find(|row| row.provider == provider)
}

/// One model a platform lists for one connection.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderCatalogRow {
    /// Provider id.
    pub provider: String,
    /// The connection the catalogue was fetched with.
    pub connection_id: String,
    /// The model id, exactly as the platform writes it.
    pub model_id: String,
    /// The context window the platform publishes, when it publishes one.
    pub context_length: Option<i64>,
    /// When the catalogue was fetched (SQLite timestamp).
    pub fetched_at: String,
    /// Number of consecutive authoritative listing misses.
    pub misses: i64,
    /// When two misses first marked the model stale, if applicable.
    pub stale_at: Option<String>,
    /// Whether this route is admitted to Auto (not a support assertion).
    pub admitted: bool,
    /// Last authoritative observation time, Unix seconds.
    pub observed_unix: i64,
    /// First observation time, Unix seconds.
    pub first_seen_unix: i64,
}

/// Replace the catalogue of one connection with a freshly fetched one.
///
/// The replacement is a transaction: a fetch that fails halfway must not
/// leave half of the old catalogue and half of the new one.
pub fn replace_provider_catalog(
    conn: &Connection,
    provider: &str,
    connection_id: &str,
    models: &[(String, Option<i64>)],
) -> Result<()> {
    // One transaction, on this connection: a failure halfway must leave the
    // old catalogue untouched, never half of the old and half of the new.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<()> {
        conn.execute(
            "DELETE FROM provider_catalog WHERE provider = ?1 AND connection_id = ?2",
            params![provider, connection_id],
        )?;
        let mut statement = conn.prepare(
            "INSERT INTO provider_catalog (provider, connection_id, model_id, context_length)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (model_id, context_length) in models {
            statement.execute(params![provider, connection_id, model_id, context_length])?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// One authoritative measurement of a connection's catalogue.
///
/// `models` is the **full** listing the platform returned, before the
/// `free_only` filter: a model that is listed but not admitted to `auto`
/// (`admitted = false`) still proves it has not disappeared. A caller with an
/// empty listing has no evidence and must not call this at all.
#[derive(Debug, Clone)]
pub struct CatalogObservation<'a> {
    pub provider: &'a str,
    pub connection_id: &'a str,
    /// When the measurement started; a late older result is ignored whole.
    pub observed_unix: i64,
    pub models: &'a [(String, Option<i64>, bool)],
}

/// Record one fresh, non-empty, authoritative listing.
///
/// Listed models are upserted (misses cleared, `stale_at` cleared, admission
/// refreshed). Models of the same connection that the listing no longer names
/// get one more consecutive miss; the second consecutive miss marks the row
/// `stale_at` — absent from `auto`, **not** dead. A result older than the
/// newest observation for that connection is ignored, so a late credential
/// result cannot reopen a route a newer measurement closed.
pub fn record_catalog_observation(
    conn: &Connection,
    observation: &CatalogObservation<'_>,
) -> Result<()> {
    if observation.models.is_empty() {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<()> {
        let newest: i64 = conn.query_row(
            "SELECT COALESCE(MAX(observed_unix), 0) FROM provider_catalog
              WHERE provider = ?1 AND connection_id = ?2",
            params![observation.provider, observation.connection_id],
            |row| row.get(0),
        )?;
        if observation.observed_unix < newest {
            return Ok(());
        }
        {
            let mut statement = conn.prepare(
                "INSERT INTO provider_catalog (
                    provider, connection_id, model_id, context_length,
                    fetched_at, misses, stale_at, admitted, observed_unix,
                    first_seen_unix
                 ) VALUES (
                    ?1, ?2, ?3, ?4, datetime('now'), 0, NULL, ?5, ?6, ?6
                 )
                 ON CONFLICT(provider, connection_id, model_id) DO UPDATE SET
                    context_length = excluded.context_length,
                    fetched_at = excluded.fetched_at,
                    misses = 0,
                    stale_at = NULL,
                    admitted = excluded.admitted,
                    observed_unix = excluded.observed_unix,
                    first_seen_unix = CASE
                        WHEN provider_catalog.first_seen_unix = 0
                        THEN excluded.first_seen_unix
                        ELSE provider_catalog.first_seen_unix
                    END",
            )?;
            for (model_id, context_length, admitted) in observation.models {
                statement.execute(params![
                    observation.provider,
                    observation.connection_id,
                    model_id,
                    context_length,
                    i64::from(*admitted),
                    observation.observed_unix,
                ])?;
            }
        }
        let listed: HashSet<&str> = observation
            .models
            .iter()
            .map(|(model_id, _, _)| model_id.as_str())
            .collect();
        let existing: Vec<(String, i64)> = {
            let mut statement = conn.prepare(
                "SELECT model_id, misses FROM provider_catalog
                  WHERE provider = ?1 AND connection_id = ?2",
            )?;
            let rows = statement.query_map(
                params![observation.provider, observation.connection_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        for (model_id, misses) in existing {
            if listed.contains(model_id.as_str()) {
                continue;
            }
            let next = misses + 1;
            conn.execute(
                "UPDATE provider_catalog SET
                    misses = ?1,
                    stale_at = CASE
                        WHEN ?1 >= 2 THEN COALESCE(stale_at, datetime('now'))
                        ELSE stale_at
                    END
                  WHERE provider = ?2 AND connection_id = ?3 AND model_id = ?4",
                params![
                    next,
                    observation.provider,
                    observation.connection_id,
                    model_id
                ],
            )?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

// AgentRouter's list is scoped to the credential: require its exact connection
// to stay active. Other platforms publish one shared list per platform, so a
// second active key still serves that list — but rows recorded under a
// connection the operator has since disabled (`is_active = 0`) are never
// offered again. Keyless `anonymous` rows and fixtures with no connection row
// match neither `is_active = 0` nor the strict branch and stay visible.
const ACCOUNT_CATALOG_FILTER: &str = "((pc.provider = 'agentrouter' AND EXISTS (
    SELECT 1 FROM provider_connections c
     WHERE c.id = pc.connection_id AND c.provider = pc.provider AND c.is_active = 1
))
 OR (pc.provider <> 'agentrouter' AND NOT EXISTS (
    SELECT 1 FROM provider_connections c
     WHERE c.id = pc.connection_id AND c.is_active = 0
)))";

/// The immutable snapshot `auto` publishes: fresh, admitted models only.
///
/// Aggregated across every valid connection of a provider: a model that one
/// connection no longer lists is still live while another fresh listing names
/// it. `stale_at` rows are deliberately absent (ADR-034), and so are models
/// the platform's own pricing does not admit to the free pool.
pub fn catalog_snapshot(conn: &Connection) -> std::collections::HashMap<String, Vec<String>> {
    catalog_snapshot_evicted(conn, false, 0)
}

/// Seconds in the tail-eviction window (ADR-034).
pub const CATALOG_TAIL_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// The published snapshot, optionally without the stale tail.
///
/// With `evict`, a model leaves the snapshot when its first observation and
/// its last real upstream success (a `200` in `call_logs`) are both older than
/// seven days. A fresh listing does not refresh the date: only a real call
/// does. Curated and static registry rows never enter this table, so they are
/// untouched. A failure of the eviction query (an old database without the
/// journal) falls back to the full snapshot: hygiene must not cost the
/// catalogue.
pub fn catalog_snapshot_evicted(
    conn: &Connection,
    evict: bool,
    now_unix: i64,
) -> std::collections::HashMap<String, Vec<String>> {
    let mut snapshot: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    if !evict {
        return catalog_snapshot_all(conn);
    }
    let cutoff = now_unix.saturating_sub(CATALOG_TAIL_TTL_SECS);
    let Ok(mut statement) = conn.prepare(&format!(
        "SELECT DISTINCT pc.provider, pc.model_id
           FROM provider_catalog pc
          WHERE {ACCOUNT_CATALOG_FILTER} AND pc.stale_at IS NULL AND pc.admitted = 1
            AND (
              pc.first_seen_unix = 0
              OR pc.first_seen_unix >= ?1
              OR EXISTS (
                SELECT 1 FROM call_logs cl
                 WHERE cl.provider = pc.provider
                   AND cl.model = pc.model_id
                   AND cl.status = 200
                   AND cl.timestamp >= datetime('now', '-7 days')
              )
            )
          ORDER BY pc.provider, pc.model_id"
    )) else {
        return catalog_snapshot_all(conn);
    };
    let rows = statement.query_map(params![cutoff], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    });
    match rows {
        Ok(rows) => {
            for (provider, model) in rows.flatten() {
                snapshot.entry(provider).or_default().push(model);
            }
            snapshot
        }
        Err(_) => catalog_snapshot_all(conn),
    }
}

/// Every fresh, admitted model, with no time-based eviction.
fn catalog_snapshot_all(conn: &Connection) -> std::collections::HashMap<String, Vec<String>> {
    let mut snapshot: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let Ok(mut statement) = conn.prepare(&format!(
        "SELECT DISTINCT provider, model_id FROM provider_catalog pc
          WHERE {ACCOUNT_CATALOG_FILTER} AND stale_at IS NULL AND admitted = 1
          ORDER BY provider, model_id"
    )) else {
        return snapshot;
    };
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    });
    if let Ok(rows) = rows {
        for (provider, model) in rows.flatten() {
            snapshot.entry(provider).or_default().push(model);
        }
    }
    snapshot
}

/// Read the whole catalogue.
/// One row of the per-model availability / benchmark calibration table.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelAvailabilityRow {
    pub provider: String,
    pub model_id: String,
    pub available: bool,
    pub status: Option<i64>,
    pub reason: String,
    pub checked_at: String,
    pub benchmark_score: Option<f64>,
    pub benchmark_attempts: i64,
}

/// Read every recorded model availability row, keyed by (provider, model_id).
pub fn model_availability(
    conn: &Connection,
) -> Result<HashMap<(String, String), ModelAvailabilityRow>> {
    let mut statement = conn.prepare(
        "SELECT provider, model_id, available, status, reason, checked_at,
                benchmark_score, benchmark_attempts
         FROM model_availability",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(ModelAvailabilityRow {
            provider: row.get(0)?,
            model_id: row.get(1)?,
            available: row.get::<_, i64>(2)? != 0,
            status: row.get(3)?,
            reason: row.get(4)?,
            checked_at: row.get(5)?,
            benchmark_score: row.get(6)?,
            benchmark_attempts: row.get(7)?,
        })
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let row = row?;
        out.insert((row.provider.clone(), row.model_id.clone()), row);
    }
    Ok(out)
}

/// Providers whose every measured model is unavailable: a provider-level
/// failure (revoked key, exhausted credits) hides even its unprobed models.
pub fn unavailable_providers(conn: &Connection) -> Result<HashSet<String>> {
    let mut statement = conn.prepare(
        "SELECT provider FROM model_availability GROUP BY provider HAVING MAX(available) = 0",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect::<std::result::Result<HashSet<_>, _>>()
        .map_err(Into::into)
}

/// Insert or replace one model availability row.
pub fn upsert_model_availability(conn: &Connection, row: &ModelAvailabilityRow) -> Result<()> {
    conn.execute(
        "INSERT INTO model_availability
            (provider, model_id, available, status, reason, checked_at, benchmark_score, benchmark_attempts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(provider, model_id) DO UPDATE SET
            available = excluded.available,
            status = excluded.status,
            reason = excluded.reason,
            checked_at = excluded.checked_at,
            benchmark_score = excluded.benchmark_score,
            benchmark_attempts = excluded.benchmark_attempts",
        params![
            row.provider,
            row.model_id,
            if row.available { 1 } else { 0 },
            row.status,
            row.reason,
            row.checked_at,
            row.benchmark_score,
            row.benchmark_attempts,
        ],
    )?;
    Ok(())
}

pub fn list_provider_catalog(conn: &Connection) -> Vec<ProviderCatalogRow> {
    let mut statement = match conn.prepare(&format!(
        "SELECT provider, connection_id, model_id, context_length, fetched_at,
                misses, stale_at, admitted, observed_unix, first_seen_unix
         FROM provider_catalog pc
         WHERE {ACCOUNT_CATALOG_FILTER}
         ORDER BY provider, model_id"
    )) {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let rows = statement.query_map([], |row| {
        Ok(ProviderCatalogRow {
            provider: row.get("provider")?,
            connection_id: row.get("connection_id")?,
            model_id: row.get("model_id")?,
            context_length: row.get("context_length")?,
            fetched_at: row.get("fetched_at")?,
            misses: row.get("misses")?,
            stale_at: row.get("stale_at")?,
            admitted: row.get::<_, i64>("admitted")? != 0,
            observed_unix: row.get("observed_unix")?,
            first_seen_unix: row.get("first_seen_unix")?,
        })
    });
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

/// One measured quota reading.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSnapshotRow {
    /// Provider id.
    pub provider: String,
    /// The connection the reading belongs to.
    pub connection_id: String,
    /// Which window the reading describes (`credits`, `rate_limit`, …).
    pub window_key: String,
    /// How much of the window is left, in percent, when the platform says.
    pub remaining_percentage: Option<f64>,
    /// Whether the window is spent.
    pub is_exhausted: bool,
    /// When the window resets, when the platform says.
    pub next_reset_at: Option<String>,
    /// The window length, when the platform publishes it.
    pub window_duration_ms: Option<i64>,
    /// The raw answer, as JSON.
    pub raw_data: Option<String>,
    /// When the reading was taken (SQLite timestamp).
    pub created_at: String,
}

/// Store one quota reading.
pub fn insert_quota_snapshot(conn: &Connection, row: &QuotaSnapshotRow) -> Result<()> {
    conn.execute(
        "INSERT INTO quota_snapshots (
            provider, connection_id, window_key, remaining_percentage,
            is_exhausted, next_reset_at, window_duration_ms, raw_data
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            row.provider,
            row.connection_id,
            row.window_key,
            row.remaining_percentage,
            row.is_exhausted as i64,
            row.next_reset_at,
            row.window_duration_ms,
            row.raw_data
        ],
    )?;
    Ok(())
}

/// The newest reading of every provider and connection.
///
/// The table is append-only (a history), so the newest row per key is the
/// one the API reports.
pub fn latest_quota_snapshots(conn: &Connection) -> Vec<QuotaSnapshotRow> {
    let mut statement = match conn.prepare(
        "SELECT provider, connection_id, window_key, remaining_percentage,
                is_exhausted, next_reset_at, window_duration_ms, raw_data, created_at
         FROM quota_snapshots
         WHERE id IN (
             SELECT MAX(id) FROM quota_snapshots GROUP BY provider, connection_id
         )
         ORDER BY provider, connection_id",
    ) {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let rows = statement.query_map([], |row| {
        Ok(QuotaSnapshotRow {
            provider: row.get("provider")?,
            connection_id: row.get("connection_id")?,
            window_key: row.get("window_key")?,
            remaining_percentage: row.get("remaining_percentage")?,
            is_exhausted: row.get::<_, i64>("is_exhausted")? != 0,
            next_reset_at: row.get("next_reset_at")?,
            window_duration_ms: row.get("window_duration_ms")?,
            raw_data: row.get("raw_data")?,
            created_at: row.get("created_at")?,
        })
    });
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

/// A row in `combos`.
#[derive(Debug, Clone, PartialEq)]
pub struct ComboRow {
    pub id: String,
    pub name: String,
    pub data: String,
    pub sort_order: i64,
    pub active: bool,
}

fn map_combo(row: &rusqlite::Row<'_>) -> rusqlite::Result<ComboRow> {
    Ok(ComboRow {
        id: row.get("id")?,
        name: row.get("name")?,
        data: row.get("data")?,
        sort_order: row.get::<_, Option<i64>>("sort_order")?.unwrap_or(0),
        active: row.get::<_, Option<i64>>("active")?.unwrap_or(1) != 0,
    })
}

/// Fetch a combo by id.
pub fn get_combo(conn: &Connection, id: &str) -> Result<Option<ComboRow>> {
    let row = conn
        .query_row(
            "SELECT id, name, data, sort_order, active FROM combos WHERE id = ?1",
            params![id],
            map_combo,
        )
        .optional()?;
    Ok(row)
}

/// Fetch a combo by name.
///
/// Deliberate repository API: name is the operator-facing combo handle, so
/// this is the lookup any name-addressed caller (admin, CLI, desktop) will
/// reach for.
#[allow(dead_code)]
pub fn get_combo_by_name(conn: &Connection, name: &str) -> Result<Option<ComboRow>> {
    let row = conn
        .query_row(
            "SELECT id, name, data, sort_order, active FROM combos WHERE name = ?1",
            params![name],
            map_combo,
        )
        .optional()?;
    Ok(row)
}

/// List combos in display order.
pub fn list_combos(conn: &Connection) -> Result<Vec<ComboRow>> {
    let mut statement = conn.prepare(
        "SELECT id, name, data, sort_order, active FROM combos ORDER BY sort_order ASC, name ASC",
    )?;
    let rows = statement.query_map([], map_combo)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// List only active combos in display order.
///
/// Combos with `active = 0` are archived but still present in the database;
/// this is the query the router and the admin UI use to populate the
/// selectable list.
pub fn list_active_combos(conn: &Connection) -> Result<Vec<ComboRow>> {
    let mut statement = conn.prepare(
        "SELECT id, name, data, sort_order, active FROM combos \
         WHERE active = 1 ORDER BY sort_order ASC, name ASC",
    )?;
    let rows = statement.query_map([], map_combo)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// Insert or replace a combo.
pub fn upsert_combo(conn: &Connection, row: &ComboRow) -> Result<()> {
    conn.execute(
        "INSERT INTO combos (id, name, data, sort_order, active, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'), datetime('now'))
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            data = excluded.data,
            sort_order = excluded.sort_order,
            active = excluded.active,
            updated_at = datetime('now')",
        params![
            row.id,
            row.name,
            row.data,
            row.sort_order,
            i64::from(row.active)
        ],
    )?;
    Ok(())
}

/// Fields that `PATCH /api/combos/:id` may change.
///
/// `name` and `sort_order` live both as columns and inside the `data` JSON;
/// this patch keeps the two copies in sync. `models` replaces the `models`
/// array wholesale (see [`render_model_items`]); callers must validate first
/// (non-empty, known providers are the admin layer's job).
#[derive(Debug, Clone, Default)]
pub struct ComboMetaPatch {
    pub name: Option<String>,
    pub sort_order: Option<i64>,
    pub is_hidden: Option<bool>,
    pub is_active: Option<bool>,
    pub strategy: Option<String>,
    pub models: Option<Vec<ComboModelSpec>>,
}

/// One model entry for a combo rewrite: provider plus bare model id.
///
/// `model` is the bare id exactly as the router derives it (the stored ref
/// minus its first `provider/` segment), and may itself contain slashes
/// (`"openai/gpt-oss-20b"`, `"nvidia/nemotron-3-super-120b-a12b"`). It is
/// joined verbatim: the server never strips prefixes, so a GET → PATCH
/// round-trip is byte-stable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboModelSpec {
    /// Keep this entry id when set and non-blank; otherwise one is derived.
    pub id: Option<String>,
    pub provider: String,
    pub model: String,
    pub weight: i64,
}

/// Build the `models` JSON array for a combo rewrite.
///
/// New model items are emitted in order with generated ids where missing.
/// When a spec id matches a previous model item, unknown extra keys (e.g. a
/// JS-side `label`) are carried over so a Rust-side edit never drops data it
/// does not model. Array items of any other `kind` are preserved verbatim at
/// the end so a future JS-side kind survives as well.
fn render_model_items(
    combo_name: &str,
    specs: &[ComboModelSpec],
    previous: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    fn slug(text: &str) -> String {
        let mut out = String::new();
        let mut last_dash = true;
        for ch in text.to_lowercase().chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch);
                last_dash = false;
            } else if !last_dash {
                out.push('-');
                last_dash = true;
            }
            if out.len() >= 40 {
                break;
            }
        }
        out.trim_matches('-').to_string()
    }

    let mut taken: HashSet<String> = HashSet::new();
    let mut consumed: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(specs.len());
    for (index, spec) in specs.iter().enumerate() {
        // Verbatim join: `model` is already the bare id, slashes included.
        let bare = spec.model.clone();
        let base = match spec.id.clone().filter(|id| !id.trim().is_empty()) {
            Some(id) => id.trim().to_string(),
            None => format!(
                "{}-model-{}-{}-{}",
                slug(combo_name),
                index + 1,
                slug(&spec.provider),
                slug(&bare)
            ),
        };
        let mut id = base.clone();
        let mut counter = 2;
        while !taken.insert(id.clone()) {
            id = format!("{base}-{counter}");
            counter += 1;
        }
        // Carry over unknown keys from the previous item with the same id.
        let mut item = previous
            .iter()
            .find(|item| item.get("id").and_then(|id| id.as_str()) == Some(id.as_str()))
            .filter(|item| {
                item.get("kind")
                    .and_then(|kind| kind.as_str())
                    .is_none_or(|kind| kind == "model")
            })
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        consumed.insert(id.clone());
        item["id"] = serde_json::Value::String(id);
        item["kind"] = serde_json::Value::String("model".to_string());
        item["model"] = serde_json::Value::String(format!("{}/{}", spec.provider, bare));
        item["providerId"] = serde_json::Value::String(spec.provider.clone());
        item["weight"] = serde_json::Value::from(spec.weight);
        out.push(item);
    }
    for item in previous {
        let id = item.get("id").and_then(|id| id.as_str()).unwrap_or("");
        if consumed.contains(id) {
            continue;
        }
        let is_model = item
            .get("kind")
            .and_then(|kind| kind.as_str())
            .is_none_or(|kind| kind == "model");
        if !is_model {
            out.push(item.clone());
        }
    }
    out
}

/// Update combo metadata, keeping the `data` JSON (`name`, `sortOrder`,
/// `isHidden`, `isActive`) in sync with the columns.
///
/// The archive flag lives in the `active` column (ADR-015) —
/// `list_active_combos` filters on it — and is mirrored into the JSON for
/// UI consumers.
///
/// Returns the updated row, or `None` when `id` does not exist. A duplicate
/// `name` surfaces as a SQLite unique-constraint error for the caller to map.
pub fn update_combo_meta(
    conn: &Connection,
    id: &str,
    patch: &ComboMetaPatch,
) -> Result<Option<ComboRow>> {
    let Some(current) = get_combo(conn, id)? else {
        return Ok(None);
    };
    let mut data: serde_json::Value =
        serde_json::from_str(&current.data).unwrap_or(serde_json::json!({}));
    if !data.is_object() {
        data = serde_json::json!({});
    }
    let name = patch.name.clone().unwrap_or(current.name);
    let sort_order = patch.sort_order.unwrap_or(current.sort_order);
    let active = patch.is_active.unwrap_or(current.active);
    if let Some(hidden) = patch.is_hidden {
        data["isHidden"] = serde_json::Value::Bool(hidden);
    }
    if let Some(active) = patch.is_active {
        data["isActive"] = serde_json::Value::Bool(active);
    }
    if let Some(strategy) = patch.strategy.clone() {
        data["strategy"] = serde_json::Value::String(strategy);
    }
    if let Some(specs) = patch.models.as_deref() {
        let previous: Vec<serde_json::Value> = data
            .get("models")
            .and_then(|models| models.as_array())
            .cloned()
            .unwrap_or_default();
        data["models"] = serde_json::Value::Array(render_model_items(&name, specs, &previous));
    }
    data["name"] = serde_json::Value::String(name.clone());
    data["sortOrder"] = serde_json::Value::from(sort_order);
    let data_text = serde_json::to_string(&data)?;
    conn.execute(
        "UPDATE combos SET name = ?1, data = ?2, sort_order = ?3, active = ?4, \
         updated_at = datetime('now') WHERE id = ?5",
        params![name, data_text, sort_order, i64::from(active), id],
    )?;
    get_combo(conn, id)
}

/// Fields that `PATCH /api/connections/:id` may change.
///
/// Secrets are deliberately not patchable here; credential rotation stays a
/// JS-dashboard/CLI operation until the Rust side owns decryption.
#[derive(Debug, Clone, Default)]
pub struct ConnectionMetaPatch {
    pub name: Option<String>,
    pub is_active: Option<bool>,
    pub priority: Option<i64>,
    /// Already-encrypted proxy URL to store.
    ///
    /// The repository never sees the plaintext: encryption is the gateway's
    /// job, the same one it does for tokens.
    pub proxy_url: Option<String>,
    /// Remove the stored proxy URL (and let the row go direct).
    pub clear_proxy: bool,
    /// Toggle the stored proxy without deleting it.
    pub proxy_enabled: Option<bool>,
    /// Non-secret JSON sidecar (masked proxy summary, account id).
    pub provider_specific_data: Option<String>,
}

/// Update connection metadata. Returns the updated row, or `None` when `id`
/// does not exist.
///
/// Note: flipping `is_active` only takes effect on the live gateway after a
/// restart, because backends are built once at startup. Callers should tell
/// the user that.
pub fn update_connection_meta(
    conn: &Connection,
    id: &str,
    patch: &ConnectionMetaPatch,
) -> Result<Option<ConnectionRow>> {
    let Some(current) = get_connection(conn, id)? else {
        return Ok(None);
    };
    let name = patch.name.clone().or(current.name);
    let is_active = patch.is_active.unwrap_or(current.is_active);
    let priority = patch.priority.unwrap_or(current.priority);
    let proxy_url = if patch.clear_proxy {
        None
    } else {
        patch.proxy_url.clone().or(current.proxy_url)
    };
    let proxy_enabled = patch.proxy_enabled.unwrap_or(current.proxy_enabled);
    let provider_specific_data = patch
        .provider_specific_data
        .clone()
        .or(current.provider_specific_data);
    conn.execute(
        "UPDATE provider_connections SET name = ?1, is_active = ?2, priority = ?3, \
         proxy_url = ?4, proxy_enabled = ?5, provider_specific_data = ?6, \
         updated_at = datetime('now') WHERE id = ?7",
        params![
            name,
            i64::from(is_active),
            priority,
            proxy_url,
            i64::from(proxy_enabled),
            provider_specific_data,
            id
        ],
    )?;
    get_connection(conn, id)
}

/// Read a `key_value` setting.
pub fn kv_get(conn: &Connection, namespace: &str, key: &str) -> Result<Option<String>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM key_value WHERE namespace = ?1 AND key = ?2",
            params![namespace, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value)
}

/// Write a `key_value` setting.
pub fn kv_set(conn: &Connection, namespace: &str, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO key_value (namespace, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value",
        params![namespace, key, value],
    )?;
    Ok(())
}

/// Delete a `key_value` setting.
pub fn kv_delete(conn: &Connection, namespace: &str, key: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM key_value WHERE namespace = ?1 AND key = ?2",
        params![namespace, key],
    )?;
    Ok(())
}

/// A `provider_connections` row shaped for the admin UI (no secrets).
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionSummary {
    pub id: String,
    pub provider: String,
    pub name: Option<String>,
    /// Account email recorded at login (OAuth rows; never a secret).
    pub email: Option<String>,
    pub auth_type: Option<String>,
    pub is_active: bool,
    pub priority: i64,
    pub expires_at: Option<String>,
    pub test_status: Option<String>,
    pub last_error: Option<String>,
    /// Whether the row carries a usable secret (never the secret itself).
    pub has_credential: bool,
    /// Whether a pinned egress URL is stored (never the URL itself).
    pub has_proxy: bool,
    /// Whether the stored egress is in force.
    pub proxy_enabled: bool,
    /// Non-secret JSON sidecar (account id, masked proxy summary).
    pub provider_specific_data: Option<String>,
}

/// List every connection, active first, for the admin UI.
pub fn list_connections(conn: &Connection) -> Result<Vec<ConnectionSummary>> {
    let mut statement = conn.prepare(
        "SELECT id, provider, name, email, auth_type, is_active, priority, \
                expires_at, test_status, last_error, access_token, api_key, \
                proxy_url, proxy_enabled, provider_specific_data \
         FROM provider_connections ORDER BY is_active DESC, provider ASC, priority DESC",
    )?;
    let rows = statement.query_map([], |row| {
        let access_token: Option<String> = row.get("access_token")?;
        let api_key: Option<String> = row.get("api_key")?;
        let has_credential = [access_token, api_key]
            .iter()
            .flatten()
            .any(|secret| !secret.is_empty());
        Ok(ConnectionSummary {
            id: row.get("id")?,
            provider: row.get("provider")?,
            name: row.get("name")?,
            email: row.get("email")?,
            auth_type: row.get("auth_type")?,
            is_active: row.get::<_, Option<i64>>("is_active")?.unwrap_or(0) != 0,
            priority: row.get::<_, Option<i64>>("priority")?.unwrap_or(0),
            expires_at: row.get("expires_at")?,
            test_status: row.get("test_status")?,
            last_error: row.get("last_error")?,
            has_credential,
            has_proxy: row
                .get::<_, Option<String>>("proxy_url")?
                .is_some_and(|url| !url.trim().is_empty()),
            proxy_enabled: row.get::<_, Option<i64>>("proxy_enabled")?.unwrap_or(1) != 0,
            provider_specific_data: row.get("provider_specific_data")?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// One `(key, requests, tokens_in, tokens_out)` aggregate row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageBucket {
    pub key: String,
    pub requests: i64,
    pub tokens_input: i64,
    pub tokens_output: i64,
}

/// Aggregate usage since `since` (a SQLite datetime modifier, e.g. `-7 days`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsageSummary {
    pub requests: i64,
    pub successes: i64,
    pub tokens_input: i64,
    pub tokens_output: i64,
    pub tokens_cache_read: i64,
    /// `latency_ms` percentiles over the same window as the sums above.
    pub latency: LatencyPercentiles,
    pub by_provider: Vec<UsageBucket>,
    pub by_model: Vec<UsageBucket>,
}

/// `latency_ms` percentiles over a usage window. Each figure is `None` when
/// the window holds no rows at all — never a fabricated `Some(0)`, which a
/// dashboard would render as a real measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencyPercentiles {
    pub p50_ms: Option<i64>,
    pub p95_ms: Option<i64>,
    pub p99_ms: Option<i64>,
}

/// Re-spell a timestamp expression as the canonical `YYYY-MM-DD HH:MM:SS`
/// prefix, so TEXT comparison against a cutoff is order-preserving.
///
/// `usage_history.timestamp` holds two spellings: SQLite's own
/// (`2026-09-22 20:25:19`, written by `datetime('now')`) and the ISO-8601 one
/// (`2026-09-22T20:25:19.000Z`, written by the Node server). Compared raw, `'T'`
/// sorts after `' '`, so a boundary-day ISO row looked hours later than a
/// cutoff written in the SQLite spelling and landed in a window it predates.
/// Both writers store UTC, so both sides of the comparison are normalised and
/// only the 19 shared leading characters are compared.
fn ts_prefix(expression: &str) -> String {
    format!("substr(replace(replace({expression}, 'T', ' '), 'Z', ''), 1, 19)")
}

/// The `usage_history.timestamp` window predicate shared by every read here.
///
/// Same `ts_prefix` normalisation on both sides as [`usage_summary`], so a new
/// reader cannot accidentally add a second (or no) normalisation.
fn usage_window(since_param: usize) -> String {
    format!(
        "{} >= {}",
        ts_prefix("timestamp"),
        ts_prefix(&format!("datetime('now', ?{since_param})"))
    )
}

/// Summarise `usage_history` for the dashboard.
pub fn usage_summary(conn: &Connection, since: &str, top: usize) -> Result<UsageSummary> {
    let mut summary = UsageSummary::default();

    let window = usage_window(1);
    let totals = conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(success), 0), \
             COALESCE(SUM(tokens_input), 0), COALESCE(SUM(tokens_output), 0), \
             COALESCE(SUM(tokens_cache_read), 0) \
             FROM usage_history WHERE {window}"
        ),
        params![since],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        },
    )?;
    summary.requests = totals.0;
    summary.successes = totals.1;
    summary.tokens_input = totals.2;
    summary.tokens_output = totals.3;
    summary.tokens_cache_read = totals.4;
    summary.latency = latency_percentiles(conn, since)?;

    summary.by_provider = buckets(conn, "provider", since, top)?;
    summary.by_model = buckets(conn, "model", since, top)?;
    Ok(summary)
}

/// The nearest-rank percentile of an **ascending** `values` slice: rank
/// `ceil(quantile * n)`, 1-based and clamped to the last element, so every
/// `quantile` in `(0, 1]` returns an observed sample rather than an
/// interpolation between two of them.
///
/// Nearest-rank, not linear interpolation: it is exact for a single-request
/// window (p50 of `[7]` is `7`) and needs no fractional output type, which
/// matters here because `latency_ms` is a millisecond integer. An empty slice
/// yields `None` — an empty window has no percentile, and must not panic.
fn nearest_rank(values: &[i64], quantile: f64) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let rank = (quantile * values.len() as f64).ceil().max(1.0) as usize;
    values.get(rank.min(values.len()) - 1).copied()
}

/// p50/p95/p99 of `usage_history.latency_ms` over the `since` window.
///
/// SQLite has no percentile aggregate, so the sample is read in full and
/// reduced in Rust. Every row in the window contributes its recorded value —
/// no success filter and no dropping of the schema's `latency_ms` default of
/// `0` — so the figures describe the window the dashboard asks for, not a
/// filtered one.
fn latency_percentiles(conn: &Connection, since: &str) -> Result<LatencyPercentiles> {
    let window = usage_window(1);
    let mut statement = conn.prepare(&format!(
        "SELECT COALESCE(latency_ms, 0) FROM usage_history WHERE {window}"
    ))?;
    let mut samples: Vec<i64> = statement
        .query_map(params![since], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    samples.sort_unstable();
    Ok(LatencyPercentiles {
        p50_ms: nearest_rank(&samples, 0.50),
        p95_ms: nearest_rank(&samples, 0.95),
        p99_ms: nearest_rank(&samples, 0.99),
    })
}

/// One `usage_history` row, reduced to exactly what pricing needs: the model
/// to look up plus the five token counts and the latency.
///
/// USD cannot be computed here — the price table lives in the `usage` crate —
/// so this is the seam: a caller prices each row and reduces the resulting
/// `Vec<f64>` with [`nearest_rank`] itself. `None` on `model` is what makes an
/// unpriced row reportable as unknown rather than silently free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageCostRow {
    pub model: Option<String>,
    pub tokens_input: i64,
    pub tokens_output: i64,
    pub tokens_cache_read: i64,
    pub tokens_cache_creation: i64,
    pub tokens_reasoning: i64,
    pub latency_ms: i64,
}

/// Every `usage_history` row in the `since` window, unaggregated, in one
/// query — the input a cost percentile has to be computed from.
///
/// A percentile cannot be derived from the sums in [`UsageSummary`] (the
/// distribution is exactly what is lost), and no SQL-level histogram exists
/// to approximate it, so the raw rows go across. `since` is a SQLite datetime
/// modifier (`-7 days`), the same parameter [`usage_summary`] takes, and the
/// window is normalised through the same [`ts_prefix`] helper.
pub fn usage_cost_rows_in_window(conn: &Connection, since: &str) -> Result<Vec<UsageCostRow>> {
    let window = usage_window(1);
    let mut statement = conn.prepare(&format!(
        "SELECT model, COALESCE(tokens_input, 0), COALESCE(tokens_output, 0), \
                COALESCE(tokens_cache_read, 0), COALESCE(tokens_cache_creation, 0), \
                COALESCE(tokens_reasoning, 0), COALESCE(latency_ms, 0) \
         FROM usage_history WHERE {window}"
    ))?;
    let rows = statement.query_map(params![since], |row| {
        Ok(UsageCostRow {
            model: row.get(0)?,
            tokens_input: row.get(1)?,
            tokens_output: row.get(2)?,
            tokens_cache_read: row.get(3)?,
            tokens_cache_creation: row.get(4)?,
            tokens_reasoning: row.get(5)?,
            latency_ms: row.get(6)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// How many rows a retention sweep removed from each table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PurgeOutcome {
    pub usage_history: usize,
    pub call_logs: usize,
}

/// Delete `usage_history` and `call_logs` rows older than
/// `retention_days` days, and report how many went from each table.
///
/// `retention_days == 0` means **keep everything** and deletes nothing. It is
/// the documented "retention off" setting, and the arithmetic that would make
/// it "delete all history" is the classic way a sweep eats a database, so it
/// short-circuits before any `DELETE` is prepared.
///
/// The cutoff is strict (`<`): a row stamped exactly at it is kept, so
/// `retention_days = 7` keeps the last seven whole days rather than the last
/// seven days minus one second. Both timestamp spellings are compared through
/// [`ts_prefix`], which — like every reader here — means the sweep forfeits
/// `idx_uh_timestamp`/`idx_cl_timestamp` for the re-spelled expression and
/// scans. Correctness over speed: a sweep runs on a schedule, not per request.
pub fn purge_usage_older_than(conn: &Connection, retention_days: u32) -> Result<PurgeOutcome> {
    if retention_days == 0 {
        return Ok(PurgeOutcome::default());
    }
    let since = format!("-{retention_days} days");
    let older_than = format!(
        "{} < {}",
        ts_prefix("timestamp"),
        ts_prefix("datetime('now', ?1)")
    );
    let mut outcome = PurgeOutcome::default();
    for (table, deleted) in [
        ("usage_history", &mut outcome.usage_history),
        ("call_logs", &mut outcome.call_logs),
    ] {
        // `table` is a fixed literal chosen here, never user input.
        *deleted = conn.execute(
            &format!("DELETE FROM {table} WHERE {older_than}"),
            params![since],
        )?;
    }
    Ok(outcome)
}

/// Ids of the active `provider_connections` rows for `provider`, in selection
/// order (`priority DESC, id ASC`).
///
/// When a provider has several active rows the gateway needs the *ids* to
/// record which one served a request, without the caller writing its own SQL
/// against a schema it does not own.
///
/// Index: `idx_pc_priority ON provider_connections(provider, priority)`
/// (schema_base.sql:49) already covers this — `EXPLAIN QUERY PLAN` reports
/// `SEARCH provider_connections USING INDEX idx_pc_priority (provider=?)`,
/// with the index's own `priority DESC` ordering satisfying the first sort key
/// and a temp b-tree only for the `id ASC` tiebreak. `idx_pc_active`
/// (`is_active`, schema_base.sql:48) is not chosen: it cannot carry the
/// `provider` equality, so it would only add a filter pass.
pub fn active_connection_ids(conn: &Connection, provider: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT id FROM provider_connections \
         WHERE is_active = 1 AND provider = ?1 \
         ORDER BY priority DESC, id ASC",
    )?;
    let rows = statement.query_map(params![provider], |row| row.get(0))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

fn buckets(conn: &Connection, column: &str, since: &str, top: usize) -> Result<Vec<UsageBucket>> {
    // `column` is a fixed identifier chosen by the caller, never user input.
    let window = usage_window(1);
    let sql = format!(
        "SELECT COALESCE({column}, 'unknown') AS key, COUNT(*), \
                COALESCE(SUM(tokens_input), 0), COALESCE(SUM(tokens_output), 0) \
         FROM usage_history WHERE {window} \
         GROUP BY key ORDER BY COUNT(*) DESC LIMIT ?2"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params![since, top as i64], |row| {
        Ok(UsageBucket {
            key: row.get(0)?,
            requests: row.get(1)?,
            tokens_input: row.get(2)?,
            tokens_output: row.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// A recent request as the dashboard shows it (no bodies, no secrets).
#[derive(Debug, Clone, PartialEq)]
pub struct CallLogSummary {
    pub timestamp: String,
    pub model: Option<String>,
    pub requested_model: Option<String>,
    pub provider: Option<String>,
    pub status: Option<i64>,
    pub duration_ms: Option<i64>,
    pub tokens_input: Option<i64>,
    pub tokens_output: Option<i64>,
    pub combo_name: Option<String>,
    pub error_summary: Option<String>,
}

/// Most recent `call_logs` rows, newest first.
pub fn recent_calls(conn: &Connection, limit: usize) -> Result<Vec<CallLogSummary>> {
    let mut statement = conn.prepare(
        "SELECT timestamp, model, requested_model, provider, status, duration, \
                tokens_in, tokens_out, combo_name, error_summary \
         FROM call_logs ORDER BY timestamp DESC LIMIT ?1",
    )?;
    let rows = statement.query_map(params![limit as i64], |row| {
        Ok(CallLogSummary {
            timestamp: row.get(0)?,
            model: row.get(1)?,
            requested_model: row.get(2)?,
            provider: row.get(3)?,
            status: row.get(4)?,
            duration_ms: row.get(5)?,
            tokens_input: row.get(6)?,
            tokens_output: row.get(7)?,
            combo_name: row.get(8)?,
            error_summary: row.get(9)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// Number of API keys that can still authenticate.
///
/// Mirrors [`find_usable_api_key`] — callers treat this count as a security
/// signal, so revoked, banned, inactive, expired and secret-less rows must not
/// be counted. Expiry goes through the same [`timestamp_expired`] helper as the
/// auth hot path (rather than a SQL comparison) because `expires_at` mixes both
/// timestamp spellings; a malformed value is rejected by both.
pub fn count_active_api_keys(conn: &Connection) -> Result<usize> {
    let mut statement = conn.prepare(
        "SELECT expires_at FROM api_keys \
         WHERE revoked_at IS NULL AND COALESCE(is_banned, 0) = 0 \
           AND COALESCE(is_active, 1) = 1 AND COALESCE(TRIM(key), '') <> ''",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, Option<String>>(0))?;
    let now = unix_now();
    let mut count = 0usize;
    for expires_at in rows {
        if let Ok(false) = timestamp_expired(expires_at?.as_deref(), now) {
            count += 1;
        }
    }
    Ok(count)
}

/// Dimensions an intelligence snapshot may score.
///
/// Kept in step with the migration CHECK: a typo is refused in SQL rather than
/// stored as an extra dimension no selector would ever read.
pub const INTELLIGENCE_DIMENSIONS: [&str; 4] = ["general", "coding", "agentic", "vision"];

/// One row of the append-only `model_intelligence` journal.
///
/// `score` is the value for `dimension`; `None` means the source published no
/// score (unknown), never 0. The fact columns (`context`, `tools`, `vision`,
/// `reasoning`, `free_route`) are nullable for the same reason: unknown is not
/// false and not zero.
#[derive(Debug, Clone, PartialEq)]
pub struct IntelligenceRow {
    pub provider: String,
    pub model_id: String,
    pub dimension: String,
    pub score: Option<f64>,
    pub as_of: String,
    pub source: String,
    pub source_url: String,
    pub confidence: Option<String>,
    pub aa_slug: Option<String>,
    pub slug_alias: Option<String>,
    pub time_per_task_min: Option<f64>,
    pub cost_per_task_usd: Option<f64>,
    pub price_in: Option<f64>,
    pub price_out: Option<f64>,
    pub context: Option<i64>,
    pub tools: Option<bool>,
    pub vision: Option<bool>,
    pub reasoning: Option<bool>,
    pub free_route: Option<bool>,
    pub raw_ref: Option<String>,
}

const INTELLIGENCE_COLUMNS: &str = "provider, model_id, dimension, score, as_of, source, \
    source_url, confidence, aa_slug, slug_alias, time_per_task_min, cost_per_task_usd, \
    price_in, price_out, context, tools, vision, reasoning, free_route, raw_ref";

fn map_intelligence(row: &rusqlite::Row<'_>) -> rusqlite::Result<IntelligenceRow> {
    Ok(IntelligenceRow {
        provider: row.get("provider")?,
        model_id: row.get("model_id")?,
        dimension: row.get("dimension")?,
        score: row.get("score")?,
        as_of: row.get("as_of")?,
        source: row.get("source")?,
        source_url: row.get("source_url")?,
        confidence: row.get("confidence")?,
        aa_slug: row.get("aa_slug")?,
        slug_alias: row.get("slug_alias")?,
        time_per_task_min: row.get("time_per_task_min")?,
        cost_per_task_usd: row.get("cost_per_task_usd")?,
        price_in: row.get("price_in")?,
        price_out: row.get("price_out")?,
        context: row.get("context")?,
        tools: row.get::<_, Option<i64>>("tools")?.map(|value| value != 0),
        vision: row.get::<_, Option<i64>>("vision")?.map(|value| value != 0),
        reasoning: row
            .get::<_, Option<i64>>("reasoning")?
            .map(|value| value != 0),
        free_route: row
            .get::<_, Option<i64>>("free_route")?
            .map(|value| value != 0),
        raw_ref: row.get("raw_ref")?,
    })
}

/// Write one snapshot row.
///
/// A row is identified by (provider, model_id, dimension, as_of, source) and
/// the journal is strictly append-only: an identical re-import is a no-op,
/// while the same identity carrying different values is refused by the
/// migration-008 trigger instead of being overwritten — a silent rewrite of a
/// past reading destroys provenance. A newer as_of appends a new row and
/// becomes the latest for the dimension. The Python importer applies the same
/// rule, and rejects its whole snapshot when it meets such a conflict.
pub fn insert_model_intelligence(conn: &Connection, row: &IntelligenceRow) -> Result<()> {
    conn.execute(
        "INSERT INTO model_intelligence (
            provider, model_id, dimension, score, as_of, source, source_url,
            confidence, aa_slug, slug_alias, time_per_task_min, cost_per_task_usd,
            price_in, price_out, context, tools, vision, reasoning, free_route, raw_ref
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20
         ) ON CONFLICT(provider, model_id, dimension, as_of, source) DO NOTHING",
        params![
            row.provider,
            row.model_id,
            row.dimension,
            row.score,
            row.as_of,
            row.source,
            row.source_url,
            row.confidence,
            row.aa_slug,
            row.slug_alias,
            row.time_per_task_min,
            row.cost_per_task_usd,
            row.price_in,
            row.price_out,
            row.context,
            row.tools,
            row.vision,
            row.reasoning,
            row.free_route,
            row.raw_ref,
        ],
    )?;
    Ok(())
}

/// Import a whole snapshot in one transaction; returns the number of rows
/// handed in. Re-importing the same snapshot is a no-op (see
/// [`insert_model_intelligence`]).
pub fn import_model_intelligence(conn: &mut Connection, rows: &[IntelligenceRow]) -> Result<usize> {
    let transaction = conn.transaction()?;
    for row in rows {
        insert_model_intelligence(&transaction, row)?;
    }
    transaction.commit()?;
    Ok(rows.len())
}

/// Source-url prefix that marks a test-only snapshot.
///
/// The importer already refuses these rows unless it runs with tests-only
/// --allow-synthetic; the runtime readers below exclude them as well, so a
/// fixture imported into a working database can neither be selected by Auto
/// nor shadow a measured score with a newer date. The prefix is compared
/// case-sensitively (GLOB) and matches the Python rule exactly.
pub const SYNTHETIC_SOURCE_URL_PREFIX: &str = "synthetic:";

/// Latest-row SQL over the journal, choosing the newest as_of per dimension
/// among non-synthetic rows only.
///
/// It deliberately does not read model_intelligence_latest: that view is the
/// shared artefact for the importer and picks by as_of alone, while the runtime
/// must ignore synthetic rows before choosing a winner.
fn latest_intelligence_sql() -> String {
    format!(
        "SELECT {INTELLIGENCE_COLUMNS} \
         FROM model_intelligence AS mi \
         WHERE mi.source_url NOT GLOB '{SYNTHETIC_SOURCE_URL_PREFIX}*' \
           AND mi.id = ( \
               SELECT cand.id \
               FROM model_intelligence AS cand \
               WHERE cand.provider = mi.provider \
                 AND cand.model_id = mi.model_id \
                 AND cand.dimension = mi.dimension \
                 AND cand.source_url NOT GLOB '{SYNTHETIC_SOURCE_URL_PREFIX}*' \
               ORDER BY cand.as_of DESC, cand.id DESC \
               LIMIT 1 \
           )"
    )
}

/// The newest non-synthetic row of each dimension for one provider/model,
/// ordered by dimension. A dimension the snapshot never scored is absent, not
/// null.
pub fn latest_intelligence_for(
    conn: &Connection,
    provider: &str,
    model_id: &str,
) -> Result<Vec<IntelligenceRow>> {
    let mut statement = conn.prepare(&format!(
        "{} AND provider = ?1 AND model_id = ?2 ORDER BY dimension",
        latest_intelligence_sql()
    ))?;
    let rows = statement.query_map(params![provider, model_id], map_intelligence)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// The IntelligenceStore load path: same contract as
/// [`latest_intelligence`] — fallible, synthetic rows excluded.
pub fn read_latest_intelligence(conn: &Connection) -> Result<Vec<IntelligenceRow>> {
    latest_intelligence(conn)
}

/// The newest non-synthetic row of every dimension of every model, for the
/// startup load of the intelligence store.
///
/// Fallible on purpose: the store must be able to tell a database failure
/// (retry, keep the previous snapshot, report the error on reload) from an
/// empty snapshot (a real "no intelligence yet"). An unreadable query is an
/// error, not an empty Vec.
pub fn latest_intelligence(conn: &Connection) -> Result<Vec<IntelligenceRow>> {
    let mut statement = conn.prepare(&format!(
        "{} ORDER BY provider, model_id, dimension",
        latest_intelligence_sql()
    ))?;
    let rows = statement.query_map([], map_intelligence)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(crate::error::DbError::from)
}

/// One dimension requirement of a task class.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskDemandRequirement {
    pub dimension: String,
    pub min_score: f64,
}

/// A task class and the intelligence it needs, seeded from the plan and
/// calibrated by snapshot. `None` flags mean the class states no requirement.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskDemandRow {
    pub task_class: String,
    pub needs_tools: Option<bool>,
    pub needs_vision: Option<bool>,
    pub needs_reasoning: Option<bool>,
    pub source: Option<String>,
    pub as_of: Option<String>,
    pub notes: Option<String>,
    pub requirements: Vec<TaskDemandRequirement>,
}

/// Every task class with its dimension requirements, ordered by class.
pub fn list_task_demand(conn: &Connection) -> Vec<TaskDemandRow> {
    let mut classes: Vec<TaskDemandRow> = match conn.prepare(
        "SELECT task_class, needs_tools, needs_vision, needs_reasoning, source, as_of, notes
         FROM task_demand ORDER BY task_class",
    ) {
        Ok(mut statement) => {
            let rows = statement.query_map([], |row| {
                Ok(TaskDemandRow {
                    task_class: row.get(0)?,
                    needs_tools: row.get::<_, Option<i64>>(1)?.map(|value| value != 0),
                    needs_vision: row.get::<_, Option<i64>>(2)?.map(|value| value != 0),
                    needs_reasoning: row.get::<_, Option<i64>>(3)?.map(|value| value != 0),
                    source: row.get(4)?,
                    as_of: row.get(5)?,
                    notes: row.get(6)?,
                    requirements: Vec::new(),
                })
            });
            match rows {
                Ok(rows) => rows.flatten().collect(),
                Err(_) => return Vec::new(),
            }
        }
        Err(_) => return Vec::new(),
    };

    if let Ok(mut statement) = conn.prepare(
        "SELECT task_class, dimension, min_score FROM task_demand_requirement
         ORDER BY task_class, dimension",
    ) && let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            TaskDemandRequirement {
                dimension: row.get(1)?,
                min_score: row.get(2)?,
            },
        ))
    }) {
        for (task_class, requirement) in rows.flatten() {
            if let Some(class) = classes
                .iter_mut()
                .find(|class| class.task_class == task_class)
            {
                class.requirements.push(requirement);
            }
        }
    }
    classes
}

/// Insert or replace one task class and its requirements.
pub fn upsert_task_demand(conn: &Connection, row: &TaskDemandRow) -> Result<()> {
    conn.execute(
        "INSERT INTO task_demand
            (task_class, needs_tools, needs_vision, needs_reasoning, source, as_of, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(task_class) DO UPDATE SET
            needs_tools = excluded.needs_tools,
            needs_vision = excluded.needs_vision,
            needs_reasoning = excluded.needs_reasoning,
            source = excluded.source,
            as_of = excluded.as_of,
            notes = excluded.notes",
        params![
            row.task_class,
            row.needs_tools,
            row.needs_vision,
            row.needs_reasoning,
            row.source,
            row.as_of,
            row.notes,
        ],
    )?;
    conn.execute(
        "DELETE FROM task_demand_requirement WHERE task_class = ?1",
        params![row.task_class],
    )?;
    for requirement in &row.requirements {
        conn.execute(
            "INSERT INTO task_demand_requirement (task_class, dimension, min_score)
             VALUES (?1, ?2, ?3)",
            params![row.task_class, requirement.dimension, requirement.min_score],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn migrated() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        db
    }

    fn sample_connection(id: &str) -> ConnectionRow {
        ConnectionRow {
            id: id.to_string(),
            provider: "grok-cli".to_string(),
            auth_type: Some("oauth".to_string()),
            name: None,
            email: Some("user@example.com".to_string()),
            priority: 10,
            is_active: true,
            access_token: Some("tok".to_string()),
            refresh_token: Some("ref".to_string()),
            expires_at: None,
            api_key: None,
            proxy_url: None,
            proxy_enabled: true,
            provider_specific_data: None,
        }
    }

    #[test]
    fn connection_proxy_round_trips_and_patches() {
        let db = migrated();
        let guard = db.connection();
        let mut row = sample_connection("proxy-row");
        row.proxy_url = Some("enc:v1:proxy-ciphertext".to_string());
        upsert_connection(&guard, &row).unwrap();

        let loaded = get_connection(&guard, "proxy-row").unwrap().unwrap();
        assert_eq!(loaded.proxy_url.as_deref(), Some("enc:v1:proxy-ciphertext"));
        assert!(loaded.proxy_enabled);

        // Toggle without deleting the stored URL.
        let patch = ConnectionMetaPatch {
            proxy_enabled: Some(false),
            ..Default::default()
        };
        let updated = update_connection_meta(&guard, "proxy-row", &patch)
            .unwrap()
            .unwrap();
        assert!(!updated.proxy_enabled);
        assert!(updated.proxy_url.is_some());

        // Clear removes it entirely.
        let patch = ConnectionMetaPatch {
            clear_proxy: true,
            ..Default::default()
        };
        let updated = update_connection_meta(&guard, "proxy-row", &patch)
            .unwrap()
            .unwrap();
        assert!(updated.proxy_url.is_none());

        let summaries = list_connections(&guard).unwrap();
        let summary = summaries
            .iter()
            .find(|summary| summary.id == "proxy-row")
            .unwrap();
        assert!(!summary.has_proxy);
    }

    #[test]
    fn connection_proxy_is_visible_to_the_summary() {
        let db = migrated();
        let guard = db.connection();
        let mut row = sample_connection("proxy-visible");
        row.proxy_url = Some("enc:v1:ciphertext".to_string());
        upsert_connection(&guard, &row).unwrap();

        let summaries = list_connections(&guard).unwrap();
        let summary = summaries
            .iter()
            .find(|summary| summary.id == "proxy-visible")
            .unwrap();
        assert!(summary.has_proxy);
        assert!(summary.proxy_enabled);
        assert!(summary.provider_specific_data.is_none());
    }

    #[test]
    fn agentrouter_inactive_key_cannot_supply_models_to_the_active_account() {
        let db = migrated();
        let guard = db.connection();
        for (id, active) in [("current", true), ("old", false)] {
            let mut row = sample_connection(id);
            row.provider = "agentrouter".to_owned();
            row.is_active = active;
            upsert_connection(&guard, &row).unwrap();
            replace_provider_catalog(&guard, "agentrouter", id, &[(id.to_owned(), None)]).unwrap();
        }
        for evict in [false, true] {
            assert_eq!(
                catalog_snapshot_evicted(&guard, evict, 1)["agentrouter"],
                ["current"]
            );
        }
        assert_eq!(list_provider_catalog(&guard).len(), 1);
    }

    #[test]
    fn disabled_non_agentrouter_connection_rows_do_not_supply_catalog() {
        let db = migrated();
        let guard = db.connection();
        for (id, active) in [("on", true), ("off", false)] {
            let mut row = sample_connection(id);
            row.provider = "siliconflow".to_owned();
            row.is_active = active;
            upsert_connection(&guard, &row).unwrap();
            replace_provider_catalog(
                &guard,
                "siliconflow",
                id,
                &[(format!("model-from-{id}"), None)],
            )
            .unwrap();
        }
        let snap = catalog_snapshot_evicted(&guard, false, 0);
        assert_eq!(
            snap.get("siliconflow").cloned(),
            Some(vec!["model-from-on".to_string()])
        );
        assert_eq!(list_provider_catalog(&guard).len(), 1);
    }

    #[test]
    fn connections_round_trip_and_active_order() {
        let db = migrated();
        let guard = db.connection();

        upsert_connection(&guard, &sample_connection("c-low")).unwrap();
        let mut high = sample_connection("c-high");
        high.priority = 99;
        upsert_connection(&guard, &high).unwrap();
        let mut off = sample_connection("c-off");
        off.is_active = false;
        upsert_connection(&guard, &off).unwrap();

        let active = list_active_connections(&guard, Some("grok-cli")).unwrap();
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].id, "c-high");
        assert_eq!(active[1].id, "c-low");

        let fetched = get_connection(&guard, "c-low").unwrap().unwrap();
        assert_eq!(fetched.email.as_deref(), Some("user@example.com"));

        assert!(get_connection(&guard, "missing").unwrap().is_none());
    }

    #[test]
    fn api_keys_round_trip_by_secret() {
        let db = migrated();
        let guard = db.connection();

        insert_api_key(
            &guard,
            &ApiKeyRow {
                id: "k1".to_string(),
                name: "test".to_string(),
                key: "sk-test-123".to_string(),
                allowed_models: "[\"*\"]".to_string(),
                no_log: false,
            },
        )
        .unwrap();

        let fetched = get_api_key_by_key(&guard, "sk-test-123").unwrap().unwrap();
        assert_eq!(fetched.id, "k1");
        assert!(get_api_key_by_key(&guard, "sk-nope").unwrap().is_none());
    }

    #[test]
    fn timestamps_parse_both_spellings() {
        assert_eq!(parse_db_timestamp("1970-01-01 00:00:00"), Some(0));
        assert_eq!(parse_db_timestamp("2026-09-17 13:00:00"), Some(1789650000));
        assert_eq!(
            parse_db_timestamp("2000-02-29T12:30:15.123Z"),
            Some(951827415)
        );
        assert_eq!(
            parse_db_timestamp("2000-02-29T14:30:15+02:00"),
            Some(951827415)
        );
        assert_eq!(parse_db_timestamp("not a date"), None);
        assert_eq!(parse_db_timestamp("2026-13-01 00:00:00"), None);
        assert_eq!(timestamp_expired(None, 1789650000), Ok(false));
        assert_eq!(timestamp_expired(Some("garbage"), 1789650000), Err(()));
        assert_eq!(
            timestamp_expired(Some("2026-09-17 13:00:01"), 1789650000),
            Ok(false)
        );
        assert_eq!(
            timestamp_expired(Some("2026-09-17 13:00:00"), 1789650000),
            Ok(true)
        );
    }

    #[test]
    fn usable_keys_honour_kill_switches() {
        let db = migrated();
        let guard = db.connection();

        for (id, key) in [
            ("good", "sk-good"),
            ("revoked", "sk-revoked"),
            ("banned", "sk-banned"),
            ("inactive", "sk-inactive"),
            ("expired", "sk-expired"),
        ] {
            guard
                .execute(
                    "INSERT INTO api_keys (id, name, key, created_at) VALUES (?1, ?2, ?3, datetime('now'))",
                    rusqlite::params![id, id, key],
                )
                .unwrap();
        }
        guard
            .execute(
                "UPDATE api_keys SET revoked_at = datetime('now') WHERE id = 'revoked'",
                [],
            )
            .unwrap();
        guard
            .execute("UPDATE api_keys SET is_banned = 1 WHERE id = 'banned'", [])
            .unwrap();
        guard
            .execute(
                "UPDATE api_keys SET is_active = 0 WHERE id = 'inactive'",
                [],
            )
            .unwrap();
        guard
            .execute(
                "UPDATE api_keys SET expires_at = '2001-01-01 00:00:00' WHERE id = 'expired'",
                [],
            )
            .unwrap();

        let usable = find_usable_api_key(&guard, "sk-good").unwrap().unwrap();
        assert_eq!(usable.id, "good");
        for dead in [
            "sk-revoked",
            "sk-banned",
            "sk-inactive",
            "sk-expired",
            "sk-nope",
        ] {
            assert!(
                find_usable_api_key(&guard, dead).unwrap().is_none(),
                "{dead} must not authenticate"
            );
        }
    }

    #[test]
    fn full_keys_insert_list_revoke_restore() {
        let db = migrated();
        let guard = db.connection();

        insert_full_api_key(
            &guard,
            &NewApiKey {
                id: "full-1".to_string(),
                name: "ops".to_string(),
                key: "sk-abc123".to_string(),
                key_prefix: "sk-abc123".to_string(),
                key_hash: api_key_hash("sk-abc123"),
                allowed_models: "[]".to_string(),
                scopes: "[\"manage\"]".to_string(),
            },
        )
        .unwrap();
        let stored_key: String = guard
            .query_row("SELECT key FROM api_keys WHERE id = 'full-1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        // The column holds the marker, not a second copy of the digest and
        // not the secret: neither of those may authenticate.
        assert_ne!(stored_key, api_key_hash("sk-abc123"));
        assert!(!stored_key.contains("sk-abc123"));
        assert!(
            find_usable_api_key(&guard, &stored_key).unwrap().is_none(),
            "whatever sits in api_keys.key must not authenticate"
        );

        let listed = list_api_keys(&guard).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "ops");
        assert!(!listed[0].is_encrypted);
        assert!(find_usable_api_key(&guard, "sk-abc123").unwrap().is_some());

        assert!(set_api_key_revoked(&guard, "full-1", true).unwrap());
        assert!(find_usable_api_key(&guard, "sk-abc123").unwrap().is_none());
        assert!(
            get_api_key_summary(&guard, "full-1")
                .unwrap()
                .unwrap()
                .revoked_at
                .is_some()
        );

        assert!(set_api_key_revoked(&guard, "full-1", false).unwrap());
        assert!(find_usable_api_key(&guard, "sk-abc123").unwrap().is_some());
        assert!(!set_api_key_revoked(&guard, "missing", true).unwrap());
    }

    // --- The `api_keys.key` digest-is-a-credential exploit (W-13 / C-9 / E4).
    //
    // A backup, a copied `storage.sqlite`, a log line or a support export
    // carries the `key` and `key_hash` columns verbatim. Whatever is stored
    // there must not work as a bearer token; only the operator's real secret
    // may authenticate.

    const SECRET: &str = "sk-exploit-synthetic-000000000000";

    fn issue(conn: &Connection, id: &str, secret: &str) {
        insert_full_api_key(
            conn,
            &NewApiKey {
                id: id.to_string(),
                name: id.to_string(),
                key: secret.to_string(),
                key_prefix: secret[..11].to_string(),
                key_hash: api_key_hash(secret),
                allowed_models: "[]".to_string(),
                scopes: "[\"manage\"]".to_string(),
            },
        )
        .unwrap();
    }

    /// The raw `key` / `key_hash` values of one row, straight out of SQLite —
    /// what anyone with a copy of the file is holding.
    fn raw_row(conn: &Connection, id: &str) -> (String, String) {
        conn.query_row(
            "SELECT key, key_hash FROM api_keys WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn stored_key_column_value_is_not_a_credential() {
        let db = migrated();
        let guard = db.connection();
        issue(&guard, "issued", SECRET);

        let (stored_key, _stored_hash) = raw_row(&guard, "issued");

        assert!(
            find_usable_api_key(&guard, SECRET).unwrap().is_some(),
            "the operator's real secret must authenticate"
        );
        assert!(
            find_usable_api_key(&guard, &stored_key).unwrap().is_none(),
            "the value stored in api_keys.key authenticates as a bearer token"
        );
        assert!(
            get_api_key_by_key(&guard, &stored_key).unwrap().is_none(),
            "the plain lookup accepts the value stored in api_keys.key"
        );
    }

    #[test]
    fn stored_digest_is_not_a_credential() {
        let db = migrated();
        let guard = db.connection();
        issue(&guard, "issued", SECRET);

        let (stored_key, stored_hash) = raw_row(&guard, "issued");
        assert_eq!(stored_hash, api_key_hash(SECRET));

        assert!(
            find_usable_api_key(&guard, &stored_hash).unwrap().is_none(),
            "the SHA-256 digest in api_keys.key_hash authenticates as a bearer token"
        );
        assert!(
            get_api_key_by_key(&guard, &stored_hash).unwrap().is_none(),
            "the plain lookup accepts the SHA-256 digest"
        );
        assert_ne!(
            stored_key, stored_hash,
            "api_keys.key must not duplicate the digest"
        );
        assert!(
            !stored_key.contains(SECRET),
            "api_keys.key must not hold a recoverable secret"
        );
    }

    /// Rows the pre-fix build already wrote: the digest sits in *both* columns.
    /// Live databases carry them, so the predicate — not just the writer — has
    /// to refuse the digest.
    #[test]
    fn a_pre_fix_hash_in_key_column_is_rejected() {
        let db = migrated();
        let guard = db.connection();
        let digest = api_key_hash(SECRET);
        guard
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, created_at)
                 VALUES ('legacy-rust', 'legacy-rust', ?1, ?1, 'sk-expl', datetime('now'))",
                params![digest],
            )
            .unwrap();

        assert!(find_usable_api_key(&guard, SECRET).unwrap().is_some());
        assert!(
            find_usable_api_key(&guard, &digest).unwrap().is_none(),
            "a digest duplicated into api_keys.key authenticates"
        );
        assert!(get_api_key_by_key(&guard, &digest).unwrap().is_none());
    }

    /// A `enc:v1:` ciphertext left by the JS server in `key` (with the
    /// plaintext digest in `key_hash`) must be just as unusable as a digest.
    #[test]
    fn an_encrypted_key_column_value_is_not_a_credential() {
        let db = migrated();
        let guard = db.connection();
        let ciphertext = "enc:v1:00112233445566778899aabbccddeeff:aabb:ccdd";
        guard
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, created_at)
                 VALUES ('js-enc', 'js-enc', ?1, ?2, datetime('now'))",
                params![ciphertext, api_key_hash(SECRET)],
            )
            .unwrap();

        assert!(find_usable_api_key(&guard, SECRET).unwrap().is_some());
        assert!(
            find_usable_api_key(&guard, ciphertext).unwrap().is_none(),
            "the ciphertext in api_keys.key authenticates as a bearer token"
        );
    }

    /// Legacy rows hold the plaintext secret in `key`, and the frozen JS server
    /// matches them verbatim. They must keep working — with and without a
    /// backfilled `key_hash`. (`api_keys.key` is UNIQUE, so each row needs its
    /// own secret.)
    #[test]
    fn legacy_plaintext_rows_still_authenticate() {
        let db = migrated();
        let guard = db.connection();
        let second = "sk-exploit-synthetic-legacy-222";
        for (id, secret, backfill) in [
            ("legacy-null", SECRET, false),
            ("legacy-hashed", second, true),
        ] {
            guard
                .execute(
                    "INSERT INTO api_keys (id, name, key, key_hash, created_at)
                     VALUES (?1, ?1, ?2, ?3, datetime('now'))",
                    params![id, secret, backfill.then(|| api_key_hash(secret))],
                )
                .unwrap();
            assert_eq!(
                find_usable_api_key(&guard, secret)
                    .unwrap()
                    .map(|row| row.id),
                Some(id.to_string()),
                "{id}: a legacy plaintext row must still authenticate"
            );
            assert!(
                get_api_key_by_key(&guard, secret).unwrap().is_some(),
                "{id}: the plain lookup must still find it"
            );
        }
        // The backfilled digest is not a credential either.
        assert!(
            find_usable_api_key(&guard, &api_key_hash(second))
                .unwrap()
                .is_none(),
            "a backfilled digest must not authenticate"
        );
    }

    /// A dead row stays dead whichever value is presented.
    #[test]
    fn revoked_banned_and_expired_rows_reject_secret_and_digest() {
        let db = migrated();
        let guard = db.connection();
        for (id, flag) in [
            ("revoked", "revoked_at = datetime('now')"),
            ("banned", "is_banned = 1"),
            ("inactive", "is_active = 0"),
            ("expired", "expires_at = '2001-01-01 00:00:00'"),
        ] {
            issue(&guard, id, &format!("{SECRET}-{id}"));
            guard
                .execute(&format!("UPDATE api_keys SET {flag} WHERE id = '{id}'"), [])
                .unwrap();
        }
        for id in ["revoked", "banned", "inactive", "expired"] {
            let secret = format!("{SECRET}-{id}");
            let (stored_key, stored_hash) = raw_row(&guard, id);
            for presented in [secret.as_str(), stored_key.as_str(), stored_hash.as_str()] {
                assert!(
                    find_usable_api_key(&guard, presented).unwrap().is_none(),
                    "{id}: a dead row must reject {presented}"
                );
            }
        }
    }

    #[test]
    fn issued_keys_do_not_collide() {
        let db = migrated();
        let guard = db.connection();
        let second = "sk-exploit-synthetic-111111111111";
        issue(&guard, "one", SECRET);
        issue(&guard, "two", second);

        assert_eq!(
            find_usable_api_key(&guard, SECRET)
                .unwrap()
                .map(|row| row.id),
            Some("one".to_string())
        );
        assert_eq!(
            find_usable_api_key(&guard, second)
                .unwrap()
                .map(|row| row.id),
            Some("two".to_string())
        );
        for id in ["one", "two"] {
            let (stored_key, stored_hash) = raw_row(&guard, id);
            assert_ne!(stored_key, stored_hash);
            for presented in [stored_key.as_str(), stored_hash.as_str()] {
                assert!(find_usable_api_key(&guard, presented).unwrap().is_none());
                assert!(get_api_key_by_key(&guard, presented).unwrap().is_none());
            }
        }
        assert_eq!(list_api_keys(&guard).unwrap().len(), 2);
        assert_eq!(count_active_api_keys(&guard).unwrap(), 2);
    }

    /// The summary the dashboard lists carries neither the secret nor the
    /// digest, in any field.
    #[test]
    fn listed_summaries_carry_no_secret_or_digest() {
        let db = migrated();
        let guard = db.connection();
        issue(&guard, "issued", SECRET);

        let listed = format!("{:?}", list_api_keys(&guard).unwrap());
        let one = format!("{:?}", get_api_key_summary(&guard, "issued").unwrap());
        let digest = api_key_hash(SECRET);
        for rendered in [&listed, &one] {
            assert!(!rendered.contains(SECRET), "summary leaks the secret");
            assert!(!rendered.contains(&digest), "summary leaks the digest");
        }
    }

    /// `POST /api/keys` needs a non-blank `key` for the *gate* in `auth.rs`
    /// (`TRIM(key) != ''`), or the freshly issued row would read as "no keys
    /// exist" and open the gateway. The placeholder is not blank, and is not
    /// credential-shaped either.
    #[test]
    fn a_hash_only_row_keeps_the_auth_gate_closed() {
        let db = migrated();
        let guard = db.connection();
        issue(&guard, "issued", SECRET);

        let stored_key = raw_row(&guard, "issued").0;
        assert!(!stored_key.trim().is_empty());
        assert_eq!(count_active_api_keys(&guard).unwrap(), 1);
        let summary = get_api_key_summary(&guard, "issued").unwrap().unwrap();
        assert!(!summary.is_encrypted);
    }

    #[test]
    fn combos_round_trip_and_order() {
        let db = migrated();
        let guard = db.connection();

        upsert_combo(
            &guard,
            &ComboRow {
                id: "b".to_string(),
                name: "b-combo".to_string(),
                data: "{}".to_string(),
                sort_order: 2,
                active: false,
            },
        )
        .unwrap();
        upsert_combo(
            &guard,
            &ComboRow {
                id: "a".to_string(),
                name: "a-combo".to_string(),
                data: "{}".to_string(),
                sort_order: 1,
                active: false,
            },
        )
        .unwrap();

        let list = list_combos(&guard).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "a");

        assert_eq!(
            get_combo_by_name(&guard, "b-combo").unwrap().unwrap().id,
            "b"
        );
        assert_eq!(get_combo(&guard, "a").unwrap().unwrap().name, "a-combo");
    }

    #[test]
    fn combo_meta_patch_keeps_json_in_sync() {
        let db = migrated();
        let guard = db.connection();

        upsert_combo(
            &guard,
            &ComboRow {
                id: "c1".to_string(),
                name: "alpha".to_string(),
                data: r#"{"name":"alpha","sortOrder":1,"isHidden":false,"models":[]}"#.to_string(),
                sort_order: 1,
                active: false,
            },
        )
        .unwrap();

        // Regression (ADR-015): patching is_active must flip the `active`
        // column — the flag `list_active_combos` filters on — not just the
        // JSON mirror.
        upsert_combo(
            &guard,
            &ComboRow {
                id: "c2".to_string(),
                name: "gamma".to_string(),
                data: r#"{"name":"gamma","models":[{"id":"m1"}]}"#.to_string(),
                sort_order: 2,
                active: true,
            },
        )
        .unwrap();
        let archived = update_combo_meta(
            &guard,
            "c2",
            &ComboMetaPatch {
                is_active: Some(false),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("row exists");
        assert!(!archived.active);
        assert!(
            list_active_combos(&guard)
                .unwrap()
                .iter()
                .all(|row| row.id != "c2")
        );
        let restored = update_combo_meta(
            &guard,
            "c2",
            &ComboMetaPatch {
                is_active: Some(true),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("row exists");
        assert!(restored.active);
        assert!(
            list_active_combos(&guard)
                .unwrap()
                .iter()
                .any(|row| row.id == "c2")
        );

        let updated = update_combo_meta(
            &guard,
            "c1",
            &ComboMetaPatch {
                sort_order: Some(9),
                is_hidden: Some(true),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("row exists");
        assert_eq!(updated.sort_order, 9);
        assert_eq!(updated.name, "alpha");
        let data: serde_json::Value = serde_json::from_str(&updated.data).unwrap();
        assert_eq!(data["sortOrder"], serde_json::json!(9));
        assert_eq!(data["isHidden"], serde_json::json!(true));
        assert_eq!(data["name"], serde_json::json!("alpha"));

        let renamed = update_combo_meta(
            &guard,
            "c1",
            &ComboMetaPatch {
                name: Some("beta".to_string()),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("row exists");
        assert_eq!(renamed.name, "beta");
        let data: serde_json::Value = serde_json::from_str(&renamed.data).unwrap();
        assert_eq!(data["name"], serde_json::json!("beta"));
        // Untouched fields survive.
        assert_eq!(data["sortOrder"], serde_json::json!(9));

        assert!(get_combo_by_name(&guard, "beta").unwrap().is_some());
        assert!(
            update_combo_meta(&guard, "missing", &ComboMetaPatch::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn combo_models_rewrite_round_trips() {
        let db = migrated();
        let guard = db.connection();

        upsert_combo(
            &guard,
            &ComboRow {
                id: "c1".to_string(),
                name: "mix".to_string(),
                data: r#"{"name":"mix","strategy":"priority","sortOrder":0,
                    "models":[
                        {"id":"keep-me","kind":"model","model":"groq/openai/gpt-oss-20b","providerId":"groq","weight":95,"label":"Fast"},
                        {"id":"legacy","kind":"widget","model":"x/y"}
                    ]}"#
                    .to_string(),
                sort_order: 0,
                active: false,
            },
        )
        .unwrap();

        let updated = update_combo_meta(
            &guard,
            "c1",
            &ComboMetaPatch {
                strategy: Some("auto".to_string()),
                models: Some(vec![
                    ComboModelSpec {
                        id: Some("keep-me".to_string()),
                        provider: "groq".to_string(),
                        // Joined verbatim: provider + bare id, slashes kept.
                        model: "openai/gpt-oss-20b".to_string(),
                        weight: 80,
                    },
                    ComboModelSpec {
                        id: None,
                        provider: "gemini".to_string(),
                        model: "gemini-3-flash-preview".to_string(),
                        weight: 70,
                    },
                ]),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("row exists");
        let data: serde_json::Value = serde_json::from_str(&updated.data).unwrap();
        assert_eq!(data["strategy"], serde_json::json!("auto"));
        let models = data["models"].as_array().unwrap();
        // Two rewritten models plus the preserved non-model item.
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["id"], serde_json::json!("keep-me"));
        assert_eq!(
            models[0]["model"],
            serde_json::json!("groq/openai/gpt-oss-20b")
        );
        assert_eq!(models[0]["weight"], serde_json::json!(80));
        // Unknown extra keys survive the rewrite via the matched id.
        assert_eq!(models[0]["label"], serde_json::json!("Fast"));
        assert_eq!(
            models[1]["model"],
            serde_json::json!("gemini/gemini-3-flash-preview")
        );
        assert!(
            models[1]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("mix-model-2-gemini-"))
        );
        assert_eq!(models[2]["id"], serde_json::json!("legacy"));
    }

    #[test]
    fn connection_meta_patch_toggles_active() {
        let db = migrated();
        let guard = db.connection();

        upsert_connection(&guard, &sample_connection("c1")).unwrap();

        let updated = update_connection_meta(
            &guard,
            "c1",
            &ConnectionMetaPatch {
                is_active: Some(false),
                priority: Some(3),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("row exists");
        assert!(!updated.is_active);
        assert_eq!(updated.priority, 3);
        // Untouched columns survive.
        assert_eq!(updated.provider, "grok-cli");

        assert!(
            update_connection_meta(&guard, "missing", &ConnectionMetaPatch::default())
                .unwrap()
                .is_none()
        );
    }

    /// Re-spell a `YYYY-MM-DD HH:MM:SS` stamp as ISO-8601, the way the Node
    /// server wrote `usage_history.timestamp`.
    fn iso(stamp: &str) -> String {
        format!("{}.000Z", stamp.replacen(' ', "T", 1))
    }

    #[test]
    fn usage_window_counts_both_timestamp_spellings() {
        let db = migrated();
        let guard = db.connection();

        // Anchor the rows to the exact cutoff `usage_summary` will build, so
        // the boundary cases never depend on the wall clock's time of day.
        let cutoff: String = guard
            .query_row("SELECT datetime('now', '-7 days')", [], |row| row.get(0))
            .unwrap();
        let (before, after, stale): (String, String, String) = guard
            .query_row(
                "SELECT datetime(?1, '-1 hour'), datetime(?1, '+1 hour'), datetime(?1, '-1 day')",
                params![cutoff],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();

        for (model, stamp) in [
            ("sqlite-after", &after),
            ("iso-after", &iso(&after)),
            ("sqlite-before", &before),
            ("iso-before", &iso(&before)),
            ("sqlite-stale", &stale),
            ("iso-stale", &iso(&stale)),
        ] {
            guard
                .execute(
                    "INSERT INTO usage_history (provider, model, success, timestamp)
                     VALUES ('test', ?1, 1, ?2)",
                    params![model, stamp],
                )
                .unwrap();
        }

        let summary = usage_summary(&guard, "-7 days", 10).unwrap();
        assert_eq!(summary.requests, 2, "only the two post-cutoff rows");
        assert_eq!(summary.successes, 2);
        let mut models: Vec<&str> = summary
            .by_model
            .iter()
            .map(|bucket| bucket.key.as_str())
            .collect();
        models.sort_unstable();
        assert_eq!(models, vec!["iso-after", "sqlite-after"]);
        let providers = &summary.by_provider;
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].key, "test");
        assert_eq!(providers[0].requests, 2);
    }

    #[test]
    fn active_api_key_count_matches_the_auth_gate() {
        let db = migrated();
        let guard = db.connection();

        for (id, key) in [
            ("good", "sk-good"),
            ("inactive", "sk-inactive"),
            ("banned", "sk-banned"),
            ("revoked", "sk-revoked"),
            ("expired-sqlite", "sk-expired-sqlite"),
            ("expired-iso", "sk-expired-iso"),
            ("future-sqlite", "sk-future-sqlite"),
            ("future-iso", "sk-future-iso"),
            ("no-expiry", "sk-no-expiry"),
            ("blank-expiry", "sk-blank-expiry"),
            ("garbage-expiry", "sk-garbage-expiry"),
            ("blank-key", ""),
        ] {
            guard
                .execute(
                    "INSERT INTO api_keys (id, name, key, created_at)
                     VALUES (?1, ?1, ?2, datetime('now'))",
                    rusqlite::params![id, key],
                )
                .unwrap();
        }
        for (id, flag) in [
            ("inactive", "is_active = 0"),
            ("banned", "is_banned = 1"),
            ("revoked", "revoked_at = datetime('now')"),
            ("expired-sqlite", "expires_at = datetime('now', '-1 day')"),
            (
                "expired-iso",
                "expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day')",
            ),
            ("future-sqlite", "expires_at = datetime('now', '+1 day')"),
            (
                "future-iso",
                "expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 day')",
            ),
            ("blank-expiry", "expires_at = ''"),
            ("garbage-expiry", "expires_at = 'not-a-date'"),
        ] {
            guard
                .execute(&format!("UPDATE api_keys SET {flag} WHERE id = '{id}'"), [])
                .unwrap();
        }

        let usable = [
            "sk-good",
            "sk-future-sqlite",
            "sk-future-iso",
            "sk-no-expiry",
            "sk-blank-expiry",
        ];
        for key in usable {
            assert!(
                find_usable_api_key(&guard, key).unwrap().is_some(),
                "{key} must authenticate"
            );
        }
        for dead in [
            "sk-inactive",
            "sk-banned",
            "sk-revoked",
            "sk-expired-sqlite",
            "sk-expired-iso",
            "sk-garbage-expiry",
        ] {
            assert!(
                find_usable_api_key(&guard, dead).unwrap().is_none(),
                "{dead} must not authenticate"
            );
        }

        assert_eq!(count_active_api_keys(&guard).unwrap(), usable.len());

        let empty = migrated();
        let empty_guard = empty.connection();
        assert_eq!(count_active_api_keys(&empty_guard).unwrap(), 0);
    }

    #[test]
    fn key_value_set_get_delete() {
        let db = migrated();
        let guard = db.connection();

        assert_eq!(kv_get(&guard, "settings", "theme").unwrap(), None);
        kv_set(&guard, "settings", "theme", "dark").unwrap();
        assert_eq!(
            kv_get(&guard, "settings", "theme").unwrap().as_deref(),
            Some("dark")
        );
        kv_set(&guard, "settings", "theme", "light").unwrap();
        assert_eq!(
            kv_get(&guard, "settings", "theme").unwrap().as_deref(),
            Some("light")
        );
        kv_delete(&guard, "settings", "theme").unwrap();
        assert_eq!(kv_get(&guard, "settings", "theme").unwrap(), None);
    }

    // --- M1.3: latency percentiles + the raw rows a cost percentile needs.

    /// One `usage_history` row an hour old, so every test below sits inside a
    /// `-7 days` window whatever the wall clock says.
    fn seed_latency(conn: &Connection, model: &str, latency_ms: i64) {
        conn.execute(
            "INSERT INTO usage_history (provider, model, success, latency_ms, timestamp)
             VALUES ('test', ?1, 1, ?2, datetime('now', '-1 hour'))",
            params![model, latency_ms],
        )
        .unwrap();
    }

    #[test]
    fn usage_summary_reports_nearest_rank_latency_percentiles() {
        let db = migrated();
        let guard = db.connection();

        // 1..=20 → nearest-rank p50 = rank 10 = 10, p95 = rank 19 = 19,
        // p99 = rank 20 = 20: three distinct values, so a constant or an
        // average cannot pass.
        for latency_ms in 1..=20 {
            seed_latency(&guard, "grok-4.6", latency_ms);
        }
        // Outside the window: must not move a single percentile.
        guard
            .execute(
                "INSERT INTO usage_history (provider, model, success, latency_ms, timestamp)
                 VALUES ('test', 'grok-4.6', 1, 9999, datetime('now', '-40 days'))",
                [],
            )
            .unwrap();

        let summary = usage_summary(&guard, "-7 days", 10).unwrap();
        assert_eq!(summary.latency.p50_ms, Some(10));
        assert_eq!(summary.latency.p95_ms, Some(19));
        assert_eq!(summary.latency.p99_ms, Some(20));
    }

    #[test]
    fn usage_summary_latency_percentiles_are_none_without_rows() {
        let db = migrated();
        let guard = db.connection();

        // Empty window: None, not a panic and not a fabricated zero.
        let summary = usage_summary(&guard, "-7 days", 10).unwrap();
        assert_eq!(summary.latency, LatencyPercentiles::default());
        assert_eq!(summary.latency.p50_ms, None);
        assert_eq!(summary.latency.p95_ms, None);
        assert_eq!(summary.latency.p99_ms, None);

        // A window whose only rows are stale stays empty.
        seed_latency(&guard, "grok-4.6", 42);
        guard.execute("DELETE FROM usage_history", []).unwrap();
        guard
            .execute(
                "INSERT INTO usage_history (provider, model, success, latency_ms, timestamp)
                 VALUES ('test', 'grok-4.6', 1, 42, datetime('now', '-40 days'))",
                [],
            )
            .unwrap();
        assert_eq!(
            usage_summary(&guard, "-7 days", 10).unwrap().latency,
            LatencyPercentiles::default()
        );

        // A single sample is its own p50/p95/p99.
        guard
            .execute(
                "INSERT INTO usage_history (provider, model, success, latency_ms, timestamp)
                 VALUES ('test', 'grok-4.6', 1, 77, datetime('now', '-1 hour'))",
                [],
            )
            .unwrap();
        let single = usage_summary(&guard, "-7 days", 10).unwrap().latency;
        assert_eq!(single.p50_ms, Some(77));
        assert_eq!(single.p95_ms, Some(77));
        assert_eq!(single.p99_ms, Some(77));
    }

    /// The percentile window must be the same window as the totals — both
    /// timestamp spellings, normalised once by [`ts_prefix`].
    #[test]
    fn usage_summary_latency_percentiles_span_both_timestamp_spellings() {
        let db = migrated();
        let guard = db.connection();

        let cutoff: String = guard
            .query_row("SELECT datetime('now', '-7 days')", [], |row| row.get(0))
            .unwrap();
        let (before, after): (String, String) = guard
            .query_row(
                "SELECT datetime(?1, '-1 hour'), datetime(?1, '+1 hour')",
                params![cutoff],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        for (model, stamp, latency_ms) in [
            ("sqlite-before", before.as_str(), 9999),
            ("iso-before", iso(&before).as_str(), 9999),
            ("sqlite-after", after.as_str(), 10),
            ("iso-after", iso(&after).as_str(), 30),
        ] {
            guard
                .execute(
                    "INSERT INTO usage_history (provider, model, success, latency_ms, timestamp)
                     VALUES ('test', ?1, 1, ?2, ?3)",
                    params![model, latency_ms, stamp],
                )
                .unwrap();
        }

        let latency = usage_summary(&guard, "-7 days", 10).unwrap().latency;
        // Sorted [10, 30]: p50 = rank 1 = 10, p95/p99 = rank 2 = 30.
        assert_eq!(latency.p50_ms, Some(10));
        assert_eq!(latency.p95_ms, Some(30));
        assert_eq!(latency.p99_ms, Some(30));
    }

    /// The documented nearest-rank definition, checked against its own
    /// boundary cases rather than through the summary.
    #[test]
    fn nearest_rank_percentile_definition() {
        assert_eq!(nearest_rank(&[], 0.5), None);
        assert_eq!(nearest_rank(&[], 0.99), None);
        assert_eq!(nearest_rank(&[7], 0.5), Some(7));
        assert_eq!(nearest_rank(&[7], 0.99), Some(7));
        assert_eq!(nearest_rank(&[1, 2], 0.5), Some(1));
        assert_eq!(nearest_rank(&[1, 2], 0.95), Some(2));
        assert_eq!(nearest_rank(&[1, 2, 3, 4], 0.5), Some(2));
        assert_eq!(nearest_rank(&[1, 2, 3, 4], 0.95), Some(4));
        // Unsorted input is the caller's business: the slice must be sorted.
        assert_eq!(nearest_rank(&[1, 2, 3, 4], 0.0), Some(1));
        assert_eq!(nearest_rank(&[1, 2, 3, 4], 1.0), Some(4));
    }

    /// Cost percentiles live in the `usage` crate (it owns the price table);
    /// this returns exactly what `PriceTable::cost_usd` is called with.
    #[test]
    fn usage_cost_rows_carry_the_inputs_a_cost_percentile_needs() {
        let db = migrated();
        let guard = db.connection();

        guard
            .execute(
                "INSERT INTO usage_history (provider, model, success, latency_ms,
                        tokens_input, tokens_output, tokens_cache_read,
                        tokens_cache_creation, tokens_reasoning, timestamp)
                 VALUES ('test', 'grok-4.6', 1, 120, 1000, 500, 200, 50, 30,
                         datetime('now', '-1 hour'))",
                [],
            )
            .unwrap();
        // Same numbers, ISO spelling, a NULL model and no cache detail: a
        // cost percentile has to be able to price both (or report the row
        // unpriced) without a second query.
        guard
            .execute(
                "INSERT INTO usage_history (provider, model, success, latency_ms,
                        tokens_input, tokens_output, timestamp)
                 VALUES ('test', NULL, 1, 340, 10, 20, ?1)",
                params![iso(&after_hour(&guard))],
            )
            .unwrap();
        // Outside the window.
        guard
            .execute(
                "INSERT INTO usage_history (provider, model, success, latency_ms, timestamp)
                 VALUES ('test', 'grok-4.6', 1, 9999, datetime('now', '-40 days'))",
                [],
            )
            .unwrap();

        let rows = usage_cost_rows_in_window(&guard, "-7 days").unwrap();
        assert_eq!(rows.len(), 2, "only the two in-window rows");
        let priced = rows
            .iter()
            .find(|row| row.model.as_deref() == Some("grok-4.6"))
            .expect("priced row");
        assert_eq!(priced.tokens_input, 1000);
        assert_eq!(priced.tokens_output, 500);
        assert_eq!(priced.tokens_cache_read, 200);
        assert_eq!(priced.tokens_cache_creation, 50);
        assert_eq!(priced.tokens_reasoning, 30);
        assert_eq!(priced.latency_ms, 120);
        let unpriced = rows
            .iter()
            .find(|row| row.model.as_deref().is_none_or(|model| model.is_empty()))
            .expect("row without a model");
        assert_eq!(unpriced.tokens_input, 10);
        assert_eq!(unpriced.tokens_cache_read, 0);
        assert_eq!(unpriced.latency_ms, 340);

        assert!(
            usage_cost_rows_in_window(&migrated().connection(), "-7 days")
                .unwrap()
                .is_empty()
        );
    }

    /// `datetime('now', '-1 hour')` read back through the connection, so an
    /// ISO stamp can be built from the exact same instant as a SQLite one.
    fn after_hour(conn: &Connection) -> String {
        conn.query_row("SELECT datetime('now', '-1 hour')", [], |row| row.get(0))
            .unwrap()
    }

    // --- M1.6: the retention sweep.

    /// Stamps the fixture rows are written from, so the sweep's own cutoff and
    /// the boundary row can be made to name the same second.
    fn sweep_now(conn: &Connection) -> String {
        conn.query_row("SELECT datetime('now')", [], |row| row.get(0))
            .unwrap()
    }

    /// Three generations per spelling: older than the cutoff, exactly at it,
    /// and inside the window.
    fn seed_sweep_fixture(conn: &Connection, now: &str) {
        let edge = format!("-{SWEEP_DAYS} days");
        for (model, modifier) in [
            ("old", "-8 days".to_string()),
            ("edge", edge),
            ("fresh", "-1 day".to_string()),
        ] {
            let sqlite: String = conn
                .query_row("SELECT datetime(?1, ?2)", params![now, modifier], |row| {
                    row.get(0)
                })
                .unwrap();
            for (stamp, spelling) in [(sqlite.clone(), "sqlite"), (iso(&sqlite), "iso")] {
                guard_insert_usage(conn, model, spelling, &stamp);
                guard_insert_call_log(conn, model, spelling, &stamp);
            }
        }
    }

    fn guard_insert_usage(conn: &Connection, model: &str, spelling: &str, stamp: &str) {
        conn.execute(
            "INSERT INTO usage_history (provider, model, success, timestamp)
             VALUES ('test', ?1 || '-' || ?2, 1, ?3)",
            params![model, spelling, stamp],
        )
        .unwrap();
    }

    fn guard_insert_call_log(conn: &Connection, model: &str, spelling: &str, stamp: &str) {
        conn.execute(
            "INSERT INTO call_logs (id, timestamp, status) VALUES (?1 || '-' || ?2, ?3, 200)",
            params![model, spelling, stamp],
        )
        .unwrap();
    }

    fn models_left(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT model FROM usage_history ORDER BY model ASC")
            .unwrap();
        let mut models: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        models.sort();
        models
    }

    fn call_logs_left(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT id FROM call_logs ORDER BY id ASC")
            .unwrap();
        let mut ids: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        ids.sort();
        ids
    }

    const SWEEP_DAYS: u32 = 7;

    /// `retention_days == 0` means "keep everything". The off-by-one that
    /// makes it "delete everything" is the whole point of this sweep, so it
    /// gets its own test: every fixture row is older than a `now` cutoff.
    #[test]
    fn purge_with_zero_retention_keeps_everything() {
        let db = migrated();
        let guard = db.connection();
        let now = sweep_now(&guard);
        seed_sweep_fixture(&guard, &now);

        let outcome = purge_usage_older_than(&guard, 0).unwrap();
        assert_eq!(outcome.usage_history, 0);
        assert_eq!(outcome.call_logs, 0);
        assert_eq!(models_left(&guard).len(), 6, "no usage row may go");
        assert_eq!(call_logs_left(&guard).len(), 6, "no call log may go");
    }

    /// Both spellings, and a row stamped exactly at the sweep's own cutoff:
    /// strictly older goes, the boundary row stays.
    #[test]
    fn purge_removes_both_spellings_older_than_the_cutoff() {
        let db = migrated();
        let guard = db.connection();

        // The cutoff is `datetime('now', '-7 days')` evaluated inside the
        // purge, so a row stamped at the cutoff only survives if no whole
        // second passed between the two evaluations. Re-stamp while the clock
        // ticks instead of asserting a coin flip.
        for _ in 0..50 {
            guard.execute("DELETE FROM usage_history", []).unwrap();
            guard.execute("DELETE FROM call_logs", []).unwrap();
            let now = sweep_now(&guard);
            seed_sweep_fixture(&guard, &now);

            let outcome = purge_usage_older_than(&guard, SWEEP_DAYS).unwrap();
            if sweep_now(&guard) != now {
                continue;
            }

            // Two spellings of the two stale generations.
            assert_eq!(outcome.usage_history, 2, "only the stale rows go");
            assert_eq!(outcome.call_logs, 2);
            assert_eq!(
                models_left(&guard),
                vec!["edge-iso", "edge-sqlite", "fresh-iso", "fresh-sqlite",],
                "the row exactly at the cutoff survives"
            );
            assert_eq!(
                call_logs_left(&guard),
                vec!["edge-iso", "edge-sqlite", "fresh-iso", "fresh-sqlite"]
            );
            return;
        }
        panic!("the wall clock kept ticking between two queries");
    }

    // --- M1.4: naming the connection that served a request.

    #[test]
    fn active_connection_ids_are_ordered_and_provider_scoped() {
        let db = migrated();
        let guard = db.connection();

        assert!(
            active_connection_ids(&guard, "grok-cli")
                .unwrap()
                .is_empty(),
            "a provider with no row at all yields nothing"
        );

        upsert_connection(&guard, &sample_connection("c-only")).unwrap();
        assert_eq!(
            active_connection_ids(&guard, "grok-cli").unwrap(),
            vec!["c-only".to_string()],
            "one active row is named"
        );

        let mut high = sample_connection("c-high");
        high.priority = 99;
        upsert_connection(&guard, &high).unwrap();
        let mut tie_low = sample_connection("c-tie-low");
        tie_low.priority = 10;
        upsert_connection(&guard, &tie_low).unwrap();
        let mut tie_high = sample_connection("c-tie-high");
        tie_high.priority = 10;
        upsert_connection(&guard, &tie_high).unwrap();
        // Demote the first row so the order has to span three priorities.
        let mut only = sample_connection("c-only");
        only.priority = 5;
        upsert_connection(&guard, &only).unwrap();
        // Inactive rows are not candidates at all.
        let mut off = sample_connection("c-off");
        off.is_active = false;
        off.priority = 1000;
        upsert_connection(&guard, &off).unwrap();
        // Another provider entirely.
        let mut other = sample_connection("c-other");
        other.provider = "gemini".to_string();
        upsert_connection(&guard, &other).unwrap();

        assert_eq!(
            active_connection_ids(&guard, "grok-cli").unwrap(),
            vec![
                "c-high".to_string(),
                "c-tie-high".to_string(),
                "c-tie-low".to_string(),
                "c-only".to_string(),
            ],
            "priority DESC, then id ASC — deterministic, and not the inactive row"
        );

        // Every id resolves back to a row, so a caller can record it verbatim.
        for id in active_connection_ids(&guard, "grok-cli").unwrap() {
            let row = get_connection(&guard, &id).unwrap().unwrap();
            assert!(row.is_active);
            assert_eq!(row.provider, "grok-cli");
        }
    }

    /// An alias-keyed row: same account, reachable under the alias the router
    /// resolves. The id is handed back exactly as stored, and a query for one
    /// alias never leaks the other provider's row.
    #[test]
    fn active_connection_ids_handle_alias_keyed_rows() {
        let db = migrated();
        let guard = db.connection();

        let mut alias = sample_connection("grok-cli::acct-9f2a");
        alias.provider = "grok-cli".to_string();
        alias.name = Some("work (alias)".to_string());
        upsert_connection(&guard, &alias).unwrap();
        let mut canonical = sample_connection("grok-cli-acct-9f2a");
        canonical.provider = "grok".to_string();
        upsert_connection(&guard, &canonical).unwrap();

        assert_eq!(
            active_connection_ids(&guard, "grok-cli").unwrap(),
            vec!["grok-cli::acct-9f2a".to_string()],
            "the alias id comes back verbatim, scoped to its own provider"
        );
        assert_eq!(
            active_connection_ids(&guard, "grok").unwrap(),
            vec!["grok-cli-acct-9f2a".to_string()]
        );
        assert!(
            active_connection_ids(&guard, "grok-cl").unwrap().is_empty(),
            "a provider name is matched whole, never as a prefix"
        );
    }

    /// One snapshot row as the AA scraper writes it: every score present.
    fn intelligence_row(
        model: &str,
        dimension: &str,
        score: Option<f64>,
        as_of: &str,
    ) -> IntelligenceRow {
        IntelligenceRow {
            provider: "opencode-free".to_string(),
            model_id: model.to_string(),
            dimension: dimension.to_string(),
            score,
            as_of: as_of.to_string(),
            source: "artificialanalysis".to_string(),
            source_url: format!("https://artificialanalysis.ai/models/{model}"),
            confidence: Some("high".to_string()),
            aa_slug: Some(model.to_string()),
            slug_alias: None,
            time_per_task_min: Some(11.1),
            cost_per_task_usd: Some(0.60),
            price_in: Some(0.30),
            price_out: Some(1.20),
            context: Some(128_000),
            tools: Some(true),
            vision: Some(false),
            reasoning: Some(true),
            free_route: Some(true),
            raw_ref: Some(format!("raw/{as_of}/aa/{model}.txt")),
        }
    }

    /// Re-importing the same snapshot is a no-op; a newer snapshot appends a
    /// row and becomes the latest for that dimension. Nothing is ever deleted.
    #[test]
    fn intelligence_snapshot_is_append_only_and_idempotent() {
        let db = migrated();
        let mut guard = db.connection();
        let snapshot = vec![
            intelligence_row(
                "deepseek-v4.1-flash-free",
                "general",
                Some(32.0),
                "2026-12-11",
            ),
            intelligence_row(
                "deepseek-v4.1-flash-free",
                "coding",
                Some(28.0),
                "2026-12-11",
            ),
        ];

        assert_eq!(import_model_intelligence(&mut guard, &snapshot).unwrap(), 2);
        assert_eq!(import_model_intelligence(&mut guard, &snapshot).unwrap(), 2);

        let total: i64 = guard
            .query_row("SELECT COUNT(*) FROM model_intelligence", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(total, 2, "the same snapshot must not duplicate rows");

        // A newer reading for one dimension only.
        let newer = vec![intelligence_row(
            "deepseek-v4.1-flash-free",
            "general",
            Some(41.0),
            "2027-01-15",
        )];
        import_model_intelligence(&mut guard, &newer).unwrap();

        let total: i64 = guard
            .query_row("SELECT COUNT(*) FROM model_intelligence", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(total, 3, "a newer snapshot appends, it does not overwrite");

        // A same-identity row with different values is a conflict, not a
        // correction: append-only refuses it (the Python importer rejects its
        // whole snapshot for the same reason) and keeps the stored value.
        let corrected = vec![intelligence_row(
            "deepseek-v4.1-flash-free",
            "general",
            Some(33.0),
            "2026-12-11",
        )];
        let conflict = import_model_intelligence(&mut guard, &corrected).unwrap_err();
        assert!(
            conflict.to_string().contains("append-only"),
            "unexpected error: {conflict}"
        );
        let stored: f64 = guard
            .query_row(
                "SELECT score FROM model_intelligence
                 WHERE model_id = 'deepseek-v4.1-flash-free'
                   AND dimension = 'general' AND as_of = '2026-12-11'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 32.0, "the original reading is preserved");

        let latest =
            latest_intelligence_for(&guard, "opencode-free", "deepseek-v4.1-flash-free").unwrap();
        assert_eq!(latest.len(), 2, "one row per dimension");
        assert_eq!(latest[0].dimension, "coding");
        assert_eq!(latest[0].score, Some(28.0));
        assert_eq!(latest[1].dimension, "general");
        assert_eq!(latest[1].score, Some(41.0), "newest as_of wins");
        assert_eq!(latest[1].as_of, "2027-01-15");
        assert_eq!(latest[1].source, "artificialanalysis");
        assert_eq!(latest[1].confidence.as_deref(), Some("high"));
    }

    /// The latest view resolves each dimension independently — a fresh general
    /// score never hides an older coding score, and an unknown dimension is
    /// simply absent rather than null.
    #[test]
    fn latest_intelligence_is_per_dimension_not_per_model() {
        let db = migrated();
        let mut guard = db.connection();
        import_model_intelligence(
            &mut guard,
            &[
                intelligence_row("qwen3.5-4b", "general", Some(22.0), "2026-12-01"),
                intelligence_row("qwen3.5-4b", "coding", Some(18.0), "2026-11-20"),
                intelligence_row("qwen3.5-4b", "general", Some(24.0), "2026-12-11"),
            ],
        )
        .unwrap();

        let latest = latest_intelligence_for(&guard, "opencode-free", "qwen3.5-4b").unwrap();
        assert_eq!(
            latest
                .iter()
                .map(|row| (row.dimension.as_str(), row.score))
                .collect::<Vec<_>>(),
            vec![("coding", Some(18.0)), ("general", Some(24.0))]
        );
        assert!(
            !latest.iter().any(|row| row.dimension == "agentic"),
            "a dimension with no snapshot is absent, not a fabricated zero"
        );
    }

    /// Unknown is NULL and zero is zero. The database must not collapse them:
    /// an AA page that publishes no score is not a model rated 0.
    #[test]
    fn unknown_score_is_null_and_zero_score_is_zero() {
        let db = migrated();
        let mut guard = db.connection();
        import_model_intelligence(
            &mut guard,
            &[
                intelligence_row("unrated-model", "general", None, "2026-12-11"),
                intelligence_row("rated-at-zero", "general", Some(0.0), "2026-12-11"),
            ],
        )
        .unwrap();

        let unrated = latest_intelligence_for(&guard, "opencode-free", "unrated-model").unwrap();
        assert_eq!(unrated.len(), 1);
        assert_eq!(unrated[0].score, None, "missing score stays NULL");

        let zero = latest_intelligence_for(&guard, "opencode-free", "rated-at-zero").unwrap();
        assert_eq!(zero[0].score, Some(0.0), "a real zero is kept as zero");
        assert_ne!(zero[0].score, unrated[0].score);
    }

    /// A snapshot without a source URL, a source name or a real ISO date is
    /// rejected by the schema, so provenance can never be lost on import.
    #[test]
    fn snapshot_without_source_or_date_is_rejected() {
        let db = migrated();
        let guard = db.connection();
        let insert = |as_of: &str, source: &str, source_url: &str| {
            guard.execute(
                "INSERT INTO model_intelligence
                    (provider, model_id, dimension, score, as_of, source, source_url)
                 VALUES ('p', 'm', 'general', 10.0, ?1, ?2, ?3)",
                params![as_of, source, source_url],
            )
        };

        assert!(insert("2026-12-11", "aa", "").is_err(), "empty source_url");
        assert!(
            insert("2026-12-11", "", "https://x").is_err(),
            "empty source"
        );
        assert!(
            insert("not-a-date", "aa", "https://x").is_err(),
            "as_of must be an ISO date"
        );
        assert!(insert("2026-12-11", "aa", "https://x").is_ok());
    }

    /// The dimension allowlist is enforced in SQL: a typo is an error, not a
    /// silent extra dimension the selector would never read.
    #[test]
    fn intelligence_dimension_allowlist_rejects_typos() {
        let db = migrated();
        let guard = db.connection();
        let inserted = guard.execute(
            "INSERT INTO model_intelligence
                (provider, model_id, dimension, score, as_of, source, source_url)
             VALUES ('p', 'm', 'overall', 10.0, '2026-12-11', 'aa', 'https://x')",
            [],
        );
        assert!(inserted.is_err());
    }

    /// import_snapshot.py writes raw SQL. This test pins the exact column
    /// contract it may use and proves the repository reads the row back.
    #[test]
    fn python_style_insert_is_readable_through_the_latest_view() {
        let db = migrated();
        let guard = db.connection();
        guard
            .execute_batch(
                "INSERT INTO model_intelligence (
                    provider, model_id, dimension, score, as_of, source, source_url,
                    confidence, aa_slug, slug_alias, time_per_task_min,
                    cost_per_task_usd, price_in, price_out, context,
                    tools, vision, reasoning, free_route, raw_ref
                 ) VALUES (
                    'mixlayer', 'qwen/qwen3.5-4b-free', 'general', NULL,
                    '2026-12-11', 'artificialanalysis',
                    'https://artificialanalysis.ai/models/qwen3-5-4b',
                    'medium', 'qwen3-5-4b', NULL, NULL,
                    NULL, NULL, NULL, NULL,
                    NULL, NULL, NULL, NULL, 'raw/2026-12-11/aa/qwen.txt'
                 );",
            )
            .unwrap();

        let rows = latest_intelligence(&guard).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.provider, "mixlayer");
        assert_eq!(row.model_id, "qwen/qwen3.5-4b-free");
        assert_eq!(row.score, None);
        assert_eq!(row.confidence.as_deref(), Some("medium"));
        assert_eq!(row.as_of, "2026-12-11");
        assert_eq!(
            row.source_url,
            "https://artificialanalysis.ai/models/qwen3-5-4b"
        );
        assert_eq!(row.tools, None);
        assert_eq!(row.free_route, None);
    }

    #[test]
    fn task_demand_seed_covers_the_plan_classes() {
        let db = migrated();
        let guard = db.connection();
        let demand = list_task_demand(&guard);
        let classes: Vec<&str> = demand.iter().map(|row| row.task_class.as_str()).collect();
        assert_eq!(
            classes,
            vec![
                "debug",
                "design",
                "edit",
                "general",
                "io",
                "mechanical",
                "review",
                "test",
                "vision"
            ],
            "the allowlist from the plan is seeded once, sorted"
        );

        let debug = demand.iter().find(|row| row.task_class == "debug").unwrap();
        assert_eq!(
            debug.needs_reasoning, None,
            "the plan names only scores for debug"
        );
        assert_eq!(
            debug
                .requirements
                .iter()
                .map(|req| (req.dimension.as_str(), req.min_score))
                .collect::<Vec<_>>(),
            vec![("agentic", 40.0), ("coding", 45.0)]
        );

        let vision = demand
            .iter()
            .find(|row| row.task_class == "vision")
            .unwrap();
        assert_eq!(vision.needs_vision, Some(true));

        let general = demand
            .iter()
            .find(|row| row.task_class == "general")
            .unwrap();
        assert!(
            general.requirements.is_empty(),
            "general adds no constraint"
        );
        assert_eq!(general.needs_reasoning, None);
        assert_eq!(general.needs_tools, None);

        // Re-running the migration must not duplicate the seed.
        drop(guard);
        db.migrate().unwrap();
        let guard = db.connection();
        assert_eq!(list_task_demand(&guard).len(), 9);
    }

    #[test]
    fn task_demand_upsert_replaces_requirements_idempotently() {
        let db = migrated();
        let guard = db.connection();
        let calibrated = TaskDemandRow {
            task_class: "debug".to_string(),
            needs_tools: Some(true),
            needs_vision: None,
            needs_reasoning: Some(true),
            source: Some("calibration".to_string()),
            as_of: Some("2027-01-01".to_string()),
            notes: Some("raised after the M1 snapshot".to_string()),
            requirements: vec![TaskDemandRequirement {
                dimension: "coding".to_string(),
                min_score: 50.0,
            }],
        };
        upsert_task_demand(&guard, &calibrated).unwrap();
        upsert_task_demand(&guard, &calibrated).unwrap();

        let demand = list_task_demand(&guard);
        assert_eq!(demand.len(), 9, "an upsert never adds a class");
        let debug = demand.iter().find(|row| row.task_class == "debug").unwrap();
        assert_eq!(debug.source.as_deref(), Some("calibration"));
        assert_eq!(debug.notes.as_deref(), Some("raised after the M1 snapshot"));
        assert_eq!(debug.requirements.len(), 1, "old requirements are replaced");
        assert_eq!(debug.requirements[0].dimension, "coding");
        assert_eq!(debug.requirements[0].min_score, 50.0);
    }

    /// One conflicting row rejects the whole import, exactly like the Python
    /// importer: a snapshot is atomic, never partially applied.
    #[test]
    fn a_conflict_in_the_batch_rejects_the_whole_import() {
        let db = migrated();
        let mut guard = db.connection();
        import_model_intelligence(
            &mut guard,
            &[intelligence_row(
                "existing",
                "general",
                Some(20.0),
                "2026-12-11",
            )],
        )
        .unwrap();

        let batch = vec![
            intelligence_row("fresh-model", "general", Some(10.0), "2026-12-11"),
            intelligence_row("existing", "general", Some(21.0), "2026-12-11"),
        ];
        assert!(import_model_intelligence(&mut guard, &batch).is_err());

        let fresh: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM model_intelligence WHERE model_id = 'fresh-model'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fresh, 0, "a rejected import leaves no rows behind");
        let existing: f64 = guard
            .query_row(
                "SELECT score FROM model_intelligence WHERE model_id = 'existing'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(existing, 20.0);
    }

    /// A synthetic fixture imported for tests must stay unusable at runtime,
    /// and must not shadow a measured reading with a newer date.
    #[test]
    fn synthetic_snapshots_stay_out_of_runtime_reads() {
        let db = migrated();
        let mut guard = db.connection();

        let measured = intelligence_row(
            "deepseek-v4.1-flash-free",
            "general",
            Some(32.0),
            "2026-12-11",
        );
        let mut synthetic = intelligence_row(
            "deepseek-v4.1-flash-free",
            "general",
            Some(99.0),
            "2026-12-20",
        );
        synthetic.source_url = format!("{SYNTHETIC_SOURCE_URL_PREFIX}fixture/deepseek");
        import_model_intelligence(&mut guard, &[measured, synthetic]).unwrap();

        let total: i64 = guard
            .query_row("SELECT COUNT(*) FROM model_intelligence", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(total, 2, "the journal keeps both rows for inspection");

        let rows = latest_intelligence(&guard).unwrap();
        assert_eq!(rows.len(), 1, "runtime sees only the measured row");
        assert_eq!(rows[0].score, Some(32.0), "newer synthetic does not win");

        let for_model =
            latest_intelligence_for(&guard, "opencode-free", "deepseek-v4.1-flash-free").unwrap();
        assert_eq!(for_model.len(), 1);
        assert_eq!(for_model[0].score, Some(32.0));

        // A model that exists only as a fixture is invisible at runtime.
        let mut only_fixture =
            intelligence_row("fixture-only", "general", Some(50.0), "2026-12-11");
        only_fixture.source_url = format!("{SYNTHETIC_SOURCE_URL_PREFIX}fixture/only");
        import_model_intelligence(&mut guard, &[only_fixture]).unwrap();
        assert!(
            latest_intelligence(&guard)
                .unwrap()
                .iter()
                .all(|row| row.model_id != "fixture-only"),
            "a tests-only row never reaches the runtime reader"
        );
    }

    /// An unreadable schema is an error, not an empty snapshot: the store must
    /// distinguish "the load failed" from "nothing has been measured yet".
    #[test]
    fn unreadable_intelligence_is_an_error_not_an_empty_snapshot() {
        let db = Db::open_in_memory().unwrap();
        let guard = db.connection();
        assert!(latest_intelligence(&guard).is_err());
        assert!(read_latest_intelligence(&guard).is_err());
        assert!(latest_intelligence_for(&guard, "p", "m").is_err());
    }
}
