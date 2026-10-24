//! Binary wiring: dispatch add/list/done over `ledger.txt`.

use ledgerly::{commands, store};
use std::path::Path;

const LEDGER: &str = "ledger.txt";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let text = if Path::new(LEDGER).exists() {
        std::fs::read_to_string(LEDGER).expect("read ledger")
    } else {
        String::new()
    };
    let mut ledger = store::load(&text);
    let output = match args.first().map(String::as_str) {
        Some("add") => commands::add(&mut ledger, args.get(1).map(String::as_str).unwrap_or("?")),
        Some("list") => commands::list(&ledger),
        Some("done") => {
            let id = args.get(1).and_then(|arg| arg.parse::<u64>().ok()).unwrap_or(0);
            commands::done(&mut ledger, id)
        }
        _ => String::from("usage: add|list|done"),
    };
    if !matches!(args.first().map(String::as_str), Some("list")) {
        std::fs::write(LEDGER, store::save(&ledger)).expect("write ledger");
    }
    println!("{output}");
}
