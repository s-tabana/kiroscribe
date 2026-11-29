# 会議信号の試作

画面の文字を読まずに、ブラウザの会議を検出できるかを確かめる試作です。
製品のコードには入れません。

Chrome、Edge、Brave、Zen の拡張機能が、対象のページで次を捉えます。

- `getUserMedia` が返した音声トラックの開始、終了、`enabled` の変化
- `RTCPeerConnection` の `connectionState` の変化
- タブを閉じたことと、URL の変化

背景のスクリプトが、種類、タブの ID、ホスト名、時刻を付けます。
Chrome、Edge、Brave ではサービスワーカーです。
Zen ではイベントページです。
Native Messaging のホストが、記録ファイルへ 1 行 1 件で追記します。
ホスト名は `com.kiroscribe.proto.meeting_signals` です。
記録ファイルは次の場所です。

`%LOCALAPPDATA%\kiroscribe-proto\signals.jsonl`
音声、ページの本文、URL のパス、クエリ、会議の名前は送りません。
対象外のホスト名も書きません。

## 構成

| 場所 | 内容 |
| --- | --- |
| `extension/` | Chrome、Edge、Brave、Zen に読み込む Manifest V3 の拡張機能 |
| `bin/kiroscribe-meeting-signals-host.exe` | Windows 用の Native Messaging のホスト |
| `host/` | ホストのソース |
| `scripts/install.ps1` | 現在のユーザーの 4 つのブラウザへホストを登録する |
| `scripts/uninstall.ps1` | 登録とホストのファイルを外す |
| `scripts/show-signals.ps1` | `signals.jsonl` を時刻順に表示する |
| `slack-huddle-state.md` | Slack の `huddle_state` の確かめ方 |

Chrome、Edge、Brave の拡張機能の ID は `cpmmoclnjpoikamdegnghkpjaoodjofd` です。
`manifest.json` の `key` により、読み込む場所が違っても ID は同じです。
Zen の ID は `kiroscribe-proto-meeting-signals@kiroscribe.invalid` です。
`browser_specific_settings.gecko.id` で固定します。
秘密鍵は、リポジトリにありません。

## 背景のスクリプト

`manifest.json` の `background` には、`scripts` と `service_worker` の両方を書きます。
どちらも `service-worker.js` を指します。
このファイルは ES モジュールではありません。
`import` は無く、`background.type` は書きません。
省略したときの既定は classic です。
サービスワーカーの `install` と `activate` は使いません。

Firefox 系は `scripts` を使い、イベントページとして動かします。
`service_worker` は使いません。
Chrome 121 以降は `service_worker` を使います。
`scripts` は、読み込みを拒まず、警告にします。
Chrome 121 より前は、`scripts` があると読み込めません。
Edge と Brave に渡すのも、この `manifest.json` です。

1 つの `manifest.json` で、Firefox 系と Chrome 系の両方に対応します。
確認日は 2026-11-29 です。

| 文書 | 記載 |
| --- | --- |
| MDN の `background` | Firefox は `scripts` を使う。Chrome 121 以降は `scripts` を無視し、`service_worker` を使う |
| Chrome for Developers | Chrome 121 から `background.scripts` は警告になり、読み込みは続く |

MDN の節は「Browser support」と「Cross-browser Manifest V3 background scripts」です。
https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/background

Chrome for Developers の節は「Chrome 121: Unsupported "background" keys now issue a warning」です。
https://developer.chrome.com/docs/extensions/whats-new

Native Messaging は `runtime.connectNative` でつなぎます。
切断の通知は、Chrome では `runtime.lastError`、Firefox では `Port.error` です。
理由の文字列は、ホストのパスを含むことがあるため、残しません。
切れたあとの送信は、同じ関数で接続し直します。
イベントページが休止してポートが閉じたときも、同じです。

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

Firefox 128 以降は、content script の `world` に `MAIN` を指定できます。
この試作は、その指定を Chrome、Edge、Brave、Zen で共通に使います。
ページの JavaScript は、MAIN の world と同じ場所で動きます。
ページは、同じ印の `postMessage` を送れます。
送った種類は、偽の出来事として記録されます。
Firefox は、空の iframe に、`document_start` の時点では content script を入れません。
`run_at` が `document_start` でも同じです。
その iframe の中で、スクリプトより先に呼んだ API は、行になりません。
出典は MDN の `content_scripts` の `match_about_blank` です。
確認日は 2026-11-29 です。
https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/content_scripts

タブの出来事は、背景のスクリプトが作ります。
ページからは送れません。

次のときは、行が出ません。

- ページのワーカーの中で API を呼んだ
- `getDisplayMedia` だけを使った
- 対象のホスト以外のフレームで呼んだ
- ページが、包むより先に API の参照を保存した
- ページが `navigator.mediaDevices` を差し替えた
- ミュートが `enabled` を変えない
- 背景のスクリプトがホスト名を覚える前に、タブが閉じた

対象外へ移ったとき、移った先のホスト名は書きません。
`tab-left` の `host` は、移る前の対象ホストです。

## Windows に入れる

管理者の権限は要りません。
64 ビットの PowerShell で実行します。
Firefox は、HKCU の 64 ビット側を読みます。
管理者としては実行しません。
対象は、64 ビットの Chrome、Edge、Brave、Zen です。

1. Chrome、Edge、Brave、Zen を閉じます。
2. このフォルダで `scripts\install.ps1` を実行します。
3. 使うブラウザに、下の手順で拡張機能を読み込みます。
4. 会議のページを開き直します。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install.ps1
```

スクリプトは、実行ファイルと 2 つのマニフェストを次のフォルダに置きます。

`%LOCALAPPDATA%\kiroscribe-proto\`

Chromium 系のマニフェストは `com.kiroscribe.proto.meeting_signals.json` です。
`allowed_origins` に、Chrome の拡張機能の ID を書きます。
Firefox 系のマニフェストは `com.kiroscribe.proto.meeting_signals.firefox.json` です。
`allowed_extensions` に、Zen の ID を書きます。
レジストリの既定の値は、指すマニフェストのパスです。
どれも `HKCU` です。

| ブラウザ | キー | マニフェスト |
| --- | --- | --- |
| Chrome | `Software\Google\Chrome\NativeMessagingHosts\com.kiroscribe.proto.meeting_signals` | Chromium 系 |
| Edge | `Software\Microsoft\Edge\NativeMessagingHosts\com.kiroscribe.proto.meeting_signals` | Chromium 系 |
| Brave | `Software\Chromium\NativeMessagingHosts\com.kiroscribe.proto.meeting_signals` | Chromium 系 |
| Brave | `Software\Google\Chrome\NativeMessagingHosts\com.kiroscribe.proto.meeting_signals` | Chromium 系 |
| Zen | `Software\Mozilla\NativeMessagingHosts\com.kiroscribe.proto.meeting_signals` | Firefox 系 |
| Zen | `Software\Zen Team\NativeMessagingHosts\com.kiroscribe.proto.meeting_signals` | Firefox 系 |

Brave が先に読むキーは `Software\Chromium\NativeMessagingHosts` です。
次に読むキーは `Software\Google\Chrome\NativeMessagingHosts` です。
Zen が `Software\Mozilla\NativeMessagingHosts` を読むかは、確認不可です。
Zen の公式の文書とソースには、レジストリの場所の記載がありません。
`Software\Zen Team\NativeMessagingHosts` は、Zen のベンダー名から採った候補です。
この候補を Zen が読むかも、確認不可です。
スクリプトは、両方に登録します。

もう一度実行しても、同じファイルと同じ登録になります。
入れる処理と外す処理が重なったときは、あとから実行した方が最大 60 秒待ちます。
待てなければ失敗します。
失敗したときは、同じスクリプトをもう一度実行します。
失敗したときに残る `.new` は、スクリプトが消します。

実行ファイルが使用中のときは、失敗します。
4 つのブラウザを閉じて、同じスクリプトをもう一度実行します。

### Chrome と Edge

1. Chrome で `chrome://extensions` を開きます。
2. デベロッパー モードをオンにします。
3. 「パッケージ化されていない拡張機能を読み込む」を選びます。
4. `extension` フォルダを指定します。
5. ID が `cpmmoclnjpoikamdegnghkpjaoodjofd` であることを確かめます。
6. Edge で `edge://extensions` を開き、同じフォルダを読み込みます。
7. ID が Chrome と同じであることを確かめます。

Chrome と Edge は、`browser_specific_settings` を使いません。
警告が出ても、読み込みは続きます。
Chrome 121 以降は、`background.scripts` の警告が出ても、読み込みは続きます。
使うのは `service_worker` です。

### Brave

Chrome 用の同じ `extension` フォルダを読み込みます。

1. `brave://extensions` を開きます。
2. デベロッパー モードをオンにします。
3. 「パッケージ化されていない拡張機能を読み込む」を選びます。
4. `extension` フォルダを指定します。
5. ID が `cpmmoclnjpoikamdegnghkpjaoodjofd` であることを確かめます。

### Zen

署名の無い拡張機能は、一時的なアドオンとして読み込みます。
ブラウザを終了すると外れます。
会議の前に、もう一度読み込みます。
ホストの登録は、読み込み直してもそのままでよいです。

1. `about:debugging#/runtime/this-firefox` を開きます。
2. 「一時的なアドオンを読み込む」を選びます。
3. `extension\manifest.json` を指定します。
4. ID が `kiroscribe-proto-meeting-signals@kiroscribe.invalid` であることを確かめます。

Zen は `key` を使いません。
警告が出ても、読み込みは続きます。
ID は `browser_specific_settings.gecko.id` です。
Zen は `background.scripts` を使い、イベントページとして動かします。
読み込むファイルは `extension\manifest.json` のままです。

終了後も残すときは、次の手順です。

1. `about:config` を開きます。
2. `xpinstall.signatures.required` を false にします。
3. `extension` フォルダの中身を zip にします。
4. zip の直下に `manifest.json` が来るようにします。
5. 拡張子を `xpi` にします。
6. `about:addons` を開きます。
7. 歯車から「ファイルからアドオンをインストール」を選びます。
8. その xpi を指定します。
9. ID が Zen の ID であることを確かめます。

Zen の初期値では、`xpinstall.signatures.required` は true です。
false にすると、署名の無い xpi を常設で入れられます。

## 外す

Chrome、Edge、Brave、Zen を閉じます。
読み込んだ拡張機能を削除します。
Zen の一時的なアドオンは、ブラウザを終了すると外れます。
次を実行します。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\uninstall.ps1
```

レジストリの登録と、コピーした実行ファイルと 2 つのマニフェストを消します。
`signals.jsonl` は残します。
記録も消すときは、上の記録ファイルを削除します。

実行ファイルが使用中のときは、登録を外したあとで失敗します。
4 つのブラウザを閉じて、同じスクリプトをもう一度実行します。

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
表は、Chrome、Edge、Brave、Zen で同じです。
拡張機能が読み込まれている間だけ、行が出ます。
Zen を一時的なアドオンで使っているときは、ブラウザを終了すると拡張機能が外れます。
外れたあとは、行が出ません。
もう一度読み込むと、同じ表の行が出ます。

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

実行ファイルは、4 つのブラウザで同じものを使います。
届くメッセージの長さと JSON の形は同じです。
`host/` でリリースビルドを作ります。
ターゲットは `x86_64-pc-windows-gnu` です。
リンカは `x86_64-w64-mingw32-gcc` です。
実行ファイルの置き場所は次です。

`bin/kiroscribe-meeting-signals-host.exe`

置いたあとで、`install.ps1` を実行します。

```text
cargo build --release --target x86_64-pc-windows-gnu
```
