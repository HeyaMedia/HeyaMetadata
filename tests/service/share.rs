use std::time::Duration;

use reqwest::header;

use super::fixtures::Movies;
use super::support::{Postgres, Service};

const SONG: &str = "aaaaaaaa-0000-4000-8000-000000000003";
const PLAIN: &str = "aaaaaaaa-0000-4000-8000-000000000004";

/// A link that somebody sent leads to a card with the song, also by its ID at
/// MusicBrainz and after two records became one, and says what a chat needs.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_shared_song_has_a_card_and_a_picture() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let fixture = Movies::start().await;
    let kept = tempfile::tempdir().unwrap();
    let mut service = Service::metadata(db.url());
    service.settings.extend([
        ("HEYA_METADATA_FIXTURE_ORIGIN", fixture.origin.clone()),
        (
            "HEYA_METADATA_DATA_DIR",
            kept.path().to_str().unwrap().to_owned(),
        ),
    ]);
    service.cli(&["migrate"]).await;
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_fn(600, 600, |x, y| {
        let sun = (x as i32 - 300).pow(2) + (y as i32 - 250).pow(2) < 130 * 130;
        image::Rgb(if y > 380 {
            [30, 60, (120 + y / 8) as u8]
        } else if sun {
            [255, 214, 130]
        } else {
            [(120 + y / 4) as u8, (60 + y / 8) as u8, 120]
        })
    })
    .write_to(&mut png, image::ImageFormat::Png)
    .unwrap();
    fixture.image("/preview", png.into_inner(), Duration::ZERO);
    db.sql(
        "SET search_path=heya,public;
         INSERT INTO items(id,uuid,kind,title,date) OVERRIDING SYSTEM VALUE VALUES
           (1,'aaaaaaaa-0000-4000-8000-000000000001','artist','The Paper Boats',NULL),
           (2,'aaaaaaaa-0000-4000-8000-000000000002','release','Evening Tide','2024-05-03'),
           (3,'aaaaaaaa-0000-4000-8000-000000000003','song','Harbour <Lights>','2024-05-03'),
           (4,'aaaaaaaa-0000-4000-8000-000000000004','song','Low Water','2024-05-03'),
           (5,'aaaaaaaa-0000-4000-8000-000000000005','movie','One Film','2020-01-01');
         INSERT INTO musicbrainz_records(item_id,sequence)
           SELECT id,1 FROM items WHERE id IN (1,2,3);
         INSERT INTO artists(item_id) VALUES(1);
         INSERT INTO artist_credits(id) OVERRIDING SYSTEM VALUE VALUES(1);
         INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
           VALUES(1,1,0,'The Paper Boats');
         INSERT INTO releases(item_id,artist_credit_id) VALUES(2,1);
         INSERT INTO songs(item_id,artist_credit_id,length_ms) VALUES(3,1,222000),(4,1,180000);
         INSERT INTO discs(id,release_id,position,track_count) OVERRIDING SYSTEM VALUE
           VALUES(1,2,1,2);
         INSERT INTO tracks(release_id,disc_id,song_id,position) VALUES(2,1,3,1),(2,1,4,2);
         INSERT INTO artwork(item_id,provider,type,url)
           VALUES(2,'deezer','front','https://cdn-images.dzcdn.net/images/cover/abc/500x500-000000-80-0-0.jpg');
         INSERT INTO websites(item_id,provider,type,url) VALUES
           (3,'musicbrainz','free streaming','https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC'),
           (3,'musicbrainz','free streaming','https://music.apple.com/us/song/1440857781'),
           (3,'musicbrainz','free streaming','https://tidal.com/track/77646168'),
           (3,'musicbrainz','free streaming','https://www.youtube.com/watch?v=abcdefghij0');
         INSERT INTO external_ids(item_id,kind,provider,value)
           VALUES(4,'song','musicbrainz','bbbbbbbb-0000-4000-8000-000000000004');
         INSERT INTO item_merges(old_uuid,new_uuid)
           VALUES('cccccccc-0000-4000-8000-000000000003','aaaaaaaa-0000-4000-8000-000000000003');",
    )
    .await;
    let running = service.start("serve").await;
    let api = running.api();
    let page = api.get(&format!("/share/{SONG}"), 200).await;
    let text = page.text();
    for part in [
        "<title>Harbour &lt;Lights&gt; – The Paper Boats</title>",
        r#"<meta name="robots" content="noindex">"#,
        r#"property="og:title" content="Harbour &lt;Lights&gt; – The Paper Boats""#,
        r#"name="twitter:card" content="summary_large_image""#,
        "Evening Tide",
        "3:42",
        r#"data-video="abcdefghij0""#,
        "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
        "https://tidal.com/",
    ] {
        assert!(text.contains(part), "{part} is missing in {text}");
    }
    assert!(!text.contains("youtube-nocookie"), "loaded before a press");
    assert!(!text.contains("<Lights>"));
    let picture = api.get(&format!("/share/{SONG}/preview.jpg"), 200).await;
    assert_eq!(picture.headers[header::CONTENT_TYPE], "image/jpeg");
    // Without a video the page says where to ask for one.
    let plain = api.get(&format!("/share/{PLAIN}"), 200).await;
    assert!(plain.text().contains("data-find=\"/catalog/"));
    // An album and an artist have a card too, a film has its page.
    for id in [1, 2] {
        let path = format!("/share/aaaaaaaa-0000-4000-8000-00000000000{id}");
        assert!(api.get(&path, 200).await.text().contains("og:image"));
    }
    if let Some(wait) = std::env::var_os("HEYA_METADATA_SHOW_PAGES") {
        std::fs::write(&wait, api.origin()).unwrap();
        while std::path::Path::new(&wait).exists() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    for (from, to) in [
        (
            "cccccccc-0000-4000-8000-000000000003",
            format!("/share/{SONG}"),
        ),
        (
            "bbbbbbbb-0000-4000-8000-000000000004",
            format!("/share/{PLAIN}"),
        ),
        (
            "aaaaaaaa-0000-4000-8000-000000000005",
            "/catalog/aaaaaaaa-0000-4000-8000-000000000005".to_owned(),
        ),
    ] {
        let page = api.get(&format!("/share/{from}"), 200).await;
        assert_eq!(page.url.path(), to);
    }
    for lost in ["dddddddd-0000-4000-8000-000000000001", "what"] {
        let page = api.get(&format!("/share/{lost}"), 404).await;
        assert!(page.text().contains("Nothing behind this link"));
    }
    running.stop().await;
}
