//! 命令列。
//!
//! ```text
//! mcm-cli sync <A> <B>            預覽（不動任何檔案）
//! mcm-cli sync <A> <B> --apply    真的同步
//! ```
//!
//! 結束碼：0＝正常；1＝做完了，但有失敗的項目或需要你處理的問題；2＝用法錯誤；
//! 3＝整輪沒有動手（掃描失敗、保險絲跳了、狀態檔或環境出問題）。

use crate::engine::{Halt, ItemOutcome, RoundReport};
use crate::localfs::display_path;
use crate::pairsetup::{self, SetupError};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use sync_core::names::BadName;
use sync_core::sync::breaker::{Side, TripKind};
use sync_core::sync::decision::{Action, Problem};
use sync_core::sync::round::Abort;

pub const DEFAULT_ROUNDS: usize = 3;
const LIST_LIMIT: usize = 20;

#[derive(Debug, PartialEq, Eq)]
pub struct SyncArgs {
    pub a: String,
    pub b: String,
    pub apply: bool,
    pub approve: bool,
    pub verbose: bool,
    pub rounds: usize,
    pub excludes: Vec<String>,
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Sync(SyncArgs),
}

pub fn help_text() -> String {
    format!(
        "mcm-cli {} — 多雲檔案同步工具（命令列版；視窗版是 mcm.exe）

用法：
  mcm-cli sync <A> <B>            預覽 A、B 兩個資料夾要怎麼雙向同步（不動任何檔案）
  mcm-cli sync <A> <B> --apply    真的同步
  mcm-cli help | mcm-cli version

選項：
  --apply                真的動手。沒有這個選項只預覽。
  --exclude <規則>        這些路徑不同步，可以重複寫。例：--exclude \"*.tmp\" --exclude \"cache/\"
                         規則：沒有 / 的比對每一層的名字；有 / 的比對從根目錄算起的整條路徑；
                         結尾 / 只管資料夾；* 不跨層，** 可以跨層，? 一個字元；大小寫不分。
  --approve              保險絲跳了（某一側一次消失一大半、或全部都變）而你確認那是真的：放行這一次。
  --state-dir <資料夾>    同步紀錄放哪裡（預設在使用者的本機應用程式資料夾，每一組 A、B 各有一份）。
  --rounds <N>           最多連跑幾輪（預設 {})，一輪做不完的事會留到下一輪。
  -v, --verbose          列出每一個檔案（預設每類只列前 {} 個）。

安全：
  - 沒有刪除。被取代、被刪掉的舊版一律搬進各自資料夾裡的 .mc-recycle\\<時間>\\，永久保留，由你自己清。
  - 每個檔案先寫成暫存檔、驗證內容一致，才放到正式路徑；中途斷電、當機，下次執行會收拾。
  - 資料夾讀不到、硬碟沒接上：整輪中止，不會當成「檔案都被刪光了」。
  - 某一側一次少了一大半：整輪停下來，等你確認（--approve）。
  - 兩邊都改過、內容不同的檔案不會被覆蓋，會列出來請你處理。
  - 符號連結、讀不了的檔案不動它，也不會當成不存在。

結束碼：0 正常；1 做完了但有失敗或需要你處理的項目；2 用法錯誤；3 整輪沒有動手。",
        env!("CARGO_PKG_VERSION"),
        DEFAULT_ROUNDS,
        LIST_LIMIT
    )
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some(first) = args.first() else {
        return Ok(Command::Help);
    };
    match first.as_str() {
        "help" | "--help" | "-h" => Ok(Command::Help),
        "version" | "--version" | "-V" => Ok(Command::Version),
        "sync" => parse_sync(&args[1..]),
        other => Err(format!("不認得的指令 {other:?}。試試 mcm-cli help")),
    }
}

fn parse_sync(args: &[String]) -> Result<Command, String> {
    let mut positional = Vec::new();
    let mut s = SyncArgs {
        a: String::new(),
        b: String::new(),
        apply: false,
        approve: false,
        verbose: false,
        rounds: DEFAULT_ROUNDS,
        excludes: Vec::new(),
        state_dir: None,
    };
    let mut i = 0;
    while i < args.len() {
        let raw = args[i].as_str();
        // --name=value 與 --name value 都接受。
        let (name, inline) = match raw.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (raw, None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{name} 後面要接{what}"))
        };
        match name {
            "--apply" => s.apply = true,
            "--approve" => s.approve = true,
            "-v" | "--verbose" => s.verbose = true,
            "--exclude" => s.excludes.push(value("一條規則")?),
            "--state-dir" => s.state_dir = Some(PathBuf::from(value("資料夾路徑")?)),
            "--rounds" => {
                let v = value("輪數")?;
                s.rounds = v
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("--rounds 要是 1 以上的整數，收到 {v:?}"))?;
            }
            _ if name.starts_with('-') && name.len() > 1 => {
                return Err(format!("不認得的選項 {name}。試試 mcm-cli help"))
            }
            _ => positional.push(raw.to_string()),
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(format!(
            "需要兩個資料夾：mcm-cli sync <A> <B>（收到 {} 個）",
            positional.len()
        ));
    }
    s.b = positional.pop().expect("兩個");
    s.a = positional.pop().expect("兩個");
    Ok(Command::Sync(s))
}

enum CliError {
    Usage(String),
    Failed(String),
}

impl From<SetupError> for CliError {
    fn from(e: SetupError) -> CliError {
        match e {
            SetupError::Usage(m) => CliError::Usage(m),
            SetupError::Failed(m) => CliError::Failed(m),
        }
    }
}

pub fn run(args: Vec<String>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match parse(&args) {
        Ok(Command::Help) => {
            let _ = writeln!(out, "{}", help_text());
            0
        }
        Ok(Command::Version) => {
            let _ = writeln!(out, "mcm-cli {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(Command::Sync(a)) => match sync(&a, out) {
            Ok(code) => code,
            Err(CliError::Usage(m)) => {
                let _ = writeln!(err, "{m}");
                2
            }
            Err(CliError::Failed(m)) => {
                let _ = writeln!(err, "錯誤：{m}");
                3
            }
        },
        Err(m) => {
            let _ = writeln!(err, "{m}");
            2
        }
    }
}

fn sync(args: &SyncArgs, out: &mut dyn Write) -> Result<i32, CliError> {
    let pair = pairsetup::prepare(&args.a, &args.b, &args.excludes, args.state_dir.as_deref())?;
    let (a_root, b_root) = (pair.a_root.clone(), pair.b_root.clone());
    let mut session = pair.session()?;
    if args.approve {
        session.guard.approve_next_round();
    }

    let _ = writeln!(out, "A  {}", display_path(&a_root));
    let _ = writeln!(out, "B  {}", display_path(&b_root));
    if !args.apply {
        let _ = writeln!(out, "預覽：沒有動任何檔案。確定要做的話加上 --apply。");
    }
    let _ = writeln!(out);

    let result = session.run(args.apply, args.rounds);
    for (name, b) in [("A", &mut session.a), ("B", &mut session.b)] {
        if let Err(e) = b.flush() {
            let _ = writeln!(out, "（{name} 側的快取沒能存檔，只會讓下次慢一點：{e}）");
        }
    }
    let reps = match result {
        Ok(r) => r,
        Err(Halt::Crash) => return Err(CliError::Failed("內部錯誤：不該出現的崩潰訊號".into())),
        Err(Halt::Fatal(m)) => {
            return Err(CliError::Failed(format!(
                "狀態檔寫不進去，已停止（沒有繼續動檔案）：{m}"
            )))
        }
    };
    let mut body = Vec::new();
    let code = render(&mut body, args, &reps, session.state.open_intent_count());
    let _ = write!(out, "{}", tidy(&String::from_utf8_lossy(&body)));
    Ok(code)
}

/// 去掉開頭與結尾的空行，並把連續的空行壓成一行。
fn tidy(s: &str) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in s.trim_start_matches('\n').lines() {
        if line.trim().is_empty() {
            if !blank {
                out.push('\n');
            }
            blank = true;
        } else {
            blank = false;
            out.push_str(line);
            out.push('\n');
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

pub fn action_label(a: &Action) -> Option<(u8, &'static str)> {
    Some(match a {
        Action::UploadNew => (1, "A → B 新增"),
        Action::UploadLocalKeepRemoteOld => (2, "A → B 更新（B 的舊版放進 B 的回收區）"),
        Action::ReuploadLocalOverDelete => (3, "A → B 補回（B 那邊刪了，但 A 改過）"),
        Action::DownloadNew => (4, "B → A 新增"),
        Action::DownloadRemoteRecycleLocalOld => (5, "B → A 更新（A 的舊版放進 A 的回收區）"),
        Action::RedownloadRemoteOverDelete => (6, "B → A 補回（A 那邊刪了，但 B 改過）"),
        Action::RecycleLocal => (7, "A 的檔案放進 A 的回收區（B 那邊已經刪了）"),
        Action::RecycleRemote => (8, "B 的檔案放進 B 的回收區（A 那邊已經刪了）"),
        _ => return None,
    })
}

pub fn bad_name_text(b: &BadName) -> String {
    match b {
        BadName::Empty => "名稱是空的".into(),
        BadName::DotComponent => "含 . 或 ..".into(),
        BadName::InvalidChar(c) => format!("含不能用的字元 {c:?}"),
        BadName::TrailingDotOrSpace => "結尾是點或空白".into(),
        BadName::ReservedDeviceName => "是 Windows 保留名稱（CON、NUL、COM1…）".into(),
        BadName::TooLong => "名稱或整條路徑太長".into(),
    }
}

pub fn problem_text(p: &Problem) -> String {
    match p {
        Problem::BothChangedDiffer => "兩邊都改過，而且內容不同".into(),
        Problem::NoBaselineDiffer => "兩邊都有這個檔案、內容不同，而且沒有同步過的紀錄".into(),
        Problem::HashUncertain => "大小相同，但沒辦法確定內容是否一樣".into(),
        Problem::NameCollision => {
            "同名多份、只差大小寫、同名的檔案與資料夾，或不能同步的檔案類型（落到 Windows 會擠在一起或無法處理）".into()
        }
        Problem::BadLocalName(b) => {
            format!("檔名在 Windows 建不出來：{}，所以不下載", bad_name_text(b))
        }
    }
}

fn list(out: &mut dyn Write, title: &str, items: &[String], verbose: bool) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "{title}：{} 個", items.len());
    let shown = if verbose {
        items.len()
    } else {
        LIST_LIMIT.min(items.len())
    };
    for p in &items[..shown] {
        let _ = writeln!(out, "    {p}");
    }
    if shown < items.len() {
        let _ = writeln!(
            out,
            "    …還有 {} 個（加 -v 全部列出）",
            items.len() - shown
        );
    }
}

fn side_name(s: Side) -> &'static str {
    match s {
        Side::Local => "A",
        Side::Remote => "B",
    }
}

/// 把報告印出來，回傳結束碼。
fn render(out: &mut dyn Write, args: &SyncArgs, reps: &[RoundReport], open_intents: usize) -> i32 {
    let Some(last) = reps.last() else { return 3 };

    // 沒動手的整輪：中止或保險絲。
    if let Some(ab) = &last.aborted {
        let (side, why) = match ab {
            Abort::LocalScanFailed(e) => ("A", e),
            Abort::RemoteScanFailed(e) => ("B", e),
        };
        let _ = writeln!(out, "{side} 側沒有掃描成功，整輪停下來，沒有動任何東西：");
        let _ = writeln!(out, "    {why}");
        let _ = writeln!(out, "（讀不到不等於檔案被刪了；修好之後再跑一次。）");
        return 3;
    }
    if !last.halted.is_empty() {
        let _ = writeln!(out, "保險絲跳了，整輪停下來，沒有動任何檔案：");
        for t in &last.halted {
            let side = side_name(t.side);
            match t.kind {
                TripKind::MassVanish { vanished, prior } => {
                    let _ = writeln!(
                        out,
                        "    {side} 側上次同步過的 {prior} 個檔案，這次有 {vanished} 個不見了"
                    );
                }
                TripKind::AllChanged { changed, present } => {
                    let _ = writeln!(
                        out,
                        "    {side} 側還在的 {present} 個檔案，{changed} 個（全部）都跟上次不一樣"
                    );
                }
            }
        }
        let _ = writeln!(
            out,
            "如果這是你真的做的（整理資料夾、換硬碟…），確認之後加上 --approve --apply 再跑一次；\n不是的話，先檢查那一側的硬碟或資料夾有沒有接好。"
        );
        return 3;
    }

    // 這幾輪做了什麼（預覽就是「會做什麼」）。
    let mut by_label: BTreeMap<(u8, &'static str), Vec<String>> = BTreeMap::new();
    let mut records_only = 0usize;
    for r in reps {
        for it in &r.items {
            let counted = match it.outcome {
                ItemOutcome::Done => r.applied,
                ItemOutcome::Planned => !r.applied,
                _ => false,
            };
            if !counted {
                continue;
            }
            match action_label(&it.action) {
                Some(l) => by_label.entry(l).or_default().push(it.path.clone()),
                None => {
                    if matches!(
                        it.action,
                        Action::UpdateBaselineOnly | Action::PairSetBaseline | Action::DropBaseline
                    ) {
                        records_only += 1;
                    }
                }
            }
        }
    }
    let verb = if args.apply { "已經" } else { "會" };
    if by_label.is_empty() && records_only == 0 && last.problems.is_empty() {
        let _ = writeln!(out, "兩邊已經一致，沒有要做的事。");
    } else {
        if !by_label.is_empty() {
            let _ = writeln!(out, "{verb}做的事：");
        }
        for ((_, label), paths) in &by_label {
            list(out, &format!("  {label}"), paths, args.verbose);
        }
        if records_only > 0 {
            let _ = writeln!(
                out,
                "  只更新同步紀錄（內容相同，或兩邊都已經沒有）：{records_only} 個"
            );
        }
    }

    if !last.problems.is_empty() {
        let _ = writeln!(
            out,
            "\n需要你處理（這些檔案兩邊都沒有動）：{} 個",
            last.problems.len()
        );
        let shown = if args.verbose { usize::MAX } else { LIST_LIMIT };
        for (p, why) in last.problems.iter().take(shown) {
            let _ = writeln!(out, "    {p}\n        {}", problem_text(why));
        }
        if last.problems.len() > LIST_LIMIT && !args.verbose {
            let _ = writeln!(
                out,
                "    …還有 {} 個（加 -v 全部列出）",
                last.problems.len() - LIST_LIMIT
            );
        }
    }

    let failures: Vec<String> = last
        .items
        .iter()
        .filter_map(|i| match &i.outcome {
            ItemOutcome::Failed(m) => Some(format!("{}\n        {m}", i.path)),
            _ => None,
        })
        .collect();
    list(
        out,
        "\n沒做成（沒有造成任何損失，下次會再試）",
        &failures,
        args.verbose,
    );

    let stale = last
        .items
        .iter()
        .filter(|i| matches!(i.outcome, ItemOutcome::SkippedStale | ItemOutcome::Blocked))
        .count();
    if stale > 0 {
        let _ = writeln!(
            out,
            "\n有 {stale} 項在規劃之後、動手之前被改動，或上次中斷的傳輸還沒收拾完，這次跳過，下次重新判斷。"
        );
    }
    if !last.held_back.is_empty() {
        let _ = writeln!(
            out,
            "\n{} 項「對面消失」的結論還在等二次確認。",
            last.held_back.len()
        );
    }
    for r in reps {
        for n in &r.recovered {
            let _ = writeln!(out, "收拾上次中斷：{n}");
        }
    }
    if !last.applied && last.pending_intents > 0 {
        let _ = writeln!(
            out,
            "\n上次有 {} 筆傳輸沒做完；加上 --apply 時會先收拾。",
            last.pending_intents
        );
    }
    if open_intents > 0 && last.applied {
        let _ = writeln!(
            out,
            "\n還有 {open_intents} 筆傳輸沒結案（會在下次執行時收拾）。"
        );
    }
    if !last.warnings.is_empty() {
        let _ = writeln!(out);
        list(
            out,
            "沒有納入同步的項目（讀不了、符號連結或特殊檔案）",
            &last.warnings,
            args.verbose,
        );
    }
    if !last.leftovers.is_empty() {
        let _ = writeln!(out);
        list(
            out,
            "發現沒有紀錄對得上的暫存檔（.mc-staging-*），請確認之後自己處理，程式不會丟它",
            &last.leftovers,
            args.verbose,
        );
    }
    if args.apply && by_label.values().any(|v| !v.is_empty()) {
        let _ = writeln!(
            out,
            "\n被取代或被刪掉的舊版都在各自資料夾的 .mc-recycle 底下，不會自動清掉。"
        );
    }

    if args.apply && (!failures.is_empty() || !last.problems.is_empty()) {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Command, String> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn no_arguments_and_help_flags_show_help() {
        assert_eq!(p(&[]), Ok(Command::Help));
        assert_eq!(p(&["help"]), Ok(Command::Help));
        assert_eq!(p(&["--help"]), Ok(Command::Help));
        assert_eq!(p(&["-h"]), Ok(Command::Help));
        assert_eq!(p(&["version"]), Ok(Command::Version));
        assert_eq!(p(&["-V"]), Ok(Command::Version));
    }

    #[test]
    fn sync_takes_two_folders_and_defaults_to_a_preview() {
        let Ok(Command::Sync(s)) = p(&["sync", r"D:\Photos", r"E:\Backup"]) else {
            panic!()
        };
        assert_eq!((s.a.as_str(), s.b.as_str()), (r"D:\Photos", r"E:\Backup"));
        assert!(!s.apply && !s.approve && !s.verbose);
        assert_eq!(s.rounds, DEFAULT_ROUNDS);
    }

    #[test]
    fn options_can_come_anywhere_and_take_values_both_ways() {
        let Ok(Command::Sync(s)) = p(&[
            "sync",
            "--apply",
            "a",
            "--exclude",
            "*.tmp",
            "--exclude=cache/",
            "b",
            "-v",
            "--rounds=5",
            "--state-dir",
            "st",
            "--approve",
        ]) else {
            panic!()
        };
        assert!(s.apply && s.approve && s.verbose);
        assert_eq!(s.excludes, vec!["*.tmp".to_string(), "cache/".to_string()]);
        assert_eq!(s.rounds, 5);
        assert_eq!(s.state_dir, Some(PathBuf::from("st")));
        assert_eq!((s.a.as_str(), s.b.as_str()), ("a", "b"));
    }

    #[test]
    fn bad_usage_is_an_error_with_a_reason() {
        assert!(p(&["sync", "a"]).unwrap_err().contains("兩個資料夾"));
        assert!(p(&["sync", "a", "b", "c"])
            .unwrap_err()
            .contains("兩個資料夾"));
        assert!(p(&["sync", "a", "b", "--bogus"])
            .unwrap_err()
            .contains("--bogus"));
        assert!(p(&["sync", "a", "b", "--rounds", "0"])
            .unwrap_err()
            .contains("--rounds"));
        assert!(p(&["sync", "a", "b", "--rounds", "x"])
            .unwrap_err()
            .contains("--rounds"));
        assert!(p(&["sync", "a", "b", "--exclude"])
            .unwrap_err()
            .contains("--exclude"));
        assert!(p(&["frobnicate"]).unwrap_err().contains("frobnicate"));
    }

    #[test]
    fn pair_ids_depend_on_the_order_and_are_stable() {
        use pairsetup::pair_id;
        let (a, b) = (std::path::Path::new("/x/a"), std::path::Path::new("/x/b"));
        assert_eq!(pair_id(a, b), pair_id(a, b));
        assert_ne!(pair_id(a, b), pair_id(b, a));
        assert_eq!(pair_id(a, b).len(), 16);
    }

    #[test]
    fn tidy_collapses_blank_lines_and_trims_the_edges() {
        assert_eq!(tidy("\n\na\n\n\n\nb\n\n"), "a\n\nb\n");
        assert_eq!(tidy("a\nb\n"), "a\nb\n");
        assert_eq!(tidy("\n\n"), "");
        assert_eq!(tidy("a\n  \nb"), "a\n\nb\n");
    }

    #[test]
    fn help_text_mentions_every_option() {
        let h = help_text();
        for o in [
            "--apply",
            "--exclude",
            "--approve",
            "--state-dir",
            "--rounds",
            "--verbose",
        ] {
            assert!(h.contains(o), "{o}");
        }
    }
}
