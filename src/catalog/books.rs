//! Books come from reviewed offline editions.
use super::model::*;
use crate::{items, sources};
use anyhow::{Context, Result, ensure};
use heya_metadata_api::{BookDetails, BookIdentifiers, BookLookup, Discovery, book_text};
use sqlx::PgPool;
use std::{io::Read, path::Path};
use uuid::Uuid;

pub(super) fn is_book(kind: &str) -> bool {
    matches!(kind, "book" | "audiobook")
}

pub(super) fn valid(d: &Discovery) -> bool {
    let details = d.hints.as_ref().and_then(|h| h.book.as_ref());
    if !is_book(&d.kind) {
        return details.is_none() && !d.hints.as_ref().is_some_and(|h| h.book_conflict);
    }
    d.query.as_deref().is_none_or(book_text)
        && BookIdentifiers::normalize(&d.ids).is_some()
        && details.is_none_or(|b| b.format.kind() == d.kind)
        && d.hints.as_ref().is_none_or(|h| {
            h.artist.is_none()
                && h.cast.is_none()
                && h.duration_ms.is_none()
                && h.track_count.is_none()
        })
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
    let (kind, facts) = edition(&bytes)?;
    let ids: Vec<(&str, &str)> = facts
        .ids
        .iter()
        .map(|(provider, value)| (provider.as_str(), value.as_str()))
        .collect();
    let title = facts.title.clone().context("expected a title")?;

    let mut tx = pool.begin().await?;
    let id = items::find_or_create(&mut tx, "book", &title, &ids).await?;
    // Print, ebook and audio editions never share an ID.
    let other: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM books WHERE item_id=$1 AND (format='audiobook')<>$2)",
    )
    .bind(id)
    .bind(kind == "audiobook")
    .fetch_one(&mut *tx)
    .await?;
    ensure!(!other, "identifier belongs to another format");
    // One reviewed answer per edition. Retain the first key when new IDs arrive.
    let previous: Option<(i32, String)> = sqlx::query_as(
        "SELECT id,key FROM sources WHERE item_id=$1 AND provider=$2 AND section='import'",
    )
    .bind(id)
    .bind(SOURCE)
    .fetch_optional(&mut *tx)
    .await?;
    let key = if let Some((source, key)) = previous {
        if let Some(old) = sources::body(&mut tx, source).await? {
            complete(&edition(&old)?.1, &facts)?;
        }
        key
    } else {
        let (scheme, value) = facts.ids.first_key_value().context("missing identifier")?;
        format!("{scheme}:{value}")
    };
    let source = sources::request(&mut tx, Some(id), SOURCE, "import", &key, "und").await?;
    let new = sources::answer(&mut tx, source, &bytes).await?;
    sources::finish(&mut tx, source, sources::Finish::Ready).await?;
    if new {
        super::save::save(&mut tx, source, id, SOURCE, "und", &facts).await?;
    }
    let uuid = sqlx::query_scalar("SELECT uuid FROM items WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(uuid)
}

/// The kind and facts of an extract.
fn edition(bytes: &[u8]) -> Result<(String, Facts)> {
    let book: BookLookup = serde_json::from_slice(bytes)?;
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
    Ok((kind, facts))
}

fn details(facts: &Facts) -> Option<&BookDetails> {
    match facts.detail.as_ref()? {
        Detail::Book(b) | Detail::Audiobook(b) => Some(b),
        _ => None,
    }
}

/// A newer extract of an edition has to say at least what the old one did.
fn complete(old: &Facts, new: &Facts) -> Result<()> {
    let a = details(old).context("missing previous book detail")?;
    let b = details(new).context("missing book detail")?;
    ensure!(
        a.format == b.format
            && a.openlibrary_work
                .as_ref()
                .is_none_or(|work| b.openlibrary_work.as_ref() == Some(work)),
        "conflicting edition or work"
    );
    ensure!(
        old.ids.iter().all(|(k, v)| new.ids.get(k) == Some(v))
            && (a.authors.is_empty() || !b.authors.is_empty())
            && (a.narrators.is_empty() || !b.narrators.is_empty())
            && (a.language.is_none() || b.language.is_some())
            && (a.edition.is_none() || b.edition.is_some())
            && (a.publisher.is_none() || b.publisher.is_some()),
        "incomplete edition refresh"
    );
    Ok(())
}
