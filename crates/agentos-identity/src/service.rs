//! The minimal identity service (spec §5).
//!
//! [`FileIdentityService`] owns the active identity for a deployment:
//! it either holds a validated [`LoadedIdentity`] from the configured
//! package, or a *neutral built-in fallback* when the package is missing
//! or fails validation. No caller ever has to handle "identity failed":
//! workflows keep running, and the failure is reported as diagnostics.
//!
//! The service is constructed once at startup (identity loading is
//! startup work, like settings validation) and is immutable afterwards.

use std::path::Path;
use std::sync::Arc;

use crate::avatar::AvatarAsset;
use crate::error::{Diagnostic, LoadStatus};
use crate::loader::{IdentityVersion, LoadedIdentity, version_of};
use crate::model::IdentityProfile;

/// Application-facing identity surface. `dyn`-friendly so a future
/// runtime-activation system can swap services without touching the
/// server state machine.
pub trait IdentityService: Send + Sync {
    fn active_identity(&self) -> &IdentityProfile;
    fn active_version(&self) -> &IdentityVersion;
    /// `None` for the neutral fallback (interfaces then show a generic
    /// glyph instead of pretending the configured companion is active).
    fn avatar(&self) -> Option<&AvatarAsset>;
    fn load_status(&self) -> LoadStatus;
    fn diagnostics(&self) -> &[Diagnostic];
}

/// Filesystem-backed single-identity service.
#[derive(Debug, Clone)]
pub struct FileIdentityService {
    identity: IdentityProfile,
    version: IdentityVersion,
    avatar: Option<AvatarAsset>,
    status: LoadStatus,
    diagnostics: Vec<Diagnostic>,
}

impl FileIdentityService {
    /// Loads `dir`, falling back to the neutral identity on any failure.
    /// Never fails: a refused package becomes `LoadStatus::Fallback` with
    /// the refusal diagnostics attached, so deployment startup is never
    /// blocked by an identity problem.
    pub fn load(dir: &Path) -> Self {
        match crate::loader::load_package(dir) {
            Ok(loaded) => Self::from_loaded(loaded),
            Err(error) => {
                let diagnostics = vec![Diagnostic::from(&error)];
                tracing::warn!(
                    code = error.code().as_str(),
                    "identity package refused; falling back to the neutral identity"
                );
                Self::neutral(diagnostics)
            }
        }
    }

    /// Wraps an already-loaded package (service tests, virtual packages).
    pub fn from_loaded(loaded: LoadedIdentity) -> Self {
        Self::from(loaded)
    }

    /// Neutral built-in identity with optional failure diagnostics.
    pub fn neutral(diagnostics: Vec<Diagnostic>) -> Self {
        let identity = Self::build_neutral();
        let version = version_of(&identity);
        Self {
            identity,
            version,
            avatar: None,
            status: LoadStatus::Fallback,
            diagnostics,
        }
    }

    /// The deployment simply has no `identity.package` configured.
    pub fn unconfigured() -> Self {
        Self::neutral(vec![Diagnostic::new(
            crate::error::DiagnosticCode::IdentityUnconfigured,
            "no identity package configured; the flat neutral identity is active",
        )])
    }

    /// Parses SOUL.md the same way `FileIdentityService::load` would
    /// through the loader; the embedded neutral definition is the single
    /// source and must always validate.
    fn build_neutral() -> IdentityProfile {
        let text = include_str!("../../../identities/neutral/SOUL.md");
        match crate::raw::parse(text) {
            Ok(parsed) => {
                let (_yaml, body) = crate::raw::split_parts(text).expect("neutral body");
                crate::raw::compile(&parsed, body)
                    .expect("the built-in neutral identity always validates")
            }
            Err(error) => panic!("built-in neutral SOUL.md is invalid: {error}"),
        }
    }
}

impl From<LoadedIdentity> for FileIdentityService {
    fn from(loaded: LoadedIdentity) -> Self {
        Self {
            identity: loaded.profile,
            version: loaded.version,
            avatar: loaded.avatar,
            status: LoadStatus::Active,
            diagnostics: Vec::new(),
        }
    }
}

/// Builds an immutable service handle.
pub fn service(dir: &Path) -> Arc<dyn IdentityService> {
    Arc::new(FileIdentityService::load(dir))
}

pub fn neutral_service(diagnostics: Vec<Diagnostic>) -> Arc<dyn IdentityService> {
    Arc::new(FileIdentityService::neutral(diagnostics))
}

impl IdentityService for FileIdentityService {
    fn active_identity(&self) -> &IdentityProfile {
        &self.identity
    }

    fn active_version(&self) -> &IdentityVersion {
        &self.version
    }

    fn avatar(&self) -> Option<&AvatarAsset> {
        self.avatar.as_ref()
    }

    fn load_status(&self) -> LoadStatus {
        self.status
    }

    fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DiagnosticCode;
    use std::path::PathBuf;

    #[test]
    fn neutral_fallback_is_valid_and_avatarless() {
        let service = FileIdentityService::neutral(vec![]);
        assert_eq!(service.load_status(), LoadStatus::Fallback);
        assert_eq!(service.active_identity().id, "neutral");
        assert_eq!(service.active_identity().display_name, "Assistant");
        assert!(service.avatar().is_none(), "neutral has no avatar asset");
        assert_eq!(service.active_version().schema_version, 1);
        assert!(service.active_version().content_hash.starts_with("sha256:"));
    }

    #[test]
    fn neutral_fallback_is_stable() {
        let a = FileIdentityService::neutral(vec![])
            .active_version()
            .clone();
        let b = FileIdentityService::neutral(vec![])
            .active_version()
            .clone();
        assert_eq!(a, b, "the neutral identity must hash identically every run");
    }

    #[test]
    fn diagnostics_are_reported() {
        let service = FileIdentityService::neutral(vec![Diagnostic {
            code: DiagnosticCode::SchemaUnsupported,
            message: "unsupported identity schema version 9 (supported: 1)".into(),
            field: Some("schemaVersion".into()),
        }]);
        assert_eq!(service.diagnostics().len(), 1);
        assert_eq!(
            service.diagnostics()[0].code.as_str(),
            "identity.schema_unsupported"
        );
        assert_eq!(
            service.diagnostics()[0].field.as_deref(),
            Some("schemaVersion")
        );
    }

    #[test]
    fn active_load_reports_no_diagnostics() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi");
        let service = FileIdentityService::load(&repo);
        assert_eq!(service.load_status(), LoadStatus::Active);
        assert!(service.diagnostics().is_empty());
        assert_eq!(service.active_identity().id, "orbi");
        assert!(service.avatar().is_some());
    }

    #[test]
    fn broken_package_falls_back_with_the_failure_reported() {
        let temp = tempfile::tempdir().expect("tmp");
        let dir = temp.path().join("broken");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("SOUL.md"), "no frontmatter").expect("write");
        let service = FileIdentityService::load(&dir);
        assert_eq!(service.load_status(), LoadStatus::Fallback);
        assert_eq!(service.active_identity().id, "neutral");
        assert_eq!(service.diagnostics().len(), 1);
        assert_eq!(
            service.diagnostics()[0].code.as_str(),
            "identity.frontmatter_missing"
        );
        assert!(service.avatar().is_none());
    }

    #[test]
    fn missing_package_falls_back_with_the_failure_reported() {
        let service = FileIdentityService::load(Path::new("/nonexistent/orbi"));
        assert_eq!(service.load_status(), LoadStatus::Fallback);
        assert_eq!(
            service.diagnostics()[0].code.as_str(),
            "identity.package_missing"
        );
    }
}
