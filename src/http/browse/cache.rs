//! A bounded cache for local catalogue previews. The client supplies a
//! digest, never an upstream URL, a filesystem path or resize parameters.
mod disk;
use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use lru::LruCache;
use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::{
    io::Cursor,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const LIMIT: u64 = 5_000_000_000;
const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
const BROWSER_TTL: &str = "private, max-age=604800, immutable";
const FAILURE_TTL: Duration = Duration::from_secs(300);
type Shared = Arc<Cache>;
/// Empty while the version before this one still owns the folder.
type Opened = Arc<OnceLock<Shared>>;
/// How long a picture waits for that version to end.
const HANDOVER: Duration = Duration::from_secs(20);
const RETRY: Duration = Duration::from_millis(500);

struct Cache {
    hits: AtomicU64,
    misses: AtomicU64,
    failures: AtomicU64,
    origin: Mutex<LruCache<String, String>>,
    failed: Mutex<LruCache<String, Instant>>,
    disk: Mutex<disk::Disk>,
    network: Client,
    // Identical requests take the same lock. Unrelated requests can make
    // progress concurrently. The number of locks cannot grow with demand.
    locks: [tokio::sync::Mutex<()>; 256],
    slots: Arc<Semaphore>,
    deezer_next: tokio::sync::Mutex<tokio::time::Instant>,
    fixture: Option<Url>,
}

tokio::task_local! { static CURRENT: Shared; }

pub(crate) async fn stats() -> Option<crate::stats::ImageCacheStats> {
    let cache = CURRENT.try_with(Arc::clone).ok()?;
    tokio::task::spawn_blocking(move || {
        let (files, bytes, limit_bytes) = cache.disk.lock().unwrap().usage();
        crate::stats::ImageCacheStats {
            files,
            bytes,
            limit_bytes,
            hits: cache.hits.load(Relaxed),
            misses: cache.misses.load(Relaxed),
            failures: cache.failures.load(Relaxed),
        }
    })
    .await
    .ok()
}

fn valid(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn width(src: &str) -> u32 {
    if src.starts_with("https://image.tmdb.org/t/p/w1280/") {
        1280
    } else if src.starts_with("https://s4.anilist.co/") {
        400
    } else {
        512
    }
}

pub(super) fn display(url: String) -> String {
    CURRENT
        .try_with(|cache| {
            let key = hex::encode(
                Sha256::new()
                    .chain_update(width(&url).to_le_bytes())
                    .chain_update(url.as_bytes())
                    .finalize(),
            );
            let path = format!("/images/v1/{key}.webp");
            cache.origin.lock().unwrap().put(key, url.clone());
            path
        })
        .unwrap_or(url)
}

/// The picture behind an address that `display` gave.
pub(super) async fn picture(path: &str) -> Option<Bytes> {
    let key = path.strip_prefix("/images/v1/")?.strip_suffix(".webp")?;
    let cache = CURRENT.try_with(Arc::clone).ok()?;
    let found = tokio::time::timeout(Duration::from_secs(8), cache.resolve(key)).await;
    Some(found.ok()??.0)
}

const DEEZER: &str = "https://api.deezer.com/artist/";

pub(super) fn artist_portrait(id: u64) -> Option<String> {
    // Keep this endpoint behind the cache. Only the image redirect is
    // allowed, never arbitrary Deezer API routes or a client-supplied URL.
    CURRENT.try_with(|_| ()).ok()?;
    Some(display(format!("{DEEZER}{id}/image?size=250")))
}

fn portrait_request(url: &Url) -> bool {
    url.as_str()
        .strip_prefix(DEEZER)
        .and_then(|path| path.strip_suffix("/image?size=250"))
        .is_some_and(crate::catalog::lookup::positive)
}

fn portrait_redirect(from: &Url, to: &Url) -> bool {
    // Deezer returns an empty artwork hash for artists without a portrait.
    portrait_request(from)
        && to
            .as_str()
            .strip_prefix("https://cdn-images.dzcdn.net/images/artist/")
            .and_then(|path| path.strip_suffix("/250x250-000000-80-0-0.jpg"))
            .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn location() -> Option<PathBuf> {
    // A provider fixture must never contact image CDNs or share live data.
    // It keeps previews only in a data directory the test names itself.
    if std::env::var_os("HEYA_METADATA_FIXTURE_ORIGIN").is_some() && !crate::storage::configured() {
        return None;
    }
    Some(crate::storage::dir("previews-v1"))
}

fn archive(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.host_str().is_some_and(|s| {
            s == "archive.org" || s.ends_with(".archive.org") || s == "coverartarchive.org"
        })
}

impl Cache {
    fn new(dir: PathBuf) -> anyhow::Result<Shared> {
        let fixture = std::env::var("HEYA_METADATA_FIXTURE_ORIGIN")
            .ok()
            .map(|s| Url::parse(&s))
            .transpose()?;
        if let Some(u) = &fixture {
            anyhow::ensure!(
                u.scheme() == "http"
                    && u.host_str() == Some("127.0.0.1")
                    && u.username().is_empty()
                    && u.password().is_none(),
                "image fixtures require loopback"
            );
        }
        let network = crate::loopback::guard(Client::builder().no_proxy())
            .user_agent(concat!("HeyaMetadata/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::custom(|a| {
                if matches!(a.previous(), [from] if portrait_redirect(from, a.url()))
                    || (a.previous().len() < 4
                        && a.previous().iter().all(archive)
                        && archive(a.url()))
                {
                    a.follow()
                } else {
                    a.stop()
                }
            }))
            .build()?;
        Ok(Arc::new(Self {
            hits: AtomicU64::default(),
            misses: AtomicU64::default(),
            failures: AtomicU64::default(),
            origin: Mutex::new(LruCache::new(NonZeroUsize::new(65536).unwrap())),
            failed: Mutex::new(LruCache::new(NonZeroUsize::new(2048).unwrap())),
            disk: Mutex::new(disk::Disk::open(dir, LIMIT).map_err(|error| {
                anyhow::Error::new(error).context(
                    "open preview cache: set HEYA_METADATA_DATA_DIR to a writable data directory with a single writer for previews-v1",
                )
            })?),
            network,
            locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            slots: Arc::new(Semaphore::new(5)),
            deezer_next: tokio::sync::Mutex::new(tokio::time::Instant::now()),
            fixture,
        }))
    }

    async fn download(&self, src: &str) -> Option<Vec<u8>> {
        let url = if let Some(fixture) = &self.fixture {
            fixture.join("preview").ok()?
        } else {
            // The maps only contain provider URLs built by the renderer.
            // Revalidate the scheme and exact host at the network boundary.
            let url = Url::parse(src).ok()?;
            if !src.starts_with("https://image.tmdb.org/t/p/w")
                && !portrait_request(&url)
                && super::images::external(src).is_none()
            {
                return None;
            }
            url
        };
        let res = self.network.get(url).send().await.ok()?;
        if !res.status().is_success()
            || res.content_length().is_some_and(|n| n > MAX_INPUT as u64)
            || res
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| {
                    s.split(',')
                        .any(|v| v.trim().eq_ignore_ascii_case("no-store"))
                })
        {
            return None;
        }
        crate::response_body::read(res, MAX_INPUT).await.ok()
    }

    async fn resolve(self: &Shared, key: &str) -> Option<(Bytes, &'static str)> {
        let stripe = u8::from_str_radix(&key[..2], 16).ok()?;
        let _guard = self.locks[stripe as usize].lock().await;
        let (reader, id) = (self.clone(), key.to_owned());
        if let Some(bytes) =
            tokio::task::spawn_blocking(move || reader.disk.lock().unwrap().read(&id))
                .await
                .ok()?
        {
            self.hits.fetch_add(1, Relaxed);
            return Some((bytes.into(), "hit"));
        }
        if self
            .failed
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|when| when.elapsed() < FAILURE_TTL)
        {
            return None;
        }
        let src = self.origin.lock().unwrap().get(key)?.clone();
        if self.fixture.is_none() && src.starts_with(DEEZER) {
            // Space cold portrait requests without holding an image slot.
            let mut next = self.deezer_next.lock().await;
            tokio::time::sleep_until(*next).await;
            *next = tokio::time::Instant::now() + Duration::from_millis(1100);
        }
        let permit = self.slots.clone().acquire_owned().await.ok()?;
        self.misses.fetch_add(1, Relaxed);
        let data = self.download(&src).await;
        let bytes = if let Some(data) = data {
            let (writer, id) = (self.clone(), key.to_owned());
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let bytes = encode(&data, width(&src))?;
                if let Err(e) = writer.disk.lock().unwrap().write(&id, &bytes) {
                    tracing::warn!(error=%e,"could not save preview");
                }
                Some(Bytes::from(bytes))
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        if bytes.is_none() {
            self.failures.fetch_add(1, Relaxed);
            self.failed
                .lock()
                .unwrap()
                .put(key.to_owned(), Instant::now());
        }
        bytes.map(|b| (b, "miss"))
    }
}

fn encode(data: &[u8], width: u32) -> Option<Vec<u8>> {
    let mut reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let img = if img.width() > width || img.height() > 1024 {
        img.thumbnail(width, 1024)
    } else {
        img
    };
    let rgba = img.into_rgba8();
    let result = webp::Encoder::from_rgba(&rgba, rgba.width(), rgba.height())
        .encode_simple(false, 82.)
        .ok()?;
    (result.len() as u64 <= MAX_OUTPUT).then(|| result.to_vec())
}

async fn opened(cache: &Opened) -> Option<Shared> {
    let end = Instant::now() + HANDOVER;
    loop {
        if let Some(cache) = cache.get() {
            return Some(cache.clone());
        }
        if Instant::now() >= end {
            return None;
        }
        tokio::time::sleep(RETRY).await;
    }
}

async fn serve(
    State(cache): State<Opened>,
    Path(file): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(key) = file.strip_suffix(".webp").filter(|s| valid(s)) else {
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    let Some(cache) = opened(&cache).await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response();
    };
    let result = tokio::time::timeout(Duration::from_secs(40), cache.resolve(key)).await;
    let Ok(Some((data, source))) = result else {
        if let Some(src) = cache.origin.lock().unwrap().get(key).cloned() {
            // A missing portrait or front cover is normal. Cache the miss
            // briefly instead of sending every browser to the same dead URL.
            if src.starts_with(DEEZER)
                || (src.starts_with("https://coverartarchive.org/release-group/")
                    && src.ends_with("/front-250"))
            {
                return (
                    StatusCode::NOT_FOUND,
                    [(header::CACHE_CONTROL, "private, max-age=300")],
                )
                    .into_response();
            }
            if cache.fixture.is_some() {
                return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")])
                    .into_response();
            }
            // Only redirect to the provider's preview, never the full-size image.
            return (
                StatusCode::TEMPORARY_REDIRECT,
                [
                    (header::LOCATION, src),
                    (header::CACHE_CONTROL, "private, max-age=300".to_owned()),
                ],
            )
                .into_response();
        }
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(&data)));
    let matches = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|value| value.trim() == "*" || value.trim().trim_start_matches("W/") == etag);
    let response_headers = [
        ("content-type", "image/webp"),
        ("x-content-type-options", "nosniff"),
        ("cache-control", BROWSER_TTL),
        ("etag", &etag),
        ("x-heya-image-cache", source),
    ];
    if matches {
        (StatusCode::NOT_MODIFIED, response_headers).into_response()
    } else {
        (response_headers, data).into_response()
    }
}

/// The cache, or nothing while another process owns the folder.
fn open(dir: &std::path::Path) -> anyhow::Result<Option<Shared>> {
    match Cache::new(dir.to_owned()) {
        Ok(cache) => Ok(Some(cache)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn attach(app: Router) -> anyhow::Result<Router> {
    let Some(dir) = location() else {
        return Ok(app);
    };
    let cache = Opened::default();
    if let Some(found) = open(&dir)? {
        let _ = cache.set(found);
    } else {
        // During an update the version before this one still owns the folder.
        // Until it ends, pages link the providers' images directly.
        tracing::info!("image cache in use by another process; waiting for it");
        let waiting = cache.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(RETRY).await;
                match open(&dir) {
                    Ok(None) => {}
                    Ok(Some(found)) => {
                        let _ = waiting.set(found);
                        tracing::info!("image cache opened");
                        return;
                    }
                    Err(error) => {
                        tracing::error!(%error, "could not open the image cache");
                        return;
                    }
                }
            }
        });
    }
    let previews = Router::new()
        .route("/images/v1/{file}", get(serve))
        .layer(middleware::map_response(
            |mut response: Response| async move {
                // Avoid logging a line per gallery thumbnail.
                response.headers_mut().insert(
                    "x-request-id",
                    uuid::Uuid::new_v4().to_string().parse().unwrap(),
                );
                response
            },
        ))
        .with_state(cache.clone());
    Ok(app
        .layer(middleware::from_fn(
            move |request: axum::extract::Request, next: Next| {
                let cache = cache.get().cloned();
                async move {
                    match cache {
                        Some(cache) => CURRENT.scope(cache, next.run(request)).await,
                        None => next.run(request).await,
                    }
                }
            },
        ))
        .merge(previews))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_artist_thumbnails_can_follow_deezer_redirects() {
        let endpoint = Url::parse("https://api.deezer.com/artist/123/image?size=250").unwrap();
        let portrait = Url::parse("https://cdn-images.dzcdn.net/images/artist/52727a5b5ac0ec49a0857e08ce4417c1/250x250-000000-80-0-0.jpg").unwrap();
        assert!(portrait_redirect(&endpoint, &portrait));
        for path in [
            "/artist/123",
            "/artist/0/image?size=250",
            "/artist/123/image?size=xl",
        ] {
            assert!(!portrait_redirect(&endpoint.join(path).unwrap(), &portrait));
        }
        for path in [
            "/images/artist//250x250-000000-80-0-0.jpg",
            "//other.example/image",
            "/images/cover/123",
        ] {
            assert!(!portrait_redirect(&endpoint, &portrait.join(path).unwrap()));
        }
    }

    #[test]
    fn preview_preserves_transparency_and_aspect_ratio() {
        let input = image::RgbaImage::from_pixel(460, 650, image::Rgba([180, 80, 40, 120]));
        let mut png = Cursor::new(Vec::new());
        input.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let bytes = encode(
            png.get_ref(),
            width("https://s4.anilist.co/file/large/a.jpg"),
        )
        .unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (400, 565));
        assert_eq!(decoded.get_pixel(0, 0)[3], 120);
        assert!(encode(b"not an image", 400).is_none());
    }
}
