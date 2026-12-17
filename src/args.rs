use std::{
    env,
    path::{Path, PathBuf},
};

use clap::Parser;

use crate::{
    feed::{Channel, Provider},
    Result,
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
    /// Comma-separated feed names when not using --catalog (defaults to SOLUSD).
    #[arg(long, conflicts_with = "catalog", value_delimiter = ',')]
    price_feeds: Vec<String>,
    #[arg(long, conflicts_with = "catalog")]
    channel: Option<String>,
    /// Provider for the primary subscription (defaults to Pyth).
    #[arg(long, value_enum, conflicts_with = "catalog", default_value = "pyth")]
    provider: Provider,
    /// Publish the built-in Pyth catalog or load one from PATH.
    #[arg(long, value_name = "PATH")]
    catalog: Option<Option<PathBuf>>,
    #[arg(long, env = "ORACLE_STORK_WS_URLS", value_delimiter = ',')]
    stork_ws_urls: Vec<String>,
    #[arg(long, env = "ORACLE_STORK_AUTH_HEADER", hide_env_values = true)]
    stork_auth_header: Option<String>,
    #[arg(long, env = "ORACLE_STORK_PRICE_FEEDS", value_delimiter = ',')]
    stork_price_feeds: Vec<String>,
    /// Maximum number of feeds per transaction.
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

pub enum PrimaryFeeds<'a> {
    Catalog(Option<&'a Path>),
    Pyth {
        channel: Channel,
        names: Vec<String>,
    },
    Stork(Vec<String>),
}

pub struct StorkConfig {
    pub urls: Vec<String>,
    pub auth: String,
    pub feeds: Vec<String>,
}

impl Args {
    pub fn upstream_urls(&self) -> Vec<String> {
        self.resolve_upstream_urls(
            env::var("ORACLE_WS_URLS").ok().as_deref(),
            env::var("ORACLE_WS_URL").ok().as_deref(),
        )
    }

    fn resolve_upstream_urls(&self, env_urls: Option<&str>, env_url: Option<&str>) -> Vec<String> {
        let cli_urls = clean_list(self.ws_urls.iter().map(String::as_str));
        if !cli_urls.is_empty() {
            return cli_urls;
        }
        if let Some(url) = self
            .ws_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            return vec![url.to_owned()];
        }
        if let Some(urls) = env_urls
            .map(|urls| clean_list(urls.split(',')))
            .filter(|urls| !urls.is_empty())
        {
            return urls;
        }
        env_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(|url| vec![url.to_owned()])
            .unwrap_or_default()
    }

    pub fn primary_feeds(&self) -> Result<PrimaryFeeds<'_>> {
        if let Some(path) = &self.catalog {
            return Ok(PrimaryFeeds::Catalog(path.as_deref()));
        }

        let mut names = clean_list(self.price_feeds.iter().map(String::as_str));
        if names.is_empty() {
            names = clean_list(
                env::var("ORACLE_PRICE_FEEDS")
                    .unwrap_or_default()
                    .split(','),
            );
        }
        if names.is_empty() {
            names.push("SOLUSD".to_owned());
        }

        match self.provider {
            Provider::Pyth => {
                let channel = match &self.channel {
                    Some(channel) => Channel::from_config(channel),
                    None => Channel::from_config(&env::var("ORACLE_CHANNEL").unwrap_or_default()),
                }?;
                Ok(PrimaryFeeds::Pyth { channel, names })
            }
            Provider::Stork => Ok(PrimaryFeeds::Stork(names)),
        }
    }

    pub fn stork_config(&self) -> Result<Option<StorkConfig>> {
        let urls = clean_list(self.stork_ws_urls.iter().map(String::as_str));
        let feeds = clean_list(self.stork_price_feeds.iter().map(String::as_str));
        let auth = self
            .stork_auth_header
            .as_deref()
            .map(str::trim)
            .filter(|auth| !auth.is_empty());
        if urls.is_empty() && feeds.is_empty() && auth.is_none() {
            return Ok(None);
        }
        let Some(auth) = auth.filter(|_| !urls.is_empty() && !feeds.is_empty()) else {
            return Err(
                "stork requires ORACLE_STORK_WS_URLS, ORACLE_STORK_AUTH_HEADER, and ORACLE_STORK_PRICE_FEEDS"
                    .into(),
            );
        };
        Ok(Some(StorkConfig {
            urls,
            auth: auth.to_owned(),
            feeds,
        }))
    }
}

fn clean_list<'a>(items: impl Iterator<Item = &'a str>) -> Vec<String> {
    items
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args(extra: &[&str]) -> Args {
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

    /// Checks that catalog mode cannot silently override explicit subset flags.
    #[test]
    fn catalog_rejects_explicit_subset_options() {
        let common = [
            "publisher",
            "--private-key",
            "dummy",
            "--auth-header",
            "Bearer token",
            "--catalog",
        ];
        assert!(Args::try_parse_from(common).is_ok());
        for (flag, value) in [
            ("--price-feeds", "SOLUSD"),
            ("--channel", "fixed_rate@50ms"),
        ] {
            assert!(Args::try_parse_from(common.into_iter().chain([flag, value])).is_err());
        }
    }

    /// Checks that empty URL-list entries do not suppress a usable fallback.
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

    /// Checks that the optional Stork subscription is either absent or complete.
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
        let StorkConfig { urls, auth, feeds } = complete.stork_config().unwrap().unwrap();
        assert_eq!(urls, vec!["wss://stork.example"]);
        assert_eq!(auth, "Basic abc");
        assert_eq!(feeds, vec!["SOLUSD", "BTCUSD"]);
    }
}
