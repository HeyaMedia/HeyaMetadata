//! Browse a published snapshot directly. MusicBrainz IDs in these URLs never
//! stand in for Heya entity IDs, and opening a page cannot enqueue a lookup.
use super::*;
use crate::{
    catalog::screen::{list, names, text},
    musicbrainz::{Mirror, Relation, SearchHit},
};
use serde_json::Value;
use std::time::Duration;

const ROOT: &str = "/music/brainz";
const PREVIEW_SIZE: i64 = 8;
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

async fn published() -> Result<Mirror, ApiError> {
    Mirror::published()
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(missing)
}

// Keep existing Heya pages available when the optional mirror is offline.
pub(super) async fn has_artist(id: Uuid) -> bool {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mirror = Mirror::published().await.ok()??;
        mirror.get("artist", id).await.ok()?
    })
    .await
    .is_ok_and(|doc| doc.is_some())
}

pub(super) async fn suggestions(filter: &Filters) -> Vec<SearchHit> {
    if filter.offset != 0
        || !filter.genre.is_empty()
        || !matches!(filter.provider.as_str(), "" | "musicbrainz")
        || !matches!(filter.group.as_str(), "" | "music")
        || filter.group.is_empty() && filter.q.is_empty()
    {
        return Vec::new();
    }
    let find = async {
        let Some(mirror) = Mirror::published().await? else {
            return Ok(Vec::new());
        };
        // One extra Heya page leaves room to remove exact duplicate IDs.
        if filter.q.is_empty() {
            mirror
                .directory("artist", None, filter.limit() + PREVIEW_SIZE, false)
                .await
        } else {
            mirror
                .search(&filter.q, "", filter.limit() + PREVIEW_SIZE, 0)
                .await
        }
    };
    match tokio::time::timeout(Duration::from_secs(4), find).await {
        Ok(Ok(hits)) => hits,
        Ok(Err(error)) => {
            tracing::warn!(%error, "MusicBrainz catalogue search unavailable");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("MusicBrainz catalogue search timed out");
            Vec::new()
        }
    }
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

fn results_href(q: &str) -> String {
    directory_href(q, if q.is_empty() { "artist" } else { "all" }, None)
}

pub(super) fn directory_link(q: &str) -> String {
    format!(
        r#"<a class="mb-link" href="{}">{}MusicBrainz{}</a>"#,
        results_href(q),
        ui::mark("musicbrainz"),
        icon("right")
    )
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
    write!(out, r#"<li><a href="{ROOT}/{kind}/{id}">{art}<span class="item-info"><b>{}</b><small>{}</small></span>{}</a></li>"#, esc(title), esc(&meta), icon("right")).unwrap();
}

fn hit(out: &mut String, h: &SearchHit) {
    item(out, &h.kind, h.id, &h.title, &h.description, &h.date)
}

pub(super) fn duplicate(h: &SearchHit, rows: &[data::Tile]) -> bool {
    rows.iter().any(|r| {
        Some(r.id) == h.heya_id || (r.mbid == Some(h.id) && r.kind.replace('_', "-") == h.kind)
    })
}

pub(super) fn section(q: &str, hits: &[SearchHit], rows: &[data::Tile]) -> String {
    let mut items = String::new();
    for h in hits
        .iter()
        .filter(|h| !duplicate(h, rows))
        .take(PREVIEW_SIZE as usize)
    {
        hit(&mut items, h);
    }
    if items.is_empty() {
        return String::new();
    }
    let (heading, action) = if q.is_empty() {
        ("MusicBrainz artists", "Browse all artists")
    } else {
        ("MusicBrainz", "View all results")
    };
    format!(
        r#"<section class="mb-results"><div class="title-row"><h2>{heading}</h2><a class="reset" href="{}">{action}{}</a></div><ul class="items pairs mb-list">{items}</ul></section>"#,
        results_href(q),
        icon("go")
    )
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

pub(super) async fn directory(Query(find): Query<Directory>) -> Result<Html<String>, ApiError> {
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
    let mirror = published().await?;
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

fn reference(mirror: &Mirror, kind: &str, doc: &Value, name: &str) -> String {
    let name = esc(name);
    if mirror.has(kind)
        && let Some(id) = mbid(doc)
    {
        format!(r#"<a href="{ROOT}/{kind}/{id}">{name}</a>"#)
    } else {
        name
    }
}

fn credits(mirror: &Mirror, doc: &Value) -> String {
    let mut out = String::new();
    for credit in list(&doc["artist-credit"]) {
        let artist = &credit["artist"];
        if let Some(name) = text(&credit["name"]).or_else(|| title(artist)) {
            out.push_str(&reference(mirror, "artist", artist, &name));
            out.push_str(&esc(credit["joinphrase"].as_str().unwrap_or_default()));
        }
    }
    out
}

fn facts(mirror: &Mirror, doc: &Value, id: Uuid) -> String {
    let mut out = format!(
        r#"<aside class="facts"><h2>{}Details</h2><dl>"#,
        icon("docs")
    );
    let mut field = |key: &str, value: &str| {
        if !value.is_empty() {
            write!(out, "<div><dt>{key}</dt><dd>{value}</dd></div>").unwrap();
        }
    };
    for (key, value) in [
        ("Type", &doc["type"]),
        ("Primary type", &doc["primary-type"]),
        ("First release", &doc["first-release-date"]),
        ("Date", &doc["date"]),
        ("Status", &doc["status"]),
        ("Area", &doc["area"]["name"]),
        ("Country", &doc["country"]),
        ("Began", &doc["life-span"]["begin"]),
        ("Ended", &doc["life-span"]["end"]),
        ("Language", &doc["language"]),
        ("Barcode", &doc["barcode"]),
    ] {
        if let Some(value) = text(value) {
            field(key, &esc(&value));
        }
    }
    for (name, key) in [
        ("Other types", "secondary-types"),
        ("ISRC", "isrcs"),
        ("ISWC", "iswcs"),
    ] {
        field(name, &esc(&catalog::music::strings(&doc[key]).join(", ")));
    }
    if let Some(ms) = doc["length"].as_i64() {
        field("Duration", &duration(ms));
    }
    for label in list(&doc["label-info"]) {
        if let Some(name) = title(&label["label"]) {
            field("Label", &reference(mirror, "label", &label["label"], &name));
        }
        if let Some(number) = text(&label["catalog-number"]) {
            field("Catalog no.", &esc(&number));
        }
    }
    field("Genres", &esc(&names(&doc["genres"], "name").join(", ")));
    write!(
        out,
        r#"<div class="wide"><dt>MusicBrainz ID</dt><dd>{id}</dd></div></dl>"#
    )
    .unwrap();
    let aliases = names(&doc["aliases"], "name");
    if !aliases.is_empty() {
        write!(
            out,
            r#"<details><summary>Aliases <small>{}</small>{}</summary><ul>"#,
            aliases.len(),
            icon("right")
        )
        .unwrap();
        for name in aliases {
            write!(out, "<li>{}</li>", esc(&name)).unwrap();
        }
        out.push_str("</ul></details>");
    }
    out + "</aside>"
}

fn relationships(out: &mut String, mirror: &Mirror, doc: &Value) {
    let mut rows = String::new();
    for rel in list(&doc["relations"]) {
        let target = KINDS.iter().find_map(|&(kind, label)| {
            let item = &rel[kind];
            let name = title(item)?;
            Some((reference(mirror, kind, item, &name), label))
        });
        let (target, kind) = if let Some(target) = target {
            target
        } else if let Some(url) = rel["url"]["resource"].as_str().and_then(outlets::web)
            && url.username().is_empty()
            && url.password().is_none()
        {
            let (_, site) = sites::mark(&url);
            let name = site.or_else(|| url.host_str()).unwrap_or("Website");
            (
                format!(
                    r#"<a href="{}" rel="noopener noreferrer" target="_blank">{} {}</a>"#,
                    esc(url.as_str()),
                    esc(name),
                    icon("launch")
                ),
                "Website",
            )
        } else {
            continue;
        };
        let mut info = vec![kind.to_owned()];
        info.extend(text(&rel["type"]));
        info.extend(catalog::music::strings(&rel["attributes"]));
        let dates = [text(&rel["begin"]), text(&rel["end"])]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if !dates.is_empty() {
            info.push(dates.join("–"));
        }
        write!(rows,r#"<li><div><span class="item-info"><b>{target}</b><small>{}</small></span></div></li>"#, esc(&info.join(" · "))).unwrap();
    }
    if !rows.is_empty() {
        write!(out,r#"<section class="mb-relations"><h2>Relationships</h2><ul class="items pairs">{rows}</ul></section>"#).unwrap();
    }
}

async fn discography(
    out: &mut String,
    mirror: &Mirror,
    id: Uuid,
    kind: &str,
    offset: i64,
) -> Result<(), ApiError> {
    let (relation, child, heading) = match kind {
        "artist" => (Relation::Groups, "release-group", "Release groups"),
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
    offsets(out, offset, total, |n| {
        format!("{ROOT}/{kind}/{id}?offset={n}")
    });
    out.push_str("</section>");
    Ok(())
}

fn tracks(out: &mut String, mirror: &Mirror, release: &Value, id: Uuid) {
    let media = list(&release["media"]);
    if media.is_empty() {
        out.push_str(r#"<p class="lead">No tracks are available for this release.</p>"#);
        return;
    }
    for (i, disc) in media.iter().enumerate() {
        let mut info = vec![format!(
            "Disc {}",
            disc["position"].as_u64().unwrap_or(i as u64 + 1)
        )];
        info.extend(text(&disc["format"]));
        info.extend(text(&disc["title"]));
        let tracks = list(&disc["tracks"]);
        write!(
            out,
            r#"<section class="tracklist"><h2>{} <small>{}</small></h2><ol class="items tracks">"#,
            esc(&info.join(" · ")),
            plural(tracks.len(), "track")
        )
        .unwrap();
        for (i, track) in tracks.iter().enumerate() {
            let recording = &track["recording"];
            let name = esc(&title(track)
                .or_else(|| title(recording))
                .unwrap_or_else(|| "Untitled".to_owned()));
            let number = text(&track["number"]).unwrap_or_else(|| (i + 1).to_string());
            let mut artists = credits(mirror, track);
            if artists.is_empty() {
                artists = credits(mirror, recording);
            }
            let name = if let Some(rid) = mbid(recording) {
                format!(r#"<a href="{ROOT}/recording/{rid}?release={id}">{name}</a>"#)
            } else {
                name
            };
            write!(out,r#"<li><div><span class="track-no">{}</span><span class="item-info"><b>{name}</b><small>{artists}</small></span>"#, esc(&number)).unwrap();
            if let Some(ms) = track["length"]
                .as_i64()
                .or_else(|| recording["length"].as_i64())
            {
                write!(out, "<time>{}</time>", duration(ms)).unwrap();
            }
            out.push_str("</div></li>");
        }
        out.push_str("</ol></section>");
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct DetailQuery {
    offset: i64,
    release: Option<Uuid>,
}

// Some snapshots only have recordings inside releases. Check the exact
// recording ID within the given release. A release track has its own ID.
fn nested(release: &Value, id: Uuid) -> Option<&Value> {
    list(&release["media"])
        .iter()
        .flat_map(|disc| list(&disc["tracks"]))
        .find(|track| mbid(&track["recording"]) == Some(id))
}

pub(super) async fn page(
    Path((kind, id)): Path<(String, Uuid)>,
    Query(query): Query<DetailQuery>,
) -> Result<Html<String>, ApiError> {
    let name = kind_name(&kind).ok_or_else(missing)?;
    if !(0..=MAX_OFFSET).contains(&query.offset)
        || (query.release.is_some() && kind != "recording")
        || (query.offset > 0 && !matches!(kind.as_str(), "artist" | "release-group"))
    {
        return Err(invalid());
    }
    let mirror = published().await?;
    let release = if let Some(release) = query.release {
        Some(
            mirror
                .get("release", release)
                .await
                .map_err(ApiError::unavailable)?
                .ok_or_else(missing)?,
        )
    } else {
        None
    };
    let track = release
        .as_ref()
        .map(|r| nested(r, id).ok_or_else(missing))
        .transpose()?;
    let full = if mirror.has(&kind) {
        mirror.get(&kind, id).await.map_err(ApiError::unavailable)?
    } else {
        None
    };
    let doc = full
        .as_ref()
        .or_else(|| track.map(|t| &t["recording"]))
        .ok_or_else(missing)?;
    let heading = title(doc)
        .or_else(|| track.and_then(title))
        .unwrap_or_else(|| name.into());
    let mut out = crumbs(&heading);
    write!(out,r#"<article class="feature credited-only mb-header">{}<div class="info"><p class="eyebrow">MusicBrainz · {name}</p><h1>{}</h1>"#,vinyl(&heading), esc(&heading)).unwrap();
    let mut artists = credits(&mirror, doc);
    if artists.is_empty()
        && let Some(track) = track
    {
        artists = credits(&mirror, track);
    }
    if !artists.is_empty() {
        write!(out, r#"<p class="credited">{artists}</p>"#).unwrap();
    }
    if let Some(note) = text(&doc["disambiguation"]) {
        write!(out, r#"<p class="synopsis">{}</p>"#, esc(&note)).unwrap();
    }
    if let Some(parent) = release.as_ref().or_else(|| doc.get("release-group")) {
        let (parent_kind, fallback) = if kind == "recording" {
            ("release", "Release")
        } else {
            ("release-group", "Release group")
        };
        let parent_name = title(parent).unwrap_or_else(|| fallback.into());
        write!(
            out,
            r#"<p class="credited">{}</p>"#,
            reference(&mirror, parent_kind, parent, &parent_name)
        )
        .unwrap();
    }
    out.push_str(r#"</div></article><div class="split mb-body"><div class="body">"#);
    discography(&mut out, &mirror, id, &kind, query.offset).await?;
    if kind == "release" {
        tracks(&mut out, &mirror, doc, id);
    }
    relationships(&mut out, &mirror, doc);
    write!(out, "</div>{}</div>", facts(&mirror, doc, id)).unwrap();
    Ok(ui::page(&heading, "catalog", "", out))
}
