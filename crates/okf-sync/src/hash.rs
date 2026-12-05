// SPDX-License-Identifier: AGPL-3.0-only
//! BLAKE3 content hashing helpers.
//!
//! Both helpers produce the same lowercase hexadecimal digest for the same
//! content, so a document hashed from memory (for example, content already
//! loaded by the extension) compares directly against one hashed from disk.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::SyncError;

/// Hash in-memory content, returning the lowercase hexadecimal BLAKE3 digest.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Stream a regular file through BLAKE3 with an optional byte cap, rejecting
/// symlinks, FIFOs, and concurrent inode swaps without leaving the opened file
/// descriptor unbounded.
///
/// Returns `(lowercase_hex_digest, actual_bytes_read)`.
///
/// # Errors
///
/// Returns [`SyncError::Read`] on I/O, symlink, or non-regular-file errors,
/// and [`SyncError::FileTooLarge`] when the read exceeds `max_bytes`.
pub fn hash_file_bounded(path: &Path, max_bytes: Option<u64>) -> Result<(String, u64), SyncError> {
    let read_error = |source| SyncError::Read {
        path: path.to_path_buf(),
        source,
    };
    let lstat = std::fs::symlink_metadata(path).map_err(read_error)?;
    if lstat.file_type().is_symlink() || !lstat.file_type().is_file() {
        return Err(read_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        )));
    }
    let file = File::open(path).map_err(read_error)?;
    let fstat = file.metadata().map_err(read_error)?;
    if !fstat.file_type().is_file() {
        return Err(read_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "opened target is not a regular file",
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lstat.dev() != fstat.dev() || lstat.ino() != fstat.ino() {
            return Err(read_error(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file identity changed while opening",
            )));
        }
    }
    if let Some(limit) = max_bytes
        && fstat.len() > limit
    {
        return Err(SyncError::FileTooLarge {
            path: path.to_path_buf(),
            size_bytes: fstat.len(),
            limit_bytes: limit,
        });
    }
    let mut hasher = blake3::Hasher::new();
    let mut total: u64 = 0;
    let mut reader: Box<dyn Read> = match max_bytes {
        Some(limit) => Box::new(file.take(limit.saturating_add(1))),
        None => Box::new(file),
    };
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(read_error)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if let Some(limit) = max_bytes
            && total > limit
        {
            return Err(SyncError::FileTooLarge {
                path: path.to_path_buf(),
                size_bytes: total,
                limit_bytes: limit,
            });
        }
        hasher.update(&buf[..n]);
    }
    Ok((hasher.finalize().to_hex().to_string(), total))
}

/// Stream a file through BLAKE3 without loading it entirely into memory,
/// returning the lowercase hexadecimal digest.
///
/// # Errors
///
/// Returns [`SyncError::Read`] when the file cannot be opened or read.
pub fn hash_file(path: &Path) -> Result<String, SyncError> {
    let read_error = |source| SyncError::Read {
        path: path.to_path_buf(),
        source,
    };
    let file = File::open(path).map_err(read_error)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file).map_err(read_error)?;
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    /// The well-known BLAKE3 digest of the empty input.
    const EMPTY_BLAKE3: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

    #[test]
    fn hash_bytes_returns_the_lowercase_hex_blake3_digest() {
        let digest = hash_bytes(b"");

        assert_eq!(digest, EMPTY_BLAKE3);
    }

    #[test]
    fn hash_file_matches_hash_bytes_for_the_same_content() {
        let root = TempDir::new().unwrap();
        let path = root.path().join("concept.md");
        fs::write(&path, b"# Concept\n").unwrap();

        let from_disk = hash_file(&path).unwrap();

        assert_eq!(from_disk, hash_bytes(b"# Concept\n"));
        assert_eq!(from_disk.len(), 64);
    }

    #[test]
    fn hash_file_on_a_missing_path_is_a_read_error() {
        let root = TempDir::new().unwrap();
        let missing = root.path().join("does-not-exist.md");

        let result = hash_file(&missing);

        assert!(matches!(
            result,
            Err(SyncError::Read { path, .. }) if path == missing
        ));
    }
}
