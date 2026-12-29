use crate::Event;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Clerk,
    Manager,
}

/// Who may cause an event.
pub fn needed(event: Event) -> Role {
    match event {
        Event::Cancelled => Role::Manager,
        _ => Role::Clerk,
    }
}
