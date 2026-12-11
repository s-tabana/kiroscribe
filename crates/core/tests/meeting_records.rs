//! 会議の検出の記録（`tests/fixtures/meetings/*.json`）を再生して、起きるはずの出来事が起きることを確かめる回帰テスト。
//! 記録の作り方は、`tests/fixtures/meetings/README.md` にある。

use std::path::Path;

use kiroscribe_core::meeting_record::{load_record, replay, RecordedSignals, FORMAT};

// [MTG-058]
#[test]
fn every_recorded_meeting_replays_as_expected() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meetings");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    assert!(files.len() >= 5, "記録が少なすぎます: {}", dir.display());
    let mut failures = Vec::new();
    for file in &files {
        let name = file.file_name().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(file).unwrap();
        let record =
            load_record(&text).unwrap_or_else(|err| panic!("{name} を読めません: {err:?}"));
        assert_eq!(record.format, FORMAT, "{name} の形式が違います");
        assert!(
            !record.description.trim().is_empty(),
            "{name} に description（何を確かめるか）がありません"
        );
        let events =
            replay(&record).unwrap_or_else(|err| panic!("{name} を再生できません: {err:?}"));
        let redacted = record.redacted();
        let redacted_events = replay(&redacted)
            .unwrap_or_else(|err| panic!("{name} の復元後を再生できません: {err:?}"));
        if events != record.expected || redacted_events != record.expected {
            failures.push(format!(
                "{name}（{}）\n  起きるはず: {:?}\n  起きたこと: {:?}\n  復元後: {:?}",
                record.description, record.expected, events, redacted_events
            ));
        }
        for (entry, redacted_entry) in record.entries.iter().zip(redacted.entries.iter()) {
            let Some(state) = entry
                .signals
                .slack
                .as_ref()
                .and_then(|slack| slack.huddle_state.as_deref())
            else {
                continue;
            };
            let observation = entry
                .signals
                .to_observation(entry.at)
                .unwrap_or_else(|err| panic!("{name} を判定の形に戻せません: {err:?}"));
            let saved = RecordedSignals::from_observation(&observation);
            let saved_state = saved
                .slack
                .as_ref()
                .and_then(|slack| slack.huddle_state.as_deref());
            let restored_state = redacted_entry
                .signals
                .to_observation(entry.at)
                .unwrap_or_else(|err| panic!("{name} の復元後を判定の形に戻せません: {err:?}"))
                .slack
                .as_ref()
                .and_then(|slack| slack.huddle_state.clone());
            if saved_state != Some(state) || restored_state.as_deref() != Some(state) {
                failures.push(format!(
                    "{name} の huddleState（{state}）が保存と復元で変わる: 保存 {saved_state:?}、復元 {restored_state:?}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "記録の再生が合いません:\n{}",
        failures.join("\n")
    );
}
