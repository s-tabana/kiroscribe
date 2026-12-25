//! 会議の検出のホストの登録: 起動時の登録の結果の扱いと、消し残した古い版の消し直し。
//! 写し・マニフェスト・キーの読み書きは kiroscribe-meeting-host のテストにある。

use std::cell::RefCell;
use std::time::Duration;

use kiroscribe_core::debug_log::{HostFailureKind, HostOp};
use kiroscribe_core::meetings::{MeetingApp, MeetingEvent};
use kiroscribe_meeting_host::{DeferredHost, FailedHost, HostCleanup, HostError};
use serde_json::{json, Value};
use tauri::Manager;

use super::super::fixture::Harness;
use crate::background::BackgroundState;
use crate::native_host::{handle_registration, retry_cleanup};

fn left(deferred: &[&str], failed: &[&str], removed: &[&str]) -> HostCleanup {
    HostCleanup {
        removed: removed.iter().map(|version| version.to_string()).collect(),
        deferred: deferred
            .iter()
            .map(|version| DeferredHost {
                version: version.to_string(),
                kind: "busy",
            })
            .collect(),
        failed: failed
            .iter()
            .map(|version| FailedHost {
                version: version.to_string(),
                kind: "other",
            })
            .collect(),
    }
}

/// 起動時の登録の結果を渡し、使用中の版が残っていれば仮想の時計で消し直す。
/// 2 回目からの結果は `later` の順に返す。返すのは、消し直した時刻（登録からの秒）。
fn cleanup_times(
    h: &Harness,
    first: HostCleanup,
    later: Vec<Result<HostCleanup, HostError>>,
) -> Vec<u64> {
    let app = h.app.handle();
    let mut previous = None;
    handle_registration(app, Ok(first), |cleanup| previous = Some(cleanup));
    let Some(previous) = previous else {
        return Vec::new();
    };
    let times = RefCell::new(Vec::new());
    let mut later = later.into_iter();
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let started = tokio::time::Instant::now();
            let retry = retry_cleanup(app, previous, || {
                times.borrow_mut().push(started.elapsed().as_secs());
                later.next().expect("消し終わった後も消し直している")
            });
            tokio::time::timeout(Duration::from_secs(3_600), retry)
                .await
                .expect("消し直しが終わらない");
        });
    assert!(later.next().is_none(), "途中で消し直しをやめている");
    times.into_inner()
}

fn logged(h: &Harness, event: &str) -> Vec<Value> {
    h.debug_log_events(event)
        .into_iter()
        .map(|line| line["fields"].clone())
        .collect()
}

/// 使用中で残した版は、消えるまで 1 分ごとに消し直す。別の理由で失敗した版だけなら消し直さない。
// [MTG-188][MTG-189][MTG-190]
#[test]
fn only_a_host_in_use_is_removed_again_every_minute() {
    let h = Harness::new();
    assert!(cleanup_times(&h, HostCleanup::default(), Vec::new()).is_empty());
    assert!(cleanup_times(&h, left(&[], &["0.4.9"], &[]), Vec::new()).is_empty());
    assert_eq!(logged(&h, "meeting_host.cleanup_failed").len(), 1);

    // 使用中の版が消えたら、別の理由で失敗した版が残っていてもやめる
    let times = cleanup_times(
        &h,
        left(&["0.4.8", "0.5.0"], &["0.4.9"], &[]),
        vec![
            Ok(left(&["0.4.8", "0.5.0"], &["0.4.9"], &[])),
            Ok(left(&["0.5.0"], &["0.4.9"], &["0.4.8"])),
            Ok(left(&["0.5.0"], &["0.4.9"], &[])),
            Ok(left(&["0.5.0"], &["0.4.9"], &[])),
            Ok(left(&[], &["0.4.9"], &["0.5.0"])),
        ],
    );
    assert_eq!(times, [60, 120, 180, 240, 300]);
    // 直前と同じ結果は、繰り返して書かない
    let deferred: Vec<Vec<Value>> = logged(&h, "meeting_host.cleanup_deferred")
        .iter()
        .map(|fields| fields["versions"].as_array().unwrap().clone())
        .map(|versions| versions.iter().map(|v| v["version"].clone()).collect())
        .collect();
    assert_eq!(
        deferred,
        [
            vec![json!("0.4.8"), json!("0.5.0")],
            vec![json!("0.5.0")],
            vec![json!("0.5.0")],
        ]
    );
    assert_eq!(
        logged(&h, "meeting_host.cleanup_removed"),
        [
            json!({ "versions": ["0.4.8"] }),
            json!({ "versions": ["0.5.0"] }),
        ]
    );
}

/// 消し直しの途中でホストのフォルダを読めなければ、理由の種類を書いてやめる。
#[test]
fn cleanup_stops_when_the_host_folder_cannot_be_read() {
    let h = Harness::new();
    let times = cleanup_times(
        &h,
        left(&["0.5.0"], &[], &[]),
        vec![Err(HostError::message("読めません"))],
    );
    assert_eq!(times, [60]);
    let failed = logged(&h, "meeting_host.cleanup_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(
        (&failed[0]["op"], &failed[0]["kind"]),
        (&json!("host"), &json!("other"))
    );
}

/// Native Messaging のホストの登録に失敗しても、理由を書いて起動を続ける。
// [MTG-192]
#[test]
fn startup_continues_when_the_host_cannot_be_registered() {
    let h = Harness::new();
    let failure = (
        HostOp::WriteRegistry,
        HostFailureKind::PermissionDenied,
        "キーを書けません".to_string(),
    );
    handle_registration(h.app.handle(), Err(failure), |_| {
        panic!("登録に失敗したのに、古い版を消し直している")
    });
    assert_eq!(
        logged(&h, "meeting_host.register_failed"),
        [json!({ "op": "writeRegistry", "kind": "permissionDenied" })]
    );

    // アプリは終了せず、会議の録音を始められる
    assert!(!h.app.state::<BackgroundState>().is_quitting());
    assert!(h.debug_log_events("app.exit").is_empty());
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "recording");
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
}
