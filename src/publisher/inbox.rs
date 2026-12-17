use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};

use tracing::{debug, warn};

use crate::{feed::Observation, wire::MAX_FUTURE_DRIFT_SECS};

pub struct Latest(Mutex<Inbox>);

#[derive(Default)]
struct Slot {
    pending: Option<Observation>,
    rejected: Option<Observation>,
    retired_through: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) enum Resolution {
    RetirePrice,
    RejectProof,
}

impl Slot {
    fn accepts(&self, observation: &Observation, timestamp: u64) -> bool {
        if self.retired_through.is_some_and(|last| timestamp <= last)
            || self.rejected.as_ref() == Some(observation)
        {
            return false;
        }
        // A new proof can authenticate the same source price after key rotation.
        self.pending
            .as_ref()
            .is_none_or(|pending| timestamp >= pending.timestamp_ns() && pending != observation)
    }

    fn resolve(&mut self, observation: &Observation, resolution: Resolution) {
        match resolution {
            Resolution::RetirePrice => {
                let timestamp = observation.timestamp_ns();
                self.retired_through = self.retired_through.max(Some(timestamp));
                // Keep a newer observation that arrived while this batch was in flight.
                self.pending
                    .take_if(|price| price.timestamp_ns() <= timestamp);
                self.rejected
                    .take_if(|price| price.timestamp_ns() <= timestamp);
            }
            Resolution::RejectProof => {
                // Only remove the rejected proof, not another signature for the same price.
                let rejected = self.pending.take_if(|pending| pending == observation);
                self.rejected = Some(rejected.unwrap_or_else(|| observation.clone()));
            }
        }
    }
}

pub(super) struct Inbox {
    slots: Vec<Slot>,
    last_received: Option<Instant>,
    last_new: Option<Instant>,
    coalesced: usize,
}

impl Inbox {
    pub(super) fn pending(&self, index: usize) -> Option<&Observation> {
        self.slots[index].pending.as_ref()
    }
}

impl Latest {
    pub fn new(count: usize) -> Self {
        Self(Mutex::new(Inbox {
            slots: (0..count).map(|_| Slot::default()).collect(),
            last_received: None,
            last_new: None,
            coalesced: 0,
        }))
    }

    pub fn record(&self, observations: impl IntoIterator<Item = (usize, Observation)>) {
        let mut observations = observations.into_iter().peekable();
        if observations.peek().is_none() {
            return;
        }

        let max_timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|now| (now + Duration::from_secs(MAX_FUTURE_DRIFT_SECS)).as_nanos());
        let mut inbox = self.lock();
        let now = Instant::now();
        inbox.last_received = Some(now);
        for (index, observation) in observations {
            let timestamp = observation.timestamp_ns();
            if max_timestamp.is_some_and(|max| u128::from(timestamp) > max) {
                warn!(
                    feed_index = index,
                    timestamp_ns = timestamp,
                    "Ignoring future observation"
                );
                continue;
            }
            let slot = &mut inbox.slots[index];
            if !slot.accepts(&observation, timestamp) {
                continue;
            }
            let replaced = slot.pending.replace(observation).is_some();
            inbox.coalesced += usize::from(replaced);
            inbox.last_new = Some(now);
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Inbox> {
        self.0.lock().expect("publisher inbox poisoned")
    }

    pub(super) fn resolve<'a>(
        &self,
        observations: impl IntoIterator<Item = (usize, &'a Observation)>,
        resolution: Resolution,
    ) {
        let mut inbox = self.lock();
        for (index, observation) in observations {
            inbox.slots[index].resolve(observation, resolution);
        }
    }

    pub(super) fn report(&self) {
        let mut inbox = self.lock();
        let coalesced = std::mem::take(&mut inbox.coalesced);
        let last_received_ms = inbox.last_received.map(|at| at.elapsed().as_millis());
        let last_new_ms = inbox.last_new.map(|at| at.elapsed().as_millis());
        drop(inbox);
        debug!(
            coalesced,
            ?last_received_ms,
            ?last_new_ms,
            "Oracle observations"
        );
    }
}
