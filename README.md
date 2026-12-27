# Heya Metadata

Heya Metadata collects facts, pictures and links for movies, TV, anime, music and books from many sources, and joins them into one catalog.
[Heya servers](https://github.com/HeyaMedia/HeyaServer) ask it what their files are. People can browse the same catalog as a website, such as [heya.media](https://heya.media).

## What it can do

- **Find a match.** A media server sends IDs, titles, durations or an audio fingerprint. It gets a record with a fixed ID, or a list of candidates to choose from.
- **Join sources.** One record combines TMDB, TVDB, MusicBrainz, AniDB, AniList, Fanart.tv, Deezer, Apple Music, Wikidata and [others](docs/providers.md). It names where each fact came from.
- **Tell what changed.** Servers follow a feed of changes and read only new versions.
- **Sort out anime.** It maps the seasons and episode numbers of different sources, and connects sequels and prequels.
- **Give viewing orders.** Franchises have a release order and, where it differs, a story order.
- **Recommend.** It gives similar titles, related artists, members of bands and shared credits.
- **Answer for MusicBrainz.** It can keep a copy of MusicBrainz, update it each hour and answer the [read requests of its API](docs/musicbrainz.md#answer-the-musicbrainz-api).
- **Show a website.** Every record has a page with pictures, trailers, previews and links, in the languages that the sources offer.

Books and audiobooks come only from files that the operator imports. No book source is connected yet.

## Use the public service

The service at [heya.media](https://heya.media) is open to use, for everybody:

- **Heya servers** use it by default. They need no token, no sign-up and no setting.
- **The website** shows the whole catalog without an account.
- **The MusicBrainz-compatible API** is at `https://heya.media/ws/2`.

Fair limits keep it usable for all. Anyone can also run their own service with their own provider keys.

## Get it running

This starts the published image with a local PostgreSQL. You need Git, Docker with Compose, and a free [TMDB API token](https://developer.themoviedb.org/docs/getting-started).

1. Clone the repository and start PostgreSQL.

   ```sh
   git clone https://github.com/HeyaMedia/HeyaMetadata.git
   cd HeyaMetadata
   docker compose up -d --wait
   ```

2. Save the settings in a file outside the repository, such as `~/heya-metadata.env`.

   ```sh
   HEYA_METADATA_DATABASE_URL=postgres://heya:local-dev-only@postgres:5432/heya_metadata
   HEYA_METADATA_TMDB_TOKEN=<your token>
   HEYA_METADATA_ENABLED=apple,deezer,wikidata,anilist
   ```

3. Create the tables.

   ```sh
   docker run --rm --network heya-metadata_default --env-file ~/heya-metadata.env \
     ghcr.io/heyamedia/heya-metadata:latest migrate
   ```

4. Start the website, the worker and the scheduler.

   ```sh
   docker run --rm --name heya-metadata --network heya-metadata_default \
     --env-file ~/heya-metadata.env -p 127.0.0.1:3071:3071 \
     ghcr.io/heyamedia/heya-metadata:latest serve --worker --cron
   ```

5. Open [the catalog](http://127.0.0.1:3071/catalog) and search for a movie.

The catalog starts empty and fills with what you search for and open.
The image is for Linux on AMD64. On another processor, [build the service](docs/develop.md#build-and-run).
Read [Run the service](docs/operations.md) before you let others reach it. The password in `compose.yaml` is for a local database only.

## Connect a Heya server

A Heya server needs only the address of the service. Set `HEYA_METADATA_URL` on it, such as to `http://127.0.0.1:3071`. It makes its identity itself.

On a service that others use too, you can give your own servers a token. Their lookups then go first at the providers.

1. Issue a token for the server. The command prints it once, and the database keeps only its hash.

   ```sh
   docker exec heya-metadata heya-metadata client add living-room
   ```

2. Set `HEYA_METADATA_TOKEN` on the Heya server to this token.

Use one token for each server. `client revoke living-room` takes it back.

## How the parts fit together

| Part | What it does |
| --- | --- |
| [Heya Metadata](https://github.com/HeyaMedia/HeyaMetadata) | This repository. It holds the shared catalog and the keys of the providers. |
| [Heya Server](https://github.com/HeyaMedia/HeyaServer) | Runs at somebody's home. It reads the files, keeps accounts and progress, and asks this service for facts. Files, paths and edits stay there. |
| [Heya Client](https://github.com/HeyaMedia/HeyaClient) | The app that shows the library and plays it. It talks to the server. |

The service is written in Rust. One PostgreSQL 18 database holds the catalog, the MusicBrainz copy and the queues.

## Help

Heya is young. One developer makes it and works with AI agents.

- Report a wrong match or a bug in the [issues](https://github.com/HeyaMedia/HeyaMetadata/issues). Add the address of the record.
- [Add a viewing order](viewing-orders/README.md) for a franchise. It is one YAML file.
- To change the code, read [Develop the service](docs/develop.md) and the [rules for contributors](AGENTS.md).

The [documentation index](docs/README.md) lists all guides. The [changelog](CHANGELOG.md) lists what changed.

## License

The code is under the [MIT license](LICENSE).
The data and pictures belong to their sources, and each source has its own terms. Check them before you run a public service. This license grants no rights to them.
