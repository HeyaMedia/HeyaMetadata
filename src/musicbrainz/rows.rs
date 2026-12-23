//! The rows that the parser makes of a document, and COPY of rows built from
//! them.
use anyhow::{Context, Result};
use serde::Deserialize;
use sqlx::PgConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

type Texts = Vec<String>;

pub(super) trait Field {
    /// The text form, or nothing for NULL.
    fn text(&self) -> Option<String>;
}
macro_rules! plain {
    ($($t:ty),*) => {$(impl Field for $t {
        fn text(&self) -> Option<String> {
            Some(self.to_string())
        }
    })*};
}
plain!(i16, i32, f32, f64, bool, Uuid, String, str);
impl<T: Field + ?Sized> Field for &T {
    fn text(&self) -> Option<String> {
        (**self).text()
    }
}
impl<T: Field> Field for Option<T> {
    fn text(&self) -> Option<String> {
        self.as_ref().and_then(Field::text)
    }
}
/// An empty list is NULL.
impl<T: Field> Field for Vec<T> {
    fn text(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let items: Vec<String> = self
            .iter()
            .map(|item| match item.text() {
                Some(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
                None => "NULL".into(),
            })
            .collect();
        Some(format!("{{{}}}", items.join(",")))
    }
}

/// Rows of one page, by the table and columns they go to.
#[derive(Default)]
pub(super) struct Out(BTreeMap<String, String>);

impl Out {
    pub(super) fn row(&mut self, into: &str, fields: &[&dyn Field]) {
        if !self.0.contains_key(into) {
            self.0.insert(into.to_owned(), String::new());
        }
        let out = self.0.get_mut(into).expect("just added");
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            match field.text() {
                None => out.push_str("\\N"),
                Some(text) => {
                    for c in text.chars() {
                        match c {
                            '\\' => out.push_str("\\\\"),
                            '\t' => out.push_str("\\t"),
                            '\n' => out.push_str("\\n"),
                            '\r' => out.push_str("\\r"),
                            // PostgreSQL text cannot hold one.
                            '\0' => {}
                            c => out.push(c),
                        }
                    }
                }
            }
        }
        out.push('\n');
    }

    /// Copy the rows gathered under `table` into `into`.
    pub(super) async fn flush_as(
        &mut self,
        conn: &mut PgConnection,
        table: &str,
        into: &str,
    ) -> Result<()> {
        if let Some(rows) = self.0.remove(table) {
            copy(conn, into, &rows).await?;
        }
        Ok(())
    }

    pub(super) async fn flush(&mut self, conn: &mut PgConnection) -> Result<()> {
        for (into, rows) in std::mem::take(&mut self.0) {
            copy(conn, &into, &rows).await?;
        }
        Ok(())
    }
}

async fn copy(conn: &mut PgConnection, into: &str, rows: &str) -> Result<()> {
    let mut copy = conn.copy_in_raw(&format!("COPY {into} FROM STDIN")).await?;
    copy.send(rows.as_bytes()).await?;
    copy.finish()
        .await
        .with_context(|| format!("copy into {into}"))?;
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Item {
    pub(super) kind: String,
    pub(super) mbid: Uuid,
    pub(super) sequence: u64,
    pub(super) raw_bytes: u32,
    pub(super) title: String,
    pub(super) sort_name: String,
    pub(super) annotation: String,
    pub(super) disambiguation: String,
    pub(super) date: String,
    pub(super) r#type: String,
    pub(super) type_id: String,
    pub(super) country: String,
    pub(super) credits: Vec<Uuid>,
    pub(super) credit_names: Texts,
    pub(super) credit_joins: Texts,
    pub(super) album_group: Option<Uuid>,
    pub(super) alias_names: Texts,
    pub(super) alias_sorts: Texts,
    pub(super) alias_locales: Texts,
    pub(super) alias_types: Texts,
    pub(super) alias_type_ids: Texts,
    pub(super) alias_primary: Vec<i8>,
    pub(super) alias_begins: Texts,
    pub(super) alias_ends: Texts,
    pub(super) alias_ended: Vec<bool>,
    pub(super) genre_names: Texts,
    pub(super) genre_ids: Texts,
    pub(super) genre_counts: Vec<i32>,
    pub(super) genre_notes: Texts,
    pub(super) tag_names: Texts,
    pub(super) tag_counts: Vec<i32>,
    pub(super) rating: Option<f32>,
    pub(super) votes: u32,
    pub(super) begin: String,
    pub(super) end: String,
    pub(super) ended: bool,
    pub(super) area: Option<Uuid>,
    pub(super) area_name: String,
    pub(super) begin_area: Option<Uuid>,
    pub(super) begin_area_name: String,
    pub(super) end_area: Option<Uuid>,
    pub(super) end_area_name: String,
    pub(super) gender: String,
    pub(super) gender_id: String,
    pub(super) ipis: Texts,
    pub(super) isnis: Texts,
    pub(super) label_code: Option<u32>,
    pub(super) iso1: Texts,
    pub(super) iso2: Texts,
    pub(super) iso3: Texts,
    pub(super) address: String,
    pub(super) latitude: Option<f64>,
    pub(super) longitude: Option<f64>,
    pub(super) setlist: String,
    pub(super) time: String,
    pub(super) cancelled: bool,
    pub(super) about: String,
    pub(super) primary_type: String,
    pub(super) primary_type_id: String,
    pub(super) secondary_types: Texts,
    pub(super) secondary_type_ids: Texts,
    pub(super) barcode: Option<String>,
    pub(super) asin: String,
    pub(super) packaging: String,
    pub(super) packaging_id: String,
    pub(super) status: String,
    pub(super) status_id: String,
    pub(super) quality: String,
    pub(super) language: String,
    pub(super) script: String,
    pub(super) event_dates: Texts,
    pub(super) event_areas: Vec<Uuid>,
    pub(super) event_area_names: Texts,
    pub(super) label_ids: Vec<Uuid>,
    pub(super) label_names: Texts,
    pub(super) catalog_numbers: Vec<Option<String>>,
    pub(super) cover_count: u32,
    pub(super) cover_artwork: bool,
    pub(super) cover_front: bool,
    pub(super) cover_back: bool,
    pub(super) cover_darkened: bool,
    pub(super) medium_ids: Vec<Uuid>,
    pub(super) medium_positions: Vec<u32>,
    pub(super) medium_titles: Texts,
    pub(super) medium_formats: Texts,
    pub(super) medium_format_ids: Texts,
    pub(super) medium_counts: Vec<u32>,
    pub(super) medium_offsets: Vec<Option<u32>>,
    pub(super) disc_media: Vec<u32>,
    pub(super) disc_ids: Texts,
    pub(super) disc_sectors: Vec<u32>,
    pub(super) disc_offsets: Vec<Vec<u32>>,
    pub(super) length: Option<u32>,
    pub(super) video: bool,
    pub(super) isrcs: Texts,
    pub(super) iswcs: Texts,
    pub(super) languages: Texts,
    pub(super) attribute_types: Texts,
    pub(super) attribute_type_ids: Texts,
    pub(super) attribute_values: Texts,
    pub(super) attribute_value_ids: Texts,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Track {
    pub(super) release: Uuid,
    pub(super) medium: u32,
    pub(super) part: String,
    pub(super) position: u32,
    pub(super) id: Uuid,
    pub(super) number: String,
    pub(super) title: String,
    pub(super) length: Option<u32>,
    pub(super) recording: Uuid,
    pub(super) credits: Vec<Uuid>,
    pub(super) credit_names: Texts,
    pub(super) credit_joins: Texts,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Link {
    pub(super) source_kind: String,
    pub(super) source: Uuid,
    pub(super) ord: u32,
    pub(super) r#type: String,
    pub(super) type_id: String,
    pub(super) direction: String,
    pub(super) target_kind: String,
    pub(super) target: Uuid,
    pub(super) target_name: String,
    pub(super) begin: String,
    pub(super) end: String,
    pub(super) ended: bool,
    pub(super) attributes: Texts,
    pub(super) attribute_ids: Texts,
    pub(super) value_names: Texts,
    pub(super) value_texts: Texts,
    pub(super) credit_attributes: Texts,
    pub(super) credit_texts: Texts,
    pub(super) ordering_key: Option<u32>,
    pub(super) source_credit: String,
    pub(super) target_credit: String,
}
