use crate::catalog::model::{Detail, Image, Rating};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

const INDEX: &str = concat!(
    include_str!("saved.sql"),
    include_str!("tree.sql"),
    include_str!("index.sql")
);
const FAMILY: &str = concat!(
    include_str!("scope.sql"),
    include_str!("tree.sql"),
    include_str!("family.sql")
);

#[derive(sqlx::FromRow)]
pub struct Tile {
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    pub year: Option<String>,
    pub sort_date: Option<String>,
    pub detail: Option<Json<Detail>>,
    pub overview: Option<String>,
    pub genres: Option<Json<Vec<String>>>,
    pub ratings: Option<Json<Vec<Rating>>>,
    pub art: Json<Vec<Image>>,
    pub providers: i64,
    pub total: i64,
}

pub async fn tiles(pool: &PgPool, f: &super::Filters) -> sqlx::Result<Vec<Tile>> {
    let aliases: Vec<Uuid> = if !f.q.trim().is_empty() {
        crate::catalog::anime::titles::find(pool, &f.q)
            .await?
            .into_iter()
            .flat_map(|t| t.series)
            .collect()
    } else {
        Vec::new()
    };
    sqlx::query_as(INDEX)
        .bind(f.q.trim().to_lowercase())
        .bind(&f.group)
        .bind(&f.provider)
        .bind(&f.sort)
        .bind(f.limit())
        .bind(f.offset)
        .bind(aliases)
        .bind(crate::catalog::lookup::name_key(&f.q))
        .bind(f.genre.to_lowercase())
        .fetch_all(pool)
        .await
}

#[derive(sqlx::FromRow)]
pub struct Node {
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    pub date: Option<String>,
    pub detail: Option<Json<Detail>>,
    pub depth: i32,
    pub path: Vec<Uuid>,
    pub art: Option<Json<Image>>,
    pub musicbrainz: Option<String>,
}

impl Node {
    pub fn cover(&self) -> Option<String> {
        self.art.as_deref().and_then(super::thumbnail).or_else(|| {
            super::sections::archive(&self.kind, "musicbrainz", self.musicbrainz.as_deref()?)
        })
    }
}

pub async fn family(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Node>> {
    sqlx::query_as(FAMILY).bind(id).fetch_all(pool).await
}
