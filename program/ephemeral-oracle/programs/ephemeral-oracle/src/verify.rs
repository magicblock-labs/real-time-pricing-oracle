use anchor_lang::prelude::*;
use solana_instructions_sysvar as instructions;
use solana_keccak_hasher as keccak;
use solana_sdk_ids::ed25519_program;
use solana_secp256k1_recover::secp256k1_recover;

use crate::{OracleError, ID};

/// Official Pyth Lazer program ID (mainnet & devnet).
pub const PYTH_LAZER_PROGRAM_ID: Pubkey = pubkey!("pytd2yyk641x7ak7mkaasSJVXh6YYZnC7wTmtgAyxPt");
/// Official Pyth Lazer read-only Storage PDA holding active `trusted_signers`.
pub const PYTH_STORAGE_ID: Pubkey = pubkey!("3rdJbqfnagQ4yx9HXJViD4zc4xpiSqmFsKpPuSCQVyQL");
const PYTH_STORAGE_DISCRIMINATOR: [u8; 8] = [209, 117, 255, 185, 196, 175, 68, 9];
const PYTH_NUM_SIGNERS_OFFSET: usize = 80;
const PYTH_SIGNERS_OFFSET: usize = 81;
const PYTH_MAX_SIGNER_SLOTS: usize = 5;
const PYTH_SIGNER_ENTRY_LEN: usize = 40; // 32B pubkey + 8B LE i64 expires_at
const PYTH_STORAGE_MIN_LEN: usize =
    PYTH_SIGNERS_OFFSET + PYTH_MAX_SIGNER_SLOTS * PYTH_SIGNER_ENTRY_LEN;

const SOLANA_FORMAT_MAGIC: u32 = 2_182_742_457;
const PAYLOAD_FORMAT_MAGIC: u32 = 2_479_346_549;
const PYTH_MAGIC_LEN: usize = 4;
const PYTH_SIG_LEN: usize = 64;
const PYTH_PUBKEY_LEN: usize = 32;
const PYTH_PAYLOAD_LEN_BYTES: usize = 2;
const PYTH_HEADER_LEN: usize =
    PYTH_MAGIC_LEN + PYTH_SIG_LEN + PYTH_PUBKEY_LEN + PYTH_PAYLOAD_LEN_BYTES;

const ED25519_HEADER_LEN: usize = 2;
const ED25519_OFFSETS_LEN: usize = 14;

/// Official Stork Oracle program ID (mainnet & devnet).
pub const STORK_PROGRAM_ID: Pubkey = pubkey!("stork1JUZMKYgjNagHiK2KdMmb42iTnYe9bYUCDUk8n");
/// Official Stork read-only `stork_config` PDA holding `stork_evm_public_key`.
pub const STORK_CONFIG_ID: Pubkey = pubkey!("2Fp5dQCk7zNGxyFjKifxU79YYD1UJrQnT2YBwVoK4npa");
const STORK_CONFIG_DISCRIMINATOR: [u8; 8] = [0x93, 0x0c, 0x91, 0x11, 0xee, 0x38, 0x40, 0xc4];
const STORK_EVM_PUBKEY_OFFSET: usize = 40; // 8B disc + 32B sol pubkey
const STORK_CONFIG_MIN_LEN: usize = STORK_EVM_PUBKEY_OFFSET + 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PythObservation {
    pub feed_id: u32,
    pub timestamp_us: u64,
    pub price: i64,
}

#[derive(Clone, Copy)]
struct Ed25519Offsets {
    signature_offset: u16,
    signature_instruction_index: u16,
    public_key_offset: u16,
    public_key_instruction_index: u16,
    message_data_offset: u16,
    message_data_size: u16,
    message_instruction_index: u16,
}

impl Ed25519Offsets {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != ED25519_OFFSETS_LEN {
            return None;
        }
        Some(Self {
            signature_offset: read_u16_le(bytes, 0)?,
            signature_instruction_index: read_u16_le(bytes, 2)?,
            public_key_offset: read_u16_le(bytes, 4)?,
            public_key_instruction_index: read_u16_le(bytes, 6)?,
            message_data_offset: read_u16_le(bytes, 8)?,
            message_data_size: read_u16_le(bytes, 10)?,
            message_instruction_index: read_u16_le(bytes, 12)?,
        })
    }
}

/// Verifies all Pyth Lazer `SolanaMessage` blobs against the preceding `Ed25519` precompile
/// instruction and the official read-only Pyth Lazer `Storage` account, then parses the
/// cryptographically signed price observations directly from the verified payloads.
pub(crate) fn verify_pyth_messages(
    pyth_storage: &AccountInfo,
    instructions_sysvar: &AccountInfo,
    messages: &[Vec<u8>],
    ed25519_instruction_index: u16,
    now: i64,
) -> Result<Vec<PythObservation>> {
    require!(!messages.is_empty(), OracleError::InvalidBatch);
    require_keys_eq!(
        *pyth_storage.key,
        PYTH_STORAGE_ID,
        OracleError::InvalidOracleConfig
    );
    require_keys_eq!(
        *pyth_storage.owner,
        PYTH_LAZER_PROGRAM_ID,
        OracleError::InvalidOracleConfig
    );

    let storage_data = pyth_storage.try_borrow_data()?;
    require!(
        storage_data.len() >= PYTH_STORAGE_MIN_LEN
            && storage_data.starts_with(&PYTH_STORAGE_DISCRIMINATOR),
        OracleError::InvalidOracleConfig
    );

    let self_ix_index = instructions::load_current_index_checked(instructions_sysvar)
        .map_err(|_| error!(OracleError::InvalidSignature))?;
    require!(
        ed25519_instruction_index < self_ix_index,
        OracleError::InvalidSignature
    );

    let ed25519_ix = instructions::load_instruction_at_checked(
        usize::from(ed25519_instruction_index),
        instructions_sysvar,
    )
    .map_err(|_| error!(OracleError::InvalidSignature))?;
    require_keys_eq!(
        ed25519_ix.program_id,
        ed25519_program::ID,
        OracleError::InvalidSignature
    );
    require!(
        ed25519_ix.accounts.is_empty(),
        OracleError::InvalidSignature
    );
    require!(
        ed25519_ix.data.len() >= ED25519_HEADER_LEN,
        OracleError::InvalidSignature
    );

    let num_signatures = usize::from(ed25519_ix.data[0]);
    require!(
        num_signatures >= messages.len()
            && ed25519_ix.data.len() == ED25519_HEADER_LEN + num_signatures * ED25519_OFFSETS_LEN,
        OracleError::InvalidSignature
    );

    let self_ix =
        instructions::load_instruction_at_checked(usize::from(self_ix_index), instructions_sysvar)
            .map_err(|_| error!(OracleError::InvalidSignature))?;
    require_keys_eq!(self_ix.program_id, ID, OracleError::InvalidSignature);

    let mut observations = Vec::new();
    for (sig_index, message) in messages.iter().enumerate() {
        let offsets_start = ED25519_HEADER_LEN + sig_index * ED25519_OFFSETS_LEN;
        let offsets = Ed25519Offsets::parse(
            &ed25519_ix.data[offsets_start..offsets_start + ED25519_OFFSETS_LEN],
        )
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;

        let payload = verify_single_pyth_message(
            &storage_data,
            &self_ix.data,
            self_ix_index,
            offsets,
            message,
            now,
        )?;
        parse_pyth_payload(payload, &mut observations)?;
    }

    Ok(observations)
}

fn verify_single_pyth_message<'a>(
    storage_data: &[u8],
    self_ix_data: &[u8],
    self_ix_index: u16,
    offsets: Ed25519Offsets,
    message: &'a [u8],
    now: i64,
) -> Result<&'a [u8]> {
    require!(
        message.len() >= PYTH_HEADER_LEN,
        OracleError::InvalidSignature
    );
    require!(
        read_u32_le(message, 0) == Some(SOLANA_FORMAT_MAGIC),
        OracleError::InvalidSignature
    );
    let payload_len = read_u16_le(message, PYTH_MAGIC_LEN + PYTH_SIG_LEN + PYTH_PUBKEY_LEN)
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;
    require!(
        PYTH_HEADER_LEN + usize::from(payload_len) == message.len(),
        OracleError::InvalidSignature
    );

    require!(
        offsets.signature_instruction_index == self_ix_index
            && offsets.public_key_instruction_index == self_ix_index
            && offsets.message_instruction_index == self_ix_index,
        OracleError::InvalidSignature
    );

    let message_offset = offsets
        .signature_offset
        .checked_sub(PYTH_MAGIC_LEN as u16)
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;
    let expected_pubkey_offset = offsets
        .signature_offset
        .checked_add(PYTH_SIG_LEN as u16)
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;
    let expected_payload_offset = expected_pubkey_offset
        .checked_add((PYTH_PUBKEY_LEN + PYTH_PAYLOAD_LEN_BYTES) as u16)
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;

    require!(
        offsets.public_key_offset == expected_pubkey_offset
            && offsets.message_data_offset == expected_payload_offset
            && offsets.message_data_size == payload_len,
        OracleError::InvalidSignature
    );

    let msg_start = usize::from(message_offset);
    let msg_end = msg_start
        .checked_add(message.len())
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;
    let ix_slice = self_ix_data
        .get(msg_start..msg_end)
        .ok_or_else(|| error!(OracleError::InvalidSignature))?;
    require!(ix_slice == message, OracleError::InvalidSignature);

    let signer_pubkey: &[u8; 32] = message
        [PYTH_MAGIC_LEN + PYTH_SIG_LEN..PYTH_MAGIC_LEN + PYTH_SIG_LEN + PYTH_PUBKEY_LEN]
        .try_into()
        .map_err(|_| error!(OracleError::InvalidSignature))?;
    require!(
        is_trusted_pyth_signer(storage_data, signer_pubkey, now)?,
        OracleError::UntrustedSigner
    );

    Ok(&message[PYTH_HEADER_LEN..])
}

pub(crate) fn is_trusted_pyth_signer(
    storage_data: &[u8],
    pubkey: &[u8; 32],
    now: i64,
) -> Result<bool> {
    if storage_data.len() < PYTH_STORAGE_MIN_LEN
        || !storage_data.starts_with(&PYTH_STORAGE_DISCRIMINATOR)
    {
        return err!(OracleError::InvalidOracleConfig);
    }
    let num_signers = usize::from(storage_data[PYTH_NUM_SIGNERS_OFFSET]);
    require!(
        num_signers <= PYTH_MAX_SIGNER_SLOTS,
        OracleError::InvalidOracleConfig
    );
    for idx in 0..num_signers {
        let base = PYTH_SIGNERS_OFFSET + idx * PYTH_SIGNER_ENTRY_LEN;
        let stored_key = &storage_data[base..base + 32];
        let expires_at = read_i64_le(storage_data, base + 32)
            .ok_or_else(|| error!(OracleError::InvalidOracleConfig))?;
        if stored_key == pubkey && expires_at > now {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Parses a verified Pyth Lazer little-endian `PayloadData` slice and extracts
/// `(feed_id, timestamp_us, price)` for every feed with a non-zero price property.
pub(crate) fn parse_pyth_payload(payload: &[u8], out: &mut Vec<PythObservation>) -> Result<()> {
    let mut cursor = 0usize;
    let magic = take_u32_le(payload, &mut cursor)?;
    require!(magic == PAYLOAD_FORMAT_MAGIC, OracleError::InvalidPayload);

    let timestamp_us = take_u64_le(payload, &mut cursor)?;
    let _channel_id = take_u8(payload, &mut cursor)?;
    let num_feeds = usize::from(take_u8(payload, &mut cursor)?);

    for _ in 0..num_feeds {
        let feed_id = take_u32_le(payload, &mut cursor)?;
        let num_properties = usize::from(take_u8(payload, &mut cursor)?);
        let mut feed_price: Option<i64> = None;

        for _ in 0..num_properties {
            let prop = take_u8(payload, &mut cursor)?;
            match prop {
                // Price (0): i64 where 0 encodes None
                0 => {
                    let value = take_i64_le(payload, &mut cursor)?;
                    if value != 0 {
                        feed_price = Some(value);
                    }
                }
                // BestBidPrice (1), BestAskPrice (2), Confidence (5), EmaPrice (10), EmaConfidence (11)
                1 | 2 | 5 | 10 | 11 => {
                    let _ = take_i64_le(payload, &mut cursor)?;
                }
                // PublisherCount (3), Exponent (4), MarketSession (9)
                3 | 4 | 9 => {
                    let _ = take_u16_le(payload, &mut cursor)?;
                }
                // FundingRate (6), FundingTimestamp (7), FundingRateInterval (8), FeedUpdateTimestamp (12)
                6 | 7 | 8 | 12 => {
                    if take_u8(payload, &mut cursor)? != 0 {
                        let _ = take_u64_le(payload, &mut cursor)?;
                    }
                }
                // UpdateMarketSession (13)
                13 => {
                    if take_u8(payload, &mut cursor)? != 0 {
                        let _ = take_u16_le(payload, &mut cursor)?;
                    }
                }
                _ => return err!(OracleError::InvalidPayload),
            }
        }

        if let Some(price) = feed_price {
            out.push(PythObservation {
                feed_id,
                timestamp_us,
                price,
            });
        }
    }

    require!(cursor == payload.len(), OracleError::InvalidPayload);
    Ok(())
}

/// Reads the trusted 20-byte EVM public key from Stork's official read-only `stork_config` PDA.
pub(crate) fn read_stork_evm_pubkey(stork_config: &AccountInfo) -> Result<[u8; 20]> {
    require_keys_eq!(
        *stork_config.key,
        STORK_CONFIG_ID,
        OracleError::InvalidOracleConfig
    );
    require_keys_eq!(
        *stork_config.owner,
        STORK_PROGRAM_ID,
        OracleError::InvalidOracleConfig
    );
    let data = stork_config.try_borrow_data()?;
    require!(
        data.len() >= STORK_CONFIG_MIN_LEN && data.starts_with(&STORK_CONFIG_DISCRIMINATOR),
        OracleError::InvalidOracleConfig
    );
    let pubkey: [u8; 20] = data[STORK_EVM_PUBKEY_OFFSET..STORK_EVM_PUBKEY_OFFSET + 20]
        .try_into()
        .map_err(|_| error!(OracleError::InvalidOracleConfig))?;
    require!(pubkey != [0u8; 20], OracleError::InvalidOracleConfig);
    Ok(pubkey)
}

/// Verifies a Stork secp256k1 EIP-191 signature, binding `keccak256(symbol)` as the
/// signed `encoded_asset_id`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_stork_evm_signature(
    stork_evm_pubkey: &[u8; 20],
    symbol: &str,
    timestamp_ns: u64,
    quantized_value: i128,
    publisher_merkle_root: &[u8; 32],
    value_compute_alg_hash: &[u8; 32],
    r: &[u8; 32],
    s: &[u8; 32],
    v: u8,
) -> Result<()> {
    let encoded_asset_id = keccak::hash(symbol.as_bytes()).to_bytes();
    let msg_hash = stork_message_hash(
        stork_evm_pubkey,
        &encoded_asset_id,
        timestamp_ns,
        quantized_value,
        publisher_merkle_root,
        value_compute_alg_hash,
    );

    let recovery_id = match v {
        27 => 0u8,
        28 => 1u8,
        _ => return err!(OracleError::InvalidSignature),
    };

    let mut eip191 = [0u8; 28 + 32];
    eip191[..28].copy_from_slice(b"\x19Ethereum Signed Message:\n32");
    eip191[28..].copy_from_slice(&msg_hash);
    let recoverable_hash = keccak::hash(&eip191).to_bytes();

    let mut rs = [0u8; 64];
    rs[..32].copy_from_slice(r);
    rs[32..].copy_from_slice(s);

    let recovered = secp256k1_recover(&recoverable_hash, recovery_id, &rs)
        .map_err(|_| error!(OracleError::InvalidSignature))?;
    let eth_hash = keccak::hash(&recovered.to_bytes()).to_bytes();
    require!(
        &eth_hash[12..32] == stork_evm_pubkey,
        OracleError::InvalidSignature
    );
    Ok(())
}

fn stork_message_hash(
    stork_evm_pubkey: &[u8; 20],
    encoded_asset_id: &[u8; 32],
    timestamp_ns: u64,
    quantized_value: i128,
    publisher_merkle_root: &[u8; 32],
    value_compute_alg_hash: &[u8; 32],
) -> [u8; 32] {
    let mut preimage = [0u8; 20 + 32 + 32 + 32 + 32 + 32];
    preimage[0..20].copy_from_slice(stork_evm_pubkey);
    preimage[20..52].copy_from_slice(encoded_asset_id);
    // 24 zero bytes + 8-byte big-endian u64 timestamp_ns
    preimage[76..84].copy_from_slice(&timestamp_ns.to_be_bytes());
    // Sign-extended 32-byte big-endian int256 quantized_value
    if quantized_value < 0 {
        preimage[84..100].fill(0xff);
    }
    preimage[100..116].copy_from_slice(&quantized_value.to_be_bytes());
    preimage[116..148].copy_from_slice(publisher_merkle_root);
    preimage[148..180].copy_from_slice(value_compute_alg_hash);
    keccak::hash(&preimage).to_bytes()
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_i64_le(bytes: &[u8], offset: usize) -> Option<i64> {
    Some(i64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn take_u8(bytes: &[u8], cursor: &mut usize) -> Result<u8> {
    let value = *bytes
        .get(*cursor)
        .ok_or_else(|| error!(OracleError::InvalidPayload))?;
    *cursor += 1;
    Ok(value)
}

fn take_u16_le(bytes: &[u8], cursor: &mut usize) -> Result<u16> {
    let value = read_u16_le(bytes, *cursor).ok_or_else(|| error!(OracleError::InvalidPayload))?;
    *cursor += 2;
    Ok(value)
}

fn take_u32_le(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let value = read_u32_le(bytes, *cursor).ok_or_else(|| error!(OracleError::InvalidPayload))?;
    *cursor += 4;
    Ok(value)
}

fn take_u64_le(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    let slice: [u8; 8] = bytes
        .get(*cursor..*cursor + 8)
        .ok_or_else(|| error!(OracleError::InvalidPayload))?
        .try_into()
        .map_err(|_| error!(OracleError::InvalidPayload))?;
    *cursor += 8;
    Ok(u64::from_le_bytes(slice))
}

fn take_i64_le(bytes: &[u8], cursor: &mut usize) -> Result<i64> {
    let value = read_i64_le(bytes, *cursor).ok_or_else(|| error!(OracleError::InvalidPayload))?;
    *cursor += 8;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_official_pyth_lazer_payload_vector() {
        // Official test vector from pyth-network/pyth-lazer-public payload/standard.rs
        let raw = decode_hex(
            "b9011a82c7887f3aaa5845b20d6bf5ca6609953b57650fa4579a4b4d34a4980ba608a9f76a825a446\
            f3d6c1fd9daca1c5e3fc46980f14ef89c1a886c6e9e5c510872d30f80efc1f480c5615af3fb673d422\
            87e993da9fbc3506b6e41dfa32950820c2e6c620075d3c7934077d115064b06000301010000000d009\
            032fc171b060000014e3a0cff1a06000002bcda8a211b06000003120004f8ff05fc0b7159000000000\
            600070008000900000aa06616362e0600000b804f93312e0600000c014077d115064b0600",
        );
        assert_eq!(read_u32_le(&raw, 0), Some(SOLANA_FORMAT_MAGIC));
        let payload_len = usize::from(read_u16_le(&raw, 100).unwrap());
        let payload = &raw[PYTH_HEADER_LEN..PYTH_HEADER_LEN + payload_len];
        let mut obs = Vec::new();
        parse_pyth_payload(payload, &mut obs).unwrap();
        assert_eq!(
            obs,
            vec![PythObservation {
                feed_id: 1,
                timestamp_us: 1_771_339_368_200_000,
                price: 6_713_436_287_632,
            }]
        );
    }

    #[test]
    fn verifies_official_stork_evm_vector() {
        // Official test vector from Stork-Oracle/stork-external chains/solana/.../verify.rs (BTCUSD)
        let stork_pubkey: [u8; 20] = decode_hex("0a803F9b1CCe32e2773e0d2e98b37E0775cA5d44")
            .try_into()
            .unwrap();
        let expected_id =
            decode_hex("7404e3d104ea7841c3d9e6fd20adfe99b4ad586bc08d8f3bd3afef894cf184de");
        assert_eq!(keccak::hash(b"BTCUSD").to_bytes().as_slice(), expected_id);

        let merkle_root: [u8; 32] =
            decode_hex("e5ff773b0316059c04aa157898766731017610dcbeede7d7f169bfeaab7cc318")
                .try_into()
                .unwrap();
        let alg_hash: [u8; 32] =
            decode_hex("9be7e9f9ed459417d96112a7467bd0b27575a2c7847195c68f805b70ce1795ba")
                .try_into()
                .unwrap();
        let r: [u8; 32] =
            decode_hex("b9b3c9f80a355bd0cd6f609fff4a4b15fa4e3b4632adabb74c020f5bcd240741")
                .try_into()
                .unwrap();
        let s: [u8; 32] =
            decode_hex("16fab526529ac795108d201832cff8c2d2b1c710da6711fe9f7ab288a7149758")
                .try_into()
                .unwrap();

        verify_stork_evm_signature(
            &stork_pubkey,
            "BTCUSD",
            1_722_632_569_208_762_117,
            62_507_457_175_499_998_000_000,
            &merkle_root,
            &alg_hash,
            &r,
            &s,
            0x1c,
        )
        .unwrap();

        // Wrong symbol must fail (binds signed asset ID to PDA symbol).
        assert!(verify_stork_evm_signature(
            &stork_pubkey,
            "SOLUSD",
            1_722_632_569_208_762_117,
            62_507_457_175_499_998_000_000,
            &merkle_root,
            &alg_hash,
            &r,
            &s,
            0x1c,
        )
        .is_err());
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
