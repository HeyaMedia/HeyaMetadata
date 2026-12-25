use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::support::{Postgres, Service};

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn unsigned_musicbrainz_inventory_does_not_publish() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let service = Service::metadata(db.url());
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
        db.sql("SELECT count(*) FROM musicbrainz_updates").await,
        "0"
    );
}

fn uid(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// One archive as MusicBrainz publishes it, with a signature that the
/// stand-in verifier accepts.
fn archive(folder: &Path, kind: &str, sequence: u32, rows: &[Value]) {
    fs::create_dir_all(folder).unwrap();
    let file = folder.join(format!("{kind}.tar.xz"));
    let xz = liblzma::write::XzEncoder::new(fs::File::create(&file).unwrap(), 1);
    let mut tar = tar::Builder::new(xz);
    let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
    for (name, data) in [
        ("SCHEMA_SEQUENCE".to_owned(), "31\n".to_owned()),
        ("REPLICATION_SEQUENCE".to_owned(), sequence.to_string()),
        (format!("mbdump/{kind}"), lines.join("\n")),
        ("JSON_DUMPS_SCHEMA_NUMBER".to_owned(), "1".to_owned()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, data.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap();
    fs::write(folder.join(format!("{kind}.tar.xz.asc")), "ok").unwrap();
}

fn manifest(folder: &Path) {
    let mut sums = String::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".tar.xz") {
            let digest = Sha256::digest(fs::read(&path).unwrap());
            sums += &format!("{} *{name}\n", hex::encode(digest));
        }
    }
    fs::write(folder.join("SHA256SUMS"), sums).unwrap();
    fs::write(folder.join("SHA256SUMS.asc"), "ok").unwrap();
}

/// Give the service a `gpgv` that accepts every signature of the fixtures.
fn trusted(service: &mut Service, root: &Path) {
    let gpgv = root.join("gpgv");
    fs::write(
        &gpgv,
        "#!/bin/sh\nS=D5E63B4BDCCE195642948684B8FC2375C777580F\n\
         echo \"[GNUPG:] VALIDSIG $S 2026-01-01 1 0 4 0 1 10 00 $S\"\n",
    )
    .unwrap();
    fs::set_permissions(&gpgv, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("keyring"), []).unwrap();
    let path = format!("{}:{}", root.display(), std::env::var("PATH").unwrap());
    service.settings.insert("PATH", path);
    service.settings.insert(
        "HEYA_METADATA_MUSICBRAINZ_KEYRING",
        root.join("keyring").display().to_string(),
    );
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_export_is_applied_type_by_type_and_a_part_moves_no_checkpoint() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    trusted(&mut service, root);
    let data = root.join("data");
    let shown = data.display().to_string();
    service.settings.insert("HEYA_DATA_DIR", shown.clone());
    service.settings.insert("HEYA_METADATA_DATA_DIR", shown);
    service.cli(&["migrate"]).await;

    let artists: Vec<Value> = (1..=200)
        .map(|n| json!({"id": uid(n), "name": format!("Artist {n}")}))
        .collect();
    let label = |n| json!({"id": uid(n), "name": format!("Label {n}")});
    let load = |folder: &Path, more: &[&str]| {
        let mut args = vec!["musicbrainz", "snapshot", "--types", "artist,label"];
        args.extend(["--directory", folder.to_str().unwrap()]);
        args.extend(more);
        args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>()
    };
    let run = async |args: Vec<String>, success| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        service.cli_result(&args, success).await
    };
    let held = "SELECT string_agg(k||' '||n,', ' ORDER BY k) FROM (
        SELECT i.kind::text k,count(*) n FROM musicbrainz_records r JOIN items i ON i.id=r.item_id
        WHERE i.kind IN ('artist','label') GROUP BY 1) x";
    let checkpoint = "SELECT max(sequence) FROM musicbrainz_updates";

    let first = root.join("first");
    archive(&first, "artist", 10, &artists);
    archive(&first, "label", 10, &[label(1000)]);
    manifest(&first);
    // A folder that a killed import left, and one that is not the importer's.
    for folder in ["import-left", "kept"] {
        fs::create_dir_all(data.join("musicbrainz").join(folder)).unwrap();
    }
    run(load(&first, &[]), true).await;
    assert!(!data.join("musicbrainz/import-left").exists());
    assert!(data.join("musicbrainz/kept").exists());
    assert_eq!(db.sql(held).await, "artist 200, label 1");
    assert_eq!(db.sql(checkpoint).await, "10");

    // One artist of 200 is gone, and the only label: that needs a yes.
    let next = root.join("next");
    archive(&next, "artist", 20, &artists[1..]);
    archive(&next, "label", 20, &[label(1001)]);
    manifest(&next);
    run(load(&next, &[]), false).await;
    assert_eq!(db.sql(held).await, "artist 199, label 2");
    assert_eq!(
        db.sql("SELECT string_agg(kind,',') FROM musicbrainz_export_types")
            .await,
        "artist"
    );
    run(load(&next, &["--allow-removals"]), true).await;
    assert_eq!(db.sql(held).await, "artist 199, label 1");
    assert_eq!(
        db.sql("SELECT count(*) FROM musicbrainz_export_types")
            .await,
        "0"
    );
    // Neither run was of every type, so hourly files go on where they were.
    assert_eq!(db.sql(checkpoint).await, "10");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_hour_without_files_is_asked_for_again_and_stays_older() {
    const TYPES: [&str; 11] = [
        "area",
        "artist",
        "event",
        "instrument",
        "label",
        "place",
        "recording",
        "release",
        "release-group",
        "series",
        "work",
    ];
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let mut service = Service::metadata(db.url());
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    trusted(&mut service, root);
    service.cli(&["migrate"]).await;
    let folder = root.to_str().unwrap();
    let artist = |n: u32, name: &str| json!({"id": uid(n), "name": name});
    let packet = |n: u32, artists: &[Value]| {
        let into = root.join(format!("json-dumps/json-dump-{n}"));
        for kind in TYPES {
            let rows = if kind == "artist" { artists } else { &[] };
            archive(&into, kind, n, rows);
        }
    };
    let sync = async || {
        fs::write(
            root.join("replication-info"),
            json!({"last_packet": "replication-13-v2.tar.bz2"}).to_string(),
        )
        .unwrap();
        service
            .cli(&["musicbrainz", "sync", "--directory", folder])
            .await;
        service.json(&["musicbrainz", "status"]).await
    };
    // The hours that are noted without any of their files.
    let gaps = async || {
        db.sql(
            "SELECT coalesce(string_agg(sequence::text,','),'') FROM musicbrainz_updates
             WHERE cardinality(missing_kinds)=11",
        )
        .await
    };

    archive(root, "artist", 10, &[artist(1, "First")]);
    manifest(root);
    service
        .cli(&[
            "musicbrainz",
            "snapshot",
            "--types",
            "artist",
            "--directory",
            folder,
        ])
        .await;
    packet(12, &[artist(1, "Newer")]);
    packet(13, &[]);
    let status = sync().await;
    assert_eq!(status["checkpoint"]["sequence"], 13);
    assert_eq!(gaps().await, "11", "{status}");

    // It was just asked for, so the file that appears waits for the next day.
    sync().await;
    packet(11, &[artist(1, "Older"), artist(2, "Late")]);
    sync().await;
    assert_eq!(gaps().await, "11");
    db.sql("UPDATE musicbrainz_updates SET asked_at=now()-interval '1 day' WHERE sequence=11")
        .await;
    sync().await;
    assert_eq!(gaps().await, "");
    assert_eq!(
        db.sql(
            "SELECT string_agg(i.title,',' ORDER BY i.title) FROM items i
             JOIN musicbrainz_records r ON r.item_id=i.id WHERE i.kind='artist'"
        )
        .await,
        "Late,Newer"
    );
}
