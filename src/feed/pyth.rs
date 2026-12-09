use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use serde::Deserialize;
use serde_json::{json, Map, Value};
use tracing::warn;

use super::{register, Feed, FrameError, Observations, Provider, Source, Subscription, Upstream};
use crate::Result;

pub(super) struct Pyth {
    feeds: HashMap<u32, usize>,
}

impl Pyth {
    pub(super) fn len(&self) -> usize {
        self.feeds.len()
    }

    pub(super) fn decode(
        &self,
        bytes: &[u8],
        observations: &mut Observations,
    ) -> std::result::Result<(), FrameError> {
        let message: PythFrame = serde_json::from_slice(bytes).map_err(|_| FrameError::Invalid)?;
        if matches!(message.kind, Some("error" | "subscriptionError")) {
            return Err(FrameError::Rejected);
        }
        if let Some(mut ignored) = message.ignored_invalid_feed_ids {
            ignored.retain(|_, feeds| feeds.as_array().is_some_and(|feeds| !feeds.is_empty()));
            if !ignored.is_empty() {
                let feeds = Value::Object(ignored);
                warn!(%feeds, "Pyth skipped catalog feeds");
            }
        }
        let Some(payload) = message.parsed else {
            return Ok(());
        };
        let timestamp_ns = payload
            .timestamp_us
            .parse::<u64>()
            .map_err(|_| FrameError::Invalid)?
            .checked_mul(1_000);
        for feed in payload.price_feeds {
            let Some(&index) = self.feeds.get(&feed.price_feed_id) else {
                continue;
            };
            let price = feed.price.and_then(|value| value.parse().ok());
            observations.push(index, timestamp_ns, price);
        }
        Ok(())
    }
}

impl Subscription {
    fn pyth(
        upstream: Arc<Upstream>,
        channel: &str,
        ids: Vec<u32>,
        ignore_invalid_feeds: bool,
        accounts: &mut Vec<Feed>,
    ) -> Result<Self> {
        let request = json!({
            "type": "subscribe",
            "subscriptionId": 0,
            "priceFeedIds": ids,
            "properties": ["price"],
            "formats": ["solana"],
            "channel": channel,
            "ignoreInvalidFeeds": ignore_invalid_feeds,
        })
        .to_string();
        let millis = match channel {
            "fixed_rate@200ms" => 200,
            "fixed_rate@1ms" => 1,
            _ => 50,
        };
        Ok(Self {
            upstream,
            request,
            period: Duration::from_millis(millis),
            source: Source::Pyth(Pyth {
                feeds: register(Provider::Pyth, ids, accounts)?,
            }),
        })
    }
}

pub(super) enum Selection<'a> {
    Catalog,
    Subset {
        channel: Option<&'a str>,
        names: &'a [&'a str],
    },
}

impl Selection<'_> {
    pub(super) async fn subscriptions(
        self,
        upstream: Arc<Upstream>,
        accounts: &mut Vec<Feed>,
    ) -> Result<Vec<Subscription>> {
        let symbols: Vec<PythSymbol> =
            serde_json::from_str(include_str!("../../pyth_lazer_list.json"))?;
        match self {
            Self::Catalog => {
                let mut groups: BTreeMap<String, Vec<u32>> = BTreeMap::new();
                for symbol in symbols {
                    let channel = symbol.min_channel.ok_or("catalog symbol lacks a channel")?;
                    groups
                        .entry(channel)
                        .or_default()
                        .push(symbol.pyth_lazer_id);
                }
                groups
                    .into_iter()
                    .map(|(channel, ids)| {
                        Subscription::pyth(Arc::clone(&upstream), &channel, ids, true, accounts)
                    })
                    .collect()
            }
            Self::Subset { channel, names } => {
                let ids = match feed_ids(&symbols, names) {
                    Ok(ids) => ids,
                    Err(_) => {
                        // Resolve the whole subscription against one catalog.
                        let symbols = fetch_symbols().await?;
                        feed_ids(&symbols, names)
                            .map_err(|name| format!("unknown Pyth feed: {name}"))?
                    }
                };
                let channel = channel.unwrap_or("fixed_rate@50ms");
                Ok(vec![Subscription::pyth(
                    upstream, channel, ids, false, accounts,
                )?])
            }
        }
    }
}

#[derive(Deserialize)]
struct PythSymbol {
    name: String,
    pyth_lazer_id: u32,
    min_channel: Option<String>,
}

fn feed_ids<'a>(
    symbols: &[PythSymbol],
    names: &[&'a str],
) -> std::result::Result<Vec<u32>, &'a str> {
    let mut ids = Vec::with_capacity(names.len());
    for &name in names {
        let Some(symbol) = symbols.iter().find(|symbol| symbol.name == name) else {
            return Err(name);
        };
        ids.push(symbol.pyth_lazer_id);
    }
    Ok(ids)
}

async fn fetch_symbols() -> Result<Vec<PythSymbol>> {
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?
        .get("https://pyth.dourolabs.app/history/v1/symbols")
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PythFrame<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    ignored_invalid_feed_ids: Option<Map<String, Value>>,
    #[serde(borrow)]
    parsed: Option<PythPayload<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PythPayload<'a> {
    timestamp_us: &'a str,
    #[serde(borrow)]
    price_feeds: Vec<PythPrice<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PythPrice<'a> {
    price_feed_id: u32,
    price: Option<&'a str>,
}
