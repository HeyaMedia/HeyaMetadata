//! TheAudioDB: mood, style and theme, texts in many languages and pictures that
//! its users made. It is asked by MusicBrainz ID only, so a name never decides.

use serde_json::Value;

use super::{
    Canary, Manners, Picture, Proof, Read, Reader, Record, Request, Target, Text, Video,
    contract::{Checked, Fields},
    moods,
};

pub(super) struct AudioDb;

/// Its languages by the ending of the field, English apart.
const LANGUAGES: [(&str, &str); 14] = [
    ("DE", "de"),
    ("FR", "fr"),
    ("CN", "zh"),
    ("IT", "it"),
    ("JP", "ja"),
    ("RU", "ru"),
    ("ES", "es"),
    ("PT", "pt"),
    ("SE", "sv"),
    ("NL", "nl"),
    ("HU", "hu"),
    ("NO", "no"),
    ("IL", "he"),
    ("PL", "pl"),
];
const HOSTS: &[&str] = &["r2.theaudiodb.com", "www.theaudiodb.com"];
const LONGEST: usize = 200_000;
const NAME: usize = 500;

/// The free key, which TheAudioDB gives to everyone for development.
const FREE_KEY: &str = "123";

/// The key that somebody pays for. The service is only on with one.
pub(crate) fn own_key() -> Option<String> {
    paid(&std::env::var("HEYA_METADATA_AUDIODB_KEY").ok()?)
}

fn paid(key: &str) -> Option<String> {
    let key = key.trim();
    (!key.is_empty() && key != FREE_KEY).then(|| key.to_owned())
}

impl Reader for AudioDb {
    fn provider(&self) -> &'static str {
        "audiodb"
    }

    fn manners(&self) -> Manners {
        Manners {
            // The free key allows 30 requests a minute, a paid one 100.
            interval_ms: if own_key().is_some() { 750 } else { 2500 },
            jobs_a_day: None,
            keep_days: None,
            again_after_days: 30,
        }
    }

    fn sections(&self) -> &'static [&'static str] {
        &["artist", "album", "song"]
    }

    /// Its guide names the free key.
    fn secret(&self) -> Option<String> {
        Some(own_key().unwrap_or_else(|| FREE_KEY.into()))
    }

    /// It answers 404 to a key that it does not know, and an empty list where it
    /// has no record.
    fn not_found_is_missing(&self) -> bool {
        false
    }

    fn ask(&self, target: &Target, _: Option<&str>, secret: &str) -> Option<Request> {
        let page = match target.section.as_str() {
            "artist" => "artist-mb.php",
            "album" => "album-mb.php",
            "song" => "track-mb.php",
            _ => return None,
        };
        Some(Request {
            host: "www.theaudiodb.com",
            path: format!("/api/v1/json/{secret}/{page}"),
            query: vec![("i", target.mbid.clone()?)],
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

    /// Lyrics are not ours to keep.
    fn kept(&self, body: &[u8]) -> Vec<u8> {
        let Ok(mut answer) = serde_json::from_slice::<Value>(body) else {
            return body.to_vec();
        };
        let mut found = false;
        for song in answer["track"].as_array_mut().into_iter().flatten() {
            if let Some(lyrics) = song.get_mut("strTrackLyrics")
                && lyrics.as_str().is_some_and(|text| !text.trim().is_empty())
            {
                *lyrics = "left out".into();
                found = true;
            }
        }
        if found {
            answer.to_string().into_bytes()
        } else {
            body.to_vec()
        }
    }

    fn canaries(&self) -> Vec<Canary> {
        let target = |section: &str, title: &str, mbid: &str| Target {
            section: section.into(),
            title: title.into(),
            mbid: Some(mbid.into()),
            ..Default::default()
        };
        let artist = |name, mbid| target("artist", name, mbid);
        vec![
            Canary {
                name: "Coldplay",
                target: artist("Coldplay", "cc197bad-dc9c-440d-a5b5-d52ba2e14234"),
                expect: &[
                    ("its number is 111239", |r| r.external_id == "111239"),
                    ("it comes from GB", |r| r.country.as_deref() == Some("GB")),
                    ("texts in five languages", |r| r.texts.len() >= 5),
                    ("five pictures", |r| r.pictures.len() >= 5),
                    ("a mood", |r| r.tags.iter().any(|t| t.0 == "mood")),
                ],
            },
            Canary {
                name: "Johann Sebastian Bach",
                target: artist(
                    "Johann Sebastian Bach",
                    "24f1766e-9635-4d58-a4d4-9413f9f98a4c",
                ),
                expect: &[
                    ("born in 1685", |r| r.began.as_deref() == Some("1685")),
                    ("died in 1750", |r| r.ended.as_deref() == Some("1750")),
                    ("a text in English", |r| {
                        r.texts.iter().any(|t| t.language == Some("en"))
                    }),
                ],
            },
            Canary {
                name: "Parachutes",
                target: target(
                    "album",
                    "Parachutes",
                    "1dc4c347-a1db-32aa-b14f-bc9cc507b843",
                ),
                expect: &[
                    ("released in 2000", |r| r.began.as_deref() == Some("2000")),
                    ("a cover", |r| r.pictures.iter().any(|p| p.kind == "cover")),
                    ("a disc", |r| r.pictures.iter().any(|p| p.kind == "disc")),
                ],
            },
            Canary {
                name: "Spies",
                target: target("song", "Spies", "50369905-68ca-48d2-912d-b37330ff7dc3"),
                expect: &[
                    ("its title is Spies", |r| r.title == "Spies"),
                    ("a genre", |r| r.tags.iter().any(|t| t.0 == "genre")),
                ],
            },
        ]
    }
}

fn record(target: &Target, body: &[u8]) -> Checked<Option<Record>> {
    let answer: Value = serde_json::from_slice(body).map_err(|_| "the answer is no JSON")?;
    let list = match target.section.as_str() {
        "artist" => "artists",
        "album" => "album",
        _ => "track",
    };
    let found = answer
        .get(list)
        .ok_or_else(|| format!("the list {list} is gone"))?;
    if found.is_null() {
        return Ok(None);
    }
    let found = found
        .as_array()
        .ok_or_else(|| format!("the list {list} has another form"))?;
    let Some(first) = found.first() else {
        return Ok(None);
    };
    let wanted = target.mbid.as_deref().unwrap_or_default();
    // It must be the record that was asked for, not the best that was found.
    let id = first
        .get("strMusicBrainzID")
        .ok_or("the field strMusicBrainzID is gone")?;
    if !id
        .as_str()
        .is_some_and(|id| id.trim().eq_ignore_ascii_case(wanted))
    {
        return Err("the answer is about another record".into());
    }
    match list {
        "artists" => artist(first),
        "album" => album(first),
        _ => song(first),
    }
    .map(Some)
}

fn artist(data: &Value) -> Checked<Record> {
    let mut f = Fields::new(
        data,
        &[
            "strBiography",
            "strBiographyEN",
            "strGenre",
            "strStyle",
            "strMood",
            "strCountryCode",
            "strArtistThumb",
            "strArtistFanart",
        ],
    )?;
    let mut r = named(&mut f, "idArtist", "strArtist", "artist")?;
    r.names = f.text("strArtistAlternate", 2000)?.into_iter().collect();
    r.members = f.number("intMembers", 0.0..=2000.0)?.map(|n| n as i16);
    let formed = f.year("intFormedYear")?;
    let born = f.year("intBornYear")?;
    // Of a single person it gives the year of the first songs as formed.
    r.began = if r.members == Some(1) {
        born.or(formed)
    } else {
        formed.or(born)
    };
    r.ended = f.year("intDiedYear")?;
    r.country = match f.text("strCountryCode", 10)? {
        Some(code) if code.len() == 2 && code.bytes().all(|c| c.is_ascii_alphabetic()) => {
            Some(code.to_ascii_uppercase())
        }
        Some(_) => return Err("the field strCountryCode is no country".into()),
        None => None,
    };
    r.origin = f.text("strCountry", NAME)?;
    r.label = f.text("strLabel", NAME)?;
    texts(&mut f, &mut r, "strBiography", "biography")?;
    tags(&mut f, &mut r, &[])?;
    pictures(
        &mut f,
        &mut r,
        &[
            ("strArtistThumb", "thumb"),
            ("strArtistWideThumb", "wide"),
            ("strArtistLogo", "logo"),
            ("strArtistClearart", "clearart"),
            ("strArtistCutout", "cutout"),
            ("strArtistBanner", "banner"),
            ("strArtistFanart", "background"),
            ("strArtistFanart2", "background"),
            ("strArtistFanart3", "background"),
            ("strArtistFanart4", "background"),
        ],
    )?;
    // Typed by hand, and `1` stands for a page that it only knows of.
    for (field, kind) in [("strWebsite", "official"), ("strFacebook", "facebook")] {
        if let Some(address) = f.text(field, 1000)?.as_deref().and_then(website) {
            r.websites.push((kind, address));
        }
    }
    Ok(done(f, r))
}

fn album(data: &Value) -> Checked<Record> {
    let mut f = Fields::new(
        data,
        &[
            "strDescription",
            "strDescriptionEN",
            "strGenre",
            "strMood",
            "strLabel",
            "intYearReleased",
            "strAlbumThumb",
        ],
    )?;
    let mut r = named(&mut f, "idAlbum", "strAlbum", "album")?;
    r.began = f.year("intYearReleased")?;
    r.label = f.text("strLabel", NAME)?;
    r.format = f.text("strReleaseFormat", 100)?;
    r.sales = f
        .number("intSales", 0.0..=2e9)?
        .filter(|n| *n > 0.0)
        .map(|n| n as i64);
    score(&mut f, &mut r)?;
    texts(&mut f, &mut r, "strDescription", "overview")?;
    if let Some(text) = f.text("strReview", LONGEST)? {
        r.texts.push(Text {
            kind: "review",
            language: Some("en"),
            text,
        });
    }
    tags(
        &mut f,
        &mut r,
        &[("strTheme", "theme"), ("strSpeed", "speed")],
    )?;
    pictures(
        &mut f,
        &mut r,
        &[
            ("strAlbumThumb", "cover"),
            ("strAlbumBack", "back"),
            ("strAlbumSpine", "spine"),
            ("strAlbumCDart", "disc"),
            ("strAlbum3DCase", "case_3d"),
            ("strAlbum3DFlat", "flat_3d"),
            ("strAlbum3DFace", "face_3d"),
            ("strAlbum3DThumb", "thumb_3d"),
        ],
    )?;
    // Typed by hand: what has another form is left out.
    let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    let ids: [(&str, &str, &dyn Fn(&str) -> bool); 3] = [
        ("strWikidataID", "wikidata", &|s| {
            s.strip_prefix('Q')
                .is_some_and(|n| !n.is_empty() && digits(n))
        }),
        ("strSpotifyID", "spotify", &|s| spotify(s)),
        ("strUPCID", "barcode", &|s| {
            (8..=14).contains(&s.len()) && digits(s)
        }),
    ];
    for (field, provider, valid) in ids {
        if let Some(id) = f.maybe(field, NAME)?.filter(|id| valid(id)) {
            r.ids.push((provider.into(), id));
        }
    }
    Ok(done(f, r))
}

fn song(data: &Value) -> Checked<Record> {
    let mut f = Fields::new(
        data,
        &["strGenre", "strAlbum", "intDuration", "intTrackNumber"],
    )?;
    let mut r = named(&mut f, "idTrack", "strTrack", "track")?;
    f.text("strAlbum", 2000)?;
    f.number("intTrackNumber", 0.0..=10_000.0)?;
    // In milliseconds, at most a day.
    f.number("intDuration", 0.0..=86_400_000.0)?;
    score(&mut f, &mut r)?;
    texts(&mut f, &mut r, "strDescription", "overview")?;
    tags(&mut f, &mut r, &[("strTheme", "theme")])?;
    pictures(&mut f, &mut r, &[("strTrackThumb", "thumb")])?;
    r.has_lyrics = Some(f.text("strTrackLyrics", LONGEST)?.is_some());
    let director = f.text("strMusicVidDirector", NAME)?;
    if let Some(key) = f.text("strMusicVid", 1000)?.as_deref().and_then(youtube) {
        r.videos.push(Video {
            site: "youtube",
            key,
            director,
        });
    }
    if let Some(id) = f.maybe("strSpotifyID", NAME)?.filter(|id| spotify(id)) {
        r.ids.push(("spotify".into(), id));
    }
    // Its tempo, key, energy and the like are left out: Heya measures its own.
    Ok(done(f, r))
}

fn named(f: &mut Fields<'_>, id: &str, name: &str, page: &str) -> Checked<Record> {
    let id = f.number(id, 1.0..=1e10)?.ok_or("it has no number")?;
    let id = format!("{id:.0}");
    let mut record = Record::new(Proof::Id, id.clone(), f.needed(name, 2000)?);
    record.url = Some(format!("https://www.theaudiodb.com/{page}/{id}"));
    Ok(record)
}

fn done(fields: Fields<'_>, mut record: Record) -> Record {
    record.expected = fields.expected;
    record.filled = fields.filled;
    record
}

fn score(f: &mut Fields<'_>, r: &mut Record) -> Checked<()> {
    let score = f.number("intScore", 0.0..=10.0)?;
    let votes = f.number("intScoreVotes", 0.0..=1e9)?.filter(|n| *n > 0.0);
    // Without a vote the score is a zero that nobody gave.
    if let (Some(score), Some(votes)) = (score, votes) {
        r.score = Some(score);
        r.votes = Some(votes as i64);
    }
    Ok(())
}

/// The texts of a record. The English field has its language in the name or not.
fn texts(f: &mut Fields<'_>, r: &mut Record, field: &str, kind: &'static str) -> Checked<()> {
    let mut english = f.maybe(&format!("{field}EN"), LONGEST)?;
    if english.is_none() {
        english = match f.maybe(field, LONGEST) {
            Ok(None) if !has(f, field) => {
                return Err(format!("the field {field} is gone"));
            }
            text => text?,
        };
    }
    let mut add = |language, text| {
        r.texts.push(Text {
            kind,
            language: Some(language),
            text,
        });
    };
    if let Some(text) = english {
        add("en", text);
    }
    for (ending, language) in LANGUAGES {
        if let Some(text) = f.maybe(&format!("{field}{ending}"), LONGEST)? {
            add(language, text);
        }
    }
    Ok(())
}

fn has(f: &Fields<'_>, field: &str) -> bool {
    f.has(field) || f.has(&format!("{field}EN"))
}

fn tags(f: &mut Fields<'_>, r: &mut Record, more: &[(&str, &'static str)]) -> Checked<()> {
    let all = [
        ("strGenre", "genre"),
        ("strStyle", "style"),
        ("strMood", "mood"),
    ];
    for (field, kind) in all.iter().chain(more) {
        // Dots stand for "to be filled".
        if let Some(name) = f.text(field, 200)?
            && name.chars().any(char::is_alphanumeric)
        {
            let name = match *kind {
                "mood" => moods::named(&name).map(str::to_owned),
                _ => Some(name),
            };
            r.tags.extend(name.map(|name| (*kind, name)));
        }
    }
    Ok(())
}

fn pictures(f: &mut Fields<'_>, r: &mut Record, fields: &[(&str, &'static str)]) -> Checked<()> {
    for (field, kind) in fields {
        if let Some(url) = f.picture(field, HOSTS)?
            && !r.pictures.iter().any(|p| p.url == url)
        {
            r.pictures.push(Picture { kind, url });
        }
    }
    Ok(())
}

fn spotify(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|c| c.is_ascii_alphanumeric())
}

/// An address as people type it, `example.org/band`.
fn website(text: &str) -> Option<String> {
    let address = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        .unwrap_or(text);
    let host = address.split('/').next()?;
    let known = host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
        && !address.contains(char::is_whitespace);
    known.then(|| format!("https://{address}"))
}

/// The ID in an address of a YouTube video.
fn youtube(text: &str) -> Option<String> {
    let url = reqwest::Url::parse(text).ok()?;
    let id = match url.host_str()?.trim_start_matches("www.") {
        "youtube.com" | "m.youtube.com" => {
            url.query_pairs().find(|(name, _)| name == "v")?.1.into()
        }
        "youtu.be" => url.path().trim_start_matches('/').to_owned(),
        _ => return None,
    };
    (id.len() == 11
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_free_key_is_no_paid_one() {
        assert_eq!(paid(" 523532 "), Some("523532".into()));
        assert_eq!((paid(" 123 "), paid("  ")), (None, None));
    }
    use serde_json::json;

    const ID: &str = "11111111-2222-4333-8444-555555555555";

    fn target(section: &str) -> Target {
        Target {
            section: section.into(),
            mbid: Some(ID.into()),
            ..Default::default()
        }
    }

    fn an_artist() -> Value {
        json!({"idArtist":"7","strArtist":"The Paper Boats","strArtistAlternate":"","strLabel":null,
            "intFormedYear":"1996","intBornYear":"1996","intDiedYear":null,"strStyle":"Rock/Pop",
            "strGenre":"Indie","strMood":"...","strWebsite":"paperboats.example/home","strFacebook":"1",
            "strBiography":"Four friends.","strBiographyDE":"Vier Freunde.","strBiographyJP":null,
            "intMembers":"4","strCountry":"Aarhus, Denmark","strCountryCode":"DK",
            "strArtistThumb":"https://r2.theaudiodb.com/images/media/artist/thumb/a.jpg",
            "strArtistWideThumb":null,"strArtistLogo":null,"strArtistClearart":null,
            "strArtistCutout":null,"strArtistBanner":"",
            "strArtistFanart":"https://r2.theaudiodb.com/images/media/artist/fanart/b.jpg",
            "strArtistFanart2":null,"strArtistFanart3":null,"strArtistFanart4":null,
            "strMusicBrainzID":ID})
    }

    fn a_song() -> Value {
        json!({"idTrack":"9","strTrack":"Folded","strAlbum":"Harbor","intTrackNumber":"3",
            "intDuration":"318000","intScore":"0","intScoreVotes":"0","strGenre":"Indie",
            "strStyle":null,"strMood":"Calm","strTheme":null,"strDescriptionEN":null,
            "strTrackThumb":null,"strTrackLyrics":"la la la","strMusicVidDirector":"Somebody",
            "strMusicVid":"http://www.youtube.com/watch?v=abcdefghi_1","strMusicBrainzID":ID})
    }

    fn read(section: &str, list: &str, record: Value) -> Read {
        let body = json!({list:[record]}).to_string();
        AudioDb.read(&target(section), None, body.as_bytes())
    }

    fn found(read: Read) -> Record {
        match read {
            Read::Record(record) => *record,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_artist_is_read_with_its_texts_and_pictures() {
        let r = found(read("artist", "artists", an_artist()));
        assert_eq!(r.external_id, "7");
        assert_eq!(r.began.as_deref(), Some("1996"));
        assert_eq!(r.country.as_deref(), Some("DK"));
        let languages: Vec<_> = r.texts.iter().filter_map(|t| t.language).collect();
        assert_eq!(languages, ["en", "de"]);
        // Dots are no mood, and `1` is no address.
        assert_eq!(
            r.tags,
            [("genre", "Indie".into()), ("style", "Rock/Pop".into())]
        );
        assert_eq!(
            r.websites,
            [("official", "https://paperboats.example/home".into())]
        );
        assert_eq!(r.pictures.len(), 2);
        assert_eq!((r.expected, r.filled), (7, 7));
    }

    #[test]
    fn a_person_began_when_born() {
        let mut one = an_artist();
        one["intMembers"] = "1".into();
        one["intBornYear"] = "1976".into();
        let r = found(read("artist", "artists", one));
        assert_eq!(r.began.as_deref(), Some("1976"));
    }

    #[test]
    fn lyrics_are_neither_read_nor_kept() {
        let r = found(read("song", "track", a_song()));
        assert_eq!(r.has_lyrics, Some(true));
        assert_eq!(r.videos[0].key, "abcdefghi_1");
        assert_eq!(r.score, None, "nobody voted");
        assert!(!serde_json::to_string(&r).unwrap().contains("la la"));
        let body = json!({"track":[a_song()]}).to_string();
        let kept = AudioDb.kept(body.as_bytes());
        assert!(!String::from_utf8(kept.clone()).unwrap().contains("la la"));
        // Read again, the kept answer says the same.
        assert!(matches!(
            AudioDb.read(&target("song"), None, &kept),
            Read::Record(r) if r.has_lyrics == Some(true)
        ));
    }

    #[test]
    fn no_record_is_missing_and_a_changed_answer_is_refused_whole() {
        let artist = target("artist");
        for none in [r#"{"artists":null}"#, r#"{"artists":[]}"#] {
            assert!(matches!(
                AudioDb.read(&artist, None, none.as_bytes()),
                Read::Missing
            ));
        }
        for body in [
            "",
            "{}",
            r#"{"artists":"none"}"#,
            r#"{"Message":"Not found"}"#,
            "<!DOCTYPE html><html><title>Sign in</title></html>",
        ] {
            assert!(
                matches!(
                    AudioDb.read(&artist, None, body.as_bytes()),
                    Read::Broken(_)
                ),
                "{body}"
            );
        }
        for (field, value) in [
            (
                "strMusicBrainzID",
                json!("99999999-2222-4333-8444-555555555555"),
            ),
            ("strMusicBrainzID", json!(null)),
            ("strArtist", json!("")),
            ("intFormedYear", json!("nineteen")),
            ("strCountryCode", json!("Denmark")),
            ("strBiography", json!({"text":"Four friends."})),
            (
                "strBiography",
                json!("<div class='bio'>Four friends.</div>"),
            ),
            ("strArtistThumb", json!("https://elsewhere.example/a.jpg")),
        ] {
            let mut changed = an_artist();
            changed[field] = value;
            assert!(
                matches!(read("artist", "artists", changed), Read::Broken(_)),
                "{field}"
            );
        }
        for field in ["strGenre", "strBiography", "strArtistFanart", "idArtist"] {
            let mut gone = an_artist();
            gone.as_object_mut().unwrap().remove(field);
            assert!(
                matches!(read("artist", "artists", gone), Read::Broken(_)),
                "{field}"
            );
        }
    }

    #[test]
    fn it_is_asked_by_musicbrainz_id_only() {
        let request = AudioDb.ask(&target("album"), None, "123").unwrap();
        assert_eq!(request.path, "/api/v1/json/123/album-mb.php");
        assert_eq!(request.query, [("i", ID.to_owned())]);
        let unknown = Target {
            section: "artist".into(),
            title: "Coldplay".into(),
            ..Default::default()
        };
        assert!(AudioDb.ask(&unknown, None, "123").is_none());
    }
}
