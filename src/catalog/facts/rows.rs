//! One struct per table of migration 0011. Field names are column names, and
//! the same struct writes a row and reads it back.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A `double precision` value. It is sent as a number and read back as the
/// server's text, since `serde_json` can round a number off by one bit.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Real(pub f64);

impl Serialize for Real {
    fn serialize<S: Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_f64(self.0)
    }
}

impl<'de> Deserialize<'de> for Real {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        String::deserialize(input)?
            .parse()
            .map(Real)
            .map_err(serde::de::Error::custom)
    }
}

macro_rules! row {
    ($($name:ident { $($field:ident: $type:ty),* $(,)? })*) => {$(
        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub(super) struct $name {
            pub source: i32,
            $(pub $field: $type,)*
        }
    )*};
}

row! {
    Fact { detail: Option<i16>, watch: bool, digest: String }
    SourceId { scheme: i32, value: String }
    Title { kind: i16, position: i32, language: Option<i32>, value: String }
    Description { language: i32, body: String }
    EntityGenre { position: i32, genre_name: i32 }
    EntityKeyword { position: i32, keyword: i32 }
    Metric { name: i32, value: i64 }
    RatingRow {
        position: i32, provider: i32, system: i32, votes: Option<i64>, value: Real, scale: Real,
    }
    Artwork {
        slot: i16, position: i32, cover: Option<String>, image_id: Option<String>, image_source: i32,
        category: i32, language: Option<i32>, width: Option<i32>, height: Option<i32>,
        likes: Option<i32>, path: String, thumbnail: Option<String>,
    }
    LyricsRow {
        instrumental: bool, id: String, plain_sha256: Option<String>,
        synced_sha256: Option<String>,
    }
    Certification { country: i32, certification: String }
    ReleaseEventRow {
        position: i32, country: i32, format: Option<i32>, date: Option<String>,
        certification: Option<String>,
    }
    WatchService {
        provider_key: String, provider: i32, logo_path: Option<String>,
        title_url: Option<String>,
    }
    WatchRegionRow { country: i32, url: String }
    WatchOffer { country: i32, offer: i32, providers: Vec<String> }

    Movie {
        budget: Option<i64>, revenue: Option<i64>, popularity: Option<Real>,
        runtime: Option<i32>, original_language: Option<i32>, status: Option<i32>,
        adult: Option<bool>, animation: Option<bool>, countries: Vec<i32>,
        languages: Vec<i32>, tagline: Option<String>, homepage: Option<String>,
    }
    SeriesRow {
        seasons: Option<i32>, episodes: Option<i32>, original_language: Option<i32>,
        status: Option<i32>, format: Option<i32>, in_production: Option<bool>,
        runtimes: Vec<i32>, languages: Vec<i32>, countries: Vec<i32>,
        last_air_date: Option<String>, next_air_date: Option<String>, homepage: Option<String>,
    }
    BroadcastRow {
        network: Option<i32>, web_channel: Option<i32>, country: Option<i32>,
        timezone: Option<i32>, days: Vec<String>, air_time: Option<String>,
        official_site: Option<String>, source_url: String,
    }
    ScheduledEpisodeRow {
        slot: i16, season: Option<i32>, number: Option<i32>, title: Option<String>,
        date: Option<String>, airstamp: Option<String>,
    }
    SeasonRow {
        number: i32, episode_count: Option<i32>, series_id: String, anidb_entry: Option<String>,
    }
    EpisodeRow {
        season: i32, episode: i32, runtime: Option<i32>, category: Option<i32>,
        series_id: String, production_code: Option<String>,
    }
    PersonRow {
        popularity: Option<Real>, gender: Option<i32>, department: Option<i32>,
        birth_place: Option<String>, died: Option<String>, homepage: Option<String>,
    }
    Book {
        format: i16, language: Option<i32>, publisher: Option<i32>,
        openlibrary_work: Option<String>, published: Option<String>, edition: Option<String>,
        authors: Vec<String>, narrators: Vec<String>,
    }
    MusicRelease { country: Option<i32>, barcode: Option<String> }
    MusicRecording { duration_ms: Option<i64>, isrcs: Vec<String> }
    MusicWork { category: Option<i32> }

    CastCredit {
        ordinal: i32, person: Option<i32>, position: Option<i32>, guest: bool,
        character: Option<String>, name: Option<String>, image: Option<String>,
    }
    CrewCredit {
        ordinal: i32, person: Option<i32>, job: Option<i32>, creator: bool,
        name: Option<String>, image: Option<String>,
    }
    Filmography {
        ordinal: i32, title: Option<i32>, job: Option<i32>, position: Option<i32>,
        score: Option<Real>, known_for: bool, character: Option<String>, name: Option<String>,
        image: Option<String>, date: Option<String>, overview: Option<String>,
    }
    EntityCompany { ordinal: i32, company: i32, target: Option<i32>, network: bool }
    SeasonList {
        ordinal: i32, season: Option<i32>, number: Option<i32>, name: Option<String>,
        image: Option<String>, date: Option<String>, overview: Option<String>,
    }
    EpisodeList {
        ordinal: i32, episode: Option<i32>, number: Option<i32>, category: Option<i32>,
        duration_ms: Option<i64>, name: Option<String>, image: Option<String>,
        date: Option<String>, overview: Option<String>,
    }
    EpisodePlacement {
        ordinal: i32, episode: Option<i32>, duration_ms: Option<i64>, name: Option<String>,
        image: Option<String>, date: Option<String>,
    }
    Translation {
        ordinal: i32, episode: Option<i32>, name: Option<String>, overview: Option<String>,
    }
    Video { ordinal: i32, video: Option<i32>, category: Option<i32>, name: Option<String> }
    SimilarTitle {
        ordinal: i32, title: Option<i32>, position: Option<i32>, score: Option<Real>,
        recommended: bool, name: Option<String>, image: Option<String>, date: Option<String>,
        overview: Option<String>,
    }
    StoreRelease {
        ordinal: i32, release: Option<i32>, category: Option<i32>, position: Option<i32>,
        medium: Option<i32>, duration_ms: Option<i64>, song_album: bool, artist: Option<String>,
        name: Option<String>, image: Option<String>, date: Option<String>,
    }
    StoreTrack {
        ordinal: i32, recording: Option<i32>, category: Option<i32>, position: Option<i32>,
        medium: Option<i32>, duration_ms: Option<i64>, top: bool, artist: Option<String>,
        name: Option<String>, image: Option<String>, date: Option<String>,
    }
    Member {
        ordinal: i32, member: Option<i32>, position: Option<i32>, name: Option<String>,
        image: Option<String>, date: Option<String>, overview: Option<String>,
    }
    CollectionRow {
        ordinal: i32, collection: Option<i32>, name: Option<String>, image: Option<String>,
    }
    AnimeRelation {
        ordinal: i32, entry: Option<i32>, role: Option<i32>, kind: i16, name: Option<String>,
        image: Option<String>, image_thumbnail: Option<String>, date: Option<String>,
    }
    ArtistCredit {
        ordinal: i32, artist: Option<i32>, role: Option<i32>, composer: bool,
        name: Option<String>,
    }
    Address { ordinal: i32, site: Option<i32>, url: String }
    LinkTitle { ordinal: i32, language: i32, title: String }
    LinkExternalId { ordinal: i32, scheme: i32, value: String }
    EpisodeNumber {
        ordinal: i32, position: i32, scheme: i32, season: i32, episode: String,
        absolute: Option<String>,
    }
}

/// The fact tables. The list in brackets names the `double precision` columns.
macro_rules! tables {
    ($($table:ident: $row:ident [$($real:literal),*],)*) => {
        #[derive(Debug, Default)]
        pub(super) struct Rows {
            $(pub $table: Vec<$row>,)*
        }

        impl Rows {
            /// One statement for each table that has rows. `fact` comes first,
            /// since the others refer to it.
            pub async fn insert(&self, conn: &mut sqlx::PgConnection) -> anyhow::Result<()> {
                $(
                    if !self.$table.is_empty() {
                        sqlx::query(concat!(
                            "INSERT INTO ", stringify!($table),
                            " SELECT * FROM jsonb_populate_recordset(NULL::",
                            stringify!($table), ", $1::jsonb)"
                        ))
                        .bind(serde_json::to_string(&self.$table)?)
                        .execute(&mut *conn)
                        .await?;
                    }
                )*
                Ok(())
            }

            /// Add one row that `SELECT` returned.
            pub fn push(&mut self, table: &str, row: &str) -> anyhow::Result<()> {
                match table {
                    $(stringify!($table) => self.$table.push(serde_json::from_str(row)?),)*
                    other => anyhow::bail!("unknown fact table {other}"),
                }
                Ok(())
            }
        }

        /// Every row of the sources in `$1`, as one statement.
        pub(super) fn select() -> String {
            let mut parts = Vec::new();
            $({
                let reals: &[&str] = &[$($real),*];
                let mut row = "to_jsonb(r)".to_owned();
                for column in reals {
                    row = format!("({row} || jsonb_build_object('{column}', r.{column}::text))");
                }
                parts.push(format!(
                    "SELECT '{t}' AS t, r.source, {row}::text AS row FROM {t} r \
                     WHERE r.source = ANY($1)",
                    t = stringify!($table),
                ));
            })*
            parts.join(" UNION ALL ")
        }
    };
}

tables! {
    fact: Fact [],
    source_id: SourceId [],
    title: Title [],
    description: Description [],
    entity_genre: EntityGenre [],
    entity_keyword: EntityKeyword [],
    metric: Metric [],
    rating: RatingRow ["value", "scale"],
    artwork: Artwork [],
    lyrics: LyricsRow [],
    certification: Certification [],
    release_event: ReleaseEventRow [],
    watch_service: WatchService [],
    watch_region: WatchRegionRow [],
    watch_offer: WatchOffer [],
    movie: Movie ["popularity"],
    series: SeriesRow [],
    broadcast: BroadcastRow [],
    scheduled_episode: ScheduledEpisodeRow [],
    season: SeasonRow [],
    episode: EpisodeRow [],
    person: PersonRow ["popularity"],
    book: Book [],
    music_release: MusicRelease [],
    music_recording: MusicRecording [],
    music_work: MusicWork [],
    cast_credit: CastCredit [],
    crew_credit: CrewCredit [],
    filmography: Filmography ["score"],
    entity_company: EntityCompany [],
    season_list: SeasonList [],
    episode_list: EpisodeList [],
    episode_placement: EpisodePlacement [],
    translation: Translation [],
    video: Video [],
    similar_title: SimilarTitle ["score"],
    store_release: StoreRelease [],
    store_track: StoreTrack [],
    member: Member [],
    collection: CollectionRow [],
    anime_relation: AnimeRelation [],
    artist_credit: ArtistCredit [],
    link: Address [],
    link_title: LinkTitle [],
    link_external_id: LinkExternalId [],
    episode_number: EpisodeNumber [],
}
