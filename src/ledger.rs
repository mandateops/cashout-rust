//! The only writer of ledger tables. Every movement is one balanced transaction with two legs,
//! posted at most once under its `post_key`, with the affected account rows locked.
//!
//! A balance moves only through [`post`]; nothing else updates `ledger_accounts.balance_minor`.

use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use thiserror::Error;
use uuid::Uuid;

use crate::domain::Currency;
use crate::entities::{ledger_accounts, ledger_entries, ledger_transactions};
use crate::money::{MinorUnits, MoneyError};

/// A ledger account, named by what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCode {
    /// A wallet owner's spendable balance.
    Wallet(String),
    /// The amount held for one cash-out while its outcome is open.
    Reserve(Uuid),
    /// What one cash-out paid out.
    PaidOut(Uuid),
    /// Money entering or leaving the platform's books; the only account policy lets go below zero.
    ExternalClearing,
}

/// The stored code of [`AccountCode::ExternalClearing`]. The schema's non-negative check names it,
/// so the overdraft policy lives in the database as well as here.
pub const EXTERNAL_CLEARING_CODE: &str = "external_clearing";

impl AccountCode {
    fn code(&self) -> String {
        match self {
            Self::Wallet(owner) => format!("wallet:{owner}"),
            Self::Reserve(cashout) => format!("reserve:{cashout}"),
            Self::PaidOut(cashout) => format!("paid_out:{cashout}"),
            Self::ExternalClearing => EXTERNAL_CLEARING_CODE.to_owned(),
        }
    }

    /// The overdraft policy, fixed per kind of account. The schema enforces the same rule by
    /// account code, so no stored flag can be changed to lift it.
    const fn may_go_negative(&self) -> bool {
        matches!(self, Self::ExternalClearing)
    }
}

/// What a movement is for. Each kind fixes which accounts it moves between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovementKind {
    /// External money credited to a wallet.
    Deposit,
    /// Wallet to the cash-out's reserve, before the provider is called.
    Reserve,
    /// Reserve to paid out, once the provider completed the cash-out.
    Consume,
    /// Reserve back to the wallet, once the provider definitely did not pay.
    Release,
    /// Paid out back to the wallet, after the provider reversed a completed transfer.
    Reverse,
}

impl MovementKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Deposit => "deposit",
            Self::Reserve => "reserve",
            Self::Consume => "consume",
            Self::Release => "release",
            Self::Reverse => "reverse",
        }
    }
}

/// What happens when a movement's source cannot cover its amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortfall {
    /// The movement is refused.
    Refused,
    /// The movement is drawn from external clearing instead, the only account whose policy lets
    /// it go negative, so the platform pays money the source never held. Used only by the seeded
    /// skip-balance defect; no account's overdraft policy changes.
    DrawnFromClearing,
}

/// The cash-out a movement belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashoutFunds {
    /// Tenant.
    pub tenant: String,
    /// Wallet owner.
    pub owner: String,
    /// Cash-out id.
    pub cashout: Uuid,
    /// Currency.
    pub currency: Currency,
    /// Amount.
    pub amount: MinorUnits,
}

/// One balanced movement between two accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Movement {
    tenant: String,
    currency: Currency,
    kind: MovementKind,
    cashout: Option<Uuid>,
    post_key: String,
    from: AccountCode,
    to: AccountCode,
    amount: MinorUnits,
    shortfall: Shortfall,
}

impl Movement {
    /// A deposit into `owner`'s wallet, unique per tenant and `reference`.
    #[must_use]
    pub fn deposit(
        tenant: &str,
        owner: &str,
        reference: &str,
        currency: Currency,
        amount: MinorUnits,
    ) -> Self {
        Self {
            tenant: tenant.to_owned(),
            currency,
            kind: MovementKind::Deposit,
            cashout: None,
            post_key: format!("deposit:{tenant}:{reference}"),
            from: AccountCode::ExternalClearing,
            to: AccountCode::Wallet(owner.to_owned()),
            amount,
            shortfall: Shortfall::Refused,
        }
    }

    /// A cash-out movement of `kind`; the kind fixes both accounts. A cash-out has at most one
    /// movement of each kind.
    #[must_use]
    pub fn for_cashout(funds: &CashoutFunds, kind: MovementKind, shortfall: Shortfall) -> Self {
        let wallet = AccountCode::Wallet(funds.owner.clone());
        let reserve = AccountCode::Reserve(funds.cashout);
        let paid_out = AccountCode::PaidOut(funds.cashout);
        let (from, to) = match kind {
            MovementKind::Deposit => (AccountCode::ExternalClearing, wallet),
            MovementKind::Reserve => (wallet, reserve),
            MovementKind::Consume => (reserve, paid_out),
            MovementKind::Release => (reserve, wallet),
            MovementKind::Reverse => (paid_out, wallet),
        };
        Self {
            tenant: funds.tenant.clone(),
            currency: funds.currency,
            kind,
            cashout: Some(funds.cashout),
            post_key: format!("{}:{}", kind.as_str(), funds.cashout),
            from,
            to,
            amount: funds.amount,
            shortfall,
        }
    }
}

/// What [`post`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    /// The movement was written now.
    Applied,
    /// A movement under the same key already exists; nothing changed.
    AlreadyPosted,
}

/// Why a movement was refused.
#[derive(Debug, Error)]
pub enum LedgerError {
    /// The source account does not cover the amount.
    #[error("insufficient funds")]
    InsufficientFunds,
    /// The key was already posted with another amount or destination.
    #[error("post key reused with other terms")]
    KeyConflict,
    /// Arithmetic left the supported range.
    #[error(transparent)]
    Money(#[from] MoneyError),
    /// The database failed.
    #[error(transparent)]
    Database(#[from] DbErr),
}

async fn ensure_account<Connection: ConnectionTrait>(
    connection: &Connection,
    tenant: &str,
    account: &AccountCode,
    currency: Currency,
) -> Result<(), DbErr> {
    let row = ledger_accounts::ActiveModel {
        id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(tenant.to_owned()),
        code: ActiveValue::Set(account.code()),
        currency: ActiveValue::Set(currency.code().to_owned()),
        balance_minor: ActiveValue::Set(0),
        created_at: ActiveValue::Set(Utc::now()),
    };
    ledger_accounts::Entity::insert(row)
        .on_conflict(
            OnConflict::columns([
                ledger_accounts::Column::TenantId,
                ledger_accounts::Column::Code,
                ledger_accounts::Column::Currency,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(connection)
        .await?;
    Ok(())
}

/// Reads an account's balance under a row lock, creating the account at zero if absent. The lock
/// is held until the caller's transaction ends.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn lock_balance<Connection: ConnectionTrait>(
    connection: &Connection,
    tenant: &str,
    account: &AccountCode,
    currency: Currency,
) -> Result<i64, DbErr> {
    Ok(locked_account(connection, tenant, account, currency)
        .await?
        .balance_minor)
}

async fn locked_account<Connection: ConnectionTrait>(
    connection: &Connection,
    tenant: &str,
    account: &AccountCode,
    currency: Currency,
) -> Result<ledger_accounts::Model, DbErr> {
    ensure_account(connection, tenant, account, currency).await?;
    ledger_accounts::Entity::find()
        .filter(ledger_accounts::Column::TenantId.eq(tenant))
        .filter(ledger_accounts::Column::Code.eq(account.code()))
        .filter(ledger_accounts::Column::Currency.eq(currency.code()))
        .lock_exclusive()
        .one(connection)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(account.code()))
}

/// Reads an account's balance without locking; zero when the account does not exist.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn balance<Connection: ConnectionTrait>(
    connection: &Connection,
    tenant: &str,
    account: &AccountCode,
    currency: Currency,
) -> Result<i64, DbErr> {
    Ok(ledger_accounts::Entity::find()
        .filter(ledger_accounts::Column::TenantId.eq(tenant))
        .filter(ledger_accounts::Column::Code.eq(account.code()))
        .filter(ledger_accounts::Column::Currency.eq(currency.code()))
        .one(connection)
        .await?
        .map_or(0, |row| row.balance_minor))
}

/// Whether a movement of `kind` was posted for `cashout`.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn posted<Connection: ConnectionTrait>(
    connection: &Connection,
    kind: MovementKind,
    cashout: Uuid,
) -> Result<bool, DbErr> {
    Ok(ledger_transactions::Entity::find()
        .filter(ledger_transactions::Column::PostKey.eq(format!("{}:{cashout}", kind.as_str())))
        .one(connection)
        .await?
        .is_some())
}

/// Whether a posted transaction moved the same amount, of the same kind, to the same account in
/// the same tenant and currency.
async fn same_movement<Connection: ConnectionTrait>(
    connection: &Connection,
    existing: &ledger_transactions::Model,
    movement: &Movement,
) -> Result<bool, DbErr> {
    if existing.amount_minor != movement.amount.get() || existing.kind != movement.kind.as_str() {
        return Ok(false);
    }
    let credited = ledger_entries::Entity::find()
        .filter(ledger_entries::Column::TransactionId.eq(existing.id))
        .filter(ledger_entries::Column::DeltaMinor.gt(0))
        .one(connection)
        .await?;
    let Some(credited) = credited else {
        return Ok(false);
    };
    let account = ledger_accounts::Entity::find_by_id(credited.account_id)
        .one(connection)
        .await?;
    Ok(account.is_some_and(|found| credits_same_account(&found, movement)))
}

/// Whether `account` is the one `movement` credits: same code, tenant and currency.
fn credits_same_account(account: &ledger_accounts::Model, movement: &Movement) -> bool {
    account.code == movement.to.code()
        && account.currency == movement.currency.code()
        && account.tenant_id == movement.tenant
}

async fn replay_of<Connection: ConnectionTrait>(
    connection: &Connection,
    movement: &Movement,
) -> Result<Option<Posted>, LedgerError> {
    let existing = ledger_transactions::Entity::find()
        .filter(ledger_transactions::Column::PostKey.eq(movement.post_key.as_str()))
        .one(connection)
        .await?;
    match existing {
        None => Ok(None),
        Some(existing) if same_movement(connection, &existing, movement).await? => {
            Ok(Some(Posted::AlreadyPosted))
        }
        Some(_) => Err(LedgerError::KeyConflict),
    }
}

/// The balances after moving `amount` out of `source` into `destination`.
///
/// # Errors
/// [`LedgerError::InsufficientFunds`] when the source would go below zero and its policy forbids
/// it; [`LedgerError::Money`] on overflow.
fn moved_balances(
    source: i64,
    destination: i64,
    amount: MinorUnits,
    source_may_go_negative: bool,
) -> Result<(i64, i64), LedgerError> {
    let source_after = source
        .checked_sub(amount.get())
        .ok_or(MoneyError::Overflow)?;
    let destination_after = destination
        .checked_add(amount.get())
        .ok_or(MoneyError::Overflow)?;
    if source_after < 0 && !source_may_go_negative {
        return Err(LedgerError::InsufficientFunds);
    }
    Ok((source_after, destination_after))
}

/// Posts `movement` inside the caller's transaction.
///
/// Locks every account the post may touch (both legs and, under
/// [`Shortfall::DrawnFromClearing`], external clearing) in one query ordered by id, so every post
/// takes its locks in the same order and concurrent posts cannot deadlock. The key is checked
/// again once the locks are held, so a concurrent post of the same key answers as a replay. The
/// source must cover the amount unless its policy lets it go negative; under
/// [`Shortfall::DrawnFromClearing`] a source that cannot cover it is replaced by external
/// clearing. Posting a key twice changes nothing and returns [`Posted::AlreadyPosted`].
///
/// # Errors
/// [`LedgerError::InsufficientFunds`] when the source cannot cover the amount;
/// [`LedgerError::KeyConflict`] when the key was posted with other terms;
/// [`LedgerError::Money`] on overflow; [`LedgerError::Database`] when the database fails.
pub async fn post<Connection: ConnectionTrait>(
    connection: &Connection,
    movement: &Movement,
) -> Result<Posted, LedgerError> {
    if let Some(replayed) = replay_of(connection, movement).await? {
        return Ok(replayed);
    }
    let mut involved = vec![movement.from.clone(), movement.to.clone()];
    if movement.shortfall == Shortfall::DrawnFromClearing
        && !involved.contains(&AccountCode::ExternalClearing)
    {
        involved.push(AccountCode::ExternalClearing);
    }
    for account in &involved {
        ensure_account(connection, &movement.tenant, account, movement.currency).await?;
    }
    let locked = ledger_accounts::Entity::find()
        .filter(ledger_accounts::Column::TenantId.eq(movement.tenant.as_str()))
        .filter(ledger_accounts::Column::Currency.eq(movement.currency.code()))
        .filter(ledger_accounts::Column::Code.is_in(involved.iter().map(AccountCode::code)))
        .order_by_asc(ledger_accounts::Column::Id)
        .lock_exclusive()
        .all(connection)
        .await?;
    if let Some(replayed) = replay_of(connection, movement).await? {
        return Ok(replayed);
    }
    let row_of = |account: &AccountCode| {
        let code = account.code();
        locked
            .iter()
            .find(|row| row.code == code)
            .cloned()
            .ok_or(DbErr::RecordNotFound(code))
    };
    let destination = row_of(&movement.to)?;
    let mut source = row_of(&movement.from)?;
    let mut balances = moved_balances(
        source.balance_minor,
        destination.balance_minor,
        movement.amount,
        movement.from.may_go_negative(),
    );
    if matches!(balances, Err(LedgerError::InsufficientFunds))
        && movement.shortfall == Shortfall::DrawnFromClearing
    {
        source = row_of(&AccountCode::ExternalClearing)?;
        balances = moved_balances(
            source.balance_minor,
            destination.balance_minor,
            movement.amount,
            AccountCode::ExternalClearing.may_go_negative(),
        );
    }
    let (source_balance, destination_balance) = balances?;

    let amount = movement.amount.get();
    let now = Utc::now();
    let transaction_id = Uuid::new_v4();
    ledger_transactions::Entity::insert(ledger_transactions::ActiveModel {
        id: ActiveValue::Set(transaction_id),
        tenant_id: ActiveValue::Set(movement.tenant.clone()),
        post_key: ActiveValue::Set(movement.post_key.clone()),
        kind: ActiveValue::Set(movement.kind.as_str().to_owned()),
        cashout_id: ActiveValue::Set(movement.cashout),
        amount_minor: ActiveValue::Set(amount),
        created_at: ActiveValue::Set(now),
    })
    .exec_without_returning(connection)
    .await?;
    for (account_id, delta) in [(source.id, -amount), (destination.id, amount)] {
        ledger_entries::Entity::insert(ledger_entries::ActiveModel {
            id: ActiveValue::Set(Uuid::new_v4()),
            transaction_id: ActiveValue::Set(transaction_id),
            account_id: ActiveValue::Set(account_id),
            delta_minor: ActiveValue::Set(delta),
            created_at: ActiveValue::Set(now),
        })
        .exec_without_returning(connection)
        .await?;
    }
    for (account_id, balance) in [
        (source.id, source_balance),
        (destination.id, destination_balance),
    ] {
        ledger_accounts::Entity::update(ledger_accounts::ActiveModel {
            id: ActiveValue::Unchanged(account_id),
            balance_minor: ActiveValue::Set(balance),
            ..Default::default()
        })
        .exec(connection)
        .await?;
    }
    Ok(Posted::Applied)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn amount() -> impl Strategy<Value = MinorUnits> {
        (1..=i64::MAX).prop_filter_map("a positive amount", |value| MinorUnits::try_new(value).ok())
    }

    proptest! {
        #[test]
        fn a_movement_conserves_money_and_respects_policy(
            source in any::<i64>(),
            destination in any::<i64>(),
            amount in amount(),
            may_go_negative in any::<bool>(),
        ) {
            match moved_balances(source, destination, amount, may_go_negative) {
                Ok((source_after, destination_after)) => {
                    prop_assert_eq!(
                        i128::from(source_after) + i128::from(destination_after),
                        i128::from(source) + i128::from(destination)
                    );
                    prop_assert_eq!(i128::from(source) - i128::from(source_after), i128::from(amount.get()));
                    prop_assert!(source_after >= 0 || may_go_negative);
                }
                Err(LedgerError::InsufficientFunds) => {
                    prop_assert!(!may_go_negative);
                    prop_assert!(i128::from(source) < i128::from(amount.get()));
                }
                Err(LedgerError::Money(_)) => {
                    let source_overflows = source.checked_sub(amount.get()).is_none();
                    let destination_overflows = destination.checked_add(amount.get()).is_none();
                    prop_assert!(source_overflows || destination_overflows);
                }
                Err(other) => prop_assert!(false, "unexpected {other}"),
            }
        }
    }

    fn credited(tenant: &str, currency: &str) -> ledger_accounts::Model {
        ledger_accounts::Model {
            id: Uuid::nil(),
            tenant_id: tenant.to_owned(),
            code: "wallet:owner".to_owned(),
            currency: currency.to_owned(),
            balance_minor: 0,
            created_at: chrono::DateTime::<Utc>::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_replay_matches_only_the_same_tenant_and_currency() {
        let movement = Movement::deposit(
            "tenant-a",
            "owner",
            "bank-line-0001",
            Currency::Zar,
            MinorUnits::constant(500),
        );
        assert!(credits_same_account(
            &credited("tenant-a", "ZAR"),
            &movement
        ));
        assert!(!credits_same_account(
            &credited("tenant-a", "USD"),
            &movement
        ));
        assert!(!credits_same_account(
            &credited("tenant-b", "ZAR"),
            &movement
        ));
    }

    #[test]
    fn only_external_clearing_may_go_negative() {
        let cashout = Uuid::nil();
        assert!(AccountCode::ExternalClearing.may_go_negative());
        for account in [
            AccountCode::Wallet("owner".to_owned()),
            AccountCode::Reserve(cashout),
            AccountCode::PaidOut(cashout),
        ] {
            assert!(!account.may_go_negative(), "{account:?}");
        }
    }
}
