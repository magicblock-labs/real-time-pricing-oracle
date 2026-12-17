use anchor_lang::prelude::*;
use solana_keccak_hasher as keccak;
use solana_secp256k1_recover::secp256k1_recover;

use crate::{
    state::{apply_verified_update, verify_feed_pda, SourcePrice, SourceScale},
    wire::{StorkSignedPrice, STORK_CONFIG_ID, STORK_PROVIDER_SEED},
    OracleError, StorkFeedUpdate,
};

pub const STORK_PROGRAM_ID: Pubkey = pubkey!("stork1JUZMKYgjNagHiK2KdMmb42iTnYe9bYUCDUk8n");
const STORK_CONFIG_DISCRIMINATOR: [u8; 8] = [0x93, 0x0c, 0x91, 0x11, 0xee, 0x38, 0x40, 0xc4];
// Anchor discriminator (8 bytes) and the config authority (32 bytes).
const STORK_EVM_PUBKEY_OFFSET: usize = 40;
const STORK_CONFIG_MIN_LEN: usize = STORK_EVM_PUBKEY_OFFSET + 20;
const SIGNED_HASH_PREFIX: &[u8] = b"\x19Ethereum Signed Message:\n32";

pub(crate) fn apply_batch<'info>(
    config: &AccountInfo,
    updates: &[StorkFeedUpdate],
    accounts: &'info [AccountInfo<'info>],
    clock: &Clock,
) -> Result<()> {
    let signer = read_stork_evm_pubkey(config)?;
    for (update, account) in updates.iter().zip(accounts) {
        verify_feed_pda(
            account,
            STORK_PROVIDER_SEED,
            update.symbol.as_bytes(),
            update.bump,
        )?;
        let price = verify_stork_evm_signature(&signer, update)?;
        apply_verified_update(account, clock, price)?;
    }
    Ok(())
}

fn read_stork_evm_pubkey(stork_config: &AccountInfo) -> Result<[u8; 20]> {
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
    let address: [u8; 20] = data[STORK_EVM_PUBKEY_OFFSET..STORK_CONFIG_MIN_LEN]
        .try_into()
        .map_err(|_| error!(OracleError::InvalidOracleConfig))?;
    require!(address != [0; 20], OracleError::InvalidOracleConfig);
    Ok(address)
}

fn verify_stork_evm_signature(
    stork_evm_pubkey: &[u8; 20],
    update: &StorkFeedUpdate,
) -> Result<SourcePrice> {
    let price = &update.price;
    let encoded_asset_id = keccak::hash(update.symbol.as_bytes()).to_bytes();
    // Hash the raw value and the asset ID derived from the target's symbol.
    let msg_hash = stork_message_hash(stork_evm_pubkey, &encoded_asset_id, price);

    let recovery_id = match price.v {
        27 => 0u8,
        28 => 1u8,
        _ => return err!(OracleError::InvalidSignature),
    };

    let mut eip191 = [0; SIGNED_HASH_PREFIX.len() + 32];
    let (prefix, hash) = eip191.split_at_mut(SIGNED_HASH_PREFIX.len());
    prefix.copy_from_slice(SIGNED_HASH_PREFIX);
    hash.copy_from_slice(&msg_hash);
    let recoverable_hash = keccak::hash(&eip191).to_bytes();

    let mut rs = [0u8; 64];
    rs[..32].copy_from_slice(&price.r);
    rs[32..].copy_from_slice(&price.s);

    let recovered = secp256k1_recover(&recoverable_hash, recovery_id, &rs)
        .map_err(|_| error!(OracleError::InvalidSignature))?;
    // An EVM address is the low 20 bytes of the hashed public key.
    let eth_hash = keccak::hash(&recovered.to_bytes()).to_bytes();
    require!(
        &eth_hash[12..] == stork_evm_pubkey,
        OracleError::InvalidSignature
    );
    Ok(SourcePrice {
        timestamp_ns: price.timestamp_ns,
        mantissa: price.quantized_value,
        scale: SourceScale::Stork,
    })
}

fn stork_message_hash(
    signer: &[u8; 20],
    asset_id: &[u8; 32],
    price: &StorkSignedPrice,
) -> [u8; 32] {
    // Stork signs the packed EVM representation: the 20-byte signer address,
    // then five words. The timestamp is zero-extended and the int256 is sign-extended.
    let mut preimage = [0; 20 + 5 * 32];
    preimage[..20].copy_from_slice(signer);
    preimage[20..52].copy_from_slice(asset_id);
    preimage[76..84].copy_from_slice(&price.timestamp_ns.to_be_bytes());
    if price.quantized_value < 0 {
        preimage[84..100].fill(0xff);
    }
    preimage[100..116].copy_from_slice(&price.quantized_value.to_be_bytes());
    preimage[116..148].copy_from_slice(&price.publisher_merkle_root);
    preimage[148..180].copy_from_slice(&price.value_compute_alg_hash);
    keccak::hash(&preimage).to_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::decode_hex;

    #[test]
    fn verifies_official_stork_evm_vector() {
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

        let mut update = StorkFeedUpdate {
            symbol: "BTCUSD".into(),
            bump: 0,
            price: StorkSignedPrice {
                timestamp_ns: 1_722_632_569_208_762_117,
                quantized_value: 62_507_457_175_499_998_000_000,
                publisher_merkle_root: merkle_root,
                value_compute_alg_hash: alg_hash,
                r,
                s,
                v: 0x1c,
            },
        };
        verify_stork_evm_signature(&stork_pubkey, &update).unwrap();

        update.symbol = "SOLUSD".into();
        assert!(verify_stork_evm_signature(&stork_pubkey, &update).is_err());
    }
}
