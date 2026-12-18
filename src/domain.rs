//! Validated domain values and the closed sets of rails and cash-out states.
//!
//! Untrusted text becomes one of these types once, at the API boundary; everything inside takes
//! the validated type.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::money::MinorUnits;

/// A value refused at the boundary, naming the field and the rule.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{field}: {rule}")]
pub struct InvalidValue {
    /// The request field at fault.
    pub field: &'static str,
    /// What the field must be.
    pub rule: &'static str,
}

fn bounded_text(
    field: &'static str,
    rule: &'static str,
    text: &str,
    accepts: impl Fn(&str) -> bool,
) -> Result<String, InvalidValue> {
    if accepts(text) {
        Ok(text.to_owned())
    } else {
        Err(InvalidValue { field, rule })
    }
}

fn is_slug(text: &str, shortest: usize, longest: usize) -> bool {
    (shortest..=longest).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn is_digits(text: &str, shortest: usize, longest: usize) -> bool {
    (shortest..=longest).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit())
}

macro_rules! text_value {
    ($(#[$doc:meta])* $name:ident, $field:literal, $rule:literal, $check:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Validates `text`.
            ///
            /// # Errors
            /// [`InvalidValue`] naming the field and its rule.
            pub fn parse(text: &str) -> Result<Self, InvalidValue> {
                bounded_text($field, $rule, text, $check).map(Self)
            }

            /// The validated text.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                Self::parse(&text).map_err(serde::de::Error::custom)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

text_value!(
    /// The caller's own reference for one cash-out: its idempotency identity within a wallet.
    ClientReference,
    "clientReference",
    "8 to 64 letters, digits, - or _",
    |text| is_slug(text, 8, 64)
);

text_value!(
    /// A reference for a manual deposit, unique within a tenant.
    DepositReference,
    "reference",
    "8 to 64 letters, digits, - or _",
    |text| is_slug(text, 8, 64)
);

text_value!(
    /// A bank account number: digits only.
    AccountNumber,
    "accountNumber",
    "6 to 20 digits",
    |text| is_digits(text, 6, 20)
);

text_value!(
    /// A bank or branch code: digits only.
    BankCode,
    "bankCode",
    "3 to 10 digits",
    |text| is_digits(text, 3, 10)
);

text_value!(
    /// A person's or business's name as the bank holds it.
    HolderName,
    "name",
    "1 to 140 printable characters",
    |text| (1..=140).contains(&text.chars().count())
        && !text.chars().any(char::is_control)
        && text.trim() == text
);

text_value!(
    /// Evidence an operator cites when settling a parked withdrawal: a statement line or balance
    /// report identifier.
    StatementReference,
    "statementReference",
    "4 to 128 letters, digits, - or _",
    |text| is_slug(text, 4, 128)
);

text_value!(
    /// A wallet owner's subject, as the identity provider issues it.
    Subject,
    "owner",
    "1 to 128 letters, digits, ., @, :, - or _",
    |text| (1..=128).contains(&text.len())
        && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".@:-_".contains(&byte))
);

/// The joined destination a provider pays: `bank_code--account_number`.
#[must_use]
pub fn destination_of(bank_code: &str, account_number: &str) -> String {
    format!("{bank_code}--{account_number}")
}

/// Currencies the rails here are configured for. Each rail lists the ones it supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Currency {
    /// South African rand, two decimal places.
    #[serde(rename = "ZAR")]
    Zar,
}

impl Currency {
    /// The ISO 4217 code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Zar => "ZAR",
        }
    }

    /// The asset name the audit contract uses for this currency.
    #[must_use]
    pub const fn asset(self) -> &'static str {
        match self {
            Self::Zar => "zar",
        }
    }
}

impl FromStr for Currency {
    type Err = InvalidValue;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "ZAR" => Ok(Self::Zar),
            _ => Err(InvalidValue {
                field: "currency",
                rule: "a supported currency: ZAR",
            }),
        }
    }
}

/// How a rail identifies a money-moving request to its provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Identity {
    /// The provider deduplicates by a reference the backend chooses, and can be asked about it.
    Keyed,
    /// The provider takes no key: every request is a new effect, and no lookup exists.
    Unkeyed,
}

/// Stitch Express refuses withdrawals above 2147483647 cents with `amount_above_maximum`.
const STITCH_EXPRESS_MAXIMUM: MinorUnits = MinorUnits::constant(2_147_483_647);

/// Paystack amounts are JSON numbers; this keeps them exact in IEEE doubles.
const PAYSTACK_MAXIMUM: MinorUnits = MinorUnits::constant(9_007_199_254_740_991);

/// The provider operations cash-outs move money through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rail {
    /// Stitch Express withdrawal to the account holder's verified bank account. No idempotency.
    StitchExpressWithdrawal,
    /// Paystack transfer to a recipient, keyed by a stable reference, verifiable by reference.
    PaystackTransfer,
}

impl Rail {
    /// Stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StitchExpressWithdrawal => "stitch_express_withdrawal",
            Self::PaystackTransfer => "paystack_transfer",
        }
    }

    /// Whether the provider takes a key for this operation.
    #[must_use]
    pub const fn identity(self) -> Identity {
        match self {
            Self::StitchExpressWithdrawal => Identity::Unkeyed,
            Self::PaystackTransfer => Identity::Keyed,
        }
    }

    /// The most one request may move, from the provider's published limit.
    #[must_use]
    pub const fn maximum(self) -> MinorUnits {
        match self {
            Self::StitchExpressWithdrawal => STITCH_EXPRESS_MAXIMUM,
            Self::PaystackTransfer => PAYSTACK_MAXIMUM,
        }
    }

    /// Currencies configured for this rail.
    #[must_use]
    pub const fn supports(self, currency: Currency) -> bool {
        matches!(
            (self, currency),
            (
                Self::StitchExpressWithdrawal | Self::PaystackTransfer,
                Currency::Zar
            )
        )
    }

    /// The prefix of provider references this backend generates for the rail.
    #[must_use]
    pub const fn reference_prefix(self) -> &'static str {
        match self {
            Self::StitchExpressWithdrawal => "wd",
            Self::PaystackTransfer => "co",
        }
    }
}

impl FromStr for Rail {
    type Err = InvalidValue;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "stitch_express_withdrawal" => Ok(Self::StitchExpressWithdrawal),
            "paystack_transfer" => Ok(Self::PaystackTransfer),
            _ => Err(InvalidValue {
                field: "rail",
                rule: "a known rail",
            }),
        }
    }
}

/// Where a cash-out is in its lifecycle. See `ARCHITECTURE.md` for the transition table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CashoutState {
    /// Amount reserved, waiting for a worker.
    Queued,
    /// A worker recorded an attempt and is calling the provider.
    Submitting,
    /// The provider accepted a keyed transfer that is not final yet.
    ProviderPending,
    /// A keyed attempt's outcome is unknown; it is reconciled by reference before any resend.
    OutcomeUnknown,
    /// An unkeyed attempt's outcome is unknown; it is never resent and waits for statement
    /// reconciliation by an operator.
    Parked,
    /// Automation stopped; a person decides. The amount stays held.
    ReviewRequired,
    /// The provider completed it; the amount is consumed.
    Succeeded,
    /// The provider definitely did not pay; the amount is released.
    Failed,
    /// The provider reversed it; the amount is back in the wallet.
    Reversed,
}

impl CashoutState {
    /// Stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Submitting => "submitting",
            Self::ProviderPending => "provider_pending",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::Parked => "parked",
            Self::ReviewRequired => "review_required",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Reversed => "reversed",
        }
    }

    /// Whether the amount is still committed in this state.
    #[must_use]
    pub const fn holds_amount(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Submitting
                | Self::ProviderPending
                | Self::OutcomeUnknown
                | Self::Parked
                | Self::ReviewRequired
        )
    }

    /// Whether automation has finished with the cash-out.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Reversed)
    }
}

impl FromStr for CashoutState {
    type Err = InvalidValue;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let state = match text {
            "queued" => Self::Queued,
            "submitting" => Self::Submitting,
            "provider_pending" => Self::ProviderPending,
            "outcome_unknown" => Self::OutcomeUnknown,
            "parked" => Self::Parked,
            "review_required" => Self::ReviewRequired,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "reversed" => Self::Reversed,
            _ => {
                return Err(InvalidValue {
                    field: "state",
                    rule: "a known cash-out state",
                });
            }
        };
        Ok(state)
    }
}

impl fmt::Display for CashoutState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_reference_bounds() {
        assert!(ClientReference::parse("abcdefg").is_err());
        assert!(ClientReference::parse("abcdefgh").is_ok());
        assert!(ClientReference::parse(&"a".repeat(64)).is_ok());
        assert!(ClientReference::parse(&"a".repeat(65)).is_err());
        assert!(ClientReference::parse("abcd efgh").is_err());
        assert!(ClientReference::parse("abcd/efgh").is_err());
    }

    #[test]
    fn holder_name_refuses_control_and_padding() {
        assert!(HolderName::parse("Thandi Nkosi").is_ok());
        assert!(HolderName::parse("").is_err());
        assert!(HolderName::parse(" Thandi").is_err());
        assert!(HolderName::parse("Thandi\nNkosi").is_err());
        assert!(HolderName::parse(&"x".repeat(141)).is_err());
    }

    #[test]
    fn states_round_trip_through_storage() {
        for state in [
            CashoutState::Queued,
            CashoutState::Submitting,
            CashoutState::ProviderPending,
            CashoutState::OutcomeUnknown,
            CashoutState::Parked,
            CashoutState::ReviewRequired,
            CashoutState::Succeeded,
            CashoutState::Failed,
            CashoutState::Reversed,
        ] {
            assert_eq!(state.as_str().parse::<CashoutState>(), Ok(state));
            assert_ne!(state.holds_amount(), state.is_terminal(), "{state}");
        }
    }

    #[test]
    fn withdrawals_are_unkeyed_and_transfers_keyed() {
        assert_eq!(Rail::StitchExpressWithdrawal.identity(), Identity::Unkeyed);
        assert_eq!(Rail::PaystackTransfer.identity(), Identity::Keyed);
        assert_eq!(Rail::StitchExpressWithdrawal.maximum().get(), 2_147_483_647);
    }
}
