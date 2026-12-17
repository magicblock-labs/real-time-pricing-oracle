mod args;
mod feed;
mod instructions;
mod publisher;

#[path = "../program/ephemeral-oracle/programs/ephemeral-oracle/src/wire.rs"]
mod wire;

use borsh::{BorshDeserialize as AnchorDeserialize, BorshSerialize as AnchorSerialize};
use solana_pubkey::{pubkey, Pubkey};

use std::{error::Error, sync::Arc, time::Duration};

use clap::Parser;
use rustls::{ClientConfig, RootCertStore};
use solana_commitment_config::CommitmentConfig;
use solana_keypair::Keypair;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer;
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;
use tracing::{info, info_span, warn, Instrument};
use tracing_subscriber::{filter::LevelFilter, EnvFilter};
use url::Url;

use args::Args;
use feed::Feeds;
use publisher::{Latest, PublishConfig};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .try_from_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args = Args::parse();
    let payer = Keypair::try_from_base58_string(&args.private_key)
        .map_err(|_| "invalid ORACLE_PRIVATE_KEY")?;
    let Feeds {
        subscriptions,
        accounts,
        period,
    } = Feeds::load(&args).await?;
    let latest = Arc::new(Latest::new(accounts.len()));
    let config = PublishConfig {
        period,
        batch_size: args.batch_size as usize,
        compute_units: args.compute_units,
    };
    let target = Url::parse(&args.cluster)?;
    let node = target.host_str().ok_or("missing target RPC host")?;
    let rpc = RpcClient::new_with_timeout_and_commitment(
        args.cluster,
        Duration::from_secs(3),
        CommitmentConfig::confirmed(),
    );
    let tls = build_tls_connector()?;
    info!(
        node,
        payer = %payer.pubkey(),
        feeds = accounts.len(),
        subscriptions = subscriptions.len(),
        flush_ms = period.as_millis(),
        "Starting oracle"
    );

    let mut readers = JoinSet::new();
    for subscription in subscriptions {
        let latest = latest.clone();
        let tls = tls.clone();
        readers.spawn(async move { subscription.read(&latest, tls).await });
    }

    tokio::select! {
        result = publisher::publish(&rpc, &payer, &accounts, &latest, config)
            .instrument(info_span!("publisher", node)) => result,
        reader = readers.join_next() => {
            match reader {
                Some(Err(error)) => Err(error.into()),
                _ => Err("feed reader exited unexpectedly".into()),
            }
        }
    }
}

fn build_tls_connector() -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    let cert_result = rustls_native_certs::load_native_certs();
    for err in cert_result.errors {
        warn!(%err, "Ignoring unreadable native root certificate");
    }
    let (added, _) = roots.add_parsable_certificates(cert_result.certs);
    if added == 0 {
        return Err("no native TLS root certificates available".into());
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}
