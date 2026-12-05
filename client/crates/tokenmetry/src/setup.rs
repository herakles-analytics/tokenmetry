//! `tokenmetry setup`: points the chosen clients (Claude Code, Codex, Gemini CLI and,
//! when chosen, GitHub Copilot in VS Code and OpenCode) at the local receiver and installs
//! autostart. Planning is pure: each file's new contents are computed from
//! its current contents, so a repeated setup changes nothing, `--dry-run` shows exactly
//! what would be written, and a setting someone else chose is reported as a conflict
//! instead of being overwritten silently.

use crate::files;
use crate::launch;
use crate::service::{self, ServiceKind, ServiceSpec};
use anyhow::{Context, Result, bail, ensure};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Config,
    Claude,
    Codex,
    Gemini,
    Copilot,
    OpenCode,
    Autostart,
}

impl Target {
    pub fn name(self) -> &'static str {
        match self {
            Target::Config => "config",
            Target::Claude => "claude",
            Target::Codex => "codex",
            Target::Gemini => "gemini",
            Target::Copilot => "copilot",
            Target::OpenCode => "opencode",
            Target::Autostart => "autostart",
        }
    }
}

/// One file setup wants to be in a given state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub target: Target,
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: String,
    /// What this change sets, for the report; never values that could hold secrets.
    pub sets: Vec<String>,
    /// Settings that were set to something else; replaced only with `--yes`.
    pub conflicts: Vec<String>,
    /// Mode for a newly created file; an existing file keeps its own.
    pub mode: u32,
}

impl Change {
    pub fn is_needed(&self) -> bool {
        self.before.as_deref() != Some(self.after.as_str())
    }

    pub fn action(&self) -> &'static str {
        match (&self.before, self.is_needed()) {
            (_, false) => "unchanged",
            (None, true) => "create",
            (Some(_), true) => "update",
        }
    }
}

/// Where Claude Code keeps user settings: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_settings_path(home: &Path, claude_config_dir: Option<PathBuf>) -> PathBuf {
    claude_config_dir.unwrap_or_else(|| home.join(".claude")).join("settings.json")
}

pub fn autostart_path(kind: ServiceKind, home: &Path, xdg_config_home: Option<PathBuf>) -> PathBuf {
    match kind {
        ServiceKind::Launchd => home.join("Library/LaunchAgents").join(format!("{}.plist", service::LABEL)),
        ServiceKind::Systemd => {
            xdg_config_home.unwrap_or_else(|| home.join(".config")).join("systemd/user").join(service::SYSTEMD_UNIT)
        }
    }
}

/// A headers helper this agent wrote, possibly from another install location.
fn is_our_helper(command: &str) -> bool {
    let basename = |exe: &str| {
        Path::new(exe)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| matches!(name, "tokenmetry" | crate::migration::OLD_BINARY))
    };
    if let Some((exe, args)) = quoted_word(command) {
        if !Path::new(&exe).is_absolute() || !basename(&exe) {
            return false;
        }
        if args == " 'otel-headers'" {
            return true;
        }
        return args
            .strip_prefix(" '--config' ")
            .and_then(quoted_word)
            .is_some_and(|(path, rest)| Path::new(&path).is_absolute() && rest == " 'otel-headers'");
    }
    matches!(command, "usage-agent otel-headers" | "tokenmetry otel-headers")
}

pub(crate) fn is_legacy_helper(command: &str) -> bool {
    is_our_helper(command)
        && quoted_word(command).map_or_else(
            || command == "usage-agent otel-headers",
            |(exe, _)| Path::new(&exe).file_name().and_then(|name| name.to_str()) == Some(crate::migration::OLD_BINARY),
        )
}

/// Reads the exact single-quote syntax emitted by shell_quote, including escaped apostrophes.
fn quoted_word(input: &str) -> Option<(String, &str)> {
    let mut rest = input.strip_prefix('\'')?;
    let mut word = String::new();
    loop {
        let (part, tail) = rest.split_once('\'')?;
        word.push_str(part);
        match tail.strip_prefix("\\''") {
            Some(next) => {
                word.push('\'');
                rest = next;
            }
            None => return Some((word, tail)),
        }
    }
}
/// Merges the telemetry environment and headers helper into Claude Code's user settings.
/// Every other setting is kept. The file is rewritten only when a value changes.
pub fn claude(path: &Path, before: Option<String>, listen: SocketAddr, helper: &str) -> Result<Change> {
    let mut settings = match before.as_deref() {
        None => serde_json::Map::new(),
        Some(text) if text.trim().is_empty() => serde_json::Map::new(),
        // The parser's message quotes the file, which may hold credentials; report only the path.
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => bail!("{} is not a JSON object; fix it or pass --no-claude", files::tilde(path)),
        },
    };
    let original = serde_json::Value::Object(settings.clone());
    let wanted = launch::claude_settings(listen, helper);
    let mut sets = Vec::new();
    let mut conflicts = Vec::new();

    let env = settings.entry("env").or_insert_with(|| serde_json::json!({}));
    let Some(env) = env.as_object_mut() else {
        bail!("\"env\" in {} is not an object; fix it or pass --no-claude", files::tilde(path));
    };
    for (key, value) in wanted["env"].as_object().into_iter().flatten() {
        match env.get(key) {
            Some(current) if current == value => {}
            Some(_) => conflicts.push(format!("env.{key}")),
            None => {}
        }
        sets.push(format!("env.{key}"));
        env.insert(key.clone(), value.clone());
    }
    match settings.get("otelHeadersHelper").and_then(serde_json::Value::as_str) {
        Some(current) if current == helper || is_our_helper(current) => {}
        Some(_) => conflicts.push("otelHeadersHelper".into()),
        None if settings.contains_key("otelHeadersHelper") => conflicts.push("otelHeadersHelper".into()),
        None => {}
    }
    sets.push("otelHeadersHelper".into());
    settings.insert("otelHeadersHelper".into(), wanted["otelHeadersHelper"].clone());

    let updated = serde_json::Value::Object(settings);
    let after = match &before {
        Some(text) if updated == original => text.clone(),
        _ => format!("{}\n", serde_json::to_string_pretty(&updated)?),
    };
    Ok(Change {
        target: Target::Claude,
        path: path.to_path_buf(),
        before,
        after,
        sets,
        conflicts,
        mode: files::SECRET_MODE,
    })
}

/// Sets `[otel].exporter` in Codex's `config.toml`, keeping every other line and comment.
pub fn codex(path: &Path, before: Option<String>, listen: SocketAddr) -> Result<Change> {
    let unusable = || anyhow::anyhow!("{} is not valid TOML; fix it or pass --no-codex", files::tilde(path));
    let text = before.clone().unwrap_or_default();
    let mut doc = text.parse::<DocumentMut>().map_err(|_| unusable())?;
    let snippet = launch::codex_config(listen);
    let wanted_doc = snippet.parse::<DocumentMut>().context("rendering the Codex exporter")?;
    let wanted = wanted_doc["otel"]["exporter"].clone();
    let wanted_value: toml::Table = toml::from_str(&snippet).context("rendering the Codex exporter")?;
    let current: toml::Table = toml::from_str(&text).map_err(|_| unusable())?;
    let current_exporter = current.get("otel").and_then(|otel| otel.get("exporter"));
    let wanted_exporter = &wanted_value["otel"]["exporter"];

    let conflicts = match current_exporter {
        Some(exporter) if exporter != wanted_exporter => vec!["otel.exporter".to_string()],
        _ => Vec::new(),
    };
    let after = if current_exporter == Some(wanted_exporter) {
        text.clone()
    } else {
        let otel = doc.entry("otel").or_insert_with(toml_edit::table);
        let Some(otel) = otel.as_table_like_mut() else {
            bail!("otel in {} is not a table; fix it or pass --no-codex", files::tilde(path));
        };
        match otel.get_mut("exporter") {
            Some(slot) => *slot = wanted,
            None => {
                otel.insert("exporter", wanted);
            }
        }
        doc.to_string()
    };
    Ok(Change {
        target: Target::Codex,
        path: path.to_path_buf(),
        before,
        after,
        sets: vec!["otel.exporter".into()],
        conflicts,
        mode: files::SECRET_MODE,
    })
}

/// Merges the telemetry block into Gemini CLI's user settings. Other keys, in `telemetry`
/// and around it, are kept. Gemini reads its settings as JSON with comments; this rewrite
/// would drop them, so a file with comments is refused rather than stripped.
pub fn gemini(path: &Path, before: Option<String>, listen: SocketAddr) -> Result<Change> {
    let mut settings = match before.as_deref() {
        None => serde_json::Map::new(),
        Some(text) if text.trim().is_empty() => serde_json::Map::new(),
        // The parser's message quotes the file, which may hold credentials; report only the path.
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => bail!(
                "{} is not a plain JSON object (setup cannot keep comments); fix it or pass --no-gemini",
                files::tilde(path)
            ),
        },
    };
    let original = serde_json::Value::Object(settings.clone());
    let telemetry = settings.entry("telemetry").or_insert_with(|| serde_json::json!({}));
    let Some(telemetry) = telemetry.as_object_mut() else {
        bail!("\"telemetry\" in {} is not an object; fix it or pass --no-gemini", files::tilde(path));
    };
    let mut sets = Vec::new();
    let mut conflicts = Vec::new();
    for (key, value) in launch::gemini_telemetry(listen).as_object().into_iter().flatten() {
        if telemetry.get(key).is_some_and(|current| current != value) {
            conflicts.push(format!("telemetry.{key}"));
        }
        sets.push(format!("telemetry.{key}"));
        telemetry.insert(key.clone(), value.clone());
    }
    // An output file turns Gemini's OTLP export off.
    if telemetry.remove("outfile").is_some() {
        conflicts.push("telemetry.outfile".into());
    }

    let updated = serde_json::Value::Object(settings);
    let after = match &before {
        Some(text) if updated == original => text.clone(),
        _ => format!("{}\n", serde_json::to_string_pretty(&updated)?),
    };
    Ok(Change {
        target: Target::Gemini,
        path: path.to_path_buf(),
        before,
        after,
        sets,
        conflicts,
        mode: files::SECRET_MODE,
    })
}

/// VS Code's user settings, where Copilot Chat's telemetry settings live. They apply to the
/// whole editor: VS Code does not let a workspace override them.
pub fn vscode_settings_path(home: &Path, xdg_config_home: Option<PathBuf>, macos: bool) -> PathBuf {
    match macos {
        true => home.join("Library/Application Support/Code/User/settings.json"),
        false => xdg_config_home.unwrap_or_else(|| home.join(".config")).join("Code/User/settings.json"),
    }
}

/// Copilot Chat's OpenTelemetry settings: traces, logs and metrics to the agent as
/// OTLP/HTTP JSON, without prompts, responses or the user's identity.
pub fn copilot_settings(listen: SocketAddr) -> serde_json::Value {
    serde_json::json!({
        "github.copilot.chat.otel.enabled": true,
        "github.copilot.chat.otel.exporterType": "otlp-http",
        "github.copilot.chat.otel.protocol": "http/json",
        "github.copilot.chat.otel.otlpEndpoint": format!("http://{listen}"),
        "github.copilot.chat.otel.captureContent": false,
        "github.copilot.chat.otel.captureIdentity": false,
    })
}

/// Merges Copilot Chat's telemetry settings into VS Code's user settings, keeping every other
/// setting. VS Code reads its settings as JSON with comments; this rewrite would drop them, so
/// a file with comments or trailing commas is refused rather than stripped.
pub fn copilot(path: &Path, before: Option<String>, listen: SocketAddr) -> Result<Change> {
    let mut settings = match before.as_deref() {
        None => serde_json::Map::new(),
        Some(text) if text.trim().is_empty() => serde_json::Map::new(),
        // The parser's message quotes the file, which may hold credentials; report only the path.
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => bail!(
                "{} is not a plain JSON object (setup cannot keep comments); add the github.copilot.chat.otel settings by hand (see the README) or leave copilot out of clients",
                files::tilde(path)
            ),
        },
    };
    let original = serde_json::Value::Object(settings.clone());
    let mut sets = Vec::new();
    let mut conflicts = Vec::new();
    for (key, value) in copilot_settings(listen).as_object().into_iter().flatten() {
        if settings.get(key).is_some_and(|current| current != value) {
            conflicts.push(key.clone());
        }
        sets.push(key.clone());
        settings.insert(key.clone(), value.clone());
    }
    // An output file replaces the OTLP export with a file exporter.
    let outfile = "github.copilot.chat.otel.outfile";
    if settings.remove(outfile).is_some() {
        conflicts.push(outfile.into());
    }

    let updated = serde_json::Value::Object(settings);
    let after = match &before {
        Some(text) if updated == original => text.clone(),
        _ => format!("{}\n", serde_json::to_string_pretty(&updated)?),
    };
    Ok(Change {
        target: Target::Copilot,
        path: path.to_path_buf(),
        before,
        after,
        sets,
        conflicts,
        mode: files::SECRET_MODE,
    })
}

/// OpenCode's service settings. The TUI and `opencode run` talk to one shared background
/// service, started with the `env` from this file, so the exporter is set there rather than
/// in a shell profile. The file also holds the service's password: setup keeps it, never
/// shows it and keeps the file private.
pub fn opencode_service_path(home: &Path, xdg_config_home: Option<PathBuf>) -> PathBuf {
    xdg_config_home.unwrap_or_else(|| home.join(".config")).join("opencode/service.json")
}

/// The variable that turns on OpenCode's OTLP export (traces and logs, OTLP/HTTP JSON).
pub const OPENCODE_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

/// Sets `env.OTEL_EXPORTER_OTLP_ENDPOINT` in OpenCode's service settings, keeping every
/// other setting. The running service reads it only when it starts, so the report tells the
/// user to run `opencode service restart`.
pub fn opencode(path: &Path, before: Option<String>, listen: SocketAddr) -> Result<Change> {
    let refuse = |what: &str| {
        anyhow::anyhow!(
            "{} {what}; set env.{OPENCODE_ENDPOINT} by hand (see the README) or leave opencode out of clients",
            files::tilde(path)
        )
    };
    let mut settings = match before.as_deref() {
        None => serde_json::Map::new(),
        Some(text) if text.trim().is_empty() => serde_json::Map::new(),
        // The parser's message quotes the file, which holds the service password; report only the path.
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => return Err(refuse("is not a plain JSON object")),
        },
    };
    let original = serde_json::Value::Object(settings.clone());
    let env = settings.entry("env").or_insert_with(|| serde_json::json!({}));
    let Some(env) = env.as_object_mut() else {
        return Err(refuse("has an \"env\" that is not an object"));
    };
    let endpoint = serde_json::Value::String(format!("http://{listen}"));
    let key = format!("env.{OPENCODE_ENDPOINT}");
    let conflicts = match env.insert(OPENCODE_ENDPOINT.into(), endpoint.clone()) {
        Some(current) if current != endpoint => vec![key.clone()],
        _ => Vec::new(),
    };

    let updated = serde_json::Value::Object(settings);
    let after = match &before {
        Some(text) if updated == original => text.clone(),
        _ => format!("{}\n", serde_json::to_string_pretty(&updated)?),
    };
    Ok(Change {
        target: Target::OpenCode,
        path: path.to_path_buf(),
        before,
        after,
        sets: vec![key],
        conflicts,
        mode: files::SECRET_MODE,
    })
}

fn autostart(kind: ServiceKind, path: &Path, before: Option<String>, after: String) -> Change {
    Change {
        target: Target::Autostart,
        path: path.to_path_buf(),
        before,
        after,
        sets: vec![match kind {
            ServiceKind::Launchd => "launchd agent".into(),
            ServiceKind::Systemd => "systemd user unit".into(),
        }],
        conflicts: Vec::new(),
        mode: files::DEFAULT_MODE,
    }
}

pub fn config(path: &Path, before: Option<String>) -> Change {
    let after = before.clone().unwrap_or_else(|| crate::config::initial_text(path));
    let sets = match before {
        None => vec!["destination cloud".into()],
        Some(_) => Vec::new(),
    };
    Change {
        target: Target::Config,
        path: path.to_path_buf(),
        before,
        after,
        sets,
        conflicts: Vec::new(),
        mode: files::DEFAULT_MODE,
    }
}

/// The config change with `clients` set to the comma-separated `raw`, keeping comments.
pub fn choose_clients(mut change: Change, raw: &str) -> Result<Change> {
    let edited = crate::config_file::set(&change.after, &change.path, crate::config_file::Key::Clients, raw)?;
    if edited != change.after {
        let chosen = crate::config_file::clients_text(&crate::config_file::parse_clients(raw)?);
        change.sets.push(format!("clients {}", if chosen.is_empty() { "(none)" } else { chosen.as_str() }));
        change.after = edited;
    }
    Ok(change)
}

/// The machine setup and doctor look at, read from the environment once so the planners
/// stay pure and tests can point them at a temporary home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub home: PathBuf,
    pub config_path: PathBuf,
    pub exe: PathBuf,
    pub claude_config_dir: Option<PathBuf>,
    pub gemini_cli_home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

impl Host {
    pub fn from_env(config_path: PathBuf) -> Result<Host> {
        Ok(Host {
            home: env_path("HOME").context("HOME is not set")?,
            config_path: std::path::absolute(config_path).context("resolving the config path")?,
            exe: std::env::current_exe().context("locating the tokenmetry binary")?,
            claude_config_dir: env_path("CLAUDE_CONFIG_DIR"),
            gemini_cli_home: env_path("GEMINI_CLI_HOME"),
            xdg_config_home: env_path("XDG_CONFIG_HOME"),
        })
    }

    /// The headers helper Claude Code runs: this binary and this config, by absolute path,
    /// so it finds the same config whatever directory Claude Code starts in.
    fn helper(&self, exe: &Path) -> String {
        [exe, Path::new("--config"), &self.config_path, Path::new("otel-headers")]
            .iter()
            .map(|part| launch::shell_quote(&part.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Plans with the path this binary was started by. When that path is a link and the file
    /// already names the binary it resolves to (a `~/.local/bin` link to `~/.cargo/bin`, say),
    /// the file already points at this agent and is left as it is.
    fn plan_for_exe(&self, plan: impl Fn(&Path) -> Result<Change>) -> Result<Change> {
        let started = plan(&self.exe)?;
        match std::fs::canonicalize(&self.exe) {
            Ok(resolved) if started.is_needed() && resolved != self.exe => {
                let kept = plan(&resolved)?;
                Ok(if kept.is_needed() { started } else { kept })
            }
            _ => Ok(started),
        }
    }

    /// launchd has no journal, so the agent's output goes here.
    pub fn log_path(&self) -> PathBuf {
        self.home.join("Library/Logs/tokenmetry.log")
    }

    pub fn claude_path(&self) -> PathBuf {
        claude_settings_path(&self.home, self.claude_config_dir.clone())
    }

    pub fn codex_path(&self, config: &crate::config::Config) -> PathBuf {
        config.codex_home_dir().unwrap_or_else(|| self.home.join(".codex")).join("config.toml")
    }

    /// Gemini CLI keeps user settings in `$GEMINI_CLI_HOME/.gemini`, else `~/.gemini`.
    pub fn gemini_path(&self) -> PathBuf {
        self.gemini_cli_home.as_deref().unwrap_or(&self.home).join(".gemini/settings.json")
    }

    pub fn copilot_path(&self) -> PathBuf {
        vscode_settings_path(&self.home, self.xdg_config_home.clone(), cfg!(target_os = "macos"))
    }

    pub fn opencode_path(&self) -> PathBuf {
        opencode_service_path(&self.home, self.xdg_config_home.clone())
    }

    pub fn autostart_path(&self, kind: ServiceKind) -> PathBuf {
        autostart_path(kind, &self.home, self.xdg_config_home.clone())
    }

    pub fn claude_change(&self, config: &crate::config::Config) -> Result<Change> {
        let path = self.claude_path();
        let before = files::read_optional(&path)?;
        self.plan_for_exe(|exe| claude(&path, before.clone(), config.listen, &self.helper(exe)))
    }

    pub fn codex_change(&self, config: &crate::config::Config) -> Result<Change> {
        let path = self.codex_path(config);
        codex(&path, files::read_optional(&path)?, config.listen)
    }

    pub fn gemini_change(&self, config: &crate::config::Config) -> Result<Change> {
        let path = self.gemini_path();
        gemini(&path, files::read_optional(&path)?, config.listen)
    }

    pub fn copilot_change(&self, config: &crate::config::Config) -> Result<Change> {
        let path = self.copilot_path();
        copilot(&path, files::read_optional(&path)?, config.listen)
    }

    pub fn opencode_change(&self, config: &crate::config::Config) -> Result<Change> {
        let path = self.opencode_path();
        opencode(&path, files::read_optional(&path)?, config.listen)
    }

    pub fn autostart_change(
        &self,
        kind: ServiceKind,
        config: &crate::config::Config,
        background: bool,
    ) -> Result<Change> {
        service::require_absolute_data_paths(config)?;
        let path = self.autostart_path(kind);
        let log = self.log_path();
        let before = files::read_optional(&path)?;
        let background = kind == ServiceKind::Launchd
            && (background || before.as_deref().is_some_and(service::is_background_launchd));
        self.plan_for_exe(|exe| {
            let spec = ServiceSpec { exe, config: &self.config_path, log: &log };
            let definition =
                if background { service::render_background_launchd(&spec)? } else { service::render(kind, &spec)? };
            Ok(autostart(kind, &path, before.clone(), definition))
        })
    }
}

/// What applying a change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub change: Change,
    pub backup: Option<PathBuf>,
}

/// Writes the needed changes, backing up each file it replaces. Nothing is written when an
/// unconfirmed conflict remains, so a refused setup leaves every file as it was.
pub fn apply(changes: Vec<Change>, allow_conflicts: bool, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<Applied>> {
    apply_recording(changes, allow_conflicts, now, |_, _| Ok(()))
}

pub fn apply_recording(
    changes: Vec<Change>,
    allow_conflicts: bool,
    now: chrono::DateTime<chrono::Utc>,
    mut record: impl FnMut(&Change, Option<&Path>) -> Result<()>,
) -> Result<Vec<Applied>> {
    let conflicts: Vec<String> = changes
        .iter()
        .flat_map(|change| change.conflicts.iter().map(move |key| format!("{} in {}", key, files::tilde(&change.path))))
        .collect();
    if !conflicts.is_empty() && !allow_conflicts {
        bail!(
            "setup would replace settings set to something else: {}; pass --yes to replace them",
            conflicts.join(", ")
        );
    }
    changes
        .into_iter()
        .map(|change| {
            ensure!(
                files::read_optional(&change.path)? == change.before,
                "{} changed after setup planned its update; rerun setup",
                change.path.display()
            );
            let backup = match (&change.before, change.is_needed()) {
                (_, false) => None,
                (Some(_), true) => {
                    let backup = files::backup(&std::fs::canonicalize(&change.path)?, now)?
                        .context("the original settings disappeared before setup could back them up")?;
                    record(&change, Some(&backup))?;
                    files::rewrite(&change.path, &change.after, change.mode)?;
                    Some(backup)
                }
                (None, true) => {
                    ensure!(
                        !change.path.is_symlink(),
                        "{} is a dangling symlink; resolve it and rerun setup",
                        change.path.display()
                    );
                    record(&change, None)?;
                    files::write_atomic(&change.path, change.after.as_bytes(), change.mode)?;
                    None
                }
            };
            Ok(Applied { change, backup })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTEN: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4318);
    const HELPER: &str = "'/bin/tokenmetry' 'otel-headers'";

    #[test]
    fn claude_settings_are_merged_and_a_second_run_changes_nothing() {
        let before = r#"{"model":"opus","env":{"ANTHROPIC_API_KEY":"keep"}}"#;
        let change = claude(Path::new("/h/.claude/settings.json"), Some(before.into()), LISTEN, HELPER).unwrap();
        assert_eq!((change.action(), change.conflicts.len()), ("update", 0));
        let merged: serde_json::Value = serde_json::from_str(&change.after).unwrap();
        assert_eq!(
            (merged["model"].as_str(), merged["env"]["ANTHROPIC_API_KEY"].as_str()),
            (Some("opus"), Some("keep"))
        );
        assert_eq!(merged["otelHeadersHelper"], HELPER);
        let again = claude(&change.path, Some(change.after.clone()), LISTEN, HELPER).unwrap();
        assert_eq!(again.action(), "unchanged");
        let moved = claude(&change.path, Some(change.after), LISTEN, "'/opt/tokenmetry' 'otel-headers'").unwrap();
        assert!(moved.conflicts.is_empty(), "our own helper from another location is replaced quietly");
    }

    #[test]
    fn foreign_claude_telemetry_settings_are_conflicts() {
        let before = r#"{"env":{"OTEL_LOGS_EXPORTER":"console"},"otelHeadersHelper":"/bin/other"}"#;
        let change = claude(Path::new("/s.json"), Some(before.into()), LISTEN, HELPER).unwrap();
        assert_eq!(change.conflicts, ["env.OTEL_LOGS_EXPORTER", "otelHeadersHelper"]);
        let error =
            claude(Path::new("/s.json"), Some("{\"env\": [\"sk-secret\"]}".into()), LISTEN, HELPER).unwrap_err();
        assert!(!format!("{error:#}").contains("sk-secret"));
        let error = claude(Path::new("/s.json"), Some("{sk-secret".into()), LISTEN, HELPER).unwrap_err();
        assert!(!format!("{error:#}").contains("sk-secret"), "{error:#}");
    }

    #[test]
    fn only_a_generated_headers_command_is_replaced_without_confirmation() {
        assert!(is_our_helper("usage-agent otel-headers"));
        let exe = launch::shell_quote("/opt/Niklas's tools/usage-agent");
        let config = launch::shell_quote("/home/work/.config/tokenmetry/agent.toml");
        assert!(is_our_helper(&format!("{exe} '--config' {config} 'otel-headers'")));
        for command in [
            "/opt/tokenmetry-observability/wrapper otel-headers",
            "'/bin/tokenmetry' 'otel-headers' && /bin/other",
            "'/bin/tokenmetry' '--config' '$HOME/config.toml' 'otel-headers'",
        ] {
            let before = serde_json::json!({ "otelHeadersHelper": command }).to_string();
            let change = claude(Path::new("/settings.json"), Some(before), LISTEN, HELPER).unwrap();
            assert_eq!(change.conflicts, ["otelHeadersHelper"], "{command}");
        }
    }

    #[test]
    fn apply_refuses_to_replace_a_file_that_appeared_after_planning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let change = codex(&path, None, LISTEN).unwrap();
        std::fs::write(&path, "model = 'keep-me'\n").unwrap();
        assert!(apply(vec![change], true, chrono::Utc::now()).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "model = 'keep-me'\n");
    }

    #[test]
    fn codex_keeps_comments_and_reports_another_exporter() {
        let before = "# mine\nmodel = \"gpt\"\n\n[otel]\nenvironment = \"dev\"\n";
        let change = codex(Path::new("/c/config.toml"), Some(before.into()), LISTEN).unwrap();
        assert!(change.after.starts_with("# mine\nmodel = \"gpt\"") && change.conflicts.is_empty(), "{}", change.after);
        let parsed: toml::Table = toml::from_str(&change.after).unwrap();
        assert_eq!(parsed["otel"]["environment"].as_str(), Some("dev"));
        assert_eq!(parsed["otel"]["exporter"]["otlp-http"]["endpoint"].as_str(), Some("http://127.0.0.1:4318/v1/logs"));
        assert_eq!(codex(&change.path, Some(change.after.clone()), LISTEN).unwrap().action(), "unchanged");
        let other = "[otel]\nexporter = \"none\"\n";
        assert_eq!(codex(&change.path, Some(other.into()), LISTEN).unwrap().conflicts, ["otel.exporter"]);
        assert_eq!(codex(&change.path, None, LISTEN).unwrap().action(), "create");
    }

    #[test]
    fn gemini_telemetry_is_merged_and_a_second_run_changes_nothing() {
        let before = r#"{"ui":{"theme":"dark"},"telemetry":{"traces":false,"otlpHeaders":{"team":"core"}}}"#;
        let change = gemini(Path::new("/h/.gemini/settings.json"), Some(before.into()), LISTEN).unwrap();
        assert_eq!((change.action(), change.conflicts.len()), ("update", 0));
        let merged: serde_json::Value = serde_json::from_str(&change.after).unwrap();
        assert_eq!(merged["ui"]["theme"], "dark");
        assert_eq!(
            (merged["telemetry"]["traces"].as_bool(), &merged["telemetry"]["otlpHeaders"]["team"]),
            (Some(false), &serde_json::json!("core"))
        );
        assert_eq!(merged["telemetry"]["otlpEndpoint"], "http://127.0.0.1:4318");
        assert_eq!(merged["telemetry"]["logPrompts"], false);
        assert_eq!(gemini(&change.path, Some(change.after.clone()), LISTEN).unwrap().action(), "unchanged");
        assert_eq!(gemini(&change.path, None, LISTEN).unwrap().action(), "create");
    }

    #[test]
    fn gemini_prompt_logging_and_other_exports_are_conflicts() {
        let before = r#"{"telemetry":{"logPrompts":true,"target":"gcp","otlpEndpoint":"https://collector","outfile":"/tmp/t.log","useCollector":true,"useCliAuth":true}}"#;
        let change = gemini(Path::new("/g.json"), Some(before.into()), LISTEN).unwrap();
        assert_eq!(
            change.conflicts,
            [
                "telemetry.logPrompts",
                "telemetry.otlpEndpoint",
                "telemetry.target",
                "telemetry.useCliAuth",
                "telemetry.useCollector",
                "telemetry.outfile"
            ]
        );
        let merged: serde_json::Value = serde_json::from_str(&change.after).unwrap();
        assert_eq!(
            (merged["telemetry"]["logPrompts"].as_bool(), merged["telemetry"].get("outfile")),
            (Some(false), None)
        );
        assert_eq!(merged["telemetry"]["useCollector"], false, "collector mode with CLI auth turns telemetry off");
        assert_eq!(merged["telemetry"]["useCliAuth"], false, "CLI auth defers telemetry until an OAuth login");
    }

    #[test]
    fn gemini_settings_with_comments_are_refused_without_quoting_them() {
        let commented = "{\n  // sk-secret\n  \"security\": {\"auth\": \"sk-secret\"}\n}";
        let error = gemini(Path::new("/g.json"), Some(commented.into()), LISTEN).unwrap_err();
        assert!(
            format!("{error:#}").contains("--no-gemini") && !format!("{error:#}").contains("sk-secret"),
            "{error:#}"
        );
        let error = gemini(Path::new("/g.json"), Some(r#"{"telemetry":"sk-secret"}"#.into()), LISTEN).unwrap_err();
        assert!(!format!("{error:#}").contains("sk-secret"), "{error:#}");
    }

    #[test]
    fn copilot_settings_are_merged_and_a_second_run_changes_nothing() {
        let before = r#"{"editor.fontSize":14,"github.copilot.chat.otel.serviceName":"mine"}"#;
        let path = Path::new("/h/Library/Application Support/Code/User/settings.json");
        let change = copilot(path, Some(before.into()), LISTEN).unwrap();
        assert_eq!((change.action(), change.conflicts.len()), ("update", 0));
        let merged: serde_json::Value = serde_json::from_str(&change.after).unwrap();
        assert_eq!(
            (merged["editor.fontSize"].as_u64(), &merged["github.copilot.chat.otel.serviceName"]),
            (Some(14), &serde_json::json!("mine"))
        );
        assert_eq!(merged["github.copilot.chat.otel.enabled"], true);
        assert_eq!(merged["github.copilot.chat.otel.otlpEndpoint"], "http://127.0.0.1:4318");
        assert_eq!(merged["github.copilot.chat.otel.protocol"], "http/json");
        assert_eq!(merged["github.copilot.chat.otel.captureContent"], false);
        assert_eq!(copilot(path, Some(change.after.clone()), LISTEN).unwrap().action(), "unchanged");
        assert_eq!(copilot(path, None, LISTEN).unwrap().action(), "create");
    }

    #[test]
    fn copilot_content_capture_and_other_exports_are_conflicts() {
        let before = r#"{"github.copilot.chat.otel.captureContent":true,"github.copilot.chat.otel.exporterType":"otlp-grpc","github.copilot.chat.otel.outfile":"/tmp/otel.jsonl"}"#;
        let change = copilot(Path::new("/s.json"), Some(before.into()), LISTEN).unwrap();
        assert_eq!(
            change.conflicts,
            [
                "github.copilot.chat.otel.captureContent",
                "github.copilot.chat.otel.exporterType",
                "github.copilot.chat.otel.outfile"
            ]
        );
        let merged: serde_json::Value = serde_json::from_str(&change.after).unwrap();
        assert_eq!(merged.get("github.copilot.chat.otel.outfile"), None);
    }

    #[test]
    fn vscode_settings_with_comments_are_refused_without_quoting_them() {
        let commented = "{\n  // sk-secret\n  \"http.proxy\": \"http://u:sk-secret@proxy\",\n}";
        let error = copilot(Path::new("/s.json"), Some(commented.into()), LISTEN).unwrap_err();
        let shown = format!("{error:#}");
        assert!(shown.contains("leave copilot out of clients") && !shown.contains("sk-secret"), "{shown}");
    }

    #[test]
    fn opencode_service_env_is_merged_keeping_the_password_and_a_second_run_changes_nothing() {
        let path = Path::new("/h/.config/opencode/service.json");
        let before = r#"{"port":4096,"password":"pw-secret","env":{"HTTPS_PROXY":"http://proxy"}}"#;
        let change = opencode(path, Some(before.into()), LISTEN).unwrap();
        assert_eq!((change.action(), change.conflicts.len(), change.mode), ("update", 0, files::SECRET_MODE));
        let merged: serde_json::Value = serde_json::from_str(&change.after).unwrap();
        assert_eq!((merged["port"].as_u64(), merged["password"].as_str()), (Some(4096), Some("pw-secret")));
        assert_eq!(merged["env"]["HTTPS_PROXY"], "http://proxy");
        assert_eq!(merged["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://127.0.0.1:4318");
        assert_eq!(opencode(path, Some(change.after.clone()), LISTEN).unwrap().action(), "unchanged");
        let created = opencode(path, None, LISTEN).unwrap();
        assert_eq!((created.action(), created.mode), ("create", files::SECRET_MODE));
    }

    #[test]
    fn opencode_exporting_elsewhere_is_a_conflict() {
        let before = r#"{"env":{"OTEL_EXPORTER_OTLP_ENDPOINT":"https://collector.example"}}"#;
        let change = opencode(Path::new("/s.json"), Some(before.into()), LISTEN).unwrap();
        assert_eq!(change.conflicts, ["env.OTEL_EXPORTER_OTLP_ENDPOINT"]);
    }

    #[test]
    fn opencode_service_files_that_cannot_be_merged_are_refused_without_quoting_them() {
        for (before, why) in [
            (r#"{"password":"pw-secret",}"#, "is not a plain JSON object"),
            (r#"["pw-secret"]"#, "is not a plain JSON object"),
            (r#"{"password":"pw-secret","env":"pw-secret"}"#, "\"env\" that is not an object"),
        ] {
            let error = opencode(Path::new("/s.json"), Some(before.into()), LISTEN).unwrap_err();
            let shown = format!("{error:#}");
            assert!(shown.contains(why) && shown.contains("leave opencode out of clients"), "{shown}");
            assert!(!shown.contains("pw-secret"), "{shown}");
        }
    }

    #[test]
    fn opencode_service_file_follows_xdg_config_home() {
        let home = Path::new("/h");
        assert_eq!(opencode_service_path(home, None), Path::new("/h/.config/opencode/service.json"));
        assert_eq!(opencode_service_path(home, Some(PathBuf::from("/x"))), Path::new("/x/opencode/service.json"));
    }

    #[test]
    fn vscode_settings_live_in_the_platform_config_dir() {
        let home = Path::new("/h");
        assert_eq!(
            vscode_settings_path(home, None, true),
            Path::new("/h/Library/Application Support/Code/User/settings.json")
        );
        assert_eq!(vscode_settings_path(home, None, false), Path::new("/h/.config/Code/User/settings.json"));
        assert_eq!(vscode_settings_path(home, Some("/x".into()), false), Path::new("/x/Code/User/settings.json"));
    }

    #[test]
    fn conflicts_block_every_write_until_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(&settings, r#"{"otelHeadersHelper":"/bin/other"}"#).unwrap();
        let codex_path = dir.path().join("codex/config.toml");
        let plan = || {
            vec![
                codex(&codex_path, None, LISTEN).unwrap(),
                claude(&settings, files::read_optional(&settings).unwrap(), LISTEN, HELPER).unwrap(),
            ]
        };
        let now = chrono::Utc::now();
        assert!(apply(plan(), false, now).is_err());
        assert!(!codex_path.exists(), "nothing is written when a conflict is refused");
        let applied = apply(plan(), true, now).unwrap();
        assert_eq!(applied[0].backup, None);
        let backup = applied[1].backup.as_ref().expect("the replaced settings are backed up");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), r#"{"otelHeadersHelper":"/bin/other"}"#);
        assert_eq!(files::mode(&codex_path).unwrap(), files::SECRET_MODE);
    }
}
