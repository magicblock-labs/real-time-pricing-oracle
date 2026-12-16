use anchor_lang::{
    prelude::{borsh::BorshSerialize, *},
    solana_program::{
        instruction::Instruction, program::invoke_signed, system_instruction, system_program,
    },
};
use ephemeral_rollups_sdk::{
    anchor::commit,
    ephem::commit_and_undelegate_accounts,
    types::DelegateAccountArgs,
    utils::{close_pda_with_system_transfer, create_pda},
};

use crate::{ensure_oracle, state::SEED_PREFIX};

const DELEGATE_WITH_ANY_VALIDATOR: u64 = 19;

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
    /// CHECK: The buffer account
    #[account(
        mut,
        seeds = [b"buffer", price_feed.key().as_ref()],
        bump,
        seeds::program = crate::id()
    )]
    pub buffer_price_feed: UncheckedAccount<'info>,
    /// CHECK: The delegation record account
    #[account(
        mut,
        seeds = [b"delegation", price_feed.key().as_ref()],
        bump,
        seeds::program = delegation_program.key()
    )]
    pub delegation_record_price_feed: UncheckedAccount<'info>,
    /// CHECK: The delegation metadata account
    #[account(
        mut,
        seeds = [b"delegation-metadata", price_feed.key().as_ref()],
        bump,
        seeds::program = delegation_program.key()
    )]
    pub delegation_metadata_price_feed: UncheckedAccount<'info>,
    /// CHECK: The owner program of the delegated account PDA.
    #[account(address = crate::id())]
    pub owner_program: UncheckedAccount<'info>,
    /// CHECK: The delegation program.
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
    pub(crate) fn delegate(
        &self,
        bumps: &DelegatePriceFeedBumps,
        provider: &str,
        symbol: &str,
    ) -> Result<()> {
        ensure_oracle(&self.payer)?;

        let payer = self.payer.to_account_info();
        let system = self.system_program.to_account_info();
        let feed = self.price_feed.to_account_info();
        let buffer = self.buffer_price_feed.to_account_info();
        let feed_key = *feed.key;
        let feed_bump = [bumps.price_feed];
        let buffer_bump = [bumps.buffer_price_feed];
        let seeds = [SEED_PREFIX, provider.as_bytes(), symbol.as_bytes()];
        let [prefix, provider, symbol] = seeds;
        let feed_seeds: &[&[u8]] = &[prefix, provider, symbol, &feed_bump];
        let buffer_seeds: &[&[u8]] = &[b"buffer", feed_key.as_ref(), &buffer_bump];

        // DLP reads the original price data from the buffer after the feed is reassigned.
        create_pda(
            &buffer,
            self.owner_program.key,
            feed.data_len(),
            &[buffer_seeds],
            &system,
            &payer,
            true,
        )?;
        buffer
            .try_borrow_mut_data()?
            .copy_from_slice(&feed.try_borrow_data()?);
        feed.try_borrow_mut_data()?.fill(0);

        if feed.owner != system.key {
            feed.assign(system.key);
        }
        if feed.owner != self.delegation_program.key {
            invoke_signed(
                &system_instruction::assign(feed.key, self.delegation_program.key),
                &[feed.clone(), system.clone()],
                &[feed_seeds],
            )?;
        }

        let args = DelegateAccountArgs {
            commit_frequency_ms: u32::MAX,
            seeds: seeds.iter().map(|seed| seed.to_vec()).collect(),
            validator: Some(system_program::id()),
        };
        let mut data = DELEGATE_WITH_ANY_VALIDATOR.to_le_bytes().to_vec();
        args.serialize(&mut data)
            .map_err(|_| ProgramError::InvalidInstructionData)?;

        let instruction = Instruction {
            program_id: self.delegation_program.key(),
            accounts: vec![
                AccountMeta::new(*payer.key, true),
                AccountMeta::new(*feed.key, true),
                AccountMeta::new_readonly(self.owner_program.key(), false),
                AccountMeta::new(*buffer.key, false),
                AccountMeta::new(self.delegation_record_price_feed.key(), false),
                AccountMeta::new(self.delegation_metadata_price_feed.key(), false),
                AccountMeta::new_readonly(system_program::id(), false),
            ],
            data,
        };
        invoke_signed(
            &instruction,
            &[
                payer.clone(),
                feed,
                self.owner_program.to_account_info(),
                buffer.clone(),
                self.delegation_record_price_feed.to_account_info(),
                self.delegation_metadata_price_feed.to_account_info(),
                system.clone(),
            ],
            &[feed_seeds],
        )?;
        close_pda_with_system_transfer(&buffer, &[buffer_seeds], &payer, &system)?;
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
