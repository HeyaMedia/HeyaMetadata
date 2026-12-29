//! Tells a media server the public address it asks from, and tries one port
//! there. It connects only to that address, keeps nothing and logs no address.
use super::{ApiError, browse};
use aide::{
    OperationInput,
    axum::{ApiRouter, routing::post_with},
};
use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts},
    http::{StatusCode, request::Parts},
};
use heya_metadata_api::Problem;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Mutex, Semaphore},
    time::{sleep_until, timeout},
};

const CONNECT: Duration = Duration::from_secs(3);
const WAIT: Duration = Duration::from_secs(5);
/// A proxy before the server can add many headers.
const MOST_BYTES: u64 = 8 * 1024;
/// Checks in progress at once, for everybody together.
static PLACES: Semaphore = Semaphore::const_new(8);

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/reach",
        post_with(check, |op| {
            op.id("reach")
                .tag("Service")
                .summary("Read your public address and check one port there")
                .description("Send `{}` to read only the address. With `port` and `secret` it connects to that port of the address that asks, and nowhere else, and sends `GET /v1/server/reach?challenge=<64 hex digits>` over plain HTTP. The server there must answer 200 with the hex SHA-256 of `heya-reach-v1`, the 32 bytes of the secret and the 32 bytes of the challenge, with a `Content-Length` and not in chunks. Make a new secret for each check. At port 443 most servers speak TLS only, so no answer there gives `open: null`. With `name` it also looks that name up, and asks the same question over HTTPS at your address with that name, where the certificate has to be valid. Needs no token. Nothing is stored.")
                .response::<200, Json<Reach>>()
                .response::<400, Json<Problem>>()
                .response::<429, Json<Problem>>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ReachRequest")]
pub(super) struct Ask {
    /// 80, 443, or from 1024.
    port: Option<u16>,
    /// 32 random bytes as 64 lower-case hex digits. Required with `port`.
    secret: Option<String>,
    /// A domain that should lead to the caller. Only with `port`.
    name: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(super) struct Reach {
    /// The public address of the caller. Null when the service cannot tell.
    address: Option<IpAddr>,
    /// Whether the caller's own server answered at the port. Null when no port
    /// was asked for, or when the service cannot tell.
    open: Option<bool>,
    /// The service has the same public address as the caller. Then an answer
    /// shows that the router forwards the port, and not that it can be reached
    /// from elsewhere. No answer shows nothing. Null when no port was asked for,
    /// or when the service does not know its own address.
    same_address: Option<bool>,
    /// Whether the name has the address of the caller. Null without a name.
    leads_here: Option<bool>,
    /// Whether the caller's own server answered over HTTPS with a valid
    /// certificate for the name. Null without a name, or when no answer came at
    /// all and the service has the same public address.
    secure: Option<bool>,
}

impl Reach {
    /// Only the address, or not even that.
    fn address(address: Option<IpAddr>) -> Self {
        Self {
            address,
            open: None,
            same_address: None,
            leads_here: None,
            secure: None,
        }
    }
}

/// The public address of the caller, when Cloudflare vouches for it.
struct Caller(Option<IpAddr>);
impl OperationInput for Caller {}
impl<S: Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        let address = browse::vouched(&parts.headers, peer.map(|peer| peer.0.ip()));
        Ok(Self(address.filter(|ip| public(*ip))))
    }
}

/// An address on the internet that is no part of Cloudflare.
fn public(ip: IpAddr) -> bool {
    let assigned = match ip.to_canonical() {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        // Without Teredo, documentation and 6to4.
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            a & 0xe000 == 0x2000
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && !(a == 0x3fff && b < 0x1000)
        }
    };
    assigned && !browse::edge(ip)
}

/// Low ports belong to mail, remote sign-in and the like.
fn may_try(port: u16) -> bool {
    matches!(port, 80 | 443 | 1024..)
}

async fn check(Caller(address): Caller, Json(ask): Json<Ask>) -> Result<Json<Reach>, ApiError> {
    let invalid = || ApiError::new(StatusCode::BAD_REQUEST, "invalid_parameters");
    let wanted = match (ask.port, ask.secret) {
        (None, None) => None,
        (Some(port), Some(secret)) if may_try(port) => {
            Some((port, bytes(&secret).ok_or_else(invalid)?))
        }
        _ => return Err(invalid()),
    };
    let name = match ask.name {
        None => None,
        Some(name) if wanted.is_some() => Some(domain(&name).ok_or_else(invalid)?),
        Some(_) => return Err(invalid()),
    };
    let Some(address) = address else {
        return Ok(Json(Reach::address(None)));
    };
    let Some((port, secret)) = wanted else {
        return Ok(Json(Reach::address(Some(address))));
    };
    // Telling an address costs nothing and is not counted. The service asks that
    // of itself, and shares its address with a server in the same home.
    if !browse::may_reach(address) {
        return Err(super::too_many_requests());
    }
    let _place = PLACES
        .try_acquire()
        .map_err(|_| super::too_many_requests())?;
    let end = tokio::time::Instant::now() + WAIT;
    let to = SocketAddr::new(address, port);
    let (plain, secure, leads_here) = tokio::join!(
        knock(to, &secret),
        async {
            match &name {
                Some(name) => Some(knock_with_tls(to, name, &secret).await),
                None => None,
            }
        },
        async {
            match &name {
                Some(name) => Some(leads_to(name, address).await),
                None => None,
            }
        }
    );
    let open = plain || secure == Some(true);
    if !open {
        // Every "no" takes the same time. It must not tell whether a port of a
        // neighbour behind the same address is closed, filtered or in use.
        sleep_until(end).await;
    }
    let same_address = own_address(address.is_ipv4())
        .await
        .map(|own| same_home(own, address));
    let sure = open || same_address == Some(false);
    Ok(Json(Reach {
        leads_here,
        secure: secure.filter(|_| sure),
        ..result(address, port, open, same_address)
    }))
}

/// A "no" counts only from another home, and where plain HTTP can be expected.
fn result(address: IpAddr, port: u16, open: bool, same_address: Option<bool>) -> Reach {
    let sure = open || same_address == Some(false) && port != 443;
    Reach {
        address: Some(address),
        open: sure.then_some(open),
        same_address,
        ..Reach::address(None)
    }
}

/// Every device of a home has an IPv6 address of its own in the same /64.
fn same_home(own: IpAddr, other: IpAddr) -> bool {
    match (own.to_canonical(), other.to_canonical()) {
        (IpAddr::V6(own), IpAddr::V6(other)) => own.segments()[..4] == other.segments()[..4],
        (own, other) => own == other,
    }
}

fn bytes(text: &str) -> Option<[u8; 32]> {
    let plain = text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    hex::decode(text).ok().filter(|_| plain)?.try_into().ok()
}

fn proof(secret: &[u8; 32], challenge: &[u8; 32]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"heya-reach-v1");
    hash.update(secret);
    hash.update(challenge);
    hex::encode(hash.finalize())
}

/// Whether the server that knows the secret answers there.
async fn knock(to: SocketAddr, secret: &[u8; 32]) -> bool {
    let mut challenge = [0; 32];
    challenge[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    challenge[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let talk = async {
        let mut stream = timeout(CONNECT, TcpStream::connect(to)).await.ok()?.ok()?;
        let request = format!(
            "GET /v1/server/reach?challenge={} HTTP/1.1\r\nHost: {to}\r\nConnection: close\r\n\r\n",
            hex::encode(challenge)
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut answer = Vec::new();
        // One byte more shows an answer that is too long.
        let mut most = stream.take(MOST_BYTES + 1);
        most.read_to_end(&mut answer).await.ok()?;
        let answer = std::str::from_utf8(&answer).ok()?;
        let (head, body) = answer.split_once("\r\n\r\n")?;
        Some(
            answer.len() as u64 <= MOST_BYTES
                && head.starts_with("HTTP/1.1 200 ")
                && body.trim() == proof(secret, &challenge),
        )
    };
    matches!(timeout(WAIT, talk).await, Ok(Some(true)))
}

/// The name when it can be a domain on the internet, in lower case.
fn domain(name: &str) -> Option<String> {
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let (_, last) = name.rsplit_once('.')?;
    (name.len() <= 253 && name.split('.').all(label) && last.parse::<u32>().is_err())
        .then(|| name.to_ascii_lowercase())
}

/// Whether the name has this address. It only compares and never connects to
/// what it finds.
async fn leads_to(name: &str, address: IpAddr) -> bool {
    // With the dot at the end, the resolver does not try the names of its own
    // network first.
    let name = format!("{name}.");
    match timeout(CONNECT, tokio::net::lookup_host((name.as_str(), 443))).await {
        Ok(Ok(mut found)) => found.any(|at| at.ip().to_canonical() == address),
        _ => false,
    }
}

/// The same question over HTTPS. It connects to `to`, whatever the name says.
async fn knock_with_tls(to: SocketAddr, name: &str, secret: &[u8; 32]) -> bool {
    let mut challenge = [0; 32];
    challenge[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    challenge[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let talk = async {
        let mut answer = crate::loopback::guard(reqwest::Client::builder().no_proxy())
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .resolve(name, to)
            .build()
            .ok()?
            .get(format!("https://{name}:{}/v1/server/reach", to.port()))
            .query(&[("challenge", hex::encode(challenge))])
            .send()
            .await
            .ok()?;
        if answer.status() != reqwest::StatusCode::OK {
            return None;
        }
        let mut body = Vec::new();
        while let Some(part) = answer.chunk().await.ok()? {
            body.extend_from_slice(&part);
            if body.len() > 1024 {
                return None;
            }
        }
        Some(std::str::from_utf8(&body).ok()?.trim() == proof(secret, &challenge))
    };
    matches!(timeout(WAIT, talk).await, Ok(Some(true)))
}

/// The public address of this service over IPv4 or IPv6, which it learns by
/// asking itself through Cloudflare. A home connection changes its address now
/// and then. None when it cannot tell, which is asked again sooner.
async fn own_address(v4: bool) -> Option<IpAddr> {
    type Known = Mutex<Option<(Instant, Option<IpAddr>)>>;
    static KNOWN: [Known; 2] = [Mutex::const_new(None), Mutex::const_new(None)];
    let mut known = KNOWN[usize::from(v4)].lock().await;
    if let Some((at, address)) = *known
        && at.elapsed() < Duration::from_secs(if address.is_some() { 600 } else { 60 })
    {
        return address;
    }
    let address = ask_own_address(v4).await;
    *known = Some((Instant::now(), address));
    address
}

async fn ask_own_address(v4: bool) -> Option<IpAddr> {
    #[derive(Deserialize)]
    struct Told {
        address: Option<IpAddr>,
    }
    let from: IpAddr = if v4 {
        std::net::Ipv4Addr::UNSPECIFIED.into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    let client = crate::loopback::guard(reqwest::Client::builder().no_proxy())
        .local_address(from)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CONNECT)
        .build()
        .ok()?;
    let answer = client
        .post(super::public_address("/v1/reach"))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await;
    let answer = answer.ok()?.error_for_status().ok()?;
    let told: Told = serde_json::from_slice(&answer.bytes().await.ok()?).ok()?;
    told.address.filter(|ip| ip.is_ipv4() == v4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    const SECRET: [u8; 32] = [0xab; 32];

    /// A server that answers once with what `reply` makes of the challenge.
    async fn server(reply: impl Fn([u8; 32]) -> String + Send + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut sent = vec![0; 1024];
            let n = stream.read(&mut sent).await.unwrap();
            let sent = String::from_utf8(sent[..n].to_vec()).unwrap();
            let rest = sent
                .strip_prefix("GET /v1/server/reach?challenge=")
                .unwrap();
            let challenge = bytes(rest.split(' ').next().unwrap()).unwrap();
            let _ = stream.write_all(reply(challenge).as_bytes()).await;
        });
        at
    }

    #[tokio::test]
    async fn only_the_server_with_the_secret_counts() {
        let good = |c: [u8; 32]| format!("HTTP/1.1 200 OK\r\n\r\n{}", proof(&SECRET, &c));
        assert!(knock(server(good).await, &SECRET).await);
        type Reply = fn([u8; 32]) -> String;
        let others: [Reply; 5] = [
            |c| format!("HTTP/1.1 200 OK\r\n\r\n{}", proof(&[1; 32], &c)),
            |c| format!("HTTP/1.1 200 OK\r\n\r\n{}", hex::encode(c)),
            |c| format!("HTTP/1.1 302 Found\r\n\r\n{}", proof(&SECRET, &c)),
            |c| {
                let long = " ".repeat(9000);
                format!("HTTP/1.1 200 OK\r\n\r\n{}{long}", proof(&SECRET, &c))
            },
            |_| "SSH-2.0-OpenSSH\r\n".into(),
        ];
        for other in others {
            assert!(!knock(server(other).await, &SECRET).await);
        }
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = closed.local_addr().unwrap();
        drop(closed);
        assert!(!knock(at, &SECRET).await);
    }

    #[test]
    fn it_knocks_on_the_internet_only() {
        for ip in ["8.8.8.8", "172.32.0.1", "2a01:4f8::1"] {
            assert!(public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::ffff:192.168.1.1",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "64:ff9b::a00:1",
            "2001::1",
            "2001:db8::1",
            "2002:a00:1::1",
            // Cloudflare, also when a Worker asks.
            "104.16.0.1",
            "2606:4700::1111",
            "2a06:98c0:3600::103",
        ] {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn ports_and_secrets() {
        for port in [80, 443, 1024, 3070, 65535] {
            assert!(may_try(port), "{port}");
        }
        for port in [0, 22, 25, 445, 1023] {
            assert!(!may_try(port), "{port}");
        }
        assert_eq!(bytes(&"ab".repeat(32)), Some(SECRET));
        for wrong in ["", "ab", &"AB".repeat(32), &"zz".repeat(32)] {
            assert_eq!(bytes(wrong), None);
        }
    }

    #[test]
    fn a_name_is_a_domain_on_the_internet() {
        assert_eq!(
            domain("Heya.Example.com").as_deref(),
            Some("heya.example.com")
        );
        for wrong in [
            "", "heya", "8.8.8.8", "a..com", "-a.com", "a.com:1", "a.com/x", "a@b.com",
        ] {
            assert_eq!(domain(wrong), None, "{wrong}");
        }
    }

    /// A server without a certificate is open, and not secure.
    #[tokio::test]
    async fn plain_http_is_not_taken_for_a_certificate() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 1024]).await;
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
        });
        assert!(!knock_with_tls(at, "localhost", &SECRET).await);
    }

    #[test]
    fn a_no_counts_only_when_it_is_sure() {
        let ip = "8.8.8.8".parse().unwrap();
        for same in [Some(true), Some(false), None] {
            assert_eq!(result(ip, 443, true, same).open, Some(true));
            assert_eq!(result(ip, 443, false, same).open, None);
        }
        assert_eq!(result(ip, 3070, false, Some(false)).open, Some(false));
        assert_eq!(result(ip, 3070, false, Some(true)).open, None);
        assert_eq!(result(ip, 3070, false, None).open, None);
    }

    #[test]
    fn a_home_has_one_ipv4_address_or_one_ipv6_network() {
        let same = |a: &str, b: &str| same_home(a.parse().unwrap(), b.parse().unwrap());
        assert!(same("8.8.8.8", "8.8.8.8"));
        assert!(!same("8.8.8.8", "8.8.8.9"));
        assert!(same("2a01:4f8:1:2::1", "2a01:4f8:1:2:ffff::9"));
        assert!(!same("2a01:4f8:1:2::1", "2a01:4f8:1:3::1"));
        assert!(!same("8.8.8.8", "2a01:4f8::1"));
    }

    /// Who asks without Cloudflare learns nothing and moves nothing.
    #[tokio::test]
    async fn a_direct_caller_is_not_told_an_address() {
        use tower::ServiceExt;
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unreachable").unwrap();
        let app = crate::http::router(pool, None).unwrap();
        let ask = async |body: String| {
            let request = axum::http::Request::post("/v1/reach")
                .header("cf-connecting-ip", "8.8.8.8")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap();
            let answer = app.clone().oneshot(request).await.unwrap();
            assert_eq!(answer.headers()["cache-control"], "private, no-store");
            let status = answer.status().as_u16();
            let body = axum::body::to_bytes(answer.into_body(), 4096).await;
            let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
            (status, body)
        };
        let nothing = serde_json::json!({"address":null,"open":null,"same_address":null,
            "leads_here":null,"secure":null});
        let secret = "ab".repeat(32);
        let full = format!(r#"{{"port":3070,"secret":"{secret}"}}"#);
        for body in ["{}".to_owned(), full] {
            assert_eq!(ask(body).await, (200, nothing.clone()));
        }
        for body in [
            r#"{"port":3070}"#.to_owned(),
            r#"{"name":"heya.example.com"}"#.to_owned(),
            format!(r#"{{"port":80,"secret":"{secret}","name":"10.0.0.1"}}"#),
            format!(r#"{{"port":22,"secret":"{secret}"}}"#),
            format!(r#"{{"port":80,"secret":"{secret}","address":"1.2.3.4"}}"#),
            "[".into(),
            String::new(),
        ] {
            assert_eq!(ask(body).await.0, 400);
        }
    }
}
