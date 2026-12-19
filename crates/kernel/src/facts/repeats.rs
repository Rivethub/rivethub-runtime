use std::collections::BTreeSet;
use std::collections::HashSet;

use jiff::Timestamp;
use uuid::Uuid;

use super::state::CONFLICT_WINDOW;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Author {
    Person {
        pinned: bool,
    },
    Session {
        session: String,
        settled: bool,
        owner: String,
        spaces: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredClaim {
    pub id: Uuid,
    pub value: String,
    pub at: Timestamp,
    pub recorded_at: Timestamp,
    pub author: Author,
    pub kept: bool,
}

impl StoredClaim {
    const fn repeatable(&self) -> bool {
        !self.kept && matches!(self.author, Author::Session { settled: true, .. })
    }

    fn session(&self) -> Option<&str> {
        match &self.author {
            Author::Person { .. } => None,
            Author::Session { session, .. } => Some(session),
        }
    }

    const fn base(&self) -> Option<bool> {
        match self.author {
            Author::Person { pinned } => Some(pinned),
            Author::Session { .. } => None,
        }
    }

    fn seen_by(&self, viewer: &Viewer<'_>) -> bool {
        match &self.author {
            Author::Person { .. } => true,
            Author::Session { owner, spaces, .. } => {
                viewer.owner == Some(owner.as_str())
                    || spaces
                        .iter()
                        .any(|space| viewer.spaces.contains(&space.as_str()))
            }
        }
    }
}

const SPACES_JUDGED: usize = 6;

struct Viewer<'a> {
    owner: Option<&'a str>,
    spaces: Vec<&'a str>,
}

#[must_use]
pub fn repeats(history: &[StoredClaim]) -> Vec<Uuid> {
    let mut order = ordered(history.iter());
    let mut gone = Vec::new();
    loop {
        let found: HashSet<Uuid> = pass(&order, None).into_iter().collect();
        if found.is_empty() {
            return gone;
        }
        gone.extend(
            order
                .iter()
                .filter(|claim| found.contains(&claim.id))
                .map(|claim| claim.id),
        );
        order.retain(|claim| !found.contains(&claim.id));
    }
}

#[must_use]
pub fn adds_nothing(history: &[StoredClaim], claim: &StoredClaim) -> bool {
    let order = ordered(history.iter().chain(std::iter::once(claim)));
    pass(&order, Some(claim.id)).contains(&claim.id)
}

fn ordered<'a>(claims: impl Iterator<Item = &'a StoredClaim>) -> Vec<&'a StoredClaim> {
    let mut order: Vec<&StoredClaim> = claims.collect();
    order.sort_by(|left, right| {
        (left.at, left.recorded_at, left.id).cmp(&(right.at, right.recorded_at, right.id))
    });
    order
}

fn pass(order: &[&StoredClaim], unstored: Option<Uuid>) -> Vec<Uuid> {
    let Some(views) = views(order) else {
        return Vec::new();
    };
    let mut needed = vec![false; order.len()];
    for view in views {
        let claims: Vec<&StoredClaim> = view
            .iter()
            .filter_map(|&index| order.get(index).copied())
            .collect();
        for (position, keep) in History::new(&claims, unstored)
            .needed()
            .into_iter()
            .enumerate()
        {
            if keep && let Some(slot) = view.get(position).and_then(|&index| needed.get_mut(index))
            {
                *slot = true;
            }
        }
    }
    order
        .iter()
        .zip(needed)
        .filter(|(claim, needed)| claim.repeatable() && !needed)
        .map(|(claim, _)| claim.id)
        .collect()
}

fn views(order: &[&StoredClaim]) -> Option<Vec<Vec<usize>>> {
    let mut owners: BTreeSet<Option<&str>> = BTreeSet::from([None]);
    let mut spaces: BTreeSet<&str> = BTreeSet::new();
    for claim in order {
        if let Author::Session {
            owner,
            spaces: shared,
            ..
        } = &claim.author
        {
            owners.insert(Some(owner.as_str()));
            spaces.extend(shared.iter().map(String::as_str));
        }
    }
    let spaces: Vec<&str> = spaces.into_iter().collect();
    if spaces.len() > SPACES_JUDGED {
        return None;
    }
    let mut views = vec![(0..order.len()).collect()];
    for owner in owners {
        for mask in 0_u32..(1 << spaces.len()) {
            let viewer = Viewer {
                owner,
                spaces: spaces
                    .iter()
                    .enumerate()
                    .filter(|(bit, _)| mask & (1 << bit) != 0)
                    .map(|(_, space)| *space)
                    .collect(),
            };
            views.push(
                order
                    .iter()
                    .enumerate()
                    .filter(|(_, claim)| claim.seen_by(&viewer))
                    .map(|(index, _)| index)
                    .collect(),
            );
        }
    }
    views.sort();
    views.dedup();
    Some(views)
}

struct History<'a> {
    claims: &'a [&'a StoredClaim],
    bases: Vec<Option<(usize, bool)>>,
    latest: Option<Timestamp>,
    unstored: Option<Uuid>,
}

impl<'a> History<'a> {
    fn new(claims: &'a [&'a StoredClaim], unstored: Option<Uuid>) -> Self {
        let mut base = None;
        let bases = claims
            .iter()
            .enumerate()
            .map(|(index, claim)| {
                if let Some(pinned) = claim.base() {
                    base = Some((index, pinned));
                }
                base
            })
            .collect();
        let latest = claims
            .iter()
            .filter(|claim| Some(claim.id) != unstored)
            .map(|claim| claim.recorded_at)
            .max();
        Self {
            claims,
            bases,
            latest,
            unstored,
        }
    }

    fn needed(&self) -> Vec<bool> {
        (0..self.claims.len())
            .map(|position| !self.repeat(position))
            .collect()
    }

    fn repeat(&self, position: usize) -> bool {
        let (Some(claim), Some(previous), Some(next)) = (
            self.claims.get(position),
            position
                .checked_sub(1)
                .and_then(|index| self.claims.get(index)),
            self.claims.get(position + 1),
        ) else {
            return false;
        };
        let latest = Some(claim.id) != self.unstored && Some(claim.recorded_at) == self.latest;
        previous.value == claim.value
            && next.value == claim.value
            && !latest
            && self.conflicts(position) == self.conflicts(position - 1)
            && !self.cited_later(position)
    }

    fn conflicts(&self, newest: usize) -> Vec<&'a str> {
        let Some(holder) = self.claims.get(newest) else {
            return Vec::new();
        };
        let base = self.bases.get(newest).copied().flatten();
        if base.is_some_and(|(_, pinned)| pinned) {
            return Vec::new();
        }
        let start = base.map_or(0, |(index, _)| index + 1);
        let mut seen: Vec<&str> = Vec::new();
        let mut found: Vec<&'a str> = Vec::new();
        for claim in self.claims.iter().take(newest + 1).skip(start).rev() {
            if holder.at.duration_since(claim.at) >= CONFLICT_WINDOW {
                break;
            }
            if claim.value != holder.value
                && !seen.contains(&claim.value.as_str())
                && claim.session() != holder.session()
            {
                seen.push(&claim.value);
                if claim.session().is_some() {
                    found.push(&claim.value);
                }
            }
        }
        if found.is_empty() {
            return found;
        }
        holder
            .session()
            .map(|_| holder.value.as_str())
            .into_iter()
            .chain(found)
            .collect()
    }

    fn cited_later(&self, position: usize) -> bool {
        let Some(claim) = self.claims.get(position) else {
            return false;
        };
        self.claims
            .iter()
            .enumerate()
            .skip(position + 1)
            .take_while(|(_, later)| later.at.duration_since(claim.at) < CONFLICT_WINDOW)
            .any(|(index, later)| {
                let base = self.bases.get(index).copied().flatten();
                later.value != claim.value
                    && !base.is_some_and(|(at, pinned)| pinned || at > position)
                    && claim.session() != later.session()
                    && !self
                        .claims
                        .iter()
                        .take(index)
                        .skip(position + 1)
                        .any(|between| {
                            between.value == claim.value && between.session() != later.session()
                        })
            })
    }
}
