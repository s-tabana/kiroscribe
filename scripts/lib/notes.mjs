// Markdown の字下げと行末の空白を変えず、前後の空行だけを除く。
export function trimBlankLines(lines) {
  const first = lines.findIndex((line) => line.trim());
  if (first < 0) return "";
  return lines.slice(first, lines.findLastIndex((line) => line.trim()) + 1).join("\n");
}
