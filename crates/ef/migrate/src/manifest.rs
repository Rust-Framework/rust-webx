//! Checksum sidecar baseline for applied migration scripts.
//!
//! rust-ef 2.14's `__ef_migrations_history` table records only
//! `migration_id` and `product_version`; it stores no script checksum. To
//! detect that an already-applied migration's `up.sql`/`down.sql` changed
//! after the fact, this CLI/library writes a small manifest next to the
//! migration directory when it applies pending migrations. `check` reads the
//! manifest back and compares hashes. The manifest is advisory: a database
//! provisioned outside this CLI has no baseline, so content drift for those
//! migrations is reported as unverifiable rather than flagged.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name of the sidecar manifest, stored beside the migration directories.
pub const MANIFEST_FILE: &str = "webx-migrate.manifest.json";

/// FNV-1a 64-bit hash of a script body, rendered as 16 lowercase hex digits.
///
/// The hash only needs to be stable across runs on the same machine to detect
/// accidental edits; it is not a security digest, so no external hash crate is
/// pulled in.
pub fn hash_script(text: &str) -> String {
    // FNV-1a 64-bit: offset basis 14695981039346656037, prime 1099511628211.
    let mut hash: u64 = 14_695_981_039_346_656_037;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(1_099_511_628_211);
    }
    format!("{hash:016x}")
}

#[derive(Debug, Serialize, Deserialize)]
struct ManifestFile {
    version: u32,
    entries: BTreeMap<String, ChecksumEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChecksumEntry {
    up: String,
    down: String,
}

/// Absolute path to the sidecar manifest for a migration directory.
pub fn manifest_path(dir: &Path) -> PathBuf {
    dir.join(MANIFEST_FILE)
}

/// Reads the baseline checksums for every migration id that has one.
///
/// Returns an empty map when the manifest does not exist (first run against a
/// database provisioned outside this CLI). A corrupt or unreadable manifest
/// is propagated as an I/O error so the caller fails closed instead of
/// guessing.
pub fn read_baseline(dir: &Path) -> std::io::Result<BTreeMap<String, (String, String)>> {
    let path = manifest_path(dir);
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(&path)?;
    let file: ManifestFile = serde_json::from_str(&text).map_err(std::io::Error::other)?;
    Ok(file
        .entries
        .into_iter()
        .map(|(id, entry)| (id, (entry.up, entry.down)))
        .collect())
}

/// Persists the baseline checksums for every local migration id.
pub fn write_baseline(
    dir: &Path,
    entries: &BTreeMap<String, (String, String)>,
) -> std::io::Result<()> {
    let file = ManifestFile {
        version: 1,
        entries: entries
            .iter()
            .map(|(id, (up, down))| {
                (
                    id.clone(),
                    ChecksumEntry {
                        up: up.clone(),
                        down: down.clone(),
                    },
                )
            })
            .collect(),
    };
    let text = serde_json::to_string_pretty(&file).map_err(std::io::Error::other)?;
    fs::write(manifest_path(dir), text)
}
