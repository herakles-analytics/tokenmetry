//! Local usage agent: receives OTLP log exports from Claude Code and Codex on
//! loopback, keeps only accounting fields, queues them durably and syncs them
//! to a self-hosted ledger server.

pub mod attribution;
pub mod codex_sessions;
pub mod config;
pub mod config_file;
pub mod device_login;
pub mod doctor;
pub mod event;
pub mod files;
pub mod launch;
pub mod migration;
pub mod otlp;
pub mod project_file;
pub mod queue;
pub mod receiver;
pub mod service;
pub mod setup;
pub mod switch;
pub mod sync;
