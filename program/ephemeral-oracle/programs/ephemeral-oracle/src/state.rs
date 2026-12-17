use anchor_lang::prelude::{borsh::BorshSchema, *};

use crate::{
    wire::{FEED_DISCRIMINATOR, MAX_FUTURE_DRIFT_SECS, SEED_PREFIX},
    OracleError, ID,
};

use pyth_solana_receiver_sdk::price_update::{PriceFeedMessage, VerificationLevel};

/// The fixed receiver-compatible prefix shared by existing ER price feeds.
/// The optional millisecond timestamp is stored after this serialized struct.
#[account(discriminator = &FEED_DISCRIMINATOR)]
#[derive(BorshSchema)]
pub struct PriceUpdateV3 {
    pub write_authority: Pubkey,
    pub verification_level: VerificationLevel,
    pub price_message: PriceFeedMessage,
    pub posted_slot: u64,
}

impl PriceUpdateV3 {
    pub const SPACE: usize = 144;
    pub(crate) const LEGACY_SPACE: usize = 134;
    // Includes the discriminator and the one-byte Full verification level.
    pub const PUBLISH_TIME_MS_OFFSET: usize = 133;
    pub const EXTENDED_LEN: usize = Self::PUBLISH_TIME_MS_OFFSET + core::mem::size_of::<i64>();

    pub(crate) fn initialize(&mut self, authority: Pubkey, feed_id: [u8; 32], exponent: i32) {
        self.write_authority = authority;
        self.posted_slot = 0;
        self.verification_level = VerificationLevel::Full;
        self.price_message = PriceFeedMessage {
            feed_id,
            ema_conf: 0,
            ema_price: 0,
            price: 0,
            conf: 0,
            exponent,
            // An empty account must not look like a fresh, verified zero price.
            prev_publish_time: 0,
            publish_time: 0,
        };
    }

    fn apply(&mut self, slot: u64, publish_time: i64, price: i64, exponent: i32) {
        self.posted_slot = slot;
        self.verification_level = VerificationLevel::Full;
        self.price_message = PriceFeedMessage {
            prev_publish_time: self.price_message.publish_time,
            price,
            publish_time,
            exponent,
            ..self.price_message
        };
    }

    /// Returns the subsecond watermark, if the feed has a populated trailer.
    pub fn read_publish_time_ms(data: &[u8]) -> Option<i64> {
        let slice: [u8; 8] = data
            .get(Self::PUBLISH_TIME_MS_OFFSET..Self::EXTENDED_LEN)?
            .try_into()
            .ok()?;
        let ms = i64::from_le_bytes(slice);
        (ms > 0).then_some(ms)
    }
}

pub(crate) fn verify_feed_pda(
    account: &AccountInfo,
    provider_seed: &[u8],
    symbol: &[u8],
    bump: u8,
) -> Result<()> {
    require!(account.is_writable, OracleError::InvalidBatch);
    require!(
        !symbol.is_empty() && symbol.len() <= 32,
        OracleError::InvalidBatch
    );
    let expected =
        Pubkey::create_program_address(&[SEED_PREFIX, provider_seed, symbol, &[bump]], &ID)
            .map_err(|_| error!(OracleError::InvalidBatch))?;
    require_keys_eq!(expected, account.key(), OracleError::InvalidBatch);
    Ok(())
}

/// A provider value before conversion to the feed account's decimal scale.
pub(crate) struct SourcePrice {
    pub timestamp_ns: u64,
    pub mantissa: i128,
    pub scale: SourceScale,
}

pub(crate) enum SourceScale {
    Pyth(i32),
    Stork,
}

pub(crate) fn apply_verified_update<'info>(
    account: &'info AccountInfo<'info>,
    clock: &Clock,
    source: SourcePrice,
) -> Result<()> {
    require!(source.timestamp_ns != 0, OracleError::InvalidPayload);
    let time_sec = (source.timestamp_ns / 1_000_000_000) as i64;
    let time_ms = (source.timestamp_ns / 1_000_000) as i64;
    let latest_allowed = clock
        .unix_timestamp
        .saturating_add(MAX_FUTURE_DRIFT_SECS as i64);
    require!(time_sec <= latest_allowed, OracleError::TimestampInFuture);

    let mut feed = Account::<PriceUpdateV3>::try_from(account)?;
    let (data_len, previous_ms) = {
        let data = account.try_borrow_data()?;
        (data.len(), PriceUpdateV3::read_publish_time_ms(&data))
    };
    let stale = match previous_ms {
        Some(previous_ms) => time_ms <= previous_ms,
        None => {
            // Second-precision feeds accept same-second updates. An unsigned
            // watermark beyond the allowed window must not block signed writes.
            let previous_sec = feed.price_message.publish_time;
            feed.posted_slot != 0 && previous_sec <= latest_allowed && time_sec < previous_sec
        }
    };
    if stale {
        return Ok(());
    }

    let stored_decimals = feed.price_message.exponent;
    let (source_decimals, decimals) = match source.scale {
        SourceScale::Pyth(decimals) => (decimals, stored_decimals),
        // The legacy Stork writer already emitted 12-decimal prices for these
        // accounts. Ordinary SOL/USD prices do not fit in an i64 at scale 18.
        SourceScale::Stork if stored_decimals == 18 => (18, 12),
        SourceScale::Stork => (18, stored_decimals),
    };
    let price = scale_price(source.mantissa, source_decimals, decimals)
        .ok_or_else(|| error!(OracleError::PriceOutOfRange))?;
    feed.apply(clock.slot, time_sec, price, decimals);
    feed.exit(&ID)?;

    if data_len >= PriceUpdateV3::EXTENDED_LEN {
        let mut data = account.try_borrow_mut_data()?;
        data[PriceUpdateV3::PUBLISH_TIME_MS_OFFSET..PriceUpdateV3::EXTENDED_LEN]
            .copy_from_slice(&time_ms.to_le_bytes());
    }
    Ok(())
}

fn scale_price(mantissa: i128, from: i32, to: i32) -> Option<i64> {
    let shift = to.checked_sub(from)?;
    let factor = 10i128.checked_pow(shift.unsigned_abs())?;
    let scaled = if shift < 0 {
        mantissa / factor
    } else {
        mantissa.checked_mul(factor)?
    };
    if scaled == 0 && mantissa != 0 {
        // Rounding away a nonzero observation would publish a false zero.
        return None;
    }
    i64::try_from(scaled).ok()
}

pub(crate) fn format_u32(mut value: u32, buf: &mut [u8; 10]) -> &[u8] {
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            return &buf[idx..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_and_extended_len_invariants() {
        assert_eq!(PriceUpdateV3::SPACE, 144);
        assert_eq!(PriceUpdateV3::PUBLISH_TIME_MS_OFFSET, 133);
        assert_eq!(PriceUpdateV3::EXTENDED_LEN, 141);
        assert!(PriceUpdateV3::EXTENDED_LEN <= PriceUpdateV3::SPACE);
    }

    #[test]
    fn formats_u32_feed_ids_without_alloc() {
        let mut buf = [0u8; 10];
        assert_eq!(format_u32(0, &mut buf), b"0");
        assert_eq!(format_u32(6, &mut buf), b"6");
        assert_eq!(format_u32(3418, &mut buf), b"3418");
        assert_eq!(format_u32(u32::MAX, &mut buf), b"4294967295");
    }
}
