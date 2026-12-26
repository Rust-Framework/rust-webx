//! S3: `AesGcmSecretProtector::from_key_dir` — first-boot bootstrap, reload
//! consistency, and fail-closed rules for a missing non-active key and an
//! unsafe key id.

use webx_core::secrets::{ISecretProtector, SecretError};
use webx_host::secret_protector::AesGcmSecretProtector;

#[tokio::test]
async fn from_key_dir_bootstraps_active_then_reloads_consistently() {
    let dir = tempfile::tempdir().expect("temp dir");

    let protector = AesGcmSecretProtector::from_key_dir(dir.path(), &["k1"], "k1")
        .expect("first-boot bootstrap");
    assert_eq!(protector.active_key_id(), "k1");
    assert_eq!(protector.key_count(), 1);

    let ciphertext = protector.protect("totp-seed").await.expect("protect");

    // Reopen from the persisted ring: the active material must be identical,
    // so a ciphertext produced before restart still decrypts.
    let reopened = AesGcmSecretProtector::from_key_dir(dir.path(), &["k1"], "k1")
        .expect("reload from key directory");
    assert_eq!(reopened.key_count(), 1);
    assert_eq!(
        reopened
            .unprotect(&ciphertext)
            .await
            .expect("unprotect")
            .expose(),
        "totp-seed"
    );
}

#[tokio::test]
async fn from_key_dir_requires_non_active_key_to_exist() {
    let dir = tempfile::tempdir().expect("temp dir");

    // `k1` (active) is generated; `k2` must already be provisioned and is
    // never generated.
    let result = AesGcmSecretProtector::from_key_dir(dir.path(), &["k1", "k2"], "k1");
    assert!(matches!(result, Err(SecretError::Unavailable { .. })));
}

#[tokio::test]
async fn from_key_dir_rejects_traversal_key_id() {
    let dir = tempfile::tempdir().expect("temp dir");
    let result = AesGcmSecretProtector::from_key_dir(dir.path(), &["../evil"], "../evil");
    assert!(matches!(result, Err(SecretError::Unavailable { .. })));
}
