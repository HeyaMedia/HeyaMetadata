use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use reqwest::{Client, Method, RequestBuilder, header::HeaderMap};
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    process::Command as AsyncCommand,
    time::{sleep, timeout},
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);
const EVERY_PROVIDER: &str = "acoustid,anidb,anilist,anime_lists,apple,apple_music,coverart,deezer,\
    discogs,fanart,kitsu,lastfm,listenbrainz,lrclib,mal,musicbrainz,omdb,openopus,spotify,thexem,\
    tidal,tmdb,trakt,tvdb,tvmaze,wikidata,youtube";

pub async fn eventually<T>(description: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    timeout(WAIT, async {
        loop {
            if let Some(result) = check().await {
                return result;
            }
            sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Timed out waiting for {description}"))
}

async fn capture(command: &mut AsyncCommand, limit: Duration) -> Output {
    command.kill_on_drop(true).stdin(Stdio::null());
    let program = command.as_std().get_program().to_owned();
    timeout(limit, command.output())
        .await
        .unwrap_or_else(|_| panic!("Timed out running {program:?}"))
        .unwrap_or_else(|error| panic!("Could not run {program:?}: {error}"))
}

fn text(output: Output, operation: &str, succeeded: bool) -> String {
    assert_eq!(
        output.status.success(),
        succeeded,
        "{operation}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.code().is_some(),
        "{operation} ended by signal"
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub struct Container(String);

impl Container {
    pub async fn start(image: &str, args: &[&str], secret: (&str, &str)) -> Self {
        let container = Self(format!("heya-rust-test-{}", Uuid::new_v4()));
        let output = capture(
            AsyncCommand::new("docker")
                .args(["run", "--rm", "-d", "--name", &container.0, "-e", secret.0])
                .args(args)
                .arg(image)
                .env(secret.0, secret.1),
            Duration::from_secs(120),
        )
        .await;
        text(output, "start disposable container", true);
        container
    }

    pub async fn binding(&self, port: &str) -> std::net::SocketAddr {
        let output = capture(
            AsyncCommand::new("docker").args(["port", &self.0, port]),
            WAIT,
        )
        .await;
        let address: std::net::SocketAddr = text(output, "inspect test container port", true)
            .parse()
            .unwrap();
        assert!(address.ip().is_loopback());
        address
    }

    async fn exec(&self, args: &[&str]) -> Output {
        self.exec_within(args, WAIT).await
    }

    async fn exec_within(&self, args: &[&str], limit: Duration) -> Output {
        capture(
            AsyncCommand::new("docker")
                .args(["exec", &self.0])
                .args(args),
            limit,
        )
        .await
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let Ok(mut cleanup) = Command::new("docker")
            .args(["rm", "-f", "-v", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("Could not remove test container {}", self.0);
            return;
        };
        let deadline = Instant::now() + WAIT;
        while matches!(cleanup.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if !matches!(cleanup.try_wait(), Ok(Some(status)) if status.success()) {
            let _ = cleanup.kill();
            let _ = cleanup.wait();
            eprintln!("Could not confirm removal of test container {}", self.0);
        }
    }
}

pub struct Postgres {
    container: Container,
    base: String,
}

impl Postgres {
    pub async fn start(storage: &str) -> Self {
        let password = Uuid::new_v4().simple().to_string();
        let container = Container::start(
            "postgres:18-alpine",
            &[
                "--tmpfs",
                &format!("/var/lib/postgresql:rw,size={storage}"),
                "-p",
                "127.0.0.1::5432",
            ],
            ("POSTGRES_PASSWORD", &password),
        )
        .await;
        eventually("PostgreSQL readiness", async || {
            container
                .exec(&["pg_isready", "-qh", "127.0.0.1", "-U", "postgres"])
                .await
                .status
                .success()
                .then_some(())
        })
        .await;
        let address = container.binding("5432/tcp").await;
        Self {
            container,
            base: format!("postgres://postgres:{password}@{address}"),
        }
    }

    pub async fn restore<'a>(&'a self, source: &Database<'_>, name: &'a str) -> Database<'a> {
        assert!(
            std::ptr::eq(self, source.postgres),
            "restore a database from this disposable container"
        );
        let target = self.database(name).await;
        let file = format!("/tmp/heya-{}.sql", Uuid::new_v4());
        let dump = self
            .container
            .exec(&["pg_dump", "-U", "postgres", "--file", &file, source.name])
            .await;
        text(dump, "dump isolated database", true);
        let restore = self
            .container
            .exec(&[
                "psql",
                "-Xq",
                "-v",
                "ON_ERROR_STOP=1",
                "-U",
                "postgres",
                "-d",
                name,
                "-f",
                &file,
            ])
            .await;
        text(restore, "restore isolated database", true);
        target
    }

    pub fn maintenance(&self) -> Database<'_> {
        Database {
            postgres: self,
            name: "postgres",
        }
    }

    pub async fn database<'a>(&'a self, name: &'a str) -> Database<'a> {
        assert!(!name.is_empty() && name.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'_')));
        self.maintenance()
            .sql(&format!("CREATE DATABASE \"{name}\""))
            .await;
        Database {
            postgres: self,
            name,
        }
    }
}

pub struct Database<'a> {
    postgres: &'a Postgres,
    name: &'a str,
}

impl Database<'_> {
    pub fn url(&self) -> String {
        format!("{}/{}", self.postgres.base, self.name)
    }

    pub async fn sql(&self, sql: &str) -> String {
        self.sql_within(sql, WAIT).await
    }

    pub async fn sql_within(&self, sql: &str, limit: Duration) -> String {
        let output = self
            .postgres
            .container
            .exec_within(
                &[
                    "psql",
                    "-U",
                    "postgres",
                    "-d",
                    self.name,
                    "-XqAt",
                    "-v",
                    "ON_ERROR_STOP=1",
                    // The service keeps its tables in its own schema.
                    "-c",
                    "SET search_path=heya,public",
                    "-c",
                    sql,
                ],
                limit,
            )
            .await;
        text(output, "test SQL", true)
    }
}

pub struct Service {
    binary: PathBuf,
    database_variable: &'static str,
    url: String,
    pub settings: BTreeMap<&'static str, String>,
}

impl Service {
    pub fn metadata(url: String) -> Self {
        Self::new(
            env!("CARGO_BIN_EXE_heya-metadata"),
            "HEYA_METADATA_DATABASE_URL",
            url,
        )
    }

    pub fn new(binary: impl Into<PathBuf>, database_variable: &'static str, url: String) -> Self {
        Self {
            binary: binary.into(),
            database_variable,
            url,
            settings: BTreeMap::new(),
        }
    }

    fn command(&self, data: &Path) -> AsyncCommand {
        let mut command = AsyncCommand::new(&self.binary);
        command.env_clear();
        for key in ["PATH", "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("RUST_LOG", "info")
            .env("HEYA_DATA_DIR", data)
            .env("HEYA_METADATA_DATA_DIR", data)
            .envs(&self.settings)
            .env(self.database_variable, &self.url);
        // With fixtures the service asks only the providers that are listed.
        // A test that lists none of its own gets all of them. Without
        // fixtures nothing is added, so that no real provider is enabled.
        if self.settings.contains_key("HEYA_METADATA_FIXTURE_ORIGIN")
            && !self.settings.contains_key("HEYA_METADATA_ENABLED")
        {
            command.env("HEYA_METADATA_ENABLED", EVERY_PROVIDER);
        }
        command
            .current_dir(data)
            .kill_on_drop(true)
            .stdin(Stdio::null());
        command
    }

    pub async fn cli(&self, args: &[&str]) -> String {
        self.cli_result(args, true).await
    }

    pub async fn cli_result(&self, args: &[&str], success: bool) -> String {
        let output = self.cli_output(args).await;
        text(output, &format!("{args:?}"), success)
    }

    pub async fn cli_output(&self, args: &[&str]) -> Output {
        let data = tempfile::tempdir().unwrap();
        capture(self.command(data.path()).args(args), WAIT).await
    }

    pub async fn create_backend_account(&self, name: &str, library: &str) -> Value {
        use tokio::io::AsyncWriteExt;

        let password = Uuid::new_v4().simple().to_string();
        let data = tempfile::tempdir().unwrap();
        let mut child = self
            .command(data.path())
            .args(["user", "add", name, "--password-stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start user add");
        let output = timeout(WAIT, async {
            let mut input = child.stdin.take().unwrap();
            input
                .write_all(format!("{password}\n").as_bytes())
                .await
                .unwrap();
            drop(input);
            child.wait_with_output().await.unwrap()
        })
        .await
        .expect("user add timed out");
        text(output, "create fixture account", true);
        self.cli(&["user", "grant", name, library]).await;
        serde_json::json!({"username": name, "password": password})
    }

    pub async fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(args).await).expect("CLI JSON")
    }

    pub async fn start(&self, role: &str) -> RunningService {
        let data = tempfile::tempdir().unwrap();
        let log = File::create(data.path().join("service.log")).unwrap();
        let mut command = self.command(data.path());
        command
            .args(["--log-json", role])
            .stdout(Stdio::null())
            .stderr(log);
        if role == "serve" {
            command.args(["--listen", "127.0.0.1:0"]);
        }
        let child = command.spawn().expect("start service role");
        let mut running = RunningService {
            child,
            data,
            origin: None,
        };
        running.origin = timeout(WAIT, async {
            loop {
                assert!(
                    running.child.try_wait().unwrap().is_none(),
                    "{role} exited\n{}",
                    running.log()
                );
                for line in running.log().lines() {
                    let Ok(event) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let fields = &event["fields"];
                    if role == "serve"
                        && let Some(address) = fields["address"].as_str()
                    {
                        let address: std::net::SocketAddr =
                            address.parse().expect("HTTP service address");
                        assert!(address.ip().is_loopback());
                        return Some(format!("http://{address}"));
                    }
                    if (role == "worker" && fields["message"] == "worker started")
                        || (role == "cron" && fields["message"] == "scheduler started")
                    {
                        return None;
                    }
                }
                sleep(POLL).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{role} did not start\n{}", running.log()));
        running
    }
}

pub struct RunningService {
    child: tokio::process::Child,
    data: TempDir,
    origin: Option<String>,
}

impl RunningService {
    pub fn pid(&self) -> u32 {
        self.child.id().expect("running child")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.data.path().join("service.log")).unwrap_or_default()
    }

    pub fn api(&self) -> Api {
        Api {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() < 10
                        && attempt
                            .previous()
                            .first()
                            .is_some_and(|origin| origin.origin() == attempt.url().origin())
                    {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }))
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            origin: self.origin.clone().expect("HTTP service origin"),
        }
    }

    pub async fn stop(self) {
        self.finish(false).await;
    }
    pub async fn crash(self) {
        self.finish(true).await;
    }

    async fn finish(mut self, crash: bool) {
        let pid = self.child.id().expect("running child") as i32;
        let signal = if crash { libc::SIGKILL } else { libc::SIGTERM };
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "{}", self.log());
        let status = timeout(WAIT, self.child.wait())
            .await
            .unwrap_or_else(|_| panic!("Service did not stop\n{}", self.log()))
            .unwrap();
        if crash {
            assert_eq!(status.signal(), Some(libc::SIGKILL), "{}", self.log());
        } else {
            assert!(status.success(), "{status}\n{}", self.log());
        }
        assert!(
            !self.log().contains("could not dispatch deferred sources"),
            "{}",
            self.log()
        );
    }
}

#[derive(Clone)]
pub struct Api {
    client: Client,
    origin: String,
}

pub struct Reply {
    pub url: reqwest::Url,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("response JSON")
    }
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).expect("response UTF-8")
    }
}

impl Api {
    pub fn request(&self, method: Method, path: &str, token: Option<&str>) -> RequestBuilder {
        let request = self
            .client
            .request(method, format!("{}{path}", self.origin));
        if let Some(token) = token {
            request.bearer_auth(token)
        } else {
            request
        }
    }

    pub async fn get(&self, path: &str, code: u16) -> Reply {
        self.send(self.request(Method::GET, path, None), code).await
    }

    pub async fn authenticated(&self, token: &str, path: &str, code: u16) -> Value {
        self.send(self.request(Method::GET, path, Some(token)), code)
            .await
            .json()
    }

    pub async fn post(&self, token: &str, path: &str, body: &Value, code: u16) -> Value {
        self.send(
            self.request(Method::POST, path, Some(token))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            code,
        )
        .await
        .json()
    }

    pub async fn wait_ready(&self, token: &str, receipt: &Value) {
        let path = format!(
            "/v1/requests/{}",
            receipt["request_id"].as_str().expect("request ID")
        );
        eventually("request to become ready", async || {
            let progress = self.authenticated(token, &path, 200).await;
            match progress["state"].as_str().unwrap() {
                "running" | "queued" => None,
                "ready" => Some(()),
                _ => panic!("Unexpected request state: {progress}"),
            }
        })
        .await;
    }

    pub async fn discover(&self, token: &str, kind: &str, id: &str) -> String {
        self.discover_by(token, kind, "tmdb", id).await
    }

    pub async fn discover_by(&self, token: &str, kind: &str, scheme: &str, id: &str) -> String {
        let body = serde_json::json!({"kind": kind, "ids": { (scheme): id}, "language": "en-US"});
        let receipt = self.post(token, "/v1/discoveries", &body, 202).await;
        assert_eq!(receipt["state"], "pending");
        self.wait_ready(token, &receipt).await;
        let resolved = self.post(token, "/v1/discoveries", &body, 200).await;
        assert_eq!(resolved["state"], "resolved");
        resolved["entity_id"].as_str().unwrap().to_owned()
    }

    pub async fn send(&self, request: RequestBuilder, code: u16) -> Reply {
        let request = request.build().expect("valid HTTP request");
        let route = format!("{} {}", request.method(), request.url());
        let response = self
            .client
            .execute(request)
            .await
            .unwrap_or_else(|error| panic!("{route}: {error}"));
        let status = response.status().as_u16();
        let url = response.url().clone();
        let headers = response.headers().clone();
        let body = response.bytes().await.unwrap().to_vec();
        assert_eq!(
            status,
            code,
            "{route}\n{}",
            String::from_utf8_lossy(&body[..body.len().min(300)])
        );
        assert!(headers.contains_key("x-request-id"), "{route}");
        Reply { url, headers, body }
    }
}
