mod delegation;
mod state;
mod verify;
mod wire;

use anchor_lang::{
    error::ERROR_CODE_OFFSET,
    prelude::*,
    system_program::{self, Transfer},
};
use ephemeral_rollups_sdk::anchor::ephemeral;
use pyth_solana_receiver_sdk::price_update::PriceUpdateV2;
use solana_instructions_sysvar as instructions;

pub use delegation::*;
pub use state::PriceUpdateV3;
pub use verify::{pyth::PYTH_LAZER_PROGRAM_ID, stork::STORK_PROGRAM_ID};
pub use wire::{PythBatch, PythFeedTarget, StorkFeedUpdate, PYTH_STORAGE_ID, STORK_CONFIG_ID};

use verify::{pyth, stork};
use wire::{SEED_PREFIX, UPDATE_PYTH_FEEDS, UPDATE_STORK_FEEDS};

declare_id!(wire::ORACLE_ID);

#[cfg(all(feature = "solana-security-txt", not(feature = "no-entrypoint")))]
solana_security_txt::security_txt! {
    name: "MagicBlock Ephemeral Oracle",
    project_url: "https://magicblock.xyz",
    contacts: "email:dev@magicblock.gg,twitter:@magicblock",
    policy: "https://github.com/magicblock-labs/real-time-pricing-oracle/security",
    preferred_languages: "en",
    source_code: "https://github.com/magicblock-labs/real-time-pricing-oracle"
}

#[cfg(not(feature = "test-mode"))]
const ORACLE_IDENTITY: Pubkey = pubkey!("MPUxHCpNUy3K1CSVhebAmTbcTCKVxfk9YMDcUP2ZnEA");

#[ephemeral]
#[program]
pub mod ephemeral_oracle {
    use super::*;

    /// Creates the account before any verified price has been published.
    pub fn initialize_price_feed(
        ctx: Context<InitializePriceFeed>,
        _provider: String,
        _symbol: String,
        feed_id: [u8; 32],
        exponent: i32,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        ctx.accounts
            .price_feed
            .initialize(ctx.accounts.payer.key(), feed_id, exponent);
        Ok(())
    }

    /// Expands an oracle-owned legacy account on L1. This does not resize a
    /// confined copy already present on the ER.
    pub fn resize_price_feed(
        ctx: Context<ResizePriceFeed>,
        _provider: String,
        _symbol: String,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        let accounts = ctx.accounts;
        let feed = accounts.price_feed.to_account_info();
        if feed.data_len() == PriceUpdateV3::SPACE {
            return Ok(());
        }
        require!(
            feed.data_len() == PriceUpdateV3::LEGACY_SPACE,
            OracleError::InvalidFeedSize
        );
        let rent = Rent::get()?.minimum_balance(PriceUpdateV3::SPACE);
        let top_up = rent.saturating_sub(feed.lamports());
        if top_up > 0 {
            let transfer = Transfer {
                from: accounts.payer.to_account_info(),
                to: feed.clone(),
            };
            let cpi = CpiContext::new(accounts.system_program.key(), transfer);
            system_program::transfer(cpi, top_up)?;
        }

        feed.resize(PriceUpdateV3::SPACE)?;
        let mut data = feed.try_borrow_mut_data()?;
        // The last byte of a legacy account is padding, not a stored timestamp.
        data[PriceUpdateV3::PUBLISH_TIME_MS_OFFSET..PriceUpdateV3::EXTENDED_LEN].fill(0);
        Ok(())
    }

    #[instruction(discriminator = &UPDATE_PYTH_FEEDS)]
    pub fn update_pyth_feeds<'info>(
        ctx: Context<'info, UpdatePythFeeds<'info>>,
        batch: PythBatch,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        check_batch(ctx.remaining_accounts, batch.targets.len())?;
        pyth::apply_batch(
            &ctx.accounts.pyth_storage.to_account_info(),
            &ctx.accounts.instructions_sysvar.to_account_info(),
            &batch,
            ctx.remaining_accounts,
            &Clock::get()?,
        )
    }

    #[instruction(discriminator = &UPDATE_STORK_FEEDS)]
    pub fn update_stork_feeds<'info>(
        ctx: Context<'info, UpdateStorkFeeds<'info>>,
        updates: Vec<StorkFeedUpdate>,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        let accounts = ctx.remaining_accounts;
        check_batch(accounts, updates.len())?;
        stork::apply_batch(
            &ctx.accounts.stork_config.to_account_info(),
            &updates,
            accounts,
            &Clock::get()?,
        )
    }

    pub fn delegate_price_feed(
        ctx: Context<DelegatePriceFeed>,
        provider: String,
        symbol: String,
    ) -> Result<()> {
        ctx.accounts.delegate(&provider, &symbol)
    }

    /// Schedules commit and undelegation for ordinary delegated feeds, not
    /// confined feeds that cannot be committed from the ER.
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
        // Anchor closes the validated feed on successful exit.
        ensure_oracle(&ctx.accounts.payer)
    }

    /// Demonstrates reading a feed initialized with its PDA as the receiver feed ID.
    pub fn sample(ctx: Context<Sample>) -> Result<()> {
        let feed = &ctx.accounts.price_update;
        require!(feed.posted_slot != 0, OracleError::PriceNotPublished);
        let info = feed.to_account_info();
        let data = info.try_borrow_data()?;
        let publish_time_ms = PriceUpdateV3::read_publish_time_ms(&data);
        let feed_id = feed.key().to_bytes();
        // The typed Anchor account already checked this program's discriminator and owner.
        let mut receiver_bytes = data.as_ref();
        let price_update = PriceUpdateV2::try_deserialize_unchecked(&mut receiver_bytes)?;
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
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: Account<'info, PriceUpdateV3>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UpdatePythFeeds<'info> {
    pub payer: Signer<'info>,
    /// CHECK: Verified against PYTH_STORAGE_ID, PYTH_LAZER_PROGRAM_ID, and discriminator.
    pub pyth_storage: UncheckedAccount<'info>,
    /// CHECK: Solana instructions sysvar.
    #[account(address = instructions::ID)]
    pub instructions_sysvar: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct UpdateStorkFeeds<'info> {
    pub payer: Signer<'info>,
    /// CHECK: Verified against STORK_CONFIG_ID, STORK_PROGRAM_ID, and discriminator.
    pub stork_config: UncheckedAccount<'info>,
}

#[derive(Accounts)]
#[instruction(provider: String, symbol: String)]
pub struct ClosePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        mut,
        close = payer,
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: Account<'info, PriceUpdateV3>,
}

#[derive(Accounts)]
pub struct Sample<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub price_update: Account<'info, PriceUpdateV3>,
}

fn check_batch(accounts: &[AccountInfo], count: usize) -> Result<()> {
    require!(
        count != 0 && accounts.len() == count,
        OracleError::InvalidBatch
    );
    // Canonical ordering also prevents writing the same account twice in a batch.
    let strictly_sorted = accounts.windows(2).all(|pair| pair[0].key < pair[1].key);
    require!(strictly_sorted, OracleError::InvalidBatch);
    Ok(())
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
    #[msg("Price cannot be represented at the feed's precision")]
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
    #[msg("Unexpected price feed account size")]
    InvalidFeedSize,
    #[msg("No price has been published for this feed")]
    PriceNotPublished,
}

// These codes let the publisher distinguish rejected observations from batch failures.
const _: () = {
    assert!(
        ERROR_CODE_OFFSET + OracleError::PriceOutOfRange as u32 == wire::PRICE_OUT_OF_RANGE_ERROR
    );
    assert!(
        ERROR_CODE_OFFSET + OracleError::InvalidSignature as u32 == wire::INVALID_SIGNATURE_ERROR
    );
    assert!(
        ERROR_CODE_OFFSET + OracleError::UntrustedSigner as u32 == wire::UNTRUSTED_SIGNER_ERROR
    );
};
