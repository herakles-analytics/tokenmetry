//! Per-user service definitions that keep `tokenmetry run` alive across logins.
//!
//! Generation is pure: the CLI prints the file and the user installs it, so nothing
//! here touches launchd, systemd or the user's home directory.

use crate::config::Config;
use anyhow::{Result, bail};
use std::path::Path;

/// launchd label and systemd unit name.
pub const LABEL: &str = "eu.tokenmetry.agent";
pub const SYSTEMD_UNIT: &str = "tokenmetry.service";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Launchd,
    Systemd,
}

impl ServiceKind {
    pub fn for_this_os() -> Self {
        if cfg!(target_os = "macos") { Self::Launchd } else { Self::Systemd }
    }
}

/// What the service runs: this binary with an explicit config, so it does not depend on
/// the service manager's environment to find either.
pub struct ServiceSpec<'a> {
    pub exe: &'a Path,
    pub config: &'a Path,
    /// launchd has no journal; stdout and stderr go here.
    pub log: &'a Path,
}

pub fn render(kind: ServiceKind, spec: &ServiceSpec) -> Result<String> {
    let exe = checked(spec.exe)?;
    let config = checked(spec.config)?;
    match kind {
        ServiceKind::Launchd => Ok(launchd_plist(exe, config, checked(spec.log)?, false)),
        ServiceKind::Systemd => Ok(systemd_unit(exe, config)),
    }
}

pub(crate) fn render_background_launchd(spec: &ServiceSpec) -> Result<String> {
    Ok(launchd_plist(checked(spec.exe)?, checked(spec.config)?, checked(spec.log)?, true))
}

const BACKGROUND_SESSION: &str = "<key>LimitLoadToSessionType</key>\n  <string>Background</string>";

pub fn is_background_launchd(definition: &str) -> bool {
    definition
        .split_once("<key>LimitLoadToSessionType</key>")
        .is_some_and(|(_, value)| value.trim_start().starts_with("<string>Background</string>"))
}

pub fn only_adds_background_session(before: &str, after: &str) -> bool {
    is_background_launchd(after) && after.replacen(&format!("  {BACKGROUND_SESSION}\n"), "", 1) == before
}

/// A service manager starts the agent in its own working directory (`$HOME` for a systemd
/// user unit, `/` for launchd), so a relative data path would open a different queue or
/// token file than the one the user tested with.
pub fn require_absolute_data_paths(config: &Config) -> Result<()> {
    let token = config.server.as_ref().map(|server| ("server.token_file", server.token_file.as_path()));
    match std::iter::once(("database", config.database.as_path())).chain(token).find(|(_, path)| !path.is_absolute()) {
        Some((key, path)) => bail!("{key} {} must be absolute (or start with ~) to run as a service", path.display()),
        None => Ok(()),
    }
}

/// Paths are written verbatim into another format, so they must be absolute, valid UTF-8
/// and free of control characters that neither format can carry safely.
fn checked(path: &Path) -> Result<&str> {
    let Some(text) = path.to_str() else { bail!("{} is not valid UTF-8", path.display()) };
    if !path.is_absolute() {
        bail!("{text} must be an absolute path");
    }
    if text.chars().any(char::is_control) {
        bail!("{text:?} contains a control character");
    }
    Ok(text)
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn launchd_plist(exe: &str, config: &str, log: &str, background: bool) -> String {
    let arguments: String = [exe, "--config", config, "run"]
        .iter()
        .map(|arg| format!("    <string>{}</string>\n", xml_escape(arg)))
        .collect();
    let log = xml_escape(log);
    let session = if background { format!("  {BACKGROUND_SESSION}\n") } else { String::new() };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
{arguments}  </array>
{session}  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// systemd splits `ExecStart` itself: quote each word and escape specifiers. Variables are
/// disabled by the `:` prefix instead of `$`, because systemd resolves the executable path
/// before it would unescape a doubled dollar.
fn systemd_word(word: &str) -> String {
    let escaped = word.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    format!("\"{escaped}\"")
}

fn systemd_unit(exe: &str, config: &str) -> String {
    let command = [exe, "--config", config, "run"].map(systemd_word).join(" ");
    format!(
        "[Unit]\n\
         Description=Tokenmetry agent (local OTLP usage collector)\n\
         \n\
         [Service]\n\
         ExecStart=:{command}\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

/// Reads the exact command shape emitted by the legacy service generator.
pub(crate) fn legacy_command(kind: ServiceKind, text: &str) -> Option<[String; 4]> {
    definition_command(kind, text, "usage-agent")
}

pub fn definition_command(kind: ServiceKind, text: &str, binary: &str) -> Option<[String; 4]> {
    let args: Vec<String> = match kind {
        ServiceKind::Launchd => {
            let array = text.split_once("<key>ProgramArguments</key>")?.1.trim_start().strip_prefix("<array>")?;
            let mut array = array.split_once("</array>")?.0.trim();
            let mut args = Vec::new();
            while !array.is_empty() {
                let (raw, tail) = array.strip_prefix("<string>")?.split_once("</string>")?;
                if raw.contains('<') {
                    return None;
                }
                args.push(
                    raw.replace("&lt;", "<")
                        .replace("&gt;", ">")
                        .replace("&quot;", "\"")
                        .replace("&apos;", "'")
                        .replace("&amp;", "&"),
                );
                array = tail.trim_start();
            }
            args
        }
        ServiceKind::Systemd => {
            let mut lines = text.lines().filter_map(|line| line.strip_prefix("ExecStart="));
            let mut command = lines.next()?.strip_prefix(':')?;
            if lines.next().is_some() {
                return None;
            }
            let mut args = Vec::new();
            while !command.is_empty() {
                let (word, rest) = systemd_read_word(command)?;
                args.push(word);
                command = rest.trim_start();
            }
            args
        }
    };
    let [exe, option, path, command] = args.as_slice() else { return None };
    (Path::new(exe).is_absolute()
        && (binary.is_empty() || Path::new(exe).file_name()?.to_str()? == binary)
        && option == "--config"
        && command == "run")
        .then(|| [exe.clone(), option.clone(), path.clone(), command.clone()])
}

fn systemd_read_word(command: &str) -> Option<(String, &str)> {
    let mut chars = command.strip_prefix('"')?.chars();
    let mut word = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some((word, chars.as_str())),
            '\\' => match chars.next()? {
                ch @ ('\\' | '"') => word.push(ch),
                _ => return None,
            },
            '%' if chars.next()? == '%' => word.push('%'),
            '%' => return None,
            ch => word.push(ch),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(exe: &'a str, config: &'a str) -> ServiceSpec<'a> {
        ServiceSpec {
            exe: Path::new(exe),
            config: Path::new(config),
            log: Path::new("/Users/me/Library/Logs/agent.log"),
        }
    }

    #[test]
    fn launchd_runs_the_agent_with_its_config_and_escapes_paths() {
        let plist = render(ServiceKind::Launchd, &spec("/opt/bin/tokenmetry", "/Users/me/R&D <x>/agent.toml")).unwrap();
        assert!(plist.contains("<string>/opt/bin/tokenmetry</string>\n    <string>--config</string>"));
        assert!(plist.contains("<string>/Users/me/R&amp;D &lt;x&gt;/agent.toml</string>\n    <string>run</string>"));
        assert!(plist.contains(&format!("<string>{LABEL}</string>")));
        assert!(plist.contains("<key>SuccessfulExit</key>\n    <false/>"), "restart only after a failure");
    }

    #[test]
    fn systemd_quotes_words_and_disables_expansion() {
        let unit = render(ServiceKind::Systemd, &spec("/opt/$tools/my bin/tokenmetry", "/home/me/100%$HOME\"\\.toml"))
            .unwrap();
        let exec = unit.lines().find(|line| line.starts_with("ExecStart=")).unwrap();
        assert_eq!(
            exec, r#"ExecStart=:"/opt/$tools/my bin/tokenmetry" "--config" "/home/me/100%%$HOME\"\\.toml" "run""#,
            "a dollar stays literal in the executable path too"
        );
        assert!(unit.contains("Restart=on-failure") && unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn rejects_relative_or_unsafe_paths() {
        assert!(render(ServiceKind::Systemd, &spec("tokenmetry", "/a.toml")).is_err());
        assert!(render(ServiceKind::Launchd, &spec("/bin/tokenmetry", "/a\n.toml")).is_err());
        let relative_log = ServiceSpec { log: Path::new("agent.log"), ..spec("/bin/tokenmetry", "/a.toml") };
        assert!(render(ServiceKind::Launchd, &relative_log).is_err());
        assert!(render(ServiceKind::Systemd, &relative_log).is_ok(), "systemd logs to the journal");
    }

    #[test]
    fn refuses_relative_queue_and_token_paths() {
        let relative_queue = Config::parse("database = \"queue.sqlite\"").unwrap();
        assert!(require_absolute_data_paths(&relative_queue).unwrap_err().to_string().contains("database"));
        let relative_token = Config::parse(
            "database = \"~/q.sqlite\"\n[server]\nurl = \"https://ledger.example\"\ntoken_file = \"token\"",
        )
        .unwrap();
        assert!(require_absolute_data_paths(&relative_token).unwrap_err().to_string().contains("server.token_file"));
        let absolute =
            Config::parse("database = \"~/q.sqlite\"\n[server]\nurl = \"https://l.example\"\ntoken_file = \"/t\"");
        assert!(require_absolute_data_paths(&absolute.unwrap()).is_ok());
    }
}
