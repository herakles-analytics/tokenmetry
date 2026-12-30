# Tokenmetry

Tokenmetry collects and records usage from AI coding tools. Use the client
with [Tokenmetry Cloud](https://tokenmetry.eu/) or run your own ledger with
the self-hosted server.

| Component | What it does | License |
| --- | --- | --- |
| [Client](client/README.md) | Collects usage from supported coding tools and syncs it to your chosen ledger. | [Apache-2.0](client/LICENSE) |
| [Self-hosted server](server/README.md) | Runs a usage ledger, embedded dashboard and reporting API backed by SQLite. | [AGPL-3.0-only](server/LICENSE) |

## Install

- **Apple Silicon macOS** — install the [Homebrew formulae](https://github.com/herakles-analytics/homebrew-tap) with `brew install herakles-analytics/tap/tokenmetry` or `brew install herakles-analytics/tap/tokenmetry-server`.
- **Debian 12 (amd64 or arm64)** — [verify the APT archive key and add the source](https://herakles-analytics.github.io/apt/), then run `sudo apt-get install tokenmetry` or `sudo apt-get install tokenmetry-server`.
- **Direct downloads** — get the packages, source archives, and signed checksums from [GitHub Releases](https://github.com/herakles-analytics/tokenmetry/releases).

## Hosted dashboard

[Tokenmetry Cloud](https://tokenmetry.eu/) shows usage over time, across projects
and for an individual project.

**Hosted dashboard at tokenmetry.eu — actual usage; project and company names
anonymized. The self-hosted SQLite server has its own embedded usage dashboard;
hosted account and billing features remain private.**

These captures show 1–30 December 2026. Views were captured separately while
usage continued to arrive, so their totals can differ slightly. Costs are
API-equivalent estimates, not subscription charges.

![Hosted usage overview with anonymized project and company names](docs/media/hosted-overview.png)

<details>
<summary>Project breakdown and project detail</summary>

![Hosted project breakdown with anonymized project and company names](docs/media/hosted-projects.png)

![Hosted project detail with anonymized project and company names](docs/media/hosted-project.png)

</details>

## Local CLI and API examples

These screenshots use synthetic events from local runs. The client example
shows selected fields from `tokenmetry status` before and after sync. The
server example sums one week of usage across tools and models per project
using the self-hosted report API.

![Client queue with six events pending before sync and six acknowledged after sync](docs/examples/client-queue.png)

![Weekly usage across four sample projects with uncached input, output, cache reads and cache writes](docs/examples/server-usage.png)

## Build from source

Each component has its own Cargo workspace and lockfile. The CI workflow tests
both workspaces with Rust 1.101.0.

```sh
git clone https://github.com/herakles-analytics/tokenmetry.git
cd tokenmetry
```

From the repository root, build the component you want:

```sh
(cd client && cargo build --locked --release -p tokenmetry)
(cd server && cargo build --locked --release -p tokenmetry-server)
```

See the [client setup guide](client/README.md) to choose a ledger and configure
collection. See the [server guide](server/README.md) for the SQLite database
and server options.

## Security

Report vulnerabilities privately using [SECURITY.md](SECURITY.md).
Check the OpenPGP primary fingerprint
`5CF3 12B8 0386 EF97 B50E 9E02 B2DD E300 08A9 74DB` against the
[company-controlled fingerprint](https://tokenmetry.eu/release-key.txt).
See [Preparing a release](RELEASING.md) for signature, checksum and build
provenance verification.

Published by Herakles Analytics AB. Maintained by
[Niklas Johansson Pavelea](https://github.com/niklaserik).
