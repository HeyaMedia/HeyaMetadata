//! Browse published MusicBrainz records. Artist links use the shared catalogue.
use super::*;
use crate::{
    catalog::screen::text,
    musicbrainz::{Mirror, Relation, SearchHit},
};
use axum::response::IntoResponse;
use serde_json::Value;

const ROOT: &str = "/music/brainz";
const MAX_OFFSET: i64 = 100_000;
const KINDS: &[(&str, &str)] = &[
    ("artist", "Artist"),
    ("release-group", "Release group"),
    ("release", "Release"),
    ("recording", "Recording"),
    ("work", "Work"),
    ("label", "Label"),
    ("event", "Event"),
    ("place", "Place"),
    ("area", "Area"),
    ("instrument", "Instrument"),
    ("series", "Series"),
];

pub(super) fn kind_name(kind: &str) -> Option<&'static str> {
    KINDS.iter().find(|k| k.0 == kind).map(|k| k.1)
}

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "musicbrainz_not_found")
}

async fn published(pool: &PgPool) -> Result<Mirror, ApiError> {
    Mirror::published(pool)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(missing)
}

fn address(_kind: &str, id: Uuid) -> String {
    format!("/catalog/{id}")
}

fn directory_href(q: &str, kind: &str, page: Option<(&str, String)>) -> String {
    let mut url = reqwest::Url::parse("http://localhost/music/brainz").expect("fixed URL");
    if !q.is_empty() {
        url.query_pairs_mut().append_pair("q", q);
    }
    if kind != "artist" {
        url.query_pairs_mut().append_pair("kind", kind);
    }
    if let Some((key, value)) = page {
        url.query_pairs_mut().append_pair(key, &value);
    }
    esc(&url.as_str()["http://localhost".len()..])
}

fn item(out: &mut String, kind: &str, id: Uuid, title: &str, description: &str, date: &str) {
    let Some(name) = kind_name(kind) else { return };
    let meta = [name, description, date]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let art = if kind == "artist" {
        vinyl(title)
    } else {
        poster(None, "release", false)
    };
    write!(out, r#"<li><a href="{}">{art}<span class="item-info"><b>{}</b><small>{}</small></span>{}</a></li>"#, address(kind,id), esc(title), esc(&meta), icon("right")).unwrap();
}

fn hit(out: &mut String, h: &SearchHit) {
    item(out, &h.kind, h.id, &h.title, &h.description, &h.date)
}

fn crumbs(current: &str) -> String {
    let arrow = icon("right");
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog?group=music">{}Music</a>{arrow}"#,
        icon("music")
    );
    if !current.is_empty() {
        write!(out, r#"<a href="{ROOT}">MusicBrainz</a>{arrow}"#).unwrap();
    }
    write!(
        out,
        r#"<span aria-current="page">{}</span></nav>"#,
        if current.is_empty() {
            "MusicBrainz".into()
        } else {
            esc(current)
        }
    )
    .unwrap();
    out
}

fn pager(out: &mut String, prev: Option<String>, next: Option<String>) {
    if prev.is_none() && next.is_none() {
        return;
    }
    out.push_str(r#"<nav class="paging" aria-label="Pages">"#);
    for (href, rel, label) in [(prev, "prev", "Previous"), (next, "next", "Next")] {
        if let Some(href) = href {
            write!(out, r#"<a rel="{rel}" href="{href}">{label}</a>"#).unwrap();
        }
    }
    out.push_str("</nav>");
}

fn offsets(out: &mut String, offset: i64, total: i64, href: impl Fn(i64) -> String) {
    pager(
        out,
        (offset > 0).then(|| href((offset - PAGE).max(0))),
        (offset + PAGE < total && offset + PAGE <= MAX_OFFSET).then(|| href(offset + PAGE)),
    );
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Directory {
    q: String,
    kind: String,
    offset: i64,
    after: Option<Uuid>,
    before: Option<Uuid>,
}

pub(super) async fn directory(
    State(pool): State<PgPool>,
    Query(find): Query<Directory>,
) -> Result<Html<String>, ApiError> {
    let q = find.q.trim();
    let kind = match find.kind.as_str() {
        "" => "artist",
        "all" if q.is_empty() => "artist",
        k => k,
    };
    if q.len() > 256
        || q.contains('\0')
        || !(0..=MAX_OFFSET).contains(&find.offset)
        || (kind != "all" && kind_name(kind).is_none())
        || (find.before.is_some() && find.after.is_some())
        || (q.is_empty() && find.offset != 0)
        || (!q.is_empty() && find.before.or(find.after).is_some())
    {
        return Err(invalid());
    }
    let mirror = published(&pool).await?;
    let mut out = crumbs("");
    write!(out, r#"<div class="title-row">{}<h1>MusicBrainz</h1></div>
        <form class="mb-search" role="search" aria-label="MusicBrainz" action="{ROOT}">
        <div class="studio-search">{}<input type="search" name="q" value="{}" placeholder="Name, alias or MusicBrainz ID" aria-label="Search MusicBrainz" maxlength="256"></div>
        <select name="kind" aria-label="Record type">"#, ui::mark("musicbrainz"), icon("search"), esc(q)).unwrap();
    for (key, name) in std::iter::once(("all", "All types")).chain(KINDS.iter().copied()) {
        if key == "all" || mirror.has(key) {
            write!(
                out,
                r#"<option value="{key}"{}>{name}</option>"#,
                if key == kind { " selected" } else { "" }
            )
            .unwrap();
        }
    }
    out.push_str(r#"</select><button class="action">Search</button></form>"#);

    let mut paging = String::new();
    let hits = if q.is_empty() {
        // Keyset paging reaches artists beyond the search offset limit.
        let reverse = find.before.is_some();
        let mut hits = mirror
            .directory(kind, find.before.or(find.after), PAGE + 1, reverse)
            .await
            .map_err(ApiError::unavailable)?;
        let more = hits.len() > PAGE as usize;
        hits.truncate(PAGE as usize);
        if reverse {
            hits.reverse()
        }
        let prev = hits
            .first()
            .filter(|_| find.after.is_some() || reverse && more)
            .map(|h| directory_href(q, kind, Some(("before", h.id.to_string()))));
        let next = hits
            .last()
            .filter(|_| reverse || more)
            .map(|h| directory_href(q, kind, Some(("after", h.id.to_string()))));
        pager(&mut paging, prev, next);
        write!(
            out,
            r#"<div class="title-row"><h2>{} directory</h2></div>"#,
            kind_name(kind).ok_or_else(invalid)?
        )
        .unwrap();
        hits
    } else {
        let hits = mirror
            .search(q, if kind == "all" { "" } else { kind }, PAGE, find.offset)
            .await
            .map_err(ApiError::unavailable)?;
        let total = hits.first().map_or(0, |h| h.total);
        write!(out, r#"<div class="title-row"><h2>Results for “{}” <small>{}</small></h2><a class="reset" href="{ROOT}">{}Clear</a></div>"#, esc(q), record::number(total as u64), icon("close")).unwrap();
        offsets(&mut paging, find.offset, total, |n| {
            directory_href(q, kind, Some(("offset", n.to_string())))
        });
        hits
    };
    if hits.is_empty() {
        write!(out, r#"<div class="empty">{}<h2>No records found</h2><a href="{ROOT}">Browse artists</a></div>"#, icon("search")).unwrap();
    } else {
        out.push_str(r#"<ul class="items pairs mb-list">"#);
        for h in &hits {
            hit(&mut out, h);
        }
        out.push_str("</ul>");
    }
    out.push_str(&paging);
    Ok(ui::page("MusicBrainz", "catalog", "", out))
}

fn mbid(doc: &Value) -> Option<Uuid> {
    doc["id"]
        .as_str()?
        .parse()
        .ok()
        .filter(|id: &Uuid| !id.is_nil())
}

fn title(doc: &Value) -> Option<String> {
    text(&doc["title"]).or_else(|| text(&doc["name"]))
}

pub(super) async fn discography(
    out: &mut String,
    mirror: &Mirror,
    id: Uuid,
    kind: &str,
    offset: i64,
) -> Result<(), ApiError> {
    let compilations = id == catalog::music::VARIOUS_ARTISTS && kind == "artist";
    let (relation, child, heading) = match kind {
        "artist" if compilations => (Relation::Groups, "release-group", "Compilations"),
        "artist" => (Relation::Groups, "release-group", "More releases"),
        "release-group" => (Relation::Releases, "release", "Releases"),
        _ => return Ok(()),
    };
    if !mirror.has(child) {
        writeln!(
            out,
            r#"<p class="lead">{heading} are unavailable in this MusicBrainz snapshot.</p>"#
        )
        .unwrap();
        return Ok(());
    }
    let entries = mirror
        .list(id, relation, Some(PAGE), offset)
        .await
        .map_err(ApiError::unavailable)?;
    let total = entries.first().map_or(0, |row| row.0);
    write!(
        out,
        r#"<section><h2>{heading} <small>{}</small></h2>"#,
        record::number(total as u64)
    )
    .unwrap();
    if entries.is_empty() {
        write!(
            out,
            r#"<p class="lead">No {} on this page.</p>"#,
            heading.to_lowercase()
        )
        .unwrap();
    } else {
        out.push_str(r#"<ul class="items pairs mb-list">"#);
        for (_, row) in entries {
            if let Some(mbid) = mbid(&row) {
                let mut info = vec![];
                info.extend(text(&row["primary-type"]));
                info.extend(catalog::music::strings(&row["secondary-types"]));
                info.extend(text(&row["country"]));
                let date = text(&row["date"]).or_else(|| text(&row["first-release-date"]));
                item(
                    out,
                    child,
                    mbid,
                    &title(&row).unwrap_or_default(),
                    &info.join(" · "),
                    date.as_deref().unwrap_or_default(),
                );
            }
        }
        out.push_str("</ul>");
    }
    if compilations {
        let link = |n: i64| format!("/catalog/{id}?offset={n}#more-releases");
        pager(
            out,
            (offset > 0).then(|| link((offset - PAGE).max(0))),
            offset.checked_add(PAGE).filter(|n| *n < total).map(link),
        );
        return Ok(());
    }
    offsets(out, offset, total, |n| {
        if kind == "artist" {
            let from = catalog::music::MAX_GROUPS as i64;
            if n < from {
                return format!("/catalog/{id}#details");
            }
            format!("/catalog/{id}?offset={n}#more-releases")
        } else {
            format!("/catalog/{id}?offset={n}")
        }
    });
    out.push_str("</section>");
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct DetailQuery {
    offset: i64,
    release: Option<Uuid>,
}

pub(super) async fn page(
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    Path((kind, id)): Path<(String, Uuid)>,
    Query(query): Query<DetailQuery>,
) -> Result<Response, ApiError> {
    kind_name(&kind).ok_or_else(missing)?;
    if !(0..=MAX_OFFSET).contains(&query.offset)
        || (query.release.is_some() && kind != "recording")
        || (query.offset > 0 && !matches!(kind.as_str(), "artist" | "release-group"))
    {
        return Err(invalid());
    }
    Ok(record::redirect(id, &uri).into_response())
}
