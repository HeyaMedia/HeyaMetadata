//! Loopback wire tests for client control flow that the read-only CLI never triggers.
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use heya_metadata_client::{
    Client, Error, Read, Submission, Uuid,
    api::{Cursor, Detail, Discovery, Lookup},
};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn receipts_etags_redirects_and_errors() {
    let id = Uuid::from_u128(123);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(
        &format!("http://{}/prefix", listener.local_addr().unwrap()),
        "synthetic-token",
    )
    .unwrap();
    let app=Router::new()
        .route("/prefix/v1/discoveries",post(move|headers:HeaderMap,Json(query):Json<Discovery>|async move{
            assert_eq!(headers[header::AUTHORIZATION],"Bearer synthetic-token");
            assert_eq!(query.kind,"movie");
            (StatusCode::ACCEPTED,[(header::RETRY_AFTER,"1")],Json(json!({"state":"pending","request_id":id})))
        }))
        .route(&format!("/prefix/v1/requests/{id}"),get(move||async move {
            Json(json!({"state":"ready","attempts":1,"revision":1,"entity_id":id}))
        }))
        .route("/prefix/v1/movies/tmdb/603",get(|headers:HeaderMap|async move{
            let meta=[("etag","\"cached\""),("x-heya-freshness","stale")];
            if headers.get("if-none-match").is_some_and(|v|v=="\"cached\""){
                return (StatusCode::NOT_MODIFIED,meta).into_response()
            }
            (meta,Json(json!({"language":"en-US","revision":1,"movie":{"id":603,"title":"The Matrix"}}))).into_response()
        }))
        .route("/prefix/v1/catalog/{id}",get(move||async move{
            (StatusCode::PERMANENT_REDIRECT,[(header::LOCATION,format!("/v1/catalog/{id}?language=en-US"))])
        }))
        .route("/prefix/v1/resolutions",post(||async{
            (StatusCode::CONFLICT,[("x-request-id","diagnostic")],Json(json!({"code":"operator_retry_required"})))
        }));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let Submission::Pending(receipt) = client
        .discover(&Discovery {
            kind: "movie".into(),
            ..Default::default()
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(receipt.retry_after, Duration::from_secs(1));
    assert!(
        matches!(client.wait(&receipt,Duration::from_millis(5)).await,Err(Error::Timeout(n)) if n==id)
    );
    assert_eq!(
        client
            .wait(&receipt, Duration::from_secs(5))
            .await
            .unwrap()
            .state,
        "ready"
    );
    let Read::Found {
        etag, fresh: false, ..
    } = client.movie(603, None, None).await.unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        client.movie(603, None, Some(&etag)).await.unwrap(),
        Read::Unchanged { fresh: false, .. }
    ));
    assert!(
        matches!(client.record(Uuid::nil(),None,None).await.unwrap(),Read::Redirect(target) if target==id)
    );
    assert!(
        matches!(client.resolve(id).await,Err(Error::Service{status:409,code,request_id:Some(request)}) if code=="operator_retry_required" && request=="diagnostic")
    );
    task.abort();
}

#[tokio::test]
async fn durable_lookup_uses_its_own_status_and_completion_stream() {
    let id = Uuid::from_u128(123);
    let record = Uuid::from_u128(456);
    let stream = Uuid::from_u128(789);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(
        &format!("http://{}/prefix/", listener.local_addr().unwrap()),
        "synthetic-token",
    )
    .unwrap();
    let ready = json!({"request_id":id,"state":"ready","entity_id":record});
    let completed = ready.clone();
    let app = Router::new()
        .route(
            "/prefix/v1/lookups",
            post(move |Json(input): Json<Lookup>| async move {
                assert_eq!(input.evidence.kind, "anime_episode");
                assert_eq!(input.evidence.ids["tmdb_order"], "100565/1/1");
                (
                    StatusCode::ACCEPTED,
                    [(header::RETRY_AFTER, "2".to_owned()), (header::LOCATION, format!("/v1/lookups/{id}"))],
                    Json(json!({"request_id":id,"state":"pending"})),
                )
            }),
        )
        .route(
            &format!("/prefix/v1/lookups/{id}"),
            get(move || async move { Json(ready) }),
        )
        .route(
            "/prefix/v1/completions",
            get(move |axum::extract::Query(cursor): axum::extract::Query<Cursor>| async move {
                assert_eq!(cursor.stream_id, Some(stream));
                assert_eq!(cursor.after, Some(1));
                Json(json!({
                    "stream_id":stream,"head":2,"next":2,
                    "completions":[{"seq":2,"result":completed}]
                }))
            }),
        )
        .route(
            &format!("/prefix/v1/catalog/{record}"),
            get(move || async move {
                (
                    [("etag", "\"episode-rev\""), ("x-heya-freshness", "fresh")],
                    Json(json!({
                        "revision": 1,
                        "record": {
                            "id":record,"language":"en-US","ids":{"tmdb_order":"100565/1/1"},"title":"Fixture",
                            "aliases":[],"genres":[],"ratings":[],"artwork":[],
                            "detail":{"kind":"anime_episode","data":{"series_id":"100565","season":1,"episode":1}},
                            "counts":{},"evidence":{},"policy":1
                        }
                    })),
                )
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let result = client
        .lookup(&Lookup {
            key: Uuid::from_u128(1),
            evidence: Discovery {
                kind: "anime_episode".into(),
                ids: [("tmdb_order".into(), "100565/1/1".into())].into(),
                ..Default::default()
            },
            candidate: None,
            entity_id: None,
            sections: Vec::new(),
        })
        .await
        .unwrap();
    let Submission::Pending(receipt) = result else {
        panic!("expected a private lookup receipt");
    };
    assert_eq!(receipt.id, id);
    assert_eq!(receipt.retry_after, Duration::from_secs(2));
    let result = client.lookup_status(receipt.id).await.unwrap();
    assert_eq!(result.entity_id, Some(record));
    assert!(matches!(
        result.state,
        heya_metadata_client::api::LookupState::Ready
    ));
    assert!(result.candidates.is_empty());
    assert!(result.error_code.is_none());
    let page = client
        .completions(&Cursor {
            stream_id: Some(stream),
            after: Some(1),
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!((page.stream_id, page.next, page.head), (stream, 2, 2));
    assert_eq!(page.completions[0].result.entity_id, Some(record));
    let Read::Found {
        value, fresh: true, ..
    } = client.record(record, None, None).await.unwrap()
    else {
        panic!("expected a fresh episode record");
    };
    let Detail::AnimeEpisode(episode) = value.record.detail else {
        panic!("expected an anime episode");
    };
    assert_eq!(
        (episode.series_id.as_str(), episode.season, episode.episode),
        ("100565", 1, 1)
    );
    assert!(value.record.lyrics.is_none());
    assert!(value.record.metrics.is_empty());
    task.abort();
}

#[tokio::test]
async fn prefixed_redirects_and_invalid_responses() {
    let id = Uuid::from_u128(123);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(
        &format!("http://{}/prefix", listener.local_addr().unwrap()),
        "synthetic-token",
    )
    .unwrap();
    let app = Router::new()
        .route(
            &format!("/prefix/v1/catalog/{}", Uuid::from_u128(1)),
            get(move || async move {
                (
                    StatusCode::PERMANENT_REDIRECT,
                    [(
                        header::LOCATION,
                        format!("/prefix/v1/catalog/{id}?language=da-DK"),
                    )],
                )
            }),
        )
        .route(
            &format!("/prefix/v1/catalog/{}", Uuid::from_u128(2)),
            get(move || async move {
                (
                    StatusCode::PERMANENT_REDIRECT,
                    [(
                        header::LOCATION,
                        format!("https://example.invalid/v1/catalog/{id}"),
                    )],
                )
            }),
        )
        .route(
            "/prefix/v1/discoveries",
            post(|| async { Json(json!({"request_id":"missing-state"})) }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    assert!(matches!(
        client.record(Uuid::from_u128(1), Some("da-DK"), None).await,
        Ok(Read::Redirect(target)) if target == id
    ));
    assert!(matches!(
        client.record(Uuid::from_u128(2), None, None).await,
        Err(Error::Protocol)
    ));
    assert!(matches!(
        client.discover(&Discovery::default()).await,
        Err(Error::Protocol)
    ));
    task.abort();
}

#[tokio::test]
async fn a_batch_read_tells_a_preview_from_a_record() {
    let record = Uuid::from_u128(331);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        "test-token",
    )
    .unwrap()
    .background();
    let preview = json!({"status":200,"reference":{"etag":"\"1\"","links":[],"edition":{
        "revision":1,"available_languages":[],"record":{
            "id":record,"title":"Only listed","language":"und","ids":{},"aliases":[],
            "genres":[],"ratings":[],"artwork":[],"detail":{"kind":"movie","data":{}},
            "counts":{},"evidence":{},"policy":1}}}});
    let app = Router::new().route(
        "/v1/exchange",
        post(move || async move { Json(json!({"records":[preview]})) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(!client.previewed(record, None));
    let page = client
        .bulk(&heya_metadata_client::api::CatalogBulk {
            ids: vec![record],
            language: None,
            depth: 0,
            queue_missing: false,
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(client.previewed(record, None));
    server.abort();
}

#[tokio::test]
async fn linked_record_returns_a_provider_receipt_before_it_has_an_etag() {
    let record = Uuid::from_u128(221);
    let id = Uuid::from_u128(222);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        "test-token",
    )
    .unwrap();
    let app = Router::new()
        .route(
            &format!("/v1/catalog/{record}"),
            get(move || async move {
                (
                    StatusCode::ACCEPTED,
                    [(header::RETRY_AFTER, "2")],
                    Json(json!({"state":"pending","request_id":id})),
                )
            }),
        )
        .route(
            &format!("/v1/requests/{id}"),
            get(move || async move {
                Json(json!({"state":"ready","attempts":1,"revision":1,"entity_id":record}))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let Read::Pending(receipt) = client.record(record, None, None).await.unwrap() else {
        panic!("expected a receipt")
    };
    assert_eq!(receipt.id, id);
    assert_eq!(receipt.retry_after, Duration::from_secs(2));
    assert_eq!(
        client.status(receipt.id).await.unwrap().entity_id,
        Some(record)
    );
    server.abort();
}
