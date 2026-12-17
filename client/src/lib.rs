#![doc = include_str!("../README.md")]
#![no_std]
#![forbid(unsafe_code)]

/// The oracle program, `PriCems5tHihc6UDXDjzjeawomAwBduWMGAi8ZUjppd`.
pub const PROGRAM_ID: [u8; 32] = [
    5, 218, 252, 72, 156, 177, 13, 59, 4, 178, 86, 42, 121, 202, 127, 199, 135, 199, 242, 98, 32,
    175, 163, 61, 134, 254, 228, 82, 83, 10, 52, 230,
];

/// The first bytes of every price feed account.
pub const DISCRIMINATOR: [u8; 8] = [234, 161, 14, 36, 172, 239, 15, 232];

// Field offsets. Up to the trailing millisecond timestamp, a feed is laid out
// like a Pyth receiver `PriceUpdateV2`.
const VERIFICATION_LEVEL: usize = 40;
const PRICE: usize = 73;
const DECIMALS: usize = 89;
const PUBLISH_TIME: usize = 93;
const POSTED_SLOT: usize = 125;
const PUBLISH_TIME_MS: usize = 133;

/// The only verification level the oracle writes. Any other level is one byte
/// longer and would shift every field after it.
const FULL: u8 = 1;

/// The latest price published to a feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Price {
    /// The integer price. The real value is `price / 10^decimals`.
    pub price: i64,
    /// The decimal places in `price`, stored in the account as `exponent`.
    pub decimals: i32,
    /// When the source published the price, in Unix milliseconds. Feeds that
    /// predate millisecond timestamps report whole seconds.
    pub publish_time_ms: i64,
    /// The slot in which the oracle wrote the price.
    pub posted_slot: u64,
}

impl Price {
    /// Reads the latest price from a feed account's owner and data.
    ///
    /// Returns `None` unless the oracle program owns the account, the data is
    /// a price feed, and a price has been published to it.
    pub fn from_account(owner: &[u8; 32], data: &[u8]) -> Option<Self> {
        if owner != &PROGRAM_ID || !is_feed(data) {
            return None;
        }
        let posted_slot = u64::from_le_bytes(field(data, POSTED_SLOT)?);
        if posted_slot == 0 {
            // A new feed holds a zero price until its first update.
            return None;
        }
        let publish_time = i64::from_le_bytes(field(data, PUBLISH_TIME)?);
        Some(Self {
            price: i64::from_le_bytes(field(data, PRICE)?),
            decimals: i32::from_le_bytes(field(data, DECIMALS)?),
            publish_time_ms: publish_time_ms(data)
                .unwrap_or_else(|| publish_time.saturating_mul(1000)),
            posted_slot,
        })
    }
}

/// Reads the millisecond publish time from a feed account's data, for code
/// that already reads the rest of the feed as a Pyth `PriceUpdateV2`.
///
/// Returns `None` if the data is not a price feed or the feed has no
/// millisecond timestamp, as on feeds created before they existed.
pub fn publish_time_ms(data: &[u8]) -> Option<i64> {
    if !is_feed(data) {
        return None;
    }
    field(data, PUBLISH_TIME_MS)
        .map(i64::from_le_bytes)
        .filter(|&ms| ms > 0)
}

fn is_feed(data: &[u8]) -> bool {
    data.starts_with(&DISCRIMINATOR) && data.get(VERIFICATION_LEVEL) == Some(&FULL)
}

fn field<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..offset + N)?.try_into().ok()
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    const PRICE_AT_SECONDS: Price = Price {
        price: 15_000_000_000,
        decimals: 8,
        publish_time_ms: 1_700_000_000_000,
        posted_slot: 42,
    };

    /// A feed, field by field, published 123 ms after `PRICE_AT_SECONDS`.
    fn feed() -> Vec<u8> {
        let fields: [&[u8]; 14] = [
            &DISCRIMINATOR,
            &[1; 32],                             // write_authority
            &[FULL],                              // verification_level
            &[2; 32],                             // feed_id
            &15_000_000_000_i64.to_le_bytes(),    // price
            &3_u64.to_le_bytes(),                 // conf
            &8_i32.to_le_bytes(),                 // exponent
            &1_700_000_000_i64.to_le_bytes(),     // publish_time
            &4_i64.to_le_bytes(),                 // prev_publish_time
            &5_i64.to_le_bytes(),                 // ema_price
            &6_u64.to_le_bytes(),                 // ema_conf
            &42_u64.to_le_bytes(),                // posted_slot
            &1_700_000_000_123_i64.to_le_bytes(), // publish_time_ms
            &[0; 3],                              // padding
        ];
        fields.concat()
    }

    #[test]
    fn reads_the_millisecond_publish_time() {
        let price = Price {
            publish_time_ms: 1_700_000_000_123,
            ..PRICE_AT_SECONDS
        };
        assert_eq!(Price::from_account(&PROGRAM_ID, &feed()), Some(price));
        assert_eq!(publish_time_ms(&feed()), Some(1_700_000_000_123));
    }

    #[test]
    fn reports_whole_seconds_without_a_millisecond_timestamp() {
        // A 134-byte legacy feed ends in one byte of padding.
        let mut legacy = feed();
        legacy[PUBLISH_TIME_MS] = 85;
        assert_eq!(
            Price::from_account(&PROGRAM_ID, &legacy[..134]),
            Some(PRICE_AT_SECONDS)
        );
        assert_eq!(publish_time_ms(&legacy[..134]), None);

        // A resized feed has an empty trailer until its next update.
        let mut resized = feed();
        resized[PUBLISH_TIME_MS..].fill(0);
        assert_eq!(
            Price::from_account(&PROGRAM_ID, &resized),
            Some(PRICE_AT_SECONDS)
        );
        assert_eq!(publish_time_ms(&resized), None);
    }

    #[test]
    fn rejects_accounts_the_oracle_does_not_own() {
        assert_eq!(Price::from_account(&[0; 32], &feed()), None);
    }

    #[test]
    fn rejects_data_that_is_not_a_price_feed() {
        let mut other_account = feed();
        other_account[0] ^= 1;
        assert_eq!(Price::from_account(&PROGRAM_ID, &other_account), None);
        assert_eq!(publish_time_ms(&other_account), None);

        let mut partially_verified = feed();
        partially_verified[VERIFICATION_LEVEL] = 0;
        assert_eq!(Price::from_account(&PROGRAM_ID, &partially_verified), None);
        assert_eq!(publish_time_ms(&partially_verified), None);

        for len in [0, DISCRIMINATOR.len(), PUBLISH_TIME_MS - 1] {
            assert_eq!(Price::from_account(&PROGRAM_ID, &feed()[..len]), None);
        }
    }

    #[test]
    fn rejects_a_feed_with_no_published_price() {
        let mut unpublished = feed();
        unpublished[POSTED_SLOT..][..8].fill(0);
        assert_eq!(Price::from_account(&PROGRAM_ID, &unpublished), None);
    }
}
