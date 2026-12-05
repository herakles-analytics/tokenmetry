//! Runs the real setup path in a disposable subprocess, killed at each durable boundary.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command as Process, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use tokenmetry::service::ServiceKind;

#[test]
fn setup_child() {
    if std::env::var_os("TOKENMETRY_FIXTURE_CHILD").is_none() {
        return;
    }
    let path = config_path(None).unwrap();
    if std::env::var("TOKENMETRY_TEST_INTERRUPT").as_deref() == Ok("login") {
        let config = Config::load(&path).unwrap();
        let base = format!("http://{}", config.listen);
        runtime()
            .unwrap()
            .block_on(login(
                &config,
                Some(format!("{base}/code")),
                Some(format!("{base}/token")),
                true,
                Ui { json: true, yes: true },
            ))
            .unwrap();
        return;
    }
    let options = SetupOptions {
        dry_run: false,
        clients: None,
        claude: true,
        codex: true,
        gemini: true,
        autostart: Some(Autostart::Launchd),
        start: true,
    };
    let outcome = setup_command(&path, &options, Ui { json: true, yes: true }).unwrap();
    if !outcome.ok {
        eprintln!("{}", outcome.json);
        std::process::exit(1);
    }
}

fn write(home: &Path, relative: &str, body: &str) -> PathBuf {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    path
}

fn legacy_fixture(
    home: &Path,
    listen: std::net::SocketAddr,
    cargo_link: bool,
    database: &Mutex<PathBuf>,
) -> Vec<(String, Value)> {
    *database.lock().unwrap() = home.join(".local/state/tokenmetry/queue.sqlite");
    let name = home.file_name().unwrap().to_str().unwrap();
    let background = name.starts_with("development");
    let token_name =
        if background { "device-token" } else { "device-token-ledger.example-407666b5482b37ea5df955aa577d79c2" };
    if background {
        write(home, "background", "");
        if name != "development-unloaded" {
            write(home, "headless", "");
        }
    }
    let config = write(
        home,
        ".config/ai-usage-ledger/agent.toml",
        &format!(
            "listen = \"{listen}\"\ndatabase = \"~/.local/state/ai-usage-ledger/queue.sqlite\"\n[server]\nurl = \"https://ledger.example\"\ntoken_file = \"~/.config/ai-usage-ledger/{token_name}\"\n"
        ),
    );
    let token = write(home, &format!(".config/ai-usage-ledger/{token_name}"), "fixture-token\n");
    std::fs::set_permissions(token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old =
        write(home, if cargo_link { ".cargo/bin/usage-agent" } else { ".local/bin/usage-agent" }, "fixture binary");
    let exe = home.join(".local/bin/usage-agent");
    if cargo_link {
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old, &exe).unwrap();
    }
    let mut definition = service::render(
        ServiceKind::Launchd,
        &ServiceSpec { exe: &exe, config: &config, log: &home.join("Library/Logs/usage-agent.log") },
    )
    .unwrap()
    .replace(service::LABEL, "com.github.niklaserik.usage-agent");
    if background {
        definition = definition.replace(
            "<key>RunAtLoad</key>",
            "<key>LimitLoadToSessionType</key>\n\t<string>Background</string>\n  <key>RunAtLoad</key>",
        );
    }
    write(home, "Library/LaunchAgents/com.github.niklaserik.usage-agent.plist", &definition);
    if name != "development-unloaded" {
        write(home, "old-loaded", "");
    }
    let launcher = write(
        home,
        "fake-bin/launchctl",
        r#"#!/bin/sh
case "$2" in
  gui/*)
    if test -f "$HOME/headless"; then
      printf 'Could not find domain for user gui: fixture\n' >&2
      exit 112
    elif test "$1" = print && test -f "$HOME/background"; then
      printf 'Could not find service "fixture"\n' >&2
      exit 113
    fi ;;
  user/*)
    if ! test -f "$HOME/background"; then
      printf 'Could not find service "fixture"\n' >&2
      exit 113
    fi ;;
esac
case "$1/$2" in
  print/*/com.github.niklaserik.usage-agent)
    if test -f "$HOME/old-loaded"; then
      exe="$HOME/.local/bin/usage-agent"
      config="${EFFECTIVE_CONFIG:-$HOME/.config/ai-usage-ledger/agent.toml}"
      printf 'program = %s\narguments = {\n%s\n--config\n%s\nrun\n}\n' "$exe" "$exe" "$config"
      exit 0
    fi
    printf 'Could not find service "com.github.niklaserik.usage-agent"\n' >&2
    exit 113 ;;
  bootout/*/com.github.niklaserik.usage-agent) /bin/rm -f "$HOME/old-loaded" ;;
  print/*)
    if ! test -f "$HOME/new-loaded"; then
      printf 'Could not find service "eu.tokenmetry.agent"\n' >&2
      exit 113
    fi
    printf '  pid = %s\n' "$MANAGER_PID" ;;
  bootstrap/*)
    case "$3" in
      *com.github.niklaserik.usage-agent.plist) : > "$HOME/old-loaded"; exit 0 ;;
    esac
    if test -f "$HOME/fail-bootstrap"; then exit 71; fi
    if test -f "$HOME/background"; then
      case "$2" in user/*) ;; *) exit 73 ;; esac
      /usr/bin/grep -q '<key>LimitLoadToSessionType</key>' "$3" || exit 72
    fi
    : > "$HOME/new-loaded" ;;
  *) exit 99 ;;
esac
"#,
    );
    std::fs::set_permissions(launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut queue = Queue::open(&home.join(".local/state/ai-usage-ledger/queue.sqlite")).unwrap();
    let request = serde_json::from_str(include_str!("../tests/fixtures/claude-logs.json")).unwrap();
    let events = tokenmetry::otlp::extract(&request, chrono::Utc::now(), &[], None).events;
    assert!(!events.is_empty());
    queue.enqueue(&events, 0).unwrap();
    queue.set_meta(sync::INSTALLATION_META_KEY, "installation-fixture").unwrap();
    queue.set_meta(sync::DEVICE_META_KEY, "device-fixture").unwrap();
    pending(&queue)
}

fn pending(queue: &Queue) -> Vec<(String, Value)> {
    queue.pending(10_000).unwrap().into_iter().map(|event| (event.event_id, event.payload)).collect()
}

fn run_child(home: &Path, step: &str) -> Output {
    Process::new(std::env::current_exe().unwrap())
        .args(["--exact", "setup_interruptions::setup_child", "--nocapture"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", home.join("fake-bin"))
        .env("MANAGER_PID", std::process::id().to_string())
        .env("TOKENMETRY_FIXTURE_CHILD", "1")
        .env("TOKENMETRY_TEST_INTERRUPT", step)
        .output()
        .unwrap()
}

fn health_fixture(
    listener: TcpListener,
    done: &AtomicBool,
    ready: &AtomicBool,
    changing_instance: &AtomicBool,
    database: &Mutex<PathBuf>,
) {
    listener.set_nonblocking(true).unwrap();
    let identity = receiver::health_instance(std::process::id());
    let prefix = identity.rsplit_once('/').unwrap().0;
    let mut sequence = 0u128;
    while !done.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut stream = BufReader::new(socket);
                let mut request = String::new();
                stream.read_line(&mut request).unwrap();
                if request.starts_with("POST /code ") || request.starts_with("POST /token ") {
                    let body = if request.starts_with("POST /code ") {
                        r#"{"device_code":"fixture-device-code","user_code":"WDJB-MJHT","verification_uri":"https://ledger.example/device","expires_in":120,"interval":1}"#
                    } else {
                        r#"{"access_token":"replacement-device-token","token_type":"Bearer"}"#
                    };
                    write!(stream.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    continue;
                }
                assert!(request.starts_with("GET /healthz "));
                if !ready.load(Ordering::Relaxed) {
                    stream
                        .get_mut()
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n")
                        .unwrap();
                    continue;
                }
                sequence += 1;
                let reported = if changing_instance.load(Ordering::Relaxed) {
                    format!("{prefix}/{sequence:032x}")
                } else {
                    identity.clone()
                };
                let queue_path = database.lock().unwrap();
                let config_path = queue_path.ancestors().nth(4).unwrap().join(".config/tokenmetry/agent.toml");
                let config = receiver::path_header(&config_path).unwrap_or_default();
                let executable = receiver::path_header(&std::env::current_exe().unwrap()).unwrap();
                let database = receiver::path_header(&queue_path).unwrap_or_default();
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 204 No Content\r\n{}: {reported}\r\n{}: {database}\r\n{}: {config}\r\n{}: {executable}\r\nConnection: close\r\n\r\n",
                    receiver::HEALTH_INSTANCE_HEADER,
                    receiver::HEALTH_DATABASE_HEADER,
                    receiver::HEALTH_CONFIG_HEADER,
                    receiver::HEALTH_EXECUTABLE_HEADER,
                )
                .unwrap();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(error) => panic!("health fixture: {error}"),
        }
    }
}

fn assert_queue(queue: &Queue, expected: &[(String, Value)]) {
    assert_eq!(pending(queue), expected);
    assert_eq!(queue.meta(sync::INSTALLATION_META_KEY).unwrap().as_deref(), Some("installation-fixture"));
    assert_eq!(queue.meta(sync::DEVICE_META_KEY).unwrap().as_deref(), Some("device-fixture"));
}

fn fail_bootstrap(home: &Path) -> PathBuf {
    write(home, "fail-bootstrap", "");
    let failed = run_child(home, "");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("start_failed"), "{failed:?}");
    let report: Value = serde_json::from_slice(&failed.stderr).unwrap();
    assert_eq!(report["needsLogin"], false, "{report}");
    let journal = home.join(".tokenmetry-migration.json");
    let record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert_eq!(record["awaiting_startup"], true);
    assert!(record["directories"].as_array().unwrap().iter().all(|directory| directory["done"] == true));
    journal
}

fn rollback_after_failed_bootstrap(home: &Path, journal: &Path) {
    let record: Value = serde_json::from_slice(&std::fs::read(journal).unwrap()).unwrap();
    for directory in record["directories"].as_array().unwrap().iter().rev() {
        std::fs::rename(directory["to"].as_str().unwrap(), directory["from"].as_str().unwrap()).unwrap();
    }
    let legacy_dir = home.join(".config/ai-usage-ledger");
    let config_backup = std::fs::read_dir(&legacy_dir)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("agent.toml.bak-"))
        .unwrap();
    std::fs::copy(config_backup.path(), legacy_dir.join("agent.toml")).unwrap();
    std::fs::rename(
        home.join("Library/LaunchAgents/eu.tokenmetry.agent.plist"),
        home.join("Library/failed-tokenmetry.plist"),
    )
    .unwrap();
    for entry in record["client_files"].as_array().unwrap() {
        let path = entry["path"].as_str().unwrap();
        if let Some(backup) = entry["backup"].as_str() {
            std::fs::copy(backup, path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    let backup = &record["backups"][0];
    let source = backup["source"].as_str().unwrap();
    std::fs::rename(backup["backup"].as_str().unwrap(), source).unwrap();
    assert_eq!(record["prior_service"][0]["loaded"], true);
    assert!(
        Process::new(home.join("fake-bin/launchctl"))
            .env("HOME", home)
            .args(["bootstrap", "gui/fixture", source])
            .status()
            .unwrap()
            .success()
    );
    assert!(home.join("old-loaded").is_file());
    std::fs::rename(journal, home.join(".tokenmetry-migration.rolled-back.json")).unwrap();
}

fn after_bootstrap_delay(marker: &Path, flag: &AtomicBool, value: bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !marker.exists() {
        assert!(std::time::Instant::now() < deadline, "fixture did not bootstrap the new job");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(1500));
    flag.store(value, Ordering::Relaxed);
}

#[test]
fn every_interruption_can_resume_and_all_three_mac_layouts_migrate() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = listener.local_addr().unwrap();
    let done = AtomicBool::new(false);
    let ready = AtomicBool::new(true);
    let changing_instance = AtomicBool::new(false);
    let database = Mutex::new(PathBuf::new());
    std::thread::scope(|scope| {
        let server = scope.spawn(|| health_fixture(listener, &done, &ready, &changing_instance, &database));
        let result = std::panic::catch_unwind(|| {
            for (step, directory, cargo_link) in [
                ("journal", "journal", false),
                ("stop", "stop", false),
                ("service backup", "service-backup", false),
                ("first rename", "first-rename", false),
                ("second rename", "second-rename", false),
                ("config rewrite", "config-rewrite", false),
                ("client rewrites", "client-rewrites", false),
                ("new definition", "new-definition", false),
                ("new service start", "start", false),
                ("", "standard-mac", false),
                ("", "development", false),
                ("stop", "development-stop", false),
                ("", "development-unloaded", false),
                ("", "cargo-link-mac", true),
            ] {
                let root = tempfile::tempdir().unwrap();
                let home = root.path().join(directory);
                let expected = legacy_fixture(&home, listen, cargo_link, &database);
                if !step.is_empty() {
                    let interrupted = run_child(&home, step);
                    assert_eq!(
                        interrupted.status.signal(),
                        Some(libc::SIGKILL),
                        "{step}: {}",
                        String::from_utf8_lossy(&interrupted.stdout)
                    );
                }
                if directory == "development-stop" {
                    std::fs::remove_file(home.join("headless")).unwrap();
                }
                let held = matches!(step, "client rewrites" | "new definition")
                    .then(|| Queue::open(&home.join(".local/state/tokenmetry/queue.sqlite")).unwrap());
                let resumed = run_child(&home, "");
                assert!(
                    resumed.status.success(),
                    "{step}/{directory}: {}{}",
                    String::from_utf8_lossy(&resumed.stdout),
                    String::from_utf8_lossy(&resumed.stderr)
                );
                let queue = Queue::open(&home.join(".local/state/tokenmetry/queue.sqlite")).unwrap();
                assert_queue(&queue, &expected);
                assert!(home.join(".local/bin/usage-agent").exists());
                let expected_token = if directory.starts_with("development") {
                    "device-token"
                } else {
                    "device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"
                };
                let config_path = home.join(".config/tokenmetry/agent.toml");
                let config = std::fs::read_to_string(config_path).unwrap();
                assert!(config.contains(&format!("~/.config/tokenmetry/{expected_token}")));
                assert_eq!(
                    std::fs::read_to_string(home.join(".config/tokenmetry").join(expected_token)).unwrap(),
                    "fixture-token\n"
                );
                let plist =
                    std::fs::read_to_string(home.join("Library/LaunchAgents/eu.tokenmetry.agent.plist")).unwrap();
                assert_eq!(service::is_background_launchd(&plist), directory.starts_with("development"));
                assert!(!home.join(".tokenmetry-migration.json").exists());
                drop(held);
                println!("{step}/{directory}: completed, {} events and both pins preserved", expected.len());
            }
            let home = tempfile::tempdir().unwrap();
            let expected = legacy_fixture(home.path(), listen, false, &database);
            std::fs::remove_file(
                home.path()
                    .join(".config/ai-usage-ledger/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"),
            )
            .unwrap();
            let journal = fail_bootstrap(home.path());
            println!("bootstrap failure: journal retained after both moves");
            let queue = Queue::open(&home.path().join(".local/state/tokenmetry/queue.sqlite")).unwrap();
            let config_path = home.path().join(".config/tokenmetry/agent.toml");
            let original_config = std::fs::read_to_string(&config_path).unwrap();
            std::fs::write(&config_path, original_config.replace(&listen.to_string(), "127.0.0.1:4319")).unwrap();
            let changed_listen = run_child(home.path(), "");
            assert!(
                !changed_listen.status.success()
                    && String::from_utf8_lossy(&changed_listen.stderr).contains("listen differs from the migration"),
                "{changed_listen:?}"
            );
            std::fs::write(config_path, original_config).unwrap();
            let login = run_child(home.path(), "login");
            assert!(login.status.success(), "{login:?}");
            assert_eq!(
                std::fs::read_to_string(
                    home.path().join(".config/tokenmetry/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2")
                )
                .unwrap(),
                "replacement-device-token\n"
            );
            std::fs::remove_file(home.path().join("fail-bootstrap")).unwrap();
            let foreign = write(home.path(), ".local/state/tokenmetry/other.sqlite", "fixture");
            *database.lock().unwrap() = foreign;
            let wrong = run_child(home.path(), "");
            assert!(
                !wrong.status.success()
                    && String::from_utf8_lossy(&wrong.stderr).contains("receiver's database differs"),
                "{wrong:?}"
            );
            assert!(journal.exists());
            let expected_database = home.path().join(".local/state/tokenmetry/queue.sqlite");
            *database.lock().unwrap() = expected_database;
            let output = run_child(home.path(), "");
            assert!(output.status.success(), "{output:?}");
            assert!(!journal.exists());
            assert_queue(&queue, &expected);
            println!("bootstrap retry with the moved queue open: completed, both events and pins preserved");
            println!("login after bootstrap failure: replacement token accepted; mismatched database refused");

            let home = tempfile::tempdir().unwrap();
            let expected = legacy_fixture(home.path(), listen, false, &database);
            write(home.path(), ".codex/config.toml", "model = 'keep-me'\n");
            let journal = fail_bootstrap(home.path());
            assert!(home.path().join(".claude/settings.json").is_file());
            rollback_after_failed_bootstrap(home.path(), &journal);
            assert!(!home.path().join(".claude/settings.json").exists());
            assert_eq!(std::fs::read_to_string(home.path().join(".codex/config.toml")).unwrap(), "model = 'keep-me'\n");
            let queue = Queue::open(&home.path().join(".local/state/ai-usage-ledger/queue.sqlite")).unwrap();
            assert_queue(&queue, &expected);
            println!(
                "bootstrap rollback: restored the old job and Codex settings, removed settings created for Claude, and preserved both events and pins"
            );

            let home = tempfile::tempdir().unwrap();
            legacy_fixture(home.path(), listen, false, &database);
            std::fs::remove_dir_all(home.path().join(".local/state/ai-usage-ledger")).unwrap();
            let killed = run_child(home.path(), "new definition");
            assert_eq!(killed.status.signal(), Some(libc::SIGKILL), "{killed:?}");
            let journal = home.path().join(".tokenmetry-migration.json");
            let state: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
            assert_eq!(state["awaiting_startup"], true);
            let queue = Queue::open(&home.path().join(".local/state/tokenmetry/queue.sqlite")).unwrap();
            let output = run_child(home.path(), "");
            assert!(output.status.success() && !journal.exists(), "{output:?}");
            assert!(pending(&queue).is_empty());
            println!("config-only autoload after definition write: created queue accepted and setup completed");

            let home = tempfile::tempdir().unwrap();
            let expected = legacy_fixture(home.path(), listen, false, &database);
            ready.store(false, Ordering::Relaxed);
            let resume_at = std::time::Instant::now();
            let marker = home.path().join("new-loaded");
            let ready_flag = &ready;
            scope.spawn(move || after_bootstrap_delay(&marker, ready_flag, true));
            let output = run_child(home.path(), "");
            assert!(output.status.success(), "{output:?}");
            assert!(resume_at.elapsed() >= Duration::from_millis(1500));
            let queue = Queue::open(&home.path().join(".local/state/tokenmetry/queue.sqlite")).unwrap();
            assert_queue(&queue, &expected);
            println!("delayed receiver: setup waited for readiness and preserved both events and pins");

            let home = tempfile::tempdir().unwrap();
            let expected = legacy_fixture(home.path(), listen, false, &database);
            changing_instance.store(true, Ordering::Relaxed);
            let resume_at = std::time::Instant::now();
            let marker = home.path().join("new-loaded");
            let changing_flag = &changing_instance;
            scope.spawn(move || after_bootstrap_delay(&marker, changing_flag, false));
            let output = run_child(home.path(), "");
            assert!(output.status.success(), "{output:?}");
            assert!(
                resume_at.elapsed() >= Duration::from_millis(1500),
                "setup accepted a changing nonce for the same PID"
            );
            let queue = Queue::open(&home.path().join(".local/state/tokenmetry/queue.sqlite")).unwrap();
            assert_queue(&queue, &expected);
            println!("changing receiver instance: setup waited for two matching nonces at the same PID");
        });
        done.store(true, Ordering::Relaxed);
        server.join().unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    });
}
