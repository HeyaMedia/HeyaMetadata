//! Read-only catalogue coverage and finite, reviewable seed plans.
mod summary;
use super::{
    lookup::{self, Decision},
    model::Claims,
};
use crate::archive;
use crate::movies::{self, SourceKey};
use anyhow::{Result, ensure};
use clap::ValueEnum;
use riverqueue::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use std::collections::BTreeSet;
use uuid::Uuid;

const REPORT: &str = concat!(
    include_str!("coverage/scope.sql"),
    "\n",
    include_str!("coverage/report.sql")
);
const CANDIDATES: &str = concat!(
    include_str!("coverage/scope.sql"),
    "\n",
    include_str!("coverage/candidates.sql")
);
const PLAN_VERSION: u8 = 1;
const MAX_LIMIT: i64 = 100;

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Domain {
    Movie,
    Tv,
    Anime,
    Music,
}

impl Domain {
    fn name(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
            Self::Anime => "anime",
            Self::Music => "music",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Provider {
    Tmdb,
    Musicbrainz,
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
            Self::Musicbrainz => "musicbrainz",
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: Uuid,
    title: Option<String>,
    gap: String,
    section: String,
    source: SourceKey,
}

pub(super) struct Prepared {
    entry: Entry,
    claim_scheme: String,
    claim_value: String,
}

#[derive(sqlx::FromRow)]
struct Gap {
    id: Uuid,
    kind: String,
    title: Option<String>,
    gap: String,
    root_tmdb: Option<String>,
    scheme: Option<String>,
    value: Option<String>,
    parent_scheme: Option<String>,
    parent_value: Option<String>,
    release_groups_through: Option<String>,
    ids: Json<Claims>,
}

impl Gap {
    fn native_tmdb(&self) -> Option<&str> {
        if self.scheme.as_deref() != Some("tmdb_order") {
            return None;
        }
        let value = self.value.as_deref()?;
        let episode = self.gap == "episode_detail";
        let (root, _, _) = super::episodic::parent_path(value, episode)?;
        if self.root_tmdb.as_ref() != Some(&root) {
            return None;
        }
        if episode
            && (self.parent_scheme.as_deref() != Some("tmdb_order")
                || self.parent_value.as_deref() != value.rsplit_once('/').map(|(path, _)| path))
        {
            return None;
        }
        Some(value)
    }

    fn choices(&self, lang: &str) -> Vec<Prepared> {
        let next_page;
        let steps: &[(&str, &str)] = match self.gap.as_str() {
            "season_metadata" | "episode_detail" if self.native_tmdb().is_some() => {
                &[("detail", "tmdb_order")]
            }
            "provider_wikidata" => &[("wikidata", "wikidata")],
            "provider_tvdb" => &[("tvdb", "tvdb")],
            "provider_omdb" => &[("ratings", "imdb")],
            "provider_discogs" => &[("discogs", "discogs")],
            "provider_tidal" => &[("tidal", "tidal")],
            "artwork" | "provider_fanart" => match self.kind.as_str() {
                "movie" => &[("artwork", "tmdb")],
                "tv" | "anime" => &[("artwork", "tvdb")],
                "artist" => &[("artwork", "musicbrainz")],
                _ => &[],
            },
            "artist_discography" => &[
                ("detail", "musicbrainz"),
                ("discography", "deezer"),
                ("apple", "apple"),
            ],
            "artist_release_groups" => {
                let offset = self.release_groups_through.as_deref().unwrap_or("0");
                next_page = if offset == "0" {
                    "release_groups".into()
                } else {
                    format!("release_groups:{offset}")
                };
                &[(&next_page, "musicbrainz")]
            }
            "album_editions" => &[("detail", "musicbrainz")],
            "album_track_detail" | "recording_detail" => &[
                ("detail", "musicbrainz"),
                ("apple", "apple"),
                ("deezer", "deezer"),
            ],
            _ => &[],
        };
        steps
            .iter()
            .filter_map(|(section, scheme)| {
                let value = self.ids.get(*scheme)?;
                if *scheme == "imdb" && !super::screen::valid_imdb(value, false) {
                    return None;
                }
                if *scheme == "musicbrainz" && super::music::mbid(value).as_ref() != Some(value) {
                    return None;
                }
                let ids = [((*scheme).to_owned(), value.clone())].into();
                let source = lookup::section_key(&self.kind, &ids, lang, section)?;
                Some(Prepared {
                    entry: Entry {
                        id: self.id,
                        title: self.title.clone(),
                        gap: self.gap.clone(),
                        section: (*section).into(),
                        source,
                    },
                    claim_scheme: (*scheme).into(),
                    claim_value: value.clone(),
                })
            })
            .collect()
    }
}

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
    let mut tx = match id {
        Some(owner) => archive::catalog::family_scope(pool, owner).await?,
        None if archive::catalog_enabled() => {
            return summary::all(pool, lang, domain, limit, offset).await;
        }
        None => pool.begin().await?,
    };
    let (Json(report), _): (Json<Value>, Vec<Uuid>) = sqlx::query_as(REPORT)
        .bind(lang)
        .bind(domain.map(Domain::name))
        .bind(id)
        .bind(None::<Vec<Uuid>>)
        .bind(limit)
        .bind(offset)
        .bind(Vec::<Uuid>::new())
        .fetch_one(&mut *tx)
        .await?;
    ensure!(
        report["owner_exists"] == true,
        "unknown or inactive owner in this domain"
    );
    Ok(report)
}

async fn choices(pool: &PgPool, lang: &str, owner: Uuid) -> Result<Vec<Prepared>> {
    let mut tx = archive::catalog::family_scope(pool, owner).await?;
    let gaps: Vec<Gap> = sqlx::query_as(CANDIDATES)
        .bind(lang)
        .bind(None::<&str>)
        .bind(owner)
        .bind(None::<Vec<Uuid>>)
        .fetch_all(&mut *tx)
        .await?;
    Ok(gaps.into_iter().flat_map(|gap| gap.choices(lang)).collect())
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
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entity WHERE id=$1 AND NOT retired AND redirect IS NULL
         AND kind IN ('movie','tv','anime','artist','release_group','release'))",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    ensure!(active, "unknown or inactive coverage owner");
    let providers: BTreeSet<_> = providers.iter().map(|provider| provider.name()).collect();
    let choices: Vec<_> = choices(pool, lang, owner)
        .await?
        .into_iter()
        .filter(|choice| providers.contains(choice.entry.source.provider.as_str()))
        .collect();
    let keys: Vec<_> = choices.iter().map(|choice| &choice.entry.source).collect();
    let unseen: BTreeSet<i64> = sqlx::query_scalar(
        "SELECT i FROM jsonb_array_elements($1) WITH ORDINALITY AS k(key,i)
         JOIN provider_gate g ON g.provider=key->>'provider' AND NOT g.paused
         LEFT JOIN provider_usage u ON u.provider=g.provider
         WHERE (g.blocked_until IS NULL OR g.blocked_until<=now())
         AND coalesce(u.remaining,1)>0 AND NOT EXISTS (
           SELECT FROM source_record r WHERE (r.provider,r.kind,r.external,r.language)=
             (g.provider,key->>'kind',key->>'external',key->>'language')
         )",
    )
    .bind(Json(keys))
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut selected = BTreeSet::new();
    let entries = choices
        .into_iter()
        .enumerate()
        .filter(|(index, choice)| {
            unseen.contains(&(*index as i64 + 1))
                && selected.insert((choice.entry.id, choice.entry.gap.clone()))
        })
        .take(limit as usize)
        .map(|(_, choice)| choice.entry)
        .collect();
    Ok(Plan {
        version: PLAN_VERSION,
        owner,
        language: lang.into(),
        entries,
    })
}

impl Plan {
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
        if self.entries.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut choices = choices(pool, lang, self.owner).await?;
        let mut tasks = Vec::new();
        let mut skipped = 0;
        for reviewed in self.entries {
            if let Some(position) = choices.iter().position(|choice| {
                choice.entry.id == reviewed.id
                    && choice.entry.gap == reviewed.gap
                    && choice.entry.section == reviewed.section
                    && choice.entry.source == reviewed.source
            }) {
                tasks.push(choices.swap_remove(position));
            } else {
                skipped += 1;
            }
        }
        Ok((tasks, skipped))
    }
}

impl Prepared {
    pub(super) async fn admit(self, pool: &PgPool, jobs: &Client) -> Result<Decision> {
        let mut tx = pool.begin().await?;
        // Use the ordinary admission lock to make the cold-source check atomic
        // with reserve(), including against requests from other clients.
        sqlx::query("SELECT pg_advisory_xact_lock(27090341)")
            .execute(&mut *tx)
            .await?;
        let key = &self.entry.source;
        let cold: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM source_record WHERE (provider,kind,external,language)=($1,$2,$3,$4))
                 AND EXISTS(SELECT FROM claim c JOIN entity e ON e.id=c.entity_id
                     WHERE c.entity_id=$5 AND (c.kind,c.scheme,c.value)=($2,$6,$7)
                     AND NOT e.retired AND e.redirect IS NULL)",
        )
        .bind(&key.provider)
        .bind(&key.kind)
        .bind(&key.external)
        .bind(&key.language)
        .bind(self.entry.id)
        .bind(&self.claim_scheme)
        .bind(&self.claim_value)
        .fetch_one(&mut *tx)
        .await?;
        if !cold {
            return Ok(Decision::state("skipped"));
        }
        let result = movies::reserve(
            &mut tx,
            jobs,
            Uuid::nil(),
            key,
            Some(self.entry.id),
            false,
            None,
        )
        .await?;
        tx.commit().await?;
        lookup::decision(pool, key, result).await
    }
}
