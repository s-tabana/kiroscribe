//! 正規化した文の部分一致を探す FTS5 索引。

use rusqlite::{functions::FunctionFlags, Connection, Transaction};

pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "pad_for_trigram",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(pad_for_trigram(ctx.get_raw(0).as_str()?)),
    )
}

/// 元の行を一括で消す前に、FTS5 のテーブルとトリガーを削除する。
/// `PRAGMA secure_delete = ON` を設定した接続では、テーブルのページも 0 で上書きされる。
pub(super) fn drop_index(tx: &Transaction<'_>, table: &str) -> rusqlite::Result<()> {
    let fts = format!("{table}_fts");
    tx.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS {fts}_insert;
         DROP TRIGGER IF EXISTS {fts}_update;
         DROP TRIGGER IF EXISTS {fts}_delete;
         DROP TABLE IF EXISTS {fts};"
    ))
}

/// 正規化した文の索引と、元の行と同時に更新・削除するトリガーを作る。
/// FTS5 に保存する語と位置から、正規化した文を復元できる。
pub(super) fn create(tx: &Transaction<'_>, table: &str, columns: &[&str]) -> rusqlite::Result<()> {
    let fts = format!("{table}_fts");
    let padded = |prefix| {
        columns
            .iter()
            .map(|column| format!("pad_for_trigram({prefix}{column})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let columns = columns.join(", ");
    let new = padded("new.");
    let old = padded("old.");
    let stored = padded("");
    // FTS5 の語も、元の行の削除時に索引から消す。
    tx.execute_batch(&format!(
        "CREATE VIRTUAL TABLE {fts} USING fts5({columns}, tokenize = 'trigram case_sensitive 1', content = '', columnsize = 0);
         INSERT INTO {fts}({fts}, rank) VALUES ('secure-delete', 1);
         INSERT INTO {fts}(rowid, {columns}) SELECT rowid, {stored} FROM {table};
         CREATE TRIGGER {fts}_insert AFTER INSERT ON {table} BEGIN
             INSERT INTO {fts}(rowid, {columns}) VALUES (new.rowid, {new});
         END;
         CREATE TRIGGER {fts}_update AFTER UPDATE ON {table} BEGIN
             INSERT INTO {fts}({fts}, rowid, {columns}) VALUES ('delete', old.rowid, {old});
             INSERT INTO {fts}(rowid, {columns}) VALUES (new.rowid, {new});
         END;
         CREATE TRIGGER {fts}_delete AFTER DELETE ON {table} BEGIN
             INSERT INTO {fts}({fts}, rowid, {columns}) VALUES ('delete', old.rowid, {old});
         END;"
    ))
}

/// 文字の前後に区切りを入れ、3 文字単位の索引で 1 文字、2 文字の語も引けるようにする。
fn pad_for_trigram(text: &str) -> String {
    const SEPARATOR: char = '\u{1f}';
    let mut padded = String::with_capacity(text.len() * 2 + 1);
    padded.push(SEPARATOR);
    for ch in text.chars() {
        // FTS5 の検索式で終端と解釈される NUL は、索引内でだけ別の文字に置き換える。
        padded.push(if ch == '\0' { '\u{1e}' } else { ch });
        padded.push(SEPARATOR);
    }
    padded
}

/// 各検索語を FTS5 のフレーズとして扱い、どれかを含む行を選ぶ。
pub(super) fn query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", pad_for_trigram(term).replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}
