use super::Link;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use wana_kana::ConvertJapanese;
pub fn eastern(s: &str) -> bool {
    s.chars().any(
        |c| matches!(c,'\u{3040}'..='\u{30ff}'|'\u{3400}'..='\u{9fff}'|'\u{ac00}'..='\u{d7af}'),
    )
}

// Kana and Hangul are spelled phonetically, so a storefront romanization
// can share the key. Kanji have no single reading and stay as written.
pub(crate) fn key(s: &str) -> String {
    let normalized: String = s.nfkc().collect();
    let normalized = if eastern(&normalized) {
        hangul(&normalized).as_str().to_romaji()
    } else {
        normalized
    };
    // "I & II" must not become "III", while "Love & Theft" is "Love and Theft".
    let words: String = normalized
        .replace('&', " and ")
        .to_lowercase()
        .chars()
        .map(latin)
        .collect();
    let key: String = words
        .split(|c: char| !c.is_alphanumeric())
        .map(|w| match w {
            "volume" => "vol",
            "part" => "pt",
            w => w,
        })
        .collect();
    // Symbols such as "+" or "÷" are the whole title, not punctuation.
    if key.is_empty() {
        return words.chars().filter(|c| !c.is_whitespace()).collect();
    }
    key
}

// Fold accents on Latin letters only. Marks in other scripts carry vowels.
fn latin(c: char) -> char {
    if c.is_ascii() {
        return c;
    }
    let mut parts = std::iter::once(c).nfd();
    match parts.next() {
        Some(base) if base.is_ascii_alphabetic() && parts.all(is_combining_mark) => base,
        _ => c,
    }
}

// Revised Romanization, including liaison, nasalization and the doubled L,
// which official Latin titles usually follow ("감사합니다", "Gamsahamnida").
fn hangul(s: &str) -> String {
    const LEAD: [&str; 19] = [
        "g", "kk", "n", "d", "tt", "r", "m", "b", "pp", "s", "ss", "", "j", "jj", "ch", "k", "t",
        "p", "h",
    ];
    const VOWEL: [&str; 21] = [
        "a", "ae", "ya", "yae", "eo", "e", "yeo", "ye", "o", "wa", "wae", "oe", "yo", "u", "wo",
        "we", "wi", "yu", "eu", "ui", "i",
    ];
    const TAIL: [&str; 28] = [
        "", "k", "k", "k", "n", "n", "n", "t", "l", "k", "m", "l", "l", "l", "p", "l", "m", "p",
        "p", "t", "t", "ng", "t", "t", "k", "t", "p", "t",
    ];
    // A final consonant before a silent ㅇ is pronounced as the next initial.
    const CARRIED: [&str; 28] = [
        "", "g", "kk", "ks", "n", "nj", "n", "d", "r", "lg", "lm", "lb", "ls", "lt", "lp", "r",
        "m", "b", "ps", "s", "ss", "ng", "j", "ch", "k", "t", "p", "",
    ];
    let syllable = |c: char| {
        let n = u32::from(c).checked_sub(0xac00).filter(|n| *n < 11172)? as usize;
        Some((n / 588, n % 588 / 28, n % 28))
    };
    let boundary = |tail: usize, lead: usize| -> (&'static str, &'static str) {
        let class = match tail {
            1 | 2 | 3 | 9 | 24 => "ng",
            7 | 19 | 20 | 22 | 23 | 25 | 27 => "n",
            14 | 17 | 18 | 26 => "m",
            _ => "",
        };
        match (tail, lead) {
            (0, _) => ("", LEAD[lead]),
            (_, 11) => ("", CARRIED[tail]),
            (4 | 8, 5) | (8, 2) => ("l", "l"),
            (16 | 21, 5) => (TAIL[tail], "n"),
            (_, 5) if !class.is_empty() => (class, "n"),
            (_, 2 | 6) if !class.is_empty() => (class, LEAD[lead]),
            _ => (TAIL[tail], LEAD[lead]),
        }
    };
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut lead = None;
    for (i, &c) in chars.iter().enumerate() {
        let Some((initial, vowel, tail)) = syllable(c) else {
            lead = None;
            out.push(c);
            continue;
        };
        out.push_str(lead.take().unwrap_or(LEAD[initial]));
        out.push_str(VOWEL[vowel]);
        match chars.get(i + 1).copied().and_then(syllable) {
            Some((next, _, _)) => {
                let (end, start) = boundary(tail, next);
                out.push_str(end);
                lead = Some(start);
            }
            None => out.push_str(TAIL[tail]),
        }
    }
    out
}

fn qualifier(note: &str) -> bool {
    let note = note.trim().to_ascii_lowercase();
    let mut words = note.split_whitespace().collect::<Vec<_>>();
    let year_label = words
        .first()
        .is_some_and(|w| w.len() == 4 && w.bytes().all(|c| c.is_ascii_digit()));
    words.retain(|w| !(w.len() == 4 && w.bytes().all(|c| c.is_ascii_digit())));
    let note = words.join(" ");
    matches!(
        note.as_str(),
        "all video version"
            | "video deluxe"
            | "deluxe"
            | "deluxe edition"
            | "deluxe version"
            | "super deluxe"
            | "super deluxe edition"
            | "expanded"
            | "expanded edition"
            | "expanded version"
            | "standard edition"
            | "standard version"
            | "special edition"
            | "limited edition"
            | "bonus track version"
            | "bonus tracks"
            | "remaster"
            | "remastered"
            | "remastered edition"
            | "remastered version"
            | "anniversary edition"
            | "reissue"
            | "初回限定盤"
            | "通常盤"
    ) || (year_label && matches!(note.as_str(), "mix" | "remix & remaster"))
        || (note.starts_with(|c: char| c.is_ascii_digit())
            && note.ends_with(" anniversary edition"))
        || retail(&note)
}

// Retail descriptors ("Japan Tour Edition", "Regular ver."), lettered
// Japanese pressings ("初回生産限定盤A", "Type-B") and disc numbers. Named
// editions ("Rave Edition"), language versions and mixes remain separate.
fn retail(note: &str) -> bool {
    let pressing = note.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == ' ' || c == '-');
    if pressing.chars().count() > 1
        && pressing.ends_with('盤')
        && pressing
            .chars()
            .all(|c| "初回通常完全期間数量生産限定仕様盤".contains(c))
    {
        return true;
    }
    let mut words: Vec<_> = note
        .split(|c: char| c.is_whitespace() || c == '-')
        .map(|w| w.trim_end_matches('.'))
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() > 1
        && words
            .last()
            .is_some_and(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_alphabetic())
    {
        words.pop();
        if words.last() == Some(&"type") {
            words.pop();
            if words.is_empty() {
                return true;
            }
        }
    }
    let descriptor = |w: &&str| {
        matches!(
            *w,
            "deluxe"
                | "super"
                | "special"
                | "limited"
                | "expanded"
                | "standard"
                | "regular"
                | "premium"
                | "platinum"
                | "complete"
                | "collector's"
                | "collectors"
                | "first"
                | "press"
                | "bonus"
                | "track"
                | "tracks"
                | "anniversary"
                | "remastered"
                | "international"
                | "exclusive"
        ) || (w.len() > 2
            && w.starts_with(|c: char| c.is_ascii_digit())
            && ["st", "nd", "rd", "th"].iter().any(|s| w.ends_with(s)))
    };
    // Regions and retailers name editions, while "Japanese Version" is sung.
    let region = |w: &&str| {
        matches!(
            *w,
            "japan" | "japanese" | "european" | "itunes" | "amazon" | "walmart" | "target"
        )
    };
    let content = |w: &&str| {
        matches!(
            *w,
            "remix"
                | "remixes"
                | "remixed"
                | "mix"
                | "mixes"
                | "live"
                | "acoustic"
                | "instrumental"
                | "instrumentals"
                | "karaoke"
                | "demos"
                | "sessions"
                | "unplugged"
                | "orchestral"
                | "reimagined"
                | "commentary"
                | "drumless"
                | "rave"
        )
    };
    match words.as_slice() {
        ["clean" | "explicit" | "edited"] | ["clean" | "explicit" | "edited", "version"] => true,
        ["disc" | "cd", n] => n.len() <= 2 && n.bytes().all(|c| c.is_ascii_digit()),
        [rest @ .., "tour", "edition"] => !rest.iter().any(content),
        // "Deluxe" marks a retail edition even under a name ("Triple Chucks Deluxe").
        [rest @ .., "deluxe"] | [rest @ .., "deluxe", "edition" | "version"] => {
            !rest.iter().any(content)
        }
        [rest @ .., "edition"] if !rest.is_empty() => {
            rest.iter().all(|w| descriptor(w) || region(w))
        }
        [rest @ .., "version" | "ver"] if !rest.is_empty() => rest.iter().all(descriptor),
        _ => false,
    }
}

// A different recording of the same song, named in Latin, kana, Hangul or
// Chinese. A concert must be marked, so "Live Forever" is not a variant.
pub(crate) fn variant(title: &str) -> Option<&'static str> {
    let lower = title.to_lowercase();
    let any = |names: &[&str]| names.iter().any(|n| lower.contains(n));
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let word = |names: &[&str]| words.iter().any(|w| names.contains(w));
    if any(&["mix", "ミックス", "믹스", "混音"]) {
        Some("mix")
    } else if any(&[
        "(live",
        "[live",
        "（live",
        "- live",
        "live at ",
        "live in ",
        "live from ",
        "ライブ",
        "라이브",
        "现场",
    ]) {
        Some("live")
    } else if word(&["instrumental", "instrumentals", "inst", "karaoke"])
        || any(&["off vocal", "インスト", "カラオケ", "伴奏"])
    {
        Some("instrumental")
    } else if word(&["acoustic"]) || any(&["アコースティック", "어쿠스틱"]) {
        Some("acoustic")
    } else if word(&["slowed", "nightcore"]) || any(&["sped up", "sped-up"]) {
        Some("tempo")
    } else if word(&["edit"]) || any(&["tv size", "tv ver", "tvサイズ"]) {
        Some("edit")
    } else {
        None
    }
}

// A native title followed by its own Latin rendering, as in
// "マスカレード ~Masquerade~" or "미친거 아니야? (GO CRAZY!)". The head must be
// entirely eastern script, so "FLOW THE COVER 〜NARUTO縛り〜" is a subtitle and
// "Song (中文版)" is a language version of "Song", not its translation.
pub(super) fn translation(s: &str) -> Option<&str> {
    let s = s.trim();
    let last = s.chars().last()?;
    let open = match last {
        ')' => '(',
        ']' => '[',
        '）' => '（',
        '~' | '～' | '〜' | '-' => last,
        _ => return s.rsplit_once(" - ").and_then(|(h, n)| native(h, n)),
    };
    let (head, note) = s.strip_suffix(last)?.rsplit_once(open)?;
    native(head, note)
}

fn native<'a>(head: &str, note: &'a str) -> Option<&'a str> {
    let (head, note) = (head.trim(), note.trim());
    (eastern(head)
        && !head.chars().any(|c| c.is_ascii_alphabetic())
        && !eastern(note)
        && note.chars().any(|c| c.is_ascii_alphabetic()))
    .then_some(note)
}

// The last dash or colon, or an unbracketed "Album Deluxe Edition".
fn trailing(base: &str) -> Option<(&str, &str)> {
    let lower = base.to_ascii_lowercase();
    [" - ", " – ", ": "]
        .iter()
        .filter_map(|sep| base.rsplit_once(sep))
        .max_by_key(|(head, _)| head.len())
        .or_else(|| {
            let at = lower
                .rfind(" super deluxe")
                .or_else(|| lower.rfind(" deluxe"))?;
            Some((&base[..at], &base[at + 1..]))
        })
}

// Only remove labelled commercial variants. A subtitle, concert location,
// remix name or an unrecognised parenthetical is part of the title.
pub(super) fn title(s: &str) -> (&str, bool) {
    let mut base = s.trim();
    let mut special = false;
    for _ in 0..6 {
        let suffix = base
            .rsplit_once(" - ")
            .filter(|(_, end)| matches!(end.to_ascii_lowercase().as_str(), "single" | "ep"));
        if let Some((head, _)) = suffix.filter(|(head, _)| !head.trim().is_empty()) {
            base = head.trim_end();
            continue;
        }
        let bracket = match base.chars().last() {
            Some(')') => base.strip_suffix(')').and_then(|t| t.rsplit_once('(')),
            Some(']') => base.strip_suffix(']').and_then(|t| t.rsplit_once('[')),
            Some('）') => base.strip_suffix('）').and_then(|t| t.rsplit_once('（')),
            _ => trailing(base),
        };
        let Some((head, _)) =
            bracket.filter(|(head, note)| !head.trim().is_empty() && qualifier(note))
        else {
            break;
        };
        base = head.trim_end();
        special = true;
    }
    (base, special)
}

pub(super) fn category(link: &Link) -> &'static str {
    let role = link.role.as_deref().unwrap_or("").to_ascii_lowercase();
    let name = link.title.to_ascii_lowercase();
    if role == "single" || name.ends_with(" - single") {
        "singles"
    } else if role == "ep" || name.ends_with(" - ep") {
        "eps"
    } else if role.contains("live") || name.contains("(live at ") {
        "live"
    } else if role.contains("compilation") || role == "compile" || role == "collection" {
        "collections"
    } else if role.contains("remix") {
        "remixes"
    } else if role.contains("soundtrack") {
        "soundtracks"
    } else {
        "albums"
    }
}
