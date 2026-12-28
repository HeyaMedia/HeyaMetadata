//! One artist of Genius, read from its official API under the same contract as
//! a song: an answer that breaks it is refused whole.
use super::song::{Broken, Meta, Plain, STORY, id_in, name, page};
use serde::Deserialize;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Artist {
    pub(crate) id: i64,
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) other_names: Vec<String>,
    pub(crate) story: Option<String>,
    pub(crate) picture: Option<String>,
    /// The wide picture at the head of the page.
    pub(crate) header: Option<String>,
    /// The same artist at Spotify, to confirm it without its name.
    pub(crate) spotify: Option<String>,
}

#[derive(Deserialize)]
struct Answer {
    meta: Meta,
    response: Body,
}
#[derive(Deserialize)]
struct Body {
    artist: Raw,
}
#[derive(Deserialize)]
struct Raw {
    id: i64,
    url: String,
    name: String,
    alternate_names: Vec<String>,
    description: Plain,
    image_url: Option<String>,
    header_image_url: Option<String>,
    social_links: Option<Social>,
}
#[derive(Deserialize)]
struct Social {
    spotify: Option<String>,
}

pub(crate) fn read(answer: &[u8]) -> Result<Artist, Broken> {
    let Answer { meta, response } = serde_json::from_slice(answer)
        .map_err(|_| Broken("not an artist, or a field is missing or has another form"))?;
    let raw = response.artist;
    let story = raw.description.plain.trim();
    if meta.status != 200 || raw.id <= 0 || story.len() > STORY || raw.alternate_names.len() > 200 {
        return Err(Broken("the artist failed, has no ID or is too long"));
    }
    // An artist without a picture has the placeholder of Genius, and one
    // without a header repeats the picture.
    let own = |url: Option<String>| {
        url.filter(|url| url.starts_with("https://images.genius.com/") && !url.contains("default"))
    };
    let picture = own(raw.image_url);
    let header = own(raw.header_image_url).filter(|url| Some(url) != picture.as_ref());
    Ok(Artist {
        id: raw.id,
        url: page(&raw.url)?,
        name: name(&raw.name)?,
        other_names: raw
            .alternate_names
            .iter()
            .map(|n| name(n))
            .collect::<Result<_, _>>()?,
        story: (!matches!(story, "" | "?")).then(|| story.to_owned()),
        picture,
        header,
        spotify: raw
            .social_links
            .and_then(|links| links.spotify)
            .filter(|url| url.contains("/artist/"))
            .and_then(|url| id_in(&url)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn parsed(field: &str, value: Value) -> Result<Artist, Broken> {
        let mut artist = json!({"id":1,"url":"https://genius.com/artists/Mira-vale","name":"Mira Vale",
            "alternate_names":["M. Vale"],"description":{"plain":"She grew up by the harbor."},
            "image_url":"https://images.genius.com/a.jpg","header_image_url":"https://images.genius.com/a.jpg","social_links":{"spotify":"https://open.spotify.com/artist/abcDEF123"}});
        artist[field] = value;
        read(
            &serde_json::to_vec(&json!({"meta":{"status":200},"response":{"artist":artist}}))
                .unwrap(),
        )
    }

    #[test]
    fn an_artist_gives_a_story_names_and_pictures() {
        let artist = parsed("id", json!(1)).unwrap();
        assert_eq!(artist.other_names, ["M. Vale"]);
        assert_eq!(artist.spotify.as_deref(), Some("abcDEF123"));
        assert!(artist.story.is_some() && artist.picture.is_some());
        assert_eq!(artist.header, None, "the same picture twice is one");
        let bare = parsed(
            "image_url",
            json!("https://assets.genius.com/images/default_avatar.png"),
        );
        assert_eq!(bare.unwrap().picture, None);
    }

    #[test]
    fn a_broken_artist_is_refused_whole() {
        for (field, value) in [
            ("name", json!("")),
            ("alternate_names", Value::Null),
            ("description", json!("text")),
            ("url", json!("https://example.com/")),
            ("id", json!("1")),
        ] {
            assert!(parsed(field, value).is_err(), "{field}");
        }
    }
}
