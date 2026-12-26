//! Search in the shape of the MusicBrainz search server.
use super::{
    Failure, Inc,
    query::{Clause, Term, parse},
};
use crate::musicbrainz::{kinds, pg::Mirror};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

/// Names of artists and labels read before they are ranked. More than that are
/// only counted up to here.
const CAP: i64 = 20_000;
/// The same for titles without an artist, and for an artist without a title.
const TITLES: i64 = 2_000;
/// How long a search may take in all its words, and then by the same title.
/// Both together stay well below the limit of a request.
const WIDE: &str = "3s";
const NARROW: &str = "4s";
/// Hits that a second criterion may still reorder.
const RANKED: i64 = 500;

#[derive(Default)]
struct Find {
    ids: Vec<Uuid>,
    artists: Vec<Uuid>,
    title: Vec<Term>,
    /// A name, an alias or a sort name.
    known: Vec<Term>,
    artist: Vec<Term>,
    barcode: Option<String>,
    isrc: Option<String>,
    dates: Option<(String, String)>,
    types: Vec<String>,
}

fn single(clause: Clause) -> Result<Term, Failure> {
    match <[Term; 1]>::try_from(clause.any) {
        Ok([term]) if !matches!(term, Term::Range(..)) => Ok(term),
        _ => Err(Failure::bad(format!("{} takes one text", clause.field))),
    }
}

fn plain(term: Term) -> Result<String, Failure> {
    match term {
        Term::Phrase(text) | Term::Words(text) => Ok(text),
        Term::Range(..) => Err(Failure::bad("a range is not supported here")),
    }
}

fn ids(clause: Clause) -> Result<Vec<Uuid>, Failure> {
    clause
        .any
        .into_iter()
        .map(|term| {
            plain(term)?
                .parse()
                .map_err(|_| Failure::bad(format!("{} takes IDs", clause.field)))
        })
        .collect()
}

impl Find {
    fn read(kind: &str, text: &str) -> Result<Self, Failure> {
        let mut find = Self::default();
        for clause in parse(text).map_err(Failure::bad)? {
            let field = clause.field.clone();
            match (kind, field.as_str()) {
                ("artist", "arid")
                | ("release", "reid")
                | ("release-group", "rgid")
                | ("recording", "rid")
                | ("label", "laid")
                    if find.ids.is_empty() =>
                {
                    find.ids = ids(clause)?;
                }
                ("release" | "release-group" | "recording", "arid") if find.artists.is_empty() => {
                    find.artists = ids(clause)?;
                }
                ("artist" | "label", "" | "alias" | "sortname") => {
                    find.known.push(single(clause)?);
                }
                (_, "")
                | ("artist", "artist")
                | ("label", "label")
                | ("release", "release")
                | ("release-group", "releasegroup" | "release")
                | ("recording", "recording") => find.title.push(single(clause)?),
                (
                    "release" | "release-group" | "recording",
                    "artist" | "artistname" | "creditname",
                ) => find.artist.push(single(clause)?),
                ("release", "barcode") if find.barcode.is_none() => {
                    find.barcode = Some(plain(single(clause)?)?);
                }
                ("recording", "isrc") if find.isrc.is_none() => {
                    find.isrc = Some(plain(single(clause)?)?.to_uppercase());
                }
                ("release-group", "firstreleasedate") if find.dates.is_none() => {
                    find.dates = match clause.any.as_slice() {
                        [Term::Range(from, to)] => Some((from.clone(), to.clone())),
                        _ => return Err(Failure::bad("firstreleasedate takes a range")),
                    };
                }
                ("release-group", "primarytype") if find.types.is_empty() => {
                    find.types = clause
                        .any
                        .into_iter()
                        .map(|term| Ok(plain(term)?.to_lowercase()))
                        .collect::<Result<_, Failure>>()?;
                }
                _ => {
                    return Err(Failure::bad(format!(
                        "the field {field} is not supported here, or given twice"
                    )));
                }
            }
        }
        let named = !(find.title.is_empty() && find.known.is_empty());
        let numbers = [
            !find.ids.is_empty(),
            find.barcode.is_some(),
            find.isrc.is_some(),
        ];
        if numbers.iter().filter(|given| **given).count() > 1
            || (matches!(kind, "artist" | "label") && !find.ids.is_empty() && named)
        {
            return Err(Failure::bad("these fields are not supported together"));
        }
        Ok(find)
    }
}

/// The values of a statement. The first four have fixed places.
#[derive(Default)]
struct Texts(Vec<String>);

impl Texts {
    fn put(&mut self, text: impl Into<String>) -> String {
        self.0.push(text.into());
        format!("${}", self.0.len() + 4)
    }

    /// Whether `column` holds the text, by whole words.
    fn matches(&mut self, column: &str, term: &Term) -> String {
        let (Term::Phrase(text) | Term::Words(text) | Term::Range(text, _)) = term;
        let value = self.put(text);
        if !text.chars().any(char::is_alphanumeric) {
            return format!("(fold({column})='' AND lower({column})=lower({value}))");
        }
        let reader = if matches!(term, Term::Phrase(_)) {
            "phraseto_tsquery"
        } else {
            "plainto_tsquery"
        };
        // The words as `words()` splits a name.
        format!(
            "words({column}) @@ {reader}('pg_catalog.simple'::regconfig,regexp_replace(lower(
             normalize(regexp_replace(normalize({value},NFKD),'[\\u0300-\\u036f]+','','g'),NFKC)
             COLLATE \"pg_c_utf8\"),'[^[:alnum:]]+',' ','g'))"
        )
    }

    fn all(&mut self, column: &str, terms: &[Term]) -> String {
        terms
            .iter()
            .map(|term| self.matches(column, term))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// How much of `column` the text covers, from 0 to 1.
    fn likeness(&mut self, column: &str, terms: &[Term]) -> String {
        let text: Vec<&str> = terms
            .iter()
            .map(|term| match term {
                Term::Phrase(text) | Term::Words(text) | Term::Range(text, _) => text.as_str(),
            })
            .collect();
        let value = self.put(text.join(" "));
        format!(
            "(CASE WHEN fold({column})=fold({value}) THEN 1.0
              ELSE 0.95*least(length(fold({value}))::float8/greatest(length(fold({column})),1),1) END)"
        )
    }
}

/// The credit of `d` as printed.
const CREDIT: &str = "(SELECT string_agg(c.name||coalesce(c.join_phrase,''),'' ORDER BY c.position)
    FROM artist_credit_names c WHERE c.artist_credit_id=d.artist_credit_id)";

fn table(kind: &str) -> &'static str {
    kinds::table(kind).map_or("songs", |(table, _)| table)
}

/// Artists and labels, by their names.
fn by_name(kind: &str, find: &Find, texts: &mut Texts) -> String {
    let item = kinds::item_kind(kind);
    if !find.ids.is_empty() {
        return format!(
            "SELECT i.id,1.0::float8 AS raw FROM items i WHERE i.uuid=ANY($1) AND i.kind='{item}'"
        );
    }
    let mut parts = Vec::new();
    let (terms, wide) = if find.known.is_empty() {
        (&find.title, false)
    } else {
        (&find.known, true)
    };
    let mut part = |column: &str, from: &str, id: &str| {
        let like = texts.likeness(column, terms);
        let holds = texts.all(column, terms);
        parts.push(format!(
            "(SELECT {id} AS id,{like} AS raw FROM {from} AND {holds} LIMIT {CAP})"
        ));
    };
    part("i.title", &format!("items i WHERE i.kind='{item}'"), "i.id");
    if wide {
        part(
            "a.title",
            &format!(
                "titles a JOIN items i ON i.id=a.item_id
                 WHERE a.provider='musicbrainz' AND i.kind='{item}'"
            ),
            "i.id",
        );
        if kind == "artist" {
            // "Last, First" is the same words in another order.
            let like = texts.likeness("i.sort_title", terms);
            let (Term::Phrase(first) | Term::Words(first) | Term::Range(first, _)) = &terms[0];
            let value = texts.put(first);
            parts.push(format!(
                "(SELECT i.id,{like} AS raw FROM items i WHERE i.kind='artist'
                  AND i.sort_title IS NOT NULL AND fold(i.sort_title)=fold({value}) LIMIT {CAP})"
            ));
        }
    }
    let both = if wide && !find.title.is_empty() {
        format!(
            "WHERE EXISTS (SELECT 1 FROM items i WHERE i.id=p.id AND {})",
            texts.all("i.title", &find.title)
        )
    } else {
        String::new()
    };
    format!(
        "SELECT p.id,max(p.raw)::float8 AS raw FROM ({}) p {both} GROUP BY p.id",
        parts.join(" UNION ALL ")
    )
}

/// The credits that name the artists asked for.
fn credits(find: &Find, texts: &mut Texts) -> String {
    let who = if find.artists.is_empty() {
        format!("a.kind='artist' AND {}", texts.all("a.title", &find.artist))
    } else {
        "a.uuid=ANY($2)".into()
    };
    format!(
        "SELECT DISTINCT c.artist_credit_id FROM artist_credit_names c
         WHERE c.artist_id=ANY(ARRAY(SELECT a.id FROM items a WHERE {who}))"
    )
}

/// How recordings, releases and release groups are found.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// Among all that the artists have. The title and the other fields decide
    /// in the same join, so that only what fits is read.
    Artist,
    Title,
    /// Only by the same title, which is quick for the commonest too.
    SameTitle,
}

/// Recordings, releases and release groups. They are found through their
/// artists, or else through their titles.
fn released(kind: &str, find: &Find, way: Way, texts: &mut Texts) -> String {
    let (item, table) = (kinds::item_kind(kind), table(kind));
    let credited = !(find.artists.is_empty() && find.artist.is_empty());
    let with = if credited {
        format!("WITH cr AS MATERIALIZED ({}) ", credits(find, texts))
    } else {
        String::new()
    };
    let mut wanted = Vec::new();
    let candidates = if !find.ids.is_empty() {
        "SELECT x.id FROM items x WHERE x.uuid=ANY($1)".to_owned()
    } else if let Some(barcode) = &find.barcode {
        // The same number can be written with or without its first zeros.
        let bare = barcode.trim_start_matches('0');
        let forms = [0, 12, 13, 14].map(|n| texts.put(format!("{bare:0>n$}")));
        let given = texts.put(barcode);
        format!(
            "SELECT r.item_id AS id FROM releases r WHERE r.barcode IN ({},{given})",
            forms.join(",")
        )
    } else if let Some(isrc) = &find.isrc {
        let isrc = texts.put(isrc);
        format!("SELECT s.item_id AS id FROM songs s WHERE s.isrcs @> ARRAY[{isrc}]")
    } else if way == Way::Artist {
        // Without anything else all are equally good, so some are enough.
        if find.title.is_empty() && find.dates.is_none() && find.types.is_empty() {
            format!(
                "SELECT s.item_id AS id FROM {table} s
                 WHERE s.artist_credit_id IN (SELECT artist_credit_id FROM cr)
                 ORDER BY s.item_id LIMIT {TITLES}"
            )
        } else {
            String::new()
        }
    } else {
        // Without an artist the nearest titles are enough. With one, a limit
        // here could hide the right hit, so the time limit has to end it.
        let cap = if credited {
            String::new()
        } else {
            format!("LIMIT {TITLES}")
        };
        let mut parts = Vec::new();
        if let [Term::Phrase(text) | Term::Words(text)] = find.title.as_slice() {
            let value = texts.put(text);
            parts.push(format!(
                "(SELECT x.id FROM items x WHERE x.kind='{item}' AND fold(x.title)=fold({value}) {cap})"
            ));
        }
        if way == Way::Title {
            let holds = texts.all("x.title", &find.title);
            parts.push(format!(
                "(SELECT x.id FROM items x WHERE x.kind='{item}' AND {holds} {cap})"
            ));
        }
        if parts.is_empty() {
            parts.push("SELECT NULL::int4 AS id WHERE false".into());
        }
        parts.join(" UNION ")
    };
    if !find.title.is_empty() {
        wanted.push(texts.all("i.title", &find.title));
    }
    if credited {
        let named = "d.artist_credit_id IN (SELECT artist_credit_id FROM cr)";
        wanted.push(if find.artist.is_empty() || way == Way::Artist {
            named.to_owned()
        } else {
            format!("({named} OR {})", texts.all(CREDIT, &find.artist))
        });
        if !find.artists.is_empty() && !find.artist.is_empty() {
            wanted.push(texts.all(CREDIT, &find.artist));
        }
    }
    if let Some((from, to)) = &find.dates {
        let (from, to) = (texts.put(from), texts.put(to));
        wanted.push(format!(
            "({from}='*' OR i.date>={from}) AND ({to}='*' OR i.date<={to}) AND i.date<>''"
        ));
    }
    if !find.types.is_empty() {
        let types: Vec<String> = find.types.iter().map(|t| texts.put(t)).collect();
        wanted.push(format!(
            "(SELECT lower(t.name) FROM terms t WHERE t.id=d.type_id) IN ({})",
            types.join(",")
        ));
    }
    let mut parts = Vec::new();
    if !find.title.is_empty() {
        parts.push((0.6, texts.likeness("i.title", &find.title)));
    }
    if !find.artist.is_empty() {
        parts.push((0.4, texts.likeness(CREDIT, &find.artist)));
    }
    let raw = match parts.as_slice() {
        [] => "1.0".to_owned(),
        [(_, only)] => only.clone(),
        many => many
            .iter()
            .map(|(weight, part)| format!("{weight}*{part}"))
            .collect::<Vec<_>>()
            .join("+"),
    };
    let wanted = wanted
        .iter()
        .fold(String::new(), |all, one| all + " AND " + one);
    let from = if candidates.is_empty() {
        format!("{table} d JOIN items i ON i.id=d.item_id AND i.kind='{item}'")
    } else {
        format!(
            "(SELECT DISTINCT id FROM ({candidates}) y) k
             JOIN items i ON i.id=k.id AND i.kind='{item}' JOIN {table} d ON d.item_id=i.id"
        )
    };
    format!("{with}SELECT i.id,({raw})::float8 AS raw FROM {from} WHERE true{wanted}")
}

/// Which of equally good hits comes first: the one that is used more.
fn weight(kind: &str) -> &'static str {
    match kind {
        "artist" => {
            "(SELECT count(*) FROM (SELECT 1 FROM artist_credit_names c
              WHERE c.artist_id=h.id LIMIT 1000) n)"
        }
        "recording" => {
            "(SELECT count(*) FROM (SELECT 1 FROM tracks t WHERE t.song_id=h.id LIMIT 1000) n)"
        }
        _ => "h.raw",
    }
}

type Hit = (Uuid, i32, i64);

/// Where the search server names things otherwise than a lookup.
fn as_hit(kind: &str, doc: &mut Value) {
    let count = |doc: &Value| -> i64 {
        let media = doc["media"].as_array().into_iter().flatten();
        media
            .filter_map(|medium| medium["track-count"].as_i64())
            .sum()
    };
    if kind == "release" {
        doc["track-count"] = count(doc).into();
    }
    if kind == "recording" {
        for release in doc["releases"].as_array_mut().into_iter().flatten() {
            for medium in release["media"].as_array_mut().into_iter().flatten() {
                medium["track"] = medium["tracks"].take();
            }
        }
    }
}

/// The statement of a search: the ID and score of each hit, and how many.
fn ranking(kind: &str, find: &Find, way: Way) -> (String, Texts) {
    let mut texts = Texts::default();
    let found = if matches!(kind, "artist" | "label") {
        by_name(kind, find, &mut texts)
    } else {
        released(kind, find, way, &mut texts)
    };
    let weight = weight(kind);
    let sql = format!(
            "WITH f AS MATERIALIZED ({found}),
             h AS MATERIALIZED (
                 SELECT f.id,f.raw,i.uuid,i.date,count(*) OVER () AS total,max(f.raw) OVER () AS top
                 FROM f JOIN items i ON i.id=f.id
                 WHERE EXISTS (SELECT 1 FROM musicbrainz_records m WHERE m.item_id=i.id)
                 ORDER BY f.raw DESC,i.date='',i.date NULLS LAST,i.uuid LIMIT greatest({RANKED},$3+$4))
             SELECT h.uuid,round(100*h.raw/greatest(h.top,0.0001))::int4,h.total FROM h
             ORDER BY h.raw DESC,{weight} DESC,h.date='',h.date NULLS LAST,h.uuid LIMIT $3 OFFSET $4"
        );
    (sql, texts)
}

impl Mirror {
    async fn ranked(
        &self,
        kind: &str,
        find: &Find,
        way: Way,
        limit: i64,
        offset: i64,
    ) -> sqlx::Result<Vec<Hit>> {
        let (sql, texts) = ranking(kind, find, way);
        // Each search has other words, so the plan is made for these.
        let mut query = sqlx::query_as(AssertSqlSafe(sql))
            .persistent(false)
            .bind(&find.ids)
            .bind(&find.artists)
            .bind(limit)
            .bind(offset);
        for text in &texts.0 {
            query = query.bind(text);
        }
        let patience = if way == Way::SameTitle { NARROW } else { WIDE };
        let mut work = self.pool.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout',$1,true)")
            .bind(patience)
            .execute(&mut *work)
            .await?;
        let hits = query.fetch_all(&mut *work).await?;
        work.commit().await?;
        Ok(hits)
    }

    /// The answer, and whether it was cut short because of its time.
    pub(super) async fn answer_search(
        &self,
        kind: &str,
        text: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Value, bool), Failure> {
        let find = Find::read(kind, text)?;
        let mut cut = false;
        let credited = !(find.artist.is_empty() && find.artists.is_empty());
        let direct = !find.ids.is_empty() || find.barcode.is_some() || find.isrc.is_some();
        let released = !matches!(kind, "artist" | "label") && !direct;
        let mut way = if released && credited {
            Way::Artist
        } else {
            Way::Title
        };
        let mut same = Vec::new();
        if released && !credited && !find.title.is_empty() {
            // The same titles come first. When they fill the page, the many
            // others that hold these words are not read.
            same = self
                .ranked(kind, &find, Way::SameTitle, limit, offset)
                .await?;
        }
        let full = i64::try_from(same.len()).is_ok_and(|found| found >= limit);
        let mut hits = if full {
            way = Way::SameTitle;
            same
        } else {
            match self.ranked(kind, &find, way, limit, offset).await {
                // The same title is quick to find. When there is none, the
                // request fails: "nothing found" would not be true.
                Err(error) if super::out_of_time(&error) && released && !find.title.is_empty() => {
                    way = Way::SameTitle;
                    cut = true;
                    if credited {
                        same = self.ranked(kind, &find, way, limit, offset).await?;
                    }
                    if same.is_empty() {
                        return Err(error.into());
                    }
                    same
                }
                other => other?,
            }
        };
        // The credit can print a name that is not the artist's own.
        if hits.is_empty()
            && way == Way::Artist
            && !find.artist.is_empty()
            && !find.title.is_empty()
        {
            let printed = self
                .ranked(kind, &find, Way::SameTitle, limit, offset)
                .await?;
            if !printed.is_empty() {
                hits = printed;
            }
        }
        let mut total = hits.first().map_or(0, |hit| hit.2);
        if hits.is_empty() && offset > 0 {
            let first = self.ranked(kind, &find, way, 1, 0).await?;
            total = first.first().map_or(0, |hit| hit.2);
        }
        let ids: Vec<Uuid> = hits.iter().map(|hit| hit.0).collect();
        let inc = Inc::of(&[
            "aliases",
            "tags",
            "artist-credits",
            "isrcs",
            "labels",
            "media",
            "release-groups",
            "releases",
        ]);
        // A lookup stops at 25 releases of a recording. A search lists more, as
        // long as there are few recordings.
        let each = if ids.len() > 10 { 25 } else { 100 };
        let mut docs = self.shaped(kind, &ids, &inc, each).await?;
        let list: Vec<Value> = hits
            .iter()
            .filter_map(|(id, score, _)| {
                let mut doc = docs.remove(id)?;
                as_hit(kind, &mut doc);
                super::compact(&mut doc);
                doc["score"] = (*score).into();
                Some(doc)
            })
            .collect();
        let answer = json!({
            "count": total,
            "offset": offset,
            (format!("{kind}s")): list,
        });
        Ok((answer, cut))
    }
}
