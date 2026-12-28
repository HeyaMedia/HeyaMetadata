//! Ticketmaster: the concerts that are to come. Its terms allow keeping them for
//! a reasonable time only. It has no search by ID, so an artist is searched by
//! name and taken only when a link there leads to the same artist.
use super::contract::{Checked, Fields};
use super::*;
use riverqueue::jiff::{
    Timestamp,
    civil::{Date, Time},
};
use serde_json::Value;

pub(super) struct Ticketmaster;

const HOST: &str = "app.ticketmaster.com";
const NAME: usize = 1000;

impl Reader for Ticketmaster {
    fn provider(&self) -> &'static str {
        "ticketmaster"
    }

    fn manners(&self) -> Manners {
        Manners {
            // It allows five a second and 5,000 a day. A job is two requests.
            interval_ms: 1000,
            jobs_a_day: Some(2000),
            keep_days: Some(7),
            // Dates move, and concerts get cancelled.
            again_after_days: 1,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist"]
    }

    fn secret(&self) -> Option<String> {
        let key = std::env::var("HEYA_METADATA_TICKETMASTER_KEY").ok()?;
        Some(key.trim().to_owned()).filter(|key| !key.is_empty())
    }

    fn ask(&self, target: &Target, step: Option<&str>, secret: &str) -> Option<Request> {
        let mut query = vec![("apikey", secret.to_owned()), ("locale", "*".into())];
        let page = match step {
            None => {
                // Without a link of ours nothing there can be proven.
                if target.mbid.is_none() && target.ids("spotify").next().is_none() {
                    return None;
                }
                query.push(("keyword", target.title.clone()));
                query.push(("classificationName", "music".into()));
                query.push(("size", "50".into()));
                "attractions"
            }
            Some(found) => {
                query.push(("attractionId", found.split_once(' ')?.1.into()));
                query.push(("sort", "date,asc".into()));
                query.push(("size", "100".into()));
                "events"
            }
        };
        Some(Request {
            host: HOST,
            path: format!("/discovery/v2/{page}.json"),
            query,
            ..Default::default()
        })
    }

    fn read(&self, target: &Target, step: Option<&str>, body: &[u8]) -> Read {
        let read = match step {
            None => search(target, body).map(|found| found.map(Read::Next)),
            Some(found) => events(target, found, body)
                .map(|record| record.map(|record| Read::Record(Box::new(record)))),
        };
        match read {
            Ok(Some(read)) => read,
            Ok(None) => Read::Missing,
            Err(why) => Read::Broken(why),
        }
    }

    /// Nobody tours all the time, so these say only that the artist is found.
    fn canaries(&self) -> Vec<Canary> {
        let artist = |name: &'static str, mbid: &str| Canary {
            name,
            target: Target {
                section: "artist".into(),
                title: name.into(),
                mbid: Some(mbid.into()),
                ..Default::default()
            },
            expect: &[("a link for each concert", |r| {
                r.concerts.iter().all(|c| c.url.is_some())
            })],
        };
        vec![
            artist("Coldplay", "cc197bad-dc9c-440d-a5b5-d52ba2e14234"),
            artist("Metallica", "65f4f0c5-ef9e-490c-aee3-909e7ae6b2ab"),
            artist("Iron Maiden", "ca891d65-d9b0-4258-89f7-e6ba29d83767"),
        ]
    }
}

/// The list of an answer. It leaves the list out when nothing is found, and
/// then says that there are none.
fn list<'a>(answer: &'a Value, name: &str) -> Checked<&'a [Value]> {
    match answer["_embedded"][name].as_array() {
        Some(list) => Ok(list),
        None if answer["page"]["totalElements"] == 0 => Ok(&[]),
        None => Err(format!("the list {name} is gone")),
    }
}

fn parse(body: &[u8]) -> Checked<Value> {
    serde_json::from_slice(body).map_err(|_| "the answer is no JSON".into())
}

/// How it is proven and its ID there, as `id K8vZ9171ob7`. Only one may fit.
fn search(target: &Target, body: &[u8]) -> Checked<Option<String>> {
    let answer = parse(body)?;
    let mut found = Vec::new();
    for one in list(&answer, "attractions")? {
        let id = Fields::new(one, &[])?.needed("id", 40)?;
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("the field id has another form".into());
        }
        let links = &one["externalLinks"];
        let theirs = |site: &str| links[site].as_array().into_iter().flatten();
        let mbids: Vec<_> = theirs("musicbrainz")
            .filter_map(|l| l["id"].as_str())
            .collect();
        // Another artist of MusicBrainz is another artist, whatever else fits.
        if !mbids.is_empty() {
            if target
                .mbid
                .as_deref()
                .is_some_and(|own| mbids.contains(&own))
            {
                found.push(format!("id {id}"));
            }
            continue;
        }
        let same = theirs("spotify")
            .filter_map(|l| l["url"].as_str())
            .filter_map(|url| url.split_once("/artist/"))
            .any(|(_, rest)| {
                let theirs = rest.split(['?', '/']).next();
                target.ids("spotify").any(|own| Some(own) == theirs)
            });
        if same {
            found.push(format!("link {id}"));
        }
    }
    Ok(match found.len() {
        1 => found.pop(),
        _ => None,
    })
}

fn events(target: &Target, found: &str, body: &[u8]) -> Checked<Option<Record>> {
    let answer = parse(body)?;
    let (proof, id) = found.split_once(' ').ok_or("the step has no ID")?;
    let proof = if proof == "id" {
        Proof::Id
    } else {
        Proof::Link
    };
    let mut record = Record::new(proof, id.into(), target.title.clone());
    for one in list(&answer, "events")? {
        if one["test"] == true {
            continue;
        }
        if let Some(concert) = concert(one)? {
            record.expected += 1;
            record.filled += i16::from(concert.venue.is_some());
            record.concerts.push(concert);
        }
    }
    Ok((!record.concerts.is_empty()).then_some(record))
}

/// None for a concert without a date.
fn concert(data: &Value) -> Checked<Option<Concert>> {
    let mut f = Fields::new(data, &[])?;
    let mut start = Fields::new(&data["dates"]["start"], &[])?;
    let Some(day) = start.maybe("localDate", 10)? else {
        return Ok(None);
    };
    let day = Date::strptime("%Y-%m-%d", &day).map_err(|_| "the field localDate is no date")?;
    let starts_at = match start.maybe("dateTime", 40)? {
        Some(at) => Some(
            at.parse::<Timestamp>()
                .map_err(|_| "the field dateTime is no time")?
                .to_string(),
        ),
        None => None,
    };
    let local_time = match start.maybe("localTime", 8)? {
        Some(at) => Some(
            Time::strptime("%H:%M:%S", &at)
                .map_err(|_| "the field localTime is no time")?
                .strftime("%H:%M")
                .to_string(),
        ),
        None => None,
    };
    let status = match data["dates"]["status"]["code"].as_str() {
        Some("onsale" | "offsale") => "planned",
        Some("rescheduled") => "moved",
        Some("postponed") => "postponed",
        Some("canceled" | "cancelled") => "cancelled",
        _ => return Err("the field status is not one that we know".into()),
    };
    let place = &data["_embedded"]["venues"][0];
    let (mut venue, mut city) = (None, None);
    if place.is_object() {
        venue = Fields::new(place, &[])?.maybe("name", NAME)?;
        if place["city"].is_object() {
            city = Fields::new(&place["city"], &[])?.maybe("name", NAME)?;
        }
    }
    let country = place["country"]["countryCode"]
        .as_str()
        .filter(|code| code.len() == 2 && code.bytes().all(|c| c.is_ascii_uppercase()));
    let url = f.needed("url", 2000)?;
    if !reqwest::Url::parse(&url).is_ok_and(|url| url.scheme() == "https") {
        return Err("the field url is no address".into());
    }
    Ok(Some(Concert {
        external_id: f.needed("id", 60)?,
        day: day.to_string(),
        starts_at,
        local_time,
        status,
        title: f.text("name", NAME)?,
        tour: None,
        venue,
        city,
        country: country.map(Into::into),
        url: Some(url),
        songs: Vec::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "11111111-2222-4333-8444-555555555555";

    fn target() -> Target {
        Target {
            section: "artist".into(),
            title: "The Paper Boats".into(),
            mbid: Some(ID.into()),
            ids: vec!["spotify 1111111111111111111111".into()],
            ..Default::default()
        }
    }

    fn read(step: Option<&str>, answer: &Value) -> Read {
        Ticketmaster.read(&target(), step, answer.to_string().as_bytes())
    }

    fn named(id: &str, links: Value) -> Value {
        json!({"id":id,"name":"The Paper Boats","externalLinks":links})
    }

    fn found(list: Value) -> Option<String> {
        match read(None, &json!({"_embedded":{"attractions":list}})) {
            Read::Next(step) => Some(step),
            Read::Missing => None,
            _ => panic!("another answer"),
        }
    }

    #[test]
    fn a_name_alone_proves_nothing() {
        let ours = named("K1", json!({"musicbrainz":[{"id":ID}]}));
        let other = named(
            "K2",
            json!({"musicbrainz":[{"id":"other"}],
            "spotify":[{"url":"https://open.spotify.com/artist/1111111111111111111111"}]}),
        );
        let linked = named(
            "K3",
            json!({
            "spotify":[{"url":"https://open.spotify.com/artist/1111111111111111111111?x=1"}]}),
        );
        let bare = named("K4", Value::Null);
        assert_eq!(found(json!([other, bare, ours])).as_deref(), Some("id K1"));
        assert_eq!(found(json!([bare, linked])).as_deref(), Some("link K3"));
        assert_eq!(found(json!([other, bare])), None);
        assert_eq!(found(json!([ours, linked])), None, "two that fit");
        let none = json!({"page":{"totalElements":0}});
        assert!(matches!(read(None, &none), Read::Missing));
        assert!(matches!(read(None, &json!({})), Read::Broken(_)));
    }

    fn event() -> Value {
        json!({"id":"E1","name":"The Paper Boats: Slow Tide","test":false,
            "url":"https://www.ticketmaster.example/event/E1",
            "dates":{"start":{"localDate":"2027-05-04","localTime":"20:00:00","dateTime":"2027-05-04T18:00:00Z"},
                "status":{"code":"onsale"}},
            "_embedded":{"venues":[{"name":"Harbour Hall","city":{"name":"Aarhus"},
                "country":{"countryCode":"DK"}}]}})
    }

    fn events(list: Value) -> Read {
        read(Some("id K1"), &json!({"_embedded":{"events":list}}))
    }

    #[test]
    fn reads_what_is_to_come() {
        let mut moved = event();
        moved["dates"]["status"]["code"] = json!("postponed");
        let mut undated = event();
        undated["dates"]["start"] = json!({"dateTBA":true});
        let Read::Record(record) = events(json!([event(), moved, undated])) else {
            panic!("no record");
        };
        let states: Vec<_> = record.concerts.iter().map(|c| c.status).collect();
        assert_eq!(states, ["planned", "postponed"]);
        let first = &record.concerts[0];
        assert_eq!(first.day, "2027-05-04");
        assert_eq!(first.local_time.as_deref(), Some("20:00"));
        assert_eq!(first.city.as_deref(), Some("Aarhus"));
        assert_eq!(first.country.as_deref(), Some("DK"));
        let request = Ticketmaster.ask(&target(), Some("id K1"), "s").unwrap();
        assert!(request.query.contains(&("attractionId", "K1".into())));
    }

    #[test]
    fn a_changed_answer_is_refused_whole() {
        for (place, value) in [
            ("/dates/start/localDate", json!("4 May")),
            ("/dates/start/localTime", json!("8 pm")),
            ("/dates/status/code", json!("sold")),
            ("/dates/start", json!(null)),
            ("/url", json!("javascript:1")),
            ("/id", json!(null)),
        ] {
            let mut event = event();
            *event.pointer_mut(place).unwrap() = value;
            assert!(matches!(events(json!([event])), Read::Broken(_)), "{place}");
        }
    }
}
