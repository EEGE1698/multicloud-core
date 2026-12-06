//! 位置：本機路徑，或某個雲端帳號裡的路徑。介面、傳輸佇列、同步配對都用同一種表示。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "fs", rename_all = "lowercase")]
pub enum Loc {
    /// 本機。`path` 是顯示用的完整路徑（Windows 不帶 `\\?\`）；空字串＝「此電腦」（列出磁碟機）。
    Local { path: String },
    /// 雲端帳號（rclone 遠端名稱）裡的路徑，用 `/` 分層，空字串＝帳號根目錄。
    Remote { remote: String, path: String },
}

impl Loc {
    pub fn local(p: impl Into<String>) -> Loc {
        Loc::Local { path: p.into() }
    }

    pub fn is_computer(&self) -> bool {
        matches!(self, Loc::Local { path } if path.is_empty())
    }

    /// 給人看的字串：本機是完整路徑，雲端是 `帳號:路徑`。
    pub fn display(&self) -> String {
        match self {
            Loc::Local { path } if path.is_empty() => "此電腦".into(),
            Loc::Local { path } => path.clone(),
            Loc::Remote { remote, path } => format!("{remote}:{path}"),
        }
    }

    /// 最後一層的名字（根目錄就是它自己）。
    pub fn name(&self) -> String {
        match self {
            Loc::Local { path } => Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone()),
            Loc::Remote { remote, path } => path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| remote.clone()),
        }
    }

    /// 上一層。磁碟機根目錄的上一層是「此電腦」；「此電腦」與雲端帳號根目錄沒有上一層。
    pub fn parent(&self) -> Option<Loc> {
        match self {
            Loc::Local { path } if path.is_empty() => None,
            Loc::Local { path } => Some(match Path::new(path).parent() {
                Some(p) if !p.as_os_str().is_empty() => Loc::local(display(p)),
                _ => Loc::local(""),
            }),
            Loc::Remote { path, .. } if path.is_empty() => None,
            Loc::Remote { remote, path } => Some(Loc::Remote {
                remote: remote.clone(),
                path: path
                    .rsplit_once('/')
                    .map(|(p, _)| p.to_string())
                    .unwrap_or_default(),
            }),
        }
    }

    pub fn join(&self, name: &str) -> Loc {
        match self {
            Loc::Local { path } => Loc::local(display(&Path::new(path).join(name))),
            Loc::Remote { remote, path } if path.is_empty() => Loc::Remote {
                remote: remote.clone(),
                path: name.to_string(),
            },
            Loc::Remote { remote, path } => Loc::Remote {
                remote: remote.clone(),
                path: format!("{path}/{name}"),
            },
        }
    }

    /// 本機位置的檔案系統路徑；雲端位置回傳 `None`。
    pub fn local_path(&self) -> Option<PathBuf> {
        match self {
            Loc::Local { path } if !path.is_empty() => Some(fs_path(path)),
            _ => None,
        }
    }
}

/// 顯示用路徑：Windows 去掉 `\\?\` 前綴。
pub fn display(p: &Path) -> String {
    mcm::localfs::display_path(p)
}

/// 顯示用路徑 → 檔案系統路徑。Windows 補上 `\\?\` 長路徑前綴（超過 260 字的路徑才打得開），
/// 並把 `/` 換成 `\`（`\\?\` 路徑不接受 `/`）。
pub fn fs_path(display: &str) -> PathBuf {
    if !cfg!(windows) {
        return PathBuf::from(display);
    }
    let s = display.replace('/', "\\");
    if s.starts_with(r"\\?\") {
        return PathBuf::from(s);
    }
    let b = s.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        return PathBuf::from(format!(r"\\?\{s}"));
    }
    if let Some(unc) = s.strip_prefix(r"\\") {
        return PathBuf::from(format!(r"\\?\UNC\{unc}"));
    }
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_parents_walk_up_to_the_computer() {
        let l = Loc::local("/home/user/docs");
        assert_eq!(l.parent(), Some(Loc::local("/home/user")));
        assert_eq!(Loc::local("/home").parent(), Some(Loc::local("/")));
        assert_eq!(Loc::local("/").parent(), Some(Loc::local("")));
        assert_eq!(Loc::local("").parent(), None);
        assert!(Loc::local("").is_computer());
    }

    #[test]
    fn names_and_joins() {
        let l = Loc::local("/home/user");
        assert_eq!(l.name(), "user");
        assert_eq!(l.join("a b.txt"), Loc::local("/home/user/a b.txt"));
        let r = Loc::Remote {
            remote: "gdrive".into(),
            path: String::new(),
        };
        assert_eq!(r.name(), "gdrive");
        let r2 = r.join("影片").join("2026");
        assert_eq!(r2.display(), "gdrive:影片/2026");
        assert_eq!(r2.name(), "2026");
        assert_eq!(r2.parent(), Some(r.join("影片")));
        assert_eq!(r.join("影片").parent(), Some(r.clone()));
        assert_eq!(r.parent(), None);
    }

    #[test]
    fn locations_serialize_with_a_tag() {
        let j = serde_json::to_value(Loc::local("/x")).unwrap();
        assert_eq!(j, serde_json::json!({"fs": "local", "path": "/x"}));
        let back: Loc = serde_json::from_value(j).unwrap();
        assert_eq!(back, Loc::local("/x"));
    }
}
