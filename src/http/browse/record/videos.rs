//! The artist's saved credits. Opening this tab never queues a provider search.
use super::*;
use crate::movies::video::valid_id;
use heya_metadata_api::{MusicVideoCatalog, VideoEvidence, VideoWork};

const PAGE: usize = 24;

fn upload(video: &VideoWork) -> Option<&str> {
    video
        .sources
        .iter()
        .filter_map(|s| s.youtube.as_deref())
        .find(|id| valid_id(id))
}

fn source_link(source: &VideoEvidence) -> Option<(&'static str, &str)> {
    let (label, prefix) = match source.provider.as_str() {
        "musicbrainz" => ("MusicBrainz", "https://musicbrainz.org/recording/"),
        "imvdb" => ("IMVDb", "https://imvdb.com/video/"),
        "audiodb" => ("TheAudioDB", "https://www.theaudiodb.com/track/"),
        _ => return None,
    };
    let url = source.url.as_deref()?;
    url.starts_with(prefix).then_some((label, url))
}

fn title(video: &VideoWork) -> String {
    // YouTube search snippets can contain encoded punctuation. Escape the
    // resulting plain text at the same boundary as every other title.
    if video.id.starts_with("youtube:") {
        video
            .title
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&")
    } else {
        video.title.clone()
    }
}

fn card(out: &mut String, video: &VideoWork) {
    let name = esc(&title(video));
    let youtube = upload(video);
    let mut links = Vec::new();
    for source in &video.sources {
        if let Some(link) = source_link(source)
            && !links.contains(&link)
        {
            links.push(link);
        }
    }
    let mut uploads = Vec::new();
    for id in video.sources.iter().filter_map(|s| s.youtube.as_deref()) {
        if valid_id(id) && !uploads.contains(&id) {
            uploads.push(id);
        }
    }
    let mut facts = Vec::new();
    if let Some(year) = video.year {
        facts.push(year.to_string());
    }
    if let Some(version) = &video.version {
        facts.push(esc(version));
    }
    if video.featured {
        facts.push("Featured artist".into());
    }
    if let Some(director) = video.sources.iter().find_map(|s| s.director.as_deref()) {
        facts.push(format!("Directed by {}", esc(director)));
    }
    let length = video.length_ms.filter(|ms| *ms >= 1000).map(|ms| {
        let seconds = ms / 1000;
        format!("{}:{:02}", seconds / 60, seconds % 60)
    });
    out.push_str("<li>");
    if let Some(id) = youtube {
        write!(out, r#"<a class="clip-watch" href="https://www.youtube.com/watch?v={id}" target="_blank" rel="noopener noreferrer"><span class="clip-frame"><img src="https://i.ytimg.com/vi/{id}/mqdefault.jpg" loading="lazy" referrerpolicy="no-referrer" width="320" height="180" alt="">{}"#, icon("play")).unwrap();
        if let Some(length) = length {
            write!(out, "<small>{length}</small>").unwrap();
        }
        write!(out, r#"</span><strong>{name}</strong></a>"#).unwrap();
    } else {
        if let Some(length) = length {
            facts.push(length);
        }
        if let Some((_, url)) = links.first() {
            write!(out, r#"<a href="{}" target="_blank" rel="noopener noreferrer"><strong>{name}</strong></a>"#, esc(url)).unwrap();
        } else {
            write!(out, "<strong>{name}</strong>").unwrap();
        }
    }
    if !facts.is_empty() {
        write!(out, "<p>{}</p>", facts.join(" · ")).unwrap();
    }
    out.push_str(r#"<div class="clip-links">"#);
    for (index, id) in uploads.iter().enumerate() {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!(" {}", index + 1)
        };
        write!(out, r#"<a href="https://www.youtube.com/watch?v={id}" target="_blank" rel="noopener noreferrer">YouTube{suffix}{}</a>"#, icon("launch")).unwrap();
    }
    for (label, url) in links {
        write!(
            out,
            r#"<a href="{}" target="_blank" rel="noopener noreferrer">{label}{}</a>"#,
            esc(url),
            icon("launch")
        )
        .unwrap();
    }
    out.push_str("</div></li>");
}

fn matches(video: &VideoWork, query: &str) -> bool {
    query.is_empty()
        || title(video).to_lowercase().contains(query)
        || video
            .version
            .iter()
            .any(|v| v.to_lowercase().contains(query))
        || video
            .sources
            .iter()
            .any(|s| s.director.iter().any(|d| d.to_lowercase().contains(query)))
}

pub(super) fn render(
    mut catalog: MusicVideoCatalog,
    view: &View,
    lang: &str,
    from: &str,
) -> String {
    let candidates = view.relation.as_deref() == Some("candidates");
    let filter = view.video_q.as_deref().unwrap_or_default().trim();
    let query = filter.to_lowercase();
    let base = format!("?{}tab=videos{from}", language::query(lang));
    let section = if candidates {
        "&amp;relation=candidates"
    } else {
        ""
    };
    let mut out = String::from(
        r#"<section class="clips" aria-label="Music videos"><div class="toolbar"><nav class="tabs" aria-label="Video lists">"#,
    );
    write!(out, r##"<a href="{base}#details"{}>Catalogue <small>{}</small></a><a href="{base}&amp;relation=candidates#details"{}>Unverified <small>{}</small></a></nav>"##, active(!candidates), catalog.confirmed, active(candidates), catalog.candidates).unwrap();
    if catalog.confirmed + catalog.candidates > 0 {
        write!(out, r##"<form class="clip-filter" action="#details" method="get"><label class="search">{}<input type="search" name="video_q" aria-label="Filter music videos" placeholder="Title, version or director…" maxlength="160" value="{}"></label>"##, icon("search"), esc(filter)).unwrap();
        if lang != "en-US" {
            write!(
                out,
                r#"<input type="hidden" name="lang" value="{}">"#,
                language::param(lang)
            )
            .unwrap();
        }
        if candidates {
            out.push_str(r#"<input type="hidden" name="relation" value="candidates">"#);
        }
        form_fields(&mut out, view);
        out.push_str(r#"<button type="submit">Filter</button></form>"#);
    }
    out.push_str("</div>");
    if candidates {
        out.push_str(r#"<p class="clip-note">These suggestions may include covers, reactions or other artists. They do not count towards the catalogue.</p>"#);
    }
    if catalog.pending {
        out.push_str(r#"<p class="clip-note">More video information is pending.</p>"#);
    }
    catalog
        .videos
        .retain(|v| v.candidate == candidates && matches(v, &query));
    let items = &mut catalog.videos;
    // Keep distinct cuts, even for identical titles. Show watchable entries first.
    items.sort_by_key(|v| (upload(v).is_none(), std::cmp::Reverse(v.year)));
    let total = items.len();
    let offset = (view.offset as usize / PAGE).min(total.saturating_sub(1) / PAGE) * PAGE;
    let end = (offset + PAGE).min(total);
    if !filter.is_empty() {
        write!(out, r##"<p class="clip-note">{} for “{}” · <a href="{base}{section}#details">Clear filter</a></p>"##, plural(total, "result"), esc(filter)).unwrap();
    } else if total == 0 {
        let empty = if candidates {
            "No unverified suggestions."
        } else {
            "No music videos in the catalogue yet."
        };
        write!(out, r#"<p class="clip-note">{empty}</p>"#).unwrap();
    }
    let page = &items[offset..end];
    let split = page.partition_point(|v| upload(v).is_some());
    for (class, rows) in [("clip-grid", &page[..split]), ("clip-list", &page[split..])] {
        if !rows.is_empty() {
            write!(out, r#"<ul class="{class}">"#).unwrap();
            for row in rows {
                card(&mut out, row);
            }
            out.push_str("</ul>");
        }
    }
    if total > PAGE {
        let mut href = format!("{base}{section}");
        if !filter.is_empty() {
            write!(
                href,
                "&amp;video_q={}",
                percent_encoding::utf8_percent_encode(filter, percent_encoding::NON_ALPHANUMERIC)
            )
            .unwrap();
        }
        out.push_str(r#"<nav class="paging" aria-label="Music video pages">"#);
        if offset > 0 {
            write!(
                out,
                r##"<a href="{href}&amp;offset={}#details" rel="prev">Previous</a>"##,
                offset - PAGE
            )
            .unwrap();
        }
        write!(out, "<span>{}–{end} of {total}</span>", offset + 1).unwrap();
        if end < total {
            write!(
                out,
                r##"<a href="{href}&amp;offset={end}#details" rel="next">Next</a>"##
            )
            .unwrap();
        }
        out.push_str("</nav>");
    }
    out.push_str("</section>");
    out
}
