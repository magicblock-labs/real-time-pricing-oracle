use std::time::{Duration, Instant};

use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::{
    client_error::ErrorKind as ClientErrorKind, config::RpcSendTransactionConfig, request::RpcError,
};
use solana_signature::Signature;
use solana_transaction::Transaction;
use tokio::time;
use tracing::warn;

const TRANSACTION_REJECTED: i64 = -32003;
const INVALID_PARAMS: i64 = -32602;

pub(super) enum Outcome {
    Succeeded,
    Rejected,
    InvalidBlockhash,
}

/// Success is terminal on MBV V2. Resolve ambiguous responses before sending newer prices.
pub(super) async fn send(rpc: &RpcClient, transaction: &Transaction, count: usize) -> Outcome {
    let signature = transaction.signatures[0];
    let error = match rpc
        .send_transaction_with_config(
            transaction,
            RpcSendTransactionConfig {
                // MBV V2 waits for execution when preflight is not skipped.
                skip_preflight: false,
                max_retries: Some(0),
                ..Default::default()
            },
        )
        .await
    {
        Ok(_) => return Outcome::Succeeded,
        Err(error) => error,
    };
    warn!(%error, %signature, feeds = count, "Oracle send failed");
    if let ClientErrorKind::RpcError(RpcError::RpcResponseError { code, message, .. }) =
        error.kind()
    {
        match *code {
            TRANSACTION_REJECTED if message.ends_with("Blockhash not found") => {
                return Outcome::InvalidBlockhash;
            }
            TRANSACTION_REJECTED | INVALID_PARAMS
                if !message.contains("already been processed") =>
            {
                return Outcome::Rejected;
            }
            _ => {}
        }
    }
    resolve_send(rpc, signature, transaction.message.recent_blockhash).await
}

async fn resolve_send(rpc: &RpcClient, signature: Signature, hash: Hash) -> Outcome {
    let commitment = CommitmentConfig::confirmed();
    let mut next_warning = Instant::now() + Duration::from_secs(10);
    let mut expired = false;
    loop {
        let status = rpc.get_signature_statuses(&[signature]).await;
        let signature_status = status
            .as_ref()
            .ok()
            .and_then(|response| response.value.first());
        match signature_status {
            Some(Some(status)) if status.satisfies_commitment(commitment) => {
                return if status.err.is_none() {
                    Outcome::Succeeded
                } else {
                    Outcome::Rejected
                };
            }
            Some(None) if expired => return Outcome::InvalidBlockhash,
            Some(None) => {
                let validity = rpc.is_blockhash_valid(&hash, commitment).await;
                if let Ok(false) = validity {
                    // It may have landed after the last status read.
                    expired = true;
                    continue;
                }
            }
            _ => {}
        }
        if Instant::now() >= next_warning {
            warn!(%signature, error = ?status.err(), "Waiting for an unresolved oracle transaction");
            next_warning = Instant::now() + Duration::from_secs(10);
        }
        time::sleep(Duration::from_millis(250)).await;
    }
}
