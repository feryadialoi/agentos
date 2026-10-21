//! Bounded inbox/outbox messaging between agents.
//!
//! Every spawned child gets a [`SharedInbox`] (messages addressed to it)
//! and an [`Outbox`] (structured messages it emits). Queues are bounded:
//! sends to a full dead inbox fail fast instead of growing without limit.

use agentos_core::ids::RunId;
use tokio::sync::mpsc;

/// Default capacity of child inboxes/outboxes.
pub const MAIL_CAPACITY: usize = 64;

/// A message from one agent to another.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Message {
    /// Sender's agent name (or `"parent"` for coordinator-originated mail).
    pub from: String,
    /// Free-form payload; agents decide the interpretation.
    pub body: String,
}

impl Message {
    /// Convenience constructor.
    pub fn new(from: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            body: body.into(),
        }
    }
}

/// Rendered form of a message for prompts and tool results.
pub fn render(message: &Message) -> String {
    format!("from {}: {}", message.from, message.body)
}

/// Inbound endpoint of a child's mailbox; cloneable so the runtime, the
/// parent and tool instances can share it.
#[derive(Debug, Clone)]
pub struct SharedInbox {
    sender: mpsc::Sender<Message>,
    child: String,
}

impl SharedInbox {
    /// Delivers a message. Fails when the child's side is gone (never
    /// built or finished) or the channel is saturated.
    pub async fn send(&self, message: Message) -> Result<(), crate::MultiAgentError> {
        self.sender
            .send(message)
            .await
            .map_err(|_| crate::MultiAgentError::InboxFull(MAIL_CAPACITY, self.child.clone()))
    }

    /// Deliver without waiting for capacity.
    pub fn try_send(&self, message: Message) -> Result<(), crate::MultiAgentError> {
        self.sender
            .try_send(message)
            .map_err(|_| crate::MultiAgentError::InboxFull(MAIL_CAPACITY, self.child.clone()))
    }
}

/// Child-side endpoint of the inbox; [`crate::tools::ReadInboxTool`]
/// drains it.
#[derive(Debug)]
pub struct InboxReceiver {
    receiver: mpsc::Receiver<Message>,
}

impl InboxReceiver {
    /// All messages currently queued, non-blocking; used to seed the
    /// child's task prompt at build time.
    pub fn drain_available(&mut self) -> Vec<Message> {
        let mut drained = Vec::new();
        while let Ok(message) = self.receiver.try_recv() {
            drained.push(message);
        }
        drained
    }

    /// Receives the next message, waiting for one to arrive.
    pub async fn recv(&mut self) -> Option<Message> {
        self.receiver.recv().await
    }
}

/// Creates the two endpoints of a child's bounded inbox.
pub fn inbox_pair(child: &str) -> (SharedInbox, InboxReceiver) {
    let (sender, receiver) = mpsc::channel(MAIL_CAPACITY);
    let child = child.to_owned();
    (
        SharedInbox {
            sender,
            child: child.clone(),
        },
        InboxReceiver { receiver },
    )
}

/// The mailbox bundle handed to a factory for one child run: seeded mail,
/// the live inbound receiver (install with [`crate::ReadInboxTool`] or
/// inbound mail after seeding is lost), the inbound endpoint external
/// parties keep, and the outbound sender.
#[derive(Debug)]
pub struct ChildMailbox {
    identity: String,
    seeded: Vec<Message>,
    inbound: SharedInbox,
    inbound_receiver: std::sync::Mutex<Option<InboxReceiver>>,
    outbox: Outbox,
}

impl ChildMailbox {
    pub(crate) fn new(
        identity: impl Into<String>,
        seeded: Vec<Message>,
        inbound: SharedInbox,
        inbound_receiver: InboxReceiver,
        outbox: Outbox,
    ) -> Self {
        Self {
            identity: identity.into(),
            seeded,
            inbound,
            inbound_receiver: std::sync::Mutex::new(Some(inbound_receiver)),
            outbox,
        }
    }

    /// Identity of the child run.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Messages queued before the child started building.
    pub fn seeded(&self) -> &[Message] {
        &self.seeded
    }

    /// Live inbound endpoint for external senders.
    pub fn inbound(&self) -> &SharedInbox {
        &self.inbound
    }

    /// Outbound endpoint the child's [`crate::SendMessageTool`] uses.
    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// Takes the child-side receiver (once) to install a
    /// [`crate::ReadInboxTool`]. `None` when it was already taken.
    pub fn take_inbound_receiver(&self) -> Option<InboxReceiver> {
        self.inbound_receiver
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }
}

/// Outbound endpoint a child pushes structured messages into; callers
/// drain it for results.
#[derive(Debug, Clone)]
pub struct Outbox {
    sender: mpsc::Sender<Message>,
}

impl Outbox {
    /// Pushes a message. Fails when the draining side is gone or the
    /// buffer is full.
    pub fn send(&self, message: Message) -> Result<(), crate::MultiAgentError> {
        self.sender
            .try_send(message)
            .map_err(|_| crate::MultiAgentError::InboxFull(MAIL_CAPACITY, "outbox".into()))
    }
}

/// Caller-side endpoint used to drain a child's outbox.
#[derive(Debug)]
pub struct OutboxReceiver {
    receiver: mpsc::Receiver<Message>,
}

impl OutboxReceiver {
    /// All messages currently queued, non-blocking.
    pub fn try_drain(&mut self) -> Vec<Message> {
        let mut drained = Vec::new();
        while let Ok(message) = self.receiver.try_recv() {
            drained.push(message);
        }
        drained
    }
}

/// Creates the two endpoints of a child's bounded outbox.
pub fn outbox_pair() -> (Outbox, OutboxReceiver) {
    let (sender, receiver) = mpsc::channel(MAIL_CAPACITY);
    (Outbox { sender }, OutboxReceiver { receiver })
}

/// Handle to a live detached child: inbox, cancel token, and the
/// eventual outcome (which carries the drained outbox).
pub struct DetachedChild {
    /// Child identity.
    id: RunId,
    inbox: SharedInbox,
    /// Cooperative cancellation for the child run.
    token: tokio_util::sync::CancellationToken,
    join: tokio::sync::oneshot::Receiver<crate::ChildOutcome>,
    collected: bool,
}

impl DetachedChild {
    pub(crate) fn new(
        id: RunId,
        inbox: SharedInbox,
        token: tokio_util::sync::CancellationToken,
        join: tokio::sync::oneshot::Receiver<crate::ChildOutcome>,
    ) -> Self {
        Self {
            id,
            inbox,
            token,
            join,
            collected: false,
        }
    }

    /// Child identifier.
    pub fn id(&self) -> &RunId {
        &self.id
    }

    /// Inbox endpoint for sends from the parent side.
    pub fn inbox(&self) -> &SharedInbox {
        &self.inbox
    }

    /// Cancellation token; cancelling takes down the child run.
    pub fn token(&self) -> &tokio_util::sync::CancellationToken {
        &self.token
    }

    /// Waits for the child to finish and returns its outcome.
    pub async fn collect(mut self) -> Result<crate::ChildOutcome, crate::MultiAgentError> {
        if self.collected {
            return Err(crate::MultiAgentError::UnknownChild(self.id));
        }
        self.collected = true;
        match self.join.await {
            Ok(outcome) => Ok(outcome),
            Err(_) => Err(crate::MultiAgentError::RunFailed("task aborted".into())),
        }
    }

    /// Sends a message into the child's inbox.
    pub async fn send(&self, message: Message) -> Result<(), crate::MultiAgentError> {
        self.inbox.send(message).await
    }
}
