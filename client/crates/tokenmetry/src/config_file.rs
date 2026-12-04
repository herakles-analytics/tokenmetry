//! `config get|set|unset`: reads effective values and edits the config file in place,
//! keeping its comments and layout. Every edit is validated as a whole config before it is
//! written.

use crate::config::{self, CLOUD_URL, Client, Config};
use anyhow::{Context, Result, bail};
use std::path::Path;
use toml_edit::{DocumentMut, Item, TableLike, value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// `cloud`, `none` or a self-hosted URL.
    Destination,
    ServerUrl,
    ServerTokenFile,
    ServerInstallationId,
    Listen,
    Database,
    SyncIntervalSecs,
    CodexHome,
    /// The clients setup wires, as a comma-separated list.
    Clients,
}

pub const KEYS: [(&str, Key); 9] = [
    ("destination", Key::Destination),
    ("server.url", Key::ServerUrl),
    ("server.token_file", Key::ServerTokenFile),
    ("server.installation_id", Key::ServerInstallationId),
    ("listen", Key::Listen),
    ("database", Key::Database),
    ("sync_interval_secs", Key::SyncIntervalSecs),
    ("codex_home", Key::CodexHome),
    ("clients", Key::Clients),
];

impl Key {
    pub fn parse(name: &str) -> Result<Key> {
        match KEYS.iter().find(|(known, _)| *known == name) {
            Some((_, key)) => Ok(*key),
            None => bail!(
                "unknown config key {name:?}; known keys: {}",
                KEYS.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    pub fn name(self) -> &'static str {
        KEYS.iter().find(|(_, key)| *key == self).map(|(name, _)| *name).unwrap_or_default()
    }

    /// Whether this key changes where usage is sent.
    pub fn moves_destination(self) -> bool {
        matches!(self, Key::Destination | Key::ServerUrl)
    }
}

/// The effective value, defaults included. `None` when the key is unset and has no default.
pub fn get(config: &Config, key: Key) -> Option<String> {
    let server = config.server.as_ref();
    match key {
        Key::Destination => Some(config::destination_name(server)),
        Key::ServerUrl => server.map(|s| s.url.clone()),
        Key::ServerTokenFile => server.map(|s| s.token_file.display().to_string()),
        Key::ServerInstallationId => server.and_then(|s| s.installation_id.clone()),
        Key::Listen => Some(config.listen.to_string()),
        Key::Database => Some(config.database.display().to_string()),
        Key::SyncIntervalSecs => Some(config.sync_interval_secs.to_string()),
        Key::CodexHome => config.codex_home_dir().map(|home| home.display().to_string()),
        Key::Clients => Some(clients_text(&config.clients())),
    }
}

pub fn all(config: &Config) -> serde_json::Map<String, serde_json::Value> {
    KEYS.iter()
        .map(|(name, key)| (name.to_string(), get(config, *key).map_or(serde_json::Value::Null, Into::into)))
        .collect()
}

/// Clients as `config get clients` shows them and `config set clients` takes them.
pub fn clients_text(clients: &[Client]) -> String {
    clients.iter().map(|client| client.name()).collect::<Vec<_>>().join(",")
}

/// A comma-separated client list; an empty one chooses no client.
pub fn parse_clients(raw: &str) -> Result<Vec<Client>> {
    raw.split(',').map(str::trim).filter(|name| !name.is_empty()).map(Client::parse).collect()
}

fn parse_document(text: &str) -> Result<DocumentMut> {
    // The edit library's error text quotes the offending line; report only that it failed.
    text.parse::<DocumentMut>().map_err(|_| anyhow::anyhow!("the config file is not valid TOML"))
}

/// Changes only path values during a directory move, preserving decorations and all other keys.
pub fn rewrite_paths(text: &str, rewrite: impl Fn(&str) -> Result<Option<String>>) -> Result<String> {
    let mut doc = parse_document(text)?;
    let edit = |value: &mut toml_edit::Value| -> Result<()> {
        if let Some(raw) = value.as_str()
            && let Some(path) = rewrite(raw)?
        {
            let mut replacement = toml_edit::Value::from(path);
            *replacement.decor_mut() = value.decor().clone();
            *value = replacement;
        }
        Ok(())
    };
    let edit_key = |table: &mut dyn TableLike, key: &str| -> Result<()> {
        if let Some(value) = table.get_mut(key).and_then(Item::as_value_mut) {
            edit(value)?;
        }
        Ok(())
    };
    edit_key(doc.as_table_mut(), "database")?;
    edit_key(doc.as_table_mut(), "codex_home")?;
    if let Some(server) = doc.get_mut("server").and_then(Item::as_table_like_mut) {
        edit_key(server, "token_file")?;
    }
    if let Some(projects) = doc.get_mut("projects").and_then(Item::as_array_of_tables_mut) {
        for project in projects.iter_mut() {
            if let Some(paths) = project.get_mut("paths").and_then(Item::as_array_mut) {
                for path in paths.iter_mut() {
                    edit(path)?;
                }
            }
        }
    }
    if let Some(projects) = doc.get_mut("projects").and_then(Item::as_array_mut) {
        for project in projects.iter_mut().filter_map(toml_edit::Value::as_inline_table_mut) {
            if let Some(paths) = project.get_mut("paths").and_then(toml_edit::Value::as_array_mut) {
                for path in paths.iter_mut() {
                    edit(path)?;
                }
            }
        }
    }
    validated(doc)
}

/// Sets `key`, keeping the comments attached to an existing key.
fn put(table: &mut dyn TableLike, key: &str, item: Item) {
    match table.get_mut(key) {
        Some(slot) => *slot = item,
        None => {
            table.insert(key, item);
        }
    }
}

fn server_table(doc: &mut DocumentMut) -> Result<&mut dyn TableLike> {
    doc.entry("server").or_insert_with(toml_edit::table).as_table_like_mut().context("[server] is not a table")
}

fn existing_server(doc: &mut DocumentMut) -> Result<&mut dyn TableLike> {
    match doc.get_mut("server").and_then(Item::as_table_like_mut) {
        Some(table) => Ok(table),
        None => bail!("no destination is configured; run `tokenmetry config set destination cloud|<url>` first"),
    }
}

/// Points `[server]` at `url`. When the URL changes, the installation id expected from the
/// previous server is dropped and the token file moves to the new destination's default, so
/// the previous server's token is never sent to the new one. Set `server.token_file` after
/// this to use a token kept elsewhere.
fn set_url(doc: &mut DocumentMut, config_path: &Path, url: &str) -> Result<()> {
    let url = config::validate_url(url)?;
    let server = server_table(doc)?;
    let previous = server.get("url").and_then(Item::as_str).map(|u| u.trim_end_matches('/').to_string());
    if previous.as_deref() == Some(url.as_str()) && server.contains_key("token_file") {
        return Ok(());
    }
    server.remove("installation_id");
    let token_file = crate::files::tilde(&config::default_token_file(config_path, &url));
    put(server, "url", value(url));
    put(server, "token_file", value(token_file));
    Ok(())
}

/// The config text with `key` set to `raw`. Fails without changing anything if the result
/// would not be a valid config.
pub fn set(text: &str, config_path: &Path, key: Key, raw: &str) -> Result<String> {
    let mut doc = parse_document(text)?;
    match key {
        Key::Destination => match raw {
            "none" => {
                doc.remove("server");
            }
            "cloud" => set_url(&mut doc, config_path, CLOUD_URL)?,
            url => set_url(&mut doc, config_path, url)?,
        },
        Key::ServerUrl => set_url(&mut doc, config_path, raw)?,
        Key::ServerTokenFile => {
            put(existing_server(&mut doc)?, "token_file", value(raw));
        }
        Key::ServerInstallationId => {
            put(existing_server(&mut doc)?, "installation_id", value(raw));
        }
        Key::Listen => doc["listen"] = value(raw),
        Key::Database => doc["database"] = value(raw),
        Key::CodexHome => doc["codex_home"] = value(raw),
        Key::Clients => {
            doc["clients"] = value(parse_clients(raw)?.iter().map(|client| client.name()).collect::<toml_edit::Array>())
        }
        Key::SyncIntervalSecs => {
            let secs: i64 =
                raw.parse().ok().filter(|secs| *secs > 0).context("sync_interval_secs must be a positive integer")?;
            doc["sync_interval_secs"] = value(secs);
        }
    }
    validated(doc)
}

/// The config text without `key`, so its default applies again.
pub fn unset(text: &str, key: Key) -> Result<String> {
    let mut doc = parse_document(text)?;
    match key {
        Key::Destination | Key::ServerUrl => {
            doc.remove("server");
        }
        Key::ServerTokenFile => bail!("server.token_file is required while a destination is set"),
        Key::ServerInstallationId => {
            if let Some(server) = doc.get_mut("server").and_then(Item::as_table_like_mut) {
                server.remove("installation_id");
            }
        }
        Key::Listen | Key::Database | Key::SyncIntervalSecs | Key::CodexHome | Key::Clients => {
            doc.remove(key.name());
        }
    }
    validated(doc)
}

fn validated(doc: DocumentMut) -> Result<String> {
    let text = doc.to_string();
    Config::parse(&text).context("the change would make the config invalid")?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/home/me/.config/tokenmetry/agent.toml";

    #[test]
    fn destination_edits_keep_comments_and_drop_a_stale_installation_pin() {
        let text = "# my queue\ndatabase = \"/q.sqlite\"\n\n[server]\n# self-hosted\nurl = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\ninstallation_id = \"old\"\n";
        let edited = set(text, Path::new(PATH), Key::Destination, "cloud").unwrap();
        assert!(edited.contains("# my queue") && edited.contains("# self-hosted"), "{edited}");
        let config = Config::parse(&edited).unwrap();
        let server = config.server.as_ref().unwrap();
        assert_eq!((server.url.as_str(), server.installation_id.as_deref()), (CLOUD_URL, None));
        assert_eq!(
            server.token_file,
            config::default_token_file(Path::new(PATH), CLOUD_URL),
            "the self-hosted token is never sent to the new destination"
        );
        assert_eq!(get(&config, Key::Destination).as_deref(), Some("cloud"));
        let same = set(&edited, Path::new(PATH), Key::ServerUrl, &format!("{CLOUD_URL}/")).unwrap();
        assert_eq!(same, edited, "setting the same URL changes nothing");
    }

    #[test]
    fn a_new_destination_gets_the_default_token_file() {
        let edited = set("", Path::new("/cfg/agent.toml"), Key::Destination, "https://ledger.example/").unwrap();
        let server = Config::parse(&edited).unwrap().server.unwrap();
        assert_eq!(
            (server.url.as_str(), server.token_file.as_path()),
            ("https://ledger.example", Path::new("/cfg/device-token-ledger.example-407666b5482b37ea5df955aa577d79c2"))
        );
        let custom = set(&edited, Path::new(PATH), Key::ServerTokenFile, "/run/secrets/ledger").unwrap();
        let same = set(&custom, Path::new(PATH), Key::Destination, "https://ledger.example").unwrap();
        assert_eq!(same, custom, "re-setting the same destination keeps a custom token file");
        let none = set(&edited, Path::new(PATH), Key::Destination, "none").unwrap();
        assert!(Config::parse(&none).unwrap().server.is_none());
    }

    #[test]
    fn invalid_values_and_unknown_keys_are_refused() {
        let base = config::initial_text(Path::new(PATH));
        assert!(set(&base, Path::new(PATH), Key::Listen, "0.0.0.0:4318").is_err(), "not loopback");
        assert!(set(&base, Path::new(PATH), Key::ServerUrl, "ledger.example").is_err());
        assert!(set(&base, Path::new(PATH), Key::SyncIntervalSecs, "0").is_err());
        assert!(set("", Path::new(PATH), Key::ServerTokenFile, "/t").is_err(), "no destination yet");
        assert!(Key::parse("server.token").is_err());
        assert!(set("not = [toml", Path::new(PATH), Key::Listen, "127.0.0.1:1").is_err());
    }

    #[test]
    fn clients_are_a_comma_list_written_before_the_server_table() {
        let base = config::initial_text(Path::new(PATH));
        let edited = set(&base, Path::new(PATH), Key::Clients, "claude, codex,copilot").unwrap();
        let config = Config::parse(&edited).unwrap();
        assert_eq!(get(&config, Key::Clients).as_deref(), Some("claude,codex,copilot"));
        assert!(config.server.is_some());
        assert!(edited.find("clients").unwrap() < edited.find("[server]").unwrap(), "{edited}");
        assert!(set(&base, Path::new(PATH), Key::Clients, "claude,vim").is_err());
        assert!(set(&base, Path::new(PATH), Key::Clients, "codex,codex").is_err());
        let none = Config::parse(&set(&base, Path::new(PATH), Key::Clients, "").unwrap()).unwrap();
        assert_eq!(get(&none, Key::Clients).as_deref(), Some(""));
        let default = Config::parse(&unset(&edited, Key::Clients).unwrap()).unwrap();
        assert_eq!(get(&default, Key::Clients).as_deref(), Some("claude,codex,gemini"));
    }

    #[test]
    fn unset_restores_defaults() {
        let text = set("", Path::new(PATH), Key::SyncIntervalSecs, "30").unwrap();
        let config = Config::parse(&text).unwrap();
        assert_eq!(get(&config, Key::SyncIntervalSecs).as_deref(), Some("30"));
        let config = Config::parse(&unset(&text, Key::SyncIntervalSecs).unwrap()).unwrap();
        assert_eq!(get(&config, Key::SyncIntervalSecs).as_deref(), Some("10"));
        assert!(all(&config).contains_key("server.installation_id"));
        assert!(Key::ServerUrl.moves_destination() && !Key::Listen.moves_destination());
    }
}
