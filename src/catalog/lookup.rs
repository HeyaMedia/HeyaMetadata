use super::model::*;
use crate::movies::{self, Admission, SourceKey};
use anyhow::Result;
pub use heya_metadata_api::{Decision, Discovery, Hints, Hit};
use riverqueue::Client;
use sqlx::PgPool;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub(crate) fn name_key(title: &str) -> String {
    title
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

// Only inspect the fixed local shortlist. A strong score still requires selection.
pub(super) async fn rank(
    hints: &Hints,
    pool: &PgPool,
    candidates: &mut [Hit],
    lang: &str,
) -> Result<()> {
    if candidates.len() < 2 {
        return Ok(());
    }
    let ids: Vec<Uuid> = candidates.iter().filter_map(|h| h.id).collect();
    let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
    let ranks:std::collections::BTreeMap<Uuid,i32>=sqlx::query_as::<_,(Uuid,i32)>(
            "SELECT DISTINCT ON(entity_id) entity_id,
                (CASE WHEN $2 IS NOT NULL AND EXISTS (SELECT 1 FROM jsonb_array_elements(links) l
                    WHERE l->>'relation'='artist_credit' AND lower(l->>'title')=lower($2)) THEN 1 ELSE 0 END)
                + (CASE WHEN $3 IS NOT NULL AND EXISTS (SELECT 1 FROM jsonb_array_elements(links) l
                    WHERE l->>'relation'='cast' AND lower(l->>'title')=lower($3)) THEN 1 ELSE 0 END)
                + (CASE WHEN abs((body#>>'{detail,data,duration_ms}')::bigint-$4::bigint)<=2000 THEN 1 ELSE 0 END)
                + (CASE WHEN (body#>>'{counts,track}')::int=$5 THEN 1 ELSE 0 END) AS score
             FROM projection WHERE entity_id=ANY($1)
             ORDER BY entity_id,(language=$6) DESC,(language='und') DESC,language")
             .bind(ids).bind(hints.artist.as_deref()).bind(hints.cast.as_deref()).bind(hints.duration_ms).bind(hints.track_count)
             .bind(lang).fetch_all(&mut *tx).await?.into_iter().collect();
    candidates.sort_by_key(|h| {
        std::cmp::Reverse(
            h.id.and_then(|id| ranks.get(&id).copied())
                .unwrap_or_default(),
        )
    });
    Ok(())
}

pub use heya_metadata_api::locale;

/// "und" lets a reader see a provider's untagged original. Never send it
/// as a language preference to an upstream API.
pub fn read_locale(value: Option<&str>) -> Option<&'static str> {
    if value.is_some_and(|s| s.eq_ignore_ascii_case("und")) {
        Some("und")
    } else {
        locale(value)
    }
}

pub async fn search(
    pool: &PgPool,
    query: &str,
    kind: Option<&str>,
    language: &str,
    year: Option<i32>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Hit>> {
    let q = query.trim().to_lowercase();
    if q.is_empty()
        || q.len() > 256
        || !(1..=100).contains(&limit)
        || !(0..=10000).contains(&offset)
    {
        return Ok(vec![]);
    }
    let aliases = if kind.is_none() || kind == Some("anime") {
        super::search::series_aliases(pool, query).await?
    } else {
        Vec::new()
    };
    if crate::archive::catalog_enabled() {
        return super::search::Query {
            q: query,
            series: &aliases,
            kind: kind.unwrap_or_default(),
            language,
            year,
            limit,
            offset,
            ..Default::default()
        }
        .hits(None)
        .await;
    }
    Ok(sqlx::query_as(
        "WITH candidates AS (
           SELECT DISTINCT ON (p.entity_id) p.entity_id AS id,e.kind,
              coalesce(CASE WHEN p.language<>$3 THEN catalog_text(p.localized,$3,'title')->>'value' END,p.body->>'title') AS title,
              p.body->>'date' AS date, NULL::uuid AS candidate,
              CASE WHEN $1=ANY(names) THEN 0 WHEN p.entity_id=ANY($7) OR $8=ANY(names) THEN 1 ELSE 2 END AS rank
           FROM projection p JOIN entity e ON e.id=p.entity_id
           WHERE NOT e.retired AND e.redirect IS NULL AND ($2 IS NULL OR e.kind=$2)
             AND ($4 IS NULL OR left(p.body->>'date',4)=$4)
             AND (p.entity_id=ANY($7) OR $8=ANY(names) OR EXISTS(SELECT 1 FROM unnest(names) n WHERE strpos(n,$1)>0)
                OR EXISTS(SELECT 1 FROM claim WHERE entity_id=e.id AND lower(value)=$1))
           ORDER BY p.entity_id,(p.language=$3) DESC,(p.language='und') DESC,(p.language='en-US') DESC,p.language)
         SELECT * FROM candidates ORDER BY rank,title,id LIMIT $5 OFFSET $6",
    )
    .bind(q)
    .bind(kind)
    .bind(language)
    .bind(year.map(|v| v.to_string()))
    .bind(limit)
    .bind(offset)
    .bind(aliases)
    .bind(name_key(query))
    .fetch_all(pool)
    .await?)
}

pub fn positive(s: &str) -> bool {
    s.parse::<i64>().is_ok_and(|n| n > 0 && s == n.to_string())
}

pub fn primary(kind: &str, ids: &Claims, lang: &str) -> Option<SourceKey> {
    match kind {
        kind if super::music::endpoint(kind).is_some() && !ids.contains_key("musicbrainz") => {
            ["apple", "deezer", "discogs", "tidal", "openopus"]
                .into_iter()
                .find_map(|s| super::extras::key(s, kind, ids))
        }
        kind if super::music::endpoint(kind).is_some() => Some(SourceKey::new(
            "musicbrainz",
            kind,
            &super::music::mbid(ids.get("musicbrainz")?)?,
            "und",
        )),
        "movie" | "person" | "collection" | "tv" | "anime" => {
            if let Some(id) = ids.get("tmdb").filter(|id| positive(id)) {
                Some(SourceKey::new("tmdb", kind, id, lang))
            } else if kind == "tv"
                && let Some(id) = ids.get("tvmaze").filter(|s| positive(s))
            {
                Some(SourceKey::new("tvmaze", kind, id, "und"))
            } else {
                Some(SourceKey::new(
                    "tvdb",
                    kind,
                    ids.get("tvdb").filter(|s| positive(s))?,
                    "und",
                ))
            }
        }
        "season" | "episode" | "anime_season" | "anime_episode" => {
            let path = ids.get("tmdb_order")?;
            super::episodic::parent_path(path, kind.ends_with("episode"))?;
            Some(SourceKey::new("tmdb", kind, path, lang))
        }
        _ => None,
    }
}

pub async fn request(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    key: &SourceKey,
    owner: Option<Uuid>,
    retry: bool,
) -> Result<Decision> {
    let result = movies::admit(pool, jobs, actor, key, owner, retry, None).await?;
    decision(pool, key, result).await
}
pub async fn decision(pool: &PgPool, key: &SourceKey, result: Admission) -> Result<Decision> {
    Ok(match result {
        Admission::Pending(r) => Decision {
            request_id: Some(r.request_id),
            ..Decision::state("pending")
        },
        Admission::Fresh => {
            let id: Option<Uuid> = sqlx::query_scalar(
                "SELECT entity_id FROM source_record
                WHERE provider=$1 AND kind=$2 AND external=$3 AND language=$4",
            )
            .bind(&key.provider)
            .bind(&key.kind)
            .bind(&key.external)
            .bind(&key.language)
            .fetch_one(pool)
            .await?;
            id.map(Decision::matched)
                .unwrap_or_else(|| Decision::state("no_match"))
        }
        Admission::Missing => Decision::state("no_match"),
        Admission::Paused => Decision::state("paused"),
        Admission::Full => Decision::state("full"),
        Admission::Failed => Decision::state("failed"),
        Admission::NotFailed => Decision::state("not_failed"),
    })
}

pub(super) fn valid_evidence(d: &Discovery) -> bool {
    heya_metadata_api::KINDS.contains(&d.kind.as_str())
        && d.ids.len() <= 10
        && d.ids.iter().all(|(k, v)| {
            !k.trim().is_empty() && k.len() <= 32 && !v.trim().is_empty() && v.len() <= 128
        })
        && d.query
            .as_deref()
            .is_none_or(|q| !q.trim().is_empty() && q.len() <= 256)
        && d.hints.as_ref().is_none_or(|h| h.valid())
}

pub async fn discover(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    d: &Discovery,
) -> Result<Decision> {
    let Some(lang) = locale(d.language.as_deref()) else {
        return Ok(Decision::state("invalid"));
    };
    if !valid_evidence(d) {
        return Ok(Decision::state("invalid"));
    }
    if !d.ids.is_empty() {
        let known = super::resolve(pool, &d.kind, &d.ids).await?;
        if !known.is_empty() {
            let mut candidates = Vec::new();
            let mut fetch_artist = false;
            for id in known {
                if let Some(item) = super::read(pool, id, lang).await? {
                    if d.ids.iter().all(|(k, v)| item.record.ids.get(k) == Some(v)) {
                        super::enrichment::on_read(pool, id).await;
                        return Ok(Decision::matched(id));
                    }
                    // A client may supply both its original store ID and a new
                    // MBID. Fetch the MBID independently. Only the returned
                    // provider links can establish that these IDs belong together.
                    fetch_artist = d.kind == "artist"
                        && d.ids.contains_key("musicbrainz")
                        && !item.record.ids.contains_key("musicbrainz")
                        && d.ids
                            .iter()
                            .all(|(k, v)| k == "musicbrainz" || item.record.ids.get(k) == Some(v));
                    candidates.push(Hit {
                        id: Some(id),
                        musicbrainz: None,
                        kind: d.kind.clone(),
                        title: item.record.title,
                        date: item.record.date,
                        candidate: None,
                    });
                }
            }
            let retired: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM claim c JOIN entity e ON c.entity_id=e.id
                    WHERE e.retired AND c.kind=$1 AND ($2::jsonb->>c.scheme)=c.value)",
            )
            .bind(&d.kind)
            .bind(sqlx::types::Json(&d.ids))
            .fetch_one(pool)
            .await?;
            if retired {
                return Ok(Decision::state("no_match"));
            }
            if fetch_artist
                && candidates.len() == 1
                && let Some(key) = primary("artist", &d.ids, lang)
            {
                let decision = request(pool, jobs, actor, &key, None, false).await?;
                if decision.state != "resolved" {
                    return Ok(decision);
                }
                // A concurrent publication may have won. Avoid declaring all
                // submitted evidence verified until the caller checks again.
            }
            if !candidates.is_empty() {
                return Ok(Decision {
                    candidates,
                    ..Decision::state("needs_selection")
                });
            }
        }
        if let Some(key) = primary(&d.kind, &d.ids, lang) {
            return request(pool, jobs, actor, &key, None, false).await;
        }
    }
    if let Some(imdb) = d.ids.get("imdb")
        && matches!(d.kind.as_str(), "movie" | "tv" | "person")
        && super::screen::valid_imdb(imdb, d.kind == "person")
    {
        return super::candidates::upstream(
            pool,
            jobs,
            actor,
            &d.kind,
            lang,
            super::candidates::Query {
                query: imdb.clone(),
                year: None,
                imdb: true,
            },
        )
        .await;
    }
    let Some(q) = d
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty() && q.len() <= 256)
    else {
        return Ok(Decision::state("invalid"));
    };
    let mut candidates = search(pool, q, Some(&d.kind), lang, d.year, 20, 0).await?;
    if let Some(hints) = &d.hints {
        rank(hints, pool, &mut candidates, lang).await?;
    }
    if d.upstream {
        return super::candidates::upstream(
            pool,
            jobs,
            actor,
            &d.kind,
            lang,
            super::candidates::Query {
                query: q.to_lowercase(),
                year: d.year,
                imdb: false,
            },
        )
        .await;
    }
    let state = if candidates.is_empty() {
        "no_match"
    } else {
        "needs_selection"
    };
    Ok(Decision {
        candidates,
        ..Decision::state(state)
    })
}

pub async fn ensure_section(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    id: Uuid,
    lang: &str,
    section: &str,
    retry: bool,
) -> Result<Decision> {
    let Some(item) = super::read(pool, id, lang).await? else {
        return Ok(Decision::state("not_found"));
    };
    let kind: String = sqlx::query_scalar("SELECT kind FROM entity WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let ids = &item.record.ids;
    if section == "watch"
        && !retry
        && item.record.watch.is_some()
        && super::watch::fresh(pool, id).await?
    {
        return Ok(Decision::matched(id));
    }
    let key = match section {
        scoped if kind == "anime" && scoped.contains(':') => {
            super::anime_sources::key(pool, id, ids, scoped).await?
        }
        _ => section_key(&kind, ids, lang, section),
    };
    let Some(key) = key else {
        return Ok(Decision::state("invalid"));
    };
    if let Some((_, offset)) = super::music::group_address(&key)
        && offset > 0
        && (offset
            > item
                .record
                .metrics
                .get("musicbrainz.release_groups.through")
                .copied()
                .unwrap_or(0)
            || offset
                >= item
                    .record
                    .metrics
                    .get("musicbrainz.release_groups.total")
                    .copied()
                    .unwrap_or(0))
    {
        return Ok(Decision::state("invalid"));
    }
    request(pool, jobs, actor, &key, Some(id), retry).await
}

pub(super) fn section_key(
    kind: &str,
    ids: &Claims,
    lang: &str,
    section: &str,
) -> Option<SourceKey> {
    match section {
        "detail" => primary(kind, ids, lang),
        "listenbrainz" | "lastfm_similar" | "apple_similar" | "trakt" => {
            super::suggestions::key(section, kind, ids)
        }
        "musicbrainz" if kind == "artist" => ids
            .get("musicbrainz")
            .and_then(|id| super::music::mbid(id))
            .map(|id| SourceKey::new("musicbrainz", "artist", &id, "und")),
        s if kind == "artist" && (s == "release_groups" || s.starts_with("release_groups:")) => {
            super::music::group_key(ids, s)
        }
        "artwork" if matches!(kind, "release" | "release_group" | "artist") => {
            ids.get("musicbrainz").map(|s| {
                SourceKey::new(
                    if kind == "artist" {
                        "fanart"
                    } else {
                        "coverart"
                    },
                    kind,
                    s,
                    "und",
                )
            })
        }
        "watch" => super::watch::key(kind, ids),
        "numbering" if matches!(kind, "tv" | "anime") => ids
            .get("tvdb")
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("thexem", kind, s, "und")),
        "tvmaze" if matches!(kind, "tv" | "anime") => super::tvmaze::key(kind, ids),
        "tvdb" if matches!(kind, "movie" | "tv" | "person" | "anime") => ids
            .get("tvdb")
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("tvdb", kind, s, "und")),
        "artwork" if matches!(kind, "movie" | "tv" | "anime") => ids
            .get(if kind == "movie" { "tmdb" } else { "tvdb" })
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("fanart", kind, s, "und")),
        "anime_lists" if kind == "anime" => ids
            .get("tvdb")
            .filter(|s| positive(s))
            .map(|s| SourceKey::new("anime_lists", kind, s, "und")),
        "ratings" if super::screen::omdb_type(kind).is_some() => ids
            .get("imdb")
            .filter(|s| super::screen::valid_imdb(s, false))
            .map(|v| SourceKey::new("omdb", kind, v, "und")),
        _ => super::extras::key(section, kind, ids),
    }
}
