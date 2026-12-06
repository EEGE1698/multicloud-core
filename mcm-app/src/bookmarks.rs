//! 書籤匯入：瀏覽器匯出的 HTML（Netscape 格式，每種瀏覽器都能匯出）、Chrome／Edge 的 `Bookmarks`（JSON）、
//! Firefox 的 `places.sqlite`（Firefox 開著時檔案被鎖住，先複製一份再讀）。
//!
//! 流程：讀 → 正規化與去重 → 分類 → 乾跑預覽（每類幾個、哪些預設勾選）→ 你勾選 → 加入下載中心。
//! 一般網頁預設不勾；一次最多勾 200 個（多的分批加，免得一個播放清單展開成上千項）。

use crate::links::{self, LinkKind};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// 預設最多勾幾個。
pub const DEFAULT_CAP: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    /// 所在資料夾（用 ` / ` 連起來）。
    pub folder: String,
}

/// 檔案是哪一種書籤。
fn detect(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"SQLite format 3\0") {
        return "firefox";
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_lowercase();
    if head.contains("netscape-bookmark-file") || head.contains("<dt><a") || head.contains("<dl>") {
        return "html";
    }
    if head.trim_start().starts_with('{') && head.contains("\"roots\"") {
        return "chrome";
    }
    "unknown"
}

/// 讀一個書籤檔。
pub fn read(path: &Path) -> Result<Vec<Bookmark>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("讀不到書籤檔：{}", crate::error::io_text(&e)))?;
    match detect(&bytes) {
        "html" => Ok(read_html(&String::from_utf8_lossy(&bytes))),
        "chrome" => read_chrome(&bytes),
        "firefox" => read_firefox(path),
        _ => Err("看不懂這個檔案：請選瀏覽器匯出的書籤 HTML、Chrome／Edge 的 Bookmarks、或 Firefox 的 places.sqlite".into()),
    }
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
}

/// Netscape 書籤 HTML：`<DT><H3>資料夾</H3><DL><p>…<DT><A HREF="…">標題</A>…</DL>`。
pub fn read_html(text: &str) -> Vec<Bookmark> {
    let low = text.to_lowercase();
    let mut out = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;
    let mut i = 0;
    while let Some(off) = low[i..].find('<') {
        let at = i + off;
        let rest = &low[at..];
        if rest.starts_with("<h3") {
            let gt = rest.find('>').map(|g| at + g + 1).unwrap_or(low.len());
            let end = low[gt..].find("</h3>").map(|e| gt + e).unwrap_or(low.len());
            pending = Some(unescape(text[gt..end].trim()));
            i = end;
        } else if rest.starts_with("<dl") {
            stack.push(pending.take().unwrap_or_default());
            i = at + 3;
        } else if rest.starts_with("</dl") {
            stack.pop();
            i = at + 4;
        } else if rest.starts_with("<a ") || rest.starts_with("<a\t") {
            let gt = rest.find('>').map(|g| at + g).unwrap_or(low.len());
            let tag = &text[at..gt];
            let href = attr_value(tag, "href");
            let end = low[gt..].find("</a>").map(|e| gt + e).unwrap_or(low.len());
            let title = unescape(text[(gt + 1).min(end)..end].trim());
            if let Some(h) = href {
                out.push(Bookmark {
                    url: unescape(&h),
                    title,
                    folder: stack.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" / "),
                });
            }
            i = end;
        } else {
            i = at + 1;
        }
    }
    out
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    let low = tag.to_lowercase();
    let i = low.find(&format!("{name}="))?;
    let v = &tag[i + name.len() + 1..];
    let v = v.trim_start();
    if let Some(q) = v.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let inner = &v[1..];
        Some(inner[..inner.find(q).unwrap_or(inner.len())].to_string())
    } else {
        Some(v.split_whitespace().next().unwrap_or("").trim_end_matches('>').to_string())
    }
}

/// Chrome／Edge 的 `Bookmarks`（JSON）。
pub fn read_chrome(bytes: &[u8]) -> Result<Vec<Bookmark>, String> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("Bookmarks 檔看不懂：{e}"))?;
    let mut out = Vec::new();
    fn walk(n: &Value, folder: &mut Vec<String>, out: &mut Vec<Bookmark>) {
        match n["type"].as_str() {
            Some("url") => out.push(Bookmark {
                url: n["url"].as_str().unwrap_or("").to_string(),
                title: n["name"].as_str().unwrap_or("").to_string(),
                folder: folder.join(" / "),
            }),
            _ => {
                let name = n["name"].as_str().unwrap_or("").to_string();
                let pushed = !name.is_empty();
                if pushed {
                    folder.push(name);
                }
                if let Some(kids) = n["children"].as_array() {
                    for k in kids {
                        walk(k, folder, out);
                    }
                }
                if pushed {
                    folder.pop();
                }
            }
        }
    }
    let roots = v["roots"].as_object().ok_or("Bookmarks 檔裡沒有書籤")?;
    for key in ["bookmark_bar", "other", "synced"] {
        if let Some(r) = roots.get(key) {
            walk(r, &mut Vec::new(), &mut out);
        }
    }
    Ok(out)
}

/// Firefox 的 `places.sqlite`：先複製到暫存再讀（Firefox 開著時原檔被鎖住）。
pub fn read_firefox(path: &Path) -> Result<Vec<Bookmark>, String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let copy = tmp.path().join("places.sqlite");
    std::fs::copy(path, &copy).map_err(|e| format!("複製 places.sqlite 失敗：{}", crate::error::io_text(&e)))?;
    // 還沒寫回主檔的變更在 -wal 裡，一起帶上。
    let wal = path.with_file_name(format!("{}-wal", path.file_name().and_then(|n| n.to_str()).unwrap_or("places.sqlite")));
    if wal.is_file() {
        let _ = std::fs::copy(&wal, tmp.path().join("places.sqlite-wal"));
    }
    let db = rusqlite::Connection::open_with_flags(&copy, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("places.sqlite 打不開：{e}"))?;
    // 資料夾名稱：一層一層往上找。
    let mut folders: BTreeMap<i64, (i64, String)> = BTreeMap::new();
    {
        let mut q = db
            .prepare("SELECT id, parent, COALESCE(title, '') FROM moz_bookmarks WHERE type = 2")
            .map_err(|e| format!("places.sqlite 看不懂：{e}"))?;
        let rows = q
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))
            .map_err(|e| e.to_string())?;
        for (id, parent, title) in rows.flatten() {
            folders.insert(id, (parent, title));
        }
    }
    let path_of = |mut id: i64| {
        let mut parts = Vec::new();
        for _ in 0..32 {
            let Some((parent, title)) = folders.get(&id) else { break };
            if !title.is_empty() && *parent != 0 {
                parts.push(title.clone());
            }
            if *parent == 0 || *parent == id {
                break;
            }
            id = *parent;
        }
        parts.reverse();
        // Firefox 的根資料夾（menu、toolbar…）不顯示
        parts.retain(|p| !["menu", "toolbar", "unfiled", "mobile", "tags"].contains(&p.as_str()));
        parts.join(" / ")
    };
    let mut q = db
        .prepare(
            "SELECT p.url, COALESCE(b.title, p.title, ''), b.parent FROM moz_bookmarks b JOIN moz_places p ON b.fk = p.id WHERE b.type = 1 ORDER BY b.id",
        )
        .map_err(|e| format!("places.sqlite 看不懂：{e}"))?;
    let rows = q
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
        .map_err(|e| e.to_string())?;
    Ok(rows
        .flatten()
        .map(|(url, title, parent)| Bookmark {
            url,
            title,
            folder: path_of(parent),
        })
        .collect())
}

/// 只收 http、https、磁力；去掉前後空白與 `#…`（磁力連結保留原樣）。
pub fn normalize(url: &str) -> Option<String> {
    let u = url.trim();
    let low = u.to_lowercase();
    if low.starts_with("magnet:?") {
        return Some(u.to_string());
    }
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        return None;
    }
    let u = u.split('#').next().unwrap_or(u);
    (u.len() > 8).then(|| u.to_string())
}

#[derive(Serialize, Debug)]
pub struct Item {
    pub url: String,
    pub title: String,
    pub folder: String,
    pub kind: LinkKind,
    pub kind_label: &'static str,
    /// 預設勾不勾。
    pub checked: bool,
}

#[derive(Serialize, Debug)]
pub struct Preview {
    pub items: Vec<Item>,
    /// 每一類幾個。
    pub counts: BTreeMap<String, usize>,
    pub total: usize,
    pub duplicates: usize,
    /// 不是網址（javascript:、place: 之類）而略過的。
    pub ignored: usize,
    /// 能下載的超過上限，只勾了前面這些。
    pub capped: bool,
}

/// 乾跑預覽：分類、去重、預設勾選（能下載的、最多 200 個）。
pub fn preview(list: Vec<Bookmark>) -> Preview {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut dup = 0;
    let mut ignored = 0;
    for b in list {
        let Some(url) = normalize(&b.url) else {
            ignored += 1;
            continue;
        };
        if !seen.insert(url.to_lowercase()) {
            dup += 1;
            continue;
        }
        let kind = links::classify(&url);
        items.push(Item {
            url,
            title: b.title,
            folder: b.folder,
            kind,
            kind_label: kind.label(),
            checked: !matches!(kind, LinkKind::Page | LinkKind::PikpakShare),
        });
    }
    let mut n = 0;
    let mut capped = false;
    for it in items.iter_mut().filter(|i| i.checked) {
        n += 1;
        if n > DEFAULT_CAP {
            it.checked = false;
            capped = true;
        }
    }
    let mut counts = BTreeMap::new();
    for it in &items {
        *counts.entry(it.kind_label.to_string()).or_insert(0) += 1;
    }
    Preview {
        total: items.len(),
        items,
        counts,
        duplicates: dup,
        ignored,
        capped,
    }
}

/// 這台電腦上找得到的瀏覽器書籤檔（Chrome、Edge、Brave、Firefox；每個設定檔一個）。
pub fn sources() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let chromium: Vec<(&str, PathBuf)> = if cfg!(windows) {
        let Some(local) = dirs::data_local_dir() else { return out };
        vec![
            ("Chrome", local.join("Google/Chrome/User Data")),
            ("Edge", local.join("Microsoft/Edge/User Data")),
            ("Brave", local.join("BraveSoftware/Brave-Browser/User Data")),
        ]
    } else {
        let Some(conf) = dirs::config_dir() else { return out };
        vec![
            ("Chrome", conf.join("google-chrome")),
            ("Chromium", conf.join("chromium")),
            ("Edge", conf.join("microsoft-edge")),
            ("Brave", conf.join("BraveSoftware/Brave-Browser")),
        ]
    };
    for (name, base) in chromium {
        let Ok(rd) = std::fs::read_dir(&base) else { continue };
        let mut profiles: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.join("Bookmarks").is_file())
            .collect();
        profiles.sort();
        for p in profiles {
            let prof = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            out.push((format!("{name}（{prof}）"), p.join("Bookmarks")));
        }
    }
    let ff = if cfg!(windows) {
        dirs::config_dir().map(|d| d.join("Mozilla/Firefox/Profiles"))
    } else {
        dirs::home_dir().map(|h| h.join(".mozilla/firefox"))
    };
    if let Some(ff) = ff {
        if let Ok(rd) = std::fs::read_dir(&ff) {
            let mut profiles: Vec<PathBuf> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.join("places.sqlite").is_file())
                .collect();
            profiles.sort();
            for p in profiles {
                let prof = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                out.push((format!("Firefox（{prof}）"), p.join("places.sqlite")));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTML: &str = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3 ADD_DATE="1">書籤列</H3>
    <DL><p>
        <DT><A HREF="https://www.youtube.com/watch?v=abc&amp;t=1" ADD_DATE="2">影片 &amp; 音樂</A>
        <DT><H3>下載</H3>
        <DL><p>
            <DT><A HREF="https://example.com/setup.exe">安裝檔</A>
            <DT><A HREF="https://example.com/setup.exe#top">重複</A>
        </DL><p>
    </DL><p>
    <DT><A HREF="javascript:alert(1)">書籤小程式</A>
    <DT><A HREF="https://example.com/blog">部落格</A>
</DL><p>"#;

    #[test]
    fn netscape_html_is_read_with_folders() {
        let v = read_html(HTML);
        assert_eq!(v.len(), 5, "{v:?}");
        assert_eq!(v[0].url, "https://www.youtube.com/watch?v=abc&t=1");
        assert_eq!(v[0].title, "影片 & 音樂");
        assert_eq!(v[0].folder, "書籤列");
        assert_eq!(v[1].folder, "書籤列 / 下載");
        assert_eq!(v[4].folder, "");
        let p = preview(v);
        assert_eq!(p.total, 3);
        assert_eq!(p.duplicates, 1);
        assert_eq!(p.ignored, 1);
        assert!(p.items[0].checked && p.items[1].checked);
        assert!(!p.items[2].checked, "一般網頁預設不勾");
        assert_eq!(p.counts.get("一般網頁（不下載）"), Some(&1));
    }

    #[test]
    fn chrome_json_is_read() {
        let j = r#"{"roots":{"bookmark_bar":{"name":"書籤列","type":"folder","children":[
            {"type":"url","name":"A","url":"https://example.com/a.zip"},
            {"type":"folder","name":"子","children":[{"type":"url","name":"B","url":"magnet:?xt=urn:btih:abc"}]}]},
            "other":{"name":"其他","type":"folder","children":[]},"synced":{"name":"x","type":"folder","children":[]}},"version":1}"#;
        let v = read_chrome(j.as_bytes()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].folder, "書籤列 / 子");
        assert_eq!(detect(j.as_bytes()), "chrome");
        assert_eq!(detect(HTML.as_bytes()), "html");
    }

    #[test]
    fn firefox_places_are_read_from_a_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("places.sqlite");
        {
            let db = rusqlite::Connection::open(&p).unwrap();
            db.execute_batch(
                "CREATE TABLE moz_places (id INTEGER PRIMARY KEY, url TEXT, title TEXT);
                 CREATE TABLE moz_bookmarks (id INTEGER PRIMARY KEY, type INTEGER, fk INTEGER, parent INTEGER, title TEXT);
                 INSERT INTO moz_bookmarks VALUES (1, 2, NULL, 0, '');
                 INSERT INTO moz_bookmarks VALUES (2, 2, NULL, 1, 'toolbar');
                 INSERT INTO moz_bookmarks VALUES (3, 2, NULL, 2, '影音');
                 INSERT INTO moz_places VALUES (10, 'https://youtu.be/x', 'yt');
                 INSERT INTO moz_places VALUES (11, 'https://example.com/b.pdf', 'pdf');
                 INSERT INTO moz_bookmarks VALUES (4, 1, 10, 3, '我的影片');
                 INSERT INTO moz_bookmarks VALUES (5, 1, 11, 2, NULL);",
            )
            .unwrap();
        }
        assert_eq!(detect(&std::fs::read(&p).unwrap()), "firefox");
        let v = read(&p).unwrap();
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!(v[0].title, "我的影片");
        assert_eq!(v[0].folder, "影音");
        assert_eq!(v[1].title, "pdf");
        assert_eq!(v[1].folder, "");
    }

    #[test]
    fn many_downloadable_links_are_capped() {
        let list: Vec<Bookmark> = (0..250)
            .map(|i| Bookmark {
                url: format!("https://example.com/f{i}.zip"),
                title: String::new(),
                folder: String::new(),
            })
            .collect();
        let p = preview(list);
        assert!(p.capped);
        assert_eq!(p.items.iter().filter(|i| i.checked).count(), DEFAULT_CAP);
    }
}
