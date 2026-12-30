//! The self-hosted store: one SQLite file holding a single tenant, the installation.
//!
//! Every write runs in `BEGIN IMMEDIATE`, so ingest and rollup never interleave, and the
//! database runs in WAL mode with `synchronous = FULL`, so a committed batch survives a
//! power cut before the server answers. Calls run on Tokio's blocking pool behind one
//! connection; a pilot's volume does not need a pool.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ledger_core::event::{Allocation, Source, Tokens, UsageEvent};
use ledger_core::ids::{DeviceId, DeviceName, EventId, ModelName, ProjectId, SessionId, TenantId};
use ledger_core::labels::{Label, Labels};
use ledger_core::pricing::{
    AttoUsd, LongContext, ModelPrice, PriceBook, december_2026_prices, gemini_prices, seed_prices,
};
use ledger_core::report::{
    self, DailyUsageRow, SessionCounts, SessionTouch, UsageBreakdownRow, UsageReportRow, UsageSlice,
};
use ledger_core::rollup::{BucketKey, DailyKey, StoredEvent, plan_rollup};
use ledger_core::time::{Day, TimeRange, Timestamp};
use ledger_core::totals::Totals;
use rusqlite::types::Value;
use rusqlite::{
    CachedStatement, Connection, ErrorCode, OpenFlags, OptionalExtension, Params, Row, TransactionBehavior, params,
    params_from_iter,
};

use crate::{
    AuthenticatedDevice, DeviceStore, DeviceSummary, IngestOutcome, Installation, InstallationStore, NewDevice,
    PriceStore, Project, ProjectStore, ReadTokenStore, ReadTokenSummary, ReportStore, RolledUpEvent, RollupOutcome,
    StoreError, StoreResult, TokenDigest, UsageStore,
};

/// Each entry upgrades the schema by one `user_version`.
const MIGRATIONS: [&str; 4] = [
    include_str!("sqlite/schema_v1.sql"),
    include_str!("sqlite/schema_v2.sql"),
    include_str!("sqlite/schema_v3.sql"),
    include_str!("sqlite/schema_v4.sql"),
];

/// Why a blocking call failed, before it is named after its operation.
enum Failure {
    Sql(rusqlite::Error),
    /// A stored value no longer passes its domain rule.
    Unreadable,
    Store(StoreError),
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

type Op<T> = Result<T, Failure>;

/// A fixed description of a driver error. SQLite's own messages can quote values.
fn detail(error: &rusqlite::Error) -> &'static str {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => "busy",
        Some(ErrorCode::ConstraintViolation) => "constraint",
        Some(ErrorCode::DiskFull) => "disk full",
        Some(ErrorCode::ReadOnly) => "read only",
        Some(ErrorCode::CannotOpen) => "cannot open",
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt) => "corrupt",
        Some(_) => "sqlite",
        None => "driver",
    }
}

fn named(operation: &'static str, failure: Failure) -> StoreError {
    match failure {
        Failure::Sql(error) => StoreError::Storage { operation, detail: detail(&error) },
        Failure::Unreadable => StoreError::Storage { operation, detail: "unreadable row" },
        Failure::Store(error) => error,
    }
}

fn parsed<T>(value: Option<T>) -> Op<T> {
    value.ok_or(Failure::Unreadable)
}

fn instant(millis: i64) -> Op<Timestamp> {
    parsed(Timestamp::from_millis(millis))
}

fn collect<T>(mut statement: CachedStatement<'_>, params: impl Params, read: impl Fn(&Row<'_>) -> Op<T>) -> Op<Vec<T>> {
    let mut rows = statement.query(params)?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        items.push(read(row)?);
    }
    Ok(items)
}

/// The files SQLite keeps beside the database in WAL mode.
fn sidecars(path: &Path) -> [PathBuf; 2] {
    ["-wal", "-shm"].map(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    })
}

/// Checks that only the database's owner can replace it, creates it at mode 0600 when
/// missing, and returns the path SQLite opens: the file in its canonical directory.
///
/// The directory must belong to the user this process runs as and be writable by that
/// user alone, and every directory above it by root or that user alone, unless sticky
/// like `/tmp`. Nobody else can then swap the file between this check and the open,
/// which follows no symbolic link. The database and its sidecars must be regular files
/// of that user that group and other users cannot access. The umask can only narrow 0600.
#[cfg(unix)]
fn private_file(path: &Path, create: bool) -> StoreResult<PathBuf> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let refuse = |detail| StoreError::Storage { operation: "open", detail };
    let name = path.file_name().ok_or_else(|| refuse("the database path names no file"))?;
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let directory = std::fs::canonicalize(parent).map_err(|_| refuse("cannot find the database directory"))?;
    let owner = effective_uid();
    trusted_directory(&directory, owner).map_err(refuse)?;
    let path = directory.join(name);
    if create {
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(refuse("cannot create the database file")),
        }
    }
    let [wal, shm] = sidecars(&path);
    for file in [path.clone(), wal, shm] {
        match std::fs::symlink_metadata(&file) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(refuse(
                    "the database or its -wal or -shm file is a symbolic link or not a file; use the file itself",
                ));
            }
            Ok(metadata) if metadata.uid() != owner => {
                return Err(refuse(
                    "the database or its -wal or -shm file belongs to another user; run the server as its owner",
                ));
            }
            Ok(metadata) if metadata.permissions().mode() & 0o077 != 0 => {
                return Err(refuse(
                    "the database or its -wal or -shm file is open to other users; run chmod 600 on each",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(refuse("cannot read the database file's permissions")),
        }
    }
    Ok(path)
}

// The C library std already links on unix. `uid_t` is `u32` on Linux and macOS, and
// `geteuid` cannot fail. Declared here rather than adding the libc crate for one call.
#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "geteuid"]
    safe fn c_geteuid() -> u32;
}

/// The user this process runs as, asked of the kernel rather than inferred from a file it
/// creates, which a remote filesystem may map to another owner.
#[cfg(unix)]
fn effective_uid() -> u32 {
    c_geteuid()
}

/// Whether only `user` (and root) can change what `directory`, a canonical path, holds.
#[cfg(unix)]
fn trusted_directory(directory: &Path, user: u32) -> Result<(), &'static str> {
    trusted_directory_with(directory, user, |path| std::fs::symlink_metadata(path))
}

/// Walks from the root down. A component is checked only after every directory above it
/// passed, and passing means only root or `user` can rename or replace entries in it (or,
/// in a sticky directory, only the entry's owner), so nothing already checked can be moved
/// away while the walk goes on. Each entry is read without following links: a component
/// swapped for a symbolic link after canonicalization is refused. `read` is injected so
/// tests can see the order.
#[cfg(unix)]
fn trusted_directory_with(
    directory: &Path,
    user: u32,
    mut read: impl FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<(), &'static str> {
    use std::os::unix::fs::MetadataExt;

    const SHARED: u32 = 0o022;
    const STICKY: u32 = 0o1000;
    let mut check = |path: &Path| match read(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(metadata),
        Ok(_) => Err("a directory on the database path was replaced by a symbolic link or a file"),
        Err(_) => Err("cannot read the database directory's permissions"),
    };
    let mut path: Vec<&Path> = directory.ancestors().collect();
    path.reverse();
    let Some((leaf, above)) = path.split_last() else {
        return Err("the database directory has no path");
    };
    for ancestor in above {
        let metadata = check(ancestor)?;
        if metadata.uid() != 0 && metadata.uid() != user {
            return Err(
                "a directory above the database belongs to another user; move it under directories only root or its owner can write",
            );
        }
        if metadata.mode() & SHARED != 0 && metadata.mode() & STICKY == 0 {
            return Err(
                "a directory above the database is writable by other users; move it under directories only root or its owner can write",
            );
        }
    }
    let own = check(leaf)?;
    if own.uid() != user {
        return Err("the database directory belongs to another user; run the server as its owner");
    }
    if own.mode() & SHARED != 0 {
        return Err("the database directory is writable by other users; run chmod go-w on it");
    }
    Ok(())
}

/// Outside unix there are no mode bits to set: the file inherits its directory's access
/// control, so keep the database in a directory only its owner can read.
#[cfg(not(unix))]
fn private_file(path: &Path, _create: bool) -> StoreResult<PathBuf> {
    Ok(path.to_owned())
}

#[derive(Clone)]
pub struct SqliteStore {
    connection: Arc<Mutex<Connection>>,
    installation: Installation,
}

impl SqliteStore {
    /// Opens or creates the ledger at `path`. `init` names the installation only when
    /// the file is new; an existing installation keeps its id and name.
    ///
    /// The file holds token digests and usage, so on unix it is private to its owner: a new
    /// file is created at mode 0600 before SQLite opens it, and SQLite gives its `-wal`
    /// and `-shm` files the database's mode. An existing database or sidecar that other
    /// users can read or write is refused rather than tightened, since an operator who
    /// loosened it may have meant to; the error names `chmod 600`. So is a database in a
    /// directory that others can write, or reached through a symbolic link.
    pub fn open(path: &Path, init: &Installation, now: Timestamp) -> StoreResult<Self> {
        let path = private_file(path, true)?;
        let flags = OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let connection = Connection::open_with_flags(path, flags).map_err(|error| named("open", error.into()))?;
        Self::set_up(connection, init, now)
    }

    /// A private database that disappears with the store, for tests.
    pub fn open_in_memory(init: &Installation, now: Timestamp) -> StoreResult<Self> {
        let connection = Connection::open_in_memory().map_err(|error| named("open", error.into()))?;
        Self::set_up(connection, init, now)
    }

    /// Opens an existing ledger without creating an installation or running migrations.
    pub fn open_read_only(path: &Path) -> StoreResult<Self> {
        let path = private_file(path, false)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let open = || -> Op<Self> {
            let connection = Connection::open_with_flags(path, flags)?;
            connection.busy_timeout(Duration::from_secs(5))?;
            let version = schema_version(&connection)?;
            if version != MIGRATIONS.len() {
                return Err(StoreError::Storage {
                    operation: "open",
                    detail: "incompatible schema version; open it with the matching tokenmetry-server",
                }
                .into());
            }
            let installation = read_installation(&connection)?;
            Ok(Self { connection: Arc::new(Mutex::new(connection)), installation })
        };
        open().map_err(|failure| named("open", failure))
    }

    fn set_up(mut connection: Connection, init: &Installation, now: Timestamp) -> StoreResult<Self> {
        let installation = (|| -> Op<Installation> {
            connection.busy_timeout(Duration::from_secs(5))?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.pragma_update(None, "synchronous", "FULL")?;
            connection.pragma_update(None, "foreign_keys", true)?;
            migrate(&mut connection)?;
            connection.execute(
                "insert into installation (singleton, id, organization_name, created_at) values (1, ?1, ?2, ?3)
                 on conflict do nothing",
                params![init.id.as_str(), init.organization_name, now.millis()],
            )?;
            read_installation(&connection)
        })()
        .map_err(|failure| named("open", failure))?;
        Ok(Self { connection: Arc::new(Mutex::new(connection)), installation })
    }

    /// Runs `work` on the blocking pool with the connection.
    async fn run<T: Send + 'static>(
        &self,
        operation: &'static str,
        work: impl FnOnce(&mut Connection) -> Op<T> + Send + 'static,
    ) -> StoreResult<T> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut connection =
                connection.lock().map_err(|_| StoreError::Storage { operation, detail: "poisoned" })?;
            work(&mut connection).map_err(|failure| named(operation, failure))
        })
        .await
        .map_err(|_| StoreError::Storage { operation, detail: "task" })?
    }

    /// The one tenant this store holds.
    fn tenant(&self, tenant: &TenantId) -> StoreResult<String> {
        (tenant == &self.installation.id).then(|| tenant.to_string()).ok_or(StoreError::UnknownTenant)
    }
}

fn read_installation(connection: &Connection) -> Op<Installation> {
    let (id, organization_name) =
        connection.query_row("select id, organization_name from installation where singleton = 1", [], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
    Ok(Installation { id: parsed(TenantId::parse(&id))?, organization_name })
}

fn schema_version(connection: &Connection) -> Op<usize> {
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    usize::try_from(version).map_err(|_| Failure::Unreadable)
}

fn migrate(connection: &mut Connection) -> Op<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = schema_version(&transaction)?;
    if version > MIGRATIONS.len() {
        return Err(StoreError::Storage { operation: "migrate", detail: "schema is newer than this server" }.into());
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        transaction.execute_batch(sql)?;
        match index {
            0 => seed_prices().iter().try_for_each(|price| write_price(&transaction, price))?,
            2 => gemini_prices().iter().try_for_each(|price| seed_price(&transaction, price))?,
            3 => seed_december_prices(&transaction)?,
            _ => {}
        }
        let next_version = i64::try_from(index + 1).map_err(|_| Failure::Unreadable)?;
        transaction.pragma_update(None, "user_version", next_version)?;
    }
    transaction.commit()?;
    Ok(())
}

// ---- Events --------------------------------------------------------------------------

const EVENT_COLUMNS: &str = "e.device_id, e.event_id, e.source, e.occurred_at, e.received_at, e.ingested_at, \
     e.session_id, e.model, e.project_id, e.attribution, e.input_tokens, e.output_tokens, e.cache_read_tokens, \
     e.cache_write_tokens, e.reasoning_tokens, e.reported_cost_usd_micros, e.effort, e.skill, e.agent, e.query_source";

fn label_text(label: &Option<Label>) -> Option<String> {
    label.as_ref().map(|label| label.as_str().to_owned())
}

fn labels_values(labels: &Labels) -> [Value; 4] {
    [&labels.effort, &labels.skill, &labels.agent, &labels.query_source].map(|label| label_text(label).into())
}

fn read_labels(row: &Row<'_>, start: usize) -> Op<Labels> {
    let label = |index: usize, keep: fn(&str) -> Option<Label>| -> Op<Option<Label>> {
        row.get::<_, Option<String>>(index)?.map(|text| parsed(keep(&text))).transpose()
    };
    Ok(Labels {
        effort: label(start, Label::effort)?,
        skill: label(start + 1, Label::identifier)?,
        agent: label(start + 2, Label::identifier)?,
        query_source: label(start + 3, Label::identifier)?,
    })
}

fn read_event(row: &Row<'_>) -> Op<StoredEvent> {
    let text = |index: usize| row.get::<_, String>(index);
    let project_id = row.get::<_, Option<String>>(8)?.map(|id| parsed(ProjectId::parse(&id))).transpose()?;
    let event = UsageEvent {
        event_id: parsed(EventId::parse(&text(1)?))?,
        source: parsed(Source::parse(&text(2)?))?,
        occurred_at: instant(row.get(3)?)?,
        received_at: instant(row.get(4)?)?,
        session_id: row.get::<_, Option<String>>(6)?.map(|id| parsed(SessionId::parse(&id))).transpose()?,
        model: parsed(ModelName::parse(&text(7)?))?,
        allocation: parsed(Allocation::from_parts(project_id, &text(9)?))?,
        tokens: Tokens {
            input: row.get(10)?,
            output: row.get(11)?,
            cache_read: row.get(12)?,
            cache_write: row.get(13)?,
            reasoning: row.get(14)?,
        },
        reported_cost_usd_micros: row.get(15)?,
        labels: read_labels(row, 16)?,
    };
    Ok(StoredEvent { device_id: parsed(DeviceId::parse(&text(0)?))?, event, ingested_at: instant(row.get(5)?)? })
}

fn event_values(device_id: &str, event: &UsageEvent, ingested_at: Timestamp) -> Vec<Value> {
    let head: [Value; 16] = [
        device_id.to_owned().into(),
        event.event_id.to_string().into(),
        event.source.as_str().to_owned().into(),
        event.occurred_at.millis().into(),
        event.received_at.millis().into(),
        ingested_at.millis().into(),
        event.session_id.as_ref().map(SessionId::to_string).into(),
        event.model.to_string().into(),
        event.allocation.project_id().map(ProjectId::to_string).into(),
        event.allocation.attribution().to_owned().into(),
        event.tokens.input.into(),
        event.tokens.output.into(),
        event.tokens.cache_read.into(),
        event.tokens.cache_write.into(),
        event.tokens.reasoning.into(),
        event.reported_cost_usd_micros.into(),
    ];
    head.into_iter().chain(labels_values(&event.labels)).collect()
}

// ---- Totals rows ----------------------------------------------------------------------

const TOTALS_NAMES: [&str; 10] = [
    "events",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "reported_cost_usd_micros",
    "events_without_cost",
    "estimated_cost_attousd",
    "events_without_price",
];

/// An exact estimate is stored as its decimal digits; anything else is unreadable.
fn read_estimate(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<AttoUsd>> {
    row.get::<_, Option<String>>(index)?
        .map(|digits| {
            AttoUsd::from_digits(&digits).ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(index, TOTALS_NAMES[8].to_owned(), rusqlite::types::Type::Text)
            })
        })
        .transpose()
}

fn read_totals(row: &Row<'_>, start: usize) -> rusqlite::Result<Totals> {
    Ok(Totals {
        events: row.get(start)?,
        input_tokens: row.get(start + 1)?,
        output_tokens: row.get(start + 2)?,
        cache_read_tokens: row.get(start + 3)?,
        cache_write_tokens: row.get(start + 4)?,
        reasoning_tokens: row.get(start + 5)?,
        reported_cost_usd_micros: row.get(start + 6)?,
        events_without_cost: row.get(start + 7)?,
        estimated_cost: read_estimate(row, start + 8)?,
        events_without_price: row.get(start + 9)?,
    })
}

fn totals_values(totals: &Totals) -> [Value; 10] {
    [
        totals.events.into(),
        totals.input_tokens.into(),
        totals.output_tokens.into(),
        totals.cache_read_tokens.into(),
        totals.cache_write_tokens.into(),
        totals.reasoning_tokens.into(),
        totals.reported_cost_usd_micros.into(),
        totals.events_without_cost.into(),
        totals.estimated_cost.map(AttoUsd::to_digits).into(),
        totals.events_without_price.into(),
    ]
}

/// Adds `totals` to the row of `table` whose key columns equal `key` (null included),
/// or inserts that row.
fn add_totals(connection: &Connection, table: &str, columns: &[&str], key: Vec<Value>, totals: Totals) -> Op<()> {
    let matches = columns.iter().enumerate().map(|(i, column)| format!("{column} is ?{}", i + 1)).collect::<Vec<_>>();
    let found = connection
        .prepare_cached(&format!(
            "select rowid, {} from {table} where {}",
            TOTALS_NAMES.join(", "),
            matches.join(" and ")
        ))?
        .query_row(params_from_iter(&key), |row| Ok((row.get::<_, i64>(0)?, read_totals(row, 1)?)))
        .optional()?;
    match found {
        Some((rowid, existing)) => {
            let sets = TOTALS_NAMES.iter().enumerate().map(|(i, column)| format!("{column} = ?{}", i + 1));
            let values = totals_values(&(existing + totals)).into_iter().chain([Value::Integer(rowid)]);
            connection
                .prepare_cached(&format!(
                    "update {table} set {} where rowid = ?{}",
                    sets.collect::<Vec<_>>().join(", "),
                    TOTALS_NAMES.len() + 1
                ))?
                .execute(params_from_iter(values))?;
        }
        None => {
            let names: Vec<&str> = columns.iter().chain(TOTALS_NAMES.iter()).copied().collect();
            let placeholders = (1..=names.len()).map(|i| format!("?{i}")).collect::<Vec<_>>();
            connection
                .prepare_cached(&format!(
                    "insert into {table} ({}) values ({})",
                    names.join(", "),
                    placeholders.join(", ")
                ))?
                .execute(params_from_iter(key.into_iter().chain(totals_values(&totals))))?;
        }
    }
    Ok(())
}

const DAILY_KEY: [&str; 10] =
    ["day", "device_id", "source", "model", "project_id", "attribution", "effort", "skill", "agent", "query_source"];

fn daily_key_values(key: &DailyKey) -> Vec<Value> {
    let head: [Value; 6] = [
        key.day.to_string().into(),
        key.device_id.to_string().into(),
        key.source.as_str().to_owned().into(),
        key.model.to_string().into(),
        key.allocation.project_id().map(ProjectId::to_string).into(),
        key.allocation.attribution().to_owned().into(),
    ];
    head.into_iter().chain(labels_values(&key.labels)).collect()
}

const BUCKET_KEY: [&str; 7] =
    ["device_id", "time_basis", "bucket_start", "source", "model", "project_id", "attribution"];

fn bucket_key_values(key: &BucketKey) -> Vec<Value> {
    vec![
        key.device_id.to_string().into(),
        key.basis.as_str().to_owned().into(),
        key.bucket_start.millis().into(),
        key.source.as_str().to_owned().into(),
        key.model.to_string().into(),
        key.allocation.project_id().map(ProjectId::to_string).into(),
        key.allocation.attribution().to_owned().into(),
    ]
}

fn read_daily_slice(row: &Row<'_>) -> Op<UsageSlice> {
    Ok(UsageSlice {
        day: parsed(Day::parse(&row.get::<_, String>(0)?))?,
        device_id: parsed(DeviceId::parse(&row.get::<_, String>(1)?))?,
        project_id: row.get::<_, Option<String>>(2)?.map(|id| parsed(ProjectId::parse(&id))).transpose()?,
        source: parsed(Source::parse(&row.get::<_, String>(3)?))?,
        model: parsed(ModelName::parse(&row.get::<_, String>(4)?))?,
        labels: read_labels(row, 5)?,
        totals: read_totals(row, 9)?,
    })
}

// ---- Prices ---------------------------------------------------------------------------

const PRICE_COLUMNS: &str = "model, effective_from, input_usd_per_mtok, cached_input_usd_per_mtok, \
     cache_write_usd_per_mtok, output_usd_per_mtok, long_context_threshold, long_context_input_multiplier, \
     long_context_cache_multiplier, long_context_output_multiplier, source_url, checked_on";

fn read_price(row: &Row<'_>) -> Op<ModelPrice> {
    let long_context = match row.get::<_, Option<i64>>(6)? {
        Some(threshold_tokens) => Some(LongContext {
            threshold_tokens,
            input_multiplier: row.get(7)?,
            cache_multiplier: row.get(8)?,
            output_multiplier: row.get(9)?,
        }),
        None => None,
    };
    let price = ModelPrice {
        model: parsed(ModelName::parse(&row.get::<_, String>(0)?))?,
        effective_from: row.get::<_, Option<i64>>(1)?.map(instant).transpose()?,
        input_usd_per_mtok: row.get(2)?,
        cached_input_usd_per_mtok: row.get(3)?,
        cache_write_usd_per_mtok: row.get(4)?,
        output_usd_per_mtok: row.get(5)?,
        long_context,
        source_url: row.get(10)?,
        checked_on: parsed(Day::parse(&row.get::<_, String>(11)?))?,
    };
    // An estimate is exact only for a checked price.
    price.check().map_err(|_| Failure::Unreadable)?;
    Ok(price)
}

fn price_book(connection: &Connection) -> Op<PriceBook> {
    let prices =
        collect(connection.prepare_cached(&format!("select {PRICE_COLUMNS} from model_prices"))?, [], read_price)?;
    Ok(PriceBook::new(prices))
}

/// Compare against the unmodified timeline, even for models with two new starts.
/// A later seed must never end an operator's earlier price.
fn seed_december_prices(connection: &Connection) -> Op<()> {
    let before = price_book(connection)?;
    let defaults = PriceBook::new(seed_prices().into_iter().chain(gemini_prices()));
    for price in december_2026_prices() {
        if let Some(start) = price.effective_from
            && let Some(previous) = before.price_at(&price.model, start)
            && Some(previous) != defaults.price_at(&price.model, start)
        {
            continue;
        }
        seed_price(connection, &price)?;
    }
    Ok(())
}

/// Writes a seeded price unless one is already recorded for the same model and start, so
/// an operator's price wins, as the TypeScript migration's `on conflict do nothing` does.
fn seed_price(connection: &Connection, price: &ModelPrice) -> Op<()> {
    let recorded: bool = connection.query_row(
        "select exists (select 1 from model_prices where model = ?1 and effective_from is ?2)",
        params![price.model.as_str(), price.effective_from.map(Timestamp::millis)],
        |row| row.get(0),
    )?;
    if recorded { Ok(()) } else { write_price(connection, price) }
}

/// Refuses a price outside the TypeScript bounds or finer than the exact estimate allows.
fn write_price(connection: &Connection, price: &ModelPrice) -> Op<()> {
    price.check().map_err(|_| StoreError::Storage { operation: "save_price", detail: "invalid price" })?;
    let effective_from = price.effective_from.map(Timestamp::millis);
    connection.execute(
        "delete from model_prices where model = ?1 and effective_from is ?2",
        params![price.model.as_str(), effective_from],
    )?;
    let long = price.long_context;
    connection.execute(
        &format!(
            "insert into model_prices ({PRICE_COLUMNS}) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
        ),
        params![
            price.model.as_str(),
            effective_from,
            price.input_usd_per_mtok,
            price.cached_input_usd_per_mtok,
            price.cache_write_usd_per_mtok,
            price.output_usd_per_mtok,
            long.map(|l| l.threshold_tokens),
            long.map(|l| l.input_multiplier),
            long.map(|l| l.cache_multiplier),
            long.map(|l| l.output_multiplier),
            price.source_url,
            price.checked_on.to_string(),
        ],
    )?;
    Ok(())
}

// ---- Devices and read tokens ----------------------------------------------------------

const DEVICE_SUMMARY: &str = "select d.id, d.name, d.created_at, d.revoked_at,
       (select max(e.occurred_at) from usage_events e where e.device_id = d.id),
       (select max(u.day) from usage_daily u where u.device_id = d.id)
     from devices d where d.tenant_id = ?1";

fn read_device(row: &Row<'_>) -> Op<DeviceSummary> {
    let raw_day = row.get::<_, Option<i64>>(4)?.map(instant).transpose()?.map(Timestamp::day);
    let rolled_day = row.get::<_, Option<String>>(5)?.map(|day| parsed(Day::parse(&day))).transpose()?;
    Ok(DeviceSummary {
        id: parsed(DeviceId::parse(&row.get::<_, String>(0)?))?,
        name: parsed(DeviceName::parse(&row.get::<_, String>(1)?))?,
        created_at: instant(row.get(2)?)?,
        revoked_at: row.get::<_, Option<i64>>(3)?.map(instant).transpose()?,
        last_usage_day: raw_day.max(rolled_day),
    })
}

enum DeviceRef<'a> {
    Id(&'a str),
    Name(&'a str),
}

fn device(connection: &Connection, tenant: &str, device: DeviceRef<'_>) -> Op<Option<DeviceSummary>> {
    let (column, value) = match device {
        DeviceRef::Id(id) => ("id", id),
        DeviceRef::Name(name) => ("name", name),
    };
    let statement = connection.prepare_cached(&format!("{DEVICE_SUMMARY} and d.{column} = ?2"))?;
    Ok(collect(statement, params![tenant, value], read_device)?.into_iter().next())
}

fn read_token_summary(row: &Row<'_>) -> Op<ReadTokenSummary> {
    Ok(ReadTokenSummary {
        name: parsed(DeviceName::parse(&row.get::<_, String>(0)?))?,
        created_at: instant(row.get(1)?)?,
        revoked_at: row.get::<_, Option<i64>>(2)?.map(instant).transpose()?,
    })
}

fn read_token(connection: &Connection, tenant: &str, name: &str) -> Op<Option<ReadTokenSummary>> {
    let statement = connection
        .prepare_cached("select name, created_at, revoked_at from read_tokens where tenant_id = ?1 and name = ?2")?;
    Ok(collect(statement, params![tenant, name], read_token_summary)?.into_iter().next())
}

// ---- Reports --------------------------------------------------------------------------

/// Raw events in the range, priced now, and rolled-up days that overlap it, read in one
/// transaction so a concurrent rollup cannot count an event twice or not at all.
fn slices(connection: &mut Connection, tenant: &str, range: TimeRange) -> Op<Vec<UsageSlice>> {
    let transaction = connection.transaction()?;
    let prices = price_book(&transaction)?;
    let raw = collect(
        transaction.prepare_cached(&format!(
            "select {EVENT_COLUMNS} from usage_events e join devices d on d.id = e.device_id
             where d.tenant_id = ?1 and e.occurred_at >= ?2 and e.occurred_at < ?3"
        ))?,
        params![tenant, range.from().millis(), range.to().millis()],
        read_event,
    )?;
    let last_day = range.to().checked_add_millis(-1).unwrap_or(range.to()).day();
    let rolled = collect(
        transaction.prepare_cached(&format!(
            "select u.day, u.device_id, u.project_id, u.source, u.model, u.effort, u.skill, u.agent, u.query_source, {}
             from usage_daily u join devices d on d.id = u.device_id
             where d.tenant_id = ?1 and u.day between ?2 and ?3",
            TOTALS_NAMES.join(", ")
        ))?,
        params![tenant, range.from().day().to_string(), last_day.to_string()],
        read_daily_slice,
    )?;
    let raw_slices = raw.iter().map(|stored| UsageSlice::of_event(&stored.device_id, &stored.event, &prices));
    Ok(raw_slices.chain(rolled.into_iter().filter(|slice| range.overlaps_day(slice.day))).collect())
}

fn device_names(connection: &Connection, tenant: &str) -> Op<HashMap<DeviceId, DeviceName>> {
    let statement = connection.prepare_cached("select id, name from devices where tenant_id = ?1")?;
    let pairs = collect(statement, [tenant], |row| {
        Ok((parsed(DeviceId::parse(&row.get::<_, String>(0)?))?, parsed(DeviceName::parse(&row.get::<_, String>(1)?))?))
    })?;
    Ok(pairs.into_iter().collect())
}

impl InstallationStore for SqliteStore {
    async fn installation(&self) -> StoreResult<Installation> {
        Ok(self.installation.clone())
    }
}

impl DeviceStore for SqliteStore {
    async fn device_for_token(&self, token: TokenDigest) -> StoreResult<Option<AuthenticatedDevice>> {
        self.run("device_for_token", move |connection| {
            let statement = connection
                .prepare_cached("select id, tenant_id from devices where token_sha256 = ?1 and revoked_at is null")?;
            let found = collect(statement, [token.as_bytes().as_slice()], |row| {
                Ok(AuthenticatedDevice {
                    device_id: parsed(DeviceId::parse(&row.get::<_, String>(0)?))?,
                    tenant: parsed(TenantId::parse(&row.get::<_, String>(1)?))?,
                })
            })?;
            Ok(found.into_iter().next())
        })
        .await
    }

    async fn enroll_device(
        &self,
        tenant: &TenantId,
        device: NewDevice,
        now: Timestamp,
    ) -> StoreResult<Option<DeviceSummary>> {
        let tenant = self.tenant(tenant)?;
        self.run("enroll_device", move |connection| {
            let inserted = connection.execute(
                "insert into devices (id, tenant_id, name, token_sha256, created_at) values (?1, ?2, ?3, ?4, ?5)
                 on conflict do nothing",
                params![
                    device.id.as_str(),
                    tenant,
                    device.name.as_str(),
                    device.token.as_bytes().as_slice(),
                    now.millis()
                ],
            )?;
            if inserted == 0 { Ok(None) } else { self::device(connection, &tenant, DeviceRef::Id(device.id.as_str())) }
        })
        .await
    }

    async fn rotate_device_token(
        &self,
        tenant: &TenantId,
        name: &DeviceName,
        token: TokenDigest,
    ) -> StoreResult<Option<DeviceSummary>> {
        let tenant = self.tenant(tenant)?;
        let name = name.to_string();
        self.run("rotate_device_token", move |connection| {
            let updated = connection.execute(
                "update devices set token_sha256 = ?1, revoked_at = null where tenant_id = ?2 and name = ?3",
                params![token.as_bytes().as_slice(), tenant, name],
            )?;
            if updated == 0 { Ok(None) } else { device(connection, &tenant, DeviceRef::Name(&name)) }
        })
        .await
    }

    async fn issue_device_token(
        &self,
        tenant: &TenantId,
        id: &DeviceId,
        token: TokenDigest,
    ) -> StoreResult<Option<DeviceSummary>> {
        let tenant = self.tenant(tenant)?;
        let id = id.to_string();
        self.run("issue_device_token", move |connection| {
            let updated = connection.execute(
                "update devices set token_sha256 = ?1, revoked_at = null where tenant_id = ?2 and id = ?3",
                params![token.as_bytes().as_slice(), tenant, id],
            )?;
            if updated == 0 { Ok(None) } else { device(connection, &tenant, DeviceRef::Id(&id)) }
        })
        .await
    }

    async fn revoke_device(
        &self,
        tenant: &TenantId,
        id: &DeviceId,
        now: Timestamp,
    ) -> StoreResult<Option<DeviceSummary>> {
        let tenant = self.tenant(tenant)?;
        let id = id.to_string();
        self.run("revoke_device", move |connection| {
            connection.execute(
                "update devices set revoked_at = coalesce(revoked_at, ?1) where tenant_id = ?2 and id = ?3",
                params![now.millis(), tenant, id],
            )?;
            device(connection, &tenant, DeviceRef::Id(&id))
        })
        .await
    }

    async fn devices(&self, tenant: &TenantId) -> StoreResult<Vec<DeviceSummary>> {
        let tenant = self.tenant(tenant)?;
        self.run("devices", move |connection| {
            collect(connection.prepare_cached(&format!("{DEVICE_SUMMARY} order by d.name"))?, [tenant], read_device)
        })
        .await
    }
}

impl UsageStore for SqliteStore {
    async fn ingest(
        &self,
        device: &AuthenticatedDevice,
        events: &[UsageEvent],
        now: Timestamp,
    ) -> StoreResult<IngestOutcome> {
        let tenant = self.tenant(&device.tenant)?;
        let device_id = device.device_id.to_string();
        let events = events.to_vec();
        self.run("ingest", move |connection| {
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let inserted = {
                let active = transaction
                    .prepare_cached("select 1 from devices where id = ?1 and tenant_id = ?2 and revoked_at is null")?
                    .exists(params![device_id, tenant])?;
                if !active {
                    return Err(StoreError::UnknownDevice.into());
                }
                let mut rolled_up =
                    transaction.prepare_cached("select 1 from rolled_up_events where device_id = ?1 and event_id = ?2")?;
                // `on conflict … do nothing` covers only the key; any other violation aborts.
                let mut insert = transaction.prepare_cached(
                    "insert into usage_events (device_id, event_id, source, occurred_at, received_at, ingested_at,
                       session_id, model, project_id, attribution, input_tokens, output_tokens, cache_read_tokens,
                       cache_write_tokens, reasoning_tokens, reported_cost_usd_micros, effort, skill, agent, query_source)
                     values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
                     on conflict (device_id, event_id) do nothing",
                )?;
                events.iter().try_fold(0usize, |inserted, event| -> Op<usize> {
                    if rolled_up.exists(params![device_id, event.event_id.as_str()])? {
                        return Ok(inserted);
                    }
                    Ok(inserted + insert.execute(params_from_iter(event_values(&device_id, event, now)))?)
                })?
            };
            transaction.commit()?;
            Ok(IngestOutcome {
                acknowledged: events.iter().map(|event| event.event_id.clone()).collect(),
                duplicates: events.len() - inserted,
            })
        })
        .await
    }

    async fn roll_up(&self, before: Timestamp) -> StoreResult<RollupOutcome> {
        self.run("roll_up", move |connection| {
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let events = collect(
                transaction
                    .prepare_cached(&format!("select {EVENT_COLUMNS} from usage_events e where e.occurred_at < ?1"))?,
                [before.millis()],
                read_event,
            )?;
            if events.is_empty() {
                return Ok(RollupOutcome { events: 0, buckets: 0 });
            }
            let plan = plan_rollup(&events, &price_book(&transaction)?);
            plan.daily.iter().try_for_each(|(key, totals)| {
                add_totals(&transaction, "usage_daily", &DAILY_KEY, daily_key_values(key), *totals)
            })?;
            plan.buckets.iter().try_for_each(|(key, totals)| {
                add_totals(&transaction, "usage_time_buckets", &BUCKET_KEY, bucket_key_values(key), *totals)
            })?;
            {
                let mut keep = transaction.prepare_cached(
                    "insert into rolled_up_events (device_id, event_id, project_id, scope_known) values (?1, ?2, ?3, 1)
                     on conflict (device_id, event_id) do nothing",
                )?;
                plan.folded.iter().try_for_each(|folded| -> Op<()> {
                    keep.execute(params![
                        folded.device_id.as_str(),
                        folded.event_id.as_str(),
                        folded.project_id.as_ref().map(ProjectId::as_str)
                    ])?;
                    Ok(())
                })?;
            }
            let deleted = transaction.execute("delete from usage_events where occurred_at < ?1", [before.millis()])?;
            if deleted != plan.folded.len() {
                return Err(
                    StoreError::Storage { operation: "roll_up", detail: "raw events changed during rollup" }.into()
                );
            }
            transaction.commit()?;
            Ok(RollupOutcome { events: plan.folded.len(), buckets: plan.buckets.len() })
        })
        .await
    }

    async fn rolled_up_events(&self, tenant: &TenantId, device: &DeviceId) -> StoreResult<Vec<RolledUpEvent>> {
        let tenant = self.tenant(tenant)?;
        let device = device.to_string();
        self.run("rolled_up_events", move |connection| {
            let statement = connection.prepare_cached(
                "select r.event_id, r.project_id, r.scope_known from rolled_up_events r
                 join devices d on d.id = r.device_id
                 where d.tenant_id = ?1 and r.device_id = ?2 order by r.event_id",
            )?;
            collect(statement, params![tenant, device], |row| {
                Ok(RolledUpEvent {
                    event_id: parsed(EventId::parse(&row.get::<_, String>(0)?))?,
                    project_id: row.get::<_, Option<String>>(1)?.map(|id| parsed(ProjectId::parse(&id))).transpose()?,
                    scope_known: row.get(2)?,
                })
            })
        })
        .await
    }
}

impl ReportStore for SqliteStore {
    async fn usage_report(&self, tenant: &TenantId, range: TimeRange) -> StoreResult<Vec<UsageReportRow>> {
        let tenant = self.tenant(tenant)?;
        self.run("usage_report", move |connection| Ok(report::usage_report(slices(connection, &tenant, range)?))).await
    }

    async fn breakdown(&self, tenant: &TenantId, range: TimeRange) -> StoreResult<Vec<UsageBreakdownRow>> {
        let tenant = self.tenant(tenant)?;
        self.run("breakdown", move |connection| {
            let slices = slices(connection, &tenant, range)?;
            Ok(report::breakdown(slices, &device_names(connection, &tenant)?))
        })
        .await
    }

    async fn daily(&self, tenant: &TenantId, range: TimeRange) -> StoreResult<Vec<DailyUsageRow>> {
        let tenant = self.tenant(tenant)?;
        self.run("daily", move |connection| Ok(report::daily(slices(connection, &tenant, range)?))).await
    }

    async fn sessions(&self, tenant: &TenantId, range: TimeRange) -> StoreResult<SessionCounts> {
        let tenant = self.tenant(tenant)?;
        self.run("sessions", move |connection| {
            let transaction = connection.transaction()?;
            let touches = collect(transaction.prepare_cached(
                    "select e.source, e.session_id, e.project_id from usage_events e join devices d on d.id = e.device_id
                     where d.tenant_id = ?1 and e.session_id is not null and e.occurred_at >= ?2 and e.occurred_at < ?3",
                )?,
                params![tenant, range.from().millis(), range.to().millis()],
                |row| {
                    Ok(SessionTouch {
                        source: parsed(Source::parse(&row.get::<_, String>(0)?))?,
                        session_id: parsed(SessionId::parse(&row.get::<_, String>(1)?))?,
                        project_id: row.get::<_, Option<String>>(2)?.map(|id| parsed(ProjectId::parse(&id))).transpose()?,
                    })
                },
            )?;
            let companies: HashMap<String, String> = collect(transaction
                    .prepare_cached("select id, company from projects where tenant_id = ?1 and company is not null")?,
                [&tenant],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .into_iter()
            .collect();
            let newest_rolled_up: Option<String> = transaction.query_row(
                "select max(u.day) from usage_daily u join devices d on d.id = u.device_id where d.tenant_id = ?1",
                [&tenant],
                |row| row.get(0),
            )?;
            let counted_from =
                newest_rolled_up.map(|day| parsed(Day::parse(&day))).transpose()?.and_then(Day::next);
            Ok(report::session_counts(touches, |project| companies.get(project.as_str()).map(String::as_str), counted_from))
        })
        .await
    }
}

impl PriceStore for SqliteStore {
    async fn current_prices(&self, at: Timestamp) -> StoreResult<Vec<ModelPrice>> {
        self.run("current_prices", move |connection| {
            Ok(price_book(connection)?.current(at).into_iter().cloned().collect())
        })
        .await
    }

    async fn save_price(&self, price: ModelPrice) -> StoreResult<()> {
        self.run("save_price", move |connection| {
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            write_price(&transaction, &price)?;
            transaction.commit()?;
            Ok(())
        })
        .await
    }
}

impl ProjectStore for SqliteStore {
    async fn projects(&self, tenant: &TenantId) -> StoreResult<Vec<Project>> {
        let tenant = self.tenant(tenant)?;
        self.run("projects", move |connection| {
            collect(
                connection.prepare_cached(
                    "select id, name, company, repositories from projects where tenant_id = ?1 order by id",
                )?,
                [tenant],
                |row| {
                    let repositories: Vec<String> =
                        serde_json::from_str(&row.get::<_, String>(3)?).map_err(|_| Failure::Unreadable)?;
                    Ok(Project {
                        id: parsed(ProjectId::parse(&row.get::<_, String>(0)?))?,
                        name: row.get(1)?,
                        company: row.get(2)?,
                        repositories,
                    })
                },
            )
        })
        .await
    }

    async fn save_project(&self, tenant: &TenantId, project: Project) -> StoreResult<()> {
        let tenant = self.tenant(tenant)?;
        self.run("save_project", move |connection| {
            let repositories = serde_json::to_string(&project.repositories)
                .map_err(|_| StoreError::Storage { operation: "save_project", detail: "unencodable repositories" })?;
            connection.execute(
                "insert into projects (tenant_id, id, name, company, repositories) values (?1, ?2, ?3, ?4, ?5)
                 on conflict (tenant_id, id) do update
                   set name = excluded.name, company = excluded.company, repositories = excluded.repositories",
                params![tenant, project.id.as_str(), project.name, project.company, repositories],
            )?;
            Ok(())
        })
        .await
    }
}

impl ReadTokenStore for SqliteStore {
    async fn create_read_token(
        &self,
        tenant: &TenantId,
        name: &DeviceName,
        token: TokenDigest,
        now: Timestamp,
    ) -> StoreResult<Option<ReadTokenSummary>> {
        let tenant = self.tenant(tenant)?;
        let name = name.to_string();
        self.run("create_read_token", move |connection| {
            let inserted = connection.execute(
                "insert into read_tokens (tenant_id, name, token_sha256, created_at) values (?1, ?2, ?3, ?4)
                 on conflict do nothing",
                params![tenant, name, token.as_bytes().as_slice(), now.millis()],
            )?;
            if inserted == 0 { Ok(None) } else { read_token(connection, &tenant, &name) }
        })
        .await
    }

    async fn tenant_for_read_token(&self, token: TokenDigest) -> StoreResult<Option<TenantId>> {
        self.run("tenant_for_read_token", move |connection| {
            let statement = connection
                .prepare_cached("select tenant_id from read_tokens where token_sha256 = ?1 and revoked_at is null")?;
            let found = collect(statement, [token.as_bytes().as_slice()], |row| {
                parsed(TenantId::parse(&row.get::<_, String>(0)?))
            })?;
            Ok(found.into_iter().next())
        })
        .await
    }

    async fn revoke_read_token(
        &self,
        tenant: &TenantId,
        name: &DeviceName,
        now: Timestamp,
    ) -> StoreResult<Option<ReadTokenSummary>> {
        let tenant = self.tenant(tenant)?;
        let name = name.to_string();
        self.run("revoke_read_token", move |connection| {
            connection.execute(
                "update read_tokens set revoked_at = coalesce(revoked_at, ?1) where tenant_id = ?2 and name = ?3",
                params![now.millis(), tenant, name],
            )?;
            read_token(connection, &tenant, &name)
        })
        .await
    }

    async fn read_tokens(&self, tenant: &TenantId) -> StoreResult<Vec<ReadTokenSummary>> {
        let tenant = self.tenant(tenant)?;
        self.run("read_tokens", move |connection| {
            collect(
                connection.prepare_cached(
                    "select name, created_at, revoked_at from read_tokens where tenant_id = ?1 order by name",
                )?,
                [tenant],
                read_token_summary,
            )
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::Fixture;

    #[test]
    fn invalid_or_newer_schema_versions_are_not_migrated() {
        for version in [-1, 5] {
            let mut connection = Connection::open_in_memory().unwrap();
            connection.pragma_update(None, "user_version", version).unwrap();
            assert!(migrate(&mut connection).is_err());
            let remaining: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
            assert_eq!(remaining, version);
            let tables: i64 = connection
                .query_row("select count(*) from sqlite_master where type = 'table'", [], |row| row.get(0))
                .unwrap();
            assert_eq!(tables, 0, "an incompatible database must not receive migration writes");
        }
    }

    async fn fixture() -> Fixture<SqliteStore> {
        let installation = Installation {
            id: TenantId::parse("11111111-1111-4111-8111-111111111111").unwrap(),
            organization_name: "Contract test".into(),
        };
        let now = Timestamp::parse_rfc3339("2026-11-01T00:00:00Z").unwrap();
        let store = SqliteStore::open_in_memory(&installation, now).unwrap();
        Fixture { store, tenant: installation.id, other_tenant: None }
    }

    crate::contract_tests!(fixture());

    #[tokio::test]
    async fn reopening_keeps_the_installation_and_does_not_reseed() {
        let directory = std::env::temp_dir().join(format!("ledger-store-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("ledger.sqlite3");
        let _ = std::fs::remove_file(&path);
        let now = Timestamp::parse_rfc3339("2026-11-01T00:00:00Z").unwrap();
        let first = Installation {
            id: TenantId::parse("22222222-2222-4222-8222-222222222222").unwrap(),
            organization_name: "First".into(),
        };
        let second = Installation {
            id: TenantId::parse("33333333-3333-4333-8333-333333333333").unwrap(),
            organization_name: "Second".into(),
        };
        let store = SqliteStore::open(&path, &first, now).unwrap();
        let seeded = store.current_prices(now).await.unwrap().len();
        drop(store);
        let reopened = SqliteStore::open(&path, &second, now).unwrap();
        assert_eq!(reopened.installation().await.unwrap(), first);
        assert_eq!(reopened.current_prices(now).await.unwrap().len(), seeded);
        drop(reopened);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    fn input_price(prices: &[ModelPrice], model: &str) -> Option<f64> {
        prices.iter().find(|price| price.model.as_str() == model).map(|price| price.input_usd_per_mtok)
    }

    #[tokio::test]
    async fn seeded_prices_distinguish_model_versions_and_effective_dates() {
        let store = fixture().await.store;
        let prices = |day: &str| store.current_prices(Timestamp::parse_rfc3339(day).unwrap());
        let november = prices("2026-11-29T23:59:59Z").await.unwrap();
        assert_eq!(input_price(&november, "gpt-5.6-sol"), Some(4.0));
        assert_eq!(input_price(&november, "gpt-5.6"), None);
        let december = prices("2026-12-18T00:00:00Z").await.unwrap();
        for (model, input) in [
            ("gpt-6.3-astra", 8.0),
            ("gpt-6.2-astra", 8.0),
            ("gpt-6-astra", 10.0),
            ("gpt-6.2-sol", 2.0),
            ("gpt-5.6-sol", 5.0),
            ("gpt-5.6", 5.0),
            ("claude-opus-5-5", 4.0),
            ("gemini-2.5-pro", 0.75),
            ("gemini-4-carbon", 4.0),
        ] {
            assert_eq!(input_price(&december, model), Some(input), "{model}");
        }
        assert_eq!(input_price(&december, "gpt-6.3-astra-private"), None);
        let astra = december.iter().find(|p| p.model.as_str() == "gpt-6.3-astra").unwrap();
        let mut prompt =
            Tokens { input: 170_000, cache_read: 100_000, cache_write: 2_000, output: 1_000, reasoning: None };
        assert_eq!(astra.estimate(&prompt).rounded_micros(), 1_460_000);
        prompt.cache_write += 1;
        assert_eq!(astra.estimate(&prompt).rounded_micros(), 2_900_020);
        let january = prices("2027-01-12T00:00:00Z").await.unwrap();
        assert_eq!(input_price(&january, "gemini-2.5-pro"), Some(1.5));
        for model in ["gemini-4-argon", "gemini-4-carbon"] {
            assert_eq!(january.iter().find(|p| p.model.as_str() == model).unwrap().cache_write_usd_per_mtok, 5.0);
        }
    }

    /// A new database lists Google's Gemini prices, and a dated price only from its start.
    #[tokio::test]
    async fn a_new_database_lists_gemini_prices_in_force() {
        let store = fixture().await.store;
        let today = store.current_prices(Timestamp::parse_rfc3339("2026-11-09T00:00:00Z").unwrap()).await.unwrap();
        assert_eq!(input_price(&today, "gemini-4-argon"), Some(2.0));
        assert_eq!(input_price(&today, "gemini-2.5-pro"), Some(1.25));
        let december = store.current_prices(Timestamp::parse_rfc3339("2026-12-01T00:00:00Z").unwrap()).await.unwrap();
        assert_eq!(input_price(&december, "gemini-4-argon"), Some(4.0));
        assert_eq!(input_price(&december, "gemini-3.8-flash"), Some(0.75));
    }

    /// Upgrading a version 2 database seeds the Gemini prices but keeps a price an operator
    /// already recorded for the same model and start.
    #[tokio::test]
    async fn version_3_seeds_gemini_prices_and_keeps_an_operators_price() {
        let directory = std::env::temp_dir().join(format!("ledger-store-v3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("ledger.sqlite3");
        let installation = Installation {
            id: TenantId::parse("77777777-7777-4777-8777-777777777777").unwrap(),
            organization_name: "Upgrade".into(),
        };
        let now = Timestamp::parse_rfc3339("2026-11-09T00:00:00Z").unwrap();
        let store = SqliteStore::open(&path, &installation, now).unwrap();
        let operator = ModelPrice { input_usd_per_mtok: 9.0, ..gemini_prices().swap_remove(11) };
        assert_eq!(operator.model.as_str(), "gemini-2.5-pro");
        store.save_price(operator).await.unwrap();
        drop(store);
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "delete from model_prices where model like 'gemini-%' and (model <> 'gemini-2.5-pro' or effective_from is not null); \
                     pragma user_version = 2;",
                )
                .unwrap();
        }

        let store = SqliteStore::open(&path, &installation, now).unwrap();
        let prices = store.current_prices(now).await.unwrap();
        assert_eq!(input_price(&prices, "gemini-2.5-pro"), Some(9.0), "the operator's price wins");
        assert_eq!(input_price(&prices, "gemini-3.8-flash"), Some(0.75));
        assert_eq!(prices.iter().filter(|price| price.model.as_str().starts_with("gemini-")).count(), 14);
        let january = store.current_prices(Timestamp::parse_rfc3339("2027-01-01T00:00:00Z").unwrap()).await.unwrap();
        assert_eq!(input_price(&january, "gemini-3.8-flash"), Some(1.5));
        assert_eq!(input_price(&january, "gemini-2.5-pro"), Some(9.0), "later defaults must not end an override");
        drop(store);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn version_4_keeps_operator_prices_at_the_same_or_an_earlier_start() {
        let mut connection = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..3] {
            connection.execute_batch(sql).unwrap();
        }
        for price in seed_prices().into_iter().chain(gemini_prices()) {
            write_price(&connection, &price).map_err(|error| named("seed", error)).unwrap();
        }
        let operator_price = |model: &str, from: Option<Timestamp>| ModelPrice {
            model: ModelName::parse(model).unwrap(),
            effective_from: from,
            input_usd_per_mtok: 9.0,
            source_url: "https://example.com/operator".to_owned(),
            ..seed_prices().remove(0)
        };
        let before = Day::parse("2026-11-28").unwrap().start();
        let after = Day::parse("2027-01-15").unwrap().start();
        let overrides = [
            operator_price("gpt-6.3-astra", None),
            operator_price("gpt-5.6-sol", Some(before)),
            operator_price("gemini-4-carbon", None),
        ];
        for price in &overrides {
            write_price(&connection, price).map_err(|error| named("save", error)).unwrap();
        }
        connection.pragma_update(None, "user_version", 3).unwrap();
        migrate(&mut connection).map_err(|error| named("migrate", error)).unwrap();
        let book = price_book(&connection).map_err(|error| named("read", error)).unwrap();
        for price in &overrides {
            assert_eq!(book.price_at(&price.model, after), Some(price));
        }
        let previous = before.checked_add_millis(-1).unwrap();
        assert_eq!(book.price_at(&overrides[1].model, previous).unwrap().input_usd_per_mtok, 4.0);
        assert_eq!(book.price_at(&ModelName::parse("gpt-6.2-sol").unwrap(), after).unwrap().input_usd_per_mtok, 2.0);
    }

    /// A version 1 database keeps every usage row through the version 2 rebuild, and then
    /// takes any well-formed client source name but not a malformed one.
    #[tokio::test]
    async fn version_2_keeps_version_1_rows_and_widens_the_source_check() {
        let directory = std::env::temp_dir().join(format!("ledger-store-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("ledger.sqlite3");
        let installation = Installation {
            id: TenantId::parse("55555555-5555-4555-8555-555555555555").unwrap(),
            organization_name: "Upgrade".into(),
        };
        let device = "66666666-6666-4666-8666-666666666666";
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(MIGRATIONS[0]).unwrap();
            connection
                .execute(
                    "insert into installation (singleton, id, organization_name, created_at) values (1, ?1, 'Upgrade', 0)",
                    [installation.id.to_string()],
                )
                .unwrap();
            connection
                .execute(
                    "insert into devices (id, tenant_id, name, token_sha256, created_at) values (?1, ?2, 'laptop', zeroblob(32), 0)",
                    [device, &installation.id.to_string()],
                )
                .unwrap();
            connection
                .execute_batch(&format!(
                    "insert into usage_events (device_id, event_id, source, occurred_at, received_at, ingested_at, model, \
                       attribution, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, effort) \
                     values ('{device}', 'e1', 'codex', 1, 1, 1, 'gpt', 'unallocated', 1, 2, 3, 4, 'high'); \
                     insert into usage_daily (day, device_id, source, model, project_id, attribution, events, input_tokens, \
                       output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, events_without_cost, \
                       estimated_cost_attousd, events_without_price) \
                     values ('2026-01-01', '{device}', 'claude_code', 'opus', 'acme', 'workspace_path', 2, 5, 6, 7, 8, 0, 2, \
                       '12345678901234567890123', 0); \
                     insert into usage_time_buckets (device_id, time_basis, bucket_start, source, model, attribution, events, \
                       input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, events_without_cost, \
                       events_without_price) \
                     values ('{device}', 'occurred', 946684800000, 'codex', 'gpt', 'unallocated', 1, 1, 2, 3, 4, 0, 1, 1); \
                     pragma user_version = 1;"
                ))
                .unwrap();
        }
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();

        drop(
            SqliteStore::open(&path, &installation, Timestamp::parse_rfc3339("2026-11-01T00:00:00Z").unwrap()).unwrap(),
        );

        let connection = Connection::open(&path).unwrap();
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
        assert_eq!(version, 4);
        let gemini: i64 = connection
            .query_row("select count(*) from model_prices where model like 'gemini-%'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(gemini, 24, "versions 3 and 4 seed Gemini prices on an upgraded database");
        let kept: (String, String, i64, String) = connection
            .query_row(
                "select e.source || '/' || e.effort, d.project_id || '/' || d.estimated_cost_attousd, \
                   t.cache_write_tokens, t.source from usage_events e, usage_daily d, usage_time_buckets t",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(kept, ("codex/high".into(), "acme/12345678901234567890123".into(), 4, "codex".into()));
        let indexes: i64 = connection
            .query_row(
                "select count(*) from sqlite_schema where type = 'index' and name in \
                   ('usage_events_occurred_at', 'usage_daily_key', 'usage_time_buckets_key')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 3, "the rebuild recreates every index");

        let insert = |source: &str| {
            connection.execute(
                &format!(
                    "insert into usage_events (device_id, event_id, source, occurred_at, received_at, ingested_at, model, \
                       attribution, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens) \
                     values ('{device}', ?1, ?1, 1, 1, 1, 'gemini', 'unallocated', 0, 0, 0, 0)"
                ),
                [source],
            )
        };
        insert("gemini_cli").unwrap();
        for malformed in ["", "Gemini", "gemini-cli", "1client", "a_name_longer_than_thirty_two_chars"] {
            assert!(insert(malformed).is_err(), "{malformed:?} is not a client source name");
        }
        drop(connection);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(unix)]
    mod file_mode {
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};

        use super::*;

        fn installation() -> Installation {
            Installation {
                id: TenantId::parse("44444444-4444-4444-8444-444444444444").unwrap(),
                organization_name: "Private".into(),
            }
        }

        fn now() -> Timestamp {
            Timestamp::parse_rfc3339("2026-11-01T00:00:00Z").unwrap()
        }

        /// A fresh directory per test, removed by the test.
        fn directory(name: &str) -> PathBuf {
            let directory = std::env::temp_dir().join(format!("ledger-store-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).unwrap();
            directory
        }

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        fn set_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        fn refusal(result: StoreResult<SqliteStore>) -> String {
            match result {
                Ok(_) => panic!("a database open to other users was opened"),
                Err(error) => error.to_string(),
            }
        }

        #[tokio::test]
        async fn a_new_database_and_its_sidecars_are_private_to_the_owner() {
            let directory = directory("new");
            let path = directory.join("ledger.sqlite3");
            let store = SqliteStore::open(&path, &installation(), now()).unwrap();
            store
                .save_project(
                    &installation().id,
                    Project {
                        id: ProjectId::parse("acme-web").unwrap(),
                        name: "Web".into(),
                        company: None,
                        repositories: Vec::new(),
                    },
                )
                .await
                .unwrap();
            let [wal, shm] = sidecars(&path);
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&wal), 0o600, "the write-ahead log is as private as the database");
            assert_eq!(mode(&shm), 0o600, "the shared-memory index is as private as the database");
            drop(store);
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[tokio::test]
        async fn an_existing_database_open_to_others_is_refused_until_chmod_600() {
            let directory = directory("lax");
            let path = directory.join("ledger.sqlite3");
            drop(SqliteStore::open(&path, &installation(), now()).unwrap());
            for lax in [0o644, 0o640, 0o604, 0o620] {
                set_mode(&path, lax);
                let error = refusal(SqliteStore::open(&path, &installation(), now()));
                assert!(error.contains("chmod 600"), "{error}");
                assert!(!error.contains(directory.to_str().unwrap()), "the error never names the path");
                assert_eq!(mode(&path), lax, "the file is refused, not changed");
            }
            set_mode(&path, 0o600);
            let reopened = SqliteStore::open(&path, &installation(), now()).unwrap();
            assert_eq!(reopened.installation().await.unwrap(), installation());
            drop(reopened);
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[tokio::test]
        async fn a_sidecar_open_to_others_is_refused() {
            let directory = directory("sidecar");
            let path = directory.join("ledger.sqlite3");
            drop(SqliteStore::open(&path, &installation(), now()).unwrap());
            for sidecar in sidecars(&path) {
                std::fs::write(&sidecar, b"").unwrap();
                set_mode(&sidecar, 0o644);
                let error = refusal(SqliteStore::open(&path, &installation(), now()));
                assert!(error.contains("chmod 600"), "{error}");
                std::fs::remove_file(&sidecar).unwrap();
            }
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[tokio::test]
        async fn a_database_or_sidecar_reached_through_a_symbolic_link_is_refused() {
            let directory = directory("symlink");
            let real = directory.join("real.sqlite3");
            drop(SqliteStore::open(&real, &installation(), now()).unwrap());
            let link = directory.join("ledger.sqlite3");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let error = refusal(SqliteStore::open(&link, &installation(), now()));
            assert!(error.contains("symbolic link"), "{error}");

            let dangling = directory.join("dangling.sqlite3");
            let elsewhere = directory.join("elsewhere.sqlite3");
            std::os::unix::fs::symlink(&elsewhere, &dangling).unwrap();
            let error = refusal(SqliteStore::open(&dangling, &installation(), now()));
            assert!(error.contains("symbolic link"), "{error}");
            assert!(!elsewhere.exists(), "nothing is created at the link's target");

            let [wal, _] = sidecars(&real);
            std::fs::remove_file(&wal).ok();
            std::os::unix::fs::symlink(&elsewhere, &wal).unwrap();
            let error = refusal(SqliteStore::open(&real, &installation(), now()));
            assert!(error.contains("symbolic link"), "{error}");
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[tokio::test]
        async fn a_database_in_a_directory_others_can_write_is_refused() {
            let directory = directory("shared-dir");
            let path = directory.join("ledger.sqlite3");
            for shared in [0o770, 0o757, 0o777] {
                set_mode(&directory, shared);
                let error = refusal(SqliteStore::open(&path, &installation(), now()));
                assert!(error.contains("chmod go-w"), "{error}");
                assert!(!path.exists(), "nothing is created in a shared directory");
            }
            set_mode(&directory, 0o700);
            drop(SqliteStore::open(&path, &installation(), now()).unwrap());
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn a_directory_of_another_user_is_refused() {
            use std::os::unix::fs::MetadataExt;

            let directory = directory("other-owner");
            let canonical = std::fs::canonicalize(&directory).unwrap();
            let user = effective_uid();
            assert_eq!(user, std::fs::metadata(&canonical).unwrap().uid(), "this process created the directory");
            assert_eq!(trusted_directory(&canonical, user), Ok(()));
            // As root, or any user other than the directory's owner, the directory is refused.
            for other in [0, user + 1] {
                if other != user {
                    let error = trusted_directory(&canonical, other).unwrap_err();
                    assert!(error.contains("belongs to another user"), "{error}");
                }
            }
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn a_directory_swapped_for_a_symbolic_link_after_canonicalization_is_refused() {
            let directory = directory("swapped");
            let canonical = std::fs::canonicalize(&directory).unwrap();
            let real = canonical.join("real");
            std::fs::create_dir(&real).unwrap();
            set_mode(&real, 0o700);
            let swapped = canonical.join("ledger");
            std::os::unix::fs::symlink(&real, &swapped).unwrap();
            let error = trusted_directory(&swapped, effective_uid()).unwrap_err();
            assert!(error.contains("symbolic link"), "{error}");
            let error = trusted_directory(&real.join("inner"), effective_uid()).unwrap_err();
            assert!(error.contains("cannot read"), "{error}");
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn the_walk_goes_from_the_root_down_and_stops_at_the_first_untrusted_directory() {
            let directory = directory("top-down");
            let canonical = std::fs::canonicalize(&directory).unwrap();
            let leaf = canonical.join("a").join("b");
            std::fs::create_dir_all(&leaf).unwrap();
            set_mode(&canonical.join("a"), 0o700);
            set_mode(&leaf, 0o700);
            let user = effective_uid();

            let mut order = Vec::new();
            let result = trusted_directory_with(&leaf, user, |path| {
                order.push(path.to_path_buf());
                std::fs::symlink_metadata(path)
            });
            assert_eq!(result, Ok(()));
            let mut expected: Vec<PathBuf> = leaf.ancestors().map(Path::to_path_buf).collect();
            expected.reverse();
            assert_eq!(order, expected, "each directory is read after every directory above it");

            // A shared directory midway: nothing below it is read, so a tree renamed in
            // from there is never trusted.
            let shared = canonical.join("shared");
            std::fs::create_dir(&shared).unwrap();
            set_mode(&shared, 0o777);
            let midway = canonical.join("a");
            let mut below = Vec::new();
            let error = trusted_directory_with(&leaf, user, |path| {
                if path.starts_with(&leaf) {
                    below.push(path.to_path_buf());
                }
                std::fs::symlink_metadata(if path == midway { &shared } else { path })
            })
            .unwrap_err();
            assert!(error.contains("above the database is writable"), "{error}");
            assert!(below.is_empty(), "nothing below the shared directory was read: {below:?}");
            set_mode(&shared, 0o700);
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[tokio::test]
        async fn opening_leaves_other_files_in_the_directory_alone() {
            let directory = directory("neighbours");
            let path = directory.join("ledger.sqlite3");
            let neighbour = directory.join(".ledger.sqlite3.owner-check");
            std::fs::write(&neighbour, b"keep").unwrap();
            set_mode(&directory, 0o770);
            assert!(refusal(SqliteStore::open(&path, &installation(), now())).contains("chmod go-w"));
            set_mode(&directory, 0o700);
            drop(SqliteStore::open(&path, &installation(), now()).unwrap());
            assert_eq!(std::fs::read(&neighbour).unwrap(), b"keep", "an existing file is never removed");
            std::fs::remove_dir_all(&directory).unwrap();
        }

        #[tokio::test]
        async fn a_directory_above_others_can_write_is_refused_unless_sticky() {
            let outer = directory("shared-above");
            let inner = outer.join("ledger");
            std::fs::create_dir(&inner).unwrap();
            set_mode(&inner, 0o700);
            let path = inner.join("ledger.sqlite3");
            set_mode(&outer, 0o777);
            let error = refusal(SqliteStore::open(&path, &installation(), now()));
            assert!(error.contains("above the database"), "{error}");
            set_mode(&outer, 0o1777);
            drop(SqliteStore::open(&path, &installation(), now()).unwrap());
            set_mode(&outer, 0o700);
            std::fs::remove_dir_all(&outer).unwrap();
        }
    }

    #[tokio::test]
    async fn store_errors_never_quote_values() {
        let error = named("ingest", Failure::Sql(rusqlite::Error::InvalidColumnName("secret/path".into())));
        assert!(!error.to_string().contains("secret"));
    }
}
