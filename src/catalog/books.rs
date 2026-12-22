//! Reviewed offline editions use the same projections, private decisions and feed as other media.
use super::{lookup, model::*, store};
use anyhow::{Context, Result, ensure};
use heya_metadata_api::{BookDetails, BookIdentifiers, BookLookup, Discovery, Hit, book_text};
use sqlx::{PgPool, types::Json};
use std::{cmp::Reverse, collections::BTreeMap, io::Read, path::Path};
use uuid::Uuid;

pub(super) fn is_book(kind: &str) -> bool {
    matches!(kind, "book" | "audiobook")
}

pub(super) fn valid(d: &Discovery) -> bool {
    let details = d.hints.as_ref().and_then(|h| h.book.as_ref());
    if !is_book(&d.kind) {
        return details.is_none() && !d.hints.as_ref().is_some_and(|h| h.book_conflict);
    }
    !d.upstream
        && d.query.as_deref().is_none_or(book_text)
        && BookIdentifiers::normalize(&d.ids).is_some()
        && details.is_none_or(|b| b.format.kind() == d.kind)
        && d.hints.as_ref().is_none_or(|h| {
            h.artist.is_none()
                && h.cast.is_none()
                && h.duration_ms.is_none()
                && h.track_count.is_none()
        })
}

fn details(detail: &Detail) -> Option<&BookDetails> {
    match detail {
        Detail::Book(b) | Detail::Audiobook(b) => Some(b),
        _ => None,
    }
}

#[derive(Default)]
struct Comparison {
    score: i32,
    conflict: bool,
}

impl Comparison {
    fn check(&mut self, agrees: bool, weight: i32) {
        self.score += if agrees { weight } else { -weight };
        self.conflict |= !agrees;
    }

    fn credits(&mut self, local: &[String], saved: &[String]) {
        if !local.is_empty() && !saved.is_empty() {
            self.check(
                local.iter().all(|l| {
                    saved
                        .iter()
                        .any(|s| lookup::name_key(l) == lookup::name_key(s))
                }),
                4,
            );
        }
    }
}

fn compare(d: &Discovery, record: &Record) -> Comparison {
    let mut result = Comparison::default();
    let Some(saved) = details(&record.detail) else {
        result.check(false, 20);
        return result;
    };
    if let Some(title) = &d.query {
        let key = lookup::name_key(title);
        result.check(
            !key.is_empty()
                && std::iter::once(&record.title)
                    .chain(&record.aliases)
                    .any(|s| lookup::name_key(s) == key),
            8,
        );
    }
    if let (Some(year), Some(date)) = (d.year, &record.date) {
        result.check(date.get(..4).and_then(|s| s.parse().ok()) == Some(year), 2);
    }
    if let Some(local) = d.hints.as_ref().and_then(|h| h.book.as_ref()) {
        result.check(local.format == saved.format, 8);
        result.credits(&local.authors, &saved.authors);
        result.credits(&local.narrators, &saved.narrators);
        for (a, b) in [
            (&local.openlibrary_work, &saved.openlibrary_work),
            (&local.publisher, &saved.publisher),
            (&local.edition, &saved.edition),
        ] {
            if let (Some(a), Some(b)) = (a, b) {
                result.check(lookup::name_key(a) == lookup::name_key(b), 3);
            }
        }
        if let (Some(a), Some(b)) = (&local.published, &saved.published) {
            result.check(a.starts_with(b) || b.starts_with(a), 3);
        }
        if let (Some(a), Some(b)) = (&local.language, &saved.language) {
            let a = a.to_ascii_lowercase();
            let b = b.to_ascii_lowercase();
            result.check(
                a == b || a.starts_with(&format!("{b}-")) || b.starts_with(&format!("{a}-")),
                3,
            );
        }
    }
    result
}

pub(super) fn compatible(d: &Discovery, record: &Record) -> bool {
    !d.hints.as_ref().is_some_and(|h| h.book_conflict) && !compare(d, record).conflict
}

// Run one bounded projection read outside the admission lock. A rank can never bind a book.
pub(super) async fn shortlist(pool: &PgPool, d: &Discovery, locale: &str) -> Result<Vec<Hit>> {
    let Some(title) = d.query.as_deref() else {
        return Ok(Vec::new());
    };
    if !d.ids.is_empty()
        && let Some(ids) = BookIdentifiers::normalize(&d.ids)
        && !store::resolve(pool, &d.kind, &ids).await?.is_empty()
    {
        return Ok(Vec::new());
    }
    // Date is a comparison field. Filtering by year would hide similar editions.
    let mut hits = lookup::search(pool, title, Some(&d.kind), locale, None, 20, 0).await?;
    if hits.len() > 1 {
        let ids: Vec<_> = hits.iter().filter_map(|h| h.id).collect();
        let mut tx = crate::archive::catalog::scope(pool, &ids).await?;
        let rows: Vec<Json<Record>> = sqlx::query_scalar(
            "SELECT DISTINCT ON(entity_id) body FROM projection
             WHERE entity_id=ANY($1) ORDER BY entity_id,(language=$2) DESC,language",
        )
        .bind(&ids)
        .bind(locale)
        .fetch_all(&mut *tx)
        .await?;
        let ranks: BTreeMap<_, _> = rows
            .iter()
            .map(|r| {
                let comparison = compare(d, r);
                (r.id, (!comparison.conflict, comparison.score))
            })
            .collect();
        hits.sort_by_key(|h| Reverse(h.id.and_then(|id| ranks.get(&id).copied())));
    }
    Ok(hits)
}

// Only the operator can publish an edition. Never convert scanner hints into shared claims.
pub(super) async fn import(pool: &PgPool, path: &Path) -> Result<Uuid> {
    const LIMIT: u64 = 64 << 10;
    const SOURCE: &str = "book_catalog";
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "book extract exceeds 64 KiB");
    let book: BookLookup = serde_json::from_slice(&bytes)?;
    let input = book.discovery().context("invalid book evidence")?;
    ensure!(
        !input.ids.is_empty() && input.query.is_some(),
        "expected an edition ID and title"
    );
    let kind = input.kind;
    let facts = Facts {
        title: input.query,
        ids: input.ids,
        date: book.details.published.clone(),
        detail: Some(if kind == "audiobook" {
            Detail::Audiobook(book.details)
        } else {
            Detail::Book(book.details)
        }),
        ..Default::default()
    };

    let mut tx = pool.begin().await?;
    store::lock(&mut tx).await?;
    let other = if kind == "book" { "audiobook" } else { "book" };
    ensure!(
        store::resolve(&mut *tx, other, &facts.ids)
            .await?
            .is_empty(),
        "identifier belongs to another format"
    );
    let id = store::identify(&mut tx, &kind, &facts.ids)
        .await?
        .context("conflicting edition IDs")?;
    // One reviewed observation per edition. Retain the first source key when new IDs arrive.
    type EditionSource = (String, Option<Json<Facts>>, Option<Uuid>, Option<Vec<u8>>);
    let previous: Option<EditionSource> = sqlx::query_as(
        "SELECT external,CASE WHEN archive_id IS NULL THEN facts END,archive_id,archive_sha
         FROM imported_source WHERE entity_id=$1 AND provider=$2",
    )
    .bind(id)
    .bind(SOURCE)
    .fetch_optional(&mut *tx)
    .await?;
    let external = if let Some((key, local, archive, hash)) = previous {
        let old = store::source_facts(local, archive, hash)
            .await?
            .context("missing edition")?;
        let a = old
            .detail
            .as_ref()
            .and_then(details)
            .context("missing previous book detail")?;
        let b = facts
            .detail
            .as_ref()
            .and_then(details)
            .context("missing book detail")?;
        ensure!(
            a.format == b.format
                && a.openlibrary_work
                    .as_ref()
                    .is_none_or(|work| { b.openlibrary_work.as_ref() == Some(work) }),
            "conflicting edition or work"
        );
        ensure!(
            !facts.loses_sections(&old)
                && old.ids.iter().all(|(k, v)| facts.ids.get(k) == Some(v))
                && (a.authors.is_empty() || !b.authors.is_empty())
                && (a.narrators.is_empty() || !b.narrators.is_empty())
                && (a.language.is_none() || b.language.is_some())
                && (a.edition.is_none() || b.edition.is_some())
                && (a.publisher.is_none() || b.publisher.is_some()),
            "incomplete edition refresh"
        );
        key
    } else {
        let (scheme, value) = facts.ids.first_key_value().context("missing identifier")?;
        format!("{scheme}:{value}")
    };
    if crate::archive::catalog_enabled() {
        crate::archive::evidence::import(&mut tx, id, SOURCE, &external, &facts).await?;
    } else {
        sqlx::query(
            "INSERT INTO imported_source(entity_id,provider,external,facts) VALUES($1,$2,$3,$4)
             ON CONFLICT(entity_id,provider,external) DO UPDATE SET facts=excluded.facts,
             revision=imported_source.revision+1,imported_at=now() WHERE imported_source.facts<>excluded.facts",
        )
        .bind(id)
        .bind(SOURCE)
        .bind(&external)
        .bind(Json(&facts))
        .execute(&mut *tx)
        .await?;
    }
    store::rebuild_locked(&mut tx, id).await?;
    tx.commit().await?;
    Ok(id)
}
