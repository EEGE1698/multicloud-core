//! 單向同步（鏡像、鏡像更新、更新、自訂）、排程、接續、即時、執行紀錄、通知——全部從 `App::call` 進去。
//! 雲端那幾個要 PATH 上有 rclone（沒有就跳過）。

use mcm_app::{App, AppOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

struct T {
    _tmp: tempfile::TempDir,
    app: App,
    root: PathBuf,
    cloud: PathBuf,
}

fn have_rclone() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn setup() -> T {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let root = base.join("data");
    let cloud = base.join("cloud");
    fs::create_dir_all(root.join(".mc-recycle")).unwrap();
    fs::create_dir_all(&cloud).unwrap();
    let conf = base.join("config").join("rclone");
    fs::create_dir_all(&conf).unwrap();
    fs::write(
        conf.join("rclone.conf"),
        format!("[cloud]\ntype = alias\nremote = {}\n\n[mem]\ntype = memory\n", cloud.display()),
    )
    .unwrap();
    let mut opts = AppOptions::new(base.join("config"), Some(base.join("state")));
    opts.scheduler = false;
    let app = App::new(opts).unwrap();
    T {
        _tmp: tmp,
        app,
        root,
        cloud,
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64
}

impl T {
    fn call(&self, cmd: &str, a: Value) -> Value {
        self.app.call(cmd, a).unwrap_or_else(|e| panic!("{cmd} 失敗：{e:?}"))
    }

    fn call_err(&self, cmd: &str, a: Value) -> mcm_app::ApiError {
        self.app.call(cmd, a).expect_err("應該失敗")
    }

    fn mk(&self, base: &Path, rel: &str, data: &[u8]) -> PathBuf {
        let p = base.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }

    /// 設修改時間（秒）。
    fn age(&self, p: &Path, secs_ago: u64) {
        let t = SystemTime::now() - Duration::from_secs(secs_ago);
        fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    fn add(&self, a: &str, b: &str, extra: Value) -> String {
        let mut args = json!({"a": a, "b": b});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        self.call("pair_add", args)["id"].as_str().unwrap().to_string()
    }

    fn wait(&self, id: u64) -> Value {
        let v = self.app.jobs().wait(id, Duration::from_secs(60)).unwrap();
        assert!(v.state.finished(), "工作沒有結束：{v:?}");
        serde_json::to_value(v).unwrap()
    }

    /// 跑一次，回傳摘要。
    fn run(&self, pair: &str, apply: bool, approve: bool) -> Value {
        let id = self.call("pair_run", json!({"id": pair, "apply": apply, "approve": approve}))["id"]
            .as_u64()
            .unwrap();
        let v = self.wait(id);
        assert_eq!(v["state"], "done", "{v}");
        v["result"]["summary"].clone()
    }

    fn pair(&self, id: &str) -> Value {
        self.call("pairs", json!({}))["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .cloned()
            .unwrap()
    }

    /// 等所有工作結束。
    fn idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.app.busy() {
            assert!(Instant::now() < deadline, "工作一直沒結束");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn groups(sum: &Value) -> Vec<(String, u64)> {
    sum["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["code"].as_str().unwrap().to_string(), g["count"].as_u64().unwrap()))
        .collect()
}

fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(".mc-recycle") {
                continue;
            }
            let p = e.path();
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

fn recycled(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir.join(".mc-recycle")) {
        for st in rd.flatten() {
            if st.path().is_dir() {
                out.extend(tree(&st.path()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn mirror_makes_b_like_a_and_keeps_everything_it_replaces() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    t.mk(&a, "new.txt", b"new");
    t.mk(&a, "sub/deep.txt", b"deep");
    t.mk(&a, "changed.txt", b"A version");
    t.mk(&a, "same.txt", b"same");
    fs::create_dir_all(a.join("empty/inner")).unwrap();
    t.mk(&b, "changed.txt", b"B old");
    let same_b = t.mk(&b, "same.txt", b"same");
    t.mk(&b, "extra.txt", b"extra");
    t.mk(&b, "olddir/x.txt", b"x");
    t.age(&b.join("changed.txt"), 3600);
    // 內容一樣、只有時間不同：讀內容比，不傳
    t.age(&same_b, 7200);
    let id = t.add(&s(&a), &s(&b), json!({"mode": "mirror"}));
    let p = t.pair(&id);
    assert_eq!(p["mode"], "mirror");
    assert_eq!(p["mode_label"], "鏡像");

    let pre = t.run(&id, false, false);
    assert_eq!(pre["applied"], false);
    assert_eq!(
        groups(&pre),
        vec![
            ("a_to_b_new".into(), 2),
            ("a_to_b_update".into(), 1),
            ("recycle_b".into(), 2),
            ("mkdir_b".into(), 2),
        ],
        "{pre}"
    );
    assert_eq!(tree(&b).len(), 4, "預覽不動任何東西");

    let done = t.run(&id, true, false);
    assert_eq!(done["status"], "done", "{done}");
    assert_eq!(tree(&b), tree(&a));
    assert!(b.join("empty/inner").is_dir(), "空資料夾也建");
    assert_eq!(
        recycled(&b),
        vec![
            ("changed.txt".into(), b"B old".to_vec()),
            ("extra.txt".into(), b"extra".to_vec()),
            ("olddir/x.txt".into(), b"x".to_vec()),
        ]
    );
    let again = t.run(&id, true, false);
    assert_eq!(again["status"], "in_sync", "{again}");
    // A 不會被動到
    assert_eq!(tree(&a).len(), 4);
}

#[test]
fn mirror_update_and_update_leave_newer_or_extra_files_alone() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    let fa = t.mk(&a, "f.txt", b"A");
    t.age(&fa, 3600);
    t.mk(&b, "f.txt", b"B is newer");
    t.mk(&b, "extra.txt", b"e");
    let id = t.add(&s(&a), &s(&b), json!({"mode": "mirror_update"}));
    let sum = t.run(&id, true, false);
    assert_eq!(groups(&sum), vec![("recycle_b".into(), 1), ("kept_b_newer".into(), 1)], "{sum}");
    assert_eq!(fs::read(b.join("f.txt")).unwrap(), b"B is newer");
    assert!(!b.join("extra.txt").exists());

    // 改成「更新」：只加不刪
    t.call("pair_update", json!({"id": id, "mode": "update"}));
    t.mk(&b, "extra2.txt", b"e2");
    t.mk(&a, "n.txt", b"n");
    let sum = t.run(&id, true, false);
    assert_eq!(groups(&sum), vec![("a_to_b_new".into(), 1), ("kept_b_newer".into(), 1), ("kept_only_b".into(), 1)], "{sum}");
    assert!(b.join("extra2.txt").exists());
    assert_eq!(fs::read(b.join("n.txt")).unwrap(), b"n");
}

#[test]
fn custom_rules_can_copy_both_ways() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    t.mk(&a, "only_a.txt", b"a");
    t.mk(&b, "only_b.txt", b"b");
    let rules = json!({"only_a": "copy_to_b", "only_b": "copy_to_a", "a_newer": "copy_to_b", "b_newer": "copy_to_a", "differ": "skip"});
    assert_eq!(t.call_err("pair_add", json!({"a": s(&a), "b": s(&b), "mode": "custom"})).code, "bad_rules");
    let bad = json!({"only_a": "copy_to_a", "only_b": "copy_to_a", "a_newer": "skip", "b_newer": "skip", "differ": "skip"});
    assert_eq!(t.call_err("pair_add", json!({"a": s(&a), "b": s(&b), "mode": "custom", "rules": bad})).code, "bad_rules");
    let id = t.add(&s(&a), &s(&b), json!({"mode": "custom", "rules": rules}));
    let sum = t.run(&id, true, false);
    assert_eq!(groups(&sum), vec![("a_to_b_new".into(), 1), ("b_to_a_new".into(), 1)]);
    assert_eq!(tree(&a), tree(&b));
}

#[test]
fn the_breaker_stops_a_mirror_from_an_empty_or_wrong_source() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    fs::create_dir_all(&a).unwrap();
    for i in 0..12 {
        t.mk(&b, &format!("f{i}.txt"), b"keep me");
    }
    let id = t.add(&s(&a), &s(&b), json!({"mode": "mirror"}));
    let sum = t.run(&id, true, false);
    assert_eq!(sum["status"], "halted", "{sum}");
    assert_eq!(sum["halted"][0]["kind"], "empty_source");
    assert_eq!(tree(&b).len(), 12, "保險絲跳了：什麼都沒動");
    // 一半以上
    for i in 0..3 {
        t.mk(&a, &format!("f{i}.txt"), b"keep me");
    }
    let sum = t.run(&id, false, false);
    assert_eq!(sum["status"], "halted", "{sum}");
    assert_eq!(sum["halted"][0]["kind"], "mass_recycle");
    assert_eq!(sum["halted"][0]["n"], 9);
    // 你確認了才做（而且還是放進回收區，不是刪掉）
    let sum = t.run(&id, true, true);
    assert_eq!(sum["status"], "done", "{sum}");
    assert_eq!(tree(&b).len(), 3);
    assert_eq!(recycled(&b).len(), 9);
}

#[test]
fn a_missing_destination_is_created_and_two_way_stays_local() {
    let t = setup();
    let a = t.root.join("A");
    t.mk(&a, "x.txt", b"x");
    let b = t.root.join("new/B");
    let id = t.add(&s(&a), &s(&b), json!({"mode": "update"}));
    assert!(b.is_dir(), "單向同步的 B 不存在就建");
    t.run(&id, true, false);
    assert_eq!(fs::read(b.join("x.txt")).unwrap(), b"x");
    // 雙向的 B 一定要已經存在
    assert_eq!(t.call_err("pair_add", json!({"a": s(&a.join("x2")), "b": s(&t.root.join("nope"))})).code, "bad_pair");
    // A 和 B 不能重疊
    assert_eq!(t.call_err("pair_add", json!({"a": s(&a), "b": s(&a.join("in")), "mode": "mirror"})).code, "bad_pair");
    // 同一個 A 備份到兩個地方可以（A 不會被寫入）
    let c = t.root.join("C");
    t.add(&s(&a), &s(&c), json!({"mode": "mirror"}));
    // 但寫入的那一邊不能重疊
    fs::create_dir_all(t.root.join("D")).unwrap();
    assert_eq!(t.call_err("pair_add", json!({"a": s(&t.root.join("D")), "b": s(&c.join("x")), "mode": "mirror"})).code, "overlap");
}

#[test]
fn schedules_run_when_due_and_are_logged() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    t.mk(&a, "1.txt", b"1");
    assert_eq!(
        t.call_err("pair_add", json!({"a": s(&a), "b": s(&b), "mode": "mirror", "schedule": {"kind": "interval", "minutes": 1}})).code,
        "bad_schedule"
    );
    let id = t.add(&s(&a), &s(&b), json!({"mode": "mirror", "schedule": {"kind": "interval", "minutes": 30}}));
    let p = t.pair(&id);
    assert_eq!(p["schedule_text"], "每 30 分鐘");
    let next = p["next_run"].as_i64().unwrap();
    assert!((next - now() - 1800).abs() < 10, "{next}");
    // 還沒到：不跑
    t.app.tick(next - 5);
    t.idle();
    assert!(!b.join("1.txt").exists());
    // 到了：跑，下一次往後推
    t.app.tick(next + 1);
    t.idle();
    assert_eq!(fs::read(b.join("1.txt")).unwrap(), b"1");
    let p = t.pair(&id);
    assert!(p["next_run"].as_i64().unwrap() >= next + 1800);
    assert_eq!(p["last"]["status"], "done");
    // 執行紀錄：最新的在前、記得是誰叫它跑的
    t.run(&id, false, false);
    let log = t.call("pair_log", json!({"id": id}))["entries"].clone();
    assert_eq!(log.as_array().unwrap().len(), 2);
    assert_eq!(log[0]["trigger"], "manual");
    assert_eq!(log[0]["preview"], true);
    assert_eq!(log[1]["trigger"], "schedule");
    assert_eq!(log[1]["status"], "done");
    assert_eq!(log[1]["groups"][0]["code"], "a_to_b_new");
    // 暫停排程：到時間也不跑
    t.call("pair_update", json!({"id": id, "paused": true}));
    t.mk(&a, "2.txt", b"2");
    t.app.tick(now() + 100_000);
    t.idle();
    assert!(!b.join("2.txt").exists());
}

#[test]
fn chained_pairs_run_after_the_first_succeeds() {
    let t = setup();
    let (a, b, c) = (t.root.join("A"), t.root.join("B"), t.root.join("C"));
    t.mk(&a, "f.txt", b"f");
    let first = t.add(&s(&a), &s(&b), json!({"mode": "mirror"}));
    let second = t.add(&s(&b), &s(&c), json!({"mode": "mirror", "schedule": {"kind": "after", "pair": first}}));
    // 繞一圈不行
    assert_eq!(
        t.call_err("pair_update", json!({"id": first, "schedule": {"kind": "after", "pair": second}})).code,
        "bad_schedule"
    );
    assert_eq!(t.call_err("pair_update", json!({"id": first, "schedule": {"kind": "after", "pair": "nope"}})).code, "bad_schedule");
    t.run(&first, true, false);
    t.idle();
    assert_eq!(fs::read(c.join("f.txt")).unwrap(), b"f", "第二組自動接著跑");
    let log = t.call("pair_log", json!({"id": second}))["entries"].clone();
    assert_eq!(log[0]["trigger"], "after");
    // 預覽不會帶動後面那一組
    t.mk(&a, "g.txt", b"g");
    t.run(&first, false, false);
    t.idle();
    assert_eq!(t.call("pair_log", json!({"id": second}))["entries"].as_array().unwrap().len(), 1);
}

#[test]
fn realtime_pairs_watch_local_folders_and_run_after_things_settle() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    t.mk(&a, "start.txt", b"s");
    let id = t.add(&s(&a), &s(&b), json!({"mode": "mirror", "schedule": {"kind": "realtime"}}));
    assert_eq!(t.pair(&id)["schedule_text"], "即時");
    t.mk(&a, "changed.txt", b"c");
    // 等檔案系統的變動通知進來，再過安靜時間
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        t.app.tick(now() + 11);
        t.idle();
        if b.join("changed.txt").exists() {
            break;
        }
        assert!(Instant::now() < deadline, "即時同步沒有跑");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(fs::read(b.join("start.txt")).unwrap(), b"s");
    let log = t.call("pair_log", json!({"id": id}))["entries"].clone();
    assert_eq!(log[0]["trigger"], "realtime");
}

#[test]
fn scheduled_problems_send_a_notification() {
    let t = setup();
    let (a, b) = (t.root.join("A"), t.root.join("B"));
    fs::create_dir_all(&a).unwrap();
    t.mk(&b, "x.txt", b"x");
    let id = t.add(&s(&a), &s(&b), json!({"mode": "mirror", "schedule": {"kind": "daily", "at": "03:00"}}));
    let before = t.call("events_since", json!({"after": 0}))["latest"].as_u64().unwrap();
    t.app.tick(t.pair(&id)["next_run"].as_i64().unwrap() + 1);
    t.idle();
    let ev = t.call("events_since", json!({"after": before}));
    let notes: Vec<&Value> = ev["events"].as_array().unwrap().iter().filter(|e| e["name"] == "notify").collect();
    assert_eq!(notes.len(), 1, "{ev}");
    assert!(notes[0]["payload"]["body"].as_str().unwrap().contains("保險絲"));
    // 手動跑不通知
    let before = t.call("events_since", json!({"after": 0}))["latest"].as_u64().unwrap();
    t.run(&id, true, false);
    let ev = t.call("events_since", json!({"after": before}));
    assert!(!ev["events"].as_array().unwrap().iter().any(|e| e["name"] == "notify"));
}

#[test]
fn mirror_to_and_from_the_cloud() {
    if !have_rclone() {
        eprintln!("沒有 rclone，跳過");
        return;
    }
    let t = setup();
    let a = t.root.join("A");
    t.mk(&a, "photo.jpg", &vec![9u8; 50_000]);
    t.mk(&a, "docs/readme.txt", b"hello");
    fs::create_dir_all(a.join("empty")).unwrap();
    t.mk(&t.cloud, "backup/stale.txt", b"stale");
    let id = t.add(&s(&a), "cloud:backup", json!({"mode": "mirror"}));
    assert_eq!(t.pair(&id)["b_loc"], json!({"fs": "remote", "remote": "cloud", "path": "backup"}));
    let sum = t.run(&id, true, false);
    assert_eq!(sum["status"], "done", "{sum}");
    assert_eq!(tree(&t.cloud.join("backup")), tree(&a));
    assert!(t.cloud.join("backup/empty").is_dir());
    // 多出來的進了雲端帳號的回收區
    assert!(recycled(&t.cloud).iter().any(|(p, d)| p.ends_with("stale.txt") && d == b"stale"), "{:?}", recycled(&t.cloud));
    assert_eq!(t.run(&id, true, false)["status"], "in_sync", "時間保留了，第二次不用再傳");

    // 雲端 → 本機（記憶體雲：有 MD5）
    t.call("mkdir", json!({"loc": {"fs": "remote", "remote": "mem", "path": ""}, "name": "src"}));
    let up = t.add(&s(&a), "mem:src", json!({"mode": "update"}));
    assert_eq!(t.run(&up, true, false)["status"], "done");
    let back = t.root.join("Back");
    let down = t.add("mem:src", &s(&back), json!({"mode": "mirror"}));
    let sum = t.run(&down, true, false);
    assert_eq!(sum["status"], "done", "{sum}");
    assert_eq!(tree(&back), tree(&a));
    assert_eq!(t.run(&down, true, false)["status"], "in_sync");
    // B 端（本機）改了一個檔：鏡像以 A 為準，改過的那份進回收區
    t.mk(&back, "docs/readme.txt", b"edited locally");
    let sum = t.run(&down, true, false);
    assert_eq!(groups(&sum), vec![("a_to_b_update".into(), 1)], "{sum}");
    assert_eq!(fs::read(back.join("docs/readme.txt")).unwrap(), b"hello");
    assert!(recycled(&back).iter().any(|(_, d)| d == b"edited locally"));
}
