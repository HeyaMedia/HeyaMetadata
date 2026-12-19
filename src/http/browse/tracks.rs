//! The album view reads only published lists and keeps each track's actual
//! parent for navigation and verified, on-demand recording lookups.
use super::*;
use crate::catalog::{
    discography,
    model::Link,
    tracklist::{self, Entry, Row},
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn artist(nodes: &[data::Node], from: Option<Uuid>) -> Option<Uuid> {
    nodes
        .iter()
        .filter(|n| n.depth < 0 && n.kind == "artist")
        .min_by_key(|n| Some(n.id) != from)
        .map(|n| n.id)
        .or(from)
}

async fn group(
    pool: &PgPool,
    artist: Option<Uuid>,
    id: Uuid,
) -> Result<Option<discography::DiscographyItem>, ApiError> {
    let Some(artist) = artist else {
        return Ok(None);
    };
    Ok(discography::read(pool, artist)
        .await
        .map_err(ApiError::unavailable)?
        .and_then(|d| {
            d.items
                .into_iter()
                .find(|item| item.versions.iter().any(|l| l.entity_id == Some(id)))
        }))
}

fn order(provider: &str) -> (u8, &str) {
    (
        match provider {
            "musicbrainz" => 0,
            "deezer" => 1,
            "apple" => 2,
            _ => 3,
        },
        provider,
    )
}

fn entries(row: &Row) -> impl Iterator<Item = &Entry> {
    std::iter::once(&row.primary).chain(&row.others)
}

fn path(entry: &Entry) -> Option<String> {
    Some(format!(
        "/catalog/{}?from={}",
        entry.link.entity_id?, entry.album
    ))
}

fn external(entry: &Entry) -> Option<String> {
    let target = entry.link.target.as_ref()?;
    let id = &target.value;
    match target.scheme.as_str() {
        "musicbrainz" => Some(format!(
            "https://musicbrainz.org/recording/{}",
            catalog::music::mbid(id)?
        )),
        "apple" if catalog::lookup::positive(id) => {
            Some(format!("https://music.apple.com/song/{id}"))
        }
        "deezer" if catalog::lookup::positive(id) => {
            Some(format!("https://www.deezer.com/track/{id}"))
        }
        "spotify" if catalog::optional::spotify_id(id) => {
            Some(format!("https://open.spotify.com/track/{id}"))
        }
        "tidal" if catalog::lookup::positive(id) => {
            Some(format!("https://tidal.com/browse/track/{id}"))
        }
        _ => None,
    }
}

#[derive(serde::Serialize)]
pub(super) struct Play {
    pub title: String,
    pub artist: String,
    pub href: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_href: Option<String>,
    pub youtube: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

fn choose<'a>(choices: &[&'a Entry], preferred: Option<&str>) -> &'a Entry {
    choices
        .iter()
        .copied()
        .find(|e| preferred == Some(e.provider()))
        .unwrap_or(choices[0])
}

fn play(
    choices: &[&Entry],
    shown: &Entry,
    album_credit: Option<&str>,
    artist_id: Option<Uuid>,
) -> Option<Play> {
    // All display languages share the strongest available recording identity.
    let anchor = choices
        .iter()
        .filter(|e| e.link.entity_id.is_some())
        .min_by_key(|e| order(e.provider()))?;
    let youtube = format!(
        "/catalog/{}/youtube/{}",
        anchor.album, anchor.link.entity_id?
    );
    let preview = choices
        .iter()
        .find(|e| e.provider() == "deezer")
        .and_then(|e| {
            Some(format!(
                "/catalog/{}/preview/{}",
                e.album, e.link.entity_id?
            ))
        });
    let artist = if shown.link.credits.is_empty() {
        album_credit.unwrap_or_default().into()
    } else {
        shown
            .link
            .credits
            .iter()
            .map(|c| format!("{}{}", c.name, c.join_phrase))
            .collect::<String>()
    };
    let performer = shown
        .artist
        .or_else(|| choices.iter().find_map(|e| e.artist))
        .or_else(|| {
            artist_id.filter(|_| {
                shown.link.credits.first().is_none_or(|c| {
                    album_credit.is_some_and(|name| name.eq_ignore_ascii_case(&c.name))
                })
            })
        });
    Some(Play {
        title: shown.link.title.clone(),
        artist,
        href: path(shown).or_else(|| path(anchor))?,
        artist_href: performer.map(|id| format!("/catalog/{id}")),
        youtube,
        preview,
    })
}

fn render(
    rows: &[Row],
    preferred: Option<&str>,
    album_credit: Option<&str>,
    artist_id: Option<Uuid>,
) -> (String, Vec<String>) {
    let mut providers = BTreeMap::new();
    let mut discs = BTreeSet::new();
    for row in rows {
        discs.insert(row.primary.link.medium.unwrap_or(1));
        for entry in entries(row).filter(|e| e.link.entity_id.is_some()) {
            *providers.entry(order(entry.provider())).or_insert(0) += 1;
        }
    }
    let mut out = format!(
        r#"<section class="tracklist" id="rel-track"><div class="track-head"><h2>Tracks <small>{}</small></h2><div class="track-key">"#,
        rows.len()
    );
    let sources = providers.keys().map(|(_, s)| s.to_string()).collect();
    for ((_, provider), n) in providers {
        let name = esc(ui::provider(provider));
        write!(
            out,
            r#"<span title="{n} of {} tracks">{}{name}</span>"#,
            rows.len(),
            ui::mark(provider)
        )
        .unwrap();
    }
    out.push_str("</div></div><ol class=\"album-tracks\">");
    let mut disc = None;
    for row in rows {
        let link = &row.primary.link;
        let medium = link.medium.unwrap_or(1);
        if discs.len() > 1 && disc != Some(medium) {
            write!(out, r#"<li class="disc">Disc {medium}</li>"#).unwrap();
            disc = Some(medium);
        }
        let mut choices = entries(row).collect::<Vec<_>>();
        choices.sort_by_key(|e| order(e.provider()));
        let shown = choose(&choices, preferred);
        let playback = play(&choices, shown, album_credit, artist_id);
        let other = choices.iter().find(|e| {
            discography::eastern(&e.link.title) != discography::eastern(&shown.link.title)
        });
        let number = link
            .track_number
            .clone()
            .or_else(|| link.position.map(|p| p.to_string()))
            .unwrap_or_default();
        let name = esc(&shown.link.title);
        let mut text = format!(
            r#"<span class="track-no">{}</span><span class="song-name"><b dir="auto">{name}</b>"#,
            esc(&number)
        );
        if let Some(alt) = other {
            write!(
                text,
                r#"<small dir="auto">{}</small>"#,
                esc(&alt.link.title)
            )
            .unwrap();
        }
        let credit = playback
            .as_ref()
            .map(|p| p.artist.as_str())
            .unwrap_or_default();
        if !credit.is_empty() && !album_credit.is_some_and(|s| s.eq_ignore_ascii_case(credit)) {
            write!(text, r#"<small class="performer">{}</small>"#, esc(credit)).unwrap();
        }
        text.push_str("</span>");
        write!(out, r#"<li data-title-source="{}">"#, esc(shown.provider())).unwrap();
        if let Some(href) = playback.as_ref().map(|p| &p.href) {
            write!(out, r#"<a class="song" href="{href}">{text}</a>"#).unwrap();
        } else {
            write!(out, r#"<span class="song">{text}</span>"#).unwrap();
        }
        out.push_str(r#"<span class="track-services">"#);
        if let Some(p) = &playback {
            let preview = p
                .preview
                .as_ref()
                .map(|url| format!(r#" data-preview="{url}""#))
                .unwrap_or_default();
            let artist_href = p
                .artist_href
                .as_ref()
                .map(|href| format!(r#" data-artist-href="{href}""#))
                .unwrap_or_default();
            write!(out,r#"<button type="button" class="track-preview js-only" data-youtube="{}"{preview} data-title="{name}" data-artist="{}" data-href="{}"{artist_href} aria-label="Play {name}" title="Play {name}">{}</button>"#,p.youtube,esc(&p.artist),p.href,icon("play")).unwrap();
        }
        for entry in &choices {
            if let Some(href) = external(entry) {
                let label = format!(
                    "{} · {}",
                    esc(ui::provider(entry.provider())),
                    esc(&entry.link.title)
                );
                write!(
                    out,
                    r#"<a href="{href}" target="_blank" rel="noopener noreferrer" title="{label}" aria-label="{label}">{}</a>"#,
                    ui::mark(entry.provider())
                )
                .unwrap();
            }
        }
        out.push_str("</span>");
        let time = shown
            .link
            .duration_ms
            .or(link.duration_ms)
            .filter(|ms| *ms > 0)
            .map(duration)
            .unwrap_or_default();
        write!(out, r#"<span class="length">{time}</span></li>"#).unwrap();
    }
    (out + "</ol></section>", sources)
}

pub(super) struct Overview {
    pub html: String,
    pub count: usize,
    pub providers: Vec<String>,
}

async fn album_rows(
    pool: &PgPool,
    id: Uuid,
    artist: Option<Uuid>,
    links: &[Link],
) -> Result<Vec<Row>, ApiError> {
    let mut albums = group(pool, artist, id)
        .await?
        .map(|g| g.track_lists)
        .unwrap_or_default();
    albums.push(id);
    albums.extend(
        links
            .iter()
            .filter(|l| l.relation == "release")
            .filter_map(|l| l.entity_id),
    );
    tracklist::read(pool, id, &albums)
        .await
        .map_err(ApiError::unavailable)
}

#[derive(serde::Serialize)]
pub(super) struct Playlist {
    tracks: Vec<Play>,
}

pub(super) struct Source {
    pub provider: String,
    pub entity: Option<Uuid>,
    pub album: Uuid,
    pub external: Option<String>,
}

pub(super) struct Song {
    pub play: Option<Play>,
    pub sources: Vec<Source>,
}

/// A share link can point at a recording reference before its own details
/// arrive. Use an actual track-list edge, never an arbitrary referring album.
pub(super) async fn song(
    pool: &PgPool,
    id: Uuid,
    from: Option<Uuid>,
    nodes: &[data::Node],
) -> Result<Option<Song>, ApiError> {
    let albums: Vec<Uuid> = if crate::archive::catalog_enabled() {
        sqlx::query_scalar(
            "SELECT d.source FROM dependency d JOIN entity e ON e.id=d.source
             WHERE d.target=$1 AND e.kind='release' AND NOT e.retired",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?
    } else {
        Vec::new()
    };
    let mut tx = crate::archive::catalog::scope(pool, &albums)
        .await
        .map_err(ApiError::unavailable)?;
    let parent: Option<(Uuid, sqlx::types::Json<Vec<Link>>)> = sqlx::query_as(
        "SELECT p.entity_id,p.links FROM dependency d
         JOIN entity album ON album.id=d.source AND album.kind='release' AND NOT album.retired
         JOIN entity track ON track.id=d.target AND track.kind='recording' AND NOT track.retired
         JOIN projection p ON p.entity_id=album.id AND p.language='und'
         WHERE d.target=$1 AND EXISTS (SELECT FROM jsonb_array_elements(p.links) l
             WHERE l->>'relation' IN ('track','store_track') AND l->>'entity_id'=$1::text)
         ORDER BY (p.entity_id=$2) DESC,p.entity_id LIMIT 1",
    )
    .bind(id)
    .bind(from)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    drop(tx);
    let Some((parent, sqlx::types::Json(links))) = parent else {
        return Ok(None);
    };
    let credit = links.iter().find(|l| l.relation == "artist_credit");
    let mut artist_id = credit.and_then(|l| l.entity_id).or_else(|| {
        nodes
            .iter()
            .find(|n| n.kind == "artist" && n.depth < 0 && n.path.contains(&parent))
            .map(|n| n.id)
    });
    if artist_id.is_none() {
        artist_id = sqlx::query_scalar(
            "SELECT e.id FROM dependency d JOIN entity e ON e.id=d.source AND NOT e.retired
             WHERE d.target=$1 AND e.kind='artist' ORDER BY e.id LIMIT 1",
        )
        .bind(parent)
        .fetch_optional(pool)
        .await
        .map_err(ApiError::unavailable)?;
    }
    let mut rows = album_rows(pool, parent, artist_id, &links).await?;
    let belongs =
        |row: &Row| entries(row).any(|e| e.album == parent && e.link.entity_id == Some(id));
    // A group can contain several pressings from the same provider. Preserve
    // the selected pressing even when a sibling won the normal badge slot.
    if !rows.iter().any(belongs) {
        rows = tracklist::read(pool, parent, &[parent])
            .await
            .map_err(ApiError::unavailable)?;
    }
    let Some(row) = rows.iter().find(|r| belongs(r)) else {
        return Ok(None);
    };
    let choices = entries(row).collect::<Vec<_>>();
    let Some(current) = choices
        .iter()
        .find(|e| e.album == parent && e.link.entity_id == Some(id))
    else {
        return Ok(None);
    };
    let playback = play(
        &choices,
        current,
        credit.map(|l| l.title.as_str()),
        artist_id,
    );
    let mut sources = choices
        .into_iter()
        .map(|e| Source {
            provider: e.provider().to_owned(),
            entity: e.link.entity_id,
            album: e.album,
            external: external(e),
        })
        .collect::<Vec<_>>();
    // Keep the requested edition first for album art and source links.
    // Playback above still uses the shared MusicBrainz-first cache key.
    sources.sort_by(|a, b| {
        (a.entity != Some(id), order(&a.provider)).cmp(&(b.entity != Some(id), order(&b.provider)))
    });
    Ok(Some(Song {
        play: playback,
        sources,
    }))
}

// Building a queue performs no remote lookups. The client only resolves the
// current song and enough upcoming candidates to fill its three video slots.
pub(super) async fn queue(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Query(view): Query<record::View>,
) -> Result<axum::Json<Playlist>, ApiError> {
    let mut tx = crate::archive::catalog::scope(&pool, &[id])
        .await
        .map_err(ApiError::unavailable)?;
    let (kind,title,sqlx::types::Json(mut links)):(String,String,sqlx::types::Json<Vec<Link>>)=sqlx::query_as(
        "SELECT e.kind,p.body->>'title',p.links FROM entity e JOIN projection p ON e.id=p.entity_id
           WHERE e.id=$1 AND NOT e.retired AND p.language='und' AND e.kind IN ('artist','release','release_group')"
    ).bind(id).fetch_optional(&mut *tx).await.map_err(ApiError::unavailable)?
        .ok_or_else(||ApiError::new(StatusCode::NOT_FOUND,"not_cached"))?;
    drop(tx);
    let is_artist = kind == "artist";
    let rows = if is_artist {
        let releases = discography::read(&pool, id)
            .await
            .map_err(ApiError::unavailable)?
            .map(|d| d.items)
            .unwrap_or_default();
        let groups = releases
            .iter()
            .map(|g| g.track_lists.as_slice())
            .collect::<Vec<_>>();
        tracklist::read_groups(&pool, Uuid::nil(), &groups)
            .await
            .map_err(ApiError::unavailable)?
    } else {
        let nodes = data::family(&pool, id)
            .await
            .map_err(ApiError::unavailable)?;
        sections::supplement(&mut links, &kind, &nodes);
        album_rows(&pool, id, artist(&nodes, view.from), &links).await?
    };
    let primary = links.iter().find(|l| l.relation == "artist_credit");
    let artist_id = if is_artist {
        Some(id)
    } else {
        primary.and_then(|l| l.entity_id)
    };
    let credit = if is_artist {
        Some(title.as_str())
    } else {
        primary.map(|l| l.title.as_str())
    };
    let mut seen = BTreeSet::new();
    let mut tracks = Vec::new();
    for row in &rows {
        let mut choices = entries(row).collect::<Vec<_>>();
        choices.sort_by_key(|e| order(e.provider()));
        if is_artist {
            let duplicate = choices
                .iter()
                .filter_map(|e| e.link.entity_id)
                .any(|id| seen.contains(&id));
            seen.extend(choices.iter().filter_map(|e| e.link.entity_id));
            if duplicate {
                continue;
            }
        }
        let shown = choose(&choices, view.track_source.as_deref());
        if let Some(item) = play(&choices, shown, credit, artist_id) {
            tracks.push(item);
        }
    }
    if is_artist {
        for l in links.iter().filter(|l| l.relation == "top_track") {
            if let Some(target) = l.entity_id.filter(|v| seen.insert(*v)) {
                tracks.push(Play {
                    title: l.title.clone(),
                    artist: title.clone(),
                    href: format!("/catalog/{target}?from={id}"),
                    artist_href: Some(format!("/catalog/{id}")),
                    youtube: format!("/catalog/{id}/youtube/{target}"),
                    preview: None,
                });
            }
        }
    }
    Ok(axum::Json(Playlist { tracks }))
}

pub(super) async fn overview(
    pool: &PgPool,
    id: Uuid,
    artist: Option<Uuid>,
    links: &[Link],
    preferred: Option<&str>,
) -> Result<Overview, ApiError> {
    let rows = album_rows(pool, id, artist, links).await?;
    let (mut out, providers) = if rows.is_empty() {
        (String::new(), Vec::new())
    } else {
        let mut credits = links.iter().filter(|l| l.relation == "artist_credit");
        let solo = credits.next().filter(|_| credits.next().is_none());
        render(
            &rows,
            preferred,
            solo.map(|l| l.title.as_str()),
            solo.and_then(|l| l.entity_id),
        )
    };
    // A cold album may request one edition. A warm list never silently
    // starts fetching every remaining provider or pressing.
    if links.iter().any(|l| l.relation == "release")
        && !rows
            .iter()
            .flat_map(entries)
            .any(|e| e.provider() == "musicbrainz")
    {
        let targets = links
            .iter()
            .filter(|l| l.relation == "release")
            .filter_map(|l| l.entity_id)
            .collect::<Vec<_>>();
        let target: Option<Uuid> = sqlx::query_scalar(
            "SELECT c.entity_id FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired
             WHERE c.entity_id=ANY($1) AND c.kind='release' AND c.scheme='musicbrainz'
               AND NOT EXISTS(SELECT FROM projection WHERE entity_id=c.entity_id)
               AND NOT EXISTS(SELECT FROM source_record s WHERE s.kind=c.kind AND s.provider=c.scheme
                            AND s.external=c.value AND s.state IN ('failed','missing'))
             ORDER BY array_position($1,c.entity_id) LIMIT 1"
        ).bind(targets).fetch_optional(pool).await.map_err(ApiError::unavailable)?;
        if let Some(child) = target {
            out.push_str(&if rows.is_empty() {
                open::button(id, child, "Load tracks", "edition")
            } else {
                open::button(id, child, "Check MusicBrainz tracks", "compare")
            });
        }
    }
    // A group can be published before its MusicBrainz editions. Offer
    // one verified store edition from this artist's combined discography.
    if out.is_empty()
        && !links.is_empty()
        && let Some(parent) = artist
        && let Some(item) = group(pool, Some(parent), id).await?
        && item
            .versions
            .iter()
            .any(|v| v.entity_id == Some(id) && v.relation == "release_group")
    {
        let choices = item
            .versions
            .iter()
            .filter(|v| v.relation == "store_release")
            .filter_map(|v| v.entity_id)
            .collect::<Vec<_>>();
        let target: Option<Uuid> = sqlx::query_scalar(
            "SELECT c.entity_id FROM claim c JOIN entity e ON c.entity_id=e.id AND NOT e.retired
             JOIN dependency d ON d.target=e.id AND d.source=$2
             WHERE c.entity_id=ANY($1) AND c.kind='release' AND c.scheme IN ('deezer','apple')
               AND NOT EXISTS(SELECT FROM projection WHERE entity_id=c.entity_id)
               AND NOT EXISTS(SELECT FROM source_record s WHERE s.kind=c.kind AND s.provider=c.scheme
                            AND s.external=c.value AND s.state IN ('failed','missing'))
             ORDER BY (c.scheme='deezer') DESC, array_position($1,c.entity_id) LIMIT 1"
        ).bind(choices).bind(parent).fetch_optional(pool).await.map_err(ApiError::unavailable)?;
        if let Some(edition) = target {
            out.push_str(&open::button(parent, edition, "Load tracks", "edition"));
        }
    }
    if out.is_empty() && !links.is_empty() {
        changing();
        out.push_str(r#"<p class="lead">No track list is saved for this album yet.</p>"#);
    }
    Ok(Overview {
        html: out,
        count: rows.len(),
        providers,
    })
}

// Keep precise edition IDs and all regional pressings available for inspection
// without asking readers to choose one before seeing their tracks.
pub(super) async fn sources(
    pool: &PgPool,
    node: &data::Node,
    nodes: &[data::Node],
    artist: Option<Uuid>,
) -> Result<String, ApiError> {
    let id = node.id;
    let mut links = group(pool, artist, id)
        .await?
        .map(|g| g.versions)
        .unwrap_or_default();
    let mut tx = crate::archive::catalog::scope(pool, &[id])
        .await
        .map_err(ApiError::unavailable)?;
    let pressings: Vec<sqlx::types::Json<Link>> = sqlx::query_scalar(
        "SELECT l FROM projection p, jsonb_array_elements(p.links) l WHERE p.entity_id=$1
            AND l->>'relation'='release' ORDER BY l->>'date' DESC,l->>'title'",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(ApiError::unavailable)?;
    drop(tx);
    links.extend(pressings.into_iter().map(|r| r.0));
    sections::supplement(&mut links, &node.kind, nodes);
    let mut seen = BTreeSet::from([id]);
    let mut body = String::new();
    for l in links {
        let Some(target) = l.entity_id.filter(|v| seen.insert(*v)) else {
            continue;
        };
        let parent = if l.relation == "release" {
            Some(id)
        } else {
            artist
        };
        let from = parent.map(|p| format!("?from={p}")).unwrap_or_default();
        let source = l.source.as_deref().unwrap_or("musicbrainz");
        let info = [l.role, l.date]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        write!(body,r#"<li><a href="/catalog/{target}{from}">{}<span><b>{}</b><small>{} · {}</small></span>{}</a></li>"#,ui::mark(source),esc(&l.title),esc(ui::provider(source)),esc(&info),icon("right")).unwrap();
    }
    Ok(if body.is_empty() {
        body
    } else {
        format!(r#"<h2>Album sources</h2><ul class="items pairs">{body}</ul>"#)
    })
}
