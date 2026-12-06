//! 從 `App::call` 進去（跟介面走同一條路），在真的資料夾上測複製、搬移、回收、還原、衝突、取消、同步配對。

use mcm_app::{App, AppOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct T {
    _tmp: tempfile::TempDir,
    app: App,
    root: PathBuf,
}

fn setup() -> T {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap().join("data");
    fs::create_dir_all(&root).unwrap();
    // 讓回收區落在測試資料夾裡（正式使用時是磁碟根目錄或同步根目錄）。
    fs::create_dir_all(root.join(".mc-recycle")).unwrap();
    let app = App::new(AppOptions::new(
        tmp.path().join("config"),
        Some(tmp.path().join("state")),
    ))
    .unwrap();
    T {
        _tmp: tmp,
        app,
        root,
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn loc(p: &Path) -> Value {
    json!({"fs": "local", "path": s(p)})
}

impl T {
    fn call(&self, cmd: &str, a: Value) -> Value {
        self.app
            .call(cmd, a)
            .unwrap_or_else(|e| panic!("{cmd} 失敗：{e:?}"))
    }

    fn call_err(&self, cmd: &str, a: Value) -> mcm_app::ApiError {
        self.app.call(cmd, a).expect_err("應該失敗")
    }

    fn start(&self, spec: Value) -> u64 {
        self.call("start", json!({ "spec": spec }))["id"]
            .as_u64()
            .unwrap()
    }

    fn view(&self, id: u64) -> Value {
        serde_json::to_value(self.app.jobs().get(id).unwrap()).unwrap()
    }

    fn wait(&self, id: u64) -> Value {
        let v = self.app.jobs().wait(id, Duration::from_secs(20)).unwrap();
        assert!(v.state.finished(), "工作沒有結束：{v:?}");
        serde_json::to_value(v).unwrap()
    }

    /// 等到工作停下來問問題。
    fn question(&self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = self.view(id);
            if v["state"] == "waiting" {
                return v["question"].clone();
            }
            assert!(Instant::now() < deadline, "沒有等到問題：{v}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn answer(&self, id: u64, choice: &str, all: bool) {
        assert_eq!(
            self.call(
                "job_answer",
                json!({"id": id, "choice": choice, "apply_all": all})
            )["ok"],
            true
        );
    }

    fn mk(&self, rel: &str, data: &[u8]) -> PathBuf {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }

    fn recycled(&self) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let base = self.root.join(".mc-recycle");
        let mut stack = vec![base.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if !p.ends_with(".mc-recycle-manifest.jsonl")
                    && p.file_name().unwrap() != ".mc-recycle-manifest.jsonl"
                {
                    let rel = p.strip_prefix(&base).unwrap();
                    // 去掉時間那一層
                    let rel: PathBuf = rel.components().skip(1).collect();
                    out.push((s(&rel), fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }
}

fn no_partials(dir: &Path) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            assert!(
                !n.starts_with(".mcm-partial-"),
                "暫存檔殘留：{}",
                e.path().display()
            );
            if e.path().is_dir() {
                stack.push(e.path());
            }
        }
    }
}

#[test]
fn copying_files_and_a_folder_tree_including_empty_folders() {
    let t = setup();
    t.mk("src/a.txt", b"alpha");
    t.mk("src/tree/x/y.bin", &vec![9u8; 2_500_000]);
    fs::create_dir_all(t.root.join("src/tree/empty")).unwrap();
    fs::create_dir_all(t.root.join("dst")).unwrap();
    let id = t.start(json!({
        "op": "copy",
        "sources": [loc(&t.root.join("src/a.txt")), loc(&t.root.join("src/tree"))],
        "dest": loc(&t.root.join("dst")),
    }));
    let v = t.wait(id);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["files_total"], 2);
    assert_eq!(v["bytes_total"], 5 + 2_500_000);
    assert_eq!(v["bytes_done"], v["bytes_total"]);
    assert_eq!(fs::read(t.root.join("dst/a.txt")).unwrap(), b"alpha");
    assert_eq!(
        fs::read(t.root.join("dst/tree/x/y.bin")).unwrap().len(),
        2_500_000
    );
    assert!(t.root.join("dst/tree/empty").is_dir());
    assert!(t.root.join("src/a.txt").exists(), "複製不動來源");
    no_partials(&t.root);
}

#[test]
fn conflicts_ask_and_each_answer_does_what_it_says() {
    let t = setup();
    t.mk("src/1.txt", b"new one");
    t.mk("src/2.txt", b"new two");
    t.mk("dst/1.txt", b"old one");
    t.mk("dst/2.txt", b"old two");
    let sources = json!([
        loc(&t.root.join("src/1.txt")),
        loc(&t.root.join("src/2.txt"))
    ]);

    // 兩個都保留，其餘都這樣做：只問一次。
    let id = t.start(json!({"op": "copy", "sources": sources, "dest": loc(&t.root.join("dst"))}));
    let q = t.question(id);
    assert_eq!(q["kind"], "exists");
    assert_eq!(q["can_replace"], true);
    assert_eq!(q["dst"]["size"], 7);
    t.answer(id, "keep_both", true);
    assert_eq!(t.wait(id)["state"], "done");
    assert_eq!(fs::read(t.root.join("dst/1 (2).txt")).unwrap(), b"new one");
    assert_eq!(fs::read(t.root.join("dst/2 (2).txt")).unwrap(), b"new two");
    assert_eq!(fs::read(t.root.join("dst/1.txt")).unwrap(), b"old one");

    // 取代：舊的進回收區。
    let id = t.start(json!({"op": "copy", "sources": sources, "dest": loc(&t.root.join("dst")), "conflict": "replace"}));
    assert_eq!(t.wait(id)["state"], "done");
    assert_eq!(fs::read(t.root.join("dst/1.txt")).unwrap(), b"new one");
    let rec = t.recycled();
    assert!(
        rec.contains(&("dst/1.txt".into(), b"old one".to_vec())),
        "{rec:?}"
    );
    assert!(
        rec.contains(&("dst/2.txt".into(), b"old two".to_vec())),
        "{rec:?}"
    );

    // 略過：什麼都不動。
    t.mk("src/1.txt", b"newest");
    let id = t.start(json!({"op": "copy", "sources": [loc(&t.root.join("src/1.txt"))], "dest": loc(&t.root.join("dst"))}));
    t.question(id);
    t.answer(id, "skip", false);
    let v = t.wait(id);
    assert_eq!(v["state"], "done");
    assert_eq!(v["result"]["skipped"], 1);
    assert_eq!(fs::read(t.root.join("dst/1.txt")).unwrap(), b"new one");
    no_partials(&t.root);
}

#[test]
fn copying_a_file_onto_itself_never_replaces_it() {
    let t = setup();
    let f = t.mk("d/self.txt", b"me");
    let id = t.start(json!({"op": "copy", "sources": [loc(&f)], "dest": loc(&t.root.join("d"))}));
    let q = t.question(id);
    assert_eq!(q["can_replace"], false);
    // 就算回答「取代」也只會變成「兩個都保留」。
    t.answer(id, "replace", false);
    assert_eq!(t.wait(id)["state"], "done");
    assert_eq!(fs::read(&f).unwrap(), b"me");
    assert_eq!(fs::read(t.root.join("d/self (2).txt")).unwrap(), b"me");
    assert!(t.recycled().is_empty());
}

#[test]
fn moving_on_the_same_disk_is_a_rename_and_keeps_everything() {
    let t = setup();
    let f = t.mk("from/movie.mkv", &vec![1u8; 1_000_000]);
    t.mk("from/folder/inner.txt", b"inner");
    let mtime = fs::metadata(&f).unwrap().modified().unwrap();
    fs::create_dir_all(t.root.join("to")).unwrap();
    let id = t.start(json!({
        "op": "move",
        "sources": [loc(&f), loc(&t.root.join("from/folder"))],
        "dest": loc(&t.root.join("to")),
    }));
    let v = t.wait(id);
    assert_eq!(v["state"], "done", "{v}");
    assert!(!f.exists());
    assert!(!t.root.join("from/folder").exists());
    assert_eq!(
        fs::metadata(t.root.join("to/movie.mkv"))
            .unwrap()
            .modified()
            .unwrap(),
        mtime
    );
    assert_eq!(
        fs::read(t.root.join("to/folder/inner.txt")).unwrap(),
        b"inner"
    );
    assert_eq!(v["files_done"], 2);
}

#[test]
fn a_folder_cannot_go_into_itself() {
    let t = setup();
    t.mk("box/inner/x.txt", b"x");
    for op in ["copy", "move"] {
        let id = t.start(json!({"op": op, "sources": [loc(&t.root.join("box"))], "dest": loc(&t.root.join("box/inner"))}));
        let v = t.wait(id);
        assert_eq!(v["state"], "failed", "{v}");
        assert!(v["message"].as_str().unwrap().contains("自己裡面"));
    }
    assert_eq!(fs::read(t.root.join("box/inner/x.txt")).unwrap(), b"x");
}

#[test]
fn moving_into_an_existing_folder_merges_and_leaves_skipped_files_at_the_source() {
    let t = setup();
    t.mk("a/photos/1.jpg", b"one");
    t.mk("a/photos/2.jpg", b"two-new");
    t.mk("a/photos/sub/3.jpg", b"three");
    t.mk("b/photos/2.jpg", b"two-old");
    let id = t.start(json!({"op": "move", "sources": [loc(&t.root.join("a/photos"))], "dest": loc(&t.root.join("b")), "conflict": "skip"}));
    let v = t.wait(id);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(fs::read(t.root.join("b/photos/1.jpg")).unwrap(), b"one");
    assert_eq!(
        fs::read(t.root.join("b/photos/sub/3.jpg")).unwrap(),
        b"three"
    );
    assert_eq!(fs::read(t.root.join("b/photos/2.jpg")).unwrap(), b"two-old");
    // 略過的那個留在來源；其他的搬走了，空掉的子資料夾也拿掉了。
    assert_eq!(fs::read(t.root.join("a/photos/2.jpg")).unwrap(), b"two-new");
    assert!(!t.root.join("a/photos/1.jpg").exists());
    assert!(!t.root.join("a/photos/sub").exists());
}

#[test]
fn moving_with_replace_puts_the_old_target_in_the_recycle_area() {
    let t = setup();
    let f = t.mk("x/doc.txt", b"newer");
    t.mk("y/doc.txt", b"older");
    let id = t.start(json!({"op": "move", "sources": [loc(&f)], "dest": loc(&t.root.join("y")), "conflict": "replace"}));
    assert_eq!(t.wait(id)["state"], "done");
    assert!(!f.exists());
    assert_eq!(fs::read(t.root.join("y/doc.txt")).unwrap(), b"newer");
    assert_eq!(t.recycled(), vec![("y/doc.txt".into(), b"older".to_vec())]);
}

#[test]
fn moving_across_disks_copies_verifies_then_removes_the_source() {
    // /dev/shm 通常是另一個檔案系統；不是的話就跳過（同一顆碟的情況上面測過）。
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        return;
    }
    let t = setup();
    use std::os::unix::fs::MetadataExt;
    if fs::metadata(shm).unwrap().dev() == fs::metadata(&t.root).unwrap().dev() {
        return;
    }
    let other = tempfile::tempdir_in(shm).unwrap();
    t.mk("src/big.bin", &vec![3u8; 3_000_000]);
    t.mk("src/dir/small.txt", b"small");
    let id = t.start(json!({
        "op": "move",
        "sources": [loc(&t.root.join("src/big.bin")), loc(&t.root.join("src/dir"))],
        "dest": loc(other.path()),
    }));
    let v = t.wait(id);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(
        fs::read(other.path().join("big.bin")).unwrap().len(),
        3_000_000
    );
    assert_eq!(
        fs::read(other.path().join("dir/small.txt")).unwrap(),
        b"small"
    );
    assert!(!t.root.join("src/big.bin").exists());
    assert!(!t.root.join("src/dir").exists());
    no_partials(other.path());
}

#[test]
fn recycling_and_restoring_round_trip() {
    let t = setup();
    let f = t.mk("docs/report.docx", b"report");
    t.mk("docs/old/notes.txt", b"notes");
    let id = t.start(json!({"op": "recycle", "sources": [loc(&f), loc(&t.root.join("docs/old"))]}));
    let v = t.wait(id);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["done"], 2);
    assert!(!f.exists());
    assert_eq!(
        t.recycled(),
        vec![
            ("docs/old/notes.txt".into(), b"notes".to_vec()),
            ("docs/report.docx".into(), b"report".to_vec())
        ]
    );
    // 找到回收區裡那一份，還原。
    let base = t.root.join(".mc-recycle");
    let stamp = fs::read_dir(&base).unwrap().next().unwrap().unwrap().path();
    let inbin = stamp.join("docs/report.docx");
    let listing = t.call("list", json!({"loc": loc(&stamp.join("docs"))}));
    assert_eq!(listing["in_recycle"], true);
    let id = t.start(json!({"op": "restore", "sources": [loc(&inbin)]}));
    assert_eq!(t.wait(id)["state"], "done");
    assert_eq!(fs::read(&f).unwrap(), b"report");
    // 原位已經有東西：問，兩個都保留。
    let id = t.start(json!({"op": "recycle", "sources": [loc(&f)]}));
    t.wait(id);
    t.mk("docs/report.docx", b"rewritten");
    let again: Vec<PathBuf> = fs::read_dir(&base)
        .unwrap()
        .flatten()
        .map(|e| e.path().join("docs/report.docx"))
        .filter(|p| p.exists())
        .collect();
    assert_eq!(again.len(), 1);
    let id = t.start(json!({"op": "restore", "sources": [loc(&again[0])]}));
    let q = t.question(id);
    assert_eq!(q["can_replace"], true);
    t.answer(id, "keep_both", false);
    assert_eq!(t.wait(id)["state"], "done");
    assert_eq!(fs::read(&f).unwrap(), b"rewritten");
    assert_eq!(
        fs::read(t.root.join("docs/report (2).docx")).unwrap(),
        b"report"
    );
}

#[test]
fn things_already_in_the_recycle_area_are_not_recycled_again() {
    let t = setup();
    let f = t.mk("z.txt", b"z");
    let id = t.start(json!({"op": "recycle", "sources": [loc(&f)]}));
    t.wait(id);
    let base = t.root.join(".mc-recycle");
    let stamp = fs::read_dir(&base).unwrap().next().unwrap().unwrap().path();
    let id = t.start(json!({"op": "recycle", "sources": [loc(&stamp.join("z.txt"))]}));
    let v = t.wait(id);
    assert_eq!(v["error_count"], 1, "{v}");
    assert!(stamp.join("z.txt").exists());
    // 回收區資料夾本身也不能回收。
    let id = t.start(json!({"op": "recycle", "sources": [loc(&base)]}));
    assert_eq!(t.wait(id)["error_count"], 1);
    assert!(base.exists());
}

#[test]
fn cancelling_a_copy_leaves_no_half_files() {
    let t = setup();
    t.mk("src/huge.bin", &vec![5u8; 64 * 1024 * 1024]);
    fs::create_dir_all(t.root.join("dst")).unwrap();
    // 只同時跑一個工作，並且先暫停它，確定取消發生在複製途中。
    let id = t.start(json!({"op": "copy", "sources": [loc(&t.root.join("src/huge.bin"))], "dest": loc(&t.root.join("dst"))}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while t.view(id)["bytes_done"].as_u64().unwrap() == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    t.call("job_control", json!({"id": id, "action": "cancel"}));
    let v = t.wait(id);
    assert_eq!(v["state"], "cancelled");
    assert!(!t.root.join("dst/huge.bin").exists());
    no_partials(&t.root);
}

#[test]
fn folders_and_names_from_the_toolbar() {
    let t = setup();
    let r = t.call("mkdir", json!({"loc": loc(&t.root), "name": "新資料夾"}));
    let p = PathBuf::from(r["loc"]["path"].as_str().unwrap());
    assert!(p.is_dir());
    assert_eq!(
        t.call_err("mkdir", json!({"loc": loc(&t.root), "name": "新資料夾"}))
            .code,
        "exists"
    );
    assert_eq!(
        t.call_err("mkdir", json!({"loc": loc(&t.root), "name": "a|b"}))
            .code,
        "bad_name"
    );
    let r = t.call("rename", json!({"loc": loc(&p), "new_name": "改名後"}));
    assert!(r["loc"]["path"].as_str().unwrap().ends_with("改名後"));
    assert!(t.root.join("改名後").is_dir());
    let l = t.call("list", json!({"loc": loc(&t.root)}));
    let names: Vec<&str> = l["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"改名後"));
    assert!(
        !names.contains(&".mc-recycle"),
        "預設不顯示隱藏項目（Linux 上點開頭的名字）"
    );
    t.call("settings_set", json!({"patch": {"show_hidden": true}}));
    let l = t.call("list", json!({"loc": loc(&t.root)}));
    assert!(l["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["name"] == ".mc-recycle"));
}

#[test]
fn typed_paths_are_resolved() {
    let t = setup();
    let r = t.call(
        "resolve_path",
        json!({"input": format!("{}/../data", s(&t.root))}),
    );
    assert_eq!(r["loc"]["path"], s(&t.root));
    assert_eq!(
        t.call_err("resolve_path", json!({"input": "/definitely/not/here"}))
            .code,
        "not_found"
    );
}

#[test]
fn favorites_and_settings_persist() {
    let tmp = tempfile::tempdir().unwrap();
    let opts = AppOptions::new(tmp.path().join("c"), Some(tmp.path().join("s")));
    {
        let app = App::new(opts.clone()).unwrap();
        app.call(
            "favorite_add",
            json!({"loc": {"fs": "local", "path": "/tmp"}}),
        )
        .unwrap();
        app.call(
            "settings_set",
            json!({"patch": {"language": "en", "theme": "dark"}}),
        )
        .unwrap();
        assert!(app
            .call("settings_set", json!({"patch": {"max_jobs": 99}}))
            .is_err());
    }
    let app = App::new(opts).unwrap();
    let p = app.call("places", json!({})).unwrap();
    assert_eq!(p["favorites"], json!([{"fs": "local", "path": "/tmp"}]));
    let s = app.call("settings_get", json!({})).unwrap();
    assert_eq!(s["language"], "en");
    assert_eq!(s["theme"], "dark");
}

#[test]
fn unknown_commands_and_bad_arguments_are_errors_not_crashes() {
    let t = setup();
    assert_eq!(t.call_err("frobnicate", json!({})).code, "unknown_command");
    assert_eq!(t.call_err("list", json!({"nope": 1})).code, "bad_args");
    assert_eq!(
        t.call_err(
            "start",
            json!({"spec": {"op": "copy", "sources": [], "dest": loc(&t.root)}})
        )
        .code,
        "bad_args"
    );
    // 不存在的雲端帳號：rclone 回報找不到（沒裝 rclone 的電腦則是 no_rclone），不會當掉。
    let code = t
        .call_err(
            "list",
            json!({"loc": {"fs": "remote", "remote": "x", "path": ""}}),
        )
        .code;
    assert!(code == "rclone" || code == "no_rclone", "{code}");
}

// ---------- 同步配對 ----------

fn pair(t: &T) -> (String, PathBuf, PathBuf) {
    let a = t.root.join("A");
    let b = t.root.join("B");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let r = t.call(
        "pair_add",
        json!({"a": s(&a), "b": s(&b), "excludes": ["*.tmp", " "]}),
    );
    (r["id"].as_str().unwrap().to_string(), a, b)
}

fn run(t: &T, id: &str, apply: bool, approve: bool) -> Value {
    let job = t.call(
        "pair_run",
        json!({"id": id, "apply": apply, "approve": approve}),
    )["id"]
        .as_u64()
        .unwrap();
    let v = t.wait(job);
    assert_eq!(v["state"], "done", "{v}");
    v["result"]["summary"].clone()
}

#[test]
fn a_pair_previews_syncs_and_reports_conflicts() {
    let t = setup();
    let (id, a, b) = pair(&t);
    fs::write(a.join("one.txt"), b"one").unwrap();
    fs::write(b.join("two.txt"), b"two").unwrap();
    fs::write(a.join("skip.tmp"), b"tmp").unwrap();

    let s = run(&t, &id, false, false);
    assert_eq!(s["applied"], false);
    assert_eq!(s["status"], "done");
    let codes: Vec<&str> = s["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, vec!["a_to_b_new", "b_to_a_new"]);
    assert!(!b.join("one.txt").exists(), "預覽不動檔案");

    let s = run(&t, &id, true, false);
    assert_eq!(s["applied"], true);
    assert_eq!(fs::read(b.join("one.txt")).unwrap(), b"one");
    assert_eq!(fs::read(a.join("two.txt")).unwrap(), b"two");
    assert!(!b.join("skip.tmp").exists(), "排除規則生效");
    assert_eq!(run(&t, &id, true, false)["status"], "in_sync");

    // 兩邊都改：衝突，列出兩邊的大小。
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(a.join("one.txt"), b"A version").unwrap();
    fs::write(b.join("one.txt"), b"B version!!").unwrap();
    let s = run(&t, &id, true, false);
    assert_eq!(s["status"], "problems");
    let p = &s["problems"][0];
    assert_eq!(p["path"], "one.txt");
    assert_eq!(p["code"], "both_changed");
    assert_eq!(p["a"]["size"], 9);
    assert_eq!(p["b"]["size"], 11);
    assert_eq!(fs::read(a.join("one.txt")).unwrap(), b"A version");
    assert_eq!(fs::read(b.join("one.txt")).unwrap(), b"B version!!");

    // 保留 A：B 那份進 B 的回收區，再同步一次就把 A 的放到 B。
    let r = t.call(
        "pair_resolve",
        json!({"id": id, "path": "one.txt", "choice": "keep_a", "expect": p["b"]}),
    );
    assert!(r["recycled"].as_str().unwrap().contains(".mc-recycle"));
    let s = run(&t, &id, true, false);
    assert_eq!(s["status"], "done", "{s}");
    assert_eq!(fs::read(b.join("one.txt")).unwrap(), b"A version");
    let recycled = PathBuf::from(r["recycled"].as_str().unwrap());
    assert_eq!(fs::read(recycled).unwrap(), b"B version!!");

    let pairs = t.call("pairs", json!({}));
    assert_eq!(pairs["pairs"][0]["last"]["status"], "done");
}

#[test]
fn keep_both_makes_both_versions_appear_on_both_sides() {
    let t = setup();
    let (id, a, b) = pair(&t);
    fs::write(a.join("doc.txt"), b"base").unwrap();
    run(&t, &id, true, false);
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(a.join("doc.txt"), b"from A").unwrap();
    fs::write(b.join("doc.txt"), b"from B, longer").unwrap();
    let s = run(&t, &id, true, false);
    assert_eq!(s["status"], "problems");
    // 決定之後檔案又被改了：不動。
    let stale = json!({"size": 1, "mtime": 0});
    assert_eq!(
        t.call_err(
            "pair_resolve",
            json!({"id": id, "path": "doc.txt", "choice": "keep_both", "expect": stale})
        )
        .code,
        "changed"
    );
    t.call("pair_resolve", json!({"id": id, "path": "doc.txt", "choice": "keep_both", "expect": s["problems"][0]["b"]}));
    let s = run(&t, &id, true, false);
    assert_eq!(s["status"], "done", "{s}");
    let names = |d: &Path| {
        let mut v: Vec<String> = fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        v.sort();
        v
    };
    assert_eq!(names(&a), names(&b));
    assert_eq!(names(&a).len(), 2);
    assert_eq!(fs::read(b.join("doc.txt")).unwrap(), b"from A");
}

#[test]
fn the_breaker_halts_and_approval_lets_it_through() {
    let t = setup();
    let (id, a, b) = pair(&t);
    for i in 0..12 {
        fs::write(a.join(format!("f{i}.txt")), format!("{i}")).unwrap();
    }
    run(&t, &id, true, false);
    for i in 0..9 {
        fs::remove_file(a.join(format!("f{i}.txt"))).unwrap();
    }
    let s = run(&t, &id, true, false);
    assert_eq!(s["status"], "halted");
    assert_eq!(s["halted"][0]["side"], "A");
    assert_eq!(s["halted"][0]["kind"], "vanish");
    assert_eq!(s["halted"][0]["n"], 9);
    assert_eq!(
        fs::read_dir(&b)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .count(),
        12
    );
    let s = run(&t, &id, true, true);
    assert_eq!(s["status"], "done");
    assert_eq!(
        fs::read_dir(&b)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .count(),
        3
    );
}

#[test]
fn pairs_cannot_overlap_nest_or_repeat() {
    let t = setup();
    let (id, a, b) = pair(&t);
    let c = t.root.join("C");
    fs::create_dir_all(a.join("sub")).unwrap();
    fs::create_dir_all(&c).unwrap();
    assert_eq!(
        t.call_err("pair_add", json!({"a": s(&a), "b": s(&b)})).code,
        "exists"
    );
    assert_eq!(
        t.call_err("pair_add", json!({"a": s(&b), "b": s(&a)})).code,
        "overlap"
    );
    assert_eq!(
        t.call_err("pair_add", json!({"a": s(&a.join("sub")), "b": s(&c)}))
            .code,
        "overlap"
    );
    assert_eq!(
        t.call_err("pair_add", json!({"a": s(&c), "b": s(&c)})).code,
        "bad_pair"
    );
    assert_eq!(
        t.call_err(
            "pair_add",
            json!({"a": s(&c), "b": s(&t.root.join("nope"))})
        )
        .code,
        "bad_pair"
    );
    t.call("pair_remove", json!({"id": id}));
    assert_eq!(t.call("pairs", json!({}))["pairs"], json!([]));
    assert!(a.exists() && b.exists(), "拿掉同步只是拿掉清單");
}

#[test]
fn progress_reaches_the_event_bus() {
    let t = setup();
    t.mk("e/x.txt", b"x");
    fs::create_dir_all(t.root.join("f")).unwrap();
    let id = t.start(json!({"op": "copy", "sources": [loc(&t.root.join("e/x.txt"))], "dest": loc(&t.root.join("f"))}));
    t.wait(id);
    let b = t.call("events_since", json!({"after": 0, "timeout_ms": 10}));
    let names: Vec<&str> = b["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"jobs"));
    assert!(names.contains(&"fs_changed"));
}

#[test]
fn a_finished_job_can_be_retried_and_cleared() {
    let t = setup();
    let f = t.mk("r/1.txt", b"1");
    fs::create_dir_all(t.root.join("s")).unwrap();
    let id = t.start(json!({"op": "copy", "sources": [loc(&f)], "dest": loc(&t.root.join("s"))}));
    t.wait(id);
    let id2 = t.call("retry", json!({"id": id}))["id"].as_u64().unwrap();
    assert_ne!(id, id2);
    let q = t.question(id2);
    assert_eq!(q["name"], "1.txt");
    t.answer(id2, "skip", false);
    t.wait(id2);
    assert!(t.call("jobs_clear", json!({}))["removed"].as_u64().unwrap() >= 2);
    assert_eq!(t.call("jobs", json!({}))["jobs"], json!([]));
}
