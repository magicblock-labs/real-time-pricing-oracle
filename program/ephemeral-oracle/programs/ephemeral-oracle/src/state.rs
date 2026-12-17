use anchor_lang::prelude::{borsh::BorshSchema, *};
use pyth_solana_receiver_sdk::price_update::{PriceFeedMessage, PriceUpdateV2, VerificationLevel};

use crate::{OracleError, ID};

pub(crate) const SEED_PREFIX: &[u8] = b"price_feed";
pub(crate) const PYTH_PROVIDER_SEED: &[u8] = b"pyth-lazer";
pub(crate) const STORK_PROVIDER_SEED: &[u8] = b"stork-oracle";
pub(crate) const MAX_FUTURE_DRIFT_SECS: i64 = 60;
pub(crate) const STORK_QUANTIZATION_DIVISOR: i128 = 1_000_000;

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct PythFeedTarget {
    pub feed_id: u32,
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct StorkFeedUpdate {
    pub symbol: String,
    pub bump: u8,
    pub timestamp_ns: u64,
    pub quantized_value: i128,
    pub publisher_merkle_root: [u8; 32],
    pub value_compute_alg_hash: [u8; 32],
    pub r: [u8; 32],
    pub s: [u8; 32],
    pub v: u8,
}

#[account]
#[derive(BorshSchema)]
pub struct PriceUpdateV3 {
    pub write_authority: Pubkey,
    pub verification_level: VerificationLevel,
    pub price_message: PriceFeedMessage,
    pub posted_slot: u64,
}

impl PriceUpdateV3 {
    pub const SPACE: usize = 8 + core::mem::size_of::<Self>();
    pub const PUBLISH_TIME_MS_OFFSET: usize = 133;
    pub const EXTENDED_LEN: usize = Self::PUBLISH_TIME_MS_OFFSET + core::mem::size_of::<i64>();

    pub(crate) fn initialize(
        &mut self,
        authority: Pubkey,
        feed_id: [u8; 32],
        exponent: i32,
        time: i64,
    ) {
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
            prev_publish_time: time,
            publish_time: time,
        };
    }

    pub(crate) fn receiver_update(&self) -> PriceUpdateV2 {
        PriceUpdateV2 {
            write_authority: self.write_authority,
            verification_level: self.verification_level,
            price_message: self.price_message,
            posted_slot: self.posted_slot,
        }
    }

    pub(crate) fn apply(&mut self, slot: u64, publish_time: i64, price: i64) {
        self.posted_slot = slot;
        self.verification_level = VerificationLevel::Full;
        self.price_message = PriceFeedMessage {
            prev_publish_time: self.price_message.publish_time,
            price,
            publish_time,
            ..self.price_message
        };
    }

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

pub(crate) fn apply_verified_update<'info>(
    account: &'info AccountInfo<'info>,
    clock: &Clock,
    timestamp_ns: u64,
    price: i64,
) -> Result<()> {
    let time_sec = (timestamp_ns / 1_000_000_000) as i64;
    let time_ms = (timestamp_ns / 1_000_000) as i64;
    require!(
        time_sec <= clock.unix_timestamp.saturating_add(MAX_FUTURE_DRIFT_SECS),
        OracleError::TimestampInFuture
    );

    let mut feed = Account::<PriceUpdateV3>::try_from(account)?;
    let data_len = {
        let data = account.try_borrow_data()?;
        let should_apply = match PriceUpdateV3::read_publish_time_ms(&data) {
            Some(prev_ms) => time_ms > prev_ms,
            None => feed.posted_slot == 0 || time_sec >= feed.price_message.publish_time,
        };
        if !should_apply {
            return Ok(());
        }
        data.len()
    };

    feed.apply(clock.slot, time_sec, price);
    feed.exit(&ID)?;

    if data_len >= PriceUpdateV3::EXTENDED_LEN {
        let mut data = account.try_borrow_mut_data()?;
        data[PriceUpdateV3::PUBLISH_TIME_MS_OFFSET..PriceUpdateV3::EXTENDED_LEN]
            .copy_from_slice(&time_ms.to_le_bytes());
    }
    Ok(())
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
