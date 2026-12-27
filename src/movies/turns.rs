//! Whose lookup goes next at a provider. Installations take turns, so that the
//! first scan of one large library does not hold up all the others, and those
//! with a token from the operator go at least every second time.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use sqlx::PgPool;
use uuid::Uuid;

/// How long the list of installations with open lookups is believed.
const LOOK: Duration = Duration::from_secs(2);
/// Every so many turns belong to what no installation waits for.
const REST: u64 = 4;
/// The share of a provider's budget that installations without a token from the
/// operator may use up, in percent. The rest stays for the others.
const SHARE: i32 = 60;

/// What a provider is asked next.
#[derive(Debug, PartialEq)]
pub(super) enum Next {
    /// Whatever waits the longest.
    Any,
    /// Something that no lookup waits for, if there is something.
    Background,
    /// The source that an installation waits for.
    Source(i32),
}

/// An installation whose lookup waits at a provider, and its oldest source.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Waiting {
    client: Uuid,
    open: bool,
    source: i32,
}

#[derive(Default)]
struct Line {
    turn: u64,
    /// The turn that each installation had last.
    last: HashMap<Uuid, u64>,
    /// Whether the last turn went to one without a token.
    open: bool,
}

#[derive(Default)]
pub(super) struct Turns {
    /// When it was looked, and whether anybody has to take turns.
    looked: Option<(Instant, bool)>,
    lines: HashMap<String, Line>,
}

impl Turns {
    pub(super) async fn next(&mut self, pool: &PgPool, provider: &str) -> sqlx::Result<Next> {
        if !self.shared(pool).await? {
            return Ok(Next::Any);
        }
        let waiting: Vec<Waiting> = sqlx::query_as(
            "SELECT l.client_id AS client,c.open,
                    (array_agg(s.id ORDER BY l.created_at,s.id))[1] AS source
             FROM lookups l JOIN clients c ON c.id=l.client_id
             JOIN lookup_sections w ON w.lookup_id=l.id
             JOIN sources s ON s.id=w.source_id
             WHERE l.state='pending' AND s.provider=$1 AND s.state='waiting'
               AND s.retry_at<=now()
             GROUP BY 1,2",
        )
        .bind(provider)
        .fetch_all(pool)
        .await?;
        let spare = !waiting.iter().any(|w| w.open) || spare(pool, provider).await?;
        Ok(self
            .lines
            .entry(provider.to_owned())
            .or_default()
            .next(&waiting, spare))
    }

    /// Whether lookups of several installations wait, or of one without a token.
    async fn shared(&mut self, pool: &PgPool) -> sqlx::Result<bool> {
        if let Some((at, shared)) = self.looked
            && at.elapsed() < LOOK
        {
            return Ok(shared);
        }
        let shared: bool = sqlx::query_scalar(
            "SELECT count(DISTINCT l.client_id)>1 OR coalesce(bool_or(c.open),false)
             FROM lookups l JOIN clients c ON c.id=l.client_id WHERE l.state='pending'",
        )
        .fetch_one(pool)
        .await?;
        self.looked = Some((Instant::now(), shared));
        Ok(shared)
    }
}

/// Whether the budget of a provider has something for everybody.
async fn spare(pool: &PgPool, provider: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM provider_budgets b WHERE b.provider=$1
            AND b.allowance::bigint*$2 <= 100*(SELECT coalesce(sum(c.count),0)
                FROM provider_charges c WHERE c.provider=$1 AND c.started_at >= CASE b.period
                    WHEN 'rolling_day' THEN now()-interval '24 hours'
                    ELSE date_trunc('month',now(),'UTC') END))",
    )
    .bind(provider)
    .bind(SHARE)
    .fetch_one(pool)
    .await
}

impl Line {
    fn next(&mut self, waiting: &[Waiting], spare: bool) -> Next {
        self.turn += 1;
        if self.turn.is_multiple_of(REST) {
            return Next::Background;
        }
        let first = |open: bool| {
            waiting
                .iter()
                .filter(|w| w.open == open)
                .min_by_key(|w| (self.last.get(&w.client).copied().unwrap_or(0), w.source))
        };
        let (known, open) = (first(false), first(true).filter(|_| spare));
        let chosen = match (known, open) {
            (Some(known), Some(open)) => Some(if self.open { known } else { open }),
            (known, open) => known.or(open),
        }
        .cloned();
        // Without an installation there is only the rest.
        let Some(chosen) = chosen else {
            return Next::Background;
        };
        self.open = chosen.open;
        self.last.insert(chosen.client, self.turn);
        // Those that have nothing here for long are forgotten.
        let turn = self.turn;
        self.last.retain(|_, last| turn - *last < 10_000);
        Next::Source(chosen.source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(number: u8, open: bool) -> Waiting {
        Waiting {
            client: Uuid::from_u128(number.into()),
            open,
            source: number.into(),
        }
    }

    fn turns(waiting: &[Waiting], spare: bool, count: usize) -> Vec<Next> {
        let mut line = Line::default();
        (0..count).map(|_| line.next(waiting, spare)).collect()
    }

    fn times(turns: &[Next], source: i32) -> usize {
        turns.iter().filter(|t| **t == Next::Source(source)).count()
    }

    #[test]
    fn installations_take_turns_and_a_token_has_every_second() {
        let all = [
            waiting(1, false),
            waiting(2, true),
            waiting(3, true),
            waiting(4, true),
        ];
        let turns = turns(&all, true, 80);
        assert_eq!(times(&turns, 1), 30);
        for other in 2..=4 {
            assert_eq!(times(&turns, other), 10);
        }
        assert_eq!(turns.iter().filter(|t| **t == Next::Background).count(), 20);
    }

    #[test]
    fn the_last_of_a_budget_is_for_those_with_a_token() {
        let both = [waiting(1, false), waiting(2, true)];
        assert_eq!(times(&turns(&both, false, 40), 1), 30);
        let strangers = turns(&both[1..], false, 40);
        assert!(strangers.iter().all(|t| *t == Next::Background));
    }
}
