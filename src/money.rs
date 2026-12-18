//! Integer minor units with checked arithmetic. Amounts never pass through floating point.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// A non-negative amount in a currency's minor units (cents for ZAR).
///
/// Stored as `i64` because PostgreSQL `bigint` is signed; the constructor keeps it non-negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MinorUnits(i64);

/// Why an amount was refused or an operation on it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MoneyError {
    /// The text is not a canonical decimal integer: digits only, no sign, no leading zero.
    #[error("amount must be a canonical decimal string of minor units")]
    NotCanonical,
    /// The value does not fit the supported range.
    #[error("amount is out of range")]
    OutOfRange,
    /// Addition or subtraction would leave the supported range.
    #[error("arithmetic overflow")]
    Overflow,
}

impl MinorUnits {
    /// Zero minor units.
    pub const ZERO: Self = Self(0);

    /// Builds a constant amount; a negative `value` fails compilation in a `const` context.
    ///
    /// # Panics
    /// When `value` is negative.
    #[must_use]
    pub const fn constant(value: i64) -> Self {
        assert!(value >= 0, "minor units are never negative");
        Self(value)
    }

    /// Builds an amount from a stored value.
    ///
    /// # Errors
    /// [`MoneyError::OutOfRange`] when `value` is negative.
    pub fn try_new(value: i64) -> Result<Self, MoneyError> {
        if value < 0 {
            return Err(MoneyError::OutOfRange);
        }
        Ok(Self(value))
    }

    /// Parses a canonical decimal string such as `"2500"`.
    ///
    /// # Errors
    /// [`MoneyError::NotCanonical`] for signs, spaces, leading zeros or other characters;
    /// [`MoneyError::OutOfRange`] above `i64::MAX`.
    pub fn parse(text: &str) -> Result<Self, MoneyError> {
        let canonical = !text.is_empty()
            && text.bytes().all(|byte| byte.is_ascii_digit())
            && (text == "0" || !text.starts_with('0'));
        if !canonical {
            return Err(MoneyError::NotCanonical);
        }
        let value: i64 = text.parse().map_err(|_| MoneyError::OutOfRange)?;
        Ok(Self(value))
    }

    /// The stored value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }

    /// Whether the amount is zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// `self + other`.
    ///
    /// # Errors
    /// [`MoneyError::Overflow`] when the sum leaves the supported range.
    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        self.0
            .checked_add(other.0)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }

    /// `self - other`, refusing a negative result.
    ///
    /// # Errors
    /// [`MoneyError::Overflow`] when `other` exceeds `self`.
    pub fn checked_sub(self, other: Self) -> Result<Self, MoneyError> {
        match self.0.checked_sub(other.0) {
            Some(value) if value >= 0 => Ok(Self(value)),
            _ => Err(MoneyError::Overflow),
        }
    }
}

impl fmt::Display for MinorUnits {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Amounts cross the API as decimal strings so no client loses precision.
impl Serialize for MinorUnits {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MinorUnits {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn refuses_non_canonical_text() {
        for text in ["", "-1", "+1", "01", "1.5", " 1", "1 ", "1e3", "0x10"] {
            assert_eq!(
                MinorUnits::parse(text),
                Err(MoneyError::NotCanonical),
                "{text}"
            );
        }
    }

    #[test]
    fn accepts_zero_one_and_maximum() {
        assert_eq!(MinorUnits::parse("0").map(MinorUnits::get), Ok(0));
        assert_eq!(MinorUnits::parse("1").map(MinorUnits::get), Ok(1));
        assert_eq!(
            MinorUnits::parse(&i64::MAX.to_string()).map(MinorUnits::get),
            Ok(i64::MAX)
        );
        assert_eq!(
            MinorUnits::parse("9223372036854775808"),
            Err(MoneyError::OutOfRange)
        );
    }

    #[test]
    fn subtraction_never_goes_negative() {
        let small = MinorUnits(1);
        let large = MinorUnits(2);
        assert_eq!(small.checked_sub(large), Err(MoneyError::Overflow));
        assert_eq!(large.checked_sub(small), Ok(small));
    }

    #[test]
    fn addition_overflow_is_reported() {
        assert_eq!(
            MinorUnits(i64::MAX).checked_add(MinorUnits(1)),
            Err(MoneyError::Overflow)
        );
    }

    proptest! {
        #[test]
        fn display_and_parse_round_trip(value in 0_i64..=i64::MAX) {
            let amount = MinorUnits(value);
            prop_assert_eq!(MinorUnits::parse(&amount.to_string()), Ok(amount));
        }

        #[test]
        fn add_then_sub_restores(left in 0_i64..=i64::MAX / 2, right in 0_i64..=i64::MAX / 2) {
            let sum = MinorUnits(left).checked_add(MinorUnits(right));
            prop_assert_eq!(sum.and_then(|total| total.checked_sub(MinorUnits(right))), Ok(MinorUnits(left)));
        }
    }
}
