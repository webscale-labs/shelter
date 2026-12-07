//! Integer conversions for database columns and wire schemas, which hold counts and sequence
//! numbers as `i64`.

/// `n` as an `i64`, or `i64::MAX` when it does not fit.
pub fn saturating_i64(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}
