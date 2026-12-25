// ジョブの Summary に書く Markdown の道具。

/** ジョブの Summary の、1 つのステップが書ける大きさの上限（バイト） */
export const SUMMARY_LIMIT = 1024 * 1024;

const ENTITIES = { "&": "&amp;", "<": "&lt;", ">": "&gt;", "@": "&#64;" };

/** 記号をそのまま表示する文にする（表の 1 つのセルにも書ける） */
export const escapeMarkdown = (text) =>
  String(text)
    .replace(/[\r\n]+/g, " ")
    .replace(/[\\`*_~$[\]|]|[&<>@]/g, (char) => ENTITIES[char] ?? `\\${char}`);
