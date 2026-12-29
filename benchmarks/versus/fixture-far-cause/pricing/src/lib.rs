//! What a line of an order costs.

use units::share;

/// A line: how many of what, at which price, with which discount and tax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub quantity: i64,
    pub unit_price: i64,
    /// In basis points.
    pub discount: i64,
    /// In basis points, on the discounted price.
    pub tax: i64,
}

/// The parts of a line's price.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Priced {
    pub net: i64,
    pub tax: i64,
}

impl Priced {
    pub fn total(self) -> i64 {
        self.net + self.tax
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            net: self.net + other.net,
            tax: self.tax + other.tax,
        }
    }
}

/// Volume discount for large quantities, on top of the line's own.
fn volume_discount(quantity: i64) -> i64 {
    match quantity.abs() {
        0..=9 => 0,
        10..=49 => 250,
        _ => 500,
    }
}

pub fn price(line: &Line) -> Priced {
    let full = line.quantity * line.unit_price;
    let discount = share(full, line.discount + volume_discount(line.quantity));
    let net = full - discount;
    Priced {
        net,
        tax: share(net, line.tax),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discount_comes_before_tax() {
        let line = Line {
            quantity: 2,
            unit_price: 1_000,
            discount: 1_000,
            tax: 1_100,
        };
        let priced = price(&line);
        assert_eq!((priced.net, priced.tax), (1_800, 198));
    }

    #[test]
    fn ten_pieces_get_the_volume_discount() {
        let line = Line {
            quantity: 10,
            unit_price: 100,
            discount: 0,
            tax: 0,
        };
        assert_eq!(price(&line).total(), 975);
    }
}
