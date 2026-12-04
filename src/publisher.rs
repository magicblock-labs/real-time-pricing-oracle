mod submit;

use std::{
    mem,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer;
use solana_transaction::Transaction;
use tokio::time::{self, MissedTickBehavior};
use tracing::{info, warn};

use crate::{
    feed::{Feed, Price},
    instructions::{self, FEED_DISCRIMINATOR, ID},
    Result,
};

use self::submit::Outcome;

const NO_ACTIVE_FEEDS: &str = "no configured price feeds are available on the target";

/// One pending observation and one timestamp watermark per configured feed.
pub struct Latest(Mutex<Inbox>);

struct Inbox {
    slots: Vec<Slot>,
    coalesced: usize,
}

#[derive(Clone, Copy)]
enum Slot {
    Empty,
    Pending(Price),
    // Keep the watermark after taking a sample, even if the send fails.
    Taken(u64),
}

impl Latest {
    pub fn new(count: usize) -> Self {
        Self(Mutex::new(Inbox {
            slots: vec![Slot::Empty; count],
            coalesced: 0,
        }))
    }

    pub fn record(&self, observations: &[(usize, Price)]) {
        if observations.is_empty() {
            return;
        }
        let mut inbox = self.0.lock().unwrap();
        for &(index, price) in observations {
            match inbox.slots[index] {
                Slot::Empty => {}
                Slot::Taken(timestamp) if price.timestamp_ns > timestamp => {}
                Slot::Pending(old) if price.timestamp_ns > old.timestamp_ns => inbox.coalesced += 1,
                _ => continue,
            }
            inbox.slots[index] = Slot::Pending(price);
        }
    }

    fn take_coalesced(&self) -> usize {
        mem::take(&mut self.0.lock().unwrap().coalesced)
    }
}

/// Owns the target's enabled feed set, reusable batch, and round-robin cursor.
struct Batches<'a> {
    feeds: &'a [Feed],
    order: Vec<usize>,
    enabled: Vec<bool>,
    selected: Vec<(usize, Price)>,
    cursor: usize,
    limit: usize,
}

impl<'a> Batches<'a> {
    async fn load(rpc: &RpcClient, feeds: &'a [Feed], limit: usize) -> Result<Self> {
        let mut order: Vec<_> = (0..feeds.len()).collect();
        order.sort_unstable_by_key(|&index| feeds[index].address);
        let mut enabled = vec![true; feeds.len()];
        check_accounts(rpc, feeds, &order, &mut enabled).await?;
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

    fn take(&mut self, latest: &Latest) {
        self.selected.clear();
        let mut inbox = latest.0.lock().unwrap();
        // Rotate the starting point so a smaller batch cap cannot starve busy feeds.
        for _ in 0..self.order.len() {
            let index = self.order[self.cursor];
            self.cursor = (self.cursor + 1) % self.order.len();
            let Slot::Pending(price) = inbox.slots[index] else {
                continue;
            };
            if !self.enabled[index] {
                continue;
            }
            inbox.slots[index] = Slot::Taken(price.timestamp_ns);
            self.selected.push((index, price));
            if self.selected.len() == self.limit {
                break;
            }
        }
        drop(inbox);
        self.selected
            .sort_unstable_by_key(|&(index, _)| self.feeds[index].address);
    }

    fn updates(&self) -> impl ExactSizeIterator<Item = (&Feed, Price)> {
        self.selected
            .iter()
            .map(|&(index, price)| (&self.feeds[index], price))
    }

    fn restore_enabled(&self, latest: &Latest) {
        let mut inbox = latest.0.lock().unwrap();
        for &(index, price) in &self.selected {
            if !self.enabled[index] {
                continue;
            }
            let slot = &mut inbox.slots[index];
            // Taking the batch left this watermark. A newer observation may
            // already have replaced it while the RPC was in flight.
            let Slot::Taken(timestamp) = *slot else {
                continue;
            };
            if timestamp == price.timestamp_ns {
                *slot = Slot::Pending(price);
            }
        }
    }

    async fn recover_rejected(&mut self, rpc: &RpcClient, latest: &Latest) -> Result<()> {
        let indices: Vec<_> = self.selected.iter().map(|&(index, _)| index).collect();
        if let Err(error) = check_accounts(rpc, self.feeds, &indices, &mut self.enabled).await {
            warn!(%error, "Could not recheck rejected batch accounts");
        }
        if !self.enabled.contains(&true) {
            return Err(NO_ACTIVE_FEEDS.into());
        }
        // An invalid account aborts the entire batch. Only retry when the
        // recheck actually removed an account; don't replay a known-bad batch.
        if indices.iter().any(|&index| !self.enabled[index]) {
            self.restore_enabled(latest);
        }
        Ok(())
    }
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

    fn report(&mut self, latest: &Latest) {
        if self.since.elapsed() < Duration::from_secs(10) {
            return;
        }
        let coalesced = latest.take_coalesced();
        info!(
            submitted = self.submitted,
            succeeded = self.succeeded,
            failed = self.failed,
            feeds = self.feeds,
            coalesced,
            max_source_age_ms = self.max_source_age_ms,
            "Oracle publishing window"
        );
        *self = Self::new();
    }

    fn record_success(&mut self, batch: &[(usize, Price)]) {
        self.succeeded += 1;
        self.feeds += batch.len();
        if let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
            for (_, price) in batch {
                let age = now.saturating_sub(Duration::from_nanos(price.timestamp_ns));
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
    let mut stats = Stats::new();
    let payer_key = payer.pubkey();
    let budget = ComputeBudgetInstruction::set_compute_unit_limit(config.compute_units);
    // The budget interface still emits Solana 3 instructions; this builder has no accounts.
    let budget = Instruction {
        program_id: budget.program_id,
        accounts: Vec::new(),
        data: budget.data,
    };

    loop {
        ticks.tick().await;
        stats.report(latest);
        let fresh_blockhash = blockhash.filter(|(at, _)| at.elapsed() < Duration::from_secs(5));
        let hash = if let Some((_, hash)) = fresh_blockhash {
            hash
        } else {
            if !batches.has_pending(latest) {
                continue;
            }
            let hash = match rpc.get_latest_blockhash().await {
                Ok(hash) => hash,
                Err(error) => {
                    warn!(%error, "Could not refresh blockhash");
                    time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            blockhash = Some((Instant::now(), hash));
            hash
        };

        // Flush whatever is pending; the cap is not a minimum batch size.
        batches.take(latest);
        let batch = &batches.selected;
        if batch.is_empty() {
            continue;
        }
        let transaction = Transaction::new_signed_with_payer(
            &[
                budget.clone(),
                instructions::update_price_feeds(payer_key, batches.updates()),
            ],
            Some(&payer_key),
            &[payer],
            hash,
        );
        stats.submitted += 1;
        match submit::send(rpc, &transaction, batch.len()).await {
            Outcome::Succeeded => {
                stats.record_success(batch);
                continue;
            }
            Outcome::Rejected => batches.recover_rejected(rpc, latest).await?,
            Outcome::InvalidBlockhash => batches.restore_enabled(latest),
        }
        stats.failed += 1;
        blockhash = None;
        time::sleep(Duration::from_secs(1)).await;
    }
}

async fn check_accounts(
    rpc: &RpcClient,
    feeds: &[Feed],
    indices: &[usize],
    enabled: &mut [bool],
) -> Result<()> {
    for chunk in indices.chunks(100) {
        let keys: Vec<_> = chunk.iter().map(|&index| feeds[index].address).collect();
        let accounts = rpc.get_multiple_accounts(&keys).await?;
        if accounts.len() != chunk.len() {
            return Err("incomplete feed account response".into());
        }
        for (&index, account) in chunk.iter().zip(accounts) {
            enabled[index] = account.is_some_and(|account| {
                account.owner == ID
                    && !account.executable
                    && account.data.starts_with(&FEED_DISCRIMINATOR)
            });
            if !enabled[index] {
                let feed = &feeds[index];
                warn!(feed = %feed.symbol, address = %feed.address, "Feed unavailable on target; skipping until restart");
            }
        }
    }
    Ok(())
}
