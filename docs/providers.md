# Providers and rate limits

This reference lists the sources of the catalog, the keys that they need, and how the service keeps their limits.

[Setup](../README.md#get-it-running) · [Worker configuration](#worker-configuration) · [Request spacing](#request-spacing) · [Quotas and recovery](#quotas-and-recovery)

## Worker configuration

Supply secrets to workers through the deployment secret manager. Never place tokens in fixtures, source files, command arguments or logs. Verify your provider permissions, retention terms, credits and distribution rights for the deployment. This service does not grant rights to data or media.

| Provider | Worker configuration and scope |
| --- | --- |
| [TMDB](https://developer.themoviedb.org/docs/faq), [OMDb](https://www.omdbapi.com/), Fanart | `HEYA_METADATA_TMDB_TOKEN`, `HEYA_METADATA_OMDB_KEY`, `HEYA_METADATA_FANART_KEY` |
| [TVmaze](https://www.tvmaze.com/api), [TVDB](https://thetvdb.github.io/v4-api/), TheXEM | TVmaze can use a TVDB or IMDb ID. TheXEM uses a TVDB series ID. Use `HEYA_METADATA_TVDB_API_KEY` for worker login, or supply an existing bearer in `HEYA_METADATA_TVDB_TOKEN`. An explicit bearer takes precedence. |
| [MusicBrainz](https://musicbrainz.org/doc/MusicBrainz_API), [Cover Art Archive](https://musicbrainz.org/doc/Cover_Art_Archive/API) | One MusicBrainz start per 1.1 seconds across replicas. Artwork reads JSON indexes only. Archive transfers consume separate attempts. |
| Optional stores | `HEYA_METADATA_ENABLED=apple,deezer,wikidata,openopus,kitsu,anilist` enables the listed adapters. Discogs uses `HEYA_METADATA_DISCOGS_TOKEN` and Last.fm uses `HEYA_METADATA_LASTFM_KEY`. |
| [TIDAL](https://developer.tidal.com/documentation/api-sdk/api-sdk-authorization), [Spotify](https://developer.spotify.com/documentation/web-api/tutorials/client-credentials-flow) | Set `HEYA_METADATA_TIDAL_CLIENT_ID` and `HEYA_METADATA_TIDAL_CLIENT_SECRET`, or the corresponding `HEYA_METADATA_SPOTIFY_CLIENT_ID` and `HEYA_METADATA_SPOTIFY_CLIENT_SECRET`. Artist and album data use direct MusicBrainz URL relations. With both Spotify settings absent, the worker verifies known artist, album and track links through [Spotify oEmbed](https://developer.spotify.com/documentation/embeds/reference/oembed) and adds the title as a search alias. A partial credential pair disables automatic Spotify jobs. The worker never switches modes after a provider error. It keeps audio previews, embedded HTML and Spotify artwork out of catalog records. |
| Anime detail | `HEYA_METADATA_ANIDB_CLIENT` is the registered lowercase client name for AniDB HTTP API version 1. Its endpoint uses plain HTTP and receives only the client name, version and anime ID. Every AniDB request sends the user agent `heya-media/1.0 anidb-titles-sync`. MyAnimeList uses `HEYA_METADATA_MAL_CLIENT_ID`. Kitsu and AniList need their individual opt-ins. |
| Additional recommendations | Apple Music uses `HEYA_METADATA_APPLE_MUSIC_TOKEN` and a US catalog ID. Trakt uses `HEYA_METADATA_TRAKT_CLIENT_ID` and an IMDb ID. ListenBrainz uses a verified MusicBrainz ID. |
| Playback | `HEYA_METADATA_YOUTUBE_API_KEY` enables video search. Include `deezer` in `HEYA_METADATA_ENABLED` for short previews. |

TVDB supplies aired positions for TV and anime. [TVDB episode and season records](../src/catalog/tvdb.rs) can fill missing seasons while preserving existing season links and TheXEM splits. On a request for a missing episode, Heya first checks the kept TVDB series answer for that exact episode ID. It verifies the parent series and the current source generation before publishing. A bulk request with `queue_missing` disabled only reads published records.

TVDB, TIDAL and Spotify login requests each count as one charged call. Generated tokens are reused only in worker memory. A fresh worker may need another login. The fixture origin rejects real credentials. Use the same provider configuration on all replicas.

### Music videos

Use `GET /v1/artists/{id}/music-videos` to read saved video metadata. This request spends no provider credits.
The service keeps distinct MusicBrainz video recordings, including recordings with no link.
An exact shared video ID connects additional sources. A shared title alone leaves separate entries.
Only `confirmed` counts toward the library. Keep entries with `candidate` set to `true` for review.
Keep each provider ID with the work. Stronger evidence can change the preferred ID.

1. Configure the worker with `HEYA_METADATA_AUDIODB_KEY` for TheAudioDB and `HEYA_METADATA_YOUTUBE_API_KEY` for YouTube.
2. For [IMVDb](https://imvdb.com/developers/api), set `HEYA_METADATA_IMVDB_KEY` and include `imvdb` in `HEYA_METADATA_ENABLED`.
3. Check publication rights before you run `heya-metadata sources show imvdb` or `heya-metadata sources show audiodb`.
4. Run `heya-metadata sources videos ARTIST_UUID` for one known artist. Use the public Heya ID.
5. Add `--youtube` for one [YouTube metadata search](https://developers.google.com/youtube/v3/docs/search/list) if due.

During a bulk album refresh, the worker reserves one in eight background turns at TheAudioDB for artists and one for songs. It gives unused turns to the oldest due request. The provider’s spacing, quotas and retry times still apply.

TheAudioDB uses up to 25 due recording IDs per invocation. Repeat the command to cover more tracks.
Use `heya-metadata sources read audiodb` to extract links and directors from existing answers without fetching them again.
Show the provider links with the data.

When IMVDb is public and enabled, normal artist enrichment queues credits for artists with one distinct active MusicBrainz link to an IMVDb profile. Reading a video list alone queues nothing. YouTube suggestions still require an explicit request.

IMVDb needs an artist profile link in MusicBrainz. The worker reads its numeric ID, then checks the slug in the [entity API](https://imvdb.com/developers/api/entities) before saving lead and featured credits. Only the API request carries the key.
The initial limits are one request every 1.5 seconds and 250 jobs per rolling day. Repeat lookups wait seven days.
YouTube returns up to 50 suggestions per search. It shares the playback budget and waits 14 days between artist searches.
The service expires both sources after 25 days. Follow the [YouTube developer policies](https://developers.google.com/youtube/terms/developer-policies) when caching candidate data.

### Playback

After a play request, the [worker](../src/movies/video.rs) checks up to eight YouTube matches for artist, title, version, duration, channel and availability. It reuses matches for 14 days and misses for one day. An [embed refusal](https://developers.google.com/youtube/iframe_api_reference#onError) is still possible. The browser streams directly from YouTube or Deezer.

Deezer preview addresses are signed and expire. Heya keeps Deezer's album answer and uses its addresses for five minutes. Playback does not publish a catalog revision.

### Lyrics availability

The worker checks [LRCLIB v2 search](https://lrclib.net/docs.md) for recording IDs and availability flags. Enable the index with `heya-metadata sources show lrclib` after the worker starts. An opened MusicBrainz recording needs one artist and a duration. The title, artist and any known album must agree, the duration must be within two seconds, and the best match must be unique. For multiple editions of a known recording, the closest duration wins, then a single named after the song. A full page without a match allows one more search by album. An inconclusive search preserves a known ID. Results can renew after 30 days, misses after 14 days. The initial budget is 2,500 jobs per rolling day, one start every 1.1 seconds.

For Genius, set `HEYA_METADATA_GENIUS_TOKEN` and include `genius` in `HEYA_METADATA_ENABLED`. Song lookups can run privately. Public records remain off. The media server keeps its own lyrics preferences and asks for text only on demand.

## Recording text lookups and store fallback

The [recording search](../src/catalog/store_search.rs) applies to a `recording` text search without IDs. A failed, paused or rate-limited request ends the lookup without a match. A Deezer search with an unusable answer is skipped, and Apple decides.

With an artist and a duration, Heya sends MusicBrainz one quoted `recording` and `artist` query. It escapes Lucene characters and reads up to 100 results. Only agreeing recordings count, and video recordings never do. One agreeing recording binds if the result list is complete. Several become candidates, because a request carries no album to choose between them.

Answers to a search, including empty ones, stay fresh for 7 days, so daily scans do not ask again.

Without an artist or a duration, MusicBrainz receives the title alone. Every result stays a candidate for a person to browse.

Deezer text search is on by default. Set `HEYA_METADATA_DEEZER_SEARCH=false` on the API and the worker to turn it off. The search then goes straight to Apple. Lookups by Deezer ID do not depend on this setting.

The stores are searched only if MusicBrainz leaves no candidates:

1. Search Deezer once, if enabled.
2. Search Apple once if Deezer has no agreeing song.
3. Check a Deezer ISRC (International Standard Recording Code) once in MusicBrainz.
4. Read the chosen track by its ID.

Wikipedia needs no key and is always on. TheAudioDB is on when `HEYA_METADATA_AUDIODB_KEY` holds a paid key. The free key `123` does not count, because the second version of the API refuses it. Without a paid key a worker leaves its requests alone.

Any other new source starts on trial. The worker of the service leaves its requests alone until `HEYA_METADATA_ENABLED` lists it. A second worker with `HEYA_METADATA_ONLY=audiodb` asks only the listed sources. It works beside the first one and touches no other source, queue or schedule.

[More sources of music facts](#more-sources-of-music-facts) have rules of their own.

An adapter missing from `HEYA_METADATA_ENABLED` is skipped. A paused store stops the lookup.

| Evidence | Agreement |
| --- | --- |
| Title | Equal after case, accent and punctuation folding. A featured-artist clause is not part of the title. |
| Artist | The same names in any order. A featured name can be missing when the main artists match. A joint artist cannot be missing. |
| Duration | Within 3 seconds. |
| Version | The same remix, mix, live, instrumental, acoustic, edit, extended, sped up, slowed, nightcore, karaoke and cover words. |
| Album | A live, instrumental or acoustic album needs the same word in the requested title. |

Store entries with the same ISRC are one song. Entries with the same artist, title, version and duration are also one song. Exactly one song can bind. A request without a duration or artist only returns candidates.

A store release becomes a MusicBrainz release when an ID, a web address or an ISRC proves it, unless its songs speak against it. They do when the number of songs differs. They also do when more than half of the lengths differ by more than a tenth and at least 3 seconds. For a single, its one length decides. A list of songs that stops early does not count as another number. The store's edition and date stay where MusicBrainz names none.

`part-releases` takes a store release out of a MusicBrainz release it should not have joined, from its kept answer. `shop-dates` notes the store's date on releases that have none. Both write what stood before to a file.

A MusicBrainz recording found by ISRC must meet the same rules. Several agreeing recordings become candidates. If MusicBrainz returns recordings and none agree, a person must choose among them. An unknown ISRC leaves the Deezer song.

A Deezer number (`hints.clue`) or an ISRC (`hints.isrc`) from the files is stronger than a name. The record that it leads to is the answer when title and version agree and the length is within 3 seconds, whoever is credited. `(Original Mix)` and `(prod. …)` do not count as part of the title here.

MusicBrainz is still searched by name first. An ISRC is looked up in MusicBrainz, then at Deezer. If several recordings with that ISRC fit, a person chooses. If the files hold both and the Deezer record has another ISRC, the artist must agree too. A number that does not fit changes nothing.

Searches send the artist and title under the client name `MetadataClient/1.0`. They use the normal gates and budgets. Apple searches use the US store.

[Deezer](https://developers.deezer.com/api/search) documents its search only for signed-in developers. Heya uses `/search/track` with `artist:""` and `track:""`. Deezer search lists only the main artist, so joint credits do not agree there.

[Apple](https://performance-partners.apple.com/search-api) documents `/search` and about 20 calls a minute. Heya treats a 403 from search as a rate limit.

## Quotas and recovery

All workers sharing PostgreSQL share [start times](../src/movies/worker.rs) and [budgets](../src/budget.rs). Account for other applications, databases, IP addresses and credentials drawing on the same upstream allowance. A cache hit costs no HTTP call.

The queue has 500 shared places and a limit of 100 per network address. Each address keeps at least five places. Addresses take turns with each provider and IPv6 addresses share a turn within a /64. The HTTP process forgets the groups after a few minutes. A worker runs at most 16 requests at once. Each provider allows one request at a time, except TMDB with two and Deezer with four.

Each request has at most three attempts. Each call times out after ten seconds. Most responses have a 2 MiB limit. TMDB series and season responses, including anime, have a 16 MiB limit. The shared Anime Lists file has a 12 MiB limit.

A failed request can be asked again after 15 minutes. An unusable answer can be asked for again after a day, and AniDB after a day for any failure. The `source fetch failed` warning names the provider, the kind, the error code and why an answer was unusable.

TMDB series can include several roles for each guest actor. Heya keeps up to 50,000 links per series, including season links. If aggregate credits exceed the remaining space, Heya logs a warning and keeps the series and its seasons.

A detail read or successful publication queues missing sections for every configured provider that has a verified ID. The worker registers its capabilities at startup. It checks the same record again when new IDs arrive. A large backlog delays dispatch without dropping sections. The queue never follows links to other records automatically.

Successful lookups and confirmed misses normally stay fresh for 24 hours. Searches stay fresh for 7 days. Only explicit requests or an enabled [refresh schedule](operations.md#schedules) refresh existing observations. A worker checks for expired work every 30 seconds. A crashed worker's lease lasts 60 seconds.

Shared provider budgets reserve one start before work begins, including retries.

| Provider | Default allowance | Period |
| --- | ---: | --- |
| AniDB | 150 | Rolling 24 hours |
| OMDb | 1,000 | Rolling 24 hours |
| YouTube searches | 90 | Rolling 24 hours |
| Last.fm | 50,000 | Calendar month in UTC |

The [status page](https://heya.media/status) and `/stats` count provider turns granted since midnight UTC, including retries and follow-up requests. Matches and misses count completed lookups, so they can differ from starts. Direct imports that bypass the worker gate have no start count. A rolling day covers the last 24 hours.

`/stats` and `heya-metadata stats --json` show the usage. `heya-metadata budget omdb 800` sets another allowance. Set it once for each database, for example for a paid key.

Changing the allowance preserves recent usage and the shared request interval. Allow headroom for other applications and traffic before migration. A spent allowance stops new calls. Queued requests wait until capacity returns.

Inspect `interval_ms`, `slots`, `cooldown_seconds`, `quota_period`, `quota_used`, `quota_limit`, `quota_remaining` and `next_credit_seconds` in `/stats`. The next credit can expire before usage falls below a newly lowered limit. Reservations survive worker crashes.

[The HTTP adapter](../src/movies/provider.rs) accepts Retry-After seconds or an HTTP date, with a fallback of 60 seconds and a maximum of 2,147,483,647 seconds.

HTTP 429 extends the provider cooldown. So does a 503 with Retry-After, or any 503 from MusicBrainz, Cover Art Archive or LRCLIB. The 503 delay is at least 15, 120 and 300 seconds on consecutive attempts. Generic transient failures only delay that resource by 15 then 120 seconds. Rejected credentials pause the provider until an operator resumes it, with a warning in the log.

A provider without a key is never paused by a 401 or 403. One such answer only concerns its request, which is sent again twice, 5 minutes apart. After three different requests in a row the provider rests for 5 minutes, then twice as long each time, up to 6 hours. The requests keep their place.

[Response classification](../src/movies/provider/normalize.rs) also handles Last.fm code 29, Deezer code 4, OMDb quota exhaustion and AniDB XML errors. A confirmed AniDB ban, and OMDb's `Request limit reached!`, close the gate as described under [bans and daily limits](#bans-and-daily-limits). The [title downloader](../src/catalog/anime/titles.rs) checks the gate and reserves one daily attempt before transfer. Successful Discogs and AniList responses with zero remaining can both publish data and close their gate. Spotify's explicit QUOTA_EXCEEDED response parks the affected request.

[Limit tests](../tests/service/limits.rs) cover a full queue, a paused provider and a provider that says to wait.

### Bans and daily limits

A banned provider takes no requests until the ban ends. Queued requests are tried again after 6 hours, within their attempts. During a ban of more than 15 minutes, a new lookup that needs the provider reports it as paused. Saved data stays published.

| Provider | First ban | Each later ban |
| --- | ---: | --- |
| AniDB | 24 h | Doubles, up to 7 days |
| OMDb | 6 h | Doubles, up to 24 h |

The `providers` table keeps the number of bans and the end of the ban, so a restart does not reopen it. `provider resume` does not end a ban.

Heya asks AniDB for one anime at most once in 24 hours. It keeps the answer for other lookups of the same anime.

A MusicBrainz record that was merged into another needs a second request. It waits its turn at the same gate as the first.

## Reviewed book catalog

The [book adapter](../src/catalog/books.rs) reads one operator-reviewed JSON extract through the `catalog import-book` command.
Supply a local file of at most 64 KiB. Use the [BookLookup](../crates/api/src/books.rs) fields `title`, `ids` and `details`.
Use the [edition fields](api.md#book-and-audiobook-lookups) from `hints.book` inside `details`.
Include a title, format and at least one valid edition identifier. Supply the complete record again for updates.

Only import bibliographic data that you can share with every installation on the deployment.
Exclude documents, recordings, cover images, chapter lists, personal notes, account data and file paths.
The adapter records the source as `book_catalog` and retains its first edition key across updates.
Scanner requests never publish claims. Conflicting identities or an incomplete refresh leave the saved edition intact.
The service keeps the extract like a provider answer and uses the same revisions and change feed.

The adapter has no network access to book providers. Open Library and Amazon identifiers refer only to supplied evidence.
Without an authorized catalog extract, a lookup cannot supply missing records, descriptions, artwork or provider updates.
Operators must supply new and revised editions. No provider token or recurring fetch is configured.

## Request spacing

The table gives the default minimum interval between worker starts. TMDB has two concurrent slots and Deezer has four. Other providers have one.

The provider notes reflect the December 2026 review. Check your account and response headers before changing a limit. **Reported** figures come from secondary sources. **Unknown** means no reliable numeric allowance was found for that endpoint.

### Anime and episode mapping

| Service | Heya spacing | Provider rules and scope |
| --- | ---: | --- |
| AniDB HTTP detail (`anidb`) | 10 s | **Reported** ceiling of one HTTP page every 2 s. Exact sustainable, burst and daily detail allowances are unknown. Do not apply UDP packet rules to HTTP. Block further calls on a ban and cache repeated AIDs. [AniDB wiki](https://wiki.anidb.net/HTTP_API_Definition) returned 403. [Shoko’s HTTP guidance](https://docs.shokoanime.com/shoko-server/understanding-anidb-bans) and [client documentation](https://github.com/Vagab0nd/AniDB.Api) corroborate the guidance. |
| AniDB title index (separate) | 24 h | **Reported** maximum of one dump download a day. This is a title-to-ID index, without full anime detail. Heya reserves the attempt before downloading, including failures. [Dump guidance](https://github.com/Vagab0nd/AniDB.Api/blob/main/README.md) and [Heya implementation](../src/catalog/anime/titles.rs). |
| AniList (`anilist`) | 2.5 s | [GraphQL limits](https://docs.anilist.co/guide/rate-limiting) listed **30/min** during degradation, normally **90/min**. Complex queries may cost more. A separate burst limiter applies. Heya allows 24 starts/min. Check `X-RateLimit-Limit`, `-Remaining`, `-Reset` and `Retry-After`. A 429 can impose a one-minute timeout. |
| TheXEM (`thexem`) | 2 s | **Unknown** for [TheXEM](https://thexem.info/) `/map/all?origin=tvdb&id=…`. Heya requests one series and caches the result for 24 h. No verified provider rule requiring one daily bulk download. [Request code](../src/movies/provider/screen.rs). |
| Kitsu (`kitsu`) | 1.2 s | **Unknown** for anonymous `kitsu.app/api/edge/anime/{id}`. [Kitsu API schema](https://github.com/hummingbird-me/api-docs/blob/openapi3/api/kitsu.yml). |
| MyAnimeList (`mal`) | 1.5 s | **Unknown** for [MAL v2](https://myanimelist.net/apiconfig/references/api/v2) with an application client ID. Jikan has a separate service and rules. |
| Fribb Anime Lists (`anime_lists`) | Direct download | GitHub [limits anonymous raw downloads](https://github.blog/changelog/2025-05-08-updated-rate-limits-for-unauthenticated-requests/) without publishing a numeric cap there. Each worker reuses the [mapping file](https://github.com/Fribb/anime-lists) for 24 hours after a successful download. The [operator import](../src/catalog/anime_sources.rs) downloads it once per invocation for up to 64 selected series. |

### Movies, television, images and identifiers

| Service | Heya spacing | Provider rules and scope |
| --- | ---: | --- |
| TMDB (`tmdb`) | 0.5 s | [TMDB](https://developer.themoviedb.org/docs/rate-limiting) describes a changeable anti-scraping threshold around **40/s**. The former 40 per 10 s rule ended in 2019. Respect 429. Heya allows 2 starts/s across both slots. |
| OMDb (`omdb`) | 1 s | [Free API key](https://www.omdbapi.com/apikey.aspx) **1,000/day**. Verify paid allocation and reset time for the configured key. The service can return an exhausted quota in JSON. Heya treats that as a [ban](#bans-and-daily-limits). |
| TheTVDB (`tvdb`) | 1 s | **Unknown** for [v4](https://thetvdb.github.io/v4-api/) detail and login. [Access models](https://github.com/thetvdb/v4-api) vary. Heya charges login and the subsequent detail request separately. |
| TVmaze (`tvmaze`) | 0.6 s | Public API allows [at least **20 calls/10 s per IP**](https://www.tvmaze.com/api#rate-limiting) at the origin. Edge cache hits can raise observed throughput. Back off on 429. Reuse connections and avoid leaving multiple idle connections open. |
| Fanart.tv (`fanart`) | 1 s | [Fanart v3.2](https://api.fanart.tv/) says most keys have no rate restrictions. Certain keys have token buckets with increasing penalties. Respect 429, `Retry-After` and `X-RateLimit-*`. Heya uses a project key. |
| Wikidata (`wikidata`) | 1.2 s | Heya fetches [Special:EntityData JSON](https://www.wikidata.org/wiki/Wikidata:Data_access). [Wikimedia's 2026 guidance](https://www.mediawiki.org/wiki/Wikimedia_APIs/Rate_limits) lists **200/min** for a compliant identified bot, **10/min** for unidentified traffic and recommends at most three concurrent requests. Exact classification of this Special page is unverified. Keep an identifiable User-Agent with contact information and respect 429. |

TVDB names the episodes of a series in its original language. When a read in
another language meets an episode that only TVDB describes, the service requests
`series/{id}/episodes/default/{language}`, one request for each page of 500.

Each page is its own saved source under the TVDB limits. The names and overviews
become a language variant of the same episode record. An episode without a
translation keeps the original text. A saved page is requested again after it
expires. TMDB-backed records are not changed.

TMDB episode records can name a TVDB episode ID that users entered by hand. The
service compares it with the saved TVDB episode of that ID. It does not claim the
ID when the title differs and the air dates are more than a day apart. Projecting such a record
removes an ID claimed earlier, unless a TVDB source describes the record.

### Music and storefronts

| Service | Heya spacing | Provider rules and scope |
| --- | ---: | --- |
| MusicBrainz (`musicbrainz`) | 1.1 s | [Public API](https://musicbrainz.org/doc/MusicBrainz_API#Application_rate_limiting_and_identification) **1/s per application** across searches, URL lookups and detail. [Enforcement](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting) also measures the source IP average, User-Agent and service load. Sustained excess can reject every call from that IP with **503**. Identify the app and provide contact details. |
| Cover Art Archive (`coverart`) | 1.1 s | The [CAA API](https://musicbrainz.org/doc/Cover_Art_Archive/API#Rate_limiting_rules) states no active rate rules at the CAA origin but lists 503 as a possible refusal. Downstream [Internet Archive](https://archive.org/developers/) limits are unknown. Heya charges each continuation separately. |
| Apple iTunes Search and Lookup (`apple`) | 3.2 s | [iTunes Search API](https://performance-partners.apple.com/search-api) publishes **about 20/min**, subject to change. Apply this conservatively to [Lookup](https://developer.apple.com/library/archive/documentation/AudioVideo/Conceptual/iTuneSearchAPI/LookupExamples.html). No separate Lookup allowance or scope was verified. Heya allows 18.75/min on average. |
| Deezer (`deezer`) | 0.25 s | **Reported** historical [50 requests/5 s per IP](https://stackoverflow.com/questions/28264392/does-the-deezer-api-request-quota-applies-by-url-or-oauth-token/28278457). The [official reference](https://developers.deezer.com/api) requires login. Check [quota error 4](https://github.com/miraclx/freyr-js/issues/32) in the JSON body. Current numeric allowance unconfirmed. |
| Discogs (`discogs`) | 1.4 s | **Reported** [60/min authenticated and 25/min anonymous](https://apis.io/apis/discogs/discogs-database-api/), historically [per source IP](https://stackoverflow.com/questions/56686348/my-browser-based-js-api-client-works-but-seems-very-slow-to-process-requests-w). Check the [official guide](https://www.discogs.com/developers/#page:home,header:home-rate-limiting) for changes. Heya requires a token, averaging up to 42.86/min. Prefer actual [budget headers](https://pypi.org/project/discogs-sdk/0.6.0/) `X-Discogs-Ratelimit`, `-Used` and `-Remaining`. |
| Last.fm (`lastfm`) | 1.1 s | [Terms §4.4](https://www.last.fm/api/tos#4.4) limit the operator to **600 requests in any rolling 5 min** (2/s average) **and 50,000 per calendar month**, aggregated across controlled accounts, keys and apps unless separately agreed in writing. [Error 29](https://www.last.fm/api/errorcodes) also signals short-term IP throttling. |
| Spotify (`spotify`) | 1.2 s | **Unknown numeric thresholds.** [Personal](https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal) quotas span a developer account's apps and endpoint groups. Both short-term throttling and quota exhaustion can return 429. For `error.reason=QUOTA_EXCEEDED`, suspend affected calls and avoid automatic retries. [Business](https://developer.spotify.com/business/documentation/web-api/concepts/rate-limits-business) also has endpoint-specific limits. Honor `Retry-After`. The current guides give no universal fixed window. |
| TIDAL (`tidal`) | 1.2 s | **Unknown numeric quota.** [Developer terms](https://developer.tidal.com/documentation/guidelines/guidelines-developer-terms-1_0) describe access-dependent quotas. The [developer update](https://github.com/orgs/tidal-music/discussions/135) confirms 429 with `Retry-After`. Treat shared credentials as one budget. Separate OAuth limits for Spotify and TIDAL are unverified. |
| Open Opus (`openopus`) | 1.5 s | **Unknown** for the [work detail endpoint](https://github.com/openopus-org/openopus_api/blob/master/USAGE.md#detail-work-by-id). No numeric allowance or burst policy found in the project documentation. |
| YouTube (`youtube`) | 0.4 s | The [default allocation](https://developers.google.com/youtube/data/determine_quota_cost) provides 100 search calls daily. Heya reserves 90 searches per rolling day by default. A separate videos.list request validates up to eight candidates under the same spacing and concurrency gate. Cached data and queue construction use no search credit. |

### Optional recommendation sources

ListenBrainz, Apple Music catalog views and Trakt start at 1,100 ms with one request at a time. These are local pacing choices. Last.fm similarity uses the existing Last.fm allowance. TMDB similar titles and AniList recommendations are included in the detail request. Pauses and cooldowns apply to new requests. Reading recommendations and opening graphs never fetch upstream data.

## Provider slots and publication

A request holds its provider's slot until the worker has saved its answer. Starts keep the provider's own spacing. A request whose worker stopped is queued again, within its attempts.

## More sources of music facts

These sources share one base in `src/catalog/more/`. Each has a reader that says how it is asked and what an answer contains. The rest is the same for all.

| Source | Asked by | Pace | Kept | Terms |
| --- | --- | --- | --- | --- |
| TheAudioDB (`audiodb`) | MusicBrainz ID only | One request in 0.75 seconds. A paid key allows 100 a minute. It goes in a header, never in the address. | For good. Asked again after 30 days at the earliest. | Its content may be copied and changed. Name it as the source and link to it wherever its facts or pictures show. Leave its logos as they are, and do not sell the data. The free key is for development. An app or a public service needs a paid key, set as `HEYA_METADATA_AUDIODB_KEY`. |
| Genius (`genius`) | A search by name, then the song. An ID at Spotify, Apple or YouTube or a link from MusicBrainz proves a song. Without one, artist, title and version must agree, and no second song may. An artist always needs an ID or a link. | The API answers with a limit of 10,000 requests a day for each token. Heya takes up to 2,500 jobs of two requests, 1.1 seconds apart. | For good. Asked again after 180 days at the earliest. | **Not read yet**, so nothing of it is public. Its website turns programs away, so only the [API](https://docs.genius.com/) is asked. The API gives no lyrics. Heya notes only that there are some. |
| setlist.fm (`setlistfm`) | MusicBrainz ID only, when somebody opens an artist | One request, two a second at most. The key is `HEYA_METADATA_SETLISTFM_KEY`. | 7 days, then deleted with the raw answer. Asked again after 3 days. | Free for non-commercial use. Its data may be kept only for a short time. Show the link to the setlist beside it, open to search engines. |
| Music news (`music_news`) | A tag of the story that its title says too, and only for the one artist of that name who has albums. A name that is also a label or a place needs 20 of them | One request for each paper every 3 hours. | 30 days after a story came out. Only its title, link and date, never the text or the picture. | Differs from paper to paper, see [Music news](#music-news). Name the paper, and link to the story. |
| Wikidata's facts (`wikidata_facts`) | The Wikidata ID that TMDB, TVmaze or MusicBrainz gives the title. A person by the TMDB number in the entity, never by the name | The answers that `wikidata` keeps already. For names, identifiers and related statements, Heya uses [`wbgetentities`](https://www.wikidata.org/wiki/Wikidata:Data_access) with up to 50 entities, one request in 1.5 seconds, one after the other as [the etiquette](https://www.mediawiki.org/wiki/API:Etiquette) asks. | For good. Names are asked again after 90 days. | CC0. Awards, source works, filming locations, story settings and series order. Heya uses the data API. |
| Ticketmaster (`ticketmaster`) | A search by name, and then only the attraction whose own links name the artist's MusicBrainz ID or Spotify page. Never by name alone. | Two requests an artist, up to 2,000 artists a day. It allows 5 requests a second and 5,000 a day. The key is `HEYA_METADATA_TICKETMASTER_KEY`. | 7 days, then deleted with the raw answer. Asked again after 1 day, as dates move. | Its data may be kept only for a reasonable time. Link each concert to its page there. |
| Wikipedia (`wikipedia`) | The Wikidata entity that MusicBrainz links to, for artists without a biography | One request in a second, two for an artist. | For good. Asked again after 90 days at the earliest. | Its texts are under CC BY-SA 4.0. Wherever one shows, name Wikipedia, link to the article and name the license. Its official interface takes no key, but asks for a user agent that names the program. |

### An answer that changed

A reader checks each answer against a contract: which fields must be there, their form and sensible bounds. An answer that breaks it is refused as a whole. What we had stays, and the refused answer is kept for a look.

A source closes itself in these cases:

| Case | Reason on the status page | Next try |
| --- | --- | --- |
| Five of the last 20 answers were refused | Answers changed | After 6 hours |
| Records are less than half as full as they were | Records too empty | After 6 hours |
| It asks to prove that we are human | Robot check | After 24 hours |

Three good tries in a row open it again. Nobody works around a robot check.

Every day the worker reads a few well-known records of each source and compares them with what we expect. A difference shows in the log and on the status page. It stops nothing and changes no record.

### What shows

A source shows nothing until its terms allow it and somebody runs `sources show`. Its facts then go to the tables that all providers use, with its name:

| Fact | Rule |
| --- | --- |
| Biography or description | In every language that it has. Another provider's text in the same language stays in front. |
| Portrait, logo, banner, cover | Only where no other provider has one. |
| Backgrounds, cutout, clear art, wide picture | All of them, behind those of others. |
| Mood | In `moods`, apart from the genres. One of eleven fixed names, see `src/catalog/more/moods.rs`. An unknown word is left out. |
| Genre | Only where no other provider names one. Styles are left out, as they are coarse. |

Opening a record queues the sources that may show. Wikipedia is asked only for an artist without a biography. Last.fm comes last when other sources cannot supply a text, at most 1,000 requests a day.

The metadata worker also queues up to 500 artists for Wikipedia every 24 hours. An artist needs a Wikidata ID and must have neither a biography nor a previous Wikipedia request. The service walks the artists in steps of 1,000 and at most 50,000 a day. The table `source_backfills` holds the place, so the cost of a step does not grow with the catalogue. This batch uses the same source queue and request spacing as requests from a page.

A record never takes its main picture or text from such a source while it has one from elsewhere. Where a text of TheAudioDB shows, `evidence.overview` names it.

### Commands

| Command | What it does |
| --- | --- |
| `heya-metadata sources ask audiodb items.txt` | Queue the items in a file, one public ID a line |
| `heya-metadata sources check audiodb` | Compare its well-known records now |
| `heya-metadata sources refused audiodb` | Print the refused answers |
| `heya-metadata sources read audiodb` | Read the kept answers again after a change of the reader, without a request |
| `heya-metadata sources read audiodb --show` | Print what the kept answers say, and write nothing |
| `heya-metadata sources show audiodb` | Show what its kept answers say on every page |
| `heya-metadata sources hide audiodb` | Take that off every page again. The answers stay |
| `heya-metadata sources open audiodb` | Ask a source again that closed itself |
| `heya-metadata sources remove audiodb` | Delete everything that came from a source |

### Concerts

`GET /v1/artists/{id}/concerts` asks setlist.fm and Ticketmaster, and gives what is kept. Nothing else asks them, so no concert is read ahead. How long a source is kept is one number: `source_rules.keep_days`. A shorter one counts at once.

### Music news

`GET /v1/artists/{id}/news` gives what is kept. The papers are a list in `src/catalog/more/news.rs`. A paper comes in only when its robots.txt and its terms allow it, and its feed names the artists of a story in tags. The source is on by itself, and shows after `sources show music_news`. We read the terms on 28 December 2026.

| Paper | Taken | Why |
| --- | --- | --- |
| Stereogum, Saving Country Music | Yes | A public feed, no terms against it on the site, and artists in the tags |
| The Quietus, No Depression | No | Allowed, but the tags name no artists |
| Blabbermouth, Clash, Mixmag, NME, NPR, Pitchfork, The Guardian, Bandcamp Daily | No | Their terms allow personal use only, or forbid collecting |
| Consequence | No | robots.txt forbids it |
| DJ Mag, Metal Injection | No | They refuse to show us their terms |

### Lyrics

This service never keeps lyrics. A reader removes them from an answer before it is stored, and only notes that the source has some.

### Add a source

1. Write its reader in `src/catalog/more/`, with made-up samples: a good answer, no record, a missing field and another record.
2. Add it to `READERS` and, for its key, to `live_metadata` in `src/bin/heya-dev/config.rs`.
3. Read its terms and add it to the table above. Set `keep_days` where the terms limit how long its data may be kept.
