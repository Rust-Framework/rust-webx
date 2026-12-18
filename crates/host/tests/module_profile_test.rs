//! `HostBuilder::module` / `HostBuilder::profile` thin integration with
//! rust-dix's `IModule` and `HostProfile` startup validation.

use std::sync::Arc;

use rust_dix::{Capability, HostProfile, IModule, ServiceCollection, ServiceLifetime};
use webx_core::mode::AppMode;
use webx_host::server::Host;

#[derive(Debug)]
struct Greeting(&'static str);

fn dev_builder() -> webx_host::server::HostBuilder {
    Host::builder().mode(AppMode::Development).no_spa()
}

#[test]
fn module_register_participates_in_di_and_capabilities_validate() {
    const CAP_STORAGE: Capability = Capability::of("storage");
    const CAP_QUEUE: Capability = Capability::of("queue");

    struct StorageModule;
    impl IModule for StorageModule {
        fn name(&self) -> &'static str {
            "storage"
        }
        fn register(&self, services: &mut ServiceCollection) {
            services.provide(CAP_STORAGE);
            services.register(ServiceLifetime::Singleton, |_| {
                Arc::new(Greeting("hello from module"))
            });
        }
    }

    struct ConsumerModule;
    impl IModule for ConsumerModule {
        fn name(&self) -> &'static str {
            "consumer"
        }
        fn register(&self, _services: &mut ServiceCollection) {}
        fn requires(&self) -> &'static [Capability] {
            &[CAP_STORAGE]
        }
        fn forbids(&self) -> &'static [Capability] {
            &[CAP_QUEUE]
        }
    }

    let host = dev_builder()
        .module(StorageModule)
        .module(ConsumerModule)
        .profile(HostProfile {
            name: "test-host",
            required: vec![CAP_STORAGE],
            forbidden: vec![CAP_QUEUE],
        })
        .try_build()
        .expect("module capabilities satisfy module and profile");

    let greeting = host
        .provider()
        .get::<Greeting>()
        .expect("module registration reaches the DI container");
    assert_eq!(greeting.0, "hello from module");
}

#[test]
fn module_and_profile_failures_are_reported_together() {
    const CAP_A: Capability = Capability::of("cap-a");
    const CAP_B: Capability = Capability::of("cap-b");
    const CAP_C: Capability = Capability::of("cap-c");

    struct NeedMissing;
    impl IModule for NeedMissing {
        fn name(&self) -> &'static str {
            "needs-missing"
        }
        fn register(&self, _services: &mut ServiceCollection) {}
        fn requires(&self) -> &'static [Capability] {
            &[CAP_A]
        }
    }

    struct ProvidesForbidden;
    impl IModule for ProvidesForbidden {
        fn name(&self) -> &'static str {
            "provides-forbidden"
        }
        fn register(&self, services: &mut ServiceCollection) {
            services.provide(CAP_B);
        }
    }

    struct DuplicateProvider;
    impl IModule for DuplicateProvider {
        fn name(&self) -> &'static str {
            "duplicate-provider"
        }
        fn register(&self, services: &mut ServiceCollection) {
            services.provide(CAP_C);
            services.provide(CAP_C);
        }
    }

    let error = dev_builder()
        .module(NeedMissing)
        .module(ProvidesForbidden)
        .module(DuplicateProvider)
        .profile(HostProfile {
            name: "broken",
            required: vec![CAP_A],
            forbidden: vec![CAP_B],
        })
        .try_build()
        .err()
        .expect("startup validation must fail");

    let message = error.to_string();
    for needle in ["cap-a", "cap-b", "cap-c"] {
        assert!(
            message.contains(needle),
            "the single startup report must list {needle}: {message}"
        );
    }
}

#[test]
fn host_without_modules_keeps_existing_register_behavior() {
    let host = dev_builder()
        .register(|svc| svc.singleton(|_| Arc::new(Greeting("classic register"))))
        .try_build()
        .expect("classic register path still builds");
    let greeting = host.provider().get::<Greeting>().expect("registered");
    assert_eq!(greeting.0, "classic register");
}
