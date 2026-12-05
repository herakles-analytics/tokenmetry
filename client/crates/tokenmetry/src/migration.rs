//! Moves the legacy installation in place. The SQLite database and its sidecars
//! stay together, including the installation and device pins in its meta table.

use crate::config::Config;
use crate::service::ServiceKind;
use crate::setup::{self, Change, Host};
use crate::{config_file, files};
use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

pub(crate) const OLD_BINARY: &str = "usage-agent";
const OLD_DIRECTORY: &str = "ai-usage-ledger";
const OLD_LABEL: &str = "com.github.niklaserik.usage-agent";
const OLD_UNIT: &str = "usage-agent.service";

#[derive(serde::Serialize, serde::Deserialize)]
struct DirectoryMove {
    from: PathBuf,
    to: PathBuf,
    identity: Option<(u64, u64)>,
    done: bool,
}

impl DirectoryMove {
    fn new(parent: &Path) -> Self {
        Self { from: parent.join(OLD_DIRECTORY), to: parent.join("tokenmetry"), identity: None, done: false }
    }

    fn needed(&mut self) -> Result<bool> {
        let Some(source) = metadata(&self.from)? else { return Ok(false) };
        ensure!(
            source.is_dir(),
            "{} must be a regular directory; resolve any symlink before migrating",
            self.from.display()
        );
        let parent = self.from.parent().context("missing migration parent")?;
        ensure!(source.dev() == fs::metadata(parent)?.dev(), "{} is on a different filesystem", self.from.display());
        let access_path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(parent.as_os_str()))?;
        // SAFETY: the C string is live and terminated for the duration of access.
        let writable = unsafe { libc::access(access_path.as_ptr(), libc::W_OK | libc::X_OK) } == 0;
        ensure!(writable, "{} is not writable and searchable", parent.display());
        if let Some(target) = metadata(&self.to)? {
            ensure!(
                target.is_dir() && target.dev() == source.dev() && fs::read_dir(&self.to)?.next().is_none(),
                "cannot move {} to {}: the destination already exists and is not an empty directory",
                self.from.display(),
                self.to.display()
            );
        }
        self.identity = Some((source.dev(), source.ino()));
        Ok(true)
    }

    fn reconcile(&mut self) -> Result<()> {
        let identity = |path: &Path| -> Result<_> {
            Ok(metadata(path)?.filter(Metadata::is_dir).map(|entry| (entry.dev(), entry.ino())))
        };
        let expected = self.identity.context("missing directory identity in the journal")?;
        if metadata(&self.from)?.is_none() && identity(&self.to)? == Some(expected) {
            self.done = true;
            return Ok(());
        }
        ensure!(
            !self.done && identity(&self.from)? == Some(expected),
            "the legacy directory {} differs from the journal",
            self.from.display()
        );
        ensure!(
            self.needed()? && self.identity == Some(expected),
            "the legacy directory {} changed during migration",
            self.from.display()
        );
        Ok(())
    }

    fn apply(&self) -> Result<()> {
        // A directory rename takes every SQLite sidecar with it, and refuses to replace
        // a populated target even if one appeared after preflight.
        durable_rename(&self.from, &self.to)
            .with_context(|| format!("moving {} to {}", self.from.display(), self.to.display()))
    }
}

fn durable_rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)?;
    let source_parent = from.parent().context("missing source parent")?;
    let destination_parent = to.parent().context("missing destination parent")?;
    fs::File::open(source_parent)?.sync_all()?;
    if source_parent != destination_parent {
        fs::File::open(destination_parent)?.sync_all()?;
    }
    Ok(())
}

struct Paths {
    config: DirectoryMove,
    state: DirectoryMove,
    services: [(ServiceKind, PathBuf); 2],
}

impl Paths {
    fn new(host: &Host) -> Result<Self> {
        let xdg = host.xdg_config_home.clone().unwrap_or_else(|| host.home.join(".config"));
        Ok(Self {
            config: DirectoryMove::new(&resolve_path(&xdg)?),
            state: DirectoryMove::new(&resolve_path(&host.home.join(".local/state"))?),
            services: [
                (ServiceKind::Launchd, host.home.join("Library/LaunchAgents").join(format!("{OLD_LABEL}.plist"))),
                (ServiceKind::Systemd, xdg.join("systemd/user").join(OLD_UNIT)),
            ],
        })
    }

    fn plan_new(&self) -> Result<Journal> {
        let mut config = DirectoryMove::new(self.config.from.parent().context("missing config parent")?);
        let mut state = DirectoryMove::new(self.state.from.parent().context("missing state parent")?);
        let move_config = config.needed()?;
        let move_state = state.needed()?;
        ensure!(
            !(move_config && !move_state && metadata(&state.to)?.is_some())
                && !(move_state && !move_config && metadata(&config.to)?.is_some()),
            "legacy and new directories show a partial migration without a journal; restore the original layout before retrying and keep all queue files"
        );
        let backups = self
            .services
            .iter()
            .filter(|(kind, _)| *kind == ServiceKind::Launchd)
            .filter_map(|(_, path)| match metadata(path) {
                Ok(Some(_)) => Some(ServiceBackup::plan(path)),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<Vec<_>>>()?;
        let directories = [(state, move_state), (config, move_config)]
            .into_iter()
            .filter_map(|(directory, needed)| needed.then_some(directory))
            .collect();
        Ok(Journal {
            directories,
            targets: Vec::new(),
            backups,
            prior_service: Vec::new(),
            awaiting_startup: false,
            listen: None,
            client_files: Vec::new(),
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Journal {
    directories: Vec<DirectoryMove>,
    targets: Vec<DataTarget>,
    backups: Vec<ServiceBackup>,
    prior_service: Vec<PriorService>,
    #[serde(default)]
    awaiting_startup: bool,
    #[serde(default)]
    listen: Option<std::net::SocketAddr>,
    #[serde(default)]
    client_files: Vec<ClientFile>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ClientFile {
    path: PathBuf,
    backup: Option<PathBuf>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PriorService {
    path: PathBuf,
    loaded: bool,
    active: bool,
    enabled: Option<bool>,
    #[serde(default)]
    launchd_domain: Option<LaunchdDomain>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ServiceBackup {
    source: PathBuf,
    backup: PathBuf,
    identity: (u64, u64),
    done: bool,
}

impl ServiceBackup {
    fn plan(source: &Path) -> Result<Self> {
        let directory = source.parent().and_then(Path::parent).context("missing service backup directory")?;
        let name = source.file_name().context("missing legacy service name")?;
        let backup = directory.join(format!(".tokenmetry-backup-{}", name.to_string_lossy()));
        ensure!(metadata(&backup)?.is_none(), "{} already exists; move the old backup aside first", backup.display());
        let identity = data_identity(source)?.context("legacy service definition disappeared")?;
        ensure!(
            fs::metadata(directory)?.dev() == identity.0,
            "the legacy service backup would cross filesystems; restore the standard service layout first"
        );
        Ok(Self { source: source.to_path_buf(), backup, identity, done: false })
    }

    fn reconcile(&mut self) -> Result<()> {
        let source = data_identity(&self.source)?;
        let backup = data_identity(&self.backup)?;
        match (source, backup) {
            (None, Some(id)) if id == self.identity => self.done = true,
            (Some(id), None) if !self.done && id == self.identity => {}
            _ => bail!("the legacy service backup differs from the migration journal"),
        }
        Ok(())
    }
}

impl Journal {
    fn directories_moved(&self) -> bool {
        self.directories.iter().all(|directory| directory.done)
    }

    fn read(path: &Path, paths: &Paths) -> Result<Option<Self>> {
        let Some(entry) = metadata(path)? else { return Ok(None) };
        ensure!(
            entry.is_file() && entry.mode() & 0o077 == 0,
            "the migration journal must be an owner-only regular file"
        );
        let mut journal: Self = serde_json::from_slice(&fs::read(path)?).context("the migration journal is invalid")?;
        ensure!(!journal.directories.is_empty() || !journal.backups.is_empty(), "the migration journal is empty");
        let expected = [&paths.state, &paths.config];
        for directory in &mut journal.directories {
            ensure!(
                expected.iter().any(|entry| entry.from == directory.from && entry.to == directory.to),
                "the migration journal names an unexpected directory"
            );
            directory.reconcile()?;
        }
        for backup in &mut journal.backups {
            ensure!(
                paths.services.iter().any(|(kind, path)| *kind == ServiceKind::Launchd && *path == backup.source)
                    && backup.source.parent().and_then(Path::parent) == backup.backup.parent(),
                "the migration journal names an unexpected service backup"
            );
            backup.reconcile()?;
        }
        ensure!(
            journal.directories.iter().all(|directory| !directory.done)
                || journal.backups.iter().all(|backup| backup.done),
            "a directory moved before the old service was backed up"
        );
        journal.validate_targets()?;
        Ok(Some(journal))
    }

    fn save(&self, path: &Path) -> Result<()> {
        files::write_atomic(path, &serde_json::to_vec(self)?, files::SECRET_MODE)?;
        sync_parent(path)
    }

    fn validate_targets(&self) -> Result<()> {
        for directory in self.directories.iter().filter(|directory| directory.done) {
            ensure!(
                metadata(&directory.from)?.is_none(),
                "the old directory {} was recreated; stop the old agent and reconcile the directories before retrying",
                directory.from.display()
            );
        }
        for (index, target) in self.targets.iter().enumerate() {
            let path = if self.awaiting_startup { &target.after } else { target.active_path(&self.directories) };
            let resolved = resolve_path(path)?;
            ensure!(resolved == path, "{} differs from the migration journal", path.display());
            let identity = data_identity(path)?;
            let may_change =
                (index != 0 && self.directories_moved()) || (self.awaiting_startup && target.identity.is_none());
            ensure!(identity == target.identity || may_change, "{} differs from the migration journal", path.display());
            if !self.awaiting_startup
                && target.before != target.after
                && !self.directories.iter().any(|entry| target.before.starts_with(&entry.from))
            {
                ensure!(
                    target.identity.is_none() && data_identity(&target.after)?.is_none(),
                    "{} appeared during migration of an empty queue; follow the rollback at https://tokenmetry.eu/migrate",
                    target.after.display()
                );
            }
        }
        Ok(())
    }
}

pub struct Migration {
    path: PathBuf,
    journal: Option<Journal>,
    services: Vec<OldService>,
    resume: bool,
}

impl Migration {
    pub fn plan(host: &Host, kind: ServiceKind, uid: u32, systemd: bool) -> Result<(Self, Change)> {
        ensure!(!manual_systemd_migration(host, systemd)?, "{MANUAL_SYSTEMD_MIGRATION}");
        let paths = Paths::new(host)?;
        let path = host.home.join(".tokenmetry-migration.json");
        if systemd {
            let change = setup::config(&host.config_path, files::read_optional(&host.config_path)?);
            if change.before.is_some() {
                reject_unrecorded_move(&change.after, [&paths.config, &paths.state], &[])
                    .context(MANUAL_SYSTEMD_MIGRATION)?;
            }
            return Ok((Self { path, journal: None, services: Vec::new(), resume: false }, change));
        }
        let home_legacy = resolve_path(&host.home.join(".config"))?.join(OLD_DIRECTORY);
        ensure!(
            home_legacy == paths.config.from || metadata(&home_legacy)?.is_none(),
            "legacy config at {} disagrees with XDG_CONFIG_HOME (expected {}); use the original config directory",
            home_legacy.display(),
            paths.config.from.display()
        );
        let recover = || {
            format!("follow the rollback at https://tokenmetry.eu/migrate; keep {} and all queue files", path.display())
        };
        let existing = Journal::read(&path, &paths).with_context(recover)?;
        let resume = existing.is_some();
        let mut journal = match existing {
            Some(journal) => journal,
            None => paths.plan_new()?,
        };
        let migrating = !journal.directories.is_empty() || !journal.backups.is_empty();
        let default_path = paths.config.to.join("agent.toml");
        if migrating {
            ensure!(
                resolve_path(&host.config_path)? == default_path,
                "run `tokenmetry setup` with the default config path to move the existing installation"
            );
        }
        let source = if let Some(directory) =
            journal.directories.iter().find(|dir| dir.from == paths.config.from && !dir.done)
        {
            directory.from.join("agent.toml")
        } else {
            host.config_path.clone()
        };
        if migrating && let Some(file) = metadata(&source)? {
            ensure!(file.is_file(), "{} must be a regular file to migrate it", source.display());
        }
        let mut change = setup::config(&host.config_path, files::read_optional(&source)?);
        if journal.awaiting_startup {
            ensure!(
                journal.directories.iter().all(|entry| entry.done) && journal.backups.iter().all(|entry| entry.done),
                "startup was recorded before migration files were moved; {}",
                recover()
            );
            ensure!(change.before.is_some(), "the migrated configuration is missing; {}", recover());
            let config = Config::parse(&change.after)?;
            journal.check_listen(config.listen)?;
            let configured =
                std::iter::once(&config.database).chain(config.server.as_ref().map(|server| &server.token_file));
            let configured = configured.map(|path| resolve_path(path)).collect::<Result<Vec<_>>>()?;
            ensure!(
                configured.iter().eq(journal.targets.iter().map(|target| &target.after)),
                "the migrated config no longer matches the journal; {}",
                recover()
            );
            return Ok((Self { path, journal: Some(journal), services: Vec::new(), resume }, change));
        }
        if !resume && change.before.is_some() {
            reject_unrecorded_move(&change.after, [&paths.config, &paths.state], &journal.directories)?;
        }
        if migrating {
            let legacy_config = paths.config.from.join("agent.toml");
            let service_config = if resume { &legacy_config } else { &source };
            if !resume {
                for backup in &journal.backups {
                    let manager = paths.services.iter().find(|(_, path)| *path == backup.source).unwrap().0;
                    let definition = fs::read_to_string(&backup.source)?;
                    let [_, _, config, _] =
                        crate::service::legacy_command(manager, &definition).with_context(|| {
                            format!("{} has no supported legacy --config command", backup.source.display())
                        })?;
                    let configured = crate::config::expand_home(Path::new(&config));
                    ensure!(
                        configured.is_absolute() && entry_path(&configured)? == legacy_config,
                        "{} uses --config {}; expected {} for this HOME/XDG layout",
                        backup.source.display(),
                        config,
                        legacy_config.display()
                    );
                }
            }
            ensure!(
                change.before.is_some() && (resume || entry_path(service_config)? == legacy_config),
                "the legacy configuration {} is missing; restore it first and keep all queue files",
                legacy_config.display()
            );
            let old = Config::parse(&change.after)?;
            if resume {
                journal.check_listen(old.listen)?;
            } else {
                journal.listen = Some(old.listen);
            }
            let queue = paths.state.from.join("queue.sqlite");
            if !resume && change.after.parse::<toml::Table>()?.contains_key("database") {
                ensure!(
                    entry_path(&old.database)? == queue,
                    "legacy database {} disagrees with the default {}; restore the original layout first",
                    old.database.display(),
                    queue.display()
                );
            }
            let mut mappings: Vec<_> = journal.directories.iter().collect();
            if !mappings.iter().any(|entry| entry.from == paths.state.from) {
                mappings.push(&paths.state);
            }
            check_client_paths(host, &old, &mappings)?;
            let edited = config_file::rewrite_paths(&change.after, |raw| map_path(raw, &mappings))?;
            let new = Config::parse(&edited)?;
            let mut targets = vec![DataTarget::plan(&old.database, &new.database, &mappings)?];
            ensure!(
                targets[0].before == queue,
                "legacy database {} disagrees with the default {}; restore the original layout first",
                old.database.display(),
                queue.display()
            );
            if let (Some(old), Some(new)) = (&old.server, &new.server) {
                let token = DataTarget::plan(&old.token_file, &new.token_file, &mappings)?;
                ensure!(
                    token.before.parent() == Some(paths.config.from.as_path())
                        && token.before.file_name() != legacy_config.file_name()
                        && token.after.parent() == Some(paths.config.to.as_path()),
                    "legacy token file {} must be separate from agent.toml and in the legacy config directory",
                    old.token_file.display(),
                );
                targets.push(token);
            }
            for path in queue_paths(targets[0].active_path(&journal.directories))? {
                data_identity(&path)?;
            }
            if resume {
                ensure!(
                    targets.len() == journal.targets.len()
                        && targets.iter().zip(&journal.targets).enumerate().all(|(index, (now, recorded))| {
                            now.before == recorded.before
                                && now.after == recorded.after
                                && (now.identity == recorded.identity || (index != 0 && journal.directories_moved()))
                        }),
                    "the configured database or token differs from the journal; {}",
                    recover()
                );
            } else {
                journal.targets = targets;
            }
            if edited != change.after {
                change.sets.push("migrated paths".into());
                change.after = edited;
            }
        }
        let mut services = Vec::new();
        if migrating {
            for (manager, service_path) in paths.services {
                if manager != ServiceKind::Launchd {
                    continue;
                }
                let exists = metadata(&service_path)?.is_some();
                if manager == kind || exists || journal.backups.iter().any(|entry| entry.source == service_path) {
                    let job = launchd_job(uid, OLD_LABEL, Instant::now() + MANAGER_TIMEOUT)?;
                    let state = job.state();
                    let saved = journal
                        .backups
                        .iter()
                        .find(|entry| entry.source == service_path)
                        .map(|entry| fs::read_to_string(if entry.done { &entry.backup } else { &entry.source }))
                        .transpose()?;
                    let command = saved.as_deref()
                        .map(|definition| {
                            ensure!(
                                manager != ServiceKind::Launchd
                                    || state.loaded
                                    || resume
                                    || !definition.contains("EnvironmentVariables"),
                                "cannot read the effective environment of the unloaded legacy LaunchAgent; restore the standard definition"
                            );
                            crate::service::legacy_command(manager, definition)
                                .context("cannot read the saved legacy service command")
                        })
                        .transpose()?;
                    if let Some(definition) = &job.definition
                        && let Some(expected) = &command
                    {
                        verify_loaded_command(definition, expected)?;
                    }
                    if !resume {
                        ensure!(
                            !state.loaded || exists,
                            "the loaded legacy service {} has no definition; restore its original service file before migrating",
                            service_path.display()
                        );
                        journal.prior_service.push(PriorService {
                            path: service_path.clone(),
                            loaded: state.loaded,
                            active: !state.stopped,
                            enabled: None,
                            launchd_domain: if state.loaded {
                                Some(job.domain)
                            } else {
                                saved
                                    .as_deref()
                                    .is_some_and(crate::service::is_background_launchd)
                                    .then_some(LaunchdDomain::User)
                            },
                        });
                    }
                    services.push(OldService { path: service_path, exists, state, command });
                }
            }
            ensure!(
                !journal.backups.is_empty(),
                "the legacy service has no authoritative definition; restore its original service file before migrating"
            );
        }
        Ok((Self { path, journal: migrating.then_some(journal), services, resume }, change))
    }

    pub fn steps(&self) -> Vec<String> {
        let Some(journal) = &self.journal else { return Vec::new() };
        std::iter::once(format!("record migration progress in {}", files::tilde(&self.path)))
            .chain(self.services.iter().filter(|service| service.state.loaded || service.exists).map(|service| {
                format!("stop the old service and take its definition out of autoload {}", files::tilde(&service.path))
            }))
            .chain(
                journal
                    .directories
                    .iter()
                    .filter(|dir| !dir.done)
                    .map(|dir| format!("move {} to {}", files::tilde(&dir.from), files::tilde(&dir.to))),
            )
            .collect()
    }

    pub fn apply(&mut self, uid: u32, checkpoint: impl Fn(&str)) -> Result<()> {
        let Some(journal) = &mut self.journal else { return Ok(()) };
        if self.resume
            && journal.directories.iter().all(|directory| directory.done)
            && journal.backups.iter().all(|backup| backup.done)
        {
            // A login may have loaded the new plist after setup wrote it.
            // With no further moves, an open queue belongs to the new layout.
            return Ok(());
        }
        if !self.resume {
            journal.save(&self.path)?;
            checkpoint("journal");
        }
        for service in &self.services {
            service.stop(uid)?;
        }
        checkpoint("stop");
        if let Some(database) = journal.targets.first() {
            ensure_queue_closed(database.active_path(&journal.directories))?;
        }
        for index in 0..journal.backups.len() {
            let backup = &mut journal.backups[index];
            backup.reconcile()?;
            if !backup.done {
                ensure!(
                    metadata(&backup.backup)?.is_none(),
                    "the service backup destination appeared during migration"
                );
                durable_rename(&backup.source, &backup.backup)
                    .context("moving the old service definition out of autoload")?;
                checkpoint("service backup");
                backup.done = true;
                journal.save(&self.path)?;
            }
        }
        // Check again after taking service definitions out of autoload.
        for service in &self.services {
            service.stop(uid)?;
        }
        for index in 0..journal.directories.len() {
            journal.validate_targets().context("follow the rollback at https://tokenmetry.eu/migrate")?;
            journal.directories[index].reconcile().context(
                "the migration journal and service backups were retained; resolve the error and rerun setup, or follow the rollback at https://tokenmetry.eu/migrate",
            )?;
            if let Some(database) = journal.targets.first() {
                ensure_queue_closed(database.active_path(&journal.directories))?;
            }
            let directory = &mut journal.directories[index];
            if !directory.done {
                directory.apply().context(
                    "the migration journal and service backups were retained; resolve the error and rerun setup",
                )?;
                checkpoint(if index == 0 { "first rename" } else { "second rename" });
                directory.done = true;
                journal.save(&self.path)?;
            }
        }
        journal.validate_targets().context("follow the rollback at https://tokenmetry.eu/migrate")?;
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        if self.journal.is_some() {
            fs::remove_file(&self.path).context("clearing the completed migration journal")?;
            sync_parent(&self.path)?;
        }
        Ok(())
    }

    pub fn awaiting_startup(&self) -> bool {
        self.journal.as_ref().is_some_and(|journal| journal.awaiting_startup)
    }

    pub fn was_background_launchd(&self) -> bool {
        self.journal.as_ref().is_some_and(|journal| {
            journal.prior_service.iter().any(|service| service.launchd_domain == Some(LaunchdDomain::User))
        })
    }

    pub fn record_startup_pending(&mut self) -> Result<()> {
        if let Some(journal) = &mut self.journal {
            journal.awaiting_startup = true;
            journal.save(&self.path)?;
        }
        Ok(())
    }

    pub fn record_client_file(&mut self, change: &Change, backup: Option<&Path>) -> Result<()> {
        let Some(journal) = &mut self.journal else { return Ok(()) };
        let path = resolve_path(&change.path)?;
        if !journal.client_files.iter().any(|entry| entry.path == path) {
            if let Some(backup) = backup {
                fs::File::open(backup)?.sync_all()?;
                sync_parent(backup)?;
            }
            journal.client_files.push(ClientFile { path, backup: backup.map(Path::to_path_buf) });
            journal.save(&self.path)?;
        }
        Ok(())
    }
}

impl Journal {
    fn check_listen(&self, listen: std::net::SocketAddr) -> Result<()> {
        ensure!(
            self.listen == Some(listen),
            "listen differs from the migration journal; restore the recorded listen and finish setup or follow the rollback at https://tokenmetry.eu/migrate"
        );
        Ok(())
    }
}

pub fn check_listen_edit(before: std::net::SocketAddr, after: std::net::SocketAddr) -> Result<()> {
    if before != after
        && let Some(home) = std::env::var_os("HOME")
    {
        ensure!(
            metadata(&PathBuf::from(home).join(".tokenmetry-migration.json"))?.is_none(),
            "finish or roll back the pending migration before changing listen"
        );
    }
    Ok(())
}

fn sync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().context("missing migration journal parent")?;
    fs::File::open(parent)?.sync_all().context("persisting migration journal metadata")
}

struct OldService {
    path: PathBuf,
    exists: bool,
    state: ServiceState,
    command: Option<[String; 4]>,
}

impl OldService {
    fn stop(&self, uid: u32) -> Result<()> {
        let job = launchd_job(uid, OLD_LABEL, Instant::now() + MANAGER_TIMEOUT)?;
        let current = job.state();
        if current.stopped && self.state.pid.is_none_or(|pid| !process_exists(pid)) {
            return Ok(());
        }
        if let Some(definition) = &job.definition {
            let expected = self.command.as_ref().context("the loaded legacy service has no authoritative command")?;
            verify_loaded_command(definition, expected)?;
            stop_launchd(&format!("{}/{OLD_LABEL}", job.domain.target(uid)))
                .with_context(|| format!("stopping the old service from {}", self.path.display()))?;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = service_state_until(ServiceKind::Launchd, uid, true, deadline)?;
            if state.stopped && [self.state.pid, current.pid].into_iter().flatten().all(|pid| !process_exists(pid)) {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "the old service has not exited");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

struct ServiceState {
    loaded: bool,
    stopped: bool,
    pid: Option<i32>,
}

const MANAGER_TIMEOUT: Duration = Duration::from_secs(5);

fn manager_output(program: &str, args: &[&str]) -> Result<Output> {
    manager_output_until(program, args, Instant::now() + MANAGER_TIMEOUT)
}

fn manager_output_until(program: &str, args: &[&str], deadline: Instant) -> Result<Output> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let failure = || format!("{program} {} timed out; check the user service manager and rerun setup", args.join(" "));
    ensure!(Instant::now() < deadline, "{}", failure());
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let result = (|| {
        let out = child.stdout.take().context("missing manager output")?;
        let err = child.stderr.take().context("missing manager error output")?;
        for fd in [out.as_raw_fd(), err.as_raw_fd()] {
            // SAFETY: the descriptors are owned by the live pipe handles.
            ensure!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == 0,
                "cannot make the manager output pipe nonblocking"
            );
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let drain = |pipe: &mut dyn Read, bytes: &mut Vec<u8>| -> Result<()> {
            const MAX_OUTPUT: usize = 1024 * 1024;
            match pipe.take((MAX_OUTPUT + 1 - bytes.len()) as u64).read_to_end(bytes) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
            ensure!(bytes.len() <= MAX_OUTPUT, "{program} returned too much output");
            Ok(())
        };
        let (mut out, mut err) = (out, err);
        loop {
            ensure!(Instant::now() < deadline, "{}", failure());
            drain(&mut out, &mut stdout)?;
            drain(&mut err, &mut stderr)?;
            if let Some(status) = child.try_wait()? {
                drain(&mut out, &mut stdout)?;
                drain(&mut err, &mut stderr)?;
                return Ok(Output { status, stdout, stderr });
            }
            std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())));
        }
    })();
    if result.is_err() {
        // SAFETY: the negative ID names only the private group created for this invocation.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
    }
    result
}

pub fn run_manager(program: &str, args: &[&str]) -> Result<()> {
    let output = manager_output(program, args)?;
    ensure!(output.status.success(), "`{program} {}` failed ({})", args.join(" "), output.status);
    Ok(())
}

fn check_environment_entry(name: &str, value: &str, service_local: bool) -> Result<()> {
    if service_local {
        let remedy = if name == "CODEX_HOME" {
            "set `codex_home` in agent.toml, then remove CODEX_HOME from the service definition"
        } else {
            "restore the standard paths and remove the service override"
        };
        ensure!(
            !matches!(name, "HOME" | "CODEX_HOME") && !name.starts_with("XDG_"),
            "the legacy service overrides {name}; {remedy} before migrating"
        );
        return Ok(());
    }
    if matches!(name, "HOME" | "XDG_CONFIG_HOME" | "XDG_STATE_HOME" | "CODEX_HOME") {
        ensure!(
            std::env::var_os(name).as_deref() == Some(std::ffi::OsStr::new(value)),
            "the legacy service overrides {name}; use the same environment as setup before migrating"
        );
    }
    Ok(())
}

fn check_launchd_environment(text: &str) -> Result<()> {
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if matches!(line, "environment = {" | "default environment = {" | "inherited environment = {") {
            loop {
                let entry = lines.next().context("cannot read the legacy launchd environment")?;
                if entry == "}" {
                    break;
                }
                let (name, value) = entry.split_once(" => ").context("cannot read the legacy launchd environment")?;
                check_environment_entry(name, value, line == "environment = {")?;
            }
        } else if ["environment =", "default environment =", "inherited environment ="]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            bail!("cannot read the legacy launchd environment");
        }
    }
    Ok(())
}

fn verify_loaded_command(text: &str, expected: &[String; 4]) -> Result<()> {
    check_launchd_environment(text)?;
    let program = text.lines().find_map(|line| line.trim().strip_prefix("program = "));
    let mut arguments = text.lines().map(str::trim).skip_while(|line| *line != "arguments = {").skip(1);
    ensure!(
        program == Some(expected[0].as_str())
            && arguments.by_ref().take(4).eq(expected.iter().map(String::as_str))
            && arguments.next() == Some("}"),
        "the effective legacy service command is unavailable or differs from its saved definition (expected {} --config {} run); restore the matching service before continuing",
        expected[0],
        expected[2]
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchdDomain {
    Gui,
    User,
}

impl LaunchdDomain {
    pub fn target(self, uid: u32) -> String {
        match self {
            Self::Gui => format!("gui/{uid}"),
            Self::User => format!("user/{uid}"),
        }
    }

    fn probe(self, uid: u32, label: &str, deadline: Instant) -> Result<Option<LaunchdJob>> {
        let target = format!("{}/{label}", self.target(uid));
        let output = manager_output_until("launchctl", &["print", &target], deadline)?;
        let definition = if output.status.success() {
            Some(String::from_utf8(output.stdout)?)
        } else {
            let error = String::from_utf8_lossy(&output.stderr);
            match output.status.code() {
                Some(113) if error.contains("Could not find service") => None,
                Some(112) if matches!(self, Self::Gui) && error.contains("Could not find domain for user gui:") => {
                    return Ok(None);
                }
                _ => bail!("launchctl could not determine the state of {target} ({})", output.status),
            }
        };
        Ok(Some(LaunchdJob { domain: self, definition }))
    }
}

struct LaunchdJob {
    domain: LaunchdDomain,
    definition: Option<String>,
}

impl LaunchdJob {
    fn state(&self) -> ServiceState {
        let loaded = self.definition.is_some();
        let pid = self
            .definition
            .as_deref()
            .and_then(|text| text.lines().filter_map(|line| line.trim().strip_prefix("pid = ")).find_map(positive_pid));
        ServiceState { loaded, stopped: !loaded, pid }
    }
}

fn launchd_job(uid: u32, label: &str, deadline: Instant) -> Result<LaunchdJob> {
    let gui = LaunchdDomain::Gui.probe(uid, label, deadline)?;
    let user = LaunchdDomain::User.probe(uid, label, deadline)?.context("missing launchd user domain")?;
    if user.definition.is_some() {
        ensure!(gui.as_ref().is_none_or(|job| job.definition.is_none()), "{label} is loaded in both launchd domains");
        return Ok(user);
    }
    Ok(gui.unwrap_or(user))
}

fn service_state(kind: ServiceKind, uid: u32, old: bool) -> Result<ServiceState> {
    service_state_until(kind, uid, old, Instant::now() + MANAGER_TIMEOUT)
}

fn service_state_until(kind: ServiceKind, uid: u32, old: bool, deadline: Instant) -> Result<ServiceState> {
    match kind {
        ServiceKind::Launchd => {
            let label = if old { OLD_LABEL } else { crate::service::LABEL };
            Ok(launchd_job(uid, label, deadline)?.state())
        }
        ServiceKind::Systemd => {
            let unit = if old { OLD_UNIT } else { crate::service::SYSTEMD_UNIT };
            let output = manager_output_until(
                "systemctl",
                &["--user", "show", "--property=LoadState,ActiveState,MainPID", unit],
                deadline,
            )?;
            ensure!(
                output.status.success(),
                "systemctl could not determine the state of {unit} ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let state = String::from_utf8(output.stdout)?;
            let active = state
                .lines()
                .find_map(|line| line.strip_prefix("ActiveState="))
                .context("missing systemd ActiveState")?;
            let loaded =
                state.lines().find_map(|line| line.strip_prefix("LoadState=")).context("missing systemd LoadState")?;
            let pid =
                state.lines().find_map(|line| line.strip_prefix("MainPID=")).context("missing systemd MainPID")?;
            let pid = pid.parse::<i32>().ok().filter(|&pid| pid >= 0).context("invalid systemd MainPID")?;
            ensure!(
                matches!(loaded, "loaded" | "not-found" | "masked" | "error" | "bad-setting" | "merged" | "stub")
                    && matches!(
                        active,
                        "active"
                            | "inactive"
                            | "failed"
                            | "activating"
                            | "deactivating"
                            | "reloading"
                            | "maintenance"
                            | "refreshing"
                    ),
                "unrecognized systemd unit state"
            );
            Ok(ServiceState {
                loaded: loaded != "not-found" || active != "inactive" || pid != 0,
                stopped: matches!(active, "inactive" | "failed") && pid == 0,
                pid: (pid > 0).then_some(pid),
            })
        }
    }
}

fn positive_pid(raw: &str) -> Option<i32> {
    raw.parse::<i32>().ok().filter(|pid| *pid > 0)
}

fn process_exists(pid: i32) -> bool {
    // SAFETY: a positive pid and signal 0 query existence without sending a signal.
    (unsafe { libc::kill(pid, 0) }) == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

pub fn new_service_pid(kind: ServiceKind, uid: u32) -> Option<i32> {
    new_service_pid_until(kind, uid, Instant::now() + MANAGER_TIMEOUT)
}

pub fn new_launchd_service(uid: u32) -> Result<(LaunchdDomain, bool)> {
    let job = launchd_job(uid, crate::service::LABEL, Instant::now() + MANAGER_TIMEOUT)?;
    Ok((job.domain, job.definition.is_some()))
}

pub fn new_service_pid_until(kind: ServiceKind, uid: u32, deadline: Instant) -> Option<i32> {
    service_state_until(kind, uid, false, deadline).ok()?.pid.filter(|pid| process_exists(*pid))
}

/// Resolve the existing prefix even when the file or a directory has already
/// been renamed. This also handles the /tmp -> /private/tmp alias on macOS.
fn resolve_path(path: &Path) -> Result<PathBuf> {
    resolve_path_with_links(path, 40)
}

fn resolve_path_with_links(path: &Path, remaining_links: u8) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().context("missing path parent")?;
            if metadata(path)?.is_some_and(|entry| entry.is_symlink()) {
                ensure!(remaining_links > 0, "too many symlinks in {}", path.display());
                return resolve_path_with_links(&parent.join(fs::read_link(path)?), remaining_links - 1);
            }
            let name = path.file_name().context("missing path component")?;
            Ok(resolve_path_with_links(parent, remaining_links)?.join(name))
        }
        Err(error) => Err(error).with_context(|| format!("resolving {}", path.display())),
    }
}

/// Identify the entry through a canonical parent without following a symlink at the entry itself.
fn entry_path(path: &Path) -> Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(resolve_path(parent)?.join(name)),
        _ => resolve_path(path),
    }
}

fn inside(path: &Path, directory: &DirectoryMove) -> Result<Option<PathBuf>> {
    ensure!(path.is_absolute(), "{} must be absolute before migrating", path.display());
    for ancestor in path.ancestors() {
        let entry = entry_path(ancestor)?;
        if entry == directory.from || entry == directory.to {
            let suffix = path.strip_prefix(ancestor)?;
            ensure!(
                !suffix.components().any(|part| matches!(part, std::path::Component::ParentDir)),
                "resolve parent components in {} before migrating",
                path.display()
            );
            let mut active = if directory.done { directory.to.clone() } else { directory.from.clone() };
            for part in suffix {
                active.push(part);
                ensure!(
                    !metadata(&active)?.is_some_and(|entry| entry.is_symlink()),
                    "{} is a symlink in a legacy directory; replace it with a regular entry before migrating",
                    active.display()
                );
            }
            ensure!(
                resolve_path(&active)? == active,
                "{} resolves outside its migration directory; move it into the standard layout first",
                path.display()
            );
            return Ok(Some(suffix.to_path_buf()));
        }
    }
    let resolved = resolve_path(path)?;
    ensure!(
        !resolved.starts_with(&directory.from) && !resolved.starts_with(&directory.to),
        "{} reaches a migration directory through a symlink; use the standard path before migrating",
        path.display()
    );
    Ok(None)
}

fn check_client_paths(host: &Host, config: &Config, directories: &[&DirectoryMove]) -> Result<()> {
    for path in
        [host.claude_path(), host.codex_path(config), host.gemini_path(), host.copilot_path(), host.opencode_path()]
    {
        for directory in directories {
            ensure!(
                inside(&path, directory)
                    .with_context(|| format!(
                        "point the client settings at a path outside the legacy directories before migrating: {}",
                        path.display()
                    ))?
                    .is_none(),
                "point the client settings at a path outside the legacy directories before migrating: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn reject_unrecorded_move(text: &str, standard: [&DirectoryMove; 2], planned: &[DirectoryMove]) -> Result<()> {
    config_file::rewrite_paths(text, |raw| {
        let path = crate::config::expand_home(Path::new(raw));
        if path.is_absolute() {
            for directory in standard {
                if directory.to.is_dir() && !planned.iter().any(|entry| entry.from == directory.from) {
                    for ancestor in path.ancestors() {
                        ensure!(
                            entry_path(ancestor)? != directory.from,
                            "found an old path with a moved directory and no migration journal; restore the original layout before retrying and keep all queue files"
                        );
                    }
                }
            }
        }
        Ok(None)
    })?;
    Ok(())
}

fn map_path(raw: &str, moves: &[&DirectoryMove]) -> Result<Option<String>> {
    let expanded = crate::config::expand_home(Path::new(raw));
    for directory in moves {
        if let Some(rest) = inside(&expanded, directory)? {
            let path = directory.to.join(rest);
            if path == expanded {
                return Ok(None);
            }
            let home = resolve_path(&crate::config::expand_home(Path::new("~")))?;
            if raw.starts_with("~/")
                && let Ok(relative) = path.strip_prefix(home)
            {
                let relative = relative.to_str().context("the migrated config path is not UTF-8")?;
                return Ok(Some(format!("~/{relative}")));
            }
            return Ok(Some(path.to_str().context("the migrated config path is not UTF-8")?.to_owned()));
        }
    }
    Ok(None)
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct DataTarget {
    before: PathBuf,
    after: PathBuf,
    identity: Option<(u64, u64)>,
}

fn data_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    metadata(path)?
        .map(|entry| {
            ensure!(entry.is_file(), "{} must be a regular file before migrating", path.display());
            Ok((entry.dev(), entry.ino()))
        })
        .transpose()
}

impl DataTarget {
    fn plan(before: &Path, after: &Path, moves: &[&DirectoryMove]) -> Result<Self> {
        for directory in moves {
            if let Some(rest) = inside(before, directory)? {
                let target =
                    Self { before: directory.from.join(&rest), after: directory.to.join(&rest), identity: None };
                ensure!(
                    resolve_path(after)? == target.after,
                    "the planned data target differs from the original directory layout"
                );
                let identity = data_identity(if directory.done { &target.after } else { &target.before })?;
                return Ok(Self { identity, ..target });
            }
        }
        let before = resolve_path(before)?;
        let after = resolve_path(after)?;
        ensure!(before == after, "a configured data path could not be mapped safely");
        let identity = data_identity(&before)?;
        Ok(Self { before, after, identity })
    }

    fn active_path<'a>(&'a self, moves: &[DirectoryMove]) -> &'a Path {
        if moves.iter().any(|directory| directory.done && self.before.starts_with(&directory.from)) {
            &self.after
        } else {
            &self.before
        }
    }
}

fn queue_paths(queue: &Path) -> Result<[PathBuf; 3]> {
    Ok([
        queue.to_path_buf(),
        queue
            .with_file_name(format!("{}-wal", queue.file_name().context("missing queue file name")?.to_string_lossy())),
        queue
            .with_file_name(format!("{}-shm", queue.file_name().context("missing queue file name")?.to_string_lossy())),
    ])
}

fn ensure_queue_closed(queue: &Path) -> Result<()> {
    let paths = queue_paths(queue)?;
    let files = paths
        .iter()
        .filter_map(|path| match data_identity(path) {
            Ok(Some(id)) => Some(Ok((path, id))),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<Vec<_>>>()?;
    if files.is_empty() {
        return Ok(());
    }
    ensure!(!queue_is_open(&files)?, "another process holds a queue file open; stop it and rerun setup");
    Ok(())
}

#[cfg(target_os = "macos")]
fn queue_is_open(files: &[(&PathBuf, (u64, u64))]) -> Result<bool> {
    let output = Command::new("/usr/sbin/lsof")
        .args(["-w", "-t", "--"])
        .args(files.iter().map(|(path, _)| path))
        .output()
        .context("checking open queue files with lsof")?;
    if output.status.success() {
        return Ok(true);
    }
    ensure!(
        output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty(),
        "could not determine whether another process holds the queue open"
    );
    Ok(false)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn queue_is_open(_files: &[(&PathBuf, (u64, u64))]) -> Result<bool> {
    bail!("automatic migration cannot check open queue files on this platform")
}

#[cfg(target_os = "linux")]
fn queue_is_open(files: &[(&PathBuf, (u64, u64))]) -> Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    // Linux x86_64 and aarch64 use this command from asm-generic/fcntl.h.
    const F_SETSIG: libc::c_int = 10;
    for (path, identity) in files {
        let file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("checking queue file {}", path.display()))?;
        let entry = file.metadata()?;
        ensure!(entry.is_file() && *identity == (entry.dev(), entry.ino()), "a queue file changed during setup");
        let fd = file.as_raw_fd();
        // SAFETY: fd is owned by file. Use SIGURG (ignored by default) if an opener
        // races the lease probe. Closing file releases the lease immediately.
        if unsafe { libc::fcntl(fd, F_SETSIG, libc::SIGURG) } == -1 {
            return Err(std::io::Error::last_os_error()).context("setting the queue lease notification");
        }
        // SAFETY: fd remains open. A write lease requires that no other file
        // description has the inode open, even when /proc/PID/fd is inaccessible.
        if unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) } == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(true);
            }
            return Err(error).with_context(|| format!("cannot verify that {} is closed", path.display()));
        }
    }
    Ok(false)
}

fn stop_launchd(target: &str) -> Result<()> {
    let output = manager_output("launchctl", &["bootout", target])?;
    // A job that is already unloaded is stopped. Other failures, including a
    // disconnected GUI domain or denied permission, prevent any directory moves.
    let absent = output.status.code() == Some(libc::ESRCH)
        && String::from_utf8_lossy(&output.stderr).trim() == "Boot-out failed: 3: No such process";
    ensure!(output.status.success() || absent, "`launchctl bootout {target}` failed ({})", output.status);
    Ok(())
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("checking {}", path.display())),
    }
}

/// Serializes setup processes for this home while they plan and apply the migration.
/// No files are created for the lock, so dry runs and fresh installs leave no lock file.
pub fn lock(home: &Path) -> Result<fs::File> {
    let directory = fs::File::open(home).context("opening HOME for setup")?;
    use std::os::fd::AsRawFd;
    // SAFETY: the live directory descriptor belongs to this process and unlocks on close.
    if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error()).context("locking HOME for setup");
    }
    Ok(directory)
}

pub fn binary_candidates(host: &Host) -> Vec<PathBuf> {
    let mut candidates = vec![host.exe.with_file_name(OLD_BINARY), host.home.join(".local/bin").join(OLD_BINARY)];
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(OLD_BINARY)));
    }
    candidates.retain(|path| fs::symlink_metadata(path).is_ok_and(|entry| entry.is_file() || entry.is_symlink()));
    candidates.extend(binary_link_targets(host, &candidates));
    let executable = fs::canonicalize(&host.exe).ok();
    // Canonicalizing each link or target protects every hop in the new executable’s chain.
    candidates
        .retain(|entry| fs::canonicalize(entry).ok().zip(executable.as_ref()).is_none_or(|(path, exe)| path != *exe));
    candidates.sort();
    candidates.dedup();
    candidates
}

pub fn binary_cleanup(binary: &Path) -> String {
    let detail = match binary.to_str() {
        Some(path) if binary.file_name().and_then(|name| name.to_str()) == Some(OLD_BINARY) => {
            format!("after verifying the new service, remove it by hand: rm -- {}", crate::launch::shell_quote(path))
        }
        _ => "verify this legacy link target before removing it by hand".into(),
    };
    format!("old binary left at {}; {detail}", files::tilde(binary))
}

fn binary_link_targets(host: &Host, candidates: &[PathBuf]) -> Vec<PathBuf> {
    let resolved_home = fs::canonicalize(&host.home).ok();
    candidates
        .iter()
        .filter_map(|path| {
            let target = path.with_file_name(fs::read_link(path).ok()?);
            let target = fs::canonicalize(&target).unwrap_or(target);
            Some(match resolved_home.as_deref().and_then(|home| target.strip_prefix(home).ok()) {
                Some(relative) => host.home.join(relative),
                None => target,
            })
        })
        .collect()
}

pub const MANUAL_SYSTEMD_MIGRATION: &str =
    "legacy systemd installation found; follow the manual steps at https://tokenmetry.eu/migrate";

pub fn manual_systemd_migration(host: &Host, systemd: bool) -> Result<bool> {
    ensure!(
        !systemd || metadata(&host.home.join(".tokenmetry-migration.json"))?.is_none(),
        "existing Linux migration journal found; follow the recovery steps at https://tokenmetry.eu/migrate"
    );
    let default_config = host.home.join(".config");
    let config = host.xdg_config_home.as_deref().unwrap_or(&default_config);
    for root in [config, &default_config] {
        if metadata(&root.join("systemd/user").join(OLD_UNIT))?.is_some() {
            return Ok(true);
        }
    }
    if !systemd {
        return Ok(false);
    }
    for path in [
        config.join(OLD_DIRECTORY),
        default_config.join(OLD_DIRECTORY),
        host.home.join(".local/state").join(OLD_DIRECTORY),
    ] {
        if metadata(&path)?.is_some() {
            return Ok(true);
        }
    }
    let status = service_state(ServiceKind::Systemd, 0, true).context(
        "legacy systemd unit state is unknown; restore access to the user service manager before rerunning setup",
    )?;
    Ok(status.loaded)
}

pub fn leftovers(host: &Host, config: &Config) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let journal = host.home.join(".tokenmetry-migration.json");
    if metadata(&journal).is_ok_and(|entry| entry.is_some()) {
        found.push(journal);
    }
    if let Ok(paths) = Paths::new(host) {
        found.extend(
            [paths.config.from, paths.state.from]
                .into_iter()
                .chain(paths.services.into_iter().map(|(_, path)| path))
                .filter(|path| fs::symlink_metadata(path).is_ok()),
        );
    }
    found.extend(client_leftovers(host, config));
    found
}

pub fn client_leftovers(host: &Host, config: &Config) -> impl Iterator<Item = PathBuf> {
    let path = host.claude_path();
    let legacy = config.uses(crate::config::Client::Claude)
        && fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|settings| settings["otelHeadersHelper"].as_str().is_some_and(setup::is_legacy_helper));
    legacy.then_some(path).into_iter()
}

#[cfg(test)]
mod manager_tests {
    use super::*;

    #[test]
    fn manager_deadline_kills_and_reaps_a_slow_command() {
        let start = Instant::now();
        let error =
            manager_output_until("/bin/sh", &["-c", "/bin/sleep 16"], start + Duration::from_millis(100)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
