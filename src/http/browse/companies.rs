//! Studio and network pages. Companies are links inside records, so a page
//! lists every published record that credits one. Reads only.
use super::*;
use sqlx::AssertSqlSafe;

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

#[derive(Clone, sqlx::FromRow, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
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

/// Counting a company's titles stops here.
const COUNTED: i64 = 10_000;
/// The most studios and networks that a ranking holds.
const RANKED: i64 = 20_000;

/// The role a company of this kind has on a title, and the scheme of its ID.
fn credit(kind: &str) -> (&'static str, &'static str) {
    if kind == "network" {
        ("network", "tmdb_network")
    } else {
        ("studio", "tmdb")
    }
}

/// The pages of these company items, in this order.
async fn pages(pool: &PgPool, items: &[i32]) -> sqlx::Result<Vec<Company>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT i.title AS name,CASE x.provider WHEN 'tmdb' THEN 'company' ELSE 'network' END AS kind,
           x.value,n.titles
         FROM unnest($1::int[]) WITH ORDINALITY f(id,at)
         JOIN items i ON i.id=f.id
         JOIN external_ids x ON x.item_id=i.id AND x.provider IN ('tmdb','tmdb_network')
         CROSS JOIN LATERAL (
           SELECT count(*) AS titles FROM (
             SELECT 1 FROM item_companies c WHERE c.company_id=i.id
               AND c.role=CASE x.provider WHEN 'tmdb' THEN 'studio' ELSE 'network' END
             LIMIT {COUNTED}) c) n
         WHERE n.titles>0
         ORDER BY f.at,x.provider,x.value"
    )))
    .bind(items)
    .fetch_all(pool)
    .await
}

/// Every studio and network, the most credited first.
pub(super) async fn ranking(pool: &PgPool) -> Result<std::sync::Arc<Vec<Company>>, ApiError> {
    static RANKING: kept::Kept<Vec<Company>> = kept::Kept::new();
    let pool = pool.clone();
    RANKING
        .get(async move {
            sqlx::query_as::<_, Company>(
                "WITH used AS (
                   SELECT company_id,role,count(DISTINCT item_id) AS titles FROM item_companies
                   WHERE role IN ('studio','network') GROUP BY company_id,role
                   ORDER BY titles DESC,company_id LIMIT $1)
                 SELECT i.title AS name,
                   CASE u.role WHEN 'network' THEN 'network' ELSE 'company' END AS kind,
                   x.value,u.titles
                 FROM used u JOIN items i ON i.id=u.company_id
                 JOIN external_ids x ON x.item_id=i.id
                   AND x.provider=CASE u.role WHEN 'network' THEN 'tmdb_network' ELSE 'tmdb' END
                 ORDER BY u.titles DESC,i.title,x.value",
            )
            .bind(RANKED)
            .fetch_all(&pool)
            .await
        })
        .await
        .map_err(ApiError::unavailable)
}

/// Studios and networks whose names match the query, or all of them, most
/// credited first.
pub(super) async fn find(pool: &PgPool, query: &str, limit: i64) -> Result<Vec<Company>, ApiError> {
    find_page(pool, query, limit, 0).await
}

pub(in crate::http) async fn find_page(
    pool: &PgPool,
    query: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Company>, ApiError> {
    let query = query.trim();
    let skip = usize::try_from(offset).unwrap_or_default();
    let take = usize::try_from(limit).unwrap_or_default();
    if query.is_empty() {
        return Ok(ranking(pool)
            .await?
            .iter()
            .skip(skip)
            .take(take)
            .cloned()
            .collect());
    }
    if query.chars().count() < 2 {
        return Ok(Vec::new());
    }
    let search = catalog::find::Search {
        kind: "company",
        query,
        year: None,
        artist: None,
    };
    let items = catalog::find::search(pool, &search, offset.saturating_add(limit).min(200))
        .await
        .map_err(ApiError::unavailable)?;
    Ok(pages(pool, &items)
        .await
        .map_err(ApiError::unavailable)?
        .into_iter()
        .skip(skip)
        .take(take)
        .collect())
}

/// The item of a studio's or network's page.
async fn company_item(pool: &PgPool, kind: &str, value: &str) -> Result<Option<i32>, ApiError> {
    sqlx::query_scalar(
        "SELECT item_id FROM external_ids WHERE kind='company' AND provider=$1 AND value=$2",
    )
    .bind(credit(kind).1)
    .bind(value)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::unavailable)
}

pub(in crate::http) async fn published_company(
    kind: &str,
    value: &str,
    pool: &PgPool,
) -> Result<Option<Company>, ApiError> {
    let Some(item) = company_item(pool, kind, value).await? else {
        return Ok(None);
    };
    Ok(pages(pool, &[item])
        .await
        .map_err(ApiError::unavailable)?
        .into_iter()
        .find(|c| c.kind == kind))
}

/// The most used studios or networks.
async fn credited(pool: &PgPool, relation: &str, limit: usize) -> Result<Vec<Company>, ApiError> {
    let kind = if relation == "studio" {
        "company"
    } else {
        "network"
    };
    Ok(ranking(pool)
        .await?
        .iter()
        .filter(|c| c.kind == kind)
        .take(limit)
        .cloned()
        .collect())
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

fn check(scheme: &str, kind: &str, value: &str) -> Result<(), ApiError> {
    if scheme != "tmdb" || !valid(kind, value) {
        return Err(invalid());
    }
    Ok(())
}

/// One section's titles crediting a studio or network, newest first.
async fn titles(
    pool: &PgPool,
    company: i32,
    kind: &str,
    section: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<data::Tile>, ApiError> {
    let (item, shows) = match section {
        "tv" => (
            "show",
            " AND EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND NOT s.anime)",
        ),
        "anime" => (
            "show",
            " AND EXISTS(SELECT FROM shows s WHERE s.item_id=i.id AND s.anime)",
        ),
        "collection" => ("collection", ""),
        _ => ("movie", ""),
    };
    let found = format!(
        "FROM items i WHERE i.kind='{item}'{shows} AND EXISTS(
           SELECT FROM item_companies c WHERE c.company_id=$1 AND c.item_id=i.id AND c.role=$2)"
    );
    let role = credit(kind).0;
    let ids: Vec<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT i.id {found} ORDER BY i.date DESC NULLS LAST,i.id OFFSET $3 LIMIT $4"
    )))
    .bind(company)
    .bind(role)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(ApiError::unavailable)?;
    let total: i64 = if (ids.len() as i64) < limit {
        offset + ids.len() as i64
    } else {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT count(*) FROM (SELECT 1 {found} LIMIT {COUNTED}) f"
        )))
        .bind(company)
        .bind(role)
        .fetch_one(pool)
        .await
        .map_err(ApiError::unavailable)?
    };
    data::load(pool, &ids, total)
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
    check(&scheme, &kind, &value)?;
    let missing = || ApiError::new(StatusCode::NOT_FOUND, "not_found");
    let item = company_item(&pool, &kind, &value)
        .await?
        .ok_or_else(missing)?;
    let (anchor, _, section) = genres::Scope::Screen
        .sections()
        .iter()
        .find(|s| s.0 == slice.section)
        .ok_or_else(invalid)?;
    let rows = titles(&pool, item, &kind, section, slice.limit, slice.offset).await?;
    Ok(fragment(&rows, anchor))
}

pub(super) async fn page(
    State(pool): State<PgPool>,
    Path((scheme, kind, value)): Path<(String, String, String)>,
) -> Result<Html<String>, ApiError> {
    check(&scheme, &kind, &value)?;
    let missing = || ApiError::new(StatusCode::NOT_FOUND, "not_found");
    let (item, published) = tokio::try_join!(
        company_item(&pool, &kind, &value),
        published_company(&kind, &value, &pool),
    )?;
    let item = item.ok_or_else(missing)?;
    let name = published.ok_or_else(missing)?.name;
    // Sections in the catalogue's own order, each with its first tiles.
    let mut sections = Vec::new();
    // Read at the same time, and kept in their order.
    let mut reads = tokio::task::JoinSet::new();
    for (at, (_, _, section)) in genres::Scope::Screen.sections().iter().enumerate() {
        let (pool, kind) = (pool.clone(), kind.clone());
        reads.spawn(async move { (at, titles(&pool, item, &kind, section, FIRST, 0).await) });
    }
    let mut read = Vec::new();
    while let Some(done) = reads.join_next().await {
        read.push(done.map_err(ApiError::unavailable)?);
    }
    read.sort_by_key(|(at, _)| *at);
    for ((anchor, title, _), (_, rows)) in genres::Scope::Screen.sections().iter().zip(read) {
        let rows = rows?;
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
