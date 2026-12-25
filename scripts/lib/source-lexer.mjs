// テストの本体の範囲を読むための、ソースコードの字句の読み取り。
// 文字列・テンプレートリテラル・正規表現・コメント・JSX の文字の中のかっこは数えない。
//
// 言語ごとの関数（lexScript・lexRust・lexKotlin・lexBash）が返すのは { pairs, comments }。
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
  /** 入れ子にできる、複数行のコメント */
  const nestedComment = (start) => {
    let depth = 0;
    let end = start;
    do {
      if (end >= text.length) throw new Unreadable();
      const opens = text.startsWith("/*", end);
      const closes = text.startsWith("*/", end);
      if (opens) depth += 1;
      if (closes) depth -= 1;
      end += opens || closes ? 2 : 1;
    } while (depth > 0);
    comments.push([start, end]);
    return end;
  };
  return { pairs, comments, stack, open, close, lineComment, nestedComment };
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
  const { open, close, lineComment, nestedComment } = state;
  let i = 0;

  const scan = () => {
    while (i < text.length) {
      const char = text[i];
      if (text.startsWith("//", i)) {
        i = lineComment(i);
      } else if (text.startsWith("/*", i)) {
        i = nestedComment(i);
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

// ---- Kotlin ----

/** 正規表現（y フラグ付き）が at から始まる文字に合えば、合った結果を返す */
export function matchAt(pattern, text, at) {
  pattern.lastIndex = at;
  return pattern.exec(text);
}

const KOTLIN_WORD = /[\p{L}\p{N}\p{M}_]+@?/uy; // return@label と label@ の「@」は、注釈の始まりではない
const KOTLIN_CHAR = /'(?:\\.[^'\n]*|[^'\\\n])'/uy;
const KOTLIN_QUOTED_NAME = /`[^`\n]+`/y;
const KOTLIN_DOLLARS = /\$+(?=")/y;

/**
 * 返すのは { pairs, comments, literals, annotations, end }。
 * - literals: 文字列・文字・バッククォートの名前の、開始 → 終了
 * - annotations: 注釈の「@」の位置
 * - end: 読めた範囲の終わり。最後まで読めたときは、text の長さ
 */
export function lexKotlin(text) {
  const state = reader(text);
  const { stack, open, close, lineComment, nestedComment } = state;
  const literals = new Map();
  const annotations = [];
  let i = 0;
  let end = 0;

  /** 文字列。dollars は、式の埋め込み（${…}）に要る「$」の数 */
  const string = (dollars) => {
    const raw = text.startsWith('"""', i);
    for (i += raw ? 3 : 1; i < text.length; ) {
      const char = text[i];
      if (char === '"') {
        // """ の文字列は、3 つ以上続く引用符の最後で終わる
        const quotes = raw ? /^"+/.exec(text.slice(i, i + 9))[0].length : 1;
        i += quotes;
        if (!raw || quotes >= 3) return;
      } else if (char === "\\" && !raw) {
        i += 2;
      } else if (char === "\n" && !raw) {
        break;
      } else if (char === "$") {
        const from = i;
        while (text[i] === "$") i += 1;
        if (i - from >= dollars && text[i] === "{") {
          i += 1;
          code(true);
        }
      } else {
        i += 1;
      }
    }
    throw new Unreadable();
  };

  /** コードを読む。embedded なら、対応する開きかっこの無い `}` で戻る */
  const code = (embedded) => {
    const base = stack.length;
    while (i < text.length) {
      if (!embedded) end = i;
      const char = text[i];
      const start = i;
      const word = matchAt(KOTLIN_WORD, text, i);
      if (word) {
        i += word[0].length;
      } else if (text.startsWith("//", i)) {
        i = lineComment(i);
      } else if (text.startsWith("/*", i)) {
        i = nestedComment(i);
      } else if (char === '"') {
        string(1);
        literals.set(start, i);
      } else if (char === "'" || char === "`") {
        const literal = matchAt(char === "'" ? KOTLIN_CHAR : KOTLIN_QUOTED_NAME, text, i);
        if (!literal) throw new Unreadable();
        i += literal[0].length;
        literals.set(start, i);
      } else if (char === "$" && matchAt(KOTLIN_DOLLARS, text, i)) {
        while (text[i] === "$") i += 1;
        string(i - start);
        literals.set(start, i);
      } else if (char === "@") {
        annotations.push(i);
        i += 1;
      } else if (char === "(" || char === "[" || char === "{") {
        open(i);
        i += 1;
      } else if (char === ")" || char === "]" || char === "}") {
        if (char === "}" && embedded && stack.length === base) {
          i += 1;
          return;
        }
        close(i);
        i += 1;
      } else {
        i += 1;
      }
    }
    if (embedded) throw new Unreadable();
    end = text.length;
  };

  return { ...lex(state, () => code(false)), literals, annotations, end };
}

/** 関数と宣言の修飾語 */
export const KOTLIN_MODIFIERS =
  "public|private|protected|internal|open|final|abstract|override|suspend|inline|tailrec|operator|infix|external|expect|actual|" +
  "const|lateinit|data|sealed|enum|annotation|inner|value|companion";

/** 行の先頭にあれば、次の宣言の始まりと言える並び */
const KOTLIN_DECLARATION = new RegExp(
  `@[\\p{L}_]|(?:(?:${KOTLIN_MODIFIERS})\\s+)*(?:fun|val|var|class|interface|object|typealias)(?![\\p{L}\\p{N}_])|init\\s*\\{|constructor\\s*\\(`,
  "uy",
);

/**
 * Kotlin の関数の終わりの位置。start は名前の直後。`{ … }` は `}` の位置。
 * `= 式` は、次の宣言が始まる行か外側の閉じかっこの手前の、最後の字句の位置。読めなければ -1。
 */
export function kotlinFunctionEnd(text, start, { pairs, comments, literals, end }) {
  const commentEnds = new Map(comments);
  let last = start - 1; // 最後の字句の位置
  let expression = -1; // `=` の位置
  let newline = false;
  for (let i = start; i < text.length; i += 1) {
    if (i >= end) return -1; // 字句の読み取りが止まった所より後は、読めない
    const char = text[i];
    if (commentEnds.has(i)) {
      i = commentEnds.get(i) - 1;
      continue;
    }
    if (/\s/.test(char)) {
      newline ||= char === "\n";
      continue;
    }
    if (char === ")" || char === "]" || char === "}" || char === ";") return last;
    if (newline && last !== expression && matchAt(KOTLIN_DECLARATION, text, i)) return last;
    newline = false;
    if (literals.has(i)) {
      i = literals.get(i) - 1;
    } else if (char === "(" || char === "[" || char === "{") {
      if (!pairs.has(i)) return -1;
      if (char === "{" && expression === -1) return pairs.get(i);
      i = pairs.get(i);
    } else if (char === "=" && expression === -1) {
      expression = i;
    }
    last = i;
  }
  return last;
}

// ---- bash ----

/** 後に、コマンドが続く語 */
const BASH_BEFORE_COMMAND = new Set(["{", "if", "then", "elif", "else", "while", "until", "do", "!", "time"]);

/**
 * 返すのは { pairs, comments, end }。pairs は、丸かっこと、命令をまとめる `{ … }` だけ。
 * end は、読めた範囲の終わりか、閉じていない最初のかっこの位置。すべて読めたときは、text の長さ
 */
export function lexBash(text) {
  const state = reader(text);
  const { pairs, stack, lineComment } = state;
  const heredocs = []; // 次の改行の後から始まるヒアドキュメントの { mark, tabs }
  let i = 0;
  let end = 0;

  /** 引用符の中を、閉じる引用符まで読む。quote が `"` のときは、`$` と「`」の中も読む */
  const quoted = (quote, escapes) => {
    for (i += 1; i < text.length; ) {
      if (text[i] === quote) return void (i += 1);
      if (text[i] === "\\" && escapes) i += 2;
      else if (quote === '"' && text[i] === "$") dollar(true);
      else if (quote === '"' && text[i] === "`") quoted("`", true);
      else i += 1;
    }
    throw new Unreadable();
  };

  /** 引用符・`\`・`$` のどれかから始まる部分か、1 文字を読む。inString は、二重引用符の中の `${…}` */
  const piece = (inString = false) => {
    const char = text[i];
    if (char === "\\") i += text.startsWith("\r\n", i + 1) ? 3 : 2;
    else if (char === '"' || char === "`") quoted(char, true);
    else if (char === "'" && !inString) quoted(char, false);
    else if (char === "$") dollar(inString);
    else i += 1;
  };

  /** 計算式の、二重の丸かっこの中を読む（中の `<<` と `#` は、ヒアドキュメントとコメントではない） */
  const arithmetic = () => {
    let depth = 0;
    do {
      if (i >= text.length) throw new Unreadable();
      if (text[i] === "(") depth += 1;
      else if (text[i] === ")") depth -= 1;
      piece();
    } while (depth > 0);
  };

  const dollar = (inString) => {
    if (text.startsWith("$((", i)) {
      i += 1;
      arithmetic();
    } else if (text[i + 1] === "(") {
      i += 2;
      commands(true);
    } else if (text[i + 1] === "{") {
      i += 2;
      while (text[i] !== "}") {
        if (i >= text.length) throw new Unreadable();
        piece(inString);
      }
      i += 1;
    } else if (text[i + 1] === "'" && !inString) {
      i += 1;
      quoted("'", true);
    } else {
      i += 1;
    }
  };

  const word = () => {
    const from = i;
    while (i < text.length && !/[\s;|&()<>]/.test(text[i])) piece();
    return text.slice(from, i);
  };

  const skipHeredocs = () => {
    for (const { mark, tabs } of heredocs.splice(0)) {
      for (let found = false; !found && i < text.length; ) {
        const next = text.indexOf("\n", i);
        const line = text.slice(i, next === -1 ? text.length : next).replace(/\r$/, "");
        i = next === -1 ? text.length : next + 1;
        found = (tabs ? line.replace(/^\t+/, "") : line) === mark;
      }
    }
  };

  /** 命令の並びを読む。embedded なら、`$(` の後から対応する `)` まで */
  const commands = (embedded) => {
    const base = stack.length; // stack は、開きかっこの位置と、case の語（形の後の `)` には、開きかっこが無い）
    let first = true; // 次の語が、命令の先頭か
    while (i < text.length) {
      if (!embedded) end = i;
      const char = text[i];
      const top = stack.length > base ? stack.at(-1) : undefined;
      if (char === "\n") {
        i += 1;
        skipHeredocs();
        first = true;
      } else if (/\s/.test(char)) {
        i += 1;
      } else if (text.startsWith("\\\n", i) || text.startsWith("\\\r\n", i)) {
        i += text[i + 1] === "\r" ? 3 : 2; // 行の継続は、空白と同じ
      } else if (char === "#") {
        i = lineComment(i);
      } else if (text.startsWith("((", i)) {
        arithmetic();
        first = false;
      } else if (char === "(") {
        stack.push(i);
        i += 1;
        first = true;
      } else if (char === ")") {
        if (text[top] === "(") pairs.set(stack.pop(), i);
        else if (embedded && top === undefined) return void (i += 1);
        else if (top !== "case") throw new Unreadable();
        i += 1;
        first = true;
      } else if (/^<<(?!<)/.test(text.slice(i, i + 3))) {
        i += 2;
        const tabs = text[i] === "-";
        if (tabs) i += 1;
        while (text[i] === " " || text[i] === "\t") i += 1;
        heredocs.push({ mark: word().replace(/\\(.)|["']/g, "$1"), tabs });
      } else if (char === "<") {
        i += text.startsWith("<<<", i) ? 3 : 1;
      } else if (/[;|&>]/.test(char)) {
        i += 1;
        first = char !== ">";
      } else {
        const start = i;
        const read = word();
        if (first && read === "{") {
          stack.push(start);
        } else if (first && read === "}") {
          if (text[top] !== "{") throw new Unreadable();
          pairs.set(stack.pop(), start);
        } else if (first && read === "case") {
          stack.push("case");
        } else if (first && read === "esac" && top === "case") {
          stack.pop();
        } else if (first && read === "function") {
          while (text[i] === " " || text[i] === "\t") i += 1;
          word(); // 名前。後の `{` は、命令の先頭と同じに読む
          continue;
        }
        // case の語の後の in からは、形が始まる
        first = (first && BASH_BEFORE_COMMAND.has(read)) || (read === "in" && top === "case");
      }
    }
    if (embedded) throw new Unreadable();
    end = text.length;
  };

  const lexed = lex(state, () => commands(false));
  return { ...lexed, end: Math.min(end, ...stack.filter(Number.isInteger)) };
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
