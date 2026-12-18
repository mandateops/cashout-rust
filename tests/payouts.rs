//! Keyed Paystack payouts: one stable reference across retries, reconciliation before any resend.

mod common;

use common::fakes::Step;
use common::{Harness, OWNER, text};
use futures::future::join_all;
use reqwest::StatusCode;

fn submitted_keys(history: &serde_json::Value) -> Vec<String> {
    history["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter(|event| event["kind"] == "submitted")
                .filter_map(|event| event["key"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn payout_is_paid_once_under_its_reference() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    let (status, body) = harness.pay(&payee, "payout-0000001", 2_500).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    let transfers = harness.paystack.transfers();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].reference, reference);
    assert_eq!(harness.history(&reference).await["transferCode"], "TRF_1");
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn lost_reply_is_reconciled_by_reference_and_paid_once() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::LoseReply]);
    let (_, body) = harness.pay(&payee, "payout-lost-01", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(harness.paystack.transfers().len(), 1);
    assert_eq!(
        harness.paystack.requested_references(),
        vec![reference.clone()],
        "verified, never resent"
    );
    assert_eq!(harness.balance().await, 7_500);
}

#[tokio::test]
async fn not_found_twice_resends_the_same_reference() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::FailWithoutPaying]);
    let (_, body) = harness.pay(&payee, "payout-resend-1", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(harness.paystack.transfers().len(), 1);
    let history = harness.history(&reference).await;
    assert_eq!(
        submitted_keys(&history),
        vec![reference.clone(), reference.clone()],
        "one reference across attempts"
    );
}

#[tokio::test]
async fn server_error_after_paying_is_found_and_never_paid_twice() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::FailAfterPaying]);
    let (_, body) = harness.pay(&payee, "payout-paid-5xx", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(harness.paystack.transfers().len(), 1);
    assert_eq!(harness.paystack.requested_references().len(), 1);
}

#[tokio::test]
async fn refusal_releases_and_pending_waits_for_the_provider() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::Refuse, Step::Pend]);
    let (_, refused) = harness.pay(&payee, "payout-refused-1", 1_000).await;
    let refused = text(&refused, "providerReference");
    harness.run_until_state(&refused, "failed").await;
    assert_eq!(harness.balance().await, 10_000);

    let (_, pending) = harness.pay(&payee, "payout-pending-1", 1_000).await;
    let pending = text(&pending, "providerReference");
    harness.run_until_state(&pending, "provider_pending").await;
    assert_eq!(harness.balance().await, 9_000, "held while pending");
    harness.paystack.set_status(&pending, "success");
    harness.run_until_state(&pending, "succeeded").await;
    assert_eq!(harness.paystack.transfers().len(), 1);
}

#[tokio::test]
async fn same_client_reference_is_one_cashout_and_changed_terms_conflict() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    let (first, created) = harness.pay(&payee, "payout-replayed", 2_500).await;
    let (second, replayed) = harness.pay(&payee, "payout-replayed", 2_500).await;
    assert_eq!((first, second), (StatusCode::CREATED, StatusCode::OK));
    assert_eq!(created["cashoutId"], replayed["cashoutId"]);
    let (changed, body) = harness.pay(&payee, "payout-replayed", 2_600).await;
    assert_eq!(
        (changed, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("client_reference_conflict"))
    );
    assert_eq!(harness.balance().await, 7_500, "reserved once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicates_reserve_once() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    let replies = join_all((0..40).map(|_| harness.pay(&payee, "payout-concurrent", 2_500))).await;
    let created = replies
        .iter()
        .filter(|(status, _)| *status == StatusCode::CREATED)
        .count();
    let identities: std::collections::HashSet<_> = replies
        .iter()
        .map(|(_, body)| body["cashoutId"].to_string())
        .collect();
    assert_eq!(created, 1);
    assert_eq!(identities.len(), 1, "every reply names the same cash-out");
    assert_eq!(harness.balance().await, 7_500);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_payouts_cannot_overspend() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 2_500).await;
    let payee = harness.payee().await;
    let references: Vec<String> = (0..20)
        .map(|index| format!("payout-race-{index:04}"))
        .collect();
    let replies = join_all(
        references
            .iter()
            .map(|reference| harness.pay(&payee, reference, 2_500)),
    )
    .await;
    let accepted = replies
        .iter()
        .filter(|(status, _)| *status == StatusCode::CREATED)
        .count();
    let refused = replies
        .iter()
        .filter(|(status, body)| {
            *status == StatusCode::CONFLICT && body["error"] == "insufficient_funds"
        })
        .count();
    assert_eq!((accepted, refused), (1, 19));
    assert_eq!(harness.balance().await, 0);
    harness.assert_ledger_balanced().await;
}
