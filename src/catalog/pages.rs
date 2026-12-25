//! Which artist a shop's artist page belongs to, when several artists share a
//! name. A shop album carries only the name, so the page needs proof of its
//! own before an album of it counts as an artist's.

use std::collections::{HashMap, HashSet};

use super::lookup::name_key as key;

/// An album as a shop page lists it.
pub(crate) struct PageAlbum {
    pub(crate) title: String,
    pub(crate) year: Option<i32>,
    pub(crate) tracks: Option<i64>,
    pub(crate) barcode: Option<String>,
    pub(crate) isrcs: Vec<String>,
}

/// What MusicBrainz says one of the artists of the name released.
pub(crate) struct Discography {
    pub(crate) artist: i32,
    pub(crate) name: String,
    /// Title, year and number of songs of each release.
    pub(crate) releases: Vec<(String, Option<i32>, Option<i64>)>,
    pub(crate) barcodes: HashSet<String>,
    pub(crate) isrcs: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Basis {
    /// The record links the page itself.
    Link,
    /// A barcode or an ISRC of the page is in the discography.
    Code,
    /// Titles agree.
    Title,
}

impl Basis {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Code => "code",
            Self::Title => "title",
        }
    }
}

/// A barcode without the zeros that only pad it.
fn barcode(code: &str) -> &str {
    code.trim().trim_start_matches('0')
}

fn codes(album: &PageAlbum, of: &Discography) -> bool {
    album
        .barcode
        .as_deref()
        .map(barcode)
        .is_some_and(|code| !code.is_empty() && of.barcodes.iter().any(|b| barcode(b) == code))
        || album.isrcs.iter().any(|isrc| of.isrcs.contains(isrc))
}

/// The artist that a page is proven to be, among all of its name. None when
/// nothing proves it, and when the page agrees with two of them: shops mix
/// people on one page, so that proves neither.
pub(crate) fn proof(page: &[PageAlbum], artists: &[Discography]) -> Option<(i32, Basis)> {
    let coded: Vec<i32> = artists
        .iter()
        .filter(|of| page.iter().any(|album| codes(album, of)))
        .map(|of| of.artist)
        .collect();
    match coded[..] {
        [only] => return Some((only, Basis::Code)),
        [_, _, ..] => return None,
        [] => {}
    }
    // A title that is only the name, or that several of them have, says nothing.
    let names: HashSet<String> = artists.iter().map(|of| key(&of.name)).collect();
    let mut holders = HashMap::<String, HashSet<i32>>::new();
    for of in artists {
        for (title, ..) in &of.releases {
            holders.entry(key(title)).or_default().insert(of.artist);
        }
    }
    let mut titled = artists.iter().filter(|of| {
        let mut agreed = HashSet::new();
        let mut exact = false;
        for album in page {
            let title = key(&album.title);
            if title.is_empty()
                || names.contains(&title)
                || holders.get(&title).is_none_or(|held| held.len() != 1)
            {
                continue;
            }
            for (theirs, year, tracks) in &of.releases {
                if key(theirs) != title {
                    continue;
                }
                agreed.insert(title.clone());
                exact |= album.tracks.is_some()
                    && album.tracks == *tracks
                    && album
                        .year
                        .zip(*year)
                        .is_some_and(|(a, b)| a.abs_diff(b) <= 1);
            }
        }
        agreed.len() >= 2 || exact
    });
    match (titled.next(), titled.next()) {
        (Some(only), None) => Some((only.artist, Basis::Title)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(title: &str, year: i32, tracks: i64) -> PageAlbum {
        PageAlbum {
            title: title.into(),
            year: Some(year),
            tracks: Some(tracks),
            barcode: None,
            isrcs: Vec::new(),
        }
    }

    fn artist(id: i32, releases: &[(&str, i32, i64)]) -> Discography {
        Discography {
            artist: id,
            name: "Nova".into(),
            releases: releases
                .iter()
                .map(|(t, y, n)| ((*t).into(), Some(*y), Some(*n)))
                .collect(),
            barcodes: HashSet::new(),
            isrcs: HashSet::new(),
        }
    }

    #[test]
    fn two_titles_or_one_release_that_fits_prove_a_page() {
        let artists = [
            artist(1, &[("Harbour", 2020, 10), ("Lanterns", 2022, 1)]),
            artist(2, &[("Northern Road", 2019, 8)]),
        ];
        let two = [album("Harbour", 2001, 3), album("Lanterns", 2001, 3)];
        assert_eq!(proof(&two, &artists), Some((1, Basis::Title)));
        let fits = [album("Northern Road", 2020, 8)];
        assert_eq!(proof(&fits, &artists), Some((2, Basis::Title)));
        let loose = [album("Northern Road", 2024, 8)];
        assert_eq!(proof(&loose, &artists), None);
    }

    #[test]
    fn the_name_as_a_title_and_a_shared_title_prove_nothing() {
        let artists = [
            artist(1, &[("Nova", 2020, 10), ("Home", 2020, 10)]),
            artist(2, &[("Home", 2020, 10)]),
        ];
        let page = [album("Nova", 2020, 10), album("Home", 2020, 10)];
        assert_eq!(proof(&page, &artists), None);
    }

    #[test]
    fn a_page_that_agrees_with_two_artists_proves_neither() {
        let artists = [
            artist(1, &[("Harbour", 2020, 10)]),
            artist(2, &[("Northern Road", 2019, 8)]),
        ];
        let page = [album("Harbour", 2020, 10), album("Northern Road", 2019, 8)];
        assert_eq!(proof(&page, &artists), None);
    }

    #[test]
    fn a_shared_code_is_proof_however_the_title_is_written() {
        let mut first = artist(1, &[]);
        first.barcodes.insert("0123456789012".into());
        let mut page = album("Other words", 2000, 1);
        page.barcode = Some("123456789012".into());
        let artists = [first, artist(2, &[("Other words", 2000, 1)])];
        assert_eq!(proof(&[page], &artists), Some((1, Basis::Code)));
    }
}
