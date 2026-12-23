//! Merged records built when they are read, from the fact tables and the `mb`
//! tables. Nothing is written. The steps are those of `project` in `store`, with
//! the targets of links looked up and never created.
//!
//! Some records have no sources of their own: the seasons of a mapped anime and
//! of TVDB's aired order are made from their series, and an episode that only
//! TVDB describes takes its translations from the series. They are composed
//! through the series.
//!
//! The number of statements does not depend on the number of records, except
//! for MusicBrainz artists and release groups, which are read one at a time
//! because their lists of releases are.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    anime::{recommendations, seasons},
    facts,
    model::*,
    relations,
    store::{self, Gathered, Observed},
    translations, tvdb,
};
use crate::{
    movies::SourceKey,
    musicbrainz::{Mirror, Relation},
};

#[derive(Debug)]
pub(crate) struct Composed {
    pub record: Record,
    pub links: Vec<Link>,
    /// Titles and descriptions in other languages, by language tag.
    pub localized: Value,
}

/// The records of up to 64 entities. With a language, one edition of each, the
/// one that a page in that language would show. Without one, all of them.
/// Retired and unknown entities, and those with nothing to say, are left out.
pub(crate) async fn compose(
    pool: &PgPool,
    conn: &mut PgConnection,
    ids: &[Uuid],
    language: Option<&str>,
) -> Result<Vec<Composed>> {
    let wanted: BTreeSet<Uuid> = ids.iter().copied().collect();
    // As in `rebuild_locked`, a season without a record of its own is written
    // from its series. One statement finds the series and the claims of all.
    let rows: Vec<(
        Option<Uuid>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<Uuid>,
    )> = sqlx::query_as(
        "WITH parent(child,root) AS (
           SELECT c.entity_id,a.entity_id FROM claim c
             JOIN claim a ON a.kind=CASE c.kind WHEN 'anime_season' THEN 'anime' ELSE 'tv' END
                AND a.scheme='tvdb' AND a.value=split_part(c.value,'/',1)
             JOIN entity e ON e.id=a.entity_id AND NOT e.retired AND e.redirect IS NULL
           WHERE c.entity_id=ANY($1) AND c.kind IN ('season','anime_season')
             AND c.scheme='tvdb_order'
           UNION ALL
           SELECT c.entity_id,a.entity_id FROM claim c
             JOIN claim a ON a.kind='anime' AND a.scheme='tmdb'
                AND a.value=split_part(c.value,'/',1)
             JOIN entity e ON e.id=a.entity_id AND NOT e.retired
           WHERE c.entity_id=ANY($1) AND c.kind='anime_season' AND c.scheme='thexem_order'
         ), asked(id,child) AS (
           SELECT root,child FROM parent
           UNION ALL
           SELECT i,NULL::uuid FROM unnest($1::uuid[]) i
           WHERE NOT EXISTS (SELECT FROM parent WHERE child=i)
         )
         SELECT e.id,e.kind,c.scheme,c.value,a.child FROM asked a
           LEFT JOIN entity e ON e.id=a.id AND NOT e.retired
           LEFT JOIN claim c ON c.entity_id=e.id",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    let derived: BTreeSet<Uuid> = rows.iter().filter_map(|r| r.4).collect();
    let entities = entities(
        rows.into_iter()
            .filter_map(|(id, kind, scheme, value, _)| Some((id?, kind?, scheme, value))),
    );
    let mut drafts = drafts(pool, conn, entities).await?;

    // The provider's first season, whose episodes a mapped season reuses.
    let mapped: Vec<String> = drafts
        .iter()
        .filter(|d| matches!(&d.record.detail, Detail::Anime(s) if !s.season_order.is_empty()))
        .filter_map(|d| Some(format!("{}/1", d.record.ids.get("tmdb")?)))
        .collect();
    let mut natives = Vec::new();
    let mut native_of = BTreeMap::<String, Uuid>::new();
    if !mapped.is_empty() {
        let found: Vec<(String, Uuid)> = sqlx::query_as(
            "SELECT c.value,c.entity_id FROM claim c JOIN entity e ON c.entity_id=e.id
               AND NOT e.retired
             WHERE c.kind='anime_season' AND c.scheme='tmdb_order' AND c.value=ANY($1)",
        )
        .bind(&mapped)
        .fetch_all(&mut *conn)
        .await?;
        native_of = found.into_iter().collect();
        let ids: Vec<Uuid> = native_of.values().copied().collect();
        let entities = claimed(conn, &ids).await?;
        natives = self::drafts(pool, conn, entities).await?;
    }

    let plans: Vec<Option<tvdb::Plan>> = drafts
        .iter()
        .map(|d| tvdb::plan(&d.record, &d.links))
        .collect();
    let targets: BTreeSet<Reference> = drafts
        .iter()
        .chain(&natives)
        .flat_map(|d| &d.links)
        .chain(plans.iter().flatten().flat_map(|p| &p.additions))
        .filter_map(|l| l.target.clone())
        .collect();
    let found = relations::find(conn, &targets).await?;
    for native in &mut natives {
        relations::assign(&mut native.links, &found);
        finish(native);
    }

    let mut built = Vec::new();
    for (mut draft, plan) in drafts.drain(..).zip(plans) {
        relations::assign(&mut draft.links, &found);
        let mut children = match draft.record.ids.get("tmdb") {
            Some(tmdb) if !mapped.is_empty() => {
                let native = native_of.get(&format!("{tmdb}/1")).and_then(|id| {
                    select(
                        natives.iter().filter(|n| n.record.id == *id),
                        &draft.record.language,
                        |n| &n.record.language,
                    )
                });
                let native = native.map(|n| n.links.clone()).unwrap_or_default();
                seasons::records(&mut draft.record, &draft.links, native)
            }
            _ => Vec::new(),
        };
        if let Some(mut plan) = plan {
            relations::assign(&mut plan.additions, &found);
            children.extend(tvdb::seasons(&mut draft.record, &mut draft.links, plan));
        }
        for (mut record, mut links) in children {
            if wanted.contains(&record.id) {
                relations::assign(&mut links, &found);
                store::count(&mut record, &links);
                // A record made from its series has no sources of its own.
                built.push(Composed {
                    record,
                    links,
                    localized: json!({}),
                });
            }
        }
        finish(&mut draft);
        if wanted.contains(&draft.record.id) {
            built.push(draft);
        }
    }
    // Episodes that only TVDB describes have no source of their own either.
    let unbuilt: Vec<Uuid> = wanted
        .iter()
        .copied()
        .filter(|id| !derived.contains(id) && !built.iter().any(|c| c.record.id == *id))
        .collect();
    for mut episode in tvdb::described(pool, conn, &unbuilt).await? {
        store::count(&mut episode.record, &episode.links);
        built.push(Composed {
            record: episode.record,
            links: episode.links,
            localized: json!({}),
        });
    }
    translate(conn, ids, &mut built).await?;

    let Some(language) = language else {
        return Ok(built);
    };
    let mut editions = BTreeMap::<Uuid, Vec<Composed>>::new();
    for item in built {
        editions.entry(item.record.id).or_default().push(item);
    }
    Ok(editions
        .into_values()
        .filter_map(|mut items| {
            let tag = select(items.iter(), language, |i| &i.record.language)?
                .record
                .language
                .clone();
            let at = items.iter().position(|i| i.record.language == tag)?;
            Some(items.swap_remove(at))
        })
        .collect())
}

/// The edition that `archive::catalog::edition` would pick.
fn select<'a, T>(
    items: impl Iterator<Item = &'a T>,
    language: &str,
    tag: impl Fn(&T) -> &String,
) -> Option<&'a T> {
    items.min_by_key(|item| {
        let found = tag(item);
        (
            found != language,
            found != "und",
            found != "en-US",
            found.clone(),
        )
    })
}

/// The steps that need the targets to be named.
fn finish(draft: &mut Composed) {
    super::anime::publish_absolute(&draft.record, &mut draft.links);
    store::dedupe_credits(&mut draft.links);
    store::count(&mut draft.record, &draft.links);
}

type Entities = BTreeMap<Uuid, (String, Claims)>;

/// Kind and claims of each entity, from one row for each claim.
fn entities(
    rows: impl Iterator<Item = (Uuid, String, Option<String>, Option<String>)>,
) -> Entities {
    let mut entities = Entities::new();
    for (id, kind, scheme, value) in rows {
        let entry = entities.entry(id).or_insert_with(|| (kind, Claims::new()));
        if let Some((scheme, value)) = scheme.zip(value) {
            entry.1.insert(scheme, value);
        }
    }
    entities
}

/// The entities among `ids` that are not retired.
async fn claimed(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Entities> {
    let rows: Vec<(Uuid, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT e.id,e.kind,c.scheme,c.value FROM entity e
         LEFT JOIN claim c ON c.entity_id=e.id
         WHERE e.id=ANY($1) AND NOT e.retired",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(entities(rows.into_iter()))
}

/// What every source says about these records, those of `mb` included, in the
/// order that `store::gather` takes. Retired entities are left out.
pub(super) async fn observed(
    pool: &PgPool,
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<(Entities, BTreeMap<Uuid, Vec<Observed>>)> {
    let entities = claimed(conn, ids).await?;
    let observed = sources(pool, conn, &entities).await?;
    Ok((entities, observed))
}

async fn sources(
    pool: &PgPool,
    conn: &mut PgConnection,
    entities: &Entities,
) -> Result<BTreeMap<Uuid, Vec<Observed>>> {
    let ids: Vec<Uuid> = entities.keys().copied().collect();
    let (saved, mirrored) =
        tokio::try_join!(facts::load_sources(conn, &ids), mirrored(pool, entities))?;
    let mut observed = BTreeMap::<Uuid, Vec<Observed>>::new();
    for (entity, _, checked, input) in saved {
        observed.entry(entity).or_default().push(Observed {
            provider: input.provider,
            language: input.language,
            external: input.external,
            checked,
            facts: input.facts,
        });
    }
    for (entity, facts) in mirrored {
        let external = facts.ids.get("musicbrainz").cloned().unwrap_or_default();
        observed.entry(entity).or_default().push(Observed {
            provider: "musicbrainz".into(),
            language: "und".into(),
            external,
            checked: None,
            facts,
        });
    }
    for rows in observed.values_mut() {
        rows.sort_by(|a, b| {
            (&a.provider, &a.language, &a.external).cmp(&(&b.provider, &b.language, &b.external))
        });
    }
    Ok(observed)
}

/// Every edition of these records from their own sources, with no target named.
async fn drafts(
    pool: &PgPool,
    conn: &mut PgConnection,
    entities: Entities,
) -> Result<Vec<Composed>> {
    if entities.is_empty() {
        return Ok(Vec::new());
    }
    let observed = sources(pool, conn, &entities).await?;

    // Former MusicBrainz IDs that a saved answer was asked for under.
    let music: Vec<Uuid> = entities
        .iter()
        .filter(|(_, (kind, _))| super::music::endpoint(kind).is_some())
        .map(|(id, _)| *id)
        .collect();
    let former: Vec<(Uuid, String)> = if music.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "SELECT entity_id,external FROM source_record
             WHERE entity_id=ANY($1) AND provider='musicbrainz' AND revision>0",
        )
        .bind(&music)
        .fetch_all(&mut *conn)
        .await?
    };

    let mut drafts = Vec::new();
    for (id, rows) in observed {
        let Some((_, claims)) = entities.get(&id) else {
            continue;
        };
        let offers = offers(&rows)?;
        let Gathered {
            sources,
            languages,
            watch,
            ..
        } = store::gather(rows, claims);
        for language in languages {
            let Some((mut record, links)) =
                store::merged(id, claims.clone(), &language, &sources, watch.as_ref())
            else {
                continue;
            };
            if let Some(current) = claims.get("musicbrainz")
                && matches!(
                    record.detail,
                    Detail::Artist(_)
                        | Detail::ReleaseGroup(_)
                        | Detail::Release(_)
                        | Detail::Recording(_)
                )
            {
                for (_, external) in former.iter().filter(|(e, x)| *e == id && x != current) {
                    if super::music::mbid(external).is_some() {
                        record.evidence.insert(
                            format!("ids.musicbrainz.{external}"),
                            Evidence {
                                source: "musicbrainz".into(),
                                language: None,
                                rule: "permanent_redirect".into(),
                            },
                        );
                    }
                }
            }
            let localized = localized(&offers, &language);
            drafts.push(Composed {
                record,
                links,
                localized,
            });
        }
    }

    let anime = |d: &Composed| matches!(d.record.detail, Detail::Anime(_));
    let mappings = recommendations::load(
        conn,
        drafts.iter().filter(|d| anime(d)).flat_map(|d| &d.links),
    )
    .await?;
    for draft in drafts.iter_mut().filter(|d| anime(d)) {
        recommendations::fold(
            &mut draft.links,
            &mappings,
            draft.record.ids.get("tmdb").map(String::as_str),
        );
    }
    Ok(drafts)
}

/// What `mb` says about the music records, converted as a publication does.
/// Releases, recordings and works are read together. Artists and release groups
/// come with the list of their releases, which is read one at a time.
async fn mirrored(pool: &PgPool, entities: &Entities) -> Result<Vec<(Uuid, Facts)>> {
    let mut wanted = BTreeMap::<&str, Vec<(Uuid, Uuid, SourceKey)>>::new();
    for (id, (kind, claims)) in entities {
        let Some((endpoint, _)) = super::music::endpoint(kind) else {
            continue;
        };
        let Some(mbid) = claims.get("musicbrainz") else {
            continue;
        };
        if let Ok(parsed) = Uuid::parse_str(mbid) {
            let key = SourceKey::new("musicbrainz", kind, mbid, "und");
            wanted.entry(endpoint).or_default().push((*id, parsed, key));
        }
    }
    let mut found = Vec::new();
    if wanted.is_empty() {
        return Ok(found);
    }
    let Some(mirror) = Mirror::published(pool).await? else {
        return Ok(found);
    };
    for (endpoint, wanted) in wanted {
        if !mirror.has(endpoint) {
            continue;
        }
        // An artist lists its release groups, a group its releases.
        let (relation, field, limit) = match endpoint {
            "artist" => (
                Some(Relation::Groups),
                "release-groups",
                super::music::MAX_GROUPS,
            ),
            "release-group" => (
                Some(Relation::Releases),
                "releases",
                super::music::PAGE_SIZE as u64,
            ),
            _ => (None, "", 0),
        };
        let listed = match relation {
            Some(Relation::Groups) => mirror.has("release-group"),
            Some(Relation::Releases) => mirror.has("release"),
            None => false,
        };
        for chunk in wanted.chunks(64) {
            let mbids: Vec<Uuid> = chunk.iter().map(|w| w.1).collect();
            let owners: Vec<Uuid> = mbids
                .iter()
                .copied()
                .filter(|id| *id != super::music::VARIOUS_ARTISTS)
                .collect();
            let (mut documents, mut lists) =
                tokio::try_join!(mirror.documents(endpoint, &mbids), async {
                    match relation.filter(|_| listed) {
                        Some(relation) => mirror.lists(&owners, relation, limit as i64).await,
                        None => Ok(Default::default()),
                    }
                })?;
            for (id, mbid, key) in chunk {
                let Some(mut doc) = documents.remove(mbid) else {
                    continue;
                };
                let mut total = 0;
                if let Some(rows) = lists.remove(mbid) {
                    total = rows.first().map_or(0, |row| row.0 as u64);
                    doc[field] = Value::Array(rows.into_iter().map(|(_, value)| value).collect());
                }
                let Some(mut facts) = super::music::normalize(key, &doc) else {
                    continue;
                };
                if endpoint == "artist" && total > 0 {
                    facts
                        .metrics
                        .insert("musicbrainz.release_groups.total".into(), total);
                    facts.metrics.insert(
                        "musicbrainz.release_groups.through".into(),
                        total.min(super::music::MAX_GROUPS),
                    );
                }
                found.push((*id, facts));
            }
        }
    }
    found.retain(|(_, facts)| facts.links.len() <= 10_000);
    Ok(found)
}

/// One title or description that a source gives in one language.
struct Offer {
    tag: String,
    name: &'static str,
    priority: u8,
    provider: String,
    language: String,
    external: String,
    value: String,
}

/// The titles of Wikidata, which only fill what no other source has.
struct Offers {
    offers: Vec<Offer>,
    labels: Vec<(String, String)>,
}

/// Whether `key` looks like a language tag: `da`, `zh-TW`, `zh_Hant_HK`.
fn tagged(key: &str) -> bool {
    let mut parts = key.split(['-', '_']);
    let letters = |part: &str, most: usize| {
        (2..=most).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphabetic())
    };
    parts.next().is_some_and(|first| letters(first, 3))
        && parts.clone().count() <= 2
        && parts.all(|part| letters(part, 4))
}

/// What `evidence::translations` reads from the saved documents.
fn offers(rows: &[Observed]) -> Result<Offers> {
    let mut found = Offers {
        offers: Vec::new(),
        labels: Vec::new(),
    };
    for row in rows {
        let facts = &row.facts;
        if row.provider == "wikidata" {
            found.labels.extend(facts.titles.clone());
            continue;
        }
        let read = matches!(
            row.provider.as_str(),
            "tmdb" | "tvdb" | "lastfm" | "discogs" | "tvmaze"
        ) || row.provider == "musicbrainz" && !row.external.contains('/');
        if !read {
            continue;
        }
        let original_language = match &facts.detail {
            Some(detail) => serde_json::to_value(detail)?["data"]["original_language"]
                .as_str()
                .map(str::to_owned),
            None => None,
        };
        let own = facts.title.as_ref().map(|t| (row.language.as_str(), t));
        let original = facts
            .original_title
            .as_ref()
            .map(|t| (original_language.as_deref().unwrap_or("und"), t));
        let all = facts
            .titles
            .iter()
            .map(|(k, v)| (k.as_str(), v, "title", 1))
            .chain(
                facts
                    .descriptions
                    .iter()
                    .map(|(k, v)| (k.as_str(), v, "overview", 1)),
            )
            .chain(own.map(|(k, v)| (k, v, "title", 0)))
            .chain(original.map(|(k, v)| (k, v, "title", 2)));
        for (key, value, name, priority) in all {
            if key == "und" || !tagged(key) || value.trim().is_empty() {
                continue;
            }
            found.offers.push(Offer {
                tag: key.replace('_', "-"),
                name,
                priority,
                provider: row.provider.clone(),
                language: row.language.clone(),
                external: row.external.clone(),
                value: value.clone(),
            });
        }
    }
    Ok(found)
}

/// What `localized` holds for an edition of a record with these sources.
pub(super) fn variants(rows: &[Observed], edition: &str) -> Result<Value> {
    Ok(localized(&offers(rows)?, edition))
}

/// The variants of an edition, with the precedence of `translations.sql`.
fn localized(found: &Offers, edition: &str) -> Value {
    let rank = |o: &Offer| {
        (
            o.language != edition,
            o.priority,
            !matches!(o.provider.as_str(), "tmdb" | "musicbrainz"),
        )
    };
    let mut chosen = BTreeMap::<(&str, &str), &Offer>::new();
    for offer in &found.offers {
        let held = chosen.entry((&offer.tag, offer.name)).or_insert(offer);
        let order = |o: &Offer| {
            (
                rank(o),
                o.provider.clone(),
                o.language.clone(),
                o.external.clone(),
                o.value.clone(),
            )
        };
        if order(offer) < order(held) {
            *held = offer;
        }
    }
    let mut variants = Map::new();
    for ((tag, name), offer) in chosen {
        let fields = variants.entry(tag).or_insert_with(|| json!({}));
        fields[name] = json!({"value": offer.value, "source": offer.provider});
    }
    let base = Value::Object(variants);
    let mut texts = base.clone();
    for (tag, title) in &found.labels {
        if crate::archive::catalog::localized_text(&base, tag, "title").is_some() {
            continue;
        }
        let mut fields = base.get(tag).cloned().unwrap_or_else(|| json!({}));
        fields["title"] = json!({"source": "wikidata", "value": title});
        texts[tag.as_str()] = fields;
    }
    texts
}

/// Give each episode that only TVDB describes a variant in each language that
/// its series has a name for, as `translations::apply` does.
async fn translate(conn: &mut PgConnection, ids: &[Uuid], built: &mut Vec<Composed>) -> Result<()> {
    let episodes: Vec<Uuid> = built
        .iter()
        .filter(|c| {
            c.record.language == "und"
                && matches!(
                    c.record.detail,
                    Detail::Episode(_) | Detail::AnimeEpisode(_)
                )
        })
        .map(|c| c.record.id)
        .filter(|id| ids.contains(id))
        .collect();
    if episodes.is_empty() {
        return Ok(());
    }
    let rows: Vec<(Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT c.entity_id,s.language,coalesce(t.name,r.name,''),
             CASE WHEN t.overview IS NULL THEN r.overview ELSE nullif(t.overview,'') END
         FROM claim c
         JOIN dependency d ON d.target=c.entity_id
         JOIN source_record s ON s.entity_id=d.source AND s.provider='tvdb'
             AND strpos(s.external,$2)>0
         JOIN translation t ON t.source=s.source_key
         JOIN reference r ON r.id=t.episode AND r.value=c.value
         WHERE c.entity_id=ANY($1) AND c.kind IN ('episode','anime_episode') AND c.scheme='tvdb'
             AND NOT EXISTS (SELECT FROM source_record own WHERE own.entity_id=c.entity_id)
         ORDER BY c.entity_id,s.language,s.external,t.ordinal",
    )
    .bind(&episodes)
    .bind(translations::PART)
    .fetch_all(conn)
    .await?;
    let mut names = BTreeMap::new();
    for (id, language, title, overview) in rows {
        if !title.is_empty() {
            names.insert((id, language), (title, overview));
        }
    }
    let mut variants = Vec::new();
    for ((id, language), (title, overview)) in names {
        let Some(original) = built
            .iter()
            .find(|c| c.record.id == id && c.record.language == "und")
        else {
            continue;
        };
        let link = Link {
            title,
            overview,
            ..Default::default()
        };
        let mut record = translations::variant(original.record.clone(), &language, &link);
        store::count(&mut record, &[]);
        variants.push(Composed {
            record,
            links: Vec::new(),
            localized: original.localized.clone(),
        });
    }
    // A variant replaces an edition in the same language.
    built.retain(|c| {
        !variants
            .iter()
            .any(|v| v.record.id == c.record.id && v.record.language == c.record.language)
    });
    built.extend(variants);
    Ok(())
}
