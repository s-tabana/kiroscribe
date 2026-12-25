# リリースの手順

Kiroscribe のリリースを出す人のための説明です。ビルドとテストの方法、配布用のプルリクエストのブランチ名（「Rust の変異テスト」）、リリースの前に空にする「未対応の一覧」、拡張機能の署名（「Zen の署名」）は [development.md](development.md) にあります。

## リリースの出し方

リリースは `.github/workflows/release.yml` が作ります。署名なしのインストーラをビルドし、別のジョブで 2 種類の署名を付けて、GitHub の Release に添付します。利用者のアプリは、その Release を見て更新に気づきます。

1. **バージョンを上げる。** `package.json` の `version` と、`Cargo.toml` の `[workspace.package]` の `version` を同じ値にします。`src-tauri/tauri.conf.json` は `package.json` を参照しているので、書き換えません。lock ファイルも合わせます。拡張機能の中身を変えたときだけ、`browser-extension/manifest.json` の `version` を上げます。

   ```bash
   npm install --package-lock-only   # package-lock.json
   cargo update --workspace          # Cargo.lock
   node scripts/check-version.mjs    # そろっていればバージョンが表示される
   ```

   版を上げて `package-lock.json` を合わせるときは、`npm install --package-lock-only` を使います。
   依存関係を入れるときは、手元でも CI とリリースのワークフローでも `npm ci` を使います。
   `npm ci` は `package-lock.json` のとおりに入れ、`package.json` と合わなければ失敗します。lock ファイルは書き換えません。

   拡張機能の中身も変えたときは、同じ変更で署名し直します。
   鍵の用意と順は、[development.md の「Zen の署名」](development.md#zen-の署名)です。
   署名は CI では行いません。

   ```bash
   node scripts/sign-browser-extension.mjs
   node scripts/check-browser-extension.mjs
   ```

   できた xpi を、拡張機能の版（`browser-extension/manifest.json` の `version`）を上げたコミットに含めます。
   含めないと、ソースと署名した xpi の検査が失敗します。

   前の版の配布のあとに実機で確認した結果は、版を変更する PR で [device-checks.csv](device-checks.csv) に書きます。
   書き方は、実機チェックリストの「[結果の記録](release-checklist.md#結果の記録)」にあります。

2. **配布用のプルリクエストにリリースノートを書く。**
   前の版の配布後にマージしたプルリクエストの `## 利用者向けの変更` を集めます。
   配布するコミットを main に入れる最後の PR に、利用者向けの全文を書きます。
   版を変更した後に別の PR を入れる場合は、その PR に全文を書きます。
   配布に使うのは、配布するコミットを main にマージした PR の本文だけです。
   版を変更する PR の本文にも、手順 3 の検査を通すために節が要ります。
   版を変えない PR の本文は、手順 3 の検査の対象外なので、`release-notes.mjs --preview` で確かめてからマージします。
   見出しは `## リリースノート` とし、本文に 1 か所だけ置きます。
   下線形式で「リリースノート」と書くと検査に失敗します。

   文書直下の次の第 1・第 2 レベルの見出しで公開範囲が終わります。
   下線形式の見出しも区切りになります。
   リスト、引用、コードの中の見出しは区切りになりません。
   後続の見出しがない場合は末尾まで公開されます。
   公開しない課題番号や署名の前には、空行を挟んで行頭に `## 確認結果` などを置きます。

   リストや引用、脚注の定義の直後では、HTML タグの前後に空行を入れてください。
   タグの後に字下げして項目を続ける場合も同様です。
   節内の表は前に空行を入れ、見出し行と区切り行の列数を合わせてください。

   「## リリースノート」の節内には HTML コメントを書かないでください。
   閉じ忘れの場合も、コメントを消すか、節の外に書いてください。
   コードや HTML 属性値の中のコメント記号はそのまま公開されます。

   節の前の HTML コメントや、節の前と節内のコードブロックは閉じてください。
   閉じずに文書末尾まで続くと検査に失敗します。
   リストや引用の終了時に閉じるコードブロックは検査に通ります。
   節の後で始めたコードブロックやコメントの閉じ忘れは検査しません。

   公開する文は、版を変更する PR の「リリースノートの確認」の Summary で確認します。
   PR 番号を指定し、次のコマンドで同じ文を確認できます。

   ```sh
   gh pr view 123 --json body --jq .body | node scripts/release-notes.mjs --preview
   ```

3. **main に入れる。**
   main 向けに版を変更する PR では、節の欠落、重複、空欄で検査が失敗します。
   検査の成功と公開する文を確認してマージします。

   マージの前に、「仕様とテストの差分の確認」の Summary で、「実機で試していない仕様」の一覧を見ます。
   一覧に手順があっても、検査は失敗しません。
   試してから配布するか、残して配布するかを、ここで決めます。
   手元では、`git fetch --tags` のあとに `node scripts/device-checks.mjs` で同じ一覧を出せます。

   配布には main のマージコミットを指定します。
   配布の開始時に確認した本文が、GitHub のリリースと `latest.json` に使われます。
   アプリの「リリースノート」には GitHub のリリース本文が表示されます。

4. **公開の前に実機で確認する（該当するリリースだけ）。**
   [実機チェックリスト](release-checklist.md)に沿って確認します。
   「作り替え後の初回確認」は、作り替えのあと最初のリリースで行います。
   作り替えは、会議の自動検出を、画面の文字を読まずに、アプリとブラウザが出す信号で判定する方式に変えたことを指します（[会議の検出の設計](meeting-detection.md)）。
   初回確認には、CI（main ブランチ）が保存したインストーラを使います。
   NG があれば、リリースを始める前に修正します。

5. **リリースを始める。**
   タグの push か手動実行を選びます。

   タグを使う場合は、配布用 PR のマージコミットを指定します。
   次の例では、PR 番号と版を配布対象に合わせて変更します。

   ```sh
   git fetch origin &&
   commit=$(gh pr view 123 --json mergeCommit --jq .mergeCommit.oid) &&
   git merge-base --is-ancestor "$commit" origin/main &&
   git tag v0.3.0 "$commit" &&
   git push origin refs/tags/v0.3.0
   ```

   手動の場合は、GitHub の **Actions → release → Run workflow** で main を選びます。
   main の先頭が配布対象であることを確認し、版（例 `0.3.0`）を入力します。

   本文の検査で止まったら、エラーに表示された PR 番号を確認します。
   その PR に `## リリースノート` の節を追加し、全文を記入します。
   重複や空欄も修正し、手元で内容を確認してから配布を再実行します。

   タグの位置を誤った場合は、公開済みの版を変更せず、新しい版を使います。
   未公開で配布が停止した場合に限り、誤ったタグを付け直せます。
   `git rev-parse refs/tags/v0.3.0` で復元用の値を控えます。
   `git ls-remote origin refs/tags/v0.3.0` の値と一致することを確認します。
   共有先は `git push origin --delete refs/tags/v0.3.0` で対象のタグだけを削除します。
   手元は `git tag -d v0.3.0` で削除し、正しいコミットに付け直して push します。
   元に戻すときは、手元で `git tag v0.3.0 <控えた値>` を実行します。
   タグの push で配布が始まるので、復元した誤ったタグは push しません。

   バージョンの食い違い、リリースノートの取得失敗や記入漏れ、署名鍵の未設定、仕様とテストの対応の不足、テストの失敗（インストールと更新の通しのテストを含む）があると、Release を作らずに失敗します。公開したあとで不具合が見つかったときは、同じバージョンを差し替えずに、次のバージョンを出します。`0.3.0-beta.1` のようにハイフンの付くバージョンはプレリリースになり、利用者のアプリには配られません。

   ハイフンの付く版は、拡張機能の版にはできません。
   addons.mozilla.org が受け付ける版は、ドット区切りの整数が 1 個から 4 個までのものだけです。
   各整数は、0 か、先頭が 0 でない 9 桁までです（MDN の version。確認日 2026-11-29）。
   https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/version
   `browser-extension/manifest.json` に `0.3.0-beta.1` と書くと、署名を受けられません。
   プレリリースのとき、拡張機能の版をどうするかは、ここでは決めません。

6. **配布のあと、実機で確かめる。** 配布したインストーラで、[実機チェックリスト](release-checklist.md)の「A. 配布のあとの確認」を行います。
   録音の停止処理や Windows の終了処理を変更した場合は、「Windows のセッション終了時の録音保存」も行います。
   「Discord の通話の途中のミュート」を行うかは、同じチェックリストのその節に従います。
   確認した結果は、次の版を上げる PR で記録します（手順 1）。
   NG があったときは、次の版で直し、自動更新で配ります。配った版の配布は続けます。インストール・アプリ内の更新・アンインストールは、CI のインストールと更新のテスト（installer-e2e）が確かめます。公開の直後の確認は、リリースのワークフローが行います。この 2 つは、チェックリストにはありません。

7. **配布のあと、main を next へ戻す。** `git fetch origin` のあと、next から作業ブランチを作り、`origin/main` をマージしてプルリクエストを出します（例: `git switch --no-track -c main-into-next-<版> origin/next` のあと `git merge --no-ff origin/main`、`git push -u origin main-into-next-<版>`、`gh pr create --base next`）。手元の main は、この手順では更新しないため使いません。next へのプルリクエストは、マージコミットで入れます。GitHub では「Create a merge commit」を選びます。squash と rebase は使いません。main のコミットを next の祖先として残すためです。祖先でないと、次に next を main へ取り込むとき、`Cargo.toml` と `package.json` が衝突します。

細かい動作は、ワークフローのファイルの中のコメントに書いてあります。

## 更新用の署名鍵

アプリ内の更新のファイルは、Tauri の updater の鍵（minisign）と ML-DSA-65 の鍵の 2 つで署名します。インストール済みのアプリは、自分に埋め込まれた公開鍵で両方を確かめられた更新だけを受け付けます。Windows のコード署名とは別のものです。

| もの | 置き場所 |
| --- | --- |
| minisign の公開鍵 | `src-tauri/tauri.conf.json` の `plugins.updater.pubkey` |
| minisign の秘密鍵 | GitHub の Secret `TAURI_SIGNING_PRIVATE_KEY` |
| minisign の秘密鍵のパスワード（付けた場合だけ） | GitHub の Secret `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` |
| ML-DSA-65 の公開鍵 | `crates/update-trust/keys/mldsa65.pub` |
| ML-DSA-65 の秘密鍵 | Environment `update-signing` の Secret `UPDATE_MLDSA65_PRIVATE_KEY` |

**秘密鍵は、Secret とは別の安全な場所にも保管してください。** GitHub の Secret は、登録したあとで中身を読み出せません。秘密鍵をなくすと、既存の利用者にアプリ内の更新を届けられなくなります。秘密鍵はリポジトリにコミットしないでください。

## リリースを承認制にする

release.yml の署名と公開のジョブ（`release`）は、Environment「`update-signing`」で動きます。**Settings → Environments → update-signing** の **Required reviewers** に自分を入れると、Actions の画面で承認するまで署名と公開が始まりません。テストとビルドは、承認の前に実行されます。
