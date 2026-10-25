//! Identity package discovery and safe loading.
//!
//! A package is a directory containing `SOUL.md` (+ optional assets):
//!
//! ```text
//! identities/orbi/
//! ├── SOUL.md
//! ├── avatar.png
//! └── previews/...
//! ```
//!
//! Loading is fail-safe by construction: the caller gets either a fully
//! validated [`LoadedIdentity`] or an error describing why the package
//! was refused. Nothing invalid is truncated, defaulted, or repaired.

use std::path::{Path, PathBuf};

use crate::avatar::{AvatarAsset, read_avatar};
use crate::error::IdentityError;
use crate::model::{IdentityProfile, MAX_SOUL_BYTES};
use crate::raw;

/// Discovery depth/count guards so a stray directory tree cannot become
/// a resource-exhaustion vector.
pub const MAX_DISCOVERED_PACKAGES: usize = 64;

/// A loaded + validated identity package.
#[derive(Debug, Clone)]
pub struct LoadedIdentity {
    pub profile: IdentityProfile,
    pub version: IdentityVersion,
    pub avatar: Option<AvatarAsset>,
    /// Canonical package dir. Internal use only — never echoed to API
    /// responses or logs.
    pub package_dir: PathBuf,
}

/// Content-derived identity version.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityVersion {
    pub schema_version: u32,
    /// `sha256:<hex>` over the canonical JSON encoding of the compiled
    /// profile (including the narrative). Formatting-only edits of
    /// `SOUL.md` do not change it; meaning-level edits always do.
    pub content_hash: String,
}

impl IdentityVersion {
    pub fn digest(&self) -> &str {
        self.content_hash
            .strip_prefix("sha256:")
            .unwrap_or(&self.content_hash)
    }
}

/// Discovers identity packages under `root`, i.e. `root/identities/*/SOUL.md`,
/// sorted by directory name. Never fails; a missing `identities/` simply
/// yields nothing.
pub fn discover_packages(root: &Path) -> Vec<PathBuf> {
    let identities_dir = root.join("identities");
    let Ok(entries) = std::fs::read_dir(&identities_dir) else {
        return Vec::new();
    };
    let mut packages: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.path().join("SOUL.md").is_file())
        .map(|entry| entry.path())
        .collect();
    packages.sort();
    packages.truncate(MAX_DISCOVERED_PACKAGES);
    packages
}

/// Loads and validates the package at `dir`.
///
/// Checks, in order: directory exists, SOUL.md exists within the size
/// cap and decodes as UTF-8, frontmatter parses + security-scans, fields
/// validate + compile, avatar resolves *inside* the package, and finally
/// the content hash is derived.
pub fn load_package(dir: &Path) -> Result<LoadedIdentity, IdentityError> {
    let dir_canonical = std::fs::canonicalize(dir).map_err(|_| IdentityError::PackageMissing {
        reason: "identity package directory is unavailable".into(),
    })?;
    if !dir_canonical.is_dir() {
        return Err(IdentityError::PackageMissing {
            reason: "identity package path is not a directory".into(),
        });
    }
    let soul_path = dir_canonical.join("SOUL.md");
    if !soul_path.is_file() {
        return Err(IdentityError::PackageMissing {
            reason: "SOUL.md is missing from the identity package".into(),
        });
    }

    let metadata = std::fs::metadata(&soul_path).map_err(|_| IdentityError::PackageMissing {
        reason: "SOUL.md is unreadable".into(),
    })?;
    if metadata.len() as usize > MAX_SOUL_BYTES {
        return Err(IdentityError::OversizedFile {
            bytes: metadata.len() as usize,
            limit: MAX_SOUL_BYTES,
        });
    }
    let soul_bytes = std::fs::read(&soul_path).map_err(|_| IdentityError::PackageMissing {
        reason: "SOUL.md is unreadable".into(),
    })?;
    let soul_text = std::str::from_utf8(&soul_bytes).map_err(|_| IdentityError::InvalidEncoding)?;
    if soul_text.contains('\0') {
        return Err(IdentityError::InvalidEncoding);
    }

    let parsed = raw::parse(soul_text)?;
    let (_yaml, body) = raw::split_parts(soul_text)?;
    let profile = raw::compile(&parsed, body)?;

    // A package must declare an avatar (the neutral built-in is the only
    // avatar-less, always-available identity).
    let avatar_path =
        profile
            .appearance
            .avatar
            .clone()
            .ok_or_else(|| IdentityError::MissingField {
                field: "appearance.avatar".into(),
            })?;
    let avatar = read_avatar(&dir_canonical, &avatar_path)?;

    Ok(LoadedIdentity {
        version: version_of(&profile),
        profile,
        avatar: Some(avatar),
        package_dir: dir_canonical,
    })
}

/// Derives the stable content hash over the compiled profile.
pub fn version_of(profile: &IdentityProfile) -> IdentityVersion {
    use sha2::{Digest, Sha256};

    // serde's derived serializer emits fields in declaration order, and
    // every map-like input is a struct, so the canonical encoding is
    // stable across builds.
    let canonical = serde_json::to_string(profile).expect("profile serializes");
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    IdentityVersion {
        schema_version: profile.schema_version,
        content_hash: format!("sha256:{hex}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Writes a package from repo fixtures + a test avatar.
    fn write_package(
        root: &Path,
        id: &str,
        yaml: &str,
        avatar_bytes: &[u8],
        avatar_name: &str,
    ) -> PathBuf {
        let dir = root.join("identities").join(id);
        std::fs::create_dir_all(&dir).expect("pkg dir");
        std::fs::write(dir.join("SOUL.md"), format!("---\n{yaml}---\n\n# Body\n")).expect("soul");
        if !avatar_bytes.is_empty() {
            std::fs::write(dir.join(avatar_name), avatar_bytes).expect("avatar");
        }
        dir
    }

    fn orbi_yaml() -> String {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi/SOUL.md");
        let text = std::fs::read_to_string(&repo).expect("fixture");
        let (yaml, _) = raw::split_parts(&text).expect("parses");
        yaml.to_owned()
    }

    /// Minimal real 1x1 transparent PNG (73 bytes).
    fn tiny_png() -> Vec<u8> {
        const BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        // Decode base64 by hand (std has no base64); the constant is
        // alphabetically well-formed so a simple lookup table suffices.
        fn decode(input: &str) -> Vec<u8> {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = Vec::new();
            let mut buffer = 0u32;
            let mut bits = 0u32;
            for ch in input.bytes() {
                if ch == b'=' {
                    break;
                }
                let value = TABLE
                    .iter()
                    .position(|c| *c == ch)
                    .expect("valid base64 char") as u32;
                buffer = (buffer << 6) | value;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push(((buffer >> bits) & 0xFF) as u8);
                }
            }
            out
        }
        decode(BASE64)
    }

    #[test]
    fn loads_reference_package() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi");
        let loaded = load_package(&dir).expect("orbi package loads");
        assert_eq!(loaded.profile.id, "orbi");
        assert_eq!(loaded.version.schema_version, 1);
        assert!(loaded.version.content_hash.starts_with("sha256:"));
        assert_eq!(
            loaded.avatar.as_ref().expect("avatar").media_type,
            crate::avatar::MediaType::Png
        );
    }

    #[test]
    fn content_hash_is_stable_and_formatting_insensitive() {
        let temp = TempDir::new().expect("tmp");
        let root = temp.path();

        let a = write_package(root, "alpha", &orbi_yaml(), &tiny_png(), "avatar.png");
        let loaded_a = load_package(&a).expect("load a");

        // Same meaning, different formatting: comment lines and reordered
        // top fields (frontmatter order does not affect the profile).
        let reformatted = format!("\n\n  # comment\n{}", orbi_yaml());
        let b = write_package(root, "beta", &reformatted, &tiny_png(), "avatar.png");
        let loaded_b = load_package(&b).expect("load b");

        assert_eq!(
            loaded_a.version, loaded_b.version,
            "same meaning -> same hash"
        );
        // The two packages have identical FRONTMATTER, so the whole
        // profile matches (directory names are not identity data).
        assert_eq!(loaded_a.profile, loaded_b.profile);
        assert_ne!(loaded_a.package_dir, loaded_b.package_dir);
    }

    #[test]
    fn meaning_change_changes_hash() {
        let temp = TempDir::new().expect("tmp");
        let root = temp.path();
        let a = write_package(root, "one", &orbi_yaml(), &tiny_png(), "avatar.png");
        let changed_yaml = orbi_yaml().replace("formality: conversational", "formality: terse");
        let b = write_package(root, "two", &changed_yaml, &tiny_png(), "avatar.png");
        let va = version_of(&load_package(&a).expect("a").profile);
        let vb = version_of(&load_package(&b).expect("b").profile);
        assert_ne!(va, vb);
    }

    #[test]
    fn oversized_soul_is_rejected() {
        let temp = TempDir::new().expect("tmp");
        let root = temp.path();
        let big_body = format!(
            "---\n{}---\n\n{}\n",
            orbi_yaml(),
            "# bloat\n".repeat((MAX_SOUL_BYTES / 8) + 8)
        );
        let dir = root.join("identities").join("huge");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("SOUL.md"), big_body).expect("write");
        let error = load_package(&dir).expect_err("too large");
        assert!(
            matches!(error, IdentityError::OversizedFile { .. }),
            "{error}"
        );
        assert_eq!(error.code().as_str(), "identity.file_too_large");
    }

    #[test]
    fn invalid_encoding_is_rejected() {
        let temp = TempDir::new().expect("tmp");
        let dir = write_package(
            temp.path(),
            "binary",
            &orbi_yaml(),
            &tiny_png(),
            "avatar.png",
        );
        // Corrupt the file with invalid UTF-8 + a NUL byte.
        let mut bytes = std::fs::read(dir.join("SOUL.md")).expect("read");
        bytes.extend_from_slice(&[0xFF, 0x00, 0xFF]);
        std::fs::write(dir.join("SOUL.md"), bytes).expect("rewrite");
        let error = load_package(&dir).expect_err("encoding");
        assert!(matches!(error, IdentityError::InvalidEncoding), "{error}");
    }

    #[test]
    fn avatar_traversal_is_rejected() {
        let temp = TempDir::new().expect("tmp");
        let root = temp.path();
        // Real avatar lives outside, package points at it via `..`.
        let outside = root.join("outside.png");
        std::fs::write(&outside, tiny_png()).expect("outside avatar");
        let yaml = orbi_yaml();
        let dir = write_package(root, "escape", &yaml, &[], "");
        // Point appearance.avatar at ../outside.png
        let soul = std::fs::read_to_string(dir.join("SOUL.md")).expect("read");
        let edited = soul.replace("avatar: avatar.png", "avatar: ../outside.png");
        std::fs::write(dir.join("SOUL.md"), edited).expect("write");
        let error = load_package(&dir).expect_err("traversal");
        assert!(
            matches!(
                error,
                IdentityError::InvalidValue { .. } | IdentityError::PathEscape { .. }
            ),
            "{error}"
        );
        assert_eq!(error.code().as_str(), "identity.field_invalid");
    }

    #[test]
    fn avatar_outside_package_via_sneaky_name_is_rejected() {
        // Same test but through the avatar reader directly (bypassing the
        // syntax check that `validate_avatar_path` would perform) to prove
        // the filesystem containment holds on its own.
        let temp = TempDir::new().expect("tmp");
        let root = temp.path();
        let outside = root.join("outside.png");
        std::fs::write(&outside, tiny_png()).expect("outside");
        let _ = outside;
        let error = crate::avatar::read_avatar(root, "../outside.png");
        let error = match error {
            Err(error) => error,
            Ok(_) => panic!("traversal must not succeed"),
        };
        assert_eq!(error.code().as_str(), "identity.field_invalid");
    }

    #[test]
    fn avatar_symlink_escape_is_rejected() {
        #[cfg(unix)]
        {
            let temp = TempDir::new().expect("tmp");
            let root = temp.path();
            let outside = root.join("outside.png");
            std::fs::write(&outside, tiny_png()).expect("outside");
            let dir = write_package(root, "linker", &orbi_yaml(), &[], "");
            std::os::unix::fs::symlink(&outside, dir.join("avatar.png")).expect("symlink");
            let error = load_package(&dir).expect_err("symlink escape");
            assert!(matches!(error, IdentityError::PathEscape { .. }), "{error}");
            assert_eq!(error.code().as_str(), "identity.path_escape");
        }
    }

    #[test]
    fn missing_avatar_is_rejected() {
        let temp = TempDir::new().expect("tmp");
        let dir = write_package(temp.path(), "noavatar", &orbi_yaml(), &[], "");
        let error = load_package(&dir).expect_err("missing avatar");
        assert!(
            matches!(error, IdentityError::AvatarMissing { .. }),
            "{error}"
        );
        assert_eq!(error.code().as_str(), "identity.avatar_missing");
    }

    #[test]
    fn avatar_contents_must_match_extension() {
        let temp = TempDir::new().expect("tmp");
        let dir = write_package(
            temp.path(),
            "liar",
            &orbi_yaml(),
            b"#!/bin/sh\nnot really a png\n",
            "avatar.png",
        );
        let error = load_package(&dir).expect_err("content type");
        assert!(
            matches!(error, IdentityError::UnsupportedMediaType { .. }),
            "{error}"
        );
        assert_eq!(error.code().as_str(), "identity.avatar_unsupported_media");
    }

    #[test]
    fn oversized_avatar_is_rejected() {
        let temp = TempDir::new().expect("tmp");
        let dir = write_package(temp.path(), "big", &orbi_yaml(), &[], "");
        // A PNG-headered file just over the 4 MiB cap (resize keeps the
        // magic bytes, so the size check is what fires).
        let mut big = tiny_png();
        big.resize(crate::model::MAX_AVATAR_BYTES + 1, 0);
        std::fs::write(dir.join("avatar.png"), big).expect("write avatar");
        let error = load_package(&dir).expect_err("large avatar");
        assert!(
            matches!(error, IdentityError::AvatarTooLarge { .. }),
            "{error}"
        );
        assert_eq!(error.code().as_str(), "identity.avatar_too_large");
    }

    #[test]
    fn discovery_finds_sorted_packages() {
        let temp = TempDir::new().expect("tmp");
        let root = temp.path();
        write_package(root, "zeta", &orbi_yaml(), &tiny_png(), "avatar.png");
        write_package(root, "alpha", &orbi_yaml(), &tiny_png(), "avatar.png");
        std::fs::create_dir_all(root.join("identities").join("emptydir")).expect("empty");
        let found = discover_packages(root);
        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["alpha", "zeta"], "missing SOUL.md is skipped");
    }
}
