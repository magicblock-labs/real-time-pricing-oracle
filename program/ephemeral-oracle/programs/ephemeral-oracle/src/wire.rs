// Shared by the program and the publisher without linking Anchor into the publisher.
use super::{pubkey, AnchorDeserialize, AnchorSerialize, Pubkey};
use pyth_lazer_protocol::{
    message::format_magics_le::SOLANA_FORMAT_MAGIC,
    payload::{PayloadFeedData, PayloadPropertyValue},
};

pub const ORACLE_ID: Pubkey = pubkey!("PriCems5tHihc6UDXDjzjeawomAwBduWMGAi8ZUjppd");
pub const PYTH_STORAGE_ID: Pubkey = pubkey!("3rdJbqfnagQ4yx9HXJViD4zc4xpiSqmFsKpPuSCQVyQL");
pub const STORK_CONFIG_ID: Pubkey = pubkey!("2Fp5dQCk7zNGxyFjKifxU79YYD1UJrQnT2YBwVoK4npa");
pub const FEED_DISCRIMINATOR: [u8; 8] = [234, 161, 14, 36, 172, 239, 15, 232];
pub const UPDATE_PYTH_FEEDS: [u8; 8] = [174, 54, 141, 242, 99, 127, 178, 222];
pub const UPDATE_STORK_FEEDS: [u8; 8] = [221, 61, 144, 21, 101, 255, 34, 128];
pub const PRICE_OUT_OF_RANGE_ERROR: u32 = 6001;
pub const INVALID_SIGNATURE_ERROR: u32 = 6003;
pub const UNTRUSTED_SIGNER_ERROR: u32 = 6004;

pub const SEED_PREFIX: &[u8] = b"price_feed";
pub const PYTH_PROVIDER_SEED: &[u8] = b"pyth-lazer";
pub const STORK_PROVIDER_SEED: &[u8] = b"stork-oracle";
pub const MAX_FUTURE_DRIFT_SECS: u64 = 60;
const PYTH_MESSAGE_OFFSET: usize = UPDATE_PYTH_FEEDS.len() + 4; // Borsh Vec length
const PYTH_SIGNATURE_OFFSET: usize = 4;
const PYTH_PUBKEY_OFFSET: usize = PYTH_SIGNATURE_OFFSET + 64;
const PYTH_PAYLOAD_LEN_OFFSET: usize = PYTH_PUBKEY_OFFSET + 32;
pub const PYTH_HEADER_LEN: usize = PYTH_PAYLOAD_LEN_OFFSET + 2;

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct PythBatch {
    /// Original provider envelope. The precompile refers to these bytes in place.
    pub message: Vec<u8>,
    /// One target per remaining account, in strictly ascending PDA order.
    pub targets: Vec<PythFeedTarget>,
    pub ed25519_instruction_index: u16,
}

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct PythFeedTarget {
    pub feed_id: u32,
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct StorkFeedUpdate {
    pub symbol: String,
    pub bump: u8,
    pub price: StorkSignedPrice,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct StorkSignedPrice {
    pub timestamp_ns: u64,
    pub quantized_value: i128,
    pub publisher_merkle_root: [u8; 32],
    pub value_compute_alg_hash: [u8; 32],
    pub r: [u8; 32],
    pub s: [u8; 32],
    pub v: u8,
}

/// Returns the signed source time (ns), mantissa, and decimal places.
pub fn pyth_price(feed: &PayloadFeedData) -> Option<(u64, i64, i32)> {
    let mut price = None;
    let mut decimals = None;
    let mut timestamp_ns = None;
    for property in &feed.properties {
        match property {
            PayloadPropertyValue::Price(Some(value)) => price = Some(value.mantissa_i64()),
            PayloadPropertyValue::Exponent(exponent) => decimals = Some(-i32::from(*exponent)),
            PayloadPropertyValue::FeedUpdateTimestamp(Some(time)) => {
                timestamp_ns = time.as_micros().checked_mul(1_000);
            }
            _ => {}
        }
    }
    // Envelope time is delivery time; never substitute it for a carried-forward price.
    let timestamp_ns = timestamp_ns?;
    if timestamp_ns == 0 {
        return None;
    }
    Some((timestamp_ns, price?, decimals?))
}

/// Borrow the original signed envelope; the caller verifies its signature before writing.
pub struct PythEnvelope<'a> {
    #[allow(dead_code, reason = "Only the program checks the upstream signer")]
    pub signer: &'a [u8; 32],
    pub payload: &'a [u8],
}

impl<'a> PythEnvelope<'a> {
    pub fn parse(message: &'a [u8]) -> Option<Self> {
        let (header, payload) = message.split_at_checked(PYTH_HEADER_LEN)?;
        if header[..PYTH_SIGNATURE_OFFSET] != SOLANA_FORMAT_MAGIC.to_le_bytes() {
            return None;
        }
        let len_bytes = header[PYTH_PAYLOAD_LEN_OFFSET..].try_into().ok()?;
        let payload_len = u16::from_le_bytes(len_bytes);
        if payload.len() != usize::from(payload_len) {
            return None;
        }
        let signer = header[PYTH_PUBKEY_OFFSET..PYTH_PAYLOAD_LEN_OFFSET]
            .try_into()
            .ok()?;
        Some(Self { signer, payload })
    }

    /// The precompile must verify the exact envelope at the start of the update's arguments.
    pub fn signature_offsets(&self, update_index: u16) -> [u8; 16] {
        // Three (offset, instruction index) references in Solana's Ed25519 layout.
        let fields = [
            (PYTH_MESSAGE_OFFSET + PYTH_SIGNATURE_OFFSET) as u16,
            update_index,
            (PYTH_MESSAGE_OFFSET + PYTH_PUBKEY_OFFSET) as u16,
            update_index,
            (PYTH_MESSAGE_OFFSET + PYTH_HEADER_LEN) as u16,
            self.payload.len() as u16,
            update_index,
        ];
        let mut data = [0; 16];
        data[0] = 1;
        for (bytes, field) in data[2..].chunks_exact_mut(2).zip(fields) {
            bytes.copy_from_slice(&field.to_le_bytes());
        }
        data
    }
}

pub fn pyth_instruction_message(data: &[u8], len: usize) -> Option<&[u8]> {
    data.get(PYTH_MESSAGE_OFFSET..PYTH_MESSAGE_OFFSET.checked_add(len)?)
}
