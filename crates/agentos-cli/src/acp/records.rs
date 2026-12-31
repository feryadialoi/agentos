//! What is kept about a session beside its conversation, one small file each
//! in `~/.agentos/acp/sessions`. The conversations stay in the session store
//! of their folder; this is what makes them findable without the folder.

use std::path::{Path, PathBuf};

use agentos::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::host::SystemPrompt;
use super::rpc::RpcError;

const PAGE: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub cwd: PathBuf,
    /// The conversation in the session store.
    pub conversation: SessionId,
    pub title: String,
    /// The person chose the title.
    #[serde(default)]
    pub title_is_theirs: bool,
    pub mode: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub system: Option<SystemPrompt>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Records(Option<PathBuf>);

impl Records {
    pub fn open() -> Self {
        let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
        Self(home.map(|home| PathBuf::from(home).join(".agentos/acp/sessions")))
    }

    /// The file of `id`; `None` for an id that this never gave out.
    fn file(&self, id: &str) -> Option<PathBuf> {
        let id = uuid::Uuid::parse_str(id).ok()?;
        Some(self.0.as_ref()?.join(format!("{id}.json")))
    }

    pub fn read(&self, id: &str) -> Option<Record> {
        read_file(&self.file(id)?)
    }

    pub fn write(&self, record: &Record) -> std::io::Result<()> {
        let Some(file) = self.file(&record.id) else {
            return Err(std::io::Error::other("there is no home folder"));
        };
        write_private(&file, &serde_json::to_vec(record)?)
    }

    /// Where the messages of other agents to the session wait.
    pub fn mail(&self, id: &str) -> Option<PathBuf> {
        Some(self.file(id)?.with_extension("mail"))
    }

    /// Where the approved plan of a folder is kept.
    pub fn plan(&self, folder: &Path) -> Option<PathBuf> {
        let plans = self.0.as_ref()?.with_file_name("plans");
        Some(plans.join(format!("{}.json", name_of_folder(folder))))
    }

    pub fn remove(&self, id: &str) {
        for file in [self.file(id), self.mail(id)].into_iter().flatten() {
            let _ = std::fs::remove_file(file);
        }
    }

    /// The answer to `session/list`, newest first.
    pub fn list(&self, cwd: Option<&str>, cursor: Option<&str>) -> Result<Value, RpcError> {
        let cursor = cursor
            .map(|cursor| {
                let (at, id) = cursor.split_once('.')?;
                Some((at.parse::<u64>().ok()?, id.to_owned()))
            })
            .map(|cursor| cursor.ok_or_else(|| RpcError::invalid("unknown cursor")))
            .transpose()?;
        let files = self.0.as_ref().and_then(|dir| std::fs::read_dir(dir).ok());
        let mut records: Vec<Record> = files
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|kind| kind == "json"))
            .filter_map(|path| read_file(&path))
            .filter(|record| cwd.is_none_or(|cwd| same_folder(Path::new(cwd), &record.cwd)))
            .collect();
        records.sort_by(|a, b| (b.updated_at_ms, &b.id).cmp(&(a.updated_at_ms, &a.id)));
        let mut after = records
            .into_iter()
            .skip_while(|record| match &cursor {
                Some((at, id)) => (record.updated_at_ms, &record.id) >= (*at, id),
                None => false,
            })
            .peekable();
        let page: Vec<Record> = after.by_ref().take(PAGE).collect();
        let mut out = json!({ "sessions": page.iter().map(shown).collect::<Vec<_>>() });
        if let (Some(last), Some(_)) = (page.last(), after.peek()) {
            out["nextCursor"] = json!(format!("{}.{}", last.updated_at_ms, last.id));
        }
        Ok(out)
    }
}

/// A file name for what is kept about `folder`.
pub fn name_of_folder(folder: &Path) -> String {
    use sha2::Digest as _;
    let name = sha2::Sha256::digest(folder.as_os_str().as_encoded_bytes());
    name[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes the whole file or nothing, for its owner only.
pub fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let new = file.with_extension(format!("{}.new", uuid::Uuid::new_v4().simple()));
    std::fs::write(&new, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&new, file)
}

fn read_file(path: &Path) -> Option<Record> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes)
        .map_err(|error| tracing::warn!(path = %path.display(), %error, "unreadable session"))
        .ok()
}

fn shown(record: &Record) -> Value {
    json!({
        "sessionId": record.id,
        "cwd": record.cwd,
        "title": record.title,
        "updatedAt": rfc3339(record.updated_at_ms),
    })
}

pub fn same_folder(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

pub fn rfc3339(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    // Howard Hinnant's `civil_from_days`, for days since 1970.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3600,
        time / 60 % 60,
        time % 60,
        ms % 1000
    )
}

/// The other way round, to the second; only for times in UTC.
pub fn ms_of(time: &str) -> Option<u64> {
    let time = time.strip_suffix('Z')?;
    let part = |from: usize, to: usize| time.get(from..to)?.parse::<u64>().ok();
    let (year, month, day) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    let seconds = part(11, 13)? * 3600 + part(14, 16)? * 60 + part(17, 19)?;
    if year < 1970 || !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    // Howard Hinnant's `days_from_civil`: a year starts in March.
    let year = year - u64::from(month <= 2);
    let month = (month + 9) % 12;
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + day_of_year;
    Some((days.checked_sub(719_468)? * 86_400 + seconds) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_written_in_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_709_210_096_789), "2024-02-29T12:34:56.789Z");
        assert_eq!(rfc3339(1_798_761_599_000), "2026-12-31T23:59:59.000Z");
        for ms in [0, 1_709_210_096_000, 1_798_761_599_000, 951_782_400_000] {
            assert_eq!(ms_of(&rfc3339(ms)), Some(ms));
        }
        assert_eq!(ms_of("1970-01-01T00:00:01Z"), Some(1000));
        for bad in ["", "Z", "yesterday", "2026-13-01T00:00:00Z", "2026-12-29"] {
            assert_eq!(ms_of(bad), None, "{bad}");
        }
    }

    // spec: acp-server.R-006
    #[test]
    fn a_long_list_comes_in_pages() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records(Some(dir.path().to_path_buf()));
        for number in 0..120 {
            records
                .write(&Record {
                    id: uuid::Uuid::new_v4().to_string(),
                    cwd: if number % 2 == 0 { "/a" } else { "/b" }.into(),
                    conversation: SessionId::new(),
                    title: format!("{number}"),
                    title_is_theirs: false,
                    mode: "default".into(),
                    model: None,
                    effort: None,
                    system: None,
                    // Pairs of the same time.
                    updated_at_ms: number / 2,
                })
                .unwrap();
        }
        let all = |cwd: Option<&str>| {
            let (mut seen, mut cursor) = (Vec::new(), None::<String>);
            loop {
                let page = records.list(cwd, cursor.as_deref()).unwrap();
                let sessions = page["sessions"].as_array().unwrap();
                assert!(sessions.len() <= PAGE);
                seen.extend(
                    sessions
                        .iter()
                        .map(|s| s["title"].as_str().unwrap().to_owned()),
                );
                match page["nextCursor"].as_str() {
                    Some(next) => cursor = Some(next.to_owned()),
                    None => return seen,
                }
            }
        };
        let seen = all(None);
        assert_eq!(seen.len(), 120);
        assert_eq!(
            seen.iter().collect::<std::collections::HashSet<_>>().len(),
            120
        );
        assert!(["118", "119"].contains(&seen[0].as_str()));
        assert_eq!(all(Some("/a")).len(), 60);
        assert!(records.list(None, Some("nonsense")).is_err());
        assert!(records.read("../../etc/passwd").is_none());
    }
}
