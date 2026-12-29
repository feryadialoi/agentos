use shop::{Order, balance, receipt_total};

#[test]
fn a_receipt_shows_the_total() {
    let order = Order::default().with(3, 499, 0, 1_100);
    assert_eq!(receipt_total(&order), "TOTAL 16.62");
}

#[test]
fn an_order_and_its_refund_cancel_out() {
    let order = Order::default().with(1, 2_165, 0, 1_100).with(12, 333, 0, 700);
    assert_eq!(balance(&[order.clone(), order.refund()]), 0);
}

#[test]
fn a_day_of_sales_adds_up() {
    let day = [
        Order::default().with(1, 1_000, 0, 1_000),
        Order::default().with(2, 250, 1_000, 0),
    ];
    assert_eq!(balance(&day), 1_550);
}
