# 実機チェックリスト

自動テストでは確かめられない項目（[仕様一覧](spec/README.md)で種類に「手動」がある項目）を、実機で確かめるための手順です。A 節は、リリースのたびに、配布のあとで行います。作り替え後の初回確認は、リリースの前に 1 回行います。各手順の末尾に、対応する仕様の ID を書いています。種類に「手動」がある項目がすべてここに載っていることは、`scripts/check-spec-coverage.mjs` が確かめます。

- 所要時間は準備を含めて約 50 分です。
  本物のサービスでの会議の自動検出（A-4）が 15 分で、操作に最も時間がかかります。
  長い録音の確認（A-5）では別に約 65 分待ちます。
  待つ間は、録音を使わない作業をしてかまいません。
  会議の検出か録音の停止の判定を変えたリリースでは、Discord のミュートの確認に約 8 分（うち待ち時間 約 6 分）かかります。
- 録音の停止処理や Windows の終了処理を変更したリリースは、公開前に録音の保存を確認します。
  所要時間は約 10 分です。
- 更新処理やトレイの表示を変更したリリースは、公開前に「更新のインストーラを起動できなかった場合の確認」を行います。
  所要時間は約 15 分（ビルド時間を除く）です。
- 結果は、手順ごとに「OK／NG（起きたこと）」を残します。
- A 節で NG があったときは、配った版はそのままにします。次の版で直し、自動更新で配ります。
- 「作り替えのあと最初のリリースの前に 1 回」と書いた項目は、NG があればリリースの前に直します。
- 手順のうち、あとで自動テストに置き換えられるものには「自動化の候補」と書いています。置き換えたら、仕様一覧の種類から「手動」を外し、この一覧からも消します。
- プロキシを通さないと外部に出られない環境での動作は、この一覧の対象外です（仕様一覧の「エラーの扱い」に、未検証の項目として書いています）。

## 準備（10 分）

- Windows 10 または 11 の PC。Kiroscribe を入れたことがない Windows のユーザー（新しく作る）を用意する。
- ヘッドホンとマイク（PC の内蔵でよい）。
- 通話の相手（2 台目の PC か、スマートフォン）。Google Meet と、Slack のハドルと、今回確かめるもう 1 つのサービス（Zoom・Teams・Discord のどれか）のアカウント。拡張機能を入れた Zen か Brave。
- 会議の検出か、録音の停止の判定を変えたリリースでは、Discord のデスクトップ版のアカウントと、通話の相手も用意する。
- テスト用の OpenAI・OpenRouter・Anthropic の API キー（料金がかかる。全体で数十円ほど）。
  「その他（OpenAI 互換）」を確かめる場合は、使用する接続先の URL・モデル名・API キーも用意する。
- A 節で確かめるインストーラは、配布した版です。
- 作り替えのあと最初のリリースの前の確認では、CI（main ブランチ）が保存したインストーラを使います。

## A. 配布のあとの確認

配布のあと、リリース担当者が実機で確かめます。NG があったときは、次の版で直し、自動更新で配ります。

### A-1. インストール（5 分）

1. 新しい Windows のユーザーで、インストーラ `Kiroscribe_<バージョン>_x64-setup.exe` を実行する。
2. 「Windows によって PC が保護されました」と出たら、「詳細情報」→「実行」を選ぶ。
3. 管理者のパスワードを求められずに、最後まで進むことを確かめる。インストーラの表示が日本語であることを確かめる。
4. インストールが終わったら Kiroscribe を起動し、メインウィンドウが出ることを確かめる。設定の「このアプリについて」のバージョンが、配布したバージョンであることを確かめる。

古い版の上に入れたとき・アプリ内で更新したときにデータが残ること、アンインストールは、CI のインストールと更新のテスト（installer-e2e）が、本物のインストーラで確かめています。

対応: REL-001、REL-002

### A-2. 本物の文字起こし（5 分）

本物の音声デバイスでの取り込み（マイクの一覧・自分と相手・入力のバー・一時停止・マイクの異常）は、CI の「本物の音声デバイス」のジョブが、仮想のオーディオケーブルで確かめています。
ここでは、本物の OpenAI と OpenRouter の API で文字になることを確かめます。

1. 設定の文字起こしの接続先が「OpenAI」であることを確認し、OpenAI の API キーを保存する。
2. 新しいノートを作り、ヘッドホンをして「録音を開始」を押す。マイクに向かって 2〜3 文を話し、PC で人が話している動画を少し再生する。
3. 数秒後に、話した内容が「自分」、動画の内容が「相手」として、正しい日本語で表示されることを確かめる。
4. 「停止」を押し、最後に話した内容まで表示されることを確かめる。
5. 設定で文字起こしの接続先を「OpenRouter」に変えて保存し、OpenRouter の API キーを保存する。
6. 新しいノートで 1 回録音し、話した内容が文字になることを確かめる。確認が終わったら、接続先を「OpenAI」に戻して保存する。

「その他（OpenAI 互換）」は、実際に使う接続先があるときだけ、同じ手順で文字になることを確かめます。

対応: TRN-022

### A-3. 議事録と AI チャット（5 分）

1. A-2 で録音したノートに、メモを 2〜3 行書く。「議事録を作成」を押す。議事録が少しずつ表示され、終わるとタイトルが付く（空だった場合）ことを確かめる。メモに書いた行が濃く表示されることを確かめる。
2. 「AI チャット」を開き、「この会議で決まったことは？」を押す。回答が少しずつ表示され、内容が録音した会話に沿っていることを確かめる。
3. 設定で Claude のモデルを別のものに変えて保存し、もう一度質問して、回答が返ることを確かめる（選択メニューの 4 つのモデルのうち、既定と、もう 1 つ）。

対応: MIN-020、CHT-013

### A-4. 本物のサービスでの会議の自動検出（15 分）

検出の仕組み（拡張機能の信号、Slack のログ、Zoom の会議の窓、マイクの使用から検出して、録音を始め・止めること）と、ポップアップの表示・ドラッグは、CI が確かめています（会議アプリの名前のプログラムと、ホストへ渡す Google Meet の通知で再現する）。ここでは、本物のサービスで録音が始まり・止まることを確かめます。リリースのたびに、次の 3 つを確かめます。

- Google Meet（拡張機能を入れた Zen か Brave。参加前の画面を開いたときを含む）
- Slack のハドル（デスクトップ版）
- Zoom・Teams・Discord のデスクトップ版から 1 つ（リリースごとに順番を変える）

メインウィンドウは閉じて（トレイに残して）おきます。ブラウザの会議は、設定の「会議の自動検出」でそのブラウザが「接続済み」であることを確かめてから始めます。

1. 相手と会議・通話に入る。Google Meet は、参加前の画面を開いた時点から数える。数秒（4〜6 秒）後に、画面の右下にポップアップが出て、サービスの名前と「自動で録音・文字起こしを始めました」が表示されることを確かめる（録音セッションだけを根拠に検出した Discord では「録音を始めますか？」の確認が出て、「録音する」を押すと録音が始まる）。ポップアップが出ても、会議のウィンドウの入力（フォーカス）が奪われないことを確かめる（1 つのサービスでは、Windows の「拡大/縮小」を 125% か 150% にして、ポップアップがタスクバーにかからないことも確かめる）。
2. 「ノートを開く」を押し、自分と相手の文字起こしが増えていくことを確かめる。
3. 会議・通話を抜ける。約 20 秒後（録音セッションだけを根拠に検出した Discord は約 5 分後）に「録音を停止しました」に変わることを確かめる。
4. Slack のハドルでは、2 台目の PC やスマートフォンで相手または別端末の自分が同じチャンネルのハドルを開始・参加した状態で、確認対象の PC はハドルに参加しないまま 10 秒以上待ち、ポップアップが出ず自動録音が始まらないことを確かめる。
5. 検出しなかった・止まらなかった・未参加で録音が始まったときは、設定の「このアプリについて」の「デバッグ用のログを保存…」で zip を保存する。zip のログ（`logs/`）の `meeting.check` の行で判定の理由を確かめ、`meeting-detection.json` を回帰テストに加える（`crates/core/tests/fixtures/meetings/README.md`）。判定は次の版で直し、自動更新で配る。

対応: MTG-061、POP-001

### Discord の通話の途中のミュート

会議の検出か、録音の停止の判定を変えたリリースで、A-4 と同じ機会に行います。判定を変えていないリリースでは行いません。デスクトップ版の Discord で確かめます。会議の自動検出はオンにし、メインウィンドウは閉じてトレイに残します。

1. 通話に入っていない状態で、Discord の音声設定の入力の確認（マイクテスト）を 5 秒以上動かす。確認のポップアップが出るが、答えなければ録音が始まらないことを確かめる（60 秒答えないとポップアップが閉じ、録音もノートも作られない）。
2. 入力の確認を止め、確認のポップアップが閉じていなければ「録音しない」または × で閉じる。20 秒以上（約 30 秒）待つ。
3. Discord の通話に入り、あらためて確認のポップアップが出ることを確かめ、「録音する」を押して録音が始まることを確かめる（A-4 で Discord を選んだ回は、その通話を使い、A-4 の手順 3 で通話を抜ける前に、この節の手順 4 を行う）。
4. 通話の途中で、マイクを 30 秒ミュートする。5 分未満のミュートで録音が止まらないことを確かめる。
5. 通話を抜け、約 5 分後に録音が自動で止まることを確かめる。
6. 結果をリリースの記録に残す。

対応: MTG-064

### A-5. 長い録音の確認（操作 3 分、待ち時間 約 65 分）

録音が 1 時間を超えたときの確かめ方（確認を出す条件、「止める」「続ける」、答えがないときの停止）は、CI の結合テストが時刻を進めて確かめています。ここでは、実際の時間の流れで確認が出ることと、Windows の通知が出ることを確かめます。A-1〜A-4 が終わってから始めます。

1. 新しいノートを作り、「録音を開始」を押す。マイクをミュートにし、PC で音を鳴らさないでおく。メインウィンドウは閉じて（トレイに残して）おく。
2. 約 60 分後に、画面の右下のポップアップに「会議は終わりましたか？」と、止めるまでの残り時間が出ることを確かめる。答えずに待つ。
3. 2 分後に、ポップアップが「答えがなかったため、録音を停止しました。「<ノートのタイトル>」に保存しています。」に変わり、同じ文の Windows の通知が出ることを確かめる。トレイのメニューの「録音を停止」が選べなくなっていることを確かめる。

対応: REC-026

### A-6. デバッグ用のログの提出（3 分）

ログを zip にまとめる処理と、入口との受け渡し（ヘッダー・応答・断られたときの文）は、CI の単体・結合テストが確かめています。ここでは、本物の入口に届くことを確かめます。

1. 設定の「このアプリについて」の「デバッグ用のログを提出…」を押し、確認の文を読んで OK を押す。
2. 進み具合のあとに「ログを提出しました。提出の番号: <番号>」が出ることを確かめる。
3. 入口の README の手順で、その番号の zip を取り出せ、展開するとログが入っていることを確かめる。

対応: SET-020

### A-7. 実際の会議での相棒（5 分）

Anthropic のテスト用の資格情報を登録した状態で、Actions の `live-api` を `main` で手動実行する。
実行結果の Summary で Anthropic が確認対象になっていることを確かめる。
テストの出力で、設定画面の相棒のモデルすべての判定と選択が通ったことを確かめる。
資格情報の設定は [本物の API のテスト](development.md#本物の-api-のテスト) を参照する。

1. 配布した Windows 版に OpenAI と Anthropic の API キーを設定する。
   「会議の相棒」をオンにし、「相棒のモデル」を初期値の Claude Haiku 5.5 にする。
   資料のあるフォルダを追加するか、確認用の過去のノートを用意して「Kiroscribe の過去のノート」をオンにする。
   「設定を保存」を押し、索引ができるまで待つ。
2. 実際の会議で録音を始め、録音バーに「相棒 聞き取り中」が出ることを確かめる。
   検索対象の資料について「経費精算の手順を教えてください」のように話す。
   相手の発言で確かめるときは「相手の声（PC から流れる音声）も取り込む」をオンにする。
3. 文字起こしに発言が出てから「調べています」が出るまでの時間を測る。
   おおむね 2 秒以内であることを確かめる。
   続けて資料名と探し先が表示されるまでの時間を測り、5 秒以内であることを確かめる。
4. 資料名を押し、中央に資料の詳細が開くことを確かめる。
   測った時間を結果に残す。

対応する仕様は CMP-020、CMP-039。

#### 相棒のウィンドウの表示・画面共有除外・入力先

1. 会議のアプリ（Slack のハドルなど）を前面にして録音を始め、画面右下の会議のポップアップの真上に相棒のウィンドウが帯（高さ 40px）で表示されることと、会議のアプリの入力先（フォーカス）が奪われないことを確かめる。
2. Windows の拡大/縮小が 125%・150% や複数モニターでも、会議のポップアップと重ならず画面の作業領域に収まること、全画面表示の上にも手前で表示されることを確かめる。
3. 資料が見つかると自動で広がり、その際も会議のアプリの入力先が奪われないことを確かめる。
4. 会議のアプリで画面共有（画面全体）を開始し、相手側の画面およびスクリーンショットに相棒のウィンドウが映らないことを確かめる。
5. デバッグ用のログに `companion.window.protection`（`status: "applied"`）および `companion.window.state` が記録され、資料名・パス・発言が含まれないことを確かめる。

対応する仕様は CMP-047、CMP-053。

#### 登録した資料フォルダの改名と作り直し

1. 確認用の `Parent\Docs` を登録し、フォルダ内の資料を相棒で見つける。
2. `Docs` を `docs` に変え、「見つかりません」が出ず、ノートに保存された結果から資料を開けることを確かめる。
   資料を 1 件追加し、索引の件数が増えることを確かめる。
3. `docs` を別の場所に移し、`Parent\Docs` を作り直して新しい資料を 1 件入れる。
   一覧に「見つかりません」が表示されず、索引の件数が 1 件になることを確かめる。
   新しい資料を相棒で見つけ、ノートに保存された結果から開けることを確かめる。
4. タスクトレイから終了し、`Parent` を `parent` に変える。
   起動後も、作り直した `Docs` の資料を開けることを確かめる。
   資料を 1 件追加し、索引の件数が増えることを確かめる。

対応する仕様は IDX-010、IDX-027、CMP-032。

### A-8. 拡張機能とホストの登録（5 分）

ブラウザは閉じてから、アンインストールします。

1. Kiroscribe を起動する。
2. 次の 4 つのキー（HKCU）の既定の値が、それぞれのマニフェストのフルパスであることを確かめる。`Software\Google\Chrome\NativeMessagingHosts\dev.kiroscribe.meeting_signals`、`Software\Microsoft\Edge\NativeMessagingHosts\dev.kiroscribe.meeting_signals`、`Software\Chromium\NativeMessagingHosts\dev.kiroscribe.meeting_signals`、`Software\Mozilla\NativeMessagingHosts\dev.kiroscribe.meeting_signals`。
3. `%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-host\` に `chromium.json` と `firefox.json` があり、どちらも今の版のホストを指すことを確かめる。
4. Zen で `about:addons` を開く。歯車のメニューから「ファイルからアドオンをインストール」を選び、`%LOCALAPPDATA%\Kiroscribe\browser-extension\signed\kiroscribe-meeting-signals.xpi` を入れる。確認が出たら「追加」を選ぶ。
5. Zen で `about:debugging#/runtime/this-firefox` を開く。「Kiroscribe 会議の検出」の「拡張機能 ID」が `meeting-signals@kiroscribe.invalid` であることを確かめる。
6. Zen を終了して起動し直す。拡張機能が残っていることを確かめる。`%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-signals\signals.jsonl` に `hello` が届くことを確かめる。
7. 作り替えのあと最初の 1 回は、Brave の `brave://extensions` でデベロッパー モードをオンにし、インストール先の `browser-extension` を「パッケージ化されていない拡張機能」として読み込む。ID が `ldlikfibapfckllmljjnjomcjpjhiilh` であることを確かめる。Brave を終了して起動し直し、拡張機能が残るかと、`browser-signals\signals.jsonl` に `hello` が届くかを記録する。
8. ブラウザを閉じ、アンインストールする。4 つのキーと `browser-host` が消え、`browser-signals` は残ることを確かめる。

対応: MTG-045

## 作り替え後の初回確認

次の項目は、作り替えのあと最初のリリースの前に 1 回確かめます。NG があれば、そのリリースを始める前に直します。

### ブラウザの会議で、手元の機械で確かめること

次の 3 点は、自動テストでは確かめられません。拡張機能を入れた Zen で、作り替えのあと最初のリリースの前に 1 回確かめ、結果を残します。会議の自動検出はオンにし、メインウィンドウは閉じてトレイに残します。信号のファイルは `%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-signals\signals.jsonl` です。

1. Google Meet に、マイクをオフにして参加する。参加前の画面を開いた時点と、参加したあとに、`mics` の `micCount` が 1 以上のままかを見る。1 以上なら、録音の表示が出ることを確かめる。退出すると `micCount` が 0 になり、約 20 秒後に録音が止まることを確かめる。
2. Google Meet の参加前の画面を開き、そのタブを隠す（別のタブを前面にする）。5 秒ごとの `mics` が、隠したあとも届き続けるかを、信号のファイルの `receivedAt` の間隔で見る。75 秒以上途切れなければ、隠しただけでは会議が終わらない。
3. Slack・Discord・Teams・Zoom のブラウザ版で、通話または会議に入る。それぞれのホスト名（`app.slack.com`、`discord.com`、`teams.microsoft.com` か `teams.live.com` か `teams.cloud.microsoft`、`zoom.us` のサブドメイン）の `mics` で、`micCount` が 1 以上になるかを見る。1 以上なら、そのサービスの録音が始まることを確かめる。

### Teams・Discord にミュートのまま参加したとき

デスクトップ版の Teams と Discord で、マイクを切ったまま参加したときにマイクを使い続けるかは、自動テストでは確かめられません。作り替えのあと最初のリリースの前に 1 回確かめ、結果を残します。会議の自動検出はオンにし、メインウィンドウは閉じてトレイに残します。

1. Teams の会議に、マイクをミュートにしたまま参加する。数秒後に録音が始まるかを見る。始まらなければ、ミュートの間はマイクを使っていない。そのときは、ミュートを解除して録音が始まることを確かめる。
2. 会議を抜ける。約 20 秒後に録音が止まることを確かめる。
3. Discord の通話でも、1 と 2 と同じことを確かめる。
4. 結果（ミュートのまま録音が始まったか、解除してから始まったか）を、リリースの記録に残す。

## 更新のインストーラを起動できなかった場合の確認

更新処理やトレイの表示を変更したリリースの公開前に、Windows の確認用ユーザーで行います。

### テスト用の更新の準備

確認する版のソースで `npm ci` と `npm run build:e2e:installer` を実行します。
`target\installer-e2e\Kiroscribe_0.0.1_x64-setup.exe` を既定の場所に入れます。
インストールの完了画面では、Kiroscribe を起動せずに終了します。
[インストールと更新の通しのテスト](development.md#インストールと更新の通しのテストwindows)

リポジトリのルートで Windows PowerShell を開き、署名済みの 0.0.2 を模擬サーバーで配ります。
手動の更新中にメインウィンドウを閉じられるよう、Enter を押すまでファイルの応答を保留します。
設定ファイル（`config.json`）の `nativeStartupDialog: true` は、E2E 用のビルドでも更新の確認ダイアログを本物で出して手順 1 を進めるために指定します。

```powershell
@'
import fs from "node:fs";
import path from "node:path";
import { createGate, startMockServer } from "../../e2e/lib/mock-server.mjs";
import { publishFile } from "../../e2e/lib/update-fixture.mjs";

const folder = "target/installer-e2e";
const { new: update } = JSON.parse(fs.readFileSync(`${folder}/build.json`, "utf8"));
const server = await startMockServer();
const download = createGate();
const serve = server.server.listeners("request")[0];
server.server.off("request", serve).on("request", async (req, res) => {
  if (req.url.startsWith("/update/files/")) await download.promise;
  serve(req, res);
});
publishFile(server, {
  version: update.version,
  fileName: path.basename(update.installer),
  bytes: fs.readFileSync(update.installer),
  signature: fs.readFileSync(update.signature, "utf8").trim(),
});
fs.writeFileSync(`${folder}/config.json`, JSON.stringify({
  ...server.endpoints,
  nativeStartupDialog: true,
}));
process.stdin.once("data", download.open);
console.log(server.endpoints.updateEndpoint);
'@ | Set-Content -Encoding UTF8 target\installer-e2e\serve.mjs
node target\installer-e2e\serve.mjs
```

### 起動失敗の再現

別の Windows PowerShell をリポジトリのルートで開き、次を実行します。
Kiroscribe 専用の NTFS の一時フォルダで、ファイルの実行権限だけを拒否します。
更新プラグインは、署名検証と書き出しが済んだインストーラを `ShellExecuteW` で起動します。
[tauri-plugin-updater 2.14.1 の起動処理](https://github.com/tauri-apps/plugins-workspace/blob/128190689dbe59b59d344e01bf07b00862aa3791/plugins/updater/src/updater.rs#L1009-L1048)・[icacls の実行権限](https://learn.microsoft.com/ja-jp/windows-server/administration/windows-commands/icacls)・[Windows の権限の継承](https://learn.microsoft.com/ja-jp/windows/win32/secauthz/ace-inheritance-rules)

```powershell
$work = (Resolve-Path 'target\installer-e2e' -ErrorAction Stop).Path
$installerTemp = Join-Path $env:LOCALAPPDATA "kiroscribe-upd-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $installerTemp -ErrorAction Stop | Out-Null
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
icacls.exe $installerTemp /deny "*${sid}:(OI)(IO)(X)"
if ($LASTEXITCODE -ne 0) { throw 'ファイルの実行拒否を設定できませんでした' }

$start = New-Object System.Diagnostics.ProcessStartInfo
$start.FileName = "$env:LOCALAPPDATA\Kiroscribe\kiroscribe.exe"
$start.Arguments = ('"--kiroscribe-e2e-dir={0}"' -f $work)
$start.UseShellExecute = $false
$start.EnvironmentVariables['TEMP'] = $installerTemp
$start.EnvironmentVariables['TMP'] = $installerTemp
[System.Diagnostics.Process]::Start($start) | Out-Null
```

1. 自動インストールをオフにした状態で「更新を確認」を押す。
   0.0.2 の知らせが出たら設定を閉じ、サイドバーの「更新」を押す。
   確認に同意し、メインウィンドウを × で閉じてから、模擬サーバーの PowerShell で Enter を押す。
2. メインウィンドウが表示され、「更新をインストールできませんでした」と理由が出ることを確かめる。
   トレイのアイコンが表示されていることを確かめる（隠れているアイコンの一覧も見る）。
   メインウィンドウを閉じ、トレイのメニューの「Kiroscribe を開く」で開き直せることを確かめる。
3. 「新しいバージョンを自動でインストールする」をオンにして保存する。
   更新の準備ができたという表示を確認し、メインウィンドウを閉じる。
   自動の起動失敗がログに出たら、メインウィンドウが閉じたままであることを確かめる。
   トレイのアイコンが表示され、「Kiroscribe を開く」で開けることを確かめる。

Windows がアクセス拒否のダイアログを表示した場合は、そのダイアログを閉じてから確かめます。
`target\installer-e2e\data\logs\` で、各試行の `app.exit`（`reason` が `update`）に続く `update.install_failed` を確認します。
その `osError` は `5`（アクセス拒否）、`auto` は手動で `false`、自動で `true` です。
自動インストールの判定は 1 分ごとに行われます。

### 確認後の後片付け

テスト用の Kiroscribe を終了し、アンインストールします。
トレイから終了できない場合は、タスク マネージャーで終了します。
模擬サーバーを Ctrl+C で止めます。
リポジトリのルートで開いた PowerShell で、次のコマンドを実行します。

```powershell
Remove-Item -LiteralPath 'target\installer-e2e' -Recurse -Force
Get-ChildItem $env:LOCALAPPDATA -Directory -Filter 'kiroscribe-upd-*' | Remove-Item -Recurse -Force
```

対応する仕様は UPD-015、UPD-030。

## Windows のセッション終了時の録音保存（約 10 分）

録音の停止処理や Windows の終了処理を変更したリリースの公開前に行います。
Windows の確認用ユーザーに、CI（main ブランチ）が保存した公開予定の版のインストーラをインストールし、録音できる状態にします。

1. 確認用のノートで録音し、最後の発話の直後に Windows からサインアウトする。
2. 同じユーザーでサインインし直し、Kiroscribe でノートを開く。
   最後の発話が文字起こしに残っていることを確認する。
3. 設定の「このアプリについて」で「デバッグ用のログを保存…」を選ぶ。
   ZIP の `logs/` で、サインアウトした回の `recording.stopped` と `app.exit`（`reason` が `sessionEnding`）を確認する。
   サインイン後の起動で `app.previous_exit_missing` が記録されていないことを確認する。
4. 新しいノートで、最後の発話のあとに「一時停止」を押した場合も同じ確認を行う。
5. 新しいノートで録音を始め、20 秒ほど話し続ける。
   別の PowerShell で `Start-Sleep -Seconds 3; shutdown /l` を実行し、3 秒の待ちの間に話し続けたまま「停止」を押す（「文字起こしを仕上げています…」の表示中にサインアウトさせる）。
   サインイン後にノートを開いて最後の発話が残っていることを確認し、保存した ZIP の `logs/` で `recording.stopping` → `app.session_ending`（`phase` が `query`）→ `recording.stopped` → `app.exit` の順に記録されていることを確認する。
   `recording.stopped` が `app.session_ending` より先に出ていた場合は、仕上げ完了後のサインアウトになっているため手順 5 をやり直す。

対応する仕様は TRY-012。

## 公開の直後

公開の直後の確認は、リリースのワークフローが行います（利用者のアプリが見る latest.json が新しいバージョンを指し、そこから取得したインストーラが、ビルドしたものと同じで、署名をアプリの公開鍵と 1 つ前のリリースの公開鍵で検証できること。ビルドの来歴の証明も確かめます）。確かめられなければ、ワークフローがリリースをプレリリースに戻して、利用者のアプリに配られないようにします。

アプリ内の更新（ボタンを押した場合と自動の場合、署名の合わない更新を入れないこと）・古い版の上へのインストール・アンインストールは、CI のインストールと更新のテスト（installer-e2e）が、本物のインストーラで確かめています。リリースのワークフローは、このテストが通らなければ公開しません。

## 対応する仕様の一覧

| 手順 | 目安 | 仕様の ID |
| --- | ---: | --- |
| A-1 インストール | 5 分 | REL-001、REL-002 |
| A-2 本物の文字起こし | 5 分 | TRN-022 |
| A-3 議事録と AI チャット | 5 分 | MIN-020、CHT-013 |
| A-4 本物のサービスでの会議の自動検出 | 15 分 | MTG-061、POP-001 |
| Discord の通話の途中のミュート | 約 8 分（うち待ち時間 約 6 分） | MTG-064 |
| A-5 長い録音の確認 | 3 分（待ち時間 約 65 分） | REC-026 |
| A-6 デバッグ用のログの提出 | 3 分 | SET-020 |
| A-7 実際の会議での相棒 | 5 分（CI の待ち時間を除く） | CMP-020、CMP-039 |
| A-8 拡張機能とホストの登録 | 5 分 | MTG-045 |
| 更新のインストーラを起動できなかった場合の確認 | 約 15 分（ビルド時間を除く） | UPD-015、UPD-030 |
| Windows のセッション終了時の録音保存 | 約 10 分 | TRY-012 |
