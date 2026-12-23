//! The small tables that MusicBrainz values point to: terms, genres and link
//! types. They are read once, and a new value is added when it first appears.
//! A failed transaction ends the command, so the memory never runs ahead.
use anyhow::{Context, Result};
use sqlx::PgConnection;
use std::collections::HashMap;
use uuid::Uuid;

/// Families of `terms` that MusicBrainz fills.
pub(super) mod family {
    pub const TYPE: &str = "type";
    pub const GENDER: &str = "gender";
    pub const STATUS: &str = "release status";
    pub const PACKAGING: &str = "packaging";
    pub const PRIMARY: &str = "album type";
    pub const SECONDARY: &str = "other album type";
    pub const FORMAT: &str = "format";
    pub const COUNTRY: &str = "country";
    pub const LANGUAGE: &str = "iso language";
    pub const SCRIPT: &str = "script";
    pub const QUALITY: &str = "quality";
    pub const LOCALE: &str = "language";
    pub const ALIAS_TYPE: &str = "alias type";
    pub const ATTRIBUTE: &str = "attribute";
    pub const WORK_ATTRIBUTE: &str = "work attribute";
    pub const ALL: [&str; 15] = [
        TYPE,
        GENDER,
        STATUS,
        PACKAGING,
        PRIMARY,
        SECONDARY,
        FORMAT,
        COUNTRY,
        LANGUAGE,
        SCRIPT,
        QUALITY,
        LOCALE,
        ALIAS_TYPE,
        ATTRIBUTE,
        WORK_ATTRIBUTE,
    ];
}

type TypeKey = (String, String, Option<Uuid>, String);

#[derive(Default)]
pub(super) struct Known {
    terms: HashMap<(&'static str, String), i16>,
    genres: HashMap<(&'static str, String, String), i32>,
    link_types: HashMap<TypeKey, i16>,
}

impl Known {
    pub(super) async fn load(conn: &mut PgConnection) -> Result<Self> {
        let mut known = Self::default();
        let terms: Vec<(i16, String, String)> =
            sqlx::query_as("SELECT id,family,code FROM terms WHERE family=ANY($1)")
                .bind(&family::ALL[..])
                .fetch_all(&mut *conn)
                .await?;
        for (id, name, code) in terms {
            if let Some(&family) = family::ALL.iter().find(|f| **f == name) {
                known.terms.insert((family, code), id);
            }
        }
        let genres: Vec<(i32, String, String, Option<String>)> =
            sqlx::query_as("SELECT id,type,name,note FROM genres WHERE type IN ('genre','tag')")
                .fetch_all(&mut *conn)
                .await?;
        for (id, kind, name, note) in genres {
            let kind = if kind == "genre" { "genre" } else { "tag" };
            known
                .genres
                .insert((kind, name, note.unwrap_or_default()), id);
        }
        let types: Vec<(i16, String, String, Option<Uuid>, String)> = sqlx::query_as(
            "SELECT id,from_kind::text,to_kind::text,musicbrainz_id,name FROM link_types",
        )
        .fetch_all(&mut *conn)
        .await?;
        for (id, from, to, mbid, name) in types {
            known.link_types.insert((from, to, mbid, name), id);
        }
        Ok(known)
    }

    /// The number of a repeated value. Nothing for an empty one. A value with a
    /// MusicBrainz ID has it as its code.
    pub(super) async fn term(
        &mut self,
        conn: &mut PgConnection,
        family: &'static str,
        name: &str,
        mbid: &str,
    ) -> Result<Option<i16>> {
        let mbid = match mbid {
            "" => None,
            id => Some(Uuid::parse_str(id).with_context(|| format!("not a UUID: {id}"))?),
        };
        if name.is_empty() && mbid.is_none() {
            return Ok(None);
        }
        let name = name.replace('\0', "");
        let code = match mbid {
            Some(id) => id.to_string(),
            None if family == family::LOCALE => name.replace('_', "-"),
            None => name.clone(),
        };
        let key = (family, code);
        if let Some(&id) = self.terms.get(&key) {
            return Ok(Some(id));
        }
        let id: i16 = sqlx::query_scalar(
            // A term that needs nothing is only read: an upsert would write it again.
            "WITH held AS (
                 SELECT id FROM terms WHERE family=$1 AND code=$2
                   AND (musicbrainz_id IS NOT NULL OR $4::uuid IS NULL)
             ), made AS (
                 INSERT INTO terms(family,code,name,musicbrainz_id)
                 SELECT $1,$2,$3,$4 WHERE NOT EXISTS (SELECT FROM held)
                 ON CONFLICT (family,code) DO UPDATE
                     SET musicbrainz_id=coalesce(terms.musicbrainz_id,excluded.musicbrainz_id)
                 RETURNING id
             )
             SELECT id FROM held UNION ALL SELECT id FROM made",
        )
        .bind(family)
        .bind(&key.1)
        .bind(&name)
        .bind(mbid)
        .fetch_one(conn)
        .await?;
        self.terms.insert(key, id);
        Ok(Some(id))
    }

    /// A genre has a MusicBrainz ID, a tag has none.
    pub(super) async fn genre(
        &mut self,
        conn: &mut PgConnection,
        kind: &'static str,
        name: &str,
        note: &str,
        mbid: Option<Uuid>,
    ) -> Result<i32> {
        let key = (kind, name.replace('\0', ""), note.replace('\0', ""));
        if let Some(&id) = self.genres.get(&key) {
            return Ok(id);
        }
        let id: i32 = sqlx::query_scalar(
            "WITH held AS (
                 SELECT id FROM genres WHERE type=$1 AND name=$2
                   AND note IS NOT DISTINCT FROM nullif($3,'')
                   AND (musicbrainz_id IS NOT NULL OR $4::uuid IS NULL)
             ), made AS (
                 INSERT INTO genres(type,name,note,musicbrainz_id)
                 SELECT $1,$2,nullif($3,''),$4 WHERE NOT EXISTS (SELECT FROM held)
                 ON CONFLICT (type,name,note) DO UPDATE
                     SET musicbrainz_id=coalesce(genres.musicbrainz_id,excluded.musicbrainz_id)
                 RETURNING id
             )
             SELECT id FROM held UNION ALL SELECT id FROM made",
        )
        .bind(kind)
        .bind(&key.1)
        .bind(&key.2)
        .bind(mbid)
        .fetch_one(conn)
        .await?;
        self.genres.insert(key, id);
        Ok(id)
    }

    pub(super) async fn link_type(
        &mut self,
        conn: &mut PgConnection,
        from: &str,
        to: &str,
        mbid: Option<Uuid>,
        name: &str,
    ) -> Result<i16> {
        let key = (from.to_owned(), to.to_owned(), mbid, name.to_owned());
        if let Some(&id) = self.link_types.get(&key) {
            return Ok(id);
        }
        let id: i16 = sqlx::query_scalar(
            "INSERT INTO link_types(from_kind,to_kind,musicbrainz_id,name)
             VALUES($1::item_kind,$2::item_kind,$3,$4) RETURNING id",
        )
        .bind(from)
        .bind(to)
        .bind(mbid)
        .bind(name)
        .fetch_one(conn)
        .await?;
        self.link_types.insert(key, id);
        Ok(id)
    }
}
