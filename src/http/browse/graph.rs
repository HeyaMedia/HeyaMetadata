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
use crate::catalog::served;
use crate::{
    archive::{self, ClickHouse},
    catalog::{model::Link, music},
};
use axum::Json;
use axum::{
    extract::OriginalUri,
    response::{IntoResponse, Redirect},
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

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

type Row = (
    String,
    Option<String>,
    sqlx::types::Json<Vec<Image>>,
    sqlx::types::Json<Vec<Link>>,
    Option<String>,
);

/// A record's own saved edition, preferring English, then the original.
async fn saved(pool: &PgPool, id: Uuid) -> Result<Option<Saved>, ApiError> {
    let mut tx = archive::catalog::scope(pool, &[id])
        .await
        .map_err(ApiError::unavailable)?;
    let row: Option<Row> = sqlx::query_as(
        "SELECT e.kind,p.body->>'title',coalesce(p.body->'artwork','[]'),coalesce(p.links,'[]'),c.value
         FROM entity e LEFT JOIN projection p ON p.entity_id=e.id
         LEFT JOIN claim c ON c.entity_id=e.id AND c.kind='artist' AND c.scheme='musicbrainz'
         WHERE e.id=$1 AND NOT e.retired
         ORDER BY (p.language='en-US') DESC,(p.language='und') DESC,p.language LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(row.map(|(kind, title, art, links, mbid)| Saved {
        kind,
        title: title.unwrap_or_default(),
        art: art.0,
        links: links.0,
        mbid: mbid.as_deref().and_then(mirror::parse_id),
    }))
}

/// A record that links back to the centre, such as a release crediting it.
struct Back {
    id: Uuid,
    kind: String,
    title: String,
    links: Vec<Link>,
}

type BackRow = (Uuid, String, Option<String>, sqlx::types::Json<Vec<Link>>);

/// Records of the given kinds that link to `id`, one edition each.
async fn linking(pool: &PgPool, id: Uuid, kinds: &[&str]) -> Result<Vec<Back>, ApiError> {
    // Bound the reverse lookup before loading any published documents.
    let ids = if archive::catalog_enabled() {
        sqlx::query_scalar(
            "SELECT d.source FROM dependency d JOIN entity e ON e.id=d.source
             WHERE d.target=$1 AND NOT e.retired AND e.kind=ANY($2)
               AND EXISTS(SELECT FROM projection p WHERE p.entity_id=d.source)
             ORDER BY d.source LIMIT $3",
        )
        .bind(id)
        .bind(kinds)
        .bind(REVERSE)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?
    } else {
        vec![]
    };
    let mut tx = archive::catalog::scope(pool, &ids)
        .await
        .map_err(ApiError::unavailable)?;
    let rows: Vec<BackRow> = sqlx::query_as(
        "SELECT DISTINCT ON (p.entity_id) p.entity_id,e.kind,p.body->>'title',p.links
         FROM dependency d JOIN entity e ON e.id=d.source AND NOT e.retired AND e.kind=ANY($2)
         JOIN projection p ON p.entity_id=d.source
         WHERE d.target=$1
         ORDER BY p.entity_id,(p.language='und') DESC,(p.language='en-US') DESC,p.language
         LIMIT $3",
    )
    .bind(id)
    .bind(kinds)
    .bind(REVERSE)
    .fetch_all(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, title, links)| Back {
            id,
            kind,
            title: title.unwrap_or_default(),
            links: links.0,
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
    let Some(center) = artist_center(pool, id).await? else {
        return Ok(None);
    };
    assemble(pool, center, id, false).await.map(Some)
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
    heya_id: Uuid,
    browser: bool,
) -> Result<Graph, ApiError> {
    let credited = linking(pool, heya_id, &["release_group", "release", "recording"]).await?;
    let (nodes, mut classes) = artist_view(&center, heya_id, &credited, browser);
    let (title, image) = (center.title.clone(), cover(&center.art));
    let mut nodes = cut(nodes, &mut classes);
    classes.retain(|c| c.total > 0);
    // Which neighbours have saved details of their own.
    let ids: Vec<Uuid> = nodes.iter().filter_map(|n| n.id).collect();
    let saved: BTreeSet<Uuid> = if ids.is_empty() {
        BTreeSet::new()
    } else {
        sqlx::query_scalar("SELECT DISTINCT entity_id FROM projection WHERE entity_id=ANY($1)")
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
    let Some(center) = artist_center(pool, heya_id).await? else {
        return Ok(None);
    };
    let canonical = center.mbid.unwrap_or(id);
    let graph = assemble(pool, center, heya_id, true).await?;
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

type RecordRow = (
    Uuid,
    String,
    Option<String>,
    sqlx::types::Json<Vec<Image>>,
    i64,
    Option<String>,
);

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

async fn records(
    pool: &PgPool,
    sql: &'static str,
    count: &'static str,
    limit: i64,
) -> Result<Vec<RecordRow>, ApiError> {
    if served::ON {
        return connected(count.contains("member"), limit)
            .await
            .map_err(ApiError::unavailable);
    }
    if archive::catalog_enabled() {
        let db = ClickHouse::connect().map_err(ApiError::unavailable)?;
        let rows = db
            .query(
                &format!(
                    "WITH JSONExtractArrayRaw(links) AS edges
                 SELECT entity_id,kind,title,{count} AS n,mbid
                 FROM heya_catalog
                 WHERE deleted=0 AND kind='artist' AND language='und'
                 ORDER BY n DESC,title,entity_id LIMIT {limit}
                 SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow"
                ),
                &[],
                vec![],
            )
            .await
            .map_err(ApiError::unavailable)?;
        let rows: Vec<(Uuid, String, String, i64, Option<Uuid>)> = rows
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .map_err(ApiError::unavailable)?;
        let ids = rows
            .iter()
            .filter(|r| r.3 > 0)
            .map(|r| (r.0, "und".to_owned()))
            .collect::<Vec<_>>();
        let mut art = data::artwork(&db, &ids)
            .await
            .map_err(ApiError::unavailable)?;
        return Ok(rows
            .into_iter()
            .map(|(id, kind, title, n, mbid)| {
                (
                    id,
                    kind,
                    Some(title),
                    sqlx::types::Json(art.remove(&id).unwrap_or_default()),
                    n,
                    mbid.map(|id| id.to_string()),
                )
            })
            .collect());
    }
    sqlx::query_as(sql)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)
}

/// The artists with the most similar artists, or with the most members and
/// bands, from the links of the rows.
async fn connected(members: bool, limit: i64) -> anyhow::Result<Vec<RecordRow>> {
    let db = ClickHouse::connect()?;
    let linked = if members {
        // From providers, with a musician named as MusicBrainz knows them, and
        // from the band relations of `mb`, read from both ends.
        format!(
            "SELECT p.entity_id,coalesce(CASE WHEN t.name='musicbrainz' THEN r.value END,x.value,
                     r.value,m.name) AS who
             FROM member m
             JOIN {sources} s ON s.source_key=m.source
             JOIN projection p ON p.entity_id=s.entity_id AND p.main AND p.visible AND p.kind='artist'
             LEFT JOIN reference r ON r.id=m.member
             LEFT JOIN word t ON t.id=r.scheme
             LEFT JOIN claim c ON c.kind='artist' AND c.scheme=t.name AND c.value=r.value
             LEFT JOIN claim x ON x.entity_id=c.entity_id AND x.scheme='musicbrainz'
             UNION
             SELECT p.entity_id,o.mbid::text
             FROM mb.link_type y
             JOIN mb.link l ON l.type=y.id
             CROSS JOIN LATERAL (VALUES (l.a,l.b),(l.b,l.a)) e(own,other)
             JOIN mb.item a ON a.id=e.own AND a.kind=2
             JOIN projection p ON p.mbid=a.mbid AND p.main AND p.visible AND p.kind='artist'
             JOIN mb.item o ON o.id=e.other AND o.kind=2
             WHERE y.name='member of band'",
            sources = served::read::SOURCES
        )
    } else {
        format!(
            "SELECT DISTINCT p.entity_id,coalesce(m.title::text,m.name) AS who
             FROM similar_title m
             JOIN {sources} s ON s.source_key=m.source
             JOIN projection p ON p.entity_id=s.entity_id AND p.main AND p.visible AND p.kind='artist'
             WHERE NOT m.recommended",
            sources = served::read::SOURCES
        )
    };
    let rows: Vec<(Uuid, String, String, i64, Option<Uuid>)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT p.entity_id,p.kind,p.title,f.n,p.mbid
             FROM (SELECT entity_id,count(*) AS n FROM ({linked}) found GROUP BY entity_id) f
             JOIN projection p ON p.entity_id=f.entity_id AND p.main
             ORDER BY f.n DESC,p.title,p.entity_id LIMIT $1"
        )))
        .bind(limit)
        .fetch_all(served::pool()?)
        .await?;
    let ids: Vec<_> = rows.iter().map(|r| (r.0, "und".to_owned())).collect();
    let mut art = data::artwork(&db, &ids).await?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, title, n, mbid)| {
            (
                id,
                kind,
                Some(title),
                sqlx::types::Json(art.remove(&id).unwrap_or_default()),
                n,
                mbid.map(|id| id.to_string()),
            )
        })
        .collect())
}

/// Where to start: a search, the artists with the most similar artists, and
/// bands with their members.
pub(super) async fn explore(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    let starts = |rows: Vec<RecordRow>, what: &str| -> Vec<Start> {
        rows.into_iter()
            .filter(|r| r.4 > 0)
            .map(|(id, _, name, art, n, mbid)| Start {
                id: mbid.as_deref().and_then(mirror::parse_id).unwrap_or(id),
                kind: "artist",
                image: cover(&art),
                name: name.unwrap_or_default(),
                note: format!("{n} {what}"),
            })
            .collect()
    };
    let similar = starts(
        records(
            &pool,
            "SELECT p.entity_id,e.kind,p.body->>'title',coalesce(p.body->'artwork','[]'),
                (SELECT count(*) FROM jsonb_array_elements(p.links) l WHERE l->>'relation'='similar'),c.value
             FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired AND e.kind='artist'
             LEFT JOIN claim c ON c.entity_id=e.id AND c.scheme='musicbrainz'
             WHERE p.language='und' ORDER BY 5 DESC,p.body->>'title' LIMIT $1",
            "arrayCount(l -> JSONExtractString(l,'relation')='similar', edges)",
            12,
        )
        .await?,
        "similar artists",
    );
    let bands = starts(
        records(
            &pool,
            "SELECT p.entity_id,e.kind,p.body->>'title',coalesce(p.body->'artwork','[]'),
                (SELECT count(DISTINCT coalesce(l->>'entity_id',l->>'title')) FROM jsonb_array_elements(p.links) l
                 WHERE l->>'relation'='member' OR (l->>'relation'='artist' AND l->>'role' LIKE '%member%')),c.value
             FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired AND e.kind='artist'
             LEFT JOIN claim c ON c.entity_id=e.id AND c.scheme='musicbrainz'
             WHERE p.language='und' ORDER BY 5 DESC,p.body->>'title' LIMIT $1",
            "arrayUniq(arrayMap(l -> coalesce(nullIf(JSONExtractString(l,'entity_id'),''),
                JSONExtractString(l,'title')), arrayFilter(l ->
                JSONExtractString(l,'relation')='member' OR
                (JSONExtractString(l,'relation')='artist' AND JSONExtractString(l,'role') LIKE '%member%'), edges)))",
            8,
        )
        .await?,
        "members and bands",
    );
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
