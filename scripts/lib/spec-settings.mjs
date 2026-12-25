// 仕様の検査の設定ファイルを読む。省いた項目を既定の値で埋め、誤りを確かめる。

import { createRequire } from "node:module";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { UsageError } from "./cli.mjs";
import { readerOf } from "./test-readers.mjs";

/** --config を省いたときの設定ファイル */
const DEFAULT_FILE = fileURLToPath(new URL("./spec-config.mjs", import.meta.url));

/** どのリポジトリでも読まないフォルダの名前。設定の skipDirs で足せる */
const SKIP_DIRS = ["node_modules", "target", "dist", "gen", "coverage", ".git"];

const isText = (value) => typeof value === "string" && value !== "";
const isObject = (value) => typeof value === "object" && value !== null && !Array.isArray(value);
const isList = (check) => (value) => Array.isArray(value) && value.every(check);
const isPattern = (value) => value instanceof RegExp;
/** 1 つめのかっこ（キャプチャ）の中を読む正規表現。g と y のフラグは、読むたびに始める位置が変わるため使えない */
const isCapture = (value) => isPattern(value) && !/[gy]/.test(value.flags) && new RegExp(`${value.source}|`, value.flags).exec("").length > 1;
/** リポジトリのルートからのパスの形。先頭と末尾の「/」、「\\」、空の要素、「.」と「..」の要素は書けない */
const isRepoPath = (value) =>
  isText(value) && !value.includes("\\") && value.split("/").every((part) => !["", ".", ".."].includes(part));
const PATH_FORM = "リポジトリのルートからのパス（区切りは「/」。先頭と末尾の「/」、「\\」、空の要素、「.」と「..」の要素は無し）";

/** 設定のうち、testRoots の dir のほかの、パスを書く項目を [項目の名前, 値] で並べる */
function pathsOf(config) {
  const files = ["specDir", "pendingFile", "retiredFile", "longItemsFile", "untestedFile", "checklistFile"];
  return [
    ...files.map((name) => [name, config[name]]),
    ...["productDirs", "sampleTestFiles"].flatMap((name) => (config[name] ?? []).map((path) => [name, path])),
    ...["testFile", "workflow"].map((key) => [`liveApi の ${key}`, config.liveApi?.[key]]),
    ...["recordFile", "versionFile"].map((key) => [`deviceCheck の ${key}`, config.deviceCheck?.[key]]),
  ].filter(([, value]) => value !== undefined);
}

/** 項目の名前 → [値の確かめ方, 形の説明, 省いたときの値]。省いたときの値が無い項目は、省けない */
const FIELDS = {
  specDir: [isText, "パスの文字列"],
  pendingFile: [isText, "パスの文字列"],
  retiredFile: [isText, "パスの文字列"],
  longItemsFile: [isText, "パスの文字列"],
  untestedFile: [isText, "パスの文字列"],
  checklistFile: [isText, "パスの文字列", null],
  areas: [(value) => isObject(value) && Object.values(value).every(isText), "{ 層: 名前 }"],
  testGroups: [isObject, "{ 区分: { kinds か within, areas, label } }"],
  checklistKind: [isText, "種類の名前", null],
  unverifiedKind: [isText, "種類の名前", null],
  reportNote: [isText, "文字列", ""],
  liveApi: [
    (value) => isObject(value) && ["testFile", "workflow", "ignoreAttribute", "testTarget"].every((key) => isText(value[key])),
    "{ testFile, workflow, ignoreAttribute, testTarget }",
    null,
  ],
  deviceCheck: [
    (value) =>
      isObject(value) &&
      ["recordFile", "versionFile"].every((key) => isText(value[key])) &&
      ["heading", "specs", "versionTag", "version"].every((key) => isCapture(value[key])),
    "{ recordFile, heading, specs, versionTag, versionFile, version }。heading・specs・versionTag・version は、かっこ（キャプチャ）のある、g と y のフラグの無い正規表現",
    null,
  ],
  testRoots: [isList(isObject), "[{ dir, area, readers }]"],
  skipDirs: [isList((name) => isText(name) && !/[\\/]/.test(name)), "フォルダの名前の配列（パスは書けない）", []],
  sampleTestFiles: [isList(isText), "パスの配列", []],
  productDirs: [isList(isText), "パスの配列"],
  testOnlyPaths: [isList(isPattern), "正規表現の配列", []],
  uncheckedBaseBranches: [isList(isText), "ブランチの名前の配列", []],
  uncheckedAuthors: [isList(isText), "作成者の名前の配列", []],
  uncheckedHeadBranches: [isList(isPattern), "正規表現の配列", []],
};

/** 設定の誤りの文を並べる */
function configProblems(config) {
  const problems = [];
  for (const name of Object.keys(config)) {
    if (!FIELDS[name]) problems.push(`${name} という項目はありません`);
  }
  for (const [name, [check, form, fallback]] of Object.entries(FIELDS)) {
    if (config[name] === undefined && fallback === undefined) problems.push(`${name} がありません（${form}）`);
    else if (config[name] !== undefined && !check(config[name])) problems.push(`${name} の形が違います（${form}）`);
  }
  if (problems.length > 0) return problems;
  for (const [name, group] of Object.entries(config.testGroups)) {
    if (!isObject(group)) problems.push(`testGroups の ${name} の形が違います（{ kinds か within, areas, label }）`);
  }
  if (problems.length > 0) return problems;

  const checkPath = (name, value) => {
    if (!isRepoPath(value)) problems.push(`${name} は、${PATH_FORM}にしてください（値: ${JSON.stringify(value)}）`);
  };
  for (const [name, value] of pathsOf(config)) checkPath(name, value);
  if (config.checklistKind && !config.checklistFile) problems.push("checklistKind を書くときは、checklistFile も書いてください");
  if (config.deviceCheck && !config.checklistKind) problems.push("deviceCheck を書くときは、checklistKind と checklistFile も書いてください");
  const isArea = (area) => Object.hasOwn(config.areas, area);
  const groups = Object.entries(config.testGroups);
  for (const [name, group] of groups) {
    const where = `testGroups の ${name}`;
    if (!isList(isText)(group.areas) || group.areas.length === 0 || !isText(group.label)) {
      problems.push(`${where} には、areas（層の配列）と label（テストの名前）が要ります`);
      continue;
    }
    for (const area of group.areas) if (!isArea(area)) problems.push(`${where} の層 ${area} は、areas にありません`);
    const nested = group.within !== undefined;
    if (group.everyRun !== undefined) {
      if (typeof group.everyRun !== "boolean") problems.push(`${where} の everyRun は true か false にしてください`);
      else if (nested) problems.push(`${where} の everyRun は、kinds のある区分にだけ書けます`);
    }
    if (nested ? group.kinds !== undefined || !config.testGroups[group.within]?.kinds : !isList(isText)(group.kinds) || group.kinds.length === 0) {
      problems.push(`${where} には、kinds（種類の配列）か、within（kinds のある区分の名前）のどちらか一方が要ります`);
    }
  }
  if (!groups.some(([, group]) => group.kinds)) problems.push("testGroups に、kinds のある区分がありません");
  const kinds = kindsOf(config);
  for (const kind of new Set(kinds)) {
    if (kinds.indexOf(kind) !== kinds.lastIndexOf(kind)) problems.push(`種類「${kind}」が 2 回書かれています`);
  }

  for (const { dir, area, readers } of config.testRoots) {
    const where = `testRoots の ${dir}`;
    checkPath(`${where} の dir`, dir);
    if (!isArea(area)) problems.push(`${where} の層 ${area} は、areas にありません`);
    if (!isList((entry) => Array.isArray(entry) && isPattern(entry[0]))(readers)) {
      problems.push(`${where} の readers は、[パスの正規表現, 読み取り方, 層（省ける）] の配列にしてください`);
      continue;
    }
    readers.forEach(([, reader, ownArea], index) => {
      if (!readerOf(reader)) problems.push(`${where} の読み取り方 ${reader} はありません`);
      if (ownArea !== undefined && !(isText(ownArea) && isArea(ownArea))) {
        const shown = isText(ownArea) ? ownArea : JSON.stringify(ownArea);
        problems.push(`${where} の readers の ${index + 1} 番目の層 ${shown} は、areas にありません`);
      }
    });
  }
  return problems;
}

/** 確かめ方の種類を、メッセージに出す順に並べる */
function kindsOf({ testGroups, checklistKind, unverifiedKind }) {
  return [...Object.values(testGroups).flatMap(({ kinds }) => kinds ?? []), checklistKind, unverifiedKind].filter(Boolean);
}

/**
 * 設定を確かめて、検査に使う形にする。source は、誤りを知らせるときに出す設定ファイルの名前。
 * 設定の項目のほかに、kinds（確かめ方のすべての種類）と automatedKinds（自動テストの種類）を足す。
 */
export function completeConfig(config, source = "設定") {
  const problems = isObject(config) ? configProblems(config) : ["SPEC_CONFIG という名前の、設定のオブジェクトを export してください"];
  if (problems.length > 0) {
    throw new UsageError(`${source} の設定に誤りがあります（${problems.length} 件）\n${problems.map((problem) => `- ${problem}`).join("\n")}`);
  }
  const defaults = Object.fromEntries(Object.entries(FIELDS).map(([name, [, , fallback]]) => [name, fallback]));
  const kinds = kindsOf(config);
  return {
    ...defaults,
    ...config,
    skipDirs: new Set([...SKIP_DIRS, ...(config.skipDirs ?? [])]),
    kinds,
    automatedKinds: kinds.filter((kind) => kind !== config.checklistKind && kind !== config.unverifiedKind),
  };
}

const require = createRequire(import.meta.url);
const loaded = new Map(); // 設定ファイルの絶対パス → 設定

/** 設定ファイルを読む。file は作業フォルダからのパス。省くと、このファイルと同じフォルダの spec-config.mjs */
export function loadConfig(file) {
  const path = file === undefined ? DEFAULT_FILE : resolve(file);
  if (!loaded.has(path)) {
    let module;
    try {
      // 設定を省いて呼んだ関数の中でも読めるように、ES モジュールを同期で読み込む
      module = require(path);
    } catch (error) {
      const hint =
        error.code === "ERR_REQUIRE_ESM"
          ? `この Node.js（${process.version}）は、ES モジュールを require で読み込めません。20 系は 20.19 以上、それ以外は 22.12 以上を使ってください。`
          : "";
      throw new UsageError(`設定ファイル ${file ?? path} を読めません: ${hint}${error.message}`);
    }
    loaded.set(path, completeConfig(module.SPEC_CONFIG, file ?? path));
  }
  return loaded.get(path);
}
