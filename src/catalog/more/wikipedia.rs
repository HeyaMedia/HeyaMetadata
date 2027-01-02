//! Wikipedia: the opening of the article about an artist. Wikidata, which
//! MusicBrainz links to, names the article, so a name never decides. English
//! first, else the first of some languages that has one.

use serde_json::Value;

use super::{
    Canary, Manners, Proof, Read, Reader, Record, Request, Target, Text, contract::Checked,
};

pub(super) struct Wikipedia;

pub(super) const PROVIDER: &str = "wikipedia";
/// Queued in a day.
const DAILY_ARTISTS: i32 = 500;
/// Looked at in a day, also when most have been asked for.
const DAILY_LOOKS: i32 = 50_000;
/// Looked at by one statement. Artists that are not in memory take about a
/// millisecond each.
const STEP: i32 = 1_000;

/// Queue the portion of the day for the existing source worker, in short steps.
/// A step and its artist requests enter the database in the same statement.
pub(super) async fn backfill(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO source_backfills(provider)
         SELECT provider FROM providers WHERE provider=$1 ON CONFLICT DO NOTHING",
    )
    .bind(PROVIDER)
    .execute(pool)
    .await?;
    let mut added = 0;
    loop {
        let queued: Option<i64> = sqlx::query_scalar(include_str!("wikipedia_backfill.sql"))
            .bind(DAILY_ARTISTS)
            .bind(DAILY_LOOKS)
            .bind(STEP)
            .fetch_optional(pool)
            .await?;
        let Some(queued) = queued else { break };
        added += queued;
    }
    if added > 0 {
        tracing::info!(added, "queued Wikipedia biographies");
    }
    Ok(())
}

/// The languages that are asked for, by the name of their edition.
const EDITIONS: [(&str, &str, &str); 13] = [
    ("enwiki", "en", "en.wikipedia.org"),
    ("dawiki", "da", "da.wikipedia.org"),
    ("dewiki", "de", "de.wikipedia.org"),
    ("frwiki", "fr", "fr.wikipedia.org"),
    ("eswiki", "es", "es.wikipedia.org"),
    ("itwiki", "it", "it.wikipedia.org"),
    ("ptwiki", "pt", "pt.wikipedia.org"),
    ("nlwiki", "nl", "nl.wikipedia.org"),
    ("svwiki", "sv", "sv.wikipedia.org"),
    ("nowiki", "no", "no.wikipedia.org"),
    ("plwiki", "pl", "pl.wikipedia.org"),
    ("jawiki", "ja", "ja.wikipedia.org"),
    ("ruwiki", "ru", "ru.wikipedia.org"),
];
/// Shorter openings say nothing but the name.
const SHORTEST: usize = 40;
const LONGEST: usize = 50_000;

impl Reader for Wikipedia {
    fn provider(&self) -> &'static str {
        PROVIDER
    }

    fn manners(&self) -> Manners {
        Manners {
            interval_ms: 1000,
            jobs_a_day: None,
            keep_days: None,
            again_after_days: 90,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist"]
    }

    /// It takes no key.
    fn secret(&self) -> Option<String> {
        Some(String::new())
    }

    fn keyed(&self) -> bool {
        false
    }

    fn ask(&self, target: &Target, step: Option<&str>, _: &str) -> Option<Request> {
        let query = |pairs: &[(&'static str, &str)]| {
            pairs
                .iter()
                .map(|(name, value)| (*name, (*value).to_owned()))
                .chain([
                    ("format", "json".to_owned()),
                    ("formatversion", "2".to_owned()),
                ])
                .collect()
        };
        let Some((language, title)) = step.and_then(|s| s.split_once(':')) else {
            let editions: Vec<&str> = EDITIONS.iter().map(|e| e.0).collect();
            return Some(Request {
                host: "www.wikidata.org",
                path: "/w/api.php".into(),
                query: query(&[
                    ("action", "wbgetentities"),
                    ("props", "sitelinks"),
                    ("ids", entity(target)?),
                    ("sitefilter", &editions.join("|")),
                ]),
                ..Default::default()
            });
        };
        Some(Request {
            host: EDITIONS.iter().find(|e| e.1 == language)?.2,
            path: "/w/api.php".into(),
            query: query(&[
                ("action", "query"),
                ("prop", "extracts|pageprops|info"),
                ("ppprop", "wikibase_item|disambiguation"),
                ("inprop", "url"),
                ("exintro", "1"),
                ("explaintext", "1"),
                ("redirects", "1"),
                ("titles", title),
            ]),
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, _: Option<&str>, body: &[u8]) -> Read {
        let answer: Value = match serde_json::from_slice(body) {
            Ok(answer) => answer,
            Err(_) => return Read::Broken("the answer is no JSON".into()),
        };
        let Some(entity) = entity(target) else {
            return Read::Missing;
        };
        // The kept answer is the article. Wikidata's only leads to it.
        let read = if answer.get("entities").is_some() {
            edition(&answer, entity)
        } else {
            article(&answer, entity)
        };
        read.unwrap_or_else(Read::Broken)
    }

    fn canaries(&self) -> Vec<Canary> {
        let artist = |name: &'static str, entity: &str| Target {
            section: "artist".into(),
            title: name.into(),
            addresses: vec![format!("https://www.wikidata.org/wiki/{entity}")],
            ..Default::default()
        };
        vec![
            Canary {
                name: "Coldplay",
                target: artist("Coldplay", "Q45188"),
                expect: &[
                    ("an English text", |r| r.texts[0].language == Some("en")),
                    ("it names London", |r| r.texts[0].text.contains("London")),
                ],
            },
            Canary {
                name: "Johann Sebastian Bach",
                target: artist("Johann Sebastian Bach", "Q1339"),
                expect: &[("it says composer", |r| r.texts[0].text.contains("composer"))],
            },
        ]
    }
}

/// The one entity of Wikidata that the item is linked to. Two prove nothing.
fn entity(target: &Target) -> Option<&str> {
    let valid = |id: &&str| {
        id.strip_prefix('Q')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    };
    let mut found = target
        .addresses
        .iter()
        .filter_map(|url| url.split_once("wikidata.org/wiki/").map(|u| u.1))
        .chain(target.ids("wikidata"))
        .filter(valid);
    let first = found.next()?;
    found.all(|other| other == first).then_some(first)
}

fn edition(answer: &Value, entity: &str) -> Checked<Read> {
    let found = &answer["entities"][entity];
    if found.get("missing").is_some() {
        return Ok(Read::Missing);
    }
    let links = found
        .get("sitelinks")
        .ok_or("the field sitelinks is gone")?;
    for (site, language, _) in EDITIONS {
        if let Some(link) = links.get(site) {
            let title = link["title"].as_str().ok_or("a link has no title")?;
            return Ok(Read::Next(format!("{language}:{title}")));
        }
    }
    Ok(Read::Missing)
}

/// How a line says that it is about the article and not about the artist.
const NOTICES: [&str; 17] = [
    "denne artikel",
    "for alternative betydninger, se",
    "this article",
    "diesem artikel",
    "dieser artikel",
    "cet article",
    "este artículo",
    "este artigo",
    "questa voce",
    "dit artikel",
    "denna artikel",
    "den här artikeln",
    "denne artikkelen",
    "tämä artikkeli",
    "ten artykuł",
    "эта статья",
    "ця стаття",
];

/// The text without the boxes above it, such as the one about missing sources.
/// Most editions keep them out of what they send, but not the Danish one.
fn without_notices(text: &str) -> &str {
    let mut rest = text.trim();
    while let Some((line, after)) = rest.split_once('\n') {
        let line = line.to_lowercase();
        if !NOTICES.iter().any(|sign| line.contains(sign)) {
            break;
        }
        rest = after.trim_start();
    }
    rest
}

/// Wikipedia leaves out how a name is spoken and written, but not the marks around
/// it: "Ada ( ; born 1980)".
fn tidy(text: &str) -> String {
    let mut parts = without_notices(text).split('(');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let rest = part.trim_start_matches([' ', '\u{a0}', ';', ',']);
        if let Some(after) = rest.strip_prefix(')') {
            // Nothing was left inside. One space stays before a word.
            out.truncate(out.trim_end_matches(' ').len());
            out.push_str(after);
        } else {
            out.push('(');
            out.push_str(rest);
        }
    }
    out
}

fn article(answer: &Value, entity: &str) -> Checked<Read> {
    let page = answer["query"]["pages"]
        .as_array()
        .and_then(|pages| pages.first())
        .ok_or("the list pages is gone")?;
    if page.get("missing").is_some() {
        return Ok(Read::Missing);
    }
    let field = |name: &str| {
        page[name]
            .as_str()
            .ok_or_else(|| format!("the field {name} is gone"))
    };
    let props = page.get("pageprops").ok_or("the field pageprops is gone")?;
    if props.get("disambiguation").is_some() {
        return Ok(Read::Missing);
    }
    // A redirect can lead to the article about a band's singer or an album.
    if props["wikibase_item"].as_str() != Some(entity) {
        return Ok(Read::Missing);
    }
    let (title, url, text) = (field("title")?, field("canonicalurl")?, field("extract")?);
    let (_, language, host) = EDITIONS
        .iter()
        .find(|e| url.starts_with(&format!("https://{}/", e.2)))
        .ok_or("the address is no article of Wikipedia")?;
    let text = &tidy(text);
    if text.chars().count() > LONGEST || text.contains("</") {
        return Err(format!("the text of {host} has another form"));
    }
    if text.chars().count() < SHORTEST {
        return Ok(Read::Missing);
    }
    let mut record = Record::new(Proof::Link, format!("{language}:{title}"), title.into());
    record.url = Some(url.into());
    record.texts.push(Text {
        kind: "biography",
        language: Some(language),
        text: text.clone(),
    });
    (record.expected, record.filled) = (1, 1);
    Ok(Read::Record(Box::new(record)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(entities: &[&str]) -> Target {
        Target {
            section: "artist".into(),
            addresses: entities
                .iter()
                .map(|q| format!("https://www.wikidata.org/wiki/{q}"))
                .collect(),
            ..Default::default()
        }
    }

    fn read(answer: Value) -> Read {
        Wikipedia.read(&target(&["Q7"]), None, answer.to_string().as_bytes())
    }

    fn page() -> Value {
        json!({"title":"The Paper Boats","canonicalurl":"https://en.wikipedia.org/wiki/The_Paper_Boats",
            "extract":"The Paper Boats are an invented band from a harbor town.",
            "pageprops":{"wikibase_item":"Q7"}})
    }

    #[test]
    fn wikidata_names_the_article_and_english_goes_first() {
        let ask = |step| Wikipedia.ask(&target(&["Q7"]), step, "").unwrap();
        assert_eq!(ask(None).host, "www.wikidata.org");
        let links = |links: Value| read(json!({"entities":{"Q7":{"sitelinks":links}}}));
        let both =
            links(json!({"dawiki":{"title":"Papirbådene"},"enwiki":{"title":"The Paper Boats"}}));
        assert!(matches!(&both, Read::Next(step) if step == "en:The Paper Boats"));
        let danish = links(json!({"dawiki":{"title":"Papirbådene"}}));
        let Read::Next(step) = danish else { panic!() };
        assert_eq!(ask(Some(&step)).host, "da.wikipedia.org");
        assert!(matches!(links(json!({})), Read::Missing));
        // Two entities, or none, prove nothing.
        assert!(Wikipedia.ask(&target(&["Q7", "Q8"]), None, "").is_none());
        assert!(Wikipedia.ask(&target(&[]), None, "").is_none());
    }

    #[test]
    fn only_the_text_about_the_artist_is_left() {
        for (said, shown) in [
            ("Ada ( ; born 1980) sings.", "Ada (born 1980) sings."),
            (
                "Ada ( AH-da) and Ben (  ) sing.",
                "Ada (AH-da) and Ben sing.",
            ),
            (
                "Ada (born 1980), a singer.\n\nShe sings.",
                "Ada (born 1980), a singer.\n\nShe sings.",
            ),
            ("Ada ().", "Ada."),
            (
                "Der er for få kildehenvisninger i denne artikel.\n For alternative betydninger, se Ada.\n\nAda er en sanger.\nHun synger.",
                "Ada er en sanger.\nHun synger.",
            ),
        ] {
            assert_eq!(tidy(said), shown);
        }
    }

    #[test]
    fn only_the_article_about_the_same_entity_is_taken() {
        let answer = |page: Value| read(json!({"query":{"pages":[page]}}));
        let Read::Record(record) = answer(page()) else {
            panic!()
        };
        assert_eq!(record.external_id, "en:The Paper Boats");
        assert_eq!(record.texts[0].language, Some("en"));
        for (field, value) in [
            ("pageprops", json!({"wikibase_item":"Q8"})),
            (
                "pageprops",
                json!({"wikibase_item":"Q7","disambiguation":""}),
            ),
            ("extract", json!("A band.")),
        ] {
            let mut other = page();
            other[field] = value;
            assert!(matches!(answer(other), Read::Missing), "{field}");
        }
        for field in ["extract", "canonicalurl", "pageprops"] {
            let mut gone = page();
            gone.as_object_mut().unwrap().remove(field);
            assert!(matches!(answer(gone), Read::Broken(_)), "{field}");
        }
        assert!(matches!(
            read(json!({"error":{"code":"x"}})),
            Read::Broken(_)
        ));
        assert!(matches!(
            answer(json!({"title":"Gone","missing":true})),
            Read::Missing
        ));
    }
}
