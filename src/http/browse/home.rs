//! Heya's own pages: what Heya is, and where it will be downloaded from.
use super::*;
use crate::archive::{self, ClickHouse};
use axum::{
    extract::RawQuery,
    response::{IntoResponse, Redirect},
};

// Only what Heya v3 is built on, or what this catalogue already does. No promises.
const FEATURES: [(&str, &str, &str); 6] = [
    (
        "box",
        "Built in Rust",
        "A Rust server and background worker on PostgreSQL, with a job queue for the slow work.",
    ),
    (
        "layers",
        "A native app",
        "The Heya client is built with Native Shell.",
    ),
    (
        "movie",
        "Native playback",
        "Decoding and playback through ffmpeg and libmpv.",
    ),
    (
        "catalog",
        "One metadata source",
        "Heya Metadata reconciles TMDB, TheTVDB, AniDB, MusicBrainz and more behind one ID per title.",
    ),
    (
        "anime",
        "Anime that lines up",
        "Season orders from TheXEM, AniDB and TheTVDB, so split cours match the way they aired.",
    ),
    (
        "music",
        "Music, grouped",
        "Albums and their editions grouped across MusicBrainz, Deezer, Apple Music and Discogs.",
    ),
];

async fn published_posters() -> anyhow::Result<Vec<sqlx::types::Json<Vec<Image>>>> {
    let db = ClickHouse::connect()?;
    if crate::catalog::served::ON {
        let ids: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT entity_id,language FROM (
                SELECT entity_id,language FROM projection
                WHERE main AND visible AND has_cover AND kind IN ('movie','tv','anime')
                ORDER BY votes DESC LIMIT 500
             ) known ORDER BY random() LIMIT 60",
        )
        .fetch_all(crate::catalog::served::pool()?)
        .await?;
        return posters(&db, ids).await;
    }
    let rows = db
        .query(
            "SELECT entity_id,language FROM heya_catalog
            WHERE deleted=0 AND kind IN ('movie','tv','anime') AND language='en-US' AND has_cover
            ORDER BY rand() LIMIT 60 FORMAT JSONCompactEachRow",
            &[],
            vec![],
        )
        .await?;
    let ids = rows
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    posters(&db, ids).await
}

async fn posters(
    db: &ClickHouse,
    ids: Vec<(Uuid, String)>,
) -> anyhow::Result<Vec<sqlx::types::Json<Vec<Image>>>> {
    let mut art = data::artwork(db, &ids).await?;
    Ok(ids
        .into_iter()
        .filter_map(|(id, _)| {
            let mut posters = art.remove(&id)?;
            posters
                .retain(|a| matches!(a.category.as_str(), "poster" | "movieposter" | "tvposter"));
            posters.sort_by_key(|a| std::cmp::Reverse(a.likes.unwrap_or_default()));
            posters.truncate(3);
            Some(sqlx::types::Json(posters))
        })
        .collect())
}

pub(super) async fn landing(
    State(pool): State<PgPool>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    // The catalogue used to live here. Keep its old addresses working.
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        let mut url = reqwest::Url::parse("http://localhost/catalog").expect("fixed URL");
        url.set_query(Some(&query));
        let path = &url.as_str()["http://localhost".len()..];
        return Ok(Redirect::permanent(path).into_response());
    }
    let art: Vec<sqlx::types::Json<Vec<Image>>> = if archive::catalog_enabled() {
        published_posters().await.map_err(ApiError::unavailable)?
    } else {
        sqlx::query_scalar(
        "SELECT coalesce((SELECT jsonb_agg(a) FROM (SELECT a FROM jsonb_array_elements(p.body->'artwork') a
            WHERE a->>'category' IN ('poster','movieposter','tvposter')
            ORDER BY coalesce((a->>'likes')::bigint,0) DESC LIMIT 3) x),'[]'::jsonb)
         FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
         WHERE e.kind IN ('movie','tv','anime') AND p.language='en-US' ORDER BY random() LIMIT 60",
    )
    .fetch_all(&pool)
    .await
    .map_err(ApiError::unavailable)?
    };
    let s = crate::stats::read(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    let mut wall = String::new();
    for (i, url) in art.iter().filter_map(|a| cover(a)).take(30).enumerate() {
        write!(
            wall,
            r#"<span class="art portrait"><img src="{}" alt=""{}></span>"#,
            esc(&url),
            if i < 12 { "" } else { r#" loading="lazy""# }
        )
        .unwrap();
    }
    let mut out = format!(
        r#"<section class="home-hero"><div class="poster-wall" aria-hidden="true">{wall}</div><div class="home-copy"><p class="eyebrow">Self-hosted media server</p><h1>Films, shows, anime and music. <span>At home.</span></h1><p>Heya is a self-hosted media server written in Rust, with a native app built on Native Shell and playback through ffmpeg and libmpv.</p><div class="home-actions"><a class="action" href="/download">{}Download</a><a class="ghost" href="/catalog">Browse the catalogue{}</a></div><p class="home-note">In active development. The first release is on its way.</p></div></section>"#,
        icon("download"),
        icon("go")
    );
    out.push_str(r#"<section class="home-section"><div class="home-heading"><p class="eyebrow">What it does</p><h2>Everything your media needs, in one place</h2></div><div class="feature-grid">"#);
    for (glyph, name, text) in FEATURES {
        write!(
            out,
            r#"<article><span class="feature-icon">{}</span><h3>{name}</h3><p>{text}</p></article>"#,
            icon(glyph)
        )
        .unwrap();
    }
    write!(
        out,
        r#"</div></section><section class="home-metadata"><div><p class="eyebrow">Heya Metadata</p><h2>Metadata, already reconciled</h2><p>TMDB, TheTVDB, AniDB, MusicBrainz and more, merged behind one ID for every title. The catalogue on this site is that service, so Heya can stay focused on your libraries and your playback.</p><div class="home-actions"><a class="ghost" href="/catalog">Browse the catalogue{0}</a><a class="ghost" href="/providers">See the providers{0}</a></div></div><dl class="home-stats"><div><dt>Published records</dt><dd>{1}</dd></div><div><dt>Movies</dt><dd>{2}</dd></div><div><dt>TV shows</dt><dd>{3}</dd></div><div><dt>Anime</dt><dd>{4}</dd></div><div><dt>Music</dt><dd>{5}</dd></div><div><dt>Providers</dt><dd>{6}</dd></div></dl></section>"#,
        icon("go"),
        s.catalog.total,
        s.catalog.movies,
        s.catalog.tv,
        s.catalog.anime,
        s.catalog.music,
        s.providers.len()
    )
    .unwrap();
    let card = ui::Card {
        data: Some(super::schema::site()),
        ..ui::Card::plain(
            "/",
            "Heya",
            "Heya is a self-hosted media server for films, shows, anime and music, with a shared metadata catalogue.",
        )
    };
    Ok(
        ui::page_with_card("Self-hosted media server", "home", "", "", Some(&card), out)
            .into_response(),
    )
}

pub(super) async fn download() -> Html<String> {
    let mut out = String::from(
        r#"<div class="page-title"><h1>Download Heya</h1></div><p class="lead">Heya isn't released yet. The server and the app will appear here with the first alpha.</p><div class="platforms">"#,
    );
    for (glyph, name, text, status) in [
        (
            "box",
            "Heya server",
            "The Rust media server and its background worker, on PostgreSQL.",
            "Coming soon",
        ),
        (
            "layers",
            "Heya app",
            "The native client, built with Native Shell, with playback through ffmpeg and libmpv.",
            "Coming soon",
        ),
        (
            "catalog",
            "Heya Metadata",
            "The shared catalogue Heya reads from. It's running now, and it's this site.",
            "Live",
        ),
    ] {
        write!(
            out,
            r#"<article class="platform"><span class="feature-icon">{}</span><h2>{name}</h2><p>{text}</p><span class="soon">{status}</span></article>"#,
            icon(glyph)
        )
        .unwrap();
    }
    write!(
        out,
        r#"</div><p class="home-note">Until then, <a href="/catalog">browse the catalogue{}</a> that Heya's metadata comes from.</p>"#,
        icon("go")
    )
    .unwrap();
    let card = ui::Card::plain(
        "/download",
        "Download Heya",
        "The Heya server and app for each platform, from the first alpha release.",
    );
    ui::page_with_card("Download", "download", "", "", Some(&card), out)
}
