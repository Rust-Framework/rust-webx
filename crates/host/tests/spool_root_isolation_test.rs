//! Upload spool configuration is per Host, not process-global.

use std::sync::atomic::{AtomicUsize, Ordering};

use webx_core::form::{set_spool_root, spool_root};
use webx_core::mode::AppMode;
use webx_host::server::Host;

static NEXT_CASE: AtomicUsize = AtomicUsize::new(0);

#[test]
fn building_a_host_does_not_overwrite_the_process_spool_root() {
    let case = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let original = spool_root();
    let sentinel =
        std::env::temp_dir().join(format!("webx-spool-sentinel-{}-{case}", std::process::id()));
    let host_dir = std::env::temp_dir()
        .join(format!("webx-spool-host-{}-{case}", std::process::id()))
        .to_string_lossy()
        .into_owned();

    set_spool_root(sentinel.clone());
    let built = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .configure(move |app| {
            let dir = host_dir.clone();
            app.options(move |options| {
                options.form.temp_dir = Some(dir.clone());
            });
        })
        .try_build();

    assert!(
        built.is_ok(),
        "host should build with a custom Form.TempDir"
    );
    assert_eq!(
        spool_root(),
        sentinel,
        "building a host must not publish its upload directory process-wide"
    );
    set_spool_root(original);
}
