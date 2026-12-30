# Tokenmetry

Tokenmetry is a local collector for developer-tool usage. It attributes usage
to named projects, keeps a durable local queue and can sync to a ledger.

Published by Herakles Analytics AB. Maintained by Niklas Johansson Pavelea
(@niklaserik). Licensed under Apache-2.0.

## Install

On Apple Silicon macOS:

```sh
brew install herakles-analytics/tap/tokenmetry
```

On Debian 12 (amd64 or arm64), first
[verify the archive key and add the signed APT source](https://herakles-analytics.github.io/apt/),
then run `sudo apt-get update && sudo apt-get install tokenmetry`.
The client uses the system TLS trust store; the Debian package requires
`ca-certificates`. Keep your operating system's certificate store up to date.
For other supported macOS and Linux targets, see the
[installer guide](https://tokenmetry.eu/#start).
Direct packages, source archives and signature verification instructions are
linked from the [repository README](../README.md).

## Start with the hosted ledger

[Tokenmetry Cloud](https://tokenmetry.eu/) supports unlimited projects and is
free for up to three devices. The intention is to keep personal hosting free
while sponsorship supports it. Team and organization features are a possible
next step if there is demand.
Run the following after installation:

```sh
tokenmetry setup --dry-run
tokenmetry setup
tokenmetry login
cd /path/to/your/repository
tokenmetry project init --id my-project
tokenmetry doctor
```

Review the dry run before applying setup. It backs up changed settings and
starts the collector at login. On Linux, setup requires a working systemd user
session, including when checking for a legacy installation. Minimal containers
without systemd cannot complete setup; configure the collector manually and
run `tokenmetry run` there instead. Setup configures Claude Code, Codex and Gemini
CLI by default; `--clients claude,codex` selects just those two. Login shows a
code to approve in your browser and saves the device token without printing it.
Skip login when setup or doctor already confirms a working token.

Restart the configured coding clients, make a request in the named repository,
then open the hosted **Usage** page. `tokenmetry status` shows pending and synced
events. Usage starts with collection; the client does not import past sessions.
Repeat `project init` in each repository. Its `.tokenmetry.toml` holds only the
project id and can be committed.

Gemini CLI, GitHub Copilot Chat and OpenCode support is in beta. For Gemini
project attribution, launch `tokenmetry exec -- gemini` from the repository.
Copilot and OpenCode are opt-in. Copilot usage is unallocated; OpenCode needs
an explicit project attribute. Unattributed usage is never guessed.

## Use your own ledger

Follow the [self-hosted server guide](../server/README.md) to create the database
and device token, then run setup, name your project and run doctor. The SQLite
server uses a token file instead of browser login. Use `tokenmetry switch
--server <url>` when moving an already pinned collector; changing a config URL
alone does not move queued data.

## What the figures mean

Tokenmetry keeps accounting fields: client and model, token counts, project id,
timestamps and supported labels. Prompts, responses, tool output, source code,
file paths and email addresses never enter usage data.

Reported and estimated costs are API-equivalent estimates, not subscription
spend or a provider bill. Missing prices remain visible rather than becoming
zero-cost usage.

## Build from source

Build with `cargo build --locked --release -p tokenmetry` and test with
`cargo test --locked`. The built binary is `target/release/tokenmetry`.
Run it with `--help` for setup and destination options.
See [agent.example.toml](agent.example.toml) for a loopback self-hosted example.

For setup problems, run `tokenmetry doctor` and include the failing check in a
[GitHub issue](https://github.com/herakles-analytics/tokenmetry/issues). Review
diagnostic output before sharing it; never include tokens or local paths.
Report security problems through [SECURITY.md](../SECURITY.md).
