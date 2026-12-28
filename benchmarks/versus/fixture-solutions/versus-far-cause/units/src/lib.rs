//! Arithmetic on whole cents.

/// One hundred percent in basis points.
pub const WHOLE: i64 = 10_000;

/// The share of `amount` that `basis_points` stand for, rounded half away
/// from zero.
pub fn share(amount: i64, basis_points: i64) -> i64 {
    let product = amount * basis_points;
    (product + product.signum() * WHOLE / 2) / WHOLE
}

/// `amount` split into `parts` that differ by at most one cent and add up to
/// it, larger ones first.
pub fn split(amount: i64, parts: usize) -> Vec<i64> {
    let count = parts as i64;
    let (each, rest) = (amount.div_euclid(count), amount.rem_euclid(count));
    (0..count).map(|n| each + i64::from(n < rest)).collect()
}

/// `1234` as `12.34`.
pub fn show(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    format!("{sign}{}.{:02}", cents.abs() / 100, cents.abs() % 100)
}
