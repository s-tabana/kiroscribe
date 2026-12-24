// テストの本体の範囲を読むための、ソースコードの字句の読み取り。
// 文字列・テンプレートリテラル・正規表現・コメント・JSX の文字の中のかっこは数えない。
//
// 返すのは { pairs, comments }。
// - pairs: 開きかっこ（( [ {）の位置 → 対応する閉じかっこの位置
// - comments: コメントの [開始, 終了) の並び
// 読めない所（閉じていない文字列、対応しないかっこなど）があれば、そこで読み取りをやめる。
// それより後で閉じるかっこは pairs に入らないので、呼び出し側は「読めない」と扱う。

const CLOSER = { "(": ")", "[": "]", "{": "}" };

class Unreadable extends Error {}

function reader(text) {
  const pairs = new Map();
  const comments = [];
  const stack = [];
  const open = (index) => stack.push(index);
  const close = (index) => {
    const start = stack.pop();
    if (start === undefined || CLOSER[text[start]] !== text[index]) throw new Unreadable();
    pairs.set(start, index);
  };
  const lineComment = (start) => {
    let end = text.indexOf("\n", start);
    if (end === -1) end = text.length;
    comments.push([start, end]);
    return end;
  };
  return { pairs, comments, stack, open, close, lineComment };
}

/** 読めない所があっても、そこまでの結果を返す */
function lex(state, scan) {
  try {
    scan();
  } catch (error) {
    if (!(error instanceof Unreadable)) throw error;
  }
  return { pairs: state.pairs, comments: state.comments };
}

// ---- JavaScript・TypeScript ----

/** この後の `/` は正規表現、`<` は JSX になる語 */
const BEFORE_EXPRESSION = new Set(
  "return typeof case in of delete void instanceof new throw yield await else do default".split(" "),
);

export function lexScript(text, { jsx = false } = {}) {
  const state = reader(text);
  const { stack, open, close, lineComment } = state;
  let i = 0;
  /** 直前の字句が値（名前・数・文字列・閉じかっこ）なら true。`/` と `<` の意味が変わる */
  let afterValue = false;

  const blockComment = () => {
    const end = text.indexOf("*/", i + 2);
    if (end === -1) throw new Unreadable();
    state.comments.push([i, end + 2]);
    i = end + 2;
  };

  const string = (quote) => {
    for (i += 1; i < text.length; i += 1) {
      // `\` の後の改行（CRLF を含む）は、文字列の続き
      if (text[i] === "\\") i += text.startsWith("\r\n", i + 1) ? 2 : 1;
      else if (text[i] === quote) return void (i += 1);
      else if (text[i] === "\n") break;
    }
    throw new Unreadable();
  };

  const template = () => {
    for (i += 1; i < text.length; i += 1) {
      if (text[i] === "\\") i += 1;
      else if (text[i] === "`") return void (i += 1);
      else if (text[i] === "$" && text[i + 1] === "{") {
        i += 2;
        code(true);
        i -= 1;
      }
    }
    throw new Unreadable();
  };

  /** 正規表現リテラル。同じ行で閉じなければ false（割り算の記号として扱う） */
  const regex = () => {
    let inClass = false;
    for (let at = i + 1; at < text.length && text[at] !== "\n"; at += 1) {
      if (text[at] === "\\") at += 1;
      else if (text[at] === "[") inClass = true;
      else if (text[at] === "]") inClass = false;
      else if (text[at] === "/" && !inClass) {
        i = at + 1;
        while (/[a-z]/.test(text[i] ?? "")) i += 1;
        return true;
      }
    }
    return false;
  };

  const element = () => {
    i += 1; // <
    while (/[\w.$:-]/.test(text[i] ?? "")) i += 1;
    // 属性
    for (;;) {
      if (i >= text.length) throw new Unreadable();
      if (text.startsWith("/>", i)) return void (i += 2);
      const char = text[i];
      if (char === ">") break;
      if (char === "{") {
        i += 1;
        code(true);
      } else if (char === '"' || char === "'") {
        const end = text.indexOf(char, i + 1);
        if (end === -1) throw new Unreadable();
        i = end + 1;
      } else if (text.startsWith("/*", i)) {
        blockComment();
      } else if (text.startsWith("//", i)) {
        i = lineComment(i);
      } else if (char === "<") {
        // 型引数（<Select<string> …>）
        let depth = 0;
        do {
          if (text[i] === "<") depth += 1;
          else if (text[i] === ">") depth -= 1;
          i += 1;
        } while (depth > 0 && i < text.length);
      } else {
        i += 1;
      }
    }
    i += 1; // >
    // 中身
    while (i < text.length) {
      if (text[i] === "{") {
        i += 1;
        code(true);
      } else if (text.startsWith("</", i)) {
        const end = text.indexOf(">", i);
        if (end === -1) throw new Unreadable();
        return void (i = end + 1);
      } else if (text[i] === "<") {
        element();
      } else {
        i += 1;
      }
    }
    throw new Unreadable();
  };

  /** コードを読む。embedded なら、対応する開きかっこの無い `}` で戻る */
  const code = (embedded) => {
    const base = stack.length;
    afterValue = false;
    while (i < text.length) {
      const char = text[i];
      if (/\s/.test(char)) {
        i += 1;
      } else if (text.startsWith("//", i)) {
        i = lineComment(i);
      } else if (text.startsWith("/*", i)) {
        blockComment();
      } else if (char === '"' || char === "'") {
        string(char);
        afterValue = true;
      } else if (char === "`") {
        template();
        afterValue = true;
      } else if (char === "/" && !afterValue && regex()) {
        afterValue = true;
      } else if (/[\p{L}\p{N}_$#]/u.test(char)) {
        const start = i;
        while (i < text.length && /[\p{L}\p{N}\p{M}_$#]/u.test(text[i])) i += 1;
        afterValue = !BEFORE_EXPRESSION.has(text.slice(start, i));
      } else if (jsx && char === "<" && !afterValue && /^<(?:>|[A-Za-z][\w.$:-]*(?!\s*(?:,|extends\s))(?![\w.$:-]))/.test(text.slice(i, i + 200))) {
        element();
        afterValue = true;
      } else if (char === "(" || char === "[" || char === "{") {
        open(i);
        i += 1;
        afterValue = false;
      } else if (char === ")" || char === "]" || char === "}") {
        if (char === "}" && embedded && stack.length === base) {
          i += 1;
          return;
        }
        close(i);
        i += 1;
        // `}` の後は、ブロックの終わりとして扱う
        afterValue = char !== "}";
      } else if (text.startsWith("++", i) || text.startsWith("--", i)) {
        i += 2;
      } else {
        i += 1;
        // 値の直後の `!`（TypeScript の非 null の指定）は、値のままにする
        if (!(char === "!" && afterValue)) afterValue = false;
      }
    }
    if (embedded) throw new Unreadable();
  };

  return lex(state, () => code(false));
}

// ---- Rust ----

export function lexRust(text) {
  const state = reader(text);
  const { open, close, lineComment } = state;
  let i = 0;

  const scan = () => {
    while (i < text.length) {
      const char = text[i];
      if (text.startsWith("//", i)) {
        i = lineComment(i);
      } else if (text.startsWith("/*", i)) {
        const start = i;
        let depth = 0;
        do {
          if (i >= text.length) throw new Unreadable();
          if (text.startsWith("/*", i)) {
            depth += 1;
            i += 2;
          } else if (text.startsWith("*/", i)) {
            depth -= 1;
            i += 2;
          } else {
            i += 1;
          }
        } while (depth > 0);
        state.comments.push([start, i]);
      } else if (char === '"') {
        for (i += 1; i < text.length && text[i] !== '"'; i += 1) if (text[i] === "\\") i += 1;
        if (i >= text.length) throw new Unreadable();
        i += 1;
      } else if (char === "'") {
        if (text[i + 1] === "\\") {
          const end = text.indexOf("'", i + 3);
          if (end === -1) throw new Unreadable();
          i = end + 1;
        } else {
          const width = text.codePointAt(i + 1) > 0xffff ? 2 : 1;
          // 閉じる引用符が無ければ、ライフタイムかラベル
          i += text[i + 1 + width] === "'" ? width + 2 : 1;
        }
      } else if (/[\p{L}\p{N}_]/u.test(char)) {
        const start = i;
        while (i < text.length && /[\p{L}\p{N}\p{M}_]/u.test(text[i])) i += 1;
        const word = text.slice(start, i);
        if (/^[bc]?r$/.test(word)) {
          const raw = /^(#*)"/.exec(text.slice(i, i + 260));
          if (raw) {
            const end = text.indexOf(`"${raw[1]}`, i + raw[0].length);
            if (end === -1) throw new Unreadable();
            i = end + 1 + raw[1].length;
          }
        }
      } else if (char === "(" || char === "[" || char === "{") {
        open(i);
        i += 1;
      } else if (char === ")" || char === "]" || char === "}") {
        close(i);
        i += 1;
      } else {
        i += 1;
      }
    }
  };

  return lex(state, scan);
}

/** text の [start, end) から、コメントを除いた文字列 */
export function withoutComments(text, start, end, comments) {
  let out = "";
  let at = start;
  for (const [from, to] of comments) {
    if (to <= at || from >= end) continue;
    out += `${text.slice(at, Math.max(at, from))} `;
    at = Math.min(end, to);
  }
  return out + text.slice(at, end);
}

/**
 * start から始まる宣言の終わりの位置。丸かっこと角かっこを飛ばし、最初の `{` に対応する `}` か、
 * stops の文字（`;` など）で終わる。読めなければ -1。
 */
export function itemEnd(text, start, { pairs, comments }, stops = ";") {
  let comment = 0;
  for (let i = start; i < text.length; i += 1) {
    while (comment < comments.length && comments[comment][1] <= i) comment += 1;
    if (comment < comments.length && comments[comment][0] <= i) {
      i = comments[comment][1] - 1;
    } else if (text[i] === "{") {
      return pairs.get(i) ?? -1;
    } else if (text[i] === "(" || text[i] === "[") {
      if (!pairs.has(i)) return -1;
      i = pairs.get(i);
    } else if (stops.includes(text[i])) {
      return i;
    }
  }
  return -1;
}

/** Rust のソースから、テストのときだけコンパイルする部分（#[cfg(test)]・#[cfg(all(test, …))]）を除く */
export function withoutRustTests(text) {
  const lexed = lexRust(text);
  const { pairs, comments } = lexed;
  let out = "";
  let at = 0;
  for (const match of text.matchAll(/#\[cfg\((?:test\)|all\(test\b)/g)) {
    const bracket = match.index + 1;
    if (match.index < at || !pairs.has(bracket)) continue;
    if (comments.some(([from, to]) => from <= match.index && match.index < to)) continue;
    // 属性の後の項目（関数・モジュール・フィールドなど）の終わりまで
    const end = itemEnd(text, pairs.get(bracket) + 1, lexed, ";,");
    if (end === -1) continue;
    out += text.slice(at, match.index);
    at = end + 1;
  }
  return out + text.slice(at);
}
