//! Typed errors and machine-readable diagnostics.
//!
//! Package validation failures carry stable codes so callers (the server
//! API, logs, future Studio surfaces) can report them without parsing
//! prose. Filesystem detail stays out of the messages an API could echo:
//! errors name the *package-relative* file, never the absolute path.

/// Failure modes of identity loading and validation.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// The package directory (or its SOUL.md) cannot be used.
    #[error("identity package not usable: {reason}")]
    PackageMissing { reason: String },
    /// SOUL.md exceeds the configured size cap.
    #[error("SOUL.md is too large: {bytes} bytes (limit {limit})")]
    OversizedFile { bytes: usize, limit: usize },
    /// SOUL.md is not valid UTF-8, or contains embedded control bytes.
    #[error("SOUL.md must be valid UTF-8 text")]
    InvalidEncoding,
    /// No YAML frontmatter block was found.
    #[error("SOUL.md must begin with a `---` YAML frontmatter block")]
    FrontmatterMissing,
    /// The frontmatter is not parseable YAML or violates the shape.
    #[error("invalid SOUL.md frontmatter: {message}")]
    FrontmatterInvalid { message: String },
    /// Frontmatter selects a schema version this build does not support.
    #[error("unsupported identity schema version {found} (supported: {supported})")]
    SchemaUnsupported { found: u32, supported: u32 },
    /// A required field is absent.
    #[error("missing required field `{field}`")]
    MissingField { field: String },
    /// A field is present but fails its value checks.
    #[error("invalid value for `{field}`: {message}")]
    InvalidValue { field: String, message: String },
    /// A field attempts to configure authorization/permissions or another
    /// protected concern. Identity is presentation-only: these are never
    /// silently ignored.
    #[error("inadmissible field `{field}`: identity cannot configure {concern}")]
    ProtectedField { field: String, concern: String },
    /// An avatar path leaves the package directory (traversal or symlink).
    #[error("avatar path escapes the identity package: {path}")]
    PathEscape { path: String },
    /// The declared avatar file does not exist in the package.
    #[error("avatar file `{path}` is missing from the identity package")]
    AvatarMissing { path: String },
    /// The avatar exceeds the size cap.
    #[error("avatar `{path}` is too large: {bytes} bytes (limit {limit})")]
    AvatarTooLarge {
        path: String,
        bytes: usize,
        limit: usize,
    },
    /// The avatar content does not match any supported raster media type.
    #[error("avatar `{path}` is not a supported image (png, jpeg, webp) or the extension lies")]
    UnsupportedMediaType { path: String },
}

impl IdentityError {
    /// Stable machine code for API/log reporting.
    pub fn code(&self) -> DiagnosticCode {
        match self {
            Self::PackageMissing { .. } => DiagnosticCode::PackageMissing,
            Self::OversizedFile { .. } => DiagnosticCode::OversizedFile,
            Self::InvalidEncoding => DiagnosticCode::InvalidEncoding,
            Self::FrontmatterMissing { .. } => DiagnosticCode::FrontmatterMissing,
            Self::FrontmatterInvalid { .. } => DiagnosticCode::FrontmatterInvalid,
            Self::SchemaUnsupported { .. } => DiagnosticCode::SchemaUnsupported,
            Self::MissingField { .. } => DiagnosticCode::MissingField,
            Self::InvalidValue { .. } => DiagnosticCode::InvalidValue,
            Self::ProtectedField { .. } => DiagnosticCode::ProtectedField,
            Self::PathEscape { .. } => DiagnosticCode::PathEscape,
            Self::AvatarMissing { .. } => DiagnosticCode::AvatarMissing,
            Self::AvatarTooLarge { .. } => DiagnosticCode::AvatarTooLarge,
            Self::UnsupportedMediaType { .. } => DiagnosticCode::UnsupportedMedia,
        }
    }

    /// The JSON path of the offending field, when the failure is
    /// field-scoped rather than file-level.
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::MissingField { field } | Self::InvalidValue { field, .. } => Some(field),
            Self::ProtectedField { field, .. } => Some(field),
            _ => None,
        }
    }
}

/// Stable machine code of a validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticCode {
    PackageMissing,
    OversizedFile,
    InvalidEncoding,
    FrontmatterMissing,
    FrontmatterInvalid,
    SchemaUnsupported,
    MissingField,
    InvalidValue,
    ProtectedField,
    PathEscape,
    AvatarMissing,
    AvatarTooLarge,
    UnsupportedMedia,
    /// No identity package was configured for the deployment.
    IdentityUnconfigured,
}

impl DiagnosticCode {
    /// Wire form (stable; part of the `/api/v1/identity` contract).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PackageMissing => "identity.package_missing",
            Self::OversizedFile => "identity.file_too_large",
            Self::InvalidEncoding => "identity.invalid_encoding",
            Self::FrontmatterMissing => "identity.frontmatter_missing",
            Self::FrontmatterInvalid => "identity.frontmatter_invalid",
            Self::SchemaUnsupported => "identity.schema_unsupported",
            Self::MissingField => "identity.field_missing",
            Self::InvalidValue => "identity.field_invalid",
            Self::ProtectedField => "identity.field_protected",
            Self::PathEscape => "identity.path_escape",
            Self::AvatarMissing => "identity.avatar_missing",
            Self::AvatarTooLarge => "identity.avatar_too_large",
            Self::UnsupportedMedia => "identity.avatar_unsupported_media",
            Self::IdentityUnconfigured => "identity.unconfigured",
        }
    }
}

impl std::fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for DiagnosticCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl From<&IdentityError> for Diagnostic {
    fn from(error: &IdentityError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
            field: error.field().map(str::to_owned),
        }
    }
}

/// One validation diagnostic attached to a loaded (or fallback) identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub message: String,
    /// JSON path of the offending field, when scoped (`appearance.avatar`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

impl Diagnostic {
    pub fn new(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            field: None,
        }
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }
}

/// Load outcome of the active identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LoadStatus {
    /// The configured package loaded and validated.
    Active,
    /// A neutral built-in identity stands in for a missing/failed package.
    Fallback,
}

impl LoadStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Fallback => "fallback",
        }
    }
}
