use serde_json::{Value, json};
use uuid::Uuid;

use super::{Check, Database, Postgres, Service, rows, text};

pub(super) struct LocalChoice {
    entity: String,
    title: &'static str,
    saved: Value,
}

pub(super) struct Checkpoint {
    stream: String,
    head: u64,
    original: String,
    local: LocalChoice,
}

pub(super) async fn changes(check: &Check<'_>, movie: &str) -> Checkpoint {
    let first = check.get("/v1/changes?limit=1").await;
    assert_eq!(
        first,
        check
            .service
            .json(&["catalog", "changes", "--limit", "1"])
            .await
    );
    assert_eq!(first["next"], 1);
    assert!(first["head"].as_u64().unwrap() > 1);
    let stream = text(&first["stream_id"]).to_owned();
    for (path, code) in [
        ("/v1/changes?after=1".to_owned(), 400),
        (format!("/v1/changes?stream_id={stream}&after=9999999"), 409),
        ("/v1/changes?limit=501".to_owned(), 400),
    ] {
        check.api.authenticated(&check.token, &path, code).await;
    }
    let oversized = vec![json!({"id":movie}); 101];
    check
        .post("/v1/batch", &json!({"items":oversized}), 400)
        .await;
    let previous = check.get(&format!("/v1/catalog/{movie}")).await;
    let batch = json!({"items":[{"id":movie,"revision":previous["revision"]},
        {"id":movie,"language":"da-DK","revision":previous["revision"]},{"id":Uuid::from_u128(999)}]});
    let result = check.post("/v1/batch", &batch, 200).await;
    assert_eq!(
        rows(&result)
            .iter()
            .map(|row| text(&row["state"]))
            .collect::<Vec<_>>(),
        ["unchanged", "changed", "unknown"]
    );
    assert_eq!(
        result,
        check
            .service
            .json(&["catalog", "batch", &batch.to_string()])
            .await
    );

    check.stub.document(
        "/shows/299",
        json!({"id":299,"name":"Fixture with no common ID"}),
    );
    for (id, title) in [(2004, "Battlestar Galactica"), (1963, "Doctor Who")] {
        check.stub.document(
            &format!("/3/tv/{id}"),
            json!({"id":id,"name":title,"first_air_date":id.to_string()}),
        );
        check.fetch("tv", json!({"tmdb":id.to_string()})).await;
    }
    let original = check.fetch("tv", json!({"tvmaze":"299"})).await;
    let winner = check
        .post(
            "/v1/discoveries",
            &json!({"kind":"tv","ids":{"tmdb":"2004"}}),
            200,
        )
        .await["entity_id"]
        .take();
    let gone = check
        .post(
            "/v1/discoveries",
            &json!({"kind":"tv","ids":{"tmdb":"1963"}}),
            200,
        )
        .await["entity_id"]
        .take();
    let mut local = LocalChoice {
        entity: original.clone(),
        title: "My title",
        saved: check.get(&format!("/v1/catalog/{original}")).await,
    };
    let head = check.get("/v1/changes").await["head"].as_u64().unwrap();
    check
        .service
        .cli(&[
            "catalog",
            "correct",
            "merge",
            &original,
            "--target",
            text(&winner),
            "--actor",
            "fixture",
            "--reason",
            "confirmed",
        ])
        .await;
    check
        .service
        .cli(&[
            "catalog",
            "correct",
            "retire",
            text(&gone),
            "--actor",
            "fixture",
            "--reason",
            "withdrawn",
        ])
        .await;
    check
        .service
        .cli_result(&["catalog", "rebuild", text(&gone)], false)
        .await;
    assert_eq!(
        check.get(&format!("/v1/catalog/{original}")).await["record"]["id"],
        winner
    );
    check
        .api
        .authenticated(&check.token, &format!("/v1/catalog/{}", text(&gone)), 410)
        .await;
    assert_eq!(
        check
            .post(
                "/v1/discoveries",
                &json!({"kind":"tv","ids":{"tmdb":"1963"}}),
                200
            )
            .await["state"],
        "no_match"
    );
    let outcomes = check
        .post(
            "/v1/batch",
            &json!({"items":[{"id":original},{"id":gone}]}),
            200,
        )
        .await;
    assert_eq!(outcomes[0]["state"], "redirect");
    assert_eq!(outcomes[0]["target"], winner);
    assert_eq!(outcomes[1]["state"], "deleted");
    let (events, head) = events(check, &stream, head).await;
    for event in events.iter().cycle().take(events.len() * 2) {
        if event["entity_id"] == local.entity && event["action"] == "redirect" {
            local.entity = text(&event["target"]).to_owned();
        }
    }
    assert_eq!(local.entity, text(&winner));
    assert_eq!(local.saved["record"]["id"], original);
    assert_eq!(local.title, "My title");
    assert_eq!(
        check
            .post(
                "/v1/discoveries",
                &json!({"kind":"tv","ids":{"tvmaze":"299"}}),
                200
            )
            .await["entity_id"],
        winner
    );
    Checkpoint {
        stream,
        head,
        original,
        local,
    }
}

async fn events(check: &Check<'_>, stream: &str, mut head: u64) -> (Vec<Value>, u64) {
    let mut events = Vec::new();
    loop {
        let path = format!("/v1/changes?stream_id={stream}&after={head}&limit=2");
        let page = check.get(&path).await;
        assert_eq!(page, check.get(&path).await);
        events.extend(rows(&page["changes"]).iter().cloned());
        let next = page["next"].as_u64().unwrap();
        if page["head"] == next {
            head = next;
            break;
        }
        assert!(next > head, "cursor must advance");
        head = next;
    }
    assert_eq!(
        events
            .iter()
            .filter(|row| row["action"] == "redirect")
            .count(),
        1
    );
    assert_eq!(events.last().unwrap()["action"], "delete");
    (events, head)
}

pub(super) async fn restore(pg: &Postgres, source: &Database<'_>, token: &str, saved: Checkpoint) {
    let db = pg.restore(source, "recovered").await;
    let recovered = Service::metadata(db.url());
    recovered.cli(&["migrate"]).await;
    let next = recovered.json(&["catalog", "reset-stream"]).await;
    assert_ne!(next, saved.stream);
    let server = recovered.start("serve").await;
    let api = server.api();
    let route = format!(
        "/v1/changes?stream_id={}&after={}",
        saved.stream, saved.head
    );
    assert_eq!(
        api.authenticated(token, &route, 409).await["code"],
        "reset_cursor"
    );
    let first = api.authenticated(token, "/v1/changes", 200).await;
    assert_eq!(first["head"], saved.head);
    assert_eq!(first["stream_id"], next);
    let redirect = api
        .post(
            token,
            "/v1/batch",
            &json!({"items":[{"id":saved.original}]}),
            200,
        )
        .await;
    assert_eq!(redirect[0]["target"], saved.local.entity);
    server.stop().await;
}
