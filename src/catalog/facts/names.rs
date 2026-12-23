//! The lookup tables. Rows hold their keys, and `Facts` holds the text.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, PgConnection};

use crate::catalog::model::Reference;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Lookup {
    Genre,
    Keyword,
    Job,
    Company,
    Language,
    Country,
    WatchProvider,
    ImageCategory,
    Word,
}

impl Lookup {
    fn table(self) -> &'static str {
        match self {
            Self::Genre => "genre_name",
            Self::Keyword => "keyword",
            Self::Job => "job",
            Self::Company => "company",
            Self::Language => "language",
            Self::Country => "country",
            Self::WatchProvider => "watch_provider",
            Self::ImageCategory => "image_category",
            Self::Word => "word",
        }
    }
}

/// What a `reference` row says about its target.
#[derive(Debug, Default, Clone)]
pub(super) struct Target {
    pub id: i32,
    pub name: Option<String>,
    pub image: Option<String>,
    pub image_thumbnail: Option<String>,
    pub date: Option<String>,
    pub overview: Option<String>,
}

/// The keys of the text that a write needs. A first pass over the facts
/// collects the text, `resolve` adds what is new, and a second pass reads keys.
#[derive(Default)]
pub(super) struct Keys {
    names: BTreeMap<Lookup, BTreeMap<String, i32>>,
    references: BTreeMap<Reference, Target>,
}

impl Keys {
    pub fn id(&mut self, lookup: Lookup, name: &str) -> i32 {
        let known = self.names.entry(lookup).or_default();
        if let Some(&id) = known.get(name) {
            return id;
        }
        known.insert(name.to_owned(), 0);
        0
    }

    /// `seen` is what one link says about the target. A new row takes the first
    /// value of each field. Before `resolve`, the returned values are those.
    pub fn reference(&mut self, reference: &Reference, seen: Target) -> Target {
        self.id(Lookup::Word, &reference.kind);
        self.id(Lookup::Word, &reference.scheme);
        let Some(known) = self.references.get_mut(reference) else {
            self.references.insert(reference.clone(), seen.clone());
            return seen;
        };
        if known.id == 0 {
            known.name = known.name.take().or(seen.name);
            known.image = known.image.take().or(seen.image);
            known.image_thumbnail = known.image_thumbnail.take().or(seen.image_thumbnail);
            known.date = known.date.take().or(seen.date);
            known.overview = known.overview.take().or(seen.overview);
        }
        known.clone()
    }

    /// Add what is new and read the keys. The number of statements does not
    /// depend on the number of values.
    ///
    /// Two writers cannot deadlock, if each calls this once in a transaction.
    /// Both add to the tables in the order of `Lookup`, then to `reference`, and
    /// within a table in the order of the unique key. So a writer only ever
    /// waits for one that is ahead of it in that order. Only missing values are
    /// inserted, which keeps the keys compact.
    pub async fn resolve(&mut self, conn: &mut PgConnection) -> Result<()> {
        for (lookup, known) in &mut self.names {
            let table = lookup.table();
            let names: Vec<String> = known.keys().cloned().collect();
            if *lookup == Lookup::Genre {
                add_genres(conn, &names).await?;
            } else {
                sqlx::query(AssertSqlSafe(format!(
                    "INSERT INTO {table}(name) SELECT n FROM unnest($1::text[]) n
                 WHERE NOT EXISTS (SELECT FROM {table} t WHERE t.name=n)
                 ORDER BY n ON CONFLICT DO NOTHING"
                )))
                .bind(&names)
                .execute(&mut *conn)
                .await?;
            }
            let rows: Vec<(String, i32)> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT name,id FROM {table} WHERE name = ANY($1)"
            )))
            .bind(&names)
            .fetch_all(&mut *conn)
            .await?;
            known.extend(rows);
        }
        if self.references.is_empty() {
            return Ok(());
        }
        let words = self
            .names
            .get(&Lookup::Word)
            .context("reference without words")?;
        let (mut kinds, mut schemes, mut values) = (Vec::new(), Vec::new(), Vec::new());
        let (mut names, mut images, mut thumbnails) = (Vec::new(), Vec::new(), Vec::new());
        let (mut dates, mut overviews) = (Vec::new(), Vec::new());
        for (reference, seen) in &self.references {
            kinds.push(words[&reference.kind]);
            schemes.push(words[&reference.scheme]);
            values.push(reference.value.clone());
            names.push(seen.name.clone());
            images.push(seen.image.clone());
            thumbnails.push(seen.image_thumbnail.clone());
            dates.push(seen.date.clone());
            overviews.push(seen.overview.clone());
        }
        sqlx::query(
            "INSERT INTO reference(kind,scheme,value,name,image,image_thumbnail,date,overview)
             SELECT * FROM unnest($1::int[],$2::int[],$3::text[],$4::text[],$5::text[],
                 $6::text[],$7::text[],$8::text[])
                 AS n(kind,scheme,value,name,image,image_thumbnail,date,overview)
             WHERE NOT EXISTS (SELECT FROM reference r
                 WHERE (r.kind,r.scheme,r.value)=(n.kind,n.scheme,n.value))
             ORDER BY 1,2,3 ON CONFLICT DO NOTHING",
        )
        .bind(&kinds)
        .bind(&schemes)
        .bind(&values)
        .bind(&names)
        .bind(&images)
        .bind(&thumbnails)
        .bind(&dates)
        .bind(&overviews)
        .execute(&mut *conn)
        .await?;
        let rows: Vec<Stored> = sqlx::query_as(
            "SELECT r.kind,r.scheme,r.value,r.id,r.name,r.image,r.image_thumbnail,r.date,r.overview
             FROM reference r
             JOIN unnest($1::int[],$2::int[],$3::text[]) AS n(kind,scheme,value)
             ON (r.kind,r.scheme,r.value)=(n.kind,n.scheme,n.value)",
        )
        .bind(&kinds)
        .bind(&schemes)
        .bind(&values)
        .fetch_all(&mut *conn)
        .await?;
        let mut stored: BTreeMap<(i32, i32, String), Target> = rows
            .into_iter()
            .map(|r| {
                let target = Target {
                    id: r.id,
                    name: r.name,
                    image: r.image,
                    image_thumbnail: r.image_thumbnail,
                    date: r.date,
                    overview: r.overview,
                };
                ((r.kind, r.scheme, r.value), target)
            })
            .collect();
        for (reference, target) in &mut self.references {
            let key = (
                words[&reference.kind],
                words[&reference.scheme],
                reference.value.clone(),
            );
            *target = stored.remove(&key).context("reference was not saved")?;
        }
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct Stored {
    kind: i32,
    scheme: i32,
    value: String,
    id: i32,
    name: Option<String>,
    image: Option<String>,
    image_thumbnail: Option<String>,
    date: Option<String>,
    overview: Option<String>,
}

/// A spelling that is new joins the genre that another case of it names, or
/// becomes a genre of its own.
async fn add_genres(conn: &mut PgConnection, names: &[String]) -> Result<()> {
    sqlx::query(
        "INSERT INTO genre(name)
         SELECT DISTINCT ON (lower(n)) n FROM unnest($1::text[]) n
         WHERE NOT EXISTS (SELECT FROM genre_name s WHERE lower(s.name)=lower(n))
             AND NOT EXISTS (SELECT FROM genre g WHERE lower(g.name)=lower(n))
         ORDER BY lower(n),n ON CONFLICT DO NOTHING",
    )
    .bind(names)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO genre_name(genre,name)
         SELECT coalesce(
             (SELECT s.genre FROM genre_name s WHERE lower(s.name)=lower(n) ORDER BY s.id LIMIT 1),
             (SELECT g.id FROM genre g WHERE lower(g.name)=lower(n))), n
         FROM unnest($1::text[]) n
         WHERE NOT EXISTS (SELECT FROM genre_name s WHERE s.name=n)
         ORDER BY n ON CONFLICT DO NOTHING",
    )
    .bind(names)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The text of the keys that a read found. A first pass collects the keys,
/// `resolve` reads their text, and a second pass builds the facts.
#[derive(Default)]
pub(super) struct Names {
    wanted: BTreeMap<Lookup, BTreeSet<i32>>,
    names: BTreeMap<(Lookup, i32), String>,
    wanted_references: BTreeSet<i32>,
    references: BTreeMap<i32, (Reference, Target)>,
}

impl Names {
    pub fn name(&mut self, lookup: Lookup, id: i32) -> String {
        match self.names.get(&(lookup, id)) {
            Some(name) => name.clone(),
            None => {
                self.wanted.entry(lookup).or_default().insert(id);
                String::new()
            }
        }
    }

    pub fn reference(&mut self, id: i32) -> (Reference, Target) {
        match self.references.get(&id) {
            Some(known) => known.clone(),
            None => {
                self.wanted_references.insert(id);
                let empty = Reference {
                    kind: String::new(),
                    scheme: String::new(),
                    value: String::new(),
                };
                (empty, Target::default())
            }
        }
    }

    /// Two statements, however many keys there are.
    pub async fn resolve(&mut self, conn: &mut PgConnection) -> Result<()> {
        let lookups: Vec<Lookup> = self.wanted.keys().copied().collect();
        if !lookups.is_empty() {
            let sql = lookups
                .iter()
                .enumerate()
                .map(|(i, lookup)| {
                    format!(
                        "SELECT {i} AS t,id,name FROM {} WHERE id = ANY(${})",
                        lookup.table(),
                        i + 1
                    )
                })
                .collect::<Vec<_>>()
                .join(" UNION ALL ");
            let mut query = sqlx::query_as::<_, (i32, i32, String)>(AssertSqlSafe(sql));
            for ids in self.wanted.values() {
                query = query.bind(ids.iter().copied().collect::<Vec<_>>());
            }
            for (table, id, name) in query.fetch_all(&mut *conn).await? {
                self.names.insert((lookups[table as usize], id), name);
            }
        }
        if !self.wanted_references.is_empty() {
            let rows: Vec<Described> = sqlx::query_as(
                "SELECT k.name AS kind,s.name AS scheme,r.value,r.id,r.name,r.image,
                    r.image_thumbnail,r.date,r.overview
                 FROM reference r JOIN word k ON k.id=r.kind JOIN word s ON s.id=r.scheme
                 WHERE r.id = ANY($1)",
            )
            .bind(self.wanted_references.iter().copied().collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await?;
            for r in rows {
                let reference = Reference {
                    kind: r.kind,
                    scheme: r.scheme,
                    value: r.value,
                };
                let target = Target {
                    id: r.id,
                    name: r.name,
                    image: r.image,
                    image_thumbnail: r.image_thumbnail,
                    date: r.date,
                    overview: r.overview,
                };
                self.references.insert(r.id, (reference, target));
            }
        }
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct Described {
    kind: String,
    scheme: String,
    value: String,
    id: i32,
    name: Option<String>,
    image: Option<String>,
    image_thumbnail: Option<String>,
    date: Option<String>,
    overview: Option<String>,
}
