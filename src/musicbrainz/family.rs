//! How recordings belong together, and where a record was made.
use super::pg::Mirror;
use anyhow::Result;
use heya_metadata_api::{
    CreditPage, MadeAt, ReleaseLabel, SongArtist, SongFamily, SongLink, SongLinks, SongVersion,
    WorkVersions,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

/// Versions returned for one work or one kind of link. The totals count all.
const SHOWN: usize = 50;
/// Recordings read for one work or one kind of link.
const READ: i64 = 3000;
/// MusicBrainz's entry for a release without a label.
const NO_LABEL: Uuid = uuid::uuid!("157afde4-4bf5-4039-8ad2-5a15acc85176");

/// A recording that belongs to an asked one.
#[derive(sqlx::FromRow)]
struct Found {
    asked: Uuid,
    /// The work, or null for a direct link.
    work: Option<Uuid>,
    work_title: Option<String>,
    /// The kind of a direct link.
    link: Option<String>,
    /// The asked recording is the source of the direct link.
    forward: bool,
    uuid: Uuid,
    title: String,
    artists: Vec<Uuid>,
    names: Vec<String>,
    date: Option<String>,
    releases: i64,
    marks: Vec<String>,
}

/// The first release of recording `i`, its releases and its artists.
const VERSION: &str = "
    CROSS JOIN LATERAL (
        SELECT count(*) AS releases,least(i.date,min(nullif(r.date,''))) AS date
        FROM tracks t JOIN items r ON r.id=t.release_id WHERE t.song_id=i.id) n
    JOIN songs g ON g.item_id=i.id
    JOIN LATERAL (
        SELECT array_agg(a.uuid ORDER BY c.position) AS artists,
               array_agg(coalesce(nullif(c.name,''),a.title) ORDER BY c.position) AS names
        FROM artist_credit_names c JOIN items a ON a.id=c.artist_id
        WHERE c.artist_credit_id=g.artist_credit_id) p ON p.artists IS NOT NULL";

fn year(date: Option<&str>) -> Option<i16> {
    date?.get(..4)?.parse().ok().filter(|year| *year > 1850)
}

impl Found {
    fn version(&self) -> SongVersion {
        SongVersion {
            id: self.uuid,
            title: self.title.clone(),
            artists: self
                .artists
                .iter()
                .zip(&self.names)
                .map(|(id, name)| SongArtist {
                    id: *id,
                    name: name.clone(),
                })
                .collect(),
            year: year(self.date.as_deref()),
            releases: u32::try_from(self.releases).unwrap_or(u32::MAX),
            marks: self.marks.clone(),
        }
    }

    fn marked(&self, mark: &str) -> bool {
        self.marks.iter().any(|m| m == mark)
    }
}

/// The first recording of a work. MusicBrainz does not name it, so it takes two
/// signs: others are marked as covers, and the earliest unmarked one is by
/// one artist only.
fn original(all: &[&Found]) -> Option<SongVersion> {
    let covers: Vec<&&Found> = all.iter().filter(|v| v.marked("cover")).collect();
    let plain = || all.iter().filter(|v| v.marks.is_empty());
    let first = plain().filter_map(|v| year(v.date.as_deref())).min()?;
    let mut earliest: Vec<&&Found> = plain()
        .filter(|v| year(v.date.as_deref()) == Some(first))
        .collect();
    earliest.sort_by_key(|v| (std::cmp::Reverse(v.releases), v.uuid));
    let found = earliest.first()?;
    let [lead] = found.artists.as_slice() else {
        return None;
    };
    let alone = earliest.iter().all(|v| v.artists.as_slice() == [*lead]);
    let covered = covers.iter().any(|v| !v.artists.contains(lead));
    // A cover from before that year says that the first recording has no date.
    let before = covers
        .iter()
        .filter_map(|v| year(v.date.as_deref()))
        .any(|year| year < first);
    (alone && covered && !before).then(|| found.version())
}

/// The most released recording of each lead artist outside the asked credit.
fn by_others(all: &[&Found], own: &HashSet<Uuid>) -> Vec<SongVersion> {
    let mut found: Vec<&&Found> = all
        .iter()
        .filter(|v| !v.artists.iter().any(|a| own.contains(a)) && !v.marked("karaoke"))
        .collect();
    found.sort_by_key(|v| (std::cmp::Reverse(v.releases), v.uuid));
    let mut seen = HashSet::new();
    found
        .into_iter()
        .filter(|v| seen.insert(v.artists.first().copied()))
        .map(|v| v.version())
        .collect()
}

fn shorten(mut items: Vec<SongVersion>) -> (u32, Vec<SongVersion>) {
    let total = u32::try_from(items.len()).unwrap_or(u32::MAX);
    items.truncate(SHOWN);
    (total, items)
}

fn family(asked: Uuid, found: &[Found]) -> SongFamily {
    let mut family = SongFamily::default();
    let mut works: BTreeMap<Uuid, Vec<&Found>> = BTreeMap::new();
    let mut links: BTreeMap<SongLink, Vec<&Found>> = BTreeMap::new();
    for one in found {
        if let Some(work) = one.work {
            works.entry(work).or_default().push(one);
            continue;
        }
        let kind = match (one.link.as_deref(), one.forward) {
            (Some("samples material"), true) => SongLink::Samples,
            (Some("samples material"), false) => SongLink::SampledBy,
            (Some("remix"), true) => SongLink::RemixOf,
            (Some("remix"), false) => SongLink::Remixes,
            (Some("mashes up"), true) => SongLink::MashesUp,
            (Some("mashes up"), false) => SongLink::MashedUpIn,
            _ => continue,
        };
        links.entry(kind).or_default().push(one);
    }
    for (id, all) in works {
        let own = all.iter().find(|v| v.uuid == asked);
        let artists = own.map(|v| v.artists.iter().copied().collect());
        let (total, items) = shorten(by_others(&all, &artists.unwrap_or_default()));
        family.works.push(WorkVersions {
            id,
            title: all[0].work_title.clone().unwrap_or_default(),
            cover: own.is_some_and(|v| v.marked("cover")),
            // A truncated work cannot establish which recording came first.
            original: (all.len() < READ as usize)
                .then(|| original(&all))
                .flatten(),
            total,
            items,
        });
    }
    for (kind, mut all) in links {
        all.sort_by_key(|v| (std::cmp::Reverse(v.releases), v.uuid));
        let mut seen = HashSet::new();
        all.retain(|v| seen.insert(v.uuid));
        let (total, items) = shorten(all.iter().map(|v| v.version()).collect());
        family.links.push(SongLinks { kind, total, items });
    }
    family
}

impl Mirror {
    /// The families of recordings. One without any is left out.
    pub(crate) async fn families(&self, asked: &[Uuid]) -> Result<BTreeMap<Uuid, SongFamily>> {
        let works = format!(
            "SELECT s.uuid AS asked,w.uuid AS work,w.title AS work_title,NULL::text AS link,
                    true AS forward,i.uuid,i.title,p.artists,p.names,n.date,n.releases,
                    coalesce((SELECT array_agg(DISTINCT t.name ORDER BY t.name) FROM link_details d
                        JOIN terms t ON t.id=ANY(d.attribute_ids) WHERE d.link_id=ANY(v.ids)),'{{}}') AS marks
             FROM items s
             JOIN LATERAL (SELECT DISTINCT l.to_id,l.type_id FROM links l
                 JOIN link_types y ON y.id=l.type_id
                 WHERE l.from_id=s.id AND y.name='performance' AND y.to_kind='work'
                 ORDER BY l.to_id,l.type_id LIMIT 8) o ON true
             JOIN items w ON w.id=o.to_id
             JOIN LATERAL (SELECT l.from_id,array_agg(l.id) AS ids FROM links l
                 WHERE l.to_id=o.to_id AND l.type_id=o.type_id GROUP BY l.from_id
                 ORDER BY (l.from_id=s.id) DESC,l.from_id LIMIT $2) v ON true
             JOIN items i ON i.id=v.from_id {VERSION}
             WHERE s.uuid=ANY($1) AND s.kind='song'"
        );
        let links = format!(
            "SELECT s.uuid AS asked,NULL::uuid AS work,NULL::text AS work_title,v.name AS link,
                    v.forward,i.uuid,i.title,p.artists,p.names,n.date,n.releases,'{{}}'::text[] AS marks
             FROM items s
             JOIN LATERAL (SELECT y.name,l.from_id=s.id AS forward,
                     CASE WHEN l.from_id=s.id THEN l.to_id ELSE l.from_id END AS other
                 FROM (SELECT * FROM links WHERE from_id=s.id UNION SELECT * FROM links WHERE to_id=s.id) l
                 JOIN link_types y ON y.id=l.type_id
                 WHERE y.from_kind='song' AND y.to_kind='song'
                   AND y.name IN ('samples material','remix','mashes up') LIMIT $2) v ON true
             JOIN items i ON i.id=v.other AND i.id<>s.id {VERSION}
             WHERE s.uuid=ANY($1) AND s.kind='song'"
        );
        let read = |sql: String| {
            sqlx::query_as::<_, Found>(sqlx::AssertSqlSafe(sql))
                .bind(asked)
                .bind(READ)
                .fetch_all(&self.pool)
        };
        let (works, links) = tokio::try_join!(read(works), read(links))?;
        let mut all: BTreeMap<Uuid, Vec<Found>> = BTreeMap::new();
        for one in works.into_iter().chain(links) {
            all.entry(one.asked).or_default().push(one);
        }
        Ok(all
            .into_iter()
            .map(|(asked, found)| (asked, family(asked, &found)))
            .collect())
    }

    /// Add where records were made and what labels releases name.
    pub(super) async fn places_and_labels(
        &self,
        recordings: &[Uuid],
        releases: &[Uuid],
        page: &mut CreditPage,
    ) -> Result<()> {
        type Made = (Uuid, bool, String, Uuid, String, bool, Option<String>);
        let asked: Vec<Uuid> = recordings.iter().chain(releases).copied().collect();
        let made: Vec<Made> = sqlx::query_as(
            "SELECT s.uuid,s.kind='song',split_part(y.name,' ',1),p.uuid,p.title,p.kind='area',a.title
             FROM items s JOIN links l ON l.to_id=s.id JOIN link_types y ON y.id=l.type_id
             JOIN items p ON p.id=l.from_id
             LEFT JOIN places d ON d.item_id=p.id LEFT JOIN items a ON a.id=d.area_id
             WHERE s.uuid=ANY($1) AND s.kind IN ('song','release') AND y.from_kind IN ('place','area')
               AND y.name ~ '^(recorded|mixed|mastered|produced|engineered) (at|in)$'
             ORDER BY s.uuid,y.name,l.id",
        )
        .bind(&asked)
        .fetch_all(&self.pool)
        .await?;
        for (of, song, role, id, name, area, city) in made {
            let list = if song {
                &mut page.recordings.entry(of).or_default().places
            } else {
                page.release_places.entry(of).or_default()
            };
            if !list.iter().any(|one| one.id == id && one.role == role) {
                list.push(MadeAt {
                    role,
                    id,
                    name,
                    area,
                    city,
                });
            }
        }
        let labels: Vec<(Uuid, Uuid, String, Option<String>)> = sqlx::query_as(
            "SELECT r.uuid,i.uuid,i.title,l.catalog_number FROM items r
             JOIN release_labels l ON l.release_id=r.id JOIN items i ON i.id=l.label_id
             WHERE r.uuid=ANY($1) AND r.kind='release' AND i.uuid<>$2 ORDER BY r.uuid,l.position",
        )
        .bind(releases)
        .bind(NO_LABEL)
        .fetch_all(&self.pool)
        .await?;
        let mut seen: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
        for (release, id, name, catalog_number) in labels {
            if seen.entry(release).or_default().insert(id) {
                page.labels.entry(release).or_default().push(ReleaseLabel {
                    id,
                    name,
                    catalog_number: catalog_number.filter(|n| !n.trim().is_empty()),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(n: u128, artist: u128, date: &str, marks: &[&str]) -> Found {
        Found {
            asked: Uuid::from_u128(1),
            work: Some(Uuid::from_u128(99)),
            work_title: Some("Harbor".into()),
            link: None,
            forward: true,
            uuid: Uuid::from_u128(n),
            title: "Harbor".into(),
            artists: vec![Uuid::from_u128(artist)],
            names: vec![format!("Artist {artist}")],
            date: Some(date.into()).filter(|d: &String| !d.is_empty()),
            releases: i64::try_from(n).unwrap(),
            marks: marks.iter().map(|m| (*m).into()).collect(),
        }
    }

    #[test]
    fn an_original_needs_a_marked_cover_and_one_earliest_artist() {
        let first = |all: &[Found]| {
            let all: Vec<&Found> = all.iter().collect();
            original(&all).map(|v| v.id.as_u128())
        };
        let (own, later) = (found(1, 10, "1971-02-01", &[]), found(2, 10, "1980", &[]));
        let cover = found(3, 11, "1995", &["cover"]);
        assert_eq!(first(&[own, later, cover]), Some(1));
        // Nobody is marked as a cover.
        assert_eq!(
            first(&[found(1, 10, "1971", &[]), found(3, 11, "1995", &[])]),
            None
        );
        // Two artists in the same year.
        let two = [
            found(1, 10, "1971", &[]),
            found(2, 12, "1971", &[]),
            found(3, 11, "1995", &["cover"]),
        ];
        assert_eq!(first(&two), None);
        // The cover is older than all that has a date.
        let undated = [
            found(1, 10, "", &[]),
            found(2, 12, "1999", &[]),
            found(3, 11, "1995", &["cover"]),
        ];
        assert_eq!(first(&undated), None);
    }

    #[test]
    fn a_collaboration_does_not_establish_an_original() {
        let mut duet = found(1, 10, "1971", &[]);
        duet.artists.push(Uuid::from_u128(12));
        let cover = found(3, 11, "1995", &["cover"]);
        assert_eq!(original(&[&duet, &cover]), None);
    }

    #[test]
    fn versions_are_one_for_each_other_artist() {
        let all = [
            found(1, 10, "1971", &[]),
            found(2, 10, "1980", &["live"]),
            found(3, 11, "1995", &["cover"]),
            found(4, 11, "1996", &["cover", "live"]),
            found(5, 12, "2001", &["karaoke"]),
        ];
        let work = &family(Uuid::from_u128(1), &all).works[0];
        assert!(!work.cover);
        assert_eq!((work.total, work.items[0].id.as_u128()), (1, 4));
    }
}
