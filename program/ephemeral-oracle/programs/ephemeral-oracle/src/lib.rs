mod delegation;
mod state;
mod verify;

use anchor_lang::prelude::*;
use ephemeral_rollups_sdk::{anchor::ephemeral, utils::close_pda};
use solana_instructions_sysvar as instructions;

pub use delegation::*;
pub use state::{PriceUpdateV3, PythFeedTarget, StorkFeedUpdate};
pub use verify::{PYTH_LAZER_PROGRAM_ID, PYTH_STORAGE_ID, STORK_CONFIG_ID, STORK_PROGRAM_ID};

use state::{
    apply_verified_update, format_u32, verify_feed_pda, PYTH_PROVIDER_SEED, SEED_PREFIX,
    STORK_PROVIDER_SEED, STORK_QUANTIZATION_DIVISOR,
};
use verify::{read_stork_evm_pubkey, verify_pyth_messages, verify_stork_evm_signature};

declare_id!("PriCems5tHihc6UDXDjzjeawomAwBduWMGAi8ZUjppd");

#[cfg(not(feature = "test-mode"))]
const ORACLE_IDENTITY: Pubkey = pubkey!("MPUxHCpNUy3K1CSVhebAmTbcTCKVxfk9YMDcUP2ZnEA");

#[ephemeral]
#[program]
pub mod ephemeral_oracle {
    use super::*;

    pub fn initialize_price_feed(
        ctx: Context<InitializePriceFeed>,
        _provider: String,
        _symbol: String,
        feed_id: [u8; 32],
        exponent: i32,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        ctx.accounts.price_feed.initialize(
            ctx.accounts.payer.key(),
            feed_id,
            exponent,
            Clock::get()?.unix_timestamp,
        );
        Ok(())
    }

    /// Expands a legacy 134-byte feed account to `PriceUpdateV3::SPACE` (144 bytes) on base layer
    /// so it can store the trailing millisecond source timestamp (`bytes 133..141`) in-place.
    pub fn resize_price_feed(
        ctx: Context<ResizePriceFeed>,
        _provider: String,
        _symbol: String,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        let info = ctx.accounts.price_feed.to_account_info();
        let mut data = info.try_borrow_mut_data()?;
        // If expanded from a 134-byte account, upper 7 bytes of `133..141` are zero; clear byte 133 too.
        if data[PriceUpdateV3::PUBLISH_TIME_MS_OFFSET + 1..PriceUpdateV3::EXTENDED_LEN] == [0u8; 7]
        {
            data[PriceUpdateV3::PUBLISH_TIME_MS_OFFSET] = 0;
        }
        Ok(())
    }

    /// Atomically verifies Pyth Lazer Ed25519 signatures via the preceding `Ed25519` precompile
    /// instruction against Pyth's read-only `Storage` account and updates the paired writable
    /// feed PDAs in ascending address order.
    pub fn update_pyth_feeds<'info>(
        ctx: Context<'info, UpdatePythFeeds<'info>>,
        messages: Vec<Vec<u8>>,
        targets: Vec<PythFeedTarget>,
        ed25519_instruction_index: u16,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        let accounts = ctx.remaining_accounts;
        require!(
            !targets.is_empty() && targets.len() == accounts.len(),
            OracleError::InvalidBatch
        );

        let clock = Clock::get()?;
        let mut observations = verify_pyth_messages(
            &ctx.accounts.pyth_storage.to_account_info(),
            &ctx.accounts.instructions_sysvar.to_account_info(),
            &messages,
            ed25519_instruction_index,
            clock.unix_timestamp,
        )?;
        // Sort by (feed_id, timestamp_us) so duplicate feed IDs across messages pick the newest.
        observations.sort_unstable_by_key(|obs| (obs.feed_id, obs.timestamp_us));

        let mut previous = None;
        let mut id_buf = [0u8; 10];
        for (target, account) in targets.iter().zip(accounts) {
            require!(previous < Some(account.key), OracleError::InvalidBatch);
            previous = Some(account.key);

            let symbol = format_u32(target.feed_id, &mut id_buf);
            verify_feed_pda(account, PYTH_PROVIDER_SEED, symbol, target.bump)?;

            // Pick the highest timestamp observation for `target.feed_id`.
            let upper = observations.partition_point(|obs| obs.feed_id <= target.feed_id);
            let obs = upper
                .checked_sub(1)
                .and_then(|idx| observations.get(idx))
                .filter(|obs| obs.feed_id == target.feed_id)
                .ok_or_else(|| error!(OracleError::InvalidBatch))?;

            let timestamp_ns = obs
                .timestamp_us
                .checked_mul(1_000)
                .ok_or_else(|| error!(OracleError::InvalidPayload))?;
            apply_verified_update(account, &clock, timestamp_ns, obs.price)?;
        }
        Ok(())
    }

    /// Atomically verifies Stork secp256k1 signatures against Stork's read-only `stork_config`
    /// account and updates the paired writable feed PDAs in ascending address order.
    pub fn update_stork_feeds<'info>(
        ctx: Context<'info, UpdateStorkFeeds<'info>>,
        updates: Vec<StorkFeedUpdate>,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        let accounts = ctx.remaining_accounts;
        require!(
            !updates.is_empty() && updates.len() == accounts.len(),
            OracleError::InvalidBatch
        );

        let stork_evm_pubkey = read_stork_evm_pubkey(&ctx.accounts.stork_config.to_account_info())?;
        let clock = Clock::get()?;
        let mut previous = None;
        for (update, account) in updates.iter().zip(accounts) {
            require!(previous < Some(account.key), OracleError::InvalidBatch);
            previous = Some(account.key);

            verify_feed_pda(
                account,
                STORK_PROVIDER_SEED,
                update.symbol.as_bytes(),
                update.bump,
            )?;
            verify_stork_evm_signature(
                &stork_evm_pubkey,
                &update.symbol,
                update.timestamp_ns,
                update.quantized_value,
                &update.publisher_merkle_root,
                &update.value_compute_alg_hash,
                &update.r,
                &update.s,
                update.v,
            )?;

            let price = i64::try_from(update.quantized_value / STORK_QUANTIZATION_DIVISOR)
                .map_err(|_| error!(OracleError::PriceOutOfRange))?;
            apply_verified_update(account, &clock, update.timestamp_ns, price)?;
        }
        Ok(())
    }

    pub fn delegate_price_feed(
        ctx: Context<DelegatePriceFeed>,
        provider: String,
        symbol: String,
    ) -> Result<()> {
        ctx.accounts.delegate(&ctx.bumps, &provider, &symbol)
    }

    pub fn undelegate_price_feed(
        ctx: Context<UndelegatePriceFeed>,
        _provider: String,
        _symbol: String,
    ) -> Result<()> {
        ctx.accounts.undelegate()
    }

    pub fn close_price_feed(
        ctx: Context<ClosePriceFeed>,
        _provider: String,
        _symbol: String,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        close_pda(
            &ctx.accounts.price_feed,
            &ctx.accounts.payer.to_account_info(),
        )?;
        Ok(())
    }

    pub fn sample(ctx: Context<Sample>) -> Result<()> {
        let feed = &ctx.accounts.price_update;
        let feed_info = feed.to_account_info();
        let publish_time_ms = {
            let data = feed_info.try_borrow_data()?;
            PriceUpdateV3::read_publish_time_ms(&data)
        };
        // This example uses feeds initialized with the PDA address as the feed ID.
        let feed_id = feed.key().to_bytes();
        let price_update = feed.receiver_update();
        let price = price_update.get_price_no_older_than(&Clock::get()?, 60, &feed_id)?;

        msg!(
            "The price is ({} ± {}) * 10^(-{})",
            price.price,
            price.conf,
            price.exponent
        );
        msg!(
            "The price is: {}",
            price.price as f64 * 10_f64.powf(-f64::from(price.exponent))
        );
        msg!("Slot: {}", price_update.posted_slot);
        msg!("Publish time ms: {:?}", publish_time_ms);
        msg!("Message: {:?}", price_update.price_message);

        Ok(())
    }
}

/* -------------------- Accounts -------------------- */

#[derive(Accounts)]
#[instruction(provider: String, symbol: String, feed_id: [u8; 32], exponent: i32)]
pub struct InitializePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        init,
        payer = payer,
        space = PriceUpdateV3::SPACE,
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: Account<'info, PriceUpdateV3>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(provider: String, symbol: String)]
pub struct ResizePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        mut,
        realloc = PriceUpdateV3::SPACE,
        realloc::payer = payer,
        realloc::zero = true,
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: Account<'info, PriceUpdateV3>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UpdatePythFeeds<'info> {
    pub payer: Signer<'info>,
    /// CHECK: Verified in handler for official Pyth Lazer Storage address, owner, and discriminator.
    pub pyth_storage: UncheckedAccount<'info>,
    /// CHECK: Solana Instructions sysvar.
    #[account(address = instructions::ID)]
    pub instructions_sysvar: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct UpdateStorkFeeds<'info> {
    pub payer: Signer<'info>,
    /// CHECK: Verified in handler for official Stork Config address, owner, and discriminator.
    pub stork_config: UncheckedAccount<'info>,
}

#[derive(Accounts)]
#[instruction(provider: String, symbol: String)]
pub struct ClosePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: PDA to close
    #[account(
        mut,
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct Sample<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub price_update: Account<'info, PriceUpdateV3>,
}

fn ensure_oracle(
    #[cfg_attr(feature = "test-mode", allow(unused_variables))] payer: &Signer,
) -> Result<()> {
    #[cfg(not(feature = "test-mode"))]
    require_keys_eq!(payer.key(), ORACLE_IDENTITY, OracleError::Unauthorized);
    Ok(())
}

#[error_code]
pub enum OracleError {
    #[msg("Unauthorized")]
    Unauthorized,
    #[msg("Price is outside the account's i64 range")]
    PriceOutOfRange,
    #[msg("Invalid price feed batch")]
    InvalidBatch,
    #[msg("Invalid oracle signature")]
    InvalidSignature,
    #[msg("Untrusted or expired oracle signer")]
    UntrustedSigner,
    #[msg("Invalid oracle payload")]
    InvalidPayload,
    #[msg("Invalid upstream oracle config account")]
    InvalidOracleConfig,
    #[msg("Source timestamp is too far in the future")]
    TimestampInFuture,
}
