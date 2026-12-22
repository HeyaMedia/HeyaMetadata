//! Signed audio previews are temporary playback data, independent of catalogue revisions.
use super::provider::Outcome;
use reqwest::Url;
use serde_json::Value;

pub(crate) fn allowed(raw: &str) -> bool {
    if raw.len() > 2048 || raw.chars().any(|c| c.is_control()) {
        return false;
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str() == Some("cdnt-preview.dzcdn.net")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.fragment().is_none()
        && url.path().starts_with("/api/")
        && url.path().ends_with(".mp3")
        && url
            .path()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_'))
}

pub(super) fn parse(album: &str, data: &Value) -> Outcome {
    if data["error"]["code"] == 800 {
        return Outcome::Missing;
    }
    if !data["id"]
        .as_u64()
        .is_some_and(|id| id.to_string() == album)
    {
        return Outcome::invalid("album preview names another album");
    }
    let Some(rows) = data["tracks"]["data"].as_array() else {
        return Outcome::invalid("album preview has no track list");
    };
    let mut clips = std::collections::BTreeMap::new();
    for row in rows.iter().take(100) {
        if row["readable"] == false
            || row["album"]["id"]
                .as_u64()
                .is_some_and(|id| id.to_string() != album)
        {
            continue;
        }
        if let Some(track) = row["id"].as_u64().filter(|id| *id > 0)
            && let Some(url) = row["preview"].as_str().filter(|s| allowed(s))
        {
            clips.insert(track.to_string(), url.to_owned());
        }
    }
    Outcome::Previews(clips)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_deezer_preview_files() {
        assert!(allowed(
            "https://cdnt-preview.dzcdn.net/api/1/a.mp3?hdnea=example"
        ));
        for input in [
            "https://cdnt-preview.dzcdn.net.other.org/api/1/a.mp3",
            "https://other.org@cdnt-preview.dzcdn.net/api/1/a.mp3",
            "https://cdnt-preview.dzcdn.net:8443/api/1/a.mp3",
            "https://cdnt-preview.dzcdn.net/api/../file.mp3",
            "https://cdnt-preview.dzcdn.net/api/1/a.mp3#fragment",
            "http://cdnt-preview.dzcdn.net/api/1/a.mp3",
            "https://api.deezer.com/track/1",
        ] {
            assert!(!allowed(input));
        }
    }
}
