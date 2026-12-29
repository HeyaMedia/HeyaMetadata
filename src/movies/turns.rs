//! Take turns between network addresses. The database supplies only waiting
//! receipt IDs, oldest first. Expired receipts share one FIFO lane.
use std::collections::{HashMap, VecDeque};

use sqlx::{PgPool, postgres::PgListener};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, PartialEq)]
pub(super) enum Next {
    Any,
    Background,
    Source(i32),
}

#[derive(Default)]
struct Line {
    turn: u64,
    // Receipt IDs alone preserve the order. Rebuild the address groups on
    // every turn so a line never holds network information of its own.
    last: VecDeque<Uuid>,
}

#[derive(Default)]
pub(super) struct Turns {
    lines: HashMap<String, Line>,
    replies: Option<PgListener>,
}

async fn waiting(pool: &PgPool, provider: &str) -> sqlx::Result<Vec<(Uuid, i32)>> {
    let waiting: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT l.id,s.id FROM lookups l
             JOIN lookup_sections w ON w.lookup_id=l.id
             JOIN sources s ON s.id=w.source_id
             WHERE l.state='pending' AND s.provider=$1 AND s.state='waiting'
               AND s.retry_at<=now() ORDER BY l.created_at,s.id LIMIT 8192",
    )
    .bind(provider)
    .fetch_all(pool)
    .await?;
    Ok(waiting)
}

impl Turns {
    pub(super) async fn next(&mut self, pool: &PgPool, provider: &str) -> sqlx::Result<Next> {
        let waiting = waiting(pool, provider).await?;
        let local = self
            .lines
            .entry(provider.to_owned())
            .or_default()
            .next(&waiting, crate::limits::address);
        if waiting.len() < 2
            || local == Next::Background
            || waiting
                .iter()
                .any(|(id, _)| crate::limits::address(*id).is_some())
        {
            return Ok(local);
        }

        // Separate roles: ask the HTTP process for just the next source.
        // No address, receipt, group or caller key ever leaves its memory.
        let suggestion =
            tokio::time::timeout(Duration::from_millis(100), self.suggested(pool, provider)).await;
        match suggestion {
            Ok(Ok(source)) if waiting.iter().any(|(_, id)| *id == source) => {
                Ok(Next::Source(source))
            }
            _ => Ok(local),
        }
    }

    async fn suggested(&mut self, pool: &PgPool, provider: &str) -> sqlx::Result<i32> {
        if self.replies.is_none() {
            let mut replies = PgListener::connect_with(pool).await?;
            replies.listen("heya_next_source").await?;
            self.replies = Some(replies);
        }
        let nonce = Uuid::new_v4();
        sqlx::query("SELECT pg_notify('heya_turn', $1)")
            .bind(format!("{nonce} {provider}"))
            .execute(pool)
            .await?;
        let replies = self.replies.as_mut().unwrap();
        loop {
            let reply = replies.recv().await?;
            if let Some((id, source)) = reply.payload().split_once(' ')
                && id.parse::<Uuid>().ok() == Some(nonce)
                && let Ok(source) = source.parse()
            {
                return Ok(source);
            }
        }
    }
}

/// Give a separate worker a turn from the same in-memory line. Notifications
/// contain only a one-use correlation number and a provider or public source.
/// If this process goes away, the worker continues in arrival order.
pub(crate) async fn serve(pool: PgPool) {
    loop {
        if listen(&pool).await.is_err() {
            tracing::warn!("provider turns will resume after reconnecting");
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

async fn listen(pool: &PgPool) -> sqlx::Result<()> {
    let mut requests = PgListener::connect_with(pool).await?;
    requests.listen("heya_turn").await?;
    let mut lines = HashMap::<String, Line>::new();
    loop {
        let request = requests.recv().await?;
        let Some((nonce, provider)) = request.payload().split_once(' ') else {
            continue;
        };
        let Ok(nonce) = nonce.parse::<Uuid>() else {
            continue;
        };
        let waiting = waiting(pool, provider).await?;
        if !waiting
            .iter()
            .any(|(id, _)| crate::limits::address(*id).is_some())
        {
            continue;
        }
        // The worker has already reserved every fourth turn for background work.
        let line = lines.entry(provider.to_owned()).or_default();
        let source = line.choose(&waiting, crate::limits::address);
        sqlx::query("SELECT pg_notify('heya_next_source', $1)")
            .bind(format!("{nonce} {source}"))
            .execute(pool)
            .await?;
    }
}

impl Line {
    fn next(&mut self, waiting: &[(Uuid, i32)], address: impl Fn(Uuid) -> Option<u64>) -> Next {
        if waiting.is_empty() {
            self.last.clear();
            return Next::Any;
        }
        self.turn = self.turn.wrapping_add(1);
        if self.turn.is_multiple_of(4) {
            return Next::Background;
        }
        Next::Source(self.choose(waiting, address))
    }

    fn choose(&mut self, waiting: &[(Uuid, i32)], address: impl Fn(Uuid) -> Option<u64>) -> i32 {
        let mut history = HashMap::new();
        self.last.retain(|id| {
            let group = address(*id);
            if history.contains_key(&group) {
                return false;
            }
            history.insert(group, history.len());
            true
        });
        let &(id, source) = waiting
            .iter()
            .min_by_key(|(id, _)| history.get(&address(*id)).map_or(0, |i| history.len() - i))
            .unwrap();
        self.last.push_front(id);
        self.last.truncate(8192);
        source
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_scans_share_turns_with_small_ones_and_background_work() {
        let mut line = Line::default();
        let waiting = [
            (Uuid::new_v4(), 1),
            (Uuid::new_v4(), 2),
            (Uuid::new_v4(), 3),
        ];
        let who = |id| Some(if id == waiting[2].0 { 2 } else { 1 });
        assert_eq!(line.next(&waiting, who), Next::Source(1));
        assert_eq!(line.next(&waiting[1..], who), Next::Source(3));
        assert_eq!(line.next(&waiting[1..], who), Next::Source(2));
        assert_eq!(line.next(&waiting, who), Next::Background);
        assert_eq!(line.next(&waiting, |_| None), Next::Source(1));
    }
}
