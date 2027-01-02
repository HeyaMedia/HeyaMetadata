use super::data::Node;
use super::*;
use crate::catalog::model::{Edition, Explanation, Link, Record, SeasonRange};
use axum::response::{IntoResponse, Redirect};
use heya_metadata_api::SourceState;

mod videos;

pub(super) fn redirect(id: Uuid, uri: &axum::http::Uri) -> Redirect {
    Redirect::temporary(&target(id, uri))
}

/// A merged record has moved for good, so search engines move with it.
pub(super) fn moved(id: Uuid, uri: &axum::http::Uri) -> Redirect {
    Redirect::permanent(&target(id, uri))
}

fn target(id: Uuid, uri: &axum::http::Uri) -> String {
    let mut href = format!("/catalog/{id}");
    if let Some(q) = uri.query() {
        href.push('?');
        href.push_str(q);
    }
    href
}

#[derive(Deserialize)]
pub(super) struct View {
    #[serde(alias = "lang")]
    language: Option<String>,
    pub track_source: Option<String>,
    tab: Option<String>,
    video_q: Option<String>,
    pub relation: Option<String>,
    pub order: Option<String>,
    pub season: Option<i32>,
    #[serde(skip)]
    pub range: Option<SeasonRange>,
    pub from: Option<Uuid>,
    #[serde(default)]
    offset: i64,
    /// The country for streaming offers, when the viewer picks one.
    pub region: Option<String>,
}

impl View {
    pub(super) fn requested_language(&self) -> Result<&'static str, ApiError> {
        catalog::lookup::read_locale(self.language.as_deref()).ok_or_else(invalid)
    }
}

fn mapped_range(
    nodes: &[Node],
    detail: &Detail,
    view: &View,
) -> Result<Option<SeasonRange>, ApiError> {
    let order = nodes
        .iter()
        .filter(|n| n.depth < 0)
        .find_map(|n| match &n.detail {
            Some(Detail::Anime(series)) if !series.season_order.is_empty() => {
                Some(&series.season_order)
            }
            _ => None,
        });
    let Some(order) = order else { return Ok(None) };
    let range = match detail {
        Detail::AnimeEpisode(e) if e.season == 1 => order.iter().find(|r| r.contains(e.episode)),
        Detail::AnimeSeason(s) if s.number == 1 && view.order.as_deref() == Some("thexem") => {
            let season = view.season.unwrap_or(1);
            Some(
                order
                    .iter()
                    .find(|r| r.season == season)
                    .ok_or_else(invalid)?,
            )
        }
        _ => None,
    };
    Ok(range.cloned())
}

fn breadcrumb(nodes: &[Node], kind: &str, range: Option<&SeasonRange>, current: &str) -> String {
    let key = group(kind);
    let glyph = GROUPS.iter().find(|g| g.0 == key).map_or("grid", |g| g.2);
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{}Catalogue</a>{}<a href="/catalog?group={key}">{}{}</a>"#,
        icon("catalog"),
        icon("right"),
        icon(glyph),
        group_name(key)
    );
    if let Some(ancestor) = nodes.iter().find(|n| n.depth < 0) {
        for id in ancestor.path.iter().skip(1).rev() {
            if let Some(parent) = nodes.iter().find(|n| n.id == *id) {
                if parent.kind == "anime_season"
                    && let Some(part) = range
                    && part.entity_id != Some(*id)
                {
                    write!(
                        out,
                        r#"{1}<a href="/catalog/{id}?order=thexem&amp;season={0}">Season {0}</a>"#,
                        part.season,
                        icon("right")
                    )
                    .unwrap();
                    continue;
                }
                let title = if matches!(parent.kind.as_str(), "recording" | "release") {
                    label(&parent.kind).into()
                } else {
                    esc(&parent.title)
                };
                write!(
                    out,
                    r#"{0}<a href="/catalog/{id}">{title}</a>"#,
                    icon("right")
                )
                .unwrap();
            }
        }
    }
    write!(
        out,
        r#"{}<span aria-current="page">{}</span></nav>"#,
        icon("right"),
        esc(current)
    )
    .unwrap();
    out
}
fn meta(r: &Record, kind: &str) -> String {
    let episode = kind.ends_with("episode");
    // A season or an episode already names itself in its heading or eyebrow.
    let mut fields = if episode || kind.ends_with("season") {
        Vec::new()
    } else {
        vec![label(kind).to_string()]
    };
    if let Some(d) = &r.date {
        fields.push(esc(&if episode {
            long_date(d)
        } else {
            d.chars().take(4).collect()
        }))
    }
    if !episode && let Some(s) = summary(&r.detail) {
        fields.push(esc(&s))
    }
    if let Detail::Episode(e) | Detail::AnimeEpisode(e) = &r.detail
        && let Some(n) = e.runtime
    {
        fields.push(time(n))
    }
    let scope = genre_scope(kind);
    fields.extend(r.genres.iter().take(3).map(|g| genre_link(scope, g)));
    fields.join("<i></i>")
}
/// 2025-07-18 as 18 Jul 2025. Partial dates stay as they are.
fn long_date(date: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = date.splitn(3, '-');
    match (
        parts.next(),
        parts.next().and_then(|m| m.parse::<usize>().ok()),
        parts.next().and_then(|d| d.parse::<u32>().ok()),
    ) {
        (Some(year), Some(month @ 1..=12), Some(day)) => {
            format!("{day} {} {year}", MONTHS[month - 1])
        }
        _ => date.to_owned(),
    }
}
fn ratings(r: &Record) -> String {
    if r.ratings.is_empty() {
        return String::new();
    }
    // Each score is a ring filled to its share of the scale and coloured by it.
    let mut out = String::from(r#"<div class="ratings">"#);
    for rating in &r.ratings {
        let name = if rating.system == "Internet Movie Database" {
            "IMDb"
        } else {
            &rating.system
        };
        let share = (rating.value / rating.scale * 100.0).clamp(0.0, 100.0);
        let tier = match share {
            s if s >= 75.0 => "high",
            s if s >= 60.0 => "good",
            s if s >= 45.0 => "mixed",
            _ => "low",
        };
        let shown = if rating.scale == 100.0 {
            let suffix = if rating.system == "Rotten Tomatoes" {
                "%"
            } else {
                ""
            };
            format!("{:.0}{suffix}", rating.value)
        } else if rating.scale <= 5.0 {
            let v = format!("{:.2}", rating.value);
            v.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            format!("{:.1}", rating.value)
        };
        let note = rating.votes.map_or_else(
            || format!("out of {}", rating.scale),
            |n| match n {
                0..1_000 => plural(n, "vote"),
                1_000..1_000_000 => format!("{:.1}k votes", n as f64 / 1e3).replace(".0k", "k"),
                _ => format!("{:.1}M votes", n as f64 / 1e6),
            },
        );
        write!(
            out,
            r#"<div class="ring" data-tier="{tier}"><svg viewBox="0 0 36 36" aria-hidden="true"><circle cx="18" cy="18" r="15.5"/><circle cx="18" cy="18" r="15.5" pathLength="100" stroke-dasharray="{share:.1} 100" transform="rotate(-90 18 18)"/></svg><b>{shown}</b><span>{}<small>{note}</small></span></div>"#,
            esc(name)
        )
        .unwrap();
    }
    out + "</div>"
}

/// The record's picture, borrowing a parent's when it has none.
fn photo(r: &Record, kind: &str, nodes: &[Node], range: Option<&SeasonRange>) -> Option<String> {
    let parent_art = || {
        nodes
            .iter()
            .filter(|n| n.depth < 0 && matches!(n.kind.as_str(), "release" | "release_group"))
            .filter_map(|n| {
                n.cover()
                    .map(|url| ((n.art.is_none(), n.kind != "release_group"), url))
            })
            .min_by_key(|(score, _)| *score)
            .map(|(_, url)| url)
    };
    range
        .filter(|_| kind == "anime_season")
        .and_then(|part| preview(part.poster.as_deref()?))
        .or_else(|| cover(&r.artwork))
        .or_else(|| {
            if kind.ends_with("season") {
                nodes
                    .iter()
                    .find(|n| n.depth < 0 && matches!(n.kind.as_str(), "anime" | "tv"))
                    .and_then(Node::cover)
            } else {
                None
            }
        })
        .or_else(parent_art)
        .or_else(|| sections::archive(kind, "musicbrainz", r.ids.get("musicbrainz")?))
}

/// The bar pinned under the masthead: title, record pages and the open tab's section shortcuts.
pub(super) fn dock(
    title: &str,
    photo: Option<&str>,
    kind: &str,
    pages: &str,
    shortcuts: &str,
) -> String {
    let thumb = photo
        .map(|url| format!(r#"<img class="{}" src="{}" alt="">"#, shape(kind), esc(url)))
        .unwrap_or_default();
    format!(
        r##"<div class="dock"><div class="wrap dock-row"><a class="dock-title" href="#content" title="Back to top">{thumb}<span>{}</span></a>{pages}{shortcuts}</div></div>"##,
        esc(title)
    )
}

fn language_form(out: &mut String, item: &Explanation, requested: &str, view: &View) {
    // The preference belongs to this page only. Keep the current tab and
    // episode address without setting a cookie or changing library defaults.
    let locales = &item.result.available_languages;
    if locales.iter().all(|l| l == "en-US") {
        return;
    }
    let mut choices = locales
        .iter()
        .map(|locale| (super::language::name(locale), locale.as_str()))
        .collect::<Vec<_>>();
    choices.sort_unstable();
    let default = if locales.iter().any(|l| l == "en-US") {
        "English"
    } else {
        "Default"
    };
    let selected = if locales.iter().any(|l| l == requested) {
        requested
    } else {
        "en-US"
    };
    let note = language::coverage(&item.result.record, selected);
    write!(
        out,
        r#"<form class="locales" method="get"><label for="record-language">Language{note}</label><select name="lang" id="record-language"><option value="en"{}>{default}</option>"#,
        if selected == "en-US" { " selected" } else { "" }
    )
    .unwrap();
    for (name, tag) in choices {
        if tag == "en-US" {
            continue;
        }
        let label = if tag == "und" {
            name.to_owned()
        } else {
            format!("{name} · {tag}")
        };
        write!(
            out,
            r#"<option value="{}"{}>{label}</option>"#,
            language::param(tag),
            if selected == tag { " selected" } else { "" }
        )
        .unwrap();
    }
    out.push_str("</select>");
    if let Some(source) = &view.track_source {
        write!(
            out,
            r#"<input type="hidden" name="track_source" value="{}">"#,
            esc(source)
        )
        .unwrap();
    }
    if view.tab.as_deref() == Some("videos") {
        if view.relation.as_deref() == Some("candidates") {
            out.push_str(r#"<input type="hidden" name="relation" value="candidates">"#);
        }
        if let Some(q) = &view.video_q {
            write!(
                out,
                r#"<input type="hidden" name="video_q" value="{}">"#,
                esc(q)
            )
            .unwrap();
        }
    }
    form_end(out, view);
}

fn form_fields(out: &mut String, view: &View) {
    for (field, value) in [
        ("tab", view.tab.clone()),
        ("region", outlets::chosen(view.region.as_deref())),
        ("order", view.order.clone()),
        ("from", view.from.map(|v| v.to_string())),
        ("season", view.season.map(|v| v.to_string())),
    ] {
        if let Some(value) = value {
            write!(
                out,
                r#"<input type="hidden" name="{field}" value="{}">"#,
                esc(&value)
            )
            .unwrap();
        }
    }
}

fn form_end(out: &mut String, view: &View) {
    form_fields(out, view);
    out.push_str(r#"<button type="submit">Apply</button></form>"#);
}

fn track_form(out: &mut String, providers: &[String], view: &View, lang: &str) {
    if providers.len() < 2 {
        return;
    }
    let selected = view
        .track_source
        .as_ref()
        .filter(|s| providers.contains(s))
        .unwrap_or(&providers[0]);
    out.push_str(r##"<form class="locales track-source" method="get" action="#rel-track"><label for="track-source">Track titles</label><select name="track_source" id="track-source">"##);
    for provider in providers {
        let attr = if provider == selected {
            " selected"
        } else {
            ""
        };
        write!(
            out,
            r#"<option value="{}"{attr}>{}</option>"#,
            esc(provider),
            esc(ui::provider(provider))
        )
        .unwrap();
    }
    write!(
        out,
        r#"</select><input type="hidden" name="lang" value="{}">"#,
        language::param(lang)
    )
    .unwrap();
    form_end(out, view);
}

fn progress_panel(out: &mut String, item: &Explanation, kind: &str) {
    let r = &item.result.record;
    write!(out, r#"<div data-enrich="/catalog/{}/enrichment" data-revision="{}" data-language="{}" data-kind="{}"></div>"#,r.id,item.result.revision,esc(&r.language),esc(kind)).unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn header(
    pool: &PgPool,
    item: &Explanation,
    kind: &str,
    nodes: &[Node],
    view: &View,
    requested: &str,
    region: &str,
    links: &[Link],
) -> Result<String, ApiError> {
    let range = view.range.as_ref();
    let r = &item.result.record;
    let photo = photo(r, kind, nodes, range);
    let episode = kind.ends_with("episode");
    let mut background = backdrop(&r.artwork);
    // Seasons and episodes rarely have backdrops of their own. Borrow the show's.
    if background.is_none()
        && (episode || kind.ends_with("season"))
        && let Some(show) = nodes
            .iter()
            .find(|n| matches!(n.kind.as_str(), "tv" | "anime"))
    {
        let art = data::images(pool, show.id)
            .await
            .map_err(ApiError::unavailable)?;
        background = backdrop(&art);
    }
    let background =
        background.or_else(|| photo.clone().filter(|_| group(kind) == "music" || episode));
    let mut out = ambient(background.as_deref().or(photo.as_deref()));
    // An episode frames its still beside the text instead of a poster.
    out.push_str(if episode {
        r#"<article class="feature episode">"#
    } else if kind == "artist" {
        r#"<article class="feature artist">"#
    } else {
        r#"<article class="feature">"#
    });
    if let Some(url) = background {
        write!(out, r#"<img class="scene" src="{}" alt="">"#, esc(&url)).unwrap();
    }
    out.push_str(&hero(photo.as_deref(), kind, &r.title));
    if kind != "artist" {
        out.push_str(r#"<div class="info">"#);
    }
    if let Detail::Episode(e) | Detail::AnimeEpisode(e) = &r.detail {
        let place = if e.season == 0 {
            format!("Special {}", e.episode)
        } else {
            format!("Season {} · Episode {}", e.season, e.episode)
        };
        write!(out, r#"<p class="eyebrow">{place}</p>"#).unwrap();
    }
    let heading = if requested == "und" {
        esc(&r.title)
    } else {
        gallery::heading(&r.title, kind, requested, &r.artwork, false)
    };
    write!(
        out,
        r#"<h1{}>{heading}</h1>"#,
        language::attributes(r, "title")
    )
    .unwrap();
    if kind == "artist" {
        out.push_str(r#"<div class="info">"#);
    }
    write!(out, r#"<div class="byline">{}</div>"#, meta(r, kind)).unwrap();
    if let Some(o) = r.original_title.as_deref().filter(|o| **o != r.title) {
        write!(out, r#"<div class="original">{}</div>"#, esc(o)).unwrap();
    }
    if group(kind) == "music" && kind != "artist" {
        let artists: Vec<_> = nodes
            .iter()
            .filter(|n| n.depth < 0 && n.kind == "artist")
            .map(|n| format!(r#"<a href="/catalog/{}">{}</a>"#, n.id, esc(&n.title)))
            .collect();
        if !artists.is_empty() {
            write!(out, r#"<p class="credited">{}</p>"#, artists.join(" · ")).unwrap();
        }
    }
    progress_panel(&mut out, item, kind);
    let description = r.overview.clone();
    if let Some(text) = description {
        let attrs = language::attributes(r, "overview");
        let trimmed = text.split("<a href=").next().unwrap_or(&text).trim();
        if trimmed.chars().count() > 330 {
            let excerpt = trimmed.chars().take(302).collect::<String>();
            let excerpt = excerpt.rsplit_once(' ').map_or(excerpt.as_str(), |v| v.0);
            write!(out,r#"<details class="synopsis"><summary><span{attrs}>{}…</span> <b>Read more</b></summary><p{attrs}>{}</p></details>"#,esc(excerpt),esc(trimmed)).unwrap();
        } else {
            write!(out, r#"<p class="synopsis"{attrs}>{}</p>"#, esc(trimmed)).unwrap();
        }
        let named = match r.evidence.get("overview").map(|e| e.source.as_str()) {
            Some("audiodb") => audiodb(r).map(|page| (page, "TheAudioDB", "")),
            Some("wikipedia") => article(r).map(|page| (page, "Wikipedia", LICENSE)),
            _ => None,
        };
        if let Some((page, name, terms)) = named {
            write!(
                out,
                r#"<p class="credited">Text from <a href="{}">{name}</a>{terms}</p>"#,
                esc(&page)
            )
            .unwrap();
        }
    }
    out.push_str(&ratings(r));
    // The buttons and where to watch or listen sit together in the bottom right corner.
    let mut actions = String::from(r#"<div class="hero-actions">"#);
    if matches!(kind, "release" | "release_group" | "artist") {
        let mut url = format!("/catalog/{}/queue", r.id);
        let mut params = Vec::new();
        if let Some(from) = view.from {
            params.push(format!("from={from}"));
        }
        if let Some(source) = &view.track_source {
            params.push(format!("track_source={source}"));
        }
        if !params.is_empty() {
            url.push('?');
            url.push_str(&params.join("&"));
        }
        let what = if kind == "artist" { "artist" } else { "album" };
        write!(actions,r#"<button type="button" class="action play-all js-only" data-queue="{}" data-title="{}">{} Play {what}</button>"#,esc(&url),esc(&r.title),icon("play")).unwrap();
    }
    let watchable = matches!(
        kind,
        "movie" | "tv" | "anime" | "season" | "anime_season" | "episode" | "anime_episode"
    );
    if watchable && let Some((video, title)) = availability::trailer(pool, r.id).await? {
        actions.push_str(&outlets::trailer(&video, &title));
    }
    actions.push_str(&outlets::share(&card(r, kind, photo.as_deref())));
    actions.push_str("</div>");
    let mut rows = String::new();
    if watchable {
        // Without offers where the viewer is, show the US ones and say so.
        let mut offers = availability::watch(pool, r.id, region).await?;
        let mut shown = region;
        if offers.is_empty() && region != "US" {
            offers = availability::watch(pool, r.id, "US").await?;
            shown = "US";
        }
        rows.push_str(&outlets::offers(&offers, shown));
    }
    // Links straight to the services that carry it.
    let urls = links
        .iter()
        .filter(|l| l.relation == "url")
        .filter_map(|l| outlets::web(&l.title))
        .chain(outlets::from_ids(kind, r.ids.iter()))
        .chain(if matches!(kind, "release" | "release_group") {
            outlets::editions(pool, nodes, r.id).await?
        } else {
            Vec::new()
        });
    let label = if group(kind) == "music" {
        "Listen on"
    } else {
        "Watch on"
    };
    rows.push_str(&outlets::row(label, &outlets::services(urls)));
    let where_to = if watchable {
        "Where to watch"
    } else {
        "Where to listen"
    };
    write!(
        out,
        r#"</div><div class="hero-side">{actions}{}</div></article>"#,
        outlets::dock(where_to, &rows)
    )
    .unwrap();
    Ok(out)
}

/// `numbering` is a TheXEM split's address in the original TMDB season.
/// `picker` is the record's language form, shown at the end of the card.
fn metadata(
    r: &Record,
    revision: i64,
    numbering: Option<String>,
    picker: &str,
    song: Option<&song::Song>,
) -> String {
    let mut rows: Vec<(&str, String)> = Vec::new();
    if let Some(hint) = &r.lyrics {
        let kind = if hint.instrumental {
            "Instrumental"
        } else if hint.has_word_sync == Some(true) {
            "Word timing"
        } else if hint.has_synced {
            "Line timing"
        } else {
            "Plain text"
        };
        rows.push(("LRCLIB", format!("{kind} · #{}", hint.id)));
    }
    if let Some(v) = &r.date {
        rows.push((
            match r.detail {
                Detail::Person(_) => "Born",
                Detail::Artist(_) => "Started",
                Detail::Tv(_) | Detail::Anime(_) => "First aired",
                Detail::Episode(_) | Detail::AnimeEpisode(_) => "Aired",
                _ => "Release date",
            },
            v.clone(),
        ))
    }
    fn add<'a>(rows: &mut Vec<(&'a str, String)>, key: &'a str, value: &Option<String>) {
        if let Some(v) = value {
            rows.push((key, v.clone()))
        }
    }
    match &r.detail {
        Detail::Movie(m) => {
            add(&mut rows, "Status", &m.status);
            add(&mut rows, "Tagline", &m.tagline);
            if !m.countries.is_empty() {
                rows.push(("Countries", m.countries.join(", ")))
            }
            if !m.languages.is_empty() {
                rows.push(("Languages", m.languages.join(", ")))
            }
            for (key, n) in [("Budget", m.budget), ("Box office", m.revenue)] {
                if let Some(n) = n.filter(|n| *n > 0) {
                    rows.push((key, format!("${}", number(n))))
                }
            }
        }
        Detail::Person(p) => {
            add(&mut rows, "Born in", &p.birth_place);
            add(&mut rows, "Died", &p.died);
            add(&mut rows, "Known for", &p.department);
        }
        Detail::Tv(s) | Detail::Anime(s) => {
            add(&mut rows, "Last aired", &s.last_air_date);
            add(&mut rows, "Status", &s.status);
            if let Some(b) = &s.broadcast {
                add(&mut rows, "Network", &b.network);
                add(&mut rows, "Web channel", &b.web_channel);
            }
            if let Some(n) = s.episodes {
                rows.push(("Episodes", n.to_string()))
            }
            add(&mut rows, "Original language", &s.original_language);
            if !s.countries.is_empty() {
                rows.push(("Countries", s.countries.join(", ")))
            }
            if let Some(rating) = s.certifications.get("US") {
                rows.push(("US rating", rating.clone()))
            }
        }
        Detail::Season(s) | Detail::AnimeSeason(s) => {
            if let Some(n) = s.episode_count {
                rows.push(("Episodes", n.to_string()))
            }
        }
        Detail::Episode(e) | Detail::AnimeEpisode(e) => {
            // Every regular episode is "standard". Only name the exceptions.
            add(
                &mut rows,
                "Type",
                &e.category.clone().filter(|c| c != "standard"),
            );
            add(&mut rows, "Production code", &e.production_code);
        }
        Detail::Artist(a) => {
            add(&mut rows, "Type", &a.category);
            add(&mut rows, "Area", &a.area);
            add(&mut rows, "Ended", &a.end_date);
            add(&mut rows, "Description", &a.disambiguation);
            for (key, name) in [
                ("lastfm.listeners", "Last.fm listeners"),
                ("deezer.fans", "Deezer fans"),
            ] {
                if let Some(n) = r.metrics.get(key) {
                    rows.push((name, number(*n)))
                }
            }
        }
        Detail::ReleaseGroup(a) => {
            add(&mut rows, "Type", &a.primary_type);
            if !a.secondary_types.is_empty() {
                rows.push(("Also filed as", a.secondary_types.join(", ")));
            }
            add(&mut rows, "Description", &a.disambiguation);
        }
        Detail::Release(e) => {
            if e.country.as_deref() == Some("XW") {
                rows.push(("Region", "Worldwide".into()));
            } else {
                add(&mut rows, "Country", &e.country);
            }
            add(&mut rows, "Status", &e.status);
            add(&mut rows, "Barcode", &e.barcode);
            for medium in &e.media {
                if let Some(format) = &medium.format {
                    rows.push(("Medium", format.clone()))
                }
            }
        }
        Detail::Recording(t) => {
            if let Some(ms) = t.duration_ms {
                rows.push(("Duration", duration(ms)))
            }
            add(&mut rows, "Version", &t.disambiguation);
            if !t.isrcs.is_empty() {
                rows.push(("ISRC", t.isrcs.join(", ")))
            }
        }
        Detail::Work(w) => {
            add(&mut rows, "Type", &w.category);
            if !w.iswcs.is_empty() {
                rows.push(("ISWC", w.iswcs.join(", ")))
            }
        }
        Detail::Book(b) | Detail::Audiobook(b) => {
            use heya_metadata_api::BookFormat;
            let format = match b.format {
                BookFormat::Print => "Print",
                BookFormat::Ebook => "Ebook",
                BookFormat::Audiobook => "Audiobook",
            };
            rows.push(("Format", format.into()));
            if !b.authors.is_empty() {
                rows.push(("Authors", b.authors.join(", ")));
            }
            if !b.narrators.is_empty() {
                rows.push(("Narrators", b.narrators.join(", ")));
            }
            add(&mut rows, "Language", &b.language);
            add(&mut rows, "Publisher", &b.publisher);
            add(&mut rows, "Published", &b.published);
            add(&mut rows, "Edition", &b.edition);
            add(&mut rows, "Open Library work", &b.openlibrary_work);
        }
        Detail::Collection => {}
    }
    let mut out = format!(
        r#"<aside class="facts"><h2>{}Details</h2><dl>"#,
        icon("docs")
    );
    for (name, value) in rows {
        write!(out, "<div><dt>{name}</dt><dd>{}</dd></div>", esc(&value)).unwrap();
    }
    if let Some(address) = numbering {
        write!(out, "<div><dt>TMDB numbering</dt><dd>{address}</dd></div>").unwrap();
    }
    if let Some(song) = song {
        song::recording_link(&mut out, song);
    }
    if let Detail::Tv(s) | Detail::Anime(s) = &r.detail
        && let Some(b) = &s.broadcast
    {
        availability::schedule(&mut out, b);
    }
    if !r.genres.is_empty() {
        let scope = match r.detail {
            Detail::Artist(_)
            | Detail::ReleaseGroup(_)
            | Detail::Release(_)
            | Detail::Recording(_)
            | Detail::Work(_) => genres::Scope::Music,
            _ => genres::Scope::Screen,
        };
        out.push_str(r#"<div class="wide"><dt>Genres</dt><dd class="chips">"#);
        for genre in &r.genres {
            out.push_str(&genre_link(scope, genre));
        }
        out.push_str("</dd></div>");
    }
    if !r.moods.is_empty() {
        write!(
            out,
            r#"<div><dt>Mood</dt><dd>{}</dd></div>"#,
            esc(&r.moods.join(" · "))
        )
        .unwrap();
    }
    write!(
        out,
        r#"</dl><h3>{}Identifiers</h3><dl class="ids">"#,
        icon("box")
    )
    .unwrap();
    let own = audiodb(r);
    for (scheme, value) in &r.ids {
        let value = match own.as_ref().filter(|_| scheme == "audiodb") {
            Some(page) => format!(r#"<a href="{page}">{}</a>"#, esc(value)),
            None => esc(value).to_string(),
        };
        write!(
            out,
            "<div><dt>{}</dt><dd>{value}</dd></div>",
            esc(ui::provider(scheme)),
        )
        .unwrap();
    }
    write!(out, "<div><dt>Revision</dt><dd>{revision}</dd></div></dl>").unwrap();
    if !r.aliases.is_empty() {
        write!(
            out,
            r#"<details><summary>Other names<small>{}</small>{}</summary><ul>"#,
            r.aliases.len(),
            icon("right")
        )
        .unwrap();
        for alias in &r.aliases {
            write!(out, "<li>{}</li>", esc(alias)).unwrap();
        }
        out.push_str("</ul></details>");
    }
    if !picker.is_empty() {
        write!(out, r#"<div class="facts-language">{picker}</div>"#).unwrap();
    }
    out + "</aside>"
}
pub(super) fn number(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',')
        }
        out.push(c)
    }
    out
}

fn evidence(explained: &Explanation) -> String {
    let mut out = String::from(r#"<h2>Source records</h2><div class="sources">"#);
    for s in &explained.sources {
        let status = if s.state == "ready" && !s.fresh {
            "stale"
        } else {
            &s.state
        };
        let reason = match s.error_code.as_deref() {
            Some("identity_conflict") => " · Conflicting provider ID. Data withheld.".to_owned(),
            Some("incomplete_response") => {
                " · Incomplete response. Previous data retained.".to_owned()
            }
            Some("not_found") => " · No result for this ID.".to_owned(),
            Some("later") => " · Will be asked later.".to_owned(),
            Some(code) => format!(" · {}", esc(&code.replace('_', " "))),
            None => String::new(),
        };
        write!(out,r#"<div><b>{}</b><span>{}</span><span>{}</span><span class="state">{}{reason}</span></div>"#,esc(ui::provider(&s.provider)),esc(&s.external),esc(&s.language),esc(status)).unwrap();
    }
    out.push_str("</div><h2>Field selection</h2><div class=\"sources\">");
    for (field, e) in &explained.result.record.evidence {
        write!(
            out,
            "<div><b>{}</b><span>{}</span><span>{}</span><span>{}</span></div>",
            esc(field),
            esc(ui::provider(&e.source)),
            esc(e.language.as_deref().unwrap_or("—")),
            esc(&e.rule.replace('_', " "))
        )
        .unwrap();
    }
    out + "</div>"
}

/// The providers that were asked about a record, for the operator.
async fn sources(pool: &PgPool, item: i32) -> sqlx::Result<Vec<SourceState>> {
    let rows: Vec<(
        String,
        String,
        Option<String>,
        String,
        i16,
        Option<String>,
        bool,
        Option<i64>,
    )> = sqlx::query_as(
        "SELECT s.provider,s.key,l.code,
               CASE s.state WHEN 'waiting' THEN 'queued' ELSE s.state END,s.attempts,s.error,
               coalesce(s.checked_at>now()-interval '24 hours',false),
               (extract(epoch FROM s.checked_at)*1000)::bigint
             FROM sources s LEFT JOIN terms l ON l.id=s.language_id
             WHERE s.item_id=$1 ORDER BY s.provider,s.section,s.key",
    )
    .bind(item)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(provider, external, language, state, attempts, error_code, fresh, checked_at)| {
                SourceState {
                    provider,
                    external,
                    language: language.unwrap_or_else(|| "und".into()),
                    state,
                    attempts: attempts.into(),
                    error_code,
                    fresh,
                    revision: 0,
                    adapter: 0,
                    checked_at,
                    observed_title: None,
                    observed_date: None,
                    deferred: false,
                    deadline: None,
                    digest: None,
                }
            },
        )
        .collect())
}

async fn item(pool: &PgPool, id: Uuid) -> Result<catalog::lookup::Item, ApiError> {
    let mut conn = pool.acquire().await.map_err(ApiError::unavailable)?;
    catalog::lookup::record(&mut conn, id)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))
}

/// The record, fetched when it is only a name so far and the visitor may ask.
pub(super) async fn fetched(
    pool: &PgPool,
    mut found: catalog::lookup::Item,
    who: &str,
    may_ask: bool,
) -> Result<catalog::lookup::Item, ApiError> {
    // Seasons and episodes come whole with the answer for their series.
    let asks = !matches!(found.kind.as_str(), "season" | "episode" | "collection");
    if !found.published && asks && may_ask && (operator() || limits::allow(who, "queue")) {
        let decision = catalog::lookup::select(pool, crate::movies::Ticket::Internal, found.uuid)
            .await
            .map_err(ApiError::unavailable)?;
        // A name without a record. Give its first fetch a moment.
        for _ in 0..16 {
            if found.published || decision.state != "pending" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            found = item(pool, found.uuid).await?;
        }
    }
    Ok(found)
}

/// Crawlers start no work.
pub(super) fn may_ask(headers: &axum::http::HeaderMap) -> bool {
    let agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    operator() || !limits::crawler(agent)
}

pub(super) async fn detail(
    State(pool): State<PgPool>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    Path(requested): Path<Uuid>,
    Query(mut view): Query<View>,
    headers: axum::http::HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    if let Some(target) = language::moved(&uri) {
        return Ok(axum::response::Redirect::permanent(&target).into_response());
    }
    let lang = view.requested_language()?;
    if view.offset < 0 || (view.offset > 100_000 && requested != catalog::music::VARIOUS_ARTISTS) {
        return Err(invalid());
    }
    let (who, may_ask) = (visitor(&req), may_ask(&headers));
    let found = item(&pool, requested).await?;
    if found.uuid != requested {
        return Ok(moved(found.uuid, &uri).into_response());
    }
    let id = requested;
    let found = fetched(&pool, found, &who, may_ask).await?;
    // A visitor has a small allowance. Beyond it the page is shown as it is.
    if may_ask && found.published && (operator() || limits::allow(&visitor(&req), "parts")) {
        catalog::enrichment::on_read_item(&pool, found.id);
        catalog::translations::request_later(&pool, &[id], lang);
    }
    if !found.published {
        noindex();
    }
    let wanted = [found.id];
    let (records, nodes) = tokio::try_join!(
        catalog::read::records(&pool, &wanted, lang),
        data::family(&pool, id, view.from),
    )
    .map_err(ApiError::unavailable)?;
    let missing = || ApiError::new(StatusCode::NOT_FOUND, "not_found");
    let stored = records.into_iter().next().ok_or_else(missing)?;
    let node = nodes.iter().find(|n| n.depth == 0).ok_or_else(missing)?;
    let links = stored.links;
    let mut explained = Explanation {
        result: Edition {
            revision: stored.revision,
            available_languages: stored.languages,
            record: stored.record,
        },
        sources: Vec::new(),
    };
    if operator() {
        explained.sources = sources(&pool, found.id)
            .await
            .map_err(ApiError::unavailable)?;
    }
    if !explained.result.record.ids.contains_key("thexem_order") {
        view.range = mapped_range(&nodes, &explained.result.record.detail, &view)?;
    }
    let current = match &view.range {
        Some(part) if node.kind == "anime_season" => format!("Season {}", part.season),
        _ => node.title.clone(),
    };
    crate::http::access::note(format_args!("{} {current}", node.kind.replace('_', " ")));
    let mut out = breadcrumb(&nodes, &node.kind, view.range.as_ref(), &current);
    // Keep the JSON tab and provider records at their original addresses.
    let tab = view.tab.as_deref().unwrap_or("overview");
    if !operator() && matches!(tab, "json" | "sources") {
        return Err(invalid());
    }
    let original = (tab == "json")
        .then(|| serde_json::to_string_pretty(&explained))
        .transpose()
        .map_err(ApiError::unavailable)?;
    if let Some(part) = &view.range {
        let display = &mut explained.result.record;
        match &mut display.detail {
            Detail::AnimeSeason(s) => {
                display.title = format!("Season {}", part.season);
                display.original_title = None;
                display.date.clone_from(&part.date);
                display.overview = None;
                s.number = part.season;
                s.episode_count = Some(part.episode_count());
            }
            Detail::AnimeEpisode(e) => {
                e.season = part.season;
                e.episode -= part.first_episode - 1;
            }
            _ => {}
        }
    }
    let r = &explained.result.record;
    // A song gathers what other providers already know about it too.
    let song = if node.kind == "recording" {
        Some(song::gather(&pool, id, view.from, &nodes, r).await?)
    } else {
        None
    };
    match &song {
        Some(s) => {
            out.push_str(&song::hero(s, &ratings(r), ""));
            progress_panel(&mut out, &explained, &node.kind);
        }
        None => out.push_str(
            &header(
                &pool,
                &explained,
                &node.kind,
                &nodes,
                &view,
                lang,
                &outlets::chosen(view.region.as_deref())
                    .unwrap_or_else(|| outlets::region(&headers)),
                &links,
            )
            .await?,
        ),
    }
    if matches!(
        node.kind.as_str(),
        "episode" | "anime_episode" | "recording"
    ) {
        out.push_str(&sequence(&pool, r.id, &node.kind, view.from, view.range.as_ref()).await?);
    }
    let mut from = view
        .from
        .map(|id| format!("&amp;from={id}"))
        .unwrap_or_default();
    if let Some(code) = outlets::chosen(view.region.as_deref()) {
        write!(from, "&amp;region={code}").unwrap();
    }
    if let Some(source) = &view.track_source {
        if source.is_empty()
            || source.len() > 32
            || !source.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            return Err(invalid());
        }
        write!(from, "&amp;track_source={source}").unwrap();
    }
    if let Some(order) = view
        .order
        .as_deref()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        write!(from, "&amp;order={order}").unwrap();
        if let Some(n) = view.season {
            write!(from, "&amp;season={n}").unwrap();
        }
    }
    let has_art = r.artwork.iter().any(|a| thumbnail(a).is_some());
    // Load the cast gallery only on demand. A record without other art
    // also needs this check to avoid offering an empty Artwork tab.
    let portraits = if (tab == "artwork" || !has_art)
        && (r.counts.contains_key("cast") || r.counts.contains_key("guest_stars"))
    {
        gallery::portraits(&pool, id).await?
    } else {
        vec![]
    };
    let lq = language::query(lang);
    let mut pages = String::from(r#"<nav class="dock-tabs" aria-label="Record pages">"#);
    for (key, name) in [
        ("overview", "Overview"),
        ("videos", "Music Videos"),
        ("news", "News"),
        ("artwork", "Artwork"),
        ("sources", "Sources"),
        ("json", "JSON"),
    ] {
        if !operator() && matches!(key, "json" | "sources") {
            continue;
        }
        if matches!(key, "videos" | "news") && node.kind != "artist" {
            continue;
        }
        if key == "artwork" && !has_art && portraits.is_empty() {
            continue;
        }
        write!(
            pages,
            r##"<a href="?{lq}tab={key}{from}#details"{}>{name}</a>"##,
            active(key == tab)
        )
        .unwrap();
    }
    if graph::has(&node.kind) {
        write!(pages, r#"<a href="/catalog/{id}/graph">Connections</a>"#).unwrap();
    }
    pages.push_str("</nav>");
    // The open tab's section shortcuts join the record pages in the bar.
    // The language picker sits in the Details card, or above the other tabs.
    let mut picker = String::new();
    if !matches!((&r.detail, &view.range), (Detail::AnimeSeason(_), Some(_))) {
        language_form(&mut picker, &explained, lang, &view);
    }
    let (shortcuts, body) = match tab {
        "overview" => {
            // The releases beyond those of the record come from the mirror,
            // while the rest of the page is read.
            let more = async {
                let mut more = String::new();
                if node.kind == "artist"
                    && node.musicbrainz.is_some()
                    && let mbid = node.id
                    && (mbid == catalog::music::VARIOUS_ARTISTS
                        || r.metrics
                            .get("musicbrainz.release_groups.total")
                            .is_some_and(|&n| n > catalog::music::MAX_GROUPS))
                    && let Some(mirror) = crate::musicbrainz::Mirror::published(&pool)
                        .await
                        .map_err(ApiError::unavailable)?
                {
                    more.push_str(r#"<div id="more-releases">"#);
                    musicbrainz::discography(
                        &mut more,
                        &mirror,
                        mbid,
                        "artist",
                        if mbid == catalog::music::VARIOUS_ARTISTS {
                            view.offset
                        } else {
                            view.offset.max(catalog::music::MAX_GROUPS as i64)
                        },
                    )
                    .await?;
                    more.push_str("</div>");
                }
                Ok::<_, ApiError>(more)
            };
            let ((shortcuts, mut sections, providers), more) =
                tokio::try_join!(sections::connections(&pool, r, node, &view, links), more)?;
            sections.push_str(&more);
            // Genius is on trial. Keep its song link on the operator page only.
            if operator() && node.kind == "recording" {
                let link: Option<String> = sqlx::query_scalar(
                    "SELECT r.url FROM source_records r JOIN items i ON i.id=r.item_id
                     WHERE i.uuid=$1 AND r.provider='genius' AND r.has_lyrics
                       AND r.url LIKE 'https://genius.com/%' LIMIT 1",
                )
                .bind(id)
                .fetch_optional(&pool)
                .await
                .map_err(ApiError::unavailable)?;
                if let Some(url) = link {
                    write!(sections, r#"<a class="data-link" target="_blank" rel="noopener noreferrer" href="{}">Lyrics on Genius {}</a>"#, esc(&url), icon("launch")).unwrap();
                }
            }
            track_form(&mut picker, &providers, &view, lang);
            let numbering = view.range.as_ref().map(|part| match &r.detail {
                Detail::AnimeEpisode(e) => {
                    format!("S01 E{:02}", part.first_episode + e.episode - 1)
                }
                _ => format!("S01 E{:02}–{:02}", part.first_episode, part.last_episode),
            });
            let facts = metadata(
                r,
                explained.result.revision,
                numbering,
                &picker,
                song.as_ref(),
            );
            (
                shortcuts,
                format!(r#"<div class="split"><div class="body">{sections}</div>{facts}</div>"#),
            )
        }
        "news" if node.kind == "artist" => {
            let news = crate::http::concerts::news_page(&pool, id).await?;
            (String::new(), news)
        }
        "videos" if node.kind == "artist" => {
            if view
                .video_q
                .as_deref()
                .is_some_and(|q| q.chars().count() > 160)
            {
                return Err(invalid());
            }
            if view.video_q.is_some() || view.relation.is_some() {
                noindex();
            }
            // The catalogue already merges all credits before paging. Filter
            // and page that same list here without issuing a second query.
            let catalog = graph::videos::catalog(&pool, id, 0, usize::MAX)
                .await?
                .ok_or_else(invalid)?;
            if catalog.pending {
                changing();
            }
            (String::new(), videos::render(catalog, &view, lang, &from))
        }
        "artwork" => gallery::render(&r.artwork, &portraits),
        "sources" => {
            let mut body = evidence(&explained);
            if matches!(node.kind.as_str(), "release_group" | "release") {
                body.push_str(
                    &tracks::sources(&pool, id, &links, tracks::artist(&nodes, view.from)).await?,
                );
            }
            (String::new(), body)
        }
        "json" => {
            let json = original.as_deref().ok_or_else(invalid)?;
            (
                String::new(),
                format!(
                    r#"<div class="title-row"><h2>Combined metadata and evidence</h2><button class="copy js-only">{}<span>Copy JSON</span></button></div><pre>{}</pre>"#,
                    icon("copy"),
                    esc(json)
                ),
            )
        }
        _ => return Err(invalid()),
    };
    let tools = if tab == "overview" || picker.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="tab-tools">{picker}</div>"#)
    };
    write!(
        out,
        r#"<div class="record-body" id="details">{tools}{body}</div>"#
    )
    .unwrap();
    if operator() && tab != "json" {
        write!(out,r##"<a class="data-link" href="?{lq}tab=json{from}#details">Combined metadata and evidence · JSON {}</a>"##,icon("go")).unwrap();
    }
    let photo = photo(r, &node.kind, &nodes, view.range.as_ref());
    let bar = dock(&r.title, photo.as_deref(), &node.kind, &pages, &shortcuts);
    let mut card = match &song {
        Some(s) => song::card(s),
        None => card(r, &node.kind, photo.as_deref()),
    };
    let trail = trail(&nodes, &node.kind, &r.title, &card.path);
    let title = match &song {
        Some(_) => card.title.clone(),
        None => heading(r, &node.kind, &trail),
    };
    localize(&mut card, &explained.result.available_languages, lang);
    let mut data = schema::record(r, &node.kind, &card.path, card.image.as_deref(), &trail);
    if let Some(s) = &song {
        schema::song(&mut data, s);
    }
    card.data = Some(data);
    // A provider can publish between the initial read and the end of rendering.
    // Avoid caching a partial or superseded revision even if the status check fails.
    if !matches!(progress::snapshot(&pool,id).await,Ok(p)
        if !p.pending && p.revision==explained.result.revision)
    {
        changing();
    }
    Ok(ui::page_with_card(&title, "catalog", "", &bar, Some(&card), out).into_response())
}

/// The pages above a record, as the breadcrumb shows them, ending with the
/// record itself. Search engines read it as the page's place in the site.
fn trail(nodes: &[Node], kind: &str, title: &str, path: &str) -> Vec<(String, String)> {
    let key = group(kind);
    let mut out = vec![
        ("Catalogue".to_owned(), "/catalog".to_owned()),
        (group_name(key).to_owned(), format!("/catalog?group={key}")),
    ];
    if let Some(ancestor) = nodes.iter().find(|n| n.depth < 0) {
        for id in ancestor.path.iter().skip(1).rev() {
            if let Some(parent) = nodes.iter().find(|n| n.id == *id) {
                let name = if matches!(parent.kind.as_str(), "recording" | "release") {
                    label(&parent.kind).to_owned()
                } else {
                    parent.title.clone()
                };
                out.push((name, format!("/catalog/{id}")));
            }
        }
    }
    out.push((title.to_owned(), path.to_owned()));
    out
}

/// The page title: the name with what it is and its year, so films, shows and
/// albums of the same name stay apart in search results. Seasons and episodes
/// lead with their series.
fn heading(r: &Record, kind: &str, trail: &[(String, String)]) -> String {
    let year = r
        .date
        .as_deref()
        .and_then(|d| d.get(..4))
        .filter(|y| y.bytes().all(|b| b.is_ascii_digit()));
    let what = match (kind, &r.detail) {
        ("movie", _) => Some("film"),
        ("tv", _) => Some("TV series"),
        ("anime", _) => Some("anime"),
        (_, Detail::ReleaseGroup(album)) => Some(match album.primary_type.as_deref() {
            Some("Single") => "single",
            Some("EP") => "EP",
            _ => "album",
        }),
        ("release", _) => Some("album"),
        (_, Detail::Artist(artist)) => Some(match artist.category.as_deref() {
            Some("Person") => "musician",
            Some("Group") => "band",
            _ => "artist",
        }),
        _ => None,
    };
    let series = trail
        .get(2)
        .map(|(name, _)| name.as_str())
        .filter(|series| {
            matches!(
                kind,
                "season" | "anime_season" | "episode" | "anime_episode"
            ) && !r.title.starts_with(series)
        });
    let mut title = match (series, &r.detail) {
        (Some(series), Detail::Episode(e) | Detail::AnimeEpisode(e)) => {
            format!("{series} S{}E{} · {}", e.season, e.episode, r.title)
        }
        (Some(series), _) => format!("{series} · {}", r.title),
        _ => r.title.clone(),
    };
    match (what, year) {
        (Some(what), Some(year)) if kind != "artist" => write!(title, " ({year} {what})"),
        (Some(what), _) => write!(title, " ({what})"),
        _ => Ok(()),
    }
    .unwrap();
    title
}

/// Each saved language has its own address with `?lang=`. English needs none
/// and is the default for every other language. A page asked for in a
/// language with no saved text names the English page as its own.
fn localize(card: &mut ui::Card, available: &[String], lang: &str) {
    let base = card.path.clone();
    let at = |locale: &str| {
        if locale == "en-US" {
            base.clone()
        } else {
            format!("{base}?lang={}", language::param(locale))
        }
    };
    let mut saved: Vec<&str> = available
        .iter()
        .map(String::as_str)
        .filter(|l| *l != "und")
        .collect();
    saved.sort_by_key(|l| *l != "en-US");
    if lang != "en-US" && saved.contains(&lang) {
        card.path = at(lang);
        card.language = Some(language::hreflang(lang));
    }
    if saved.len() > 1 {
        card.alternates = saved
            .iter()
            .map(|l| (language::hreflang(l), at(l)))
            .collect();
    }
}

/// The page of a record at TheAudioDB, which asks for a link wherever its texts
/// and pictures show.
fn audiodb(r: &Record) -> Option<String> {
    let page = match r.detail {
        Detail::Artist(_) => "artist",
        Detail::ReleaseGroup(_) => "album",
        Detail::Recording(_) => "track",
        _ => return None,
    };
    let id = r.ids.get("audiodb")?;
    catalog::lookup::positive(id).then(|| format!("https://www.theaudiodb.com/{page}/{id}"))
}

/// The license of Wikipedia's texts, which wants to be named and linked.
const LICENSE: &str =
    r#", <a href="https://creativecommons.org/licenses/by-sa/4.0/">CC BY-SA 4.0</a>"#;

/// The article of a record, from an ID such as `en:The Paper Boats`.
fn article(r: &Record) -> Option<String> {
    let (language, title) = r.ids.get("wikipedia")?.split_once(':')?;
    let plain = language.bytes().all(|c| c.is_ascii_lowercase());
    let mut url = reqwest::Url::parse(&format!("https://{language}.wikipedia.org/wiki/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push(&title.replace(' ', "_"));
    plain.then(|| url.into())
}

/// How a record reads when its link is shared.
fn card(r: &Record, kind: &str, photo: Option<&str>) -> ui::Card {
    let description = match r
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|o| !o.is_empty())
    {
        Some(text) if text.chars().count() > 200 => {
            let cut: String = text.chars().take(197).collect();
            format!("{}…", cut.rsplit_once(' ').map_or(cut.as_str(), |c| c.0))
        }
        Some(text) => text.to_owned(),
        None => [
            Some(label(kind).to_owned()),
            r.date.as_ref().map(|d| d.chars().take(4).collect()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · "),
    };
    ui::Card {
        path: format!("/catalog/{}", r.id),
        title: r.title.clone(),
        description,
        image: photo.map(str::to_owned),
        kind: match kind {
            "movie" => "video.movie",
            "tv" | "anime" => "video.tv_show",
            "episode" | "anime_episode" => "video.episode",
            "release" | "release_group" => "music.album",
            "recording" => "music.song",
            "artist" | "person" => "profile",
            _ => "website",
        },
        ..Default::default()
    }
}

/// One step of a season or a track list around the current record.
#[derive(sqlx::FromRow)]
struct Step {
    parent: Uuid,
    parent_title: String,
    id: Uuid,
    title: String,
    medium: Option<i32>,
    number: Option<String>,
    position: i32,
    total: i64,
    current: bool,
    provider: Option<String>,
    url: Option<String>,
    thumbnail_url: Option<String>,
}

/// $1 the episode, $2 and $3 the first and last number of a mapped part.
const EPISODES: &str = "
WITH own AS (SELECT e.season_id,e.number,e.item_id FROM items i
    JOIN episodes e ON e.item_id=i.id WHERE i.uuid=$1),
  list AS (
    SELECT e.item_id,e.number,row_number() OVER (ORDER BY e.number) AS n,
      count(*) OVER () AS total,e.item_id=own.item_id AS current,own.season_id
    FROM own JOIN episodes e ON e.season_id=own.season_id
    WHERE $2::int IS NULL OR e.number BETWEEN $2 AND $3),
  at AS (SELECT n FROM list WHERE current)
SELECT p.uuid AS parent,p.title AS parent_title,i.uuid AS id,i.title,NULL::int AS medium,
  NULL::text AS number,l.number AS position,l.total,l.current,a.provider,a.url,a.thumbnail_url
FROM at JOIN list l ON l.n BETWEEN at.n-1 AND at.n+1
JOIN items i ON i.id=l.item_id JOIN items p ON p.id=l.season_id
LEFT JOIN artwork a ON a.id=i.image_id ORDER BY l.n";

/// $1 the song, $2 the release that the visitor came from.
const TRACKS: &str = "
WITH own AS (SELECT t.release_id,t.disc_id,t.part,t.position
    FROM items i JOIN tracks t ON t.song_id=i.id WHERE i.uuid=$1
    ORDER BY (t.release_id=(SELECT id FROM items WHERE uuid=$2)) DESC NULLS LAST,
      t.release_id,t.disc_id,t.part,t.position LIMIT 1),
  list AS (
    SELECT t.release_id,t.song_id,t.title,d.position::int AS medium,t.number,
      t.position::int AS position,
      row_number() OVER (ORDER BY d.position,t.part,t.position) AS n,count(*) OVER () AS total,
      (t.disc_id,t.part,t.position)=(own.disc_id,own.part,own.position) AS current
    FROM own JOIN tracks t ON t.release_id=own.release_id
    JOIN discs d ON d.id=t.disc_id),
  at AS (SELECT n FROM list WHERE current)
SELECT p.uuid AS parent,p.title AS parent_title,i.uuid AS id,
  coalesce(l.title,i.title) AS title,l.medium,l.number,l.position,l.total,l.current,
  a.provider,a.url,a.thumbnail_url
FROM at JOIN list l ON l.n BETWEEN at.n-1 AND at.n+1
JOIN items i ON i.id=l.song_id JOIN items p ON p.id=l.release_id
LEFT JOIN artwork a ON a.id=coalesce(i.image_id,p.image_id) ORDER BY l.n";

// A recording may occur on multiple editions. Prefer the actual track list
// used to open it.
pub(super) async fn sequence(
    pool: &PgPool,
    id: Uuid,
    kind: &str,
    from: Option<Uuid>,
    range: Option<&SeasonRange>,
) -> Result<String, ApiError> {
    let track = kind == "recording";
    let query = sqlx::query_as(if track { TRACKS } else { EPISODES }).bind(id);
    let rows: Vec<Step> = if track {
        query.bind(from)
    } else {
        query
            .bind(range.map(|part| part.first_episode))
            .bind(range.map(|part| part.last_episode))
    }
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let Some(at) = rows.iter().position(|r| r.current) else {
        return Ok(String::new());
    };
    let row = &rows[at];
    let mut parent_url = format!("/catalog/{}", row.parent);
    let mut parent_title = row.parent_title.clone();
    let mut shift = 0;
    if let Some(part) = range.filter(|p| !track && p.entity_id != Some(row.parent)) {
        parent_title = format!("Season {}", part.season);
        shift = part.first_episode - 1;
        write!(parent_url, "?order=thexem&amp;season={}", part.season).unwrap();
    }
    let name = if track { "Track" } else { "Episode" };
    let disc = row
        .medium
        .filter(|d| *d > 1)
        .map(|d| format!("Disc {d} · "))
        .unwrap_or_default();
    let number = |step: &Step| {
        step.number
            .as_deref()
            .map(esc)
            .unwrap_or_else(|| (step.position - shift).to_string())
    };
    // Neighbours show their still or cover so the next step is recognisable.
    let adjacent = |step: Option<&Step>, action: &str, arrow: &str| {
        let Some(step) = step else {
            return r#"<span class="step"></span>"#.into();
        };
        let thumb = sections::link_image(&Link {
            relation: if track { "track" } else { "episode" }.into(),
            source: step.provider.clone(),
            image: step.url.clone(),
            image_thumbnail: step.thumbnail_url.clone(),
            ..Default::default()
        })
        .map(|url| {
            format!(
                r#"<span class="art {}"><img src="{}" alt="" loading="lazy"></span>"#,
                if track { "square" } else { "still" },
                esc(&url)
            )
        })
        .unwrap_or_default();
        format!(
            r#"<a class="step step-{}" href="/catalog/{}?from={}" aria-label="{action}: {}">{}{thumb}<span><small>{action} · {name} {}</small><b>{}</b></span></a>"#,
            action.to_lowercase(),
            step.id,
            row.parent,
            esc(&step.title),
            icon(arrow),
            number(step),
            esc(&step.title)
        )
    };
    Ok(format!(
        r#"<nav class="sequence" aria-label="{name} navigation">{}<a class="step-home" href="{parent_url}"><small>{}</small><b>{disc}{name} {} of {}</b></a>{}</nav>"#,
        adjacent(at.checked_sub(1).map(|i| &rows[i]), "Previous", "left"),
        esc(&parent_title),
        number(row),
        row.total,
        adjacent(rows.get(at + 1), "Next", "right")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_saved_language_has_its_own_address() {
        let saved = ["ja-JP".to_owned(), "en-US".to_owned(), "und".to_owned()];
        let mut card = ui::Card::plain("/catalog/a", "A", "");
        localize(&mut card, &saved, "ja-JP");
        assert_eq!(card.path, "/catalog/a?lang=ja");
        assert_eq!(card.language.as_deref(), Some("ja"));
        assert_eq!(
            card.alternates,
            [
                ("en".to_owned(), "/catalog/a".to_owned()),
                ("ja".to_owned(), "/catalog/a?lang=ja".to_owned())
            ]
        );
        // A language with no saved text points at the English page.
        let mut card = ui::Card::plain("/catalog/a", "A", "");
        localize(&mut card, &saved, "da-DK");
        assert_eq!(card.path, "/catalog/a");
        assert_eq!(card.language, None);
    }
}
