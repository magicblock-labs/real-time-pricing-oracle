# Real-time Pricing Oracle

The oracle publishes [Pyth Lazer](https://docs.pyth.network/lazer) and
[Stork](https://www.stork.network/) prices to feed accounts in an Ephemeral Rollup
(ER). The Solana program manages the feed accounts; the publisher reads the
upstream WebSockets and writes price updates to an MBV V2 validator.

## Running the publisher

The program and publisher must be upgraded together. The new program only
accepts signed price updates, and the new publisher requires the new
instructions.

Stop the old publisher before the upgraded program becomes active on its ER.
Confirm the ER is running the new revision (including any preloaded binary),
then start one signed publisher and read back an advancing feed with the
expected price and source time.

Existing 134-byte feeds can receive signed updates in place. No undelegation
or resize is required for the cutover.

Set `ORACLE_PRIVATE_KEY` and `ORACLE_AUTH_HEADER` in the process environment, then
point the publisher at the target validator's RPC:

```bash
cargo run --release -- --ws-urls "ws_url1,ws_url2" --cluster "$ER_RPC_URL" --catalog
```

`--catalog` subscribes to the checked-in Pyth feeds at their configured cadences
(chunked only when a channel exceeds `ORACLE_BATCH_SIZE`).
To publish a subset, use `--price-feeds BTCUSD,SOLUSD` instead; this defaults to
the 50 ms upstream channel. Ordered WebSocket URLs are failover endpoints.
Use `--provider stork` when the primary subscription is Stork only. To include
Stork alongside Pyth, set `ORACLE_STORK_WS_URLS`,
`ORACLE_STORK_AUTH_HEADER`, and `ORACLE_STORK_PRICE_FEEDS`.

The publisher keeps the newest pending observation per feed. It sends one
signed Pyth envelope at a time and batches Stork separately. One send RPC is
active per ER; signature resolution or retry backoff for one provider does not
prevent the other provider from sending. Transaction success counts execution,
not whether every selected feed was newer than its on-chain watermark.

Unavailable feed accounts are re-probed every 30 seconds, including on startup,
and their pending observations are kept. A send whose outcome remains unknown
after 90 seconds is reported separately from an expired transaction.

`ORACLE_BATCH_SIZE` caps Pyth subscription chunks and feed accounts per batch
(default 127). Stork is capped further based on its per-feed verification cost.
`ORACLE_COMPUTE_UNITS` sets the limit per transaction (default 1,000,000).
Validate sizing on the target MBV V2 runtime before cutover.

## Consuming price data in a Solana program

The signed update instructions verify upstream cryptographic signatures before
writing prices:
- **Pyth Lazer** updates (`update_pyth_feeds`) verify Ed25519 signatures via the
  native `Ed25519` precompile against Pyth's read-only `Storage` account
  (`3rdJbqfnagQ4yx9HXJViD4zc4xpiSqmFsKpPuSCQVyQL`).
- **Stork** updates (`update_stork_feeds`) verify secp256k1 EIP-191 signatures
  against Stork's read-only `stork_config` account
  (`2Fp5dQCk7zNGxyFjKifxU79YYD1UJrQnT2YBwVoK4npa`). The first accepted
  signed update to a legacy Stork account configured with 18 decimals sets
  its price and exponent to the 12-decimal representation together.

Pyth price age comes from the signed per-feed update time, not the envelope
delivery time. The receiver layout alone does not establish that a price
already on the account came from a signed write.

When reading a price in the ER, require the expected feed PDA and oracle
program owner. The account keeps the exact Pyth receiver field layout in bytes
`0..133` under the `PriceUpdateV3` discriminator, so existing consumers using
`PriceUpdateV2::try_deserialize_unchecked` continue working unchanged. Accounts
with length `>= 141` bytes, including 144-byte feeds, also store the millisecond
source timestamp (`publish_time_ms: i64`, little-endian) at bytes `133..141` after
their first accepted signed update. Legacy 134-byte accounts compare times
at second granularity and cannot enforce ordering within a second.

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

The dependency-free [`ephemeral-oracle-client`](client) crate checks the owner
and the layout, and returns the price with its millisecond publish time:

```rust
let price = Price::from_account(&feed.owner.to_bytes(), &feed.try_borrow_data()?);
```

Programs that keep reading `PriceUpdateV2` can call
`ephemeral_oracle_client::publish_time_ms(&data)` instead of reading the offset
by hand.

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
Set `PROVIDER_ENDPOINT` and, if needed, `WS_ENDPOINT` to a disposable ER
backed by the same fixture-loaded base validator to enable the ER-specific
check. The ER must see the built test program, the confined feed accounts
delegated by the preceding tests, and the Pyth and Stork config fixtures from
`Anchor.toml`. Without `PROVIDER_ENDPOINT`, the suite uses only the local base
validator.

```bash
cd program/ephemeral-oracle
anchor test --validator legacy -- --features test-mode
```



