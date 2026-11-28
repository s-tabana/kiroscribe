# 会議信号の試作

画面の文字を読まずに、ブラウザの会議を検出できるかを確かめる試作です。
製品のコードには入れません。

Chrome または Edge の拡張機能が、対象のページで次を捉えます。

- `getUserMedia` が返した音声トラックの開始、終了、`enabled` の変化
- `RTCPeerConnection` の `connectionState` の変化
- タブを閉じたことと、URL の変化

サービスワーカーが、種類、タブの ID、ホスト名、時刻を付けます。
Native Messaging のホストが、記録ファイルへ 1 行 1 件で追記します。
ホスト名は `com.kiroscribe.proto.meeting_signals` です。
記録ファイルは次の場所です。

`%LOCALAPPDATA%\kiroscribe-proto\signals.jsonl`
音声、ページの本文、URL のパス、クエリ、会議の名前は送りません。
対象外のホスト名も書きません。

## 構成

| 場所 | 内容 |
| --- | --- |
| `extension/` | Chrome と Edge に読み込む Manifest V3 の拡張機能 |
| `bin/kiroscribe-meeting-signals-host.exe` | Windows 用の Native Messaging のホスト |
| `host/` | ホストのソース |
| `scripts/install.ps1` | 現在のユーザーへホストを登録する |
| `scripts/uninstall.ps1` | 登録とホストのファイルを外す |
| `scripts/show-signals.ps1` | `signals.jsonl` を時刻順に表示する |
| `slack-huddle-state.md` | Slack の `huddle_state` の確かめ方 |

拡張機能の ID は `cpmmoclnjpoikamdegnghkpjaoodjofd` です。
`manifest.json` の `key` により、読み込む場所が違っても ID は同じです。
秘密鍵は、リポジトリにありません。

## 記録の形

1 行が 1 件の JSON です。
フィールドは 4 つだけです。

| フィールド | 内容 |
| --- | --- |
| `kind` | 出来事の種類 |
| `tabId` | タブの ID |
| `host` | URL のホスト名 |
| `time` | UTC の時刻。例は `2026-11-29T01:23:45.678Z` |

```json
{"kind":"mic-started","tabId":12,"host":"meet.google.com","time":"2026-11-29T01:23:45.678Z"}
```

| 種類 | 意味 |
| --- | --- |
| `mic-started` | `getUserMedia` が音声トラックを返した |
| `mic-ended` | その音声トラックが `ended` になった |
| `mic-enabled` | `enabled` が true に変わった |
| `mic-disabled` | `enabled` が false に変わった |
| `rtc-new` | `connectionState` が `new` になった |
| `rtc-connecting` | `connectionState` が `connecting` になった |
| `rtc-connected` | `connectionState` が `connected` になった |
| `rtc-disconnected` | `connectionState` が `disconnected` になった |
| `rtc-failed` | `connectionState` が `failed` になった |
| `rtc-closed` | `connectionState` が `closed` になった |
| `tab-url-changed` | タブの URL が対象のホストになった |
| `tab-left` | 対象のホストから外れた。`host` は外れる前のホスト名 |
| `tab-removed` | 対象のホストを開いていたタブが閉じた |

同じホストのままパスだけが変わっても、`tab-url-changed` を書きます。
パス自体は書きません。
`RTCPeerConnection` が複数あると、その数だけ `rtc-` の行が出ます。

対象のホストは次です。

- `meet.google.com`
- `teams.microsoft.com`
- `teams.live.com`
- `teams.cloud.microsoft`
- `app.slack.com`
- `discord.com`
- `zoom.us` のサブドメイン。`app.zoom.us` を含みます。`zoom.us` そのものは含みません。

## 限界

ページの JavaScript は、MAIN の world と同じ場所で動きます。
ページは、同じ印の `postMessage` を送れます。
送った種類は、偽の出来事として記録されます。
タブの出来事は、サービスワーカーが作ります。
ページからは送れません。

次のときは、行が出ません。

- ページのワーカーの中で API を呼んだ
- `getDisplayMedia` だけを使った
- 対象のホスト以外のフレームで呼んだ
- ページが、包むより先に API の参照を保存した
- ページが `navigator.mediaDevices` を差し替えた
- ミュートが `enabled` を変えない
- サービスワーカーがホスト名を覚える前に、タブが閉じた

対象外へ移ったとき、移った先のホスト名は書きません。
`tab-left` の `host` は、移る前の対象ホストです。

## Windows に入れる

管理者の権限は要りません。
通常のユーザーの PowerShell で実行します。
管理者としては実行しません。
対象は、64 ビットの Chrome と Edge です。

1. Chrome と Edge を閉じます。
2. このフォルダで `scripts\install.ps1` を実行します。
3. Chrome で `chrome://extensions` を開きます。
4. デベロッパー モードをオンにします。
5. 「パッケージ化されていない拡張機能を読み込む」を選びます。
6. `extension` フォルダを指定します。
7. ID が次であることを確かめます。
   `cpmmoclnjpoikamdegnghkpjaoodjofd`
8. Edge で `edge://extensions` を開きます。
9. 同じフォルダを読み込みます。
10. ID が Chrome と同じであることを確かめます。
11. 会議のページを開き直します。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install.ps1
```

スクリプトは、実行ファイルとマニフェストを次のフォルダに置きます。

`%LOCALAPPDATA%\kiroscribe-proto\`

レジストリの既定の値は、そのマニフェストのパスです。
登録先は、Chrome と Edge の次のキーです。

`NativeMessagingHosts\com.kiroscribe.proto.meeting_signals`
どちらも `HKCU` です。
もう一度実行しても、同じファイルと同じ登録になります。
失敗したときに残る `.new` は、スクリプトが消します。

実行ファイルが使用中のときは、失敗します。
Chrome と Edge を閉じて、同じスクリプトをもう一度実行します。

## 外す

Chrome と Edge を閉じます。
両方から拡張機能を削除します。
次を実行します。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\uninstall.ps1
```

レジストリの登録と、コピーした実行ファイルとマニフェストを消します。
`signals.jsonl` は残します。
記録も消すときは、上の記録ファイルを削除します。

実行ファイルが使用中のときは、登録を外したあとで失敗します。
ブラウザを閉じて、同じスクリプトをもう一度実行します。

## 記録を見る

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\show-signals.ps1
```

時刻の昇順で表示します。
同じ時刻の行は、ファイルに書いた順です。
書き込みの途中の末尾行は、表示しません。
JSON として読めない行は、件数だけを表示します。
ファイルが無いときは、記録が無いと表示して終了します。

表示例です。

```text
2026-11-29T01:23:45.678Z  tab=12  meet.google.com  mic-started
```

## 場面と、API を使ったときに出る行

行は、ページがその API を呼んだときに出ます。
各製品が実際にその API を呼ぶかは、確認不可です。
表の行が無いときは、その API を使っていません。
ホストは、そのページの対象ホストです。
Teams では、対象に挙げた 3 つのホストのいずれかです。

| 場面 | 出る種類 | ホスト |
| --- | --- | --- |
| Google Meet の待機画面を開いた | `tab-url-changed` | `meet.google.com` |
| 待機画面が音声のプレビューで `getUserMedia` を呼んだ | `mic-started` | `meet.google.com` |
| 参加前に `RTCPeerConnection` を作らない | `rtc-connected` は出ない | `meet.google.com` |
| Google Meet に参加し、接続状態が進んだ | `rtc-connecting` のあと `rtc-connected` | `meet.google.com` |
| 参加まで `mic-started` が無い | 参加のときに `mic-started` | `meet.google.com` |
| ミュートし、音声トラックの `enabled` が false になった | `mic-disabled` | `meet.google.com` |
| ミュートをやめ、`enabled` が true になった | `mic-enabled` | `meet.google.com` |
| 退出し、音声トラックが `ended` になった | `mic-ended` | `meet.google.com` |
| 退出で `connectionState` が `disconnected`、`failed`、`closed` のどれかに変わった | 対応する `rtc-` の行 | `meet.google.com` |
| Google Meet のタブを閉じた | `tab-removed` | `meet.google.com` |
| 別のタブで次の待機画面を開いた | 新しいタブ ID の `tab-url-changed` | `meet.google.com` |
| その待機画面がプレビューで `getUserMedia` を呼んだ | 新しいタブ ID の `mic-started` | `meet.google.com` |
| 待機画面から対象外のサイトへ移った | `tab-left`。`host` は移る前のもの | `meet.google.com` |
| Teams のブラウザ版で会議のページを開いた | `tab-url-changed` | Teams の対象ホスト |
| Teams で音声を取得した | `mic-started` | Teams の対象ホスト |
| Teams で接続した | `rtc-connecting` のあと `rtc-connected` | Teams の対象ホスト |
| Teams でミュートし、`enabled` が変わった | `mic-disabled` または `mic-enabled` | Teams の対象ホスト |
| Teams で退出した | `mic-ended` と、変わった `rtc-` の行 | Teams の対象ホスト |
| Teams のタブを閉じた | `tab-removed` | Teams の対象ホスト |
| Slack のブラウザ版で `app.slack.com` を開いた | `tab-url-changed` | `app.slack.com` |
| Slack のハドルを開始し、音声を取得した | `mic-started` | `app.slack.com` |
| Slack のハドルが接続した | `rtc-connecting` のあと `rtc-connected` | `app.slack.com` |
| Slack のハドルを終了した | `mic-ended` と、変わった `rtc-` の行 | `app.slack.com` |
| Slack のタブを閉じた | `tab-removed` | `app.slack.com` |
| Discord のブラウザ版で `discord.com` を開いた | `tab-url-changed` | `discord.com` |
| Discord のボイスチャンネルに入り、音声を取得した | `mic-started` | `discord.com` |
| Discord のボイスチャンネルが接続した | `rtc-connecting` のあと `rtc-connected` | `discord.com` |
| Discord でミュートし、`enabled` が変わった | `mic-disabled` または `mic-enabled` | `discord.com` |
| Discord のボイスチャンネルを退出した | `mic-ended` と、変わった `rtc-` の行 | `discord.com` |
| Discord のタブを閉じた | `tab-removed` | `discord.com` |

前のタブの行は、別のタブを開いても残ります。
Slack の API での見方は、別の文書にあります。
文書は `slack-huddle-state.md` です。

## ホストを作り直す

`host/` でリリースビルドを作ります。
ターゲットは `x86_64-pc-windows-gnu` です。
リンカは `x86_64-w64-mingw32-gcc` です。
実行ファイルの置き場所は次です。

`bin/kiroscribe-meeting-signals-host.exe`

置いたあとで、`install.ps1` を実行します。

```text
cargo build --release --target x86_64-pc-windows-gnu
```
