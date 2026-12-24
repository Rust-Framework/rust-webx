//! R1: request-scoped typed extension container on [`RequestContext`].
//!
//! These tests exercise the ambient task-local semantics directly:
//! nested-scope inheritance, concurrent isolation, outermost-exit cleanup,
//! `tokio::spawn` isolation, per-message real-time isolation and the
//! overwrite/remove map semantics. The end-to-end authorizer → handler path is
//! covered by `crates/host/tests/request_context_r1_host_test.rs`.

use std::sync::{Arc, Mutex};

use webx_core::realtime::{ConnectionContext, ConnectionMeta, ConnectionScope, TransportKind};
use webx_core::request_context::RequestContext;

type BackgroundHandle = tokio::task::JoinHandle<Option<Arc<String>>>;

fn test_connection() -> Arc<ConnectionContext> {
    let provider = rust_dix::ServiceCollection::new()
        .build()
        .expect("a DI provider for the connection scope");
    let scope = Arc::new(ConnectionScope::new(provider.scope()));
    let meta = ConnectionMeta::new(TransportKind::WebSocket);
    Arc::new(ConnectionContext::new(meta, None, scope))
}

#[tokio::test]
async fn nested_run_entries_inherit_the_same_container() {
    RequestContext::run(None, async {
        let value = Arc::new(7i32);
        RequestContext::insert(Arc::clone(&value));

        // A nested `run` must not shadow the container: the authorizer wrote
        // the value before the dispatch/handler bridges re-enter a `run*`.
        RequestContext::run_with_trace(None, None, async {
            let inner = RequestContext::get::<i32>().expect("visible in nested run_with_trace");
            assert!(
                Arc::ptr_eq(&inner, &value),
                "nested scope reads the very same Arc"
            );

            RequestContext::run_with_trace_and_baggage(None, None, None, async {
                let deepest =
                    RequestContext::get::<i32>().expect("visible in deepest handler bridge");
                assert!(Arc::ptr_eq(&deepest, &value));
            })
            .await;
        })
        .await;

        // The inner exits restored the outer container; the outer value stays.
        let after = RequestContext::get::<i32>().expect("outer still present after inner exits");
        assert!(Arc::ptr_eq(&after, &value));
    })
    .await;
}

#[tokio::test]
async fn value_dies_when_the_outermost_entry_exits() {
    RequestContext::run(None, async {
        RequestContext::insert(Arc::new("ephemeral".to_string()));
        assert!(RequestContext::get::<String>().is_some());
    })
    .await;

    assert!(
        RequestContext::get::<String>().is_none(),
        "the extension must not outlive the outermost request entry"
    );
}

#[tokio::test]
async fn concurrent_requests_see_only_their_own_values() {
    let first = tokio::spawn(async {
        RequestContext::run(None, async {
            RequestContext::insert(Arc::new(10u32));
            RequestContext::get::<u32>().map(|value| *value)
        })
        .await
    });
    let second = tokio::spawn(async {
        RequestContext::run(None, async {
            RequestContext::insert(Arc::new(20u32));
            RequestContext::get::<u32>().map(|value| *value)
        })
        .await
    });

    assert_eq!(first.await.expect("first task joins"), Some(10));
    assert_eq!(second.await.expect("second task joins"), Some(20));
}

#[tokio::test]
async fn spawned_background_task_does_not_inherit_the_container() {
    let background: Arc<Mutex<Option<BackgroundHandle>>> = Arc::new(Mutex::new(None));

    RequestContext::run(None, {
        let background = Arc::clone(&background);
        async move {
            RequestContext::insert(Arc::new("secret".to_string()));
            let handle = tokio::spawn(async { RequestContext::get::<String>() });
            background
                .lock()
                .expect("slot not poisoned")
                .replace(handle);
        }
    })
    .await;

    let handle = background
        .lock()
        .expect("slot not poisoned")
        .take()
        .expect("spawned handle stored");
    let seen = handle.await.expect("spawned task joins");
    assert!(
        seen.is_none(),
        "tokio::spawn does not inherit the request extension container"
    );
}

#[tokio::test]
async fn realtime_messages_start_a_fresh_container_each_time() {
    RequestContext::run(None, async {
        RequestContext::insert(Arc::new("outer".to_string()));

        // Message one: shadows the outer container even though one exists.
        RequestContext::run_in_connection(None, None, test_connection(), async {
            assert!(
                RequestContext::get::<String>().is_none(),
                "a message does not see the outer request's values"
            );
            RequestContext::insert(Arc::new("msg-one".to_string()));
            let current = RequestContext::get::<String>().expect("msg-one present");
            assert_eq!(current.as_str(), "msg-one");
        })
        .await;

        // Message two: a fresh container, so the first message's value is gone.
        RequestContext::run_in_connection(None, None, test_connection(), async {
            assert!(
                RequestContext::get::<String>().is_none(),
                "the next message starts with an empty container"
            );
        })
        .await;

        // The outer request still has its own untouched value.
        let outer = RequestContext::get::<String>().expect("outer present");
        assert_eq!(outer.as_str(), "outer");
    })
    .await;
}

#[tokio::test]
async fn insert_overwrites_and_returns_the_previous_value() {
    RequestContext::run(None, async {
        let first = Arc::new(1u8);
        let second = Arc::new(2u8);

        let old = RequestContext::insert(Arc::clone(&first));
        assert!(old.is_none(), "first insert returns no previous value");

        let previous = RequestContext::insert(Arc::clone(&second)).expect("previous value");
        assert!(
            Arc::ptr_eq(&previous, &first),
            "overwrite returns the old Arc"
        );

        let current = RequestContext::get::<u8>().expect("second value is present");
        assert!(Arc::ptr_eq(&current, &second));
    })
    .await;
}

#[tokio::test]
async fn remove_makes_the_value_invisible_and_returns_it() {
    RequestContext::run(None, async {
        let value = Arc::new(9u8);
        RequestContext::insert(Arc::clone(&value));

        let removed = RequestContext::remove::<u8>().expect("removed value");
        assert!(Arc::ptr_eq(&removed, &value));
        assert!(
            RequestContext::get::<u8>().is_none(),
            "get after remove returns None"
        );
        assert!(
            RequestContext::remove::<u8>().is_none(),
            "a second remove returns None"
        );
    })
    .await;
}

#[tokio::test]
async fn get_without_an_insert_is_none_inside_a_scope() {
    RequestContext::run(None, async {
        assert!(RequestContext::get::<u16>().is_none());
    })
    .await;
}
