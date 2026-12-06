//! 介面設定（語言、主題、驗證、同時工作數、我的最愛…），存成設定資料夾裡的 `settings.json`。
//! 檔案讀不懂時不刪它：改名成 `settings.json.bad-<時間>` 留著，再用預設值。

use crate::loc::Loc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `zh-TW` 或 `en`。
    pub language: String,
    /// `system`、`light`、`dark`。
    pub theme: String,
    /// 複製完再讀一次目的檔核對雜湊（搬移一律驗證，不受這個影響）。
    pub verify_copies: bool,
    /// 同時進行的工作數（1–8）。
    pub max_jobs: usize,
    pub show_hidden: bool,
    /// 放進回收區之前先問一次。
    pub confirm_recycle: bool,
    /// 關掉視窗時，還有工作在跑就縮到系統匣繼續跑。
    pub close_to_tray: bool,
    pub favorites: Vec<Loc>,
    pub left: Option<Loc>,
    pub right: Option<Loc>,
    /// 雲端傳輸：一個工作裡同時傳幾個檔案（1–16）。MEGA、百度另有更低的上限。
    pub cloud_transfers: usize,
    /// 雲端上傳、下載限速（MB/s，0＝不限）。
    pub limit_up_mbps: f64,
    pub limit_down_mbps: f64,
    /// 自動同步（排程、即時、接續）跑完時通知：problems＝有問題才通知、always、never。
    pub notify: String,
    /// 登入 Windows 時自動在背景啟動（排程才會在你沒開視窗時跑）。
    pub start_with_windows: bool,
    /// 拖放：explorer＝跟檔案總管一樣（同一顆碟／同一個雲端帳號搬移，否則複製）；copy＝一律複製。
    /// 兩種都可以按 Ctrl 強制複製、Shift 強制搬移。
    pub drag_mode: String,
    /// 下載中心的預設下載資料夾（空白＝系統的「下載」資料夾）。
    pub download_dir: String,
    /// 下載中心同時跑幾個任務（1–8）。
    pub dl_concurrent: usize,
    /// 下載到雲端時，本機暫存保留幾小時（0＝上傳驗證完就清掉；最多一年）。
    pub dl_cache_hours: u64,
    /// 影音預設：video／audio_m4a／audio_mp3。
    pub dl_media_mode: String,
    /// 影片最高解析度（高度）。
    pub dl_max_height: u32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            language: "zh-TW".into(),
            theme: "system".into(),
            verify_copies: true,
            max_jobs: 2,
            show_hidden: false,
            confirm_recycle: true,
            close_to_tray: true,
            favorites: Vec::new(),
            left: None,
            right: None,
            cloud_transfers: 4,
            limit_up_mbps: 0.0,
            limit_down_mbps: 0.0,
            notify: "problems".into(),
            start_with_windows: false,
            drag_mode: "explorer".into(),
            download_dir: String::new(),
            dl_concurrent: 3,
            dl_cache_hours: 168,
            dl_media_mode: "video".into(),
            dl_max_height: 1080,
        }
    }
}

impl Settings {
    /// 套用介面送來的部分設定；不認得的欄位或不合法的值回傳錯誤，整包不套用。
    pub fn patched(&self, patch: &Value) -> Result<Settings, String> {
        let Some(obj) = patch.as_object() else {
            return Err("設定要是物件".into());
        };
        let mut merged = serde_json::to_value(self).map_err(|e| e.to_string())?;
        for (k, v) in obj {
            if merged.get(k).is_none() {
                return Err(format!("不認得的設定：{k}"));
            }
            merged[k] = v.clone();
        }
        let s: Settings =
            serde_json::from_value(merged).map_err(|e| format!("設定格式不對：{e}"))?;
        if !matches!(s.language.as_str(), "zh-TW" | "en") {
            return Err(format!("不支援的語言：{}", s.language));
        }
        if !matches!(s.theme.as_str(), "system" | "light" | "dark") {
            return Err(format!("不支援的主題：{}", s.theme));
        }
        if !(1..=8).contains(&s.max_jobs) {
            return Err("同時工作數要在 1 到 8 之間".into());
        }
        if !(1..=16).contains(&s.cloud_transfers) {
            return Err("雲端同時傳輸的檔案數要在 1 到 16 之間".into());
        }
        if !["explorer", "copy"].contains(&s.drag_mode.as_str()) {
            return Err("拖放方式只能是 explorer 或 copy".into());
        }
        if !["problems", "always", "never"].contains(&s.notify.as_str()) {
            return Err("通知只能是 problems、always、never".into());
        }
        for v in [s.limit_up_mbps, s.limit_down_mbps] {
            if !(v.is_finite() && v >= 0.0) {
                return Err("限速要是 0（不限）或正數".into());
            }
        }
        if !(1..=8).contains(&s.dl_concurrent) {
            return Err("同時下載數要在 1 到 8 之間".into());
        }
        if s.dl_cache_hours > 8760 {
            return Err("暫存最多保留 8760 小時（一年）".into());
        }
        if !["video", "audio_m4a", "audio_mp3"].contains(&s.dl_media_mode.as_str()) {
            return Err("影音預設只能是 video、audio_m4a、audio_mp3".into());
        }
        if !(144..=4320).contains(&s.dl_max_height) {
            return Err("影片解析度要在 144 到 4320 之間".into());
        }
        Ok(s)
    }

    /// 下載限速（位元組／秒，0＝不限）。
    pub fn down_bps(&self) -> u64 {
        sync_core::net::bwlimit::Rate::mbps(self.limit_up_mbps, self.limit_down_mbps)
            .ok()
            .and_then(|r| r.down())
            .unwrap_or(0)
    }

    /// 上傳限速（位元組／秒，0＝不限）。
    pub fn up_bps(&self) -> u64 {
        sync_core::net::bwlimit::Rate::mbps(self.limit_up_mbps, self.limit_down_mbps)
            .ok()
            .and_then(|r| r.up())
            .unwrap_or(0)
    }

    /// 下載資料夾（沒設就用系統的「下載」資料夾）。
    pub fn download_folder(&self) -> String {
        if !self.download_dir.trim().is_empty() {
            return self.download_dir.trim().to_string();
        }
        dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .map(|p| crate::loc::display(&p))
            .unwrap_or_default()
    }

    pub fn media_defaults(&self) -> crate::ytdlp::MediaOptions {
        crate::ytdlp::MediaOptions {
            mode: match self.dl_media_mode.as_str() {
                "audio_m4a" => crate::ytdlp::MediaMode::AudioM4a,
                "audio_mp3" => crate::ytdlp::MediaMode::AudioMp3,
                _ => crate::ytdlp::MediaMode::Video,
            },
            max_height: self.dl_max_height,
            playlist: false,
        }
    }

    /// 雲端限速，換成 rclone `core/bwlimit` 的格式。
    pub fn rclone_rate(&self) -> String {
        sync_core::net::bwlimit::Rate::mbps(self.limit_up_mbps, self.limit_down_mbps)
            .map(|r| r.to_rclone_rate())
            .unwrap_or_else(|_| "off".into())
    }
}

pub struct SettingsStore {
    path: PathBuf,
    cur: RwLock<Settings>,
}

impl SettingsStore {
    pub fn open(dir: &Path) -> SettingsStore {
        let path = dir.join("settings.json");
        let cur = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
                Ok(s) => s,
                Err(_) => {
                    let bad = path.with_extension(format!(
                        "json.bad-{}",
                        mcm::localfs::utc_stamp(now_secs())
                    ));
                    let _ = fs::rename(&path, bad);
                    Settings::default()
                }
            },
            Err(_) => Settings::default(),
        };
        SettingsStore {
            path,
            cur: RwLock::new(cur),
        }
    }

    pub fn get(&self) -> Settings {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update(
        &self,
        f: impl FnOnce(&Settings) -> Result<Settings, String>,
    ) -> Result<Settings, String> {
        let mut g = self.cur.write().unwrap_or_else(|e| e.into_inner());
        let next = f(&g)?;
        save_json(&self.path, &next).map_err(|e| format!("設定存不進去：{e}"))?;
        *g = next.clone();
        Ok(next)
    }
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 寫到暫存檔、fsync、再換上正式名。只用在程式自己的設定檔上。
pub fn save_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(v).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patches_are_validated_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let st = SettingsStore::open(dir.path());
        assert_eq!(st.get(), Settings::default());
        st.update(|s| s.patched(&json!({"language": "en", "max_jobs": 4})))
            .unwrap();
        assert!(st.update(|s| s.patched(&json!({"max_jobs": 0}))).is_err());
        assert!(st.update(|s| s.patched(&json!({"nonsense": 1}))).is_err());
        assert!(st.update(|s| s.patched(&json!({"theme": "neon"}))).is_err());
        let again = SettingsStore::open(dir.path());
        assert_eq!(again.get().language, "en");
        assert_eq!(again.get().max_jobs, 4);
    }

    #[test]
    fn an_unreadable_settings_file_is_kept_aside_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), b"{ not json").unwrap();
        let st = SettingsStore::open(dir.path());
        assert_eq!(st.get(), Settings::default());
        let kept: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("settings.json.bad-"))
            .collect();
        assert_eq!(kept.len(), 1);
    }
}
