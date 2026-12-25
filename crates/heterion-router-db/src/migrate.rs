//! Migration runner keyed on `_heterion_router_migrations`.
//!
//! Mirrors `src/lib/db/migrationRunner.ts` and the `core.ts` boot order: the
//! ledger is created, each pending migration runs inside its own transaction,
//! and applied versions are recorded. Later migrations are added by appending
//! to [`MIGRATIONS`]; the runner only ever runs what the ledger lacks.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension};

use crate::error::{DbError, Result};

/// Base schema, extracted verbatim from `src/lib/db/core.ts` `SCHEMA_SQL`
/// (17 tables + indexes).
const BASE_SCHEMA_SQL: &str = include_str!("../schema_base.sql");

/// A single versioned migration.
pub struct Migration {
    /// Ledger version, e.g. `"001"`. The JS server seeds `"001"` for the
    /// inline schema, so this runner and the JS runner agree on history.
    pub version: &'static str,
    /// Human-readable name recorded in the ledger.
    pub name: &'static str,
    /// SQL body. Must be idempotent (`IF NOT EXISTS` / `OR IGNORE`) so a
    /// database owned by the Node server can be attached safely.
    pub sql: &'static str,
}

/// Ordered migration history. Append only — never reorder or edit applied
/// entries, the ledger has no downgrade path.
///
/// `002` archives empty-model combos (`"models": []`) by flipping the
/// `active` column to 0 — the data stays, only the archive flag moves. It
/// relies on the `active` column existing before it runs, which
/// [`ensure_combos_columns`] guarantees (fresh databases get the column from
/// the base schema; databases predating ADR-015 get it added on boot).
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: "001",
        name: "initial_schema",
        sql: BASE_SCHEMA_SQL,
    },
    Migration {
        version: "002",
        name: "archive_empty_combos",
        sql: "UPDATE combos \
              SET active = 0, updated_at = datetime('now') \
              WHERE active = 1 \
                AND json_valid(data) \
                AND COALESCE(json_array_length(data, '$.models'), 0) = 0;",
    },
    Migration {
        version: "003",
        name: "model_capabilities",
        sql: "CREATE TABLE IF NOT EXISTS model_capabilities (
                provider TEXT NOT NULL,
                model_id TEXT NOT NULL,
                tool_call BOOLEAN,
                reasoning BOOLEAN,
                attachment BOOLEAN,
                structured_output BOOLEAN,
                temperature BOOLEAN,
                modalities_input TEXT,
                modalities_output TEXT,
                knowledge_cutoff TEXT,
                release_date TEXT,
                last_updated TEXT,
                status TEXT,
                family TEXT,
                open_weights BOOLEAN,
                limit_context INTEGER,
                limit_input INTEGER,
                limit_output INTEGER,
                interleaved_field TEXT,
                last_synced TEXT,
                PRIMARY KEY (provider, model_id)
            );
            CREATE TABLE IF NOT EXISTS model_capability_overrides (
                provider TEXT NOT NULL,
                model_id TEXT NOT NULL,
                override_key TEXT NOT NULL,
                override_value TEXT NOT NULL,
                refreshed_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (provider, model_id, override_key)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS idx_model_capability_overrides_key
                ON model_capability_overrides (override_key);
            CREATE TABLE IF NOT EXISTS model_context_overrides (
                provider TEXT NOT NULL,
                model_id TEXT NOT NULL,
                real_context INTEGER NOT NULL,
                source TEXT NOT NULL DEFAULT 'manual',
                refreshed_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (provider, model_id)
            );",
    },
    Migration {
        version: "004",
        name: "provider_probes",
        sql: "CREATE TABLE IF NOT EXISTS provider_probes (
                provider TEXT NOT NULL PRIMARY KEY,
                url TEXT NOT NULL,
                status INTEGER,
                reason TEXT NOT NULL,
                body_excerpt TEXT NOT NULL DEFAULT '',
                probed_at TEXT NOT NULL DEFAULT (datetime('now'))
            );",
    },
    Migration {
        version: "005",
        name: "provider_catalog",
        sql: "CREATE TABLE IF NOT EXISTS provider_catalog (
                provider TEXT NOT NULL,
                connection_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                context_length INTEGER,
                fetched_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (provider, connection_id, model_id)
            );
            CREATE INDEX IF NOT EXISTS idx_provider_catalog_provider
                ON provider_catalog (provider);
            CREATE INDEX IF NOT EXISTS idx_provider_catalog_fetched
                ON provider_catalog (fetched_at);",
    },
    Migration {
        version: "006",
        name: "model_intelligence",
        sql: r#"
            CREATE TABLE IF NOT EXISTS model_intelligence (
                id INTEGER PRIMARY KEY,
                provider TEXT NOT NULL CHECK (length(trim(provider)) > 0),
                model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
                dimension TEXT NOT NULL
                    CHECK (dimension IN ('general', 'coding', 'agentic', 'vision')),
                score REAL CHECK (score IS NULL OR (score >= 0 AND score <= 100)),
                as_of TEXT NOT NULL
                    CHECK (as_of GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]*'),
                source TEXT NOT NULL CHECK (length(trim(source)) > 0),
                source_url TEXT NOT NULL CHECK (length(trim(source_url)) > 0),
                confidence TEXT
                    CHECK (confidence IS NULL OR confidence IN ('high', 'medium', 'low')),
                aa_slug TEXT,
                slug_alias TEXT,
                time_per_task_min REAL
                    CHECK (time_per_task_min IS NULL OR time_per_task_min >= 0),
                cost_per_task_usd REAL
                    CHECK (cost_per_task_usd IS NULL OR cost_per_task_usd >= 0),
                price_in REAL CHECK (price_in IS NULL OR price_in >= 0),
                price_out REAL CHECK (price_out IS NULL OR price_out >= 0),
                context INTEGER CHECK (context IS NULL OR context > 0),
                tools INTEGER CHECK (tools IS NULL OR tools IN (0, 1)),
                vision INTEGER CHECK (vision IS NULL OR vision IN (0, 1)),
                reasoning INTEGER CHECK (reasoning IS NULL OR reasoning IN (0, 1)),
                free_route INTEGER CHECK (free_route IS NULL OR free_route IN (0, 1)),
                raw_ref TEXT,
                imported_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (provider, model_id, dimension, as_of, source)
            );
            -- The UNIQUE constraint above already indexes
            -- (provider, model_id, dimension, as_of, source), which is the
            -- exact prefix the latest-by-dimension lookup needs; a second
            -- index would only duplicate it.
            CREATE VIEW IF NOT EXISTS model_intelligence_latest AS
            SELECT *
            FROM model_intelligence AS mi
            WHERE mi.id = (
                SELECT cand.id
                FROM model_intelligence AS cand
                WHERE cand.provider = mi.provider
                  AND cand.model_id = mi.model_id
                  AND cand.dimension = mi.dimension
                ORDER BY cand.as_of DESC, cand.id DESC
                LIMIT 1
            );
        "#,
    },
    Migration {
        version: "007",
        name: "task_demand",
        sql: r#"
            CREATE TABLE IF NOT EXISTS task_demand (
                task_class TEXT NOT NULL PRIMARY KEY CHECK (length(trim(task_class)) > 0),
                needs_tools INTEGER
                    CHECK (needs_tools IS NULL OR needs_tools IN (0, 1)),
                needs_vision INTEGER
                    CHECK (needs_vision IS NULL OR needs_vision IN (0, 1)),
                needs_reasoning INTEGER
                    CHECK (needs_reasoning IS NULL OR needs_reasoning IN (0, 1)),
                source TEXT,
                as_of TEXT,
                notes TEXT
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS task_demand_requirement (
                task_class TEXT NOT NULL,
                dimension TEXT NOT NULL
                    CHECK (dimension IN ('general', 'coding', 'agentic', 'vision')),
                min_score REAL NOT NULL CHECK (min_score >= 0 AND min_score <= 100),
                PRIMARY KEY (task_class, dimension)
            ) WITHOUT ROWID;
            INSERT OR IGNORE INTO task_demand
                (task_class, needs_tools, needs_vision, needs_reasoning, source, as_of, notes)
            VALUES
                ('mechanical', NULL, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'transfer/format/list: cheapest adequate model, speed matters'),
                ('io', 1, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'read/search/grep/collect: native tools, context on demand'),
                ('edit', 1, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'bounded code/text edit: native tools'),
                ('test', NULL, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'run and repair a test'),
                ('debug', NULL, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'root cause, failure, regression'),
                ('design', NULL, NULL, 1, 'plan 2026-12-11, section 3', '2026-12-11',
                 'architecture and multi-file design with evidence'),
                ('review', NULL, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'audit and independent verification of defects'),
                ('vision', NULL, 1, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'images and screenshots'),
                ('general', NULL, NULL, NULL, 'plan 2026-12-11, section 3', '2026-12-11',
                 'no hint or unrecognised: previous Auto behaviour, no new constraint');
            INSERT OR IGNORE INTO task_demand_requirement (task_class, dimension, min_score) VALUES
                ('mechanical', 'general', 0),
                ('io', 'general', 20),
                ('edit', 'coding', 25),
                ('test', 'coding', 30),
                ('test', 'agentic', 25),
                ('debug', 'coding', 45),
                ('debug', 'agentic', 40),
                ('design', 'general', 55),
                ('review', 'general', 45),
                ('vision', 'general', 20);
        "#,
    },
    Migration {
        version: "008",
        name: "model_intelligence_no_overwrite",
        sql: r#"
            CREATE TRIGGER IF NOT EXISTS model_intelligence_append_only
            BEFORE INSERT ON model_intelligence
            WHEN EXISTS (
                SELECT 1
                FROM model_intelligence AS existing
                WHERE existing.provider = NEW.provider
                  AND existing.model_id = NEW.model_id
                  AND existing.dimension = NEW.dimension
                  AND existing.as_of = NEW.as_of
                  AND existing.source = NEW.source
                  AND (
                      existing.score IS NOT NEW.score
                      OR existing.source_url IS NOT NEW.source_url
                      OR existing.confidence IS NOT NEW.confidence
                      OR existing.aa_slug IS NOT NEW.aa_slug
                      OR existing.slug_alias IS NOT NEW.slug_alias
                      OR existing.time_per_task_min IS NOT NEW.time_per_task_min
                      OR existing.cost_per_task_usd IS NOT NEW.cost_per_task_usd
                      OR existing.price_in IS NOT NEW.price_in
                      OR existing.price_out IS NOT NEW.price_out
                      OR existing.context IS NOT NEW.context
                      OR existing.tools IS NOT NEW.tools
                      OR existing.vision IS NOT NEW.vision
                      OR existing.reasoning IS NOT NEW.reasoning
                      OR existing.free_route IS NOT NEW.free_route
                      OR existing.raw_ref IS NOT NEW.raw_ref
                  )
            )
            BEGIN
                SELECT RAISE(ABORT,
                    'model_intelligence append-only conflict: same identity, different values');
            END;
        "#,
    },
];

/// Columns the combo archive feature (ADR-015) needs on `combos` that
/// postdate the 001 base schema. A fresh Rust database gets `active` from
/// the base schema itself; a database created before ADR-015 (the ledger
/// already records 001) never re-runs it, so the column is converged here.
const COMBOS_COMPAT_COLUMNS: &[(&str, &str)] = &[("active", "INTEGER NOT NULL DEFAULT 1")];

/// Add any [`COMBOS_COMPAT_COLUMNS`] the database lacks.
///
/// Skips silently when the `combos` table does not exist yet (a fresh
/// database creates it, with the column, via migration 001). Runs before the
/// pending migrations so `002`'s backfill can reference the column on
/// databases that predate ADR-015.
fn ensure_combos_columns(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'combos'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(combos)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in COMBOS_COMPAT_COLUMNS {
        if !present.contains(*column) {
            conn.execute_batch(&format!("ALTER TABLE combos ADD COLUMN {column} {ddl}"))?;
        }
    }
    Ok(())
}

fn ensure_ledger(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _heterion_router_migrations (
            version TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TEXT NOT NULL DEFAULT (datetime('now'))
        );",
    )?;
    Ok(())
}

fn applied_versions(conn: &Connection) -> Result<HashSet<String>> {
    let mut statement = conn.prepare("SELECT version FROM _heterion_router_migrations")?;
    let versions = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(versions)
}

/// Columns the call journal needs on `call_logs` that postdate the 001 base
/// schema: how the upstream ended the turn (`finish_reason`), whether the
/// answer carried a tool call (`tool_called`) and whether the request offered
/// tools at all (`had_tools`).
///
/// They are additive and nullable, and they arrive the same way the `combos`
/// and `api_keys` columns do — as a boot-time convergence step rather than a
/// ledger migration. A ledger migration cannot do the job: `ALTER TABLE` is
/// not idempotent in SQLite, and a database that predates `call_logs`
/// entirely (the Node server never created one) has nothing to alter, so the
/// statement would abort the whole boot.
const CALL_LOG_COMPAT_COLUMNS: &[(&str, &str)] = &[
    ("finish_reason", "TEXT"),
    ("tool_called", "INTEGER"),
    ("had_tools", "INTEGER"),
    // The attribution token of the request: `routing_decisions.request_id`
    // carries the same id for `auto` plans, so a decision joins the calls it
    // produced on one key. Nullable — rows written before it keep NULL.
    ("request_id", "TEXT"),
];

/// Columns the measured catalogue needs (ADR-034) that postdate migration
/// 005: consecutive authoritative misses, the moment a model was marked
/// absent, whether the platform's own pricing admits it to `auto`, and the
/// observation time a late result is judged against.
const CATALOG_COMPAT_COLUMNS: &[(&str, &str)] = &[
    ("misses", "INTEGER NOT NULL DEFAULT 0"),
    ("stale_at", "TEXT"),
    ("admitted", "INTEGER NOT NULL DEFAULT 1"),
    ("observed_unix", "INTEGER NOT NULL DEFAULT 0"),
    ("first_seen_unix", "INTEGER NOT NULL DEFAULT 0"),
];

/// Add any [`CALL_LOG_COMPAT_COLUMNS`] the database lacks.
///
/// Skips silently when the `call_logs` table does not exist yet (a fresh
/// database creates it via migration 001). The journal writes both columns on
/// every row, so the step must run before the first write — it does, on every
/// boot, before the gateway starts serving.
fn ensure_call_logs_columns(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'call_logs'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(call_logs)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in CALL_LOG_COMPAT_COLUMNS {
        if !present.contains(*column) {
            conn.execute_batch(&format!("ALTER TABLE call_logs ADD COLUMN {column} {ddl}"))?;
        }
    }
    Ok(())
}

/// Columns the admin API needs on `api_keys` that postdate the 001 base
/// schema. The JS server adds them through its own migrations; a fresh Rust
/// database needs them too. All nullable or constant-defaulted, so the
/// backfill never touches existing rows and never fails where the JS server
/// already added them.
const API_KEYS_COMPAT_COLUMNS: &[(&str, &str)] = &[
    ("key_prefix", "TEXT"),
    ("revoked_at", "TEXT"),
    ("expires_at", "TEXT"),
    ("last_used_at", "TEXT"),
    ("is_active", "INTEGER NOT NULL DEFAULT 1"),
    ("is_banned", "INTEGER NOT NULL DEFAULT 0"),
    ("key_hash", "TEXT"),
    ("scopes", "TEXT"),
    ("allowed_combos", "TEXT"),
    ("stream_default_mode", "TEXT"),
    ("allowed_quotas", "TEXT"),
    ("disable_non_public_models", "INTEGER"),
    ("usage_limit_enabled", "INTEGER"),
    ("max_sessions", "INTEGER"),
    ("allow_usage_command", "INTEGER"),
    ("chaos_mode_enabled", "INTEGER"),
    ("cache_default_mode", "TEXT"),
    ("model_access_mode", "TEXT"),
    ("compression_enabled", "INTEGER"),
];

/// Add any [`API_KEYS_COMPAT_COLUMNS`] the database lacks.
///
/// Runs on every boot (not via the ledger): the JS-owned database already
/// has these columns, so there is nothing versioned to record — the PRAGMA
/// check makes the step a no-op there.
fn ensure_api_keys_columns(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'api_keys'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(api_keys)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in API_KEYS_COMPAT_COLUMNS {
        if !present.contains(*column) {
            conn.execute_batch(&format!("ALTER TABLE api_keys ADD COLUMN {column} {ddl}"))?;
        }
    }
    Ok(())
}

/// Additive columns `provider_connections` needs that the JS-owned schema
/// predates.
///
/// `proxy_url` carries one pinned egress per account and is encrypted by the
/// gateway before it reaches the row (`enc:v1:`), exactly like a token; the
/// column itself is plain `TEXT`.
const PROVIDER_CONNECTIONS_COMPAT_COLUMNS: &[(&str, &str)] = &[("proxy_url", "TEXT")];

/// Add any [`PROVIDER_CONNECTIONS_COMPAT_COLUMNS`] the database lacks.
///
/// Same boot-time convergence as the key and catalogue columns: a database
/// created before the column existed is upgraded in place, and a database
/// without the table at all is left alone.
fn ensure_provider_connections_columns(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'provider_connections'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(provider_connections)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in PROVIDER_CONNECTIONS_COMPAT_COLUMNS {
        if !present.contains(*column) {
            conn.execute_batch(&format!(
                "ALTER TABLE provider_connections ADD COLUMN {column} {ddl}"
            ))?;
        }
    }
    Ok(())
}

/// Columns the usage series (M2a) needs on `usage_history`: where each token
/// count came from (`reported` / `estimated` / `unknown`).
///
/// Additive and nullable like the journal and key columns, and added the same
/// boot-time way: `ALTER TABLE` is not idempotent, and a database owned by the
/// Node server may already carry the columns, in which case the PRAGMA check
/// makes this step a no-op. Rows written before the columns existed keep NULL,
/// which the read side reports as unknown provenance — never as reported.
const USAGE_HISTORY_COMPAT_COLUMNS: &[(&str, &str)] = &[
    (
        "tokens_input_provenance",
        "TEXT CHECK (tokens_input_provenance IS NULL \
            OR tokens_input_provenance IN ('reported', 'estimated', 'unknown'))",
    ),
    (
        "tokens_output_provenance",
        "TEXT CHECK (tokens_output_provenance IS NULL \
            OR tokens_output_provenance IN ('reported', 'estimated', 'unknown'))",
    ),
    (
        "tokens_cache_read_provenance",
        "TEXT CHECK (tokens_cache_read_provenance IS NULL \
            OR tokens_cache_read_provenance IN ('reported', 'estimated', 'unknown'))",
    ),
];

/// Add any [`USAGE_HISTORY_COMPAT_COLUMNS`] the database lacks.
fn ensure_usage_history_provenance_columns(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'usage_history'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(usage_history)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in USAGE_HISTORY_COMPAT_COLUMNS {
        if !present.contains(*column) {
            conn.execute_batch(&format!(
                "ALTER TABLE usage_history ADD COLUMN {column} {ddl}"
            ))?;
        }
    }
    Ok(())
}

/// Add any [`CATALOG_COMPAT_COLUMNS`] the database lacks.
///
/// Same boot-time convergence as the journal and key columns: `ALTER TABLE`
/// is not idempotent, and a database that predates `provider_catalog`
/// entirely has nothing to alter.
fn ensure_provider_catalog_columns(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'provider_catalog'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(provider_catalog)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in CATALOG_COMPAT_COLUMNS {
        if !present.contains(*column) {
            conn.execute_batch(&format!(
                "ALTER TABLE provider_catalog ADD COLUMN {column} {ddl}"
            ))?;
        }
    }
    Ok(())
}

/// SQL of one ledger migration, for boot-time repairs that must recreate a
/// table after an older column layout was archived.
fn migration_sql(version: &str) -> &'static str {
    MIGRATIONS
        .iter()
        .find(|migration| migration.version == version)
        .map(|migration| migration.sql)
        .expect("known migration version")
}

/// Rebuild a pre-006-schema `model_intelligence` table left in a database
/// whose ledger already records migration 006 as applied.
///
/// The 006 migration was rewritten in place during development: databases
/// created from the older definition keep the 8-column table (model, source,
/// category, score, elo_raw, confidence, synced_at, expires_at) while the
/// current readers and the boot-time trigger expect the 20-column journal.
/// The old rows are preserved under `model_intelligence_legacy`; the current
/// table, view and trigger are recreated from the shipped migration SQL.
fn ensure_model_intelligence_schema(conn: &mut Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'model_intelligence'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(DbError::from)?;
    if table.is_none() {
        return Ok(());
    }
    let mut statement = conn.prepare("PRAGMA table_info(model_intelligence)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    drop(statement);
    if present.contains("provider") && present.contains("model_id") {
        return Ok(());
    }

    let transaction = conn.transaction()?;
    transaction.execute_batch(
        "DROP VIEW IF EXISTS model_intelligence_latest;
         DROP TRIGGER IF EXISTS model_intelligence_append_only;",
    )?;
    let mut legacy = "model_intelligence_legacy".to_string();
    let mut suffix = 2_u32;
    loop {
        let taken: Option<String> = transaction
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [&legacy],
                |row| row.get(0),
            )
            .optional()?;
        if taken.is_none() {
            break;
        }
        legacy = format!("model_intelligence_legacy_{suffix}");
        suffix += 1;
    }
    transaction.execute_batch(&format!(
        "ALTER TABLE model_intelligence RENAME TO {legacy};"
    ))?;
    transaction.execute_batch(migration_sql("006"))?;
    transaction.execute_batch(migration_sql("008"))?;
    transaction.commit()?;
    Ok(())
}

/// Apply every migration the ledger lacks, oldest first, then converge
/// additive columns the admin API needs.
///
/// Returns the versions applied by this call (empty when up to date).
pub fn migrate(conn: &mut Connection) -> Result<Vec<String>> {
    ensure_ledger(conn)?;
    let applied = applied_versions(conn)?;

    ensure_combos_columns(conn)?;

    let mut newly_applied = Vec::new();
    for migration in MIGRATIONS {
        if applied.contains(migration.version) {
            continue;
        }

        let transaction = conn.transaction()?;
        if let Err(source) = transaction.execute_batch(migration.sql) {
            return Err(DbError::Migration(
                migration.version.to_string(),
                source.to_string(),
            ));
        }
        transaction.execute(
            "INSERT OR IGNORE INTO _heterion_router_migrations (version, name) VALUES (?1, ?2)",
            rusqlite::params![migration.version, migration.name],
        )?;
        transaction.commit()?;
        newly_applied.push(migration.version.to_string());
    }
    ensure_api_keys_columns(conn)?;
    ensure_call_logs_columns(conn)?;
    ensure_provider_catalog_columns(conn)?;
    ensure_provider_connections_columns(conn)?;
    ensure_usage_history_provenance_columns(conn)?;
    ensure_model_intelligence_schema(conn)?;
    ensure_model_availability_table(conn)?;
    ensure_routing_decisions_table(conn)?;
    Ok(newly_applied)
}

/// Create the decision journal and add missing columns without disturbing old rows.
fn ensure_routing_decisions_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS routing_decisions (
        id TEXT PRIMARY KEY, request_id TEXT, task_type TEXT, combo_id TEXT,
        provider_selected TEXT, model_selected TEXT, score REAL, factors_json TEXT,
        fallbacks_triggered INTEGER, success INTEGER, latency_ms INTEGER, cost REAL,
        source TEXT, created_at TEXT
    );",
    )?;
    let mut statement = conn.prepare("PRAGMA table_info(routing_decisions)")?;
    let present: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in [
        ("id", "TEXT"),
        ("request_id", "TEXT"),
        ("task_type", "TEXT"),
        ("combo_id", "TEXT"),
        ("provider_selected", "TEXT"),
        ("model_selected", "TEXT"),
        ("score", "REAL"),
        ("factors_json", "TEXT"),
        ("fallbacks_triggered", "INTEGER"),
        ("success", "INTEGER"),
        ("latency_ms", "INTEGER"),
        ("cost", "REAL"),
        ("source", "TEXT"),
        ("created_at", "TEXT"),
    ] {
        if !present.contains(column) {
            conn.execute_batch(&format!(
                "ALTER TABLE routing_decisions ADD COLUMN {column} {ddl}"
            ))?;
        }
    }
    Ok(())
}

/// Per-model availability and measured benchmark calibration.
///
/// `available = 0` hides a model the router measured as unreachable from the
/// Auto pool and the operator catalogue; a model absent from this table is
/// unknown (visible, as before). `benchmark_score` is the mean score of the
/// balanced agentic suite (0..6) and drives the calibrated priority.
fn ensure_model_availability_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS model_availability (
            provider TEXT NOT NULL,
            model_id TEXT NOT NULL,
            available INTEGER NOT NULL DEFAULT 1 CHECK (available IN (0, 1)),
            status INTEGER,
            reason TEXT NOT NULL DEFAULT '',
            checked_at TEXT NOT NULL DEFAULT (datetime('now')),
            benchmark_score REAL CHECK (benchmark_score IS NULL OR (benchmark_score >= 0 AND benchmark_score <= 6)),
            benchmark_attempts INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (provider, model_id)
        );",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn insert_routing_decision(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO routing_decisions(id, request_id, task_type, combo_id, provider_selected, model_selected, score, factors_json, fallbacks_triggered, success, latency_ms, cost, source, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, NULL, NULL, NULL, 'auto', strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            rusqlite::params![id, "request", "edit", "auto", "provider", "model", "{}", 0],
        ).unwrap();
    }

    #[test]
    fn routing_decisions_accepts_gateway_insert() {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        insert_routing_decision(&db.connection(), "new");
        db.migrate().unwrap();
        let count: i64 = db
            .connection()
            .query_row(
                "SELECT count(*) FROM routing_decisions WHERE id = 'new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn routing_decisions_existing_rows_and_missing_columns_survive() {
        let db = Db::open_in_memory().unwrap();
        db.connection().execute_batch("CREATE TABLE routing_decisions (id TEXT PRIMARY KEY, task_type TEXT); INSERT INTO routing_decisions VALUES ('old', 'legacy');").unwrap();
        db.migrate().unwrap();
        insert_routing_decision(&db.connection(), "new");
        db.migrate().unwrap();
        let guard = db.connection();
        let old: String = guard
            .query_row(
                "SELECT task_type FROM routing_decisions WHERE id = 'old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old, "legacy");
        let count: i64 = guard
            .query_row("SELECT count(*) FROM routing_decisions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn fresh_db_applies_001_002_and_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        let mut guard = db.connection();

        let first = migrate(&mut guard).unwrap();
        assert_eq!(
            first,
            vec![
                "001".to_string(),
                "002".to_string(),
                "003".to_string(),
                "004".to_string(),
                "005".to_string(),
                "006".to_string(),
                "007".to_string(),
                "008".to_string()
            ]
        );

        let second = migrate(&mut guard).unwrap();
        assert!(second.is_empty());

        let tables: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // 17 base tables + the three capability tables + the probe table +
        // the catalogue table + model_intelligence + task_demand + its
        // requirement table + model_availability + routing_decisions + the ledger.
        assert_eq!(tables, 28);
    }

    /// The exact schema a database created before ADR-015 has: ledger says
    /// 001 is applied and `combos` has no `active` column.
    fn open_pre_adr015_db() -> Db {
        let db = Db::open_in_memory().unwrap();
        {
            let guard = db.connection();
            guard
                .execute_batch(
                    "CREATE TABLE combos (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE,
                     data TEXT NOT NULL,
                     sort_order INTEGER NOT NULL DEFAULT 0,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE _heterion_router_migrations (
                     version TEXT PRIMARY KEY,
                     name TEXT NOT NULL,
                     applied_at TEXT NOT NULL DEFAULT (datetime('now'))
                 );
                 INSERT INTO _heterion_router_migrations (version, name)
                     VALUES ('001', 'initial_schema');",
                )
                .unwrap();
        }
        db
    }

    #[test]
    fn pre_adr015_db_gains_active_column_without_losing_rows() {
        let db = open_pre_adr015_db();
        {
            let guard = db.connection();
            guard
                .execute(
                    "INSERT INTO combos (id, name, data, sort_order, created_at, updated_at)
                     VALUES ('keep', 'vivanta-code', '{\"name\":\"vivanta-code\",\"models\":[{\"id\":\"m1\"}]}', 0, datetime('now'), datetime('now'))",
                    [],
                )
                .unwrap();
        }

        let mut guard = db.connection();
        let applied = migrate(&mut guard).unwrap();
        assert_eq!(
            applied,
            vec![
                "002".to_string(),
                "003".to_string(),
                "004".to_string(),
                "005".to_string(),
                "006".to_string(),
                "007".to_string(),
                "008".to_string()
            ]
        );

        let columns: HashSet<String> = {
            let mut statement = guard.prepare("PRAGMA table_info(combos)").unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        assert!(columns.contains("active"), "active column missing");

        // Existing rows survive the ALTER, defaulted to active.
        let (name, active): (String, i64) = guard
            .query_row(
                "SELECT name, active FROM combos WHERE id = 'keep'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(name, "vivanta-code");
        assert_eq!(active, 1);
    }

    #[test]
    fn pre_adr015_empty_combos_are_archived_not_deleted() {
        let db = open_pre_adr015_db();
        {
            let guard = db.connection();
            guard
                .execute_batch(
                    "INSERT INTO combos (id, name, data, sort_order, created_at, updated_at) VALUES
                     ('dead', 'vivanta-auto', '{\"name\":\"vivanta-auto\",\"models\":[]}', 0, datetime('now'), datetime('now')),
                     ('live', 'vivanta-code', '{\"name\":\"vivanta-code\",\"models\":[{\"id\":\"m1\"}]}', 1, datetime('now'), datetime('now')),
                     ('broken', 'broken-json', 'not json at all', 2, datetime('now'), datetime('now'));",
                )
                .unwrap();
        }

        let mut guard = db.connection();
        migrate(&mut guard).unwrap();

        let rows: Vec<(String, i64)> = {
            let mut statement = guard
                .prepare("SELECT id, active FROM combos ORDER BY id")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        // Empty-model combo archived (active = 0); everything else untouched.
        assert_eq!(
            rows,
            vec![
                ("broken".to_string(), 1),
                ("dead".to_string(), 0),
                ("live".to_string(), 1),
            ]
        );
        // No deletion: all three rows still exist (checked by the count above).
    }

    #[test]
    fn preseeded_ledger_skips_base_schema() {
        let db = open_pre_adr015_db();

        // A database the Node server already migrated must not have its base
        // schema re-run — only the later migrations apply on top.
        let mut guard = db.connection();
        let applied = migrate(&mut guard).unwrap();
        assert_eq!(
            applied,
            vec![
                "002".to_string(),
                "003".to_string(),
                "004".to_string(),
                "005".to_string(),
                "006".to_string(),
                "007".to_string(),
                "008".to_string()
            ]
        );
    }

    fn api_keys_columns(conn: &rusqlite::Connection) -> HashSet<String> {
        let mut statement = conn.prepare("PRAGMA table_info(api_keys)").unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    fn call_logs_columns(conn: &rusqlite::Connection) -> HashSet<String> {
        let mut statement = conn.prepare("PRAGMA table_info(call_logs)").unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn fresh_db_gains_call_log_turn_columns() {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        let guard = db.connection();

        let columns = call_logs_columns(&guard);
        assert!(columns.contains("finish_reason"), "finish_reason missing");
        assert!(columns.contains("tool_called"), "tool_called missing");
        assert!(columns.contains("had_tools"), "had_tools missing");
    }

    #[test]
    fn a_journal_without_the_turn_columns_gains_them_on_boot() {
        // A database that already keeps a journal but predates the turn
        // columns: the boot step must add them, or every later write of a
        // journal row fails on an unknown column.
        let db = open_pre_adr015_db();
        {
            let guard = db.connection();
            guard
                .execute_batch("CREATE TABLE call_logs (id TEXT PRIMARY KEY, timestamp TEXT);")
                .unwrap();
        }

        let mut guard = db.connection();
        migrate(&mut guard).unwrap();
        let columns = call_logs_columns(&guard);
        assert!(columns.contains("finish_reason"), "finish_reason missing");
        assert!(columns.contains("tool_called"), "tool_called missing");
        assert!(columns.contains("had_tools"), "had_tools missing");
        // The rows that were already there survive the ALTER.
        let rows: i64 = guard
            .query_row("SELECT COUNT(*) FROM call_logs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// A database written before the column existed gains it on boot, and the
    /// second boot is a no-op (ALTER TABLE is not idempotent).
    #[test]
    fn provider_connections_gains_proxy_url_on_boot() {
        let db = Db::open_in_memory().unwrap();
        let mut guard = db.connection();
        migrate(&mut guard).unwrap();
        guard
            .execute_batch("ALTER TABLE provider_connections DROP COLUMN proxy_url")
            .unwrap();
        let columns: HashSet<String> = {
            let mut statement = guard
                .prepare("PRAGMA table_info(provider_connections)")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        assert!(!columns.contains("proxy_url"));

        migrate(&mut guard).unwrap();
        let columns: HashSet<String> = {
            let mut statement = guard
                .prepare("PRAGMA table_info(provider_connections)")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        assert!(columns.contains("proxy_url"));

        // Second convergence must not fail on the existing column.
        migrate(&mut guard).unwrap();
    }

    #[test]
    fn fresh_db_gains_api_keys_compat_columns() {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        let guard = db.connection();

        let columns = api_keys_columns(&guard);
        for column in [
            "key_prefix",
            "revoked_at",
            "expires_at",
            "last_used_at",
            "is_active",
            "is_banned",
            "key_hash",
            "scopes",
        ] {
            assert!(columns.contains(column), "{column} missing");
        }
        // Second boot is a no-op.
        drop(guard);
        db.migrate().unwrap();
    }

    #[test]
    fn already_extended_db_is_left_alone() {
        let db = Db::open_in_memory().unwrap();
        let mut guard = db.connection();
        migrate(&mut guard).unwrap();
        guard
            .execute(
                "INSERT INTO api_keys (id, name, key, revoked_at, created_at)
                 VALUES ('k', 'n', 'sk-x', '2026-01-01 00:00:00', datetime('now'))",
                [],
            )
            .unwrap();
        drop(guard);

        db.migrate().unwrap();
        let guard = db.connection();
        let revoked: String = guard
            .query_row(
                "SELECT revoked_at FROM api_keys WHERE id = 'k'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revoked, "2026-01-01 00:00:00");
    }

    /// A database from the old 8-column model_intelligence layout gets the
    /// current journal, view and trigger on boot; its legacy rows survive in
    /// an archive table and the repair is a no-op on the next boot.
    #[test]
    fn legacy_model_intelligence_is_archived_and_rebuilt() {
        let db = Db::open_in_memory().unwrap();
        let mut guard = db.connection();
        migrate(&mut guard).unwrap();
        guard
            .execute_batch(
                "DROP TRIGGER IF EXISTS model_intelligence_append_only;
                 DROP VIEW IF EXISTS model_intelligence_latest;
                 DROP TABLE model_intelligence;
                 CREATE TABLE model_intelligence (
                     model TEXT NOT NULL,
                     source TEXT NOT NULL,
                     category TEXT NOT NULL,
                     score REAL NOT NULL,
                     elo_raw INTEGER,
                     confidence TEXT,
                     synced_at TEXT NOT NULL DEFAULT (datetime('now')),
                     expires_at TEXT,
                     PRIMARY KEY (model, source, category)
                 ) WITHOUT ROWID;
                 INSERT INTO model_intelligence (model, source, category, score, confidence)
                 VALUES ('legacy-model', 'arena_elo', 'default', 0.98, 'high');",
            )
            .unwrap();

        migrate(&mut guard).unwrap();

        let columns: HashSet<String> = {
            let mut statement = guard
                .prepare("PRAGMA table_info(model_intelligence)")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        for column in ["provider", "model_id", "dimension", "as_of", "source_url"] {
            assert!(columns.contains(column), "{column} missing after repair");
        }
        let legacy_rows: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM model_intelligence_legacy",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_rows, 1);

        guard
            .execute_batch(
                "INSERT INTO model_intelligence
                    (provider, model_id, dimension, score, as_of, source, source_url)
                 VALUES ('gemini', 'gemini-test', 'general', 77.5, '2026-12-15', 'aa', 'https://example.test/model');",
            )
            .unwrap();
        let rows = crate::repos::latest_intelligence(&guard).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "gemini");
        assert_eq!(rows[0].model_id, "gemini-test");
        assert_eq!(rows[0].score, Some(77.5));

        migrate(&mut guard).unwrap();
        let legacy_after: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM model_intelligence_legacy",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_after, 1);
    }

    /// The token-provenance columns the usage series needs are additive: a row
    /// written before they existed reads back as NULL (unknown), never as
    /// `reported`, and an invented provenance value is refused.
    #[test]
    fn usage_history_provenance_columns_are_additive_and_null_safe() {
        const PROVENANCE: [&str; 3] = [
            "tokens_input_provenance",
            "tokens_output_provenance",
            "tokens_cache_read_provenance",
        ];

        let db = Db::open_in_memory().unwrap();
        let mut guard = db.connection();
        migrate(&mut guard).unwrap();

        // Simulate a database whose journal predates the provenance columns
        // and already holds a row.
        guard
            .execute_batch(
                "ALTER TABLE usage_history DROP COLUMN tokens_input_provenance;
                 ALTER TABLE usage_history DROP COLUMN tokens_output_provenance;
                 ALTER TABLE usage_history DROP COLUMN tokens_cache_read_provenance;
                 INSERT INTO usage_history (provider, model, timestamp)
                 VALUES ('opencode-free', 'deepseek-v4.1-flash-free', '2026-12-01 10:00:00');",
            )
            .unwrap();

        migrate(&mut guard).unwrap();

        let columns: HashSet<String> = {
            let mut statement = guard.prepare("PRAGMA table_info(usage_history)").unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        for column in PROVENANCE {
            assert!(columns.contains(column), "{column} missing");
        }

        // The legacy row survives with unknown provenance.
        let provenance: (Option<String>, Option<String>, Option<String>) = guard
            .query_row(
                "SELECT tokens_input_provenance, tokens_output_provenance,
                        tokens_cache_read_provenance
                 FROM usage_history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            provenance,
            (None, None, None),
            "a row from before the columns is unknown, not reported"
        );

        // New writes may state provenance; a made-up value is rejected.
        guard
            .execute(
                "UPDATE usage_history SET tokens_input_provenance = 'reported',
                        tokens_output_provenance = 'estimated',
                        tokens_cache_read_provenance = 'unknown'",
                [],
            )
            .unwrap();
        assert!(
            guard
                .execute(
                    "UPDATE usage_history SET tokens_input_provenance = 'guessed'",
                    [],
                )
                .is_err(),
            "the provenance allowlist is enforced"
        );

        // Second boot finds the columns and is a no-op.
        migrate(&mut guard).unwrap();
    }
}
