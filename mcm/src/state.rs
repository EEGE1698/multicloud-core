//! 狀態檔：同步基準、傳輸意圖日誌（規劃書 §4.5；日後換成 SQLite，這一層的介面不變）。
//!
//! 兩個只增不改的日誌，一行一筆 JSON，每筆寫完就 `sync_data`：
//! - `baseline.log`：`set`（路徑＋兩側指紋）、`del`。重播就得到目前的基準表。
//! - `intents.log`：`open`（流水號、哪一側、路徑、預期內容）、`close`、`floor`（流水號下限，壓縮時寫入）。
//!
//! 崩潰安全：
//! - 最後一行沒有換行結尾＝寫到一半就崩潰，開啟時截掉（那一筆從未生效）。中間任何一行壞掉＝檔案被動過，
//!   拒絕執行，不猜。
//! - 流水號永遠只增不減（壓縮時把下限寫進去），所以暫存檔名不會重複。
//! - 壓縮只在開啟時做（日誌行數遠超過現存紀錄），用「寫暫存檔 → fsync → 改名」，沒有開著的寫入控制代碼。
//!
//! 基準遺失並不危險：沒有基準就當作第一次同步（兩邊都有而且相同＝配對；不同＝列為問題請你處理），
//! 只是多花一趟比對。

use crate::codec::{BaseRec, FpRec};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use sync_core::model::{Baseline, Fingerprint};
use sync_core::store::StagingId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateError(pub String);

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StateError {}

fn serr(what: &str, p: &Path, e: impl std::fmt::Display) -> StateError {
    StateError(format!("{what} {}: {e}", crate::localfs::display_path(p)))
}

/// 尚未結案的傳輸：要把 `expected` 這份內容放到 `store` 那一側的 `path`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub store: String,
    pub path: String,
    pub expected: Fingerprint,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum BaseOp {
    Set { path: String, base: BaseRec },
    Del { path: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum IntentOp {
    Open {
        serial: u64,
        store: String,
        path: String,
        expected: FpRec,
    },
    Close {
        serial: u64,
    },
    Floor {
        serial: u64,
    },
}

/// 只增不改的日誌檔。
struct AppendLog {
    path: PathBuf,
    file: File,
}

/// 讀出完整的行，以及「最後一個換行之後」的長度。
fn read_lines(path: &Path) -> io::Result<(Vec<String>, u64, bool)> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(mut f) => {
            f.read_to_end(&mut bytes)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let keep = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let torn = keep != bytes.len();
    let text = String::from_utf8(bytes[..keep].to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "日誌不是有效的 UTF-8"))?;
    Ok((
        text.lines().map(str::to_string).collect(),
        keep as u64,
        torn,
    ))
}

fn sync_dir(dir: &Path) {
    // Unix 上要對資料夾 fsync，改名／新檔才算落地；Windows 開不了資料夾，略過。
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// 整個換掉：寫暫存檔 → fsync → 改名。
fn rewrite_atomically(path: &Path, lines: &[String]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        for l in lines {
            f.write_all(l.as_bytes())?;
            f.write_all(b"\n")?;
        }
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        sync_dir(dir);
    }
    Ok(())
}

impl AppendLog {
    fn open(path: &Path, valid_len: u64, torn: bool) -> io::Result<AppendLog> {
        if torn {
            // Windows 上附加模式的控制代碼不能截斷，所以另開一個可寫的。
            let f = OpenOptions::new().write(true).open(path)?;
            f.set_len(valid_len)?;
            f.sync_all()?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        if let Some(dir) = path.parent() {
            sync_dir(dir);
        }
        Ok(AppendLog {
            path: path.to_path_buf(),
            file,
        })
    }

    /// 一次寫入整行（含換行）再 sync：崩潰時最多留下一行沒有換行的殘片，開啟時會被截掉。
    fn append(&mut self, line: &str) -> Result<(), StateError> {
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        self.file
            .write_all(buf.as_bytes())
            .and_then(|_| self.file.sync_data())
            .map_err(|e| serr("寫入狀態檔失敗", &self.path, e))
    }
}

pub struct State {
    dir: PathBuf,
    baselines: BTreeMap<String, Baseline>,
    base_log: AppendLog,
    intents: BTreeMap<u64, Intent>,
    intent_log: AppendLog,
    next_serial: u64,
}

/// 日誌行數超過現存紀錄的幾倍＋這個常數，就在開啟時壓縮。
const COMPACT_SLACK: usize = 1_000;

fn to_line<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("狀態紀錄一定能序列化")
}

impl State {
    pub fn open(dir: &Path) -> Result<State, StateError> {
        fs::create_dir_all(dir).map_err(|e| serr("無法建立狀態資料夾", dir, e))?;

        // ---- 基準 ----
        let base_path = dir.join("baseline.log");
        let (lines, valid, torn) =
            read_lines(&base_path).map_err(|e| serr("無法讀取狀態檔", &base_path, e))?;
        let mut baselines: BTreeMap<String, Baseline> = BTreeMap::new();
        for (i, l) in lines.iter().enumerate() {
            let op: BaseOp = serde_json::from_str(l).map_err(|e| {
                serr(
                    &format!("狀態檔第 {} 行壞了（檔案被改過？）", i + 1),
                    &base_path,
                    e,
                )
            })?;
            match op {
                BaseOp::Set { path, base } => {
                    let b = base
                        .into_baseline()
                        .map_err(|e| serr("狀態檔內容不對", &base_path, e))?;
                    baselines.insert(path, b);
                }
                BaseOp::Del { path } => {
                    baselines.remove(&path);
                }
            }
        }
        let mut torn_base = torn;
        if lines.len() > 2 * baselines.len() + COMPACT_SLACK {
            let compact: Vec<String> = baselines
                .iter()
                .map(|(p, b)| {
                    to_line(&BaseOp::Set {
                        path: p.clone(),
                        base: b.into(),
                    })
                })
                .collect();
            rewrite_atomically(&base_path, &compact)
                .map_err(|e| serr("無法壓縮狀態檔", &base_path, e))?;
            torn_base = false;
        }
        let valid_base = if torn_base { valid } else { 0 };
        let base_log = AppendLog::open(&base_path, valid_base, torn_base)
            .map_err(|e| serr("無法開啟狀態檔", &base_path, e))?;

        // ---- 傳輸意圖 ----
        let int_path = dir.join("intents.log");
        let (lines, valid, torn) =
            read_lines(&int_path).map_err(|e| serr("無法讀取狀態檔", &int_path, e))?;
        let mut intents: BTreeMap<u64, Intent> = BTreeMap::new();
        let mut max_serial = 0u64;
        for (i, l) in lines.iter().enumerate() {
            let op: IntentOp = serde_json::from_str(l).map_err(|e| {
                serr(
                    &format!("狀態檔第 {} 行壞了（檔案被改過？）", i + 1),
                    &int_path,
                    e,
                )
            })?;
            match op {
                IntentOp::Open {
                    serial,
                    store,
                    path,
                    expected,
                } => {
                    max_serial = max_serial.max(serial);
                    let expected = expected
                        .into_fingerprint()
                        .map_err(|e| serr("狀態檔內容不對", &int_path, e))?;
                    intents.insert(
                        serial,
                        Intent {
                            store,
                            path,
                            expected,
                        },
                    );
                }
                IntentOp::Close { serial } => {
                    intents.remove(&serial);
                }
                IntentOp::Floor { serial } => {
                    max_serial = max_serial.max(serial);
                }
            }
        }
        let next_serial = max_serial + 1;
        let mut torn_int = torn;
        if lines.len() > 2 * intents.len() + COMPACT_SLACK {
            let mut compact = vec![to_line(&IntentOp::Floor {
                serial: next_serial - 1,
            })];
            compact.extend(intents.iter().map(|(s, it)| {
                to_line(&IntentOp::Open {
                    serial: *s,
                    store: it.store.clone(),
                    path: it.path.clone(),
                    expected: (&it.expected).into(),
                })
            }));
            rewrite_atomically(&int_path, &compact)
                .map_err(|e| serr("無法壓縮狀態檔", &int_path, e))?;
            torn_int = false;
        }
        let valid_int = if torn_int { valid } else { 0 };
        let intent_log = AppendLog::open(&int_path, valid_int, torn_int)
            .map_err(|e| serr("無法開啟狀態檔", &int_path, e))?;

        Ok(State {
            dir: dir.to_path_buf(),
            baselines,
            base_log,
            intents,
            intent_log,
            next_serial,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn baselines(&self) -> &BTreeMap<String, Baseline> {
        &self.baselines
    }

    /// 先落地、再改記憶體：寫檔失敗時記憶體和檔案仍然一致。
    pub fn set_baseline(&mut self, path: &str, b: Baseline) -> Result<(), StateError> {
        self.base_log.append(&to_line(&BaseOp::Set {
            path: path.to_string(),
            base: (&b).into(),
        }))?;
        self.baselines.insert(path.to_string(), b);
        Ok(())
    }

    pub fn drop_baseline(&mut self, path: &str) -> Result<(), StateError> {
        if !self.baselines.contains_key(path) {
            return Ok(());
        }
        self.base_log.append(&to_line(&BaseOp::Del {
            path: path.to_string(),
        }))?;
        self.baselines.remove(path);
        Ok(())
    }

    /// 登記一筆傳輸意圖，回傳這次傳輸的暫存檔身分。意圖先落地，才會有暫存檔。
    pub fn open_intent(
        &mut self,
        store: &str,
        path: &str,
        expected: &Fingerprint,
    ) -> Result<StagingId, StateError> {
        let serial = self.next_serial;
        self.intent_log.append(&to_line(&IntentOp::Open {
            serial,
            store: store.to_string(),
            path: path.to_string(),
            expected: expected.into(),
        }))?;
        self.next_serial += 1;
        self.intents.insert(
            serial,
            Intent {
                store: store.to_string(),
                path: path.to_string(),
                expected: expected.clone(),
            },
        );
        Ok(StagingId::from_serial(serial))
    }

    pub fn close_intent(&mut self, id: StagingId) -> Result<(), StateError> {
        let serial = id.serial();
        if !self.intents.contains_key(&serial) {
            return Ok(());
        }
        self.intent_log
            .append(&to_line(&IntentOp::Close { serial }))?;
        self.intents.remove(&serial);
        Ok(())
    }

    pub fn open_intents(&self) -> Vec<(StagingId, Intent)> {
        self.intents
            .iter()
            .map(|(s, it)| (StagingId::from_serial(*s), it.clone()))
            .collect()
    }

    pub fn open_intent_count(&self) -> usize {
        self.intents.len()
    }

    /// 這個路徑在這兩側上有沒有沒結案的傳輸。
    pub fn intent_blocks(&self, path: &str) -> bool {
        self.intents.values().any(|it| it.path == path)
    }
}

/// 一組同步的身分：狀態資料夾只屬於這一組。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairConfig {
    pub version: u32,
    pub a: String,
    pub b: String,
    pub excludes: Vec<String>,
}

impl PairConfig {
    pub const VERSION: u32 = 1;

    /// 第一次：寫下去。之後：A、B 必須一樣，不然拒絕——拿 X 的基準去同步 Y，
    /// 會把「Y 沒有的檔案」全部讀成被刪除。排除規則可以改（改了只是路徑出現或消失，不傷資料）。
    pub fn check_or_init(dir: &Path, want: &PairConfig) -> Result<(), StateError> {
        let p = dir.join("pair.json");
        match fs::read_to_string(&p) {
            Ok(text) => {
                let have: PairConfig =
                    serde_json::from_str(&text).map_err(|e| serr("設定檔壞了", &p, e))?;
                if have.version != Self::VERSION {
                    return Err(StateError(format!(
                        "狀態資料夾的版本是 {}，這個程式只認得 {}",
                        have.version,
                        Self::VERSION
                    )));
                }
                if have.a != want.a || have.b != want.b {
                    return Err(StateError(format!(
                        "這個狀態資料夾屬於另一組同步（A={}，B={}），不是現在要同步的（A={}，B={}）。\
                         用錯會把「對面沒有的檔案」全當成被刪除；請換 --state-dir，或確認兩個路徑沒打錯。",
                        have.a, have.b, want.a, want.b
                    )));
                }
                if have.excludes != want.excludes {
                    Self::write(&p, want)?;
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::write(&p, want),
            Err(e) => Err(serr("無法讀取設定檔", &p, e)),
        }
    }

    fn write(p: &Path, c: &PairConfig) -> Result<(), StateError> {
        let json = serde_json::to_string_pretty(c).expect("設定一定能序列化");
        rewrite_atomically(p, &[json]).map_err(|e| serr("無法寫入設定檔", p, e))
    }
}

/// 同一組同步同時只能有一個程式在跑。鎖檔建立失敗＝已經有一個在跑，或上一次異常結束沒清掉。
pub struct StateLock {
    path: PathBuf,
}

impl StateLock {
    pub fn acquire(dir: &Path) -> Result<StateLock, StateError> {
        fs::create_dir_all(dir).map_err(|e| serr("無法建立狀態資料夾", dir, e))?;
        let path = dir.join("lock");
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let _ = writeln!(f, "pid {}", std::process::id());
                Ok(StateLock { path })
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(StateError(format!(
                "另一個 mcm 正在處理這一組同步，或上次異常結束沒清掉鎖。\
                 確認沒有 mcm 在跑之後，手動刪除這個檔案再試：{}",
                crate::localfs::display_path(&path)
            ))),
            Err(e) => Err(serr("無法建立鎖檔", &path, e)),
        }
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sync_core::model::HashKind;

    fn fp(n: u64) -> Fingerprint {
        Fingerprint::new(n, 100 + n as i64).with_hash(HashKind::Md5, n * 7)
    }
    fn base(n: u64) -> Baseline {
        Baseline {
            local: fp(n),
            remote: fp(n + 1000),
        }
    }

    #[test]
    fn a_fresh_directory_is_empty() {
        let d = tempfile::tempdir().unwrap();
        let s = State::open(&d.path().join("st")).unwrap();
        assert!(s.baselines().is_empty());
        assert_eq!(s.open_intent_count(), 0);
    }

    #[test]
    fn baselines_survive_a_restart_including_overwrites_and_drops() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        s.set_baseline("a", base(1)).unwrap();
        s.set_baseline("b/c", base(2)).unwrap();
        s.set_baseline("a", base(3)).unwrap();
        s.drop_baseline("b/c").unwrap();
        s.drop_baseline("never-existed").unwrap();
        s.set_baseline("名字 with \"quotes\"\nand newline", base(4))
            .unwrap();
        drop(s);
        let s = State::open(d.path()).unwrap();
        assert_eq!(s.baselines().len(), 2);
        assert_eq!(s.baselines()["a"], base(3));
        assert_eq!(s.baselines()["名字 with \"quotes\"\nand newline"], base(4));
    }

    #[test]
    fn a_torn_last_line_is_ignored_and_the_log_stays_usable() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        s.set_baseline("a", base(1)).unwrap();
        s.set_baseline("b", base(2)).unwrap();
        drop(s);
        // 模擬崩潰：最後一行寫到一半。
        let p = d.path().join("baseline.log");
        let mut text = fs::read_to_string(&p).unwrap();
        text.push_str("{\"op\":\"set\",\"path\":\"c\",\"ba");
        fs::write(&p, text).unwrap();
        let mut s = State::open(d.path()).unwrap();
        assert_eq!(s.baselines().keys().collect::<Vec<_>>(), vec!["a", "b"]);
        // 還能繼續寫，而且新的紀錄不會黏在殘片後面。
        s.set_baseline("d", base(5)).unwrap();
        drop(s);
        let s = State::open(d.path()).unwrap();
        assert_eq!(
            s.baselines().keys().collect::<Vec<_>>(),
            vec!["a", "b", "d"]
        );
        assert!(fs::read_to_string(&p).unwrap().ends_with('\n'));
    }

    #[test]
    fn every_possible_truncation_of_the_log_opens_cleanly_with_a_prefix_of_the_history() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        for i in 0..6u64 {
            s.set_baseline(&format!("p{i}"), base(i)).unwrap();
            if i % 2 == 1 {
                s.drop_baseline(&format!("p{}", i - 1)).unwrap();
            }
        }
        drop(s);
        let p = d.path().join("baseline.log");
        let full = fs::read(&p).unwrap();
        let mut last_count = 0usize;
        for cut in 0..=full.len() {
            let d2 = tempfile::tempdir().unwrap();
            fs::write(d2.path().join("baseline.log"), &full[..cut]).unwrap();
            let s = State::open(d2.path()).unwrap();
            // 截在任何位元組：結果一定是完整歷史的某個前綴重播的結果，不會 panic、不會多出奇怪的紀錄。
            let n = s.baselines().len();
            assert!(n <= 4, "cut={cut}"); // 歷史上最多同時有 4 筆（p1、p3、p4、p5）
            last_count = n;
        }
        assert_eq!(last_count, 3, "完整的日誌重播出 p1、p3、p5");
    }

    #[test]
    fn a_corrupt_complete_line_in_the_middle_refuses_to_open() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        s.set_baseline("a", base(1)).unwrap();
        s.set_baseline("b", base(2)).unwrap();
        drop(s);
        let p = d.path().join("baseline.log");
        let text = fs::read_to_string(&p).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.insert(1, "this is not json");
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        let err = State::open(d.path()).err().unwrap();
        assert!(err.0.contains("第 2 行"), "{err}");
    }

    #[test]
    fn intents_open_close_and_survive_restart_with_monotonic_serials() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        let a = s.open_intent("B", "x", &fp(1)).unwrap();
        let b = s.open_intent("A", "y", &fp(2)).unwrap();
        assert!(a < b);
        assert!(s.intent_blocks("x") && s.intent_blocks("y") && !s.intent_blocks("z"));
        s.close_intent(a).unwrap();
        s.close_intent(a).unwrap(); // 重複結案＝已完成
        assert!(!s.intent_blocks("x"));
        drop(s);
        let mut s = State::open(d.path()).unwrap();
        let open = s.open_intents();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].0, b);
        assert_eq!(open[0].1.store, "A");
        assert_eq!(open[0].1.expected, fp(2));
        let c = s.open_intent("B", "z", &fp(3)).unwrap();
        assert!(c > b, "重開之後流水號不回頭");
    }

    #[test]
    fn serials_never_repeat_even_after_everything_is_closed_and_the_log_is_compacted() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        let mut last = None;
        for i in 0..(COMPACT_SLACK as u64 + 50) {
            let id = s.open_intent("B", &format!("p{i}"), &fp(i)).unwrap();
            s.close_intent(id).unwrap();
            last = Some(id);
        }
        drop(s);
        // 開啟時會壓縮；所有意圖都結案了，日誌只剩下限。
        let mut s = State::open(d.path()).unwrap();
        assert_eq!(s.open_intent_count(), 0);
        let after = s.open_intent("B", "next", &fp(1)).unwrap();
        assert!(after > last.unwrap(), "壓縮不能讓流水號倒退");
        let lines = fs::read_to_string(d.path().join("intents.log"))
            .unwrap()
            .lines()
            .count();
        assert!(lines < 10, "壓縮之後日誌很短：{lines}");
    }

    #[test]
    fn compaction_keeps_the_baseline_table_exactly() {
        let d = tempfile::tempdir().unwrap();
        let mut s = State::open(d.path()).unwrap();
        for round in 0..30u64 {
            for i in 0..50u64 {
                s.set_baseline(&format!("f{i}"), base(round * 100 + i))
                    .unwrap();
            }
        }
        for i in 0..10u64 {
            s.drop_baseline(&format!("f{i}")).unwrap();
        }
        let expected = s.baselines().clone();
        drop(s);
        let before = fs::read_to_string(d.path().join("baseline.log"))
            .unwrap()
            .lines()
            .count();
        let s = State::open(d.path()).unwrap();
        assert_eq!(s.baselines(), &expected);
        let after = fs::read_to_string(d.path().join("baseline.log"))
            .unwrap()
            .lines()
            .count();
        assert!(
            after < before && after == expected.len(),
            "{before} -> {after}"
        );
        drop(s);
        assert_eq!(State::open(d.path()).unwrap().baselines(), &expected);
    }

    #[test]
    fn pair_config_pins_the_state_directory_to_one_pair() {
        let d = tempfile::tempdir().unwrap();
        let cfg = |a: &str, b: &str, ex: &[&str]| PairConfig {
            version: PairConfig::VERSION,
            a: a.into(),
            b: b.into(),
            excludes: ex.iter().map(|s| s.to_string()).collect(),
        };
        PairConfig::check_or_init(d.path(), &cfg("/a", "/b", &[])).unwrap();
        PairConfig::check_or_init(d.path(), &cfg("/a", "/b", &[])).unwrap();
        let err = PairConfig::check_or_init(d.path(), &cfg("/a", "/other", &[])).unwrap_err();
        assert!(err.0.contains("另一組同步"), "{err}");
        assert!(
            PairConfig::check_or_init(d.path(), &cfg("/b", "/a", &[])).is_err(),
            "A、B 對調也不行"
        );
        // 排除規則可以改，並且會記住最新的。
        PairConfig::check_or_init(d.path(), &cfg("/a", "/b", &["*.tmp"])).unwrap();
        let text = fs::read_to_string(d.path().join("pair.json")).unwrap();
        assert!(text.contains("*.tmp"));
    }

    #[test]
    fn the_lock_is_exclusive_and_released_on_drop() {
        let d = tempfile::tempdir().unwrap();
        let l = StateLock::acquire(d.path()).unwrap();
        let err = StateLock::acquire(d.path()).err().unwrap();
        assert!(err.0.contains("另一個 mcm"), "{err}");
        drop(l);
        StateLock::acquire(d.path()).unwrap();
    }
}
