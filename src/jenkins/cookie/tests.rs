use super::*;
use std::sync::mpsc;
use std::time::Duration;

fn extract_subset(work: &PersistWork) -> String {
    match work {
        PersistWork::ByBaseUrl { subset, .. } => subset.clone(),
        PersistWork::ConfigEntry { allowed_updates, .. } => allowed_updates
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
    }
}

#[test]
fn apply_updates_async_does_not_block_single_tokio_worker() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let store = Arc::new(CookieStore::new(Some("jwt=old"), None));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let store_for_task = store.clone();
        let persist_task = tokio::spawn(async move {
            store_for_task
                .apply_updates_async_with(
                    vec![("jwt".to_string(), "v1".to_string())],
                    "http://127.0.0.1:8080",
                    move |_work| {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                        true
                    },
                )
                .await;
        });

        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("blocking persist did not start")
            .unwrap();

        // While the blocking persist is stalled, the single Tokio worker must keep serving
        // async tasks and `header_value()` must already reflect the in-memory update.
        assert_eq!(store.header_value().as_deref(), Some("jwt=v1"));
        let (pong_tx, pong_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = pong_tx.send(());
        });
        tokio::time::timeout(Duration::from_secs(1), pong_rx)
            .await
            .expect("single Tokio worker was blocked by cookie persistence")
            .unwrap();

        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), persist_task)
            .await
            .expect("persist task did not finish")
            .unwrap();
        assert_eq!(store.persisted.lock().unwrap().as_deref(), Some("jwt=v1"));
    });
}

#[test]
fn apply_updates_async_keeps_serialization_and_cache_consistency_after_cancellation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let store = Arc::new(CookieStore::new(Some("jwt=old"), None));
        let order = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let (first_entered_tx, first_entered_rx) = tokio::sync::oneshot::channel();
        let (first_release_tx, first_release_rx) = mpsc::channel();
        let order_first = order.clone();

        // Start first update and cancel/drop its caller future once `spawn_blocking` is running.
        {
            let mut first_fut = Box::pin(store.apply_updates_async_with(
                vec![("jwt".to_string(), "v1".to_string())],
                "http://127.0.0.1:8080",
                move |work| {
                    first_entered_tx.send(()).unwrap();
                    first_release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    order_first.lock().unwrap().push(extract_subset(&work));
                    true
                },
            ));

            tokio::select! {
                _ = &mut first_fut => panic!("first update should stay blocked until released"),
                res = tokio::time::timeout(Duration::from_secs(2), first_entered_rx) => {
                    res.expect("first blocking task did not start").unwrap();
                }
            }
            // Dropping `first_fut` simulates an outer timeout/cancellation (e.g., cancellation.rs).
        }

        // A second update queued immediately after cancellation must wait until the first
        // blocking write and cache update complete before acquiring the owned gate.
        let (second_entered_tx, mut second_entered_rx) = tokio::sync::oneshot::channel();
        let order_second = order.clone();
        let store_second = store.clone();
        let second_task = tokio::spawn(async move {
            store_second
                .apply_updates_async_with(
                    vec![("jwt".to_string(), "v2".to_string())],
                    "http://127.0.0.1:8080",
                    move |work| {
                        let _ = second_entered_tx.send(());
                        order_second.lock().unwrap().push(extract_subset(&work));
                        true
                    },
                )
                .await;
        });

        // Give the runtime a chance to poll `second_task`; it must NOT enter its executor yet.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut second_entered_rx)
                .await
                .is_err(),
            "second update bypassed owned gate while cancelled first write was still running"
        );

        // Release the cancelled first blocking task; second update must now run in strict order.
        first_release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), second_task)
            .await
            .expect("second update did not complete after first released")
            .unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["jwt=v1".to_string(), "jwt=v2".to_string()]);
        assert_eq!(store.header_value().as_deref(), Some("jwt=v2"));
        assert_eq!(store.persisted.lock().unwrap().as_deref(), Some("jwt=v2"));

        // Repeating the same `v2` value hits the committed `ByBaseUrl` cache inside the
        // blocking commit path and skips executing another disk write.
        let duplicate_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dup_flag = duplicate_called.clone();
        store
            .apply_updates_async_with(
                vec![("jwt".to_string(), "v2".to_string())],
                "http://127.0.0.1:8080",
                move |_work| {
                    dup_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    true
                },
            )
            .await;
        assert!(!duplicate_called.load(std::sync::atomic::Ordering::SeqCst));
    });
}
