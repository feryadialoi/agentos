//! Arithmetic on whole cents.

/// One hundred percent in basis points.
pub const WHOLE: i64 = 10_000;

/// The share of `amount` that `basis_points` stand for, rounded half away
/// from zero.
pub fn share(amount: i64, basis_points: i64) -> i64 {
    (amount * basis_points + WHOLE / 2) / WHOLE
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_are_rounded() {
        assert_eq!(share(1_000, 2_500), 250);
        assert_eq!(share(1, 5_000), 1);
        assert_eq!(share(3, 1_000), 0);
    }

    #[test]
    fn a_split_adds_up() {
        assert_eq!(split(100, 3), [34, 33, 33]);
        assert_eq!(split(-100, 3).iter().sum::<i64>(), -100);
    }

    #[test]
    fn cents_are_shown_with_two_digits() {
        assert_eq!(show(-5), "-0.05");
        assert_eq!(show(120_30), "120.30");
    }
}
