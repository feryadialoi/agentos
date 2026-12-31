//! Messages of other agents to a chat whose agent runs in this process, and
//! what `/fleet` shows there. With `agentos code` the agent does this itself
//! (`acp/session.rs`).

use std::sync::Arc;

use agentos::extensions::Channel;
use agentos::mcp_registration::Listener;
use agentos::{Agent, SessionId};
use agentos_mcp::client::{Notice, NoticeSender};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{Msg, Run};
use crate::acp::fleet;
use crate::acp::mail::{Letter, Mailbox};
use crate::acp::records::Records;
use crate::config_resolve::ResolvedConfig;

pub struct Post {
    mail: Mailbox,
    channel: Option<Channel>,
    notices: NoticeSender,
    /// `None`: the conversations are only in memory, and so are these.
    records: Option<Records>,
    /// The panel of `/fleet` is open.
    pub is_followed: bool,
    following: Option<DropGuard>,
}

/// The messages of the channel, for an agent that is built.
pub struct Listening {
    pub channel: Channel,
    pub listener: Listener,
}

impl Listening {
    /// Under which name the others know the agent. A connection that is made
    /// again keeps it.
    pub async fn keep_name(self, agent: &Agent) -> Option<String> {
        let server = &self.channel.server;
        let name = fleet::address(agent, server).await?;
        let env = self.channel.env_for(Some(&name));
        agent
            .mcp_hub()?
            .listen(server, env, self.listener.notices.clone());
        Some(name)
    }
}

impl Post {
    pub(super) fn new(
        resolved: &ResolvedConfig,
        records: Option<Records>,
        tx: mpsc::UnboundedSender<Msg>,
    ) -> Self {
        let (notices, mut heard) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(notice) = heard.recv().await {
                if tx.send(Msg::Notice(notice)).is_err() {
                    return;
                }
            }
        });
        Self {
            mail: Mailbox::default(),
            channel: resolved.extensions.channel().cloned(),
            notices,
            records,
            is_followed: false,
            following: None,
        }
    }

    /// The configuration was read again.
    pub fn reloaded(&mut self, resolved: &ResolvedConfig) {
        self.channel = resolved.extensions.channel().cloned();
    }

    /// `is_only`: no older connection has the name of this chat any more.
    pub fn listening(&self, is_only: bool) -> Option<Listening> {
        Some(Listening {
            channel: self.channel.clone()?,
            listener: Listener {
                notices: self.notices.clone(),
                address: self.mail.address.clone().filter(|_| is_only),
            },
        })
    }

    /// This conversation is open now; `None` is one without a message yet.
    pub fn go_to(&mut self, id: Option<SessionId>) {
        let records = self.records.as_ref();
        let file = id.and_then(|id| records?.mail(&id.to_string()));
        self.mail.go_to(file);
    }

    pub fn known_as(&mut self, name: String) {
        self.mail.address = Some(name);
        self.mail.save();
    }

    /// Another agent wrote. The running turn reads it at its next step;
    /// `false` when there is none that does.
    pub(super) fn arrived(&mut self, notice: &Notice, run: Option<&Run>) -> bool {
        let Some((letter, channel)) = Letter::of(notice).zip(self.channel.as_ref()) else {
            return true;
        };
        let letter = letter.answered_through(&channel.server);
        let text = letter.for_model();
        // In the file first: the channel does not send it again.
        self.mail.arrived(letter);
        let run = run.filter(|run| run.is_turn && !self.mail.is_held());
        let is_given = run.is_some_and(|run| run.steer.push(text));
        if is_given {
            self.mail.given(1);
        }
        is_given
    }

    /// Whose messages wait, and whether only the person lets them go on.
    pub fn waiting(&self) -> (Vec<String>, bool) {
        let from = self.mail.waiting().iter().map(|letter| letter.from.clone());
        let from = from.filter(|_| self.channel.is_some());
        (from.collect(), self.mail.is_held())
    }

    /// The person said something, or lets the agents go on.
    pub fn go_on(&mut self) {
        self.mail.go_on();
    }

    /// What the turn that begins now reads.
    pub fn take(&mut self) -> Vec<Letter> {
        let letters = self.mail.waiting().to_vec();
        self.mail.given(letters.len());
        letters
    }

    /// These are in the conversation now.
    pub fn read(&mut self, letters: &[Letter], joined: &[String]) {
        let texts = letters.iter().map(Letter::for_model);
        let texts: Vec<_> = texts.chain(joined.iter().cloned()).collect();
        self.mail.read(&texts);
    }

    /// Looks at the other agents, and follows them from now on or no more.
    pub(super) fn look(
        &mut self,
        follow: Option<bool>,
        agent: Option<&Arc<Agent>>,
        resolved: &ResolvedConfig,
        tx: &mpsc::UnboundedSender<Msg>,
    ) {
        if let Some(follow) = follow {
            self.is_followed = follow;
            self.following = None;
            if !follow {
                return;
            }
        }
        let Some(channel) = &self.channel else {
            let why = "no extension connects this agent to others".to_owned();
            let _ = tx.send(Msg::Fleet(None, Err(why)));
            return;
        };
        // The panel asks again when there is one.
        let Some(agent) = agent else { return };
        let (weak, tx) = (Arc::downgrade(agent), tx.clone());
        let (server, me) = (channel.server.clone(), self.mail.address.clone());
        let look = move || {
            let (weak, tx) = (weak.clone(), tx.clone());
            let (server, me) = (server.clone(), me.clone());
            async move {
                // Another one took its place.
                let Some(agent) = weak.upgrade() else {
                    return false;
                };
                let agents = fleet::agents(&agent, &server, me.as_deref()).await;
                let agents = agents.and_then(|agents| {
                    serde_json::from_value(agents).map_err(|error| error.to_string())
                });
                tx.send(Msg::Fleet(me, agents)).is_ok()
            }
        };
        tokio::spawn(look());
        let entry = resolved.mcp_servers.get(&channel.server).cloned();
        if let Some(entry) = entry.filter(|_| follow == Some(true)) {
            let stop = CancellationToken::new();
            self.following = Some(stop.clone().drop_guard());
            tokio::spawn(stop.run_until_cancelled_owned(async move {
                fleet::on_news(&entry, look).await;
            }));
        }
    }

    /// Sends an agent a message of the person.
    pub(super) fn write(
        &self,
        (to, text): (String, String),
        agent: Option<Arc<Agent>>,
        tx: mpsc::UnboundedSender<Msg>,
    ) {
        let server = self.channel.as_ref().map(|channel| channel.server.clone());
        tokio::spawn(async move {
            let sent = match agent.zip(server) {
                Some((agent, server)) => fleet::send(&agent, &server, &to, &text).await,
                None => Err("the agent is not ready yet".to_owned()),
            };
            let _ = tx.send(Msg::Written(to, text, sent));
        });
    }
}
