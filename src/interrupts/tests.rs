use super::{wait_for_polling_pause, CtrlCControl, CtrlCSource, PauseWaitOutcome};
use tokio::time::{timeout, Duration};

#[test]
fn double_ctrl_c_within_window_triggers_exit() {
    let ctrl = CtrlCControl::new();
    assert!(!ctrl.should_force_exit(1_000));
    assert!(ctrl.should_force_exit(1_000));
}

#[test]
fn dedupe_filters_quick_duplicate_events() {
    let ctrl = CtrlCControl::new();
    assert!(!ctrl.is_duplicate_event(CtrlCSource::Signal, 1_000));
    assert!(ctrl.is_duplicate_event(CtrlCSource::KeyListener, 1_000));
}

#[test]
fn dedupe_does_not_drop_same_source_events() {
    let ctrl = CtrlCControl::new();
    assert!(!ctrl.is_duplicate_event(CtrlCSource::Signal, 1_000));
    assert!(!ctrl.is_duplicate_event(CtrlCSource::Signal, 1_000));
}

#[test]
fn reset_double_press_allows_fresh_single_ctrl_c_after_resume() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 120, 1_000), Some(false));
    ctrl.reset_double_press();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 120, 1_000), Some(false));
}

#[tokio::test]
async fn rapid_double_ctrl_c_while_waiting_for_pause_forces_exit() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 120, 1_000), Some(false));

    let (_ack_tx, paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (ctrlc_tx, mut ctrlc_rx) = tokio::sync::mpsc::unbounded_channel();
    ctrlc_tx.send(()).unwrap();

    let outcome = timeout(
        Duration::from_secs(2),
        wait_for_polling_pause(&ctrl, paused_rx, &mut ctrlc_rx, Duration::from_secs(2), 120, 1_000),
    )
    .await
    .unwrap();
    assert_eq!(outcome, PauseWaitOutcome::ForceExit);
}

#[tokio::test]
async fn slow_extra_ctrl_c_while_waiting_for_pause_does_not_force_exit_or_requeue() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::KeyListener, 50, 20), Some(false));

    let (ack_tx, paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (ctrlc_tx, mut ctrlc_rx) = tokio::sync::mpsc::unbounded_channel();

    let waiter = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        ctrlc_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = ack_tx.send(());
    });

    let outcome = timeout(
        Duration::from_secs(2),
        wait_for_polling_pause(&ctrl, paused_rx, &mut ctrlc_rx, Duration::from_secs(2), 50, 20),
    )
    .await
    .unwrap();
    waiter.await.unwrap();
    assert_eq!(outcome, PauseWaitOutcome::Paused);
    assert!(ctrlc_rx.try_recv().is_err());
}

#[tokio::test]
async fn cross_source_duplicate_during_pause_wait_is_ignored() {
    let ctrl = CtrlCControl::new();
    assert_eq!(ctrl.classify_event(CtrlCSource::Signal, 500, 500), Some(false));

    let (ack_tx, paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (ctrlc_tx, mut ctrlc_rx) = tokio::sync::mpsc::unbounded_channel();
    ctrlc_tx.send(()).unwrap();

    let ack = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = ack_tx.send(());
    });

    let outcome = timeout(
        Duration::from_secs(2),
        wait_for_polling_pause(&ctrl, paused_rx, &mut ctrlc_rx, Duration::from_secs(2), 500, 500),
    )
    .await
    .unwrap();
    ack.await.unwrap();
    assert_eq!(outcome, PauseWaitOutcome::Paused);
}
