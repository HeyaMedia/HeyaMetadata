//! Heya's own pages: what Heya is, where to get it, and what changed.
use super::super::{
    notes,
    releases::{self, Part, Release},
};
use super::*;
use axum::{
    extract::RawQuery,
    response::{IntoResponse, Redirect},
};

const FILES: &str = "https://raw.githubusercontent.com/HeyaMedia/HeyaServer/main";
const IMAGE: &str = "ghcr.io/heyamedia/heya-server";
/// Releases on one page of the changelog.
const LISTED: usize = 30;

/// A picture of Heya and what belongs to it: the file, its description, the
/// heading and the points.
struct Scene {
    picture: &'static str,
    alt: &'static str,
    eyebrow: &'static str,
    title: &'static str,
    text: &'static str,
    points: &'static [&'static str],
}

const SCENES: [Scene; 4] = [
    Scene {
        picture: "film.webp",
        alt: "The page of a film, with its poster, description, ratings and a play button",
        eyebrow: "Films and series",
        title: "Continue where you stopped",
        text: "Start a film in the living room and finish it at your desk. Heya keeps your place, on any computer.",
        points: &[
            "Skip intros, recaps and credits",
            "Subtitles and sound in the languages you choose",
            "Anime in the order that it aired",
        ],
    },
    Scene {
        picture: "music.webp",
        alt: "The music page, with mixes and albums",
        eyebrow: "Music",
        title: "Your songs, and a radio that knows them",
        text: "Albums play without gaps, with lyrics that follow the song. Heya listens to your music and makes mixes and stations of songs that fit together.",
        points: &[
            "DJ mixing blends songs with a steady beat into each other, if you like",
            "A radio host can talk between the songs. This uses AI and stays off until you switch it on",
            "Playlists that fill themselves by your rules",
        ],
    },
    Scene {
        picture: "reader.webp",
        alt: "A page of Alice's Adventures in Wonderland in the reader",
        eyebrow: "Books",
        title: "Read, leaf and listen",
        text: "Books, comics and audiobooks are in the same library as everything else, and they keep your place too.",
        points: &[
            "EPUB books and CBZ comics, and PDF files in the macOS app",
            "Your own font, size and colors",
            "Audiobooks with chapters and a sleep timer",
        ],
    },
    Scene {
        picture: "series.webp",
        alt: "The page of a series, with its seasons and episodes",
        eyebrow: "For everybody at home",
        title: "An account for each of you",
        text: "Everybody has their own history, lists and ratings. You decide who sees which library.",
        points: &[
            "Rooms to watch and listen together",
            "Works with many apps for Jellyfin and Subsonic, if you allow it",
            "Your files stay yours. Heya runs on your computer, without a subscription",
        ],
    },
];

fn shot(name: &str) -> String {
    format!("/shots/{name}?v={}", ui::assets())
}

fn count(n: i64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub(super) async fn landing(
    State(pool): State<PgPool>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    // The catalogue used to live here. Keep its old addresses working.
    if let Some(query) = query.filter(|q| is_catalogue(q)) {
        let mut url = reqwest::Url::parse("http://localhost/catalog").expect("fixed URL");
        url.set_query(Some(&query));
        let path = &url.as_str()["http://localhost".len()..];
        return Ok(Redirect::permanent(path).into_response());
    }
    let (counts, providers) = tokio::join!(
        data::totals(&pool),
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM providers").fetch_one(&pool),
    );
    let counts = counts.map_err(ApiError::unavailable)?;
    let providers = providers.map_err(ApiError::unavailable)?;
    let sum = |kinds: &[&str]| -> i64 { kinds.iter().filter_map(|k| counts.get(*k)).sum() };
    let mut out = format!(
        r#"<section class="home-hero"><div class="home-copy"><p class="eyebrow">Free and open source</p><h1>Your films, music and books. <span>At home.</span></h1><p>Heya is a media server for your own collection. It runs on a computer in your home and plays your films, series, music and books in one app.</p><div class="home-actions"><a class="action" href="/download#server">{}Run it in five minutes</a><a class="ghost" href="/download">{}Get the app</a></div><p class="home-note">For macOS, Windows, Linux and the browser.</p></div><img class="home-shot" src="{}" width="2000" height="1250" alt="The start page of Heya, with films, series and albums to continue" fetchpriority="high"></section>"#,
        icon("box"),
        icon("download"),
        shot("home.webp"),
    );
    for scene in &SCENES {
        write!(
            out,
            r#"<section class="scene-row"><div><p class="eyebrow">{}</p><h2>{}</h2><p>{}</p><ul>"#,
            scene.eyebrow, scene.title, scene.text
        )
        .unwrap();
        for point in scene.points {
            write!(out, "<li>{}<span>{point}</span></li>", icon("check")).unwrap();
        }
        write!(
            out,
            r#"</ul></div><img src="{}" width="1320" height="825" alt="{}" loading="lazy"></section>"#,
            shot(scene.picture),
            esc(scene.alt)
        )
        .unwrap();
    }
    write!(
        out,
        r#"<section class="home-section home-pair"><article><span class="feature-icon">{}</span><h2>Where it stands</h2><p>Heya is young. One developer builds it, together with AI agents, and it changes quickly. Expect rough edges, and back up the database before you update.</p><ul><li>There is no app for phones, tablets or TVs yet.</li><li>The apps are not signed, so macOS and Windows warn you before the first start.</li><li>You cannot save films or episodes for offline use yet.</li></ul><p><a class="more-link" href="/changelog">See what changed{go}</a></p></article><article><span class="feature-icon">{}</span><h2>Open source</h2><p>Heya is free, with the MIT license. The server is written in Rust and keeps its data in PostgreSQL. The app is built with Native Shell and plays through ffmpeg and libmpv.</p><p>Did something break, or do you miss something? Tell us. Would you like to build with us? You are welcome.</p><p><a class="more-link" href="{home}">Heya on GitHub{go}</a><a class="more-link" href="{home}/HeyaServer/issues">Report a problem{go}</a></p></article></section>"#,
        icon("pulse"),
        icon("layers"),
        home = releases::HOME,
        go = icon("go"),
    )
    .unwrap();
    write!(
        out,
        r#"<section class="home-metadata"><div><p class="eyebrow">The catalogue</p><h2>Open to everybody</h2><p>Titles, texts and pictures in Heya come from this site. It joins what TMDB, TheTVDB, AniDB, MusicBrainz and others know, with one ID for each title. It needs no account, and you can use it for your own programs too.</p><div class="home-actions"><a class="ghost" href="/catalog">Browse the catalogue{go}</a><a class="ghost" href="/docs">Read about the API{go}</a></div></div><dl class="home-stats">"#,
        go = icon("go"),
    )
    .unwrap();
    for (name, n) in [
        ("Movies", sum(&["movie"])),
        ("TV shows", sum(&["tv"])),
        ("Anime", sum(&["anime"])),
        ("Albums", sum(&["release_group"])),
        ("Songs", sum(&["recording"])),
        ("Sources", providers),
    ] {
        write!(out, "<div><dt>{name}</dt><dd>{}</dd></div>", count(n)).unwrap();
    }
    write!(
        out,
        r#"</dl></section><p class="home-credit">The pictures show an invented library with open films by the Blender Foundation, public domain books and art from the Cleveland Museum of Art and NASA. <a href="{}/HeyaClient/blob/main/docs/images/SOURCES.md">Sources and licenses</a>.</p>"#,
        releases::HOME
    )
    .unwrap();
    let card = ui::Card {
        data: Some(super::schema::site()),
        image: Some("/shots/share.jpg".into()),
        ..ui::Card::plain(
            "/",
            "Heya, a media server for your home",
            "Your films, series, music and books in one app, from a computer in your home. Free and open source.",
        )
    };
    Ok(ui::page_with_card(
        "A media server for your home",
        "home",
        "",
        "",
        Some(&card),
        out,
    )
    .into_response())
}

/// Whether a query belongs to the catalogue. Shared links often carry
/// additions such as `utm_source`, which belong to nobody.
fn is_catalogue(query: &str) -> bool {
    query
        .split('&')
        .map(|part| part.split('=').next().unwrap_or_default())
        .any(|name| !name.is_empty() && !name.starts_with("utm_") && !name.ends_with("clid"))
}

/// The packages of a system, by how their names end, the best one first.
struct System {
    key: &'static str,
    name: &'static str,
    needs: &'static str,
    packages: &'static [(&'static str, &'static str)],
    help: &'static str,
}

const SYSTEMS: [System; 3] = [
    System {
        key: "macos",
        name: "macOS",
        needs: "macOS 15 or later, on a Mac with Apple silicon",
        packages: &[
            ("-macos-aarch64.dmg", "Disk image"),
            ("-macos-aarch64.zip", "Apple silicon"),
        ],
        help: "<li>Open the zip and move <strong>Heya.app</strong> to <strong>Applications</strong>.</li><li>Open it once and close the warning.</li><li>In <strong>System Settings</strong> → <strong>Privacy &amp; Security</strong>, choose <strong>Open Anyway</strong>.</li>",
    },
    System {
        key: "windows",
        name: "Windows",
        needs: "Windows 10 (1809) or later, 64-bit",
        packages: &[
            ("-windows-x86_64-setup.exe", "Installer"),
            ("-windows-x86_64.zip", "Portable copy"),
        ],
        help: "<li>Portable copy: extract the whole folder and run <strong>Heya.exe</strong>.</li><li>If <strong>Windows protected your PC</strong> appears, choose <strong>More info</strong> → <strong>Run anyway</strong>.</li>",
    },
    System {
        key: "linux",
        name: "Linux",
        needs: "64-bit, with an Intel or AMD processor, or ARM",
        packages: &[
            ("-linux-x86_64.AppImage", "AppImage"),
            ("-linux-aarch64.AppImage", "AppImage, ARM"),
            ("_amd64.deb", "Debian, Ubuntu"),
            ("_arm64.deb", "Debian, Ubuntu, ARM"),
            (".x86_64.rpm", "Fedora"),
            (".aarch64.rpm", "Fedora, ARM"),
            ("-linux-x86_64.flatpak", "Flatpak"),
            ("-linux-aarch64.flatpak", "Flatpak, ARM"),
            ("-linux-x86_64.tar.gz", "Archive"),
            ("-linux-aarch64.tar.gz", "Archive, ARM"),
        ],
        help: "<li>AppImage: allow the file to run with <code>chmod +x</code>, then start it.</li><li>Debian and Ubuntu: <code>sudo apt install ./</code> and the name of the file.</li><li>Fedora: <code>sudo dnf install ./</code> and the name of the file.</li><li>Flatpak: <code>flatpak install --user ./</code> and the name of the file.</li>",
    },
];

fn system(system: &System, release: &Release) -> String {
    let files: Vec<_> = system
        .packages
        .iter()
        .filter_map(|(end, name)| {
            Some((name, release.files.iter().find(|f| f.name.ends_with(end))?))
        })
        .collect();
    let mut out = format!(
        r#"<article class="platform" data-system="{}"><h3>{}<span class="yours">Your system</span></h3><p>{}</p>"#,
        system.key, system.name, system.needs
    );
    if files.is_empty() {
        write!(
            out,
            r#"<p>Version {} has no package for {}.</p>"#,
            esc(&release.version),
            system.name
        )
        .unwrap();
    } else {
        out.push_str(r#"<div class="packages">"#);
        for (i, (name, file)) in files.iter().enumerate() {
            write!(
                out,
                r#"<a class="{}" href="{}" title="{}">{}<span>{name}</span><small>{}</small></a>"#,
                if i == 0 { "action" } else { "ghost" },
                esc(&file.url),
                esc(&file.name),
                icon("download"),
                releases::size(file.size)
            )
            .unwrap();
        }
        out.push_str("</div>");
    }
    write!(
        out,
        r#"<details{}><summary>{}How to install it</summary><ol>{}{}</ol></details></article>"#,
        if system.key == "linux" { "" } else { " open" },
        icon("right"),
        if files.iter().any(|(_, file)| file.name.ends_with(".exe")) {
            "<li>Installer: run it. It needs no administrator rights.</li>"
        } else {
            ""
        },
        system.help
    )
    .unwrap();
    out
}

fn command(text: &str) -> String {
    format!(
        r#"<div class="command"><pre>{}</pre><button type="button" class="js-only" data-copy aria-label="Copy the command">{}<span>Copy</span></button></div>"#,
        esc(text),
        icon("copy")
    )
}

pub(super) async fn download() -> Html<String> {
    let (app, server) = (releases::of(Part::App), releases::of(Part::Server));
    let mut out = String::from(
        r##"<div class="page-title"><h1>Download Heya</h1></div><p class="lead">Heya has two parts. The server runs on the computer with your files. The app plays them, on every computer you like.</p><nav class="jump" aria-label="On this page"><a href="#app">The app</a><a href="#server">The server</a><a href="#news">What is new</a></nav><section class="home-section" id="app"><h2>The app</h2>"##,
    );
    if let Some(release) = app.ready() {
        write!(
            out,
            r#"<p class="lead">Version {0}, {1}. <a href="/changelog?part=app#app-{0}">What changed</a></p><p class="phone-note">There is no app for phones, tablets or TVs yet. Open the address of your server in the browser there.</p><div class="systems">"#,
            esc(&release.version),
            release.day()
        )
        .unwrap();
        for each in &SYSTEMS {
            out.push_str(&system(each, release));
        }
        write!(
            out,
            r#"</div><p class="home-note"><strong>The apps are not signed with a paid certificate.</strong> macOS and Windows therefore warn you before the first start. To check a download, compare it with its line in <a href="{}">SHA256SUMS</a>.</p>"#,
            release
                .file("SHA256SUMS")
                .map(|file| esc(&file.url))
                .unwrap_or_default()
        )
        .unwrap();
    } else {
        write!(
            out,
            r#"<p class="lead">The list of versions is not here at the moment. You find <a href="{}/HeyaClient/releases/latest">every package on GitHub</a>.</p>"#,
            releases::HOME
        )
        .unwrap();
    }
    write!(
        out,
        r#"<p class="home-note">Just looking? The server has the browser version built in, so you can start without the app.</p></section><section class="home-section" id="server"><h2>The server</h2><p class="lead">{}You need a computer with <a href="https://docs.docker.com/engine/install/">Docker</a> and a folder with media.</p><ol class="steps"><li><h3>Download two files into an empty folder</h3>{}</li><li><h3>Say where your media is</h3><p>In the file <code>.env</code>, set <code>POSTGRES_PASSWORD</code> to a new long password, and <code>MEDIA</code> to your media folder.</p></li><li><h3>Start Heya and read the code for the first sign-in</h3>{}</li><li><h3>Open Heya</h3><p>Go to <code>http://localhost:3070</code>, enter the code and add your first library.</p></li></ol>"#,
        server
            .newest()
            .map(|release| format!(
                r#"Version {0}, {1}. <a href="/changelog?part=server#server-{0}">What changed</a>. "#,
                esc(&release.version),
                release.day()
            ))
            .unwrap_or_default(),
        command(&format!(
            "curl -O {FILES}/compose.yaml\ncurl -o .env {FILES}/.env.example"
        )),
        command("docker compose up -d\ndocker compose logs heya"),
    )
    .unwrap();
    out.push_str(r#"<h3>Images</h3><dl class="images">"#);
    let fixed = server.newest().map(|release| release.version.as_str());
    for (tag, text) in [
        (Some("latest"), "The newest version. compose.yaml uses it."),
        (fixed, "This version and no other."),
        (Some("latest-cuda"), "For graphics cards by NVIDIA."),
        (Some("latest-openvino"), "For graphics by Intel."),
    ] {
        let Some(tag) = tag else { continue };
        write!(
            out,
            "<div><dt><code>{IMAGE}:{}</code></dt><dd>{text}</dd></div>",
            esc(tag)
        )
        .unwrap();
    }
    write!(
        out,
        r#"</dl><p class="home-note">The <a href="{}/HeyaServer/blob/main/docs/install.md">install guide</a> explains graphics cards, updates and access from outside.</p></section><section class="home-section" id="news"><h2>What is new</h2>"#,
        releases::HOME
    )
    .unwrap();
    out.push_str(&list(
        &newest(&Part::ALL).into_iter().take(3).collect::<Vec<_>>(),
    ));
    write!(
        out,
        r#"<p><a class="more-link" href="/changelog">Every version{}</a></p></section>"#,
        icon("go")
    )
    .unwrap();
    let card = ui::Card {
        image: Some("/shots/share.jpg".into()),
        ..ui::Card::plain(
            "/download",
            "Download Heya",
            "The Heya app for macOS, Windows and Linux, and the server for your home.",
        )
    };
    ui::page_with_card("Download", "download", "", "", Some(&card), out)
}

/// The releases of these parts together, the newest first.
fn newest(parts: &[Part]) -> Vec<(Part, Release)> {
    let mut all: Vec<_> = parts
        .iter()
        .flat_map(|&part| {
            let known = releases::of(part);
            known
                .all
                .iter()
                .take(LISTED)
                .map(|release| (part, release.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    all.sort_by(|a, b| b.1.published.cmp(&a.1.published));
    all.truncate(LISTED);
    all
}

fn list(all: &[(Part, Release)]) -> String {
    if all.is_empty() {
        return format!(
            r#"<p class="lead">The list of versions is not here at the moment. You find it <a href="{}">on GitHub</a>.</p>"#,
            releases::HOME
        );
    }
    let mut out = String::from(r#"<div class="releases">"#);
    for (part, release) in all {
        let version = esc(&release.version);
        let repository = format!("{}/{}", releases::HOME, part.repository());
        let body = notes::html(
            &release.notes,
            &format!("{repository}/blob/{}/", release.version),
        );
        write!(
            out,
            r##"<article class="release" id="{key}-{version}"><header><span class="part part-{key}">{name}</span><h3><a href="#{key}-{version}">{version}</a></h3><time datetime="{at}">{day}</time><a class="more-link" href="{repository}/releases/tag/{version}">GitHub{go}</a></header><div class="notes">{body}</div></article>"##,
            key = part.key(),
            name = part.name(),
            at = esc(&release.published),
            day = release.day(),
            go = icon("launch"),
            body = if body.is_empty() {
                "<p>This version has no notes.</p>"
            } else {
                &body
            },
        )
        .unwrap();
    }
    out.push_str("</div>");
    out
}

#[derive(serde::Deserialize)]
pub(super) struct Shown {
    part: Option<String>,
}

pub(super) async fn changelog(Query(shown): Query<Shown>) -> Html<String> {
    let only = Part::ALL
        .into_iter()
        .find(|part| shown.part.as_deref() == Some(part.key()));
    let mut out = String::from(
        r#"<div class="page-title"><h1>Changelog</h1></div><p class="lead">What changed in the server and in the app, the newest first.</p><nav class="jump" aria-label="Show"><a href="/changelog""#,
    );
    write!(out, "{}>Everything</a>", ui::active(only.is_none())).unwrap();
    for part in Part::ALL {
        write!(
            out,
            r#"<a href="/changelog?part={}"{}>{}</a>"#,
            part.key(),
            ui::active(only == Some(part)),
            part.name()
        )
        .unwrap();
    }
    out.push_str("</nav>");
    let parts = only.map_or(Part::ALL.to_vec(), |part| vec![part]);
    let all = newest(&parts);
    out.push_str(&list(&all));
    if all.len() == LISTED {
        out.push_str(r#"<p class="home-note">Older versions are on GitHub:"#);
        for part in &parts {
            write!(
                out,
                r#" <a href="{}/{}/releases">{}</a>"#,
                releases::HOME,
                part.repository(),
                part.name()
            )
            .unwrap();
        }
        out.push_str("</p>");
    }
    let card = ui::Card {
        image: Some("/shots/share.jpg".into()),
        ..ui::Card::plain(
            "/changelog",
            "Changelog of Heya",
            "What changed in each version of the Heya server and app.",
        )
    };
    ui::page_with_card("Changelog", "changelog", "", "", Some(&card), out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_to_a_shared_link_do_not_lead_to_the_catalogue() {
        assert!(is_catalogue("q=ada&utm_source=x"));
        assert!(is_catalogue("group=movies"));
        assert!(!is_catalogue("utm_source=chat&fbclid=1"));
        assert!(!is_catalogue(""));
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(count(999), "999");
    }

    #[test]
    fn a_system_lists_the_files_that_the_release_has() {
        let file = |name: &str| releases::File {
            name: name.into(),
            url: format!("https://example.org/{name}"),
            size: 53_000_000,
            sha256: None,
        };
        let release = Release {
            version: "9.8.7".into(),
            published: "2026-12-27T10:00:00Z".into(),
            notes: String::new(),
            files: vec![
                file("Heya-9.8.7-windows-x86_64.zip"),
                file("Heya-9.8.7-windows-x86_64-setup.exe"),
            ],
        };
        let windows = system(&SYSTEMS[1], &release);
        let at = |text: &str| windows.find(text).unwrap();
        assert!(at("-setup.exe") < at("x86_64.zip"));
        assert!(windows.contains("53 MB"));
        assert!(system(&SYSTEMS[2], &release).contains("has no package"));
    }
}
