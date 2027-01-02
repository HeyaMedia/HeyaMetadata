//! Loopback wire tests for client control flow that the read-only CLI never triggers.
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use heya_metadata_client::{
    Client, Error, Read, Submission, Uuid,
    api::{Detail, Discovery, Lookup},
};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn receipts_etags_redirects_and_errors() {
    let id = Uuid::from_u128(123);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}/prefix", listener.local_addr().unwrap())).unwrap();
    let app=Router::new()
        .route("/prefix/v1/discoveries",post(move|headers:HeaderMap,Json(query):Json<Discovery>|async move{
            assert!(!headers.contains_key(header::AUTHORIZATION));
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
async fn receipts_are_polled_together_without_credentials() {
    let id = Uuid::from_u128(123);
    let record = Uuid::from_u128(456);
    let missing = Uuid::from_u128(789);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!(
        "http://{}/prefix/",
        listener.local_addr().unwrap()
    ))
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
            "/prefix/v1/exchange",
            post(move |headers: HeaderMap,Json(input): Json<serde_json::Value>| async move {
                assert!(!headers.contains_key(header::AUTHORIZATION));
                assert_eq!(input["receipts"],json!([id,missing]));
                Json(json!({"receipts":[{"status":200,"result":completed},{"status":404,"code":"request_not_found"}]}))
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
    let results = client.lookup_results(&[id, missing]).await.unwrap();
    assert_eq!(results[0].as_ref().unwrap().entity_id, Some(record));
    assert!(results[1].is_none());
    assert!(client.lookup_results(&[id; 65]).await.is_err());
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
    let client = Client::new(&format!("http://{}/prefix", listener.local_addr().unwrap())).unwrap();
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
async fn linked_record_returns_a_provider_receipt_before_it_has_an_etag() {
    let record = Uuid::from_u128(221);
    let id = Uuid::from_u128(222);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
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

/// A proxy that refuses everything for a while, in its own words.
#[tokio::test]
async fn too_many_requests_hold_all_of_them_and_lose_none() {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };
    let first = Arc::new(Mutex::new(None::<Instant>));
    let early = Arc::new(AtomicUsize::new(0));
    let (began, soon) = (first.clone(), early.clone());
    let app = Router::new().fallback(move || {
        let since = began
            .lock()
            .unwrap()
            .get_or_insert_with(Instant::now)
            .elapsed();
        // The rest of the first ones is on its way already.
        if since > Duration::from_millis(500) && since < Duration::from_millis(1900) {
            soon.fetch_add(1, Ordering::SeqCst);
        }
        async move {
            if since < Duration::from_millis(1900) {
                let page = "<html>Error 1015</html>";
                let wait = [(header::RETRY_AFTER, "2")];
                return (StatusCode::TOO_MANY_REQUESTS, wait, page).into_response();
            }
            Json(json!([])).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let person = Client::new(&base).unwrap();
    let client = person.clone().background();
    let search = heya_metadata_client::api::Search {
        q: "Quiet Harbour".into(),
        ..Default::default()
    };
    let asks: Vec<_> = (0..20)
        .map(|_| {
            let (client, search) = (client.clone(), search.clone());
            tokio::spawn(async move { client.search(&search).await })
        })
        .collect();
    for ask in asks {
        assert!(ask.await.unwrap().unwrap().is_empty());
    }
    assert_eq!(early.load(Ordering::SeqCst), 0, "asked during the pause");
    assert!(person.search(&search).await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn a_program_says_its_name_and_version_and_nothing_else() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (send, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let agent = headers.get(header::USER_AGENT).cloned();
        send.send(agent.map(|a| a.to_str().unwrap().to_owned()))
            .unwrap();
        async { StatusCode::NOT_FOUND }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (client, wanted) in [
        (
            Client::for_program(&base, "heya-server", "0.1.63"),
            Some("heya-server/0.1.63"),
        ),
        // What does not belong in the header is left out.
        (
            Client::for_program(&base, "my player\n", "2 (x)"),
            Some("myplayer/2x"),
        ),
        (Client::for_program(&base, "", "0.1.63"), None),
        (Client::new(&base), None),
    ] {
        let client = client.unwrap();
        let _ = client.limits().await;
        assert_eq!(seen.recv().await.unwrap().as_deref(), wanted);
        // Documents are read by a connection of their own.
        let _ = client.record(Uuid::from_u128(7), None, None).await;
        assert_eq!(seen.recv().await.unwrap().as_deref(), wanted);
    }
    task.abort();
}
