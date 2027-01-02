//! The concerts of an artist. Their sources allow only a short while of keeping,
//! so they are asked when somebody opens the artist, and never ahead.
use aide::axum::{ApiRouter, routing::get_with};
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use heya_metadata_api::{
    ArtistConcerts, ArtistNews, Concert, ConcertSong, ConcertSource, NewsStory,
};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError,
    shared::{self, Reader},
    ui,
};
use crate::catalog::{access, more};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/artists/{id}/concerts",
        get_with(read, |op| {
            shared::open("Music", op)
                .id("artistConcerts")
                .summary("Read an artist's concerts")
                .description("Coming concerts and what was played at past ones. Ask when somebody opens the artist, and not ahead: this asks the sources again when what they said is old, and says so in `reading`. What is there comes at once. Do not keep it for longer than a day.")
                .response::<200, Json<ArtistConcerts>>()
        }),
    )
    .api_route(
        "/v1/artists/{id}/news",
        get_with(news, |op| {
            shared::open("Music", op)
                .id("artistNews")
                .summary("Read titles of music papers about an artist")
                .description("Stories of the last 30 days whose title and tags name the artist, the newest first, up to 20. Only the title and the link: name the paper beside it. An artist has none when somebody else of the name has albums too. Reads saved data only.")
                .response::<200, Json<ArtistNews>>()
        }),
    )
}

async fn news(
    State(pool): State<PgPool>,
    Path(artist): Path<ConcertsOf>,
) -> Result<Json<ArtistNews>, ApiError> {
    papers(&pool, artist.id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))
}

pub(super) async fn news_page(pool: &PgPool, id: Uuid) -> Result<String, ApiError> {
    use std::fmt::Write;
    use ui::{esc, icon};

    let stories = papers(pool, id)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))?
        .stories;
    let mut html = String::from(r#"<section class="artist-news"><h2>Music news</h2>"#);
    if stories.is_empty() {
        html.push_str("<p>No stories matched this artist in the last 30 days.</p>");
    } else {
        html.push_str("<ul>");
        for story in stories {
            if !story.url.starts_with("https://") {
                continue;
            }
            let day = story.published_at.split('T').next().unwrap_or_default();
            write!(html, r#"<li><small><a href="{}">{}</a> · <time datetime="{}">{}</time></small><a href="{}" target="_blank" rel="noopener noreferrer">{}{}</a></li>"#, esc(&story.paper_url), esc(&story.paper), esc(&story.published_at), esc(day), esc(&story.url), esc(&story.title), icon("launch")).unwrap();
        }
        html.push_str("</ul>");
    }
    Ok(html + "</section>")
}

async fn papers(pool: &PgPool, id: Uuid) -> Result<Option<ArtistNews>> {
    let id = access::open_id(pool, id).await?;
    let item: Option<i32> =
        sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1 AND kind='artist'")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some(item) = item else {
        return Ok(None);
    };
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT s.key,n.title,n.url,
             to_char(n.published_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
         FROM source_news_items l JOIN source_news n ON n.id=l.news_id
         JOIN sources s ON s.id=n.source_id JOIN source_rules r ON r.provider=s.provider AND r.public
         WHERE l.item_id=$1
           AND (r.keep_days IS NULL OR n.published_at>now()-make_interval(days=>r.keep_days))
         ORDER BY n.published_at DESC,n.id DESC LIMIT 20",
    )
    .bind(item)
    .fetch_all(pool)
    .await?;
    let stories = rows
        .into_iter()
        .filter_map(|(key, title, url, published_at)| {
            // A paper that was taken out shows nothing more.
            let paper = more::news::PAPERS.iter().find(|paper| paper.key == key)?;
            Some(NewsStory {
                title,
                url,
                published_at,
                paper: paper.name.into(),
                paper_url: paper.site.into(),
            })
        })
        .collect();
    Ok(Some(ArtistNews {
        artist_id: id,
        stories,
    }))
}

#[derive(Deserialize, JsonSchema)]
struct ConcertsOf {
    id: Uuid,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i32,
    provider: String,
    day: String,
    external_id: String,
    starts_at: Option<String>,
    local_time: Option<String>,
    status: String,
    title: Option<String>,
    tour: Option<String>,
    venue: Option<String>,
    city: Option<String>,
    country: Option<String>,
    url: Option<String>,
    coming: bool,
}

type SongRow = (
    i32,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

async fn read(
    reader: Reader,
    State(pool): State<PgPool>,
    Path(artist): Path<ConcertsOf>,
) -> Result<Json<ArtistConcerts>, ApiError> {
    concerts(&reader, &pool, artist.id)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_cached"))
}

async fn concerts(reader: &Reader, pool: &PgPool, id: Uuid) -> Result<Option<ArtistConcerts>> {
    let id = access::open_id(pool, id).await?;
    let item: Option<i32> =
        sqlx::query_scalar("SELECT id FROM items WHERE uuid=$1 AND kind='artist'")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some(item) = item else {
        return Ok(None);
    };
    let shown: Vec<String> = sqlx::query_scalar(
        "SELECT provider FROM source_rules WHERE public AND provider=ANY($1) ORDER BY 1",
    )
    .bind(more::CONCERTS)
    .fetch_all(pool)
    .await?;
    if !shown.is_empty() && reader.may_ask("concerts") {
        for source in shown.iter().filter_map(|name| more::reader(name)) {
            more::ask(pool, source, &[id]).await?;
        }
    }
    let reading = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM sources WHERE provider=ANY($1) AND section='artist'
           AND key=$2 AND state IN ('waiting','running') AND attempts<3)",
    )
    .bind(&shown)
    .bind(id.to_string())
    .fetch_one(pool)
    .await?;
    // A row past its end may still wait to be deleted. It does not show.
    let sources: Vec<(i32, String, Option<String>, String)> = sqlx::query_as(
        "SELECT r.source_id,r.provider,r.url,
             to_char(r.read_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
         FROM source_records r JOIN source_rules k ON k.provider=r.provider
         WHERE r.item_id=$1 AND r.provider=ANY($2)
           AND (k.keep_days IS NULL OR r.read_at>now()-make_interval(days=>k.keep_days))
         ORDER BY r.provider",
    )
    .bind(item)
    .bind(&shown)
    .fetch_all(pool)
    .await?;
    let from: Vec<i32> = sources.iter().map(|source| source.0).collect();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT c.id,r.provider,c.day::text AS day,
             to_char(c.starts_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS starts_at,
             c.external_id,to_char(c.local_time,'HH24:MI') AS local_time,
             c.status,c.title,c.tour,c.venue,c.city,c.country,c.url,
             c.day>=current_date AND c.status<>'over' AS coming
         FROM source_concerts c JOIN source_records r ON r.source_id=c.source_id
         WHERE c.source_id=ANY($1) AND c.url IS NOT NULL ORDER BY c.day,c.starts_at,c.id",
    )
    .bind(&from)
    .fetch_all(pool)
    .await?;
    let ids: Vec<i32> = rows.iter().map(|row| row.id).collect();
    let songs: Vec<SongRow> = sqlx::query_as(
        "SELECT concert_id,title,part,original_artist,note,tape FROM source_concert_songs
         WHERE concert_id=ANY($1) ORDER BY concert_id,position",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut answer = ArtistConcerts {
        artist_id: id,
        reading,
        sources: sources
            .into_iter()
            .map(|(_, provider, url, read_at)| ConcertSource {
                name: ui::provider(&provider).to_owned(),
                provider,
                url,
                read_at,
            })
            .collect(),
        ..Default::default()
    };
    for row in rows {
        let played = songs.iter().filter(|song| song.0 == row.id);
        let concert = Concert {
            provider: row.provider,
            day: row.day,
            id: row.external_id,
            starts_at: row.starts_at,
            local_time: row.local_time,
            status: row.status,
            title: row.title,
            tour: row.tour,
            venue: row.venue,
            city: row.city,
            country: row.country,
            url: row.url,
            songs: played
                .map(|song| ConcertSong {
                    title: song.1.clone(),
                    part: song.2.clone(),
                    original_artist: song.3.clone(),
                    note: song.4.clone(),
                    tape: song.5,
                })
                .collect(),
        };
        if row.coming {
            answer.coming.push(concert);
        } else {
            answer.past.push(concert);
        }
    }
    answer.past.reverse();
    Ok(Some(answer))
}
