use super::{data::Node, record::View, *};
use crate::catalog::model::{Link, Record, SeasonRange};

use sqlx::types::Json;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn link_image(link: &Link) -> Option<String> {
    if link.source.as_deref() != Some("anilist")
        && let Some(url) = link.image_thumbnail.as_deref().and_then(preview)
    {
        return Some(url);
    }
    if let Some(path) = link.image.as_deref() {
        if link.source.as_deref() == Some("tmdb") {
            return tmdb(
                path,
                match link.relation.as_str() {
                    "cast" | "crew" | "guest_stars" | "creator" => "w185",
                    "episode" | "placement" => "w300",
                    _ => "w342",
                },
            );
        }
        if let Some(url) = preview(path) {
            return Some(url);
        }
    }
    let target = link.target.as_ref()?;
    archive(&target.kind, &target.scheme, &target.value)
}

pub(super) fn archive(kind: &str, scheme: &str, id: &str) -> Option<String> {
    let path = match kind {
        "release_group" => "release-group",
        "release" => "release",
        _ => return None,
    };
    if scheme != "musicbrainz" {
        return None;
    }
    Some(cache::display(format!(
        "https://coverartarchive.org/{path}/{}/front-250",
        catalog::music::mbid(id)?
    )))
}

fn label_for(rel: &str, kind: &str) -> String {
    let name = match rel {
        "season" => "Seasons",
        "episode" => "Episodes",
        "placement" => "Episode order",
        "track" => "Tracks",
        "url" => "External links",
        "video" => "Videos",
        "recommendation" => "Recommendations",
        "album" => "Album",
        "franchise" => "Franchise",
        "cour" => "Cours",
        "entry_title" => "Entry titles",
        "release_group" => "Discography",
        "store_release" => "Store releases",
        "release" => "Editions",
        "artist_credit" => "Artist credits",
        "artist" if kind == "artist" => "Artist relationships",
        "event" => "Performances",
        "artist" => "Contributors",
        "recording" => "Recordings",
        "member" if kind == "collection" => "Films",
        "member" => "Members",
        "similar" if kind == "artist" => "Similar artists",
        "similar" if kind == "recording" => "Similar recordings",
        "similar" => "Similar titles",
        "other_recording" => "Possible recording matches",
        "studio" => "Studios",
        "creator" => "Creators",
        "label" => "Labels",
        "collection" => "Collection",
        "network" => "Networks",
        "work" => "Works",
        "cast" => "Cast",
        "crew" => "Crew",
        "guest_stars" => "Guest stars",
        "top_track" => "Top tracks",
        "store_track" => "Tracks",
        "works" => "Compositions",
        "recordings" => "Recordings",
        "editions" => "Releases",
        "albums" => "Albums",
        "eps" => "EPs",
        "singles" => "Singles",
        "collections" => "Collections",
        "live" => "Live albums",
        "soundtracks" => "Soundtracks",
        "remixes" => "Remixes",
        "filmography" => "Filmography",
        "related_anime" => "Related anime",
        _ => return esc(&rel.replace('_', " ")),
    };
    name.into()
}

fn href(link: &Link, parent: Uuid, known: &BTreeSet<Uuid>) -> Option<String> {
    if link.relation == "event"
        && let Some(id) = link
            .external_ids
            .get("musicbrainz")
            .and_then(|v| catalog::music::mbid(v))
    {
        return Some(
            if crate::musicbrainz::read_enabled() && crate::musicbrainz::clickhouse_enabled() {
                format!("/catalog/{id}")
            } else {
                format!("https://musicbrainz.org/event/{id}")
            },
        );
    }
    if let Some(target) = &link.target
        && target.kind == "artist"
        && target.scheme == "musicbrainz"
        && let Some(mbid) = catalog::music::mbid(&target.value)
    {
        return Some(format!("/catalog/{mbid}"));
    }
    if let Some(target) = link.entity_id.filter(|id| {
        known.contains(id) && !matches!(link.relation.as_str(), "track" | "store_track")
    }) {
        return Some(format!("/catalog/{target}"));
    }
    if let Some(id) = link.entity_id {
        return Some(format!("/catalog/{id}?from={parent}"));
    }
    if link.relation == "url" {
        return catalog::music::relationship_url(&link.title).map(|url| esc(url.as_str()));
    }
    let r = link.target.as_ref()?;
    if r.kind == "video"
        && r.scheme == "youtube"
        && r.value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Some(format!("https://www.youtube.com/watch?v={}", r.value));
    }
    None
}

fn row_html(
    link: &Link,
    parent: Uuid,
    known: &BTreeSet<Uuid>,
    art: Option<String>,
    similar_sources: Option<&str>,
) -> String {
    let rel = &*link.relation;
    let url = href(link, parent, known);
    let person = matches!(rel, "cast" | "crew" | "guest_stars" | "creator");
    let is_external = url
        .as_ref()
        .is_some_and(|s| s.starts_with("https://") || s.starts_with("http://"));
    let mut line = String::new();
    if rel == "track" || rel == "store_track" {
        let num = link
            .track_number
            .clone()
            .or_else(|| link.position.map(|n| n.to_string()))
            .unwrap_or_default();
        write!(line, r#"<span class="track-no">{}</span>"#, esc(&num)).unwrap();
    }
    let img = art.or_else(|| link_image(link));
    let album = matches!(
        rel,
        "album"
            | "release"
            | "release_group"
            | "store_release"
            | "editions"
            | "recordings"
            | "works"
    );
    if !matches!(rel, "track" | "store_track")
        && (person
            || album
            || img.is_some()
            || matches!(
                rel,
                "season" | "episode" | "filmography" | "recommendation" | "member"
            ))
    {
        let k = if person {
            "person"
        } else if album || rel == "top_track" {
            "release"
        } else if rel == "similar" {
            link.target.as_ref().map_or("artist", |r| r.kind.as_str())
        } else if rel == "episode" {
            "episode"
        } else if rel == "season" {
            "season"
        } else {
            "movie"
        };
        if album && img.is_none() {
            line.push_str(&vinyl(&link.title));
        } else {
            line.push_str(&poster(img.as_deref(), k, true));
        }
    }
    let mut desc = Vec::new();
    let mut title = esc(&link.title);
    if rel == "url"
        && let Ok(url) = reqwest::Url::parse(&link.title)
    {
        // A known site shows its name, with the host as the detail.
        let host = esc(url
            .host_str()
            .unwrap_or(&link.title)
            .trim_start_matches("www."));
        let (mark, name) = sites::mark(&url);
        line.push_str(&mark);
        title = match name {
            Some(name) => {
                desc.push(host);
                name.to_owned()
            }
            None => host,
        };
    }
    if rel == "episode"
        && let Some(n) = link.position
    {
        title = format!(r#"<span class="ep-no">{n:02}</span> {title}"#);
    }
    // A link's role often just restates its site ("allmusic", "IMDb").
    let squash = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    if let Some(role) = link
        .character
        .as_ref()
        .or(link.role.as_ref())
        .filter(|_| !matches!(rel, "release_group" | "store_release"))
        .filter(|role| rel != "url" || !squash(&link.title).contains(&squash(role)))
    {
        desc.push(esc(role))
    }
    if let Some(date) = &link.date
        && !matches!(rel, "track" | "store_track")
    {
        desc.push(esc(date))
    }
    if !link.credits.is_empty() && !matches!(rel, "store_release" | "artist_credit") {
        let text = link
            .credits
            .iter()
            .map(|c| format!("{}{}", c.name, c.join_phrase))
            .collect::<String>();
        desc.push(esc(&text));
    }
    if matches!(
        rel,
        "cour" | "placement" | "episode" | "franchise" | "entry_title"
    ) {
        for p in &link.placements {
            desc.push(format!(
                "{} S{:02} E{}",
                esc(ui::provider(&p.scheme)),
                p.season,
                esc(&p.episode)
            ))
        }
    }
    let source = link.source.as_deref().filter(|_| {
        album || matches!(rel, "store_track" | "entry_title" | "similar" | "top_track")
    });
    if let Some(n) = link.medium.filter(|n| *n > 1) {
        desc.insert(0, format!("Disc {n}"))
    }
    write!(
        line,
        "<span class=\"item-info\"><b>{title}</b><small>{}",
        desc.join(" · ")
    )
    .unwrap();
    let recommendations = (!link.recommendation_sources.is_empty()).then(|| {
        link.recommendation_sources
            .iter()
            .map(|r| format!("{} #{}", ui::provider(&r.provider), r.rank))
            .collect::<Vec<_>>()
            .join(" · ")
    });
    if let Some(source) = similar_sources
        .or(recommendations.as_deref())
        .or_else(|| source.map(ui::provider))
    {
        if !desc.is_empty() && !matches!(rel, "store_release" | "release_group" | "editions") {
            line.push_str(" · ");
        }
        write!(line, r#"<span class="origin">{}</span>"#, esc(source)).unwrap();
    }
    line.push_str("</small>");
    if rel == "episode"
        && let Some(s) = &link.overview
    {
        line.push_str(&format!(r#"<span class="episode-copy">{}</span>"#, esc(s)));
    }
    line.push_str("</span>");
    if let Some(ms) = link.duration_ms {
        write!(
            line,
            "<time>{}</time>",
            if rel == "episode" {
                time((ms / 60_000) as i32)
            } else {
                duration(ms)
            }
        )
        .unwrap();
    }
    if let Some(href) = url {
        if let Some(target) = link.target.as_ref().filter(|t| {
            t.kind == "video" && t.scheme == "youtube" && crate::movies::video::valid_id(&t.value)
        }) {
            return format!(
                r#"<li><a href="{href}" target="_blank" rel="noopener noreferrer" data-video-id="{}" data-video-title="{}">{line}{}</a></li>"#,
                target.value,
                esc(&link.title),
                icon("play")
            );
        }
        let attr = if is_external {
            r#"target="_blank" rel="noopener noreferrer""#
        } else {
            ""
        };
        format!(
            r#"<li><a href="{href}" {attr}>{line}{}</a></li>"#,
            icon(if is_external { "launch" } else { "right" })
        )
    } else {
        format!("<li><div>{line}</div></li>")
    }
}

type Shelf<'a> = BTreeMap<&'a str, Vec<&'a Link>>;

// Preserve separate provider observations in the API and graph. The visible
// artist list has a single row per verified entity, with all provider ranks.
fn similar_rows(links: &mut Vec<Link>) -> BTreeMap<Uuid, String> {
    let mut groups: BTreeMap<Uuid, BTreeMap<String, i32>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut fallback = BTreeMap::new();
    links.retain(|link| {
        if link.relation != "similar" {
            return true;
        }
        let Some(source) = link.source.as_deref() else {
            return true;
        };
        let pos = fallback.entry(source.to_owned()).or_insert(0);
        *pos += 1;
        let rank = link.position.filter(|n| *n > 0).unwrap_or(*pos);
        let Some(id) = link.entity_id else {
            return true;
        };
        let previous = groups
            .entry(id)
            .or_default()
            .entry(source.to_owned())
            .or_insert(rank);
        *previous = (*previous).min(rank);
        seen.insert(id)
    });
    groups
        .into_iter()
        .map(|(id, providers)| {
            let mut providers: Vec<_> = providers.into_iter().collect();
            providers.sort_by_key(|(_, rank)| *rank);
            let labels = providers
                .iter()
                .map(|(name, n)| format!("{} #{n}", ui::provider(name)))
                .collect::<Vec<_>>()
                .join(" · ");
            (id, labels)
        })
        .collect()
}

fn shelves<'a>(links: &'a [Link], kind: &str) -> Shelf<'a> {
    let mut groups = Shelf::new();
    for link in links {
        let rel = &*link.relation;
        if !rel.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            continue;
        }
        groups.entry(rel).or_default().push(link);
    }
    for (key, items) in &mut groups {
        match *key {
            "season" => items.sort_by_key(|l| (l.position == Some(0), l.position)),
            "track" | "store_track" => items.sort_by_key(|l| (l.medium, l.position)),
            "episode" if kind.ends_with("season") => items.sort_by_key(|l| l.position),
            _ => {}
        }
    }
    groups
}

fn is_album(key: &str) -> bool {
    matches!(
        key,
        "albums"
            | "singles"
            | "collections"
            | "eps"
            | "live"
            | "soundtracks"
            | "remixes"
            | "editions"
    )
}

// Include published children even when the provider's embedded list omitted
// them (e.g. a direct episode lookup, or a release beyond its first results).
pub(super) fn supplement(links: &mut Vec<Link>, kind: &str, nodes: &[Node]) {
    let present: BTreeSet<_> = links.iter().filter_map(|l| l.entity_id).collect();
    for node in nodes
        .iter()
        .filter(|n| n.depth > 0 && !present.contains(&n.id))
    {
        let rel = match (kind, node.kind.as_str()) {
            ("artist", "recording") => "recordings",
            ("artist", "work") => "works",
            ("release_group", "release") => "release",
            ("recording", "work") => "work",
            ("tv" | "anime", "season" | "anime_season") => "season",
            ("season" | "anime_season", "episode" | "anime_episode") if node.depth == 1 => {
                "episode"
            }
            _ => continue,
        };
        let position = match node.detail.as_deref() {
            Some(Detail::Episode(e) | Detail::AnimeEpisode(e)) => Some(e.episode),
            Some(Detail::Season(s) | Detail::AnimeSeason(s)) => Some(s.number),
            _ => None,
        };
        links.push(Link {
            relation: rel.into(),
            source: node.musicbrainz.as_ref().map(|_| "musicbrainz".to_owned()),
            entity_id: Some(node.id),
            title: node.title.clone(),
            date: node.date.clone(),
            position,
            role: node.detail.as_deref().and_then(summary),
            ..Default::default()
        });
    }
}

struct Context<'a> {
    similar: BTreeMap<Uuid, String>,
    order: &'a [SeasonRange],
    nodes: BTreeMap<Uuid, &'a Node>,
    known: BTreeSet<Uuid>,
    releases: BTreeMap<Uuid, catalog::discography::DiscographyItem>,
}

impl Context<'_> {
    fn list(&self, parent: Uuid, key: &str, items: &[&Link]) -> String {
        let layout = match key {
            "cast" | "guest_stars" => "faces",
            "track" | "store_track" | "episode" | "placement" => "tracks",
            "season" => "seasons",
            "studio" | "network" => "logos",
            key if is_album(key) => "records",
            _ => "pairs",
        };
        let mut html = format!(r#"<ul class="items {layout}">"#);
        for &l in items {
            let node = l.entity_id.and_then(|id| self.nodes.get(&id));
            let art = node.and_then(|n| {
                n.cover().or_else(|| {
                    if n.kind != "recording" && n.kind != "work" {
                        return None;
                    }
                    n.path
                        .iter()
                        .rev()
                        .filter_map(|id| self.nodes.get(id))
                        .filter(|p| matches!(p.kind.as_str(), "release" | "release_group"))
                        .find_map(|p| p.cover())
                })
            });
            if is_album(key)
                && let Some(group) = l.entity_id.and_then(|id| self.releases.get(&id))
            {
                html.push_str(&discography::card(group, art));
            } else if matches!(key, "studio" | "network") {
                html.push_str(&studios::tile(l));
            } else if key == "season"
                && let Some(url) = href(l, parent, &self.known)
            {
                let part = self.order.iter().find(|p| Some(p.season) == l.position);
                let year = l
                    .date
                    .as_deref()
                    .or_else(|| part?.date.as_deref())
                    .and_then(|d| d.get(..4))
                    .map(esc);
                let count = if let Some(part) = part {
                    Some(plural(part.episode_count(), "episode"))
                } else {
                    node.and_then(|n| n.detail.as_deref()).and_then(summary)
                };
                let meta = [year, count]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ");
                let cover = part
                    .and_then(|p| preview(p.poster.as_deref()?))
                    .or(art)
                    .or_else(|| link_image(l))
                    .or_else(|| self.nodes.get(&parent)?.cover());
                write!(
                    html,
                    r#"<li><a href="{url}">{}<span><b>{}</b><small>{meta}</small></span></a></li>"#,
                    poster(cover.as_deref(), "season", true),
                    esc(&l.title)
                )
                .unwrap();
            } else {
                let label = if key == "similar" {
                    l.entity_id
                        .and_then(|id| self.similar.get(&id))
                        .map(String::as_str)
                } else {
                    None
                };
                html.push_str(&row_html(l, parent, &self.known, art, label));
            }
        }
        html + "</ul>"
    }
}

// Keep alternate provider seasons navigable without inserting their episode
// rows into the series overview or assuming their numbering matches TMDB.
fn provider_seasons(
    links: &mut Vec<Link>,
    view: &View,
    order: &[SeasonRange],
) -> Result<String, ApiError> {
    // Alternate orders stay on this record, so keep the selected text
    // language even when the episode list uses the English edition.
    let lang = view.requested_language()?;
    let mut seasons = BTreeMap::<(String, i32), Vec<Link>>::new();
    let mut names = BTreeMap::new();
    for link in links.iter().filter(|l| l.relation == "franchise") {
        if let Some(aid) = link
            .external_ids
            .get("anidb")
            .filter(|s| catalog::lookup::positive(s))
        {
            let name = link.titles.get("en").unwrap_or(&link.title);
            names.insert(format!("anidb_{aid}"), format!("AniDB · {name}"));
        }
    }
    links.retain(|l| {
        if !matches!(l.relation.as_str(), "episode" | "placement") {
            return true;
        }
        if l.source.as_deref() != Some("thexem")
            && l.entity_id.is_some()
            && let Some(place) = l
                .placements
                .iter()
                .find(|p| Some(&p.scheme) == l.source.as_ref())
            && place
                .scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            let mut item = l.clone();
            item.position = place.episode.parse().ok();
            item.relation = "episode".into();
            let scheme = l
                .external_ids
                .get("anidb_parent")
                .map(|aid| format!("anidb_{aid}"))
                .filter(|k| names.contains_key(k))
                .unwrap_or_else(|| place.scheme.clone());
            seasons
                .entry((scheme, place.season))
                .or_default()
                .push(item);
        }
        false
    });
    let label = |key: &str| {
        names
            .get(key)
            .map(|name| esc(name))
            .unwrap_or_else(|| esc(ui::provider(key)))
    };
    if let (Some(key), Some(n)) = (&view.order, view.season) {
        let rows = seasons.remove(&(key.clone(), n)).ok_or_else(invalid)?;
        *links = rows;
        links.sort_by_key(|l| l.position);
        return Ok(format!(
            r##"<a class="edition" href="?{}#details">{} All seasons</a><h2>{} · Season {n}</h2>"##,
            super::language::query(lang).trim_end_matches("&amp;"),
            icon("left"),
            label(key)
        ));
    }
    let original = links
        .iter()
        .position(|l| l.relation == "source_season")
        .and_then(|i| links.remove(i).entity_id);
    if seasons.is_empty() && original.is_none() {
        return Ok(String::new());
    }
    let has_seasons = links.iter().any(|l| l.relation == "season");
    let mut out = String::from(if has_seasons {
        r#"<details class="relation"><summary>Other episode orders"#
    } else {
        r#"<details class="relation" open><summary>Seasons"#
    });
    write!(
        out,
        r#"{}</summary><nav class="tabs" aria-label="Provider seasons">"#,
        icon("right")
    )
    .unwrap();
    if let Some(id) = original {
        write!(
            out,
            r#"<a href="/catalog/{id}?order=tmdb">TMDB · Season 1<small>{}</small></a>"#,
            order.last().unwrap().last_episode
        )
        .unwrap();
    }
    for ((source, n), rows) in seasons {
        let name = if n == 0 {
            "Specials".to_owned()
        } else {
            format!("Season {n}")
        };
        write!(out,r##"<a href="?{}order={source}&amp;season={n}#details">{} · {name}<small>{}</small></a>"##,super::language::query(lang),label(&source),rows.len()).unwrap();
    }
    Ok(out + "</nav></details>")
}

/// Returns the section shortcuts separately so the page can place them in its record bar.
pub(super) async fn connections(
    pool: &PgPool,
    r: Option<&Record>,
    node: &Node,
    view: &View,
    nodes: &[Node],
) -> Result<(String, String, Vec<String>), ApiError> {
    let kind = node.kind.as_str();
    let lang = r.map_or("en-US", |r| &r.language);
    let mut snapshot = crate::archive::catalog::scope(pool, &[node.id])
        .await
        .map_err(ApiError::unavailable)?;
    let mut links = sqlx::query_scalar::<_,Json<Vec<Link>>>(
        "SELECT links FROM projection WHERE entity_id=$1
           ORDER BY (language=$2) DESC,(language='und') DESC,(language='en-US') DESC,language LIMIT 1")
        .bind(node.id).bind(lang).fetch_optional(&mut *snapshot).await.map_err(ApiError::unavailable)?
        .map(|r|r.0).unwrap_or_default();
    drop(snapshot);
    supplement(&mut links, kind, nodes);
    if kind == "recording"
        && let Some(matches) = catalog::recordings::matches(pool, node.id)
            .await
            .map_err(ApiError::unavailable)?
    {
        for item in matches {
            let reason = if item.shared_isrc {
                "ISRC, artist and duration"
            } else {
                "title, artist and duration"
            };
            links.push(Link {
                relation: "other_recording".into(),
                entity_id: Some(item.id),
                title: item.title,
                role: Some(format!(
                    "{} · {} · Evidence {}/100",
                    ui::provider(&item.provider),
                    reason,
                    item.confidence
                )),
                duration_ms: Some(item.duration_ms),
                ..Default::default()
            });
        }
    }
    if let Some(part) = view.range.as_ref().filter(|_| kind == "anime_season") {
        links.retain_mut(|l| {
            if l.relation != "episode" {
                return true;
            }
            let Some(n) = l.position.filter(|n| part.contains(*n)) else {
                return false;
            };
            l.position = Some(n - part.first_episode + 1);
            true
        });
    }
    let order = match r.map(|r| &r.detail) {
        Some(Detail::Anime(series)) => series.season_order.as_slice(),
        _ => &[],
    };
    let series = matches!(kind, "tv" | "anime");
    let orders = if series {
        provider_seasons(&mut links, view, order)?
    } else {
        String::new()
    };
    // The filmography already shows these titles; this is their ranking for clients.
    links.retain(|l| l.relation != "known_for");
    let ids: Vec<_> = links.iter().filter_map(|l| l.entity_id).collect();
    let known: Vec<Uuid> =
        sqlx::query_scalar("SELECT DISTINCT entity_id FROM projection WHERE entity_id=ANY($1)")
            .bind(ids)
            .fetch_all(pool)
            .await
            .map_err(ApiError::unavailable)?;
    let known = known.into_iter().collect();
    let releases = if kind == "artist" {
        links.extend(youtube::artist_matches(pool, node.id).await?);
        discography::collect(pool, node.id, &mut links, &known).await?
    } else {
        BTreeMap::new()
    };
    let ctx = Context {
        similar: similar_rows(&mut links),
        order,
        releases,
        nodes: nodes.iter().map(|n| (n.id, n)).collect(),
        known,
    };
    let mut groups = shelves(&links, kind);
    let mut out = String::from(r#"<section class="connections" id="connections">"#);
    let mut track_count = 0;
    let mut providers = Vec::new();
    if matches!(kind, "release_group" | "release") {
        let artist = tracks::artist(nodes, view.from);
        let album =
            tracks::overview(pool, node.id, artist, &links, view.track_source.as_deref()).await?;
        out.push_str(&album.html);
        track_count = album.count;
        providers = album.providers;
        for key in ["track", "store_track", "release"] {
            groups.remove(key);
        }
    }
    let priority = [
        "season",
        "track",
        "store_track",
        "albums",
        "eps",
        "singles",
        "collections",
        "live",
        "soundtracks",
        "remixes",
        "release",
        "editions",
        "video",
        "top_track",
        "recordings",
        "works",
        "episode",
        "work",
        "member",
        "filmography",
        "artist_credit",
        "cast",
        "guest_stars",
        "crew",
        "recommendation",
    ];
    let mut names: Vec<_> = groups.keys().copied().collect();
    names.sort_by_key(|key| priority.iter().position(|k| k == key).unwrap_or(100));
    if group(kind) == "music" {
        for key in ["release", "recordings", "works", "work", "recording"] {
            if let Some(items) = groups.get_mut(key) {
                items.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.title.cmp(&b.title)));
            }
        }
    }
    if !groups.contains_key("season") {
        out.push_str(&orders);
    }
    let count = |key: &str, items: &[&Link]| {
        if key == "season" && items.len() > 1 && items.iter().any(|l| l.position == Some(0)) {
            format!("{} + specials", items.len() - 1)
        } else {
            items.len().to_string()
        }
    };
    let mut shortcuts = String::new();
    if names.len() + usize::from(track_count > 0) > 1 {
        shortcuts
            .push_str(r#"<nav class="dock-jump" aria-label="On this page"><div class="tabs">"#);
        if track_count > 0 {
            write!(
                shortcuts,
                r##"<a href="#rel-track">Tracks<small>{track_count}</small></a>"##
            )
            .unwrap();
        }
        for key in &names {
            write!(
                shortcuts,
                r##"<a href="#rel-{key}">{}<small>{}</small></a>"##,
                label_for(key, kind),
                count(key, &groups[key])
            )
            .unwrap();
        }
        shortcuts.push_str("</div></nav>");
    }
    if kind == "artist" && names.iter().any(|key| is_album(key)) {
        out.push_str(&discography::controls(node.id, &ctx.releases));
        out.push_str(r#"<div class="discography js-only"><label class="search">"#);
        out.push_str(&icon("search"));
        out.push_str(r#"<input type="search" aria-label="Filter discography" placeholder="Filter discography…" maxlength="160"></label><select aria-label="Filter releases by source"><option value="">All providers</option></select><output aria-live="polite"></output></div>"#);
    }
    for (i, key) in names.into_iter().enumerate() {
        let items = &groups[key];
        let show = (i == 0 && !series)
            || is_album(key)
            || matches!(
                key,
                "season"
                    | "episode"
                    | "track"
                    | "store_track"
                    | "release"
                    | "member"
                    | "top_track"
                    | "recordings"
                    | "works"
                    | "editions"
            )
            || view.relation.as_deref() == Some(key)
            || (!series && items.len() <= 12);
        let label = if key == "season" && !order.is_empty() {
            "Seasons · TheXEM".to_owned()
        } else {
            label_for(key, kind)
        };
        let map = if key == "similar" && super::graph::has(&node.kind) {
            format!(
                r#"<a class="section-map" href="/catalog/{}/graph?only={key}">{}Map</a>"#,
                node.musicbrainz
                    .as_deref()
                    .and_then(|v| v.parse::<Uuid>().ok())
                    .unwrap_or(node.id),
                icon("graph")
            )
        } else {
            String::new()
        };
        write!(out,r#"<details class="relation" id="rel-{key}"{}><summary>{label}<small>{}</small>{map}{}</summary>{}</details>"#,if show{" open"}else{""},count(key,items),icon("right"),ctx.list(node.id,key,items)).unwrap();
        if key == "season" {
            out.push_str(&orders);
        }
    }
    Ok((shortcuts, out + "</section>", providers))
}
