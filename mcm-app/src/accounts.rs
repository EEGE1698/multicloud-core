//! 雲端帳號：服務清單、新增（登入）、移除。
//!
//! 帳號存在程式自己的 rclone 設定檔裡（`<設定資料夾>/rclone/rclone.conf`，不碰你原本的 rclone 設定）；
//! `accounts.json` 另外記「這是哪一種服務」（例如百度是經 OpenList 的 WebDAV，光看 rclone 類型分不出來）。
//! 移除帳號只移除設定，雲端上的檔案不會動；移除前那一段設定會附加到 `removed-accounts.conf` 留底。

use crate::error::ApiError;
use crate::jobs::JobCtx;
use crate::rclone::{check_remote_name, Rclone};
use crate::settings::{now_secs, save_json};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Serialize, Clone, Copy)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub label_en: &'static str,
    /// 輸入時遮住（密碼）。
    pub secret: bool,
    pub required: bool,
    pub default: &'static str,
    /// 放在「進階」裡，平常不用填。
    pub advanced: bool,
}

#[derive(Serialize, Clone, Copy)]
pub struct Service {
    pub id: &'static str,
    /// rclone 的後端類型。
    pub kind: &'static str,
    pub label: &'static str,
    pub label_en: &'static str,
    /// 要開瀏覽器登入。
    pub oauth: bool,
    pub fields: &'static [Field],
    /// 固定帶上的設定。
    #[serde(skip)]
    pub fixed: &'static [(&'static str, &'static str)],
    pub note: &'static str,
    pub note_en: &'static str,
    /// 這家同時傳輸的上限（太多會被封鎖或限速）。
    pub max_transfers: Option<usize>,
}

const fn f(key: &'static str, label: &'static str, label_en: &'static str) -> Field {
    Field {
        key,
        label,
        label_en,
        secret: false,
        required: true,
        default: "",
        advanced: false,
    }
}

const fn secret(mut x: Field) -> Field {
    x.secret = true;
    x
}

const fn optional(mut x: Field) -> Field {
    x.required = false;
    x
}

const fn advanced(mut x: Field) -> Field {
    x.required = false;
    x.advanced = true;
    x
}

const fn with_default(mut x: Field, d: &'static str) -> Field {
    x.default = d;
    x
}

const OAUTH_FIELDS: &[Field] = &[
    advanced(f("client_id", "用戶端 ID（自己申請的，可不填）", "Client ID (your own, optional)")),
    advanced(secret(f("client_secret", "用戶端密鑰（可不填）", "Client secret (optional)"))),
];

pub const SERVICES: &[Service] = &[
    Service {
        id: "gdrive",
        kind: "drive",
        label: "Google Drive",
        label_en: "Google Drive",
        oauth: true,
        fields: OAUTH_FIELDS,
        fixed: &[],
        note: "會開啟瀏覽器，登入 Google 帳號並按「允許」。",
        note_en: "A browser window opens: sign in to Google and click Allow.",
        max_transfers: None,
    },
    Service {
        id: "onedrive",
        kind: "onedrive",
        label: "OneDrive",
        label_en: "OneDrive",
        oauth: true,
        fields: OAUTH_FIELDS,
        fixed: &[],
        note: "會開啟瀏覽器，登入 Microsoft 帳號並按「接受」。",
        note_en: "A browser window opens: sign in to Microsoft and click Accept.",
        max_transfers: None,
    },
    Service {
        id: "dropbox",
        kind: "dropbox",
        label: "Dropbox",
        label_en: "Dropbox",
        oauth: true,
        fields: OAUTH_FIELDS,
        fixed: &[],
        note: "會開啟瀏覽器，登入 Dropbox 並按「允許」。",
        note_en: "A browser window opens: sign in to Dropbox and click Allow.",
        max_transfers: None,
    },
    Service {
        id: "pikpak",
        kind: "pikpak",
        label: "PikPak",
        label_en: "PikPak",
        oauth: false,
        fields: &[
            f("user", "帳號（Email 或手機）", "Account (email or phone)"),
            secret(f("pass", "密碼", "Password")),
        ],
        fixed: &[],
        note: "需要 rclone 1.62 以上。PikPak 沒有公開的 API，偶爾會要求重新登入。",
        note_en: "Needs rclone 1.62+. PikPak has no public API and may ask you to sign in again.",
        max_transfers: None,
    },
    Service {
        id: "mega",
        kind: "mega",
        label: "MEGA",
        label_en: "MEGA",
        oauth: false,
        fields: &[
            f("user", "帳號（Email）", "Account (email)"),
            secret(f("pass", "密碼", "Password")),
            optional(f("2fa", "兩步驟驗證碼（有開才填）", "2FA code (if enabled)")),
        ],
        fixed: &[],
        note: "第一次用之前，先用瀏覽器正常登入 MEGA 一次。MEGA 會直接封鎖太頻繁的登入，所以同時傳輸固定為 2 個。",
        note_en: "Sign in to MEGA in a browser once first. MEGA blocks heavy use, so transfers are capped at 2.",
        max_transfers: Some(2),
    },
    Service {
        id: "baidu",
        kind: "webdav",
        label: "百度網盤（經 OpenList）",
        label_en: "Baidu Netdisk (via OpenList)",
        oauth: false,
        fields: &[
            with_default(f("url", "OpenList 的 WebDAV 網址", "OpenList WebDAV URL"), "http://127.0.0.1:5244/dav"),
            f("user", "OpenList 帳號", "OpenList user"),
            secret(f("pass", "OpenList 密碼", "OpenList password")),
        ],
        fixed: &[("vendor", "other")],
        note: "先裝好 OpenList 並在裡面加入百度網盤儲存，這裡填 OpenList 的 WebDAV 位址與帳密。百度一般帳號下載並行超過 1 會被限速，所以同時傳輸固定為 1 個。",
        note_en: "Install OpenList and add Baidu storage there first. Baidu throttles parallel downloads, so transfers are capped at 1.",
        max_transfers: Some(1),
    },
    Service {
        id: "webdav",
        kind: "webdav",
        label: "WebDAV",
        label_en: "WebDAV",
        oauth: false,
        fields: &[
            f("url", "網址", "URL"),
            optional(f("user", "帳號", "User")),
            optional(secret(f("pass", "密碼", "Password"))),
        ],
        fixed: &[("vendor", "other")],
        note: "NAS、OpenList／AList、Nextcloud 等提供 WebDAV 的服務。",
        note_en: "NAS, OpenList/AList, Nextcloud and other WebDAV servers.",
        max_transfers: None,
    },
    Service {
        id: "sftp",
        kind: "sftp",
        label: "SFTP",
        label_en: "SFTP",
        oauth: false,
        fields: &[
            f("host", "主機", "Host"),
            f("user", "帳號", "User"),
            optional(secret(f("pass", "密碼", "Password"))),
            advanced(f("port", "連接埠", "Port")),
            advanced(f("key_file", "私鑰檔案路徑", "Private key file")),
        ],
        fixed: &[],
        note: "",
        note_en: "",
        max_transfers: None,
    },
    Service {
        id: "ftp",
        kind: "ftp",
        label: "FTP",
        label_en: "FTP",
        oauth: false,
        fields: &[
            f("host", "主機", "Host"),
            optional(f("user", "帳號", "User")),
            optional(secret(f("pass", "密碼", "Password"))),
            advanced(f("port", "連接埠", "Port")),
        ],
        fixed: &[],
        note: "",
        note_en: "",
        max_transfers: None,
    },
    Service {
        id: "other",
        kind: "",
        label: "其他（rclone 類型，進階）",
        label_en: "Other (rclone type, advanced)",
        oauth: false,
        fields: &[
            f("type", "rclone 類型（例如 box、pcloud、s3）", "rclone type (e.g. box, pcloud, s3)"),
            optional(f("params", "設定（一行一個 key=value）", "Options (one key=value per line)")),
        ],
        fixed: &[],
        note: "需要瀏覽器登入的類型（例如 box、pcloud）也會自動開啟瀏覽器。",
        note_en: "Types that need a browser sign-in (e.g. box, pcloud) open a browser too.",
        max_transfers: None,
    },
];

pub fn service(id: &str) -> Option<&'static Service> {
    SERVICES.iter().find(|s| s.id == id)
}

/// 從 rclone 類型猜服務（`accounts.json` 沒記到的帳號，例如手動加的）。
fn guess_service(kind: &str) -> &'static str {
    SERVICES
        .iter()
        .find(|s| s.kind == kind && s.id != "baidu")
        .map(|s| s.id)
        .unwrap_or("other")
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Account {
    pub name: String,
    /// rclone 類型。
    pub kind: String,
    /// 服務代號（`SERVICES` 的 id）。
    pub service: String,
}

pub struct Accounts {
    meta_path: PathBuf,
    meta: Mutex<BTreeMap<String, String>>,
    /// 同一時間只能有一個登入（rclone 的登入網頁固定用同一個連接埠）。
    login: Mutex<()>,
}

impl Accounts {
    pub fn open(config_dir: &std::path::Path) -> Accounts {
        let meta_path = config_dir.join("accounts.json");
        let meta = std::fs::read(&meta_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Accounts {
            meta_path,
            meta: Mutex::new(meta),
            login: Mutex::new(()),
        }
    }

    fn save(&self, m: &BTreeMap<String, String>) {
        let _ = save_json(&self.meta_path, m);
    }

    pub fn list(&self, rc: &Rclone) -> Vec<Account> {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        rc.remotes()
            .into_iter()
            .map(|(name, kind)| Account {
                service: meta
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| guess_service(&kind).to_string()),
                name,
                kind,
            })
            .collect()
    }

    pub fn get(&self, rc: &Rclone, name: &str) -> Option<Account> {
        self.list(rc).into_iter().find(|a| a.name == name)
    }

    /// 這個帳號同時傳輸的上限。
    pub fn max_transfers(&self, rc: &Rclone, name: &str) -> Option<usize> {
        self.get(rc, name)
            .and_then(|a| service(&a.service))
            .and_then(|s| s.max_transfers)
    }

    /// 新增帳號（在背景工作裡跑：要登入的會開瀏覽器等你）。
    pub fn add(
        &self,
        rc: &Rclone,
        ctx: &JobCtx,
        name: &str,
        service_id: &str,
        values: &HashMap<String, String>,
    ) -> Result<Option<Value>, String> {
        let _one = self
            .login
            .try_lock()
            .map_err(|_| "已經有另一個帳號正在登入，等它完成再試".to_string())?;
        check_remote_name(name)?;
        if rc.remotes().iter().any(|(n, _)| n == name) {
            return Err(format!("已經有叫「{name}」的帳號"));
        }
        let svc = service(service_id).ok_or_else(|| format!("不認得的服務：{service_id}"))?;
        let (kind, mut params) = build_params(svc, values)?;
        ctx.set_running();
        ctx.set_message("檢查 rclone…");
        let pw = rc
            .password_options(&kind)
            .map_err(|e| e.message)?
            .ok_or_else(|| {
                format!("這個 rclone 版本不支援「{kind}」；到「新增帳號」按「下載最新版 rclone」再試")
            })?;
        for (k, v) in params.iter_mut() {
            if pw.iter().any(|p| p == k) && !v.is_empty() {
                *v = rc.obscure(v).map_err(|e| e.message)?;
            }
        }
        let mut args = vec!["config".to_string(), "create".to_string(), name.to_string(), kind.clone()];
        args.extend(params.iter().map(|(k, v)| format!("{k}={v}")));
        args.push("--no-obscure".into());
        let oauth = svc.oauth || kind_needs_browser(&kind);
        ctx.set_message(if oauth {
            "正在開啟瀏覽器：請登入並授權，完成後回到這裡"
        } else {
            "登入中…"
        });
        let token = ctx.cancel_token();
        let mut on_line = |l: &str| {
            if let Some(i) = l.find("http://127.0.0.1:") {
                let url: String = l[i..].chars().take_while(|c| !c.is_whitespace()).collect();
                ctx.set_message(&format!("請在瀏覽器完成登入。瀏覽器沒有自動開啟的話，打開這個網址：{url}"));
            }
        };
        let timeout = Duration::from_secs(if oauth { 600 } else { 120 });
        let run = rc.run_cli(&args, None, timeout, &|| token.is_cancelled(), &mut on_line);
        let cleanup = || {
            if rc.remotes().iter().any(|(n, _)| n == name) {
                let _ = rc.run_cli(
                    &["config".into(), "delete".into(), name.to_string()],
                    None,
                    Duration::from_secs(30),
                    &|| false,
                    &mut |_| {},
                );
            }
        };
        let (ok, out) = match run {
            Ok(r) => r,
            Err(e) => {
                cleanup();
                return Err(e.message);
            }
        };
        if !ok {
            cleanup();
            return Err(format!("新增失敗：{}", error_lines(&out)));
        }
        ctx.set_message("確認登入成功…");
        if let Err(e) = rc.rc("operations/list", json!({"fs": format!("{name}:"), "remote": ""})) {
            cleanup();
            return Err(format!("登入失敗，帳號沒有加入：{}", e.message));
        }
        {
            let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            m.insert(name.to_string(), svc.id.to_string());
            self.save(&m);
        }
        ctx.set_message("");
        Ok(Some(json!({"name": name, "kind": kind, "service": svc.id})))
    }

    /// 移除帳號：只移除設定（先留底），雲端上的檔案不會動。
    pub fn remove(&self, rc: &Rclone, name: &str) -> Result<(), ApiError> {
        let Some(section) = rc.section_text(name) else {
            return Err(ApiError::new("not_found", "找不到這個帳號"));
        };
        let backup = rc.data_dir.join("removed-accounts.conf");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&backup)
                .map_err(|e| ApiError::io("留底失敗，沒有移除", &crate::loc::display(&backup), &e))?;
            writeln!(f, "# 移除於 {}（要加回來：把這一段貼回 rclone.conf）", mcm::localfs::utc_stamp(now_secs()))
                .and_then(|_| f.write_all(section.as_bytes()))
                .and_then(|_| writeln!(f))
                .and_then(|_| f.sync_all())
                .map_err(|e| ApiError::io("留底失敗，沒有移除", &crate::loc::display(&backup), &e))?;
        }
        let (ok, out) = rc.run_cli(
            &["config".into(), "delete".into(), name.to_string()],
            None,
            Duration::from_secs(30),
            &|| false,
            &mut |_| {},
        )?;
        if !ok || rc.remotes().iter().any(|(n, _)| n == name) {
            return Err(ApiError::new("rclone", format!("移除失敗：{}", error_lines(&out))));
        }
        let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        m.remove(name);
        self.save(&m);
        Ok(())
    }
}

/// 這些類型雖然不在服務清單裡，也是開瀏覽器登入的。
fn kind_needs_browser(kind: &str) -> bool {
    matches!(
        kind,
        "drive" | "onedrive" | "dropbox" | "box" | "pcloud" | "yandex" | "googlephotos" | "zoho" | "hidrive" | "premiumizeme" | "putio" | "sharefile" | "jottacloud"
    )
}

/// 服務＋你填的值 → （rclone 類型，設定）。空的選填項目不帶。
fn build_params(svc: &Service, values: &HashMap<String, String>) -> Result<(String, Vec<(String, String)>), String> {
    let get = |k: &str| values.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
    if svc.id == "other" {
        let kind = get("type").to_lowercase();
        if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err("rclone 類型只能是英文字母、數字（例如 box、pcloud）".into());
        }
        let mut params = Vec::new();
        for line in values.get("params").map(String::as_str).unwrap_or("").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line
                .split_once('=')
                .ok_or_else(|| format!("這一行看不懂（要 key=value）：{line}"))?;
            let k = k.trim();
            if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(format!("設定名稱只能是英文字母、數字、底線：{k}"));
            }
            params.push((k.to_string(), v.trim().to_string()));
        }
        return Ok((kind, params));
    }
    let mut params: Vec<(String, String)> = svc
        .fixed
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for fd in svc.fields {
        let mut v = get(fd.key);
        if v.is_empty() {
            v = fd.default.to_string();
        }
        if v.is_empty() {
            if fd.required {
                return Err(format!("請填「{}」", fd.label));
            }
            continue;
        }
        if v.contains('\n') || v.contains('\r') {
            return Err(format!("「{}」不能換行", fd.label));
        }
        params.push((fd.key.to_string(), v));
    }
    Ok((svc.kind.to_string(), params))
}

/// rclone 輸出裡看起來像錯誤的那幾行（不會帶出權杖之類的設定內容）。
fn error_lines(out: &str) -> String {
    let lines: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| {
            let low = l.to_lowercase();
            (low.contains("error") || low.contains("failed") || low.contains("couldn't"))
                && !low.contains("token")
                && !low.contains("secret")
        })
        .collect();
    if lines.is_empty() {
        "rclone 沒有說明原因".into()
    } else {
        lines[lines.len().saturating_sub(3)..].join("；")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_service_has_a_known_shape() {
        for s in SERVICES {
            assert!(!s.label.is_empty() && !s.label_en.is_empty(), "{}", s.id);
            if s.id != "other" {
                assert!(!s.kind.is_empty(), "{}", s.id);
            }
        }
        assert_eq!(guess_service("drive"), "gdrive");
        assert_eq!(guess_service("webdav"), "webdav");
        assert_eq!(guess_service("s3"), "other");
    }

    #[test]
    fn params_are_built_and_checked() {
        let v = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
        };
        let (k, p) = build_params(service("baidu").unwrap(), &v(&[("user", "u"), ("pass", "p")])).unwrap();
        assert_eq!(k, "webdav");
        assert!(p.contains(&("url".into(), "http://127.0.0.1:5244/dav".into())));
        assert!(p.contains(&("vendor".into(), "other".into())));
        assert!(build_params(service("mega").unwrap(), &v(&[("user", "u")])).is_err());
        let (k, p) = build_params(
            service("other").unwrap(),
            &v(&[("type", "alias"), ("params", "remote = /tmp/x\n# note\n")]),
        )
        .unwrap();
        assert_eq!(k, "alias");
        assert_eq!(p, vec![("remote".to_string(), "/tmp/x".to_string())]);
        assert!(build_params(service("other").unwrap(), &v(&[("type", "a b")])).is_err());
        assert!(build_params(service("other").unwrap(), &v(&[("type", "alias"), ("params", "oops")])).is_err());
        assert!(build_params(service("webdav").unwrap(), &v(&[("url", "http://x\nfoo=1")])).is_err());
    }

    #[test]
    fn error_lines_never_carry_tokens() {
        let out = "NOTICE: ok\nERROR : something failed\ntoken = {\"access_token\":\"x\"} error\n";
        let e = error_lines(out);
        assert!(e.contains("something failed"));
        assert!(!e.contains("access_token"));
    }
}
