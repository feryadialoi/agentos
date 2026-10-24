//! Shell sandbox backends (ADR 0014): OS-enforced confinement layered on
//! top of the shell tool's cwd containment.
//!
//! Two backends are supported, feature-detected:
//! - **Seatbelt** (macOS, `sandbox-exec`): deny-default profile with
//!   workspace/tmp-scoped writes, broad reads for toolchains, and an
//!   explicit network deny.
//! - **Bubblewrap** (Linux, `bwrap`): isolated mounts + `--unshare-net`.
//!
//! Backends are experimental: arbitrary build commands legitimately
//! touch many system paths, so auto mode errs toward allowing reads and
//! exec while binding *writes* to the workspace and temp dirs and
//! unconditionally denying raw network access.

use std::path::Path;

/// Which sandbox backend a shell command must run under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPreference {
    /// No sandbox (cwd containment only).
    #[default]
    Off,
    /// Detect and use the best available backend for the host OS.
    Auto,
    /// macOS Seatbelt (`sandbox-exec`).
    Seatbelt,
    /// Linux Bubblewrap (`bwrap`).
    Bubblewrap,
}

impl std::str::FromStr for SandboxPreference {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(SandboxPreference::Off),
            "auto" => Ok(SandboxPreference::Auto),
            "seatbelt" | "sandbox_exec" => Ok(SandboxPreference::Seatbelt),
            "bubblewrap" | "bwrap" => Ok(SandboxPreference::Bubblewrap),
            other => Err(format!(
                "invalid sandbox backend {other:?}; expected off, auto, seatbelt or bubblewrap"
            )),
        }
    }
}

impl SandboxPreference {
    /// Label used in tool metadata.
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxPreference::Off => "off",
            SandboxPreference::Auto => "auto",
            SandboxPreference::Seatbelt => "seatbelt",
            SandboxPreference::Bubblewrap => "bubblewrap",
        }
    }
}

/// Resolves `pref` against the host and returns the outermost launcher
/// `(program, args)` that the shell invocation is nested under
/// (`sandbox-exec -p <profile> sh -c <cmd>`). `Ok(None)` = execute as
/// before. An explicitly requested missing backend is an error; auto
/// degrades to no sandbox.
pub fn prepare(
    pref: SandboxPreference,
    workspace: &Path,
) -> Result<Option<(String, Vec<String>)>, String> {
    match pref {
        SandboxPreference::Off => Ok(None),
        SandboxPreference::Seatbelt => seatbelt(workspace),
        SandboxPreference::Bubblewrap => bubblewrap(workspace),
        SandboxPreference::Auto => {
            #[cfg(target_os = "macos")]
            if let Some(outer) = seatbelt(workspace)? {
                return Ok(Some(outer));
            }
            #[cfg(not(target_os = "macos"))]
            if let Some(outer) = bubblewrap(workspace)? {
                return Ok(Some(outer));
            }
            let _ = workspace;
            Ok(None)
        }
    }
}

fn seatbelt(workspace: &Path) -> Result<Option<(String, Vec<String>)>, String> {
    if !which("sandbox-exec") {
        return Err(
            "shell sandbox backend `seatbelt` requested but sandbox-exec is not available".into(),
        );
    }
    let profile = seatbelt_profile(
        &workspace.display().to_string(),
        &std::env::temp_dir().display().to_string(),
    );
    Ok(Some(("sandbox-exec".into(), vec!["-p".into(), profile])))
}

/// Builds the Seatbelt profile. Paths are escaped so a workspace under a
/// directory whose name contains `"` or `\` cannot break out of the
/// profile's string literals (a malformed profile would fail parsing or,
/// worse, change the deny/allow scoping).
fn seatbelt_profile(ws: &str, tmp: &str) -> String {
    format!(
        r#"(version 1)
(deny default)
(allow file-read*)
(allow file-write* (subpath "{ws}") (subpath "{tmp}") (subpath "/private/var/folders") (subpath "/tmp") (subpath "/var/tmp"))
(allow process-exec)
(allow process-fork)
(allow sysctl-read)
(allow ipc-posix-shm)
(allow mach-lookup)
(deny network*)"#,
        ws = escape_seatbelt(ws),
        tmp = escape_seatbelt(tmp)
    )
}

/// Escapes `"` and `\` for interpolation into a Seatbelt string literal
/// (`(subpath "...")`). Backslash is escaped first so the quote escape
/// survives.
fn escape_seatbelt(path: &str) -> String {
    path.replace('\\', "\\\\").replace('"', "\\\"")
}

fn bubblewrap(workspace: &Path) -> Result<Option<(String, Vec<String>)>, String> {
    if !which("bwrap") {
        return Err(
            "shell sandbox backend `bubblewrap` requested but bwrap is not available".into(),
        );
    }
    Ok(Some((
        "bwrap".into(),
        bwrap_args(&workspace.display().to_string()),
    )))
}

/// Builds the bwrap argument vector. The root filesystem is bound in
/// read-only first (toolchains and shared libraries stay visible), `tmpfs`
/// covers `/tmp`, and the workspace is the only writable bind.
fn bwrap_args(ws: &str) -> Vec<String> {
    vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--unshare-net".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--bind".into(),
        ws.to_owned(),
        ws.to_owned(),
        "--tmpfs".into(),
        "/tmp".into(),
    ]
}

/// Locator for the backend binaries without shelling out to `which`.
fn which(binary: &str) -> bool {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(binary);
            if candidate.is_file() {
                return true;
            }
        }
    }
    // The macOS locate for system binaries shipped outside PATH entries.
    std::path::Path::new("/usr/bin").join(binary).is_file()
        || std::path::Path::new("/usr/local/bin")
            .join(binary)
            .is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_escapes_quotes_and_backslashes() {
        assert_eq!(escape_seatbelt("/plain/path"), "/plain/path");
        assert_eq!(escape_seatbelt("a\"b"), "a\\\"b");
        assert_eq!(escape_seatbelt("a\\b"), "a\\\\b");
        assert_eq!(escape_seatbelt("a\"\\b"), "a\\\"\\\\b");
    }

    #[test]
    fn profile_escapes_interpolated_paths() {
        let profile = seatbelt_profile("/base/ws \"quoted\" \\dir", "/tmp");
        // No raw `"` inside the interpolated subpath values: every quote in
        // the escaped values must be backslash-escaped.
        assert!(
            profile.contains(r#"(subpath "/base/ws \"quoted\" \\dir")"#),
            "profile must escape the workspace path: {profile}"
        );
        // The profile's own structural literals keep at least some raw quotes.
        assert!(profile.contains(r#"(deny default)"#));
    }

    #[test]
    fn bwrap_ro_binds_root_first_and_keeps_tmpfs_tmp() {
        let args = bwrap_args("/ws");
        assert_eq!(
            args[..3],
            ["--ro-bind", "/", "/"],
            "standard filesystem must be visible read-only, bound first"
        );
        let tmpfs = args.iter().position(|a| a == "--tmpfs").expect("tmpfs");
        assert_eq!(args[tmpfs + 1], "/tmp");
        let bind = args.iter().position(|a| a == "--bind").expect("bind");
        assert_eq!(args[bind + 1], "/ws");
        assert_eq!(args[bind + 2], "/ws");
        assert!(args.contains(&"--unshare-net".to_string()));
    }
}
