# API reference

This reference describes the HTTP API of Heya Metadata and the website that comes with it.

[Setup](../README.md#get-it-running) · [Interactive API](http://127.0.0.1:3071/docs) · [OpenAPI JSON](http://127.0.0.1:3071/openapi.json) · [Lookup tests](../tests/service/lookups.rs)

[Library lookups](#library-lookups) · [Event feeds](#two-feeds-two-cursors) · [Discovery](#discovery-and-enrichment) · [Languages](#languages) · [Recommendations](#recommendations-and-artist-connections) · [TV and anime](#tv-and-anime) · [Music](#artists-and-releases) · [Reach check](#check-an-address-from-outside) · [Catalog website](#catalog-website)

The links to `127.0.0.1` open the pages of a service on your computer.

### Open reads and own lookups

Nobody signs up. What a route needs depends on what it answers:

- **Open, without a token:** all reads of the catalog, such as records, search, documents, genres, studios, suggestions and changes. A search without a token asks the providers only a few times a minute. After that it answers from saved records, with `X-Heya-Search: unavailable`.
- **With an identity:** what belongs to one installation. These are `/v1/lookups`, `/v1/completions`, `/v1/limits`, `/v1/requests`, `/v1/discoveries`, `/v1/resolutions`, both `ensure` routes and `/v1/catalog/{id}/editions/search`. `POST /v1/exchange` needs one for `lookups`, `receipts` and `store_searches` only.

An installation makes its identity itself: `open_` and 64 random hexadecimal digits in lower case. Send it as `Authorization: Bearer <identity>` and keep it. The service knows it from its first use, and stores a hash of it and nothing about the caller. A token that an operator [gave out](../README.md#connect-a-heya-server) works the same way and goes first at the providers.

Answers to open `GET` routes say in `Cache-Control` how long you can keep them. A record that is not known yet holds for one minute.

Each deployment shares a catalog and change feed across its installations. Request outcomes and candidate tokens are private. Use separate deployments for different data access rights.

The API uses aide to generate OpenAPI from the routes and shared Rust types. Run `heya-metadata openapi` for an offline copy. The [Rust client](../crates/client/README.md) shares the API types with the server.

## Library lookups

A library scan sends structured IDs or search hints. Keep paths, private tags, local edits and playback state on the media server. Save the private request ID while work is pending. When a result is ready, bind its entity UUID to the local item and follow the entity's revisions.

The diagrams shorten UUIDs for readability. In this example a Deezer ID identifies Ado before MusicBrainz finishes.

```mermaid
sequenceDiagram
    participant H as Heya server
    participant M as Heya Metadata
    participant Q as Provider workers
    participant DB as PostgreSQL
    H->>H: Parse local tags, title, year and IDs
    H->>H: Save a durable intent and random key
    H->>M: POST /v1/lookups with artist evidence for Ado
    M->>DB: Search saved names and external IDs
    alt Verified and readable
        M-->>H: 200 ready · entity fdsa1234 and Location
        H->>M: GET /v1/catalog/fdsa1234
        M->>DB: Read the record
        M-->>H: Current snapshot and ETag
    else Unknown or incomplete
        M->>DB: Save private request and join or enqueue shared work
        M-->>H: 202 Accepted · Location and Retry-After
        H->>H: Save asdf1234 with the local item
        Q->>Q: Search or fetch by a supplied provider ID
        Q-->>M: Provider result
        alt Usable verified identity
            M->>DB: Commit the answer, the record, events and optional work
            Note over Q,DB: Deezer is ready. MusicBrainz can wait.
            H->>M: GET /v1/completions or /v1/lookups/asdf1234
            M-->>H: asdf1234 ready · entity fdsa1234
            H->>H: Bind fdsa1234 and schedule a durable read
            H->>M: GET /v1/catalog/fdsa1234
            M-->>H: Latest artist snapshot, revision and ETag
        else Only candidates
            M-->>H: Private outcome · needs_selection
            H->>M: POST /v1/lookups with choice and a fresh key
            M-->>H: Resolved entity or a new private request
        else No usable result within budget
            M-->>H: Private outcome · no_match or failed
            H->>H: Keep local evidence and any previous good record
        end
    end
```

## Many questions at once, whole documents

A media server that matches a library uses two calls. It asks in batches, and it reads complete documents.

1. `POST /v1/exchange` takes up to 64 `lookups`, 64 `receipts`, 32 `searches` of saved records, 64 `records` and 50 `editions`. The answers come in the same order, each with the `status` it would have had by itself. A pending lookup gives a request ID. Watch `GET /v1/completions` for it.
2. Every record that was found comes with a `document` address: `id`, `language` and `version`. Read it with one `GET /v1/documents/{language}/{id}/{version}`.

A document holds everything below its record, with all links: an artist with all albums, editions and songs, or a series with all seasons and episodes. An album of another artist, and every album of a very large artist such as Various Artists, has its own document. So has a song that is in none of these.

The version changes when anything in the document changes, and that address never holds other bytes. Its answer is the same for every media server, needs no token and says `Cache-Control: public, max-age=31536000, immutable`, so any cache can keep it. A version that is gone leads to the current one with `307`. `GET /v1/documents/{language}/{id}` is the fixed address of any public ID and always leads to the current version. For music, the public ID is the MusicBrainz ID.

A page of `GET /v1/changes` holds at most 500 rows. There is more while `next` is below `head`: read on from `next`.

After `GET /v1/changes` names a record, send its ETag in `records`. The answer is `304`, or the address of the new document, which can be read at that moment.

`heya-metadata-client` does this by itself for a client in `background` mode.

## Book and audiobook lookups

Use the existing private lookup endpoint for one edition. The Rust client accepts a [BookLookup](../crates/api/src/books.rs) through `Client::lookup_book`.
Use `book` for print and ebook editions. Use `audiobook` for a recording.
These kinds use the [reviewed book catalog](providers.md#reviewed-book-catalog). Omit sections.

| Evidence field | Meaning |
| --- | --- |
| `ids.isbn` | International Standard Book Number (ISBN). Heya validates the check digit and converts ISBN-10 to ISBN-13. |
| `ids.openlibrary` | Open Library edition key with the suffix `M`. |
| `ids.asin` | Ten-character Amazon Standard Identification Number (ASIN) for this edition or recording. |
| `query` | Book title. Omit file paths, chapter titles and personal tags. |
| `hints.book_conflict` | Set this flag when local files disagree. An exact identifier then requires review. |
| `hints.book.format` | `print`, `ebook` or `audiobook`. The format must agree with the kind. |
| `hints.book.openlibrary_work` | Open Library work key with the suffix `W`. Several editions can share it. |
| `hints.book.authors`, `hints.book.narrators` | Separate lists of up to 16 names each. Only recordings accept narrators. |
| `hints.book.language` | Edition language. The outer `language` selects the display locale. |
| `hints.book.published` | Edition date in `YYYY`, `YYYY-MM` or `YYYY-MM-DD` form. |
| `hints.book.publisher`, `hints.book.edition` | Publisher and edition statement. |

An automatic match requires a published edition that owns every supplied identifier and has no conflicting evidence.
Title searches rank up to 20 saved editions of the same kind. A title alone always requires selection, even for one candidate.
For `needs_selection`, read the candidates by catalog ID and compare `record.detail.data` before confirming a choice.
The recording and document use separate identities. A work key never becomes a catalog claim.

For `ready`, save the edition and follow the catalog change feed. Immediate decisions have no completion event.
For a miss, keep local document properties and any previous good snapshot.
Keep local artwork, chapter IDs and progress independent of catalog revisions.

## Submit and confirm

`POST /v1/lookups` takes one structured intent. Generate a new UUID per decision and persist the entire payload before sending. This example starts with a Deezer ID.

```json
{
  "key": "00000000-0000-4000-8000-000000000001",
  "evidence": {"kind":"artist","ids":{"deezer":"121146382"},"language":"en-US"},
  "sections": ["musicbrainz","apple","discography","lastfm","artwork"]
}
```

- `202 pending` returns the private `request_id`, status `Location` and `Retry-After`. Retry a lost POST with the same body and key. Changing the body under that key returns `409 idempotency_conflict`. Keys, outcomes and private events are retained for 30 days after completion.
- `200` returns a terminal `ready`, `needs_selection`, `no_match` or `failed`. Only `ready` binds an entity. All supplied ID claims must agree. Keep the existing binding on an inconclusive rescan.
- A name such as `{"kind":"person","query":"Alex"}` checks saved records first. A name alone never establishes identity. Without one that agrees on name, year, artist and length, the search continues at TMDB or MusicBrainz. A recording can then continue at the [store fallback](#recording-text-lookups-and-store-songs). Results are kept, so a later search finds them without a provider. The field `upstream` of older callers has no effect.
- To confirm a choice, send a fresh `key`, the chosen kind and language in `evidence`, and one selection field at the top level. Use `entity_id` for a hit's `id` or `candidate` for an installation-private provider token. An `id` without a saved record fetches it first. Repeat the requested sections. Tokens expire after 15 minutes or earlier if the source expires. Repeat the search with a new key if necessary.
- One verified source can satisfy the lookup. Heya schedules all missing sections supported by the configured providers and verified IDs. You can also name any distinct sections for this kind. Explicit requests wait up to one hour for prerequisites and capacity. A failed enrichment preserves the previous snapshot.
- Save the binding and a durable read task together. Always read the current entity on first binding in case its first change arrived before the request finished.

## Follow later updates

```mermaid
sequenceDiagram
    participant H as Heya server
    participant M as Heya Metadata
    participant Q as Provider workers
    participant DB as PostgreSQL
    Note over H,DB: asdf1234 is closed. Heya follows fdsa1234.
    Q-->>M: MusicBrainz returns release groups and a verified store link
    M->>M: Verify identity and combine saved sources
    alt Published data changed
        M->>DB: Commit a new revision and the upsert event
    else Unchanged, conflicting or unavailable
        M->>DB: Record source status and retain the good snapshot
    end
    loop Every 10–15 minutes, at startup or on explicit sync
        H->>M: GET /v1/changes with stream_id and after
        M-->>H: Ordered events, next and head
        H->>H: Filter to tracked IDs
        H->>H: Commit refresh tasks, redirects, deletes and cursor together
        opt fdsa1234 needs a refresh
            H->>M: GET /v1/catalog/fdsa1234 with If-None-Match
            M->>DB: Read the record
            M-->>H: 200 latest revision or 304 unchanged
        end
        H->>H: Save returned language, revision and ETag
    end
```

The shared event carries `seq`, `entity_id`, `language`, `revision`, `action` and an optional redirect target. `language` is always `und`: a change covers every language. `action` is `upsert`, `redirect` or `delete`. It never includes a client's request ID, query or file path. Another server that already uses Ado can pick up the new revision even if it never requested this enrichment.

## Two feeds, two cursors

| Feed | Scope | When Heya reads it | Recovery after `409 reset_cursor` |
| --- | --- | --- | --- |
| `GET /v1/completions` | One installation. One event per asynchronous terminal result, including misses, choices and failures. Synchronous results return directly. | While requests are pending, every 30 seconds, or every 5 while many are | Capture a new head, check outstanding request IDs via `GET /v1/lookups/{request_id}`, resume after that head. A missing receipt is parked as `request_expired`. |
| `GET /v1/changes` | All authenticated installations. Published entity revisions, redirects and deletions. | At startup, then every 10–15 minutes with jitter | Capture a new head, reconcile tracked IDs with `POST /v1/batch` in groups of 100, resume after that head. Refresh without old ETags after a restore. |

Both feeds accept `?stream_id=…&after=…&limit=…` and return `stream_id`, `head` and `next`. Start without a cursor. Save the stream ID and `next` only after committing that page's effects or refresh tasks. Use `next` as `after` until it reaches `head`. Each feed has its own cursor. Page sizes range from 1 to 500.

Completed private lookups expire after 30 days. The shared feed retains at least 90 days. A stale cursor returns `409 reset_cursor`. Reconcile all tracked locales on a reset. Follow `308` for merged IDs and `410` for retirements. Preserve local overrides.

Use `POST /v1/batch` to reconcile known items on first sync or after a reset. It preserves request order and returns `changed`, `unchanged`, `unknown`, `redirect` or `deleted`. Fetch changed records separately. In this example the client prefers Danish and previously saved English.

```json
{"language":"da-DK","items":[{"id":"00000000-0000-4000-8000-000000000001","language":"en-US","revision":4}]}
```

## Run the Heya consumer

This example uses the separate `heya` media server CLI. Migrate its own database with `heya migrate` first. Use a separate installation token per Heya server. Set `HEYA_METADATA_TOKEN` on the Heya worker or sync command. Set `HEYA_METADATA_URL` to override the default root `http://127.0.0.1:3071`. The first successful connection binds the Heya database to that root.

```sh
printf '%s\n' '{"kind":"artist","ids":{"deezer":"155448802"}}' |
  heya metadata enqueue artist-42 - --section musicbrainz,apple
heya metadata sync
heya metadata cached artist-42
heya worker
```

The CLI accepts parsed evidence at the scan boundary. `enqueue`, `cached` and `select` work offline.

Run `metadata select ITEM CHOICE_UUID` to queue a confirmation from the saved candidate list. A rescan with identical evidence preserves that decision. `enqueue --retry` starts a fresh intent. Parked provider failures still require an operator retry. The worker enables continuous sync only with a token. The separate metadata worker owns provider credentials.

## Discovery and enrichment

Use `POST /v1/discoveries` to resolve one item outside the durable scan flow. A cold discovery returns `202` with a private `Location` and `Retry-After`. Poll that location, then repeat the discovery when ready to verify every supplied ID. Use the resulting `entity_id` to read the combined record.

Use strings for IDs in both discoveries and lookup evidence. An episode's `tmdb_order` names the series, season and episode. Season zero is valid. Anime has its own identity space.

| Kind | Example primary evidence | Explicit additional sections |
| --- | --- | --- |
| `movie` | `{"tmdb":"603"}` | `watch`, `ratings`, `artwork`, `tvdb` where linked |
| `person`, `collection` | `{"tmdb":"6384"}` for a person | `tvdb` for linked people |
| `tv`, `anime` | `{"tmdb":"1396"}` or `{"tvdb":"81189"}` | `watch`, `ratings`, `tvdb`, `artwork`, `numbering`, `tvmaze` and `anime_lists` for mapped anime entries |
| `season`, `anime_season` | `{"tmdb_order":"1396/1"}` | `watch` on the native season |
| `episode`, `anime_episode` | `{"tmdb_order":"1396/1/1"}` | `ratings` with a verified episode IMDb ID |
| `artist` | `{"musicbrainz":"b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d"}` | `artwork`, `lastfm`, `apple`, `deezer`, `discogs`, `discography`, `release_groups`, `similar`, `top_tracks`, `tidal`, `spotify` |
| `release_group`, `release` | MusicBrainz group or edition UUID | `artwork`, `apple`, `deezer`, `discogs`, `tidal`, `spotify` with appropriate linked IDs |
| `recording`, `work` | MusicBrainz recording or composition UUID, or `{"openopus":"16406"}` for a work | `spotify` and `deezer` for recordings |

The `wikidata` section can supply search aliases and Wikipedia links for a verified item ID. TVmaze show IDs and supported TIDAL, Apple, Deezer or Discogs IDs can start their own records. A storefront album is an edition.

Shared names, barcodes or ISRCs never establish a global identity. An exact crosswalk can connect sources. Conflicting existing claims require review. The catalog retains numbers, scripts, credited names, join phrases, ordered media and tracks, roles, rating scales, art references and source evidence.

- `GET /v1/search?q=matrix&kind=movie&year=1999` searches saved titles, aliases and IDs. Use `limit` up to 100 and `offset` up to 10,000. Without an exact title, the first page also asks the providers and waits up to three seconds.
- `X-Heya-Search` tells how a search ended: `complete`, `running` or `unavailable`. Repeat a `running` search for the remaining results. `unavailable` means that a provider did not answer. It is not a miss.
- A search for `release_group` also reads the query as an artist and a title, in either order: `autobahn kraftwerk`. The artist's whole name has to be there. Albums with the same title come by votes, then by their number of editions.
- Search includes imported MusicBrainz records. Open a result with the returned `id`.
- A discovery with a `query` returns `needs_selection` or `no_match`. Optional local `hints` contain `cast`, `artist`, `duration_ms` and `track_count`. They rank the first 20 results. Names alone cannot confirm a match. Keep filenames, paths, private tags and sidecars local.
- An unknown IMDb ID can also request one TMDB find. A private candidate lasts 15 minutes. Send `{"candidate":"<token>"}` to `POST /v1/resolutions` to fetch or reuse the selected detail. Local candidates already have an ID. The media server saves the user's choice.

### Recording text lookups and store songs

Send `query`, `hints.artist` and `hints.duration_ms`, without `ids`. MusicBrainz results must then agree on artist, title, duration and version. If none agree, the search continues at the stores. If those find nothing, the result is `no_match`. A failed, paused or rate-limited search is never a miss.

See the [agreement rules](providers.md#recording-text-lookups-and-store-fallback).

A hint that the service does not know is ignored, so a newer server can ask an older service. Other parts of a request refuse unknown fields.

One agreeing song resolves without selection. `POST /v1/discoveries` returns `resolved` and `POST /v1/lookups` returns `ready`. A store-only record has a `deezer` or `apple` ID in `record.ids` and no `musicbrainz` ID. Each step is a separate provider request, so repeat a discovery while it returns `pending`.

#### Deezer number

`hints.clue` carries a Deezer number that the files named, such as one written in the form of a MusicBrainz ID. It is a clue and never an identity, so it does not go in `ids`. Send `deezer` with the album or track number. A clue for an album also needs `hints.track_seconds`, the length of each song.

MusicBrainz is still searched by name first. Where a store would be searched next, the service asks Deezer for that number instead. An album counts only when title, artist, number of songs and song lengths agree. A song needs its title and a length within 3 seconds, but not the artist.

The service then looks for the MusicBrainz release by barcode, or the recording by ISRC, and checks it the same way. A number that is gone or does not fit changes nothing: the search goes on as without it.

#### ISRC of a song

`hints.isrc` carries the ISRC that its files name: 12 letters and digits. It is checked like a number and asked only without a clue. With a clue it is compared with the ISRC of that record. See the [agreement rules](providers.md#recording-text-lookups-and-store-fallback).

A Deezer number also chooses between several recordings of one song that MusicBrainz cannot tell apart, such as the explicit and the clean one. The service asks Deezer for the number and keeps the one recording with its ISRC. When the ISRC fits none or several, the answer offers the same recordings as without the number.

#### Barcode and song lengths of an album

Some albums are entered twice. Two release groups with the same artist, title and date that share a barcode or a list of songs are offered once.

For an album, send `hints.barcode` when its files name one: 8 to 14 digits. A MusicBrainz release with that code answers the lookup when its artist and its own title agree too. Its release group may have another title. When several releases of one group agree, the group answers. A code without an agreeing artist and title is ignored.

Without a barcode, a release with exactly your title can lead to its group although the group has another title. One of the releases of the group must then have your year, and no other group may have such a release.

For an album, send `hints.track_seconds` with up to 200 song lengths. An album from a store search then binds only when each of your songs has a counterpart there. The lengths may differ by at most a tenth. Otherwise it returns `needs_selection` with that album. A song search allows the same tenth.

A release group among the candidates of a lookup has `songs_min` and `songs_max`: the fewest and the most songs of its official editions, or of all its editions when none is official. An edition with a disc of unknown length does not count.

Several agreeing songs or recordings return `needs_selection` with only those. A request without a duration or artist returns every MusicBrainz result for browsing. A store candidate has a `store` object and no `musicbrainz` field:

```json
{
  "id": null,
  "kind": "recording",
  "title": "Example Artist — Example recording",
  "date": null,
  "candidate": "30000000-0000-4000-8000-000000000001",
  "store": {
    "provider": "deezer",
    "id": "123456789",
    "title": "Example recording",
    "artists": ["Example Artist"],
    "duration_ms": 217000,
    "isrc": "XXAAA2400001"
  }
}
```

`duration_ms` and `isrc` are absent when the store has no value. Older clients can ignore `store`. Select the candidate like any other provider hit.

### Search the catalog website

The search box and suggestions cover artists, movies, TV and anime series, and people.
Punctuation and spacing can vary. For example, `dr peacock` finds `Dr. Peacock`.
This spelling rule also applies to aliases. It never merges two records.

Open **People** for cast and crew or **Collections** for linked film collections.
Credits can appear before a full profile is available.
Repeated credits use one entry per identifier. Opening an entry can load its details.
Use the MusicBrainz directory or the API's `kind` filter for albums, recordings and works.

## Read a record

Artist detail, sources, links, connections and discography accept either a MusicBrainz artist identifier or a Heya identifier.
`GET /v1/catalog/{id}` also accepts imported MusicBrainz identifiers for release groups, releases, recordings and works.
For every media kind, the first read returns the available metadata and schedules missing provider details. Each verified ID can unlock further providers for the same record.

Save the returned `record.id` for change events and batch checks.
The browser, API and catalog CLI share one record and one provider request.
Search, image requests and status checks stay passive.

### Loading linked records

A season, episode, album or track can start as a reference on another record.
Heya verifies that the parent still links to the requested ID before it loads the child.
The browser shows a preview and requests the child when you open it.
The API returns `202` and a private receipt while the worker fetches details.

The command `heya-metadata catalog get ID` returns the pending request ID or the saved record.
Repeat the command after the worker finishes.
If admission is full, the API returns `429`. A paused provider returns `503`.

### Limits

| Limit of one installation | Value |
| --- | ---: |
| Provider requests that its open lookups wait for (queue limit) | 100 |
| Requests in progress at once (request limit) | 64 |
| Requests that it starts in a minute | 12,000 |
| Requests to `heya.media` from one address, without those that a cache answers | 300 in 10 seconds |

Without a token from the operator, an address counts as one installation for the requests.

All installations with their own identity together may have 500 provider requests outstanding, and each always has at least 5 places. Those with a token from the operator have 500 more. At each provider the installations take turns.

A lookup needs no place in the queue when stored data or a waiting request answers it.
Some providers start less than one request every two seconds. Lookups that wait only for them take no place until 1,000 of them wait.
Follow-up work, such as optional sections, has its own share of 40.

`GET /v1/limits` reports the queue limit and the request limit with what is open. Every lookup answer repeats them in `Heya-Queue-Open`, `Heya-Queue-Limit`, `Heya-Request-Limit` and `Heya-Requests-Remaining`.
A `429` names the limit, `queue_full` or `too_many_requests`, and carries `Retry-After`. The one of `heya.media` comes from the proxy and has no JSON. Hold all requests for that long, then send them again.

With the queue full, send a lookup with `Heya-Queue: none`. The service then answers from what it holds or already asks for, or gives `204` and records nothing. The Rust client paces itself by these values.

`GET /v1/providers/stopped` lists the providers that the service does not ask at the moment, with `reason`, `since` and `until`. The list is empty while everything runs. Items that need such a provider wait and go on by themselves.
A parked failure returns `409` and requires an operator retry.
An unknown or unavailable link returns `404`.

Opening a parent does not queue its children.
A release group can request one verified edition to show its track list.
The worker uses new provider IDs to fill gaps on the same record.
Previous misses and failed requests follow the refresh and retry rules.

- `GET /v1/catalog/{id}` returns `revision`, `available_languages` and `record`. The latter contains typed `detail`, evidence, counts and the edition language. An explicit `POST /v1/catalog/{id}/ensure?language=da-DK` requests Danish detail from a provider that supports it. Use the ETag with `If-None-Match` for 304. Reading a linked item that is not saved yet starts its lookup and returns 202 with the request to poll.
- A series that was asked for the first time comes before its episodes do. Its record then has `filling: true`. Read it again after a minute, without `If-None-Match`.
- `GET /v1/catalog/{id}?view=head` has the same shape and answers sooner. It leaves out counts, watch offers, homepage, releases, broadcast, network and season order, and gives the first picture of each category. Show it first, and read the whole record or its links at the same time.
- `X-Heya-Freshness` describes the known source rows for that answer. `GET /v1/catalog/{id}/sources` shows each source with its state, error, attempts, freshness and the hash of its answer. Sections never requested are absent. A failed enrichment leaves the last good revision readable.
- `POST /v1/requests/batch` checks 1–32 provider receipts in a single read. Send a JSON array of request UUIDs. The response maps each known UUID to the same status as `GET /v1/requests/{request_id}`. Expired IDs and receipts belonging to another installation are omitted. Checking status never starts a fetch.
- `POST /v1/catalog/{id}/ensure?section=...` selects one provider resource. The default is `detail`. Missing applicable IDs give 400. A failed budget returns 409, saturated admission 429, and paused admission 503. Poll `GET /v1/requests/{request_id}` for queued work.
- These provider receipts expire on the next generation, revocation or cleanup after 30 days. Durable lookup outcomes have their own 30-day window.
- `GET /v1/catalog/{id}/links` accepts `relation`, `offset`, `limit` up to 100, `order`, `season`, `number` and `language`. Follow `next` while the page revision stays constant. A referenced ID can be a stub. Pass its provider reference to discovery to load detail explicitly. A filtered order can return multiple placements.

The source-specific movie routes `/v1/movies/tmdb/{id}` and `/v1/movies/tmdb/{id}/ensure` have their own revisions. Use the catalog revision for synchronization.

## Viewing orders

`GET /v1/viewing-orders` returns every franchise collection that has viewing orders, such as release order and story order, in one answer. Each collection has a catalog ID that the change feed names. The first order is the default.

An order lists movies, series and seasons with their catalog IDs. A season is titled with its series, such as `Arrow: Season 3`. `first_episode` and `last_episode` limit a season to a part of it; without `last_episode` the part runs to the end. An order leaves out titles that have not been read yet.

The answer has an `ETag`. Send it in `If-None-Match` to get `304` while nothing changed. The request never enqueues lookups.

A scheduled task keeps the orders. It reads the [packs](../viewing-orders/README.md) once a day, and it asks for titles that the catalog does not have yet.

### Anime collections

Sequels and prequels connect anime into one collection, from AniList relations with stored AniDB relations filling gaps. AniList wins when the two disagree, and the disagreement is logged.

- **Release order** lists seasons, parts of seasons and films by date, with side stories.
- **Story order** follows the chain. It exists only where it differs.
- Recaps are left out. So is any entry that cannot be matched to a season, an episode range or a film.
- A side story needs its parent in the collection, and either an AniDB side story relation or the same series.
- A collection is held back while its first series, or a season between two listed ones, cannot be placed.
- A franchise order from the packs or from our own files replaces the anime collection.

The `anime_collections` task logs each title it leaves out and why.

## Languages

The catalog defaults to English. Choose **Language** in Details or pass `?language=ja-JP`. Each record lists `available_languages`. Changing languages reads saved text. Request provider enrichment with `ensure` when needed.

Titles and descriptions fall back independently through exact, compatible and saved languages. Check `record.evidence.title` and `record.evidence.overview` to see which text won. `und` can expose an untagged original title. Use a separate ETag per requested locale. Store the returned `record.language` with `revision` for batch comparisons. Translation changes can affect several locales at once.

## Recommendations and artist connections

Use [the artist explorer](http://127.0.0.1:3071/music/connections) or read the saved relationships directly. These requests never enqueue lookups.

| Request | Result |
| --- | --- |
| `GET /v1/catalog/{id}/similar` | Recommendations and similar titles for one seed |
| `POST /v1/recommendations` | Ranked suggestions for 1–50 published UUIDs in `seeds`, with optional `kinds` and up to 1,000 IDs in `exclude` |
| `GET /v1/artists/{id}/connections` | Memberships, shared credits and related artists, up to 15 per class |
| `GET /v1/artists/{id}/guests?name=` | The artists of this name that MusicBrainz credits together with the artist on a recording or a release. Exactly one proves who the guest is |
| `GET /v1/artists/{id}/move-proof?record=` | Whether an album record is this artist's among several of one name: MusicBrainz credits it so, or MusicBrainz releases prove the artist's shop pages and none speaks against them |
| `GET /v1/artists/{id}/memberships` | Band members and groups with instruments and periods. Discogs members fill in for a group that MusicBrainz lists none for |
| `GET /v1/artists/{id}/videos` | Up to 48 YouTube links of MusicBrainz video recordings, the artist's own first |

The first two endpoints accept `limit` from 1 to 100 and default to 25. Suggestions exclude seeds and explicit exclusions. They group by Heya UUID or by exact typed provider ID and rank by distinct seeds, providers and reciprocal rank. `saved` signals a published record. `because` preserves each provider's target, rank and score.

Several anime seasons can recommend the same title. The catalog combines repeated IDs and verified [Anime Lists matches](operations.md#anime-mappings) before counting or paging. `recommendation_sources` retains the best rank per provider and breaks ties by higher score. Ambiguous IDs stay separate even if names match.

Provider sections include `listenbrainz`, `lastfm_similar`, `similar` (Deezer), `apple_similar` and `trakt`. The worker checks all applicable sources under the [shared provider budgets](providers.md). Suggested targets are never fetched recursively.

Browse `GET /v1/studios` and `/v1/studios/tmdb/{kind}/{id}` for studios and networks. Use `/v1/genres` and `/v1/genres/titles?genre=Drama` for screen titles. Pass `group=music` to both genre routes for artists and album groups. Page with `limit` and use the returned `next` as `offset`.

## Charts

Lists for a start page. The worker reads them from TMDB and ListenBrainz, the front lists of films and series every six hours and the others once a day.

| Request | Result |
| --- | --- |
| `GET /v1/charts` | The lists, and the genres, studios and networks that have one |
| `GET /v1/charts/movies/{list}` and `/v1/charts/shows/{list}` | `trending`, `popular` or `upcoming` |
| `GET /v1/charts/albums/{list}` | `new`, `upcoming` or `popular` |
| `GET /v1/charts/artists/popular` | The artists of the last month with the most listeners |
| `GET /v1/charts/movies/genre/{id}`, `/movies/studio/{id}`, `/shows/genre/{id}`, `/shows/network/{id}` | The best known titles, by TMDB's number |

Page with `limit` (1 to 100, 40 at first) and use the returned `next` as `offset`. `id` is empty while the title has no record. Look it up by its number in `ids` then. A series with a record also has its `tvdb` number there, and `anime` says whether it is one. A front list that was not read yet has no items.

## Check an address from outside

`POST /v1/reach` tells a media server its public address and checks one port there. It needs no token, connects only to the address that asks, and stores nothing.

| Request | Result |
| --- | --- |
| `{}` | `address`, the public address of the caller |
| `port` and `secret` | `open` says whether the caller's own server answered at that port |
| Also `name` | `leads_here` says whether the domain has the address of the caller. `secure` says whether the server answers there over HTTPS with a valid certificate |

`secret` holds 32 random bytes as 64 lowercase hexadecimal digits. Make a new one for each check.
The service must see the address of the caller through Cloudflare. Otherwise `address` is `null`.

`open`, `leads_here` and `secure` are `null` when the service cannot tell. `same_address` says that the service and the caller share one public address, so the check proves less.
The [interactive API](http://127.0.0.1:3071/docs) describes what the server must answer.

## TV and anime

### Regional viewing options

TMDB supplies watch providers on movie, series and native season lookups. Use `section=watch` to fill gaps. Read `record.watch.regions.DK.offers`, resolve provider IDs in `record.watch.providers` and display `record.watch.attribution` with the offers. Categories are `stream`, `free`, `ads`, `rent` and `buy`. Use `title_url` when supplied, otherwise the regional TMDB `url`.

Episodes inherit their native season's offers even when TheXEM changes the visible season. Fall back to the parent series only when the season lacks `watch`. An empty `regions` means the provider reported no offers. The catalog chooses a market from browser preferences, accepts `?region=DK` and falls back to US offers.

For premiere dates and broadcast schedules, request `section=tvmaze`. A TVmaze ID costs one call. A TVDB or IMDb lookup costs one more. Show `record.detail.data.broadcast` with its `source_url` and credit [TVmaze](https://www.tvmaze.com/api#licensing) under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).

### Anime season order

Request `section=numbering` for a series with a TVDB ID. If TheXEM has a map for it, Heya shows its seasons, for anime and other series and for any number of seasons:

- Scene seasons count. AniDB's count where the scene knows one season and AniDB several.
- An episode is found in the map by its TVDB number. One that the map does not know keeps TVDB's place. Specials follow the map.
- Seasons after the end of a map move on like its last two, if both moved whole and equally far.
- Seasons of a map that would put two episodes on one place are left out. The series keeps its own order if nothing is left, if a season would go missing or if the seasons would lose their order.

Each `placement` link of the series gives the place as a placement with the scheme `thexem`, beside those of `tvdb`, `scene` and `anidb`.

An anime series without a TheXEM split can carry `heya_absolute` placements on its TVDB links. Each names the season, episode and absolute position. Heya publishes them only when the TVDB positions are unique and complete, and TVDB and TMDB have the same seasons.

Follow `relation=season` on the series, then `relation=episode` on the season. For a series with one season at its provider, `detail.data.season_order` gives the inclusive source ranges. Episode UUIDs and TMDB addresses remain stable. `relation=source_season` preserves each original season that the order replaces. To find a particular placement, use `GET /v1/catalog/{id}/links?order=thexem&season=2&number=1`. See [anime mappings](operations.md#anime-mappings) for imports and entry details.

## Artists and releases

A Deezer or Apple Music artist can gain a MusicBrainz ID later. Request `section=musicbrainz` or discover the MBID directly. A verified storefront URL can confirm the existing UUID. A conflicting Last.fm MBID parks that source. Two independently published profiles require a [reviewed correction](operations.md#operator-commands).

### Names in other scripts

Send 1 to 500 IDs of songs, albums and artists as `ids` to `POST /v1/catalog/names` to read their names in another script than the title.
A Japanese song has its English and romaji names there, and a song with a Latin title has its Japanese one.
The response is a list with the `id` and the `names` of each known song or album, the best known first.

| Field | Content |
| --- | --- |
| `name` | The name as the source writes it |
| `language` | The language that the source states, if any. `ja` in Latin letters is romaji, or an English name on a Japanese release |
| `source` | `release`, `alias`, `store` or `hint`. A `hint` can be misspelled. Use it for search only |

The service reads saved data only.

### Genres of many items

Send 1 to 500 item IDs as `ids` to `POST /v1/catalog/genres` to read only their genres.
The response is a list with the `id` and the `genres` of each known item. The names and their order are those of the full record.
The service reads saved data only.

### Explicit songs

Send 1 to 500 item IDs as `ids` to `POST /v1/catalog/explicit` to read which of them are explicit.
The response is a list with the IDs of the songs that Deezer or Apple calls explicit. A song that is not in it is not explicit, or no shop says.
The service reads saved data only.

### Related anime

Send 1 to 500 item IDs as `ids` to `POST /v1/catalog/anime-relations` to read which anime belong to them.
The response is a list with the `id` and the `related` anime of each item that has any, oldest first.
A related anime has an `id`, a `relation` such as `Sequel` or `Side Story`, a `kind` and a `title`. The `format`, the first day as `date` and the `poster` are there if they are known.
The `record` is the film or the series that the anime is, with its `id`, `kind`, `title`, `season` and `poster`. It is there if Anime Lists names exactly one and the service has it.
The service reads saved data only.

### Series of albums

Send 1 to 500 MusicBrainz IDs of release groups and releases as `albums` to `POST /v1/catalog/album-series`.
The response is a list of the series that they are part of. Each has an `id`, a `title` and all its `albums` in order.
An album has an `id`, a `title`, a `year` and the `number` in the series. `release` is true when the ID is that of a release.
Special editions mostly have no `number`.

A chart or the nominees of a prize are series at MusicBrainz too. The service leaves them out: in a series, at least half of the albums begin with its name.

### Music credits

Send MusicBrainz IDs to `POST /v1/catalog/credits` to read who made each recording.
Send all recordings of an album in one request.

| Request field | Content |
| --- | --- |
| `recordings` | Up to 500 recording IDs |
| `releases` | Up to 16 release IDs |

The response maps each ID with credits.
A recording has `credits` and the `works` that it performs. Each work has an `id`, a `title` and `credits`.
A release has a list of credits.

Each credit has a `role`, `attributes`, a `name` and an `artist` ID.
`role` is the MusicBrainz relationship type. `attributes` holds instruments, voices and qualifiers.
`name` is the name as credited.

A performed work has `marks` such as `cover`, `live` or `instrumental`.
`places` of a recording and `release_places` say where it was recorded, mixed or mastered, with the `city` of a studio.
`labels` holds the labels of each release, with the catalog number.

The service reads only its local MusicBrainz copy.
It returns `503` until that copy is published.

### Versions, remixes and samples

Send 1 to 8 recording IDs as `recordings` to `POST /v1/catalog/song-families`.
The response maps each ID with its family. A recording without one is absent.

| Field | Content |
| --- | --- |
| `works` | For each work that the recording performs: `items`, one recording for each other artist, and `total` |
| `works[].cover` | MusicBrainz marks the recording itself as a cover |
| `works[].original` | The first recording. It is null unless a recording by somebody else is marked as a cover and the earliest dated one has one artist only |
| `links` | Recordings by `kind`: `samples`, `sampled_by`, `remix_of`, `remixes`, `mashes_up` and `mashed_up_in` |

A list holds up to 50 recordings, the most released one first. `year` is that of the first dated release.

### MusicBrainz release groups

An artist profile can include only the first 25 groups. Use `section=release_groups` to request the first 100. Compare `record.metrics["musicbrainz.release_groups.through"]` with `record.metrics["musicbrainz.release_groups.total"]`. While behind, request the next offset, such as `release_groups:100`, up to 1,900. Each page has its own budget. A changed total can reset the contiguous range.

### Artist names

An artist record has two lists:

- `aliases` holds every other name and spelling, for search. This includes MusicBrainz search hints, which are misspellings and other things that people type.
- `names` leaves search hints out, except one that a credit or a legal name also gives. Use it to decide whether two names mean one artist.

A record without `names` says nothing about that. Saved records get the list at their next refresh.

### Discographies and tracks

`GET /v1/catalog/{artist_id}/discography` lists groups newest first, with undated releases last. Each includes aliases, category, version links and the IDs of editions with saved track lists. Original records remain accessible through `/links`.

Grouping uses verified links, multilingual titles, type, dates and track order. Distinct MusicBrainz groups, different concerts and ambiguous candidates stay separate. Inspect `grouped_by` or [review editions](operations.md#review-editions) when a heuristic is wrong. Scores indicate the weakest grouping rule, ranging from 65 for a cross-script date match to 100 for explicit identity or operator review. The design draws on [SoulSync's grouping approach](https://github.com/Nezreka/SoulSync/blob/6bc624870204b8fcba9a599e4aadfbe8e81eff3f/core/edition_grouping.py).

The [album track list](../src/catalog/tracklist.rs) preserves disc order and repeated positions. **Details → Track titles** defaults to MusicBrainz, Deezer, then Apple Music per row. Provider logos identify matched tracks. Conflicting ISRCs block matches. Matches across scripts need lists of the same length, with at least three tracks and aligned positions. The pair and at least 80% of the list must agree within 2.5 seconds.

`GET /v1/catalog/{recording_id}/recordings` compares up to 1,000 saved recordings by artist, duration and ISRC or normalized title. It returns up to 20 suggestions. Display grouping and recording suggestions leave identities intact.

`GET /v1/catalog/barcode/{code}` lists the saved MusicBrainz releases with a barcode, with their release group and credited names. Use it to check a barcode from your files against every song yourself: a code alone proves nothing.

`GET /v1/catalog/{id}/versions?title=..&also=..` lists other saved recordings by the artist with either title, with length and albums. Nothing is fetched.

`GET /v1/catalog/{id}/editions?songs=12` takes a release or release group ID and answers the saved editions of that album with the songs of each (title, disc, position, length): the release itself, the releases of its group, and releases of the same artist with the same title. It reads saved data only and queues nothing. An answer holds 60 editions at most, those whose song count is closest to `songs` first, and `more` says that others were left out. Send its ETag in `If-None-Match` to get 304 while nothing changed.

An unattended media server asks for the editions of up to 50 albums in `editions` of `POST /v1/exchange`: each with `id`, `songs` and the `hash` it has. An answer whose hash still holds says `unchanged` and leaves the editions out. A full answer gives the rest the status 413, and they are asked again. Stored data only.

`POST /v1/catalog/{id}/editions/search` searches Deezer for the album's title and first artist, reads up to three of the albums found, and says `pending`, `done` or `unavailable`. It uses the normal provider queue, and a saved answer is not asked again.

A media server should ask only in two cases: the songs of its matched record do not all fit its files, or no edition of a release group is known.

## Catalog website

`serve` also serves the catalog website. Opening an item that is not saved yet loads it for every visitor through a same-origin POST. The worker verifies the saved relationship before fetching. An album without tracks can request a linked edition. Browsing never crawls a discography or a whole season.

### Provider progress

Each record page displays saved metadata immediately. While the worker fetches more details, the page shows one status per provider. The browser reads `GET /catalog/{id}/enrichment` using the saved Heya ID and the displayed language (`?lang=en-US`, for example) and follows changes on the same-origin WebSocket at `/catalog/{id}/enrichment/live`. If the connection fails, the browser polls the HTTP endpoint instead. Both endpoints are read-only.

The browser watches for up to 30 seconds. When the work settles, it refreshes the record once if a newer revision is available. If someone is using the page, **Show updated details** lets them choose when to refresh. Work continues in the background after the timer expires.

An in-flight lookup or a newer revision than the rendered one prevents HTML caching. A settled public page can be cached again. Image caching is independent.

### Search engines

Search engines read `/robots.txt` and the sitemap index at `/sitemap.xml`. The sitemaps list saved records and browse pages only. Unsaved items, searches and records known only from the MusicBrainz mirror send `X-Robots-Tag: noindex` until they are saved. Each page has a canonical link, a preview card and schema.org JSON-LD. Scores from other sites never appear as `aggregateRating`.

A saved translation has its own address, such as `/catalog/{id}?lang=ja`, and each page lists the others as `hreflang` alternates. English has no parameter. A language with no saved text still renders, with English as its canonical page. The older `?language=ja-JP` form redirects permanently to `?lang=ja`.

### Artwork

The browser uses a [WebP cache](operations.md#image-cache) for previews and opens originals directly. The API retains `artwork[].path` and `links[].image`. Optional `thumbnail` and `image_thumbnail` hold explicit previews. Prefix relative TMDB originals with `https://image.tmdb.org/t/p/original`.

Fanart votes appear as `likes` when available. `image_source` identifies a different artwork provider on a link. Artist covers require an exact MusicBrainz release-group ID. Read cast and guest portraits via `relation=cast` or `relation=guest_stars`.

### Playback

**Play album** preserves track order. **Play artist** builds a queue from saved albums and top tracks, collapsing repeated recording IDs. The browser resolves the current track and up to three upcoming matches. It embeds only the current video, tries a Deezer preview when needed and skips unavailable tracks. Artist pages reuse fresh matches. Trailers use saved video IDs.

Local requests use same-origin POST with `X-Heya-Local` set to `queue`, `youtube` or `preview` respectively at `/catalog/{id}/queue`, `/catalog/{parent}/youtube/{id}` and `/catalog/{parent}/preview/{id}`. Poll pending matches with GET on the same path. Media streams directly from the provider. Playback leaves catalog revisions unchanged. See [worker configuration](providers.md#playback).
