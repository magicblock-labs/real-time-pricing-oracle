use std::{collections::HashMap, sync::Arc, time::Duration};

use bigdecimal::{BigDecimal, ToPrimitive};
use serde::Deserialize;
use serde_json::json;

use super::{register, Feed, FrameError, Observations, Provider, Source, Subscription, Upstream};
use crate::Result;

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
            // Keep the quantization used by the existing Stork feed accounts.
            let price = feed.price.and_then(|value| {
                let value = value.parse::<BigDecimal>().ok()?;
                (value / 1_000_000i64).to_i64()
            });
            observations.push(index, feed.timestamp, price);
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
            request,
            period: Duration::from_millis(50),
            source: Source::Stork(Stork {
                feeds: register(Provider::Stork, symbols, accounts)?,
            }),
        })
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
}
