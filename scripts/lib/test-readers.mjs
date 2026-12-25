// テストのソースから、テストの名前・仕様の番号・本体を読む。言語ごとの読み取りを、設定の readers に書いた名前で選ぶ。
//
// 読み取りは { scan, bodies, spans }。
// - scan(text, file, config, skipped): テストの配列 [{ name, line, ids, comment }] を返す。
//   ids は仕様の番号。comment は、宣言の直前に続くコメントの行（番号を名前に書く言語では付けない）。
//   skipped には、数えないと決めている宣言（`.skip`・`@Ignore`・`#[ignore]` など）の [開始, 終了) を足す
// - bodies(tests, text, file): scan が返したテストごとの本体の配列を返す。
//   本体は、コメント・空白・改行・テストの名前を除いた文字列で、読めなければ null
// - spans(tests, text, file): テストごとに、番号を結び付ける場所と本体を合わせた [開始, 終了) の配列を返す。
//   本体を読めなければ、名前の終わりまで。設定の読み取りの関数には無い

import {
  KOTLIN_MODIFIERS,
  itemEnd,
  kotlinFunctionEnd,
  lexBash,
  lexKotlin,
  lexRust,
  lexScript,
  matchAt,
  withoutComments,
} from "./source-lexer.mjs";

const ID_IN_BRACKETS = /\[([A-Z]{3,4}-\d{3})\]/g;

/** 角かっこに入れて書かれた仕様の番号（`[NOTE-001]`） */
const idsIn = (text) => [...text.matchAll(ID_IN_BRACKETS)].map((match) => match[1]);

const compact = (text) => text.replace(/\s+/g, "");

/** 行の先頭の位置の並び */
function lineStartsOf(text) {
  const starts = [0];
  for (let i = text.indexOf("\n"); i !== -1; i = text.indexOf("\n", i + 1)) starts.push(i + 1);
  return starts;
}

/** at のある行の番号（1 から） */
function lineOf(starts, at) {
  let low = 0;
  let high = starts.length;
  while (high - low > 1) {
    const middle = (low + high) >> 1;
    if (starts[middle] <= at) low = middle;
    else high = middle;
  }
  return low + 1;
}

/** text の中の番号のうち、spans（[開始, 終了) の並び）のどれにも入らないものを [{ id, line }] で返す */
export function idsOutside(text, spans) {
  const starts = lineStartsOf(text);
  return [...text.matchAll(ID_IN_BRACKETS)]
    .filter(({ index }) => !spans.some(([from, to]) => from <= index && index < to))
    .map((match) => ({ id: match[1], line: lineOf(starts, match.index) }));
}

/** 本体。宣言の始まりから終わりまでのうち、名前（[開始, 終了)）とコメントを除く */
const bodyOf = (text, start, [nameStart, nameEnd], end, comments) =>
  compact(withoutComments(text, start, nameStart, comments) + withoutComments(text, nameEnd, end + 1, comments));

// ---- Rust ----

const RUST_FN = /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\p{XID_Continue}+)/u;

/**
 * Rust の行ごとの、属性の読み取り。
 * headOf(i) は、i 行目で終わる属性（複数の行にわたる属性と、行の先頭から並ぶ属性）を
 * { start: 始まりの行, attributes: 属性の文, at: 属性の後の位置, rest: at から行の終わりまで } で返す。
 */
function rustLines(text) {
  const lexed = lexRust(text);
  const { pairs } = lexed;
  const starts = lineStartsOf(text);
  const lineEnd = (i) => (i + 1 < starts.length ? starts[i + 1] - 1 : text.length);
  const attributeAt = /[ \t]*(#\[)/y;
  // 複数の行にわたる属性を、閉じる行 → { open: 「#」の位置, close: 「]」の位置, start: 始まりの行 } にする
  const multiline = new Map();
  for (const [open, close] of pairs) {
    if (text[open] !== "[" || text[open - 1] !== "#") continue;
    const start = lineOf(starts, open) - 1;
    const end = lineOf(starts, close) - 1;
    if (start !== end && text.slice(starts[start], open - 1).trim() === "") multiline.set(end, { open: open - 1, close, start });
  }

  const headOf = (index) => {
    const attributes = [];
    let start = index;
    let at = starts[index];
    const closing = multiline.get(index);
    if (closing) {
      attributes.push(text.slice(closing.open, closing.close + 1));
      start = closing.start;
      at = closing.close + 1;
    }
    for (let found = matchAt(attributeAt, text, at); found; found = matchAt(attributeAt, text, at)) {
      const open = found.index + found[0].length - 1;
      const close = pairs.get(open);
      if (close === undefined || close > lineEnd(index)) break;
      attributes.push(text.slice(open - 1, close + 1));
      at = close + 1;
    }
    return { start, attributes, at, rest: text.slice(at, lineEnd(index)) };
  };

  const lineAt = (i) => text.slice(starts[i], lineEnd(i)).trim();
  return { starts, lineAt, headOf, lexed };
}

/**
 * `#[test]`・`#[tokio::test]` の付いた関数ごとに、直前に続くコメント（`//`・`///`）に書かれた ID を参照として返す。
 * `#[ignore]` 付きで数えるのは、専用のワークフローで実行するテストのファイル（設定の liveApi）の、決まった属性のものだけ。
 */
function scanRust(text, file, { liveApi }, skipped = []) {
  const countedIgnore = liveApi && file === liveApi.testFile ? liveApi.ignoreAttribute : null;
  const { starts, lineAt, headOf, lexed } = rustLines(text);
  const tests = [];
  for (let index = 0; index < starts.length; index += 1) {
    const head = headOf(index);
    const fn = RUST_FN.exec(head.rest);
    if (!fn) continue;
    const attributes = [...head.attributes];
    const comment = [];
    let first = head.start;
    while (first > 0) {
      const above = lineAt(first - 1);
      if (above.startsWith("//")) {
        comment.unshift(above.replace(/^\/{2,}!?/, ""));
        first -= 1;
        continue;
      }
      const found = headOf(first - 1);
      // 属性の後にコードがある行は、前の項目
      if (found.attributes.length > 0 && !/^\s*(?:$|\/[/*])/.test(found.rest)) break;
      if (found.attributes.length === 0 && !above.startsWith("#[")) break;
      // 属性と同じ行のコメントは、直前のコメントと同じに読む
      const trailing = found.attributes.length > 0 && /^\s*\/{2,}!?(.*)/.exec(found.rest);
      if (trailing) comment.unshift(trailing[1]);
      // 閉じていない所は読めないため、行の全体を属性の文にする
      attributes.push(...(found.attributes.length > 0 ? found.attributes : [above]));
      first = found.start;
    }
    const isTest = attributes.some((attribute) => /^#\[(?:tokio::)?test\b/.test(attribute));
    let ignored = attributes.some((attribute) => /^#\[ignore\b/.test(attribute));
    // 専用のワークフローの確認（checkLiveApiWorkflow）と同じく、行の全体が決まった属性のものだけを数える
    for (let i = first; ignored && i < index; i += 1) if (lineAt(i) === countedIgnore) ignored = false;
    if (!isTest) continue;
    const nameEnd = head.at + fn[0].length;
    if (ignored) {
      skipped.push([starts[first], itemEnd(text, nameEnd, lexed) + 1]);
      continue;
    }
    tests.push({
      name: fn[1],
      line: index + 1,
      ids: comment.flatMap(idsIn),
      comment,
      at: starts[first],
      nameRange: [nameEnd - fn[1].length, nameEnd],
    });
  }
  return tests;
}

/** Rust のテストの本体（属性から関数の閉じかっこか `;` まで） */
function rustBodies(tests, text) {
  const lexed = lexRust(text);
  return tests.map(({ at, nameRange }) => {
    const end = itemEnd(text, nameRange[1], lexed);
    return end === -1 ? null : bodyOf(text, at, nameRange, end, lexed.comments);
  });
}

/** Rust のテストの、直前のコメントから関数の終わりまで */
function rustSpans(tests, text) {
  const lexed = lexRust(text);
  return tests.map(({ at, nameRange }) => [at, Math.max(nameRange[1], itemEnd(text, nameRange[1], lexed) + 1)]);
}

// ---- JavaScript・TypeScript ----

/** 文字列リテラルの終わり（閉じる引用符の位置）を返す。閉じていなければ -1 */
function stringEnd(text, start) {
  const quote = text[start];
  for (let i = start + 1; i < text.length; i += 1) {
    if (text[i] === "\\") i += 1;
    else if (text[i] === quote) return i;
    else if (text[i] === "\n" && quote !== "`") return -1;
  }
  return -1;
}

/** 開きかっこに対応する閉じかっこの位置を返す（文字列の中のかっこは数えない）。なければ -1 */
function closingParen(text, open) {
  let depth = 0;
  for (let i = open; i < text.length; i += 1) {
    const char = text[i];
    if (char === '"' || char === "'" || char === "`") {
      const end = stringEnd(text, i);
      if (end === -1) return -1;
      i = end;
    } else if (char === "(") {
      depth += 1;
    } else if (char === ")") {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

/** `it.each` のように、it・test の後に付けてもテストの宣言になる語。`test.describe` や `test.step` などは、テストではない */
const TEST_MODIFIERS = new Set(
  "each for only concurrent sequential fails fail expectFailure skipIf runIf".split(" "),
);

/** テストを実行しないと決める語。この語の付いた宣言は、テストとして数えない */
const SKIP_MODIFIERS = new Set(["skip", "todo", "fixme"]);

/** 型引数の後の、空白とコメントを挟んだ「(」 */
const PAREN_AFTER_TYPES = /(?:\s|\/\/.*|\/\*[^]*?\*\/)*\(/y;

/**
 * 型引数の「<」（start の位置）に対応する「>」の位置を返す。中のかっこは lexed の対応で飛ばし、
 * 文字列・コメント・「=>」の中の「<」「>」は数えない。型引数として読めなければ -1
 */
function typeArgumentsEnd(text, start, { pairs, comments }) {
  const commentEnds = new Map(comments);
  let depth = 0;
  for (let i = start; i < text.length; i += 1) {
    const char = text[i];
    if (commentEnds.has(i)) {
      i = commentEnds.get(i) - 1;
    } else if (char === '"' || char === "'" || char === "`") {
      i = stringEnd(text, i);
      if (i === -1) return -1;
    } else if (char === "(" || char === "[" || char === "{") {
      if (!pairs.has(i)) return -1;
      i = pairs.get(i);
    } else if (text.startsWith("=>", i)) {
      i += 1;
    } else if (char === "<") {
      depth += 1;
    } else if (char === ">") {
      depth -= 1;
      if (depth === 0) return i;
    } else if (char === ")" || char === "]" || char === "}" || char === ";" || /^(?:&&|\|\|)/.test(text.slice(i, i + 2))) {
      return -1;
    }
  }
  return -1;
}

const lexScriptFile = (text, file) => lexScript(text, { jsx: /\.[jt]sx$/.test(file) });

/** 呼び出しの「(」に対応する「)」の次の位置。対応が分からなければ 0 */
const callEnd = (open, { pairs }) => (pairs.get(open) ?? -1) + 1;

/**
 * 名前の文字列だけで第1引数が終わるときの、後ろの並び（空白とコメントを挟んだ「,」か「)」）。
 * コメントは、途中で切ったり、次のコメントの終わりまで延ばしたりして一致しないように書く
 */
const AFTER_WHOLE_NAME = /(?:\s|\/\/.*(?![^\r\n])|\/\*(?:(?!\*\/)[^])*\*\/)*[,)]/y;

/**
 * vitest・node:test・Playwright のテストを拾う。`it("名前", …)`・`test("名前", …)` と、
 * `it.each(表)("名前", …)`・`it.each<型>(表)("名前", …)` の形の名前に書かれた ID を参照として返す。
 * 実行しないテスト（`.skip`・`.todo`・`.fixme`）と、テストの組（`test.describe`）は数えない。
 */
function scanScript(text, file, config, skipped = []) {
  const tests = [];
  let lexed = null;
  const lex = () => (lexed ??= lexScriptFile(text, file));
  // 型引数の「<」は、名前か修飾の語に続けて書いたものだけを読む（`it < count` は比較）
  const call = /(?<![\w.$])(?:it|test)((?:\.\w+)*)(?:\s*\(|(?=<))/g;
  for (const match of text.matchAll(call)) {
    const lineStart = text.lastIndexOf("\n", match.index) + 1;
    // コメントにした行は数えない
    if (text.slice(lineStart, match.index).includes("//")) continue;
    const modifiers = match[1].split(".").filter(Boolean);
    if (!modifiers.every((modifier) => TEST_MODIFIERS.has(modifier) || SKIP_MODIFIERS.has(modifier))) continue;
    let open = match.index + match[0].length - 1;
    if (text[open] !== "(") {
      const end = typeArgumentsEnd(text, open + 1, lex());
      const paren = end === -1 ? null : matchAt(PAREN_AFTER_TYPES, text, end + 1);
      if (!paren) continue;
      open = end + paren[0].length;
    }
    let name = null;
    let nameRange = null;
    // `it.each(表)("名前")` のように、名前の前に引数のかっこが挟まる形は 1 つ読み飛ばす
    for (let hop = 0; hop < 2 && name === null; hop += 1) {
      const rest = /^\s*/.exec(text.slice(open + 1))[0].length + open + 1;
      if (['"', "'", "`"].includes(text[rest])) {
        const end = stringEnd(text, rest);
        if (end !== -1) {
          name = text.slice(rest + 1, end);
          nameRange = [rest, end + 1];
        }
        break;
      }
      // 表の中のコメントと正規表現の引用符・かっこは数えない
      const close = lex().pairs.get(open) ?? closingParen(text, open);
      if (close === -1) break;
      const next = /^\s*\(/.exec(text.slice(close + 1));
      if (!next) break;
      open = close + next[0].length;
    }
    if (name === null) continue;
    if (modifiers.some((modifier) => SKIP_MODIFIERS.has(modifier))) {
      skipped.push([match.index, Math.max(nameRange[1], callEnd(open, lex()))]);
      continue;
    }
    const line = text.slice(0, match.index).split("\n").length;
    tests.push({ name, line, ids: idsIn(name), at: match.index, paren: open, nameRange });
  }
  return tests;
}

/** JavaScript・TypeScript のテストの本体（`it(` から閉じかっこまで。名前の文字列は除く） */
function scriptBodies(tests, text, file) {
  const { pairs, comments } = lexScriptFile(text, file);
  return tests.map(({ at, paren, nameRange }) => {
    const end = pairs.get(paren);
    // 閉じかっこの後が文の区切りでなければ、かっこの対応を読み誤っている
    if (end === undefined || !/^[ \t]*(?:$|[\r\n;,.)\]}]|\/[/*])/.test(text.slice(end + 1, end + 80))) return null;
    return bodyOf(text, at, nameRange, end, comments);
  });
}

/**
 * JavaScript・TypeScript のテストの、名前から閉じかっこまで（`it.each` の表は含めない）。
 * 名前の文字列に `+` などで続きがあるときは、続きの番号を読まないため、名前の終わりまで
 */
function scriptSpans(tests, text, file) {
  const lexed = lexScriptFile(text, file);
  return tests.map(({ paren, nameRange }) => {
    const end = matchAt(AFTER_WHOLE_NAME, text, nameRange[1]) ? callEnd(paren, lexed) : 0;
    return [nameRange[0], Math.max(nameRange[1], end)];
  });
}

// ---- Kotlin ----

const KOTLIN_ANNOTATION = /@(?:\w+:)?([\p{L}\p{N}_.]+)/uy;
const KOTLIN_MODIFIER = new RegExp(`(?:${KOTLIN_MODIFIERS})(?![\\p{L}\\p{N}_])`, "uy");
const KOTLIN_FUNCTION = /fun\s+(?:`([^`\n]+)`|([\p{L}_][\p{L}\p{N}\p{M}_]*))/uy;

/** コメントの範囲を、記号（`//`・`/*`・行の先頭の `*`）を除いた行の並びにする */
const kotlinCommentLines = (text) =>
  text
    .replace(/^\/\*+|\*+\/$/g, "")
    .split(/\r?\n/)
    .map((line) => line.replace(/^\s*(?:\/{2,}|\*+)?/, "").trimEnd());

/**
 * Kotlin（JUnit 4）の `@Test` の付いた関数ごとに、直前に続くコメントに書かれた ID を参照として返す。
 * コメントは、注釈の間に書いてもよい。`@Ignore` の付いた関数と、`@Ignore` の付いたクラスの中のテストは数えない。
 */
function scanKotlin(text, file, config, skipped = []) {
  const lexed = lexKotlin(text);
  // 途中から読めないときも、残りの行の先頭にある注釈とコメントから、テストと番号を拾う（本体は読めない扱いになる）
  const rest = (pattern) =>
    [...text.slice(lexed.end).matchAll(pattern)].map((match) => {
      const start = lexed.end + match.index + match[1].length;
      return [start, start + match[2].length];
    });
  const comments = [...lexed.comments.filter(([, end]) => end <= lexed.end), ...rest(/^([ \t]*)(\/\/.*|\/\*[^]*?\*\/)/gm)];
  const annotations = [...lexed.annotations.filter((at) => at < lexed.end), ...rest(/^([ \t]*)(@)/gm).map(([start]) => start)];
  const starts = lineStartsOf(text);
  const commentEnds = new Map(comments);
  const closing = (open) => lexed.pairs.get(open) ?? closingParen(text, open);

  /** 空白とコメントを飛ばした位置 */
  const skip = (from) => {
    let i = from;
    for (;;) {
      while (/\s/.test(text[i] ?? "")) i += 1;
      if (!commentEnds.has(i)) return i;
      i = commentEnds.get(i);
    }
  };

  /** at のある行のすぐ上に続くコメントのうち、最初のものの位置。無ければ at */
  const commentsAbove = (at) => {
    let first = at;
    for (let index = comments.findLastIndex(([, end]) => end <= at); index >= 0; index -= 1) {
      const [start, end] = comments[index];
      const lineStart = text.lastIndexOf("\n", start - 1) + 1;
      if (!/^[ \t\r]*\n?[ \t\r]*$/.test(text.slice(end, first)) || text.slice(lineStart, start).trim()) break;
      first = start;
    }
    return first;
  };

  const tests = [];
  let done = 0;
  for (const start of annotations) {
    if (start < done) continue;
    const names = [];
    let i = start;
    for (;;) {
      const annotation = matchAt(KOTLIN_ANNOTATION, text, i);
      const read = annotation ?? matchAt(KOTLIN_MODIFIER, text, i);
      if (!read) break;
      i += read[0].length;
      if (annotation) {
        names.push(annotation[1].split(".").at(-1));
        if (text[i] === "(") {
          const close = closing(i);
          if (close === -1) break;
          i = close + 1;
        }
      }
      i = skip(i);
    }
    done = Math.max(i, start + 1);
    if (names.includes("Ignore")) {
      let end = -1;
      if (/^(?:class|object)\s/.test(text.slice(i, i + 8))) {
        end = itemEnd(text, i, lexed);
        done = Math.max(done, end);
      } else {
        const ignored = matchAt(KOTLIN_FUNCTION, text, i);
        if (ignored) end = kotlinFunctionEnd(text, i + ignored[0].length, lexed);
      }
      if (end !== -1) skipped.push([commentsAbove(start), end + 1]);
      continue;
    }
    const fn = names.includes("Test") && matchAt(KOTLIN_FUNCTION, text, i);
    if (!fn) continue;
    const from = commentsAbove(start);
    const comment = comments.filter(([at]) => from <= at && at < i).flatMap((range) => kotlinCommentLines(text.slice(...range)));
    const nameEnd = i + fn[0].length;
    const nameStart = nameEnd - (fn[1] === undefined ? fn[2].length : fn[1].length + 2);
    tests.push({
      name: fn[1] ?? fn[2],
      line: lineOf(starts, i),
      ids: comment.flatMap(idsIn),
      comment,
      from,
      at: start,
      nameRange: [nameStart, nameEnd],
    });
  }
  return tests;
}

/** Kotlin のテストの本体（注釈から、関数の閉じかっこか式の終わりまで） */
function kotlinBodies(tests, text) {
  const lexed = lexKotlin(text);
  return tests.map(({ at, nameRange }) => {
    const end = kotlinFunctionEnd(text, nameRange[1], lexed);
    return end === -1 ? null : bodyOf(text, at, nameRange, end, lexed.comments);
  });
}

/** Kotlin のテストの、直前のコメントから関数の終わりまで */
function kotlinSpans(tests, text) {
  const lexed = lexKotlin(text);
  return tests.map(({ from, nameRange }) => [from, Math.max(nameRange[1], kotlinFunctionEnd(text, nameRange[1], lexed) + 1)]);
}

// ---- bash ----

/** `test_名前() {` か `function test_名前 {` の形の関数の行。「()」を省けるのは、function を付けたときだけ */
const BASH_TEST = /^([ \t]*(?:(function)[ \t]+)?)(test_[^\s;|&()<>"'`\\$]+)(?:([ \t]*\([ \t]*\))\s*|\s+)\{/gm;

/**
 * `test_名前() {` の形の関数（function を付けたものは「()」を省ける）ごとに、直前に続くコメントの行に書かれた ID を参照として返す。
 * ヒアドキュメントと文字列の中の、同じ形の行は数えない。
 */
function scanBash(text) {
  const { pairs, end } = lexBash(text);
  const starts = lineStartsOf(text);
  const lines = text.split(/\r?\n/);
  const tests = [];
  for (const match of text.matchAll(BASH_TEST)) {
    const [, head, keyword, name, parens] = match;
    if (!keyword && !parens) continue;
    const brace = match.index + match[0].length - 1;
    if (brace < end && !pairs.has(brace)) continue;
    const line = lineOf(starts, match.index);
    const comment = [];
    for (let i = line - 2; i >= 0 && /^\s*#(?!!)/.test(lines[i]); i -= 1) comment.unshift(lines[i].replace(/^\s*#+/, ""));
    const from = starts[line - 1 - comment.length];
    const nameStart = match.index + head.length;
    tests.push({
      name,
      line,
      ids: comment.flatMap(idsIn),
      comment,
      from,
      at: match.index,
      nameRange: [nameStart, nameStart + name.length],
      brace,
    });
  }
  return tests;
}

/** bash のテストの本体（関数の行から閉じかっこまで） */
function bashBodies(tests, text) {
  const { pairs, comments } = lexBash(text);
  return tests.map(({ at, nameRange, brace }) =>
    pairs.has(brace) ? bodyOf(text, at, nameRange, pairs.get(brace), comments) : null,
  );
}

/** bash のテストの、直前のコメントから関数の閉じかっこまで */
function bashSpans(tests, text) {
  const { pairs } = lexBash(text);
  return tests.map(({ from, nameRange, brace }) => [from, Math.max(nameRange[1], (pairs.get(brace) ?? -1) + 1)]);
}

// ---- 読み取りの選択 ----

const READERS = {
  rust: { scan: scanRust, bodies: rustBodies, spans: rustSpans },
  script: { scan: scanScript, bodies: scriptBodies, spans: scriptSpans },
  kotlin: { scan: scanKotlin, bodies: kotlinBodies, spans: kotlinSpans },
  bash: { scan: scanBash, bodies: bashBodies, spans: bashSpans },
};

/** 設定に書かれた読み取りの関数を、READERS と同じ形にする */
function customReader(read) {
  return {
    scan(text, file) {
      const tests = read(text, file);
      if (!Array.isArray(tests) || !tests.every((test) => typeof test?.name === "string" && Number.isInteger(test.line))) {
        throw new TypeError(`${file}: 設定の読み取りの関数は、[{ name: 文字列, line: 行の番号 }] を返してください`);
      }
      return tests.map((test) => ({ ...test, ids: test.ids ?? idsIn(test.name) }));
    },
    bodies: (tests) => tests.map(({ body }) => (typeof body === "string" ? compact(body) : null)),
  };
}

/**
 * 設定の readers に書いた読み取り方から、読み取りを選ぶ。知らない名前なら null。
 * 関数を書いたときは、(テストのファイルの中身, パス) を渡す。返す配列の要素は { name, line } と、省ける次の項目。
 * - ids: 仕様の番号の配列。省くと、name の `[NOTE-001]` の形から読む
 * - body: テストの本体（コメントと名前を除いた文字列）。省くと、読めなかったテストとして扱う
 * - comment: テストの直前のコメントの行の配列。対応の一覧（spec-report.mjs）で、名前の代わりに出す
 */
export function readerOf(reader) {
  if (typeof reader === "function") return customReader(reader);
  return Object.hasOwn(READERS, reader) ? READERS[reader] : null;
}
