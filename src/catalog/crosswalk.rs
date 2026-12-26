//! TMDB users enter TVDB episode IDs by hand. A wrong one would join two
//! different episodes, so the series' own TVDB list has to support it.
use super::{Tx, agreed, aired, model::*};
use crate::{sources, sources::SourceKey};
use anyhow::Result;

pub(super) fn words(title: &str) -> String {
    let title = title.to_lowercase().replace('&', " and ");
    let title = title.replace(['\'', '’'], "");
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !matches!(*word, "" | "the" | "a" | "an" | "part" | "pt"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn generic(words: &str) -> bool {
    words
        .split(' ')
        .all(|w| matches!(w, "" | "episode" | "tba" | "tbd") || w.chars().all(|c| c.is_numeric()))
}

pub(super) fn day(date: &str) -> Option<i64> {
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

/// Whether the TVDB ID that a TMDB episode names belongs to another episode,
/// by the series' own TVDB list, or is one that TVDB dropped.
pub(super) async fn contradicted(tx: &mut Tx<'_>, episode: i32, facts: &Facts) -> Result<bool> {
    let Some(id) = facts.ids.get("tvdb") else {
        return Ok(false);
    };
    let lists: Vec<(i32, i32, String, String)> = sqlx::query_as(concat!(
        "SELECT s.show_id,t.id,t.section,t.key FROM episodes e JOIN seasons s ON s.item_id=e.season_id
             JOIN sources t ON t.item_id=s.show_id AND t.provider='tvdb' AND ",
        crate::sources::has_answer!("t"),
        " AND t.section IN ('tv','anime') AND t.key !~ '/'
             WHERE e.item_id=$1"
    ))
    .bind(episode)
    .fetch_all(&mut **tx)
    .await?;
    for (show, source, section, key) in lists {
        let Some(body) = sources::body(tx, source).await? else {
            continue;
        };
        let address = SourceKey::new("tvdb", &section, &key, "und");
        let Some(list) = super::episodic::tvdb(&address, &serde_json::from_slice(&body)?) else {
            continue;
        };
        let named = list.links.iter().find(|link| {
            link.target
                .as_ref()
                .is_some_and(|t| t.scheme == "tvdb" && t.value == *id)
        });
        if let Some(named) = named {
            if differs(facts, named) {
                return Ok(true);
            }
            let pages = aired::pages(tx, show, &key).await?;
            let english = aired::english(&pages);
            return agreed::belongs_elsewhere(tx, show, episode, id, &list.links, &english).await;
        }
        // TVDB has dropped this one, and the episode has one that is listed.
        let listed: Vec<&str> = list
            .links
            .iter()
            .filter_map(|link| link.target.as_ref())
            .filter(|target| target.scheme == "tvdb")
            .map(|target| target.value.as_str())
            .collect();
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM external_ids WHERE item_id=$1 AND kind='episode'
               AND provider='tvdb' AND value=ANY($2))",
        )
        .bind(episode)
        .bind(listed)
        .fetch_one(&mut **tx)
        .await?;
        if known {
            return Ok(true);
        }
    }
    Ok(false)
}
