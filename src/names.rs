//! 路徑與檔名的安全檢查（§2.8）。純函式，不碰 I/O。
//!
//! 兩件事，都是「雲端的世界比 Windows 本機寬鬆」造成的：
//!
//! 1. [`check_local_name`]：雲端傳來的路徑，能不能安全地在 Windows 本機建出來？
//!    不能就要在**動手之前**停下來回報，而不是讓寫入一輪又一輪失敗，
//!    或者更糟——寫到不是預期的地方（`..` 跳出同步根目錄、名字裡的 `\` 被當成路徑分隔）。
//! 2. [`clashes`]：Windows 預設不分大小寫，Google Drive、MEGA 卻可以同時有 `A.txt` 與 `a.txt`；
//!    雲端也可以有一個叫 `a` 的檔案和一個叫 `a` 的資料夾。這種路徑落到 NTFS 上會擠在一起——
//!    其中一份蓋掉另一份，或每一輪都寫不進去。
//!
//! 規則來源：Microsoft〈Naming Files, Paths, and Namespaces〉與〈Filesystem functionality comparison〉
//! （保留名稱、禁用字元、結尾的點或空白、MAX_PATH 260、NTFS 單一名稱 255 個字元）。
//! 尚未涵蓋：雲端那一側的檔名限制（例如 OneDrive 另有一批禁用名稱）、Unicode 正規化差異（NFC／NFD）、
//! 啟用長路徑（`\\?\`）後放寬長度上限——都要等 M0 在真實雲端上實測。

use crate::store::StagingId;
use std::collections::{BTreeMap, BTreeSet};

/// NTFS 單一名稱上限（UTF-16 單位；補充平面的字元佔兩個單位，這邊寧可多算）。
pub const MAX_COMPONENT_UTF16: usize = 255;

/// MAX_PATH＝260，含結尾的 NUL，所以路徑字串最長 259 個 UTF-16 單位（含磁碟機代號與根目錄）。
pub const MAX_PATH_UTF16: usize = 259;

/// 這個路徑為什麼不能在 Windows 本機建出來。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadName {
    /// 空路徑，或某一層是空的（`a//b`、開頭或結尾的 `/`）。
    Empty,
    /// 某一層是 `.` 或 `..`——會跳出同步根目錄。
    DotComponent,
    /// 含 Windows 不允許的字元：`< > : " \ | ? *` 與控制字元 0–31。
    /// （`/` 是路徑分隔，不會出現在單層名稱裡；名字裡的 `\` 在 Windows 上會被當成分隔，所以一律擋。）
    InvalidChar(char),
    /// 結尾是點或空白：Windows 的 API 會默默去掉，等於寫到另一個名字。
    TrailingDotOrSpace,
    /// 保留的裝置名：CON、PRN、AUX、NUL、COM1–9、LPT1–9（含上標數字 ¹²³）。後面接副檔名也一樣（`NUL.txt`）。
    ReservedDeviceName,
    /// 單層名稱超過 255 個 UTF-16 單位，或整條路徑（連同同層的暫存檔名）超過 MAX_PATH。
    TooLong,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn is_reserved_device(component: &str) -> bool {
    // 副檔名不算：`NUL.tar.gz` 等同 `NUL`。名稱結尾的空白也不算（`NUL .txt`），寧可多擋。
    let stem = component.split('.').next().unwrap_or("");
    let stem = stem.trim_end_matches(' ');
    let up: String = stem.chars().flat_map(char::to_uppercase).collect();
    if matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let digit = up.strip_prefix("COM").or_else(|| up.strip_prefix("LPT"));
    match digit {
        Some(d) => {
            let mut it = d.chars();
            matches!(
                (it.next(), it.next()),
                (Some('1'..='9' | '¹' | '²' | '³'), None)
            )
        }
        None => false,
    }
}

fn check_component(c: &str) -> Result<(), BadName> {
    if c.is_empty() {
        return Err(BadName::Empty);
    }
    if c == "." || c == ".." {
        return Err(BadName::DotComponent);
    }
    if let Some(bad) = c.chars().find(|&ch| {
        (ch as u32) < 32 || matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')
    }) {
        return Err(BadName::InvalidChar(bad));
    }
    if c.ends_with('.') || c.ends_with(' ') {
        return Err(BadName::TrailingDotOrSpace);
    }
    if is_reserved_device(c) {
        return Err(BadName::ReservedDeviceName);
    }
    if utf16_len(c) > MAX_COMPONENT_UTF16 {
        return Err(BadName::TooLong);
    }
    Ok(())
}

/// 單一層名稱（不含 `/`）在 Windows 建不建得出來。檔案管理器的新增資料夾、重新命名用這個。
pub fn check_component_name(c: &str) -> Result<(), BadName> {
    if c.contains('/') {
        return Err(BadName::InvalidChar('/'));
    }
    check_component(c)
}

/// 把這個（用 `/` 分層的）相對路徑寫到本機同步根目錄底下，行不行？
///
/// `root_len_utf16`＝同步根目錄（含磁碟機代號）的長度，例如 `D:\Sync` 是 7。
/// 長度預算把「暫存檔」算進去：暫存檔放在目的檔旁邊（[`StagingId`] 的名字固定長度），
/// 目的檔名比它短時，要以暫存檔名的長度為準——否則寫暫存檔那一步就會失敗，而且每一輪都失敗。
pub fn check_local_name(path: &str, root_len_utf16: usize) -> Result<(), BadName> {
    let mut last = "";
    for c in path.split('/') {
        check_component(c)?;
        last = c;
    }
    let staging = utf16_len(&StagingId::from_serial(0).to_string());
    let last_len = utf16_len(last);
    let effective = utf16_len(path) - last_len + last_len.max(staging);
    // 根目錄 + 一個分隔 + 相對路徑。
    let total = root_len_utf16.saturating_add(1).saturating_add(effective);
    if total > MAX_PATH_UTF16 {
        return Err(BadName::TooLong);
    }
    Ok(())
}

/// 「在不分大小寫的檔案系統上會被當成同一個名字」的比較用形式。
///
/// 先轉大寫再轉小寫：NTFS 比對用的是大寫對照表；只轉小寫會漏掉 `ς`／`σ`、`ſ`／`s`、`µ`／`μ`
/// 這類「大寫後相同、小寫後不同」的組合。會多認出一些 NTFS 其實分得開的（例如 `ß` 與 `SS`），
/// 那只是多一個待處理問題，不會漏掉真正的碰撞。
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

/// `a/b/c` → `a`、`a/b`、`a/b/c`。
fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(i, _)| &path[..i])
        .chain(std::iter::once(path))
}

#[derive(Default)]
struct Group<'a> {
    spellings: BTreeSet<&'a str>,
    as_file: bool,
    as_dir: bool,
}

/// 在這批路徑裡，哪些會在 Windows 本機互相擠在一起？回傳的是這些路徑本身（照輸入的寫法）。
///
/// 兩條路徑會擠在一起，當它們的某一層（資料夾或檔名，從根往下逐層看）：
/// - 只差大小寫（`Dir/x` 與 `dir/y` 的 `Dir`／`dir` 也算——NTFS 上它們是同一個資料夾，
///   於是雲端的 `dir/y` 變成本機的 `Dir/y`，下一輪掃描就對不上），或
/// - 同一個名字既當檔案、又當資料夾（`a` 與 `a/b`）。
///
/// 一組裡的**每一個**成員都會被挑出來：看不出誰該讓誰，全部原封不動、交給使用者整理。
pub fn clashes<'a, I>(paths: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let paths: Vec<&str> = paths.into_iter().collect();

    let mut groups: BTreeMap<String, Group<'_>> = BTreeMap::new();
    for &p in &paths {
        let mut it = prefixes(p).peekable();
        while let Some(pre) = it.next() {
            let g = groups.entry(fold(pre)).or_default();
            g.spellings.insert(pre);
            if it.peek().is_some() {
                g.as_dir = true;
            } else {
                g.as_file = true;
            }
        }
    }

    let bad: BTreeSet<&str> = groups
        .values()
        .filter(|g| g.spellings.len() >= 2 || (g.as_file && g.as_dir))
        .flat_map(|g| g.spellings.iter().copied())
        .collect();

    paths
        .into_iter()
        .filter(|p| prefixes(p).any(|pre| bad.contains(pre)))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(p: &str) {
        assert_eq!(check_local_name(p, 7), Ok(()), "應該可以: {p:?}");
    }
    fn bad(p: &str, why: BadName) {
        assert_eq!(check_local_name(p, 7), Err(why), "路徑: {p:?}");
    }
    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // ---- 名稱 ----

    #[test]
    fn fold_also_catches_letters_that_only_match_after_lowercasing() {
        // 開爾文符號 K（U+212A）、歐姆符號 Ω（U+2126）：大寫化後不變，小寫化後才和 k／ω 相同。
        // NTFS 其實分得開它們；這裡寧可多擋一個待處理問題，也不漏掉真正的碰撞（見 `fold` 的說明）。
        assert_eq!(fold("\u{212a}"), fold("k"));
        assert_eq!(fold("\u{2126}"), fold("\u{3c9}"));
        assert_eq!(
            clashes(["\u{212a}.txt", "k.txt"]),
            set(&["\u{212a}.txt", "k.txt"])
        );
    }

    #[test]
    fn ordinary_names_pass() {
        ok("a.txt");
        ok("dir/sub/報告 final (2).docx");
        ok(".hidden");
        ok("a.b.c");
        ok("CONSOLE.txt"); // 只是以 CON 開頭，不是 CON
        ok("COM10"); // 只有 COM1–9
        ok("COM"); // 沒有數字
        ok("LPT0"); // 文件只列 1–9
        ok("xNUL"); // 保留名要整個名稱（扣掉副檔名）剛好是它
    }

    #[test]
    fn empty_and_dot_components_are_rejected() {
        bad("", BadName::Empty);
        bad("a//b", BadName::Empty);
        bad("/abs", BadName::Empty);
        bad("a/", BadName::Empty);
        bad(".", BadName::DotComponent);
        bad("..", BadName::DotComponent);
        bad("a/../b", BadName::DotComponent);
        bad("../../Windows/x", BadName::DotComponent);
        bad("a/./b", BadName::DotComponent);
    }

    #[test]
    fn forbidden_characters_are_rejected_and_reported() {
        for ch in [
            '<', '>', ':', '"', '\\', '|', '?', '*', '\u{0}', '\u{1}', '\u{1f}',
        ] {
            let p = format!("dir/a{ch}b");
            assert_eq!(
                check_local_name(&p, 7),
                Err(BadName::InvalidChar(ch)),
                "{ch:?}"
            );
        }
        // 反斜線在雲端是合法字元，但在 Windows 上會變成路徑分隔。
        bad("evil\\..\\..\\x", BadName::InvalidChar('\\'));
        // 磁碟機代號、資料流語法。
        bad("C:/x", BadName::InvalidChar(':'));
        bad("file.txt:stream", BadName::InvalidChar(':'));
        // 0x20 以上的不擋（空白本身只在結尾擋）。
        ok("a b");
        ok("a\u{7f}b");
    }

    #[test]
    fn trailing_dot_or_space_is_rejected_but_leading_is_fine() {
        bad("a.", BadName::TrailingDotOrSpace);
        bad("a ", BadName::TrailingDotOrSpace);
        bad("dir/a. ", BadName::TrailingDotOrSpace);
        bad("dir /a", BadName::TrailingDotOrSpace); // 中間某一層也算
        bad("...", BadName::TrailingDotOrSpace);
        ok(".temp");
        ok(" a");
    }

    #[test]
    fn reserved_device_names_in_any_case_and_with_extensions() {
        for n in [
            "CON",
            "con",
            "Con",
            "PRN",
            "AUX",
            "NUL",
            "nul",
            "COM1",
            "com9",
            "LPT1",
            "lpt9",
            "COM¹",
            "COM²",
            "COM³",
            "LPT¹",
            "lpt²",
            "LPT³",
            "NUL.txt",
            "nul.tar.gz",
            "COM1.log",
            "aux.",
        ] {
            let p = format!("dir/{n}");
            let r = check_local_name(&p, 7);
            // `aux.` 同時有結尾的點；其餘必須是保留名。
            if n == "aux." {
                assert_eq!(r, Err(BadName::TrailingDotOrSpace));
            } else {
                assert_eq!(r, Err(BadName::ReservedDeviceName), "{n}");
            }
        }
        // 中間一層是保留名也不行（資料夾 `NUL` 一樣建不出來）。
        bad("NUL/a.txt", BadName::ReservedDeviceName);
        bad("a/con/b", BadName::ReservedDeviceName);
        // 名稱結尾的空白不能拿來躲。
        bad("NUL .txt", BadName::ReservedDeviceName);
    }

    #[test]
    fn component_length_limit_is_255_utf16_units() {
        let ok255 = "a".repeat(255);
        let bad256 = "a".repeat(256);
        assert_eq!(check_local_name(&ok255, 0), Ok(()));
        assert_eq!(check_local_name(&bad256, 0), Err(BadName::TooLong));
        // 補充平面字元佔兩個單位：128 個 → 256 單位。
        let astral = "😀".repeat(128);
        assert_eq!(utf16_len(&astral), 256);
        assert_eq!(check_local_name(&astral, 0), Err(BadName::TooLong));
        let astral_ok = "😀".repeat(127);
        assert_eq!(check_local_name(&astral_ok, 0), Ok(()));
    }

    #[test]
    fn total_path_length_counts_root_separator_and_staging_name() {
        // 根目錄 7、分隔 1、相對路徑 251 → 剛好 259。
        let rel = format!("{}/{}", "d".repeat(125), "f".repeat(125)); // 125 + 1 + 125 = 251
        assert_eq!(utf16_len(&rel), 251);
        assert_eq!(check_local_name(&rel, 7), Ok(()));
        assert_eq!(check_local_name(&rel, 8), Err(BadName::TooLong));
        // 目的檔名比暫存檔名短時，以暫存檔名（28）為準。
        let staging = utf16_len(&StagingId::from_serial(0).to_string());
        assert_eq!(staging, 28);
        // 資料夾 229＋分隔 1＋暫存檔名 28＝258，再加根目錄前的分隔 1＝259，剛好。
        let short_name = format!("{}/x", "d".repeat(229));
        assert_eq!(check_local_name(&short_name, 0), Ok(()));
        // 根目錄再長一個字，寫暫存檔就超過——目的檔本身只有 231＋1，其實放得下，但仍要擋。
        assert_eq!(check_local_name(&short_name, 1), Err(BadName::TooLong));
    }

    #[test]
    fn absurd_root_length_does_not_overflow() {
        assert_eq!(check_local_name("a", usize::MAX), Err(BadName::TooLong));
    }

    // ---- 摺疊 ----

    #[test]
    fn fold_identifies_what_the_upcase_table_identifies() {
        assert_eq!(fold("ReadMe.TXT"), fold("readme.txt"));
        // 只轉小寫會漏掉的：大寫後相同、小寫後不同。
        assert_eq!(fold("ς"), fold("σ"));
        assert_eq!(fold("ſ"), fold("s"));
        assert_eq!(fold("µ"), fold("μ"));
        // 一般不同的名字還是不同。
        assert_ne!(fold("a"), fold("b"));
        assert_ne!(fold("é"), fold("e"));
    }

    // ---- 碰撞 ----

    #[test]
    fn no_clash_for_distinct_names() {
        assert!(clashes(["a", "b", "dir/a", "dir/b", "dir2/a"]).is_empty());
        assert!(clashes([]).is_empty());
        assert!(clashes(["only"]).is_empty());
    }

    #[test]
    fn case_variants_clash_and_every_member_is_reported() {
        assert_eq!(
            clashes(["Foo.txt", "foo.txt", "other"]),
            set(&["Foo.txt", "foo.txt"])
        );
        assert_eq!(
            clashes(["a/B", "a/b", "a/b2"]),
            set(&["a/B", "a/b"]),
            "只差大小寫的才擠，b2 不受影響"
        );
        // 三種寫法也全挑出來。
        assert_eq!(
            clashes(["X", "x", "x", "X"]),
            set(&["X", "x"]),
            "重複輸入同一個路徑不是碰撞，但同一組裡的成員要全部列出"
        );
    }

    #[test]
    fn an_identical_path_listed_twice_is_not_a_clash_by_itself() {
        assert!(clashes(["same", "same"]).is_empty());
    }

    #[test]
    fn folders_that_differ_only_by_case_clash_with_everything_under_them() {
        assert_eq!(
            clashes(["Dir/a", "dir/b", "elsewhere/c"]),
            set(&["Dir/a", "dir/b"])
        );
        // 更深一層。
        assert_eq!(
            clashes(["x/Y/z", "x/y/w", "x/other"]),
            set(&["x/Y/z", "x/y/w"])
        );
    }

    #[test]
    fn file_and_folder_with_the_same_name_clash() {
        assert_eq!(clashes(["a", "a/b", "c"]), set(&["a", "a/b"]));
        // 大小寫不同也一樣。
        assert_eq!(clashes(["A", "a/b"]), set(&["A", "a/b"]));
    }

    #[test]
    fn a_folder_used_by_many_files_is_not_a_clash() {
        assert!(clashes(["d/a", "d/b", "d/sub/c", "d/sub/e"]).is_empty());
    }

    #[test]
    fn unicode_case_pairs_clash() {
        assert_eq!(
            clashes(["Straße", "STRASSE", "ok"]),
            set(&["Straße", "STRASSE"]),
            "NTFS 其實分得開，但寧可多報一個問題"
        );
        assert_eq!(clashes(["ςx", "σx"]), set(&["ςx", "σx"]));
        assert_eq!(clashes(["É", "é"]), set(&["É", "é"]));
    }

    #[test]
    fn prefixes_are_cumulative() {
        assert_eq!(
            prefixes("a/b/c").collect::<Vec<_>>(),
            vec!["a", "a/b", "a/b/c"]
        );
        assert_eq!(prefixes("solo").collect::<Vec<_>>(), vec!["solo"]);
        assert_eq!(prefixes("").collect::<Vec<_>>(), vec![""]);
    }
}
