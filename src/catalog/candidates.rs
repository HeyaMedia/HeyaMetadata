use super::{
    lookup::{self, Decision, Hit},
    model::Claims,
    screen::{list, text},
};
use crate::movies::SourceKey;
use anyhow::Result;
use heya_metadata_api::{FingerprintRecording, StoreRecording};
use riverqueue::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub kind: String,
    pub ids: Claims,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default)]
    pub date: Option<String>,
    /// Fingerprint evidence, saved with the choice so receipts can replay it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<FingerprintRecording>,
    /// Artist credit and length of a music result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// Set on candidates that a store search found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreRecording>,
    /// The only song that agrees with the request. It needs no selection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bind: bool,
}

impl Choice {
    /// Drop everything that can be read again by the identity.
    pub(crate) fn keep_identity(&mut self) {
        self.title.clear();
        self.date = None;
        self.artist = None;
        self.duration_ms = None;
    }
}

#[derive(Serialize, Deserialize)]
pub struct Query {
    pub query: String,
    pub year: Option<i32>,
    pub imdb: bool,
    /// Artist of an album search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Recording evidence for the store fallback. MusicBrainz never receives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<super::store_search::Wanted>,
}

impl Query {
    pub fn text(query: &str, year: Option<i32>, artist: Option<&str>) -> Self {
        Self {
            query: query.trim().to_lowercase(),
            year,
            imdb: false,
            artist: artist.map(|name| name.trim().to_lowercase()),
            store: None,
        }
    }
}

pub fn parse_tmdb(kind: &str, v: &Value) -> Option<Vec<Choice>> {
    let result_type = if kind == "anime" { "tv" } else { kind };
    let matches = if v["results"].is_array() {
        &v["results"]
    } else {
        &v[format!("{result_type}_results")]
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
                    recording: None,
                    artist: None,
                    duration_ms: None,
                    store: None,
                    bind: false,
                })
            })
            .take(20)
            .collect(),
    )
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
    let ids = super::found::save(tx, &choices).await?;
    let mut candidates = Vec::new();
    for (i, c) in choices.into_iter().enumerate() {
        let token = tokens.iter().find(|(pos, _)| *pos == i as i32).map(|p| p.1);
        candidates.push(Hit {
            id: ids[i],
            musicbrainz: c.ids.get("musicbrainz").and_then(|id| id.parse().ok()),
            kind: c.kind,
            title: c.title,
            date: c.date,
            candidate: token,
            recording: c.recording,
            store: c.store,
            artist: c.artist,
            duration_ms: c.duration_ms,
            exact: false,
        });
    }
    Ok(candidates)
}

pub(super) async fn choice<'a>(
    db: impl sqlx::PgExecutor<'a>,
    actor: Uuid,
    token: Uuid,
) -> Result<Option<(Choice, String)>> {
    let row:Option<(Json<Choice>,String)>=sqlx::query_as(
        "SELECT s.document->c.position,s.language FROM candidate c JOIN source_record s USING(generation)
         WHERE c.actor=$1 AND c.token=$2 AND c.expires>now() AND s.fresh_until>now() AND s.state='ready'")
        .bind(actor).bind(token).fetch_optional(db).await?;
    // A fingerprint search has no locale. Use the catalogue default for
    // selection. The recording adapter still uses its neutral source key.
    let mut row = row;
    if let Some((Json(choice), _)) = &mut row
        && choice.title.is_empty()
    {
        crate::musicbrainz::hydrate(std::slice::from_mut(choice)).await?;
    }
    Ok(row.map(|(Json(choice), lang)| {
        let language = if lang == "und" {
            "en-US".to_owned()
        } else {
            lang
        };
        (choice, language)
    }))
}

pub async fn select(pool: &PgPool, jobs: &Client, actor: Uuid, token: Uuid) -> Result<Decision> {
    let Some((choice, lang)) = choice(pool, actor, token).await? else {
        return Ok(Decision::state("not_found"));
    };
    let evidence = lookup::Discovery {
        kind: choice.kind,
        ids: choice.ids,
        language: Some(lang),
        ..Default::default()
    };
    lookup::discover(pool, jobs, actor, &evidence).await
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
                    recording: None,
                    artist: credit(m),
                    duration_ms: m["length"].as_i64().filter(|n| *n > 0),
                    store: None,
                    bind: false,
                })
            })
            .take(20)
            .collect(),
    )
}

/// The full artist credit of a MusicBrainz result.
pub(super) fn credit(row: &Value) -> Option<String> {
    let credit: String = list(&row["artist-credit"])
        .iter()
        .map(|c| {
            format!(
                "{}{}",
                c["name"].as_str().unwrap_or_default(),
                c["joinphrase"].as_str().unwrap_or_default()
            )
        })
        .collect();
    (!credit.is_empty()).then_some(credit)
}
