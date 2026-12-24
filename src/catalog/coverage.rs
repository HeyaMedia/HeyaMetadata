//! What the catalog lacks, and finite, reviewable plans to fetch it.
use super::lookup::{self, Decision};
use crate::movies::SourceKey;
use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use riverqueue::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

const PLAN_VERSION: u8 = 2;
const MAX_LIMIT: i64 = 100;

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Domain {
    Movie,
    Tv,
    Anime,
    Music,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Provider {
    Tmdb,
    Fanart,
    Apple,
    Deezer,
    Discogs,
    Tidal,
    Omdb,
    Tvdb,
    Wikidata,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Fanart => "fanart",
            Self::Apple => "apple",
            Self::Deezer => "deezer",
            Self::Discogs => "discogs",
            Self::Tidal => "tidal",
            Self::Omdb => "omdb",
            Self::Tvdb => "tvdb",
            Self::Wikidata => "wikidata",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    version: u8,
    owner: Uuid,
    language: String,
    entries: Vec<Entry>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: Uuid,
    title: Option<String>,
    section: String,
    source: SourceKey,
}

pub(super) struct Prepared(Entry);

/// Items with facts of one domain that lack a description or an image, or for
/// one item the state of each section.
pub(super) async fn report(
    pool: &PgPool,
    lang: &str,
    domain: Option<Domain>,
    id: Option<Uuid>,
    limit: i64,
    offset: i64,
) -> Result<Value> {
    ensure!(
        (1..=MAX_LIMIT).contains(&limit) && offset >= 0 && offset <= i64::MAX - limit,
        "expected a limit of 1–100 and a nonnegative offset"
    );
    if let Some(owner) = id {
        let item = lookup::record(&mut *pool.acquire().await?, owner)
            .await?
            .context("unknown item")?;
        let sources: Json<Value> = sqlx::query_scalar(
            "SELECT coalesce(json_agg(json_build_object('provider',provider,'section',section,
                'state',state,'error',error,'checked_at',checked_at) ORDER BY provider,section,key),'[]')
             FROM sources WHERE item_id=$1",
        )
        .bind(item.id)
        .fetch_one(pool)
        .await?;
        let missing = wanted(pool, &item, lang).await?;
        return Ok(json!({
            "id": item.uuid,
            "kind": item.api_kind,
            "sources": sources.0,
            "unasked": missing.iter().map(|e| &e.section).collect::<Vec<_>>(),
        }));
    }
    let (kind, anime) = match domain {
        Some(Domain::Movie) => ("movie", None),
        Some(Domain::Tv) => ("show", Some(false)),
        Some(Domain::Anime) => ("show", Some(true)),
        Some(Domain::Music) => ("artist", None),
        None => anyhow::bail!("choose a --domain or an --id"),
    };
    let rows: Json<Value> = sqlx::query_scalar(concat!(
        "SELECT coalesce(json_agg(r),'[]') FROM (
            SELECT i.uuid AS id,i.title,i.overview_id IS NULL AS no_description,
                i.image_id IS NULL AS no_image
            FROM items i LEFT JOIN shows w ON w.item_id=i.id
            WHERE i.kind=$1::item_kind AND (i.overview_id IS NULL OR i.image_id IS NULL)
              AND ($2::boolean IS NULL OR w.anime=$2)
              AND EXISTS(SELECT FROM sources s WHERE s.item_id=i.id AND ",
        crate::sources::has_answer!("s"),
        ")
            ORDER BY i.id LIMIT $3 OFFSET $4
         ) r"
    ))
    .bind(kind)
    .bind(anime)
    .bind(limit)
    .bind(offset)
    .fetch_one(pool)
    .await?;
    // A short page is the last one.
    let full = rows.0.as_array().is_some_and(|r| r.len() as i64 == limit);
    Ok(json!({"gaps": rows.0, "next": full.then_some(offset + limit)}))
}

/// The sections of an item that no source covers.
async fn wanted(pool: &PgPool, item: &lookup::Item, lang: &str) -> Result<Vec<Entry>> {
    let title: String = sqlx::query_scalar("SELECT title FROM items WHERE id=$1")
        .bind(item.id)
        .fetch_one(pool)
        .await?;
    let mut conn = pool.acquire().await?;
    let mut entries = Vec::new();
    for (section, mut source) in lookup::automatic(&item.api_kind, &item.ids) {
        if source.provider == "musicbrainz" {
            continue;
        }
        if source.language != "und" {
            source.language = lang.into();
        }
        if crate::sources::status(&mut conn, &source).await?.is_none() {
            entries.push(Entry {
                id: item.uuid,
                title: Some(title.clone()),
                section: section.into(),
                source,
            });
        }
    }
    Ok(entries)
}

pub(super) async fn plan(
    pool: &PgPool,
    lang: &str,
    owner: Uuid,
    limit: i64,
    providers: &[Provider],
) -> Result<Plan> {
    ensure!(
        (1..=MAX_LIMIT).contains(&limit),
        "expected a limit of 1–100"
    );
    ensure!(!providers.is_empty(), "specify a configured --provider");
    let item = lookup::record(&mut *pool.acquire().await?, owner)
        .await?
        .context("unknown coverage owner")?;
    let mut conn = pool.acquire().await?;
    let mut entries = Vec::new();
    for entry in wanted(pool, &item, lang).await? {
        if providers.iter().any(|p| p.name() == entry.source.provider)
            && crate::sources::enabled(&mut conn, &entry.source.provider).await?
        {
            entries.push(entry);
        }
    }
    entries.truncate(limit as usize);
    Ok(Plan {
        version: PLAN_VERSION,
        owner,
        language: lang.into(),
        entries,
    })
}

impl Plan {
    /// The entries of a reviewed plan that are still gaps.
    pub(super) async fn prepare(self, pool: &PgPool, lang: &str) -> Result<(Vec<Prepared>, usize)> {
        ensure!(self.version == PLAN_VERSION, "unsupported coverage plan");
        ensure!(
            self.language == lang,
            "run the coverage plan with --language {}",
            self.language
        );
        ensure!(
            self.entries.len() <= MAX_LIMIT as usize,
            "coverage plan exceeds 100 lookups"
        );
        let item = lookup::record(&mut *pool.acquire().await?, self.owner)
            .await?
            .context("unknown coverage owner")?;
        let open = wanted(pool, &item, lang).await?;
        let total = self.entries.len();
        let tasks: Vec<Prepared> = self
            .entries
            .into_iter()
            .filter(|entry| open.contains(entry))
            .map(Prepared)
            .collect();
        let skipped = total - tasks.len();
        Ok((tasks, skipped))
    }
}

impl Prepared {
    pub(super) async fn admit(&self, pool: &PgPool, jobs: &Client) -> Result<Decision> {
        let entry = &self.0;
        lookup::request(
            pool,
            jobs,
            Uuid::nil(),
            &entry.source,
            Some(entry.id),
            false,
        )
        .await
    }
}
