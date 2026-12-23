//! Search only the published names. The snapshot contains one row per key.
//! An hourly change invalidates that row even if its new name does not match.
use super::{TYPES, columnar::Mirror};
use crate::catalog::{lookup::name_key, store_search::split_featured};
use crate::{archive, catalog::search};
use anyhow::{Result, ensure};
use serde::Deserialize;
use uuid::Uuid;

mod previews;
mod rank;
pub(crate) use previews::ArtistPreview;
pub(crate) use rank::maintain as maintain_ranking;

#[derive(Deserialize)]
pub(crate) struct SearchHit {
    /// MusicBrainz identifier, never a Heya catalog UUID.
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    pub description: String,
    pub date: String,
    #[serde(skip)]
    pub total: i64,
    #[serde(skip)]
    pub heya_id: Option<Uuid>,
}

impl Mirror {
    // Only the hourly batches need a GROUP BY. Keep their latest sequence
    // independent of the text/date filters, which can use the snapshot index.
    fn current(&self, predicate: &str) -> String {
        self.current_kind(predicate, "{mb_kind:String}")
    }

    pub(super) fn current_kind(&self, predicate: &str, kind: &str) -> String {
        let join = if self.deltas.is_empty() {
            String::new()
        } else {
            format!(
                "LEFT ANY JOIN (
                    SELECT kind,mbid,max(sequence) AS published_sequence FROM heya_mb_item
                    PREWHERE batch IN ({}) AND ({kind}='' OR kind={kind})
                    GROUP BY kind,mbid
                 ) AS updates USING (kind,mbid)",
                self.deltas
            )
        };
        let latest = if self.deltas.is_empty() {
            ""
        } else {
            "AND sequence>=ifNull(published_sequence,0)"
        };
        format!(
            "FROM heya_mb_item {join}
             WHERE batch IN ({}) AND ({kind}='' OR kind={kind})
             AND ({predicate}) {latest}",
            self.batches
        )
    }

    pub(crate) fn matching_names(&self, q: &str) -> String {
        let predicate = search::mirror_predicate(q);
        // The table is partitioned by kind. Skip entire archives which have
        // not published yet, even if they already contain millions of rows.
        let kinds = self.published_kinds();
        if kinds.is_empty() {
            return self.current("0");
        }
        self.current(&format!("kind IN ({kinds}) AND {predicate}"))
    }

    /// Of what `matching_names` finds, the records titled `q`. Their name key
    /// is indexed. It leaves a featured guest out, so a name is asked for
    /// without one too.
    pub(crate) fn matching_titles(&self, q: &str) -> String {
        let keys: Vec<String> = [q, &split_featured(q).0]
            .into_iter()
            .map(name_key)
            .filter(|key| !key.is_empty())
            .collect();
        let kinds = self.published_kinds();
        if keys.is_empty() || kinds.is_empty() {
            return self.matching_names(q);
        }
        // The text index only narrows what the text is then checked for.
        let text = search::mirror_predicate(q)
            .replace("hasAllTokens(search_text,{anchor:String}) AND ", "")
            .replace("hasAllTokens(search_text,{q:String}) AND ", "");
        // Name keys are letters and digits, so they can be written in.
        self.current(&format!(
            "kind IN ({kinds}) AND name_key IN ('{}') AND {text}",
            keys.join("','")
        ))
    }

    pub(crate) async fn search(
        &self,
        q: &str,
        kind: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<SearchHit>> {
        ensure!(
            !q.trim().is_empty()
                && q.len() <= 256
                && (kind.is_empty() || TYPES.contains(&kind))
                && (1..=100).contains(&limit)
                && (0..=100_000).contains(&offset),
            "invalid mirror search"
        );
        let q = q.trim().to_lowercase();
        let sql = format!(
            "SELECT mbid AS id,kind,title,description,date {}
             ORDER BY {},
                   kind!='artist',lowerUTF8(title),kind,mbid
             LIMIT {limit} OFFSET {offset} SETTINGS exact_rows_before_limit=1 FORMAT JSON",
            self.matching_names(&q),
            search::relevance(&q)
        );
        self.page(&sql, kind, &q).await
    }

    /// The unfiltered directory uses primary key order and a cursor in either
    /// direction. It does not count the entire mirror for every page.
    pub(crate) async fn directory(
        &self,
        kind: &str,
        after: Option<Uuid>,
        limit: i64,
        reverse: bool,
    ) -> Result<Vec<SearchHit>> {
        ensure!(
            TYPES.contains(&kind) && (1..=101).contains(&limit),
            "invalid directory page"
        );
        let (op, order) = if reverse { ("<", "DESC") } else { (">", "ASC") };
        let cursor = after.map_or_else(|| "1".into(), |id| format!("mbid {op} '{id}'"));
        let sql = format!(
            "SELECT mbid AS id,kind,title,description,date {}
             ORDER BY kind {order},mbid {order} LIMIT {limit} FORMAT JSON",
            self.current(&cursor)
        );
        self.page(&sql, kind, "").await
    }

    async fn page(&self, sql: &str, kind: &str, q: &str) -> Result<Vec<SearchHit>> {
        let response = self
            .db
            .query(
                sql,
                &[
                    ("mb_kind", kind),
                    ("q", &search::param(q)),
                    ("anchor", search::anchor(q)),
                    ("key", &crate::catalog::lookup::name_key(q)),
                ],
                vec![],
            )
            .await?;
        let mut page: search::Page<SearchHit> = serde_json::from_str(&response)?;
        for row in &mut page.data {
            row.total = if q.is_empty() { 0 } else { page.total };
        }
        if archive::catalog_enabled() && !page.data.is_empty() {
            let linked = search::identities(&self.db, page.data.iter().map(|h| h.id)).await?;
            for hit in &mut page.data {
                hit.heya_id = linked.get(&(hit.kind.replace('-', "_"), hit.id)).copied();
            }
        }
        Ok(page.data)
    }
}
