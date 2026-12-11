//! Content-addressed staging for inline ACP images.
//!
//! The broker's IPC frames are capped at 1 MiB, so decoded images never travel through the socket.
//! The ACP face validates the inline payload, decodes it, and calls [`store_inline_image`]; only the
//! resulting [`ImageRef`] is sent. The broker resolves that reference exclusively inside
//! `<data_dir>/attachments`, re-hashes the bytes, and re-checks the configured limits before an
//! image can reach an LLM request. No caller-supplied path is ever joined into the lookup.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use thiserror::Error;

use crate::llm::ImagePart;
use crate::protocol::ImageRef;
use workbee_core::{ATTACHMENTS_DIR_NAME, is_allowed_image_mime};

/// Age after which a staged attachment is reclaimed at broker startup.
pub const ATTACHMENT_STALE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Failures while staging or resolving an inline image. All variants are safe to log.
#[derive(Debug, Error)]
pub enum AttachmentError {
    /// The MIME type is outside the fixed allowlist.
    #[error("image MIME type is not allowed: {0}")]
    UnsupportedMime(String),
    /// An empty payload cannot be an image.
    #[error("image payload is empty")]
    EmptyImage,
    /// The decoded payload exceeded a caller-supplied ceiling.
    #[error("image is {actual} bytes, exceeding the {limit}-byte limit")]
    TooLarge {
        /// Observed decoded size.
        actual: usize,
        /// Ceiling that rejected it.
        limit: usize,
    },
    /// The reference was not a lowercase 64-character hex digest.
    #[error("image reference has an invalid sha256 digest")]
    InvalidDigest,
    /// The staged bytes no longer match their content address.
    #[error("image attachment sha256 mismatch")]
    DigestMismatch,
    /// The reference's declared byte count did not match the staged bytes.
    #[error("image attachment byte count mismatch")]
    SizeMismatch,
    /// The attachment path was not a regular owned file.
    #[error("image attachment is not a regular file")]
    NotAFile,
    /// Filesystem failure while staging or reading an attachment.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path involved in the failure.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
}

/// Returns `<data_dir>/attachments`.
pub fn attachments_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(ATTACHMENTS_DIR_NAME)
}

/// Maps an accepted MIME type to the staged filename extension.
fn extension_for_mime(mime: &str) -> Option<&'static str> {
    if mime.eq_ignore_ascii_case("image/png") {
        Some("png")
    } else if mime.eq_ignore_ascii_case("image/jpeg") {
        Some("jpg")
    } else if mime.eq_ignore_ascii_case("image/webp") {
        Some("webp")
    } else if mime.eq_ignore_ascii_case("image/gif") {
        Some("gif")
    } else {
        None
    }
}

/// Returns the lowercase SHA-256 hex digest of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;

    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        hex.push(char::from_digit((byte >> 4) as u32, 16).expect("nibble"));
        hex.push(char::from_digit((byte & 0x0f) as u32, 16).expect("nibble"));
    }
    hex
}

fn is_lowercase_hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn io_error(path: &Path, source: io::Error) -> AttachmentError {
    AttachmentError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn attachment_path(data_dir: &Path, sha256: &str, mime: &str) -> Result<PathBuf, AttachmentError> {
    if !is_lowercase_hex_digest(sha256) {
        return Err(AttachmentError::InvalidDigest);
    }
    let extension = extension_for_mime(mime)
        .ok_or_else(|| AttachmentError::UnsupportedMime(mime.to_string()))?;
    Ok(attachments_dir(data_dir).join(format!("{sha256}.{extension}")))
}

fn prepare_dir(dir: &Path) -> Result<(), AttachmentError> {
    fs::create_dir_all(dir).map_err(|source| io_error(dir, source))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|source| io_error(dir, source))?;
    }
    Ok(())
}

fn is_owned_regular_file(path: &Path) -> Result<bool, AttachmentError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    Ok(metadata.file_type().is_file())
}

/// Stages one already-decoded inline image under `data_dir/attachments`.
///
/// A matching digest is reused as-is. New bytes are written to a private temporary file first and
/// renamed into place, so a reader never sees a partially written attachment.
pub fn store_inline_image(
    data_dir: &Path,
    mime: &str,
    bytes: &[u8],
) -> Result<ImageRef, AttachmentError> {
    let mime = mime.trim();
    if !is_allowed_image_mime(mime) {
        return Err(AttachmentError::UnsupportedMime(mime.to_string()));
    }
    if bytes.is_empty() {
        return Err(AttachmentError::EmptyImage);
    }
    let sha256 = sha256_hex(bytes);
    let path = attachment_path(data_dir, &sha256, mime)?;
    let root = attachments_dir(data_dir);
    prepare_dir(&root)?;

    if path.exists() {
        if !is_owned_regular_file(&path)? {
            return Err(AttachmentError::NotAFile);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|source| io_error(&path, source))?;
        }
        return Ok(ImageRef {
            sha256,
            mime: mime.to_ascii_lowercase(),
            bytes: bytes.len(),
        });
    }

    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = root.join(format!(".{sha256}.{}.{counter}.tmp", std::process::id()));
    let result = write_staged(&temp, bytes).and_then(|()| match fs::rename(&temp, &path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(source) => Err(io_error(&temp, source)),
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    if !is_owned_regular_file(&path)? {
        return Err(AttachmentError::NotAFile);
    }
    Ok(ImageRef {
        sha256,
        mime: mime.to_ascii_lowercase(),
        bytes: bytes.len(),
    })
}

#[cfg(unix)]
fn write_staged(path: &Path, bytes: &[u8]) -> Result<(), AttachmentError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|source| io_error(path, source))?;
    file.write_all(bytes)
        .map_err(|source| io_error(path, source))?;
    file.sync_all().map_err(|source| io_error(path, source))
}

#[cfg(not(unix))]
fn write_staged(path: &Path, bytes: &[u8]) -> Result<(), AttachmentError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| io_error(path, source))?;
    file.write_all(bytes)
        .map_err(|source| io_error(path, source))?;
    file.sync_all().map_err(|source| io_error(path, source))
}

/// Reads and revalidates one staged image. This is the only bridge from an IPC [`ImageRef`] to
/// bytes an LLM request may use.
pub fn read_image(
    data_dir: &Path,
    reference: &ImageRef,
    max_bytes: usize,
) -> Result<ImagePart, AttachmentError> {
    let path = attachment_path(data_dir, &reference.sha256, &reference.mime)?;
    if !is_allowed_image_mime(&reference.mime) || reference.bytes == 0 {
        return Err(AttachmentError::UnsupportedMime(reference.mime.clone()));
    }
    if reference.bytes > max_bytes {
        return Err(AttachmentError::TooLarge {
            actual: reference.bytes,
            limit: max_bytes,
        });
    }
    if !is_owned_regular_file(&path)? {
        return Err(AttachmentError::NotAFile);
    }
    let bytes = fs::read(&path).map_err(|source| io_error(&path, source))?;
    if bytes.is_empty() {
        return Err(AttachmentError::EmptyImage);
    }
    if bytes.len() > max_bytes {
        return Err(AttachmentError::TooLarge {
            actual: bytes.len(),
            limit: max_bytes,
        });
    }
    if bytes.len() != reference.bytes {
        return Err(AttachmentError::SizeMismatch);
    }
    let actual = sha256_hex(&bytes);
    if actual != reference.sha256 {
        return Err(AttachmentError::DigestMismatch);
    }
    Ok(ImagePart {
        mime: reference.mime.to_ascii_lowercase(),
        bytes,
        sha256: actual,
    })
}

/// Reclaims staged attachments older than [`ATTACHMENT_STALE_TTL`].
///
/// Runs once at broker startup while the single-instance lock is held. Symlinks are unlinked
/// without following them, and unexpected directories are left alone.
pub fn gc_stale(data_dir: &Path) -> usize {
    gc_stale_at(data_dir, SystemTime::now())
}

fn gc_stale_at(data_dir: &Path, now: SystemTime) -> usize {
    let root = attachments_dir(data_dir);
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() && !metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > ATTACHMENT_STALE_TTL && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_modified(path: &Path, when: SystemTime) {
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open");
        file.set_times(fs::FileTimes::new().set_modified(when))
            .expect("set modified");
    }

    #[test]
    fn store_then_read_round_trips_by_content_address() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        let reference = store_inline_image(tmp.path(), "image/png", bytes).expect("store");
        assert_eq!(reference.bytes, bytes.len());
        assert_eq!(reference.mime, "image/png");
        assert_eq!(reference.sha256.len(), 64);
        let path = attachments_dir(tmp.path()).join(format!("{}.png", reference.sha256));
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = fs::metadata(attachments_dir(tmp.path()))
                .expect("dir metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        let image = read_image(tmp.path(), &reference, 1024).expect("read");
        assert_eq!(image.bytes, bytes);
        assert_eq!(image.sha256, reference.sha256);
        assert!(image.summary().starts_with("[image: image/png, "));
    }

    #[test]
    fn identical_bytes_reuse_the_same_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = store_inline_image(tmp.path(), "image/png", b"same").expect("first");
        let second = store_inline_image(tmp.path(), "IMAGE/PNG", b"same").expect("second");
        assert_eq!(first.sha256, second.sha256);
        assert_eq!(second.mime, "image/png");
        assert_eq!(
            fs::read_dir(attachments_dir(tmp.path()))
                .expect("read")
                .count(),
            1
        );
    }

    #[test]
    fn read_rejects_tampered_digest_mime_and_size() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let reference = store_inline_image(tmp.path(), "image/webp", b"payload").expect("store");
        let mut wrong = reference.clone();
        wrong.sha256 = "0".repeat(64);
        assert!(matches!(
            read_image(tmp.path(), &wrong, 1024),
            Err(AttachmentError::NotAFile | AttachmentError::Io { .. })
        ));
        let mut traversal = reference.clone();
        traversal.sha256 = "../etc/passwd".to_string();
        assert!(matches!(
            read_image(tmp.path(), &traversal, 1024),
            Err(AttachmentError::InvalidDigest)
        ));
        let mut mime = reference.clone();
        mime.mime = "image/svg+xml".to_string();
        assert!(matches!(
            read_image(tmp.path(), &mime, 1024),
            Err(AttachmentError::UnsupportedMime(_))
        ));
        assert!(matches!(
            read_image(tmp.path(), &reference, 4),
            Err(AttachmentError::TooLarge { .. })
        ));
        let path = attachments_dir(tmp.path()).join(format!("{}.webp", reference.sha256));
        fs::write(&path, b"altered").expect("tamper");
        assert!(matches!(
            read_image(tmp.path(), &reference, 1024),
            Err(AttachmentError::DigestMismatch | AttachmentError::SizeMismatch)
        ));
    }

    #[test]
    fn store_rejects_unsupported_mime_and_empty_payload() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(
            store_inline_image(tmp.path(), "image/svg+xml", b"x"),
            Err(AttachmentError::UnsupportedMime(_))
        ));
        assert!(matches!(
            store_inline_image(tmp.path(), "image/png", b""),
            Err(AttachmentError::EmptyImage)
        ));
    }

    #[test]
    fn gc_removes_only_stale_files_and_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = attachments_dir(tmp.path());
        fs::create_dir_all(&root).expect("mkdir");
        let stale = root.join("stale.png");
        let fresh = root.join("fresh.png");
        let link = root.join("link.png");
        fs::write(&stale, b"old").expect("stale");
        fs::write(&fresh, b"new").expect("fresh");
        std::os::unix::fs::symlink("fresh.png", &link).expect("symlink");
        let old = SystemTime::now() - ATTACHMENT_STALE_TTL - Duration::from_secs(60);
        set_modified(&stale, old);
        assert_eq!(gc_stale_at(tmp.path(), SystemTime::now()), 1);
        assert!(!stale.exists());
        assert!(fresh.is_file());
        assert!(
            fs::symlink_metadata(&link).is_ok(),
            "symlink itself is untouched"
        );
    }
}
