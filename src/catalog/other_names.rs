//! The names of songs, albums and artists in another script than their title: the
//! English and romaji names of Japanese music, and the other way round.
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use heya_metadata_api::{ItemNames, NameSource, OtherName, script};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

/// A song with more names than this has mostly spellings of the same ones.
const MOST: usize = 30;

/// Every name with the language, the source and how often it is used. A track
/// has a title only where it differs from that of the song.
const NAMES: &str = "WITH asked AS MATERIALIZED (
  SELECT i.id,i.kind,CASE i.kind WHEN 'album' THEN i.id WHEN 'release' THEN r.album_id END AS album
  FROM items i LEFT JOIN releases r ON r.item_id=i.id AND i.kind='release'
  WHERE i.id=ANY($1) AND i.kind IN ('song','album','release','artist')
), known AS (
  SELECT a.id,t.title,r.language_id,'release' AS source FROM asked a
    JOIN tracks t ON t.song_id=a.id JOIN releases r ON r.item_id=t.release_id
    WHERE a.kind='song' AND t.title IS NOT NULL
  UNION ALL
  SELECT a.id,i.title,r.language_id,'release' FROM asked a
    JOIN releases r ON r.album_id=a.album JOIN items i ON i.id=r.item_id
  UNION ALL
  SELECT a.id,t.title,t.language_id,'alias' FROM asked a
    JOIN links l ON l.from_id=a.id JOIN link_types y ON y.id=l.type_id AND y.name='performance'
    JOIN titles t ON t.item_id=l.to_id AND t.type<>'search hint' WHERE a.kind='song'
  UNION ALL
  SELECT a.id,t.title,t.language_id,CASE t.type WHEN 'search hint' THEN 'hint' WHEN 'main' THEN 'store' ELSE 'alias' END
    FROM asked a JOIN titles t ON t.item_id IN (a.id,a.album)
  UNION ALL
  -- As the releases name an artist, and the name to sort by, which is often Latin.
  SELECT a.id,n.name,NULL,'release' FROM asked a
    JOIN artist_credit_names n ON n.artist_id=a.id WHERE a.kind='artist'
  UNION ALL
  SELECT a.id,i.sort_title,NULL,'hint' FROM asked a JOIN items i ON i.id=a.id
    WHERE a.kind='artist' AND i.sort_title IS NOT NULL
)
SELECT json_build_array(k.id,k.title,l.code,k.source,count(*)) AS row
FROM known k LEFT JOIN terms l ON l.id=k.language_id
GROUP BY k.id,k.title,l.code,k.source ORDER BY k.id,count(*) DESC,k.title";

type Known = (i32, String, Option<String>, NameSource, i64);

pub(crate) async fn read(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<ItemNames>> {
    let items: Vec<(i32, Uuid, String)> = sqlx::query_as(
        "SELECT id,uuid,title FROM items WHERE uuid=ANY($1)
         AND kind IN ('song','album','release','artist') ORDER BY id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let rows: Vec<Json<Known>> = sqlx::query_scalar(NAMES)
        .bind(items.iter().map(|item| item.0).collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
    let mut known: HashMap<i32, Vec<Known>> = HashMap::new();
    for Json(row) in rows {
        known.entry(row.0).or_default().push(row);
    }
    Ok(items
        .into_iter()
        .map(|(id, uuid, title)| ItemNames {
            id: uuid,
            names: others(&title, known.remove(&id).unwrap_or_default()),
        })
        .collect())
}

/// The names in another script than the title, each once and the best first.
fn others(title: &str, mut known: Vec<Known>) -> Vec<OtherName> {
    let own = script(title);
    known.sort_by(|a, b| (a.3 as u8, b.4, &a.1).cmp(&(b.3 as u8, a.4, &b.1)));
    let mut seen = HashSet::new();
    known
        .into_iter()
        .filter(|(_, name, ..)| {
            let script = script(name);
            name.len() <= 500 && script.is_some() && own.is_some() && script != own
        })
        .filter(|(_, name, ..)| seen.insert(name.to_lowercase()))
        .take(MOST)
        .map(|(_, name, language, source, _)| OtherName {
            name,
            language,
            source,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(name: &str, language: &str, source: NameSource, uses: i64) -> Known {
        (1, name.into(), Some(language.into()), source, uses)
    }

    #[test]
    fn a_japanese_song_has_its_latin_names_best_first() {
        let names = others(
            "ヘビーローテーション",
            vec![
                known("Heavy Rotation (store)", "en", NameSource::Store, 9),
                known("Hebii Rooteeshon", "ja", NameSource::Release, 1),
                known("Heavy Rotation", "ja", NameSource::Release, 3),
                known("HEAVY ROTATION", "en", NameSource::Alias, 1),
                known("ヘビーローテーション (Live)", "ja", NameSource::Release, 5),
            ],
        );
        let names: Vec<_> = names.iter().map(|name| name.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Heavy Rotation",
                "Hebii Rooteeshon",
                "Heavy Rotation (store)"
            ]
        );
    }

    #[test]
    fn a_latin_title_has_its_names_in_other_scripts_only() {
        let names = others(
            "Whistle",
            vec![
                known("휘파람", "ko", NameSource::Alias, 1),
                known("Hwi-param", "ko", NameSource::Alias, 1),
            ],
        );
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].name, "휘파람");
        assert!(others("1999", vec![known("一九九九", "ja", NameSource::Alias, 1)]).is_empty());
    }
}
