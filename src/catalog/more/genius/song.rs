//! One song of Genius, read from its official API. An answer that breaks the
//! contract is refused whole, so nothing of it is written.
//!
//! The API gives no lyrics, and this never reads them. It only says that the
//! page of the song has some.
use serde::Deserialize;

/// Why an answer was refused. The text is for the log and names no content.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Broken(pub(crate) &'static str);

/// Whether a story says something. Genius writes a question mark where nobody has told it yet,
/// and some people a lone full stop.
pub(super) fn tells(story: &str) -> bool {
    story.chars().filter(|c| c.is_alphabetic()).count() >= 10
}

/// Longer than any story seen; a longer one is a page of something else.
pub(super) const STORY: usize = 40_000;
const NAME: usize = 500;
const PEOPLE: usize = 200;
/// The API answers all songs that sampled a well-known one. These are enough.
const RELATED: usize = 100;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Song {
    pub(crate) id: i64,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) language: Option<String>,
    pub(crate) released: Option<String>,
    pub(crate) story: Option<String>,
    pub(crate) picture: Option<String>,
    pub(crate) has_lyrics: bool,
    pub(crate) album: Option<(i64, String)>,
    /// The main artists first, then featured ones, writers and producers, then
    /// each other role under the name that Genius gives it.
    pub(crate) credits: Vec<Credit>,
    pub(crate) related: Vec<Related>,
    pub(crate) ids: Ids,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Credit {
    pub(crate) role: String,
    pub(crate) artist: i64,
    pub(crate) name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Related {
    pub(crate) relation: &'static str,
    pub(crate) song: i64,
    pub(crate) title: String,
    pub(crate) artists: String,
    pub(crate) url: String,
}

/// The same song elsewhere, to match it without its name.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Ids {
    pub(crate) spotify: Option<String>,
    pub(crate) apple: Option<String>,
    pub(crate) youtube: Option<String>,
}

#[derive(Deserialize)]
struct Answer {
    meta: Meta,
    response: Body,
}
#[derive(Deserialize)]
pub(super) struct Meta {
    pub(super) status: u16,
}
#[derive(Deserialize)]
struct Body {
    song: Raw,
}
#[derive(Deserialize)]
struct Raw {
    id: i64,
    url: String,
    title: String,
    language: Option<String>,
    release_date: Option<String>,
    lyrics_state: String,
    description: Plain,
    song_art_image_url: Option<String>,
    apple_music_id: Option<String>,
    album: Option<Album>,
    primary_artists: Vec<Artist>,
    featured_artists: Vec<Artist>,
    writer_artists: Vec<Artist>,
    producer_artists: Vec<Artist>,
    custom_performances: Vec<Performance>,
    song_relationships: Vec<Relation>,
    media: Vec<Media>,
}
#[derive(Deserialize)]
pub(super) struct Plain {
    pub(super) plain: String,
}
#[derive(Deserialize)]
struct Album {
    id: i64,
    name: String,
}
#[derive(Deserialize)]
struct Artist {
    id: i64,
    name: String,
}
#[derive(Deserialize)]
struct Performance {
    label: String,
    artists: Vec<Artist>,
}
#[derive(Deserialize)]
struct Relation {
    relationship_type: String,
    songs: Vec<Other>,
}
#[derive(Deserialize)]
struct Other {
    id: i64,
    title: String,
    primary_artist_names: String,
    url: String,
}
#[derive(Deserialize)]
struct Media {
    provider: String,
    url: String,
}

/// The relations that are kept. Translations and live versions are not.
fn relation(name: &str) -> Option<&'static str> {
    Some(match name {
        "samples" => "samples",
        "sampled_in" => "sampled_in",
        "interpolates" => "interpolates",
        "interpolated_by" => "interpolated_by",
        "cover_of" => "cover_of",
        "covered_by" => "covered_by",
        "remix_of" => "remix_of",
        "remixed_by" => "remixed_by",
        _ => return None,
    })
}

pub(super) fn name(text: &str) -> Result<String, Broken> {
    let text = text.trim();
    if text.is_empty() || text.len() > NAME || text.contains('<') && text.contains("</") {
        return Err(Broken("a name is empty, too long or a piece of a page"));
    }
    Ok(text.to_owned())
}

pub(super) fn page(url: &str) -> Result<String, Broken> {
    if url.starts_with("https://genius.com/") && url.len() < 1000 {
        Ok(url.to_owned())
    } else {
        Err(Broken("an address leads somewhere else"))
    }
}

fn date(text: &str) -> Result<String, Broken> {
    let parts: Vec<_> = text.split('-').collect();
    let number = |at: usize, length: usize| {
        parts
            .get(at)
            .filter(|part| part.len() == length && part.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|part| part.parse::<u16>().ok())
    };
    let good = parts.len() == 3
        && number(0, 4).is_some_and(|year| (1000..=2100).contains(&year))
        && number(1, 2).is_some_and(|month| (1..=12).contains(&month))
        && number(2, 2).is_some_and(|day| (1..=31).contains(&day));
    good.then(|| text.to_owned())
        .ok_or(Broken("the date has another form"))
}

/// The ID in the last part of an address, or after `v=`.
pub(super) fn id_in(url: &str) -> Option<String> {
    let tail = match url.split_once("v=") {
        Some((_, id)) => id.split('&').next()?,
        None => url.split('?').next()?.rsplit('/').next()?,
    };
    let good = (6..=64).contains(&tail.len())
        && tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    good.then(|| tail.to_owned())
}

pub(crate) fn read(answer: &[u8]) -> Result<Song, Broken> {
    let Answer { meta, response } = serde_json::from_slice(answer)
        .map_err(|_| Broken("not a song, or a field is missing or has another form"))?;
    if meta.status != 200 {
        return Err(Broken("the answer says that it failed"));
    }
    let raw = response.song;
    if raw.id <= 0 || raw.primary_artists.is_empty() {
        return Err(Broken("the song has no ID or no artist"));
    }
    let story = raw.description.plain.trim();
    if story.len() > STORY {
        return Err(Broken("the story is too long"));
    }
    let mut credits = Vec::new();
    let named = [
        ("artist", raw.primary_artists),
        ("featured", raw.featured_artists),
        ("writer", raw.writer_artists),
        ("producer", raw.producer_artists),
    ];
    let roles = named
        .into_iter()
        .map(|(role, artists)| (role.to_owned(), artists))
        .chain(
            raw.custom_performances
                .into_iter()
                .map(|p| (p.label, p.artists)),
        );
    for (role, artists) in roles {
        let role = name(&role)?;
        for artist in artists {
            if artist.id <= 0 {
                return Err(Broken("a person has no ID"));
            }
            credits.push(Credit {
                role: role.clone(),
                artist: artist.id,
                name: name(&artist.name)?,
            });
        }
    }
    if credits.len() > PEOPLE {
        return Err(Broken("too many people"));
    }
    let mut related = Vec::new();
    for group in raw.song_relationships {
        let Some(relation) = relation(&group.relationship_type) else {
            continue;
        };
        for song in group.songs.into_iter().take(RELATED) {
            // A song that names itself would be a circle.
            if song.id == raw.id {
                continue;
            }
            related.push(Related {
                relation,
                song: song.id,
                title: name(&song.title)?,
                artists: name(&song.primary_artist_names)?,
                url: page(&song.url)?,
            });
        }
    }
    let media = |provider: &str| {
        let found = raw.media.iter().find(|media| media.provider == provider)?;
        id_in(&found.url)
    };
    let ids = Ids {
        spotify: media("spotify"),
        youtube: media("youtube"),
        apple: raw
            .apple_music_id
            .filter(|id| !id.is_empty() && id.len() < 20 && id.bytes().all(|b| b.is_ascii_digit())),
    };
    Ok(Song {
        id: raw.id,
        url: page(&raw.url)?,
        title: name(&raw.title)?,
        language: raw.language.filter(|code| (2..=8).contains(&code.len())),
        released: raw.release_date.as_deref().map(date).transpose()?,
        story: tells(story).then(|| story.to_owned()),
        // Its own placeholder is no picture of the song.
        picture: raw
            .song_art_image_url
            .filter(|url| url.starts_with("https://images.genius.com/")),
        has_lyrics: raw.lyrics_state == "complete",
        album: match raw.album {
            Some(album) => Some((album.id, name(&album.name)?)),
            None => None,
        },
        credits,
        related,
        ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// An invented song in the form of the API.
    fn sample() -> Value {
        let person =
            |id: i64, name: &str| json!({"id":id,"name":name,"url":"https://genius.com/artists/x"});
        let other = |id: i64| json!({"id":id,"title":"Harbor Light","primary_artist_names":"The Lanterns","url":"https://genius.com/x-lyrics"});
        json!({"meta":{"status":200},"response":{"song":{
            "id":7,"url":"https://genius.com/Night-ferry-lyrics","title":"Night Ferry","language":"en",
            "release_date":"2001-03-12","lyrics_state":"complete","description":{"plain":"Written on a boat."},
            "song_art_image_url":"https://images.genius.com/a.jpg","apple_music_id":"123456",
            "album":{"id":3,"name":"Tides"},
            "primary_artists":[person(1,"Mira Vale")],"featured_artists":[],
            "writer_artists":[person(1,"Mira Vale")],"producer_artists":[person(2,"Jon Reed")],
            "custom_performances":[{"label":"Mastering Engineer","artists":[person(4,"Ada Holm")]}],
            "song_relationships":[{"relationship_type":"samples","songs":[other(9),other(7)]},
                {"relationship_type":"translations","songs":[other(10)]}],
            "media":[{"provider":"spotify","url":"https://open.spotify.com/track/abcDEF123456"},
                {"provider":"youtube","url":"http://www.youtube.com/watch?v=abc-DEF_123&t=1"}]
        }}})
    }

    fn parsed(change: impl Fn(&mut Value)) -> Result<Song, Broken> {
        let mut answer = sample();
        change(&mut answer["response"]["song"]);
        read(&serde_json::to_vec(&answer).unwrap())
    }

    #[test]
    fn a_song_gives_its_story_people_links_and_ids() {
        let song = parsed(|_| {}).unwrap();
        assert_eq!(song.story.as_deref(), Some("Written on a boat."));
        let roles: Vec<_> = song.credits.iter().map(|c| c.role.as_str()).collect();
        assert_eq!(
            roles,
            ["artist", "writer", "producer", "Mastering Engineer"]
        );
        // Neither the song itself nor a translation.
        assert_eq!(song.related.len(), 1);
        assert_eq!(
            (song.related[0].relation, song.related[0].song),
            ("samples", 9)
        );
        assert_eq!(song.ids.spotify.as_deref(), Some("abcDEF123456"));
        assert_eq!(song.ids.youtube.as_deref(), Some("abc-DEF_123"));
        assert!(song.has_lyrics);
    }

    #[test]
    fn what_genius_does_not_know_is_absent() {
        let song = parsed(|song| {
            song["description"]["plain"] = json!(" . ");
            song["release_date"] = Value::Null;
            song["album"] = Value::Null;
            song["song_art_image_url"] = json!("https://assets.genius.com/default.png");
        })
        .unwrap();
        assert_eq!(
            (song.story, song.released, song.album, song.picture),
            (None, None, None, None)
        );
    }

    #[test]
    fn a_broken_answer_is_refused_whole() {
        for page in [
            "",
            "{}",
            "<html><title>Client Challenge</title></html>",
            r#"{"meta":{"status":200},"response":{}}"#,
        ] {
            assert!(read(page.as_bytes()).is_err(), "{page}");
        }
        let missing = parsed(|song| drop(song.as_object_mut().unwrap().remove("writer_artists")));
        assert!(missing.is_err());
        for (field, value) in [
            ("title", json!(" ")),
            ("title", json!("<b>Log in</b>")),
            ("primary_artists", json!([])),
            ("release_date", json!("12 March")),
            ("release_date", json!("2001-13-01")),
            ("url", json!("https://example.com/")),
            ("description", json!({"plain":"x".repeat(STORY + 1)})),
        ] {
            assert!(
                parsed(|song| song[field] = value.clone()).is_err(),
                "{field}"
            );
        }
    }
}
