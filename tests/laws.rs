//! 定律與極端值：不看個別情境，看「對所有輸入都該成立的性質」。
//!
//! 和 `hub_protocol`（指定情境）、`sync_random`（隨機世界）不同的角度：這裡一次只測一個函式，
//! 對它丟隨機與極端的輸入（`i64`／`u64` 的邊界、`f64` 的任意位元樣式），檢查
//! ① 不 panic、② 對稱／單調／冪等這類代數性質、③ 另寫一份獨立的「規格版」答案來對照。

mod common;

use common::rng::Rng;
use sync_core::model::{Fingerprint, HashKind, Match, MTIME_TOLERANCE_SECS};
use sync_core::net::bwlimit::*;
use sync_core::sync::retention::{elapsed, Retention, RetentionUnit};

// ---------------------------------------------------------------------
// 指紋比較
// ---------------------------------------------------------------------

const KINDS: [HashKind; 5] = [
    HashKind::Sampled,
    HashKind::Md5,
    HashKind::Sha1,
    HashKind::QuickXor,
    HashKind::DropboxContent,
];

/// 大小、時間、摘要都從很小的集合裡挑，讓「剛好撞在一起」常常發生，
/// 才逼得出「沒有共同雜湊、只能看時間」與「某一種雜湊對不上」這些分支。
fn rand_fp(r: &mut Rng) -> Fingerprint {
    let size = *r.pick(&[0u64, 1, 2, 2, 2, 7, u64::MAX]);
    let mtime = *r.pick(&[
        i64::MIN,
        -1,
        0,
        1,
        2,
        3,
        100,
        101,
        102,
        103,
        1_700_000_000,
        i64::MAX,
    ]);
    let mut fp = Fingerprint::new(size, mtime);
    for k in KINDS {
        if r.chance(1, 2) {
            fp = fp.with_hash(k, r.below(3));
        }
    }
    fp
}

/// 規格版：直接照 `model.rs` 開頭四條規則寫的另一份答案，和實作對照。
fn spec_compare(a: &Fingerprint, b: &Fingerprint) -> Match {
    if a.size != b.size {
        return Match::Different;
    }
    let mut common = 0;
    for k in KINDS {
        if let (Some(x), Some(y)) = (a.hash_of(k), b.hash_of(k)) {
            if x != y {
                return Match::Different;
            }
            common += 1;
        }
    }
    if common > 0 {
        Match::Same
    } else {
        let diff = (a.mtime as i128 - b.mtime as i128).unsigned_abs();
        Match::Uncertain {
            looks_same: diff <= MTIME_TOLERANCE_SECS as u128,
        }
    }
}

#[test]
fn compare_matches_an_independently_written_spec_and_is_symmetric() {
    let mut r = Rng::new(1);
    let mut seen = [0u32; 4]; // Same, Different, Uncertain(true), Uncertain(false)
    for _ in 0..300_000 {
        let (a, b) = (rand_fp(&mut r), rand_fp(&mut r));
        let got = a.compare(&b);
        assert_eq!(got, spec_compare(&a, &b), "a={a:?} b={b:?}");
        assert_eq!(got, b.compare(&a), "不對稱 a={a:?} b={b:?}");
        match got {
            Match::Same => seen[0] += 1,
            Match::Different => seen[1] += 1,
            Match::Uncertain { looks_same: true } => seen[2] += 1,
            Match::Uncertain { looks_same: false } => seen[3] += 1,
        }
    }
    assert!(
        seen.iter().all(|&n| n > 1000),
        "四種結果沒有都出現夠多次 {seen:?}"
    );
}

#[test]
fn compare_is_reflexive() {
    let mut r = Rng::new(2);
    for _ in 0..50_000 {
        let a = rand_fp(&mut r);
        let want = if a.hashes.is_empty() {
            Match::Uncertain { looks_same: true }
        } else {
            Match::Same
        };
        assert_eq!(a.compare(&a), want, "{a:?}");
    }
}

#[test]
fn a_hash_of_a_kind_the_other_side_lacks_never_changes_the_verdict() {
    // 雜湊分域：只在同一種之間比。多給一邊一種對方沒有的雜湊，結論不該變。
    let mut r = Rng::new(3);
    for _ in 0..100_000 {
        let (a, b) = (rand_fp(&mut r), rand_fp(&mut r));
        let before = a.compare(&b);
        for k in KINDS {
            if b.hash_of(k).is_none() {
                let a2 = a.clone().with_hash(k, r.next_u64());
                assert_eq!(
                    a2.compare(&b),
                    before,
                    "加了 {k:?} 結論就變了 a={a:?} b={b:?}"
                );
            }
        }
    }
}

#[test]
fn with_hash_replaces_the_same_kind_and_keeps_the_others() {
    let a = Fingerprint::new(1, 0)
        .with_hash(HashKind::Md5, 1)
        .with_hash(HashKind::Sha1, 2)
        .with_hash(HashKind::Md5, 3);
    assert_eq!(a.hashes.len(), 2);
    assert_eq!(a.hash_of(HashKind::Md5), Some(3));
    assert_eq!(a.hash_of(HashKind::Sha1), Some(2));
}

// ---------------------------------------------------------------------
// 保留期
// ---------------------------------------------------------------------

const UNITS: [RetentionUnit; 2] = [RetentionUnit::Hours, RetentionUnit::Days];

#[test]
fn retention_seconds_never_overflow_and_match_the_unit() {
    for amount in [0u32, 1, 7, 24, 100_000, u32::MAX - 1, u32::MAX] {
        for unit in UNITS {
            let secs = Retention { amount, unit }.secs();
            let per = match unit {
                RetentionUnit::Hours => 3_600i128,
                RetentionUnit::Days => 86_400i128,
            };
            assert_eq!(secs as i128, amount as i128 * per);
            assert!(secs >= 0);
        }
    }
}

#[test]
fn elapsed_is_monotone_in_time_and_antitone_in_retention() {
    let mut r = Rng::new(4);
    for _ in 0..50_000 {
        let verified = r.range(-1_000_000, 4_000_000_000);
        let t1 = verified + r.range(-100_000, 3_000_000);
        let t2 = t1 + r.range(0, 3_000_000);
        let ret = Retention {
            amount: r.below(40) as u32,
            unit: *r.pick(&UNITS),
        };
        let shorter = Retention {
            amount: ret.amount / 2,
            unit: ret.unit,
        };
        // 時間往後，到期了就不會又變成沒到期。
        if elapsed(Some(verified), t1, ret) {
            assert!(elapsed(Some(verified), t2, ret));
        }
        // 保留期縮短，到期的不會變成沒到期。
        if elapsed(Some(verified), t1, ret) {
            assert!(elapsed(Some(verified), t1, shorter));
        }
        // 沒驗證過，永遠不到期。
        assert!(!elapsed(None, t2, ret));
        // 時鐘倒退不算到期（寧可晚移出，不可早移出）。
        if t1 < verified {
            assert!(!elapsed(Some(verified), t1, Retention::IMMEDIATE));
        }
    }
}

/// 保留期的獨立答案（用 i128 算，不會溢位）：
/// 沒驗證過 → 不算滿；差值超出 i64（時鐘或日誌壞到離譜）→ 不算滿，寧可晚移出；
/// 其餘照字面：差值 ≥ 保留秒數。
fn spec_elapsed(verified_at: Option<i64>, now: i64, r: Retention) -> bool {
    let Some(t) = verified_at else { return false };
    let d = now as i128 - t as i128;
    if d < i64::MIN as i128 || d > i64::MAX as i128 {
        return false;
    }
    let secs = r.amount as i128
        * match r.unit {
            RetentionUnit::Hours => 3_600,
            RetentionUnit::Days => 86_400,
        };
    d >= secs
}

#[test]
fn elapsed_matches_an_overflow_free_oracle_at_the_extremes() {
    let extremes = [
        i64::MIN,
        i64::MIN + 1,
        -86_400,
        -1,
        0,
        1,
        86_400,
        i64::MAX - 86_400,
        i64::MAX - 1,
        i64::MAX,
    ];
    for &v in &extremes {
        for &n in &extremes {
            for amount in [0u32, 1, 7, u32::MAX] {
                for unit in UNITS {
                    let r = Retention { amount, unit };
                    assert_eq!(
                        elapsed(Some(v), n, r),
                        spec_elapsed(Some(v), n, r),
                        "verified_at={v} now={n} {amount} {unit:?}"
                    );
                    assert!(!elapsed(None, n, r), "沒驗證過永遠不算滿");
                }
            }
        }
    }
    // 幾個一眼就能對的：
    assert!(elapsed(Some(0), i64::MAX, Retention::DEFAULT));
    assert!(elapsed(Some(1), i64::MAX, Retention::IMMEDIATE));
    assert!(
        !elapsed(Some(-1), i64::MAX, Retention::IMMEDIATE),
        "差值剛好比 i64 大一：不算滿"
    );
    assert!(!elapsed(Some(i64::MIN), i64::MAX, Retention::IMMEDIATE));
    assert!(!elapsed(Some(i64::MAX), i64::MIN, Retention::IMMEDIATE));
    assert!(
        !elapsed(Some(10), 9, Retention::IMMEDIATE),
        "時鐘倒退不算滿"
    );
}

// ---------------------------------------------------------------------
// 限速：單位換算、正規化、取最嚴
// ---------------------------------------------------------------------

#[test]
fn minute_of_day_and_weekday_constructors_are_total_and_exact() {
    for n in 0..=u8::MAX {
        assert_eq!(Weekday::new(n).map(Weekday::index), (n < 7).then_some(n));
    }
    for m in 0..=u16::MAX {
        assert_eq!(
            MinuteOfDay::new(m).map(|x| x.minutes()),
            (m < 1440).then_some(m)
        );
    }
    // 小時／分鐘是使用者在介面上填的數字：任何 u16 都不該 panic，只能是 Some 或 None。
    for h in 0..=u16::MAX {
        for m in [0u16, 1, 59, 60, 61, 1439, 1440, u16::MAX] {
            let got = MinuteOfDay::hm(h, m).map(|x| x.minutes());
            let want = (h < 24 && m < 60).then(|| h * 60 + m);
            assert_eq!(got, want, "hm({h}, {m})");
        }
    }
}

fn special_floats() -> Vec<f64> {
    vec![
        f64::NAN,
        -f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        f64::MIN_POSITIVE,
        f64::MIN_POSITIVE / 2.0,
        5e-324,
        f64::MAX,
        -f64::MAX,
        1e-9,
        0.5,
        1.0,
        1_048_575.0,
        1_048_576.0,
        1_048_577.0,
        8_796_093.022_208,
        1e12,
        1e30,
    ]
}

#[test]
fn unit_conversion_never_panics_and_keeps_its_promises_for_any_f64() {
    let mut r = Rng::new(5);
    let mut vals = special_floats();
    for _ in 0..200_000 {
        vals.push(f64::from_bits(r.next_u64())); // 任意位元樣式：含 NaN 的各種 payload、次正規數
    }
    for _ in 0..100_000 {
        vals.push(r.range(0, 50_000_000) as f64 / 1000.0); // 常見的人類輸入
    }
    for &v in &vals {
        for (conv, unit) in [
            (mb_to_bytes as fn(f64) -> _, BYTES_PER_MB),
            (mbit_to_bytes as fn(f64) -> _, BYTES_PER_MBIT),
        ] {
            let got = conv(v);
            if v.is_nan() {
                assert_eq!(got, Err(RateError::NotANumber), "{v:?}");
            } else if v < 0.0 {
                assert_eq!(got, Err(RateError::Negative), "{v:?}");
            } else if v == 0.0 {
                assert_eq!(got, Ok(None), "{v:?}");
            } else {
                match got {
                    Ok(Some(x)) => {
                        assert!(
                            (MIN_BYTES_PER_SEC..=MAX_BYTES_PER_SEC).contains(&x),
                            "{v:?} → {x}"
                        );
                        // 沒被抬到下限的，必須是四捨五入的正確值。
                        if x > MIN_BYTES_PER_SEC {
                            let exact = v * unit as f64;
                            assert!(
                                (x as f64 - exact).abs() <= 0.5 + exact * 1e-12,
                                "{v:?} → {x}"
                            );
                        }
                    }
                    Ok(None) => assert!(
                        v * unit as f64 > MAX_BYTES_PER_SEC as f64,
                        "{v:?} 不該是不限"
                    ),
                    Err(e) => panic!("{v:?} 不該是錯誤 {e:?}"),
                }
            }
        }
    }
}

#[test]
fn unit_conversion_is_monotone_up_to_the_unlimited_ceiling() {
    let mut r = Rng::new(6);
    let mut vals: Vec<f64> = (0..20_000)
        .map(|_| f64::from_bits(r.next_u64() & 0x7FFF_FFFF_FFFF_FFFF)) // 非負
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    vals.extend((1..=3000).map(|i| i as f64 * 400.0)); // 掃過 2^40 附近
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut prev: Option<u64> = Some(0);
    let mut hit_ceiling = false;
    for v in vals {
        match mb_to_bytes(v).unwrap() {
            Some(x) => {
                assert!(!hit_ceiling, "已經是不限了，更大的值卻又變回有限 {v:?}");
                assert!(x >= prev.unwrap(), "{v:?} 的結果變小了");
                prev = Some(x);
            }
            None => hit_ceiling = true,
        }
    }
    assert!(hit_ceiling, "沒有掃到上限");
}

fn rand_rate(r: &mut Rng) -> Rate {
    let pick = |r: &mut Rng| -> Option<u64> {
        match r.below(8) {
            0 => None,
            1 => Some(0),
            2 => Some(1),
            3 => Some(MIN_BYTES_PER_SEC),
            4 => Some(MAX_BYTES_PER_SEC),
            5 => Some(MAX_BYTES_PER_SEC + 1),
            6 => Some(u64::MAX),
            _ => Some(r.below(50_000_000)),
        }
    };
    Rate::from_bytes(pick(r), pick(r))
}

#[test]
fn rate_is_always_normalized_and_normalization_is_idempotent() {
    let mut r = Rng::new(7);
    for _ in 0..100_000 {
        let rate = rand_rate(&mut r);
        for v in [rate.up(), rate.down()].into_iter().flatten() {
            assert!(
                (MIN_BYTES_PER_SEC..=MAX_BYTES_PER_SEC).contains(&v),
                "{rate:?}"
            );
        }
        assert_eq!(Rate::from_bytes(rate.up(), rate.down()), rate);
    }
}

/// 「a 至少和 b 一樣嚴」：b 在某方向有限制時，a 在那個方向也有限制而且不更大。
fn at_least_as_strict(a: &Rate, b: &Rate) -> bool {
    let dir = |x: Option<u64>, y: Option<u64>| match (x, y) {
        (_, None) => true,
        (Some(x), Some(y)) => x <= y,
        (None, Some(_)) => false,
    };
    dir(a.up(), b.up()) && dir(a.down(), b.down())
}

#[test]
fn strictest_is_commutative_associative_idempotent_and_has_unlimited_as_identity() {
    let mut r = Rng::new(8);
    for _ in 0..50_000 {
        let (a, b, c) = (rand_rate(&mut r), rand_rate(&mut r), rand_rate(&mut r));
        assert_eq!(strictest(&[a, b]), strictest(&[b, a]));
        assert_eq!(strictest(&[a, a]), a);
        assert_eq!(
            strictest(&[strictest(&[a, b]), c]),
            strictest(&[a, strictest(&[b, c])])
        );
        assert_eq!(strictest(&[a, b, c]), strictest(&[strictest(&[a, b]), c]));
        assert_eq!(strictest(&[a, Rate::UNLIMITED]), a);
        let s = strictest(&[a, b, c]);
        for x in [a, b, c] {
            assert!(at_least_as_strict(&s, &x), "{s:?} 不比 {x:?} 嚴");
        }
    }
    assert_eq!(strictest(&[]), Rate::UNLIMITED);
}

#[test]
fn effective_never_gets_looser_when_a_layer_is_added_and_temp_unlimited_wins() {
    let mut r = Rng::new(9);
    for _ in 0..30_000 {
        let table = rand_table(&mut r);
        let day = Weekday::new(r.below(7) as u8).unwrap();
        let at = MinuteOfDay::new(r.below(1440) as u16).unwrap();
        let (acct, task) = (rand_rate(&mut r), rand_rate(&mut r));
        let none = effective(&table, day, at, None, None, false);
        let with_acct = effective(&table, day, at, Some(acct), None, false);
        let with_both = effective(&table, day, at, Some(acct), Some(task), false);
        assert!(at_least_as_strict(&with_acct, &none));
        assert!(at_least_as_strict(&with_both, &with_acct));
        assert_eq!(
            effective(&table, day, at, Some(acct), Some(task), true),
            Rate::UNLIMITED
        );
    }
}

fn parse_rclone(s: &str) -> Rate {
    if s == "off" {
        return Rate::UNLIMITED;
    }
    let (up, down) = s.split_once(':').expect("Tx:Rx");
    let side = |x: &str| {
        if x == "off" {
            None
        } else {
            Some(x.strip_suffix('B').expect("後綴 B").parse::<u64>().unwrap())
        }
    };
    Rate::from_bytes(side(up), side(down))
}

#[test]
fn every_adapter_agrees_with_the_rate_it_came_from() {
    let mut r = Rng::new(10);
    for _ in 0..50_000 {
        let rate = rand_rate(&mut r);
        // rclone 字串可以無損地解析回來。
        assert_eq!(parse_rclone(&rate.to_rclone_rate()), rate, "{rate:?}");
        // librqbit：None 對 None；有值就是 min(值, u32::MAX)，而且絕不為 0。
        let (u, d) = rate.to_rqbit();
        for (got, want) in [(u, rate.up()), (d, rate.down())] {
            assert_eq!(
                got.map(|x| u64::from(x.get())),
                want.map(|x| x.min(u64::from(u32::MAX)))
            );
        }
        // BaiduPCS-Go：0＝不限，其餘原值；永不為負。
        let (bu, bd) = rate.to_baidupcs();
        assert_eq!(bu, rate.up().map_or(0, |x| i64::try_from(x).unwrap()));
        assert_eq!(bd, rate.down().map_or(0, |x| i64::try_from(x).unwrap()));
        // yt-dlp：只看下載。
        assert_eq!(
            rate.to_ytdlp_limit_rate(),
            rate.down().map(|x| x.to_string())
        );
    }
}

// ---------------------------------------------------------------------
// 時段表
// ---------------------------------------------------------------------

fn rand_table(r: &mut Rng) -> Timetable {
    loop {
        let n = r.below(6) as usize;
        let mut slots = Vec::new();
        for _ in 0..n {
            let mask = r.below(127) as u8 + 1;
            let days: Vec<Weekday> = (0..7u8)
                .filter(|d| mask & (1 << d) != 0)
                .map(|d| Weekday::new(d).unwrap())
                .collect();
            let random_start = r.below(1440) as u16;
            let start = *r.pick(&[0u16, 1, 59, 60, 480, 720, 1380, 1439, random_start]);
            slots.push(
                Slot::new(
                    DaySet::of(&days),
                    MinuteOfDay::new(start).unwrap(),
                    rand_rate(r),
                )
                .unwrap(),
            );
        }
        if let Ok(t) = Timetable::new(slots) {
            return t;
        }
    }
}

#[test]
fn timetable_answers_come_from_the_table_and_hit_every_slot_start_exactly() {
    let mut r = Rng::new(11);
    for _ in 0..3_000 {
        let n = r.below(5) as usize + 1;
        let mut specs = Vec::new(); // (掩碼, 起點, 速率)
        let mut slots = Vec::new();
        for _ in 0..n {
            let mask = r.below(127) as u8 + 1;
            let start = r.below(1440) as u16;
            let rate = rand_rate(&mut r);
            let days: Vec<Weekday> = (0..7u8)
                .filter(|d| mask & (1 << d) != 0)
                .map(|d| Weekday::new(d).unwrap())
                .collect();
            slots.push(
                Slot::new(DaySet::of(&days), MinuteOfDay::new(start).unwrap(), rate).unwrap(),
            );
            specs.push((mask, start, rate));
        }
        // 規格版的「撞期」判斷：兩段起點相同而且有共同的星期。
        let clash = specs
            .iter()
            .enumerate()
            .any(|(i, a)| specs[i + 1..].iter().any(|b| a.1 == b.1 && a.0 & b.0 != 0));
        let built = Timetable::new(slots);
        assert_eq!(built.is_err(), clash, "{specs:?}");
        let Ok(table) = built else { continue };

        let rates: Vec<Rate> = specs.iter().map(|s| s.2).collect();
        for _ in 0..200 {
            let (d, m) = (r.below(7) as u8, r.below(1440) as u16);
            let got = table.rate_at(Weekday::new(d).unwrap(), MinuteOfDay::new(m).unwrap());
            assert!(rates.contains(&got), "答案不在表裡 {specs:?} d={d} m={m}");
        }
        // 每一段在自己的起點那一分鐘（它涵蓋的每一天）必定生效。
        for &(mask, start, rate) in &specs {
            for d in 0..7u8 {
                if mask & (1 << d) != 0 {
                    let got =
                        table.rate_at(Weekday::new(d).unwrap(), MinuteOfDay::new(start).unwrap());
                    assert_eq!(got, rate, "{specs:?} d={d} start={start}");
                }
            }
        }
        // 只有一段時整週都是那一段（跨週繞回）。
        if specs.len() == 1 {
            for _ in 0..50 {
                let (d, m) = (r.below(7) as u8, r.below(1440) as u16);
                let got = table.rate_at(Weekday::new(d).unwrap(), MinuteOfDay::new(m).unwrap());
                assert_eq!(got, specs[0].2);
            }
        }
    }
}

#[test]
fn a_slot_with_no_days_is_rejected_and_an_empty_table_is_unlimited() {
    let m = MinuteOfDay::new(0).unwrap();
    assert!(matches!(
        Slot::new(DaySet::of(&[]), m, Rate::UNLIMITED),
        Err(TimetableError::EmptyDays)
    ));
    let t = Timetable::empty();
    for d in 0..7u8 {
        assert_eq!(t.rate_at(Weekday::new(d).unwrap(), m), Rate::UNLIMITED);
    }
}
