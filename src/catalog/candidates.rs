use super::{
    lookup::{self, Decision, Hit},
    model::Claims,
    screen::{list, text},
};
use crate::movies::SourceKey;
use anyhow::Result;
use riverqueue::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub kind: String,
    pub ids: Claims,
    pub title: String,
    pub date: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Query {
    pub query: String,
    pub year: Option<i32>,
    pub imdb: bool,
}

pub fn parse_tmdb(kind: &str, v: &Value) -> Option<Vec<Choice>> {
    let matches = if v["results"].is_array() {
        &v["results"]
    } else {
        &v[format!("{kind}_results")]
    };
    if !matches.is_array() {
        return None;
    }
    Some(
        list(matches)
            .iter()
            .filter_map(|m| {
                Some(Choice {
                    kind: kind.into(),
                    ids: Claims::from([(
                        "tmdb".into(),
                        m["id"].as_i64().filter(|n| *n > 0)?.to_string(),
                    )]),
                    title: text(&m["title"]).or_else(|| text(&m["name"]))?,
                    date: text(&m["release_date"]).or_else(|| text(&m["first_air_date"])),
                })
            })
            .take(20)
            .collect(),
    )
}

pub async fn upstream(
    pool: &PgPool,
    jobs: &Client,
    actor: Uuid,
    kind: &str,
    lang: &str,
    query: Query,
) -> Result<Decision> {
    let provider = match kind {
        "movie" | "tv" | "person" | "anime" => "tmdb",
        k if super::music::endpoint(k).is_some() => "musicbrainz",
        _ => return Ok(Decision::state("invalid")),
    };
    let key = SourceKey::new(
        provider,
        &format!("search_{kind}"),
        &serde_json::to_string(&query)?,
        lang,
    );
    let response = lookup::request(pool, jobs, actor, &key, None, false).await?;
    saved(pool, actor, &key, response).await
}
pub async fn saved(
    pool: &PgPool,
    actor: Uuid,
    key: &SourceKey,
    response: Decision,
) -> Result<Decision> {
    if response.state != "no_match" {
        return Ok(response);
    }
    let mut tx = pool.begin().await?;
    let row:Option<(Uuid,Json<Vec<Choice>>)>=sqlx::query_as(
        "SELECT generation,document FROM source_record WHERE (provider,kind,external,language)=($1,$2,$3,$4)
         AND state='ready' AND fresh_until>now() FOR SHARE")
        .bind(&key.provider).bind(&key.kind).bind(&key.external).bind(&key.language).fetch_optional(&mut *tx).await?;
    let Some((generation, Json(choices))) = row else {
        return Ok(response);
    };
    if choices.is_empty() {
        return Ok(response);
    }
    let candidates = tokens(&mut tx, actor, generation, choices).await?;
    tx.commit().await?;
    Ok(Decision {
        candidates,
        ..Decision::state("needs_selection")
    })
}

pub(super) async fn tokens(
    tx: &mut super::Tx<'_>,
    actor: Uuid,
    generation: Uuid,
    choices: Vec<Choice>,
) -> Result<Vec<Hit>> {
    let tokens:Vec<(i32,Uuid)>=sqlx::query_as(
        "INSERT INTO candidate(actor,generation,position,expires)
         SELECT $1,$2,i,now()+interval '15 minutes' FROM generate_series(0,$3::int - 1) i
         ON CONFLICT (actor,generation,position) DO UPDATE SET
            token=CASE WHEN candidate.expires<=now() THEN excluded.token ELSE candidate.token END,
            expires=CASE WHEN candidate.expires<=now() THEN excluded.expires ELSE candidate.expires END
         RETURNING position,token")
        .bind(actor).bind(generation).bind(choices.len() as i32).fetch_all(&mut **tx).await?;
    let mut candidates = Vec::new();
    for (i, c) in choices.into_iter().enumerate() {
        let token = tokens.iter().find(|(pos, _)| *pos == i as i32).map(|p| p.1);
        candidates.push(Hit {
            id: None,
            musicbrainz: None,
            kind: c.kind,
            title: c.title,
            date: c.date,
            candidate: token,
        });
    }
    Ok(candidates)
}

pub async fn select(pool: &PgPool, jobs: &Client, actor: Uuid, token: Uuid) -> Result<Decision> {
    let row:Option<(Json<Choice>,String)>=sqlx::query_as(
        "SELECT s.document->c.position,s.language FROM candidate c JOIN source_record s USING(generation)
         WHERE c.actor=$1 AND c.token=$2 AND c.expires>now() AND s.fresh_until>now() AND s.state='ready'")
        .bind(actor).bind(token).fetch_optional(pool).await?;
    let Some((Json(c), lang)) = row else {
        return Ok(Decision::state("not_found"));
    };
    let Some(key) = lookup::primary(&c.kind, &c.ids, &lang) else {
        return Ok(Decision::state("invalid"));
    };
    lookup::request(pool, jobs, actor, &key, None, false).await
}

pub fn music(kind: &str, v: &Value) -> Option<Vec<Choice>> {
    let (path, _) = super::music::endpoint(kind)?;
    let index = match path {
        "release" => "releases",
        "release-group" => "release-groups",
        "work" => "works",
        "recording" => "recordings",
        "artist" => "artists",
        _ => return None,
    };
    let results = v[index].as_array()?;
    Some(
        results
            .iter()
            .filter_map(|m| {
                Some(Choice {
                    kind: kind.into(),
                    ids: Claims::from([(
                        "musicbrainz".into(),
                        super::music::mbid(&text(&m["id"])?)?,
                    )]),
                    title: text(&m["name"]).or_else(|| text(&m["title"]))?,
                    date: text(&m["date"]).or_else(|| text(&m["first-release-date"])),
                })
            })
            .take(20)
            .collect(),
    )
}
