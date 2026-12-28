//! The preview picture of a shared link: the cover and the words, 1200 by 630.
use super::read::Shape;
use anyhow::{Context, Result as Done};
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat, imageops::FilterType};
use lru::LruCache;
use resvg::{tiny_skia, usvg};
use std::{
    fmt::Write,
    io::Cursor,
    num::NonZeroUsize,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub(super) const WIDTH: u32 = 1200;
pub(super) const HEIGHT: u32 = 630;
/// The words end this far before the edge.
const EDGE: f32 = 60.0;
const KEPT: Duration = Duration::from_secs(3600);

pub(super) struct Words {
    pub title: String,
    pub by: String,
    pub facts: String,
}

pub(super) struct Art {
    pub cover: Option<Bytes>,
    /// A wide picture to stand behind it.
    pub behind: Option<Bytes>,
    pub shape: Shape,
}

/// Where the cover stands, how wide and high it is.
fn frame(shape: Shape) -> (u32, u32, u32, u32) {
    match shape {
        Shape::Square => (80, 75, 480, 480),
        Shape::Poster => (80, 54, 348, 522),
        Shape::Wide => (64, 161, 548, 308),
    }
}

static MADE: LazyLock<Mutex<LruCache<Uuid, (Instant, Bytes)>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(128).unwrap())));
/// Two at a time: a link in a busy chat asks for one picture, not for many.
static SLOTS: Semaphore = Semaphore::const_new(2);

static OPTIONS: LazyLock<usvg::Options> = LazyLock::new(|| usvg::Options {
    font_family: "Manrope".into(),
    ..Default::default()
});
static FONTS: LazyLock<usvg::FontdbResolver> = LazyLock::new(|| {
    usvg::FontdbResolver::new(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_font_data(include_bytes!("../../fonts/manrope-500.ttf").to_vec());
        fonts.load_font_data(include_bytes!("../../fonts/manrope-800.ttf").to_vec());
        // Other scripts come from the fonts of the system. The container has Noto.
        fonts.load_system_fonts();
        fonts
    })
});

fn tree(content: &str) -> Result<usvg::Tree, usvg::Error> {
    let text = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{WIDTH}" height="{HEIGHT}">{content}</svg>"#
    );
    let resolvers = usvg::Resolvers {
        font: &*FONTS,
        ..Default::default()
    };
    usvg::Tree::from_str(&text, &OPTIONS, &resolvers)
}

pub(super) fn kept(id: Uuid) -> Option<Bytes> {
    let mut made = MADE.lock().unwrap();
    made.get(&id)
        .filter(|(when, _)| when.elapsed() < KEPT)
        .map(|(_, bytes)| bytes.clone())
}

pub(super) async fn draw(id: Uuid, words: Words, art: Art, keep: bool) -> Done<Bytes> {
    let _slot = SLOTS.acquire().await?;
    if let Some(bytes) = kept(id) {
        return Ok(bytes);
    }
    let bytes = tokio::task::spawn_blocking(move || render(&words, &art)).await??;
    let bytes = Bytes::from(bytes);
    if keep {
        MADE.lock()
            .unwrap()
            .put(id, (Instant::now(), bytes.clone()));
    }
    Ok(bytes)
}

fn text(x: f32, y: f32, size: f32, weight: u16, fill: &str, words: &str) -> String {
    format!(
        r#"<text x="{x}" y="{y}" font-family="Manrope" font-size="{size}" font-weight="{weight}" fill="{fill}" xml:space="preserve">{}</text>"#,
        super::esc(words)
    )
}

fn wide(words: &str, size: f32, weight: u16) -> f32 {
    tree(&text(0.0, 100.0, size, weight, "#fff", words))
        .ok()
        .and_then(|tree| tree.root().abs_bounding_box())
        .map_or(0.0, |around| around.width())
}

/// Where a line may break: after a space, and around each letter of the
/// scripts that are written without spaces.
fn pieces(words: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for c in words.chars() {
        let alone = matches!(c as u32, 0x2e80..=0x9fff | 0xf900..=0xfaff | 0xff00..=0xffef);
        if alone && out.last().is_some_and(|p| !p.is_empty()) {
            out.push(String::new());
        }
        out.last_mut().unwrap().push(c);
        if alone || c == ' ' {
            out.push(String::new());
        }
    }
    out.retain(|p| !p.is_empty());
    out
}

fn lines(words: &str, size: f32, weight: u16, room: f32) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for piece in pieces(words) {
        match out.last_mut() {
            Some(line) if wide(format!("{line}{piece}").trim_end(), size, weight) <= room => {
                line.push_str(&piece);
            }
            _ => out.push(piece),
        }
    }
    out.iter().map(|l| l.trim_end().to_owned()).collect()
}

fn shorten(line: &str, size: f32, weight: u16, room: f32) -> String {
    let mut line = line.trim_end().to_owned();
    while wide(&format!("{line}…"), size, weight) > room && line.pop().is_some() {}
    format!("{}…", line.trim_end())
}

/// The largest size at which the words fit into so many lines.
fn fit(words: &str, sizes: &[f32], weight: u16, most: usize, room: f32) -> (f32, Vec<String>) {
    let mut last = (sizes[0], Vec::new());
    for &size in sizes {
        let lines = lines(words, size, weight, room);
        let fits = lines.len() <= most && lines.iter().all(|l| wide(l, size, weight) <= room);
        last = (size, lines);
        if fits {
            return last;
        }
    }
    let (size, mut lines) = last;
    let cut = lines.len() > most;
    lines.truncate(most);
    let end = lines.len().saturating_sub(1);
    for (i, line) in lines.iter_mut().enumerate() {
        if (cut && i == end) || wide(line, size, weight) > room {
            *line = shorten(line, size, weight, room);
        }
    }
    (size, lines)
}

fn link(image: &DynamicImage, format: ImageFormat) -> Done<String> {
    let mut bytes = Vec::new();
    image.write_to(&mut Cursor::new(&mut bytes), format)?;
    Ok(format!(
        "data:{};base64,{}",
        format.to_mime_type(),
        STANDARD.encode(bytes)
    ))
}

fn render(words: &Words, art: &Art) -> Done<Vec<u8>> {
    let read = |bytes: &Option<Bytes>| image::load_from_memory(bytes.as_deref()?).ok();
    let (cover, behind) = (read(&art.cover), read(&art.behind));
    let (x, y, w, h) = frame(art.shape);
    let left = (x + w) as f32 + 60.0;
    let room = WIDTH as f32 - left - EDGE;
    let mut out = format!(
        r##"<defs><clipPath id="c"><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="26"/></clipPath><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#3a2a31"/><stop offset="1" stop-color="#14151b"/></linearGradient><linearGradient id="v" x1="0" y1="0" x2="1" y2="0"><stop offset="0" stop-color="#0c0d12" stop-opacity=".5"/><stop offset=".5" stop-color="#0c0d12" stop-opacity=".8"/><stop offset="1" stop-color="#0c0d12" stop-opacity=".62"/></linearGradient></defs>"##,
    );
    if let Some(behind) = &behind {
        let whole = behind
            .resize_to_fill(WIDTH, HEIGHT, FilterType::Triangle)
            .into_rgb8();
        write!(
            out,
            r##"<image width="{WIDTH}" height="{HEIGHT}" xlink:href="{}"/><rect width="{WIDTH}" height="{HEIGHT}" fill="url(#v)"/>"##,
            link(&whole.into(), ImageFormat::Jpeg)?
        )?;
    } else if let Some(cover) = &cover {
        // A handful of points, drawn large, is the cover out of focus.
        let few = cover
            .resize_to_fill(12, 7, FilterType::Triangle)
            .resize_exact(WIDTH, HEIGHT, FilterType::CatmullRom)
            .into_rgb8();
        write!(
            out,
            r##"<image width="{WIDTH}" height="{HEIGHT}" xlink:href="{}"/><rect width="{WIDTH}" height="{HEIGHT}" fill="#0c0d12" fill-opacity=".58"/>"##,
            link(&few.into(), ImageFormat::Jpeg)?
        )?;
    } else {
        write!(
            out,
            r##"<rect width="{WIDTH}" height="{HEIGHT}" fill="url(#g)"/>"##
        )?;
    }
    if let Some(cover) = &cover {
        let sharp = cover.resize_to_fill(w, h, FilterType::Lanczos3).into_rgb8();
        for (grow, shade) in [(26, ".05"), (18, ".07"), (11, ".09"), (5, ".12")] {
            write!(
                out,
                r##"<rect x="{}" y="{}" width="{}" height="{}" rx="{}" fill="#000" fill-opacity="{shade}"/>"##,
                x - grow,
                y + 10 - grow,
                w + 2 * grow,
                h + 2 * grow,
                26 + grow
            )?;
        }
        write!(
            out,
            r##"<image x="{x}" y="{y}" width="{w}" height="{h}" clip-path="url(#c)" xlink:href="{}"/>"##,
            link(&sharp.into(), ImageFormat::Png)?
        )?;
    } else {
        let paths = if art.shape == Shape::Square {
            r##"<circle cx="5.5" cy="18.5" r="3"/><circle cx="17.5" cy="16.5" r="3"/><path d="M8.5 18V5l12-2v13m-12-7 12-2"/>"##
        } else {
            r##"<rect x="3" y="5" width="18" height="14" rx="2"/><path d="m10 9 5 3-5 3z"/>"##
        };
        write!(
            out,
            r##"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="26" fill="#fff" fill-opacity=".07"/><g transform="translate({} {}) scale(8)" fill="none" stroke="#fff" opacity=".5" stroke-width="1.6">{paths}</g>"##,
            x + w / 2 - 96,
            y + h / 2 - 96
        )?;
    }
    let (size, title) = fit(&words.title, &[78.0, 66.0, 56.0, 48.0], 800, 3, room);
    let (small, by) = fit(&words.by, &[40.0, 34.0], 500, 2, room);
    let (tiny, facts) = fit(&words.facts, &[27.0, 24.0], 500, 2, room);
    let by = (small, 1.25, 500, "#f1eff2", by);
    let title = (size, 1.14, 800, "#ffffff", title);
    let facts = (tiny, 1.35, 500, "#c9c6cf", facts);
    // The series stands before the name of its episode.
    let parts = if art.shape == Shape::Square {
        [title, by, facts]
    } else {
        [by, title, facts]
    };
    let gap = 20.0;
    let tall: f32 = parts
        .iter()
        .filter(|p| !p.4.is_empty())
        .map(|p| p.0 * p.1 * p.4.len() as f32 + gap)
        .sum::<f32>()
        - gap;
    let mut y = ((HEIGHT as f32 - tall) / 2.0 - 14.0).max(60.0);
    for (size, high, weight, fill, lines) in parts {
        if lines.is_empty() {
            continue;
        }
        for line in lines {
            y += size * high;
            out.push_str(&text(
                left,
                y - size * (high - 0.86),
                size,
                weight,
                fill,
                &line,
            ));
        }
        y += gap;
    }
    out.push_str(r##"<g transform="translate(1088 548)"><rect width="36" height="36" rx="10" fill="#ff7346"/><path d="M8 8h5.5v8.4l9-3V8H28v20h-5.5v-9l-9 3v6H8z" fill="#140f10"/></g>"##);
    let tree = tree(&out)?;
    let mut canvas = tiny_skia::Pixmap::new(WIDTH, HEIGHT).context("no room for the picture")?;
    resvg::render(&tree, tiny_skia::Transform::default(), &mut canvas.as_mut());
    // The picture covers everything, so nothing of it is transparent.
    let rgb: Vec<u8> = canvas
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 86).encode(
        &rgb,
        WIDTH,
        HEIGHT,
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_and_foreign_words_stay_in_their_room() {
        let cover = DynamicImage::ImageRgb8(image::RgbImage::from_fn(512, 512, |x, y| {
            image::Rgb([(x / 2) as u8, 80, (y / 2) as u8])
        }));
        let mut png = Vec::new();
        cover
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        for (n, (title, by, with)) in [
            ("Harbour Lights", "The Paper Kites Club", true),
            ("A Song With a Very Long Name That Goes On and On Until Nobody Remembers How It Began, Pt. 2 (Extended)", "Somebody & Somebody Else feat. a Third", true),
            ("夜の港で待っている君のための長い長い歌", "紙の月", true),
            ("Donaudampfschifffahrtsgesellschaftskapitän", "", false),
            ("<b>&\"'", "x", false),
        ]
        .into_iter()
        .enumerate()
        {
            let words = Words {
                title: title.into(),
                by: by.into(),
                facts: "An Album  ·  2024  ·  3:42".into(),
            };
            for size in [78.0, 48.0] {
                let (size, lines) = fit(&words.title, &[size, 48.0], 800, 3, 516.0);
                assert!(lines.len() <= 3);
                assert!(lines.iter().all(|l| wide(l, size, 800) <= 517.0), "{lines:?}");
            }
            let shape = [Shape::Square, Shape::Poster, Shape::Wide][n % 3];
            let art = Art {
                cover: with.then(|| png.clone().into()),
                behind: (shape == Shape::Poster).then(|| png.clone().into()),
                shape,
            };
            let made = render(&words, &art).unwrap();
            assert!(made.len() < 250_000, "{}", made.len());
            if let Some(dir) = std::env::var_os("HEYA_METADATA_SHOW_PICTURES") {
                std::fs::write(std::path::Path::new(&dir).join(format!("{n}.jpg")), made).unwrap();
            }
        }
    }
}
