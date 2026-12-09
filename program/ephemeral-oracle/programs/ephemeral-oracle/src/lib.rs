mod delegation;
mod state;

use anchor_lang::prelude::*;
use ephemeral_rollups_sdk::{anchor::ephemeral, utils::close_pda};

pub use delegation::*;
pub use state::PriceUpdateV3;

use state::{publish_time, FeedUpdate, UpdateData, SEED_PREFIX};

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

    pub fn update_price_feed(
        ctx: Context<UpdatePriceFeed>,
        _provider: String,
        update_data: UpdateData,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;

        let value = update_data.temporal_numeric_value;
        let price = i64::try_from(value.quantized_value)
            .map_err(|_| error!(OracleError::PriceOutOfRange))?;
        // The legacy writer did not enforce a timestamp watermark.
        ctx.accounts
            .price_feed
            .apply(Clock::get()?.slot, publish_time(value.timestamp_ns), price);
        Ok(())
    }

    /// Atomically apply rows paired with writable feed PDAs in ascending address order.
    pub fn update_price_feeds<'info>(
        ctx: Context<'info, UpdatePriceFeeds<'info>>,
        updates: Vec<FeedUpdate>,
    ) -> Result<()> {
        ensure_oracle(&ctx.accounts.payer)?;
        let accounts = ctx.remaining_accounts;
        require!(
            !updates.is_empty() && updates.len() == accounts.len(),
            OracleError::InvalidBatch
        );
        let slot = Clock::get()?.slot;
        let mut previous = None;
        for (update, account) in updates.iter().zip(accounts) {
            // A strict order rejects duplicate writable accounts without a set.
            require!(previous < Some(account.key), OracleError::InvalidBatch);
            previous = Some(account.key);
            update.apply_to(account, slot)?;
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
#[instruction(provider: String, update_data: UpdateData)]
pub struct UpdatePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        mut,
        seeds = [SEED_PREFIX, provider.as_bytes(), update_data.symbol.as_bytes()],
        bump
    )]
    pub price_feed: Account<'info, PriceUpdateV3>,
}

#[derive(Accounts)]
pub struct UpdatePriceFeeds<'info> {
    pub payer: Signer<'info>,
}

#[derive(Accounts)]
#[instruction(provider: String, symbol: String)]
pub struct ClosePriceFeed<'info> {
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

fn ensure_oracle(payer: &Signer) -> Result<()> {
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
}
