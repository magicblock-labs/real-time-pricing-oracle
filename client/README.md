# ephemeral-oracle-client

Read price feeds of the [MagicBlock real-time pricing oracle](https://github.com/magicblock-labs/real-time-pricing-oracle),
on-chain or off-chain, with millisecond publish times. `no_std`, no dependencies.

```rust
use ephemeral_oracle_client::Price;

/// Returns the feed's price unless it is older than `max_age_ms`.
/// `owner` and `data` are those of the feed account.
fn fresh_price(owner: &[u8; 32], data: &[u8], now_ms: i64, max_age_ms: i64) -> Option<Price> {
    Price::from_account(owner, data).filter(|price| now_ms - price.publish_time_ms <= max_age_ms)
}
```

`Price::from_account` returns `None` unless the oracle program owns the account,
the data is a price feed, and a price has been published to it. It does not know
which feed you expect or how old a price you accept: pin the feed address and
bound `publish_time_ms` yourself.

The real value of a price is `price / 10^decimals`. Feeds created before
millisecond timestamps report `publish_time_ms` in whole seconds.

In a Solana program, read the feed in the Ephemeral Rollup, where the oracle
program owns it:

```rust,ignore
let price = Price::from_account(&feed.owner.to_bytes(), &feed.try_borrow_data()?);
```
