//! `agentos update` and `agentos uninstall`.
//!
//! An update takes the archive of the latest release, compares its SHA-256
//! with the one published beside it, starts the new program once and only then
//! puts it in the place of the old one, in one step.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

const LATEST: &str = "https://api.github.com/repos/feryadialoi/agentos/releases/latest";
const DOWNLOADS: &str = "https://github.com/feryadialoi/agentos/releases/download";

/// The release this program is; `None` for a build from source.
const RELEASE: Option<&str> = option_env!("AGENTOS_VERSION");

/// The archive for this machine, as the release workflow names it.
fn asset() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("agentos-linux-x86_64.tar.gz"),
        ("macos", "aarch64") => Ok("agentos-macos-aarch64.tar.gz"),
        (os, arch) => bail!("there is no release for {os} on {arch}; build it with make install"),
    }
}

/// Where the running program is installed.
fn installed_at() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding the running agentos")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    if exe.components().any(|part| part.as_os_str() == "target") {
        bail!(
            "{} is a build in a target folder; use the installed agentos",
            exe.display()
        );
    }
    Ok(exe)
}

/// `v0.1.43` as numbers that can be compared.
fn numbers(version: &str) -> Vec<u64> {
    let parts = version.trim().trim_start_matches('v').split('.');
    parts.map(|part| part.parse().unwrap_or(0)).collect()
}

/// The hash in the text of a `.sha256` file: `<hash>  <file>`.
fn published_hash(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?.to_lowercase();
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then_some(hash)
}

async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let answer = client.get(url).send().await;
    let answer = answer.and_then(reqwest::Response::error_for_status);
    let body = answer.with_context(|| format!("asking {url}"))?.bytes();
    Ok(body
        .await
        .with_context(|| format!("reading {url}"))?
        .to_vec())
}

pub async fn update(check: bool, force: bool) -> Result<()> {
    let exe = installed_at()?;
    let asset = asset()?;
    let client = reqwest::Client::builder()
        .user_agent("agentos")
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    let release: serde_json::Value = serde_json::from_slice(&get(&client, LATEST).await?)?;
    let latest = release["tag_name"].as_str();
    let latest = latest.context("the latest release has no version")?;
    let now = match RELEASE {
        Some(version) => version.trim_start_matches('v').to_owned(),
        None => "a build from source".to_owned(),
    };
    let new = latest.trim_start_matches('v');
    let newer = RELEASE.is_none_or(|version| numbers(latest) > numbers(version));
    if !newer && !force {
        println!("agentos {now} is the latest release");
        return Ok(());
    }
    if check {
        println!("agentos {new} is available, this is {now}. Run: agentos update");
        return Ok(());
    }
    if RELEASE.is_none() && !force {
        bail!("this agentos was built from source; --force puts release {new} in its place");
    }

    println!("agentos {now} -> {new}, downloading…");
    let url = format!("{DOWNLOADS}/{latest}/{asset}");
    let hash_url = format!("{url}.sha256");
    let (archive, hash) = tokio::try_join!(get(&client, &url), get(&client, &hash_url))?;
    let expected = published_hash(&String::from_utf8_lossy(&hash));
    let expected = expected.context("the release has no readable checksum")?;
    let found: String = Sha256::digest(&archive)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if found != expected {
        bail!("the download is damaged: its checksum is {found}, not {expected}. Nothing changed");
    }
    replace(&exe, &archive, new)?;
    println!("agentos {new} is installed at {}", exe.display());
    println!("What runs now keeps the old version until it is started again.");
    Ok(())
}

/// Unpacks `archive` beside `exe`, tries the program in it and moves it over
/// `exe`.
fn replace(exe: &Path, archive: &[u8], version: &str) -> Result<()> {
    let folder = exe.parent().context("agentos is not in a folder")?;
    // Beside it, so that the move is one step on one disk.
    let work = folder.join(format!(".agentos-update-{}", std::process::id()));
    let done = (|| {
        std::fs::create_dir(&work)
            .with_context(|| format!("no permission to write in {}", folder.display()))?;
        let packed = work.join("agentos.tar.gz");
        std::fs::write(&packed, archive)?;
        let mut tar = Command::new("tar");
        tar.arg("-xzf").arg(&packed);
        tar.arg("-C").arg(&work).arg("agentos");
        if !tar.status().context("running tar")?.success() {
            bail!("the archive could not be unpacked. Nothing changed");
        }
        let program = work.join("agentos");
        let said = Command::new(&program).arg("--version").output();
        let said = said.context("starting the new agentos")?;
        let said = String::from_utf8_lossy(&said.stdout).trim().to_owned();
        if !said.ends_with(version) {
            bail!("the new agentos says it is {said:?}, not {version}. Nothing changed");
        }
        std::fs::rename(&program, exe).with_context(|| format!("replacing {}", exe.display()))
    })();
    let _ = std::fs::remove_dir_all(&work);
    done
}

/// What agentos keeps for a person, outside of the projects.
fn data() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let folders = [".config/agentos", ".agentos"].map(|folder| home.join(folder));
    folders.into_iter().filter(|f| f.is_dir()).collect()
}

pub fn uninstall(delete_data: bool, dry_run: bool, yes: bool) -> Result<()> {
    let exe = installed_at()?;
    let data = data();
    println!("This deletes:");
    println!("  {}", exe.display());
    if delete_data {
        for folder in &data {
            println!("  {} (settings, keys and memories)", folder.display());
        }
    } else if !data.is_empty() {
        println!("This stays (--delete-data deletes it too):");
        for folder in &data {
            println!("  {}", folder.display());
        }
    }
    println!("The .agentos folders in your projects stay: they hold the sessions.");
    if dry_run {
        println!("Nothing was deleted: this was a dry run.");
        return Ok(());
    }
    if !yes && !confirmed()? {
        println!("Nothing was deleted.");
        return Ok(());
    }
    if delete_data {
        for folder in &data {
            std::fs::remove_dir_all(folder)
                .with_context(|| format!("deleting {}", folder.display()))?;
        }
    }
    // Cargo also forgets it then; without its record the file is all there is.
    let root = exe.parent().and_then(Path::parent);
    let record = root.and_then(|root| std::fs::read_to_string(root.join(".crates.toml")).ok());
    if let (Some(root), true) = (root, record.is_some_and(|r| r.contains("\"agentos-cli "))) {
        let mut cargo = Command::new("cargo");
        cargo.args(["uninstall", "--quiet", "agentos-cli", "--root"]);
        let _ = cargo.arg(root).status();
    }
    if exe.exists() {
        std::fs::remove_file(&exe).with_context(|| format!("deleting {}", exe.display()))?;
    }
    println!("agentos is uninstalled.");
    Ok(())
}

fn confirmed() -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("there is no terminal to ask in; pass --yes");
    }
    print!("Delete it? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_release_is_newer() {
        assert!(numbers("v0.1.44") > numbers("0.1.43"));
        assert!(numbers("0.2.0") > numbers("0.1.99"));
        assert!(numbers("v0.1.43") <= numbers("0.1.43"));
    }

    #[test]
    fn only_a_whole_hash_counts() {
        let hash = "ab".repeat(32);
        let text = format!("{hash}  agentos-macos-aarch64.tar.gz\n");
        assert_eq!(published_hash(&text), Some(hash));
        assert_eq!(published_hash("Not Found"), None);
    }

    /// A program that says `version`, packed as a release is.
    fn packed(folder: &Path, version: &str) -> Vec<u8> {
        use std::os::unix::fs::PermissionsExt;
        let program = folder.join("agentos");
        std::fs::write(&program, format!("#!/bin/sh\necho agentos {version}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = folder.join("a.tar.gz");
        let mut tar = Command::new("tar");
        tar.arg("-czf").arg(&archive).arg("-C").arg(folder);
        assert!(tar.arg("agentos").status().unwrap().success());
        std::fs::read(archive).unwrap()
    }

    #[test]
    fn the_program_is_replaced_only_by_the_release_it_should_be() {
        let made = tempfile::tempdir().unwrap();
        let archive = packed(made.path(), "9.9.9");
        let bin = tempfile::tempdir().unwrap();
        let exe = bin.path().join("agentos");
        std::fs::write(&exe, "old").unwrap();

        assert!(replace(&exe, &archive, "9.9.8").is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        assert!(replace(&exe, b"not an archive", "9.9.9").is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");

        replace(&exe, &archive, "9.9.9").unwrap();
        assert!(std::fs::read_to_string(&exe).unwrap().contains("9.9.9"));
        // Nothing of the update stays behind.
        assert_eq!(std::fs::read_dir(bin.path()).unwrap().count(), 1);
    }
}
