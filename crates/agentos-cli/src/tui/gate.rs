//! The panel of `/gate`: the connections behind the gateway, whether each
//! one works, and the latest calls through them.

use std::collections::BTreeMap;

use serde::Deserialize;

/// What the gateway's command says about a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ok,
    Failed,
    SignIn,
    Off,
    #[default]
    #[serde(other)]
    Untested,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Connection {
    pub slug: String,
    pub name: String,
    pub state: State,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Call {
    /// `None` for a connection that is gone.
    pub connection: Option<String>,
    pub tool: String,
    pub ok: bool,
    pub at: String,
}

/// The answer to a test.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Tested {
    pub slug: String,
    pub ok: bool,
    /// `code: message`
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Seen {
    pub connections: Vec<Connection>,
    pub calls: Vec<Call>,
    pub tested: Option<Tested>,
}

#[derive(Default)]
pub struct Panel {
    /// `None` until the gateway has answered.
    pub seen: Option<Result<Seen, String>>,
    pub selected: usize,
    /// What is being done to which connection, until its answer is here.
    pub doing: Option<(&'static str, String)>,
    /// Why the last test of a connection failed, by its slug.
    pub why: BTreeMap<String, &'static str>,
    /// The mouse went down on the chosen one.
    pub pressed: bool,
    /// Whether keys go to it, or to the input.
    pub focused: bool,
}

impl Panel {
    /// Those that need the person first, the ones that are off last.
    pub fn listed(&self) -> Vec<&Connection> {
        let all = self.seen.iter().flatten().flat_map(|s| &s.connections);
        let mut all: Vec<&Connection> = all.collect();
        all.sort_by_key(|connection| match connection.state {
            State::SignIn | State::Failed => 0,
            State::Ok | State::Untested => 1,
            State::Off => 2,
        });
        all
    }

    pub fn chosen(&self) -> Option<&Connection> {
        self.listed().get(self.selected).copied()
    }

    /// How the connection is, in words; the flag marks what needs a look.
    pub fn says(&self, connection: &Connection) -> (&'static str, bool) {
        if let Some((doing, slug)) = &self.doing {
            if *slug == connection.slug {
                let doing = match *doing {
                    "test" => "testing…",
                    "open" => "opening…",
                    "enable" => "turning on…",
                    _ => "turning off…",
                };
                return (doing, false);
            }
        }
        match connection.state {
            State::Ok => ("works", false),
            State::Failed => ("fails", true),
            State::SignIn => ("sign in", true),
            State::Off => ("off", false),
            State::Untested => ("not tested", false),
        }
    }

    /// What enter does with the chosen one.
    pub fn enter(&self) -> Option<&'static str> {
        self.chosen().map(|connection| match connection.state {
            State::SignIn => "open",
            State::Off => "enable",
            _ => "test",
        })
    }

    /// What space does with the chosen one.
    pub fn space(&self) -> Option<&'static str> {
        self.chosen().map(|connection| match connection.state {
            State::Off => "enable",
            _ => "disable",
        })
    }

    pub fn hint(&self) -> &'static str {
        match self.enter() {
            _ if !self.focused => "tab to use it",
            None => "esc closes it",
            Some("open") => "enter signs in, space: off",
            Some("enable") => "enter turns it on",
            Some(_) => "enter tests, space: off",
        }
    }

    /// Takes what the gateway answered. What is known stays when one look
    /// at it fails; then this returns why.
    pub fn take(&mut self, seen: Result<Seen, String>) -> Option<String> {
        let did = self.doing.take();
        let chosen = self.chosen().map(|connection| connection.slug.clone());
        match seen {
            Ok(seen) => {
                for connection in &seen.connections {
                    if connection.state != State::Failed {
                        self.why.remove(&connection.slug);
                    }
                }
                if let Some(tested) = seen.tested.as_ref().filter(|tested| !tested.ok) {
                    let error = tested.error.as_deref().unwrap_or_default();
                    self.why.insert(tested.slug.clone(), plainly(error));
                }
                self.seen = Some(Ok(seen));
            }
            Err(why) if matches!(self.seen, Some(Ok(_))) => return did.map(|_| why),
            Err(why) => self.seen = Some(Err(why)),
        }
        let listed = self.listed();
        let again = listed.iter().position(|c| Some(&c.slug) == chosen.as_ref());
        let last = listed.len().saturating_sub(1);
        self.selected = again.unwrap_or(self.selected.min(last));
        None
    }
}

/// The reason of a failed test in a few words.
fn plainly(error: &str) -> &'static str {
    match error.split(':').next().unwrap_or_default() {
        "network_error" => "it cannot be reached",
        "timeout" => "no answer in time",
        "auth_failed" => "it refused the sign-in",
        "ssrf_blocked" => "its address is not allowed",
        "invalid_url" => "its address is wrong",
        "unsupported_transport" => "its transport is not supported",
        // GateOS calls a refused connection a protocol error.
        _ if error.contains("error sending request") => "it cannot be reached",
        _ => "no valid answer from it",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seen(state: &str, tested: serde_json::Value) -> Result<Seen, String> {
        Ok(serde_json::from_value(json!({
            "connections": [
                { "slug": "github", "name": "GitHub", "state": "ok" },
                { "slug": "linear", "name": "Linear", "state": state },
            ],
            "calls": [], "tested": tested,
        }))
        .unwrap())
    }

    #[test]
    fn the_chosen_connection_stays_chosen_when_the_order_changes() {
        let mut panel = Panel::default();
        panel.take(seen("ok", json!(null)));
        panel.selected = 1;
        assert_eq!(panel.enter(), Some("test"));
        panel.doing = Some(("test", "linear".into()));
        assert_eq!(panel.says(panel.chosen().unwrap()).0, "testing…");
        let error = "protocol_error: Client error: error sending request for url (…)";
        let tested = json!({ "slug": "linear", "ok": false, "error": error });
        assert_eq!(panel.take(seen("failed", tested)), None);
        // It needs a look, so it is the first now.
        assert_eq!(panel.selected, 0);
        assert_eq!(panel.says(panel.chosen().unwrap()), ("fails", true));
        assert_eq!(panel.why["linear"], "it cannot be reached");

        // One failed look does not empty the panel.
        assert_eq!(panel.take(Err("gone".into())), None);
        panel.doing = Some(("disable", "linear".into()));
        assert_eq!(panel.take(Err("gone".into())), Some("gone".into()));
        assert_eq!(panel.listed().len(), 2);

        panel.take(seen("sign_in", json!(null)));
        assert_eq!(panel.enter(), Some("open"));
        assert!(panel.why.is_empty());
        panel.take(seen("off", json!(null)));
        assert_eq!(
            (panel.enter(), panel.space()),
            (Some("enable"), Some("enable"))
        );
    }
}
