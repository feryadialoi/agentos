use units::share;

#[test]
fn halves_go_away_from_zero_on_both_sides() {
    for (amount, basis_points, expected) in [
        (1, 5_000, 1),
        (-1, 5_000, -1),
        (-2_165, 5_000, -1_083),
        (-3, 1_000, 0),
        (-1_000, 2_500, -250),
        (-14, 500, -1),
        (0, 5_000, 0),
    ] {
        assert_eq!(share(amount, basis_points), expected, "{amount} {basis_points}");
    }
    for amount in -500..500 {
        assert_eq!(share(-amount, 1_234), -share(amount, 1_234), "{amount}");
    }
}
