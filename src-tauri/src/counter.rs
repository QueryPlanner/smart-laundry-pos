use base64::Engine;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Column, Row, SqlitePool, TypeInfo, ValueRef};
use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

use crate::storage::{DatabaseState, BACKUP_LAST_AT, BACKUP_MIRROR_DIR, BACKUP_MIRROR_STATUS};

#[derive(Debug, Clone)]
pub struct SessionActor {
    pub id: String,
    pub role: String,
}
#[derive(Default)]
pub struct CounterSession {
    actor: Mutex<Option<SessionActor>>,
}
impl CounterSession {
    pub fn lock(&self) {
        if let Ok(mut actor) = self.actor.lock() {
            *actor = None;
        }
    }
    pub fn actor(&self) -> Result<SessionActor, String> {
        self.actor
            .lock()
            .map_err(|_| "Counter session is unavailable.".to_string())?
            .clone()
            .ok_or_else(|| "Log in before using the local counter.".to_string())
    }
    pub(crate) fn set(&self, actor: SessionActor) -> Result<(), String> {
        *self
            .actor
            .lock()
            .map_err(|_| "Counter session is unavailable.".to_string())? = Some(actor);
        Ok(())
    }
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    pub full_name: String,
    pub role: String,
    pub active: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub setup_required: bool,
    pub authenticated: bool,
    pub account: Option<Account>,
    pub accounts: Vec<Account>,
    pub warning: Option<String>,
    /// A restored backup is waiting for the next start. Writes are blocked until then, and the
    /// restore brings back that backup's accounts and PINs, so the app keeps saying so.
    pub restore_pending: bool,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInput {
    pub full_name: String,
    pub pin: String,
}

fn hash_pin(pin: &str, salt: &str) -> String {
    let mut hash = Sha256::digest(format!("{salt}:{pin}").as_bytes()).to_vec();
    for round in 0..150_000u32 {
        let mut h = Sha256::new();
        h.update(&hash);
        h.update(salt.as_bytes());
        h.update(round.to_le_bytes());
        hash = h.finalize().to_vec();
    }
    hex(&hash)
}
fn legacy_hash(pin: &str, salt: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .encode(Sha256::digest(format!("{salt}:{pin}").as_bytes()))
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn validate_account(input: &AccountInput) -> Result<(), String> {
    if input.full_name.trim().is_empty() || input.full_name.trim().chars().count() > 100 {
        return Err("Enter a staff name under 100 characters.".into());
    }
    if !(4..=8).contains(&input.pin.len()) || !input.pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err("PIN must contain 4 to 8 digits.".into());
    }
    Ok(())
}
fn account(row: &sqlx::sqlite::SqliteRow) -> Result<Account, String> {
    Ok(Account {
        id: row.try_get("id").map_err(db_err)?,
        full_name: row.try_get("full_name").map_err(db_err)?,
        role: row.try_get("role").map_err(db_err)?,
        active: row.try_get::<i64, _>("active").map_err(db_err)? == 1,
    })
}
pub(crate) fn db_err(e: sqlx::Error) -> String {
    format!("Local counter database error: {e}")
}

fn join_warnings(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b),
    }
}

pub async fn bootstrap(db: &DatabaseState, session: &CounterSession) -> Result<Bootstrap, String> {
    let pool = db.writer_pool()?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM counter_accounts")
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
    let actor = session.actor().ok();
    let current = if let Some(a) = actor {
        sqlx::query("SELECT id,full_name,role,active FROM counter_accounts WHERE id=?")
            .bind(a.id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?
            .map(|r| account(&r))
            .transpose()?
    } else {
        None
    };
    let rows=sqlx::query("SELECT id,full_name,role,active FROM counter_accounts WHERE active=1 ORDER BY role,full_name").fetch_all(pool).await.map_err(db_err)?;
    let accounts = rows.iter().map(account).collect::<Result<Vec<_>, _>>()?;
    Ok(Bootstrap {
        setup_required: count == 0,
        authenticated: current.is_some(),
        account: current,
        accounts,
        warning: join_warnings(db.info().warning, db.backup_health().await),
        restore_pending: db.info().restore_pending,
    })
}
pub async fn setup_admin(
    db: &DatabaseState,
    session: &CounterSession,
    input: AccountInput,
) -> Result<Account, String> {
    validate_account(&input)?;
    let mut tx = db.begin_counter_write().await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM counter_accounts")
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
    if count > 0 {
        return Err("The local administrator is already configured.".into());
    }
    let id: String = sqlx::query_scalar("SELECT id FROM local_users ORDER BY created_at LIMIT 1")
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let salt = Uuid::new_v4().to_string();
    let pin_hash = hash_pin(&input.pin, &salt);
    let legacy_salt = base64::engine::general_purpose::STANDARD.encode(Uuid::new_v4().as_bytes());
    let old_hash = legacy_hash(&input.pin, &legacy_salt);
    let now = Utc::now().to_rfc3339();
    sqlx::query("INSERT INTO counter_accounts(id,full_name,pin_hash,pin_salt,role,active,created_at,updated_at) VALUES(?,?,?,?, 'admin',1,?,?)")
        .bind(&id).bind(input.full_name.trim()).bind(&pin_hash).bind(&salt).bind(&now).bind(&now).execute(&mut *tx).await.map_err(db_err)?;
    sqlx::query("INSERT INTO local_users(id,full_name,pin_hash,pin_salt,role,created_at,updated_at) VALUES(?,?,?,?,'admin',?,?) ON CONFLICT(id) DO UPDATE SET full_name=excluded.full_name,pin_hash=excluded.pin_hash,pin_salt=excluded.pin_salt,updated_at=excluded.updated_at")
        .bind(&id).bind(input.full_name.trim()).bind(old_hash).bind(legacy_salt).bind(&now).bind(&now).execute(&mut *tx).await.map_err(db_err)?;
    sqlx::query("INSERT INTO counter_audit(id,actor_id,action,entity_type,entity_id,details_json,created_at) VALUES(?,?, 'created','account',?,'{}',?)")
        .bind(Uuid::new_v4().to_string()).bind(&id).bind(&id).bind(&now).execute(&mut *tx).await.map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    session.set(SessionActor {
        id: id.clone(),
        role: "admin".into(),
    })?;
    Ok(Account {
        id,
        full_name: input.full_name.trim().into(),
        role: "admin".into(),
        active: true,
    })
}
pub async fn login(
    db: &DatabaseState,
    session: &CounterSession,
    user_id: String,
    pin: String,
) -> Result<Account, String> {
    if pin.len() > 8 || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Incorrect name or PIN.".into());
    }
    let pool = db.writer_pool()?;
    let row=sqlx::query("SELECT id,full_name,pin_hash,pin_salt,role,active,failed_attempts,locked_until FROM counter_accounts WHERE id=?").bind(&user_id).fetch_optional(pool).await.map_err(db_err)?.ok_or("Incorrect name or PIN.")?;
    if row.try_get::<i64, _>("active").map_err(db_err)? != 1 {
        return Err("This account is inactive.".into());
    }
    let locked: Option<String> = row.try_get("locked_until").map_err(db_err)?;
    if locked
        .as_deref()
        .is_some_and(|s| s > Utc::now().to_rfc3339().as_str())
    {
        return Err("This account is locked for a few minutes after too many wrong PINs. Wait 5 minutes and try again.".into());
    }
    let salt: String = row.try_get("pin_salt").map_err(db_err)?;
    let expected: String = row.try_get("pin_hash").map_err(db_err)?;
    let current_hash = hash_pin(&pin, &salt);
    let legacy_valid = legacy_hash(&pin, &salt) == expected;
    if current_hash != expected && !legacy_valid {
        let failed: i64 = row.try_get::<i64, _>("failed_attempts").map_err(db_err)? + 1;
        let until = if failed >= 5 {
            Some((Utc::now() + Duration::minutes(5)).to_rfc3339())
        } else {
            None
        };
        let mut tx = db.begin_counter_write().await?;
        sqlx::query("UPDATE counter_accounts SET failed_attempts=?,locked_until=? WHERE id=?")
            .bind(if until.is_some() { 0 } else { failed })
            .bind(until)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        return Err("Incorrect name or PIN.".into());
    }
    if legacy_valid {
        let upgraded_salt = Uuid::new_v4().to_string();
        let upgraded_hash = hash_pin(&pin, &upgraded_salt);
        let mut tx = db.begin_counter_write().await?;
        sqlx::query("UPDATE counter_accounts SET pin_hash=?,pin_salt=?,failed_attempts=0,locked_until=NULL,updated_at=? WHERE id=?")
            .bind(upgraded_hash).bind(upgraded_salt).bind(Utc::now().to_rfc3339()).bind(&user_id).execute(&mut *tx).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
    } else {
        let mut tx = db.begin_counter_write().await?;
        sqlx::query("UPDATE counter_accounts SET failed_attempts=0,locked_until=NULL WHERE id=?")
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
    }
    let a = Account {
        id: row.try_get("id").map_err(db_err)?,
        full_name: row.try_get("full_name").map_err(db_err)?,
        role: row.try_get("role").map_err(db_err)?,
        active: true,
    };
    session.set(SessionActor {
        id: a.id.clone(),
        role: a.role.clone(),
    })?;
    Ok(a)
}
pub async fn list_staff(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<Vec<Account>, String> {
    if session.actor()?.role != "admin" {
        return Err("Administrator access is required.".into());
    }
    let rows = sqlx::query(
        "SELECT id,full_name,role,active FROM counter_accounts ORDER BY role,full_name",
    )
    .fetch_all(db.writer_pool()?)
    .await
    .map_err(db_err)?;
    rows.iter().map(account).collect()
}
/// A legacy-table credential that no PIN can match (random, never derived from a PIN).
fn unusable_legacy_credential() -> (String, String) {
    let random = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    (
        hex(&Sha256::digest(random.as_bytes())),
        Uuid::new_v4().to_string(),
    )
}

pub async fn create_staff(
    db: &DatabaseState,
    session: &CounterSession,
    input: AccountInput,
) -> Result<Account, String> {
    let actor = session.actor()?;
    if actor.role != "admin" {
        return Err("Administrator access is required.".into());
    }
    validate_account(&input)?;
    let id = Uuid::new_v4().to_string();
    let salt = Uuid::new_v4().to_string();
    let hash = hash_pin(&input.pin, &salt);
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin_counter_write().await?;
    require_admin_in_tx(&mut tx, session, "create staff accounts").await?;
    sqlx::query("INSERT INTO counter_accounts(id,full_name,pin_hash,pin_salt,role,active,created_at,updated_at) VALUES(?,?,?,?,'staff',1,?,?)").bind(&id).bind(input.full_name.trim()).bind(hash).bind(salt).bind(&now).bind(&now).execute(&mut *tx).await.map_err(db_err)?;
    // The old order/payment tables reference local_users, so staff need a row there. It carries a
    // random value no PIN can produce, so it can never be used to sign in or to guess a PIN.
    let (unusable_hash, unusable_salt) = unusable_legacy_credential();
    sqlx::query("INSERT INTO local_users(id,full_name,pin_hash,pin_salt,role,created_at,updated_at) VALUES(?,?,?,?,'admin',?,?)").bind(&id).bind(input.full_name.trim()).bind(unusable_hash).bind(unusable_salt).bind(&now).bind(&now).execute(&mut *tx).await.map_err(db_err)?;
    audit(&mut tx, &actor.id, "staff_created", "account", &id, &now).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Account {
        id,
        full_name: input.full_name.trim().into(),
        role: "staff".into(),
        active: true,
    })
}
pub async fn update_staff(
    db: &DatabaseState,
    session: &CounterSession,
    user_id: &str,
    active: Option<bool>,
    pin: Option<&str>,
) -> Result<(), String> {
    let actor = session.actor()?;
    if actor.role != "admin" {
        return Err("Administrator access is required.".into());
    }
    if actor.id == user_id {
        return Err(
            "The current administrator cannot deactivate or reset their own account.".into(),
        );
    }
    let pool = db.writer_pool()?;
    let role: Option<String> = sqlx::query_scalar("SELECT role FROM counter_accounts WHERE id=?")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    if role.as_deref() != Some("staff") {
        return Err("Staff account not found.".into());
    }
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin_counter_write().await?;
    require_admin_in_tx(&mut tx, session, "change staff accounts").await?;
    if let Some(active) = active {
        // Turning an account back on also clears any lockout from wrong PINs.
        sqlx::query("UPDATE counter_accounts SET active=?1,failed_attempts=CASE WHEN ?1=1 THEN 0 ELSE failed_attempts END,locked_until=CASE WHEN ?1=1 THEN NULL ELSE locked_until END,updated_at=?2 WHERE id=?3")
            .bind(active as i64)
            .bind(&now)
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    if let Some(pin) = pin {
        let inp = AccountInput {
            full_name: "staff".into(),
            pin: pin.into(),
        };
        validate_account(&inp)?;
        let salt = Uuid::new_v4().to_string();
        let hash = hash_pin(pin, &salt);
        sqlx::query("UPDATE counter_accounts SET pin_hash=?,pin_salt=?,failed_attempts=0,locked_until=NULL,updated_at=? WHERE id=?").bind(hash).bind(salt).bind(&now).bind(user_id).execute(&mut *tx).await.map_err(db_err)?;
    }
    audit(
        &mut tx,
        &actor.id,
        if pin.is_some() {
            "pin_reset"
        } else {
            "staff_updated"
        },
        "account",
        user_id,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok(())
}
async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor: &str,
    action: &str,
    kind: &str,
    entity: &str,
    now: &str,
) -> Result<(), String> {
    audit_details(tx, actor, action, kind, entity, now, &serde_json::json!({})).await
}

/// Audit row that also records the values involved (old and new price, reason, amounts), so a
/// dispute can be reconstructed later without guessing.
pub(crate) async fn audit_details(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor: &str,
    action: &str,
    kind: &str,
    entity: &str,
    now: &str,
    details: &serde_json::Value,
) -> Result<(), String> {
    sqlx::query("INSERT INTO counter_audit(id,actor_id,action,entity_type,entity_id,details_json,created_at) VALUES(?,?,?,?,?,?,?)")
        .bind(Uuid::new_v4().to_string()).bind(actor).bind(action).bind(kind).bind(entity)
        .bind(details.to_string()).bind(now)
        .execute(&mut **tx).await.map_err(db_err)?;
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CustomerInput {
    pub name: String,
    pub phone: String,
    pub customer_id: Option<String>,
    /// Optional address for a customer being created, or the first address for one that has none.
    /// An existing saved address is never overwritten from the counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LineInput {
    pub garment_id: String,
    pub service_id: String,
    pub quantity: u32,
    /// A price for this bill only, in paise per piece. Any signed-in user may set it; the rate card
    /// is not changed. `None` charges the rate-card price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_price_override_minor: Option<i64>,
}
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OrderInput {
    pub customer: CustomerInput,
    pub items: Vec<LineInput>,
    /// An extra discount for this bill only, in paise, on top of any automatic discount. Any
    /// signed-in user may give one, up to what the customer owes; it is audited. `None` gives none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_discount_minor: Option<i64>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentInput {
    pub amount_minor: i64,
    pub method: String,
    pub reference: Option<String>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveInput {
    #[serde(flatten)]
    pub order: OrderInput,
    pub idempotency_key: String,
    pub payment: Option<PaymentInput>,
    pub reviewed_quote: Quote,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_preferences: Option<PrintPreferences>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrintPreferences {
    pub print_bill: bool,
    pub tags: Vec<TagChoice>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TagChoice {
    pub garment_id: String,
    pub service_id: String,
    pub tagged: bool,
}
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QuoteLine {
    pub garment_id: String,
    pub service_id: String,
    pub garment: String,
    pub service: String,
    /// Stable service key. `iron` pieces are untagged by default.
    pub service_key: String,
    pub quantity: u32,
    /// The price charged per piece: the rate-card price, or the one typed for this bill.
    pub unit_price_minor: i64,
    /// The rate-card price when the line was quoted. It differs from `unit_price_minor` on a line
    /// whose price was changed for this bill.
    pub list_price_minor: i64,
    pub line_total_minor: i64,
    pub rate_version: i64,
}
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    pub lines: Vec<QuoteLine>,
    pub subtotal_minor: i64,
    /// Automatic discount, in basis points (1/100 of a percent), resolved natively.
    pub discount_percent_bp: i64,
    /// Everything taken off the subtotal: the automatic discount plus the extra one below.
    pub discount_minor: i64,
    /// The part of `discount_minor` given by hand for this bill.
    #[serde(default)]
    pub manual_discount_minor: i64,
    pub total_minor: i64,
    pub piece_count: u32,
    pub promised_at: String,
    pub catalogue_version: String,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Piece {
    pub id: String,
    pub item_id: String,
    pub short_id: String,
    pub garment_id: String,
    pub garment: String,
    pub service: String,
    pub position: u32,
    pub total: u32,
    pub tagged: bool,
    pub matched: bool,
    pub packing_matched: bool,
    pub collection_matched: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrintJob {
    pub id: String,
    pub kind: String,
    pub state: String,
    pub printer_id: Option<String>,
    pub os_job_id: Option<String>,
    pub last_error: Option<String>,
    pub order_id: String,
    pub order_number: String,
}
/// One payment on an order. Voided payments stay in the list so the history shows every money movement.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRow {
    pub id: String,
    pub at: String,
    pub method: String,
    pub amount_minor: i64,
    pub reference: Option<String>,
    /// `advance` when taken at receipt, `settlement` when taken later.
    pub kind: String,
    pub voided: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedOrder {
    pub order_id: String,
    pub order_number: String,
    pub customer_name: String,
    pub customer_phone: String,
    pub received_at: String,
    pub promised_at: String,
    pub status: String,
    pub payment_status: String,
    /// When the order was handed over, or None while it has not been collected.
    pub collected_at: Option<String>,
    pub total_minor: i64,
    pub subtotal_minor: i64,
    /// Everything taken off the subtotal, automatic and by hand.
    pub discount_minor: i64,
    /// The part of the discount given by hand, which an admin can change when editing the bill.
    pub manual_discount_minor: i64,
    pub paid_minor: i64,
    pub balance_minor: i64,
    /// Money to hand back on a cancelled order (its voided payments). 0 for every other order.
    pub refund_due_minor: i64,
    pub payments: Vec<PaymentRow>,
    /// The bill lines, each with how many of its pieces the customer has taken so far.
    pub lines: Vec<OrderLine>,
    pub pieces: Vec<Piece>,
    pub print_jobs: Vec<PrintJob>,
}
/// One line of a saved bill, as the order page shows it and hands it over.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderLine {
    pub item_id: String,
    pub garment_id: String,
    pub service_id: String,
    pub garment: String,
    pub service: String,
    pub quantity: i64,
    pub unit_price_minor: i64,
    pub line_total_minor: i64,
    /// Pieces made for this line (one per garment).
    pub piece_count: i64,
    /// Pieces of this line already handed to the customer.
    pub handed_over_count: i64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalogue {
    pub garments: Vec<serde_json::Value>,
    pub services: Vec<serde_json::Value>,
    pub rates: Vec<serde_json::Value>,
}

/// `%text%` for a LIKE ... ESCAPE '\\' query, with the operator's own wildcards matched literally.
pub(crate) fn like_contains(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// Any logged-in account. The caller still validates its own input.
pub(crate) fn require_actor(session: &CounterSession) -> Result<SessionActor, String> {
    session.actor()
}

/// Admin check for writes: the session says admin AND the database still says an active admin,
/// read inside the write transaction (one writer connection), so a role change or deactivation
/// cannot slip in between the check and the write.
pub(crate) async fn require_admin_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session: &CounterSession,
    what: &str,
) -> Result<SessionActor, String> {
    let actor = require_admin(session, what)?;
    require_active_admin_in_tx(tx, &actor.id).await?;
    Ok(actor)
}

async fn require_active_admin_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
) -> Result<(), String> {
    let admin: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM counter_accounts WHERE id=? AND role='admin' AND active=1",
    )
    .bind(actor_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    if admin != 1 {
        return Err("The administrator session is no longer valid.".into());
    }
    Ok(())
}

fn actor(session: &CounterSession) -> Result<SessionActor, String> {
    session.actor()
}
fn due_time(instant: chrono::DateTime<Utc>) -> String {
    let shop = instant + Duration::minutes(330);
    let local = shop.date_naive() + Duration::days(2);
    let utc = local.and_hms_opt(11, 30, 0).unwrap().and_utc();
    utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn ist_time(instant: chrono::DateTime<Utc>) -> String {
    (instant + Duration::minutes(330))
        .format("%d %b %Y %I:%M %p")
        .to_string()
}
pub async fn catalogue(db: &DatabaseState, session: &CounterSession) -> Result<Catalogue, String> {
    let _ = actor(session)?;
    let p = db.writer_pool()?;
    let g=sqlx::query("SELECT id,garment_key AS key,name_en AS nameEn,name_mr AS nameMr,category,image_key AS imageKey,billing_unit AS billingUnit,active FROM garments ORDER BY sort_order").fetch_all(p).await.map_err(db_err)?;
    let sv = sqlx::query(
        "SELECT id,service_key AS key,name,active FROM service_methods ORDER BY sort_order,name",
    )
    .fetch_all(p)
    .await
    .map_err(db_err)?;
    let r=sqlx::query("SELECT garment_id AS garmentId,service_id AS serviceId,price_minor AS priceMinor,configured,available,version FROM garment_service_rates ORDER BY garment_id,service_id").fetch_all(p).await.map_err(db_err)?;
    Ok(Catalogue {
        garments: g.iter().map(row_value).collect(),
        services: sv.iter().map(row_value).collect(),
        rates: r.iter().map(row_value).collect(),
    })
}
pub(crate) fn row_value(row: &sqlx::sqlite::SqliteRow) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for c in row.columns() {
        let k = c.name();
        let v = match row.try_get_raw(k) {
            Ok(raw) if raw.is_null() => serde_json::Value::Null,
            _ => match c.type_info().name() {
                "TEXT" | "VARCHAR" => row
                    .try_get::<String, _>(k)
                    .map(serde_json::Value::String)
                    .unwrap_or_default(),
                _ => row
                    .try_get::<i64, _>(k)
                    .map(serde_json::Value::from)
                    .unwrap_or_default(),
            },
        };
        m.insert(k.into(), v);
    }
    serde_json::Value::Object(m)
}
/// ASCII value of a decimal digit written in any of the scripts used in India (and the Arabic-Indic
/// and full-width forms), so "९८७६५४३२१०" and "9876543210" are the same phone number.
pub(crate) fn digit_value(c: char) -> Option<u32> {
    if c.is_ascii_digit() {
        return c.to_digit(10);
    }
    const ZERO_CODE_POINTS: [u32; 12] = [
        0x0660, 0x06F0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6, 0x0D66,
        0xFF10,
    ];
    ZERO_CODE_POINTS
        .iter()
        .find_map(|zero| (c as u32).checked_sub(*zero).filter(|offset| *offset < 10))
}

/// Canonical 10-digit mobile number: digits from any script, spaces, dashes, dots, brackets and a
/// leading +91, 91 or 0 are accepted and removed. Anything else is refused, so the same customer
/// is always found whatever way the number was typed.
pub(crate) fn normalize_phone(raw: &str) -> Result<String, String> {
    let mut digits = String::new();
    for c in raw.trim().chars() {
        if let Some(value) = digit_value(c) {
            digits.push(char::from_digit(value, 10).expect("a decimal digit"));
        } else if !matches!(c, ' ' | '-' | '.' | '(' | ')' | '+' | '\u{a0}') {
            return Err(
                "The phone number may only contain digits, spaces and a leading +91.".into(),
            );
        }
    }
    let digits = strip_country_prefix(digits);
    if digits.len() != 10 {
        return Err("Enter a 10-digit mobile number.".into());
    }
    Ok(digits)
}

/// Drop a leading 91 (country code) or 0 (trunk prefix) from a complete-looking number, so a
/// search typed as "+91 98765 43210" matches the stored 10 digits.
pub(crate) fn strip_country_prefix(mut digits: String) -> String {
    if digits.len() == 12 && digits.starts_with("91") {
        digits.drain(..2);
    } else if digits.len() == 11 && digits.starts_with('0') {
        digits.drain(..1);
    }
    digits
}

/// A customer name compared without caring about case or extra spaces.
pub(crate) fn name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Existing customer for an order: the one explicitly selected, else the oldest customer with this
/// phone AND this name. Matching on the phone alone would give one person on a shared phone number
/// another person's discount and history. Older records may hold the number as typed, so both the
/// canonical and the raw form are looked up.
async fn resolve_customer_id(
    conn: &mut sqlx::SqliteConnection,
    customer: &CustomerInput,
) -> Result<Option<String>, String> {
    if let Some(id) = customer.customer_id.as_deref() {
        // A selection only stands while the typed name and mobile still describe that customer.
        // Editing either one at the counter must not charge another person's discount or history.
        let row = sqlx::query("SELECT name,phone FROM customers WHERE id=?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
        if let Some(row) = row {
            let stored_name: String = row.try_get("name").map_err(db_err)?;
            let stored_phone: String = row.try_get("phone").map_err(db_err)?;
            if name_key(&stored_name) == name_key(&customer.name)
                && normalize_phone(&stored_phone)? == normalize_phone(&customer.phone)?
            {
                return Ok(Some(id.to_string()));
            }
        }
    }
    let phone = normalize_phone(&customer.phone)?;
    let wanted = name_key(&customer.name);
    let rows =
        sqlx::query("SELECT id,name FROM customers WHERE phone IN (?,?) ORDER BY created_at")
            .bind(&phone)
            .bind(customer.phone.trim())
            .fetch_all(&mut *conn)
            .await
            .map_err(db_err)?;
    for row in rows {
        let name: String = row.try_get("name").map_err(db_err)?;
        if name_key(&name) == wanted {
            return row.try_get("id").map(Some).map_err(db_err);
        }
    }
    Ok(None)
}

/// Automatic discount for this customer in basis points. An active customer rule wins over the
/// active shop-wide rule; with neither the discount is zero. Staff can never supply a value.
async fn resolve_discount(
    conn: &mut sqlx::SqliteConnection,
    customer: &CustomerInput,
) -> Result<i64, String> {
    if let Some(id) = resolve_customer_id(&mut *conn, customer).await? {
        let own: Option<i64> = sqlx::query_scalar(
            "SELECT percent_bp FROM counter_discounts WHERE scope='customer' AND customer_id=? AND active=1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
        if let Some(bp) = own {
            return Ok(bp);
        }
    }
    let shop: Option<i64> = sqlx::query_scalar(
        "SELECT percent_bp FROM counter_discounts WHERE scope='all' AND active=1",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(shop.unwrap_or(0))
}

/// The `orders.discount_value` of a new order: the percentage for an automatic discount, or the
/// rupees taken off when part of it was given by hand (the order is then stored as a fixed discount).
fn order_discount_value(quote: &Quote) -> f64 {
    if quote.manual_discount_minor > 0 {
        quote.discount_minor as f64 / 100.0
    } else {
        quote.discount_percent_bp as f64 / 100.0
    }
}

/// Round-half-up percentage of a paise amount, so the same order always yields the same paise.
fn discount_amount(subtotal_minor: i64, percent_bp: i64) -> Result<i64, String> {
    if !(0..=10_000).contains(&percent_bp) || subtotal_minor < 0 {
        return Err("The discount is outside the allowed range.".into());
    }
    let scaled = i128::from(subtotal_minor) * i128::from(percent_bp) + 5_000;
    i64::try_from(scaled / 10_000).map_err(|_| "Order amount is too large.".to_string())
}

const MAX_ORDER_LINES: usize = 100;
/// ₹10,00,000 in paise: far above any real laundry order, so a typing slip cannot be charged.
const MAX_ORDER_TOTAL_MINOR: i64 = 100_000_000;
/// Highest price one garment/service may be given (₹10,000).
const MAX_RATE_MINOR: i64 = 1_000_000;

pub async fn quote(
    db: &DatabaseState,
    session: &CounterSession,
    input: &OrderInput,
) -> Result<Quote, String> {
    let _ = actor(session)?;
    let pool = db.writer_pool()?;
    quote_at(pool, input, Utc::now()).await
}
async fn quote_at(
    pool: &SqlitePool,
    input: &OrderInput,
    now: chrono::DateTime<Utc>,
) -> Result<Quote, String> {
    if input.items.is_empty() {
        return Err("Add at least one garment.".into());
    }
    // The same rule as the Customers screen, so a counter draft cannot carry a longer address.
    crate::office::optional_text(input.customer.address.as_deref(), "Address", 300)?;
    if input.customer.name.trim().is_empty() {
        return Err("Enter the customer name.".into());
    }
    normalize_phone(&input.customer.phone)?;
    if input.items.len() > MAX_ORDER_LINES {
        return Err(format!(
            "An order can have at most {MAX_ORDER_LINES} different lines."
        ));
    }
    let mut lines = Vec::new();
    let mut count = 0u32;
    let mut total = 0i64;
    for item in &input.items {
        if item.quantity == 0 || item.quantity > 200 {
            return Err("Garment quantities must be whole numbers from 1 to 200.".into());
        }
        let row=sqlx::query("SELECT g.name_en,s.name,r.price_minor,r.configured,r.available,r.version,g.garment_key,s.service_key FROM garment_service_rates r JOIN garments g ON g.id=r.garment_id JOIN service_methods s ON s.id=r.service_id WHERE g.id=? AND s.id=? AND g.active=1 AND s.active=1")
     .bind(&item.garment_id).bind(&item.service_id).fetch_optional(pool).await.map_err(db_err)?.ok_or("This garment and service combination is unavailable.")?;
        if row.try_get::<i64, _>("available").map_err(db_err)? != 1 {
            return Err("This garment and service combination is unavailable.".into());
        }
        if row.try_get::<i64, _>("configured").map_err(db_err)? != 1 {
            return Err("A rate has not been configured for this garment and service.".into());
        }
        let g: String = row.try_get("name_en").map_err(db_err)?;
        let s: String = row.try_get("name").map_err(db_err)?;
        let rate: i64 = row
            .try_get::<Option<i64>, _>("price_minor")
            .map_err(db_err)?
            .ok_or("A rate has not been configured for this garment and service.")?;
        let list_price = rate;
        let rate = match item.unit_price_override_minor {
            None => rate,
            Some(price) if (0..=MAX_RATE_MINOR).contains(&price) => price,
            Some(_) => return Err("Enter a price between 0 and 10,000 rupees.".into()),
        };
        let line = rate
            .checked_mul(item.quantity as i64)
            .ok_or("Order amount is too large.")?;
        total = total
            .checked_add(line)
            .ok_or("Order amount is too large.")?;
        count = count.checked_add(item.quantity).ok_or("Too many pieces.")?;
        if count as usize > crate::printing::MAX_TAGS_PER_DOCUMENT {
            return Err(format!(
                "An order can have at most {} pieces; split it into two orders.",
                crate::printing::MAX_TAGS_PER_DOCUMENT
            ));
        }
        if total > MAX_ORDER_TOTAL_MINOR {
            return Err("This order's total is unusually large; check the quantities.".into());
        }
        lines.push(QuoteLine {
            garment_id: item.garment_id.clone(),
            service_id: item.service_id.clone(),
            garment: g,
            service: s,
            service_key: row.try_get("service_key").map_err(db_err)?,
            quantity: item.quantity,
            unit_price_minor: rate,
            list_price_minor: list_price,
            line_total_minor: line,
            rate_version: row.try_get("version").map_err(db_err)?,
        });
    }
    let percent_bp = {
        let mut conn = pool.acquire().await.map_err(db_err)?;
        resolve_discount(&mut conn, &input.customer).await?
    };
    let automatic = discount_amount(total, percent_bp)?;
    let manual = input.manual_discount_minor.unwrap_or(0);
    if manual < 0 {
        return Err("The discount cannot be less than zero.".into());
    }
    if manual > total - automatic {
        return Err("The extra discount cannot be more than the customer owes.".into());
    }
    let discount = automatic + manual;
    Ok(Quote {
        lines,
        subtotal_minor: total,
        discount_percent_bp: percent_bp,
        discount_minor: discount,
        manual_discount_minor: manual,
        total_minor: total - discount,
        piece_count: count,
        promised_at: due_time(now),
        catalogue_version: "2".into(),
    })
}
/// Writes one rate. An empty price (`None`) makes the pair unsellable; `available` false keeps the
/// price but hides it. Shoes are never ironed.
async fn set_rate_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    garment: &str,
    service: &str,
    price: Option<i64>,
    available: bool,
    now: &str,
) -> Result<(), String> {
    if price.is_some_and(|x| x < 0) {
        return Err("Rates cannot be negative.".into());
    }
    if price.is_some_and(|x| x > MAX_RATE_MINOR) {
        return Err("A rate cannot be more than ₹10,000. Check the amount.".into());
    }
    let before = sqlx::query("SELECT r.price_minor,r.available,r.version,g.garment_key,s.service_key FROM garment_service_rates r JOIN garments g ON g.id=r.garment_id JOIN service_methods s ON s.id=r.service_id WHERE r.garment_id=? AND r.service_id=?")
        .bind(garment).bind(service).fetch_optional(&mut **tx).await.map_err(db_err)?
        .ok_or("Garment or service not found.")?;
    let garment_key: String = before.try_get("garment_key").map_err(db_err)?;
    let service_key: String = before.try_get("service_key").map_err(db_err)?;
    if available && garment_key == "shoes" && matches!(service_key.as_str(), "iron" | "wash_iron") {
        return Err("Ironing services are unavailable for shoes.".into());
    }
    sqlx::query("UPDATE garment_service_rates SET price_minor=?,configured=?,available=?,version=version+1,updated_at=?,updated_by=? WHERE garment_id=? AND service_id=?")
        .bind(price).bind(price.is_some() as i64).bind(available as i64).bind(now).bind(actor_id).bind(garment).bind(service).execute(&mut **tx).await.map_err(db_err)?;
    audit_details(
        tx,
        actor_id,
        "rate_changed",
        "rate",
        &format!("{garment}|{service}"),
        now,
        &serde_json::json!({
            "oldPriceMinor": before.try_get::<Option<i64>, _>("price_minor").map_err(db_err)?,
            "oldAvailable": before.try_get::<i64, _>("available").map_err(db_err)? == 1,
            "oldVersion": before.try_get::<i64, _>("version").map_err(db_err)?,
            "newPriceMinor": price,
            "newAvailable": available,
        }),
    )
    .await
}

#[cfg(test)]
pub async fn set_rate(
    db: &DatabaseState,
    session: &CounterSession,
    garment: &str,
    service: &str,
    price: Option<i64>,
    available: bool,
) -> Result<(), String> {
    require_admin(session, "change rates")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "change rates").await?;
    let now = Utc::now().to_rfc3339();
    set_rate_in_tx(&mut tx, &actor.id, garment, service, price, available, &now).await?;
    tx.commit().await.map_err(db_err)
}

/// Longest name an administrator may give a garment on the rate card.
const MAX_GARMENT_NAME_CHARS: usize = 40;
/// Longest name an administrator may give a service.
const MAX_SERVICE_NAME_CHARS: usize = 30;

/// A name with its spaces tidied, refused when empty or longer than `max` characters.
fn clean_name(name: &str, what: &str, max: usize) -> Result<String, String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() || name.chars().count() > max {
        return Err(format!("Give the {what} a name of 1 to {max} characters."));
    }
    Ok(name)
}

/// A picture name: the file `public/garments/<key>-transparent.png`. Kept plain so it can only ever
/// name a file in that folder.
fn is_picture_key(key: &str) -> bool {
    (1..=40).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The stored picture for a garment: the chosen key, or the garment's own id for "no picture" (no
/// file has that name, so the counter shows the first letter).
fn picture_for(picture: Option<&str>, garment_id: &str) -> Result<String, String> {
    match picture {
        Some(key) if !key.is_empty() => {
            if !is_picture_key(key) {
                return Err("Choose one of the pictures shown.".into());
            }
            Ok(key.to_string())
        }
        _ => Ok(garment_id.to_string()),
    }
}

/// Adds a garment that is not on the rate card (for example a leather jacket), with one unset,
/// unavailable rate for every service. A removed garment with the same name comes back instead,
/// with its old prices. Returns the garment's id.
async fn add_garment_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    name: &str,
    picture: Option<&str>,
    now: &str,
) -> Result<String, String> {
    let name = clean_name(name, "garment", MAX_GARMENT_NAME_CHARS)?;
    let existing = sqlx::query("SELECT id,active FROM garments WHERE LOWER(name_en)=LOWER(?)")
        .bind(&name)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
    let id = if let Some(row) = existing {
        if row.try_get::<i64, _>("active").map_err(db_err)? == 1 {
            return Err(format!("A garment called {name} already exists."));
        }
        let id: String = row.try_get("id").map_err(db_err)?;
        sqlx::query("UPDATE garments SET active=1 WHERE id=?")
            .bind(&id)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
        if picture.is_some() {
            sqlx::query("UPDATE garments SET image_key=? WHERE id=?")
                .bind(picture_for(picture, &id)?)
                .bind(&id)
                .execute(&mut **tx)
                .await
                .map_err(db_err)?;
        }
        id
    } else {
        let id = format!("g-custom-{}", Uuid::new_v4());
        let image = picture_for(picture, &id)?;
        sqlx::query("INSERT INTO garments(id,garment_key,name_en,name_mr,category,image_key,billing_unit,sort_order) VALUES(?1,?1,?2,'','custom',?3,'piece',(SELECT COALESCE(MAX(sort_order),0)+1 FROM garments))")
            .bind(&id).bind(&name).bind(&image).execute(&mut **tx).await.map_err(db_err)?;
        sqlx::query("INSERT INTO garment_service_rates(garment_id,service_id,price_minor,configured,available,version,updated_at,updated_by) SELECT ?1,id,NULL,0,0,1,?2,?3 FROM service_methods")
            .bind(&id).bind(now).bind(actor_id).execute(&mut **tx).await.map_err(db_err)?;
        id
    };
    audit_details(
        tx,
        actor_id,
        "garment_added",
        "garment",
        &id,
        now,
        &serde_json::json!({ "name": name, "picture": picture }),
    )
    .await?;
    Ok(id)
}

#[cfg(test)]
pub async fn add_garment(
    db: &DatabaseState,
    session: &CounterSession,
    name: &str,
    picture: Option<&str>,
) -> Result<(), String> {
    require_admin(session, "add a garment")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "add a garment").await?;
    let now = Utc::now().to_rfc3339();
    add_garment_in_tx(&mut tx, &actor.id, name, picture, &now).await?;
    tx.commit().await.map_err(db_err)
}

/// Adds a service (for example "Steam press") as a new section of the counter. Every garment gets an
/// unset, unavailable rate for it, so it shows only on the garments the administrator prices. A
/// removed service with the same name comes back instead, with its old prices. Returns its id.
async fn add_service_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    name: &str,
    now: &str,
) -> Result<String, String> {
    let name = clean_name(name, "service", MAX_SERVICE_NAME_CHARS)?;
    let existing = sqlx::query("SELECT id,active FROM service_methods WHERE LOWER(name)=LOWER(?)")
        .bind(&name)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
    let id = if let Some(row) = existing {
        if row.try_get::<i64, _>("active").map_err(db_err)? == 1 {
            return Err(format!("A service called {name} already exists."));
        }
        let id: String = row.try_get("id").map_err(db_err)?;
        sqlx::query("UPDATE service_methods SET active=1 WHERE id=?")
            .bind(&id)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
        id
    } else {
        let suffix = Uuid::new_v4().simple().to_string();
        let id = format!("svc-custom-{suffix}");
        sqlx::query("INSERT INTO service_methods(id,service_key,name,active,sort_order) VALUES(?1,?2,?3,1,(SELECT COALESCE(MAX(sort_order),0)+1 FROM service_methods))")
            .bind(&id).bind(format!("custom_{suffix}")).bind(&name).execute(&mut **tx).await.map_err(db_err)?;
        // Order lines still point at the older services table, so the service is listed there too.
        sqlx::query("INSERT INTO services(id,name,category,price_per_piece,price_per_kg,created_at,updated_at,origin_device_id) VALUES(?1,?2,'laundry',NULL,NULL,?3,?3,'counter')")
            .bind(&id).bind(&name).bind(now).execute(&mut **tx).await.map_err(db_err)?;
        sqlx::query("INSERT INTO garment_service_rates(garment_id,service_id,price_minor,configured,available,version,updated_at,updated_by) SELECT id,?1,NULL,0,0,1,?2,?3 FROM garments")
            .bind(&id).bind(now).bind(actor_id).execute(&mut **tx).await.map_err(db_err)?;
        id
    };
    audit_details(
        tx,
        actor_id,
        "service_added",
        "service",
        &id,
        now,
        &serde_json::json!({ "name": name }),
    )
    .await?;
    Ok(id)
}

#[cfg(test)]
pub async fn add_service(
    db: &DatabaseState,
    session: &CounterSession,
    name: &str,
) -> Result<(), String> {
    require_admin(session, "add a service")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "add a service").await?;
    let now = Utc::now().to_rfc3339();
    add_service_in_tx(&mut tx, &actor.id, name, &now).await?;
    tx.commit().await.map_err(db_err)
}

/// The table of a rate card row: a garment or a service.
#[derive(Clone, Copy)]
enum RateCardRow {
    Garment,
    Service,
}

impl RateCardRow {
    fn word(self) -> &'static str {
        match self {
            Self::Garment => "garment",
            Self::Service => "service",
        }
    }
}

/// Renames a garment or a service. Past bills keep the name they were printed with, because order
/// lines store their own copy. A renamed garment loses its Marathi name, which would no longer match.
async fn rename_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    row: RateCardRow,
    id: &str,
    name: &str,
    now: &str,
) -> Result<(), String> {
    let (max, current_sql, taken_sql) = match row {
        RateCardRow::Garment => (
            MAX_GARMENT_NAME_CHARS,
            "SELECT name_en FROM garments WHERE id=?",
            "SELECT COUNT(*) FROM garments WHERE LOWER(name_en)=LOWER(?) AND id<>?",
        ),
        RateCardRow::Service => (
            MAX_SERVICE_NAME_CHARS,
            "SELECT name FROM service_methods WHERE id=?",
            "SELECT COUNT(*) FROM service_methods WHERE LOWER(name)=LOWER(?) AND id<>?",
        ),
    };
    let name = clean_name(name, row.word(), max)?;
    let old: String = sqlx::query_scalar(current_sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("The {} was not found.", row.word()))?;
    if old == name {
        return Ok(());
    }
    let taken: i64 = sqlx::query_scalar(taken_sql)
        .bind(&name)
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_err)?;
    if taken > 0 {
        return Err(format!("A {} called {name} already exists.", row.word()));
    }
    let updates: &[&str] = match row {
        RateCardRow::Garment => &["UPDATE garments SET name_en=?,name_mr='' WHERE id=?"],
        // The older services table carries the same id for the order lines that point at it.
        RateCardRow::Service => &[
            "UPDATE service_methods SET name=? WHERE id=?",
            "UPDATE services SET name=? WHERE id=?",
        ],
    };
    for sql in updates {
        sqlx::query(sql)
            .bind(&name)
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
    }
    audit_details(
        tx,
        actor_id,
        &format!("{}_renamed", row.word()),
        row.word(),
        id,
        now,
        &serde_json::json!({ "oldName": old, "newName": name }),
    )
    .await
}

/// Changes the picture of a garment ("" for no picture).
async fn set_picture_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    id: &str,
    picture: &str,
    now: &str,
) -> Result<(), String> {
    let image = picture_for(Some(picture), id)?;
    let changed = sqlx::query("UPDATE garments SET image_key=? WHERE id=?")
        .bind(&image)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    if changed.rows_affected() != 1 {
        return Err("The garment was not found.".into());
    }
    audit_details(
        tx,
        actor_id,
        "garment_picture_changed",
        "garment",
        id,
        now,
        &serde_json::json!({ "picture": picture }),
    )
    .await
}

/// Removes a garment or a service from the counter (`active` false) or brings it back. Nothing is
/// deleted: past orders keep it and its prices stay for when it is added again.
async fn set_active_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    row: RateCardRow,
    id: &str,
    active: bool,
    now: &str,
) -> Result<(), String> {
    let (select, update) = match row {
        RateCardRow::Garment => (
            "SELECT name_en FROM garments WHERE id=?",
            "UPDATE garments SET active=? WHERE id=?",
        ),
        RateCardRow::Service => (
            "SELECT name FROM service_methods WHERE id=?",
            "UPDATE service_methods SET active=? WHERE id=?",
        ),
    };
    let name: String = sqlx::query_scalar(select)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("The {} was not found.", row.word()))?;
    sqlx::query(update)
        .bind(active as i64)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    let action = format!(
        "{}_{}",
        row.word(),
        if active { "restored" } else { "removed" }
    );
    audit_details(
        tx,
        actor_id,
        &action,
        row.word(),
        id,
        now,
        &serde_json::json!({ "name": name }),
    )
    .await
}

/// The counter needs at least one garment and one service to sell anything.
async fn keep_something_to_sell(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), String> {
    for (sql, what) in [
        (
            "SELECT COUNT(*) FROM service_methods WHERE active=1",
            "service",
        ),
        ("SELECT COUNT(*) FROM garments WHERE active=1", "garment"),
    ] {
        let left: i64 = sqlx::query_scalar(sql)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_err)?;
        if left == 0 {
            return Err(format!("Keep at least one {what}."));
        }
    }
    Ok(())
}

#[cfg(test)]
pub async fn set_service_active(
    db: &DatabaseState,
    session: &CounterSession,
    service_id: &str,
    active: bool,
) -> Result<(), String> {
    require_admin(session, "change the services")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "change the services").await?;
    let now = Utc::now().to_rfc3339();
    set_active_in_tx(
        &mut tx,
        &actor.id,
        RateCardRow::Service,
        service_id,
        active,
        &now,
    )
    .await?;
    keep_something_to_sell(&mut tx).await?;
    tx.commit().await.map_err(db_err)
}

/// A garment or service already on the rate card, as the administrator changed it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateCardRowEdit {
    pub id: String,
    /// A new name, or none to keep it.
    #[serde(default)]
    pub name: Option<String>,
    /// Garments only: a new picture key, "" for no picture, or none to keep it.
    #[serde(default)]
    pub picture: Option<String>,
    #[serde(default)]
    pub removed: bool,
}

/// A garment or service added on the rate card. Prices for it name it by `ref` until it has an id.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateCardNewRow {
    #[serde(rename = "ref")]
    pub reference: String,
    pub name: String,
    /// Garments only: the picture key, or none for no picture.
    #[serde(default)]
    pub picture: Option<String>,
}

/// One price on the rate card. No price means the garment is not sold for that service.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateCardPrice {
    pub garment_id: String,
    pub service_id: String,
    pub price_minor: Option<i64>,
}

/// Everything the administrator changed on the rate card, saved together with one button.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RateCardChanges {
    #[serde(default)]
    pub garments: Vec<RateCardRowEdit>,
    #[serde(default)]
    pub services: Vec<RateCardRowEdit>,
    #[serde(default)]
    pub new_garments: Vec<RateCardNewRow>,
    #[serde(default)]
    pub new_services: Vec<RateCardNewRow>,
    #[serde(default)]
    pub prices: Vec<RateCardPrice>,
}

/// More changes than one rate card could hold (about 100 garments times 10 services).
const MAX_RATE_CARD_CHANGES: usize = 2_000;

/// Saves every change to the rate card in one transaction: renamed, re-pictured, removed and added
/// garments and services, then the prices. Either all of it is saved or none of it. A price names a
/// garment or service added in the same save by its `ref`. Returns the catalogue as it now is.
pub async fn save_rate_card(
    db: &DatabaseState,
    session: &CounterSession,
    changes: &RateCardChanges,
) -> Result<Catalogue, String> {
    require_admin(session, "change the rate card")?;
    let total = changes.garments.len()
        + changes.services.len()
        + changes.new_garments.len()
        + changes.new_services.len()
        + changes.prices.len();
    if total > MAX_RATE_CARD_CHANGES {
        return Err("Too many changes at once. Save in parts.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "change the rate card").await?;
    let now = Utc::now().to_rfc3339();
    for (row, edits) in [
        (RateCardRow::Service, &changes.services),
        (RateCardRow::Garment, &changes.garments),
    ] {
        for edit in edits {
            if edit.removed {
                set_active_in_tx(&mut tx, &actor.id, row, &edit.id, false, &now).await?;
                continue;
            }
            if let Some(name) = &edit.name {
                rename_in_tx(&mut tx, &actor.id, row, &edit.id, name, &now).await?;
            }
            if let (RateCardRow::Garment, Some(picture)) = (row, &edit.picture) {
                set_picture_in_tx(&mut tx, &actor.id, &edit.id, picture, &now).await?;
            }
        }
    }
    let mut ids = std::collections::HashMap::new();
    for new in &changes.new_services {
        let id = add_service_in_tx(&mut tx, &actor.id, &new.name, &now).await?;
        ids.insert(new.reference.as_str(), id);
    }
    for new in &changes.new_garments {
        let id =
            add_garment_in_tx(&mut tx, &actor.id, &new.name, new.picture.as_deref(), &now).await?;
        ids.insert(new.reference.as_str(), id);
    }
    for price in &changes.prices {
        let garment = ids
            .get(price.garment_id.as_str())
            .map_or(price.garment_id.as_str(), String::as_str);
        let service = ids
            .get(price.service_id.as_str())
            .map_or(price.service_id.as_str(), String::as_str);
        set_rate_in_tx(
            &mut tx,
            &actor.id,
            garment,
            service,
            price.price_minor,
            price.price_minor.is_some(),
            &now,
        )
        .await?;
    }
    keep_something_to_sell(&mut tx).await?;
    tx.commit().await.map_err(db_err)?;
    catalogue(db, session).await
}

/// Moves an order to the trash. Nothing is deleted: the order, its payments and its audit trail stay
/// in the database, but lists, the dashboard, sales and customer totals no longer count it.
pub async fn trash_order(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
) -> Result<(), String> {
    require_admin(session, "move an order to the trash")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "move an order to the trash").await?;
    let state: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT trashed_at,status FROM orders WHERE id=?")
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
    let (trashed_at, status) = state.ok_or("Order not found.".to_string())?;
    if trashed_at.is_some() {
        return Err("This order is already in the trash.".into());
    }
    let now = Utc::now().to_rfc3339();
    sqlx::query("UPDATE orders SET trashed_at=?,trashed_by=?,updated_at=? WHERE id=?")
        .bind(&now)
        .bind(&actor.id)
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    audit_details(
        &mut tx,
        &actor.id,
        "order_trashed",
        "order",
        order_id,
        &now,
        &serde_json::json!({ "status": status }),
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

/// An order that staff marked for the trash and an administrator has not yet decided on.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashRequest {
    pub order_id: String,
    pub order_number: String,
    pub customer_name: String,
    pub total_minor: i64,
    pub reason: String,
    pub requested_at: String,
    pub requested_by: String,
}

const MAX_TRASH_REASON_CHARS: usize = 200;

/// Any signed-in user can mark an order for the trash, for example a bill added by mistake. This
/// changes no money: the order keeps counting in sales until an administrator moves it to the trash.
pub async fn request_order_trash(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    reason: &str,
) -> Result<(), String> {
    let actor = actor(session)?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("Say why this bill should be trashed.".into());
    }
    if reason.chars().count() > MAX_TRASH_REASON_CHARS {
        return Err(format!(
            "Keep the reason within {MAX_TRASH_REASON_CHARS} characters."
        ));
    }
    let mut tx = db.begin_counter_write().await?;
    let active: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM counter_accounts WHERE id=? AND active=1")
            .bind(&actor.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
    if active != 1 {
        return Err("Your session is no longer valid. Sign in again.".into());
    }
    let state: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT trashed_at,trash_requested_at FROM orders WHERE id=?")
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
    let (trashed_at, requested_at) = state.ok_or("Order not found.".to_string())?;
    if trashed_at.is_some() {
        return Err("This order is already in the trash.".into());
    }
    if requested_at.is_some() {
        return Err("This order is already marked for the trash. The owner will review it.".into());
    }
    let now = Utc::now().to_rfc3339();
    sqlx::query("UPDATE orders SET trash_requested_at=?,trash_requested_by=?,trash_request_reason=?,updated_at=? WHERE id=?")
        .bind(&now)
        .bind(&actor.id)
        .bind(reason)
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    audit_details(
        &mut tx,
        &actor.id,
        "order_trash_requested",
        "order",
        order_id,
        &now,
        &serde_json::json!({ "reason": reason }),
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

/// Pending trash requests, oldest first. Administrators only: they are the ones who decide.
pub async fn list_trash_requests(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<Vec<TrashRequest>, String> {
    require_admin(session, "review trash requests")?;
    let rows = sqlx::query(
        "SELECT o.id,o.order_number,o.customer_name,CAST(ROUND(o.total_amount*100) AS INTEGER) AS total_minor,\
o.trash_request_reason AS reason,o.trash_requested_at AS requested_at,COALESCE(a.full_name,'') AS requested_by \
FROM orders o LEFT JOIN counter_accounts a ON a.id=o.trash_requested_by \
WHERE o.trashed_at IS NULL AND o.trash_requested_at IS NOT NULL ORDER BY o.trash_requested_at,o.id",
    )
    .fetch_all(db.writer_pool()?)
    .await
    .map_err(db_err)?;
    rows.iter()
        .map(|row| {
            Ok(TrashRequest {
                order_id: row.try_get("id").map_err(db_err)?,
                order_number: row.try_get("order_number").map_err(db_err)?,
                customer_name: row.try_get("customer_name").map_err(db_err)?,
                total_minor: row.try_get("total_minor").map_err(db_err)?,
                reason: row.try_get("reason").map_err(db_err)?,
                requested_at: row.try_get("requested_at").map_err(db_err)?,
                requested_by: row.try_get("requested_by").map_err(db_err)?,
            })
        })
        .collect()
}

/// An administrator keeps the order: the request is cleared and the order carries on as before.
pub async fn dismiss_trash_request(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
) -> Result<(), String> {
    require_admin(session, "dismiss a trash request")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "dismiss a trash request").await?;
    let now = Utc::now().to_rfc3339();
    let changed = sqlx::query("UPDATE orders SET trash_requested_at=NULL,trash_requested_by=NULL,trash_request_reason=NULL,updated_at=? WHERE id=? AND trash_requested_at IS NOT NULL")
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
    if changed != 1 {
        return Err("This order has no pending trash request.".into());
    }
    audit(
        &mut tx,
        &actor.id,
        "order_trash_request_dismissed",
        "order",
        order_id,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

/// An order in the trash, as the Trash page lists it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashedOrder {
    pub order_id: String,
    pub order_number: String,
    pub customer_name: String,
    pub customer_phone: String,
    pub status: String,
    pub total_minor: i64,
    pub received_at: String,
    pub trashed_at: String,
    /// Who moved it to the trash; empty when that account no longer exists.
    pub trashed_by: String,
    /// Why staff asked for it to be trashed, when they did.
    pub reason: String,
}

/// Most orders the Trash page shows at once, newest first. The trash is small in practice; the
/// cap only keeps one screen from loading an unbounded list.
const MAX_TRASHED_ORDERS_LISTED: i64 = 200;

/// Orders in the trash, newest first. Administrators only, like everything else about the trash.
pub async fn list_trashed_orders(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<Vec<TrashedOrder>, String> {
    require_admin(session, "see the trash")?;
    let rows = sqlx::query(
        "SELECT o.id,o.order_number,o.customer_name,o.customer_phone,o.status,CAST(ROUND(o.total_amount*100) AS INTEGER) AS total_minor,\
o.received_at,o.trashed_at,COALESCE(a.full_name,'') AS trashed_by,COALESCE(o.trash_request_reason,'') AS reason \
FROM orders o LEFT JOIN counter_accounts a ON a.id=o.trashed_by \
WHERE o.trashed_at IS NOT NULL ORDER BY o.trashed_at DESC,o.id LIMIT ?",
    )
    .bind(MAX_TRASHED_ORDERS_LISTED)
    .fetch_all(db.writer_pool()?)
    .await
    .map_err(db_err)?;
    rows.iter()
        .map(|row| {
            Ok(TrashedOrder {
                order_id: row.try_get("id").map_err(db_err)?,
                order_number: row.try_get("order_number").map_err(db_err)?,
                customer_name: row.try_get("customer_name").map_err(db_err)?,
                customer_phone: row.try_get("customer_phone").map_err(db_err)?,
                status: row.try_get("status").map_err(db_err)?,
                total_minor: row.try_get("total_minor").map_err(db_err)?,
                received_at: row.try_get("received_at").map_err(db_err)?,
                trashed_at: row.try_get("trashed_at").map_err(db_err)?,
                trashed_by: row.try_get("trashed_by").map_err(db_err)?,
                reason: row.try_get("reason").map_err(db_err)?,
            })
        })
        .collect()
}

/// Takes an order out of the trash: lists, sales, the dashboard and customer totals count it again.
/// Any trash request on it is cleared too, so it does not come back as a pending request.
pub async fn restore_order(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
) -> Result<(), String> {
    require_admin(session, "restore an order from the trash")?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "restore an order from the trash").await?;
    let now = Utc::now().to_rfc3339();
    let changed = sqlx::query("UPDATE orders SET trashed_at=NULL,trashed_by=NULL,trash_requested_at=NULL,trash_requested_by=NULL,trash_request_reason=NULL,updated_at=? WHERE id=? AND trashed_at IS NOT NULL")
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
    if changed != 1 {
        return Err("This order is not in the trash.".into());
    }
    audit(
        &mut tx,
        &actor.id,
        "order_restored",
        "order",
        order_id,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

/// The word the owner types to confirm that every order and customer is to be removed.
pub const CLEAR_ORDERS_CONFIRMATION: &str = "CLEAR";

/// What a clear removed, and the backup that still holds it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearedOrders {
    pub orders: i64,
    pub customers: i64,
    pub backup_path: String,
}

/// The tables emptied by [`clear_all_orders`], children before parents so it does not depend on
/// foreign-key cascades. Customer discount rules go with their customers; the shop-wide rule stays.
const CLEARED_TABLES: &[&str] = &[
    "DELETE FROM piece_matches",
    "DELETE FROM order_pieces",
    "DELETE FROM print_job_attempts",
    "DELETE FROM print_jobs",
    "DELETE FROM counter_payment_requests",
    "DELETE FROM counter_split_payment_requests",
    "DELETE FROM counter_collection_requests",
    "DELETE FROM counter_order_requests",
    "DELETE FROM payments",
    "DELETE FROM order_status_history",
    "DELETE FROM order_items",
    "DELETE FROM orders",
    "DELETE FROM order_day_sequences",
    "DELETE FROM counter_discounts WHERE scope='customer'",
    "DELETE FROM customers",
];

/// Starts the shop afresh: removes every order (trashed ones too), its payments, pieces and print
/// jobs, and every customer, so today's bill numbers start again at 0001. The rate card, staff,
/// shop settings, expenses, inventory and machines stay. A verified backup is written first and the
/// clear is refused if it fails, so the removed records can always be brought back with Restore.
/// Administrator only, and only with the confirmation word typed.
pub async fn clear_all_orders(
    db: &DatabaseState,
    session: &CounterSession,
    confirmation: &str,
) -> Result<ClearedOrders, String> {
    require_admin(session, "clear all orders")?;
    if confirmation.trim() != CLEAR_ORDERS_CONFIRMATION {
        return Err(format!(
            "Type {CLEAR_ORDERS_CONFIRMATION} to confirm clearing every order."
        ));
    }
    let backup_path = db
        .backup_database()
        .await
        .map_err(|error| format!("Nothing was cleared, because the backup failed: {error}"))?;
    let mut tx = db.begin_counter_write().await?;
    let actor = require_admin_in_tx(&mut tx, session, "clear all orders").await?;
    let orders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
    let customers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM customers")
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
    for statement in CLEARED_TABLES {
        sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    let now = Utc::now().to_rfc3339();
    audit_details(
        &mut tx,
        &actor.id,
        "orders_cleared",
        "order",
        "all",
        &now,
        &serde_json::json!({ "orders": orders, "customers": customers, "backup": backup_path }),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok(ClearedOrders {
        orders,
        customers,
        backup_path,
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscountRule {
    pub id: String,
    pub scope: String,
    pub customer_id: Option<String>,
    pub customer_name: Option<String>,
    pub customer_phone: Option<String>,
    pub percent_bp: i64,
    pub label: String,
    pub active: bool,
}

/// Admin check against the session alone; fine for reads. Writes must use [`require_admin_in_tx`].
pub(crate) fn require_admin(session: &CounterSession, what: &str) -> Result<SessionActor, String> {
    let a = actor(session)?;
    if a.role != "admin" {
        return Err(format!("Administrator access is required to {what}."));
    }
    Ok(a)
}

pub async fn list_discounts(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<Vec<DiscountRule>, String> {
    require_admin(session, "view discounts")?;
    let rows = sqlx::query("SELECT d.id,d.scope,d.customer_id,c.name AS customer_name,c.phone AS customer_phone,d.percent_bp,d.label,d.active FROM counter_discounts d LEFT JOIN customers c ON c.id=d.customer_id ORDER BY d.scope,c.name")
        .fetch_all(db.writer_pool()?)
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|r| {
            Ok(DiscountRule {
                id: r.try_get("id").map_err(db_err)?,
                scope: r.try_get("scope").map_err(db_err)?,
                customer_id: r.try_get("customer_id").map_err(db_err)?,
                customer_name: r.try_get("customer_name").map_err(db_err)?,
                customer_phone: r.try_get("customer_phone").map_err(db_err)?,
                percent_bp: r.try_get("percent_bp").map_err(db_err)?,
                label: r.try_get("label").map_err(db_err)?,
                active: r.try_get::<i64, _>("active").map_err(db_err)? == 1,
            })
        })
        .collect()
}

/// Create or update the shop-wide rule (`customer_id` = None) or one customer's rule.
/// Only administrators may do this; it applies automatically to future orders.
pub async fn set_discount(
    db: &DatabaseState,
    session: &CounterSession,
    customer_id: Option<&str>,
    percent_bp: i64,
    active: bool,
    label: &str,
) -> Result<(), String> {
    let a = require_admin(session, "change discounts")?;
    if !(0..=10_000).contains(&percent_bp) {
        return Err("A discount must be between 0% and 100%.".into());
    }
    let label = label.trim();
    if label.chars().count() > 60 {
        return Err("Keep the discount label to 60 characters or fewer.".into());
    }
    let (scope, customer) = match customer_id {
        Some(id) if id.trim().is_empty() => return Err("Choose a customer.".into()),
        Some(id) => ("customer", Some(id)),
        None => ("all", None),
    };
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin_counter_write().await?;
    require_admin_in_tx(&mut tx, session, "change discounts").await?;
    if let Some(id) = customer {
        let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM customers WHERE id=?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        if exists == 0 {
            return Err("That customer no longer exists.".into());
        }
    }
    let existing: Option<String> = if let Some(id) = customer {
        sqlx::query_scalar(
            "SELECT id FROM counter_discounts WHERE scope='customer' AND customer_id=?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
    } else {
        sqlx::query_scalar("SELECT id FROM counter_discounts WHERE scope='all'")
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
    };
    let previous: Option<(i64, i64)> = if let Some(id) = &existing {
        sqlx::query_as("SELECT percent_bp,active FROM counter_discounts WHERE id=?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
    } else {
        None
    };
    let rule_id = if let Some(id) = existing {
        sqlx::query("UPDATE counter_discounts SET percent_bp=?,label=?,active=?,updated_at=?,updated_by=? WHERE id=?")
            .bind(percent_bp).bind(label).bind(active as i64).bind(&now).bind(&a.id).bind(&id)
            .execute(&mut *tx).await.map_err(db_err)?;
        id
    } else {
        let id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO counter_discounts(id,scope,customer_id,percent_bp,label,active,created_at,updated_at,updated_by) VALUES(?,?,?,?,?,?,?,?,?)")
            .bind(&id).bind(scope).bind(customer).bind(percent_bp).bind(label).bind(active as i64).bind(&now).bind(&now).bind(&a.id)
            .execute(&mut *tx).await.map_err(db_err)?;
        id
    };
    audit_details(
        &mut tx,
        &a.id,
        "discount_changed",
        "discount",
        &rule_id,
        &now,
        &serde_json::json!({
            "scope": scope,
            "customerId": customer,
            "oldPercentBp": previous.map(|p| p.0),
            "oldActive": previous.map(|p| p.1 == 1),
            "newPercentBp": percent_bp,
            "newActive": active,
            "label": label,
        }),
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSettings {
    /// Where automatic backups are kept on this computer.
    pub folder: String,
    /// Optional second folder (for example a USB drive) that also receives every backup.
    pub mirror_dir: Option<String>,
    /// `None` when no second folder is set, `"ok"`, or `"failed: <reason>"` for the latest backup.
    pub mirror_status: Option<String>,
    pub last_backup_at: Option<String>,
}

pub async fn backup_settings(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<BackupSettings, String> {
    require_admin(session, "view backup settings")?;
    read_backup_settings(db).await
}

async fn read_backup_settings(db: &DatabaseState) -> Result<BackupSettings, String> {
    let nonempty = |value: Option<String>| value.filter(|v| !v.is_empty());
    Ok(BackupSettings {
        folder: db.backup_folder()?.to_string_lossy().into_owned(),
        mirror_dir: nonempty(db.setting(BACKUP_MIRROR_DIR).await),
        mirror_status: nonempty(db.setting(BACKUP_MIRROR_STATUS).await),
        last_backup_at: nonempty(db.setting(BACKUP_LAST_AT).await),
    })
}

/// Choose (or clear, with `None` or blank) the second backup folder. The folder must already
/// exist, be writable, and be outside this app's own data folder so one disk failure cannot
/// take both copies.
pub async fn set_backup_mirror(
    db: &DatabaseState,
    session: &CounterSession,
    directory: Option<&str>,
) -> Result<(), String> {
    let a = require_admin(session, "change backup settings")?;
    let chosen = directory.map(str::trim).unwrap_or_default().to_string();
    if !chosen.is_empty() {
        let path = std::path::Path::new(&chosen);
        if !path.is_absolute() {
            return Err("Enter the full path of the folder, for example E:\\Backups.".into());
        }
        if !path.is_dir() {
            return Err("That folder does not exist. Connect the drive and check the path.".into());
        }
        let inside_data = match (path.canonicalize(), db.data_folder()?.canonicalize()) {
            (Ok(chosen_real), Ok(data_real)) => chosen_real.starts_with(data_real),
            _ => false,
        };
        if inside_data {
            return Err("Choose a folder outside the app's own data folder.".into());
        }
        let data_folder = db.data_folder()?;
        let on_same_drive = match (path.canonicalize(), data_folder.canonicalize()) {
            (Ok(chosen_real), Ok(data_real)) => crate::storage::same_drive(
                &chosen_real.to_string_lossy(),
                &data_real.to_string_lossy(),
            ),
            _ => false,
        };
        if on_same_drive {
            return Err("Choose a different drive from the one that holds the app's data (for example a USB stick), so one failed disk cannot take both copies.".into());
        }
        // Backups go into a subfolder named for this computer. It is created here, and a copy is
        // only made while it exists, so a different USB stick that took over the same drive letter
        // is never written to by mistake.
        let target = db.mirror_target(path).await;
        std::fs::create_dir_all(&target)
            .map_err(|error| format!("That folder cannot be written to: {error}"))?;
        let probe = target.join(format!(".laundry-write-test-{}", Uuid::new_v4().simple()));
        std::fs::write(&probe, b"ok")
            .and_then(|()| std::fs::remove_file(&probe))
            .map_err(|error| format!("That folder cannot be written to: {error}"))?;
    }
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin_counter_write().await?;
    require_admin_in_tx(&mut tx, session, "change backup settings").await?;
    sqlx::query("INSERT INTO app_settings(key,value,updated_at) VALUES(?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at")
        .bind(BACKUP_MIRROR_DIR).bind(&chosen).bind(&now)
        .execute(&mut *tx).await.map_err(db_err)?;
    audit(
        &mut tx,
        &a.id,
        "backup_mirror_changed",
        "settings",
        BACKUP_MIRROR_DIR,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

pub async fn backup_now(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<BackupSettings, String> {
    require_admin(session, "back up the database")?;
    db.backup_database().await?;
    read_backup_settings(db).await
}

/// Stage a backup file to replace the database at the next start. Administrators only. The role is
/// checked from the session first (before any file is touched) and again against the database on
/// the writer connection just before staging (see [`authorize_restore`]); the app keeps a safety
/// copy of the current database first and blocks writes until it restarts.
pub async fn restore_backup(
    db: &DatabaseState,
    session: &CounterSession,
    source_path: String,
) -> Result<String, String> {
    let actor = require_admin(session, "restore a backup")?;
    if source_path.trim().is_empty() {
        return Err("Choose a backup file to restore.".into());
    }
    let request = db
        .restore_database(source_path.trim().to_string())
        .with_admin_actor(actor.id);
    tauri::async_runtime::spawn_blocking(move || tauri::async_runtime::block_on(request.apply()))
        .await
        .map_err(|error| format!("The database restore task failed: {error}"))?
}

/// Runs on the writer connection while a restore is being staged: the account must still be an
/// active administrator, and the request is audited before the safety backup is taken, so the
/// audit row is inside that safety copy.
pub(crate) async fn authorize_restore(
    connection: &mut sqlx::SqliteConnection,
    actor_id: &str,
    source_path: &str,
) -> Result<(), String> {
    use sqlx::Connection;
    let mut tx = connection.begin().await.map_err(db_err)?;
    require_active_admin_in_tx(&mut tx, actor_id).await?;
    audit_details(
        &mut tx,
        actor_id,
        "restore_requested",
        "backup",
        "database",
        &Utc::now().to_rfc3339(),
        &serde_json::json!({ "sourcePath": source_path }),
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

pub const ADMIN_PIN_RESET_FILE: &str = "reset-admin-pin.txt";

/// Text of a file the owner typed on Windows: UTF-8 (with or without a byte-order mark) or the
/// UTF-16 that PowerShell's `>` and Notepad's "Unicode" produce.
fn decode_text_file(bytes: &[u8]) -> Result<String, String> {
    let utf16 = |rest: &[u8], big_endian: bool| -> Result<String, String> {
        if rest.len() & 1 != 0 {
            return Err("the text file is cut off".into());
        }
        let units: Vec<u16> = rest
            .chunks(2)
            .map(|pair| {
                if big_endian {
                    u16::from_be_bytes([pair[0], pair[1]])
                } else {
                    u16::from_le_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        String::from_utf16(&units).map_err(|_| "the text file is not valid text".to_string())
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, true);
    }
    let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8(rest.to_vec()).map_err(|_| "the text file is not valid text".to_string())
}

/// Break-glass recovery for a forgotten administrator PIN, for a shop with no internet and no
/// support desk. Someone with access to the computer's files puts the new PIN (4 to 8 digits) in
/// `reset-admin-pin.txt` inside the app's data folder and starts the app. The file is read and
/// DELETED FIRST, then the PIN is applied once, so a leftover file can never re-apply an old PIN
/// later; a file that cannot be deleted is not applied at all. Rejected files are deleted too,
/// so no PIN is left lying on disk. The reset is audited. Anyone able to drop this file could also
/// replace the unencrypted database file, so it adds no access that file access did not already
/// give. Returns a message for the owner, or `None` if there was no file.
pub async fn apply_admin_pin_reset_file(db: &DatabaseState) -> Option<String> {
    let path = db.data_folder().ok()?.join(ADMIN_PIN_RESET_FILE);
    if !path.exists() {
        return None;
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Some(format!(
                "The administrator PIN was not reset: the file could not be read ({error})."
            ))
        }
    };
    if let Err(error) = std::fs::remove_file(&path) {
        return Some(format!(
            "The administrator PIN was not reset: the file could not be deleted ({error}), and a file that stays behind would be applied at every start. Delete reset-admin-pin.txt and try again."
        ));
    }
    let pin = match decode_text_file(&bytes) {
        Ok(text) => text.trim().to_string(),
        Err(problem) => {
            return Some(format!(
                "The administrator PIN was not reset: {problem}. The file was deleted. Save it as plain text containing only the PIN."
            ))
        }
    };
    if let Err(problem) = validate_account(&AccountInput {
        full_name: "Administrator".into(),
        pin: pin.clone(),
    }) {
        return Some(format!(
            "The administrator PIN was not reset: {problem} The file was deleted."
        ));
    }
    let outcome: Result<bool, String> = async {
        let mut tx = db.begin_counter_write().await?;
        let admin: Option<String> = sqlx::query_scalar(
            "SELECT id FROM counter_accounts WHERE role='admin' ORDER BY created_at LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(admin) = admin else {
            return Ok(false);
        };
        let salt = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE counter_accounts SET pin_hash=?,pin_salt=?,active=1,failed_attempts=0,locked_until=NULL,updated_at=? WHERE id=?")
            .bind(hash_pin(&pin, &salt)).bind(&salt).bind(&now).bind(&admin)
            .execute(&mut *tx).await.map_err(db_err)?;
        let legacy_salt =
            base64::engine::general_purpose::STANDARD.encode(Uuid::new_v4().as_bytes());
        sqlx::query("UPDATE local_users SET pin_hash=?,pin_salt=?,updated_at=? WHERE id=?")
            .bind(legacy_hash(&pin, &legacy_salt)).bind(&legacy_salt).bind(&now).bind(&admin)
            .execute(&mut *tx).await.map_err(db_err)?;
        audit(&mut tx, &admin, "admin_pin_reset_by_file", "account", &admin, &now).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }
    .await;
    Some(match outcome {
        Ok(true) => "The administrator PIN was reset from reset-admin-pin.txt.".into(),
        Ok(false) => "The administrator PIN was not reset: no administrator exists yet, so there is nothing to reset. The file was deleted.".into(),
        Err(error) => format!(
            "The administrator PIN was not reset ({error}). The file was deleted; create it again and restart."
        ),
    })
}

/// The shop's calendar day (IST) for an instant, as `YYYYMMDD`. Bill numbers restart each day.
/// Customer name printed on a tag: trimmed and cut to 60 characters (not bytes).
fn tag_customer_name(name: &str) -> String {
    name.trim()
        .chars()
        .take(MAX_TAG_CUSTOMER_NAME_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}
/// Longest customer name printed on a garment tag.
const MAX_TAG_CUSTOMER_NAME_CHARS: usize = 60;

fn ist_day_key(instant: chrono::DateTime<Utc>) -> String {
    (instant + Duration::minutes(330))
        .format("%Y%m%d")
        .to_string()
}

/// Payment state shown on an order. Money state for the UI comes from the balance, not from this.
pub(crate) fn derive_payment_status(
    total_minor: i64,
    paid_minor: i64,
    cancelled: bool,
) -> &'static str {
    if cancelled {
        "unpaid"
    } else if total_minor == 0 || paid_minor == total_minor {
        "paid"
    } else if paid_minor > total_minor {
        "overpaid"
    } else if paid_minor > 0 {
        "partially_paid"
    } else {
        "unpaid"
    }
}

fn submission_hash(input: &SaveInput) -> Result<String, String> {
    let bytes = serde_json::to_vec(input)
        .map_err(|error| format!("Could not fingerprint order submission: {error}"))?;
    Ok(hex(&Sha256::digest(bytes)))
}

/// The customer an order belongs to: the one selected (it must still exist), else the existing
/// customer with this phone and name, else a new customer created now.
async fn customer_id_for_order(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    customer: &CustomerInput,
    phone: &str,
    received: &str,
) -> Result<Option<String>, String> {
    let address = crate::office::optional_text(customer.address.as_deref(), "Address", 300)?;
    if let Some(id) = customer.customer_id.as_deref() {
        let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM customers WHERE id=?")
            .bind(id)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_err)?;
        if exists == 0 {
            return Err("Selected customer no longer exists.".into());
        }
    }
    // The same identity rule as the quote: a selection stands only while the name and mobile still
    // match it; otherwise the typed pair decides, so an edited draft cannot borrow an old identity.
    let customer_id = if let Some(id) = resolve_customer_id(&mut *tx, customer).await? {
        Some(id)
    } else {
        let id = Uuid::new_v4().to_string();
        let code = format!("C-{}", &id[..8]);
        let device: String =
            sqlx::query_scalar("SELECT value FROM app_settings WHERE key='device_id'")
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?
                .unwrap_or_default();
        sqlx::query("INSERT INTO customers(id,customer_code,name,phone,address,customer_type,created_at,updated_at,origin_device_id) VALUES(?,?,?,?,?,'regular',?,?,?)").bind(&id).bind(code).bind(customer.name.trim()).bind(phone).bind(&address).bind(received).bind(received).bind(device).execute(&mut **tx).await.map_err(db_err)?;
        Some(id)
    };
    // An address typed at the counter may fill a returning customer's empty field once, but it
    // never replaces one already saved (that correction belongs on the Customers screen).
    if let (Some(id), Some(address)) = (customer_id.as_deref(), address.as_deref()) {
        sqlx::query("UPDATE customers SET address=?,updated_at=?,version=version+1 WHERE id=? AND (address IS NULL OR trim(address)='')")
            .bind(address)
            .bind(received)
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
    }
    Ok(customer_id)
}

type TagChoices = HashMap<(String, String), bool>;

fn tag_choices(quote: &Quote, choices: &[TagChoice]) -> Result<TagChoices, String> {
    let mut tags = HashMap::new();
    for choice in choices {
        if !quote.lines.iter().any(|line| {
            line.garment_id == choice.garment_id && line.service_id == choice.service_id
        }) {
            return Err(
                "A tag preference refers to a garment and service outside the order.".into(),
            );
        }
        if tags
            .insert(
                (choice.garment_id.clone(), choice.service_id.clone()),
                choice.tagged,
            )
            .is_some()
        {
            return Err("Choose a tag preference once for each order line.".into());
        }
    }
    Ok(tags)
}

/// Writes one order item per quote line, in quote order, and the pieces that carry the garments.
/// Returns the pieces and how many of them are tagged.
///
/// Tagged pieces take positions 1..T and untagged pieces follow at T+1..N,
/// so the physical tags are always numbered 1..T.
async fn insert_lines_and_pieces(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    order_id: &str,
    order_no: &str,
    quote: &Quote,
    received: &str,
    tag_choices: &TagChoices,
) -> Result<(Vec<Piece>, u32), String> {
    // The bill number is the shop day followed by the day's sequence; the piece ids reuse both.
    let day = &order_no[..8];
    let seq: i64 = order_no[8..]
        .parse()
        .map_err(|_| "Bad order number.".to_string())?;
    // One order item per quote line, in quote order.
    let mut items = Vec::new();
    for line in &quote.lines {
        let item_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO order_items(id,order_id,service_id,item_name,service_name,service_type,quantity,weight_kg,rate,line_total,created_at,garment_id,service_method_id,unit_price_minor,line_total_minor,rate_version) VALUES(?,?,?,?,?,'piece',?,0,?,?,?,?,?,?,?,?)")
    .bind(&item_id).bind(order_id).bind(&line.service_id).bind(&line.garment).bind(&line.service).bind(line.quantity).bind(line.unit_price_minor as f64/100.0).bind(line.line_total_minor as f64/100.0).bind(received).bind(&line.garment_id).bind(&line.service_id).bind(line.unit_price_minor).bind(line.line_total_minor).bind(line.rate_version).execute(&mut **tx).await.map_err(db_err)?;
        let tagged = tag_choices
            .get(&(line.garment_id.clone(), line.service_id.clone()))
            .copied()
            .unwrap_or(line.service_key != "iron");
        items.push((line, item_id, tagged));
    }
    let tagged_total: u32 = items
        .iter()
        .filter(|(_, _, tagged)| *tagged)
        .map(|(line, _, _)| line.quantity)
        .sum();
    let mut all_pieces = Vec::new();
    for tagged in [true, false] {
        for (line, item_id, has_tag) in &items {
            if *has_tag != tagged {
                continue;
            }
            for _ in 0..line.quantity {
                let pid = Uuid::new_v4().to_string();
                let position = all_pieces.len() as u32 + 1;
                let short = format!("{}{seq:04}-{position}", &day[2..]);
                all_pieces.push(Piece {
                    id: pid.clone(),
                    item_id: item_id.clone(),
                    short_id: short.clone(),
                    garment_id: line.garment_id.clone(),
                    garment: line.garment.clone(),
                    service: line.service.clone(),
                    position,
                    total: quote.piece_count,
                    tagged,
                    matched: false,
                    packing_matched: false,
                    collection_matched: false,
                });
                sqlx::query("INSERT INTO order_pieces(id,short_id,order_id,order_item_id,garment_id,service_id,garment_snapshot,service_snapshot,position,total,created_at,tagged) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")
           .bind(pid).bind(short).bind(order_id).bind(item_id).bind(&line.garment_id).bind(&line.service_id).bind(&line.garment).bind(&line.service).bind(position).bind(quote.piece_count).bind(received).bind(tagged as i64).execute(&mut **tx).await.map_err(db_err)?;
            }
        }
    }
    Ok((all_pieces, tagged_total))
}

pub async fn save_order(
    db: &DatabaseState,
    session: &CounterSession,
    input: SaveInput,
) -> Result<SavedOrder, String> {
    save_order_at(db, session, input, Utc::now()).await
}
async fn save_order_at(
    db: &DatabaseState,
    session: &CounterSession,
    input: SaveInput,
    now: chrono::DateTime<Utc>,
) -> Result<SavedOrder, String> {
    let actor = actor(session)?;
    if input.idempotency_key.trim().is_empty() || input.idempotency_key.len() > 100 {
        return Err("A valid order submission key is required.".into());
    }
    let pool = db.writer_pool()?;
    let payload_hash = submission_hash(&input)?;
    if let Some(row) = sqlx::query(
        "SELECT order_id,payload_hash FROM counter_order_requests WHERE idempotency_key=?",
    )
    .bind(&input.idempotency_key)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?
    {
        let id: String = row.try_get("order_id").map_err(db_err)?;
        let saved_hash: String = row.try_get("payload_hash").map_err(db_err)?;
        if saved_hash != payload_hash {
            return Err("This submission key was already used for a different order draft.".into());
        }
        return get_saved(db, &id)
            .await?
            .ok_or("Saved order could not be loaded.".into());
    }
    let legacy_existing: Option<String> =
        sqlx::query_scalar("SELECT id FROM orders WHERE idempotency_key=?")
            .bind(&input.idempotency_key)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    if legacy_existing.is_some() {
        return Err("This older submission key cannot be verified. Start a new submission.".into());
    }
    let quote = quote_at(pool, &input.order, now).await?;
    if input.reviewed_quote != quote {
        return Err(
            "Rates or the promised time changed. Review the refreshed quote before saving.".into(),
        );
    }
    let print_preferences = input.print_preferences.as_ref();
    let tags = tag_choices(
        &quote,
        print_preferences.map_or(&[], |preferences| preferences.tags.as_slice()),
    )?;
    let skip_bill = print_preferences.is_some_and(|preferences| !preferences.print_bill);
    // An advance is optional: nothing now, part of the total, or the full amount.
    if let Some(payment) = &input.payment {
        if quote.total_minor == 0 {
            return Err("No payment is due for a fully discounted order.".into());
        }
        if payment.amount_minor <= 0
            || !matches!(
                payment.method.as_str(),
                "cash" | "upi" | "card" | "bank_transfer" | "other"
            )
        {
            return Err("Enter a valid initial payment.".into());
        }
        if payment.amount_minor > quote.total_minor {
            return Err("The advance cannot be more than the order total.".into());
        }
    }
    let paid = input
        .payment
        .as_ref()
        .map_or(0, |payment| payment.amount_minor);
    let phone = normalize_phone(&input.order.customer.phone)?;
    let mut tx = db.begin_counter_write().await?;
    if let Some(row) = sqlx::query(
        "SELECT order_id,payload_hash FROM counter_order_requests WHERE idempotency_key=?",
    )
    .bind(&input.idempotency_key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?
    {
        let id: String = row.try_get("order_id").map_err(db_err)?;
        let saved_hash: String = row.try_get("payload_hash").map_err(db_err)?;
        if saved_hash != payload_hash {
            return Err("This submission key was already used for a different order draft.".into());
        }
        tx.rollback().await.map_err(db_err)?;
        return get_saved(db, &id)
            .await?
            .ok_or("Saved order could not be loaded.".into());
    }
    for line in &quote.lines {
        let current=sqlx::query("SELECT r.price_minor,r.configured,r.available,r.version,g.active AS garment_active,s.active AS service_active FROM garment_service_rates r JOIN garments g ON g.id=r.garment_id JOIN service_methods s ON s.id=r.service_id WHERE r.garment_id=? AND r.service_id=?")
            .bind(&line.garment_id).bind(&line.service_id).fetch_optional(&mut *tx).await.map_err(db_err)?.ok_or("The rate changed; quote the order again.")?;
        let price = current
            .try_get::<Option<i64>, _>("price_minor")
            .map_err(db_err)?;
        let configured = current.try_get::<i64, _>("configured").map_err(db_err)? == 1;
        let available = current.try_get::<i64, _>("available").map_err(db_err)? == 1;
        let version = current.try_get::<i64, _>("version").map_err(db_err)?;
        let active = current
            .try_get::<i64, _>("garment_active")
            .map_err(db_err)?
            == 1
            && current
                .try_get::<i64, _>("service_active")
                .map_err(db_err)?
                == 1;
        if !configured
            || !available
            || !active
            || price != Some(line.list_price_minor)
            || version != line.rate_version
        {
            return Err(
                "Rates changed while the order was open. Review the refreshed total before saving."
                    .into(),
            );
        }
    }
    if resolve_discount(&mut tx, &input.order.customer).await? != quote.discount_percent_bp {
        return Err(
            "The discount changed while the order was open. Review the refreshed total before saving."
                .into(),
        );
    }
    let received = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let due = quote.promised_at.clone();
    let customer_id =
        customer_id_for_order(&mut tx, &input.order.customer, &phone, &received).await?;
    // Bill numbers are the shop day (IST) followed by a sequence that restarts each day.
    let day = ist_day_key(now);
    sqlx::query("INSERT INTO order_day_sequences(day,next_number) VALUES(?,2) ON CONFLICT(day) DO UPDATE SET next_number=next_number+1").bind(&day).execute(&mut *tx).await.map_err(db_err)?;
    let seq: i64 = sqlx::query_scalar("SELECT next_number-1 FROM order_day_sequences WHERE day=?")
        .bind(&day)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
    let order_no = format!("{day}{seq:04}");
    let oid = Uuid::new_v4().to_string();
    let device: String = sqlx::query_scalar("SELECT value FROM app_settings WHERE key='device_id'")
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .unwrap_or_default();
    sqlx::query("INSERT INTO orders(id,order_number,customer_id,customer_name,customer_phone,order_type,received_at,expected_ready_at,status,subtotal,discount_type,discount_value,discount_amount,total_amount,payment_status,created_by,created_at,updated_at,origin_device_id,idempotency_key) VALUES(?,?,?,?,?,'piece',?,?,'received',?,?,?,?,?,?,?,?,?,?,?)")
 .bind(&oid).bind(&order_no).bind(customer_id).bind(input.order.customer.name.trim()).bind(&phone).bind(&received).bind(&due).bind(quote.subtotal_minor as f64/100.0).bind(if quote.manual_discount_minor > 0 { "fixed" } else { "percentage" }).bind(order_discount_value(&quote)).bind(quote.discount_minor as f64/100.0).bind(quote.total_minor as f64/100.0).bind(derive_payment_status(quote.total_minor, paid, false)).bind(&actor.id).bind(&received).bind(&received).bind(device).bind(&input.idempotency_key).execute(&mut *tx).await.map_err(db_err)?;
    sqlx::query("INSERT INTO counter_order_requests(idempotency_key,order_id,payload_hash,created_at) VALUES(?,?,?,?)")
        .bind(&input.idempotency_key).bind(&oid).bind(&payload_hash).bind(&received).execute(&mut *tx).await.map_err(db_err)?;
    let (all_pieces, tagged_total) =
        insert_lines_and_pieces(&mut tx, &oid, &order_no, &quote, &received, &tags).await?;
    if let Some(payment) = &input.payment {
        sqlx::query("INSERT INTO payments(id,order_id,amount,method,reference_number,recorded_at,recorded_by,created_at,updated_at,origin_device_id,kind) VALUES(?,?,?,?,?,?,?,?,?,?,'advance')")
   .bind(Uuid::new_v4().to_string()).bind(&oid).bind(paid as f64/100.0).bind(&payment.method).bind(&payment.reference).bind(&received).bind(&actor.id).bind(&received).bind(&received).bind("counter").execute(&mut *tx).await.map_err(db_err)?;
    }
    // The shop identity is copied into the document now, so a reprint matches this bill.
    let print_settings = crate::shop_settings::load_for_order(&mut tx).await?;
    let header = print_settings.bill_header();
    let bill = bill_document(
        header,
        &order_no,
        now,
        &quote,
        input.order.customer.name.trim(),
        &phone,
        paid,
    )?;
    let mut documents = vec![("bill", crate::printing::PrintDocument::Bill(bill))];
    if tagged_total > 0 {
        let tags = crate::printing::TagDocument {
            order_number: order_no.clone(),
            customer_name: tag_customer_name(&input.order.customer.name),
            customer_phone: phone.clone(),
            pieces: all_pieces
                .iter()
                .filter(|x| x.tagged)
                .map(|x| crate::printing::TagPiece {
                    piece_id: x.short_id.clone(),
                    garment: x.garment.clone(),
                    service: x.service.clone(),
                    position: x.position,
                    total: tagged_total,
                })
                .collect(),
            shop_name: print_settings.shop_name.clone(),
            show_shop_name: print_settings.print_shop_name_on_tags,
            tag_line: print_settings.tag_line.clone(),
            tag_length_tenths_mm: print_settings.tag_length_tenths_mm,
        };
        documents.push(("tags", crate::printing::PrintDocument::Tags(tags)));
    }
    for (kind, doc) in documents {
        sqlx::query("INSERT INTO print_jobs(id,order_id,kind,state,payload_json,created_at,updated_at,skipped) VALUES(?,?,?,'pending',?,?,?,?)")
      .bind(Uuid::new_v4().to_string()).bind(&oid).bind(kind).bind(serde_json::to_string(&doc).map_err(|e|e.to_string())?).bind(&received).bind(&received).bind(kind == "bill" && skip_bill).execute(&mut *tx).await.map_err(db_err)?;
    }
    audit(&mut tx, &actor.id, "order_saved", "order", &oid, &received).await?;
    // A discount given by hand leaves a trail: who gave how much, on what.
    if quote.manual_discount_minor > 0 {
        audit_details(
            &mut tx,
            &actor.id,
            "order_manual_discount",
            "order",
            &oid,
            &received,
            &serde_json::json!({
                "manualDiscountMinor": quote.manual_discount_minor,
                "automaticDiscountMinor": quote.discount_minor - quote.manual_discount_minor,
                "subtotalMinor": quote.subtotal_minor,
            }),
        )
        .await?;
    }
    // A price typed at the counter for this bill leaves a trail: who changed what, from and to.
    for line in quote
        .lines
        .iter()
        .filter(|line| line.unit_price_minor != line.list_price_minor)
    {
        audit_details(
            &mut tx,
            &actor.id,
            "order_price_changed",
            "order",
            &oid,
            &received,
            &serde_json::json!({
                "garment": line.garment,
                "service": line.service,
                "listPriceMinor": line.list_price_minor,
                "chargedPriceMinor": line.unit_price_minor,
                "quantity": line.quantity,
            }),
        )
        .await?;
    }
    tx.commit().await.map_err(db_err)?;
    get_saved(db, &oid)
        .await?
        .ok_or("Saved order could not be loaded.".into())
}
/// The part of an order's discount that was given by hand: what the latest save or edit recorded.
async fn manual_discount_minor(
    connection: &mut sqlx::SqliteConnection,
    order_id: &str,
) -> Result<i64, String> {
    let details: Option<String> = sqlx::query_scalar(
        "SELECT details_json FROM counter_audit WHERE entity_type='order' AND entity_id=? AND action IN ('order_manual_discount','order_edited') ORDER BY created_at DESC,rowid DESC LIMIT 1",
    )
    .bind(order_id)
    .fetch_optional(connection)
    .await
    .map_err(db_err)?;
    Ok(details
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value["manualDiscountMinor"].as_i64())
        .unwrap_or(0))
}

/// What an admin sends to correct a saved bill: the whole bill as it should now read (customer,
/// lines, prices, extra discount), why, and the total the admin saw before pressing Save.
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EditOrderInput {
    #[serde(flatten)]
    pub order: OrderInput,
    pub reason: String,
    pub reviewed_total_minor: i64,
}

fn reason_of(text: &str) -> Result<&str, String> {
    let reason = text.trim();
    if (3..=200).contains(&reason.chars().count()) {
        Ok(reason)
    } else {
        Err("Give a reason of 3 to 200 characters.".into())
    }
}

/// Admin only: rewrites a saved bill. Payments stay as recorded and the balance is recomputed.
/// Lines whose garments and quantities are unchanged keep their pieces and tags; any other change to
/// the lines remakes the pieces, which is refused once a piece has been packed or handed over. The
/// printed bill and tags are queued as new documents but not printed: staff reprint when needed.
pub async fn edit_order(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    input: EditOrderInput,
) -> Result<SavedOrder, String> {
    require_admin(session, "edit a bill")?;
    let reason = reason_of(&input.reason)?.to_string();
    let pool = db.writer_pool()?;
    let now = Utc::now();
    let quote = quote_at(pool, &input.order, now).await?;
    if quote.total_minor != input.reviewed_total_minor {
        return Err(
            "The total changed (rates or discounts). Review the refreshed total before saving."
                .into(),
        );
    }
    let phone = normalize_phone(&input.order.customer.phone)?;
    let mut tx = db.begin_counter_write().await?;
    let a = require_admin_in_tx(&mut tx, session, "edit a bill").await?;
    let order = sqlx::query("SELECT order_number,status,trashed_at,received_at,expected_ready_at,customer_name,customer_phone,total_amount FROM orders WHERE id=?")
        .bind(order_id).fetch_optional(&mut *tx).await.map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    let order_no: String = order.try_get("order_number").map_err(db_err)?;
    let status: String = order.try_get("status").map_err(db_err)?;
    let trashed: Option<String> = order.try_get("trashed_at").map_err(db_err)?;
    if trashed.is_some() {
        return Err("This order is in the bin. Restore it before editing.".into());
    }
    if status == "cancelled" {
        return Err("A cancelled order cannot be edited.".into());
    }
    let received: String = order.try_get("received_at").map_err(db_err)?;
    let promised: String = order.try_get("expected_ready_at").map_err(db_err)?;
    let before_name: String = order.try_get("customer_name").map_err(db_err)?;
    let before_phone: String = order.try_get("customer_phone").map_err(db_err)?;
    let before_total: f64 = order.try_get("total_amount").map_err(db_err)?;
    let previous_manual = manual_discount_minor(&mut tx, order_id).await?;
    let before_lines = order_lines_conn(&mut tx, order_id).await?;
    let same_lines = before_lines.len() == quote.lines.len()
        && before_lines.iter().zip(&quote.lines).all(|(old, new)| {
            old.garment_id == new.garment_id
                && old.service_id == new.service_id
                && old.quantity == i64::from(new.quantity)
        });
    let edited = chrono::SecondsFormat::Millis;
    let at = now.to_rfc3339_opts(edited, true);
    if same_lines {
        // Only prices changed: the pieces and tags stay as they are.
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM order_items WHERE order_id=? ORDER BY created_at,rowid",
        )
        .bind(order_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        for (item_id, line) in ids.iter().zip(&quote.lines) {
            sqlx::query("UPDATE order_items SET rate=?,line_total=?,unit_price_minor=?,line_total_minor=?,rate_version=? WHERE id=?")
                .bind(line.unit_price_minor as f64 / 100.0).bind(line.line_total_minor as f64 / 100.0)
                .bind(line.unit_price_minor).bind(line.line_total_minor).bind(line.rate_version).bind(item_id)
                .execute(&mut *tx).await.map_err(db_err)?;
        }
    } else {
        let matched: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM piece_matches WHERE order_id=?")
                .bind(order_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
        if matched > 0 {
            return Err("Some items were already packed or handed over, so the items and quantities cannot change. You can still change prices, the customer and payments.".into());
        }
        let previous_tags = sqlx::query_as::<_, (String, String, bool)>(
            "SELECT DISTINCT garment_id,service_id,tagged FROM order_pieces \
             WHERE order_id=? AND garment_id IS NOT NULL AND service_id IS NOT NULL",
        )
        .bind(order_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|(garment, service, tagged)| ((garment, service), tagged))
        .collect();
        sqlx::query("DELETE FROM order_pieces WHERE order_id=?")
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query("DELETE FROM order_items WHERE order_id=?")
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        insert_lines_and_pieces(
            &mut tx,
            order_id,
            &order_no,
            &quote,
            &received,
            &previous_tags,
        )
        .await?;
    }
    let customer_id = customer_id_for_order(&mut tx, &input.order.customer, &phone, &at).await?;
    sqlx::query("UPDATE orders SET customer_id=?,customer_name=?,customer_phone=?,subtotal=?,discount_type=?,discount_value=?,discount_amount=?,total_amount=?,updated_at=?,version=version+1 WHERE id=?")
        .bind(customer_id).bind(input.order.customer.name.trim()).bind(&phone)
        .bind(quote.subtotal_minor as f64 / 100.0)
        .bind(if quote.manual_discount_minor > 0 { "fixed" } else { "percentage" })
        .bind(order_discount_value(&quote)).bind(quote.discount_minor as f64 / 100.0)
        .bind(quote.total_minor as f64 / 100.0).bind(&at).bind(order_id)
        .execute(&mut *tx).await.map_err(db_err)?;
    refresh_payment_status_in_tx(&mut tx, order_id, false, &at).await?;
    queue_edited_documents(
        &mut tx,
        order_id,
        &order_no,
        &received,
        &promised,
        &quote,
        &input.order.customer.name,
        &phone,
        &at,
    )
    .await?;
    audit_details(
        &mut tx,
        &a.id,
        "order_edited",
        "order",
        order_id,
        &at,
        &serde_json::json!({
            "reason": reason,
            "linesChanged": !same_lines,
            "previousTotalMinor": (before_total * 100.0).round() as i64,
            "newTotalMinor": quote.total_minor,
            "previousCustomer": {"name": before_name, "phone": before_phone},
            "newCustomer": {"name": input.order.customer.name.trim(), "phone": phone},
            "previousLines": before_lines.iter().map(|l| serde_json::json!({
                "garment": l.garment, "service": l.service, "quantity": l.quantity, "unitPriceMinor": l.unit_price_minor,
            })).collect::<Vec<_>>(),
            "newLines": quote.lines.iter().map(|l| serde_json::json!({
                "garment": l.garment, "service": l.service, "quantity": l.quantity, "unitPriceMinor": l.unit_price_minor,
            })).collect::<Vec<_>>(),
            "previousManualDiscountMinor": previous_manual,
            "manualDiscountMinor": quote.manual_discount_minor,
        }),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

/// Replaces the order's print documents after an edit. Staff choose when to print the new output.
#[allow(clippy::too_many_arguments)]
async fn queue_edited_documents(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    order_id: &str,
    order_no: &str,
    received: &str,
    promised: &str,
    quote: &Quote,
    customer_name: &str,
    phone: &str,
    at: &str,
) -> Result<(), String> {
    const NOTE: &str = "The bill was edited. Print it again when needed.";
    sqlx::query("UPDATE print_jobs SET state='failed',last_error='The bill was edited before this printed.',updated_at=? WHERE order_id=? AND state='pending' AND skipped=0")
        .bind(at).bind(order_id).execute(&mut **tx).await.map_err(db_err)?;
    // The bill keeps the shop identity it was first printed with.
    let previous: Option<(String, bool)> = sqlx::query_as("SELECT payload_json,skipped FROM print_jobs WHERE order_id=? AND kind='bill' AND source_job_id IS NULL ORDER BY created_at DESC,rowid DESC LIMIT 1")
        .bind(order_id).fetch_optional(&mut **tx).await.map_err(db_err)?;
    let skip_bill = previous.as_ref().is_some_and(|(_, skipped)| *skipped);
    let print_settings = crate::shop_settings::load_for_order(tx).await?;
    let header = match previous
        .and_then(|(text, _)| serde_json::from_str::<crate::printing::PrintDocument>(&text).ok())
    {
        Some(crate::printing::PrintDocument::Bill(old)) => old.header,
        _ => print_settings.bill_header(),
    };
    let mut quote = quote.clone();
    quote.promised_at = promised.to_string();
    let received_at = chrono::DateTime::parse_from_rfc3339(received)
        .map_err(|e| e.to_string())?
        .with_timezone(&Utc);
    let paid = paid_amount_minor(tx, order_id).await?;
    let bill = bill_document(
        header,
        order_no,
        received_at,
        &quote,
        customer_name.trim(),
        phone,
        paid,
    )?;
    let mut documents = vec![("bill", crate::printing::PrintDocument::Bill(bill))];
    let pieces = pieces_for_conn(tx, order_id).await?;
    let tagged: Vec<&Piece> = pieces.iter().filter(|piece| piece.tagged).collect();
    if !tagged.is_empty() {
        let tags = crate::printing::TagDocument {
            order_number: order_no.to_string(),
            customer_name: tag_customer_name(customer_name),
            customer_phone: phone.to_string(),
            pieces: tagged
                .iter()
                .map(|piece| crate::printing::TagPiece {
                    piece_id: piece.short_id.clone(),
                    garment: piece.garment.clone(),
                    service: piece.service.clone(),
                    position: piece.position,
                    total: tagged.len() as u32,
                })
                .collect(),
            shop_name: print_settings.shop_name.clone(),
            show_shop_name: print_settings.print_shop_name_on_tags,
            tag_line: print_settings.tag_line.clone(),
            tag_length_tenths_mm: print_settings.tag_length_tenths_mm,
        };
        documents.push(("tags", crate::printing::PrintDocument::Tags(tags)));
    }
    for (kind, doc) in documents {
        let skipped = kind == "bill" && skip_bill;
        let (state, last_error) = if skipped {
            ("pending", None)
        } else {
            ("failed", Some(NOTE))
        };
        sqlx::query("INSERT INTO print_jobs(id,order_id,kind,state,payload_json,created_at,updated_at,last_error,skipped) VALUES(?,?,?,?,?,?,?,?,?)")
            .bind(Uuid::new_v4().to_string()).bind(order_id).bind(kind).bind(state)
            .bind(serde_json::to_string(&doc).map_err(|e| e.to_string())?)
            .bind(at).bind(at).bind(last_error).bind(skipped).execute(&mut **tx).await.map_err(db_err)?;
    }
    Ok(())
}

/// Admin only: marks one payment as taken back, with a reason. The payment stays in the history,
/// the balance is recomputed, and money already collected is for the shop to hand back.
pub async fn void_payment(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    payment_id: &str,
    reason: &str,
) -> Result<SavedOrder, String> {
    require_admin(session, "void a payment")?;
    let reason = reason_of(reason)?;
    let mut tx = db.begin_counter_write().await?;
    let a = require_admin_in_tx(&mut tx, session, "void a payment").await?;
    let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    if status == "cancelled" {
        return Err("A cancelled order's payments are already voided.".into());
    }
    let payment =
        sqlx::query("SELECT amount,method,voided_at FROM payments WHERE id=? AND order_id=?")
            .bind(payment_id)
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
            .ok_or("Payment not found on this order.".to_string())?;
    if payment
        .try_get::<Option<String>, _>("voided_at")
        .map_err(db_err)?
        .is_some()
    {
        return Err("This payment is already voided.".into());
    }
    let amount: f64 = payment.try_get("amount").map_err(db_err)?;
    let method: String = payment.try_get("method").map_err(db_err)?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE payments SET voided_at=?,voided_by=?,void_reason=?,updated_at=? WHERE id=?",
    )
    .bind(&now)
    .bind(&a.id)
    .bind(reason)
    .bind(&now)
    .bind(payment_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    refresh_payment_status_in_tx(&mut tx, order_id, false, &now).await?;
    audit_details(
        &mut tx,
        &a.id,
        "payment_voided",
        "order",
        order_id,
        &now,
        &serde_json::json!({
            "paymentId": payment_id,
            "amountMinor": (amount * 100.0).round() as i64,
            "method": method,
            "reason": reason,
        }),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

pub async fn get_saved(db: &DatabaseState, id: &str) -> Result<Option<SavedOrder>, String> {
    let p = db.writer_pool()?;
    let o = sqlx::query(
        "SELECT id,order_number,customer_name,customer_phone,received_at,expected_ready_at,total_amount,subtotal,discount_amount,status,payment_status FROM orders WHERE id=?",
    )
    .bind(id)
    .fetch_optional(p)
    .await
    .map_err(db_err)?;
    let Some(o) = o else { return Ok(None) };
    let id: String = o.try_get("id").map_err(db_err)?;
    let no: String = o.try_get("order_number").map_err(db_err)?;
    let customer_name: String = o.try_get("customer_name").map_err(db_err)?;
    let customer_phone: String = o.try_get("customer_phone").map_err(db_err)?;
    let received: String = o.try_get("received_at").map_err(db_err)?;
    let due: String = o.try_get("expected_ready_at").map_err(db_err)?;
    let total: f64 = o.try_get("total_amount").map_err(db_err)?;
    let status: String = o.try_get("status").map_err(db_err)?;
    let payment_status: String = o.try_get("payment_status").map_err(db_err)?;
    let collected_at: Option<String> = sqlx::query_scalar(
        "SELECT created_at FROM counter_collection_requests WHERE order_id=? ORDER BY created_at LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(p)
    .await
    .map_err(db_err)?;
    let payments = payment_rows(p, &id).await?;
    let paid_minor: i64 = payments
        .iter()
        .filter(|payment| !payment.voided)
        .map(|payment| payment.amount_minor)
        .sum();
    let total_minor = (total * 100.0).round() as i64;
    let subtotal: f64 = o.try_get("subtotal").map_err(db_err)?;
    let discount: f64 = o.try_get("discount_amount").map_err(db_err)?;
    let manual_discount_minor = {
        let mut connection = p.acquire().await.map_err(db_err)?;
        manual_discount_minor(&mut connection, &id).await?
    };
    let refund_due_minor = if status == "cancelled" {
        payments
            .iter()
            .filter(|payment| payment.voided)
            .map(|payment| payment.amount_minor)
            .sum()
    } else {
        0
    };
    let lines = order_lines(p, &id).await?;
    let pieces = pieces_for(p, &id).await?;
    let jobs = jobs_for(p, Some(&id)).await?;
    Ok(Some(SavedOrder {
        order_id: id,
        order_number: no,
        customer_name,
        customer_phone,
        received_at: received,
        promised_at: due,
        status,
        payment_status,
        collected_at,
        total_minor,
        subtotal_minor: (subtotal * 100.0).round() as i64,
        discount_minor: (discount * 100.0).round() as i64,
        manual_discount_minor,
        paid_minor,
        balance_minor: total_minor - paid_minor,
        refund_due_minor,
        payments,
        lines,
        pieces,
        print_jobs: jobs,
    }))
}

/// The lines of an order in the order they were entered, with their piece and hand-over counts.
async fn order_lines(p: &SqlitePool, order: &str) -> Result<Vec<OrderLine>, String> {
    let mut connection = p.acquire().await.map_err(db_err)?;
    order_lines_conn(&mut connection, order).await
}

async fn order_lines_conn(
    connection: &mut sqlx::SqliteConnection,
    order: &str,
) -> Result<Vec<OrderLine>, String> {
    let rows = sqlx::query(
        "SELECT i.id,COALESCE(i.garment_id,'') AS garment_id,COALESCE(i.service_method_id,'') AS service_id,i.item_name,i.service_name,CAST(ROUND(i.quantity) AS INTEGER) AS quantity,\
CAST(ROUND(i.rate*100) AS INTEGER) AS unit_minor,CAST(ROUND(i.line_total*100) AS INTEGER) AS total_minor,\
(SELECT COUNT(*) FROM order_pieces op WHERE op.order_item_id=i.id) AS piece_count,\
(SELECT COUNT(*) FROM order_pieces op JOIN piece_matches m ON m.piece_id=op.id AND m.stage='collection' WHERE op.order_item_id=i.id) AS handed_over \
FROM order_items i WHERE i.order_id=? ORDER BY i.created_at,i.rowid",
    )
    .bind(order)
    .fetch_all(connection)
    .await
    .map_err(db_err)?;
    rows.iter()
        .map(|row| {
            Ok(OrderLine {
                item_id: row.try_get("id").map_err(db_err)?,
                garment_id: row.try_get("garment_id").map_err(db_err)?,
                service_id: row.try_get("service_id").map_err(db_err)?,
                garment: row.try_get("item_name").map_err(db_err)?,
                service: row.try_get("service_name").map_err(db_err)?,
                quantity: row.try_get("quantity").map_err(db_err)?,
                unit_price_minor: row.try_get("unit_minor").map_err(db_err)?,
                line_total_minor: row.try_get("total_minor").map_err(db_err)?,
                piece_count: row.try_get("piece_count").map_err(db_err)?,
                handed_over_count: row.try_get("handed_over").map_err(db_err)?,
            })
        })
        .collect()
}

/// Every payment on an order, oldest first, including voided ones. Each amount is rounded on its own.
async fn payment_rows(p: &SqlitePool, order: &str) -> Result<Vec<PaymentRow>, String> {
    let rows = sqlx::query(
        "SELECT id,recorded_at,method,amount,reference_number,kind,voided_at FROM payments WHERE order_id=? ORDER BY recorded_at,id",
    )
    .bind(order)
    .fetch_all(p)
    .await
    .map_err(db_err)?;
    rows.iter()
        .map(|row| {
            let amount: f64 = row.try_get("amount").map_err(db_err)?;
            let voided_at: Option<String> = row.try_get("voided_at").map_err(db_err)?;
            Ok(PaymentRow {
                id: row.try_get("id").map_err(db_err)?,
                at: row.try_get("recorded_at").map_err(db_err)?,
                method: row.try_get("method").map_err(db_err)?,
                amount_minor: (amount * 100.0).round() as i64,
                reference: row.try_get("reference_number").map_err(db_err)?,
                kind: row.try_get("kind").map_err(db_err)?,
                voided: voided_at.is_some(),
            })
        })
        .collect()
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderSummary {
    pub id: String,
    pub order_number: String,
    pub customer_name: String,
    pub customer_phone: String,
    pub status: String,
    pub received_at: String,
    pub promised_at: Option<String>,
    pub total_minor: i64,
    pub paid_minor: i64,
    pub balance_minor: i64,
    pub piece_count: u32,
    /// The stored `orders.payment_status`.
    pub payment_status: String,
    /// Still in process and promised time has passed (the `overdue` filter's definition).
    pub overdue: bool,
    /// Pieces that get no tag (ironing only).
    pub untagged_count: i64,
    /// Why the order matched the search text, or None when it matched the filter alone.
    pub match_reason: Option<String>,
    /// The lines in short, such as "3 Shirt · Iron, 1 Saree · Dry Clean".
    pub items_text: String,
    /// Pieces already handed to the customer (some, but not all, means part collected).
    pub handed_over_count: u32,
}
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RecordPaymentInput {
    pub amount_minor: i64,
    pub method: String,
    pub reference: Option<String>,
    pub idempotency_key: String,
}

/// One Cash + UPI split. Both amounts are whole paise and must be positive; the writer checks
/// their sum against the latest balance. The two settlements share this one retry key.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RecordSplitPaymentInput {
    pub cash_minor: i64,
    pub upi_minor: i64,
    pub reference: Option<String>,
    pub idempotency_key: String,
}

/// Shop time (IST) as an offset from UTC, in seconds.
const IST_OFFSET_SECONDS: i64 = 19_800;
/// Statuses of an order still being worked on: not ready, collected or cancelled.
const IN_PROCESS_STATUSES: &str =
    "'received','washing','drying','ironing','quality_check','packing'";

/// Every order with the columns the list filters and sorts on. Money is whole paise, rounded per
/// order and per payment. Times are Unix seconds through `strftime('%s')`, which reads every stored
/// shape (`...Z`, `+00:00` and older `YYYY-MM-DD HH:MM:SS`).
const ORDER_ROWS: &str = "SELECT o.id,o.order_number,o.customer_name,o.customer_phone,o.status,o.payment_status,o.received_at,o.expected_ready_at,o.created_at,\
CAST(strftime('%s',o.received_at) AS INTEGER) AS received_epoch,\
CAST(strftime('%s',o.expected_ready_at) AS INTEGER) AS promised_epoch,\
CAST(ROUND(o.total_amount*100) AS INTEGER) AS total_minor,\
COALESCE((SELECT SUM(CAST(ROUND(p.amount*100) AS INTEGER)) FROM payments p WHERE p.order_id=o.id AND p.voided_at IS NULL),0) AS paid_minor,\
(SELECT COUNT(*) FROM order_pieces op WHERE op.order_id=o.id) AS piece_count,\
(SELECT COUNT(*) FROM order_pieces op WHERE op.order_id=o.id AND op.tagged=0) AS untagged_count,\
(SELECT COUNT(*) FROM piece_matches pm WHERE pm.order_id=o.id AND pm.stage='collection') AS handed_over_count,\
COALESCE((SELECT group_concat(t,', ') FROM (SELECT CAST(ROUND(i.quantity) AS INTEGER)||' '||i.item_name||' · '||i.service_name AS t \
FROM order_items i WHERE i.order_id=o.id ORDER BY i.created_at,i.rowid)),'') AS items_text \
FROM orders o WHERE o.trashed_at IS NULL";

/// `ORDER_ROWS` plus the balance, the overdue flag and the search reason (alias `m` in the callers).
/// Reasons are checked in this order: Tag ID, Today's bill, Bill number, Phone, Name. `?1` is the
/// trimmed search text, empty when there is none; `?2` to `?5` are in `ListScope`.
fn order_list_sql() -> String {
    format!(
        "SELECT r.*,r.total_minor-r.paid_minor AS balance_minor,\
CASE WHEN r.status IN ({IN_PROCESS_STATUSES}) AND r.promised_epoch<?6 THEN 1 ELSE 0 END AS overdue,\
CASE WHEN ?1='' THEN NULL \
WHEN EXISTS(SELECT 1 FROM order_pieces tp WHERE tp.order_id=r.id AND tp.short_id=?4) THEN 'Tag ID' \
WHEN r.order_number=?5 THEN 'Today''s bill' \
WHEN r.order_number LIKE ?2 ESCAPE '\\' THEN 'Bill number' \
WHEN r.customer_phone LIKE ?3 ESCAPE '\\' THEN 'Phone' \
WHEN r.customer_name LIKE ?2 ESCAPE '\\' THEN 'Name' END AS match_reason \
FROM ({ORDER_ROWS}) r"
    )
}

/// The order list segments (CONTRACT "Order list segments"). `order_queue_counts` counts the same
/// predicates, so a segment's count is always the length of its filtered list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrderFilter {
    All,
    Ready,
    BalanceDue,
    Overdue,
    InProcess,
    Today,
    /// Not yet fully handed over (and not cancelled), including part-collected orders.
    Open,
    /// Every piece handed over.
    Collected,
    /// Orders received on one shop (IST) day, from the filter text `day:YYYY-MM-DD`.
    Day(chrono::NaiveDate),
}

impl OrderFilter {
    /// `None`, or a blank value, lists every order. Any other unknown value is refused.
    fn parse(text: Option<&str>) -> Result<Self, String> {
        let text = text.map(str::trim).unwrap_or_default();
        if let Some(date) = text.strip_prefix("day:") {
            return chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .map(Self::Day)
                .map_err(|_| "Choose a valid date.".to_string());
        }
        match text {
            "" | "all" => Ok(Self::All),
            "ready" => Ok(Self::Ready),
            "balance_due" => Ok(Self::BalanceDue),
            "overdue" => Ok(Self::Overdue),
            "in_process" => Ok(Self::InProcess),
            "today" => Ok(Self::Today),
            "open" => Ok(Self::Open),
            "collected" => Ok(Self::Collected),
            _ => Err("Unknown order filter.".into()),
        }
    }

    /// Condition over the rows of `order_list_sql`. `?7` and `?8` bound the IST day `[start, end)`.
    fn predicate(self) -> String {
        match self {
            Self::All => "1=1".into(),
            Self::Ready => "m.status='ready'".into(),
            Self::BalanceDue => {
                "m.status NOT IN ('collected','cancelled') AND m.balance_minor>0".into()
            }
            Self::Overdue => "m.overdue=1".into(),
            Self::InProcess => format!("m.status IN ({IN_PROCESS_STATUSES})"),
            Self::Open => "m.status NOT IN ('collected','cancelled')".into(),
            Self::Collected => "m.status='collected'".into(),
            Self::Today | Self::Day(_) => "m.received_epoch>=?7 AND m.received_epoch<?8".into(),
        }
    }

    /// Promised time first for the queues that wait on a promise (nulls last), balance for the
    /// balance queue, newest received first otherwise. Ties fall back to newest created, then id.
    fn order_by(self) -> &'static str {
        match self {
            Self::Ready | Self::Overdue | Self::InProcess => {
                "m.promised_epoch IS NULL,m.promised_epoch,m.created_at DESC,m.id"
            }
            Self::BalanceDue => "m.balance_minor DESC,m.created_at DESC,m.id",
            Self::All | Self::Today | Self::Open | Self::Collected | Self::Day(_) => {
                "m.received_epoch DESC,m.created_at DESC,m.id"
            }
        }
    }
}

/// The values bound into the order list. Typed text reaches SQL only as bound values.
struct ListScope {
    text: String,
    pattern: String,
    phone_pattern: String,
    tag_id: Option<String>,
    todays_bill: Option<String>,
    now: i64,
    day_start: i64,
    day_end: i64,
}

impl ListScope {
    /// The same scope with the day bounds moved to the given shop (IST) day.
    fn on_day(mut self, date: chrono::NaiveDate) -> Self {
        let midnight_utc = date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp();
        self.day_start = midnight_utc - IST_OFFSET_SECONDS;
        self.day_end = self.day_start + 86_400;
        self
    }

    fn new(query: &str, now: chrono::DateTime<Utc>) -> Self {
        let q = query.trim();
        // A typed phone number ("98765 43210", "+91 98765 43210") also matches the stored digits.
        let phone_digits = strip_country_prefix(
            q.chars()
                .filter_map(digit_value)
                .filter_map(|v| char::from_digit(v, 10))
                .collect(),
        );
        let looks_like_phone = phone_digits.len() >= 3
            && q.chars().all(|c| {
                digit_value(c).is_some() || matches!(c, ' ' | '-' | '+' | '.' | '(' | ')')
            });
        // LIKE wildcards typed by the operator are matched literally.
        let pattern = like_contains(q);
        let phone_pattern = if looks_like_phone {
            format!("%{phone_digits}%")
        } else {
            pattern.clone()
        };
        // The IST day that contains `now`, as Unix seconds `[day_start, day_end)`.
        let shop_seconds = now.timestamp() + IST_OFFSET_SECONDS;
        let day_start = shop_seconds.div_euclid(86_400) * 86_400 - IST_OFFSET_SECONDS;
        Self {
            text: q.to_string(),
            pattern,
            phone_pattern,
            tag_id: is_tag_id(q).then(|| q.to_string()),
            todays_bill: todays_bill(q, &ist_day_key(now)),
            now: now.timestamp(),
            day_start,
            day_end: day_start + 86_400,
        }
    }
}

/// A piece tag id: a 7 to 10 digit bill part, a dash, then a 1 to 3 digit position
/// (`2610170001-3`; legacy ids are shorter, such as `2600123-3`).
fn is_tag_id(text: &str) -> bool {
    let Some((bill, position)) = text.split_once('-') else {
        return false;
    };
    let all_digits = |part: &str, len: std::ops::RangeInclusive<usize>| {
        len.contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    all_digits(bill, 7..=10) && all_digits(position, 1..=3)
}

/// Today's bill for a 2 to 4 digit search: the shop day followed by the digits zero-padded to four.
/// "7" is too short; "07" and "0007" both name the bill ending 0007. Digits may be typed in any script.
fn todays_bill(text: &str, today: &str) -> Option<String> {
    let digits = text
        .chars()
        .map(|c| digit_value(c).and_then(|v| char::from_digit(v, 10)))
        .collect::<Option<String>>()?;
    if !(2..=4).contains(&digits.len()) {
        return None;
    }
    let sequence: u32 = digits.parse().ok()?;
    Some(format!("{today}{sequence:04}"))
}

/// Binds the `ListScope` values to `?1` to `?8`, in that order.
fn bind_scope<'q>(
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    scope: &ListScope,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
    query
        .bind(scope.text.clone())
        .bind(scope.pattern.clone())
        .bind(scope.phone_pattern.clone())
        .bind(scope.tag_id.clone())
        .bind(scope.todays_bill.clone())
        .bind(scope.now)
        .bind(scope.day_start)
        .bind(scope.day_end)
}

pub async fn search_orders(
    db: &DatabaseState,
    session: &CounterSession,
    query: &str,
    offset: u32,
    limit: u32,
    filter: Option<&str>,
) -> Result<Vec<OrderSummary>, String> {
    search_orders_at(db, session, query, offset, limit, filter, Utc::now()).await
}

/// `search_orders` as of `now`. The shop day and the overdue test both depend on the clock.
async fn search_orders_at(
    db: &DatabaseState,
    session: &CounterSession,
    query: &str,
    offset: u32,
    limit: u32,
    filter: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<OrderSummary>, String> {
    let _ = actor(session)?;
    if offset > 100_000 || !(1..=100).contains(&limit) {
        return Err("Order search page is out of range.".into());
    }
    let filter = OrderFilter::parse(filter)?;
    // A single character is too broad to be useful, whatever the filter.
    if query.trim().chars().count() == 1 {
        return Ok(Vec::new());
    }
    let scope = ListScope::new(query, now);
    let scope = match filter {
        OrderFilter::Day(date) => scope.on_day(date),
        _ => scope,
    };
    // An exact tag id and today's bill rank first; everything else keeps the filter's order.
    let sql = format!(
        "SELECT m.* FROM ({list}) m WHERE ({pred}) AND (?1='' OR m.match_reason IS NOT NULL) \
         ORDER BY CASE m.match_reason WHEN 'Tag ID' THEN 0 WHEN 'Today''s bill' THEN 1 ELSE 2 END,{order} \
         LIMIT ?9 OFFSET ?10",
        list = order_list_sql(),
        pred = filter.predicate(),
        order = filter.order_by(),
    );
    let rows = bind_scope(sqlx::query(&sql), &scope)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(db.writer_pool()?)
        .await
        .map_err(db_err)?;
    rows.iter().map(order_summary).collect()
}

fn order_summary(row: &sqlx::sqlite::SqliteRow) -> Result<OrderSummary, String> {
    let overdue: i64 = row.try_get("overdue").map_err(db_err)?;
    Ok(OrderSummary {
        id: row.try_get("id").map_err(db_err)?,
        order_number: row.try_get("order_number").map_err(db_err)?,
        customer_name: row.try_get("customer_name").map_err(db_err)?,
        customer_phone: row.try_get("customer_phone").map_err(db_err)?,
        status: row.try_get("status").map_err(db_err)?,
        received_at: row.try_get("received_at").map_err(db_err)?,
        promised_at: row.try_get("expected_ready_at").map_err(db_err)?,
        total_minor: row.try_get("total_minor").map_err(db_err)?,
        paid_minor: row.try_get("paid_minor").map_err(db_err)?,
        balance_minor: row.try_get("balance_minor").map_err(db_err)?,
        piece_count: row.try_get("piece_count").map_err(db_err)?,
        payment_status: row.try_get("payment_status").map_err(db_err)?,
        overdue: overdue == 1,
        untagged_count: row.try_get("untagged_count").map_err(db_err)?,
        match_reason: row.try_get("match_reason").map_err(db_err)?,
        items_text: row.try_get("items_text").map_err(db_err)?,
        handed_over_count: row.try_get("handed_over_count").map_err(db_err)?,
    })
}

/// How many orders sit in each list segment (no search text). Each count is the length of the
/// matching filtered list, and `balance_due_minor` is the sum of those balances.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QueueCounts {
    pub ready: i64,
    pub balance_due: i64,
    pub overdue: i64,
    pub in_process: i64,
    pub today: i64,
    pub all: i64,
    pub balance_due_minor: i64,
    pub open: i64,
    pub collected: i64,
}

pub async fn order_queue_counts(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<QueueCounts, String> {
    order_queue_counts_at(db, session, Utc::now()).await
}

/// `order_queue_counts` as of `now`.
async fn order_queue_counts_at(
    db: &DatabaseState,
    session: &CounterSession,
    now: chrono::DateTime<Utc>,
) -> Result<QueueCounts, String> {
    require_actor(session)?;
    let count = |filter: OrderFilter| {
        format!(
            "COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END),0)",
            filter.predicate()
        )
    };
    let sql = format!(
        "SELECT {} AS c_ready,{} AS c_balance_due,{} AS c_overdue,{} AS c_in_process,{} AS c_today,{} AS c_all,{} AS c_open,{} AS c_collected,\
COALESCE(SUM(CASE WHEN {} THEN m.balance_minor ELSE 0 END),0) AS c_balance_minor FROM ({}) m",
        count(OrderFilter::Ready),
        count(OrderFilter::BalanceDue),
        count(OrderFilter::Overdue),
        count(OrderFilter::InProcess),
        count(OrderFilter::Today),
        count(OrderFilter::All),
        count(OrderFilter::Open),
        count(OrderFilter::Collected),
        OrderFilter::BalanceDue.predicate(),
        order_list_sql(),
    );
    let scope = ListScope::new("", now);
    let row = bind_scope(sqlx::query(&sql), &scope)
        .fetch_one(db.writer_pool()?)
        .await
        .map_err(db_err)?;
    Ok(QueueCounts {
        ready: row.try_get("c_ready").map_err(db_err)?,
        balance_due: row.try_get("c_balance_due").map_err(db_err)?,
        overdue: row.try_get("c_overdue").map_err(db_err)?,
        in_process: row.try_get("c_in_process").map_err(db_err)?,
        today: row.try_get("c_today").map_err(db_err)?,
        all: row.try_get("c_all").map_err(db_err)?,
        balance_due_minor: row.try_get("c_balance_minor").map_err(db_err)?,
        open: row.try_get("c_open").map_err(db_err)?,
        collected: row.try_get("c_collected").map_err(db_err)?,
    })
}

pub async fn get_order(
    db: &DatabaseState,
    session: &CounterSession,
    id: &str,
) -> Result<Option<SavedOrder>, String> {
    let _ = actor(session)?;
    get_saved(db, id).await
}
/// Checks a payment before anything is written. Shared by a stand-alone payment and a payment that is
/// recorded together with a collection.
fn validate_payment_input(input: &RecordPaymentInput) -> Result<(), String> {
    if input.idempotency_key.trim().is_empty() || input.idempotency_key.len() > 100 {
        return Err("A payment submission key is required.".into());
    }
    if input.amount_minor <= 0
        || !matches!(
            input.method.as_str(),
            "cash" | "upi" | "card" | "bank_transfer" | "other"
        )
    {
        return Err("Enter a positive whole-paise payment and a valid method.".into());
    }
    Ok(())
}

/// A split has two positive whole-paise amounts and one retry key. The writer checks the sum
/// against the latest balance, so this only rejects a malformed request.
fn validate_split_payment_input(input: &RecordSplitPaymentInput) -> Result<(), String> {
    if input.idempotency_key.trim().is_empty() || input.idempotency_key.len() > 100 {
        return Err("A payment submission key is required.".into());
    }
    if input.cash_minor <= 0 || input.upi_minor <= 0 {
        return Err("Enter a positive Cash amount and a positive UPI amount.".into());
    }
    input
        .cash_minor
        .checked_add(input.upi_minor)
        .ok_or_else(|| "The split amount is too large.".to_string())?;
    Ok(())
}

/// Fingerprint of a payment's content. A reused request key with a different fingerprint is refused.
fn payment_fingerprint(input: &RecordPaymentInput) -> Result<String, String> {
    let bytes = serde_json::to_vec(&(&input.amount_minor, &input.method, &input.reference))
        .map_err(|e| e.to_string())?;
    Ok(hex(&Sha256::digest(bytes)))
}

/// Fingerprint of a split's two amounts. The methods are fixed, so only the amounts and an
/// optional reference can change what a reused key means.
fn split_payment_fingerprint(input: &RecordSplitPaymentInput) -> Result<String, String> {
    let bytes = serde_json::to_vec(&(
        "split",
        &input.cash_minor,
        &input.upi_minor,
        &input.reference,
    ))
    .map_err(|e| e.to_string())?;
    Ok(hex(&Sha256::digest(bytes)))
}

/// Looks up a payment request key inside a transaction. Returns `true` when this exact payment was
/// already recorded for this order, so the caller must not insert it again. A key that belongs to
/// another order, another payment or a split is refused.
async fn payment_key_recorded_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    order_id: &str,
    request_key: &str,
    hash: &str,
) -> Result<bool, String> {
    if request_key_used_by_split_in_tx(tx, request_key).await? {
        return Err("Payment request key was already used for a different payment.".into());
    }
    let Some(row) = sqlx::query(
        "SELECT order_id,payload_hash FROM counter_payment_requests WHERE request_id=?",
    )
    .bind(request_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    else {
        return Ok(false);
    };
    let prior_order: String = row.try_get("order_id").map_err(db_err)?;
    let prior_hash: String = row.try_get("payload_hash").map_err(db_err)?;
    if prior_order != order_id || prior_hash != hash {
        return Err("Payment request key was already used for a different payment.".into());
    }
    Ok(true)
}

async fn request_key_used_by_split_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request_key: &str,
) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM counter_split_payment_requests WHERE request_id=?",
    )
    .bind(request_key)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(count > 0)
}

/// The split counterpart of [`payment_key_recorded_in_tx`]. A split key must never be shared with
/// a single payment, and a retry must match both the bill and the two amounts.
async fn split_payment_key_recorded_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    order_id: &str,
    request_key: &str,
    hash: &str,
) -> Result<bool, String> {
    let single_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM counter_payment_requests WHERE request_id=?")
            .bind(request_key)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_err)?;
    if single_count > 0 {
        return Err("Payment request key was already used for a different payment.".into());
    }
    let Some(row) = sqlx::query(
        "SELECT order_id,payload_hash FROM counter_split_payment_requests WHERE request_id=?",
    )
    .bind(request_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    else {
        return Ok(false);
    };
    let prior_order: String = row.try_get("order_id").map_err(db_err)?;
    let prior_hash: String = row.try_get("payload_hash").map_err(db_err)?;
    if prior_order != order_id || prior_hash != hash {
        return Err("Payment request key was already used for a different payment.".into());
    }
    Ok(true)
}

/// Money received on an order: non-voided payments, each rounded to paise on its own.
async fn paid_amount_minor(
    connection: &mut sqlx::SqliteConnection,
    order_id: &str,
) -> Result<i64, String> {
    let amounts: Vec<f64> =
        sqlx::query_scalar("SELECT amount FROM payments WHERE order_id=? AND voided_at IS NULL")
            .bind(order_id)
            .fetch_all(connection)
            .await
            .map_err(db_err)?;
    Ok(amounts
        .iter()
        .map(|amount| (amount * 100.0).round() as i64)
        .sum())
}

/// Sets `orders.payment_status` from the order's live payments, inside the caller's transaction.
async fn refresh_payment_status_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    order_id: &str,
    cancelled: bool,
    now: &str,
) -> Result<(), String> {
    let total: f64 = sqlx::query_scalar("SELECT total_amount FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_err)?;
    let paid = paid_amount_minor(tx, order_id).await?;
    let status = derive_payment_status((total * 100.0).round() as i64, paid, cancelled);
    sqlx::query("UPDATE orders SET payment_status=?,updated_at=? WHERE id=?")
        .bind(status)
        .bind(now)
        .bind(order_id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Writes one settlement row. Split payments call this twice inside one transaction so both
/// methods share the bill, operator and timestamp. The caller owns the transaction.
#[allow(clippy::too_many_arguments)] // one parameter per settlement column, matching the insert
async fn insert_payment_row_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    order_id: &str,
    amount_minor: i64,
    method: &str,
    reference: Option<&str>,
    kind: &str,
    now: &str,
) -> Result<String, String> {
    let payment_id = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO payments(id,order_id,amount,method,reference_number,recorded_at,recorded_by,created_at,updated_at,origin_device_id,kind) VALUES(?,?,?,?,?,?,?,?,?,?,?)")
        .bind(&payment_id).bind(order_id).bind(amount_minor as f64/100.0).bind(method).bind(reference).bind(now).bind(actor_id).bind(now).bind(now).bind("counter").bind(kind)
        .execute(&mut **tx).await.map_err(db_err)?;
    Ok(payment_id)
}

/// Writes one payment, its request key, the new payment status and the audit row. The caller has
/// already checked the amount against the balance and owns the transaction.
async fn insert_payment_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    order_id: &str,
    input: &RecordPaymentInput,
    hash: &str,
    kind: &str,
    now: &str,
) -> Result<(), String> {
    let payment_id = insert_payment_row_in_tx(
        tx,
        actor_id,
        order_id,
        input.amount_minor,
        &input.method,
        input.reference.as_deref(),
        kind,
        now,
    )
    .await?;
    sqlx::query("INSERT INTO counter_payment_requests(request_id,order_id,payment_id,payload_hash,created_at) VALUES(?,?,?,?,?)")
        .bind(&input.idempotency_key).bind(order_id).bind(&payment_id).bind(hash).bind(now)
        .execute(&mut **tx).await.map_err(db_err)?;
    refresh_payment_status_in_tx(tx, order_id, false, now).await?;
    audit(tx, actor_id, "payment_recorded", "order", order_id, now).await
}

pub async fn record_payment(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    input: RecordPaymentInput,
) -> Result<SavedOrder, String> {
    let a = actor(session)?;
    validate_payment_input(&input)?;
    let hash = payment_fingerprint(&input)?;
    let p = db.writer_pool()?;
    if let Some(row) =
        sqlx::query("SELECT order_id,payload_hash FROM counter_payment_requests WHERE request_id=?")
            .bind(&input.idempotency_key)
            .fetch_optional(p)
            .await
            .map_err(db_err)?
    {
        let prior_order: String = row.try_get("order_id").map_err(db_err)?;
        let prior_hash: String = row.try_get("payload_hash").map_err(db_err)?;
        if prior_order != order_id || prior_hash != hash {
            return Err("Payment request key was already used for a different payment.".into());
        }
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    if payment_key_recorded_in_tx(&mut tx, order_id, &input.idempotency_key, &hash).await? {
        tx.rollback().await.map_err(db_err)?;
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    let row = sqlx::query("SELECT total_amount,status,trashed_at FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    let total: f64 = row.try_get("total_amount").map_err(db_err)?;
    let status: String = row.try_get("status").map_err(db_err)?;
    if status == "cancelled" {
        return Err("Payments cannot be added to a cancelled order.".into());
    }
    let trashed_at: Option<String> = row.try_get("trashed_at").map_err(db_err)?;
    if trashed_at.is_some() {
        return Err("Payments cannot be added to a trashed order.".into());
    }
    let total_minor = (total * 100.0).round() as i64;
    let paid_minor = paid_amount_minor(&mut tx, order_id).await?;
    if input.amount_minor > total_minor - paid_minor {
        return Err("Payment cannot exceed the outstanding balance.".into());
    }
    let now = Utc::now().to_rfc3339();
    insert_payment_in_tx(&mut tx, &a.id, order_id, &input, &hash, "settlement", &now).await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

/// Records one Cash + UPI split as two settlement rows. Both rows, the split request key, the
/// refreshed payment status and the audit row commit together or not at all. A retry of the same
/// key and amounts returns the bill unchanged; a key used for different content is refused.
pub async fn record_split_payment(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    input: RecordSplitPaymentInput,
) -> Result<SavedOrder, String> {
    let a = actor(session)?;
    validate_split_payment_input(&input)?;
    let hash = split_payment_fingerprint(&input)?;
    let p = db.writer_pool()?;
    if let Some(row) = sqlx::query(
        "SELECT order_id,payload_hash FROM counter_split_payment_requests WHERE request_id=?",
    )
    .bind(&input.idempotency_key)
    .fetch_optional(p)
    .await
    .map_err(db_err)?
    {
        let prior_order: String = row.try_get("order_id").map_err(db_err)?;
        let prior_hash: String = row.try_get("payload_hash").map_err(db_err)?;
        if prior_order != order_id || prior_hash != hash {
            return Err("Payment request key was already used for a different payment.".into());
        }
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    // A key already used by a single payment is a conflict, not a retry.
    let single_key: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM counter_payment_requests WHERE request_id=?")
            .bind(&input.idempotency_key)
            .fetch_one(p)
            .await
            .map_err(db_err)?;
    if single_key > 0 {
        return Err("Payment request key was already used for a different payment.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    if split_payment_key_recorded_in_tx(&mut tx, order_id, &input.idempotency_key, &hash).await? {
        tx.rollback().await.map_err(db_err)?;
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    let row = sqlx::query("SELECT total_amount,status,trashed_at FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    let total: f64 = row.try_get("total_amount").map_err(db_err)?;
    let status: String = row.try_get("status").map_err(db_err)?;
    let trashed_at: Option<String> = row.try_get("trashed_at").map_err(db_err)?;
    if status == "cancelled" {
        return Err("Payments cannot be added to a cancelled order.".into());
    }
    if trashed_at.is_some() {
        return Err("Payments cannot be added to a trashed order.".into());
    }
    let total_minor = (total * 100.0).round() as i64;
    let paid_minor = paid_amount_minor(&mut tx, order_id).await?;
    let split_minor = input
        .cash_minor
        .checked_add(input.upi_minor)
        .ok_or_else(|| "The split amount is too large.".to_string())?;
    if split_minor > total_minor - paid_minor {
        return Err("The split payment cannot exceed the outstanding balance.".into());
    }
    let now = Utc::now().to_rfc3339();
    let cash_payment_id = insert_payment_row_in_tx(
        &mut tx,
        &a.id,
        order_id,
        input.cash_minor,
        "cash",
        input.reference.as_deref(),
        "settlement",
        &now,
    )
    .await?;
    let upi_payment_id = insert_payment_row_in_tx(
        &mut tx,
        &a.id,
        order_id,
        input.upi_minor,
        "upi",
        input.reference.as_deref(),
        "settlement",
        &now,
    )
    .await?;
    sqlx::query("INSERT INTO counter_split_payment_requests(request_id,order_id,cash_payment_id,upi_payment_id,payload_hash,created_at) VALUES(?,?,?,?,?,?)")
        .bind(&input.idempotency_key).bind(order_id).bind(&cash_payment_id).bind(&upi_payment_id).bind(&hash).bind(&now)
        .execute(&mut *tx).await.map_err(db_err)?;
    refresh_payment_status_in_tx(&mut tx, order_id, false, &now).await?;
    audit_details(
        &mut tx,
        &a.id,
        "split_payment_recorded",
        "order",
        order_id,
        &now,
        &serde_json::json!({
            "cashMinor": input.cash_minor,
            "upiMinor": input.upi_minor,
            "cashPaymentId": cash_payment_id,
            "upiPaymentId": upi_payment_id,
        }),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

pub async fn update_order_status(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    next: &str,
) -> Result<SavedOrder, String> {
    let a = actor(session)?;
    if !matches!(
        next,
        "washing" | "drying" | "ironing" | "quality_check" | "packing" | "ready"
    ) {
        return Err("Choose a valid processing status.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    let current: String = sqlx::query_scalar("SELECT status FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    let allowed = match current.as_str() {
        "received" => matches!(
            next,
            "washing" | "drying" | "ironing" | "quality_check" | "packing" | "ready"
        ),
        "washing" => matches!(
            next,
            "drying" | "ironing" | "quality_check" | "packing" | "ready"
        ),
        "drying" => matches!(next, "ironing" | "quality_check" | "packing" | "ready"),
        "ironing" => matches!(next, "quality_check" | "packing" | "ready"),
        "quality_check" => matches!(next, "packing" | "ready"),
        "packing" => next == "ready",
        _ => false,
    };
    if !allowed {
        return Err(format!("Order cannot move from {current} to {next}."));
    }
    let now = Utc::now().to_rfc3339();
    sqlx::query("UPDATE orders SET status=?,updated_at=? WHERE id=?")
        .bind(next)
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    audit(
        &mut tx,
        &a.id,
        "order_status_changed",
        "order",
        order_id,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}
/// Cancel an order that has not been collected: the order is marked cancelled, its payments are
/// voided (the owner hands the money back), unprinted output is dropped, and the reason and the
/// amount to refund are recorded. Administrator only; a collected order cannot be cancelled.
pub async fn cancel_order(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    reason: &str,
) -> Result<SavedOrder, String> {
    let a = require_admin(session, "cancel an order")?;
    let reason = reason.trim();
    if !(3..=200).contains(&reason.chars().count()) {
        return Err("Give a reason of 3 to 200 characters.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    require_admin_in_tx(&mut tx, session, "cancel an order").await?;
    let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    match status.as_str() {
        "collected" => return Err("A collected order cannot be cancelled.".into()),
        "cancelled" => return Err("This order is already cancelled.".into()),
        _ => {}
    }
    let now = Utc::now().to_rfc3339();
    let refund_minor = paid_amount_minor(&mut tx, order_id).await?;
    sqlx::query("UPDATE payments SET voided_at=?,voided_by=?,void_reason=?,updated_at=? WHERE order_id=? AND voided_at IS NULL")
        .bind(&now).bind(&a.id).bind(reason).bind(&now).bind(order_id)
        .execute(&mut *tx).await.map_err(db_err)?;
    sqlx::query("UPDATE orders SET status='cancelled',updated_at=? WHERE id=?")
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    refresh_payment_status_in_tx(&mut tx, order_id, true, &now).await?;
    sqlx::query("UPDATE print_jobs SET state='failed',last_error='The order was cancelled.',updated_at=? WHERE order_id=? AND state='pending' AND skipped=0")
        .bind(&now).bind(order_id)
        .execute(&mut *tx).await.map_err(db_err)?;
    audit_details(
        &mut tx,
        &a.id,
        "order_cancelled",
        "order",
        order_id,
        &now,
        &serde_json::json!({
            "reason": reason,
            "previousStatus": status,
            "refundMinor": refund_minor,
        }),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

/// Hands over a ready order. A `payment` is recorded as a settlement in the same transaction, so the
/// payment and the collection both happen or neither does. Without one, the balance must already be 0.
pub async fn collect_order(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    piece_ids: Vec<String>,
    request_id: &str,
    payment: Option<RecordPaymentInput>,
) -> Result<SavedOrder, String> {
    let a = actor(session)?;
    if request_id.trim().is_empty() || request_id.len() > 100 {
        return Err("A collection submission key is required.".into());
    }
    if let Some(row) =
        sqlx::query("SELECT order_id FROM counter_collection_requests WHERE request_id=?")
            .bind(request_id)
            .fetch_optional(db.writer_pool()?)
            .await
            .map_err(db_err)?
    {
        let existing: String = row.try_get("order_id").map_err(db_err)?;
        if existing != order_id {
            return Err("Collection request key belongs to another order.".into());
        }
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    // A duplicate submission that raced past the check above must see the earlier success.
    if let Some(existing) = sqlx::query_scalar::<_, String>(
        "SELECT order_id FROM counter_collection_requests WHERE request_id=?",
    )
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?
    {
        tx.rollback().await.map_err(db_err)?;
        if existing != order_id {
            return Err("Collection request key belongs to another order.".into());
        }
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    let row = sqlx::query("SELECT status,total_amount FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Order not found.".to_string())?;
    let status: String = row.try_get("status").map_err(db_err)?;
    if status != "ready" {
        return Err("Only ready orders can be collected.".into());
    }
    let total: f64 = row.try_get("total_amount").map_err(db_err)?;
    let total_minor = (total * 100.0).round() as i64;
    let now = Utc::now().to_rfc3339();
    if let Some(payment) = &payment {
        validate_payment_input(payment)?;
        let hash = payment_fingerprint(payment)?;
        // A payment key that is already recorded for this order is a retry: count it once.
        if !payment_key_recorded_in_tx(&mut tx, order_id, &payment.idempotency_key, &hash).await? {
            let outstanding = total_minor - paid_amount_minor(&mut tx, order_id).await?;
            if payment.amount_minor > outstanding {
                return Err("Payment cannot exceed the outstanding balance.".into());
            }
            insert_payment_in_tx(&mut tx, &a.id, order_id, payment, &hash, "settlement", &now)
                .await?;
        }
    }
    let balance = total_minor - paid_amount_minor(&mut tx, order_id).await?;
    if balance > 0 {
        return Err(format!(
            "This order still has {} to pay. Record the payment before handing over the garments.",
            crate::print_layout::format_money(balance)
        ));
    }
    // Matching, the status change and the idempotency record share one transaction, so a failure
    // can never leave a half-collected order behind.
    let result = match_in_tx(&mut tx, &a.id, order_id, "collection", piece_ids).await?;
    if !result.complete {
        return Err("Every order piece must be confirmed for collection first.".into());
    }
    let updated = sqlx::query(
        "UPDATE orders SET status='collected',updated_at=? WHERE id=? AND status='ready'",
    )
    .bind(&now)
    .bind(order_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    if updated.rows_affected() != 1 {
        return Err("The order changed while it was being collected. Try again.".into());
    }
    sqlx::query(
        "INSERT INTO counter_collection_requests(request_id,order_id,created_at) VALUES(?,?,?)",
    )
    .bind(request_id)
    .bind(order_id)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    audit(&mut tx, &a.id, "order_collected", "order", order_id, &now).await?;
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

enum PickupSelection<'a> {
    Lines(&'a [String]),
    Pieces(&'a [String]),
}

/// Hands over every waiting piece of the chosen bill lines.
pub async fn hand_over_items(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    item_ids: &[String],
) -> Result<SavedOrder, String> {
    hand_over(db, session, order_id, PickupSelection::Lines(item_ids)).await
}

/// Hands over specific pieces. Retrying the same IDs cannot hand over more garments.
pub async fn hand_over_pieces(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    piece_ids: &[String],
) -> Result<SavedOrder, String> {
    hand_over(db, session, order_id, PickupSelection::Pieces(piece_ids)).await
}

/// The hand-over that leaves nothing behind needs the whole bill paid and marks it collected.
async fn hand_over(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    selection: PickupSelection<'_>,
) -> Result<SavedOrder, String> {
    let a = actor(session)?;
    let ids = match selection {
        PickupSelection::Lines(ids) | PickupSelection::Pieces(ids) => ids,
    };
    if ids.is_empty() {
        return Err("Choose what the customer is taking.".into());
    }
    let mut tx = db.begin_counter_write().await?;
    let row =
        sqlx::query("SELECT status,total_amount FROM orders WHERE id=? AND trashed_at IS NULL")
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
            .ok_or("Order not found.".to_string())?;
    let status: String = row.try_get("status").map_err(db_err)?;
    if status == "cancelled" {
        return Err("This order was cancelled. Nothing can be handed over.".into());
    }
    let wanted: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let pieces: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT op.id,op.order_item_id,EXISTS(SELECT 1 FROM piece_matches m \
         WHERE m.piece_id=op.id AND m.stage='collection') FROM order_pieces op WHERE op.order_id=?",
    )
    .bind(order_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    match selection {
        PickupSelection::Lines(_) => {
            let lines: Vec<String> =
                sqlx::query_scalar("SELECT id FROM order_items WHERE order_id=?")
                    .bind(order_id)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(db_err)?;
            if wanted.iter().any(|id| !lines.iter().any(|line| line == id)) {
                return Err("That line is not on this bill.".into());
            }
        }
        PickupSelection::Pieces(_)
            if wanted
                .iter()
                .any(|id| !pieces.iter().any(|(piece, _, _)| piece == id)) =>
        {
            return Err("That garment is not on this bill.".into());
        }
        PickupSelection::Pieces(_) => {}
    }
    if status == "collected" {
        tx.rollback().await.map_err(db_err)?;
        return get_saved(db, order_id)
            .await?
            .ok_or("Order not found.".into());
    }
    // Pieces still at the shop, and which of them go now.
    let mut waiting = 0;
    let mut going = Vec::new();
    for (piece, item, handed_over) in pieces {
        if handed_over {
            continue;
        }
        waiting += 1;
        let key = match selection {
            PickupSelection::Lines(_) => &item,
            PickupSelection::Pieces(_) => &piece,
        };
        if wanted.contains(key.as_str()) {
            going.push(piece);
        }
    }
    let now = Utc::now().to_rfc3339();
    let last = going.len() == waiting;
    if last {
        let total: f64 = row.try_get("total_amount").map_err(db_err)?;
        let balance = (total * 100.0).round() as i64 - paid_amount_minor(&mut tx, order_id).await?;
        if balance > 0 {
            return Err(format!(
                "This order still has {} to pay. Take the payment before the last items go.",
                crate::print_layout::format_money(balance)
            ));
        }
    }
    for piece in &going {
        sqlx::query("INSERT OR IGNORE INTO piece_matches(id,order_id,piece_id,stage,matched_by,matched_at) VALUES(?,?,?,'collection',?,?)")
            .bind(Uuid::new_v4().to_string()).bind(order_id).bind(piece).bind(&a.id).bind(&now)
            .execute(&mut *tx).await.map_err(db_err)?;
    }
    if last {
        sqlx::query("UPDATE orders SET status='collected',updated_at=? WHERE id=?")
            .bind(&now)
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        // When it was collected, read by the order page and the reports.
        sqlx::query(
            "INSERT OR IGNORE INTO counter_collection_requests(request_id,order_id,created_at) VALUES(?,?,?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(order_id)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    }
    if !going.is_empty() {
        let details = serde_json::json!({ "pieces": going.len(), "collected": last });
        audit_details(
            &mut tx,
            &a.id,
            "items_handed_over",
            "order",
            order_id,
            &now,
            &details,
        )
        .await?;
    }
    tx.commit().await.map_err(db_err)?;
    get_saved(db, order_id)
        .await?
        .ok_or("Order not found.".into())
}

async fn pieces_for(p: &SqlitePool, order: &str) -> Result<Vec<Piece>, String> {
    let mut connection = p.acquire().await.map_err(db_err)?;
    pieces_for_conn(&mut connection, order).await
}

async fn pieces_for_conn(
    connection: &mut sqlx::SqliteConnection,
    order: &str,
) -> Result<Vec<Piece>, String> {
    let rows=sqlx::query("SELECT p.id,p.order_item_id,p.short_id,p.garment_id,p.garment_snapshot,p.service_snapshot,p.position,p.total,p.tagged,EXISTS(SELECT 1 FROM piece_matches m WHERE m.piece_id=p.id AND m.stage='packing') AS packing_matched,EXISTS(SELECT 1 FROM piece_matches m WHERE m.piece_id=p.id AND m.stage='collection') AS collection_matched FROM order_pieces p WHERE p.order_id=? ORDER BY p.position")
        .bind(order).fetch_all(&mut *connection).await.map_err(db_err)?;
    rows.iter()
        .map(|r| {
            let packing = r.try_get::<i64, _>("packing_matched").map_err(db_err)? == 1;
            let collection = r.try_get::<i64, _>("collection_matched").map_err(db_err)? == 1;
            Ok(Piece {
                tagged: r.try_get::<i64, _>("tagged").map_err(db_err)? == 1,
                id: r.try_get("id").map_err(db_err)?,
                item_id: r.try_get("order_item_id").map_err(db_err)?,
                short_id: r.try_get("short_id").map_err(db_err)?,
                garment_id: r.try_get("garment_id").map_err(db_err)?,
                garment: r.try_get("garment_snapshot").map_err(db_err)?,
                service: r.try_get("service_snapshot").map_err(db_err)?,
                position: r.try_get("position").map_err(db_err)?,
                total: r.try_get("total").map_err(db_err)?,
                matched: packing || collection,
                packing_matched: packing,
                collection_matched: collection,
            })
        })
        .collect()
}

async fn jobs_for(p: &SqlitePool, order: Option<&str>) -> Result<Vec<PrintJob>, String> {
    let rows = if let Some(order) = order {
        sqlx::query("SELECT j.id,j.kind,CASE WHEN j.skipped=1 THEN 'skipped' ELSE j.state END AS state,j.printer_id,j.os_job_id,j.last_error,j.order_id,o.order_number FROM print_jobs j JOIN orders o ON o.id=j.order_id WHERE j.order_id=? ORDER BY j.created_at")
            .bind(order).fetch_all(p).await.map_err(db_err)?
    } else {
        sqlx::query("SELECT j.id,j.kind,CASE WHEN j.skipped=1 THEN 'skipped' ELSE j.state END AS state,j.printer_id,j.os_job_id,j.last_error,j.order_id,o.order_number FROM print_jobs j JOIN orders o ON o.id=j.order_id ORDER BY CASE WHEN j.skipped=0 AND j.state IN ('pending','submitting','failed','uncertain') THEN 0 ELSE 1 END, j.created_at DESC LIMIT 200")
            .fetch_all(p).await.map_err(db_err)?
    };
    rows.iter()
        .map(|r| {
            Ok(PrintJob {
                id: r.try_get("id").map_err(db_err)?,
                kind: r.try_get("kind").map_err(db_err)?,
                state: r.try_get("state").map_err(db_err)?,
                printer_id: r.try_get("printer_id").map_err(db_err)?,
                os_job_id: r.try_get("os_job_id").map_err(db_err)?,
                last_error: r.try_get("last_error").map_err(db_err)?,
                order_id: r.try_get("order_id").map_err(db_err)?,
                order_number: r.try_get("order_number").map_err(db_err)?,
            })
        })
        .collect()
}

pub async fn pieces(
    db: &DatabaseState,
    session: &CounterSession,
    order: &str,
) -> Result<Vec<Piece>, String> {
    let _ = actor(session)?;
    pieces_for(db.writer_pool()?, order).await
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchResult {
    pub matched_count: usize,
    pub expected_count: usize,
    pub missing_ids: Vec<String>,
    pub duplicate_ids: Vec<String>,
    pub wrong_order_ids: Vec<String>,
    pub complete: bool,
}
pub async fn match_pieces(
    db: &DatabaseState,
    session: &CounterSession,
    order: &str,
    stage: &str,
    ids: Vec<String>,
) -> Result<MatchResult, String> {
    let a = actor(session)?;
    let mut tx = db.begin_counter_write().await?;
    // A closed order's checklists are final: the packing and collection records must not change.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM orders WHERE id=?")
        .bind(order)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
    match status.as_deref() {
        Some("cancelled") => return Err("This order is cancelled.".into()),
        Some("collected") => return Err("This order has already been collected.".into()),
        _ => {}
    }
    let result = match_in_tx(&mut tx, &a.id, order, stage, ids).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(result)
}

/// Replace the checklist for one stage and report what is missing, duplicated or foreign.
async fn match_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor_id: &str,
    order: &str,
    stage: &str,
    ids: Vec<String>,
) -> Result<MatchResult, String> {
    if !matches!(stage, "packing" | "collection") {
        return Err("Choose packing or collection checklist.".into());
    }
    let expected = pieces_for_conn(tx, order).await?;
    if expected.is_empty() {
        return Err("Order has no individually tracked pieces.".into());
    }
    let mut by_input = std::collections::HashMap::new();
    for piece in &expected {
        by_input.insert(piece.id.clone(), piece.id.clone());
        by_input.insert(piece.short_id.clone(), piece.id.clone());
    }
    let mut seen = std::collections::HashSet::new();
    let mut resolved = std::collections::HashSet::new();
    let mut duplicates = Vec::new();
    let mut wrong = Vec::new();
    for id in &ids {
        if let Some(canonical) = by_input.get(id) {
            if !seen.insert(canonical.clone()) {
                duplicates.push(id.clone());
            } else {
                resolved.insert(canonical.clone());
            }
        } else {
            wrong.push(id.clone());
        }
    }
    sqlx::query("DELETE FROM piece_matches WHERE order_id=? AND stage=?")
        .bind(order)
        .bind(stage)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    let now = Utc::now().to_rfc3339();
    for id in &resolved {
        sqlx::query("INSERT INTO piece_matches(id,order_id,piece_id,stage,matched_by,matched_at) VALUES(?,?,?,?,?,?)")
            .bind(Uuid::new_v4().to_string()).bind(order).bind(id).bind(stage).bind(actor_id).bind(&now)
            .execute(&mut **tx).await.map_err(db_err)?;
    }
    let missing = expected
        .iter()
        .filter(|piece| !resolved.contains(&piece.id))
        .map(|piece| piece.short_id.clone())
        .collect::<Vec<_>>();
    let complete = missing.is_empty() && wrong.is_empty() && duplicates.is_empty();
    audit(tx, actor_id, "pieces_matched", stage, order, &now).await?;
    Ok(MatchResult {
        matched_count: resolved.len(),
        expected_count: expected.len(),
        missing_ids: missing,
        duplicate_ids: duplicates,
        wrong_order_ids: wrong,
        complete,
    })
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesInput {
    pub bill_printer_id: String,
    pub tag_printer_id: String,
}
pub async fn get_profiles(
    db: &DatabaseState,
    session: &CounterSession,
) -> Result<Option<ProfilesInput>, String> {
    let _ = actor(session)?;
    let rows = sqlx::query("SELECT kind,printer_id FROM printer_profiles")
        .fetch_all(db.writer_pool()?)
        .await
        .map_err(db_err)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut bill = String::new();
    let mut tags = String::new();
    for r in rows {
        let k: String = r.try_get("kind").map_err(db_err)?;
        let v: String = r.try_get("printer_id").map_err(db_err)?;
        if k == "bill" {
            bill = v
        } else if k == "tags" {
            tags = v
        }
    }
    if bill.is_empty() || tags.is_empty() {
        return Ok(None);
    }
    Ok(Some(ProfilesInput {
        bill_printer_id: bill,
        tag_printer_id: tags,
    }))
}
pub async fn set_profiles(
    db: &DatabaseState,
    session: &CounterSession,
    input: ProfilesInput,
) -> Result<(), String> {
    let a = actor(session)?;
    if a.role != "admin" {
        return Err("Administrator access is required to configure printers.".into());
    }
    if input.bill_printer_id == input.tag_printer_id {
        return Err("Choose different printers for bills and for tags.".into());
    }
    let available = crate::printing::enumerate_printers()
        .await
        .map_err(|e| e.to_string())?;
    for id in [&input.bill_printer_id, &input.tag_printer_id] {
        if !available.iter().any(|p| p.id == *id && p.is_available) {
            return Err(format!("Selected printer is not available: {id}"));
        }
    }
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin_counter_write().await?;
    require_admin_in_tx(&mut tx, session, "configure printers").await?;
    for (kind, id) in [
        ("bill", input.bill_printer_id),
        ("tags", input.tag_printer_id),
    ] {
        sqlx::query("INSERT INTO printer_profiles(kind,printer_id,updated_at,updated_by) VALUES(?,?,?,?) ON CONFLICT(kind) DO UPDATE SET printer_id=excluded.printer_id,updated_at=excluded.updated_at,updated_by=excluded.updated_by")
   .bind(kind).bind(id).bind(&now).bind(&a.id).execute(&mut *tx).await.map_err(db_err)?;
    }
    audit(
        &mut tx,
        &a.id,
        "printer_profiles_updated",
        "printer",
        "profiles",
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)
}
pub async fn list_jobs(
    db: &DatabaseState,
    session: &CounterSession,
    order: Option<&str>,
) -> Result<Vec<PrintJob>, String> {
    let _ = actor(session)?;
    jobs_for(db.writer_pool()?, order).await
}
pub async fn enumerate_printers(
    session: &CounterSession,
) -> Result<Vec<crate::printing::PrinterInfo>, String> {
    let _ = actor(session)?;
    crate::printing::enumerate_printers()
        .await
        .map_err(|e| e.to_string())
}
pub async fn dispatch_jobs(
    db: &DatabaseState,
    session: &CounterSession,
    order: &str,
) -> Result<Vec<PrintJob>, String> {
    dispatch_jobs_filter(db, session, order, None).await
}
async fn dispatch_jobs_filter(
    db: &DatabaseState,
    session: &CounterSession,
    order: &str,
    only_job: Option<&str>,
) -> Result<Vec<PrintJob>, String> {
    let a = actor(session)?;
    let p = db.writer_pool()?;
    let ids: Vec<String> = if let Some(job_id) = only_job {
        sqlx::query_scalar(
            "SELECT id FROM print_jobs WHERE order_id=? AND id=? AND state='pending' AND skipped=0",
        )
        .bind(order)
        .bind(job_id)
        .fetch_all(p)
        .await
        .map_err(db_err)?
    } else {
        sqlx::query_scalar(
            "SELECT id FROM print_jobs WHERE order_id=? AND state='pending' AND skipped=0 ORDER BY kind",
        )
        .bind(order)
        .fetch_all(p)
        .await
        .map_err(db_err)?
    };
    if ids.is_empty() {
        return jobs_for(p, Some(order)).await;
    }
    let profiles = get_profiles(db, session)
        .await?
        .ok_or("Configure both bill and tag printers in Admin settings.")?;
    for id in ids {
        let now = Utc::now().to_rfc3339();
        let mut tx = db.begin_counter_write().await?;
        let row = sqlx::query(
            "SELECT kind,payload_json FROM print_jobs WHERE id=? AND state='pending' AND skipped=0",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            tx.rollback().await.map_err(db_err)?;
            continue;
        };
        let kind: String = row.try_get("kind").map_err(db_err)?;
        let payload: String = row.try_get("payload_json").map_err(db_err)?;
        let doc: crate::printing::PrintDocument = match serde_json::from_str(&payload) {
            Ok(doc) => doc,
            Err(error) => {
                // Nothing can ever be printed from this job; fail it visibly rather than leaving it
                // claimed forever.
                sqlx::query("UPDATE print_jobs SET state='failed',last_error=?,updated_at=? WHERE id=? AND state='pending'")
                    .bind(format!("The saved print document is unreadable: {error}"))
                    .bind(&now)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                tx.commit().await.map_err(db_err)?;
                continue;
            }
        };
        let printer = if kind == "bill" {
            profiles.bill_printer_id.clone()
        } else {
            profiles.tag_printer_id.clone()
        };
        let attempt = Uuid::new_v4().to_string();
        let updated=sqlx::query("UPDATE print_jobs SET state='submitting',printer_id=?,updated_at=? WHERE id=? AND state='pending'").bind(&printer).bind(&now).bind(&id).execute(&mut *tx).await.map_err(db_err)?;
        if updated.rows_affected() != 1 {
            tx.rollback().await.map_err(db_err)?;
            continue;
        }
        sqlx::query("INSERT INTO print_job_attempts(id,print_job_id,attempted_at,state) VALUES(?,?,?,'submitting')").bind(&attempt).bind(&id).bind(&now).execute(&mut *tx).await.map_err(db_err)?;
        audit(
            &mut tx,
            &a.id,
            "print_dispatch_started",
            "print_job",
            &id,
            &now,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        let result = crate::printing::submit_document(crate::printing::SubmitDocumentRequest {
            printer_id: printer.clone(),
            document: doc,
        })
        .await;
        let (state, os, error) = match result {
            Ok(receipt) => {
                let state = match receipt.certainty {
                    crate::printing::SubmissionCertainty::Accepted => "submitted",
                    crate::printing::SubmissionCertainty::Uncertain => "uncertain",
                };
                let error = if state == "uncertain" {
                    receipt.detail.or_else(|| {
                        Some(
                            "Operating system accepted submission but paper output is uncertain."
                                .to_string(),
                        )
                    })
                } else {
                    receipt.detail
                };
                (state, receipt.os_job_id, error)
            }
            Err(e) => {
                let uncertain = matches!(e, crate::printing::PrintError::Uncertain(_));
                (
                    if uncertain { "uncertain" } else { "failed" },
                    None,
                    Some(e.to_string()),
                )
            }
        };
        let finished = Utc::now().to_rfc3339();
        let mut tx = db.begin_counter_write().await?;
        sqlx::query("UPDATE print_jobs SET state=?,os_job_id=?,last_error=?,updated_at=? WHERE id=? AND state='submitting'").bind(state).bind(os.clone()).bind(error.clone()).bind(&finished).bind(&id).execute(&mut *tx).await.map_err(db_err)?;
        sqlx::query(
            "UPDATE print_job_attempts SET state=?,os_job_id=?,error=?,finished_at=? WHERE id=?",
        )
        .bind(state)
        .bind(os)
        .bind(error)
        .bind(&finished)
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        audit(
            &mut tx,
            &a.id,
            "print_dispatch_finished",
            "print_job",
            &id,
            &finished,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
    }
    jobs_for(p, Some(order)).await
}
pub async fn dispatch_job(
    db: &DatabaseState,
    session: &CounterSession,
    job_id: &str,
) -> Result<PrintJob, String> {
    let _ = actor(session)?;
    let p = db.writer_pool()?;
    let order: String = sqlx::query_scalar("SELECT order_id FROM print_jobs WHERE id=?")
        .bind(job_id)
        .fetch_optional(p)
        .await
        .map_err(db_err)?
        .ok_or("Print job not found.".to_string())?;
    dispatch_jobs_filter(db, session, &order, Some(job_id)).await?;
    jobs_for(p, Some(&order))
        .await?
        .into_iter()
        .find(|job| job.id == job_id)
        .ok_or("Print job not found.".into())
}
pub async fn retry_job(
    db: &DatabaseState,
    session: &CounterSession,
    job_id: &str,
    confirm_uncertain: bool,
) -> Result<PrintJob, String> {
    let a = actor(session)?;
    let p = db.writer_pool()?;
    // The state is checked and changed inside one transaction, and the change only applies to a
    // job that is still failed or uncertain. Two quick clicks on Retry therefore cannot both
    // succeed, and a job that is already printing can never be put back in the queue.
    let mut tx = db.begin_counter_write().await?;
    let row = sqlx::query("SELECT state,order_id FROM print_jobs WHERE id=?")
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or("Print job not found.")?;
    let state: String = row.try_get("state").map_err(db_err)?;
    let order_id: String = row.try_get("order_id").map_err(db_err)?;
    if state == "uncertain" && !confirm_uncertain {
        return Err(
            "Inspect the printer output, then explicitly confirm before retrying an uncertain job."
                .into(),
        );
    }
    if !matches!(state.as_str(), "failed" | "uncertain") {
        return Err("Only failed or explicitly confirmed uncertain jobs can be retried.".into());
    }
    let now = Utc::now().to_rfc3339();
    let reset = sqlx::query("UPDATE print_jobs SET state='pending',last_error=NULL,os_job_id=NULL,updated_at=? WHERE id=? AND state IN ('failed','uncertain')").bind(&now).bind(job_id).execute(&mut *tx).await.map_err(db_err)?;
    if reset.rows_affected() != 1 {
        return Err("This print job just changed. Refresh the list and check its state.".into());
    }
    audit(
        &mut tx,
        &a.id,
        "print_retry_queued",
        "print_job",
        job_id,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    dispatch_jobs_filter(db, session, &order_id, Some(job_id)).await?;
    jobs_for(p, Some(&order_id))
        .await?
        .into_iter()
        .find(|job| job.id == job_id)
        .ok_or("Print job not found.".into())
}
/// The bill as it prints: the shop header, the customer, one row per line of the quote, and the money.
/// Used both for a saved order and for the preview of an order that is still being taken.
fn bill_document(
    header: crate::printing::BillHeader,
    order_number: &str,
    now: chrono::DateTime<Utc>,
    quote: &Quote,
    customer_name: &str,
    customer_phone: &str,
    paid_minor: i64,
) -> Result<crate::printing::BillDocument, String> {
    Ok(crate::printing::BillDocument {
        header,
        order_number: order_number.into(),
        created_at_ist: ist_time(now),
        promised_at_ist: ist_time(
            chrono::DateTime::parse_from_rfc3339(&quote.promised_at)
                .map_err(|e| e.to_string())?
                .with_timezone(&Utc),
        ),
        customer_name: customer_name.into(),
        customer_phone: customer_phone.into(),
        items: quote
            .lines
            .iter()
            .map(|x| crate::printing::BillItem {
                garment: x.garment.clone(),
                service: x.service.clone(),
                quantity: x.quantity,
                unit_price_minor: x.unit_price_minor,
                line_total_minor: x.line_total_minor,
            })
            .collect(),
        subtotal_minor: quote.subtotal_minor,
        // A discount partly given by hand is not a percentage of the subtotal, so the bill says just
        // "Discount" for it.
        discount_percent_bp: if quote.manual_discount_minor > 0 {
            0
        } else {
            quote.discount_percent_bp
        },
        discount_minor: quote.discount_minor,
        paid_minor,
        balance_minor: quote.total_minor - paid_minor,
        physical_piece_count: quote.piece_count,
    })
}

/// The bill of an order that has not been saved yet, laid out as it would print. Nothing is stored:
/// the order number is a placeholder and nothing has been paid yet.
pub async fn preview_draft_bill(
    db: &DatabaseState,
    session: &CounterSession,
    input: &OrderInput,
) -> Result<crate::printing::BillPreview, String> {
    let _ = actor(session)?;
    let pool = db.writer_pool()?;
    let now = Utc::now();
    let quote = quote_at(pool, input, now).await?;
    let phone = normalize_phone(&input.customer.phone)?;
    let mut tx = pool.begin().await.map_err(db_err)?;
    let header = crate::shop_settings::load_for_order(&mut tx)
        .await?
        .bill_header();
    tx.rollback().await.map_err(db_err)?;
    let bill = bill_document(
        header,
        "NOT SAVED YET",
        now,
        &quote,
        input.customer.name.trim(),
        &phone,
        0,
    )?;
    crate::printing::preview_bill(&bill).map_err(|e| e.to_string())
}

/// The bill of a saved order as a reprint would print it now: the saved document, with the money
/// received so far.
pub async fn preview_order_bill(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
) -> Result<crate::printing::BillPreview, String> {
    let _ = actor(session)?;
    let p = db.writer_pool()?;
    let payload: String = sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE order_id=? AND kind='bill' AND source_job_id IS NULL ORDER BY created_at DESC LIMIT 1")
        .bind(order_id)
        .fetch_optional(p)
        .await
        .map_err(db_err)?
        .ok_or("Saved print document not found.")?;
    let mut document: crate::printing::PrintDocument = serde_json::from_str(&payload)
        .map_err(|e| format!("Saved print document is invalid: {e}"))?;
    let crate::printing::PrintDocument::Bill(bill) = &mut document else {
        return Err("Saved bill document has the wrong format.".into());
    };
    let (paid_minor, total_minor) = live_payment_totals(p, order_id).await?;
    bill.paid_minor = paid_minor;
    bill.balance_minor = total_minor - paid_minor;
    crate::printing::preview_bill(bill).map_err(|e| e.to_string())
}
/// Money received on an order right now (voided payments excluded) and the order total, in paise.
/// Each payment is rounded on its own so the total is never a float sum.
async fn live_payment_totals(p: &SqlitePool, order_id: &str) -> Result<(i64, i64), String> {
    let amounts: Vec<f64> =
        sqlx::query_scalar("SELECT amount FROM payments WHERE order_id=? AND voided_at IS NULL")
            .bind(order_id)
            .fetch_all(p)
            .await
            .map_err(db_err)?;
    let paid: i64 = amounts
        .iter()
        .map(|amount| (amount * 100.0).round() as i64)
        .sum();
    let total: f64 = sqlx::query_scalar("SELECT total_amount FROM orders WHERE id=?")
        .bind(order_id)
        .fetch_one(p)
        .await
        .map_err(db_err)?;
    Ok((paid, (total * 100.0).round() as i64))
}
pub async fn reprint_output(
    db: &DatabaseState,
    session: &CounterSession,
    order_id: &str,
    kind: &str,
    piece_ids: Vec<String>,
    request_id: &str,
) -> Result<PrintJob, String> {
    let a = actor(session)?;
    if !matches!(kind, "bill" | "tags") {
        return Err("Choose a bill or tags output.".into());
    }
    if request_id.trim().is_empty() || request_id.len() > 100 {
        return Err("A valid reprint request key is required.".into());
    }
    let p = db.writer_pool()?;
    let mut canonical_piece_ids = piece_ids.clone();
    canonical_piece_ids.sort();
    let request_hash = hex(&Sha256::digest(
        serde_json::to_vec(&(order_id, kind, canonical_piece_ids)).map_err(|e| e.to_string())?,
    ));
    if let Some(row) = sqlx::query(
        "SELECT id,order_id,kind,reprint_payload_hash FROM print_jobs WHERE reprint_request_id=?",
    )
    .bind(request_id)
    .fetch_optional(p)
    .await
    .map_err(db_err)?
    {
        let existing_order: String = row.try_get("order_id").map_err(db_err)?;
        let existing_kind: String = row.try_get("kind").map_err(db_err)?;
        let existing_hash: Option<String> = row.try_get("reprint_payload_hash").map_err(db_err)?;
        if existing_order != order_id
            || existing_kind != kind
            || existing_hash.as_deref() != Some(request_hash.as_str())
        {
            return Err("Reprint request key is already used for another output.".into());
        }
        let existing_id: String = row.try_get("id").map_err(db_err)?;
        return jobs_for(p, Some(order_id))
            .await?
            .into_iter()
            .find(|job| job.id == existing_id)
            .ok_or("Print job not found.".into());
    }
    let source = sqlx::query("SELECT id,payload_json FROM print_jobs WHERE order_id=? AND kind=? AND source_job_id IS NULL ORDER BY created_at DESC LIMIT 1")
        .bind(order_id).bind(kind).fetch_optional(p).await.map_err(db_err)?.ok_or(if kind == "tags" {
            "This order has no tags to reprint."
        } else {
            "Saved print document not found."
        })?;
    let source_id: String = source.try_get("id").map_err(db_err)?;
    let payload: String = source.try_get("payload_json").map_err(db_err)?;
    let mut document: crate::printing::PrintDocument = serde_json::from_str(&payload)
        .map_err(|e| format!("Saved print document is invalid: {e}"))?;
    if kind == "bill" {
        if !piece_ids.is_empty() {
            return Err("Bills are reprinted as a complete document.".into());
        }
        // The payment block reflects the money received now, not when the bill was first saved.
        let crate::printing::PrintDocument::Bill(bill) = &mut document else {
            return Err("Saved bill document has the wrong format.".into());
        };
        let (paid_minor, total_minor) = live_payment_totals(p, order_id).await?;
        bill.paid_minor = paid_minor;
        bill.balance_minor = total_minor - paid_minor;
    } else {
        if piece_ids.is_empty() {
            return Err("Select at least one garment tag to reprint.".into());
        }
        let crate::printing::PrintDocument::Tags(tags) = &mut document else {
            return Err("Saved tag document has the wrong format.".into());
        };
        let requested: std::collections::HashSet<&str> =
            piece_ids.iter().map(String::as_str).collect();
        if requested.len() != piece_ids.len()
            || !tags
                .pieces
                .iter()
                .any(|p| requested.contains(p.piece_id.as_str()))
            || requested
                .iter()
                .any(|id| !tags.pieces.iter().any(|p| p.piece_id == **id))
        {
            return Err("Selected tag IDs must be unique pieces from this order.".into());
        }
        tags.pieces
            .retain(|p| requested.contains(p.piece_id.as_str()));
    }
    let now = Utc::now().to_rfc3339();
    let id = Uuid::new_v4().to_string();
    let mut tx = db.begin_counter_write().await?;
    sqlx::query("INSERT INTO print_jobs(id,order_id,kind,state,payload_json,created_at,updated_at,source_job_id,reprint_request_id,reprint_payload_hash) VALUES(?,?,?,'pending',?,?,?,?,?,?)")
        .bind(&id).bind(order_id).bind(kind).bind(serde_json::to_string(&document).map_err(|e| e.to_string())?).bind(&now).bind(&now).bind(&source_id).bind(request_id).bind(request_hash).execute(&mut *tx).await.map_err(db_err)?;
    audit(
        &mut tx,
        &a.id,
        "print_reprint_queued",
        "print_job",
        &id,
        &now,
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    jobs_for(p, Some(order_id))
        .await?
        .into_iter()
        .find(|job| job.id == id)
        .ok_or("Print job not found.".into())
}

pub async fn recover_submitting(db: &DatabaseState) -> Result<(), String> {
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin_counter_write().await?;
    sqlx::query("UPDATE print_job_attempts SET state='uncertain',error='Application ended during submission; inspect output before retrying.',finished_at=? WHERE state='submitting'").bind(&now).execute(&mut *tx).await.map_err(db_err)?;
    sqlx::query("UPDATE print_jobs SET state='uncertain',last_error='Application ended during submission; inspect output before retrying.',updated_at=? WHERE state='submitting'").bind(now).execute(&mut *tx).await.map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(())
}

/// Customers matching what the counter typed: a mobile number prefix when the text has digits
/// only, otherwise a part of the name (any case, extra spaces ignored).
pub async fn search_customers(
    db: &DatabaseState,
    session: &CounterSession,
    query: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let _ = actor(session)?;
    let by_name = query.chars().any(char::is_alphabetic);
    let (sql, pattern) = if by_name {
        let key = name_key(query);
        if key.chars().count() < 2 {
            return Ok(Vec::new());
        }
        // `%`, `_` and the escape character are searched literally, not as wildcards.
        let escaped = key
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        (
            "SELECT id,name,phone,address FROM customers WHERE lower(name) LIKE ? ESCAPE '\\' ORDER BY name LIMIT 20",
            format!("%{escaped}%"),
        )
    } else {
        // Typed digits are compared as plain ASCII digits whatever script or spacing was used.
        let digits: String = query
            .chars()
            .filter_map(digit_value)
            .filter_map(|v| char::from_digit(v, 10))
            .collect();
        if digits.len() < 2 {
            return Ok(Vec::new());
        }
        (
            "SELECT id,name,phone,address FROM customers WHERE phone LIKE ? ORDER BY name LIMIT 20",
            format!("{digits}%"),
        )
    };
    let rows = sqlx::query(sql)
        .bind(pattern)
        .fetch_all(db.writer_pool()?)
        .await
        .map_err(db_err)?;
    Ok(rows.iter().map(row_value).collect())
}

#[cfg(test)]
mod counter_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn fixture_path() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "counter-domain-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path.join("counter.db")
    }
    async fn admin_fixture(db: &DatabaseState) -> CounterSession {
        let p = db.writer_pool().unwrap();
        for (id, role) in [("fixture-admin", "admin"), ("fixture-staff", "staff")] {
            // Orders reference local_users, as they do for real staff created by create_staff.
            sqlx::query("INSERT INTO local_users(id,full_name,pin_hash,pin_salt,role,created_at,updated_at) VALUES(?,?,'x','x','admin',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)")
                .bind(id).bind(id).execute(p).await.unwrap();
            sqlx::query("INSERT INTO counter_accounts(id,full_name,pin_hash,pin_salt,role,active,created_at,updated_at) VALUES(?,?,'x','x',?,1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)")
                .bind(id).bind(id).bind(role).execute(p).await.unwrap();
        }
        let session = CounterSession::default();
        session
            .set(SessionActor {
                id: "fixture-admin".into(),
                role: "admin".into(),
            })
            .unwrap();
        session
    }
    fn order_input(quantity: u32) -> OrderInput {
        OrderInput {
            customer: CustomerInput {
                name: "Fixture Customer".into(),
                phone: "9990000000".into(),
                customer_id: None,
                address: None,
            },
            items: vec![LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-wash".into(),
                quantity,
                unit_price_override_minor: None,
            }],
            manual_discount_minor: None,
        }
    }
    #[test]
    fn v1_upgrade_preserves_existing_admin_and_migrates_pin_on_first_login() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(&path)
                        .create_if_missing(true)
                        .foreign_keys(true),
                )
                .await
                .unwrap();
            sqlx::raw_sql(include_str!("../migrations/001_initial_schema.sql"))
                .execute(&pool)
                .await
                .unwrap();
            let old_hash = legacy_hash("2468", "legacy-salt");
            sqlx::query("INSERT INTO local_users(id,full_name,pin_hash,pin_salt,role,created_at,updated_at) VALUES('legacy-admin','Laundry Owner',?,'legacy-salt','admin','2024-01-01','2024-01-01')").bind(&old_hash).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO app_settings(key,value,updated_at) VALUES('legacy-record','preserve-me','2024-01-01')").execute(&pool).await.unwrap();
            sqlx::query("PRAGMA user_version=1")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
            let db = DatabaseState::open(path.clone()).await;
            let session = CounterSession::default();
            let state = bootstrap(&db, &session).await.unwrap();
            assert!(!state.setup_required);
            assert_eq!(state.accounts.len(), 1);
            assert_eq!(state.accounts[0].id, "legacy-admin");
            assert!(login(&db, &session, "legacy-admin".into(), "0000".into())
                .await
                .is_err());
            let account = login(&db, &session, "legacy-admin".into(), "2468".into())
                .await
                .unwrap();
            assert_eq!(account.full_name, "Laundry Owner");
            assert!(setup_admin(
                &db,
                &session,
                AccountInput {
                    full_name: "Attacker".into(),
                    pin: "9876".into()
                }
            )
            .await
            .is_err());
            let saved_hash: String =
                sqlx::query_scalar("SELECT pin_hash FROM local_users WHERE id='legacy-admin'")
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(
                saved_hash, old_hash,
                "legacy web credential remains compatible"
            );
            let native_hash: String =
                sqlx::query_scalar("SELECT pin_hash FROM counter_accounts WHERE id='legacy-admin'")
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_ne!(
                native_hash, old_hash,
                "native hash upgrades after successful PIN verification"
            );
            let marker: String =
                sqlx::query_scalar("SELECT value FROM app_settings WHERE key='legacy-record'")
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(marker, "preserve-me");
            drop(db);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        });
    }

    async fn staff_fixture(db: &DatabaseState) -> CounterSession {
        let _ = db;
        let staff = CounterSession::default();
        staff
            .set(SessionActor {
                id: "fixture-staff".into(),
                role: "staff".into(),
            })
            .unwrap();
        staff
    }

    async fn cleanup(db: DatabaseState, path: PathBuf) {
        drop(db);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn pay(amount_minor: i64) -> Option<PaymentInput> {
        Some(PaymentInput {
            amount_minor,
            method: "cash".into(),
            reference: None,
        })
    }

    async fn save_with(
        db: &DatabaseState,
        session: &CounterSession,
        order: OrderInput,
        key: &str,
    ) -> Result<SavedOrder, String> {
        let reviewed_quote = quote(db, session, &order).await?;
        let payment = if reviewed_quote.total_minor == 0 {
            None
        } else {
            pay(reviewed_quote.total_minor)
        };
        save_order(
            db,
            session,
            SaveInput {
                print_preferences: None,
                order,
                reviewed_quote,
                idempotency_key: key.into(),
                payment,
            },
        )
        .await
    }

    #[test]
    fn default_rate_card_is_the_shops_list_and_shoes_are_washed_only() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let active: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM garments WHERE active=1")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(active, 19, "the card lists 19 items");
            let offered: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM garment_service_rates r JOIN garments g ON g.id=r.garment_id WHERE g.active=1 AND r.available=1 AND r.configured=1",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(offered, 37, "cells with a price on the sheet");
            let quoted = quote(&db, &admin, &order_input(2)).await.unwrap();
            assert_eq!((quoted.subtotal_minor, quoted.discount_minor), (6000, 0));
            for (garment, service, price) in [
                ("g-shirt", "svc-wash-iron", 5000),
                ("g-saree", "svc-wash-iron", 25000),
                ("g-heavy-saree", "svc-dry-clean", 28000),
                ("g-coat", "svc-iron", 5000),
                ("g-lehenga-heavy", "svc-dry-clean", 70000),
                ("g-footmat-large", "svc-wash-only", 10000),
                ("g-dhoti", "svc-dry-clean", 12000),
            ] {
                let mut item = order_input(1);
                item.items[0].garment_id = garment.into();
                item.items[0].service_id = service.into();
                assert_eq!(
                    quote(&db, &admin, &item).await.unwrap().subtotal_minor,
                    price,
                    "{garment} {service}"
                );
            }
            // Not on the sheet: a blazer cannot be washed, a retired garment cannot be sold.
            for (garment, service) in [("g-coat", "svc-wash"), ("g-jeans", "svc-wash")] {
                let mut item = order_input(1);
                item.items[0].garment_id = garment.into();
                item.items[0].service_id = service.into();
                assert!(quote(&db, &admin, &item)
                    .await
                    .unwrap_err()
                    .contains("unavailable"));
            }
            // Shoes are washed only: not pressed, starched or dry cleaned, and "Wash + Press" is not
            // offered for them either.
            for service in ["svc-iron", "svc-wash-iron", "svc-dry-clean", "svc-wash"] {
                let mut shoes = order_input(1);
                shoes.items[0].garment_id = "g-shoes".into();
                shoes.items[0].service_id = service.into();
                assert!(quote(&db, &admin, &shoes)
                    .await
                    .unwrap_err()
                    .contains("unavailable"));
            }
            let mut shoes = order_input(1);
            shoes.items[0].garment_id = "g-shoes".into();
            shoes.items[0].service_id = "svc-wash-only".into();
            assert_eq!(quote(&db, &admin, &shoes).await.unwrap().total_minor, 15000);
            let cat = catalogue(&db, &admin).await.unwrap();
            let names: Vec<_> = cat
                .services
                .iter()
                .map(|s| s["name"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(
                names,
                ["Iron", "Wash only", "Wash + Press", "Dry Clean", "Starch"]
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn any_user_can_change_a_price_for_one_bill_and_it_is_audited() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut input = order_input(2);
            input.items[0].unit_price_override_minor = Some(2000);
            let quoted = quote(&db, &staff, &input).await.unwrap();
            let line = &quoted.lines[0];
            assert_eq!((line.unit_price_minor, line.list_price_minor), (2000, 3000));
            assert_eq!(quoted.subtotal_minor, 4000);
            // A zero price is allowed (a free re-wash); a negative or absurd one is not.
            input.items[0].unit_price_override_minor = Some(0);
            assert_eq!(quote(&db, &staff, &input).await.unwrap().total_minor, 0);
            for bad in [-1, MAX_RATE_MINOR + 1] {
                input.items[0].unit_price_override_minor = Some(bad);
                assert!(quote(&db, &staff, &input)
                    .await
                    .unwrap_err()
                    .contains("price between"));
            }
            input.items[0].unit_price_override_minor = Some(2000);
            let saved = save_with(&db, &staff, input.clone(), "override-1")
                .await
                .unwrap();
            assert_eq!(saved.total_minor, 4000);
            let (unit, rate_version): (i64, i64) = sqlx::query_as(
                "SELECT unit_price_minor,rate_version FROM order_items WHERE order_id=?",
            )
            .bind(&saved.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(unit, 2000);
            assert!(rate_version >= 1);
            let audit: String = sqlx::query_scalar(
                "SELECT details_json FROM counter_audit WHERE action='order_price_changed'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let details: serde_json::Value = serde_json::from_str(&audit).unwrap();
            assert_eq!(details["listPriceMinor"], 3000);
            assert_eq!(details["chargedPriceMinor"], 2000);
            // The rate card itself is untouched.
            assert_eq!(
                quote(&db, &staff, &order_input(1))
                    .await
                    .unwrap()
                    .subtotal_minor,
                3000
            );
            // A line charged the list price writes no price audit.
            let plain = save_with(&db, &staff, order_input(1), "plain-1")
                .await
                .unwrap();
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM counter_audit WHERE action='order_price_changed' AND entity_id=?")
                .bind(&plain.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(rows, 0);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn only_admins_manage_discounts_and_values_are_validated() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            assert!(set_discount(&db, &staff, None, 500, true, "")
                .await
                .unwrap_err()
                .contains("Administrator"));
            assert!(list_discounts(&db, &staff).await.is_err());
            assert!(set_discount(&db, &admin, None, 10_001, true, "")
                .await
                .is_err());
            assert!(set_discount(&db, &admin, None, -1, true, "").await.is_err());
            assert!(set_discount(&db, &admin, None, 100, true, &"x".repeat(61))
                .await
                .is_err());
            assert!(set_discount(&db, &admin, Some(" "), 100, true, "")
                .await
                .is_err());
            assert!(set_discount(&db, &admin, Some("missing"), 100, true, "")
                .await
                .unwrap_err()
                .contains("no longer exists"));
            set_discount(&db, &admin, None, 1000, true, " Diwali ")
                .await
                .unwrap();
            set_discount(&db, &admin, None, 500, true, "Everyone")
                .await
                .unwrap();
            let rules = list_discounts(&db, &admin).await.unwrap();
            assert_eq!(rules.len(), 1, "one shop-wide rule is updated in place");
            assert_eq!(
                (rules[0].percent_bp, rules[0].label.as_str()),
                (500, "Everyone")
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn discounts_apply_automatically_with_customer_rules_overriding_the_shop_rule() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            set_rate(&db, &admin, "g-shirt", "svc-wash", Some(1999), true)
                .await
                .unwrap();
            // Unknown customer, no rules: no discount.
            let none = quote(&db, &staff, &order_input(1)).await.unwrap();
            assert_eq!(
                (
                    none.discount_percent_bp,
                    none.discount_minor,
                    none.total_minor
                ),
                (0, 0, 1999)
            );
            // Shop-wide 10% of 1999 paise = 199.9, rounded half up to 200.
            set_discount(&db, &admin, None, 1000, true, "")
                .await
                .unwrap();
            let shop = quote(&db, &staff, &order_input(1)).await.unwrap();
            assert_eq!((shop.discount_minor, shop.total_minor), (200, 1799));
            // Inactive shop rule is ignored.
            set_discount(&db, &admin, None, 1000, false, "")
                .await
                .unwrap();
            assert_eq!(
                quote(&db, &staff, &order_input(1))
                    .await
                    .unwrap()
                    .discount_minor,
                0
            );
            set_discount(&db, &admin, None, 1000, true, "")
                .await
                .unwrap();
            // Save once so the customer exists, then give that customer their own rule.
            let first = save_with(&db, &staff, order_input(1), "first-order")
                .await
                .unwrap();
            assert_eq!(first.total_minor, 1799);
            let customer: String = sqlx::query_scalar("SELECT customer_id FROM orders WHERE id=?")
                .bind(&first.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            // 0% for this customer beats the 10% shop rule, found by phone with no id supplied.
            set_discount(&db, &admin, Some(&customer), 0, true, "No discount")
                .await
                .unwrap();
            assert_eq!(
                quote(&db, &staff, &order_input(1))
                    .await
                    .unwrap()
                    .discount_minor,
                0
            );
            set_discount(&db, &admin, Some(&customer), 2500, true, "Regular")
                .await
                .unwrap();
            let own = quote(&db, &staff, &order_input(2)).await.unwrap();
            // 25% of 3998 = 999.5 -> 1000.
            assert_eq!(
                (own.discount_percent_bp, own.discount_minor, own.total_minor),
                (2500, 1000, 2998)
            );
            // An inactive customer rule falls back to the shop rule.
            set_discount(&db, &admin, Some(&customer), 2500, false, "Regular")
                .await
                .unwrap();
            assert_eq!(
                quote(&db, &staff, &order_input(1))
                    .await
                    .unwrap()
                    .discount_percent_bp,
                1000
            );
            set_discount(&db, &admin, Some(&customer), 2500, true, "Regular")
                .await
                .unwrap();
            let second = save_with(&db, &staff, order_input(2), "second-order")
                .await
                .unwrap();
            assert_eq!(
                (second.total_minor, second.paid_minor, second.balance_minor),
                (2998, 2998, 0)
            );
            let stored: (String, f64, f64, f64) = sqlx::query_as("SELECT discount_type,discount_value,discount_amount,subtotal FROM orders WHERE id=?")
                .bind(&second.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(stored, ("percentage".to_string(), 25.0, 10.0, 39.98));
            let payload: String = sqlx::query_scalar(
                "SELECT payload_json FROM print_jobs WHERE order_id=? AND kind='bill'",
            )
            .bind(&second.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let crate::printing::PrintDocument::Bill(bill) =
                serde_json::from_str(&payload).unwrap()
            else {
                panic!("bill expected")
            };
            assert_eq!(
                (
                    bill.discount_percent_bp,
                    bill.discount_minor,
                    bill.paid_minor,
                    bill.balance_minor
                ),
                (2500, 1000, 2998, 0)
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_admin_adds_removes_and_restores_a_service() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let names = |cat: &Catalogue| {
                cat.services
                    .iter()
                    .filter(|s| s["active"] == 1)
                    .map(|s| s["name"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            };

            // Staff cannot change services; names are checked.
            assert!(add_service(&db, &staff, "Steam press")
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(add_service(&db, &admin, "  ").await.is_err());
            assert!(add_service(&db, &admin, &"x".repeat(31)).await.is_err());
            assert!(add_service(&db, &admin, "wash only")
                .await
                .unwrap_err()
                .contains("already exists"));

            // A new service comes last, with an unset, unavailable rate for every garment.
            add_service(&db, &admin, "  Steam   press ").await.unwrap();
            let cat = catalogue(&db, &admin).await.unwrap();
            assert_eq!(
                names(&cat),
                [
                    "Iron",
                    "Wash only",
                    "Wash + Press",
                    "Dry Clean",
                    "Starch",
                    "Steam press"
                ]
            );
            let steam = cat.services.last().unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string();
            let rates: Vec<_> = cat
                .rates
                .iter()
                .filter(|r| r["serviceId"] == steam.as_str())
                .collect();
            assert_eq!(rates.len(), cat.garments.len());
            assert!(rates
                .iter()
                .all(|r| r["configured"] == 0 && r["available"] == 0));

            // Once priced it can be sold, and the order keeps it after the service is removed.
            set_rate(&db, &admin, "g-shirt", &steam, Some(2500), true)
                .await
                .unwrap();
            let mut order = order_input(1);
            order.items[0].service_id = steam.clone();
            let saved = save_with_advance(&db, &staff, order.clone(), "steam-order", None)
                .await
                .unwrap();
            assert_eq!(saved.lines[0].service, "Steam press");
            assert!(set_service_active(&db, &staff, &steam, false)
                .await
                .is_err());
            set_service_active(&db, &admin, &steam, false)
                .await
                .unwrap();
            assert!(
                !names(&catalogue(&db, &admin).await.unwrap()).contains(&"Steam press".to_string())
            );
            assert!(
                quote(&db, &staff, &order).await.is_err(),
                "a removed service cannot be sold"
            );
            let kept = get_saved(&db, &saved.order_id).await.unwrap().unwrap();
            assert_eq!(kept.lines[0].service, "Steam press");

            // Adding the same name again brings it back with its price.
            add_service(&db, &admin, "steam press").await.unwrap();
            let cat = catalogue(&db, &admin).await.unwrap();
            assert_eq!(
                cat.services
                    .iter()
                    .filter(|s| s["name"] == "Steam press")
                    .count(),
                1
            );
            assert!(quote(&db, &staff, &order).await.is_ok());
            set_service_active(&db, &admin, &steam, false)
                .await
                .unwrap();
            set_service_active(&db, &admin, &steam, true).await.unwrap();
            assert!(
                names(&catalogue(&db, &admin).await.unwrap()).contains(&"Steam press".to_string())
            );

            // An unknown service, and removing the last one, are refused.
            assert_eq!(
                set_service_active(&db, &admin, "nope", false)
                    .await
                    .unwrap_err(),
                "The service was not found."
            );
            for id in [
                "svc-iron",
                "svc-wash-only",
                "svc-wash",
                "svc-dry-clean",
                "svc-wash-iron",
            ] {
                set_service_active(&db, &admin, id, false).await.unwrap();
            }
            assert_eq!(
                set_service_active(&db, &admin, &steam, false)
                    .await
                    .unwrap_err(),
                "Keep at least one service."
            );
            let audits: Vec<String> = sqlx::query_scalar(
                "SELECT action FROM counter_audit WHERE entity_type='service' AND entity_id=? ORDER BY rowid",
            )
            .bind(&steam)
            .fetch_all(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(
                audits,
                [
                    "service_added",
                    "service_removed",
                    "service_added",
                    "service_removed",
                    "service_restored"
                ]
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_admin_adds_a_garment_that_is_sellable_only_for_priced_services() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let before = catalogue(&db, &admin).await.unwrap().garments.len();

            assert!(add_garment(&db, &staff, "Leather jacket", None)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(add_garment(&db, &admin, "   ", None).await.is_err());
            assert!(add_garment(&db, &admin, &"x".repeat(41), None)
                .await
                .is_err());
            for bad in ["../etc", "Saree", "a b", &"x".repeat(41)] {
                assert_eq!(
                    add_garment(&db, &admin, "Odd picture", Some(bad))
                        .await
                        .unwrap_err(),
                    "Choose one of the pictures shown."
                );
            }
            add_garment(&db, &admin, "  Leather   jacket ", None)
                .await
                .unwrap();
            assert!(add_garment(&db, &admin, "leather JACKET", Some("jacket"))
                .await
                .unwrap_err()
                .contains("already exists"));

            let cat = catalogue(&db, &admin).await.unwrap();
            assert_eq!(cat.garments.len(), before + 1);
            let jacket = cat.garments.last().unwrap();
            assert_eq!(jacket["nameEn"], "Leather jacket");
            let id = jacket["id"].as_str().unwrap().to_string();
            // No picture chosen: the key names no file, so the counter shows the first letter.
            assert_eq!(jacket["imageKey"], id.as_str());
            add_garment(&db, &admin, "Churidar suit", Some("churidar"))
                .await
                .unwrap();
            let cat = catalogue(&db, &admin).await.unwrap();
            assert_eq!(cat.garments.last().unwrap()["imageKey"], "churidar");
            let rates: Vec<_> = cat
                .rates
                .iter()
                .filter(|r| r["garmentId"] == id.as_str())
                .collect();
            assert_eq!(rates.len(), cat.services.len());
            assert!(rates
                .iter()
                .all(|r| r["available"] == 0 && r["configured"] == 0));

            let order = |service: &str| OrderInput {
                customer: CustomerInput {
                    name: "Fixture Customer".into(),
                    phone: "9990000000".into(),
                    customer_id: None,
                    address: None,
                },
                items: vec![LineInput {
                    garment_id: id.clone(),
                    service_id: service.into(),
                    quantity: 1,
                    unit_price_override_minor: None,
                }],
                manual_discount_minor: None,
            };
            assert!(quote(&db, &staff, &order("svc-wash")).await.is_err());
            set_rate(&db, &admin, &id, "svc-wash", Some(30000), true)
                .await
                .unwrap();
            let quoted = quote(&db, &staff, &order("svc-wash")).await.unwrap();
            assert_eq!(quoted.total_minor, 30000);
            assert!(quote(&db, &staff, &order("svc-iron")).await.is_err());
            cleanup(db, path).await;
        });
    }

    #[test]
    fn the_rate_card_saves_every_change_together_or_none() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let price = |cat: &Catalogue, g: &str, s: &str| {
                let rate = cat
                    .rates
                    .iter()
                    .find(|r| r["garmentId"] == g && r["serviceId"] == s)
                    .unwrap();
                (rate["priceMinor"].as_i64(), rate["available"] == 1)
            };
            let row = |id: &str| RateCardRowEdit {
                id: id.into(),
                name: None,
                picture: None,
                removed: false,
            };
            let new_row = |reference: &str, name: &str, picture: Option<&str>| RateCardNewRow {
                reference: reference.into(),
                name: name.into(),
                picture: picture.map(String::from),
            };
            let rate = |g: &str, s: &str, p: Option<i64>| RateCardPrice {
                garment_id: g.into(),
                service_id: s.into(),
                price_minor: p,
            };

            assert!(save_rate_card(&db, &staff, &RateCardChanges::default())
                .await
                .unwrap_err()
                .contains("Administrator access"));

            // One save renames, re-pictures, removes, adds and prices, new rows named by their ref.
            let changes = RateCardChanges {
                garments: vec![
                    RateCardRowEdit {
                        name: Some(" Formal   shirt ".into()),
                        picture: Some("kurta".into()),
                        ..row("g-shirt")
                    },
                    RateCardRowEdit {
                        removed: true,
                        ..row("g-lungi")
                    },
                ],
                services: vec![RateCardRowEdit {
                    name: Some("Press".into()),
                    ..row("svc-iron")
                }],
                new_garments: vec![new_row("new:apron", "Apron", Some("apron"))],
                new_services: vec![new_row("new:steam", "Steam press", None)],
                prices: vec![
                    rate("g-shirt", "svc-iron", Some(1500)),
                    rate("g-shirt", "svc-dry-clean", None),
                    rate("new:apron", "new:steam", Some(4000)),
                    rate("new:apron", "svc-iron", Some(1000)),
                ],
            };
            let cat = save_rate_card(&db, &admin, &changes).await.unwrap();
            let shirt = cat.garments.iter().find(|g| g["id"] == "g-shirt").unwrap();
            assert_eq!(shirt["nameEn"], "Formal shirt");
            assert_eq!(
                shirt["nameMr"], "",
                "a renamed garment drops its Marathi name"
            );
            assert_eq!(shirt["imageKey"], "kurta");
            let lungi = cat.garments.iter().find(|g| g["id"] == "g-lungi").unwrap();
            assert_eq!(lungi["active"], 0);
            let iron = cat.services.iter().find(|s| s["id"] == "svc-iron").unwrap();
            assert_eq!(iron["name"], "Press");
            assert_eq!(price(&cat, "g-shirt", "svc-iron"), (Some(1500), true));
            assert_eq!(price(&cat, "g-shirt", "svc-dry-clean"), (None, false));
            let apron = cat
                .garments
                .iter()
                .find(|g| g["nameEn"] == "Apron")
                .unwrap();
            assert_eq!(apron["imageKey"], "apron");
            let apron = apron["id"].as_str().unwrap();
            let steam = cat
                .services
                .iter()
                .find(|s| s["name"] == "Steam press")
                .unwrap();
            let steam = steam["id"].as_str().unwrap();
            assert_eq!(price(&cat, apron, steam), (Some(4000), true));
            assert_eq!(price(&cat, apron, "svc-iron"), (Some(1000), true));
            let legacy: String =
                sqlx::query_scalar("SELECT name FROM services WHERE id='svc-iron'")
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(
                legacy, "Press",
                "order lines' services table follows the new name"
            );

            // A bill made before keeps its printed names after the next rename.
            let saved = save_with_advance(&db, &staff, order_input(1), "before-rename", None)
                .await
                .unwrap();
            let rename_again = RateCardChanges {
                garments: vec![RateCardRowEdit {
                    name: Some("Shirt".into()),
                    picture: Some(String::new()),
                    ..row("g-shirt")
                }],
                ..RateCardChanges::default()
            };
            let cat = save_rate_card(&db, &admin, &rename_again).await.unwrap();
            let shirt = cat.garments.iter().find(|g| g["id"] == "g-shirt").unwrap();
            assert_eq!(
                shirt["imageKey"], "g-shirt",
                "an empty picture means no picture"
            );
            let kept = get_saved(&db, &saved.order_id).await.unwrap().unwrap();
            assert_eq!(kept.lines[0].garment, "Formal shirt");

            // Anything wrong saves nothing: the good price before the bad name is rolled back.
            let audits = || async {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM counter_audit")
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap()
            };
            let audits_before = audits().await;
            for (bad, error) in [
                (
                    RateCardChanges {
                        garments: vec![RateCardRowEdit {
                            name: Some("saree".into()),
                            ..row("g-shirt")
                        }],
                        prices: vec![rate("g-trousers", "svc-iron", Some(9900))],
                        ..RateCardChanges::default()
                    },
                    "A garment called saree already exists.",
                ),
                (
                    RateCardChanges {
                        prices: vec![
                            rate("g-trousers", "svc-iron", Some(9900)),
                            rate("g-trousers", "svc-wash", Some(-1)),
                        ],
                        ..RateCardChanges::default()
                    },
                    "Rates cannot be negative.",
                ),
                (
                    RateCardChanges {
                        prices: vec![rate("g-shoes", "svc-iron", Some(1000))],
                        ..RateCardChanges::default()
                    },
                    "Ironing services are unavailable for shoes.",
                ),
                (
                    RateCardChanges {
                        services: vec![RateCardRowEdit {
                            name: Some("  ".into()),
                            ..row("svc-iron")
                        }],
                        ..RateCardChanges::default()
                    },
                    "Give the service a name of 1 to 30 characters.",
                ),
                (
                    RateCardChanges {
                        garments: vec![RateCardRowEdit {
                            picture: Some("../x".into()),
                            ..row("g-shirt")
                        }],
                        ..RateCardChanges::default()
                    },
                    "Choose one of the pictures shown.",
                ),
                (
                    RateCardChanges {
                        garments: vec![RateCardRowEdit {
                            name: Some("Ghost".into()),
                            ..row("g-nope")
                        }],
                        ..RateCardChanges::default()
                    },
                    "The garment was not found.",
                ),
                (
                    RateCardChanges {
                        garments: vec![RateCardRowEdit {
                            picture: Some("shirt".into()),
                            ..row("g-nope")
                        }],
                        ..RateCardChanges::default()
                    },
                    "The garment was not found.",
                ),
                (
                    RateCardChanges {
                        garments: cat
                            .garments
                            .iter()
                            .map(|g| RateCardRowEdit {
                                removed: true,
                                ..row(g["id"].as_str().unwrap())
                            })
                            .collect(),
                        ..RateCardChanges::default()
                    },
                    "Keep at least one garment.",
                ),
            ] {
                assert_eq!(save_rate_card(&db, &admin, &bad).await.unwrap_err(), error);
            }
            let cat = catalogue(&db, &admin).await.unwrap();
            assert_ne!(price(&cat, "g-trousers", "svc-iron").0, Some(9900));
            assert_eq!(audits().await, audits_before);
            let too_many = RateCardChanges {
                prices: (0..=MAX_RATE_CARD_CHANGES)
                    .map(|_| rate("g-shirt", "svc-iron", None))
                    .collect(),
                ..RateCardChanges::default()
            };
            assert!(save_rate_card(&db, &admin, &too_many)
                .await
                .unwrap_err()
                .contains("Too many changes"));

            // A removed garment added again by name comes back with its prices and the new picture.
            let back = RateCardChanges {
                new_garments: vec![new_row("new:1", "LUNGI", Some("dhoti"))],
                ..RateCardChanges::default()
            };
            let before = price(
                &catalogue(&db, &admin).await.unwrap(),
                "g-lungi",
                "svc-iron",
            );
            let cat = save_rate_card(&db, &admin, &back).await.unwrap();
            let lungi = cat.garments.iter().find(|g| g["id"] == "g-lungi").unwrap();
            assert_eq!(
                (lungi["active"].as_i64(), lungi["imageKey"].as_str()),
                (Some(1), Some("dhoti"))
            );
            assert_eq!(price(&cat, "g-lungi", "svc-iron"), before);
            assert!(save_rate_card(&db, &admin, &back)
                .await
                .unwrap_err()
                .contains("A garment called LUNGI already exists"));

            let actions: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT action FROM counter_audit WHERE action IN ('garment_renamed','service_renamed','garment_picture_changed','garment_removed','garment_added','service_added') ORDER BY action",
            )
            .fetch_all(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(
                actions,
                [
                    "garment_added",
                    "garment_picture_changed",
                    "garment_removed",
                    "garment_renamed",
                    "service_added",
                    "service_renamed"
                ]
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn staff_mark_a_bill_for_the_trash_and_only_an_admin_decides() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mistake = save_with(&db, &staff, order_input(2), "mistake")
                .await
                .unwrap();
            let kept = save_with(&db, &staff, order_input(1), "kept")
                .await
                .unwrap();
            let filter = crate::insights::SalesFilter {
                from: "2020-01-01T00:00".into(),
                to: "2030-01-01T00:00".into(),
                payment_methods: vec![],
                statuses: vec![],
                staff_id: None,
                search: None,
                discounted_only: false,
                include_cancelled: true,
            };

            // A reason is required and bounded; an unknown order is refused.
            assert!(request_order_trash(&db, &staff, &mistake.order_id, "  ")
                .await
                .unwrap_err()
                .contains("why"));
            assert!(
                request_order_trash(&db, &staff, &mistake.order_id, &"x".repeat(201))
                    .await
                    .unwrap_err()
                    .contains("200")
            );
            assert!(request_order_trash(&db, &staff, "missing", "typo")
                .await
                .unwrap_err()
                .contains("not found"));

            request_order_trash(&db, &staff, &mistake.order_id, "Added twice by mistake")
                .await
                .unwrap();
            assert!(request_order_trash(&db, &staff, &mistake.order_id, "again")
                .await
                .unwrap_err()
                .contains("already marked"));

            // Only an admin sees or decides on requests.
            assert!(list_trash_requests(&db, &staff)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(dismiss_trash_request(&db, &staff, &mistake.order_id)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            let pending = list_trash_requests(&db, &admin).await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].order_id, mistake.order_id);
            assert_eq!(pending[0].reason, "Added twice by mistake");
            assert_eq!(pending[0].requested_by, "fixture-staff");
            assert_eq!(pending[0].total_minor, mistake.total_minor);

            // A request alone changes no sales.
            let sales = crate::insights::sales_summary(&db, &admin, &filter)
                .await
                .unwrap();
            assert_eq!(sales.orders, 2);

            // Dismissing keeps the order and clears the request; it can be requested again.
            dismiss_trash_request(&db, &admin, &mistake.order_id)
                .await
                .unwrap();
            assert!(list_trash_requests(&db, &admin).await.unwrap().is_empty());
            assert!(dismiss_trash_request(&db, &admin, &mistake.order_id)
                .await
                .unwrap_err()
                .contains("no pending"));
            request_order_trash(&db, &staff, &mistake.order_id, "Still wrong")
                .await
                .unwrap();

            // Approving moves it to the trash: no sale is counted for it and the request leaves the list.
            trash_order(&db, &admin, &mistake.order_id).await.unwrap();
            assert!(list_trash_requests(&db, &admin).await.unwrap().is_empty());
            let sales = crate::insights::sales_summary(&db, &admin, &filter)
                .await
                .unwrap();
            assert_eq!(sales.orders, 1);
            assert_eq!(sales.collected_minor, kept.total_minor);
            assert!(request_order_trash(&db, &staff, &mistake.order_id, "late")
                .await
                .unwrap_err()
                .contains("already in the trash"));

            for action in [
                "order_trash_requested",
                "order_trash_request_dismissed",
                "order_trashed",
            ] {
                let rows: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM counter_audit WHERE action=? AND entity_id=?",
                )
                .bind(action)
                .bind(&mistake.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
                assert!(rows >= 1, "{action} is audited");
            }
            cleanup(db, path).await;
        });
    }

    /// Every line of text on every page of a preview, in page order.
    fn preview_text(preview: &crate::printing::BillPreview) -> Vec<String> {
        preview
            .pages
            .iter()
            .flat_map(|page| page.lines.iter().map(|line| line.text.clone()))
            .collect()
    }

    #[test]
    fn the_bill_of_an_order_being_taken_can_be_previewed_without_saving_anything() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();

            let preview = preview_draft_bill(&db, &staff, &order_input(2))
                .await
                .unwrap();
            // A5 landscape, one page, with the customer, the placeholder bill number and nothing paid.
            assert!(
                (preview.width_pt - 595.28).abs() < 0.1 && (preview.height_pt - 419.53).abs() < 0.1
            );
            assert_eq!(preview.pages.len(), 1);
            let text = preview_text(&preview).join("\n");
            assert!(
                text.contains("Fixture Customer") && text.contains("9990000000"),
                "{text}"
            );
            assert!(text.contains("NOT SAVED YET"), "{text}");
            assert!(
                text.contains("Paid so far") && text.contains("\u{20b9}0.00"),
                "{text}"
            );
            assert!(!preview.pages[0].rules.is_empty());
            let line = &preview.pages[0].lines[0];
            assert!(line.size_pt > 0.0 && line.x_pt >= 0.0 && line.y_pt >= 0.0);

            // The same checks as a real quote: no customer name, no lines, an unknown rate.
            let mut nameless = order_input(1);
            nameless.customer.name = " ".into();
            assert!(preview_draft_bill(&db, &staff, &nameless).await.is_err());
            let mut empty = order_input(1);
            empty.items.clear();
            assert!(preview_draft_bill(&db, &staff, &empty).await.is_err());

            // Previewing needs a signed-in user and stores nothing.
            assert!(
                preview_draft_bill(&db, &CounterSession::default(), &order_input(1))
                    .await
                    .is_err()
            );
            let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(before, after);
            let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM print_jobs")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(jobs, 0);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn the_bill_of_a_saved_order_is_previewed_with_the_money_received_so_far() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let saved = save_with_advance(&db, &staff, order_input(2), "preview-1", Some(1000))
                .await
                .unwrap();

            let first = preview_order_bill(&db, &staff, &saved.order_id)
                .await
                .unwrap();
            let text = preview_text(&first).join("\n");
            assert!(text.contains(&saved.order_number), "{text}");
            assert!(text.contains("Paid so far"), "{text}");

            // After the balance is paid the same preview says Paid, as a reprint would.
            record_payment(
                &db,
                &staff,
                &saved.order_id,
                RecordPaymentInput {
                    amount_minor: saved.total_minor - 1000,
                    method: "cash".into(),
                    reference: None,
                    idempotency_key: "preview-balance".into(),
                },
            )
            .await
            .unwrap();
            let settled = preview_order_bill(&db, &staff, &saved.order_id)
                .await
                .unwrap();
            let text = preview_text(&settled).join("\n");
            assert!(
                !text.contains("Paid so far") && text.contains("Paid"),
                "{text}"
            );

            // An order with no saved bill, a missing order and a signed-out user are all refused.
            assert!(preview_order_bill(&db, &staff, "missing")
                .await
                .unwrap_err()
                .contains("not found"));
            assert!(
                preview_order_bill(&db, &CounterSession::default(), &saved.order_id)
                    .await
                    .is_err()
            );
            sqlx::query(
                "UPDATE print_jobs SET payload_json='{broken' WHERE order_id=? AND kind='bill'",
            )
            .bind(&saved.order_id)
            .execute(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert!(preview_order_bill(&db, &staff, &saved.order_id)
                .await
                .unwrap_err()
                .contains("invalid"));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_admin_lists_the_trash_and_restores_an_order_from_it() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let first = save_with(&db, &staff, order_input(1), "first")
                .await
                .unwrap();
            let second = save_with(&db, &staff, order_input(2), "second")
                .await
                .unwrap();

            // Only an administrator sees or empties the trash; an empty trash is an empty list.
            assert!(list_trashed_orders(&db, &staff)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(restore_order(&db, &staff, &first.order_id)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(list_trashed_orders(&db, &admin).await.unwrap().is_empty());

            // An order that is not in the trash, or does not exist, cannot be restored.
            assert!(restore_order(&db, &admin, &first.order_id)
                .await
                .unwrap_err()
                .contains("not in the trash"));
            assert!(restore_order(&db, &admin, "missing")
                .await
                .unwrap_err()
                .contains("not in the trash"));

            // Trashing lists it with who did it and, for a staff request, why.
            request_order_trash(&db, &staff, &first.order_id, "Added twice")
                .await
                .unwrap();
            trash_order(&db, &admin, &first.order_id).await.unwrap();
            trash_order(&db, &admin, &second.order_id).await.unwrap();
            let trashed = list_trashed_orders(&db, &admin).await.unwrap();
            assert_eq!(trashed.len(), 2);
            let listed = trashed
                .iter()
                .find(|t| t.order_id == first.order_id)
                .unwrap();
            assert_eq!(listed.order_number, first.order_number);
            assert_eq!(listed.total_minor, first.total_minor);
            assert_eq!(
                (listed.trashed_by.as_str(), listed.reason.as_str()),
                ("fixture-admin", "Added twice")
            );
            let plain = trashed
                .iter()
                .find(|t| t.order_id == second.order_id)
                .unwrap();
            assert_eq!(plain.reason, "");
            assert!(
                listed.trashed_at.len() > 10
                    && !listed.received_at.is_empty()
                    && !listed.customer_name.is_empty()
            );
            assert!(!listed.customer_phone.is_empty() && !listed.status.is_empty());

            // Restoring brings it back into the lists and clears the old request.
            restore_order(&db, &admin, &first.order_id).await.unwrap();
            assert!(restore_order(&db, &admin, &first.order_id)
                .await
                .unwrap_err()
                .contains("not in the trash"));
            let remaining = list_trashed_orders(&db, &admin).await.unwrap();
            assert_eq!(
                remaining
                    .iter()
                    .map(|t| t.order_id.as_str())
                    .collect::<Vec<_>>(),
                vec![second.order_id.as_str()]
            );
            let listed_orders = search_orders(&db, &admin, "", 0, 50, None).await.unwrap();
            assert_eq!(
                listed_orders
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>(),
                vec![first.order_id.as_str()]
            );
            assert!(list_trash_requests(&db, &admin).await.unwrap().is_empty());
            let columns: (Option<String>, Option<String>) =
                sqlx::query_as("SELECT trashed_by,trash_request_reason FROM orders WHERE id=?")
                    .bind(&first.order_id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(columns, (None, None));

            // It can be trashed again, and the restore was audited.
            trash_order(&db, &admin, &first.order_id).await.unwrap();
            let audited: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM counter_audit WHERE action='order_restored' AND entity_id=?",
            )
            .bind(&first.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(audited, 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn part_of_an_order_can_be_handed_over_and_the_last_part_needs_the_bill_paid() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut order = order_input(3);
            order.items.push(LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-iron".into(),
                quantity: 2,
                unit_price_override_minor: None,
            });
            let saved = save_with_advance(&db, &staff, order, "part-handover", None)
                .await
                .unwrap();
            // The saved order lists its lines with prices and nothing handed over yet.
            assert_eq!(saved.lines.len(), 2);
            let (wash, iron) = (&saved.lines[0], &saved.lines[1]);
            assert_eq!(
                (wash.quantity, wash.piece_count, wash.handed_over_count),
                (3, 3, 0)
            );
            assert_eq!(wash.line_total_minor, wash.unit_price_minor * 3);
            assert_eq!((iron.quantity, iron.service.as_str()), (2, "Iron"));
            assert_eq!(
                wash.line_total_minor + iron.line_total_minor,
                saved.total_minor
            );
            let listed = search_orders(&db, &staff, "", 0, 50, Some("open"))
                .await
                .unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(
                listed[0].items_text,
                format!(
                    "3 {} · {}, 2 {} · Iron",
                    wash.garment, wash.service, iron.garment
                )
            );
            assert_eq!(listed[0].handed_over_count, 0);

            // Nothing chosen, a line from nowhere and a signed-out user are refused.
            assert!(hand_over_items(&db, &staff, &saved.order_id, &[])
                .await
                .is_err());
            assert_eq!(
                hand_over_items(&db, &staff, &saved.order_id, &["nope".into()])
                    .await
                    .unwrap_err(),
                "That line is not on this bill."
            );
            assert!(hand_over_items(
                &db,
                &CounterSession::default(),
                &saved.order_id,
                std::slice::from_ref(&wash.item_id)
            )
            .await
            .is_err());

            // The washed shirts go now, unpaid; the order stays open and counts as part collected.
            let part = hand_over_items(
                &db,
                &staff,
                &saved.order_id,
                std::slice::from_ref(&wash.item_id),
            )
            .await
            .unwrap();
            assert_eq!(part.status, "received");
            assert_eq!(part.lines[0].handed_over_count, 3);
            assert_eq!(part.lines[1].handed_over_count, 0);
            assert!(part.collected_at.is_none());
            // A repeated tap changes nothing.
            let again = hand_over_items(
                &db,
                &staff,
                &saved.order_id,
                std::slice::from_ref(&wash.item_id),
            )
            .await
            .unwrap();
            assert_eq!(again.lines[0].handed_over_count, 3);
            let listed = search_orders(&db, &staff, "", 0, 50, Some("open"))
                .await
                .unwrap();
            assert_eq!(listed[0].handed_over_count, 3);

            // The last line cannot go while money is owed.
            let owed = hand_over_items(
                &db,
                &staff,
                &saved.order_id,
                std::slice::from_ref(&iron.item_id),
            )
            .await
            .unwrap_err();
            assert!(
                owed.contains("still has") && owed.contains("to pay"),
                "{owed}"
            );
            record_payment(
                &db,
                &staff,
                &saved.order_id,
                RecordPaymentInput {
                    amount_minor: saved.total_minor,
                    method: "upi".into(),
                    reference: None,
                    idempotency_key: "part-handover-pay".into(),
                },
            )
            .await
            .unwrap();
            let done = hand_over_items(
                &db,
                &staff,
                &saved.order_id,
                std::slice::from_ref(&iron.item_id),
            )
            .await
            .unwrap();
            assert_eq!(done.status, "collected");
            assert!(done.collected_at.is_some());
            assert!(done
                .lines
                .iter()
                .all(|line| line.handed_over_count == line.piece_count));
            // Collected is final: asking again returns the order as it is.
            assert_eq!(
                hand_over_items(
                    &db,
                    &staff,
                    &saved.order_id,
                    std::slice::from_ref(&iron.item_id)
                )
                .await
                .unwrap()
                .status,
                "collected"
            );
            let counts = order_queue_counts(&db, &staff).await.unwrap();
            assert_eq!((counts.open, counts.collected), (0, 1));
            assert_eq!(
                search_orders(&db, &staff, "", 0, 50, Some("collected"))
                    .await
                    .unwrap()
                    .len(),
                1
            );
            let audits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM counter_audit WHERE action='items_handed_over' AND entity_id=?",
            )
            .bind(&saved.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(audits, 2, "one for each hand-over that moved pieces");

            // A cancelled order hands nothing over.
            let other = save_with_advance(&db, &staff, order_input(1), "part-handover-2", None)
                .await
                .unwrap();
            sqlx::query("UPDATE orders SET status='cancelled' WHERE id=?")
                .bind(&other.order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert!(hand_over_items(
                &db,
                &staff,
                &other.order_id,
                std::slice::from_ref(&other.lines[0].item_id)
            )
            .await
            .unwrap_err()
            .contains("cancelled"));
            assert_eq!(
                hand_over_items(
                    &db,
                    &staff,
                    "missing",
                    std::slice::from_ref(&other.lines[0].item_id)
                )
                .await
                .unwrap_err(),
                "Order not found."
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn exact_pickups_survive_reopening_and_retry_only_the_same_garments() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let saved = save_with_advance(&db, &staff, order_input(3), "three-shirts", None)
                .await
                .unwrap();
            let other = save_with(&db, &staff, order_input(1), "another-shirt")
                .await
                .unwrap();
            let order_id = &saved.order_id;
            assert!(saved
                .pieces
                .iter()
                .all(|piece| piece.item_id == saved.lines[0].item_id));
            let first = &saved.pieces[0].id;
            let second = &saved.pieces[1].id;
            let third = &saved.pieces[2].id;

            let mixed = [first.clone(), other.pieces[0].id.clone()];
            assert_eq!(
                hand_over_pieces(&db, &staff, order_id, &mixed)
                    .await
                    .unwrap_err(),
                "That garment is not on this bill."
            );
            let repeated = [first.clone(), first.clone()];
            let part = hand_over_pieces(&db, &staff, order_id, &repeated)
                .await
                .unwrap();
            assert_eq!(part.status, "received");
            assert_eq!(part.lines[0].handed_over_count, 1);
            assert_eq!(part.paid_minor, 0);
            assert!(part.pieces[0].collection_matched);
            assert!(!part.pieces[1].collection_matched);
            db.close_pools().await;
            drop(db);

            let db = DatabaseState::open(path.clone()).await;
            let listed = search_orders(&db, &staff, &saved.order_number, 0, 50, Some("open"))
                .await
                .unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!((listed[0].handed_over_count, listed[0].piece_count), (1, 3));
            let retried = hand_over_pieces(&db, &staff, order_id, std::slice::from_ref(first))
                .await
                .unwrap();
            assert_eq!(retried.lines[0].handed_over_count, 1);

            let first_payment = record_payment(
                &db,
                &staff,
                order_id,
                RecordPaymentInput {
                    amount_minor: 100,
                    method: "cash".into(),
                    reference: None,
                    idempotency_key: "three-shirts-cash".into(),
                },
            )
            .await
            .unwrap();
            let part = hand_over_pieces(&db, &staff, order_id, std::slice::from_ref(second))
                .await
                .unwrap();
            assert_eq!(part.lines[0].handed_over_count, 2);
            assert_eq!(part.balance_minor, first_payment.balance_minor);
            assert!(
                hand_over_pieces(&db, &staff, order_id, std::slice::from_ref(third))
                    .await
                    .unwrap_err()
                    .contains("before the last items go")
            );
            let paid = record_payment(
                &db,
                &staff,
                order_id,
                RecordPaymentInput {
                    amount_minor: part.balance_minor,
                    method: "upi".into(),
                    reference: None,
                    idempotency_key: "three-shirts-upi".into(),
                },
            )
            .await
            .unwrap();
            assert!(!paid.pieces[2].collection_matched);
            let final_order = hand_over_pieces(&db, &staff, order_id, std::slice::from_ref(third))
                .await
                .unwrap();
            assert_eq!(final_order.status, "collected");
            assert_eq!(final_order.lines[0].handed_over_count, 3);
            assert_eq!(final_order.balance_minor, 0);
            assert_eq!(final_order.payments.len(), 2);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn clearing_all_orders_backs_up_first_and_keeps_the_shop_setup() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let first = save_with(&db, &staff, order_input(1), "first")
                .await
                .unwrap();
            let second = save_with(&db, &staff, order_input(2), "second")
                .await
                .unwrap();
            trash_order(&db, &admin, &second.order_id).await.unwrap();
            let pool = db.writer_pool().unwrap().clone();
            let customer_id: String = sqlx::query_scalar("SELECT id FROM customers LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
            set_discount(&db, &admin, None, 500, true, "Shop")
                .await
                .unwrap();
            set_discount(&db, &admin, Some(&customer_id), 1000, true, "Regular")
                .await
                .unwrap();
            let count = |sql: &'static str| {
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, i64>(sql)
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                }
            };
            let rates_before = count("SELECT COUNT(*) FROM garment_service_rates").await;

            // Staff cannot clear, and nothing happens without the confirmation word.
            assert!(clear_all_orders(&db, &staff, CLEAR_ORDERS_CONFIRMATION)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(clear_all_orders(&db, &admin, "clear please")
                .await
                .unwrap_err()
                .contains("Type CLEAR"));
            assert_eq!(count("SELECT COUNT(*) FROM orders").await, 2);

            let cleared = clear_all_orders(&db, &admin, " CLEAR ").await.unwrap();
            assert_eq!((cleared.orders, cleared.customers), (2, 1));
            // The backup holds what was removed.
            let backup = sqlx::sqlite::SqlitePoolOptions::new()
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(&cleared.backup_path)
                        .read_only(true),
                )
                .await
                .unwrap();
            let backed_up: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
                .fetch_one(&backup)
                .await
                .unwrap();
            assert_eq!(backed_up, 2);
            backup.close().await;

            for table in [
                "SELECT COUNT(*) FROM orders",
                "SELECT COUNT(*) FROM order_items",
                "SELECT COUNT(*) FROM order_pieces",
                "SELECT COUNT(*) FROM payments",
                "SELECT COUNT(*) FROM print_jobs",
                "SELECT COUNT(*) FROM customers",
                "SELECT COUNT(*) FROM order_day_sequences",
                "SELECT COUNT(*) FROM counter_discounts WHERE scope='customer'",
            ] {
                assert_eq!(count(table).await, 0, "{table}");
            }
            // The rate card, the shop-wide discount and the staff stay; the clear is audited.
            assert_eq!(
                count("SELECT COUNT(*) FROM garment_service_rates").await,
                rates_before
            );
            assert_eq!(
                count("SELECT COUNT(*) FROM counter_discounts WHERE scope='all'").await,
                1
            );
            assert_eq!(count("SELECT COUNT(*) FROM counter_accounts").await, 2);
            assert_eq!(
                count("SELECT COUNT(*) FROM counter_audit WHERE action='orders_cleared'").await,
                1
            );
            assert!(get_saved(&db, &first.order_id).await.unwrap().is_none());

            // The next bill of the day starts again at 0001.
            let next = save_with(&db, &staff, order_input(1), "after-clear")
                .await
                .unwrap();
            assert!(next.order_number.ends_with("0001"), "{}", next.order_number);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_trashed_order_is_kept_but_leaves_lists_sales_and_customer_totals() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let kept = save_with(&db, &staff, order_input(1), "keep")
                .await
                .unwrap();
            let test = save_with(&db, &staff, order_input(3), "test")
                .await
                .unwrap();
            let filter = crate::insights::SalesFilter {
                from: "2020-01-01T00:00".into(),
                to: "2030-01-01T00:00".into(),
                payment_methods: vec![],
                statuses: vec![],
                staff_id: None,
                search: None,
                discounted_only: false,
                include_cancelled: true,
            };
            let both = crate::insights::sales_summary(&db, &admin, &filter)
                .await
                .unwrap();
            assert_eq!(both.orders, 2);

            assert!(trash_order(&db, &staff, &test.order_id)
                .await
                .unwrap_err()
                .contains("Administrator access"));
            assert!(trash_order(&db, &admin, "missing")
                .await
                .unwrap_err()
                .contains("not found"));
            trash_order(&db, &admin, &test.order_id).await.unwrap();
            assert!(trash_order(&db, &admin, &test.order_id)
                .await
                .unwrap_err()
                .contains("already in the trash"));

            let listed = search_orders(&db, &admin, "", 0, 50, None).await.unwrap();
            assert_eq!(
                listed.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
                vec![kept.order_id.as_str()]
            );
            assert_eq!(order_queue_counts(&db, &admin).await.unwrap().all, 1);
            let after = crate::insights::sales_summary(&db, &admin, &filter)
                .await
                .unwrap();
            assert_eq!(after.orders, 1);
            assert_eq!(after.collected_minor, kept.total_minor);
            let overview = crate::insights::dashboard_overview_at(&db, &admin, Utc::now())
                .await
                .unwrap();
            assert_eq!(overview.today.orders, 1);
            assert_eq!(overview.month_to_date.orders, 1);
            assert_eq!(overview.queue.received, 1);

            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE trashed_at IS NOT NULL AND trashed_by='fixture-admin'")
                .fetch_one(db.writer_pool().unwrap()).await.unwrap();
            assert_eq!(rows, 1);
            let audited: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM counter_audit WHERE action='order_trashed' AND entity_id=?",
            )
            .bind(&test.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(audited, 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn staff_can_take_an_extra_amount_off_one_bill_and_it_is_checked_stored_audited_and_printed() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let with = |manual: Option<i64>| {
                let mut order = order_input(2);
                order.manual_discount_minor = manual;
                order
            };

            // Without one nothing changes, and the amount only subtracts from the subtotal (6000).
            let plain = quote(&db, &staff, &with(None)).await.unwrap();
            assert_eq!(
                (
                    plain.subtotal_minor,
                    plain.manual_discount_minor,
                    plain.total_minor
                ),
                (6000, 0, 6000)
            );
            let extra = quote(&db, &staff, &with(Some(500))).await.unwrap();
            assert_eq!(
                (
                    extra.subtotal_minor,
                    extra.discount_percent_bp,
                    extra.discount_minor,
                    extra.manual_discount_minor,
                    extra.total_minor
                ),
                (6000, 0, 500, 500, 5500)
            );
            // It adds to an automatic discount (10% of 6000 is 600), and may take the rest to zero.
            set_discount(&db, &admin, None, 1000, true, "Shop")
                .await
                .unwrap();
            let both = quote(&db, &staff, &with(Some(500))).await.unwrap();
            assert_eq!(
                (
                    both.discount_percent_bp,
                    both.discount_minor,
                    both.manual_discount_minor,
                    both.total_minor
                ),
                (1000, 1100, 500, 4900)
            );
            let everything = quote(&db, &staff, &with(Some(5400))).await.unwrap();
            assert_eq!(everything.total_minor, 0);
            // Not below zero, and not a negative one.
            assert!(quote(&db, &staff, &with(Some(5401)))
                .await
                .unwrap_err()
                .contains("more than the customer owes"));
            assert!(quote(&db, &staff, &with(Some(-1)))
                .await
                .unwrap_err()
                .contains("less than zero"));
            set_discount(&db, &admin, None, 1000, false, "Shop")
                .await
                .unwrap();

            // The reviewed quote must be for this very discount.
            let reviewed_without = quote(&db, &staff, &with(None)).await.unwrap();
            let mismatch = save_order(
                &db,
                &staff,
                SaveInput {
                    print_preferences: None,
                    order: with(Some(500)),
                    reviewed_quote: reviewed_without,
                    idempotency_key: "mismatch".into(),
                    payment: None,
                },
            )
            .await;
            assert!(mismatch.unwrap_err().contains("Review the refreshed quote"));

            // Saved: the total, the stored discount (fixed rupees), the bill, and an audit entry.
            let saved = save_with(&db, &staff, with(Some(500)), "extra-discount")
                .await
                .unwrap();
            assert_eq!(saved.total_minor, 5500);
            let stored: (String, f64, f64, f64) = sqlx::query_as("SELECT discount_type,discount_value,discount_amount,total_amount FROM orders WHERE id=?")
                .bind(&saved.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(stored, ("fixed".to_string(), 5.0, 5.0, 55.0));
            let payload: String = sqlx::query_scalar(
                "SELECT payload_json FROM print_jobs WHERE order_id=? AND kind='bill'",
            )
            .bind(&saved.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let crate::printing::PrintDocument::Bill(bill) =
                serde_json::from_str(&payload).unwrap()
            else {
                panic!("a bill document");
            };
            assert_eq!((bill.discount_minor, bill.discount_percent_bp), (500, 0));
            let audit: (String, String) = sqlx::query_as("SELECT actor_id,details_json FROM counter_audit WHERE action='order_manual_discount' AND entity_id=?")
                .bind(&saved.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(audit.0, "fixture-staff");
            let details: serde_json::Value = serde_json::from_str(&audit.1).unwrap();
            assert_eq!(
                (
                    details["manualDiscountMinor"].as_i64(),
                    details["automaticDiscountMinor"].as_i64(),
                    details["subtotalMinor"].as_i64()
                ),
                (Some(500), Some(0), Some(6000))
            );

            // The printed bill says plain "Discount" for it, with no percentage.
            let preview = preview_order_bill(&db, &staff, &saved.order_id)
                .await
                .unwrap();
            let text = preview_text(&preview);
            assert!(
                text.iter().any(|line| line == "Discount: -\u{20b9}5.00"),
                "{text:?}"
            );
            assert!(
                !text.iter().any(|line| line.starts_with("Discount (")),
                "{text:?}"
            );

            // An order with no extra discount leaves no such audit entry and keeps its percentage label.
            set_discount(&db, &admin, None, 1000, true, "Shop")
                .await
                .unwrap();
            let automatic = save_with(&db, &staff, with(None), "automatic-only")
                .await
                .unwrap();
            let none: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM counter_audit WHERE action='order_manual_discount' AND entity_id=?")
                .bind(&automatic.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(none, 0);
            let preview = preview_order_bill(&db, &staff, &automatic.order_id)
                .await
                .unwrap();
            assert!(preview_text(&preview)
                .iter()
                .any(|line| line.starts_with("Discount (10%)")));
            let stored: (String, f64) =
                sqlx::query_as("SELECT discount_type,discount_value FROM orders WHERE id=?")
                    .bind(&automatic.order_id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(stored, ("percentage".to_string(), 10.0));

            // The preview of an order still being taken shows the extra discount too.
            let draft = preview_draft_bill(&db, &staff, &with(Some(300)))
                .await
                .unwrap();
            assert!(preview_text(&draft)
                .iter()
                .any(|line| line.starts_with("Discount")));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_discount_or_rate_changed_after_review_blocks_the_save() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let reviewed = quote(&db, &staff, &order_input(1)).await.unwrap();
            let save = |key: &str| SaveInput {
                print_preferences: None,
                order: order_input(1),
                reviewed_quote: reviewed.clone(),
                idempotency_key: key.into(),
                payment: pay(reviewed.total_minor),
            };
            set_discount(&db, &admin, None, 1000, true, "")
                .await
                .unwrap();
            let blocked = save_order(&db, &staff, save("stale-discount"))
                .await
                .unwrap_err();
            assert!(
                blocked.contains("Rates or the promised time changed"),
                "{blocked}"
            );
            let orders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(orders, 0);
            cleanup(db, path).await;
        });
    }

    fn ist_instant(text: &str) -> chrono::DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// Saves `order` as if it were received at `at`, with an optional advance.
    async fn save_at(
        db: &DatabaseState,
        session: &CounterSession,
        order: OrderInput,
        key: &str,
        at: chrono::DateTime<Utc>,
        payment: Option<PaymentInput>,
    ) -> Result<SavedOrder, String> {
        let reviewed_quote = quote_at(db.writer_pool().unwrap(), &order, at).await?;
        save_order_at(
            db,
            session,
            SaveInput {
                print_preferences: None,
                order,
                reviewed_quote,
                idempotency_key: key.into(),
                payment,
            },
            at,
        )
        .await
    }

    /// Stored payment status and `(kind, amount in paise)` for each payment, oldest first.
    async fn payment_state(db: &DatabaseState, order_id: &str) -> (String, Vec<(String, i64)>) {
        let p = db.writer_pool().unwrap();
        let status: String = sqlx::query_scalar("SELECT payment_status FROM orders WHERE id=?")
            .bind(order_id)
            .fetch_one(p)
            .await
            .unwrap();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT kind,CAST(ROUND(amount*100) AS INTEGER) FROM payments WHERE order_id=? ORDER BY recorded_at",
        )
        .bind(order_id)
        .fetch_all(p)
        .await
        .unwrap();
        (status, rows)
    }

    async fn document_by_job(db: &DatabaseState, job_id: &str) -> crate::printing::PrintDocument {
        let payload: String = sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE id=?")
            .bind(job_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
        serde_json::from_str(&payload).unwrap()
    }

    /// The document queued when the order was saved (not a reprint).
    async fn saved_document(
        db: &DatabaseState,
        order_id: &str,
        kind: &str,
    ) -> crate::printing::PrintDocument {
        let id: String = sqlx::query_scalar(
            "SELECT id FROM print_jobs WHERE order_id=? AND kind=? AND source_job_id IS NULL",
        )
        .bind(order_id)
        .bind(kind)
        .fetch_one(db.writer_pool().unwrap())
        .await
        .unwrap();
        document_by_job(db, &id).await
    }

    #[test]
    fn bill_numbers_restart_each_ist_day_and_a_retry_keeps_its_number() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let morning = ist_instant("2026-10-17T10:00:00+05:30");
            let first = save_at(&db, &staff, order_input(1), "day-1-first", morning, None)
                .await
                .unwrap();
            assert_eq!(first.order_number, "202610170001");
            assert_eq!(first.pieces[0].short_id, "2610170001-1");
            let late = save_at(
                &db,
                &staff,
                order_input(1),
                "day-1-late",
                ist_instant("2026-10-17T23:59:00+05:30"),
                None,
            )
            .await
            .unwrap();
            assert_eq!(late.order_number, "202610170002");
            // 18:29:59 UTC is still the 17th in IST; 18:30 UTC is already the 18th.
            let last_of_day = save_at(
                &db,
                &staff,
                order_input(1),
                "day-1-last",
                ist_instant("2026-10-17T18:29:59Z"),
                None,
            )
            .await
            .unwrap();
            assert_eq!(last_of_day.order_number, "202610170003");
            let next_day = save_at(
                &db,
                &staff,
                order_input(1),
                "day-2-first",
                ist_instant("2026-10-17T18:30:00Z"),
                None,
            )
            .await
            .unwrap();
            assert_eq!(next_day.order_number, "202610180001");
            assert_eq!(next_day.pieces[0].short_id, "2610180001-1");
            let retry = save_at(&db, &staff, order_input(1), "day-1-first", morning, None)
                .await
                .unwrap();
            assert_eq!(
                (retry.order_id, retry.order_number),
                (first.order_id, first.order_number)
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_advance_is_optional_and_can_cover_part_or_all_of_the_total() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let at = ist_instant("2026-10-17T10:00:00+05:30");
            let total = quote(&db, &staff, &order_input(1))
                .await
                .unwrap()
                .total_minor;
            let none = save_at(&db, &staff, order_input(1), "advance-none", at, None)
                .await
                .unwrap();
            assert_eq!((none.paid_minor, none.balance_minor), (0, total));
            assert_eq!(
                payment_state(&db, &none.order_id).await,
                ("unpaid".to_string(), vec![])
            );
            let partial = save_at(
                &db,
                &staff,
                order_input(1),
                "advance-part",
                at,
                pay(total / 2),
            )
            .await
            .unwrap();
            assert_eq!(
                (partial.paid_minor, partial.balance_minor),
                (total / 2, total - total / 2)
            );
            assert_eq!(
                payment_state(&db, &partial.order_id).await,
                (
                    "partially_paid".to_string(),
                    vec![("advance".to_string(), total / 2)]
                )
            );
            let full = save_at(&db, &staff, order_input(1), "advance-full", at, pay(total))
                .await
                .unwrap();
            assert_eq!((full.paid_minor, full.balance_minor), (total, 0));
            assert_eq!(
                payment_state(&db, &full.order_id).await,
                ("paid".to_string(), vec![("advance".to_string(), total)])
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_advance_above_the_total_or_invalid_is_refused_and_saves_nothing() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let at = ist_instant("2026-10-17T10:00:00+05:30");
            let total = quote(&db, &staff, &order_input(1))
                .await
                .unwrap()
                .total_minor;
            let attempts = [
                ("over", total + 1, "cash", "more than the order total"),
                ("zero", 0, "cash", "valid initial payment"),
                ("negative", -1, "cash", "valid initial payment"),
                ("method", total, "barter", "valid initial payment"),
            ];
            for (key, amount, method, expected) in attempts {
                let payment = PaymentInput {
                    amount_minor: amount,
                    method: method.into(),
                    reference: None,
                };
                let error = save_at(&db, &staff, order_input(1), key, at, Some(payment))
                    .await
                    .unwrap_err();
                assert!(error.contains(expected), "{key}: {error}");
            }
            let orders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(orders, 0);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_fully_discounted_order_needs_no_payment_and_refuses_one() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let at = ist_instant("2026-10-17T10:00:00+05:30");
            set_discount(&db, &admin, None, 10_000, true, "Free")
                .await
                .unwrap();
            let free = save_at(&db, &staff, order_input(1), "free", at, None)
                .await
                .unwrap();
            assert_eq!(
                (free.total_minor, free.paid_minor, free.balance_minor),
                (0, 0, 0)
            );
            assert_eq!(payment_state(&db, &free.order_id).await.0, "paid");
            let error = save_at(&db, &staff, order_input(1), "free-paid", at, pay(100))
                .await
                .unwrap_err();
            assert!(error.contains("No payment is due"), "{error}");
            cleanup(db, path).await;
        });
    }

    #[test]
    fn quote_lines_carry_the_service_key_that_decides_tagging() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut order = order_input(1);
            order.items = ["svc-wash", "svc-iron", "svc-wash-iron", "svc-dry-clean"]
                .into_iter()
                .map(|service| LineInput {
                    garment_id: "g-shirt".into(),
                    service_id: service.into(),
                    quantity: 1,
                    unit_price_override_minor: None,
                })
                .collect();
            let quoted = quote(&db, &staff, &order).await.unwrap();
            assert_eq!(
                quoted
                    .lines
                    .iter()
                    .map(|line| line.service_key.as_str())
                    .collect::<Vec<_>>(),
                vec!["wash", "iron", "wash_iron", "dry_clean"]
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_all_iron_order_has_untagged_pieces_a_bill_and_no_tags_job() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut order = order_input(2);
            order.items[0].service_id = "svc-iron".into();
            let total = quote(&db, &staff, &order).await.unwrap().total_minor;
            let saved = save_at(
                &db,
                &staff,
                order,
                "all-iron",
                ist_instant("2026-10-17T10:00:00+05:30"),
                pay(total),
            )
            .await
            .unwrap();
            assert_eq!(saved.pieces.len(), 2);
            assert!(saved.pieces.iter().all(|piece| !piece.tagged));
            assert_eq!(
                saved
                    .print_jobs
                    .iter()
                    .map(|job| job.kind.as_str())
                    .collect::<Vec<_>>(),
                vec!["bill"]
            );
            let refused = reprint_output(
                &db,
                &staff,
                &saved.order_id,
                "tags",
                vec![saved.pieces[0].short_id.clone()],
                "iron-tags",
            )
            .await
            .unwrap_err();
            assert_eq!(refused, "This order has no tags to reprint.");
            reprint_output(&db, &staff, &saved.order_id, "bill", vec![], "iron-bill")
                .await
                .unwrap();
            cleanup(db, path).await;
        });
    }

    #[test]
    fn checkout_can_save_an_order_without_printing_and_print_its_bill_later() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = order_input(2);
            let reviewed_quote = quote(&db, &staff, &order).await.unwrap();
            let submission = |print_bill| SaveInput {
                order: order.clone(),
                idempotency_key: "no-checkout-output".into(),
                payment: None,
                reviewed_quote: reviewed_quote.clone(),
                print_preferences: Some(PrintPreferences {
                    print_bill,
                    tags: vec![TagChoice {
                        garment_id: order.items[0].garment_id.clone(),
                        service_id: order.items[0].service_id.clone(),
                        tagged: false,
                    }],
                }),
            };
            let saved = save_order(&db, &staff, submission(false)).await.unwrap();
            assert_eq!(saved.pieces.len(), 2);
            assert!(saved.pieces.iter().all(|piece| !piece.tagged));
            assert_eq!(saved.print_jobs.len(), 1);
            let bill = &saved.print_jobs[0];
            assert_eq!(
                (bill.kind.as_str(), bill.state.as_str()),
                ("bill", "skipped")
            );
            let repeated = save_order(&db, &staff, submission(false)).await.unwrap();
            assert_eq!(repeated.order_id, saved.order_id);
            assert_eq!(repeated.print_jobs[0].id, bill.id);
            assert!(save_order(&db, &staff, submission(true))
                .await
                .unwrap_err()
                .contains("different order draft"));

            drop(db);
            let db = DatabaseState::open(path.clone()).await;
            let jobs = dispatch_jobs(&db, &staff, &saved.order_id).await.unwrap();
            assert_eq!(
                jobs[0].state, "skipped",
                "saving needs no printer for this order"
            );
            assert_eq!(
                dispatch_job(&db, &staff, &bill.id).await.unwrap().state,
                "skipped"
            );
            assert!(retry_job(&db, &staff, &bill.id, true).await.is_err());
            assert!(!preview_order_bill(&db, &staff, &saved.order_id)
                .await
                .unwrap()
                .pages
                .is_empty());
            let reprint =
                reprint_output(&db, &staff, &saved.order_id, "bill", vec![], "bill-later")
                    .await
                    .unwrap();
            assert_ne!(reprint.id, bill.id);
            assert_eq!(reprint.state, "pending");
            cancel_order(&db, &admin, &saved.order_id, "Wrong customer")
                .await
                .unwrap();
            let jobs = list_jobs(&db, &staff, Some(&saved.order_id)).await.unwrap();
            assert_eq!(
                jobs.iter().find(|job| job.id == bill.id).unwrap().state,
                "skipped"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn tag_overrides_apply_per_line_and_survive_a_quantity_edit() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut order = order_input(1);
            order.items.push(LineInput {
                service_id: "svc-iron".into(),
                ..order.items[0].clone()
            });
            let choice = |line: &LineInput, tagged| TagChoice {
                garment_id: line.garment_id.clone(),
                service_id: line.service_id.clone(),
                tagged,
            };
            let reviewed_quote = quote(&db, &staff, &order).await.unwrap();
            let submission = |tags| SaveInput {
                order: order.clone(),
                idempotency_key: "tag-overrides".into(),
                payment: None,
                reviewed_quote: reviewed_quote.clone(),
                print_preferences: Some(PrintPreferences {
                    print_bill: false,
                    tags,
                }),
            };
            assert!(save_order(
                &db,
                &staff,
                submission(vec![
                    choice(&order.items[0], false),
                    choice(&order.items[0], true)
                ]),
            )
            .await
            .unwrap_err()
            .contains("once for each order line"));
            let unrelated = LineInput {
                garment_id: "g-other".into(),
                ..order.items[0].clone()
            };
            assert!(
                save_order(&db, &staff, submission(vec![choice(&unrelated, false)]))
                    .await
                    .unwrap_err()
                    .contains("outside the order")
            );

            let saved = save_order(
                &db,
                &staff,
                submission(vec![
                    choice(&order.items[0], false),
                    choice(&order.items[1], true),
                ]),
            )
            .await
            .unwrap();
            assert_eq!(
                (saved.pieces[0].position, saved.pieces[0].tagged),
                (1, true)
            );
            assert_eq!(
                (saved.pieces[1].position, saved.pieces[1].tagged),
                (2, false)
            );
            let crate::printing::PrintDocument::Tags(tags) =
                saved_document(&db, &saved.order_id, "tags").await
            else {
                panic!("tag document expected");
            };
            assert_eq!(tags.pieces.len(), 1);
            assert_eq!(tags.pieces[0].piece_id, saved.pieces[0].short_id);
            assert_eq!(tags.pieces[0].service, reviewed_quote.lines[1].service);
            assert_eq!((tags.pieces[0].position, tags.pieces[0].total), (1, 1));
            assert!(saved
                .print_jobs
                .iter()
                .any(|job| job.kind == "tags" && job.state == "pending"));

            order.items[0].quantity = 2;
            order.items[1].quantity = 2;
            let reviewed_total_minor = quote(&db, &admin, &order).await.unwrap().total_minor;
            let edited = edit_order(
                &db,
                &admin,
                &saved.order_id,
                EditOrderInput {
                    order,
                    reason: "Correct quantity".into(),
                    reviewed_total_minor,
                },
            )
            .await
            .unwrap();
            let pieces = edited
                .pieces
                .iter()
                .map(|piece| (piece.position, piece.tagged, &piece.service))
                .collect::<Vec<_>>();
            let iron = &reviewed_quote.lines[1].service;
            let wash = &reviewed_quote.lines[0].service;
            assert_eq!(
                pieces,
                vec![
                    (1, true, iron),
                    (2, true, iron),
                    (3, false, wash),
                    (4, false, wash)
                ]
            );
            assert!(edited
                .print_jobs
                .iter()
                .filter(|job| job.kind == "bill")
                .all(|job| job.state == "skipped"));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_mixed_order_numbers_tagged_pieces_first_and_tags_carry_only_them() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            // Ironing is listed first, but the tagged services must still take positions 1..T.
            let order = OrderInput {
                customer: CustomerInput {
                    name: format!("  {}  ", "Ab".repeat(40)),
                    phone: "+91 98765 43210".into(),
                    customer_id: None,
                    address: None,
                },
                items: [("svc-iron", 2), ("svc-wash", 1), ("svc-dry-clean", 1)]
                    .into_iter()
                    .map(|(service, quantity)| LineInput {
                        garment_id: "g-shirt".into(),
                        service_id: service.into(),
                        quantity,
                        unit_price_override_minor: None,
                    })
                    .collect(),
                manual_discount_minor: None,
            };
            let total = quote(&db, &staff, &order).await.unwrap().total_minor;
            let saved = save_at(
                &db,
                &staff,
                order,
                "mixed",
                ist_instant("2026-10-17T10:00:00+05:30"),
                pay(total),
            )
            .await
            .unwrap();
            assert_eq!(
                saved.pieces.iter().map(|p| p.position).collect::<Vec<_>>(),
                vec![1, 2, 3, 4]
            );
            assert_eq!(
                saved.pieces.iter().map(|p| p.tagged).collect::<Vec<_>>(),
                vec![true, true, false, false]
            );
            assert!(saved.pieces.iter().all(|p| p.total == 4));
            for piece in &saved.pieces {
                assert_eq!(
                    piece.short_id,
                    format!(
                        "{}{}-{}",
                        &saved.order_number[2..8],
                        &saved.order_number[8..],
                        piece.position
                    )
                );
            }
            let tagged_ids: Vec<String> = saved
                .pieces
                .iter()
                .filter(|p| p.tagged)
                .map(|p| p.short_id.clone())
                .collect();
            let crate::printing::PrintDocument::Tags(tags) =
                saved_document(&db, &saved.order_id, "tags").await
            else {
                panic!("tag document expected")
            };
            assert_eq!(
                tags.pieces
                    .iter()
                    .map(|p| (p.piece_id.clone(), p.position, p.total))
                    .collect::<Vec<_>>(),
                vec![(tagged_ids[0].clone(), 1, 2), (tagged_ids[1].clone(), 2, 2)]
            );
            assert_eq!(tags.customer_name, "Ab".repeat(30));
            assert_eq!(tags.customer_phone, "9876543210");
            assert_eq!(tags.order_number, saved.order_number);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_bill_reprint_shows_money_received_after_the_first_save() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let at = ist_instant("2026-10-17T10:00:00+05:30");
            let total = quote(&db, &staff, &order_input(1))
                .await
                .unwrap()
                .total_minor;
            let advance = total / 2;
            let saved = save_at(
                &db,
                &staff,
                order_input(1),
                "bill-advance",
                at,
                pay(advance),
            )
            .await
            .unwrap();
            let crate::printing::PrintDocument::Bill(first_bill) =
                saved_document(&db, &saved.order_id, "bill").await
            else {
                panic!("bill document expected")
            };
            assert_eq!(
                (first_bill.paid_minor, first_bill.balance_minor),
                (advance, total - advance)
            );
            let settled = record_payment(
                &db,
                &staff,
                &saved.order_id,
                RecordPaymentInput {
                    amount_minor: total - advance,
                    method: "upi".into(),
                    reference: Some("UTR-BILL".into()),
                    idempotency_key: "bill-balance".into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(settled.balance_minor, 0);
            let reprint =
                reprint_output(&db, &staff, &saved.order_id, "bill", vec![], "bill-again")
                    .await
                    .unwrap();
            let crate::printing::PrintDocument::Bill(bill) =
                document_by_job(&db, &reprint.id).await
            else {
                panic!("bill document expected")
            };
            assert_eq!((bill.paid_minor, bill.balance_minor), (total, 0));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn payment_status_follows_the_amounts_and_cancellation() {
        assert_eq!(derive_payment_status(1000, 0, false), "unpaid");
        assert_eq!(derive_payment_status(1000, 400, false), "partially_paid");
        assert_eq!(derive_payment_status(1000, 1000, false), "paid");
        assert_eq!(derive_payment_status(1000, 1200, false), "overpaid");
        assert_eq!(derive_payment_status(0, 0, false), "paid");
        assert_eq!(derive_payment_status(1000, 400, true), "unpaid");
        assert_eq!(derive_payment_status(1000, 1000, true), "unpaid");
    }

    #[test]
    fn tag_customer_names_are_cut_to_sixty_characters_not_bytes() {
        assert_eq!(tag_customer_name("  Asha Patil  "), "Asha Patil");
        assert_eq!(tag_customer_name(&"ā".repeat(70)), "ā".repeat(60));
        // A cut that lands on a space must not leave a trailing space on the tag.
        assert_eq!(
            tag_customer_name(&format!("{} Patil", "A".repeat(59))),
            "A".repeat(59)
        );
    }

    #[test]
    fn piece_ids_follow_the_bill_number_and_one_shoe_pair_gets_one_tag() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut order = order_input(2);
            order.items.push(LineInput {
                garment_id: "g-shoes".into(),
                service_id: "svc-wash-only".into(),
                quantity: 3,
                unit_price_override_minor: None,
            });
            let saved = save_with(&db, &staff, order, "mixed").await.unwrap();
            assert_eq!(
                saved.pieces.len(),
                5,
                "two shirts plus three shoe pairs, one tag each"
            );
            // Bill numbers are YYYYMMDD plus a four-digit sequence; piece ids are YYMMDD + sequence.
            assert_eq!(saved.order_number.len(), 12);
            let seq = &saved.order_number[8..];
            for (index, piece) in saved.pieces.iter().enumerate() {
                assert_eq!(
                    piece.short_id,
                    format!("{}{seq}-{}", &saved.order_number[2..8], index + 1)
                );
                assert_eq!((piece.position, piece.total), (index as u32 + 1, 5));
            }
            let again = save_with(&db, &staff, order_input(1), "second")
                .await
                .unwrap();
            assert_ne!(again.order_number, saved.order_number);
            assert!(again
                .pieces
                .iter()
                .all(|p| !saved.pieces.iter().any(|q| q.short_id == p.short_id)));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_incomplete_collection_changes_nothing() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = save_with(&db, &staff, order_input(3), "to-collect")
                .await
                .unwrap();
            update_order_status(&db, &staff, &order.order_id, "ready")
                .await
                .unwrap();
            let ids: Vec<String> = order.pieces.iter().map(|p| p.id.clone()).collect();
            let err = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids[..2].to_vec(),
                "partial",
                None,
            )
            .await
            .unwrap_err();
            assert!(err.contains("Every order piece"), "{err}");
            let matches: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM piece_matches WHERE order_id=?")
                    .bind(&order.order_id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(
                matches, 0,
                "a rejected collection leaves no partial checklist behind"
            );
            let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id=?")
                .bind(&order.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(status, "ready");
            let requests: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM counter_collection_requests")
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(requests, 0);
            // Wrong-order and duplicate IDs are also rejected.
            let wrong = collect_order(
                &db,
                &staff,
                &order.order_id,
                vec!["nope".into(); 3],
                "wrong",
                None,
            )
            .await;
            assert!(wrong.is_err());
            let done = collect_order(&db, &staff, &order.order_id, ids.clone(), "all", None)
                .await
                .unwrap();
            assert_eq!(done.status, "collected");
            // The same request key is idempotent; a different key cannot collect again.
            let again = collect_order(&db, &staff, &order.order_id, ids.clone(), "all", None)
                .await
                .unwrap();
            assert_eq!(again.status, "collected");
            assert!(
                collect_order(&db, &staff, &order.order_id, ids, "other", None)
                    .await
                    .is_err()
            );
            assert!(
                collect_order(&db, &staff, "missing-order", vec![], "ghost", None)
                    .await
                    .is_err()
            );
            cleanup(db, path).await;
        });
    }

    fn temp_folder(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "counter-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn only_admins_manage_backups_and_the_second_folder_is_validated() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            assert!(backup_settings(&db, &staff).await.is_err());
            assert!(set_backup_mirror(&db, &staff, None).await.is_err());
            assert!(backup_now(&db, &staff).await.is_err());

            let initial = backup_settings(&db, &admin).await.unwrap();
            assert!(initial.folder.ends_with("backups"));
            assert_eq!((initial.mirror_dir, initial.last_backup_at), (None, None));

            let mirror = temp_folder("mirror");
            let relative = set_backup_mirror(&db, &admin, Some("backups-here"))
                .await
                .unwrap_err();
            assert!(relative.contains("full path"), "{relative}");
            let missing = mirror.join("not-there");
            let absent = set_backup_mirror(&db, &admin, missing.to_str())
                .await
                .unwrap_err();
            assert!(absent.contains("does not exist"), "{absent}");
            let data_dir = path.parent().unwrap().to_path_buf();
            let inside = data_dir.join("inner");
            std::fs::create_dir_all(&inside).unwrap();
            for own in [data_dir.to_str().unwrap(), inside.to_str().unwrap()] {
                let refused = set_backup_mirror(&db, &admin, Some(own)).await.unwrap_err();
                assert!(refused.contains("outside"), "{refused}");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let locked = temp_folder("locked");
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
                let writable = std::fs::write(locked.join("probe"), b"x").is_ok();
                if !writable {
                    let refused = set_backup_mirror(&db, &admin, locked.to_str())
                        .await
                        .unwrap_err();
                    assert!(refused.contains("cannot be written"), "{refused}");
                }
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            }

            if cfg!(windows) {
                let refused = set_backup_mirror(&db, &admin, mirror.to_str())
                    .await
                    .unwrap_err();
                assert!(refused.contains("different drive"), "{refused}");
                assert_eq!(backup_now(&db, &admin).await.unwrap().mirror_dir, None);
            } else {
                set_backup_mirror(&db, &admin, Some(&format!("  {}  ", mirror.display())))
                    .await
                    .unwrap();
                let done = backup_now(&db, &admin).await.unwrap();
                assert_eq!(done.mirror_dir.as_deref(), mirror.to_str());
                assert_eq!(done.mirror_status.as_deref(), Some("ok"));
                assert!(done.last_backup_at.is_some());
                let target = db.mirror_target(&mirror).await;
                assert!(
                    target.is_dir(),
                    "the per-computer folder is made when the folder is chosen"
                );
                let copies = std::fs::read_dir(&target)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().starts_with("laundry-"))
                    .count();
                assert_eq!(
                    copies, 1,
                    "the backup went into this computer's own subfolder"
                );
                assert_eq!(
                    std::fs::read_dir(&mirror)
                        .unwrap()
                        .filter_map(Result::ok)
                        .count(),
                    1,
                    "nothing else is written into the chosen folder"
                );
            }

            set_backup_mirror(&db, &admin, Some("   ")).await.unwrap();
            let cleared = backup_now(&db, &admin).await.unwrap();
            assert_eq!((cleared.mirror_dir, cleared.mirror_status), (None, None));
            set_backup_mirror(&db, &admin, None).await.unwrap();
            cleanup(db, path).await;
            let _ = std::fs::remove_dir_all(mirror);
        });
    }

    #[test]
    fn backup_trouble_is_shown_at_sign_in_and_cleared_by_the_next_good_backup() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            assert_eq!(bootstrap(&db, &admin).await.unwrap().warning, None);
            db.record_backup_failure("The disk is full").await;
            let warning = bootstrap(&db, &admin).await.unwrap().warning.unwrap();
            assert!(
                warning.contains("The disk is full") && warning.contains("Admin > Backups"),
                "{warning}"
            );
            backup_now(&db, &admin).await.unwrap();
            assert_eq!(bootstrap(&db, &admin).await.unwrap().warning, None);
            assert_eq!(
                join_warnings(Some("a".into()), Some("b".into())).as_deref(),
                Some("a b")
            );
            assert_eq!(join_warnings(None, Some("b".into())).as_deref(), Some("b"));
            assert_eq!(join_warnings(Some("a".into()), None).as_deref(), Some("a"));
            assert_eq!(join_warnings(None, None), None);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn staged_restore_blocks_changing_the_backup_folder() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            std::fs::write(
                crate::storage::pending_restore_path_for_tests(&path),
                b"staged",
            )
            .unwrap();
            let refused = set_backup_mirror(&db, &admin, None).await.unwrap_err();
            assert!(refused.contains("restore is staged"), "{refused}");
            cleanup(db, path).await;
        });
    }

    async fn seed_admin_with_pin(db: &DatabaseState, pin: &str) -> CounterSession {
        let session = admin_fixture(db).await;
        let salt = "initial-salt";
        sqlx::query("UPDATE counter_accounts SET pin_hash=?,pin_salt=?,failed_attempts=5,locked_until='2999-01-01T00:00:00Z',active=0 WHERE id='fixture-admin'")
            .bind(hash_pin(pin, salt))
            .bind(salt)
            .execute(db.writer_pool().unwrap())
            .await
            .unwrap();
        session
    }

    #[test]
    fn a_reset_file_replaces_a_forgotten_admin_pin_once() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            assert_eq!(
                apply_admin_pin_reset_file(&db).await,
                None,
                "no file, nothing to do"
            );
            let _ = seed_admin_with_pin(&db, "1111").await;
            let file = path.parent().unwrap().join(ADMIN_PIN_RESET_FILE);
            std::fs::write(&file, "  2468 \n").unwrap();
            let notice = apply_admin_pin_reset_file(&db).await.unwrap();
            assert!(notice.contains("was reset"), "{notice}");
            assert!(!file.exists());
            assert_eq!(
                apply_admin_pin_reset_file(&db).await,
                None,
                "applied only once"
            );

            let session = CounterSession::default();
            assert!(login(&db, &session, "fixture-admin".into(), "1111".into())
                .await
                .is_err());
            let account = login(&db, &session, "fixture-admin".into(), "2468".into())
                .await
                .unwrap();
            assert_eq!((account.role.as_str(), account.active), ("admin", true));
            let audited: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM counter_audit WHERE action='admin_pin_reset_by_file'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(audited, 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn staff_get_an_unusable_legacy_credential_so_their_pin_is_never_stored_with_a_fast_hash() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let created = create_staff(
                &db,
                &admin,
                AccountInput {
                    full_name: "Asha".into(),
                    pin: "5678".into(),
                },
            )
            .await
            .unwrap();
            let (hash, salt): (String, String) =
                sqlx::query_as("SELECT pin_hash,pin_salt FROM local_users WHERE id=?")
                    .bind(&created.id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_ne!(hash, legacy_hash("5678", &salt));
            let (other_hash, _) = unusable_legacy_credential();
            assert_ne!(hash, other_hash, "every credential is random");
            update_staff(&db, &admin, &created.id, None, Some("9999"))
                .await
                .unwrap();
            let (after, _): (String, String) =
                sqlx::query_as("SELECT pin_hash,pin_salt FROM local_users WHERE id=?")
                    .bind(&created.id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(
                after, hash,
                "a PIN reset never writes a PIN-derived hash to the legacy table"
            );
            let session = CounterSession::default();
            assert!(login(&db, &session, created.id.clone(), "9999".into())
                .await
                .is_ok());
            assert!(login(&db, &session, created.id, "5678".into())
                .await
                .is_err());
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_unusable_reset_file_is_deleted_with_the_reason_and_changes_nothing() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let dir = path.parent().unwrap().to_path_buf();
            let file = dir.join(ADMIN_PIN_RESET_FILE);

            // No administrator yet.
            std::fs::write(&file, "2468").unwrap();
            let none = apply_admin_pin_reset_file(&db).await.unwrap();
            assert!(none.contains("no administrator exists"), "{none}");
            assert!(!file.exists(), "no PIN is left on disk");

            let _ = seed_admin_with_pin(&db, "1111").await;
            for bad in ["12", "123456789", "12ab", ""] {
                std::fs::write(&file, bad).unwrap();
                let notice = apply_admin_pin_reset_file(&db).await.unwrap();
                assert!(
                    notice.contains("not reset")
                        && notice.contains("PIN must contain 4 to 8 digits"),
                    "{bad}: {notice}"
                );
                assert!(!file.exists(), "{bad}");
            }
            std::fs::write(&file, [0xFF, 0xFF, 0xFF]).unwrap();
            let binary = apply_admin_pin_reset_file(&db).await.unwrap();
            assert!(binary.contains("not valid text"), "{binary}");
            assert!(!file.exists());
            // A folder named like the file cannot be read.
            std::fs::create_dir(&file).unwrap();
            let unreadable = apply_admin_pin_reset_file(&db).await.unwrap();
            assert!(unreadable.contains("could not be read"), "{unreadable}");
            std::fs::remove_dir(&file).unwrap();

            let session = CounterSession::default();
            sqlx::query("UPDATE counter_accounts SET active=1,failed_attempts=0,locked_until=NULL WHERE id='fixture-admin'")
                .execute(db.writer_pool().unwrap()).await.unwrap();
            assert!(
                login(&db, &session, "fixture-admin".into(), "1111".into())
                    .await
                    .is_ok(),
                "no rejected file changed the PIN"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn reset_files_saved_by_windows_editors_are_understood() {
        let utf16le = |text: &str| {
            let mut bytes = vec![0xFF, 0xFE];
            for unit in text.encode_utf16() {
                bytes.extend(unit.to_le_bytes());
            }
            bytes
        };
        let utf16be = |text: &str| {
            let mut bytes = vec![0xFE, 0xFF];
            for unit in text.encode_utf16() {
                bytes.extend(unit.to_be_bytes());
            }
            bytes
        };
        assert_eq!(decode_text_file(b"2468\r\n").unwrap().trim(), "2468");
        assert_eq!(decode_text_file(b"\xEF\xBB\xBF2468").unwrap(), "2468");
        assert_eq!(
            decode_text_file(&utf16le("2468\r\n")).unwrap().trim(),
            "2468"
        );
        assert_eq!(decode_text_file(&utf16be("2468")).unwrap(), "2468");
        assert!(
            decode_text_file(&[0xFF, 0xFE, 0x32]).is_err(),
            "cut-off UTF-16"
        );
        assert!(
            decode_text_file(&[0xFF, 0xFE, 0x00, 0xD8]).is_err(),
            "lone surrogate"
        );
        assert!(decode_text_file(&[0xC3, 0x28]).is_err(), "invalid UTF-8");
    }

    #[test]
    fn a_pin_from_a_windows_encoded_file_is_applied() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _ = seed_admin_with_pin(&db, "1111").await;
            let file = path.parent().unwrap().join(ADMIN_PIN_RESET_FILE);
            let mut bytes = vec![0xFF, 0xFE];
            for unit in "1357\r\n".encode_utf16() {
                bytes.extend(unit.to_le_bytes());
            }
            std::fs::write(&file, bytes).unwrap();
            let notice = apply_admin_pin_reset_file(&db).await.unwrap();
            assert!(notice.contains("was reset"), "{notice}");
            let session = CounterSession::default();
            assert!(login(&db, &session, "fixture-admin".into(), "1357".into())
                .await
                .is_ok());
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_staged_restore_stops_the_reset_but_never_leaves_the_pin_file_behind() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _ = seed_admin_with_pin(&db, "1111").await;
            let file = path.parent().unwrap().join(ADMIN_PIN_RESET_FILE);
            std::fs::write(&file, "2468").unwrap();
            std::fs::write(
                crate::storage::pending_restore_path_for_tests(&path),
                b"staged",
            )
            .unwrap();
            let notice = apply_admin_pin_reset_file(&db).await.unwrap();
            assert!(
                notice.contains("not reset") && notice.contains("create it again"),
                "{notice}"
            );
            assert!(
                !file.exists(),
                "a stale file would re-apply an old PIN at a later start"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn phone_numbers_are_recognised_however_they_are_typed() {
        for typed in [
            "9876543210",
            " 98765 43210 ",
            "+91 98765-43210",
            "+919876543210",
            "09876543210",
            "(98765) 43210",
            "९८७६५४३२१०",
            "٩٨٧٦٥٤٣٢١٠",
            "９８７６５４３２１０",
            "98765\u{a0}43210",
        ] {
            assert_eq!(normalize_phone(typed).unwrap(), "9876543210", "{typed}");
        }
        for bad in [
            "",
            "   ",
            "12345",
            "98765432101",
            "98765abc10",
            "+1 415 555 0132 99",
            "9876543210x",
            "919876543210123",
        ] {
            assert!(normalize_phone(bad).is_err(), "{bad}");
        }
        assert_eq!(name_key("  Rita   JOSHI "), "rita joshi");
    }

    #[test]
    fn a_customer_is_found_by_phone_and_name_not_by_phone_alone() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let named = |name: &str, phone: &str| {
                let mut order = order_input(1);
                order.customer.name = name.into();
                order.customer.phone = phone.into();
                order
            };
            let rahul = save_with(&db, &staff, named("Rahul Sharma", "98765 43210"), "rahul-1")
                .await
                .unwrap();
            let rahul_id: String = sqlx::query_scalar("SELECT customer_id FROM orders WHERE id=?")
                .bind(&rahul.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            let stored: String = sqlx::query_scalar("SELECT phone FROM customers WHERE id=?")
                .bind(&rahul_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(stored, "9876543210", "stored in canonical form");
            set_discount(&db, &admin, Some(&rahul_id), 2000, true, "Rahul")
                .await
                .unwrap();

            // The same person typed another way is still Rahul and gets his discount.
            let again = quote(&db, &staff, &named("  rahul   sharma", "+91 9876543210"))
                .await
                .unwrap();
            assert_eq!(again.discount_percent_bp, 2000);
            // Someone else sharing the phone does NOT inherit it, and becomes a separate customer.
            let priya_quote = quote(&db, &staff, &named("Priya Sharma", "9876543210"))
                .await
                .unwrap();
            assert_eq!(priya_quote.discount_percent_bp, 0);
            let priya = save_with(&db, &staff, named("Priya Sharma", "9876543210"), "priya-1")
                .await
                .unwrap();
            let priya_id: String = sqlx::query_scalar("SELECT customer_id FROM orders WHERE id=?")
                .bind(&priya.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_ne!(priya_id, rahul_id);
            let again_order =
                save_with(&db, &staff, named("Rahul Sharma", "9876543210"), "rahul-2")
                    .await
                    .unwrap();
            let again_id: String = sqlx::query_scalar("SELECT customer_id FROM orders WHERE id=?")
                .bind(&again_order.order_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(
                again_id, rahul_id,
                "no duplicate customer for the same person"
            );
            assert_eq!(
                again_order.total_minor, 2400,
                "20% off the 30.00 wash price"
            );

            // Orders keep the canonical phone, and every spelling finds them.
            for query in [
                "9876543210",
                "98765 43210",
                "+91 98765 43210",
                "९८७६५४३२१०",
                "SL",
            ] {
                let found = search_orders(&db, &staff, query, 0, 50, None)
                    .await
                    .unwrap();
                assert!(
                    found.len() >= 3 || query == "SL",
                    "{query}: {}",
                    found.len()
                );
            }
            let customers = search_customers(&db, &staff, "98765 4").await.unwrap();
            assert_eq!(customers.len(), 2, "Rahul and Priya");
            assert!(search_customers(&db, &staff, "9").await.unwrap().is_empty());

            // A name, or any part of one, finds the customer in any case and spacing.
            for query in ["rahul", "  RAHUL ", "ahu", "Priya"] {
                let found = search_customers(&db, &staff, query).await.unwrap();
                assert_eq!(found.len(), 1, "{query}");
            }
            assert!(search_customers(&db, &staff, "R").await.unwrap().is_empty());
            assert!(search_customers(&db, &staff, "zzz")
                .await
                .unwrap()
                .is_empty());
            for wildcard in ["%", "_a", "ra%", "\\"] {
                assert!(
                    search_customers(&db, &staff, wildcard)
                        .await
                        .unwrap()
                        .is_empty(),
                    "{wildcard}"
                );
            }

            // Bad numbers are refused with a clear message at quote and at save.
            for bad in ["12345", "abcdefghij", ""] {
                let refused = quote(&db, &staff, &named("Rita", bad)).await.unwrap_err();
                assert!(
                    refused.contains("10-digit") || refused.contains("only contain digits"),
                    "{bad}: {refused}"
                );
            }
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_address_is_saved_with_a_new_customer_and_fills_an_empty_one_only_once() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let pool = db.writer_pool().unwrap();
            let address_of = |id: &str| {
                let id = id.to_string();
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, Option<String>>(
                        "SELECT address FROM customers WHERE id=?",
                    )
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                }
            };
            let customer_id_of = |order_id: &str| {
                let order_id = order_id.to_string();
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, String>("SELECT customer_id FROM orders WHERE id=?")
                        .bind(order_id)
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                }
            };

            // A new customer keeps the trimmed address, and a blank one is simply no address.
            let mut asha = customer_order("Asha", "9000000001", "svc-wash", 1);
            asha.customer.address = Some("  12 MG Road  ".into());
            let asha_order = save_with(&db, &staff, asha, "asha-1").await.unwrap();
            let asha_id = customer_id_of(&asha_order.order_id).await;
            assert_eq!(address_of(&asha_id).await.as_deref(), Some("12 MG Road"));

            let mut blank = customer_order("Bhavna", "9000000002", "svc-wash", 1);
            blank.customer.address = Some("   ".into());
            let blank_order = save_with(&db, &staff, blank, "bhavna-1").await.unwrap();
            let blank_id = customer_id_of(&blank_order.order_id).await;
            assert_eq!(address_of(&blank_id).await, None);

            // A returning customer with a saved address keeps it when the counter sends a blank one.
            let mut again = customer_order("Asha", "9000000001", "svc-wash", 1);
            again.customer.address = Some("".into());
            let again_order = save_with(&db, &staff, again, "asha-2").await.unwrap();
            assert_eq!(customer_id_of(&again_order.order_id).await, asha_id);
            assert_eq!(address_of(&asha_id).await.as_deref(), Some("12 MG Road"));

            // An empty field may be filled once, but a later address never overwrites it.
            let mut chetan = customer_order("Chetan", "9000000003", "svc-wash", 1);
            let chetan_order = save_with(&db, &staff, chetan.clone(), "chetan-1")
                .await
                .unwrap();
            let chetan_id = customer_id_of(&chetan_order.order_id).await;
            assert_eq!(address_of(&chetan_id).await, None);
            chetan.customer.address = Some("Flat 2, Kothrud".into());
            save_with(&db, &staff, chetan.clone(), "chetan-2")
                .await
                .unwrap();
            assert_eq!(
                address_of(&chetan_id).await.as_deref(),
                Some("Flat 2, Kothrud")
            );
            chetan.customer.address = Some("Somewhere else".into());
            save_with(&db, &staff, chetan, "chetan-3").await.unwrap();
            assert_eq!(
                address_of(&chetan_id).await.as_deref(),
                Some("Flat 2, Kothrud"),
                "the Customers screen is the place to correct a saved address"
            );

            // The same address limit as the Customers screen.
            let mut too_long = customer_order("New Person", "9000000004", "svc-wash", 1);
            too_long.customer.address = Some("a".repeat(301));
            assert!(quote(&db, &staff, &too_long).await.is_err());

            // A failed bill save writes no customer and no address.
            let mut failed = customer_order("Failed Person", "9000000005", "svc-wash", 1);
            failed.customer.address = Some("Nowhere".into());
            let reviewed = quote(&db, &staff, &failed).await.unwrap();
            set_discount(&db, &admin, None, 1000, true, "")
                .await
                .unwrap();
            let error = save_order(
                &db,
                &staff,
                SaveInput {
                    print_preferences: None,
                    order: failed,
                    reviewed_quote: reviewed,
                    idempotency_key: "failed-person-1".into(),
                    payment: None,
                },
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("Rates or the promised time changed"),
                "{error}"
            );
            let created: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM customers WHERE name='Failed Person'")
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(created, 0);

            // A selection only stands while the typed name and mobile still describe it: editing
            // them cannot give someone else on a shared phone Asha's identity or address.
            let mut priya = customer_order("Priya Sharma", "9000000001", "svc-wash", 1);
            priya.customer.customer_id = Some(asha_id.clone());
            priya.customer.address = Some("Priya's flat".into());
            let priya_order = save_with(&db, &staff, priya, "priya-1").await.unwrap();
            let priya_id = customer_id_of(&priya_order.order_id).await;
            assert_ne!(priya_id, asha_id);
            assert_eq!(address_of(&priya_id).await.as_deref(), Some("Priya's flat"));
            assert_eq!(address_of(&asha_id).await.as_deref(), Some("12 MG Road"));

            // Lookup returns the saved address so selecting the customer can show it.
            let found = search_customers(&db, &staff, "Asha").await.unwrap();
            assert_eq!(found[0]["address"], "12 MG Road");
            cleanup(db, path).await;
        });
    }

    #[test]
    fn order_search_lists_recent_orders_matches_literally_and_ignores_one_character() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let first = save_with(&db, &staff, order_input(1), "s-1").await.unwrap();
            let second = save_with(&db, &staff, order_input(2), "s-2").await.unwrap();
            let recent = search_orders(&db, &staff, "", 0, 50, None).await.unwrap();
            assert_eq!(
                recent.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
                vec![second.order_id.as_str(), first.order_id.as_str()]
            );
            assert_eq!(
                search_orders(&db, &staff, "  ", 0, 1, None)
                    .await
                    .unwrap()
                    .len(),
                1,
                "paging applies"
            );
            assert!(search_orders(&db, &staff, "S", 0, 50, None)
                .await
                .unwrap()
                .is_empty());
            for wildcard in ["%%", "__", "\\"] {
                assert!(
                    search_orders(&db, &staff, wildcard, 0, 50, None)
                        .await
                        .unwrap()
                        .is_empty(),
                    "{wildcard} is literal"
                );
            }
            let by_number = search_orders(&db, &staff, &second.order_number, 0, 50, None)
                .await
                .unwrap();
            assert_eq!(by_number.len(), 1);
            assert!(search_orders(&db, &staff, "ab", 0, 0, None).await.is_err());
            cleanup(db, path).await;
        });
    }

    /// An order for `name` and `phone` with one line of `service` (`svc-wash` is tagged, `svc-iron` is not).
    fn customer_order(name: &str, phone: &str, service: &str, quantity: u32) -> OrderInput {
        OrderInput {
            customer: CustomerInput {
                name: name.into(),
                phone: phone.into(),
                customer_id: None,
                address: None,
            },
            items: vec![LineInput {
                garment_id: "g-shirt".into(),
                service_id: service.into(),
                quantity,
                unit_price_override_minor: None,
            }],
            manual_discount_minor: None,
        }
    }

    async fn set_status_directly(db: &DatabaseState, order_id: &str, status: &str) {
        sqlx::query("UPDATE orders SET status=? WHERE id=?")
            .bind(status)
            .bind(order_id)
            .execute(db.writer_pool().unwrap())
            .await
            .unwrap();
    }

    /// Order ids in list order, for the given search text and filter as of `now`.
    async fn listed_in_order(
        db: &DatabaseState,
        session: &CounterSession,
        query: &str,
        filter: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> Vec<String> {
        search_orders_at(db, session, query, 0, 100, filter, now)
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.id)
            .collect()
    }

    /// Order ids for the given search text and filter, sorted, for set comparisons.
    async fn listed_ids(
        db: &DatabaseState,
        session: &CounterSession,
        query: &str,
        filter: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> Vec<String> {
        let mut ids = listed_in_order(db, session, query, filter, now).await;
        ids.sort();
        ids
    }

    fn sorted_ids(orders: &[&SavedOrder]) -> Vec<String> {
        let mut ids: Vec<String> = orders.iter().map(|o| o.order_id.clone()).collect();
        ids.sort();
        ids
    }

    #[test]
    fn each_list_segment_holds_exactly_the_orders_it_should() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            let four_days_ago = now - Duration::days(4);
            // Received today, nothing paid: balance due and in process.
            let unpaid = save_at(
                &db,
                &staff,
                customer_order("Anita", "9000000001", "svc-wash", 1),
                "unpaid",
                now,
                None,
            )
            .await
            .unwrap();
            // Received today, part paid: balance due and in process.
            let part = save_at(
                &db,
                &staff,
                customer_order("Bina", "9000000002", "svc-wash", 1),
                "part",
                now,
                pay(2000),
            )
            .await
            .unwrap();
            // Received today, paid in full, then ready for pickup.
            let paid_ready = save_at(
                &db,
                &staff,
                customer_order("Chetan", "9000000003", "svc-wash", 1),
                "paid-ready",
                now,
                pay(3000),
            )
            .await
            .unwrap();
            update_order_status(&db, &staff, &paid_ready.order_id, "ready")
                .await
                .unwrap();
            // Received four days ago, paid in full, still washing: in process and overdue.
            let late = save_at(
                &db,
                &staff,
                customer_order("Dev", "9000000004", "svc-wash", 1),
                "late",
                four_days_ago,
                pay(3000),
            )
            .await
            .unwrap();
            update_order_status(&db, &staff, &late.order_id, "washing")
                .await
                .unwrap();
            // Received four days ago, nothing paid, ready: owes money but is not overdue.
            let ready_unpaid = save_at(
                &db,
                &staff,
                customer_order("Esha", "9000000005", "svc-wash", 1),
                "ready-unpaid",
                four_days_ago,
                None,
            )
            .await
            .unwrap();
            update_order_status(&db, &staff, &ready_unpaid.order_id, "ready")
                .await
                .unwrap();
            // Collected: set directly here, because collecting needs every piece matched first.
            let collected = save_at(
                &db,
                &staff,
                customer_order("Farid", "9000000006", "svc-wash", 1),
                "collected",
                now,
                pay(3000),
            )
            .await
            .unwrap();
            set_status_directly(&db, &collected.order_id, "collected").await;
            // Cancelled after an advance: the advance is handed back, so nothing is owed.
            let cancelled = save_at(
                &db,
                &staff,
                customer_order("Gita", "9000000007", "svc-wash", 1),
                "cancelled",
                now,
                pay(1000),
            )
            .await
            .unwrap();
            cancel_order(&db, &admin, &cancelled.order_id, "Customer cancelled")
                .await
                .unwrap();
            // Ironing only: no tags, nothing paid, in process.
            let iron = save_at(
                &db,
                &staff,
                customer_order("Hari", "9000000008", "svc-iron", 1),
                "iron",
                now,
                None,
            )
            .await
            .unwrap();

            let everything = [
                &unpaid,
                &part,
                &paid_ready,
                &late,
                &ready_unpaid,
                &collected,
                &cancelled,
                &iron,
            ];
            assert_eq!(
                listed_ids(&db, &staff, "", None, now).await,
                sorted_ids(&everything)
            );
            assert_eq!(
                listed_ids(&db, &staff, "", Some("all"), now).await,
                sorted_ids(&everything)
            );
            assert_eq!(
                listed_ids(&db, &staff, "", Some("ready"), now).await,
                sorted_ids(&[&paid_ready, &ready_unpaid])
            );
            assert_eq!(
                listed_ids(&db, &staff, "", Some("balance_due"), now).await,
                sorted_ids(&[&unpaid, &part, &ready_unpaid, &iron])
            );
            assert_eq!(
                listed_ids(&db, &staff, "", Some("overdue"), now).await,
                sorted_ids(&[&late])
            );
            assert_eq!(
                listed_ids(&db, &staff, "", Some("in_process"), now).await,
                sorted_ids(&[&unpaid, &part, &late, &iron])
            );
            assert_eq!(
                listed_ids(&db, &staff, "", Some("today"), now).await,
                sorted_ids(&[&unpaid, &part, &paid_ready, &collected, &cancelled, &iron])
            );

            // A search narrows a segment; it never widens one.
            assert!(listed_ids(&db, &staff, "Anita", Some("ready"), now)
                .await
                .is_empty());
            assert_eq!(
                listed_ids(&db, &staff, "Anita", Some("balance_due"), now).await,
                sorted_ids(&[&unpaid])
            );

            // The queue counts are the lengths of those lists, and the balance is their summed balance.
            let counts = order_queue_counts_at(&db, &staff, now).await.unwrap();
            assert_eq!(
                counts,
                QueueCounts {
                    ready: 2,
                    balance_due: 4,
                    overdue: 1,
                    in_process: 4,
                    today: 6,
                    all: 8,
                    balance_due_minor: 3000 + 1000 + 3000 + 1000,
                    open: 6,
                    collected: 1,
                }
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn today_is_the_shop_day_in_ist_not_utc() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            // 23:59:59 on 16 October IST is 18:29:59 UTC on the 16th; 00:00 on 17 October IST is 18:30 UTC.
            let last_second = ist_instant("2026-10-16T23:59:59+05:30");
            let first_second = ist_instant("2026-10-17T00:00:00+05:30");
            let yesterday = save_at(
                &db,
                &staff,
                customer_order("Yesterday", "9000000011", "svc-wash", 1),
                "yesterday",
                last_second,
                None,
            )
            .await
            .unwrap();
            let today = save_at(
                &db,
                &staff,
                customer_order("Today", "9000000012", "svc-wash", 1),
                "today",
                first_second,
                None,
            )
            .await
            .unwrap();

            assert_eq!(
                listed_ids(
                    &db,
                    &staff,
                    "",
                    Some("today"),
                    ist_instant("2026-10-17T11:30:00+05:30")
                )
                .await,
                sorted_ids(&[&today])
            );
            // Still the 17th at 23:59:59 IST, and over at 00:00 on the 18th.
            assert_eq!(
                listed_ids(
                    &db,
                    &staff,
                    "",
                    Some("today"),
                    ist_instant("2026-10-17T23:59:59+05:30")
                )
                .await,
                sorted_ids(&[&today])
            );
            assert!(listed_ids(
                &db,
                &staff,
                "",
                Some("today"),
                ist_instant("2026-10-18T00:00:00+05:30")
            )
            .await
            .is_empty());
            // The 16th's order is not today's, but it is still listed under All.
            assert_eq!(
                listed_ids(
                    &db,
                    &staff,
                    "",
                    Some("all"),
                    ist_instant("2026-10-17T11:30:00+05:30")
                )
                .await,
                sorted_ids(&[&yesterday, &today])
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_chosen_day_lists_the_orders_received_that_shop_day_newest_first() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-20T11:30:00+05:30");
            let mut saved = Vec::new();
            // The 16th ends at 23:59:59 IST and the 17th begins at 00:00:00 IST.
            for (name, phone, at) in [
                ("Late16", "9000000031", "2026-10-16T23:59:59+05:30"),
                ("Early17", "9000000032", "2026-10-17T00:00:00+05:30"),
                ("Noon17", "9000000033", "2026-10-17T12:00:00+05:30"),
                ("Early18", "9000000034", "2026-10-18T00:00:00+05:30"),
            ] {
                let order = save_at(
                    &db,
                    &staff,
                    customer_order(name, phone, "svc-wash", 1),
                    name,
                    ist_instant(at),
                    None,
                )
                .await
                .unwrap();
                saved.push(order);
            }

            // Newest received first within the day, and nothing from the days either side.
            assert_eq!(
                listed_in_order(&db, &staff, "", Some("day:2026-10-17"), now).await,
                vec![saved[2].order_id.clone(), saved[1].order_id.clone()]
            );
            assert_eq!(
                listed_in_order(&db, &staff, "", Some("day:2026-10-16"), now).await,
                vec![saved[0].order_id.clone()]
            );
            // The chosen day does not depend on today's date; a day with no orders is an empty list.
            assert!(
                listed_in_order(&db, &staff, "", Some("day:2026-10-19"), now)
                    .await
                    .is_empty()
            );
            assert!(
                listed_in_order(&db, &staff, "", Some("day:2030-01-01"), now)
                    .await
                    .is_empty()
            );
            // A search narrows the day.
            assert_eq!(
                listed_in_order(&db, &staff, "Noon", Some("day:2026-10-17"), now).await,
                vec![saved[2].order_id.clone()]
            );
            assert!(
                listed_in_order(&db, &staff, "Late16", Some("day:2026-10-17"), now)
                    .await
                    .is_empty()
            );
            // Today still means today.
            assert!(listed_in_order(&db, &staff, "", Some("today"), now)
                .await
                .is_empty());

            // A date that is not a date is refused, including an impossible one.
            for bad in ["day:", "day:tomorrow", "day:2026-02-30", "day:17-10-2026"] {
                assert_eq!(
                    search_orders_at(&db, &staff, "", 0, 50, Some(bad), now)
                        .await
                        .unwrap_err(),
                    "Choose a valid date."
                );
            }
            cleanup(db, path).await;
        });
    }

    #[test]
    fn promised_time_orders_the_queues_with_unknown_times_last() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            let mut washing = Vec::new();
            for (name, phone, days_ago) in [
                ("Oldest", "9000000021", 6),
                ("Middle", "9000000022", 4),
                ("Newest", "9000000023", 0),
                ("Unknown", "9000000024", 4),
            ] {
                let saved = save_at(
                    &db,
                    &staff,
                    customer_order(name, phone, "svc-wash", 1),
                    name,
                    now - Duration::days(days_ago),
                    None,
                )
                .await
                .unwrap();
                update_order_status(&db, &staff, &saved.order_id, "washing")
                    .await
                    .unwrap();
                washing.push(saved);
            }
            // Its promised time is unknown, so it sorts after every dated promise.
            sqlx::query("UPDATE orders SET expected_ready_at=NULL WHERE id=?")
                .bind(&washing[3].order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            let order = |i: usize| washing[i].order_id.clone();
            let expected_in_process = vec![order(0), order(1), order(2), order(3)];
            assert_eq!(
                listed_in_order(&db, &staff, "", Some("in_process"), now).await,
                expected_in_process
            );
            assert_eq!(
                listed_in_order(&db, &staff, "", Some("overdue"), now).await,
                vec![order(0), order(1)]
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn the_balance_queue_is_largest_first_and_recent_lists_are_newest_received_first() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            // Created in this order, but received in a different order: the list follows received time.
            let recent = save_at(
                &db,
                &staff,
                customer_order("Recent", "9000000031", "svc-wash", 1),
                "recent",
                now,
                None,
            )
            .await
            .unwrap();
            let older = save_at(
                &db,
                &staff,
                customer_order("Older", "9000000032", "svc-wash", 1),
                "older",
                now - Duration::days(2),
                None,
            )
            .await
            .unwrap();
            let middle = save_at(
                &db,
                &staff,
                customer_order("Middle", "9000000033", "svc-wash", 1),
                "middle",
                now - Duration::days(1),
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                listed_in_order(&db, &staff, "", None, now).await,
                vec![
                    recent.order_id.clone(),
                    middle.order_id.clone(),
                    older.order_id.clone()
                ]
            );

            let iron = save_at(
                &db,
                &staff,
                customer_order("Iron", "9000000034", "svc-iron", 1),
                "iron",
                now,
                None,
            )
            .await
            .unwrap();
            let part = save_at(
                &db,
                &staff,
                customer_order("Part", "9000000035", "svc-wash", 1),
                "part",
                now,
                pay(1000),
            )
            .await
            .unwrap();
            let full = save_at(
                &db,
                &staff,
                customer_order("Full", "9000000036", "svc-wash", 1),
                "full",
                now,
                None,
            )
            .await
            .unwrap();
            // Balances: Full 3000, Part 2000, Iron 1000 (plus the three unpaid orders above).
            let balance = listed_in_order(&db, &staff, "", Some("balance_due"), now).await;
            let position =
                |order: &SavedOrder| balance.iter().position(|id| *id == order.order_id).unwrap();
            assert!(position(&full) < position(&part));
            assert!(position(&part) < position(&iron));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_two_to_four_digit_search_finds_todays_bill_first_and_still_finds_phone_matches() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            // Today's bills are ...0001, ...0002 and ...0003; yesterday's first bill is ...0001 of the 16th.
            let todays_first = save_at(
                &db,
                &staff,
                customer_order("Ledger", "9000010001", "svc-wash", 1),
                "m1",
                now,
                None,
            )
            .await
            .unwrap();
            let todays_second = save_at(
                &db,
                &staff,
                customer_order("Ledger 0001", "9000000002", "svc-wash", 1),
                "m2",
                now,
                None,
            )
            .await
            .unwrap();
            let yesterdays = save_at(
                &db,
                &staff,
                customer_order("Quill", "9000000003", "svc-wash", 1),
                "m3",
                now - Duration::days(1),
                None,
            )
            .await
            .unwrap();
            let phone_only = save_at(
                &db,
                &staff,
                customer_order("Ledger 0001 Two", "9100010002", "svc-wash", 1),
                "m4",
                now,
                None,
            )
            .await
            .unwrap();

            let found = search_orders_at(&db, &staff, "0001", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(found.len(), 4, "every order that matches the text");
            assert_eq!(
                found[0].id, todays_first.order_id,
                "today's bill ranks first"
            );
            let reason = |order: &SavedOrder| {
                found
                    .iter()
                    .find(|o| o.id == order.order_id)
                    .and_then(|o| o.match_reason.clone())
            };
            // Today's bill beats the phone and name matches on the same order.
            assert_eq!(reason(&todays_first).as_deref(), Some("Today's bill"));
            // A name match on its own.
            assert_eq!(reason(&todays_second).as_deref(), Some("Name"));
            // The bill number of another day that contains the digits.
            assert_eq!(reason(&yesterdays).as_deref(), Some("Bill number"));
            // A phone match beats a name match.
            assert_eq!(reason(&phone_only).as_deref(), Some("Phone"));

            // "02" is zero-padded to today's bill ...0002, which ranks first.
            let padded = search_orders_at(&db, &staff, "02", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(padded[0].id, todays_second.order_id);
            assert_eq!(padded[0].match_reason.as_deref(), Some("Today's bill"));

            // Eight digits are a phone search, unchanged by the bill rule.
            let by_phone = search_orders_at(&db, &staff, "90000100", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(
                by_phone.iter().map(|o| o.id.clone()).collect::<Vec<_>>(),
                vec![todays_first.order_id.clone()]
            );
            assert_eq!(by_phone[0].match_reason.as_deref(), Some("Phone"));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn legacy_and_new_tag_ids_find_their_order_and_nothing_else() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            // New tags: 2610170001-1 and 2610170001-2 for two tagged shirts.
            let two = save_at(
                &db,
                &staff,
                customer_order("Tag One", "9000000041", "svc-wash", 2),
                "tag-1",
                now,
                None,
            )
            .await
            .unwrap();
            let legacy = save_at(
                &db,
                &staff,
                customer_order("Tag Two", "9000000042", "svc-wash", 1),
                "tag-2",
                now,
                None,
            )
            .await
            .unwrap();
            // Orders saved before the bill sequence carry a short legacy tag id.
            sqlx::query("UPDATE order_pieces SET short_id='2600123-3' WHERE order_id=?")
                .bind(&legacy.order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();

            let found = search_orders_at(&db, &staff, "2610170001-2", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(
                found.iter().map(|o| o.id.clone()).collect::<Vec<_>>(),
                vec![two.order_id.clone()]
            );
            assert_eq!(found[0].match_reason.as_deref(), Some("Tag ID"));

            let found = search_orders_at(&db, &staff, "2600123-3", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(
                found.iter().map(|o| o.id.clone()).collect::<Vec<_>>(),
                vec![legacy.order_id.clone()]
            );
            assert_eq!(found[0].match_reason.as_deref(), Some("Tag ID"));

            // A position that was never printed, and a dash with no position, match nothing.
            assert!(
                search_orders_at(&db, &staff, "2610170001-3", 0, 50, None, now)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                search_orders_at(&db, &staff, "2610170001-", 0, 50, None, now)
                    .await
                    .unwrap()
                    .is_empty()
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn name_search_ignores_case_and_matches_wildcard_characters_literally() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            let rita = save_at(
                &db,
                &staff,
                customer_order("Rita Joshi", "9000000051", "svc-wash", 1),
                "rita",
                now,
                None,
            )
            .await
            .unwrap();
            let _ritu = save_at(
                &db,
                &staff,
                customer_order("Ritu Mehta", "9000000052", "svc-wash", 1),
                "ritu",
                now,
                None,
            )
            .await
            .unwrap();
            let percent = save_at(
                &db,
                &staff,
                customer_order("50% Off Club", "9000000053", "svc-wash", 1),
                "percent",
                now,
                None,
            )
            .await
            .unwrap();
            let five_thousand = save_at(
                &db,
                &staff,
                customer_order("5000 Club", "9000000054", "svc-wash", 1),
                "five",
                now,
                None,
            )
            .await
            .unwrap();
            let underscore = save_at(
                &db,
                &staff,
                customer_order("A_B Traders", "9000000055", "svc-wash", 1),
                "underscore",
                now,
                None,
            )
            .await
            .unwrap();
            let _axb = save_at(
                &db,
                &staff,
                customer_order("AXB Traders", "9000000056", "svc-wash", 1),
                "axb",
                now,
                None,
            )
            .await
            .unwrap();

            for query in ["RITA", "rita", "Rita Jo"] {
                let found = search_orders_at(&db, &staff, query, 0, 50, None, now)
                    .await
                    .unwrap();
                assert_eq!(found.len(), 1, "{query}");
                assert_eq!(found[0].id, rita.order_id, "{query}");
                assert_eq!(found[0].match_reason.as_deref(), Some("Name"), "{query}");
            }
            let percent_hits = search_orders_at(&db, &staff, "50%", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(
                percent_hits
                    .iter()
                    .map(|o| o.id.clone())
                    .collect::<Vec<_>>(),
                vec![percent.order_id.clone()],
                "% is literal"
            );
            let underscore_hits = search_orders_at(&db, &staff, "A_B", 0, 50, None, now)
                .await
                .unwrap();
            assert_eq!(
                underscore_hits
                    .iter()
                    .map(|o| o.id.clone())
                    .collect::<Vec<_>>(),
                vec![underscore.order_id.clone()],
                "_ is literal"
            );
            let club = listed_ids(&db, &staff, "Club", None, now).await;
            assert_eq!(club, sorted_ids(&[&percent, &five_thousand]));
            for wildcard in ["%%", "\\%", "\\_"] {
                assert!(
                    search_orders_at(&db, &staff, wildcard, 0, 50, None, now)
                        .await
                        .unwrap()
                        .is_empty(),
                    "{wildcard}"
                );
            }
            cleanup(db, path).await;
        });
    }

    #[test]
    fn unknown_filters_and_short_or_wide_pages_are_refused_or_empty() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            for number in 1..=5 {
                let name = format!("Page {number}");
                let phone = format!("900000006{number}");
                save_at(
                    &db,
                    &staff,
                    customer_order(&name, &phone, "svc-wash", 1),
                    &name,
                    now,
                    None,
                )
                .await
                .unwrap();
            }

            let refused = search_orders_at(&db, &staff, "", 0, 10, Some("bogus"), now)
                .await
                .unwrap_err();
            assert_eq!(refused, "Unknown order filter.");
            assert!(
                search_orders_at(&db, &staff, "", 0, 10, Some("OVERDUE"), now)
                    .await
                    .is_err(),
                "filters are case sensitive"
            );
            assert!(
                search_orders_at(&db, &staff, "", 0, 10, Some("  ready  "), now)
                    .await
                    .is_ok(),
                "surrounding spaces are ignored"
            );
            assert!(
                search_orders_at(&db, &staff, "", 0, 10, Some("  "), now)
                    .await
                    .is_ok(),
                "a blank filter lists all orders"
            );

            assert!(search_orders_at(&db, &staff, "P", 0, 10, Some("all"), now)
                .await
                .unwrap()
                .is_empty());

            let everything = listed_in_order(&db, &staff, "", None, now).await;
            assert_eq!(everything.len(), 5);
            let middle_page = search_orders_at(&db, &staff, "", 2, 2, None, now)
                .await
                .unwrap();
            assert_eq!(
                middle_page.iter().map(|o| o.id.clone()).collect::<Vec<_>>(),
                everything[2..4].to_vec()
            );
            assert!(search_orders_at(&db, &staff, "", 5, 2, None, now)
                .await
                .unwrap()
                .is_empty());
            assert!(search_orders_at(&db, &staff, "", 0, 0, None, now)
                .await
                .is_err());
            assert!(search_orders_at(&db, &staff, "", 0, 101, None, now)
                .await
                .is_err());
            cleanup(db, path).await;
        });
    }

    #[test]
    fn order_rows_report_untagged_pieces_payment_state_and_overdue() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let now = ist_instant("2026-10-17T11:30:00+05:30");
            let iron = save_at(
                &db,
                &staff,
                customer_order("Iron Only", "9000000071", "svc-iron", 2),
                "iron",
                now,
                None,
            )
            .await
            .unwrap();
            let part = save_at(
                &db,
                &staff,
                customer_order("Part Paid", "9000000072", "svc-wash", 1),
                "part",
                now,
                pay(2000),
            )
            .await
            .unwrap();
            let late = save_at(
                &db,
                &staff,
                customer_order("Late", "9000000073", "svc-wash", 1),
                "late",
                now - Duration::days(4),
                pay(3000),
            )
            .await
            .unwrap();
            update_order_status(&db, &staff, &late.order_id, "washing")
                .await
                .unwrap();
            let cancelled = save_at(
                &db,
                &staff,
                customer_order("Gone", "9000000074", "svc-iron", 1),
                "gone",
                now,
                pay(1000),
            )
            .await
            .unwrap();
            cancel_order(&db, &admin, &cancelled.order_id, "Customer cancelled")
                .await
                .unwrap();

            let found = search_orders_at(&db, &staff, "", 0, 50, None, now)
                .await
                .unwrap();
            let row = |order: &SavedOrder| found.iter().find(|o| o.id == order.order_id).unwrap();

            assert_eq!(
                row(&iron).untagged_count,
                2,
                "both ironed pieces are untagged"
            );
            assert_eq!(row(&iron).payment_status, "unpaid");
            assert_eq!(row(&iron).balance_minor, 2000);
            assert!(!row(&iron).overdue);
            assert_eq!(row(&iron).match_reason, None);

            assert_eq!(row(&part).untagged_count, 0, "a wash is tagged");
            assert_eq!(row(&part).payment_status, "partially_paid");
            assert_eq!(row(&part).balance_minor, 1000);

            assert_eq!(row(&late).payment_status, "paid");
            assert!(row(&late).overdue, "washing past the promised time");
            assert!(row(&late).promised_at.is_some());

            assert_eq!(
                row(&cancelled).payment_status,
                "unpaid",
                "a cancelled order is unpaid"
            );
            assert!(
                !row(&cancelled).overdue,
                "a cancelled order is never overdue"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn rates_are_capped_and_every_change_is_audited_with_old_and_new_values() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let too_high = set_rate(&db, &admin, "g-shirt", "svc-wash", Some(1_000_001), true)
                .await
                .unwrap_err();
            assert!(too_high.contains("more than"), "{too_high}");
            set_rate(&db, &admin, "g-shirt", "svc-wash", Some(1_000_000), true)
                .await
                .unwrap();
            set_rate(&db, &admin, "g-shirt", "svc-wash", Some(1600), false)
                .await
                .unwrap();
            assert!(
                set_rate(&db, &admin, "g-nothing", "svc-wash", Some(1), true)
                    .await
                    .is_err()
            );
            let details: Vec<String> = sqlx::query_scalar("SELECT details_json FROM counter_audit WHERE action='rate_changed' ORDER BY created_at,rowid")
                .fetch_all(db.writer_pool().unwrap()).await.unwrap();
            assert_eq!(details.len(), 2);
            let last: serde_json::Value = serde_json::from_str(&details[1]).unwrap();
            assert_eq!(last["oldPriceMinor"], 1_000_000);
            assert_eq!(last["oldAvailable"], true);
            assert_eq!(last["newPriceMinor"], 1600);
            assert_eq!(last["newAvailable"], false);
            let first: serde_json::Value = serde_json::from_str(&details[0]).unwrap();
            assert_eq!(
                first["oldPriceMinor"], 3000,
                "the starter price is recorded as the old value"
            );

            set_discount(&db, &admin, None, 1000, true, "A")
                .await
                .unwrap();
            set_discount(&db, &admin, None, 1500, false, "B")
                .await
                .unwrap();
            let discounts: Vec<String> = sqlx::query_scalar("SELECT details_json FROM counter_audit WHERE action='discount_changed' ORDER BY rowid")
                .fetch_all(db.writer_pool().unwrap()).await.unwrap();
            let change: serde_json::Value = serde_json::from_str(&discounts[1]).unwrap();
            assert_eq!(
                (
                    change["oldPercentBp"].as_i64(),
                    change["newPercentBp"].as_i64()
                ),
                (Some(1000), Some(1500))
            );
            assert_eq!(
                (change["oldActive"].as_bool(), change["newActive"].as_bool()),
                (Some(true), Some(false))
            );
            let created: serde_json::Value = serde_json::from_str(&discounts[0]).unwrap();
            assert!(created["oldPercentBp"].is_null());
            cleanup(db, path).await;
        });
    }

    #[test]
    fn orders_are_limited_in_lines_pieces_and_total() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let mut many_lines = order_input(1);
            many_lines.items = (0..=MAX_ORDER_LINES)
                .map(|_| LineInput {
                    garment_id: "g-shirt".into(),
                    service_id: "svc-wash".into(),
                    quantity: 1,
                    unit_price_override_minor: None,
                })
                .collect();
            assert!(quote(&db, &staff, &many_lines)
                .await
                .unwrap_err()
                .contains("different lines"));
            let mut many_pieces = order_input(200);
            many_pieces.items.push(LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-iron".into(),
                quantity: 200,
                unit_price_override_minor: None,
            });
            many_pieces.items.push(LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-dry-clean".into(),
                quantity: 101,
                unit_price_override_minor: None,
            });
            assert!(quote(&db, &staff, &many_pieces)
                .await
                .unwrap_err()
                .contains("at most 500 pieces"));
            let mut exactly = order_input(200);
            exactly.items.push(LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-iron".into(),
                quantity: 200,
                unit_price_override_minor: None,
            });
            exactly.items.push(LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-dry-clean".into(),
                quantity: 100,
                unit_price_override_minor: None,
            });
            assert_eq!(quote(&db, &staff, &exactly).await.unwrap().piece_count, 500);
            set_rate(
                &db,
                &admin,
                "g-shirt",
                "svc-dry-clean",
                Some(1_000_000),
                true,
            )
            .await
            .unwrap();
            let mut huge = order_input(1);
            huge.items = (0..4)
                .map(|_| LineInput {
                    garment_id: "g-shirt".into(),
                    service_id: "svc-dry-clean".into(),
                    quantity: 100,
                    unit_price_override_minor: None,
                })
                .collect();
            assert!(quote(&db, &staff, &huge)
                .await
                .unwrap_err()
                .contains("unusually large"));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn reactivating_an_account_clears_its_lockout_and_the_message_says_how_long_to_wait() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let created = create_staff(
                &db,
                &admin,
                AccountInput {
                    full_name: "Asha".into(),
                    pin: "5678".into(),
                },
            )
            .await
            .unwrap();
            let session = CounterSession::default();
            for _ in 0..5 {
                assert!(login(&db, &session, created.id.clone(), "0000".into())
                    .await
                    .is_err());
            }
            let locked = login(&db, &session, created.id.clone(), "5678".into())
                .await
                .unwrap_err();
            assert!(locked.contains("Wait 5 minutes"), "{locked}");
            update_staff(&db, &admin, &created.id, Some(false), None)
                .await
                .unwrap();
            assert!(login(&db, &session, created.id.clone(), "5678".into())
                .await
                .unwrap_err()
                .contains("inactive"));
            update_staff(&db, &admin, &created.id, Some(true), None)
                .await
                .unwrap();
            assert!(
                login(&db, &session, created.id.clone(), "5678".into())
                    .await
                    .is_ok(),
                "switching the account on again unlocks it"
            );
            cleanup(db, path).await;
        });
    }

    async fn set_profiles_rows(db: &DatabaseState) {
        for (kind, printer) in [("bill", "Canon"), ("tags", "TSC")] {
            sqlx::query("INSERT INTO printer_profiles(kind,printer_id,updated_at,updated_by) VALUES(?,?,CURRENT_TIMESTAMP,'fixture-admin')")
                .bind(kind).bind(printer).execute(db.writer_pool().unwrap()).await.unwrap();
        }
    }

    async fn job_state(db: &DatabaseState, id: &str) -> (String, Option<String>) {
        sqlx::query_as("SELECT state,last_error FROM print_jobs WHERE id=?")
            .bind(id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap()
    }

    #[test]
    fn retrying_checks_and_changes_the_state_atomically() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            set_profiles_rows(&db).await;
            let order = save_with(&db, &staff, order_input(1), "retry-order")
                .await
                .unwrap();
            let job_id = order.print_jobs[0].id.clone();
            for state in ["pending", "submitting", "submitted"] {
                sqlx::query("UPDATE print_jobs SET state=? WHERE id=?")
                    .bind(state)
                    .bind(&job_id)
                    .execute(db.writer_pool().unwrap())
                    .await
                    .unwrap();
                let refused = retry_job(&db, &staff, &job_id, true).await.unwrap_err();
                assert!(refused.contains("Only failed"), "{state}: {refused}");
                assert_eq!(
                    job_state(&db, &job_id).await.0,
                    state,
                    "a refused retry changes nothing"
                );
            }
            sqlx::query("UPDATE print_jobs SET state='uncertain' WHERE id=?")
                .bind(&job_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert!(retry_job(&db, &staff, &job_id, false)
                .await
                .unwrap_err()
                .contains("explicitly confirm"));
            assert_eq!(job_state(&db, &job_id).await.0, "uncertain");
            assert!(retry_job(&db, &staff, "no-such-job", false)
                .await
                .unwrap_err()
                .contains("not found"));
            // Confirmed: the job goes back to the queue once and is dispatched (macOS has no printing
            // adapter, so it fails again, which is exactly the safe outcome).
            let retried = retry_job(&db, &staff, &job_id, true).await.unwrap();
            assert_eq!(retried.state, "failed");
            let attempts: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM print_job_attempts WHERE print_job_id=?")
                    .bind(&job_id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(attempts, 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_unreadable_saved_document_fails_visibly_instead_of_sticking() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            set_profiles_rows(&db).await;
            let order = save_with(&db, &staff, order_input(1), "broken-doc")
                .await
                .unwrap();
            let job_id = order.print_jobs[0].id.clone();
            sqlx::query("UPDATE print_jobs SET payload_json='{not json' WHERE id=?")
                .bind(&job_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            let job = dispatch_job(&db, &staff, &job_id).await.unwrap();
            assert_eq!(job.state, "failed");
            let (state, error) = job_state(&db, &job_id).await;
            assert_eq!(state, "failed");
            assert!(error.unwrap().contains("unreadable"));
            let attempts: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM print_job_attempts WHERE print_job_id=?")
                    .bind(&job_id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            assert_eq!(attempts, 0, "nothing was sent to a printer");
            cleanup(db, path).await;
        });
    }

    #[test]
    fn the_same_printer_cannot_be_chosen_for_bills_and_tags() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let refused = set_profiles(
                &db,
                &admin,
                ProfilesInput {
                    bill_printer_id: "One".into(),
                    tag_printer_id: "One".into(),
                },
            )
            .await
            .unwrap_err();
            assert!(refused.contains("different printers"), "{refused}");
            cleanup(db, path).await;
        });
    }

    #[test]
    fn the_print_queue_lists_unresolved_jobs_before_finished_ones() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let old = save_with(&db, &staff, order_input(1), "q-old")
                .await
                .unwrap();
            let newer = save_with(&db, &staff, order_input(2), "q-new")
                .await
                .unwrap();
            sqlx::query("UPDATE print_jobs SET state='submitted' WHERE order_id=?")
                .bind(&newer.order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            sqlx::query("UPDATE print_jobs SET state='uncertain' WHERE order_id=? AND kind='tags'")
                .bind(&old.order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            let queue = list_jobs(&db, &staff, None).await.unwrap();
            let states: Vec<&str> = queue.iter().map(|j| j.state.as_str()).collect();
            let first_done = states.iter().position(|s| *s == "submitted").unwrap();
            assert!(
                states[..first_done]
                    .iter()
                    .all(|s| matches!(*s, "pending" | "uncertain")),
                "{states:?}"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_admin_can_cancel_an_uncollected_order_and_the_money_to_return_is_recorded() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = save_with(&db, &staff, order_input(2), "to-cancel")
                .await
                .unwrap();
            assert!(cancel_order(&db, &staff, &order.order_id, "wrong garment")
                .await
                .unwrap_err()
                .contains("Administrator"));
            assert!(cancel_order(&db, &admin, &order.order_id, "x")
                .await
                .unwrap_err()
                .contains("reason"));
            assert!(cancel_order(&db, &admin, "missing", "entered twice")
                .await
                .unwrap_err()
                .contains("not found"));
            let cancelled = cancel_order(&db, &admin, &order.order_id, "  entered twice  ")
                .await
                .unwrap();
            assert_eq!(
                (cancelled.status.as_str(), cancelled.paid_minor),
                ("cancelled", 0)
            );
            let voided: (i64, Option<String>) = sqlx::query_as("SELECT COUNT(*),MAX(void_reason) FROM payments WHERE order_id=? AND voided_at IS NOT NULL")
                .bind(&order.order_id).fetch_one(db.writer_pool().unwrap()).await.unwrap();
            assert_eq!(voided, (1, Some("entered twice".into())));
            let queued: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM print_jobs WHERE order_id=? AND state='pending'",
            )
            .bind(&order.order_id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(
                queued, 0,
                "unprinted output of a cancelled order is dropped"
            );
            let audit_row: String = sqlx::query_scalar(
                "SELECT details_json FROM counter_audit WHERE action='order_cancelled'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let details: serde_json::Value = serde_json::from_str(&audit_row).unwrap();
            assert_eq!(details["refundMinor"], 6000);
            assert_eq!(details["reason"], "entered twice");
            assert!(cancel_order(&db, &admin, &order.order_id, "again")
                .await
                .unwrap_err()
                .contains("already cancelled"));
            assert!(record_payment(
                &db,
                &admin,
                &order.order_id,
                RecordPaymentInput {
                    amount_minor: 100,
                    method: "cash".into(),
                    reference: None,
                    idempotency_key: "k".into()
                }
            )
            .await
            .is_err());
            assert!(update_order_status(&db, &admin, &order.order_id, "ready")
                .await
                .is_err());
            assert!(
                collect_order(&db, &admin, &order.order_id, vec![], "c", None)
                    .await
                    .is_err()
            );
            // A collected order cannot be cancelled.
            let collected = save_with(&db, &staff, order_input(1), "to-collect")
                .await
                .unwrap();
            update_order_status(&db, &staff, &collected.order_id, "ready")
                .await
                .unwrap();
            let ids: Vec<String> = collected.pieces.iter().map(|p| p.id.clone()).collect();
            collect_order(&db, &staff, &collected.order_id, ids, "c2", None)
                .await
                .unwrap();
            assert!(cancel_order(&db, &admin, &collected.order_id, "too late")
                .await
                .unwrap_err()
                .contains("collected"));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_duplicate_collection_request_reports_the_earlier_success() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = save_with(&db, &staff, order_input(1), "dup-collect")
                .await
                .unwrap();
            let other = save_with(&db, &staff, order_input(1), "dup-collect-2")
                .await
                .unwrap();
            update_order_status(&db, &staff, &order.order_id, "ready")
                .await
                .unwrap();
            let ids: Vec<String> = order.pieces.iter().map(|p| p.id.clone()).collect();
            collect_order(&db, &staff, &order.order_id, ids.clone(), "same-key", None)
                .await
                .unwrap();
            // A request that raced past the early check lands on the in-transaction check.
            sqlx::query("UPDATE orders SET status='ready' WHERE id=?")
                .bind(&order.order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            let again = collect_order(&db, &staff, &order.order_id, ids, "same-key", None)
                .await
                .unwrap();
            assert_eq!(again.order_id, order.order_id);
            assert!(
                collect_order(&db, &staff, &other.order_id, vec![], "same-key", None)
                    .await
                    .unwrap_err()
                    .contains("another order")
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn saving_is_refused_if_a_garment_or_service_was_switched_off_after_the_quote() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let reviewed = quote(&db, &staff, &order_input(1)).await.unwrap();
            sqlx::query("UPDATE garments SET active=0 WHERE id='g-shirt'")
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            let input = SaveInput {
                print_preferences: None,
                order: order_input(1),
                reviewed_quote: reviewed.clone(),
                idempotency_key: "inactive".into(),
                payment: pay(reviewed.total_minor),
            };
            let refused = save_order(&db, &staff, input).await.unwrap_err();
            assert!(
                refused.contains("unavailable") || refused.contains("changed"),
                "{refused}"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn promised_time_uses_ist_calendar_days_and_fixed_1700_cutoff() {
        let at = |s| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&Utc)
        };
        assert_eq!(
            due_time(at("2026-10-15T18:29:59Z")),
            "2026-10-17T11:30:00.000Z"
        );
        assert_eq!(
            due_time(at("2026-10-15T18:30:00Z")),
            "2026-10-18T11:30:00.000Z"
        );
    }
    #[test]
    fn older_admin_writes_recheck_the_database_inside_their_transaction() {
        tauri::async_runtime::block_on(async {
            let db = DatabaseState::open(fixture_path()).await;
            let admin = admin_fixture(&db).await;
            // The session still says admin, but the database no longer has an active admin.
            sqlx::query("UPDATE counter_accounts SET active=0 WHERE id='fixture-admin'")
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            let gone = |e: String| assert!(e.contains("no longer valid"), "{e}");
            gone(
                set_rate(&db, &admin, "g-shirt", "svc-wash", Some(100), true)
                    .await
                    .unwrap_err(),
            );
            gone(
                set_discount(&db, &admin, None, 500, true, "x")
                    .await
                    .unwrap_err(),
            );
            gone(set_backup_mirror(&db, &admin, None).await.unwrap_err());
            gone(
                cancel_order(&db, &admin, "missing", "duplicate")
                    .await
                    .unwrap_err(),
            );
            gone(
                create_staff(
                    &db,
                    &admin,
                    AccountInput {
                        full_name: "New Staff".into(),
                        pin: "482913".into(),
                    },
                )
                .await
                .unwrap_err(),
            );
            gone(
                update_staff(&db, &admin, "fixture-staff", Some(false), None)
                    .await
                    .unwrap_err(),
            );
        });
    }

    #[test]
    fn admin_in_tx_checks_session_role_and_database_state() {
        tauri::async_runtime::block_on(async {
            let db = DatabaseState::open(fixture_path()).await;
            let admin = admin_fixture(&db).await;
            let forged = CounterSession::default();
            forged
                .set(SessionActor {
                    id: "fixture-staff".into(),
                    role: "admin".into(),
                })
                .unwrap();
            let staff = CounterSession::default();
            staff
                .set(SessionActor {
                    id: "fixture-staff".into(),
                    role: "staff".into(),
                })
                .unwrap();
            let signed_out = CounterSession::default();

            let mut tx = db.begin_counter_write().await.unwrap();
            assert_eq!(
                require_admin_in_tx(&mut tx, &admin, "test")
                    .await
                    .unwrap()
                    .id,
                "fixture-admin"
            );
            assert!(require_admin_in_tx(&mut tx, &staff, "test").await.is_err());
            assert!(require_admin_in_tx(&mut tx, &signed_out, "test")
                .await
                .is_err());
            assert!(
                require_admin_in_tx(&mut tx, &forged, "test")
                    .await
                    .unwrap_err()
                    .contains("no longer valid"),
                "database role, not session text, authorizes admin writes"
            );
            sqlx::query("UPDATE counter_accounts SET active=0 WHERE id='fixture-admin'")
                .execute(&mut *tx)
                .await
                .unwrap();
            assert!(require_admin_in_tx(&mut tx, &admin, "test").await.is_err());
            tx.rollback().await.unwrap();
            assert_eq!(require_actor(&staff).unwrap().role, "staff");
            assert!(require_admin(&staff, "test").is_err());
            assert!(require_admin(&admin, "test").is_ok());
        });
    }

    async fn backup_source(label: &str) -> (DatabaseState, PathBuf) {
        let path = fixture_path();
        let db = DatabaseState::open(path.clone()).await;
        assert_eq!(db.info().error, None, "{label}");
        (db, path)
    }

    #[test]
    fn restore_is_admin_only_checked_against_the_database_and_never_stages_for_others() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let (_source_db, source_path) = backup_source("source").await;
            let source = source_path.to_string_lossy().into_owned();
            let signed_out = CounterSession::default();
            let forged = CounterSession::default();
            forged
                .set(SessionActor {
                    id: "fixture-staff".into(),
                    role: "admin".into(),
                })
                .unwrap();

            for session in [&staff, &signed_out] {
                assert!(restore_backup(&db, session, source.clone()).await.is_err());
            }
            assert!(
                restore_backup(&db, &forged, source.clone())
                    .await
                    .unwrap_err()
                    .contains("no longer valid"),
                "database role, not session text, authorizes a restore"
            );
            assert!(restore_backup(&db, &admin, "   ".into())
                .await
                .unwrap_err()
                .contains("Choose a backup file"));
            assert!(
                !db.info().restore_pending,
                "a refused restore stages nothing"
            );
            assert!(!bootstrap(&db, &admin).await.unwrap().restore_pending);
            let staged_files: Vec<_> = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().contains("restore"))
                .collect();
            assert!(staged_files.is_empty(), "no staged file after refusals");
            let audited: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM counter_audit WHERE action='restore_requested'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(audited, 0, "refused restores are not recorded as requests");

            sqlx::query("UPDATE counter_accounts SET active=0 WHERE id='fixture-admin'")
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert!(
                restore_backup(&db, &admin, source.clone())
                    .await
                    .unwrap_err()
                    .contains("no longer valid"),
                "a deactivated administrator cannot restore with a session that is still open"
            );
            assert!(!db.info().restore_pending);
            cleanup(db, path).await;
            let _ = std::fs::remove_dir_all(source_path.parent().unwrap());
        });
    }

    #[test]
    fn an_admin_restore_is_audited_keeps_a_safety_backup_and_blocks_writes_until_restart() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let (_source_db, source_path) = backup_source("source").await;
            let source = source_path.to_string_lossy().into_owned();
            let safety_before = std::fs::read_dir(db.backup_folder().unwrap())
                .map(|entries| entries.count())
                .unwrap_or(0);

            let message = restore_backup(&db, &admin, format!("  {source}  "))
                .await
                .unwrap();
            assert!(message.contains("Restore staged"), "{message}");
            assert!(db.info().restore_pending);
            let booted = bootstrap(&db, &admin).await.unwrap();
            assert!(booted.restore_pending, "the app is told a restore waits");

            let safety_after = std::fs::read_dir(db.backup_folder().unwrap())
                .unwrap()
                .count();
            assert_eq!(
                safety_after,
                safety_before + 1,
                "a safety backup is taken first"
            );
            let details: String = sqlx::query_scalar(
                "SELECT details_json FROM counter_audit WHERE action='restore_requested' AND actor_id='fixture-admin'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert!(details.contains(&source.replace('\\', "\\\\")), "{details}");

            let blocked = set_rate(&db, &admin, "g-shirt", "svc-wash", Some(300), true)
                .await
                .unwrap_err();
            assert!(blocked.contains("restore is staged"), "{blocked}");
            let again = restore_backup(&db, &admin, source).await.unwrap_err();
            assert!(again.contains("already staged"), "{again}");
            cleanup(db, path).await;
            let _ = std::fs::remove_dir_all(source_path.parent().unwrap());
        });
    }

    #[test]
    fn an_unreadable_or_unopenable_database_refuses_restore_with_its_own_error() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            std::fs::write(&path, b"this is not a database").unwrap();
            let broken = DatabaseState::open(path.clone()).await;
            let startup_error = broken.info().error.expect("a damaged file fails to open");
            let session = CounterSession::default();
            session
                .set(SessionActor {
                    id: "boss".into(),
                    role: "admin".into(),
                })
                .unwrap();
            let refused = restore_backup(&broken, &session, "backup.db".into())
                .await
                .unwrap_err();
            assert_eq!(refused, startup_error);
            let booted = bootstrap(&broken, &session).await;
            assert_eq!(
                booted.err().as_deref(),
                Some(startup_error.as_str()),
                "bootstrap reports why the database could not be opened"
            );
            let unavailable = DatabaseState::unavailable("no folder");
            assert_eq!(
                restore_backup(&unavailable, &session, "backup.db".into())
                    .await
                    .unwrap_err(),
                "no folder"
            );
            assert_eq!(
                bootstrap(&unavailable, &session).await.err().as_deref(),
                Some("no folder")
            );
            cleanup(broken, path).await;
        });
    }

    #[test]
    fn like_contains_matches_operator_wildcards_literally() {
        assert_eq!(like_contains("50%_off\\"), "%50\\%\\_off\\\\%");
    }

    #[test]
    fn native_rates_orders_pieces_reprints_and_role_gate_are_consistent() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            assert_eq!(db.info().error, None);
            let admin = admin_fixture(&db).await;
            let staff = CounterSession::default();
            staff
                .set(SessionActor {
                    id: "fixture-staff".into(),
                    role: "staff".into(),
                })
                .unwrap();

            assert!(
                set_rate(&db, &staff, "g-shirt", "svc-wash", Some(275), true)
                    .await
                    .is_err()
            );
            assert!(restore_backup(&db, &staff, "backup.db".into())
                .await
                .unwrap_err()
                .contains("Administrator access"));
            // The starter rate card is preloaded; an admin clearing a rate makes it unsellable.
            set_rate(&db, &admin, "g-shirt", "svc-wash", None, true)
                .await
                .unwrap();
            assert!(quote(&db, &admin, &order_input(1))
                .await
                .unwrap_err()
                .contains("not been configured"));
            set_rate(&db, &admin, "g-shirt", "svc-wash", Some(275), true)
                .await
                .unwrap();
            assert!(
                set_rate(&db, &admin, "g-shoes", "svc-iron", Some(100), true)
                    .await
                    .is_err()
            );
            let quoted = quote(&db, &admin, &order_input(2)).await.unwrap();
            assert_eq!((quoted.total_minor, quoted.piece_count), (550, 2));
            let unconfigured = order_input(1);
            let mut unsupported = unconfigured;
            unsupported.items[0].garment_id = "g-shoes".into();
            unsupported.items[0].service_id = "svc-iron".into();
            assert!(quote(&db, &admin, &unsupported)
                .await
                .unwrap_err()
                .contains("unavailable"));

            let reviewed_quote = quote(&db, &admin, &order_input(2)).await.unwrap();
            let save = |key: &str| SaveInput {
                print_preferences: None,
                order: order_input(2),
                reviewed_quote: reviewed_quote.clone(),
                idempotency_key: key.into(),
                payment: Some(PaymentInput {
                    amount_minor: 550,
                    method: "cash".into(),
                    reference: None,
                }),
            };
            let mut invalid = save("bad-payment");
            invalid.payment.as_mut().unwrap().amount_minor = 0;
            assert!(save_order(&db, &admin, invalid).await.is_err());
            let mut over = save("advance-over-total");
            over.payment.as_mut().unwrap().amount_minor = 551;
            assert!(save_order(&db, &admin, over)
                .await
                .unwrap_err()
                .contains("more than the order total"));
            let order_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(
                order_count, 0,
                "invalid payment must roll back order creation"
            );
            let first = save_order(&db, &admin, save("save-once")).await.unwrap();
            assert_eq!(first.pieces.len(), 2);
            assert_eq!((first.paid_minor, first.balance_minor), (550, 0));
            assert_eq!(first.print_jobs.len(), 2);
            let replay = save_order(&db, &admin, save("save-once")).await.unwrap();
            assert_eq!(first.order_id, replay.order_id);
            assert_eq!(replay.pieces.len(), 2);
            let ids = first
                .pieces
                .iter()
                .map(|p| p.id.clone())
                .collect::<Vec<_>>();
            let bad = match_pieces(
                &db,
                &admin,
                &first.order_id,
                "packing",
                vec![ids[0].clone(), ids[0].clone(), "wrong-order-piece".into()],
            )
            .await
            .unwrap();
            assert!(!bad.complete);
            assert_eq!(bad.duplicate_ids.len(), 1);
            assert_eq!(bad.wrong_order_ids.len(), 1);
            let complete = match_pieces(&db, &admin, &first.order_id, "packing", ids)
                .await
                .unwrap();
            assert!(complete.complete);

            let reprint = reprint_output(
                &db,
                &admin,
                &first.order_id,
                "tags",
                vec![first.pieces[0].short_id.clone()],
                "reprint-1",
            )
            .await
            .unwrap();
            assert_eq!(reprint.state, "pending");
            let same = reprint_output(
                &db,
                &admin,
                &first.order_id,
                "tags",
                vec![first.pieces[0].short_id.clone()],
                "reprint-1",
            )
            .await
            .unwrap();
            assert_eq!(reprint.id, same.id);
            assert!(
                reprint_output(
                    &db,
                    &admin,
                    &first.order_id,
                    "tags",
                    vec![first.pieces[1].short_id.clone()],
                    "reprint-1",
                )
                .await
                .is_err(),
                "a reprint key cannot silently select a different subset"
            );
            let payload: String =
                sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE id=?")
                    .bind(&reprint.id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            let doc: crate::printing::PrintDocument = serde_json::from_str(&payload).unwrap();
            let crate::printing::PrintDocument::Tags(tags) = doc else {
                panic!("tag document expected")
            };
            assert_eq!(tags.pieces.len(), 1);
            assert_eq!(tags.pieces[0].piece_id, first.pieces[0].short_id);
            assert!(reprint_output(
                &db,
                &admin,
                &first.order_id,
                "tags",
                vec!["not-this-order".into()],
                "reprint-invalid"
            )
            .await
            .is_err());
            let job_id = first.print_jobs[0].id.clone();
            sqlx::query("UPDATE print_jobs SET state='submitting' WHERE id=?")
                .bind(&job_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            sqlx::query("INSERT INTO print_job_attempts(id,print_job_id,attempted_at,state) VALUES('attempt-fixture',?,CURRENT_TIMESTAMP,'submitting')").bind(&job_id).execute(db.writer_pool().unwrap()).await.unwrap();
            recover_submitting(&db).await.unwrap();
            let recovered: String = sqlx::query_scalar("SELECT state FROM print_jobs WHERE id=?")
                .bind(&job_id)
                .fetch_one(db.writer_pool().unwrap())
                .await
                .unwrap();
            let attempt_state: String = sqlx::query_scalar(
                "SELECT state FROM print_job_attempts WHERE id='attempt-fixture'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(recovered, "uncertain");
            assert_eq!(attempt_state, "uncertain");
            drop(db);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        });
    }

    #[test]
    fn reviewed_quotes_payments_collection_and_partial_tag_positions_are_durable() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            assert_eq!(db.info().error, None);
            let admin = admin_fixture(&db).await;
            set_rate(&db, &admin, "g-shirt", "svc-wash", Some(275), true)
                .await
                .unwrap();

            let input = order_input(4);
            let reviewed = quote(&db, &admin, &input).await.unwrap();
            let save = |key: &str| SaveInput {
                print_preferences: None,
                order: input.clone(),
                idempotency_key: key.into(),
                payment: Some(PaymentInput {
                    amount_minor: 1100,
                    method: "cash".into(),
                    reference: None,
                }),
                reviewed_quote: reviewed.clone(),
            };
            let order = save_order(&db, &admin, save("reviewed-4-piece"))
                .await
                .unwrap();
            // Simulate an order carried over from the old app that still has a balance.
            sqlx::query("DELETE FROM payments WHERE order_id=?")
                .bind(&order.order_id)
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            assert_eq!(order.pieces.len(), 4);
            assert_eq!(
                order.pieces.iter().map(|p| p.position).collect::<Vec<_>>(),
                vec![1, 2, 3, 4]
            );
            set_rate(&db, &admin, "g-shirt", "svc-wash", Some(300), true)
                .await
                .unwrap();
            let retry = save_order(&db, &admin, save("reviewed-4-piece"))
                .await
                .unwrap();
            assert_eq!(
                retry.order_id, order.order_id,
                "same-key exact retries survive later rate changes"
            );
            let mut changed = save("reviewed-4-piece");
            changed.order.items[0].quantity = 3;
            assert!(save_order(&db, &admin, changed).await.is_err());
            assert!(save_order(&db, &admin, save("new-key-stale-quote"))
                .await
                .is_err());

            let payment = RecordPaymentInput {
                amount_minor: 400,
                method: "upi".into(),
                reference: Some("fixture-ref".into()),
                idempotency_key: "payment-once".into(),
            };
            assert!(
                record_payment(
                    &db,
                    &admin,
                    &order.order_id,
                    RecordPaymentInput {
                        amount_minor: 1101,
                        ..payment.clone()
                    }
                )
                .await
                .is_err(),
                "overpayment is rejected"
            );
            let paid = record_payment(&db, &admin, &order.order_id, payment.clone())
                .await
                .unwrap();
            assert_eq!(paid.paid_minor, 400);
            let paid_retry = record_payment(&db, &admin, &order.order_id, payment.clone())
                .await
                .unwrap();
            assert_eq!(
                paid_retry.paid_minor, 400,
                "same payment key cannot double count"
            );
            assert!(
                record_payment(
                    &db,
                    &admin,
                    &order.order_id,
                    RecordPaymentInput {
                        amount_minor: 500,
                        ..payment
                    }
                )
                .await
                .is_err(),
                "payment keys are payload-bound"
            );

            let all_ids = order
                .pieces
                .iter()
                .map(|p| p.id.clone())
                .collect::<Vec<_>>();
            let packing = match_pieces(&db, &admin, &order.order_id, "packing", all_ids.clone())
                .await
                .unwrap();
            assert!(packing.complete);
            update_order_status(&db, &admin, &order.order_id, "ready")
                .await
                .unwrap();
            let unpaid_collect = collect_order(
                &db,
                &admin,
                &order.order_id,
                all_ids.clone(),
                "collect-with-balance",
                None,
            )
            .await
            .unwrap_err();
            assert!(unpaid_collect.contains("still has"), "{unpaid_collect}");
            let settled = record_payment(
                &db,
                &admin,
                &order.order_id,
                RecordPaymentInput {
                    amount_minor: 700,
                    method: "cash".into(),
                    reference: None,
                    idempotency_key: "payment-rest".into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(settled.balance_minor, 0);
            assert!(collect_order(
                &db,
                &admin,
                &order.order_id,
                all_ids[..3].to_vec(),
                "collect-incomplete",
                None,
            )
            .await
            .is_err());
            let collected = collect_order(
                &db,
                &admin,
                &order.order_id,
                all_ids.clone(),
                "collect-once",
                None,
            )
            .await
            .unwrap();
            assert_eq!(collected.status, "collected");
            assert!(collected
                .pieces
                .iter()
                .all(|piece| piece.packing_matched && piece.collection_matched));

            let selected = reprint_output(
                &db,
                &admin,
                &order.order_id,
                "tags",
                vec![order.pieces[2].short_id.clone()],
                "tag-3-of-4",
            )
            .await
            .unwrap();
            let selected_payload: String =
                sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE id=?")
                    .bind(&selected.id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            let crate::printing::PrintDocument::Tags(doc) =
                serde_json::from_str(&selected_payload).unwrap()
            else {
                panic!("tags expected")
            };
            assert_eq!(
                doc.pieces
                    .iter()
                    .map(|p| (p.position, p.total))
                    .collect::<Vec<_>>(),
                vec![(3, 4)]
            );

            let pair = reprint_output(
                &db,
                &admin,
                &order.order_id,
                "tags",
                vec![
                    order.pieces[0].short_id.clone(),
                    order.pieces[3].short_id.clone(),
                ],
                "tag-1-and-4-of-4",
            )
            .await
            .unwrap();
            let pair_payload: String =
                sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE id=?")
                    .bind(&pair.id)
                    .fetch_one(db.writer_pool().unwrap())
                    .await
                    .unwrap();
            let crate::printing::PrintDocument::Tags(doc) =
                serde_json::from_str(&pair_payload).unwrap()
            else {
                panic!("tags expected")
            };
            assert_eq!(
                doc.pieces
                    .iter()
                    .map(|p| (p.position, p.total))
                    .collect::<Vec<_>>(),
                vec![(1, 4), (4, 4)]
            );
            sqlx::query("UPDATE counter_accounts SET pin_hash=?,pin_salt='restart-test-salt' WHERE id='fixture-admin'")
                .bind(hash_pin("4321", "restart-test-salt"))
                .execute(db.writer_pool().unwrap())
                .await
                .unwrap();
            drop(db);
            let reopened = DatabaseState::open(path.clone()).await;
            let reopened_session = CounterSession::default();
            login(
                &reopened,
                &reopened_session,
                "fixture-admin".into(),
                "4321".into(),
            )
            .await
            .unwrap();
            let persisted = get_order(&reopened, &reopened_session, &order.order_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(persisted.status, "collected");
            assert_eq!(persisted.paid_minor, 1100);
            assert!(persisted
                .pieces
                .iter()
                .all(|piece| piece.collection_matched));
            let queue = list_jobs(&reopened, &reopened_session, None).await.unwrap();
            assert!(queue.iter().any(|job| {
                job.order_id == order.order_id && job.order_number == order.order_number
            }));
            assert!(search_orders(
                &reopened,
                &reopened_session,
                &order.order_number,
                0,
                10,
                None
            )
            .await
            .unwrap()
            .iter()
            .any(|summary| summary.id == order.order_id));
            drop(reopened);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        });
    }

    /// Saves `order` now with an advance of `advance_minor` (no advance when `None`).
    async fn save_with_advance(
        db: &DatabaseState,
        session: &CounterSession,
        order: OrderInput,
        key: &str,
        advance_minor: Option<i64>,
    ) -> Result<SavedOrder, String> {
        let reviewed_quote = quote(db, session, &order).await?;
        save_order(
            db,
            session,
            SaveInput {
                print_preferences: None,
                order,
                reviewed_quote,
                idempotency_key: key.into(),
                payment: advance_minor.and_then(pay),
            },
        )
        .await
    }

    /// Saves an order and marks it ready for collection, with an optional advance.
    async fn ready_order(
        db: &DatabaseState,
        session: &CounterSession,
        order: OrderInput,
        key: &str,
        advance_minor: Option<i64>,
    ) -> SavedOrder {
        let saved = save_with_advance(db, session, order, key, advance_minor)
            .await
            .unwrap();
        update_order_status(db, session, &saved.order_id, "ready")
            .await
            .unwrap();
        saved
    }

    fn ids_of(order: &SavedOrder) -> Vec<String> {
        order.pieces.iter().map(|p| p.id.clone()).collect()
    }

    fn settle(amount_minor: i64, key: &str) -> RecordPaymentInput {
        RecordPaymentInput {
            amount_minor,
            method: "upi".into(),
            reference: Some("ref-1".into()),
            idempotency_key: key.into(),
        }
    }

    async fn payment_request_count(db: &DatabaseState, key: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM counter_payment_requests WHERE request_id=?")
            .bind(key)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap()
    }

    fn split(cash_minor: i64, upi_minor: i64, key: &str) -> RecordSplitPaymentInput {
        RecordSplitPaymentInput {
            cash_minor,
            upi_minor,
            reference: Some("split-ref".into()),
            idempotency_key: key.into(),
        }
    }

    async fn split_request_count(db: &DatabaseState, key: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM counter_split_payment_requests WHERE request_id=?")
            .bind(key)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap()
    }

    /// `(method, amount in paise, recorded_at)` for every payment on the order, oldest first.
    async fn split_payments(db: &DatabaseState, order_id: &str) -> Vec<(String, i64, String)> {
        sqlx::query_as(
            "SELECT method,CAST(ROUND(amount*100) AS INTEGER),recorded_at FROM payments WHERE order_id=? ORDER BY method",
        )
        .bind(order_id)
        .fetch_all(db.writer_pool().unwrap())
        .await
        .unwrap()
    }

    #[test]
    fn a_split_payment_writes_two_settlements_and_an_exact_retry_returns_the_same_bill() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "split-save", None).await;
            let total = order.total_minor;
            let cash = 2_000;
            let upi = total - cash;
            let input = split(cash, upi, "split-1");
            let saved = record_split_payment(&db, &admin, &order.order_id, input.clone())
                .await
                .unwrap();
            assert_eq!(
                (
                    saved.paid_minor,
                    saved.balance_minor,
                    saved.payment_status.as_str()
                ),
                (total, 0, "paid")
            );
            assert_eq!(saved.payments.len(), 2);
            let rows = split_payments(&db, &order.order_id).await;
            assert_eq!(
                rows,
                vec![
                    ("cash".to_string(), cash, rows[0].2.clone()),
                    ("upi".to_string(), upi, rows[0].2.clone()),
                ],
                "both methods share the same timestamp"
            );
            let request = sqlx::query(
                "SELECT cash_payment_id,upi_payment_id,payload_hash FROM counter_split_payment_requests WHERE request_id='split-1'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let cash_id: String = request.try_get("cash_payment_id").unwrap();
            let upi_id: String = request.try_get("upi_payment_id").unwrap();
            let hash: String = request.try_get("payload_hash").unwrap();
            assert!(!hash.is_empty());
            let ids = sqlx::query_as::<_, (String, String)>(
                "SELECT id,method FROM payments WHERE order_id=? ORDER BY method",
            )
            .bind(&order.order_id)
            .fetch_all(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(
                ids,
                vec![(cash_id, "cash".to_string()), (upi_id, "upi".to_string())]
            );
            // The same key and amounts return the bill unchanged.
            let retry = record_split_payment(&db, &admin, &order.order_id, input.clone())
                .await
                .unwrap();
            assert_eq!(retry.payments.len(), 2);
            assert_eq!(split_request_count(&db, "split-1").await, 1);
            // The same key with different amounts is refused.
            let changed = record_split_payment(
                &db,
                &admin,
                &order.order_id,
                split(cash + 1, upi, "split-1"),
            )
            .await
            .unwrap_err();
            assert!(changed.contains("already used"), "{changed}");
            // The same key on another bill is refused too.
            let other = ready_order(&db, &staff, order_input(1), "split-other", None).await;
            let moved = record_split_payment(&db, &admin, &other.order_id, input)
                .await
                .unwrap_err();
            assert!(moved.contains("already used"), "{moved}");
            // The final hand-over needs no payment and leaves both settlement rows alone.
            let collected = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids_of(&order),
                "split-collect",
                None,
            )
            .await
            .unwrap();
            assert_eq!(collected.status, "collected");
            assert_eq!(collected.payments.len(), 2);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_split_payment_rejects_bad_amounts_and_cannot_exceed_the_balance() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "split-invalid", None).await;
            for (cash, upi, expected) in [
                (0, 100, "positive Cash amount"),
                (100, 0, "positive Cash amount"),
                (-1, 100, "positive Cash amount"),
                (
                    order.total_minor,
                    1,
                    "cannot exceed the outstanding balance",
                ),
            ] {
                let err = record_split_payment(
                    &db,
                    &admin,
                    &order.order_id,
                    split(cash, upi, "split-bad"),
                )
                .await
                .unwrap_err();
                assert!(err.contains(expected), "{cash}/{upi}: {err}");
            }
            assert_eq!(split_payments(&db, &order.order_id).await, vec![]);
            assert_eq!(split_request_count(&db, "split-bad").await, 0);
            assert_eq!(
                get_saved(&db, &order.order_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .payment_status,
                "unpaid"
            );
            let missing = record_split_payment(
                &db,
                &admin,
                "missing-order",
                split(100, 100, "split-missing"),
            )
            .await
            .unwrap_err();
            assert_eq!(missing, "Order not found.");
            // A locked session cannot submit anything.
            let locked = CounterSession::default();
            let offline = record_split_payment(
                &db,
                &locked,
                &order.order_id,
                split(100, 100, "split-locked"),
            )
            .await
            .unwrap_err();
            assert!(offline.contains("Log in"), "{offline}");
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_split_and_a_single_payment_cannot_share_a_key_or_overpay() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "split-cross-key", None).await;
            let total = order.total_minor;
            let saved = record_split_payment(
                &db,
                &admin,
                &order.order_id,
                split(2_000, total - 2_000, "split-cross"),
            )
            .await
            .unwrap();
            assert_eq!(saved.payments.len(), 2);
            // The split key cannot be reused by a single payment.
            let reused = record_payment(
                &db,
                &admin,
                &order.order_id,
                RecordPaymentInput {
                    amount_minor: 100,
                    method: "cash".into(),
                    reference: None,
                    idempotency_key: "split-cross".into(),
                },
            )
            .await
            .unwrap_err();
            assert!(reused.contains("already used"), "{reused}");
            // A second split with a fresh key cannot overpay the now paid bill.
            let overpaid =
                record_split_payment(&db, &admin, &order.order_id, split(100, 100, "split-over"))
                    .await
                    .unwrap_err();
            assert!(overpaid.contains("cannot exceed"), "{overpaid}");
            assert_eq!(split_payments(&db, &order.order_id).await.len(), 2);
            // A key used by a single payment cannot be reused by a split on another bill.
            let other = ready_order(&db, &staff, order_input(1), "split-cross-other", None).await;
            record_payment(
                &db,
                &admin,
                &other.order_id,
                RecordPaymentInput {
                    amount_minor: 100,
                    method: "upi".into(),
                    reference: None,
                    idempotency_key: "single-cross".into(),
                },
            )
            .await
            .unwrap();
            let reused = record_split_payment(
                &db,
                &admin,
                &other.order_id,
                split(100, 100, "single-cross"),
            )
            .await
            .unwrap_err();
            assert!(reused.contains("already used"), "{reused}");
            cleanup(db, path).await;
        });
    }

    #[test]
    fn payments_are_refused_on_cancelled_or_trashed_bills() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let cancelled = ready_order(&db, &staff, order_input(1), "split-cancel", None).await;
            cancel_order(
                &db,
                &admin,
                &cancelled.order_id,
                "Customer changed their mind",
            )
            .await
            .unwrap();
            let err = record_split_payment(
                &db,
                &admin,
                &cancelled.order_id,
                split(100, 100, "split-cancelled"),
            )
            .await
            .unwrap_err();
            assert!(err.contains("cancelled"), "{err}");
            assert_eq!(
                record_payment(
                    &db,
                    &admin,
                    &cancelled.order_id,
                    settle(100, "single-cancelled"),
                )
                .await
                .unwrap_err(),
                "Payments cannot be added to a cancelled order."
            );
            let trashed = ready_order(&db, &staff, order_input(1), "split-trash", None).await;
            trash_order(&db, &admin, &trashed.order_id).await.unwrap();
            let err = record_split_payment(
                &db,
                &admin,
                &trashed.order_id,
                split(100, 100, "split-trashed"),
            )
            .await
            .unwrap_err();
            assert!(err.contains("trashed"), "{err}");
            assert_eq!(
                record_payment(
                    &db,
                    &admin,
                    &trashed.order_id,
                    settle(100, "single-trashed"),
                )
                .await
                .unwrap_err(),
                "Payments cannot be added to a trashed order."
            );
            assert!(get_saved(&db, &trashed.order_id)
                .await
                .unwrap()
                .unwrap()
                .payments
                .is_empty());
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_failed_second_split_insert_rolls_back_both_payments_and_the_request() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "split-rollback", None).await;
            let pool = db.writer_pool().unwrap();
            sqlx::query(
                "CREATE TRIGGER fail_split_upi BEFORE INSERT ON payments WHEN NEW.method='upi' \
                 BEGIN SELECT RAISE(ABORT,'forced split failure'); END",
            )
            .execute(pool)
            .await
            .unwrap();
            let failed = record_split_payment(
                &db,
                &admin,
                &order.order_id,
                split(2_000, order.total_minor - 2_000, "split-fails"),
            )
            .await
            .unwrap_err();
            assert!(failed.contains("forced split failure"), "{failed}");
            assert_eq!(split_payments(&db, &order.order_id).await, vec![]);
            assert_eq!(split_request_count(&db, "split-fails").await, 0);
            let audits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM counter_audit WHERE action='split_payment_recorded' AND entity_id=?",
            )
            .bind(&order.order_id)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(audits, 0);
            assert_eq!(
                get_saved(&db, &order.order_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .payment_status,
                "unpaid"
            );
            sqlx::query("DROP TRIGGER fail_split_upi")
                .execute(pool)
                .await
                .unwrap();
            let saved = record_split_payment(
                &db,
                &admin,
                &order.order_id,
                split(2_000, order.total_minor - 2_000, "split-fails"),
            )
            .await
            .unwrap();
            assert_eq!(saved.payments.len(), 2);
            assert_eq!(split_request_count(&db, "split-fails").await, 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_failed_handover_after_a_split_keeps_both_payments_and_a_retry_adds_none() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "split-handover", None).await;
            let ids = ids_of(&order);
            record_split_payment(
                &db,
                &admin,
                &order.order_id,
                split(2_000, order.total_minor - 2_000, "split-before-handover"),
            )
            .await
            .unwrap();
            let incomplete = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids[..1].to_vec(),
                "split-handover-fail",
                None,
            )
            .await
            .unwrap_err();
            assert!(incomplete.contains("Every order piece"), "{incomplete}");
            let after = get_saved(&db, &order.order_id).await.unwrap().unwrap();
            assert_eq!((after.status.as_str(), after.payments.len()), ("ready", 2));
            let collected = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids,
                "split-handover-retry",
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                (collected.status.as_str(), collected.payments.len()),
                ("collected", 2)
            );
            assert_eq!(split_request_count(&db, "split-before-handover").await, 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_split_can_be_voided_or_cancelled_one_method_at_a_time() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "split-void", None).await;
            let total = order.total_minor;
            let saved = record_split_payment(
                &db,
                &admin,
                &order.order_id,
                split(2_000, total - 2_000, "split-void-key"),
            )
            .await
            .unwrap();
            let cash_id = saved
                .payments
                .iter()
                .find(|payment| payment.method == "cash")
                .unwrap()
                .id
                .clone();
            let voided = void_payment(&db, &admin, &order.order_id, &cash_id, "Cash was returned")
                .await
                .unwrap();
            assert_eq!(
                (voided.paid_minor, voided.balance_minor),
                (total - 2_000, 2_000)
            );
            assert_eq!(voided.payment_status, "partially_paid");
            let mut methods = voided
                .payments
                .iter()
                .map(|payment| {
                    (
                        payment.method.as_str(),
                        payment.amount_minor,
                        payment.voided,
                    )
                })
                .collect::<Vec<_>>();
            methods.sort_by(|a, b| a.0.cmp(b.0));
            assert_eq!(
                methods,
                vec![("cash", 2_000, true), ("upi", total - 2_000, false)]
            );
            let cancelled =
                cancel_order(&db, &admin, &order.order_id, "Customer cancelled the order")
                    .await
                    .unwrap();
            assert_eq!(cancelled.refund_due_minor, total);
            assert!(cancelled.payments.iter().all(|payment| payment.voided));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_later_payment_is_a_settlement_and_takes_the_order_from_partly_paid_to_paid() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = save_with_advance(&db, &staff, order_input(1), "settle-save", None)
                .await
                .unwrap();
            assert_eq!(order.customer_name, "Fixture Customer");
            assert_eq!(order.customer_phone, "9990000000");
            assert_eq!(order.payment_status, "unpaid");
            let total = order.total_minor;
            let first = total / 2;
            let partial = record_payment(&db, &admin, &order.order_id, settle(first, "settle-1"))
                .await
                .unwrap();
            assert_eq!(partial.payment_status, "partially_paid");
            assert_eq!(partial.balance_minor, total - first);
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                (
                    "partially_paid".to_string(),
                    vec![("settlement".to_string(), first)]
                )
            );
            let rest = total - first;
            let paid = record_payment(&db, &admin, &order.order_id, settle(rest, "settle-2"))
                .await
                .unwrap();
            assert_eq!(
                (paid.payment_status.as_str(), paid.balance_minor),
                ("paid", 0)
            );
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                (
                    "paid".to_string(),
                    vec![
                        ("settlement".to_string(), first),
                        ("settlement".to_string(), rest)
                    ]
                )
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn collecting_with_the_balance_payment_records_the_settlement_and_hands_over_once() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "exact", None).await;
            assert_eq!(order.collected_at, None);
            let total = order.total_minor;
            let ids = ids_of(&order);
            let collected = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids.clone(),
                "collect-exact",
                Some(settle(total, "pay-exact")),
            )
            .await
            .unwrap();
            assert_eq!(collected.status, "collected");
            assert_eq!(
                (collected.balance_minor, collected.payment_status.as_str()),
                (0, "paid")
            );
            assert!(collected.collected_at.is_some());
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("paid".to_string(), vec![("settlement".to_string(), total)])
            );
            // The same collection retried returns the earlier success and records nothing more.
            let again = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids,
                "collect-exact",
                Some(settle(total, "pay-exact")),
            )
            .await
            .unwrap();
            assert_eq!(again.collected_at, collected.collected_at);
            assert_eq!(again.payments.len(), 1);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_collection_payment_short_of_the_balance_writes_nothing_and_keeps_the_order_ready() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "short-pay", None).await;
            let total = order.total_minor;
            let err = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids_of(&order),
                "collect-short",
                Some(settle(total / 2, "pay-short")),
            )
            .await
            .unwrap_err();
            assert!(err.contains("still has"), "{err}");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("unpaid".to_string(), vec![])
            );
            assert_eq!(payment_request_count(&db, "pay-short").await, 0);
            let after = get_saved(&db, &order.order_id).await.unwrap().unwrap();
            assert_eq!((after.status.as_str(), after.collected_at), ("ready", None));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_collection_payment_above_the_balance_is_refused_and_writes_nothing() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "over-pay", None).await;
            let total = order.total_minor;
            let err = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids_of(&order),
                "collect-over",
                Some(settle(total + 1, "pay-over")),
            )
            .await
            .unwrap_err();
            assert_eq!(err, "Payment cannot exceed the outstanding balance.");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("unpaid".to_string(), vec![])
            );
            assert_eq!(payment_request_count(&db, "pay-over").await, 0);
            assert_eq!(
                get_saved(&db, &order.order_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "ready"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_collection_payment_on_an_order_not_yet_ready_is_never_recorded() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = save_with_advance(&db, &staff, order_input(1), "not-ready", None)
                .await
                .unwrap();
            let total = order.total_minor;
            let err = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids_of(&order),
                "collect-early",
                Some(settle(total, "pay-early")),
            )
            .await
            .unwrap_err();
            assert!(err.contains("Only ready orders"), "{err}");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("unpaid".to_string(), vec![])
            );
            assert_eq!(payment_request_count(&db, "pay-early").await, 0);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_failed_collection_takes_its_payment_with_it_so_a_retry_charges_once() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(2), "rollback", None).await;
            let total = order.total_minor;
            let ids = ids_of(&order);
            // Only one of two pieces is confirmed, so the handover fails after the payment was written.
            let incomplete = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids[..1].to_vec(),
                "collect-try-1",
                Some(settle(total, "pay-retry")),
            )
            .await
            .unwrap_err();
            assert!(incomplete.contains("Every order piece"), "{incomplete}");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("unpaid".to_string(), vec![])
            );
            assert_eq!(payment_request_count(&db, "pay-retry").await, 0);
            let collected = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids,
                "collect-try-2",
                Some(settle(total, "pay-retry")),
            )
            .await
            .unwrap();
            assert_eq!(collected.status, "collected");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("paid".to_string(), vec![("settlement".to_string(), total)])
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_payment_already_recorded_is_not_charged_again_by_a_fresh_collection() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let order = ready_order(&db, &staff, order_input(1), "recorded-first", None).await;
            let total = order.total_minor;
            record_payment(&db, &admin, &order.order_id, settle(total, "pay-first"))
                .await
                .unwrap();
            let collected = collect_order(
                &db,
                &staff,
                &order.order_id,
                ids_of(&order),
                "collect-after-pay",
                Some(settle(total, "pay-first")),
            )
            .await
            .unwrap();
            assert_eq!(collected.status, "collected");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("paid".to_string(), vec![("settlement".to_string(), total)])
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_payment_key_used_for_another_order_is_refused_at_collection() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let first = ready_order(&db, &staff, order_input(1), "key-first", None).await;
            let second = ready_order(&db, &staff, order_input(1), "key-second", None).await;
            record_payment(
                &db,
                &admin,
                &first.order_id,
                settle(first.total_minor, "shared-pay"),
            )
            .await
            .unwrap();
            let err = collect_order(
                &db,
                &staff,
                &second.order_id,
                ids_of(&second),
                "collect-second",
                Some(settle(second.total_minor, "shared-pay")),
            )
            .await
            .unwrap_err();
            assert!(
                err.contains("already used for a different payment"),
                "{err}"
            );
            assert_eq!(
                payment_state(&db, &second.order_id).await,
                ("unpaid".to_string(), vec![])
            );
            assert_eq!(
                get_saved(&db, &second.order_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "ready"
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn collecting_without_a_payment_keeps_a_paid_order_and_its_advance_kind() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let _admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let total = quote(&db, &staff, &order_input(1))
                .await
                .unwrap()
                .total_minor;
            let order = ready_order(&db, &staff, order_input(1), "paid-at-save", Some(total)).await;
            let collected =
                collect_order(&db, &staff, &order.order_id, ids_of(&order), "plain", None)
                    .await
                    .unwrap();
            assert_eq!(collected.status, "collected");
            assert_eq!(
                payment_state(&db, &order.order_id).await,
                ("paid".to_string(), vec![("advance".to_string(), total)])
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn a_cancelled_order_keeps_its_payment_history_and_the_money_to_return() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let total = quote(&db, &staff, &order_input(2))
                .await
                .unwrap()
                .total_minor;
            let advance = total / 2;
            let settlement = total / 4;
            let order =
                save_with_advance(&db, &staff, order_input(2), "cancel-history", Some(advance))
                    .await
                    .unwrap();
            let settled = record_payment(
                &db,
                &admin,
                &order.order_id,
                settle(settlement, "cancel-settle"),
            )
            .await
            .unwrap();
            assert_eq!(settled.payment_status, "partially_paid");
            assert_eq!(
                settled.refund_due_minor, 0,
                "only cancelled orders owe money back"
            );
            assert_eq!(
                settled
                    .payments
                    .iter()
                    .map(|p| (p.kind.as_str(), p.amount_minor, p.voided))
                    .collect::<Vec<_>>(),
                vec![
                    ("advance", advance, false),
                    ("settlement", settlement, false)
                ]
            );
            let cancelled = cancel_order(&db, &admin, &order.order_id, "customer left")
                .await
                .unwrap();
            assert_eq!(
                (
                    cancelled.status.as_str(),
                    cancelled.payment_status.as_str(),
                    cancelled.paid_minor,
                    cancelled.refund_due_minor,
                ),
                ("cancelled", "unpaid", 0, advance + settlement)
            );
            assert_eq!(
                cancelled
                    .payments
                    .iter()
                    .map(|p| (p.kind.as_str(), p.voided))
                    .collect::<Vec<_>>(),
                vec![("advance", true), ("settlement", true)],
                "voided payments stay in the history"
            );
            assert_eq!(cancelled.collected_at, None);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn checklists_cannot_change_on_a_cancelled_or_collected_order() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let cancelled = save_with_advance(&db, &staff, order_input(1), "closed-cancel", None)
                .await
                .unwrap();
            cancel_order(&db, &admin, &cancelled.order_id, "entered twice")
                .await
                .unwrap();
            let refused = match_pieces(
                &db,
                &staff,
                &cancelled.order_id,
                "packing",
                ids_of(&cancelled),
            )
            .await
            .unwrap_err();
            assert_eq!(refused, "This order is cancelled.");

            let total = quote(&db, &staff, &order_input(1))
                .await
                .unwrap()
                .total_minor;
            let collected =
                ready_order(&db, &staff, order_input(1), "closed-collect", Some(total)).await;
            collect_order(
                &db,
                &staff,
                &collected.order_id,
                ids_of(&collected),
                "closed-req",
                None,
            )
            .await
            .unwrap();
            let refused = match_pieces(
                &db,
                &staff,
                &collected.order_id,
                "collection",
                ids_of(&collected),
            )
            .await
            .unwrap_err();
            assert_eq!(refused, "This order has already been collected.");

            let open = save_with_advance(&db, &staff, order_input(1), "still-open", None)
                .await
                .unwrap();
            let matched = match_pieces(&db, &staff, &open.order_id, "packing", ids_of(&open))
                .await
                .unwrap();
            assert!(matched.complete);
            cleanup(db, path).await;
        });
    }
    fn edit_of(order: OrderInput, total_minor: i64, reason: &str) -> EditOrderInput {
        EditOrderInput {
            order,
            reason: reason.into(),
            reviewed_total_minor: total_minor,
        }
    }

    #[test]
    fn an_admin_edits_prices_and_the_discount_while_pieces_and_payments_stay() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let saved = save_with(&db, &staff, order_input(2), "edit-prices")
                .await
                .unwrap();
            assert_eq!((saved.total_minor, saved.paid_minor), (6000, 6000));
            let id = saved.order_id.clone();

            let mut cheaper = order_input(2);
            cheaper.items[0].unit_price_override_minor = Some(2500);
            assert!(edit_order(
                &db,
                &staff,
                &id,
                edit_of(cheaper.clone(), 5000, "Wrong price")
            )
            .await
            .unwrap_err()
            .contains("Administrator"));
            assert!(
                edit_order(&db, &admin, &id, edit_of(cheaper.clone(), 5000, "x"))
                    .await
                    .unwrap_err()
                    .contains("reason")
            );
            assert!(edit_order(
                &db,
                &admin,
                &id,
                edit_of(cheaper.clone(), 9999, "Wrong price")
            )
            .await
            .unwrap_err()
            .contains("total changed"));
            assert!(edit_order(
                &db,
                &admin,
                "missing",
                edit_of(cheaper.clone(), 5000, "Wrong price")
            )
            .await
            .unwrap_err()
            .contains("not found"));

            let edited = edit_order(&db, &admin, &id, edit_of(cheaper, 5000, "  Wrong price  "))
                .await
                .unwrap();
            assert_eq!((edited.total_minor, edited.paid_minor), (5000, 6000));
            assert_eq!(edited.balance_minor, -1000);
            assert_eq!(edited.payment_status, "overpaid");
            assert_eq!(edited.lines[0].unit_price_minor, 2500);
            assert_eq!(edited.lines[0].line_total_minor, 5000);
            let ids = |order: &SavedOrder| {
                order
                    .pieces
                    .iter()
                    .map(|piece| piece.id.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                ids(&edited),
                ids(&saved),
                "a price change keeps the pieces and tags"
            );

            // The extra discount is read back from the last edit, and can be taken off again.
            let mut discounted = order_input(2);
            discounted.manual_discount_minor = Some(500);
            let with_discount = edit_order(
                &db,
                &admin,
                &id,
                edit_of(discounted, 5500, "Regular customer"),
            )
            .await
            .unwrap();
            assert_eq!(
                (
                    with_discount.total_minor,
                    with_discount.discount_minor,
                    with_discount.manual_discount_minor,
                    with_discount.subtotal_minor
                ),
                (5500, 500, 500, 6000)
            );
            let plain = edit_order(
                &db,
                &admin,
                &id,
                edit_of(order_input(2), 6000, "Discount removed"),
            )
            .await
            .unwrap();
            assert_eq!(
                (
                    plain.total_minor,
                    plain.manual_discount_minor,
                    plain.payment_status.as_str()
                ),
                (6000, 0, "paid")
            );

            let audit_row: String = sqlx::query_scalar(
                "SELECT details_json FROM counter_audit WHERE action='order_edited' ORDER BY created_at,rowid LIMIT 1",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let details: serde_json::Value = serde_json::from_str(&audit_row).unwrap();
            assert_eq!(details["reason"], "Wrong price");
            assert_eq!(details["linesChanged"], false);
            assert_eq!(details["previousTotalMinor"], 6000);
            assert_eq!(details["newTotalMinor"], 5000);
            assert_eq!(details["previousLines"][0]["unitPriceMinor"], 3000);
            assert_eq!(details["newLines"][0]["unitPriceMinor"], 2500);
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_admin_edit_can_change_the_customer_and_lines_and_queues_the_new_bill_unprinted() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let saved = save_with(&db, &staff, order_input(2), "edit-lines")
                .await
                .unwrap();
            let id = saved.order_id.clone();

            let mut changed = order_input(3);
            changed.customer.name = "Renamed Customer".into();
            changed.customer.phone = "9991112222".into();
            changed.items.push(LineInput {
                garment_id: "g-shirt".into(),
                service_id: "svc-iron".into(),
                quantity: 1,
                unit_price_override_minor: None,
            });
            let new_quote = quote(&db, &admin, &changed).await.unwrap();
            let edited = edit_order(
                &db,
                &admin,
                &id,
                edit_of(changed, new_quote.total_minor, "Customer added a shirt"),
            )
            .await
            .unwrap();
            assert_eq!(
                (
                    edited.customer_name.as_str(),
                    edited.customer_phone.as_str()
                ),
                ("Renamed Customer", "9991112222")
            );
            assert_eq!(edited.lines.len(), 2);
            assert_eq!(edited.lines[0].quantity, 3);
            assert_eq!(edited.pieces.len(), 4);
            assert_eq!(edited.total_minor, new_quote.total_minor);
            assert_eq!(edited.payment_status, "partially_paid");
            assert_eq!(edited.balance_minor, new_quote.total_minor - 6000);
            assert_eq!(
                edited.order_number, saved.order_number,
                "the bill number stays"
            );
            assert_eq!(
                edited.promised_at, saved.promised_at,
                "the promised time stays"
            );
            assert!(edited
                .pieces
                .iter()
                .all(|piece| piece.short_id.starts_with(&saved.pieces[0].short_id[..8])));

            // Nothing prints by itself; the latest bill and tags document the edit for reprints.
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM print_jobs WHERE order_id=? AND state='pending'",
            )
            .bind(&id)
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            assert_eq!(pending, 0);
            let latest_bill: String = sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE order_id=? AND kind='bill' AND source_job_id IS NULL ORDER BY created_at DESC,rowid DESC LIMIT 1")
                .bind(&id).fetch_one(db.writer_pool().unwrap()).await.unwrap();
            let Ok(crate::printing::PrintDocument::Bill(bill)) = serde_json::from_str(&latest_bill)
            else {
                panic!("the latest bill document is a bill");
            };
            assert_eq!((bill.items.len(), bill.items[0].quantity), (2, 3));
            assert_eq!(bill.customer_name, "Renamed Customer");
            assert_eq!(bill.paid_minor, 6000);
            let latest_tags: String = sqlx::query_scalar("SELECT payload_json FROM print_jobs WHERE order_id=? AND kind='tags' AND source_job_id IS NULL ORDER BY created_at DESC,rowid DESC LIMIT 1")
                .bind(&id).fetch_one(db.writer_pool().unwrap()).await.unwrap();
            let Ok(crate::printing::PrintDocument::Tags(tags)) = serde_json::from_str(&latest_tags)
            else {
                panic!("the latest tag document is tags");
            };
            assert_eq!(tags.pieces.len(), 3, "the plain iron piece carries no tag");
            assert!(tags.customer_name.starts_with("Renamed"));

            // Old and removed lines are gone; a line can also be removed down to one.
            let mut single = order_input(1);
            single.customer.name = "Renamed Customer".into();
            single.customer.phone = "9991112222".into();
            let one = edit_order(&db, &admin, &id, edit_of(single, 3000, "Only one shirt"))
                .await
                .unwrap();
            assert_eq!(
                (
                    one.lines.len(),
                    one.pieces.len(),
                    one.payment_status.as_str()
                ),
                (1, 1, "overpaid")
            );
            assert!(
                edit_order(&db, &admin, &id, edit_of(order_input(0), 0, "Nothing left"))
                    .await
                    .unwrap_err()
                    .contains("quantities")
            );
            cleanup(db, path).await;
        });
    }

    #[test]
    fn edits_are_limited_once_items_are_handed_over_and_refused_on_cancelled_or_binned_orders() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let saved = ready_order(&db, &staff, order_input(2), "edit-handed", Some(6000)).await;
            let id = saved.order_id.clone();
            hand_over_items(&db, &staff, &id, &[saved.lines[0].item_id.clone()])
                .await
                .unwrap();

            let refused = edit_order(&db, &admin, &id, edit_of(order_input(3), 9000, "One more"))
                .await
                .unwrap_err();
            assert!(
                refused.contains("already packed or handed over"),
                "{refused}"
            );
            let still: SavedOrder = get_saved(&db, &id).await.unwrap().unwrap();
            assert_eq!(still.pieces.len(), 2, "a refused edit changes nothing");

            let mut cheaper = order_input(2);
            cheaper.items[0].unit_price_override_minor = Some(2000);
            let priced = edit_order(&db, &admin, &id, edit_of(cheaper, 4000, "Price agreed"))
                .await
                .unwrap();
            assert_eq!(priced.total_minor, 4000, "prices can change after handover");

            let other = save_with(&db, &staff, order_input(1), "edit-cancelled")
                .await
                .unwrap();
            cancel_order(&db, &admin, &other.order_id, "entered twice")
                .await
                .unwrap();
            assert!(edit_order(
                &db,
                &admin,
                &other.order_id,
                edit_of(order_input(1), 3000, "Too late")
            )
            .await
            .unwrap_err()
            .contains("cancelled"));
            let binned = save_with(&db, &staff, order_input(1), "edit-binned")
                .await
                .unwrap();
            trash_order(&db, &admin, &binned.order_id).await.unwrap();
            assert!(edit_order(
                &db,
                &admin,
                &binned.order_id,
                edit_of(order_input(1), 3000, "In the bin")
            )
            .await
            .unwrap_err()
            .contains("bin"));
            cleanup(db, path).await;
        });
    }

    #[test]
    fn an_admin_can_void_one_payment_and_the_balance_returns() {
        tauri::async_runtime::block_on(async {
            let path = fixture_path();
            let db = DatabaseState::open(path.clone()).await;
            let admin = admin_fixture(&db).await;
            let staff = staff_fixture(&db).await;
            let saved = save_with(&db, &staff, order_input(2), "void-one")
                .await
                .unwrap();
            let id = saved.order_id.clone();
            let payment = saved.payments[0].id.clone();

            assert!(
                void_payment(&db, &staff, &id, &payment, "Typed wrong amount")
                    .await
                    .unwrap_err()
                    .contains("Administrator")
            );
            assert!(void_payment(&db, &admin, &id, &payment, "no")
                .await
                .unwrap_err()
                .contains("reason"));
            assert!(
                void_payment(&db, &admin, "missing", &payment, "Typed wrong amount")
                    .await
                    .unwrap_err()
                    .contains("not found")
            );
            assert!(
                void_payment(&db, &admin, &id, "missing", "Typed wrong amount")
                    .await
                    .unwrap_err()
                    .contains("Payment not found")
            );

            let voided = void_payment(&db, &admin, &id, &payment, "  Typed wrong amount ")
                .await
                .unwrap();
            assert_eq!((voided.paid_minor, voided.balance_minor), (0, 6000));
            assert_eq!(voided.payment_status, "unpaid");
            assert!(
                voided.payments[0].voided,
                "the history keeps the voided payment"
            );
            assert!(void_payment(&db, &admin, &id, &payment, "Again")
                .await
                .unwrap_err()
                .contains("already voided"));
            let audit_row: String = sqlx::query_scalar(
                "SELECT details_json FROM counter_audit WHERE action='payment_voided'",
            )
            .fetch_one(db.writer_pool().unwrap())
            .await
            .unwrap();
            let details: serde_json::Value = serde_json::from_str(&audit_row).unwrap();
            assert_eq!(
                (details["amountMinor"].as_i64(), details["reason"].as_str()),
                (Some(6000), Some("Typed wrong amount"))
            );

            // The right amount can be taken again, and a cancelled order's payments are already void.
            let again = record_payment(
                &db,
                &staff,
                &id,
                RecordPaymentInput {
                    amount_minor: 6000,
                    method: "upi".into(),
                    reference: None,
                    idempotency_key: "retake".into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(again.payment_status, "paid");
            cancel_order(&db, &admin, &id, "entered twice")
                .await
                .unwrap();
            assert!(
                void_payment(&db, &admin, &id, &again.payments[1].id, "Late")
                    .await
                    .unwrap_err()
                    .contains("cancelled")
            );
            cleanup(db, path).await;
        });
    }
}
