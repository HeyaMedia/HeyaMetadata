//! One row for each thing. External IDs lead to it, and every change of it is
//! written to the change feed.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use sqlx::{AssertSqlSafe, PgConnection, Postgres, Transaction};
use uuid::Uuid;

/// The kind of `items` for a kind of the API.
pub(crate) fn kind(name: &str) -> &str {
    match name {
        "tv" | "anime" => "show",
        "anime_season" => "season",
        "anime_episode" => "episode",
        "release_group" => "album",
        "recording" => "song",
        "network" => "company",
        "audiobook" => "book",
        other => other,
    }
}

/// The table with the columns of a kind, when a row of it needs no value.
fn table(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "movie" => "movies",
        "person" => "people",
        "company" => "companies",
        "artist" => "artists",
        "album" => "albums",
        "release" => "releases",
        "song" => "songs",
        "work" => "works",
        "label" => "labels",
        "area" => "areas",
        "place" => "places",
        "event" => "events",
        "instrument" => "instruments",
        _ => return None,
    })
}

/// Kinds that take their public ID from MusicBrainz.
fn music(kind: &str) -> bool {
    matches!(
        kind,
        "artist"
            | "album"
            | "release"
            | "song"
            | "work"
            | "label"
            | "area"
            | "place"
            | "event"
            | "instrument"
            | "series"
    )
}

/// The item with one of these IDs. An ID earlier in the list counts more.
pub(crate) async fn find(
    conn: &mut PgConnection,
    kind: &str,
    ids: &[(&str, &str)],
) -> Result<Option<i32>> {
    let kind = self::kind(kind);
    let (providers, values): (Vec<&str>, Vec<&str>) = ids.iter().copied().unzip();
    // A MusicBrainz record needs no row in `external_ids`.
    let mbid = ids
        .iter()
        .find(|id| id.0 == "musicbrainz")
        .and_then(|id| Uuid::parse_str(id.1).ok())
        .filter(|_| music(kind));
    Ok(sqlx::query_scalar(
        "SELECT id FROM (
           SELECT e.item_id AS id,w.n FROM unnest($2::text[],$3::text[]) WITH ORDINALITY w(p,v,n)
             JOIN external_ids e ON e.kind=$1::item_kind AND e.provider=w.p AND e.value=w.v
           UNION ALL
           SELECT id,0 FROM items WHERE uuid=$4 AND kind=$1::item_kind
         ) f ORDER BY n LIMIT 1",
    )
    .bind(kind)
    .bind(providers)
    .bind(values)
    .bind(mbid)
    .fetch_optional(conn)
    .await?)
}

/// Lock the IDs, in one order for everyone, until the transaction ends.
async fn lock(conn: &mut PgConnection, keys: &[String]) -> Result<()> {
    let mut keys = keys.to_vec();
    keys.sort();
    keys.dedup();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(k,0)) FROM unnest($1::text[]) k")
        .bind(keys)
        .execute(conn)
        .await?;
    Ok(())
}

/// The item of each external ID.
type Holders = HashMap<(String, String), i32>;

async fn holders(
    conn: &mut PgConnection,
    kind: &str,
    providers: &[&str],
    values: &[&str],
    mbids: &[Uuid],
) -> Result<Holders> {
    let rows: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT e.provider,e.value,e.item_id FROM unnest($2::text[],$3::text[]) w(p,v)
           JOIN external_ids e ON e.kind=$1::item_kind AND e.provider=w.p AND e.value=w.v
         UNION ALL
         SELECT 'musicbrainz',uuid::text,id FROM items
           WHERE uuid=ANY($4) AND kind=$1::item_kind",
    )
    .bind(kind)
    .bind(providers)
    .bind(values)
    .bind(mbids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(provider, value, id)| ((provider, value), id))
        .collect())
}

/// The item with one of these IDs, added when there is none. IDs that no item
/// has yet are given to it. A season, an episode or a book also needs its row
/// in the table of its kind, which the caller writes.
pub(crate) async fn find_or_create(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    name: &str,
    ids: &[(&str, &str)],
) -> Result<i32> {
    let found = find_or_create_many(tx, kind, &[(name, ids)]).await?;
    found.first().copied().context("item was not created")
}

/// The same for many things of one kind, in a fixed number of statements. The
/// result has one item for each, and things that share an ID get the same one.
pub(crate) async fn find_or_create_many(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    wanted: &[(&str, &[(&str, &str)])],
) -> Result<Vec<i32>> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let anime = kind == "anime";
    let kind = self::kind(kind);
    let (mut providers, mut values) = (Vec::new(), Vec::new());
    let mut mbids = Vec::new();
    for (provider, value) in wanted.iter().flat_map(|w| w.1) {
        providers.push(*provider);
        values.push(*value);
        if *provider == "musicbrainz"
            && music(kind)
            && let Ok(id) = Uuid::parse_str(value)
        {
            mbids.push(id);
        }
    }
    let mut known = holders(tx, kind, &providers, &values, &mbids).await?;
    // Only new things need the locks. Most cast members are known, and answers
    // that share them would wait for each other.
    let has = |known: &Holders, id: &(&str, &str)| {
        known.contains_key(&(id.0.to_owned(), id.1.to_owned()))
    };
    let keys: Vec<String> = wanted
        .iter()
        .filter(|(_, ids)| !ids.iter().any(|id| has(&known, id)))
        .flat_map(|(_, ids)| {
            ids.iter()
                .map(|(provider, value)| format!("{kind}\u{1f}{provider}\u{1f}{value}"))
        })
        .collect();
    if !keys.is_empty() {
        lock(tx, &keys).await?;
        // Someone else may have added them while this waited.
        known = holders(tx, kind, &providers, &values, &mbids).await?;
    }

    // Each new item is identified by the first wanted thing that needs it.
    let mut result: Vec<Option<i32>> = Vec::with_capacity(wanted.len());
    let mut new = Vec::<usize>::new();
    let mut pending = HashMap::<(&str, &str), usize>::new();
    let mut same = Vec::<(usize, usize)>::new();
    for (i, (_, ids)) in wanted.iter().enumerate() {
        let found = ids
            .iter()
            .find_map(|(p, v)| known.get(&((*p).to_owned(), (*v).to_owned())).copied());
        result.push(found);
        if found.is_some() {
            continue;
        }
        if let Some(&slot) = ids.iter().find_map(|id| pending.get(id)) {
            same.push((i, slot));
            continue;
        }
        for id in *ids {
            pending.insert(*id, new.len());
        }
        new.push(i);
    }
    if !new.is_empty() {
        let names: Vec<&str> = new.iter().map(|&i| wanted[i].0).collect();
        let uuids: Vec<Option<Uuid>> = new
            .iter()
            .map(|&i| {
                wanted[i]
                    .1
                    .iter()
                    .find(|id| id.0 == "musicbrainz" && music(kind))
                    .and_then(|id| Uuid::parse_str(id.1).ok())
            })
            .collect();
        // `RETURNING` follows the order of the rows that are inserted.
        let created: Vec<i32> = sqlx::query_scalar(
            "INSERT INTO items(kind,title,uuid)
             SELECT $1::item_kind,w.name,coalesce(w.uuid,uuidv7())
             FROM unnest($2::text[],$3::uuid[]) WITH ORDINALITY w(name,uuid,n) ORDER BY w.n
             RETURNING id",
        )
        .bind(kind)
        .bind(names)
        .bind(uuids)
        .fetch_all(&mut **tx)
        .await?;
        ensure!(created.len() == new.len(), "items were not created");
        for (&i, &id) in new.iter().zip(&created) {
            result[i] = Some(id);
        }
        for (i, slot) in same {
            result[i] = Some(created[slot]);
        }
        if let Some(table) = table(kind) {
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO {table}(item_id) SELECT unnest($1::int[])"
            )))
            .bind(&created)
            .execute(&mut **tx)
            .await?;
        } else if kind == "show" {
            sqlx::query("INSERT INTO shows(item_id,anime) SELECT unnest($1::int[]),$2")
                .bind(&created)
                .bind(anime)
                .execute(&mut **tx)
                .await?;
        }
    }
    let result: Vec<i32> = result
        .into_iter()
        .map(|id| id.context("item was not created"))
        .collect::<Result<_>>()?;

    let (mut items, mut providers, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for ((_, ids), &item) in wanted.iter().zip(&result) {
        for (provider, value) in *ids {
            let key = ((*provider).to_owned(), (*value).to_owned());
            if !value.is_empty() && !known.contains_key(&key) {
                known.insert(key, item);
                items.push(item);
                providers.push(*provider);
                values.push(*value);
            }
        }
    }
    if !items.is_empty() {
        // An item with a record of its own shows its new ID there.
        let known: Vec<i32> = sqlx::query_scalar(concat!(
            "WITH added AS (
               INSERT INTO external_ids(item_id,kind,provider,value)
               SELECT w.item,$1::item_kind,w.p,w.v
               FROM unnest($2::int[],$3::text[],$4::text[]) w(item,p,v)
               ON CONFLICT DO NOTHING RETURNING item_id
             )
             SELECT DISTINCT a.item_id FROM added a
             WHERE EXISTS (SELECT FROM musicbrainz_records r WHERE r.item_id=a.item_id)
                OR EXISTS (SELECT FROM sources s WHERE s.item_id=a.item_id AND ",
            crate::sources::has_answer!("s"),
            ")"
        ))
        .bind(kind)
        .bind(items)
        .bind(providers)
        .bind(values)
        .fetch_all(&mut **tx)
        .await?;
        if !known.is_empty() {
            changed_many(tx, &known).await?;
        }
    }
    Ok(result)
}

/// The items with these public IDs. An unknown ID is left out.
pub(crate) async fn by_uuid(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, i32>> {
    Ok(
        sqlx::query_as::<_, (Uuid, i32)>("SELECT uuid,id FROM items WHERE uuid=ANY($1)")
            .bind(ids)
            .fetch_all(conn)
            .await?
            .into_iter()
            .collect(),
    )
}

/// Tell media servers that an item changed.
pub(crate) async fn changed(tx: &mut Transaction<'_, Postgres>, item_id: i32) -> Result<()> {
    changed_many(tx, &[item_id]).await
}

pub(crate) async fn changed_many(
    tx: &mut Transaction<'_, Postgres>,
    item_ids: &[i32],
) -> Result<()> {
    sqlx::query(
        "WITH touched AS (UPDATE items SET changed_at=now() WHERE id=ANY($1) RETURNING uuid)
         INSERT INTO pending_change(item_uuid,action) SELECT uuid,'changed' FROM touched",
    )
    .bind(item_ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Rows that are moved as they are, by their table and column.
const PLAIN: &[(&str, &str)] = &[
    ("external_ids", "item_id"),
    ("titles", "item_id"),
    ("viewing_orders", "collection_id"),
    ("viewing_order_items", "item_id"),
    ("sources", "item_id"),
    ("lookups", "item_id"),
    ("lookup_candidates", "item_id"),
    ("credits", "person_id"),
    ("credits", "item_id"),
    ("country_releases", "item_id"),
    ("links", "from_id"),
    ("links", "to_id"),
    ("match_decisions", "item_id"),
    ("match_decisions", "other_id"),
    ("album_decisions", "artist_id"),
    ("album_decisions", "release_id"),
    ("album_decisions", "album_id"),
    ("artist_credit_names", "artist_id"),
    ("artists", "area_id"),
    ("artists", "begin_area_id"),
    ("artists", "end_area_id"),
    ("labels", "area_id"),
    ("places", "area_id"),
    ("release_countries", "area_id"),
    ("releases", "album_id"),
    ("discs", "release_id"),
    ("tracks", "release_id"),
    ("tracks", "song_id"),
    ("release_labels", "release_id"),
    ("release_labels", "label_id"),
    ("release_countries", "release_id"),
];

/// Rows of which only one may exist for an item: the table, the column and the
/// other columns of the key. A row that the target already has is dropped.
const KEYED: &[(&str, &str, &[&str])] = &[
    ("viewing_orders", "collection_id", &["name"]),
    (
        "descriptions",
        "item_id",
        &["provider", "type", "language_id"],
    ),
    ("ratings", "item_id", &["provider", "site"]),
    ("artwork", "item_id", &["provider", "type", "url"]),
    ("item_genres", "item_id", &["genre_id", "provider"]),
    ("videos", "item_id", &["site", "key"]),
    ("websites", "item_id", &["type", "url", "provider"]),
    ("relations", "item_id", &["type", "other_id", "provider"]),
    ("relations", "other_id", &["type", "item_id", "provider"]),
    ("lyrics", "item_id", &["provider", "key"]),
    (
        "credits",
        "item_id",
        &["person_id", "job_id", "provider", "character"],
    ),
    (
        "credits",
        "person_id",
        &["item_id", "job_id", "provider", "character"],
    ),
    (
        "item_companies",
        "item_id",
        &["company_id", "role", "provider"],
    ),
    (
        "item_companies",
        "company_id",
        &["item_id", "role", "provider"],
    ),
    (
        "watch_offers",
        "item_id",
        &["country_id", "type", "company_id"],
    ),
    (
        "watch_offers",
        "company_id",
        &["country_id", "type", "item_id"],
    ),
    (
        "episode_numbers",
        "episode_id",
        &["provider", "ordering", "season", "number"],
    ),
    ("work_attributes", "work_id", &["position"]),
];

/// Tables with the columns of one kind.
const KINDS: &[&str] = &[
    "movies",
    "shows",
    "seasons",
    "episodes",
    "people",
    "companies",
    "books",
    "areas",
    "artists",
    "labels",
    "places",
    "events",
    "instruments",
    "works",
    "albums",
    "releases",
    "songs",
    "musicbrainz_records",
];

async fn update(conn: &mut PgConnection, sql: String, from: i32, into: i32) -> Result<()> {
    sqlx::query(AssertSqlSafe(sql))
        .bind(from)
        .bind(into)
        .execute(conn)
        .await?;
    Ok(())
}

/// Every table and column by which [`merge`] moves rows.
pub(crate) fn columns() -> impl Iterator<Item = (&'static str, &'static str)> {
    let keyed = KEYED.iter().map(|k| (k.0, k.1));
    let kinds = KINDS.iter().map(|&name| (name, "item_id"));
    keyed.chain(PLAIN.iter().copied()).chain(kinds)
}

/// The rows that [`merge`] of an artist destroys or moves, as they are before:
/// both items, and by table the rows that name `from` and those that name
/// `into`. Columns that hold an area cannot name an artist.
pub(crate) async fn rows_of(
    tx: &mut Transaction<'_, Postgres>,
    from: i32,
    into: i32,
) -> Result<serde_json::Value> {
    let mut tables = std::collections::BTreeMap::<&str, Vec<&str>>::new();
    for (table, column) in columns().filter(|(_, column)| !column.ends_with("area_id")) {
        let columns = tables.entry(table).or_default();
        if !columns.contains(&column) {
            columns.push(column);
        }
    }
    let mut found = serde_json::Map::new();
    for (table, columns) in tables {
        let of = columns
            .iter()
            .map(|column| format!("t.{column}=$1"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!("SELECT coalesce(jsonb_agg(to_jsonb(t)),'[]') FROM {table} t WHERE {of}");
        let mut rows = Vec::new();
        for id in [from, into] {
            let row: serde_json::Value = sqlx::query_scalar(AssertSqlSafe(sql.clone()))
                .bind(id)
                .fetch_one(&mut **tx)
                .await?;
            rows.push(row);
        }
        if rows[0].as_array().is_some_and(|moved| !moved.is_empty()) {
            found.insert(
                table.to_owned(),
                serde_json::json!({"columns":columns,"moved":rows[0],"kept":rows[1]}),
            );
        }
    }
    let mut pair = serde_json::Map::new();
    for (name, id) in [("from", from), ("into", into)] {
        let item: serde_json::Value =
            sqlx::query_scalar("SELECT to_jsonb(t) FROM items t WHERE id=$1")
                .bind(id)
                .fetch_one(&mut **tx)
                .await?;
        pair.insert(name.to_owned(), item);
    }
    pair.insert("tables".to_owned(), found.into());
    Ok(pair.into())
}

/// Two items are one thing: move every row of `from` to `into`, record it and
/// delete `from`. Seasons and episodes with the same number become one too.
pub(crate) async fn merge(tx: &mut Transaction<'_, Postgres>, from: i32, into: i32) -> Result<()> {
    if from == into {
        return Ok(());
    }
    let uuids: Vec<(i32, Uuid, String)> =
        sqlx::query_as("SELECT id,uuid,kind::text FROM items WHERE id IN ($1,$2) FOR UPDATE")
            .bind(from)
            .bind(into)
            .fetch_all(&mut **tx)
            .await?;
    let of = |id: i32| uuids.iter().find(|u| u.0 == id).context("unknown item");
    let (old, new) = (of(from)?, of(into)?);
    ensure!(old.2 == new.2, "items of different kinds are not one thing");

    // Only one episode can hold a place. So `from` lets go of it, by a number
    // that no season has, before `into` takes it if it has none of its own.
    for sql in [
        "UPDATE episodes SET number=-1-number
         WHERE item_id=$1 AND NOT EXISTS (SELECT FROM episodes WHERE item_id=$2)",
        "INSERT INTO episodes SELECT r.* FROM episodes o,
             jsonb_populate_record(NULL::episodes, to_jsonb(o)
                 ||jsonb_build_object('item_id',$2::int,'number',-1-o.number)) r
         WHERE o.item_id=$1 AND o.number<0 ON CONFLICT DO NOTHING",
    ] {
        update(tx, sql.to_owned(), from, into).await?;
    }
    for name in KINDS {
        update(
            tx,
            format!(
                "INSERT INTO {name} SELECT r.* FROM {name} o,
                   jsonb_populate_record(NULL::{name},
                       to_jsonb(o)||jsonb_build_object('item_id',$2::int)) r
                 WHERE o.item_id=$1 ON CONFLICT DO NOTHING"
            ),
            from,
            into,
        )
        .await?;
    }
    // Seasons of a show and episodes of a season that the target has too.
    let twins: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT a.item_id,b.item_id FROM seasons a
           JOIN seasons b ON b.show_id=$2 AND b.number=a.number WHERE a.show_id=$1
         UNION ALL
         SELECT a.item_id,b.item_id FROM episodes a
           JOIN episodes b ON b.season_id=$2 AND b.number=a.number WHERE a.season_id=$1",
    )
    .bind(from)
    .bind(into)
    .fetch_all(&mut **tx)
    .await?;
    for (child, twin) in twins {
        Box::pin(merge(tx, child, twin)).await?;
    }
    for (name, column) in [("seasons", "show_id"), ("episodes", "season_id")] {
        update(
            tx,
            format!("UPDATE {name} SET {column}=$2 WHERE {column}=$1"),
            from,
            into,
        )
        .await?;
    }
    // A relation or decision between the two would join an item to itself.
    for (name, other) in [("relations", "other_id"), ("match_decisions", "other_id")] {
        update(
            tx,
            format!("DELETE FROM {name} WHERE (item_id,{other}) IN (($1,$2),($2,$1))"),
            from,
            into,
        )
        .await?;
    }
    for &(name, column, key) in KEYED {
        let same = key
            .iter()
            .map(|k| format!("a.{k} IS NOT DISTINCT FROM b.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        update(
            tx,
            format!(
                "DELETE FROM {name} a USING {name} b
                 WHERE a.{column}=$1 AND b.{column}=$2 AND {same}"
            ),
            from,
            into,
        )
        .await?;
        update(
            tx,
            format!("UPDATE {name} SET {column}=$2 WHERE {column}=$1"),
            from,
            into,
        )
        .await?;
    }
    for &(name, column) in PLAIN {
        if KEYED.iter().any(|k| k.0 == name && k.1 == column) {
            continue;
        }
        update(
            tx,
            format!("UPDATE {name} SET {column}=$2 WHERE {column}=$1"),
            from,
            into,
        )
        .await?;
    }
    sqlx::query("DELETE FROM items WHERE id=$1")
        .bind(from)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO item_merges(old_uuid,new_uuid) VALUES($1,$2)
         ON CONFLICT (old_uuid) DO UPDATE SET new_uuid=excluded.new_uuid,merged_at=now()",
    )
    .bind(old.1)
    .bind(new.1)
    .execute(&mut **tx)
    .await?;
    sqlx::query("INSERT INTO pending_change(item_uuid,action,merged_into) VALUES($1,'merged',$2)")
        .bind(old.1)
        .bind(new.1)
        .execute(&mut **tx)
        .await?;
    changed(tx, into).await
}
