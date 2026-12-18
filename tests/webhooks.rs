//! Signed webhooks enter a durable inbox; the worker verifies and applies them monotonically.

mod common;

use cashout::entities::{cashout_events, ledger_transactions, webhook_inbox};
use cashout::inbox;
use chrono::Utc;
use common::fakes::Step;
use common::{Harness, OWNER, PAYSTACK_KEY, TENANT, sign, text, timings};
use reqwest::StatusCode;
use sea_orm::{ActiveValue, EntityTrait, QueryOrder};
use serde_json::json;

fn event(name: &str, reference: &str, amount: i64, code: &str) -> String {
    json!({"event": name, "data": {"reference": reference, "amount": amount, "currency": "ZAR", "status": "success", "transfer_code": code}})
        .to_string()
}

#[tokio::test]
async fn signed_success_settles_a_pending_payout_once() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::Pend]);
    let (_, body) = harness.pay(&payee, "payout-webhook-1", 2_500).await;
    let reference = text(&body, "providerReference");
    harness
        .run_until_state(&reference, "provider_pending")
        .await;

    let forged = event("transfer.success", &reference, 2_500, "TRF_1");
    assert_eq!(
        harness.webhook(&forged, &"0".repeat(128)).await,
        StatusCode::OK,
        "stored, then rejected by the worker"
    );
    assert_eq!(
        harness.webhook(&forged, "short").await,
        StatusCode::UNAUTHORIZED
    );

    let genuine = event("transfer.success", &reference, 2_500, "TRF_1");
    let signature = sign(&genuine);
    for _ in 0..3 {
        assert_eq!(harness.webhook(&genuine, &signature).await, StatusCode::OK);
    }
    harness.run_until_state(&reference, "succeeded").await;
    let consumed = harness.history(&reference).await["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter(|event| event["kind"] == "consumed")
                .count()
        })
        .unwrap_or_default();
    assert_eq!(consumed, 1);
    assert_eq!(harness.balance().await, 7_500);
}

#[tokio::test]
async fn reversal_after_success_returns_the_money_and_contradictions_hold() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    let (_, body) = harness.pay(&payee, "payout-reversal", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    let reversed = event("transfer.reversed", &reference, 2_500, "TRF_1");
    harness.webhook(&reversed, &sign(&reversed)).await;
    harness.run_until_state(&reference, "reversed").await;
    assert_eq!(harness.balance().await, 10_000);

    let (_, refused) = {
        harness.paystack.script(&[Step::Refuse]);
        harness.pay(&payee, "payout-contradiction", 1_000).await
    };
    let refused = text(&refused, "providerReference");
    harness.run_until_state(&refused, "failed").await;
    let late_success = event("transfer.success", &refused, 1_000, "TRF_9");
    harness.webhook(&late_success, &sign(&late_success)).await;
    harness.run_until_state(&refused, "review_required").await;
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn notifications_for_other_terms_change_nothing() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::Pend]);
    let (_, body) = harness.pay(&payee, "payout-mismatch", 2_500).await;
    let reference = text(&body, "providerReference");
    harness
        .run_until_state(&reference, "provider_pending")
        .await;
    let wrong_amount = event("transfer.success", &reference, 9_999, "TRF_1");
    harness.webhook(&wrong_amount, &sign(&wrong_amount)).await;
    harness.run_for(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        harness.history(&reference).await["state"],
        "provider_pending"
    );
}

/// A notification that fails part-way leaves no partial effect, and its inbox row stays pending
/// with one more failure: applying it and marking it are one commit.
#[tokio::test]
async fn failed_notification_rolls_back_with_its_inbox_row() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::Pend]);
    let (_, body) = harness.pay(&payee, "payout-webhook-fail", 2_500).await;
    let reference = text(&body, "providerReference");
    let cashout: uuid::Uuid = text(&body, "cashoutId").parse().expect("a UUID");
    harness
        .run_until_state(&reference, "provider_pending")
        .await;
    // A conflicting consumption under the same key makes the ledger refuse the settlement.
    ledger_transactions::Entity::insert(ledger_transactions::ActiveModel {
        id: ActiveValue::Set(uuid::Uuid::new_v4()),
        tenant_id: ActiveValue::Set(TENANT.to_owned()),
        post_key: ActiveValue::Set(format!("consume:{cashout}")),
        kind: ActiveValue::Set("consume".to_owned()),
        cashout_id: ActiveValue::Set(Some(cashout)),
        amount_minor: ActiveValue::Set(1),
        created_at: ActiveValue::Set(Utc::now()),
    })
    .exec_without_returning(&harness.database)
    .await
    .expect("insert");

    let success = event("transfer.success", &reference, 2_500, "TRF_1");
    assert_eq!(
        harness.webhook(&success, &sign(&success)).await,
        StatusCode::OK
    );
    let taken = inbox::process_next(&harness.database, PAYSTACK_KEY, timings())
        .await
        .expect("the inbox is readable");
    assert!(taken);

    let rows = webhook_inbox::Entity::find()
        .all(&harness.database)
        .await
        .expect("inbox read");
    assert_eq!(
        rows.iter()
            .map(|row| (row.status.as_str(), row.failures))
            .collect::<Vec<_>>(),
        [("pending", 1)]
    );
    let history = harness.history(&reference).await;
    assert_eq!(history["state"], "provider_pending");
    let late = history["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter(|event| event["kind"] == "late_outcome")
                .count()
        })
        .unwrap_or_default();
    assert_eq!(late, 0, "the partial late_outcome event rolled back");
}

/// A PostgreSQL error inside the apply (here a primary-key collision on the next history event)
/// aborts only the savepoint: the outer transaction still records the failure.
#[tokio::test]
async fn database_error_inside_apply_rolls_back_to_the_savepoint() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::Pend]);
    let (_, body) = harness.pay(&payee, "payout-webhook-dberr", 2_500).await;
    let reference = text(&body, "providerReference");
    let cashout: uuid::Uuid = text(&body, "cashoutId").parse().expect("a UUID");
    harness
        .run_until_state(&reference, "provider_pending")
        .await;
    let latest = cashout_events::Entity::find()
        .order_by_desc(cashout_events::Column::Id)
        .one(&harness.database)
        .await
        .expect("events read")
        .map_or(0, |event| event.id);
    // Occupies the ids the event sequence hands out next, so the apply's insert collides.
    for offset in 1..=20 {
        cashout_events::Entity::insert(cashout_events::ActiveModel {
            id: ActiveValue::Set(latest + offset),
            cashout_id: ActiveValue::Set(cashout),
            kind: ActiveValue::Set("placeholder".to_owned()),
            attempt: ActiveValue::Set(None),
            key: ActiveValue::Set(None),
            sent_terms: ActiveValue::Set(None),
            result: ActiveValue::Set(None),
            ended_by: ActiveValue::Set(None),
            effect_id: ActiveValue::Set(None),
            amount_minor: ActiveValue::Set(None),
            detail: ActiveValue::Set(None),
            created_at: ActiveValue::Set(Utc::now()),
        })
        .exec_without_returning(&harness.database)
        .await
        .expect("insert");
    }
    let success = event("transfer.success", &reference, 2_500, "TRF_1");
    harness.webhook(&success, &sign(&success)).await;
    assert!(
        inbox::process_next(&harness.database, PAYSTACK_KEY, timings())
            .await
            .expect("the outer transaction survives the aborted savepoint")
    );
    let rows = webhook_inbox::Entity::find()
        .all(&harness.database)
        .await
        .expect("inbox read");
    assert_eq!(
        rows.iter()
            .map(|row| (row.status.as_str(), row.failures))
            .collect::<Vec<_>>(),
        [("pending", 1)]
    );
    assert_eq!(
        harness.history(&reference).await["state"],
        "provider_pending"
    );
    assert_eq!(harness.balance().await, 7_500);
}
