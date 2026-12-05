use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokenmetry::codex_sessions::CodexSessions;
use tokenmetry::config::{self, Client, Config};
use tokenmetry::config_file::{self, Key};
use tokenmetry::device_login::{self, Endpoints};
use tokenmetry::doctor::{self, Status};
use tokenmetry::queue::Queue;
use tokenmetry::receiver::{self, ReceiverState, SharedQueue};
use tokenmetry::service::{self, ServiceKind, ServiceSpec};
use tokenmetry::setup::{self, Host};
use tokenmetry::switch::{self, Moved};
use tokenmetry::{files, launch, migration, project_file, sync};

const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// The shortest wait between device-token polls, whatever the server asks for.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Parser)]
#[command(name = "tokenmetry", version, about = "Local collector for AI coding usage")]
struct Cli {
    /// Agent config file (default: $XDG_CONFIG_HOME/tokenmetry/agent.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Print the result as JSON on stdout. Never prompts.
    #[arg(long, global = true)]
    json: bool,
    /// Confirm every question in advance. Never prompts.
    #[arg(long, short = 'y', global = true)]
    yes: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Receive OTLP exports on loopback and sync them to the ledger server.
    Run,
    /// Show the local queue state.
    Status,
    /// Read or change the agent config, keeping its comments.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Point the chosen clients (`clients` in the config; Claude Code, Codex and Gemini CLI by
    /// default) at this agent and start it at login. Backs up every file it changes and
    /// changes nothing on a second run.
    Setup {
        /// Show what would change without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Choose the clients to wire and save the choice, e.g. `claude,codex,opencode`.
        /// Known: claude, codex, gemini, copilot, opencode. Clients left out are not unwired.
        #[arg(long, value_name = "LIST")]
        clients: Option<String>,
        /// Leave Claude Code's settings alone.
        #[arg(long)]
        no_claude: bool,
        /// Leave Codex's config alone.
        #[arg(long)]
        no_codex: bool,
        /// Leave Gemini CLI's settings alone.
        #[arg(long)]
        no_gemini: bool,
        /// How the agent starts at login (default: launchd on macOS, systemd elsewhere).
        #[arg(long, value_enum)]
        autostart: Option<Autostart>,
        /// Write the autostart file but do not load or start it.
        #[arg(long)]
        no_start: bool,
    },
    /// Name the project a repository's usage belongs to.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Sign this device in to the configured ledger in a browser and store its token.
    Login {
        /// Device authorization endpoint (default: <server>/api/v1/device/code).
        #[arg(long)]
        device_code_url: Option<String>,
        /// Token endpoint (default: <server>/api/v1/device/token).
        #[arg(long)]
        token_url: Option<String>,
        /// Print the sign-in address without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Revoke and delete this device's token for the configured ledger.
    Logout,
    /// Send everything queued to the current ledger, then move this agent to another one.
    Switch {
        /// The ledger to move to.
        #[arg(long, required_unless_present = "cloud", conflicts_with = "cloud")]
        server: Option<String>,
        /// Move to the hosted ledger (not available yet).
        #[arg(long)]
        cloud: bool,
        /// Token file for the new ledger (default: one next to the config, per destination).
        #[arg(long)]
        token_file: Option<String>,
        /// Do not restart the autostarted agent afterwards.
        #[arg(long)]
        no_restart: bool,
    },
    /// Check the config, credentials and client wiring. Sends no usage.
    Doctor {
        /// Skip the check that contacts the ledger.
        #[arg(long)]
        offline: bool,
    },
    /// Print shell exports that point Claude Code at the agent.
    ShellEnv {
        #[arg(long)]
        project: Option<String>,
    },
    /// Print the Codex `-c` overrides that point Codex at the agent.
    CodexArgs,
    /// Print the `~/.codex/config.toml` block that points every Codex session at the agent.
    CodexConfig,
    /// Print the user-settings fragment that points every Claude Code session at the agent.
    ClaudeSettings,
    /// OTLP headers helper for Claude Code: names the launch directory's project. Always
    /// succeeds and prints a JSON object, so a missing config never breaks the client.
    OtelHeaders,
    /// Run `claude`, `codex` or `gemini` with telemetry pointed at the agent.
    Exec {
        #[arg(long)]
        project: Option<String>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Print a per-user service definition that keeps `tokenmetry run` alive. Prints only;
    /// `tokenmetry setup` installs it.
    ServiceFile {
        /// Service manager (default: launchd on macOS, systemd elsewhere)
        #[arg(long, value_enum)]
        kind: Option<ServiceManager>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print one effective value, or all of them.
    Get { key: Option<String> },
    /// Set a value. `destination` takes `cloud`, `none` or a self-hosted URL.
    Set { key: String, value: String },
    /// Remove a value so its default applies.
    Unset { key: String },
}

#[derive(Subcommand)]
enum ProjectAction {
    /// Write `.tokenmetry.toml` naming this repository's project id.
    Init {
        /// Project id (default: the directory's name, lowercased).
        #[arg(long)]
        id: Option<String>,
        /// Directory to write it in (default: the enclosing git repository, else the current directory).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ServiceManager {
    Launchd,
    Systemd,
}

impl ServiceManager {
    fn kind(self) -> ServiceKind {
        match self {
            ServiceManager::Launchd => ServiceKind::Launchd,
            ServiceManager::Systemd => ServiceKind::Systemd,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Autostart {
    Launchd,
    Systemd,
    None,
}

/// How the person is talking to the CLI.
#[derive(Clone, Copy)]
struct Ui {
    json: bool,
    yes: bool,
}

impl Ui {
    /// Asks before something a person may not expect. `--yes` answers in advance; with
    /// `--json` or without a terminal nobody can answer, so the command stops instead.
    fn confirm(self, question: &str) -> Result<()> {
        if self.yes {
            return Ok(());
        }
        if self.json || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            bail!("{question}: pass --yes to confirm");
        }
        eprint!("{question} [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => Ok(()),
            _ => bail!("cancelled"),
        }
    }
}

/// What a command reports: JSON for `--json`, text otherwise. `ok: false` exits non-zero.
struct Outcome {
    json: Value,
    text: String,
    ok: bool,
}

impl Outcome {
    fn new(json: Value, text: impl Into<String>) -> Outcome {
        Outcome { json, text: text.into(), ok: true }
    }
}

fn config_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    explicit.or_else(config::default_path).context("cannot determine the config path; pass --config")
}

fn load_config(path: &Path) -> Result<Config> {
    Config::load(path)
}

/// The config as written, or for a fresh install the cloud default that `setup` will write,
/// so `login` can come first.
fn effective_config(path: &Path) -> Result<Config> {
    Config::parse(&config_text(path)?.0)
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        // A log line that cannot be written is dropped. By default the writer's error is
        // reported with `eprintln!`, which panics when stderr fails too; under launchd that is
        // a full disk behind the log file, and the panic killed the task that logged.
        .log_internal_errors(false)
        .init();
    let cli = Cli::parse();
    let ui = Ui { json: cli.json, yes: cli.yes };
    match dispatch(cli.command, cli.config, ui) {
        Ok(None) => {}
        Ok(Some(outcome)) => {
            match ui.json {
                true => println!("{}", outcome.json),
                false if outcome.text.is_empty() => {}
                false => println!("{}", outcome.text.trim_end()),
            }
            if !outcome.ok {
                std::process::exit(1);
            }
        }
        Err(error) => {
            match ui.json {
                true => println!("{}", json!({ "ok": false, "error": format!("{error:#}") })),
                // Best effort: `eprintln!` would panic when stderr fails and turn exit 1 into 101.
                false => {
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr(), "tokenmetry: {error:#}");
                }
            }
            std::process::exit(1);
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Runtime::new().context("starting the async runtime")
}

/// Runs a command. `None` means it wrote its own output (or replaced this process).
fn dispatch(command: Command, explicit_config: Option<PathBuf>, ui: Ui) -> Result<Option<Outcome>> {
    if let Command::OtelHeaders = command {
        println!("{}", otel_headers(explicit_config));
        return Ok(None);
    }
    let path = config_path(explicit_config.clone())?;
    let outcome = match command {
        Command::OtelHeaders => unreachable!("handled before the config path is needed"),
        Command::Config { action } => config_command(&path, action, ui)?,
        Command::Setup { dry_run, clients, no_claude, no_codex, no_gemini, autostart, no_start } => {
            let options = SetupOptions {
                dry_run,
                clients,
                claude: !no_claude,
                codex: !no_codex,
                gemini: !no_gemini,
                autostart,
                start: !no_start,
            };
            setup_command(&path, &options, ui)?
        }
        Command::Project { action: ProjectAction::Init { id, dir } } => project_init(id, dir, ui)?,
        Command::Doctor { offline } => doctor_command(&path, offline)?,
        Command::Login { device_code_url, token_url, no_browser } => {
            let config = effective_config(&path)?;
            runtime()?.block_on(login(&config, device_code_url, token_url, no_browser, ui))?
        }
        Command::Logout => runtime()?.block_on(logout(&effective_config(&path)?, ui))?,
        Command::Switch { server, cloud, token_file, no_restart } => {
            if cloud {
                bail!("`switch --cloud` is not available yet; it needs the hosted ledger's account handover");
            }
            let target = server.context("pass --server <url>")?;
            runtime()?.block_on(switch_command(&path, &target, token_file.as_deref(), !no_restart))?
        }
        Command::Run => {
            let path = std::fs::canonicalize(&path).with_context(|| format!("resolving {}", path.display()))?;
            runtime()?.block_on(run(load_config(&path)?, &path))?;
            return Ok(None);
        }
        Command::Status => status(&load_config(&path)?)?,
        Command::ShellEnv { project } => shell_env(&load_config(&path)?, project.as_deref())?,
        Command::CodexArgs => {
            let args = launch::codex_args(load_config(&path)?.listen);
            let text = args.iter().map(|arg| launch::shell_quote(arg)).collect::<Vec<_>>().join("\n");
            Outcome::new(json!(args), text)
        }
        Command::CodexConfig => {
            let toml = launch::codex_config(load_config(&path)?.listen);
            Outcome::new(json!({ "toml": toml }), toml)
        }
        Command::ClaudeSettings => {
            let config = load_config(&path)?;
            let settings = launch::claude_settings(config.listen, &helper_command(explicit_config.as_deref())?);
            let text = serde_json::to_string_pretty(&settings)?;
            Outcome::new(settings, text)
        }
        Command::Exec { project, command } => {
            exec(&load_config(&path)?, project.as_deref(), command)?;
            return Ok(None);
        }
        Command::ServiceFile { kind } => service_file(&load_config(&path)?, kind, &path)?,
    };
    Ok(Some(outcome))
}

// ---- config ----

/// The config file's text, or the cloud default a fresh install starts from.
fn config_text(path: &Path) -> Result<(String, bool)> {
    Ok(match files::read_optional(path)? {
        Some(text) => (text, true),
        None => (config::initial_text(path), false),
    })
}

fn config_command(path: &Path, action: ConfigAction, ui: Ui) -> Result<Outcome> {
    let (text, exists) = config_text(path)?;
    match action {
        ConfigAction::Get { key: None } => {
            let values = config_file::all(&Config::parse(&text)?);
            let text = values
                .iter()
                .map(|(key, value)| format!("{key} = {}", value.as_str().unwrap_or("(unset)")))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(Outcome::new(json!({ "file": path, "exists": exists, "values": values }), text))
        }
        ConfigAction::Get { key: Some(name) } => {
            let key = Key::parse(&name)?;
            let value = config_file::get(&Config::parse(&text)?, key);
            let shown = value.clone().unwrap_or_else(|| "(unset)".into());
            Ok(Outcome::new(json!({ "key": key.name(), "value": value }), shown))
        }
        ConfigAction::Set { key, value } => {
            let key = Key::parse(&key)?;
            let edited = config_file::set(&text, path, key, &value)?;
            write_config(path, &text, &edited, key, ui)
        }
        ConfigAction::Unset { key } => {
            let key = Key::parse(&key)?;
            let edited = config_file::unset(&text, key)?;
            write_config(path, &text, &edited, key, ui)
        }
    }
}

/// The server a queue is committed to: the destination `switch` bound it to, or for a queue
/// pinned before destinations were bound, the server it was pinned against.
fn committed_destination(database: &Path, configured: Option<&str>) -> Result<Option<String>> {
    if !database.exists() {
        return Ok(None);
    }
    let queue = Queue::open(database)?;
    Ok(match queue.meta(sync::DESTINATION_META_KEY)? {
        Some(bound) => Some(bound),
        None if queue.meta(sync::INSTALLATION_META_KEY)?.is_some() => configured.map(str::to_string),
        None => None,
    })
}

fn write_config(path: &Path, before: &str, after: &str, key: Key, _ui: Ui) -> Result<Outcome> {
    let old = Config::parse(before)?;
    let new = Config::parse(after)?;
    migration::check_listen_edit(old.listen, new.listen)?;
    let new_url = new.server.as_ref().map(|server| server.url.as_str());
    if key.moves_destination()
        && let Some(url) = new_url
        && let Some(committed) = committed_destination(&old.database, old.server.as_ref().map(|s| s.url.as_str()))?
        && committed != url
    {
        bail!(
            "this queue is committed to {committed}; run `tokenmetry switch --server {url}`, which sends what is \
             queued there first and then moves the agent"
        );
    }
    let changed = files::read_optional(path)?.as_deref() != Some(after);
    if changed {
        files::rewrite(path, after, files::DEFAULT_MODE)?;
    }
    let value = config_file::get(&new, key);
    let shown = value.clone().unwrap_or_else(|| "(unset)".into());
    Ok(Outcome::new(
        json!({ "key": key.name(), "value": value, "changed": changed }),
        format!("{} = {shown}{}", key.name(), if changed { "" } else { " (unchanged)" }),
    ))
}

// ---- setup ----

struct SetupOptions {
    dry_run: bool,
    clients: Option<String>,
    claude: bool,
    codex: bool,
    gemini: bool,
    autostart: Option<Autostart>,
    start: bool,
}

fn autostart_kind(choice: Option<Autostart>) -> Option<ServiceKind> {
    match choice {
        None => Some(ServiceKind::for_this_os()),
        Some(Autostart::Launchd) => Some(ServiceKind::Launchd),
        Some(Autostart::Systemd) => Some(ServiceKind::Systemd),
        Some(Autostart::None) => None,
    }
}

fn setup_command(path: &Path, options: &SetupOptions, ui: Ui) -> Result<Outcome> {
    let host = Host::from_env(path.to_path_buf())?;
    let kind = autostart_kind(options.autostart);
    // The interruption unit tests exercise launchd on the Linux CI runner.
    let systemd = kind == Some(ServiceKind::Systemd) || (cfg!(target_os = "linux") && !cfg!(test));
    let _lock = migration::lock(&host.home)?;
    let (mut migration, mut config_change) =
        migration::Migration::plan(&host, kind.unwrap_or_else(ServiceKind::for_this_os), uid(), systemd)?;
    let retry_start = migration.awaiting_startup();
    let background = kind == Some(ServiceKind::Launchd)
        && (migration.was_background_launchd()
            || options.start
                && migration::new_launchd_service(uid())
                    .is_ok_and(|(domain, _)| domain == migration::LaunchdDomain::User));
    anyhow::ensure!(
        !retry_start || options.clients.is_none(),
        "finish the pending service startup before changing clients; run `tokenmetry setup`"
    );
    Config::parse(&config_change.after)
        .with_context(|| format!("{} is not a valid config; fix it first", files::tilde(&host.config_path)))?;
    if let Some(raw) = &options.clients {
        config_change = setup::choose_clients(config_change, raw)?;
    }
    let config = Config::parse(&config_change.after)?;
    let skipped = |client: Client| match client {
        Client::Claude => !options.claude,
        Client::Codex => !options.codex,
        Client::Gemini => !options.gemini,
        Client::Copilot | Client::OpenCode => false,
    };
    let mut migration_steps = migration.steps();
    let mut changes = if retry_start { Vec::new() } else { vec![config_change] };
    for client in config.clients().into_iter().filter(|client| !skipped(*client)) {
        if retry_start {
            break;
        }
        changes.push(match client {
            Client::Claude => host.claude_change(&config)?,
            Client::Codex => host.codex_change(&config)?,
            Client::Gemini => host.gemini_change(&config)?,
            Client::Copilot => host.copilot_change(&config)?,
            Client::OpenCode => host.opencode_change(&config)?,
        });
    }
    if let Some(kind) = kind {
        let definition = host.autostart_change(kind, &config, background)?;
        if !retry_start
            || definition.before.as_deref().is_none_or(|before| {
                kind == ServiceKind::Launchd && service::only_adds_background_session(before, &definition.after)
            })
        {
            changes.push(definition);
        }
    }
    let conflicts: Vec<String> = changes
        .iter()
        .flat_map(|change| change.conflicts.iter().map(|key| format!("{key} in {}", files::tilde(&change.path))))
        .collect();

    let applied: Vec<setup::Applied> = match options.dry_run {
        true => changes.into_iter().map(|change| setup::Applied { change, backup: None }).collect(),
        false if retry_start => setup::apply(changes, true, chrono::Utc::now())?,
        false => {
            if !conflicts.is_empty() {
                ui.confirm(&format!("replace settings set to something else ({})", conflicts.join(", ")))?;
            }
            migration.apply(uid(), setup_checkpoint)?;
            let mut changes = changes.into_iter();
            let now = chrono::Utc::now();
            let mut applied = setup::apply(changes.by_ref().take(1).collect(), true, now)?;
            setup_checkpoint("config rewrite");
            let mut remaining: Vec<_> = changes.collect();
            let definition = if remaining.last().is_some_and(|change| change.target == setup::Target::Autostart) {
                remaining.pop()
            } else {
                None
            };
            applied.extend(setup::apply_recording(remaining, true, now, |change, backup| {
                migration.record_client_file(change, backup)
            })?);
            setup_checkpoint("client rewrites");
            migration.record_startup_pending()?;
            applied.extend(setup::apply(definition.into_iter().collect(), true, now)?);
            setup_checkpoint("new definition");
            applied
        }
    };
    let autostart_changed =
        applied.iter().any(|applied| applied.change.target == setup::Target::Autostart && applied.change.is_needed());
    let started = match (kind, options.dry_run, options.start) {
        (Some(kind), false, true) => {
            let result = start_service(kind, &host, autostart_changed, &config);
            if result.is_ok() {
                setup_checkpoint("new service start");
                migration.finish()?;
            }
            Some(result)
        }
        _ => None,
    };
    if migration.awaiting_startup() && (kind.is_none() || !options.start) {
        migration_steps.push("awaiting service verification; rerun `tokenmetry setup` with autostart enabled".into());
    }
    let old_binaries = migration::binary_candidates(&host);
    let old_clients: Vec<_> = migration::client_leftovers(&host, &config).collect();
    if !migration_steps.is_empty() || !old_binaries.is_empty() {
        migration_steps.extend(
            applied
                .iter()
                .filter(|row| row.change.is_needed())
                .map(|row| format!("{} {}", row.change.action(), files::tilde(&row.change.path))),
        );
        if options.start
            && let Some(kind) = kind
        {
            migration_steps.push(format!("start {}", files::tilde(&host.autostart_path(kind))));
        }
    }
    migration_steps.extend(
        old_clients
            .iter()
            .filter(|_| !options.dry_run)
            .map(|path| format!("the old client command remains in {}", files::tilde(path))),
    );
    migration_steps.extend(old_binaries.iter().map(|binary| migration::binary_cleanup(binary)));
    let login_allowed = started.as_ref().map_or(!migration.awaiting_startup(), Result::is_ok);
    Ok(setup_report(&applied, &config, options.dry_run, started, &migration_steps, login_allowed))
}

#[cfg(not(test))]
fn setup_checkpoint(_: &str) {}

#[cfg(test)]
fn setup_checkpoint(step: &str) {
    if std::env::var("TOKENMETRY_TEST_INTERRUPT").as_deref() == Ok(step) {
        // SAFETY: the test process signals only itself.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

#[derive(Debug)]
struct ReadinessTimeout(std::net::SocketAddr);

impl std::fmt::Display for ReadinessTimeout {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "receiver readiness timed out on {}; check the service logs and rerun `tokenmetry setup`", self.0)
    }
}

impl std::error::Error for ReadinessTimeout {}

async fn probe_receiver(
    client: &reqwest::Client,
    config: &Config,
    pid: i32,
    expected: &[String; 4],
) -> Result<Option<String>> {
    let response = client.get(format!("http://{}/healthz", config.listen)).timeout(Duration::from_secs(2)).send().await;
    let Some(health) = response.as_ref().ok().and_then(receiver::parse_health).filter(|health| health.pid == pid)
    else {
        return Ok(None);
    };
    for (name, path, reported) in [
        ("config", Path::new(&expected[2]), health.config),
        ("database", config.database.as_path(), health.database),
        ("executable", Path::new(&expected[0]), health.executable),
    ] {
        anyhow::ensure!(
            receiver::path_header(path).as_deref() == Some(reported),
            "startup is unverified for PID {pid}; the receiver's {name} differs from setup's expected path. Check the running service and rerun `tokenmetry setup`"
        );
    }
    Ok(Some(health.nonce.to_owned()))
}

fn wait_for_receiver(kind: ServiceKind, config: &Config, expected: &[String; 4]) -> Result<()> {
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    runtime()?.block_on(async {
        tokio::time::timeout_at(deadline.into(), async {
            loop {
                if std::time::Instant::now() >= deadline {
                    return Err(ReadinessTimeout(config.listen).into());
                }
                if let Some(pid) = migration::new_service_pid_until(kind, uid(), deadline)
                    && let Some(first) = probe_receiver(&client, config, pid, expected).await?
                    && probe_receiver(&client, config, pid, expected).await?.as_ref() == Some(&first)
                    && migration::new_service_pid_until(kind, uid(), deadline) == Some(pid)
                    && std::time::Instant::now() < deadline
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| ReadinessTimeout(config.listen))?
    })
}

fn setup_report(
    applied: &[setup::Applied],
    config: &Config,
    dry_run: bool,
    started: Option<Result<String>>,
    migration_steps: &[String],
    login_allowed: bool,
) -> Outcome {
    let rows: Vec<Value> = applied
        .iter()
        .map(|applied| {
            let change = &applied.change;
            json!({
                "target": change.target.name(),
                "path": change.path,
                "action": change.action(),
                "sets": change.sets,
                "conflicts": change.conflicts,
                "backup": applied.backup,
            })
        })
        .collect();
    let mut lines: Vec<String> = applied
        .iter()
        .map(|applied| {
            let change = &applied.change;
            let verb = match (dry_run, change.action()) {
                (true, "create") => "would create",
                (true, "update") => "would update",
                (_, action) => action,
            };
            let backup = applied.backup.as_ref().map(|b| format!(" (backup {})", files::tilde(b))).unwrap_or_default();
            let conflicts = match change.conflicts.is_empty() {
                true => String::new(),
                false => format!(" replacing {}", change.conflicts.join(", ")),
            };
            format!("{:<10} {} {}{conflicts}{backup}", change.target.name(), verb, files::tilde(&change.path))
        })
        .collect();
    let service = started.as_ref().map(|result| match result {
        Ok(detail) => json!({ "started": true, "status": "running", "detail": detail }),
        Err(error) => json!({ "started": false, "status": if error.is::<ReadinessTimeout>() { "readiness_timeout" } else { "start_failed" }, "detail": format!("{error:#}") }),
    });
    if let Some(service) = &service {
        lines.push(format!("{:<10} {}", "service", service["detail"].as_str().unwrap_or_default()));
    }
    // The files above stay written; a failed start is still a failed setup, so scripts and
    // agents that only read the exit status or `ok` do not report the agent as running.
    let ok = !matches!(started, Some(Err(_)));
    if !ok {
        lines.push("setup wrote the files above but could not start the agent; fix the service error and run `tokenmetry setup` again".into());
    }
    // OpenCode's shared service reads its environment only when it starts.
    let restart_opencode = !dry_run
        && applied.iter().any(|applied| applied.change.target == setup::Target::OpenCode && applied.change.is_needed());
    if restart_opencode {
        lines
            .push("next: run `opencode service restart` so OpenCode's background service exports to this agent".into());
    }
    let needs_login =
        login_allowed && config.server.as_ref().is_some_and(|server| sync::read_token(&server.token_file).is_err());
    if needs_login && !dry_run {
        lines.push("next: run `tokenmetry login` to connect this device".into());
    }
    let migration_prefix = if dry_run { "migration would" } else { "migration" };
    lines.extend(migration_steps.iter().map(|step| format!("{migration_prefix}: {step}")));
    Outcome {
        json: json!({ "ok": ok, "dryRun": dry_run, "changes": rows, "service": service, "migration": migration_steps, "needsLogin": needs_login, "restartOpenCode": restart_opencode }),
        text: lines.join("\n"),
        ok,
    }
}

/// The numeric user id launchctl addresses the login domains by.
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn run_tool(program: &str, args: &[&str]) -> Result<()> {
    migration::run_manager(program, args)
}

/// Loads and starts the autostart service. An unchanged, already loaded service is left
/// running, so a repeated setup does not restart the agent.
fn start_service(kind: ServiceKind, host: &Host, changed: bool, config: &Config) -> Result<String> {
    let path = host.autostart_path(kind);
    let planned = host.autostart_change(kind, config, false)?;
    let expected =
        service::definition_command(kind, &planned.after, "").context("cannot read the generated service command")?;
    let saved = std::fs::read_to_string(&path)?;
    anyhow::ensure!(
        service::definition_command(kind, &saved, "").as_ref() == Some(&expected),
        "the saved new service command differs from the generated definition; restore it and rerun setup"
    );
    let path = path.to_str().context("the service file path is not UTF-8")?;
    let detail = match kind {
        ServiceKind::Launchd => {
            use migration::LaunchdDomain;
            let (current, loaded) = migration::new_launchd_service(uid())?;
            let desired = if service::is_background_launchd(&saved) { LaunchdDomain::User } else { LaunchdDomain::Gui };
            let target = format!("{}/{}", current.target(uid()), service::LABEL);
            match (loaded, changed || current != desired) {
                (true, false) => {
                    if migration::new_service_pid(kind, uid()).is_none() {
                        run_tool("launchctl", &["kickstart", "-k", &target])?;
                    }
                    format!("{} running", service::LABEL)
                }
                (loaded, _) => {
                    if loaded {
                        run_tool("launchctl", &["bootout", &target])?;
                    }
                    run_tool("launchctl", &["bootstrap", &desired.target(uid()), path])?;
                    format!("{} running", service::LABEL)
                }
            }
        }
        ServiceKind::Systemd => {
            if changed || migration::new_service_pid(kind, uid()).is_none() {
                run_tool("systemctl", &["--user", "daemon-reload"])?;
            }
            run_tool("systemctl", &["--user", "enable", "--now", service::SYSTEMD_UNIT])?;
            if changed {
                run_tool("systemctl", &["--user", "try-restart", service::SYSTEMD_UNIT])?;
            }
            format!("{} running", service::SYSTEMD_UNIT)
        }
    };
    wait_for_receiver(kind, config, &expected)?;
    Ok(detail)
}

/// Restarts an installed autostart service so it loads the current config.
fn restart_service(host: &Host) -> Result<Option<String>> {
    let kind = ServiceKind::for_this_os();
    if !host.autostart_path(kind).exists() {
        return Ok(None);
    }
    match kind {
        ServiceKind::Launchd => {
            let (domain, _) = migration::new_launchd_service(uid())?;
            run_tool("launchctl", &["kickstart", "-k", &format!("{}/{}", domain.target(uid()), service::LABEL)])?;
            Ok(Some(format!("{} restarted", service::LABEL)))
        }
        ServiceKind::Systemd => {
            run_tool("systemctl", &["--user", "try-restart", service::SYSTEMD_UNIT])?;
            Ok(Some(format!("{} restarted", service::SYSTEMD_UNIT)))
        }
    }
}

// ---- project init ----

/// The enclosing git repository's top directory, if any.
fn repository_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|ancestor| ancestor.join(".git").exists()).map(Path::to_path_buf)
}

/// A project id suggested by a directory name: lowercased, other characters as `-`.
fn suggested_id(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?.to_ascii_lowercase();
    let mapped: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    let id = mapped.trim_start_matches(['.', '_', '-']).to_string();
    config::is_valid_project_id(&id).then_some(id)
}

fn project_init(id: Option<String>, dir: Option<PathBuf>, ui: Ui) -> Result<Outcome> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    let dir = match dir {
        Some(dir) => std::path::absolute(dir)?,
        None => repository_root(&cwd).unwrap_or(cwd),
    };
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let id = match id {
        Some(id) => id,
        None => suggested_id(&dir)
            .with_context(|| format!("cannot derive a project id from {}; pass --id", dir.display()))?,
    };
    let text = project_file::render(&id)?;
    let path = dir.join(project_file::FILE_NAME);
    let before = files::read_optional(&path)?;
    // Only the current name is written. A file under the former name decides until then,
    // so overriding it with another id needs the same confirmation as replacing.
    let legacy = dir.join(project_file::LEGACY_FILE_NAME);
    let legacy_file = project_file::read(&legacy);
    let named = |file: &project_file::ProjectFile| match file {
        project_file::ProjectFile::Project(current) => format!("project {current}"),
        project_file::ProjectFile::Invalid => "an unusable file".into(),
    };
    let (action, question) = match (before.as_deref(), &legacy_file) {
        (Some(existing), _) if existing == text => ("unchanged", None),
        (Some(existing), _) => (
            "update",
            Some(format!(
                "{} names {}; replace it with project {id}",
                path.display(),
                named(&project_file::parse(existing))
            )),
        ),
        (None, Some(project_file::ProjectFile::Project(current))) if *current == id => ("create", None),
        (None, Some(file)) => (
            "create",
            Some(format!(
                "{} names {}; write {} with project {id}, which takes precedence",
                legacy.display(),
                named(file),
                path.display()
            )),
        ),
        (None, None) => ("create", None),
    };
    if let Some(question) = question {
        ui.confirm(&question)?;
    }
    if action != "unchanged" {
        files::rewrite(&path, &text, files::DEFAULT_MODE)?;
    }
    // Judged after the write: a link between the names, in either direction, is not removable.
    let supersedes = project_file::legacy_removable(&dir).then_some(&legacy);
    let note = supersedes.map(|legacy| format!("; {} is now ignored and can be removed", legacy.display()));
    Ok(Outcome::new(
        json!({ "project": id, "path": path, "action": action, "supersedes": supersedes }),
        format!(
            "{action} {} (project {id}); commit it so the whole team shares the id{}",
            path.display(),
            note.unwrap_or_default()
        ),
    ))
}

// ---- doctor ----

fn doctor_command(path: &Path, offline: bool) -> Result<Outcome> {
    let host = Host::from_env(path.to_path_buf())?;
    let loaded = Config::load(path).map_err(|error| {
        // The outermost context names the file; the parser's text below it may quote the file.
        anyhow::anyhow!("{error}")
    });
    let options = doctor::Options { offline, cwd: std::env::current_dir().ok() };
    let checks = runtime()?.block_on(doctor::run(&host, loaded, &options));
    let ok = doctor::healthy(&checks);
    let text = checks
        .iter()
        .map(|check| {
            let mark = match check.status {
                Status::Ok => "ok  ",
                Status::Warn => "warn",
                Status::Fail => "FAIL",
            };
            format!("{mark} {:<20} {}", check.name, check.detail)
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Outcome { json: json!({ "ok": ok, "checks": checks }), text, ok })
}

// ---- login / logout ----

fn open_browser(uri: &str) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener)
        .arg(uri)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn pending_with_device(database: &Path) -> Result<Option<(u64, String)>> {
    if !database.exists() {
        return Ok(None);
    }
    let queue = Queue::open(database)?;
    let pending = queue.stats()?.pending;
    Ok(queue.meta(sync::DEVICE_META_KEY)?.filter(|_| pending > 0).map(|device| (pending, device)))
}

async fn login(
    config: &Config,
    device_code_url: Option<String>,
    token_url: Option<String>,
    no_browser: bool,
    ui: Ui,
) -> Result<Outcome> {
    let server = sync::ensure_configured(config.server.as_ref())?;
    let defaults = Endpoints::for_server(&server.url);
    let endpoints = Endpoints {
        code: device_code_url.map(|url| config::validate_url(&url)).transpose()?.unwrap_or(defaults.code),
        token: token_url.map(|url| config::validate_url(&url)).transpose()?.unwrap_or(defaults.token),
    };
    let token_file = files::tilde(&server.token_file);
    if sync::read_token(&server.token_file).is_ok() {
        ui.confirm(&format!("a token is already stored at {token_file}; replace it"))?;
    }
    if let Some((pending, device)) = pending_with_device(&config.database)? {
        eprintln!(
            "tokenmetry: {pending} queued events belong to device {device}; they are sent only if the new token is \
             for the same device"
        );
    }
    let client = sync::client()?;
    let authorization = device_login::request_code(&client, &endpoints).await?;
    let open = authorization.verification_uri_complete.as_deref().unwrap_or(&authorization.verification_uri);
    eprintln!("To sign this device in, open {open}");
    eprintln!("and confirm the code {}", authorization.user_code);
    if !no_browser {
        open_browser(open);
    }
    let token = device_login::wait_for_token(
        &client,
        &endpoints,
        &authorization,
        MIN_POLL_INTERVAL,
        tokio::time::sleep,
        std::time::Instant::now,
    )
    .await?;
    files::write_secret(&server.token_file, format!("{}\n", token.expose()).as_bytes())?;
    let destination = config::destination_name(Some(server));
    Ok(Outcome::new(
        json!({ "loggedIn": true, "server": destination, "tokenFile": server.token_file }),
        format!("signed in to {destination}; the token is in {token_file} (owner-only)"),
    ))
}

async fn logout(config: &Config, ui: Ui) -> Result<Outcome> {
    let server = sync::ensure_configured(config.server.as_ref())?;
    let token = match sync::read_token(&server.token_file) {
        Ok(token) => token,
        Err(_) if !server.token_file.exists() => {
            return Ok(Outcome::new(json!({ "revoked": false, "removed": false }), "not signed in"));
        }
        Err(_) => String::new(),
    };
    if let Some((pending, _)) = pending_with_device(&config.database)? {
        ui.confirm(&format!("{pending} queued events are not sent until this device signs in again; sign out anyway"))?;
    }
    let revoked = !token.is_empty() && device_login::revoke(&sync::client()?, &server.url, &token).await;
    std::fs::remove_file(&server.token_file).with_context(|| format!("removing {}", server.token_file.display()))?;
    let text = match revoked {
        true => "signed out; the token was revoked and deleted",
        false => "signed out; the token was deleted but the server did not confirm revoking it",
    };
    Ok(Outcome::new(json!({ "revoked": revoked, "removed": true }), text))
}

// ---- switch ----

async fn switch_command(path: &Path, target: &str, token_file: Option<&str>, restart: bool) -> Result<Outcome> {
    let target = config::validate_url(target)?;
    let text = files::read_optional(path)?.context("no config yet; run `tokenmetry setup` first")?;
    let current = Config::parse(&text)?;
    let queue: SharedQueue = Arc::new(Mutex::new(Queue::open(&current.database)?));
    let client = sync::client()?;
    let moved = switch::drain_and_rebind(&client, current.server.as_ref(), &queue, &target).await?;

    let mut edited = config_file::set(&text, path, Key::ServerUrl, &target)?;
    if let Some(token_file) = token_file {
        edited = config_file::set(&edited, path, Key::ServerTokenFile, token_file)?;
    }
    if edited != text {
        files::rewrite(path, &edited, files::DEFAULT_MODE)?;
    }
    let new = Config::parse(&edited)?;
    let server = sync::ensure_configured(new.server.as_ref())?;
    let restarted = match restart {
        true => restart_service(&Host::from_env(path.to_path_buf())?),
        false => Ok(None),
    };
    let signed_in = sync::read_token(&server.token_file).is_ok();
    let sent = match moved {
        Moved::Already => 0,
        Moved::Rebound { sent } => sent,
    };
    let from = current.server.as_ref().map(|s| s.url.clone());
    let mut lines = vec![match &from {
        Some(from) if *from != target => format!("sent {sent} queued events to {from}; now sending to {target}"),
        _ => format!("now sending to {target}"),
    }];
    match &restarted {
        Ok(Some(detail)) => lines.push(detail.clone()),
        Ok(None) => lines.push("restart any running `tokenmetry run` so it loads the new config".into()),
        Err(error) => lines.push(format!("could not restart the agent ({error:#}); restart it yourself")),
    }
    if !signed_in {
        lines.push("next: run `tokenmetry login` to connect this device to the new ledger".into());
    }
    Ok(Outcome::new(
        json!({
            "from": from,
            "to": target,
            "sent": sent,
            "tokenFile": server.token_file,
            "signedIn": signed_in,
            "restarted": restarted.as_ref().is_ok_and(Option::is_some),
        }),
        lines.join("\n"),
    ))
}

// ---- existing commands ----

/// The service gets the config by absolute path rather than relying on its own
/// environment to find it.
fn service_file(loaded: &Config, kind: Option<ServiceManager>, config_path: &Path) -> Result<Outcome> {
    service::require_absolute_data_paths(loaded)?;
    let kind = kind.map_or_else(ServiceKind::for_this_os, ServiceManager::kind);
    let host = Host::from_env(config_path.to_path_buf())?;
    let log = host.log_path();
    let contents = service::render(kind, &ServiceSpec { exe: &host.exe, config: &host.config_path, log: &log })?;
    Ok(Outcome::new(json!({ "path": host.autostart_path(kind), "contents": contents }), contents))
}

/// The shell command Claude Code runs as its headers helper: this binary and config, by absolute path.
fn helper_command(config: Option<&Path>) -> Result<String> {
    let exe = std::env::current_exe().context("locating the tokenmetry binary")?;
    let config = config.map(std::path::absolute).transpose().context("resolving the config path")?;
    let parts = std::iter::once(exe)
        .chain(config.into_iter().flat_map(|path| [PathBuf::from("--config"), path]))
        .chain(std::iter::once(PathBuf::from("otel-headers")));
    Ok(parts.map(|part| launch::shell_quote(&part.to_string_lossy())).collect::<Vec<_>>().join(" "))
}

fn otel_headers(explicit: Option<PathBuf>) -> String {
    let project = config_path(explicit).ok().and_then(|path| load_config(&path).ok()).and_then(|config| {
        let cwd = std::env::current_dir().ok()?;
        launch::choose_project(&config, None, &cwd).ok().flatten()
    });
    launch::otel_headers(project.as_deref()).to_string()
}

fn status(config: &Config) -> Result<Outcome> {
    let queue = Queue::open(&config.database)?;
    let stats = queue.stats()?;
    let installation = queue.meta(sync::INSTALLATION_META_KEY)?;
    let device = queue.meta(sync::DEVICE_META_KEY)?;
    let destination = queue.meta(sync::DESTINATION_META_KEY)?;
    let pinned = |value: &Option<String>| value.clone().unwrap_or_else(|| "not pinned".into());
    let mut lines = vec![
        format!("queue:        {}", config.database.display()),
        format!("destination:  {}", config::destination_name(config.server.as_ref())),
        format!("pending:      {}", stats.pending),
        format!("synced:       {}", stats.synced),
        format!("rejected:     {}", stats.rejected),
        format!("malformed:    {} (recognized records missing required fields)", stats.malformed_records),
        format!("installation: {}", pinned(&installation)),
        format!("device:       {}", pinned(&device)),
    ];
    if let Some(error) = &stats.last_error {
        lines.push(format!("last error:   {error}"));
    }
    Ok(Outcome::new(
        json!({
            "database": config.database,
            "destination": config::destination_name(config.server.as_ref()),
            "boundTo": destination,
            "pending": stats.pending,
            "synced": stats.synced,
            "rejected": stats.rejected,
            "malformed": stats.malformed_records,
            "installation": installation,
            "device": device,
            "lastError": stats.last_error,
        }),
        lines.join("\n"),
    ))
}

fn current_project(config: &Config, explicit: Option<&str>) -> Result<Option<String>> {
    let cwd = std::env::current_dir()?;
    let project = launch::choose_project(config, explicit, &cwd)?;
    if project.is_none() {
        eprintln!("tokenmetry: {} is not inside a project; usage will be unallocated", cwd.display());
    }
    Ok(project)
}

fn shell_env(config: &Config, explicit: Option<&str>) -> Result<Outcome> {
    let project = current_project(config, explicit)?;
    let existing = std::env::var("OTEL_RESOURCE_ATTRIBUTES").ok();
    let env = launch::telemetry_env(config.listen, project.as_deref(), existing.as_deref());
    let text =
        env.iter().map(|(key, value)| format!("export {key}={}", launch::shell_quote(value))).collect::<Vec<_>>();
    let map: serde_json::Map<String, Value> =
        env.into_iter().map(|(key, value)| (key.to_string(), value.into())).collect();
    Ok(Outcome::new(Value::Object(map), text.join("\n")))
}

fn exec(config: &Config, explicit: Option<&str>, command: Vec<String>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let Some((program, rest)) = command.split_first() else { bail!("no command given") };
    let project = current_project(config, explicit)?;
    let existing = std::env::var("OTEL_RESOURCE_ATTRIBUTES").ok();
    let extra = if launch::is_codex(program) { launch::codex_args(config.listen) } else { Vec::new() };
    let gemini = match launch::is_gemini(program) {
        true => {
            let headers = std::env::var("GEMINI_TELEMETRY_OTLP_HEADERS").ok();
            launch::gemini_env(config.listen, project.as_deref(), headers.as_deref())
        }
        false => Vec::new(),
    };
    let error = std::process::Command::new(program)
        .args(extra)
        .args(rest)
        .envs(launch::telemetry_env(config.listen, project.as_deref(), existing.as_deref()))
        .envs(gemini)
        .exec();
    Err(error).with_context(|| format!("starting {program}"))
}

async fn run(config: Config, config_path: &Path) -> Result<()> {
    let queue: SharedQueue = Arc::new(Mutex::new(Queue::open(&config.database)?));
    let received = Arc::new(tokio::sync::Notify::new());
    let state = ReceiverState {
        queue: queue.clone(),
        projects: Arc::new(config.projects.clone()),
        received: received.clone(),
        codex_sessions: config.codex_sessions_dir().map(|dir| Arc::new(CodexSessions::new(dir))),
    };
    let listener =
        tokio::net::TcpListener::bind(config.listen).await.with_context(|| format!("binding {}", config.listen))?;
    tracing::info!(listen = %config.listen, queue = %config.database.display(), "usage agent receiving OTLP logs");

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let syncer = match config.server.clone() {
        Some(server) => Some(tokio::spawn(sync_loop(server, queue, received, config.sync_interval_secs, stop_rx))),
        None => {
            tracing::warn!("no [server] configured; usage is only queued locally");
            None
        }
    };
    let serve =
        axum::serve(listener, receiver::router(state, Some(config_path))).with_graceful_shutdown(shutdown_signal());
    serve_and_sync(serve.into_future(), syncer, stop_tx).await?;
    tracing::info!("usage agent stopped");
    Ok(())
}

/// Receives until shutdown, then stops the sync task. A sync task that returns on its own has
/// hit a fatal error and logged it; the receiver keeps queuing until a restart. One that
/// panicked ends the agent with an error, so the service manager restarts it instead of
/// leaving it receiving without ever syncing.
async fn serve_and_sync(
    serve: impl std::future::Future<Output = std::io::Result<()>>,
    syncer: Option<tokio::task::JoinHandle<()>>,
    stop: tokio::sync::watch::Sender<bool>,
) -> Result<()> {
    tokio::pin!(serve);
    if let Some(mut handle) = syncer {
        let joined = tokio::select! {
            served = &mut serve => {
                let _ = stop.send(true);
                served?;
                None
            }
            joined = &mut handle => Some(joined),
        };
        match joined {
            None => return Ok(handle.await?),
            Some(joined) => joined
                .context("the sync task stopped unexpectedly; exiting so the service manager restarts the agent")?,
        }
    }
    (&mut serve).await?;
    let _ = stop.send(true);
    Ok(())
}

async fn sync_loop(
    server: config::ServerConfig,
    queue: SharedQueue,
    received: Arc<tokio::sync::Notify>,
    interval_secs: u64,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let client = match sync::client() {
        Ok(client) => client,
        Err(error) => return tracing::error!(%error, "sync disabled"),
    };
    let interval = Duration::from_secs(interval_secs.max(1));
    let mut delay = Duration::ZERO;
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(delay) => {}
            _ = received.notified(), if delay == interval => {}
        }
        match sync::sync_once(&client, &server, &queue).await {
            Ok(report) => {
                if report != sync::SyncReport::default() {
                    tracing::info!(
                        synced = report.synced,
                        duplicates = report.duplicates,
                        rejected = report.rejected,
                        "synced usage"
                    );
                }
                delay = interval;
            }
            Err(sync::SyncError::Transient(reason)) => {
                delay = (delay.max(interval) * 2).min(MAX_BACKOFF);
                tracing::warn!(%reason, retry_in_secs = delay.as_secs(), "sync failed");
            }
            Err(sync::SyncError::Fatal(reason)) => {
                return tracing::error!(%reason, "sync stopped; events stay queued until the agent is restarted");
            }
        }
    }
}

async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod setup_interruptions;

#[cfg(test)]
mod tests {
    use super::serve_and_sync;
    use std::time::Duration;

    #[tokio::test]
    async fn a_panicked_sync_task_ends_the_agent_with_an_error() {
        let (stop, _) = tokio::sync::watch::channel(false);
        let syncer = tokio::spawn(async { panic!("sync task panicked") });
        let result = serve_and_sync(std::future::pending(), Some(syncer), stop).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("sync task stopped unexpectedly"));
    }

    #[tokio::test]
    async fn a_sync_task_that_returns_leaves_the_receiver_running_until_shutdown() {
        let (stop, observe) = tokio::sync::watch::channel(false);
        let (shutdown, served) = tokio::sync::oneshot::channel::<()>();
        let serve = async move {
            let _ = served.await;
            Ok(())
        };
        let agent = tokio::spawn(serve_and_sync(serve, Some(tokio::spawn(async {})), stop));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!agent.is_finished(), "the receiver stopped when sync returned");
        shutdown.send(()).unwrap();
        agent.await.unwrap().unwrap();
        assert!(*observe.borrow());
    }

    #[tokio::test]
    async fn shutdown_stops_the_sync_task() {
        let (stop, mut observe) = tokio::sync::watch::channel(false);
        let syncer = tokio::spawn(async move {
            let _ = observe.changed().await;
        });
        serve_and_sync(async { Ok(()) }, Some(syncer), stop).await.unwrap();
    }
}
