# LOG: デバッグ用のログ

不具合（会議を検出しなかった、録音が止まった など）の原因を後から調べるために、アプリの動きを PC の中に記録し、1 つにまとめて書き出す。

### ログのファイル

- **LOG-001** ［単体］ ログは、アプリのデータの場所の `logs` フォルダに、日ごとのファイル `kiroscribe-<年月日>.log` として書く。1 行に 1 つの出来事を JSON で書き、書式の版（`v`: 2）・時刻（`at`）・重さ（`level`: `info`・`detail`・`error`）・起きた場所（`source`: 本体は `app`、画面は `ui`）・出来事の名前（`event`）・定義した欄（`fields`）を入れる。
- **LOG-002** ［単体］ 起動して最初に書くときと、日付が変わって最初に書くときに、今日を含めて 7 日より前のファイルを消す。残りの合計が 20MB を超えるときは、今日のファイルを除いて古いものから消す。1 日のファイルは 10MB までとし、達したらその日はそれ以上書かず、達したことを 1 行だけ書く（その日のうちに起動し直しても、書き直さない。旧版の版なし `log.file.full` で終わっている日も同じ）。

### 起動・終了と更新

- **LOG-003** ［結合・E2E］ アプリの起動（アプリのバージョン、OS の名前とバージョン、Windows のビルド番号、CPU の種類、Windows の起動時の起動か）と終了（終了理由 `reason`: `trayQuit`・`sessionEnding`・`startupFailed`・`update`・`other`）を書く。アプリの起動に失敗して終了する場合も、終了を書く。
- **LOG-015** ［結合］ Windows では、手動・自動ともインストーラの起動直前に `app.exit`（`reason: update`）を書き、正常終了を記録する。インストーラを起動できなかったときは、実行中の状態に戻し、`update.install_failed` を書く。アプリは動き続ける。
- **LOG-016** ［結合・E2E］ 起動時にデータを開けなかったときは、操作段階（`op`）・対象種別（`target`）・アプリが定めた固定ファイル名（`file`）・エラーの分類と番号（`kind`・`sqliteCode`・`ioKind`・`osError`）を書く。ログにローカルのパス・利用者名・外部ライブラリのエラー本文は書かない（LOG-059・LOG-060）。起動できなかったことの画面の説明には、どのファイルかを残す（DAT-011）。
- **LOG-017** ［単体・結合］ 起動時にデータを開けなかった記録（LOG-016）では、Kiroku からの引き継ぎで、旧ファイルを読むのに失敗したときは対象を `legacyDatabase`、ファイルを `kiroku.db` にする。新しい場所へ書くのに失敗したときは対象を `database`、ファイルを `kiroscribe.db` にする。
- **LOG-018** ［結合］ 設定の読み込み時に OpenAI の文字起こしモデルの移行書き込みに失敗したときは、エラーの分類と番号（`kind`・`sqliteCode`・`ioKind`・`osError`）を `settings.migration_failed`（`level: error`）として書き、保存値の中身は書かない（SET-028）。
- **LOG-004** ［結合］ 更新の確認の結果（いまのバージョンと、見つけた新しいバージョン）を書く。
- **LOG-019** ［結合］ 更新のインストールを始めるとき（`update.installing`）は、手動・自動ともダウンロードと開始条件の確認が終わったあと、インストーラを起動する直前に書く。
- **LOG-020** ［単体・結合］ 更新の確認・ダウンロード・インストールに失敗したときは、失敗した段階ごとに、手動か自動か、失敗の大分類（`kind`: `network`・`signature`・`releaseNotFound`・`unsupportedTarget`・`other`）、詳細分類（`cause`）、取得できた番号（`status`・`ioKind`・`osError`）を書く。追加の署名の検証で断ったときは、`kind` を `signature`、`cause` を不合格の種類にし、断った版（`version`）も書く。外部ライブラリや署名付き URL を含むエラー本文は書かない。
- **LOG-021** ［単体・結合］ 更新の情報の版が今の版と同じときは、追加の署名の検証の結果（版、合否、不合格の種類）を書く（`update.self_checked`）。更新の記録には、更新の情報の記述と署名は書かない。
- **LOG-022** ［単体・結合］ 手動の更新を、ダウンロードの間に始まった録音や AI の処理のために見送ったときは、固定の理由（`recording` または `aiBusy`）を書く。
- **LOG-023** ［単体・結合］ 自動で入れるか見送るかは、判断の理由が変わったときだけ書く（`update.auto_decision`）。新しいバージョンが無いあいだは書かない。同じ版で同じ理由が続くあいだは繰り返さない。
- **LOG-024** ［単体・結合］ `update.auto_decision` に書くのは、入れるか、理由（設定がオフ、ダウンロードがまだ、ダウンロード中、失敗のあと次の確認を待っている、自動では入れない版、録音中、AI の作成中、メインウィンドウを表示中、表示を判定できない、会議のポップアップを表示中、入れてよい）、設定のオンオフ、ダウンロードが済んでいるか、ダウンロード中か、録音中か、AI の作成中か、メインウィンドウを表示しているか、その判定ができたか、ポップアップを出しているか、自動では入れない版か、対象のバージョン。

### 会議の検出

- **LOG-005** ［単体］ 会議の検出では、判定の様子を、様子が変わったときと、変わらなくても 60 秒ごと（「詳しい記録」のときは 15 秒ごと）に書く。定期記録の間隔は単調時計で測り、スリープ中の時間を含める。
- **LOG-025** ［単体］ 判定の様子には、マイクを使っているアプリの名前（`micInUse`。Kiroscribe 自身を除く。既知の会議アプリ・ブラウザ・診断用の既知プロセス〔`update.exe`・`msedgewebview2.exe`・`ms-teamsupdate.exe`・`msteams_autostarter.exe`・`zcscpthost.exe` など〕の実行ファイル名と既知ストアアプリの正規化名〔置き場所を問わない〕、システムドライブ〔Windows の既知フォルダ `FOLDERID_ProgramFiles`・`FOLDERID_ProgramFilesX86` が指す場所〕の `Program Files`・`Program Files (x86)`・`Program Files\WindowsApps` 配下で ASCII の英数字と `.` `_` `-` だけで構成され、`.exe` で終わる実行ファイル名、またはストアアプリのパッケージで ASCII の英数字と `.` `_` `-` だけの名前〔既知の発行元 ID（Microsoft の `8wekyb3d8bbwe`・`cw5n1h2txyewy`、Skype の `kzf8qxf38zg5c`、Slack の `8she8kybcnzg4`・`8yrtsj140pw4g`）以外は固定の語 `publisher` に置き換える〕。それ以外は `other`）を書く。
- **LOG-026** ［単体］ 判定の様子には、拡張機能の通知（既知のブラウザの実行ファイル名〔未知は `other`〕、プロセス ID、起動時刻、終わったこと、`hello` の版、タブ番号、フレーム番号、対象サービスのホスト名〔Zoom のサブドメインは `*.zoom.us`、対象外は `other`〕、マイクの数、接続中の数、通知を受けた時刻 `notifiedAtMs`）を書く。
- **LOG-027** ［単体］ 判定の様子には、判定とその理由（マイクを使っているアプリがない／会議アプリでもない／ブラウザがマイクを使っているが、拡張機能の会議のタブが無い／会議アプリがマイクを使っている／Zoom の会議の窓がある／拡張機能が会議のタブのマイクを数えている／Slack のログがハドルへの参加を示している／会議アプリの録音セッションが動作している）を書く。
- **LOG-028** ［単体］ 判定の様子には、開始・終了の確定の段階（会議なし・開始の確定待ち・会議中・終了の猶予の間）と、確定待ちなら待ち始めてからのミリ秒を書く。
- **LOG-029** ［単体］ 会議の検出の記録には、利用者の名前を含むフルパス、窓やタブの題、URL のパスとクエリ、自由記述のエラー本文は書かない。
- **LOG-030** ［単体］ Windows では、判定の様子に、毎回、マイクの使用状況の記録を開けたか（`micStore.opened`）、記録の件数（`micStore.total`。会議アプリに見えないものも含む）、会議アプリかブラウザに見える記録の件数（`micStore.entryCount`）を書く。
- **LOG-031** ［単体］ マイクの使用状況の記録の一覧（`micStore.entries`。記録ごとの名前〔範囲は LOG-025 の `micInUse` と同じ。対象外は `other`〕・名前の分類（実行ファイル・パッケージ名・ほか）・置き場所の区分（Program Files・AppData・WindowsApps など）・会議アプリとして当たるか・ブラウザとして当たるか・使用中か・使用の開始と終了の時刻の値（Start・Stop）とそれからの経過秒）は、判定の様子の行のうち、この起動で最初の行、日付が変わってから最初の行、「詳しい記録」を始めた直後の行、一覧の中身が変わった行だけに書く。起動の時点で「詳しい記録」がオンなら、最初の行が始めた直後の行を兼ねる。オフに戻してから再び始めたときは、その直後の行に書く。
- **LOG-032** ［単体］ 判定の様子の行のうち、マイクの使用状況の記録の一覧（LOG-031）を書かない行には `entries` を置かない。`entryCount`（LOG-030）が 1 以上で `entries` が無い行は、一覧を省略している。`entryCount` が 0 の行は、会議アプリかブラウザに見える記録が無い。
- **LOG-033** ［単体］ マイクの使用状況の記録の一覧（LOG-031）の中身が変わったかは、経過秒を除いた名前・名前の分類・置き場所の区分・会議アプリとして当たるか・ブラウザとして当たるか・使用中か・Start・Stop で決める。日付が変わったときと、「詳しい記録」を始めたときは、ほかの様子が変わっていなくてもその時点で判定の様子を書く。
- **LOG-034** ［単体］ マイクの使用状況の記録のうち、この起動の間に Start か Stop が変わった記録は、会議アプリやブラウザに見えない名前も含めて、名前（範囲は LOG-025 の `micInUse` と同じ。Kiroscribe 自身を含み、対象外は `other`）・置き場所の区分・Start・Stop を `micStore.changed` に書く。起動後に最初に開けた記録を基準にし、その後に変わったものだけを書く。変わった記録が無いときはその欄を書かない。
- **LOG-035** ［単体］ `micStore.changed` の記録が 8 件を超えるときは、名前の順に 8 件と、件数 `changedTotal` を書く。
- **LOG-036** ［単体］ マイクの許可は `micConsent` に、HKCU と HKLM の microphone の Value と、それぞれの NonPackaged の Value を書く（Allow、Deny、キーも値も無いときは absent、開けないときは unreadable、それ以外は other）。許可の値が変わったときは、そのときに判定の様子を書く。マイクの許可の値は判定に使わない。
- **LOG-037** ［単体］ 入力デバイスの録音のセッションは `captureSessions` に、列挙できたか、読んだ件数、上限で打ち切ったか（`truncated`）、読み切れていないか（`incomplete`。デバイスかセッションの読み取りに失敗したとき、または上限で打ち切ったとき。読み切れたときは書かない）、プロセスの区分名（既知の会議アプリ・ブラウザ・診断用の既知プロセス・Kiroscribe 自身の実行ファイル名〔置き場所を問わない〕、またはシステムドライブ〔`FOLDERID_ProgramFiles`・`FOLDERID_ProgramFilesX86` が指す場所〕の `Program Files`・`Program Files (x86)`・`Program Files\WindowsApps` 配下で ASCII の英数字と `.` `_` `-` だけで構成され、`.exe` で終わる実行ファイル名、プロセス ID が 0 のときは `system`、名前が取れないときは `unknown`、それ以外は `other`）と状態（active、inactive、expired、それ以外は other）を書く。同じ名前と状態はまとめ、件数を count にする。ログに書く組は、active を先にし、次に既知の会議アプリを先にして 8 組まで。
- **LOG-038** ［単体］ 録音のセッションを読むとき、有効な入力デバイスは 16 台まで、合わせて 64 セッションまで読む。セッションの表示名、デバイスの ID、フルパスは書かない。
- **LOG-039** ［単体］ `captureSessions` には、判定に直前の結果を使う回（LOG-040）も、その回に読んだ結果を書く。`captureSessions` は、その回に読めなかったことや読み残したことを示す。
- **LOG-040** ［単体］ 録音のセッションによる会議の判定には、MTG-064 のとおり Active の状態を使う。読めなかったときと読み残したときは、直前に読み切れた結果を 60 秒使う。60 秒を過ぎたら、その結果では判定しない。
- **LOG-041** ［単体］ 判定の様子の 1 件の値が LOG-063 の上限を超えるときは、会議アプリに見える記録の一覧の末尾から落とし、変わった記録と録音セッションは残す。
- **LOG-042** ［単体］ 判定の様子が変わったかは、マイクの使用状況の記録の一覧（LOG-031）を行に書かないときも、一覧の中身（経過秒を除く）を含めた値から、確定待ちのミリ秒（`confirmingMs`）と、経過秒と、通知を受けた時刻（`notifiedAtMs`）と、最上位の `changed`（その行を変化で書いたかを示す値。`micStore.changed` は除かない）を除いて決める。この比較は、LOG-063・LOG-064 で残った値で行う。一覧を書いた次の行で一覧が無いことだけでは、様子が変わったことにしない。
- **LOG-043** ［単体］ `micStore.changed` の Start か Stop が変わったときは、件数が同じでも、その時点で行を書く。変化が無いときは、次の定期の行まで行を足さない。
- **LOG-044** ［結合］ 会議の開始（`captureOnly` を含む）・録音セッション以外の根拠が加わったこと（`meeting.capture_only_cleared`。会議アプリ）・終了を確定したときと、自動検出をオンにしたとき（`currentMeeting` と `captureOnly`）も書く。
- **LOG-045** ［単体・結合］ 会議の開始を受けて自動で録音を始めたこと、仕上げ中のため開始の判定を保留したこと（`meeting.auto_record.deferred`。会議アプリ）、保留した開始の判定を取り消したこと（`meeting.auto_record.defer_cancelled`。会議アプリと固定の理由 `autoRecordOff`・`autoRecordEnabled`・`meetingStarted`・`meetingEnded`・`manualRecordingStarted`・`appQuit`・`authError`）も書く。
- **LOG-046** ［単体・結合］ 録音前の確認を出したこと（`meeting.auto_record.confirming`。会議アプリと確認の ID）、録音前の確認を取り下げたこと（`meeting.auto_record.confirm_withdrawn`。確認の ID と固定の理由 `autoRecordOff`・`autoRecordEnabled`・`meetingStarted`・`meetingEnded`・`captureOnlyCleared`・`popupClosed`・`windowClosed`・`windowDestroyed`・`manualRecordingStarted`・`timeout`）、もう出していない確認や会議が変わったあとの答えを捨てたこと（`meeting.auto_record.confirm_ignored`。確認の ID と固定の理由 `staleRequest`・`meetingChanged`）も書く。
- **LOG-047** ［単体・結合］ 会議の開始を受けて録音を始めなかった理由（`autoRecordOff`・`alreadyRecording`・`appQuit`・`noApiKey`・`invalidTranscriptionSettings`・`userDeclined`・`confirmSuppressed`・`confirmTimedOut`・`noteFailed`・`startFailed`。失敗時はエラー分類と番号を付け、録音の操作（`audioOp`）と cpal が分けたエラーの種類（`audioErrorKind`）が分かれば書く）、会議の終了を受けて録音を止めなかった理由（`noAutoRecording`・`otherMeeting`）も書く。旧版の `noOpenAiKey` も ZIP 検証では受け入れる。
- **LOG-048** ［単体］ Slack については、ログで判定しているかマイクの使用で判定しているか、マイクに切り替えた理由（ログが見つからない、Slack の起動時刻を確認できない、参加か退出の行の先頭が時刻の形に合わない、参加中でないのに 60 秒マイクを使っている）、読んだ行の種類と時刻、`huddleState` の状態の名前、参加の行の時刻より前から slack.exe が動いているかを書く。切り替えたときは、そのことと理由を書く。ログの行の本文、チームやチャンネルの ID は書かない。
- **LOG-049** ［単体］ Slack の判定方法の切り替えは `meeting.slack.switched` に記録する。マイクでの判定を続ける間は、理由が変わったときだけ記録する。ログでの判定に戻った回は、切り替えの理由を付けない。
- **LOG-050** ［単体］ 判定の様子に出す Slack のログの場所が変わった回に `meeting.slack.log_switched` を書く（MTG-093）。この出来事の欄は、新しい場所の種類（`location`）だけとする。種類は、読んだログの保存場所で決める。
- **LOG-051** ［単体］ `meeting.slack.log_switched` の `location` は、Slack の Microsoft Store 版は `store`、MSIX 版は `msix`、通常版は `regular` とする。保存と提出の ZIP では、この 3 つの値だけを `location` に残す（LOG-073）。

### 録音・文字起こし・AI の処理

- **LOG-006** ［結合］ 録音の開始（検証済みのノート ID〔UUID 以外は `invalid`〕、自動で始めたならその会議アプリ、マイクを選んであるか、相手の声を取り込むか、文字起こしの接続先の区分〔`openai`・`openrouter`・`custom`〕とモデル・言語の既知区分。「その他」の URL・ホスト名・自由入力のモデル名は書かない）、一時停止、再開、停止（止めた理由、録音の時間、残りの文字起こしの仕上げにかかった時間。終了時の待機上限〔TRY-014〕を超えて打ち切ったときは `recording.stopped` を書かずに終了する）を書く。止めた理由は `recording.stopping` の `reason` で、メイン画面の「停止」は `userMain`、トレイの「録音を停止」は `userTray`、ポップアップの「停止」は `userPopup`、そのほかの画面からの停止は `userOther`、会議の終了による自動停止は `meetingEnded`、1 時間を超えた確認で「止める」と答えたときは `checkStop`、その確認に答えがなかったときは `checkUnanswered`、文字起こしの API が HTTP 401 または 403 を返して止めたときは `authError`、マイクを開き直せなかったときは `deviceLost`、アプリの終了は `appQuit`。
- **LOG-052** ［単体・結合］ ストリームを作り直したときと、作り直せずにその音源をやめたときは `recording.stream_rebuilt` に、音源（`me` または `them`）、理由（`streamInvalidated`、`deviceUnavailable`、`defaultDeviceChanged`、`streamError`）、続けられたか（`ok`）を書く。cpal の異常から作り直したときは、その通知の `audioErrorKind` と、文末から取れた `osError` も書く。既定の装置が変わったときは、cpal のエラーが無いのでこの二つは書かない。
- **LOG-053** ［単体・結合］ 録音を始められなかったとき（`recording.start_failed`）は操作段階・エラーの分類・取得できた番号を書き、録音中のエラー（`recording.error`）は問題の分類・音源・原因の分類と番号（`ioKind` を含む）を書く。マイクの一覧の取得に失敗したとき（`recording.devices_failed`）も、エラーの分類と取得できた番号を書く。いずれのときも、録音の操作（`audioOp`）と、cpal が分けたエラーの種類（`audioErrorKind`。`deviceBusy`・`deviceChanged`・`deviceNotAvailable`・`hostUnavailable`・`invalidInput`・`permissionDenied`・`realtimeDenied`・`resourceExhausted`・`streamInvalidated`・`unsupportedConfig`・`unsupportedOperation`・`xrun`・`backendError`・`other`）が分かれば書く。
- **LOG-054** ［単体］ 録音の記録（LOG-052・LOG-053）の `osError` は、cpal のエラーの文末が ` (os error N)` のときだけ書く。
- **LOG-055** ［結合］ 長い録音で会議が終わったかを確かめた結果（固定の操作名）と、確認への答えも書く。
- **LOG-007** ［結合］ 文字起こしは、録音を止めたときに、成功した区間数（`transcribed`）・最終的に失敗した区間数（`transcriptionFailed`）・再試行の回数（`transcriptionRetried`）・かかった時間の合計と最長を書く。API キーの誤り（HTTP 401・403）のあとに送らなかった区間は、`transcriptionFailed` に数えない。
- **LOG-056** ［単体・結合］ 文字起こしに失敗したときはその都度、時間・データ量・試行回数（1 始まりの `attempt`）・最大試行回数（`maxAttempts`）・再試行するかどうか（`willRetry`）・エラーの分類・取得できた番号（HTTP ステータスや OS エラー番号など）を `transcription.failed` に書く。文字起こしの再試行（2 回目以降）で成功したときは、「詳しい記録」がオフの間も、ノート ID・成功した試行回数（`attempt`）・時間・データ量を `transcription.recovered`（`level: info`）として書く。
- **LOG-057** ［結合］ AI の処理（議事録の作成と AI チャット）は、始まり（種類・ノート ID・既知モデル区分）と、終わり（成功・中止・失敗時のエラー分類と番号）とかかった時間を書く。
- **LOG-085** ［単体・結合］ 文字起こしと AI の処理の通信の失敗は、時間切れ、名前解決、TLS、接続、その他に分ける。外部 API やライブラリのエラー本文は書かない。
- **LOG-058** ［単体・結合］ ログの提出の失敗（`log.submit.failed` の `kind`）も、時間切れ（`timeout`）、名前解決（`dns`）、TLS（`tls`）、接続（`connect`）、その他の通信（`network`）に分ける。大きすぎるときは `tooLarge`、入口が断ったときは `httpRejected`、応答を読めないときは `invalidResponse` とする。

### 画面の出来事と、記録に含めないもの

- **LOG-008** ［単体・結合］ 画面の出来事も、IPC の許可リストで検証した定義済みイベントと欄だけを本体のログに書く: 画面を開いたこと（`ui.loaded`: `view`〔`main`・`popup`・`companion`・`other`〕）、捕捉されなかったエラー（`ui.error`: `view`・固定のエラー分類 `kind`・アプリ同梱アセットと確認できた場合のみ `file` と `line`、`ui.unhandled_rejection`: `view`・`kind`）、本体のコマンドが失敗したこと（`ui.command_failed`: 定義済みコマンド名 `command`〔未知は `other`〕と固定のエラー分類 `kind`。引数と自由記述のエラー本文は書かない。分類は、本体が返す固定の文の先頭で決め、後ろに続く自由な文は使わない。ログの提出で「ログを送れませんでした: 」のあとに入口の説明が続き、末尾がアプリの付ける「（HTTP 429）」のときは `rateLimit` とする）。許可リストにないイベント名は `ui.invalid-event-name` とし、欄は記録しない。
- **LOG-009** ［単体・結合］ ログには、API キー、音声、文字起こし・メモ・議事録・AI チャットの本文、AI への送受信内容を含めない。
- **LOG-059** ［単体・結合］ 各イベントは、定義した欄を記録する。失敗は操作、種類、取得できた番号で示す。外部ライブラリ、サービス、画面から届いた任意の文は記録に含めない。
- **LOG-060** ［単体・結合］ ローカルパスと利用者名は、記録前に除く。対象を示すときは、種別やアプリが定めたファイル名を記録する。
- **LOG-061** ［単体・結合］ URL の診断に必要な情報は、選定済みのサービス名かホスト名を使う。URL の認証情報、パス、クエリ、フラグメント、および文字起こしの「その他（OpenAI 互換）」で入力された URL・ホスト名・自由入力のモデル名は含めない。
- **LOG-062** ［単体］ API キーの書式に一致する文字列は、長さ制限を適用する前にマスク処理する。文字列は先頭 300 文字までとし、切り詰めた場合は省略記号を付ける。
- **LOG-063** ［単体］ 1 件のイベントの値は 1,024 個までとする。上限を超える場合は、要素の多い配列の末尾から削る。削った要素の空の枠は残さない。
- **LOG-064** ［単体］ 値の数が上限（LOG-063）を超えるとき、`changed`・`sessions`・`users` は、ほかの配列を削った後に削る。`changed` の保護対象は同名の配列とする。配列を削っても制限を超える場合は、オブジェクトの欄を削る。

### 詳しい記録

- **LOG-010** ［単体・結合］ 設定画面の「このアプリについて」の「詳しい記録を残す（24 時間）」をオンにすると、その時から 24 時間だけ、細かい出来事（文字起こしの 1 回ごとの成否と時間、および 1 件ごとの話者・開始時刻・終了時刻・前後の空白を除いた文字数・送った prompt の文字数・捨てた理由）も書く。捨てた理由は、空、記号だけ、定型文、想定外の文字体系、直前に保存した結果と一致する 3 秒未満、のいずれかで、捨てていないときは空にする。文字起こしの本文と prompt の文字列は書かない。
- **LOG-066** ［単体］ 「詳しい記録を残す（24 時間）」がオンの間は「<月>/<日> <時>:<分> まで、細かい出来事も記録します。時間が過ぎると、自動でオフに戻ります。」と表示する。
- **LOG-067** ［単体］ 「詳しい記録」の 24 時間は、アプリの実行中は単調時計で測り、スリープ中の時間を含める。PC の時計を変更した場合は、残り時間を変えずに表示用の期限を更新する。
- **LOG-068** ［単体・結合］ 「詳しい記録」の残り時間は、アプリの停止中は保存した期限と起動時の PC の時刻で求め、保存時の残り時間を上限とする。期限はアプリを起動し直しても残る。期限が過ぎたら（アプリを止めている間に過ぎたときは、次に起動したときに）自動でオフに戻し、戻したことと期限を、そのときの日のログに 1 回だけ書いて、保存した期限を消す。

### ログの保存

- **LOG-011** ［単体・結合・E2E］ 設定画面の「このアプリについて」の「デバッグ用のログを保存…」を押すと、保存ダイアログ（既定の名前は「kiroscribe-debug-<年月日>-<時分>.zip」）を出し、ログのファイル、会議の検出の記録（MTG-059）、環境の情報（アプリと OS のバージョン、Windows のビルド番号、CPU の種類、詳しい記録の期限、秘密でない設定）、中身の説明を 1 つの ZIP にまとめて保存し、「デバッグ用のログを保存しました: <保存した場所>」と表示する。
- **LOG-069** ［単体・結合］ ZIP の環境の情報に入れる設定のうち API キーは設定済みかどうか、自分の呼び名とマイクは決めてあるかどうかだけを入れ、接続先（`openai`・`openrouter`・`custom`）・言語・モデルは既知の区分（自由入力や未知は `other`）にし、「その他」の URL とホスト名は入れない。環境の情報に、会議の相棒のオン・オフ（`companion`）と相棒のモデルの既知区分（`companionModel`。未知の値は `other`）を入れる。
- **LOG-070** ［単体］ デバッグ用のログを保存できるのは .zip ファイルだけ。保存ダイアログを取り消したら何も表示しない。保存できなかったら理由を表示する。
- **LOG-071** ［単体・結合］ 「デバッグ用のログを保存…」のボタンの下には短い 1 文と「詳しい内容」（始めは閉じ、提出の確認の「詳しい内容」と同じ ZIP の説明を出す）を置く。「詳しい内容」と ZIP 内の説明文に、ZIP に入るものと入らないもの（録音・ノート・文字起こし・議事録・AI チャットの内容、API キー、窓やタブの題、ローカルのパス、利用者名、外部由来の自由記述エラー本文、パニックのメッセージ）と、旧版のログ行の扱い（検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めないこと）を書く。
- **LOG-072** ［単体］ 「デバッグ用のログを保存…」のボタンの下と ZIP 内の説明には、終了理由、Windows のセッション終了通知、前回の終了記録の欠落が入ることを書く。パニック時のアプリ内のソース位置・スレッド区分・進行中の処理区分が入ることも書く。
- **LOG-073** ［単体・結合］ 保存と提出の ZIP に入れるログは原本を書き換えずに行ごとに扱う: 新形式（`v: 2`）は許可済みの欄を検証し、固定の欄の順序（`v`・`at`・`level`・`source`・`event`・`fields`）を保ち、値の上限（1,024）は再適用しない。旧形式（版なし）からは既知イベントの確認できた欄だけを取り出し、自由記述の理由や題の欄を除く。未知の版・未知のイベント・JSON として読めない行は ZIP に入れない。

### 会議の相棒とモデルの一覧

- **LOG-012** ［単体・結合］ 会議の相棒は、判定と選択の開始（`companion.started`）と結果（`companion.finished`）を書く。操作は `op` の `judge`・`select`、結果の区分は `outcome` の `requested`・`notRequested`・`found`・`notFound` で示す。失敗（`companion.failed`）には操作、エラーの分類（`kind`）、取得できた番号（`status`・`sqliteCode`・`osError`）だけを書く。
- **LOG-074** ［結合］ 提案を出したこと（`companion.suggested`）と、相棒を止める条件（`companion.stopped` の `reason`。設定オフ `disabled`、API キー未設定 `missingApiKey`、認証エラー `authError`、回数上限 `limit`、一時停止 `paused`、録音の停止 `recordingStopped`）も書く。
- **LOG-075** ［単体・結合］ 相棒のウィンドウについては、状態の変化（`companion.window.state`）に状態（`state`: `pill`・`expanded`・`hidden`・`closed`）、きっかけ（`trigger`: `recordingStarted`・`companionResumed`・`found`・`userExpand`・`userCollapse`・`userClose`・`windowClosed`・`recordingStopped`・`paused`・`disabled`・`missingApiKey`・`authError`・`limit`・`appQuit`）、見つかった件数（`foundCount`）を書く。
- **LOG-076** ［単体・結合］ 相棒のウィンドウの作成に失敗したときは `companion.window.failed` に分類（`kind`: `alreadyExists`・`io`・`runtime`・`other`）と取得できた OS エラー番号（`osError`）を書き、画面の取り込みからの除外の設定結果は `companion.window.protection` に状態（`status`: `applied`・`failed`・`unsupported`）と取得できた OS エラー番号（`osError`）を書く。
- **LOG-077** ［単体］ 資料の索引への書き込み失敗は `companion.index.write_failed` に記録する。操作（`op`）は追加・更新を `upsert`、削除を `remove` で示す。操作のほかに書くのは、エラーの分類（`kind`）、取得できた SQLite の番号（`sqliteCode`）、過去のノートの失敗を示す資料の種類（`source`: `note`）だけにする。
- **LOG-086** ［単体］ 索引を開けない失敗は `companion.index.open_failed` に記録する。書くのは、エラーの分類（`kind`）と、取得できた SQLite の番号（`sqliteCode`）・OS のエラー番号（`osError`）だけにする。
- **LOG-078** ［単体］ 履歴とブックマークの読み直しは、開始（`companion.browser.started`。読むプロファイルの数 `profiles`）と結果（`companion.browser.finished`。読めた履歴の件数 `history`・ブックマークの件数 `bookmarks` と、飛ばした理由ごとの件数 `missing`・`unopenable`・`writing`・`copyFailed`・`unsupported`）を書く。URL・題名・プロファイルの名前・フォルダの名前・パスは書かない。
- **LOG-079** ［単体・結合］ 会議の相棒の記録には、AI への送受信内容、文字起こしの本文、資料の題名、場所、発言、探した言葉は書かない（LOG-009）。
- **LOG-014** ［単体］ モデルの一覧（SET-022）の取得は、接続先の区分（`provider`）、成否（`models.fetched`・`models.failed`）、件数（`count`。成功のとき）、かかった時間（`ms`）、エラーの分類（`kind` と、取得できた番号）だけを書く。モデルの名前、接続先 URL、応答の中身は書かない。ほかの出来事と ZIP に残すモデルの名前は、保存した一覧にある Anthropic・OpenAI・OpenRouter の公開の名前と、組み込みの名前だけにし、手で入力した名前、`ft:` で始まる名前、「その他（OpenAI 互換）」の名前は `other` にする。

### 終了記録の無い停止

- **LOG-013** ［結合］ 終了記録が残らない停止の原因を後から区別できるよう、Windows のセッション終了通知、パニックの発生、および前回起動の終了記録欠落を書く。
- **LOG-080** ［単体・結合］ Windows ではメインウィンドウとイベントループ用の隠しウィンドウの両方で `WM_QUERYENDSESSION`・`WM_ENDSESSION` を監視し（イベントループ用の隠しウィンドウがクラス名で見つからないときは、同じスレッドで実行モジュールが作ったトップレベルウィンドウを監視する）、配送の順序にかかわらず既定のウィンドウ処理を変えずに `app.session_ending`（段階 `phase`: `query`・`ending`・`cancelled`、終了区分 `kind`: `shutdown`・`logoff`・`closeApp`・`critical`、フラグ `logoff`・`closeApp`・`critical`）を 1 通知あたり 1 件書く。`WM_ENDSESSION`（`wParam != 0`）をイベントループ用の隠しウィンドウが先に受けた場合も、イベントループの終了処理とプロセス終了の前に `phase: "ending"` を記録する。
- **LOG-081** ［単体・結合］ パニック時はパニックフックから `app.panic` に発生箇所の区分（`origin`: `app`・`external`・`unknown`）、アプリ自身のソースファイル（`crates/core/src/`・`crates/meeting-host/src/`・`src-tauri/src/` 配下の `.rs` のみ）と確認できた場合のみ `file`・`line`・`col`、固定のスレッド区分（`thread`: `main`・`tokioWorker`・`meetings`・`audio`・`indexer`・`other`）、およびパニック時点で進行中だった処理区分（`activeWork`: `recording`・`recordingFinishing`・`enhance`・`chat`・`updateInstalling`）を書き、書き込みロックの競合でデッドロックさせない。パニックのメッセージ・外部クレートのパス・任意のスレッド名は書かない（LOG-059・LOG-060）。
- **LOG-082** ［単体・結合］ 起動時に前回の終了記録が欠けていた場合（正常終了・更新による再起動・初回起動を除く）は、`app.previous_exit_missing` に前回起動の時刻（`prevStartedAt`）、最後に記録された既知イベント名と時刻（`lastEvent`・`lastEventAt`）、完了せず残っていた処理区分（`activeWork`）、OS の再起動を挟んだか（`osRebooted`。判定できないときは省く）、前回の起動でパニックがあったか（`hadPanic`）、取り消されていないセッション終了通知があったか（`hadSessionEnding`）、前回の起動と今回の起動でアプリの版が違うか（`versionChanged`。前回の版を保存していないときは省く）を書く。`versionChanged` の値にかかわらず、`level` は `error` とする。起動・終了状態はデータベースに保持し、デバッグ用の ZIP には含めない。
- **LOG-083** ［単体］ 保存と提出の ZIP では、`app.previous_exit_missing`（LOG-082）の `osRebooted` と `versionChanged` は真偽値のときだけ残す（LOG-073）。
- **LOG-084** ［単体・結合］ 版の違うインストーラを手で実行し、アプリが強制終了した場合は、`app.previous_exit_missing`（LOG-082）の `versionChanged` が `true` になる。同じ版の入れ直しでは `false` になる。異常停止の後に更新した場合も `true` になるため、この欄だけでは終了の理由を決めない。
