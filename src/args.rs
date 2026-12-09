use std::env;

use clap::{
    builder::{PossibleValuesParser, TypedValueParser},
    Parser,
};

#[derive(Parser)]
pub struct Args {
    #[arg(long, env = "ORACLE_PRIVATE_KEY", hide_env_values = true)]
    pub private_key: String,
    #[arg(long, env = "ORACLE_AUTH_HEADER", hide_env_values = true)]
    pub auth_header: String,
    /// Comma-separated WebSocket endpoints (defaults to ORACLE_WS_URLS).
    #[arg(long, value_delimiter = ',')]
    ws_urls: Vec<String>,
    #[arg(long, conflicts_with = "ws_urls", hide = true)]
    ws_url: Option<String>,
    #[arg(
        long,
        env = "SOLANA_CLUSTER",
        default_value = "https://devnet.magicblock.app/"
    )]
    pub cluster: String,
    #[arg(
        long,
        env = "ORACLE_PRICE_FEEDS",
        value_delimiter = ',',
        conflicts_with = "catalog"
    )]
    pub price_feeds: Vec<String>,
    #[arg(long, env = "ORACLE_CHANNEL", ignore_case = true, value_parser = PossibleValuesParser::new([
        "real_time", "fixed_rate@1ms", "fixed_rate@50ms", "fixed_rate@200ms",
    ]).map(|value| value.to_ascii_lowercase()))]
    pub channel: Option<String>,
    /// Publish the checked-in Pyth catalog, grouped by its upstream channels.
    #[arg(long, conflicts_with = "channel")]
    pub catalog: bool,
    #[arg(long, env = "ORACLE_STORK_WS_URLS", value_delimiter = ',', requires_all = ["stork_auth_header", "stork_price_feeds"])]
    pub stork_ws_urls: Vec<String>,
    #[arg(
        long,
        env = "ORACLE_STORK_AUTH_HEADER",
        hide_env_values = true,
        requires = "stork_ws_urls"
    )]
    pub stork_auth_header: Option<String>,
    #[arg(
        long,
        env = "ORACLE_STORK_PRICE_FEEDS",
        value_delimiter = ',',
        requires = "stork_ws_urls"
    )]
    pub stork_price_feeds: Vec<String>,
    /// Maximum number of feeds in a transaction; reduce if required by the target.
    // Legacy allows 255 keys, including the payer, oracle and compute budget program.
    #[arg(long, env = "ORACLE_BATCH_SIZE", default_value_t = 127, value_parser = clap::value_parser!(u32).range(1..=252))]
    pub batch_size: u32,
    #[arg(long, env = "ORACLE_COMPUTE_UNITS", default_value_t = 1_000_000, value_parser = clap::value_parser!(u32).range(1..=1_400_000))]
    pub compute_units: u32,
}

impl Args {
    pub fn upstream_urls(&self) -> Vec<String> {
        // Only explicit flags conflict. Prefer the list over the legacy single URL.
        if !self.ws_urls.is_empty() {
            return self.ws_urls.clone();
        }
        if let Ok(urls) = env::var("ORACLE_WS_URLS") {
            return urls
                .split(',')
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
                .collect();
        }
        self.ws_url
            .clone()
            .or_else(|| env::var("ORACLE_WS_URL").ok())
            .into_iter()
            .collect()
    }
}
