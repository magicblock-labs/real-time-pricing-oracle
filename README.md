# Real-time Pricing Oracle

This repository contains a Solana program designed to inject price feeds into ephemeral rollups. It includes a chain pusher that subscribes to and posts price updates on-chain, as well as an example of how to consume price data in a Solana program.

Currently supports:
- [Pyth Lazer](https://docs.pyth.network/lazer)
- [Stork price feeds](https://www.stork.network/)


## Overview

The project is structured as follows:

- Solana Program: A program that allow to create and update price feeds in the ephemeral rollups.
- Chain Pusher: A component that subscribes to price updates from a price feed and posts these updates on-chain.
- Example Consumer: An example demonstrating how to consume and utilize the price data within a Solana program.

## Running the chain pusher

```bash
cargo run -- --auth-header "Bearer <your_auth_token>" --ws-urls "ws_url1,ws_url2" --cluster "https://devnet.magicblock.app"
```

## Consuming price data in a Solana program

The oracle program verifies upstream cryptographic signatures on-chain before
writing prices:
- **Pyth Lazer** updates (`update_pyth_feeds`) verify Ed25519 signatures via the
  native `Ed25519` precompile against Pyth's read-only `Storage` account
  (`3rdJbqfnagQ4yx9HXJViD4zc4xpiSqmFsKpPuSCQVyQL`).
- **Stork** updates (`update_stork_feeds`) verify secp256k1 EIP-191 signatures
  against Stork's read-only `stork_config` account
  (`2Fp5dQCk7zNGxyFjKifxU79YYD1UJrQnT2YBwVoK4npa`).

When reading a price in the ER, require the expected feed PDA and oracle
program owner. The account keeps the exact Pyth receiver field layout in bytes
`0..133` under the `PriceUpdateV3` discriminator, so existing consumers using
`PriceUpdateV2::try_deserialize_unchecked` continue working unchanged. Accounts
with length `>= 141` bytes (all 144-byte feeds, including legacy 134-byte feeds
migrated via `resize_price_feed`) additionally store the signed millisecond source
timestamp (`publish_time_ms: i64`, little-endian) at bytes `133..141`.

```rust
use anchor_lang::prelude::*;
use pyth_solana_receiver_sdk::price_update::PriceUpdateV2;

const ORACLE_PROGRAM: Pubkey = pubkey!("PriCems5tHihc6UDXDjzjeawomAwBduWMGAi8ZUjppd");
const SOL_USD_FEED: Pubkey = pubkey!("ENYwebBThHzmzwPLAQvCucUTsjyfBSZdD9ViXksS4jPu");
const PRICE_UPDATE_V3: [u8; 8] = [234, 161, 14, 36, 172, 239, 15, 232];
const PUBLISH_TIME_MS_OFFSET: usize = 133;

#[derive(Accounts)]
pub struct ReadPrice<'info> {
    /// CHECK: The address and owner are checked here; the handler checks the discriminator.
    #[account(address = SOL_USD_FEED, owner = ORACLE_PROGRAM)]
    pub feed: UncheckedAccount<'info>,
}

pub fn read_price(ctx: Context<ReadPrice>) -> Result<()> {
    let data = ctx.accounts.feed.try_borrow_data()?;
    require!(
        data.starts_with(&PRICE_UPDATE_V3),
        anchor_lang::error::ErrorCode::AccountDiscriminatorMismatch
    );
    let update = PriceUpdateV2::try_deserialize_unchecked(&mut data.as_ref())?;
    let price = update.get_price_no_older_than(&Clock::get()?, 60, &SOL_USD_FEED.to_bytes())?;
    let publish_time_ms = data
        .get(PUBLISH_TIME_MS_OFFSET..PUBLISH_TIME_MS_OFFSET + 8)
        .and_then(|slice| <[u8; 8]>::try_from(slice).ok())
        .map(i64::from_le_bytes)
        .filter(|&ms| ms > 0);
    msg!("SOL/USD: {} * 10^(-{}) @ {:?}ms", price.price, price.exponent, publish_time_ms);
    Ok(())
}
```

This example assumes the feed ID was set to the PDA at initialization, as in the
[program example](program/ephemeral-oracle/programs/ephemeral-oracle/src/lib.rs).
Use the configured feed ID if it differs. Existing feeds store decimal places
as a positive exponent (for example, `8`), so divide the integer price by
`10^exponent`.

## Example Price Feeds

| Asset Pair | Feed Provider | Address                                          |
|------------|---------------|--------------------------------------------------|
| SOL/USD    | Pyth Lazer    | [ENYwebBThHzmzwPLAQvCucUTsjyfBSZdD9ViXksS4jPu](https://explorer.solana.com/address/ENYwebBThHzmzwPLAQvCucUTsjyfBSZdD9ViXksS4jPu?cluster=custom&customUrl=https%3A%2F%2Fdevnet.magicblock.app) |
| BTC/USD    | Pyth Lazer    | [71wtTRDY8Gxgw56bXFt2oc6qeAbTxzStdNiC425Z51sr](https://explorer.solana.com/address/71wtTRDY8Gxgw56bXFt2oc6qeAbTxzStdNiC425Z51sr?cluster=custom&customUrl=https%3A%2F%2Fdevnet.magicblock.app) |
| ETH/USD    | Pyth Lazer    | [5vaYr1hpv8yrSpu8w3K95x22byYxUJCCNCSYJtqVWPvG](https://explorer.solana.com/address/5vaYr1hpv8yrSpu8w3K95x22byYxUJCCNCSYJtqVWPvG?cluster=custom&customUrl=https%3A%2F%2Fdevnet.magicblock.app) |
| USDC/USD   | Pyth Lazer    | [Ekug3x6hs37Mf4XKCDptvRVCSCjJCAD7LKmKQXBAa541](https://explorer.solana.com/address/Ekug3x6hs37Mf4XKCDptvRVCSCjJCAD7LKmKQXBAa541?cluster=custom&customUrl=https%3A%2F%2Fdevnet.magicblock.app) |

## Demo

https://realtime-price-tracker.vercel.app/

### Subscribe to a price feed

Connect:

```bash
wscat -c "wss://devnet.magicblock.app"
```

Subscribe:

```bash
{"jsonrpc":"2.0","id":1,"method":"accountSubscribe","params":["ENYwebBThHzmzwPLAQvCucUTsjyfBSZdD9ViXksS4jPu",{"encoding":"jsonParsed","commitment":"confirmed"}]}
```

### Running tests

The suite was verified with Node.js 22. Run it against disposable state.
Set `PROVIDER_ENDPOINT` and, if needed,
`WS_ENDPOINT` to a disposable ER to enable the ER-specific check; without
`PROVIDER_ENDPOINT`, the suite only uses the local base validator.

```bash
cd program/ephemeral-oracle
anchor test --validator legacy -- --features test-mode
```



