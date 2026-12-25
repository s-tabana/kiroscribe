#!/usr/bin/env node
// 実機で試していない仕様を、手順ごとに一覧にする。実機で試した記録（docs/device-checks.csv）の書き方も確かめる。
//
// 使い方:
//   node scripts/device-checks.mjs [--base <比べる先のコミット>] [--root <リポジトリのルート>] [--config <設定ファイル>]
//
// 対象は、実機チェックリスト（docs/release-checklist.md）の「対応」の行があるすべての節。
// 比べる前は、最後に試した版のタグの時点の文書、後は作業ツリーの文書。タグは、手元のリポジトリから読む。
// --base を付けると、今の版の番号（package.json）がそのコミットと違うときだけ、一覧を出す。
//
// 一覧にするもの（失敗にはしない。標準出力とジョブの Summary に出す）:
// - 一度も試していない手順
// - 最後に試した版の後に、手順か、対応する番号の文が変わった手順（「対応」の行に、文の違う番号が加わった手順を含む）
// - 最後の結果が不合格の手順
// - 最後に試した版が 2 つ以上前の手順（ほかに当てはまらないとき）
//
// 番号の文は、項目の文だけを比べる（紹介の段落と「説明」の節の文は含めない）。一覧に出す番号は、次のどちらかに当てはまるもの。
// - 今の文が、試した版の時点の、同じ手順の「対応」の行にある番号の文に無い
// - 試した版と今の両方で同じ手順の「対応」の行にあり、試した版の文が、今のどの項目にも無い
//
// 失敗にするもの（記録の書き方の誤り）:
// - 1 行目と、列の数の違い
// - 今の文書にも、試した版の時点の文書にも無い手順
// - タグの無い版、実際に無い日付、「合格」「不合格」のほかの結果
// - 同じ手順と版の重なり
//
// 仕様と手順の読み取りは check-spec-coverage.mjs、文の比べ方は spec-diff.mjs を使う。
// ファイルの場所、手順の見出しと「対応」の行とタグの形は、設定ファイル（省いたときは lib/spec-config.mjs）の deviceCheck で決める。

import { appendFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { parseProcedures, procedureName, readSpec, readText } from "./check-spec-coverage.mjs";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { escapeMarkdown } from "./lib/markdown.mjs";
import { loadConfig } from "./lib/spec-settings.mjs";
import { freshSentences, git, readBlobs, sentencePool, shape, specAt } from "./spec-diff.mjs";

const USAGE =
  "node scripts/device-checks.mjs [--base <比べる先のコミット>] [--root <リポジトリのルート>] [--config <設定ファイル>]";
const COLUMNS = ["手順", "版", "日付", "結果"];
const PASSED = "合格";
const FAILED = "不合格";

// ---- 版 ----

const collator = new Intl.Collator("en", { numeric: true });

/** 版の番号を、古い順に比べる。番号が同じなら、ハイフンの後ろがある版（プレリリース）を先にする */
export function compareVersions(a, b) {
  const [coreA, coreB] = [a, b].map((version) => version.split("-")[0]);
  const [preA, preB] = [a.slice(coreA.length), b.slice(coreB.length)];
  if (coreA !== coreB) return collator.compare(coreA, coreB);
  return preA && preB ? collator.compare(preA, preB) : Number(!preA) - Number(!preB);
}

/** 版 → タグの名前。タグの形に合わないタグは読まない */
function versionTags(root, { deviceCheck }) {
  const tags = git(root, ["tag", "--list"]).toString("utf8").split("\n").filter(Boolean);
  const found = tags.map((tag) => [deviceCheck.versionTag.exec(tag)?.[1], tag]).filter(([version]) => version);
  return new Map(found.sort(([a], [b]) => compareVersions(a, b)));
}

const versionIn = (text, { deviceCheck }) => deviceCheck.version.exec(text ?? "")?.[1] ?? null;

// ---- 記録 ----

/** CSV の 1 行をセルに分ける。「"」で囲んだセルの中には「,」を書ける。囲みが閉じていなければ null */
function csvCells(line) {
  const cells = [];
  const form = /\s*(?:"((?:[^"]|"")*)"\s*|([^",]*))(,|$)/y;
  for (;;) {
    const match = form.exec(line);
    if (!match) return null;
    cells.push((match[1]?.replaceAll('""', '"') ?? match[2]).trim());
    if (match[3] === "") return cells;
  }
}

const isDate = (text) => {
  const date = /^\d{4}-\d{2}-\d{2}$/.test(text) ? new Date(`${text}T00:00:00Z`) : null;
  return date !== null && !Number.isNaN(date.getTime()) && date.toISOString().startsWith(text);
};

/**
 * 記録を読む。versions は版の番号の一覧（古い順）、isKnown は、今の文書か、試した版の時点の文書にその手順があるかを返す関数。
 * 返すのは { records: [{ name, version, date, result, line }], problems }。
 */
export function parseRecords(text, { versions, isKnown, config = loadConfig() }) {
  const { deviceCheck, checklistFile } = config;
  const { recordFile: file } = deviceCheck;
  const records = [];
  const problems = [];
  const seen = new Map();
  const [header, ...lines] = text.split(/\r?\n/);
  if (csvCells(header)?.join() !== COLUMNS.join()) problems.push(`${file}:1 1 行目は「${COLUMNS.join()}」にしてください`);
  lines.forEach((raw, index) => {
    if (raw.trim() === "") return;
    const where = `${file}:${index + 2}`;
    const cells = csvCells(raw);
    if (cells?.length !== COLUMNS.length || cells.includes("")) {
      problems.push(`${where} 行の形が違います。「${COLUMNS.join()}」の ${COLUMNS.length} つだけを書いてください: ${raw}`);
      return;
    }
    const [title, version, date, result] = cells;
    const name = procedureName(title, config) ?? title;
    const isVersion = versions.includes(version);
    if (!isVersion) {
      const latest = versions.length > 0 ? `あるタグのうち、いちばん新しい版は「${versions.at(-1)}」` : "タグが 1 つもありません";
      problems.push(`${where} 版「${version}」のタグがありません。配布した版の番号を書いてください（${latest}。タグは git fetch --tags で取得します）`);
    }
    if (!isKnown(name, isVersion ? version : null)) {
      problems.push(`${where} 手順「${title}」が、${checklistFile} にも、試した版の時点の同じ文書にもありません。手順の見出しの文を書いてください`);
    }
    if (!isDate(date)) problems.push(`${where} 日付「${date}」が違います。実際にある日を「2026-01-31」の形で書いてください`);
    if (result !== PASSED && result !== FAILED) {
      problems.push(`${where} 結果「${result}」は使えません。「${PASSED}」か「${FAILED}」を書いてください`);
    }
    const key = JSON.stringify([name, version]);
    if (seen.has(key)) {
      problems.push(`${where} 手順「${title}」の版「${version}」の結果が 2 回書かれています（${seen.get(key)} 行目にもあります）。1 行にしてください`);
    } else {
      seen.set(key, index + 2);
      records.push({ name, version, date, result, line: index + 2 });
    }
  });
  return { records, problems };
}

// ---- 一覧 ----

const bodyShape = (procedure) => shape(procedure.body.join("\n")).text;

/** 項目（番号 → 項目）の文を、比べる相手にする。紹介の段落と「説明」の節の文は含めない */
const itemPool = (items) => sentencePool({ items, parsed: [] });

/**
 * 手順ごとに、試す理由を調べる。stateOf は、版の番号から、その時点の { procedures, items } を返す関数。
 * 返すのは [{ procedure, last, never, stepsChanged, changedIds, failed, behind }]（手順の文書の順）。last は、最後に試した版の記録。
 * behind は、最後に試した版が今の版からいくつ前か（ほかの理由があるときと、1 つ前までのときは 0）。
 */
export function inspectProcedures({ procedures, items, records, versions, current, stateOf }) {
  const known = [...new Set([...versions, current])];
  const currentPool = itemPool(items);
  const hasMissing = (item, pool) => item !== undefined && freshSentences(item, pool).length > 0;
  /** 今の手順の番号のうち、文が変わったか、対応に加わったもの */
  const changedNumbers = (ids, testedIds, testedItems) => {
    const testedPool = itemPool(new Map(testedIds.filter((id) => testedItems.has(id)).map((id) => [id, testedItems.get(id)])));
    return ids.filter(
      (id) => hasMissing(items.get(id), testedPool) || (testedIds.includes(id) && hasMissing(testedItems.get(id), currentPool)),
    );
  };
  return procedures.map((procedure) => {
    const last = records
      .filter(({ name }) => name === procedure.name)
      .reduce((latest, record) => (latest && compareVersions(latest.version, record.version) > 0 ? latest : record), null);
    if (!last) return { procedure, last, never: true, stepsChanged: false, changedIds: [], failed: false, behind: 0 };
    const tested = stateOf(last.version);
    const before = tested.procedures.find(({ name }) => name === procedure.name);
    const stepsChanged = !before || bodyShape(before) !== bodyShape(procedure);
    const changedIds = before ? changedNumbers(procedure.ids, before.ids, tested.items) : [];
    const failed = last.result === FAILED;
    const later = known.filter((version) => compareVersions(version, last.version) > 0 && compareVersions(version, current) <= 0).length;
    const behind = !stepsChanged && changedIds.length === 0 && !failed && later >= 2 ? later : 0;
    return { procedure, last, never: false, stepsChanged, changedIds, failed, behind };
  });
}

function reasonsOf({ never, stepsChanged, changedIds, failed, behind }) {
  return [
    never && "一度も試していない",
    stepsChanged && "試した後に手順が変わった",
    changedIds.length > 0 && `試した後に、文が変わったか、対応に加わった番号: ${changedIds.join("、")}`,
    failed && "最後の結果が不合格",
    behind > 0 && `最後に試した版が ${behind} つ前`,
  ].filter(Boolean);
}

/** 一覧の Markdown（ジョブの Summary と標準出力の両方に使う） */
export function renderList(entries, current, { checklistFile } = loadConfig()) {
  const listed = entries.map((entry) => ({ ...entry, reasons: reasonsOf(entry) })).filter(({ reasons }) => reasons.length > 0);
  return [
    "## 実機で試していない仕様",
    "",
    `今の版は ${escapeMarkdown(current)}。\`${checklistFile}\` の「対応」の行がある手順 ${entries.length} 件のうち、${listed.length} 件が当てはまります。`,
    "この一覧があっても、失敗にはしません。試してから配布するか、残して配布するかは、配布する人が決めます。",
    "",
    ...(listed.length > 0
      ? [
          "| 手順 | 理由 | 最後の記録 | 対応する番号 |",
          "| --- | --- | --- | --- |",
          ...listed.map(({ procedure, last, reasons }) =>
            [
              "",
              escapeMarkdown(procedure.title),
              escapeMarkdown(reasons.join("。")),
              last ? escapeMarkdown(`${last.version}（${last.date}、${last.result}）`) : "なし",
              procedure.ids.join("、") || "なし",
              "",
            ]
              .join(" | ")
              .trim(),
          ),
        ]
      : ["当てはまる手順はありません。"]),
    "",
  ].join("\n");
}

// ---- コマンド ----

/**
 * リポジトリを調べる。base は、版の番号を比べるコミット（省くと、いつも一覧を作る）。
 * 返すのは { problems, records, versions, current, entries }。entries は、版の番号が base と同じときと、記録に誤りがあるときは null。
 */
export function checkDevices({ root = ".", base, config = loadConfig() } = {}) {
  const { deviceCheck, checklistFile } = config;
  if (!deviceCheck) throw new UsageError("設定に deviceCheck がありません。実機で試した記録の場所と、手順の形を書いてください");
  const { recordFile, versionFile } = deviceCheck;
  const current = versionIn(readText(join(root, versionFile)), config);
  if (!current) throw new UsageError(`${versionFile} に、版の番号がありません（形は、設定の deviceCheck の version で決めます）`);
  if (!existsSync(join(root, recordFile))) {
    throw new UsageError(`${recordFile} がありません。1 行目に「${COLUMNS.join()}」と書いたファイルを作ってください`);
  }

  const procedures = parseProcedures(readText(join(root, checklistFile)), config);
  const tags = versionTags(root, config);
  const versions = [...tags.keys()];
  const states = new Map(); // 版 → その時点の { procedures, items }
  const stateOf = (version) => {
    if (!states.has(version)) {
      const { text, items } = specAt(root, `refs/tags/${tags.get(version)}`, checklistFile, config);
      states.set(version, { procedures: parseProcedures(text ?? "", config), items });
    }
    return states.get(version);
  };
  const has = (list, name) => list.some((procedure) => procedure.name === name);
  const isKnown = (name, version) => has(procedures, name) || (version !== null && has(stateOf(version).procedures, name));
  const { records, problems } = parseRecords(readText(join(root, recordFile)), { versions, isKnown, config });
  const result = { problems, records, versions, current, entries: null };
  if (problems.length > 0) return result;

  if (base !== undefined) {
    const commit = git(root, ["rev-parse", "--verify", `${base}^{commit}`]).toString("utf8").trim();
    if (versionIn(readBlobs(root, commit, [versionFile]).get(versionFile), config) === current) return result;
  }
  const { items } = readSpec(root, config);
  return { ...result, entries: inspectProcedures({ procedures, items, records, versions, current, stateOf }) };
}

function main(argv) {
  const options = readOptions(argv, { base: {}, root: {}, config: {} }, USAGE);
  const config = loadConfig(options.config);
  const { problems, records, versions, current, entries } = checkDevices({ root: options.root ?? ".", base: options.base, config });
  process.stdout.write(`実機で試した記録 ${records.length} 件を、版のタグ ${versions.length} 件と照らし合わせました。\n`);
  if (problems.length > 0) {
    throw new UsageError(
      `実機で試した記録に誤りがあります（${problems.length} 件）\n${problems.map((problem) => `- ${problem}`).join("\n")}`,
    );
  }
  if (!entries) {
    process.stdout.write(`版の番号（${current}）が ${options.base} と同じため、一覧は出しません。\n`);
    return;
  }
  const markdown = renderList(entries, current, config);
  process.stdout.write(`\n${markdown}`);
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${markdown}\n`);
}

if (isMain(import.meta.url)) await run(main);
