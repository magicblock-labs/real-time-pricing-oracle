mod pyth;
mod stork;
mod stream;

use std::{collections::HashMap, fmt::Display, hash::Hash, sync::Arc, time::Duration};

use borsh::BorshSerialize;
use solana_pubkey::Pubkey;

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
        let mut subscriptions = Vec::new();
        let mut urls = args.ws_urls.clone();
        urls.extend(args.ws_url.iter().cloned());
        if urls.is_empty() {
            return Err("provide ORACLE_WS_URLS or --ws-urls".into());
        }

        let upstream = Arc::new(Upstream {
            urls,
            auth: args.auth_header.clone(),
        });
        let names: Vec<_> = if args.price_feeds.is_empty() {
            vec!["SOLUSD"]
        } else {
            args.price_feeds.iter().map(|name| name.trim()).collect()
        };
        if upstream.urls.iter().any(|url| url.contains("stork")) {
            if args.catalog {
                return Err("--catalog requires a Pyth endpoint".into());
            }
            subscriptions.push(Subscription::stork(upstream, names, &mut accounts)?);
        } else {
            for (channel, ids) in
                pyth::groups(args.catalog, args.channel.as_deref(), &names).await?
            {
                subscriptions.push(Subscription::pyth(
                    Arc::clone(&upstream),
                    &channel,
                    ids,
                    &mut accounts,
                )?);
            }
        }
        if let Some(auth) = &args.stork_auth_header {
            subscriptions.push(Subscription::stork(
                Arc::new(Upstream {
                    urls: args.stork_ws_urls.clone(),
                    auth: auth.clone(),
                }),
                args.stork_price_feeds
                    .iter()
                    .map(|name| name.trim())
                    .collect(),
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

/// Variant order and seed strings must match the oracle program.
#[derive(Clone, Copy, BorshSerialize)]
pub enum Provider {
    Pyth,
    Stork,
}

impl Provider {
    fn seed(self) -> &'static [u8] {
        match self {
            Self::Pyth => b"pyth-lazer",
            Self::Stork => b"stork-oracle",
        }
    }
}

/// Keep provider timestamps at nanosecond precision when coalescing observations.
#[derive(Clone, Copy, BorshSerialize)]
pub struct Price {
    pub timestamp_ns: u64,
    pub value: i64,
}

pub struct Feed {
    pub provider: Provider,
    pub symbol: String,
    pub address: Pubkey,
}

impl Feed {
    pub fn new(provider: Provider, symbol: String) -> Option<Self> {
        if symbol.is_empty() || symbol.len() > 32 {
            return None;
        }
        let address =
            Pubkey::find_program_address(&[b"price_feed", provider.seed(), symbol.as_bytes()], &ID)
                .0;
        Some(Self {
            provider,
            symbol,
            address,
        })
    }
}

struct Upstream {
    urls: Vec<String>,
    auth: String,
}

pub struct Subscription {
    upstream: Arc<Upstream>,
    request: String,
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
        observations.prices.clear();
        match self {
            Self::Pyth(source) => source.decode(bytes, observations),
            Self::Stork(source) => source.decode(bytes, observations),
        }
    }
}

struct Observations {
    prices: Vec<(usize, Price)>,
    invalid: usize,
}

impl Observations {
    fn push(&mut self, index: usize, timestamp_ns: Option<u64>, value: Option<i64>) {
        if let Some((timestamp_ns, value)) = timestamp_ns.zip(value) {
            self.prices.push((
                index,
                Price {
                    timestamp_ns,
                    value,
                },
            ));
        } else {
            self.invalid += 1;
        }
    }
}

enum FrameError {
    Invalid,
    Rejected,
}

fn register<K: Display + Eq + Hash>(
    provider: Provider,
    keys: Vec<K>,
    accounts: &mut Vec<Feed>,
) -> Result<HashMap<K, usize>> {
    if keys.is_empty() {
        return Err("each subscription requires at least one feed".into());
    }
    let mut indices = HashMap::with_capacity(keys.len());
    for key in keys {
        let feed = Feed::new(provider, key.to_string())
            .ok_or_else(|| format!("invalid feed symbol: {key}"))?;
        if accounts.iter().any(|other| other.address == feed.address) {
            return Err(format!("duplicate feed: {key}").into());
        }
        indices.insert(key, accounts.len());
        accounts.push(feed);
    }
    Ok(indices)
}
