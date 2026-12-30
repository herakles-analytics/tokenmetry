# Tokenmetry self-hosted server

The self-hosted Tokenmetry server accepts usage from clients and stores it in
a local SQLite database. It serves the ledger API and binds to loopback by
default.

## Usage dashboard

Open `/usage` or `/` on the running server (by default
<http://127.0.0.1:8788/usage>). The binary embeds the dashboard, so no Node runtime
or external assets are needed. It offers daily costs, token and cache statistics,
model/project breakdowns, period/project/tool filters and CSV export. Costs are
API-equivalent estimates, not subscription spending. Hourly reports are not included.

Tokenmetry is the default theme. The optional Neutral theme uses a pure black
background; that preference is saved in local storage. Provider colors stay
orange for Anthropic, light gray for OpenAI and blue for Google.

Daily cost, tokens and requests can be shown as Lines or stacked Bars using the
same period and filters. Lines are the default. Choosing Bars saves a separate
local preference; choosing Lines removes it. No report data or tokens are stored
with these appearance preferences.

Loopback reads are open by default. For other binds or `--require-read-token`,
create a token with `token create dashboard --read` and enter it in the dashboard.
It stays in page memory and clears on disconnect or reload. Use HTTPS remotely
and `--require-read-token` behind a reverse proxy. The page never stores the token
in a URL or browser storage; every report request checks its validity.

For UI development only, use Node 24 to run
`node crates/tokenmetry-server/dashboard/build.ts` after editing the TypeScript
sources. `node crates/tokenmetry-server/dashboard/build.ts --check` verifies the
committed assets, and `node --test crates/tokenmetry-server/dashboard/model.test.ts`
tests report handling. Cargo builds need no Node installation.

The dashboard sums exact `estimatedCostUsdAttos` decimal strings from breakdown
reports before rounding each group, while retaining the existing micro-USD API
fields. Numeric counters or rounded costs outside JavaScript's safe integer range
produce a report error rather than an imprecise display.

Published by Herakles Analytics AB. Maintained by Niklas Johansson Pavelea
(@niklaserik). Licensed under AGPL-3.0-only.

## Install

On Apple Silicon macOS, install both binaries:

```sh
brew install herakles-analytics/tap/tokenmetry herakles-analytics/tap/tokenmetry-server
```

On Debian 12 (amd64 or arm64), first
[verify the archive key and add the signed APT source](https://herakles-analytics.github.io/apt/),
then run `sudo apt-get update && sudo apt-get install tokenmetry tokenmetry-server`.
See the [repository README](../README.md) for signed direct downloads.

## Start a local ledger

This example is for a new client installation on the same machine as the server.
The self-hosted server includes a usage dashboard, HTTP API and local MCP tools.
It has no browser accounts or device limit and needs no Node.js,
Docker or PostgreSQL.

```sh
mkdir -m 700 "$HOME/tokenmetry-ledger"
tokenmetry config set destination http://127.0.0.1:8788
token_file=$(tokenmetry config get server.token_file)

# Create a device token directly in a private file, without displaying it.
test -n "$token_file" && (
  new_token=$(mktemp "$token_file.XXXXXX") || exit 1
  tokenmetry-server --db "$HOME/tokenmetry-ledger/ledger.sqlite3" \
    --organization "My projects" token create laptop > "$new_token" &&
    mv "$new_token" "$token_file" || { rm -f "$new_token"; exit 1; }
)

tokenmetry-server --db "$HOME/tokenmetry-ledger/ledger.sqlite3" serve
```

Keep the server running. In another terminal, run `tokenmetry setup --dry-run`,
review it, then run `tokenmetry setup`. In each repository run `tokenmetry
project init --id my-project` and `tokenmetry doctor`. Restart the configured
coding clients. See the [client guide](../client/README.md) for client-specific
attribution and how to check the first events. Do not run `tokenmetry login`
against this server: the token file above replaces hosted browser login.

The database and its SQLite sidecars must be private to their owner (mode 0600
on Unix). Keep the directory private and back up the database using SQLite's
backup facilities. The default bind is `127.0.0.1:8788`. Anyone able to reach
that loopback port can read reports unless `--require-read-token` is set.
Use that flag behind a reverse proxy, create a report token with `token create
<name> --read`, and protect remote traffic with TLS.

If a device token is lost, use `token rotate laptop` and replace its token file.
Rotation preserves the device id and retry deduplication. Use `token revoke
laptop` to revoke access; `token list` shows devices without revealing tokens.

## Read a report

On the machine running the loopback server:

```sh
curl --fail 'http://127.0.0.1:8788/api/v1/reports/usage?from=2026-12-01T00:00:00Z&to=2027-01-01T00:00:00Z'
```

Choose dates covering your own usage; the end is exclusive. Costs are
API-equivalent estimates, not subscription charges. Read-token deployments
also require bearer authentication. Keep the token out of shared commands,
screenshots and logs.

## Build from source

Build with `cargo build --locked --release -p tokenmetry-server` and test with
`cargo test --locked`. The built binary is `target/release/tokenmetry-server`.
Run it with `--help` for database and server options.

## MCP

To connect an MCP client over stdio, set its command to the built binary and
its arguments to `["--db", "/absolute/path/to/ledger.sqlite3", "mcp"]`.
The process runs as the database owner and opens the existing ledger read-only.
The `usage_summary` and `usage_daily` tools take inclusive `from` and exclusive
`to` dates in `YYYY-MM-DD` format, with up to 366 days per request.

Report bugs through [GitHub issues](https://github.com/herakles-analytics/tokenmetry/issues)
and security problems privately through [SECURITY.md](../SECURITY.md).
