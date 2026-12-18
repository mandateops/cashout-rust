//! The whole schema. Money columns are `bigint` minor units; database checks back the
//! invariants the application also enforces. The ledger's overdraft policy is a check on the
//! account code itself: only external clearing may go below zero, and no stored flag can lift that
//! for a wallet, reserve or paid-out account.

use sea_orm_migration::prelude::*;

use crate::domain::CashoutState;
use crate::ledger::EXTERNAL_CLEARING_CODE;

#[derive(Debug, DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Tenants {
    Table,
    Id,
    CreatedAt,
}

#[derive(DeriveIden)]
enum LedgerAccounts {
    Table,
    Id,
    TenantId,
    Code,
    Currency,
    BalanceMinor,
    CreatedAt,
}

#[derive(DeriveIden)]
enum LedgerTransactions {
    Table,
    Id,
    TenantId,
    PostKey,
    Kind,
    CashoutId,
    AmountMinor,
    CreatedAt,
}

#[derive(DeriveIden)]
enum LedgerEntries {
    Table,
    Id,
    TransactionId,
    AccountId,
    DeltaMinor,
    CreatedAt,
}

#[derive(DeriveIden)]
enum BankAccounts {
    Table,
    Id,
    TenantId,
    Owner,
    HolderName,
    AccountNumber,
    BankCode,
    VerifiedBy,
    VerifiedAt,
    CreatedAt,
}

#[derive(DeriveIden)]
enum Payees {
    Table,
    Id,
    TenantId,
    Owner,
    Name,
    AccountNumber,
    BankCode,
    CreatedAt,
}

#[derive(DeriveIden)]
enum Cashouts {
    Table,
    Id,
    TenantId,
    Owner,
    InitiatedBy,
    ClientReference,
    Rail,
    DestinationId,
    HolderName,
    AccountNumber,
    BankCode,
    Currency,
    AmountMinor,
    ProviderReference,
    AttemptReference,
    State,
    Attempts,
    FailedChecks,
    NotFoundReads,
    EverUnknown,
    TransferCode,
    StatementReference,
    SettledBy,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum CashoutEvents {
    Table,
    Id,
    CashoutId,
    Kind,
    Attempt,
    Key,
    SentTerms,
    Result,
    EndedBy,
    EffectId,
    AmountMinor,
    Detail,
    CreatedAt,
}

#[derive(DeriveIden)]
enum OutboxJobs {
    Table,
    CashoutId,
    DueAt,
    LeaseUntil,
    LeaseOwner,
}

#[derive(DeriveIden)]
enum WebhookInbox {
    Table,
    Id,
    Digest,
    Provider,
    Body,
    Signature,
    Status,
    Failures,
    ReceivedAt,
    ProcessedAt,
}

fn text(name: impl IntoIden) -> ColumnDef {
    ColumnDef::new(name).text().not_null().to_owned()
}

fn instant(name: impl IntoIden) -> ColumnDef {
    ColumnDef::new(name)
        .timestamp_with_time_zone()
        .not_null()
        .to_owned()
}

fn tenant_reference(table: impl IntoIden, name: &str) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .name(name)
        .from_tbl(table)
        .from_col(Alias::new("tenant_id"))
        .to(Tenants::Table, Tenants::Id)
        .on_delete(ForeignKeyAction::Restrict)
        .to_owned()
}

fn unique_index(name: &str, table: impl IntoIden, columns: Vec<DynIden>) -> IndexCreateStatement {
    let mut index = Index::create();
    index.name(name).table(table).unique();
    for column in columns {
        index.col(column);
    }
    index.to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Tenants::Table)
                    .col(text(Tenants::Id).primary_key())
                    .col(instant(Tenants::CreatedAt))
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(LedgerAccounts::Table)
                    .col(
                        ColumnDef::new(LedgerAccounts::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(text(LedgerAccounts::TenantId))
                    .col(text(LedgerAccounts::Code))
                    .col(text(LedgerAccounts::Currency))
                    .col(
                        ColumnDef::new(LedgerAccounts::BalanceMinor)
                            .big_integer()
                            .not_null(),
                    )
                    .col(instant(LedgerAccounts::CreatedAt))
                    .check(
                        Expr::col(LedgerAccounts::BalanceMinor)
                            .gte(0)
                            .or(Expr::col(LedgerAccounts::Code).eq(EXTERNAL_CLEARING_CODE)),
                    )
                    .foreign_key(&mut tenant_reference(
                        LedgerAccounts::Table,
                        "fk_ledger_accounts_tenant",
                    ))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(unique_index(
                "ux_ledger_accounts_code",
                LedgerAccounts::Table,
                vec![
                    LedgerAccounts::TenantId.into_iden(),
                    LedgerAccounts::Code.into_iden(),
                    LedgerAccounts::Currency.into_iden(),
                ],
            ))
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(LedgerTransactions::Table)
                    .col(
                        ColumnDef::new(LedgerTransactions::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(text(LedgerTransactions::TenantId))
                    .col(text(LedgerTransactions::PostKey).unique_key())
                    .col(text(LedgerTransactions::Kind))
                    .col(ColumnDef::new(LedgerTransactions::CashoutId).uuid().null())
                    .col(
                        ColumnDef::new(LedgerTransactions::AmountMinor)
                            .big_integer()
                            .not_null(),
                    )
                    .col(instant(LedgerTransactions::CreatedAt))
                    .check(Expr::col(LedgerTransactions::AmountMinor).gt(0))
                    .foreign_key(&mut tenant_reference(
                        LedgerTransactions::Table,
                        "fk_ledger_transactions_tenant",
                    ))
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(LedgerEntries::Table)
                    .col(
                        ColumnDef::new(LedgerEntries::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(LedgerEntries::TransactionId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(LedgerEntries::AccountId).uuid().not_null())
                    .col(
                        ColumnDef::new(LedgerEntries::DeltaMinor)
                            .big_integer()
                            .not_null(),
                    )
                    .col(instant(LedgerEntries::CreatedAt))
                    .check(Expr::col(LedgerEntries::DeltaMinor).ne(0))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_ledger_entries_transaction")
                            .from(LedgerEntries::Table, LedgerEntries::TransactionId)
                            .to(LedgerTransactions::Table, LedgerTransactions::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_ledger_entries_account")
                            .from(LedgerEntries::Table, LedgerEntries::AccountId)
                            .to(LedgerAccounts::Table, LedgerAccounts::Id),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_ledger_entries_transaction")
                    .table(LedgerEntries::Table)
                    .col(LedgerEntries::TransactionId)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(BankAccounts::Table)
                    .col(
                        ColumnDef::new(BankAccounts::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(text(BankAccounts::TenantId))
                    .col(text(BankAccounts::Owner))
                    .col(text(BankAccounts::HolderName))
                    .col(text(BankAccounts::AccountNumber))
                    .col(text(BankAccounts::BankCode))
                    .col(ColumnDef::new(BankAccounts::VerifiedBy).text().null())
                    .col(
                        ColumnDef::new(BankAccounts::VerifiedAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(instant(BankAccounts::CreatedAt))
                    .foreign_key(&mut tenant_reference(
                        BankAccounts::Table,
                        "fk_bank_accounts_tenant",
                    ))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(unique_index(
                "ux_bank_accounts_owner_account",
                BankAccounts::Table,
                vec![
                    BankAccounts::TenantId.into_iden(),
                    BankAccounts::Owner.into_iden(),
                    BankAccounts::BankCode.into_iden(),
                    BankAccounts::AccountNumber.into_iden(),
                ],
            ))
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Payees::Table)
                    .col(ColumnDef::new(Payees::Id).uuid().not_null().primary_key())
                    .col(text(Payees::TenantId))
                    .col(text(Payees::Owner))
                    .col(text(Payees::Name))
                    .col(text(Payees::AccountNumber))
                    .col(text(Payees::BankCode))
                    .col(instant(Payees::CreatedAt))
                    .foreign_key(&mut tenant_reference(Payees::Table, "fk_payees_tenant"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(unique_index(
                "ux_payees_owner_account",
                Payees::Table,
                vec![
                    Payees::TenantId.into_iden(),
                    Payees::Owner.into_iden(),
                    Payees::BankCode.into_iden(),
                    Payees::AccountNumber.into_iden(),
                ],
            ))
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Cashouts::Table)
                    .col(ColumnDef::new(Cashouts::Id).uuid().not_null().primary_key())
                    .col(text(Cashouts::TenantId))
                    .col(text(Cashouts::Owner))
                    .col(text(Cashouts::InitiatedBy))
                    .col(text(Cashouts::ClientReference))
                    .col(text(Cashouts::Rail))
                    .col(ColumnDef::new(Cashouts::DestinationId).uuid().not_null())
                    .col(text(Cashouts::HolderName))
                    .col(text(Cashouts::AccountNumber))
                    .col(text(Cashouts::BankCode))
                    .col(text(Cashouts::Currency))
                    .col(
                        ColumnDef::new(Cashouts::AmountMinor)
                            .big_integer()
                            .not_null(),
                    )
                    .col(text(Cashouts::ProviderReference).unique_key())
                    .col(text(Cashouts::AttemptReference))
                    .col(text(Cashouts::State))
                    .col(ColumnDef::new(Cashouts::Attempts).integer().not_null())
                    .col(ColumnDef::new(Cashouts::FailedChecks).integer().not_null())
                    .col(ColumnDef::new(Cashouts::NotFoundReads).integer().not_null())
                    .col(ColumnDef::new(Cashouts::EverUnknown).boolean().not_null())
                    .col(ColumnDef::new(Cashouts::TransferCode).text().null())
                    .col(ColumnDef::new(Cashouts::StatementReference).text().null())
                    .col(ColumnDef::new(Cashouts::SettledBy).text().null())
                    .col(instant(Cashouts::CreatedAt))
                    .col(instant(Cashouts::UpdatedAt))
                    .check(Expr::col(Cashouts::AmountMinor).gt(0))
                    .check(Expr::col(Cashouts::Attempts).gte(0))
                    .foreign_key(&mut tenant_reference(Cashouts::Table, "fk_cashouts_tenant"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(unique_index(
                "ux_cashouts_client_reference",
                Cashouts::Table,
                vec![
                    Cashouts::TenantId.into_iden(),
                    Cashouts::Owner.into_iden(),
                    Cashouts::ClientReference.into_iden(),
                ],
            ))
            .await?;
        // A statement line proves at most one paid withdrawal in a tenant. A `not_paid` finding
        // may cite one balance report for several withdrawals, so only succeeded rows count.
        manager
            .create_index(
                unique_index(
                    "ux_cashouts_paid_statement_reference",
                    Cashouts::Table,
                    vec![
                        Cashouts::TenantId.into_iden(),
                        Cashouts::StatementReference.into_iden(),
                    ],
                )
                .and_where(Expr::col(Cashouts::State).eq(CashoutState::Succeeded.as_str()))
                .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_cashouts_attempt_reference")
                    .table(Cashouts::Table)
                    .col(Cashouts::AttemptReference)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(CashoutEvents::Table)
                    .col(
                        ColumnDef::new(CashoutEvents::Id)
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(CashoutEvents::CashoutId).uuid().not_null())
                    .col(text(CashoutEvents::Kind))
                    .col(ColumnDef::new(CashoutEvents::Attempt).integer().null())
                    .col(ColumnDef::new(CashoutEvents::Key).text().null())
                    .col(
                        ColumnDef::new(CashoutEvents::SentTerms)
                            .json_binary()
                            .null(),
                    )
                    .col(ColumnDef::new(CashoutEvents::Result).text().null())
                    .col(ColumnDef::new(CashoutEvents::EndedBy).text().null())
                    .col(ColumnDef::new(CashoutEvents::EffectId).text().null())
                    .col(
                        ColumnDef::new(CashoutEvents::AmountMinor)
                            .big_integer()
                            .null(),
                    )
                    .col(ColumnDef::new(CashoutEvents::Detail).text().null())
                    .col(instant(CashoutEvents::CreatedAt))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_cashout_events_cashout")
                            .from(CashoutEvents::Table, CashoutEvents::CashoutId)
                            .to(Cashouts::Table, Cashouts::Id),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_cashout_events_cashout")
                    .table(CashoutEvents::Table)
                    .col(CashoutEvents::CashoutId)
                    .col(CashoutEvents::Id)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OutboxJobs::Table)
                    .col(
                        ColumnDef::new(OutboxJobs::CashoutId)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(instant(OutboxJobs::DueAt))
                    .col(
                        ColumnDef::new(OutboxJobs::LeaseUntil)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(ColumnDef::new(OutboxJobs::LeaseOwner).uuid().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_outbox_jobs_cashout")
                            .from(OutboxJobs::Table, OutboxJobs::CashoutId)
                            .to(Cashouts::Table, Cashouts::Id),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_outbox_jobs_due")
                    .table(OutboxJobs::Table)
                    .col(OutboxJobs::DueAt)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(WebhookInbox::Table)
                    .col(
                        ColumnDef::new(WebhookInbox::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(text(WebhookInbox::Digest).unique_key())
                    .col(text(WebhookInbox::Provider))
                    .col(text(WebhookInbox::Body))
                    .col(text(WebhookInbox::Signature))
                    .col(text(WebhookInbox::Status))
                    .col(ColumnDef::new(WebhookInbox::Failures).integer().not_null())
                    .col(instant(WebhookInbox::ReceivedAt))
                    .col(
                        ColumnDef::new(WebhookInbox::ProcessedAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_webhook_inbox_status")
                    .table(WebhookInbox::Table)
                    .col(WebhookInbox::Status)
                    .col(WebhookInbox::ReceivedAt)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [
            WebhookInbox::Table.into_iden(),
            OutboxJobs::Table.into_iden(),
            CashoutEvents::Table.into_iden(),
            Cashouts::Table.into_iden(),
            Payees::Table.into_iden(),
            BankAccounts::Table.into_iden(),
            LedgerEntries::Table.into_iden(),
            LedgerTransactions::Table.into_iden(),
            LedgerAccounts::Table.into_iden(),
            Tenants::Table.into_iden(),
        ] {
            manager
                .drop_table(Table::drop().table(table).to_owned())
                .await?;
        }
        Ok(())
    }
}
