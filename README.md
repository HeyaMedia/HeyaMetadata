# Heya Metadata

Heya Metadata combines movie, TV, anime and music data for multiple Heya servers. Each library keeps its files and user edits locally. It sends IDs or search hints and gets a stable catalogue UUID. The first verified result is usable immediately. Later contributions appear in the change feed.

[Catalogue](http://127.0.0.1:3071/catalog) · [API reference](http://127.0.0.1:3071/docs) · [OpenAPI JSON](http://127.0.0.1:3071/openapi.json) · [Status](http://127.0.0.1:3071/status)

## Catalog storage

Use the [ClickHouse catalog](docs/operations.md#clickhouse-catalog) for new installations.
ClickHouse stores and indexes metadata. PostgreSQL coordinates identities, work, and change notifications.
The [MusicBrainz importer](docs/musicbrainz.md) publishes verified batches directly to ClickHouse.
Open `/catalog?group=music` to browse all artists by their latest release through today.
Opening an artist shows imported credits and links immediately. A worker adds missing provider details.

## Build

Run from the root of this repository with stable Rust, a C toolchain, CMake and pkg-config. This Cargo workspace contains the server, [shared API types](crates/api/src/lib.rs) and [Rust client](crates/client/README.md). Building and exporting the API schema work without a running database.

```sh
cargo build --locked --workspace
cargo run --locked --bin heya-metadata -- openapi > openapi.json
```

## Container

Pushes to `main` run lightweight checks. Pull requests run nothing. Only a numeric version tag matching the workspace version, such as `0.1.1`, builds the Linux AMD64 container and runs the full Rust and database suites. After they pass, GitHub Actions publishes the tested image to `ghcr.io/heyamedia/heya-metadata` under the version, `sha-<full-commit>` and `latest`. Pin a version or digest for deployment.

To retry an existing release without moving its tag, dispatch the Metadata workflow on `main` with `release_tag` set to the existing version. It checks out that exact commit for tests and the image.

CI caches the verified check tools and advisory data. The audit still refreshes advisories. The Docker dependency layer uses a separate `buildcache` tag so other release tags can reuse compiled crates.

The [operations guide](docs/operations.md#container) covers migrations and process roles.

## Run locally

The development commands use Python 3.10+, Make and Docker Compose. Start the server and worker in separate terminals, or use `make all-in-one` after setup for a single process.

```sh
make setup
make dev
```

`make setup` starts PostgreSQL on loopback port 5471 and ClickHouse on 58124, applies the metadata migrations and enables the archive. Use empty databases for the first run. For an existing hybrid catalog, set `HEYA_METADATA_CATALOG_STORAGE=postgres` before using Make. Keep the generated `.env.clickhouse-password` private.

Open [the catalogue](http://127.0.0.1:3071/catalog). This development server runs the scheduler and reloads on code changes. Its unauthenticated catalogue permits local edits. Keep it on loopback and off reverse proxies.

To fetch data, start a worker in another terminal. Give the worker `HEYA_METADATA_TMDB_TOKEN` for the movie example. See [provider configuration](docs/providers.md) for other sources.

```sh
make worker
```

In a third terminal, submit a movie and check progress. This contacts TMDB on a cache miss.

```sh
make meta ARGS='movie ensure 603'
make meta ARGS='movie explain 603'
```

For a larger sample, `make seed` requests [these titles and sections](seeds/showcase.json) from live providers. Stop the processes with Ctrl-C and use `make down` to stop both stores while retaining their data.

For development alongside another server on 3071, use `HEYA_METADATA_LISTEN=127.0.0.1:3072 make dev` and open the catalogue on port 3072.

## Connect a Heya server

Issue a separate bearer token per installation. Store the token securely when it is printed. The database retains only its hash.

```sh
make -s meta ARGS='client add living-room'
```

Set `HEYA_METADATA_TOKEN` on the Heya media server. Its default service address is `http://127.0.0.1:3071`. Override it with `HEYA_METADATA_URL`. Use `make meta ARGS='client revoke living-room'` to revoke the token and its private receipts.

## Before contributing

Read the [contribution instructions](AGENTS.md) before you start.

Install rustfmt, Clippy, [Gitleaks v8](https://github.com/gitleaks/gitleaks) and [cargo-audit](https://github.com/rustsec/rustsec/tree/main/cargo-audit). Run `make hooks` once per clone to enable `.githooks`. If it reports an existing hook path or custom hooks, chain the repository hooks from your custom setup.

The commit hook requires `timeout` or `gtimeout` from GNU coreutils if your system lacks `timeout`.
It stops the commit after 13 seconds and allows one more second for tools to exit.
Run `make fmt` to format the workspace. Review the diff and stage the changes you want.
Run `git hook run pre-commit` with Git 2.36 or later to check the staged files again.

- Commits check staged files for whitespace errors, private files, leaked credentials and Rust formatting. The hook leaves your staging choices intact.
- Pushes scan outgoing history and check the exact committed files with rustfmt and RustSec. Version tag pushes also run strict Clippy and Rust tests. The advisory update requires network access.
- Run `make secrets`, `make check` and `make audit` manually as needed. Release CI also runs [integration tests](docs/operations.md#verification) and checks the container.

## Guides

| Guide | What it covers |
| --- | --- |
| [API and catalogue](docs/api.md) | Library lookups, both event feeds, languages, episodes, music and recommendations |
| [Operations](docs/operations.md) | Service roles, cron, storage, imports, recovery and [tests](docs/operations.md#verification) |
| [Providers](docs/providers.md) | Worker credentials, request spacing, quotas and throttling |
| [MusicBrainz mirror](docs/musicbrainz.md) | Signed snapshots, hourly updates, reconciliation and storage requirements |
| [Documentation style](docs/STYLE.md) | Writing rules for guides, README files, and agent instructions |
