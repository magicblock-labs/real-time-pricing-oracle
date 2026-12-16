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

const SEND_TRANSACTION_PREFLIGHT_FAILURE: i64 = -32002;
const TRANSACTION_REJECTED: i64 = -32003;
const INVALID_PARAMS: i64 = -32602;
const MAX_RESOLVE_DURATION: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        if let Some(outcome) = classify_rpc_error(*code, message) {
            return outcome;
        }
    }
    resolve_send(rpc, signature, transaction.message.recent_blockhash).await
}

fn classify_rpc_error(code: i64, message: &str) -> Option<Outcome> {
    let lower = message.to_ascii_lowercase();
    match code {
        SEND_TRANSACTION_PREFLIGHT_FAILURE | TRANSACTION_REJECTED
            if lower.contains("blockhash not found") =>
        {
            Some(Outcome::InvalidBlockhash)
        }
        SEND_TRANSACTION_PREFLIGHT_FAILURE | TRANSACTION_REJECTED | INVALID_PARAMS
            if !lower.contains("already been processed") =>
        {
            Some(Outcome::Rejected)
        }
        _ => None,
    }
}

async fn resolve_send(rpc: &RpcClient, signature: Signature, hash: Hash) -> Outcome {
    let commitment = CommitmentConfig::confirmed();
    let started = Instant::now();
    let mut next_warning = started + Duration::from_secs(10);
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
        if started.elapsed() >= MAX_RESOLVE_DURATION {
            warn!(
                %signature,
                elapsed_s = started.elapsed().as_secs(),
                "Timed out resolving uncertain oracle transaction; refreshing blockhash"
            );
            return Outcome::InvalidBlockhash;
        }
        if Instant::now() >= next_warning {
            warn!(%signature, error = ?status.err(), "Waiting for an unresolved oracle transaction");
            next_warning = Instant::now() + Duration::from_secs(10);
        }
        time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_preflight_and_rejection_errors() {
        assert_eq!(
            classify_rpc_error(-32002, "Transaction simulation failed: Blockhash not found"),
            Some(Outcome::InvalidBlockhash)
        );
        assert_eq!(
            classify_rpc_error(-32003, "Transaction failed: blockhash not found"),
            Some(Outcome::InvalidBlockhash)
        );
        assert_eq!(
            classify_rpc_error(
                -32002,
                "Transaction simulation failed: Error processing Instruction 1: custom program error: 0x1773"
            ),
            Some(Outcome::Rejected)
        );
        assert_eq!(
            classify_rpc_error(-32602, "Invalid params: base64 decode failed"),
            Some(Outcome::Rejected)
        );
        // Ambiguous outcomes must fall through to signature resolution.
        assert_eq!(
            classify_rpc_error(-32002, "This transaction has already been processed"),
            None
        );
        assert_eq!(classify_rpc_error(-32005, "Node is behind"), None);
    }
}
