//! A shop names the edition that it sells where the record of MusicBrainz may
//! have the plain title only. Then the edition stays in the title.

/// Words in a note that name an edition of a release.
const EDITION: [&str; 10] = [
    "deluxe",
    "anniversary",
    "expanded",
    "remaster",
    "remastered",
    "live",
    "remix",
    "remixes",
    "edition",
    "version",
];

fn names_edition(note: &str) -> bool {
    note.split(|c: char| !c.is_alphanumeric())
        .any(|word| EDITION.iter().any(|e| word.eq_ignore_ascii_case(e)))
}

fn plain(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A shop's title without its notes in brackets, and the notes, last first.
fn notes(shop: &str) -> (&str, Vec<&str>) {
    let mut rest = shop.trim();
    for kind in [" - Single", " - EP"] {
        rest = rest.strip_suffix(kind).unwrap_or(rest);
    }
    let mut found = Vec::new();
    while let Some(open) = match rest.chars().last() {
        Some(')') => rest.rfind('('),
        Some(']') => rest.rfind('['),
        _ => None,
    } {
        found.push(&rest[open + 1..rest.len() - 1]);
        rest = rest[..open].trim_end();
    }
    (rest, found)
}

/// Whether two titles are one without their notes.
fn same_base(shop: &str, title: &str) -> bool {
    let base = plain(notes(title).0);
    !base.is_empty() && plain(shop) == base
}

/// The guests that a note names.
fn guests(note: &str) -> Option<&str> {
    ["featuring ", "feat.", "feat ", "ft. ", "with "]
        .iter()
        .find_map(|lead| {
            let head = note.get(..lead.len())?;
            head.eq_ignore_ascii_case(lead)
                .then(|| note[lead.len()..].trim())
        })
        .filter(|names| !names.is_empty())
}

/// `title` with what a shop's title of the same release says beyond it: the
/// edition, in the words of `disambiguation` where that names one too, and the
/// guests, whom the album's artist line does not show.
pub(super) fn with_edition<'a>(
    title: String,
    disambiguation: Option<&str>,
    shops: impl Iterator<Item = &'a str> + Clone,
) -> String {
    let mut shown = title.clone();
    let edition = shops.clone().find_map(|shop| {
        let (base, found) = notes(shop);
        let note = found.into_iter().find(|note| names_edition(note))?;
        (!title.contains(['(', '[']) && same_base(base, &title)).then_some(note)
    });
    if let Some(shop) = edition {
        let said = disambiguation.and_then(|text| {
            text.split([',', ';'])
                .flat_map(|part| part.split(" - "))
                .map(str::trim)
                .find(|part| names_edition(part))
        });
        let note = match said {
            Some(said) if !said.eq_ignore_ascii_case(shop) => said,
            _ => shop,
        };
        shown = format!("{title} ({note})");
    }
    let guest = shops.clone().find_map(|shop| {
        let (base, found) = notes(shop);
        let note = found.into_iter().find(|note| guests(note).is_some())?;
        same_base(base, &title).then_some(note)
    });
    if let Some(note) = guest
        && let Some(names) = guests(note)
        && !plain(&shown).contains(&plain(names))
    {
        shown = format!("{shown} ({note})");
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::with_edition;

    #[test]
    fn the_edition_of_the_shop_stays() {
        let shown = |title: &str, said, shop: &str| {
            with_edition(title.to_owned(), said, [shop].into_iter())
        };
        assert_eq!(shown("Tide", None, "Tide (Deluxe)"), "Tide (Deluxe)");
        assert_eq!(
            shown("Tide", Some("deluxe, explicit"), "TIDE (Deluxe)"),
            "Tide (Deluxe)"
        );
        assert_eq!(
            shown("Tide", Some("expanded edition"), "Tide (Deluxe Version)"),
            "Tide (expanded edition)"
        );
        assert_eq!(shown("Tide", None, "Tide (Remixes) - EP"), "Tide (Remixes)");
        for (title, shop) in [
            ("Tide", "Tide - Single"),
            ("Tide", "Tides (Deluxe)"),
            ("Tide (live)", "Tide (Deluxe)"),
        ] {
            assert_eq!(shown(title, None, shop), title);
        }
        assert_eq!(
            shown(
                "Tide (Someone remix)",
                None,
                "Tide (feat. Somebody) [Someone Remix]"
            ),
            "Tide (Someone remix) (feat. Somebody)"
        );
        assert_eq!(
            shown("Tide", None, "Tide (with Somebody) - Single"),
            "Tide (with Somebody)"
        );
        assert_eq!(
            shown("Tide (feat. Somebody)", None, "Tide (feat. Somebody)"),
            "Tide (feat. Somebody)"
        );
    }
}
