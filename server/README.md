# Tokenmetry self-hosted server

The self-hosted Tokenmetry server accepts usage from clients and stores it in
a local SQLite database. It serves the ledger API and binds to loopback by
default.

Published by Herakles Analytics AB. Maintained by Niklas Johansson Pavelea
(@niklaserik). Licensed under AGPL-3.0-only.

Build with `cargo build --locked --release -p tokenmetry-server` and test with
`cargo test --locked`. The built binary is `target/release/tokenmetry-server`.
Run it with `--help` for database and server options.

To connect an MCP client over stdio, set its command to the built binary and
its arguments to `["--db", "/absolute/path/to/ledger.sqlite3", "mcp"]`.
The process runs as the database owner and opens the existing ledger read-only.
The `usage_summary` and `usage_daily` tools take inclusive `from` and exclusive
`to` dates in `YYYY-MM-DD` format, with up to 366 days per request.
