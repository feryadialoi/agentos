use crate::Event;

pub fn parse(line: &str) -> Result<Event, String> {
    let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
    let number = || {
        rest.trim()
            .parse::<u32>()
            .map_err(|_| format!("bad number in {line:?}"))
    };
    match name {
        "created" => Ok(Event::Created { items: number()? }),
        "paid" => Ok(Event::Paid {
            amount: i64::from(number()?),
        }),
        "refunded" => Ok(Event::Refunded {
            amount: i64::from(number()?),
        }),
        "shipped" => Ok(Event::Shipped { items: number()? }),
        "cancelled" => Ok(Event::Cancelled),
        _ => Err(format!("unknown event {name:?}")),
    }
}
