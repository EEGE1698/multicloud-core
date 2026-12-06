//! 雲端：用真的 rclone（`rclone` 要在 PATH 上；沒有就跳過）跑 `App::call`。
//! 「雲端帳號」用 rclone 的 alias（指到測試資料夾，檔案落在磁碟上方便核對）與 memory（記憶體裡的雲）。

use mcm_app::{App, AppOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct C {
    tmp: tempfile::TempDir,
    app: App,
    /// 本機資料。
    root: PathBuf,
    /// 「雲端帳號 cloud」的內容實際放在這裡。
    cloud: PathBuf,
}

fn have_rclone() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

macro_rules! need_rclone {
    () => {
        if !have_rclone() {
            eprintln!("沒有 rclone，跳過");
            return;
        }
    };
}

fn setup() -> C {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let root = base.join("data");
    let cloud = base.join("cloud");
    fs::create_dir_all(root.join(".mc-recycle")).unwrap();
    fs::create_dir_all(&cloud).unwrap();
    let conf_dir = base.join("config").join("rclone");
    fs::create_dir_all(&conf_dir).unwrap();
    fs::write(
        conf_dir.join("rclone.conf"),
        format!(
            "[cloud]\ntype = alias\nremote = {}\n\n[mem]\ntype = memory\n",
            cloud.display()
        ),
    )
    .unwrap();
    let app = App::new(AppOptions::new(base.join("config"), Some(base.join("state")))).unwrap();
    C {
        tmp,
        app,
        root,
        cloud,
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn local(p: &Path) -> Value {
    json!({"fs": "local", "path": s(p)})
}

fn rem(remote: &str, path: &str) -> Value {
    json!({"fs": "remote", "remote": remote, "path": path})
}

impl C {
    fn call(&self, cmd: &str, a: Value) -> Value {
        self.app
            .call(cmd, a)
            .unwrap_or_else(|e| panic!("{cmd} 失敗：{e:?}"))
    }

    fn call_err(&self, cmd: &str, a: Value) -> mcm_app::ApiError {
        self.app.call(cmd, a).expect_err("應該失敗")
    }

    fn start(&self, spec: Value) -> u64 {
        self.call("start", json!({ "spec": spec }))["id"].as_u64().unwrap()
    }

    fn view(&self, id: u64) -> Value {
        serde_json::to_value(self.app.jobs().get(id).unwrap()).unwrap()
    }

    fn wait(&self, id: u64) -> Value {
        let v = self.app.jobs().wait(id, Duration::from_secs(60)).unwrap();
        assert!(v.state.finished(), "工作沒有結束：{v:?}");
        serde_json::to_value(v).unwrap()
    }

    fn done(&self, id: u64) -> Value {
        let v = self.wait(id);
        assert_eq!(v["state"], "done", "{v}");
        v
    }

    fn question(&self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let v = self.view(id);
            if v["state"] == "waiting" {
                return v["question"].clone();
            }
            assert!(!v["state"].as_str().map(|s| ["done", "failed", "cancelled"].contains(&s)).unwrap_or(false), "工作結束了，沒有問：{v}");
            assert!(Instant::now() < deadline, "沒有等到問題：{v}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 回答，並等到工作真的收到（畫面上的問題換掉）為止。
    fn answer(&self, id: u64, choice: &str, all: bool) {
        let before = self.view(id)["question"].clone();
        assert_eq!(
            self.call("job_answer", json!({"id": id, "choice": choice, "apply_all": all}))["ok"],
            true
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.view(id)["question"] == before {
            assert!(Instant::now() < deadline, "回答之後問題沒有換掉");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn mk(&self, base: &Path, rel: &str, data: &[u8]) -> PathBuf {
        let p = base.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }

    fn names(&self, l: Value) -> Vec<String> {
        let v = self.call("list", json!({ "loc": l }));
        let mut n: Vec<String> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_string())
            .collect();
        n.sort();
        n
    }
}

/// 資料夾裡所有檔案（相對路徑 → 內容），不含回收區。
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_name() == ".mc-recycle" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((s(p.strip_prefix(dir).unwrap()), fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn dirs_in(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            if e.path().is_dir() && e.file_name() != ".mc-recycle" {
                out.push(s(e.path().strip_prefix(dir).unwrap()));
                stack.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// 回收區裡（去掉時間那一層）的檔案。
fn recycled(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let base = dir.join(".mc-recycle");
    let mut out = Vec::new();
    let Ok(stamps) = fs::read_dir(&base) else { return out };
    for st in stamps.flatten() {
        if st.path().is_dir() {
            out.extend(tree(&st.path()));
        }
    }
    out.sort();
    out
}

fn no_partials(dir: &Path) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            assert!(!n.starts_with(".mcm-partial-"), "暫存檔殘留：{}", e.path().display());
            if e.path().is_dir() {
                stack.push(e.path());
            }
        }
    }
}

#[test]
fn accounts_are_listed_and_cloud_folders_browsed() {
    need_rclone!();
    let c = setup();
    let acc = c.call("accounts", json!({}));
    let names: Vec<&str> = acc["accounts"].as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["cloud", "mem"]);
    assert_eq!(acc["accounts"][0]["kind"], "alias");
    let places = c.call("places", json!({}));
    assert_eq!(places["accounts"].as_array().unwrap().len(), 2);

    c.mk(&c.cloud, "docs/a.txt", b"hello");
    c.mk(&c.cloud, ".hidden", b"h");
    let v = c.call("list", json!({"loc": rem("cloud", "")}));
    let e: Vec<&str> = v["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(e, ["docs"], "隱藏檔預設不顯示：{v}");
    assert_eq!(v["parent"], Value::Null);
    let v = c.call("list", json!({"loc": rem("cloud", "/docs/")}));
    assert_eq!(v["entries"][0]["name"], "a.txt");
    assert_eq!(v["entries"][0]["size"], 5);
    assert!(v["entries"][0]["mtime"].as_i64().unwrap() > 1_600_000_000);
    assert_eq!(v["parent"], rem("cloud", ""));
    assert!(v["free"].as_u64().is_some(), "本機目錄的雲端有剩餘空間：{v}");

    // 路徑列輸入「帳號:路徑」
    assert_eq!(c.call("resolve_path", json!({"input": "cloud:docs"}))["loc"], rem("cloud", "docs"));
    assert_eq!(c.call("resolve_path", json!({"input": " cloud:/docs// "}))["loc"], rem("cloud", "docs"));
    // 不存在的帳號不會被當成雲端
    assert_eq!(c.call_err("resolve_path", json!({"input": "nosuch:docs"})).code, "not_found");
    // 找不到的帳號
    assert_eq!(c.call_err("list", json!({"loc": rem("ghost", "")})).code, "rclone");
}

#[test]
fn new_folder_rename_recycle_and_restore_in_the_cloud() {
    need_rclone!();
    let c = setup();
    let made = c.call("mkdir", json!({"loc": rem("cloud", ""), "name": "新資料夾"}));
    assert_eq!(made["loc"], rem("cloud", "新資料夾"));
    assert!(c.cloud.join("新資料夾").is_dir());
    assert_eq!(c.call_err("mkdir", json!({"loc": rem("cloud", ""), "name": "新資料夾"})).code, "exists");
    assert_eq!(c.call_err("mkdir", json!({"loc": rem("cloud", ""), "name": "a/b"})).code, "bad_name");

    c.mk(&c.cloud, "新資料夾/x.txt", b"x");
    c.mk(&c.cloud, "y.txt", b"y");
    let r = c.call("rename", json!({"loc": rem("cloud", "新資料夾"), "new_name": "改名"}));
    assert_eq!(r["loc"], rem("cloud", "改名"));
    assert_eq!(tree(&c.cloud), vec![("y.txt".into(), b"y".to_vec()), ("改名/x.txt".into(), b"x".to_vec())]);
    // 改名不會蓋掉已有的
    assert_eq!(c.call_err("rename", json!({"loc": rem("cloud", "y.txt"), "new_name": "改名"})).code, "exists");
    c.call("rename", json!({"loc": rem("cloud", "y.txt"), "new_name": "z.txt"}));
    assert!(c.cloud.join("z.txt").is_file() && !c.cloud.join("y.txt").exists());

    // 放進雲端回收區
    let id = c.start(json!({"op": "recycle", "sources": [rem("cloud", "改名"), rem("cloud", "z.txt")]}));
    c.done(id);
    assert_eq!(tree(&c.cloud), vec![]);
    assert_eq!(recycled(&c.cloud), vec![("z.txt".into(), b"y".to_vec()), ("改名/x.txt".into(), b"x".to_vec())]);
    // 回收區裡的不能再回收、不能改名
    let stamp = fs::read_dir(c.cloud.join(".mc-recycle")).unwrap().next().unwrap().unwrap().file_name();
    let st = stamp.to_string_lossy().into_owned();
    let inside = format!(".mc-recycle/{st}/z.txt");
    assert_eq!(c.call_err("rename", json!({"loc": rem("cloud", &inside), "new_name": "q"})).code, "in_recycle");
    let id = c.start(json!({"op": "recycle", "sources": [rem("cloud", &inside)]}));
    let v = c.wait(id);
    assert_eq!(v["error_count"], 1, "{v}");
    // 回收區要看得到（即使是點開頭）
    assert!(c.names(rem("cloud", "")).contains(&".mc-recycle".to_string()));

    // 還原：原位有新的同名檔案 → 問；選取代 → 現在那份進回收區
    c.mk(&c.cloud, "z.txt", b"new");
    let id = c.start(json!({"op": "restore", "sources": [rem("cloud", &inside), rem("cloud", &format!(".mc-recycle/{st}/改名"))]}));
    let q = c.question(id);
    assert_eq!(q["name"], "z.txt");
    assert_eq!(q["can_replace"], true);
    c.answer(id, "replace", false);
    c.done(id);
    assert_eq!(tree(&c.cloud), vec![("z.txt".into(), b"y".to_vec()), ("改名/x.txt".into(), b"x".to_vec())]);
    // 被取代的那份在回收區（同一秒回收過同名的，會叫「z (2).txt」）
    let r = recycled(&c.cloud);
    assert!(r.iter().any(|(n, d)| n.starts_with('z') && d == b"new"), "{r:?}");
}

#[test]
fn upload_a_tree_with_empty_folders_then_download_it_back() {
    need_rclone!();
    let c = setup();
    c.mk(&c.root, "相簿/2024/a.jpg", &vec![7u8; 300_000]);
    c.mk(&c.root, "相簿/2024/b.jpg", b"bbb");
    c.mk(&c.root, "相簿/readme.txt", b"");
    fs::create_dir_all(c.root.join("相簿/空的/更深")).unwrap();
    let id = c.start(json!({"op": "copy", "sources": [local(&c.root.join("相簿"))], "dest": rem("cloud", "")}));
    let v = c.done(id);
    assert_eq!(v["files_done"], 3);
    assert_eq!(v["bytes_done"], 300_003);
    assert_eq!(v["result"]["done"], 3);
    assert_eq!(tree(&c.cloud.join("相簿")), tree(&c.root.join("相簿")));
    assert!(dirs_in(&c.cloud).contains(&"相簿/空的/更深".to_string()), "空資料夾也要建：{:?}", dirs_in(&c.cloud));

    // 下載回另一個本機資料夾
    let back = c.root.join("回來");
    fs::create_dir_all(&back).unwrap();
    let id = c.start(json!({"op": "copy", "sources": [rem("cloud", "相簿")], "dest": local(&back)}));
    c.done(id);
    assert_eq!(tree(&back.join("相簿")), tree(&c.root.join("相簿")));
    assert!(dirs_in(&back).contains(&"相簿/空的/更深".to_string()));
    no_partials(&back);
    // 下載時保留修改時間
    let m1 = fs::metadata(c.root.join("相簿/2024/a.jpg")).unwrap().modified().unwrap();
    let m2 = fs::metadata(back.join("相簿/2024/a.jpg")).unwrap().modified().unwrap();
    let d = m1.duration_since(m2).unwrap_or_else(|e| e.duration());
    assert!(d < Duration::from_secs(2), "{d:?}");
}

#[test]
fn conflicts_in_the_cloud_ask_and_replace_recycles_the_old_copy() {
    need_rclone!();
    let c = setup();
    c.mk(&c.root, "a.txt", b"local new");
    c.mk(&c.root, "b.txt", b"local b");
    c.mk(&c.cloud, "a.txt", b"cloud old");
    c.mk(&c.cloud, "b.txt", b"cloud b");
    let id = c.start(json!({"op": "copy", "sources": [local(&c.root.join("a.txt")), local(&c.root.join("b.txt"))], "dest": rem("cloud", "")}));
    let q = c.question(id);
    assert_eq!(q["name"], "a.txt");
    assert_eq!(q["src"]["size"], 9);
    assert_eq!(q["dst"]["size"], 9);
    assert_eq!(q["can_replace"], true);
    c.answer(id, "replace", false);
    let q = c.question(id);
    assert_eq!(q["name"], "b.txt");
    c.answer(id, "keep_both", false);
    c.done(id);
    assert_eq!(
        tree(&c.cloud),
        vec![
            ("a.txt".into(), b"local new".to_vec()),
            ("b (2).txt".into(), b"local b".to_vec()),
            ("b.txt".into(), b"cloud b".to_vec()),
        ]
    );
    assert_eq!(recycled(&c.cloud), vec![("a.txt".into(), b"cloud old".to_vec())]);

    // 略過全部
    let id = c.start(json!({"op": "copy", "sources": [local(&c.root.join("a.txt")), local(&c.root.join("b.txt"))], "dest": rem("cloud", ""), "conflict": "skip"}));
    let v = c.done(id);
    assert_eq!(v["result"]["skipped"], 2);
    // 從雲端複製到同一個雲端資料夾（自己）：不能取代，只能兩個都保留
    let id = c.start(json!({"op": "copy", "sources": [rem("cloud", "a.txt")], "dest": rem("cloud", "")}));
    let q = c.question(id);
    assert_eq!(q["can_replace"], false);
    c.answer(id, "keep_both", false);
    c.done(id);
    assert_eq!(fs::read(c.cloud.join("a (2).txt")).unwrap(), b"local new");
}

#[test]
fn merging_a_folder_into_an_existing_cloud_folder_asks_per_file() {
    need_rclone!();
    let c = setup();
    c.mk(&c.root, "專案/a.txt", b"A2");
    c.mk(&c.root, "專案/sub/b.txt", b"B2");
    c.mk(&c.root, "專案/sub/new.txt", b"N");
    c.mk(&c.cloud, "專案/a.txt", b"A1");
    c.mk(&c.cloud, "專案/sub/b.txt", b"B1");
    c.mk(&c.cloud, "專案/only-cloud.txt", b"C");
    let id = c.start(json!({"op": "copy", "sources": [local(&c.root.join("專案"))], "dest": rem("cloud", "")}));
    let q = c.question(id);
    assert_eq!(q["path"], "cloud:專案/a.txt");
    c.answer(id, "replace", true);
    c.done(id);
    assert_eq!(
        tree(&c.cloud.join("專案")),
        vec![
            ("a.txt".into(), b"A2".to_vec()),
            ("only-cloud.txt".into(), b"C".to_vec()),
            ("sub/b.txt".into(), b"B2".to_vec()),
            ("sub/new.txt".into(), b"N".to_vec()),
        ]
    );
    assert_eq!(
        recycled(&c.cloud),
        vec![("專案/a.txt".into(), b"A1".to_vec()), ("專案/sub/b.txt".into(), b"B1".to_vec())]
    );
}

#[test]
fn moves_upload_then_remove_the_source_and_same_account_moves_stay_in_the_cloud() {
    need_rclone!();
    let c = setup();
    c.mk(&c.root, "搬/x.txt", b"x");
    c.mk(&c.root, "搬/深/y.txt", b"y");
    fs::create_dir_all(c.root.join("搬/空")).unwrap();
    // 本機 → 雲端：搬完來源整個不見（空資料夾也收掉）
    let id = c.start(json!({"op": "move", "sources": [local(&c.root.join("搬"))], "dest": rem("cloud", "")}));
    c.done(id);
    assert!(!c.root.join("搬").exists(), "來源應該搬走了");
    assert_eq!(tree(&c.cloud), vec![("搬/x.txt".into(), b"x".to_vec()), ("搬/深/y.txt".into(), b"y".to_vec())]);
    assert!(c.cloud.join("搬/空").is_dir());
    // 同一個帳號裡搬：直接在雲端改位置
    c.call("mkdir", json!({"loc": rem("cloud", ""), "name": "目標"}));
    let id = c.start(json!({"op": "move", "sources": [rem("cloud", "搬")], "dest": rem("cloud", "目標")}));
    c.done(id);
    assert_eq!(tree(&c.cloud), vec![("目標/搬/x.txt".into(), b"x".to_vec()), ("目標/搬/深/y.txt".into(), b"y".to_vec())]);
    assert!(!c.cloud.join("搬").exists());
    // 搬到自己裡面不行
    let id = c.start(json!({"op": "move", "sources": [rem("cloud", "目標")], "dest": rem("cloud", "目標/搬")}));
    let v = c.wait(id);
    assert_eq!(v["state"], "failed", "{v}");
    assert!(v["message"].as_str().unwrap().contains("自己裡面"));
    // 雲端 → 本機：下載完雲端那份才拿掉
    let id = c.start(json!({"op": "move", "sources": [rem("cloud", "目標/搬/x.txt")], "dest": local(&c.root)}));
    c.done(id);
    assert_eq!(fs::read(c.root.join("x.txt")).unwrap(), b"x");
    assert!(!c.cloud.join("目標/搬/x.txt").exists());
    no_partials(&c.root);
}

#[test]
fn cloud_to_cloud_copy_and_move_between_accounts() {
    need_rclone!();
    let c = setup();
    c.mk(&c.cloud, "共用/a.txt", b"aaa");
    c.mk(&c.cloud, "共用/b/c.txt", b"ccc");
    let id = c.start(json!({"op": "copy", "sources": [rem("cloud", "共用")], "dest": rem("mem", "")}));
    c.done(id);
    assert_eq!(c.names(rem("mem", "共用")), ["a.txt", "b"]);
    // 再搬回 cloud 的另一個資料夾
    c.call("mkdir", json!({"loc": rem("cloud", ""), "name": "回來"}));
    let id = c.start(json!({"op": "move", "sources": [rem("mem", "共用")], "dest": rem("cloud", "回來")}));
    c.done(id);
    assert_eq!(
        tree(&c.cloud.join("回來")),
        vec![("共用/a.txt".into(), b"aaa".to_vec()), ("共用/b/c.txt".into(), b"ccc".to_vec())]
    );
    let left = c.call("list", json!({"loc": rem("mem", "")}));
    let files: Vec<&Value> = left["entries"].as_array().unwrap().iter().filter(|e| e["kind"] == "file").collect();
    assert!(files.is_empty(), "mem 裡不該留下檔案：{left}");
}

#[test]
fn cancelling_a_cloud_upload_leaves_the_source_and_no_partials() {
    need_rclone!();
    let c = setup();
    // 先放一個大檔到記憶體雲（cloud 帳號其實是本機資料夾，搬到本機會直接改名、一瞬間就好）
    c.mk(&c.root, "src/big.bin", &vec![1u8; 3_000_000]);
    // （memory 是「桶子」式的雲：根目錄只能放資料夾）
    c.call("mkdir", json!({"loc": rem("mem", ""), "name": "b"}));
    let id = c.start(json!({"op": "copy", "sources": [local(&c.root.join("src/big.bin"))], "dest": rem("mem", "b")}));
    c.done(id);
    // 限速讓傳輸慢到來得及取消
    c.call("settings_set", json!({"patch": {"limit_up_mbps": 0.2, "limit_down_mbps": 0.2}}));
    let id = c.start(json!({"op": "move", "sources": [rem("mem", "b/big.bin")], "dest": local(&c.root)}));
    let deadline = Instant::now() + Duration::from_secs(20);
    while c.view(id)["bytes_done"].as_u64().unwrap() == 0 {
        assert!(Instant::now() < deadline, "沒開始傳");
        std::thread::sleep(Duration::from_millis(20));
    }
    c.call("job_control", json!({"id": id, "action": "cancel"}));
    let v = c.wait(id);
    assert_eq!(v["state"], "cancelled", "{v}");
    let left = c.call("list", json!({"loc": rem("mem", "b")}));
    assert!(left["entries"].as_array().unwrap().iter().any(|e| e["name"] == "big.bin" && e["size"] == 3_000_000), "來源還在：{left}");
    assert!(!c.root.join("big.bin").exists());
    no_partials(&c.root);
}

#[test]
fn opening_a_cloud_file_downloads_it_to_a_temporary_folder() {
    need_rclone!();
    let c = setup();
    c.mk(&c.cloud, "看看.txt", b"content");
    let r = c.call("open", json!({"loc": rem("cloud", "看看.txt")}));
    let id = r["job"].as_u64().unwrap();
    let v = c.wait(id);
    // 測試環境沒有桌面程式可以打開它（xdg-open 可能失敗），但檔案一定要先下載好。
    let path = v["result"]["path"].as_str().map(String::from).or_else(|| {
        let m = v["message"].as_str().unwrap_or("");
        m.contains("打不開").then(String::new)
    });
    assert!(path.is_some(), "{v}");
    if let Some(p) = path.filter(|p| !p.is_empty()) {
        assert_eq!(fs::read(&p).unwrap(), b"content");
    }
    assert_eq!(c.call_err("reveal", json!({"loc": rem("cloud", "看看.txt")})).code, "bad_args");
}

#[test]
fn adding_and_removing_an_account_keeps_a_copy_of_the_settings() {
    need_rclone!();
    let c = setup();
    let other = c.tmp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("f.txt"), b"f").unwrap();
    // 名稱檢查
    assert_eq!(c.call_err("account_add", json!({"name": "C", "service": "other", "values": {}})).code, "bad_name");
    let r = c.call(
        "account_add",
        json!({"name": "My NAS", "service": "other", "values": {"type": "alias", "params": format!("remote = {}", s(&other))}}),
    );
    let v = c.done(r["id"].as_u64().unwrap());
    assert_eq!(v["result"]["kind"], "alias");
    let acc = c.call("accounts", json!({}));
    assert!(acc["accounts"].as_array().unwrap().iter().any(|a| a["name"] == "My NAS" && a["service"] == "other"));
    assert_eq!(c.names(rem("My NAS", "")), ["f.txt"]);
    // 同名不能再加
    let r = c.call("account_add", json!({"name": "My NAS", "service": "other", "values": {"type": "alias", "params": "remote = /tmp"}}));
    let v = c.wait(r["id"].as_u64().unwrap());
    assert_eq!(v["state"], "failed");
    // 登入（列表）失敗的帳號不會留下來
    let r = c.call(
        "account_add",
        json!({"name": "壞的", "service": "webdav", "values": {"url": "http://127.0.0.1:9/dav", "user": "u", "pass": "p"}}),
    );
    let v = c.wait(r["id"].as_u64().unwrap());
    assert_eq!(v["state"], "failed", "{v}");
    assert!(!c.call("accounts", json!({}))["accounts"].as_array().unwrap().iter().any(|a| a["name"] == "壞的"));
    // 密碼在設定檔裡不是明文
    let conf = fs::read_to_string(c.tmp.path().join("config/rclone/rclone.conf")).unwrap();
    assert!(!conf.contains("pass = p\n"));

    // 移除：設定留底、檔案不動
    c.call("account_remove", json!({"name": "My NAS"}));
    assert!(!c.call("accounts", json!({}))["accounts"].as_array().unwrap().iter().any(|a| a["name"] == "My NAS"));
    assert_eq!(fs::read(other.join("f.txt")).unwrap(), b"f");
    let kept = fs::read_to_string(c.tmp.path().join("config/rclone/removed-accounts.conf")).unwrap();
    assert!(kept.contains("[My NAS]") && kept.contains("type = alias"), "{kept}");
    assert_eq!(c.call_err("account_remove", json!({"name": "My NAS"})).code, "not_found");
}

#[test]
fn a_password_service_obscures_the_password() {
    need_rclone!();
    let c = setup();
    // WebDAV 伺服器不存在：登入確認會失敗、帳號不留；但這之前密碼已經轉成 rclone 格式（這裡用 sftp 驗：建立時不連線）。
    let r = c.call(
        "account_add",
        json!({"name": "ftp測試", "service": "ftp", "values": {"host": "127.0.0.1", "port": "9", "user": "u", "pass": "秘密 pass"}}),
    );
    let v = c.wait(r["id"].as_u64().unwrap());
    assert_eq!(v["state"], "failed", "連不上的伺服器不會被加入：{v}");
    let removed = c.tmp.path().join("config/rclone/removed-accounts.conf");
    assert!(!removed.exists(), "沒成功加入的帳號不用留底");
    let conf = fs::read_to_string(c.tmp.path().join("config/rclone/rclone.conf")).unwrap();
    assert!(!conf.contains("秘密"), "{conf}");
}

#[test]
fn bandwidth_limit_and_cloud_settings_are_validated() {
    need_rclone!();
    let c = setup();
    assert_eq!(c.call_err("settings_set", json!({"patch": {"cloud_transfers": 0}})).code, "bad_settings");
    assert_eq!(c.call_err("settings_set", json!({"patch": {"limit_up_mbps": -1}})).code, "bad_settings");
    let s = c.call("settings_set", json!({"patch": {"cloud_transfers": 8, "limit_down_mbps": 1.5}}));
    assert_eq!(s["cloud_transfers"], 8);
    // 有服務清單、rclone 狀態
    let sv = c.call("services", json!({}));
    assert!(sv["services"].as_array().unwrap().iter().any(|s| s["id"] == "gdrive" && s["oauth"] == true));
    let st = c.call("rclone_status", json!({}));
    assert_eq!(st["found"], true);
    assert!(st["version"].as_str().unwrap().starts_with("rclone v"));
}

#[test]
fn many_small_files_upload_in_parallel_and_all_arrive() {
    need_rclone!();
    let c = setup();
    for i in 0..60 {
        c.mk(&c.root, &format!("多/{:02}/f{i}.txt", i % 7), format!("file {i}").as_bytes());
    }
    let t = Instant::now();
    let id = c.start(json!({"op": "copy", "sources": [local(&c.root.join("多"))], "dest": rem("mem", "")}));
    let v = c.done(id);
    assert_eq!(v["files_done"], 60);
    assert_eq!(v["result"]["done"], 60);
    eprintln!("60 個小檔上傳：{:?}", t.elapsed());
    // 再下載回來核對內容
    let back = c.root.join("回");
    fs::create_dir_all(&back).unwrap();
    let id = c.start(json!({"op": "copy", "sources": [rem("mem", "多")], "dest": local(&back)}));
    c.done(id);
    assert_eq!(tree(&back.join("多")), tree(&c.root.join("多")));
}

/// 假的官方下載站：version.txt、SHA256SUMS、zip。
fn fake_download_site(dir: &Path, ver: &str, exe: &[u8], corrupt: bool) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let suffix = mcm_app::rclone::platform_suffix();
    let name = if cfg!(windows) { "rclone.exe" } else { "rclone" };
    let zip_name = format!("rclone-{ver}-{suffix}.zip");
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let opt = zip::write::SimpleFileOptions::default();
        z.start_file(format!("rclone-{ver}-{suffix}/README.txt"), opt).unwrap();
        z.write_all(b"readme").unwrap();
        z.start_file(format!("rclone-{ver}-{suffix}/{name}"), opt).unwrap();
        z.write_all(exe).unwrap();
        z.finish().unwrap();
    }
    let bytes = buf.into_inner();
    let mut h: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if corrupt {
        h = "0".repeat(64);
    }
    fs::create_dir_all(dir.join(ver)).unwrap();
    fs::write(dir.join("version.txt"), format!("rclone {ver}\n")).unwrap();
    fs::write(dir.join(ver).join("SHA256SUMS"), format!("-----BEGIN PGP SIGNED MESSAGE-----\n\n{h}  {zip_name}\n")).unwrap();
    fs::write(dir.join(ver).join(&zip_name), &bytes).unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let root = dir.to_path_buf();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let p = root.join(req.url().trim_start_matches('/'));
            let resp = match fs::read(&p) {
                Ok(b) => tiny_http::Response::from_data(b).boxed(),
                Err(_) => tiny_http::Response::from_string("nope").with_status_code(404).boxed(),
            };
            let _ = req.respond(resp);
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn rclone_is_downloaded_checked_and_installed_when_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let site = fake_download_site(&tmp.path().join("site"), "v9.8.7", b"#!/bin/sh\necho 'rclone v9.8.7'\n", false);
    let mut opts = AppOptions::new(tmp.path().join("config"), Some(tmp.path().join("state")));
    opts.rclone_download_base = site;
    opts.rclone_search_path = false;
    let app = App::new(opts).unwrap();
    let st = app.call("rclone_status", json!({})).unwrap();
    assert_eq!(st["found"], false);
    assert_eq!(app.call("account_add", json!({"name": "gd", "service": "gdrive"})).unwrap_err().code, "no_rclone");
    let id = app.call("rclone_download", json!({})).unwrap()["id"].as_u64().unwrap();
    let v = app.jobs().wait(id, Duration::from_secs(30)).unwrap();
    let v = serde_json::to_value(v).unwrap();
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["version"], "v9.8.7");
    let exe = tmp.path().join("config/rclone").join(if cfg!(windows) { "rclone.exe" } else { "rclone" });
    assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\necho 'rclone v9.8.7'\n");
    let st = app.call("rclone_status", json!({})).unwrap();
    assert_eq!(st["found"], true);
    no_partials(&tmp.path().join("config/rclone"));
}

#[test]
fn a_download_with_a_wrong_checksum_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let site = fake_download_site(&tmp.path().join("site"), "v9.8.7", b"evil", true);
    let mut opts = AppOptions::new(tmp.path().join("config"), Some(tmp.path().join("state")));
    opts.rclone_download_base = site;
    opts.rclone_search_path = false;
    let app = App::new(opts).unwrap();
    let id = app.call("rclone_download", json!({})).unwrap()["id"].as_u64().unwrap();
    let v = serde_json::to_value(app.jobs().wait(id, Duration::from_secs(30)).unwrap()).unwrap();
    assert_eq!(v["state"], "failed", "{v}");
    assert!(v["message"].as_str().unwrap().contains("核對不符"), "{v}");
    assert!(!tmp.path().join("config/rclone/rclone").exists());
    assert_eq!(app.call("rclone_status", json!({})).unwrap()["found"], false);
    no_partials(&tmp.path().join("config/rclone"));
}

// ---------- 雙向同步（本機 ⇄ 雲端、雲端 ⇄ 雲端）：同一套執行器，雲端那一邊換成 rclone 後端 ----------

impl C {
    fn pair_add(&self, a: &str, b: &str) -> String {
        self.call("pair_add", json!({"a": a, "b": b, "mode": "two_way"}))["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn sync(&self, id: &str, apply: bool) -> Value {
        let job = self.call("pair_run", json!({"id": id, "apply": apply}))["id"].as_u64().unwrap();
        let v = self.done(job);
        v["result"]["summary"].clone()
    }
}

fn codes(sum: &Value) -> Vec<(String, u64)> {
    sum["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["code"].as_str().unwrap().to_string(), g["count"].as_u64().unwrap()))
        .collect()
}

fn no_staging(dir: &Path) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        assert!(!n.starts_with(".mc-staging-"), "雲端暫存檔殘留：{n}");
    }
}

#[test]
fn two_way_between_a_local_folder_and_the_cloud() {
    need_rclone!();
    let c = setup();
    let a = c.root.join("本機");
    c.mk(&a, "only-local.txt", b"L");
    c.mk(&a, "sub/both.txt", b"local version");
    c.mk(&c.cloud, "雲端夾/only-cloud.txt", b"C");
    c.mk(&c.cloud, "雲端夾/sub/both.txt", b"cloud version!");
    // B 填本機、A 填雲端：會自動換成 A＝本機
    let id = c.pair_add("cloud:雲端夾", &s(&a));
    let p = c.call("pairs", json!({}))["pairs"][0].clone();
    assert_eq!(p["a_loc"]["fs"], "local", "{p}");
    assert_eq!(p["b"], "cloud:雲端夾");

    let pre = c.sync(&id, false);
    assert_eq!(pre["problems"].as_array().unwrap().len(), 1, "{pre}");
    let sum = c.sync(&id, true);
    assert_eq!(sum["status"], "problems", "{sum}");
    assert_eq!(fs::read(c.cloud.join("雲端夾/only-local.txt")).unwrap(), b"L");
    assert_eq!(fs::read(a.join("only-cloud.txt")).unwrap(), b"C");
    let prob = &sum["problems"][0];
    assert_eq!(prob["path"], "sub/both.txt");
    assert_eq!(prob["b"]["size"], 14, "雲端那一邊的大小也查得到：{prob}");
    no_staging(&c.cloud.join("雲端夾"));

    // 保留 A：雲端那份進雲端資料夾的回收區，再同步一次
    c.call("pair_resolve", json!({"id": id, "path": "sub/both.txt", "choice": "keep_a", "expect": prob["b"]}));
    let sum = c.sync(&id, true);
    assert_eq!(sum["status"], "done", "{sum}");
    assert_eq!(fs::read(c.cloud.join("雲端夾/sub/both.txt")).unwrap(), b"local version");
    assert!(recycled(&c.cloud.join("雲端夾")).iter().any(|(_, d)| d == b"cloud version!"));
    assert_eq!(c.sync(&id, true)["status"], "in_sync");

    // 雲端改了 → 傳回本機（本機舊版進本機回收區）
    std::thread::sleep(Duration::from_millis(1100));
    c.mk(&c.cloud, "雲端夾/only-cloud.txt", b"C2 edited in cloud");
    let sum = c.sync(&id, true);
    assert_eq!(codes(&sum), vec![("b_to_a_update".to_string(), 1)], "{sum}");
    assert_eq!(fs::read(a.join("only-cloud.txt")).unwrap(), b"C2 edited in cloud");
    // 本機放進回收區 → 雲端那份也進回收區（不是刪掉）
    let id2 = c.start(json!({"op": "recycle", "sources": [local(&a.join("only-local.txt"))]}));
    c.done(id2);
    let sum = c.sync(&id, true);
    assert_eq!(codes(&sum), vec![("recycle_b".to_string(), 1)], "{sum}");
    assert!(!c.cloud.join("雲端夾/only-local.txt").exists());
    let rec = recycled(&c.cloud.join("雲端夾"));
    let all: Vec<String> = walk_all(&c.cloud);
    assert!(rec.contains(&("only-local.txt".to_string(), b"L".to_vec())), "沒有同名就用原名：{rec:?}\n{all:#?}");
    assert!(rec.contains(&("sub/both.txt".to_string(), b"cloud version!".to_vec())), "{rec:?}");
    assert_eq!(c.sync(&id, true)["status"], "in_sync");
    no_staging(&c.cloud.join("雲端夾"));
}

#[test]
fn two_way_between_two_clouds() {
    need_rclone!();
    let c = setup();
    c.call("mkdir", json!({"loc": rem("mem", ""), "name": "夾"}));
    c.mk(&c.cloud, "x/a.txt", b"from alias");
    let up = c.start(json!({"op": "copy", "sources": [local(&c.mk(&c.root, "tmp/b.txt", b"from mem"))], "dest": rem("mem", "夾")}));
    c.done(up);
    let id = c.pair_add("cloud:x", "mem:夾");
    let sum = c.sync(&id, true);
    assert_eq!(sum["status"], "done", "{sum}");
    assert_eq!(fs::read(c.cloud.join("x/b.txt")).unwrap(), b"from mem");
    let names: Vec<String> = c.names(rem("mem", "夾"));
    assert_eq!(names, ["a.txt", "b.txt"], "暫存檔不該留在雲端");
    assert_eq!(c.sync(&id, true)["status"], "in_sync");
}

fn walk_all(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            out.push(s(e.path().strip_prefix(dir).unwrap()));
            if e.path().is_dir() {
                stack.push(e.path());
            }
        }
    }
    out.sort();
    out
}
