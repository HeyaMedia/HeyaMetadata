# Heya Metadata: rules for contributors

These rules apply to people and AI agents who change the metadata service.
If several people share one checkout and your change would break their build, work in a worktree: `scripts/worktree new NAME`.

## Before you edit

1. Read [Develop the service](docs/develop.md) to build, run and test it.
2. Read the [schema rules](migrations/README.md) before you change a query or a table.
3. Read [Providers](docs/providers.md) before you change a request to an outside source.

## Code

- Keep the API compatible. Heya servers of older versions still call it.
- The types in `crates/api` define the API. Check examples against the output of `heya-metadata openapi`.
- Add a numbered migration for a schema change. Never edit a migration that is on `main`.
- Keep request spacing, quotas and `Retry-After` of each provider. Tests use synthetic providers, never live ones.
- A name alone never proves identity. A wrong match is worse than no match.
- Write a rule for matching so that it helps every library. Do not write it for one title.

## Privacy and secrets

- Never write tokens, keys or signed addresses to logs, fixtures or commits.
- Accept no file paths, user names or listening history from a media server.
- Answer anonymously. Require no sign-up, token or server identity. Never keep a list or count of the servers that ask. Share turns and enforce limits by network address in memory only.

## Texts

- Follow the [documentation style](docs/STYLE.md) for guides, README files and command help.
- Check each command in a guide against `heya-metadata --help`.
- Update the [documentation index](docs/README.md) when you add or remove a guide.

## Local tests

- Run `scripts/test-changed` for changes since `origin/main`. It checks migrations, API examples, client protocol and document fields.
- Use `scripts/test-changed --list` to see the selection. With no recent coverage, it uses the changed modules.
- Run `scripts/test-changed --record` in a clean checkout with cargo-affected and nextest to share coverage across local copies.

## Before you commit

1. Run `make fmt` and `make check`.
2. Run `make acceptance` when you change queries, lookups, the scheduler or the import.
3. Add an entry to `CHANGELOG.md` for what an operator or a client notices.
4. Name the commands that you ran, and what you did not check.
