//! A record that only a store knows is one with a MusicBrainz record when
//! something proves it: its MBID, another ID that only that record holds, a web
//! address that MusicBrainz gives for it alone, or an ISRC with the same title
//! and length. A name is never enough.
use std::collections::BTreeSet;

use anyhow::Result;
use uuid::Uuid;

use super::{Tx, discography::track_name, model::*, music, recordings};
use crate::items;

/// The pages that MusicBrainz may give for a store's ID.
fn addresses(kind: &str, provider: &str, id: &str) -> Vec<String> {
    let section = match kind {
        "artist" => "artist",
        "song" => "track",
        _ => "album",
    };
    match provider {
        "deezer" => ["www.deezer.com", "deezer.com"]
            .map(|host| format!("https://{host}/{section}/{id}"))
            .into(),
        "spotify" => vec![format!("https://open.spotify.com/{section}/{id}")],
        "tidal" => [
            "tidal.com",
            "tidal.com/browse",
            "listen.tidal.com",
            "www.tidal.com",
        ]
        .map(|host| format!("https://{host}/{section}/{id}"))
        .into(),
        "apple" => {
            const COUNTRIES: [&str; 24] = [
                "us", "gb", "jp", "de", "fr", "nl", "dk", "se", "no", "fi", "ca", "au", "it", "es",
                "br", "mx", "kr", "cn", "tw", "hk", "pl", "ru", "be", "ch",
            ];
            let mut found = Vec::new();
            for host in ["music.apple.com", "itunes.apple.com"] {
                for country in COUNTRIES
                    .iter()
                    .map(|c| format!("/{c}"))
                    .chain([String::new()])
                {
                    for id in [id.to_owned(), format!("id{id}")] {
                        found.push(format!("https://{host}{country}/{section}/{id}"));
                    }
                }
            }
            found
        }
        "discogs" => {
            let section = match kind {
                "album" => "master",
                "release" => "release",
                "artist" => "artist",
                _ => return Vec::new(),
            };
            vec![format!("https://www.discogs.com/{section}/{id}")]
        }
        "wikidata" => vec![format!("https://www.wikidata.org/wiki/{id}")],
        _ => Vec::new(),
    }
}

/// Move a store's record into the MusicBrainz record that it is, if one is
/// proven. Returns the item that the answer belongs to.
pub(super) async fn musicbrainz(tx: &mut Tx<'_>, item: i32, facts: &Facts) -> Result<i32> {
    let own: Option<(String, String)> = sqlx::query_as(
        "SELECT kind::text,title FROM items i WHERE id=$1
           AND kind IN ('artist','album','release','song')
           AND NOT EXISTS (SELECT FROM musicbrainz_records m WHERE m.item_id=i.id)",
    )
    .bind(item)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((kind, title)) = own else {
        return Ok(item);
    };
    let api = match kind.as_str() {
        "album" => "release_group",
        "song" => "recording",
        other => other,
    };
    let held: Vec<(String, String)> =
        sqlx::query_as("SELECT provider,value FROM external_ids WHERE item_id=$1")
            .bind(item)
            .fetch_all(&mut **tx)
            .await?;
    let ids: BTreeSet<(&str, &str)> = held
        .iter()
        .map(|(p, v)| (p.as_str(), v.as_str()))
        .chain(facts.ids.iter().map(|(p, v)| (p.as_str(), v.as_str())))
        .filter(|(p, _)| !matches!(*p, "isrc" | "musicbrainz"))
        .collect();
    let mut proven = BTreeSet::new();

    // Its MBID, or another of its IDs on a MusicBrainz record.
    let mbid: Option<Uuid> = facts.ids.get("musicbrainz").and_then(|v| v.parse().ok());
    let named: Vec<i32> = sqlx::query_scalar(
        "SELECT i.id FROM items i JOIN musicbrainz_records m ON m.item_id=i.id
           WHERE i.uuid=$2 AND i.kind=$1::item_kind
         UNION
         SELECT x.item_id FROM unnest($3::text[],$4::text[]) w(p,v)
           JOIN external_ids x ON x.kind=$1::item_kind AND x.provider=w.p AND x.value=w.v
           JOIN musicbrainz_records m ON m.item_id=x.item_id",
    )
    .bind(&kind)
    .bind(mbid)
    .bind(ids.iter().map(|i| i.0).collect::<Vec<_>>())
    .bind(ids.iter().map(|i| i.1).collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?;
    proven.extend(named);

    // A web address, if the record links no other ID of that store.
    for &(provider, value) in &ids {
        let urls = addresses(&kind, provider, value);
        if urls.is_empty() {
            continue;
        }
        let linking: Vec<i32> = sqlx::query_scalar(
            "SELECT DISTINCT w.item_id FROM websites w JOIN items i ON i.id=w.item_id
             WHERE w.url=ANY($1) AND w.provider='musicbrainz' AND NOT w.ended
               AND i.kind=$2::item_kind",
        )
        .bind(urls)
        .bind(&kind)
        .fetch_all(&mut **tx)
        .await?;
        for other in linking {
            let links: Vec<Link> = sqlx::query_as::<_, (String, String)>(
                "SELECT type,url FROM websites
                 WHERE item_id=$1 AND provider='musicbrainz' AND NOT ended",
            )
            .bind(other)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .map(|(role, url)| Link {
                relation: "url".into(),
                title: url,
                role: Some(role),
                ..Default::default()
            })
            .collect();
            if music::crosswalks(api, &links)
                .get(provider)
                .is_some_and(|found| found == value)
            {
                proven.insert(other);
            }
        }
    }

    // An ISRC with the same title and length.
    if let Some(Detail::Recording(recording)) = &facts.detail {
        let codes: Vec<String> = recordings::codes(&recording.isrcs).into_iter().collect();
        if let Some(length) = recording.duration_ms
            && !codes.is_empty()
        {
            let songs: Vec<(i32, String, i32)> = sqlx::query_as(
                "SELECT i.id,i.title,s.length_ms FROM songs s JOIN items i ON i.id=s.item_id
                 JOIN musicbrainz_records m ON m.item_id=i.id
                 WHERE s.isrcs && $1 AND s.length_ms IS NOT NULL LIMIT 100",
            )
            .bind(codes)
            // A plan for any list of codes reads all songs.
            .persistent(false)
            .fetch_all(&mut **tx)
            .await?;
            let name = track_name(facts.title.as_deref().unwrap_or(&title));
            proven.extend(songs.into_iter().filter_map(|(id, other, other_length)| {
                (!name.is_empty()
                    && name == track_name(&other)
                    && length.abs_diff(i64::from(other_length)) <= 2500)
                    .then_some(id)
            }));
        }
    }

    // Two candidates prove neither.
    if proven.len() != 1 {
        return Ok(item);
    }
    let Some(target) = proven.pop_first() else {
        return Ok(item);
    };
    // The target may not hold another ID of the same provider, and no one may
    // have said that the two differ.
    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM external_ids a JOIN external_ids b
             ON b.item_id=$2 AND b.provider=a.provider AND b.value<>a.value
             WHERE a.item_id=$1 AND a.provider<>'isrc')
           OR EXISTS (SELECT FROM match_decisions WHERE action='separate'
             AND (item_id,other_id) IN (($1,$2),($2,$1)))",
    )
    .bind(item)
    .bind(target)
    .fetch_one(&mut **tx)
    .await?;
    if refused {
        return Ok(item);
    }
    items::merge(tx, item, target).await?;
    Ok(target)
}
