use std::{collections::HashMap, sync::Arc, time::Duration};

use serde::Deserialize;
use serde_json::json;

use super::{
    register, Feed, FeedKind, FrameError, Observation, Observations, Source, StorkSignedPrice,
    Subscription, Upstream,
};
use crate::Result;

const STORK_QUANTIZATION_DIVISOR: i128 = 1_000_000;

pub(super) struct Stork {
    feeds: HashMap<String, usize>,
}

impl Stork {
    pub(super) fn len(&self) -> usize {
        self.feeds.len()
    }

    pub(super) fn decode(
        &self,
        bytes: &[u8],
        observations: &mut Observations,
    ) -> std::result::Result<(), FrameError> {
        let message: StorkFrame = serde_json::from_slice(bytes).map_err(|_| FrameError::Invalid)?;
        for (symbol, feed) in message.data {
            let Some(&index) = self.feeds.get(symbol) else {
                continue;
            };
            let Some(signed) = parse_signed_price(&feed) else {
                observations.invalid += 1;
                continue;
            };
            observations.items.push((index, Observation::Stork(signed)));
        }
        Ok(())
    }
}

impl Subscription {
    pub(super) fn stork(
        upstream: Arc<Upstream>,
        names: Vec<&str>,
        accounts: &mut Vec<Feed>,
    ) -> Result<Self> {
        let request = json!({"type": "subscribe", "data": names}).to_string();
        let symbols = names.into_iter().map(str::to_owned).collect();
        Ok(Self {
            upstream,
            requests: vec![request],
            period: Duration::from_millis(50),
            source: Source::Stork(Stork {
                feeds: register(symbols, |_| FeedKind::Stork, accounts)?,
            }),
        })
    }
}

fn parse_signed_price(feed: &StorkPrice<'_>) -> Option<StorkSignedPrice> {
    let signed = feed.stork_signed_price.as_ref()?;
    let timestamp_ns = signed.timestamped_signature.timestamp.or(feed.timestamp)?;
    let quantized_value: i128 = signed.price.or(feed.price)?.parse().ok()?;
    // Reject values that would fail on-chain i64 quantization conversion.
    i64::try_from(quantized_value / STORK_QUANTIZATION_DIVISOR).ok()?;

    let sig = &signed.timestamped_signature.signature;
    let r = decode_hex_array::<32>(sig.r)?;
    let s = decode_hex_array::<32>(sig.s)?;
    let v = decode_u8_hex(sig.v)?;
    if v != 27 && v != 28 {
        return None;
    }
    let publisher_merkle_root = decode_hex_array::<32>(signed.publisher_merkle_root)?;
    let value_compute_alg_hash = decode_hex_array::<32>(signed.calculation_alg.checksum)?;

    Some(StorkSignedPrice {
        timestamp_ns,
        quantized_value,
        publisher_merkle_root,
        value_compute_alg_hash,
        r,
        s,
        v,
    })
}

fn decode_hex_array<const N: usize>(input: &str) -> Option<[u8; N]> {
    let hex = strip_hex_prefix(input);
    if hex.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn decode_u8_hex(input: &str) -> Option<u8> {
    if let Some(hex) = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16).ok()
    } else {
        input.parse::<u8>().ok()
    }
}

fn strip_hex_prefix(input: &str) -> &str {
    input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Deserialize)]
struct StorkFrame<'a> {
    #[serde(default, borrow)]
    data: HashMap<&'a str, StorkPrice<'a>>,
}

#[derive(Deserialize)]
struct StorkPrice<'a> {
    timestamp: Option<u64>,
    price: Option<&'a str>,
    #[serde(borrow)]
    stork_signed_price: Option<StorkSignedPayload<'a>>,
}

#[derive(Deserialize)]
struct StorkSignedPayload<'a> {
    price: Option<&'a str>,
    publisher_merkle_root: &'a str,
    #[serde(borrow)]
    calculation_alg: StorkCalcAlg<'a>,
    #[serde(borrow)]
    timestamped_signature: StorkTimestampedSig<'a>,
}

#[derive(Deserialize)]
struct StorkCalcAlg<'a> {
    checksum: &'a str,
}

#[derive(Deserialize)]
struct StorkTimestampedSig<'a> {
    timestamp: Option<u64>,
    #[serde(borrow)]
    signature: StorkSignature<'a>,
}

#[derive(Deserialize)]
struct StorkSignature<'a> {
    r: &'a str,
    s: &'a str,
    v: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_signed_stork_price_frame() {
        let frame = json!({
            "type": "prices",
            "data": {
                "BTCUSD": {
                    "timestamp": 1_722_632_569_208_762_117u64,
                    "price": "62507457175499998000000",
                    "stork_signed_price": {
                        "price": "62507457175499998000000",
                        "publisher_merkle_root": "0xe5ff773b0316059c04aa157898766731017610dcbeede7d7f169bfeaab7cc318",
                        "calculation_alg": {
                            "checksum": "9be7e9f9ed459417d96112a7467bd0b27575a2c7847195c68f805b70ce1795ba"
                        },
                        "timestamped_signature": {
                            "timestamp": 1_722_632_569_208_762_117u64,
                            "signature": {
                                "r": "0xb9b3c9f80a355bd0cd6f609fff4a4b15fa4e3b4632adabb74c020f5bcd240741",
                                "s": "0x16fab526529ac795108d201832cff8c2d2b1c710da6711fe9f7ab288a7149758",
                                "v": "0x1c"
                            }
                        }
                    }
                }
            }
        })
        .to_string();

        let stork = Stork {
            feeds: HashMap::from([("BTCUSD".to_owned(), 0)]),
        };
        let mut obs = Observations {
            items: Vec::new(),
            invalid: 0,
        };
        stork.decode(frame.as_bytes(), &mut obs).unwrap();
        assert_eq!(obs.invalid, 0);
        assert_eq!(obs.items.len(), 1);
        match &obs.items[0].1 {
            Observation::Stork(update) => {
                assert_eq!(update.timestamp_ns, 1_722_632_569_208_762_117);
                assert_eq!(update.quantized_value, 62_507_457_175_499_998_000_000);
                assert_eq!(update.v, 28);
            }
            _ => panic!("expected Stork observation"),
        }
    }
}
