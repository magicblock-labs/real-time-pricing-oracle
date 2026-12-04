use anchor_lang::prelude::{borsh::BorshSchema, *};
use pyth_solana_receiver_sdk::price_update::{PriceFeedMessage, PriceUpdateV2, VerificationLevel};

use crate::{OracleError, ID};

pub(crate) const SEED_PREFIX: &[u8] = b"price_feed";

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Default, Debug)]
pub struct TemporalNumericValue {
    pub timestamp_ns: u64,
    pub quantized_value: i128,
}

/// Wire format used by existing single-feed publishers.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug)]
pub struct UpdateData {
    pub symbol: String,
    pub id: [u8; 32],
    pub temporal_numeric_value: TemporalNumericValue,
    pub publisher_merkle_root: [u8; 32],
    pub value_compute_alg_hash: [u8; 32],
    pub r: [u8; 32],
    pub s: [u8; 32],
    pub v: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub enum Provider {
    Pyth,
    Stork,
}

impl Provider {
    pub fn seed(&self) -> &'static [u8] {
        match self {
            Self::Pyth => b"pyth-lazer",
            Self::Stork => b"stork-oracle",
        }
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct FeedUpdate {
    pub provider: Provider,
    pub symbol: String,
    pub timestamp_ns: u64,
    pub price: i64,
}

impl FeedUpdate {
    pub(crate) fn apply_to<'info>(
        &self,
        account: &'info AccountInfo<'info>,
        slot: u64,
    ) -> Result<()> {
        require!(account.is_writable, OracleError::InvalidBatch);
        require!(self.symbol.len() <= 32, OracleError::InvalidBatch);
        let (expected, _) = Pubkey::find_program_address(
            &[SEED_PREFIX, self.provider.seed(), self.symbol.as_bytes()],
            &ID,
        );
        require_keys_eq!(expected, account.key(), OracleError::InvalidBatch);

        let mut feed = Account::<PriceUpdateV3>::try_from(account)?;
        let time = publish_time(self.timestamp_ns);
        // The account stores seconds; equal-second updates must still be accepted.
        if time >= feed.price_message.publish_time {
            feed.apply(slot, time, self.price);
            feed.exit(&ID)?;
        }
        Ok(())
    }
}

/// Existing ER feed bytes use the Pyth receiver field layout under an oracle discriminator.
#[account]
#[derive(BorshSchema)]
pub struct PriceUpdateV3 {
    pub write_authority: Pubkey,
    pub verification_level: VerificationLevel,
    pub price_message: PriceFeedMessage,
    pub posted_slot: u64,
}

impl PriceUpdateV3 {
    // Preserve the original allocation, including padding after the Borsh payload.
    pub(crate) const SPACE: usize = 8 + core::mem::size_of::<Self>();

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
}

pub(crate) fn publish_time(timestamp_ns: u64) -> i64 {
    (timestamp_ns / 1_000_000_000) as i64
}
