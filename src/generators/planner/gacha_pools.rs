//! Every card a standard scout can draw, as the game's `gacha_available` table lists it.
//!
//! A scout's pool is nearly the pool of the scout before it, so each card type's pools are
//! published as a chain in banner order: a rarity is listed in full once, and every later scout
//! names only the cards that joined or left it.
//!
//! The order of a rarity's cards carries their odds. The cards a planner entry does not feature
//! share what its pickups leave of the rarity's rate evenly, and when that does not divide, the
//! first cards in the list take one millionth more each.

#![allow(non_snake_case)]

use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use tracing::warn;

const CHARACTER_CARD_TYPE: i64 = 1;
const SUPPORT_CARD_TYPE: i64 = 2;

#[derive(Debug, Default, Serialize)]
pub struct PlannerGachaPools {
    pub version: u8,
    pub character: Vec<PlannerGachaPool>,
    pub support: Vec<PlannerGachaPool>,
}

/// A scout without changes draws from the same cards as the scout before it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PlannerGachaPool {
    pub gacha_id: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<PlannerPoolChange>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PlannerPoolChange {
    /// The rarity's whole list, which starts a chain or replaces an order that no longer fits.
    Members { rarity: i64, members: Vec<i64> },
    /// Against the scout before: `removed` leave the list, then `added` join its end.
    Delta {
        rarity: i64,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        added: Vec<i64>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        removed: Vec<i64>,
    },
}

/// A `gacha_available` row of a standard scout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PoolMember {
    pub card_id: i64,
    pub rarity: i64,
    pub odds: i64,
}

/// A scout to publish. `members` are in table order and `featured` are the cards its planner
/// entry lists with a rate of their own.
pub(super) struct ScoutPool<'a> {
    pub gacha_id: i64,
    pub card_type: i64,
    pub members: &'a [PoolMember],
    pub featured: BTreeSet<i64>,
}

/// Each rarity's cards in the order the scout before left them.
type RarityLists = BTreeMap<i64, Vec<i64>>;

/// Chains `scouts`, which arrive in banner order, by card type.
pub(super) fn encodePools<'a>(
    version: u8,
    scouts: impl IntoIterator<Item = ScoutPool<'a>>,
) -> PlannerGachaPools {
    let mut pools = PlannerGachaPools {
        version,
        ..PlannerGachaPools::default()
    };
    let mut previous_character = None;
    let mut previous_support = None;

    for scout in scouts {
        let (chain, previous) = match scout.card_type {
            CHARACTER_CARD_TYPE => (&mut pools.character, &mut previous_character),
            SUPPORT_CARD_TYPE => (&mut pools.support, &mut previous_support),
            _ => continue,
        };
        let (pool, lists) = encodePool(&scout, previous.as_ref());

        chain.push(pool);
        *previous = Some(lists);
    }

    pools
}

fn encodePool(
    scout: &ScoutPool,
    previous: Option<&RarityLists>,
) -> (PlannerGachaPool, RarityLists) {
    let mut rows_by_rarity = BTreeMap::<i64, Vec<&PoolMember>>::new();
    for member in scout.members {
        rows_by_rarity
            .entry(member.rarity)
            .or_default()
            .push(member);
    }

    let rarities = rows_by_rarity
        .keys()
        .chain(previous.into_iter().flat_map(RarityLists::keys))
        .copied()
        .collect::<BTreeSet<_>>();
    let mut changes = Vec::new();
    let mut lists = RarityLists::new();

    for rarity in rarities {
        let rows = rows_by_rarity.remove(&rarity).unwrap_or_default();
        let before = previous.and_then(|lists| lists.get(&rarity));
        let (change, list) = encodeRarity(scout, rarity, &rows, before);

        changes.extend(change);
        if !list.is_empty() {
            lists.insert(rarity, list);
        }
    }

    (
        PlannerGachaPool {
            gacha_id: scout.gacha_id,
            changes,
        },
        lists,
    )
}

/// A rarity's change against `before`, the scout before's list, and the list this scout leaves.
fn encodeRarity(
    scout: &ScoutPool,
    rarity: i64,
    rows: &[&PoolMember],
    before: Option<&Vec<i64>>,
) -> (Option<PlannerPoolChange>, Vec<i64>) {
    let odds_by_card = rows
        .iter()
        .map(|member| (member.card_id, member.odds))
        .collect::<BTreeMap<_, _>>();

    if let Some(before) = before {
        let kept = before
            .iter()
            .copied()
            .filter(|card_id| odds_by_card.contains_key(card_id))
            .collect::<Vec<_>>();
        let known = before.iter().copied().collect::<BTreeSet<_>>();
        let added = rows
            .iter()
            .map(|member| member.card_id)
            .filter(|card_id| !known.contains(card_id))
            .collect::<Vec<_>>();
        let removed = before
            .iter()
            .copied()
            .filter(|card_id| !odds_by_card.contains_key(card_id))
            .collect::<Vec<_>>();
        let chained = kept.iter().chain(&added).copied().collect::<Vec<_>>();

        let is_shorter = added.len() + removed.len() < rows.len();
        if is_shorter && listReproducesOdds(&chained, &odds_by_card, &scout.featured) {
            let is_unchanged = added.is_empty() && removed.is_empty();
            let change = (!is_unchanged).then_some(PlannerPoolChange::Delta {
                rarity,
                added,
                removed,
            });
            return (change, chained);
        }
    }

    let members = orderedMembers(scout, rarity, rows, &odds_by_card);
    let is_absent_before = before.is_none() && members.is_empty();
    let change = (!is_absent_before).then_some(PlannerPoolChange::Members {
        rarity,
        members: members.clone(),
    });

    (change, members)
}

/// The table's order when it carries the odds, as it does for nearly every scout, else the cards
/// with the larger share first.
fn orderedMembers(
    scout: &ScoutPool,
    rarity: i64,
    rows: &[&PoolMember],
    odds_by_card: &BTreeMap<i64, i64>,
) -> Vec<i64> {
    let table_order = rows.iter().map(|member| member.card_id).collect::<Vec<_>>();
    if listReproducesOdds(&table_order, odds_by_card, &scout.featured) {
        return table_order;
    }

    let mut by_share = rows.to_vec();
    // Stable, so cards with the same odds keep their table order.
    by_share.sort_by_key(|member| Reverse(member.odds));
    let larger_first = by_share
        .iter()
        .map(|member| member.card_id)
        .collect::<Vec<_>>();

    if !listReproducesOdds(&larger_first, odds_by_card, &scout.featured) {
        warn!(
            gacha_id = scout.gacha_id,
            rarity, "scout odds are not an even split, its published pool only approximates them"
        );
    }

    larger_first
}

/// Whether a reader of `list` arrives at the table's odds: the cards outside `featured` split
/// their total evenly and the first of them take the millionths left over.
fn listReproducesOdds(
    list: &[i64],
    odds_by_card: &BTreeMap<i64, i64>,
    featured: &BTreeSet<i64>,
) -> bool {
    let shared = list
        .iter()
        .filter(|card_id| !featured.contains(*card_id))
        .filter_map(|card_id| odds_by_card.get(card_id).copied())
        .collect::<Vec<_>>();
    let Some(count) = i64::try_from(shared.len()).ok().filter(|count| *count > 0) else {
        return true;
    };

    let total = shared.iter().sum::<i64>();
    let even_share = total / count;
    let leftover = usize::try_from(total % count).unwrap_or_default();

    shared
        .iter()
        .enumerate()
        .all(|(position, odds)| *odds == even_share + i64::from(position < leftover))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn member(card_id: i64, rarity: i64, odds: i64) -> PoolMember {
        PoolMember {
            card_id,
            rarity,
            odds,
        }
    }

    fn scout<'a>(gacha_id: i64, members: &'a [PoolMember], featured: &[i64]) -> ScoutPool<'a> {
        ScoutPool {
            gacha_id,
            card_type: CHARACTER_CARD_TYPE,
            members,
            featured: featured.iter().copied().collect(),
        }
    }

    #[test]
    fn firstScoutListsEveryRarityInTableOrder() {
        let members = [
            member(100301, 3, 7500),
            member(100101, 3, 11250),
            member(100201, 3, 11250),
            member(100401, 2, 180000),
            member(100501, 1, 790000),
        ];

        let pools = encodePools(7, [scout(30001, &members, &[100301])]);

        assert_eq!(pools.version, 7);
        assert!(pools.support.is_empty());
        assert_eq!(
            pools.character,
            vec![PlannerGachaPool {
                gacha_id: 30001,
                changes: vec![
                    PlannerPoolChange::Members {
                        rarity: 1,
                        members: vec![100501],
                    },
                    PlannerPoolChange::Members {
                        rarity: 2,
                        members: vec![100401],
                    },
                    PlannerPoolChange::Members {
                        rarity: 3,
                        members: vec![100301, 100101, 100201],
                    },
                ],
            }]
        );
    }

    #[test]
    fn laterScoutNamesOnlyTheCardsThatJoinedOrLeft() {
        let first = [
            member(100101, 3, 10000),
            member(100201, 3, 10000),
            member(100301, 3, 10000),
            member(100401, 2, 180000),
        ];
        let second = [
            member(100101, 3, 11250),
            member(100301, 3, 11250),
            member(100601, 3, 7500),
            member(100401, 2, 180000),
        ];
        let third = second.clone();

        let pools = encodePools(
            1,
            [
                scout(30001, &first, &[]),
                scout(30002, &second, &[100601]),
                scout(30003, &third, &[100601]),
            ],
        );

        assert_eq!(
            pools.character[1],
            PlannerGachaPool {
                gacha_id: 30002,
                changes: vec![PlannerPoolChange::Delta {
                    rarity: 3,
                    added: vec![100601],
                    removed: vec![100201],
                }],
            }
        );
        assert_eq!(
            pools.character[2],
            PlannerGachaPool {
                gacha_id: 30003,
                changes: Vec::new(),
            }
        );
    }

    #[test]
    fn cardTypesChainApart() {
        let characters = [member(100101, 3, 30000)];
        let supports = [member(30001, 3, 30000)];
        let more_characters = [member(100101, 3, 15000), member(100201, 3, 15000)];
        let support_scout = ScoutPool {
            gacha_id: 30002,
            card_type: SUPPORT_CARD_TYPE,
            members: &supports,
            featured: BTreeSet::new(),
        };

        let pools = encodePools(
            1,
            [
                scout(30001, &characters, &[]),
                support_scout,
                scout(30003, &more_characters, &[]),
            ],
        );

        assert_eq!(
            pools.support,
            vec![PlannerGachaPool {
                gacha_id: 30002,
                changes: vec![PlannerPoolChange::Members {
                    rarity: 3,
                    members: vec![30001],
                }],
            }]
        );
        assert_eq!(
            pools.character[1].changes,
            vec![PlannerPoolChange::Delta {
                rarity: 3,
                added: vec![100201],
                removed: Vec::new(),
            }]
        );
    }

    #[test]
    fn leftoverOddsGoToTheFirstCardsOfTheList() {
        // Ten millionths over three cards leave one.
        let table_order_fits = [
            member(100101, 3, 4),
            member(100201, 3, 3),
            member(100301, 3, 3),
        ];
        let table_order_misleads = [
            member(100101, 3, 3),
            member(100201, 3, 3),
            member(100301, 3, 4),
        ];

        let fitting = encodePools(1, [scout(30001, &table_order_fits, &[])]);
        let reordered = encodePools(1, [scout(30001, &table_order_misleads, &[])]);

        assert_eq!(
            fitting.character[0].changes,
            vec![PlannerPoolChange::Members {
                rarity: 3,
                members: vec![100101, 100201, 100301],
            }]
        );
        assert_eq!(
            reordered.character[0].changes,
            vec![PlannerPoolChange::Members {
                rarity: 3,
                members: vec![100301, 100101, 100201],
            }]
        );
    }

    #[test]
    fn chainRestartsWhenTheOrderBeforeNoLongerCarriesTheOdds() {
        let first = [
            member(100101, 3, 4),
            member(100201, 3, 3),
            member(100301, 3, 3),
        ];
        let second = [
            member(100101, 3, 3),
            member(100201, 3, 3),
            member(100301, 3, 4),
        ];

        let pools = encodePools(1, [scout(30001, &first, &[]), scout(30002, &second, &[])]);

        assert_eq!(
            pools.character[1].changes,
            vec![PlannerPoolChange::Members {
                rarity: 3,
                members: vec![100301, 100101, 100201],
            }]
        );
    }

    #[test]
    fn featuredCardsStayOutOfTheEvenSplit() {
        let first = [member(100101, 3, 5), member(100201, 3, 5)];
        // The rerun pickup sits first in the table with odds of its own.
        let rerun = [
            member(100101, 3, 7),
            member(100201, 3, 2),
            member(100301, 3, 1),
        ];

        let pools = encodePools(
            1,
            [scout(30001, &first, &[]), scout(30002, &rerun, &[100101])],
        );

        assert_eq!(
            pools.character[1].changes,
            vec![PlannerPoolChange::Delta {
                rarity: 3,
                added: vec![100301],
                removed: Vec::new(),
            }]
        );
    }

    #[test]
    fn rarityThatEmptiesIsListedEmpty() {
        let first = [member(100101, 3, 30000), member(100401, 2, 970000)];
        let second = [member(100101, 3, 1000000)];

        let pools = encodePools(1, [scout(30001, &first, &[]), scout(30002, &second, &[])]);

        assert_eq!(
            pools.character[1].changes,
            vec![PlannerPoolChange::Members {
                rarity: 2,
                members: Vec::new(),
            }]
        );
    }

    #[test]
    fn poolsSerializeWithoutEmptyFields() {
        let first = [member(100101, 3, 15000), member(100201, 3, 15000)];
        let second = [
            member(100101, 3, 10000),
            member(100201, 3, 10000),
            member(100301, 3, 10000),
        ];
        let third = second.clone();

        let pools = encodePools(
            42,
            [
                scout(30001, &first, &[]),
                scout(30002, &second, &[]),
                scout(30003, &third, &[]),
            ],
        );

        assert_eq!(
            serde_json::to_value(&pools).unwrap(),
            json!({
                "version": 42,
                "character": [
                    { "gacha_id": 30001, "changes": [{ "rarity": 3, "members": [100101, 100201] }] },
                    { "gacha_id": 30002, "changes": [{ "rarity": 3, "added": [100301] }] },
                    { "gacha_id": 30003 }
                ],
                "support": []
            })
        );
    }
}
