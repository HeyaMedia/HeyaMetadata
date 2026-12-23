//! Combine observations for display inside one reviewed discography group.
//! A match never creates a claim, edits a recording or changes a disc number.
use super::{
    discography::{eastern, track_name},
    model::{Credit, Link, Reference},
    recordings::codes,
};
use sqlx::{FromRow, PgPool};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub struct Entry {
    pub album: Uuid,
    pub artist: Option<Uuid>,
    pub link: Link,
    codes: BTreeSet<String>,
}

impl Entry {
    pub fn provider(&self) -> &str {
        self.link
            .target
            .as_ref()
            .map(|t| t.scheme.as_str())
            .or(self.link.source.as_deref())
            .unwrap_or("catalog")
    }

    fn slot(&self) -> Option<(i32, i32)> {
        Some((self.link.medium.unwrap_or(1), self.link.position?))
    }

    fn close(&self, other: &Self, tolerance: u64) -> bool {
        self.link
            .duration_ms
            .zip(other.link.duration_ms)
            .is_some_and(|(x, y)| x > 0 && y > 0 && x.abs_diff(y) <= tolerance)
    }

    fn compatible(&self, other: &Self, aligned: bool) -> bool {
        let a = &self.link;
        let b = &other.link;
        if !self.codes.is_empty() && !other.codes.is_empty() && self.codes.is_disjoint(&other.codes)
        {
            return false;
        }
        let same_recording = a.entity_id.is_some() && a.entity_id == b.entity_id
            || !self.codes.is_disjoint(&other.codes);
        if same_recording {
            return a.duration_ms.is_none() || b.duration_ms.is_none() || self.close(other, 5000);
        }
        if !self.close(other, 5000) {
            return false;
        }
        let x = track_name(&a.title);
        let y = track_name(&b.title);
        if x.is_empty() || y.is_empty() {
            return false;
        }
        if let (Some(left), Some(right)) = (a.credits.first(), b.credits.first())
            && !left.name.is_empty()
            && !right.name.is_empty()
            && track_name(&left.name) != track_name(&right.name)
        {
            return false;
        }
        x == y || (aligned && self.close(other, 2500) && eastern(&a.title) != eastern(&b.title))
    }
}

pub struct Row {
    pub primary: Entry,
    pub others: Vec<Entry>,
}

// Require a consistent sequence before considering cross-script names.
fn aligned(left: &[Entry], right: &[Entry]) -> bool {
    left.len() >= 3
        && left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.slot().is_some() && a.slot() == b.slot())
        && left
            .iter()
            .zip(right)
            .filter(|(a, b)| a.close(b, 2500))
            .count()
            * 5
            >= left.len() * 4
}

// Preserve repeated recordings at different positions. Never zip unequal or
// shifted lists into each other, even when they share an album title.
fn combine(mut lists: Vec<Vec<Entry>>, selected: Uuid) -> Vec<Row> {
    if lists.is_empty() {
        return vec![];
    }
    // Keep an identical programme stable across storefront entry points.
    // A pressing with a bonus disc or a different cut retains its own order.
    if let Some(i) = lists.iter().position(|l| l[0].album == selected)
        && i != 0
    {
        let localized = aligned(&lists[0], &lists[i]);
        if lists[0].len() != lists[i].len()
            || !lists[0].iter().zip(&lists[i]).all(|(a, b)| {
                a.slot().is_some() && a.slot() == b.slot() && a.compatible(b, localized)
            })
        {
            lists.swap(0, i);
        }
    }
    let base = lists.remove(0);
    let others = lists
        .into_iter()
        .map(|list| (aligned(&base, &list), list))
        .collect::<Vec<_>>();
    let mut rows: Vec<_> = base
        .into_iter()
        .map(|primary| Row {
            primary,
            others: vec![],
        })
        .collect();
    for (aligned, list) in others {
        let mut slots = BTreeMap::new();
        for entry in list {
            if let Some(slot) = entry.slot() {
                slots
                    .entry(slot)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(entry));
            }
        }
        for row in &mut rows {
            let Some(entry) = row.primary.slot().and_then(|k| slots.remove(&k)).flatten() else {
                continue;
            };
            if row.primary.provider() == entry.provider()
                || row.others.iter().any(|e| e.provider() == entry.provider())
                || !row.primary.compatible(&entry, aligned)
                || row.others.iter().any(|e| {
                    !e.codes.is_empty()
                        && !entry.codes.is_empty()
                        && e.codes.is_disjoint(&entry.codes)
                })
            {
                continue;
            }
            row.others.push(entry);
        }
    }
    rows
}

/// Only read the saved track lists of the selected album and its grouped
/// editions. Look up any already-known recording ISRCs in the same query.
pub async fn read(pool: &PgPool, selected: Uuid, albums: &[Uuid]) -> sqlx::Result<Vec<Row>> {
    read_groups(pool, selected, &[albums]).await
}

/// The tracks of releases, in the order of their discs. Pregaps and data
/// tracks are left out.
const TRACKS: &str = "
SELECT release.uuid AS album,song.uuid AS recording,coalesce(t.title,song.title) AS title,
  d.position::int AS medium,t.position::int AS position,t.number,
  nullif(coalesce(t.length_ms,s.length_ms),-1) AS length_ms,s.isrcs,
  from_source.provider,from_source.value,
  credit.names,credit.join_phrases,credit.artists
FROM items release
JOIN tracks t ON t.release_id=release.id AND t.part=1
JOIN discs d ON d.id=t.disc_id
JOIN songs s ON s.item_id=t.song_id
JOIN items song ON song.id=s.item_id
LEFT JOIN LATERAL (
  SELECT 'musicbrainz' AS provider,song.uuid::text AS value
  FROM musicbrainz_records m WHERE m.item_id=song.id
  UNION ALL
  (SELECT x.provider,x.value FROM external_ids x
    WHERE x.item_id=song.id AND x.provider<>'isrc' ORDER BY x.provider LIMIT 1)
  LIMIT 1
) from_source ON true
LEFT JOIN LATERAL (
  SELECT array_agg(n.name ORDER BY n.position) AS names,
    array_agg(coalesce(n.join_phrase,'') ORDER BY n.position) AS join_phrases,
    array_agg(a.uuid ORDER BY n.position) AS artists
  FROM artist_credit_names n JOIN items a ON a.id=n.artist_id
  WHERE n.artist_credit_id=coalesce(t.artist_credit_id,s.artist_credit_id)
) credit ON true
WHERE release.uuid=ANY($1)
ORDER BY release.uuid,d.position,t.position";

#[derive(FromRow)]
struct Track {
    album: Uuid,
    recording: Uuid,
    title: String,
    medium: i32,
    position: i32,
    number: Option<String>,
    length_ms: Option<i32>,
    isrcs: Option<Vec<String>>,
    provider: Option<String>,
    value: Option<String>,
    names: Option<Vec<String>>,
    join_phrases: Option<Vec<String>>,
    artists: Option<Vec<Uuid>>,
}

impl Track {
    fn entry(self) -> Entry {
        let artists = self.artists.unwrap_or_default();
        let source = self.provider.unwrap_or_else(|| "catalog".into());
        let mb = source == "musicbrainz";
        let credits = self
            .names
            .unwrap_or_default()
            .into_iter()
            .zip(self.join_phrases.unwrap_or_default())
            .zip(&artists)
            .map(|((name, join_phrase), artist)| Credit {
                name,
                join_phrase,
                id: mb.then(|| artist.to_string()),
            })
            .collect();
        let isrcs = self.isrcs.unwrap_or_default();
        let link = Link {
            entity_id: Some(self.recording),
            relation: if mb { "track" } else { "store_track" }.into(),
            title: self.title,
            medium: Some(self.medium),
            position: Some(self.position),
            track_number: self.number,
            duration_ms: self.length_ms.map(i64::from),
            target: self.value.map(|value| Reference {
                kind: "recording".into(),
                scheme: source.clone(),
                value,
            }),
            source: Some(source),
            credits,
            ..Default::default()
        };
        Entry {
            album: self.album,
            artist: artists.first().copied(),
            link,
            codes: codes(&isrcs),
        }
    }
}

/// One indexed read for the whole artist. Combine each group separately.
pub async fn read_groups(
    pool: &PgPool,
    selected: Uuid,
    groups: &[&[Uuid]],
) -> sqlx::Result<Vec<Row>> {
    let mut positions = BTreeMap::new();
    for (index, group) in groups.iter().enumerate() {
        for (order, &id) in group.iter().enumerate() {
            positions.entry(id).or_insert((index, order));
        }
    }
    let albums = positions.keys().copied().collect::<Vec<_>>();
    let tracks: Vec<Track> = sqlx::query_as(TRACKS).bind(albums).fetch_all(pool).await?;
    let mut by_release = BTreeMap::<_, Vec<Entry>>::new();
    for track in tracks {
        let album = track.album;
        let entry = track.entry();
        by_release
            .entry((album, entry.provider().to_owned()))
            .or_default()
            .push(entry);
    }
    let mut ranked = BTreeMap::<usize, Vec<Vec<Entry>>>::new();
    for ((id, _), list) in by_release {
        ranked.entry(positions[&id].0).or_default().push(list);
    }
    let mut rows = Vec::new();
    for mut lists in ranked.into_values() {
        lists.sort_by_key(|list| {
            (
                positions[&list[0].album].1,
                list[0].provider() != "musicbrainz",
            )
        });
        rows.extend(combine(lists, selected));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(provider: &str, position: i32, title: &str, ms: i64) -> Entry {
        Entry {
            album: Uuid::nil(),
            artist: None,
            link: Link {
                title: title.into(),
                position: Some(position),
                duration_ms: Some(ms),
                source: Some(provider.into()),
                ..Default::default()
            },
            codes: BTreeSet::new(),
        }
    }

    #[test]
    fn timing_and_conflicting_codes_bound_source_badges() {
        let mut left = track("apple", 1, "Sky", 180_000);
        let mut right = track("deezer", 1, "Sky", 176_000);
        assert!(left.compatible(&right, false));
        right.link.title = "Sky (Live)".into();
        assert!(!left.compatible(&right, true));
        right.link.title = "Sky".into();
        left.codes.insert("JPAAA2400001".into());
        right.codes.insert("JPAAA2400002".into());
        assert!(!left.compatible(&right, true));
        right.codes.clone_from(&left.codes);
        right.link.title = "空".into();
        assert!(left.compatible(&right, false));
        right.link.duration_ms = Some(150_000);
        assert!(!left.compatible(&right, true));
    }

    #[test]
    fn cross_script_needs_a_full_aligned_programme() {
        let apple = vec![
            track("apple", 1, "Snow", 101000),
            track("apple", 2, "Rain", 203000),
            track("apple", 3, "Cloud", 305000),
        ];
        let mut mb = vec![
            track("musicbrainz", 1, "雪", 101100),
            track("musicbrainz", 2, "雨", 203100),
            track("musicbrainz", 3, "雲", 305100),
        ];
        assert!(!apple[0].compatible(&mb[0], false));
        assert!(aligned(&apple, &mb));
        mb[2].link.medium = Some(2);
        assert!(!aligned(&apple, &mb));
        let result = combine(vec![apple, mb], Uuid::nil());
        assert!(result.iter().all(|r| r.others.is_empty()));
    }

    #[test]
    fn a_bonus_disc_keeps_its_own_slots_and_repeated_tracks() {
        let basic = vec![track("apple", 1, "Intro", 60000)];
        let mut bonus = track("musicbrainz", 1, "Intro", 60000);
        bonus.link.medium = Some(2);
        let edition = Uuid::new_v4();
        let mut longer = vec![track("musicbrainz", 1, "Intro", 60000), bonus];
        for e in &mut longer {
            e.album = edition;
        }
        let result = combine(vec![basic, longer], edition);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].others.len(), 1);
        assert!(result[1].others.is_empty());
    }
}
