use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
    sync::Arc,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use pyth_lazer_protocol::payload::PayloadData;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tracing::warn;

use super::{
    register, Feed, FeedKind, FrameError, Observation, Observations, Source, Subscription, Upstream,
};
use crate::{
    wire::{pyth_price, PythEnvelope},
    Result,
};

const BUILTIN_CATALOG: &str = include_str!("../../pyth_lazer_list.json");

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Channel {
    #[serde(rename = "real_time")]
    RealTime,
    #[serde(rename = "fixed_rate@1ms")]
    Ms1,
    #[serde(rename = "fixed_rate@50ms")]
    Ms50,
    #[serde(rename = "fixed_rate@200ms")]
    Ms200,
}

impl Channel {
    pub fn from_config(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(Self::Ms50);
        }
        serde_json::from_value(Value::String(value.to_ascii_lowercase()))
            .map_err(|_| format!("invalid oracle channel: {value}").into())
    }

    fn period(self) -> Duration {
        Duration::from_millis(match self {
            Self::Ms1 => 1,
            Self::Ms50 | Self::RealTime => 50,
            Self::Ms200 => 200,
        })
    }
}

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
        let Some(solana) = message.solana else {
            return Ok(());
        };
        let raw = decode_solana_blob(&solana).ok_or(FrameError::Invalid)?;
        let envelope = PythEnvelope::parse(&raw).ok_or(FrameError::Invalid)?;
        let payload =
            PayloadData::deserialize_slice_le(envelope.payload).map_err(|_| FrameError::Invalid)?;
        let shared = Arc::new(raw);
        for feed in payload.feeds {
            let Some(&index) = self.feeds.get(&feed.feed_id.0) else {
                continue;
            };
            if let Some((timestamp_ns, _, _)) = pyth_price(&feed) {
                observations.items.push((
                    index,
                    Observation::Pyth {
                        timestamp_ns,
                        message: Arc::clone(&shared),
                    },
                ));
            }
        }
        Ok(())
    }
}

impl Subscription {
    pub(super) fn pyth_catalog(
        upstream: Arc<Upstream>,
        path: Option<&Path>,
        chunk_size: usize,
        accounts: &mut Vec<Feed>,
    ) -> Result<Vec<Self>> {
        let entries: Vec<CatalogEntry> = if let Some(path) = path {
            let catalog = fs::read(path).map_err(|error| {
                format!("could not read Pyth catalog {}: {error}", path.display())
            })?;
            serde_json::from_slice(&catalog)
                .map_err(|error| format!("invalid Pyth catalog {}: {error}", path.display()))?
        } else {
            serde_json::from_str(BUILTIN_CATALOG)?
        };

        let mut groups = BTreeMap::<Channel, Vec<u32>>::new();
        for entry in entries {
            groups
                .entry(entry.min_channel)
                .or_default()
                .push(entry.pyth_lazer_id);
        }
        groups
            .into_iter()
            .map(|(channel, ids)| {
                Self::pyth(
                    Arc::clone(&upstream),
                    channel,
                    ids,
                    chunk_size,
                    true,
                    accounts,
                )
            })
            .collect()
    }

    pub(super) async fn pyth_subset(
        upstream: Arc<Upstream>,
        channel: Channel,
        names: &[String],
        chunk_size: usize,
        accounts: &mut Vec<Feed>,
    ) -> Result<Self> {
        let symbols: Vec<PythSymbol> = serde_json::from_str(BUILTIN_CATALOG)?;
        let ids = match feed_ids(&symbols, names) {
            Ok(ids) => ids,
            Err(_) => feed_ids(&fetch_symbols().await?, names)
                .map_err(|name| format!("unknown Pyth feed: {name}"))?,
        };
        Self::pyth(upstream, channel, ids, chunk_size, false, accounts)
    }

    fn pyth(
        upstream: Arc<Upstream>,
        channel: Channel,
        ids: Vec<u32>,
        chunk_size: usize,
        ignore_invalid_feeds: bool,
        accounts: &mut Vec<Feed>,
    ) -> Result<Self> {
        let requests = ids
            .chunks(chunk_size)
            .enumerate()
            .map(|(idx, chunk)| {
                json!({
                    "type": "subscribe",
                    "subscriptionId": idx + 1,
                    "priceFeedIds": chunk,
                    "properties": ["price", "exponent", "feedUpdateTimestamp"],
                    "deliveryFormat": "json",
                    "formats": ["solana"],
                    "channel": channel,
                    "ignoreInvalidFeeds": ignore_invalid_feeds,
                })
                .to_string()
            })
            .collect();
        Ok(Self {
            upstream,
            requests,
            period: channel.period(),
            source: Source::Pyth(Pyth {
                feeds: register(ids, |&id| FeedKind::Pyth(id), accounts)?,
            }),
        })
    }
}

#[derive(Deserialize)]
struct CatalogEntry {
    pyth_lazer_id: u32,
    min_channel: Channel,
}

#[derive(Deserialize)]
struct PythSymbol {
    name: String,
    pyth_lazer_id: u32,
}

fn feed_ids<'a>(
    symbols: &[PythSymbol],
    names: &'a [String],
) -> std::result::Result<Vec<u32>, &'a str> {
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        let symbol = symbols
            .iter()
            .find(|symbol| symbol.name == name.as_str())
            .ok_or(name.as_str())?;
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
    solana: Option<SolanaBlob<'a>>,
}

#[derive(Deserialize)]
struct SolanaBlob<'a> {
    encoding: Option<&'a str>,
    data: &'a str,
}

fn decode_solana_blob(blob: &SolanaBlob<'_>) -> Option<Vec<u8>> {
    match blob.encoding.unwrap_or("base64") {
        "base64" => BASE64.decode(blob.data).ok(),
        "hex" => {
            let s = blob
                .data
                .strip_prefix("0x")
                .or_else(|| blob.data.strip_prefix("0X"))
                .unwrap_or(blob.data);
            hex::decode(s).ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_official_pyth_lazer_solana_message() {
        let hex_msg =
            "b9011a82c7887f3aaa5845b20d6bf5ca6609953b57650fa4579a4b4d34a4980ba608a9f76a825a446\
            f3d6c1fd9daca1c5e3fc46980f14ef89c1a886c6e9e5c510872d30f80efc1f480c5615af3fb673d422\
            87e993da9fbc3506b6e41dfa32950820c2e6c620075d3c7934077d115064b06000301010000000d009\
            032fc171b060000014e3a0cff1a06000002bcda8a211b06000003120004f8ff05fc0b7159000000000\
            600070008000900000aa06616362e0600000b804f93312e0600000c014077d115064b0600";
        let raw = hex::decode(hex_msg).unwrap();
        let b64 = BASE64.encode(&raw);
        let frame = json!({
            "type": "streamUpdated",
            "subscriptionId": 1,
            "solana": { "encoding": "base64", "data": b64 },
        })
        .to_string();

        let pyth = Pyth {
            feeds: HashMap::from([(1u32, 0usize)]),
        };
        let mut obs = Observations {
            items: Vec::new(),
            invalid: 0,
        };
        pyth.decode(frame.as_bytes(), &mut obs).unwrap();
        assert_eq!(obs.items.len(), 1);
        assert_eq!(obs.items[0].0, 0);
        match &obs.items[0].1 {
            Observation::Pyth {
                timestamp_ns,
                message,
            } => {
                assert_eq!(*timestamp_ns, 1_771_339_368_200_000_000);
                assert_eq!(message.as_slice(), raw.as_slice());
            }
            _ => panic!("expected Pyth observation"),
        }
    }

    #[test]
    fn chunks_subscriptions_only_above_batch_size() {
        let upstream = Arc::new(Upstream {
            urls: vec!["wss://example.com".into()],
            auth: "Bearer x".into(),
        });
        let ids: Vec<u32> = (1..=125).collect();
        let mut accounts = Vec::new();
        let sub = Subscription::pyth(
            Arc::clone(&upstream),
            Channel::Ms200,
            ids.clone(),
            127,
            true,
            &mut accounts,
        )
        .unwrap();
        assert_eq!(sub.requests.len(), 1);
        assert_eq!(accounts.len(), 125);

        let mut chunked_accounts = Vec::new();
        let chunked = Subscription::pyth(
            upstream,
            Channel::Ms200,
            ids,
            50,
            true,
            &mut chunked_accounts,
        )
        .unwrap();
        assert_eq!(chunked.requests.len(), 3);
        assert_eq!(chunked_accounts.len(), 125);
    }
}
