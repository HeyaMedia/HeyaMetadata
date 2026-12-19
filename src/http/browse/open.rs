use super::*;
use crate::{catalog::model::Link, movies::SourceKey};
use axum::{Extension, Json};
use riverqueue::Client;

#[derive(sqlx::FromRow)]
struct Reference {
    parent: Uuid,
    title: String,
    link: sqlx::types::Json<Link>,
    saved: bool,
}

impl Reference {
    fn key(&self) -> Option<SourceKey> {
        let target = self.link.target.as_ref()?;
        catalog::lookup::primary(
            &target.kind,
            &[(target.scheme.clone(), target.value.clone())].into(),
            "en-US",
        )
    }
}

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_cached")
}

// The browser supplies no provider, IDs in that provider's namespace, or URL.
// Recheck the live parent link and claim, including after editorial corrections.
async fn reference(pool: &PgPool, parent: Option<Uuid>, id: Uuid) -> Result<Reference, ApiError> {
    find(pool, parent, id).await?.ok_or_else(missing)
}

async fn find(
    pool: &PgPool,
    parent: Option<Uuid>,
    id: Uuid,
) -> Result<Option<Reference>, ApiError> {
    let mut snapshot = crate::archive::catalog::family_scope(pool, id)
        .await
        .map_err(ApiError::unavailable)?;
    sqlx::query_as(
        "SELECT p.entity_id AS parent,p.body->>'title' AS title,l AS link,
            EXISTS(SELECT FROM projection WHERE entity_id=$2) AS saved
        FROM dependency d JOIN projection p ON p.entity_id=d.source
        JOIN entity e ON e.id=d.target AND NOT e.retired
        CROSS JOIN LATERAL jsonb_array_elements(p.links) l
        JOIN claim c ON c.entity_id=e.id AND c.scheme=l#>>'{target,scheme}'
            AND c.value=l#>>'{target,value}' AND c.kind=l#>>'{target,kind}'
        WHERE ($1::uuid IS NULL OR d.source=$1) AND d.target=$2 AND l->>'entity_id'=$2::text
        ORDER BY (l->>'relation'='episode') DESC,(p.language='en-US') DESC,(p.language='und') DESC,p.entity_id LIMIT 1",
    )
    .bind(parent)
    .bind(id)
    .fetch_optional(&mut *snapshot)
    .await
    .map_err(ApiError::unavailable)
}

pub(super) async fn request(
    State(pool): State<PgPool>,
    Extension(jobs): Extension<Client>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<String>, ApiError> {
    let item = reference(&pool, Some(parent), id).await?;
    if item.saved {
        return Ok(Json("ready".into()));
    }
    let key = item.key().ok_or_else(invalid)?;
    let decision = catalog::lookup::request(&pool, &jobs, Uuid::nil(), &key, None, false)
        .await
        .map_err(ApiError::unavailable)?;
    if decision.entity_id == Some(id) {
        return visible(&pool, parent, id).await.map(Json);
    }
    Ok(Json(decision.state))
}

/// A saved lookup reaches readers once its delivery is published. Publish any
/// waiting deliveries, and report the item as pending until it shows, so the
/// page never reloads into the same preview.
async fn visible(pool: &PgPool, parent: Uuid, id: Uuid) -> Result<String, ApiError> {
    crate::archive::catalog::drain(pool)
        .await
        .map_err(ApiError::unavailable)?;
    let saved = find(pool, Some(parent), id)
        .await?
        .is_some_and(|item| item.saved);
    Ok(if saved { "ready" } else { "pending" }.into())
}

/// Start loading an item Heya knows only from a link on another record when
/// an API client first reads it. Gives the lookup's decision, or nothing when
/// the item is saved or is not a linked item. The provider budgets and the
/// lookup queue's deduplication apply as for a page view.
pub(in crate::http) async fn on_read(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    id: Uuid,
) -> Result<Option<catalog::lookup::Decision>, ApiError> {
    let Some(key) = find(pool, None, id)
        .await?
        .filter(|item| !item.saved)
        .and_then(|item| item.key())
    else {
        return Ok(None);
    };
    catalog::lookup::request(pool, jobs, actor, &key, None, false)
        .await
        .map(Some)
        .map_err(ApiError::unavailable)
}

pub(super) async fn status(
    State(pool): State<PgPool>,
    Path((parent, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<String>, ApiError> {
    let item = reference(&pool, Some(parent), id).await?;
    if item.saved {
        return Ok(Json("ready".into()));
    }
    let key = item.key().ok_or_else(invalid)?;
    let state: Option<String> = sqlx::query_scalar(
        "SELECT CASE WHEN state IN ('queued','running') THEN 'pending'
            WHEN state='ready' THEN 'ready'
            WHEN state='missing' THEN 'no_match' ELSE 'failed' END
         FROM source_record WHERE (provider,kind,external,language)=($1,$2,$3,$4)",
    )
    .bind(key.provider)
    .bind(key.kind)
    .bind(key.external)
    .bind(key.language)
    .fetch_optional(&pool)
    .await
    .map_err(ApiError::unavailable)?;
    match state.as_deref() {
        Some("ready") => visible(&pool, parent, id).await.map(Json),
        _ => Ok(Json(state.unwrap_or_else(|| "unknown".into()))),
    }
}

pub(super) fn button(parent: Uuid, id: Uuid, name: &str, step: &str) -> String {
    changing();
    format!(
        r#"<div class="lookup js-only"><button class="action" data-lookup="/catalog/{parent}/lookup/{id}" data-step="{step}">{name} {}</button><span role="status" aria-live="polite"></span></div>"#,
        icon("go")
    )
}

pub(super) async fn credit(pool: &PgPool, id: Uuid) -> Result<String, ApiError> {
    let parent: Option<Uuid> =
        sqlx::query_scalar("SELECT source FROM dependency WHERE target=$1 ORDER BY source LIMIT 1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(ApiError::unavailable)?;
    if let Some(parent) = parent
        && reference(pool, Some(parent), id).await?.key().is_some()
    {
        return Ok(button(parent, id, "Load artist", "detail"));
    }
    Ok(String::new())
}

pub(super) async fn preview(
    pool: &PgPool,
    id: Uuid,
    view: &record::View,
) -> Result<Html<String>, ApiError> {
    let item = reference(pool, view.from, id).await?;
    let l = &*item.link;
    let target = l.target.as_ref().ok_or_else(missing)?;
    let kind = target.kind.as_str();
    let mut parent_url = format!("/catalog/{}", item.parent);
    let mut parent_name = item.title.clone();
    let mut title = l.title.clone();
    let mut photo = sections::link_image(l);
    let mut position = l.position;
    if matches!(kind, "anime_episode" | "anime_season")
        && target.scheme == "tmdb_order"
        && !l.placements.iter().any(|p| p.scheme == "thexem")
        && let Some((root, 1, episode)) =
            catalog::episodic::parent_path(&target.value, kind == "anime_episode")
    {
        let parents: Vec<Uuid> = sqlx::query_scalar(
            "SELECT entity_id FROM claim WHERE kind='anime' AND scheme='tmdb' AND value=$1",
        )
        .bind(&root)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?;
        let mut snapshot = crate::archive::catalog::scope(pool, &parents)
            .await
            .map_err(ApiError::unavailable)?;
        let order: Option<sqlx::types::Json<Vec<catalog::model::SeasonRange>>> = sqlx::query_scalar(
            "SELECT p.body#>'{detail,data,season_order}' FROM claim c JOIN projection p USING(entity_id)
             JOIN entity e ON e.id=c.entity_id WHERE c.kind='anime' AND c.scheme='tmdb' AND c.value=$1
               AND NOT e.retired AND p.body#>'{detail,data,season_order}' IS NOT NULL
             ORDER BY (p.language='en-US') DESC,p.language LIMIT 1"
        ).bind(root).fetch_optional(&mut *snapshot).await.map_err(ApiError::unavailable)?;
        if let Some(order) = order {
            if let Some(n) = episode
                && let Some(part) = order.iter().find(|p| p.contains(n))
            {
                position = Some(n - part.first_episode + 1);
                if l.relation == "episode" {
                    parent_name = format!("Season {}", part.season);
                    write!(parent_url, "?order=thexem&amp;season={}", part.season).unwrap();
                }
            } else if episode.is_none()
                && view.order.as_deref() == Some("thexem")
                && let Some(part) = order.iter().find(|p| Some(p.season) == view.season)
            {
                title = format!("Season {}", part.season);
                photo = part.poster.as_deref().and_then(super::preview).or(photo);
            }
        }
    }
    // Mirror the record page's layout so nothing moves when the details arrive.
    let key = group(kind);
    let glyph = GROUPS.iter().find(|g| g.0 == key).map_or("grid", |g| g.2);
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{0}Catalogue</a>{3}<a href="/catalog?group={key}">{1}{2}</a>{3}<a href="{parent_url}">{4}</a>{3}<span aria-current="page">{5}</span></nav>"#,
        icon("catalog"),
        icon(glyph),
        group_name(key),
        icon("right"),
        esc(&parent_name),
        esc(&title)
    );
    if kind == "recording" {
        return song_preview(pool, id, view, &item, out).await;
    }
    out.push_str(&ambient(photo.as_deref()));
    out.push_str(r#"<article class="feature">"#);
    if let Some(url) = &photo {
        write!(out, r#"<img class="scene" src="{}" alt="">"#, esc(url)).unwrap();
    }
    let mut meta = vec![label(kind).to_string()];
    if let Some(pos) = position {
        if kind.ends_with("episode") {
            meta.push(format!("E{pos:02}"))
        }
        if kind == "recording" {
            meta.push(format!("Track {pos:02}"))
        }
    }
    if let Some(role) = &l.role {
        meta.push(esc(role))
    }
    if let Some(date) = &l.date {
        meta.push(esc(date))
    }
    if let Some(ms) = l.duration_ms {
        meta.push(duration(ms))
    }
    write!(
        out,
        r#"{}<div class="info"><h1>{}</h1><div class="byline">{}</div>"#,
        hero(photo.as_deref(), kind, &title),
        esc(&title),
        meta.join("<i></i>")
    )
    .unwrap();
    if let Some(overview) = &l.overview {
        write!(out, r#"<p class="synopsis">{}</p>"#, esc(overview)).unwrap();
    }
    for credit in &l.credits {
        write!(out, r#"<p class="credited">{}</p>"#, esc(&credit.name)).unwrap();
    }
    let loading = item.key().is_some();
    if loading {
        out.push_str(&button(
            item.parent,
            id,
            "Load details",
            if kind == "release_group" {
                "group"
            } else {
                "detail"
            },
        ));
    }
    write!(out,r#"</div></article><div class="record-body" id="details"><div class="split"><div class="body"><div class="preview-details"><h2>From <a href="{parent_url}">{}</a></h2>"#,esc(&parent_name)).unwrap();
    for p in &l.placements {
        write!(
            out,
            "<p>{} · Season {} · Episode {}</p>",
            esc(ui::provider(&p.scheme)),
            p.season,
            esc(&p.episode)
        )
        .unwrap();
    }
    out.push_str("</div>");
    if matches!(kind, "release_group" | "release") {
        out.push_str(
            &tracks::overview(
                pool,
                id,
                Some(item.parent),
                &[],
                view.track_source.as_deref(),
            )
            .await?
            .html,
        );
    }
    if loading {
        out.push_str(
            r#"<div class="skeleton js-only" aria-hidden="true"><i></i><i></i><i></i></div>"#,
        );
    }
    let mut facts = format!("<div><dt>Type</dt><dd>{}</dd></div>", label(kind));
    if let Some(date) = &l.date {
        write!(facts, "<div><dt>Date</dt><dd>{}</dd></div>", esc(date)).unwrap();
    }
    if let Some(ms) = l.duration_ms {
        write!(
            facts,
            "<div><dt>Duration</dt><dd>{}</dd></div>",
            duration(ms)
        )
        .unwrap();
    }
    write!(
        out,
        r#"</div><aside class="facts"><h2>{}Details</h2><dl>{facts}</dl><h3>{}Identifiers</h3><dl class="ids"><div><dt>{}</dt><dd>{}</dd></div>"#,
        icon("docs"),
        icon("box"),
        esc(ui::provider(l.source.as_deref().unwrap_or(&target.scheme))),
        esc(&target.value)
    )
    .unwrap();
    for (key, value) in &l.external_ids {
        write!(
            out,
            "<div><dt>{}</dt><dd>{}</dd></div>",
            esc(ui::provider(key)),
            esc(value)
        )
        .unwrap();
    }
    out.push_str("</dl></aside></div></div>");
    // The record bar holds placeholder shortcuts until the details arrive.
    let pages = r#"<nav class="dock-tabs" aria-label="Record pages"><a href="" aria-current="page">Overview</a></nav>"#;
    let shortcuts = if loading {
        r#"<nav class="dock-jump" aria-hidden="true"><div class="tabs"><span class="chip-skeleton"></span><span class="chip-skeleton"></span><span class="chip-skeleton"></span><span class="chip-skeleton"></span></div></nav>"#
    } else {
        ""
    };
    let bar = record::dock(&title, photo.as_deref(), kind, pages, shortcuts);
    Ok(ui::page_with_dock(&title, "catalog", "", &bar, out))
}

/// A song that is not saved yet still shows everything already known about it,
/// and its details fill in when the lookup finishes.
async fn song_preview(
    pool: &PgPool,
    id: Uuid,
    view: &record::View,
    item: &Reference,
    mut out: String,
) -> Result<Html<String>, ApiError> {
    let l = &*item.link;
    let target = l.target.as_ref().ok_or_else(missing)?;
    let from = view.from.unwrap_or(item.parent);
    let song = song::gather(
        pool,
        id,
        Some(from),
        &[],
        None,
        Some((l, item.parent, &item.title)),
    )
    .await?;
    let loading = item.key().is_some();
    let lookup = if loading {
        button(item.parent, id, "Load details", "detail")
    } else {
        String::new()
    };
    out.push_str(&song::hero(&song, "", &lookup));
    out.push_str(&record::sequence(pool, id, "und", Some(from), None).await?);
    let mut ids = vec![(
        l.source.clone().unwrap_or_else(|| target.scheme.clone()),
        target.value.clone(),
    )];
    ids.extend(l.external_ids.iter().map(|(k, v)| (k.clone(), v.clone())));
    let body = if loading {
        r#"<div class="skeleton js-only" aria-hidden="true"><i></i><i></i><i></i></div>"#
    } else {
        ""
    };
    write!(
        out,
        r#"<div class="record-body" id="details"><div class="split"><div class="body">{body}</div>{}</div></div>"#,
        song::facts(&song, &ids)
    )
    .unwrap();
    let pages = r#"<nav class="dock-tabs" aria-label="Record pages"><a href="" aria-current="page">Overview</a></nav>"#;
    let shortcuts = if loading {
        r#"<nav class="dock-jump" aria-hidden="true"><div class="tabs"><span class="chip-skeleton"></span><span class="chip-skeleton"></span><span class="chip-skeleton"></span></div></nav>"#
    } else {
        ""
    };
    let bar = record::dock(
        &song.title,
        song.cover.as_deref(),
        "recording",
        pages,
        shortcuts,
    );
    Ok(ui::page_with_card(
        &song.title,
        "catalog",
        "",
        &bar,
        Some(&song::card(&song)),
        out,
    ))
}
