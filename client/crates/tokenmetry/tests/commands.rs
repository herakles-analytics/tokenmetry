//! The person-facing commands, run as the binary against a temporary HOME. Nothing here
//! touches the real ~/.claude, ~/.codex or autostart: setup always runs with `--no-start`.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokenmetry::queue::Queue;

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        let home = Home { dir: tempfile::tempdir().unwrap() };
        write_executable(
            &home,
            "default-bin/systemctl",
            "#!/bin/sh\ntest \"$*\" = '--user show --property=LoadState,ActiveState,MainPID usage-agent.service' || exit 99\nprintf 'LoadState=not-found\\nActiveState=inactive\\nMainPID=0\\n'\n",
        );
        home
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn config(&self) -> PathBuf {
        self.path().join(".config/tokenmetry/agent.toml")
    }

    fn queue(&self) -> PathBuf {
        self.path().join(".local/state/tokenmetry/queue.sqlite")
    }

    /// The agent with this HOME and config, ready to run.
    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        self.command_as(Path::new(env!("CARGO_BIN_EXE_tokenmetry")), cwd, args)
    }

    /// The agent started by `exe`, which may be a link to the built binary.
    fn command_as(&self, exe: &Path, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(exe);
        command
            .arg("--config")
            .arg(self.config())
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.path())
            .env("PATH", format!("{}/default-bin:/usr/bin:/bin", self.path().display()))
            .env("XDG_RUNTIME_DIR", self.path().join("runtime"))
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/fixture-bus", self.path().display()))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("GEMINI_CLI_HOME")
            .env_remove("GEMINI_TELEMETRY_OTLP_HEADERS")
            .env_remove("GEMINI_TELEMETRY_ENABLED")
            .env_remove("GEMINI_TELEMETRY_TARGET")
            .env_remove("GEMINI_TELEMETRY_OTLP_ENDPOINT")
            .env_remove("GEMINI_TELEMETRY_OTLP_PROTOCOL")
            .env_remove("GEMINI_TELEMETRY_LOG_PROMPTS")
            .env_remove("GEMINI_TELEMETRY_OUTFILE")
            .env_remove("GEMINI_TELEMETRY_USE_COLLECTOR")
            .env_remove("GEMINI_TELEMETRY_USE_CLI_AUTH")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .env("RUST_LOG", "warn")
            .stdin(std::process::Stdio::null());
        command
    }

    /// Runs the agent with this HOME and config; returns (success, stdout, stderr).
    fn run_in(&self, cwd: &Path, args: &[&str]) -> (bool, String, String) {
        let output = self.command(cwd, args).output().unwrap();
        (output.status.success(), String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    }

    fn run(&self, args: &[&str]) -> (bool, String, String) {
        self.run_in(self.path(), args)
    }

    /// Runs with `--json` and parses stdout, whatever the exit status.
    fn json(&self, args: &[&str]) -> (bool, Value) {
        let args: Vec<&str> = std::iter::once("--json").chain(args.iter().copied()).collect();
        let (ok, stdout, stderr) = self.run(&args);
        let value = serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("not JSON: {stdout:?} / {stderr}"));
        (ok, value)
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path().join(relative)).unwrap()
    }

    fn backups(&self, relative_dir: &str) -> Vec<String> {
        std::fs::read_dir(self.path().join(relative_dir))
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .filter(|name| name.contains(".bak"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn actions(report: &Value) -> HashMap<String, String> {
    report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| (change["target"].as_str().unwrap().into(), change["action"].as_str().unwrap().into()))
        .collect()
}

const SETUP: &[&str] = &["setup", "--no-start", "--autostart", "launchd"];

#[test]
fn setup_keeps_an_existing_server_configuration() {
    let home = Home::new();
    let legacy = r#"[server]
url = "https://ledger.example"
token_file = "~/.config/tokenmetry/device-token"
installation_id = "legacy-installation"
"#;
    std::fs::create_dir_all(home.config().parent().unwrap()).unwrap();
    std::fs::write(home.config(), legacy).unwrap();

    let (ok, report) = home.json(SETUP);
    assert!(ok, "{report}");
    assert_eq!(std::fs::read_to_string(home.config()).unwrap(), legacy);
}

#[test]
fn setup_wires_every_client_once_and_backs_up_what_it_changes() {
    let home = Home::new();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(home.path().join(".claude/settings.json"), r#"{"theme":"dark"}"#).unwrap();

    let (ok, dry) = home.json(&[SETUP, &["--dry-run"]].concat());
    assert!(ok, "{dry}");
    assert_eq!(dry["dryRun"], true);
    assert!(!home.config().exists(), "a dry run writes nothing");
    assert_eq!(home.read(".claude/settings.json"), r#"{"theme":"dark"}"#);

    let (ok, first) = home.json(SETUP);
    assert!(ok, "{first}");
    let first_actions = actions(&first);
    assert_eq!(first_actions["config"], "create");
    assert_eq!(first_actions["claude"], "update");
    assert_eq!(first_actions["codex"], "create");
    assert_eq!(first_actions["gemini"], "create");
    assert_eq!(first_actions["autostart"], "create");
    assert_eq!(first["needsLogin"], true);

    let settings: Value = serde_json::from_str(&home.read(".claude/settings.json")).unwrap();
    assert_eq!(settings["theme"], "dark", "unrelated settings are kept");
    assert_eq!(settings["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
    assert!(settings["otelHeadersHelper"].as_str().unwrap().contains("otel-headers"));
    assert_eq!(home.backups(".claude").len(), 1, "the changed settings were backed up");
    assert!(home.read(".codex/config.toml").contains("[otel]"));
    let gemini: Value = serde_json::from_str(&home.read(".gemini/settings.json")).unwrap();
    assert_eq!(
        (gemini["telemetry"]["otlpProtocol"].as_str(), gemini["telemetry"]["logPrompts"].as_bool()),
        (Some("http"), Some(false))
    );
    let plist = home.read("Library/LaunchAgents/eu.tokenmetry.agent.plist");
    assert!(plist.contains(home.config().to_str().unwrap()));
    assert!(home.read(".config/tokenmetry/agent.toml").contains("https://tokenmetry.eu"));

    let (ok, second) = home.json(SETUP);
    assert!(ok, "{second}");
    assert!(actions(&second).values().all(|action| action == "unchanged"), "{second}");
    assert_eq!(home.backups(".claude").len(), 1, "an unchanged file is not backed up again");

    // A telemetry setting pointing elsewhere is a conflict: refused unless confirmed.
    let mut settings = settings;
    settings["env"]["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"] = json!("http://collector.example:4318/v1/logs");
    std::fs::write(home.path().join(".claude/settings.json"), settings.to_string()).unwrap();
    let (ok, refused) = home.json(SETUP);
    assert!(!ok);
    assert_eq!(refused["ok"], false);
    assert!(refused["error"].as_str().unwrap().contains("--yes"), "{refused}");
    assert!(home.read(".claude/settings.json").contains("collector.example"), "nothing was replaced");
    let (ok, confirmed) = home.json(&[SETUP, &["--yes"]].concat());
    assert!(ok, "{confirmed}");
    assert!(!home.read(".claude/settings.json").contains("collector.example"));
    assert_eq!(home.backups(".claude").len(), 2);
}

#[test]
fn setup_can_leave_a_client_alone() {
    let home = Home::new();
    let (ok, report) = home.json(&["setup", "--no-start", "--no-codex", "--no-gemini", "--autostart", "none"]);
    assert!(ok, "{report}");
    assert_eq!(actions(&report).keys().len(), 2, "{report}");
    assert!(!home.path().join(".codex").exists());
    assert!(!home.path().join(".gemini").exists());
    assert!(!home.path().join("Library/LaunchAgents").exists());
}

/// VS Code's user settings under this HOME, where Copilot Chat reads its OTel settings.
const VSCODE_SETTINGS: &str = match cfg!(target_os = "macos") {
    true => "Library/Application Support/Code/User/settings.json",
    false => ".config/Code/User/settings.json",
};

#[test]
fn copilot_is_wired_only_when_chosen_and_doctor_checks_only_the_chosen_clients() {
    let home = Home::new();
    let (ok, default) = home.json(&["setup", "--no-start", "--autostart", "none"]);
    assert!(ok, "{default}");
    assert!(!actions(&default).contains_key("copilot"), "Copilot is opt-in: {default}");
    assert!(!home.path().join(VSCODE_SETTINGS).exists());

    let vscode = home.path().join(VSCODE_SETTINGS);
    std::fs::create_dir_all(vscode.parent().unwrap()).unwrap();
    std::fs::write(&vscode, r#"{"editor.fontSize":14,"github.copilot.chat.otel.outfile":"/tmp/otel.jsonl"}"#).unwrap();
    let (ok, chosen) =
        home.json(&["setup", "--no-start", "--autostart", "none", "--clients", "claude,copilot", "--yes"]);
    assert!(ok, "{chosen}");
    let chosen_actions = actions(&chosen);
    assert_eq!(chosen_actions["config"], "update");
    assert_eq!(chosen_actions["copilot"], "update");
    assert!(!chosen_actions.contains_key("codex") && !chosen_actions.contains_key("gemini"), "{chosen}");
    let config_row = chosen["changes"].as_array().unwrap().iter().find(|c| c["target"] == "config").unwrap();
    assert_eq!(config_row["sets"], json!(["clients claude,copilot"]));
    let settings: Value = serde_json::from_str(&home.read(VSCODE_SETTINGS)).unwrap();
    assert_eq!(settings["editor.fontSize"], 14, "unrelated settings are kept");
    assert_eq!(settings["github.copilot.chat.otel.enabled"], true);
    assert_eq!(settings["github.copilot.chat.otel.protocol"], "http/json");
    assert_eq!(settings["github.copilot.chat.otel.captureContent"], false);
    assert!(settings.get("github.copilot.chat.otel.outfile").is_none(), "a file exporter would bypass the agent");
    assert_eq!(home.backups(vscode.parent().unwrap().strip_prefix(home.path()).unwrap().to_str().unwrap()).len(), 1);
    let (_, clients, _) = home.run(&["config", "get", "clients"]);
    assert_eq!(clients.trim(), "claude,copilot");

    let (ok, again) = home.json(&["setup", "--no-start", "--autostart", "none"]);
    assert!(ok, "{again}");
    assert!(actions(&again).values().all(|action| action == "unchanged"), "the choice is kept: {again}");

    let (_, report) = home.json(&["doctor", "--offline"]);
    let names: Vec<&str> = report["checks"].as_array().unwrap().iter().filter_map(|c| c["name"].as_str()).collect();
    assert!(names.contains(&"claude") && names.contains(&"copilot"), "{report}");
    assert!(!names.contains(&"codex") && !names.contains(&"gemini"), "unchosen clients are not checked: {report}");
    let copilot = report["checks"].as_array().unwrap().iter().find(|c| c["name"] == "copilot").unwrap();
    assert_eq!(copilot["status"], "ok", "{report}");

    let (ok, unknown) = home.json(&["setup", "--no-start", "--clients", "claude,vim"]);
    assert!(!ok && unknown["error"].as_str().unwrap().contains("copilot"), "known clients are listed: {unknown}");
}

#[test]
fn copilot_settings_with_comments_are_left_for_a_person_to_edit() {
    let home = Home::new();
    let vscode = home.path().join(VSCODE_SETTINGS);
    std::fs::create_dir_all(vscode.parent().unwrap()).unwrap();
    let jsonc = "{\n  // my editor\n  \"editor.fontSize\": 14,\n}\n";
    std::fs::write(&vscode, jsonc).unwrap();
    let (ok, report) = home.json(&["setup", "--no-start", "--autostart", "none", "--clients", "copilot"]);
    assert!(!ok, "{report}");
    let error = report["error"].as_str().unwrap();
    assert!(error.contains("by hand") && !error.contains("my editor"), "{error}");
    assert_eq!(home.read(VSCODE_SETTINGS), jsonc, "the file is untouched");
}

/// OpenCode's background-service settings under this HOME, which hold the service password.
const OPENCODE_SERVICE: &str = ".config/opencode/service.json";

#[test]
fn opencode_is_wired_only_when_chosen_keeping_its_service_settings_private() {
    let home = Home::new();
    let (ok, default) = home.json(&["setup", "--no-start", "--autostart", "none"]);
    assert!(ok, "{default}");
    assert!(!actions(&default).contains_key("opencode"), "OpenCode is opt-in: {default}");
    assert_eq!(default["restartOpenCode"], false);
    assert!(!home.path().join(OPENCODE_SERVICE).exists());

    let service = home.path().join(OPENCODE_SERVICE);
    std::fs::create_dir_all(service.parent().unwrap()).unwrap();
    std::fs::write(&service, r#"{"port":4096,"password":"pw-secret"}"#).unwrap();
    #[cfg(unix)]
    {
        // As OpenCode writes it; setup keeps an existing file's permissions.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&service, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (ok, chosen) =
        home.json(&["setup", "--no-start", "--autostart", "none", "--clients", "claude,opencode", "--yes"]);
    assert!(ok, "{chosen}");
    assert_eq!(actions(&chosen)["opencode"], "update");
    assert_eq!(chosen["restartOpenCode"], true, "the shared service reads its environment only at start");
    assert!(!chosen.to_string().contains("pw-secret"), "the report never shows the service file: {chosen}");
    let settings: Value = serde_json::from_str(&home.read(OPENCODE_SERVICE)).unwrap();
    assert_eq!((settings["port"].as_u64(), settings["password"].as_str()), (Some(4096), Some("pw-secret")));
    assert_eq!(settings["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://127.0.0.1:4318");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&service).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let (ok, again, _) = home.run(&["setup", "--no-start", "--autostart", "none"]);
    assert!(ok && !again.contains("opencode service restart"), "nothing changed, so no restart: {again}");

    let (_, report) = home.json(&["doctor", "--offline"]);
    let opencode = report["checks"].as_array().unwrap().iter().find(|c| c["name"] == "opencode");
    assert_eq!(opencode.map(|c| c["status"].clone()), Some(json!("ok")), "{report}");
}

#[test]
fn project_init_writes_the_repository_root_and_asks_before_replacing() {
    let home = Home::new();
    let repo = home.path().join("Acme Web");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("src/deep")).unwrap();
    let file = repo.join(".tokenmetry.toml");

    let (ok, stdout, stderr) = home.run_in(&repo.join("src/deep"), &["--json", "project", "init"]);
    assert!(ok, "{stderr}");
    let created: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!((created["project"].as_str(), created["action"].as_str()), (Some("acme-web"), Some("create")));
    assert_eq!(created["supersedes"], Value::Null, "{created}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("project = \"acme-web\""));
    assert!(!repo.join(".ai-usage-ledger.toml").exists(), "the former name is never written");

    let (ok, stdout, _) = home.run_in(&repo, &["--json", "project", "init"]);
    assert!(ok);
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["action"], "unchanged");

    let (ok, stdout, _) = home.run_in(&repo, &["--json", "project", "init", "--id", "billing"]);
    assert!(!ok, "replacing needs --yes");
    assert!(stdout.contains("--yes"));
    assert!(std::fs::read_to_string(&file).unwrap().contains("acme-web"));
    let (ok, _, _) = home.run_in(&repo, &["--yes", "project", "init", "--id", "billing"]);
    assert!(ok);
    assert!(std::fs::read_to_string(&file).unwrap().contains("project = \"billing\""));

    let (ok, _, stderr) = home.run_in(&repo, &["project", "init", "--id", "../etc"]);
    assert!(!ok, "an id that is not an identifier is refused: {stderr}");
}

#[test]
fn a_project_file_under_its_former_name_is_kept_until_replaced_and_doctor_flags_a_mismatch() {
    let home = Home::new();
    let repo = home.path().join("acme");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let (file, legacy) = (repo.join(".tokenmetry.toml"), repo.join(".ai-usage-ledger.toml"));
    std::fs::write(&legacy, "project = \"billing\"\n").unwrap();

    let (ok, stdout, _) = home.run_in(&repo, &["--json", "project", "init"]);
    assert!(!ok, "overriding a former file that names another project needs --yes: {stdout}");
    assert!(stdout.contains(".ai-usage-ledger.toml names project billing") && stdout.contains("--yes"), "{stdout}");
    assert!(!file.exists());

    let (ok, stdout, stderr) = home.run_in(&repo, &["--json", "project", "init", "--id", "billing"]);
    assert!(ok, "the same id needs no confirmation: {stderr}");
    let created: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(created["action"], "create", "{created}");
    assert!(created["supersedes"].as_str().unwrap().ends_with("acme/.ai-usage-ledger.toml"), "{created}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("project = \"billing\""));
    assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "project = \"billing\"\n", "the former file is left alone");

    assert!(home.json(SETUP).0);
    let project_check = |cwd: &Path| {
        let (_, stdout, _) = home.run_in(cwd, &["--json", "doctor", "--offline"]);
        let report: Value = serde_json::from_str(&stdout).unwrap();
        report["checks"].as_array().unwrap().iter().find(|c| c["name"] == "project file").cloned()
    };
    assert_eq!(project_check(&repo).map(|c| c["status"].clone()), Some(json!("ok")));
    std::fs::write(&legacy, "project = \"acme\"\n").unwrap();
    let differ = project_check(&repo).unwrap();
    assert_eq!(differ["status"], "warn", "{differ}");
    assert!(differ["detail"].as_str().unwrap().contains("usage here goes to project billing"), "{differ}");
    std::fs::remove_file(&file).unwrap();
    let old_only = project_check(&repo).unwrap();
    assert!(old_only["status"] == "ok" && old_only["detail"].as_str().unwrap().contains("project acme"), "{old_only}");
    assert_eq!(project_check(home.path()), None, "outside a project there is no project file check");

    // A current name that links to the former file is that file: written through, never reported as removable.
    std::os::unix::fs::symlink(".ai-usage-ledger.toml", &file).unwrap();
    let (ok, stdout, stderr) = home.run_in(&repo, &["--json", "--yes", "project", "init", "--id", "linked"]);
    assert!(ok, "{stderr}");
    let linked: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!((linked["action"].as_str(), &linked["supersedes"]), (Some("update"), &Value::Null), "{linked}");
    assert!(std::fs::symlink_metadata(&file).unwrap().file_type().is_symlink(), "the link is kept");
    assert!(std::fs::read_to_string(&legacy).unwrap().contains("project = \"linked\""));

    // A former name that links to the not yet written current file becomes that file: the
    // first run reports it the same way as a rerun does.
    let other = home.path().join("other");
    std::fs::create_dir_all(other.join(".git")).unwrap();
    std::os::unix::fs::symlink(".tokenmetry.toml", other.join(".ai-usage-ledger.toml")).unwrap();
    for expected in ["create", "unchanged"] {
        let (ok, stdout, stderr) = home.run_in(&other, &["--json", "--yes", "project", "init", "--id", "other"]);
        assert!(ok, "{stderr}");
        let result: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!((result["action"].as_str(), &result["supersedes"]), (Some(expected), &Value::Null), "{result}");
    }
}

#[test]
fn config_defaults_to_the_cloud_and_a_pinned_queue_moves_only_through_switch() {
    let home = Home::new();
    let (ok, value) = home.json(&["config", "get", "destination"]);
    assert!(ok);
    assert_eq!(value["value"], "cloud");
    assert!(!home.config().exists(), "reading writes nothing");

    let (ok, set) = home.json(&["config", "set", "destination", "http://ledger.internal:8080"]);
    assert!(ok, "{set}");
    let text = home.read(".config/tokenmetry/agent.toml");
    assert!(text.contains("url = \"http://ledger.internal:8080\""), "{text}");
    assert!(text.contains("device-token-ledger.internal"), "each destination has its own token file: {text}");

    std::fs::create_dir_all(home.queue().parent().unwrap()).unwrap();
    Queue::open(&home.queue()).unwrap().set_meta("installation_id", "inst-1").unwrap();
    let (ok, refused) = home.json(&["config", "set", "destination", "http://other.internal"]);
    assert!(!ok);
    assert!(refused["error"].as_str().unwrap().contains("tokenmetry switch"), "{refused}");
    assert!(home.read(".config/tokenmetry/agent.toml").contains("ledger.internal:8080"));

    let (ok, _) = home.json(&["config", "set", "sync_interval_secs", "30"]);
    assert!(ok, "other keys still change");
    let (ok, all) = home.json(&["config", "get"]);
    assert!(ok);
    assert_eq!(all["values"]["sync_interval_secs"], "30");
}

#[test]
fn doctor_reports_without_contacting_anything_or_printing_the_token() {
    let home = Home::new();
    let exe = install_fixture_binary(&home);
    let (ok, missing) = migration_json(&home, &exe, &["doctor", "--offline"]);
    assert!(!ok);

    assert!(home.json(SETUP).0);
    let (ok, before_login) = home.json(&["doctor", "--offline"]);
    assert!(!ok, "no token yet: {before_login}");
    let status = |report: &Value, name: &str| {
        report["checks"].as_array().unwrap().iter().find(|c| c["name"] == name).map(|c| c["status"].clone())
    };
    assert_eq!(status(&missing, "config"), Some(json!("fail")));
    assert_eq!(status(&missing, "legacy installation"), Some(json!("ok")));
    assert_eq!(status(&before_login, "token"), Some(json!("fail")));
    assert_eq!(status(&before_login, "claude"), Some(json!("ok")));
    assert_eq!(status(&before_login, "codex"), Some(json!("ok")));
    assert_eq!(status(&before_login, "server"), None, "--offline contacts no ledger");

    let (ok, config) = home.json(&["config", "get", "server.token_file"]);
    assert!(ok, "{config}");
    let token = Path::new(config["value"].as_str().unwrap());
    assert!(token.starts_with(home.path()));
    std::fs::write(token, "aul_secret_value\n").unwrap();
    std::fs::set_permissions(token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (_, stdout, _) = home.run(&["doctor", "--offline"]);
    assert!(!stdout.contains("aul_secret_value"));
    let (_, after) = home.json(&["doctor", "--offline"]);
    assert_eq!(status(&after, "token"), Some(json!("ok")), "{after}");
    assert_eq!(status(&after, "gemini"), Some(json!("ok")), "{after}");
    let overridden = home
        .command(home.path(), &["--json", "doctor", "--offline"])
        .env("GEMINI_TELEMETRY_OUTFILE", "/private/gemini-telemetry.log")
        .env("GEMINI_TELEMETRY_USE_CLI_AUTH", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(overridden.stdout).unwrap();
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(status(&report, "gemini"), Some(json!("warn")), "{report}");
    assert!(stdout.contains("GEMINI_TELEMETRY_OUTFILE") && !stdout.contains("gemini-telemetry.log"), "{stdout}");
    assert!(stdout.contains("GEMINI_TELEMETRY_USE_CLI_AUTH"), "{stdout}");
    assert!(!home.queue().exists(), "doctor never creates the queue");
}

#[test]
fn doctor_checks_the_selected_helper_field_and_the_receiver_identity() {
    let home = Home::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = listener.local_addr().unwrap();
    let database = tokenmetry::receiver::path_header(&write_fixture(&home, "health.sqlite", "")).unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let instance = tokenmetry::receiver::health_instance(std::process::id());
        for reply in [
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
            format!(
                "HTTP/1.1 204 No Content\r\n{}: {}\r\nConnection: close\r\n\r\n",
                tokenmetry::receiver::HEALTH_INSTANCE_HEADER,
                instance
            ),
            format!(
                "HTTP/1.1 204 No Content\r\n{}: {instance}\r\n{}: {database}\r\n{}: {database}\r\n{}: {database}\r\nConnection: close\r\n\r\n",
                tokenmetry::receiver::HEALTH_INSTANCE_HEADER,
                tokenmetry::receiver::HEALTH_DATABASE_HEADER,
                tokenmetry::receiver::HEALTH_CONFIG_HEADER,
                tokenmetry::receiver::HEALTH_EXECUTABLE_HEADER,
            ),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            while reader.read_line(&mut String::new()).unwrap() > 2 {}
            socket.write_all(reply.as_bytes()).unwrap();
        }
    });
    write_fixture(&home, ".claude/settings.json", r#"{"otelHeadersHelper":"usage-agent otel-headers"}"#);
    write_fixture(&home, ".gemini/settings.json", r#"{"note":"usage-agent otel-headers"}"#);
    let exe = install_fixture_binary(&home);
    let args = ["doctor", "--offline"];
    let mut reports = Vec::new();
    for selected in ["codex", "claude", "claude"] {
        write_fixture(
            &home,
            ".config/tokenmetry/agent.toml",
            &format!("listen = '{listen}'\nclients = ['{selected}']\n"),
        );
        let (_, report) = migration_json(&home, &exe, &args);
        reports.push(report);
    }
    server.join().unwrap();
    for (report, (legacy, receiver)) in reports.iter().zip([("ok", "warn"), ("fail", "warn"), ("fail", "ok")]) {
        let status = |name| {
            report["checks"].as_array().unwrap().iter().find(|check| check["name"] == name).unwrap()["status"]
                .as_str()
                .unwrap()
        };
        assert_eq!(status("legacy installation"), legacy, "{report}");
        assert_eq!(status("receiver"), receiver, "{report}");
    }
}

#[test]
fn a_link_to_the_configured_binary_is_the_same_agent() {
    let home = Home::new();
    let binary = std::fs::canonicalize(env!("CARGO_BIN_EXE_tokenmetry")).unwrap();
    let link = home.path().join(".local/bin/tokenmetry");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&binary, &link).unwrap();
    let json_as = |exe: &Path, args: &[&str]| {
        let args: Vec<&str> = std::iter::once("--json").chain(args.iter().copied()).collect();
        let output = home.command_as(exe, home.path(), &args).output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let status = |report: &Value, name: &str| {
        report["checks"].as_array().unwrap().iter().find(|c| c["name"] == name).map(|c| c["status"].clone())
    };

    // Doctor checks this system's service manager, so set up that one.
    let setup = ["setup", "--no-start", "--autostart", if cfg!(target_os = "macos") { "launchd" } else { "systemd" }];
    assert_eq!(json_as(&binary, &setup)["ok"], true);
    let doctor = json_as(&link, &["doctor", "--offline"]);
    assert_eq!(status(&doctor, "claude"), Some(json!("ok")), "{doctor}");
    assert_eq!(status(&doctor, "autostart"), Some(json!("ok")), "{doctor}");
    let again = json_as(&link, &setup);
    assert!(actions(&again).values().all(|action| action == "unchanged"), "{again}");

    // A configured binary that is not this one is still reported.
    let settings = home.path().join(".claude/settings.json");
    let elsewhere = home.read(".claude/settings.json").replace(binary.to_str().unwrap(), "/opt/other/tokenmetry");
    std::fs::write(&settings, elsewhere).unwrap();
    let doctor = json_as(&link, &["doctor", "--offline"]);
    assert_eq!(status(&doctor, "claude"), Some(json!("warn")), "{doctor}");
}

// ---- login, logout and switch against a local mock ledger ----

const TOKEN: &str = "aul_device_secret_123";

#[derive(Clone, Default)]
struct Ledger {
    polls: Arc<Mutex<u32>>,
    revoked: Arc<Mutex<Vec<String>>>,
}

async fn device_code(body: String) -> Json<Value> {
    assert_eq!(body, "client_id=tokenmetry");
    Json(json!({
        "device_code": "dc-1",
        "user_code": "WDJB-MJHT",
        "verification_uri": "https://ledger.example/device",
        "expires_in": 60,
        "interval": 1,
    }))
}

async fn device_token(State(ledger): State<Ledger>, body: String) -> Response {
    assert!(body.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"), "{body}");
    assert!(body.contains("device_code=dc-1"), "{body}");
    let mut polls = ledger.polls.lock().unwrap();
    *polls += 1;
    match *polls {
        1 => (StatusCode::BAD_REQUEST, Json(json!({ "error": "authorization_pending" }))).into_response(),
        _ => Json(json!({ "access_token": TOKEN, "token_type": "Bearer" })).into_response(),
    }
}

async fn revoke(State(ledger): State<Ledger>, headers: HeaderMap) -> StatusCode {
    let bearer = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    ledger.revoked.lock().unwrap().push(bearer);
    StatusCode::NO_CONTENT
}

async fn installation(headers: HeaderMap) -> Response {
    match headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some(value) if value == format!("Bearer {TOKEN}") => {
            Json(json!({ "installationId": "inst-1", "deviceId": "dev-1" })).into_response()
        }
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn serve(ledger: Ledger) -> String {
    let router = Router::new()
        .route("/api/v1/device/code", post(device_code))
        .route("/api/v1/device/token", post(device_token))
        .route("/api/v1/device/revoke", post(revoke))
        .route("/api/v1/installation", get(installation))
        .with_state(ledger);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

/// Runs a blocking agent invocation while the mock keeps serving on the runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn login_stores_the_token_owner_only_and_logout_revokes_it() {
    let ledger = Ledger::default();
    let url = serve(ledger.clone()).await;
    let home = Arc::new(Home::new());
    assert!(home.json(&["config", "set", "destination", &url]).0);

    let h = home.clone();
    let (ok, stdout, stderr) = blocking(move || h.run(&["--json", "login", "--no-browser"])).await;
    assert!(ok, "{stderr}");
    assert!(stderr.contains("WDJB-MJHT") && stderr.contains("https://ledger.example/device"), "{stderr}");
    assert!(!stdout.contains(TOKEN) && !stderr.contains(TOKEN), "the token is never printed");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["loggedIn"], true);
    let token_file = PathBuf::from(report["tokenFile"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(&token_file).unwrap(), format!("{TOKEN}\n"));
    assert_eq!(std::fs::metadata(&token_file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(*ledger.polls.lock().unwrap(), 2, "polled until approved");

    let h = home.clone();
    let (ok, stdout, _) = blocking(move || h.run(&["--json", "login", "--no-browser"])).await;
    assert!(!ok, "replacing a stored token needs --yes");
    assert!(stdout.contains("--yes"));

    let h = home.clone();
    let (ok, doctor) = blocking(move || h.json(&["doctor"])).await;
    let server = doctor["checks"].as_array().unwrap().iter().find(|c| c["name"] == "server").unwrap().clone();
    assert_eq!(server["status"], "ok", "{doctor} {ok}");

    let h = home.clone();
    let (ok, logout) = blocking(move || h.json(&["logout"])).await;
    assert!(ok, "{logout}");
    assert_eq!(logout["revoked"], true);
    assert!(!token_file.exists());
    assert_eq!(*ledger.revoked.lock().unwrap(), vec![format!("Bearer {TOKEN}")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn switch_moves_an_empty_queue_and_binds_it() {
    let old = serve(Ledger::default()).await;
    let new = serve(Ledger::default()).await;
    let home = Arc::new(Home::new());
    assert!(home.json(&["config", "set", "destination", &old]).0);
    std::fs::create_dir_all(home.queue().parent().unwrap()).unwrap();
    {
        let queue = Queue::open(&home.queue()).unwrap();
        queue.set_meta("installation_id", "inst-old").unwrap();
        queue.set_meta("device_id", "dev-old").unwrap();
    }

    let h = home.clone();
    let (ok, refused) = blocking(move || h.json(&["switch", "--cloud"])).await;
    assert!(!ok && refused["error"].as_str().unwrap().contains("not available yet"), "{refused}");

    let (h, target) = (home.clone(), new.clone());
    let (ok, moved) = blocking(move || h.json(&["switch", "--server", &target, "--no-restart"])).await;
    assert!(ok, "{moved}");
    assert_eq!((moved["from"].as_str(), moved["to"].as_str()), (Some(old.as_str()), Some(new.as_str())));
    assert_eq!(moved["signedIn"], false);
    let queue = Queue::open(&home.queue()).unwrap();
    assert_eq!(queue.meta("destination_url").unwrap().as_deref(), Some(new.as_str()));
    assert_eq!(queue.meta("installation_id").unwrap(), None, "the new ledger is pinned fresh");
    assert_eq!(queue.meta("device_id").unwrap(), None);
    let config = std::fs::read_to_string(home.config()).unwrap();
    assert!(config.contains(&format!("url = \"{new}\"")), "{config}");

    // A config edited back by hand cannot send: the queue is bound to the new ledger.
    let h = home.clone();
    let (ok, refused) = blocking(move || h.json(&["config", "set", "destination", &old])).await;
    assert!(!ok, "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn login_can_come_before_setup_and_setup_finds_its_token() {
    let url = serve(Ledger::default()).await;
    let home = Arc::new(Home::new());
    let (h, code, token) = (home.clone(), format!("{url}/api/v1/device/code"), format!("{url}/api/v1/device/token"));
    let (ok, stdout, stderr) = blocking(move || {
        h.run(&["--json", "login", "--no-browser", "--device-code-url", &code, "--token-url", &token])
    })
    .await;
    assert!(ok, "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["server"], "cloud", "a fresh install signs in to the default destination");
    assert!(!home.config().exists(), "login writes only the token");

    let h = home.clone();
    let (ok, setup) = blocking(move || h.json(SETUP)).await;
    assert!(ok, "{setup}");
    assert_eq!(setup["needsLogin"], false, "setup's config names the token login stored");
}

#[test]
fn setup_fails_when_the_agent_cannot_be_started_but_keeps_what_it_wrote() {
    let home = Home::new();
    // A systemctl that records its arguments and fails; nothing reaches a real service manager.
    let bin = home.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = home.path().join("systemctl-calls");
    let fake = bin.join("systemctl");
    std::fs::write(&fake, format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif test \"$4\" = usage-agent.service; then printf 'LoadState=not-found\\nActiveState=inactive\\nMainPID=0\\n'; exit 0; fi\nexit 1\n",
        calls.display()
    )).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = home
        .command(home.path(), &["--json", "setup", "--autostart", "systemd"])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!output.status.success(), "{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["service"]["started"], false);
    assert!(report["service"]["detail"].as_str().unwrap().contains("systemctl --user daemon-reload"), "{report}");

    let actions = actions(&report);
    assert_eq!((actions["config"].as_str(), actions["autostart"].as_str()), ("create", "create"), "{report}");
    assert!(home.read(".config/systemd/user/tokenmetry.service").contains(home.config().to_str().unwrap()));
    assert!(home.config().exists(), "the written files are kept");
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        "--user show --property=LoadState,ActiveState,MainPID usage-agent.service\n--user daemon-reload\n"
    );
}

/// `exec gemini` hands Gemini CLI its telemetry through the environment, which outranks its
/// settings file: logs to the agent, prompts off, and the project in the receiver's header.
#[test]
fn exec_points_gemini_at_the_agent_with_the_project_header() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gemini = bin.join("gemini");
    std::fs::write(&gemini, "#!/bin/sh\nenv\n").unwrap();
    std::fs::set_permissions(&gemini, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gemini = gemini.to_str().unwrap();
    let (ok, report) =
        home.json(&["setup", "--no-start", "--no-claude", "--no-codex", "--no-gemini", "--autostart", "none"]);
    assert!(ok, "{report}");

    let (ok, stdout, stderr) = home.run(&["exec", "--project", "acme", gemini]);
    assert!(ok, "{stderr}");
    for wanted in [
        "GEMINI_TELEMETRY_ENABLED=true",
        "GEMINI_TELEMETRY_OTLP_ENDPOINT=http://127.0.0.1:4318",
        "GEMINI_TELEMETRY_OTLP_PROTOCOL=http",
        "GEMINI_TELEMETRY_LOG_PROMPTS=false",
        "GEMINI_TELEMETRY_USE_COLLECTOR=false",
        "GEMINI_TELEMETRY_USE_CLI_AUTH=false",
        "GEMINI_TELEMETRY_OTLP_HEADERS=x-usage-project=acme",
    ] {
        assert!(stdout.lines().any(|line| line == wanted), "{wanted} missing from {stdout}");
    }
    let (ok, stdout, stderr) = home.run(&["exec", gemini]);
    assert!(ok, "{stderr}");
    assert!(stdout.lines().any(|line| line == "GEMINI_TELEMETRY_OTLP_HEADERS=x-usage-project="), "{stdout}");

    let inherited = home
        .command(home.path(), &["exec", gemini])
        .env("GEMINI_TELEMETRY_OUTFILE", "/tmp/x")
        .env("GEMINI_TELEMETRY_USE_COLLECTOR", "true")
        .env("GEMINI_TELEMETRY_USE_CLI_AUTH", "true")
        .output()
        .unwrap();
    let stdout = String::from_utf8(inherited.stdout).unwrap();
    assert!(
        stdout.lines().any(|line| line == "GEMINI_TELEMETRY_OUTFILE="),
        "an inherited outfile is turned off: {stdout}"
    );
    for wanted in ["GEMINI_TELEMETRY_USE_COLLECTOR=false", "GEMINI_TELEMETRY_USE_CLI_AUTH=false"] {
        assert!(stdout.lines().any(|line| line == wanted), "an inherited {wanted} is overridden: {stdout}");
    }
}

const OLD_CONFIG_DIR: &str = ".config/ai-usage-ledger";
const OLD_STATE_DIR: &str = ".local/state/ai-usage-ledger";
#[cfg(target_os = "macos")]
const OLD_PLIST: &str = "Library/LaunchAgents/com.github.niklaserik.usage-agent.plist";

fn write_fixture(home: &Home, path: &str, text: &str) -> PathBuf {
    let path = home.path().join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

fn write_executable(home: &Home, path: &str, script: &str) -> PathBuf {
    let path = write_fixture(home, path, script);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn install_fixture_binary(home: &Home) -> PathBuf {
    let path = home.path().join(".local/bin/tokenmetry");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Keep the writable executable descriptor out of this process: another test's
    // fork could inherit it before close and make exec fail with ETXTBSY on Linux.
    assert!(Command::new("/bin/cp").arg(env!("CARGO_BIN_EXE_tokenmetry")).arg(&path).status().unwrap().success());
    path
}

fn migration_command(home: &Home, exe: &Path, args: &[&str]) -> Command {
    let mut command = home.command_as(exe, home.path(), args);
    // Never delegate to a real service manager, even if a fixture is missing.
    command
        .env("PATH", format!("{0}/fake-bin:{0}/default-bin", home.path().display()))
        .env("CALLS", home.path().join("service-calls"));
    command
}

fn migration_json(home: &Home, exe: &Path, args: &[&str]) -> (bool, Value) {
    let args: Vec<_> = std::iter::once("--json").chain(args.iter().copied()).collect();
    let output = migration_command(home, exe, &args).output().unwrap();
    let report = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("missing report: {}", String::from_utf8_lossy(&output.stderr)));
    (output.status.success(), report)
}

fn legacy_definition(home: &Home, kind: tokenmetry::service::ServiceKind, config: &Path) -> String {
    use tokenmetry::service::{self, ServiceSpec};
    let text = service::render(
        kind,
        &ServiceSpec {
            exe: &home.path().join(".local/bin/usage-agent"),
            config,
            log: &home.path().join("Library/Logs/usage-agent.log"),
        },
    )
    .unwrap();
    text.replace(service::LABEL, "com.github.niklaserik.usage-agent")
}

#[cfg(target_os = "macos")]
fn write_legacy_plist(home: &Home) -> PathBuf {
    write_fixture(
        home,
        OLD_PLIST,
        &legacy_definition(
            home,
            tokenmetry::service::ServiceKind::Launchd,
            &home.path().join(OLD_CONFIG_DIR).join("agent.toml"),
        ),
    )
}

fn fake_launchd(home: &Home, stop_result: &str) {
    write_executable(
        home,
        "fake-bin/launchctl",
        &format!(
            r#"#!/bin/sh
case "$2" in
  user/*)
    printf 'Could not find service "fixture"\n' >&2
    exit 113 ;;
esac
case "$1/$2" in
  bootout/*/com.github.niklaserik.usage-agent)
    printf '%s\n' "$*" >> "$CALLS"
    /bin/rm -f "$CALLS.old"
    {stop_result} ;;
  print/*/com.github.niklaserik.usage-agent)
    if test -f "$CALLS.old"; then
      exe="$HOME/.local/bin/usage-agent"
      config="$EFFECTIVE_CONFIG"
      test -n "$config" || config="$HOME/.config/ai-usage-ledger/agent.toml"
      printf 'program = %s\narguments = {{\n%s\n--config\n%s\nrun\n}}\n' "$exe" "$exe" "$config"
      if test -n "$EFFECTIVE_HOME"; then printf 'environment = {{\nHOME => %s\n}}\n' "$EFFECTIVE_HOME"; fi
      exit 0
    fi
    printf 'Could not find service "com.github.niklaserik.usage-agent"\n' >&2
    exit 113 ;;
  print/*)
    if test -f "$CALLS.loaded"; then
      if test -n "$RUNNING_PID"; then printf '  pid = %s\n' "$RUNNING_PID"; fi
      exit 0
    fi
    printf 'Could not find service "eu.tokenmetry.agent"\n' >&2
    exit 113 ;;
  kickstart/*)
    printf '%s\n' "$*" >> "$CALLS" ;;
  bootstrap/*)
    printf '%s\n' "$*" >> "$CALLS"
    case "$3" in
      *com.github.niklaserik.usage-agent.plist) : > "$CALLS.old" ;;
      *) : > "$CALLS.loaded" ;;
    esac ;;
  *) exit 99 ;;
esac
"#
        ),
    );
}

fn queue_with_uncheckpointed_rows(home: &Home) {
    let fixture = tempfile::tempdir_in(home.path()).unwrap();
    let db = fixture.path().join("queue.sqlite");
    drop(Queue::open(&db).unwrap());
    let conn = rusqlite::Connection::open(&db).unwrap();
    // Leave all events and both pins in the WAL. Snapshot the three files while
    // this connection is idle, then let its own copy close normally.
    conn.execute_batch(
        "pragma wal_autocheckpoint = 0;
        begin;
        insert into meta values ('installation_id', 'installation-pin'), ('device_id', 'device-pin');
        with recursive event(n) as (select 1 union all select n + 1 from event where n < 3729)
        insert into events (event_id, payload, received_at)
        select printf('event-%s', n), json_object('sequence', n), '2026-12-01T00:00:00Z' from event;
        commit;",
    )
    .unwrap();
    let state = home.path().join(OLD_STATE_DIR);
    std::fs::create_dir_all(&state).unwrap();
    for file in ["queue.sqlite", "queue.sqlite-wal", "queue.sqlite-shm"] {
        std::fs::copy(fixture.path().join(file), state.join(file)).unwrap();
    }
}

fn describe_tree(home: &Home) -> Vec<PathBuf> {
    fn visit(root: &Path, dir: &Path, paths: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = entry.path();
            paths.push(path.strip_prefix(root).unwrap().to_path_buf());
            if entry.file_type().unwrap().is_dir() {
                visit(root, &path, paths);
            }
        }
    }

    let mut paths = Vec::new();
    visit(home.path(), home.path(), &mut paths);
    paths.sort();
    paths
}

#[cfg(target_os = "macos")]
#[test]
fn setup_moves_the_legacy_installation_with_wal_rows_and_both_pins() {
    let home = Home::new();
    let exe = install_fixture_binary(&home);
    let old_binary = write_executable(&home, ".local/bin/usage-agent", "#!/bin/sh\necho 'usage-agent 0.1.2'\n");
    fake_launchd(&home, "printf 'Boot-out failed: 3: No such process\\n' >&2; exit 3");
    write_fixture(&home, "service-calls.old", "");
    let plist = write_legacy_plist(&home);
    let token = write_fixture(
        &home,
        &format!("{OLD_CONFIG_DIR}/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"),
        "fake-token\n",
    );
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = format!(
        "# retain comments and spacing\nlisten = '127.0.0.1:4319'\n\
         database = '~/{OLD_STATE_DIR}/queue.sqlite' # queue\n\
         clients = ['claude', 'codex', 'gemini', 'copilot']\n\
         [server]\nurl = 'https://ledger.example'\n\
         token_file = '{}' # token\ninstallation_id = 'installation-pin'\n\
         [[projects]]\nid = 'keep'\npaths = ['~/elsewhere/ai-usage-ledger/project']\n",
        token.display()
    );
    write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), &config);
    queue_with_uncheckpointed_rows(&home);
    let fixture = "http://127.0.0.1:4319";
    let helper = format!("'{}' 'otel-headers'", old_binary.display());
    let claude = tokenmetry::launch::claude_settings("127.0.0.1:4319".parse().unwrap(), &helper);
    let copilot_path = tokenmetry::setup::vscode_settings_path(home.path(), None, cfg!(target_os = "macos"));
    let client_files = [
        write_fixture(&home, ".claude/settings.json", &claude.to_string()),
        write_fixture(
            &home,
            ".codex/config.toml",
            &tokenmetry::launch::codex_config("127.0.0.1:4319".parse().unwrap()),
        ),
        write_fixture(
            &home,
            ".gemini/settings.json",
            &json!({
                "telemetry": tokenmetry::launch::gemini_telemetry("127.0.0.1:4319".parse().unwrap())
            })
            .to_string(),
        ),
        write_fixture(
            &home,
            copilot_path.strip_prefix(home.path()).unwrap().to_str().unwrap(),
            &tokenmetry::setup::copilot_settings("127.0.0.1:4319".parse().unwrap()).to_string(),
        ),
    ];

    let (ok, doctor) = migration_json(&home, &exe, &["doctor", "--offline"]);
    assert!(!ok && doctor.to_string().contains("old installation") && doctor.to_string().contains("tokenmetry setup"));
    let before = describe_tree(&home);
    println!("Before: {before:?}");
    let setup = ["setup", "--autostart", "launchd", "--no-start"];
    let (ok, dry) = migration_json(&home, &exe, &[setup.as_slice(), &["--dry-run"]].concat());
    assert!(ok, "{dry}");
    assert_eq!(dry["migration"].as_array().unwrap().len(), 8, "{dry}");
    assert_eq!(describe_tree(&home), before);
    assert_eq!(home.read(&format!("{OLD_CONFIG_DIR}/agent.toml")), config);
    println!("Dry run: {}", dry["migration"]);

    let (ok, report) = migration_json(&home, &exe, &setup);
    assert!(ok, "{report}");
    assert_eq!(report["needsLogin"], false, "the existing token was found");
    assert!(!plist.exists());
    assert!(old_binary.exists(), "the installer leaves the legacy binary for manual removal");
    assert!(!home.path().join(OLD_CONFIG_DIR).exists() && !home.path().join(OLD_STATE_DIR).exists());
    let expected = config
        .replace(OLD_STATE_DIR, ".local/state/tokenmetry")
        .replace("'~/.local/state/tokenmetry/queue.sqlite'", "\"~/.local/state/tokenmetry/queue.sqlite\"")
        .replace(
            &format!("'{}'", token.display()),
            &format!(
                "\"{}/.config/tokenmetry/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2\"",
                std::fs::canonicalize(home.path()).unwrap().display()
            ),
        );
    assert_eq!(std::fs::read_to_string(home.config()).unwrap(), expected);
    assert_eq!(
        home.read(".config/tokenmetry/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"),
        "fake-token\n"
    );
    for path in client_files {
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains(fixture) && !text.contains("usage-agent"), "{text}");
    }
    let calls = home.read("service-calls");
    assert!(calls.lines().next().unwrap().ends_with("/com.github.niklaserik.usage-agent"), "{calls}");
    assert!(home.path().join("Library/.tokenmetry-backup-com.github.niklaserik.usage-agent.plist").is_file());
    let after = describe_tree(&home);
    println!("After: {after:?}");
    assert!(after.contains(&PathBuf::from(".local/state/tokenmetry/queue.sqlite-wal")));
    assert!(after.contains(&PathBuf::from(".local/state/tokenmetry/queue.sqlite-shm")));

    let (ok, second) = migration_json(&home, &exe, &setup);
    assert!(ok, "{second}");
    assert!(second["migration"].to_string().contains("old binary left at"));
    assert!(actions(&second).values().all(|action| action == "unchanged"), "{second}");
    assert_eq!(describe_tree(&home), after);

    println!("Second setup: {:?}", actions(&second));

    let queue = Queue::open(&home.queue()).unwrap();
    let pending = queue.pending(4000).unwrap();
    assert_eq!(pending.len(), 3729);
    for (index, event) in (1..=3729).zip(pending) {
        assert_eq!(event.event_id, format!("event-{index}"));
        assert_eq!(event.payload, json!({ "sequence": index }));
    }
    assert_eq!(queue.meta("installation_id").unwrap().as_deref(), Some("installation-pin"));
    assert_eq!(queue.meta("device_id").unwrap().as_deref(), Some("device-pin"));
    println!("Queue: 3729 unchanged pending events, installation-pin and device-pin preserved");
}

#[cfg(target_os = "macos")]
#[test]
fn setup_checks_both_destinations_before_stopping_and_preserves_data_on_failed_stop() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    let plist = write_legacy_plist(&home);
    let original = write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "# original\n");
    let queue = write_fixture(&home, &format!("{OLD_STATE_DIR}/queue.sqlite"), "old database");
    let conflict = write_fixture(&home, ".local/state/tokenmetry/existing", "keep");
    fake_launchd(&home, ": > \"$CALLS.old\"; printf 'Boot-out failed: 5: Input/output error\\n' >&2; exit 5");
    let check = |expected: &str| {
        let before = describe_tree(&home);
        let output = migration_command(&home, exe, &["setup", "--autostart", "launchd"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && stderr.contains(expected), "{stderr}");
        let mut after = describe_tree(&home);
        if expected == "stopping the old service" {
            assert!(after.contains(&PathBuf::from(".tokenmetry-migration.json")));
            after.retain(|path| path != Path::new(".tokenmetry-migration.json"));
        }
        assert_eq!(after, before);
        assert!(plist.exists() && original.exists() && queue.exists());
    };
    check("not an empty directory");
    assert!(!home.path().join("service-calls").exists());
    std::fs::remove_file(conflict).unwrap();
    write_fixture(&home, "service-calls", "");
    write_fixture(&home, "service-calls.old", "");
    check("stopping the old service");
    assert!(home.read("service-calls").starts_with("bootout gui/"));
}

#[test]
fn setup_and_doctor_report_links_targets_and_unrecognized_old_binaries() {
    let home = Home::new();
    let exe = install_fixture_binary(&home);
    fake_launchd(&home, "exit 0");
    let target = write_executable(&home, ".cargo/bin/usage-agent", "#!/bin/sh\nexit 99\n");
    let link = exe.with_file_name("usage-agent");
    std::os::unix::fs::symlink("../../.cargo/bin/usage-agent", &link).unwrap();
    let setup = ["setup", "--autostart", "launchd", "--no-start"];
    for (args, section) in [(setup.as_slice(), "migration"), (&["doctor", "--offline"][..], "checks")] {
        let (_, report) = migration_json(&home, &exe, args);
        for path in ["~/.local/bin/usage-agent", "~/.cargo/bin/usage-agent"] {
            assert!(report[section].to_string().contains(path), "{report}");
        }
    }
    assert!(link.is_symlink() && target.is_file());
    std::fs::remove_file(&link).unwrap();
    write_executable(&home, ".local/bin/usage-agent", "#!/bin/sh\necho 'usage-agent 0.1.2 unexpected'\n");
    let (ok, report) = migration_json(&home, &exe, &setup);
    assert!(ok && report["migration"].to_string().contains("old binary left"), "{report}");
    assert!(link.is_file());
    assert!(report["migration"].to_string().contains("rm -- "));
}

#[cfg(target_os = "macos")]
#[test]
fn setup_requires_an_authoritative_definition_and_waits_for_closed_queue() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "# original\n");
    let queue = write_fixture(&home, &format!("{OLD_STATE_DIR}/queue.sqlite"), "old database");
    write_fixture(&home, "service-calls.old", "");
    fake_launchd(&home, "exit 0");
    let held = std::fs::File::open(&queue).unwrap();
    let args = ["setup", "--autostart", "launchd", "--no-start"];
    let (ok, report) = migration_json(&home, exe, &args);
    assert!(!ok && report["error"].as_str().unwrap().contains("has no definition"), "{report}");
    assert!(!home.path().join("service-calls").exists());
    write_legacy_plist(&home);
    let (ok, report) = migration_json(&home, exe, &args);
    assert!(!ok && report["error"].as_str().unwrap().contains("holds a queue file open"), "{report}");
    assert!(home.read("service-calls").contains("bootout"));
    assert!(queue.exists() && !home.config().exists());
    drop(held);

    let (ok, report) = migration_json(&home, exe, &args);
    assert!(ok, "{report}");
    assert_eq!(std::fs::read(home.queue()).unwrap(), b"old database");
}

#[cfg(target_os = "macos")]
#[test]
fn setup_resumes_a_failed_second_rename_and_preserves_aliased_data_and_codex_settings() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    let alias = home.path().join("home-alias");
    std::os::unix::fs::symlink(home.path(), &alias).unwrap();
    let text = format!(
        "database = {:?}\ncodex_home = \"~/.codex\"\n[server]\nurl = \"https://ledger.example\"\ntoken_file = {:?}\n",
        alias.join(OLD_STATE_DIR).join("queue.sqlite"),
        alias.join(OLD_CONFIG_DIR).join("device-token-ledger.example-407666b5482b37ea5df955aa577d79c2")
    );
    let old_config = write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), &text);
    write_fixture(
        &home,
        &format!("{OLD_CONFIG_DIR}/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"),
        "fake-token\n",
    );
    write_fixture(&home, ".codex/config.toml", "model = \"keep-me\"\n");
    queue_with_uncheckpointed_rows(&home);
    let plist = write_legacy_plist(&home);
    let original_definition = std::fs::read_to_string(&plist).unwrap();
    write_fixture(&home, "service-calls.old", "");
    fake_launchd(&home, "/bin/mkdir -p \"$HOME/.config/tokenmetry\"; : > \"$HOME/.config/tokenmetry/blocker\"; exit 0");
    let args = ["setup", "--autostart", "launchd", "--no-start"];
    let (ok, failed) = migration_json(&home, exe, &args);
    assert!(!ok && failed["error"].as_str().unwrap().contains("journal and service backups were retained"), "{failed}");
    assert!(!plist.exists() && old_config.exists() && home.queue().exists());
    let backup = home.path().join("Library/.tokenmetry-backup-com.github.niklaserik.usage-agent.plist");
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), original_definition);
    assert!(home.path().join(".tokenmetry-migration.json").is_file());

    // A manually restarted old process would recreate its original state directory.
    // The journal must spot the unexpected layout before doing any more work.
    let recreated = write_fixture(&home, &format!("{OLD_STATE_DIR}/queue.sqlite"), "recreated by the old agent");
    let before = describe_tree(&home);
    let (ok, report) = migration_json(&home, exe, &args);
    assert!(!ok && report["error"].as_str().unwrap().contains("differs from the journal"), "{report}");
    assert_eq!(describe_tree(&home), before);
    std::fs::remove_file(recreated).unwrap();
    std::fs::remove_dir(home.path().join(OLD_STATE_DIR)).unwrap();

    std::fs::remove_file(home.path().join(".config/tokenmetry/blocker")).unwrap();
    let parked = home.queue().with_extension("preserved");
    std::fs::rename(home.queue(), &parked).unwrap();
    std::os::unix::fs::symlink(&parked, home.queue()).unwrap();
    let before = describe_tree(&home);
    let (ok, report) = migration_json(&home, exe, &args);
    assert!(!ok && report["error"].as_str().unwrap().contains("differs from the migration journal"), "{report}");
    assert_eq!(describe_tree(&home), before);
    std::fs::remove_file(home.queue()).unwrap();
    std::fs::rename(parked, home.queue()).unwrap();

    let before_checkpoint = std::fs::metadata(home.queue()).unwrap().len();
    drop(Queue::open(&home.queue()).unwrap());
    assert!(std::fs::metadata(home.queue()).unwrap().len() > before_checkpoint);

    fake_launchd(&home, "exit 0");

    let (ok, report) = migration_json(&home, exe, &args);
    assert!(ok, "{report}");
    let cfg = home.read(".config/tokenmetry/agent.toml");
    assert!(
        cfg.contains(".local/state/tokenmetry/queue.sqlite")
            && cfg.contains(".config/tokenmetry/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2")
    );
    assert!(!cfg.contains("home-alias"));
    assert_eq!(
        home.read(".config/tokenmetry/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"),
        "fake-token\n"
    );
    let codex = home.read(".codex/config.toml");
    assert!(codex.contains("model = \"keep-me\"") && codex.contains("[otel]"));
    assert_eq!(home.backups(".codex").len(), 1);
    let queue = Queue::open(&home.queue()).unwrap();
    assert_eq!(queue.pending(4000).unwrap().len(), 3729);
    assert_eq!(queue.meta("installation_id").unwrap().as_deref(), Some("installation-pin"));
    assert_eq!(queue.meta("device_id").unwrap().as_deref(), Some("device-pin"));
    assert!(!old_config.exists() && !plist.exists());
}

#[test]
fn setup_never_removes_the_old_binary_when_a_foreign_receiver_answers() {
    let home = Home::new();
    let exe = install_fixture_binary(&home);
    let old = write_executable(&home, ".local/bin/usage-agent", "#!/bin/sh\necho 'usage-agent 0.1.2'\n");
    fake_launchd(&home, "exit 0");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    write_fixture(
        &home,
        ".config/tokenmetry/agent.toml",
        &format!("listen = \"{}\"\n", listener.local_addr().unwrap()),
    );
    let sys = std::thread::spawn(move || {
        use std::io::{BufRead, Write};
        let (mut socket, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&socket).read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /healthz "));
        write!(
            socket,
            "HTTP/1.1 204 No Content\r\n{}: {}\r\nConnection: close\r\n\r\n",
            tokenmetry::receiver::HEALTH_INSTANCE_HEADER,
            tokenmetry::receiver::health_instance(std::process::id())
        )
        .unwrap();
    });

    let mut foreign = Command::new("/bin/sleep").arg("15").spawn().unwrap();
    let output = migration_command(&home, &exe, &["setup", "--autostart", "launchd"])
        .env("RUNNING_PID", foreign.id().to_string())
        .output()
        .unwrap();
    assert!(!output.status.success(), "a foreign responder cannot satisfy service startup");
    foreign.kill().unwrap();
    foreign.wait().unwrap();
    assert!(old.exists(), "setup leaves even a recognized old binary alone");
    sys.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn setup_refuses_a_symlinked_queue_before_mutation_even_after_an_unrecorded_rename() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    let old_config = write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "# original\n");
    let external = write_fixture(&home, "external.sqlite", "original data");
    let old_queue = home.path().join(OLD_STATE_DIR).join("queue.sqlite");
    std::fs::create_dir_all(old_queue.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&external, &old_queue).unwrap();
    let plist = write_legacy_plist(&home);
    fake_launchd(&home, "exit 0");
    let args = ["setup", "--autostart", "launchd", "--no-start"];
    for expected in ["is a symlink", "partial migration without a journal"] {
        let before = describe_tree(&home);
        let (ok, report) = migration_json(&home, exe, &args);
        assert!(!ok && report["error"].as_str().unwrap().contains(expected), "{report}");
        assert_eq!(describe_tree(&home), before);
        assert!(old_config.exists() && plist.exists() && external.exists());
        if old_queue.exists() {
            std::fs::rename(old_queue.parent().unwrap(), home.queue().parent().unwrap()).unwrap();
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn setup_refuses_codex_home_inside_the_old_config_before_stopping_the_agent() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "# original\n");
    let original = write_fixture(&home, &format!("{OLD_CONFIG_DIR}/codex/config.toml"), "model = 'keep-me'\n");
    write_legacy_plist(&home);
    fake_launchd(&home, "exit 0");
    let before = describe_tree(&home);
    let output = migration_command(&home, exe, &["--json", "setup", "--autostart", "launchd"])
        .env("CODEX_HOME", original.parent().unwrap())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        !output.status.success() && report["error"].as_str().unwrap().contains("point the client settings"),
        "{report}"
    );
    assert_eq!(describe_tree(&home), before);
    assert_eq!(std::fs::read_to_string(original).unwrap(), "model = 'keep-me'\n");
}

#[test]
fn setup_kickstarts_a_loaded_but_dead_launchd_job_and_reports_failure_if_still_dead() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    fake_launchd(&home, "exit 0");
    let args = ["setup", "--autostart", "launchd"];
    for expected in ["bootstrap gui/", "kickstart -k gui/"] {
        let (ok, report) = migration_json(&home, exe, &args);
        assert!(!ok && report["service"]["started"] == false, "{report}");
        assert_eq!(report["service"]["status"], "readiness_timeout");
        assert!(report["service"]["detail"].as_str().unwrap().contains("rerun"));
        assert!(home.read("service-calls").contains(expected));
    }
}

struct Agent(std::process::Child);
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_fixture_agent(home: &Home, exe: &Path, config: &Path) -> Agent {
    Agent(
        Command::new(exe)
            .args(["--config", config.to_str().unwrap(), "run"])
            .env_clear()
            .env("HOME", home.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    )
}

#[test]
fn legacy_systemd_setup_declines_then_manual_migration_preserves_queue_and_listener() {
    for fileless in [false, true] {
        exercise_manual_systemd_migration(fileless);
    }
}

fn exercise_manual_systemd_migration(fileless: bool) {
    use std::os::unix::fs::MetadataExt;

    let home = Home::new();
    let exe = install_fixture_binary(&home);
    let systemctl = write_executable(
        &home,
        "fake-bin/systemctl",
        r#"#!/bin/sh
test "$1" = --user || exit 99
if test "$*" = '--user show -p ExecStart -p MainPID usage-agent.service'; then
  test -f "$CALLS.active" || exit 1
  printf 'ExecStart={ path=%s ; argv[]=%s --config %s run ; }\nMainPID=%s\n' \
    "$AGENT_EXE" "$AGENT_EXE" "$FILELESS_CONFIG" "$FILELESS_PID"
  exit 0
fi
case "$2/$3/$4" in
  show/*/usage-agent.service)
    if test -f "$CALLS.disconnected"; then
      printf 'Failed to connect to bus\n' >&2
      exit 1
    fi
    if test -f "$CALLS.invalid"; then
      printf 'LoadState=not-found\nActiveState=inactive\nMainPID=invalid\n'
      exit 0
    fi
    if test -f "$CALLS.active" || test -f "$HOME/.config/systemd/user/usage-agent.service"; then
      if test -f "$CALLS.active"; then state=active; else state=inactive; fi
      printf 'LoadState=loaded\nActiveState=%s\nMainPID=%s\n' "$state" "${FILELESS_PID:-0}"
    else
      printf 'LoadState=not-found\nActiveState=inactive\nMainPID=0\n'
    fi ;;
  show/*/tokenmetry.service)
    printf 'LoadState=loaded\nActiveState=active\nMainPID=%s\n' "$RUNNING_PID" ;;
  disable/--now/usage-agent.service)
    printf 'disabled\n' >> "$CALLS"
    /bin/rm -f "$CALLS.active" ;;
  stop/usage-agent.service/)
    test ! -f "$HOME/.config/systemd/user/usage-agent.service" || exit 99
    printf 'stopped\n' >> "$CALLS"
    /bin/rm -f "$CALLS.active" ;;
  daemon-reload//) exit 0 ;;
  try-restart/tokenmetry.service/) exit 0 ;;
  enable/--now/tokenmetry.service) printf 'enabled\n' >> "$CALLS" ;;
  *) exit 99 ;;
esac
"#,
    );
    let args = ["setup", "--autostart", "systemd", "--no-start"];
    let manual = "manual steps at https://tokenmetry.eu/migrate";
    assert!(migration_json(&home, &exe, &["setup", "--autostart", "systemd", "--dry-run"]).0);
    for (flag, reason) in [("disconnected", "Failed to connect to bus"), ("invalid", "invalid systemd MainPID")] {
        let flag = write_fixture(&home, &format!("service-calls.{flag}"), "");
        let before = describe_tree(&home);
        let (ok, report) = migration_json(&home, &exe, &args);
        assert!(
            !ok && report.to_string().contains("state is unknown") && report.to_string().contains(reason),
            "{report}"
        );
        if cfg!(target_os = "linux") {
            let (ok, report) = migration_json(&home, &exe, &["doctor", "--offline"]);
            assert!(
                !ok && report.to_string().contains("state is unknown") && report.to_string().contains(reason),
                "{report}"
            );
        }
        assert_eq!(describe_tree(&home), before);
        std::fs::remove_file(flag).unwrap();
    }

    let journal = write_fixture(&home, ".tokenmetry-migration.json", "fixture journal\n");
    let recovery = "recovery steps at https://tokenmetry.eu/migrate";
    let (ok, report) = migration_json(&home, &exe, &args);
    assert!(!ok && report.to_string().contains(recovery), "{report}");
    if cfg!(target_os = "linux") {
        let (ok, report) = migration_json(&home, &exe, &["doctor", "--offline"]);
        assert!(!ok && report.to_string().contains(recovery), "{report}");
        assert!(!report.to_string().contains("run `tokenmetry setup`"), "{report}");
    }
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), "fixture journal\n");
    std::fs::remove_file(journal).unwrap();

    let active = write_fixture(&home, "service-calls.active", "");
    let (ok, report) = migration_json(&home, &exe, &args);
    assert!(!ok && report.to_string().contains(manual), "{report}");
    if cfg!(target_os = "linux") {
        let (ok, report) = migration_json(&home, &exe, &["doctor", "--offline"]);
        assert!(!ok && report.to_string().contains(manual), "{report}");
        let (ok, report) = migration_json(&home, &exe, &["setup", "--autostart", "launchd", "--no-start"]);
        assert!(!ok && report.to_string().contains(manual), "{report}");
    }
    std::fs::remove_file(&active).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = listener.local_addr().unwrap();
    drop(listener);
    let old_config = write_fixture(
        &home,
        &format!("{OLD_CONFIG_DIR}/agent.toml"),
        &format!(
            "listen = '{listen}'\ndatabase = '~/{OLD_STATE_DIR}/queue.sqlite'\n[server]\nurl = 'http://127.0.0.1:1'\ntoken_file = '~/{OLD_CONFIG_DIR}/device-token'\n"
        ),
    );
    write_fixture(&home, &format!("{OLD_CONFIG_DIR}/device-token"), "manual-fixture-token\n");
    std::fs::set_permissions(old_config.with_file_name("device-token"), std::fs::Permissions::from_mode(0o600))
        .unwrap();
    queue_with_uncheckpointed_rows(&home);
    let before = describe_tree(&home);
    let (ok, report) = migration_json(&home, &exe, &args);
    assert!(!ok && report.to_string().contains(manual), "{report}");
    assert_eq!(describe_tree(&home), before);

    let unit_path = home.path().join(".config/systemd/user/usage-agent.service");
    if !fileless {
        let definition = legacy_definition(&home, tokenmetry::service::ServiceKind::Systemd, &old_config);
        write_fixture(&home, ".config/systemd/user/usage-agent.service", &definition);
    }
    let old_binary = write_executable(&home, ".local/bin/usage-agent", "#!/bin/sh\nexit 0\n");
    write_fixture(&home, "service-calls.active", "");
    let before = describe_tree(&home);
    let (ok, report) = migration_json(&home, &exe, &args);
    assert!(!ok && report.to_string().contains(manual), "{report}");
    if !fileless || cfg!(target_os = "linux") {
        let (ok, report) = migration_json(&home, &exe, &["doctor", "--offline"]);
        assert!(!ok && report.to_string().contains(manual), "{report}");
    }
    assert_eq!(describe_tree(&home), before);
    let calls = home.path().join("service-calls");
    assert!(!calls.exists());
    assert!(!home.path().join(".tokenmetry-migration.json").exists());

    let manager = |args: &[&str]| {
        let mut command = Command::new(&systemctl);
        command
            .args(args)
            .env("HOME", home.path())
            .env("CALLS", &calls)
            .env("AGENT_EXE", &exe)
            .env("FILELESS_CONFIG", &old_config);
        command
    };
    let old_queue = home.path().join(OLD_STATE_DIR).join("queue.sqlite");
    let identity = |path: &Path| {
        let metadata = std::fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let config_identity = identity(&old_config);
    let queue_identity = identity(&old_queue);
    if fileless {
        let mut old_agent = run_fixture_agent(&home, &exe, &old_config);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::net::TcpStream::connect(listen).is_err() {
            assert!(old_agent.0.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pid = old_agent.0.id().to_string();
        let loaded = manager(&["--user", "show", "-p", "ExecStart", "-p", "MainPID", "usage-agent.service"])
            .env("FILELESS_PID", &pid)
            .output()
            .unwrap();
        assert!(loaded.status.success());
        let loaded = String::from_utf8(loaded.stdout).unwrap();
        assert!(loaded.contains(old_config.to_str().unwrap()) && loaded.contains(&format!("MainPID={pid}")));
        #[cfg(target_os = "linux")]
        {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
            assert!(cmdline.split(|&byte| byte == 0).any(|arg| arg == old_config.as_os_str().as_encoded_bytes()));
        }
        assert!(!unit_path.exists());
        assert!(manager(&["--user", "stop", "usage-agent.service"]).output().unwrap().status.success());
        old_agent.0.kill().unwrap();
        old_agent.0.wait().unwrap();
        assert!(old_agent.0.try_wait().unwrap().is_some(), "the inspected process exited before moving the queue");
    } else {
        assert!(manager(&["--user", "disable", "--now", "usage-agent.service"]).output().unwrap().status.success());
    }
    let state = manager(&["--user", "show", "--property=LoadState,ActiveState,MainPID", "usage-agent.service"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&state.stdout).contains("ActiveState=inactive\nMainPID=0"));
    let backup = tempfile::tempdir_in(home.path()).unwrap();
    for source in [OLD_CONFIG_DIR, OLD_STATE_DIR] {
        let source = home.path().join(source);
        let destination = backup.path().join(source.parent().unwrap().file_name().unwrap());
        assert!(Command::new("/bin/cp").arg("-pR").arg(source).arg(destination).status().unwrap().success());
    }
    assert!(backup.path().join("state/queue.sqlite").is_file());
    let archived_unit = home.path().join("legacy-unit.backup");
    if !fileless {
        std::fs::rename(unit_path, &archived_unit).unwrap();
    }
    assert!(manager(&["--user", "daemon-reload"]).output().unwrap().status.success());
    let state = manager(&["--user", "show", "--property=LoadState,ActiveState,MainPID", "usage-agent.service"])
        .output()
        .unwrap();
    assert!(state.status.success() && String::from_utf8_lossy(&state.stdout).contains("LoadState=not-found"));
    std::fs::rename(home.path().join(OLD_CONFIG_DIR), home.config().parent().unwrap()).unwrap();
    std::fs::rename(home.path().join(OLD_STATE_DIR), home.queue().parent().unwrap()).unwrap();
    assert_eq!(identity(&home.config()), config_identity);
    assert_eq!(identity(&home.queue()), queue_identity);
    let config = std::fs::read_to_string(home.config())
        .unwrap()
        .replace(OLD_CONFIG_DIR, ".config/tokenmetry")
        .replace(OLD_STATE_DIR, ".local/state/tokenmetry");
    std::fs::write(home.config(), config).unwrap();
    let (ok, dry_run) = migration_json(&home, &exe, &["setup", "--autostart", "systemd", "--dry-run"]);
    assert!(ok && actions(&dry_run)["config"] == "unchanged", "{dry_run}");
    assert!(!home.path().join(".config/systemd/user/tokenmetry.service").exists());

    let agent = run_fixture_agent(&home, &exe, &home.config());
    let output = migration_command(&home, &exe, &["--json", "setup", "--autostart", "systemd"])
        .env("RUNNING_PID", agent.0.id().to_string())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success() && report["service"]["status"] == "running", "{report}");
    let (ok, status) = migration_json(&home, &exe, &["status"]);
    assert!(ok, "{status}");
    let (ok, doctor) = migration_json(&home, &exe, &["doctor", "--offline"]);
    assert!(!ok, "{doctor}");
    let checks = doctor["checks"].as_array().unwrap();
    let failed: Vec<_> = checks.iter().filter(|check| check["status"] == "fail").collect();
    assert_eq!(failed.len(), 1, "{doctor}");
    assert_eq!(failed[0]["name"], "legacy leftovers");
    assert!(failed[0]["detail"].as_str().unwrap().contains("rm -- "));
    assert!(failed[0]["detail"].as_str().unwrap().contains("~/.local/bin/usage-agent"));
    for name in ["queue", "token", "receiver"] {
        assert!(checks.iter().any(|check| check["name"] == name && check["status"] == "ok"), "{doctor}");
    }
    assert_eq!(home.read("service-calls"), if fileless { "stopped\nenabled\n" } else { "disabled\nenabled\n" });
    assert_eq!(home.read(".config/tokenmetry/device-token"), "manual-fixture-token\n");
    assert_eq!(tokenmetry::config::Config::load(&home.config()).unwrap().listen, listen);
    let queue = Queue::open(&home.queue()).unwrap();
    assert_eq!(queue.pending(4000).unwrap().len(), 3729);
    assert_eq!(queue.meta("installation_id").unwrap().as_deref(), Some("installation-pin"));
    assert_eq!(queue.meta("device_id").unwrap().as_deref(), Some("device-pin"));
    assert!(!home.path().join(".tokenmetry-migration.json").exists());
    if !fileless {
        std::fs::remove_file(archived_unit).unwrap();
    }
    std::fs::remove_file(old_binary).unwrap();
    let (ok, doctor) = migration_json(&home, &exe, &["doctor", "--offline"]);
    assert!(ok, "{doctor}");
}

#[cfg(target_os = "macos")]
#[test]
fn migrated_setup_verifies_a_real_receiver_with_spaces_or_non_ascii_paths() {
    for prefix in ["tokenmetry home ", "Åsa"] {
        let home = Home { dir: tempfile::Builder::new().prefix(prefix).tempdir().unwrap() };
        let exe = std::fs::canonicalize(install_fixture_binary(&home)).unwrap();
        let listen = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let config = format!("listen = '{listen}'\n");
        write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), &config);
        write_legacy_plist(&home);
        write_fixture(&home, "service-calls.old", "");
        fake_launchd(&home, "exit 0");
        queue_with_uncheckpointed_rows(&home);
        let alternate = write_fixture(&home, "another config.toml", &config);
        let (ok, report) = migration_json(&home, &exe, &["setup", "--autostart", "launchd", "--no-start"]);
        assert!(ok, "{report}");
        let journal = home.path().join(".tokenmetry-migration.json");
        assert!(journal.exists());
        for (path, matches) in [(alternate, false), (home.config(), true)] {
            let agent = run_fixture_agent(&home, &exe, &path);
            let output = migration_command(&home, &exe, &["--json", "setup", "--autostart", "launchd"])
                .env("RUNNING_PID", agent.0.id().to_string())
                .output()
                .unwrap();
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(output.status.success(), matches, "{report}");
            if matches {
                assert_eq!(report["service"]["status"], "running", "{report}");
            } else {
                assert!(
                    report["service"]["detail"].as_str().unwrap().contains("receiver's config differs"),
                    "{report}"
                );
            }
        }
        assert!(!journal.exists());
        assert_eq!(Queue::open(&home.queue()).unwrap().pending(10_000).unwrap().len(), 3729);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn setup_refuses_xdg_and_service_config_disagreement_before_stopping() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "listen = '127.0.0.1:4319'\n");
    write_fixture(&home, &format!("{OLD_STATE_DIR}/queue.sqlite"), "legacy database");
    let plist = write_legacy_plist(&home);
    write_fixture(&home, "service-calls.old", "");
    fake_launchd(&home, "exit 0");
    let args = ["--json", "setup", "--autostart", "launchd", "--no-start"];
    let result =
        migration_command(&home, exe, &args).env("XDG_CONFIG_HOME", home.path().join("other-config")).output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("disagrees with XDG_CONFIG_HOME"));
    let other = home.path().join("other-agent.toml");
    std::fs::write(&plist, legacy_definition(&home, tokenmetry::service::ServiceKind::Launchd, &other)).unwrap();
    let result = migration_command(&home, exe, &args).output().unwrap();
    assert!(!result.status.success());
    let json = String::from_utf8_lossy(&result.stdout);
    assert!(json.contains("uses --config") && json.contains("other-agent.toml"), "{json}");
    write_legacy_plist(&home);
    for (text, expected) in [
        ("database = '~/custom.sqlite'\n", "legacy database"),
        ("[server]\nurl = 'https://ledger.example'\ntoken_file = '~/.config/custom-token'\n", "legacy token file"),
    ] {
        write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), text);
        let result = migration_command(&home, exe, &args).output().unwrap();
        let json = String::from_utf8_lossy(&result.stdout);
        assert!(!result.status.success() && json.contains(expected), "{json}");
    }
    assert!(!home.path().join("service-calls").exists());
    assert!(!home.path().join(".tokenmetry-migration.json").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn setup_maps_a_config_only_install_to_the_future_queue() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    write_fixture(
        &home,
        &format!("{OLD_CONFIG_DIR}/agent.toml"),
        &format!("database = '~/{OLD_STATE_DIR}/queue.sqlite'\n"),
    );
    write_legacy_plist(&home);
    fake_launchd(&home, "exit 0");
    let args = ["setup", "--autostart", "launchd", "--no-start"];
    let (ok, report) = migration_json(&home, exe, &args);
    assert!(ok, "{report}");
    let config = tokenmetry::config::Config::load(&home.config()).unwrap();
    // Config::load in this test process expands its own HOME, so assert the written path.
    assert!(config.database.ends_with(".local/state/tokenmetry/queue.sqlite"));
    drop(Queue::open(&home.queue()).unwrap());
    assert!(migration_json(&home, exe, &args).0);
    assert!(!home.path().join(OLD_STATE_DIR).exists());
}

#[test]
fn setup_and_doctor_protect_the_new_executables_entire_link_chain() {
    let home = Home::new();
    let entry = install_fixture_binary(&home);
    let release = entry.with_file_name("new-release");
    std::fs::rename(&entry, &release).unwrap();
    let hop = entry.with_file_name("usage-agent");
    std::os::unix::fs::symlink("new-release", &hop).unwrap();
    std::os::unix::fs::symlink("usage-agent", &entry).unwrap();
    for args in [&["setup", "--autostart", "none"][..], &["doctor", "--offline"]] {
        let (_, report) = migration_json(&home, &entry, args);
        assert!(!report.to_string().contains(".local/bin/usage-agent"), "{report}");
    }
    assert!(hop.is_symlink() && entry.is_symlink() && release.is_file());
}

#[cfg(target_os = "macos")]
#[test]
fn rollback_restores_an_interrupted_move_and_the_prior_launchd_state() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    let config = write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "# original\n");
    let old_queue = write_fixture(&home, &format!("{OLD_STATE_DIR}/queue.sqlite"), "preserved queue");
    let plist = write_legacy_plist(&home);
    write_fixture(&home, "service-calls.old", "");
    fake_launchd(&home, "/bin/mkdir -p \"$HOME/.config/tokenmetry\"; : > \"$HOME/.config/tokenmetry/blocker\"; exit 0");
    let args = ["setup", "--autostart", "launchd", "--no-start"];
    assert!(!migration_json(&home, exe, &args).0);

    let journal = home.path().join(".tokenmetry-migration.json");
    let record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert_eq!(record["prior_service"][0]["loaded"], true);
    assert!(!old_queue.exists() && !plist.exists());
    for directory in record["directories"].as_array().unwrap().iter().rev() {
        let from = Path::new(directory["from"].as_str().unwrap());
        let to = Path::new(directory["to"].as_str().unwrap());
        if directory["done"] == true {
            assert!(!from.exists());
            std::fs::rename(to, from).unwrap();
        }
    }
    let (ok, report) = migration_json(&home, exe, &args);
    assert!(!ok && report["error"].as_str().unwrap().contains("https://tokenmetry.eu/migrate"), "{report}");
    let backup = &record["backups"][0];
    std::fs::rename(backup["backup"].as_str().unwrap(), backup["source"].as_str().unwrap()).unwrap();
    let result = Command::new(home.path().join("fake-bin/launchctl"))
        .args(["bootstrap", "gui/fixture", plist.to_str().unwrap()])
        .env("CALLS", home.path().join("service-calls"))
        .status()
        .unwrap();
    assert!(result.success() && home.path().join("service-calls.old").exists());
    std::fs::rename(journal, home.path().join(".tokenmetry-migration.rolled-back.json")).unwrap();
    assert_eq!(std::fs::read_to_string(config).unwrap(), "# original\n");
    assert_eq!(std::fs::read_to_string(old_queue).unwrap(), "preserved queue");
    assert!(plist.exists() && !home.path().join(".tokenmetry-migration.json").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn setup_checks_the_loaded_launchd_command_before_stopping_anything() {
    let home = Home::new();
    let exe = Path::new(env!("CARGO_BIN_EXE_tokenmetry"));
    write_fixture(&home, &format!("{OLD_CONFIG_DIR}/agent.toml"), "# original\n");
    write_fixture(&home, &format!("{OLD_STATE_DIR}/queue.sqlite"), "legacy database");
    write_legacy_plist(&home);
    write_fixture(&home, "service-calls.old", "");
    fake_launchd(&home, "exit 0");
    let before = describe_tree(&home);
    for (key, value, error) in [
        ("EFFECTIVE_CONFIG", "custom-agent.toml", "effective legacy service command"),
        ("EFFECTIVE_HOME", "different-home", "overrides HOME"),
    ] {
        let output = migration_command(&home, exe, &["--json", "setup", "--autostart", "launchd"])
            .env(key, home.path().join(value))
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(!output.status.success() && report["error"].as_str().unwrap().contains(error), "{report}");
        assert_eq!(describe_tree(&home), before);
    }
    let output = migration_command(&home, exe, &["--json", "setup", "--autostart", "launchd"])
        .env("EFFECTIVE_HOME", home.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!output.status.success() && report["error"].as_str().unwrap().contains("overrides HOME"), "{report}");
    assert_eq!(describe_tree(&home), before);
}
