use super::{
    Basis, DiscographyItem, Row, Track, eastern,
    titles::{category, key, title, translation, variant},
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn guest(title: &str) -> Option<(&str, &str)> {
    let (main, suffix) = title.strip_suffix(')')?.rsplit_once(" (")?;
    let (label, name) = suffix.split_once(' ')?;
    (matches!(
        label.to_ascii_lowercase().as_str(),
        "feat" | "feat." | "ft." | "ft" | "featuring"
    ) && !name.trim().is_empty())
    .then_some((main, name))
}

// Symbol-only track names may be placeholders, so they never match.
pub(crate) fn track_name(name: &str) -> String {
    let name = key(guest(name).map_or(name, |g| g.0));
    if name.chars().any(char::is_alphanumeric) {
        name
    } else {
        String::new()
    }
}
// Only compare lists after the artist, album name and format have matched.
// Track titles alone never establish an entity or a recording identity.
pub(super) fn same_program(a: &[Track], b: &[Track]) -> bool {
    let n = a.len().min(b.len());
    if n < 3 || n * 4 < a.len().max(b.len()) * 3 {
        return false;
    }
    let mut matched = 0;
    for ((x, dx), (y, dy)) in a.iter().zip(b) {
        if !dx
            .zip(*dy)
            .is_some_and(|(x, y)| x > 0 && y > 0 && x.abs_diff(y) <= 5000)
        {
            continue;
        }
        let x = track_name(x);
        if !x.is_empty() && x == track_name(y) {
            matched += 1
        }
    }
    matched * 5 >= n * 4
}

fn matching_tracks(left: &Group, right: &Group) -> bool {
    left.iter()
        .filter_map(|c| c.row.sequence.as_deref())
        .take(6)
        .any(|a| {
            right
                .iter()
                .filter_map(|c| c.row.sequence.as_deref())
                .take(6)
                .any(|b| same_program(a, b))
        })
}

struct Candidate {
    row: Row,
    name: String,
    key: String,
    category: &'static str,
    special: bool,
    east: bool,
    /// Key of the Latin rendering a native title gives for itself.
    translation: Option<String>,
    evidence: Vec<Basis>,
}

impl Candidate {
    fn new(row: Row) -> Self {
        let l = &row.link;
        let (base, special) = title(&l.title);
        let name = base.to_owned();
        let mut category = category(l);
        // A store release without a type says by its songs what it is.
        if l.relation == "store_release" && l.release_type.is_none() && category == "albums" {
            category = match row.sequence.as_ref().map_or(0, |songs| songs.len()) {
                1..=3 => "singles",
                4..=6 => "eps",
                _ => category,
            };
        }
        let mut comparison = base;
        let mut split = None;
        if matches!(category, "singles" | "eps") {
            if let Some((main, _)) = guest(base) {
                comparison = main;
            }
            // Storefronts sometimes include the guest on side A of a split single.
            if let Some((a, b)) = comparison.split_once(" / ")
                && let Some((a, _)) = a.split_once(" with ")
            {
                split = Some(key(&format!("{a} / {b}")));
            }
        }
        Self {
            east: eastern(base),
            translation: translation(comparison)
                .filter(|note| guest(note).is_none() && variant(note).is_none())
                .map(key)
                .filter(|k| !k.is_empty()),
            evidence: Vec::new(),
            name,
            key: split.unwrap_or_else(|| key(comparison)),
            category,
            special,
            row,
        }
    }
    fn source(&self) -> &str {
        self.row.link.source.as_deref().unwrap_or("")
    }
    fn date(&self) -> &str {
        self.row.link.date.as_deref().unwrap_or("")
    }
    fn year(&self) -> Option<&str> {
        self.date()
            .get(..4)
            .filter(|s| s.bytes().all(|c| c.is_ascii_digit()))
    }
    fn format(&self) -> &'static str {
        // Soundtrack and remix describe the contents. A MusicBrainz
        // single still matches the store single with that title.
        if self.category != "live" {
            match self.row.link.release_type.as_deref() {
                Some("Single" | "EP") => return "short",
                Some("Album") => return "album",
                _ => {}
            }
        }
        match self.category {
            "singles" | "eps" => "short",
            "live" => "live",
            "collections" => "collections",
            "remixes" => "remixes",
            _ => "album",
        }
    }
    fn aliases(&self) -> impl Iterator<Item = &str> {
        self.row
            .link
            .titles
            .values()
            .chain(self.row.aliases.iter().flat_map(|a| a.iter()))
            .map(String::as_str)
    }
}

type Group = Vec<Candidate>;

// Explicit album identities and incompatible guests veto every heuristic,
// including later alias and cross-script passes.
fn compatible<'a>(items: impl Iterator<Item = &'a Candidate>) -> bool {
    let mut albums = BTreeSet::new();
    let mut guests = BTreeSet::new();
    for c in items {
        if let Some(id) = c.row.parent.or_else(|| {
            (c.row.link.relation == "release_group")
                .then_some(c.row.link.entity_id)
                .flatten()
        }) {
            albums.insert(id);
        }
        if let Some((_, name)) = guest(&c.name) {
            guests.insert(key(name));
        }
        if albums.len() > 1 || guests.len() > 1 {
            return false;
        }
    }
    true
}

// UPC-A is the leading-zero form of an EAN-13. A barcode is corroboration
// within an artist/title/format bucket, never a global album identifier.
fn product_code(code: &str) -> Option<String> {
    if !matches!(code.len(), 12 | 13)
        || !code.bytes().all(|c| c.is_ascii_digit())
        || code.bytes().all(|c| c == b'0')
    {
        return None;
    }
    let sum: u32 = code
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, c)| u32::from(c - b'0') * if i % 2 == 0 { 1 } else { 3 })
        .sum();
    sum.is_multiple_of(10).then(|| format!("{code:0>13}"))
}

fn score(basis: Basis) -> u8 {
    match basis {
        Basis::SharedIdentity | Basis::AlbumLink | Basis::OperatorReview => 100,
        Basis::TrackSequence => 95,
        Basis::ProductCode => 92,
        Basis::LocalizedAlias => 88,
        Basis::CorroboratedYear => 83,
        Basis::TitleAndYear => 80,
        Basis::EditionLabel => 75,
        Basis::CrossScriptDate => 65,
    }
}

fn release(mut items: Group) -> DiscographyItem {
    let category = items
        .iter()
        .min_by_key(|c| {
            (
                c.row.parent.is_some(),
                c.source() != "musicbrainz",
                c.category == "albums",
                c.category == "singles",
            )
        })
        .unwrap()
        .category
        .into();
    // Display in the locale of the storefront, retaining the native spelling.
    let display = items
        .iter()
        .min_by_key(|c| {
            (
                c.row.parent.is_some(),
                c.east,
                c.special,
                c.source() != "musicbrainz",
                c.source() != "apple",
                c.date(),
            )
        })
        .unwrap();
    let title = display.name.clone();
    let date = display.row.link.date.clone();
    let aliases: BTreeSet<_> = items
        .iter()
        .flat_map(|c| std::iter::once(c.name.as_str()).chain(c.aliases()))
        .filter(|s| !s.is_empty() && *s != title)
        .map(str::to_owned)
        .collect();
    items.sort_by_key(|c| {
        (
            c.row.parent.is_some(),
            c.special,
            !c.row.tracks,
            c.east,
            c.source() != "apple",
            c.source() != "deezer",
            c.row.link.entity_id,
        )
    });
    DiscographyItem {
        confidence: items
            .iter()
            .flat_map(|c| c.evidence.iter().copied())
            .map(score)
            .min(),
        title,
        category,
        date,
        aliases: aliases.into_iter().collect(),
        grouped_by: items
            .iter()
            .flat_map(|item| item.evidence.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        track_lists: items
            .iter()
            .filter(|c| c.row.tracks)
            .filter_map(|c| c.row.link.entity_id)
            .collect(),
        versions: items.into_iter().map(|c| c.row.link.0).collect(),
    }
}

// Index unique matches first. Do not join transitive chains of weak evidence
// or pick whichever of two similarly named albums happened to arrive first.
fn pair_unique(groups: &mut [Group], pairs: BTreeSet<(usize, usize)>, basis: Basis) {
    let mut degrees = vec![0; groups.len()];
    for &(a, b) in &pairs {
        degrees[a] += 1;
        degrees[b] += 1;
    }
    for (a, b) in pairs {
        if degrees[a] == 1 && degrees[b] == 1 && compatible(groups[a].iter().chain(&groups[b])) {
            let other = std::mem::take(&mut groups[b]);
            groups[a][0].evidence.push(basis);
            groups[a].extend(other);
        }
    }
}

fn pair(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}

pub(super) fn group(rows: Vec<Row>) -> Vec<DiscographyItem> {
    let mut identities = BTreeMap::<Uuid, Group>::new();
    let mut reviewed = BTreeMap::<Uuid, Group>::new();
    let pinned = rows
        .iter()
        .filter(|r| r.reviewed.is_some())
        .filter_map(|r| r.link.entity_id)
        .collect::<BTreeSet<_>>();
    for mut row in rows {
        if let Some(bucket) = row.reviewed {
            let mut item = Candidate::new(row);
            item.evidence.push(Basis::OperatorReview);
            reviewed.entry(bucket).or_default().push(item);
        } else {
            row.parent = row.parent.filter(|id| !pinned.contains(id));
            if let Some(id) = row.parent.or(row.link.entity_id) {
                identities.entry(id).or_default().push(Candidate::new(row));
            }
        }
    }
    let mut by_title = BTreeMap::<_, Vec<Group>>::new();
    for (id, mut entries) in identities {
        entries.sort_by_key(|e| (e.row.parent.is_some(), e.special));
        if entries.len() > 1 {
            let basis = if entries.iter().any(|e| e.row.parent.is_some()) {
                Basis::AlbumLink
            } else {
                Basis::SharedIdentity
            };
            entries[0].evidence.push(basis);
        }
        let c = &entries[0];
        let separate = (c.key.is_empty() || c.year().is_none()).then_some(id);
        by_title
            .entry((
                c.format(),
                c.key.clone(),
                c.year().map(str::to_owned),
                separate,
            ))
            .or_default()
            .push(entries);
    }
    let mut groups = Vec::new();
    for bucket in by_title.into_values() {
        // Two independent MusicBrainz groups or two editions classified as
        // different formats by the same provider are ambiguous.
        let mut types = BTreeMap::new();
        let conflicting = !compatible(bucket.iter().flatten())
            || bucket.iter().flatten().any(|c| {
                types
                    .insert(c.source(), c.category)
                    .is_some_and(|prev| prev != c.category)
            });
        if conflicting {
            groups.extend(bucket)
        } else {
            let multiple = bucket.len() > 1;
            let mut members: Group = bucket.into_iter().flatten().collect();
            if multiple {
                members[0].evidence.push(Basis::TitleAndYear);
                if members.iter().any(|m| m.special) {
                    members[0].evidence.push(Basis::EditionLabel);
                }
            }
            groups.push(members)
        }
    }

    // A standard edition and multiple remasters may all have different
    // storefront dates. Require a single original across years.
    let mut names = BTreeMap::<_, BTreeSet<usize>>::new();
    for (i, g) in groups.iter().enumerate() {
        for c in g {
            if !c.key.is_empty() && c.row.parent.is_none() {
                names
                    .entry((c.format(), c.key.clone()))
                    .or_default()
                    .insert(i);
            }
        }
    }
    for ids in names.values().filter(|ids| ids.len() > 1) {
        if !compatible(ids.iter().flat_map(|&i| &groups[i])) {
            continue;
        }
        let originals: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&i| {
                groups[i].iter().any(|c| {
                    c.row.parent.is_none() && (!c.special || c.row.link.relation == "release_group")
                })
            })
            .collect();
        let mut basis = if originals.len() > 1 {
            Basis::CorroboratedYear
        } else {
            Basis::EditionLabel
        };
        let mut anchor = match originals.as_slice() {
            [one] => Some(*one),
            // Some catalogues contain only labelled reissues.
            [] => ids.first().copied(),
            // A third provider can list the digital date of an album
            // whose original year is corroborated by two other sources.
            [a, b] if groups[*a][0].format() == "album" => {
                let sources = |i: usize| {
                    groups[i]
                        .iter()
                        .filter(|c| c.row.parent.is_none())
                        .map(Candidate::source)
                        .collect::<BTreeSet<_>>()
                };
                let left = sources(*a);
                let right = sources(*b);
                if left.is_disjoint(&right)
                    && left.len() != right.len()
                    && left.len().max(right.len()) >= 2
                {
                    Some(if left.len() > right.len() { *a } else { *b })
                } else {
                    None
                }
            }
            _ => None,
        };
        if anchor.is_none() && originals.len() == 2 && ids.len() == 2 {
            let codes = |i: usize| {
                groups[i]
                    .iter()
                    .filter_map(|c| product_code(c.row.barcode.as_deref()?))
                    .collect::<BTreeSet<_>>()
            };
            let (a, b) = (originals[0], originals[1]);
            let left = codes(a);
            let right = codes(b);
            if left.len() == 1 && left == right {
                anchor = Some(a);
                basis = Basis::ProductCode;
            }
        }
        if anchor.is_none()
            && (2..=6).contains(&originals.len())
            && originals
                .iter()
                .filter(|&&i| {
                    groups[i]
                        .iter()
                        .any(|c| c.row.link.relation == "release_group")
                })
                .count()
                < 2
        {
            basis = Basis::TrackSequence;
            anchor = originals.iter().copied().find(|&i| {
                originals
                    .iter()
                    .all(|&j| j == i || matching_tracks(&groups[i], &groups[j]))
            });
        }
        if let Some(anchor) = anchor {
            for &i in ids {
                if i != anchor {
                    let versions = std::mem::take(&mut groups[i]);
                    if !versions.is_empty() {
                        groups[anchor][0].evidence.push(basis);
                        groups[anchor].extend(versions);
                    }
                }
            }
        }
    }

    // An explicit localized alias can match a differently spelled title.
    let mut pairs = BTreeSet::new();
    for (i, g) in groups.iter().enumerate() {
        for c in g {
            for k in c.aliases().map(key) {
                if let Some(ids) = names.get(&(c.format(), k))
                    && ids.len() <= 2
                {
                    for &j in ids {
                        if i != j
                            && c.year().is_some()
                            && groups[j].first().is_some_and(|v| v.year() == c.year())
                            && !groups[j]
                                .iter()
                                .any(|b| b.source() == "musicbrainz" && c.source() == "musicbrainz")
                        {
                            pairs.insert(pair(i, j));
                        }
                    }
                }
            }
        }
    }
    pair_unique(&mut groups, pairs, Basis::LocalizedAlias);
    let pairs = translations(&groups);
    pair_unique(&mut groups, pairs, Basis::LocalizedAlias);
    same_product(&mut groups);
    cross_script(&mut groups);
    adopt(&mut groups);

    let mut result: Vec<_> = groups
        .into_iter()
        .chain(reviewed.into_values())
        .filter(|g| !g.is_empty())
        .map(release)
        .collect();
    // ISO dates retain provider precision (year, month or day).
    result.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.title.cmp(&b.title)));
    result
}

impl Candidate {
    /// Album, single or EP, where the record, the name or the songs tell it.
    fn kind(&self) -> Option<&'static str> {
        match self.row.link.release_type.as_deref() {
            Some(kind) if kind.eq_ignore_ascii_case("single") => return Some("single"),
            Some(kind) if kind.eq_ignore_ascii_case("ep") => return Some("ep"),
            Some(kind) if kind.eq_ignore_ascii_case("album") => return Some("album"),
            _ => {}
        }
        let role = self.row.link.role.as_deref().unwrap_or("");
        match self.category {
            "singles" => Some("single"),
            "eps" => Some("ep"),
            _ if role.eq_ignore_ascii_case("album") => Some("album"),
            _ if self.row.sequence.as_ref().is_some_and(|s| s.len() > 6) => Some("album"),
            _ => None,
        }
    }
}

// A store's release that belongs to no release group goes under the artist's
// group of its name, when the years are at most one apart. It never goes under
// a group of another kind: a title song's single does not vanish into its
// album. Where several groups remain, it takes the one of its own kind, or
// stays by itself. This groups what is shown; no release is changed.
fn adopt(groups: &mut [Group]) {
    let of_group = |c: &Candidate| c.row.link.relation == "release_group" || c.row.parent.is_some();
    let year = |c: &Candidate| c.year().and_then(|year| year.parse::<i32>().ok());
    let mut named = BTreeMap::<String, BTreeSet<usize>>::new();
    for (i, group) in groups.iter().enumerate() {
        if group.iter().any(of_group) {
            for c in group.iter().filter(|c| !c.key.is_empty()) {
                named.entry(c.key.clone()).or_default().insert(i);
            }
        }
    }
    for i in 0..groups.len() {
        let alone = &groups[i];
        if alone.is_empty()
            || alone
                .iter()
                .any(|c| of_group(c) || c.row.link.relation != "store_release")
        {
            continue;
        }
        let years: Vec<i32> = alone.iter().filter_map(year).collect();
        let near: Vec<usize> = alone
            .iter()
            .filter_map(|c| named.get(&c.key))
            .flatten()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|&j| {
                groups[j]
                    .iter()
                    .filter_map(year)
                    .any(|other| years.iter().any(|mine| mine.abs_diff(other) <= 1))
                    && compatible(groups[j].iter().chain(&groups[i]))
            })
            .collect();
        let mine = groups[i].iter().find_map(Candidate::kind);
        let theirs = |j: usize| {
            groups[j]
                .iter()
                .filter(|c| of_group(c))
                .find_map(Candidate::kind)
        };
        let mut fits: Vec<usize> = near
            .into_iter()
            .filter(|&j| mine.is_none() || theirs(j).is_none() || theirs(j) == mine)
            .collect();
        if fits.len() > 1 {
            fits.retain(|&j| mine.is_some() && theirs(j) == mine);
        }
        let chosen = fits.first().copied().filter(|_| fits.len() == 1);
        if let Some(j) = chosen {
            let releases = std::mem::take(&mut groups[i]);
            groups[j][0].evidence.push(Basis::TitleAndYear);
            groups[j].extend(releases);
        }
    }
}

// A store writes a title in Latin letters, or adds the name of an edition,
// where MusicBrainz has the native one. Within one artist, a product code on
// both says that they are one album, whatever each calls it. A code that two
// release groups carry says nothing.
fn same_product(groups: &mut [Group]) {
    let of_group = |c: &Candidate| c.row.link.relation == "release_group" || c.row.parent.is_some();
    let mut carried = BTreeMap::<String, BTreeSet<usize>>::new();
    for (i, group) in groups.iter().enumerate() {
        for c in group {
            if let Some(code) = c.row.barcode.as_deref().and_then(product_code) {
                carried.entry(code).or_default().insert(i);
            }
        }
    }
    let anchors: Vec<bool> = groups.iter().map(|g| g.iter().any(of_group)).collect();
    // By store release, the release groups and the store releases with its codes.
    let mut wanted = BTreeMap::<usize, [BTreeSet<usize>; 2]>::new();
    for ids in carried.values() {
        for &i in ids.iter().filter(|&&i| !anchors[i]) {
            let found = wanted.entry(i).or_default();
            for &j in ids.iter().filter(|&&j| j != i) {
                found[usize::from(!anchors[j])].insert(j);
            }
        }
    }
    let mut pairs = BTreeSet::new();
    for (i, [albums, others]) in wanted {
        let mut found = albums.iter();
        match (found.next(), found.next()) {
            (Some(&j), None) if compatible(groups[i].iter().chain(&groups[j])) => {
                let releases = std::mem::take(&mut groups[i]);
                groups[j][0].evidence.push(Basis::ProductCode);
                groups[j].extend(releases);
            }
            (None, _) => pairs.extend(others.into_iter().map(|j| pair(i, j))),
            _ => {}
        }
    }
    pair_unique(groups, pairs, Basis::ProductCode);
}

// A native title that spells out its translation is title evidence, so one
// source suffices. Still require the same day and format as the counterpart.
fn translations(groups: &[Group]) -> BTreeSet<(usize, usize)> {
    let mut titles = BTreeMap::<_, BTreeSet<usize>>::new();
    for (i, g) in groups.iter().enumerate() {
        for c in g.iter().filter(|c| c.date().len() == 10) {
            titles
                .entry((c.format(), c.key.as_str(), c.date()))
                .or_default()
                .insert(i);
        }
    }
    let mut pairs = BTreeSet::new();
    for (i, g) in groups.iter().enumerate() {
        for c in g {
            let Some(name) = c.translation.as_deref() else {
                continue;
            };
            for &j in titles
                .get(&(c.format(), name, c.date()))
                .into_iter()
                .flatten()
            {
                if i != j {
                    pairs.insert(pair(i, j));
                }
            }
        }
    }
    pairs
}

// Guard translated titles with mutually unique, complete dates, release
// format and independent providers. Never equate Latin accents with Japanese.
// Some storefronts date the same release a day apart across time zones.
fn cross_script(groups: &mut [Group]) {
    let mut days = BTreeMap::<_, BTreeSet<usize>>::new();
    for (i, g) in groups.iter().enumerate() {
        for c in g {
            let date = c.date();
            if date.len() != 10
                || !date.is_ascii()
                || date.as_bytes()[4] != b'-'
                || date.as_bytes()[7] != b'-'
            {
                continue;
            }
            let Ok(day) = date[8..].parse::<u8>() else {
                continue;
            };
            if !(1..=31).contains(&day) {
                continue;
            }
            let lower = c.name.to_ascii_lowercase();
            // The concert venue and year disambiguate simultaneous live albums.
            let concert = lower
                .split_once("(live at ")
                .map(|(_, location)| key(location));
            let format = match c.category {
                "eps" | "singles" => c.category,
                _ => c.format(),
            };
            let index = (date[..7].to_string(), format, concert, variant(&c.name));
            days.entry((index.clone(), day)).or_default().insert(i);
            if c.source() == "deezer" {
                days.entry((index, day + 1)).or_default().insert(i);
            }
        }
    }
    let mut pairs = BTreeSet::new();
    let mut ambiguous = BTreeSet::new();
    for ids in days.into_values() {
        if ids.len() > 2 {
            ambiguous.extend(ids);
            continue;
        }
        let mut ids = ids.into_iter();
        let (Some(a), Some(b)) = (ids.next(), ids.next()) else {
            continue;
        };
        let left = &groups[a];
        let right = &groups[b];
        if left.iter().all(|l| {
            right
                .iter()
                .all(|r| l.source() != r.source() && l.east != r.east)
        }) && left.iter().any(|l| {
            right.iter().any(|r| {
                l.date() == r.date()
                    || matches!(
                        (l.source(), r.source()),
                        ("apple", "deezer") | ("deezer", "apple")
                    )
            })
        }) {
            pairs.insert((a, b));
        }
    }
    pairs.retain(|(a, b)| !ambiguous.contains(a) && !ambiguous.contains(b));
    pair_unique(groups, pairs, Basis::CrossScriptDate);
}
