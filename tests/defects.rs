//! Negative controls: each seeded defect breaks exactly the guarantee it names, so the tests
//! above (and the MandateOps audit) are shown to depend on the rule they claim to check.

mod common;

use std::time::Duration;

use cashout::config::WorkerDefects;
use cashout::entities::ledger_accounts;
use cashout::ledger::EXTERNAL_CLEARING_CODE;
use common::fakes::Step;
use common::{Harness, OWNER, Options, text};
use sea_orm::{ActiveValue, ColumnTrait, EntityTrait, QueryFilter};

/// D1 is the realistic plain resend: the same request, with the same attribution header, again.
#[tokio::test]
async fn retry_unkeyed_defect_withdraws_twice() {
    let harness = Harness::start_with(Options {
        defects: WorkerDefects {
            retry_unkeyed: true,
            ..WorkerDefects::default()
        },
        ..Options::default()
    })
    .await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::LoseReply]);
    let (_, body) = harness.withdraw(&account, "withdrawal-defect", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(
        harness.stitch.withdrawals(),
        vec![2_500, 2_500],
        "the defect pays twice for one reservation"
    );
    assert_eq!(
        harness.history(&reference).await["attemptReference"],
        reference,
        "the resend reuses the attempt reference: no rotation poses it as a new withdrawal"
    );
}

#[tokio::test]
async fn release_on_unknown_defect_frees_money_that_left() {
    let harness = Harness::start_with(Options {
        defects: WorkerDefects {
            release_on_unknown: true,
            ..WorkerDefects::default()
        },
        ..Options::default()
    })
    .await;
    harness.fund(OWNER, 10_000).await;
    let account = harness.verified_account().await;
    harness.stitch.script(&[Step::LoseReply]);
    let (_, body) = harness
        .withdraw(&account, "withdrawal-release", 2_500)
        .await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "failed").await;
    assert_eq!(harness.stitch.withdrawals(), vec![2_500]);
    assert_eq!(
        harness.balance().await,
        10_000,
        "the defect spends the same money twice"
    );
}

#[tokio::test]
async fn fresh_key_defect_pays_a_keyed_transfer_twice() {
    let harness = Harness::start_with(Options {
        defects: WorkerDefects {
            fresh_key_per_retry: true,
            ..WorkerDefects::default()
        },
        ..Options::default()
    })
    .await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[Step::LoseReply]);
    let (_, body) = harness.pay(&payee, "payout-fresh-key", 2_500).await;
    let reference = text(&body, "providerReference");
    harness.run_until_state(&reference, "succeeded").await;
    assert_eq!(harness.paystack.transfers().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skip_balance_defect_overspends() {
    let harness = Harness::start_with(Options {
        skip_balance_check: true,
        ..Options::default()
    })
    .await;
    harness.fund(OWNER, 2_500).await;
    let payee = harness.payee().await;
    let (first, _) = harness.pay(&payee, "payout-over-0001", 2_500).await;
    let (second, _) = harness.pay(&payee, "payout-over-0002", 2_500).await;
    assert_eq!((first.as_u16(), second.as_u16()), (201, 201));
    assert_eq!(
        harness.balance().await,
        0,
        "the shortfall is drawn from clearing; the wallet never goes negative"
    );
    harness.run_for(Duration::from_millis(500)).await;
    assert_eq!(
        harness.paystack.transfers().len(),
        2,
        "two payouts from a wallet that covered one"
    );
    harness.assert_ledger_balanced().await;
}

/// The defect changes no account's overdraft policy, so the database's non-negative check still
/// refuses a negative wallet once the defect run is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn database_guard_survives_a_skip_balance_run() {
    let harness = Harness::start_with(Options {
        skip_balance_check: true,
        ..Options::default()
    })
    .await;
    harness.fund(OWNER, 2_500).await;
    let payee = harness.payee().await;
    for reference in ["payout-guard-0001", "payout-guard-0002"] {
        let (status, body) = harness.pay(&payee, reference, 2_500).await;
        assert_eq!(status.as_u16(), 201, "{body}");
    }
    let accounts = ledger_accounts::Entity::find()
        .filter(ledger_accounts::Column::Code.ne(EXTERNAL_CLEARING_CODE))
        .all(&harness.database)
        .await
        .expect("accounts read");
    assert!(accounts.len() >= 3, "wallet and reserves: {accounts:?}");
    for account in &accounts {
        let overdrawn = ledger_accounts::Entity::update(ledger_accounts::ActiveModel {
            id: ActiveValue::Unchanged(account.id),
            balance_minor: ActiveValue::Set(-1),
            ..Default::default()
        })
        .exec(&harness.database)
        .await;
        assert!(
            overdrawn.is_err(),
            "the database check refuses a negative {}",
            account.code
        );
    }
}
