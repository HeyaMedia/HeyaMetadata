//! Genres, in two separate scopes: films, shows and anime, and music, whose
//! genres are far more numerous and fine-grained. A genre's page shows every
//! title in it, in sections that the bar under the masthead jumps between.
use super::*;
use crate::{
    archive::{self, ClickHouse},
    catalog::{search, served},
};

#[derive(Clone, Copy, PartialEq)]
pub(in crate::http) enum Scope {
    Screen,
    Music,
}

impl Scope {
    pub(in crate::http) fn kinds(self) -> Vec<&'static str> {
        self.sections().iter().map(|s| s.2).collect()
    }
    /// Each section's anchor, heading and the kind it lists.
    pub(in crate::http) fn sections(self) -> &'static [(&'static str, &'static str, &'static str)] {
        match self {
            Self::Screen => &[
                ("movies", "Movies", "movie"),
                ("tv", "TV Shows", "tv"),
                ("anime", "Anime", "anime"),
                ("collections", "Collections", "collection"),
            ],
            Self::Music => &[
                ("artists", "Artists", "artist"),
                ("albums", "Albums", "release_group"),
            ],
        }
    }
    pub(super) fn base(self) -> &'static str {
        match self {
            Self::Screen => "/genres",
            Self::Music => "/music/genres",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Music => "music",
        }
    }
    /// The breadcrumbs up to the genres page.
    fn crumbs(self) -> String {
        let mut out = format!(
            r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{}Catalogue</a>{}"#,
            icon("catalog"),
            icon("right")
        );
        if self == Self::Music {
            write!(
                out,
                r#"<a href="/catalog?group=music">{}Music</a>{}"#,
                icon("music"),
                icon("right")
            )
            .unwrap();
        }
        out
    }
}

#[derive(sqlx::FromRow)]
struct Genre {
    name: String,
    titles: i64,
    art: sqlx::types::Json<Vec<Vec<Image>>>,
}

#[derive(Deserialize)]
pub(in crate::http) struct PublishedGenre {
    pub name: String,
    pub titles: i64,
    covers: Vec<(Uuid, String)>,
}

/// Count distinct titles in the preferred edition. Only keep keys for
/// the three most rated covers, even for genres with many titles.
pub(in crate::http) async fn published(
    db: &ClickHouse,
    kinds: &[&str],
    page: Option<(i64, i64)>,
) -> anyhow::Result<Vec<PublishedGenre>> {
    if served::ON {
        return counted(served::pool()?, kinds, page).await;
    }
    let order = match page {
        Some((limit, offset)) => format!("key LIMIT {limit} OFFSET {offset}"),
        None => "titles DESC,key".into(),
    };
    let sql = format!(
        "WITH chosen AS (
            SELECT entity_id,language,genres,votes,has_cover
            FROM heya_catalog WHERE deleted=0 AND notEmpty(genres) AND has(splitByChar(',',{{kinds:String}}),kind)
            ORDER BY entity_id,language!='en-US',language!='und',language LIMIT 1 BY entity_id
         ), tagged AS (
            SELECT entity_id,language,g,lowerUTF8(g) AS key,votes,has_cover,
                count() OVER (PARTITION BY g) AS frequency
            FROM chosen ARRAY JOIN genres AS g WHERE notEmpty(trimBoth(g))
         )
         SELECT argMin(g,(-toInt64(frequency),g)) AS name,uniqExact(entity_id) AS titles,
            arrayMap(x->(x.2,x.3),groupArraySortedIf(3)((-toInt64(votes),entity_id,language),has_cover)) AS covers
         FROM tagged GROUP BY key ORDER BY {order}
         SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONEachRow"
    );
    let response = db
        .query(&sql, &[("kinds", &kinds.join(","))], vec![])
        .await?;
    response
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// The same from the rows, in one grouped statement.
async fn counted(
    pool: &PgPool,
    kinds: &[&str],
    page: Option<(i64, i64)>,
) -> anyhow::Result<Vec<PublishedGenre>> {
    let order = match page {
        Some(_) => "key",
        None => "titles DESC,key",
    };
    let (limit, offset) = page.map_or((None, 0), |(limit, offset)| (Some(limit), offset));
    let rows: Vec<(String, i64, Vec<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce((SELECT g.name FROM genre_name n JOIN genre g ON g.id=n.genre
                    WHERE lower(n.name)=counted.key LIMIT 1),key) AS name,titles,covers FROM (
            SELECT g AS key,count(*) AS titles,
                coalesce((array_agg(p.entity_id ORDER BY p.votes DESC,p.entity_id)
                    FILTER (WHERE p.has_cover))[1:3],'{{}}') AS covers
            FROM projection p CROSS JOIN LATERAL unnest(p.genre_keys) g
            WHERE p.main AND p.visible AND p.kind=ANY($1)
            GROUP BY g
         ) counted ORDER BY {order} LIMIT $2 OFFSET $3"
    )))
    .bind(kinds)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, titles, covers)| PublishedGenre {
            name,
            titles,
            covers: covers.into_iter().map(|id| (id, String::new())).collect(),
        })
        .collect())
}

async fn published_cards(scope: Scope) -> anyhow::Result<Vec<Genre>> {
    let db = ClickHouse::connect()?;
    let rows = published(&db, &scope.kinds(), None).await?;
    let ids = rows
        .iter()
        .take(CARDS)
        .flat_map(|g| g.covers.iter().cloned())
        .collect::<Vec<_>>();
    let art = data::artwork(&db, &ids).await?;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| Genre {
            name: row.name,
            titles: row.titles,
            art: sqlx::types::Json(if index < CARDS {
                row.covers
                    .into_iter()
                    .filter_map(|(id, _)| art.get(&id).cloned())
                    .collect()
            } else {
                Vec::new()
            }),
        })
        .collect())
}

/// The most used genres get a card. The long tail follows as plain links.
const CARDS: usize = 60;

/// A fan of up to three covers.
fn fan(art: &[Vec<Image>]) -> String {
    art.iter()
        .filter_map(|images| cover(images))
        .take(3)
        .map(|url| format!(r#"<img src="{}" alt="" loading="lazy">"#, esc(&url)))
        .collect()
}

pub(super) async fn screen(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    index(&pool, Scope::Screen).await
}

pub(super) async fn music(State(pool): State<PgPool>) -> Result<Html<String>, ApiError> {
    index(&pool, Scope::Music).await
}

pub(super) async fn screen_genre(
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Html<String>, ApiError> {
    page(&pool, Scope::Screen, &name).await
}

pub(super) async fn music_genre(
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Html<String>, ApiError> {
    page(&pool, Scope::Music, &name).await
}

async fn index(pool: &PgPool, scope: Scope) -> Result<Html<String>, ApiError> {
    let genres: Vec<Genre> = if archive::catalog_enabled() {
        published_cards(scope)
            .await
            .map_err(ApiError::unavailable)?
    } else {
        sqlx::query_as(include_str!("genres.sql"))
            .bind(scope.kinds())
            .fetch_all(pool)
            .await
            .map_err(ApiError::unavailable)?
    };
    let title = if scope == Scope::Music {
        "Music genres"
    } else {
        "Genres"
    };
    let mut out = scope.crumbs();
    write!(
        out,
        r#"<span aria-current="page">Genres</span></nav><div class="title-row"><h1>{title}</h1><span class="total">{}</span></div>"#,
        genres.len()
    )
    .unwrap();
    if genres.is_empty() {
        write!(
            out,
            r#"<div class="empty">{}<h2>No genres yet</h2><a href="/catalog">Browse the catalogue</a></div>"#,
            icon("tag")
        )
        .unwrap();
    }
    write!(
        out,
        r#"<ul class="genre-grid" data-scope="{}">"#,
        scope.name()
    )
    .unwrap();
    for genre in genres.iter().take(CARDS) {
        write!(
            out,
            r#"<li><a class="genre-card" href="{}"><span class="fan" aria-hidden="true">{}</span><b>{}</b><small>{}</small></a></li>"#,
            genre_href(scope, &genre.name),
            fan(&genre.art),
            esc(&genre.name),
            plural(genre.titles, "title")
        )
        .unwrap();
    }
    out.push_str("</ul>");
    if genres.len() > CARDS {
        write!(
            out,
            r#"<section class="genre-more"><h2>More genres <small>{}</small></h2><div class="chips">"#,
            genres.len() - CARDS
        )
        .unwrap();
        for genre in &genres[CARDS..] {
            write!(
                out,
                r#"{}<small class="count">{}</small>"#,
                genre_link(scope, &genre.name),
                genre.titles
            )
            .unwrap();
        }
        out.push_str("</div></section>");
    }
    let card = ui::Card::plain(
        scope.base(),
        title,
        if scope == Scope::Music {
            "Browse music by genre, from MusicBrainz tags and every saved release."
        } else {
            "Browse films, TV and anime by genre, with every type of title in one place."
        },
    );
    Ok(ui::page_with_card(
        title,
        "catalog",
        "",
        "",
        Some(&card),
        out,
    ))
}

pub(super) async fn screen_tiles(
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Query(slice): Query<Slice>,
) -> Result<Html<String>, ApiError> {
    tiles(&pool, Scope::Screen, &name, &slice).await
}

pub(super) async fn music_tiles(
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Query(slice): Query<Slice>,
) -> Result<Html<String>, ApiError> {
    tiles(&pool, Scope::Music, &name, &slice).await
}

fn key(name: &str) -> Result<String, ApiError> {
    let name = name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(invalid());
    }
    Ok(name.to_lowercase())
}

/// One section's titles in a genre, the most rated first.
async fn titles(
    pool: &PgPool,
    key: &str,
    kind: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<data::Tile>, ApiError> {
    if archive::catalog_enabled() {
        return data::published_tiles(search::Query {
            kinds: &[kind],
            genre: key,
            sort: "votes",
            limit,
            offset,
            ..Default::default()
        })
        .await
        .map_err(ApiError::unavailable);
    }
    sqlx::query_as(include_str!("genre.sql"))
        .bind(key)
        .bind(vec![kind])
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)
}

impl Scope {
    /// Music tiles keep their square shape in either section.
    fn shelf(self, anchor: &str) -> &str {
        if self == Self::Music { "music" } else { anchor }
    }
}

async fn tiles(
    pool: &PgPool,
    scope: Scope,
    name: &str,
    slice: &Slice,
) -> Result<Html<String>, ApiError> {
    slice.check()?;
    let key = key(name)?;
    let (anchor, _, kind) = scope
        .sections()
        .iter()
        .find(|s| s.0 == slice.section)
        .ok_or_else(invalid)?;
    let rows = titles(pool, &key, kind, slice.limit, slice.offset).await?;
    Ok(fragment(&rows, scope.shelf(anchor)))
}

/// A tilted wall of the genre's covers, taking turns between its sections.
fn wall(scope: Scope, sections: &[(&str, &str, i64, Vec<data::Tile>)]) -> String {
    let mut covers = Vec::new();
    for round in 0..FIRST as usize {
        for (.., rows) in sections {
            if let Some(url) = rows.get(round).and_then(|r| cover(&r.art)) {
                covers.push(url);
            }
        }
        if covers.len() >= 24 {
            break;
        }
    }
    if covers.is_empty() {
        return String::new();
    }
    let shape = if scope == Scope::Music {
        "square"
    } else {
        "portrait"
    };
    let mut out = String::from(r#"<div class="poster-wall" aria-hidden="true">"#);
    for i in 0..24 {
        write!(
            out,
            r#"<span class="art {shape}"><img src="{}" alt=""{}></span>"#,
            esc(&covers[i % covers.len()]),
            if i < 12 { "" } else { r#" loading="lazy""# }
        )
        .unwrap();
    }
    out + "</div>"
}

async fn page(pool: &PgPool, scope: Scope, name: &str) -> Result<Html<String>, ApiError> {
    let key = key(name)?;
    let mut sections = Vec::new();
    for (anchor, title, kind) in scope.sections() {
        let rows = titles(pool, &key, kind, FIRST, 0).await?;
        if let Some(total) = rows.first().map(|r| r.total) {
            sections.push((*anchor, *title, total, rows));
        }
    }
    if sections.is_empty() {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    }
    // Name the genre the way the titles themselves spell it.
    let name = sections
        .iter()
        .flat_map(|s| &s.3)
        .filter_map(|r| r.genres.as_deref())
        .flatten()
        .find(|g| g.to_lowercase() == key)
        .map_or(name.trim(), String::as_str)
        .to_owned();
    let total: i64 = sections.iter().map(|s| s.2).sum();
    let what = if scope == Scope::Music {
        "Music genre"
    } else {
        "Genre"
    };
    let mut card = ui::Card {
        path: genre_path(scope, &name),
        title: name.clone(),
        description: format!(
            "{what} · {}",
            sections
                .iter()
                .map(|(_, title, n, _)| format!("{title} {n}"))
                .collect::<Vec<_>>()
                .join(" · ")
        ),
        image: sections
            .iter()
            .flat_map(|s| &s.3)
            .find_map(|r| cover(&r.art)),
        kind: "website",
        ..Default::default()
    };
    let mut out = scope.crumbs();
    write!(
        out,
        r#"<a href="{}">{}Genres</a>{}<span aria-current="page">{}</span></nav>"#,
        scope.base(),
        icon("tag"),
        icon("right"),
        esc(&name)
    )
    .unwrap();
    // The hero: the genre over a wall of its covers, with a count per section.
    let mut stats = String::new();
    for (anchor, title, n, _) in &sections {
        write!(
            stats,
            r##"<a href="#genre-{anchor}"><b>{n}</b>{title}</a>"##
        )
        .unwrap();
    }
    write!(
        out,
        r#"<section class="home-hero genre-hero" data-scope="{}">{}<div class="home-copy"><p class="eyebrow">{what}</p><h1{}>{}</h1><p class="genre-total">{}</p><div class="genre-actions"><nav class="genre-stats" aria-label="Sections">{stats}</nav>{}</div></div></section>"#,
        scope.name(),
        wall(scope, &sections),
        // Long names take a smaller size so every genre's hero is the same height.
        if name.chars().count() > 12 {
            r#" class="long""#
        } else {
            ""
        },
        esc(&name),
        plural(total, "title"),
        outlets::share(&card)
    )
    .unwrap();
    // Each section is a shortcut in the bar under the masthead, and fills in
    // as the viewer scrolls through it.
    let mut shortcuts =
        String::from(r#"<nav class="dock-jump" aria-label="Sections"><div class="tabs">"#);
    for (anchor, title, n, rows) in &sections {
        write!(
            shortcuts,
            r##"<a href="#genre-{anchor}">{title} <small>{n}</small></a>"##
        )
        .unwrap();
        let more = format!("{}/tiles?section={anchor}", genre_path(scope, &name));
        write!(
            out,
            r#"<section class="company-group" id="genre-{anchor}"><div class="title-row"><h2>{title} <small>{n}</small></h2></div>{}</section>"#,
            shelf(scope.shelf(anchor), rows, *n, Some(&more))
        )
        .unwrap();
    }
    shortcuts.push_str("</div></nav>");
    let bar = record::dock(&name, None, "", "", &shortcuts);
    let items: Vec<_> = sections
        .iter()
        .flat_map(|s| &s.3)
        .take(50)
        .map(|t| (t.title.clone(), t.href()))
        .collect();
    card.data = Some(super::schema::list(&name, &card.path, &items));
    Ok(ui::page_with_card(
        &name,
        "catalog",
        "",
        &bar,
        Some(&card),
        out,
    ))
}
