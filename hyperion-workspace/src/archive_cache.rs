// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! On-disk cache of data derived from exact archive generations.
//!
//! Indexing a dependency JAR and summarizing its bytecode are pure functions of
//! the archive bytes, yet both used to run again for every JAR on every server
//! start. An entry here records the [`ArchiveFileVersion`] of each archive it
//! was derived from and is returned only while all of them are unchanged, so a
//! replaced, rewritten, or touched archive is analyzed again.
//!
//! The cache is an accelerator only: every failure to read or write it is
//! reported as a miss, and callers then derive the data from the archive.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::ArchiveFileVersion;

/// Largest entry read back or written.
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_HEADER_BYTES: u64 = 64 * 1024;
/// Entries for upgraded or deleted dependencies are never looked up again, so
/// the oldest ones are dropped once the directory outgrows this size.
const MAX_DIRECTORY_BYTES: u64 = 1024 * 1024 * 1024;
const ENTRY_EXTENSION: &str = "bin";

static PROCESS_CACHE: OnceLock<ArchiveCache> = OnceLock::new();

/// One archive an entry was derived from.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveCacheInput<'a> {
    pub path: &'a Path,
    pub version: ArchiveFileVersion,
}

/// What an entry holds and which revision of its encoding and derivation it
/// was written by.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveCacheKind {
    pub name: &'static str,
    /// Increase when the encoding, or the analysis that produces it, changes.
    pub format: u32,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct EntryHeader {
    /// A release may change what is derived without changing its encoding.
    producer: String,
    kind: String,
    format: u32,
    paths: Vec<PathBuf>,
    versions: Vec<ArchiveFileVersion>,
}

impl EntryHeader {
    fn new(kind: ArchiveCacheKind, inputs: &[ArchiveCacheInput<'_>]) -> Self {
        Self {
            producer: env!("CARGO_PKG_VERSION").to_string(),
            kind: kind.name.to_string(),
            format: kind.format,
            paths: inputs.iter().map(|input| input.path.into()).collect(),
            versions: inputs.iter().map(|input| input.version).collect(),
        }
    }
}

/// Directory of entries derived from archives.
#[derive(Debug)]
pub struct ArchiveCache {
    directory: PathBuf,
    trimmed: OnceLock<()>,
}

impl ArchiveCache {
    #[must_use]
    pub const fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            trimmed: OnceLock::new(),
        }
    }

    /// Make `directory` the cache used by this process.
    ///
    /// Nothing is cached until a program opts in, which keeps library users and
    /// tests from reading or writing the user's cache. The first call wins.
    pub fn install_for_process(directory: PathBuf) {
        let _ = PROCESS_CACHE.set(Self::new(directory));
    }

    /// The cache selected by [`Self::install_for_process`], if any.
    #[must_use]
    pub fn for_process() -> Option<&'static Self> {
        PROCESS_CACHE.get()
    }

    /// Return the value stored for exactly these archive generations.
    pub fn load<T: for<'de> Deserialize<'de>>(
        &self,
        kind: ArchiveCacheKind,
        inputs: &[ArchiveCacheInput<'_>],
    ) -> Option<T> {
        let payload = self.load_payload(kind, inputs)?;
        match bincode::deserialize(&payload) {
            Ok(value) => Some(value),
            Err(error) => {
                debug!("Ignoring undecodable {} cache entry: {error}", kind.name);
                None
            }
        }
    }

    /// Store `value` for these archive generations, replacing any entry for an
    /// earlier generation of the same archives.
    pub fn store<T: Serialize>(
        &self,
        kind: ArchiveCacheKind,
        inputs: &[ArchiveCacheInput<'_>],
        value: &T,
    ) {
        if let Err(error) = self.try_store(kind, inputs, value) {
            debug!("Failed to write {} cache entry: {error}", kind.name);
        }
    }

    fn entry_path(&self, kind: ArchiveCacheKind, inputs: &[ArchiveCacheInput<'_>]) -> PathBuf {
        let mut hasher = Sha256::new();
        for part in std::iter::once(kind.name.as_bytes()).chain(
            inputs
                .iter()
                .map(|input| input.path.as_os_str().as_encoded_bytes()),
        ) {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        self.directory
            .join(hex::encode(hasher.finalize()))
            .with_extension(ENTRY_EXTENSION)
    }

    fn load_payload(
        &self,
        kind: ArchiveCacheKind,
        inputs: &[ArchiveCacheInput<'_>],
    ) -> Option<Vec<u8>> {
        let mut file = File::open(self.entry_path(kind, inputs)).ok()?;
        let length = file.metadata().ok()?.len();
        if length > MAX_ENTRY_BYTES {
            return None;
        }

        let mut prefix = [0_u8; 8];
        file.read_exact(&mut prefix).ok()?;
        let header_bytes = u64::from_le_bytes(prefix);
        if header_bytes > MAX_HEADER_BYTES {
            return None;
        }
        let mut header = Vec::new();
        Read::by_ref(&mut file)
            .take(header_bytes)
            .read_to_end(&mut header)
            .ok()?;
        // Comparing encoded headers also rejects a truncated or foreign one.
        if header != bincode::serialize(&EntryHeader::new(kind, inputs)).ok()? {
            return None;
        }

        let mut digest = [0_u8; 32];
        file.read_exact(&mut digest).ok()?;
        let mut payload = Vec::with_capacity(usize::try_from(length).ok()?);
        file.take(MAX_ENTRY_BYTES).read_to_end(&mut payload).ok()?;
        (<[u8; 32]>::from(Sha256::digest(&payload)) == digest).then_some(payload)
    }

    fn try_store<T: Serialize>(
        &self,
        kind: ArchiveCacheKind,
        inputs: &[ArchiveCacheInput<'_>],
        value: &T,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let header = bincode::serialize(&EntryHeader::new(kind, inputs))?;
        let payload = bincode::serialize(value)?;
        let total = 8 + header.len() as u64 + 32 + payload.len() as u64;
        if header.len() as u64 > MAX_HEADER_BYTES || total > MAX_ENTRY_BYTES {
            return Err(format!("entry of {total} bytes exceeds the limit").into());
        }

        std::fs::create_dir_all(&self.directory)?;
        self.trimmed.get_or_init(|| self.trim(MAX_DIRECTORY_BYTES));
        // Concurrent servers may write the same entry. Each publishes a
        // complete file by rename, so readers never observe a partial one.
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        file.write_all(&(header.len() as u64).to_le_bytes())?;
        file.write_all(&header)?;
        file.write_all(&Sha256::digest(&payload))?;
        file.write_all(&payload)?;
        file.persist(self.entry_path(kind, inputs))?;
        Ok(())
    }

    /// Delete the least recently written files until at most `maximum` bytes remain.
    fn trim(&self, maximum: u64) {
        let Ok(directory) = std::fs::read_dir(&self.directory) else {
            return;
        };
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = directory
            .flatten()
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                (metadata.is_file()
                    && entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == ENTRY_EXTENSION))
                .then(|| Some((metadata.modified().ok()?, metadata.len(), entry.path())))
                .flatten()
            })
            .collect();
        let mut total: u64 = entries.iter().map(|(_, bytes, _)| bytes).sum();
        entries.sort_unstable();
        for (_, bytes, path) in entries {
            if total <= maximum {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= bytes;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: ArchiveCacheKind = ArchiveCacheKind {
        name: "test",
        format: 1,
    };

    fn input(path: &Path) -> ArchiveCacheInput<'_> {
        ArchiveCacheInput {
            path,
            version: ArchiveFileVersion::capture(path, 1024).unwrap(),
        }
    }

    fn cache_and_archive() -> (tempfile::TempDir, ArchiveCache, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("library.jar");
        std::fs::write(&archive, b"generation one").unwrap();
        let cache = ArchiveCache::new(temp.path().join("cache"));
        (temp, cache, archive)
    }

    #[test]
    fn a_stored_value_is_returned_for_the_same_archive_generation() {
        let (_temp, cache, archive) = cache_and_archive();
        let inputs = [input(&archive)];
        assert_eq!(cache.load::<Vec<String>>(KIND, &inputs), None);

        cache.store(KIND, &inputs, &vec!["derived".to_string()]);

        assert_eq!(
            cache.load::<Vec<String>>(KIND, &inputs),
            Some(vec!["derived".to_string()])
        );
    }

    #[test]
    fn replacing_an_archive_retires_its_entry() {
        let (temp, cache, archive) = cache_and_archive();
        cache.store(KIND, &[input(&archive)], &1_u32);

        // Same path, same length: only the file generation differs.
        let replacement = temp.path().join("replacement.jar");
        std::fs::write(&replacement, b"generation two").unwrap();
        std::fs::rename(&replacement, &archive).unwrap();

        assert_eq!(cache.load::<u32>(KIND, &[input(&archive)]), None);
    }

    #[test]
    fn kind_format_and_archive_set_are_part_of_the_identity() {
        let (temp, cache, archive) = cache_and_archive();
        let javadoc = temp.path().join("library-javadoc.jar");
        std::fs::write(&javadoc, b"documentation").unwrap();
        cache.store(KIND, &[input(&archive)], &1_u32);

        let other_kind = ArchiveCacheKind {
            name: "other",
            ..KIND
        };
        let other_format = ArchiveCacheKind { format: 2, ..KIND };
        assert_eq!(cache.load::<u32>(other_kind, &[input(&archive)]), None);
        assert_eq!(cache.load::<u32>(other_format, &[input(&archive)]), None);
        assert_eq!(
            cache.load::<u32>(KIND, &[input(&archive), input(&javadoc)]),
            None
        );
        assert_eq!(cache.load::<u32>(KIND, &[input(&archive)]), Some(1));
    }

    #[test]
    fn a_damaged_entry_is_a_miss() {
        let (_temp, cache, archive) = cache_and_archive();
        let inputs = [input(&archive)];
        cache.store(KIND, &inputs, &7_u32);
        let entry = cache.entry_path(KIND, &inputs);
        let intact = std::fs::read(&entry).unwrap();

        let mut flipped = intact.clone();
        *flipped.last_mut().unwrap() ^= 1;
        std::fs::write(&entry, flipped).unwrap();
        assert_eq!(cache.load::<u32>(KIND, &inputs), None);

        for length in [0, 4, 20, intact.len() - 1] {
            std::fs::write(&entry, &intact[..length]).unwrap();
            assert_eq!(cache.load::<u32>(KIND, &inputs), None, "{length} bytes");
        }
    }

    #[test]
    fn trimming_drops_the_oldest_entries_first() {
        let (temp, cache, archive) = cache_and_archive();
        let second = temp.path().join("second.jar");
        std::fs::write(&second, b"second").unwrap();
        cache.store(KIND, &[input(&archive)], &1_u32);
        cache.store(KIND, &[input(&second)], &2_u32);
        let newest = cache.entry_path(KIND, &[input(&second)]);
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(cache.entry_path(KIND, &[input(&archive)]))
            .unwrap()
            .set_modified(old)
            .unwrap();

        cache.trim(std::fs::metadata(newest).unwrap().len());

        assert_eq!(cache.load::<u32>(KIND, &[input(&archive)]), None);
        assert_eq!(cache.load::<u32>(KIND, &[input(&second)]), Some(2));
    }
}
