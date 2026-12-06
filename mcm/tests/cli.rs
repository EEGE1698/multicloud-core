//! 命令列：從 `mcm::cli::run` 進去，跟使用者敲指令走一樣的路，檢查結束碼、輸出與真資料夾。

mod common;

use common::{files, live, set_mtime, write, Fixture};

fn mcm(args: Vec<String>) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = mcm::cli::run(args, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn sync(f: &Fixture, extra: &[&str]) -> (i32, String, String) {
    let mut args = vec![
        "sync".to_string(),
        f.a.to_string_lossy().into_owned(),
        f.b.to_string_lossy().into_owned(),
        "--state-dir".to_string(),
        f.state.to_string_lossy().into_owned(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    mcm(args)
}

#[test]
fn preview_changes_nothing_and_apply_syncs_both_ways() {
    let f = Fixture::new();
    write(&f.a, "one.txt", b"one");
    write(&f.a, "sub/two.txt", b"two");
    write(&f.b, "three.txt", b"three");

    let (code, out, err) = sync(&f, &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("預覽") && out.contains("會做的事"), "{out}");
    assert!(out.contains("one.txt") && out.contains("sub/two.txt") && out.contains("three.txt"));
    assert_eq!(live(&f.a).len(), 2, "預覽不能動 A");
    assert_eq!(live(&f.b).len(), 1, "預覽不能動 B");

    let (code, out, err) = sync(&f, &["--apply"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("已經做的事"), "{out}");
    assert_eq!(live(&f.a), live(&f.b));
    assert_eq!(live(&f.a).len(), 3);

    let (code, out, _) = sync(&f, &["--apply"]);
    assert_eq!(code, 0);
    assert!(out.contains("已經一致"), "{out}");
}

#[test]
fn an_update_moves_the_old_version_to_the_recycle_area_of_the_side_it_replaced() {
    let f = Fixture::new();
    write(&f.a, "doc.txt", b"v1");
    set_mtime(&f.a, "doc.txt", 1_700_000_000);
    assert_eq!(sync(&f, &["--apply"]).0, 0);

    write(&f.a, "doc.txt", b"version two");
    set_mtime(&f.a, "doc.txt", 1_700_000_500);
    let (code, out, _) = sync(&f, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("更新"), "{out}");
    assert_eq!(std::fs::read(f.b.join("doc.txt")).unwrap(), b"version two");

    let old: Vec<Vec<u8>> = files(&f.b, true)
        .into_iter()
        .filter(|(k, _)| k.starts_with(".mc-recycle/"))
        .map(|(_, v)| v)
        .collect();
    assert_eq!(old, vec![b"v1".to_vec()], "舊版要在 B 的回收區");
}

#[test]
fn a_delete_on_one_side_recycles_the_copy_on_the_other_it_never_deletes() {
    let f = Fixture::new();
    write(&f.a, "keep.txt", b"keep");
    write(&f.a, "gone.txt", b"precious");
    assert_eq!(sync(&f, &["--apply"]).0, 0);

    std::fs::remove_file(f.a.join("gone.txt")).unwrap();
    let (code, out, _) = sync(&f, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("回收區") && out.contains("gone.txt"), "{out}");
    assert!(!f.b.join("gone.txt").exists());
    let kept = files(&f.b, true);
    assert!(
        kept.iter().any(|(k, v)| k.starts_with(".mc-recycle/")
            && k.ends_with("gone.txt")
            && v == b"precious"),
        "{kept:?}"
    );
}

#[test]
fn a_conflict_is_reported_and_neither_side_is_touched() {
    let f = Fixture::new();
    write(&f.a, "c.txt", b"base");
    set_mtime(&f.a, "c.txt", 1_700_000_000);
    assert_eq!(sync(&f, &["--apply"]).0, 0);

    write(&f.a, "c.txt", b"from A");
    set_mtime(&f.a, "c.txt", 1_700_000_100);
    write(&f.b, "c.txt", b"from B, longer");
    set_mtime(&f.b, "c.txt", 1_700_000_200);

    let (code, out, _) = sync(&f, &["--apply"]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("需要你處理") && out.contains("c.txt") && out.contains("兩邊都改過"),
        "{out}"
    );
    assert_eq!(std::fs::read(f.a.join("c.txt")).unwrap(), b"from A");
    assert_eq!(std::fs::read(f.b.join("c.txt")).unwrap(), b"from B, longer");
    // 預覽時有問題不算失敗：只是告訴你。
    assert_eq!(sync(&f, &[]).0, 0);
}

#[test]
fn the_breaker_stops_a_mass_vanish_until_the_user_approves_it() {
    let f = Fixture::new();
    for i in 0..12 {
        write(&f.a, &format!("f{i}.txt"), format!("file {i}").as_bytes());
    }
    assert_eq!(sync(&f, &["--apply"]).0, 0);
    for i in 0..9 {
        std::fs::remove_file(f.a.join(format!("f{i}.txt"))).unwrap();
    }

    let (code, out, _) = sync(&f, &["--apply"]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("保險絲") && out.contains("--approve"), "{out}");
    assert_eq!(live(&f.b).len(), 12, "保險絲跳了，B 一個檔案都不能動");

    let (code, out, _) = sync(&f, &["--apply", "--approve"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(live(&f.b).len(), 3);
    let recycled = files(&f.b, true)
        .keys()
        .filter(|k| k.starts_with(".mc-recycle/"))
        .count();
    assert_eq!(recycled, 9, "被拿掉的 9 個都在回收區");
}

#[test]
fn exclude_rules_keep_paths_out_of_the_sync() {
    let f = Fixture::new();
    write(&f.a, "a.txt", b"a");
    write(&f.a, "scratch.tmp", b"t");
    write(&f.a, "cache/x", b"c");
    write(&f.b, "b.txt", b"b");

    let (code, out, _) = sync(&f, &["--apply", "--exclude", "*.tmp", "--exclude=cache/"]);
    assert_eq!(code, 0, "{out}");
    assert!(f.b.join("a.txt").exists() && f.a.join("b.txt").exists());
    assert!(!f.b.join("scratch.tmp").exists());
    assert!(!f.b.join("cache").exists());
    assert!(f.a.join("scratch.tmp").exists() && f.a.join("cache/x").exists());
}

#[test]
fn names_windows_cannot_create_are_listed_not_copied() {
    let f = Fixture::new();
    write(&f.b, "aux.txt", b"reserved");
    write(&f.b, "ok.txt", b"fine");
    let (code, out, _) = sync(&f, &["--apply"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("aux.txt") && out.contains("Windows"), "{out}");
    assert!(f.a.join("ok.txt").exists());
    assert!(!f.a.join("aux.txt").exists());
    assert!(
        f.b.join("aux.txt").exists(),
        "B 的檔案不能因為 A 建不出來而動它"
    );
}

#[test]
fn long_lists_are_cut_unless_verbose() {
    let f = Fixture::new();
    for i in 0..30 {
        write(&f.a, &format!("n{i:02}.txt"), b"x");
    }
    let (_, out, _) = sync(&f, &[]);
    assert!(
        out.contains("還有 10 個") && !out.contains("n29.txt"),
        "{out}"
    );
    let (_, out, _) = sync(&f, &["-v"]);
    assert!(out.contains("n29.txt") && !out.contains("還有"), "{out}");
}

#[test]
fn usage_errors_exit_2_and_touch_nothing() {
    let f = Fixture::new();
    write(&f.a, "x.txt", b"x");
    let a = f.a.to_string_lossy().into_owned();
    let b = f.b.to_string_lossy().into_owned();
    let st = f.state.to_string_lossy().into_owned();
    let nope = f.tmp.path().join("nope").to_string_lossy().into_owned();
    let inside = f.a.join("sub");
    std::fs::create_dir_all(&inside).unwrap();
    let inside = inside.to_string_lossy().into_owned();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    for (args, needle) in [
        (s(&["sync", &a]), "兩個資料夾"),
        (s(&["sync", &a, &a, "--state-dir", &st]), "同一個資料夾"),
        (
            s(&["sync", &a, &inside, "--state-dir", &st]),
            "同一個資料夾",
        ),
        (s(&["sync", &nope, &b, "--state-dir", &st]), "打不開"),
        (s(&["sync", &a, &nope, "--state-dir", &st]), "打不開"),
        (s(&["sync", &a, &b, "--state-dir", &inside]), "不能放在"),
        (s(&["sync", &a, &b, "--rounds", "0"]), "--rounds"),
        (s(&["nonsense"]), "nonsense"),
    ] {
        let (code, out, err) = mcm(args.clone());
        assert_eq!(code, 2, "{args:?}\n{out}{err}");
        assert!(err.contains(needle), "{args:?}\n{err}");
    }
    assert!(!f.b.join("x.txt").exists());
    assert!(
        !nope.is_empty() && !std::path::Path::new(&nope).exists(),
        "不會自動建資料夾"
    );
}

#[test]
fn a_state_folder_belongs_to_one_pair_only() {
    let f = Fixture::new();
    write(&f.a, "x.txt", b"x");
    assert_eq!(sync(&f, &["--apply"]).0, 0);

    let other = f.tmp.path().join("C");
    std::fs::create_dir_all(&other).unwrap();
    let args = vec![
        "sync".to_string(),
        f.a.to_string_lossy().into_owned(),
        other.to_string_lossy().into_owned(),
        "--state-dir".to_string(),
        f.state.to_string_lossy().into_owned(),
        "--apply".to_string(),
    ];
    let (code, out, err) = mcm(args);
    assert_eq!(code, 3, "{out}{err}");
    assert!(err.contains("錯誤"), "{err}");
    assert!(
        live(&other).is_empty(),
        "拿 A、B 的紀錄去同步 C，會把 C 沒有的檔案都當成被刪"
    );
}

#[test]
fn help_and_version_work_without_folders() {
    let (code, out, _) = mcm(vec![]);
    assert_eq!(code, 0);
    assert!(out.contains("mcm-cli sync"));
    let (code, out, _) = mcm(vec!["version".into()]);
    assert_eq!(code, 0);
    assert!(out.starts_with("mcm-cli "));
}

#[test]
fn the_default_state_location_is_per_pair_and_outside_both_folders() {
    // 不指定 --state-dir：放在使用者資料夾底下（測試裡指到暫存目錄，避免寫進真的家目錄）。
    let f = Fixture::new();
    write(&f.a, "x.txt", b"x");
    let home = f.tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let key = if cfg!(windows) {
        "LOCALAPPDATA"
    } else {
        "XDG_STATE_HOME"
    };
    // 單一執行緒的整合測試檔案：這個測試是檔案裡唯一動環境變數的。
    std::env::set_var(key, &home);
    let args = vec![
        "sync".to_string(),
        f.a.to_string_lossy().into_owned(),
        f.b.to_string_lossy().into_owned(),
        "--apply".to_string(),
    ];
    let (code, out, err) = mcm(args);
    std::env::remove_var(key);
    assert_eq!(code, 0, "{out}{err}");
    let pairs = home.join("mcm").join("pairs");
    let ids: Vec<_> = std::fs::read_dir(&pairs).unwrap().collect();
    assert_eq!(ids.len(), 1);
    assert!(f.b.join("x.txt").exists());
}
