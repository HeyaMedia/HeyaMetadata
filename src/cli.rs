use std::{io, net::SocketAddr};

use anyhow::Result;
use clap::{
    Parser, Subcommand,
    builder::{Styles, styling::AnsiColor},
};
use tracing_subscriber::EnvFilter;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().bold())
    .usage(AnsiColor::Green.on_default().bold())
    .literal(AnsiColor::Cyan.on_default().bold())
    .placeholder(AnsiColor::Blue.on_default());

#[derive(Parser)]
#[command(
    version, about, styles = STYLES,
    after_help = "Set HEYA_METADATA_DATABASE_URL for database commands. Run migrate once before starting the service."
)]
pub struct Cli {
    /// Write structured JSON logs to stderr.
    #[arg(long, global = true, env = "HEYA_METADATA_LOG_JSON")]
    log_json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Import and query a private MusicBrainz mirror.
    #[command(subcommand)]
    Musicbrainz(crate::musicbrainz::Command),
    /// More sources of music facts, such as TheAudioDB.
    Sources(crate::catalog::more::commands::Sources),
    /// Discover, inspect and correct shared metadata.
    Catalog(crate::catalog::commands::Catalog),
    /// Serve the API, its documentation and the catalogue website.
    Serve {
        /// HTTP socket address.
        #[arg(long, env = "HEYA_METADATA_LISTEN", default_value = "127.0.0.1:3071")]
        listen: SocketAddr,
        /// Also answer the read requests of the MusicBrainz API (/ws/2) at this
        /// address, from our own copy. It asks for no token, so keep it inside
        /// a trusted network.
        #[arg(long, env = "HEYA_METADATA_MUSICBRAINZ_LISTEN")]
        musicbrainz_listen: Option<SocketAddr>,
        /// Answer the MusicBrainz API (/ws/2) at the ordinary address too, for
        /// anybody who reaches it. Each visitor has an allowance a minute.
        #[arg(long, env = "HEYA_METADATA_MUSICBRAINZ_PUBLIC")]
        musicbrainz_public: bool,
        /// Run the scheduler alongside HTTP.
        #[arg(long, env = "HEYA_METADATA_CRON")]
        cron: bool,
        /// Process River jobs alongside HTTP.
        #[arg(long, env = "HEYA_METADATA_WORKER")]
        worker: bool,
    },
    /// Process queued jobs until interrupted.
    Worker {
        /// Also enqueue scheduled work.
        #[arg(long, env = "HEYA_METADATA_CRON")]
        cron: bool,
    },
    /// Schedule recurring work, or manage the persisted schedules.
    #[command(alias = "scheduler")]
    Cron {
        #[command(subcommand)]
        action: Option<crate::scheduler::Command>,
    },
    /// Parse the kept provider answers again and save them.
    Reparse {
        /// Only the answers of this provider.
        #[arg(long)]
        provider: Option<String>,
        /// Stop after this many answers.
        #[arg(long, value_parser=clap::value_parser!(i64).range(1..))]
        limit: Option<i64>,
        /// Only the answers for these items, by their number.
        #[arg(long)]
        item: Vec<i32>,
    },
    /// Fill the type of store releases from the kept answers of Deezer and
    /// Apple. Nothing else is changed and no provider is asked.
    ReleaseTypes,
    /// Tell servers that store releases say what they are, so that they read
    /// them again. Only change rows are written and no provider is asked.
    AnnounceReleaseTypes {
        /// Only releases unchanged since this time, such as
        /// 2026-12-25T03:30:00Z. A second run passes over those already told.
        #[arg(long)]
        before: String,
        /// Instead tell of the records in this file, one ID a line, of any kind.
        #[arg(long)]
        list: Option<std::path::PathBuf>,
        /// Stop after this many releases.
        #[arg(long, value_parser=clap::value_parser!(i64).range(1..))]
        limit: Option<i64>,
        #[arg(long, default_value_t = 500, value_parser=clap::value_parser!(i64).range(10..=5000))]
        per_minute: i64,
    },
    /// Queue the chart or the album list of artists for a shop, in the ordinary
    /// line, from a file of record IDs.
    QueueArtistLists {
        #[arg(long)]
        list: std::path::PathBuf,
        /// top_tracks, or discography for artists only a shop knows.
        #[arg(long)]
        section: String,
        #[arg(long, default_value_t = 60, value_parser=clap::value_parser!(u32).range(1..=600))]
        per_minute: u32,
    },
    /// Note which shop page lists each album, from the kept answers of Deezer
    /// and Apple. It goes on where it stopped and no shop is asked.
    ShopPages {
        /// Stop after this many answers.
        #[arg(long, value_parser=clap::value_parser!(i64).range(1..))]
        limit: Option<i64>,
    },
    /// Give store albums to another artist of the same name, from a list of
    /// lines `release-id artist-id`. Without --apply it only says what would
    /// change.
    MoveAlbums {
        #[arg(required_unless_present = "back")]
        list: Option<std::path::PathBuf>,
        /// Write the change, saving what stood before to this new file.
        #[arg(long)]
        apply: Option<std::path::PathBuf>,
        /// Put back what such a file holds.
        #[arg(long, conflicts_with_all = ["list", "apply"])]
        back: Option<std::path::PathBuf>,
    },
    /// Part store releases from the MusicBrainz releases that they were joined
    /// with, from lines `former-id release-id shop`. No shop is asked. Without
    /// --apply it only says what would change.
    PartReleases {
        #[arg(required_unless_present = "back")]
        list: Option<std::path::PathBuf>,
        /// Write the change, saving what stood before to this new file.
        #[arg(long)]
        apply: Option<std::path::PathBuf>,
        /// Put back what such a file holds.
        #[arg(long, conflicts_with_all = ["list", "apply"])]
        back: Option<std::path::PathBuf>,
    },
    /// Apply the rules for missing numbers, anime marks and artists' names to
    /// what is stored, from the kept answers. No provider is asked. Without
    /// --apply it only says what would change.
    Mend {
        #[arg(required_unless_present = "back")]
        part: Option<crate::catalog::mend::Part>,
        /// Write the change, saving what stood before to this new file.
        #[arg(long)]
        apply: Option<std::path::PathBuf>,
        /// Put back what such a file holds.
        #[arg(long, conflicts_with_all = ["part", "apply"])]
        back: Option<std::path::PathBuf>,
        /// Look at this many shows or artists at most.
        #[arg(long)]
        limit: Option<u32>,
        /// Show this many of the changes.
        #[arg(long, default_value_t = 10)]
        examples: usize,
    },
    /// Join a shop's own artist to the MusicBrainz artist of its name that the
    /// albums of its page prove. No shop is asked. Without --apply it only
    /// says which.
    JoinShopArtists {
        /// Join them, saving what stood before in this new directory, with
        /// restore.sql to put a pair back.
        #[arg(long)]
        apply: Option<std::path::PathBuf>,
        /// At most this many.
        #[arg(long)]
        limit: Option<usize>,
        /// Only the shop artists in this file, one a line, as the list has them.
        #[arg(long)]
        only: Option<std::path::PathBuf>,
    },
    /// Note the shop's date of each MusicBrainz release without one, from the
    /// kept answers. No provider is asked.
    ShopDates {
        /// A new file for what stood before.
        #[arg(long)]
        before: std::path::PathBuf,
    },
    /// Read the votes for pictures from the kept TMDB answers of films, series,
    /// anime and seasons. Nothing else is changed and no provider is asked.
    PictureVotes {
        /// Stop after this many answers.
        #[arg(long, value_parser=clap::value_parser!(i64).range(1..))]
        limit: Option<i64>,
        /// The most items that change in a minute.
        #[arg(long, default_value_t = 300, value_parser=clap::value_parser!(u32).range(1..))]
        per_minute: u32,
    },
    /// Read what Deezer and Apple say of songs' words from their kept answers.
    /// No shop is asked. Without --apply it only counts.
    ExplicitMarks {
        #[arg(long)]
        apply: bool,
    },
    /// Apply embedded database and River migrations.
    Migrate,
    /// Run a file of SQL steps against the database of the service.
    Sql { file: std::path::PathBuf },
    /// Inspect service and queue counts.
    Stats {
        /// Print machine-readable results.
        #[arg(long)]
        json: bool,
    },
    /// Enqueue one diagnostic job to verify a worker.
    QueuePing,
    /// Read, request or inspect a movie by TMDB ID.
    Movie {
        #[arg(value_enum)]
        action: MovieAction,
        /// Positive TMDB movie ID.
        id: i64,
        /// Requested locale, such as en-US, da-DK or ja-JP.
        #[arg(long, default_value = "en-US")]
        language: String,
    },
    /// Control new provider requests.
    Provider {
        #[arg(value_enum)]
        action: ProviderAction,
        #[arg(long, default_value = "tmdb")]
        source: String,
    },
    /// Set the rolling-day AniDB, OMDb or YouTube search allowance, or UTC-month Last.fm allowance.
    Budget {
        #[arg(value_parser=["anidb","omdb","lastfm","youtube"])]
        source: String,
        #[arg(value_parser=clap::value_parser!(i32).range(1..))]
        limit: i32,
    },
    /// Print the OpenAPI contract without opening the database.
    Openapi,
}

impl Cli {
    pub fn logging(&self) -> Result<()> {
        let filter = EnvFilter::builder()
            .with_default_directive(tracing::Level::INFO.into())
            .from_env()?;
        let logger = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(io::stderr);
        if self.log_json {
            logger.json().init();
        } else {
            logger.compact().init();
        }
        Ok(())
    }
}

pub fn json(value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer_pretty(io::stdout().lock(), value)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    #[test]
    fn valid_cli() {
        super::Cli::command().debug_assert();
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum MovieAction {
    /// Read the last successful snapshot.
    Get,
    /// Queue a lookup only when needed.
    Ensure,
    /// Show state, failure code and attempts.
    Explain,
    /// Grant one new budget to a failed movie.
    Retry,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum ProviderAction {
    Pause,
    Resume,
}

pub async fn movie(
    pool: &sqlx::PgPool,
    action: MovieAction,
    id: i64,
    language: &str,
) -> Result<()> {
    use crate::movies::{self, Admission};
    use anyhow::{Context, bail};
    let key = movies::Key::new(id, language)
        .context("expected a positive TMDB ID and a supported language")?;
    match action {
        MovieAction::Get => json(&movies::get(pool, &key).await?.context("not cached")?.0),
        MovieAction::Explain => json(
            &movies::explain(pool, &key)
                .await?
                .context("no lookup recorded")?,
        ),
        MovieAction::Ensure | MovieAction::Retry => {
            let retry = matches!(action, MovieAction::Retry);
            match movies::ensure(pool, crate::movies::Ticket::Internal, &key, retry).await? {
                Admission::Fresh => json(&movies::get(pool, &key).await?.context("not cached")?.0),
                Admission::Pending(_) => {
                    println!("Lookup pending for {id} ({})", key.language);
                    Ok(())
                }
                Admission::Missing => bail!("cached provider miss"),
                Admission::Full => bail!("queue at capacity"),
                Admission::Failed => bail!("inspect with movie explain before retrying"),
                Admission::Paused => bail!("TMDB is paused"),
                Admission::NotFailed => bail!("only failed lookups can be retried"),
            }
        }
    }
}
