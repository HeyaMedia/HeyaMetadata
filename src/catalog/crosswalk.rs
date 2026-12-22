//! TMDB users enter TVDB episode IDs by hand. A wrong one would join two
//! different episodes, so the series' own TVDB list has to support it.
use super::{Tx, model::*, store};
use crate::movies::SourceKey;
use anyhow::Result;
use sqlx::types::Json;
use uuid::Uuid;

type Stored = (Option<Json<Facts>>, Option<Uuid>, Option<Vec<u8>>);

fn words(title: &str) -> String {
    let title = title.to_lowercase().replace('&', " and ");
    let title = title.replace(['\'', '’'], "");
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !matches!(*word, "" | "the" | "a" | "an" | "part" | "pt"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn generic(words: &str) -> bool {
    words
        .split(' ')
        .all(|w| matches!(w, "" | "episode" | "tba" | "tbd") || w.chars().all(|c| c.is_numeric()))
}

fn day(date: &str) -> Option<i64> {
    let mut parts = date.get(..10)?.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    // Days since a fixed origin, to compare dates across a month or year.
    let y = if m < 3 { y - 1 } else { y };
    let m = if m < 3 { m + 12 } else { m };
    Some(365 * y + y / 4 - y / 100 + y / 400 + (153 * (m - 3) + 2) / 5 + d)
}

/// Both the title and the air date have to disagree. Either one alone differs
/// for translations and time zones.
fn differs(tmdb: &Facts, tvdb: &Link) -> bool {
    let (Some(a), Some(b)) = (
        tmdb.date.as_deref().and_then(day),
        tvdb.date.as_deref().and_then(day),
    ) else {
        return false;
    };
    if a.abs_diff(b) <= 1 {
        return false;
    }
    let names = |first: Option<&String>, rest: Vec<&String>| -> Vec<String> {
        first
            .into_iter()
            .chain(rest)
            .map(|t| format!(" {} ", words(t)))
            .filter(|t| !generic(t.trim()))
            .collect()
    };
    let ours = names(
        tmdb.title.as_ref(),
        tmdb.original_title
            .iter()
            .chain(tmdb.titles.values())
            .collect(),
    );
    let theirs = names(Some(&tvdb.title), tvdb.titles.values().collect());
    !ours.is_empty()
        && !theirs.is_empty()
        && !ours.iter().any(|a| {
            theirs
                .iter()
                .any(|b| a.contains(b.as_str()) || b.contains(a.as_str()))
        })
}

/// The TVDB ID this TMDB episode names, when it belongs to another episode.
pub(super) async fn contradicted(
    tx: &mut Tx<'_>,
    key: &SourceKey,
    facts: &Facts,
) -> Result<Option<String>> {
    let series_kind = match key.kind.as_str() {
        "episode" => "tv",
        "anime_episode" => "anime",
        _ => return Ok(None),
    };
    let (Some(id), Some((series, _))) = (facts.ids.get("tvdb"), key.external.split_once('/'))
    else {
        return Ok(None);
    };
    if key.provider != "tmdb" {
        return Ok(None);
    }
    let lists: Vec<Stored> = sqlx::query_as(
        "SELECT CASE WHEN s.archive_id IS NULL THEN coalesce(s.facts,s.document) END,s.archive_id,s.archive_sha
         FROM claim c JOIN source_record s ON s.entity_id=c.entity_id AND s.provider='tvdb'
           AND s.external !~ '/' AND s.document IS NOT NULL
         WHERE c.kind=$1 AND c.scheme='tmdb' AND c.value=$2",
    )
    .bind(series_kind)
    .bind(series)
    .fetch_all(&mut **tx)
    .await?;
    for (local, archive, sha) in lists {
        let Some(list) = store::source_facts(local, archive, sha).await? else {
            continue;
        };
        let episode = list.links.iter().find(|link| {
            link.target
                .as_ref()
                .is_some_and(|t| t.scheme == "tvdb" && t.kind == key.kind && t.value == *id)
        });
        if let Some(episode) = episode {
            return Ok(differs(facts, episode).then(|| id.clone()));
        }
    }
    Ok(None)
}

/// Remove such an ID from an episode that TVDB itself does not describe.
pub(super) async fn withdraw(tx: &mut Tx<'_>, entity: Uuid) -> Result<()> {
    let sources: Vec<(String, String, String, Option<Json<Facts>>, Option<Uuid>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT kind,external,language,CASE WHEN archive_id IS NULL THEN coalesce(facts,document) END,archive_id,archive_sha
         FROM source_record s WHERE entity_id=$1 AND provider='tmdb' AND kind IN ('episode','anime_episode')
           AND document IS NOT NULL
           AND NOT EXISTS (SELECT FROM source_record own WHERE own.entity_id=$1 AND own.provider='tvdb')",
    )
    .bind(entity)
    .fetch_all(&mut **tx)
    .await?;
    for (kind, external, language, local, archive, sha) in sources {
        let Some(facts) = store::source_facts(local, archive, sha).await? else {
            continue;
        };
        let key = SourceKey::new("tmdb", &kind, &external, &language);
        if let Some(id) = contradicted(tx, &key, &facts).await? {
            let removed =
                sqlx::query("DELETE FROM claim WHERE entity_id=$1 AND scheme='tvdb' AND value=$2")
                    .bind(entity)
                    .bind(&id)
                    .execute(&mut **tx)
                    .await?;
            if removed.rows_affected() > 0 {
                tracing::info!(%entity, tvdb = %id, "withdrew a TVDB ID that names another episode");
            }
        }
    }
    Ok(())
}
