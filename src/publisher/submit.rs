use std::time::{Duration, Instant};

use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::{
    client_error::{ErrorKind, TransactionError},
    config::RpcSendTransactionConfig,
    request::RpcError,
};
use solana_signature::Signature;
use solana_transaction::Transaction;
use tokio::{sync::Mutex, time};
use tracing::warn;

use crate::wire::{INVALID_SIGNATURE_ERROR, PRICE_OUT_OF_RANGE_ERROR, UNTRUSTED_SIGNER_ERROR};

const SEND_TRANSACTION_PREFLIGHT_FAILURE: i64 = -32002;
const TRANSACTION_REJECTED: i64 = -32003;
const INVALID_PARAMS: i64 = -32602;
const MAX_RESOLVE_DURATION: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObservationError {
    PriceOutOfRange,
    SignatureRejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Settled(Result<(), ObservationError>),
    Rejected,
    FeedUnavailable,
    Expired,
    Uncertain,
}

pub(super) async fn send(rpc: &RpcClient, gate: &Mutex<()>, transaction: &Transaction) -> Outcome {
    let signature = transaction.signatures[0];
    let response = {
        let _guard = gate.lock().await;
        rpc.send_transaction_with_config(
            transaction,
            RpcSendTransactionConfig {
                skip_preflight: false,
                max_retries: Some(0),
                ..Default::default()
            },
        )
        .await
    };
    let error = match response {
        Ok(_) => return Outcome::Settled(Ok(())),
        Err(error) => error,
    };
    let outcome = classify_send_error(error.kind());
    // The lane reports rejected observations after isolating them.
    if !matches!(outcome, Some(Outcome::Settled(Err(_)))) {
        warn!(%error, %signature, "Oracle send failed");
    }
    if let Some(outcome) = outcome {
        return outcome;
    }

    let resolution = resolve_send(rpc, signature, transaction.message.recent_blockhash);
    match time::timeout(MAX_RESOLVE_DURATION, resolution).await {
        Ok(outcome) => outcome,
        Err(_) => {
            warn!(%signature, "Oracle transaction outcome remains unknown");
            Outcome::Uncertain
        }
    }
}

fn classify_send_error(error: &ErrorKind) -> Option<Outcome> {
    if let Some(error) = error.get_transaction_error() {
        return classify_transaction_error(error);
    }
    match error {
        ErrorKind::RpcError(RpcError::RpcResponseError { code, message, .. }) => {
            classify_rpc_error(*code, message)
        }
        _ => None,
    }
}

fn classify_transaction_error(error: TransactionError) -> Option<Outcome> {
    match error {
        TransactionError::BlockhashNotFound => Some(Outcome::Expired),
        TransactionError::AccountNotFound => Some(Outcome::FeedUnavailable),
        TransactionError::AlreadyProcessed => None,
        TransactionError::InstructionError(_, error) => {
            Some(classify_instruction_message(&error.to_string()))
        }
        _ => Some(Outcome::Rejected),
    }
}

fn classify_instruction_message(message: &str) -> Outcome {
    let custom = message
        .rsplit_once("custom program error: 0x")
        .and_then(|(_, code)| u32::from_str_radix(code, 16).ok());
    match custom {
        Some(PRICE_OUT_OF_RANGE_ERROR) => Outcome::Settled(Err(ObservationError::PriceOutOfRange)),
        Some(INVALID_SIGNATURE_ERROR | UNTRUSTED_SIGNER_ERROR) => {
            Outcome::Settled(Err(ObservationError::SignatureRejected))
        }
        // Anchor: discriminator mismatch, AccountOwnedByWrongProgram, AccountNotInitialized.
        Some(3002 | 3007 | 3012) => Outcome::FeedUnavailable,
        _ => Outcome::Rejected,
    }
}

// MBV may only return error text, rather than the structured preflight data.
fn classify_rpc_error(code: i64, message: &str) -> Option<Outcome> {
    if !matches!(
        code,
        SEND_TRANSACTION_PREFLIGHT_FAILURE | TRANSACTION_REJECTED | INVALID_PARAMS
    ) {
        return None;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("already been processed") || lower.contains("alreadyprocessed") {
        return None;
    }
    if lower.contains("blockhash not found") || lower.contains("blockhashnotfound") {
        return Some(Outcome::Expired);
    }
    if lower.contains("account not found") || lower.contains("accountnotfound") {
        return Some(Outcome::FeedUnavailable);
    }
    Some(classify_instruction_message(&lower))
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
                return match &status.err {
                    Some(error) => {
                        warn!(%signature, %error, "Oracle transaction failed after submission");
                        classify_transaction_error(error.clone()).unwrap_or(Outcome::Rejected)
                    }
                    None => Outcome::Settled(Ok(())),
                };
            }
            Some(None) if expired => return Outcome::Expired,
            Some(None) => {
                if let Ok(false) = rpc.is_blockhash_valid(&hash, commitment).await {
                    // Check the signature again after observing expiry: it could
                    // have landed since the previous status check.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Distinguishes retryable blockhash and account failures from execution rejection.
    #[test]
    fn classifies_preflight_and_rejection_errors() {
        assert_eq!(
            classify_rpc_error(-32002, "Transaction simulation failed: Blockhash not found"),
            Some(Outcome::Expired)
        );
        assert_eq!(
            classify_rpc_error(-32003, "transaction verification error: AccountNotFound"),
            Some(Outcome::FeedUnavailable)
        );
        assert_eq!(
            classify_rpc_error(
                -32002,
                "Transaction simulation failed: custom program error: 0x1771"
            ),
            Some(Outcome::Settled(Err(ObservationError::PriceOutOfRange)))
        );
        assert_eq!(
            classify_rpc_error(-32002, "custom program error: 0x1773"),
            Some(Outcome::Settled(Err(ObservationError::SignatureRejected)))
        );
        assert_eq!(
            classify_rpc_error(-32003, "custom program error: 0x1774"),
            Some(Outcome::Settled(Err(ObservationError::SignatureRejected)))
        );
        assert_eq!(
            classify_rpc_error(-32002, "custom program error: 0x1776"),
            Some(Outcome::Rejected)
        );
        assert_eq!(
            classify_rpc_error(-32602, "Invalid params: base64 decode failed"),
            Some(Outcome::Rejected)
        );
        assert_eq!(
            classify_rpc_error(-32002, "This transaction has already been processed"),
            None
        );
        assert_eq!(classify_rpc_error(-32005, "Node is behind"), None);
    }
}
