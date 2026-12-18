//! Unkeyed Stitch Express withdrawals: reserve first, never resend an unknown outcome, settle
//! parked withdrawals only from statement evidence.

mod common;

use std::time::Duration;

use cashout::config::WorkerDefects;
use cashout::domain::CashoutState;
use cashout::lifecycle::{AttemptOutcome, Decision, Money, Refusal};
use common::fakes::Step;
use common::{Harness, OWNER, operator, operator_named, text, user};
use reqwest::StatusCode;
use serde_json::json;

#[tokio::test]
async fn withdrawal_is_paid_once_and_consumed() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    let (status, body) = harness.withdraw(&account, "withdrawal-0001", 2_500).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let reference = text(&body, "providerReference");
    assert_eq!(
        harness.balance().await,
        7_500,
        "reserved before the provider is called"
    );

    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(harness.stitch.withdrawals(), vec![2_500]);
    assert_eq!(harness.balance().await, 7_500);
    let capacity = harness.capacity(&reference).await;
    assert_eq!(
        (
            capacity["committedMinor"].as_str(),
            capacity["consumedMinor"].as_str()
        ),
        (Some("0"), Some("2500"))
    );
    let kinds: Vec<_> = harness.history(&reference).await["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter_map(|event| event["kind"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(kinds, ["reserved", "submitted", "outcome", "consumed"]);
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn lost_reply_parks_the_withdrawal_and_never_resends() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::LoseReply]);
    let (_, body) = harness.withdraw(&account, "withdrawal-lost", 2_500).await;
    let reference = text(&body, "providerReference");

    harness.run_until_state(&reference, "parked").await;
    harness.run_for(Duration::from_secs(2)).await;
    assert_eq!(
        harness.stitch.withdrawals(),
        vec![2_500],
        "one withdrawal, never a second"
    );
    assert_eq!(harness.history(&reference).await["state"], "parked");
    assert_eq!(harness.balance().await, 7_500, "the amount stays held");
    assert_eq!(harness.capacity(&reference).await["committedMinor"], "2500");

    let cashout = text(&body, "cashoutId");
    let settle = json!({"finding": "paid", "statementReference": "stmt-2026-11-21-0042"});
    let (status, settled) = harness
        .post(
            &operator(),
            &format!("/v1/withdrawals/{cashout}/settle"),
            settle.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["state"], "succeeded");
    assert_eq!(harness.balance().await, 7_500);
    let (again, _) = harness
        .post(
            &operator(),
            &format!("/v1/withdrawals/{cashout}/settle"),
            settle,
        )
        .await;
    assert_eq!(
        again,
        StatusCode::CONFLICT,
        "a settled withdrawal cannot be settled twice"
    );
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn server_error_parks_and_not_paid_settlement_releases() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::FailWithoutPaying]);
    let (_, body) = harness.withdraw(&account, "withdrawal-5xx1", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "parked").await;
    assert!(harness.stitch.withdrawals().is_empty());

    let cashout = text(&body, "cashoutId");
    let settle = json!({"finding": "not_paid", "statementReference": "balance-report-17"});
    let (status, settled) = harness
        .post(
            &operator(),
            &format!("/v1/withdrawals/{cashout}/settle"),
            settle,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["state"], "failed");
    assert_eq!(
        harness.balance().await,
        10_000,
        "released only on statement evidence"
    );
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn definite_refusal_releases_the_amount() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::Refuse]);
    let (_, body) = harness
        .withdraw(&account, "withdrawal-refused", 2_500)
        .await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "failed").await;
    assert!(harness.stitch.withdrawals().is_empty());
    assert_eq!(harness.balance().await, 10_000);
}

#[tokio::test]
async fn token_and_auth_failures_retry_because_nothing_was_sent() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.refuse_tokens(2);
    harness.stitch.script(&[Step::Unauthorised]);
    let (_, body) = harness.withdraw(&account, "withdrawal-retry", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(harness.stitch.withdrawals(), vec![2_500]);
    assert_eq!(harness.history(&reference).await["attempts"], 4);
}

#[tokio::test]
async fn crashed_attempt_is_recovered_as_parked_without_a_resend() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    let (_, body) = harness.withdraw(&account, "withdrawal-crash", 2_500).await;
    let reference = text(&body, "providerReference");
    let cashout = text(&body, "cashoutId")
        .parse()
        .expect("cashoutId is a UUID");

    // A worker claims the job and records the attempt, then dies before calling the provider.
    let claimed = cashout::cashouts::claim_due(
        &harness.database,
        common::timings().lease,
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("claim");
    assert_eq!(claimed, Some(cashout));
    cashout::cashouts::start_attempt(&harness.database, cashout)
        .await
        .expect("attempt starts");

    harness.run_until_state(&reference, "parked").await;
    let kinds: Vec<_> = harness.history(&reference).await["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter_map(|event| event["kind"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(kinds, ["reserved", "submitted", "recovered"]);
    assert!(
        harness.stitch.withdrawals().is_empty(),
        "the unknown attempt is not resent"
    );
    assert_eq!(harness.balance().await, 7_500);
}

#[tokio::test]
async fn withdrawal_needs_a_verified_own_account_and_funds() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 1_000).await;
    let (_, body) = harness
        .post(
            &user(OWNER),
            "/v1/bank-accounts",
            json!({"name": "Thandi Nkosi", "accountNumber": "0123456789", "bankCode": "250655"}),
        )
        .await;
    let account = text(&body, "bankAccountId");
    let (status, _) = harness
        .withdraw(&account, "withdrawal-unverified", 500)
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "unverified accounts are refused"
    );

    let (status, _) = harness
        .post(
            &user(OWNER),
            &format!("/v1/bank-accounts/{account}/verify"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a wallet user cannot verify");
    let (status, _) = harness
        .post(
            &operator(),
            &format!("/v1/bank-accounts/{account}/verify"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = harness
        .withdraw(&account, "withdrawal-too-big", 1_001)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("insufficient_funds"))
    );
    assert_eq!(
        harness.balance().await,
        1_000,
        "a refused request reserves nothing"
    );

    let (status, _) = harness
        .post(&user("user-2"), "/v1/withdrawals", json!({"clientReference": "steal-attempt", "bankAccountId": account, "currency": "ZAR", "amountMinor": "1"}))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another owner's bank account is invisible"
    );
    let (status, _) = harness
        .withdraw(&account, "withdrawal-above-max", 2_147_483_648)
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the provider maximum is enforced before reserving"
    );
}

/// Starts attempt 1 as a worker that then dies, and lets another worker recover it as parked.
async fn recovered_withdrawal(harness: &Harness, reference: &str) -> (String, uuid::Uuid) {
    let account = harness.verified_account().await;
    let (_, body) = harness.withdraw(&account, reference, 2_500).await;
    let provider_reference = text(&body, "providerReference");
    let cashout = text(&body, "cashoutId")
        .parse()
        .expect("cashoutId is a UUID");
    cashout::cashouts::claim_due(
        &harness.database,
        common::timings().lease,
        uuid::Uuid::new_v4(),
    )
    .await
    .expect("claim");
    cashout::cashouts::start_attempt(&harness.database, cashout)
        .await
        .expect("attempt starts");
    harness.run_until_state(&provider_reference, "parked").await;
    (provider_reference, cashout)
}

#[tokio::test]
async fn late_confirmation_after_recovery_consumes_the_hold() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let (reference, cashout) = recovered_withdrawal(&harness, "withdrawal-late-paid").await;

    let stale = cashout::cashouts::finish_attempt(
        &harness.database,
        cashout,
        2,
        &AttemptOutcome::Confirmed { effect_id: None },
        common::timings(),
        WorkerDefects::default(),
    )
    .await
    .expect("finish");
    assert_eq!(
        stale, None,
        "a reply for an attempt never made changes nothing"
    );

    let decision = cashout::cashouts::finish_attempt(
        &harness.database,
        cashout,
        1,
        &AttemptOutcome::Confirmed { effect_id: None },
        common::timings(),
        WorkerDefects::default(),
    )
    .await
    .expect("finish");
    assert_eq!(
        decision,
        Some(Decision::Settle {
            money: Money::Consume,
            state: CashoutState::Succeeded
        }),
        "the definite reply is applied, not discarded"
    );
    let history = harness.history(&reference).await;
    assert_eq!(history["state"], "succeeded");
    let kinds: Vec<_> = history["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter_map(|event| event["kind"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        kinds,
        ["reserved", "submitted", "recovered", "outcome", "consumed"]
    );
    assert_eq!(harness.capacity(&reference).await["consumedMinor"], "2500");
    assert_eq!(harness.balance().await, 7_500);
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn late_refusal_after_recovery_releases_the_hold() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let (reference, cashout) = recovered_withdrawal(&harness, "withdrawal-late-refused").await;
    let decision = cashout::cashouts::finish_attempt(
        &harness.database,
        cashout,
        1,
        &AttemptOutcome::Refused(Refusal::Final),
        common::timings(),
        WorkerDefects::default(),
    )
    .await
    .expect("finish");
    assert_eq!(
        decision,
        Some(Decision::Settle {
            money: Money::Release,
            state: CashoutState::Failed
        })
    );
    assert_eq!(harness.history(&reference).await["state"], "failed");
    assert_eq!(harness.balance().await, 10_000);
    assert!(harness.stitch.withdrawals().is_empty());
}

#[tokio::test]
async fn rate_limited_withdrawal_is_parked_and_never_resent() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::RateLimited]);
    let (_, body) = harness.withdraw(&account, "withdrawal-429", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "parked").await;
    harness.run_for(Duration::from_millis(500)).await;
    assert_eq!(
        harness.stitch.requests(),
        1,
        "a 429 is not proof nothing was made"
    );
    assert_eq!(harness.balance().await, 7_500, "the amount stays held");
}

#[tokio::test]
async fn withdrawal_to_an_account_express_does_not_pay_is_refused() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let (_, body) = harness
        .post(
            &user(OWNER),
            "/v1/bank-accounts",
            json!({"name": "Thandi Nkosi", "accountNumber": "5555555555", "bankCode": "250655"}),
        )
        .await;
    let account = text(&body, "bankAccountId");
    let (status, _) = harness
        .post(
            &operator(),
            &format!("/v1/bank-accounts/{account}/verify"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = harness
        .withdraw(&account, "withdrawal-elsewhere", 2_500)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("destination_not_reachable"))
    );
    assert_eq!(harness.balance().await, 10_000, "nothing is reserved");
}

#[tokio::test]
async fn operators_cannot_settle_their_own_withdrawal_or_reuse_a_statement() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::LoseReply, Step::LoseReply]);
    let mut parked = Vec::new();
    for reference in ["withdrawal-self-0001", "withdrawal-self-0002"] {
        let (_, body) = harness.withdraw(&account, reference, 1_000).await;
        let provider_reference = text(&body, "providerReference");
        harness.run_until_state(&provider_reference, "parked").await;
        parked.push((provider_reference, text(&body, "cashoutId")));
    }
    let settle = json!({"finding": "paid", "statementReference": "stmt-shared-0001"});
    let (first_reference, first) = &parked[0];
    let (status, body) = harness
        .post(
            &operator_named(OWNER),
            &format!("/v1/withdrawals/{first}/settle"),
            settle.clone(),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("own_withdrawal"))
    );
    assert_eq!(harness.history(first_reference).await["state"], "parked");

    let (status, _) = harness
        .post(
            &operator(),
            &format!("/v1/withdrawals/{first}/settle"),
            settle.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (second_reference, second) = &parked[1];
    let (status, body) = harness
        .post(
            &operator(),
            &format!("/v1/withdrawals/{second}/settle"),
            settle,
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("statement_reference_reused"))
    );
    assert_eq!(harness.history(second_reference).await["state"], "parked");
    assert_eq!(
        harness.capacity(second_reference).await["committedMinor"],
        "1000"
    );
}

#[tokio::test]
async fn unrecorded_insufficient_balance_refusal_parks_instead_of_releasing() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::RefuseUnrecorded]);
    let (_, body) = harness
        .withdraw(&account, "withdrawal-insufficient", 2_500)
        .await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "parked").await;
    harness.run_for(Duration::from_millis(300)).await;
    assert_eq!(harness.stitch.requests(), 1);
    assert_eq!(harness.balance().await, 7_500, "the amount stays held");
}

#[tokio::test]
async fn not_paid_settlements_may_cite_one_balance_report() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness
        .stitch
        .script(&[Step::FailWithoutPaying, Step::FailWithoutPaying]);
    let settle = json!({"finding": "not_paid", "statementReference": "balance-report-2026-11-21"});
    for reference in ["withdrawal-report-0001", "withdrawal-report-0002"] {
        let (_, body) = harness.withdraw(&account, reference, 1_000).await;
        let provider_reference = text(&body, "providerReference");
        harness.run_until_state(&provider_reference, "parked").await;
        let cashout = text(&body, "cashoutId");
        let (status, settled) = harness
            .post(
                &operator(),
                &format!("/v1/withdrawals/{cashout}/settle"),
                settle.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{settled}");
        assert_eq!(settled["state"], "failed");
    }
    assert_eq!(harness.balance().await, 10_000);
}

#[tokio::test]
async fn late_confirmation_after_a_not_paid_settlement_goes_to_review() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let (reference, cashout) = recovered_withdrawal(&harness, "withdrawal-late-contra").await;
    let (status, _) = harness
        .post(
            &operator(),
            &format!("/v1/withdrawals/{cashout}/settle"),
            json!({"finding": "not_paid", "statementReference": "balance-report-0099"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let decision = cashout::cashouts::finish_attempt(
        &harness.database,
        cashout,
        1,
        &AttemptOutcome::Confirmed { effect_id: None },
        common::timings(),
        WorkerDefects::default(),
    )
    .await
    .expect("finish");
    assert_eq!(
        decision,
        Some(Decision::Hold {
            state: CashoutState::ReviewRequired,
            recheck: false
        })
    );
    let history = harness.history(&reference).await;
    assert_eq!(history["state"], "review_required");
    let contradictions = history["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter(|event| event["kind"] == "contradiction")
                .count()
        })
        .unwrap_or_default();
    assert_eq!(contradictions, 1);
    assert_eq!(
        harness.balance().await,
        10_000,
        "no money moves on a contradiction"
    );
}

#[tokio::test]
async fn withdrawal_is_held_when_the_payout_account_changed_since_creation() {
    let harness = Harness::start_with(common::Options {
        worker_payout_account_number: Some("7777777777"),
        ..common::Options::default()
    })
    .await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    let (status, body) = harness
        .withdraw(&account, "withdrawal-moved-account", 2_500)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "review_required").await;
    assert_eq!(harness.stitch.requests(), 0, "nothing is sent");
    assert_eq!(harness.balance().await, 7_500, "the amount stays held");
}
