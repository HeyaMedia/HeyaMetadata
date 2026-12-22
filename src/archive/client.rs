use crate::response_body;
use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use reqwest::{Client, Url, header::HeaderValue};
use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

// Keep the error classification without logging a query URL or body.
#[derive(Debug)]
struct Transport(&'static str);
impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClickHouse transport error ({})", self.0)
    }
}
impl std::error::Error for Transport {}

fn transport(err: reqwest::Error) -> anyhow::Error {
    if err.is_timeout() {
        Transport("timeout").into()
    } else if err.is_connect() {
        Transport("connection").into()
    } else if err.is_body() || err.is_decode() {
        Transport("incomplete response").into()
    } else if err.is_request() {
        Transport("request interrupted").into()
    } else {
        anyhow::anyhow!("invalid ClickHouse request")
    }
}

pub(crate) fn transient(error: &anyhow::Error) -> bool {
    error.is::<Transport>()
}

// Every caller shares one connection pool. A client of its own made each query
// pay for a new TCP and TLS handshake.
fn transport_client(ca: Option<String>) -> Result<Client> {
    static SHARED: Mutex<Option<(Option<String>, Client)>> = Mutex::new(None);
    let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((trusted, client)) = shared.as_ref()
        && *trusted == ca
    {
        return Ok(client.clone());
    }
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        // Shorter than the server keeps an idle connection, since a request
        // that meets a closed one is not sent again.
        .pool_idle_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(120));
    if let Some(pem) = &ca {
        let ca = reqwest::Certificate::from_pem(pem.as_bytes())
            .context("invalid ClickHouse CA certificate")?;
        builder = builder.tls_certs_only([ca]);
    }
    let client = builder.build()?;
    *shared = Some((ca, client.clone()));
    Ok(client)
}

pub(crate) struct ClickHouse {
    client: Client,
    endpoint: Url,
    user: HeaderValue,
    key: HeaderValue,
    database: String,
}

impl ClickHouse {
    pub fn connect() -> Result<Self> {
        // A Compose password is only ever sent to the fixed local Compose origin.
        let local = std::env::var_os("HEYA_METADATA_CLICKHOUSE_URL").is_none()
            && std::env::var("HEYA_METADATA_DATABASE_URL").as_deref()
                == Ok("postgres://heya:local-dev-only@127.0.0.1:5470/heya_metadata");
        let origin = if local {
            "http://127.0.0.1:58123".to_owned()
        } else {
            std::env::var("HEYA_METADATA_CLICKHOUSE_URL")
                .context("set HEYA_METADATA_CLICKHOUSE_URL")?
        };
        let endpoint = Url::parse(&origin)
            .ok()
            .context("invalid ClickHouse endpoint")?;
        ensure!(
            (endpoint.scheme() == "https"
                || (endpoint.scheme() == "http"
                    && matches!(
                        endpoint.host_str(),
                        Some("localhost" | "127.0.0.1" | "[::1]")
                    )))
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none()
                && endpoint.path() == "/",
            "use an HTTPS ClickHouse origin or loopback HTTP without embedded credentials"
        );
        let database = if local {
            "heya_metadata".to_string()
        } else {
            std::env::var("HEYA_METADATA_CLICKHOUSE_DATABASE").unwrap_or_else(|_| "default".into())
        };
        ensure!(
            !database.is_empty()
                && database
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid ClickHouse database name"
        );
        let ca = std::env::var("HEYA_METADATA_CLICKHOUSE_CA_PEM").ok();
        ensure!(
            ca.is_none() || endpoint.scheme() == "https",
            "ClickHouse CA requires HTTPS"
        );
        let client = transport_client(ca)?;
        let (username, password) = if local {
            (
                "heya".to_string(),
                std::fs::read_to_string(".env.clickhouse-password")
                    .context("run make setup in the directory that owns the local Compose stack")?,
            )
        } else {
            (
                std::env::var("HEYA_METADATA_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
                std::env::var("HEYA_METADATA_CLICKHOUSE_PASSWORD").unwrap_or_default(),
            )
        };
        let user = HeaderValue::from_str(&username)?;
        let mut key = HeaderValue::from_str(password.trim_end())?;
        key.set_sensitive(true);
        Ok(Self {
            client,
            endpoint,
            user,
            key,
            database,
        })
    }

    pub async fn query(&self, sql: &str, params: &[(&str, &str)], data: Vec<u8>) -> Result<String> {
        self.query_with_limit(sql, params, data, 128 << 20).await
    }

    pub(crate) async fn query_with_limit(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        data: Vec<u8>,
        limit: usize,
    ) -> Result<String> {
        self.send(sql, params, data.into(), limit).await
    }

    async fn send(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        data: Bytes,
        limit: usize,
    ) -> Result<String> {
        let mut request = self
            .client
            .post(self.endpoint.clone())
            .header("X-ClickHouse-User", self.user.clone())
            .header("X-ClickHouse-Key", self.key.clone())
            .query(&[
                ("database", self.database.as_str()),
                ("wait_end_of_query", "1"),
            ]);
        for (name, value) in params {
            request = request.query(&[(format!("param_{name}"), value)]);
        }
        let request = if data.is_empty() {
            request.body(sql.to_owned())
        } else {
            request.query(&[("query", sql)]).body(data)
        };
        let response = request.send().await.map_err(transport)?;
        ensure!(
            response.status().is_success()
                && !response
                    .headers()
                    .contains_key("X-ClickHouse-Exception-Code"),
            "ClickHouse rejected request (HTTP {})",
            response.status().as_u16()
        );
        let body = response_body::read(response, limit)
            .await
            .map_err(|error| match error {
                response_body::Error::TooLarge => anyhow::anyhow!("ClickHouse response too large"),
                response_body::Error::Read(error) => transport(error),
            })?;
        String::from_utf8(body).context("invalid ClickHouse response")
    }
    /// Insert one gzip chunk of JSON rows. The table remembers the token, so
    /// sending the same chunk again after a lost answer changes nothing.
    pub(crate) async fn insert(&self, table: &str, token: &str, gzip: Bytes) -> Result<()> {
        let sql = format!("INSERT INTO {table} FORMAT JSONEachRow");
        let response = self
            .client
            .post(self.endpoint.clone())
            .header("X-ClickHouse-User", self.user.clone())
            .header("X-ClickHouse-Key", self.key.clone())
            .header("Content-Encoding", "gzip")
            .query(&[
                ("database", self.database.as_str()),
                ("wait_end_of_query", "1"),
                ("insert_deduplication_token", token),
                ("async_insert", "0"),
                ("max_insert_block_size", "10000000"),
                ("query", &sql),
            ])
            .body(gzip)
            .send()
            .await
            .map_err(transport)?;
        if response.status().is_success()
            && !response
                .headers()
                .contains_key("X-ClickHouse-Exception-Code")
        {
            return Ok(());
        }
        let status = response.status().as_u16();
        let code = response
            .headers()
            .get("X-ClickHouse-Exception-Code")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("none")
            .to_owned();
        // Too many parts, too many queries, or short of memory. All pass.
        if matches!(code.as_str(), "252" | "202" | "241") {
            return Err(Transport("busy").into());
        }
        anyhow::bail!("ClickHouse refused rows for {table} (HTTP {status}, code {code})")
    }
    pub async fn execute(&self, sql: &str, body: Vec<u8>) -> Result<()> {
        self.execute_bytes(sql, body.into()).await
    }
    pub(crate) async fn execute_bytes(&self, sql: &str, body: Bytes) -> Result<()> {
        ensure!(
            self.send(sql, &[], body, 128 << 20)
                .await?
                .trim()
                .is_empty(),
            "unexpected ClickHouse write response"
        );
        Ok(())
    }
}
