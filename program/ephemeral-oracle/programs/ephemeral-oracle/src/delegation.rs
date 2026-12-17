use anchor_lang::{prelude::*, solana_program::system_program};
use ephemeral_rollups_sdk::{
    anchor::commit,
    cpi::{delegate_account_with_any_validator, DelegateAccounts, DelegateConfig},
    ephem::commit_and_undelegate_accounts,
};

use crate::{ensure_oracle, state::SEED_PREFIX};

#[derive(Accounts)]
#[instruction(provider: String, symbol: String)]
pub struct DelegatePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: delegated PDA
    #[account(
        mut,
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: UncheckedAccount<'info>,
    /// CHECK: delegation buffer PDA
    #[account(
        mut,
        seeds = [b"buffer", price_feed.key().as_ref()],
        bump,
        seeds::program = crate::id()
    )]
    pub buffer_price_feed: UncheckedAccount<'info>,
    /// CHECK: delegation record PDA
    #[account(
        mut,
        seeds = [b"delegation", price_feed.key().as_ref()],
        bump,
        seeds::program = delegation_program.key()
    )]
    pub delegation_record_price_feed: UncheckedAccount<'info>,
    /// CHECK: delegation metadata PDA
    #[account(
        mut,
        seeds = [b"delegation-metadata", price_feed.key().as_ref()],
        bump,
        seeds::program = delegation_program.key()
    )]
    pub delegation_metadata_price_feed: UncheckedAccount<'info>,
    /// CHECK: owner program
    #[account(address = crate::id())]
    pub owner_program: UncheckedAccount<'info>,
    /// CHECK: delegation program
    #[account(address = ephemeral_rollups_sdk::id())]
    pub delegation_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[commit]
#[derive(Accounts)]
#[instruction(provider: String, symbol: String)]
pub struct UndelegatePriceFeed<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: undelegated PDA
    #[account(
        mut,
        seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
        bump
    )]
    pub price_feed: UncheckedAccount<'info>,
}

impl DelegatePriceFeed<'_> {
    pub(crate) fn delegate(&self, provider: &str, symbol: &str) -> Result<()> {
        ensure_oracle(&self.payer)?;
        delegate_account_with_any_validator(
            DelegateAccounts {
                payer: &self.payer.to_account_info(),
                pda: &self.price_feed.to_account_info(),
                owner_program: &self.owner_program.to_account_info(),
                buffer: &self.buffer_price_feed.to_account_info(),
                delegation_record: &self.delegation_record_price_feed.to_account_info(),
                delegation_metadata: &self.delegation_metadata_price_feed.to_account_info(),
                delegation_program: &self.delegation_program.to_account_info(),
                system_program: &self.system_program.to_account_info(),
            },
            &[SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()],
            DelegateConfig {
                commit_frequency_ms: u32::MAX,
                validator: Some(system_program::id()),
            },
        )?;
        Ok(())
    }
}

impl UndelegatePriceFeed<'_> {
    pub(crate) fn undelegate(&self) -> Result<()> {
        ensure_oracle(&self.payer)?;
        commit_and_undelegate_accounts(
            &self.payer,
            vec![&self.price_feed.to_account_info()],
            &self.magic_context,
            &self.magic_program,
            None,
        )?;
        Ok(())
    }
}
