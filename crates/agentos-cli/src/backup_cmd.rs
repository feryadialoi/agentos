//! `agentos backup`: write a SQLite snapshot set now, list the sets and
//! verify one. Everything works on the files directly, without the
//! server's API, so `run` is safe next to a running `agentos serve` and
//! `list`/`verify` work while it is stopped.
//!
//! The databases and the backup directory are resolved here for both this
//! command and `agentos serve`, so the two always agree.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;

use agentos_server::backup::{self, BackupSettings, BackupSource, SetInfo};

use crate::config_resolve::ResolvedConfig;

#[derive(Subcommand)]
pub enum CommandKind {
    /// Write one snapshot set now and apply retention. Prints the set
    /// path; exits non-zero when any database could not be saved.
    Run,
    /// List the snapshot sets, newest first.
    List,
    /// Run an integrity check on every database of a set. Exits non-zero
    /// when any fails.
    Verify {
        /// A set name (as printed by `list`), a path, or `latest`.
        set: String,
    },
}

/// The config root an explicit `--config` pins: a file means its parent
/// directory, a directory is used as-is. `None` = config discovery in the
/// current directory.
pub fn config_root(config_flag: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(path) = config_flag else {
        return Ok(None);
    };
    let canonical = path.canonicalize().context("resolving --config")?;
    if canonical.is_file() {
        Ok(Some(
            canonical
                .parent()
                .context("config file parent")?
                .to_path_buf(),
        ))
    } else {
        Ok(Some(canonical))
    }
}

/// Every SQLite file `agentos serve` opens for this configuration:
/// - `sessions`: sessions, executions, workflows and the provider registry;
/// - `reminders`;
/// - `coding`: only with `coding.workers` configured;
/// - `memory`: only with the `local` memory backend.
pub fn sources(resolved: &ResolvedConfig, config: Option<&agentos::Config>) -> Vec<BackupSource> {
    use agentos::config::MemoryBackend;
    let state_dir = resolved.workspace.join(".agentos");
    let mut sources = vec![
        BackupSource {
            name: "sessions".into(),
            path: resolved.session_db.clone(),
        },
        BackupSource {
            name: "reminders".into(),
            path: state_dir.join("reminders.sqlite3"),
        },
    ];
    let has_workers = config
        .and_then(|config| config.coding.as_ref())
        .is_some_and(|coding| !coding.workers.is_empty());
    if has_workers {
        sources.push(BackupSource {
            name: "coding".into(),
            path: state_dir.join("coding.sqlite3"),
        });
    }
    let memory = config.and_then(|config| config.memory.as_ref());
    let backend = memory
        .and_then(|section| section.backend)
        .unwrap_or(MemoryBackend::Local);
    if backend == MemoryBackend::Local {
        sources.push(BackupSource {
            name: "memory".into(),
            path: resolved.workspace.join(memory_db(memory)),
        });
    }
    sources
}

/// The local memory database path, relative to the workspace.
pub fn memory_db(section: Option<&agentos::config::MemorySection>) -> &str {
    section
        .and_then(|section| section.db.as_deref())
        .unwrap_or(".agentos/memory.sqlite3")
}

/// The `backup` block resolved against the workspace, with the databases
/// it covers.
pub fn settings(
    resolved: &ResolvedConfig,
    config: Option<&agentos::Config>,
) -> Result<BackupSettings> {
    BackupSettings::from_config_section(
        config.and_then(|config| config.backup.as_ref()),
        &resolved.workspace,
        sources(resolved, config),
    )
    .map_err(|error| anyhow::anyhow!(error))
}

/// Loads the configuration the way `agentos serve --config` does.
fn load_settings(config_flag: Option<&Path>) -> Result<BackupSettings> {
    let resolved = ResolvedConfig::resolve(config_root(config_flag)?, None, None, false, false)
        .map_err(|error| anyhow::anyhow!(error))?;
    let config = agentos::Config::load(&resolved.workspace).ok();
    settings(&resolved, config.as_ref())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub async fn run(config_flag: Option<PathBuf>, command: CommandKind) -> Result<()> {
    let settings = load_settings(config_flag.as_deref())?;
    match command {
        CommandKind::Run => {
            let set = run_now(&settings, now_ms()).await?;
            println!("{}", set.path.display());
            Ok(())
        }
        CommandKind::List => list(&settings).await,
        CommandKind::Verify { set } => verify(&settings, &set).await,
    }
}

/// Writes one set. The set path is printed before a failure is reported,
/// so a partial set can still be inspected. A configured database whose
/// file does not exist is named on stderr and is not a failure.
pub async fn run_now(settings: &BackupSettings, now_ms: u64) -> Result<SetInfo> {
    let outcome = backup::run_once(settings, now_ms)
        .await
        .map_err(|error| anyhow::anyhow!("backup failed: {error}"))?;
    let absent = absent_names(&outcome.set);
    if !absent.is_empty() {
        eprintln!(
            "skipped, the database does not exist: {}",
            absent.join(", ")
        );
    }
    if let Some(failure) = outcome.set.failure() {
        println!("{}", outcome.set.path.display());
        anyhow::bail!(
            "snapshot set {} is not complete: {failure}",
            outcome.set.name
        );
    }
    Ok(outcome.set)
}

async fn list(settings: &BackupSettings) -> Result<()> {
    let sets = backup::list_sets(&settings.directory)
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    println!("backup directory: {}", settings.directory.display());
    if sets.is_empty() {
        println!("no snapshot sets");
        return Ok(());
    }
    for set in &sets {
        println!("{}", describe(set));
    }
    Ok(())
}

/// The databases a set records as absent: configured, but the file did
/// not exist when the set was written.
fn absent_names(set: &SetInfo) -> Vec<&str> {
    set.manifest
        .iter()
        .flat_map(|manifest| &manifest.files)
        .filter(|file| file.absent)
        .map(|file| file.name.as_str())
        .collect()
}

/// One `list` line: name, state, database count, total size and the
/// databases that were absent.
fn describe(set: &SetInfo) -> String {
    let (files, bytes) = set
        .manifest
        .as_ref()
        .map(|manifest| {
            let good = manifest.files.iter().filter(|file| file.ok);
            (
                good.clone().count(),
                good.map(|file| file.bytes).sum::<u64>(),
            )
        })
        .unwrap_or_default();
    let absent = absent_names(set);
    let absent = if absent.is_empty() {
        String::new()
    } else {
        format!("  absent: {}", absent.join(", "))
    };
    match set.failure() {
        None => format!(
            "{}  good    {files} databases  {bytes} bytes{absent}",
            set.name
        ),
        Some(failure) => format!(
            "{}  FAILED  {files} databases  {bytes} bytes{absent}  {failure}",
            set.name
        ),
    }
}

/// The set directory `verify` was pointed at.
async fn resolve_set(settings: &BackupSettings, set: &str) -> Result<PathBuf> {
    if set == "latest" {
        let sets = backup::list_sets(&settings.directory)
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
        return sets
            .into_iter()
            .next()
            .map(|set| set.path)
            .with_context(|| format!("no snapshot sets in {}", settings.directory.display()));
    }
    let named = settings.directory.join(set);
    if backup::parse_set_name(set).is_some() && named.is_dir() {
        return Ok(named);
    }
    let path = PathBuf::from(set);
    if path.is_dir() {
        return Ok(path);
    }
    anyhow::bail!(
        "no snapshot set {set:?} in {} (see `agentos backup list`)",
        settings.directory.display()
    )
}

async fn verify(settings: &BackupSettings, set: &str) -> Result<()> {
    let path = resolve_set(settings, set).await?;
    let reports = backup::verify_set(&path)
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    println!("{}", path.display());
    for report in &reports {
        println!("{}", verify_line(report));
    }
    let failed = reports.iter().filter(|report| report.failed()).count();
    if failed > 0 || reports.is_empty() {
        anyhow::bail!("{failed} of {} databases failed", reports.len());
    }
    Ok(())
}

/// One `verify` line. An absent database is shown, and is not a failure.
fn verify_line(report: &backup::FileReport) -> String {
    if report.absent {
        return format!(
            "  absent  {}.sqlite3  {} did not exist when the set was written",
            report.name, report.source
        );
    }
    match &report.error {
        None if report.ok => format!("  ok      {}.sqlite3  {} bytes", report.name, report.bytes),
        error => format!(
            "  FAILED  {}.sqlite3  {}",
            report.name,
            error.as_deref().unwrap_or("failed")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace with `agentos.jsonc`, resolved like `--config <file>`.
    fn workspace(jsonc: &str) -> (tempfile::TempDir, ResolvedConfig, agentos::Config) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agentos.jsonc");
        std::fs::write(&file, jsonc).unwrap();
        let root = config_root(Some(&file)).unwrap();
        let resolved = ResolvedConfig::resolve(root, None, None, false, false).unwrap();
        let config = agentos::Config::load(&resolved.workspace).unwrap();
        (dir, resolved, config)
    }

    fn names(sources: &[BackupSource]) -> Vec<&str> {
        sources.iter().map(|source| source.name.as_str()).collect()
    }

    #[test]
    fn the_sources_are_the_files_the_server_opens_for_the_config() {
        let (_dir, resolved, config) = workspace("{}");
        let found = sources(&resolved, Some(&config));
        assert_eq!(names(&found), ["sessions", "reminders", "memory"]);
        let state = resolved.workspace.join(".agentos");
        assert_eq!(found[0].path, resolved.session_db);
        assert_eq!(found[1].path, state.join("reminders.sqlite3"));
        assert_eq!(found[2].path, state.join("memory.sqlite3"));
        let resolved_settings = settings(&resolved, Some(&config)).unwrap();
        assert!(resolved_settings.enabled);
        assert_eq!(resolved_settings.directory, state.join("backups"));
        assert_eq!(resolved_settings.keep, 14);

        let (_dir, resolved, config) = workspace(
            r#"{
                "memory": { "backend": "off" },
                "coding": { "workers": [
                    { "name": "mac", "url": "http://127.0.0.1:1", "token_env": "T" }
                ] },
                "backup": { "directory": "snapshots", "interval_hours": 1, "keep": 3 }
            }"#,
        );
        let found = sources(&resolved, Some(&config));
        assert_eq!(names(&found), ["sessions", "reminders", "coding"]);
        let resolved_settings = settings(&resolved, Some(&config)).unwrap();
        assert_eq!(
            resolved_settings.directory,
            resolved.workspace.join("snapshots")
        );
        assert_eq!(
            resolved_settings.interval,
            std::time::Duration::from_secs(3600)
        );
        assert_eq!(resolved_settings.keep, 3);

        let (_dir, resolved, config) =
            workspace(r#"{ "memory": { "db": "data/mem.sqlite3" }, "backup": { "keep": 0 } }"#);
        let found = sources(&resolved, Some(&config));
        assert_eq!(found[2].path, resolved.workspace.join("data/mem.sqlite3"));
        assert!(settings(&resolved, Some(&config)).is_err(), "keep 0");
    }

    /// 2026-11-15T00:00:00Z.
    const T0: u64 = 1_794_700_800_000;
    const HOUR_MS: u64 = 60 * 60 * 1000;

    #[tokio::test]
    async fn run_writes_a_set_next_to_open_stores_and_fails_on_an_unreadable_database() {
        let (_dir, resolved, config) = workspace(r#"{ "backup": { "keep": 2 } }"#);
        let settings = settings(&resolved, Some(&config)).unwrap();
        std::fs::create_dir_all(resolved.workspace.join(".agentos")).unwrap();

        // The stores stay open, as they are while the server runs.
        let _sessions = agentos::session::sqlite::SqliteSessionStore::open(&resolved.session_db)
            .await
            .unwrap();
        let _reminders = agentos_server::reminders::ReminderStore::open(&settings.sources[1].path)
            .await
            .unwrap();

        // The memory database does not exist yet: nothing to lose, so the
        // run succeeds and the set records it as absent.
        let memory_db = &settings.sources[2].path;
        let set = run_now(&settings, T0 - 2 * HOUR_MS).await.unwrap();
        assert!(set.good());
        assert_eq!(absent_names(&set), ["memory"]);
        let line = describe(&set);
        assert!(
            line.contains("good    2 databases") && line.ends_with("absent: memory"),
            "{line}"
        );
        let reports = backup::verify_set(&set.path).await.unwrap();
        assert!(verify_line(&reports[0]).starts_with("  ok      sessions.sqlite3"));
        assert!(verify_line(&reports[2]).starts_with("  absent  memory.sqlite3"));
        verify(&settings, "latest").await.unwrap();

        // A file that is there but is not a database fails the run, and
        // the set it wrote is not a good one.
        std::fs::write(memory_db, vec![0x5a_u8; 8192]).unwrap();
        let error = run_now(&settings, T0 - HOUR_MS)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("memory: "), "{error}");
        let sets = backup::list_sets(&settings.directory).await.unwrap();
        assert_eq!(sets.len(), 2);
        assert!(!sets[0].good());
        assert!(describe(&sets[0]).contains("FAILED  2 databases"));
        assert!(verify(&settings, "latest").await.is_err());
        let reports = backup::verify_set(&sets[0].path).await.unwrap();
        assert!(verify_line(&reports[2]).starts_with("  FAILED  memory.sqlite3"));
        std::fs::remove_file(memory_db).unwrap();

        let _memory = agentos_memory::LocalMemory::open(&settings.sources[2].path)
            .await
            .unwrap();
        let set = run_now(&settings, T0 + HOUR_MS).await.unwrap();
        assert_eq!(set.path, settings.directory.join("20261115T010000Z"));
        assert!(set.good());
        let reports = backup::verify_set(&set.path).await.unwrap();
        assert_eq!(
            reports
                .iter()
                .map(|report| (report.name.as_str(), report.ok))
                .collect::<Vec<_>>(),
            [("sessions", true), ("reminders", true), ("memory", true)]
        );
        assert!(describe(&set).contains("good    3 databases"));

        // `verify` takes a name, a path or `latest`.
        for arg in ["latest", "20261115T010000Z", set.path.to_str().unwrap()] {
            assert_eq!(resolve_set(&settings, arg).await.unwrap(), set.path);
            verify(&settings, arg).await.unwrap();
        }
        // The failed set from before is still there and still fails.
        assert!(verify(&settings, "20261114T230000Z").await.is_err());
        assert!(resolve_set(&settings, "20200101T000000Z").await.is_err());

        // The same retention as the server: `keep` is 2.
        run_now(&settings, T0 + 2 * HOUR_MS).await.unwrap();
        let sets = backup::list_sets(&settings.directory).await.unwrap();
        assert_eq!(
            sets.iter().map(|set| set.name.as_str()).collect::<Vec<_>>(),
            ["20261115T020000Z", "20261115T010000Z"]
        );
    }
}
