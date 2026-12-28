//! The buttons of a card in the colours of its picture. The page loads this
//! style last. A grey picture has none, and the card stays as it is.
use super::*;
use lru::LruCache;
use std::{
    f32::consts::TAU,
    num::NonZeroUsize,
    sync::{LazyLock, Mutex},
};

type Rgb = [u8; 3];

const VEIL: Rgb = [23, 22, 27];
const WHITE: Rgb = [255; 3];
/// What a reader needs between words and what lies behind them.
const READABLE: f32 = 4.5;
const PARTS: usize = 36;

const RULES: &str = "\
.play{background:rgb(var(--one));color:rgb(var(--on));outline:3px solid rgb(255 255 255/.9);outline-offset:-1px}
.play:focus-visible{outline-offset:4px}
.card{border-color:rgb(var(--one)/.3)}
.more{border-color:rgb(var(--one)/.3)}
.outlets a{background:rgb(var(--two)/.18);border-color:rgb(var(--two)/.45)}
.outlets li:nth-child(odd) a{background:rgb(var(--three)/.18);border-color:rgb(var(--three)/.45)}
.outlets a:hover{background:rgb(var(--two)/.34)}
.outlets li:nth-child(odd) a:hover{background:rgb(var(--three)/.34)}
.outlets li:first-child a,.outlets li:first-child a:hover{background:rgb(var(--one));border-color:transparent;color:rgb(var(--on))}
.outlets li:first-child a:hover{box-shadow:0 0 0 3px rgb(var(--one)/.35)}
.outlets li:first-child small{color:inherit}
";
pub(super) const VERSION: u64 = version(include_bytes!("colors.rs"));

static MADE: LazyLock<Mutex<LruCache<Uuid, String>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(2048).unwrap())));

/// Lightness, and two axes of colour (OKLab), so that equal steps look equal.
fn lab(rgb: Rgb) -> [f32; 3] {
    let [r, g, b] = rgb.map(linear);
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

fn rgb([light, a, b]: [f32; 3]) -> Rgb {
    let l = (light + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (light - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s = (light - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s,
        -0.004_196_086 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
    .map(|v| {
        let v = v.clamp(0.0, 1.0);
        let v = if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (v * 255.0).round() as u8
    })
}

fn linear(v: u8) -> f32 {
    let v = f32::from(v) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// How well one is read on the other, by the rule of WCAG.
fn contrast(a: Rgb, b: Rgb) -> f32 {
    let light = |c: Rgb| {
        let [r, g, b] = c.map(linear);
        0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
    };
    let (a, b) = (light(a), light(b));
    a.max(b) / a.min(b)
}

/// The strongest colours of a picture, each of another hue where it has more
/// than one. None if it is grey.
fn strongest(pixels: impl Iterator<Item = Rgb>) -> Option<[[f32; 3]; 3]> {
    let mut parts = [([0.0_f32; 3], 0.0_f32); PARTS];
    let mut count = 0.0;
    for pixel in pixels {
        count += 1.0;
        let color @ [light, a, b] = lab(pixel);
        let strength = a.hypot(b);
        // Near black and near white have a hue only by chance.
        if strength < 0.035 || !(0.15..0.97).contains(&light) {
            continue;
        }
        let turn = b.atan2(a).rem_euclid(TAU) / TAU;
        let (sum, weight) = &mut parts[(turn * PARTS as f32) as usize % PARTS];
        for (sum, v) in sum.iter_mut().zip(color) {
            *sum += v * strength * strength;
        }
        // Squared, so that a strong color counts more than much of a dull one.
        *weight += strength * strength;
    }
    let total: f32 = parts.iter().map(|(_, weight)| weight).sum();
    if total < count * 0.0003 {
        return None;
    }
    let mut found: Vec<[f32; 3]> = Vec::new();
    while found.len() < 3 {
        // A hue and its neighbours count together.
        let near = |i: usize| [(i + PARTS - 1) % PARTS, i, (i + 1) % PARTS];
        let weight = |i: usize| near(i).iter().map(|&n| parts[n].1).sum::<f32>();
        let best = (0..PARTS).max_by(|&a, &b| weight(a).total_cmp(&weight(b)))?;
        let sum = weight(best);
        if sum < total * 0.04 || sum <= 0.0 {
            break;
        }
        found.push([0, 1, 2].map(|k| near(best).iter().map(|&n| parts[n].0[k]).sum::<f32>() / sum));
        for (i, part) in parts.iter_mut().enumerate() {
            let apart = i.abs_diff(best).min(PARTS - i.abs_diff(best));
            if apart <= 3 {
                *part = ([0.0; 3], 0.0);
            }
        }
    }
    // One hue alone gives a lighter and a softer one of itself.
    let first = *found.first()?;
    let second = found
        .get(1)
        .copied()
        .unwrap_or([first[0] + 0.14, first[1] * 0.8, first[2] * 0.8]);
    let third = found
        .get(2)
        .copied()
        .unwrap_or([first[0] - 0.1, first[1] * 0.6, first[2] * 0.6]);
    Some([first, second, third])
}

/// The colour as a surface that is seen on a dark and on a light card, and the
/// colour of the words on it.
fn surface([light, a, b]: [f32; 3]) -> (Rgb, Rgb) {
    let mut light = light.clamp(0.45, 0.8);
    loop {
        let color = rgb([light, a, b]);
        let on = if contrast(color, WHITE) >= contrast(color, VEIL) {
            WHITE
        } else {
            VEIL
        };
        if contrast(color, on) >= READABLE || !(0.2..0.95).contains(&light) {
            return (color, on);
        }
        light += if on == WHITE { -0.02 } else { 0.02 };
    }
}

fn read(bytes: &[u8]) -> Option<String> {
    let small = image::load_from_memory(bytes).ok()?.thumbnail(64, 64);
    let colors = strongest(small.to_rgb8().pixels().map(|p| p.0));
    let Some(colors) = colors else {
        return Some(String::new());
    };
    let text = |[r, g, b]: Rgb| format!("{r} {g} {b}");
    let [(one, on), (two, _), (three, _)] = colors.map(surface);
    Some(format!(
        ":root{{--one:{};--on:{};--two:{};--three:{}}}\n{RULES}",
        text(one),
        text(on),
        text(two),
        text(three)
    ))
}

pub async fn style(State(pool): State<PgPool>, Path(id): Path<Uuid>) -> Result<Response, ApiError> {
    let kept = MADE.lock().unwrap().get(&id).cloned();
    let made = match kept {
        Some(style) => Some(style),
        None => {
            let found = find(&pool, id).await?;
            let shared = match &found {
                Some(found) => gather(&pool, found, "US", false).await?,
                None => None,
            };
            let bytes = match shared.and_then(|s| s.cover) {
                Some(url) => cache::picture(&url).await,
                None => None,
            };
            let style = match bytes {
                Some(bytes) => tokio::task::spawn_blocking(move || read(&bytes))
                    .await
                    .map_err(ApiError::unavailable)?,
                None => None,
            };
            if let Some(style) = &style {
                MADE.lock().unwrap().put(id, style.clone());
            }
            style
        }
    };
    // Without its picture it is asked for again soon.
    let keep = if made.is_some() {
        "public, max-age=604800"
    } else {
        "public, max-age=300"
    };
    Ok((
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, keep),
        ],
        made.unwrap_or_default(),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_stay_readable_on_every_color() {
        for r in (0..=255).step_by(15) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    let (color, on) = surface(lab([r as u8, g as u8, b as u8]));
                    let c = contrast(color, on);
                    assert!(c >= READABLE, "{r} {g} {b}: {color:?} on {on:?} is {c}");
                }
            }
        }
    }

    #[test]
    fn a_grey_picture_has_no_colors() {
        assert!(strongest((0..=255).map(|v| [v; 3])).is_none());
        let mostly = (0..90)
            .map(|_| [200, 30, 30])
            .chain((0..60).map(|_| [20, 60, 200]));
        let [first, second, _] = strongest(mostly).unwrap();
        assert!(first[1] > 0.1, "red first: {first:?}");
        assert!(second[2] < -0.1, "blue second: {second:?}");
    }
}
