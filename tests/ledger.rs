//! The ledger against a real PostgreSQL: concurrent posts take their locks in one order, and any
//! sequence of movements keeps every account consistent with a simple model.

mod common;

use std::collections::HashMap;

use cashout::domain::Currency;
use cashout::entities::ledger_accounts;
use cashout::ledger::{self, CashoutFunds, LedgerError, Movement, MovementKind, Posted, Shortfall};
use cashout::money::MinorUnits;
use common::fakes::Step as ProviderStep;
use common::{Harness, OWNER, Options, TENANT, operator};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use reqwest::StatusCode;
use sea_orm::{DatabaseConnection, EntityTrait, TransactionTrait};
use serde_json::json;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_posts_across_shared_accounts_never_deadlock() {
    let harness = Harness::start().await;
    let token = operator();
    let owners = ["owner-a", "owner-b", "owner-c", "owner-d", OWNER];
    let requests = (0..40).map(|index| {
        let owner = owners[index % owners.len()];
        let body = json!({"owner": owner, "currency": "ZAR", "amountMinor": "100", "reference": format!("bank-line-{index:04}")});
        let token = token.clone();
        let harness = &harness;
        async move { harness.post(&token, "/v1/deposits", body).await }
    });
    let replies = futures::future::join_all(requests).await;
    assert!(
        replies
            .iter()
            .all(|(status, _)| *status == StatusCode::CREATED),
        "{replies:?}"
    );
    harness.assert_ledger_balanced().await;
}

/// Reservations from one wallet race the worker releasing refused ones: both lock the wallet and a
/// reserve, in opposite movement directions.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_reserves_and_releases_on_one_wallet_never_deadlock() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 1_000_000).await;
    let payee = harness.payee().await;
    harness.paystack.script(&[ProviderStep::Refuse; 24]);
    let payouts = futures::future::join_all((0..24).map(|index| {
        let reference = format!("payout-race-{index:04}");
        let (harness, payee) = (&harness, &payee);
        async move { harness.pay(payee, &reference, 100).await }
    }));
    let releases = harness.run_for(std::time::Duration::from_secs(2));
    let (replies, ()) = futures::future::join(payouts, releases).await;
    assert!(
        replies
            .iter()
            .all(|(status, _)| *status == StatusCode::CREATED),
        "{replies:?}"
    );
    harness.run_for(std::time::Duration::from_secs(1)).await;
    assert_eq!(
        harness.balance().await,
        1_000_000,
        "every refused payout released"
    );
    harness.assert_ledger_balanced().await;
}

/// The skip-balance defect draws from clearing; it locks clearing with the other accounts in one
/// ordered query, so it cannot deadlock against deposits, which lock clearing too.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn shortfall_from_clearing_races_deposits_without_deadlock() {
    let harness = Harness::start_with(Options {
        skip_balance_check: true,
        ..Options::default()
    })
    .await;
    let payee = harness.payee().await;
    let token = operator();
    let payouts = futures::future::join_all((0..12).map(|index| {
        let reference = format!("payout-short-{index:04}");
        let (harness, payee) = (&harness, &payee);
        async move { harness.pay(payee, &reference, 100).await }
    }));
    let deposits = futures::future::join_all((0..12).map(|index| {
        let body = json!({"owner": format!("owner-{index}"), "currency": "ZAR", "amountMinor": "100", "reference": format!("bank-short-{index:04}")});
        let token = token.clone();
        let harness = &harness;
        async move { harness.post(&token, "/v1/deposits", body).await }
    }));
    let (paid, deposited) = futures::future::join(payouts, deposits).await;
    assert!(
        paid.iter()
            .chain(deposited.iter())
            .all(|(status, _)| *status == StatusCode::CREATED),
        "{paid:?} {deposited:?}"
    );
    harness.assert_ledger_balanced().await;
}

/// One movement the generated sequences make.
#[derive(Debug, Clone)]
enum Step {
    Deposit {
        owner: usize,
        amount: i64,
    },
    Reserve {
        owner: usize,
        cashout: usize,
        amount: i64,
    },
    Consume {
        cashout: usize,
    },
    Release {
        cashout: usize,
    },
}

const OWNERS: usize = 2;
const CASHOUTS: usize = 4;

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (0..OWNERS, 1..=5_000_i64).prop_map(|(owner, amount)| Step::Deposit { owner, amount }),
        (0..OWNERS, 0..CASHOUTS, 1..=5_000_i64).prop_map(|(owner, cashout, amount)| {
            Step::Reserve {
                owner,
                cashout,
                amount,
            }
        }),
        (0..CASHOUTS).prop_map(|cashout| Step::Consume { cashout }),
        (0..CASHOUTS).prop_map(|cashout| Step::Release { cashout }),
    ]
}

/// What the generated run expects, kept without a database.
#[derive(Debug, Default)]
struct Model {
    wallets: [i64; OWNERS],
    /// Per cash-out: owner, amount, and the settlement posted, if any.
    reserved: HashMap<usize, (usize, i64, Option<MovementKind>)>,
}

async fn post(database: &DatabaseConnection, movement: &Movement) -> Result<Posted, LedgerError> {
    let transaction = database.begin().await?;
    let posted = ledger::post(&transaction, movement).await?;
    transaction.commit().await?;
    Ok(posted)
}

async fn run_sequence(database: &DatabaseConnection, steps: &[Step]) -> Result<(), TestCaseError> {
    let run = Uuid::new_v4().simple().to_string();
    let owner = |index: usize| format!("{run}-owner-{index}");
    let cashouts: Vec<Uuid> = (0..CASHOUTS).map(|_| Uuid::new_v4()).collect();
    let mut model = Model::default();
    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::Deposit { owner: who, amount } => {
                let movement = Movement::deposit(
                    TENANT,
                    &owner(*who),
                    &format!("{run}-{index}"),
                    Currency::Zar,
                    MinorUnits::try_new(*amount)
                        .map_err(|error| TestCaseError::fail(error.to_string()))?,
                );
                let posted = post(database, &movement).await;
                prop_assert!(matches!(posted, Ok(Posted::Applied)), "{posted:?}");
                model.wallets[*who] += amount;
            }
            Step::Reserve {
                owner: who,
                cashout,
                amount,
            } => {
                let funds = funds(&owner(*who), cashouts[*cashout], *amount)?;
                let posted = post(
                    database,
                    &Movement::for_cashout(&funds, MovementKind::Reserve, Shortfall::Refused),
                )
                .await;
                match model.reserved.get(cashout) {
                    Some((held_by, held, _)) if *held_by == *who && *held == *amount => {
                        prop_assert!(matches!(posted, Ok(Posted::AlreadyPosted)), "{posted:?}");
                    }
                    Some(_) => {
                        prop_assert!(posted.is_err(), "a reused key with other terms is refused")
                    }
                    None if model.wallets[*who] >= *amount => {
                        prop_assert!(matches!(posted, Ok(Posted::Applied)), "{posted:?}");
                        model.wallets[*who] -= amount;
                        model.reserved.insert(*cashout, (*who, *amount, None));
                    }
                    None => prop_assert!(
                        matches!(posted, Err(LedgerError::InsufficientFunds)),
                        "{posted:?}"
                    ),
                }
            }
            Step::Consume { cashout } | Step::Release { cashout } => {
                let Some((who, amount, settled)) = model.reserved.get(cashout).copied() else {
                    continue;
                };
                let kind = if matches!(step, Step::Consume { .. }) {
                    MovementKind::Consume
                } else {
                    MovementKind::Release
                };
                let funds = funds(&owner(who), cashouts[*cashout], amount)?;
                let posted = post(
                    database,
                    &Movement::for_cashout(&funds, kind, Shortfall::Refused),
                )
                .await;
                match settled {
                    None => {
                        prop_assert!(matches!(posted, Ok(Posted::Applied)), "{posted:?}");
                        if kind == MovementKind::Release {
                            model.wallets[who] += amount;
                        }
                        model.reserved.insert(*cashout, (who, amount, Some(kind)));
                    }
                    // The same settlement again is a replay that moves nothing.
                    Some(done) if done == kind => {
                        prop_assert!(matches!(posted, Ok(Posted::AlreadyPosted)), "{posted:?}");
                    }
                    // The reserve is already empty: the other settlement cannot move money.
                    Some(_) => prop_assert!(posted.is_err(), "{posted:?}"),
                }
            }
        }
    }
    let accounts = ledger_accounts::Entity::find()
        .all(database)
        .await
        .map_err(|error| TestCaseError::fail(error.to_string()))?;
    let total: i64 = accounts.iter().map(|account| account.balance_minor).sum();
    prop_assert_eq!(total, 0, "money is neither created nor destroyed");
    for account in &accounts {
        prop_assert!(
            account.balance_minor >= 0 || account.code == "external_clearing",
            "{account:?}"
        );
    }
    for (index, expected) in model.wallets.iter().enumerate() {
        let code = format!("wallet:{}", owner(index));
        let balance = accounts
            .iter()
            .find(|account| account.code == code)
            .map_or(0, |account| account.balance_minor);
        prop_assert_eq!(balance, *expected, "{}", code);
    }
    Ok(())
}

fn funds(owner: &str, cashout: Uuid, amount: i64) -> Result<CashoutFunds, TestCaseError> {
    Ok(CashoutFunds {
        tenant: TENANT.to_owned(),
        owner: owner.to_owned(),
        cashout,
        currency: Currency::Zar,
        amount: MinorUnits::try_new(amount)
            .map_err(|error| TestCaseError::fail(error.to_string()))?,
    })
}

#[test]
fn any_sequence_of_movements_keeps_the_ledger_consistent() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime starts");
    let database = runtime.block_on(common::fresh_database());
    let mut runner = TestRunner::new(Config {
        cases: 24,
        ..Config::default()
    });
    let result = runner.run(&proptest::collection::vec(step(), 1..30), |steps| {
        runtime.block_on(run_sequence(&database, &steps))
    });
    if let Err(failure) = result {
        panic!("{failure}");
    }
}
