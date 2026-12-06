//! 一組同步（A、B 兩個資料夾）的準備工作：路徑檢查、狀態資料夾、設定比對、鎖、建立執行器。
//! 命令列與介面共用同一份，兩邊的規則與訊息才會一致。

use crate::backend::SystemClock;
use crate::engine::{local_guard, NoProbe, Probe, Session};
use crate::ignore::IgnoreRules;
use crate::localfs::{display_path, LocalStore};
use crate::state::{PairConfig, State, StateError, StateLock};
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use sync_core::model::HashKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupError {
    /// 使用者給的資料夾或選項有問題（命令列結束碼 2）。
    Usage(String),
    /// 環境或狀態檔出問題（命令列結束碼 3）。
    Failed(String),
}

impl SetupError {
    pub fn message(&self) -> &str {
        match self {
            SetupError::Usage(m) | SetupError::Failed(m) => m,
        }
    }
}

impl From<StateError> for SetupError {
    fn from(e: StateError) -> SetupError {
        SetupError::Failed(e.0)
    }
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// 打開並正規化一個資料夾路徑。不會自動建立資料夾。
pub fn canonical_dir(arg: &str, which: &str) -> Result<PathBuf, SetupError> {
    let p = Path::new(arg);
    let c = std::fs::canonicalize(p).map_err(|e| {
        SetupError::Usage(format!(
            "{which} 資料夾打不開：{arg}（{e}）。mcm 不會自動建立資料夾，請先建好或檢查路徑有沒有打錯。"
        ))
    })?;
    if !c.is_dir() {
        return Err(SetupError::Usage(format!("{which} 不是資料夾：{arg}")));
    }
    Ok(c)
}

/// 這一組的代號：A、B 正規化後路徑的 SHA-1 前 8 位元組。順序不同就是不同的一組。
pub fn pair_id(a: &Path, b: &Path) -> String {
    let mut h = Sha1::new();
    h.update(display_path(a).as_bytes());
    h.update(b"\n");
    h.update(display_path(b).as_bytes());
    let d = h.finalize();
    d[..8].iter().map(|x| format!("{x:02x}")).collect()
}

/// 預設的狀態資料夾根：Windows 是 `%LOCALAPPDATA%\mcm`，其他是 `$XDG_STATE_HOME/mcm` 或 `~/.local/state/mcm`。
pub fn default_state_base() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
    };
    base.map(|b| b.join("mcm"))
}

pub fn default_state_dir(a: &Path, b: &Path) -> Result<PathBuf, SetupError> {
    let base = default_state_base().ok_or_else(|| {
        SetupError::Usage("找不到存放同步紀錄的位置，請用 --state-dir 指定一個資料夾".into())
    })?;
    Ok(base.join("pairs").join(pair_id(a, b)))
}

pub fn utf16_len(p: &Path) -> usize {
    display_path(p).encode_utf16().count()
}

/// 檢查好、鎖住的一組。鎖跟著這個值走：值丟掉，鎖就放開。
pub struct PreparedPair {
    pub a_root: PathBuf,
    pub b_root: PathBuf,
    pub state_dir: PathBuf,
    pub rules: IgnoreRules,
    _lock: StateLock,
}

/// A、B 不能相同或互相包含；狀態資料夾不能在 A、B 裡面；這個狀態資料夾只屬於這一組；拿到鎖。
pub fn prepare(
    a: &str,
    b: &str,
    excludes: &[String],
    state_dir: Option<&Path>,
) -> Result<PreparedPair, SetupError> {
    let a_root = canonical_dir(a, "A")?;
    let b_root = canonical_dir(b, "B")?;
    if a_root.starts_with(&b_root) || b_root.starts_with(&a_root) {
        return Err(SetupError::Usage(
            "A 和 B 不能是同一個資料夾，也不能一個包著另一個（會把對方的內容當成自己的）".into(),
        ));
    }
    let state_dir = match state_dir {
        Some(d) => d.to_path_buf(),
        None => default_state_dir(&a_root, &b_root)?,
    };
    std::fs::create_dir_all(&state_dir).map_err(|e| {
        SetupError::Failed(format!(
            "無法建立狀態資料夾 {}：{e}",
            display_path(&state_dir)
        ))
    })?;
    let state_dir = std::fs::canonicalize(&state_dir).unwrap_or(state_dir);
    if state_dir.starts_with(&a_root) || state_dir.starts_with(&b_root) {
        return Err(SetupError::Usage(
            "狀態資料夾不能放在 A 或 B 裡面（它會被當成要同步的內容）".into(),
        ));
    }
    let rules = IgnoreRules::new(excludes);
    PairConfig::check_or_init(
        &state_dir,
        &PairConfig {
            version: PairConfig::VERSION,
            a: display_path(&a_root),
            b: display_path(&b_root),
            excludes: rules.user_patterns(),
        },
    )?;
    let lock = StateLock::acquire(&state_dir)?;
    Ok(PreparedPair {
        a_root,
        b_root,
        state_dir,
        rules,
        _lock: lock,
    })
}

impl PreparedPair {
    /// 建立執行器（含雜湊快取、狀態日誌、保險絲）。
    pub fn session(&self) -> Result<Session, SetupError> {
        self.session_with_probe(Rc::new(NoProbe))
    }

    /// 同上，但用指定的探針（介面用它來取消：取消＝在步驟之間停下，跟崩潰一樣安全）。
    pub fn session_with_probe(&self, probe: Rc<dyn Probe>) -> Result<Session, SetupError> {
        let kinds = vec![HashKind::Md5];
        let mk = |label: &str, root: &Path, cache: &str| -> Result<Box<LocalStore>, SetupError> {
            Ok(Box::new(
                LocalStore::new(label, root.to_path_buf(), kinds.clone(), self.rules.clone())
                    .map_err(SetupError::Failed)?
                    .with_cache_file(self.state_dir.join(cache)),
            ))
        };
        let a = mk("A", &self.a_root, "hashcache-a.json")?;
        let b = mk("B", &self.b_root, "hashcache-b.json")?;
        let state = State::open(&self.state_dir)?;
        Ok(Session::new(
            a,
            b,
            state,
            local_guard(utf16_len(&self.a_root)),
            probe,
            Rc::new(SystemClock),
        ))
    }
}
