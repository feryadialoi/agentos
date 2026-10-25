//! Avatar assets: media-type sniffing and safe reading.
//!
//! The profile stores only the package-relative avatar path; the loader
//! reads the bytes once, checks the magic bytes against the extension,
//! and leaves the filesystem behind. Nothing absolute crosses the API.

use crate::error::IdentityError;

/// Supported avatar media types (raster images only — SVG is executable
/// markup and is deliberately excluded).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaType {
    Png,
    Jpeg,
    Webp,
}

impl MediaType {
    /// `.png` / `.jpg` / `.jpeg` / `.webp`; case-insensitive.
    pub fn from_extension(path: &str) -> Option<Self> {
        let extension = std::path::Path::new(path)
            .extension()?
            .to_str()?
            .to_ascii_lowercase();
        match extension.as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    /// HTTP `Content-Type` value.
    pub fn as_mime(&self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// HTTP content-encoding hint (`image/webp` vs audio/webp ambiguity
    /// is resolved by the client via content sniffing; mime alone is
    /// standard for images).
    pub fn as_file_extension(&self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

/// The read avatar: bytes + sniffed media type.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AvatarAsset {
    /// Package-relative path the avatar was declared under.
    pub path: String,
    pub media_type: MediaType,
    pub bytes: Vec<u8>,
}

impl AvatarAsset {
    /// HTTP `Content-Length` helper.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }
}

/// Verifies the leading bytes match the declared media type.
pub(crate) fn sniff(media_type: MediaType, bytes: &[u8]) -> bool {
    match media_type {
        MediaType::Png => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        MediaType::Jpeg => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        MediaType::Webp => {
            bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP"
        }
    }
}

/// Reads + validates an avatar inside `package_dir` under `relative_path`.
///
/// Containment is enforced by canonicalization: the avatar *must* resolve
/// inside the canonical package directory, so `../` traversal and
/// out-of-package symlinks both fail with [`IdentityError::PathEscape`],
/// and missing files with [`IdentityError::AvatarMissing`].
pub(crate) fn read_avatar(
    package_dir: &std::path::Path,
    relative: &str,
) -> Result<AvatarAsset, IdentityError> {
    use crate::model::{MAX_AVATAR_BYTES, validate_avatar_path};

    validate_avatar_path(relative).map_err(|message| IdentityError::InvalidValue {
        field: "appearance.avatar".into(),
        message,
    })?;

    let Some(media_type) = MediaType::from_extension(relative) else {
        return Err(IdentityError::UnsupportedMediaType {
            path: relative.to_owned(),
        });
    };

    let root_canonical =
        std::fs::canonicalize(package_dir).map_err(|_| IdentityError::PackageMissing {
            reason: "identity package directory is unavailable".into(),
        })?;
    let candidate = root_canonical.join(relative);

    // Symlink containment: canonicalize the final target; a link pointing
    // outside the package escapes and is refused.
    let resolved = std::fs::canonicalize(&candidate).map_err(|_| IdentityError::AvatarMissing {
        path: relative.to_owned(),
    })?;
    if !resolved.starts_with(&root_canonical) {
        return Err(IdentityError::PathEscape {
            path: relative.to_owned(),
        });
    }
    let metadata = std::fs::metadata(&resolved).map_err(|_| IdentityError::AvatarMissing {
        path: relative.to_owned(),
    })?;
    if !metadata.is_file() {
        return Err(IdentityError::UnsupportedMediaType {
            path: relative.to_owned(),
        });
    }
    if metadata.len() as usize > MAX_AVATAR_BYTES {
        return Err(IdentityError::AvatarTooLarge {
            path: relative.to_owned(),
            bytes: metadata.len() as usize,
            limit: MAX_AVATAR_BYTES,
        });
    }
    let bytes = std::fs::read(&resolved).map_err(|_| IdentityError::AvatarMissing {
        path: relative.to_owned(),
    })?;
    if bytes.is_empty() || !sniff(media_type, &bytes) {
        return Err(IdentityError::UnsupportedMediaType {
            path: relative.to_owned(),
        });
    }
    Ok(AvatarAsset {
        path: relative.to_owned(),
        media_type,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_type_from_extension_is_raster_only() {
        assert_eq!(
            MediaType::from_extension("avatar.png"),
            Some(MediaType::Png)
        );
        assert_eq!(
            MediaType::from_extension("a/b/c.PROFILE.JPG"),
            Some(MediaType::Jpeg)
        );
        assert_eq!(MediaType::from_extension("pic.webp"), Some(MediaType::Webp));
        assert_eq!(MediaType::from_extension("logo.svg"), None);
        assert_eq!(MediaType::from_extension("no-ext"), None);
        assert_eq!(MediaType::from_extension("x.gif"), None);
    }

    #[test]
    fn sniff_checks_magic_bytes() {
        let png_header = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        assert!(sniff(MediaType::Png, &png_header));
        assert!(!sniff(MediaType::Png, b"\xFF\xD8\xFF\xE0"));
        assert!(sniff(MediaType::Jpeg, b"\xFF\xD8\xFF\xE0"));
        assert!(!sniff(MediaType::Jpeg, &png_header));
        let webp = b"RIFF\x00\x00\x00\x00WEBPVP8 ";
        assert!(sniff(MediaType::Webp, webp));
        assert!(!sniff(MediaType::Webp, b"RIFFXXXXWAVE"));
    }
}
