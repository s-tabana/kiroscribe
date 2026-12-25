//! 資料の候補: 探し先（指定したフォルダ・過去のノート・ブラウザの履歴とブックマーク）を同時に探して上位 8 件を選び、
//! AI に送る形を作る。

use std::collections::hash_map::{Entry, HashMap};
use std::path::Path;

use chrono::{Datelike, Duration as Days, Local, NaiveDate, TimeZone};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::search::normalize::normalize;
use crate::search::store::{Hit, NoteHit};
use crate::search::url::{is_display_url, strip_display_queries};
use crate::search::{Indexer, PageHit, SearchFolder};

/// 候補の上限。
pub const MAX_CANDIDATES: usize = 8;

/// 抜粋の上限（文字）。
const EXCERPT_CHARS: usize = 600;

/// 時期の手がかり（判定が返すもの）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Period {
    /// 前回
    Previous,
    /// 先週
    LastWeek,
    /// 先月
    LastMonth,
}

impl Period {
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "前回" => Some(Period::Previous),
            "先週" => Some(Period::LastWeek),
            "先月" => Some(Period::LastMonth),
            _ => None,
        }
    }
}

/// 探し先の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceKind {
    /// 指定したフォルダ
    Folder,
    /// Kiroscribe の過去のノート
    Note,
    /// Chrome と Edge の履歴とブックマーク
    Browser,
}

/// 資料の候補 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub kind: SourceKind,
    pub title: String,
    /// 保存して、画面の表示・コピー・開くに使う場所（ファイルのパス、ノートの題名と作成日時、またはページの URL）
    pub location: String,
    /// AI に送る場所（資料を特定できる最小の形）
    pub send_location: String,
    /// 一致した部分の前後（名前だけで探した資料・題名だけに一致したノートにはない）
    pub excerpt: Option<String>,
    /// AI に送る抜粋（本文の中で見つけた URL のクエリとフラグメントを除いてある。None なら `excerpt` から作る）
    pub sent_excerpt: Option<String>,
    /// 過去のノートの、一致した部分の種類（「メモ」「議事録」「文字起こし」）
    pub part: Option<&'static str>,
    /// 「中身を送らない」にしたフォルダの資料（抜粋を AI に送らない）
    pub no_content: bool,
    /// ファイルのパス（指定したフォルダの資料）
    pub path: Option<String>,
    /// ノートの ID（過去のノート）
    pub note_id: Option<String>,
}

impl Candidate {
    /// AI に送る抜粋（「中身を送らない」なら送らない。中の URL は整える）。
    pub fn send_excerpt(&self) -> Option<String> {
        if self.no_content {
            return None;
        }
        self.sent_excerpt
            .as_deref()
            .or(self.excerpt.as_deref())
            .map(strip_url_queries)
    }

    /// AI に送る題名（中の URL は整える）。題名のないページは、題名が URL なので、送る場所と同じにする。
    pub fn send_title(&self) -> String {
        if self.kind == SourceKind::Browser {
            return page_sent_title(&self.title, &self.location)
                .unwrap_or_else(|| self.send_place());
        }
        strip_url_queries(&self.title)
    }

    /// AI に送る場所（資料を特定できる最小の形。中の URL は整える）。
    pub fn send_place(&self) -> String {
        strip_url_queries(&self.send_location)
    }
}

/// 録音中のノート（探す対象から除き、時期の手がかりの基準にする）。
#[derive(Debug, Clone)]
pub struct CurrentNote {
    pub id: String,
    pub title: String,
    pub created_at: i64,
}

/// URL のクエリ（「?」から後ろ）とフラグメント（「#」から後ろ）を除く。文の中の URL もすべて整える
/// （英字の大文字と小文字、全角と半角は区別しない）。
pub fn strip_url_queries(text: &str) -> String {
    crate::search::url::strip_queries(text)
}

/// AI に送るローカルのフォルダの資料の場所: 追加したフォルダの名前と、そこからの相対のパス。
pub fn folder_send_location(folder: &Path, path: &Path) -> String {
    let name = folder
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let relative = path.strip_prefix(folder).unwrap_or(path);
    let mut parts = vec![name];
    parts.extend(
        relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string()),
    );
    parts.retain(|p| !p.is_empty());
    parts.join(std::path::MAIN_SEPARATOR_STR)
}

const WEEKDAYS: [&str; 7] = ["月", "火", "水", "木", "金", "土", "日"];

/// 作成日時の表示（「2026年11月20日（金） 15:04」。画面のノートの上部と同じ形）。
pub fn note_date_label(created_at: i64) -> String {
    match Local.timestamp_millis_opt(created_at).single() {
        Some(at) => format!(
            "{}年{}月{}日（{}） {}",
            at.year(),
            at.month(),
            at.day(),
            WEEKDAYS[at.weekday().num_days_from_monday() as usize],
            at.format("%H:%M")
        ),
        None => String::new(),
    }
}

/// 過去のノートの場所（「ノート「<題名>」 <作成日時>」）。
pub fn note_location(title: &str, created_at: i64) -> String {
    let title = if title.trim().is_empty() {
        "無題"
    } else {
        title.trim()
    };
    format!("ノート「{title}」 {}", note_date_label(created_at))
}

/// AI に送るページの URL: クエリとフラグメントを除く。
fn page_send_location(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.into()
        }
        Err(_) => strip_url_queries(url),
    }
}

/// AI に送るページの題名（中の URL は整える）。題名が URL か、URL の表示の形のページは None。
pub(super) fn page_sent_title(title: &str, url: &str) -> Option<String> {
    (title != url && !is_display_url(title, url))
        .then(|| strip_display_queries(&strip_url_queries(title), url))
}

/// 題名と URL（題名が URL なら URL だけ）に、`folder` があればフォルダの名前を足した抜粋。
fn page_excerpt(title: Option<&str>, url: &str, folder: &str) -> String {
    let mut lines: Vec<String> = title.into_iter().map(str::to_string).collect();
    lines.push(url.to_string());
    if !folder.is_empty() {
        lines.push(format!("フォルダ: {folder}"));
    }
    lines.join("\n").chars().take(EXCERPT_CHARS).collect()
}

/// ブラウザのページの候補。AI に送る抜粋は、題名と、クエリとフラグメントを除いた URL だけにする
/// （ブックマークのフォルダの名前は送らない）。
fn page_candidate(hit: PageHit) -> Candidate {
    let send_location = page_send_location(&hit.url);
    let title = (hit.title != hit.url).then_some(hit.title.as_str());
    let sent_title = page_sent_title(&hit.title, &hit.url);
    Candidate {
        kind: SourceKind::Browser,
        excerpt: Some(page_excerpt(title, &hit.url, &hit.folder)),
        sent_excerpt: Some(page_excerpt(sent_title.as_deref(), &send_location, "")),
        send_location,
        location: hit.url,
        title: hit.title,
        part: None,
        no_content: false,
        path: None,
        note_id: None,
    }
}

/// 記号と空白を除いて正規化した文字列（題名の似かたを比べるため）。
fn plain(text: &str) -> Vec<char> {
    normalize(text)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// 2 文字ずつの重なり（Dice 係数）。議事録の色分け（MIN-012）と同じ。
pub fn title_similarity(a: &str, b: &str) -> f64 {
    let grams = |chars: &[char]| -> std::collections::HashSet<(char, char)> {
        let mut set: std::collections::HashSet<(char, char)> =
            chars.windows(2).map(|w| (w[0], w[1])).collect();
        if chars.len() == 1 {
            set.insert((chars[0], '\0'));
        }
        set
    };
    let (ga, gb) = (grams(&plain(a)), grams(&plain(b)));
    if ga.is_empty() || gb.is_empty() {
        return 0.0;
    }
    let shared = ga.intersection(&gb).count();
    2.0 * shared as f64 / (ga.len() + gb.len()) as f64
}

/// 期間（その日の 0 時から、終わりの日の 0 時まで。ミリ秒）。
fn day_range(from: NaiveDate, to: NaiveDate) -> (i64, i64) {
    let ms = |day: NaiveDate| {
        Local
            .from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map(|t| t.timestamp_millis())
            .unwrap_or(0)
    };
    (ms(from), ms(to))
}

/// 「先週」（月曜から始まる前の週）と「先月」（前の月）の期間。
pub fn period_range(period: Period, now: i64) -> Option<(i64, i64)> {
    let today = Local.timestamp_millis_opt(now).single()?.date_naive();
    match period {
        Period::Previous => None,
        Period::LastWeek => {
            let this_monday = today - Days::days(today.weekday().num_days_from_monday() as i64);
            Some(day_range(this_monday - Days::days(7), this_monday))
        }
        Period::LastMonth => {
            let first = today.with_day(1)?;
            let previous = (first - Days::days(1)).with_day(1)?;
            Some(day_range(previous, first))
        }
    }
}

/// 時期の手がかりでノートを上げる段（大きいほど上）。
fn note_tier(hit: &NoteHit, period: Option<Period>, current: Option<&CurrentNote>, now: i64) -> u8 {
    match period {
        Some(Period::Previous) => {
            let Some(current) = current else { return 0 };
            if hit.created_at >= current.created_at {
                return 0;
            }
            if title_similarity(&hit.title, &current.title) >= 0.5 {
                2
            } else {
                1
            }
        }
        Some(p) => match period_range(p, now) {
            Some((from, to)) if hit.created_at >= from && hit.created_at < to => 1,
            _ => 0,
        },
        None => 0,
    }
}

/// 候補の並びの鍵（大きいほど上）: 時期の手がかりで上げる段、「前回」で上げたノートの作成日時、
/// 一致した検索語の数、題名やファイル名に一致したか、新しさ。
pub type RankKey = (u8, i64, usize, bool, i64);

/// 過去のノートの並びの鍵。「前回」で上げたノートは、同じ段の中を新しい順にする（IDX-018）。
pub fn note_key(
    hit: &NoteHit,
    period: Option<Period>,
    current: Option<&CurrentNote>,
    now: i64,
) -> RankKey {
    let tier = note_tier(hit, period, current, now);
    let previous = if tier > 0 && period == Some(Period::Previous) {
        hit.created_at
    } else {
        0
    };
    (
        tier,
        previous,
        hit.matched_terms,
        hit.in_title,
        hit.created_at,
    )
}

/// 検索語で、オンにしてある探し先を同時に探し、上位 8 件までの候補にする。
/// 過去のノートは、時期の手がかりで並べてから件数を絞る（上げるノートを、一致した語の数で落とさないように）。
/// `folders` は、いま保存してある探すフォルダの一覧（外したフォルダの資料は、索引に残っていても候補にしない）。
pub fn search(
    indexer: &Indexer,
    terms: &[String],
    period: Option<Period>,
    folders: &[SearchFolder],
    current: Option<&CurrentNote>,
    now: i64,
) -> Vec<Candidate> {
    let exclude = current.map(|note| note.id.as_str());
    let (hits, note_hits) = indexer.search_by(terms, exclude, MAX_CANDIDATES, |hit| {
        note_key(hit, period, current, now)
    });
    // ページは、まとめた後に件数を絞るので、一致したものをすべて取り出す
    let page_hits = indexer.search_pages(terms, usize::MAX);
    merge(hits, note_hits, page_hits, folders, period, current, now)
}

/// フォルダ・過去のノート・ブラウザのページの検索結果を合わせ、上位 8 件までの候補にする（並びは [`RankKey`]）。
/// フォルダの資料は、いまの一覧 `folders` にあるフォルダのものだけを使い、そのフォルダの「中身を送らない」に従う
/// （外したフォルダの行が索引から消える前に探しても、候補にしない）。
pub fn merge(
    hits: Vec<Hit>,
    note_hits: Vec<NoteHit>,
    page_hits: Vec<PageHit>,
    folders: &[SearchFolder],
    period: Option<Period>,
    current: Option<&CurrentNote>,
    now: i64,
) -> Vec<Candidate> {
    struct Ranked {
        key: RankKey,
        candidate: Candidate,
    }
    let mut ranked: Vec<Ranked> = Vec::new();
    for hit in hits {
        let Some(folder) = folders.iter().find(|f| Path::new(&f.path) == hit.folder) else {
            continue;
        };
        let location = hit.path.to_string_lossy().to_string();
        ranked.push(Ranked {
            key: (0, 0, hit.matched_terms, hit.named, hit.modified),
            candidate: Candidate {
                kind: SourceKind::Folder,
                title: hit.title.clone(),
                send_location: folder_send_location(&hit.folder, &hit.path),
                location: location.clone(),
                excerpt: hit.excerpt.clone(),
                sent_excerpt: hit.send_excerpt.clone(),
                part: None,
                no_content: folder.no_content,
                path: Some(location),
                note_id: None,
            },
        });
    }
    for hit in note_hits {
        if current.is_some_and(|note| note.id == hit.note_id) {
            continue;
        }
        let key = note_key(&hit, period, current, now);
        let location = note_location(&hit.title, hit.created_at);
        ranked.push(Ranked {
            key,
            candidate: Candidate {
                kind: SourceKind::Note,
                title: if hit.title.trim().is_empty() {
                    "無題".into()
                } else {
                    hit.title.clone()
                },
                send_location: location.clone(),
                location,
                excerpt: hit.excerpt.as_ref().map(|(_, text)| text.clone()),
                sent_excerpt: hit.send_excerpt.clone(),
                part: hit.excerpt.as_ref().map(|(part, _)| part.label()),
                no_content: false,
                path: None,
                note_id: Some(hit.note_id.clone()),
            },
        });
    }
    // 送る題名と送る URL が同じページは、最後に見た日時が最も新しい 1 件にまとめる
    let mut pages: Vec<Ranked> = Vec::new();
    let mut sent: HashMap<(String, String), usize> = HashMap::new();
    for hit in page_hits {
        let last_visit = hit.last_visit;
        let key = (0, 0, hit.matched_terms, hit.named, last_visit);
        let candidate = page_candidate(hit);
        match sent.entry((candidate.send_title(), candidate.send_place())) {
            Entry::Occupied(at) => {
                let page = &mut pages[*at.get()];
                if last_visit > page.key.4 {
                    page.candidate = candidate;
                }
                // 並びは、まとめたページの中で最もよい一致を使う
                page.key.2 = page.key.2.max(key.2);
                page.key.3 = page.key.3.max(key.3);
                page.key.4 = page.key.4.max(key.4);
            }
            Entry::Vacant(at) => {
                at.insert(pages.len());
                pages.push(Ranked { key, candidate });
            }
        }
    }
    ranked.extend(pages);
    // 並べ替えは安定なので、同じ順位どうしは、探し先ごとの並びのまま
    ranked.sort_by(|a, b| b.key.cmp(&a.key));
    ranked
        .into_iter()
        .take(MAX_CANDIDATES)
        .map(|r| r.candidate)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ms(y: i32, m: u32, d: u32, h: u32) -> i64 {
        Local
            .with_ymd_and_hms(y, m, d, h, 0, 0)
            .unwrap()
            .timestamp_millis()
    }

    fn note_hit(id: &str, title: &str, created_at: i64, matched: usize) -> NoteHit {
        NoteHit {
            note_id: id.into(),
            title: title.into(),
            created_at,
            excerpt: Some((
                crate::search::store::NotePart::Minutes,
                format!("{title}の議事録"),
            )),
            send_excerpt: None,
            matched_terms: matched,
            in_title: false,
        }
    }

    fn folder_hit(path: &str, matched: usize) -> Hit {
        Hit {
            path: PathBuf::from(path),
            folder: PathBuf::from("/home/u/共有資料"),
            title: "経費精算".into(),
            file_name: "経費精算.docx".into(),
            excerpt: Some("申請は https://wiki.example.com/page?id=1&token=x#top を見る".into()),
            send_excerpt: Some("申請は https://wiki.example.com/page を見る".into()),
            modified: 1,
            matched_terms: matched,
            named: false,
        }
    }

    // [CMP-043][CMP-082]
    #[test]
    fn send_forms_drop_full_paths_and_url_queries() {
        let folder = Path::new("/home/tabana/共有資料");
        let sep = std::path::MAIN_SEPARATOR_STR;
        assert_eq!(
            folder_send_location(folder, &folder.join("経理").join("経費精算.docx")),
            format!("共有資料{sep}経理{sep}経費精算.docx")
        );
        assert_eq!(
            strip_url_queries(
                "見て https://a.example.com/x?y=1#z と HTTP://b.example.com/p#frag。"
            ),
            "見て https://a.example.com/x と HTTP://b.example.com/p"
        );
        assert_eq!(strip_url_queries("URL なし"), "URL なし");

        let candidates = merge(
            vec![folder_hit("/home/u/共有資料/経理/経費精算.docx", 1)],
            vec![],
            vec![],
            &listed(false),
            None,
            None,
            0,
        );
        let c = &candidates[0];
        assert!(
            !c.send_location.contains("/home/u"),
            "フルパスは送らない: {}",
            c.send_location
        );
        assert_eq!(
            c.location, "/home/u/共有資料/経理/経費精算.docx",
            "画面の表示・開くには保存した場所を使う"
        );
        assert_eq!(
            c.send_excerpt().unwrap(),
            "申請は https://wiki.example.com/page を見る"
        );
        assert!(
            c.excerpt.as_ref().unwrap().contains("token=x"),
            "保存する抜粋はそのまま"
        );
    }

    fn listed(no_content: bool) -> Vec<SearchFolder> {
        vec![SearchFolder {
            path: "/home/u/共有資料".into(),
            no_content,
            place: None,
        }]
    }

    // [CMP-064][IDX-034][CMP-056]
    #[test]
    fn no_content_folders_send_no_excerpt() {
        let candidates = merge(
            vec![folder_hit("/home/u/共有資料/a.docx", 1)],
            vec![],
            vec![],
            &listed(true),
            None,
            None,
            0,
        );
        assert!(candidates[0].no_content);
        assert_eq!(candidates[0].send_excerpt(), None);
        assert!(candidates[0].excerpt.is_some(), "画面には抜粋を出す");
    }

    /// 外したフォルダの資料は、索引から消える前に探しても候補にしない（「中身を送らない」だったかを確かめられない）。
    // [CMP-012][IDX-010][IDX-034]
    #[test]
    fn folders_no_longer_listed_are_not_candidates() {
        let candidates = merge(
            vec![folder_hit("/home/u/共有資料/a.docx", 1)],
            vec![],
            vec![],
            &[],
            None,
            None,
            0,
        );
        assert!(candidates.is_empty());
        let other = vec![SearchFolder {
            path: "/home/u/別".into(),
            no_content: false,
            place: None,
        }];
        assert!(merge(
            vec![folder_hit("/home/u/共有資料/a.docx", 1)],
            vec![],
            vec![],
            &other,
            None,
            None,
            0
        )
        .is_empty());
    }

    /// 送るのは、抜粋の元の本文で URL を見つけて整えたもの。題名と場所の中の URL も整える。
    // [CMP-079]
    #[test]
    fn every_field_to_send_drops_url_queries() {
        let mut hit = note_hit("n", "https://Docs.example.com/d?usp=sharing の確認", 1, 1);
        hit.excerpt = Some((
            crate::search::store::NotePart::Memo,
            "ken=abc https://x.example.com/y".into(),
        ));
        hit.send_excerpt = Some("https://x.example.com/y".into());
        let c = &merge(vec![], vec![hit], vec![], &[], None, None, 0)[0];
        assert_eq!(
            c.send_excerpt().as_deref(),
            Some("https://x.example.com/y"),
            "切れた URL の残りも送らない"
        );
        assert_eq!(c.send_title(), "https://Docs.example.com/d の確認");
        assert!(
            !c.send_place().contains("usp=sharing"),
            "{}",
            c.send_place()
        );
    }

    // [CMP-012][CMP-063]
    #[test]
    fn merges_sources_into_the_top_eight() {
        let hits: Vec<Hit> = (0..6)
            .map(|i| folder_hit(&format!("/home/u/共有資料/{i}.docx"), 1))
            .collect();
        let notes: Vec<NoteHit> = (0..6)
            .map(|i| note_hit(&format!("n{i}"), "定例", i, if i == 5 { 2 } else { 1 }))
            .collect();
        let candidates = merge(hits, notes, vec![], &listed(false), None, None, 0);
        assert_eq!(candidates.len(), MAX_CANDIDATES);
        assert_eq!(
            candidates[0].note_id.as_deref(),
            Some("n5"),
            "一致した検索語の多いものが上"
        );
        assert!(
            candidates.iter().any(|c| c.kind == SourceKind::Folder)
                && candidates.iter().any(|c| c.kind == SourceKind::Note)
        );
        let note = candidates
            .iter()
            .find(|c| c.kind == SourceKind::Note)
            .unwrap();
        assert_eq!(note.part, Some("議事録"));
        assert!(
            note.location.starts_with("ノート「定例」 "),
            "{}",
            note.location
        );
    }

    // [IDX-018]
    #[test]
    fn previous_meeting_prefers_earlier_notes_with_a_similar_title() {
        let current = CurrentNote {
            id: "now".into(),
            title: "週次定例（11月27日）".into(),
            created_at: ms(2026, 11, 27, 10),
        };
        let notes = vec![
            note_hit("later", "週次定例（12月）", ms(2026, 11, 28, 10), 1),
            note_hit("other", "採用面談", ms(2026, 11, 26, 10), 1),
            note_hit("similar", "週次定例（11月20日）", ms(2026, 11, 20, 10), 1),
            note_hit("older", "予算", ms(2026, 11, 1, 10), 1),
        ];
        let ids: Vec<String> = merge(
            vec![],
            notes,
            vec![],
            &[],
            Some(Period::Previous),
            Some(&current),
            ms(2026, 11, 27, 11),
        )
        .into_iter()
        .map(|c| c.note_id.unwrap())
        .collect();
        assert_eq!(ids, ["similar", "other", "older", "later"]);
        assert!(title_similarity("週次定例（11月27日）", "週次定例（11月20日）") >= 0.5);
        assert!(title_similarity("週次定例", "採用面談") < 0.5);

        // 「前回」で上げたノートは、同じ段の中を、一致した語の数ではなく新しい順にする
        let notes = vec![
            note_hit("old-many", "採用面談", ms(2026, 11, 1, 10), 3),
            note_hit("new-few", "予算", ms(2026, 11, 26, 10), 1),
        ];
        let ids: Vec<String> = merge(
            vec![],
            notes,
            vec![],
            &[],
            Some(Period::Previous),
            Some(&current),
            ms(2026, 11, 27, 11),
        )
        .into_iter()
        .map(|c| c.note_id.unwrap())
        .collect();
        assert_eq!(ids, ["new-few", "old-many"]);
    }

    // [IDX-018]
    #[test]
    fn last_week_and_last_month_prefer_notes_in_that_period() {
        // 2026-11-27 は金曜日。先週は 11/16（月）〜 11/22（日）、先月は 10 月
        let now = ms(2026, 11, 27, 12);
        assert_eq!(
            period_range(Period::LastWeek, now),
            Some((ms(2026, 11, 16, 0), ms(2026, 11, 23, 0)))
        );
        assert_eq!(
            period_range(Period::LastMonth, now),
            Some((ms(2026, 10, 1, 0), ms(2026, 11, 1, 0)))
        );
        let notes = || {
            vec![
                note_hit("this-week", "a", ms(2026, 11, 24, 10), 1),
                note_hit("last-week", "b", ms(2026, 11, 18, 10), 1),
                note_hit("last-month", "c", ms(2026, 10, 15, 10), 1),
            ]
        };
        let first = |period| {
            merge(vec![], notes(), vec![], &[], Some(period), None, now)[0]
                .note_id
                .clone()
                .unwrap()
        };
        assert_eq!(first(Period::LastWeek), "last-week");
        assert_eq!(first(Period::LastMonth), "last-month");
        assert_eq!(
            merge(vec![], notes(), vec![], &[], None, None, now)[0]
                .note_id
                .as_deref(),
            Some("this-week"),
            "手がかりがなければ新しい順"
        );
    }

    // [IDX-019]
    #[test]
    fn note_date_label_matches_the_note_header() {
        assert_eq!(
            note_date_label(ms(2026, 11, 20, 15) + 4 * 60_000),
            "2026年11月20日（金） 15:04"
        );
        assert_eq!(
            note_location("", ms(2026, 11, 20, 15)),
            "ノート「無題」 2026年11月20日（金） 15:00"
        );
    }

    fn page_hit(url: &str, title: &str, folder: &str, matched: usize, last_visit: i64) -> PageHit {
        PageHit {
            url: url.into(),
            title: title.into(),
            folder: folder.into(),
            last_visit,
            matched_terms: matched,
            named: false,
        }
    }

    /// 判定と選択の要求の本文は、「PC の外に送るもの」の表の項目だけでできている。
    /// 過去のノートは題名・作成日時と、一致した部分の種類を添えた抜粋、ブラウザのページは題名と URL を送る。
    // [CMP-056][CMP-057]
    #[test]
    fn requests_carry_only_the_listed_fields() {
        use crate::transcript::Speaker;
        let judge = crate::companion::ai::judge_user_message(&crate::companion::ai::JudgeInput {
            note_title: "週次定例".into(),
            speaker: Speaker::Them,
            text: "経費の上限はどこ？".into(),
            previous: vec![(Speaker::Me, "次の議題です".into())],
        });
        assert_eq!(
            judge,
            "ノートの題名: 週次定例\n直前の発言（古い順）:\n- 自分: 次の議題です\n判定する発言: 相手: 経費の上限はどこ？"
        );

        let candidates = merge(
            vec![],
            vec![note_hit("note-id", "定例", ms(2026, 11, 20, 15), 2)],
            vec![page_hit(
                "https://wiki.example.com/expense?id=EXAMPLE#top",
                "経費の申請",
                "経理",
                1,
                1,
            )],
            &[],
            None,
            None,
            0,
        );
        let select = crate::companion::ai::select_user_message(
            "経費の上限はどこ？",
            "経費の上限",
            &candidates,
        );
        assert_eq!(
            select,
            "発言: 経費の上限はどこ？\n探すもの: 経費の上限\n候補:\n\
             [1] 題名: 定例\n探し先: Kiroscribe の過去のノート\n\
             場所: ノート「定例」 2026年11月20日（金） 15:00\n抜粋（議事録）: 定例の議事録\n\
             [2] 題名: 経費の申請\n探し先: ブラウザ（wiki.example.com）\n\
             場所: https://wiki.example.com/expense\n\
             抜粋: 経費の申請\nhttps://wiki.example.com/expense\n"
        );
    }

    // [IDX-024][CMP-079][CMP-082][CMP-056][CMP-057]
    #[test]
    fn browser_pages_send_only_the_title_and_the_url_without_query_and_fragment() {
        let url = "http://wiki.example.com/docs(1)/expense?id=EXAMPLE";
        let candidates = merge(
            vec![],
            vec![],
            vec![
                page_hit(
                    url,
                    "経費の申請 https://a.example.com/x?y=EXAMPLE",
                    "経理 / 申請",
                    1,
                    2,
                ),
                page_hit(
                    "https://b.example.com/p?q=EXAMPLE",
                    "https://b.example.com/p?q=EXAMPLE",
                    "",
                    1,
                    1,
                ),
            ],
            &[],
            None,
            None,
            0,
        );
        let [page, untitled] = candidates.as_slice() else {
            panic!("{candidates:?}");
        };
        assert_eq!(page.kind, SourceKind::Browser);
        assert_eq!(
            page.location, url,
            "画面の表示・開くには保存した URL を使う"
        );
        assert_eq!(page.send_place(), "http://wiki.example.com/docs(1)/expense");
        assert_eq!(
            page.excerpt.as_deref(),
            Some(
                format!(
                    "経費の申請 https://a.example.com/x?y=EXAMPLE\n{url}\nフォルダ: 経理 / 申請"
                )
                .as_str()
            )
        );
        assert_eq!(
            page.send_excerpt().as_deref(),
            Some("経費の申請 https://a.example.com/x\nhttp://wiki.example.com/docs(1)/expense")
        );
        assert_eq!(
            untitled.excerpt.as_deref(),
            Some(untitled.location.as_str())
        );
        assert_eq!(untitled.send_title(), "https://b.example.com/p");
        assert_eq!(
            untitled.send_excerpt().as_deref(),
            Some("https://b.example.com/p")
        );

        let message =
            crate::companion::ai::select_user_message("経費の申請はどこ？", "申請", &candidates);
        assert!(
            message.contains("探し先: ブラウザ（wiki.example.com）"),
            "{message}"
        );
        assert!(!message.contains("EXAMPLE"), "{message}");
        assert!(!message.contains("経理 / 申請"), "{message}");
    }

    // [CMP-012][CMP-063][IDX-024]
    #[test]
    fn browser_pages_rank_with_the_other_sources_and_keep_excerpts_short() {
        let long = "長".repeat(700);
        let candidates = merge(
            vec![folder_hit("/home/u/共有資料/経費精算.docx", 2)],
            vec![note_hit("n", "定例", 10, 1)],
            vec![page_hit("https://c.example.com/", &long, "", 3, 0)],
            &listed(false),
            None,
            None,
            0,
        );
        let kinds: Vec<SourceKind> = candidates.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [SourceKind::Browser, SourceKind::Folder, SourceKind::Note]
        );
        assert_eq!(candidates[0].excerpt.as_ref().unwrap().chars().count(), 600);
        assert_eq!(candidates[0].send_excerpt().unwrap().chars().count(), 600);
    }

    /// ブラウザは、題名のないページの題名を、スキームや `www.` を省いた URL にする。
    // [IDX-024][CMP-079][CMP-082]
    #[test]
    fn page_titles_shaped_like_the_url_are_not_sent() {
        for (url, title) in [
            (
                "https://wiki.example.com/expense?id=EXAMPLE#top",
                "wiki.example.com/expense?id=EXAMPLE#top",
            ),
            (
                "https://www.example.com/find?q=%E6%9D%B1%E4%BA%AC%20EXAMPLE",
                "example.com/find?q=東京 EXAMPLE",
            ),
            (
                "https://b.example.com/find?q=x%20EXAMPLE",
                "https://b.example.com/find?q=x EXAMPLE",
            ),
            (
                "https://c.example.com/find?q=EXAMPLE",
                "https://c.example.com/find/?q=EXAMPLE",
            ),
            (
                "https://xn--wgv71a119e.jp/find?q=a%20EXAMPLE",
                "日本語.jp/find?q=a EXAMPLE",
            ),
            (
                "https://xn--wgv71a119e.jp/find?q=a%20EXAMPLE",
                "xn--wgv71a119e.jp/find?q=a EXAMPLE",
            ),
            (
                "http://intranet.example.com:8080/find?q=a%20EXAMPLE",
                "intranet.example.com:8080/find?q=a EXAMPLE",
            ),
            (
                "http://intranet.example.com:8080/?q=EXAMPLE",
                "Intranet.Example.com:8080?q=EXAMPLE",
            ),
            // リダイレクトの転送先の URL が、ホスト名の違う転送元の題名になる
            (
                "https://sso.example.net/start",
                "wiki.example.com/expense?id=a EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "https://wiki.example.com/expense?q=a EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "wiki.example.com/expense#id=EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "intranet/expense?id=EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "localhost:3000/x?id=a EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "wiki.example.com:8443/x?id=a EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "日本語.jp/find?q=a EXAMPLE",
            ),
            ("https://sso.example.net/start", "社内/検索?q=a EXAMPLE"),
            (
                "https://a.jp/find#x%20EXAMPLE",
                "https://a.jp/find#x EXAMPLE",
            ),
            (
                "https://sso.example.net/start",
                "other.example.org/My App/cb#access_token=EXAMPLE",
            ),
            // URL の形の題名は、「#」だけでも URL を送る
            ("https://sso.example.net/start", "github.com/org/repo#1"),
        ] {
            let candidates = merge(
                vec![],
                vec![],
                vec![page_hit(url, title, "", 1, 0)],
                &[],
                None,
                None,
                0,
            );
            let page = &candidates[0];
            assert_eq!(page.title, title, "画面の表示は、保存した題名のまま");
            assert_eq!(
                page.excerpt.as_deref(),
                Some(format!("{title}\n{url}").as_str())
            );
            assert_eq!(page.send_title(), page.send_place(), "{title}");
            assert_eq!(page.send_excerpt(), Some(page.send_place()), "{title}");
            let message = crate::companion::ai::select_user_message("どこ？", "資料", &candidates);
            assert!(!message.contains("EXAMPLE"), "{message}");
        }
    }

    // [IDX-024][CMP-079]
    #[test]
    fn page_titles_keep_their_words_and_drop_queries_of_the_same_host() {
        let sent = |url: &str, title: &str| {
            let candidates = merge(
                vec![],
                vec![],
                vec![page_hit(url, title, "", 1, 0)],
                &[],
                None,
                None,
                0,
            );
            let title = candidates[0].send_title();
            assert_eq!(
                candidates[0].send_excerpt(),
                Some(format!("{title}\n{}", candidates[0].send_place())),
                "抜粋の題名も同じ形にする"
            );
            title
        };
        let url = "https://example.com/help";
        for title in [
            "example.com の使い方",
            "example.com（社内）の使い方",
            "example.com: 使い方は?",
            "user@example.com",
            "経費の申請は? #1",
            "検索 - myexample.com/find?q=1",
            "検索 - sub.example.com/find?q=1",
        ] {
            assert_eq!(sent(url, title), title);
        }
        for title in [
            "Yes/No?",
            "A/B テストの結果",
            "example.com の使い方",
            "3/4 の確認 #2",
            "A/B=1 の比較",
            "Node.js?",
            "user@example.org/x#1",
            "other.example.org/docs の使い方",
            "検索 - other.example.org/find?q=1",
            // ホスト名のように読める語で始まり、後ろに「?」か「#」がある題名
            "Node.js/Express + PostgreSQLでCORS・SQLインジェクション・XSS対策を実装した話【元NWエンジニア視点】 #個人開発 - Qiita",
            "Node.js/Vue.js/Nuxt.jsとは #JavaScript - Qiita",
            "claude.ai/design が閉じる（2026年12月速報） #AI - Qiita",
            "Node.js/Express の比較 #2",
            "ASP.NET/C# 入門",
            "Vue.js/Nuxt.js どっちを使う？",
            "package.json/tsconfig.json の違いは？",
            "2.4/5GHz の違いは？",
            "12.24/25 クリスマス会 #1",
            "I/O とは？ x=1",
            "A/B テスト #1: p=0.05",
        ] {
            assert_eq!(sent("https://sso.example.net/start", title), title);
        }
        for (url, title, expected) in [
            (
                url,
                "検索 - example.com/find?q=値",
                "検索 - example.com/find",
            ),
            (
                url,
                "詳細はwww.Example.com:8080/find?q=EXAMPLE を参照",
                "詳細はwww.Example.com:8080/find を参照",
            ),
            (url, "「example.com#EXAMPLE」", "「example.com」"),
            (
                url,
                "なぜ？example.com/find?q=EXAMPLE",
                "なぜ？example.com/find",
            ),
            (
                "https://xn--wgv71a119e.jp/",
                "検索 - 日本語.jp/資料/find?q=EXAMPLE",
                "検索 - 日本語.jp/資料/find",
            ),
        ] {
            assert_eq!(sent(url, title), expected);
        }
    }

    // [CMP-062][IDX-024]
    #[test]
    fn pages_sent_alike_are_merged_into_the_newest_one() {
        let mut pages: Vec<PageHit> = (0..8)
            .map(|i| {
                let url = format!("https://wiki.example.com/expense?tab={i}");
                page_hit(&url, "経費の一覧", "", 2, 100 + i)
            })
            .collect();
        // 最後に見た日時が同じなら、並びが先のページを残す
        pages.push(page_hit(
            "https://wiki.example.com/expense?tab=8",
            "経費の一覧",
            "",
            2,
            107,
        ));
        pages.push(page_hit(
            "https://wiki.example.com/expense?pageId=9",
            "経費の規程",
            "",
            2,
            1,
        ));
        let candidates = merge(
            vec![folder_hit("/home/u/共有資料/経費精算.docx", 2)],
            vec![],
            pages,
            &listed(false),
            None,
            None,
            0,
        );
        assert_eq!(candidates.len(), 3, "{candidates:?}");
        assert!(candidates.iter().any(|c| c.kind == SourceKind::Folder));
        let shown: Vec<&str> = candidates
            .iter()
            .filter(|c| c.kind == SourceKind::Browser)
            .map(|c| c.location.as_str())
            .collect();
        assert_eq!(
            shown,
            [
                "https://wiki.example.com/expense?tab=7",
                "https://wiki.example.com/expense?pageId=9"
            ]
        );
    }

    // [CMP-062][IDX-024]
    #[test]
    fn merged_pages_are_ranked_by_their_best_match() {
        // フォルダ「経費精算」のブックマーク（?view=1）は 2 語に一致し、同じページの履歴（?view=2）は 1 語に一致する
        let mut pages = vec![
            page_hit(
                "https://wiki.example.com/list?view=1",
                "一覧",
                "経費精算",
                2,
                0,
            ),
            page_hit("https://wiki.example.com/list?view=2", "一覧", "", 1, 100),
        ];
        pages.extend((0..8).map(|i| {
            let url = format!("https://wiki.example.com/list{i}");
            page_hit(&url, "一覧", "", 1, 200 + i)
        }));
        let candidates = merge(vec![], vec![], pages, &[], None, None, 0);
        assert_eq!(
            candidates[0].location,
            "https://wiki.example.com/list?view=2"
        );
    }

    /// 題名は、開いたページの作者が決める。「?」や「#」が続く長い題名でも、時間制限（30 秒）より十分に早く終える。
    // [CMP-040]
    #[test]
    fn a_long_title_of_question_marks_is_handled_quickly() {
        // 「#」が続く題名は、ホスト名がページと違う URL の形の判定まで進む形にする
        let head = "a.example.org/a b";
        for title in [
            "？".repeat(4096),
            format!("{head}{}", "#".repeat(4096 - head.len())),
        ] {
            let start = std::time::Instant::now();
            let candidates = merge(
                vec![],
                vec![],
                vec![page_hit("https://wiki.example.com/", &title, "", 1, 0)],
                &[],
                None,
                None,
                0,
            );
            assert_eq!(candidates[0].send_title(), title);
            assert!(start.elapsed() < std::time::Duration::from_secs(1));
        }
    }
}
