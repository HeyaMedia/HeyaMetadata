//! `Facts` to rows.

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};

use heya_metadata_api::BookFormat;

use super::{
    names::{Keys, Lookup, Target},
    rows::*,
};
use crate::catalog::model::*;

pub(super) const MAIN: i16 = 0;
pub(super) const ORIGINAL: i16 = 1;
pub(super) const ALIAS: i16 = 2;
pub(super) const LOCALIZED: i16 = 3;
/// `Facts::date`. It belongs to the title, whatever its kind.
pub(super) const DATE: i16 = 4;

fn int<T: TryInto<i32>>(value: T) -> Result<i32> {
    value
        .try_into()
        .ok()
        .context("number too large for its column")
}

fn long(value: u64) -> Result<i64> {
    i64::try_from(value).context("number too large for its column")
}

fn ids(keys: &mut Keys, lookup: Lookup, names: &[String]) -> Vec<i32> {
    names.iter().map(|name| keys.id(lookup, name)).collect()
}

fn id(keys: &mut Keys, lookup: Lookup, name: &Option<String>) -> Option<i32> {
    name.as_deref().map(|name| keys.id(lookup, name))
}

/// The `attribution` of every watch directory.
pub(super) const ATTRIBUTION: &str = "JustWatch";

/// The id that `screen::image` gives an image.
pub(crate) fn image_id(source: &str, category: &str, path: &str) -> String {
    hex::encode(Sha256::digest(format!("{source}|{category}|{path}")))
}

/// Refuse to drop a value: `left` holds what the tables have no column for.
fn nothing_left<T: Serialize + Default + PartialEq>(what: &str, left: &T) -> Result<()> {
    if *left == T::default() {
        return Ok(());
    }
    let (left, empty) = (
        serde_json::to_value(left)?,
        serde_json::to_value(T::default())?,
    );
    let fields: Vec<&str> = left
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, value)| empty.get(name.as_str()) != Some(value))
        .map(|(name, _)| name.as_str())
        .collect();
    bail!("{what}: no column for {}", fields.join(", "))
}

/// Add the rows of one source. `digest` is the `\x` text of a `bytea`.
pub(super) fn encode(
    rows: &mut Rows,
    keys: &mut Keys,
    source: i32,
    digest: &str,
    facts: &Facts,
) -> Result<()> {
    use Lookup::{Country, Genre, ImageCategory, Language, Word};
    let Facts {
        ids: claims,
        title,
        original_title,
        aliases,
        titles,
        descriptions,
        date,
        genres,
        lyrics,
        metrics,
        ratings,
        artwork,
        watch,
        album_covers,
        links,
        detail,
    } = facts;
    for (scheme, value) in claims {
        rows.source_id.push(SourceId {
            source,
            scheme: keys.id(Word, scheme),
            value: value.clone(),
        });
    }
    let mut name = |kind, position, language, value: &String| {
        rows.title.push(Title {
            source,
            kind,
            position,
            language,
            value: value.clone(),
        });
    };
    if let Some(value) = title {
        name(MAIN, 0, None, value);
    }
    if let Some(value) = original_title {
        name(ORIGINAL, 0, None, value);
    }
    if let Some(value) = date {
        name(DATE, 0, None, value);
    }
    for (i, value) in aliases.iter().enumerate() {
        name(ALIAS, int(i)?, None, value);
    }
    for (i, (language, value)) in titles.iter().enumerate() {
        name(LOCALIZED, int(i)?, Some(keys.id(Language, language)), value);
    }
    for (language, body) in descriptions {
        rows.description.push(Description {
            source,
            language: keys.id(Language, language),
            body: body.clone(),
        });
    }
    for (i, genre) in genres.iter().enumerate() {
        rows.entity_genre.push(EntityGenre {
            source,
            position: int(i)?,
            genre_name: keys.id(Genre, genre),
        });
    }
    if let Some(Lyrics {
        id,
        instrumental,
        plain_sha256,
        synced_sha256,
    }) = lyrics
    {
        rows.lyrics.push(LyricsRow {
            source,
            instrumental: *instrumental,
            id: id.clone(),
            plain_sha256: plain_sha256.clone(),
            synced_sha256: synced_sha256.clone(),
        });
    }
    for (name, value) in metrics {
        rows.metric.push(Metric {
            source,
            name: keys.id(Word, name),
            value: long(*value)?,
        });
    }
    for (i, rating) in ratings.iter().enumerate() {
        rows.rating.push(RatingRow {
            source,
            position: int(i)?,
            provider: keys.id(Word, &rating.source),
            system: keys.id(Word, &rating.system),
            votes: rating.votes.map(long).transpose()?,
            value: Real(rating.value),
            scale: Real(rating.scale),
        });
    }
    let images = artwork
        .iter()
        .enumerate()
        .map(|(i, image)| (0, i, None, image))
        .chain(
            album_covers
                .iter()
                .enumerate()
                .map(|(i, (album, image))| (1, i, Some(album), image)),
        );
    for (slot, i, cover, image) in images {
        rows.artwork.push(Artwork {
            source,
            slot,
            position: int(i)?,
            cover: cover.cloned(),
            image_id: (image.id != image_id(&image.source, &image.category, &image.path))
                .then(|| image.id.clone()),
            image_source: keys.id(Word, &image.source),
            category: keys.id(ImageCategory, &image.category),
            language: id(keys, Language, &image.language),
            width: image.width.map(int).transpose()?,
            height: image.height.map(int).transpose()?,
            likes: image.likes.map(int).transpose()?,
            path: image.path.clone(),
            thumbnail: image.thumbnail.clone(),
        });
    }
    if let Some(watch) = watch {
        ensure!(
            watch.attribution == ATTRIBUTION,
            "watch: no column for attribution"
        );
        for (key, provider) in &watch.providers {
            rows.watch_service.push(WatchService {
                source,
                provider_key: key.clone(),
                provider: keys.id(Lookup::WatchProvider, &provider.name),
                logo_path: provider.logo_path.clone(),
                title_url: provider.title_url.clone(),
            });
        }
        for (country, region) in &watch.regions {
            let country = keys.id(Country, country);
            rows.watch_region.push(WatchRegionRow {
                source,
                country,
                url: region.url.clone(),
            });
            for (offer, providers) in &region.offers {
                rows.watch_offer.push(WatchOffer {
                    source,
                    country,
                    offer: keys.id(Word, offer),
                    providers: providers.clone(),
                });
            }
        }
    }
    for (i, link) in links.iter().enumerate() {
        encode_link(rows, keys, source, int(i)?, link)?;
    }
    let detail = match detail {
        Some(detail) => Some(encode_detail(rows, keys, source, detail)?),
        None => None,
    };
    rows.fact.push(Fact {
        source,
        detail,
        watch: watch.is_some(),
        digest: digest.to_owned(),
    });
    Ok(())
}

/// Which described fields a link table keeps.
const IMAGE: u8 = 1;
const THUMBNAIL: u8 = 2;
const DATE_FIELD: u8 = 4;
const OVERVIEW: u8 = 8;

/// A value as a link row stores it beside its reference: nothing when they
/// agree, and '' when the link has none.
fn differing(field: &str, own: Option<String>, of: &Option<String>) -> Result<Option<String>> {
    ensure!(own.as_deref() != Some(""), "empty {field} cannot be saved");
    Ok((own != *of).then(|| own.unwrap_or_default()))
}

/// The target of a link and the columns that describe it.
struct Pointed {
    target: Option<i32>,
    name: Option<String>,
    image: Option<String>,
    image_thumbnail: Option<String>,
    date: Option<String>,
    overview: Option<String>,
}

/// Take the target and the described fields of this table out of the link. The
/// others stay and are refused.
fn point(keys: &mut Keys, left: &mut Link, title: String, fields: u8) -> Result<Pointed> {
    let take = |field: u8, value: &mut Option<String>| {
        if fields & field == 0 {
            None
        } else {
            value.take()
        }
    };
    let seen = Target {
        id: 0,
        name: (!title.is_empty()).then(|| title.clone()),
        image: take(IMAGE, &mut left.image),
        image_thumbnail: take(THUMBNAIL, &mut left.image_thumbnail),
        date: take(DATE_FIELD, &mut left.date),
        overview: take(OVERVIEW, &mut left.overview),
    };
    let target = left.target.take();
    let known = match &target {
        Some(reference) => keys.reference(reference, seen.clone()),
        None => Target::default(),
    };
    Ok(Pointed {
        target: target.map(|_| known.id),
        name: (known.name.as_deref() != Some(title.as_str())).then_some(title),
        image: differing("image", seen.image, &known.image)?,
        image_thumbnail: differing(
            "image_thumbnail",
            seen.image_thumbnail,
            &known.image_thumbnail,
        )?,
        date: differing("date", seen.date, &known.date)?,
        overview: differing("overview", seen.overview, &known.overview)?,
    })
}

/// The one artist name that a storefront gives a release or track.
fn artist(left: &mut Link) -> Result<Option<String>> {
    let mut credits = std::mem::take(&mut left.credits);
    ensure!(credits.len() <= 1, "credits: no column for a second artist");
    let Some(credit) = credits.pop() else {
        return Ok(None);
    };
    ensure!(
        credit.id.is_none() && credit.join_phrase.is_empty(),
        "credits: no column for id or join_phrase"
    );
    Ok(Some(credit.name))
}

fn external_ids(rows: &mut Rows, keys: &mut Keys, source: i32, ordinal: i32, left: &mut Link) {
    for (scheme, value) in std::mem::take(&mut left.external_ids) {
        rows.link_external_id.push(LinkExternalId {
            source,
            ordinal,
            scheme: keys.id(Lookup::Word, &scheme),
            value,
        });
    }
}

fn numbers(
    rows: &mut Rows,
    keys: &mut Keys,
    source: i32,
    ordinal: i32,
    left: &mut Link,
) -> Result<()> {
    for (i, placement) in std::mem::take(&mut left.placements).into_iter().enumerate() {
        rows.episode_number.push(EpisodeNumber {
            source,
            ordinal,
            position: int(i)?,
            scheme: keys.id(Lookup::Word, &placement.scheme),
            season: placement.season,
            episode: placement.episode,
            absolute: placement.absolute,
        });
    }
    Ok(())
}

/// Each arm takes the fields that its table has a column for. What is still in
/// `left` afterwards has no column.
fn encode_link(
    rows: &mut Rows,
    keys: &mut Keys,
    source: i32,
    ordinal: i32,
    link: &Link,
) -> Result<()> {
    use Lookup::{Company, Job, Language, Word};
    let mut left = link.clone();
    let relation = std::mem::take(&mut left.relation);
    let title = std::mem::take(&mut left.title);
    let relation = relation.as_str();
    match relation {
        "cast" | "guest_stars" => {
            let to = point(keys, &mut left, title, IMAGE)?;
            rows.cast_credit.push(CastCredit {
                source,
                ordinal,
                person: to.target,
                position: left.position.take(),
                guest: relation == "guest_stars",
                character: left.character.take(),
                name: to.name,
                image: to.image,
            });
        }
        "crew" | "creator" => {
            let to = point(keys, &mut left, title, IMAGE)?;
            rows.crew_credit.push(CrewCredit {
                source,
                ordinal,
                person: to.target,
                job: id(keys, Job, &left.role.take()),
                creator: relation == "creator",
                name: to.name,
                image: to.image,
            });
        }
        "filmography" | "known_for" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD | OVERVIEW)?;
            rows.filmography.push(Filmography {
                source,
                ordinal,
                title: to.target,
                job: id(keys, Job, &left.role.take()),
                position: left.position.take(),
                score: left.score.take().map(Real),
                known_for: relation == "known_for",
                character: left.character.take(),
                name: to.name,
                image: to.image,
                date: to.date,
                overview: to.overview,
            });
        }
        "studio" | "network" => {
            let company = keys.id(Company, &title);
            let to = point(keys, &mut left, title, 0)?;
            rows.entity_company.push(EntityCompany {
                source,
                ordinal,
                company,
                target: to.target,
                network: relation == "network",
            });
        }
        "season" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD | OVERVIEW)?;
            rows.season_list.push(SeasonList {
                source,
                ordinal,
                season: to.target,
                number: left.position.take(),
                name: to.name,
                image: to.image,
                date: to.date,
                overview: to.overview,
            });
        }
        "episode" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD | OVERVIEW)?;
            external_ids(rows, keys, source, ordinal, &mut left);
            numbers(rows, keys, source, ordinal, &mut left)?;
            rows.episode_list.push(EpisodeList {
                source,
                ordinal,
                episode: to.target,
                number: left.position.take(),
                category: id(keys, Word, &left.role.take()),
                duration_ms: left.duration_ms.take(),
                name: to.name,
                image: to.image,
                date: to.date,
                overview: to.overview,
            });
        }
        "placement" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD)?;
            external_ids(rows, keys, source, ordinal, &mut left);
            numbers(rows, keys, source, ordinal, &mut left)?;
            rows.episode_placement.push(EpisodePlacement {
                source,
                ordinal,
                episode: to.target,
                duration_ms: left.duration_ms.take(),
                name: to.name,
                image: to.image,
                date: to.date,
            });
        }
        "translation" => {
            let to = point(keys, &mut left, title, OVERVIEW)?;
            rows.translation.push(Translation {
                source,
                ordinal,
                episode: to.target,
                name: to.name,
                overview: to.overview,
            });
        }
        "video" => {
            let to = point(keys, &mut left, title, 0)?;
            rows.video.push(Video {
                source,
                ordinal,
                video: to.target,
                category: id(keys, Word, &left.role.take()),
                name: to.name,
            });
        }
        "similar" | "recommendation" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD | OVERVIEW)?;
            rows.similar_title.push(SimilarTitle {
                source,
                ordinal,
                title: to.target,
                position: left.position.take(),
                score: left.score.take().map(Real),
                recommended: relation == "recommendation",
                name: to.name,
                image: to.image,
                date: to.date,
                overview: to.overview,
            });
        }
        "store_release" | "release" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD)?;
            external_ids(rows, keys, source, ordinal, &mut left);
            rows.store_release.push(StoreRelease {
                source,
                ordinal,
                release: to.target,
                category: id(keys, Word, &left.role.take()),
                position: left.position.take(),
                medium: left.medium.take(),
                duration_ms: left.duration_ms.take(),
                song_album: relation == "release",
                artist: artist(&mut left)?,
                name: to.name,
                image: to.image,
                date: to.date,
            });
        }
        "store_track" | "top_track" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD)?;
            external_ids(rows, keys, source, ordinal, &mut left);
            rows.store_track.push(StoreTrack {
                source,
                ordinal,
                recording: to.target,
                category: id(keys, Word, &left.role.take()),
                position: left.position.take(),
                medium: left.medium.take(),
                duration_ms: left.duration_ms.take(),
                top: relation == "top_track",
                artist: artist(&mut left)?,
                name: to.name,
                image: to.image,
                date: to.date,
            });
        }
        "member" => {
            let to = point(keys, &mut left, title, IMAGE | DATE_FIELD | OVERVIEW)?;
            rows.member.push(Member {
                source,
                ordinal,
                member: to.target,
                position: left.position.take(),
                name: to.name,
                image: to.image,
                date: to.date,
                overview: to.overview,
            });
        }
        "collection" => {
            let to = point(keys, &mut left, title, IMAGE)?;
            rows.collection.push(CollectionRow {
                source,
                ordinal,
                collection: to.target,
                name: to.name,
                image: to.image,
            });
        }
        "related_anime" | "franchise" | "cour" | "entry_title" => {
            let to = point(keys, &mut left, title, IMAGE | THUMBNAIL | DATE_FIELD)?;
            external_ids(rows, keys, source, ordinal, &mut left);
            numbers(rows, keys, source, ordinal, &mut left)?;
            for (language, title) in std::mem::take(&mut left.titles) {
                rows.link_title.push(LinkTitle {
                    source,
                    ordinal,
                    language: keys.id(Language, &language),
                    title,
                });
            }
            rows.anime_relation.push(AnimeRelation {
                source,
                ordinal,
                entry: to.target,
                role: id(keys, Word, &left.role.take()),
                kind: ANIME_RELATIONS
                    .iter()
                    .zip(0..)
                    .find_map(|(name, kind)| (*name == relation).then_some(kind))
                    .context("unknown anime relation")?,
                name: to.name,
                image: to.image,
                image_thumbnail: to.image_thumbnail,
                date: to.date,
            });
        }
        "artist_credit" | "artist" => {
            let to = point(keys, &mut left, title, 0)?;
            rows.artist_credit.push(ArtistCredit {
                source,
                ordinal,
                artist: to.target,
                role: id(keys, Job, &left.role.take()),
                composer: relation == "artist",
                name: to.name,
            });
        }
        "url" => {
            rows.link.push(Address {
                source,
                ordinal,
                site: id(keys, Word, &left.role.take()),
                url: title,
            });
        }
        other => bail!("link relation {other}: no table"),
    }
    nothing_left(&format!("{relation} link"), &left)
}

pub(super) const ANIME_RELATIONS: [&str; 4] = ["related_anime", "franchise", "cour", "entry_title"];

/// Add the rows of the detail and return the number of its kind.
fn encode_detail(rows: &mut Rows, keys: &mut Keys, source: i32, detail: &Detail) -> Result<i16> {
    use Lookup::{Company, Country, Keyword, Language, Word};
    let mut keywords: &[String] = &[];
    let number = match detail {
        Detail::Movie(film) => {
            keywords = &film.keywords;
            rows.movie.push(Movie {
                source,
                budget: film.budget.map(long).transpose()?,
                revenue: film.revenue.map(long).transpose()?,
                popularity: film.popularity.map(Real),
                runtime: film.runtime,
                original_language: id(keys, Language, &film.original_language),
                status: id(keys, Word, &film.status),
                adult: film.adult,
                animation: film.animation,
                countries: ids(keys, Country, &film.countries),
                languages: ids(keys, Language, &film.languages),
                tagline: film.tagline.clone(),
                homepage: film.homepage.clone(),
            });
            for (i, release) in film.releases.iter().enumerate() {
                rows.release_event.push(ReleaseEventRow {
                    source,
                    position: int(i)?,
                    country: keys.id(Country, &release.region),
                    format: release.format,
                    date: release.date.clone(),
                    certification: release.certification.clone(),
                });
            }
            1
        }
        Detail::Person(person) => {
            rows.person.push(PersonRow {
                source,
                popularity: person.popularity.map(Real),
                gender: person.gender,
                department: id(keys, Lookup::Job, &person.department),
                birth_place: person.birth_place.clone(),
                died: person.died.clone(),
                homepage: person.homepage.clone(),
            });
            2
        }
        Detail::Tv(series) | Detail::Anime(series) => {
            keywords = &series.keywords;
            encode_series(rows, keys, source, series)?;
            if matches!(detail, Detail::Tv(_)) {
                3
            } else {
                4
            }
        }
        Detail::Season(season) | Detail::AnimeSeason(season) => {
            rows.season.push(SeasonRow {
                source,
                number: season.number,
                episode_count: season.episode_count,
                series_id: season.series_id.clone(),
                anidb_entry: season.anidb_entry.clone(),
            });
            if matches!(detail, Detail::Season(_)) {
                5
            } else {
                6
            }
        }
        Detail::Episode(episode) | Detail::AnimeEpisode(episode) => {
            rows.episode.push(EpisodeRow {
                source,
                season: episode.season,
                episode: episode.episode,
                runtime: episode.runtime,
                category: id(keys, Word, &episode.category),
                series_id: episode.series_id.clone(),
                production_code: episode.production_code.clone(),
            });
            if matches!(detail, Detail::Episode(_)) {
                7
            } else {
                8
            }
        }
        Detail::Collection => 9,
        // Only MusicBrainz fills these two, and it is not stored here.
        Detail::Artist(artist) => {
            nothing_left("artist detail", artist)?;
            10
        }
        Detail::ReleaseGroup(album) => {
            nothing_left("release_group detail", album)?;
            11
        }
        Detail::Release(release) => {
            let left = Release {
                barcode: None,
                country: None,
                ..release.clone()
            };
            nothing_left("release detail", &left)?;
            rows.music_release.push(MusicRelease {
                source,
                country: id(keys, Country, &release.country),
                barcode: release.barcode.clone(),
            });
            12
        }
        Detail::Recording(recording) => {
            let left = Recording {
                duration_ms: None,
                isrcs: Vec::new(),
                ..recording.clone()
            };
            nothing_left("recording detail", &left)?;
            rows.music_recording.push(MusicRecording {
                source,
                duration_ms: recording.duration_ms,
                isrcs: recording.isrcs.clone(),
            });
            13
        }
        Detail::Work(work) => {
            let left = Work {
                category: None,
                ..work.clone()
            };
            nothing_left("work detail", &left)?;
            rows.music_work.push(MusicWork {
                source,
                category: id(keys, Word, &work.category),
            });
            14
        }
        Detail::Book(book) | Detail::Audiobook(book) => {
            rows.book.push(Book {
                source,
                format: match book.format {
                    BookFormat::Print => 1,
                    BookFormat::Ebook => 2,
                    BookFormat::Audiobook => 3,
                },
                language: id(keys, Language, &book.language),
                publisher: id(keys, Company, &book.publisher),
                openlibrary_work: book.openlibrary_work.clone(),
                published: book.published.clone(),
                edition: book.edition.clone(),
                authors: book.authors.clone(),
                narrators: book.narrators.clone(),
            });
            if matches!(detail, Detail::Book(_)) {
                15
            } else {
                16
            }
        }
    };
    for (i, keyword) in keywords.iter().enumerate() {
        rows.entity_keyword.push(EntityKeyword {
            source,
            position: int(i)?,
            keyword: keys.id(Keyword, keyword),
        });
    }
    Ok(number)
}

fn encode_series(rows: &mut Rows, keys: &mut Keys, source: i32, series: &Series) -> Result<()> {
    use Lookup::{Company, Country, Language, Word};
    // Only the merge of sources fills this.
    ensure!(
        series.season_order.is_empty(),
        "series detail: no column for season_order"
    );
    rows.series.push(SeriesRow {
        source,
        seasons: series.seasons,
        episodes: series.episodes,
        original_language: id(keys, Language, &series.original_language),
        status: id(keys, Word, &series.status),
        format: id(keys, Word, &series.format),
        in_production: series.in_production,
        runtimes: series.runtimes.clone(),
        languages: ids(keys, Language, &series.languages),
        countries: ids(keys, Country, &series.countries),
        last_air_date: series.last_air_date.clone(),
        next_air_date: series.next_air_date.clone(),
        homepage: series.homepage.clone(),
    });
    for (country, certification) in &series.certifications {
        rows.certification.push(Certification {
            source,
            country: keys.id(Country, country),
            certification: certification.clone(),
        });
    }
    let Some(broadcast) = &series.broadcast else {
        return Ok(());
    };
    rows.broadcast.push(BroadcastRow {
        source,
        network: id(keys, Company, &broadcast.network),
        web_channel: id(keys, Company, &broadcast.web_channel),
        country: id(keys, Country, &broadcast.country),
        timezone: id(keys, Word, &broadcast.timezone),
        days: broadcast.days.clone(),
        air_time: broadcast.time.clone(),
        official_site: broadcast.official_site.clone(),
        source_url: broadcast.source_url.clone(),
    });
    for (slot, episode) in [(0, &broadcast.previous), (1, &broadcast.next)] {
        if let Some(episode) = episode {
            rows.scheduled_episode.push(ScheduledEpisodeRow {
                source,
                slot,
                season: episode.season,
                number: episode.number,
                title: episode.title.clone(),
                date: episode.date.clone(),
                airstamp: episode.airstamp.clone(),
            });
        }
    }
    Ok(())
}
