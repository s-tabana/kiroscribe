# 会議の検出の設計

Windows での会議の自動検出の設計です。
会議の開始と終了を、画面の文字を読まずに、アプリとブラウザが出す信号で決めます。
動きの決まりは、仕様（[mtg.md](spec/mtg.md)）に書く。
この文書には、そう決めた理由、採らなかった方法、実装の方法、出典を書く。
分かっていて残っているもののうち、仕様の項目に書いていないものも、この文書に書く。
この文書で仕様と同じ内容を書くのは、概要の表と、作りの説明に要る所だけとする。

## 方針

- 画面の文字（UI Automation で読む部品の名前、窓やタブの題）は、検出に使わない。
- 参加前の画面（Google Meet の待機画面など）も、会議中として扱う。
- 動作の基準は、開発者が用意する Windows の PC（Zen・Brave と、Store 版の Slack）とし、本文ではこれを基準の PC と呼ぶ。

ほかの PC での確認は、基準の PC で動いてから行います。

## 信号と開始・終了

次の表は概要である。
動きの決まりは、仕様の各項目にある。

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
Active のときに候補にするアプリと、`slack.exe` の録音セッションを判定に使う条件は、MTG-064・MTG-133 にある。

### 経過時間の計測

録音前の確認の 60 秒と、確認を断った通話の終了猶予は、単調時計（`Instant`）で測ります。
録音時間と無音の時間、録音中の確認への回答を待つ時間も、同じ時計で測ります。
確認への回答は、最初に取得した PC の時刻を基準に単調時計で求めた期限で照合します。
同じ時刻に時計を戻しても、前の確認と次の確認を区別できます。

## 信号が取れないとき

次の表は概要である。
動きの決まりは、MTG-048・MTG-203（拡張機能）、MTG-052・MTG-098〜MTG-129（Slack のログ）、MTG-064・MTG-131〜MTG-149（録音セッション）にある。

| 取れない場合 | 扱い |
| --- | --- |
| 拡張機能が入っていないブラウザ | そのブラウザの会議は検出しない。そのブラウザがマイクを使ったときに、一度だけ知らせる |
| Slack を入れていない | Slack の信号が無いものとして、ほかの信号で判定する |
| Slack のログが見つからない | Slack のマイクの使用で検出する（いまの方法） |
| 見つかった Slack のログに対応する起動時刻を確認できない | Slack のマイクの使用での検出を続ける |
| Slack のログの形が変わった | 変わったとみなした時から、Slack のマイクの使用で検出する |
| 録音セッションの一覧が読めない、または読み残す | 会議が無いとはみなさない。直前に読み切れた一覧を 60 秒使う。60 秒を過ぎたら、その一覧は使わない。読み残しは、会議の終了の判定に使わない |

## 判定の組み合わせ

動きの決まり: [MTG-006](spec/mtg.md)（優先）、[MTG-007](spec/mtg.md)（開始）、[MTG-008・MTG-067・MTG-068](spec/mtg.md)（終了）、[MTG-010・MTG-069〜MTG-071](spec/mtg.md)（切り替え）、[MTG-040・MTG-081〜MTG-084](spec/mtg.md)（候補と識別）、[MTG-041・MTG-085〜MTG-087](spec/mtg.md)（続き）

候補が持つサービスは、ノートの題に使う会議の名前である（MTG-011）。

## ブラウザの会議

### 拡張機能の動き

動きの決まり: [MTG-042・MTG-175・MTG-176](spec/mtg.md)

`RTCPeerConnection` の接続中の数は、判定には使わず、記録だけに残す。
ミュートのままの参加を検出できないと分かったときに、判定に加えるかを決めるためである（「実測で確かめる点」）。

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

動きの決まり: [MTG-043・MTG-177〜MTG-180](spec/mtg.md)

### 対象のサイト

動きの決まり: 仕様の「[拡張機能とホスト](spec/mtg.md#拡張機能とホスト)」の表

### 候補の出し方と消し方

動きの決まり: [MTG-177](spec/mtg.md)（定期通知の間隔）、[MTG-046・MTG-193〜MTG-198](spec/mtg.md)、[MTG-047・MTG-199〜MTG-202](spec/mtg.md)

Chrome は、WebRTC を使っていないページを 5 分隠すと、タイマーを 1 分に 1 回まで間引きます。
フレームの通知を75秒待つのは、待機画面のタブを隠しても、通知の途絶で会議を終えないためである。

単調時計には、拡張機能では `performance.now()`、Kiroscribe では `Instant` を使う。
通知の受信時刻は、記録にそのまま残す。
0.5.2未満の拡張機能の通知で PC の時計だけを使うのは、PC の時計が戻ると、定期通知もその分だけ遅れるためである。
拡張機能を入れ直した後にブラウザの再起動を待つのは、開いているページに古い版が残ることがあるためである。

基準の PC の Zen では、待機画面を開いたときにマイクのトラックが使用中になりました。
退出したときに、トラックが終わりました（2026-11-29）。

#### 分かっていて残っているもの

- 信号のファイルが2回切り替わって古い `hello` が消えると、アプリの再起動後は旧版の使用を判別できない。

### Native Messaging のホスト

動きの決まり: [MTG-044・MTG-181〜MTG-183](spec/mtg.md)、[MTG-045・MTG-184〜MTG-192](spec/mtg.md)、[MTG-047・MTG-199〜MTG-202](spec/mtg.md)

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

動きの決まり: [MTG-045・MTG-184〜MTG-192](spec/mtg.md)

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

動きの決まり: [MTG-205](spec/mtg.md)（古い版の知らせ）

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

動きの決まり: [MTG-048・MTG-203・MTG-204](spec/mtg.md)、[MTG-020](spec/mtg.md)（ブラウザがマイクを使ったことの読み取り）

## Slack のデスクトップ版

Slack のハドルは、Slack 自身のログで検出します。
Slack の API（`users.profile.get` の `huddle_state`）は使いません。
利用者が管理していないワークスペースのハドルも検出するためです。

### ログの場所

動きの決まり: [MTG-049・MTG-088〜MTG-093](spec/mtg.md)、[LOG-050](spec/log.md)（場所が変わった記録）

| Slack の種類 | ログのフォルダ | MTG-049 のログのパスの確認 |
| --- | --- | --- |
| Microsoft Store 版 | `%LOCALAPPDATA%\Packages\91750D7E.Slack_<発行元の ID>` の下 | 基準の PC で確認（2026-11-28） |
| MSIX 版 | `%LOCALAPPDATA%\Packages\com.tinyspeck.slackdesktop_<発行元の ID>` の下 | 確認不可 |
| 通常のインストーラの版 | `%APPDATA%\Slack` の下 | 確認不可 |

Windows 10 バージョン 1903 以降でファイルの仮想化が有効なときは、新しく作る AppData のファイルがパッケージ専用の場所に入ります。
すでに AppData にあるファイルは、元の場所のまま更新できます。 [Microsoft Learn「パッケージ版の AppData 操作」](https://learn.microsoft.com/windows/msix/desktop/desktop-to-uwp-behind-the-scenes#appdata-operations-on-windows-10-version-1903-and-later)
見つかったログを場所ごとに独立に読むのは、通常版とパッケージ版を両方動かす PC で、どちらで参加しても検出するためである。

### 読む行

動きの決まり: [MTG-050](spec/mtg.md)、[MTG-053・MTG-130](spec/mtg.md)

ID を伏せた例です。

```text
[11/28/26, 13:22:33:500] info: [HUDDLES] updateActiveHuddleReference huddleState STARTED, substate …, optimisticState …
[11/28/26, 13:22:33:760] info: [HUDDLES] (T…) sh_room_join, channelId: C…, participants: 1
[11/28/26, 13:40:26:408] info: [HUDDLES] (T…) sh_room_leave, channelId: C…, participants: 0
```

基準の PC の実測（2026-11-28）で、参加と退出の行は実際の操作の時刻と合いました。
ほかのハドルの招待では、参加の行は出ませんでした。

### ハドルに参加中の判定

動きの決まり: [MTG-050・MTG-214〜MTG-310](spec/mtg.md)（残っている制限を含む）、[MTG-051・MTG-094〜MTG-097](spec/mtg.md)

「共有の行」と「共有の期間」の意味は、MTG-244〜MTG-255 にある。
仕様の決まりのうち、次のものを置いた理由を書く。

| 決まり | 理由 |
| --- | --- |
| 参加と退出の行だけでは決めず、`huddleState` の状態と録音セッションも見る | `sh_room_join,` と `sh_room_leave,` は、ほかの参加者がハドルへ参加・退出したときにも出力される |
| 退出の行の後に、新しく参加中にはしない | ハドルの外の音声の録音で、会議が始まることを防ぐ |
| 専用のログを見つけた後に読んだ行では、共有の期間を変えない | 共有の行による参加が、時計の巻き戻りや遅れて書かれた行で途切れることを防ぐ |
| 退出の反映を待つ間に `sh_room_join` を読んでも、終了を取り消さない | `sh_room_join` は、ほかの人の参加でも記録される |
| 起動時刻を読めない場合に、最後に読めた値を補う | アクセス拒否で実行ファイルを確認できない間に、録音を途中で止めることを防ぐ |
| 行の先頭に時刻が無い `huddleState` は、未取得とせず、Slack の再起動後の行として扱う | 起動時刻と比べられない |
| 参加の行と `huddleState` の行の時刻を、`slack.exe` の起動時刻と比べる | Slack が退出の行や状態の更新を書かずに終わったときに、参加中のままにすることと、再起動後に古い `STARTED` で誤って検出することを防ぐ |

#### プロセスとログの行の照合

同じ Windows セッションの `slack.exe` だけを対象にするため（MTG-239）、プロセスのセッション ID を調べる。
`WTSEnumerateProcessesExW`（セッションを指定してプロセスを列挙する Windows API）で、実行ファイルを開く前にセッション ID を取得します。
列挙に失敗したときは、プロセスのスナップショットから `ProcessIdToSessionId` でセッション ID を確認します。

行の時刻と Slack の起動時刻は、PC の時計と単調時計の対応を使って、単調時刻に換算する（MTG-230〜MTG-235）。
時計の区間は、PC の時計が変わったときに新しく始まる。
同じ区間の行と起動時刻には、区間の最初に読み取った時計の対応を使います。
初回の確認開始時に、現在と前の世代のファイルの識別情報とサイズを取得します。
変換前のバイト位置でこの範囲にある行と確認中の追記を区別します。
読み直した行は、ファイルの識別情報、変換前のバイト位置、行の時刻で照合します。
最大 32 ファイルについて、最後の参加・状態・終了の換算結果を保持します。
ログの切り替えで識別情報が再利用された場合は、以前の既読位置を破棄します。

### 通常版とパッケージ版を両方動かす場合

動きの決まり: [MTG-239〜MTG-276・MTG-298〜MTG-310](spec/mtg.md)（両方を動かす PC での制限を含む）

参加と状態の行を書けた Slack と起動時刻は、毎回調べ直す。
ログの分割や Slack の再起動が、行を読んだ後に分かることがあるためです。
共有の行だけでは、どちらの Slack で参加したかは分かりません。
このため、共有の行による参加は、もう一方のログの `huddleState` の行で終わりを判定する。

起動時刻を読めない場合の補完（MTG-243）は、行を判定する前に行います。
共有の行による参加の終了（MTG-256〜MTG-269）を反映した後に、その回の参加状態を表示します。

### 使っていない Slack のログが残っている場合

動きの決まり: [MTG-049・MTG-088〜MTG-093](spec/mtg.md)、[MTG-255〜MTG-269](spec/mtg.md)、[MTG-052・MTG-098〜MTG-129](spec/mtg.md)

通常版とパッケージ版の片方をやめた後も、その Slack の古いログは PC に残ります。
動いている Slack だけを判定の対象にするため、古いログは、次の根拠にしない。

- 共有の行による参加の終わりと、参加と退出の行を使わない条件
- 時刻の無い行による、マイクの使用での判定への切り替え
- ログが見つからない間に Slack が終了したときの、ログがある根拠

古いログがある場合と無い場合で、会議の開始と終了の時刻は同じになる。
例外は、専用のログのフォルダがまだ無いパッケージ版（Store 版など）を初めて起動した直後だけである（MTG-099）。

### 続きからの読み方

動きの決まり: [MTG-051・MTG-094〜MTG-097](spec/mtg.md)、[MTG-052・MTG-098〜MTG-129](spec/mtg.md)

- 開くときに読み取り・書き込み・削除の共有（`FILE_SHARE_*`）を許すのは、Slack がファイルを回すのを妨げないためである。
- ファイルの識別は、ボリュームのシリアル番号とファイルの番号である（`GetFileInformationByHandle`）。
- 共有のログが回ると、元のファイルがもう一方の場所へ移ることがある。このため、回った後の `webapp-console1.log` は、見つかっているログのすべての場所から探す。
- ログは約5MBで `webapp-console.log`・`webapp-console1.log`・`webapp-console2.log` と回る（基準の PC で確認）。
- 20秒以上見つからない専用ログを外したかどうか（MTG-105・MTG-106）は、会議の検出の記録にも残し、再生するときの判定に使う。

### ログの形が変わったとき

動きの決まり: [MTG-050・MTG-216](spec/mtg.md)、[MTG-052・MTG-098〜MTG-129](spec/mtg.md)

ログの形が変わったとみなす条件は、MTG-119 にある。
ログの形が変わったとみなすと、判定の方法を、Slack のマイクの使用に切り替える。
切り替えと復帰の決まりのうち、次のものは、防ぎたいことがあって置いている。

| 決まり | 防ぐこと |
| --- | --- |
| ログが見つからない間に開始が確定した会議は、ログを再び読めた後も、自分が参加中と判定されるかマイクの使用が終わるまで、マイクでの判定を続ける | 会議が途中で途切れることと、マイクでの判定が残ること |
| ログでの判定に戻した回に、自分が参加中でなく、マイクの継続時間が60秒以上なら、その回のうちにマイクでの判定に切り替える | 自分の参加の行を読めなかったハドルの録音が、ほかの人の参加のたびに途切れること |
| 60秒のマイク使用で切り替えた後に参加の行を読んでいれば、マイクの使用が終わったときにログでの判定に戻す | マイクでの判定が残り、ハドルの外の短い録音で会議が始まること |

#### 分かっていて残っているもの

- 音声のクリップの録音などで Slack が60秒を超えてマイクを使ったときも、マイクでの検出に切り替わる。

### ログから残すもの

動きの決まり: [MTG-053・MTG-130](spec/mtg.md)

## そのほかのデスクトップのアプリ

動きの決まり: [MTG-055](spec/mtg.md)、[MTG-057・MTG-150](spec/mtg.md)、[MTG-064・MTG-131〜MTG-149](spec/mtg.md)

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
| Teams・Discord に、マイクを使わずに参加したこと | 録音セッションが Active にならなければ、信号が無い。ミュートや無音で Inactive になることと、通話を抜けて Inactive に戻ることは、セッションの有無では区別できない。録音セッションだけを根拠にした会議は、根拠の弱い会議として扱う（動きは MTG-006・MTG-008・MTG-067・MTG-010・MTG-070・MTG-011・MTG-072〜MTG-075・MTG-019・MTG-076〜MTG-080・MTG-136〜MTG-142・POP-016・POP-024〜POP-029） |
| Teams の会議の状態 | Teams の「サードパーティ製アプリの API」は、公式の文書に設定の手順しか無く、通信の形は確認不可。使わない |
| Discord の通話への参加 | Discord の RPC は、アプリの登録と、承認の前は 50 人までのテスターの登録が要る。使わない |

## 記録とログ

動きの決まり: [MTG-058・MTG-151〜MTG-171](spec/mtg.md)、[MTG-059・MTG-172〜MTG-174](spec/mtg.md)、[LOG-026](spec/log.md)、[LOG-042](spec/log.md)、[LOG-048](spec/log.md)

- 拡張機能の通知の時刻は、記録の `notifiedAtMs` に残す。
- 通知の時刻だけの変化では行を増やさずに置き換える（MTG-152）ため、行の `notifiedAtMs` は、その行の様子が続いた間の最後の通知の時刻であり、行の時刻（`at`）より後になる場合がある。
- フレームの番号、ブラウザのプロセス ID と起動時刻と終わったこと、参加の行より前から slack.exe が動いているかを残すのは、再生の判定に要るためである。
- 源を足すときは、記録に欄を足す。
- 録音の停止理由は、デバッグ用のログの `recording.stopping` の `reason` に 1 つ書く。
  会議の終了は `meetingEnded`。
  値の一覧は [LOG-006](spec/log.md) と、使い方の「[録音が止まった理由](guide.md#録音が止まった理由)」を参照する。

再生では、同じ信号が続いて記録を省いた区間にも、次の行の直前まで調査を補う。
会議中は、終了の猶予と録音セッション一覧の保持の起点が、調査ごとに進むためである。

形の名前が `kiroscribe-meeting-signals/1` より前の形（`kiroscribe-meeting-record/…`）の記録は、再生しない。

### 再生で分かっていて残っているもの

省いた調査の回数と時刻は復元できません。
調査が遅れたり時計が変わったりすると、補った調査の時刻が実際と異なる場合があります。
開始・切り替えの確定や終了の猶予の境界では、出来事の数が変わることがあります。
例えば、通知の期限（75 秒）までに開始を確定できるのが再生時だけの場合があります。
録音セッションの一覧の維持（60 秒）の境界でも、出来事の数が変わることがあります。
録音セッションの一覧を読めない状態が続くと、最後に読めた時刻が記録に無いため、再生と実行中の判定に差が出る場合がある。

時計を変更した区間では、開始または終了の判定が実行中の判定と一致しない場合があります。
例えば、開始の確定を待つ間（4 秒）に時計が戻り、直後に信号が消えると、再生には開始と終了が出ないことがあります。
`previousAt` の欄の無い古い記録で、時計が戻った回が省かれている場合、その回までの経過時間は復元できません。
このような古い記録では、期限の切れた通知が時計の戻りで再び有効になり、直後に信号が消えると、再生に開始と終了が出ないことがあります。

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
