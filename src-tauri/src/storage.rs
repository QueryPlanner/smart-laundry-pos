use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::{Map, Number, Value};
#[cfg(test)]
use sqlx::sqlite::SqliteRow;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
#[cfg(test)]
use sqlx::{Column, TypeInfo, ValueRef};
use sqlx::{Connection, Row};

const MIGRATION_SQL: &str = include_str!("../migrations/001_initial_schema.sql");
const MIGRATION_V2_SQL: &str = include_str!("../migrations/002_counter_domain.sql");
const MIGRATION_V3_SQL: &str = include_str!("../migrations/003_default_rate_card.sql");
const MIGRATION_V4_SQL: &str = include_str!("../migrations/004_advance_daily_tags.sql");
const MIGRATION_V5_SQL: &str = include_str!("../migrations/005_order_trash.sql");
const MIGRATION_V6_SQL: &str = include_str!("../migrations/006_simplified_rate_card.sql");
const MIGRATION_V7_SQL: &str = include_str!("../migrations/007_trash_requests.sql");
const MIGRATION_V8_SQL: &str = include_str!("../migrations/008_wash_only_and_press.sql");
const MIGRATION_V9_SQL: &str = include_str!("../migrations/009_custom_services.sql");
const MIGRATION_V10_SQL: &str = include_str!("../migrations/010_split_payments.sql");
const MIGRATION_V11_SQL: &str = include_str!("../migrations/011_catalogue_pictures.sql");
const MIGRATION_V12_SQL: &str = include_str!("../migrations/012_print_choices.sql");
/// Every schema step, oldest first: its version number, its SQL and a name for error messages.
/// Startup, the schema contract and the test fixtures all read this one list, so a new step is
/// added here once and nowhere else.
const MIGRATION_STEPS: &[(i64, &str, &str)] = &[
    (1, MIGRATION_SQL, "v1 local database"),
    (2, MIGRATION_V2_SQL, "v2 counter"),
    (3, MIGRATION_V3_SQL, "v3 default rate card"),
    (
        4,
        MIGRATION_V4_SQL,
        "v4 advance payments, daily bills and tags",
    ),
    (5, MIGRATION_V5_SQL, "v5 order trash"),
    (6, MIGRATION_V6_SQL, "v6 simplified rate card"),
    (7, MIGRATION_V7_SQL, "v7 trash requests"),
    (8, MIGRATION_V8_SQL, "v8 wash only and wash + press"),
    (9, MIGRATION_V9_SQL, "v9 custom services"),
    (10, MIGRATION_V10_SQL, "v10 split payments"),
    (11, MIGRATION_V11_SQL, "v11 catalogue pictures"),
    (12, MIGRATION_V12_SQL, "v12 print choices"),
];
const SCHEMA_VERSION: i64 = 12;
/// The last step that rebuilds a table other tables point to (steps 8 and 9 both rebuild
/// `service_methods`). A database older than this is migrated with foreign keys switched off,
/// which SQLite only allows outside a transaction.
const LAST_TABLE_REBUILD_STEP: i64 = 9;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const WRITER_CONNECTIONS: u32 = 1;
const READER_CONNECTIONS: u32 = 4;
/// Backups are small; keeping 90 spans weeks of normal use even with several saves a day.
const BACKUP_LIMIT: usize = 90;

static TEMP_PATH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const REQUIRED_TABLES: &[(&str, &[&str])] = &[
    ("app_meta", &["key", "value", "updated_at"]),
    (
        "local_users",
        &[
            "id",
            "full_name",
            "pin_hash",
            "pin_salt",
            "role",
            "created_at",
            "updated_at",
        ],
    ),
    ("app_settings", &["key", "value", "updated_at"]),
    (
        "customers",
        &[
            "id",
            "customer_code",
            "name",
            "phone",
            "alternate_phone",
            "address",
            "customer_type",
            "notes",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    (
        "services",
        &[
            "id",
            "name",
            "description",
            "category",
            "price_per_piece",
            "price_per_kg",
            "active",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    ("order_sequences", &["year", "next_number"]),
    (
        "orders",
        &[
            "id",
            "order_number",
            "customer_id",
            "customer_name",
            "customer_phone",
            "order_type",
            "received_at",
            "expected_ready_at",
            "status",
            "subtotal",
            "discount_type",
            "discount_value",
            "discount_amount",
            "total_amount",
            "payment_status",
            "special_instructions",
            "damage_notes",
            "internal_notes",
            "created_by",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    (
        "order_items",
        &[
            "id",
            "order_id",
            "service_id",
            "item_name",
            "service_name",
            "service_type",
            "quantity",
            "weight_kg",
            "rate",
            "line_total",
            "created_at",
        ],
    ),
    (
        "payments",
        &[
            "id",
            "order_id",
            "amount",
            "method",
            "reference_number",
            "notes",
            "recorded_at",
            "recorded_by",
            "voided_at",
            "voided_by",
            "void_reason",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    (
        "order_status_history",
        &[
            "id",
            "order_id",
            "previous_status",
            "new_status",
            "changed_at",
            "changed_by",
            "notes",
        ],
    ),
    (
        "expenses",
        &[
            "id",
            "expense_date",
            "category",
            "description",
            "amount",
            "payment_method",
            "notes",
            "created_by",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    (
        "inventory_items",
        &[
            "id",
            "name",
            "current_quantity",
            "unit",
            "minimum_quantity",
            "purchase_cost",
            "notes",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    (
        "inventory_transactions",
        &[
            "id",
            "inventory_item_id",
            "change_quantity",
            "transaction_type",
            "reason",
            "created_by",
            "created_at",
        ],
    ),
    (
        "machines",
        &[
            "id",
            "name",
            "machine_type",
            "capacity",
            "purchase_date",
            "last_maintenance_date",
            "next_maintenance_date",
            "notes",
            "created_at",
            "updated_at",
            "version",
            "origin_device_id",
        ],
    ),
    (
        "audit_log",
        &[
            "id",
            "entity_type",
            "entity_id",
            "action",
            "details_json",
            "user_id",
            "created_at",
        ],
    ),
];

/// Tables and columns that schema version 4 added. Checked only for databases at version 4 or
/// later, so a version 3 database still validates until it is upgraded.
const REQUIRED_TABLES_V4: &[(&str, &[&str])] = &[
    ("order_day_sequences", &["day", "next_number"]),
    ("payments", &["kind"]),
    ("order_pieces", &["tagged"]),
];

/// Columns that schema version 5 added. Checked only for databases at version 5 or later.
const REQUIRED_TABLES_V5: &[(&str, &[&str])] = &[("orders", &["trashed_at", "trashed_by"])];

/// Columns that schema version 7 added. Checked only for databases at version 7 or later.
const REQUIRED_TABLES_V7: &[(&str, &[&str])] = &[(
    "orders",
    &[
        "trash_requested_at",
        "trash_requested_by",
        "trash_request_reason",
    ],
)];

/// Columns that schema version 10 added. Checked only for databases at version 10 or later.
const REQUIRED_TABLES_V10: &[(&str, &[&str])] = &[(
    "counter_split_payment_requests",
    &[
        "request_id",
        "order_id",
        "cash_payment_id",
        "upi_payment_id",
        "payload_hash",
        "created_at",
    ],
)];

const REQUIRED_FOREIGN_KEYS: &[(&str, &str, &str, &str)] = &[
    ("orders", "customers", "customer_id", "SET NULL"),
    ("orders", "local_users", "created_by", "NO ACTION"),
    ("order_items", "orders", "order_id", "CASCADE"),
    ("order_items", "services", "service_id", "SET NULL"),
    ("payments", "orders", "order_id", "CASCADE"),
    ("payments", "local_users", "recorded_by", "NO ACTION"),
    ("payments", "local_users", "voided_by", "NO ACTION"),
    ("order_status_history", "orders", "order_id", "CASCADE"),
    (
        "order_status_history",
        "local_users",
        "changed_by",
        "NO ACTION",
    ),
    ("expenses", "local_users", "created_by", "NO ACTION"),
    (
        "inventory_transactions",
        "inventory_items",
        "inventory_item_id",
        "CASCADE",
    ),
    (
        "inventory_transactions",
        "local_users",
        "created_by",
        "NO ACTION",
    ),
    ("audit_log", "local_users", "user_id", "NO ACTION"),
];

/// Foreign keys that schema version 10 added. Checked only for databases at version 10 or later,
/// because an older file does not have the split table yet.
const REQUIRED_FOREIGN_KEYS_V10: &[(&str, &str, &str, &str)] = &[
    (
        "counter_split_payment_requests",
        "orders",
        "order_id",
        "CASCADE",
    ),
    (
        "counter_split_payment_requests",
        "payments",
        "cash_payment_id",
        "CASCADE",
    ),
    (
        "counter_split_payment_requests",
        "payments",
        "upi_payment_id",
        "CASCADE",
    ),
];

// The SQL helpers below are the storage layer's own test fixtures. The app no longer exposes them
// as commands: the UI reaches the database only through the role-checked `counter_*` commands.
#[cfg(test)]
type SqlRows = Vec<Value>;

#[cfg(test)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlStatement {
    pub sql: String,
    #[serde(default)]
    pub values: Vec<Value>,
    #[serde(default)]
    pub expected_rows: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub mode: Option<StatementMode>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StatementMode {
    #[default]
    Execute,
    Select,
}

#[cfg(test)]
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SqlExecutionResult {
    pub rows_affected: u64,
    pub last_insert_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<SqlRows>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocalDatabaseInfo {
    pub path: String,
    pub restore_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

struct DatabasePools {
    writer: SqlitePool,
    // Only the test SQL helpers read through this pool today; kept so read-only screens can use
    // WAL snapshots without queueing behind the single writer.
    #[cfg_attr(not(test), allow(dead_code))]
    reader: SqlitePool,
}

pub struct DatabaseState {
    database_path: PathBuf,
    pools: Result<DatabasePools, String>,
    _lock_file: Option<File>,
    restore_pending: Arc<AtomicBool>,
    startup_warning: Option<String>,
}

pub struct RestoreRequest {
    database_path: PathBuf,
    source_path: String,
    writer_pool: Option<SqlitePool>,
    prior_error: Option<String>,
    lock_available: bool,
    restore_pending: Arc<AtomicBool>,
    /// Set for restores asked for through the app: the administrator account that must still be an
    /// active administrator when staging begins (see `crate::counter::authorize_restore`).
    admin_actor: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ApplyPhase {
    Prepared,
    OriginalMoved,
    ReplacementInstalled,
}

#[derive(Debug, Deserialize, Serialize)]
struct ApplyJournal {
    phase: ApplyPhase,
    old_database: Option<String>,
    recovery_snapshot: Option<String>,
}

impl DatabaseState {
    pub async fn open(database_path: PathBuf) -> Self {
        let database_path = absolute_path(database_path);
        let pending_path = pending_restore_path(&database_path);
        if let Some(directory) = database_path.parent() {
            if let Err(error) = fs::create_dir_all(directory) {
                return Self::failed(
                    database_path,
                    format!("Could not create the local database directory: {error}"),
                    None,
                    pending_path.exists(),
                );
            }
        }

        remove_partial_snapshots(&database_path);
        let lock_file = match acquire_instance_lock(&database_path) {
            Ok(file) => file,
            Err(error) => return Self::failed(database_path, error, None, pending_path.exists()),
        };

        let open_result = Self::open_pools_and_recover(&database_path).await;
        match open_result {
            Ok((pools, startup_warning)) => Self {
                database_path,
                pools: Ok(pools),
                _lock_file: Some(lock_file),
                restore_pending: Arc::new(AtomicBool::new(pending_path.exists())),
                startup_warning,
            },
            Err(error) => {
                Self::failed(database_path, error, Some(lock_file), pending_path.exists())
            }
        }
    }

    pub fn unavailable(error: impl Into<String>) -> Self {
        Self::failed(PathBuf::from("unavailable"), error.into(), None, false)
    }

    fn failed(
        database_path: PathBuf,
        error: String,
        lock_file: Option<File>,
        restore_pending: bool,
    ) -> Self {
        Self {
            database_path,
            pools: Err(error),
            _lock_file: lock_file,
            restore_pending: Arc::new(AtomicBool::new(restore_pending)),
            startup_warning: None,
        }
    }

    async fn open_pools_and_recover(
        database_path: &Path,
    ) -> Result<(DatabasePools, Option<String>), String> {
        let startup_warning = apply_pending_restore(database_path).await?;
        let pool_result = async {
            let existed = database_path.exists();
            let bootstrap = connect_writer_pool(database_path, false, WRITER_CONNECTIONS).await?;
            let initialized = async {
                if existed {
                    preserve_before_upgrade(&bootstrap, database_path).await?;
                }
                initialize_schema(&bootstrap, existed).await
            }
            .await;
            // A failed startup can still stage a restore. Close the bootstrap pool on every
            // result so its SQLite handles cannot outlive that failed startup on Windows.
            bootstrap.close().await;
            initialized?;
            validate_database(database_path).await?;

            let writer = connect_writer_pool(database_path, true, WRITER_CONNECTIONS).await?;
            let connection = writer
                .acquire()
                .await
                .map_err(|error| format!("Could not open the writable database: {error}"))?;
            drop(connection);

            let reader = connect_reader_pool(database_path, READER_CONNECTIONS).await?;
            Ok::<_, String>(DatabasePools { writer, reader })
        }
        .await;

        match pool_result {
            Ok(pools) => Ok((pools, startup_warning)),
            Err(error) => Err(match startup_warning {
                Some(warning) => format!("{error} {warning}"),
                None => error,
            }),
        }
    }

    pub(crate) fn writer_pool(&self) -> Result<&SqlitePool, String> {
        Ok(&self.pools()?.writer)
    }

    /// Close the SQLite pools and wait for their worker threads to exit. Dropping a pool only
    /// starts that close in the background, so Windows can keep the file locked for a while.
    /// Tests that reuse or rename the same path close explicitly instead of relying on `drop`.
    #[cfg(test)]
    pub(crate) async fn close_pools(&self) {
        if let Ok(pools) = &self.pools {
            pools.writer.close().await;
            pools.reader.close().await;
        }
    }

    fn pools(&self) -> Result<&DatabasePools, String> {
        self.pools.as_ref().map_err(Clone::clone)
    }

    pub fn info(&self) -> LocalDatabaseInfo {
        let error = self.pools.as_ref().err().cloned();
        LocalDatabaseInfo {
            path: self.database_path.to_string_lossy().to_string(),
            restore_pending: self.restore_pending.load(Ordering::Acquire)
                || pending_restore_path(&self.database_path).exists(),
            error,
            warning: self.startup_warning.clone(),
        }
    }

    pub fn set_startup_warning(&mut self, warning: impl Into<String>) {
        let warning = warning.into();
        self.startup_warning = Some(match self.startup_warning.take() {
            Some(existing) if !existing.trim().is_empty() => format!("{existing} {warning}"),
            _ => warning,
        });
    }

    #[cfg(test)]
    pub async fn local_select(&self, query: String, values: Vec<Value>) -> Result<SqlRows, String> {
        validate_sql(&query, SqlOperation::Select)?;
        let pool = &self.pools()?.reader;
        let rows = bind_values(sqlx::query(&query), &values)?
            .fetch_all(pool)
            .await
            .map_err(|error| format!("Database query failed: {error}"))?;
        rows_to_json(rows)
    }

    #[cfg(test)]
    pub async fn local_read_batch(
        &self,
        statements: Vec<SqlStatement>,
    ) -> Result<Vec<SqlRows>, String> {
        let pool = &self.pools()?.reader;
        let mut connection = pool.acquire().await.map_err(|error| {
            format!("Could not acquire a read-only database connection: {error}")
        })?;
        let mut transaction = connection
            .begin_with("BEGIN")
            .await
            .map_err(|error| format!("Could not begin the read snapshot: {error}"))?;

        let result = async {
            let mut output = Vec::with_capacity(statements.len());
            for statement in statements {
                validate_sql(&statement.sql, SqlOperation::Select)?;
                let rows = bind_values(sqlx::query(&statement.sql), &statement.values)?
                    .fetch_all(&mut *transaction)
                    .await
                    .map_err(|error| format!("Database read failed: {error}"))?;
                output.push(rows_to_json(rows)?);
            }
            Ok::<_, String>(output)
        }
        .await;

        match result {
            Ok(output) => {
                transaction
                    .commit()
                    .await
                    .map_err(|error| format!("Could not finish the read snapshot: {error}"))?;
                Ok(output)
            }
            Err(error) => match transaction.rollback().await {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(format!(
                    "{error} The read snapshot rollback also failed: {rollback_error}"
                )),
            },
        }
    }

    /// Start a serialized native write transaction after checking the staged-restore boundary.
    /// The writer pool is single-connection, so restore staging cannot race this transaction.
    pub async fn begin_counter_write(&self) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>, String> {
        let pools = self.pools()?;
        let transaction = pools
            .writer
            .begin()
            .await
            .map_err(|error| format!("Could not begin counter write transaction: {error}"))?;
        if self.restore_pending.load(Ordering::Acquire)
            || pending_restore_path(&self.database_path).exists()
        {
            transaction.rollback().await.map_err(|error| {
                format!("A restore is staged and transaction rollback failed: {error}")
            })?;
            return Err(
                "A restore is staged. Close and reopen the app before writing.".to_string(),
            );
        }
        Ok(transaction)
    }

    #[cfg(test)]
    pub async fn local_batch(
        &self,
        statements: Vec<SqlStatement>,
    ) -> Result<Vec<SqlExecutionResult>, String> {
        let pools = self.pools()?;
        let mut connection = pools.writer.acquire().await.map_err(|error| {
            format!("Could not acquire the writable database connection: {error}")
        })?;

        if self.restore_pending.load(Ordering::Acquire)
            || pending_restore_path(&self.database_path).exists()
        {
            return Err(
                "A restore is staged. Close and reopen the app before writing.".to_string(),
            );
        }

        if statements.is_empty() {
            return Ok(Vec::new());
        }

        let mut transaction = connection
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| format!("Could not begin the write transaction: {error}"))?;

        let result = async {
            let mut output = Vec::with_capacity(statements.len());
            for statement in statements {
                let mode = statement.mode.unwrap_or_default();
                let operation = if mode == StatementMode::Select {
                    SqlOperation::Select
                } else {
                    SqlOperation::Write
                };
                validate_sql(&statement.sql, operation)?;
                let query = bind_values(sqlx::query(&statement.sql), &statement.values)?;

                let execution = if mode == StatementMode::Select {
                    let rows = query
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(|error| format!("Database batch read failed: {error}"))?;
                    let rows = rows_to_json(rows)?;
                    SqlExecutionResult {
                        rows_affected: rows.len() as u64,
                        last_insert_id: None,
                        rows: Some(rows),
                    }
                } else {
                    let result = query
                        .execute(&mut *transaction)
                        .await
                        .map_err(|error| format!("Database batch write failed: {error}"))?;
                    SqlExecutionResult {
                        rows_affected: result.rows_affected(),
                        last_insert_id: Some(result.last_insert_rowid()),
                        rows: None,
                    }
                };

                if let Some(expected_rows) = statement.expected_rows {
                    if execution.rows_affected != expected_rows {
                        return Err(statement.error.unwrap_or_else(|| {
                            format!(
                                "Expected {expected_rows} affected row(s), got {}.",
                                execution.rows_affected
                            )
                        }));
                    }
                }
                output.push(execution);
            }
            Ok::<_, String>(output)
        }
        .await;

        match result {
            Ok(output) => {
                transaction
                    .commit()
                    .await
                    .map_err(|error| format!("Could not commit the write transaction: {error}"))?;
                Ok(output)
            }
            Err(error) => match transaction.rollback().await {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(format!(
                    "{error} The write transaction rollback also failed: {rollback_error}"
                )),
            },
        }
    }

    pub async fn backup_database(&self) -> Result<String, String> {
        let pools = self.pools()?;
        let mut connection = pools.writer.acquire().await.map_err(|error| {
            format!("Could not acquire the writable database connection: {error}")
        })?;
        let destination = match new_backup_path(&self.database_path, "laundry") {
            Ok(path) => path,
            Err(error) => {
                // The backups folder itself is unusable: still tell the owner.
                drop(connection);
                self.record_backup_failure(&error).await;
                return Err(error);
            }
        };

        let result = write_verified_snapshot(&mut connection, &destination).await;
        // The single writer connection must be free again before bookkeeping uses the pool.
        drop(connection);

        match result {
            Ok(()) => {
                // Tidying old backups must never undo a good new one (a locked old file,
                // or a clock that jumped backwards, must not cost the newest backup).
                let _ = prune_backups(&self.database_path, BACKUP_LIMIT, Some(&destination));
                self.record_backup(&destination).await;
                Ok(destination.to_string_lossy().to_string())
            }
            Err(error) => {
                let _ = remove_database_files(&destination);
                self.record_backup_failure(&error).await;
                Err(error)
            }
        }
    }

    /// Remember when the last backup finished and copy it to the optional second folder.
    /// Bookkeeping never fails a backup that already succeeded; problems are recorded for Admin.
    async fn record_backup(&self, snapshot: &Path) {
        let Ok(pools) = self.pools() else { return };
        let mirror_dir = self
            .setting(BACKUP_MIRROR_DIR)
            .await
            .filter(|d| !d.is_empty());
        let status = match mirror_dir {
            None => String::new(),
            Some(directory) => {
                let target = self.mirror_target(Path::new(&directory)).await;
                match mirror_backup(snapshot, &target) {
                    Ok(()) => "ok".to_string(),
                    Err(error) => format!("failed: {error}"),
                }
            }
        };
        let now = chrono::Utc::now().to_rfc3339();
        for (key, value) in [
            (BACKUP_LAST_AT, now.as_str()),
            (BACKUP_MIRROR_STATUS, status.as_str()),
            (BACKUP_LAST_ERROR, ""),
        ] {
            let _ = sqlx::query("INSERT INTO app_settings(key,value,updated_at) VALUES(?,?,CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at")
                .bind(key)
                .bind(value)
                .execute(&pools.writer)
                .await;
        }
    }

    /// Remember why the latest backup failed, so the owner is told instead of finding out later.
    pub(crate) async fn record_backup_failure(&self, error: &str) {
        let Ok(pools) = self.pools() else { return };
        let message: String = error.chars().take(300).collect();
        let _ = sqlx::query("INSERT INTO app_settings(key,value,updated_at) VALUES(?,?,CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at")
            .bind(BACKUP_LAST_ERROR)
            .bind(message)
            .execute(&pools.writer)
            .await;
    }

    /// A message for the sign-in screen when the latest backup failed, otherwise `None`.
    pub(crate) async fn backup_health(&self) -> Option<String> {
        let error = self
            .setting(BACKUP_LAST_ERROR)
            .await
            .filter(|e| !e.is_empty())?;
        Some(format!(
            "The last automatic backup failed: {error}. Open Admin > Backups to check."
        ))
    }

    /// True when a backup finished within `window` (used to avoid a backup on every restart of a
    /// crash loop, which would push real history out of the retained set).
    pub(crate) async fn backed_up_within(&self, window: chrono::Duration) -> bool {
        let Some(last) = self.setting(BACKUP_LAST_AT).await.filter(|v| !v.is_empty()) else {
            return false;
        };
        chrono::DateTime::parse_from_rfc3339(&last)
            .map(|at| chrono::Utc::now().signed_duration_since(at) < window)
            .unwrap_or(false)
    }

    /// Where backups for this computer go inside the chosen second folder: a subfolder named for
    /// this computer, so several shops sharing one USB stick never prune each other's files.
    pub(crate) async fn mirror_target(&self, base: &Path) -> PathBuf {
        let device = self.setting("device_id").await.unwrap_or_default();
        base.join(mirror_folder_name(&device))
    }

    pub(crate) async fn setting(&self, key: &str) -> Option<String> {
        let pools = self.pools().ok()?;
        sqlx::query_scalar("SELECT value FROM app_settings WHERE key=?")
            .bind(key)
            .fetch_optional(&pools.writer)
            .await
            .ok()
            .flatten()
    }

    pub(crate) fn backup_folder(&self) -> Result<PathBuf, String> {
        backup_directory(&self.database_path)
    }

    pub(crate) fn data_folder(&self) -> Result<PathBuf, String> {
        self.database_path
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "The local database directory is unavailable.".to_string())
    }

    pub fn restore_database(&self, source_path: String) -> RestoreRequest {
        RestoreRequest {
            database_path: self.database_path.clone(),
            source_path,
            writer_pool: self.pools.as_ref().ok().map(|pools| pools.writer.clone()),
            prior_error: self.pools.as_ref().err().cloned(),
            lock_available: self._lock_file.is_some(),
            restore_pending: Arc::clone(&self.restore_pending),
            admin_actor: None,
        }
    }
}

impl RestoreRequest {
    /// Require `actor_id` to still be an active administrator, checked and audited on the writer
    /// connection itself, after the "already staged" check and before the safety backup and
    /// staging, so a role change cannot slip in between the check and the restore.
    pub fn with_admin_actor(mut self, actor_id: String) -> Self {
        self.admin_actor = Some(actor_id);
        self
    }

    pub async fn apply(self) -> Result<String, String> {
        let Self {
            database_path,
            source_path,
            writer_pool,
            prior_error,
            lock_available,
            restore_pending,
            admin_actor,
        } = self;
        async move {
            if !lock_available {
                return Err(prior_error
                    .unwrap_or_else(|| "The database instance lock is unavailable.".to_string()));
            }
            if admin_actor.is_some() && writer_pool.is_none() {
                return Err(
                    prior_error.unwrap_or_else(|| "The database is unavailable.".to_string())
                );
            }

            let requested_path = source_path.clone();
            let source = PathBuf::from(source_path);
            ensure_not_live_database(&source, &database_path)?;
            let ready_snapshot = match prepare_restore_snapshot(&source, &database_path).await {
                Ok(path) => path,
                Err(error) => return Err(error),
            };

            let mut writer_connection = if let Some(pool) = writer_pool.as_ref() {
                let mut connection = match pool.acquire().await {
                    Ok(connection) => connection,
                    Err(error) => {
                        let _ = remove_database_files(&ready_snapshot);
                        return Err(format!(
                            "Could not acquire the writable database connection: {error}"
                        ));
                    }
                };
                if restore_pending.load(Ordering::Acquire)
                    || pending_restore_path(&database_path).exists()
                {
                    let _ = remove_database_files(&ready_snapshot);
                    return Err("A database restore is already staged.".to_string());
                }
                if let Some(actor_id) = admin_actor.as_deref() {
                    if let Err(error) = crate::counter::authorize_restore(
                        &mut connection,
                        actor_id,
                        &requested_path,
                    )
                    .await
                    {
                        let _ = remove_database_files(&ready_snapshot);
                        return Err(error);
                    }
                }
                if let Err(error) =
                    create_backup_on_connection(&mut connection, &database_path).await
                {
                    let _ = remove_database_files(&ready_snapshot);
                    return Err(error);
                }
                Some(connection)
            } else {
                None
            };

            let stage_result = async {
                if writer_pool.is_none() && pending_restore_path(&database_path).exists() {
                    quarantine_database_file(&pending_restore_path(&database_path)).map_err(
                        |error| format!("Could not preserve the previous staged restore: {error}"),
                    )?;
                }

                publish_pending_snapshot(&ready_snapshot, &database_path)?;
                restore_pending.store(true, Ordering::Release);
                Ok::<_, String>(())
            }
            .await;
            drop(writer_connection.take());

            if let Err(error) = stage_result {
                let _ = remove_database_files(&ready_snapshot);
                return Err(error);
            }

            Ok("Restore staged. Close and reopen the app to apply it.".to_string())
        }
        .await
    }
}

async fn connect_writer_pool(
    database_path: &Path,
    wal: bool,
    max_connections: u32,
) -> Result<SqlitePool, String> {
    let mut options = SqliteConnectOptions::new()
        .filename(database_path)
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT);
    if wal {
        options = options.journal_mode(SqliteJournalMode::Wal);
    }
    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .connect_with(options)
        .await
        .map_err(|error| format!("Could not open the writable local database: {error}"))
}

async fn connect_reader_pool(
    database_path: &Path,
    max_connections: u32,
) -> Result<SqlitePool, String> {
    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(database_path)
                .read_only(true)
                .create_if_missing(false)
                .foreign_keys(true)
                .busy_timeout(BUSY_TIMEOUT),
        )
        .await
        .map_err(|error| format!("Could not open the read-only local database: {error}"))
}

/// Which schema version the file in front of us really is, whatever `PRAGMA user_version` says:
/// 0 for a file with no tables (new, or left by an interrupted first run), 1 for the original
/// tables, and 2 or more once the counter tables exist. A database from before the version was
/// recorded can hold the counter tables with `user_version` still 0; it counts as version 2.
/// One function decides this for both the safety copy and the migration, so they cannot disagree.
async fn detect_applied_version(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    recorded: i64,
) -> Result<i64, String> {
    if count_app_tables(connection).await? == 0 {
        return Ok(0);
    }
    if recorded >= 2 {
        return Ok(recorded);
    }
    if table_exists(connection, "counter_accounts").await? {
        return Ok(2);
    }
    Ok(1)
}

/// The message for a file written by a newer app. Both the startup path and the validator use it,
/// so the owner sees the same explanation wherever the file is opened.
fn unsupported_schema_version(version: i64) -> String {
    format!(
        "The local database uses unsupported schema version {version}. This app supports versions up to {SCHEMA_VERSION}; install the latest version of the app."
    )
}

/// Turns foreign-key enforcement on or off for this connection. Outside a transaction only.
async fn set_foreign_keys(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    on: bool,
) -> Result<(), String> {
    sqlx::query(if on {
        "PRAGMA foreign_keys = ON"
    } else {
        "PRAGMA foreign_keys = OFF"
    })
    .execute(&mut **connection)
    .await
    .map_err(|error| format!("Could not change foreign-key checking: {error}"))?;
    Ok(())
}

/// Applies every step the database has not had, in one transaction, then checks the result against
/// the schema contract and for integrity and foreign-key violations.
async fn migrate_schema(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    applied: i64,
) -> Result<(), String> {
    let mut transaction = connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|error| format!("Could not begin the schema migration: {error}"))?;
    let migration_result = async {
        // Each step runs only if the database has not had it yet, oldest first, all in one
        // transaction: a failure leaves the database exactly as it was.
        for &(step, sql, name) in MIGRATION_STEPS {
            if applied < step {
                sqlx::raw_sql(sql)
                    .execute(&mut *transaction)
                    .await
                    .map_err(|error| format!("The {name} migration failed: {error}"))?;
            }
        }
        sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .execute(&mut *transaction)
            .await
            .map_err(|error| format!("Could not record the schema version: {error}"))?;
        Ok::<_, String>(())
    }
    .await;
    if let Err(error) = migration_result {
        return match transaction.rollback().await {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(format!(
                "{error} The schema migration rollback also failed: {rollback_error}"
            )),
        };
    }
    transaction
        .commit()
        .await
        .map_err(|error| format!("Could not commit the schema migration: {error}"))?;
    validate_schema(connection, SCHEMA_VERSION).await?;
    validate_integrity_and_foreign_keys(connection).await?;
    Ok(())
}

async fn initialize_schema(pool: &SqlitePool, existed: bool) -> Result<(), String> {
    let mut connection = pool
        .acquire()
        .await
        .map_err(|error| format!("Could not inspect the local database: {error}"))?;
    let version = sqlx::query_scalar::<_, i64>("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .map_err(|error| format!("Could not read the local schema version: {error}"))?;

    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(unsupported_schema_version(version));
    }

    // A file left by an interrupted first run exists but holds no tables; it must still get the
    // full schema, so "is this a new database" is decided by what is inside, not by the file.
    let applied = if existed {
        detect_applied_version(&mut connection, version).await?
    } else {
        0
    };
    // The file is checked against the contract of the version it really has, before anything
    // is changed.
    match applied {
        0 => validate_integrity_and_foreign_keys(&mut connection).await?,
        1 => {
            validate_v1_schema(&mut connection).await?;
            validate_integrity_and_foreign_keys(&mut connection).await?;
        }
        _ => {
            validate_schema(&mut connection, applied).await?;
            validate_integrity_and_foreign_keys(&mut connection).await?;
        }
    }
    if applied < SCHEMA_VERSION {
        // Foreign keys must be off while a table that others point to is rebuilt, and SQLite ignores
        // the setting inside a transaction, so it is switched off before the migration begins. It is
        // switched back on whatever happens: this connection goes back into the pool.
        let rebuilds_tables = applied < LAST_TABLE_REBUILD_STEP;
        if rebuilds_tables {
            set_foreign_keys(&mut connection, false).await?;
        }
        let migrated = migrate_schema(&mut connection, applied).await;
        if rebuilds_tables {
            let restored = set_foreign_keys(&mut connection, true).await;
            migrated?;
            restored?;
        } else {
            migrated?;
        }
    }

    sqlx::query(
        "INSERT OR IGNORE INTO app_settings (key, value, updated_at) VALUES ('device_id', lower(hex(randomblob(16))), CURRENT_TIMESTAMP)",
    )
    .execute(&mut *connection)
    .await
    .map_err(|error| format!("Could not initialize the device identifier: {error}"))?;
    sqlx::query(
        "UPDATE app_settings SET value = lower(hex(randomblob(16))), updated_at = CURRENT_TIMESTAMP WHERE key = 'device_id' AND trim(value) = ''",
    )
    .execute(&mut *connection)
    .await
    .map_err(|error| format!("Could not repair the device identifier: {error}"))?;
    Ok(())
}

/// Before an existing database is moved to a newer schema, keep a verified copy of it. This app
/// cannot downgrade a database, so the copy is the way back if anything is wrong. The copy lives
/// in the backups folder, named for the version it holds (`pre-upgrade-v1-...`, `pre-upgrade-v2-...`),
/// under a name the automatic pruning never touches. The upgrade is refused (the app reports why)
/// if the copy cannot be made and verified.
async fn preserve_before_upgrade(pool: &SqlitePool, database_path: &Path) -> Result<(), String> {
    let mut connection = pool
        .acquire()
        .await
        .map_err(|error| format!("Could not inspect the local database: {error}"))?;
    let version = sqlx::query_scalar::<_, i64>("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .map_err(|error| format!("Could not read the local schema version: {error}"))?;
    // A newer file is refused later with a clear message; nothing here is being upgraded.
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    let applied = detect_applied_version(&mut connection, version).await?;
    if applied == 0 || applied >= SCHEMA_VERSION {
        return Ok(());
    }
    let mut created = None;
    let result = async {
        let destination = new_backup_path(database_path, &format!("pre-upgrade-v{applied}"))?;
        created = Some(destination.clone());
        write_verified_snapshot(&mut connection, &destination).await
    }
    .await;
    if let Err(error) = result {
        if let Some(destination) = created {
            let _ = remove_database_files(&destination);
        }
        return Err(format!(
            "The database could not be safely copied before upgrading, so it was left unchanged: {error} Free some disk space or check that the backups folder is writable, then open the program again."
        ));
    }
    Ok(())
}

async fn table_exists(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    table: &str,
) -> Result<bool, String> {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?")
        .bind(table)
        .fetch_one(&mut **connection)
        .await
        .map(|count| count > 0)
        .map_err(|error| format!("Could not inspect table {table}: {error}"))
}

async fn count_app_tables(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
) -> Result<i64, String> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name != '_sqlx_migrations'",
    )
    .fetch_one(&mut **connection)
    .await
    .map_err(|error| format!("Could not inspect the local schema: {error}"))
}

async fn validate_v1_schema(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
) -> Result<(), String> {
    for (table, required_columns) in REQUIRED_TABLES {
        let exists: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?")
                .bind(table)
                .fetch_one(&mut **connection)
                .await
                .map_err(|error| format!("Could not inspect v1 table {table}: {error}"))?;
        if exists == 0 {
            return Err(format!("The v1 database is missing table {table}."));
        }
        let rows = sqlx::query(&format!("PRAGMA table_info(\"{table}\")"))
            .fetch_all(&mut **connection)
            .await
            .map_err(|error| format!("Could not inspect v1 table {table}: {error}"))?;
        let columns = rows
            .iter()
            .map(|row| row.try_get::<String, _>("name"))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("Could not read v1 table {table}: {error}"))?;
        for required in *required_columns {
            if !columns
                .iter()
                .any(|column| column.eq_ignore_ascii_case(required))
            {
                return Err(format!(
                    "The v1 database table {table} is missing required column {required}."
                ));
            }
        }
    }
    validate_schema_contract_version(connection, 1).await?;
    Ok(())
}

/// Checks a database at `version` (2 or later). Tables and columns from the earlier versions are
/// always required; the version 4 additions are required only once the file is at version 4.
/// The whole schema is then compared with the contract for that version.
async fn validate_schema(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    version: i64,
) -> Result<(), String> {
    require_tables_and_columns(connection, REQUIRED_TABLES).await?;
    if version >= 4 {
        require_tables_and_columns(connection, REQUIRED_TABLES_V4).await?;
    }
    if version >= 5 {
        require_tables_and_columns(connection, REQUIRED_TABLES_V5).await?;
    }
    if version >= 7 {
        require_tables_and_columns(connection, REQUIRED_TABLES_V7).await?;
    }
    if version >= 10 {
        require_tables_and_columns(connection, REQUIRED_TABLES_V10).await?;
    }

    require_foreign_keys(connection, REQUIRED_FOREIGN_KEYS).await?;
    if version >= 10 {
        require_foreign_keys(connection, REQUIRED_FOREIGN_KEYS_V10).await?;
    }

    validate_schema_contract_version(connection, version).await
}

async fn require_foreign_keys(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    required_foreign_keys: &[(&str, &str, &str, &str)],
) -> Result<(), String> {
    for (table, parent, column, on_delete) in required_foreign_keys {
        let sql = format!("PRAGMA foreign_key_list(\"{table}\")");
        let rows = sqlx::query(&sql)
            .fetch_all(&mut **connection)
            .await
            .map_err(|error| format!("Could not inspect foreign keys for {table}: {error}"))?;
        let mut found = false;
        for row in rows {
            let row_table: String = row
                .try_get("table")
                .map_err(|error| format!("Could not read foreign keys for {table}: {error}"))?;
            let from: String = row
                .try_get("from")
                .map_err(|error| format!("Could not read foreign keys for {table}: {error}"))?;
            let action: String = row
                .try_get("on_delete")
                .map_err(|error| format!("Could not read foreign keys for {table}: {error}"))?;
            if row_table.eq_ignore_ascii_case(parent)
                && from.eq_ignore_ascii_case(column)
                && action.eq_ignore_ascii_case(on_delete)
            {
                found = true;
                break;
            }
        }
        if !found {
            return Err(format!(
                "The local database is missing a compatible foreign key on {table}.{column}."
            ));
        }
    }
    Ok(())
}

/// Every listed table must exist and hold every listed column (names compare without regard to
/// case). The messages are the ones the local database has always reported.
async fn require_tables_and_columns(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    required_tables: &[(&str, &[&str])],
) -> Result<(), String> {
    for (table, required_columns) in required_tables {
        let sql = format!("PRAGMA table_info(\"{table}\")");
        let rows = sqlx::query(&sql)
            .fetch_all(&mut **connection)
            .await
            .map_err(|error| format!("Could not inspect table {table}: {error}"))?;
        let columns = rows
            .iter()
            .map(|row| row.try_get::<String, _>("name"))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("Could not read table {table}: {error}"))?;
        if columns.is_empty() {
            return Err(format!("The local database is missing table {table}."));
        }
        for required in *required_columns {
            if !columns
                .iter()
                .any(|column| column.eq_ignore_ascii_case(required))
            {
                return Err(format!(
                    "The local database table {table} is missing required column {required}."
                ));
            }
        }
    }
    Ok(())
}

/// Compares the schema objects of `actual_connection` with the schema a database at `version`
/// must have: every migration step up to that version applied to an empty database. Steps that
/// only change data (version 3) add no objects, so versions 2 and 3 share one contract.
async fn validate_schema_contract_version(
    actual_connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    version: i64,
) -> Result<(), String> {
    let expected_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(":memory:")
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .map_err(|error| format!("Could not prepare the schema contract: {error}"))?;
    let expected_result = async {
        for &(step, sql, name) in MIGRATION_STEPS {
            if step <= version {
                sqlx::raw_sql(sql)
                    .execute(&expected_pool)
                    .await
                    .map_err(|error| {
                        format!("Could not prepare the {name} schema contract: {error}")
                    })?;
            }
        }
        let mut connection = expected_pool
            .acquire()
            .await
            .map_err(|error| format!("Could not inspect the schema contract: {error}"))?;
        schema_object_definitions(&mut connection).await
    }
    .await;
    expected_pool.close().await;
    let expected = expected_result?;
    let actual = schema_object_definitions(actual_connection).await?;

    for (object, expected_sql) in &expected {
        match actual.get(object) {
            Some(actual_sql) if actual_sql == expected_sql => {}
            Some(_) => {
                return Err(format!(
                    "The local database schema object {object} has an incompatible definition."
                ));
            }
            None => {
                return Err(format!(
                    "The local database is missing schema object {object}."
                ));
            }
        }
    }
    if let Some(object) = actual.keys().find(|object| !expected.contains_key(*object)) {
        return Err(format!(
            "The local database contains unsupported schema object {object}."
        ));
    }
    Ok(())
}

async fn schema_object_definitions(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
) -> Result<BTreeMap<String, String>, String> {
    let rows = sqlx::query(
        "SELECT type, name, sql FROM sqlite_master WHERE substr(name, 1, 7) != 'sqlite_' AND name != '_sqlx_migrations' AND substr(name, 1, length('_sqlx_migrations_')) != '_sqlx_migrations_' ORDER BY type, name",
    )
    .fetch_all(&mut **connection)
    .await
    .map_err(|error| format!("Could not inspect database schema definitions: {error}"))?;
    let mut definitions = BTreeMap::new();
    for row in rows {
        let kind: String = row
            .try_get("type")
            .map_err(|error| format!("Could not read a database schema object: {error}"))?;
        let name: String = row
            .try_get("name")
            .map_err(|error| format!("Could not read a database schema object: {error}"))?;
        let sql: Option<String> = row
            .try_get("sql")
            .map_err(|error| format!("Could not read a database schema definition: {error}"))?;
        let key = format!(
            "{}:{}",
            kind.to_ascii_lowercase(),
            name.to_ascii_lowercase()
        );
        let normalized = sql
            .as_deref()
            .map(normalize_schema_sql)
            .unwrap_or_else(|| "<sqlite-managed-index>".to_string());
        definitions.insert(key, normalized);
    }
    Ok(definitions)
}

fn normalize_schema_sql(sql: &str) -> String {
    let chars = sql.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(sql.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current.is_whitespace() {
            index += 1;
            continue;
        }
        if current == '-' && chars.get(index + 1) == Some(&'-') {
            index += 2;
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if current == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            while index + 1 < chars.len() && !(chars[index] == '*' && chars[index + 1] == '/') {
                index += 1;
            }
            index = (index + 2).min(chars.len());
            continue;
        }
        if current == '\'' {
            output.push_str("S{");
            output.push('\'');
            index += 1;
            while index < chars.len() {
                let character = chars[index];
                output.push(character);
                index += 1;
                if character == '\'' {
                    if chars.get(index) == Some(&'\'') {
                        output.push('\'');
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            output.push_str("};");
            continue;
        }
        if matches!(current, '"' | '`' | '[') {
            let closing = if current == '[' { ']' } else { current };
            let mut identifier = String::new();
            index += 1;
            while index < chars.len() {
                let character = chars[index];
                index += 1;
                if character == closing {
                    if chars.get(index) == Some(&closing) {
                        identifier.push(closing);
                        index += 1;
                    } else {
                        break;
                    }
                } else {
                    identifier.push(character);
                }
            }
            output.push_str("Q{");
            output.push_str(&identifier.to_ascii_lowercase());
            output.push_str("};");
            continue;
        }
        if current.is_alphanumeric() || current == '_' || current == '$' {
            output.push_str("I{");
            while index < chars.len()
                && (chars[index].is_alphanumeric() || matches!(chars[index], '_' | '$'))
            {
                output.extend(chars[index].to_lowercase());
                index += 1;
            }
            output.push_str("};");
            continue;
        }
        output.push(current);
        index += 1;
    }
    output
}

async fn validate_database(database_path: &Path) -> Result<(), String> {
    let pool = connect_reader_pool(database_path, 1).await?;
    let result = validate_database_pool(&pool).await;
    pool.close().await;
    result
}

async fn validate_database_pool(pool: &SqlitePool) -> Result<(), String> {
    let mut connection = pool
        .acquire()
        .await
        .map_err(|error| format!("Could not inspect the database file: {error}"))?;
    let version = sqlx::query_scalar::<_, i64>("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .map_err(|error| format!("Could not read the database schema version: {error}"))?;
    // Each file is checked against the contract of the version it records, so an older copy (a
    // pre-upgrade copy or a backup) is judged by its own version, not by the newest one.
    match version {
        0 if table_exists(&mut connection, "counter_accounts").await? => {
            validate_schema(&mut connection, 2).await?
        }
        0 | 1 => validate_v1_schema(&mut connection).await?,
        2..=SCHEMA_VERSION => validate_schema(&mut connection, version).await?,
        _ => return Err(unsupported_schema_version(version)),
    }

    validate_integrity_and_foreign_keys(&mut connection).await
}

async fn validate_integrity_and_foreign_keys(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
) -> Result<(), String> {
    let integrity_rows = sqlx::query("PRAGMA integrity_check")
        .fetch_all(&mut **connection)
        .await
        .map_err(|error| format!("Could not check database integrity: {error}"))?;
    if integrity_rows.len() != 1
        || integrity_rows[0]
            .try_get::<String, _>(0)
            .map_err(|error| format!("Could not read database integrity status: {error}"))?
            != "ok"
    {
        return Err("The database failed SQLite integrity_check.".to_string());
    }

    let foreign_key_rows = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&mut **connection)
        .await
        .map_err(|error| format!("Could not check database foreign keys: {error}"))?;
    if !foreign_key_rows.is_empty() {
        return Err(format!(
            "The database contains {} foreign-key violation(s).",
            foreign_key_rows.len()
        ));
    }
    Ok(())
}

async fn apply_pending_restore(database_path: &Path) -> Result<Option<String>, String> {
    let mut warning = recover_interrupted_restore(database_path).await?;
    let pending = pending_restore_path(database_path);
    if !pending.exists() {
        return Ok(warning);
    }

    if let Err(error) = validate_database(&pending).await {
        if !database_path.exists() {
            return Err(format!(
                "The staged restore failed validation and there is no original database to open. The staged file was preserved at {}. Details: {error}",
                pending.display()
            ));
        }
        let rejected = quarantine_database_file(&pending)?;
        warning = Some(format!(
            "The staged database restore failed validation and was preserved at {}. The active database was not replaced. Select a valid backup to try again. Details: {error}",
            rejected.display()
        ));
        return Ok(warning);
    }

    let apply_result = async {
        let old_path = if database_path.exists() {
            Some(unique_sibling_path(
                database_path,
                "restore-original",
                "db",
            )?)
        } else {
            None
        };
        let recovery_snapshot = if database_path.exists() {
            Some(create_recovery_snapshot(database_path).await?)
        } else {
            None
        };

        if database_path.exists() {
            checkpoint_database(database_path).await?;
            quarantine_sidecars(database_path, recovery_snapshot.as_deref())?;
        }

        write_apply_journal(
            database_path,
            &ApplyJournal {
                phase: ApplyPhase::Prepared,
                old_database: old_path
                    .as_ref()
                    .map(|path| file_name_string(path))
                    .transpose()?,
                recovery_snapshot: recovery_snapshot
                    .as_ref()
                    .map(|path| file_name_string(path))
                    .transpose()?,
            },
        )?;
        resume_interrupted_restore(database_path).await
    }
    .await;

    match apply_result {
        Ok(()) => Ok(warning),
        Err(error) => {
            let active_database_is_safe = !apply_journal_path(database_path).exists()
                && database_path.exists()
                && validate_database(database_path).await.is_ok();
            if !active_database_is_safe {
                return Err(error);
            }
            let rejected = if pending.exists() {
                Some(quarantine_database_file(&pending)?)
            } else {
                None
            };
            let rejected_note = rejected
                .as_deref()
                .map(|path| {
                    format!(
                        " The rejected staged file was preserved at {}.",
                        path.display()
                    )
                })
                .unwrap_or_default();
            warning = Some(format!(
                "The staged database restore reported an error. The active database passed validation.{rejected_note} Check the database records before continuing. Details: {error}"
            ));
            Ok(warning)
        }
    }
}

async fn recover_interrupted_restore(database_path: &Path) -> Result<Option<String>, String> {
    let journal_path = apply_journal_path(database_path);
    if !journal_path.exists() {
        return Ok(None);
    }
    match resume_interrupted_restore(database_path).await {
        Ok(()) => Ok(None),
        Err(error) => {
            let rollback_completed = !journal_path.exists()
                && database_path.exists()
                && validate_database(database_path).await.is_ok();
            if !rollback_completed {
                return Err(error);
            }
            let pending = pending_restore_path(database_path);
            let rejected = if pending.exists() {
                Some(quarantine_database_file(&pending)?)
            } else {
                None
            };
            let rejected_note = rejected
                .as_deref()
                .map(|path| {
                    format!(
                        " The rejected staged file was preserved at {}.",
                        path.display()
                    )
                })
                .unwrap_or_default();
            Ok(Some(format!(
                "Recovery of the interrupted database restore reported an error. The active database passed validation.{rejected_note} Check the database records before continuing. Details: {error}"
            )))
        }
    }
}

async fn resume_interrupted_restore(database_path: &Path) -> Result<(), String> {
    let mut journal = read_apply_journal(database_path)?;
    let pending = pending_restore_path(database_path);
    let old_path = journal
        .old_database
        .as_deref()
        .map(|name| safe_journal_sibling(database_path, name, "restore-original-"))
        .transpose()?;
    let recovery_snapshot = journal
        .recovery_snapshot
        .as_deref()
        .map(|name| safe_journal_backup_path(database_path, name, "laundry-recovery-"))
        .transpose()?;

    match journal.phase {
        ApplyPhase::Prepared => {
            if database_path.exists() {
                let old = old_path.as_ref().ok_or_else(|| {
                    "The restore journal is missing its original database path.".to_string()
                })?;
                if old.exists() {
                    return Err(
                        "The restore journal found an unexpected original database file."
                            .to_string(),
                    );
                }
                rename_database_file(database_path, old)
                    .map_err(|error| format!("Could not preserve the current database: {error}"))?;
                sync_parent_directory(database_path)?;
            } else if old_path.as_ref().is_some_and(|path| !path.exists()) {
                return Err("The restore journal cannot find the original database.".to_string());
            }
            journal.phase = ApplyPhase::OriginalMoved;
            write_apply_journal(database_path, &journal)?;
        }
        ApplyPhase::OriginalMoved | ApplyPhase::ReplacementInstalled => {}
    }

    if journal.phase == ApplyPhase::OriginalMoved {
        if database_path.exists() && !pending.exists() {
            if validate_database(database_path).await.is_ok() {
                journal.phase = ApplyPhase::ReplacementInstalled;
                write_apply_journal(database_path, &journal)?;
            } else {
                return restore_original_after_failed_apply(
                    database_path,
                    old_path.as_deref(),
                    "The replacement database is invalid and was not installed.".to_string(),
                );
            }
        } else {
            if database_path.exists() {
                return Err("The restore journal found an unexpected database file.".to_string());
            }
            if !pending.exists() {
                return restore_original_after_failed_apply(
                    database_path,
                    old_path.as_deref(),
                    "The staged restore file is missing; the original database was preserved."
                        .to_string(),
                );
            }
            if let Err(error) = validate_database(&pending).await {
                return restore_original_after_failed_apply(
                    database_path,
                    old_path.as_deref(),
                    format!("The staged database failed validation: {error}"),
                );
            }
            rename_database_file(&pending, database_path)
                .map_err(|error| format!("Could not install the staged database: {error}"))?;
            sync_parent_directory(database_path)?;
            journal.phase = ApplyPhase::ReplacementInstalled;
            write_apply_journal(database_path, &journal)?;
        }
    }

    if let Err(error) = validate_database(database_path).await {
        return restore_original_after_failed_apply(
            database_path,
            old_path.as_deref(),
            format!("The replacement database failed validation: {error}"),
        );
    }

    if let Some(old) = old_path.as_deref() {
        if old.exists() {
            if let Some(recovery_snapshot) = recovery_snapshot.as_deref() {
                if let Err(error) = validate_database(recovery_snapshot).await {
                    return restore_original_after_failed_apply(
                        database_path,
                        old_path.as_deref(),
                        format!(
                            "The recovery snapshot is invalid; the original database was restored: {error}"
                        ),
                    );
                }
            } else {
                return restore_original_after_failed_apply(
                    database_path,
                    old_path.as_deref(),
                    "The restore journal has no recovery snapshot; the original database was restored."
                        .to_string(),
                );
            }
            fs::remove_file(old).map_err(|error| {
                format!("Could not remove the temporary original database: {error}")
            })?;
        }
    }
    remove_apply_journal(database_path)?;
    Ok(())
}

fn restore_original_after_failed_apply(
    database_path: &Path,
    old_path: Option<&Path>,
    failure: String,
) -> Result<(), String> {
    let Some(old) = old_path.filter(|path| path.exists()) else {
        return Err(failure);
    };

    if database_path.exists() {
        if let Err(error) = quarantine_database_file(database_path) {
            return Err(format!(
                "{failure} Could not preserve the rejected file: {error}"
            ));
        }
    }
    rename_database_file(old, database_path)
        .map_err(|error| format!("{failure} Could not restore the original database: {error}"))?;
    sync_parent_directory(database_path)?;
    remove_apply_journal(database_path)?;
    Err(failure)
}

fn rename_database_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    // A recently validated or quarantined database may still be locked on Windows: the file
    // scanner and the closing connection threads can hold a share that blocks the move for
    // longer than a moment. Keep the atomic rename and retry only sharing or locking
    // violations, for up to 30 seconds.
    #[cfg(windows)]
    for _ in 0..600 {
        match fs::rename(source, destination) {
            Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
    fs::rename(source, destination)
}

async fn checkpoint_database(database_path: &Path) -> Result<(), String> {
    let pool = connect_writer_pool(database_path, false, 1).await?;
    let result = async {
        let row = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&pool)
            .await
            .map_err(|error| format!("Could not checkpoint the database WAL: {error}"))?;
        let busy: i64 = row
            .try_get(0)
            .map_err(|error| format!("Could not read the database checkpoint status: {error}"))?;
        if busy != 0 {
            return Err("The database is busy and its WAL could not be checkpointed.".to_string());
        }
        Ok::<_, String>(())
    }
    .await;
    pool.close().await;
    result?;

    let wal = sidecar_path(database_path, "-wal");
    if wal.exists() && fs::metadata(&wal).map_err(|error| error.to_string())?.len() > 0 {
        return Err("The database WAL still contains data after checkpointing.".to_string());
    }
    Ok(())
}

fn quarantine_sidecars(
    database_path: &Path,
    recovery_snapshot: Option<&Path>,
) -> Result<(), String> {
    let base = recovery_snapshot.unwrap_or(database_path);
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(database_path, suffix);
        if !sidecar.exists() {
            continue;
        }
        let preserved = unique_sibling_path(base, "pre-restore-sidecar", "tmp")?;
        rename_database_file(&sidecar, &preserved)
            .map_err(|error| format!("Could not preserve SQLite sidecar {suffix}: {error}"))?;
        sync_parent_directory(database_path)?;
        sync_parent_directory(&preserved)?;
    }
    Ok(())
}

async fn create_recovery_snapshot(database_path: &Path) -> Result<PathBuf, String> {
    let directory = backup_directory(database_path)?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create the recovery backup directory: {error}"))?;
    let destination = unique_path_in(&directory, "laundry-recovery", "db")?;
    let pool = connect_writer_pool(database_path, false, 1).await?;
    let result = async {
        let mut connection = pool
            .acquire()
            .await
            .map_err(|error| format!("Could not read the current database: {error}"))?;
        vacuum_into(&mut connection, &destination).await?;
        drop(connection);
        sync_file(&destination)?;
        sync_parent_directory(&destination)?;
        validate_database(&destination).await?;
        Ok::<_, String>(())
    }
    .await;
    pool.close().await;
    if let Err(error) = result {
        let _ = remove_database_files(&destination);
        return Err(error);
    }
    Ok(destination)
}

async fn prepare_restore_snapshot(source: &Path, live_database: &Path) -> Result<PathBuf, String> {
    if !source.exists() {
        return Err("The selected database backup does not exist.".to_string());
    }
    let directory = live_database
        .parent()
        .ok_or_else(|| "The local database directory is unavailable.".to_string())?;
    let work_path = unique_path_in(directory, "laundry-restore-work", "db")?;
    let ready_path = unique_path_in(directory, "laundry-restore-ready", "db")?;

    let preparation = async {
        let source_pool = connect_reader_pool(source, 1).await?;
        let source_validation = validate_database_pool(&source_pool).await;
        if let Err(error) = source_validation {
            source_pool.close().await;
            return Err(error);
        }
        let mut source_connection = source_pool
            .acquire()
            .await
            .map_err(|error| format!("Could not read the selected backup: {error}"))?;
        vacuum_into(&mut source_connection, &work_path).await?;
        drop(source_connection);
        source_pool.close().await;
        sync_file(&work_path)?;
        validate_database(&work_path).await?;

        let work_pool = connect_writer_pool(&work_path, false, 1).await?;
        initialize_schema(&work_pool, true).await?;
        let result = async {
            let mut work_connection = work_pool
                .acquire()
                .await
                .map_err(|error| format!("Could not prepare the selected backup: {error}"))?;
            vacuum_into(&mut work_connection, &ready_path).await?;
            drop(work_connection);
            Ok::<_, String>(())
        }
        .await;
        work_pool.close().await;
        result?;
        sync_file(&ready_path)?;
        validate_database(&ready_path).await?;
        Ok::<_, String>(())
    }
    .await;

    let _ = remove_database_files(&work_path);
    if let Err(error) = preparation {
        let _ = remove_database_files(&ready_path);
        return Err(error);
    }
    Ok(ready_path)
}

async fn create_backup_on_connection(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    database_path: &Path,
) -> Result<PathBuf, String> {
    let directory = backup_directory(database_path)?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create the backup directory: {error}"))?;
    let backup = unique_path_in(&directory, "laundry", "db")?;
    if let Err(error) = write_verified_snapshot(connection, &backup).await {
        let _ = remove_database_files(&backup);
        return Err(error);
    }
    // Tidying old backups must never undo a good new one.
    let _ = prune_backups(database_path, BACKUP_LIMIT, Some(&backup));
    Ok(backup)
}

fn partial_path(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(".partial");
    destination.with_file_name(name)
}

/// Write a snapshot that is either complete and verified or absent. It is written under a
/// `.partial` name, flushed, checked as a database, and only then renamed to its real name, so a
/// power cut or crash can never leave a truncated file that looks like the newest backup.
async fn write_verified_snapshot(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    destination: &Path,
) -> Result<(), String> {
    let partial = partial_path(destination);
    let result = async {
        vacuum_into(connection, &partial).await?;
        sync_file(&partial)?;
        validate_database(&partial).await?;
        rename_database_file(&partial, destination)
            .map_err(|error| format!("Could not finish the database snapshot: {error}"))?;
        sync_parent_directory(destination)
    }
    .await;
    if result.is_err() {
        let _ = remove_database_files(&partial);
    }
    result
}

/// Remove snapshot files that a crash left half-written. They never carry a real backup name.
fn remove_partial_snapshots(database_path: &Path) {
    let Ok(directory) = backup_directory(database_path) else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_string_lossy().ends_with(".partial") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

async fn vacuum_into(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Sqlite>,
    destination: &Path,
) -> Result<(), String> {
    if destination.exists() {
        return Err("The database snapshot target already exists.".to_string());
    }
    sqlx::query("VACUUM INTO ?")
        .bind(destination.to_string_lossy().to_string())
        .execute(&mut **connection)
        .await
        .map_err(|error| format!("Could not create a consistent SQLite snapshot: {error}"))?;
    Ok(())
}

fn publish_pending_snapshot(ready_snapshot: &Path, database_path: &Path) -> Result<(), String> {
    let pending = pending_restore_path(database_path);
    if pending.exists() {
        return Err("A database restore is already staged.".to_string());
    }
    rename_database_file(ready_snapshot, &pending)
        .map_err(|error| format!("Could not stage the selected database backup: {error}"))?;
    sync_parent_directory(database_path)?;
    Ok(())
}

fn ensure_not_live_database(source: &Path, database_path: &Path) -> Result<(), String> {
    let pending = pending_restore_path(database_path);
    let source_canonical = source.canonicalize().ok();
    let database_canonical = database_path.canonicalize().ok();
    let pending_canonical = pending.canonicalize().ok();
    if source_canonical.is_some() && source_canonical == database_canonical
        || source_canonical.is_some() && source_canonical == pending_canonical
    {
        return Err("Choose a backup file rather than the active database.".to_string());
    }
    Ok(())
}

#[cfg(test)]
fn validate_sql(sql: &str, operation: SqlOperation) -> Result<(), String> {
    let bytes = sql.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let keyword_start = index;
    while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
        index += 1;
    }
    let keyword = sql[keyword_start..index].to_ascii_uppercase();
    let allowed = match operation {
        SqlOperation::Select => keyword == "SELECT",
        SqlOperation::Write => matches!(keyword.as_str(), "INSERT" | "UPDATE" | "DELETE"),
    };
    if !allowed {
        return Err(match operation {
            SqlOperation::Select => "Only SELECT statements are allowed for reads.".to_string(),
            SqlOperation::Write => {
                "Only INSERT, UPDATE, DELETE, or SELECT statements are allowed in a batch."
                    .to_string()
            }
        });
    }

    let mut quote = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(end_quote) = quote {
            if byte == end_quote {
                if index + 1 < bytes.len() && bytes[index + 1] == end_quote {
                    index += 2;
                    continue;
                }
                quote = None;
            }
            index += 1;
            continue;
        }

        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'[' => quote = Some(b']'),
            b';' => return Err("SQL statement separators are not allowed.".to_string()),
            b'-' if index + 1 < bytes.len() && bytes[index + 1] == b'-' => {
                return Err("SQL comments are not allowed.".to_string())
            }
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'*' => {
                return Err("SQL comments are not allowed.".to_string())
            }
            _ => {}
        }
        index += 1;
    }

    if quote.is_some() {
        return Err("The SQL statement contains an unclosed quoted value.".to_string());
    }
    if sql[keyword_start..].trim().is_empty() {
        return Err("A SQL statement is required.".to_string());
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum SqlOperation {
    Select,
    Write,
}

#[cfg(test)]
fn bind_values<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    values: &[Value],
) -> Result<sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>, String> {
    for (index, value) in values.iter().enumerate() {
        query = match value {
            Value::Null => query.bind(Option::<String>::None),
            Value::Bool(value) => query.bind(i64::from(*value)),
            Value::Number(number) => {
                if let Some(value) = number.as_i64() {
                    query.bind(value)
                } else if let Some(value) = number.as_u64() {
                    let value = i64::try_from(value).map_err(|_| {
                        format!(
                            "SQL value {} is larger than SQLite's integer range.",
                            index + 1
                        )
                    })?;
                    query.bind(value)
                } else if let Some(value) = number.as_f64().filter(|value| value.is_finite()) {
                    query.bind(value)
                } else {
                    return Err(format!("SQL value {} is not a finite number.", index + 1));
                }
            }
            Value::String(value) => query.bind(value.clone()),
            Value::Array(_) | Value::Object(_) => {
                return Err(format!("SQL value {} must be a scalar or null.", index + 1))
            }
        };
    }
    Ok(query)
}

#[cfg(test)]
fn rows_to_json(rows: Vec<SqliteRow>) -> Result<SqlRows, String> {
    rows.iter().map(row_to_json).collect()
}

#[cfg(test)]
fn row_to_json(row: &SqliteRow) -> Result<Value, String> {
    let mut object = Map::with_capacity(row.columns().len());
    for (index, column) in row.columns().iter().enumerate() {
        let raw = row
            .try_get_raw(index)
            .map_err(|error| format!("Could not read SQLite column {}: {error}", column.name()))?;
        let value = if raw.is_null() {
            Value::Null
        } else {
            match raw.type_info().name() {
                "INTEGER" | "INT4" => Value::Number(Number::from(
                    row.try_get::<i64, _>(index)
                        .map_err(|error| format!("Could not decode SQLite integer: {error}"))?,
                )),
                "BOOLEAN" => Value::Bool(
                    row.try_get::<bool, _>(index)
                        .map_err(|error| format!("Could not decode SQLite boolean: {error}"))?,
                ),
                "REAL" => {
                    let value = row
                        .try_get::<f64, _>(index)
                        .map_err(|error| format!("Could not decode SQLite real: {error}"))?;
                    Value::Number(Number::from_f64(value).ok_or_else(|| {
                        "SQLite returned a non-finite real value that JSON cannot represent."
                            .to_string()
                    })?)
                }
                "BLOB" => {
                    let bytes = row
                        .try_get::<Vec<u8>, _>(index)
                        .map_err(|error| format!("Could not decode SQLite blob: {error}"))?;
                    Value::Array(bytes.into_iter().map(Value::from).collect())
                }
                "TEXT" | "DATE" | "TIME" | "DATETIME" => Value::String(
                    row.try_get::<String, _>(index)
                        .map_err(|error| format!("Could not decode SQLite text: {error}"))?,
                ),
                other => return Err(format!("SQLite returned unsupported column type {other}.")),
            }
        };
        object.insert(column.name().to_string(), value);
    }
    Ok(Value::Object(object))
}

fn acquire_instance_lock(database_path: &Path) -> Result<File, String> {
    let directory = database_path
        .parent()
        .ok_or_else(|| "The local database directory is unavailable.".to_string())?;
    let lock_path = directory.join("laundry.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| format!("Could not open the database instance lock: {error}"))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => {
            "Another Smart Laundry POS instance is using this database.".to_string()
        }
        std::fs::TryLockError::Error(error) => {
            format!("Could not acquire the database instance lock: {error}")
        }
    })?;
    Ok(file)
}

#[cfg(test)]
pub(crate) fn pending_restore_path_for_tests(database_path: &Path) -> PathBuf {
    pending_restore_path(database_path)
}

fn pending_restore_path(database_path: &Path) -> PathBuf {
    sibling_named(database_path, "laundry.restore.pending.db")
}

fn apply_journal_path(database_path: &Path) -> PathBuf {
    sibling_named(database_path, "laundry.restore.apply.json")
}

fn backup_directory(database_path: &Path) -> Result<PathBuf, String> {
    database_path
        .parent()
        .ok_or_else(|| "The local database directory is unavailable.".to_string())
        .map(|directory| directory.join("backups"))
}

fn new_backup_path(database_path: &Path, prefix: &str) -> Result<PathBuf, String> {
    let directory = backup_directory(database_path)?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create the backup directory: {error}"))?;
    unique_path_in(&directory, prefix, "db")
}

fn unique_path_in(directory: &Path, prefix: &str, extension: &str) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("System clock is unavailable: {error}"))?
            .as_nanos();
        let sequence = TEMP_PATH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(
            "{prefix}-{timestamp}-{}-{sequence}.{extension}",
            std::process::id(),
        ));
        if !path.exists() {
            return Ok(path);
        }
    }
    Err("Could not choose a unique temporary database path.".to_string())
}

fn unique_sibling_path(
    database_path: &Path,
    prefix: &str,
    extension: &str,
) -> Result<PathBuf, String> {
    let directory = database_path
        .parent()
        .ok_or_else(|| "The local database directory is unavailable.".to_string())?;
    unique_path_in(directory, prefix, extension)
}

fn sibling_named(database_path: &Path, name: &str) -> PathBuf {
    database_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(name)
}

fn sidecar_path(database_path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", database_path.to_string_lossy()))
}

fn file_name_string(path: &Path) -> Result<String, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .ok_or_else(|| "The restore journal path is not valid UTF-8.".to_string())
}

fn safe_journal_sibling(
    database_path: &Path,
    name: &str,
    required_prefix: &str,
) -> Result<PathBuf, String> {
    validate_journal_filename(name, required_prefix)?;
    Ok(sibling_named(database_path, name))
}

fn safe_journal_backup_path(
    database_path: &Path,
    name: &str,
    required_prefix: &str,
) -> Result<PathBuf, String> {
    validate_journal_filename(name, required_prefix)?;
    Ok(backup_directory(database_path)?.join(name))
}

fn validate_journal_filename(name: &str, required_prefix: &str) -> Result<(), String> {
    let path = Path::new(name);
    if path.components().count() != 1
        || path.file_name().and_then(|value| value.to_str()) != Some(name)
        || name == "."
        || name == ".."
        || !name.starts_with(required_prefix)
        || path.extension().and_then(|value| value.to_str()) != Some("db")
    {
        return Err("The restore journal contains an unsafe path.".to_string());
    }
    Ok(())
}

fn write_apply_journal(database_path: &Path, journal: &ApplyJournal) -> Result<(), String> {
    let journal_path = apply_journal_path(database_path);
    let temp = sibling_named(database_path, "laundry.restore.apply.json.tmp");
    let encoded = serde_json::to_vec(journal)
        .map_err(|error| format!("Could not encode the restore journal: {error}"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temp)
        .map_err(|error| format!("Could not write the restore journal: {error}"))?;
    file.write_all(&encoded)
        .map_err(|error| format!("Could not write the restore journal: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("Could not sync the restore journal: {error}"))?;
    rename_database_file(&temp, &journal_path)
        .map_err(|error| format!("Could not publish the restore journal: {error}"))?;
    sync_parent_directory(database_path)
}

fn read_apply_journal(database_path: &Path) -> Result<ApplyJournal, String> {
    let path = apply_journal_path(database_path);
    let mut file = File::open(&path)
        .map_err(|error| format!("Could not read the restore journal: {error}"))?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .map_err(|error| format!("Could not read the restore journal: {error}"))?;
    serde_json::from_slice(&contents)
        .map_err(|error| format!("The restore journal is invalid and was preserved: {error}"))
}

fn remove_apply_journal(database_path: &Path) -> Result<(), String> {
    let path = apply_journal_path(database_path);
    if path.exists() {
        fs::remove_file(path)
            .map_err(|error| format!("Could not remove the completed restore journal: {error}"))?;
        sync_parent_directory(database_path)?;
    }
    Ok(())
}

fn quarantine_database_file(database_path: &Path) -> Result<PathBuf, String> {
    let rejected = unique_sibling_path(database_path, "restore-rejected", "db")?;
    let mut moved_sidecars: Vec<(PathBuf, PathBuf)> = Vec::new();
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(database_path, suffix);
        if sidecar.exists() {
            let rejected_sidecar = sidecar_path(&rejected, suffix);
            if let Err(error) = rename_database_file(&sidecar, &rejected_sidecar) {
                for (original, preserved) in moved_sidecars.into_iter().rev() {
                    let _ = rename_database_file(&preserved, &original);
                }
                return Err(format!(
                    "Could not preserve a rejected database sidecar: {error}"
                ));
            }
            moved_sidecars.push((sidecar, rejected_sidecar));
        }
    }

    if let Err(error) = rename_database_file(database_path, &rejected) {
        for (original, preserved) in moved_sidecars.into_iter().rev() {
            let _ = rename_database_file(&preserved, &original);
        }
        return Err(format!(
            "Could not preserve the rejected database file: {error}"
        ));
    }
    sync_parent_directory(database_path)?;
    Ok(rejected)
}

pub(crate) const BACKUP_MIRROR_DIR: &str = "backup_mirror_dir";
pub(crate) const BACKUP_MIRROR_STATUS: &str = "backup_mirror_status";
pub(crate) const BACKUP_LAST_AT: &str = "backup_last_at";
pub(crate) const BACKUP_LAST_ERROR: &str = "backup_last_error";

pub(crate) fn mirror_folder_name(device_id: &str) -> String {
    let short: String = device_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    format!("SmartLaundry-backups-{short}")
}

/// Drive letter of a Windows path (`E:\x`, `e:/x`, `\\?\E:\x`), upper-cased.
pub(crate) fn drive_letter(path: &str) -> Option<char> {
    let trimmed = path.strip_prefix(r"\\?\").unwrap_or(path);
    let mut chars = trimmed.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    (chars.next() == Some(':')).then(|| letter.to_ascii_uppercase())
}

/// Whether two paths are on the same Windows drive (always false where there are no drive letters).
pub(crate) fn same_drive(a: &str, b: &str) -> bool {
    matches!((drive_letter(a), drive_letter(b)), (Some(x), Some(y)) if x == y)
}

/// Copy a finished snapshot to the second backup folder (for example a USB drive) and keep the
/// newest `BACKUP_LIMIT` copies there. The copy is written under a temporary name, checked
/// against the source size, then renamed, so a half-written file never looks like a backup.
fn mirror_backup(snapshot: &Path, mirror_dir: &Path) -> Result<(), String> {
    if !mirror_dir.is_dir() {
        return Err("the second backup folder is not available (is the drive connected, and is it the same one you chose?)".into());
    }
    let name = snapshot
        .file_name()
        .ok_or_else(|| "the backup has no file name".to_string())?;
    let temporary = mirror_dir.join(format!(".{}.partial", name.to_string_lossy()));
    let final_path = mirror_dir.join(name);
    let result = (|| {
        let copied = fs::copy(snapshot, &temporary)
            .map_err(|error| format!("could not copy the backup: {error}"))?;
        let expected = fs::metadata(snapshot)
            .map_err(|error| format!("could not read the backup: {error}"))?
            .len();
        if copied != expected {
            return Err("the copied backup is incomplete".to_string());
        }
        sync_file(&temporary)?;
        rename_database_file(&temporary, &final_path)
            .map_err(|error| format!("could not finish the backup copy: {error}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        return result;
    }
    prune_mirror(mirror_dir, BACKUP_LIMIT)
}

fn prune_mirror(mirror_dir: &Path, keep: usize) -> Result<(), String> {
    let mut copies = fs::read_dir(mirror_dir)
        .map_err(|error| format!("could not list the second backup folder: {error}"))?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("laundry-") && name.ends_with(".db")
        })
        .collect::<Vec<_>>();
    copies.sort_by_key(|entry| entry.file_name());
    while copies.len() > keep {
        let oldest = copies.remove(0);
        fs::remove_file(oldest.path())
            .map_err(|error| format!("could not remove an old backup copy: {error}"))?;
    }
    Ok(())
}

/// Keep the newest `keep` automatic backups. `protect` (the backup just written) is never removed,
/// even if its name sorts as old because the computer's clock moved backwards.
fn prune_backups(database_path: &Path, keep: usize, protect: Option<&Path>) -> Result<(), String> {
    let directory = backup_directory(database_path)?;
    if !directory.exists() {
        return Ok(());
    }
    let mut backups = fs::read_dir(&directory)
        .map_err(|error| format!("Could not list database backups: {error}"))?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("laundry-")
                && !name.starts_with("laundry-recovery-")
                && entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "db")
        })
        .collect::<Vec<_>>();
    backups.sort_by_key(|entry| entry.file_name());
    let expired = backups.len().saturating_sub(keep);
    for oldest in backups.into_iter().take(expired) {
        if protect == Some(oldest.path().as_path()) {
            continue;
        }
        fs::remove_file(oldest.path())
            .map_err(|error| format!("Could not remove an expired database backup: {error}"))?;
    }
    Ok(())
}

fn remove_database_files(database_path: &Path) -> Result<(), String> {
    for path in [
        database_path.to_path_buf(),
        sidecar_path(database_path, "-wal"),
        sidecar_path(database_path, "-shm"),
    ] {
        if path.exists() {
            fs::remove_file(path)
                .map_err(|error| format!("Could not remove a temporary database file: {error}"))?;
        }
    }
    Ok(())
}

/// Flush a file to disk. The handle is opened for writing (without changing the contents)
/// because on Windows `FlushFileBuffers` is refused on a read-only handle.
fn sync_file(path: &Path) -> Result<(), String> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("Could not sync database file {}: {error}", path.display()))
}

/// Windows cannot open a directory with `File::open` (access denied), and NTFS journals
/// directory metadata, so the directory sync is only meaningful on Unix filesystems.
#[cfg(windows)]
fn sync_parent_directory(path: &Path) -> Result<(), String> {
    path.parent()
        .map(|_| ())
        .ok_or_else(|| "The local database directory is unavailable.".to_string())
}

#[cfg(not(windows))]
fn sync_parent_directory(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "The local database directory is unavailable.".to_string())?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("Could not sync the local database directory: {error}"))
}

fn absolute_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|current| current.join(&path))
            .unwrap_or(path)
    }
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod storage_tests;
