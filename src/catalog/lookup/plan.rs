//! Resolve evidence before choosing a queue or response format. Durable
//! requests and immediate discovery differ only in how they report progress.
use super::{Claims, Discovery, Hit, SourceKey, Uuid, primary};
use crate::catalog::{self, books, candidates, found};
use anyhow::Result;
use sqlx::{PgConnection, PgPool};

pub(in crate::catalog) enum Plan {
    Ready(Box<super::Item>),
    Select(Vec<Hit>),
    Fetch(SourceKey),
    NoMatch,
    Invalid,
}

// Search and ranking can be expensive, so they run before the lookup's
// transaction. A search result never establishes an identity.
pub(in crate::catalog) async fn local_hits(
    pool: &PgPool,
    d: &Discovery,
    lang: &str,
) -> Result<Vec<Hit>> {
    // Editions of a book are for the reader to choose from. A year filter would
    // hide similar ones.
    if books::is_book(&d.kind) {
        let Some(title) = d.query.as_deref() else {
            return Ok(Vec::new());
        };
        return super::search(pool, title, Some(&d.kind), lang, None, 20, 0).await;
    }
    let Some(q) = d.query.as_deref().filter(|_| d.ids.is_empty()) else {
        return Ok(Vec::new());
    };
    let artist = d.hints.as_ref().and_then(|h| h.artist.as_deref());
    let length = d.hints.as_ref().and_then(|h| h.duration_ms);
    // A song with an artist and a length binds by strict rules, which need every
    // recording of the title. A name match here cannot replace them.
    if d.kind == "recording" && artist.is_some() && length.is_some() {
        return Ok(Vec::new());
    }
    // Sources can disagree on a year. Try the given one first.
    let years = if d.year.is_some() {
        vec![d.year, None]
    } else {
        vec![None]
    };
    for year in years {
        let mut hits = super::named(pool, q, &d.kind, year, 20).await?;
        if let Some(hints) = &d.hints {
            super::rank(hints, pool, &mut hits).await?;
        }
        agreeing(d, &mut hits);
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    Ok(Vec::new())
}

// Only a record that agrees with the request ends a search. Anything else
// would hide the right one, which a provider can still know.
fn agreeing(d: &Discovery, hits: &mut Vec<Hit>) {
    hits.retain(|hit| {
        hit.exact
            && d.year.is_none_or(|year| {
                hit.date
                    .as_deref()
                    .and_then(|date| date.get(..4)?.parse::<i32>().ok())
                    .is_none_or(|other| year.abs_diff(other) <= 1)
            })
    });
    let hints = d.hints.as_ref();
    let artist = hints
        .and_then(|h| h.artist.as_deref())
        .map(super::name_key)
        .filter(|name| !name.is_empty());
    let length = hints.and_then(|h| h.duration_ms);
    if !matches!(d.kind.as_str(), "recording" | "release_group" | "release") {
        return;
    }
    hits.retain(|hit| {
        artist.as_ref().is_none_or(|name| {
            hit.artist
                .as_deref()
                .is_some_and(|credit| super::name_key(credit).contains(name.as_str()))
        }) && length.is_none_or(|ours| {
            d.kind != "recording"
                || hit
                    .duration_ms
                    .is_some_and(|theirs| ours.abs_diff(theirs) <= 3000)
        })
    });
}

// An ID identifies a possible owner. Only an item with facts can satisfy a
// request. Names that others mention remain fetchable.
async fn known(conn: &mut PgConnection, d: &Discovery, ids: &Claims) -> Result<Option<Plan>> {
    let kind = d.kind.as_str();
    let (providers, values): (Vec<&str>, Vec<&str>) =
        ids.iter().map(|(k, v)| (k.as_str(), v.as_str())).unzip();
    let mbid = ids
        .get("musicbrainz")
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|_| catalog::music::endpoint(kind).is_some());
    let owners = super::owners(conn, crate::items::kind(kind), &providers, &values, mbid).await?;

    let mut found = Vec::new();
    let mut exact = None;
    let mut verify_artist = false;
    for item in owners.into_iter().filter(|item| item.published) {
        let agrees = |(k, v): (&String, &String)| item.ids.get(k) == Some(v);
        // A new artist MBID can be checked against the provider's storefront
        // links. Only the provider's response may attach a new identity.
        verify_artist = kind == "artist"
            && ids.contains_key("musicbrainz")
            && !item.ids.contains_key("musicbrainz")
            && ids
                .iter()
                .all(|(k, v)| k == "musicbrainz" || agrees((k, v)));
        found.push(item.id);
        if ids.iter().all(agrees) {
            exact = Some(item)
        }
    }
    Ok(match (found.len(), exact) {
        (0, _) => None,
        (1, Some(item)) => Some(Plan::Ready(Box::new(item))),
        (1, None) if verify_artist => None,
        _ => Some(Plan::Select(super::hits(conn, &found).await?)),
    })
}

pub(in crate::catalog) async fn plan(
    conn: &mut PgConnection,
    d: &Discovery,
    lang: &str,
    local: Vec<Hit>,
) -> Result<Plan> {
    if books::is_book(&d.kind) {
        let Some(ids) = heya_metadata_api::BookIdentifiers::normalize(&d.ids) else {
            return Ok(Plan::Invalid);
        };
        if !ids.is_empty()
            && let Some(matched) = known(conn, d, &ids).await?
        {
            return Ok(matched);
        }
        return Ok(if !local.is_empty() {
            Plan::Select(local)
        } else if d.query.is_some() || !ids.is_empty() {
            Plan::NoMatch
        } else {
            Plan::Invalid
        });
    }
    if !d.ids.is_empty() {
        if let Some(matched) = known(conn, d, &d.ids).await? {
            return Ok(matched);
        }
        if let Some(key) = primary(&d.kind, &d.ids, lang) {
            return Ok(Plan::Fetch(key));
        }
    }
    if !local.is_empty() {
        return Ok(Plan::Select(local));
    }
    let query = if let Some(imdb) = d.ids.get("imdb").filter(|s| {
        matches!(d.kind.as_str(), "movie" | "person" | "tv" | "anime")
            && catalog::screen::valid_imdb(s, d.kind == "person")
    }) {
        candidates::Query {
            query: imdb.clone(),
            year: None,
            imdb: true,
            artist: None,
            store: None,
        }
    } else if let Some(q) = d.query.as_deref() {
        let hints = d.hints.as_ref();
        let artist = hints.and_then(|h| h.artist.as_deref());
        candidates::Query {
            // Only a text lookup can continue at the stores.
            store: match d.kind.as_str() {
                _ if !d.ids.is_empty() => None,
                "recording" => Some(catalog::store_search::Wanted {
                    clue: hints.and_then(|h| h.clue.clone()),
                    code: hints
                        .and_then(|h| h.isrc.as_deref())
                        .and_then(catalog::store_search::isrc_code),
                    ..catalog::store_search::Wanted::new(
                        q,
                        artist,
                        hints.and_then(|h| h.duration_ms),
                    )
                }),
                "release_group" if artist.is_some() => Some(catalog::store_search::Wanted {
                    tracks: hints.and_then(|h| h.track_count),
                    readings: catalog::store_search::untagged(q),
                    seconds: hints.map(|h| h.track_seconds.clone()).unwrap_or_default(),
                    clue: hints.and_then(|h| h.clue.clone()),
                    ..catalog::store_search::Wanted::new(q, artist, None)
                }),
                _ => None,
            },
            ..candidates::Query::text(
                q,
                d.year,
                artist.filter(|_| matches!(d.kind.as_str(), "release_group" | "release")),
            )
        }
    } else {
        return Ok(Plan::Invalid);
    };
    Ok(found::key(&d.kind, &query, lang)?.map_or(Plan::Invalid, Plan::Fetch))
}
