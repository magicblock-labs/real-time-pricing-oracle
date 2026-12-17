use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk_ids::{ed25519_program, sysvar};

use crate::{
    feed::{Feed, FeedKind, Observation},
    wire::{
        pyth_instruction_message, PythBatch, PythEnvelope, PythFeedTarget, StorkFeedUpdate,
        ORACLE_ID, PYTH_STORAGE_ID, STORK_CONFIG_ID, UPDATE_PYTH_FEEDS, UPDATE_STORK_FEEDS,
    },
    Result,
};

pub fn build<'a>(
    payer: Pubkey,
    budget: &Instruction,
    selected: impl ExactSizeIterator<Item = (&'a Feed, &'a Observation)>,
) -> Result<Vec<Instruction>> {
    let mut selected = selected.peekable();
    let mut instructions = vec![budget.clone()];
    let mut accounts = vec![AccountMeta::new_readonly(payer, true)];
    let mut data;
    match selected.peek().copied() {
        Some((_, Observation::Pyth { message, .. })) => {
            accounts.push(AccountMeta::new_readonly(PYTH_STORAGE_ID, false));
            accounts.push(AccountMeta::new_readonly(sysvar::instructions::ID, false));
            let mut targets = Vec::with_capacity(selected.len());
            for (feed, _) in selected {
                let FeedKind::Pyth(feed_id) = feed.kind else {
                    return Err("non-Pyth feed in Pyth batch".into());
                };
                accounts.push(AccountMeta::new(feed.address, false));
                targets.push(PythFeedTarget {
                    feed_id,
                    bump: feed.bump,
                });
            }

            // The compute budget and Ed25519 instructions precede the update.
            let envelope = PythEnvelope::parse(message).ok_or("invalid Pyth envelope")?;
            let update_index = instructions.len() as u16 + 1;
            let offsets = envelope.signature_offsets(update_index);
            data = UPDATE_PYTH_FEEDS.to_vec();
            borsh::to_writer(
                &mut data,
                &PythBatch {
                    message: message.as_ref().clone(),
                    targets,
                    ed25519_instruction_index: update_index - 1,
                },
            )?;
            debug_assert_eq!(
                pyth_instruction_message(&data, message.len()),
                Some(message.as_slice())
            );
            instructions.push(Instruction {
                program_id: ed25519_program::ID,
                accounts: Vec::new(),
                data: offsets.to_vec(),
            });
        }
        Some((_, Observation::Stork(_))) => {
            accounts.push(AccountMeta::new_readonly(STORK_CONFIG_ID, false));
            let mut updates = Vec::with_capacity(selected.len());
            for (feed, observation) in selected {
                let Observation::Stork(price) = observation else {
                    return Err("non-Stork observation in Stork batch".into());
                };
                accounts.push(AccountMeta::new(feed.address, false));
                updates.push(StorkFeedUpdate {
                    symbol: feed.symbol.clone(),
                    bump: feed.bump,
                    price: price.clone(),
                });
            }
            data = UPDATE_STORK_FEEDS.to_vec();
            borsh::to_writer(&mut data, &updates)?;
        }
        None => return Err("empty oracle batch".into()),
    }
    instructions.push(Instruction {
        program_id: ORACLE_ID,
        accounts,
        data,
    });
    Ok(instructions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::PYTH_HEADER_LEN;

    /// Checks that the precompile references the exact signed bytes embedded in the update.
    #[test]
    fn builds_zero_copy_ed25519_offsets() {
        let mut message = vec![0; PYTH_HEADER_LEN];
        let magic = pyth_lazer_protocol::message::format_magics_le::SOLANA_FORMAT_MAGIC;
        message[..4].copy_from_slice(&magic.to_le_bytes());
        let feed = Feed::new(FeedKind::Pyth(6), "6".into()).unwrap();
        let budget = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![],
            data: vec![],
        };
        let observation = Observation::Pyth {
            timestamp_ns: 1,
            message: std::sync::Arc::new(message.clone()),
        };
        let instructions = build(
            Pubkey::new_unique(),
            &budget,
            [(&feed, &observation)].into_iter(),
        )
        .unwrap();
        let ed25519 = &instructions[1];
        let update = &instructions[2];
        assert_eq!(ed25519.program_id, ed25519_program::ID);
        assert_eq!(&ed25519.data[..6], &[1, 0, 16, 0, 2, 0]);
        assert_eq!(
            pyth_instruction_message(&update.data, message.len()),
            Some(message.as_slice())
        );
        assert_eq!(update.accounts[1].pubkey, PYTH_STORAGE_ID);
        assert_eq!(update.accounts[2].pubkey, sysvar::instructions::ID);
    }
}
