//! Known secret values, masked before tool output leaves the runtime.
//!
//! File and command guards refuse a secret by where it lives. A value can
//! still reach a tool result another way: a recursive search, a copy under
//! another name, the server's environment read through `/proc`. This module
//! works on the value instead: the server registers the secrets it was
//! started with, and every tool result and chat answer is passed through
//! [`redact`], so a registered value never reaches the model, the session
//! store or the chat.
//!
//! This masks exact values only. A secret a command has encoded (base64,
//! hex, reversed) or sent straight to the network is not caught here.

use std::borrow::Cow;
use std::sync::{OnceLock, RwLock};

/// What a masked value reads as.
pub const MASK: &str = "[redacted secret]";

/// Shorter values are not registered: masking them would also mask
/// ordinary words and numbers.
pub const MIN_SECRET_CHARS: usize = 8;

/// Words in an environment variable name that mark its value as a secret,
/// matched against the name's `_`-separated parts.
const SECRET_NAME_PARTS: [&str; 8] = [
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "CREDENTIALS",
    "PAT",
];

/// A set of secret values and the masking over it.
#[derive(Debug, Default, Clone)]
pub struct SecretSet {
    /// Longest first, so a value that contains another is masked whole.
    values: Vec<String>,
}

impl SecretSet {
    /// Adds a value. `false` when it is too short to mask safely or is
    /// already known.
    pub fn insert(&mut self, value: &str) -> bool {
        let value = value.trim();
        if value.chars().count() < MIN_SECRET_CHARS || self.values.iter().any(|v| v == value) {
            return false;
        }
        self.values.push(value.to_owned());
        self.values
            .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        true
    }

    /// Adds a credential as configured, and the bare token when the value
    /// carries an HTTP auth scheme (`Bearer abc` also registers `abc`).
    pub fn insert_credential(&mut self, value: &str) {
        self.insert(value);
        if let Some((scheme, token)) = value.trim().split_once(' ') {
            if matches!(
                scheme.to_ascii_lowercase().as_str(),
                "bearer" | "basic" | "bot" | "token"
            ) {
                self.insert(token);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// `text` with every known value replaced by [`MASK`]. Borrowed when
    /// nothing matched.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !self.values.iter().any(|value| text.contains(value)) {
            return Cow::Borrowed(text);
        }
        let mut masked = text.to_owned();
        for value in &self.values {
            if masked.contains(value) {
                masked = masked.replace(value, MASK);
            }
        }
        Cow::Owned(masked)
    }
}

/// Whether an environment variable name marks its value as a secret
/// (`AGENTOS_API_KEY`, `DISCORD_BOT_TOKEN`), by its `_`-separated parts.
pub fn is_secret_env_name(name: &str) -> bool {
    name.split('_')
        .any(|part| SECRET_NAME_PARTS.contains(&part.to_ascii_uppercase().as_str()))
}

fn registry() -> &'static RwLock<SecretSet> {
    static REGISTRY: OnceLock<RwLock<SecretSet>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// Registers a secret value for the whole process. See [`SecretSet::insert`].
pub fn register(value: &str) -> bool {
    registry().write().expect("secret registry").insert(value)
}

/// Registers a credential for the whole process. See
/// [`SecretSet::insert_credential`].
pub fn register_credential(value: &str) {
    registry()
        .write()
        .expect("secret registry")
        .insert_credential(value);
}

/// Registers the value of every environment variable of this process whose
/// name marks it as a secret. Returns how many values are registered after.
pub fn register_process_env() -> usize {
    let mut set = registry().write().expect("secret registry");
    for (name, value) in std::env::vars() {
        if is_secret_env_name(&name) {
            set.insert_credential(&value);
        }
    }
    set.len()
}

/// How many values are registered for the process.
pub fn registered() -> usize {
    registry().read().expect("secret registry").len()
}

/// `text` with every registered value masked.
pub fn redact(text: &str) -> Cow<'_, str> {
    registry().read().expect("secret registry").redact(text)
}

/// [`redact`] for an owned string, without copying when nothing matched.
pub fn redact_owned(text: String) -> String {
    match redact(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(masked) => masked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values_are_masked_wherever_they_appear() {
        let mut set = SecretSet::default();
        assert!(set.insert("tok-AAAA-1111-BBBB"));
        assert!(!set.insert("tok-AAAA-1111-BBBB"), "already known");
        let out = set.redact("TOKEN=tok-AAAA-1111-BBBB\nagain tok-AAAA-1111-BBBB.");
        assert_eq!(
            out,
            format!("TOKEN={MASK}\nagain {MASK}."),
            "every occurrence is masked"
        );
        assert!(matches!(set.redact("nothing here"), Cow::Borrowed(_)));
    }

    #[test]
    fn short_values_are_never_registered() {
        let mut set = SecretSet::default();
        assert!(!set.insert("abc"));
        assert!(!set.insert("   "));
        assert!(set.is_empty());
        assert_eq!(set.redact("abc"), "abc");
    }

    #[test]
    fn a_value_containing_another_is_masked_whole() {
        let mut set = SecretSet::default();
        set.insert("abcdefgh");
        set.insert("abcdefgh-and-more");
        assert_eq!(set.redact("x abcdefgh-and-more y"), format!("x {MASK} y"));
    }

    #[test]
    fn an_auth_scheme_also_registers_the_bare_token() {
        let mut set = SecretSet::default();
        set.insert_credential("Bearer zzzz-9999-yyyy");
        assert_eq!(set.len(), 2);
        assert_eq!(set.redact("got zzzz-9999-yyyy"), format!("got {MASK}"));
    }

    #[test]
    fn secret_env_names_are_matched_by_part() {
        for name in [
            "AGENTOS_API_KEY",
            "MEMORYOS_API_KEY",
            "AGENTOS_WORKER_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "DB_PASSWORD",
            "client_secret",
        ] {
            assert!(is_secret_env_name(name), "{name}");
        }
        for name in ["PATH", "HOME", "KEYBOARD_LAYOUT", "TOKENIZERS_PARALLELISM"] {
            assert!(!is_secret_env_name(name), "{name}");
        }
    }

    #[test]
    fn the_process_registry_masks_registered_values() {
        // Unique to this test: the registry is shared by the test process.
        let value = "core-secrets-test-7f3a9c1e";
        register(value);
        assert_eq!(redact(&format!("a {value} b")), format!("a {MASK} b"));
        assert_eq!(redact_owned("clean".to_owned()), "clean");
        assert!(registered() >= 1);
    }
}
