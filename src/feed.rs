mod pyth;
mod stork;
mod stream;

use std::{collections::HashMap, fmt::Display, hash::Hash, sync::Arc, time::Duration};

use solana_pubkey::Pubkey;
use tracing::warn;

use crate::{args::Args, instructions::ID, Result};

use self::{pyth::Pyth, stork::Stork};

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
        let pyth_chunk_size = pyth::MAX_FEEDS_PER_SUBSCRIPTION.min(args.batch_size as usize);
        let mut subscriptions = if args.catalog {
            if !args.cleaned_price_feeds().is_empty() || args.channel.is_some() {
                warn!("--catalog takes precedence; ignoring ORACLE_PRICE_FEEDS and ORACLE_CHANNEL");
            }
            pyth::Selection::Catalog
                .subscriptions(upstream, pyth_chunk_size, &mut accounts)
                .await?
        } else {
            let cleaned = args.cleaned_price_feeds();
            let names: Vec<&str> = if cleaned.is_empty() {
                vec!["SOLUSD"]
            } else {
                cleaned.iter().map(String::as_str).collect()
            };
            if upstream.urls.iter().any(|url| url.contains("stork")) {
                vec![Subscription::stork(upstream, names, &mut accounts)?]
            } else {
                pyth::Selection::Subset {
                    channel: args.channel.as_deref(),
                    names: &names,
                }
                .subscriptions(upstream, pyth_chunk_size, &mut accounts)
                .await?
            }
        };

        if let Some((stork_urls, stork_auth, stork_feeds)) = args.stork_config()? {
            let names: Vec<&str> = stork_feeds.iter().map(String::as_str).collect();
            subscriptions.push(Subscription::stork(
                Arc::new(Upstream {
                    urls: stork_urls,
                    auth: stork_auth,
                }),
                names,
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

impl FeedKind {
    fn provider_seed(self) -> &'static [u8] {
        match self {
            Self::Pyth(_) => b"pyth-lazer",
            Self::Stork => b"stork-oracle",
        }
    }
}

#[derive(Clone, Debug)]
pub struct StorkSignedPrice {
    pub timestamp_ns: u64,
    pub quantized_value: i128,
    pub publisher_merkle_root: [u8; 32],
    pub value_compute_alg_hash: [u8; 32],
    pub r: [u8; 32],
    pub s: [u8; 32],
    pub v: u8,
}

#[derive(Clone)]
pub enum Observation {
    Pyth {
        timestamp_ns: u64,
        /// Raw signed Pyth Lazer `SolanaMessage` bytes shared across feeds in the same frame.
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
            &[b"price_feed", kind.provider_seed(), symbol.as_bytes()],
            &ID,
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
