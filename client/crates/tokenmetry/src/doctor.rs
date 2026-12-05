//! `tokenmetry doctor`: checks that this machine is ready to record usage. Read-only: it
//! never sends synthetic usage, never writes pins and never prints a credential.

use crate::config::{self, Client, Config};
use crate::files;
use crate::project_file::{self, ProjectFile};
use crate::queue::Queue;
use crate::setup::{self, Host};
use crate::sync::{self, Pins};
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check { name, status, detail: detail.into() }
}

pub fn token(path: &Path) -> Check {
    let shown = files::tilde(path);
    match (std::fs::read_to_string(path), files::mode(path)) {
        (Err(error), _) if error.kind() == std::io::ErrorKind::NotFound => {
            check("token", Status::Fail, format!("no token at {shown}; run `tokenmetry login`"))
        }
        (Err(_), _) => check("token", Status::Fail, format!("{shown} cannot be read")),
        (Ok(text), _) if text.trim().is_empty() => {
            check("token", Status::Fail, format!("{shown} is empty; run `tokenmetry login`"))
        }
        (Ok(_), Some(mode)) if mode & 0o077 != 0 => {
            check("token", Status::Fail, format!("{shown} is mode {mode:04o}; run `chmod 600 {shown}`"))
        }
        (Ok(_), _) => check("token", Status::Ok, format!("{shown}, owner-only")),
    }
}

/// Whether a setup target is already in place: setup's own plan, with nothing to change.
pub fn wiring(name: &'static str, planned: anyhow::Result<setup::Change>) -> Check {
    match planned {
        Err(error) => check(name, Status::Fail, error.to_string()),
        Ok(change) if !change.is_needed() => check(name, Status::Ok, files::tilde(&change.path)),
        Ok(change) if change.before.is_none() => {
            check(name, Status::Warn, format!("{} is missing; run `tokenmetry setup`", files::tilde(&change.path)))
        }
        Ok(change) => check(
            name,
            Status::Warn,
            format!("{} does not point at this agent ({}); run `tokenmetry setup`", files::tilde(&change.path), {
                let differs = if change.conflicts.is_empty() { &change.sets } else { &change.conflicts };
                differs.join(", ")
            }),
        ),
    }
}

/// Gemini's wiring, downgraded to a warning when this environment overrides the settings
/// file. Only variable names are shown; their values may hold endpoints or headers.
pub fn gemini(planned: anyhow::Result<setup::Change>, overrides: &[&str]) -> Check {
    let wired = wiring("gemini", planned);
    if overrides.is_empty() || wired.status == Status::Fail {
        return wired;
    }
    check(
        "gemini",
        Status::Warn,
        format!(
            "{}; this environment overrides it: {}; unset them or start Gemini with `tokenmetry exec gemini`",
            wired.detail,
            overrides.join(", ")
        ),
    )
}

/// The queue's state, read without creating it.
pub struct QueueState {
    pub pending: u64,
    pub pins: Pins,
    pub destination: Option<String>,
}

pub fn read_queue(path: &Path) -> anyhow::Result<Option<QueueState>> {
    if !path.exists() {
        return Ok(None);
    }
    let queue = Queue::open(path)?;
    Ok(Some(QueueState {
        pending: queue.stats()?.pending,
        pins: Pins {
            installation: queue.meta(sync::INSTALLATION_META_KEY)?,
            device: queue.meta(sync::DEVICE_META_KEY)?,
        },
        destination: queue.meta(sync::DESTINATION_META_KEY)?,
    }))
}

pub fn queue(config: &Config, state: &anyhow::Result<Option<QueueState>>) -> Vec<Check> {
    let shown = files::tilde(&config.database);
    let state = match state {
        Err(_) => return vec![check("queue", Status::Fail, format!("{shown} cannot be opened"))],
        Ok(None) => {
            return vec![check("queue", Status::Warn, format!("no queue at {shown} yet; the agent has not run"))];
        }
        Ok(Some(state)) => state,
    };
    let pinned = state.pins.installation.as_deref().unwrap_or("no installation pinned yet");
    let mut checks = vec![check("queue", Status::Ok, format!("{shown}: {} pending, {pinned}", state.pending))];
    if let Some(server) = &config.server {
        if let Err(reason) = sync::check_destination(state.destination.as_deref(), &server.url) {
            checks.push(check("destination binding", Status::Fail, reason));
        }
        if let (Some(configured), Some(pinned)) =
            (server.installation_id.as_deref(), state.pins.installation.as_deref())
            && configured != pinned
        {
            checks.push(check(
                "installation pin",
                Status::Fail,
                format!("the config expects installation {configured} but the queue is pinned to {pinned}"),
            ));
        }
    }
    checks
}

pub async fn receiver(client: &reqwest::Client, listen: std::net::SocketAddr) -> Check {
    match client.get(format!("http://{listen}/healthz")).timeout(Duration::from_secs(2)).send().await {
        Ok(response) if crate::receiver::parse_health(&response).is_some() => {
            check("receiver", Status::Ok, format!("listening on {listen}"))
        }
        _ => check(
            "receiver",
            Status::Warn,
            format!("no Tokenmetry receiver confirmed on {listen}; run `tokenmetry run` or `tokenmetry setup`"),
        ),
    }
}

/// Asks the server who it is and compares the answer with the queue's pins, the same rule
/// sync applies, without sending usage or storing anything.
pub async fn server(client: &reqwest::Client, config: &config::ServerConfig, state: Option<&QueueState>) -> Check {
    let (pins, pending, bound) =
        state.map_or((Pins::default(), 0, None), |s| (s.pins.clone(), s.pending, s.destination.as_deref()));
    if sync::check_destination(bound, &config.url).is_err() {
        return check("server", Status::Fail, "not contacted: the queue is bound to another destination");
    }
    let Ok(token) = sync::read_token(&config.token_file) else {
        return check("server", Status::Warn, "not contacted: no usable token");
    };
    match sync::fetch_identity(client, &config.url, &token).await {
        Err(sync::SyncError::Fatal(reason)) => check("server", Status::Fail, reason),
        Err(sync::SyncError::Transient(reason)) => check("server", Status::Warn, reason),
        Ok(identity) => match sync::check_identity(&pins, config.installation_id.as_deref(), pending, &identity) {
            Err(reason) => check("server", Status::Fail, reason),
            Ok(()) => check(
                "server",
                Status::Ok,
                format!("installation {}, device {}", identity.installation_id, identity.device_id),
            ),
        },
    }
}

/// The project file nearest `cwd` and where usage there goes, when a project file is
/// involved. A directory may hold both names; only `.tokenmetry.toml` is read there, so a
/// separate former file naming another project is a warning rather than silently ignored.
pub fn project(projects: &[config::Project], cwd: &Path) -> Option<Check> {
    let (dir, _) = project_file::nearest(&crate::attribution::resolve_path(cwd)?)?;
    let (current, legacy) = (dir.join(project_file::FILE_NAME), dir.join(project_file::LEGACY_FILE_NAME));
    let (shown, shown_legacy) = (files::tilde(&current), files::tilde(&legacy));
    // A configured root can outrank the file, so the outcome comes from attribution itself.
    let usage = match crate::attribution::project_for_dir(projects, cwd) {
        Some(id) => format!("usage here goes to project {id}"),
        None => "usage here stays unallocated".to_string(),
    };
    let unusable = |path: &str| format!("{path} is not a usable project file; {usage}; correct or remove it");
    let removable = project_file::legacy_removable(&dir);
    let (status, detail) = match (project_file::current_in(&dir), project_file::read(&legacy)) {
        (None, None) => return None,
        (Some(ProjectFile::Invalid), _) => (Status::Warn, unusable(&shown)),
        (None, Some(ProjectFile::Invalid)) => (Status::Warn, unusable(&shown_legacy)),
        (None, Some(ProjectFile::Project(id))) => {
            (Status::Ok, format!("{shown_legacy} names project {id} (the file's former name, still read); {usage}"))
        }
        (Some(ProjectFile::Project(id)), Some(ProjectFile::Project(old))) if old != id => {
            let both = format!("{shown} names project {id} and {shown_legacy} names project {old}");
            let fix = if removable { format!("remove {shown_legacy}") } else { "make the two agree".to_string() };
            (Status::Warn, format!("{both}; only the first is read; {usage}; {fix}"))
        }
        (Some(ProjectFile::Project(id)), Some(_)) if removable => {
            let removable = format!("{shown_legacy} is not read and can be removed");
            (Status::Ok, format!("{shown} names project {id}; {removable}; {usage}"))
        }
        (Some(ProjectFile::Project(id)), _) => (Status::Ok, format!("{shown} names project {id}; {usage}")),
    };
    Some(check("project file", status, detail))
}

pub struct Options {
    pub offline: bool,
    /// The directory whose project file is checked; none skips that check.
    pub cwd: Option<std::path::PathBuf>,
}

/// Every check, in the order a person fixes them.
pub async fn run(host: &Host, loaded: anyhow::Result<Config>, options: &Options) -> Vec<Check> {
    let fresh = Config::parse("").expect("the default config is valid");
    let leftovers = crate::migration::leftovers(host, loaded.as_ref().unwrap_or(&fresh));
    let journal = host.home.join(".tokenmetry-migration.json");
    let migration_pending = leftovers.contains(&journal);
    let manual_systemd = match crate::migration::manual_systemd_migration(host, cfg!(target_os = "linux")) {
        Ok(manual) => manual,
        Err(error) => return vec![check("legacy installation", Status::Fail, format!("{error:#}"))],
    };
    let mut checks = vec![if manual_systemd {
        check("legacy installation", Status::Fail, crate::migration::MANUAL_SYSTEMD_MIGRATION)
    } else if leftovers.is_empty() {
        check("legacy installation", Status::Ok, "no migration needed")
    } else {
        let paths = leftovers.iter().map(|path| files::tilde(path)).collect::<Vec<_>>().join(", ");
        check("legacy installation", Status::Fail, format!("old installation found at {paths}; run `tokenmetry setup`"))
    }];
    let old_binaries = crate::migration::binary_candidates(host);
    if !old_binaries.is_empty() {
        let detail = old_binaries.iter().map(|binary| crate::migration::binary_cleanup(binary)).collect::<Vec<_>>();
        checks.push(check("legacy leftovers", Status::Fail, detail.join("\n")));
    }
    let config = match loaded {
        Ok(config) => config,
        Err(error) => {
            let detail = match host.config_path.exists() {
                true => format!("{}: {error}", files::tilde(&host.config_path)),
                false => format!("no config at {}; run `tokenmetry setup`", files::tilde(&host.config_path)),
            };
            checks.push(check("config", Status::Fail, detail));
            return checks;
        }
    };
    let client = match sync::client() {
        Ok(client) => client,
        Err(_) => {
            checks.push(check("http client", Status::Fail, "cannot build an HTTP client"));
            return checks;
        }
    };
    checks.push(check("config", Status::Ok, files::tilde(&host.config_path)));
    checks.push(match &config.server {
        None => check("destination", Status::Warn, "none: usage is only queued locally"),
        Some(server) => check("destination", Status::Ok, config::destination_name(Some(server))),
    });
    if let Some(server) = &config.server {
        if migration_pending {
            checks.push(check("token", Status::Warn, "finish the migration with `tokenmetry setup` before signing in"));
        } else {
            checks.push(token(&server.token_file));
        }
    }
    let state = read_queue(&config.database);
    checks.extend(queue(&config, &state));
    for client in config.clients() {
        checks.push(match client {
            Client::Claude => wiring("claude", host.claude_change(&config)),
            Client::Codex => wiring("codex", host.codex_change(&config)),
            Client::Gemini => {
                let overrides = crate::launch::gemini_env_overrides(config.listen, |name| std::env::var(name).ok());
                gemini(host.gemini_change(&config), &overrides)
            }
            Client::Copilot => wiring("copilot", host.copilot_change(&config)),
            Client::OpenCode => wiring("opencode", host.opencode_change(&config)),
        });
    }
    checks.push(wiring("autostart", host.autostart_change(crate::service::ServiceKind::for_this_os(), &config, false)));
    checks.extend(options.cwd.as_deref().and_then(|cwd| project(&config.projects, cwd)));
    checks.push(receiver(&client, config.listen).await);
    if let (Some(server), false) = (&config.server, options.offline) {
        checks.push(server_check(&client, server, &state).await);
    }
    checks
}

async fn server_check(
    client: &reqwest::Client,
    server: &config::ServerConfig,
    state: &anyhow::Result<Option<QueueState>>,
) -> Check {
    match state {
        Err(_) => check("server", Status::Fail, "not contacted: the queue cannot be read"),
        Ok(state) => self::server(client, server, state.as_ref()).await,
    }
}

pub fn healthy(checks: &[Check]) -> bool {
    checks.iter().all(|check| check.status != Status::Fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_token_must_exist_be_non_empty_and_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device-token");
        assert_eq!(token(&path).status, Status::Fail);
        std::fs::write(&path, "tok-secret\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let wide = token(&path);
        assert!(wide.status == Status::Fail && wide.detail.contains("0644"), "{wide:?}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ok = token(&path);
        assert_eq!(ok.status, Status::Ok);
        assert!(!ok.detail.contains("tok-secret"));
    }

    #[test]
    fn gemini_warns_by_name_when_the_environment_overrides_its_settings() {
        let change = || {
            Ok(setup::Change {
                target: setup::Target::Gemini,
                path: "/home/u/.gemini/settings.json".into(),
                before: Some("{}".into()),
                after: "{}".into(),
                sets: vec![],
                conflicts: vec![],
                mode: 0o600,
            })
        };
        assert_eq!(gemini(change(), &[]).status, Status::Ok);
        let warned = gemini(change(), &["GEMINI_TELEMETRY_OUTFILE"]);
        assert_eq!(warned.status, Status::Warn);
        assert!(warned.detail.contains("GEMINI_TELEMETRY_OUTFILE"), "{warned:?}");
        let failed = gemini(Err(anyhow::anyhow!("unreadable")), &["GEMINI_TELEMETRY_OUTFILE"]);
        assert_eq!(failed.status, Status::Fail);
    }

    #[test]
    fn the_project_file_warns_when_its_former_name_names_another_project() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let (current, legacy) = (repo.join(project_file::FILE_NAME), repo.join(project_file::LEGACY_FILE_NAME));
        let at = || project(&[], &repo.join("src"));
        assert_eq!(at(), None, "no project file, no check");

        std::fs::write(&legacy, "project = \"acme\"\n").unwrap();
        let old_only = at().unwrap();
        assert_eq!(old_only.status, Status::Ok);
        assert!(old_only.detail.contains("project acme") && old_only.detail.contains("former name"), "{old_only:?}");

        std::fs::write(&current, "project = \"acme\"\n").unwrap();
        let same = at().unwrap();
        assert!(same.status == Status::Ok && same.detail.contains("can be removed"), "{same:?}");

        std::fs::write(&current, "project = \"billing\"\n").unwrap();
        let differ = at().unwrap();
        assert_eq!(differ.status, Status::Warn);
        assert!(differ.detail.contains("names project acme; only the first is read"), "{differ:?}");
        assert!(differ.detail.contains("usage here goes to project billing"), "{differ:?}");
        let configured = vec![config::Project { id: "configured".into(), paths: vec![repo.clone()] }];
        let outranked = project(&configured, &repo.join("src")).unwrap();
        assert!(outranked.detail.contains("usage here goes to project configured"), "a tie goes to the config");

        std::fs::write(&current, "project = \"Not Valid\"\n").unwrap();
        let unusable = at().unwrap();
        assert!(unusable.status == Status::Warn && unusable.detail.contains("unallocated"), "{unusable:?}");
        assert!(!unusable.detail.contains("project init"), "no repair that would write elsewhere: {unusable:?}");
        std::fs::remove_file(&current).unwrap();
        std::fs::write(&legacy, "nonsense").unwrap();
        assert_eq!(at().unwrap().status, Status::Warn, "an unusable former file is reported as well");
    }

    #[test]
    fn links_between_the_names_are_never_reported_as_removable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(project_file::LEGACY_FILE_NAME), "project = \"acme\"\n").unwrap();
        std::os::unix::fs::symlink(project_file::LEGACY_FILE_NAME, dir.path().join(project_file::FILE_NAME)).unwrap();
        let linked = project(&[], dir.path()).unwrap();
        assert_eq!(linked.status, Status::Ok);
        assert!(!linked.detail.contains("removed"), "removing the target would break the link: {linked:?}");

        // The current name resolving through a former-name directory link depends on it too.
        let repo = dir.path().join("through");
        std::fs::create_dir_all(repo.join("shared")).unwrap();
        std::fs::write(repo.join("shared/project.toml"), "project = \"acme\"\n").unwrap();
        std::os::unix::fs::symlink("shared", repo.join(project_file::LEGACY_FILE_NAME)).unwrap();
        let through = format!("{}/project.toml", project_file::LEGACY_FILE_NAME);
        std::os::unix::fs::symlink(through, repo.join(project_file::FILE_NAME)).unwrap();
        let resolved = project(&[], &repo).unwrap();
        assert!(resolved.status == Status::Ok && resolved.detail.contains("usage here goes to project acme"));
        assert!(!resolved.detail.contains("removed"), "{resolved:?}");

        // A dangling current name decides over the former file beside it.
        let dangling = dir.path().join("dangling");
        std::fs::create_dir_all(&dangling).unwrap();
        std::fs::write(dangling.join(project_file::LEGACY_FILE_NAME), "project = \"acme\"\n").unwrap();
        std::os::unix::fs::symlink("missing.toml", dangling.join(project_file::FILE_NAME)).unwrap();
        let unusable = project(&[], &dangling).unwrap();
        assert!(unusable.status == Status::Warn && unusable.detail.contains("unallocated"), "{unusable:?}");

        // Differing ids do not prove independence: a linked current name gets no removal advice.
        let linked_elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&linked_elsewhere).unwrap();
        std::fs::write(linked_elsewhere.join(project_file::LEGACY_FILE_NAME), "project = \"old\"\n").unwrap();
        std::fs::write(linked_elsewhere.join("other.toml"), "project = \"new\"\n").unwrap();
        std::os::unix::fs::symlink("other.toml", linked_elsewhere.join(project_file::FILE_NAME)).unwrap();
        let mismatch = project(&[], &linked_elsewhere).unwrap();
        assert_eq!(mismatch.status, Status::Warn);
        assert!(mismatch.detail.contains("make the two agree") && !mismatch.detail.contains("remove"), "{mismatch:?}");
    }
}
