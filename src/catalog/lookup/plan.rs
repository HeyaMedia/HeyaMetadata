//! Resolve evidence before choosing a queue or response format. Durable
//! requests and immediate discovery differ only in how they report progress.
use super::{Claims, Discovery, Hit, SourceKey, Uuid, primary};
use crate::catalog::{self, books, candidates};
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
            let mut exact = catalog::search::all(pool, q, Some("artist"), lang, None, 20, 0)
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
    let mut hits = super::search(pool, q, Some(&d.kind), lang, d.year, 20, 0).await?;
    if let Some(hints) = &d.hints {
        super::rank(hints, pool, &mut hits, lang).await?;
    }
    Ok(hits)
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
            recording: None,
            id: Some(id),
            musicbrainz: None,
            kind: kind.into(),
            title: item.record.title,
            date: item.record.date,
            candidate: None,
            store: None,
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
            store: None,
        }
    } else if let Some(q) = d.query.as_deref() {
        if !d.upstream {
            return Ok(Plan::NoMatch);
        }
        candidates::Query {
            query: q.trim().to_lowercase(),
            year: d.year,
            imdb: false,
            // Only a text lookup can continue at the stores.
            store: (d.kind == "recording" && d.ids.is_empty()).then(|| {
                let hints = d.hints.as_ref();
                catalog::store_search::Wanted::new(
                    q,
                    hints.and_then(|h| h.artist.as_deref()),
                    hints.and_then(|h| h.duration_ms),
                )
            }),
        }
    } else {
        return Ok(Plan::Invalid);
    };
    let provider = match d.kind.as_str() {
        "movie" | "tv" | "person" | "anime" => "tmdb",
        kind if catalog::music::endpoint(kind).is_some() => "musicbrainz",
        _ => return Ok(Plan::Invalid),
    };
    Ok(Plan::Fetch(SourceKey::new(
        provider,
        &format!("search_{}", d.kind),
        &serde_json::to_string(&query)?,
        lang,
    )))
}
