use std::fs;

use serde_json::json;

use super::support::{Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn unsigned_musicbrainz_inventory_does_not_publish() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_MUSICBRAINZ_STORAGE", "postgres".into());
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let keyring = root.join("empty.gpg");
    fs::write(&keyring, []).unwrap();
    fs::write(root.join("SHA256SUMS"), "an unsigned fixture\n").unwrap();

    let baseline = service.json(&["musicbrainz", "status"]).await;
    assert_eq!(baseline, json!({"checkpoint":null}));
    let output = service
        .cli_output(&[
            "musicbrainz",
            "snapshot",
            "--directory",
            root.to_str().unwrap(),
            "--types",
            "artist",
            "--keyring",
            keyring.to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("SHA256SUMS.asc"));
    assert_eq!(service.json(&["musicbrainz", "status"]).await, baseline);
    assert_eq!(
        db.sql("SELECT (to_regclass('mb_index.document') IS NULL)::text")
            .await,
        "true"
    );
}
