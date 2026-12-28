//! Genius: the story of a song, who made it, and which songs it samples, covers
//! or remixes. Only the official API is asked. Its website turns us away, and
//! its lyrics are never read.
//!
//! A song is searched by name and taken only when one song alone agrees. An ID
//! or a link that we know as well proves it. An artist needs such a proof,
//! because a name can belong to several.

mod artist;
mod matching;
mod song;

use serde_json::Value;
use std::collections::BTreeSet;

use super::{
    Canary, Credit, Manners, Picture, Proof, Read, Reader, Record, Relation, Request, Target, Text,
    Video,
};
use matching::{Hit, Person, Wanted};
use song::Broken;

pub(super) struct Genius;

/// Parts of an answer that nothing here reads. Some are about the owner of the
/// token, and some about people who wrote notes.
const LEFT_OUT: [&str; 9] = [
    "annotations",
    "current_user_metadata",
    "description_annotation",
    "embed_content",
    "lyrics_marked_complete_by",
    "lyrics_marked_staff_approved_by",
    "verified_annotations_by",
    "verified_contributors",
    "verified_lyrics_by",
];

impl Reader for Genius {
    fn provider(&self) -> &'static str {
        "genius"
    }

    fn manners(&self) -> Manners {
        Manners {
            interval_ms: 1100,
            // Its limit is 10,000 requests a day for a token, and the user has
            // another program that needs half of them. A job takes two.
            jobs_a_day: Some(2500),
            keep_days: None,
            again_after_days: 180,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist", "song"]
    }

    fn secret(&self) -> Option<String> {
        let own = std::env::var("HEYA_METADATA_GENIUS_TOKEN").ok()?;
        Some(own.trim().to_owned()).filter(|token| !token.is_empty())
    }

    fn ask(&self, target: &Target, step: Option<&str>, secret: &str) -> Option<Request> {
        let (path, query) = match step {
            Some(record) => (
                format!("/{record}"),
                vec![("text_format", "plain".to_owned())],
            ),
            None => {
                let words = match target.section.as_str() {
                    "artist" => target.title.clone(),
                    "song" => format!("{} {}", target.artists.first()?, target.title),
                    _ => return None,
                };
                let query = vec![("q", words), ("per_page", "20".to_owned())];
                ("/search".to_owned(), query)
            }
        };
        Some(Request {
            host: "api.genius.com",
            path,
            query,
            bearer: Some(secret.to_owned()),
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, step: Option<&str>, body: &[u8]) -> Read {
        read(target, step, body).unwrap_or_else(|Broken(why)| Read::Broken(why.to_owned()))
    }

    fn kept(&self, body: &[u8]) -> Vec<u8> {
        let Ok(mut answer) = serde_json::from_slice::<Value>(body) else {
            return body.to_vec();
        };
        leave_out(&mut answer);
        answer.to_string().into_bytes()
    }

    fn canaries(&self) -> Vec<Canary> {
        let song = |artist: &str, title: &str| Target {
            section: "song".into(),
            title: title.into(),
            artists: vec![artist.into()],
            ..Default::default()
        };
        vec![
            Canary {
                name: "One More Time",
                target: song("Daft Punk", "One More Time"),
                expect: &[
                    ("its number is 71255", |r| r.external_id == "71255"),
                    ("a story", |r| !r.texts.is_empty()),
                    ("two producers", |r| {
                        r.credits.iter().filter(|c| c.role == "producer").count() >= 2
                    }),
                    ("a song that it samples", |r| {
                        r.relations.iter().any(|other| other.kind == "samples")
                    }),
                ],
            },
            Canary {
                name: "Bohemian Rhapsody",
                target: song("Queen", "Bohemian Rhapsody"),
                expect: &[
                    ("its number is 1063", |r| r.external_id == "1063"),
                    ("released in 1975", |r| {
                        r.began
                            .as_deref()
                            .is_some_and(|day| day.starts_with("1975"))
                    }),
                    ("a writer", |r| r.credits.iter().any(|c| c.role == "writer")),
                ],
            },
            Canary {
                name: "Daft Punk",
                target: Target {
                    section: "artist".into(),
                    title: "Daft Punk".into(),
                    ids: vec!["spotify 4tZwfgrHOc3mvqYlEYSvVi".into()],
                    ..Default::default()
                },
                expect: &[
                    ("a biography", |r| !r.texts.is_empty()),
                    ("a photo", |r| r.pictures.iter().any(|p| p.kind == "photo")),
                ],
            },
        ]
    }
}

fn leave_out(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|name, _| !LEFT_OUT.contains(&name.as_str()));
            fields.values_mut().for_each(leave_out);
        }
        Value::Array(list) => list.iter_mut().for_each(leave_out),
        _ => {}
    }
}

fn read(target: &Target, step: Option<&str>, body: &[u8]) -> Result<Read, Broken> {
    let answer: Value =
        serde_json::from_slice(body).map_err(|_| Broken("the answer is no JSON"))?;
    // A kept answer is read again without its step, so the answer itself says
    // what it is.
    let is = |kind: &str| answer["response"].get(kind).is_some();
    let (record, found) = if is("hits") {
        return Ok(searched(target, &matching::hits(body)?));
    } else if is("song") && target.section == "song" {
        let song = song::read(body)?;
        (format!("songs/{}", song.id), of_song(target, song))
    } else if is("artist") && target.section == "artist" {
        let artist = artist::read(body)?;
        (format!("artists/{}", artist.id), of_artist(target, artist))
    } else {
        return Err(Broken("the answer is of another kind"));
    };
    if step.is_some_and(|step| step != record) {
        return Err(Broken("the answer is about another record"));
    }
    Ok(found.map_or(Read::Missing, |record| Read::Record(Box::new(record))))
}

/// The record to ask for next, out of what a search found.
fn searched(target: &Target, hits: &[Hit]) -> Read {
    let next = if target.section == "song" {
        let linked = hits.iter().find(|hit| target.addresses.contains(&hit.url));
        let named = || {
            let (note, artists) = (target.disambiguation.as_deref(), &target.artists);
            matching::choose(&wanted(&target.title, note, artists), hits)
        };
        linked.or_else(named).map(|hit| format!("songs/{}", hit.id))
    } else {
        singer(target, hits).map(|id| format!("artists/{id}"))
    };
    next.map_or(Read::Missing, Read::Next)
}

fn wanted<'a>(title: &'a str, note: Option<&'a str>, artists: &'a [String]) -> Wanted<'a> {
    Wanted {
        title,
        disambiguation: note.unwrap_or_default(),
        artists,
    }
}

/// The one artist of that name among the hits, if it can be proven later.
fn singer(target: &Target, hits: &[Hit]) -> Option<i64> {
    let people = || {
        hits.iter()
            .flat_map(|hit| hit.artists.iter().chain(&hit.featured))
    };
    if let Some(linked) = people().find(|p| target.addresses.contains(&p.url)) {
        return Some(linked.id);
    }
    target.ids("spotify").next()?;
    let named = |p: &&Person| matching::same_name(&target.title, &p.name);
    let ids: BTreeSet<i64> = people().filter(named).map(|p| p.id).collect();
    ids.first().copied().filter(|_| ids.len() == 1)
}

fn of_song(target: &Target, song: song::Song) -> Option<Record> {
    let elsewhere = [
        ("spotify", &song.ids.spotify),
        ("apple", &song.ids.apple),
        ("youtube", &song.ids.youtube),
    ];
    let same = |(provider, id): &(&str, &Option<String>)| {
        id.as_deref()
            .is_some_and(|id| target.ids(provider).any(|ours| ours == id))
    };
    let proof = if target.addresses.contains(&song.url) {
        Proof::Link
    } else if elsewhere.iter().any(same) {
        Proof::Id
    } else {
        let people = |role: &str| {
            let of = song.credits.iter().filter(|c| c.role == role);
            of.map(|c| Person {
                id: c.artist,
                name: c.name.clone(),
                url: String::new(),
            })
            .collect()
        };
        let hit = Hit {
            id: song.id,
            url: song.url.clone(),
            title: song.title.clone(),
            artists: people("artist"),
            featured: people("featured"),
        };
        let note = target.disambiguation.as_deref();
        if !matching::agrees(&wanted(&target.title, note, &target.artists), &hit) {
            return None;
        }
        Proof::Name
    };
    let mut r = Record::new(proof, song.id.to_string(), song.title);
    r.ids = elsewhere
        .into_iter()
        .filter_map(|(provider, id)| Some((provider.to_owned(), id.clone()?)))
        .collect();
    r.url = Some(song.url);
    r.has_lyrics = Some(song.has_lyrics);
    r.began = song.released;
    r.expected = 5;
    r.filled = [
        song.story.is_some(),
        song.picture.is_some(),
        song.album.is_some(),
        r.began.is_some(),
        song.credits.iter().any(|c| c.role == "writer"),
    ]
    .into_iter()
    .map(i16::from)
    .sum();
    r.texts.extend(song.story.map(|text| told("story", text)));
    r.pictures
        .extend(song.picture.map(|url| Picture { kind: "cover", url }));
    if let Some((_, key)) = r.ids.iter().find(|id| id.0 == "youtube") {
        r.videos.push(Video {
            site: "youtube",
            key: key.clone(),
            director: None,
        });
    }
    for credit in song.credits {
        match credit.role.as_str() {
            // Who sings it is known, and a notice of rights is no credit.
            "artist" | "featured" => {}
            role if role.contains(['©', '℗']) => {}
            "Label" => r.label = r.label.take().or(Some(credit.name)),
            _ => r.credits.push(Credit {
                role: credit.role,
                name: credit.name,
                external_id: Some(credit.artist.to_string()),
            }),
        }
    }
    r.relations = song
        .related
        .into_iter()
        .map(|other| Relation {
            kind: other.relation,
            external_id: other.song.to_string(),
            title: other.title,
            artists: Some(other.artists),
            url: Some(other.url),
        })
        .chain(song.album.map(|(id, title)| Relation {
            kind: "on_album",
            external_id: id.to_string(),
            title,
            artists: None,
            url: None,
        }))
        .collect();
    Some(r)
}

fn of_artist(target: &Target, artist: artist::Artist) -> Option<Record> {
    let same = |id: &String| target.ids("spotify").any(|ours| ours == id);
    let proof = if target.addresses.contains(&artist.url) {
        Proof::Link
    } else if artist.spotify.as_ref().is_some_and(same) {
        Proof::Id
    } else {
        return None;
    };
    let mut r = Record::new(proof, artist.id.to_string(), artist.name);
    r.url = Some(artist.url);
    r.names = artist.other_names;
    r.ids
        .extend(artist.spotify.map(|id| ("spotify".to_owned(), id)));
    r.expected = 2;
    r.filled = i16::from(artist.story.is_some()) + i16::from(artist.picture.is_some());
    r.texts
        .extend(artist.story.map(|text| told("biography", text)));
    let pictures = [("photo", artist.picture), ("header", artist.header)];
    r.pictures.extend(
        pictures
            .into_iter()
            .filter_map(|(kind, url)| Some(Picture { kind, url: url? })),
    );
    Some(r)
}

/// Genius does not say in which language a text is.
fn told(kind: &'static str, text: String) -> Text {
    Text {
        kind,
        language: None,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn person(id: i64, name: &str) -> Value {
        json!({"id":id,"name":name,"url":format!("https://genius.com/artists/{id}")})
    }

    fn found(hits: &[(i64, &str, &str)]) -> Vec<u8> {
        let hit = |(id, title, artist): &(i64, &str, &str)| {
            json!({"type":"song","result":{"id":id,"title":title,"url":format!("https://genius.com/{id}-lyrics"),
                "primary_artists":[person(1, artist)],"featured_artists":[]}})
        };
        let hits: Vec<_> = hits.iter().map(hit).collect();
        json!({"meta":{"status":200},"response":{"hits":hits}})
            .to_string()
            .into_bytes()
    }

    /// An invented song in the form of the API.
    fn song() -> Vec<u8> {
        json!({"meta":{"status":200},"response":{"song":{
            "id":7,"url":"https://genius.com/7-lyrics","title":"Night Ferry","language":"en",
            "release_date":"2001-03-12","lyrics_state":"complete",
            "description":{"plain":"Written on a boat."},
            "current_user_metadata":{"permissions":["pyong"]},
            "song_art_image_url":"https://images.genius.com/a.jpg","apple_music_id":null,
            "album":{"id":3,"name":"Tides"},
            "primary_artists":[person(1,"Mira Vale")],"featured_artists":[],
            "writer_artists":[person(1,"Mira Vale")],"producer_artists":[person(2,"Jon Reed")],
            "custom_performances":[{"label":"Label","artists":[person(5,"Quay Records")]},
                {"label":"Copyright ©","artists":[person(5,"Quay Records")]}],
            "song_relationships":[{"relationship_type":"samples","songs":[{"id":9,"title":"Harbor Light",
                "primary_artist_names":"The Lanterns","url":"https://genius.com/9-lyrics"}]}],
            "media":[{"provider":"spotify","url":"https://open.spotify.com/track/abcDEF123456"}]
        }}})
        .to_string()
        .into_bytes()
    }

    fn target() -> Target {
        Target {
            section: "song".into(),
            title: "Night Ferry".into(),
            artists: vec!["Mira Vale".into()],
            ..Default::default()
        }
    }

    #[test]
    fn a_song_is_searched_and_then_read() {
        let first = Genius.ask(&target(), None, "secret").unwrap();
        assert_eq!(
            (first.host, first.path.as_str()),
            ("api.genius.com", "/search")
        );
        assert_eq!(first.query[0], ("q", "Mira Vale Night Ferry".to_owned()));
        let hits = found(&[
            (7, "Night Ferry", "Mira Vale"),
            (8, "Night Ferry (Live)", "Mira Vale"),
        ]);
        let Read::Next(step) = Genius.read(&target(), None, &hits) else {
            panic!("the song is among the hits")
        };
        assert_eq!(step, "songs/7");
        assert_eq!(
            Genius.ask(&target(), Some(&step), "secret").unwrap().path,
            "/songs/7"
        );
        let Read::Record(record) = Genius.read(&target(), Some(&step), &song()) else {
            panic!("the song is good")
        };
        assert!(matches!(record.matched_by, Proof::Name));
        assert_eq!(record.label.as_deref(), Some("Quay Records"));
        let roles: Vec<_> = record.credits.iter().map(|c| c.role.as_str()).collect();
        assert_eq!(roles, ["writer", "producer"]);
        let kinds: Vec<_> = record.relations.iter().map(|other| other.kind).collect();
        assert_eq!(kinds, ["samples", "on_album"]);
        assert_eq!((record.expected, record.filled), (5, 5));
    }

    #[test]
    fn an_id_or_a_link_proves_a_song_and_another_name_is_none() {
        let read = |target: &Target| match Genius.read(target, None, &song()) {
            Read::Record(record) => Some(record.matched_by.name()),
            _ => None,
        };
        let by_id = Target {
            ids: vec!["spotify abcDEF123456".into()],
            ..target()
        };
        let by_link = Target {
            addresses: vec!["https://genius.com/7-lyrics".into()],
            ..target()
        };
        assert_eq!(read(&by_id), Some("id"));
        assert_eq!(read(&by_link), Some("link"));
        let live = Target {
            disambiguation: Some("live, 1999".into()),
            ..target()
        };
        assert_eq!(read(&live), None);
        let other = Target {
            artists: vec!["The Lanterns".into()],
            ..target()
        };
        assert_eq!(read(&other), None);
    }

    #[test]
    fn an_artist_needs_a_proof() {
        let hits = found(&[(7, "Night Ferry", "Mira Vale")]);
        let mut target = Target {
            section: "artist".into(),
            title: "Mira Vale".into(),
            ..Default::default()
        };
        assert!(matches!(Genius.read(&target, None, &hits), Read::Missing));
        target.ids = vec!["spotify abcDEF123".into()];
        assert!(
            matches!(Genius.read(&target, None, &hits), Read::Next(step) if step == "artists/1")
        );
        let answer = |spotify: &str| {
            json!({"meta":{"status":200},"response":{"artist":{"id":1,"name":"Mira Vale",
                "url":"https://genius.com/artists/1","alternate_names":[],"description":{"plain":"?"},
                "image_url":null,"header_image_url":null,
                "social_links":{"spotify":format!("https://open.spotify.com/artist/{spotify}")}}}})
            .to_string()
        };
        let read = |id: &str| Genius.read(&target, Some("artists/1"), answer(id).as_bytes());
        assert!(matches!(read("abcDEF123"), Read::Record(_)));
        assert!(matches!(read("somebody"), Read::Missing));
    }

    #[test]
    fn a_wrong_answer_is_refused_and_private_parts_are_not_kept() {
        for (step, body) in [
            (Some("songs/8"), song()),
            (None, b"{}".to_vec()),
            (
                None,
                b"<html><title>Client Challenge</title></html>".to_vec(),
            ),
        ] {
            assert!(matches!(
                Genius.read(&target(), step, &body),
                Read::Broken(_)
            ));
        }
        let kept = Genius.kept(&song());
        assert!(!String::from_utf8_lossy(&kept).contains("permissions"));
        assert!(matches!(
            Genius.read(&target(), None, &kept),
            Read::Record(_)
        ));
    }
}
