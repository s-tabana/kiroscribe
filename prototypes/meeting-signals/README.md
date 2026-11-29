# 会議信号の試作

画面の文字を読まずに、ブラウザの会議を検出できるかを確かめる試作です。
製品のコードには入れません。

Chrome、Edge、Brave、Zen の拡張機能が、対象のページで次を捉えます。

- `getUserMedia` が返した音声トラックの開始、終了、`enabled` の変化
- `RTCPeerConnection` の `connectionState` の変化と、`close()` の呼び出し
- 音声トラックが `RTCRtpSender` に付いたことと、外れたこと
- 音声の `packetsSent` と `packetsReceived` が増え始めたことと、止まったこと
- タブを閉じたことと、URL の変化

背景のスクリプトが、種類、タブの ID、ホスト名、時刻を付けます。
Chrome、Edge、Brave ではサービスワーカーです。
Zen ではイベントページです。
Native Messaging のホストが、記録ファイルへ 1 行 1 件で追記します。
ホスト名は `com.kiroscribe.proto.meeting_signals` です。
記録ファイルは次の場所です。

`%LOCALAPPDATA%\kiroscribe-proto\signals.jsonl`
音声、ページの本文、URL のパス、クエリ、会議の名前は送りません。
SDP、IP アドレス、統計の数値、統計の ID、参加者の情報も送りません。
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
| `rtc-closed` | `connectionState` が `closed` になった。`close()` を呼んだときも含む |
| `audio-track-added` | 音声トラックが `RTCRtpSender` に付いた |
| `audio-track-removed` | 音声トラックが `RTCRtpSender` から外れた |
| `audio-send-started` | 音声の `outbound-rtp` の `packetsSent` が増え始めた |
| `audio-send-stopped` | その増加が止まった |
| `audio-recv-started` | 音声の `inbound-rtp` の `packetsReceived` が増え始めた |
| `audio-recv-stopped` | その増加が止まった |
| `tab-url-changed` | タブの URL が対象のホストになった |
| `tab-left` | 対象のホストから外れた。`host` は外れる前のホスト名 |
| `tab-removed` | 対象のホストを開いていたタブが閉じた |

同じホストのままパスだけが変わっても、`tab-url-changed` を書きます。
パス自体は書きません。
`RTCPeerConnection` が複数あると、その数だけ `rtc-` の行が出ます。
音声の送信側と、パケットの増減も、接続ごとに出ます。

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
- `connectionState` が `connected` でない間に、パケット数だけが変わった
- パケット数の増減が、3 秒の取得より短かった
- 背景のスクリプトがホスト名を覚える前に、タブが閉じた

`close()` は、`connectionstatechange` を出さないことがあります。
W3C の仕様では、出しません。
そのときは、包んだ `close()` が `rtc-closed` を出します。
ブラウザがイベントも出す場合は、`rtc-closed` は 1 件です。

`getStats` は、`connectionState` が `connected` の間だけ、3 秒ごとに呼びます。
`connected` の接続が無くなったときと、`closed` になったときに、タイマーを消します。
応答は、パケットが増えたか止まったかを読んだあと、保持しません。

音声トラックが disabled、muted、ended のとき、仕様は音声を送ることを禁じています。
このとき `audio-send-stopped` が出ても、退出とは限りません。
実装が仕様どおりに止めるかは、確認不可です。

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
ホストは、そのページの対象ホストです。
Teams では、対象に挙げた 3 つのホストのいずれかです。
表は、Chrome、Edge、Brave、Zen で同じです。
拡張機能が読み込まれている間だけ、行が出ます。
Zen を一時的なアドオンで使っているときは、ブラウザを終了すると拡張機能が外れます。
外れたあとは、行が出ません。
もう一度読み込むと、同じ表の行が出ます。

### 実測

確認日は 2026-11-29 です。
ブラウザは Zen 1.24.3b です。
エンジンは Gecko 160.0.1 です。
対象は、新しい信号を入れる前のコミット `1707998` です。
Google Meet の、新しい会議を作るページで測りました。
操作は、参加前の画面を開くことです。
そのあと「今すぐ参加」を押し、約 30 秒後に退出しました。

| 操作 | 出た行 |
| --- | --- |
| 参加前の画面を開いた | `tab-url-changed` が 3 件、`rtc-new` が 2 件、`rtc-connecting`、`rtc-connected`、`mic-started` が 3 件、`mic-disabled`、`mic-ended` |
| 「今すぐ参加」を押した | なし |
| 退出した | `mic-disabled` が 2 件、`mic-ended` が 2 件。`rtc-disconnected`、`rtc-failed`、`rtc-closed` は無し |

参加前の画面で、`RTCPeerConnection` は作られています。
`connectionState` は `connected` まで進んでいます。
参加の操作では、当時の種類は出ていません。
退出では、`connectionState` の行は出ていません。
当時の信号では、参加前の画面と参加中を見分けられません。
新しい信号は、この実測に含まれません。

### 呼び方と出る行

| 出来事 | 出る種類 | 根拠 |
| --- | --- | --- |
| タブの URL が対象のホストになった | `tab-url-changed` | 拡張機能の `tabs.onUpdated` |
| 対象のホストから外れた | `tab-left`。`host` は外れる前 | 同上 |
| 対象のタブを閉じた | `tab-removed` | 拡張機能の `tabs.onRemoved` |
| `getUserMedia` が音声トラックを返した | `mic-started` | そのトラックを監視する |
| 音声トラックの `enabled` が変わった | `mic-enabled` または `mic-disabled` | 同上 |
| 音声トラックが `ended` になった | `mic-ended` | 同上 |
| `connectionState` が変わった | 対応する `rtc-` | `connectionstatechange` |
| `close()` を呼んだ | `rtc-closed` | 下の「仕様」 |
| `addTrack` で音声トラックが送信側に付いた | `audio-track-added` | 下の「仕様」 |
| `addTransceiver` の引数が音声トラックだった | `audio-track-added` | 下の「仕様」 |
| `addTransceiver("audio")` だけで、トラックは付いていない | 出ない | 下の「仕様」 |
| `removeTrack` で音声トラックが外れた | `audio-track-removed` | 下の「仕様」 |
| `replaceTrack(null)` が成功し、音声トラックが外れた | `audio-track-removed` | 下の「仕様」 |
| `replaceTrack` が成功し、音声トラックが新たに付いた | `audio-track-added` | 下の「仕様」 |
| 音声トラックを、別の音声トラックへ置き換えた | 出ない | 送信側に音声が付いたままであるため |
| `connected` の接続で、音声の `packetsSent` が増えた | `audio-send-started` | 下の「仕様」。取得は 3 秒間隔 |
| 増えていた `packetsSent` が、次の取得で増えなかった | `audio-send-stopped` | 同上 |
| 音声の `packetsReceived` が増えた | `audio-recv-started` | 同上 |
| 増えていた `packetsReceived` が、次の取得で増えなかった | `audio-recv-stopped` | 同上 |
| `connectionState` が `connected` でなくなった | 増えていたパケットがあれば `audio-send-stopped` と `audio-recv-stopped` | 取得を止めるため |

`connected` になった直後の 1 回目は、基準の値です。
増減の行は、その次の取得から出ます。
同じ音声トラックのまま `replaceTrack` しても、着脱の行は出ません。

### 確認不可

| 場面 | 理由 |
| --- | --- |
| Google Meet の参加で、新しい信号が出るか | 参加の操作では、当時の種類が出ていません。新しい信号は未計測です |
| Google Meet の参加前に、音声の `packetsSent` が増えるか | 参加前に `connected` になることは実測しました。音声 RTP を送るかは未計測です |
| Google Meet の退出が `close()` を呼ぶか | 退出で `rtc-closed` は出ていません。`close()` はイベントを出さないため、この実測では呼び分けられません |
| Teams が参加や退出でどの API を呼ぶか | この環境では実測していません |
| Slack のハドル（`app.slack.com`）がどの API を呼ぶか | この環境では実測していません |
| Discord がどの API を呼ぶか | この環境では実測していません |
| Zoom の Web 版がどの API を呼ぶか | この環境では実測していません |
| 一人の会議で `audio-recv-started` が出るか | `packetsReceived` は、相手からの音声 RTP の数です。相手がいないときに増えるかは未計測です |
| 無音のあいだ `packetsSent` が増え続けるか | 仕様は、無音の送り方を決めていません |
| ミュートで `packetsSent` が止まるか | 仕様は、disabled、muted、ended の音声を送ってはならない、と書きます。実装が従うかは未計測です。従うなら `audio-send-stopped` は退出だけを意味しません |
| 参加前の画面と参加中を、どの信号が分けるか | 分けるには、参加の操作で送信側か `packetsSent` が変わる必要があります。Meet がそうするかは未計測です |

### 仕様

確認日は 2026-11-29 です。

`addTrack` は、音声トラックを `RTCRtpSender` の `[[SenderTrack]]` に入れます。
`addTransceiver` は、第 1 引数が音声トラックのとき、同じように入れます。
第 1 引数が `"audio"` のときは、トラックは null です。
出典は W3C の WebRTC、2025-03-13 版です。
節は `addTrack` と `addTransceiver` です。
https://www.w3.org/TR/2025/REC-webrtc-20250313/

`removeTrack` は、`[[SenderTrack]]` を null にします。
`replaceTrack` は、成功したときに `[[SenderTrack]]` を引数へ更新します。
引数が null のときは、送りません。
出典は同じ文書の `removeTrack` と `replaceTrack` です。
MDN の説明も、同じ動きです。
`addTrack` は、送るトラックを足します。
`removeTrack` は、そのトラックの送信を止めます。
`replaceTrack(null)` は、送信側を止めます。
https://developer.mozilla.org/en-US/docs/Web/API/RTCPeerConnection/addTrack
https://developer.mozilla.org/en-US/docs/Web/API/RTCPeerConnection/removeTrack
https://developer.mozilla.org/en-US/docs/Web/API/RTCRtpSender/replaceTrack

`track` が null のとき、`RTCRtpSender` は送りません。
音声トラックが ended、disabled、muted のいずれかなら、音声を送ってはなりません。
出典は同じ W3C 文書の `RTCRtpSender.track` です。

`close()` は `connectionState` を `closed` にします。
この代入は、イベントを出しません。
出典は同じ文書の「close the connection」の手順 11 です。
MDN は、`close()` が戻ったとき `signalingState` は `closed` だと書きます。
イベントの有無は、MDN のその節にはありません。
https://developer.mozilla.org/en-US/docs/Web/API/RTCPeerConnection/close

`packetsSent` は、その SSRC で送った RTP パケットの総数です。
再送を含みます。
`packetsReceived` は、受け取った RTP パケットの総数です。
`outbound-rtp` は、いま送っている RTP です。
`inbound-rtp` は、いま受け取っている RTP です。
`kind` が `audio` のものだけを見ます。
出典は W3C の WebRTC Statistics、2025-09-25 版です。
https://www.w3.org/TR/2025/CRD-webrtc-stats-20250925/
MDN の `packetsSent` と `packetsReceived` も、RTP パケットの総数だと書きます。
https://developer.mozilla.org/en-US/docs/Web/API/RTCOutboundRtpStreamStats/packetsSent
https://developer.mozilla.org/en-US/docs/Web/API/RTCInboundRtpStreamStats/packetsReceived

統計のオブジェクトは、SDP の応答のあと、`signalingState` が `stable` に戻ったときに作られます。
作られただけでは、パケットが増えたことにはしません。
カウンタが増えたときだけ、開始の行を出します。
出典は同じ統計の文書の、RTP 統計の寿命です。

取得は、`connectionState` が `connected` の接続だけです。
間隔は 3 秒です。
仕様は、間隔を決めていません。
この間隔は、ページの負荷を抑えるためのものです。
3 秒のあいだに 1 つも増えなければ、止まったとみなします。
それより短い増減は、行にならないことがあります。
無音のときにパケットを止めるかは、仕様に無く、確認不可です。
`connected` の接続が無くなったら、タイマーを消します。
1 つの接続に、重なった `getStats` は出しません。
応答から読むのは、`type`、`kind` または `mediaType`、`id`、`packetsSent`、`packetsReceived` だけです。
`id` は、次の増減の比較にだけ使い、記録しません。
候補、アドレス、SDP、パケット数の値は、記録しません。
応答のオブジェクトは、読み終わったら保持しません。
接続は `WeakRef` で指します。
タイマーが、ページの捨てた接続を生かし続けることはありません。
フレームにタイマーは 1 つです。
`connected` が 0 件なら、タイマーはありません。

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
