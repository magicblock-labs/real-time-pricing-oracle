mod pyth;
mod stork;
mod stream;

use std::{collections::HashMap, fmt::Display, hash::Hash, sync::Arc, time::Duration};

use solana_pubkey::Pubkey;

use crate::{
    args::{Args, PrimaryFeeds, StorkConfig},
    wire::{StorkSignedPrice, ORACLE_ID, PYTH_PROVIDER_SEED, SEED_PREFIX, STORK_PROVIDER_SEED},
    Result,
};

use self::{pyth::Pyth, stork::Stork};
pub use pyth::Channel;

pub struct Feeds {
    pub subscriptions: Vec<Subscription>,
    pub accounts: Vec<Feed>,
    pub period: Duration,
}

impl Feeds {
    pub async fn load(args: &Args) -> Result<Self> {
        let mut accounts = Vec::new();
        let urls = args.upstream_urls();
        if urls.is_empty() {
            return Err("provide ORACLE_WS_URLS or --ws-urls".into());
        }

        let upstream = Arc::new(Upstream {
            urls,
            auth: args.auth_header.clone(),
        });
        let pyth_chunk_size = args.batch_size as usize;
        let mut subscriptions = match args.primary_feeds()? {
            PrimaryFeeds::Catalog(path) => {
                Subscription::pyth_catalog(upstream, path, pyth_chunk_size, &mut accounts)?
            }
            PrimaryFeeds::Pyth { channel, names } => vec![
                Subscription::pyth_subset(
                    upstream,
                    channel,
                    &names,
                    pyth_chunk_size,
                    &mut accounts,
                )
                .await?,
            ],
            PrimaryFeeds::Stork(names) => {
                vec![Subscription::stork(upstream, names, &mut accounts)?]
            }
        };

        if let Some(StorkConfig { urls, auth, feeds }) = args.stork_config()? {
            subscriptions.push(Subscription::stork(
                Arc::new(Upstream { urls, auth }),
                feeds,
                &mut accounts,
            )?);
        }

        let period = subscriptions
            .iter()
            .map(|sub| sub.period)
            .min()
            .ok_or("no configured feed subscriptions")?;
        Ok(Self {
            subscriptions,
            accounts,
            period,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedKind {
    Pyth(u32),
    Stork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Provider {
    Pyth,
    Stork,
}

impl FeedKind {
    pub fn provider(self) -> Provider {
        match self {
            Self::Pyth(_) => Provider::Pyth,
            Self::Stork => Provider::Stork,
        }
    }

    fn seed(self) -> &'static [u8] {
        match self.provider() {
            Provider::Pyth => PYTH_PROVIDER_SEED,
            Provider::Stork => STORK_PROVIDER_SEED,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Observation {
    Pyth {
        timestamp_ns: u64,
        message: Arc<Vec<u8>>,
    },
    Stork(StorkSignedPrice),
}

impl Observation {
    pub fn timestamp_ns(&self) -> u64 {
        match self {
            Self::Pyth { timestamp_ns, .. } => *timestamp_ns,
            Self::Stork(update) => update.timestamp_ns,
        }
    }
}

pub struct Feed {
    pub kind: FeedKind,
    pub symbol: String,
    pub address: Pubkey,
    pub bump: u8,
}

impl Feed {
    pub fn new(kind: FeedKind, symbol: String) -> Option<Self> {
        if symbol.is_empty() || symbol.len() > 32 {
            return None;
        }
        let (address, bump) = Pubkey::find_program_address(
            &[SEED_PREFIX, kind.seed(), symbol.as_bytes()],
            &ORACLE_ID,
        );
        Some(Self {
            kind,
            symbol,
            address,
            bump,
        })
    }
}

struct Upstream {
    urls: Vec<String>,
    auth: String,
}

pub struct Subscription {
    upstream: Arc<Upstream>,
    requests: Vec<String>,
    period: Duration,
    source: Source,
}

enum Source {
    Pyth(Pyth),
    Stork(Stork),
}

impl Source {
    fn len(&self) -> usize {
        match self {
            Self::Pyth(source) => source.len(),
            Self::Stork(source) => source.len(),
        }
    }

    fn decode(
        &self,
        bytes: &[u8],
        observations: &mut Observations,
    ) -> std::result::Result<(), FrameError> {
        observations.items.clear();
        match self {
            Self::Pyth(source) => source.decode(bytes, observations),
            Self::Stork(source) => source.decode(bytes, observations),
        }
    }
}

struct Observations {
    items: Vec<(usize, Observation)>,
    invalid: usize,
}

#[derive(Debug)]
enum FrameError {
    Invalid,
    Rejected,
}

fn register<K: Display + Eq + Hash>(
    keys: Vec<K>,
    kind_for: impl Fn(&K) -> FeedKind,
    accounts: &mut Vec<Feed>,
) -> Result<HashMap<K, usize>> {
    if keys.is_empty() {
        return Err("each subscription requires at least one feed".into());
    }
    let mut indices = HashMap::with_capacity(keys.len());
    for key in keys {
        let feed = Feed::new(kind_for(&key), key.to_string())
            .ok_or_else(|| format!("invalid feed symbol: {key}"))?;
        if accounts.iter().any(|other| other.address == feed.address) {
            return Err(format!("duplicate feed: {key}").into());
        }
        indices.insert(key, accounts.len());
        accounts.push(feed);
    }
    Ok(indices)
}
