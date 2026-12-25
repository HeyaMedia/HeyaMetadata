//! Last.fm keeps one page per artist name, so what it says can be of another
//! bearer of the name than the one it is asked for.

/// Whether a biography says of itself that it speaks of several that bear the
/// name. Only its opening is read, where such a page says so.
pub(super) fn names_several(text: &str) -> bool {
    static SEVERAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let count = r"(?:two|three|four|five|six|seven|eight|nine|ten|several|multiple|numerous|various|many|more\s+than\s+one|at\s?least\s+\w+|\d+)";
        let who = r"(?:artist|band|act|group|project|musician|rapper|singer|songwriter|composer|producer|dj|people|performer|duo|entit(?:y|ie))(?:'s|s)?";
        let named = r"(?:name|named|called|calling|titled|known\s+as|go\s+by|goes\s+by|going\s+by|using|use|perform\s+under)";
        regex::Regex::new(&format!(
            r"(?ix)
            # A numbered list from the start, or right after an opening line.
            ^\W*(?:\(1\)|\[1\]|1\s*[\.\)\-:])\s
            | [:/]\s*(?:\(1\)|\[1\]|1\s*[\.\)\-:])\s
            # Several of them, said before anything else.
            | ^\W*(?:there(?:'s|\s+are|\s+is)\W+)?(?:at\s?least\W+)?{count}\b\W+(?:\w+\W+){{0,3}}?
              (?:artists|bands|acts|groups|projects|musicians|rappers|singers|composers|producers|djs|performers|duos|entities)\b
              [^.]{{0,60}}?\b{named}\b
            | \b(?:name|named)\b[^.]{{0,40}}?\b(?:used|shared)\ by\b[^.]{{0,30}}?\b{count}\b
            | \b(?:name\ of|may\ refer\ to)\ {count}\b
            | ^\W*there(?:'s|\ are|\ is|\ have\ been|\ were|\ may\ be)\ {count}\b[^.]{{0,50}}?\b{who}"
        ))
        .expect("a fixed pattern")
    });
    let opening: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(220)
        .collect();
    SEVERAL.is_match(&opening)
}

#[cfg(test)]
mod tests {
    use super::names_several;

    #[test]
    fn a_page_of_several_says_so_at_its_start() {
        for text in [
            "There are at least two artists named Example. 1) A duo",
            "There is more than one artist with this name: 1. Example is",
            "There are two singers named E.X. 1) Ex Ample (born 1949)",
            "Example is a name of at least three artists: / [1] A band",
            "Example a name used by at least 30 different artists",
            "1) Example were a duo from London.",
            "Example may refer to at least two groups 1. Example is",
            "There may be 4 descriptions of Example: 1. An early duo",
            "There's at least 12 artists using the name Example.",
            "At least six groups and one solo artist have gone by this name.",
            "Multiple artists exist under this name. Eight are named below.",
        ] {
            assert!(names_several(text), "{text}");
        }
        for text in [
            "Example (1) are an electronic production group from Liverpool.",
            "Example is a duo of two producers from Berlin, formed in 2001.",
            "There are few bands as loud as Example.",
            "Born in 1. of May, Example released 2 albums with his band.",
            "Example's first name was never used by the press.",
            "Example are a trio of three producers known as Ex, Am and Ple.",
            "Formed in 2004, the four musicians called themselves Example.",
        ] {
            assert!(!names_several(text), "{text}");
        }
    }
}
