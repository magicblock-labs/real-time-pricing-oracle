use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::{pubkey, Pubkey};
use solana_sdk_ids::{ed25519_program, sysvar};

use crate::feed::{Feed, StorkSignedPrice};

pub const ID: Pubkey = pubkey!("PriCems5tHihc6UDXDjzjeawomAwBduWMGAi8ZUjppd");
pub const FEED_DISCRIMINATOR: [u8; 8] = [234, 161, 14, 36, 172, 239, 15, 232];
pub const PYTH_STORAGE_ID: Pubkey = pubkey!("3rdJbqfnagQ4yx9HXJViD4zc4xpiSqmFsKpPuSCQVyQL");
pub const STORK_CONFIG_ID: Pubkey = pubkey!("2Fp5dQCk7zNGxyFjKifxU79YYD1UJrQnT2YBwVoK4npa");

// Anchor discriminators for global:update_pyth_feeds and global:update_stork_feeds.
const UPDATE_PYTH_FEEDS: [u8; 8] = [174, 54, 141, 242, 99, 127, 178, 222];
const UPDATE_STORK_FEEDS: [u8; 8] = [221, 61, 144, 21, 101, 255, 34, 128];

const PYTH_MAGIC_LEN: usize = 4;
const PYTH_SIG_LEN: usize = 64;
const PYTH_PUBKEY_LEN: usize = 32;
const PYTH_PAYLOAD_LEN_BYTES: usize = 2;
const PYTH_HEADER_LEN: usize =
    PYTH_MAGIC_LEN + PYTH_SIG_LEN + PYTH_PUBKEY_LEN + PYTH_PAYLOAD_LEN_BYTES;

/// Builds `[Ed25519SigVerify, update_pyth_feeds]` where the precompile instruction references
/// each `SolanaMessage`'s signature, signer pubkey, and payload bytes inside `update_pyth_feeds`
/// with zero data duplication.
///
/// Targets must be sorted by ascending `feed.address`.
pub fn build_pyth_instructions(
    payer: Pubkey,
    messages: &[&[u8]],
    targets: &[(&Feed, u32)],
    ed25519_ix_index: u16,
    update_ix_index: u16,
) -> [Instruction; 2] {
    debug_assert!(!messages.is_empty() && messages.len() <= usize::from(u8::MAX));
    debug_assert!(!targets.is_empty());

    let mut accounts = Vec::with_capacity(targets.len() + 3);
    accounts.push(AccountMeta::new_readonly(payer, true));
    accounts.push(AccountMeta::new_readonly(PYTH_STORAGE_ID, false));
    accounts.push(AccountMeta::new_readonly(sysvar::instructions::ID, false));
    for &(feed, _) in targets {
        accounts.push(AccountMeta::new(feed.address, false));
    }

    let mut ed25519_data = Vec::with_capacity(2 + messages.len() * 14);
    ed25519_data.push(messages.len() as u8);
    ed25519_data.push(0);

    let total_msg_bytes: usize = messages.iter().map(|msg| 4 + msg.len()).sum();
    let mut data = Vec::with_capacity(8 + 4 + total_msg_bytes + 4 + targets.len() * 5 + 2);
    data.extend_from_slice(&UPDATE_PYTH_FEEDS);
    data.extend_from_slice(&(messages.len() as u32).to_le_bytes());

    for &msg in messages {
        debug_assert!(msg.len() >= PYTH_HEADER_LEN);
        data.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        let msg_start = data.len();
        data.extend_from_slice(msg);

        let payload_len = u16::from_le_bytes([
            msg[PYTH_MAGIC_LEN + PYTH_SIG_LEN + PYTH_PUBKEY_LEN],
            msg[PYTH_MAGIC_LEN + PYTH_SIG_LEN + PYTH_PUBKEY_LEN + 1],
        ]);
        let sig_offset =
            u16::try_from(msg_start + PYTH_MAGIC_LEN).expect("pyth message offset exceeds u16");
        let pk_offset = u16::try_from(msg_start + PYTH_MAGIC_LEN + PYTH_SIG_LEN)
            .expect("pyth pubkey offset exceeds u16");
        let payload_offset =
            u16::try_from(msg_start + PYTH_HEADER_LEN).expect("pyth payload offset exceeds u16");

        ed25519_data.extend_from_slice(&sig_offset.to_le_bytes());
        ed25519_data.extend_from_slice(&update_ix_index.to_le_bytes());
        ed25519_data.extend_from_slice(&pk_offset.to_le_bytes());
        ed25519_data.extend_from_slice(&update_ix_index.to_le_bytes());
        ed25519_data.extend_from_slice(&payload_offset.to_le_bytes());
        ed25519_data.extend_from_slice(&payload_len.to_le_bytes());
        ed25519_data.extend_from_slice(&update_ix_index.to_le_bytes());
    }

    data.extend_from_slice(&(targets.len() as u32).to_le_bytes());
    for &(feed, feed_id) in targets {
        data.extend_from_slice(&feed_id.to_le_bytes());
        data.push(feed.bump);
    }
    data.extend_from_slice(&ed25519_ix_index.to_le_bytes());

    let ed25519_ix = Instruction {
        program_id: ed25519_program::ID,
        accounts: Vec::new(),
        data: ed25519_data,
    };
    let update_ix = Instruction {
        program_id: ID,
        accounts,
        data,
    };
    [ed25519_ix, update_ix]
}

/// Builds `update_stork_feeds` for Stork signed updates sorted by ascending `feed.address`.
pub fn update_stork_feeds<'a>(
    payer: Pubkey,
    updates: impl ExactSizeIterator<Item = (&'a Feed, &'a StorkSignedPrice)>,
) -> Instruction {
    let mut accounts = Vec::with_capacity(updates.len() + 2);
    accounts.push(AccountMeta::new_readonly(payer, true));
    accounts.push(AccountMeta::new_readonly(STORK_CONFIG_ID, false));

    let mut data = Vec::with_capacity(8 + 4 + updates.len() * 170);
    data.extend_from_slice(&UPDATE_STORK_FEEDS);
    data.extend_from_slice(&(updates.len() as u32).to_le_bytes());

    for (feed, update) in updates {
        accounts.push(AccountMeta::new(feed.address, false));
        // Match the Borsh field order of `StorkFeedUpdate` in the on-chain program.
        borsh::to_writer(
            &mut data,
            &(
                &feed.symbol,
                feed.bump,
                update.timestamp_ns,
                update.quantized_value,
                &update.publisher_merkle_root,
                &update.value_compute_alg_hash,
                &update.r,
                &update.s,
                update.v,
            ),
        )
        .expect("writing to a Vec cannot fail");
    }

    Instruction {
        program_id: ID,
        accounts,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::FeedKind;

    #[test]
    fn builds_zero_copy_ed25519_offsets_for_multiple_messages() {
        let mut msg1 = vec![0u8; PYTH_HEADER_LEN + 20];
        msg1[0..4].copy_from_slice(&2_182_742_457u32.to_le_bytes());
        msg1[100..102].copy_from_slice(&20u16.to_le_bytes());

        let mut msg2 = vec![0u8; PYTH_HEADER_LEN + 34];
        msg2[0..4].copy_from_slice(&2_182_742_457u32.to_le_bytes());
        msg2[100..102].copy_from_slice(&34u16.to_le_bytes());

        let feed = Feed::new(FeedKind::Pyth(6), "6".into()).unwrap();
        let payer = Pubkey::new_unique();
        let [ed, update] = build_pyth_instructions(payer, &[&msg1, &msg2], &[(&feed, 6)], 1, 2);

        assert_eq!(ed.program_id, ed25519_program::ID);
        assert!(ed.accounts.is_empty());
        assert_eq!(ed.data.len(), 2 + 2 * 14);
        assert_eq!(ed.data[0], 2);

        // First message starts at 8 (disc) + 4 (vec len) + 4 (msg1 len) = 16
        let sig1_off = u16::from_le_bytes([ed.data[2], ed.data[3]]) as usize;
        let ix1 = u16::from_le_bytes([ed.data[4], ed.data[5]]);
        let pk1_off = u16::from_le_bytes([ed.data[6], ed.data[7]]) as usize;
        let pay1_off = u16::from_le_bytes([ed.data[10], ed.data[11]]) as usize;
        let pay1_len = u16::from_le_bytes([ed.data[12], ed.data[13]]) as usize;
        assert_eq!(
            (sig1_off, ix1, pk1_off, pay1_off, pay1_len),
            (20, 2, 84, 118, 20)
        );
        assert_eq!(&update.data[16..16 + msg1.len()], msg1.as_slice());

        // Second message starts at 16 + msg1.len() + 4 (msg2 len) = 142
        let msg2_start = 16 + msg1.len() + 4;
        let sig2_off = u16::from_le_bytes([ed.data[16], ed.data[17]]) as usize;
        let pay2_len = u16::from_le_bytes([ed.data[26], ed.data[27]]) as usize;
        assert_eq!(sig2_off, msg2_start + 4);
        assert_eq!(pay2_len, 34);
        assert_eq!(
            &update.data[msg2_start..msg2_start + msg2.len()],
            msg2.as_slice()
        );
        assert_eq!(update.accounts.len(), 4);
        assert_eq!(update.accounts[1].pubkey, PYTH_STORAGE_ID);
        assert_eq!(update.accounts[2].pubkey, sysvar::instructions::ID);
        assert_eq!(update.accounts[3].pubkey, feed.address);
    }
}
