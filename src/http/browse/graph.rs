//! Connections around an artist: members, relationships, shared credits and
//! the similar artists that music services suggest, each with its evidence.
//! Music only for now. Later, sound similarity from Heya servers joins as
//! another kind of evidence.
//!
//! Each view reads direct links and saved reverse credits. The catalogue also
//! reads artist relationships from the published MusicBrainz mirror.
pub(in crate::http) mod members;
mod mirror;
pub(in crate::http) mod videos;

use super::*;
use crate::catalog::{
    model::{Link, Reference},
    music,
};
use axum::Json;
use axum::{
    extract::OriginalUri,
    response::{IntoResponse, Redirect},
};
use serde::Serialize;
use sqlx::AssertSqlSafe;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// How many neighbours of each kind of evidence a view returns.
const SHOWN: usize = 15;
/// Records read back through reverse links, at most.
const REVERSE: i64 = 400;

#[derive(Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionGraph")]
pub(in crate::http) struct Graph {
    center: Node,
    /// The kinds of evidence in this view, in legend order.
    classes: Vec<Class>,
    nodes: Vec<Node>,
}

#[derive(Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionClass")]
struct Class {
    key: String,
    name: String,
    note: String,
    /// How many neighbours of this kind exist, before the cut to SHOWN.
    total: usize,
}

#[derive(Serialize, Clone, serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionNode")]
struct Node {
    /// The Heya ID, or the provider reference for an unresolved link.
    key: String,
    id: Option<Uuid>,
    kind: String,
    title: String,
    image: Option<String>,
    class: String,
    summary: String,
    /// Whether the record has its own saved details.
    saved: bool,
    /// Another node in this view has the same name and a different ID.
    ambiguous: bool,
    providers: Vec<String>,
    evidence: Vec<Evidence>,
    #[serde(skip)]
    rank: f64,
}

#[derive(Serialize, Clone, serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionEvidence")]
struct Evidence {
    title: String,
    href: Option<String>,
    lines: Vec<String>,
}

impl Node {
    fn new(key: String, id: Option<Uuid>, kind: &str, title: &str, class: &'static str) -> Self {
        Node {
            key,
            id,
            kind: kind.to_owned(),
            title: title.to_owned(),
            image: None,
            class: class.to_string(),
            summary: String::new(),
            saved: false,
            ambiguous: false,
            providers: Vec::new(),
            evidence: Vec::new(),
            rank: 0.0,
        }
    }
}

/// A link's identity: its Heya ID, or its provider reference when unresolved.
fn key(link: &Link) -> Option<String> {
    if let Some(id) = link.entity_id {
        return Some(id.to_string());
    }
    let target = link.target.as_ref()?;
    Some(format!(
        "{}:{}:{}",
        target.scheme, target.kind, target.value
    ))
}

fn href(id: Uuid) -> String {
    format!("/catalog/{id}")
}

struct Saved {
    kind: String,
    title: String,
    art: Vec<Image>,
    links: Vec<Link>,
    mbid: Option<Uuid>,
}

/// An artist with the relationships and suggestions that are saved for them,
/// without the releases.
async fn saved(pool: &PgPool, id: Uuid) -> Result<Option<Saved>, ApiError> {
    let artist: Option<(i32, String, bool)> = sqlx::query_as(
        "SELECT i.id,i.title,
           EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
         FROM items i WHERE i.uuid=$1 AND i.kind='artist'",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let Some((item, title, mirrored)) = artist else {
        return Ok(None);
    };
    type Row = (
        String,
        String,
        Option<i32>,
        Uuid,
        String,
        Option<String>,
        Option<String>,
    );
    let rows = sqlx::query_as::<_, Row>(
        "SELECT r.type,r.provider,r.position,o.uuid,o.title,a.url,a.thumbnail_url
         FROM relations r JOIN items o ON o.id=r.other_id AND o.kind='artist'
         LEFT JOIN artwork a ON a.id=o.image_id
         WHERE r.item_id=$1 AND r.type IN ('similar','member','artist')
         ORDER BY r.type,r.provider,r.position,o.id LIMIT 500",
    )
    .bind(item)
    .fetch_all(pool);
    let (rows, art) =
        tokio::try_join!(rows, data::images(pool, id)).map_err(ApiError::unavailable)?;
    let links = rows
        .into_iter()
        .map(
            |(relation, provider, position, uuid, name, image, image_thumbnail)| Link {
                relation,
                title: name,
                entity_id: Some(uuid),
                source: Some(provider),
                position,
                image,
                image_thumbnail,
                ..Default::default()
            },
        )
        .collect();
    Ok(Some(Saved {
        kind: "artist".into(),
        title,
        art,
        links,
        mbid: mirrored.then_some(id),
    }))
}

/// A record that links back to the centre, such as a release crediting it.
struct Back {
    id: Uuid,
    kind: String,
    title: String,
    links: Vec<Link>,
}

/// $1 the artist, $2 how many records at most.
const SHARED: &str = "
WITH me AS (SELECT id FROM items WHERE uuid=$1),
  mine AS (
    SELECT DISTINCT n.artist_credit_id AS id FROM me
    JOIN artist_credit_names n ON n.artist_id=me.id
    WHERE EXISTS(SELECT FROM artist_credit_names o
      WHERE o.artist_credit_id=n.artist_credit_id AND o.artist_id<>me.id)
    LIMIT $2),
  shared AS (
    (SELECT a.item_id,a.artist_credit_id FROM mine JOIN albums a ON a.artist_credit_id=mine.id
      LIMIT $2)
    UNION ALL (SELECT r.item_id,r.artist_credit_id FROM mine
      JOIN releases r ON r.artist_credit_id=mine.id LIMIT $2)
    UNION ALL (SELECT s.item_id,s.artist_credit_id FROM mine
      JOIN songs s ON s.artist_credit_id=mine.id LIMIT $2)
    LIMIT $2)
SELECT i.uuid,
  CASE i.kind::text WHEN 'album' THEN 'release_group' WHEN 'song' THEN 'recording'
    ELSE i.kind::text END,
  i.title,array_agg(a.uuid ORDER BY n.position),array_agg(n.name ORDER BY n.position)
FROM shared s JOIN items i ON i.id=s.item_id
JOIN artist_credit_names n ON n.artist_credit_id=s.artist_credit_id
JOIN items a ON a.id=n.artist_id
GROUP BY i.id ORDER BY i.id";

/// Records that credit `id` together with someone else.
async fn linking(pool: &PgPool, id: Uuid) -> Result<Vec<Back>, ApiError> {
    let rows: Vec<(Uuid, String, String, Vec<Uuid>, Vec<String>)> = sqlx::query_as(SHARED)
        .bind(id)
        .bind(REVERSE)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, title, artists, names)| Back {
            id,
            kind,
            title,
            links: artists
                .into_iter()
                .zip(names)
                .map(|(artist, name)| Link {
                    relation: "artist_credit".into(),
                    title: name,
                    entity_id: Some(artist),
                    target: Some(Reference {
                        kind: "artist".into(),
                        scheme: "musicbrainz".into(),
                        value: artist.to_string(),
                    }),
                    ..Default::default()
                })
                .collect(),
        })
        .collect())
}

/// Keep the best ranked of each class, and record how many there were.
fn cut(nodes: Vec<Node>, classes: &mut [Class]) -> Vec<Node> {
    let mut by: BTreeMap<String, Vec<Node>> = BTreeMap::new();
    for node in nodes {
        by.entry(node.class.clone()).or_default().push(node);
    }
    let mut out = Vec::new();
    for class in classes.iter_mut() {
        let mut list = by.remove(&class.key).unwrap_or_default();
        list.sort_by(|a, b| {
            a.rank
                .total_cmp(&b.rank)
                .then_with(|| a.title.cmp(&b.title))
        });
        class.total = list.len();
        out.extend(list.into_iter().take(SHOWN));
    }
    out
}

fn provider_name(provider: &str) -> String {
    ui::provider(provider).to_owned()
}

/// An artist: members and MusicBrainz relationships, artists sharing release
/// credits, and the similar artists that music services suggest.
fn artist_view(
    center: &Saved,
    center_id: Uuid,
    credited: &[Back],
    browser: bool,
) -> (Vec<Node>, Vec<Class>) {
    let mut grouped: BTreeMap<(&'static str, String), Node> = BTreeMap::new();
    let mut ranks: BTreeMap<String, usize> = BTreeMap::new();
    for link in &center.links {
        let Some(k) = key(link) else { continue };
        let mbid = mirror::target_id(link);
        if link.entity_id == Some(center_id) || center.mbid.is_some() && mbid == center.mbid {
            continue;
        }
        let role = link.role.clone().unwrap_or_default();
        let class = match link.relation.as_str() {
            "member" => "membership",
            "artist" if matches!(role.as_str(), "member of band" | "member") => "membership",
            "artist" => "related",
            "similar" => "similar",
            _ => continue,
        };
        let provider = link.source.clone().unwrap_or_default();
        let node = grouped.entry((class, k.clone())).or_insert_with(|| {
            let mut n = Node::new(k, link.entity_id, "artist", &link.title, class);
            n.rank = 1000.0;
            n
        });
        if node.image.is_none() {
            node.image = sections::link_image(link);
        }
        if !provider.is_empty() && !node.providers.contains(&provider) {
            node.providers.push(provider.clone());
        }
        match class {
            "similar" => {
                // Each service ranks its own suggestions. Agreement only counts
                // when both point at the same Heya ID.
                let rank = ranks.entry(provider.clone()).or_default();
                *rank += 1;
                let rank = link
                    .position
                    .filter(|n| *n > 0)
                    .map(|n| n as usize)
                    .unwrap_or(*rank);
                node.rank = node.rank.min(rank as f64) - 0.5;
                node.evidence.push(Evidence {
                    title: provider_name(&provider),
                    href: None,
                    lines: vec![format!(
                        "Number {rank} among its similar artists for {}",
                        center.title
                    )],
                });
            }
            _ => {
                let mut lines = Vec::new();
                if !role.is_empty() {
                    lines.push(role.clone());
                }
                if let Some(date) = &link.date {
                    lines.push(format!("Since {date}"));
                }
                node.rank = node.rank.min(if class == "membership" { 1.0 } else { 2.0 });
                let target = mbid.filter(|_| browser).map(href);
                let title = if target.is_some() {
                    "MusicBrainz artist profile".into()
                } else {
                    provider_name(&provider)
                };
                node.evidence.push(Evidence {
                    title,
                    href: target,
                    lines,
                });
            }
        }
    }
    // Artists credited alongside this one on the same releases.
    for record in credited {
        let artists: Vec<&Link> = record
            .links
            .iter()
            .filter(|l| l.relation == "artist_credit")
            .collect();
        if !artists.iter().any(|l| l.entity_id == Some(center_id)) {
            continue;
        }
        for link in artists.iter().filter(|l| l.entity_id != Some(center_id)) {
            let Some(k) = key(link) else { continue };
            let node = grouped
                .entry(("collaborator", k.clone()))
                .or_insert_with(|| {
                    let mut n = Node::new(k, link.entity_id, "artist", &link.title, "collaborator");
                    n.rank = 0.0;
                    n
                });
            if !node.evidence.iter().any(|e| e.title == record.title) {
                node.rank -= 1.0;
                node.evidence.push(Evidence {
                    title: record.title.clone(),
                    href: Some(href(record.id)),
                    lines: vec![label(&record.kind).to_owned()],
                });
            }
        }
    }
    let mut nodes: Vec<Node> = grouped.into_values().collect();
    for node in &mut nodes {
        node.summary = match node.class.as_str() {
            "similar" => node
                .providers
                .iter()
                .map(|p| provider_name(p))
                .collect::<Vec<_>>()
                .join(" · "),
            "collaborator" => {
                let n = node.evidence.len();
                format!("{n} shared release{}", if n == 1 { "" } else { "s" })
            }
            _ => node
                .evidence
                .iter()
                .flat_map(|e| e.lines.first())
                .next()
                .cloned()
                .unwrap_or_default(),
        };
    }
    let classes = vec![
        Class {
            key: "membership".into(),
            name: "Members".into(),
            note: "Band membership".into(),
            total: 0,
        },
        Class {
            key: "collaborator".into(),
            name: "Shared credits".into(),
            note: "Credited together on releases".into(),
            total: 0,
        },
        Class {
            key: "related".into(),
            name: "Relationships".into(),
            note: "Other MusicBrainz relationships".into(),
            total: 0,
        },
        Class {
            key: "similar".into(),
            name: "Similar artists".into(),
            note: "Suggested by music services, not a credit".into(),
            total: 0,
        },
    ];
    (nodes, classes)
}

/// Builds the view centred on one record, or None for a kind without one.
pub(in crate::http) async fn build(pool: &PgPool, id: Uuid) -> Result<Option<Graph>, ApiError> {
    let (center, credited) = tokio::try_join!(artist_center(pool, id), linking(pool, id))?;
    let Some(center) = center else {
        return Ok(None);
    };
    assemble(pool, center, credited, id, false).await.map(Some)
}

async fn artist_center(pool: &PgPool, id: Uuid) -> Result<Option<Saved>, ApiError> {
    let Some(mut center) = saved(pool, id).await?.filter(|c| c.kind == "artist") else {
        return Ok(None);
    };
    mirror::relationships(pool, &mut center).await?;
    Ok(Some(center))
}

async fn assemble(
    pool: &PgPool,
    center: Saved,
    credited: Vec<Back>,
    heya_id: Uuid,
    browser: bool,
) -> Result<Graph, ApiError> {
    let (nodes, mut classes) = artist_view(&center, heya_id, &credited, browser);
    let (title, image) = (center.title.clone(), cover(&center.art));
    let mut nodes = cut(nodes, &mut classes);
    classes.retain(|c| c.total > 0);
    // Which neighbours have saved details of their own.
    let ids: Vec<Uuid> = nodes.iter().filter_map(|n| n.id).collect();
    let saved: BTreeSet<Uuid> = if ids.is_empty() {
        BTreeSet::new()
    } else {
        sqlx::query_scalar(concat!(
            "SELECT i.uuid FROM items i WHERE i.uuid=ANY($1) AND (
                   EXISTS(SELECT FROM musicbrainz_records r WHERE r.item_id=i.id)
                   OR EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND ",
            crate::sources::has_answer!("s"),
            "))"
        ))
        .bind(&ids)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?
        .into_iter()
        .collect()
    };
    // The same name under different IDs stays apart, and says so.
    let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for node in &nodes {
        names
            .entry(node.title.to_lowercase())
            .or_default()
            .insert(node.key.clone());
    }
    for node in &mut nodes {
        node.saved |= node.id.is_some_and(|i| saved.contains(&i));
        node.ambiguous = names[&node.title.to_lowercase()].len() > 1;
    }
    let mut center_node = Node::new(
        heya_id.to_string(),
        Some(heya_id),
        &center.kind,
        &title,
        "center",
    );
    center_node.image = image;
    center_node.saved = true;
    center_node.summary = label(&center.kind).to_owned();
    Ok(Graph {
        center: center_node,
        classes,
        nodes,
    })
}

async fn browser(pool: &PgPool, id: Uuid) -> Result<Option<(Uuid, Graph)>, ApiError> {
    let heya_id = catalog::access::open_id(pool, id)
        .await
        .map_err(ApiError::unavailable)?;
    let (center, credited) =
        tokio::try_join!(artist_center(pool, heya_id), linking(pool, heya_id))?;
    let Some(center) = center else {
        return Ok(None);
    };
    let canonical = center.mbid.unwrap_or(id);
    let graph = assemble(pool, center, credited, heya_id, true).await?;
    Ok(Some((canonical, graph)))
}

pub(super) async fn data(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Graph>, ApiError> {
    browser(&pool, id)
        .await?
        .map(|(_, graph)| Json(graph))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))
}

/// Kinds that have a connections view: artists, for now.
pub(super) fn has(kind: &str) -> bool {
    kind == "artist"
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub(super) struct Focus {
    /// Open with only this kind of evidence shown, such as similar.
    only: String,
}

pub(super) async fn page(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    OriginalUri(uri): OriginalUri,
    Query(focus): Query<Focus>,
) -> Result<Response, ApiError> {
    let Some((canonical, graph)) = browser(&pool, id).await? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    };
    if id != canonical {
        let mut path = format!("/catalog/{canonical}/graph");
        if let Some(query) = uri.query() {
            path.push('?');
            path.push_str(query);
        }
        return Ok(Redirect::temporary(&path).into_response());
    }
    let title = graph.center.title.clone();
    let kind = graph.center.kind.clone();
    // The first view travels with the page; later ones are fetched.
    let data = serde_json::to_string(&graph)
        .map_err(ApiError::unavailable)?
        .replace("</", "<\\/");
    let key = group(&kind);
    let glyph = GROUPS.iter().find(|g| g.0 == key).map_or("grid", |g| g.2);
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{0}Catalogue</a>{1}<a href="/catalog?group={key}">{2}{3}</a>{1}<a href="/catalog/{id}">{4}</a>{1}<span aria-current="page">Connections</span></nav>"#,
        icon("catalog"),
        icon("right"),
        icon(glyph),
        group_name(key),
        esc(&title)
    );
    let only = graph
        .classes
        .iter()
        .find(|c| c.key == focus.only)
        .map(|c| format!(r#" data-only="{}""#, c.key))
        .unwrap_or_default();
    write!(
        out,
        r#"<div class="title-row graph-title"><div><p class="eyebrow">Connections</p><h1>{}</h1></div></div><section class="graph" data-graph="/catalog/{id}/graph.json"{only} aria-label="Connections of {0}"><script type="application/json" class="graph-data">{data}</script><noscript><p class="empty">The connections map needs JavaScript.</p></noscript></section>"#,
        esc(&title)
    )
    .unwrap();
    let pages = format!(
        r#"<nav class="dock-tabs" aria-label="Record pages"><a href="/catalog/{id}">Overview</a><a href="/catalog/{id}/graph" aria-current="page">Connections</a></nav>"#
    );
    let bar = record::dock(&title, graph.center.image.as_deref(), &kind, &pages, "");
    let card = ui::Card {
        image: graph.center.image.clone(),
        ..ui::Card::plain(
            format!("/catalog/{id}/graph"),
            format!("{title} · Connections"),
            format!(
                "Artists connected to {title}: members, collaborators and similar artists, with the evidence for each."
            ),
        )
    };
    Ok(ui::page_with_card(
        &format!("{title} · Connections"),
        "catalog",
        "",
        &bar,
        Some(&card),
        out,
    )
    .into_response())
}

/// A place to start exploring from.
struct Start {
    id: Uuid,
    kind: &'static str,
    name: String,
    image: Option<String>,
    note: String,
}

fn cards(out: &mut String, title: &str, note: &str, starts: &[Start]) {
    if starts.is_empty() {
        return;
    }
    write!(
        out,
        r#"<section class="graph-starts"><div class="title-row"><h2>{title}</h2><small>{note}</small></div><ul>"#
    )
    .unwrap();
    for s in starts {
        let face = match &s.image {
            Some(url) => format!(r#"<img src="{}" alt="" loading="lazy">"#, esc(url)),
            None => format!(
                "<b>{}</b>",
                esc(&s
                    .name
                    .split_whitespace()
                    .filter_map(|w| w.chars().next())
                    .take(2)
                    .collect::<String>())
            ),
        };
        write!(
            out,
            r#"<li><a class="graph-start" data-kind="{}" href="/catalog/{}/graph"><span class="graph-face">{face}</span><span><b>{}</b><small>{}</small></span></a></li>"#,
            s.kind,
            s.id,
            esc(&s.name),
            esc(&s.note)
        )
        .unwrap();
    }
    out.push_str("</ul></section>");
}

/// Artists with their picture and a count, for the cards to start from.
type Ranked = Vec<(Uuid, String, Option<String>, Option<String>, i64)>;

/// $1 is 'similar' or 'members', $2 how many.
const SIMILAR: &str = "
WITH found AS (
  SELECT item_id AS id,count(DISTINCT other_id) AS n FROM relations WHERE type='similar'
  GROUP BY item_id ORDER BY n DESC,item_id LIMIT $1)";
/// Only among the artists that others are most often similar to: counting the
/// members of all would read every link, and list choirs and orchestras.
const BANDS: &str = "
WITH known AS (
    SELECT other_id AS id FROM relations WHERE type='similar'
    GROUP BY other_id ORDER BY count(*) DESC,other_id LIMIT 1000),
  found AS (
    SELECT k.id,m.n FROM known k CROSS JOIN LATERAL (
      SELECT count(DISTINCT l.from_id) AS n FROM links l
      WHERE l.to_id=k.id AND l.type_id=(SELECT id FROM link_types WHERE name='member of band')) m
    WHERE m.n>0 ORDER BY m.n DESC,k.id LIMIT $1)";

/// Ranking every artist reads whole tables, so it is kept.
async fn ranked(pool: PgPool, found: &'static str, limit: i64) -> sqlx::Result<Ranked> {
    sqlx::query_as(AssertSqlSafe(format!(
        "{found}
         SELECT i.uuid,i.title,a.url,a.thumbnail_url,f.n FROM found f
         JOIN items i ON i.id=f.id AND i.kind='artist'
         LEFT JOIN artwork a ON a.id=i.image_id
         ORDER BY f.n DESC,i.title,i.id"
    )))
    .bind(limit)
    .fetch_all(&pool)
    .await
}

/// Artists with the most similar artists, and bands.
pub(super) async fn suggested(pool: &PgPool) -> sqlx::Result<(Arc<Ranked>, Arc<Ranked>)> {
    static SUGGESTED: kept::Kept<Ranked> = kept::Kept::new();
    static MEMBERS: kept::Kept<Ranked> = kept::Kept::new();
    tokio::try_join!(
        SUGGESTED.get(ranked(pool.clone(), SIMILAR, 12)),
        MEMBERS.get(ranked(pool.clone(), BANDS, 8)),
    )
}

/// Where to start: a search, the artists with the most similar artists, and
/// bands with their members.
pub(super) async fn explore(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    let starts = |rows: &Ranked, what: &str| -> Vec<Start> {
        rows.iter()
            .map(|(id, name, url, thumbnail, n)| Start {
                id: *id,
                kind: "artist",
                image: url
                    .as_deref()
                    .and_then(|url| preview(thumbnail.as_deref().unwrap_or(url))),
                name: name.clone(),
                note: format!("{n} {what}"),
            })
            .collect()
    };
    let (similar, bands) = suggested(&pool).await.map_err(ApiError::unavailable)?;
    let similar = starts(&similar, "similar artists");
    let bands = starts(&bands, "members and bands");
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{0}Catalogue</a>{1}<a href="/catalog?group=music">{2}Music</a>{1}<span aria-current="page">Connections</span></nav><div class="graph-intro"><p class="eyebrow">Connections</p><h1>Follow an artist to the next one</h1><p>Each map shows who an artist plays with, who they share credits with, and who music services suggest alongside them, and why. Sound similarity from Heya servers joins later.</p><form class="studio-search graph-find" role="search" action="/catalog">{3}<input type="hidden" name="group" value="music"><input type="search" name="q" placeholder="Find an artist…" aria-label="Find an artist" maxlength="256" autocomplete="off"></form><ul class="graph-found" aria-live="polite"></ul></div>"#,
        icon("catalog"),
        icon("right"),
        icon("music"),
        icon("search")
    );
    cards(
        &mut out,
        "Most suggested",
        "Artists with the most similar artists",
        &similar,
    );
    cards(
        &mut out,
        "Bands and members",
        "Membership from MusicBrainz and Discogs",
        &bands,
    );
    let card = ui::Card::plain(
        "/music/connections",
        "Music connections",
        "Explore how artists connect: bands and their members, collaborators and similar artists.",
    );
    Ok(ui::page_with_card(
        "Connections",
        "catalog",
        "",
        "",
        Some(&card),
        out,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::model::Reference;

    fn similar(provider: &str, name: &str, id: Option<Uuid>, value: &str) -> Link {
        Link {
            relation: "similar".into(),
            title: name.into(),
            entity_id: id,
            source: Some(provider.into()),
            target: Some(Reference {
                kind: "artist".into(),
                scheme: provider.into(),
                value: value.into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn similar_artists_group_by_heya_id_and_never_by_name() {
        let one = Uuid::from_u128(1);
        let two = Uuid::from_u128(2);
        let center = Saved {
            kind: "artist".into(),
            title: "Ado".into(),
            art: Vec::new(),
            mbid: None,
            links: vec![
                similar("deezer", "Eve", Some(one), "10"),
                similar("tidal", "Eve", Some(one), "77"),
                similar("tidal", "Eve", Some(two), "78"),
                similar("deezer", "Eve", None, "30"),
            ],
        };
        let (nodes, _) = artist_view(&center, Uuid::from_u128(9), &[], false);
        assert_eq!(nodes.len(), 3);
        let agreed = nodes.iter().find(|n| n.id == Some(one)).unwrap();
        assert_eq!(agreed.providers, ["deezer", "tidal"]);
        assert!(nodes.iter().any(|n| n.id == Some(two)));
        assert!(
            nodes
                .iter()
                .any(|n| n.id.is_none() && n.key == "deezer:artist:30")
        );
    }

    #[test]
    fn musicbrainz_relationships_link_to_canonical_artist_profiles() {
        let heya = Uuid::from_u128(1);
        let center_mbid = Uuid::from_u128(2);
        let founder = Uuid::from_u128(3);
        let member = Uuid::from_u128(4);
        let founder_heya = Uuid::from_u128(5);
        let doc = serde_json::json!({"relations":[
            {"target-type":"artist", "type":"founder", "artist":{"id":founder, "name":"Name"}},
            {"target-type":"artist", "type":"member of band", "artist":{"id":founder, "name":"Name"}},
            {"target-type":"artist", "type":"member of band", "artist":{"id":member, "name":"Name"}},
            {"target-type":"artist", "type":"member of band", "artist":{"id":center_mbid, "name":"Self"}},
        ]});
        let fresh = music::relationship_links(&doc);
        let mut saved = vec![fresh[0].clone()];
        saved[0].title = "Enriched name".into();
        mirror::merge(
            &mut saved,
            fresh,
            &BTreeMap::from([(founder, founder_heya)]),
        );
        assert_eq!(saved.len(), 4);
        let center = Saved {
            kind: "artist".into(),
            title: "Band".into(),
            art: Vec::new(),
            mbid: Some(center_mbid),
            links: saved,
        };
        let (nodes, mut classes) = artist_view(&center, heya, &[], true);
        let nodes = cut(nodes, &mut classes);
        assert_eq!(nodes.len(), 3);
        assert_eq!(
            classes
                .iter()
                .find(|c| c.key == "membership")
                .unwrap()
                .total,
            2
        );
        let founder_node = nodes.iter().find(|n| n.class == "related").unwrap();
        assert_eq!(founder_node.id, Some(founder_heya));
        assert_eq!(founder_node.title, "Enriched name");
        assert_eq!(founder_node.summary, "founder");
        assert_eq!(
            founder_node.evidence[0].href.as_deref(),
            Some(href(founder).as_str())
        );
        let member_node = nodes.iter().find(|n| n.id.is_none()).unwrap();
        assert_eq!(member_node.key, format!("musicbrainz:artist:{member}"));
        assert_eq!(member_node.summary, "member of band");
        assert_eq!(
            member_node.evidence[0].href.as_deref(),
            Some(href(member).as_str())
        );
        let (api_nodes, _) = artist_view(&center, heya, &[], false);
        assert!(
            api_nodes
                .iter()
                .flat_map(|node| &node.evidence)
                .all(|e| e.href.is_none())
        );
        assert!(
            api_nodes
                .iter()
                .all(|n| n.id.is_none() || n.id == Some(founder_heya))
        );
    }
}
