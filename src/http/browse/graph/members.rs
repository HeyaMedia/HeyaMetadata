//! Who is or was in a band, and which groups a person belongs to.
use super::{ApiError, PgPool, Uuid, mirror, saved};
use crate::catalog::{model::Link, music};
use heya_metadata_api::{ArtistMemberships, Membership};
use serde_json::Value;
use std::collections::BTreeMap;

/// Attributes of a membership that are not instruments or voices.
const NOT_INSTRUMENTS: [&str; 5] = ["original", "additional", "minor", "eponymous", "principal"];

/// Memberships of one artist, or None without a saved artist record.
pub(in crate::http) async fn read(
    pool: &PgPool,
    id: Uuid,
) -> Result<Option<ArtistMemberships>, ApiError> {
    let Some(center) = saved(pool, id).await?.filter(|c| c.kind == "artist") else {
        return Ok(None);
    };
    let document = match center.mbid {
        // An unreadable mirror is an error, not an artist without members.
        Some(mbid) => mirror::raw(pool, mbid)
            .await
            .map_err(ApiError::unavailable)?,
        None => None,
    };
    let mut out = ArtistMemberships {
        artist_id: id,
        ..Default::default()
    };
    if let Some(document) = &document {
        out.kind = document["type"].as_str().map(str::to_lowercase);
        (out.members, out.groups) = relations(document);
        let links: Vec<Link> = music::relationship_links(document)
            .into_iter()
            .filter(|link| link.relation == "artist")
            .collect();
        let ids = mirror::target_ids(pool, &links).await?;
        for member in out.members.iter_mut().chain(&mut out.groups) {
            member.id = member.musicbrainz.and_then(|mbid| ids.get(&mbid).copied());
        }
    }
    if out.members.is_empty() && out.kind.as_deref() != Some("person") {
        out.members = listed(&center.links);
    }
    Ok(Some(out))
}

/// The members and the groups in the artist relationships of one MusicBrainz
/// document. An artist with several periods appears once.
fn relations(document: &Value) -> (Vec<Membership>, Vec<Membership>) {
    let mut members = BTreeMap::new();
    let mut groups = BTreeMap::new();
    for row in document["relations"].as_array().into_iter().flatten() {
        if row["type"] != "member of band" {
            continue;
        }
        let artist = &row["artist"];
        let (Some(mbid), Some(name)) = (
            artist["id"].as_str().and_then(mirror::parse_id),
            artist["name"].as_str().filter(|name| !name.is_empty()),
        ) else {
            continue;
        };
        // Seen from a group, the relationship of a member points backward.
        let side = match row["direction"].as_str() {
            Some("backward") => &mut members,
            Some("forward") => &mut groups,
            _ => continue,
        };
        let attributes: Vec<&str> = row["attributes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let date = |field: &str| row[field].as_str().filter(|date| !date.is_empty());
        let current = row["ended"] != true && date("end").is_none();
        let entry = side.entry(mbid).or_insert_with(|| Membership {
            musicbrainz: Some(mbid),
            name: name.to_owned(),
            current: Some(false),
            source: "musicbrainz".into(),
            ..Default::default()
        });
        entry.original |= attributes.contains(&"original");
        for instrument in attributes {
            if !NOT_INSTRUMENTS.contains(&instrument)
                && !entry.instruments.iter().any(|known| known == instrument)
            {
                entry.instruments.push(instrument.to_owned());
            }
        }
        if let Some(began) = date("begin")
            && entry.began.as_deref().is_none_or(|known| began < known)
        {
            entry.began = Some(began.to_owned());
        }
        if let Some(ended) = date("end")
            && entry.ended.as_deref().is_none_or(|known| ended > known)
        {
            entry.ended = Some(ended.to_owned());
        }
        if current {
            entry.current = Some(true);
        }
    }
    (ordered(members), ordered(groups))
}

fn ordered(entries: BTreeMap<Uuid, Membership>) -> Vec<Membership> {
    let mut entries: Vec<_> = entries.into_values().collect();
    for entry in &mut entries {
        if entry.current == Some(true) {
            entry.ended = None;
        }
    }
    entries.sort_by_cached_key(|entry| {
        (
            entry.current != Some(true),
            entry.began.clone().unwrap_or_else(|| "~".into()),
            entry.name.to_lowercase(),
        )
    });
    entries
}

/// The members that Discogs lists, without periods or instruments.
fn listed(links: &[Link]) -> Vec<Membership> {
    let mut seen = std::collections::BTreeSet::new();
    links
        .iter()
        .filter(|link| link.relation == "member" && !link.title.is_empty())
        .filter(|link| seen.insert(link.title.to_lowercase()))
        .map(|link| Membership {
            id: link.entity_id,
            name: link.title.clone(),
            source: "discogs".into(),
            ..Default::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn periods_of_one_artist_combine_and_direction_sorts_the_side() {
        let person = Uuid::from_u128(1);
        let band = Uuid::from_u128(2);
        let row = |direction: &str, id: Uuid, begin: &str, end: Value, what: &str| {
            json!({"type":"member of band", "direction":direction, "begin":begin,
                "ended":!end.is_null(), "end":end, "attributes":["original", what],
                "artist":{"id":id, "name":"Name"}})
        };
        let (members, groups) = relations(&json!({"relations":[
            row("backward", person, "1994", json!("2001"), "guitar"),
            row("backward", person, "2009", Value::Null, "lead vocals"),
            row("forward", band, "1990", json!("1992"), "drums"),
        ]}));
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].instruments, ["guitar", "lead vocals"]);
        assert_eq!(members[0].began.as_deref(), Some("1994"));
        assert_eq!(members[0].ended, None);
        assert_eq!(members[0].current, Some(true));
        assert!(members[0].original);
        assert_eq!(groups[0].ended.as_deref(), Some("1992"));
        assert_eq!(groups[0].current, Some(false));
    }
}
