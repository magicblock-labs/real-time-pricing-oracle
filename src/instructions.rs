use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::{pubkey, Pubkey};

use crate::feed::{Feed, Price};

pub const ID: Pubkey = pubkey!("PriCems5tHihc6UDXDjzjeawomAwBduWMGAi8ZUjppd");
pub const FEED_DISCRIMINATOR: [u8; 8] = [234, 161, 14, 36, 172, 239, 15, 232];

// Anchor's global:update_price_feeds discriminator.
const UPDATE_FEEDS: [u8; 8] = [119, 136, 90, 195, 156, 75, 120, 25];

/// Rows and writable accounts must follow the same ascending PDA order.
pub fn update_price_feeds<'a>(
    payer: Pubkey,
    updates: impl ExactSizeIterator<Item = (&'a Feed, Price)>,
) -> Instruction {
    let mut accounts = Vec::with_capacity(updates.len() + 1);
    accounts.push(AccountMeta::new_readonly(payer, true));
    let mut data = UPDATE_FEEDS.to_vec();
    data.extend_from_slice(&(updates.len() as u32).to_le_bytes());
    for (feed, price) in updates {
        accounts.push(AccountMeta::new(feed.address, false));
        // Match the fields of the program's FeedUpdate in Borsh order.
        borsh::to_writer(&mut data, &(&feed.provider, &feed.symbol, &price))
            .expect("writing to a Vec cannot fail");
    }
    Instruction {
        program_id: ID,
        accounts,
        data,
    }
}
