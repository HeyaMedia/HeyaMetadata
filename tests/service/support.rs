use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, header::HeaderMap};
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    process::Command as AsyncCommand,
    sync::OnceCell,
    time::{sleep, timeout},
};
use uuid::Uuid;

/// How long a test waits for a state before it counts as stuck. A slow or busy
/// machine must reach the state within it, so no test may measure with it.
const WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);
const EVERY_PROVIDER: &str = "anidb,anilist,anime_lists,apple,apple_music,coverart,deezer,\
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
    assert_ne!(
        output.status.code(),
        Some(86),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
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

/// The server that all tests share.
static SHARED: OnceCell<Arc<Server>> = OnceCell::const_new();

/// The migrated database that the others are copied from.
const TEMPLATE: &str = "migrated";

/// PostgreSQL runs until its standard input closes. That happens at the end of
/// the test program too, however it ends, so no container stays behind.
/// Nothing here has to survive a crash.
const SCRIPT: &str = "docker-entrypoint.sh postgres \
    -c fsync=off -c full_page_writes=off -c wal_level=minimal -c max_wal_senders=0 \
    -c max_connections=1000 >/tmp/postgres.log 2>&1 & exec cat >/dev/null";

/// A container with PostgreSQL.
struct Server {
    name: String,
    base: String,
    container: Child,
    template: OnceCell<()>,
}

impl Server {
    async fn start() -> Self {
        let password = Uuid::new_v4().simple().to_string();
        let name = format!("heya-rust-test-{}", Uuid::new_v4());
        let container = Command::new("docker")
            .args([
                "run",
                "--rm",
                "-i",
                "--name",
                &name,
                "--tmpfs",
                "/var/lib/postgresql:rw,size=6g",
                // Parallel queries of all tests share it.
                "--shm-size",
                "1g",
                "-p",
                "127.0.0.1::5432",
                "-e",
                "POSTGRES_PASSWORD",
                "--entrypoint",
                "sh",
                "postgres:18-alpine",
                "-c",
                SCRIPT,
            ])
            .env("POSTGRES_PASSWORD", &password)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("start disposable PostgreSQL");
        let mut server = Self {
            name,
            base: String::new(),
            container,
            template: OnceCell::new(),
        };
        eventually("PostgreSQL readiness", async || {
            if let Some(status) = server.container.try_wait().unwrap() {
                panic!("disposable PostgreSQL ended: {status}");
            }
            server
                .exec(&["pg_isready", "-qh", "127.0.0.1", "-U", "postgres"])
                .await
                .status
                .success()
                .then_some(())
        })
        .await;
        let output = capture(
            AsyncCommand::new("docker").args(["port", &server.name, "5432/tcp"]),
            WAIT,
        )
        .await;
        let address: std::net::SocketAddr = text(output, "inspect test container port", true)
            .parse()
            .unwrap();
        assert!(address.ip().is_loopback());
        server.base = format!("postgres://postgres:{password}@{address}");
        server
    }

    /// Run a statement that belongs to no test database.
    async fn run(&self, sql: &str) {
        let output = self
            .exec(&[
                "psql",
                "-U",
                "postgres",
                "-Xqc",
                sql,
                "-v",
                "ON_ERROR_STOP=1",
            ])
            .await;
        text(output, sql, true);
    }

    /// Migrate the template once, with the service itself. PostgreSQL copies
    /// only a database that nobody uses, so it takes no connections afterwards.
    async fn template(&self) {
        self.template
            .get_or_init(|| async {
                self.run(&format!("CREATE DATABASE {TEMPLATE}")).await;
                Service::metadata(format!("{}/{TEMPLATE}", self.base))
                    .cli(&["migrate"])
                    .await;
                self.run(&format!(
                    "ALTER DATABASE {TEMPLATE} WITH ALLOW_CONNECTIONS false"
                ))
                .await;
            })
            .await;
    }

    async fn exec(&self, args: &[&str]) -> Output {
        self.exec_within(args, WAIT).await
    }

    async fn exec_within(&self, args: &[&str], limit: Duration) -> Output {
        capture(
            AsyncCommand::new("docker")
                .args(["exec", &self.name])
                .args(args),
            limit,
        )
        .await
    }
}

/// The databases of one test, on the server that all tests share. They go away
/// with it.
///
/// They are copies of one template, so tables have the same number in each: a
/// query on `pg_locks` or `pg_stat_activity` has to name its database.
pub struct Postgres {
    server: Arc<Server>,
    databases: Mutex<Vec<String>>,
}

impl Postgres {
    pub async fn start() -> Self {
        let server = SHARED
            .get_or_init(|| async { Arc::new(Server::start().await) })
            .await;
        Self {
            server: server.clone(),
            databases: Mutex::default(),
        }
    }

    /// A new database with every migration.
    pub async fn database(&self, name: &str) -> Database<'_> {
        assert!(!name.is_empty() && name.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'_')));
        self.server.template().await;
        let name = format!("{name}_{}", Uuid::new_v4().simple());
        self.server
            .run(&format!("CREATE DATABASE \"{name}\" TEMPLATE {TEMPLATE}"))
            .await;
        self.databases.lock().unwrap().push(name.clone());
        Database {
            server: &self.server,
            name,
        }
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        for name in self.databases.lock().unwrap().drain(..) {
            let drop = format!("DROP DATABASE \"{name}\" WITH (FORCE)");
            let dropped = Command::new("docker")
                .args(["exec", &self.server.name])
                .args(["psql", "-U", "postgres", "-Xqc", &drop])
                .status();
            if !dropped.is_ok_and(|status| status.success()) {
                eprintln!("Could not remove the database {name}");
            }
        }
    }
}

pub struct Database<'a> {
    server: &'a Server,
    name: String,
}

impl Database<'_> {
    pub fn url(&self) -> String {
        format!("{}/{}", self.server.base, self.name)
    }

    pub async fn sql(&self, sql: &str) -> String {
        self.sql_within(sql, WAIT).await
    }

    pub async fn sql_within(&self, sql: &str, limit: Duration) -> String {
        let output = self
            .server
            .exec_within(
                &[
                    "psql",
                    "-U",
                    "postgres",
                    "-d",
                    &self.name,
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
        for key in [
            "PATH",
            "DYLD_LIBRARY_PATH",
            "LD_LIBRARY_PATH",
            "TMPDIR",
            "LLVM_PROFILE_FILE",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("RUST_LOG", "info")
            .env("HEYA_TEST_LOOPBACK", "1")
            // No test asks GitHub.
            .env("HEYA_METADATA_RELEASES", "off")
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

    pub async fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(args).await).expect("CLI JSON")
    }

    pub async fn start(&self, role: &str) -> RunningService {
        let ready = match role {
            "worker" => Some("worker started"),
            "cron" => Some("scheduler started"),
            _ => None,
        };
        self.start_until(role, ready).await
    }

    /// Start a role and wait for its address, or for a message in its log.
    pub async fn start_until(&self, role: &str, ready: Option<&str>) -> RunningService {
        let data = tempfile::tempdir().unwrap();
        let log = File::create(data.path().join("service.log")).unwrap();
        let mut command = self.command(data.path());
        command
            .args(["--log-json", role])
            .env("HEYA_TEST_PARENT_PIPE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log);
        if role == "serve" {
            command.args(["--listen", "127.0.0.1:0"]);
        }
        // Even an empty queue starts the public news and music feeds. A lock
        // or queue test supplies no providers, so give it an empty fixture.
        let worker = role == "worker"
            || self
                .settings
                .get("HEYA_METADATA_WORKER")
                .is_some_and(|value| matches!(value.as_str(), "true" | "1"));
        if worker && !self.settings.contains_key("HEYA_METADATA_FIXTURE_ORIGIN") {
            command.env("HEYA_METADATA_FIXTURE_ORIGIN", "http://127.0.0.1:1");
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
                    if ready.is_some_and(|ready| {
                        fields["message"]
                            .as_str()
                            .is_some_and(|message| message.starts_with(ready))
                    }) {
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

    /// End it at once, as a crash does.
    pub async fn kill(mut self) {
        self.child.kill().await.expect("kill service role");
    }

    pub fn log(&self) -> String {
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

    pub async fn stop(mut self) {
        let pid = self.child.id().expect("running child") as i32;
        assert_eq!(
            unsafe { libc::kill(pid, libc::SIGTERM) },
            0,
            "{}",
            self.log()
        );
        let status = timeout(WAIT, self.child.wait())
            .await
            .unwrap_or_else(|_| panic!("Service did not stop\n{}", self.log()))
            .unwrap();
        assert!(status.success(), "{status}\n{}", self.log());
        assert!(
            !self.log().contains("could not dispatch deferred sources"),
            "{}",
            self.log()
        );
    }
}

impl Drop for RunningService {
    fn drop(&mut self) {
        // Closing the test pipe asks a live service to drain and flush coverage.
        // On timeout kill_on_drop still applies. Never panic while unwinding.
        if self.child.id().is_none() {
            return;
        }
        drop(self.child.stdin.take());
        let began = std::time::Instant::now();
        while began.elapsed() < Duration::from_secs(3) {
            let status = self.child.try_wait();
            if !matches!(status, Ok(None)) {
                if matches!(status, Ok(Some(code)) if code.code() == Some(86)) {
                    if std::thread::panicking() {
                        eprintln!("{}", self.log());
                        return;
                    }
                    panic!("{}", self.log());
                }
                if began.elapsed() >= Duration::from_secs(1) {
                    eprintln!("service stopped in {:?}", began.elapsed());
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!("service did not stop after its test pipe closed, killing it");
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
    pub fn origin(&self) -> &str {
        &self.origin
    }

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

    pub async fn read_json(&self, path: &str, code: u16) -> Value {
        self.send(self.request(Method::GET, path, None), code)
            .await
            .json()
    }

    pub async fn post(&self, path: &str, body: &Value, code: u16) -> Value {
        self.send(
            self.request(Method::POST, path, None)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            code,
        )
        .await
        .json()
    }

    pub async fn wait_ready(&self, receipt: &Value) {
        let path = format!(
            "/v1/requests/{}",
            receipt["request_id"].as_str().expect("request ID")
        );
        eventually("request to become ready", async || {
            let progress = self.read_json(&path, 200).await;
            match progress["state"].as_str().unwrap() {
                "running" | "queued" => None,
                "ready" => Some(()),
                _ => panic!("Unexpected request state: {progress}"),
            }
        })
        .await;
    }

    pub async fn discover(&self, kind: &str, id: &str) -> String {
        self.discover_by(kind, "tmdb", id).await
    }

    pub async fn discover_by(&self, kind: &str, scheme: &str, id: &str) -> String {
        let body = serde_json::json!({"kind": kind, "ids": { (scheme): id}, "language": "en-US"});
        let receipt = self.post("/v1/discoveries", &body, 202).await;
        assert_eq!(receipt["state"], "pending");
        self.wait_ready(&receipt).await;
        let resolved = self.post("/v1/discoveries", &body, 200).await;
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
