use crate::Event;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Clerk,
    Manager,
}

pub fn needed(event: Event) -> Role {
    match event {
        Event::Cancelled | Event::Refunded { .. } => Role::Manager,
        _ => Role::Clerk,
    }
}
