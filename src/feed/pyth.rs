use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tracing::warn;

use super::{
    register, Feed, FeedKind, FrameError, Observation, Observations, Source, Subscription, Upstream,
};
use crate::Result;

/// Bounds each Pyth Lazer `SolanaMessage` to the maximum feed accounts that fit in one legacy tx
/// (`255 - 6` static accounts = 249, also within Pyth's `u8` feed count).
pub(super) const MAX_FEEDS_PER_SUBSCRIPTION: usize = 249;

const SOLANA_FORMAT_MAGIC: u32 = 2_182_742_457;
const PAYLOAD_FORMAT_MAGIC: u32 = 2_479_346_549;
const PYTH_HEADER_LEN: usize = 4 + 64 + 32 + 2;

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
        let (timestamp_us, feed_ids) = parse_solana_message(&raw).ok_or(FrameError::Invalid)?;
        let Some(timestamp_ns) = timestamp_us.checked_mul(1_000) else {
            observations.invalid += 1;
            return Ok(());
        };

        let shared = Arc::new(raw);
        for feed_id in feed_ids {
            let Some(&index) = self.feeds.get(&feed_id) else {
                continue;
            };
            observations.items.push((
                index,
                Observation::Pyth {
                    timestamp_ns,
                    message: Arc::clone(&shared),
                },
            ));
        }
        Ok(())
    }
}

impl Subscription {
    fn pyth(
        upstream: Arc<Upstream>,
        channel: &str,
        ids: Vec<u32>,
        chunk_size: usize,
        ignore_invalid_feeds: bool,
        accounts: &mut Vec<Feed>,
    ) -> Result<Self> {
        let chunk_size = chunk_size.max(1);
        let requests = ids
            .chunks(chunk_size)
            .enumerate()
            .map(|(idx, chunk)| {
                json!({
                    "type": "subscribe",
                    "subscriptionId": idx + 1,
                    "priceFeedIds": chunk,
                    "properties": ["price"],
                    "formats": ["solana"],
                    "channel": channel,
                    "ignoreInvalidFeeds": ignore_invalid_feeds,
                })
                .to_string()
            })
            .collect();
        let millis = match channel {
            "fixed_rate@200ms" => 200,
            "fixed_rate@1ms" => 1,
            _ => 50,
        };
        Ok(Self {
            upstream,
            requests,
            period: Duration::from_millis(millis),
            source: Source::Pyth(Pyth {
                feeds: register(ids, |&id| FeedKind::Pyth(id), accounts)?,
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
        chunk_size: usize,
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
                        Subscription::pyth(
                            Arc::clone(&upstream),
                            &channel,
                            ids,
                            chunk_size,
                            true,
                            accounts,
                        )
                    })
                    .collect()
            }
            Self::Subset { channel, names } => {
                let ids = match feed_ids(&symbols, names) {
                    Ok(ids) => ids,
                    Err(_) => {
                        let symbols = fetch_symbols().await?;
                        feed_ids(&symbols, names)
                            .map_err(|name| format!("unknown Pyth feed: {name}"))?
                    }
                };
                let channel = channel.unwrap_or("fixed_rate@50ms");
                Ok(vec![Subscription::pyth(
                    upstream, channel, ids, chunk_size, false, accounts,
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
        "hex" => decode_hex_vec(blob.data),
        _ => None,
    }
}

fn decode_hex_vec(input: &str) -> Option<Vec<u8>> {
    let hex = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input);
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Validates a Pyth Lazer `SolanaMessage` and returns `(timestamp_us, feed_ids_with_price)`.
fn parse_solana_message(raw: &[u8]) -> Option<(u64, Vec<u32>)> {
    if raw.len() < PYTH_HEADER_LEN {
        return None;
    }
    if u32::from_le_bytes(raw[0..4].try_into().ok()?) != SOLANA_FORMAT_MAGIC {
        return None;
    }
    let payload_len = usize::from(u16::from_le_bytes(raw[100..102].try_into().ok()?));
    if PYTH_HEADER_LEN + payload_len != raw.len() {
        return None;
    }
    parse_payload(&raw[PYTH_HEADER_LEN..])
}

fn parse_payload(payload: &[u8]) -> Option<(u64, Vec<u32>)> {
    let mut cursor = 0usize;
    let magic = take_u32_le(payload, &mut cursor)?;
    if magic != PAYLOAD_FORMAT_MAGIC {
        return None;
    }
    let timestamp_us = take_u64_le(payload, &mut cursor)?;
    let _channel = take_u8(payload, &mut cursor)?;
    let num_feeds = usize::from(take_u8(payload, &mut cursor)?);
    let mut feeds = Vec::with_capacity(num_feeds);

    for _ in 0..num_feeds {
        let feed_id = take_u32_le(payload, &mut cursor)?;
        let num_props = usize::from(take_u8(payload, &mut cursor)?);
        let mut has_price = false;
        for _ in 0..num_props {
            match take_u8(payload, &mut cursor)? {
                0 => {
                    let price = take_i64_le(payload, &mut cursor)?;
                    if price != 0 {
                        has_price = true;
                    }
                }
                1 | 2 | 5 | 10 | 11 => {
                    let _ = take_i64_le(payload, &mut cursor)?;
                }
                3 | 4 | 9 => {
                    let _ = take_u16_le(payload, &mut cursor)?;
                }
                6 | 7 | 8 | 12 => {
                    if take_u8(payload, &mut cursor)? != 0 {
                        let _ = take_u64_le(payload, &mut cursor)?;
                    }
                }
                13 => {
                    if take_u8(payload, &mut cursor)? != 0 {
                        let _ = take_u16_le(payload, &mut cursor)?;
                    }
                }
                _ => return None,
            }
        }
        if has_price {
            feeds.push(feed_id);
        }
    }

    (cursor == payload.len()).then_some((timestamp_us, feeds))
}

fn take_u8(bytes: &[u8], cursor: &mut usize) -> Option<u8> {
    let v = *bytes.get(*cursor)?;
    *cursor += 1;
    Some(v)
}

fn take_u16_le(bytes: &[u8], cursor: &mut usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(*cursor..*cursor + 2)?.try_into().ok()?;
    *cursor += 2;
    Some(u16::from_le_bytes(slice))
}

fn take_u32_le(bytes: &[u8], cursor: &mut usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(*cursor..*cursor + 4)?.try_into().ok()?;
    *cursor += 4;
    Some(u32::from_le_bytes(slice))
}

fn take_u64_le(bytes: &[u8], cursor: &mut usize) -> Option<u64> {
    let slice: [u8; 8] = bytes.get(*cursor..*cursor + 8)?.try_into().ok()?;
    *cursor += 8;
    Some(u64::from_le_bytes(slice))
}

fn take_i64_le(bytes: &[u8], cursor: &mut usize) -> Option<i64> {
    let slice: [u8; 8] = bytes.get(*cursor..*cursor + 8)?.try_into().ok()?;
    *cursor += 8;
    Some(i64::from_le_bytes(slice))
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
        let raw = decode_hex_vec(hex_msg).unwrap();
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
        // Default batch_size (127) keeps all 125 feeds in one Pyth subscription.
        let sub = Subscription::pyth(
            Arc::clone(&upstream),
            "fixed_rate@200ms",
            ids.clone(),
            127,
            true,
            &mut accounts,
        )
        .unwrap();
        assert_eq!(sub.requests.len(), 1);
        assert_eq!(accounts.len(), 125);

        // Smaller batch_size chunks cleanly across subscriptionIds on the same WebSocket.
        let mut chunked_accounts = Vec::new();
        let chunked = Subscription::pyth(
            upstream,
            "fixed_rate@200ms",
            ids,
            50,
            true,
            &mut chunked_accounts,
        )
        .unwrap();
        assert_eq!(chunked.requests.len(), 3); // 50 + 50 + 25
        assert_eq!(chunked_accounts.len(), 125);
    }
}
