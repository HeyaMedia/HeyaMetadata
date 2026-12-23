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
    if !data["tracks"]["data"].is_array() {
        return Outcome::invalid("album preview has no track list");
    }
    Outcome::Previews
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
