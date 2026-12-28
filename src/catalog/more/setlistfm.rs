//! setlist.fm: the concerts that an artist gave, with the songs in their order.
//! Its terms allow short keeping only, and ask for the link of each setlist
//! wherever it shows. Asked by MusicBrainz ID, when somebody opens an artist.
use super::contract::{Checked, Fields};
use super::*;
use riverqueue::jiff::civil::Date;
use serde_json::Value;

pub(super) struct SetlistFm;

const NAME: usize = 500;

impl Reader for SetlistFm {
    fn provider(&self) -> &'static str {
        "setlistfm"
    }

    fn manners(&self) -> Manners {
        Manners {
            // Its pages name no figure. This is slow on purpose.
            interval_ms: 2000,
            jobs_a_day: Some(1000),
            keep_days: Some(7),
            again_after_days: 3,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist"]
    }

    fn secret(&self) -> Option<String> {
        let key = std::env::var("HEYA_METADATA_SETLISTFM_KEY").ok()?;
        Some(key.trim().to_owned()).filter(|key| !key.is_empty())
    }

    /// The first page has the newest twenty.
    fn ask(&self, target: &Target, _: Option<&str>, secret: &str) -> Option<Request> {
        let mbid = Uuid::parse_str(target.mbid.as_deref()?).ok()?;
        Some(Request {
            host: "api.setlist.fm",
            path: format!("/rest/1.0/artist/{mbid}/setlists"),
            query: vec![("p", "1".into())],
            header: Some(("x-api-key", secret.into())),
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, _: Option<&str>, body: &[u8]) -> Read {
        match record(target, body) {
            Ok(Some(record)) => Read::Record(Box::new(record)),
            Ok(None) => Read::Missing,
            Err(why) => Read::Broken(why),
        }
    }

    fn canaries(&self) -> Vec<Canary> {
        let artist = |name: &'static str, mbid: &str| Canary {
            name,
            target: Target {
                section: "artist".into(),
                title: name.into(),
                mbid: Some(mbid.into()),
                ..Default::default()
            },
            expect: &[
                ("ten concerts", |r| r.concerts.len() >= 10),
                ("a concert with songs", |r| {
                    r.concerts.iter().any(|c| c.songs.len() >= 5)
                }),
                ("a link for each", |r| {
                    r.concerts.iter().all(|c| c.url.is_some())
                }),
            ],
        };
        vec![
            artist("Coldplay", "cc197bad-dc9c-440d-a5b5-d52ba2e14234"),
            artist("Radiohead", "a74b1b7f-71a5-4011-9441-d0b5e4122711"),
            artist("Metallica", "65f4f0c5-ef9e-490c-aee3-909e7ae6b2ab"),
        ]
    }
}

fn record(target: &Target, body: &[u8]) -> Checked<Option<Record>> {
    let answer: Value = serde_json::from_slice(body).map_err(|_| "the answer is no JSON")?;
    let list = answer["setlist"]
        .as_array()
        .ok_or("the list setlist is gone")?;
    let Some(first) = list.first() else {
        return Ok(None);
    };
    let mut artist = Fields::new(&first["artist"], &[])?;
    let mbid = artist.needed("mbid", 40)?;
    let name = artist.needed("name", NAME)?;
    let page = artist
        .maybe("url", NAME)?
        .map(|url| link(&url))
        .transpose()?;
    if target.mbid.as_deref() != Some(mbid.as_str()) {
        return Err("it answers with another artist".into());
    }
    let mut record = Record::new(Proof::Id, mbid.clone(), name);
    record.url = page;
    for one in list {
        if one["artist"]["mbid"].as_str() != Some(&mbid) {
            return Err("a setlist is of another artist".into());
        }
        let concert = concert(one)?;
        record.expected += 1;
        record.filled += i16::from(!concert.songs.is_empty());
        record.concerts.push(concert);
    }
    Ok(Some(record))
}

fn concert(data: &Value) -> Checked<Concert> {
    let mut f = Fields::new(data, &[])?;
    let mut venue = Fields::new(&data["venue"], &[])?;
    let mut city = Fields::new(&data["venue"]["city"], &[])?;
    let country = data["venue"]["city"]["country"]["code"].as_str();
    let tour = match data.get("tour") {
        Some(tour) => Fields::new(tour, &[])?.maybe("name", NAME)?,
        None => None,
    };
    let mut songs = Vec::new();
    let sets = data["sets"]["set"]
        .as_array()
        .ok_or("the list sets.set is gone")?;
    for set in sets {
        let mut part = Fields::new(set, &[])?;
        let part = match (part.maybe("name", NAME)?, part.maybe("encore", 9)?) {
            (Some(name), _) => Some(name.trim_end_matches(':').to_owned()),
            (None, Some(number)) if number == "1" => Some("Encore".into()),
            (None, Some(number)) => Some(format!("Encore {number}")),
            (None, None) => None,
        };
        let list = set["song"].as_array().ok_or("the list song is gone")?;
        for song in list {
            // A song without a name is one that nobody there knew.
            let mut f = Fields::new(song, &[])?;
            let Some(title) = f.text("name", NAME)? else {
                continue;
            };
            songs.push(ConcertSong {
                title,
                part: part.clone(),
                original_artist: match song.get("cover") {
                    Some(cover) => Fields::new(cover, &[])?.maybe("name", NAME)?,
                    None => None,
                },
                note: f.maybe("info", 2000)?,
                tape: song["tape"] == true,
            });
        }
    }
    Ok(Concert {
        external_id: f.needed("id", 40)?,
        day: day(&f.needed("eventDate", 10)?)?,
        starts_at: None,
        local_time: None,
        status: "over",
        title: None,
        tour,
        venue: venue.text("name", NAME)?,
        city: city.text("name", NAME)?,
        country: country
            .filter(|code| code.len() == 2 && code.bytes().all(|c| c.is_ascii_uppercase()))
            .map(Into::into),
        // Without its link a setlist must not be shown.
        url: Some(link(&f.needed("url", NAME)?)?),
        songs,
    })
}

/// It writes the day first, 28-12-2026.
fn day(text: &str) -> Checked<String> {
    Date::strptime("%d-%m-%Y", text)
        .ok()
        .filter(|day| (1900..=2100).contains(&day.year()))
        .map(|day| day.to_string())
        .ok_or_else(|| "the field eventDate is no date".into())
}

fn link(url: &str) -> Checked<String> {
    let url = url.replacen("http://", "https://", 1);
    reqwest::Url::parse(&url)
        .is_ok_and(|parsed| {
            parsed.scheme() == "https"
                && matches!(parsed.host_str(), Some("www.setlist.fm" | "setlist.fm"))
        })
        .then_some(url)
        .ok_or_else(|| "a link does not lead to setlist.fm".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "11111111-2222-4333-8444-555555555555";

    fn target() -> Target {
        Target {
            section: "artist".into(),
            mbid: Some(ID.into()),
            ..Default::default()
        }
    }

    fn answer() -> Value {
        json!({"type":"setlists","itemsPerPage":20,"page":1,"total":1,"setlist":[{
            "id":"63de4613","versionId":"7be1aaa0","eventDate":"23-08-2024",
            "artist":{"mbid":ID,"name":"The Paper Boats","sortName":"Paper Boats, The",
                "url":"https://www.setlist.fm/setlists/the-paper-boats-1.html"},
            "venue":{"id":"1","name":"Harbour Hall","city":{"id":"2","name":"Aarhus",
                "country":{"code":"DK","name":"Denmark"}}},
            "tour":{"name":"Slow Tide"},
            "sets":{"set":[
                {"song":[{"name":"Intro","tape":true},{"name":"Low Water","info":"slow"},{"name":""}]},
                {"encore":1,"song":[{"name":"Night Ferry","cover":{"mbid":"","name":"Mira Holt"}}]}]},
            "url":"https://www.setlist.fm/setlist/the-paper-boats/2024/harbour-hall-63de4613.html"}]})
    }

    fn read(answer: &Value) -> Read {
        SetlistFm.read(&target(), None, answer.to_string().as_bytes())
    }

    #[test]
    fn asks_by_id_with_the_key_in_a_header() {
        let request = SetlistFm.ask(&target(), None, "secret").unwrap();
        assert_eq!(request.path, format!("/rest/1.0/artist/{ID}/setlists"));
        assert_eq!(request.header, Some(("x-api-key", "secret".into())));
        assert!(!request.query.iter().any(|(_, value)| value == "secret"));
        assert!(SetlistFm.ask(&Target::default(), None, "secret").is_none());
    }

    #[test]
    fn reads_a_concert_with_its_songs() {
        let Read::Record(record) = read(&answer()) else {
            panic!("no record");
        };
        let [concert] = &record.concerts[..] else {
            panic!("one concert");
        };
        assert_eq!(concert.day, "2024-08-23");
        assert_eq!(concert.country.as_deref(), Some("DK"));
        assert_eq!(concert.tour.as_deref(), Some("Slow Tide"));
        let titles: Vec<_> = concert.songs.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Intro", "Low Water", "Night Ferry"]);
        assert!(concert.songs[0].tape && !concert.songs[1].tape);
        assert_eq!(concert.songs[2].part.as_deref(), Some("Encore"));
        assert_eq!(
            concert.songs[2].original_artist.as_deref(),
            Some("Mira Holt")
        );
    }

    #[test]
    fn a_changed_answer_is_refused_whole() {
        for (place, value) in [
            ("/setlist/0/eventDate", json!("2024-08-23")),
            ("/setlist/0/url", json!("https://elsewhere.example/1")),
            ("/setlist/0/sets", json!({})),
            ("/setlist/0/venue", json!(null)),
            ("/setlist/0/artist/mbid", json!("other")),
            ("/setlist", json!(null)),
        ] {
            let mut answer = answer();
            *answer.pointer_mut(place).unwrap() = value;
            assert!(matches!(read(&answer), Read::Broken(_)), "{place}");
        }
        assert!(matches!(
            SetlistFm.read(&target(), None, b"<html>Sign in</html>"),
            Read::Broken(_)
        ));
        assert!(matches!(read(&json!({"setlist":[]})), Read::Missing));
    }
}
