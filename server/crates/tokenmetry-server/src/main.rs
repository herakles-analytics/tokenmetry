//! `tokenmetry-server`: run the self-hosted ledger, or manage its tokens.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use clap::{Parser, Subcommand};
use ledger_core::ids::DeviceName;
use ledger_core::time::Timestamp;
use ledger_store::sqlite::SqliteStore;
use ledger_store::{DeviceStore, Installation, InstallationStore, NewDevice, ReadTokenStore};
use tokenmetry_server::tokens::{self, TokenKind};
use tokenmetry_server::{AppState, ReadAccess, system_clock};
use tracing_subscriber::EnvFilter;

mod mcp;

#[derive(Debug, Parser)]
#[command(version, about = "Self-hosted AI usage ledger on SQLite")]
struct Cli {
    /// The SQLite database; created at mode 0600 with a new installation when missing, and
    /// refused while other users can access it, its -wal or -shm file or its directory.
    #[arg(long)]
    db: PathBuf,
    /// The organization name, fixed when the database is created.
    #[arg(long, default_value = "Self-hosted ledger")]
    organization: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the dashboard, ingest and reports.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8788")]
        listen: SocketAddr,
        /// Require a read token for reads even on a loopback bind, as behind a reverse proxy.
        #[arg(long)]
        require_read_token: bool,
        /// Days raw events are kept before they are rolled up into daily totals; 0 keeps them.
        #[arg(long, default_value_t = 30)]
        raw_retention_days: u32,
        #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u64).range(1..=168))]
        rollup_interval_hours: u64,
    },
    /// Create, replace, revoke or list tokens.
    #[command(subcommand)]
    Token(TokenCommand),
    /// Serve read-only usage reports to an MCP client over standard input and output.
    Mcp,
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Enroll a device and print its write token once; `--read` creates a read token instead.
    Create {
        name: String,
        #[arg(long)]
        read: bool,
    },
    /// Replace a device's lost or rejected token, keeping its id, and print it once.
    Rotate { name: String },
    /// Stop accepting a device's token, or with `--read` a read token.
    Revoke {
        name: String,
        #[arg(long)]
        read: bool,
    },
    /// List devices and read tokens. Tokens themselves are never shown again.
    List,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let runtime = tokio::runtime::Runtime::new().context("starting the async runtime")?;
    runtime.block_on(run(cli))
}

fn now() -> anyhow::Result<Timestamp> {
    system_clock()().ok_or_else(|| anyhow!("the system clock is out of range"))
}

fn open(db: &Path, organization: &str) -> anyhow::Result<SqliteStore> {
    let init = Installation { id: tokens::new_tenant_id()?, organization_name: organization.to_owned() };
    SqliteStore::open(db, &init, now()?).with_context(|| format!("opening the ledger database {}", db.display()))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Serve { listen, require_read_token, raw_retention_days, rollup_interval_hours } => {
            let store = open(&cli.db, &cli.organization)?;
            let interval = Duration::from_secs(rollup_interval_hours * 3600);
            serve(store, listen, require_read_token, raw_retention_days, interval).await
        }
        Command::Token(command) => token(open(&cli.db, &cli.organization)?, command).await,
        Command::Mcp => {
            let store = SqliteStore::open_read_only(&cli.db).context("opening the existing ledger for MCP")?;
            mcp::serve(&store).await
        }
    }
}

async fn serve(
    store: SqliteStore,
    listen: SocketAddr,
    require_read_token: bool,
    retention_days: u32,
    interval: Duration,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("binding {listen}"))?;
    let bound = listener.local_addr()?;
    // From the bound address, so a local Host must name the port actually served.
    let access = ReadAccess::for_bind(bound, require_read_token);
    let clock = system_clock();
    let state = AppState::new(store.clone(), access, clock.clone()).await?;
    if access == ReadAccess::TokenRequired && store.read_tokens(&state.installation.id).await?.is_empty() {
        tracing::warn!("reads need a read token and none exists; create one with `token create <name> --read`");
    }
    tracing::info!(
        address = %bound,
        installation = %state.installation.id.as_str(),
        read_token_required = access == ReadAccess::TokenRequired,
        "serving the ledger"
    );
    let retention = tokio::spawn(tokenmetry_server::retention_loop(store, clock, retention_days, interval));
    let served = tokenmetry_server::serve(listener, state, shutdown_signal()).await;
    retention.abort();
    served.context("serving HTTP")
}

async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutting down after in-flight requests");
}

fn device_name(name: &str) -> anyhow::Result<DeviceName> {
    DeviceName::parse(name).ok_or_else(|| anyhow!("a name is 1–100 characters without control characters"))
}

/// Prints a fresh token alone on stdout, so it can be redirected straight into a file.
fn print_token(token: &tokens::IssuedToken) {
    println!("{}", token.secret);
}

async fn token(store: SqliteStore, command: TokenCommand) -> anyhow::Result<()> {
    let tenant = store.installation().await?.id;
    match command {
        TokenCommand::Create { name, read: false } => {
            let name = device_name(&name)?;
            let token = tokens::issue(TokenKind::Device)?;
            let device = NewDevice { id: tokens::new_device_id()?, name, token: token.digest };
            let Some(device) = store.enroll_device(&tenant, device, now()?).await? else {
                bail!("a device with that name exists; use `token rotate` to replace its token");
            };
            print_token(&token);
            eprintln!("enrolled device {} ({}); this token is shown once", device.name, device.id.as_str());
        }
        TokenCommand::Create { name, read: true } => {
            let name = device_name(&name)?;
            let token = tokens::issue(TokenKind::Read)?;
            let Some(created) = store.create_read_token(&tenant, &name, token.digest, now()?).await? else {
                bail!("a read token with that name exists; revoke it or choose another name");
            };
            print_token(&token);
            eprintln!("created read token {}; it is shown once", created.name);
        }
        TokenCommand::Rotate { name } => {
            let name = device_name(&name)?;
            let token = tokens::issue(TokenKind::Device)?;
            let Some(device) = store.rotate_device_token(&tenant, &name, token.digest).await? else {
                bail!("no device has that name; use `token create` to enroll one");
            };
            print_token(&token);
            eprintln!("replaced the token of device {} ({}); it is shown once", device.name, device.id.as_str());
        }
        TokenCommand::Revoke { name, read: false } => {
            let name = device_name(&name)?;
            let devices = store.devices(&tenant).await?;
            let id = devices.into_iter().find(|device| device.name == name).map(|device| device.id);
            let Some(id) = id else { bail!("no device has that name") };
            store.revoke_device(&tenant, &id, now()?).await?;
            eprintln!("revoked device {name}");
        }
        TokenCommand::Revoke { name, read: true } => {
            let name = device_name(&name)?;
            if store.revoke_read_token(&tenant, &name, now()?).await?.is_none() {
                bail!("no read token has that name");
            }
            eprintln!("revoked read token {name}");
        }
        TokenCommand::List => {
            let text = |instant: Option<Timestamp>| instant.map_or_else(|| "-".to_owned(), Timestamp::to_iso);
            for device in store.devices(&tenant).await? {
                let last = device.last_usage_day.map_or_else(|| "-".to_owned(), |day| day.to_string());
                let revoked = text(device.revoked_at);
                println!(
                    "device\t{}\t{}\tcreated {}\trevoked {revoked}\tlast usage {last}",
                    device.name,
                    device.id.as_str(),
                    device.created_at.to_iso()
                );
            }
            for token in store.read_tokens(&tenant).await? {
                println!(
                    "read\t{}\tcreated {}\trevoked {}",
                    token.name,
                    token.created_at.to_iso(),
                    text(token.revoked_at)
                );
            }
        }
    }
    Ok(())
}
