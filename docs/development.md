# 開発の手順

Kiroscribe をビルドする人と、拡張機能を署名する人のための説明です。リリースの出し方は [release.md](release.md) に、アプリの使い方は [guide.md](guide.md) にあります。

## 構成

```text
crates/core/   画面に依存しないロジック（保存・音声処理・文字起こし・Claude API・書き出し）
src-tauri/     Tauri アプリ（コマンドとイベント）
e2e/           実際のアプリを起動して操作するテスト（E2E）と、Linux で本物のブラウザに拡張機能を入れるテスト
src/           画面（React + TypeScript）
scripts/       リリース用のスクリプト・仕様とテストの対応の検査と、そのテスト
browser-extension/  会議のページでマイクの数を数える拡張機能
crates/meeting-host/  Native Messaging のホスト（本体とは別の実行ファイル）
.github/       CI・リリース・依存関係の検査・網羅率の計測のワークフロー
docs/          使い方（guide.md。アプリのヘルプにも表示される）とスクリーンショット
docs/meeting-detection.md  会議の検出の設計（理由・採らなかった方法・実装の方法・出典）
docs/spec/     仕様一覧（振る舞いを 1 項目ずつ書いたもの）と、未対応の一覧。まだ実装していない機能の仕様は planned/
docs/release.md  リリースの出し方と、更新用の署名鍵
docs/release-checklist.md  実機チェックリスト
```

## 必要なもの

- Rust（stable）と Node.js（必要な版は、依存が求める版に合わせて `package.json` の `engines` に書いてある）
- Windows: Visual Studio Build Tools（C++）と WebView2
- Linux（開発用）: `libwebkit2gtk-4.1-dev`、`libasound2-dev`、`libssl-dev` など（[Tauri の前提条件](https://v2.tauri.app/start/prerequisites/)）

## 主なコマンド

```bash
npm ci                        # 依存関係のインストール
npm run lint                  # ast-grep で経過時間とロックの規則をテストし、対象コードを検査
npm run tauri dev             # アプリを開発モードで起動
npm run dev                   # ブラウザで画面だけを確認（デモデータ。保存されない）
npm test                      # 画面のテスト（vitest）と Rust のテスト（cargo test）
cargo fmt --all -- --check    # Rust ワークスペース全体の書式の検査
(cd scripts && node --test)   # リリース用スクリプトのテスト
node scripts/check-spec-coverage.mjs   # 仕様一覧の項目が、テストとチェックリストに結び付いているか
npm run test:web:coverage     # 画面のテストの網羅率（結果は target/coverage-web/）

# インストーラの作成（target/release/bundle/nsis/ にできる）
npm run tauri build -- --config scripts/tauri.ci.conf.json

# 録音デバイスの動作確認（API は呼ばない）
cargo run -p kiroscribe-core --example record_probe -- 15
```

`--config scripts/tauri.ci.conf.json` は、更新用の署名を付けずにビルドするための指定です。付けないと、署名鍵（`TAURI_SIGNING_PRIVATE_KEY`）がないというエラーで止まります。

## スクリプトの一覧

ワークフローやビルドから実行するスクリプトのうち、このページのほかの節と [release.md](release.md) で説明していないものです。

| スクリプト | 役割 | 流す場所 |
| --- | --- | --- |
| `scripts/apt-install.sh` | apt のパッケージを入れる。制限時間（初期値 5 分）を超えたときは、合計 3 回まで試す。`--webdriver` を付けると WebKitWebDriver も入れる | `coverage.yml`・`e2e.yml`・`live-api.yml`・`mutants.yml` |
| `scripts/check-published-installer.mjs` | 同じ版のリリースが公開済みかを調べる。公開済みでインストーラが違うか無いときは失敗する | `release.yml`（署名と添付の前） |
| `scripts/make-latest-json.mjs` | アプリ内の更新が読む `latest.json` を作る | `release.yml` |
| `scripts/make_test_vectors.py` | 追加の署名（ML-DSA-65）の検証コードに渡すテストベクトルを作る。openssl 3.5 以上が要る | `coverage.yml` |
| `scripts/mutants.mjs` | 変異テストの対象の集計と分割、分割ごとの実行と結果の集計、未完了の件数の合計を行う | `mutants.yml` |
| `scripts/prepare-mutants.sh` | 変更行の差分を作り、変更があれば、版とハッシュを固定した cargo-mutants を取得する | `mutants.yml` |
| `scripts/stage-meeting-bundle.mjs` | ビルドした Native Messaging のホストを、インストーラに入れるための `src-tauri/resources/meeting/` へ写す | `tauri build` の前処理（`tauri.conf.json` の `beforeBuildCommand`） |
| `scripts/update_signature.py` | 更新のファイルに ML-DSA-65 の署名を付け、`latest.json` の署名を確かめる。openssl 3.5 以上が要る | `release.yml`、E2E の更新のテスト |
| `scripts/verify-published-release.mjs` | 公開した直後のリリースを、アプリと同じ取得先からたどって確かめる | `release.yml`（公開の直後） |
| `scripts/verify-update-signature.mjs` | 更新の署名（`.sig`）が、指定した 1 つの `tauri.conf.json` の公開鍵で検証できるかを確かめる | `release.yml`（公開の前。今の公開鍵と 1 つ前のリリースの公開鍵で、2 回呼ぶ） |
| `e2e/check-release-binary.mjs` | 配布するビルドに、E2E テスト用の差し替えが入っていないことを確かめる | `ci.yml`・`release.yml` |

## Rust の変異テスト

`mutants` ワークフローは、プルリクエストで変更した `crates/core` の Rust コードを一部書き換え、テストが失敗するかを調べます。
配布用のプルリクエスト（base が `main` で、ブランチ名が `s-tabana/kiro-release-` で始まるもの）では流しません。
変更は `next` へのプルリクエストで調べ終えているためです。
`main` に直接出す修正では流します。
追加・変更した行と変異の行範囲が重なる場合だけ計測します。
削除だけの変更は対象外です。

検出されなかった箇所は、テストの抜けの候補です。
Linux でコンパイルされない Windows 専用コードも未検出に含まれます。
0件でも、テストが十分とは限りません。
呼び出しの省略や定数の変更などは作りません。

### 手元での実行

Linux で、作業ツリーと HEAD が一致している状態で実行します。
`origin/next` はプルリクエストのマージ先に合わせます。

```bash
cargo install cargo-mutants --version 27.1.0 --locked
mkdir -p target
BASE_SHA=$(git rev-parse origin/next) node scripts/mutants-diff.mjs > target/core.diff
cargo mutants -p kiroscribe-core --in-diff target/core.diff --list
cargo mutants -p kiroscribe-core --in-diff target/core.diff --jobs 2 --timeout 120 --cargo-arg=--locked
```

### 結果と除外

CI の Summary に比較先のブランチ名とコミット、除外数、分割ごとの結果が出ます。
マージ先だけを変更した場合は再集計されません。
現在のマージ先と表示を照合してください。
未検出の一覧は警告の注釈と、手元の `mutants.out/missed.txt` でも確認できます。
変異ごとのテスト実行は120秒が上限です。
ビルドごとの時間制限はありません。
計測ジョブでは準備と再実行を含めて55分で計測を打ち切ります。
確認不可はビルドできない変異と、ジョブの打ち切りで結果が出なかった変異の合計です。
チェックの一覧の「Rust の変異の未完了 N 件」は、打ち切りで結果が出なかった変異の件数です。
失敗などで件数が残らなかった分割がある場合は、その分を含まない「N 件以上」になります。
対象の変異が無い場合は「Rust の変異の未完了 対象なし」になります。
対象が多く分割が5以上になる場合、同時に動く分割は4つまでで、残りは順に始まります。

動作が変わらないことを確認した変異は、`.cargo/mutants.toml` の `exclude_re` に理由のコメントと正規表現を1件ずつ追加します。
ファイル名、変更内容、関数名を指定し、行番号には依存させません。
`cargo mutants -p kiroscribe-core --list` に `--no-config` を付けた場合と比較し、対象の1件だけが除外されることを確認します。

## 拡張機能と Native Messaging のホスト

会議のページのマイクの数を、この PC の Kiroscribe へ渡す部品です。
マイクの数が1以上のタブを、会議の候補にする（[mtg.md](spec/mtg.md) の MTG-046）。

| 場所 | 内容 |
| --- | --- |
| `browser-extension/` | 拡張機能のソース。Chromium 系と Firefox 系で同じもの |
| `crates/meeting-host/` | ホストの crate。本体とは別の実行ファイル |
| `browser-extension/signed/kiroscribe-meeting-signals.xpi` | addons.mozilla.org で「自分で配る」（unlisted）の署名を受けた xpi。インストーラに入る |

`npm run tauri build` は、画面のビルドのあとでホストをリリースビルドし、同梱用のフォルダへコピーします。
ホストだけを作るときは、次です。

```bash
cargo build -p kiroscribe-meeting-host --release
node scripts/check-browser-extension.mjs
```

拡張機能の版は、`browser-extension/manifest.json` の `version` です。
アプリの版とは別に上げます。
addons.mozilla.org は、同じ版を署名し直せないためです。
アプリの版を上げるとき、拡張機能の中身が変わっていなければ、拡張機能の版は上げません。
検査は、アプリの版がそろっていることと、拡張機能のソースと署名した xpi が一致することを確かめます。

リリース用のビルドは、起動のたびにホストを `%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-host\<版>\` へ写し、マニフェストと 4 つのキーを揃えます。
中身が同じなら、書き直しません。
失敗しても、アプリの起動は続けます。
一時ファイルは、成功したときも失敗したときも残しません。
デバッグビルドは、利用者の登録を書き換えないため、登録しません。
E2E テスト用のビルドは、作業フォルダの `registerNativeHost` が true のときだけ登録します。

アンインストーラは、更新の入れ替えを除き、同梱のホストに `--uninstall` を渡します。
4 つのキーと、2 つのマニフェストと、写したホストを消します。
信号のファイルは残します。

### Zen の署名

Firefox 系は、署名した xpi をファイルから入れます。
署名した xpi は `browser-extension/signed/kiroscribe-meeting-signals.xpi` です。
インストーラは `browser-extension/` をそのまま入れるので、このファイルもインストール先に入ります。
パスは `%LOCALAPPDATA%\Kiroscribe\browser-extension\signed\kiroscribe-meeting-signals.xpi` です。

Zen では、次の手順で入れます。

1. `about:addons` を開く。
2. 歯車のメニューから「ファイルからアドオンをインストール」を選ぶ。
3. `%LOCALAPPDATA%\Kiroscribe\browser-extension\signed\kiroscribe-meeting-signals.xpi` を選ぶ。
4. 確認が出たら「追加」を選ぶ。

拡張機能の ID は、`about:debugging#/runtime/this-firefox` で確かめます。
「Kiroscribe 会議の検出」の「拡張機能 ID」が `meeting-signals@kiroscribe.invalid` であれば、目的の拡張機能です。
実機の手順は、[実機チェックリスト](release-checklist.md)の A-8 にあります。

拡張機能の中身を変えたときは、次の順で署名し直します。

1. `browser-extension/manifest.json` の `version` を、いま署名されている版より上げる。アプリの版は、ここでは変えない。
2. 下の用意ができていれば、`node scripts/sign-browser-extension.mjs` を実行する。
3. `node scripts/check-browser-extension.mjs` で、ソースと署名した xpi が一致することを確かめる。
4. 署名した xpi を、版の変更と同じコミットに含める。

xpi を同じコミットに含めないと、検査は失敗します。
署名した xpi の中の版が、ソースと違うためです。
署名は CI では行いません。
リリース担当者が次を用意してから、上の 2. のスクリプトを実行します。

- addons.mozilla.org のアカウントを作る。
- API の鍵（JWT の issuer と secret）を発行する。発行の手順は Extension Workshop の「Obtain your API key」にある（確認日 2026-11-29）。https://extensionworkshop.com/documentation/develop/getting-started-with-web-ext/
- 鍵は環境変数 `WEB_EXT_API_KEY` と `WEB_EXT_API_SECRET` に置く。リポジトリ、コマンドの引数、CI のログには置かない。
- Node.js の LTS で `npm install --global web-ext` を実行する。`web-ext` 8 以降は `--channel` が必須（確認日 2026-11-29）。https://extensionworkshop.com/documentation/develop/web-ext-command-reference/

```bash
node scripts/sign-browser-extension.mjs
```

スクリプトは `web-ext sign --channel=unlisted` を実行し、署名した xpi を同梱の場所へ置きます。
鍵は引数に渡しません。
出力に鍵が出た場合は、`***` に置き換えてから表示します。
`web-ext sign` は、`browser-extension/.amo-upload-uuid` に書きます。
拡張機能のソースディレクトリの中です。
次の署名で同じアドオンを更新するには、`manifest.json` の拡張機能 ID を使います。
sign の節に、このファイルを渡す指定はありません（web-ext の command reference。web-ext 8 以降。確認日 2026-11-29）。
https://extensionworkshop.com/documentation/develop/web-ext-command-reference/
このファイルはコミットしません。

Chromium 系は、インストール先の `browser-extension` フォルダを、デベロッパー モードで「パッケージ化されていない拡張機能」として読み込みます。
ID は `ldlikfibapfckllmljjnjomcjpjhiilh` です。
Firefox 系の ID は `meeting-signals@kiroscribe.invalid` です。

収集の宣言は `browsingActivity` だけです。
ホスト名を、ブラウザの外のプログラムへ渡すためです。
PC の外には送りません。
新しい拡張機能は、2025-11-03 以降この宣言が要ります（確認日 2026-11-29）。
https://extensionworkshop.com/documentation/develop/firefox-builtin-data-consent/
宣言の画面は Firefox 140 以降なので、`strict_min_version` は 140.0 です。

### 登録先

確認日は 2026-11-29 です。

| 事実 | 出典 |
| --- | --- |
| Chrome は HKCU の `Software\Google\Chrome\NativeMessagingHosts\<名前>` の既定の値に、マニフェストのフルパスを書く。`allowed_origins` は `chrome-extension://<ID>/` で、ワイルドカードは使えない。標準入力は 4 バイトの長さのあとに JSON。Windows では入出力をバイナリにする。ホストからブラウザへの 1 件は 1MB まで | Chrome for Developers「Native messaging」 https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging |
| Edge は `Software\Microsoft\Edge`、`Software\Chromium`、`Software\Google\Chrome` の順で、最初に見つけたものだけを読む | Microsoft Edge「Native messaging」 https://learn.microsoft.com/en-us/microsoft-edge/extensions/developer-guide/native-messaging |
| Firefox は HKCU の `Software\Mozilla\NativeMessagingHosts\<名前>` を読む。許す拡張機能は `allowed_extensions` にアドオンの ID で書く | MDN「Native manifests」 https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_manifests |

## 仕様とテスト

Kiroscribe の振る舞いは、[仕様一覧](spec/README.md)（`docs/spec/`。領域ごとに 1 ファイル）に、確かめられる単位で 1 項目ずつ書いてあります。
項目の行の形と印の意味は、仕様一覧の「項目の読み方」にあります。
すべての項目を自動テストか実機チェックに結び付け、結び付いていない項目があれば CI が失敗するようにしています（種類が「未検証」の項目と、テストの無い文の一覧に載っている項目を除く）。

### 確かめ方の種類

| 種類 | 内容 | 検査が求めるもの |
| --- | --- | --- |
| 単体 | Rust の部品のテスト、画面（React）の部品のテスト。外部とは通信しない | その ID を参照するテスト |
| 結合 | 模擬のサーバー（文字起こしの接続先・Anthropic・GitHub の代わり）、ファイルのデータベース、実際の OS の機能を相手にするテストと、本体のコマンドの層を通すテスト | その ID を参照するテスト |
| E2E | 実際のアプリを起動して、画面を操作するテスト | `e2e/` の下のテストからの参照 |
| 手動 | 実機でしか確かめられないもの（実際のマイク、実際の会議アプリ、Windows へのインストール・自動起動、実際の API、実際の更新） | [実機チェックリスト](release-checklist.md)の、手順の「対応: 」の行への記載 |
| 未検証 | 自動テストでも実機チェックでも確かめていないもの（ほかの種類と一緒には書かない） | なし |

### テストと項目の結び付け

**テストに仕様の ID を書いて、項目に結び付けます。** 書き方は 1 つだけで、角かっこに入れた ID です。1 つのテストが複数の項目を確かめるときは、続けて書きます。
角かっこを付けた番号は、テストに結び付ける書き方です。説明で番号を指すときは、角かっこを付けません。

```rust
// [NOTE-004][NOTE-021]
#[test]
fn list_notes_newest_first_with_preview() { /* … */ }
```

```ts
it("[NOTE-014] 確認してからノートを削除し、次のノートを選ぶ", async () => { /* … */ });
```

- Rust: `#[test]`・`#[tokio::test]` の付いた関数の直前に続くコメント（`//`・`///`）に書きます。属性と同じ行の `//`・`///` のコメントも読みます。関数の名前は変えません。
- vitest・node:test・E2E: `it(…)`・`test(…)` の名前の文字列に書きます（`it.each(表)("[ID] …", …)` と、型引数を付けた `it.each<型>(表)("[ID] …", …)` の形も拾います）。型引数の `<` は、`it.each` などの直後に空白を入れずに書きます。
- `#[ignore]`、`.skip`、`.todo`、`.fixme` のテストと、テストの組や手順の宣言（`test.describe`・`test.step`）は、数えません。
  `crates/core/tests/live_api.rs` の `#[ignore = "live-api.yml で流す"]` は、専用の CI で実行するため数えます。
  数えないテストの番号にほかのテストが無いときは、テストが無いものとして失敗にします。
- 検査自身のテスト（`scripts/lib/spec-config.mjs` の `sampleTestFiles`）は、中の ID が検査に渡す見本なので読みません。
- 置き場所で層を分けます。`e2e/` の下は E2E、`src-tauri/` の下は本体のコマンドの層、それ以外（`crates/`、`src/`、`scripts/`）は単体・結合です。

### 検査

**検査**は `node scripts/check-spec-coverage.mjs` です（CI とリリースのワークフローでも動きます）。
項目の数と、テストとの対応の状況は、`node scripts/check-spec-coverage.mjs` が表示します（CI では、ジョブの Summary に出ます）。
次の場合は、失敗します。

- 「確かめ方の種類」の表の「検査が求めるもの」がそろっていない項目がある。
- テストが、仕様一覧にない ID を参照している。
- テストのファイルに、どのテストにも結び付かない角かっこの番号がある（「結び付かない番号」の節）。
- `docs/spec/<領域>.md` に、番号の付いた項目（続きの行を含む）、見出し、ファイルの先頭の紹介の段落、見出し「説明」の節のどれにも入らない行がある。
- 1 つの番号に 4 文以上あり、[long-items.txt](spec/long-items.txt) に載っていない。
- 項目の行か続きの行（コードブロックを除く）で、かっこ（）・かぎかっこ「」・コード（`…`）が行の中で閉じていない。
- `long-items.txt` の番号の文の数が、一覧の数と違うか、3 文以下になった。
- [untested.txt](spec/untested.txt) の番号と種類のテストができた。
- 実機チェックリストに、同じ名前の手順（「対応: 」の行がある節）が 2 つある。

文の数え方と、番号の要らない行の書き方は、仕様一覧の「項目の読み方」にあります。
フォルダの場所、テストの置き場所、種類とテストの層の名前は、設定ファイルで決めます（「検査の設定」の節）。

### 結び付かない番号

読み取れない書き方のテストを見落とさないために、検査はテストのファイルの全体から角かっこの番号を探します。
対象は、接頭辞が仕様一覧にある番号です。
次の表のどの場所にも無い番号は、ファイルと行を示して失敗にします。

| 読み取り方 | 番号を書ける場所 |
| --- | --- |
| `"script"` | テストの名前から、そのテストの呼び出しの閉じかっこまで |
| `"rust"`・`"kotlin"`・`"bash"` | テストの直前のコメントから、関数の終わりまで |
| すべて | 数えないと決めている宣言（`.skip`・`.todo`・`.fixme`・`@Ignore`・`#[ignore]`）の範囲 |

- `test.describe` などの組の名前に書いた番号は、テストの名前に移します。
- `it.each` の表に書いた番号は、表の値をテストの名前に入れる場合も失敗にします。
- 本体の終わりを読めないテストは、本体の中の番号も失敗にします。
- 名前の文字列の後（空白とコメントを除く）が `,` か `)` でないテスト（`+` で文字列をつないだ名前など）は、名前より後の番号も失敗にします。
- 設定の読み取りの関数で読むファイルは、番号の場所が分からないため、確かめません。
- 設定の `sampleTestFiles` のファイルは読みません。

番号がすでにテストの名前か直前のコメントにあるのに失敗するときは、検査がテストの書き方を読み取れていません。
JavaScript は `it("名前", …)` か `it.each(表)("名前", …)` の形に書き換えます。
Rust は、`#[test]` の付いた関数にして、番号をその直前のコメントに書きます。
読み取らない形には、表をテンプレートで書いた `it.each` と、`it.skipIf(条件).each(…)` があります。

### 変更の前と後の比較

`scripts/spec-diff.mjs` は、比べる先との merge-base と作業ツリーを比べます。
手元では、次のコマンドで実行します（`--body` は省略できます）。

```sh
node scripts/spec-diff.mjs --base origin/next --body <PR の本文のファイル>
```

次の 5 つを一覧にします。一覧に出ても失敗にはしません。
一覧の番号は、テストも直す必要があるかと、条件ごとにテストがあるかを確かめます。
消した番号は、動きをなくしたのか、番号を付け替えたのかを確かめます。

- 文が変わったのに、結び付いたテストの中身が 1 つも変わっていない番号
- 結び付いたテストの数が減った番号
- 仕様から消した番号（前の文と、前のテストの場所。同じ文がこの PR でほかの番号に増えたときは、その番号も添える）
- 「説明」の節と紹介の段落に増えた文
- 足した番号と文が変わった番号の、文とテストの場所

「文が変わった」の判定では、空白、改行、番号の表記（角かっこ、区切りの記号）の違い、番号だけのかっこの追加と削除、項目の場所の移動、項目の中の文の順番の入れ替えを除きます。
文の中の番号を別の番号にしたときと、別の番号へ文を移したときは、「文が変わった」に出ます。
テストの中身の比較では、コメント、空白、改行、テストの名前の文字列（Rust は関数の名前）を除きます。
テストの本体を読めなかったときは、変わったとみなさず、読めなかったテストを一覧に出します。

次の場合は、失敗します。

- PR の本文の節「## 変わった動き」が、下の書き方に合わない。
- `untested.txt` に足した新しい番号の文が、変更前の仕様にない。
- `untested.txt` に足した番号が変更前の仕様にあり、下の 3 つの条件のどれかを満たさない。
- `long-items.txt` に番号を足したか、文の数を増やした。

変更前の仕様にある番号を `untested.txt` に足せるのは、次の 3 つをすべて満たす場合です。

- その番号の文が減っている。
- その番号に残った文は、すべて変更前の同じ番号にあった。
- 変更前にその番号に付いていたテストの中身が、すべて変更後のテストに残っている（中身が同じテストは、数も比べる）。

テストの番号の付け替え、名前の変更、ファイルの移動はできます。
テストを削除したとき、中身を変えたとき、中身を読めないときは、足せません。
変更前の仕様にない新しい番号は、すべての文が変更前の仕様にある場合だけ足せるため、主語や条件を補った文を持つ新しい番号には、同じ PR でテストを足します。

CI では `.github/workflows/spec-diff.yml` が、PR の作成、更新、本文の編集のたびに実行します。
`main` への PR では、一覧を出すだけにします。
Dependabot の PR では、本文の節を確かめません。
このワークフローは、必須のチェックではありません。

### PR の本文の「変わった動き」

製品のコード（`src/`・`src-tauri/`・`crates/`・`browser-extension/` のうちテスト以外）か `docs/spec/` を変える PR は、本文に節「## 変わった動き」を書きます。
足した番号、文が変わった番号、消した番号は、すべて表に書きます。1 つの欄に複数の番号を書けます。

```markdown
## 変わった動き

| 変わった動き | 仕様の番号 |
| --- | --- |
| タイトルを 100 文字までにした | NOTE-032 |
```

足した番号、文が変わった番号、消した番号がどれもないときは、表の代わりに「なし（理由）」の 1 行を書きます。

```markdown
## 変わった動き

なし（内部の整理で、動きは変わらない）
```

版の番号だけを上げる PR と、依存だけを変える PR も、製品のコードを変えるときは「なし」と理由を書きます。

```markdown
## 変わった動き

なし（版の番号を上げるだけで、動きは変わらない）
```

```markdown
## 変わった動き

なし（依存の版を上げるだけで、動きは変えていない）
```

複数の PR をまとめた PR では、元の PR の表の行を合わせて、1 つの表に書きます。

### 仕様と確かめ方の対応の一覧

CIは、項目ごとの確かめ方と、確かめているテストや手順の一覧を毎回作る。
全体の件数と領域ごとの表はジョブのSummaryに出て、HTMLは成果物の`spec-report.html`（14日間保存）をダウンロードしてブラウザで開く。
HTMLの先頭から、実機だけで確かめる項目と確かめていない項目へ移れる。
手元では、`node scripts/spec-report.mjs`が`target/spec-report.html`を作る。

### 実機で試していない仕様の一覧

`scripts/device-checks.mjs` は、[実機チェックリスト](release-checklist.md)の手順のうち、配布の前に試すかを決めるものを一覧にします。
手順は、「対応: 」の行がある節です。
「対応: 」の行の無い小見出しの節は、それを含む手順の一部として読みます。

```sh
git fetch --tags
node scripts/device-checks.mjs
```

次の手順を、理由と対応する番号を添えて一覧にします。一覧に出ても失敗にはしません。

| 理由 | 決め方 |
| --- | --- |
| 一度も試していない | [device-checks.csv](device-checks.csv) に、その手順の行が無い（見出しの文を変えた手順を含む） |
| 試した後に手順が変わった | 最後に試した版のタグの時点の手順の文と、作業ツリーの手順の文が違う |
| 試した後に、文が変わったか、対応に加わった番号がある | 最後に試した版のタグの時点の仕様と、作業ツリーの仕様を比べる（下の条件） |
| 最後の結果が不合格 | 版の番号がいちばん新しい行の結果で決める |
| 最後に試した版が 2 つ以上前 | `package.json` の版から数える。ほかの理由があるときは出さない |

番号は、今の手順の「対応: 」の行にあるもののうち、次のどちらかに当てはまるものを出します。
比べるのは番号の項目の文だけで、紹介の段落と「説明」の節の文は比べません。

- 今の項目の文が、試した版の時点の、同じ手順の「対応: 」の行にある番号の文に無い。
- 試した版の時点でも同じ手順の「対応: 」の行にあった番号で、前の項目の文が、今の仕様のどの項目にも無い。

番号を分けたりまとめたりしたときは、元の番号がその手順の「対応: 」の行にあり、文が同じなら、変わっていないことにします。
試した版の時点の文書に手順が無いときは、番号を出さず、手順が変わったことだけを出します。

手順の文は、空白、改行、番号の表記、「対応: 」の行、見出しの番号と時間だけの違いを、変わったことにしません。
番号の項目の文は、空白、改行、番号の表記、文の順番だけの違いを、変わったことにしません。
「対応: 」の行の番号は、順番と表記が違っても同じです。

記録の書き方に誤りがあれば、失敗します。
書き方は、実機チェックリストの「[結果の記録](release-checklist.md#結果の記録)」にあります。

CI では `.github/workflows/spec-diff.yml` が、すべての PR で記録の書き方を確かめ、版の番号が変わった PR で一覧を Summary に出します。

### 検査の設定

`check-spec-coverage.mjs`・`spec-diff.mjs`・`spec-report.mjs`・`device-checks.mjs` は、同じ設定ファイルを読みます。
設定ファイルは `--config <ファイル>` で渡し、省くと `scripts/lib/spec-config.mjs`（このリポジトリの設定）を使います。
設定ファイルは拡張子を `.mjs` にし（`package.json` の `type` によらず ES モジュールになります）、`SPEC_CONFIG` という名前のオブジェクトを export します。
中のパスはリポジトリのルートから書き、区切りは「/」にします。
先頭と末尾の「/」、「\」、空の要素、「.」と「..」の要素は書けません。
項目の名前の間違い、足りない項目、形の違う値は、検査の前に失敗にします。
`areas`・`testGroups`・`testRoots`・`liveApi`・`deviceCheck` の中の構造は、[`scripts/lib/spec-config.mjs`](../scripts/lib/spec-config.mjs) を例にします。

| 項目 | 決めること | 省いたとき |
| --- | --- | --- |
| `specDir`・`pendingFile`・`retiredFile`・`longItemsFile`・`untestedFile` | 仕様一覧のフォルダと、4 つの一覧のファイル | 省けない |
| `testRoots` | テストの置き場所と、その層、読み取り方 | 省けない |
| `areas`・`testGroups` | テストの層の名前と、確かめ方の種類ごとに求める層 | 省けない |
| `productDirs` | 製品のコードの置き場所 | 省けない |
| `testOnlyPaths` | 製品のコードの置き場所の中の、テストだけのファイル | なし |
| `checklistKind`・`checklistFile` | 実機で確かめる種類の名前と、手順の文書 | 実機で確かめる種類を使わない |
| `deviceCheck` | 実機で試した記録のファイルと、手順の見出し・「対応」の行・版のタグ・今の版の番号の形 | 番号が手順の文書のどこかにあればよいとし、`device-checks.mjs` は使わない |
| `unverifiedKind` | 何も求めない種類の名前 | 何も求めない種類を使わない |
| `liveApi` | 専用のワークフローで実行するテスト | 調べない |
| `skipDirs` | 読まないフォルダの名前（`node_modules` などの決まったものに足す） | 決まったものだけ |
| `sampleTestFiles` | 中の ID が見本のため、読まないテストのファイル | なし |
| `uncheckedBaseBranches`・`uncheckedAuthors`・`uncheckedHeadBranches` | PR の本文の節を確かめない PR の、取り込み先のブランチ、作成者、作業ブランチの名前の形 | なし |
| `reportNote` | 対応の一覧に出す、種類と層の説明 | 出さない |

`testGroups` の要素に `everyRun: false` を書くと、CI が毎回は動かさないテストの区分になります。
`check-spec-coverage.mjs` と `spec-report.mjs` の件数の要約は、自動テストの種類がこの区分のものだけの項目を、分けて数えて出します。
`everyRun` は `kinds` のある区分にだけ書けます。省くと、要約の行は増えません。

`testRoots` の読み取り方は、次の 5 つから選びます。

| 読み取り方 | テストとして読むもの | 仕様の ID を書く場所 |
| --- | --- | --- |
| `"rust"` | `#[test]`・`#[tokio::test]` の付いた関数 | 直前のコメント |
| `"script"` | vitest・node:test・Playwright の `it(…)`・`test(…)` | テストの名前 |
| `"kotlin"` | JUnit 4 の `@Test` の付いた関数（`@Ignore` の付いたものを除く） | 直前のコメント |
| `"bash"` | `test_名前() {` か `function test_名前 {` の形の関数 | 直前のコメント |
| 関数 | そのリポジトリだけの形のテスト | 関数が返す値（形は `scripts/lib/test-readers.mjs` の `readerOf`） |

`readers` の要素は `[パスの正規表現, 読み取り方, 層]` の形です。
層は省けます。省くと、その置き場所の `area` の層になります。
同じフォルダに種類の違うテストがあるときは、要素ごとに層を書きます。

```js
{
  dir: "tests",
  area: "other",
  readers: [
    [/\.answer\.test\.ts$/, "script", "answer"],
    [/\.test\.ts$/, "script"],
  ],
}
```

1 つのファイルに 2 つ以上の要素が合うときは、先に書いた要素だけを使います。
そのファイルのテストは 1 回だけ数え、層も先に書いた要素の層になります。
例のように、対象の狭い形の要素を先に書きます。
`testRoots` の置き場所が重なるときは、先に書いた置き場所の `readers` だけを使います。
要素に書いた層が `areas` に無いときは、置き場所と要素の順番を示して、検査の前に失敗にします。
例の `answer` の層は、`areas` に足して使います。

### ほかのリポジトリでの利用

検査のスクリプトの正本は、このリポジトリに置きます。
ほかのリポジトリでは、コミットを決めて写したファイルを使います。
写しは直さず、このリポジトリで直してから写し直します。

Node.js は、ES モジュールを `require` で読み込める版が要ります（設定ファイルを同期で読み込むため）。
フラグなしで読み込めるのは、20 系の 20.19.0 以上と、22.12.0 以上です（[Node.js の文書](https://nodejs.org/api/modules.html#loading-ecmascript-modules-using-require)）。

写し先に要るものは次の 3 つです。

- [`scripts/spec-files.txt`](../scripts/spec-files.txt) に載っているファイル（Node.js の標準の部品だけを使うため、依存関係のインストールは要らない）
- そのリポジトリの設定ファイル（「検査の設定」の節）
- 仕様一覧のフォルダ（項目の行の形は、このリポジトリと同じ）

写すときは、写し先のリポジトリのルートで、次のコマンドを実行します。
`source` はこのリポジトリの clone の場所、`version` は写すコミット、`ci/spec` は写し先のフォルダです。

```bash
source=../kiroscribe version=<コミットの SHA>
git -C "$source" show "$version:scripts/spec-files.txt" | grep -v '^#' | while read -r file; do
  mkdir -p "ci/spec/$(dirname "$file")"
  git -C "$source" show "$version:scripts/$file" > "ci/spec/$file"
done
node ci/spec/check-spec-coverage.mjs --config ci/spec.config.mjs
```

CI で `spec-diff.mjs` を動かすときは、PR の情報を環境変数で渡します。
書き方の例は `.github/workflows/spec-diff.yml` にあります。

`spec-diff.mjs` は `--base` との merge-base を使うため、CI の checkout は、そのコミットまでの git の履歴を取得します。
例のワークフローは、PR のマージコミットを `fetch-depth: 2` で取得し、`--base HEAD^1` を渡しています。
`device-checks.mjs` は版のタグの時点の文書を読むため、例のワークフローは `fetch-tags: true` でタグも取得しています。
`fetch-depth` を指定したまますべてのタグを取得できるのは、`actions/checkout` の [v6.0.2](https://github.com/actions/checkout/releases/tag/v6.0.2) 以降です（確認日 2026-12-25）。
`spec-report.mjs` はリンク先のリポジトリの URL を、GitHub Actions の外では git の `origin` から読みます。
手元で動かすリポジトリには、`origin` を設定します。

| 環境変数 | 値 |
| --- | --- |
| `PR_BODY` | PR の本文 |
| `PR_AUTHOR` | PR の作成者 |
| `PR_BASE` | 取り込み先のブランチ |
| `PR_HEAD` | 作業ブランチ（`uncheckedHeadBranches` を使うときだけ要る） |

作業ブランチの名前は、PR を出す人が決められます。
`uncheckedHeadBranches` に合う名前の PR は本文の節の確認を省くため、この設定は同じリポジトリのブランチからの PR にだけ使います。
fork からの PR を受けるリポジトリでは、fork の PR のときに `PR_HEAD` を空にします。

```yaml
PR_HEAD: ${{ github.event.pull_request.head.repo.full_name == github.repository && github.head_ref || '' }}
```

### 機能を足す・直すときの手順

1. **仕様の項目を書く。** `docs/spec/<領域>.md` に、「〜のとき、〜する」の形で 1 項目ずつ足します（ID は、その領域の最後の番号の次）。
   **ID** は「領域の接頭辞 + ハイフン + 3 桁の番号」です（例: `NOTE-001`）。接頭辞は、ファイルの名前（`note.md` なら NOTE）と同じにします。一度付けた ID は、文を直しても変えません。
   [予定の仕様](spec/planned/)（`docs/spec/planned/`）に項目があるときは、その項目を移します（ID は変えません）。振る舞いを変えるときは、項目の文を直します（ID は変えません）。なくすときは、ID を [`docs/spec/retired.txt`](spec/retired.txt)（欠番の一覧）に移し、番号は使い回しません。消した番号は、PR の本文の「変わった動き」の表にも書きます（`retired.txt` に移しても、表は要ります）。
2. **テストを書く。** 足した・直した項目の ID を付けたテストを書き、失敗することを確かめます。種類に「手動」があるときは、実機チェックリストに手順を足し、「対応: 」の行に番号を書きます。
3. **実装する。** テストと `node scripts/check-spec-coverage.mjs` が通るまで直します。変わった動きは、プルリクエストの本文の `## 変わった動き`（[書き方](#pr-の本文の変わった動き)）に書きます。利用者に見える変更は、本文の `## 利用者向けの変更` に書きます。
   `docs/guide.md` も更新します。

不具合を直すときは、再現するテストに、当てはまる項目の ID を付けます。当てはまる項目がなければ、仕様一覧の漏れなので、項目を足します。

### 予定の仕様

まだ実装していない機能の仕様の置き場所は、仕様一覧の「予定の仕様」にあります。
検査（`check-spec-coverage.mjs`）は、予定の仕様のフォルダ（`docs/spec/planned/`）を読みません。

- 実装する PR で、項目を `docs/spec/` の同じ名前のファイルに移し、テストと一緒に入れます。ID は変えません。
- 予定の仕様の接頭辞と ID は、`docs/spec/` のほかの項目に使いません。
- `docs/spec/` の項目の文は、まだ移していない予定の項目を参照しません。

予定の仕様を直す PR では、検査の対象外であることを補うため、次を確かめます。

- 各ファイルを `parseSpecFile`（`scripts/check-spec-coverage.mjs`）で読み、問題が出ないこと（接頭辞とファイル名がそろうことを含む）。
- ID が、`docs/spec/` の項目・[retired.txt](spec/retired.txt)・ほかの予定の仕様と重ならないこと。
- 文の中で参照している ID が、すべて仕様一覧か予定の仕様にあること。

### 未対応の一覧

まだテストのそろっていない項目は、[`docs/spec/pending.txt`](spec/pending.txt) に載っています。検査は、ここに載っている行だけ「テストがない」ことを見逃します。

- **この一覧は、減らすだけにします。** テストを書いたら、その行を消します（消し忘れると、検査が「一覧から消してください」と失敗します）。
- 検査を通すために行を足すことはしません。新しい項目には、テストを一緒に足します。
- `node scripts/check-spec-coverage.mjs --strict` は、一覧を見逃しに使わず、残っている行をすべて不足として数えます。リリースのワークフローは `--strict` で検査するので、一覧に行が残っているとリリースできません（いまは空です）。
- 〔実装待ち〕の印の付いた項目は、この一覧に載せます。項目のすぐ下の「実装待ち」の行に、いまの状態を書きます。実装とテストがそろったら、項目の〔実装待ち〕の印、項目の下の「実装待ち」の行、この一覧の行の 3 つを消します。

### テストの無い文の一覧と、文の多い項目の一覧

| 一覧 | 1 行の形 | 行を足せる場合 |
| --- | --- | --- |
| [untested.txt](spec/untested.txt) | `ID 種類`（種類は、テストの無い 単体・結合・E2E） | 今ある番号を分けて、分けた後の番号（文が減った元の番号を含む）にテストが無い場合（条件は「変更の前と後の比較」の節） |
| [long-items.txt](spec/long-items.txt) | `ID 文の数` | なし |

どちらの一覧も、減らすだけにします。
`untested.txt` に載っている番号と種類は、`--strict` でもテストを求めません。

## E2E テスト

実際のアプリを起動し、画面を操作して確かめるテストです（`e2e/specs/`）。アプリは E2E テスト用のビルド（cargo の feature `e2e`）を使います。このビルドでだけ、外部の API・音声・会議の検出・OS のダイアログなどを模擬のものに差し替えられます（差し替えの一覧は `crates/core/src/e2e/mod.rs` の先頭）。リリース用のビルドには含まれません。

```bash
cargo install tauri-driver --locked       # 初回だけ
npm run build:e2e                         # E2E テスト用のアプリを作る（target/debug/）
npm run test:e2e                          # すべて走らせる（数分）。1 つだけなら -- e2e/specs/03-recording.test.mjs
cargo test -p kiroscribe --features e2e   # コマンドの層の結合テスト（録音・AI・会議の検出・更新など）と、画面側の型との突き合わせ
```

ほかに、Linux では WebKitWebDriver（Ubuntu のパッケージは `webkitgtk-webdriver`。24.04 までは `webkit2gtk-driver`）と `xvfb`、Windows では WebView2 と同じバージョンの `msedgedriver.exe`（PATH に置くか、環境変数 `KIROSCRIBE_E2E_NATIVE_DRIVER` で場所を指定）が要ります。失敗したテストのスクリーンショットとログは `e2e/artifacts/` に残ります。`cargo build` や `cargo test` のあとは、`target/debug/` のアプリが E2E テスト用でなくなっていることがあるので、`npm run build:e2e` をやり直してください。

`npm run test:e2e` は、最初にアプリを 1 回起動して、WebDriver で操作できることを確かめます。できなければ、シナリオは動かさずに、原因を調べるための情報（道具のバージョン、プロセスの様子、ドライバーとアプリのログ）を標準エラーに出して終わります。データベースを直接書き換えるシナリオは、Node.js に組み込みの SQLite（`node:sqlite`）を使う。必要な Node.js の版は `package.json` の `engines` にあり、どの版でも `node:sqlite` をオプションなしで使える。

### テスト用のビルドだけの動き

次の動きは仕様の項目ではないため、確かめ方の種類を付けず、仕様とテストの対応の検査の対象にもしません。

- E2E テスト用のビルド（cargo の feature `e2e`）では、実際の会議の検出の代わりに、作業フォルダの `meeting.txt` に書いた会議アプリ（googleMeet・slackHuddle・zoom・teams・discord）の会議中として扱う（ファイルがない・空なら会議中ではない）。`config.json` の `realMeetingDetection` が `true` のときは、`meeting.txt` を使わず、実際の検出を使う。配布するビルドには、この差し替えは入らない（SEC-012）。
- E2E テスト用のビルド（cargo の feature `e2e`）では、Slack のログの場所を作業フォルダに差し替えられる（配布するビルドには入らない。SEC-012）。差し替え先のログは、作業フォルダの `slack-logs/webapp-console.log`。このログを読むのは実際の会議の検出なので、`config.json` の `realMeetingDetection` を `true` にする。`slack-logs/slack-running.txt` があるときは、その内容を `slack.exe` の起動時刻（UNIX ミリ秒。空なら 0）として使う。作業フォルダのログに `huddleState` が `STARTED` の行と参加の行を足すと録音が始まり、退出の行を足すと猶予のあとで止まる。参加と退出の行は MTG-050、猶予は MTG-008 にある。
- E2E テスト用のビルド（cargo の feature `e2e`）では、作業フォルダの `config.json` の `updateEndpoint`（latest.json の URL。`http://` でもよい）と `updatePubkey`（公開鍵）で、更新の取得元と公開鍵を差し替えられる。`updateEndpoint` を書かなければ、取得元はどこにもつながらないアドレスになる（本物の配布元には接続しない）。公開鍵を書かなければ、製品の公開鍵のまま。作業フォルダは、環境変数 `KIROSCRIBE_E2E_DIR` がなければ、起動の引数 `--kiroscribe-e2e-dir=<作業フォルダ>` で指定できる（インストーラが更新のあとにアプリを起動し直すとき、環境変数は引き継がれないことがあるため。引数は引き継がれる）。配布するビルドには、この差し替えは入らない（SEC-012）。追加の署名の公開鍵は、`updateMldsa65Pubkey`（base64 の 1 行）で差し替えられる。書かなければ製品の公開鍵のまま。
- E2E テスト用のビルドでは、デバッグ用のログを、作業フォルダの `config.json` の `logIntakeUrl` で指定した手元の模擬サーバー（`127.0.0.1`・`localhost`・`[::1]`）にだけ送る。作業フォルダや送り先の指定が使えなければ送らない（SEC-020 の送り先の例外。送らないときに表示する文は SET-019）。
- E2E テスト用のビルドは、作業フォルダの `config.json` の `registerAutostart` で求めたときだけ、TRY-009 の Windows の自動起動の登録と解除を行う（TRY-018 の「登録するのはリリース用のビルドだけ」の例外）。

### 本物のブラウザの拡張機能（Linux）

配布と同じ拡張機能を Firefox と Chromium に入れ、模擬の会議ページで、`hello`・`page-start`・`mics`・`tab-closed` がホストまで届くかを確かめます（`e2e/browser/`）。
CI では `e2e.yml` の「Linux・本物のブラウザ」が動かします。
本物の会議サービスには接続しません。

```bash
npm ci --prefix e2e/browser
npx --prefix e2e/browser playwright install chromium
npm run test:e2e:browser
```

`firefox` が実行ファイルならそれを使います。
起動スクリプトだけのときは、Mozilla の Firefox 160.0.1 を検証してから取得します。
geckodriver 0.37.1 も、テストが検証してから取得します。
Chromium は、Playwright に同梱のものを使います。
Firefox は、署名した xpi を常設で入れた場合と、ソースを一時で入れた場合を、別々に確かめます。
Chromium は、配布と同じ `browser-extension` フォルダを読みます。
Zen があるときは参考として動かし、失敗にはしません。
`web-ext lint` も、このコマンドの中で動きます。

### インストールと更新の通しのテスト（Windows）

利用者と同じインストーラ（NSIS）でアプリを入れ、アプリ内更新で新しい版（本物のインストーラ）に更新するまでを確かめるテストです（`e2e/installer/`。CI では `.github/workflows/installer-e2e.yml`、リリースの前にも走ります）。

```bash
npm run build:e2e:installer   # 古い版（0.0.1）と新しい版（99.0.0）のインストーラを作る（target/installer-e2e/。使い捨ての鍵で署名する）
npm run test:e2e:installer    # 入れる → 更新する → 起動し直す → データが残っている → アンインストール、を確かめる
```

どちらのインストーラも E2E テスト用のビルドで、バージョンと、アプリに埋め込む公開鍵（使い捨ての鍵のもの）だけが違います。更新は模擬サーバーから配ります。インストーラが起動し直したアプリは WebDriver の外で動くので、アプリが作業フォルダに残す起動の記録（`launches.log`）で確かめます。インストーラは環境変数を引き継がないことがあるため、作業フォルダは起動の引数 `--kiroscribe-e2e-dir=<作業フォルダ>` でも渡しています。

前の公開版の上に、今回の版の E2E テスト用インストーラを重ねて入れるテストも行います。
インストール先が変わらず、版が 99.0.0 に更新され、ノートと設定が残ることを確かめます。
データベースを作業フォルダに写してアプリを起動し、画面に版の番号、ノート、変更した設定 1 項目が表示されることと、設定の読み込みの結果が全項目で一致することも確かめます。
前の公開版からのアプリ内更新、今回の版の製品ビルドの起動、製品のデータの場所からの読み込みは、このテストの対象外です。

インストーラの起動の失敗は、ファイルの実行を拒否する ACL を付けたフォルダをアプリの `TEMP`・`TMP` にして起こします。手動と自動の更新のそれぞれで、メインウィンドウとタスクトレイの状態、デバッグ用のログを確かめます。

このテストは、PC の利用者の場所（`%LOCALAPPDATA%\Kiroscribe`）に本当にインストールし、最後にアンインストールします。Kiroscribe が入っている PC では、置き換えないよう、始める前に止まります（使い捨ての環境でだけ `-- --replace-installed` を付けます）。

### OS の画面と本物のデバイスを使うテスト（Windows）

WebDriver が届かないところは、次の方法で確かめます。どれも CI の Windows で走ります。
テストの実行中はマウスに触れないでください。

- **ダイアログとタスクトレイ**の部品は、Windows の UI オートメーションで読み取ります。
  トレイのアイコンと右クリックメニューは本物のマウスで操作します。
  ダイアログのボタンも、直接押せない場合は本物のマウスでクリックします。
  `e2e/lib/uia.mjs` から Windows PowerShell 5.1 を呼び出します。
- **ポップアップ**は本物のマウスでドラッグします。
  `e2e/lib/windows-input.mjs` から `WindowsInput.cs` を呼び出します。
  ドラッグ前後の位置は Windows API で取得します。
- **本物の音声デバイス**: `e2e.yml` の「本物の音声デバイス」のジョブは、仮想のオーディオケーブル（VB-CABLE）を入れ、Windows のプライバシー設定でマイクを許可してから、`KIROSCRIBE_E2E_REAL_AUDIO=1` で `e2e/specs/14-real-audio.test.mjs`・`15-real-meeting.test.mjs` を走らせます。模擬の音声を切って（`config.json` の `audio` を `null`）、既定の出力に鳴らした音が、マイク（自分）と PC の音声（相手）として WASAPI から届くことを確かめます。デバイスを無効にして、抜いたときの知らせも確かめます。
- **会議の検出**: `config.json` の `realMeetingDetection` で模擬をやめ、マイクを開いたまま待つだけのプログラム（`cargo build -p kiroscribe-core --example hold_mic`）を `Zoom.exe` などの名前に写して動かしたり、同梱のホストへ Google Meet のマイク数を渡したりして、録音の開始と停止を確かめます。マイクが無い Windows では、ホスト経由の確認だけ模擬の音声で行います。
- **会議の検出の記録**: 設定の「デバッグ用のログを保存…」で書き出した zip の `meeting-detection.json` に `description` と `expected` を書き足して `crates/core/tests/fixtures/meetings/` に置くと、回帰テストになります（同じフォルダの README.md）。

### インターネットの先の本物を使うテスト

- **ヘルプの取得元**: `KIROSCRIBE_LIVE_TESTS=1 cargo test -p kiroscribe-core --test live_github` で、本物の GitHub から使い方とリリースノートを読めることを確かめます（CI の `ci.yml` で毎回）。リリース一覧は認証なしで GitHub の API に問い合わせるため、共有のランナーで利用回数の上限（IP アドレスごとに 1 時間 60 回）に達して断られたときは、確かめずに警告を出して終えます。

#### 本物の API のテスト

手元で実行するには、次のコマンドを使います。

```sh
cargo test -p kiroscribe-core --test live_api --locked -- --include-ignored --nocapture
```

資格情報を設定したサービスに、アプリと同じ送り方で短い問い合わせを送ります。
通常の `cargo test` では、本物の API を呼ぶテストは `ignored`（実行対象外）と表示されます。
OpenAI では文字起こしを、Anthropic では議事録・AI チャット・会議の相棒を確かめます。
議事録は初期モデルを使います。
AI チャットと会議の相棒は、アプリに入っている一覧のモデルと、接続先の一覧の系統ごとの最新のモデルを使います。
文字起こしは、アプリに入っている一覧のモデルと、接続先の一覧から選べるモデルすべてを使います。
接続先の一覧を取得できない資格情報では、テストが失敗し、その旨を出力します。

相棒のテストは、架空の会議の発言が資料を求めるものかを判定します。
続けて候補から資料を選び、両方の応答をアプリが扱う形で読み取れることを確かめます。

CI の `live-api` は、手動または週に 1 回実行します。
週次の実行には既定のブランチ `main` を使います。
開発中の変更を確かめるときは、`next` に取り込んだあと、Actions でブランチに `next` を選んで手動実行します。

CI の資格情報には、後述する「鍵なしでの設定」の ID を使えます。
API キーを使う場合は、テスト用のキーに利用額の上限を付けます。
`KIROSCRIBE_LIVE_OPENAI_KEY`・`KIROSCRIBE_LIVE_ANTHROPIC_KEY` は、CI では Secret、手元では環境変数に設定します。

資格情報が無いサービスへの問い合わせは省略します。
CI の実行結果の Summary と、テストの出力にその旨が出ます。
実際の API への問い合わせには料金がかかります。

##### 鍵なしでの設定（ID の連携）

GitHub Actions は、ジョブごとに「どのリポジトリの、どのワークフローの、どのブランチの実行か」を書いた ID のトークン（OIDC）を発行します。Anthropic と OpenAI は、このトークンを信頼する設定を作っておくと、短い期限（数分〜1 時間）のアクセストークンと交換してくれます（Workload Identity Federation）。保管する鍵がないので、漏れる鍵もありません。交換は `crates/core/tests/live_api.rs` がします。

**Anthropic**（Claude Console の [Workload identity](https://platform.claude.com/keys/workload-identity) の「Connect workload」→「GitHub Actions」。組織の管理者の権限が要ります）

1. 発行元（federation issuer）: `https://token.actions.githubusercontent.com`（JWKS は discovery）。
2. サービス アカウントを作り、テスト専用のワークスペース（使える金額の上限を付けたもの）のメンバーにします。
3. ルール（federation rule）は、このワークフローだけに絞ります。
   - `subject_prefix`: `repo:s-tabana@<所有者の数値 ID>/kiroscribe@<リポジトリの数値 ID>:ref:refs/heads/*`（フォークからのプルリクエストの実行は `…:pull_request` になるので一致しません）
     このリポジトリの ID のトークンの `sub` は、所有者とリポジトリの数値 ID を含む形（GitHub の immutable subject）です。
     `sub` の `:ref:` より前の部分は、`gh api repos/s-tabana/kiroscribe/actions/oidc/customization/sub` の `sub_claim_prefix` で確認できます。
   - Console の「Connect workload」で、上の値は「詳細な一致オプション」に入力します。サブジェクトパターン・クレーム条件・CEL 条件は AND で組み合わされます。
   - `audience`: `https://api.anthropic.com`
   - `claims`: `repository_owner` が `s-tabana`
   - `condition`: `claims.workflow_ref.startsWith("s-tabana/kiroscribe/.github/workflows/live-api.yml@") && claims.ref in ["refs/heads/main", "refs/heads/next"]`
   - `oauth_scope`: `workspace:inference`（Messages だけ）、`token_lifetime_seconds`: `600`、ワークスペース: 2. のもの
4. リポジトリの Secret に、ルールの ID（`fdrl_…`）を `KIROSCRIBE_LIVE_ANTHROPIC_FEDERATION_RULE_ID`、組織の ID（Console の Organization の画面）を `KIROSCRIBE_LIVE_ANTHROPIC_ORGANIZATION_ID` として登録します。ルールを複数のワークスペースに効かせたときだけ、`KIROSCRIBE_LIVE_ANTHROPIC_WORKSPACE_ID` も登録します。

**OpenAI**（OpenAI の管理画面の Organization settings →「Security」→「Workload Identity Provider」）

1. ID プロバイダ（Workload Identity Provider）: 発行元 `https://token.actions.githubusercontent.com`、audience `https://api.openai.com/v1`（ほかの値にしたときは、Secret `KIROSCRIBE_LIVE_OPENAI_AUDIENCE` にも同じ値を登録します）。
2. テスト専用のプロジェクト（使える金額の上限を付けたもの）のサービス アカウントに、上の Anthropic の 3. と同じ条件（リポジトリ `s-tabana/kiroscribe`、`workflow_ref` がこのワークフロー、ブランチが `main` か `next`）で対応付けます（mapping）。
   - 対応付けの条件は、属性ごとの完全一致です（末尾の `*` による前方一致だけ使えます）。このため、ブランチごとに対応付けを 1 つずつ作り、同じサービス アカウントを選びます。
   - 各対応付けの属性は、`sub`（`repo:s-tabana@<所有者の数値 ID>/kiroscribe@<リポジトリの数値 ID>:ref:refs/heads/<ブランチ>`）・`repository`（`s-tabana/kiroscribe`）・`repository_owner`（`s-tabana`）・`workflow_ref`（`s-tabana/kiroscribe/.github/workflows/live-api.yml@refs/heads/<ブランチ>`）・`ref`（`refs/heads/<ブランチ>`）です。
   - サービス アカウントは、対応付けの画面の「Create a new service account in this project」で作れます。API キーは作られません。
3. リポジトリの Secret に、ID プロバイダの ID を `KIROSCRIBE_LIVE_OPENAI_IDENTITY_PROVIDER_ID`、サービス アカウントの ID を `KIROSCRIBE_LIVE_OPENAI_SERVICE_ACCOUNT_ID` として登録します。
   サービス アカウントの ID は、プロジェクトの「Members」→「Service accounts」の詳細に出る「User ID」（`user-…`）です。

ID は、公開リポジトリの実行記録で伏せ字になるよう Secret に登録します。
登録後は対象のブランチで `live-api` を手動実行します。
Summary に「ID の連携（鍵なし）で確かめる」と出て、テストが通ることを確かめます。
Anthropic が交換を拒んだ理由は、Console の Workload identity の「History」で確認できます。

### 画面と本体の取り決め

コマンドの引数・戻り値やイベントの内容を変えたときは、見本（`src/test/ipc-contract.generated.ts`）を `KIROSCRIBE_UPDATE_IPC_CONTRACT=1 cargo test -p kiroscribe --features e2e ipc_contract` で書き直し、`npm run typecheck` が通るよう画面側の型を合わせます。
