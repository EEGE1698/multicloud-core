//! 左側的「本機磁碟」與「常用資料夾」。

use crate::loc::display;
use serde::Serialize;
use std::path::Path;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Drive {
    /// `C:\`（Windows）或掛載點（其他系統）。
    pub path: String,
    /// 磁碟區標籤，可能是空的。
    pub label: String,
    /// 檔案系統（NTFS、exFAT…），可能是空的。
    pub fs: String,
    pub total: u64,
    pub free: u64,
    pub removable: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    /// desktop、documents、downloads、pictures、videos、music、home。
    pub key: String,
    pub path: String,
}

fn interesting_unix_mount(p: &str) -> bool {
    p == "/"
        || p.starts_with("/mnt/")
        || p.starts_with("/media/")
        || p.starts_with("/run/media/")
        || p.starts_with("/home")
}

pub fn drives() -> Vec<Drive> {
    let mut out: Vec<Drive> = Vec::new();
    let disks = sysinfo::Disks::new_with_refreshed_list().ok();
    let list: &[sysinfo::Disk] = disks.as_deref().unwrap_or(&[]);
    for d in list {
        let path = display(d.mount_point());
        if !cfg!(windows) && !interesting_unix_mount(&path) {
            continue;
        }
        if out.iter().any(|x| x.path.eq_ignore_ascii_case(&path)) {
            continue;
        }
        out.push(Drive {
            path,
            label: d.name().to_string_lossy().into_owned(),
            fs: d.file_system().to_string_lossy().into_owned(),
            total: d.total_space(),
            free: d.available_space(),
            removable: d.is_removable(),
        });
    }
    if cfg!(windows) {
        // 網路磁碟機、光碟機不一定在上面的清單裡：每個代號試一次。
        for letter in b'C'..=b'Z' {
            let p = format!("{}:\\", letter as char);
            if out.iter().any(|d| d.path.eq_ignore_ascii_case(&p)) {
                continue;
            }
            if std::fs::metadata(&p).is_ok() {
                out.push(Drive {
                    path: p,
                    label: String::new(),
                    fs: String::new(),
                    total: 0,
                    free: 0,
                    removable: false,
                });
            }
        }
    } else if !out.iter().any(|d| d.path == "/") {
        out.push(Drive {
            path: "/".into(),
            label: String::new(),
            fs: String::new(),
            total: 0,
            free: 0,
            removable: false,
        });
    }
    out.sort_by_key(|a| a.path.to_lowercase());
    out
}

pub fn folders() -> Vec<Folder> {
    let list = [
        ("desktop", dirs::desktop_dir()),
        ("documents", dirs::document_dir()),
        ("downloads", dirs::download_dir()),
        ("pictures", dirs::picture_dir()),
        ("videos", dirs::video_dir()),
        ("music", dirs::audio_dir()),
        ("home", dirs::home_dir()),
    ];
    list.into_iter()
        .filter_map(|(k, p)| {
            let p = p?;
            p.is_dir().then(|| Folder {
                key: k.into(),
                path: display(&p),
            })
        })
        .collect()
}

/// 這個路徑所在的磁碟還剩多少空間（找掛載點最長的那一個）。
pub fn free_space_for(path: &str, drives: &[Drive]) -> Option<u64> {
    let p = Path::new(path);
    drives
        .iter()
        .filter(|d| {
            if cfg!(windows) {
                path.to_lowercase().starts_with(&d.path.to_lowercase())
            } else {
                p.starts_with(&d.path)
            }
        })
        .max_by_key(|d| d.path.len())
        .filter(|d| d.total > 0)
        .map(|d| d.free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_always_a_root_to_start_from() {
        let d = drives();
        assert!(!d.is_empty());
        if !cfg!(windows) {
            assert!(d.iter().any(|x| x.path == "/"));
        }
    }

    #[test]
    fn free_space_picks_the_most_specific_mount() {
        let ds = vec![
            Drive {
                path: "/".into(),
                label: String::new(),
                fs: String::new(),
                total: 100,
                free: 10,
                removable: false,
            },
            Drive {
                path: "/mnt/data".into(),
                label: String::new(),
                fs: String::new(),
                total: 100,
                free: 70,
                removable: false,
            },
        ];
        if !cfg!(windows) {
            assert_eq!(free_space_for("/mnt/data/x", &ds), Some(70));
            assert_eq!(free_space_for("/home/x", &ds), Some(10));
        }
    }
}
