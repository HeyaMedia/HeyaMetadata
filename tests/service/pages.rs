use super::support::{Postgres, Service};

/// Heya's own pages work in an empty catalogue and without GitHub, and what
/// is there is counted.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_pages_of_heya_need_neither_records_nor_github() {
    let pg = Postgres::start().await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
    service.cli(&["migrate"]).await;
    let running = service.start("serve").await;
    let api = running.api();
    let movies = async |n: &str| {
        let front = api.get("/", 200).await;
        let counted = format!("<dt>Movies</dt><dd>{n}</dd>");
        assert!(front.text().contains(&counted), "{}", front.text());
    };
    movies("0").await;
    for path in ["/download", "/changelog?part=app"] {
        let page = api.get(path, 200).await;
        assert!(page.text().contains("https://github.com/HeyaMedia"));
    }
    api.get("/shots/home.webp", 200).await;
    api.get("/shots/other.webp", 404).await;
    db.sql("INSERT INTO heya.items(kind,title) VALUES('movie','One Film')")
        .await;
    movies("1").await;
    running.stop().await;
}
