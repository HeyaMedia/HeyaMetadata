use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    extract::Request,
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

#[derive(Clone)]
enum Fixture {
    Respond(StatusCode, Value),
    Block(Arc<Notify>),
}

type ResponseForUrl = Arc<dyn Fn(&reqwest::Url) -> Response + Send + Sync>;
type ResponseForRequest = Arc<dyn Fn(&Parts, &Bytes) -> Response + Send + Sync>;

#[derive(Default)]
struct State {
    routes: HashMap<u32, Fixture>,
    documents: HashMap<String, (Duration, ResponseForUrl)>,
    requests: HashMap<String, ResponseForRequest>,
    pauses: HashMap<String, Arc<Notify>>,
    paths: HashMap<String, usize>,
    calls: HashMap<(u32, String), usize>,
}

pub struct Movies {
    pub origin: String,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Movies {
    pub async fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let fixture = state.clone();
        let app = Router::new().fallback(move |request| respond(fixture.clone(), request));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            origin,
            state,
            task,
        }
    }

    pub fn calls(&self, movie: u32, language: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .calls
            .get(&(movie, language.into()))
            .copied()
            .unwrap_or_default()
    }

    pub fn empty(&self) -> bool {
        self.state.lock().unwrap().paths.is_empty()
    }

    pub fn reply(&self, movie: u32, code: u16, fields: Value) {
        self.state.lock().unwrap().routes.insert(
            movie,
            Fixture::Respond(StatusCode::from_u16(code).unwrap(), fields),
        );
    }

    pub fn document(&self, path: &str, body: Value) {
        self.route(path, StatusCode::OK, body, axum::http::HeaderMap::new());
    }

    pub fn route(
        &self,
        path: &str,
        status: StatusCode,
        body: Value,
        headers: axum::http::HeaderMap,
    ) {
        self.register(path, Duration::ZERO, move |_| {
            (status, headers.clone(), Json(body.clone())).into_response()
        });
    }

    pub fn json_route(
        &self,
        path: &str,
        body: impl Fn(&reqwest::Url) -> Value + Send + Sync + 'static,
    ) {
        self.register(path, Duration::ZERO, move |url| {
            Json(body(url)).into_response()
        });
    }

    pub fn request_route(
        &self,
        path: &str,
        reply: impl Fn(&Parts, &Bytes) -> Response + Send + Sync + 'static,
    ) {
        self.state
            .lock()
            .unwrap()
            .requests
            .insert(path.into(), Arc::new(reply));
    }

    pub fn json_after(&self, path: &str, body: Value, delay: Duration) {
        self.register(path, delay, move |_| Json(body.clone()).into_response());
    }

    pub fn paused_json(&self, path: &str, body: Value) -> Arc<Notify> {
        let pause = Arc::new(Notify::new());
        self.document(path, body);
        self.state
            .lock()
            .unwrap()
            .pauses
            .insert(path.into(), pause.clone());
        pause
    }

    pub fn image(&self, path: &str, data: Vec<u8>, delay: Duration) {
        self.register(path, delay, move |_| data.clone().into_response());
    }

    fn register(
        &self,
        path: &str,
        delay: Duration,
        handler: impl Fn(&reqwest::Url) -> Response + Send + Sync + 'static,
    ) {
        self.state
            .lock()
            .unwrap()
            .documents
            .insert(path.into(), (delay, Arc::new(handler)));
    }

    pub fn paths(&self) -> HashMap<String, usize> {
        self.state.lock().unwrap().paths.clone()
    }

    pub fn count(&self, path: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .paths
            .get(path)
            .copied()
            .unwrap_or_default()
    }

    pub fn block(&self, movie: u32) -> Arc<Notify> {
        let unblock = Arc::new(Notify::new());
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(movie, Fixture::Block(unblock.clone()));
        unblock
    }
}

impl Drop for Movies {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(state: Arc<Mutex<State>>, request: Request) -> Response {
    let url = reqwest::Url::parse(&format!("http://fixture{}", request.uri())).unwrap();
    let (configured, for_request, pause) = {
        let mut state = state.lock().unwrap();
        *state.paths.entry(url.path().into()).or_default() += 1;
        (
            state.documents.get(url.path()).cloned(),
            state.requests.get(url.path()).cloned(),
            state.pauses.get(url.path()).cloned(),
        )
    };
    if let Some(reply) = for_request {
        let (parts, body) = request.into_parts();
        return reply(&parts, &to_bytes(body, 64 * 1024).await.unwrap());
    }
    assert!(request.headers().get(header::AUTHORIZATION).is_none());
    assert_eq!(request.method(), axum::http::Method::GET);
    assert!(!url.query_pairs().any(|(key, _)| key == "apikey"));
    if let Some((delay, response)) = configured {
        if let Some(pause) = pause {
            tokio::time::timeout(Duration::from_secs(10), pause.notified())
                .await
                .expect("test released provider response");
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        return response(&url);
    }
    let Some(movie) = url
        .path()
        .strip_prefix("/3/movie/")
        .and_then(|id| id.parse::<u32>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let language = url
        .query_pairs()
        .find(|(key, _)| key == "language")
        .unwrap()
        .1
        .into_owned();
    let fixture = {
        let mut state = state.lock().unwrap();
        *state.calls.entry((movie, language)).or_default() += 1;
        state
            .routes
            .get(&movie)
            .cloned()
            .unwrap_or(Fixture::Respond(StatusCode::OK, json!({})))
    };
    match fixture {
        Fixture::Block(unblock) => {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(10), unblock.notified()).await;
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Fixture::Respond(code, fields) => {
            let mut document = json!({"id": movie, "title": format!("Fixture {movie}")});
            document
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let mut response = (code, Json(document)).into_response();
            if code == StatusCode::TOO_MANY_REQUESTS {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, "1".parse().unwrap());
            }
            response
        }
    }
}
