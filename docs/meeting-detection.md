# 会議の検出の設計

Windows での会議の自動検出の設計です。
会議の開始と終了を、画面の文字を読まずに、アプリとブラウザが出す信号で決めます。
項目は [mtg.md](spec/mtg.md) にあります。

## 方針

- 画面の文字（UI Automation で読む部品の名前、窓やタブの題）は、検出に使わない。
- 参加前の画面（Google Meet の待機画面など）も、会議中として扱う。
- 動作の基準は、開発者が用意する Windows の PC（Zen・Brave と、Store 版の Slack）とし、本文ではこれを基準の PC と呼ぶ。

ほかの PC での確認は、基準の PC で動いてから行います。

## 信号と開始・終了

| 会議 | 信号 | 開始 | 終了 |
| --- | --- | --- | --- |
| ブラウザの会議 | Kiroscribe の拡張機能の通知 | 会議のサイトのタブで、マイクのトラックが使用中になる | タブのトラックがすべて終わる。タブを閉じるか、会議のサイトから移る。通知が途絶える |
| Slack のデスクトップ版 | Slack のログ（参加・退出・`huddleState`）と、slack.exe の録音セッション | 参加の行（`sh_room_join`）があり、`huddleState` が `STARTED`（未取得のときは録音セッションが Active） | `huddleState` が `STARTED` でなくなる（未取得のときは録音セッションが Active でなくなる）。退出の行（録音セッションが Active で、`huddleState` が `STARTED` か、未取得ですでに参加中の間は除く）。slack.exe が終わる |
| Zoom のデスクトップ版 | 会議の窓のクラス名と、マイクの使用 | どちらかがある | どちらも無くなる |
| Teams・Discord のデスクトップ版 | マイクの使用 | 使用中になる | 使用が終わる |

マイクの使用は、Windows が記録しているマイクの使用状況（ConsentStore。MTG-020）と、入力デバイスの録音セッションが Active であること（MTG-064）の、どちらからでも読みます。
ConsentStore の読み方は、Microsoft の公式の文書にありません。
いまの製品で使っている読み方を、そのまま使います。
録音セッションは、Core Audio の `AudioSessionState` を読みます。
Active のときだけ、MTG-055 のアプリの候補にします。
Slack のハドルは、録音セッションだけでは候補にしません。
slack.exe が Active であることは、次の 4 つの条件にだけ使います。

- `huddleState` が未取得の参加の行を候補にする条件。
- 退出の行のあとで、`huddleState` が `STARTED` の間か、未取得ですでに参加中の間に、候補を残す条件。
- 共有の行による参加を、もう一方のログの行で終わらせない条件。
- 参加中の専用ログを外した後も会議を続ける条件。

### 経過時間の計測

録音前の確認の 60 秒と、確認を断った通話の終了猶予は、単調時計（`Instant`）で測ります。
録音時間と無音の時間、録音中の確認への回答を待つ時間も、同じ時計で測ります。
確認への回答は、最初に取得した PC の時刻を基準に単調時計で求めた期限で照合します。
同じ時刻に時計を戻しても、前の確認と次の確認を区別できます。

## 信号が取れないとき

| 取れない場合 | 扱い |
| --- | --- |
| 拡張機能が入っていないブラウザ | そのブラウザの会議は検出しない。そのブラウザがマイクを使ったときに、一度だけ知らせる |
| Slack を入れていない | Slack の信号が無いものとして、ほかの信号で判定する |
| Slack のログが見つからない | Slack のマイクの使用で検出する（いまの方法） |
| 見つかった Slack のログに対応する起動時刻を確認できない | Slack のマイクの使用での検出を続ける |
| Slack のログの形が変わった | 変わったとみなした時から、Slack のマイクの使用で検出する |
| 録音セッションの一覧が読めない、または読み残す | 会議が無いとはみなさない。直前に読み切れた一覧を 60 秒使う。60 秒を過ぎたら、その一覧は使わない。読み残しは、会議の終了の判定に使わない |

## 判定の組み合わせ

各信号から、いま参加中の会議の候補を作ります。
候補は、サービス（ノートの題に使う会議の名前）と、識別を持ちます。
識別は、ブラウザの会議ではブラウザのプロセスとタブ、デスクトップのアプリではアプリです。

| 段階 | 決め方 | 項目 |
| --- | --- | --- |
| 開始 | 同じサービスの候補が 4 秒続いたら、開始とする | MTG-007 |
| 続き | 始めた会議と同じサービスの候補がある間は、続いているとみなす。識別が同じでも、サービスが違う候補は続きにしない | MTG-041 |
| 終了 | 続きの候補が無くなってから 20 秒たったら、終了とする（録音セッションだけを根拠にした会議で録音中のあいだは 5 分。途中で別の根拠が加わったときは 20 秒） | MTG-008 |
| 優先 | デスクトップのアプリとブラウザの候補が同時に出たら、デスクトップのアプリとする（ただし、録音セッションだけを根拠にしたデスクトップの候補は、確定根拠のあるデスクトップの候補とブラウザの会議より下にする） | MTG-006 |
| 切り替え | 終了の猶予の間に、別のサービスの候補が 4 秒続いたら、前の会議を終えて次の会議を始める。録音していない録音セッションだけの会議が続いている間に、別のアプリの録音セッション以外の候補が 4 秒続いたときも切り替える | MTG-010 |

調べる間隔は、いまと同じ 2 秒です。
実行中は単調時計で経過時間を測ります。
対象は開始・切り替えの確定、終了の猶予、録音セッション一覧の保持です。
Slack のログの判定に使う待ち時間も単調時計で測ります。
対象は起動直後の猶予、ログが見つからないときの猶予、再検索の間隔、マイクの使用の 60 秒、開始の確定の判定、終了の猶予です。
PC の時計の変更は反映せず、スリープ中の時間を含めます。
保持期限を過ぎた一覧は再利用しません。
Slack のログと拡張機能の通知は、2 秒ごとに、前回の続きから読みます。
Slack はログとマイクのどちらから候補を作っても、同じ識別にします。

## ブラウザの会議

### 拡張機能の動き

拡張機能は Manifest V3 で、Chromium 系と Firefox 系に同じものを使います。
会議のサイトのページの中（`world: MAIN`）で、`getUserMedia` を包みます。
返した音声のトラックのうち、終わっていないものをフレームごとに数えます。

- ミュート（`enabled` が false）のトラックも、使用中として数える。
- `stop()` で終えたトラックは `ended` のイベントを出さないため、`readyState` を 0.5 秒ごとに確かめる。
- `RTCPeerConnection` の接続中の数も送るが、判定には使わず、記録だけに残す。

`world: MAIN` は、Chrome 111 以降と Firefox 128 以降で使えます。
Zen は Gecko 160 のため、使えます（基準の PC で確認。2026-11-29）。

### ページから isolated への受け渡し

MAIN は、ページの `window.postMessage` でマイクの数と接続中の数を送ります。
isolated は、`window` の `message` だけを背景へ渡します。
渡す条件は、`event.source` が `window` であることです。

Firefox の content script では、`globalThis` は `window` と別のオブジェクトです。
`globalThis` は `window` を継承します。
このオブジェクトで受けると、MAIN の `message` は比較に合わず、捨てられます。
Chromium 系と Firefox 系のどちらも、受け側は `window` にします。

スクリプトの先頭で、その時点の `window.addEventListener` を変数に取り、その関数で登録します。
マニフェストの `run_at` は `document_start` です。
Chrome では、`document_start` はページのほかのスクリプトより前です。
登録のあとで `window.addEventListener` を差し替えても、登録済みの受け手は残ります。
content script は、ページが差し替えた組み込みのプロパティではなく、元のプロパティを見ます。

### ほかのスクリプトとの共存

`getUserMedia` と `RTCPeerConnection` は、この拡張機能が包んだ関数だけを再入とみなします。
包んだ関数には、`Symbol.for` の印を付けます。
印がある関数は、重ねて包みません。
ページの `__kiroscribeMeetingSignals` があっても、それだけでは戻りません。
ほかのスクリプトが先に `getUserMedia` を包んでいても、その外側を包みます。
返った音声トラックは、そのフレームの集まりへ 1 回だけ入れます。

包んだあとで、`__kiroscribeMeetingSignals` を立てます。
同じ旗を見る古いコピーは、そこで戻ります。
この拡張機能の判定には、その旗を使いません。

`world: MAIN` は、ページと JavaScript の世界を共有します。
ページは、印と旗を読めます。
文字列の旗だけで戻ると、この拡張機能が包んでいなくても数を送りません。

### 通知の形

| 種類 | 送る時 | 中身 |
| --- | --- | --- |
| `hello` | 背景のスクリプトがホストにつないだとき | 拡張機能の版 |
| `page-start` | 会議のサイトのフレームで、ページが始まったとき | タブ、フレーム、ホスト名 |
| `mics` | マイクの数か接続中の数が変わったときと、マイクがある間の 5 秒ごと | タブ、フレーム、ホスト名、マイクの数、接続中の数 |
| `tab-left` | タブが会議のサイトから別のサイトに移ったとき | タブ、移る前のホスト名 |
| `tab-closed` | 会議のサイトを開いていたタブを閉じたとき | タブ、ホスト名 |

タブ・フレーム・ホスト名は、背景のスクリプトが、送り元の情報（`sender`）から付けます。
ページから届いた値のうち、使うのはマイクの数と接続中の数だけです。
URL のパスとクエリ、窓やタブの題、音声、会議の名前は送りません。

### 対象のサイト

| ホスト名 | サービス |
| --- | --- |
| `meet.google.com` | Google Meet |
| `app.slack.com` | Slack ハドル |
| `discord.com` | Discord |
| `teams.microsoft.com`・`teams.live.com`・`teams.cloud.microsoft` | Teams |
| `zoom.us` のサブドメイン（`app.zoom.us` など） | Zoom |

### 候補の出し方と消し方

マイクの数が 1 以上のタブを、そのサイトのサービスの候補にします。
次のどれかが起きたら、そのタブの候補を消します。

- マイクの数が 0 になった、タブを閉じた、タブが会議のサイトから移った。
- タブの最上位のフレームで、ページが始まり直した（再読み込みなど）。
- そのブラウザのプロセスが終わった。

フレームの通知が 75 秒届かないときは、そのフレームのマイクの数を 0 とします。
Chrome は、WebRTC を使っていないページを 5 分隠すと、タイマーを 1 分に 1 回まで間引きます。
待機画面のタブを隠しても、通知の途絶で会議を終えないための長さです。

拡張機能 0.5.2 以降は、定期通知の間隔を単調時計（`performance.now()`）で測ります。
PC の時計が戻っても、5 秒ごとの通知を続けます。
Kiroscribe は通知を受けた時点で、同じプロセスから届いた `hello` の版を調べます。
プロセスはプロセス ID と起動時刻で区別します。

`hello` の版がすべて 0.5.2 以上なら、単調時計（`Instant`）でも経過時間を測ります。
起動時も追記時も、単調時計では通知を読んだ時点から 75 秒を測ります。
PC の時計と単調時計で測った時間のうち、長いほうで期限を判定します。
拡張機能の停止後にアプリを再起動し、時計が戻ると、受信から失効まで最長約 150 秒かかります。
受信時刻は記録にそのまま残します。

古い版では時計が戻ると、定期通知もその分だけ遅れます。
`hello` が届く前は、PC の時計だけを使います。
0.5.2 未満の版や版が不明な `hello` が一度でも届いた場合も同様です。
この場合は、プロセスが終了するまで PC の時計だけを使います。
同じプロセスのすべてのプロファイルに、この判定を適用します。
拡張機能を入れ直しても、開いているページには古い版が残ることがあります。
入れ直した後は、ブラウザを起動し直すと単調時計を使うようになります。

Kiroscribe を起動したときは、直近 75 秒に受け取った通知から、タブの状態を戻します。
版の判定には、切り替え前後のファイルに残るすべての `hello` を時刻によらず使います。
設定画面の接続状態には、プロセスごとに最後の版を使います。
どちらも、いま動いているプロセスの通知だけを使います。
ファイルが 2 回切り替わって古い `hello` が消えると、アプリの再起動後は旧版の使用を判別できません。

基準の PC の Zen では、待機画面を開いたときにマイクのトラックが使用中になりました。
退出したときに、トラックが終わりました（2026-11-29）。

### Native Messaging のホスト

ホストは、Kiroscribe の本体とは別の、小さな実行ファイルです。
ブラウザから届いた通知を確かめ、信号のファイルに 1 行ずつ追記します。
Kiroscribe は、信号のファイルを 2 秒ごとに続きから読みます。

| 決めごと | 内容 |
| --- | --- |
| 本体と分ける理由 | 本体は、2 つ目の起動を 1 つ目に渡して終わる作り（`tauri-plugin-single-instance`）で、ホストとして動けない。ブラウザが使用中の実行ファイルは、更新で上書きできない |
| 置き場所 | Kiroscribe が起動時に、`%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-host\<版>\` へ写して登録する（「登録先」）。使用中の古い版は、使われなくなってから消す |
| 信号のファイル | `%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-signals\signals.jsonl`。1MB を超えたら `signals.1.jsonl` に回し、回す前のファイルの `hello` の行を、ブラウザのプロセスごとに最後の 1 行だけ新しいファイルの頭に写す。複数のブラウザのホストは、名前付きのミューテックスで順に書く |
| 届いた通知の確かめ | 1 件は 1MB まで。種類・番号・ホスト名の形が合わないものは捨てる |
| ブラウザの識別 | ホストの親のプロセス（`cmd.exe` のときはその親）の、実行ファイルの名前とプロセス ID と起動時刻（`GetProcessTimes`）。プロセス ID が使い回されても、別のプロセスと取り違えない |

Chrome は、`connectNative` でつないでいる間、背景のサービスワーカーを止めません（Chrome 105 以降）。
Firefox 系は、背景のスクリプトが休むと、ホストとの接続を閉じます。
5 秒ごとの通知が背景のスクリプトを起こし、ホストにつなぎ直します。

### 登録先

ホストの名前は `dev.kiroscribe.meeting_signals` です。
Chromium 系と Firefox 系では、許す拡張機能を書くキーが違うため、ホストのマニフェストを 2 つ置きます。
どちらも `name`・`description`・`path`・`type`（`stdio`）を持ち、`path` は今の版のホストの実行ファイルのフルパスです。

| マニフェスト | 許す拡張機能のキー | 値 |
| --- | --- | --- |
| `browser-host\chromium.json` | `allowed_origins` | `chrome-extension://<Chromium 系の拡張機能の ID>/` だけ（ワイルドカードは使えない） |
| `browser-host\firefox.json` | `allowed_extensions` | Firefox 系の拡張機能の ID（`browser_specific_settings.gecko.id`）だけ |

各キーの既定の値には、対応するマニフェストのフルパスを書きます。

| キー（HKCU） | 書くマニフェスト | 読むブラウザ | 根拠 |
| --- | --- | --- | --- |
| `Software\Google\Chrome\NativeMessagingHosts\<名前>` | `chromium.json` | Chrome。Edge と、Chrome の名前でない Chromium 系も、最後にここを読む | Chrome の文書、Edge の文書、Chromium のソース |
| `Software\Microsoft\Edge\NativeMessagingHosts\<名前>` | `chromium.json` | Edge が最初に読む | Edge の文書 |
| `Software\Chromium\NativeMessagingHosts\<名前>` | `chromium.json` | Chrome の名前でない Chromium 系のビルドが最初に読む | Chromium のソース |
| `Software\Mozilla\NativeMessagingHosts\<名前>` | `firefox.json` | Firefox と Zen | MDN の文書、Firefox のソース。Zen のソースに、この場所の変更は無い |

- Kiroscribe は起動のたびに、2 つのマニフェストと 4 つのキーの値を確かめ、違うものだけを書き直す。
- マニフェストは、一時ファイルに書いてから置き換える。失敗したときは一時ファイルを消す。
- アンインストールのときに、4 つのキーと 2 つのマニフェストとホストを消す。

Brave がどちらの名前のビルドかは確認不可です。
Brave は、`Software\Chromium` か `Software\Google\Chrome` のどちらかを読みます。
どちらにも登録するので、Brave でもホストを起動できます。

### 拡張機能の配り方

| ブラウザ | 入れ方 | 再起動のあと |
| --- | --- | --- |
| Brave・Chrome・Edge | Kiroscribe のインストール先にある拡張機能のフォルダを、デベロッパー モードで「パッケージ化されていない拡張機能」として読み込む | Brave で残るかは、実測で確かめる |
| Zen・Firefox | 同梱の `browser-extension/signed/kiroscribe-meeting-signals.xpi` を、`about:addons` の「ファイルからアドオンをインストール」で入れる | 署名があるので残る |

- 拡張機能の ID は固定する（Chromium 系は `manifest.json` の `key`、Firefox 系は `browser_specific_settings.gecko.id`）。
- 拡張機能の中身を変えるときは、`manifest.json` の `version` を上げてから `node scripts/sign-browser-extension.mjs` で署名し直し、できた xpi を同じ変更でリポジトリに置く。アプリの版とは別に上げる。addons.mozilla.org は、同じ版を署名し直せないためです。手順は [development.md](development.md) の「Zen の署名」です。
- CI は、署名済みの xpi の中身と、拡張機能のソースが一致することを確かめる。
- 拡張機能が `hello` で送る版が、同梱の `manifest.json` の `version` より古いときは、設定の画面で知らせる。この版は、アプリの版とは限らない。

Firefox の通常の版は、署名の無い拡張機能を、一時的なアドオンとしてしか入れません。
Chrome の Windows 版は、レジストリで入れさせる拡張機能を、Chrome ウェブストアのものに限ります。
Chrome ウェブストアには、この設計では載せません。

### 拡張機能が無いブラウザ

拡張機能が無いブラウザの会議は、検出しません。
ブラウザがマイクを使い、いま動いているそのブラウザのプロセスから `hello` が届いていないときに知らせます。
知らせは、Kiroscribe を起動してから、ブラウザごとに 1 回だけです。
会議の自動検出がオフのとき、録音中、会議が終わったかの確認を出している間は、知らせず、1 回にも数えません。

ブラウザがマイクを使ったことは、ConsentStore で読みます。
ブラウザの窓やタブの題は、読みません。

## Slack のデスクトップ版

Slack のハドルは、Slack 自身のログで検出します。
Slack の API（`users.profile.get` の `huddle_state`）は使いません。
利用者が管理していないワークスペースのハドルも検出するためです。

### ログの場所

| Slack の種類 | ログ | 確認 |
| --- | --- | --- |
| Microsoft Store 版 | `%LOCALAPPDATA%\Packages\91750D7E.Slack_<発行元の ID>\LocalCache\Roaming\Slack\logs\default\webapp-console.log` | 基準の PC で確認（2026-11-28） |
| MSIX 版 | `%LOCALAPPDATA%\Packages\com.tinyspeck.slackdesktop_<発行元の ID>\LocalCache\Roaming\Slack\logs\default\webapp-console.log` | 確認不可 |
| 通常のインストーラの版 | `%APPDATA%\Slack\logs\default\webapp-console.log` | 確認不可 |

Windows 10 バージョン 1903 以降でファイルの仮想化が有効なときは、新しく作る AppData のファイルがパッケージ専用の場所に入ります。
すでに AppData にあるファイルは、元の場所のまま更新できます。 [Microsoft Learn「パッケージ版の AppData 操作」](https://learn.microsoft.com/windows/msix/desktop/desktop-to-uwp-behind-the-scenes#appdata-operations-on-windows-10-version-1903-and-later)
見つかったログは場所ごとに独立に読み、どれかで参加中なら参加中とします。
通常版とパッケージ版を両方動かす PC で、どちらで参加しても検出するためです。
動いている Slack が書くログがある間は、動いている Slack のログを 2 秒ごとに、ほかの場所のログを 60 秒ごとに探します。
ログが見つからずにマイクの使用で判定している間は、60 秒ごとに探し直します。
専用ログの消失中にマイクで開始が確定した場合は、2 秒ごとに専用ログの復帰を調べます。
監視中に 20 秒以上見つからず、読み取りの対象から外した専用ログも調べます。
聞くだけに切り替えた回も、復帰したログを先に確認します。
マイクの使用で判定しているときは、Slack がマイクを使っている間を参加中として扱います。

判定の様子には、1 つのログを出します。
参加中のログ、最後に行を読んだログ、更新の時刻が最も新しいログの順に選びます。
出すログの場所が変わった回に、`meeting.slack.log_switched` を記録します。
記録する欄は、新しい場所の種類（`location`）だけです。
ZIP にも `store`（Microsoft Store 版）、`msix`（MSIX 版）、`regular`（通常版）のいずれかを残します（LOG-005・LOG-011）。

### 読む行

ID を伏せた例です。

```text
[11/28/26, 13:22:33:500] info: [HUDDLES] updateActiveHuddleReference huddleState STARTED, substate …, optimisticState …
[11/28/26, 13:22:33:760] info: [HUDDLES] (T…) sh_room_join, channelId: C…, participants: 1
[11/28/26, 13:40:26:408] info: [HUDDLES] (T…) sh_room_leave, channelId: C…, participants: 0
```

- `[HUDDLES]` と `sh_room_join,` を含む行を、参加とする。
- `[HUDDLES]` と `sh_room_leave,` を含む行を、退出とする。
- `huddleState` の行は記録に残す。状態の名前は、参加中の判定に使う（退出の行のあとと、マイクの使用へ切り替えるときの参加中を含む）。参加の行では、`STARTED` のとき、または `huddleState` が未取得で `slack.exe` の録音セッションが Active のときに参加中とする（退出の行のあとは、録音セッションが Active で、`STARTED` か、未取得ですでに参加中の間だけ参加中を残す）。

基準の PC の実測（2026-11-28）で、参加と退出の行は実際の操作の時刻と合いました。
ほかのハドルの招待では、参加の行は出ませんでした。
行の先頭の時刻は、PC の時刻として読みます。

### ハドルに参加中の判定

次のどれかの間を、参加中とします。

- 最後の参加の行のあとに退出の行が無く、その参加の行の時刻より前から動いている `slack.exe` があり、直近の `huddleState` が `STARTED` である（このときは録音セッションが Active であることは要らない）。
- 最後の参加の行のあとに退出の行が無く、その参加の行の時刻より前から動いている `slack.exe` があり、`huddleState` が未取得で、読み取れた録音セッションに `slack.exe` が Active である。
- 退出の行がある。直近の `huddleState` が `STARTED` である。読み取れた録音セッションに `slack.exe` が Active である。参加の行の時刻より前から `slack.exe` が動いている。

`sh_room_join,` と `sh_room_leave,` は、ほかの参加者がハドルへ参加・退出したときにも出力されます。
そのため、`huddleState` が `STARTED` 以外の状態（`NOT_STARTED`・`PENDING`・`ENDING`・`SURVEY` など）のときは、参加の行があっても参加中にしません。
`huddleState` が未取得の参加の行では、録音セッションの信号が無いとき、一覧を開けないとき、または `slack.exe` が Active でないときは参加中にしません。

`huddleState` が未取得のときは、退出の行が自分の退出かほかの人の退出かを区別できません。
参加中が 4 秒以上（会議の開始を確定する時間）続いていれば、退出の行を保留し、録音セッションが Active の間は参加中を続けます。
マイクの使用での判定で開始が確定した会議も、ログでの判定に戻った後は同じ扱いにします。
開始が確定した後は、参加中が終わるまで、PC の時計が戻っても確定したものとして扱います。
録音セッションが Active でなくなったとき、Slack が終了したとき、`huddleState` の行を読んだときは、保留した退出の行で判定し直します。
退出の行の後に、新しく参加中にはしません。
ハドルの外の音声の録音で、会議が始まることを防ぐためです。

`huddleState` が未取得のときは、次の制限があります。

| 場面 | 動き |
| --- | --- |
| 参加中に Kiroscribe を起動し直し、最後の行が退出である | Slack が 60 秒続けてマイクを使うまで始まらない。聞くだけの参加は始まらない |
| 最後の行がほかの人の参加で、ハドルの外で音声を録音する | 録音が始まり、音声の録音が終わると止まる |

調査のたびに、同じ Windows セッションの `slack.exe` を対象にします。
`WTSEnumerateProcessesExW`（セッションを指定してプロセスを列挙する Windows API）で、実行ファイルを開く前にセッション ID を取得します。
列挙に失敗したときは、プロセスのスナップショットから `ProcessIdToSessionId` でセッション ID を確認します。
ほかのセッションと、セッション ID を確認できないプロセスは判定から除きます。

プロセス ID と起動時刻の組で再起動を区別します。
一覧の取得に失敗した場合は、終了の猶予中に限り起動時刻の換算結果を保持します。
同じ区間の行と起動時刻には、区間の最初に読み取った時計の対応を使います。
追記と新しい起動には、確認開始から読み取り完了までの時間も含めます。
確認中に見つかった共有ログも、完了時の PC の時刻まで調べます。
初回に読んだ状態は、読み取りの所要時間にかかわらず区別します。
起動前から残る記録同士の順序は、時計の再補正後も維持します。
起動時に消えていた専用ログが戻ると、更新時刻と行の時刻を照合します。

対象のうち、その行を書ける `slack.exe` の最も早い起動時刻を使います。
実行中に PC の時計が変わったときは、単調時計の経過と合わせて行の前後、共有の期間、起動時刻との関係を判定します。
パッケージ版の実行ファイルは、インストール先のフォルダ名からパッケージ名と発行元 ID を取り、ログのフォルダと照合します。
通常版は `%APPDATA%\Slack` のログに書きます。
パッケージ版は専用の場所のログに書き、専用の場所に `webapp-console.log` が無い間は `%APPDATA%\Slack` のログに書きます。
専用のログが無い間に書かれた行は、どちらも書けた「共有の行」とし、両方の起動時刻を比較します。
専用のログを見つけたときに、最初に読めた時刻が前回の検索から今回の検索までの範囲にあれば、その時刻以降の行は共有の行としません。
時刻を読めない場合や範囲外の場合は、見つけた時刻の直前までを共有の期間とします。
見つけた後に読んだ行では、この期間を変えません。
共有の行による参加が、時計の巻き戻りや遅れて書かれた行で途切れることを防ぐためです。
専用のログが消えた場合は、最後に存在を確認した時刻を共有の期間の始まりとします。
前回の確認時刻が無いか、消失を検出した時刻より後なら、検出した時刻を使います。
今回の確認を始めてから実際にログを読むまでに書かれた行も使います。
消失から 20 秒未満は、通常版の場所で期間内の状態の行を読めた場合に限ります。
`STARTED` とそれ以外のどちらでも、同じ期間に先に読んだ参加・退出の行を判定に使います。
状態の行を読めないまま 20 秒未満で専用ログが戻った場合は、共有の期間を残しません。
専用ログが消えている間に退出の行だけが書かれると、退出を判定できないことがあります。
消失の長さにかかわらず、録音が続くか、ログの復帰後に再開することがあります。
共有ログでの参加後に、専用ログが作られたり戻ったりした場合も同様です。
その後に退出の行だけが書かれ、状態の行が無いと、録音が続くことがあります。
戻ったときの最初の行の時刻か、見つけた時刻で期間を閉じます。
復帰した専用ログ自体に残った行は、そのパッケージ版の起動時刻と比べます。
専用ログ自体の行が共有になるのは、初めて専用ログを見つける前だけです。
通常版の場所から移ったファイルは、切り替え前のファイルの識別と照合します。
初めて専用ログを読む場合も、移ったファイルの行には通常版の場所の共有期間を使います。
専用ログで参加していても、この間に通常版の場所に書かれた退出を判定に使います。
同じファイルが `webapp-console1.log` に移った場合は切り替えとみなします。
この場合、20 秒未満の不在は共有の期間に含めません。
切り替え中に通常版の場所に書かれた行は、パッケージ版の参加や退出の判定に使いません。
この間に退出すると、次の状態の行まで録音が続くことがあります。
この間に再参加すると、録音が途切れることがあります。
ほかに読めるログが無いときに専用のログを見つけた場合（Kiroscribe の起動時を含む）は、専用のログがいつからあるか分かりません。
この場合は、見つける前の行に、ログと同じ種類の起動時刻だけを使います。
通常版が動いていないときは、通常版の場所に過去の参加が残っていても、
その参加だけでは専用ログの状態をパッケージ版固有と決めません。

Kiroscribe の起動時にマイクを使っていなければ、通常版の場所で最後の終了を調べます。
`NOT_STARTED` と `ENDING` は、その行の時刻を使います。
ほかの終了状態に退出の行が伴う場合は、退出の時刻を使います。
`SURVEY` や `PENDING` だけでは終了としません。
後に `STARTED`、`SURVEY`、`PENDING` が続いても終了時刻を残します。
専用ログを初めて読むまでに新たな終了を読んだら、後に読んだ終了の時刻を使います。
終了の後に読んだ状態の時刻が終了時刻より前なら、時計が戻ったとみなします。
この場合、時計が戻る前の終了は使いません。

専用ログを初めて読んだとき、最後の `STARTED` より後に終了があれば退出とみなします。
通常版の場所に過去の `STARTED` があるか、参加の回数や間隔は問いません。
マイクも録音セッションも使っていなければ、録音を再開しません。
どちらかを使用中なら再開し、両方の使用が終わった回に終了を反映します。
`sh_room_join` は、ほかの人の参加でも記録されます。
保留中にこの行を読んでも、マイクの使用が始まっても、終了を取り消しません。
終了より後の `STARTED` を読んだログの新しい参加には、前の終了を適用しません。

Store 版だけを使う場合、通常版の場所の終了も Store 版の退出を示します。
参加したままなら録音を再開します。
PC の時計が戻ると、ディスク上のログと Slack の起動時刻の順序が逆転することがあります。
その状態で Kiroscribe を起動し直すと、過去の時計変更を知らないため、参加中・退出済み・再起動前の参加を区別できないことがあります。
両方を動かす PC では、専用ログが残っていても通常版の終了と Store 版の退出を区別できません。
聞くだけで参加したまま起動し直すと、録音が再開しないことがあります。

実行ファイルのパスを読めないプロセスも、起動時刻を取得できれば比較に使います。
起動時刻を読めない場合、Slack の種類ごとに最後に読めた値を補います。
ログで判定した参加中と、終了の猶予の間だけ補います。
対象は、その行を書けるプロセスと、実行ファイルのパスを読めないプロセスです。
アクセス拒否で実行ファイルを確認できない間に、録音を途中で止めることを防ぐためです。

その行を書ける `slack.exe` が、参加の行より前から動いているかを調べます。
`huddleState` の行の先頭の時刻が、同じ起動時刻以前（Slack の再起動より前）のときは、その `huddleState` を未取得として扱います。
先頭に時刻が無い `huddleState` の行は、起動時刻と比べられないため未取得扱いにせず、再起動後の行として扱います。
Slack が退出の行や状態の更新を書かずに終わっても、参加中のままにしたり、再起動後に古い `STARTED` で誤検出したりしないためです。

`huddleState` が `STARTED` でないとき（未取得ですでに参加中の場合を除く）、録音セッションの信号が無いとき、一覧を開けたうえで `slack.exe` が Active でないときは、退出の行で参加中をやめます。
読み切れていない一覧は、直前に読み切れた一覧を 60 秒使います。
60 秒を過ぎたら、直前の一覧は使いません。
今回の読み取りで `slack.exe` が Active と読めなければ、`huddleState` が未取得の参加の行と退出の行では参加中をやめます。
録音セッションが Active であることだけでは、新しいハドルの候補にしません。

Kiroscribe を起動したときと、ログを初めて見つけたときは、今のファイルを読みます。
参加の行か `huddleState` の行のどちらかが今のファイルに無いときは、1 つ前のファイル（`webapp-console1.log`）も読みます。
両方を読むときは、前のファイルから今のファイルへ、各ファイルの行順で取り込みます。
ハドルの途中でログが回ったあとに起動しても、継続中の `STARTED` を引き継ぎ、退出の行だけでは録音を止めません。

### 通常版とパッケージ版を両方動かす場合

参加と状態の行について、書き込めた Slack と起動時刻を毎回調べます。
ログの分割や Slack の再起動が、行を読んだ後に分かることがあるためです。
共有の行だけでは、どちらの Slack で参加したかは分かりません。
そのため、共有の行による参加は、次の規則で終わりを判定します。

- もう一方のログに、共有の行より後の、`STARTED` 以外の `huddleState` の行が出たら、終わりとする。
- 終わりを示した `huddleState` の行は、どちらのログでも共有の行とせず、もう一方の Slack の起動時刻と比べない。
  時計が戻った場合や、ログを読み直した場合も、終了の行の扱いを保つ。
- 終了の後に読んだ専用ログの状態は、専用ログと同じ種類の起動時刻と比べる。
  通常版の場所で後から読んだ状態は、新しい共有の期間も含めて判定する。
- 終わりを示した行の時刻は変えずに、ログと同じ種類の Slack の起動時刻と比べる。
  起動時刻以前の行なら、未取得として扱う。
- Slack の再起動より前の `STARTED` は、共有の行による参加としない。
- 書き手を区別できない場合は、Slack がマイクか録音セッションを使っている間は終わりとしない。
- 専用ログの消失で参加と退出の記録先が分かれた場合は、Kiroscribe の起動後に通常版の動作を一度も確認していなければ、終了の行の書き手を調べる。
  Kiroscribe の起動時点で専用ログのフォルダが存在しログが無い場合も、消失中と同じ扱いとする。
- 終了の行を読んだ回と反映する回の両方で、全プロセスが同じ Store 版で、起動時刻も確認できれば、マイクの使用が終わった時点で終了を反映する。
- 通常版の動作を確認した後は、録音セッションが残る間、停止が遅れることがある。
  通常版を終了しても、Kiroscribe を起動し直すまではこの扱いを続ける。
- 終了と同じ回に読んだ参加の行が終了より後の時刻なら、次の回以降の `STARTED` と照合する。
- 参加の後に起動した Slack の行では、その Slack が終了した後も、終わりとしない。
- 通常版の場所にある共有の行は、書けたすべての Slack が参加後に起動した場合だけ除く。
- 前の確認で保留した終了は、Slack の再起動後に読んだ終了で上書きしない。
- 初回の読み取りでは、過去の終了を示す最後の状態を使う。
- 参加が続き、もう一方の Slack が参加の前から動いている間は、専用のログを見つけた後に書かれた参加と退出の行を、参加の判定に使わない（専用のログを初めて読んだ回の行は使う）。
- Kiroscribe の起動より後にできた専用のログがあれば、実行ファイルのパスを読めないプロセスも、もう一方の Slack とみなす。
- 参加の判定に使わなかった退出の行の直後に、同じログに `STARTED` 以外の `huddleState` の行が出たら、その Slack の退出として使う。

起動時刻は、行を判定する前に補います。
終了を反映した後に、その回の参加状態を表示します。

パッケージ版だけを使い、ログの切り替えから専用ログの作成までに再参加した場合には制限があります。
専用ログの作成後に Kiroscribe を起動し直すと、聞くだけの参加では録音が再開しません。
録音セッションが Active なら、切り替え前の参加の行から再開できる場合があります。

両方を動かす PC では、次の制限があります。
専用ログが消える直前の 2 秒間と、消失・作成から次の確認までの最長 2 秒間は、参加した側を区別できないことがあります。

| 場面 | 動き |
| --- | --- |
| 参加していない側が共有ログに `NOT_STARTED` を書く | マイクの使用中でも録音が途切れることがある |
| 専用ログの消失・作成を区別できない間に通常版で参加し、退出を記録せずに通常版を終了または再起動する | パッケージ版を終了するまで録音が続くことがある |
| 同じ時間帯に参加し、聞くだけで過ごすか、途中でマイクの使用をやめる | マイクを使っていない間に、録音が途切れるか始まらないことがある |
| 共有ログで参加し、退出の行も終了の状態も書かずに終了する。専用ログが一時的に無い間の参加も含む | もう一方の Slack が終了するまで録音が続く。参加してすぐに終了すると、終了後に録音が始まることもある |
| 別々のログを使い、片方のログに、Slack の起動の後に書かれた `huddleState` の行がまだ無く、ほかの人の参加の行がある | ハドルの外の短い録音で録音が始まることがあり、その録音が終わると止まる |
| 共有ログでの参加、起動前からの参加、または参加中に一時的に専用ログが消えた場合に、もう一方のログに後の `STARTED` 以外の `huddleState` がある。聞くだけの場合や、途中でマイクの使用をやめた後が該当する | 録音が終わるか、始まらないことがある |
| 専用のログを見つけたときに最初の行の時刻を確かめられず、共有のログでの参加が無いまま、パッケージ版を再起動する | 次のハドルの開始が約 60 秒遅れることがある |

録音が途切れたり始まらなかったりした後にマイクを使っても、ログから参加を確認できない場合があります。
この場合は使用が 60 秒未満なら録音は始まりません。
使い続けると 60 秒でマイクによる判定に切り替わり、開始を確定してから録音が始まります。

最初の行の時刻を確かめられないのは、次のどれかの場合です。

- まだ行が無いか、最初の行の改行がまだ無い。
- 改行まで読めた行に、時刻の無い行しかない。
- 見つける前にログが回り、最初の行が 1 つ前のファイルに移った。
- 最初に読めた時刻が、前に探した時刻より前である。

### 使っていない Slack のログが残っている場合

通常版とパッケージ版の片方をやめた後も、その Slack の古いログは PC に残ります。
動いている Slack だけを判定の対象にするため、古いログは次のように扱います。

- 古いログがあることを、共有の行による参加の終わりや、参加と退出の行を使わない条件の根拠にしない。
- 古いログにある時刻の無い行では、マイクの使用での判定に切り替えない。
- 動いている Slack のログが 20 秒以上見つからないときは、古いログが残っていても、マイクの使用での判定に切り替える。
- ログが見つからない間に Slack が終了したときも、古いログをログがある根拠にせず、マイクの使用での判定に切り替える。

古いログがある場合と無い場合で、会議の開始と終了の時刻は同じになります。
ただし、専用のログのフォルダがまだ無いパッケージ版（Store 版など）を初めて起動してから、最初の行が書かれるまで（最長 20 秒）は除きます。
その間にマイクを使うと、通常版の古いログが残る PC だけ、開始が最大 20 秒遅れます。

専用のログが無いパッケージ版は、通常版の場所のログに書きます。
その起動か専用のログの消失より後に、通常版の場所のログが更新されていれば、そのログに書いているものとします。
もう一方の Slack のログを使っていた場合は、起動した直後の Slack がログを作るまで、起動から 20 秒は切り替えを待ちます。
専用のログのフォルダが無いパッケージ版が起動した場合も、通常版の場所のログに行を書くまで、起動から 20 秒は切り替えを待ちます。
その間に通常版の場所のログが一時的に無くなったときは、無い時間が 20 秒になるまで待ちます。
ログが見つからずにマイクの使用での判定に切り替えた後も、この待つ間に通常版の場所のログを読めたら、ログでの判定に戻します。
Slack が動いていないときは、動いていた Slack が書いたログか、Slack が動いている間に調べていないログ（新しく見つかったログなど）を読めた場合だけ戻します。
どの Slack のプロセスか分からないときは、更新の時刻が最も新しいログを使います。
Slack が動いていないときの、時刻の無い行の扱いも、更新の時刻が最も新しいログで判断します。
Slack が動いていない間に、使っていないログの時刻の無い行でマイクの使用での判定に切り替えた場合は、Slack が起動したらログでの判定に戻します。
Slack が動いている間に切り替えた場合は、そのログが見つからなくなっても、もう一方の Slack のログがあることを理由に戻しません。
マイクの使用での判定中は、Slack が動いていない間に読んだ時刻の無い行で、切り替えの理由を変えません。

### 続きからの読み方

- 2 秒ごとにファイルを開き、前回の続きから最後の改行までを読み、すぐ閉じる。
- 開くときは、読み取り・書き込み・削除の共有（`FILE_SHARE_*`）を許し、Slack がファイルを回すのを妨げない。
- ファイルの識別が変わったか、大きさが前回の位置より小さいときは、回ったとみなす。
- 読んでいるファイルが切り替えの瞬間などで一時的に無いときは、20 秒未満なら直前の参加状態と読み取り位置を保つ。
- 20 秒以上見つからないログは、保持していた状態を消す。
- 参加中の専用ログを外すときは、Slack がマイクか録音セッションを使っている間、会議を続ける。
- 専用ログの消失中に起動し直し、マイクで開始が確定した会議も同じ扱いとする。
- Store 版だけを使い、録音セッションが続いている場合は、退出行だけでマイクでの判定を解除しない。
- 本人の終了を特定できたら、状態のない共有の参加行や残った録音セッションだけでは録音しない。
- 専用ログを外したかどうかは会議の検出の記録にも残し、再生時の判定に使う。
- 動いている Slack が書くログが無くなったときは探し直し、見つからなければマイクの使用での判定へ切り替える。

ファイルの識別は、ボリュームのシリアル番号とファイルの番号です（`GetFileInformationByHandle`）。
回ったときは、同じ識別の `webapp-console1.log` の残りを読んでから、新しいファイルを頭から読みます。
共有のログが回ると、元のファイルがもう一方の場所へ移ることがあるため、見つかっているログのすべての場所から探します。
ログは約 5MB で `webapp-console.log`・`webapp-console1.log`・`webapp-console2.log` と回ります（基準の PC で確認）。

### ログの形が変わったとき

次のどちらかで、ログの形が変わったとみなします。

- 動いている Slack が書くログで、参加か退出の行の先頭が、時刻の形に合わない（時刻の無い続きの行は数えない）。
- 参加中でないのに、Slack が ConsentStore で 60 秒続けてマイクを使っている。

参加中かどうかは、その回のログの読み取りと、その回の録音セッションの読み取りで判定します。
マイクの継続時間は、マイクでの判定をしている間も数えます。
ほかの人の参加や退出の行では、マイクの継続時間を数え直しません。
自分が参加中と判定されたときと、マイクの使用が終わったときは、それまでの継続時間を消します。
参加の行は、`huddleState` が `STARTED` のとき、または未取得で `slack.exe` が Active のときに参加中です。
退出の行のあとでも、その回に `slack.exe` が Active と読めていて、`huddleState` が `STARTED` か、未取得ですでに参加中なら、参加中です。
変わったとみなした時から、Slack のマイクの使用で検出します（いまの方法）。
ログが見つからないためマイクの使用で検出しているときは、ログのファイルを再び見つけて読めた時点でログでの判定に戻します。
ただし、ログが見つからない間に開始が確定した会議は、次の表のとおりに続けます。
会議が途中で途切れることと、マイクでの判定が残ることを防ぐためです。

| ログを再び読めた後の場面 | 動き |
| --- | --- |
| 自分が参加中と判定されない | マイクの使用が 60 秒未満でも、理由を `micWhileIdle` としてマイクでの判定を続ける |
| 自分が参加中と判定される | ログでの判定に戻し、退出の行で終わる |
| マイクの使用が終わる | 参加の行が無くても、ログでの判定に戻す |
| 起動時刻を確認できない | 理由を `startUnavailable` として、マイクでの判定を続ける |
| 続けている間に、時刻の無い行で切り替わる | 次の参加の行を読んだ後も、マイクの使用が終わるまで続ける |

会議の開始が確定していない場合は、マイクの使用が 60 秒続くまで切り替えません。

ほかの理由でマイクの使用で検出している間にログが見つからなくなった場合も、同じ扱いにします。
`slack.exe` が動いていて、読めたどのログでも対応する起動時刻を確認できない場合は、戻さずに理由だけを変えます。
時刻の不一致や 60 秒のマイク使用で切り替えた場合と、起動時刻を確認できない場合は、参加の行で復帰を判定します。
参加の行を書ける `slack.exe` の起動時刻を読めた場合だけ、ログでの判定に戻します。
戻した回に自分が参加中でなく、マイクの継続時間が 60 秒以上なら、その回のうちにマイクでの判定に切り替えます。
自分の参加の行を読めなかったハドルの録音が、ほかの人の参加のたびに途切れることを防ぐためです。
60 秒のマイク使用で切り替えた後に、動いている Slack が書くログで、起動時刻を確認できる参加の行を読んでいれば、マイクの使用が終わったときにログでの判定に戻します。
マイクの使用が終わったときに Slack が動いていなければ、動いていた Slack が書いたログのうち、更新の時刻が最も新しいログの参加の行で戻します。
動いていた Slack が書いたログが無ければ、Slack が動いている間に調べていないログのうち、更新の時刻が最も新しいログを使います。
マイクでの判定が残り、ハドルの外の短い録音で会議が始まることを防ぐためです。
マイクでの検出に切り替えた後に初めて読んだログでは、そのときまでに書かれていた参加の行を、戻す根拠にしません。
起動時刻が読めない間は、ほかの人が参加してもマイクでの判定とその理由を保ちます。
起動時刻を再び読めるようになった後、次の参加の行でログでの判定に戻します。
音声のクリップの録音などで Slack が 60 秒を超えてマイクを使ったときも、マイクでの検出に切り替わります。

### ログから残すもの

ログの行から残すのは、参加と退出の別と、`huddleState` の状態の名前と、行の時刻だけです。
チームやチャンネルの ID、参加者の数、ほかの行は、読んだらすぐ捨てます。
記録・デバッグ用のログ・画面には、ログの行の本文を出しません。

## そのほかのデスクトップのアプリ

| アプリ | 信号 | 根拠 |
| --- | --- | --- |
| Zoom | zoom.exe の見えている窓（最小化を含む）に、クラス名が `ZPContentViewWndClass` か `ConfMultiTabContentWndClass` のものがある。または、zoom.exe・cpthost.exe がマイクを使っているか、録音セッションが Active | クラス名は、基準の PC で確認（2026-11-28、PR #21 の測定）。Zoom の公式の文書には無い |
| Teams | ms-teams.exe・ms-teams_modulehost.exe・teams.exe、またはパッケージ名が `MSTeams_`・`MicrosoftTeams_` で始まるものが、マイクを使っている。または、その実行ファイルの録音セッションが Active | MTG-055、MTG-064 |
| Discord | discord.exe・discordptb.exe・discordcanary.exe・discorddevelopment.exe が、マイクを使っているか、録音セッションが Active | MTG-055、MTG-064 |

窓のクラス名は `GetClassNameW` で読み、窓の題は読みません。
参加前のプレビューの窓（`VideoPreviewWndClass`）は数えません。
プレビューでマイクを使えば、マイクの使用で検出します。

画面の文字を使わずには取れない点です。

| 点 | 理由 |
| --- | --- |
| Teams・Discord に、マイクを使わずに参加したこと | 録音セッションが Active にならなければ、信号が無い。ミュートや無音で Inactive になることと、通話を抜けて Inactive に戻ることは、セッションの有無では区別できない。録音セッションだけを根拠にした会議は根拠の弱い会議として扱い、開始時に録音前の確認（POP-016）を出し、「録音する」で録音中のあいだだけ終了の猶予を 5 分にする（録音していないあいだは 20 秒。60 秒答えが無ければ確認を取り下げて閉じ、同じ会議の間は出し直さない。同じ会議へ別の根拠が加わったら確認を取り下げて自動録音し 20 秒の猶予とする。録音していないあいだに別のアプリの録音セッション以外の候補が 4 秒続いたらそちらへ切り替える。MTG-006・MTG-008・MTG-010・MTG-011・MTG-019・MTG-064） |
| Teams の会議の状態 | Teams の「サードパーティ製アプリの API」は、公式の文書に設定の手順しか無く、通信の形は確認不可。使わない |
| Discord の通話への参加 | Discord の RPC は、アプリの登録と、承認の前は 50 人までのテスターの登録が要る。使わない |

## 記録とログ

判定の様子を定期的にログに書く間隔も、単調時計で測ります。

- 記録（MTG-058）は、信号の源ごとの様子と、会議の候補と、確定した出来事を残す。
- 様子には、再生に要る値（フレームの番号、ブラウザのプロセス ID と起動時刻と終わったこと、参加の行より前から slack.exe が動いているか、参加中の専用ログを外した後も会議が続いているか）を含める。
- 時計が戻った行と調査間隔が 2,500 ミリ秒を超えた行には、直前の調査時刻を残す。
  この時刻を `previousAt`（UNIX ミリ秒）とする。
  変化も出来事もない場合でも、時計が戻ったときや間隔が 10 秒を超えたときは行を追加する。
  再生では `previousAt` からその行の時刻までの間に調査を補わない。
- 再生に要る値として、自動検出で録音中の会議アプリ（`recording`）も項目ごとに残す（録音していないときは書かない）。
- 窓やタブの題、URL のパスとクエリ、Slack のチームやチャンネルの ID、ログの行の本文、フルパスは残さない。
- 源を足すときは、記録に欄を足す。欄の無い記録は、その源の信号が無かったものとして再生する。
- 録音の停止理由は、デバッグ用のログの `recording.stopping` の `reason` に 1 つ書く。
  会議の終了は `meetingEnded`。
  値の一覧は [LOG-006](spec/log.md) と、使い方の「[録音が止まった理由](guide.md#録音が止まった理由)」を参照する。

同じ信号が続いて記録を省いた区間は、初めと終わりの各 10 分を 2 秒ごとに調べます。
会議中は、終了猶予と録音セッション一覧の保持の起点が調査ごとに進みます。
このため、次の行の直前まで調査を補います。
20 分を超える区間は中間だけを飛ばし、補う調査を約 600 回までに抑えます。
終わりの 10 分も、前の行から 2 秒ごとに数えた時刻にそろえます。
次の行の時刻では、その行の様子だけを調べます。
次の実測時刻まで 2 秒を確保できない調査は補いません。
省いた調査の回数と時刻は復元できません。
調査が遅れたり時計が変わったりすると、補った調査の時刻が実際と異なる場合があります。
開始・切り替えの確定や終了の猶予の境界では、出来事の数が変わることがあります。
例えば、通知の期限（75 秒）までに開始を確定できるのが再生時だけの場合があります。

再生では記録した時刻だけを使い、時計が戻っても記録順に判定します。
時計を変更した区間では、実行中の判定と一致しない場合があります。
時計が戻った場合は、直前の調査時刻まで前の行の状態が続いていたとみなします。
古い記録で会議中に時刻が戻り、`previousAt` がなければ、その行の 2 秒前とします。
古い記録で時計が戻った回が省かれている場合、その回までの経過時間は復元できません。

記録の形の名前は `kiroscribe-meeting-signals/1` です。
これより前の形（`kiroscribe-meeting-record/…`）の記録は、再生しません。
記録には、窓やタブの題を残しません。

## PC の外に送るものと信頼の範囲

- 拡張機能・ホスト・Slack のログの読み取りは、PC の外に何も送らない。
- 会議のサイトのページは、拡張機能と同じ場所で動くため、そのタブのマイクの数を偽れる（影響は自動の録音の開始と停止に限る）。
- 信号のファイルと Slack のログを書き換えられるのは、同じ Windows のアカウントのプロセスだけ（前提の対象外の条件）。

## 実測で確かめる点

| 点 |
| --- |
| Slack の MSIX 版と通常の版の、ログの場所 |
| Brave で、読み込んだ拡張機能が再起動のあとも残るか。どのキーのホストを起動するか |
| Google Meet に、マイクをオフにして参加したときも、使用中のトラックが残るか |
| Zen で、隠したタブからも 5 秒ごとの通知が届くか |
| Slack・Discord・Teams・Zoom のブラウザ版が、`getUserMedia` で音声のトラックを取るか |
| Teams・Discord に、ミュートのまま参加したときに、マイクを使い続けるか |

Google Meet でトラックが残らないときは、ミュートのままの参加を検出できません。
そのときは、記録の接続中の数を見て、判定に加えるかを決めます。

## 出典

確認日は、行に書いていないものは 2026-11-29 です。

| 事実 | 出典 |
| --- | --- |
| Chrome のホストの登録先（HKCU の `Software\Google\Chrome\NativeMessagingHosts`。既定の値はマニフェストのフルパス）、マニフェストのキー（`allowed_origins` は `chrome-extension://<ID>/` の形で、ワイルドカードは使えない）、1 件の上限（ホストから 1MB）、Windows で渡す引数（`--parent-window`） | Chrome for Developers「Native messaging」 https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging |
| Chrome 105 以降、`connectNative` でつないでいる間はサービスワーカーを止めない。30 秒の無操作で止める | Chrome for Developers「The extension service worker lifecycle」 https://developer.chrome.com/docs/extensions/develop/concepts/service-workers/lifecycle |
| Edge の探す順（Microsoft\Edge、Chromium、Google\Chrome の順。最初に見つけたものだけを読む）と、マニフェストのキー（Chrome と同じ `allowed_origins`） | Microsoft Edge「Native messaging」 https://learn.microsoft.com/en-us/microsoft-edge/extensions/developer-guide/native-messaging |
| Chrome の名前でない Chromium 系は `Software\Chromium` を先に読み、無ければ `Software\Google\Chrome` を読む。ホストは、既定では `cmd.exe` を通して起動する（ポリシー `NativeHostsExecutablesLaunchDirectly` で、`.exe` を直接起動にできる。既定は false） | Chromium のソース `chrome/browser/extensions/api/messaging/launch_context_win.cc`・`chrome/browser/prefs/browser_prefs.cc`（main） https://source.chromium.org/chromium/chromium/src/+/main:chrome/browser/extensions/api/messaging/launch_context_win.cc |
| Firefox のホストの登録先（HKCU の `SOFTWARE\Mozilla\NativeMessagingHosts`。既定の値はマニフェストの場所）、マニフェストのキー（許す拡張機能は `allowed_extensions` に、アドオンの ID で書く）、起動の引数 | MDN「Native manifests」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_manifests 、MDN「Native messaging」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_messaging |
| Firefox は登録先を `Software\Mozilla` に決め打ちしている。Zen のソースに、この部分の変更は無い | Firefox のソース `toolkit/components/extensions/NativeManifests.sys.mjs`（main） https://github.com/mozilla-firefox/firefox/blob/main/toolkit/components/extensions/NativeManifests.sys.mjs 、Zen のソース https://github.com/zen-browser/desktop （`NativeManifests` を含むのは型の定義のファイルだけ） |
| Firefox 系の背景のスクリプトは、休むときにポートを閉じる。ポートでは休むのを止められない | MDN「Background scripts」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Background_scripts |
| `world: MAIN` は Chrome 111・Firefox 128 から | MDN「content_scripts」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/content_scripts 、browser-compat-data `webextensions/manifest/content_scripts.json` |
| Firefox の content script では、`globalThis` は `window` と別のオブジェクトで、`window` を継承する。ページが組み込みの DOM プロパティを差し替えても、content script からは元のプロパティが見える | MDN「Content scripts」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Content_scripts （確認日 2026-11-30） |
| ページと content script の受け渡しは、`window.postMessage` と `window.addEventListener` を使い、`event.source === window` で確かめる | MDN「Content scripts」の「Communicating with the web page」（確認日 2026-11-30）。Chrome も同じ比較の例を示す。Chrome for Developers「Content scripts」 https://developer.chrome.com/docs/extensions/develop/concepts/content-scripts （確認日 2026-11-30） |
| Chrome の `document_start` は、CSS のあと、ページのほかのスクリプトより前に注入する。MDN の `run_at` の `document_start` は、`loading` で DOM の読み込み中 | Chrome for Developers「Content scripts」（確認日 2026-11-30）。MDN「content_scripts」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/content_scripts （確認日 2026-11-30） |
| `world: MAIN` はページと JavaScript の世界を共有する。ページは、そのスクリプトを読んで干渉できる | MDN「content_scripts」の `world`（確認日 2026-11-30） |
| トラックが `stop()` 以外の理由で終わったときだけ、`ended` のイベントを出す | W3C「Media Capture and Streams」（Candidate Recommendation Draft 2026-11-19） https://www.w3.org/TR/mediacapture-streams/ |
| WebRTC を使っていない（接続を持たない）ページを 5 分を超えて隠すと、連なったタイマーを 1 分に 1 回まで間引く | Chrome for Developers「Heavy throttling of chained JS timers beginning in Chrome 88」 https://developer.chrome.com/blog/timer-throttling-in-chrome-88 |
| Firefox の通常の版は、署名の無い拡張機能を入れない。addons.mozilla.org で「自分で配る」（unlisted）の署名を受けられ、利用者はファイルから入れられる | Firefox Extension Workshop「Signing and distribution overview」 https://extensionworkshop.com/documentation/publish/signing-and-distribution-overview/ 、「Self-distribution」 https://extensionworkshop.com/documentation/publish/self-distribution/ |
| Chrome の Windows 版で、レジストリから入れさせる拡張機能は、Chrome ウェブストアのものに限る | Chrome for Developers「Alternative installation methods」 https://developer.chrome.com/docs/extensions/how-to/distribute/install-extensions |
| Windows 10 バージョン 1903 以降の、仮想化が有効なアプリでの AppData の書き込み先 | [Microsoft Learn「Understanding how packaged desktop apps run on Windows」](https://learn.microsoft.com/windows/msix/desktop/desktop-to-uwp-behind-the-scenes#appdata-operations-on-windows-10-version-1903-and-later)（確認日 2026-12-19） |
| ローカルのプロセスの列挙とセッション ID の取得（Windows 10・11） | [Microsoft Learn「WTSEnumerateProcessesExW」](https://learn.microsoft.com/windows/win32/api/wtsapi32/nf-wtsapi32-wtsenumerateprocessesexw)、[「ProcessIdToSessionId」](https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-processidtosessionid)（確認日 2026-12-19） |
| パッケージのインストール先のフォルダ名に版とアーキテクチャがあり、パッケージ ファミリ名のフォルダに利用者のデータがある（Windows 10・11） | [Microsoft Learn「An overview of Package Identity in Windows apps」](https://learn.microsoft.com/windows/apps/desktop/modernize/package-identity-overview)、[Slack「Deploy Slack for Windows」](https://slack.com/help/articles/212475728-Deploy-Slack-for-Windows)（確認日 2026-12-19） |
| 窓のクラス名、プロセスの起動時刻、ファイルの共有の指定、ファイルの識別 | Microsoft Learn `GetClassNameW` https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getclassnamew 、`GetProcessTimes` https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes 、`CreateFileW` https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew 、`BY_HANDLE_FILE_INFORMATION` https://learn.microsoft.com/en-us/windows/win32/api/fileapi/ns-fileapi-by_handle_file_information |
| Teams の「サードパーティ製アプリの API」の文書は、設定の手順だけ | Microsoft サポート「Connect to third-party devices in Microsoft Teams」 https://support.microsoft.com/en-us/office/connect-to-third-party-devices-in-microsoft-teams-aabca9f2-47bb-407f-9f9b-81a104a883d6 |
| Discord の RPC は、承認の前はテスター（50 人まで）にしか使わせない | Discord Developer Docs「RPC」 https://discord.com/developers/docs/topics/rpc |
| 録音セッションの状態。Inactive はストリームがあるが動いていない。Active はストリームが動いている。Expired はストリームが無い（クライアントが手放した） | Microsoft Learn「AudioSessionState」 https://learn.microsoft.com/en-us/windows/win32/api/audiosessiontypes/ne-audiosessiontypes-audiosessionstate （確認日 2026-12-03。Windows Vista 以降のデスクトップアプリ） |
