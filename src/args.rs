use std::env;

use clap::{
    builder::{PossibleValuesParser, TypedValueParser},
    Parser,
};

use crate::Result;

#[derive(Parser, Debug)]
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
    /// Comma-separated feed names when not using --catalog (defaults to SOLUSD).
    #[arg(long, env = "ORACLE_PRICE_FEEDS", value_delimiter = ',')]
    pub price_feeds: Vec<String>,
    #[arg(
        long,
        env = "ORACLE_CHANNEL",
        ignore_case = true,
        value_parser = PossibleValuesParser::new([
            "real_time", "fixed_rate@1ms", "fixed_rate@50ms", "fixed_rate@200ms",
        ]).map(|value| value.to_ascii_lowercase())
    )]
    pub channel: Option<String>,
    /// Publish the checked-in Pyth catalog, grouped by its upstream channels.
    /// Takes precedence over ORACLE_PRICE_FEEDS and ORACLE_CHANNEL if present in env.
    #[arg(long)]
    pub catalog: bool,
    #[arg(long, env = "ORACLE_STORK_WS_URLS", value_delimiter = ',')]
    pub stork_ws_urls: Vec<String>,
    #[arg(long, env = "ORACLE_STORK_AUTH_HEADER", hide_env_values = true)]
    pub stork_auth_header: Option<String>,
    #[arg(long, env = "ORACLE_STORK_PRICE_FEEDS", value_delimiter = ',')]
    pub stork_price_feeds: Vec<String>,
    /// Maximum number of feeds in a transaction; reduce if required by the target.
    // Legacy allows 255 keys, including payer, compute budget, ed25519, oracle, pyth_storage, and sysvar_instructions.
    #[arg(
        long,
        env = "ORACLE_BATCH_SIZE",
        default_value_t = 127,
        value_parser = clap::value_parser!(u32).range(1..=249)
    )]
    pub batch_size: u32,
    #[arg(
        long,
        env = "ORACLE_COMPUTE_UNITS",
        default_value_t = 1_000_000,
        value_parser = clap::value_parser!(u32).range(1..=1_400_000)
    )]
    pub compute_units: u32,
}

impl Args {
    pub fn upstream_urls(&self) -> Vec<String> {
        self.resolve_upstream_urls(
            env::var("ORACLE_WS_URLS").ok().as_deref(),
            env::var("ORACLE_WS_URL").ok().as_deref(),
        )
    }

    fn resolve_upstream_urls(&self, env_urls: Option<&str>, env_url: Option<&str>) -> Vec<String> {
        let cli_urls = clean_list(&self.ws_urls);
        if !cli_urls.is_empty() {
            return cli_urls;
        }
        if let Some(urls) = env_urls.map(split_csv).filter(|urls| !urls.is_empty()) {
            return urls;
        }
        if let Some(url) = self
            .ws_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            return vec![url.to_owned()];
        }
        env_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(|url| vec![url.to_owned()])
            .unwrap_or_default()
    }

    pub fn cleaned_price_feeds(&self) -> Vec<String> {
        clean_list(&self.price_feeds)
    }

    pub fn stork_config(&self) -> Result<Option<(Vec<String>, String, Vec<String>)>> {
        let urls = clean_list(&self.stork_ws_urls);
        let auth = self
            .stork_auth_header
            .as_deref()
            .map(str::trim)
            .filter(|auth| !auth.is_empty())
            .map(str::to_owned);
        let feeds = clean_list(&self.stork_price_feeds);

        if urls.is_empty() && auth.is_none() && feeds.is_empty() {
            return Ok(None);
        }
        if urls.is_empty() || auth.is_none() || feeds.is_empty() {
            return Err(
                "stork requires ORACLE_STORK_WS_URLS, ORACLE_STORK_AUTH_HEADER, and ORACLE_STORK_PRICE_FEEDS"
                    .into(),
            );
        }
        Ok(Some((urls, auth.unwrap(), feeds)))
    }
}

fn split_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn clean_list(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args<'a>(extra: &[&'a str]) -> Args {
        let mut argv = vec![
            "ephemeral-pricing-oracle",
            "--private-key",
            "dummy",
            "--auth-header",
            "Bearer token",
        ];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).expect("args should parse")
    }

    #[test]
    fn catalog_coexists_with_price_feeds_and_channel() {
        let args = base_args(&[
            "--catalog",
            "--price-feeds",
            "SOLUSD,BTCUSD",
            "--channel",
            "fixed_rate@50ms",
        ]);
        assert!(args.catalog);
        assert_eq!(args.cleaned_price_feeds(), vec!["SOLUSD", "BTCUSD"]);
        assert_eq!(args.channel.as_deref(), Some("fixed_rate@50ms"));
    }

    #[test]
    fn empty_ws_urls_falls_back_to_single_url_and_drops_trailing_commas() {
        let args = base_args(&[]);
        assert_eq!(
            args.resolve_upstream_urls(Some(" , "), Some("wss://fallback.example")),
            vec!["wss://fallback.example"]
        );
        assert_eq!(
            args.resolve_upstream_urls(Some("wss://a.example, wss://b.example,"), Some("wss://c")),
            vec!["wss://a.example", "wss://b.example"]
        );
        assert!(args.resolve_upstream_urls(Some(""), Some("  ")).is_empty());
    }

    #[test]
    fn stork_config_requires_all_or_none() {
        let empty = base_args(&[]);
        assert!(empty.stork_config().unwrap().is_none());

        let partial = base_args(&["--stork-ws-urls", "wss://stork.example"]);
        assert!(partial.stork_config().is_err());

        let complete = base_args(&[
            "--stork-ws-urls",
            "wss://stork.example,",
            "--stork-auth-header",
            "Basic abc",
            "--stork-price-feeds",
            "SOLUSD, BTCUSD,",
        ]);
        let (urls, auth, feeds) = complete.stork_config().unwrap().unwrap();
        assert_eq!(urls, vec!["wss://stork.example"]);
        assert_eq!(auth, "Basic abc");
        assert_eq!(feeds, vec!["SOLUSD", "BTCUSD"]);
    }
}
