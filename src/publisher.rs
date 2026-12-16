mod submit;

use std::{
    mem,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer;
use solana_transaction::{Message, Transaction};
use tokio::time::{self, MissedTickBehavior};
use tracing::{info, warn};

use crate::{
    feed::{Feed, FeedKind, Observation, StorkSignedPrice},
    instructions::{self, FEED_DISCRIMINATOR, ID},
    Result,
};

use self::submit::Outcome;

const NO_ACTIVE_FEEDS: &str = "no configured price feeds are available on the target";
const MAX_TX_BYTES: u64 = 1_232;
const MAX_FUTURE_DRIFT_SECS: u64 = 60;
const REPROBE_INTERVAL: Duration = Duration::from_secs(30);
const MAX_BATCHES_PER_TICK: usize = 16;

/// One pending verified observation and one timestamp watermark per configured feed.
pub struct Latest(Mutex<Inbox>);

struct Inbox {
    slots: Vec<Slot>,
    coalesced: usize,
    last_received: Option<Instant>,
}

#[derive(Clone)]
enum Slot {
    Empty,
    Pending(Observation),
    // Keep the watermark after taking a sample, even if the send fails.
    Taken(u64),
}

impl Latest {
    pub fn new(count: usize) -> Self {
        Self(Mutex::new(Inbox {
            slots: vec![Slot::Empty; count],
            coalesced: 0,
            last_received: None,
        }))
    }

    pub fn record(&self, observations: &[(usize, Observation)]) {
        if observations.is_empty() {
            return;
        }
        let max_ts_ns = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|now| now.as_secs().checked_add(MAX_FUTURE_DRIFT_SECS))
            .and_then(|secs| secs.checked_mul(1_000_000_000));
        let mut inbox = self.0.lock().unwrap();
        let mut accepted = false;
        for (index, obs) in observations {
            let ts = obs.timestamp_ns();
            // Reject far-future timestamps before advancing the watermark so one bogus frame
            // cannot suppress subsequent legitimate updates.
            if max_ts_ns.is_some_and(|max_ts| ts > max_ts) {
                warn!(
                    feed_index = index,
                    timestamp_ns = ts,
                    "Ignoring observation with timestamp beyond future drift guard"
                );
                continue;
            }
            accepted = true;
            match &inbox.slots[*index] {
                Slot::Empty => {}
                Slot::Taken(timestamp) if ts > *timestamp => {}
                Slot::Pending(old) if ts > old.timestamp_ns() => inbox.coalesced += 1,
                _ => continue,
            }
            inbox.slots[*index] = Slot::Pending(obs.clone());
        }
        if accepted {
            inbox.last_received = Some(Instant::now());
        }
    }

    fn take_stats(&self) -> (usize, Option<u64>) {
        let mut inbox = self.0.lock().unwrap();
        let coalesced = mem::take(&mut inbox.coalesced);
        let last_age_ms = inbox
            .last_received
            .map(|at| at.elapsed().as_millis() as u64);
        (coalesced, last_age_ms)
    }
}

/// Owns the target's enabled feed set, reusable batch, and round-robin cursor.
struct Batches<'a> {
    feeds: &'a [Feed],
    order: Vec<usize>,
    enabled: Vec<bool>,
    selected: Vec<(usize, Observation)>,
    cursor: usize,
    limit: usize,
}

impl<'a> Batches<'a> {
    async fn load(rpc: &RpcClient, feeds: &'a [Feed], limit: usize) -> Result<Self> {
        let mut order: Vec<_> = (0..feeds.len()).collect();
        order.sort_unstable_by_key(|&index| feeds[index].address);
        let mut enabled = vec![true; feeds.len()];
        check_accounts(rpc, feeds, &order, &mut enabled, false).await?;
        if !enabled.contains(&true) {
            return Err(NO_ACTIVE_FEEDS.into());
        }
        Ok(Self {
            feeds,
            order,
            enabled,
            selected: Vec::with_capacity(limit.min(feeds.len())),
            cursor: 0,
            limit,
        })
    }

    fn disabled_count(&self) -> usize {
        self.enabled.iter().filter(|&&on| !on).count()
    }

    fn has_pending(&self, latest: &Latest) -> bool {
        latest
            .0
            .lock()
            .unwrap()
            .slots
            .iter()
            .zip(&self.enabled)
            .any(|(slot, &enabled)| enabled && matches!(slot, Slot::Pending(_)))
    }

    /// Selects pending enabled feeds from a single provider up to `self.limit` and Solana's
    /// 1,232-byte wire limit, grouping Pyth feeds that share one signed `SolanaMessage`. Keeping
    /// Pyth and Stork in separate transactions prevents one failing provider from rolling back the
    /// other. Returns the signed transaction ready to submit.
    fn take_transaction(
        &mut self,
        payer: &Keypair,
        budget: &Instruction,
        hash: Hash,
        latest: &Latest,
    ) -> Option<Transaction> {
        self.selected.clear();
        let payer_key = payer.pubkey();
        let mut inbox = latest.0.lock().unwrap();
        let mut visited = vec![false; self.feeds.len()];
        let mut batch_is_pyth: Option<bool> = None;
        let mut resume_cursor: Option<usize> = None;

        for _ in 0..self.order.len() {
            if self.selected.len() >= self.limit {
                break;
            }
            let pos = self.cursor;
            let index = self.order[pos];
            self.cursor = (pos + 1) % self.order.len();
            if visited[index] || !self.enabled[index] {
                continue;
            }
            let Slot::Pending(obs) = &inbox.slots[index] else {
                continue;
            };
            let obs_is_pyth = matches!(obs, Observation::Pyth { .. });
            if batch_is_pyth.is_some_and(|want| want != obs_is_pyth) {
                resume_cursor.get_or_insert(pos);
                continue;
            }
            batch_is_pyth = Some(obs_is_pyth);

            // Collect the atomic unit: either all pending feeds sharing one Pyth SolanaMessage,
            // or a single Stork update.
            let mut group = Vec::new();
            match obs {
                Observation::Pyth { message, .. } => {
                    let target_msg = Arc::clone(message);
                    let remaining = self.limit - self.selected.len();
                    for &candidate in &self.order {
                        if group.len() >= remaining {
                            break;
                        }
                        if visited[candidate] || !self.enabled[candidate] {
                            continue;
                        }
                        if let Slot::Pending(
                            pyth_obs @ Observation::Pyth {
                                message: cand_msg, ..
                            },
                        ) = &inbox.slots[candidate]
                        {
                            if Arc::ptr_eq(cand_msg, &target_msg) {
                                group.push((candidate, pyth_obs.clone()));
                            }
                        }
                    }
                }
                Observation::Stork(_) => {
                    group.push((index, obs.clone()));
                }
            }

            for &(idx, _) in &group {
                visited[idx] = true;
            }

            let prev_len = self.selected.len();
            self.selected.extend_from_slice(&group);
            if fits_in_tx(payer_key, budget, self.feeds, &self.selected, hash) {
                continue;
            }

            self.selected.truncate(prev_len);
            if !self.selected.is_empty() {
                // Resume from the first excluded feed on the next flush so tail feeds cannot starve.
                resume_cursor.get_or_insert(pos);
                break;
            }

            // Defensive fallback if a single Pyth message had more feeds than fit in 1,232 bytes:
            // include as many feeds from that message as fit, or drop if even 1 exceeds the limit.
            while !group.is_empty() {
                group.pop();
                if group.is_empty() {
                    break;
                }
                self.selected.extend_from_slice(&group);
                if fits_in_tx(payer_key, budget, self.feeds, &self.selected, hash) {
                    break;
                }
                self.selected.clear();
            }
            if self.selected.is_empty() {
                warn!(
                    feed = %self.feeds[index].symbol,
                    "Dropping oversized oracle observation that exceeds 1,232-byte transaction limit"
                );
                inbox.slots[index] = Slot::Taken(obs.timestamp_ns());
            } else {
                resume_cursor.get_or_insert(pos);
                break;
            }
        }
        if let Some(pos) = resume_cursor {
            self.cursor = pos;
        }

        for &(index, ref obs) in &self.selected {
            inbox.slots[index] = Slot::Taken(obs.timestamp_ns());
        }
        drop(inbox);

        if self.selected.is_empty() {
            return None;
        }
        self.selected
            .sort_unstable_by_key(|&(index, _)| self.feeds[index].address);
        let ixs = build_batch_instructions(payer_key, budget, self.feeds, &self.selected);
        Some(Transaction::new_signed_with_payer(
            &ixs,
            Some(&payer_key),
            &[payer],
            hash,
        ))
    }

    fn restore_enabled(&self, latest: &Latest) {
        let mut inbox = latest.0.lock().unwrap();
        for (index, obs) in &self.selected {
            if !self.enabled[*index] {
                continue;
            }
            let slot = &mut inbox.slots[*index];
            // Taking the batch left this watermark. A newer observation may
            // already have replaced it while the RPC was in flight.
            let Slot::Taken(timestamp) = *slot else {
                continue;
            };
            if timestamp == obs.timestamp_ns() {
                *slot = Slot::Pending(obs.clone());
            }
        }
    }

    async fn recover_rejected(&mut self, rpc: &RpcClient, latest: &Latest) {
        let indices: Vec<_> = self.selected.iter().map(|&(index, _)| index).collect();
        let retry = match check_accounts(rpc, self.feeds, &indices, &mut self.enabled, false).await
        {
            // Do not replay a known-bad batch unchanged.
            Ok(()) => indices.iter().any(|&index| !self.enabled[index]),
            Err(error) => {
                warn!(%error, "Could not recheck rejected batch accounts");
                true
            }
        };
        if !self.enabled.contains(&true) {
            warn!("All configured price feeds are temporarily unavailable on target; waiting for reprobe");
            return;
        }
        if retry {
            self.restore_enabled(latest);
        }
    }

    async fn reprobe_disabled(&mut self, rpc: &RpcClient) {
        let disabled: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|&index| !self.enabled[index])
            .collect();
        if disabled.is_empty() {
            return;
        }
        if let Err(error) =
            check_accounts(rpc, self.feeds, &disabled, &mut self.enabled, true).await
        {
            warn!(%error, disabled = disabled.len(), "Could not reprobe disabled feeds");
        }
    }
}

fn build_batch_instructions(
    payer: Pubkey,
    budget: &Instruction,
    feeds: &[Feed],
    selected: &[(usize, Observation)],
) -> Vec<Instruction> {
    let mut pyth_msgs: Vec<&Arc<Vec<u8>>> = Vec::new();
    let mut pyth_targets: Vec<(&Feed, u32)> = Vec::new();
    let mut stork_updates: Vec<(&Feed, &StorkSignedPrice)> = Vec::new();

    for (index, obs) in selected {
        let feed = &feeds[*index];
        match (feed.kind, obs) {
            (FeedKind::Pyth(feed_id), Observation::Pyth { message, .. }) => {
                if !pyth_msgs
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, message))
                {
                    pyth_msgs.push(message);
                }
                pyth_targets.push((feed, feed_id));
            }
            (FeedKind::Stork, Observation::Stork(update)) => {
                stork_updates.push((feed, update));
            }
            _ => unreachable!("feed kind and observation variant always match"),
        }
    }

    let mut ixs = Vec::with_capacity(4);
    ixs.push(budget.clone());
    if !pyth_targets.is_empty() {
        let msg_slices: Vec<&[u8]> = pyth_msgs.iter().map(|msg| msg.as_slice()).collect();
        let ed_ix_index = ixs.len() as u16;
        let update_ix_index = ed_ix_index + 1;
        let [ed, update] = instructions::build_pyth_instructions(
            payer,
            &msg_slices,
            &pyth_targets,
            ed_ix_index,
            update_ix_index,
        );
        ixs.push(ed);
        ixs.push(update);
    }
    if !stork_updates.is_empty() {
        ixs.push(instructions::update_stork_feeds(
            payer,
            stork_updates.into_iter(),
        ));
    }
    ixs
}

fn fits_in_tx(
    payer: Pubkey,
    budget: &Instruction,
    feeds: &[Feed],
    selected: &[(usize, Observation)],
    hash: Hash,
) -> bool {
    let ixs = build_batch_instructions(payer, budget, feeds, selected);
    let tx = Transaction::new_unsigned(Message::new_with_blockhash(&ixs, Some(&payer), &hash));
    wincode::serialized_size(&tx).is_ok_and(|size| size <= MAX_TX_BYTES)
}

struct Stats {
    since: Instant,
    submitted: usize,
    succeeded: usize,
    failed: usize,
    feeds: usize,
    max_source_age_ms: u64,
}

impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            submitted: 0,
            succeeded: 0,
            failed: 0,
            feeds: 0,
            max_source_age_ms: 0,
        }
    }

    fn report(&mut self, latest: &Latest, disabled: usize) {
        if self.since.elapsed() < Duration::from_secs(10) {
            return;
        }
        let (coalesced, last_feed_age_ms) = latest.take_stats();
        info!(
            submitted = self.submitted,
            succeeded = self.succeeded,
            failed = self.failed,
            feeds = self.feeds,
            coalesced,
            disabled,
            max_source_age_ms = self.max_source_age_ms,
            last_feed_age_ms,
            "Oracle publishing window"
        );
        *self = Self::new();
    }

    fn record_success(&mut self, batch: &[(usize, Observation)]) {
        self.succeeded += 1;
        self.feeds += batch.len();
        if let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
            for (_, obs) in batch {
                let age = now.saturating_sub(Duration::from_nanos(obs.timestamp_ns()));
                self.max_source_age_ms = self.max_source_age_ms.max(age.as_millis() as u64);
            }
        }
    }
}

pub struct PublishConfig {
    pub period: Duration,
    pub batch_size: usize,
    pub compute_units: u32,
}

pub async fn publish(
    rpc: &RpcClient,
    payer: &Keypair,
    feeds: &[Feed],
    latest: &Latest,
    config: PublishConfig,
) -> Result<()> {
    let mut batches = Batches::load(rpc, feeds, config.batch_size).await?;
    let mut ticks = time::interval(config.period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut blockhash: Option<(Instant, Hash)> = None;
    let mut last_reprobe = Instant::now();
    let mut stats = Stats::new();
    let budget = ComputeBudgetInstruction::set_compute_unit_limit(config.compute_units);
    // The budget interface still emits Solana 3 instructions; this builder has no accounts.
    let budget = Instruction {
        program_id: budget.program_id,
        accounts: Vec::new(),
        data: budget.data,
    };

    loop {
        ticks.tick().await;
        stats.report(latest, batches.disabled_count());

        if batches.disabled_count() > 0 && last_reprobe.elapsed() >= REPROBE_INTERVAL {
            batches.reprobe_disabled(rpc).await;
            last_reprobe = Instant::now();
        }

        for _ in 0..MAX_BATCHES_PER_TICK {
            if !batches.has_pending(latest) {
                break;
            }
            let fresh_blockhash = blockhash.filter(|(at, _)| at.elapsed() < Duration::from_secs(5));
            let hash = if let Some((_, hash)) = fresh_blockhash {
                hash
            } else {
                let hash = match rpc.get_latest_blockhash().await {
                    Ok(hash) => hash,
                    Err(error) => {
                        warn!(%error, "Could not refresh blockhash");
                        time::sleep(Duration::from_secs(1)).await;
                        break;
                    }
                };
                blockhash = Some((Instant::now(), hash));
                hash
            };

            let Some(transaction) = batches.take_transaction(payer, &budget, hash, latest) else {
                break;
            };
            stats.submitted += 1;
            match submit::send(rpc, &transaction, batches.selected.len()).await {
                Outcome::Succeeded => {
                    stats.record_success(&batches.selected);
                }
                Outcome::Rejected => {
                    batches.recover_rejected(rpc, latest).await;
                    stats.failed += 1;
                    blockhash = None;
                    time::sleep(Duration::from_secs(1)).await;
                    break;
                }
                Outcome::InvalidBlockhash => {
                    batches.restore_enabled(latest);
                    stats.failed += 1;
                    blockhash = None;
                    time::sleep(Duration::from_secs(1)).await;
                    break;
                }
            }
        }
    }
}

async fn check_accounts(
    rpc: &RpcClient,
    feeds: &[Feed],
    indices: &[usize],
    enabled: &mut [bool],
    reprobing: bool,
) -> Result<()> {
    for chunk in indices.chunks(100) {
        let keys: Vec<_> = chunk.iter().map(|&index| feeds[index].address).collect();
        let accounts = rpc.get_multiple_accounts(&keys).await?;
        if accounts.len() != chunk.len() {
            return Err("incomplete feed account response".into());
        }
        for (&index, account) in chunk.iter().zip(accounts) {
            let was_enabled = enabled[index];
            let is_ready = account.is_some_and(|account| {
                account.owner == ID
                    && !account.executable
                    && account.data.starts_with(&FEED_DISCRIMINATOR)
            });
            enabled[index] = is_ready;
            let feed = &feeds[index];
            if !is_ready && !reprobing {
                warn!(
                    feed = %feed.symbol,
                    address = %feed.address,
                    "Feed unavailable on target; skipping until next reprobe"
                );
            } else if is_ready && !was_enabled {
                info!(
                    feed = %feed.symbol,
                    address = %feed.address,
                    "Feed re-enabled on target"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_pyth_message(feed_count: usize) -> Arc<Vec<u8>> {
        let payload_len = 14 + 14 * feed_count;
        let mut msg = vec![0u8; 102 + payload_len];
        msg[0..4].copy_from_slice(&2_182_742_457u32.to_le_bytes());
        msg[100..102].copy_from_slice(&(payload_len as u16).to_le_bytes());
        Arc::new(msg)
    }

    fn dummy_stork(ts: u64) -> Observation {
        Observation::Stork(StorkSignedPrice {
            timestamp_ns: ts,
            quantized_value: 100_000_000_000_000_000_000,
            publisher_merkle_root: [1u8; 32],
            value_compute_alg_hash: [2u8; 32],
            r: [3u8; 32],
            s: [4u8; 32],
            v: 27,
        })
    }

    #[test]
    fn fits_12_pyth_feeds_in_one_legacy_tx_and_splits_stork_under_1232_bytes() {
        let payer = Keypair::new();
        let budget = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
        let budget = Instruction {
            program_id: budget.program_id,
            accounts: Vec::new(),
            data: budget.data,
        };

        // 12 Pyth feeds in one signed message must fit inside 1,232 bytes.
        let pyth_feeds: Vec<Feed> = (1..=12u32)
            .map(|id| Feed::new(FeedKind::Pyth(id), id.to_string()).unwrap())
            .collect();
        let latest = Latest::new(pyth_feeds.len());
        let shared = dummy_pyth_message(12);
        let obs: Vec<_> = (0..12)
            .map(|idx| {
                (
                    idx,
                    Observation::Pyth {
                        timestamp_ns: 1_700_000_000_000_000_000,
                        message: Arc::clone(&shared),
                    },
                )
            })
            .collect();
        latest.record(&obs);

        let mut order: Vec<_> = (0..pyth_feeds.len()).collect();
        order.sort_unstable_by_key(|&i| pyth_feeds[i].address);
        let mut batches = Batches {
            feeds: &pyth_feeds,
            order,
            enabled: vec![true; 12],
            selected: Vec::new(),
            cursor: 0,
            limit: 12,
        };
        let tx = batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &latest)
            .expect("12-feed Pyth tx must build");
        assert_eq!(batches.selected.len(), 12);
        assert!(wincode::serialized_size(&tx).unwrap() <= MAX_TX_BYTES);
        assert!(!batches.has_pending(&latest));

        // 6 Stork feeds must split cleanly across two <=1,232-byte txs.
        let stork_names = ["BTCUSD", "ETHUSD", "SOLUSD", "SUIUSD", "AVAXUSD", "DOGEUSD"];
        let stork_feeds: Vec<Feed> = stork_names
            .iter()
            .map(|name| Feed::new(FeedKind::Stork, (*name).into()).unwrap())
            .collect();
        let stork_latest = Latest::new(stork_feeds.len());
        let stork_obs: Vec<_> = (0..stork_feeds.len())
            .map(|i| (i, dummy_stork(1_700_000_000_000_000_000)))
            .collect();
        stork_latest.record(&stork_obs);

        let mut s_order: Vec<_> = (0..stork_feeds.len()).collect();
        s_order.sort_unstable_by_key(|&i| stork_feeds[i].address);
        let mut stork_batches = Batches {
            feeds: &stork_feeds,
            order: s_order,
            enabled: vec![true; stork_feeds.len()],
            selected: Vec::new(),
            cursor: 0,
            limit: 12,
        };
        let tx1 = stork_batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &stork_latest)
            .expect("first Stork batch");
        assert!(wincode::serialized_size(&tx1).unwrap() <= MAX_TX_BYTES);
        let count1 = stork_batches.selected.len();
        assert!((1..stork_feeds.len()).contains(&count1));
        assert!(stork_batches.has_pending(&stork_latest));

        let tx2 = stork_batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &stork_latest)
            .expect("second Stork batch");
        assert!(wincode::serialized_size(&tx2).unwrap() <= MAX_TX_BYTES);
        assert_eq!(count1 + stork_batches.selected.len(), stork_feeds.len());
        assert!(!stork_batches.has_pending(&stork_latest));
    }

    #[test]
    fn coalesces_newer_observations_and_restores_only_unchanged_watermarks() {
        let latest = Latest::new(1);
        latest.record(&[(0, dummy_stork(100))]);
        latest.record(&[(0, dummy_stork(90))]); // stale ignored
        latest.record(&[(0, dummy_stork(200))]); // coalesced
        assert_eq!(latest.take_stats().0, 1);

        let feed = vec![Feed::new(FeedKind::Stork, "SOLUSD".into()).unwrap()];
        let mut batches = Batches {
            feeds: &feed,
            order: vec![0],
            enabled: vec![true],
            selected: Vec::new(),
            cursor: 0,
            limit: 12,
        };
        let payer = Keypair::new();
        let budget = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
        let budget = Instruction {
            program_id: budget.program_id,
            accounts: Vec::new(),
            data: budget.data,
        };
        assert!(batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &latest)
            .is_some());
        assert!(!batches.has_pending(&latest));

        // Restore puts ts=200 back when nothing newer arrived.
        batches.restore_enabled(&latest);
        assert!(batches.has_pending(&latest));

        // If a newer observation arrives while in flight, restore must not clobber it.
        assert!(batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &latest)
            .is_some());
        latest.record(&[(0, dummy_stork(300))]);
        batches.restore_enabled(&latest);
        match &latest.0.lock().unwrap().slots[0] {
            Slot::Pending(obs) => assert_eq!(obs.timestamp_ns(), 300),
            _ => panic!("expected newer ts=300 to remain pending"),
        };
    }

    #[test]
    fn resumes_from_excluded_feed_without_starving_and_isolates_providers() {
        let payer = Keypair::new();
        let budget = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
        let budget = Instruction {
            program_id: budget.program_id,
            accounts: Vec::new(),
            data: budget.data,
        };

        // 5 Stork feeds where 4 fit in 1,232B: refreshing all 5 every round must still serve all 5.
        let names = ["BTCUSD", "ETHUSD", "SOLUSD", "SUIUSD", "AVAXUSD"];
        let feeds: Vec<Feed> = names
            .iter()
            .map(|n| Feed::new(FeedKind::Stork, (*n).into()).unwrap())
            .collect();
        let mut order: Vec<_> = (0..feeds.len()).collect();
        order.sort_unstable_by_key(|&i| feeds[i].address);
        let latest = Latest::new(feeds.len());
        let mut batches = Batches {
            feeds: &feeds,
            order,
            enabled: vec![true; feeds.len()],
            selected: Vec::new(),
            cursor: 0,
            limit: 12,
        };

        let mut seen = vec![false; feeds.len()];
        for round in 1..=2u64 {
            let obs: Vec<_> = (0..feeds.len())
                .map(|i| {
                    (
                        i,
                        dummy_stork(1_700_000_000_000_000_000 + round * 1_000_000),
                    )
                })
                .collect();
            latest.record(&obs);
            batches
                .take_transaction(&payer, &budget, Hash::new_unique(), &latest)
                .expect("stork tx");
            for &(idx, _) in &batches.selected {
                seen[idx] = true;
            }
        }
        assert!(
            seen.iter().all(|&s| s),
            "all 5 feeds must be published without starvation"
        );

        // Reject far-future timestamps before poisoning watermarks.
        let now_ns = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let future_latest = Latest::new(1);
        future_latest.record(&[(0, dummy_stork(now_ns + 120_000_000_000))]);
        assert!(matches!(
            future_latest.0.lock().unwrap().slots[0],
            Slot::Empty
        ));
        future_latest.record(&[(0, dummy_stork(now_ns))]);
        assert!(matches!(
            future_latest.0.lock().unwrap().slots[0],
            Slot::Pending(_)
        ));

        // Pyth and Stork flush in separate isolated transactions.
        let mixed = vec![
            Feed::new(FeedKind::Pyth(6), "6".into()).unwrap(),
            Feed::new(FeedKind::Stork, "SOLUSD".into()).unwrap(),
        ];
        let mut mixed_order: Vec<_> = (0..mixed.len()).collect();
        mixed_order.sort_unstable_by_key(|&i| mixed[i].address);
        let mixed_latest = Latest::new(2);
        mixed_latest.record(&[
            (
                0,
                Observation::Pyth {
                    timestamp_ns: now_ns,
                    message: dummy_pyth_message(1),
                },
            ),
            (1, dummy_stork(now_ns)),
        ]);
        let mut mixed_batches = Batches {
            feeds: &mixed,
            order: mixed_order,
            enabled: vec![true, true],
            selected: Vec::new(),
            cursor: 0,
            limit: 12,
        };
        assert!(mixed_batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &mixed_latest)
            .is_some());
        assert_eq!(mixed_batches.selected.len(), 1);
        assert!(mixed_batches.has_pending(&mixed_latest));
        assert!(mixed_batches
            .take_transaction(&payer, &budget, Hash::new_unique(), &mixed_latest)
            .is_some());
        assert_eq!(mixed_batches.selected.len(), 1);
        assert!(!mixed_batches.has_pending(&mixed_latest));
    }
}
