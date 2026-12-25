//! 拡張機能から届く通知の形と、標準入力の読み取り。

use std::io::{Read, Write};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::process::BrowserProcess;
use crate::store::SignalStore;
use crate::{failed, HostError};

/// Chrome がホストへ渡す 1 件の上限のうち、このホストが受け取る上限。
pub const MAX_MESSAGE_BYTES: u32 = 1024 * 1024;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Message {
    Hello {
        version: String,
    },
    #[serde(rename = "page-start")]
    PageStart {
        #[serde(rename = "tabId")]
        tab_id: u64,
        #[serde(rename = "frameId")]
        frame_id: u64,
        host: String,
    },
    Mics {
        #[serde(rename = "tabId")]
        tab_id: u64,
        #[serde(rename = "frameId")]
        frame_id: u64,
        host: String,
        #[serde(rename = "micCount")]
        mic_count: u64,
        #[serde(rename = "connectionCount")]
        connection_count: u64,
    },
    #[serde(rename = "tab-left")]
    TabLeft {
        #[serde(rename = "tabId")]
        tab_id: u64,
        host: String,
    },
    #[serde(rename = "tab-closed")]
    TabClosed {
        #[serde(rename = "tabId")]
        tab_id: u64,
        host: String,
    },
}

impl Message {
    /// 形が合う通知だけを返す。合わないものは `None`（その 1 件を捨てる）。
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let object = value.as_object()?;
        let kind = object.get("kind")?.as_str()?;
        match kind {
            "hello" => {
                exact_keys(object, &["kind", "version"])?;
                let version = object.get("version")?.as_str()?;
                valid_version(version).then(|| Self::Hello {
                    version: version.to_string(),
                })
            }
            "page-start" => {
                exact_keys(object, &["kind", "tabId", "frameId", "host"])?;
                Some(Self::PageStart {
                    tab_id: id(object, "tabId")?,
                    frame_id: id(object, "frameId")?,
                    host: host(object)?,
                })
            }
            "mics" => {
                exact_keys(
                    object,
                    &[
                        "kind",
                        "tabId",
                        "frameId",
                        "host",
                        "micCount",
                        "connectionCount",
                    ],
                )?;
                Some(Self::Mics {
                    tab_id: id(object, "tabId")?,
                    frame_id: id(object, "frameId")?,
                    host: host(object)?,
                    mic_count: count(object, "micCount")?,
                    connection_count: count(object, "connectionCount")?,
                })
            }
            "tab-left" => {
                exact_keys(object, &["kind", "tabId", "host"])?;
                Some(Self::TabLeft {
                    tab_id: id(object, "tabId")?,
                    host: host(object)?,
                })
            }
            "tab-closed" => {
                exact_keys(object, &["kind", "tabId", "host"])?;
                Some(Self::TabClosed {
                    tab_id: id(object, "tabId")?,
                    host: host(object)?,
                })
            }
            _ => None,
        }
    }
}

fn exact_keys(object: &Map<String, Value>, keys: &[&str]) -> Option<()> {
    (object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))).then_some(())
}

fn id(object: &Map<String, Value>, key: &str) -> Option<u64> {
    let number = object.get(key)?.as_u64()?;
    (number <= MAX_SAFE_INTEGER).then_some(number)
}

fn count(object: &Map<String, Value>, key: &str) -> Option<u64> {
    id(object, key)
}

fn host(object: &Map<String, Value>) -> Option<String> {
    let host = object.get("host")?.as_str()?;
    is_target_host(host).then(|| host.to_string())
}

fn valid_version(version: &str) -> bool {
    let bytes = version.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
}

/// 対象のサイトのホスト名か。`zoom.us` そのものは対象にしない。
pub fn is_target_host(host: &str) -> bool {
    matches!(
        host,
        "meet.google.com"
            | "app.slack.com"
            | "discord.com"
            | "teams.microsoft.com"
            | "teams.live.com"
            | "teams.cloud.microsoft"
    ) || is_zoom_subdomain(host)
}

fn is_zoom_subdomain(host: &str) -> bool {
    let Some(prefix) = host.strip_suffix(".zoom.us") else {
        return false;
    };
    if prefix.is_empty() || prefix.ends_with('.') {
        return false;
    }
    prefix.split('.').all(valid_label)
}

fn valid_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

enum ReadOutcome {
    Eof,
    Full,
}

/// 標準入力の通知を、信号のファイルへ書く。標準出力には書かない。
pub fn consume<R: Read, W: Write>(
    input: &mut R,
    stdout: &mut W,
    store: &SignalStore,
    browser: &BrowserProcess,
    mut now: impl FnMut() -> String,
) -> Result<(), HostError> {
    let _stdout = stdout;
    loop {
        let mut len_buf = [0u8; 4];
        match read_exact_eof(input, &mut len_buf)? {
            ReadOutcome::Eof => return Ok(()),
            ReadOutcome::Full => {}
        }
        let len = u32::from_le_bytes(len_buf);
        if len == 0 || len > MAX_MESSAGE_BYTES {
            return Err(HostError::message("通知が大きすぎるか、長さが 0 です"));
        }
        let mut body = vec![0u8; len as usize];
        read_exact(input, &mut body)?;
        if let Some(message) = Message::parse(&body) {
            store.append(browser, &message, &now())?;
        }
    }
}

fn read_exact_eof<R: Read>(input: &mut R, buf: &mut [u8]) -> Result<ReadOutcome, HostError> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(ReadOutcome::Eof),
            Ok(0) => return Err(HostError::message("通知の長さが途中で切れました")),
            Ok(read) => filled += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(failed("通知を読めませんでした", err)),
        }
    }
    Ok(ReadOutcome::Full)
}

fn read_exact<R: Read>(input: &mut R, buf: &mut [u8]) -> Result<(), HostError> {
    match read_exact_eof(input, buf)? {
        ReadOutcome::Full => Ok(()),
        ReadOutcome::Eof => Err(HostError::message("通知が途中で切れました")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(message: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(message).expect("テストの通知は JSON になります");
        let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
        bytes.extend(body);
        bytes
    }

    fn browser() -> BrowserProcess {
        BrowserProcess {
            exe: "zen.exe".into(),
            pid: 10,
            started_at: "2026-11-29T00:00:00.000Z".into(),
        }
    }

    // [MTG-043][MTG-044][MTG-066]
    #[test]
    fn keeps_only_messages_with_the_expected_shape() {
        let cases = [
            json!({"kind":"hello","version":"0.4.3"}),
            json!({"kind":"page-start","tabId":3,"frameId":0,"host":"meet.google.com"}),
            json!({"kind":"mics","tabId":3,"frameId":1,"host":"app.zoom.us","micCount":1,"connectionCount":2}),
            json!({"kind":"tab-left","tabId":3,"host":"teams.live.com"}),
            json!({"kind":"tab-closed","tabId":3,"host":"discord.com"}),
        ];
        for message in cases {
            assert!(
                Message::parse(&serde_json::to_vec(&message).unwrap()).is_some(),
                "{message}"
            );
        }
        let rejected = [
            json!({"kind":"hello","version":"0.4.3","url":"https://meet.google.com/abc?x=1"}),
            json!({"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0,"title":"会議"}),
            json!({"kind":"mics","tabId":3,"frameId":0,"host":"zoom.us","micCount":1,"connectionCount":0}),
            json!({"kind":"page-start","tabId":-1,"frameId":0,"host":"meet.google.com"}),
            json!({"kind":"hello","version":"../secret"}),
            json!({"kind":"unknown"}),
            json!([]),
        ];
        for message in rejected {
            assert!(
                Message::parse(&serde_json::to_vec(&message).unwrap()).is_none(),
                "{message}"
            );
        }
    }

    // [MTG-044]
    #[test]
    fn writes_accepted_messages_and_does_not_touch_stdout() {
        let dir = tempfile_dir();
        let store = SignalStore::open(&dir);
        let mut input = Vec::new();
        input.extend(frame(&json!({"kind":"hello","version":"0.4.3"})));
        input.extend(frame(&json!({"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0,"title":"捨てる"})));
        input.extend(frame(&json!({"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0})));
        let mut stdout = BoomStdout;
        consume(
            &mut input.as_slice(),
            &mut stdout,
            &store,
            &browser(),
            || "2026-11-29T01:02:03.004Z".into(),
        )
        .unwrap();
        let text = std::fs::read_to_string(
            dir.join(crate::DATA_DIR)
                .join(crate::SIGNAL_DIR)
                .join(crate::SIGNALS_FILE),
        )
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(!text.contains("title"));
        assert!(!text.contains("meet.google.com/"));
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["receivedAt"], "2026-11-29T01:02:03.004Z");
        assert_eq!(first["browser"]["exe"], "zen.exe");
        assert_eq!(first["browser"]["pid"], 10);
        assert_eq!(first["message"]["kind"], "hello");
    }

    // [MTG-044]
    #[test]
    fn stops_before_allocating_an_oversized_message() {
        let dir = tempfile_dir();
        let store = SignalStore::open(&dir);
        let input = (MAX_MESSAGE_BYTES + 1).to_le_bytes().to_vec();
        let mut stdout = BoomStdout;
        let err = consume(
            &mut input.as_slice(),
            &mut stdout,
            &store,
            &browser(),
            || "2026-11-29T00:00:00.000Z".into(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("大きすぎる"));
    }

    struct BoomStdout;
    impl Write for BoomStdout {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            panic!("標準出力に書きました");
        }
        fn flush(&mut self) -> std::io::Result<()> {
            panic!("標準出力に書きました");
        }
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "kiroscribe-meeting-host-{}-{}",
            std::process::id(),
            unique()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn unique() -> u32 {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }
}
