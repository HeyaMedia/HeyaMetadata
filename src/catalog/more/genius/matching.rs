//! Which song of Genius is a recording of ours. No match is better than a
//! wrong one: a name counts only when artist, title and version agree and no
//! second song agrees as well. An ID that both sides know confirms a hit.
use super::song::Broken;
use serde::Deserialize;
use std::collections::BTreeSet;

/// A recording as we know it.
pub(crate) struct Wanted<'a> {
    pub(crate) title: &'a str,
    /// What tells it from others of its name, such as "live, 1999".
    pub(crate) disambiguation: &'a str,
    /// All credited artists, the featured ones too.
    pub(crate) artists: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) id: i64,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) artists: Vec<Person>,
    pub(crate) featured: Vec<Person>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Person {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) url: String,
}

#[derive(Deserialize)]
struct Answer {
    response: Body,
}
#[derive(Deserialize)]
struct Body {
    hits: Vec<Found>,
}
#[derive(Deserialize)]
struct Found {
    #[serde(rename = "type")]
    kind: String,
    result: Raw,
}
#[derive(Deserialize)]
struct Raw {
    id: i64,
    url: String,
    title: String,
    primary_artists: Vec<Person>,
    featured_artists: Vec<Person>,
}

pub(crate) fn hits(answer: &[u8]) -> Result<Vec<Hit>, Broken> {
    let Answer { response } = serde_json::from_slice(answer)
        .map_err(|_| Broken("not a list of hits, or a field is missing"))?;
    Ok(response
        .hits
        .into_iter()
        .filter(|hit| hit.kind == "song")
        .map(|hit| Hit {
            id: hit.result.id,
            url: hit.result.url,
            title: hit.result.title,
            artists: hit.result.primary_artists,
            featured: hit.result.featured_artists,
        })
        .collect())
}

/// Words that name the usual version, so they tell nothing apart.
const USUAL: [&str; 4] = [
    "original mix",
    "original version",
    "album version",
    "remastered",
];
/// Words that make another recording of a song.
const VERSION: [&str; 17] = [
    "live",
    "remix",
    "mix",
    "edit",
    "acoustic",
    "instrumental",
    "demo",
    "karaoke",
    "cover",
    "version",
    "rework",
    "bootleg",
    "dub",
    "unplugged",
    "acapella",
    "reprise",
    "session",
];

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('&', " and ")
        .replace(['\'', '’', '`'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The words of a title without its featured artists and the usual version.
/// A title of signs alone keeps them, so "÷" is not the same as "+".
fn title(text: &str) -> Vec<String> {
    let mut kept = String::new();
    // Parts in brackets stand alone: "Song (feat. A) [Live]".
    for part in text.split_inclusive(['(', '[', ')', ']']) {
        let bare = part.trim_matches(['(', '[', ')', ']', ' ']);
        let lower = bare.to_lowercase();
        let first = lower.split([' ', '.']).next().unwrap_or_default();
        if kept.is_empty() || !matches!(first, "feat" | "ft" | "featuring" | "with") {
            kept.push_str(bare);
            kept.push(' ');
        }
    }
    let mut found = words(&kept).join(" ");
    for mark in [" feat ", " ft ", " featuring "] {
        if let Some((before, _)) = found.split_once(mark) {
            found = before.to_owned();
        }
    }
    for usual in USUAL {
        if let Some(rest) = found.strip_suffix(usual)
            && !rest.trim().is_empty()
        {
            found = rest.trim().to_owned();
        }
    }
    if found.is_empty() {
        return vec![text.trim().to_owned()];
    }
    found.split(' ').map(str::to_owned).collect()
}

fn versions(words: &[String]) -> BTreeSet<&str> {
    let known = |word: &&str| VERSION.contains(word);
    words.iter().map(String::as_str).filter(known).collect()
}

pub(crate) fn same_name(ours: &str, theirs: &str) -> bool {
    title(ours) == title(theirs)
}

/// Whether artist, title and version of a hit are those of the recording.
pub(crate) fn agrees(wanted: &Wanted<'_>, hit: &Hit) -> bool {
    let (ours, theirs) = (title(wanted.title), title(&hit.title));
    let notes = words(wanted.disambiguation);
    // "Song" with the note "live" is not Genius' "Song", but its "Song (Live)".
    let title_fits = if ours == theirs {
        versions(&notes).is_subset(&versions(&ours))
    } else {
        theirs.strip_prefix(ours.as_slice()).is_some_and(|rest| {
            !versions(&notes).is_empty()
                && versions(&notes) == versions(rest)
                && rest.iter().all(|word| notes.contains(word))
        })
    };
    let set = |names: &mut dyn Iterator<Item = &String>| -> BTreeSet<String> {
        names.map(|name| title(name).join(" ")).collect()
    };
    let ours = set(&mut wanted.artists.iter());
    let main = set(&mut hit.artists.iter().map(|a| &a.name));
    let all = set(&mut hit.artists.iter().chain(&hit.featured).map(|a| &a.name));
    title_fits && !main.is_empty() && (ours == main || ours == all)
}

/// The one hit that agrees. Two songs that do are no answer.
pub(crate) fn choose<'a>(wanted: &Wanted<'_>, hits: &'a [Hit]) -> Option<&'a Hit> {
    let mut good = hits.iter().filter(|hit| agrees(wanted, hit));
    let first = good.next()?;
    good.all(|other| other.id == first.id).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: i64, title: &str, artists: &[&str], featured: &[&str]) -> Hit {
        let names = |list: &[&str]| {
            let person = |name: &&str| Person {
                id: 1,
                name: (*name).to_owned(),
                url: String::new(),
            };
            list.iter().map(person).collect()
        };
        Hit {
            id,
            url: String::new(),
            title: title.to_owned(),
            artists: names(artists),
            featured: names(featured),
        }
    }

    fn found(title: &str, note: &str, artists: &[&str], hits: &[Hit]) -> Option<i64> {
        let artists: Vec<_> = artists.iter().map(|name| (*name).to_owned()).collect();
        let wanted = Wanted {
            title,
            disambiguation: note,
            artists: &artists,
        };
        choose(&wanted, hits).map(|hit| hit.id)
    }

    #[test]
    fn a_song_is_found_when_artist_title_and_version_agree() {
        let plain = [hit(1, "Night Ferry", &["Mira Vale"], &["Jon Reed"])];
        assert_eq!(found("Night Ferry", "", &["Mira Vale"], &plain), Some(1));
        assert_eq!(
            found(
                "Night Ferry (feat. Jon Reed)",
                "",
                &["Mira Vale", "Jon Reed"],
                &plain
            ),
            Some(1)
        );
        assert_eq!(
            found("Night Ferry (Original Mix)", "", &["MIRA VALE"], &plain),
            Some(1)
        );
        let live = [hit(2, "Night Ferry (Live)", &["Mira Vale"], &[])];
        assert_eq!(found("Night Ferry", "live", &["Mira Vale"], &live), Some(2));
        assert_eq!(
            found("Night Ferry (live)", "", &["Mira Vale"], &live),
            Some(2)
        );
    }

    #[test]
    fn another_version_artist_or_title_is_no_match() {
        let plain = [hit(1, "Night Ferry", &["Mira Vale"], &[])];
        for (title, note, artist) in [
            ("Night Ferry", "live, 1999", "Mira Vale"),
            ("Night Ferry (Jon Reed Remix)", "", "Mira Vale"),
            ("Night Ferry", "", "The Lanterns"),
            ("Night Ferries", "", "Mira Vale"),
        ] {
            assert_eq!(
                found(title, note, &[artist], &plain),
                None,
                "{title} {note} {artist}"
            );
        }
        let remix = [hit(3, "Night Ferry (Jon Reed Remix)", &["Mira Vale"], &[])];
        assert_eq!(found("Night Ferry", "", &["Mira Vale"], &remix), None);
        assert_eq!(
            found("Night Ferry", "Ada Holm remix", &["Mira Vale"], &remix),
            None
        );
        assert_eq!(
            found("÷", "", &["Mira Vale"], &[hit(4, "+", &["Mira Vale"], &[])]),
            None
        );
    }

    #[test]
    fn two_songs_that_agree_are_no_answer() {
        let two = [
            hit(1, "Intro", &["Mira Vale"], &[]),
            hit(2, "Intro", &["Mira Vale"], &[]),
        ];
        assert_eq!(found("Intro", "", &["Mira Vale"], &two), None);
        let twice = [two[0].clone(), two[0].clone()];
        assert_eq!(found("Intro", "", &["Mira Vale"], &twice), Some(1));
    }
}
