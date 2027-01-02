//! Artist video discovery. A query supplies leads, never proof of identity.
use super::{Canary, Manners, Proof, Read, Reader, Record, Request, Target};
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(super) struct Imvdb;
pub(super) struct Youtube;

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Clip {
    pub id: String,
    pub title: String,
    pub youtube: String,
    pub year: Option<i32>,
    pub director: Option<String>,
    pub channel: Option<String>,
    pub url: Option<String>,
    pub candidate: bool,
    pub featured: bool,
    pub version: Option<String>,
}

fn text(value: &Value) -> Option<String> {
    let word = value.as_str()?.trim();
    (!word.is_empty() && word.len() <= 1500).then(|| word.to_owned())
}

fn upload(value: &Value) -> Option<String> {
    text(value).filter(|v| {
        v.len() == 11
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn slug(address: &str) -> Option<String> {
    let url = reqwest::Url::parse(address).ok()?;
    if !matches!(url.host_str()?, "imvdb.com" | "www.imvdb.com") {
        return None;
    }
    let slug = url.path().strip_prefix("/n/")?.trim_end_matches('/');
    (!slug.is_empty()
        && slug.len() <= 200
        && slug.starts_with(|c: char| c.is_ascii_alphanumeric())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
    .then(|| slug.to_owned())
}

/// The catalog links the public profile. Only its numeric ID is needed to
/// request the credits from the API. Never send the key to the profile.
fn entity_id(body: &[u8]) -> Option<u64> {
    let page = std::str::from_utf8(body).ok()?;
    let (_, value) = page.split_once("class=\"entityId\"><strong>ID:</strong>")?;
    let id = value.split_once('<')?.0.trim().parse().ok()?;
    (id > 0).then_some(id)
}

fn results(target: &Target, clips: Vec<Clip>) -> Read {
    if clips.is_empty() {
        return Read::Missing;
    }
    let mut record = Record::new(Proof::Name, target.item.to_string(), target.title.clone());
    record.clips = clips;
    Read::Record(Box::new(record))
}

fn key(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

impl Reader for Imvdb {
    fn provider(&self) -> &'static str {
        "imvdb"
    }

    fn manners(&self) -> Manners {
        Manners {
            interval_ms: 1500,
            jobs_a_day: Some(250),
            keep_days: Some(25),
            again_after_days: 7,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist"]
    }

    fn secret(&self) -> Option<String> {
        key("HEYA_METADATA_IMVDB_KEY")
    }

    fn ask(&self, target: &Target, step: Option<&str>, secret: &str) -> Option<Request> {
        if target.section != "artist" {
            return None;
        }
        let name = target.addresses.iter().find_map(|s| slug(s))?;
        let mut request = Request {
            host: "imvdb.com",
            ..Default::default()
        };
        if let Some(step) = step {
            let id = step.parse::<u64>().ok()?;
            request.path = format!("/api/v1/entity/{id}");
            request.header = Some(("IMVDB-APP-KEY", secret.into()));
            request.query = vec![("include", "artist_videos,featured_videos".into())];
        } else {
            request.path = format!("/n/{name}");
        }
        Some(request)
    }

    fn read(&self, target: &Target, step: Option<&str>, body: &[u8]) -> Read {
        if step.is_none() && body.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<') {
            return match entity_id(body) {
                Some(id) => Read::Next(id.to_string()),
                None => Read::Broken("expected an IMVDb artist ID".into()),
            };
        }
        let Ok(answer) = serde_json::from_slice::<Value>(body) else {
            return Read::Broken("expected an IMVDb answer".into());
        };
        let slugs: Vec<_> = target.addresses.iter().filter_map(|s| slug(s)).collect();
        if !text(&answer["slug"]).is_some_and(|s| slugs.contains(&s))
            || step.is_some_and(|s| number(&answer["id"]) != s.parse().ok())
        {
            return Read::Broken("IMVDb artist did not match the catalog link".into());
        }
        let Some(rows) = answer["artist_videos"]["videos"].as_array() else {
            return Read::Broken("invalid IMVDb credits".into());
        };
        let guests = answer["featured_artist_videos"]["videos"].as_array();
        let mut clips = Vec::new();
        for (index, row) in rows.iter().chain(guests.into_iter().flatten()).enumerate() {
            let featured = index >= rows.len();
            let (Some(id), Some(title), Some(artists)) = (
                number(&row["id"]).filter(|id| *id > 0),
                text(&row["song_title"]),
                row["artists"].as_array(),
            ) else {
                return Read::Broken("incomplete IMVDb video".into());
            };
            let credits: Vec<_> = artists
                .iter()
                .chain(row["featured_artists"].as_array().into_iter().flatten())
                .collect();
            let proven = featured
                || credits.iter().any(|a| {
                    text(&a["slug"]).is_some_and(|s| slugs.contains(&s))
                        || a["url"]
                            .as_str()
                            .and_then(slug)
                            .is_some_and(|s| slugs.contains(&s))
                });
            if !proven
                && !credits.iter().any(|a| {
                    text(&a["name"])
                        .is_some_and(|s| s.to_lowercase() == target.title.to_lowercase())
                })
            {
                continue;
            }
            let link = text(&row["url"]).filter(|url| {
                url.starts_with("https://imvdb.com/video/") && !url.contains(['?', '#'])
            });
            let clip = Clip {
                id: id.to_string(),
                title,
                year: number(&row["year"])
                    .filter(|y| (1880..=2200).contains(y))
                    .map(|y| y as i32),
                director: text(&row["directors"][0]["name"]),
                url: link,
                candidate: !proven,
                featured,
                version: text(&row["version_name"]),
                ..Default::default()
            };
            let before = clips.len();
            for source in row["sources"].as_array().into_iter().flatten().take(32) {
                if source["source"] == "youtube"
                    && let Some(youtube) = upload(&source["source_data"])
                {
                    clips.push(Clip {
                        youtube,
                        ..clip.clone()
                    });
                }
            }
            if clips.len() == before {
                clips.push(clip);
            }
        }
        results(target, clips)
    }

    fn canaries(&self) -> Vec<Canary> {
        Vec::new()
    }
}

impl Reader for Youtube {
    fn provider(&self) -> &'static str {
        "youtube"
    }

    fn manners(&self) -> Manners {
        // This is the existing playback provider. Admission already charges it.
        Manners {
            interval_ms: 400,
            jobs_a_day: None,
            keep_days: Some(25),
            again_after_days: 14,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist"]
    }

    fn secret(&self) -> Option<String> {
        key("HEYA_METADATA_YOUTUBE_API_KEY")
            .or_else(|| std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").map(|_| "made-up".into()))
    }

    fn ask(&self, target: &Target, _: Option<&str>, secret: &str) -> Option<Request> {
        (target.section == "artist" && !target.title.trim().is_empty()).then(|| Request {
            host: "www.googleapis.com",
            path: "/youtube/v3/search".into(),
            header: Some(("x-goog-api-key", secret.into())),
            query: vec![
                ("part", "snippet".into()),
                ("type", "video".into()),
                ("videoCategoryId", "10".into()),
                ("maxResults", "50".into()),
                ("q", format!("{} music video", target.title)),
                (
                    "fields",
                    "items(id/videoId,snippet(title,channelId))".into(),
                ),
            ],
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, _: Option<&str>, body: &[u8]) -> Read {
        let Ok(answer) = serde_json::from_slice::<Value>(body) else {
            return Read::Broken("expected a YouTube answer".into());
        };
        let Some(rows) = answer["items"].as_array().filter(|r| r.len() <= 50) else {
            return Read::Broken("invalid YouTube results".into());
        };
        let mut clips = Vec::new();
        for row in rows {
            let (Some(id), Some(title)) = (
                upload(&row["id"]["videoId"]),
                text(&row["snippet"]["title"]),
            ) else {
                return Read::Broken("incomplete YouTube result".into());
            };
            clips.push(Clip {
                id: id.clone(),
                title,
                url: Some(format!("https://www.youtube.com/watch?v={id}")),
                youtube: id,
                channel: text(&row["snippet"]["channelId"]),
                candidate: true,
                ..Default::default()
            });
        }
        results(target, clips)
    }

    fn canaries(&self) -> Vec<Canary> {
        Vec::new()
    }
}

pub(super) async fn save(
    tx: &mut Transaction<'_, Postgres>,
    source: i32,
    record: &Record,
) -> Result<()> {
    let mut clips = record.clips.clone();
    for video in &record.videos {
        if video.site == "youtube" {
            clips.push(Clip {
                id: record.external_id.clone(),
                title: record.title.clone(),
                director: video.director.clone(),
                youtube: video.key.clone(),
                url: record.url.clone(),
                ..Default::default()
            });
        }
    }
    if clips.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO source_music_videos(source_id,external_id,title,youtube,year,director,channel,url,candidate,featured,version)
         SELECT $1,* FROM unnest($2::text[],$3::text[],$4::text[],$5::int[],$6::text[],$7::text[],$8::text[],$9::bool[],$10::bool[],$11::text[])
         ON CONFLICT DO NOTHING",
    )
    .bind(source)
    .bind(clips.iter().map(|v| &v.id).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| &v.title).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| &v.youtube).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| v.year).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| &v.director).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| &v.channel).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| &v.url).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| v.candidate).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| v.featured).collect::<Vec<_>>())
    .bind(clips.iter().map(|v| &v.version).collect::<Vec<_>>())
    .execute(&mut **tx).await?;
    Ok(())
}

/// Only a current MusicBrainz link can start automatic IMVDb enrichment.
/// The provider gates are checked by `plan`. A plain video list stays read-only.
pub(super) async fn linked(tx: &mut Transaction<'_, Postgres>, item: i32) -> Result<()> {
    let links: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT i.uuid,w.url FROM items i
         JOIN musicbrainz_records m ON m.item_id=i.id
         JOIN websites w ON w.item_id=i.id AND w.provider='musicbrainz' AND NOT w.ended
         WHERE i.id=$1 AND i.kind='artist' AND w.url ILIKE '%imvdb.com/n/%'",
    )
    .bind(item)
    .fetch_all(&mut **tx)
    .await?;
    let mut profiles = links.iter().filter_map(|(id, url)| Some((id, slug(url)?)));
    let Some((id, name)) = profiles.next() else {
        return Ok(());
    };
    if profiles.any(|(_, other)| other != name) {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO sources AS prev(provider,section,key,state,retry_at)
         SELECT 'imvdb','artist',$1,'waiting',now()
         -- An insert that meets a row waits for the worker that saves it.
         WHERE NOT EXISTS (SELECT FROM sources s
             WHERE s.provider='imvdb' AND s.section='artist' AND s.key=$1
               AND NOT (s.state IN ('ready','missing','failed')
                 AND s.checked_at<now()-make_interval(days=>$2)
                 AND (s.retry_at IS NULL OR s.retry_at<=now())))
         ON CONFLICT(provider,section,key,language_id) DO UPDATE
           SET state='waiting',attempts=0,error=NULL,retry_at=now()
           WHERE prev.state IN ('ready','missing','failed')
             AND prev.checked_at<now()-make_interval(days=>$2)
             AND (prev.retry_at IS NULL OR prev.retry_at<=now())",
    )
    .bind(id.to_string())
    .bind(Imvdb.manners().again_after_days)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The operator requests candidate discovery explicitly. This never runs on a page read.
pub(crate) async fn queue(pool: &PgPool, artist: Uuid, youtube: bool) -> Result<u64> {
    let Some(target) = super::store::target(pool, artist)
        .await?
        .filter(|t| t.section == "artist")
    else {
        anyhow::bail!("unknown artist");
    };
    let mut count = 0;
    let enabled: Vec<String> = sqlx::query_scalar(
        "SELECT r.provider FROM source_rules r JOIN providers p USING(provider)
         WHERE r.provider IN ('imvdb','audiodb','youtube') AND NOT p.paused
         AND p.blocked_until IS DISTINCT FROM 'infinity'::timestamptz AND r.closed_at IS NULL",
    )
    .fetch_all(pool)
    .await?;
    if enabled.iter().any(|p| p == "imvdb") && target.addresses.iter().any(|s| slug(s).is_some()) {
        count += super::ask(pool, &Imvdb, &[artist]).await?;
    }
    if enabled.iter().any(|p| p == "audiodb") {
        // A small explicit request goes ahead of bulk album renewals. Never
        // advance a pending retry. The worker still enforces the shared gate.
        let days = super::audiodb::AudioDb.manners().again_after_days;
        count += sqlx::query(
            "WITH tracks AS (
                SELECT DISTINCT i.uuid FROM artist_credit_names n
                JOIN songs o ON o.artist_credit_id=n.artist_credit_id AND NOT o.is_video
                JOIN items i ON i.id=o.item_id JOIN musicbrainz_records m ON m.item_id=i.id
                LEFT JOIN sources x ON x.provider='audiodb' AND x.section='song' AND x.key=i.uuid::text
                WHERE n.artist_id=$1 AND (x.id IS NULL OR x.state IN ('ready','missing','failed')
                   AND x.checked_at<now()-make_interval(days=>$2)) ORDER BY i.uuid LIMIT 25
             ), due AS (
                SELECT least(now(),min(retry_at)-interval '1 microsecond') AS turn FROM sources
                WHERE provider='audiodb' AND state='waiting' AND section='album' AND retry_at<=now())
             INSERT INTO sources AS s(provider,section,key,state,retry_at)
             SELECT 'audiodb','song',uuid::text,'waiting',turn FROM tracks CROSS JOIN due
             ON CONFLICT(provider,section,key,language_id) DO UPDATE
             SET state='waiting',attempts=0,error=NULL,retry_at=excluded.retry_at
             WHERE s.state IN ('ready','missing','failed') AND s.checked_at<now()-make_interval(days=>$2)",
        )
        .bind(target.item)
        .bind(days)
        .execute(pool)
        .await?
        .rows_affected();
    }
    if youtube && enabled.iter().any(|p| p == "youtube") {
        count += sqlx::query(
            "INSERT INTO sources AS s(provider,section,key,state,retry_at)
             VALUES('youtube','artist_videos',$1,'waiting',now())
             ON CONFLICT(provider,section,key,language_id) DO UPDATE
             SET state='waiting',attempts=0,error=NULL,retry_at=now()
             WHERE s.state IN ('ready','missing','failed') AND s.checked_at < now()-interval '14 days'",
        )
        .bind(artist.to_string())
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok(count)
}
