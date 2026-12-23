//! ブラウザの履歴とブックマークのページの保存と検索。
//!
//! 行はプロファイルと種類（履歴・ブックマーク）ごとに持つ。検索の結果は、同じ URL の行を 1 件にまとめる。

use std::collections::HashMap;

use rusqlite::{params, params_from_iter, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::{epoch_in, epoch_key, is_search_suspended, SearchIndex, EPOCHS};
use crate::error::Result;
use crate::search::browser::filter::percent_decode;
use crate::search::browser::PageEntry;
use crate::search::normalize::normalize;
use crate::search::substring;

pub(super) const SCHEMA: &str = r#"
CREATE TABLE pages (
    id          INTEGER PRIMARY KEY,
    profile     TEXT NOT NULL,
    kind        TEXT NOT NULL,
    url         TEXT NOT NULL,
    title       TEXT NOT NULL,
    folder      TEXT NOT NULL,
    last_visit  INTEGER NOT NULL,
    visits      INTEGER NOT NULL,
    norm_title  TEXT NOT NULL,
    norm_url    TEXT NOT NULL,
    norm_folder TEXT NOT NULL,
    UNIQUE (profile, kind, url)
);
CREATE INDEX pages_url ON pages(url);
"#;

/// 保存してある行の内容（題名・フォルダ・最後に見た日時・見た回数）。
type StoredPage = (String, String, i64, i64);

/// ページの行の出どころ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PageKind {
    History,
    Bookmark,
}

impl PageKind {
    pub const ALL: [PageKind; 2] = [PageKind::History, PageKind::Bookmark];

    fn as_str(self) -> &'static str {
        match self {
            PageKind::History => "history",
            PageKind::Bookmark => "bookmark",
        }
    }
}

/// 検索で見つかったページ（同じ URL の行をまとめたもの）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageHit {
    pub url: String,
    /// 題名（ブックマークの名前を優先し、どちらもなければ URL）
    pub title: String,
    /// ブックマークのフォルダの名前（なければ空）
    pub folder: String,
    /// 最後に見た日時（履歴になければ 0）
    pub last_visit: i64,
    pub matched_terms: usize,
    /// 題名に一致したか
    pub named: bool,
}

/// 検索の対象。`profiles` は選んでいるプロファイル、`hidden` は内容を更新できていない行（どちらも索引の行の値）。
pub struct PageScope<'a> {
    pub profiles: &'a [String],
    pub hidden: &'a [(String, PageKind)],
}

impl PageScope<'_> {
    /// SQL に渡す形（プロファイルの一覧と、除く「プロファイル 種類」の一覧）。
    fn json(&self) -> Result<(String, String)> {
        let hidden: Vec<String> = self
            .hidden
            .iter()
            .map(|(profile, kind)| format!("{profile} {}", kind.as_str()))
            .collect();
        Ok((
            serde_json::to_string(self.profiles)?,
            serde_json::to_string(&hidden)?,
        ))
    }
}

/// `profile` と `hidden` の条件（`?{profiles}` と `?{hidden}` に [`PageScope::json`] の値を渡す）。
fn in_scope(profiles: usize, hidden: usize) -> String {
    format!(
        "profile IN (SELECT value FROM json_each(?{profiles}))
         AND profile || ' ' || kind NOT IN (SELECT value FROM json_each(?{hidden}))"
    )
}

impl SearchIndex {
    /// プロファイルの履歴かブックマークの行を、読んだ内容に置き換える（変わった行だけを書き換える）。
    /// 消した内容を `-wal` から取り除けなければ、エラーにする（同じ呼び出しを繰り返すと、取り除き直す）。
    pub fn replace_pages(&self, profile: &str, kind: PageKind, pages: &[PageEntry]) -> Result<()> {
        #[cfg(test)]
        super::super::fault::write("replace_pages")?;
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stored: HashMap<String, (i64, StoredPage)> = tx
                .prepare(
                    "SELECT url, id, title, folder, last_visit, visits FROM pages
                     WHERE profile = ?1 AND kind = ?2",
                )?
                .query_map(params![profile, kind.as_str()], |row| {
                    Ok((
                        row.get(0)?,
                        (
                            row.get(1)?,
                            (row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?),
                        ),
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut upsert = tx.prepare(
                "INSERT INTO pages (profile, kind, url, title, folder, last_visit, visits, norm_title, norm_url, norm_folder)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(profile, kind, url) DO UPDATE SET title = excluded.title, folder = excluded.folder,
                   last_visit = excluded.last_visit, visits = excluded.visits, norm_title = excluded.norm_title,
                   norm_url = excluded.norm_url, norm_folder = excluded.norm_folder",
            )?;
            for page in pages {
                let same = stored.remove(&page.url).is_some_and(|(_, row)| {
                    row == (
                        page.title.clone(),
                        page.folder.clone(),
                        page.last_visit,
                        page.visits,
                    )
                });
                if same {
                    continue;
                }
                upsert.execute(params![
                    profile,
                    kind.as_str(),
                    page.url,
                    page.title,
                    page.folder,
                    page.last_visit,
                    page.visits,
                    normalize(&page.title),
                    normalize(&percent_decode(&page.url)),
                    normalize(&page.folder),
                ])?;
            }
            let removed: Vec<i64> = stored.values().map(|(id, _)| *id).collect();
            if !removed.is_empty() {
                Self::delete_pages(
                    &tx,
                    "id IN (SELECT value FROM json_each(?1))",
                    &serde_json::to_string(&removed)?,
                )?;
            }
        }
        tx.commit()?;
        // 前の呼び出しで取り除けなかった内容も残さないように、消した行がなくても行う
        self.truncate_wal()
    }

    fn delete_pages(tx: &Transaction<'_>, filter: &str, value: &str) -> Result<usize> {
        const BYTES: &str =
            "octet_length(norm_title) + octet_length(norm_url) + octet_length(norm_folder)";
        // ページの行は短く、同じ大きさでも行が多い。1 行ずつ消す時間は行の数で増えるので、資料より小さい大きさで統合する
        Self::delete_rows(tx, "pages", BYTES, 16 * 1024, filter, value)
    }

    /// `profiles` にないプロファイルの行をすべて消す。
    /// 消した内容を `-wal` から取り除けなければ、エラーにする（同じ呼び出しを繰り返すと、取り除き直す）。
    pub fn retain_pages(&self, profiles: &[String]) -> Result<()> {
        #[cfg(test)]
        super::super::fault::write("retain_pages")?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::delete_pages(
            &tx,
            "profile NOT IN (SELECT value FROM json_each(?1))",
            &serde_json::to_string(profiles)?,
        )?;
        tx.commit()?;
        self.truncate_wal()
    }

    /// プロファイルの行の数。
    pub fn count_pages(&self, profile: &str, kind: PageKind) -> Result<usize> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM pages WHERE profile = ?1 AND kind = ?2",
            params![profile, kind.as_str()],
            |row| row.get::<_, i64>(0),
        )? as usize)
    }

    /// その URL のページが、対象の行にあるか。
    pub fn contains_page(&self, url: &str, scope: &PageScope<'_>) -> Result<bool> {
        let (profiles, hidden) = scope.json()?;
        Ok(self.conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM pages WHERE url = ?1 AND {})",
                in_scope(2, 3)
            ),
            params![url, profiles, hidden],
            |row| row.get(0),
        )?)
    }

    /// 検索語のどれかを、題名・URL・フォルダの名前に含むページを、よく一致する順に `limit` 件まで返す。
    /// 並びは、一致した検索語の数、題名に一致したか、最後に見た日時、見た回数の順。
    /// 消去待ちの索引と、索引のファイルを消す前に開いた接続からは、何も返さない。
    pub fn search_pages(
        &self,
        terms: &[String],
        scope: &PageScope<'_>,
        limit: usize,
    ) -> Result<Vec<PageHit>> {
        // 検索を終えるまで、索引のファイルを消させない
        let epochs = EPOCHS.read().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = self.path.as_deref() {
            if epoch_in(&epochs, &epoch_key(path)) != self.epoch || is_search_suspended(path) {
                return Ok(Vec::new());
            }
        }
        let mut terms: Vec<String> = terms
            .iter()
            .map(|t| normalize(t.trim()))
            .filter(|t| !t.is_empty())
            .collect();
        terms.sort();
        terms.dedup();
        if terms.is_empty() || limit == 0 || scope.profiles.is_empty() {
            return Ok(Vec::new());
        }
        let n = terms.len();
        // 上限なし（`usize::MAX`）は、SQLite の整数の範囲にする
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let matched = (1..=n)
            .map(|i| {
                format!("MAX(instr(pages.norm_title, ?{i}) > 0 OR instr(pages.norm_url, ?{i}) > 0 OR instr(pages.norm_folder, ?{i}) > 0)")
            })
            .collect::<Vec<_>>()
            .join(" + ");
        let named = (1..=n)
            .map(|i| format!("instr(pages.norm_title, ?{i}) > 0"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!(
            "SELECT url, ({matched}) AS matched, MAX({named}) AS named
             FROM pages_fts CROSS JOIN pages ON pages.id = pages_fts.rowid
             WHERE pages_fts MATCH ?{} AND {}
             GROUP BY url
             ORDER BY matched DESC, named DESC, MAX(last_visit) DESC, SUM(visits) DESC, url
             LIMIT {limit}",
            n + 1,
            in_scope(n + 2, n + 3),
        );
        let query = substring::query(&terms);
        let (profiles, hidden) = scope.json()?;
        let values: Vec<&str> = terms
            .iter()
            .map(String::as_str)
            .chain([query.as_str(), profiles.as_str(), hidden.as_str()])
            .collect();
        let mut statement = self.conn.prepare(&sql)?;
        let found = statement
            .query_map(params_from_iter(values.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as usize,
                    row.get::<_, bool>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // ブックマークの行を先に読み、題名とフォルダの名前を選ぶ
        let mut rows = self.conn.prepare(&format!(
            "SELECT title, folder, last_visit FROM pages WHERE url = ?1 AND {}
             ORDER BY kind, last_visit DESC, profile",
            in_scope(2, 3)
        ))?;
        found
            .into_iter()
            .map(|(url, matched_terms, named)| {
                let mut hit = PageHit {
                    title: String::new(),
                    folder: String::new(),
                    last_visit: 0,
                    matched_terms,
                    named,
                    url,
                };
                let mut stored = rows.query(params![hit.url, profiles, hidden])?;
                while let Some(row) = stored.next()? {
                    let title: String = row.get(0)?;
                    let folder: String = row.get(1)?;
                    if hit.title.is_empty() {
                        hit.title = title;
                    }
                    if hit.folder.is_empty() {
                        hit.folder = folder;
                    }
                    hit.last_visit = hit.last_visit.max(row.get(2)?);
                }
                if hit.title.is_empty() {
                    hit.title = hit.url.clone();
                }
                Ok(hit)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::store::{index_files, INDEX_FILE};

    mod guards;

    fn page(url: &str, title: &str, folder: &str, last_visit: i64, visits: i64) -> PageEntry {
        PageEntry {
            url: url.into(),
            title: title.into(),
            folder: folder.into(),
            last_visit,
            visits,
        }
    }

    fn terms(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| t.to_string()).collect()
    }

    fn search(index: &SearchIndex, term: &[&str], profiles: &[&str]) -> Vec<PageHit> {
        let profiles = terms(profiles);
        index
            .search_pages(
                &terms(term),
                &PageScope {
                    profiles: &profiles,
                    hidden: &[],
                },
                8,
            )
            .unwrap()
    }

    fn urls(hits: &[PageHit]) -> Vec<&str> {
        hits.iter().map(|hit| hit.url.as_str()).collect()
    }

    // [IDX-022]
    #[test]
    fn pages_are_found_by_title_url_and_folder() {
        let index = SearchIndex::open_in_memory().unwrap();
        index
            .replace_pages(
                "chrome:Default",
                PageKind::History,
                &[
                    page("https://a.example/expense", "申請の画面", "", 10, 1),
                    page("https://b.example/%E7%B5%8C%E8%B2%BB", "手引き", "", 20, 1),
                    page("https://c.example/x", "Ｗｉｋｉ の経費", "", 5, 9),
                    page("https://d.example/", "", "", 1, 1),
                ],
            )
            .unwrap();
        index
            .replace_pages(
                "chrome:Default",
                PageKind::Bookmark,
                &[page(
                    "https://a.example/expense",
                    "経費の申請",
                    "経理 / 手順",
                    0,
                    0,
                )],
            )
            .unwrap();
        let hits = search(&index, &["経費", "wiki"], &["chrome:Default"]);
        assert_eq!(
            urls(&hits),
            [
                "https://c.example/x",
                "https://a.example/expense",
                "https://b.example/%E7%B5%8C%E8%B2%BB",
            ]
        );
        assert_eq!(
            hits[1],
            PageHit {
                url: "https://a.example/expense".into(),
                title: "経費の申請".into(),
                folder: "経理 / 手順".into(),
                last_visit: 10,
                matched_terms: 1,
                named: true,
            }
        );
        assert_eq!(
            urls(&search(&index, &["経理"], &["chrome:Default"])),
            ["https://a.example/expense"]
        );
        assert_eq!(
            search(&index, &["d.example"], &["chrome:Default"])[0].title,
            "https://d.example/",
            "題名がなければ URL"
        );
        assert!(search(&index, &["経費"], &["edge:Default"]).is_empty());
        assert!(search(&index, &["経費"], &[]).is_empty());
    }

    // [IDX-030]
    #[test]
    fn removing_a_profile_keeps_pages_of_the_other_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        let index = SearchIndex::open(&path).unwrap();
        for (profile, url, title) in [
            ("chrome:Default", "https://same.example/", "共通のページ"),
            ("edge:Default", "https://same.example/", "共通のページ"),
            ("edge:Default", "https://only.example/", "鸞のページ"),
        ] {
            let mut pages = vec![page(url, title, "", 1, 1)];
            if url == "https://only.example/" {
                pages.push(page("https://same.example/", "共通のページ", "", 1, 1));
            }
            index
                .replace_pages(profile, PageKind::History, &pages)
                .unwrap();
        }
        index.retain_pages(&terms(&["chrome:Default"])).unwrap();
        assert_eq!(
            urls(&search(
                &index,
                &["ページ"],
                &["chrome:Default", "edge:Default"]
            )),
            ["https://same.example/"]
        );
        for file in index_files(&path) {
            let bytes = std::fs::read(&file).unwrap_or_default();
            assert!(
                !bytes.windows("鸞".len()).any(|w| w == "鸞".as_bytes()),
                "消したページの内容を、ファイルに残さない: {file:?}"
            );
        }
        index.retain_pages(&[]).unwrap();
        assert_eq!(
            index
                .count_pages("chrome:Default", PageKind::History)
                .unwrap(),
            0
        );
    }

    // [IDX-022]
    #[test]
    fn replacing_pages_updates_and_removes_rows() {
        let index = SearchIndex::open_in_memory().unwrap();
        let profile = "chrome:Default";
        let history = PageKind::History;
        index
            .replace_pages(
                profile,
                history,
                &[
                    page("https://a.example/", "旧い題名", "", 1, 1),
                    page("https://b.example/", "消える", "", 1, 1),
                ],
            )
            .unwrap();
        index
            .replace_pages(
                profile,
                history,
                &[page("https://a.example/", "新しい題名", "", 2, 2)],
            )
            .unwrap();
        assert_eq!(index.count_pages(profile, history).unwrap(), 1);
        assert!(search(&index, &["旧い", "消える"], &[profile]).is_empty());
        assert_eq!(search(&index, &["新しい"], &[profile])[0].last_visit, 2);
        index.clear().unwrap();
        assert_eq!(index.count_pages(profile, history).unwrap(), 0);
        assert!(search(&index, &["新しい"], &[profile]).is_empty());
    }

    // [IDX-012]
    #[test]
    fn version_five_index_gains_the_page_table_and_keeps_documents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let index = SearchIndex::open(&path).unwrap();
            index
                .conn
                .execute_batch(
                    "INSERT INTO bindings VALUES ('/r', 'p', 'r');
                     DROP TRIGGER pages_fts_insert; DROP TRIGGER pages_fts_update;
                     DROP TRIGGER pages_fts_delete; DROP TABLE pages_fts; DROP TABLE pages;
                     PRAGMA user_version = 5;",
                )
                .unwrap();
        }
        let index = SearchIndex::open(&path).unwrap();
        assert!(index.binding(std::path::Path::new("/r")).unwrap().is_some());
        index
            .replace_pages(
                "chrome:Default",
                PageKind::History,
                &[page("https://a.example/", "経費", "", 1, 1)],
            )
            .unwrap();
        assert_eq!(search(&index, &["経費"], &["chrome:Default"]).len(), 1);
    }

    /// 前の版（版 5）は、版 6 の索引を開くと、ページの表を残したまま版を 5 に戻す。
    // [IDX-012]
    #[test]
    fn version_five_index_with_a_leftover_page_table_is_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let index = SearchIndex::open(&path).unwrap();
            index
                .replace_pages(
                    "chrome:Default",
                    PageKind::History,
                    &[page("https://a.example/", "鸞のページ", "", 1, 1)],
                )
                .unwrap();
            index
                .conn
                .execute_batch(
                    "INSERT INTO bindings VALUES ('/r', 'p', 'r'); PRAGMA user_version = 5;",
                )
                .unwrap();
        }
        let index = SearchIndex::open(&path).unwrap();
        assert!(index.binding(std::path::Path::new("/r")).unwrap().is_some());
        assert!(search(&index, &["鸞"], &["chrome:Default"]).is_empty());
        index.retain_pages(&terms(&["chrome:Default"])).unwrap();
        assert_not_in_files(&path, "鸞");
        index
            .replace_pages(
                "chrome:Default",
                PageKind::History,
                &[page("https://b.example/", "経費", "", 1, 1)],
            )
            .unwrap();
        assert_eq!(search(&index, &["経費"], &["chrome:Default"]).len(), 1);
    }

    #[track_caller]
    fn assert_not_in_files(path: &std::path::Path, marker: &str) {
        for file in index_files(path) {
            let bytes = std::fs::read(&file).unwrap_or_default();
            assert!(
                !bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
                "消した内容を、ファイルに残さない: {file:?}"
            );
        }
    }

    // [IDX-023]
    #[test]
    fn replacing_pages_leaves_no_removed_contents_in_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        let index = SearchIndex::open(&path).unwrap();
        let kept = page("https://a.example/", "ふつうの題名", "", 1, 1);
        let removed = page("https://secret.example/x", "鸞の病院の予約", "", 1, 1);
        index
            .replace_pages(
                "chrome:Default",
                PageKind::History,
                &[kept.clone(), removed],
            )
            .unwrap();
        index
            .replace_pages("chrome:Default", PageKind::History, &[kept])
            .unwrap();
        assert_not_in_files(&path, "鸞");
        assert_not_in_files(&path, "secret.example");
    }

    /// 検索の接続が読んでいて `-wal` を空にできない消去は、エラーにする。やり直すと、消し終える。
    // [IDX-023][IDX-030]
    #[test]
    fn removal_that_cannot_truncate_the_wal_fails_until_it_is_retried() {
        type Removal = fn(&SearchIndex) -> Result<()>;
        let removals: [Removal; 2] = [
            |index| index.retain_pages(&[]),
            |index| index.replace_pages("chrome:Default", PageKind::History, &[]),
        ];
        for remove in removals {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE);
            let index = SearchIndex::open(&path).unwrap();
            index
                .replace_pages(
                    "chrome:Default",
                    PageKind::History,
                    &[page("https://secret.example/x", "鸞の病院の予約", "", 1, 1)],
                )
                .unwrap();
            let reader = SearchIndex::open_existing(&path).unwrap();
            reader.conn.execute_batch("BEGIN").unwrap();
            reader
                .count_pages("chrome:Default", PageKind::History)
                .unwrap();
            assert!(remove(&index).is_err(), "読み終えるまで、消し終えない");
            reader.conn.execute_batch("COMMIT").unwrap();
            remove(&index).unwrap();
            assert_not_in_files(&path, "鸞");
        }
    }

    /// 合わせて 256 KiB を超える題名のページ。`鸞` は、消す行の目印。
    fn many_pages() -> Vec<PageEntry> {
        (0..300)
            .map(|i| {
                let title = format!("鸞{i} {}", "あ".repeat(400));
                page(&format!("https://many.example/{i}"), &title, "", 1, 1)
            })
            .collect()
    }

    fn secure_delete(index: &SearchIndex) -> i64 {
        index
            .conn
            .query_row(
                "SELECT v FROM pages_fts_config WHERE k = 'secure-delete'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// 多くのページの消去は、`secure-delete` を 0 にして消してから統合する。途中で失敗したら、行も設定も元のまま。
    // [IDX-030]
    #[test]
    fn many_pages_are_removed_by_merging_segments_and_restore_secure_delete() {
        type Removal = fn(&SearchIndex) -> Result<()>;
        let removals: [Removal; 2] = [
            |index| index.retain_pages(&["edge:Default".to_string()]),
            |index| index.replace_pages("chrome:Default", PageKind::History, &[]),
        ];
        for remove in removals {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE);
            let index = SearchIndex::open(&path).unwrap();
            index
                .replace_pages("chrome:Default", PageKind::History, &many_pages())
                .unwrap();
            index
                .replace_pages(
                    "edge:Default",
                    PageKind::History,
                    &[page("https://kept.example/", "残るページ", "", 1, 1)],
                )
                .unwrap();
            index
                .conn
                .execute_batch(
                    "CREATE TRIGGER fail_delete AFTER DELETE ON pages
                     WHEN old.url = 'https://many.example/299'
                       AND (SELECT v FROM pages_fts_config WHERE k = 'secure-delete') = 0 BEGIN
                         SELECT RAISE(ABORT, 'injected');
                     END;",
                )
                .unwrap();
            let error = remove(&index).unwrap_err();
            assert!(error.to_string().contains("injected"), "{error}");
            assert_eq!(secure_delete(&index), 1);
            assert_eq!(
                index
                    .count_pages("chrome:Default", PageKind::History)
                    .unwrap(),
                300
            );
            index
                .conn
                .execute_batch("DROP TRIGGER fail_delete;")
                .unwrap();
            remove(&index).unwrap();
            assert_eq!(secure_delete(&index), 1);
            assert_not_in_files(&path, "鸞");
            assert_eq!(
                search(&index, &["残る"], &["edge:Default", "chrome:Default"]).len(),
                1
            );
            assert!(search(&index, &["鸞"], &["chrome:Default"]).is_empty());
        }
    }
}
