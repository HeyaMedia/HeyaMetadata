//! Only decode fields needed for navigation. The source document is sent
//! directly to ClickHouse, without expanding nested tracks into a JSON tree.
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
struct Identity {
    id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Fields {
    id: Uuid,
    name: Option<String>,
    title: Option<String>,
    sort_name: Option<String>,
    aliases: Option<Vec<Value>>,
    disambiguation: Option<String>,
    country: Option<String>,
    #[serde(rename = "type")]
    category: Option<String>,
    first_release_date: Option<String>,
    date: Option<String>,
    primary_type: Option<String>,
    secondary_types: Option<Vec<String>>,
    release_group: Option<Identity>,
    artist_credit: Option<Vec<Value>>,
}

#[derive(serde::Serialize)]
struct Document<'a> {
    batch: Uuid,
    kind: &'a str,
    mbid: Uuid,
    sequence: i64,
    raw_bytes: usize,
    credits: Vec<Uuid>,
    album_group: Option<Uuid>,
    summary: String,
    date: &'a str,
    title: &'a str,
    description: &'a str,
    search_text: String,
    body: &'a str,
}

pub(super) fn encode(
    out: &mut Vec<u8>,
    batch: Uuid,
    kind: &str,
    sequence: i64,
    line: &[u8],
) -> Result<()> {
    let f: Fields = serde_json::from_slice(line)?;
    ensure!(!f.id.is_nil(), "empty MusicBrainz identity");
    let title = f.title.as_deref().or(f.name.as_deref()).unwrap_or_default();
    let date = f
        .first_release_date
        .as_deref()
        .or(f.date.as_deref())
        .unwrap_or_default();
    let mut names = vec![title];
    if let Some(sort) = f.sort_name.as_deref() {
        names.push(sort)
    }
    for alias in f.aliases.as_deref().unwrap_or_default() {
        if let Some(name) = alias["name"].as_str() {
            names.push(name)
        }
    }
    let credit = f.artist_credit.as_deref().unwrap_or_default();
    let credits = if kind == "release-group" {
        credit
            .iter()
            .filter_map(|c| c["artist"]["id"].as_str())
            .map(Uuid::parse_str)
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![]
    };
    let summary = if matches!(kind, "release" | "release-group") {
        let mut item = json!({"id":f.id,"title":title,"artist-credit":credit,"primary-type":f.primary_type,
            "secondary-types":f.secondary_types,"first-release-date":f.first_release_date,
            "country":f.country,"date":f.date.as_deref().or(f.first_release_date.as_deref())});
        item.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        serde_json::to_string(&item)?
    } else {
        String::new()
    };
    let description = f
        .disambiguation
        .as_deref()
        .filter(|v| !v.is_empty())
        .or(f.category.as_deref())
        .or(f.primary_type.as_deref())
        .or(f.country.as_deref())
        .unwrap_or_default();
    serde_json::to_writer(
        &mut *out,
        &Document {
            batch,
            kind,
            mbid: f.id,
            sequence,
            raw_bytes: line.len(),
            credits,
            album_group: f.release_group.map(|g| g.id),
            summary,
            title,
            date,
            description,
            search_text: names.join("\n").to_lowercase(),
            body: std::str::from_utf8(line)?,
        },
    )?;
    out.push(b'\n');
    Ok(())
}
