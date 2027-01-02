use super::matching::same_program;
use super::*;
use std::collections::BTreeMap;
fn row(id: u128, source: &str, name: &str, date: &str, role: &str) -> Row {
    Row {
        link: Json(Link {
            title: name.into(),
            source: Some(source.into()),
            role: Some(role.into()),
            date: Some(date.into()),
            relation: if source == "musicbrainz" {
                "release_group"
            } else {
                "store_release"
            }
            .into(),
            entity_id: Some(Uuid::from_u128(id)),
            ..Default::default()
        }),
        aliases: None,
        parent: None,
        barcode: None,
        reviewed: None,
        tracks: false,
        sequence: None,
    }
}

#[test]
fn primary_format_and_localized_names_keep_store_editions_together() {
    let mut group_track = row(10, "musicbrainz", "新時代", "2022-06-08", "Soundtrack");
    group_track.link.release_type = Some("Single".into());
    group_track
        .link
        .titles
        .insert("en".into(), "New Genesis".into());
    let mut playlist = row(
        12,
        "musicbrainz",
        "Ready For My Show Playlist",
        "2024-02-06",
        "Compilation",
    );
    playlist.link.release_type = Some("Album".into());
    let mut remix = row(
        14,
        "musicbrainz",
        "Stay Gold (Jax Jones Remix)",
        "2025-08-15",
        "Remix",
    );
    remix.link.release_type = Some("Single".into());
    let mut zanmu = row(17, "musicbrainz", "残夢", "2024-07-09", "Album");
    zanmu.link.titles.insert("en".into(), "Zanmu".into());
    let groups = group(vec![
        group_track,
        row(11, "apple", "New Genesis - Single", "2022-06-08", "Album"),
        playlist,
        row(
            13,
            "apple",
            "Ready For My Show Playlist",
            "2024-02-06",
            "Album",
        ),
        remix,
        row(
            15,
            "deezer",
            "Stay Gold (Jax Jones remix)",
            "2025-08-15",
            "single",
        ),
        row(16, "deezer", "Stay Gold", "2025-08-15", "single"),
        zanmu,
        row(18, "apple", "Zanmu", "2024-07-10", "Album"),
        row(19, "deezer", "Zanmu", "2024-07-09", "album"),
    ]);
    assert_eq!(groups.len(), 5);
    for (name, category, count) in [
        ("New Genesis", "soundtracks", 2),
        ("Ready For My Show Playlist", "collections", 2),
        ("Stay Gold", "singles", 1),
        ("Zanmu", "albums", 3),
    ] {
        let album = groups.iter().find(|r| r.title == name).unwrap();
        assert_eq!(album.category, category);
        assert_eq!(album.versions.len(), count);
    }
    let album = groups.iter().find(|r| r.title == "Zanmu").unwrap();
    assert!(album.grouped_by.contains(&Basis::LocalizedAlias));
    assert!(album.aliases.contains(&"残夢".to_owned()));
}

#[test]
fn newest_first_respects_precision_title_ties_and_missing_dates() {
    let mut undated = row(1, "apple", "Unknown", "", "Album");
    undated.link.date = None;
    let records = group(vec![
        undated,
        row(2, "apple", "Earlier", "2024-12-31", "Album"),
        row(3, "apple", "Year only", "2025", "Album"),
        row(4, "apple", "January", "2025-01", "Album"),
        row(5, "apple", "Morning", "2025-01-08", "Album"),
        row(6, "apple", "Zebra", "2025-01-09", "Album"),
        row(7, "apple", "Alpha", "2025-01-09", "Album"),
    ]);
    assert_eq!(
        records.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
        [
            "Alpha",
            "Zebra",
            "Morning",
            "January",
            "Year only",
            "Earlier",
            "Unknown"
        ]
    );
}

#[test]
fn one_soundtrack_with_all_sources_and_versions() {
    let inputs = || {
        vec![
            row(
                1,
                "musicbrainz",
                "ウタの歌 ONE PIECE FILM RED",
                "2022-08-10",
                "Soundtrack",
            ),
            row(
                2,
                "apple",
                "UTA'S SONGS ONE PIECE FILM RED (All Video Version)",
                "2022-08-10",
                "Album",
            ),
            row(
                3,
                "deezer",
                "Uta’s Songs One Piece Film Red",
                "2022-08-09",
                "album",
            ),
            row(
                4,
                "apple",
                "UTA'S SONGS ONE PIECE FILM RED",
                "2022-08-10",
                "Album",
            ),
        ]
    };
    let result = group(inputs());
    assert_eq!(result.len(), 1);
    let album = &result[0];
    assert_eq!(album.category, "soundtracks");
    assert!(album.grouped_by.contains(&Basis::CrossScriptDate));
    assert!(album.grouped_by.contains(&Basis::EditionLabel));
    assert_eq!(album.title, "UTA'S SONGS ONE PIECE FILM RED");
    assert!(
        album
            .aliases
            .contains(&"ウタの歌 ONE PIECE FILM RED".to_owned())
    );
    assert_eq!(album.versions.len(), 4);
    assert_eq!(album.versions[0].entity_id, Some(Uuid::from_u128(4)));
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        serde_json::to_value(group(inputs().into_iter().rev().collect())).unwrap()
    );
}

#[test]
fn fullwidth_kana_and_localized_aliases_support_incomplete_dates() {
    let mut recording = row(3, "musicbrainz", "初夏", "2024", "Single");
    recording.aliases = Some(Json(vec!["Shoka".into()]));
    let result = group(vec![
        row(1, "apple", "Gira Gira - Single", "2021", "Album"),
        row(2, "musicbrainz", "ｷﾞﾗｷﾞﾗ", "2021", "Single"),
        recording,
        row(4, "deezer", "Shoka", "2024-10-13", "single"),
    ]);
    assert_eq!(result.len(), 2);
    assert!(result.iter().all(|album| album.versions.len() == 2));
}

#[test]
fn differing_years_need_corroborating_tracks() {
    let mut original = row(1, "apple", "Love", "2006", "Album");
    let mut reissue = row(2, "deezer", "Love", "2016", "Album");
    let tracks = |offset: i64| {
        Json(vec![
            ("Because".into(), Some(164000 + offset)),
            ("Get Back".into(), Some(125000 + offset)),
            ("Glass Onion".into(), Some(81000 + offset)),
        ])
    };
    original.sequence = Some(tracks(0));
    reissue.sequence = Some(tracks(600));
    assert!(!same_program(&tracks(0), &tracks(6000)));
    let albums = group(vec![original, reissue]);
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].grouped_by, [Basis::TrackSequence]);
}

#[test]
fn reissues_need_a_unique_base_across_years() {
    let result = group(vec![
        row(1, "musicbrainz", "Abbey Road", "1969", "Album"),
        row(2, "apple", "Abbey Road (2019 Mix)", "1969", "Album"),
        row(3, "deezer", "Abbey Road (2019 Mix)", "2019", "Album"),
        row(4, "deezer", "Abbey Road (Remastered 2009)", "2015", "Album"),
        row(
            5,
            "apple",
            "Abbey Road (Super Deluxe Edition) [2019 Remix & Remaster]",
            "1969",
            "Album",
        ),
    ]);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].versions.len(), 5);
    assert_eq!(
        group(vec![
            row(1, "apple", "Untitled", "1999", "Album"),
            row(2, "deezer", "Untitled", "2005", "Album"),
            row(3, "apple", "Untitled (Deluxe)", "2009", "Album")
        ])
        .len(),
        3
    );
}

#[test]
fn simultaneous_albums_do_not_absorb_ambiguous_translation() {
    let result = group(vec![
        row(1, "musicbrainz", "狂言", "2022-01-26", "Album"),
        row(2, "apple", "Kyougen", "2022-01-26", "Album"),
        row(3, "apple", "Other", "2022-01-26", "Album"),
        row(4, "apple", "Other (Live)", "2022-01-26", "Album"),
        row(5, "apple", "Other (Giga Remix)", "2022-01-26", "Album"),
        row(6, "apple", "Other - Single", "2022-01-26", "Album"),
        row(7, "deezer", "Other", "2021-01-26", "Album"),
        row(8, "apple", "Other (Part II)", "2022-01-26", "Album"),
    ]);
    assert_eq!(result.len(), 8);
}

#[test]
fn release_edges_override_dates_and_distinct_group_ids_stay_separate() {
    let mut pressing = row(3, "musicbrainz", "Localized title", "2019", "Album");
    pressing.parent = Some(Uuid::from_u128(1));
    pressing.link.relation = "editions".into();
    pressing.tracks = true;
    let result = group(vec![
        row(1, "musicbrainz", "Untitled", "2002", "Album"),
        row(2, "musicbrainz", "Untitled", "2002", "Album"),
        pressing,
    ]);
    assert_eq!(result.len(), 2);
    let album = result.iter().find(|r| !r.track_lists.is_empty()).unwrap();
    assert_eq!(album.versions.len(), 2);
    assert_eq!(album.versions[0].entity_id, Some(Uuid::from_u128(1)));
}

/// The artist scopes candidate retrieval. Expected album IDs are withheld from
/// the first pass, then supplied as control evidence on a second pass.
#[test]
fn legacy_edition_validation() {
    type Edition = (String, String, Option<String>);
    type Album = (String, Vec<Edition>, bool, u32);
    let bytes = include_bytes!("../../../tests/validation/editions.json.gz");
    let artists: Vec<Vec<Album>> =
        serde_json::from_reader(flate2::read::GzDecoder::new(&bytes[..])).unwrap();
    let mut totals = [0usize; 8];
    // Held out pairs whose titles differ in script: truth, joined, wrong.
    let mut scripts = [0usize; 3];
    let mut control_errors = 0;
    let mut errors = Vec::new();
    for artist in &artists {
        let mut rows = Vec::new();
        let mut truth = BTreeMap::new();
        let mut albums = BTreeMap::new();
        for (i, (role, editions, art, credits)) in artist.iter().enumerate() {
            totals[0] += 1;
            totals[1] += usize::from(!art);
            totals[2] += usize::from(*credits > 1);
            let countries = editions
                .iter()
                .filter_map(|e| e.2.as_ref())
                .collect::<BTreeSet<_>>();
            totals[3] += usize::from(countries.len() > 1);
            totals[4] += editions.len();
            totals[5] += editions.len() * (editions.len() - 1) / 2;
            let east = editions.iter().filter(|e| eastern(&e.0)).count();
            scripts[0] += east * (editions.len() - east);
            for (name, date, _) in editions {
                let id = (truth.len() + 1) as u128;
                let mut r = row(id, "musicbrainz", name, date, role);
                r.link.relation = "editions".into();
                let uid = Uuid::from_u128(id);
                albums.entry(i).or_insert(uid);
                truth.insert(uid, i);
                rows.push(r);
            }
        }
        let result = group(rows);
        let mut seen = BTreeSet::new();
        let mut control = Vec::new();
        for g in result {
            for (i, v) in g.versions.iter().enumerate() {
                let id = v.entity_id.unwrap();
                assert!(seen.insert(id));
                for other in &g.versions[..i] {
                    let matched = truth[&id] == truth[&other.entity_id.unwrap()];
                    totals[if matched { 6 } else { 7 }] += 1;
                    if eastern(&v.title) != eastern(&other.title) {
                        scripts[if matched { 1 } else { 2 }] += 1;
                    }
                    if !matched && errors.len() < 6 {
                        errors.push((
                            v.title.clone(),
                            v.date.clone(),
                            other.date.clone(),
                            g.grouped_by.clone(),
                        ));
                    }
                }
                control.push(Row {
                    link: Json(v.clone()),
                    parent: Some(albums[&truth[&id]]),
                    barcode: None,
                    aliases: None,
                    reviewed: None,
                    tracks: false,
                    sequence: None,
                });
            }
        }
        assert_eq!(seen.len(), truth.len());
        let known = group(control);
        control_errors += artist.len().abs_diff(known.len());
        if known.len() != artist.len() {
            continue;
        }
        for g in known {
            assert_eq!(
                g.versions
                    .iter()
                    .map(|l| truth[&l.entity_id.unwrap()])
                    .collect::<BTreeSet<_>>()
                    .len(),
                1
            );
        }
    }
    let [
        groups,
        missing_art,
        collabs,
        regional,
        editions,
        pairs,
        correct,
        wrong,
    ] = totals;
    println!(
        "Edition benchmark · {} artists, {groups} groups, {editions} editions, {collabs} collaborations, {regional} multi-country, {missing_art} groups without art",
        artists.len()
    );
    println!(
        "Withheld identities · {correct} true joins, {wrong} false joins, {} missed pairs · precision {:.2}% · recall {:.2}%",
        pairs - correct,
        100. * correct as f64 / (correct + wrong) as f64,
        100. * correct as f64 / pairs as f64
    );
    println!(
        "Cross-script pairs · {} of {} joined, {} false joins",
        scripts[1], scripts[0], scripts[2]
    );
    println!("Sample false joins {errors:?}");
    println!("Explicit album conflicts {control_errors}");
    assert_eq!(control_errors, 0);
    assert!(groups >= 5000 && pairs > 10000);
    assert!(
        correct >= 20987 && wrong <= 10,
        "blinded edition grouping regressed"
    );
    assert!(
        scripts[1] >= 40 && scripts[2] == 0,
        "cross-script edition grouping regressed"
    );
}

#[test]
fn collaborations_regional_editions_and_collections() {
    let single = |id, name| row(id, "apple", name, "2025-02-01", "Single");
    assert_eq!(
        group(vec![
            single(1, "Song (feat. Alice)"),
            single(2, "Song (ft. Bob)")
        ])
        .len(),
        2
    );
    assert_eq!(
        group(vec![
            single(1, "Song (ft. Alice)"),
            single(2, "Song (feat. Alice)")
        ])
        .len(),
        1
    );
    let mut a = row(1, "apple", "Songs", "2023-12-28", "Album");
    let mut b = row(2, "deezer", "Songs", "2024-01-02", "album");
    a.barcode = Some("036000291452".into());
    b.barcode = Some("0036000291452".into());
    let groups = group(vec![
        a,
        b,
        row(3, "musicbrainz", "Songs", "2019", "Compilation"),
    ]);
    assert_eq!(groups.len(), 2);
    assert!(
        groups
            .iter()
            .any(|g| g.confidence == Some(92) && g.grouped_by == [Basis::ProductCode])
    );
}

#[test]
fn keys_fold_spelling_but_keep_numerals_and_scripts_apart() {
    use super::titles::key;
    assert_ne!(key("Greatest Hits I & II"), key("Greatest Hits III"));
    assert_eq!(key("Love & Theft"), key("Love and Theft"));
    assert_eq!(key("Beyoncé"), key("BEYONCE"));
    assert_eq!(key("Musique, Vol. 1"), key("Musique Volume 1"));
    assert_eq!(key("Only One Flo, Pt. 1"), key("Only One Flo, Part 1"));
    assert_ne!(
        key("Classic Queen, Volume 1"),
        key("Classic Queen, Volume 2")
    );
    // Hangul follows Revised Romanization, including sound changes.
    for (hangul, latin) in [
        ("네모네모", "NEMONEMO"),
        ("감사합니다", "Gamsahamnida"),
        ("빨리", "Ppalli"),
        ("좋아", "Joa"),
        ("신라", "Silla"),
        ("독립", "Dongnip"),
        ("방탄소년단", "Bangtan Sonyeondan"),
    ] {
        assert_eq!(key(hangul), key(latin), "{hangul}");
    }
    // Marks are folded on Latin letters only.
    assert_eq!(key("ガ"), "ga");
    assert_eq!(key("й"), "й");
    assert_ne!(key("÷"), key("×"));
    assert!(key(" ").is_empty());
    let albums = group(vec![
        row(1, "apple", "Greatest Hits I & II", "1994", "Album"),
        row(2, "deezer", "Greatest Hits III", "1994", "album"),
        row(3, "apple", "÷", "2017-03-03", "Album"),
        row(4, "deezer", "÷ (Deluxe)", "2017-03-03", "album"),
        row(5, "deezer", "×", "2017-03-03", "album"),
    ]);
    assert_eq!(albums.len(), 4);
    assert!(
        albums
            .iter()
            .any(|a| a.title == "÷" && a.versions.len() == 2)
    );
}

#[test]
fn retail_labels_are_editions_but_named_versions_are_releases() {
    use super::titles::title;
    for (name, base) in [
        (
            "Storyteller (Deluxe Australian Tour Edition)",
            "Storyteller",
        ),
        ("Justice (Triple Chucks Deluxe)", "Justice"),
        (
            "From Under the Cork Tree (20th Anniversary Deluxe)",
            "From Under the Cork Tree",
        ),
        ("Album (初回生産限定盤A)", "Album"),
        ("Album [通常盤 TYPE-B]", "Album"),
        ("Album (Limited Edition Type A)", "Album"),
        ("THE CORE - 核 (Regular ver.)", "THE CORE - 核"),
        ("Album (Japan Edition)", "Album"),
        ("Album (Walmart Exclusive Edition)", "Album"),
        ("Album (Disc 2)", "Album"),
        ("Hypnotize (Clean)", "Hypnotize"),
        (
            "Confessions of the Fallen: Deluxe Edition",
            "Confessions of the Fallen",
        ),
        (
            "TRON: Legacy: Soundtrack: Special Edition",
            "TRON: Legacy: Soundtrack",
        ),
        ("2 Deluxe", "2"),
    ] {
        assert_eq!(title(name), (base, true), "{name}");
    }
    for name in [
        "Deluxe",
        "Miss Anthropocene (Rave Edition)",
        "Random Access Memories (Drumless Edition)",
        "Album (Remix Deluxe)",
        "Song (Japanese Version)",
        "Song (Extended Version)",
        "Greatest Hits II: A Sample of Magic",
        "Album (Type)",
    ] {
        assert_eq!(title(name), (name, false), "{name}");
    }
    let albums = group(vec![
        row(1, "apple", "Storyteller", "2015-10-23", "Album"),
        row(
            2,
            "deezer",
            "Storyteller (Deluxe Australian Tour Edition)",
            "2016-10-14",
            "album",
        ),
        row(3, "apple", "Miss Anthropocene", "2020-02-21", "Album"),
        row(
            4,
            "deezer",
            "Miss Anthropocene (Rave Edition)",
            "2020-02-21",
            "album",
        ),
    ]);
    assert_eq!(albums.len(), 3);
    let tour = albums.iter().find(|a| a.title == "Storyteller").unwrap();
    assert_eq!(tour.versions.len(), 2);
    assert_eq!(tour.grouped_by, [Basis::EditionLabel]);
}

#[test]
fn self_translated_titles_join_within_one_source_on_the_same_day() {
    let single = |id, name, date| row(id, "apple", name, date, "Single");
    let joined = group(vec![
        single(1, "マスカレード ~Masquerade~", "2012-11-14"),
        single(2, "Masquerade", "2012-11-14"),
        single(3, "미친거 아니야? (GO CRAZY!)", "2014-09-15"),
        single(4, "GO CRAZY!", "2014-09-15"),
    ]);
    assert_eq!(joined.len(), 2);
    assert!(
        joined
            .iter()
            .all(|g| g.grouped_by == [Basis::LocalizedAlias])
    );
    assert!(joined.iter().any(|g| g.title == "Masquerade"));
    for rows in [
        // Another day, a language version, a subtitle, an instrumental and
        // two native titles claiming the same translation.
        vec![
            single(1, "マスカレード ~Masquerade~", "2012-11-14"),
            single(2, "Masquerade", "2012-11-21"),
        ],
        vec![
            single(1, "Song (中文版)", "2020-01-01"),
            single(2, "Song", "2020-01-01"),
        ],
        vec![
            single(1, "FLOW THE COVER 〜NARUTO縛り〜", "2023-08-30"),
            single(2, "FLOW THE COVER", "2023-08-30"),
        ],
        vec![
            single(1, "曲 (Instrumental)", "2020-01-01"),
            single(2, "Instrumental", "2020-01-01"),
        ],
        vec![
            single(1, "マスカレード ~Masquerade~", "2012-11-14"),
            single(2, "仮面舞踏会 ~Masquerade~", "2012-11-14"),
            single(3, "Masquerade", "2012-11-14"),
        ],
    ] {
        let n = rows.len();
        assert_eq!(group(rows).len(), n);
    }
}

#[test]
fn cross_script_dates_need_independent_sources_and_the_same_version() {
    let pair = |a: (&str, &str), b: (&str, &str)| {
        group(vec![
            row(1, a.0, a.1, "2024-05-01", "Single"),
            row(2, b.0, b.1, "2024-05-01", "Single"),
        ])
        .len()
    };
    assert_eq!(pair(("apple", "狂言"), ("deezer", "Kyougen")), 1);
    assert_eq!(pair(("apple", "狂言"), ("apple", "Kyougen")), 2);
    assert_eq!(pair(("apple", "노래 (리믹스)"), ("deezer", "Song")), 2);
    assert_eq!(pair(("apple", "曲"), ("deezer", "Kyoku (Extended Mix)")), 2);
    assert_eq!(pair(("apple", "曲"), ("deezer", "Kyoku (Instrumental)")), 2);
    assert_eq!(pair(("apple", "曲 (Off Vocal)"), ("deezer", "Kyoku")), 2);
    assert_eq!(pair(("apple", "曲 (TV Size)"), ("deezer", "Kyoku")), 2);
    assert_eq!(pair(("apple", "曲 (Live)"), ("deezer", "Kyoku (Live)")), 1);
    assert_eq!(
        pair(("apple", "リブ・フォーエバー"), ("deezer", "Live Forever")),
        1
    );
    assert_eq!(
        pair(
            ("apple", "ライブ・アット・武道館"),
            ("deezer", "Live at Budokan")
        ),
        1
    );
}

#[test]
fn a_store_release_goes_under_the_one_group_of_its_name() {
    let mut single = row(1, "musicbrainz", "Closer", "2020-03-01", "Single");
    single.link.release_type = Some("Single".into());
    let mut album = row(2, "musicbrainz", "Closer", "2020-09-01", "Album");
    album.link.release_type = Some("Album".into());
    let mut lone = row(3, "musicbrainz", "Harbor", "2019-05-01", "Single");
    lone.link.release_type = Some("Single".into());
    let groups = group(vec![
        single,
        album,
        lone,
        // Its kind picks the single of the two.
        row(4, "deezer", "Closer - Single", "2020-03-01", ""),
        // No kind, and two groups fit: it stays by itself.
        row(5, "apple", "Closer", "2021-01-01", ""),
        // One group of the name, a year later.
        row(6, "deezer", "Harbor", "2020-01-10", ""),
        // A remix keeps its own title, and two years are too far.
        row(7, "deezer", "Closer (Remixes)", "2020-03-01", ""),
        row(8, "deezer", "Harbor", "2022-01-01", ""),
    ]);
    let holds = |id: u128| {
        let id = Uuid::from_u128(id);
        let group = groups
            .iter()
            .find(|g| g.versions.iter().any(|v| v.entity_id == Some(id)))
            .unwrap();
        let mut ids: Vec<u128> = group
            .versions
            .iter()
            .map(|v| v.entity_id.unwrap().as_u128())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(holds(1), [1, 4]);
    assert_eq!(holds(2), [2]);
    assert_eq!(holds(5), [5]);
    assert_eq!(holds(3), [3, 6]);
    assert_eq!(holds(7), [7]);
    assert_eq!(holds(8), [8]);
}

#[test]
fn a_store_release_does_not_go_under_another_kind() {
    let mb = |role| row(1, "musicbrainz", "Closer", "2020-03-01", role);
    let store = |role| row(2, "deezer", "Closer", "2020-02-01", role);
    for (record, release) in [("Album", "single"), ("Single", "album"), ("Album", "ep")] {
        assert_eq!(group(vec![mb(record), store(release)]).len(), 2);
    }
    // Where one side does not say what it is, the name decides.
    assert_eq!(group(vec![mb("Album"), store("")]).len(), 1);
}

#[test]
fn a_product_code_joins_a_title_in_another_script() {
    let coded = |id, source, name: &str, date: &str, code: &str| {
        let mut row = row(id, source, name, date, "Album");
        row.barcode = Some(code.into());
        row
    };
    let album = row(1, "musicbrainz", "青い海", "2019-03-06", "Album");
    let mut edition = coded(2, "musicbrainz", "青い海", "2019-03-06", "4006381333931");
    edition.link.relation = "editions".into();
    edition.parent = Some(Uuid::from_u128(1));
    // Neither the day nor the title says so, and a second edition has the same.
    let store = coded(3, "apple", "Aoi Umi", "2020-01-01", "4006381333931");
    let special = coded(
        4,
        "deezer",
        "Aoi Umi [Type-B]",
        "2020-06-01",
        "4006381333931",
    );
    let another = coded(5, "deezer", "Akai Sora", "2019-03-06", "5901234123457");
    let rows = || {
        vec![
            album.clone(),
            edition.clone(),
            store.clone(),
            special.clone(),
        ]
    };
    let mut all = rows();
    all.push(another.clone());
    let groups = group(all);
    assert_eq!(groups.len(), 2, "{groups:?}");
    let joined = groups.iter().find(|g| g.versions.len() == 4).unwrap();
    assert!(joined.grouped_by.contains(&Basis::ProductCode));

    // Two albums with the code: it says nothing.
    let second = row(6, "musicbrainz", "白い雲", "2021-03-06", "Album");
    let mut other = coded(7, "musicbrainz", "白い雲", "2021-03-06", "4006381333931");
    other.link.relation = "editions".into();
    other.parent = Some(Uuid::from_u128(6));
    let mut all = rows();
    all.extend([second, other]);
    let apart = group(all);
    assert!(apart.iter().all(|g| g.versions.len() <= 2), "{apart:?}");
}
