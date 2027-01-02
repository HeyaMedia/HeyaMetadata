//! Music news: the titles in the feeds of music papers, with a link to each
//! story. Never the story, its summary or its picture. A paper is here only
//! when its terms and robots.txt allow it and it names the artists of a story
//! in tags, as a title alone does not tell the band Low from the word.
use anyhow::Result;
use quick_xml::{Reader as Xml, events::Event};
use riverqueue::jiff::{Timestamp, fmt::rfc2822};
use sqlx::PgPool;
use std::{collections::HashMap, time::Duration};

use super::{Canary, contract::Checked};
use super::{Manners, Proof, Read, Reader, Record, Request, Target, run};
use crate::movies::{self, Provider};

pub(crate) const NEWS: &str = "music_news";

pub(crate) struct Paper {
    /// Its key in `sources`, which never changes.
    pub key: &'static str,
    pub name: &'static str,
    pub site: &'static str,
    host: &'static str,
    path: &'static str,
}

pub(crate) const PAPERS: [Paper; 2] = [
    Paper {
        key: "savingcountrymusic",
        name: "Saving Country Music",
        site: "https://savingcountrymusic.com/",
        host: "savingcountrymusic.com",
        path: "/feed/",
    },
    Paper {
        key: "stereogum",
        name: "Stereogum",
        site: "https://stereogum.com/",
        host: "stereogum.com",
        path: "/feed",
    },
];

/// One paper is asked so often.
const EVERY_HOURS: i32 = 3;
const STORIES: usize = 100;
/// A tag on so many of the stories names a part of the paper, not an artist.
const SECTION: usize = 4;
/// Albums of the only artist of a name, and of one with namesakes.
const ALONE: i64 = 2;
const AMONG: i64 = 10;
/// Albums of one whose name is also that of a label or a place.
const SHARED: i64 = 20;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Story {
    pub url: String,
    pub title: String,
    pub published_at: String,
    /// Tags that its title says too.
    pub artists: Vec<String>,
}

pub(super) struct News;

impl Reader for News {
    fn provider(&self) -> &'static str {
        NEWS
    }

    fn manners(&self) -> Manners {
        Manners {
            interval_ms: 5000,
            jobs_a_day: Some(200),
            keep_days: Some(30),
            again_after_days: 1,
        }
    }

    /// No item has news of its own. `round` asks for the feeds.
    fn sections(&self) -> &'static [&'static str] {
        &[]
    }

    fn secret(&self) -> Option<String> {
        Some(String::new())
    }

    fn keyed(&self) -> bool {
        false
    }

    fn not_found_is_missing(&self) -> bool {
        false
    }

    fn ask(&self, target: &Target, _: Option<&str>, _: &str) -> Option<Request> {
        let paper = PAPERS.iter().find(|paper| paper.key == target.title)?;
        Some(Request {
            host: paper.host,
            path: paper.path.into(),
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, _: Option<&str>, body: &[u8]) -> Read {
        let Some(paper) = PAPERS.iter().find(|paper| paper.key == target.title) else {
            return Read::Missing;
        };
        match stories(paper, body) {
            Ok(news) => {
                let mut record = Record::new(Proof::Id, paper.key.into(), paper.name.into());
                record.news = news;
                (record.expected, record.filled) = (1, 1);
                Read::Record(Box::new(record))
            }
            Err(why) => Read::Broken(why),
        }
    }

    /// A feed can hold whole stories. Its start says enough of what is wrong.
    fn kept(&self, body: &[u8]) -> Vec<u8> {
        body[..body.len().min(1000)].to_vec()
    }

    /// Each round reads all of it anyway.
    fn canaries(&self) -> Vec<Canary> {
        Vec::new()
    }
}

#[derive(Default)]
struct Item {
    title: String,
    link: String,
    date: String,
    tags: Vec<String>,
}

/// The items of an RSS feed, by the exact names of the fields.
fn items(body: &[u8]) -> Checked<Vec<Item>> {
    let bad = |_| "it is no XML".to_owned();
    let mut xml = Xml::from_reader(body);
    let (mut all, mut item, mut text) = (Vec::new(), None::<Item>, String::new());
    let mut path: Vec<String> = Vec::new();
    loop {
        match xml.read_event().map_err(|_| "it is no XML")? {
            Event::Start(e) => {
                path.push(e.name().as_ref().to_owned());
                text.clear();
                if path.len() == 3 && path[2] == "item" {
                    item = Some(Item::default());
                }
            }
            Event::Text(e) => text.push_str(&e),
            Event::CData(e) => text.push_str(&e),
            Event::GeneralRef(e) => match e.resolve_char_ref().map_err(bad)? {
                Some(c) => text.push(c),
                None => text.push_str(match &*e {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    _ => " ",
                }),
            },
            Event::End(_) => {
                let name = path.pop().unwrap_or_default();
                if let Some(now) = item.as_mut().filter(|_| path.len() == 3) {
                    let said = text.trim().to_owned();
                    match name.as_str() {
                        "title" => now.title = said,
                        "link" => now.link = said,
                        "pubDate" => now.date = said,
                        "category" => now.tags.push(said),
                        _ => {}
                    }
                } else if path.len() == 2 {
                    all.extend(item.take());
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !path.is_empty() {
        return Err("it ends in the middle".into());
    }
    Ok(all)
}

fn stories(paper: &Paper, body: &[u8]) -> Checked<Vec<Story>> {
    let items = items(body)?;
    if items.is_empty() {
        return Err("it has no stories".into());
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for tag in items.iter().flat_map(|item| &item.tags) {
        *seen.entry(tag).or_default() += 1;
    }
    items
        .iter()
        .take(STORIES)
        .map(|item| {
            if item.title.is_empty() || item.title.chars().count() > 500 {
                return Err("the field title is empty or too long".into());
            }
            let own = |url: &reqwest::Url| {
                url.scheme() == "https"
                    && url
                        .host_str()
                        .is_some_and(|host| host.trim_start_matches("www.") == paper.host)
            };
            if item.link.len() > 2000 || !reqwest::Url::parse(&item.link).is_ok_and(|url| own(&url))
            {
                return Err("the field link does not lead to the paper".into());
            }
            let published: Timestamp = rfc2822::parse(&item.date)
                .map_err(|_| "the field pubDate is no date")?
                .timestamp();
            let title = words(&item.title);
            let artists = item
                .tags
                .iter()
                .filter(|tag| seen[tag.as_str()] < SECTION && tag.chars().count() <= 200)
                .filter(|tag| {
                    let tag = words(tag);
                    !tag.trim().is_empty() && title.contains(&tag)
                })
                .cloned()
                .collect();
            Ok(Story {
                url: item.link.clone(),
                title: item.title.clone(),
                published_at: published.to_string(),
                artists,
            })
        })
        .collect()
}

/// The words of a text with one space around each, so that "Air" is not found
/// in "Airbnb".
fn words(text: &str) -> String {
    let lower = text.to_lowercase();
    let words = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty());
    words.fold(String::from(" "), |all, word| all + word + " ")
}

/// Ask each paper whose time has come. Only one worker gets it.
pub(super) async fn round(pool: &PgPool, provider: &Provider) -> Result<()> {
    for paper in &PAPERS {
        let due: Option<i32> = sqlx::query_scalar(
            "INSERT INTO sources(provider,section,key,state,checked_at)
             VALUES($1,'feed',$2,'ready',now())
             ON CONFLICT(provider,section,key,language_id) DO UPDATE SET checked_at=now()
               WHERE sources.checked_at<now()-make_interval(hours=>$3)
             RETURNING id",
        )
        .bind(NEWS)
        .bind(paper.key)
        .bind(EVERY_HOURS)
        .fetch_optional(pool)
        .await?;
        let Some(source) = due else { continue };
        if !movies::turn(pool, NEWS, Duration::from_secs(60)).await? {
            continue;
        }
        let target = Target {
            section: "feed".into(),
            title: paper.key.into(),
            ..Default::default()
        };
        let Some(request) = News.ask(&target, None, "") else {
            continue;
        };
        let answer = provider.fetch(&request).await;
        let verdict = run::judge(&News, &target, None, answer.as_ref());
        let body = answer.map(|a| a.body).unwrap_or_default();
        let mut tx = pool.begin().await?;
        run::health(&mut tx, &News, "feed", paper.key, &verdict, &body).await?;
        let closed: bool =
            sqlx::query_scalar("SELECT closed_at IS NOT NULL FROM source_rules WHERE provider=$1")
                .bind(NEWS)
                .fetch_one(&mut *tx)
                .await?;
        if let run::Verdict::Record(record) = &verdict
            && !closed
        {
            save(&mut tx, source, &record.news).await?;
            sqlx::query(
                "INSERT INTO provider_activity AS a(provider,matches,last_success) VALUES($1,1,now())
                 ON CONFLICT(provider,day) DO UPDATE SET matches=a.matches+1,last_success=now()",
            )
            .bind(NEWS)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// An artist gets a story when only one of the name has albums. A tag can also
/// name a festival, a place or a film, and somebody small often has that name.
/// So one album alone proves nothing, and with a namesake it takes more.
/// Without them the news of the best known are lost, as most have a namesake
/// that is only a name. A paper, a chart or a stage has its name in the catalog
/// as a label or a place, as `Billboard` has, so there it takes the most.
/// Events do not count, as a concert is often named after its artist.
/// (Judged by eye on 128 stories and on the first 58 matches, 28 December 2026.)
async fn save(tx: &mut sqlx::PgConnection, source: i32, news: &[Story]) -> Result<()> {
    sqlx::query(
        "INSERT INTO source_news(source_id,published_at,url,title)
         SELECT DISTINCT ON (url) $1,at::timestamptz,url,title
         FROM unnest($2::text[],$3::text[],$4::text[]) w(at,url,title)
         ON CONFLICT(source_id,url) DO UPDATE
           SET published_at=excluded.published_at,title=excluded.title",
    )
    .bind(source)
    .bind(news.iter().map(|s| &s.published_at).collect::<Vec<_>>())
    .bind(news.iter().map(|s| &s.url).collect::<Vec<_>>())
    .bind(news.iter().map(|s| &s.title).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    // What is found now counts, so that a wrong artist does not stay.
    sqlx::query(
        "DELETE FROM source_news_items l USING source_news n
         WHERE n.id=l.news_id AND n.source_id=$1 AND n.url=ANY($2)",
    )
    .bind(source)
    .bind(news.iter().map(|s| &s.url).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    let (urls, names): (Vec<_>, Vec<_>) = news
        .iter()
        .flat_map(|s| s.artists.iter().map(|name| (&s.url, name)))
        .unzip();
    sqlx::query(
        "WITH named AS (SELECT DISTINCT url,name FROM unnest($2::text[],$3::text[]) w(url,name)),
         one AS (
           SELECT n.name,(SELECT min(id) FILTER(WHERE albums>0) FROM (
               SELECT i.id,(SELECT count(DISTINCT a.item_id) FROM artist_credit_names c
                   JOIN albums a ON a.artist_credit_id=c.artist_credit_id
                   WHERE c.artist_id=i.id) AS albums
               FROM items i WHERE i.kind='artist' AND fold(i.title)=fold(n.name)) s
             HAVING count(*) FILTER(WHERE albums>0)=1
               AND max(albums)>=CASE
                 WHEN EXISTS(SELECT 1 FROM items x WHERE x.kind IN('label','place')
                   AND fold(x.title)=fold(n.name)) THEN $6
                 WHEN count(*)=1 THEN $4 ELSE $5 END) AS item_id
           FROM (SELECT DISTINCT name FROM named) n)
         INSERT INTO source_news_items(news_id,item_id)
         SELECT s.id,o.item_id FROM named n JOIN one o ON o.name=n.name AND o.item_id IS NOT NULL
           JOIN source_news s ON s.source_id=$1 AND s.url=n.url
         ON CONFLICT DO NOTHING",
    )
    .bind(source)
    .bind(urls)
    .bind(names)
    .bind(ALONE)
    .bind(AMONG)
    .bind(SHARED)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM source_news n USING source_rules r WHERE n.source_id=$1 AND r.provider=$2
           AND n.published_at<now()-make_interval(days=>r.keep_days)",
    )
    .bind(source)
    .bind(NEWS)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(items: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Stereogum</title>
            <link>https://stereogum.com</link>{items}</channel></rss>"#
        )
        .into_bytes()
    }

    fn item(title: &str, link: &str, date: &str, tags: &[&str]) -> String {
        let tags: String = tags
            .iter()
            .map(|tag| format!("<category><![CDATA[{tag}]]></category>"))
            .collect();
        format!(
            "<item><title>{title}</title><link>{link}</link><pubDate>{date}</pubDate>{tags}
             <description>Not kept</description><media:title>Another</media:title></item>"
        )
    }

    const DAY: &str = "Sun, 27 Dec 2026 12:38:56 +0000";

    fn read(body: &[u8]) -> Checked<Vec<Story>> {
        stories(&PAPERS[1], body)
    }

    #[test]
    fn takes_an_artist_from_a_tag_that_the_title_says_too() {
        let link = "https://stereogum.com/1/paper-boats/news/";
        let mut all = item(
            "Paper Boats &amp; Low Share &#8220;Harbour&#8221; In Lowestoft",
            link,
            DAY,
            &["News", "Paper Boats", "Low", "Lowe", "Harbour Records"],
        );
        for n in 0..4 {
            let link = format!("https://stereogum.com/{n}/");
            all += &item("News of the day", &link, DAY, &["News"]);
        }
        let found = read(&feed(&all)).unwrap();
        assert_eq!(found.len(), 5);
        assert_eq!(
            found[0],
            Story {
                url: link.into(),
                title: "Paper Boats & Low Share “Harbour” In Lowestoft".into(),
                published_at: "2026-12-27T12:38:56Z".into(),
                artists: vec!["Paper Boats".into(), "Low".into()],
            }
        );
        assert!(found[1].artists.is_empty(), "a part of the paper");
    }

    #[test]
    fn a_changed_feed_is_refused_whole() {
        let good = item("A", "https://stereogum.com/1/", DAY, &[]);
        assert!(read(&feed(&good)).is_ok());
        for bad in [
            item("", "https://stereogum.com/2/", DAY, &[]),
            item("B", "https://elsewhere.example/2/", DAY, &[]),
            item("B", "https://stereogum.com/2/", "yesterday", &[]),
        ] {
            assert!(read(&feed(&(good.clone() + &bad))).is_err(), "{bad}");
        }
        let whole = feed(&good);
        assert!(read(&whole[..whole.len() - 20]).is_err());
        assert!(read(&feed("")).is_err());
    }
}
