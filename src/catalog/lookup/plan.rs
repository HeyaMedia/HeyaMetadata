//! Resolve evidence before choosing a queue or response format. Durable
//! requests and immediate discovery differ only in how they report progress.
use super::{Claims, Discovery, Hit, SourceKey, Uuid, primary};
use crate::catalog::{self, books, candidates, found};
use anyhow::Result;
use sqlx::{PgConnection, PgPool, types::Json};

pub(in crate::catalog) enum Plan {
    Ready(Uuid),
    Select(Vec<Hit>),
    Fetch(SourceKey),
    NoMatch,
    Invalid,
}

// Search and ranking can be expensive. Do them before taking the shared
// admission lock. A search result never establishes an identity.
pub(in crate::catalog) async fn local_hits(
    pool: &PgPool,
    d: &Discovery,
    lang: &str,
) -> Result<Vec<Hit>> {
    if books::is_book(&d.kind) {
        return books::shortlist(pool, d, lang).await;
    }
    let Some(q) = d.query.as_deref().filter(|_| d.ids.is_empty()) else {
        return Ok(Vec::new());
    };
    // Resolve a single exact mirror result to a selectable catalogue UUID.
    // The client must still corroborate the candidate or ask for review.
    if d.kind == "artist" && crate::musicbrainz::read_enabled() && crate::archive::catalog_enabled()
    {
        let name = super::name_key(q);
        if !name.is_empty() {
            // Only a hit titled with the name is taken, so ask for those.
            let mut exact = catalog::search::titled_artists(pool, q, lang)
                .await?
                .into_iter()
                .filter(|hit| super::name_key(&hit.title) == name);
            if let Some(mut hit) = exact.next()
                && exact.next().is_none()
                && let Some(mbid) = hit.musicbrainz
            {
                let id = catalog::access::open_id(pool, mbid).await?;
                if let Some(saved) = catalog::store::published(pool, id, lang).await?
                    && saved.record.ids.get("musicbrainz") == Some(&mbid.to_string())
                {
                    hit.id = Some(id);
                    return Ok(vec![hit]);
                }
            }
        }
    }
    let artist = d.hints.as_ref().and_then(|h| h.artist.as_deref());
    let length = d.hints.as_ref().and_then(|h| h.duration_ms);
    // A song with an artist and a length binds by strict rules, which need every
    // recording that the provider knows. A name match here cannot replace them.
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
        let mut hits = super::search(pool, q, Some(&d.kind), lang, year, 20, 0).await?;
        found::extend(pool, &mut hits, q, Some(&d.kind), year, 20).await?;
        if let Some(hints) = &d.hints {
            super::rank(hints, pool, &mut hits, lang).await?;
        }
        agreeing(pool, d, &mut hits).await?;
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    Ok(Vec::new())
}

// Only a record that agrees with the request ends a search. Anything else
// would hide the right one, which a provider can still know.
async fn agreeing(pool: &PgPool, d: &Discovery, hits: &mut Vec<Hit>) -> Result<()> {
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
    if hits.is_empty()
        || !matches!(d.kind.as_str(), "recording" | "release_group" | "release")
        || (artist.is_none() && length.is_none())
    {
        return Ok(());
    }
    let ids: Vec<Uuid> = hits.iter().filter_map(|h| h.id).collect();
    let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
    let saved: Vec<(Uuid, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT DISTINCT ON(entity_id) entity_id,
            (SELECT string_agg(l->>'title',', ' ORDER BY n) FROM jsonb_array_elements(links)
                WITH ORDINALITY x(l,n) WHERE l->>'relation'='artist_credit'),
            (body#>>'{detail,data,duration_ms}')::bigint
         FROM projection WHERE entity_id=ANY($1) ORDER BY entity_id,language",
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    drop(tx);
    for (id, credit, duration) in saved {
        if let Some(hit) = hits.iter_mut().find(|h| h.id == Some(id)) {
            hit.artist = hit.artist.take().or(credit);
            hit.duration_ms = hit.duration_ms.or(duration);
        }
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
    Ok(())
}

// A claim identifies a possible owner. Only a published catalogue record
// can satisfy a request. Unfilled credits and editions remain fetchable.
async fn known(
    conn: &mut PgConnection,
    d: &Discovery,
    ids: &Claims,
    lang: &str,
) -> Result<Option<Plan>> {
    let kind = d.kind.as_str();
    // A merged MusicBrainz ID keeps the receipt that proved the redirect.
    // It stands for the current ID of that record.
    let mut ids = ids.clone();
    if catalog::music::mergeable(kind)
        && let Some(old) = ids.get("musicbrainz")
        && let Some(current) = sqlx::query_scalar::<_, String>(
            "SELECT c.value FROM source_record s JOIN claim c ON c.entity_id=s.entity_id
               AND c.kind=s.kind AND c.scheme='musicbrainz'
             WHERE s.provider='musicbrainz' AND s.kind=$1 AND s.external=$2
               AND s.language='und' AND c.value<>s.external",
        )
        .bind(kind)
        .bind(old)
        .fetch_optional(&mut *conn)
        .await?
    {
        ids.insert("musicbrainz".into(), current);
    }
    let ids = &ids;
    let owners: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT DISTINCT e.id,e.retired FROM jsonb_each_text($2) x
         JOIN claim c ON c.scheme=x.key AND c.value=x.value
         JOIN entity e ON c.entity_id=e.id WHERE c.kind=$1 ORDER BY e.id",
    )
    .bind(kind)
    .bind(Json(ids))
    .fetch_all(&mut *conn)
    .await?;
    if owners.iter().any(|(_, retired)| *retired) {
        return Ok(Some(Plan::NoMatch));
    }

    let mut hits = Vec::new();
    let mut exact = None;
    let mut verify_artist = false;
    for (id, _) in owners {
        let Some(item) = catalog::store::published(&mut *conn, id, lang).await? else {
            continue;
        };
        let saved = &item.record.ids;
        let agrees = |(k, v): (&String, &String)| saved.get(k) == Some(v);
        if ids.iter().all(agrees) && (!books::is_book(kind) || books::compatible(d, &item.record)) {
            exact = Some(id)
        }
        // A new artist MBID can be checked against the provider's storefront
        // links. Only the provider's response may attach a new identity.
        verify_artist = kind == "artist"
            && ids.contains_key("musicbrainz")
            && !saved.contains_key("musicbrainz")
            && ids
                .iter()
                .all(|(k, v)| k == "musicbrainz" || agrees((k, v)));
        hits.push(Hit {
            id: Some(id),
            kind: kind.into(),
            title: item.record.title,
            date: item.record.date,
            ..Default::default()
        });
    }
    Ok(match (hits.len(), exact) {
        (0, _) => None,
        (1, Some(id)) => Some(Plan::Ready(id)),
        (1, None) if verify_artist => None,
        _ => Some(Plan::Select(hits)),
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
            && let Some(matched) = known(conn, d, &ids, lang).await?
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
        if let Some(matched) = known(conn, d, &d.ids, lang).await? {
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
                "recording" => Some(catalog::store_search::Wanted::new(
                    q,
                    artist,
                    hints.and_then(|h| h.duration_ms),
                )),
                "release_group" if artist.is_some() => Some(catalog::store_search::Wanted {
                    tracks: hints.and_then(|h| h.track_count),
                    readings: catalog::store_search::untagged(q),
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
