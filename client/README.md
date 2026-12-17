# ephemeral-oracle-client

Read price feeds of the [MagicBlock real-time pricing oracle](https://github.com/magicblock-labs/real-time-pricing-oracle),
on-chain or off-chain, with millisecond publish times. `no_std`, no dependencies.

## Example

Find the SOL/USD feed, fetch it from the Ephemeral Rollup, and read its price
and publish time. The example also uses `solana-pubkey` (with its `curve25519`
feature) and `solana-rpc-client`.

```rust,ignore
use ephemeral_oracle_client::{Price, PROGRAM_ID};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;

// A feed's address is derived from its provider and symbol.
// A Pyth Lazer symbol is the feed ID: SOL/USD is 6.
let (feed, _) = Pubkey::find_program_address(
    &[b"price_feed", b"pyth-lazer", b"6"],
    &Pubkey::new_from_array(PROGRAM_ID),
);

let account = RpcClient::new("https://devnet.magicblock.app").get_account(&feed)?;
let price = Price::from_account(&account.owner.to_bytes(), &account.data)
    .ok_or("the feed has no price")?;

let sol_usd = price.price as f64 / 10f64.powi(price.decimals);
println!("SOL/USD is {sol_usd}, published at {} ms", price.publish_time_ms);
```

For another asset, use its ID from the
[Pyth Lazer feed list](https://github.com/magicblock-labs/real-time-pricing-oracle/blob/main/pyth_lazer_list.json):
BTC/USD is `b"1"` and ETH/USD is `b"2"`. Stork feeds use the provider
`b"stork-oracle"` and the Stork asset ID, such as `b"SOLUSD"`.

## Reading a price

`Price::from_account` takes the owner and data of the feed account. It returns
`None` unless the oracle program owns the account, the data is a price feed, and
a price has been published to it. It does not know which feed you expect or how
old a price you accept: check the address and `publish_time_ms` yourself.

The real value of a price is `price / 10^decimals`. `publish_time_ms` is in Unix
milliseconds; feeds created before millisecond timestamps report whole seconds.

In a Solana program, read the feed in the Ephemeral Rollup, where the oracle
program owns it:

```rust,ignore
let price = Price::from_account(&feed.owner.to_bytes(), &feed.try_borrow_data()?);
```

## Existing integrations

Programs that read a feed as a Pyth `PriceUpdateV2` keep working unchanged. To
also get the millisecond publish time, add one call on the same account data:

```rust,ignore
let update = PriceUpdateV2::try_deserialize_unchecked(&mut data.as_ref())?;
let price = update.get_price_no_older_than(&Clock::get()?, 60, &feed_id)?;

// `None` on feeds created before millisecond timestamps.
let publish_time_ms = ephemeral_oracle_client::publish_time_ms(&data)
    .unwrap_or(price.publish_time * 1_000);
```
