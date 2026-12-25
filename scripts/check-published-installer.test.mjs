import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { checkPublishedInstaller, main } from "./check-published-installer.mjs";

const REPO = "s-tabana/kiroscribe";
const TAG = "v1.2.0";
const NAME = "Kiroscribe_1.2.0_x64-setup.exe";
const INSTALLER = Buffer.from("この版のインストーラ");

let dir;
let installer;
before(() => {
  dir = mkdtempSync(join(tmpdir(), "check-published-"));
  installer = join(dir, NAME);
  writeFileSync(installer, INSTALLER);
});
after(() => rmSync(dir, { recursive: true, force: true }));

const release = (fields = {}) => ({
  tag_name: TAG,
  draft: false,
  prerelease: false,
  assets: [{ name: NAME }],
  ...fields,
});

// gh の代わり。一覧の応答と、ダウンロードで返すインストーラを指定する。呼ばれた引数は calls に残す
function fakeGh({ pages = [[]], list, asset = INSTALLER, download } = {}) {
  const calls = [];
  const gh = (args) => {
    calls.push(args);
    if (args[0] === "api") return list ? list() : JSON.stringify(pages);
    assert.deepEqual(args.slice(0, 3), ["release", "download", TAG]);
    if (download) return download();
    writeFileSync(join(args[args.indexOf("--dir") + 1], args[args.indexOf("--pattern") + 1]), asset);
    return "";
  };
  return { gh, calls };
}

const check = (gh) => checkPublishedInstaller({ repo: REPO, tag: TAG, installer }, { gh });

for (const [state, releases] of [
  ["無いとき", [release({ tag_name: "v1.1.0" })]],
  ["下書きのとき", [release({ draft: true, assets: [] })]],
  ["プレリリースのとき", [release({ prerelease: true, assets: [] })]],
]) {
  test(`[REL-014] 同じ版のリリースが${state}は、公開を続ける`, () => {
    const { gh, calls } = fakeGh({ pages: [releases] });
    assert.equal(check(gh), false);
    assert.deepEqual(calls, [["api", `repos/${REPO}/releases`, "--paginate", "--slurp"]]);
  });
}

test("[REL-014] 公開済みの通常のリリースのインストーラが同じなら、署名と添付の変更をしない", () => {
  // 2 ページ目にあるリリースも調べる
  const { gh, calls } = fakeGh({ pages: [[release({ tag_name: "v1.1.0" })], [release()]] });
  assert.equal(check(gh), true);
  assert.equal(calls.length, 2);
  assert.equal(calls[1].includes("--clobber"), false);
  // 取得したファイルは残さない
  assert.equal(existsSync(calls[1][calls[1].indexOf("--dir") + 1]), false);
});

test("[REL-014] 公開済みの通常のリリースのインストーラが違えば、失敗にする", () => {
  const { gh } = fakeGh({ pages: [[release()]], asset: Buffer.from("別のインストーラ") });
  assert.throws(() => check(gh), /公開済みの v1\.2\.0 のインストーラが、今回のビルドと違います/);
});

test("[REL-014] 公開済みの通常のリリースにインストーラが無ければ、失敗にする", () => {
  const { gh, calls } = fakeGh({ pages: [[release({ assets: [{ name: "latest.json" }] })]] });
  assert.throws(() => check(gh), /公開済みの v1\.2\.0 に Kiroscribe_1\.2\.0_x64-setup\.exe がありません/);
  assert.equal(calls.length, 1);
});

test("[REL-014] リリースの状態を取得できなければ、無いと扱わずに失敗にする", () => {
  const broken = () => {
    throw new Error("HTTP 502");
  };
  assert.throws(() => check(fakeGh({ list: broken }).gh), /リリースの状態を取得できません: HTTP 502/);
  assert.throws(
    () => check(fakeGh({ pages: [[release()]], download: broken }).gh),
    /リリースの状態を取得できません: HTTP 502/,
  );
});

test("[REL-014] 想定しない応答は、無いと扱わずに失敗にする", () => {
  for (const body of ["", "Not Found", "{}", '[{"message":"Not Found"}]', "[[null]]", '[[{"tag_name":"v1.2.0"}]]']) {
    assert.throws(() => check(fakeGh({ list: () => body }).gh), /リリースの一覧が、想定した形ではありません/, body);
  }
});

test("[REL-014] 結果をステップの出力に書く", () => {
  const output = join(dir, "output");
  writeFileSync(output, "");
  const argv = ["--repo", REPO, "--tag", TAG, "--installer", installer];
  const env = { GITHUB_OUTPUT: output };
  main(argv, { gh: fakeGh().gh, env, log: () => {} });
  main(argv, { gh: fakeGh({ pages: [[release()]] }).gh, env, log: () => {} });
  assert.equal(readFileSync(output, "utf8"), "published=false\npublished=true\n");
});
