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

/// The last edition note of a shop's title, if the rest of it is `title`.
fn note_on<'a>(shop: &'a str, title: &str) -> Option<&'a str> {
    let mut rest = shop.trim();
    for kind in [" - Single", " - EP"] {
        rest = rest.strip_suffix(kind).unwrap_or(rest);
    }
    let mut note = None;
    while let Some(open) = match rest.chars().last() {
        Some(')') => rest.rfind('('),
        Some(']') => rest.rfind('['),
        _ => None,
    } {
        let inside = &rest[open + 1..rest.len() - 1];
        if note.is_none() && names_edition(inside) {
            note = Some(inside);
        }
        rest = rest[..open].trim_end();
    }
    note.filter(|_| !plain(title).is_empty() && plain(rest) == plain(title))
}

/// `title` with the edition that a shop's title of the same release names.
/// The words are those of `disambiguation` where it names an edition too.
pub(super) fn with_edition<'a>(
    title: String,
    disambiguation: Option<&str>,
    mut shops: impl Iterator<Item = &'a str>,
) -> String {
    if title.contains(['(', '[']) {
        return title;
    }
    let Some(shop) = shops.find_map(|shop| note_on(shop, &title)) else {
        return title;
    };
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
    format!("{title} ({note})")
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
            ("Tide", "Tide (feat. Somebody)"),
            ("Tide", "Tide - Single"),
            ("Tide", "Tides (Deluxe)"),
            ("Tide (live)", "Tide (Deluxe)"),
        ] {
            assert_eq!(shown(title, None, shop), title);
        }
    }
}
