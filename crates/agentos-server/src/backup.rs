//! SQLite snapshots: a consistent copy of every database file the server
//! owns, written on a schedule into one directory per snapshot set.
//!
//! ```text
//! <backup_dir>/20261115T060000Z/manifest.json
//! <backup_dir>/20261115T060000Z/sessions.sqlite3
//! <backup_dir>/20261115T060000Z/reminders.sqlite3
//! ```
//!
//! Each file is written with `VACUUM INTO` over a connection of its own,
//! which reads one consistent view of the database while the server keeps
//! writing (the files are never copied raw). The snapshot is a reader, so
//! it does not take `agentos_session::sqlite::global_write_lock()`: that
//! lock orders writers inside the process, and holding it for a whole
//! `VACUUM` would stall every write for no gain in consistency.
//!
//! A set is built in a `.tmp-` directory and renamed into place once its
//! manifest is written, so a directory with a timestamp name is always a
//! finished set. A database that could not be snapshotted, or whose
//! snapshot fails `PRAGMA integrity_check`, leaves no file in the set and
//! marks the set failed in the manifest; a failed set never counts as a
//! good one. A configured database whose file does not exist is recorded
//! as absent and does not fail the set: there is no data to lose.
//!
//! The sets live on the same volume as the databases. They cover
//! corruption, a bad migration or an accidental delete, not the loss of
//! the disk (see `docs/guides/vps-deployment.md`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};
use tokio_util::sync::CancellationToken;

/// The file in every set that lists its databases and whether each is good.
pub const MANIFEST: &str = "manifest.json";
/// Prefix of the directory a set is built in before it is renamed.
const TEMP_PREFIX: &str = ".tmp-";
/// Set directory names: UTC, sortable as text.
const NAME_FORMAT: &str = "%Y%m%dT%H%M%SZ";
/// A temp directory older than this belongs to a run that died. Younger
/// ones may belong to `agentos backup run` in another process.
pub const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);
/// How long the snapshot connection waits on a locked database.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// Intervals without a good set after which backups count as overdue.
pub const OVERDUE_INTERVALS: u64 = 2;

pub const DEFAULT_DIRECTORY: &str = ".agentos/backups";
pub const DEFAULT_INTERVAL_HOURS: u64 = 6;
pub const DEFAULT_KEEP: u32 = 14;

/// One database to snapshot: `name` becomes `<name>.sqlite3` in the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSource {
    pub name: String,
    pub path: PathBuf,
}

/// The resolved `backup` block plus the databases it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSettings {
    pub enabled: bool,
    pub directory: PathBuf,
    pub interval: Duration,
    pub keep: usize,
    pub sources: Vec<BackupSource>,
}

impl BackupSettings {
    /// Applies the `backup` config block over the defaults. A relative
    /// `directory` is resolved against `workspace`. Values that cannot
    /// work (`interval_hours` or `keep` of 0, a duplicate source name) are
    /// errors, so a typo never turns backups off silently.
    pub fn from_config_section(
        section: Option<&agentos::config::BackupSection>,
        workspace: &Path,
        sources: Vec<BackupSource>,
    ) -> Result<Self, String> {
        let directory = section
            .and_then(|section| section.directory.as_deref())
            .unwrap_or(DEFAULT_DIRECTORY);
        let directory = if Path::new(directory).is_absolute() {
            PathBuf::from(directory)
        } else {
            workspace.join(directory)
        };
        let interval_hours = section
            .and_then(|section| section.interval_hours)
            .unwrap_or(DEFAULT_INTERVAL_HOURS);
        let settings = Self {
            enabled: section.and_then(|section| section.enabled).unwrap_or(true),
            directory,
            interval: Duration::from_secs(interval_hours.saturating_mul(3600)),
            keep: section
                .and_then(|section| section.keep)
                .unwrap_or(DEFAULT_KEEP) as usize,
            sources,
        };
        settings.validate()?;
        Ok(settings)
    }

    /// Rejects settings that could never produce a usable set.
    pub fn validate(&self) -> Result<(), String> {
        if self.interval.is_zero() {
            return Err("backup.interval_hours must be at least 1".into());
        }
        if self.keep == 0 {
            return Err("backup.keep must be at least 1".into());
        }
        for (index, source) in self.sources.iter().enumerate() {
            let plain = !source.name.is_empty()
                && source
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !plain {
                return Err(format!(
                    "backup source name {:?} is not usable",
                    source.name
                ));
            }
            if self.sources[..index].iter().any(|s| s.name == source.name) {
                return Err(format!(
                    "backup source name {:?} is used twice",
                    source.name
                ));
            }
        }
        Ok(())
    }
}

/// One database of a set, as recorded in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileReport {
    /// `<name>.sqlite3` is the file in the set.
    pub name: String,
    /// The database the snapshot was taken from (where a restore puts it).
    pub source: String,
    pub bytes: u64,
    /// The snapshot is in the set and passed its check.
    pub ok: bool,
    /// The database file did not exist, so there was nothing to save and
    /// the set holds no file for it. Neither `ok` nor a failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FileReport {
    /// The database exists but could not be saved or failed its check.
    pub fn failed(&self) -> bool {
        !self.ok && !self.absent
    }
}

/// `manifest.json` of a set.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub created_at_ms: u64,
    /// True when every database that exists was snapshotted and passed its
    /// check. A database whose file is absent does not make a set fail.
    pub ok: bool,
    pub files: Vec<FileReport>,
}

/// A finished set found in the backup directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetInfo {
    /// The directory name, a UTC timestamp.
    pub name: String,
    pub path: PathBuf,
    /// The time in the name.
    pub created_at_ms: u64,
    /// `None` when the manifest is missing or unreadable.
    pub manifest: Option<Manifest>,
}

impl SetInfo {
    /// Whether the set can be restored from: it has a manifest and every
    /// database in it is good.
    pub fn good(&self) -> bool {
        self.manifest.as_ref().is_some_and(|manifest| manifest.ok)
    }

    /// Why the set is not good, naming each failed database.
    pub fn failure(&self) -> Option<String> {
        let Some(manifest) = &self.manifest else {
            return Some(format!("{MANIFEST} is missing or unreadable"));
        };
        if manifest.ok {
            return None;
        }
        let failed: Vec<String> = manifest
            .files
            .iter()
            .filter(|file| file.failed())
            .map(|file| {
                format!(
                    "{}: {}",
                    file.name,
                    file.error.as_deref().unwrap_or("failed")
                )
            })
            .collect();
        Some(if failed.is_empty() {
            "the set holds no database".into()
        } else {
            failed.join("; ")
        })
    }
}

/// The set directory name for a time.
pub fn set_name(at_ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(at_ms as i64)
        .unwrap_or_default()
        .format(NAME_FORMAT)
        .to_string()
}

/// The time in a set directory name; `None` for any other name.
pub fn parse_set_name(name: &str) -> Option<u64> {
    let parsed = chrono::NaiveDateTime::parse_from_str(name, NAME_FORMAT).ok()?;
    u64::try_from(parsed.and_utc().timestamp_millis()).ok()
}

/// The file a source is written to inside a set.
pub fn snapshot_file_name(source_name: &str) -> String {
    format!("{source_name}.sqlite3")
}

/// Every finished set in `directory`, newest first. A missing directory
/// is no sets. Temp directories and anything not named like a set are
/// left out.
pub async fn list_sets(directory: &Path) -> Result<Vec<SetInfo>, String> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("reading {}: {error}", directory.display())),
    };
    let mut sets = Vec::new();
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => return Err(format!("reading {}: {error}", directory.display())),
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(created_at_ms) = parse_set_name(&name) else {
            continue;
        };
        let path = entry.path();
        if !tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            continue;
        }
        let manifest = read_manifest(&path).await;
        sets.push(SetInfo {
            name,
            path,
            created_at_ms,
            manifest,
        });
    }
    sets.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(sets)
}

async fn read_manifest(set: &Path) -> Option<Manifest> {
    let bytes = tokio::fs::read(set.join(MANIFEST)).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Removes temp directories a dead run left behind: those not touched for
/// `min_age`. Returns how many were removed.
pub async fn clean_stale_temp(directory: &Path, min_age: Duration) -> usize {
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
        return 0;
    };
    let mut removed = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(TEMP_PREFIX) {
            continue;
        }
        let age = entry
            .metadata()
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .unwrap_or_default();
        if age < min_age {
            continue;
        }
        let path = entry.path();
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {
                removed += 1;
                tracing::info!(path = %path.display(), "removed a stale backup temp directory");
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "stale backup temp directory not removed");
            }
        }
    }
    removed
}

/// Runs `PRAGMA integrity_check` on a snapshot. The file is opened
/// read-only and immutable, so checking never changes it or leaves
/// `-wal`/`-shm` files next to it.
pub async fn check_integrity(path: &Path) -> Result<(), String> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .immutable(true);
    let mut connection = options
        .connect()
        .await
        .map_err(|error| format!("opening the snapshot: {error}"))?;
    let rows = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(&mut connection)
        .await;
    let _ = connection.close().await;
    let rows = rows.map_err(|error| format!("integrity check: {error}"))?;
    if rows.len() == 1 && rows[0] == "ok" {
        return Ok(());
    }
    let detail: Vec<&str> = rows.iter().take(3).map(String::as_str).collect();
    Err(format!("integrity check failed: {}", detail.join("; ")))
}

/// Writes one consistent snapshot of `source` to `dest` and checks it.
/// Returns the snapshot size.
async fn snapshot_file(source: &Path, dest: &Path) -> Result<u64, String> {
    let dest_text = dest
        .to_str()
        .ok_or_else(|| "the snapshot path is not UTF-8".to_owned())?;
    let options = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false)
        .busy_timeout(BUSY_TIMEOUT);
    let mut connection = options
        .connect()
        .await
        .map_err(|error| format!("opening the database: {error}"))?;
    let written = sqlx::query("VACUUM INTO ?1")
        .bind(dest_text)
        .execute(&mut connection)
        .await;
    let _ = connection.close().await;
    written.map_err(|error| format!("VACUUM INTO: {error}"))?;
    check_integrity(dest).await?;
    let file = tokio::fs::File::open(dest)
        .await
        .map_err(|error| format!("opening the snapshot: {error}"))?;
    file.sync_all()
        .await
        .map_err(|error| format!("syncing the snapshot: {error}"))?;
    let meta = file
        .metadata()
        .await
        .map_err(|error| format!("reading the snapshot size: {error}"))?;
    Ok(meta.len())
}

/// Writes one snapshot set named after `now_ms`. `Err` means no set was
/// written at all; a set with a failed database is returned as a set that
/// is not [`SetInfo::good`], with a WARN line per failed database. A
/// configured database whose file does not exist holds no data to lose:
/// it is recorded as absent, logged once at INFO, and does not fail the set.
pub async fn write_set(settings: &BackupSettings, now_ms: u64) -> Result<SetInfo, String> {
    let directory = &settings.directory;
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|error| format!("creating {}: {error}", directory.display()))?;
    let name = set_name(now_ms);
    let path = directory.join(&name);
    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Err(format!("snapshot set {name} already exists"));
    }
    let temp = directory.join(format!("{TEMP_PREFIX}{name}-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&temp).await;
    tokio::fs::create_dir(&temp)
        .await
        .map_err(|error| format!("creating {}: {error}", temp.display()))?;

    let mut files = Vec::with_capacity(settings.sources.len());
    let mut absent = Vec::new();
    for source in &settings.sources {
        // Only a file that is known not to be there is absent. One that
        // cannot be looked at (permissions, I/O) goes on and fails below.
        if matches!(tokio::fs::try_exists(&source.path).await, Ok(false)) {
            absent.push(source.name.as_str());
            files.push(FileReport {
                name: source.name.clone(),
                source: source.path.display().to_string(),
                bytes: 0,
                ok: false,
                absent: true,
                error: None,
            });
            continue;
        }
        let dest = temp.join(snapshot_file_name(&source.name));
        let report = match snapshot_file(&source.path, &dest).await {
            Ok(bytes) => FileReport {
                name: source.name.clone(),
                source: source.path.display().to_string(),
                bytes,
                ok: true,
                absent: false,
                error: None,
            },
            Err(error) => {
                // Nothing half-written or unchecked stays in a set.
                let _ = tokio::fs::remove_file(&dest).await;
                tracing::warn!(
                    file = %source.path.display(),
                    set = %name,
                    %error,
                    "database backup failed"
                );
                FileReport {
                    name: source.name.clone(),
                    source: source.path.display().to_string(),
                    bytes: 0,
                    ok: false,
                    absent: false,
                    error: Some(error),
                }
            }
        };
        files.push(report);
    }
    if !absent.is_empty() {
        tracing::info!(
            set = %name,
            databases = %absent.join(", "),
            "backup skipped databases that do not exist"
        );
    }
    let manifest = Manifest {
        created_at_ms: now_ms,
        ok: !files.is_empty() && files.iter().all(|file| !file.failed()),
        files,
    };
    if let Err(error) = finish_set(&temp, &path, &manifest).await {
        let _ = tokio::fs::remove_dir_all(&temp).await;
        return Err(error);
    }
    Ok(SetInfo {
        created_at_ms: parse_set_name(&name).unwrap_or(now_ms),
        name,
        path,
        manifest: Some(manifest),
    })
}

/// Writes the manifest into the temp directory and renames it into place.
async fn finish_set(temp: &Path, path: &Path, manifest: &Manifest) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let text = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    let manifest_path = temp.join(MANIFEST);
    let mut file = tokio::fs::File::create(&manifest_path)
        .await
        .map_err(|error| format!("creating {}: {error}", manifest_path.display()))?;
    file.write_all(&text)
        .await
        .map_err(|error| format!("writing {}: {error}", manifest_path.display()))?;
    file.sync_all()
        .await
        .map_err(|error| format!("syncing {}: {error}", manifest_path.display()))?;
    drop(file);
    tokio::fs::rename(temp, path)
        .await
        .map_err(|error| format!("renaming the set to {}: {error}", path.display()))
}

/// Deletes all but the newest `keep` sets and returns the names removed.
/// When none of the kept sets is good, the newest good older set is kept
/// too: the only good set is never deleted.
pub async fn apply_retention(directory: &Path, keep: usize) -> Result<Vec<String>, String> {
    let sets = list_sets(directory).await?;
    let spared = if sets.iter().take(keep).any(SetInfo::good) {
        None
    } else {
        sets.iter().skip(keep).find(|set| set.good())
    };
    let mut removed = Vec::new();
    for set in sets.iter().skip(keep) {
        if spared.is_some_and(|spared| spared.name == set.name) {
            continue;
        }
        match tokio::fs::remove_dir_all(&set.path).await {
            Ok(()) => removed.push(set.name.clone()),
            Err(error) => {
                tracing::warn!(set = %set.name, %error, "old snapshot set not removed");
            }
        }
    }
    Ok(removed)
}

/// What one backup run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub set: SetInfo,
    /// Older sets retention deleted.
    pub removed: Vec<String>,
}

/// One full run: clear temp directories of dead runs, write a set, apply
/// retention. Used by the scheduler and by `agentos backup run`.
pub async fn run_once(settings: &BackupSettings, now_ms: u64) -> Result<RunOutcome, String> {
    settings.validate()?;
    clean_stale_temp(&settings.directory, STALE_TEMP_AGE).await;
    let set = write_set(settings, now_ms).await?;
    let removed = match apply_retention(&settings.directory, settings.keep).await {
        Ok(removed) => removed,
        Err(error) => {
            tracing::warn!(%error, "backup retention failed");
            Vec::new()
        }
    };
    Ok(RunOutcome { set, removed })
}

/// Checks a set on disk: every database its manifest lists as saved must
/// be there and pass `PRAGMA integrity_check`. One recorded as absent is
/// reported as absent, not as a failure. `Err` means the set has no
/// readable manifest.
pub async fn verify_set(set: &Path) -> Result<Vec<FileReport>, String> {
    let manifest = read_manifest(set)
        .await
        .ok_or_else(|| format!("{} has no readable {MANIFEST}", set.display()))?;
    let mut reports = Vec::with_capacity(manifest.files.len());
    for mut file in manifest.files {
        if file.ok {
            let path = set.join(snapshot_file_name(&file.name));
            let checked = match tokio::fs::metadata(&path).await {
                Ok(meta) => {
                    file.bytes = meta.len();
                    check_integrity(&path).await
                }
                Err(error) => Err(format!("the snapshot file is missing: {error}")),
            };
            if let Err(error) = checked {
                file.ok = false;
                file.error = Some(error);
            }
        }
        reports.push(file);
    }
    Ok(reports)
}

/// How long the scheduler waits before its first run: nothing when there
/// is no set or the newest one is at least `interval` old, else the rest
/// of that interval. A restart loop therefore writes no set per restart.
pub fn startup_delay(newest_set_ms: Option<u64>, interval: Duration, now_ms: u64) -> Duration {
    let Some(newest) = newest_set_ms else {
        return Duration::ZERO;
    };
    let age = Duration::from_millis(now_ms.saturating_sub(newest));
    interval.saturating_sub(age)
}

/// Backup state for the health endpoint and the owner alert.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupHealth {
    pub enabled: bool,
    pub directory: String,
    pub interval_ms: u64,
    pub keep: usize,
    /// Finished sets on disk, good or not.
    pub sets: usize,
    pub good_sets: usize,
    /// When this process last started a run.
    pub last_attempt_ms: Option<u64>,
    /// The newest good set, written by this process or by
    /// `agentos backup run`.
    pub last_success_ms: Option<u64>,
    /// Why this process's last run failed; `None` after a good one.
    pub last_error: Option<String>,
    /// No good set for [`OVERDUE_INTERVALS`] intervals.
    pub overdue: bool,
    /// The time overdue is counted from: the last success, or the process
    /// start when there has been none.
    #[serde(skip)]
    pub since_ms: u64,
}

#[derive(Debug, Default)]
struct RunState {
    last_attempt_ms: Option<u64>,
    last_success_ms: Option<u64>,
    last_error: Option<String>,
}

/// Runs backups for one server process and remembers how they went.
#[derive(Debug)]
pub struct BackupMonitor {
    pub settings: BackupSettings,
    started_ms: u64,
    state: std::sync::Mutex<RunState>,
}

impl BackupMonitor {
    pub fn new(settings: BackupSettings, started_ms: u64) -> Self {
        Self {
            settings,
            started_ms,
            state: std::sync::Mutex::new(RunState::default()),
        }
    }

    /// Runs one backup and records the result. `Err` carries the reason
    /// the run did not produce a good set.
    pub async fn run(&self, now_ms: u64) -> Result<RunOutcome, String> {
        self.state.lock().expect("backup state").last_attempt_ms = Some(now_ms);
        let outcome = run_once(&self.settings, now_ms).await;
        let failure = match &outcome {
            Ok(outcome) => outcome.set.failure(),
            Err(error) => {
                tracing::warn!(
                    directory = %self.settings.directory.display(),
                    %error,
                    "database backup failed"
                );
                Some(error.clone())
            }
        };
        let mut state = self.state.lock().expect("backup state");
        match failure {
            None => {
                state.last_success_ms = Some(now_ms);
                state.last_error = None;
                drop(state);
                if let Ok(outcome) = &outcome {
                    tracing::info!(
                        set = %outcome.set.name,
                        removed = outcome.removed.len(),
                        "database backup written"
                    );
                }
                outcome
            }
            Some(error) => {
                state.last_error = Some(error.clone());
                Err(error)
            }
        }
    }

    /// The state now, counting sets from disk so one written by
    /// `agentos backup run` shows up too.
    pub async fn health(&self, now_ms: u64) -> BackupHealth {
        let (sets, listing_error) = match list_sets(&self.settings.directory).await {
            Ok(sets) => (sets, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let newest_good = sets
            .iter()
            .find(|set| set.good())
            .map(|set| set.created_at_ms);
        let state = self.state.lock().expect("backup state");
        let last_success_ms = state.last_success_ms.max(newest_good);
        let since_ms = last_success_ms.unwrap_or(self.started_ms);
        let interval_ms = self.settings.interval.as_millis() as u64;
        BackupHealth {
            enabled: self.settings.enabled,
            directory: self.settings.directory.display().to_string(),
            interval_ms,
            keep: self.settings.keep,
            sets: sets.len(),
            good_sets: sets.iter().filter(|set| set.good()).count(),
            last_attempt_ms: state.last_attempt_ms,
            last_success_ms,
            last_error: state.last_error.clone().or(listing_error),
            overdue: now_ms.saturating_sub(since_ms)
                >= interval_ms.saturating_mul(OVERDUE_INTERVALS),
            since_ms,
        }
    }
}

/// Writes a set every `interval` until shutdown. The first run waits out
/// what is left of the interval since the newest set on disk.
pub async fn run_scheduler(monitor: std::sync::Arc<BackupMonitor>, shutdown: CancellationToken) {
    let settings = &monitor.settings;
    clean_stale_temp(&settings.directory, STALE_TEMP_AGE).await;
    let newest = match list_sets(&settings.directory).await {
        Ok(sets) => sets.first().map(|set| set.created_at_ms),
        Err(error) => {
            tracing::warn!(%error, "backup: listing existing sets failed");
            None
        }
    };
    let mut wait = startup_delay(newest, settings.interval, crate::persist::now_ms());
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        // Failures are logged and recorded by `run`; the next interval
        // tries again.
        let _ = monitor.run(crate::persist::now_ms()).await;
        wait = settings.interval;
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use sqlx::sqlite::{SqliteJournalMode, SqlitePool, SqlitePoolOptions};

    use super::*;

    const HOUR_MS: u64 = 60 * 60 * 1000;
    /// 2026-11-15T00:00:00Z.
    const T0: u64 = 1_794_700_800_000;

    async fn open_wal(path: &Path) -> SqlitePool {
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .unwrap()
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS entries (id INTEGER PRIMARY KEY, pair INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    /// Two rows in one transaction, so a consistent view holds an even
    /// number of rows.
    async fn insert_pair(pool: &SqlitePool, pair: i64) {
        let mut tx = pool.begin().await.unwrap();
        for _ in 0..2 {
            sqlx::query("INSERT INTO entries (pair) VALUES (?1)")
                .bind(pair)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }

    async fn row_count(path: &Path) -> i64 {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .immutable(true);
        let mut connection = options.connect().await.unwrap();
        let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM entries")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
        count
    }

    fn settings(directory: &Path, keep: usize, sources: &[(&str, &Path)]) -> BackupSettings {
        BackupSettings {
            enabled: true,
            directory: directory.to_path_buf(),
            interval: Duration::from_secs(6 * 3600),
            keep,
            sources: sources
                .iter()
                .map(|(name, path)| BackupSource {
                    name: (*name).to_owned(),
                    path: path.to_path_buf(),
                })
                .collect(),
        }
    }

    async fn set_names(directory: &Path) -> Vec<String> {
        list_sets(directory)
            .await
            .unwrap()
            .into_iter()
            .map(|set| set.name)
            .collect()
    }

    #[test]
    fn set_names_are_utc_timestamps_that_sort_by_time() {
        assert_eq!(set_name(T0), "20261115T000000Z");
        assert_eq!(parse_set_name("20261115T000000Z"), Some(T0));
        assert!(set_name(T0) < set_name(T0 + 1000));
        assert_eq!(parse_set_name(".tmp-20261115T000000Z-1"), None);
        assert_eq!(parse_set_name("notes"), None);
    }

    #[tokio::test]
    async fn a_set_holds_a_snapshot_that_opens_and_passes_the_integrity_check() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.sqlite3");
        let pool = open_wal(&db).await;
        for pair in 0..10 {
            insert_pair(&pool, pair).await;
        }
        let backups = dir.path().join("backups");
        let settings = settings(&backups, 14, &[("sessions", &db)]);

        let outcome = run_once(&settings, T0).await.unwrap();
        assert!(outcome.set.good(), "{:?}", outcome.set.failure());
        assert_eq!(outcome.set.path, backups.join("20261115T000000Z"));
        let snapshot = outcome.set.path.join("sessions.sqlite3");
        check_integrity(&snapshot).await.unwrap();
        // The rows were still in the WAL of the live database.
        assert_eq!(row_count(&snapshot).await, 20);
        let manifest = outcome.set.manifest.clone().unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert!(manifest.files[0].bytes > 0);
        assert_eq!(manifest.files[0].source, db.display().to_string());

        // The set reads back from disk the same, with no temp left over.
        assert_eq!(list_sets(&backups).await.unwrap(), vec![outcome.set]);
        let mut entries = tokio::fs::read_dir(&backups).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["20261115T000000Z".to_owned()]);
        pool.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_snapshot_is_consistent_while_a_writer_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("busy.sqlite3");
        let pool = open_wal(&db).await;
        insert_pair(&pool, 0).await;
        let stop = Arc::new(AtomicBool::new(false));
        let writer = tokio::spawn({
            let pool = pool.clone();
            let stop = stop.clone();
            async move {
                let mut pair = 1;
                while !stop.load(Ordering::Relaxed) {
                    insert_pair(&pool, pair).await;
                    pair += 1;
                }
                pair
            }
        });

        let backups = dir.path().join("backups");
        let settings = settings(&backups, 14, &[("busy", &db)]);
        let mut counts = Vec::new();
        for round in 0..5 {
            let outcome = run_once(&settings, T0 + round * 1000).await.unwrap();
            assert!(outcome.set.good(), "{:?}", outcome.set.failure());
            let snapshot = outcome.set.path.join("busy.sqlite3");
            check_integrity(&snapshot).await.unwrap();
            let count = row_count(&snapshot).await;
            assert_eq!(count % 2, 0, "half a transaction in the snapshot");
            counts.push(count);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.store(true, Ordering::Relaxed);
        let pairs = writer.await.unwrap();
        assert!(pairs > 1, "the writer never ran");
        assert!(counts.windows(2).all(|w| w[0] <= w[1]), "{counts:?}");
        assert!(counts[4] > counts[0], "no write landed between snapshots");
        pool.close().await;
    }

    #[tokio::test]
    async fn retention_keeps_exactly_the_newest_sets() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        let backups = dir.path().join("backups");
        let settings = settings(&backups, 3, &[("db", &db)]);
        for round in 0..5 {
            let outcome = run_once(&settings, T0 + round * HOUR_MS).await.unwrap();
            assert!(outcome.set.good());
        }
        assert_eq!(
            set_names(&backups).await,
            vec![
                "20261115T040000Z".to_owned(),
                "20261115T030000Z".to_owned(),
                "20261115T020000Z".to_owned(),
            ]
        );
        // Nothing but sets is ever removed.
        tokio::fs::create_dir(backups.join("notes")).await.unwrap();
        let outcome = run_once(&settings, T0 + 5 * HOUR_MS).await.unwrap();
        assert_eq!(outcome.removed, vec!["20261115T020000Z".to_owned()]);
        assert_eq!(set_names(&backups).await.len(), 3);
        assert!(backups.join("notes").is_dir());
        pool.close().await;
    }

    #[tokio::test]
    async fn retention_never_removes_the_only_good_set() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        let backups = dir.path().join("backups");
        let good = settings(&backups, 2, &[("db", &db)]);
        assert!(run_once(&good, T0).await.unwrap().set.good());
        assert!(run_once(&good, T0 + HOUR_MS).await.unwrap().set.good());

        // From here every run fails: one database is unreadable.
        let broken = dir.path().join("broken.sqlite3");
        tokio::fs::write(&broken, vec![0x5a_u8; 8192])
            .await
            .unwrap();
        let failing = settings(&backups, 2, &[("db", &db), ("broken", &broken)]);
        for round in 2..6 {
            let outcome = run_once(&failing, T0 + round * HOUR_MS).await.unwrap();
            assert!(!outcome.set.good());
        }
        let sets = list_sets(&backups).await.unwrap();
        let summary: Vec<(&str, bool)> = sets
            .iter()
            .map(|set| (set.name.as_str(), set.good()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("20261115T050000Z", false),
                ("20261115T040000Z", false),
                ("20261115T010000Z", true),
            ],
            "the newest good set outlives the failed ones"
        );

        // A good run makes the old good set ordinary again.
        assert!(run_once(&good, T0 + 6 * HOUR_MS).await.unwrap().set.good());
        assert_eq!(
            set_names(&backups).await,
            vec!["20261115T060000Z".to_owned(), "20261115T050000Z".to_owned()]
        );
        pool.close().await;
    }

    #[tokio::test]
    async fn a_corrupt_database_fails_the_set_and_it_does_not_count_as_good() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        insert_pair(&pool, 1).await;
        let corrupt = dir.path().join("corrupt.sqlite3");
        tokio::fs::write(&corrupt, vec![0x5a_u8; 8192])
            .await
            .unwrap();
        let backups = dir.path().join("backups");
        let monitor = BackupMonitor::new(
            settings(&backups, 14, &[("db", &db), ("corrupt", &corrupt)]),
            T0,
        );

        let error = monitor.run(T0).await.unwrap_err();
        assert!(error.starts_with("corrupt: "), "{error}");

        let sets = list_sets(&backups).await.unwrap();
        assert_eq!(sets.len(), 1);
        assert!(!sets[0].good());
        let manifest = sets[0].manifest.clone().unwrap();
        assert!(!manifest.ok);
        assert!(manifest.files[0].ok, "the healthy database is still saved");
        assert!(!manifest.files[1].ok && manifest.files[1].error.is_some());
        check_integrity(&sets[0].path.join("db.sqlite3"))
            .await
            .unwrap();
        assert!(
            !sets[0].path.join("corrupt.sqlite3").exists(),
            "no unchecked file stays in a set"
        );

        let health = monitor.health(T0 + 1000).await;
        assert_eq!((health.sets, health.good_sets), (1, 0));
        assert_eq!(health.last_attempt_ms, Some(T0));
        assert_eq!(health.last_success_ms, None);
        assert_eq!(health.last_error, Some(error));
        assert!(!health.overdue);
        assert!(monitor.health(T0 + 12 * HOUR_MS).await.overdue);
        pool.close().await;
    }

    #[tokio::test]
    async fn a_database_that_does_not_exist_is_recorded_as_absent_and_the_set_stays_good() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        insert_pair(&pool, 1).await;
        let never = dir.path().join("never-created.sqlite3");
        let backups = dir.path().join("backups");
        let monitor = BackupMonitor::new(
            settings(&backups, 14, &[("db", &db), ("coding", &never)]),
            T0,
        );

        let set = monitor.run(T0).await.unwrap().set;
        assert!(set.good());
        assert_eq!(set.failure(), None);
        let manifest = set.manifest.clone().unwrap();
        assert!(manifest.ok);
        let absent = &manifest.files[1];
        assert!(absent.absent && !absent.ok && !absent.failed());
        assert_eq!(absent.error, None, "absent is not an error");
        assert_eq!(absent.source, never.display().to_string());
        assert!(manifest.files[0].ok && !manifest.files[0].absent);
        assert!(!set.path.join("coding.sqlite3").exists());
        assert!(!never.exists(), "the snapshot never creates the database");

        // The manifest on disk says absent, apart from ok and from error.
        let text = tokio::fs::read_to_string(set.path.join(MANIFEST))
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["files"][1]["absent"], true);
        assert_eq!(json["files"][1]["ok"], false);
        assert!(json["files"][1].get("error").is_none());
        assert!(json["files"][0].get("absent").is_none());
        assert_eq!(list_sets(&backups).await.unwrap(), vec![set.clone()]);

        // It counts as a success and verifies without a failure.
        let health = monitor.health(T0 + 1000).await;
        assert_eq!((health.sets, health.good_sets), (1, 1));
        assert_eq!(health.last_success_ms, Some(T0));
        assert_eq!(health.last_error, None);
        let reports = verify_set(&set.path).await.unwrap();
        assert!(reports[0].ok);
        assert!(reports[1].absent && !reports[1].failed());

        // A file that is there but is not a database is still a failure.
        tokio::fs::write(&never, vec![0x5a_u8; 8192]).await.unwrap();
        let error = monitor.run(T0 + HOUR_MS).await.unwrap_err();
        assert!(error.starts_with("coding: "), "{error}");
        let failed = &list_sets(&backups).await.unwrap()[0];
        assert!(!failed.good());
        let report = &failed.manifest.as_ref().unwrap().files[1];
        assert!(report.failed() && !report.absent && report.error.is_some());
        pool.close().await;
    }

    #[tokio::test]
    async fn health_reports_the_last_success_and_clears_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let missing = dir.path().join("later.sqlite3");
        tokio::fs::write(&missing, vec![0x5a_u8; 8192])
            .await
            .unwrap();
        let backups = dir.path().join("backups");
        let monitor = BackupMonitor::new(settings(&backups, 14, &[("db", &missing)]), T0);
        assert!(monitor.run(T0).await.is_err());
        assert!(monitor.health(T0).await.last_error.is_some());

        // The database is replaced by a readable one; the next run is good.
        let pool = open_wal(&db).await;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        tokio::fs::copy(&db, &missing).await.unwrap();
        monitor.run(T0 + HOUR_MS).await.unwrap();
        let health = monitor.health(T0 + 2 * HOUR_MS).await;
        assert_eq!((health.sets, health.good_sets), (2, 1));
        assert_eq!(health.last_success_ms, Some(T0 + HOUR_MS));
        assert_eq!(health.last_error, None);
        assert_eq!(health.since_ms, T0 + HOUR_MS);
        assert!(!health.overdue);
        assert!(monitor.health(T0 + 13 * HOUR_MS).await.overdue);

        // A good set written by another process counts as a success.
        let other = BackupMonitor::new(settings(&backups, 14, &[("db", &missing)]), T0);
        assert_eq!(
            other.health(T0 + 2 * HOUR_MS).await.last_success_ms,
            Some(T0 + HOUR_MS)
        );
        pool.close().await;
    }

    #[tokio::test]
    async fn stale_temp_directories_are_removed_and_fresh_ones_are_left() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        let backups = dir.path().join("backups");
        let settings = settings(&backups, 14, &[("db", &db)]);
        let set = run_once(&settings, T0).await.unwrap().set;

        let temp = backups.join(".tmp-20261115T010000Z-4242");
        tokio::fs::create_dir(&temp).await.unwrap();
        tokio::fs::write(temp.join("db.sqlite3"), b"half written")
            .await
            .unwrap();
        // A half-built set is never listed as a set.
        assert_eq!(list_sets(&backups).await.unwrap(), vec![set.clone()]);

        // Young enough to belong to a run in another process.
        assert_eq!(clean_stale_temp(&backups, STALE_TEMP_AGE).await, 0);
        assert!(temp.exists());

        assert_eq!(clean_stale_temp(&backups, Duration::ZERO).await, 1);
        assert!(!temp.exists());
        assert_eq!(list_sets(&backups).await.unwrap(), vec![set]);
        pool.close().await;
    }

    #[test]
    fn the_first_run_waits_out_the_interval_since_the_newest_set() {
        let interval = Duration::from_secs(6 * 3600);
        assert_eq!(startup_delay(None, interval, T0), Duration::ZERO);
        assert_eq!(
            startup_delay(Some(T0), interval, T0 + HOUR_MS),
            Duration::from_secs(5 * 3600)
        );
        assert_eq!(
            startup_delay(Some(T0), interval, T0 + 6 * HOUR_MS),
            Duration::ZERO
        );
        assert_eq!(
            startup_delay(Some(T0), interval, T0 + 30 * HOUR_MS),
            Duration::ZERO
        );
        // A clock that went backwards waits one interval at most.
        assert_eq!(startup_delay(Some(T0 + HOUR_MS), interval, T0), interval);
    }

    async fn wait_for_sets(directory: &Path, count: usize) -> bool {
        for _ in 0..200 {
            if list_sets(directory).await.unwrap().len() >= count {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    #[tokio::test]
    async fn the_scheduler_skips_the_startup_run_when_a_fresh_set_exists() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        let backups = dir.path().join("backups");
        let settings = settings(&backups, 14, &[("db", &db)]);

        // No set yet: the first start writes one right away.
        let shutdown = CancellationToken::new();
        let monitor = Arc::new(BackupMonitor::new(
            settings.clone(),
            crate::persist::now_ms(),
        ));
        let task = tokio::spawn(run_scheduler(monitor.clone(), shutdown.clone()));
        assert!(wait_for_sets(&backups, 1).await, "no startup set");
        shutdown.cancel();
        task.await.unwrap();
        let first = set_names(&backups).await;
        assert_eq!(first.len(), 1);

        // Restarts inside the interval write nothing more.
        for _ in 0..3 {
            let shutdown = CancellationToken::new();
            let monitor = Arc::new(BackupMonitor::new(
                settings.clone(),
                crate::persist::now_ms(),
            ));
            let task = tokio::spawn(run_scheduler(monitor.clone(), shutdown.clone()));
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                monitor
                    .health(crate::persist::now_ms())
                    .await
                    .last_attempt_ms,
                None
            );
            shutdown.cancel();
            task.await.unwrap();
        }
        assert_eq!(set_names(&backups).await, first);
        pool.close().await;
    }

    #[tokio::test]
    async fn the_scheduler_runs_at_startup_when_the_newest_set_is_old() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite3");
        let pool = open_wal(&db).await;
        let backups = dir.path().join("backups");
        let settings = settings(&backups, 14, &[("db", &db)]);
        let now = crate::persist::now_ms();
        run_once(&settings, now - 7 * HOUR_MS).await.unwrap();

        let shutdown = CancellationToken::new();
        let monitor = Arc::new(BackupMonitor::new(settings, now));
        let task = tokio::spawn(run_scheduler(monitor, shutdown.clone()));
        assert!(wait_for_sets(&backups, 2).await, "no set after an old one");
        shutdown.cancel();
        task.await.unwrap();
        pool.close().await;
    }

    #[tokio::test]
    async fn verify_finds_a_snapshot_damaged_or_removed_after_it_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.sqlite3");
        let second = dir.path().join("second.sqlite3");
        let pools = [open_wal(&first).await, open_wal(&second).await];
        let backups = dir.path().join("backups");
        let settings = settings(&backups, 14, &[("first", &first), ("second", &second)]);
        let set = run_once(&settings, T0).await.unwrap().set;

        let reports = verify_set(&set.path).await.unwrap();
        assert!(reports.iter().all(|report| report.ok), "{reports:?}");

        tokio::fs::write(set.path.join("first.sqlite3"), vec![0x5a_u8; 8192])
            .await
            .unwrap();
        tokio::fs::remove_file(set.path.join("second.sqlite3"))
            .await
            .unwrap();
        let reports = verify_set(&set.path).await.unwrap();
        assert!(!reports[0].ok && !reports[1].ok, "{reports:?}");
        assert!(reports[1].error.as_deref().unwrap().contains("missing"));

        assert!(verify_set(&backups.join("20200101T000000Z")).await.is_err());
        for pool in pools {
            pool.close().await;
        }
    }

    #[test]
    fn settings_come_from_the_backup_block_with_defaults() {
        let workspace = Path::new("/workspace");
        let defaults = BackupSettings::from_config_section(None, workspace, Vec::new()).unwrap();
        assert!(defaults.enabled);
        assert_eq!(defaults.directory, workspace.join(".agentos/backups"));
        assert_eq!(defaults.interval, Duration::from_secs(6 * 3600));
        assert_eq!(defaults.keep, 14);

        let section = agentos::config::BackupSection {
            enabled: Some(false),
            directory: Some("/mnt/backups".into()),
            interval_hours: Some(1),
            keep: Some(2),
        };
        let custom =
            BackupSettings::from_config_section(Some(&section), workspace, Vec::new()).unwrap();
        assert!(!custom.enabled);
        assert_eq!(custom.directory, PathBuf::from("/mnt/backups"));
        assert_eq!(custom.interval, Duration::from_secs(3600));
        assert_eq!(custom.keep, 2);

        let relative = agentos::config::BackupSection {
            directory: Some("snapshots".into()),
            ..Default::default()
        };
        assert_eq!(
            BackupSettings::from_config_section(Some(&relative), workspace, Vec::new())
                .unwrap()
                .directory,
            workspace.join("snapshots")
        );

        for bad in [
            agentos::config::BackupSection {
                interval_hours: Some(0),
                ..Default::default()
            },
            agentos::config::BackupSection {
                keep: Some(0),
                ..Default::default()
            },
        ] {
            assert!(
                BackupSettings::from_config_section(Some(&bad), workspace, Vec::new()).is_err()
            );
        }
        let twice = vec![
            BackupSource {
                name: "db".into(),
                path: "/a".into(),
            },
            BackupSource {
                name: "db".into(),
                path: "/b".into(),
            },
        ];
        assert!(BackupSettings::from_config_section(None, workspace, twice).is_err());
    }
}
