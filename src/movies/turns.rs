//! Take turns between network addresses. The database supplies only waiting
//! receipt IDs, oldest first. Expired and remote receipts share a FIFO lane.
use std::collections::{HashMap, VecDeque};

use sqlx::PgPool;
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
}

impl Turns {
    pub(super) async fn next(&mut self, pool: &PgPool, provider: &str) -> sqlx::Result<Next> {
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
        Ok(self
            .lines
            .entry(provider.to_owned())
            .or_default()
            .next(&waiting, crate::limits::address))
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
        Next::Source(source)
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
