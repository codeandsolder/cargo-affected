//! Duration-aware partitioning of the admitted Nextest inventory.
//!
//! Historical durations affect placement only. Every admitted identity is
//! assigned exactly once, including tests absent from the history.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::BufReader,
    path::Path,
    str::FromStr,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use crate::db::TestId;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Partition {
    index: usize,
    count: usize,
}

impl FromStr for Partition {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let (index, count) = value.split_once('/').context("expected M/N")?;
        let (index, count): (usize, usize) = (index.parse()?, count.parse()?);
        ensure!(
            (2..=256).contains(&count) && (1..=count).contains(&index),
            "weighted partition requires 1 <= M <= N, 2 <= N <= 256"
        );
        Ok(Self {
            index: index - 1,
            count,
        })
    }
}

#[derive(Deserialize)]
struct Timing {
    #[serde(flatten)]
    id: TestId,
    seconds: f64,
}

type Weights = BTreeMap<TestId, u64>;

fn weights(path: Option<&Path>) -> Result<Weights> {
    let Some(path) = path else {
        return Ok(BTreeMap::new());
    };
    let records: Vec<Timing> = serde_json::from_reader(BufReader::new(File::open(path)?))
        .with_context(|| format!("reading test timings {}", path.display()))?;
    let mut result = BTreeMap::new();
    for record in records {
        let duration =
            Duration::try_from_secs_f64(record.seconds).context("invalid test duration")?;
        let millis = u64::try_from(duration.as_millis())?.max(1);
        ensure!(
            result.insert(record.id, millis).is_none(),
            "duplicate test timing"
        );
    }
    Ok(result)
}

fn median(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let middle = values.len() / 2;
    Some(*values.select_nth_unstable(middle).1)
}

#[derive(Default)]
struct Shard {
    total: u128,
    tests: BTreeSet<TestId>,
}

fn plan(inventory: &BTreeSet<TestId>, history: &Weights, count: usize) -> Vec<Shard> {
    let mut observed = Vec::new();
    let mut by_binary = BTreeMap::<&str, Vec<u64>>::new();
    for id in inventory {
        if let Some(&weight) = history.get(id) {
            observed.push(weight);
            by_binary.entry(&id.binary_id).or_default().push(weight);
        }
    }
    // Estimate unseen tests by their own binary, then the suite median.
    // With no history at all, this reduces to balanced count allocation.
    let default = median(&mut observed).unwrap_or(1);
    let per_binary: BTreeMap<_, _> = by_binary
        .into_iter()
        .filter_map(|(id, mut times)| median(&mut times).map(|time| (id, time)))
        .collect();
    let mut jobs: Vec<_> = inventory
        .iter()
        .map(|id| {
            let time = history
                .get(id)
                .copied()
                .or_else(|| per_binary.get(id.binary_id.as_str()).copied())
                .unwrap_or(default);
            (time, id)
        })
        .collect();
    jobs.sort_unstable_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.cmp(y)));
    let mut shards: Vec<Shard> = (0..count).map(|_| Shard::default()).collect();
    for (time, id) in jobs {
        // At most 256 runners; scanning the small vector is simpler than
        // maintaining a second mutable priority index.
        let shard = shards
            .iter_mut()
            .min_by_key(|shard| (shard.total, shard.tests.len()))
            .expect("validated nonzero partition count");
        shard.total += u128::from(time);
        shard.tests.insert(id.clone());
    }
    shards
}

pub(super) fn select(
    listing: &super::Listing,
    partition: Partition,
    timings: Option<&Path>,
) -> Result<BTreeSet<TestId>> {
    let inventory = super::shards::inventory(listing);
    let mut shards = plan(&inventory, &weights(timings)?, partition.count);
    let estimates: Vec<_> = shards.iter().map(|shard| shard.total / 1000).collect();
    let selected = std::mem::take(&mut shards[partition.index].tests);
    eprintln!(
        "weighted partition {}/{}: {} tests; estimated summed seconds {:?}",
        partition.index + 1,
        partition.count,
        selected.len(),
        estimates,
    );
    Ok(selected)
}

/// Use explicit filtersets rather than modifying the caller's Nextest
/// default-filter, profile, groups or overrides. Repeated -E flags are unions,
/// so replace the original filtersets *after* obtaining the exact admitted
/// inventory. Very large suites use disjoint bounded batches with the same
/// extracted archive and coverage maps, never another compilation.
pub(super) fn filters(tests: &BTreeSet<TestId>) -> Vec<String> {
    // Windows CreateProcess has a much smaller command-line budget. The
    // conservative per-batch bound also leaves room for the original flags.
    let limit = if cfg!(windows) { 8 * 1024 } else { 64 * 1024 };
    filters_with_limit(tests, limit)
}

fn filters_with_limit(tests: &BTreeSet<TestId>, limit: usize) -> Vec<String> {
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut size = 0;
    for id in tests {
        let single = super::nextest_filter_expr(std::slice::from_ref(id));
        let cost = single.len() + 3;
        if !batch.is_empty() && size + cost > limit {
            batches.push(super::nextest_filter_expr(&batch));
            batch.clear();
            size = 0;
        }
        batch.push(id.clone());
        size += cost;
    }
    if !batch.is_empty() || batches.is_empty() {
        batches.push(super::nextest_filter_expr(&batch));
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balances_heavy_tests_and_keeps_every_identity() {
        let heavy = [
            TestId::new("one", "same"),
            TestId::new("two", "same"),
            TestId::new("three", "heavy"),
        ];
        let mut inventory: BTreeSet<_> = heavy.iter().cloned().collect();
        inventory.extend((0..120).map(|i| TestId::new("unit", format!("test_{i}"))));
        let mut history: Weights = heavy.iter().cloned().zip([900, 850, 800]).collect();
        history.extend(
            inventory
                .iter()
                .filter(|id| id.binary_id == "unit")
                .take(100)
                .cloned()
                .map(|id| (id, 10)),
        );
        history.insert(TestId::new("removed", "test"), u64::MAX);
        let shards = plan(&inventory, &history, 3);
        assert!(shards.iter().all(|shard| shard.total.abs_diff(1250) <= 10));
        let mut remaining = inventory.clone();
        for shard in shards {
            assert_eq!(
                heavy.iter().filter(|id| shard.tests.contains(*id)).count(),
                1
            );
            for id in shard.tests {
                assert!(remaining.remove(&id));
            }
        }
        assert!(remaining.is_empty());
    }

    #[test]
    fn no_history_balances_counts_and_allows_empty_shards() {
        let inventory = [TestId::new("a", "one"), TestId::new("b", "two")].into();
        let shards = plan(&inventory, &Weights::new(), 4);
        assert_eq!(
            shards
                .iter()
                .map(|shard| shard.tests.len())
                .collect::<Vec<_>>(),
            [1, 1, 0, 0]
        );
        assert!("0/3".parse::<Partition>().is_err());
        assert!("4/3".parse::<Partition>().is_err());
        assert!("1/257".parse::<Partition>().is_err());
    }

    #[test]
    fn filters_escape_exact_names_and_batch_without_duplicates() {
        let ids = [
            TestId::new("x", "a,b)"),
            TestId::new("x", "b\\c"),
            TestId::new("y", " a "),
        ]
        .into();
        let batches = filters_with_limit(&ids, 40);
        assert_eq!(batches.len(), 3);
        assert!(batches[0].contains(r"test(=a\,b\))"));
        assert!(batches[1].contains(r"test(=b\\c)"));
        assert!(batches[2].contains(r"test(=\u{20}a\u{20})"));
        assert_eq!(filters(&BTreeSet::new()), ["none()"]);
    }
}
