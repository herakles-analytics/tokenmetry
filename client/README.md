# Tokenmetry

Tokenmetry is a local collector for developer-tool usage. It attributes usage
to named projects, keeps a durable local queue and can sync to a ledger.

Published by Herakles Analytics AB. Maintained by Niklas Johansson Pavelea
(@niklaserik). Licensed under Apache-2.0.

Build with `cargo build --locked --release -p tokenmetry` and test with
`cargo test --locked`. The built binary is `target/release/tokenmetry`.
Run it with `--help` for setup and destination options.
See [agent.example.toml](agent.example.toml) for a loopback self-hosted example.
