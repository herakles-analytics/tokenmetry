//! The OTLP headers helper and settings generator as Claude Code runs them.

use std::path::Path;
use std::process::Command;

fn agent(cwd: &Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_tokenmetry")).args(args).current_dir(cwd).output().unwrap();
    (output.status.success(), String::from_utf8(output.stdout).unwrap())
}

fn config(dir: &Path, project_root: &Path) -> std::path::PathBuf {
    let path = dir.join("it's agent.toml");
    std::fs::write(
        &path,
        format!(
            "database = {:?}\n[[projects]]\nid = \"acme\"\npaths = [{:?}]\n",
            dir.join("queue.sqlite"),
            project_root.to_str().unwrap()
        ),
    )
    .unwrap();
    path
}

#[test]
fn headers_helper_names_the_configured_project_and_never_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("acme");
    std::fs::create_dir_all(root.join("web")).unwrap();
    let config = config(dir.path(), &root);
    let config = config.to_str().unwrap();
    assert_eq!(
        agent(&root.join("web"), &["--config", config, "otel-headers"]),
        (true, "{\"x-usage-project\":\"acme\"}\n".into())
    );
    assert_eq!(agent(dir.path(), &["--config", config, "otel-headers"]), (true, "{}\n".into()), "outside every root");
    let missing = dir.path().join("missing.toml");
    assert_eq!(agent(&root, &["--config", missing.to_str().unwrap(), "otel-headers"]), (true, "{}\n".into()));
}

#[test]
fn claude_settings_quote_the_helper_paths() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), &dir.path().join("acme"));
    let (ok, output) = agent(dir.path(), &["--config", config.to_str().unwrap(), "claude-settings"]);
    assert!(ok);
    let settings: serde_json::Value = serde_json::from_str(&output).unwrap();
    let helper = settings["otelHeadersHelper"].as_str().unwrap();
    let quoted = format!("'{}'", config.to_str().unwrap().replace('\'', "'\\''"));
    assert!(helper.ends_with(&format!("'--config' {quoted} 'otel-headers'")), "{helper}");
    let shell = Command::new("sh").arg("-c").arg(helper).current_dir(dir.path()).output().unwrap();
    assert!(shell.status.success());
    assert_eq!(String::from_utf8(shell.stdout).unwrap(), "{}\n", "the quoted command runs as written");
}

#[test]
fn service_files_run_the_agent_with_the_absolute_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap(); // the relative path resolves against the real cwd
    let config = config(&root, &root.join("acme"));
    let relative = config.file_name().unwrap().to_str().unwrap();
    let (ok, unit) = agent(dir.path(), &["--config", relative, "service-file", "--kind", "systemd"]);
    assert!(ok);
    let expected = format!("\"--config\" \"{}\" \"run\"", config.to_str().unwrap());
    assert!(unit.lines().any(|line| line.starts_with("ExecStart=") && line.ends_with(&expected)), "{unit}");

    let (ok, plist) = agent(dir.path(), &["--config", relative, "service-file", "--kind", "launchd"]);
    assert!(ok);
    assert!(plist.contains(&format!("<string>{}</string>", config.to_str().unwrap().replace('\'', "&apos;"))));
    if cfg!(target_os = "macos") {
        let path = dir.path().join("agent.plist");
        std::fs::write(&path, &plist).unwrap();
        let lint = Command::new("plutil").arg("-lint").arg(&path).output().unwrap();
        assert!(lint.status.success(), "{}", String::from_utf8_lossy(&lint.stdout));
    }

    let missing = dir.path().join("missing.toml");
    assert!(
        !agent(dir.path(), &["--config", missing.to_str().unwrap(), "service-file"]).0,
        "an unreadable config fails"
    );
    let relative_queue = root.join("relative.toml");
    std::fs::write(&relative_queue, "database = \"queue.sqlite\"\n").unwrap();
    let (ok, output) = agent(&root, &["--config", relative_queue.to_str().unwrap(), "service-file"]);
    assert!(!ok && output.is_empty(), "a queue path relative to the cwd would move under the service manager");
}
