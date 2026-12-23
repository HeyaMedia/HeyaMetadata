//! Studio and network pages. Companies are links inside records, so a page
//! lists every published record that credits one. Reads only.
use super::*;
use crate::{
    archive::{self, ClickHouse},
    catalog::{search, served},
};
use serde_json::json;

/// Only TMDB companies and networks have pages, addressed by their numeric ID.
pub(in crate::http) fn valid(kind: &str, value: &str) -> bool {
    matches!(kind, "company" | "network")
        && (1..=12).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_digit())
}

pub(in crate::http) fn relation(kind: &str) -> &'static str {
    if kind == "network" {
        "network"
    } else {
        "studio"
    }
}

pub(super) fn href(kind: &str, value: &str) -> Option<String> {
    valid(kind, value).then(|| format!("/studios/tmdb/{kind}/{value}"))
}

#[derive(sqlx::FromRow, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub(in crate::http) struct Company {
    pub name: String,
    pub kind: String,
    pub value: String,
    pub titles: i64,
}

impl Company {
    pub(super) fn label(&self) -> &'static str {
        if self.kind == "network" {
            "Network"
        } else {
            "Studio"
        }
    }
    pub(super) fn href(&self) -> String {
        format!("/studios/tmdb/{}/{}", self.kind, self.value)
    }
    /// TMDB network IDs match logo cards directly. Company IDs are another namespace.
    fn network(&self) -> Option<&str> {
        (self.kind == "network").then_some(self.value.as_str())
    }
    pub(super) fn image(&self) -> Option<String> {
        studios::logo(relation(&self.kind), &self.name, self.network())
            .map(|url| cache::display(url.clone()))
    }
    pub(super) fn card(&self) -> String {
        studios::card(relation(&self.kind), &self.name, self.network())
    }
}

/// Studios and networks whose names contain the query, most credited first
/// after exact and prefix matches.
pub(super) async fn find(pool: &PgPool, query: &str, limit: i64) -> Result<Vec<Company>, ApiError> {
    find_page(pool, query, limit, 0).await
}

pub(in crate::http) async fn find_page(
    pool: &PgPool,
    query: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Company>, ApiError> {
    let low = query.trim().to_lowercase();
    if !low.is_empty() && low.chars().count() < 2 {
        return Ok(Vec::new());
    }
    if archive::catalog_enabled() {
        return published(&low, "", "", limit, offset)
            .await
            .map_err(ApiError::unavailable);
    }
    let escaped = low
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    sqlx::query_as(
        "WITH m AS (
            SELECT p.entity_id,l->>'title' AS title,l#>>'{target,kind}' AS kind,l#>>'{target,value}' AS value
            FROM projection p CROSS JOIN LATERAL jsonb_array_elements(p.links) l
            JOIN entity e ON e.id=p.entity_id AND NOT e.retired AND e.kind IN ('movie','tv','anime','collection')
            WHERE company_text(p.links) LIKE $2 AND l->>'relation' IN ('studio','network')
              AND lower(l->>'title') LIKE $2 AND l#>>'{target,scheme}'='tmdb'
              AND l#>>'{target,kind}' IN ('company','network') AND l#>>'{target,value}' ~ '^[0-9]{1,12}$'
        )
        SELECT min(title) AS name,kind,value,count(DISTINCT entity_id) AS titles FROM m
        GROUP BY kind,value
        ORDER BY bool_or(lower(title)=$1) DESC,bool_or(lower(title) LIKE $3) DESC,
            count(DISTINCT entity_id) DESC,min(title),kind,value
        LIMIT $4 OFFSET $5",
    )
    .bind(&low)
    .bind(format!("%{escaped}%"))
    .bind(format!("{escaped}%"))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

/// The same from the links of the rows, in one grouped statement.
async fn counted(
    pool: &PgPool,
    q: &str,
    kind: &str,
    value: &str,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Vec<Company>> {
    let escaped = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    // Each optional condition is left out, so that its index can be used.
    let mut sql = sqlx::QueryBuilder::new(format!(
        "SELECT min(c.name) AS name,k.name AS kind,r.value,count(DISTINCT s.entity_id) AS titles
         FROM reference r
         JOIN word t ON t.id=r.scheme AND t.name='tmdb'
         JOIN word k ON k.id=r.kind
         JOIN entity_company e ON e.target=r.id AND e.network=(k.name='network')
         JOIN company c ON c.id=e.company
         JOIN {} s ON s.source_key=e.source
         JOIN projection p ON p.entity_id=s.entity_id AND p.main AND p.visible
             AND p.kind IN ('movie','tv','anime','collection')
         WHERE r.value ~ '^[0-9]{{1,12}}$' AND k.name=ANY(",
        served::read::SOURCES
    ));
    let kinds: &[&str] = match kind {
        "company" => &["company"],
        "network" => &["network"],
        _ => &["company", "network"],
    };
    sql.push_bind(kinds.iter().map(|k| k.to_string()).collect::<Vec<_>>())
        .push(")");
    if !q.is_empty() {
        sql.push(" AND lower(c.name) LIKE ")
            .push_bind(format!("%{escaped}%"));
    }
    if !value.is_empty() {
        sql.push(" AND r.value=").push_bind(value.to_owned());
    }
    sql.push(" GROUP BY k.name,r.value ORDER BY bool_or(lower(c.name)=")
        .push_bind(q.to_owned())
        .push(") DESC,bool_or(lower(c.name) LIKE ")
        .push_bind(format!("{escaped}%"))
        .push(") DESC,titles DESC,name,k.name,r.value LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    Ok(sql.build_query_as().fetch_all(pool).await?)
}

// Query only the typed studio and network columns. Season and episode
// links duplicate their show's credits, so they do not count as titles.
async fn published(
    q: &str,
    kind: &str,
    value: &str,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Vec<Company>> {
    if served::ON {
        return counted(served::pool()?, q, kind, value, limit, offset).await;
    }
    let sql = "SELECT min(c.3) AS name,c.1 AS company_kind,c.2 AS value,uniqExact(entity_id) AS titles
         FROM heya_catalog ARRAY JOIN companies AS c
         WHERE deleted=0 AND kind IN ('movie','tv','anime','collection')
           AND ({q:String}='' OR (hasAllTokens(company_text,{q:String}) AND position(lowerUTF8(c.3),{q:String})>0))
           AND ({company:String}='' OR c.1={company:String}) AND ({value:String}='' OR c.2={value:String})
         GROUP BY c.1,c.2
         ORDER BY max(lowerUTF8(c.3)={q:String}) DESC,max(startsWith(lowerUTF8(c.3),{q:String})) DESC,
            titles DESC,name,c.1,c.2
         LIMIT {limit:UInt64} OFFSET {offset:UInt64}
         SETTINGS output_format_json_quote_64bit_integers=0 FORMAT JSONCompactEachRow";
    let response = ClickHouse::connect()?
        .query(
            sql,
            &[
                ("q", &search::param(q)),
                ("company", kind),
                ("value", value),
                ("limit", &limit.to_string()),
                ("offset", &offset.to_string()),
            ],
            vec![],
        )
        .await?;
    response
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

pub(in crate::http) async fn published_company(
    kind: &str,
    value: &str,
) -> Result<Option<Company>, ApiError> {
    Ok(published("", kind, value, 1, 0)
        .await
        .map_err(ApiError::unavailable)?
        .pop())
}

/// The studios or networks credited on the most titles.
async fn credited(pool: &PgPool, relation: &str, limit: i64) -> Result<Vec<Company>, ApiError> {
    if archive::catalog_enabled() {
        let kind = if relation == "studio" {
            "company"
        } else {
            "network"
        };
        return published("", kind, "", limit, 0)
            .await
            .map_err(ApiError::unavailable);
    }
    sqlx::query_as(
        "SELECT min(l->>'title') AS name,l#>>'{target,kind}' AS kind,l#>>'{target,value}' AS value,
            count(DISTINCT p.entity_id) AS titles
        FROM projection p JOIN entity e ON e.id=p.entity_id AND NOT e.retired
            AND e.kind IN ('movie','tv','anime','collection')
        CROSS JOIN LATERAL jsonb_array_elements(p.links) l
        WHERE l->>'relation'=$1 AND l#>>'{target,scheme}'='tmdb'
          AND l#>>'{target,kind}' IN ('company','network') AND l#>>'{target,value}' ~ '^[0-9]{1,12}$'
        GROUP BY 2,3 ORDER BY count(DISTINCT p.entity_id) DESC,min(l->>'title') LIMIT $2",
    )
    .bind(relation)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)
}

fn cards(out: &mut String, companies: &[Company]) {
    out.push_str(r#"<ul class="items logos">"#);
    for c in companies {
        write!(
            out,
            r#"<li><a href="{}">{}<b>{}</b><small>{} · {}</small></a></li>"#,
            c.href(),
            c.card(),
            esc(&c.name),
            c.label(),
            plural(c.titles, "title")
        )
        .unwrap();
    }
    out.push_str("</ul>");
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Find {
    q: String,
}

/// Every studio and network, most credited first, or those matching a name.
pub(super) async fn index(
    State(pool): State<PgPool>,
    Query(search): Query<Find>,
) -> Result<Html<String>, ApiError> {
    let q = search.q.trim();
    if q.len() > 256 {
        return Err(invalid());
    }
    if !q.is_empty() {
        noindex();
    }
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{}Catalogue</a>{}<span aria-current="page">Studios</span></nav><div class="title-row"><h1>Studios and networks</h1></div><form class="studio-search" role="search" action="/studios">{}<input type="search" name="q" value="{}" placeholder="Find a studio or network…" aria-label="Find a studio or network" maxlength="256" autocomplete="off"></form>"#,
        icon("catalog"),
        icon("right"),
        icon("search"),
        esc(q)
    );
    if q.is_empty() {
        for (relation, name, limit) in [("network", "Networks", 36), ("studio", "Studios", 96)] {
            let list = credited(&pool, relation, limit).await?;
            if list.is_empty() {
                continue;
            }
            write!(
                out,
                r#"<section class="company-group"><div class="title-row"><h2>{name}</h2></div>"#
            )
            .unwrap();
            cards(&mut out, &list);
            out.push_str("</section>");
        }
    } else {
        let found = find(&pool, q, 60).await?;
        write!(
            out,
            r#"<section class="company-group"><div class="title-row"><h2>Results for “{}” <small>{}</small></h2><a class="reset" href="/studios">{}Clear</a></div>"#,
            esc(q),
            found.len(),
            icon("close")
        )
        .unwrap();
        if found.is_empty() {
            write!(
                out,
                r#"<div class="empty">{}<h2>No studios or networks match</h2></div>"#,
                icon("search")
            )
            .unwrap();
        } else {
            cards(&mut out, &found);
        }
        out.push_str("</section>");
    }
    let card = ui::Card::plain(
        "/studios",
        "Studios and networks",
        "Browse films and shows by the studio or network that made them.",
    );
    Ok(ui::page_with_card(
        "Studios",
        "catalog",
        "",
        "",
        Some(&card),
        out,
    ))
}

/// Studio and network cards above the catalogue's search results.
pub(super) async fn strip(pool: &PgPool, query: &str) -> Result<String, ApiError> {
    if query.is_empty() {
        return Ok(String::new());
    }
    let found = find(pool, query, 12).await?;
    if found.is_empty() {
        return Ok(String::new());
    }
    let mut out = format!(
        r#"<section class="company-strip"><h2>Studios and networks <small>{}</small></h2>"#,
        found.len()
    );
    cards(&mut out, &found);
    Ok(out + "</section>")
}

fn pattern(scheme: &str, kind: &str, value: &str) -> Result<serde_json::Value, ApiError> {
    if scheme != "tmdb" || !valid(kind, value) {
        return Err(invalid());
    }
    Ok(
        json!({"relation": relation(kind), "target": {"scheme": scheme, "kind": kind, "value": value}}),
    )
}

/// One section's titles crediting a studio or network, newest first.
async fn titles(
    pool: &PgPool,
    element: &serde_json::Value,
    kind: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<data::Tile>, ApiError> {
    if archive::catalog_enabled() {
        let target = &element["target"];
        return data::published_tiles(search::Query {
            kinds: &[kind],
            company: Some((
                target["kind"].as_str().ok_or_else(invalid)?,
                target["value"].as_str().ok_or_else(invalid)?,
            )),
            sort: "newest",
            limit,
            offset,
            ..Default::default()
        })
        .await
        .map_err(ApiError::unavailable);
    }
    sqlx::query_as(include_str!("companies.sql"))
        .bind(sqlx::types::Json(json!([element])))
        .bind(vec![kind])
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
        .map_err(ApiError::unavailable)
}

/// The next tiles of one section, as the viewer scrolls.
pub(super) async fn tiles(
    State(pool): State<PgPool>,
    Path((scheme, kind, value)): Path<(String, String, String)>,
    Query(slice): Query<Slice>,
) -> Result<Html<String>, ApiError> {
    slice.check()?;
    let element = pattern(&scheme, &kind, &value)?;
    let (anchor, _, section) = genres::Scope::Screen
        .sections()
        .iter()
        .find(|s| s.0 == slice.section)
        .ok_or_else(invalid)?;
    let rows = titles(&pool, &element, section, slice.limit, slice.offset).await?;
    Ok(fragment(&rows, anchor))
}

pub(super) async fn page(
    State(pool): State<PgPool>,
    Path((scheme, kind, value)): Path<(String, String, String)>,
) -> Result<Html<String>, ApiError> {
    let element = pattern(&scheme, &kind, &value)?;
    let name: Option<String> = if archive::catalog_enabled() {
        published_company(&kind, &value).await?.map(|c| c.name)
    } else {
        sqlx::query_scalar(
        "SELECT l->>'title' FROM projection p CROSS JOIN LATERAL jsonb_array_elements(p.links) l
         WHERE p.links @> $1 AND l @> $2 ORDER BY (p.language='en-US') DESC,p.language LIMIT 1",
    )
    .bind(sqlx::types::Json(json!([element])))
    .bind(sqlx::types::Json(&element))
    .fetch_optional(&pool)
    .await
    .map_err(ApiError::unavailable)?
    };
    let Some(name) = name else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    };
    // Sections in the catalogue's own order, each with its first tiles.
    let mut sections = Vec::new();
    for (anchor, title, section) in genres::Scope::Screen.sections() {
        let rows = titles(&pool, &element, section, FIRST, 0).await?;
        if let Some(total) = rows.first().map(|r| r.total) {
            sections.push((*anchor, *title, total, rows));
        }
    }
    let company = Company {
        name,
        kind,
        value,
        titles: sections.iter().map(|s| s.2).sum(),
    };
    let source = studios::logo(relation(&company.kind), &company.name, company.network());
    let mut out = format!(
        r#"<nav class="crumbs" aria-label="Breadcrumb"><a href="/catalog">{0}Catalogue</a>{1}<a href="/studios">{2}Studios</a>{1}<span aria-current="page">{3}</span></nav>"#,
        icon("catalog"),
        icon("right"),
        icon("studio"),
        esc(&company.name)
    );
    out.push_str(&ambient(
        source.map(|u| cache::display(u.clone())).as_deref(),
    ));
    write!(
        out,
        r#"<header class="company"><div class="company-logo">{}</div><div><p class="eyebrow">{}</p><h1>{}</h1><p class="company-meta">{} · <a href="https://www.themoviedb.org/{}/{}" target="_blank" rel="noopener">TMDB {}</a></p></div></header>"#,
        company.card(),
        company.label(),
        esc(&company.name),
        plural(company.titles, "title"),
        if company.kind == "network" { "network" } else { "company" },
        company.value,
        icon("launch")
    )
    .unwrap();
    // Each section is a shortcut in the bar under the masthead, and fills in
    // as the viewer scrolls through it.
    let mut shortcuts =
        String::from(r#"<nav class="dock-jump" aria-label="Sections"><div class="tabs">"#);
    for (anchor, title, n, rows) in &sections {
        write!(
            shortcuts,
            r##"<a href="#studio-{anchor}">{title} <small>{n}</small></a>"##
        )
        .unwrap();
        let more = format!("{}/tiles?section={anchor}", company.href());
        write!(
            out,
            r#"<section class="company-group" id="studio-{anchor}"><div class="title-row"><h2>{title} <small>{n}</small></h2></div>{}</section>"#,
            shelf(anchor, rows, *n, Some(&more))
        )
        .unwrap();
    }
    shortcuts.push_str("</div></nav>");
    let bar = record::dock(
        &company.name,
        company.image().as_deref(),
        "",
        "",
        &shortcuts,
    );
    let items: Vec<_> = sections
        .iter()
        .flat_map(|s| &s.3)
        .take(50)
        .map(|t| (t.title.clone(), t.href()))
        .collect();
    let card = ui::Card {
        image: company.image(),
        data: Some(super::schema::list(&company.name, &company.href(), &items)),
        ..ui::Card::plain(
            company.href(),
            company.name.clone(),
            format!(
                "Films and shows from {} · {}",
                company.name,
                plural(company.titles, "title")
            ),
        )
    };
    Ok(ui::page_with_card(
        &company.name,
        "catalog",
        "",
        &bar,
        Some(&card),
        out,
    ))
}
