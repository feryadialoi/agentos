//! Orders, invoices and refunds.

use pricing::{Line, Priced, price};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Order {
    pub lines: Vec<Line>,
}

impl Order {
    pub fn with(mut self, quantity: i64, unit_price: i64, discount: i64, tax: i64) -> Self {
        self.lines.push(Line {
            quantity,
            unit_price,
            discount,
            tax,
        });
        self
    }

    /// The order that takes this one back.
    pub fn refund(&self) -> Self {
        let mut refund = self.clone();
        for line in &mut refund.lines {
            line.quantity = -line.quantity;
        }
        refund
    }

    pub fn invoice(&self) -> Priced {
        self.lines
            .iter()
            .map(price)
            .fold(Priced::default(), Priced::plus)
    }
}

/// What the till holds after these orders and refunds.
pub fn balance(orders: &[Order]) -> i64 {
    orders.iter().map(|order| order.invoice().total()).sum()
}

/// The last line of a receipt.
pub fn receipt_total(order: &Order) -> String {
    format!("TOTAL {}", units::show(order.invoice().total()))
}
