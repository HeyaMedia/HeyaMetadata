use std::collections::{BTreeMap, BTreeSet, HashMap};

use reqwest::{Method, Url, header};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixtures::Movies;
use super::support::{Api, Postgres, Reply, Service, eventually};

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn object(value: &Value) -> &serde_json::Map<String, Value> {
    value.as_object().unwrap()
}

struct Wire<'a> {
    api: Api,
    spec: &'a Value,
    token: &'a str,
}

struct Call<'a> {
    wire: &'a Wire<'a>,
    operation: &'static str,
    status: u16,
    params: Value,
    query: Value,
    headers: header::HeaderMap,
    body: Option<Vec<u8>>,
    auth: bool,
}

impl Wire<'_> {
    fn call(&self, operation: &'static str) -> Call<'_> {
        Call {
            wire: self,
            operation,
            status: 200,
            params: json!({}),
            query: json!({}),
            headers: header::HeaderMap::new(),
            body: None,
            auth: true,
        }
    }
}

fn format_value(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

impl Call<'_> {
    fn status(mut self, code: u16) -> Self {
        self.status = code;
        self
    }

    fn at(mut self, values: Value) -> Self {
        self.params = values;
        self
    }

    fn query(mut self, values: Value) -> Self {
        self.query = values;
        self
    }

    fn json(mut self, value: &Value) -> Self {
        self.headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        self.body = Some(value.to_string().into_bytes());
        self
    }

    fn raw(mut self, body: Vec<u8>, json: bool) -> Self {
        if json {
            self.headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
        }
        self.body = Some(body);
        self
    }

    fn public(mut self) -> Self {
        self.auth = false;
        self
    }

    fn etag(mut self, value: header::HeaderValue) -> Self {
        self.headers.append(header::IF_NONE_MATCH, value);
        self
    }

    async fn data(self) -> Value {
        self.send().await.json()
    }

    async fn send(self) -> Reply {
        let Self {
            wire,
            operation,
            status,
            params,
            query,
            headers,
            body,
            auth,
        } = self;
        let (method, template, spec) = object(&wire.spec["paths"])
            .iter()
            .find_map(|(path, methods)| {
                object(methods).iter().find_map(|(method, spec)| {
                    (spec["operationId"] == operation).then_some((method, path, spec))
                })
            })
            .unwrap_or_else(|| panic!("missing operation {operation}"));
        let method = Method::from_bytes(method.to_uppercase().as_bytes()).unwrap();
        let mut path = template.clone();
        for (name, value) in object(&params) {
            path = path.replace(&format!("{{{name}}}"), &format_value(value));
        }
        assert!(!path.contains('{'), "missing path parameter: {path}");
        if !object(&query).is_empty() {
            let mut url = Url::parse(&format!("http://localhost{path}")).unwrap();
            for (name, value) in object(&query) {
                url.query_pairs_mut()
                    .append_pair(name, &format_value(value));
            }
            path.push('?');
            path.push_str(url.query().unwrap());
        }
        let mut req = wire
            .api
            .request(method, &path, auth.then_some(wire.token))
            .headers(headers);
        if let Some(body) = body {
            req = req.body(body);
        }
        let reply = wire.api.send(req, status).await;
        let contract = &spec["responses"][status.to_string()];
        for (name, header) in object(&contract["headers"]) {
            if header["required"] == true {
                assert!(
                    reply.headers.contains_key(name),
                    "{operation} {status} missing {name}"
                );
            }
        }
        Uuid::parse_str(reply.headers["x-request-id"].to_str().unwrap()).unwrap();
        assert_eq!(reply.headers[header::CACHE_CONTROL], "private, no-store");
        if status == 202 {
            assert!(
                reply.headers[header::RETRY_AFTER]
                    .to_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    >= 1
            );
        }
        if contract.get("content").is_none() {
            assert!(
                reply.body.is_empty(),
                "{operation} {status} unexpectedly returned a body"
            );
        } else {
            assert_eq!(reply.headers[header::CONTENT_TYPE], "application/json");
            if status >= 400 {
                let content = &contract["content"]["application/json"];
                let actual = reply.json();
                let expected = if let Some(example) = content.get("example") {
                    vec![example]
                } else {
                    object(&content["examples"])
                        .values()
                        .map(|example| &example["value"])
                        .collect()
                };
                assert!(
                    expected.contains(&&actual),
                    "{operation} {status}: {actual}, expected one of {expected:?}"
                );
            }
        }
        reply
    }
}

fn fixture(stub: &Movies, evidence: &Value) -> (String, String) {
    let kind = text(&evidence["kind"]);
    let ids = &evidence["ids"];
    let title = format!("Synthetic {kind}");
    let (path, value) = if let Some(order) = ids["tmdb_order"].as_str() {
        let order = order
            .split('/')
            .map(|value| value.parse::<u32>().unwrap())
            .collect::<Vec<_>>();
        let series = order[0];
        let season = order[1];
        let path = format!("/3/tv/{series}/season/{season}");
        if let Some(episode) = order.get(2) {
            (
                format!("{path}/episode/{episode}"),
                json!({"id":series*100+11,"name":title,"season_number":season,"episode_number":episode}),
            )
        } else {
            (
                path,
                json!({"id":series*100+10,"name":title,"season_number":season,"episodes":[{"season_number":season,"episode_number":1}]}),
            )
        }
    } else if let Some(number) = ids["tmdb"].as_str() {
        let id = number.parse::<u32>().unwrap();
        let namespace = if kind == "anime" { "tv" } else { kind };
        let mut value = json!({"id":id,"title":title,"name":title});
        if matches!(namespace, "movie" | "tv") {
            value["genres"] = json!([{"id":18,"name":"Drama"}]);
            value["production_companies"] = json!([{"id":18,"name":"Example Studio"}]);
        }
        if namespace == "tv" {
            value["networks"] = json!([{"id":18,"name":"Example TV"}]);
            value["seasons"] = json!([{"season_number":1}]);
        }
        if let Some(imdb) = ids.get("imdb") {
            value["imdb_id"] = imdb.clone();
        }
        (format!("/3/{namespace}/{id}"), value)
    } else if let Some(id) = ids["musicbrainz"].as_str() {
        (
            format!("/ws/2/{}/{id}", kind.replace('_', "-")),
            json!({"id":id,"name":title,"title":title,"genres":[{"name":"Synth-pop"}]}),
        )
    } else if let Some(id) = ids["apple"].as_str() {
        (
            "/lookup".into(),
            json!({"results":[{"wrapperType":"collection","collectionId":id.parse::<u64>().unwrap(),"collectionName":title}]}),
        )
    } else if let Some(id) = ids["openopus"].as_str() {
        (
            format!("/work/detail/{id}.json"),
            json!({"status":{"success":"true"},"work":{"id":id,"title":title}}),
        )
    } else {
        panic!("unsupported example fixture {evidence}");
    };
    stub.document(&path, value);
    (path, title)
}

async fn validations(api: &Wire<'_>, other: &Wire<'_>) {
    let missing = Uuid::new_v4();
    api.call("search")
        .status(401)
        .query(json!({"q":"synthetic"}))
        .public()
        .send()
        .await;
    for query in [
        json!({"q":""}),
        json!({"q":"\0"}),
        json!({"q":"x","language":"zz-ZZ"}),
        json!({"q":"x","limit":101}),
    ] {
        api.call("search").status(400).query(query).send().await;
    }
    for query in [json!({"offset":100001}), json!({"order":"\0"})] {
        api.call("catalogLinks")
            .status(400)
            .at(json!({"id":missing}))
            .query(query)
            .send()
            .await;
    }
    api.call("catalogDetail")
        .status(400)
        .at(json!({"id":"invalid"}))
        .send()
        .await;
    for id in [json!(-1), json!("invalid")] {
        api.call("getMovie")
            .status(400)
            .at(json!({"id":id}))
            .send()
            .await;
    }
    api.call("catalogChanges")
        .status(400)
        .query(json!({"after":1}))
        .send()
        .await;
    api.call("catalogChanges")
        .status(409)
        .query(json!({"stream_id":missing}))
        .send()
        .await;
    let stream = other.call("lookupCompletions").data().await;
    api.call("lookupCompletions")
        .status(409)
        .query(json!({"stream_id":stream["stream_id"]}))
        .send()
        .await;
    api.call("catalogBatch")
        .status(400)
        .json(&json!({"items":[]}))
        .send()
        .await;
    for evidence in [
        json!({"kind":"movie","ids":{" ":"603","tmdb":"603"}}),
        json!({"kind":"movie","ids":{"tmdb":"603"},"query":" "}),
        json!({"kind":"movie","ids":{"tmdb":"603"},"query":"x".repeat(257)}),
    ] {
        api.call("discover")
            .status(400)
            .json(&evidence)
            .send()
            .await;
        api.call("submitLookup")
            .status(400)
            .json(&json!({"key":Uuid::new_v4(),"evidence":evidence}))
            .send()
            .await;
    }
    for invalid in [
        json!({"kind":"video"}),
        json!({"kind":"movie","ids":{"tmdb":"\0"}}),
        json!({"kind":"movie","ids":{"tmdb":603}}),
        json!({"kind":"movie","query":"Synthetic","unknown":true}),
        json!({"kind":"anime_episode","ids":{"tmdb_order":"100565/1/0"}}),
        json!({"kind":"anime_season","ids":{"tmdb_order":"100565/1/1"}}),
    ] {
        api.call("discover").status(400).json(&invalid).send().await;
    }
    api.call("discover")
        .status(400)
        .raw(b"{".to_vec(), true)
        .send()
        .await;
    api.call("discover")
        .status(415)
        .raw(b"{}".to_vec(), false)
        .send()
        .await;
    api.call("discover")
        .status(413)
        .raw(vec![b'x'; (1 << 21) + 1], true)
        .send()
        .await;
}

async fn ready(api: &Wire<'_>, request: &Value) -> Value {
    eventually("documented request completion", async || {
        let row = api
            .call("requestStatus")
            .at(json!({"request_id":request}))
            .data()
            .await;
        match row["state"].as_str().unwrap() {
            "queued" | "running" => None,
            "ready" => Some(row),
            state => panic!("unexpected request state {state}: {row}"),
        }
    })
    .await
}

async fn discover_all(
    api: &Wire<'_>,
    other: &Wire<'_>,
    examples: &Value,
) -> BTreeMap<String, (Value, Value)> {
    let mut pending = BTreeMap::new();
    for (kind, example) in object(examples) {
        if matches!(kind.as_str(), "book" | "audiobook") {
            continue;
        }
        let evidence = &example["value"];
        let decision = api.call("discover").status(202).json(evidence).send().await;
        let receipt = decision.json()["request_id"].take();
        assert_eq!(
            decision.json(),
            json!({"state":"pending","request_id":receipt})
        );
        assert_eq!(
            decision.headers[header::LOCATION].to_str().unwrap(),
            format!("/v1/requests/{}", text(&receipt))
        );
        let intent = json!({"key":Uuid::new_v4(),"evidence":evidence});
        let lookup = api
            .call("submitLookup")
            .status(202)
            .json(&intent)
            .send()
            .await;
        let request = lookup.json()["request_id"].take();
        assert_eq!(
            lookup.json(),
            json!({"state":"pending","request_id":request})
        );
        assert_eq!(
            lookup.headers[header::LOCATION].to_str().unwrap(),
            format!("/v1/lookups/{}", text(&request))
        );
        assert_eq!(
            api.call("submitLookup")
                .status(202)
                .json(&intent)
                .data()
                .await,
            lookup.json()
        );
        pending.insert(kind.clone(), (receipt, request));
    }
    let (receipt, request) = &pending["movie"];
    for (wire, operation, id) in [
        (other, "requestStatus", receipt),
        (other, "lookupStatus", request),
        (api, "requestStatus", request),
        (api, "lookupStatus", receipt),
    ] {
        wire.call(operation)
            .status(404)
            .at(json!({"request_id":id}))
            .send()
            .await;
    }
    assert_eq!(
        api.call("ensureMovie")
            .status(202)
            .at(json!({"id":603}))
            .data()
            .await,
        json!({"request_id":receipt})
    );
    pending
}

async fn editions(
    api: &Wire<'_>,
    service: &Service,
    pending: BTreeMap<String, (Value, Value)>,
    examples: &Value,
    schemas: &Value,
    fixtures: &BTreeMap<String, (String, String)>,
) -> BTreeMap<String, Value> {
    let mut ids = BTreeMap::new();
    for (kind, (receipt, request)) in pending {
        let entity = ready(api, &receipt).await["entity_id"].take();
        ids.insert(kind.clone(), entity.clone());
        let path = json!({"id":entity});
        assert_eq!(
            api.call("lookupStatus")
                .at(json!({"request_id":request}))
                .data()
                .await,
            json!({"state":"ready","request_id":request,"entity_id":entity})
        );
        let evidence = &examples[&kind]["value"];
        assert_eq!(
            api.call("discover").json(evidence).data().await,
            json!({"state":"resolved","entity_id":entity})
        );
        let reply = api.call("catalogDetail").at(path.clone()).send().await;
        let detail = reply.json();
        assert_eq!(
            service.json(&["catalog", "get", text(&entity)]).await,
            detail
        );
        let lookup = api
            .call("submitLookup")
            .json(&json!({"key":Uuid::new_v4(),"evidence":evidence}))
            .data()
            .await;
        assert_eq!(lookup["state"], "ready");
        assert_eq!(lookup["entity_id"], entity);
        assert_eq!(
            api.call("catalogEnsure").at(path.clone()).data().await["entity_id"],
            entity
        );
        if let Some(mbid) = evidence["ids"].get("musicbrainz") {
            assert_eq!(
                api.call("catalogEnsure")
                    .at(json!({"id":mbid}))
                    .data()
                    .await["entity_id"],
                entity
            );
        }
        let record = &detail["record"];
        let fields = &schemas[&kind]["value"]["record"];
        assert_eq!(
            object(record).keys().collect::<BTreeSet<_>>(),
            object(fields).keys().collect::<BTreeSet<_>>(),
            "{kind}"
        );
        assert_eq!(record["id"], entity);
        assert_eq!(record["detail"]["kind"], kind);
        assert_eq!(record["title"], fixtures[&kind].1);
        assert!(
            object(&evidence["ids"])
                .iter()
                .all(|(name, value)| record["ids"].get(name) == Some(value))
        );
        assert_eq!(reply.headers["x-heya-freshness"], "fresh");
        assert_eq!(record["detail"].get("data").is_some(), kind != "collection");
        if kind != "collection" {
            assert!(
                object(&record["detail"]["data"])
                    .keys()
                    .all(|key| fields["detail"]["data"].get(key).is_some())
            );
        }
        let sources = api.call("catalogSources").at(path.clone()).data().await;
        assert_eq!(sources["result"], detail);
        assert_eq!(sources["sources"][0]["fresh"], true);
        let prior = &reply.headers[header::ETAG];
        let weak = format!("W/{}", prior.to_str().unwrap()).parse().unwrap();
        let cached = api
            .call("catalogDetail")
            .status(304)
            .at(path)
            .etag(header::HeaderValue::from_static("\"other\""))
            .etag(weak)
            .send()
            .await;
        assert_eq!(&cached.headers[header::ETAG], prior);
    }
    assert_eq!(ids.values().map(text).collect::<BTreeSet<_>>().len(), 14);
    ids
}

fn item_ids(value: &Value) -> BTreeSet<&str> {
    rows(value).iter().map(|item| text(&item["id"])).collect()
}

async fn catalogue(api: &Wire<'_>, ids: &BTreeMap<String, Value>, title: &str) {
    api.call("genres").status(401).public().send().await;
    api.call("genres")
        .status(400)
        .query(json!({"group":"unknown"}))
        .send()
        .await;
    let screen = api.call("genres").data().await;
    assert_eq!(
        rows(&screen["items"])
            .iter()
            .map(|row| text(&row["name"]))
            .collect::<Vec<_>>(),
        ["Drama"]
    );
    let music = api
        .call("genres")
        .query(json!({"group":"music"}))
        .data()
        .await;
    assert_eq!(music["items"], json!([{"name":"Synth-pop","titles":2}]));
    let albums = api
        .call("genreTitles")
        .query(json!({"genre":"synth-pop","group":"music"}))
        .data()
        .await;
    assert_eq!(
        item_ids(&albums["items"]),
        BTreeSet::from([text(&ids["artist"]), text(&ids["release_group"])])
    );
    api.call("studioSearch")
        .status(400)
        .query(json!({"q":"x"}))
        .send()
        .await;
    api.call("studioTitles")
        .status(404)
        .at(json!({"kind":"company","id":"999"}))
        .send()
        .await;
    let movies = api
        .call("genres")
        .query(json!({"group":"movies","limit":1}))
        .data()
        .await;
    assert_eq!(
        movies,
        json!({"items":[{"name":"Drama","titles":1}],"next":null})
    );
    let titles = api
        .call("genreTitles")
        .query(json!({"genre":"dRaMa","group":"movies"}))
        .data()
        .await;
    assert_eq!(rows(&titles["items"]).len(), 1);
    assert_eq!(titles["items"][0]["id"], ids["movie"]);
    let studios = api
        .call("studioSearch")
        .query(json!({"q":"Example","limit":1}))
        .data()
        .await;
    assert_eq!(studios["next"], 1);
    let next = api
        .call("studioSearch")
        .query(json!({"offset":1}))
        .data()
        .await;
    assert_ne!(next["items"][0]["kind"], studios["items"][0]["kind"]);
    let company = api
        .call("studioTitles")
        .at(json!({"kind":"company","id":"18"}))
        .data()
        .await;
    assert_eq!(
        item_ids(&company["items"]),
        BTreeSet::from([text(&ids["movie"]), text(&ids["tv"]), text(&ids["anime"])])
    );
    let page = api.call("lookupCompletions").data().await;
    assert_eq!(
        rows(&page["completions"])
            .iter()
            .map(|row| text(&row["result"]["entity_id"]))
            .collect::<BTreeSet<_>>(),
        ids.values().map(text).collect()
    );
    assert_eq!(page["head"], 14);
    assert_eq!(page["next"], 14);
    let movie = api.call("ensureMovie").at(json!({"id":603})).data().await;
    let saved = api.call("getMovie").at(json!({"id":603})).send().await;
    assert_eq!(saved.json(), movie);
    assert_eq!(movie["movie"]["title"], title);
    api.call("getMovie")
        .status(304)
        .at(json!({"id":603}))
        .etag(saved.headers[header::ETAG].clone())
        .send()
        .await;
    let links = api
        .call("catalogLinks")
        .at(json!({"id":ids["anime_season"]}))
        .query(json!({"relation":"episode"}))
        .data()
        .await;
    assert_eq!(links["links"][0]["entity_id"], ids["anime_episode"]);
    assert_eq!(
        links["links"][0]["target"],
        json!({"kind":"anime_episode","scheme":"tmdb_order","value":"100565/1/1"})
    );
    let hits = api
        .call("discover")
        .json(&json!({"kind":"movie","query":title}))
        .data()
        .await;
    assert_eq!(hits["state"], "needs_selection");
    let hit = &hits["candidates"][0];
    assert_eq!(hit["id"], ids["movie"]);
    assert!(hit["candidate"].is_null());
    let mut intent =
        json!({"key":Uuid::new_v4(),"evidence":{"kind":"movie"},"entity_id":hit["id"]});
    let chosen = api.call("submitLookup").json(&intent).send().await;
    assert_eq!(chosen.json()["entity_id"], hit["id"]);
    assert_eq!(
        chosen.headers[header::LOCATION].to_str().unwrap(),
        format!("/v1/catalog/{}", text(&hit["id"]))
    );
    intent["evidence"]["kind"] = json!("collection");
    api.call("submitLookup")
        .status(409)
        .json(&intent)
        .send()
        .await;
}

async fn selections(
    api: &Wire<'_>,
    other: &Wire<'_>,
    stub: &Movies,
    ids: &BTreeMap<String, Value>,
    examples: &Value,
) {
    stub.document(
        "/3/search/movie",
        json!({"results":[{"id":603,"title":"Synthetic movie"}]}),
    );
    let evidence = json!({"kind":"movie","query":"Synthetic movie","upstream":true});
    let decision = api
        .call("discover")
        .status(202)
        .json(&evidence)
        .data()
        .await;
    ready(api, &decision["request_id"]).await;
    let decision = api.call("discover").json(&evidence).data().await;
    assert_eq!(decision["state"], "needs_selection");
    let hit = &decision["candidates"][0];
    assert!(hit["id"].is_null());
    let candidate = json!({"candidate":hit["candidate"]});
    other
        .call("resolveCandidate")
        .status(404)
        .json(&candidate)
        .send()
        .await;
    assert_eq!(
        api.call("resolveCandidate").json(&candidate).data().await,
        json!({"state":"resolved","entity_id":ids["movie"]})
    );

    let artist = text(&examples["artist"]["value"]["ids"]["musicbrainz"]).to_owned();
    let group = text(&examples["release_group"]["value"]["ids"]["musicbrainz"]).to_owned();
    stub.json_route("/ws/2/release-group",move |url| {
        let query = url.query_pairs().collect::<HashMap<_,_>>();
        assert_eq!(query["artist"],artist);
        assert_eq!(query["offset"],"0");
        json!({"release-group-count":1,"release-group-offset":0,"release-groups":[{"id":group,"title":"Synthetic release_group",
            "artist-credit":[{"artist":{"id":artist,"name":"Synthetic artist"}}]}]})
    });
    let artist = json!({"id":ids["artist"]});
    let next = || {
        api.call("catalogEnsure")
            .status(400)
            .at(artist.clone())
            .query(json!({"section":"release_groups:100"}))
    };
    next().send().await;
    let queued = api
        .call("catalogEnsure")
        .status(202)
        .at(artist.clone())
        .query(json!({"section":"release_groups"}))
        .data()
        .await;
    ready(api, &queued["request_id"]).await;
    let links = api
        .call("catalogLinks")
        .at(artist.clone())
        .query(json!({"relation":"release_group"}))
        .data()
        .await;
    assert_eq!(rows(&links["links"]).len(), 1);
    assert_eq!(links["links"][0]["entity_id"], ids["release_group"]);
    let edition = api.call("catalogDetail").at(artist.clone()).data().await;
    assert_eq!(
        edition["record"]["metrics"]["musicbrainz.release_groups.through"],
        1
    );
    assert_eq!(
        edition["record"]["metrics"]["musicbrainz.release_groups.total"],
        1
    );
    next().send().await;
    assert_eq!(stub.count("/3/search/movie"), 1);
    assert_eq!(stub.count("/ws/2/release-group"), 1);

    // TMDb's find route returns TV results for both namespaces.
    stub.document(
        "/3/find/tt8080808",
        json!({"tv_results":[{"id":555,"name":"Choice"}]}),
    );
    let evidence = json!({"kind":"anime","ids":{"imdb":"tt8080808"}});
    let pending = api
        .call("discover")
        .status(202)
        .json(&evidence)
        .data()
        .await;
    ready(api, &pending["request_id"]).await;
    let choices = api.call("discover").json(&evidence).data().await;
    let saved = api
        .call("submitLookup")
        .json(&json!({"key":Uuid::new_v4(),"evidence":evidence}))
        .data()
        .await;
    assert_eq!(choices["state"], "needs_selection");
    assert_eq!(saved["state"], choices["state"]);
    assert_eq!(saved["candidates"], choices["candidates"]);
    assert_eq!(saved["candidates"][0]["kind"], "anime");
    assert_eq!(stub.count("/3/find/tt8080808"), 1);
}

async fn reviewed_books(api: &Wire<'_>, service: &Service, examples: &Value, schemas: &Value) {
    let folder = tempfile::tempdir().unwrap();
    for kind in ["book", "audiobook"] {
        // These kinds use reviewed offline extracts, so importing an edition is the only setup.
        let evidence = &examples[kind]["value"];
        let canonical = &schemas[kind]["value"]["record"];
        let path = folder.path().join(format!("{kind}.json"));
        let extract = json!({"title":canonical["title"],"ids":evidence["ids"],"details":canonical["detail"]["data"]});
        std::fs::write(&path, extract.to_string()).unwrap();
        let id = service
            .json(&["catalog", "import-book", path.to_str().unwrap()])
            .await;
        let choice = api.call("discover").json(evidence).data().await;
        assert_eq!(choice, json!({"state":"resolved","entity_id":id}));
        let edition = api.call("catalogDetail").at(json!({"id":id})).data().await;
        let record = &edition["record"];
        assert_eq!(record["id"], id);
        assert_eq!(record["title"], canonical["title"]);
        assert_eq!(record["ids"], canonical["ids"]);
        assert_eq!(record["detail"]["kind"], kind);
        assert_eq!(
            record["detail"]["data"]["format"],
            canonical["detail"]["data"]["format"]
        );
        assert_eq!(service.json(&["catalog", "get", text(&id)]).await, edition);
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn generated_openapi_examples_match_real_http_responses() {
    let pg = Postgres::start("256m").await;
    let db = pg.database("metadata").await;
    let stub = Movies::start().await;
    let mut service = Service::metadata(db.url());
    service
        .settings
        .insert("HEYA_METADATA_FIXTURE_ORIGIN", stub.origin.clone());
    service.cli(&["migrate"]).await;
    db.sql("UPDATE provider_gate SET interval_ms=15").await;
    let spec = service.json(&["openapi"]).await;
    let examples = &spec["paths"]["/v1/discoveries"]["post"]["requestBody"]["content"]["application/json"]
        ["examples"];
    let schemas = &spec["paths"]["/v1/catalog/{id}"]["get"]["responses"]["200"]["content"]["application/json"]
        ["examples"];
    assert_eq!(object(examples).len(), 16);
    assert_eq!(
        object(examples).keys().collect::<BTreeSet<_>>(),
        object(schemas).keys().collect::<BTreeSet<_>>()
    );
    let fixtures: BTreeMap<_, _> = object(examples)
        .iter()
        .filter(|(kind, _)| !matches!(kind.as_str(), "book" | "audiobook"))
        .map(|(kind, example)| (kind.clone(), fixture(&stub, &example["value"])))
        .collect();
    let first = service.cli(&["client", "add", "contract-a"]).await;
    let second = service.cli(&["client", "add", "contract-b"]).await;
    let running = service.start("serve").await;
    let api = Wire {
        api: running.api(),
        spec: &spec,
        token: &first,
    };
    let other = Wire {
        api: running.api(),
        spec: &spec,
        token: &second,
    };
    assert_eq!(api.api.get("/openapi.json", 200).await.json(), spec);
    validations(&api, &other).await;
    let pending = discover_all(&api, &other, examples).await;
    assert!(stub.empty());
    let worker = service.start("worker").await;
    let ids = editions(&api, &service, pending, examples, schemas, &fixtures).await;
    catalogue(&api, &ids, &fixtures["movie"].1).await;
    assert_eq!(
        stub.paths(),
        fixtures
            .values()
            .map(|(path, _)| (path.clone(), 1))
            .collect()
    );
    selections(&api, &other, &stub, &ids, examples).await;
    let before = stub.paths();
    reviewed_books(&api, &service, examples, schemas).await;
    assert_eq!(stub.paths(), before);
    worker.stop().await;
    running.stop().await;
}
