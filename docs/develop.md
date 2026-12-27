# Develop the service

Build, run and test Heya Metadata from a checkout of this repository.

[Build and run](#build-and-run) · [Code map](#code-map) · [Test](#test) · [Git hooks](#git-hooks) · [Release](#release)

## Prerequisites

- Stable [Rust](https://rustup.rs/), a C toolchain, CMake and pkg-config
- Make and Python 3.10 or later
- Docker with Compose, for PostgreSQL

## Build and run

1. Run `make setup`. It builds the service, starts PostgreSQL on port 5471 of your computer and applies the migrations.
2. Run `make dev`. It starts the website and the scheduler, and reloads them when the code changes.
3. In a second terminal, set `HEYA_METADATA_TMDB_TOKEN` and run `make worker`. The worker asks the [providers](providers.md#worker-configuration).
4. Open [the catalog](http://127.0.0.1:3071/catalog).

`make all-in-one` runs all three roles in one process without reload.
Set `HEYA_METADATA_LISTEN=127.0.0.1:3072` for `make dev` when another service uses port 3071.

The website of this process allows edits without a sign-in. Keep it on the loopback address and off reverse proxies.

| Command | What it does |
| --- | --- |
| `make meta ARGS='movie ensure 603'` | Ask for a movie by its TMDB number |
| `make meta ARGS='movie explain 603'` | Show how far it is |
| `make seed` | Ask live providers for [a set of titles](../seeds/showcase.json) |
| `make down` | Stop PostgreSQL and keep its data |

You can build and print the API contract without a database:

```sh
cargo build --locked --workspace
cargo run --locked --bin heya-metadata -- openapi > openapi.json
```

A running service shows the contract as [interactive pages](http://127.0.0.1:3071/docs).

## Code map

| Path | Content |
| --- | --- |
| `src/cli.rs` | Commands of the program |
| `src/http/` | API and website |
| `src/catalog/` | Records, matching, grouping, artwork and viewing orders |
| `src/movies/` | The provider worker and its requests, for every kind of record |
| `src/musicbrainz/` | Import, hourly updates and the MusicBrainz API |
| `src/scheduler/` | Schedules |
| `crates/api/` | [Types of the API](../crates/api/src/lib.rs) |
| `crates/client/` | [Rust client](../crates/client/README.md) |
| `migrations/` | [Database schema](../migrations/README.md) |
| `viewing-orders/` | [Orders of franchises](../viewing-orders/README.md) |

## Test

The database suites use disposable containers and synthetic providers. Run the commands from the root of the repository.

| Command | What it checks |
| --- | --- |
| `make check` | Formatting, strict Clippy, Rust tests, API examples and client protocol |
| `make acceptance` | Lookups, the store fallback, the change feed and documents, merges, limits, a paused provider, the scheduler and the MusicBrainz import |
| `cargo test --locked --test dev` | Reload, build failures and shutdown of `make dev` |
| `make idle` | 30 minutes of idle activity. Set `HEYA_IDLE_SECONDS=180 HEYA_IDLE_INTERVAL=60` for a shorter run. |

To check the container, run `docker build -t heya-metadata:local .`, then `scripts/smoke-image heya-metadata:local`.
The second command creates a disposable database, applies the migrations, and checks readiness and the queue.

### Album editions

The [edition test](../src/catalog/discography/tests.rs) checks how releases join into albums.
It uses [public release data](../tests/validation/editions.json.gz) from a [fixed sample](../tests/validation/sample.py), hides the album IDs and compares the result with the groups of MusicBrainz.
To see the result, run `cargo test --locked -p heya-metadata legacy_edition_validation -- --nocapture`.

## Git hooks

The hooks stop private files, credentials and unformatted code before they reach GitHub.

### Prerequisites

- [Gitleaks 8](https://github.com/gitleaks/gitleaks), [cargo-audit](https://github.com/rustsec/rustsec/tree/main/cargo-audit) and `rustfmt`
- `timeout` or `gtimeout` from GNU coreutils

### Procedure

1. Run `make hooks`.
2. If it reports hooks of your own, call `.githooks/pre-commit` and `.githooks/pre-push` from them.

| Hook | What it checks |
| --- | --- |
| `pre-commit` | Staged files: whitespace, private files, credentials and `rustfmt`. It stops after 13 seconds. |
| `pre-push` | Credentials in the outgoing commits, `rustfmt`, and known problems in dependencies. It needs a network connection. |

The hooks do not change what you staged. Run `make fmt` to format the code, then stage the result.
`make secrets` and `make audit` run the same checks by hand.

### Verification

With Git 2.36 or later, run `git hook run pre-commit`.

### Recovery

Run `git config --local --unset core.hooksPath` to turn the hooks off.

## Release

Maintainers publish a version with a tag. GitHub then builds the container for Linux on AMD64.

1. Set the workspace `version` in `Cargo.toml` and update `Cargo.lock`.
2. Add the version to `CHANGELOG.md`.
3. Commit and push to `main`.
4. Push a tag with the same version, such as `0.1.1`.

After all tests pass, the workflow publishes `ghcr.io/heyamedia/heya-metadata` under the version, `sha-<full-commit>` and `latest`.
To repeat a release without moving its tag, start the workflow on `main` with `release_tag` set to the version.

Pushes to `main` run all tests. Pull requests run no workflow, so run the checks yourself and name them in the pull request.
