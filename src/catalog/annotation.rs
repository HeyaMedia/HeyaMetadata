//! MusicBrainz' notes are written with the signs of a wiki. Readers get the words alone.

/// Whether `word` names a record of MusicBrainz, as `artist:<id>` does.
fn names_record(word: &str) -> bool {
    word.split_once(':').is_some_and(|(kind, id)| {
        !kind.is_empty()
            && kind
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-' || b == b'_')
            && id.len() == 36
            && uuid::Uuid::try_parse(id).is_ok()
    })
}

/// Links lose their brackets: `[address|name]` becomes the name, `[address]` the address.
/// Other brackets are part of the text.
fn links(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('[') {
        let (before, link) = rest.split_at(start);
        out.push_str(before);
        let found = link[1..].find(']').and_then(|end| {
            let inside = &link[1..=end];
            let (target, name) = match inside.split_once('|') {
                Some((target, name)) => (target.trim(), Some(name.trim())),
                None => (inside.trim(), None),
            };
            let address = ["http://", "https://"]
                .iter()
                .any(|p| target.starts_with(p))
                && !target.contains(char::is_whitespace);
            let words = match name {
                _ if !address && !names_record(target) => return None,
                Some(name) if !name.is_empty() => name,
                // Nobody can read the ID of a record.
                _ if address => target,
                _ => "",
            };
            Some((words, end + 2))
        });
        match found {
            Some((words, length)) => {
                out.push_str(words);
                rest = &link[length..];
            }
            None => {
                out.push('[');
                rest = &link[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Bold and italics are pairs of two, three or five apostrophes on one line.
fn quotes(line: &str) -> String {
    let mut line = line.to_owned();
    for mark in ["'''''", "'''", "''"] {
        let mut from = 0;
        while let Some(start) = line[from..].find(mark).map(|at| at + from) {
            let inner = start + mark.len();
            let Some(end) = line[inner..].find(mark).map(|at| at + inner) else {
                break;
            };
            line.replace_range(end..end + mark.len(), "");
            line.replace_range(start..inner, "");
            from = end - mark.len();
        }
    }
    line
}

fn heading(line: &str) -> Option<&str> {
    let level = line.bytes().take_while(|b| *b == b'=').count();
    let marks = line.get(..level).filter(|_| (1..=3).contains(&level))?;
    let words = line[level..].strip_suffix(marks)?.trim();
    (!words.is_empty() && !words.starts_with('=') && !words.ends_with('=')).then_some(words)
}

/// A note without its markup. A text without any stays as it is.
pub(super) fn plain(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let words = line.trim();
        if words.len() >= 4 && words.bytes().all(|b| b == b'-') {
            continue;
        }
        let line = if let Some(words) = heading(words) {
            words.to_owned()
        } else if line.starts_with("    ") {
            // Items of a list stand four spaces in.
            match words.strip_prefix("* ") {
                Some(item) => format!("• {item}"),
                None => words.to_owned(),
            }
        } else {
            line.to_owned()
        };
        out.push(
            quotes(&links(&line))
                .replace("&#91;", "[")
                .replace("&#93;", "]"),
        );
    }
    out.join("\n").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn links_keep_their_name_or_address() {
        assert_eq!(
            plain("Played as '''[http://records.test/a.html|On a Tuesday]''' until 1991."),
            "Played as On a Tuesday until 1991."
        );
        assert_eq!(
            plain("See [https://records.test/b]."),
            "See https://records.test/b."
        );
        let id = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
        assert_eq!(
            plain(&format!("With [artist:{id}|Mira Vale].")),
            "With Mira Vale."
        );
        assert_eq!(plain(&format!("Same as [artist:{id}]")), "Same as");
    }

    #[test]
    fn bold_and_italics_lose_their_signs() {
        assert_eq!(
            plain("'''Bold''', ''leaning'' and '''''both'''''"),
            "Bold, leaning and both"
        );
        assert_eq!(plain("an ''open sign"), "an ''open sign");
    }

    #[test]
    fn headings_lines_and_lists_read_as_text() {
        assert_eq!(
            plain("== Members ==\r\n    * Mira Vale\r\n    * Orla Finch\r\n----\r\n    1. first"),
            "Members\n• Mira Vale\n• Orla Finch\n1. first"
        );
    }

    #[test]
    fn a_plain_text_stays_as_it_is() {
        for text in [
            "Rock 'n' Roll [Deluxe] in '92, a = b, [1] and [sic|so].\n\nSecond paragraph - with 5 * 3.",
            "Ænima’s “songs” [unfinished",
            "",
        ] {
            assert_eq!(plain(text), text);
        }
        assert_eq!(plain("&#91;live&#93;"), "[live]");
    }
}
