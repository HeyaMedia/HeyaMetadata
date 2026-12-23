//! The same search over the typed rows of `projection` in PostgreSQL. Lists
//! never compose records.

use super::{Page, Query, Row};
use crate::{
    catalog::{lookup, served::read::SOURCES},
    musicbrainz::{Find, Mirror},
};
use anyhow::Result;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder, types::Json};
use uuid::Uuid;

type Builder = QueryBuilder<Postgres>;

#[derive(sqlx::FromRow)]
struct Found {
    id: Option<Uuid>,
    kind: String,
    musicbrainz: Option<Uuid>,
    title: String,
    language: String,
    date: String,
    sort_date: String,
    providers: i64,
    photo: String,
    relevance: i64,
}

/// Kinds listed when there are no words, provider or kinds to narrow by.
const LISTED: [&str; 8] = [
    "movie",
    "tv",
    "anime",
    "artist",
    "person",
    "collection",
    "book",
    "audiobook",
];
/// Kinds of the groups other than music.
const NOT_MUSIC: [&str; 11] = [
    "movie",
    "collection",
    "tv",
    "season",
    "episode",
    "anime",
    "anime_season",
    "anime_episode",
    "book",
    "audiobook",
    "person",
];

fn group_kinds(group: &str) -> Option<&'static [&'static str]> {
    match group {
        "movies" => Some(&["movie"]),
        "collections" => Some(&["collection"]),
        "tv" => Some(&["tv", "season", "episode"]),
        "anime" => Some(&["anime", "anime_season", "anime_episode"]),
        "books" => Some(&["book", "audiobook"]),
        "people" => Some(&["person"]),
        _ => None,
    }
}

/// `%word%` with the pattern characters of the word escaped.
fn contains(word: &str) -> String {
    let escaped = word
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

const FOLDED: &str = "regexp_replace(lower(p.title),'[^[:alnum:]]','','g')";

struct Terms {
    q: String,
    /// The folded spelling, when it differs from `q`.
    key: Option<String>,
}

impl Query<'_> {
    /// The rows that match, one for each record, as the `saved` query.
    fn saved(&self, b: &mut Builder, terms: &Terms) {
        let Terms { q, key } = terms;
        let music = self.group == "music";
        b.push("SELECT c.id,c.kind,c.musicbrainz,c.title,c.language,c.date,");
        if music {
            b.push(
                "CASE WHEN c.kind='artist' THEN coalesce(greatest(l.latest,m.latest),'')
                 ELSE c.date END",
            );
        } else {
            b.push("c.date");
        }
        b.push(" AS sort_date,c.providers,''::text AS photo,c.relevance,c.votes FROM (");
        b.push(if q.is_empty() {
            "SELECT "
        } else {
            "SELECT DISTINCT ON (p.entity_id) "
        });
        b.push(
            "p.entity_id AS id,p.kind,p.mbid AS musicbrainz,p.title,p.language,p.date,
             cardinality(p.providers)::bigint AS providers,p.votes,",
        );
        if q.is_empty() {
            b.push("0::bigint");
        } else {
            b.push("(CASE WHEN lower(p.title)=").push_bind(q.clone());
            if let Some(key) = key {
                b.push(format!(" OR {FOLDED}=")).push_bind(key.clone());
            }
            b.push(" THEN 0 WHEN ")
                .push_bind(q.clone())
                .push("=ANY(p.names)");
            if let Some(key) = key {
                b.push(" OR ").push_bind(key.clone()).push("=ANY(p.names)");
            }
            b.push(" THEN 1 WHEN starts_with(lower(p.title),")
                .push_bind(q.clone())
                .push(")");
            if let Some(key) = key {
                b.push(format!(" OR starts_with({FOLDED},"))
                    .push_bind(key.clone())
                    .push(")");
            }
            b.push(" THEN 2 ELSE 3 END)::bigint");
        }
        b.push(" AS relevance FROM projection p WHERE p.visible AND p.kind IS NOT NULL");
        if q.is_empty() {
            b.push(" AND p.main");
        } else {
            b.push(" AND p.entity_id IN (");
            for (i, word) in std::iter::once(q).chain(key.iter()).enumerate() {
                if i > 0 {
                    b.push(" UNION ALL ");
                }
                b.push(
                    "SELECT entity_id FROM projection WHERE visible AND search_text(names) LIKE ",
                )
                .push_bind(contains(word))
                .push(" AND EXISTS(SELECT FROM unnest(names) n WHERE strpos(n,")
                .push_bind(word.clone())
                .push(")>0)");
            }
            b.push(" UNION ALL SELECT entity_id FROM projection WHERE visible AND keys @> ARRAY[")
                .push_bind(q.clone())
                .push("] UNION ALL SELECT unnest(")
                .push_bind(self.series.to_vec())
                .push(
                    ") UNION ALL SELECT s.entity_id FROM named n
                      JOIN projection s ON s.mbid=n.mbid AND s.kind=n.kind)",
                );
        }

        // What the kind, kinds, group and default filters leave.
        let mut kinds: Option<Vec<&str>> = (!self.kinds.is_empty()).then(|| self.kinds.to_vec());
        let mut narrow = |only: &[&'static str]| match &mut kinds {
            Some(kinds) => kinds.retain(|k| only.contains(k)),
            None => kinds = Some(only.to_vec()),
        };
        if let Some(only) = group_kinds(self.group) {
            narrow(only);
        }
        if q.is_empty() && self.provider.is_empty() && self.kinds.is_empty() {
            narrow(&LISTED);
        }
        if !self.kind.is_empty() {
            let wanted = self.kind.to_owned();
            b.push(" AND p.kind=").push_bind(wanted);
        }
        if let Some(kinds) = &kinds {
            let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_owned()).collect();
            match kinds.as_slice() {
                [one] => b.push(" AND p.kind=").push_bind(one.clone()),
                _ => b.push(" AND p.kind=ANY(").push_bind(kinds).push(")"),
            };
        }
        if music {
            b.push(" AND NOT p.kind=ANY(")
                .push_bind(NOT_MUSIC.map(str::to_owned).to_vec())
                .push(")");
        }
        if let Some((kind, value)) = self.company {
            b.push(format!(
                " AND p.entity_id IN (SELECT s.entity_id FROM reference r
                  JOIN entity_company e ON e.target=r.id JOIN {SOURCES} s ON s.source_key=e.source
                  WHERE r.scheme=(SELECT id FROM word WHERE name='tmdb') AND e.network="
            ))
            .push_bind(kind == "network")
            .push(" AND r.kind=(SELECT id FROM word WHERE name=")
            .push_bind(kind.to_owned())
            .push(") AND r.value=")
            .push_bind(value.to_owned())
            .push(")");
        }
        if let Some(year) = self.year {
            b.push(" AND left(p.date,4)=").push_bind(year.to_string());
        }
        if !self.provider.is_empty() {
            b.push(" AND p.providers @> ARRAY[")
                .push_bind(self.provider.to_owned())
                .push("]");
        }
        if !self.genre.is_empty() {
            b.push(" AND p.genre_keys @> ARRAY[")
                .push_bind(self.genre.to_lowercase())
                .push("]");
        }
        if !q.is_empty() {
            b.push(" ORDER BY p.entity_id,(p.language<>")
                .push_bind(self.language.to_owned())
                .push("),(p.language<>'und'),(p.language<>'en-US'),p.language");
        }
        b.push(") c");
        if music {
            b.push(" LEFT JOIN local_dates l ON l.artist=c.id LEFT JOIN mirror_dates m ON m.mbid=c.musicbrainz");
        }
    }

    pub(super) async fn served_page(
        &self,
        pool: &PgPool,
        mirror: Option<&Mirror>,
    ) -> Result<Page<Row>> {
        let q = self.q.trim().to_lowercase();
        let key = lookup::name_key(self.q);
        let terms = Terms {
            key: (!key.is_empty() && key != q).then_some(key),
            q,
        };
        let q = terms.q.as_str();
        let mirror_kind = if self.browse {
            String::from("artist")
        } else {
            self.kind.replace('_', "-")
        };
        let mirror_matches = self.genre.is_empty() && matches!(self.provider, "" | "musicbrainz");
        let music = self.group == "music";
        let ranked = mirror.filter(|m| music && m.has("artist"));
        let music_browse = q.is_empty() && ranked.is_some() && mirror_matches;
        let music_order = music_browse && matches!(self.sort, "newest" | "oldest");

        let named: Vec<Value> = match mirror.filter(|_| !q.is_empty() && mirror_matches) {
            Some(mirror) => {
                let one = [mirror_kind.as_str()];
                let kinds: &[&str] = if self.browse {
                    &["artist"]
                } else {
                    match mirror_kind.as_str() {
                        "" => &super::MIRRORED,
                        kind if super::MIRRORED.contains(&kind) => &one,
                        _ => &[],
                    }
                };
                mirror
                    .find(&Find {
                        q,
                        kinds,
                        exact: self.titled,
                        year: self.year,
                        limit: super::MATCHES,
                        ..Default::default()
                    })
                    .await?
                    .iter()
                    .map(|m| {
                        json!({
                            "kind": m.kind().replace('-', "_"), "mbid": m.mbid, "title": m.title,
                            "date": m.date, "relevance": m.rank, "latest": m.latest,
                        })
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        // The artists that the catalogue has, for their dates.
        let saved: Vec<Option<Uuid>> = match ranked {
            Some(_) => {
                sqlx::query_scalar(
                    "SELECT mbid FROM projection WHERE visible AND main AND kind='artist'",
                )
                .fetch_all(pool)
                .await?
            }
            None => Vec::new(),
        };
        let artists = saved.len() as i64;
        let saved: Vec<Uuid> = saved.into_iter().flatten().collect();
        let mirror_dates: Vec<Value> = match ranked {
            Some(mirror) => mirror
                .latest(&saved)
                .await?
                .iter()
                .map(|(mbid, latest)| json!({"mbid": mbid, "latest": latest}))
                .collect(),
            None => Vec::new(),
        };
        let mut unsaved = None;
        let mut page_offset = self.offset;
        let mut extra: Vec<Value> = Vec::new();
        if let (Some(mirror), true) = (ranked, music_browse) {
            // At most this many saved rows can precede the requested page.
            let before = if self.provider.is_empty() && self.kinds.is_empty() {
                self.offset.min(artists)
            } else {
                self.offset
            };
            let (count, found) = mirror
                .ranked(self.sort, &saved, self.limit + before, self.offset - before)
                .await?;
            extra = found
                .iter()
                .map(|a| json!({"mbid": a.mbid, "title": a.title, "latest": a.latest}))
                .collect();
            unsaved = Some(count);
            page_offset = before;
        }
        let credits = self.browse
            && self.genre.is_empty()
            && self.provider.is_empty()
            && (matches!(self.group, "people" | "collections")
                || (self.group.is_empty() && !q.is_empty()));

        let with = |b: &mut Builder| {
            b.push("WITH named AS (SELECT * FROM jsonb_to_recordset(")
                .push_bind(Json(named.clone()))
                .push(") AS n(kind text,mbid uuid,title text,date text,relevance bigint,latest text))");
            if music {
                b.push(", mirror_dates AS (SELECT * FROM jsonb_to_recordset(")
                    .push_bind(Json(mirror_dates.clone()))
                    .push(
                        ") AS m(mbid uuid,latest text)),
                     local_dates AS (
                        SELECT artist,max(date) AS latest FROM (
                            SELECT s.entity_id AS artist,coalesce(r.date,t.date) AS date
                            FROM projection p
                            JOIN (SELECT entity_id,source_key FROM source_record
                                  UNION ALL SELECT entity_id,source_key FROM imported_source) s
                                ON s.entity_id=p.entity_id
                            JOIN store_release r ON r.source=s.source_key AND NOT r.song_album
                            LEFT JOIN reference t ON t.id=r.release
                            WHERE p.main AND p.visible AND p.kind='artist'
                        ) d WHERE date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
                            AND date<=to_char(now() AT TIME ZONE 'utc','YYYY-MM-DD')
                        GROUP BY artist
                     )",
                    );
            }
            b.push(", saved AS (");
            self.saved(b, &terms);
            b.push(
                ") , merged AS (SELECT id,kind,musicbrainz,title,language,date,sort_date,providers,
                     photo,relevance,votes FROM saved",
            );
            if music_browse {
                b.push(
                    " UNION ALL SELECT NULL,'artist',mbid,title,'','',latest,1,'',0,0
                      FROM jsonb_to_recordset(",
                )
                .push_bind(Json(extra.clone()))
                .push(") AS a(mbid uuid,title text,latest text)");
            } else if !named.is_empty() {
                let date = if ranked.is_some() {
                    "CASE WHEN n.kind='artist' THEN n.latest ELSE n.date END"
                } else {
                    "n.date"
                };
                b.push(format!(
                    " UNION ALL SELECT NULL,n.kind,n.mbid,n.title,'',n.date,{date},1,'',
                        n.relevance,0 FROM named n
                      WHERE NOT EXISTS (SELECT FROM saved s WHERE s.kind=n.kind
                        AND s.musicbrainz=n.mbid)"
                ));
            }
            if credits {
                self.credits(b, &terms);
            }
            b.push(")");
        };

        // The artists of the ranking are not in this query as a whole.
        let mut count = Builder::new("");
        with(&mut count);
        count.push(if music_browse {
            " SELECT count(*) FROM saved"
        } else {
            " SELECT count(*) FROM merged"
        });
        let mut page = Builder::new("");
        with(&mut page);
        page.push(
            " SELECT id,kind,musicbrainz,title,language,date,sort_date,providers,photo,relevance
              FROM merged ORDER BY ",
        );
        if !q.is_empty() {
            page.push("relevance,");
        }
        page.push(match self.sort {
            "newest" if music_order => "sort_date DESC,",
            "newest" => "nullif(sort_date,'') DESC NULLS LAST,",
            "oldest" => "nullif(sort_date,'') ASC NULLS LAST,",
            "votes" => "votes DESC,",
            "category" if self.group == "people" => "(photo='' AND providers=0),votes DESC,",
            "category" => {
                "CASE kind WHEN 'movie' THEN 1 WHEN 'tv' THEN 2 WHEN 'anime' THEN 3
                 WHEN 'artist' THEN 4 WHEN 'person' THEN 5 ELSE 6 END,"
            }
            _ => "",
        });
        page.push(match (music_order, self.sort) {
            (true, "newest") => "coalesce(musicbrainz,id) DESC,kind,id",
            (true, "oldest") => "coalesce(musicbrainz,id),kind,id",
            _ if !q.is_empty() => "lower(title),kind,providers DESC,coalesce(musicbrainz,id),id",
            _ => "lower(title),kind,coalesce(musicbrainz,id),id",
        });
        page.push(" LIMIT ")
            .push_bind(self.limit)
            .push(" OFFSET ")
            .push_bind(page_offset);
        let (total, rows) = tokio::try_join!(
            count.build_query_scalar::<i64>().fetch_one(pool),
            page.build_query_as::<Found>().fetch_all(pool),
        )?;
        Ok(Page {
            total: total + unsaved.unwrap_or(0),
            data: rows
                .into_iter()
                .map(|r| Row {
                    id: r.id,
                    kind: r.kind,
                    musicbrainz: r.musicbrainz,
                    title: r.title,
                    language: r.language,
                    date: r.date,
                    sort_date: r.sort_date,
                    providers: r.providers,
                    photo: r.photo,
                    relevance: r.relevance,
                    full_total: None,
                })
                .collect(),
        })
    }

    /// People and collections that titles credit and that have no record.
    fn credits(&self, b: &mut Builder, terms: &Terms) {
        let Terms { q, key } = terms;
        b.push(
            " UNION ALL SELECT c.entity_id,k.name,NULL,
                (array_agg(r.name ORDER BY (nullif(r.image,'') IS NOT NULL) DESC,r.name DESC))[1],
                '','','',0,coalesce(max(CASE WHEN t.name='tmdb' THEN nullif(r.image,'') END),''),",
        );
        if q.is_empty() {
            b.push("0::bigint");
        } else {
            b.push("min(CASE WHEN lower(r.name)=")
                .push_bind(q.clone())
                .push(" THEN 0 WHEN starts_with(lower(r.name),")
                .push_bind(q.clone())
                .push(") THEN 2 ELSE 3 END)::bigint");
        }
        b.push(
            ",max(n.titles)::bigint FROM credited n
             JOIN reference r ON r.id=n.reference
             JOIN word k ON k.id=r.kind
             JOIN word t ON t.id=r.scheme
             JOIN claim c ON c.kind=k.name AND c.scheme=t.name AND c.value=r.value
             WHERE r.name IS NOT NULL AND ",
        );
        b.push(match self.group {
            "people" => "k.name='person'",
            "collections" => "k.name='collection'",
            _ => "k.name='person' AND n.acting",
        });
        if !q.is_empty() {
            b.push(" AND (lower(r.name) LIKE ")
                .push_bind(contains(q))
                .push(" OR r.value=")
                .push_bind(q.clone());
            if let Some(key) = key {
                b.push(" OR regexp_replace(lower(r.name),'[^[:alnum:]]','','g') LIKE ")
                    .push_bind(contains(key));
            }
            if let Ok(id) = Uuid::parse_str(q) {
                b.push(" OR c.entity_id=").push_bind(id);
            }
            b.push(")");
        }
        b.push(
            " AND NOT EXISTS (SELECT FROM projection p WHERE p.entity_id=c.entity_id AND p.visible)
             GROUP BY c.entity_id,k.name",
        );
    }
}
