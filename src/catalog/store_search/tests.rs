//! Rows follow the shapes of the public Deezer and iTunes search responses.
use super::*;
use serde_json::json;

fn key(provider: &str, artist: Option<&str>, duration: Option<i64>, title: &str) -> SourceKey {
    let wanted = Wanted::new(title, artist, duration);
    search_key(provider, KIND, title.to_lowercase(), None, wanted).unwrap()
}

fn row(id: u64, title: &str, artist: &str, seconds: u64, isrc: &str) -> Value {
    json!({"id":id,"readable":true,"title":title,"title_short":title,"title_version":"",
        "isrc":isrc,"duration":seconds,"type":"track",
        "artist":{"id":7,"name":artist,"type":"artist"},
        "album":{"id":8,"title":"Release","type":"album"}})
}

fn deezer(
    artist: Option<&str>,
    duration: Option<i64>,
    title: &str,
    rows: Vec<Value>,
) -> Vec<Choice> {
    let total = rows.len();
    parse(
        &key("deezer", artist, duration, title),
        &json!({"data":rows,"total":total}),
    )
    .unwrap()
}

fn one(rows: Vec<Value>) -> Vec<Choice> {
    deezer(
        Some("Andy the Core"),
        Some(200_000),
        "Terror By Night",
        rows,
    )
}

fn hit(id: u64, title: &str, seconds: u64) -> Value {
    row(id, title, "Andy The Core", seconds, "")
}

#[test]
fn an_agreeing_song_binds_and_names_its_store() {
    let found = one(vec![row(
        1,
        "Terror by Night",
        "Andy the Core",
        202,
        "NLABC2400001",
    )]);
    assert_eq!(found.len(), 1);
    assert!(found[0].bind);
    assert_eq!(found[0].ids, [("deezer".into(), "1".into())].into());
    let store = found[0].store.as_ref().unwrap();
    assert_eq!(store.provider, "deezer");
    assert_eq!(store.isrc.as_deref(), Some("NLABC2400001"));
    assert_eq!(store.duration_ms, Some(202_000));
}

#[test]
fn a_duration_over_a_tenth_away_is_refused() {
    assert!(one(vec![hit(1, "Terror By Night", 224)]).is_empty());
    assert!(one(vec![hit(1, "Terror By Night", 179)]).is_empty());
    assert!(one(vec![hit(1, "Terror By Night", 0)]).is_empty());
    assert_eq!(one(vec![hit(1, "Terror By Night", 203)]).len(), 1);
    // A single one may be further off. Of several, none says which is ours.
    assert_eq!(one(vec![hit(1, "Terror By Night", 212)]).len(), 1);
    let two = vec![
        hit(1, "Terror By Night", 212),
        hit(2, "Terror By Night", 190),
    ];
    assert!(one(two).is_empty());
}

#[test]
fn version_words_must_match() {
    for word in [
        "Remix",
        "Live",
        "Instrumental",
        "Acoustic",
        "Edit",
        "Extended",
        "Sped Up",
        "Slowed",
        "Nightcore",
        "Karaoke",
        "Cover",
    ] {
        let version = format!("Terror By Night ({word})");
        assert!(one(vec![hit(1, &version, 200)]).is_empty(), "{word}");
        let found = deezer(
            Some("Andy the Core"),
            Some(200_000),
            "Terror By Night",
            vec![hit(1, &version, 200)],
        );
        assert!(found.is_empty(), "{word}");
        let found = deezer(
            Some("Andy the Core"),
            Some(200_000),
            &version,
            vec![hit(1, &version, 200), hit(2, "Terror By Night", 200)],
        );
        assert_eq!(found.len(), 1, "{word}");
        assert_eq!(found[0].ids["deezer"], "1", "{word}");
    }
    let mut split = hit(1, "Terror By Night", 200);
    split["title_version"] = "(2023 Rmx)".into();
    assert!(one(vec![split]).is_empty());
    let mut live = hit(1, "Terror By Night", 200);
    live["album"]["title"] = "Live at the Arena".into();
    assert!(one(vec![live]).is_empty());
}

#[test]
fn featured_artists_may_be_missing_but_not_the_main_artist() {
    let found = |wanted: &str, title: &str, stored: &str, name: &str| {
        deezer(
            Some(wanted),
            Some(200_000),
            title,
            vec![row(1, name, stored, 200, "")],
        )
        .len()
    };
    assert_eq!(found("A feat. B", "Song", "A", "Song"), 1);
    assert_eq!(found("A", "Song", "A", "Song (feat. B)"), 1);
    assert_eq!(found("A", "Song (ft. B)", "A", "Song"), 1);
    assert_eq!(found("A feat. B", "Song", "A", "Song (feat. B)"), 1);
    assert_eq!(found("B & A", "Song", "A, B", "Song"), 1);
    assert_eq!(found("A & B", "Song", "A feat. B", "Song"), 1);
    assert_eq!(
        found("Simon & Garfunkel", "Song", "Simon and Garfunkel", "Song"),
        1
    );
    assert_eq!(found("AC/DC", "Song", "AC/DC", "Song"), 1);
    // A joint artist is not a featured one.
    assert_eq!(found("A & B", "Song", "A", "Song"), 0);
    assert_eq!(found("A", "Song", "A & B", "Song"), 0);
    assert_eq!(found("AC", "Song", "AC/DC", "Song"), 0);
    // The featured artist never stands in for the main one.
    assert_eq!(found("A feat. B", "Song", "B", "Song"), 0);
    assert_eq!(found("A feat. B", "Song", "A", "Song (feat. C)"), 0);
    assert_eq!(found("A", "Song", "Someone Else", "Song"), 0);
}

#[test]
fn entries_of_one_song_count_once() {
    let same_code = one(vec![
        row(1, "Terror By Night", "Andy the Core", 200, "NLABC2400001"),
        row(
            2,
            "Terror By Night",
            "Andy the Core",
            202,
            "NL-ABC-24-00001",
        ),
    ]);
    assert_eq!(same_code.len(), 1);
    assert!(same_code[0].bind);
    let same_length = one(vec![
        row(1, "Terror By Night", "Andy the Core", 200, ""),
        row(2, "Terror By Night", "Andy the Core", 201, "NLABC2400002"),
    ]);
    assert_eq!(same_length.len(), 1);
    assert!(same_length[0].bind);
    assert_eq!(same_length[0].ids["deezer"], "2");
}

#[test]
fn two_different_songs_need_a_selection() {
    let found = one(vec![
        row(1, "Terror By Night", "Andy the Core", 198, "NLABC2400001"),
        row(2, "Terror By Night", "Andy the Core", 202, "NLABC2400002"),
    ]);
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|c| !c.bind));
}

#[test]
fn a_request_without_duration_or_artist_never_binds() {
    for (artist, duration) in [(Some("Andy the Core"), None), (None, Some(200_000))] {
        let found = deezer(
            artist,
            duration,
            "Terror By Night",
            vec![hit(1, "Terror By Night", 200), hit(2, "Other", 200)],
        );
        assert_eq!(found.len(), 1);
        assert!(!found[0].bind);
    }
}

#[test]
fn apple_rows_follow_the_same_rules() {
    let track = |id: u64, name: &str, millis: u64| {
        json!({"wrapperType":"track","kind":"song","trackId":id,"trackName":name,
            "artistName":"Andy the Core","collectionName":"Release - Single",
            "trackTimeMillis":millis,"releaseDate":"2024-03-01T12:00:00Z"})
    };
    let body = json!({"resultCount":3,"results":[
        track(11, "Terror By Night", 201_500),
        track(12, "Terror By Night (Extended Mix)", 200_000),
        {"wrapperType":"track","kind":"music-video","trackId":13,"trackName":"Terror By Night",
            "artistName":"Andy the Core","trackTimeMillis":200_000},
    ]});
    let key = key(
        "apple",
        Some("Andy the Core"),
        Some(200_000),
        "Terror By Night",
    );
    let found = parse(&key, &body).unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].bind);
    assert_eq!(found[0].ids["apple"], "11");
    assert_eq!(found[0].date.as_deref(), Some("2024-03-01"));
    assert!(parse(&key, &json!({"errorMessage":"Invalid value"})).is_none());
}

#[test]
fn musicbrainz_keeps_only_agreeing_recordings() {
    let key = key("musicbrainz", Some("A feat. B"), Some(200_000), "Song");
    let recording = |n: u8, title: &str, length: u64, note: &str| {
        json!({"id":format!("00000000-0000-4000-8000-0000000000{n:02}"),"title":title,
            "length":length,"disambiguation":note,
            "artist-credit":[{"name":"A","joinphrase":" feat. "},{"name":"B"}]})
    };
    let judge = |rows: Vec<Value>| {
        parse_musicbrainz(&key, &json!({"count":rows.len(),"recordings":rows})).unwrap()
    };
    let found = judge(vec![
        recording(1, "Song", 201_000, ""),
        recording(2, "Song", 250_000, ""),
        recording(3, "Other", 200_000, ""),
    ]);
    assert_eq!(found.len(), 1);
    assert!(found[0].bind && found[0].store.is_none());
    // Nothing unrelated is left for review.
    assert!(judge(vec![recording(1, "Song", 201_000, "live, 2024")]).is_empty());
    assert!(judge(vec![recording(1, "Other", 200_000, "")]).is_empty());
    let mut video = recording(1, "Song", 200_000, "");
    video["video"] = true.into();
    assert!(judge(vec![video]).is_empty());
    let found = judge(vec![
        recording(1, "Song", 200_000, ""),
        recording(2, "Song", 200_000, ""),
        recording(3, "Other", 200_000, ""),
    ]);
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|c| !c.bind));
    let cut = json!({"count":101,"recordings":[recording(1, "Song", 200_000, "")]});
    assert!(!parse_musicbrainz(&key, &cut).unwrap()[0].bind);
}

#[test]
fn a_remix_request_never_binds_the_original() {
    let key = key("musicbrainz", Some("A"), Some(200_000), "Song (B Remix)");
    let body = json!({"count":1,"recordings":[{"id":"00000000-0000-4000-8000-000000000001",
        "title":"Song","length":200_000,"artist-credit":[{"name":"A"}]}]});
    assert!(parse_musicbrainz(&key, &body).unwrap().is_empty());
}

#[test]
fn a_complete_search_quotes_and_escapes_its_fields() {
    let sent = |artist: Option<&str>, duration: Option<i64>| {
        let key = key(
            "musicbrainz",
            artist,
            duration,
            "Why? (Not): \"Now\" feat. C",
        );
        let query: Query = serde_json::from_str(&key.external).unwrap();
        musicbrainz_query(&key, &query)
    };
    assert_eq!(
        sent(Some("AC/DC & B! feat. C"), Some(200_000)),
        (
            r#"recording:"why\? \(not\)\: \"now\"" AND artist:"ac\/dc \& b\!""#.to_owned(),
            "100"
        )
    );
    // An interactive search stays a title search with every result.
    for (artist, duration) in [(None, Some(200_000)), (Some("A"), None)] {
        assert_eq!(
            sent(artist, duration),
            (r#"why\? \(not\)\: \"now\" feat. c"#.to_owned(), "20")
        );
    }
}

#[test]
fn a_search_sends_only_the_artist_and_title() {
    let client = crate::loopback::guard(reqwest::Client::builder())
        .build()
        .unwrap();
    let url = |provider: &str| {
        let key = key(
            provider,
            Some("A \"B\" feat. C"),
            Some(200_000),
            "Song (feat. C)",
        );
        let request = request(&client, "http://fixture", &key)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.headers()[reqwest::header::USER_AGENT], CLIENT);
        request.url().query_pairs().into_owned().collect::<Vec<_>>()
    };
    let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    assert_eq!(
        url("deezer"),
        [pair("q", "a  b  song"), pair("limit", "25")]
    );
    assert_eq!(url("apple")[0], pair("term", "a  b  song"));
}

fn numbered(artist: &str, seconds: i64, title: &str, clue: bool, code: Option<&str>) -> Wanted {
    Wanted {
        clue: clue.then_some(StoreClue { deezer: 5 }),
        code: code.map(str::to_owned),
        isrc: code.filter(|_| !clue).map(str::to_owned),
        ..Wanted::new(title, Some(artist), Some(seconds * 1000))
    }
}

/// What the answer to a number or a code binds.
fn led(wanted: Wanted, answer: Value) -> bool {
    let key = search_key("deezer", KIND, wanted.title.clone(), None, wanted).unwrap();
    let found = parse(&key, &answer).unwrap();
    let kept = record(&key, &found).is_some();
    assert_eq!(kept, found.len() == 1 && found[0].bind);
    kept
}

#[test]
fn a_number_from_the_files_needs_title_and_length_but_no_artist() {
    const CODE: &str = "NLABC1234567";
    let answer = || row(5, "Red Woods", "DJ Governor", 200, CODE);
    for artist in ["Various Artists", "Ørjan Nilsen", "DJ Governor"] {
        assert!(led(
            numbered(artist, 200, "Red Woods", true, None),
            answer()
        ));
        assert!(led(
            numbered(artist, 203, "Red Woods", true, Some(CODE)),
            answer()
        ));
        assert!(led(
            numbered(artist, 197, "Red Woods", false, Some(CODE)),
            answer()
        ));
        for clue in [true, false] {
            let code = Some(CODE);
            for (title, seconds) in [
                ("Hate You", 200),
                ("Red Woods", 204),
                ("Red Woods (Live)", 200),
                ("Red Woods (Remix)", 200),
                ("Red Woods (Sped Up)", 200),
            ] {
                assert!(!led(numbered(artist, seconds, title, clue, code), answer()));
            }
        }
    }
    for (ours, theirs) in [
        ("Red Woods (Original Mix)", "Red Woods"),
        ("Red Woods", "Red Woods - Original Mix"),
        ("Red Woods (prod. Molella, Phil Jay)", "Red Woods"),
        ("Red Woods (Live) [Prod. X]", "Red Woods (Live)"),
    ] {
        let theirs = row(5, theirs, "DJ Governor", 200, CODE);
        assert!(
            led(numbered("Various Artists", 200, ours, true, None), theirs),
            "{ours}"
        );
    }
    for (ours, theirs) in [
        ("Red Woods (Original Mix)", "Red Woods (Extended Mix)"),
        ("Red Woods (Classic Mix)", "Red Woods"),
        ("Red Woods (Original Mix)", "Red Woods (Live)"),
    ] {
        let theirs = row(5, theirs, "DJ Governor", 200, CODE);
        assert!(
            !led(numbered("Various Artists", 200, ours, true, None), theirs),
            "{ours}"
        );
    }
    let faster = row(5, "Red Woods (sped up)", "DJ Governor", 200, CODE);
    assert!(!led(
        numbered("DJ Governor", 200, "Red Woods", true, None),
        faster
    ));
    let unmeasured = Wanted {
        duration_ms: None,
        ..numbered("DJ Governor", 200, "Red Woods", true, None)
    };
    assert!(!led(unmeasured, answer()));
}

#[test]
fn a_number_and_a_code_of_two_recordings_need_the_artist() {
    let answer = || row(5, "Red Woods", "DJ Governor", 200, "NLABC1234567");
    let other = Some("USXYZ7654321");
    assert!(!led(
        numbered("Various Artists", 200, "Red Woods", true, other),
        answer()
    ));
    assert!(led(
        numbered("DJ Governor", 200, "Red Woods", true, other),
        answer()
    ));
}

#[test]
fn a_code_from_the_files_finds_a_recording_under_another_artist() {
    let recording = |id: &str, artist: &str, length: i64| {
        json!({"id": id, "title": "Red Woods", "length": length,
            "artist-credit": [{"name": artist}]})
    };
    let found = |wanted: Wanted, rows: Vec<Value>| {
        let key = search_key("musicbrainz", KIND, "isrc:X".into(), None, wanted).unwrap();
        parse_musicbrainz(&key, &json!({"count": rows.len(), "recordings": rows})).unwrap()
    };
    let wanted = || {
        numbered(
            "Various Artists",
            200,
            "Red Woods",
            false,
            Some("NLABC1234567"),
        )
    };
    let governor = || {
        recording(
            "aaaaaaaa-0000-4000-8000-000000000001",
            "DJ Governor",
            200_000,
        )
    };
    let one = found(wanted(), vec![governor()]);
    assert!(one.len() == 1 && one[0].bind);
    let two = found(
        wanted(),
        vec![
            governor(),
            recording("aaaaaaaa-0000-4000-8000-000000000002", "Another", 200_000),
        ],
    );
    assert!(two.len() == 2 && two.iter().all(|c| !c.bind));
    // The one with our artist comes first, as without a code.
    let named = Wanted {
        artist: Some("another".into()),
        ..wanted()
    };
    let one = found(
        named,
        vec![
            governor(),
            recording("aaaaaaaa-0000-4000-8000-000000000002", "Another", 200_000),
        ],
    );
    assert!(
        one.len() == 1
            && one[0].bind
            && one[0].ids["musicbrainz"] == "aaaaaaaa-0000-4000-8000-000000000002"
    );
    assert!(
        found(
            wanted(),
            vec![recording(
                "aaaaaaaa-0000-4000-8000-000000000001",
                "DJ Governor",
                215_000
            )]
        )
        .is_empty()
    );
    // A code that a store search found still needs the artist.
    let searched = Wanted {
        code: None,
        ..wanted()
    };
    assert!(found(searched, vec![governor()]).iter().all(|c| !c.bind));
}
