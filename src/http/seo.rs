//! Crawl rules and sitemaps for the public catalogue. The sitemaps list only
//! saved records and the browse pages that have saved titles. Unsaved previews
//! stay reachable but unlisted, since they are thin until someone loads them.
use super::{
    ApiError,
    browse::{companies, genres},
    ui::{self, esc},
};
use crate::archive::{self, ClickHouse};
use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use sqlx::PgPool;
use std::fmt::Write;
use uuid::Uuid;

/// `/sitemap.xml` is an index of the files under `/sitemaps/`. A record file
/// is `{name}.xml`, or `{name}-{hex}.xml` for the records whose ID starts with
/// that prefix once one file would hold too many. Browse pages are in
/// `browse.xml`, or `browse-{n}.xml` counted from 1 past the protocol's limit.
pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/robots.txt", get(robots))
        .route("/sitemap.xml", get(index))
        .route("/sitemaps/{file}", get(file))
}

/// Machine endpoints and actions stay out of the crawl. Images stay in, so
/// search engines can show posters. Cloudflare adds its AI rules in front.
const DISALLOW: [&str; 10] = [
    "/catalog/tiles",
    "/catalog/suggest",
    "/catalog/*/graph.json",
    "/catalog/*/queue",
    "/catalog/*/youtube/",
    "/catalog/*/preview/",
    "/catalog/*/lookup/",
    "/catalog/*/grouping",
    "/*?*tab=json",
    "/catalog?*q=",
];

/// Each record file and the kinds of saved record it lists.
const FILES: [(&str, &[&str]); 5] = [
    ("movies", &["movie", "collection"]),
    ("shows", &["tv", "anime"]),
    (
        "seasons",
        &["season", "episode", "anime_season", "anime_episode"],
    ),
    ("people", &["person"]),
    (
        "music",
        &["artist", "release_group", "release", "recording", "work"],
    ),
];

/// The sitemap protocol allows 50,000 URLs in one file.
const MAX_URLS: usize = 50_000;

/// Record IDs are random, so each ID prefix holds an even share of a kind's
/// records. A kind splits into more prefixes once a share would pass this,
/// which keeps every file well under the limit. Any file can then be read on
/// its own as one range of the ID index, with no offset to skip.
const SHARE: i64 = 40_000;

const XML: &str = "application/xml; charset=utf-8";

async fn robots() -> Response {
    reply("text/plain; charset=utf-8", rules())
}

fn rules() -> String {
    let mut out = String::from("User-agent: *\n");
    for path in DISALLOW {
        writeln!(out, "Disallow: {path}").unwrap();
    }
    writeln!(out, "Sitemap: {}", ui::public("/sitemap.xml")).unwrap();
    out
}

async fn index(State(pool): State<PgPool>) -> Result<Response, ApiError> {
    let (saved, browse) = tokio::try_join!(saved(&pool), browse(&pool))?;
    let mut files = Vec::new();
    for (name, kinds) in FILES {
        let count = saved
            .iter()
            .filter(|(kind, _)| kinds.contains(&kind.as_str()))
            .map(|(_, count)| count)
            .sum();
        files.extend(record_files(name, count));
    }
    files.extend(browse_files(browse.len()));
    Ok(reply(XML, sitemap_index(&files)))
}

async fn file(State(pool): State<PgPool>, Path(file): Path<String>) -> Result<Response, ApiError> {
    let entries = match parse(&file).ok_or_else(missing)? {
        File::Records(kinds, range) => records(&pool, kinds, range).await?,
        File::Browse(page) => {
            let paths = browse(&pool).await?;
            let start = (page - 1) * MAX_URLS;
            if page > 1 && start >= paths.len() {
                return Err(missing());
            }
            paths
                .into_iter()
                .skip(start)
                .take(MAX_URLS)
                .map(|path| Entry {
                    path,
                    lastmod: None,
                })
                .collect()
        }
    };
    Ok(reply(XML, urlset(&entries)))
}

/// Crawlers read these often and they change slowly, so caches keep them an hour.
fn reply(content_type: &'static str, body: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        body,
    )
        .into_response()
}

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}

/// What one sitemap file lists.
#[derive(Debug, PartialEq)]
enum File {
    /// Saved records of these kinds, with IDs in this range.
    Records(&'static [&'static str], (Uuid, Uuid)),
    /// One page of browse pages, counted from 1.
    Browse(usize),
}

fn parse(file: &str) -> Option<File> {
    let stem = file.strip_suffix(".xml")?;
    let (name, part) = match stem.split_once('-') {
        Some((name, part)) => (name, Some(part)),
        None => (stem, None),
    };
    if name == "browse" {
        return match part {
            None => Some(File::Browse(1)),
            Some(n) if n.bytes().all(|b| b.is_ascii_digit()) && !n.starts_with('0') => {
                n.parse().ok().map(File::Browse)
            }
            Some(_) => None,
        };
    }
    let kinds = FILES.iter().find(|f| f.0 == name)?.1;
    match part {
        None => range(""),
        Some("") => None,
        Some(prefix) => range(prefix),
    }
    .map(|range| File::Records(kinds, range))
}

/// The first and last ID under a lowercase hex prefix of up to three digits.
/// PostgreSQL orders UUIDs by their bytes, which is the order of their numbers.
fn range(prefix: &str) -> Option<(Uuid, Uuid)> {
    if prefix.len() > 3
        || !prefix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let bits = 4 * prefix.len() as u32;
    let first = if prefix.is_empty() {
        0
    } else {
        u128::from_str_radix(prefix, 16).ok()? << (128 - bits)
    };
    Some((
        Uuid::from_u128(first),
        Uuid::from_u128(first | (u128::MAX >> bits)),
    ))
}

/// A kind's record files: one, or one for each ID prefix of up to three hex
/// digits. Past 16³ shares of SHARE the files fill up to the limit instead.
fn record_files(name: &str, saved: i64) -> Vec<String> {
    if saved == 0 {
        return Vec::new();
    }
    let digits = (0..3u32).find(|d| saved <= SHARE << (4 * d)).unwrap_or(3);
    if digits == 0 {
        return vec![format!("{name}.xml")];
    }
    (0..16u32.pow(digits))
        .map(|i| format!("{name}-{i:0width$x}.xml", width = digits as usize))
        .collect()
}

fn browse_files(count: usize) -> Vec<String> {
    match count.div_ceil(MAX_URLS) {
        0 => Vec::new(),
        1 => vec!["browse.xml".into()],
        pages => (1..=pages).map(|n| format!("browse-{n}.xml")).collect(),
    }
}

/// Saved, unretired records by kind, counted in one pass for the index.
async fn saved(pool: &PgPool) -> Result<Vec<(String, i64)>, ApiError> {
    if crate::catalog::served::ON {
        return sqlx::query_as(
            "SELECT kind,count(*) FROM projection WHERE main AND visible GROUP BY kind",
        )
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable);
    }
    if archive::catalog_enabled() {
        let rows = ClickHouse::connect()
            .map_err(ApiError::unavailable)?
            .query(
                "SELECT kind,uniqExact(entity_id) FROM heya_catalog WHERE deleted=0 GROUP BY kind
                    SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow",
                &[],
                vec![],
            )
            .await
            .map_err(ApiError::unavailable)?;
        return rows
            .lines()
            .map(|row| serde_json::from_str(row).map_err(ApiError::unavailable))
            .collect();
    }
    sqlx::query_as(
        "SELECT e.kind,count(*) FROM entity e
         WHERE NOT e.retired AND EXISTS(SELECT FROM projection p WHERE p.entity_id=e.id)
         GROUP BY e.kind",
    )
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

async fn records(
    pool: &PgPool,
    kinds: &[&str],
    (first, last): (Uuid, Uuid),
) -> Result<Vec<Entry>, ApiError> {
    let groups = crate::musicbrainz::read_enabled();
    // ClickHouse compares UUIDs by the trailing bytes first. The sitemap
    // partitions on the first hex digits, so compare canonical strings.
    let rows: Vec<Uuid> = if crate::catalog::served::ON {
        sqlx::query_scalar(
            "SELECT CASE WHEN kind='artist' OR (kind='release_group' AND $5)
                     THEN coalesce(mbid,entity_id) ELSE entity_id END
             FROM projection WHERE main AND visible AND kind=ANY($1)
                 AND entity_id BETWEEN $2 AND $3
             ORDER BY entity_id LIMIT $4",
        )
        .bind(kinds)
        .bind(first)
        .bind(last)
        .bind(MAX_URLS as i64)
        .bind(groups)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)?
    } else if archive::catalog_enabled() {
        let result = ClickHouse::connect()
            .map_err(ApiError::unavailable)?
            .query(
                "SELECT if(kind='artist' OR (kind='release_group' AND {groups:UInt8}),
                         coalesce(any(mbid),entity_id),entity_id) AS id
                    FROM heya_catalog WHERE deleted=0 AND has(splitByChar(',',{kinds:String}), kind)
                      AND toString(entity_id) BETWEEN {first:String} AND {last:String}
                    GROUP BY entity_id,kind ORDER BY toString(entity_id)
                    LIMIT {limit:UInt32} FORMAT TabSeparated",
                &[
                    ("groups", if groups { "1" } else { "0" }),
                    ("kinds", &kinds.join(",")),
                    ("first", &first.to_string()),
                    ("last", &last.to_string()),
                    ("limit", &MAX_URLS.to_string()),
                ],
                vec![],
            )
            .await
            .map_err(ApiError::unavailable)?;
        result
            .lines()
            .map(|row| row.parse().map_err(ApiError::unavailable))
            .collect::<Result<_, _>>()?
    } else {
        sqlx::query_scalar(include_str!("seo.sql"))
            .bind(kinds)
            .bind(first)
            .bind(last)
            .bind(MAX_URLS as i64)
            .bind(groups)
            .fetch_all(pool)
            .await
            .map_err(ApiError::unavailable)?
    };
    Ok(rows
        .into_iter()
        .map(|id| Entry {
            path: format!("/catalog/{id}"),
            lastmod: None,
        })
        .collect())
}

/// Genre, music genre and studio pages that have at least one saved title.
/// Each group keeps a stable order, so a page keeps its entries over time.
async fn browse(pool: &PgPool) -> Result<Vec<String>, ApiError> {
    let (screen, music, studios) = tokio::try_join!(
        genre_names(pool, genres::Scope::Screen),
        genre_names(pool, genres::Scope::Music),
        companies::find_page(pool, "", i64::MAX, 0),
    )?;
    let mut paths = Vec::new();
    for (base, names) in [("/genres", screen), ("/music/genres", music)] {
        paths.extend(names.iter().map(|name| genre_path(base, name)));
    }
    let mut studios: Vec<_> = studios
        .into_iter()
        .filter(|c| companies::valid(&c.kind, &c.value))
        .map(|c| format!("/studios/tmdb/{}/{}", c.kind, c.value))
        .collect();
    studios.sort();
    paths.extend(studios);
    Ok(paths)
}

/// One scope's genres, named as the genres page links them. A genre page
/// accepts names of up to 80 bytes and matches them case-insensitively.
async fn genre_names(pool: &PgPool, scope: genres::Scope) -> Result<Vec<String>, ApiError> {
    let kinds = scope.kinds();
    let mut names: Vec<String> = if archive::catalog_enabled() {
        let db = ClickHouse::connect().map_err(ApiError::unavailable)?;
        genres::published(&db, &kinds, None)
            .await
            .map_err(ApiError::unavailable)?
            .into_iter()
            .map(|genre| genre.name)
            .collect()
    } else {
        sqlx::query_scalar(include_str!("seo_genres.sql"))
            .bind(&kinds)
            .fetch_all(pool)
            .await
            .map_err(ApiError::unavailable)?
    };
    names.retain(|name| (1..=80).contains(&name.trim().len()));
    names.sort_by_cached_key(|name| name.to_lowercase());
    Ok(names)
}

/// A genre page's path, built the way the genre pages build their own: the
/// name is one percent-encoded path segment.
fn genre_path(base: &str, name: &str) -> String {
    let mut uri = reqwest::Url::parse("http://localhost").expect("fixed URL");
    uri.set_path(base);
    uri.path_segments_mut().expect("base URL").push(name);
    uri.as_str()["http://localhost".len()..].to_owned()
}

/// One URL in a sitemap file, by its path on the public site.
struct Entry {
    path: String,
    /// A W3C date-time in UTC.
    lastmod: Option<String>,
}

const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;
const NAMESPACE: &str = "http://www.sitemaps.org/schemas/sitemap/0.9";

fn urlset(entries: &[Entry]) -> String {
    let mut out = format!("{HEAD}\n<urlset xmlns=\"{NAMESPACE}\">\n");
    for entry in entries {
        write!(out, "<url><loc>{}</loc>", esc(&ui::public(&entry.path))).unwrap();
        if let Some(at) = &entry.lastmod {
            write!(out, "<lastmod>{}</lastmod>", esc(at)).unwrap();
        }
        out.push_str("</url>\n");
    }
    out + "</urlset>\n"
}

fn sitemap_index(files: &[String]) -> String {
    let mut out = format!("{HEAD}\n<sitemapindex xmlns=\"{NAMESPACE}\">\n");
    for file in files {
        let url = ui::public(&format!("/sitemaps/{file}"));
        writeln!(out, "<sitemap><loc>{}</loc></sitemap>", esc(&url)).unwrap();
    }
    out + "</sitemapindex>\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[test]
    fn robots_keeps_machine_endpoints_out() {
        let text = rules();
        assert!(text.starts_with("User-agent: *\nDisallow: /catalog/tiles\n"));
        for path in [
            "/catalog/*/graph.json",
            "/catalog/*/lookup/",
            "/catalog?*q=",
        ] {
            assert!(text.contains(&format!("Disallow: {path}\n")), "{path}");
        }
        assert!(!text.contains("/images"));
        assert!(text.ends_with(&format!("Sitemap: {}\n", ui::public("/sitemap.xml"))));
    }

    #[test]
    fn large_kinds_split_by_id_prefix() {
        assert!(record_files("movies", 0).is_empty());
        assert_eq!(record_files("movies", SHARE), ["movies.xml"]);
        let files = record_files("music", SHARE + 1);
        assert_eq!(files.len(), 16);
        assert_eq!((&*files[0], &*files[15]), ("music-0.xml", "music-f.xml"));
        let files = record_files("people", SHARE * 16 + 1);
        assert_eq!((files.len(), &*files[255]), (256, "people-ff.xml"));
        assert_eq!(record_files("people", i64::MAX).len(), 4096);
        assert!(browse_files(0).is_empty());
        assert_eq!(browse_files(MAX_URLS), ["browse.xml"]);
        assert_eq!(browse_files(MAX_URLS + 1), ["browse-1.xml", "browse-2.xml"]);
    }

    #[test]
    fn file_names_read_back_as_ranges() {
        for file in record_files("seasons", SHARE * 256 + 1) {
            assert!(matches!(parse(&file), Some(File::Records(..))), "{file}");
        }
        let all = (Uuid::nil(), Uuid::from_u128(u128::MAX));
        assert_eq!(parse("movies.xml"), Some(File::Records(FILES[0].1, all)));
        let Some(File::Records(kinds, (first, last))) = parse("music-3f.xml") else {
            panic!("music prefix");
        };
        assert!(kinds.contains(&"artist"));
        assert_eq!(first.to_string(), "3f000000-0000-0000-0000-000000000000");
        assert_eq!(last.to_string(), "3fffffff-ffff-ffff-ffff-ffffffffffff");
        assert_eq!(parse("browse.xml"), Some(File::Browse(1)));
        assert_eq!(parse("browse-12.xml"), Some(File::Browse(12)));
        for bad in [
            "movies",
            "movies-.xml",
            "movies-3F.xml",
            "movies-1234.xml",
            "movies-g.xml",
            "company.xml",
            "browse-0.xml",
            "browse-01.xml",
            "browse-+1.xml",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn sitemaps_escape_their_urls() {
        let entries = [
            Entry {
                path: genre_path("/genres", "Action & Adventure"),
                lastmod: Some("2026-12-19T14:03:52Z".into()),
            },
            Entry {
                path: genre_path("/music/genres", "Rock'n'Roll <live>/AC/DC"),
                lastmod: None,
            },
        ];
        let xml = urlset(&entries);
        assert!(xml.contains(
            "/genres/Action%20&amp;%20Adventure</loc><lastmod>2026-12-19T14:03:52Z</lastmod>"
        ));
        assert!(
            xml.contains("/music/genres/Rock&#39;n&#39;Roll%20%3Clive%3E%2FAC%2FDC</loc></url>")
        );
        let index = sitemap_index(&["movies-0a.xml".into()]);
        assert!(index.contains(&format!(
            "<sitemap><loc>{}</loc></sitemap>",
            ui::public("/sitemaps/movies-0a.xml")
        )));
        // Every ampersand starts an escape, and no raw quote or bracket
        // reaches the text between the tags.
        for doc in [&xml, &index] {
            assert!(
                doc.match_indices('&')
                    .all(|(i, _)| doc[i..].starts_with("&amp;") || doc[i..].starts_with("&#39;"))
            );
            assert!(!doc.contains('\''));
        }
        assert_eq!(xml.matches("<loc>").count(), 2);
    }

    #[tokio::test]
    async fn robots_and_unknown_files_need_no_database() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let app = routes().with_state(pool);
        let get = |uri| Request::get(uri).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(get("/robots.txt")).await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(res.headers()[header::CACHE_CONTROL], "public, max-age=3600");
        let res = app.oneshot(get("/sitemaps/nope.xml")).await.unwrap();
        assert_eq!(res.status(), 404);
    }
}
