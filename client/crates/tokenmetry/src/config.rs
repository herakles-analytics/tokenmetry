//! Agent configuration file. Credentials stay in a separate token file.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Local queue (default: `~/.local/state/tokenmetry/queue.sqlite`).
    #[serde(default = "default_database")]
    pub database: PathBuf,
    pub server: Option<ServerConfig>,
    #[serde(default = "default_sync_interval")]
    pub sync_interval_secs: u64,
    #[serde(default)]
    pub projects: Vec<Project>,
    /// Codex home whose session rollouts name each Codex session's start directory
    /// (default: `$CODEX_HOME`, else `~/.codex`).
    pub codex_home: Option<PathBuf>,
    /// The clients `setup` wires and `doctor` checks (default: [`DEFAULT_CLIENTS`]).
    pub clients: Option<Vec<Client>>,
}

/// A client whose telemetry settings `setup` can point at this agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Client {
    Claude,
    Codex,
    Gemini,
    Copilot,
    OpenCode,
}

impl Client {
    pub const ALL: [Client; 5] = [Client::Claude, Client::Codex, Client::Gemini, Client::Copilot, Client::OpenCode];

    pub fn name(self) -> &'static str {
        match self {
            Client::Claude => "claude",
            Client::Codex => "codex",
            Client::Gemini => "gemini",
            Client::Copilot => "copilot",
            Client::OpenCode => "opencode",
        }
    }

    pub fn parse(name: &str) -> Result<Client> {
        match Client::ALL.into_iter().find(|client| client.name() == name) {
            Some(client) => Ok(client),
            None => bail!("unknown client {name:?}; known clients: {}", Client::ALL.map(Client::name).join(", ")),
        }
    }
}

/// The clients wired when `clients` is not set: the ones setup has always wired. GitHub
/// Copilot changes editor-wide settings and OpenCode its shared background service, so
/// each is wired only when chosen.
pub const DEFAULT_CLIENTS: [Client; 3] = [Client::Claude, Client::Codex, Client::Gemini];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub url: String,
    pub token_file: PathBuf,
    /// Expected backend identity. The first verified backend is always pinned in the queue;
    /// this value must agree with that pin and can never redirect a pinned queue.
    pub installation_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    #[serde(default)]
    pub paths: Vec<PathBuf>,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 4318))
}

fn default_sync_interval() -> u64 {
    10
}

fn default_database() -> PathBuf {
    PathBuf::from(DEFAULT_DATABASE)
}

/// The hosted ledger: the destination a new config points at unless told otherwise.
pub const CLOUD_URL: &str = "https://tokenmetry.eu";
// SHA-256 of the canonical legacy hosted destination. This only preserves local
// token-file lookup. It is never used as an endpoint or as authentication.
const LEGACY_CLOUD_DESTINATION_SHA256: &str = "f76ae3623bc5a6530033d2dcc178aeae1955423615be18c6f6afaa9760b892d8";
pub const DEFAULT_DATABASE: &str = "~/.local/state/tokenmetry/queue.sqlite";
/// Name of the credential file `login` writes next to the config.
pub const TOKEN_FILE_NAME: &str = "device-token";

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("tokenmetry").join("agent.toml"))
}

/// A destination URL in one spelling per server: lowercased scheme and host, the port
/// always explicit (80 or 443 by default) and the path without trailing slashes. The path
/// and scheme are kept, so `https://h/team-a`, `https://h/team-b` and `http://h` differ.
pub fn canonical_destination(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path) = rest.find(['/', '?', '#']).map_or((rest, ""), |at| rest.split_at(at));
    let authority = authority.to_ascii_lowercase();
    // `[v6]:port` or `host:port`; a host without a port gets the scheme's default.
    let (host, port) = match authority.rfind(':') {
        Some(at) if !authority[at..].contains(']') && authority[at + 1..].bytes().all(|b| b.is_ascii_digit()) => {
            (&authority[..at], authority[at + 1..].to_string())
        }
        _ => (authority.as_str(), if scheme == "http" { "80".into() } else { "443".into() }),
    };
    let port = port.trim_start_matches('0');
    let port = if port.is_empty() { "0" } else { port };
    format!("{scheme}://{host}:{port}{}", path.trim_end_matches('/'))
}

/// Where a destination keeps its token: next to the config file, one file per server, so a
/// token issued by one server is never presented to another after the destination moves.
/// The name carries the host for people and a SHA-256 digest of the canonical destination
/// for uniqueness, so two ledgers on one host (by path, port or scheme) never share a file.
pub fn default_token_file(config_path: &Path, url: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let dir = config_path.parent().unwrap_or(Path::new("."));
    let canonical = canonical_destination(url);
    let digest = Sha256::digest(canonical.as_bytes());
    // Existing configurations at the old origin can still use their original token file.
    let digest_hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if digest_hex == LEGACY_CLOUD_DESTINATION_SHA256 {
        return dir.join(TOKEN_FILE_NAME);
    }
    let host: String = canonical
        .split_once("://")
        .map_or(canonical.as_str(), |(_, rest)| rest)
        .split([':', '/'])
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') { c } else { '_' })
        .take(64)
        .collect();
    let digest: String = digest[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    dir.join(format!("{TOKEN_FILE_NAME}-{host}-{digest}"))
}

/// The config a fresh install starts from: the cloud, with the token next to the config.
pub fn initial_text(config_path: &Path) -> String {
    let token = crate::files::tilde(&default_token_file(config_path, CLOUD_URL));
    format!(
        "# tokenmetry configuration. Change it with `tokenmetry config set`.\n\
         \n\
         [server]\n\
         url = \"{CLOUD_URL}\"\n\
         token_file = {}\n",
        toml_string(&token)
    )
}

/// A TOML basic string; paths may contain quotes or backslashes.
pub fn toml_string(value: &str) -> String {
    toml_edit::Value::from(value).to_string().trim().to_string()
}

pub fn validate_url(url: &str) -> Result<String> {
    let url = url.trim_end_matches('/');
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"));
    match rest {
        Some(host) if !host.is_empty() && !url.chars().any(|c| c.is_whitespace() || c.is_control()) => {
            Ok(url.to_string())
        }
        _ => bail!("server.url must be an http(s) URL"),
    }
}

/// `cloud`, `none` or the configured URL, as `config get destination` shows it.
pub fn destination_name(server: Option<&ServerConfig>) -> String {
    match server {
        None => "none".into(),
        Some(server) if server.url == CLOUD_URL => "cloud".into(),
        Some(server) => server.url.clone(),
    }
}

pub fn is_valid_project_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.len() <= 100
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Replaces a leading `~` with `$HOME`.
pub fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut config: Config = toml::from_str(text).context("parsing agent config")?;
        config.database = expand_home(&config.database);
        if let Some(server) = config.server.as_mut() {
            server.token_file = expand_home(&server.token_file);
            server.url = validate_url(&server.url)?;
        }
        config.codex_home = config.codex_home.map(|home| expand_home(&home));
        for project in config.projects.iter_mut() {
            project.paths = project.paths.iter().map(|p| expand_home(p)).collect();
        }
        config.validate()?;
        Ok(config)
    }

    /// Codex's home directory: `codex_home`, else `$CODEX_HOME`, else `~/.codex`.
    pub fn codex_home_dir(&self) -> Option<PathBuf> {
        self.codex_home
            .clone()
            .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
    }

    /// The chosen clients, else the defaults.
    pub fn clients(&self) -> Vec<Client> {
        self.clients.clone().unwrap_or_else(|| DEFAULT_CLIENTS.to_vec())
    }

    pub fn uses(&self, client: Client) -> bool {
        self.clients().contains(&client)
    }

    /// Where Codex writes session rollouts, if it can be determined.
    pub fn codex_sessions_dir(&self) -> Option<PathBuf> {
        Some(self.codex_home_dir()?.join("sessions"))
    }

    fn validate(&self) -> Result<()> {
        if !self.listen.ip().is_loopback() {
            bail!("listen must be a loopback address; the receiver is not meant to be reachable from the network");
        }
        if let Some(home) = self.codex_home.as_ref().filter(|home| !home.is_absolute()) {
            bail!("codex_home {} must be absolute (or start with ~)", home.display());
        }
        let mut chosen = HashSet::new();
        if let Some(client) = self.clients.iter().flatten().find(|client| !chosen.insert(**client)) {
            bail!("client {:?} is listed twice in clients", client.name());
        }
        let mut seen = HashSet::new();
        for project in &self.projects {
            if !is_valid_project_id(&project.id) {
                bail!("invalid project id {:?}: use lowercase letters, digits, '.', '_' or '-'", project.id);
            }
            if !seen.insert(project.id.as_str()) {
                bail!("duplicate project id {:?}", project.id);
            }
            if let Some(relative) = project.paths.iter().find(|p| !p.is_absolute()) {
                bail!("project {:?} path {} must be absolute", project.id, relative.display());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_loopback_listener() {
        let err = Config::parse("listen = \"0.0.0.0:4318\"\ndatabase = \"/tmp/a.sqlite\"").unwrap_err();
        assert!(err.to_string().contains("loopback"));
    }

    #[test]
    fn codex_home_is_expanded_and_must_be_absolute() {
        assert!(Config::parse("database = \"/tmp/a\"\ncodex_home = \"codex\"").is_err());
        let config = Config::parse("database = \"/tmp/a\"\ncodex_home = \"/opt/codex\"").unwrap();
        assert_eq!(config.codex_sessions_dir(), Some(PathBuf::from("/opt/codex/sessions")));
    }

    #[test]
    fn clients_default_to_the_ones_setup_always_wired_and_copilot_and_opencode_are_opt_in() {
        let config = Config::parse("database = \"/tmp/a\"").unwrap();
        assert_eq!(config.clients(), DEFAULT_CLIENTS.to_vec());
        assert!(!config.uses(Client::Copilot) && !config.uses(Client::OpenCode));
        let config = Config::parse("database = \"/tmp/a\"\nclients = [\"claude\", \"copilot\"]").unwrap();
        assert_eq!(config.clients(), vec![Client::Claude, Client::Copilot]);
        assert!(config.uses(Client::Copilot) && !config.uses(Client::Gemini));
        assert!(Config::parse("clients = []").unwrap().clients().is_empty());
        assert!(Config::parse("clients = [\"claude\", \"claude\"]").is_err(), "duplicate");
        assert!(Config::parse("clients = [\"vim\"]").is_err(), "unknown");
        assert_eq!(Config::parse("clients = [\"opencode\"]").unwrap().clients(), vec![Client::OpenCode]);
        assert!(Client::parse("Copilot").is_err() && Client::parse("copilot").is_ok());
    }

    #[test]
    fn rejects_invalid_and_duplicate_project_ids() {
        let invalid = "database = \"/tmp/a\"\n[[projects]]\nid = \"Acme Web\"";
        assert!(Config::parse(invalid).is_err());
        let duplicate = "database = \"/tmp/a\"\n[[projects]]\nid = \"a\"\n[[projects]]\nid = \"a\"";
        assert!(Config::parse(duplicate).is_err());
    }

    #[test]
    fn parses_projects_and_trims_server_url() {
        let config = Config::parse(
            "database = \"/tmp/a\"\n[server]\nurl = \"http://127.0.0.1:8080/\"\ntoken_file = \"/tmp/t\"\n[[projects]]\nid = \"acme-web\"\npaths = [\"/src/acme\"]",
        )
        .unwrap();
        assert_eq!(config.server.unwrap().url, "http://127.0.0.1:8080");
        assert_eq!(config.projects[0].paths[0], PathBuf::from("/src/acme"));
        assert_eq!(config.listen, default_listen());
    }

    #[test]
    fn the_initial_config_points_at_the_cloud_with_a_default_queue() {
        let config = Config::parse(&initial_text(Path::new("/etc/it's \"cfg\"/agent.toml"))).unwrap();
        let server = config.server.unwrap();
        assert_eq!(server.url, CLOUD_URL);
        assert_eq!(server.token_file, default_token_file(Path::new("/etc/it's \"cfg\"/agent.toml"), CLOUD_URL));
        assert!(config.database.ends_with(".local/state/tokenmetry/queue.sqlite"));
        assert_eq!(destination_name(None), "none");
    }

    #[test]
    fn each_destination_has_its_own_token_file() {
        let config = Path::new("/cfg/agent.toml");
        assert_eq!(
            default_token_file(config, CLOUD_URL),
            PathBuf::from("/cfg/device-token-tokenmetry.eu-1eb6a812fcd033b419e84a55bdae0b97")
        );
        let file = |url: &str| default_token_file(config, url).file_name().unwrap().to_str().unwrap().to_string();
        let team_a = file("https://ledger.example/team-a");
        assert!(team_a.starts_with("device-token-ledger.example-") && team_a.len() == 13 + 15 + 32, "{team_a}");
        let distinct = [
            team_a.clone(),
            file("https://ledger.example/team-b"),
            file("http://ledger.example/team-a"),
            file("https://ledger.example:8443/team-a"),
            file("https://ledger.example"),
        ];
        let unique: HashSet<&String> = distinct.iter().collect();
        assert_eq!(unique.len(), distinct.len(), "path, scheme and port each get their own file: {distinct:?}");
        for same in [
            "https://LEDGER.example/team-a/",
            "https://ledger.example:443/team-a",
            "https://ledger.example:0443/team-a",
        ] {
            assert_eq!(file(same), team_a, "{same} is the same destination");
        }
        assert_eq!(file("http://ledger.example"), file("http://ledger.example:80"));
    }

    #[test]
    fn canonical_destinations_keep_scheme_port_and_path() {
        assert_eq!(canonical_destination("https://Ledger.Example/Base/"), "https://ledger.example:443/Base");
        assert_eq!(canonical_destination("http://ledger.example"), "http://ledger.example:80");
        assert_eq!(canonical_destination("http://[::1]:8080/x"), "http://[::1]:8080/x");
        assert_eq!(canonical_destination("https://[::1]"), "https://[::1]:443");
    }

    #[test]
    fn urls_need_a_scheme_and_a_host() {
        assert_eq!(validate_url("https://ledger.example/").unwrap(), "https://ledger.example");
        for bad in ["ledger.example", "https://", "ftp://x", "https://a b"] {
            assert!(validate_url(bad).is_err(), "{bad}");
        }
    }
}
