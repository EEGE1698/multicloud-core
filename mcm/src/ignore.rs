//! 忽略規則：哪些路徑不參與同步。
//!
//! 兩側的掃描用**同一組**規則，所以被忽略的路徑在兩邊都「沒看見」，規劃時就是「兩邊都沒有」——
//! 不會有一邊當成新檔、另一邊當成刪除的情形。
//!
//! 內建（不能關）：
//! - 程式自己的東西：根目錄下的 `.mc-recycle`（回收區）和 `.mc-staging-*`（暫存檔）；
//!   任何一層的 `.mcm-partial-*`（檔案管理員複製到一半的暫存檔、下載中心的工作資料夾）。
//! - Windows 磁碟機根目錄的系統資料夾：`$RECYCLE.BIN`、`System Volume Information`（根目錄下）。
//! - 檔案總管與 Office 隨手生的雜物：`Thumbs.db`、`desktop.ini`、`.DS_Store`、`~$*`（Office 的鎖定檔）。
//!
//! 使用者規則（`--exclude`），一行一條，大小寫不分：
//! - 沒有 `/`：比對每一層的名字（`*.tmp`、`node_modules`），任何深度都算。
//! - 有 `/`（頭尾的 `/` 不算）：比對從根目錄算起的完整相對路徑（`photos/raw`、`docs/*.bak`）。
//! - 結尾 `/`：只比對資料夾。
//! - `*` 比對同一層內的任意字元，`**` 可以跨層，`?` 比對一個字元。
//!
//! 被忽略的資料夾整個不進去看。

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Lit(char),
    One,
    Star,
    /// `**`：任意字元，可以跨層。
    DStar,
    /// `**/`：零層或多層資料夾（`a/**/b` 也比對 `a/b`）。
    DStarSlash,
}

#[derive(Clone, Debug)]
struct Pattern {
    toks: Vec<Tok>,
    anchored: bool,
    dir_only: bool,
    text: String,
}

fn lower(s: &str) -> Vec<char> {
    s.chars().flat_map(char::to_lowercase).collect()
}

fn compile(line: &str) -> Option<Pattern> {
    let text = line.trim();
    if text.is_empty() || text.starts_with('#') {
        return None;
    }
    let mut s = text;
    let dir_only = s.ends_with('/');
    s = s.trim_end_matches('/');
    let lead = s.starts_with('/');
    s = s.trim_start_matches('/');
    if s.is_empty() {
        return None;
    }
    let anchored = lead || s.contains('/');
    let chars = lower(s);
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                let mut j = i;
                while j < chars.len() && chars[j] == '*' {
                    j += 1;
                }
                if j - i >= 2 && chars.get(j) == Some(&'/') {
                    toks.push(Tok::DStarSlash);
                    i = j + 1;
                } else {
                    toks.push(if j - i >= 2 { Tok::DStar } else { Tok::Star });
                    i = j;
                }
            }
            '?' => {
                toks.push(Tok::One);
                i += 1;
            }
            c => {
                toks.push(Tok::Lit(c));
                i += 1;
            }
        }
    }
    Some(Pattern {
        toks,
        anchored,
        dir_only,
        text: text.to_string(),
    })
}

/// 動態規劃，O(模式長度 × 文字長度)，不會因為怪模式而爆炸。
fn glob(toks: &[Tok], text: &[char]) -> bool {
    let (n, m) = (toks.len(), text.len());
    let mut dp = vec![vec![false; m + 1]; n + 1];
    dp[n][m] = true;
    for i in (0..n).rev() {
        // 只給 `**/` 用：目前這一層資料夾名還沒吃完（要吃到 `/` 才能收尾或接下一層）。
        let mut inseg_next = false;
        for j in (0..=m).rev() {
            dp[i][j] = match &toks[i] {
                Tok::Lit(c) => j < m && text[j] == *c && dp[i + 1][j + 1],
                Tok::One => j < m && text[j] != '/' && dp[i + 1][j + 1],
                Tok::Star => dp[i + 1][j] || (j < m && text[j] != '/' && dp[i][j + 1]),
                Tok::DStar => dp[i + 1][j] || (j < m && dp[i][j + 1]),
                // 零層，或一層以上：每一層是「非 / 的字元＋/」，吃完一層可以收尾或再吃下一層。
                Tok::DStarSlash => {
                    let inseg = j < m
                        && if text[j] == '/' {
                            dp[i][j + 1]
                        } else {
                            inseg_next
                        };
                    inseg_next = inseg;
                    dp[i + 1][j] || inseg
                }
            };
        }
    }
    dp[0][0]
}

/// 程式自己的暫存檔名前綴（與 `sync_core::store::StagingId` 的名字一致）。
pub const STAGING_PREFIX: &str = ".mc-staging-";
/// 回收區資料夾名（放在各自的同步根目錄下）。
pub const RECYCLE_DIR: &str = ".mc-recycle";
/// 視窗版複製到一半的暫存檔、下載中心的工作資料夾（做完才放上正式名稱，不該被同步）。
pub const PARTIAL_PREFIX: &str = ".mcm-partial-";

fn builtin(rel: &str, is_dir: bool) -> bool {
    let top_level = !rel.contains('/');
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let lname: String = name.chars().flat_map(char::to_lowercase).collect();
    if top_level {
        if is_dir
            && matches!(
                lname.as_str(),
                ".mc-recycle" | "$recycle.bin" | "system volume information"
            )
        {
            return true;
        }
        if !is_dir && lname.starts_with(STAGING_PREFIX) {
            return true;
        }
    }
    if lname.starts_with(PARTIAL_PREFIX) {
        return true;
    }
    if !is_dir
        && (matches!(lname.as_str(), "thumbs.db" | "desktop.ini" | ".ds_store")
            || lname.starts_with("~$"))
    {
        return true;
    }
    false
}

#[derive(Clone, Debug, Default)]
pub struct IgnoreRules {
    user: Vec<Pattern>,
}

impl IgnoreRules {
    /// 空白行與 `#` 開頭的行略過。
    pub fn new<S: AsRef<str>>(lines: &[S]) -> IgnoreRules {
        IgnoreRules {
            user: lines.iter().filter_map(|l| compile(l.as_ref())).collect(),
        }
    }

    /// 使用者規則的原文（存進設定、拿來核對兩次執行用的是不是同一組）。
    pub fn user_patterns(&self) -> Vec<String> {
        self.user.iter().map(|p| p.text.clone()).collect()
    }

    /// `rel`＝用 `/` 分層、從同步根目錄算起的相對路徑。
    pub fn is_ignored(&self, rel: &str, is_dir: bool) -> bool {
        if builtin(rel, is_dir) {
            return true;
        }
        if self.user.is_empty() {
            return false;
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let (lrel, lname) = (lower(rel), lower(name));
        self.user.iter().any(|p| {
            if p.dir_only && !is_dir {
                return false;
            }
            if p.anchored {
                glob(&p.toks, &lrel)
            } else {
                glob(&p.toks, &lname)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(lines: &[&str]) -> IgnoreRules {
        IgnoreRules::new(lines)
    }

    #[test]
    fn builtin_rules_cover_our_own_files_and_system_junk() {
        let r = rules(&[]);
        assert!(r.is_ignored(".mc-recycle", true));
        assert!(r.is_ignored(".MC-Recycle", true));
        assert!(r.is_ignored(".mc-staging-0000000000000001", false));
        assert!(r.is_ignored(".mcm-partial-d17000000001", true));
        assert!(r.is_ignored("影片/.mcm-partial-abc", false));
        assert!(r.is_ignored("$RECYCLE.BIN", true));
        assert!(r.is_ignored("System Volume Information", true));
        assert!(r.is_ignored("a/b/Thumbs.db", false));
        assert!(r.is_ignored("desktop.ini", false));
        assert!(r.is_ignored("x/.DS_Store", false));
        assert!(r.is_ignored("docs/~$report.docx", false));
    }

    #[test]
    fn our_reserved_names_are_only_reserved_at_the_root() {
        let r = rules(&[]);
        // 深一層的同名東西是使用者的資料。
        assert!(!r.is_ignored("sub/.mc-recycle", true));
        assert!(!r.is_ignored("sub/.mc-staging-0000000000000001", false));
        assert!(!r.is_ignored("sub/$RECYCLE.BIN", true));
        // 根目錄的「檔案」叫 .mc-recycle 不是我們的回收區，不能被當成回收區吞掉。
        assert!(!r.is_ignored(".mc-recycle", false));
        // 暫存檔名前綴只對檔案；同名的資料夾是使用者的。
        assert!(!r.is_ignored(".mc-staging-1", true));
    }

    #[test]
    fn ordinary_names_are_not_ignored() {
        let r = rules(&[]);
        for p in [
            "a.txt",
            "dir/b.txt",
            "thumbs.db.bak",
            "my~$file",
            "desktop.ini.txt",
        ] {
            assert!(!r.is_ignored(p, false), "{p}");
        }
    }

    #[test]
    fn a_pattern_without_a_slash_matches_names_at_any_depth() {
        let r = rules(&["*.tmp", "node_modules"]);
        assert!(r.is_ignored("a.tmp", false));
        assert!(r.is_ignored("x/y/z.TMP", false));
        assert!(r.is_ignored("x/node_modules", true));
        assert!(!r.is_ignored("x/tmp", false));
        assert!(!r.is_ignored("a.tmpx", false));
    }

    #[test]
    fn a_pattern_with_a_slash_matches_the_whole_relative_path() {
        let r = rules(&["photos/raw", "/top.txt", "docs/*.bak"]);
        assert!(r.is_ignored("photos/raw", true));
        assert!(!r.is_ignored("other/photos/raw", true));
        assert!(r.is_ignored("top.txt", false));
        assert!(!r.is_ignored("sub/top.txt", false));
        assert!(r.is_ignored("docs/a.bak", false));
        assert!(!r.is_ignored("docs/sub/a.bak", false), "單個 * 不跨層");
    }

    #[test]
    fn double_star_crosses_levels_and_trailing_slash_means_directories_only() {
        let r = rules(&["docs/**/*.bak", "cache/"]);
        assert!(r.is_ignored("docs/a/b/c.bak", false));
        assert!(r.is_ignored("docs/c.bak", false), "** 可以是零層");
        assert!(r.is_ignored("cache", true));
        assert!(!r.is_ignored("cache", false), "結尾 / 只管資料夾");
        assert!(r.is_ignored("x/cache", true));
    }

    #[test]
    fn a_leading_double_star_slash_matches_at_any_depth_including_the_root() {
        let r = rules(&["**/foo", "**/gen/*.rs"]);
        assert!(r.is_ignored("foo", false));
        assert!(r.is_ignored("a/b/foo", false));
        assert!(!r.is_ignored("afoo", false));
        assert!(!r.is_ignored("a/bfoo", false));
        assert!(r.is_ignored("gen/x.rs", false));
        assert!(r.is_ignored("a/b/gen/x.rs", false));
        assert!(!r.is_ignored("a/b/gen/sub/x.rs", false));
    }

    #[test]
    fn a_trailing_double_star_matches_everything_below() {
        let r = rules(&["out/**"]);
        assert!(r.is_ignored("out/a", false));
        assert!(r.is_ignored("out/a/b/c", false));
        assert!(!r.is_ignored("other/out/a", false));
    }

    #[test]
    fn question_mark_matches_one_character_but_not_a_slash() {
        let r = rules(&["a?c", "d/e?f"]);
        assert!(r.is_ignored("abc", false));
        assert!(!r.is_ignored("ac", false));
        assert!(!r.is_ignored("abbc", false));
        assert!(!r.is_ignored("d/e/f", false));
        assert!(r.is_ignored("d/exf", false));
    }

    #[test]
    fn comments_and_blank_lines_are_skipped_and_matching_is_case_insensitive() {
        let r = rules(&["# 註解", "", "   ", "BUILD"]);
        assert_eq!(r.user_patterns(), vec!["BUILD".to_string()]);
        assert!(r.is_ignored("x/build", true));
    }

    #[test]
    fn a_degenerate_pattern_is_dropped_instead_of_matching_everything() {
        let r = rules(&["/", "//", "///"]);
        assert!(r.user_patterns().is_empty());
        assert!(!r.is_ignored("anything", false));
    }

    #[test]
    fn a_pathological_pattern_does_not_explode() {
        let r = rules(&["*a*a*a*a*a*a*a*a*a*a*b"]);
        let name = "a".repeat(2_000);
        assert!(!r.is_ignored(&name, false));
    }

    #[test]
    fn non_ascii_names_match() {
        let r = rules(&["*.暫存", "資料夾/"]);
        assert!(r.is_ignored("a/檔案.暫存", false));
        assert!(r.is_ignored("資料夾", true));
        assert!(!r.is_ignored("資料夾", false));
    }
}
