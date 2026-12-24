//! 読み直しのスレッドが持つ時刻（写しの消し直しと、録音中の読み直し）と、終了のテスト。

use std::sync::mpsc::TryRecvError;

use super::*;

/// 消し直す時刻が、いまより後にあるか。
fn cleanup_is_scheduled_later(sync: &BrowserSync) -> bool {
    let at = sync.inner.state().cleanup_at;
    at.is_some_and(|at| at > Instant::now())
}

// [IDX-021]
#[test]
fn a_removal_that_failed_at_startup_is_scheduled_after_the_retry_interval() {
    let dir = tempfile::tempdir().unwrap();
    let leftover = dir.path().join("copy").join("leftover");
    std::fs::create_dir_all(&leftover).unwrap();
    let held = Undeletable::new(&leftover);
    let sync = BrowserSync::spawn(dir.path().join("copy"), Duration::from_secs(3600), || {});
    assert!(cleanup_is_scheduled_later(&sync));
    drop(held);
}

// [IDX-021]
#[test]
fn a_removal_that_failed_after_reading_is_scheduled_after_the_retry_interval() {
    let dir = tempfile::tempdir().unwrap();
    let roots = BrowserRoots::from_local_app_data(dir.path());
    write_history(
        &roots.chrome.clone().unwrap().join("Default"),
        &[("https://a.example/", "a", now_ms(), 1)],
    );
    let (read, ready) = channel();
    let (release, released) = channel::<()>();
    let released = Mutex::new(released);
    // 知らせの中で止めて、次の処理に進む前の状態を調べる
    let sync = BrowserSync::spawn(
        dir.path().join("copy"),
        Duration::from_secs(3600),
        move || {
            let _ = read.send(());
            let _ = released.lock().unwrap().recv();
        },
    );
    // 失敗したときも、`sync` より先に手放して、止まっているスレッドを進める
    let release = release;
    sync.set_roots(roots);
    let held = Arc::new(Mutex::new(None));
    let holding = held.clone();
    sync.on_copied(move |snapshot| {
        *holding.lock().unwrap() = Some(Undeletable::new(snapshot));
    });
    sync.select(vec![profile("Default")]);
    ready.recv_timeout(WAIT).unwrap();
    assert!(cleanup_is_scheduled_later(&sync));
    held.lock().unwrap().take();
    drop(release);
}

/// 消し直す時刻になったら消す（間隔が 0 なら、すぐに消し直す）。
// [IDX-021]
#[test]
fn a_copy_is_removed_when_the_retry_time_has_come() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("copy");
    let leftover = work.join("leftover");
    std::fs::create_dir_all(&leftover).unwrap();
    let held = Undeletable::new(&leftover);
    let _sync = BrowserSync::spawn(work.clone(), Duration::ZERO, || {});
    drop(held);
    wait_removed(&work);
}

/// 録音の開始と間隔の変更では、次の読み直しを、いまより後にする。
// [IDX-023]
#[test]
fn the_next_periodic_read_is_scheduled_in_the_future() {
    let dir = tempfile::tempdir().unwrap();
    let (sync, _ready) = spawn(dir.path());
    // スレッドを止めて、時刻が進められないようにする
    sync.shutdown();
    let start = Instant::now();
    while !sync.is_stopped() {
        assert!(start.elapsed() < WAIT, "終了を待てませんでした");
        std::thread::sleep(Duration::from_millis(10));
    }
    let next = || sync.inner.state().next_periodic.unwrap();
    sync.set_recording(true);
    assert!(next() > Instant::now());
    sync.set_period(Duration::from_secs(3600));
    assert!(next() > Instant::now());
}

/// 窓口を手放すと、スレッドは終わっている。
// [IDX-012]
#[test]
fn dropping_the_sync_stops_the_thread() {
    let dir = tempfile::tempdir().unwrap();
    let (sync, ready) = spawn(dir.path());
    drop(sync);
    // スレッドが終わると、知らせの送り手も手放される
    assert_eq!(ready.try_recv(), Err(TryRecvError::Disconnected));
}
