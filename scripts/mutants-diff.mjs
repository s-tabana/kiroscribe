import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";

// cargo-mutants は削除行の前後も対象にする。
// 前後の文脈を含めず、各ハンクを新しい側の行だけの追加に変換する。
export function changedLines(range, cwd) {
  const diff = execFileSync("git", [
    "-c", "core.quotePath=false", "diff", "--no-ext-diff", "--no-textconv",
    "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--find-renames",
    "--diff-filter=AMR", "--unified=0", "--inter-hunk-context=0",
    range, "--", "crates/core/*.rs",
  ], { cwd, encoding: "utf8", maxBuffer: 128 * 1024 * 1024 });

  return addedLines(diff);
}

export function addedLines(diff) {
  const result = [];
  for (const file of diff.split(/^(?=diff --git )/m)) {
    const [header, ...hunks] = file.split(/^(?=@@ )/m);
    let inserted = 0;
    for (const hunk of hunks) {
      const [, start, count = "1"] = hunk.match(/^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@/);
      if (count === "0") continue;
      const lines = hunk.split("\n").filter((line) => line.startsWith("+"));
      if (lines.length !== Number(count)) throw new Error("差分の行数が一致しません");
      if (!inserted) result.push(header);
      result.push(`@@ -${start - inserted - 1},0 +${start},${count} @@\n`, lines.join("\n"), "\n");
      inserted += lines.length;
    }
  }
  return result.join("");
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.stdout.write(changedLines(`${process.env.BASE_SHA}...HEAD`));
}
