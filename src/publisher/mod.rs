mod inbox;
mod submit;

use std::{
    mem,
    ops::Range,
    result,
    sync::Arc,
    time::{Duration, Instant},
};

use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer;
use solana_transaction::Transaction;
use tokio::{
    sync::Mutex,
    time::{self, MissedTickBehavior},
};
use tracing::{debug, info, warn};

use crate::{
    feed::{Feed, Observation, Provider},
    instructions,
    wire::{FEED_DISCRIMINATOR, ORACLE_ID},
    Result,
};

pub use inbox::Latest;
use inbox::Resolution;
use submit::{ObservationError, Outcome};

const REPROBE_INTERVAL: Duration = Duration::from_secs(30);
const REPORT_INTERVAL: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const BLOCKHASH_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_TRANSACTION_BYTES: u64 = u16::MAX as u64;
const PYTH_BATCHES_PER_TICK: usize = 2;
// Engine charges 25,000 CU per recovery; leave room for hashes and account writes.
const STORK_BUDGET_PER_FEED: u32 = 37_500;

struct LaneFeed<'a> {
    index: usize,
    feed: &'a Feed,
    ready: bool,
}

struct SelectedFeed {
    position: usize,
    observation: Observation,
}

struct Lane<'a> {
    provider: Provider,
    feeds: Vec<LaneFeed<'a>>,
    cursor: usize,
    limit: usize,
    // Split retries reference the original, PDA-ordered selection. Keep its
    // observations intact until the splits are resolved.
    selected: Vec<SelectedFeed>,
    splits: Vec<Range<usize>>,
}

impl<'a> Lane<'a> {
    fn new(feeds: &'a [Feed], provider: Provider, limit: usize) -> Self {
        let mut feeds: Vec<_> = feeds
            .iter()
            .enumerate()
            .filter(|(_, feed)| feed.kind.provider() == provider)
            .map(|(index, feed)| LaneFeed {
                index,
                feed,
                ready: false,
            })
            .collect();
        feeds.sort_unstable_by_key(|entry| entry.feed.address);
        Self {
            provider,
            feeds,
            cursor: 0,
            limit,
            selected: Vec::new(),
            splits: Vec::new(),
        }
    }

    fn next_batch(&mut self, latest: &Latest) -> Option<Range<usize>> {
        if let Some(rows) = self.splits.pop() {
            return Some(rows);
        }

        self.selected.clear();
        let inbox = latest.lock();
        let len = self.feeds.len();
        let mut envelope = None;
        let mut deferred = None;
        let start = self.cursor;
        for step in 0..len {
            let position = (start + step) % len;
            let entry = &self.feeds[position];
            if !entry.ready {
                continue;
            }
            let Some(observation) = inbox.pending(entry.index) else {
                continue;
            };
            // A Pyth transaction verifies one envelope. Start the next
            // selection at the first feed that needs a different envelope.
            let needs_another_envelope = match observation {
                Observation::Pyth { message, .. } => {
                    !Arc::ptr_eq(envelope.get_or_insert(message), message)
                }
                Observation::Stork { .. } => false,
            };
            if needs_another_envelope {
                deferred.get_or_insert(position);
                continue;
            }
            self.selected.push(SelectedFeed {
                position,
                observation: observation.clone(),
            });
            self.cursor = (position + 1) % len;
            if self.selected.len() == self.limit {
                break;
            }
        }
        drop(inbox);
        if let Some(position) = deferred {
            self.cursor = position;
        }
        // The scan can wrap around, but account metas must follow PDA order.
        self.selected.sort_unstable_by_key(|entry| entry.position);
        (!self.selected.is_empty()).then_some(0..self.selected.len())
    }

    fn settle(
        &mut self,
        rows: Range<usize>,
        latest: &Latest,
        result: result::Result<(), ObservationError>,
    ) {
        if let Err(error) = result {
            // Stork verifies each row's signature; all Pyth rows share one proof.
            let per_feed =
                error == ObservationError::PriceOutOfRange || self.provider == Provider::Stork;
            if per_feed && rows.len() > 1 {
                let middle = rows.start + rows.len() / 2;
                self.splits.push(middle..rows.end);
                self.splits.push(rows.start..middle);
                return;
            }
            let first = &self.selected[rows.start];
            warn!(
                provider = ?self.provider,
                ?error,
                feeds = rows.len(),
                first_feed = %self.feeds[first.position].feed.symbol,
                first_timestamp_ns = first.observation.timestamp_ns(),
                "Ignoring rejected oracle observations"
            );
        }

        let resolution = match result {
            Ok(()) | Err(ObservationError::PriceOutOfRange) => Resolution::RetirePrice,
            Err(ObservationError::SignatureRejected) => Resolution::RejectProof,
        };
        let observations = self.selected[rows]
            .iter()
            .map(|entry| (self.feeds[entry.position].index, &entry.observation));
        latest.resolve(observations, resolution);
    }

    async fn probe(&mut self, rpc: &RpcClient, positions: Vec<usize>) {
        for chunk in positions.chunks(100) {
            let keys: Vec<_> = chunk
                .iter()
                .map(|&position| self.feeds[position].feed.address)
                .collect();
            let accounts = match rpc.get_multiple_accounts(&keys).await {
                Ok(accounts) if accounts.len() == keys.len() => accounts,
                Ok(accounts) => {
                    warn!(provider = ?self.provider, expected = keys.len(), received = accounts.len(), "Unexpected feed account response length");
                    continue;
                }
                Err(error) => {
                    warn!(provider = ?self.provider, feeds = keys.len(), %error, "Could not check oracle feed accounts");
                    continue;
                }
            };
            for (&position, account) in chunk.iter().zip(accounts) {
                let entry = &mut self.feeds[position];
                let ready = account.is_some_and(|account| {
                    account.owner == ORACLE_ID
                        && !account.executable
                        && account.data.starts_with(&FEED_DISCRIMINATOR)
                });
                if ready != entry.ready {
                    if ready {
                        info!(feed = %entry.feed.symbol, ready, "Oracle feed availability changed");
                    } else {
                        warn!(provider = ?self.provider, feed = %entry.feed.symbol, account = %entry.feed.address, "Oracle feed account became unavailable");
                    }
                    entry.ready = ready;
                }
            }
        }
    }
}

pub struct PublishConfig {
    pub period: Duration,
    pub batch_size: usize,
    pub compute_units: u32,
}

#[derive(Default)]
struct TransactionWindow {
    executed: usize,
    failed: usize,
}

enum AfterFlush {
    NextTick,
    Backoff,
}

struct Publisher<'a> {
    rpc: &'a RpcClient,
    payer: &'a Keypair,
    latest: &'a Latest,
    budget: Instruction,
    // One active send RPC per ER. An uncertain outcome is resolved outside the
    // gate so the other provider can still send.
    send_gate: Mutex<()>,
}

pub async fn publish(
    rpc: &RpcClient,
    payer: &Keypair,
    feeds: &[Feed],
    latest: &Latest,
    config: PublishConfig,
) -> Result<()> {
    let budget = ComputeBudgetInstruction::set_compute_unit_limit(config.compute_units);
    let publisher = Publisher {
        rpc,
        payer,
        latest,
        budget: Instruction {
            program_id: budget.program_id,
            accounts: Vec::new(),
            data: budget.data,
        },
        send_gate: Mutex::new(()),
    };
    let stork_limit = config
        .batch_size
        .min((config.compute_units / STORK_BUDGET_PER_FEED) as usize);
    let pyth = Lane::new(feeds, Provider::Pyth, config.batch_size);
    let stork = Lane::new(feeds, Provider::Stork, stork_limit);
    if !stork.feeds.is_empty() && stork_limit == 0 {
        return Err("ORACLE_COMPUTE_UNITS is too low for one verified Stork feed".into());
    }
    tokio::join!(
        publisher.run(pyth, config.period),
        publisher.run(stork, config.period.max(Duration::from_millis(50))),
        async {
            let mut reports = time::interval(REPORT_INTERVAL);
            reports.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                reports.tick().await;
                latest.report();
            }
        }
    );
    Ok(())
}

impl Publisher<'_> {
    async fn run(&self, mut lane: Lane<'_>, period: Duration) {
        if lane.feeds.is_empty() {
            return;
        }
        let provider = lane.provider;
        let mut ticks = time::interval(period);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut blockhash = None;
        let mut next_probe = Instant::now();
        let mut next_send = Instant::now();
        let mut next_report = Instant::now() + REPORT_INTERVAL;
        let mut window = TransactionWindow::default();
        loop {
            ticks.tick().await;
            if Instant::now() >= next_report {
                let TransactionWindow { executed, failed } = mem::take(&mut window);
                let disabled = lane.feeds.iter().filter(|entry| !entry.ready).count();
                debug!(
                    ?provider,
                    submitted = executed + failed,
                    executed,
                    failed,
                    disabled,
                    "Oracle transaction window"
                );
                next_report = Instant::now() + REPORT_INTERVAL;
            }
            if Instant::now() >= next_probe {
                let unavailable = lane
                    .feeds
                    .iter()
                    .enumerate()
                    .filter_map(|(position, entry)| (!entry.ready).then_some(position))
                    .collect();
                lane.probe(self.rpc, unavailable).await;
                next_probe = Instant::now() + REPROBE_INTERVAL;
            }
            if Instant::now() < next_send {
                continue;
            }
            if let AfterFlush::Backoff = self.flush(&mut lane, &mut blockhash, &mut window).await {
                next_send = Instant::now() + RETRY_DELAY;
            }
        }
    }

    async fn flush(
        &self,
        lane: &mut Lane<'_>,
        blockhash: &mut Option<(Instant, Hash)>,
        window: &mut TransactionWindow,
    ) -> AfterFlush {
        let provider = lane.provider;
        let batch_limit = match provider {
            // Both Pyth cadences can have an envelope ready on the same tick.
            Provider::Pyth => PYTH_BATCHES_PER_TICK,
            Provider::Stork => 1,
        };
        for _ in 0..batch_limit {
            let Some(rows) = lane.next_batch(self.latest) else {
                break;
            };
            let selected = &lane.selected[rows.clone()];
            let observations = selected
                .iter()
                .map(|entry| (lane.feeds[entry.position].feed, &entry.observation));
            let transaction = match self.transaction(observations, blockhash).await {
                Ok(transaction) => transaction,
                Err(error) => {
                    warn!(?provider, %error, "Could not build oracle transaction");
                    return AfterFlush::Backoff;
                }
            };
            match submit::send(self.rpc, &self.send_gate, &transaction).await {
                Outcome::Settled(result) => {
                    lane.settle(rows, self.latest, result);
                    if result.is_ok() {
                        window.executed += 1;
                        continue;
                    }
                    window.failed += 1;
                    break;
                }
                Outcome::FeedUnavailable => {
                    let rejected = selected.iter().map(|entry| entry.position).collect();
                    lane.probe(self.rpc, rejected).await;
                }
                Outcome::Expired | Outcome::Uncertain => *blockhash = None,
                // A batch-wide rejection is not evidence against any individual
                // observation. Back off and start again from the current inbox.
                Outcome::Rejected => lane.splits.clear(),
            }
            window.failed += 1;
            return AfterFlush::Backoff;
        }
        AfterFlush::NextTick
    }

    async fn transaction<'a>(
        &self,
        selected: impl ExactSizeIterator<Item = (&'a Feed, &'a Observation)>,
        blockhash: &mut Option<(Instant, Hash)>,
    ) -> Result<Transaction> {
        let hash = if let Some((_, hash)) =
            blockhash.filter(|(at, _)| at.elapsed() < BLOCKHASH_CACHE_TTL)
        {
            hash
        } else {
            let hash = self.rpc.get_latest_blockhash().await?;
            *blockhash = Some((Instant::now(), hash));
            hash
        };
        let payer = self.payer.pubkey();
        let instructions = instructions::build(payer, &self.budget, selected)?;
        let mut transaction = Transaction::new_with_payer(&instructions, Some(&payer));
        let size = wincode::serialized_size(&transaction)?;
        if size > MAX_TRANSACTION_BYTES {
            return Err(
                format!("oracle transaction is {size} bytes; reduce ORACLE_BATCH_SIZE").into(),
            );
        }
        transaction.try_sign(&[self.payer], hash)?;
        Ok(transaction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{feed::FeedKind, wire::StorkSignedPrice};

    fn pyth(timestamp_ns: u64, message: &Arc<Vec<u8>>) -> Observation {
        Observation::Pyth {
            timestamp_ns,
            message: Arc::clone(message),
        }
    }

    fn stork(timestamp_ns: u64) -> Observation {
        Observation::Stork(StorkSignedPrice {
            timestamp_ns,
            quantized_value: 100_000_000_000_000_000_000,
            publisher_merkle_root: [0; 32],
            value_compute_alg_hash: [0; 32],
            r: [0; 32],
            s: [0; 32],
            v: 27,
        })
    }

    /// Keeps each envelope together and accepts a replacement proof at the same source time.
    #[test]
    fn takes_one_pyth_envelope_at_a_time() {
        let feeds: Vec<_> = (1..=125)
            .map(|id| Feed::new(FeedKind::Pyth(id), id.to_string()).unwrap())
            .collect();
        let latest = Latest::new(feeds.len());
        let first = Arc::new(vec![1]);
        let second = Arc::new(vec![2]);
        let mut batches = Lane::new(&feeds, Provider::Pyth, 127);
        batches
            .feeds
            .iter_mut()
            .for_each(|entry| entry.ready = true);
        let observations: Vec<_> = (0..125).map(|index| (index, pyth(100, &first))).collect();
        latest.record(observations);
        assert_eq!(batches.next_batch(&latest), Some(0..125));

        let index = batches.feeds[batches.selected[0].position].index;
        latest.record([(index, pyth(200, &second))]);
        let newer = batches.next_batch(&latest).unwrap();
        assert_eq!(newer, 0..1);
        assert_eq!(batches.selected[0].observation.timestamp_ns(), 200);
        batches.settle(newer, &latest, Ok(()));
        let batch = batches.next_batch(&latest).unwrap();
        assert_eq!(batch, 0..124);

        let before = batches.feeds[batches.selected[0].position].index;
        let after = batches.feeds[batches.selected[1].position].index;
        latest.record([(before, pyth(100, &second))]);
        batches.settle(batch, &latest, Err(ObservationError::SignatureRejected));
        assert!(latest.lock().pending(before) == Some(&pyth(100, &second)));
        latest.record([(after, pyth(100, &first))]);
        assert!(latest.lock().pending(after).is_none());
        latest.record([(after, pyth(100, &second))]);
        assert_eq!(batches.next_batch(&latest), Some(0..2));
    }

    /// Isolates a bad Stork signature without losing healthy siblings or newer pending values.
    #[test]
    fn retires_only_resolved_observations() {
        let feeds: Vec<_> = ["BTCUSD", "ETHUSD", "SOLUSD", "SUIUSD"]
            .into_iter()
            .map(|symbol| Feed::new(FeedKind::Stork, symbol.into()).unwrap())
            .collect();
        let latest = Latest::new(feeds.len());
        let mut batches = Lane::new(&feeds, Provider::Stork, 4);
        latest.record((0..feeds.len()).map(|index| (index, stork(200))));
        assert_eq!(batches.next_batch(&latest), None);
        batches
            .feeds
            .iter_mut()
            .for_each(|entry| entry.ready = true);

        assert_eq!(batches.next_batch(&latest), Some(0..4));
        batches.feeds[0].ready = false;
        assert_eq!(batches.next_batch(&latest), Some(0..3));
        batches.feeds[0].ready = true;
        let batch = batches.next_batch(&latest).unwrap();
        assert_eq!(batch, 0..4);
        batches.settle(batch, &latest, Err(ObservationError::SignatureRejected));
        let left = batches.next_batch(&latest).unwrap();
        assert_eq!(left, 0..2);
        batches.settle(left, &latest, Err(ObservationError::SignatureRejected));

        let feed_index =
            |lane: &Lane<'_>, row: usize| lane.feeds[lane.selected[row].position].index;
        let good = batches.next_batch(&latest).unwrap();
        assert_eq!(good, 0..1);
        batches.settle(good, &latest, Ok(()));
        let bad = batches.next_batch(&latest).unwrap();
        assert_eq!(bad, 1..2);
        let bad_index = feed_index(&batches, 1);
        batches.settle(bad, &latest, Err(ObservationError::SignatureRejected));
        latest.record([(bad_index, stork(200))]);
        assert!(latest.lock().pending(bad_index).is_none());

        let right = batches.next_batch(&latest).unwrap();
        assert_eq!(right, 2..4);
        let updated_index = feed_index(&batches, 3);
        latest.record([(updated_index, stork(300)), (bad_index, stork(300))]);
        batches.settle(right, &latest, Ok(()));
        assert_eq!(batches.next_batch(&latest), Some(0..2));
        assert!(batches
            .selected
            .iter()
            .all(|entry| entry.observation.timestamp_ns() == 300));
    }

    /// Rotates Stork feeds at capacity, keeps providers separate and ignores future observations.
    #[test]
    fn rotates_feeds_without_mixing_providers() {
        let mut feeds: Vec<_> = ["BTCUSD", "ETHUSD", "SOLUSD", "SUIUSD", "AVAXUSD"]
            .into_iter()
            .map(|symbol| Feed::new(FeedKind::Stork, symbol.into()).unwrap())
            .collect();
        feeds.push(Feed::new(FeedKind::Pyth(6), "6".into()).unwrap());
        let latest = Latest::new(feeds.len());
        let mut batches = Lane::new(&feeds, Provider::Stork, 4);
        batches
            .feeds
            .iter_mut()
            .for_each(|entry| entry.ready = true);
        latest.record([(5, pyth(1, &Arc::new(vec![1])))]);
        let mut seen = [false; 5];
        for timestamp in [10, 20] {
            let observations: Vec<_> = (0..5).map(|index| (index, stork(timestamp))).collect();
            latest.record(observations);
            let batch = batches.next_batch(&latest).unwrap();
            assert_eq!(batch.len(), 4);
            for selected in &batches.selected[batch] {
                let index = selected.position;
                seen[batches.feeds[index].index] = true;
            }
        }
        assert!(seen.into_iter().all(|seen| seen));

        latest.record([(0, stork(u64::MAX))]);
        assert_eq!(latest.lock().pending(0).unwrap().timestamp_ns(), 20);
    }
}
