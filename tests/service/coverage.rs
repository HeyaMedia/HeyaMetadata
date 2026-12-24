use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Database, Postgres, Service};

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn jsonb(value: &Value) -> String {
    format!("{}::jsonb", quoted(&value.to_string()))
}

struct Fixture<'a> {
    db: &'a Database<'a>,
    refs: BTreeMap<Uuid, (&'static str, Value)>,
}

impl Fixture<'_> {
    async fn entity(&mut self, kind: &'static str, claims: Value, retired: bool) -> Uuid {
        let id = Uuid::from_u128(self.refs.len() as u128 + 1);
        let values = claims
            .as_object()
            .unwrap()
            .iter()
            .map(|(scheme, value)| {
                format!(
                    "('{id}','{kind}',{},{})",
                    quoted(scheme),
                    quoted(text(value))
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        self.db
            .sql(&format!(
                "INSERT INTO entity (id,kind,retired) VALUES ('{id}','{kind}',{retired});
            INSERT INTO claim (entity_id,kind,scheme,value) VALUES {values}"
            ))
            .await;
        self.refs.insert(id, (kind, claims));
        id
    }

    fn link(&self, id: Uuid, relation: &str, extra: Value) -> Value {
        let (kind, claims) = &self.refs[&id];
        let (scheme, value) = claims.as_object().unwrap().iter().next().unwrap();
        let mut link = json!({"relation":relation,"title":format!("Synthetic {kind}"),"entity_id":id,"target":{"kind":kind,"scheme":scheme,"value":value}});
        link.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        link
    }

    async fn project(&self, id: Uuid, language: &str, links: Vec<Value>, fields: Value) {
        let (kind, claims) = &self.refs[&id];
        let mut body = json!({"ids":claims,"title":format!("Synthetic {kind} {language}"),"artwork":[],"detail":{"kind":kind,"data":{}},"metrics":{}});
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.db
            .sql(&format!(
                "INSERT INTO projection(entity_id,language,revision,body,links,names)
            VALUES ('{id}','{language}',1,{},{},ARRAY[]::text[])",
                jsonb(&body),
                jsonb(&json!(links))
            ))
            .await;
        for link in &links {
            let target = Uuid::parse_str(text(&link["entity_id"])).unwrap();
            self.db.sql(&format!("INSERT INTO dependency(source,target) VALUES ('{id}','{target}') ON CONFLICT DO NOTHING")).await;
        }
    }

    async fn observe(
        &self,
        id: Uuid,
        provider: &str,
        key: &str,
        state: &str,
        language: &str,
        facts: Value,
    ) {
        let kind = self.refs[&id].0;
        let error = if state == "failed" {
            "'provider_disabled'"
        } else {
            "NULL"
        };
        let (rev, document) = if state == "ready" {
            (1, jsonb(&facts))
        } else {
            (0, "NULL".into())
        };
        self.db.sql(&format!("INSERT INTO source_record(provider,kind,external,language,entity_id,generation,requested_by,state,
            deadline,fresh_until,error_code,revision,document) VALUES ('{provider}','{kind}',{},'{language}','{id}',gen_random_uuid(),
            '{}','{state}',now()+interval '10 minutes',now()-interval '2 days',{error},{rev},{document})",quoted(key),Uuid::nil())).await;
    }
}

struct Catalogue<'a> {
    service: &'a Service,
    fixtures: Fixture<'a>,
}

impl Catalogue<'_> {
    async fn cli(&self, args: &[&str]) -> Value {
        let args = std::iter::once("catalog")
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        self.service.json(&args).await
    }

    async fn coverage(&self, args: &[&str]) -> Value {
        let args = std::iter::once("coverage")
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        self.cli(&args).await
    }

    async fn plan(&self, id: Uuid, providers: &[&str], limit: &str) -> Value {
        let id = id.to_string();
        let mut args = vec!["coverage-plan", "--id", &id, "--limit", limit];
        for provider in providers {
            args.extend(["--provider", provider]);
        }
        self.cli(&args).await
    }

    async fn snapshot(&self) -> String {
        self.fixtures.db.sql("SELECT (SELECT count(*) FROM river_job), (SELECT head FROM stream),
            (SELECT count(*) FROM source_record), (SELECT count(*) FROM entity), (SELECT count(*) FROM projection)").await
    }

    async fn seed(&self, path: &Path, data: &Value) -> Value {
        std::fs::write(path, data.to_string()).unwrap();
        self.cli(&["seed", path.to_str().unwrap()]).await
    }
}

struct Video {
    tv: Uuid,
    special: Uuid,
    second: Uuid,
    tvdb: Uuid,
    anime: Uuid,
    anime_exact: Uuid,
}

async fn video(f: &mut Fixture<'_>) -> Video {
    let tv = f
        .entity("tv", json!({"tmdb":"910001","tvdb":"441"}), false)
        .await;
    let special = f
        .entity("season", json!({"tmdb_order":"910001/0"}), false)
        .await;
    let season = f
        .entity("season", json!({"tmdb_order":"910001/1"}), false)
        .await;
    let mut episodes = Vec::new();
    for n in 1..=6 {
        episodes.push(
            f.entity(
                "episode",
                json!({"tmdb_order":format!("910001/1/{n}")}),
                false,
            )
            .await,
        );
    }
    let wrong = f
        .entity("episode", json!({"tmdb_order":"910001/6/42"}), false)
        .await;
    let tvdb = f.entity("episode", json!({"tvdb":"923"}), false).await;
    let retired = f
        .entity("episode", json!({"tmdb_order":"910001/1/7"}), true)
        .await;
    f.project(
        tv,
        "en-US",
        vec![
            f.link(special, "season", json!({})),
            f.link(season, "season", json!({})),
            f.link(tvdb, "episode", json!({})),
        ],
        json!({}),
    )
    .await;
    let season_links = episodes
        .iter()
        .copied()
        .chain([wrong, retired])
        .map(|id| f.link(id, "episode", json!({})))
        .collect();
    f.project(season, "en-US", season_links, json!({})).await;
    f.project(episodes[0], "en-US", vec![], json!({})).await;
    for (index, state) in ["failed", "missing", "ready", "queued"]
        .into_iter()
        .enumerate()
    {
        let index = index + 2;
        f.observe(
            episodes[index],
            "tmdb",
            &format!("910001/1/{}", index + 1),
            state,
            "en-US",
            json!({}),
        )
        .await;
    }
    let anime = f
        .entity("anime", json!({"tmdb":"910001","tvdb":"442"}), false)
        .await;
    let native = f
        .entity("anime_season", json!({"tmdb_order":"910001/1"}), false)
        .await;
    let mapped = f
        .entity("anime_season", json!({"thexem_order":"910001/2"}), false)
        .await;
    let exact = f
        .entity("anime_episode", json!({"tmdb_order":"910001/1/2"}), false)
        .await;
    let mapped_only = f
        .entity("anime_episode", json!({"tmdb_order":"910001/1/9"}), false)
        .await;
    let absolute = f
        .entity("anime_episode", json!({"anidb":"923"}), false)
        .await;
    f.project(
        anime,
        "en-US",
        vec![
            f.link(native, "season", json!({})),
            f.link(mapped, "season", json!({})),
            f.link(
                absolute,
                "episode",
                json!({"placements":[{"scheme":"anidb","season":1,"absolute":"9","episode":"9"}]}),
            ),
        ],
        json!({}),
    )
    .await;
    f.project(
        native,
        "en-US",
        vec![f.link(exact, "episode", json!({}))],
        json!({}),
    )
    .await;
    f.project(
        mapped,
        "en-US",
        vec![
            f.link(exact, "episode", json!({})),
            f.link(mapped_only, "episode", json!({})),
        ],
        json!({}),
    )
    .await;
    f.db.sql(&format!(
        "INSERT INTO imported_source(entity_id,provider,facts) VALUES ('{anime}','thexem','{{}}')"
    ))
    .await;
    Video {
        tv,
        special,
        second: episodes[1],
        tvdb,
        anime,
        anime_exact: exact,
    }
}

struct Music {
    artist: Uuid,
    artist_mbid: Uuid,
    unlisted: Uuid,
    prolific: Uuid,
    other_group: Uuid,
    release: Uuid,
    credited: Uuid,
    songs: Uuid,
    track: Uuid,
}

async fn music(f: &mut Fixture<'_>, tvdb: Uuid) -> Music {
    let artist = f
        .entity("artist", json!({"musicbrainz":Uuid::new_v4()}), false)
        .await;
    let artist_mbid = Uuid::new_v4();
    let unlisted = f
        .entity(
            "artist",
            json!({"musicbrainz":artist_mbid,"deezer":"7100"}),
            false,
        )
        .await;
    let prolific = f
        .entity("artist", json!({"musicbrainz":Uuid::new_v4()}), false)
        .await;
    let group = f
        .entity(
            "release_group",
            json!({"musicbrainz":Uuid::new_v4()}),
            false,
        )
        .await;
    let other_group = f
        .entity(
            "release_group",
            json!({"musicbrainz":Uuid::new_v4()}),
            false,
        )
        .await;
    let release = f
        .entity("release", json!({"musicbrainz":Uuid::new_v4()}), false)
        .await;
    let credited = f.entity("release", json!({"apple":"7101"}), false).await;
    let songs = f.entity("release", json!({"apple":"7102"}), false).await;
    let track = f.entity("recording", json!({"apple":"7103"}), false).await;
    let known = f.entity("recording", json!({"apple":"7104"}), false).await;
    f.project(known, "und", vec![], json!({})).await;
    f.project(
        songs,
        "und",
        [track, track, known, tvdb]
            .into_iter()
            .enumerate()
            .map(|(index, id)| f.link(id, "store_track", json!({"position":index+1})))
            .collect(),
        json!({}),
    )
    .await;
    f.project(
        artist,
        "und",
        vec![
            f.link(group, "release_group", json!({})),
            f.link(other_group, "release_group", json!({})),
        ],
        json!({}),
    )
    .await;
    f.project(unlisted, "und", vec![], json!({})).await;
    f.observe(unlisted,"musicbrainz",&artist_mbid.to_string(),"ready","und",json!({"title":"Synthetic artist","ids":{"musicbrainz":artist_mbid},"detail":{"kind":"artist","data":{}}})).await;
    f.project(prolific,"und",vec![],json!({"metrics":{"musicbrainz.release_groups.through":100,"musicbrainz.release_groups.total":125}})).await;
    f.project(
        group,
        "und",
        vec![f.link(release, "release", json!({}))],
        json!({}),
    )
    .await;
    f.project(
        credited,
        "und",
        vec![f.link(artist, "artist_credit", json!({}))],
        json!({}),
    )
    .await;
    Music {
        artist,
        artist_mbid,
        unlisted,
        prolific,
        other_group,
        release,
        credited,
        songs,
        track,
    }
}

fn gap<'a>(report: &'a Value, name: &str) -> &'a Value {
    rows(&report["gaps"])
        .iter()
        .find(|row| row["gap"] == name)
        .unwrap_or_else(|| panic!("missing gap {name}: {report}"))
}

fn column<'a>(value: &'a Value, key: &str) -> Vec<&'a str> {
    rows(value).iter().map(|row| text(&row[key])).collect()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn catalog_coverage_and_reviewed_backfill() {
    let pg = Postgres::start("256m").await;
    let db = pg.maintenance();
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    let mut check = Catalogue {
        service: &service,
        fixtures: Fixture {
            db: &db,
            refs: BTreeMap::new(),
        },
    };
    let f = &mut check.fixtures;
    let video = video(f).await;
    let music = music(f, video.tvdb).await;
    let movie = f.entity("movie", json!({"tmdb":"801"}), false).await;
    let other = f
        .entity(
            "movie",
            json!({"tmdb":"802","imdb":"tt0133093","wikidata":"Q17"}),
            false,
        )
        .await;
    f.project(movie, "en-US", vec![], json!({})).await;
    f.project(
        other,
        "en-US",
        vec![],
        json!({"artwork":[{"source":"tmdb","path":"/synthetic.jpg"}]}),
    )
    .await;
    f.observe(other, "tmdb", "802", "ready", "en-US", json!({}))
        .await;
    f.observe(movie, "fanart", "801", "failed", "und", json!({}))
        .await;
    let before = check.snapshot().await;
    assert_eq!(
        column(&check.coverage(&[]).await["entities"], "domain")
            .into_iter()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["anime", "movie", "music", "tv"])
    );
    let exported = screen_report(&check, &video).await;
    let artist_plan = music_report(&check, &music).await;
    let (paused, observed) = provider_report(&check, &video, &music, movie, other).await;
    for args in [
        vec!["catalog", "coverage", "--domain", "anime", "--id"],
        vec![
            "catalog",
            "coverage-plan",
            "--limit",
            "101",
            "--provider",
            "tmdb",
            "--id",
        ],
        vec!["catalog", "coverage-plan", "--limit", "1", "--id"],
    ] {
        let tv = video.tv.to_string();
        let mut args = args;
        args.push(&tv);
        service.cli_result(&args, false).await;
    }
    assert_eq!(check.snapshot().await, before);
    assert!(stub.empty());
    backfill(
        &check,
        &stub,
        &video,
        &music,
        Reviews {
            exported,
            artist_plan,
            paused,
            observed,
        },
    )
    .await;
}

async fn screen_report(check: &Catalogue<'_>, video: &Video) -> Value {
    let tv = video.tv.to_string();
    let report = check
        .coverage(&["--domain", "tv", "--id", &tv, "--limit", "3"])
        .await;
    assert_eq!(
        gap(&report, "season_metadata")["items"][0]["id"],
        json!(video.special)
    );
    let episode = gap(&report, "episode_detail");
    assert_eq!(episode["total"], 7);
    assert_eq!(episode["next_offset"], 3);
    assert!(
        rows(&report["entities"])
            .iter()
            .all(|row| row["domain"] == "tv")
    );
    let references: BTreeMap<_, _> = rows(&report["screen_references"])
        .iter()
        .map(|row| (text(&row["relation"]), row))
        .collect();
    assert_eq!(references["season_episode"]["total"], 7);
    assert_eq!(references["season_episode"]["with_detail"], 1);
    assert_eq!(references["series_episode"]["scheme"], "tvdb");
    assert_eq!(
        gap(
            &check.coverage(&["--id", &tv, "--offset", "6"]).await,
            "episode_detail"
        )["items"][0]["id"],
        json!(video.tvdb)
    );
    let exported = check.plan(video.tv, &["tmdb"], "100").await;
    assert_eq!(
        column(&exported["entries"], "id"),
        [video.special.to_string(), video.second.to_string()]
    );
    assert_eq!(
        rows(&check.plan(video.tv, &["tmdb"], "1").await["entries"]),
        &rows(&exported["entries"])[..1]
    );
    let anime = check
        .coverage(&["--domain", "anime", "--id", &video.anime.to_string()])
        .await;
    let schemes = rows(&anime["screen_references"])
        .iter()
        .map(|row| row["parent_scheme"].as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        schemes,
        BTreeSet::from([None, Some("tmdb_order"), Some("thexem_order")])
    );
    let mapping = rows(&anime["providers"])
        .iter()
        .find(|row| row["provider"] == "thexem")
        .unwrap();
    assert_eq!(mapping["imported_sources"], 1);
    assert_eq!(
        column(
            &check.plan(video.anime, &["tmdb"], "100").await["entries"],
            "id"
        ),
        [video.anime_exact.to_string()]
    );
    exported
}

async fn music_report(check: &Catalogue<'_>, music: &Music) -> Value {
    let report = check
        .coverage(&["--domain", "music", "--id", &music.artist.to_string()])
        .await;
    assert_eq!(
        gap(
            &check.coverage(&["--id", &music.songs.to_string()]).await,
            "recording_detail"
        )["total"],
        1
    );
    let tracks = check.plan(music.songs, &["apple"], "100").await;
    assert_eq!(rows(&tracks["entries"]).len(), 1);
    assert_eq!(tracks["entries"][0]["id"], json!(music.track));
    assert_eq!(
        tracks["entries"][0]["source"],
        json!({"kind":"recording","provider":"apple","external":"7103","language":"und"})
    );
    assert_eq!(
        gap(&report, "album_editions")["items"][0]["id"],
        json!(music.other_group)
    );
    let ids = |value: &Value| {
        rows(value)
            .iter()
            .map(|row| Uuid::parse_str(text(&row["id"])).unwrap())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        ids(&gap(&report, "album_track_detail")["items"]),
        BTreeSet::from([music.release, music.credited])
    );
    assert_eq!(
        ids(&check
            .plan(music.artist, &["musicbrainz", "apple"], "100")
            .await["entries"]),
        BTreeSet::from([
            music.artist,
            music.release,
            music.credited,
            music.other_group
        ])
    );
    let empty = check.coverage(&["--id", &music.unlisted.to_string()]).await;
    assert_eq!(
        gap(&empty, "artist_discography")["items"][0]["id"],
        json!(music.unlisted)
    );
    assert_eq!(gap(&empty, "artist_release_groups")["total"], 1);
    assert_eq!(
        check.plan(music.unlisted, &["deezer"], "100").await["entries"][0]["source"]["external"],
        "7100/albums"
    );
    let plan = check.plan(music.unlisted, &["musicbrainz"], "100").await;
    assert_eq!(column(&plan["entries"], "section"), ["release_groups"]);
    assert!(
        column(
            &check.plan(music.prolific, &["musicbrainz"], "100").await["entries"],
            "section"
        )
        .contains(&"release_groups:100")
    );
    plan
}

async fn provider_report(
    check: &Catalogue<'_>,
    video: &Video,
    music: &Music,
    movie: Uuid,
    other: Uuid,
) -> (Value, Value) {
    let report = check.coverage(&["--domain", "movie"]).await;
    assert_eq!(
        column(&gap(&report, "artwork")["items"], "id"),
        [movie.to_string()]
    );
    let providers: BTreeMap<_, _> = rows(&report["providers"])
        .iter()
        .map(|row| (text(&row["provider"]), row))
        .collect();
    assert_eq!(providers["tmdb"]["saved_entities"], 1);
    assert_eq!(providers["tmdb"]["artwork_entities"], 1);
    assert_eq!(providers["fanart"]["failed"], 1);
    assert!(rows(&check.plan(movie, &["fanart"], "100").await["entries"]).is_empty());
    assert_eq!(gap(&report, "provider_fanart")["total"], 1);
    assert_eq!(
        column(
            &check
                .plan(other, &["wikidata", "omdb", "fanart"], "100")
                .await["entries"],
            "section"
        )
        .into_iter()
        .collect::<BTreeSet<_>>(),
        BTreeSet::from(["wikidata", "ratings", "artwork"])
    );
    assert_eq!(
        check.plan(video.tv, &["tvdb"], "100").await["entries"][0]["source"]["external"],
        "441"
    );
    check
        .fixtures
        .db
        .sql("UPDATE providers SET blocked_until=now()+interval '10 minutes' WHERE provider='tvdb'")
        .await;
    assert!(rows(&check.plan(video.tv, &["tvdb"], "100").await["entries"]).is_empty());
    check
        .fixtures
        .db
        .sql("UPDATE providers SET blocked_until=NULL WHERE provider='tvdb'")
        .await;
    let paused = check.plan(video.tv, &["fanart"], "100").await;
    let observed = check.plan(video.anime, &["fanart"], "100").await;
    assert_eq!(paused["entries"][0]["source"]["external"], "441");
    assert_eq!(observed["entries"][0]["source"]["external"], "442");
    assert_eq!(
        check.plan(music.artist, &["fanart"], "100").await["entries"][0]["gap"],
        "artwork"
    );
    check
        .fixtures
        .db
        .sql("UPDATE providers SET paused=true WHERE provider='fanart'")
        .await;
    assert!(rows(&check.plan(video.tv, &["fanart"], "100").await["entries"]).is_empty());
    assert_eq!(
        check.coverage(&["--id", &movie.to_string()]).await["providers"][0]["paused"],
        true
    );
    (paused, observed)
}

struct Reviews {
    exported: Value,
    artist_plan: Value,
    paused: Value,
    observed: Value,
}

async fn backfill(
    check: &Catalogue<'_>,
    stub: &Movies,
    video: &Video,
    music: &Music,
    reviews: Reviews,
) {
    let specials = "/3/tv/910001/season/0";
    let episode = "/3/tv/910001/season/1/episode/2";
    stub.document(specials,json!({"id":9910,"show_id":910001,"season_number":0,"name":"Synthetic specials","episodes":[{"season_number":0,"episode_number":9,"name":"New reference"}]}));
    stub.document(episode,json!({"id":9922,"show_id":910001,"season_number":1,"episode_number":2,"name":"Synthetic episode"}));
    let artist = music.artist_mbid;
    stub.json_route("/ws/2/release-group",move |url| {
        let query = url.query_pairs().collect::<BTreeMap<_,_>>();
        assert_eq!(query["artist"],artist.to_string());
        assert_eq!(query["offset"],"0");
        json!({"release-group-count":1,"release-group-offset":0,"release-groups":[{"id":Uuid::new_v4(),"title":"Synthetic album","artist-credit":[{"name":"Synthetic artist","artist":{"id":artist}}]}]})
    });
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("reviewed.json");
    assert_eq!(
        check.seed(&path, &reviews.paused).await,
        json!({"paused":1})
    );
    check
        .fixtures
        .observe(video.anime, "fanart", "442", "missing", "und", json!({}))
        .await;
    assert_eq!(
        check.seed(&path, &reviews.observed).await,
        json!({"skipped":1})
    );
    let mut foreign = reviews.exported.clone();
    foreign["owner"] = json!(video.anime);
    assert_eq!(check.seed(&path, &foreign).await, json!({"skipped":2}));
    let mut tampered = reviews.exported.clone();
    tampered["entries"].as_array_mut().unwrap().truncate(1);
    tampered["entries"][0]["source"]["external"] = json!("910001/1");
    assert_eq!(check.seed(&path, &tampered).await, json!({"skipped":1}));
    std::fs::write(&path, reviews.exported.to_string()).unwrap();
    check
        .service
        .cli_result(
            &[
                "catalog",
                "--language",
                "da-DK",
                "seed",
                path.to_str().unwrap(),
            ],
            false,
        )
        .await;
    let worker = check.service.start("worker").await;
    assert_eq!(
        check.seed(&path, &reviews.exported).await,
        json!({"ready":2})
    );
    assert_eq!(
        check.seed(&path, &reviews.exported).await,
        json!({"skipped":2})
    );
    assert_eq!(
        check.seed(&path, &reviews.artist_plan).await,
        json!({"ready":1})
    );
    assert_eq!(
        check.seed(&path, &reviews.artist_plan).await,
        json!({"skipped":1})
    );
    worker.stop().await;
    assert_eq!(
        check
            .seed(
                &path,
                &json!([{"kind":"episode","scheme":"tmdb_order","ids":["910001/1/2"]}])
            )
            .await,
        json!({"ready":1})
    );
    assert_eq!(
        stub.paths(),
        std::collections::HashMap::from([
            (specials.to_owned(), 1),
            (episode.to_owned(), 1),
            ("/ws/2/release-group".into(), 1)
        ])
    );
    assert!(
        !column(
            &check.coverage(&["--id", &music.unlisted.to_string()]).await["gaps"],
            "gap"
        )
        .contains(&"artist_release_groups")
    );
    assert_eq!(
        check.plan(video.tv, &["tmdb"], "100").await["entries"][0]["source"]["external"],
        "910001/0/9"
    );
}
