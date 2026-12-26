//! Secret storage: resolve credentials without putting them in config files.
//!
//! A provider key, webhook token or upstream password belongs in an environment
//! variable, a mounted file or a KMS-backed store —not in `appsettings.json`
//! and not in a `Debug` log line. This module defines the port and two small
//! implementations:
//!
//! * [`EnvSecretStore`] reads the environment (container secrets, local dev);
//! * [`FileSecretStore`] reads one file per secret under a directory (Docker /
//!   Kubernetes secret mounts), rejecting traversal, symlinks, empty files and
//!   group/world-readable files on Unix; its [`ISecretWriter`] implementation
//!   writes atomically (exclusive create / temp file + fsync + rename);
//! * [`ChainSecretStore`] tries several stores in order.
//!
//! [`SecretValue`] is not `Debug`-printable (the redacted form is used instead)
//! and zeroizes its buffer on drop. Production envelope encryption / KMS and key
//! rotation implement [`ISecretStore`] without changing callers.
//!
//! [`SecretFile`] bootstraps a raw key-material file: load an existing `0600`
//! file, or generate a CSPRNG key on first boot; [`SecretMaterial`] wraps that
//! material with the same redacted/zeroized discipline as [`SecretValue`].
//!
//! ```ignore
//! let secret = store.get("OPENAI_API_KEY").await?;
//! let provider = OpenAiProvider::new("openai", client, secret);
//! ```

use async_trait::async_trait;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

/// Secret lookup failure. Details stay server-side (they may contain paths).
///
/// # Error mapping
///
/// `?` works in any function returning [`crate::error::Error`] (a handler, a
/// hosted service): the [`From`] implementation below maps `NotFound` to a
/// hidden 500 and `Unavailable` to a retryable 503. The secret **name** and the
/// store's reason are logged for the operator and never placed in the returned
/// error, whose `Display`/`public_detail()` may end up in a response. The
/// secret **value** is never logged by this crate.
#[derive(Debug, Error)]
pub enum SecretError {
    /// The store does not have a secret with this name.
    #[error("secret `{0}` not found")]
    NotFound(String),
    /// The store exists but could not return the secret.
    #[error("secret `{name}` unavailable: {detail}")]
    Unavailable {
        /// Requested secret name.
        name: String,
        /// Operator-facing reason (never the secret itself).
        detail: String,
    },
}

impl SecretError {
    /// Whether the failure means "try the next store in a chain".
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }
}

/// Client-facing detail for a transient secret-store failure.
///
/// Fixed on purpose: neither the secret name nor the store's reason may appear
/// in a response. Retrying the request can succeed once the store recovers,
/// which is why the mapped status is 503.
const SECRET_UNAVAILABLE_DETAIL: &str = "secret resolution is temporarily unavailable; retry later";

/// Convert a secret failure into the framework error type.
///
/// * `NotFound` means the deployment is missing a secret (a key that was never
///   provisioned, an empty file): a server-side defect, so 500 with no public
///   detail. `NotFound` also drives chain fall-through, so only the last error
///   usually reaches a handler.
/// * `Unavailable` means the store could not answer right now: 503 with a
///   fixed, retryable detail.
///
/// The secret name and the store reason are logged here (operator diagnostics)
/// and intentionally left out of the value returned to the caller.
impl From<SecretError> for crate::error::Error {
    fn from(error: SecretError) -> Self {
        match error {
            SecretError::NotFound(name) => {
                tracing::error!(secret = %name, "secret lookup failed: not found");
                crate::error::Error::internal("secret is not available".to_string())
            }
            SecretError::Unavailable { name, detail } => {
                tracing::error!(secret = %name, reason = %detail, "secret store is unavailable");
                crate::error::Error::status(503, SECRET_UNAVAILABLE_DETAIL.to_string())
            }
        }
    }
}

/// A secret value that is redacted in `Debug` and zeroized on drop.
///
/// There is deliberately no `Clone`: cloning a secret multiplies the copies
/// that must be zeroized. Share it through an `Arc` when several callers need
/// the same value.
pub struct SecretValue(String);

impl SecretValue {
    /// Wrap a secret string.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the secret (use it at the call site; do not log it).
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the secret is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl From<String> for SecretValue {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for SecretValue {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// Bootstrap-derived key material: redacted in `Debug`, zeroized on drop, and
/// deliberately not `Clone` (cloning a secret multiplies the buffers that must
/// be wiped).
///
/// Share it through an `Arc` when several callers need the same material; hand
/// the raw buffer to a consumer via [`Self::into_zeroizing`] only at the point
/// of use.
pub struct SecretMaterial(Zeroizing<Vec<u8>>);

impl SecretMaterial {
    /// Borrow the raw material; use it at the call site, never log it.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    /// Consume the wrapper and hand out the zeroizing buffer to the caller.
    pub fn into_zeroizing(self) -> Zeroizing<Vec<u8>> {
        self.0
    }
}

impl fmt::Debug for SecretMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretMaterial(<redacted>)")
    }
}

/// Bootstrap a raw key-material file: load an existing `0600` file, or generate
/// a fresh CSPRNG key and persist it atomically on first boot.
///
/// An existing file that is a symlink, loose-permissioned, or the wrong length
/// is rejected and **never overwritten**. The failure detail carries the path
/// and the system error only — never the material.
pub struct SecretFile;

impl SecretFile {
    /// Minimum accepted material length: below this the key is too short to be
    /// a bootstrap key (defends against a misconfigured short secret).
    pub const MIN_LEN: usize = 16;

    /// Load `path`, generating a fresh `expected_len`-byte CSPRNG key and
    /// persisting it atomically when the file is absent.
    ///
    /// The existing file must be a regular file (not a symlink), have Unix
    /// permissions `0600`, and be exactly `expected_len` bytes; a loose-perms,
    /// truncated, empty or symlinked existing file is rejected with
    /// `Unavailable` and is never overwritten. A missing parent directory is
    /// created `0700`. `expected_len` below [`Self::MIN_LEN`] is rejected.
    ///
    /// Concurrent bootstraps: if another process creates the file first, the
    /// loser reads it back and validates it instead of retrying the write.
    pub fn load_or_create(path: &Path, expected_len: usize) -> Result<SecretMaterial, SecretError> {
        if expected_len < Self::MIN_LEN {
            return Err(bootstrap_error(
                path,
                format!(
                    "key material length must be at least {} bytes",
                    Self::MIN_LEN
                ),
            ));
        }
        ensure_parent_dir(path)?;
        match Self::load_existing(path, expected_len) {
            Ok(material) => Ok(material),
            Err(SecretError::NotFound(_)) => generate_and_persist(path, expected_len),
            Err(error) => Err(error),
        }
    }

    /// Read-only load of an existing key file.
    ///
    /// Missing file → `NotFound`; present-but-invalid (symlink, loose perms,
    /// wrong length) → `Unavailable`, and the file is never modified.
    pub fn load_existing(path: &Path, expected_len: usize) -> Result<SecretMaterial, SecretError> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SecretError::NotFound(path.display().to_string()));
            }
            Err(error) => return Err(bootstrap_error(path, format!("cannot stat: {error}"))),
        };
        if meta.file_type().is_symlink() {
            return Err(bootstrap_error(path, "key file must not be a symlink"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(bootstrap_error(path, "key file permissions must be 0600"));
            }
        }

        // Open race-free: O_NOFOLLOW on Unix; the opened handle is fstat-checked
        // below, so a swap after metadata cannot escape the permission check.
        #[cfg(unix)]
        let open_result = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
        };
        #[cfg(not(unix))]
        let open_result = std::fs::File::open(path);

        let mut file =
            open_result.map_err(|error| bootstrap_error(path, format!("cannot open: {error}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match file.metadata() {
                Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
                    return Err(bootstrap_error(path, "key file permissions must be 0600"));
                }
                Err(error) => return Err(bootstrap_error(path, format!("cannot stat: {error}"))),
                _ => {}
            }
        }

        let mut raw = Vec::new();
        file.read_to_end(&mut raw)
            .map_err(|error| bootstrap_error(path, format!("cannot read: {error}")))?;
        if raw.len() != expected_len {
            raw.zeroize();
            return Err(bootstrap_error(
                path,
                format!("key file is {} bytes, expected {expected_len}", raw.len()),
            ));
        }
        Ok(SecretMaterial(Zeroizing::new(raw)))
    }
}

/// Generate CSPRNG material and persist it exclusively; on a concurrent-create
/// race, read the existing file back instead of overwriting it.
fn generate_and_persist(path: &Path, expected_len: usize) -> Result<SecretMaterial, SecretError> {
    // Hold the material in a zeroizing buffer from the start: every failure
    // path drops it wiped, and the success path hands the buffer over without a
    // second copy.
    let mut buf: Zeroizing<Vec<u8>> = Zeroizing::new(vec![0u8; expected_len]);
    getrandom::fill(&mut buf[..])
        .map_err(|error| bootstrap_error(path, format!("CSPRNG failed: {error}")))?;

    match write_material_file(path, &buf[..]) {
        Ok(()) => Ok(SecretMaterial(buf)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            SecretFile::load_existing(path, expected_len)
        }
        Err(error) => Err(bootstrap_error(path, format!("cannot write: {error}"))),
    }
}

/// Create the key file with `O_CREAT|O_EXCL` (Unix) / `create_new` (Windows),
/// mode `0600`, fsynced before returning.
fn write_material_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Recursively create `dir` with mode `0700` at creation time on Unix (no
/// umask window between mkdir and chmod); platforms without Unix mode bits
/// keep the default directory permissions.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Create `path`'s parent directory `0700` if it is missing.
fn ensure_parent_dir(path: &Path) -> Result<(), SecretError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    match std::fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(bootstrap_error(path, "parent is not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_dir(parent)
                .map_err(|error| bootstrap_error(path, format!("cannot create parent: {error}")))?;
            Ok(())
        }
        Err(error) => Err(bootstrap_error(
            path,
            format!("cannot stat parent: {error}"),
        )),
    }
}

/// Bootstrap failure carrying the file path as the diagnostic name.
fn bootstrap_error(path: &Path, detail: impl Into<String>) -> SecretError {
    SecretError::Unavailable {
        name: path.display().to_string(),
        detail: detail.into(),
    }
}

/// A reference to a secret by name (and optional version).
///
/// Store this in provider configuration instead of the plaintext; rotating the
/// secret means publishing a new version, not editing every config row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    name: String,
    version: Option<String>,
}

impl SecretRef {
    /// A reference to the latest version of `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: None,
        }
    }

    /// Pin a specific version.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// The secret name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The pinned version, if any.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

/// Resolve a secret by name.
///
/// The port is async so a KMS/Vault implementation can do network I/O; the
/// built-in env/file stores complete without awaiting anything.
#[async_trait]
pub trait ISecretStore: Send + Sync {
    /// Fetch `name`; `NotFound` lets a chain fall through to the next store.
    async fn get(&self, name: &str) -> Result<SecretValue, SecretError>;
}

/// Secret write port, kept separate from the read-only [`ISecretStore`] (ISP):
/// KMS/Vault adapters that expose reads need not implement writes, and a
/// read-only store can be handed out without a write capability.
///
/// Implementations must write atomically, never follow a symlink, and keep any
/// secret value out of error details.
#[async_trait]
pub trait ISecretWriter: Send + Sync {
    /// Atomically write `value` only when `name` is absent.
    ///
    /// Returns `Ok(true)` when this call created the secret, `Ok(false)` when
    /// it already existed and was left untouched. Under concurrency only one
    /// caller reports `true`; the losing call leaves the existing value alone.
    async fn put_if_absent(&self, name: &str, value: SecretValue) -> Result<bool, SecretError>;

    /// Atomically replace `name`'s value (temp file + fsync + rename); symlinks
    /// are never followed and a loose-permissioned target is refused.
    async fn replace(&self, name: &str, value: SecretValue) -> Result<(), SecretError>;

    /// Delete `name`; a missing target returns `Ok(())` (idempotent).
    async fn delete(&self, name: &str) -> Result<(), SecretError>;
}

/// Read secrets from environment variables.
#[derive(Debug, Default, Clone, Copy)]
pub struct EnvSecretStore;

impl EnvSecretStore {
    /// A store over the process environment.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ISecretStore for EnvSecretStore {
    async fn get(&self, name: &str) -> Result<SecretValue, SecretError> {
        match std::env::var(name) {
            Ok(value) if !value.is_empty() => Ok(SecretValue::new(value)),
            Ok(_) => Err(SecretError::NotFound(name.to_string())),
            Err(std::env::VarError::NotPresent) => Err(SecretError::NotFound(name.to_string())),
            Err(std::env::VarError::NotUnicode(_)) => Err(SecretError::Unavailable {
                name: name.to_string(),
                detail: "environment value is not valid UTF-8".to_string(),
            }),
        }
    }
}

/// Read one file per secret under a root directory.
///
/// The name must be a plain file name (`[A-Za-z0-9._-]`, no `..` or separators).
/// A trailing `\r`/`\n` from `echo`/mounted files is stripped; the rest of the
/// content is used verbatim. On Unix the file must not be group/world readable
/// (`0600`), which mirrors the JWT secret-file rule.
///
/// A store built with [`FileSecretStore::read_only`] refuses every write; the
/// default [`FileSecretStore::new`] remains writable and implements
/// [`ISecretWriter`].
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    root: PathBuf,
    read_only: bool,
}

/// Whether an open error means "path is a symlink". On Unix, `O_NOFOLLOW`
/// yields `ELOOP`; elsewhere there is no nofollow flag, so no error maps here.
#[cfg(unix)]
fn is_symlink_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_symlink_error(_error: &std::io::Error) -> bool {
    false
}

impl FileSecretStore {
    /// Read and write secrets beneath `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            read_only: false,
        }
    }

    /// Read-only store beneath `root`: every [`ISecretWriter`] method fails with
    /// `Unavailable("store is read-only")`. Reads behave exactly like [`new`].
    ///
    /// [`new`]: Self::new
    pub fn read_only(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            read_only: true,
        }
    }

    /// The directory this store reads from.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, name: &str) -> Result<PathBuf, SecretError> {
        let valid = !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if !valid {
            return Err(SecretError::Unavailable {
                name: name.to_string(),
                detail: "secret name must be a plain file name".to_string(),
            });
        }
        Ok(self.root.join(name))
    }

    /// Refuse writes on a read-only store.
    fn guard_writable(&self, name: &str) -> Result<(), SecretError> {
        if self.read_only {
            return Err(SecretError::Unavailable {
                name: name.to_string(),
                detail: "store is read-only".to_string(),
            });
        }
        Ok(())
    }

    /// Ensure the root directory exists, `0700` on Unix.
    fn ensure_root_dir(&self) -> Result<(), SecretError> {
        match std::fs::metadata(&self.root) {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(SecretError::Unavailable {
                name: "root".to_string(),
                detail: "secret root is not a directory".to_string(),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_private_dir(&self.root).map_err(|error| SecretError::Unavailable {
                    name: "root".to_string(),
                    detail: format!("cannot create secret root: {error}"),
                })?;
                Ok(())
            }
            Err(error) => Err(SecretError::Unavailable {
                name: "root".to_string(),
                detail: format!("cannot stat secret root: {error}"),
            }),
        }
    }

    /// Refuse to touch an existing target that is a symlink or loose-perms; a
    /// missing file is left to the caller's exclusive-create path.
    fn reject_existing_target(&self, name: &str, path: &Path) -> Result<(), SecretError> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    detail: format!("cannot stat {}: {error}", path.display()),
                });
            }
        };
        if meta.file_type().is_symlink() {
            return Err(SecretError::Unavailable {
                name: name.to_string(),
                detail: "secret file must not be a symlink".to_string(),
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    detail: "secret file permissions must be 0600".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Unique temp-file name inside the root (same directory, so the rename
    /// stays atomic). The name is built from the already-validated secret name.
    fn temp_path(&self, name: &str) -> PathBuf {
        static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        self.root
            .join(format!("{name}.tmp-{}-{seq}", std::process::id()))
    }

    /// Write an exclusive temp file `0600`, fsynced before rename.
    fn write_temp_atomic(&self, temp: &Path, bytes: &[u8]) -> Result<(), SecretError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(temp)
            .map_err(|error| self.write_error("temp", temp, error))?;
        file.write_all(bytes)
            .map_err(|error| self.write_error("temp", temp, error))?;
        file.sync_all()
            .map_err(|error| self.write_error("temp", temp, error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(temp, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Fsync the containing directory so the rename persists; a no-op on
    /// platforms where directory fsync is not supported.
    fn fsync_dir(&self) -> Result<(), SecretError> {
        #[cfg(unix)]
        {
            let dir =
                std::fs::File::open(&self.root).map_err(|error| SecretError::Unavailable {
                    name: "root".to_string(),
                    detail: format!("cannot open secret root: {error}"),
                })?;
            dir.sync_all().map_err(|error| SecretError::Unavailable {
                name: "root".to_string(),
                detail: format!("cannot sync secret root: {error}"),
            })?;
        }
        #[cfg(not(unix))]
        let _ = ();
        Ok(())
    }

    fn write_error(&self, what: &str, path: &Path, error: std::io::Error) -> SecretError {
        SecretError::Unavailable {
            name: what.to_string(),
            detail: format!("cannot write {}: {error}", path.display()),
        }
    }
}

#[async_trait]
impl ISecretStore for FileSecretStore {
    async fn get(&self, name: &str) -> Result<SecretValue, SecretError> {
        let path = self.path_for(name)?;
        let unavailable = |detail: String| SecretError::Unavailable {
            name: name.to_string(),
            detail,
        };

        // On platforms without O_NOFOLLOW there is no race-free way to reject
        // symlinks, but a `symlink_metadata` check is still strictly better than
        // following arbitrary links out of the secret directory (Windows
        // junctions/symlinks need no admin rights). Keep the original guard.
        // On Unix the check below is done race-free on the opened fd instead.
        #[cfg(not(unix))]
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(unavailable("secret file must not be a symlink".into()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SecretError::NotFound(name.to_string()));
            }
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot stat {}: {error}",
                    path.display()
                )));
            }
            Ok(_) => {}
        }

        // Open the file once and validate the *opened handle*, never a path
        // that could be swapped between a separate stat() and read() (TOCTOU).
        #[cfg(unix)]
        let open_result = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
        };
        #[cfg(not(unix))]
        let open_result = std::fs::File::open(&path);

        let file = match open_result {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SecretError::NotFound(name.to_string()));
            }
            // ELOOP on Unix means the path is a symlink rejected by O_NOFOLLOW.
            Err(error) if is_symlink_error(&error) => {
                return Err(unavailable("secret file must not be a symlink".into()));
            }
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot open {}: {error}",
                    path.display()
                )))
            }
        };

        // Permissions are checked on the already-open fd, so a race cannot swap
        // in a world-readable file after validation.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match file.metadata() {
                Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
                    return Err(unavailable("secret file permissions must be 0600".into()));
                }
                Err(error) => {
                    return Err(unavailable(format!(
                        "cannot stat {}: {error}",
                        path.display()
                    )));
                }
                _ => {}
            }
        }

        let mut file = file;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)
            .map_err(|error| unavailable(format!("cannot read {}: {error}", path.display())))?;

        // Trim in place so no un-zeroized copy of the secret is left behind.
        while matches!(raw.last(), Some(b'\r') | Some(b'\n')) {
            raw.pop();
        }
        if raw.is_empty() {
            return Err(SecretError::NotFound(name.to_string()));
        }
        let value = String::from_utf8(raw)
            .map_err(|_| unavailable("secret file is not valid UTF-8".into()))?;
        Ok(SecretValue::new(value))
    }
}

#[async_trait]
impl ISecretWriter for FileSecretStore {
    async fn put_if_absent(&self, name: &str, value: SecretValue) -> Result<bool, SecretError> {
        self.guard_writable(name)?;
        let path = self.path_for(name)?;
        self.ensure_root_dir()?;

        // An existing target: report it unchanged. A symlink or loose-perms
        // target fails closed instead of being left in a state the reader
        // rejects; this check also covers the concurrent-create race below.
        if path.exists() {
            self.reject_existing_target(name, &path)?;
            return Ok(false);
        }

        let bytes = value.expose().as_bytes();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let open_result = options.open(&path);
        match open_result {
            Ok(mut file) => {
                file.write_all(bytes)
                    .map_err(|error| self.write_error(name, &path, error))?;
                file.sync_all()
                    .map_err(|error| self.write_error(name, &path, error))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                self.reject_existing_target(name, &path)?;
                Ok(false)
            }
            Err(error) => Err(self.write_error(name, &path, error)),
        }
    }

    async fn replace(&self, name: &str, value: SecretValue) -> Result<(), SecretError> {
        self.guard_writable(name)?;
        let path = self.path_for(name)?;
        self.ensure_root_dir()?;

        // Refuse to replace a symlink or a loose-permissioned file; the target
        // is inspected before the atomic rename so the TOCTOU window stays narrow.
        self.reject_existing_target(name, &path)?;

        let bytes = value.expose().as_bytes();
        let temp = self.temp_path(name);
        self.write_temp_atomic(&temp, bytes)?;
        if let Err(error) = std::fs::rename(&temp, &path) {
            let _ = std::fs::remove_file(&temp);
            return Err(self.write_error(name, &path, error));
        }
        self.fsync_dir()?;
        Ok(())
    }

    async fn delete(&self, name: &str) -> Result<(), SecretError> {
        self.guard_writable(name)?;
        let path = self.path_for(name)?;
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    detail: format!("cannot stat {}: {error}", path.display()),
                });
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    detail: "secret file must not be a symlink".to_string(),
                });
            }
            Ok(_) => {}
        }
        std::fs::remove_file(&path).map_err(|error| SecretError::Unavailable {
            name: name.to_string(),
            detail: format!("cannot delete {}: {error}", path.display()),
        })?;
        Ok(())
    }
}

/// Ciphertext prefix produced by the framework's AES-GCM protector
/// (`webx1:<key-id>:<base64url(nonce||ciphertext)>`).
pub const PROTECTED_SECRET_PREFIX: &str = "webx1";

/// Encrypt-before-store port for secrets that must live in a database row
/// (TOTP seeds, provider refresh tokens, one-time signing keys).
///
/// The [`ISecretStore`] port answers "where does the key live"; this port
/// answers "how is a value encrypted at rest". A local AES-256-GCM
/// implementation lives in `webx_host::secret_protector`; a KMS/Vault
/// implementation of the same trait changes no call site.
///
/// # Contract
///
/// * `protect` uses the **active** key and returns a self-describing ciphertext
///   (algorithm prefix + key id), so old rows stay decryptable after rotation.
/// * `unprotect` selects the key by the id embedded in the ciphertext and must
///   fail closed: a tampered ciphertext is `Unavailable`, never plaintext.
/// * Neither method ever logs or returns the plaintext in an error detail.
///
/// # Deployment semantics
///
/// * **Single process**: the key ring is loaded once at startup from
///   [`ISecretStore`]; plaintext never enters configuration files.
/// * **Multiple instances**: all nodes must share the same key ring (same
///   secret store), otherwise a row written by one node cannot be read by
///   another. Key rotation = deploy a ring whose active key is new while old
///   keys stay for reads; rows are re-encrypted on their next write.
/// * **Containers**: keys come from mounted/environment secrets at boot; a
///   restart is safe because nothing secret is cached on local disk.
/// * **Performance**: one AEAD operation per protected field (microseconds);
///   protect small values, not blobs. Do not call it while holding a database
///   transaction open on a remote KMS.
#[async_trait]
pub trait ISecretProtector: Send + Sync {
    /// Encrypt `plaintext` with the active key; returns a self-describing ciphertext.
    async fn protect(&self, plaintext: &str) -> Result<String, SecretError>;

    /// Decrypt a ciphertext produced by any retained key.
    async fn unprotect(&self, ciphertext: &str) -> Result<SecretValue, SecretError>;

    /// Active key id (diagnostics and rotation bookkeeping).
    fn active_key_id(&self) -> &str;
}

/// Try each store in order until one returns a value.
pub struct ChainSecretStore {
    stores: Vec<Arc<dyn ISecretStore>>,
}

impl ChainSecretStore {
    /// An empty chain.
    pub fn new() -> Self {
        Self { stores: Vec::new() }
    }

    /// Append a store (chain order = registration order).
    pub fn push(mut self, store: Arc<dyn ISecretStore>) -> Self {
        self.stores.push(store);
        self
    }

    /// Number of stores in the chain.
    pub fn len(&self) -> usize {
        self.stores.len()
    }

    /// Whether the chain has no stores.
    pub fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }
}

impl Default for ChainSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ISecretStore for ChainSecretStore {
    async fn get(&self, name: &str) -> Result<SecretValue, SecretError> {
        let mut first_error = None;
        for store in &self.stores {
            match store.get(name).await {
                Ok(value) => return Ok(value),
                Err(error) if error.is_not_found() => {
                    first_error.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(first_error.unwrap_or_else(|| SecretError::NotFound(name.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ENV: AtomicU64 = AtomicU64::new(0);

    fn unique_env() -> String {
        let sequence = NEXT_ENV.fetch_add(1, Ordering::Relaxed);
        format!("WEBX_TEST_SECRET_{}_{}", std::process::id(), sequence)
    }

    #[tokio::test]
    async fn env_store_reads_a_value_and_reports_missing() {
        let name = unique_env();
        std::env::set_var(&name, "s3cret");
        let store = EnvSecretStore::new();
        assert_eq!(store.get(&name).await.expect("read").expose(), "s3cret");
        std::env::remove_var(&name);
        assert!(matches!(
            store.get(&name).await,
            Err(SecretError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn empty_env_value_is_not_a_secret() {
        let name = unique_env();
        std::env::set_var(&name, "");
        let store = EnvSecretStore::new();
        assert!(matches!(
            store.get(&name).await,
            Err(SecretError::NotFound(_))
        ));
        std::env::remove_var(&name);
    }

    #[test]
    fn secret_value_is_redacted_in_debug() {
        let value = SecretValue::new("do-not-print");
        assert_eq!(format!("{value:?}"), "SecretValue(<redacted>)");
        assert_eq!(value.expose(), "do-not-print");
    }

    #[test]
    fn secret_errors_map_to_sanitized_framework_errors() {
        let not_found: crate::error::Error =
            SecretError::NotFound("OPENAI_API_KEY".to_string()).into();
        assert_eq!(not_found.status_code(), 500);
        assert_eq!(not_found.code(), "internal_error");
        assert_eq!(not_found.public_detail(), None);
        assert!(!not_found.retryable(), "a missing secret is not transient");
        assert!(!not_found.to_string().contains("OPENAI_API_KEY"));

        let unavailable: crate::error::Error = SecretError::Unavailable {
            name: "TOTP_PROTECTION_KEY".to_string(),
            detail: "connection refused by vault at 10.0.0.7".to_string(),
        }
        .into();
        assert_eq!(unavailable.status_code(), 503);
        assert_eq!(unavailable.code(), "service_unavailable");
        assert!(unavailable.retryable(), "503 invites a retry");
        assert_eq!(unavailable.public_detail(), Some(SECRET_UNAVAILABLE_DETAIL));
        for operator_only in ["TOTP_PROTECTION_KEY", "vault", "10.0.0.7"] {
            assert!(!unavailable.to_string().contains(operator_only));
            assert!(!unavailable
                .public_detail()
                .expect("503 keeps a fixed detail")
                .contains(operator_only));
        }
    }

    #[tokio::test]
    async fn file_store_reads_trimmed_values_and_hides_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = FileSecretStore::new(dir.path());
        std::fs::write(dir.path().join("api.key"), "abc123\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join("api.key"),
                std::fs::Permissions::from_mode(0o600),
            )
            .expect("chmod");
        }

        assert_eq!(store.get("api.key").await.expect("read").expose(), "abc123");
        assert!(matches!(
            store.get("missing").await,
            Err(SecretError::NotFound(_))
        ));
        assert!(matches!(
            store.get("../api.key").await,
            Err(SecretError::Unavailable { .. })
        ));
        assert!(matches!(
            store.get("a/b").await,
            Err(SecretError::Unavailable { .. })
        ));
    }

    #[tokio::test]
    async fn empty_file_is_not_a_secret() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("empty");
        std::fs::write(&path, "\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        }
        let store = FileSecretStore::new(dir.path());
        assert!(matches!(
            store.get("empty").await,
            Err(SecretError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_store_rejects_world_readable_secrets() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("loose");
        std::fs::write(&path, "abc").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let store = FileSecretStore::new(dir.path());
        assert!(matches!(
            store.get("loose").await,
            Err(SecretError::Unavailable { detail, .. }) if detail.contains("0600")
        ));
    }

    #[tokio::test]
    async fn file_store_rejects_symlinks_on_all_platforms() {
        let dir = tempfile::tempdir().expect("temp dir");
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "external-secret").expect("write outside file");

        let link = dir.path().join("linked");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link);
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&outside, &link);
        // Creating symlinks needs extra privileges on some hosts; if the OS
        // refuses, there is no link to test and we skip rather than false-fail.
        if created.is_err() {
            return;
        }

        let store = FileSecretStore::new(dir.path());
        assert!(
            matches!(
                store.get("linked").await,
                Err(SecretError::Unavailable { detail, .. }) if detail.contains("symlink")
            ),
            "a symlink must never be followed, on any platform"
        );
    }

    #[tokio::test]
    async fn chain_falls_through_not_found_and_stops_on_unavailable() {
        struct Fixed(Result<&'static str, SecretError>);
        #[async_trait]
        impl ISecretStore for Fixed {
            async fn get(&self, _name: &str) -> Result<SecretValue, SecretError> {
                match &self.0 {
                    Ok(value) => Ok(SecretValue::new(*value)),
                    Err(SecretError::NotFound(name)) => Err(SecretError::NotFound(name.clone())),
                    Err(SecretError::Unavailable { name, detail }) => {
                        Err(SecretError::Unavailable {
                            name: name.clone(),
                            detail: detail.clone(),
                        })
                    }
                }
            }
        }

        let chain = ChainSecretStore::new()
            .push(Arc::new(Fixed(Err(SecretError::NotFound("x".into())))))
            .push(Arc::new(Fixed(Ok("second"))));
        assert_eq!(
            chain.get("x").await.expect("second store").expose(),
            "second"
        );
        assert_eq!(chain.len(), 2);

        let chain = ChainSecretStore::new()
            .push(Arc::new(Fixed(Err(SecretError::Unavailable {
                name: "x".into(),
                detail: "store down".into(),
            }))))
            .push(Arc::new(Fixed(Ok("second"))));
        assert!(matches!(
            chain.get("x").await,
            Err(SecretError::Unavailable { .. })
        ));
    }

    // ---- S3: write port + bootstrap primitives ----

    #[tokio::test]
    async fn put_if_absent_creates_then_reports_existing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = FileSecretStore::new(dir.path());

        let created = store
            .put_if_absent("api.key", SecretValue::new("first"))
            .await
            .expect("create");
        assert!(created, "first call creates the secret");

        let again = store
            .put_if_absent("api.key", SecretValue::new("second"))
            .await
            .expect("recheck");
        assert!(!again, "existing secret is left untouched");
        assert_eq!(store.get("api.key").await.expect("read").expose(), "first");
    }

    #[tokio::test]
    async fn concurrent_put_if_absent_only_one_wins() {
        use futures_util::future::join_all;

        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(FileSecretStore::new(dir.path()));
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let store = store.clone();
                async move {
                    store
                        .put_if_absent("race.key", SecretValue::new("winner"))
                        .await
                        .expect("race put")
                }
            })
            .collect();

        let results = join_all(tasks).await;
        let winners = results.iter().filter(|&&created| created).count();
        assert_eq!(winners, 1, "exactly one concurrent caller reports true");
        assert_eq!(
            store.get("race.key").await.expect("read").expose(),
            "winner"
        );
    }

    #[tokio::test]
    async fn replace_writes_atomically_and_keeps_0600() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = FileSecretStore::new(dir.path());
        store
            .put_if_absent("api.key", SecretValue::new("v1"))
            .await
            .expect("seed");
        store
            .replace("api.key", SecretValue::new("v2"))
            .await
            .expect("replace");

        assert_eq!(store.get("api.key").await.expect("read").expose(), "v2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("api.key"))
                .expect("stat")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replace_rejects_world_readable_target_without_overwriting() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("loose");
        std::fs::write(&path, "original").expect("seed loose file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 0644");

        let store = FileSecretStore::new(dir.path());
        let result = store.replace("loose", SecretValue::new("tampered")).await;
        assert!(matches!(result, Err(SecretError::Unavailable { .. })));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            "original"
        );
    }

    #[tokio::test]
    async fn writer_rejects_symlink_targets_on_all_platforms() {
        let dir = tempfile::tempdir().expect("temp dir");
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "external").expect("write outside file");

        let link = dir.path().join("linked");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link);
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&outside, &link);
        // Symlink creation needs extra privileges on some hosts; skip rather
        // than false-fail when the OS refuses.
        if created.is_err() {
            return;
        }

        let store = FileSecretStore::new(dir.path());
        assert!(matches!(
            store.replace("linked", SecretValue::new("x")).await,
            Err(SecretError::Unavailable { .. })
        ));
        assert!(matches!(
            store.put_if_absent("linked", SecretValue::new("x")).await,
            Err(SecretError::Unavailable { .. })
        ));
        assert!(matches!(
            store.delete("linked").await,
            Err(SecretError::Unavailable { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&outside).expect("outside intact"),
            "external"
        );
    }

    #[tokio::test]
    async fn read_only_store_refuses_every_write() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("existing"), "mounted").expect("seed");
        let store = FileSecretStore::read_only(dir.path());

        for result in [
            store
                .put_if_absent("new", SecretValue::new("x"))
                .await
                .map(|_| ()),
            store.replace("existing", SecretValue::new("x")).await,
            store.delete("existing").await,
        ] {
            match result {
                Err(SecretError::Unavailable { detail, .. }) => {
                    assert_eq!(detail, "store is read-only");
                }
                other => panic!("read-only write must fail closed, got {other:?}"),
            }
        }
        assert_eq!(
            store.get("existing").await.expect("read").expose(),
            "mounted"
        );
    }

    #[tokio::test]
    async fn delete_is_idempotent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = FileSecretStore::new(dir.path());
        store
            .put_if_absent("gone", SecretValue::new("x"))
            .await
            .expect("seed");
        store.delete("gone").await.expect("delete");
        store
            .delete("gone")
            .await
            .expect("second delete is a no-op");
        assert!(matches!(
            store.get("gone").await,
            Err(SecretError::NotFound(_))
        ));
    }

    #[test]
    fn secret_file_generates_then_reloads_consistently() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("ring.key");

        let first = SecretFile::load_or_create(&path, 32).expect("bootstrap");
        let bytes = first.expose().to_vec();
        assert_eq!(bytes.len(), 32);

        let second = SecretFile::load_or_create(&path, 32).expect("reload");
        assert_eq!(second.expose(), bytes);

        let third = SecretFile::load_existing(&path, 32).expect("load existing");
        assert_eq!(third.expose(), bytes);
    }

    #[test]
    fn secret_file_rejects_short_configured_length() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("short.key");
        assert!(matches!(
            SecretFile::load_or_create(&path, SecretFile::MIN_LEN - 1),
            Err(SecretError::Unavailable { .. })
        ));
    }

    #[test]
    fn secret_file_rejects_empty_or_truncated_existing_without_overwriting() {
        let dir = tempfile::tempdir().expect("temp dir");

        let empty = dir.path().join("empty.key");
        std::fs::write(&empty, [] as [u8; 0]).expect("empty file");
        assert!(matches!(
            SecretFile::load_existing(&empty, 32),
            Err(SecretError::Unavailable { .. })
        ));

        let short = dir.path().join("truncated.key");
        std::fs::write(&short, vec![7u8; 16]).expect("truncated file");
        assert!(matches!(
            SecretFile::load_existing(&short, 32),
            Err(SecretError::Unavailable { .. })
        ));
        // load_or_create must not regenerate over an invalid present file.
        assert!(matches!(
            SecretFile::load_or_create(&short, 32),
            Err(SecretError::Unavailable { .. })
        ));
        assert_eq!(std::fs::read(&short).expect("read back").len(), 16);
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_rejects_loose_perms_without_overwriting() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("loose.key");
        std::fs::write(&path, vec![9u8; 32]).expect("seed loose file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 0644");

        let result = SecretFile::load_or_create(&path, 32);
        assert!(matches!(result, Err(SecretError::Unavailable { .. })));
        assert_eq!(std::fs::read(&path).expect("read back"), vec![9u8; 32]);
    }

    #[test]
    fn secret_file_rejects_symlink_on_all_platforms() {
        let dir = tempfile::tempdir().expect("temp dir");
        let outside = dir.path().join("outside.key");
        std::fs::write(&outside, vec![3u8; 32]).expect("write outside file");

        let link = dir.path().join("linked.key");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link);
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&outside, &link);
        if created.is_err() {
            return;
        }
        assert!(matches!(
            SecretFile::load_existing(&link, 32),
            Err(SecretError::Unavailable { .. })
        ));
    }

    #[test]
    fn secret_file_missing_is_not_found() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("missing.key");
        assert!(matches!(
            SecretFile::load_existing(&path, 32),
            Err(SecretError::NotFound(_))
        ));
    }

    #[test]
    fn secret_material_is_redacted_in_debug() {
        let dir = tempfile::tempdir().expect("temp dir");
        let material =
            SecretFile::load_or_create(&dir.path().join("m.key"), 32).expect("bootstrap material");
        assert_eq!(format!("{material:?}"), "SecretMaterial(<redacted>)");
        assert_ne!(format!("{:?}", material.expose()), format!("{material:?}"));
    }
}
