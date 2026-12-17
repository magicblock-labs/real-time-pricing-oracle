use anchor_lang::prelude::*;
use pyth_lazer_protocol::payload::PayloadData;
use solana_instructions_sysvar as instructions;
use solana_sdk_ids::ed25519_program;

use crate::{
    state::{apply_verified_update, format_u32, verify_feed_pda, SourcePrice, SourceScale},
    wire::{
        pyth_instruction_message, pyth_price, PythEnvelope, PYTH_PROVIDER_SEED, PYTH_STORAGE_ID,
    },
    OracleError, PythBatch, ID,
};

pub const PYTH_LAZER_PROGRAM_ID: Pubkey = pubkey!("pytd2yyk641x7ak7mkaasSJVXh6YYZnC7wTmtgAyxPt");
const PYTH_STORAGE_DISCRIMINATOR: [u8; 8] = [209, 117, 255, 185, 196, 175, 68, 9];
// Prefix of Pyth's Anchor Storage: discriminator, authority, treasury, update fee.
const PYTH_NUM_SIGNERS_OFFSET: usize = 80;
const PYTH_SIGNERS_OFFSET: usize = 81;
const PYTH_MAX_SIGNER_SLOTS: usize = 5;
const PYTH_SIGNER_ENTRY_LEN: usize = 40;
const PYTH_STORAGE_MIN_LEN: usize =
    PYTH_SIGNERS_OFFSET + PYTH_MAX_SIGNER_SLOTS * PYTH_SIGNER_ENTRY_LEN;

pub(crate) fn apply_batch<'info>(
    storage: &AccountInfo,
    instructions_sysvar: &AccountInfo,
    batch: &PythBatch,
    accounts: &'info [AccountInfo<'info>],
    clock: &Clock,
) -> Result<()> {
    require_keys_eq!(
        storage.key(),
        PYTH_STORAGE_ID,
        OracleError::InvalidOracleConfig
    );
    require_keys_eq!(
        *storage.owner,
        PYTH_LAZER_PROGRAM_ID,
        OracleError::InvalidOracleConfig
    );

    let envelope = verified_envelope(instructions_sysvar, batch)?;
    let trusted = {
        let data = storage.try_borrow_data()?;
        is_trusted_pyth_signer(&data, envelope.signer, clock.unix_timestamp)?
    };
    require!(trusted, OracleError::UntrustedSigner);

    let mut payload = PayloadData::deserialize_slice_le(envelope.payload)
        .map_err(|_| error!(OracleError::InvalidPayload))?;
    payload.feeds.sort_unstable_by_key(|feed| feed.feed_id.0);
    let mut id_buf = [0; 10];
    for (target, account) in batch.targets.iter().zip(accounts) {
        let symbol = format_u32(target.feed_id, &mut id_buf);
        verify_feed_pda(account, PYTH_PROVIDER_SEED, symbol, target.bump)?;
        let index = payload
            .feeds
            .binary_search_by_key(&target.feed_id, |feed| feed.feed_id.0)
            .map_err(|_| error!(OracleError::InvalidBatch))?;
        let (timestamp_ns, mantissa, decimals) =
            pyth_price(&payload.feeds[index]).ok_or_else(|| error!(OracleError::InvalidPayload))?;
        let price = SourcePrice {
            timestamp_ns,
            mantissa: i128::from(mantissa),
            scale: SourceScale::Pyth(decimals),
        };
        apply_verified_update(account, clock, price)?;
    }
    Ok(())
}

fn verified_envelope<'a>(
    instructions_sysvar: &AccountInfo,
    batch: &'a PythBatch,
) -> Result<PythEnvelope<'a>> {
    // The runtime has executed this precompile before reaching our instruction.
    let update_index = instructions::load_current_index_checked(instructions_sysvar)
        .map_err(|_| error!(OracleError::InvalidSignature))?;
    require!(
        batch.ed25519_instruction_index < update_index,
        OracleError::InvalidSignature
    );
    let ed25519 = instructions::load_instruction_at_checked(
        usize::from(batch.ed25519_instruction_index),
        instructions_sysvar,
    )
    .map_err(|_| error!(OracleError::InvalidSignature))?;
    let envelope =
        PythEnvelope::parse(&batch.message).ok_or_else(|| error!(OracleError::InvalidPayload))?;
    // Check the offsets, not just the program ID: the precompile must verify
    // the envelope in this update, not some other signed message.
    let expected_offsets = envelope.signature_offsets(update_index);
    require!(
        ed25519.program_id == ed25519_program::ID
            && ed25519.accounts.is_empty()
            && ed25519.data == expected_offsets,
        OracleError::InvalidSignature
    );
    let current =
        instructions::load_instruction_at_checked(usize::from(update_index), instructions_sysvar)
            .map_err(|_| error!(OracleError::InvalidSignature))?;
    // The sysvar describes the top-level instruction, so bind the bytes from
    // that instruction to the actual handler arguments before reading the price.
    let signed_message = pyth_instruction_message(&current.data, batch.message.len());
    require!(
        current.program_id == ID && signed_message == Some(batch.message.as_slice()),
        OracleError::InvalidSignature
    );
    Ok(envelope)
}

fn is_trusted_pyth_signer(storage_data: &[u8], pubkey: &[u8; 32], now: i64) -> Result<bool> {
    require!(
        storage_data.len() >= PYTH_STORAGE_MIN_LEN
            && storage_data.starts_with(&PYTH_STORAGE_DISCRIMINATOR),
        OracleError::InvalidOracleConfig
    );
    let num_signers = usize::from(storage_data[PYTH_NUM_SIGNERS_OFFSET]);
    require!(
        num_signers <= PYTH_MAX_SIGNER_SLOTS,
        OracleError::InvalidOracleConfig
    );
    // Only the initialized prefix is authoritative; the remaining slots are padding.
    let initialized_len = num_signers * PYTH_SIGNER_ENTRY_LEN;
    let signers = &storage_data[PYTH_SIGNERS_OFFSET..PYTH_SIGNERS_OFFSET + initialized_len];
    for entry in signers.chunks_exact(PYTH_SIGNER_ENTRY_LEN) {
        let (key, expiry) = entry.split_at(32);
        if key != pubkey {
            continue;
        }
        let expires_at = expiry
            .try_into()
            .map(i64::from_le_bytes)
            .map_err(|_| error!(OracleError::InvalidOracleConfig))?;
        if expires_at > now {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::decode_hex;

    #[test]
    fn parses_official_pyth_lazer_payload_vector() {
        let raw = decode_hex(
            "b9011a82c7887f3aaa5845b20d6bf5ca6609953b57650fa4579a4b4d34a4980ba608a9f76a825a446\
            f3d6c1fd9daca1c5e3fc46980f14ef89c1a886c6e9e5c510872d30f80efc1f480c5615af3fb673d422\
            87e993da9fbc3506b6e41dfa32950820c2e6c620075d3c7934077d115064b06000301010000000d009\
            032fc171b060000014e3a0cff1a06000002bcda8a211b06000003120004f8ff05fc0b7159000000000\
            600070008000900000aa06616362e0600000b804f93312e0600000c014077d115064b0600",
        );
        let envelope = PythEnvelope::parse(&raw).unwrap();
        let payload = PayloadData::deserialize_slice_le(envelope.payload).unwrap();
        let feed = &payload.feeds[0];
        assert_eq!(feed.feed_id.0, 1);
        assert_eq!(
            pyth_price(feed),
            Some((1_771_339_368_200_000_000, 6_713_436_287_632, 8))
        );
    }

    #[test]
    fn validates_pyth_storage_trusted_signer_and_expiry() {
        let mut storage = vec![0u8; 381];
        storage[..8].copy_from_slice(&PYTH_STORAGE_DISCRIMINATOR);
        storage[PYTH_NUM_SIGNERS_OFFSET] = 1;
        let signer = [42u8; 32];
        storage[PYTH_SIGNERS_OFFSET..PYTH_SIGNERS_OFFSET + 32].copy_from_slice(&signer);
        storage[PYTH_SIGNERS_OFFSET + 32..PYTH_SIGNERS_OFFSET + 40]
            .copy_from_slice(&1_000i64.to_le_bytes());

        assert!(is_trusted_pyth_signer(&storage, &signer, 999).unwrap());
        assert!(!is_trusted_pyth_signer(&storage, &signer, 1_000).unwrap());
        assert!(!is_trusted_pyth_signer(&storage, &[7u8; 32], 999).unwrap());
    }
}
