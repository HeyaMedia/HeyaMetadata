//! Rows to `Facts`. The rows of one source arrive in any order.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};

use heya_metadata_api::{BookDetails, BookFormat};

use super::{
    encode::{ALIAS, ANIME_RELATIONS, ATTRIBUTION, DATE, LOCALIZED, MAIN, ORIGINAL, image_id},
    names::{Lookup, Names, Target},
    rows::*,
};
use crate::catalog::model::*;

fn name(names: &mut Names, lookup: Lookup, id: Option<i32>) -> Option<String> {
    id.map(|id| names.name(lookup, id))
}

fn list(names: &mut Names, lookup: Lookup, ids: &[i32]) -> Vec<String> {
    ids.iter().map(|&id| names.name(lookup, id)).collect()
}

fn sorted<'a, T>(rows: &'a [T], key: impl Fn(&T) -> i32) -> Vec<&'a T> {
    let mut sorted: Vec<_> = rows.iter().collect();
    sorted.sort_by_key(|row| key(row));
    sorted
}

fn unsigned(value: i32) -> Result<u32> {
    u32::try_from(value).context("negative count")
}

fn long(value: i64) -> Result<u64> {
    u64::try_from(value).context("negative count")
}

pub(super) fn decode(rows: &Rows, names: &mut Names) -> Result<Facts> {
    use Lookup::{Country, Genre, ImageCategory, Language, Word};
    let fact = rows.fact.first().context("source without facts")?;
    let mut facts = Facts::default();
    for row in &rows.source_id {
        facts
            .ids
            .insert(names.name(Word, row.scheme), row.value.clone());
    }
    for row in sorted(&rows.title, |r| r.position) {
        let value = row.value.clone();
        match row.kind {
            MAIN => facts.title = Some(value),
            ORIGINAL => facts.original_title = Some(value),
            ALIAS => facts.aliases.push(value),
            LOCALIZED => {
                let language = row.language.context("title without a language")?;
                facts.titles.insert(names.name(Language, language), value);
            }
            DATE => facts.date = Some(value),
            other => bail!("unknown title kind {other}"),
        }
    }
    for row in &rows.description {
        facts
            .descriptions
            .insert(names.name(Language, row.language), row.body.clone());
    }
    for row in sorted(&rows.entity_genre, |r| r.position) {
        facts.genres.push(names.name(Genre, row.genre_name));
    }
    facts.lyrics = rows.lyrics.first().map(|row| Lyrics {
        id: row.id.clone(),
        instrumental: row.instrumental,
        plain_sha256: row.plain_sha256.clone(),
        synced_sha256: row.synced_sha256.clone(),
    });
    for row in &rows.metric {
        facts
            .metrics
            .insert(names.name(Word, row.name), long(row.value)?);
    }
    for row in sorted(&rows.rating, |r| r.position) {
        facts.ratings.push(Rating {
            source: names.name(Word, row.provider),
            system: names.name(Word, row.system),
            value: row.value.0,
            scale: row.scale.0,
            votes: row.votes.map(long).transpose()?,
        });
    }
    for row in sorted(&rows.artwork, |r| r.position) {
        let source = names.name(Word, row.image_source);
        let category = names.name(ImageCategory, row.category);
        let image = Image {
            id: row
                .image_id
                .clone()
                .unwrap_or_else(|| image_id(&source, &category, &row.path)),
            source,
            category,
            path: row.path.clone(),
            thumbnail: row.thumbnail.clone(),
            language: name(names, Language, row.language),
            width: row.width.map(unsigned).transpose()?,
            height: row.height.map(unsigned).transpose()?,
            likes: row.likes.map(unsigned).transpose()?,
        };
        match &row.cover {
            Some(album) => {
                facts.album_covers.insert(album.clone(), image);
            }
            None => facts.artwork.push(image),
        }
    }
    if fact.watch {
        let mut watch = WatchAvailability {
            attribution: ATTRIBUTION.into(),
            providers: BTreeMap::new(),
            regions: BTreeMap::new(),
        };
        for row in &rows.watch_service {
            watch.providers.insert(
                row.provider_key.clone(),
                WatchProvider {
                    name: names.name(Lookup::WatchProvider, row.provider),
                    logo_path: row.logo_path.clone(),
                    title_url: row.title_url.clone(),
                },
            );
        }
        for region in &rows.watch_region {
            let mut offers = BTreeMap::new();
            for row in rows
                .watch_offer
                .iter()
                .filter(|o| o.country == region.country)
            {
                offers.insert(names.name(Word, row.offer), row.providers.clone());
            }
            watch.regions.insert(
                names.name(Country, region.country),
                WatchRegion {
                    url: region.url.clone(),
                    offers,
                },
            );
        }
        facts.watch = Some(watch);
    }
    facts.links = decode_links(rows, names);
    facts.detail = fact
        .detail
        .map(|kind| decode_detail(rows, names, kind))
        .transpose()?;
    Ok(facts)
}

/// Where the parts of each link are, so that a long list is read once.
fn parts<T>(rows: &[T], key: impl Fn(&T) -> (i32, i32)) -> BTreeMap<i32, Vec<&T>> {
    let mut sorted: Vec<_> = rows.iter().collect();
    sorted.sort_by_key(|row| key(row));
    let mut parts = BTreeMap::<i32, Vec<&T>>::new();
    for row in sorted {
        parts.entry(key(row).0).or_default().push(row);
    }
    parts
}

/// A link with what its target's reference says, to be changed by its row.
fn pointed(names: &mut Names, relation: &str, target: Option<i32>) -> (Link, Target) {
    let mut link = Link {
        relation: relation.into(),
        ..Default::default()
    };
    let mut known = Target::default();
    if let Some(id) = target {
        let (reference, about) = names.reference(id);
        link.target = Some(reference);
        known = about;
    }
    (link, known)
}

fn title(own: &Option<String>, known: &Option<String>) -> String {
    own.clone().or_else(|| known.clone()).unwrap_or_default()
}

/// Nothing stored means as the reference, and '' means none.
fn described(own: &Option<String>, known: Option<String>) -> Option<String> {
    match own {
        None => known,
        Some(value) if value.is_empty() => None,
        Some(value) => Some(value.clone()),
    }
}

fn credit(artist: &Option<String>) -> Vec<Credit> {
    artist
        .iter()
        .map(|name| Credit {
            name: name.clone(),
            id: None,
            join_phrase: String::new(),
        })
        .collect()
}

fn either(second: bool, a: &'static str, b: &'static str) -> &'static str {
    if second { b } else { a }
}

fn decode_links(rows: &Rows, names: &mut Names) -> Vec<Link> {
    use Lookup::{Company, Job, Language, Word};
    let mut links: Vec<(i32, Link)> = Vec::new();
    for row in &rows.cast_credit {
        let relation = either(row.guest, "cast", "guest_stars");
        let (mut link, known) = pointed(names, relation, row.person);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.position = row.position;
        link.character = row.character.clone();
        links.push((row.ordinal, link));
    }
    for row in &rows.crew_credit {
        let relation = either(row.creator, "crew", "creator");
        let (mut link, known) = pointed(names, relation, row.person);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.role = name(names, Job, row.job);
        links.push((row.ordinal, link));
    }
    for row in &rows.filmography {
        let relation = either(row.known_for, "filmography", "known_for");
        let (mut link, known) = pointed(names, relation, row.title);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.overview = described(&row.overview, known.overview);
        link.role = name(names, Job, row.job);
        link.position = row.position;
        link.score = row.score.map(|s| s.0);
        link.character = row.character.clone();
        links.push((row.ordinal, link));
    }
    for row in &rows.entity_company {
        let relation = either(row.network, "studio", "network");
        let (mut link, _) = pointed(names, relation, row.target);
        link.title = names.name(Company, row.company);
        links.push((row.ordinal, link));
    }
    for row in &rows.season_list {
        let (mut link, known) = pointed(names, "season", row.season);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.overview = described(&row.overview, known.overview);
        link.position = row.number;
        links.push((row.ordinal, link));
    }
    for row in &rows.episode_list {
        let (mut link, known) = pointed(names, "episode", row.episode);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.overview = described(&row.overview, known.overview);
        link.position = row.number;
        link.role = name(names, Word, row.category);
        link.duration_ms = row.duration_ms;
        links.push((row.ordinal, link));
    }
    for row in &rows.episode_placement {
        let (mut link, known) = pointed(names, "placement", row.episode);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.duration_ms = row.duration_ms;
        links.push((row.ordinal, link));
    }
    for row in &rows.translation {
        let (mut link, known) = pointed(names, "translation", row.episode);
        link.title = title(&row.name, &known.name);
        link.overview = described(&row.overview, known.overview);
        links.push((row.ordinal, link));
    }
    for row in &rows.video {
        let (mut link, known) = pointed(names, "video", row.video);
        link.title = title(&row.name, &known.name);
        link.role = name(names, Word, row.category);
        links.push((row.ordinal, link));
    }
    for row in &rows.similar_title {
        let relation = either(row.recommended, "similar", "recommendation");
        let (mut link, known) = pointed(names, relation, row.title);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.overview = described(&row.overview, known.overview);
        link.position = row.position;
        link.score = row.score.map(|s| s.0);
        links.push((row.ordinal, link));
    }
    for row in &rows.store_release {
        let relation = either(row.song_album, "store_release", "release");
        let (mut link, known) = pointed(names, relation, row.release);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.role = name(names, Word, row.category);
        link.position = row.position;
        link.medium = row.medium;
        link.duration_ms = row.duration_ms;
        link.credits = credit(&row.artist);
        links.push((row.ordinal, link));
    }
    for row in &rows.store_track {
        let relation = either(row.top, "store_track", "top_track");
        let (mut link, known) = pointed(names, relation, row.recording);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.role = name(names, Word, row.category);
        link.position = row.position;
        link.medium = row.medium;
        link.duration_ms = row.duration_ms;
        link.credits = credit(&row.artist);
        links.push((row.ordinal, link));
    }
    for row in &rows.member {
        let (mut link, known) = pointed(names, "member", row.member);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.date = described(&row.date, known.date);
        link.overview = described(&row.overview, known.overview);
        link.position = row.position;
        links.push((row.ordinal, link));
    }
    for row in &rows.collection {
        let (mut link, known) = pointed(names, "collection", row.collection);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        links.push((row.ordinal, link));
    }
    for row in &rows.anime_relation {
        let relation = usize::try_from(row.kind)
            .ok()
            .and_then(|kind| ANIME_RELATIONS.get(kind))
            .copied()
            .unwrap_or_default();
        let (mut link, known) = pointed(names, relation, row.entry);
        link.title = title(&row.name, &known.name);
        link.image = described(&row.image, known.image);
        link.image_thumbnail = described(&row.image_thumbnail, known.image_thumbnail);
        link.date = described(&row.date, known.date);
        link.role = name(names, Word, row.role);
        links.push((row.ordinal, link));
    }
    for row in &rows.artist_credit {
        let relation = either(row.composer, "artist_credit", "artist");
        let (mut link, known) = pointed(names, relation, row.artist);
        link.title = title(&row.name, &known.name);
        link.role = name(names, Job, row.role);
        links.push((row.ordinal, link));
    }
    for row in &rows.link {
        let (mut link, _) = pointed(names, "url", None);
        link.title = row.url.clone();
        link.role = name(names, Word, row.site);
        links.push((row.ordinal, link));
    }
    links.sort_by_key(|(ordinal, _)| *ordinal);

    let titles = parts(&rows.link_title, |r| (r.ordinal, r.language));
    let external = parts(&rows.link_external_id, |r| (r.ordinal, r.scheme));
    let numbers = parts(&rows.episode_number, |r| (r.ordinal, r.position));
    for (ordinal, link) in &mut links {
        for part in titles.get(ordinal).into_iter().flatten() {
            link.titles
                .insert(names.name(Language, part.language), part.title.clone());
        }
        for part in external.get(ordinal).into_iter().flatten() {
            link.external_ids
                .insert(names.name(Word, part.scheme), part.value.clone());
        }
        for part in numbers.get(ordinal).into_iter().flatten() {
            link.placements.push(Placement {
                scheme: names.name(Word, part.scheme),
                season: part.season,
                episode: part.episode.clone(),
                absolute: part.absolute.clone(),
            });
        }
    }
    links.into_iter().map(|(_, link)| link).collect()
}

fn decode_detail(rows: &Rows, names: &mut Names, kind: i16) -> Result<Detail> {
    use Lookup::{Company, Country, Job, Language, Word};
    let keywords: Vec<String> = sorted(&rows.entity_keyword, |r| r.position)
        .into_iter()
        .map(|row| names.name(Lookup::Keyword, row.keyword))
        .collect();
    Ok(match kind {
        1 => {
            let row = rows.movie.first().context("movie row missing")?;
            let mut releases = Vec::new();
            for release in sorted(&rows.release_event, |r| r.position) {
                releases.push(ReleaseEvent {
                    region: names.name(Country, release.country),
                    date: release.date.clone(),
                    certification: release.certification.clone(),
                    format: release.format,
                });
            }
            Detail::Movie(Film {
                budget: row.budget.map(long).transpose()?,
                revenue: row.revenue.map(long).transpose()?,
                runtime: row.runtime,
                status: name(names, Word, row.status),
                tagline: row.tagline.clone(),
                original_language: name(names, Language, row.original_language),
                countries: list(names, Country, &row.countries),
                languages: list(names, Language, &row.languages),
                keywords,
                homepage: row.homepage.clone(),
                releases,
                popularity: row.popularity.map(|p| p.0),
                adult: row.adult,
                animation: row.animation,
            })
        }
        2 => {
            let row = rows.person.first().context("person row missing")?;
            Detail::Person(Person {
                birth_place: row.birth_place.clone(),
                died: row.died.clone(),
                department: name(names, Job, row.department),
                homepage: row.homepage.clone(),
                gender: row.gender,
                popularity: row.popularity.map(|p| p.0),
            })
        }
        3 => Detail::Tv(decode_series(rows, names, keywords)?),
        4 => Detail::Anime(decode_series(rows, names, keywords)?),
        5 | 6 => {
            let row = rows.season.first().context("season row missing")?;
            let season = Season {
                series_id: row.series_id.clone(),
                number: row.number,
                episode_count: row.episode_count,
                anidb_entry: row.anidb_entry.clone(),
            };
            if kind == 5 {
                Detail::Season(season)
            } else {
                Detail::AnimeSeason(season)
            }
        }
        7 | 8 => {
            let row = rows.episode.first().context("episode row missing")?;
            let episode = Episode {
                series_id: row.series_id.clone(),
                season: row.season,
                episode: row.episode,
                category: name(names, Word, row.category),
                production_code: row.production_code.clone(),
                runtime: row.runtime,
            };
            if kind == 7 {
                Detail::Episode(episode)
            } else {
                Detail::AnimeEpisode(episode)
            }
        }
        9 => Detail::Collection,
        10 => Detail::Artist(Artist::default()),
        11 => Detail::ReleaseGroup(Album::default()),
        12 => {
            let row = rows.music_release.first().context("release row missing")?;
            Detail::Release(Release {
                barcode: row.barcode.clone(),
                country: name(names, Country, row.country),
                ..Default::default()
            })
        }
        13 => {
            let row = rows
                .music_recording
                .first()
                .context("recording row missing")?;
            Detail::Recording(Recording {
                duration_ms: row.duration_ms,
                isrcs: row.isrcs.clone(),
                ..Default::default()
            })
        }
        14 => {
            let row = rows.music_work.first().context("work row missing")?;
            Detail::Work(Work {
                category: name(names, Word, row.category),
                ..Default::default()
            })
        }
        15 | 16 => {
            let row = rows.book.first().context("book row missing")?;
            let book = BookDetails {
                format: match row.format {
                    1 => BookFormat::Print,
                    2 => BookFormat::Ebook,
                    3 => BookFormat::Audiobook,
                    other => bail!("unknown book format {other}"),
                },
                openlibrary_work: row.openlibrary_work.clone(),
                authors: row.authors.clone(),
                narrators: row.narrators.clone(),
                language: name(names, Language, row.language),
                publisher: name(names, Company, row.publisher),
                published: row.published.clone(),
                edition: row.edition.clone(),
            };
            if kind == 15 {
                Detail::Book(book)
            } else {
                Detail::Audiobook(book)
            }
        }
        other => bail!("unknown detail kind {other}"),
    })
}

fn decode_series(rows: &Rows, names: &mut Names, keywords: Vec<String>) -> Result<Series> {
    use Lookup::{Company, Country, Language, Word};
    let row = rows.series.first().context("series row missing")?;
    let broadcast = rows.broadcast.first().map(|b| {
        let episode = |slot| {
            rows.scheduled_episode
                .iter()
                .find(|e| e.slot == slot)
                .map(|e| ScheduledEpisode {
                    season: e.season,
                    number: e.number,
                    title: e.title.clone(),
                    date: e.date.clone(),
                    airstamp: e.airstamp.clone(),
                })
        };
        Broadcast {
            network: name(names, Company, b.network),
            web_channel: name(names, Company, b.web_channel),
            country: name(names, Country, b.country),
            timezone: name(names, Word, b.timezone),
            days: b.days.clone(),
            time: b.air_time.clone(),
            previous: episode(0),
            next: episode(1),
            official_site: b.official_site.clone(),
            source_url: b.source_url.clone(),
        }
    });
    let mut certifications = Claims::new();
    for c in &rows.certification {
        certifications.insert(names.name(Country, c.country), c.certification.clone());
    }
    Ok(Series {
        original_language: name(names, Language, row.original_language),
        status: name(names, Word, row.status),
        format: name(names, Word, row.format),
        in_production: row.in_production,
        last_air_date: row.last_air_date.clone(),
        seasons: row.seasons,
        season_order: Vec::new(),
        episodes: row.episodes,
        runtimes: row.runtimes.clone(),
        languages: list(names, Language, &row.languages),
        countries: list(names, Country, &row.countries),
        keywords,
        certifications,
        homepage: row.homepage.clone(),
        next_air_date: row.next_air_date.clone(),
        broadcast,
    })
}
