# Changelog

What changed in Heya Metadata, newest first. Put new entries under **Unreleased**.
A release moves them under its version.

## Unreleased

- Two sources that answer about the same artist, album or song at the same moment no longer stop each other. Now and then one of the answers was lost and had to be asked for again.
- An answer that names an artist just as it is joined with another one is saved under the joined artist. Until now it was lost and asked for again.
- The daily portion of Wikipedia biographies is queued again. Its search read whole tables and ran into its time limit every 10 minutes. Now it goes through the artists in short steps.
- A program that uses the Rust client can say its name and version with `Client::for_program`, so that the log names it instead of "unnamed".

## 0.1.77 (2027-01-02)

- One address can have a store searched for album editions 5,000 times an hour. Lookups of everybody else keep their turns at Deezer.
- The website stays quick when one visitor opens very many pages at once: each address has 64 open requests, as in the API.
- Many addresses with a few requests each no longer keep new callers out of the API.
- More episodes have their TVDB number. Names in two languages no longer keep the lists apart: a run of episodes that are the only ones of their day in both lists is enough.
- A long anime that AniDB counts as one entry has its AniDB number on the show, and its episodes have theirs. The episodes of a season that AniDB splits into several entries have them too.
- An episode no longer has the AniDB number of another one, as when a later part of the series was placed by its numbers alone.
- A season that TheXEM makes has the AniDB number that stood at an empty season of the same number.
- A show that only a list of TMDB names is marked as anime when TMDB says it is animation made in Japanese, Chinese or Korean. Until now, everything that was recommended for an anime got the mark.
- An album no longer stands twice when a store writes its title in other letters or adds the name of an edition, as long as both carry the same barcode.
- More artists of a store can be joined to their MusicBrainz artist: a title that came out on the same day proves it, also for a single.
- Artists with a name in another script have a Latin name to show when MusicBrainz has one only to sort by.
- `heya-metadata mend` applies these rules to records that were saved before. It starts as a dry run, and can put the former rows back.

## 0.1.76 (2027-01-02)

- The log says what happens: each line names the record or the number of records, and the kind of program that asked. Crawlers go by their own name. Addresses, searches and keys stay out of it, and so does anything that tells one media server from another.
- `robots.txt` asks crawlers for one page a second and keeps them off the addresses that only a page itself needs. A crawler that reads more than two pages a second gets 429 with the time to wait.
- Crawlers that sell search rankings are asked to stay away.

## 0.1.75 (2027-01-02)

- Status shows how many requests are due at each provider by type and how long the oldest has waited. Future retries stay under Deferred.
- Status keeps one refresh in flight and says when recent activity falls behind. Local operators can follow matched provider records to their catalogue pages.
- Artists and songs keep getting turns at TheAudioDB during large album imports. A request that has to wait for a retry keeps its place until it is due.

## 0.1.74 (2027-01-02)

- Reading the saved music video list no longer queues unrelated provider lookups. Video lists load faster for artists with many recordings.
- Artist enrichment now checks IMVDb automatically when a single active MusicBrainz profile link identifies the artist and the provider is public and enabled.

## 0.1.73 (2027-01-02)

- LRCLIB can now find a song across editions and skip results with unknown lengths. A limited search preserves a previously verified ID.

## 0.1.72 (2027-01-02)

- Artist pages show recent headlines and links to the original publications under **News**.
- Status shows the provider configuration, last success, request starts and lookup outcomes. The daily counts start with this update.
- A recording can report the ID and timing options available from LRCLIB. The service stores no lyrics text. A configured Genius worker can check song availability privately.

## 0.1.71 (2027-01-02)

- Open **Music Videos** on an artist page to browse saved credits and follow their sources. Filter by title, version or director. Unverified suggestions have a separate list.

## 0.1.70 (2027-01-01)

### Added

- `GET /v1/artists/{id}/music-videos` lists distinct video recordings and review candidates. The existing `/videos` route keeps its compact list.
- `sources videos` queues IMVDb artist lookups and TheAudioDB track lookups. Add `--youtube` to request additional candidates under the existing search budget.
- Migration 0046 keeps the source and director of a video with its provider answer. IMVDb requires a separate worker key and opt-in.

## 0.1.69 (2027-01-01)

### Changed

- Old answers are read again once a week at most: shows in production, titles of the last year and where a title can be watched. Everything else follows after 30 to 44 days.
- Ratings, Fanart.tv, TheAudioDB, Last.fm, ListenBrainz, Spotify and Wikipedia can be refreshed too. Name them in `HEYA_METADATA_REFRESH_PROVIDERS`.
- A refresh leaves a provider alone once half of its allowance is used.

### Fixed

- Records at AniDB, AniList and Kitsu were never read again.

## 0.1.68 (2027-01-01)

### Changed

- TheAudioDB is asked through version 2 of its API. The key travels in a header instead of the address, and only a paid key works.
- With a paid key TheAudioDB answers about three times as many requests a minute.

## 0.1.67 (2026-12-29)

### Fixed

- A run of catalog reads no longer makes existing records appear missing. If a provider lookup must wait, Heya says when to try again.

## 0.1.66 (2026-12-29)

### Changed

- The service no longer keeps a list of servers or accepts server tokens. Upgrade Heya Server and HeyArr before migrating. Existing receipts still work by ID.

## 0.1.65 (2026-12-29)

### Changed

- Servers can ask for metadata without registering or sending a token. Save the lookup IDs and ask for up to 64 results together. Older servers can still read their completion feed.
- Requests from one network address share limits. IPv6 addresses share them within a /64.

### Fixed

- Slow connections have a deadline. Only a request from the site can start a preview on a shared page.

## 0.1.64 (2026-12-28)

### Added

- The worker queues up to 500 artists a day for a Wikipedia biography when Wikidata identifies them and they have no biography.

- The facts of a film or series now include its franchise and position when TMDB has no collection. Books can carry an Open Library work ID.
- A person's awards include those that a title attributes to them by ID.

### Fixed

- Song families leave the original blank when the earliest recording has more than one artist or the work exceeds the lookup limit.

## 0.1.63 (2026-12-28)

### Added

- `GET /v1/items/{id}/facts` gives what links an item to others. The **soundtracks** of a film or a series and the films of an album are from MusicBrainz.
- The same answer can have the **prizes** of a film, a series or a person, the **book** or game behind a title, and its **places**. They are from Wikidata and stay hidden until `heya-metadata sources show wikidata_facts`.
- `POST /v1/catalog/song-families` gives the **covers, the original, the remixes and the samples** of a song, from the local MusicBrainz copy.
- Music credits also say **where a song was recorded and mixed**, which **labels** a release has, and whether a song is a **cover**.

## 0.1.62 (2026-12-28)

### Fixed

- **Texts from MusicBrainz** show without their wiki markup: links read as their name, and bold and italics lose their signs.
- Danish biographies from Wikipedia no longer begin with a **notice about the article**.

## 0.1.61 (2026-12-28)

### Fixed

- **Music news** no longer take a paper, a chart or a stage for an artist: a name that is also a label or a place needs 20 albums. A wrong artist goes at the next reading.

## 0.1.60 (2026-12-28)

### Changed

- **Music news** find more artists and fewer wrong ones: a story shows with the one artist of a name who has albums. The papers are read by themselves, and nothing shows until `sources show music_news`.

### Fixed

- Biographies from Wikipedia no longer keep **empty brackets** where a pronunciation was left out.

## 0.1.59 (2026-12-28)

### Added

- `GET /v1/artists/{id}/news` gives the titles of **music news** about an artist, with the paper and the link. Two papers for now: Stereogum and Saving Country Music. Off until an operator shows it.
- A **concert** has an `id` that stays the same, and `local_time`, the time on the clocks of its place.

## 0.1.58 (2026-12-28)

### Fixed

- The API document describes the **concerts of an artist**. Without that, 0.1.57 was never published.

## 0.1.57 (2026-12-28)

### Added

- `GET /v1/artists/{id}/concerts` gives an artist's **coming concerts** from Ticketmaster and **what was played** at past ones from setlist.fm. They are asked only when somebody opens the artist, and what they say is deleted after 7 days. Both are on trial until their keys are set and they are shown.

### Fixed

- A biography that names no language, such as Discogs', stays in front of one from TheAudioDB.

## 0.1.56 (2026-12-28)

### Changed

- On a shared page the **artist, the album, the series and the season lead to their own pages**.
- The buttons of a shared page take the **colours of the picture**. A grey picture keeps the plain look.
- The card of a series counts only seasons with episodes, and no specials.

## 0.1.55 (2026-12-28)

### Fixed

- A series no longer takes the name and the seasons of another one because its TMDB number is cut short at TheTVDB, such as 9217 for 92172.

## 0.1.54 (2026-12-28)

### Changed

- Wikipedia is always on, without a setting. It needs no key.
- TheAudioDB is on as soon as `HEYA_METADATA_AUDIODB_KEY` holds a paid key. Without one its requests wait.

## 0.1.53 (2026-12-28)

### Added

- **Genius** is a new source on trial, asked over its official interface: the story of a song, who made it, and the songs that it samples, covers or remixes. Nothing of it is public until its terms are read.
- `heya-metadata sources show` puts what a source on trial says on every page, behind what others say. `sources hide` takes it off again.
- Music records have `moods`, apart from their genres.
- Wikipedia can be read for artists without a biography. It is on trial, as TheAudioDB is.

### Fixed

- An artist whose MusicBrainz record links to Discogs is now looked up there. Many known artists had no biography because of that.
- An artist that still has no biography is looked up at Last.fm when somebody opens it, for at most 1,000 requests a day.

## 0.1.52 (2026-12-28)

### Fixed

- A new version of the shared page no longer meets the style of the one before, which cut posters to a square.

### Changed

- **Where to watch** on a shared page follows the country of the visitor, and has a menu for another one.
- A shared song leads to the song itself at Deezer when its recording code (ISRC) is known there, not only to its album.
- The card of a series does not count its specials as a season.

## 0.1.51 (2026-12-28)

### Added

- TheAudioDB can be read as a source of moods, styles, texts and pictures of artists, albums and songs. It is on trial: only a worker with `HEYA_METADATA_ONLY=audiodb` asks it, and nothing of it shows yet.
- A source whose answers change closes itself and says so on the status page. What we had stays. A daily check compares a few well-known records.
- `heya-metadata sources` asks, checks, reads again and removes such a source.
- Films, series, seasons and episodes have a card to share too: poster or still, trailer, and where to watch in the visitor's country. What happens in an episode or a season only shows after a press.

### Changed

- The search for a song's video looks at more results, so that it also finds the plain upload of a rare song.
- A shared song does not name a bootleg when it is on an official album.
- The search at a service is a button like the others. The row below the card goes on with singles when the artist has few albums.

## 0.1.50 (2026-12-28)

### Changed

- A shared link opens at once, also the first time and for a famous artist. It reads only what the card shows.
- The card of a song names the earliest album or single of the artist, not a sampler.
- The card has links to the services that carry the song, and to its album where only that is known. For the others it offers a search.

### Fixed

- The search for a song's video never kept its result, so no video came and the page waited for it. It does now, also for a song by several artists.

## 0.1.49 (2026-12-28)

### Added

- `/share/{id}` is a page to send to somebody: a song, an album or an artist on one card, with the ways to listen. It plays the video of a song without leaving the page. It takes the ID of our record or the one at MusicBrainz.
- Chats show such a link with a picture that has the cover, the name and the artist.

## 0.1.48 (2026-12-28)

This version has the content of 0.1.47, which got no image.

## 0.1.47 (2026-12-28)

### Added

- `POST /v1/catalog/explicit` tells which of up to 500 songs are explicit. A media server can hide them from the accounts of children with it.

### Fixed

- The releases, songs and labels of a MusicBrainz record name MusicBrainz as their source again.

## 0.1.46 (2026-12-28)

### Added

- A related anime names the film, or the series and season, that it is, with title and poster. The link comes from Anime Lists by ID.

## 0.1.45 (2026-12-28)

### Fixed

- The API document has an example for `POST /v1/catalog/anime-relations`. Version 0.1.44 has no image because of it, so its changes arrive with this version.

## 0.1.44 (2026-12-28)

### Added

- Five charts of anime: `anime/airing`, `anime/popular`, `anime/upcoming`, `anime/best` and `anime/movies`.
- `POST /v1/catalog/anime-relations` reads the sequels, prequels, films and other related anime of up to 500 items.
- A related anime has its format, such as film or OVA, and its first day from AniList.

## 0.1.43 (2026-12-28)

### Fixed

- An announced episode also appears when only a newer episode list of TVDB has it, and not days later with the series itself.

## 0.1.42 (2026-12-28)

### Added

- A series lists the episodes that TVDB has announced, with number, title and date. TVDB's next answer corrects them, or takes them back, until shortly after they air.

## 0.1.41 (2026-12-28)

### Added

- A series says `filling` while the first answers about its seasons are on their way. Until then its episodes are missing, which looked like a series without episodes.

## 0.1.40 (2026-12-27)

### Fixed

- A series that a wrong match marked as anime loses the mark when it is read again. It stays where AniDB or AniList has an entry, or where the series is Japanese, Chinese or Korean.

## 0.1.39 (2026-12-27)

### Added

- `POST /v1/catalog/names` also knows artists. A Japanese or Korean artist gets the names in Latin letters that releases and MusicBrainz use.

## 0.1.38 (2026-12-27)

### Added

- `GET /v1/catalog/{id}?view=head` answers with only what the top of a page shows: names, text, genres, ratings, IDs and one picture of each kind. It reads much less from the disk, so a title that nobody opened lately appears sooner.

### Fixed

- A list at `/v1/charts` that is still being filled is no longer kept by caches. It could look empty for minutes after it was full.

## 0.1.37 (2026-12-27)

### Added

- Lists of what is trending, popular and coming, for films, series, albums and artists, and the best known titles of genres, studios and networks. Read them at `/v1/charts`, without a token.

## 0.1.36 (2026-12-27)

### Changed

- The search for albums understands an artist and a title together, in either order, such as "Autobahn Kraftwerk".
- Of several albums with the same title, the best known one comes first, also when it is filed under a title in another language.

### Fixed

- After an update the new version takes the stored pictures over. It left them alone until its next start.

## 0.1.35 (2026-12-27)

### Changed

- A version goes on answering when the next one has already changed the database. An update needs no pause any more.

## 0.1.34 (2026-12-27)

### Removed

- AcoustID. A media server now asks AcoustID itself, with a key that its owner approves. The fields for a fingerprint in lookups are gone, and so is `HEYA_METADATA_ACOUSTID_APP_KEY`.

### Changed

- The download page and the changelog show a new release within about 15 minutes.

## 0.1.33 (2026-12-27)

### Added

- The front page shows what Heya is, with pictures, how to run it, and what does not work yet.
- The download page has the packages of the newest app, with those for your computer first, and the steps to run the server.
- A [changelog](https://heya.media/changelog) of the server and the app. The service reads the releases on GitHub every 15 minutes and keeps the last answer.

### Changed

- The counts of music genres in `GET /v1/genres?group=music` are estimates, as on the website.
- A record that is not known yet holds for one minute at Cloudflare too. It was five.

### Fixed

- The front page and the lists said "0" for movies, because these were too rare beside millions of songs to be in the statistics of the database. They are counted now.
- `GET /v1/genres` answers at once. It could take more than half a minute. So does `GET /v1/genres/titles` for a common music genre, which lists only its albums, the newest first.
- AcoustID answers again with the key of the application alone. It had been off since 23 December.

## 0.1.32 (2026-12-27)

Version 0.1.31 was not built.

### Added

- Everybody can read the catalog without a token: records, search, lists, genres, studios, suggestions and changes. Before, only documents and the MusicBrainz API were open.
- A Heya server makes its identity for lookups itself, and the service knows it from its first use. Tokens from the operator go on working and go first at the providers.
- Installations take turns at each provider, so that the first scan of a large library does not hold up the others.

### Changed

- Open reads say how long they hold, so that Cloudflare can answer most of them. Records are flushed there when they change.
- The Rust client stays below 25 requests a second. After a `429` it holds all of its requests as long as `Retry-After` says, and then sends them again.

## 0.1.30 - 2026-12-27

### Added

- `POST /v1/catalog/album-series` gives the series that albums are part of, such as all volumes of a compilation, from the MusicBrainz copy. Charts and prize lists are left out.

## 0.1.29 - 2026-12-27

### Added

- `POST /v1/reach` takes a `name` too. It tells whether that domain leads to the caller, and whether the server answers there over HTTPS with a valid certificate.
- `POST /v1/catalog/names` gives the names of up to 500 songs and albums in another script than their title, such as the English and romaji names of Japanese and Korean music. They come from the releases, aliases, works and shops that the service already has.

### Fixed

- `POST /v1/reach` counts only checks of a port toward its limit. Before, a few calls from the home of the service made it answer that it did not know its own address.

## 0.1.28 - 2026-12-26

### Fixed

- A series no longer has a joined genre beside its parts, such as "Action" and "Action & Adventure". Where only the joined genre is known, its parts are given.

## 0.1.27 - 2026-12-26

Versions 0.1.25 and 0.1.26 were not published.

### Added

- `POST /v1/reach` tells a media server its public address and tries one port there. It connects only to the address that asks, and stores nothing.

### Fixed

- An episode takes its new TheTVDB ID when TheTVDB removed the old one and lists the episode again. The day or the title must agree.

## 0.1.24 - 2026-12-26

### Added

- `POST /v1/catalog/genres` returns only the genres of up to 500 items. A media server can take over a new genre rule with it, without reading each record again.

## 0.1.23 - 2026-12-26

### Changed

- Descriptions are in the language asked for, else in English, else in the original language. Without one of these there is none. Before, an item could show any language that a provider had.
- A free tag of MusicBrainz or a word of Last.fm is a genre only when a genre list has it. Genres with less than a tenth of the votes of the first one are left out.

## 0.1.22 - 2026-12-26

### Added

- Finished answers can stay at Cloudflare until a record in them changes. The service then flushes them itself. Set `HEYA_METADATA_CLOUDFLARE_ZONE` and `HEYA_METADATA_CLOUDFLARE_PURGE_TOKEN`.

## 0.1.21 - 2026-12-26

### Added

- The MusicBrainz API (`/ws/2`) can be public at the ordinary address: set `HEYA_METADATA_MUSICBRAINZ_PUBLIC=true`. Each visitor has an allowance a minute, and all of them share a few database connections of their own.
- Answers of the MusicBrainz API are compressed, say how long a cache may keep them and have an `ETag`.

### Changed

- The API documentation and `/openapi.json` may be cached for an hour.
- Text can also travel as Zstandard, for clients that read it.
- Fonts are no longer compressed a second time.

### Fixed

- An answer that did not say how long it holds, such as an unknown address, could be kept by a proxy. It is now never stored.

## 0.1.20 - 2026-12-26

### Added

- `GET /v1/artists/{id}/guests?name=` says which artist of a name shares a credit with another artist, so that a guest whose name several artists have can be linked.

### Fixed

- MusicBrainz API: a release with `inc=recordings` was answered with status 503. Tracks without an artist credit of their own now get the one of their recording.
- MusicBrainz API: searches for the recordings of an artist with very many, and for very common titles, are quicker and no longer run into the time limit.

## 0.1.19 - 2026-12-26

### Added

- The read requests of the MusicBrainz API (`/ws/2`), answered from our own copy for programs such as SoulSync. It is off by default and has a port of its own: set `HEYA_METADATA_MUSICBRAINZ_LISTEN`.

## 0.1.18 - 2026-12-26

### Removed

- The status page no longer lists media servers, and the service no longer counts what each of them asks. Only the limits that protect the service remain: they count the requests of the current minute and the open ones, in memory.

## 0.1.17 - 2026-12-26

0.1.16 was tagged but never published. This is the same service with two of its release checks mended.

## 0.1.16 - 2026-12-26

### Added

- MusicBrainz as searchable fields in our own copy, with hourly updates.
- Official music videos, band members and the credits of recordings and releases.
- Songs and albums from Deezer and Apple that MusicBrainz does not have.
- Absolute episode numbers and every TVDB season of an anime.
- Titles that a person is known for.
- Published queue and request limits, so that a media server can pace itself.
- AcoustID scores, lengths and albums in fingerprint answers.
- Limits for callers without a token. `HEYA_METADATA_CLOUDFLARE_RANGES` names the networks whose word about a visitor is taken.
- One worker and one scheduler at a time, held by a lock in the database.

### Changed

- Everything is kept in one PostgreSQL 18 database with typed tables. ClickHouse is no longer used.
- Public IDs are new. A media server must convert its saved matches once.
- Change events name all languages (`und`).
- The `archive` and `catalog rebuild` commands are gone. `reparse` reads the kept answers again.
- Records of music, movies and episodes are published side by side.
- AniDB lookups send our user agent, keep a daily limit and respect bans.
- Lyrics are gone. A media server asks LRCLIB itself.
- Merged MusicBrainz records are followed, and empty provider answers count as missing.

### Fixed

- Wrong TVDB episode IDs from TMDB are dropped.
- Two titles that name different remixers are no longer one song.

## 0.1.15 - 2026-12-22

- Check the built-in migrations before a release.

## 0.1.14 - 2026-12-22

- Follow a permanent MusicBrainz redirect between provider turns.
- Build catalogue pages with fewer reads, and restart faster when nothing changed.

## 0.1.13 - 2026-12-22

- Follow merged MusicBrainz recordings, and treat empty Apple answers as missing.

## 0.1.12 - 2026-12-22

- Internal checks only.

## 0.1.11 - 2026-12-22

- Internal checks only.

## 0.1.10 - 2026-12-22

- Match books and audiobooks, and look up subtitles.
- Read many records at once, and publish linked TVDB episodes and more music details.

## 0.1.9 - 2026-12-19

- Search the catalogue faster, and show artist artwork and screen credits.

## 0.1.8 - 2026-12-19

- Fill in published records from every configured provider, with live progress.

## 0.1.7 - 2026-12-19

- Show progress while an artist is filled in.

## 0.1.6 - 2026-12-19

- Reuse ranked search results, and show credits on compilation pages.

## 0.1.5 - 2026-12-19

- Describe catalogue pages for search engines and previews.
- Stop repeated lookups of the same record.

## 0.1.4 - 2026-12-19

- Recover interrupted MusicBrainz uploads.

## 0.1.3 - 2026-12-19

- Unify MusicBrainz artists, and rank past releases.

## 0.1.2 - 2026-12-19

- Import very large MusicBrainz box sets.

## 0.1.1 - 2026-12-19

- Store and search the catalogue in ClickHouse, with signed MusicBrainz snapshots.

## 0.1.0 - 2026-12-19

- The first version: a shared metadata service with provider workers, a client library and a public catalogue.
