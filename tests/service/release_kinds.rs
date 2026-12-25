//! A release whose sources name no kind gets one from its title and songs.

use super::support::{Postgres, Service};

/// Title, the songs' titles and their length in seconds, and the kind.
const CASES: &[(&str, &[&str], u32, &str)] = &[
    (
        "Ebb",
        &[
            "Ebb",
            "Ebb (extended mix)",
            "Ebb (club mix)",
            "Ebb - radio edit",
            "Ebb (dub)",
            "Ebb (acoustic)",
            "Ebb (live)",
        ],
        400,
        "Single",
    ),
    ("Flood", &["A", "B", "C"], 200, "Single"),
    ("Shore", &["A", "B", "C", "D"], 300, "EP"),
    ("Tide", &["A", "B", "C", "D", "E", "F", "G"], 240, "Album"),
    ("Long", &["A"], 1900, "Album"),
    ("Drift", &["A", "B", "C"], 700, "Album"),
    ("Reef - EP", &["A"], 200, "EP"),
    (
        "Sand (Single)",
        &["A", "B", "C", "D", "E", "F", "G"],
        240,
        "Single",
    ),
    ("Unmeasured", &["A", "B", "C", "D"], 0, "EP"),
    (
        "Symphony",
        &[
            "Symphony No. 5 - I. Allegro",
            "Symphony No. 5 - II. Andante",
            "Symphony No. 5 - III. Scherzo",
            "Symphony No. 5 - IV. Finale",
        ],
        600,
        "Album",
    ),
    (
        "Suite",
        &[
            "Suite (Prelude)",
            "Suite (Allemande)",
            "Suite (Gigue)",
            "Suite (Fugue)",
        ],
        200,
        "EP",
    ),
    (
        "Score",
        &["Show - Theme", "Show - Chase", "Show - Night", "Show - End"],
        120,
        "EP",
    ),
    (
        "Story",
        &[
            "Story - Part 1",
            "Story - Part 2",
            "Story - Part 3",
            "Story - Part 4",
            "Story - Part 5",
            "Story - Part 6",
            "Story - Part 7",
            "Story - Part 8",
            "Story - Part 9",
        ],
        400,
        "Album",
    ),
    (
        "Acts",
        &[
            "Play (Act I, live)",
            "Play (Act II, live)",
            "Play (Act III, live)",
            "Play (Act IV, live)",
        ],
        200,
        "EP",
    ),
    ("Signs", &["?", "!", "+", "&"], 200, "EP"),
    ("Kana", &["夜に駆ける", "群青", "怪物", "祝福"], 200, "EP"),
    (
        "Hangul",
        &["봄날", "피 땀 눈물", "작은 것들을 위한 시", "소우주"],
        200,
        "EP",
    ),
    (
        "Chapters",
        &[
            "Tale", "Tale", "Tale", "Tale", "Tale", "Tale", "Tale", "Tale",
        ],
        400,
        "Album",
    ),
    (
        "Untitled",
        &[
            "[untitled]",
            "[untitled]",
            "[untitled]",
            "[untitled]",
            "[untitled]",
            "[untitled]",
            "[untitled]",
        ],
        400,
        "Album",
    ),
    (
        "Kana versions",
        &[
            "群青",
            "群青 (ライブ)",
            "群青 - instrumental",
            "群青 [Remix]",
            "群青（カラオケ）",
            "群青 - Sped Up",
            "群青 (feat. Someone)",
        ],
        200,
        "Single",
    ),
];

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_release_without_a_kind_gets_one_until_a_source_says() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let token = service.cli(&["client", "add", "kinds"]).await;
    let mut sql = String::from(
        "INSERT INTO terms(id,family,code,name) VALUES(30001,'test type','stated','Album');",
    );
    for (n, (title, songs, seconds, _)) in CASES.iter().enumerate() {
        let release = 100 * (n + 1);
        sql.push_str(&format!(
            "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE VALUES({release},
                 '00000000-0000-4000-8000-{release:012}','release','{title}');
             INSERT INTO releases(item_id) VALUES({release});
             INSERT INTO discs(id,release_id,position,track_count) VALUES({release},{release},1,{});",
            songs.len()
        ));
        for (at, song) in songs.iter().enumerate() {
            let id = release + at + 1;
            let length = if *seconds == 0 {
                "NULL".into()
            } else {
                (seconds * 1000).to_string()
            };
            sql.push_str(&format!(
                "INSERT INTO items(id,uuid,kind,title) OVERRIDING SYSTEM VALUE VALUES({id},
                     '00000000-0000-4000-8000-{id:012}','song','{song}');
                 INSERT INTO songs(item_id,length_ms) VALUES({id},{length});
                 INSERT INTO tracks(release_id,disc_id,song_id,position)
                     VALUES({release},{release},{id},{});",
                at + 1
            ));
        }
    }
    db.sql(&sql).await;
    let running = service.start("serve").await;
    let kind = async |release: usize| {
        let path = format!("/v1/catalog/00000000-0000-4000-8000-{release:012}");
        let page = running.api().authenticated(&token, &path, 200).await;
        page["record"]["detail"]["data"]["primary_type"].clone()
    };
    for (n, (title, _, _, expected)) in CASES.iter().enumerate() {
        let found = kind(100 * (n + 1)).await;
        assert_eq!(found, *expected, "{title}");
    }
    // What a source states wins at once.
    db.sql(
        "UPDATE releases SET type_id=30001 WHERE item_id=100;
         UPDATE items SET changed_at=now() WHERE id=100;",
    )
    .await;
    assert_eq!(kind(100).await, "Album");
}
