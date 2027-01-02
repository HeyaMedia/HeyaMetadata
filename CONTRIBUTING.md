# Contribute to Heya Metadata

This guide is for everybody who wants to help with the catalog behind heya.media. It explains how to run a checkout, test a change and send it.

You can help without code: [report a wrong title, picture or connection](https://github.com/HeyaMedia/HeyaMetadata/issues), or [add the viewing order of a franchise](viewing-orders/README.md). Is the fact wrong at the source too? Correct it there, and Heya follows.

## How the parts fit together

![Heya Client talks to Heya Server over HTTP and WebSocket, and other apps do so over HTTP. The server keeps its data in PostgreSQL and a data directory, reads your media and asks Heya Metadata, which asks sources such as TMDB and MusicBrainz. The client and the server are built with the crates of HeyaShared.](docs/images/parts.svg)

The service asks the sources, joins their answers into one record for each title, and keeps the result in a PostgreSQL database of its own. Heya servers ask it with names, IDs and fingerprints. It never learns who asks, or what somebody plays.

| You want to change | Look in |
| --- | --- |
| The API or the website | `src/http/` |
| How a file name or an ID finds its title | `src/catalog/` |
| Requests to a source | `src/movies/` |
| The copy of MusicBrainz | `src/musicbrainz/` |
| The order of a franchise | `viewing-orders/` |

[Code map](docs/develop.md#code-map) lists every folder.

## Set up

You need Rust, CMake, pkg-config, Make, Python 3.10 or later, and Docker. [Develop the service](docs/develop.md#prerequisites) has the details.

1. Fork and clone the repository.
2. Run `make setup`. It builds the service, starts PostgreSQL and creates the tables.
3. Run `make dev`.
4. Open `http://127.0.0.1:3071/catalog`.
5. To fill the catalog, set `HEYA_METADATA_TMDB_TOKEN` to a free [TMDB token](https://developer.themoviedb.org/docs/getting-started) in a second terminal and run `make worker`.
6. Run `make hooks`. Git then looks for secrets before each commit.

## Test

| What you changed | Command |
| --- | --- |
| Anything | `make fmt`, then `scripts/test-changed` |
| Before you send it | `make check` |
| Queries, lookups, the scheduler or the import | `make acceptance` |

Tests use invented answers and never ask a real source. `scripts/test-changed --list` shows what it would run.

A rule for matching must help every library, not one title. Show cases that it makes right, and cases that it must leave alone. A wrong match is worse than no match.

Read the [rules for contributors](AGENTS.md) before your first change.

## Before you write code

- **A small correction** needs no question. Open a pull request.
- **A new feature, or a change that people see,** needs an [issue](https://github.com/HeyaMedia/HeyaMetadata/issues) first. Say what you want to do and wait for an answer. That protects you from work that nobody can take.
- **A first task:** Look for an issue that says so, or ask for one in an issue.

## What a good change looks like

- It does one thing, and its description says what is different for a person.
- It has a test that fails without it, when it changes behavior.
- It uses a function or component that exists, before it adds another one.
- It changes the guide that describes the behavior, in the same pull request.
- It holds only invented names, titles, hosts and media. Never add a file from your own library.

Tools that use AI are welcome. You answer for the result: read every line, run it, and be able to explain it.

## Send it

1. Fork the repository and make a branch.
2. Make the change, and run the checks above.
3. Open a pull request against `main`. Name the checks that you ran, and what you did not check.

Pull requests start no workflow on GitHub, so nobody sees a green or red mark. A maintainer runs the tests before the merge.
Your change then has the [MIT license](LICENSE), as all the code here.

## Report a security problem

Open an issue that says only that you found one, without details. A maintainer answers how to send them.

## Be kind

People of every experience write here. Talk about the change, not about the person.
