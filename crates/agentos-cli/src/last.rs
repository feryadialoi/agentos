//! Which conversation was the last one in a folder, for `--continue`.
//!
//! A session store does not know folders, and one database can hold the
//! conversations of every project and of the bots. So each folder has a small
//! file in `~/.agentos/chat/last` that names its last conversation.

use std::path::{Path, PathBuf};

use agentos::SessionId;
use agentos::session::{SessionError, SessionStore};
use serde::{Deserialize, Serialize};

use crate::acp::records::{name_of_folder, write_private};

/// Said when a folder has no conversation to go on with.
pub const NONE_HERE: &str = "there is no earlier conversation to continue in this folder";

#[derive(Serialize, Deserialize)]
struct Last {
    /// For people who look into the file; its name is a hash of this.
    folder: PathBuf,
    session: SessionId,
}

fn file(home: Option<&Path>, folder: &Path) -> Option<PathBuf> {
    let folder = folder.canonicalize().ok()?;
    let name = format!("{}.json", name_of_folder(&folder));
    Some(home?.join(".agentos/chat/last").join(name))
}

fn home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
    home.map(PathBuf::from)
}

/// Keeps `session` as the last conversation of `folder`.
pub fn remember(folder: &Path, session: SessionId) {
    remember_in(home().as_deref(), folder, session);
}

fn remember_in(home: Option<&Path>, folder: &Path, session: SessionId) {
    let Some(file) = file(home, folder) else {
        return;
    };
    let folder = folder.canonicalize().unwrap_or_else(|_| folder.to_owned());
    let saved = serde_json::to_vec(&Last { folder, session })
        .map_err(std::io::Error::from)
        .and_then(|bytes| write_private(&file, &bytes));
    if let Err(error) = saved {
        tracing::warn!(path = %file.display(), %error, "the last conversation is not remembered");
    }
}

/// The last conversation of `folder`. `None` when there was none, or when
/// `store` does not have it any more.
pub async fn of(
    folder: &Path,
    store: &dyn SessionStore,
) -> Result<Option<SessionId>, SessionError> {
    of_in(home().as_deref(), folder, store).await
}

async fn of_in(
    home: Option<&Path>,
    folder: &Path,
    store: &dyn SessionStore,
) -> Result<Option<SessionId>, SessionError> {
    let read = file(home, folder).and_then(|file| std::fs::read(file).ok());
    let Some(last) = read.and_then(|bytes| serde_json::from_slice::<Last>(&bytes).ok()) else {
        return Ok(None);
    };
    match store.get_session(last.session).await {
        Ok(session) => Ok(Some(session.id)),
        Err(SessionError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use agentos::session::memory::MemoryStore;

    use super::*;

    // spec: agentos-code.R-027
    #[tokio::test]
    async fn each_folder_has_its_own_last_conversation() {
        let home = tempfile::tempdir().unwrap();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = MemoryStore::new();
        let of = |folder: &Path| {
            let folder = folder.to_owned();
            let (home, store) = (home.path(), &store);
            async move { of_in(Some(home), &folder, store).await.unwrap() }
        };
        assert_eq!(of(a.path()).await, None);

        let first = store.create_session("first").await.unwrap();
        let second = store.create_session("second").await.unwrap();
        remember_in(Some(home.path()), a.path(), first);
        // A newer one of another project, or of a bot, is not taken.
        assert_eq!(of(a.path()).await, Some(first));
        assert_eq!(of(b.path()).await, None);

        remember_in(Some(home.path()), a.path(), second);
        assert_eq!(of(a.path()).await, Some(second));
        // The same folder by another way.
        assert_eq!(of(&a.path().join(".")).await, Some(second));

        // One that this store does not have.
        remember_in(Some(home.path()), a.path(), SessionId::new());
        assert_eq!(of(a.path()).await, None);
    }
}
