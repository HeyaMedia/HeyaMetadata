//! A finite set of optional resources shared across requests. A missing
//! prerequisite sleeps until another provider supplies a verified claim.
use super::{Admission, Claims, Client, SourceKey, Tx, lookup, movies};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

// Only primary details, never a request to follow a link to another record.
// ClickHouse artist snapshots already include the complete first browse page.
pub(in crate::catalog) fn automatic(kind: &str) -> impl Iterator<Item = &'static str> + '_ {
    [
        "detail",
        "musicbrainz",
        "release_groups",
        "artwork",
        "ratings",
        "watch",
        "numbering",
        "tvdb",
        "tvmaze",
        "anime_lists",
        "wikidata",
        "listenbrainz",
        "lastfm_similar",
        "apple_similar",
        "trakt",
        "lastfm",
        "discography",
        "top_tracks",
        "similar",
        "lyrics",
        "openopus",
        "apple",
        "deezer",
        "spotify",
        "tidal",
        "discogs",
    ]
    .into_iter()
    .filter(move |s| {
        valid(kind, s)
            && (*s != "detail" || kind != "artist")
            && (*s != "release_groups" || !crate::musicbrainz::read_enabled())
    })
}

pub(super) fn valid(kind: &str, s: &str) -> bool {
    match s {
        "detail" | "wikidata" => true,
        "listenbrainz" | "lastfm_similar" => matches!(kind, "artist" | "recording"),
        "apple_similar" => kind == "artist",
        "trakt" => matches!(kind, "movie" | "tv" | "anime"),
        "artwork" => matches!(
            kind,
            "movie" | "tv" | "anime" | "artist" | "release" | "release_group"
        ),
        "ratings" => crate::catalog::screen::omdb_type(kind).is_some(),
        "anime_lists" => kind == "anime",
        "watch" => matches!(kind, "movie" | "tv" | "anime" | "season" | "anime_season"),
        "numbering" => matches!(kind, "tv" | "anime"),
        "tvdb" => matches!(kind, "tv" | "anime" | "movie" | "person"),
        "tvmaze" => matches!(kind, "tv" | "anime"),
        "musicbrainz" | "lastfm" | "discography" | "release_groups" | "top_tracks" | "similar" => {
            kind == "artist"
        }
        "lyrics" => kind == "recording",
        "openopus" => kind == "work",
        "apple" | "deezer" | "spotify" => {
            matches!(kind, "artist" | "recording" | "release" | "release_group")
        }
        "tidal" | "discogs" => matches!(kind, "artist" | "release" | "release_group"),
        _ => false,
    }
}

#[derive(sqlx::FromRow)]
struct Task {
    entity_id: Uuid,
    client_id: Uuid,
    language: String,
    section: String,
    kind: String,
    mbid: Option<Uuid>,
    provider: Option<String>,
    cour: Option<String>,
}
pub(in crate::catalog) fn resolve_key(
    kind: &str,
    ids: &Claims,
    language: &str,
    section: &str,
    mbid: Option<Uuid>,
) -> Option<SourceKey> {
    if section != "musicbrainz" {
        return lookup::section_key(kind, ids, language, section);
    }
    if let Some(id) = ids
        .get("musicbrainz")
        .cloned()
        .or_else(|| mbid.map(|m| m.to_string()))
    {
        return Some(SourceKey::new("musicbrainz", "artist", &id, "und"));
    }
    // Only a URL constructed from an existing provider claim can be used.
    let url = if let Some(id) = ids.get("deezer").filter(|s| lookup::positive(s)) {
        format!("https://www.deezer.com/artist/{id}")
    } else {
        format!(
            "https://music.apple.com/us/artist/{}",
            ids.get("apple").filter(|s| lookup::positive(s))?
        )
    };
    Some(SourceKey::new("musicbrainz", "artist_url", &url, "und"))
}

impl Task {
    fn key(&self, ids: &Claims) -> Option<SourceKey> {
        if let Some(cour) = &self.cour {
            let key = SourceKey::new(self.provider.as_ref()?, &self.kind, cour, "und");
            let (tvdb, _, _) = crate::catalog::anime_sources::address(&key)?;
            return (self.kind == "anime" && ids.get("tvdb")? == tvdb).then_some(key);
        }
        let key = resolve_key(&self.kind, ids, &self.language, &self.section, self.mbid)?;
        self.provider
            .as_ref()
            .is_none_or(|p| p == &key.provider)
            .then_some(key)
    }
}

// One reverse lookup, then at most one detail. The ordinary publication
// guard still requires the detail itself to confirm the storefront ID.
pub(super) async fn settled(tx: &mut Tx<'_>, generation: Uuid, entity: Option<Uuid>) -> Result<()> {
    sqlx::query("UPDATE lookup_extra x SET due=now(),mbid=(s.document#>>'{0,ids,musicbrainz}')::uuid,generation=NULL
        FROM source_record s WHERE x.generation=$1 AND s.generation=$1 AND s.kind='artist_url'
        AND s.state='ready' AND s.document#>>'{0,ids,musicbrainz}' IS NOT NULL")
        .bind(generation).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM lookup_extra WHERE generation=$1")
        .bind(generation)
        .execute(&mut **tx)
        .await?;
    if let Some(id) = entity {
        sqlx::query(
            "UPDATE lookup_extra SET due=now() WHERE entity_id=$1 AND due IS NULL
            AND generation IS NULL AND deadline>now()",
        )
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

pub async fn dispatch(pool: &PgPool, jobs: &Client) -> Result<()> {
    for _ in 0..16 {
        let mut tx = pool.begin().await?;
        // Serialize the short admission decision with other dispatchers.
        // A finishing worker locks source -> plan, so never lock the plan
        // before reserve() takes the source lock.
        let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(27090341)")
            .fetch_one(&mut *tx)
            .await?;
        if !available {
            break;
        }
        let task:Option<Task>=sqlx::query_as(
            "SELECT x.entity_id,x.client_id,x.language,x.section,e.kind,x.mbid,x.provider,x.cour FROM lookup_extra x
             JOIN entity e ON x.entity_id=e.id AND NOT e.retired WHERE due<=now() AND x.deadline>now()
             ORDER BY due,x.entity_id,x.section LIMIT 1")
            .fetch_optional(&mut *tx).await?;
        let Some(t) = task else { break };
        let mut delay = None;
        let mut waiting = None;
        let mut complete = false;
        if t.section == "watch" && crate::catalog::watch::fresh(&mut *tx, t.entity_id).await? {
            complete = true;
        } else if let Some(key) = t.key(&claims(&mut tx, t.entity_id).await?) {
            super::super::suggestions::gate(&mut tx, &key.provider).await?;
            let owner = (key.kind != "artist_url").then_some(t.entity_id);
            let (active,budget):(bool,bool)=sqlx::query_as("SELECT automatic AND NOT paused,next_start<now()+interval '60 seconds'
                AND (SELECT count(*) FROM source_record s WHERE s.provider=g.provider AND s.state IN ('queued','running')) < 32
                FROM provider_gate g WHERE provider=$1")
                .bind(&key.provider).fetch_one(&mut *tx).await?;
            if t.provider.is_some() && !active {
                complete = true;
            } else if !budget {
                delay = Some(60.0)
            } else {
                match movies::reserve(&mut tx, jobs, t.client_id, &key, owner, false, None).await? {
                    Admission::Pending(r) => waiting = Some(r.request_id),
                    Admission::Fresh if owner.is_none() => {
                        let id:Option<String>=sqlx::query_scalar("SELECT document#>>'{0,ids,musicbrainz}' FROM source_record
                            WHERE provider='musicbrainz' AND kind='artist_url' AND external=$1 AND language='und'")
                            .bind(key.external).fetch_one(&mut *tx).await?;
                        if let Some(mbid) = id {
                            sqlx::query("UPDATE lookup_extra SET mbid=$4,due=now() WHERE entity_id=$1 AND language=$2 AND section=$3")
                                .bind(t.entity_id).bind(t.language).bind(t.section).bind(Uuid::parse_str(&mbid)?)
                                .execute(&mut *tx).await?;
                            tx.commit().await?;
                            continue;
                        }
                        complete = true;
                    }
                    Admission::Full => delay = Some(30.0),
                    Admission::Paused => delay = Some(300.0),
                    _ => complete = true,
                }
            }
        } else if t.provider.is_some() {
            // The original claim was replaced. Automatic plans are computed
            // again on publication, never kept dormant for a missing ID.
            complete = true;
        } else {
            // Check once more under the publication lock so an arriving
            // identity cannot wake this row just before it goes to sleep.
            crate::catalog::lock(&mut tx).await?;
            if t.key(&claims(&mut tx, t.entity_id).await?).is_some() {
                delay = Some(0.0);
            }
        }
        if complete {
            sqlx::query(
                "DELETE FROM lookup_extra WHERE entity_id=$1 AND language=$2 AND section=$3",
            )
            .bind(t.entity_id)
            .bind(t.language)
            .bind(t.section)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("UPDATE lookup_extra SET due=CASE WHEN $4::float8 IS NULL THEN NULL ELSE now()+make_interval(secs=>$4) END,
                generation=$5, deadline=CASE WHEN provider IS NOT NULL AND $5::uuid IS NOT NULL
                  THEN now()+interval '1 hour' ELSE deadline END WHERE entity_id=$1 AND language=$2 AND section=$3")
                .bind(t.entity_id).bind(t.language).bind(t.section).bind(delay).bind(waiting).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

async fn claims(tx: &mut Tx<'_>, id: Uuid) -> Result<Claims> {
    Ok(
        sqlx::query_as::<_, (String, String)>("SELECT scheme,value FROM claim WHERE entity_id=$1")
            .bind(id)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .collect(),
    )
}
