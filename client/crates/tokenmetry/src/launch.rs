//! Environment and arguments that point Claude Code, Codex and Gemini CLI at the local receiver.

use crate::attribution::project_for_dir;
use crate::config::{Config, is_valid_project_id};
use crate::otlp::PROJECT_ATTRIBUTE;
use crate::receiver::LAUNCH_PROJECT_HEADER;
use anyhow::{Result, bail};
use std::net::SocketAddr;
use std::path::Path;

pub fn logs_endpoint(listen: SocketAddr) -> String {
    format!("http://{listen}/v1/logs")
}

/// An explicitly named project must be a well-formed id; otherwise the working directory
/// decides, through the configured roots and the nearest project file (`.tokenmetry.toml`).
pub fn choose_project(config: &Config, explicit: Option<&str>, cwd: &Path) -> Result<Option<String>> {
    match explicit {
        Some(id) if is_valid_project_id(id) => Ok(Some(id.to_string())),
        Some(id) => bail!("invalid project id {id:?}: use lowercase letters, digits, '.', '_' or '-'"),
        None => Ok(project_for_dir(&config.projects, cwd)),
    }
}

/// Rebuilds `OTEL_RESOURCE_ATTRIBUTES`: any inherited `project.id` is always removed, so a
/// tag from an earlier directory never survives into an unallocated launch.
pub fn resource_attributes(existing: Option<&str>, project: Option<&str>) -> String {
    let prefix = format!("{PROJECT_ATTRIBUTE}=");
    existing
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|pair| !pair.is_empty() && !pair.starts_with(&prefix))
        .map(str::to_string)
        .chain(project.map(|project| format!("{prefix}{project}")))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn telemetry_env(
    listen: SocketAddr,
    project: Option<&str>,
    existing_attributes: Option<&str>,
) -> Vec<(String, String)> {
    let base = [
        ("CLAUDE_CODE_ENABLE_TELEMETRY", "1".to_string()),
        ("OTEL_LOGS_EXPORTER", "otlp".to_string()),
        ("OTEL_EXPORTER_OTLP_LOGS_PROTOCOL", "http/json".to_string()),
        ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", logs_endpoint(listen)),
    ];
    base.into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .chain(std::iter::once((
            "OTEL_RESOURCE_ATTRIBUTES".to_string(),
            resource_attributes(existing_attributes, project),
        )))
        .collect()
}

/// Claude Code user settings: telemetry on, logs to the agent, and the headers helper that
/// names each session's project from its launch directory. Project-scoped Claude settings
/// cannot set telemetry variables, so this belongs in the user's own settings file.
pub fn claude_settings(listen: SocketAddr, helper_command: &str) -> serde_json::Value {
    let env: serde_json::Map<String, serde_json::Value> = telemetry_env(listen, None, None)
        .into_iter()
        .filter(|(key, _)| key != "OTEL_RESOURCE_ATTRIBUTES")
        .map(|(key, value)| (key, serde_json::Value::String(value)))
        .collect();
    serde_json::json!({ "env": env, "otelHeadersHelper": helper_command })
}

/// The headers helper's output: an object of header names to values.
pub fn otel_headers(project: Option<&str>) -> serde_json::Value {
    match project {
        Some(project) => serde_json::json!({ LAUNCH_PROJECT_HEADER: project }),
        None => serde_json::json!({}),
    }
}

/// Per-invocation overrides, so the user's `~/.codex/config.toml` is never modified.
pub fn codex_args(listen: SocketAddr) -> Vec<String> {
    vec![
        "-c".to_string(),
        format!("otel.exporter={{otlp-http={{endpoint=\"{}\",protocol=\"json\"}}}}", logs_endpoint(listen)),
    ]
}

/// The same exporter as a `~/.codex/config.toml` block, for Codex sessions that a host
/// starts without `tokenmetry exec`. Printed only; the user merges it into their config.
pub fn codex_config(listen: SocketAddr) -> String {
    format!(
        "[otel]\nexporter = {{ otlp-http = {{ endpoint = \"{}\", protocol = \"json\" }} }}\n",
        logs_endpoint(listen)
    )
}

pub fn is_codex(program: &str) -> bool {
    Path::new(program).file_name().and_then(|n| n.to_str()) == Some("codex")
}

/// Gemini CLI appends `v1/logs` itself, so it is given the receiver's base address.
pub fn gemini_endpoint(listen: SocketAddr) -> String {
    format!("http://{listen}")
}

/// The `telemetry` block of Gemini CLI's user settings: logs to the agent as OTLP/HTTP JSON,
/// with prompt and response logging off. Collector mode and CLI authentication stay off:
/// together they turn Gemini's telemetry off, and CLI authentication alone defers it until an
/// OAuth login, which an API-key session never has. Gemini still sends other content on some
/// records (such as system instructions); the receiver keeps only usage fields.
pub fn gemini_telemetry(listen: SocketAddr) -> serde_json::Value {
    serde_json::json!({
        "enabled": true,
        "target": "local",
        "otlpEndpoint": gemini_endpoint(listen),
        "otlpProtocol": "http",
        "logPrompts": false,
        "useCollector": false,
        "useCliAuth": false,
    })
}

/// A JSON object's members in their written order, duplicates included: Gemini lets the
/// last of two names that differ only in case win, so reordering them changes the header.
struct OrderedMembers(Vec<(String, serde_json::Value)>);

impl<'de> serde::Deserialize<'de> for OrderedMembers {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;
        impl<'de> serde::de::Visitor<'de> for Members {
            type Value = OrderedMembers;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<OrderedMembers, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(OrderedMembers(members))
            }
        }
        deserializer.deserialize_map(Members)
    }
}

/// Gemini CLI ignores `OTEL_RESOURCE_ATTRIBUTES`, so a launch names its project in the
/// header the receiver reads. Gemini merges header sources key by key, so an unallocated
/// launch sends the header empty: a project named earlier in the environment never survives.
/// Other inherited headers are kept in their order.
pub fn gemini_headers(existing: Option<&str>, project: Option<&str>) -> String {
    let ours = |key: &str| key.trim().eq_ignore_ascii_case(LAUNCH_PROJECT_HEADER);
    let value = project.unwrap_or("");
    match existing.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) if text.starts_with('{') => {
            let members = serde_json::from_str::<OrderedMembers>(text).map(|m| m.0).unwrap_or_default();
            let ours_last = std::iter::once((LAUNCH_PROJECT_HEADER.to_string(), value.into()));
            let members = members
                .into_iter()
                .filter(|(key, _)| !ours(key))
                .chain(ours_last)
                .map(|(key, value)| format!("{}:{value}", serde_json::Value::String(key)))
                .collect::<Vec<_>>();
            format!("{{{}}}", members.join(","))
        }
        existing => existing
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|pair| !pair.is_empty() && !ours(pair.split('=').next().unwrap_or("")))
            .map(str::to_string)
            .chain(std::iter::once(format!("{LAUNCH_PROJECT_HEADER}={value}")))
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// What `tokenmetry exec gemini` sets; environment variables outrank Gemini's settings file.
/// The output file is set empty, which overrides one in the settings or the environment: a
/// file turns Gemini's OTLP export off.
pub fn gemini_env(listen: SocketAddr, project: Option<&str>, existing_headers: Option<&str>) -> Vec<(String, String)> {
    [
        ("GEMINI_TELEMETRY_ENABLED", "true".to_string()),
        ("GEMINI_TELEMETRY_TARGET", "local".to_string()),
        ("GEMINI_TELEMETRY_OTLP_ENDPOINT", gemini_endpoint(listen)),
        ("GEMINI_TELEMETRY_OTLP_PROTOCOL", "http".to_string()),
        ("GEMINI_TELEMETRY_LOG_PROMPTS", "false".to_string()),
        ("GEMINI_TELEMETRY_OUTFILE", String::new()),
        ("GEMINI_TELEMETRY_USE_COLLECTOR", "false".to_string()),
        ("GEMINI_TELEMETRY_USE_CLI_AUTH", "false".to_string()),
        ("GEMINI_TELEMETRY_OTLP_HEADERS", gemini_headers(existing_headers, project)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

/// The environment variables, by name, that outrank the settings `setup` writes and as set
/// would keep a Gemini session started outside `exec` from this agent, or log its prompts.
/// Gemini reads a flag as on only for `true` or `1`; an empty value still overrides.
pub fn gemini_env_overrides(listen: SocketAddr, var: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
    let on = |value: &str| value == "true" || value == "1";
    let endpoint = gemini_endpoint(listen);
    let other_endpoint = |value: &str| value.trim_end_matches('/') != endpoint;
    let overrides = |name: &str, value: &str| match name {
        "GEMINI_TELEMETRY_ENABLED" => !on(value),
        "GEMINI_TELEMETRY_TARGET" => value != "local",
        "GEMINI_TELEMETRY_OTLP_ENDPOINT" => other_endpoint(value),
        "OTEL_EXPORTER_OTLP_ENDPOINT" => var("GEMINI_TELEMETRY_OTLP_ENDPOINT").is_none() && other_endpoint(value),
        "GEMINI_TELEMETRY_OTLP_PROTOCOL" => value != "http",
        "GEMINI_TELEMETRY_LOG_PROMPTS" => on(value),
        "GEMINI_TELEMETRY_USE_COLLECTOR" | "GEMINI_TELEMETRY_USE_CLI_AUTH" => on(value),
        _ => !value.is_empty(),
    };
    [
        "GEMINI_TELEMETRY_ENABLED",
        "GEMINI_TELEMETRY_TARGET",
        "GEMINI_TELEMETRY_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "GEMINI_TELEMETRY_OTLP_PROTOCOL",
        "GEMINI_TELEMETRY_LOG_PROMPTS",
        "GEMINI_TELEMETRY_OUTFILE",
        "GEMINI_TELEMETRY_USE_COLLECTOR",
        "GEMINI_TELEMETRY_USE_CLI_AUTH",
    ]
    .into_iter()
    .filter(|name| var(name).is_some_and(|value| overrides(name, &value)))
    .collect()
}

pub fn is_gemini(program: &str) -> bool {
    Path::new(program).file_name().and_then(|n| n.to_str()) == Some("gemini")
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_config_matches_the_per_invocation_override() {
        let listen = SocketAddr::from(([127, 0, 0, 1], 4318));
        let config: toml::Table = toml::from_str(&codex_config(listen)).unwrap();
        let exporter = &config["otel"]["exporter"]["otlp-http"];
        assert_eq!(exporter["endpoint"].as_str(), Some("http://127.0.0.1:4318/v1/logs"));
        assert_eq!(exporter["protocol"].as_str(), Some("json"));
        assert!(codex_args(listen)[1].ends_with("{endpoint=\"http://127.0.0.1:4318/v1/logs\",protocol=\"json\"}}"));
    }

    #[test]
    fn merges_project_into_existing_resource_attributes() {
        assert_eq!(resource_attributes(None, Some("acme")), "project.id=acme");
        assert_eq!(resource_attributes(Some("team=core, project.id=old"), Some("acme")), "team=core,project.id=acme");
    }

    #[test]
    fn an_unallocated_launch_drops_an_inherited_project() {
        assert_eq!(resource_attributes(Some("team=core,project.id=old"), None), "team=core");
        let env = telemetry_env(SocketAddr::from(([127, 0, 0, 1], 4318)), None, Some("project.id=old"));
        assert!(env.contains(&("OTEL_RESOURCE_ATTRIBUTES".to_string(), String::new())));
    }

    #[test]
    fn codex_override_points_at_loopback_json_endpoint() {
        let args = codex_args(SocketAddr::from(([127, 0, 0, 1], 4318)));
        assert_eq!(args[1], "otel.exporter={otlp-http={endpoint=\"http://127.0.0.1:4318/v1/logs\",protocol=\"json\"}}");
        assert!(is_codex("/opt/homebrew/bin/codex") && !is_codex("claude"));
    }

    #[test]
    fn claude_settings_route_logs_and_name_the_helper() {
        let settings = claude_settings(SocketAddr::from(([127, 0, 0, 1], 4318)), "'/bin/tokenmetry' 'otel-headers'");
        assert_eq!(settings["env"]["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"], "http://127.0.0.1:4318/v1/logs");
        assert_eq!(settings["env"]["OTEL_EXPORTER_OTLP_LOGS_PROTOCOL"], "http/json");
        assert_eq!(settings["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
        assert!(settings["env"].get("OTEL_RESOURCE_ATTRIBUTES").is_none(), "no fixed project for every session");
        assert_eq!(settings["otelHeadersHelper"], "'/bin/tokenmetry' 'otel-headers'");
    }

    #[test]
    fn headers_name_only_a_resolved_project() {
        assert_eq!(otel_headers(Some("acme")).to_string(), r#"{"x-usage-project":"acme"}"#);
        assert_eq!(otel_headers(None).to_string(), "{}");
    }

    #[test]
    fn gemini_is_pointed_at_the_receiver_base_without_prompts() {
        let listen = SocketAddr::from(([127, 0, 0, 1], 4318));
        let telemetry = gemini_telemetry(listen);
        assert_eq!(telemetry["otlpEndpoint"], "http://127.0.0.1:4318", "Gemini appends v1/logs itself");
        assert_eq!(
            (telemetry["otlpProtocol"].as_str(), telemetry["logPrompts"].as_bool()),
            (Some("http"), Some(false))
        );
        let env = gemini_env(listen, Some("acme"), None);
        assert!(env.contains(&("GEMINI_TELEMETRY_LOG_PROMPTS".into(), "false".into())));
        assert!(env.contains(&("GEMINI_TELEMETRY_OTLP_ENDPOINT".into(), "http://127.0.0.1:4318".into())));
        assert!(env.contains(&("GEMINI_TELEMETRY_OTLP_HEADERS".into(), "x-usage-project=acme".into())));
        assert!(is_gemini("/opt/homebrew/bin/gemini") && !is_gemini("codex"));
    }

    #[test]
    fn gemini_headers_replace_only_an_inherited_project() {
        assert_eq!(
            gemini_headers(Some("team=core, X-Usage-Project=old"), Some("acme")),
            "team=core,x-usage-project=acme"
        );
        assert_eq!(
            gemini_headers(Some("x-usage-project=old"), None),
            "x-usage-project=",
            "sent empty, so it overrides"
        );
        assert_eq!(gemini_headers(None, None), "x-usage-project=");
        assert_eq!(
            gemini_headers(Some(r#"{"team":"core","x-usage-project":"old"}"#), Some("acme")),
            r#"{"team":"core","x-usage-project":"acme"}"#
        );
    }

    #[test]
    fn gemini_json_headers_keep_their_order_so_the_same_name_resolves_the_same() {
        for original in [r#"{"team":"first","TEAM":"last"}"#, r#"{"TEAM":"first","team":"last"}"#] {
            let rewritten = gemini_headers(Some(original), Some("acme"));
            assert_eq!(rewritten, format!(r#"{},"x-usage-project":"acme"}}"#, original.trim_end_matches('}')));
        }
        assert_eq!(
            gemini_headers(Some(r#"{"X-Usage-Project":"old","a":"b, c=d"}"#), None),
            r#"{"a":"b, c=d","x-usage-project":""}"#
        );
    }

    #[test]
    fn gemini_exec_turns_an_output_file_off() {
        let env = gemini_env(SocketAddr::from(([127, 0, 0, 1], 4318)), None, None);
        assert!(env.contains(&("GEMINI_TELEMETRY_OUTFILE".into(), String::new())), "an empty value overrides");
        assert!(env.contains(&("GEMINI_TELEMETRY_USE_COLLECTOR".into(), "false".into())), "collector mode stays off");
        assert!(
            env.contains(&("GEMINI_TELEMETRY_USE_CLI_AUTH".into(), "false".into())),
            "CLI authentication stays off"
        );
    }

    #[test]
    fn gemini_overrides_name_only_variables_that_change_the_export() {
        let listen = SocketAddr::from(([127, 0, 0, 1], 4318));
        let overrides = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            gemini_env_overrides(listen, |name| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
        };
        assert!(overrides(&[]).is_empty());
        assert!(
            overrides(&[
                ("GEMINI_TELEMETRY_ENABLED", "1"),
                ("GEMINI_TELEMETRY_TARGET", "local"),
                ("GEMINI_TELEMETRY_OTLP_ENDPOINT", "http://127.0.0.1:4318/"),
                ("GEMINI_TELEMETRY_OTLP_PROTOCOL", "http"),
                ("GEMINI_TELEMETRY_LOG_PROMPTS", "false"),
                ("GEMINI_TELEMETRY_OUTFILE", ""),
                ("GEMINI_TELEMETRY_USE_COLLECTOR", "false"),
                ("GEMINI_TELEMETRY_USE_CLI_AUTH", "0"),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector.example"),
            ])
            .is_empty(),
            "values matching the settings, and an endpoint Gemini's own variable outranks"
        );
        assert_eq!(
            overrides(&[
                ("GEMINI_TELEMETRY_ENABLED", "yes"),
                ("GEMINI_TELEMETRY_TARGET", "gcp"),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector.example"),
                ("GEMINI_TELEMETRY_OTLP_PROTOCOL", "grpc"),
                ("GEMINI_TELEMETRY_LOG_PROMPTS", "true"),
                ("GEMINI_TELEMETRY_OUTFILE", "/tmp/gemini.log"),
                ("GEMINI_TELEMETRY_USE_COLLECTOR", "true"),
                ("GEMINI_TELEMETRY_USE_CLI_AUTH", "1"),
            ]),
            [
                "GEMINI_TELEMETRY_ENABLED",
                "GEMINI_TELEMETRY_TARGET",
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "GEMINI_TELEMETRY_OTLP_PROTOCOL",
                "GEMINI_TELEMETRY_LOG_PROMPTS",
                "GEMINI_TELEMETRY_OUTFILE",
                "GEMINI_TELEMETRY_USE_COLLECTOR",
                "GEMINI_TELEMETRY_USE_CLI_AUTH",
            ]
        );
        assert_eq!(overrides(&[("GEMINI_TELEMETRY_OTLP_ENDPOINT", "")]), ["GEMINI_TELEMETRY_OTLP_ENDPOINT"]);
    }

    #[test]
    fn quotes_for_posix_shells() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
