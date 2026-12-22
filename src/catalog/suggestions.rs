//! Recommendation observations own only their outgoing links. Their parent
//! identity must already be verified. No title matching and no recursive jobs.
use super::{lookup::positive, model::*, music::mbid, screen::text};
use crate::movies::SourceKey;
use serde_json::Value;

pub fn key(section: &str, kind: &str, ids: &Claims) -> Option<SourceKey> {
    let (provider, id) = match (section, kind) {
        ("listenbrainz" | "lastfm_similar", "artist" | "recording") => (
            if section == "listenbrainz" {
                "listenbrainz"
            } else {
                "lastfm"
            },
            mbid(ids.get("musicbrainz")?)?,
        ),
        ("apple_similar", "artist") => (
            "apple_music",
            ids.get("apple").filter(|id| positive(id))?.clone(),
        ),
        ("trakt", "movie" | "tv" | "anime") => (
            "trakt",
            ids.get("imdb")
                .filter(|s| {
                    s.strip_prefix("tt").is_some_and(|id| {
                        (7..=12).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_digit())
                    })
                })?
                .clone(),
        ),
        _ => return None,
    };
    Some(SourceKey::new(
        provider,
        kind,
        &format!("{id}/similar"),
        "und",
    ))
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

pub fn parse(key: &SourceKey, v: &Value) -> Option<Facts> {
    let id = key.external.strip_suffix("/similar")?;
    let artist = key.kind == "artist";
    let (scheme, rows) = match key.provider.as_str() {
        "listenbrainz" => ("musicbrainz", v.as_array()?),
        "lastfm" => (
            "musicbrainz",
            if artist {
                v["similarartists"]["artist"].as_array()?
            } else {
                v["similartracks"]["track"].as_array()?
            },
        ),
        "apple_music" => ("apple", v["data"].as_array()?),
        "trakt" => ("imdb", v.as_array()?),
        _ => return None,
    };
    let mut f = Facts::default();
    f.ids.insert(scheme.to_owned(), id.to_owned());
    let mut seen = std::collections::BTreeSet::new();
    for (i, row) in rows.iter().take(100).enumerate() {
        let (target_scheme, value, title, score) = match key.provider.as_str() {
            "listenbrainz" => {
                // A row without a reference says nothing about this request.
                if row["reference_mbid"].is_null() {
                    continue;
                }
                if row["reference_mbid"] != id {
                    return None;
                }
                let value = text(
                    &row[if artist {
                        "artist_mbid"
                    } else {
                        "recording_mbid"
                    }],
                )
                .and_then(|s| mbid(&s));
                (
                    "musicbrainz",
                    value,
                    text(&row[if artist { "name" } else { "recording_name" }]),
                    number(&row["score"]),
                )
            }
            "lastfm" => {
                let mb = text(&row["mbid"]).and_then(|s| mbid(&s));
                let (scheme, value) = if mb.is_some() {
                    ("musicbrainz", mb)
                } else {
                    // A Last.fm page is an unresolved reference only.
                    (
                        "lastfm_url",
                        text(&row["url"]).filter(|s| {
                            s.starts_with("https://www.last.fm/music/")
                                && !s.contains(['?', '#'])
                                && s.len() <= 1024
                        }),
                    )
                };
                (scheme, value, text(&row["name"]), number(&row["match"]))
            }
            "apple_music" => {
                if row["type"] != "artists" {
                    continue;
                }
                (
                    "apple",
                    text(&row["id"]).filter(|s| positive(s)),
                    text(&row["attributes"]["name"]),
                    None,
                )
            }
            "trakt" => (
                "tmdb",
                row["ids"]["tmdb"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .map(|n| n.to_string()),
                text(&row["title"]),
                None,
            ),
            _ => unreachable!(),
        };
        let (Some(value), Some(title)) = (value, title) else {
            continue;
        };
        if (target_scheme == scheme && value == id) || !seen.insert((target_scheme, value.clone()))
        {
            continue;
        }
        f.links.push(Link {
            relation: if key.provider == "trakt" {
                "recommendation"
            } else {
                "similar"
            }
            .into(),
            position: Some(i as i32 + 1),
            score,
            title,
            target: Some(Reference {
                kind: key.kind.clone(),
                scheme: target_scheme.to_owned(),
                value,
            }),
            ..Default::default()
        });
    }
    (!f.links.is_empty()).then_some(f)
}

// Optional providers are provisioned only when requested. A repeated request
// never overrides an operator pause, cooldown or custom spacing.
pub async fn gate(tx: &mut super::Tx<'_>, provider: &str) -> sqlx::Result<()> {
    let interval = match provider {
        "listenbrainz" => 1500,
        "trakt" => 1100,
        "apple_music" => 3200,
        _ => return Ok(()),
    };
    sqlx::query("INSERT INTO provider_gate(provider,interval_ms,slots) VALUES($1,$2,1) ON CONFLICT DO NOTHING")
        .bind(provider).bind(interval).execute(&mut **tx).await?;
    Ok(())
}
