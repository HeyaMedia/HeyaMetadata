//! Which anime follow each other. AniList says it first; AniDB fills gaps.

use super::{lists::Lists, media::Media};
use crate::{catalog::anime, sources};
use anyhow::Result;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};

/// A relation that AniDB states, between two entries known to AniList.
pub(super) struct Claim {
    from: i64,
    to: i64,
    role: String,
}

/// The relations in the kept AniDB answers.
pub(super) async fn anidb(pool: &PgPool, lists: &Lists) -> Result<Vec<Claim>> {
    let bodies: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT a.body FROM sources s JOIN answers a ON a.source_id=s.id
         WHERE s.provider='anidb' AND s.section<>'titles'",
    )
    .fetch_all(pool)
    .await?;
    tokio::task::block_in_place(|| {
        let mut claims = Vec::new();
        for body in bodies {
            let Ok(facts) = anime::anidb(&sources::unpack(&body)?) else {
                continue;
            };
            let Some(from) = facts.ids.get("anidb").and_then(|id| lists.anilist_of(id)) else {
                continue;
            };
            for link in &facts.links {
                if link.relation == "related_anime"
                    && let Some(role) = &link.role
                    && let Some(to) = link
                        .target
                        .as_ref()
                        .and_then(|t| lists.anilist_of(&t.value))
                    && from != to
                {
                    claims.push(Claim {
                        from,
                        to,
                        role: role.clone(),
                    });
                }
            }
        }
        Ok(claims)
    })
}

#[derive(Default)]
pub(super) struct Chains {
    /// Earlier and later, as directly stated.
    pub edges: BTreeSet<(i64, i64)>,
    /// Entries that are a shortened telling of another.
    pub recaps: BTreeSet<i64>,
    /// Pairs that AniDB calls side and parent story.
    pub sides: BTreeSet<(i64, i64)>,
    /// Where AniList and AniDB disagree. AniList's word is taken.
    pub disagreements: Vec<String>,
}

pub(super) fn chains(media: &BTreeMap<i64, Media>, claims: &[Claim]) -> Chains {
    let mut chains = Chains::default();
    let mut stated = BTreeMap::new();
    for anime in media.values() {
        if anime
            .title
            .shown()
            .is_some_and(|t| t.to_lowercase().contains("recap"))
        {
            chains.recaps.insert(anime.id);
        }
        for edge in anime.anime() {
            let other = edge.node.id;
            stated.insert((anime.id, other), edge.relation.as_str());
            match edge.relation.as_str() {
                "SEQUEL" => chains.edges.insert((anime.id, other)),
                "PREQUEL" => chains.edges.insert((other, anime.id)),
                "SUMMARY" => chains.recaps.insert(other),
                _ => false,
            };
        }
    }
    for claim in claims {
        let (from, to) = (claim.from, claim.to);
        let edge = match claim.role.as_str() {
            "Sequel" => (from, to),
            "Prequel" => (to, from),
            "Summary" => {
                chains.recaps.insert(to);
                continue;
            }
            "Side Story" | "Parent Story" => {
                chains.sides.insert((from, to));
                chains.sides.insert((to, from));
                continue;
            }
            _ => continue,
        };
        if chains.edges.contains(&edge) || !media.contains_key(&from) || !media.contains_key(&to) {
            continue;
        }
        match stated.get(&(from, to)).or_else(|| stated.get(&(to, from))) {
            Some(known) => chains.disagreements.push(format!(
                "{} and {}: AniDB says {}, AniList {known}",
                media[&from].name(),
                media[&to].name(),
                claim.role,
            )),
            None => {
                chains.edges.insert(edge);
            }
        }
    }
    chains
}

impl Chains {
    /// Every group that sequels and prequels connect, each anime in one.
    pub fn groups(&self, media: &BTreeMap<i64, Media>) -> Vec<BTreeSet<i64>> {
        let mut near = BTreeMap::<i64, Vec<i64>>::new();
        for &(a, b) in &self.edges {
            if media.contains_key(&a) && media.contains_key(&b) {
                near.entry(a).or_default().push(b);
                near.entry(b).or_default().push(a);
            }
        }
        let mut seen = BTreeSet::new();
        let mut groups = Vec::new();
        for &start in media.keys() {
            if !seen.insert(start) {
                continue;
            }
            let mut group = BTreeSet::from([start]);
            let mut queue = vec![start];
            while let Some(id) = queue.pop() {
                for &next in near.get(&id).into_iter().flatten() {
                    if seen.insert(next) {
                        group.insert(next);
                        queue.push(next);
                    }
                }
            }
            groups.push(group);
        }
        groups
    }

    /// `ids` in the order of the chain: everything that leads to an entry
    /// comes before it, and otherwise the earlier date.
    pub fn story(&self, media: &BTreeMap<i64, Media>, ids: &[i64]) -> Vec<i64> {
        let before = |id: i64| {
            let mut found = BTreeSet::new();
            let mut queue = vec![id];
            while let Some(id) = queue.pop() {
                for &(from, to) in &self.edges {
                    if to == id && found.insert(from) {
                        queue.push(from);
                    }
                }
            }
            found
        };
        let earlier: BTreeMap<i64, BTreeSet<i64>> =
            ids.iter().map(|&id| (id, before(id))).collect();
        let mut waiting: BTreeSet<i64> = ids.iter().copied().collect();
        let mut order = Vec::new();
        while !waiting.is_empty() {
            let date = |id: &i64| (media[id].start.order(), *id);
            // Entries of a loop do not wait for each other.
            let ready = waiting.iter().copied().filter(|id| {
                !earlier[id]
                    .iter()
                    .any(|e| e != id && waiting.contains(e) && !earlier[e].contains(id))
            });
            let Some(next) = ready
                .min_by_key(date)
                .or_else(|| waiting.iter().copied().min_by_key(date))
            else {
                break;
            };
            waiting.remove(&next);
            order.push(next);
        }
        order
    }
}
