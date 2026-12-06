//! 排程：每一組同步什麼時候自動跑。
//!
//! - 手動：只有你按才跑。
//! - 每隔 N 分鐘（最少 5 分鐘）。
//! - 每天幾點、每週哪幾天幾點（電腦的當地時間）。
//! - 接在另一組之後：那一組跑完（沒有出錯停下）就接著跑這一組。
//! - 即時：本機那一邊的資料夾有變動，停 10 秒沒有新的變動就跑；雲端那一邊沒有變動通知，所以另外每 15 分鐘看一次。
//!
//! 錯過的排程（電腦關機、程式沒開）：「補跑」打開時，程式一開就補跑一次；沒打開就等下一個時間。

use chrono::{Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    #[default]
    Manual,
    Interval {
        minutes: u32,
    },
    Daily {
        at: String,
    },
    /// `days`：0＝星期一 … 6＝星期日。
    Weekly {
        days: Vec<u8>,
        at: String,
    },
    /// 每月第幾天（那個月沒有這一天就用月底）。
    Monthly {
        day: u8,
        at: String,
    },
    /// 指定的日期時間跑一次。
    Once {
        date: String,
        at: String,
    },
    After {
        pair: String,
    },
    Realtime,
}

/// 即時同步：最後一次變動之後等多久才跑（秒）。
pub const REALTIME_SETTLE_SECS: i64 = 10;
/// 即時同步：雲端那一邊另外多久看一次（秒）。
pub const REALTIME_POLL_SECS: i64 = 15 * 60;
/// 錯過排程、補跑時：程式開起來後等多久（秒），讓你有時間先看一眼。
pub const CATCH_UP_DELAY_SECS: i64 = 60;

fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
    NaiveTime::from_hms_opt(h, m, 0)
}

impl Schedule {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Schedule::Interval { minutes } if *minutes < 5 => Err("間隔最少 5 分鐘".into()),
            Schedule::Interval { minutes } if *minutes > 7 * 24 * 60 => Err("間隔最多 7 天".into()),
            Schedule::Daily { at } | Schedule::Weekly { at, .. } if parse_hhmm(at).is_none() => {
                Err(format!("時間看不懂：{at}（要像 23:30 這樣）"))
            }
            Schedule::Weekly { days, .. } if days.is_empty() => Err("每週至少要選一天".into()),
            Schedule::Weekly { days, .. } if days.iter().any(|d| *d > 6) => Err("星期只能是 0（一）到 6（日）".into()),
            Schedule::Monthly { day, .. } if !(1..=31).contains(day) => Err("每月的日子要在 1 到 31 之間".into()),
            Schedule::Monthly { at, .. } if parse_hhmm(at).is_none() => Err(format!("時間看不懂：{at}（要像 23:30 這樣）")),
            Schedule::Once { date, .. } if NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err() => {
                Err(format!("日期看不懂：{date}（要像 2026-12-31 這樣）"))
            }
            Schedule::Once { at, .. } if parse_hhmm(at).is_none() => Err(format!("時間看不懂：{at}（要像 23:30 這樣）")),
            Schedule::After { pair } if pair.is_empty() => Err("要選接在哪一組之後".into()),
            _ => Ok(()),
        }
    }

    /// 會在固定時間自動跑（有「下一次」可以算）。
    pub fn is_timed(&self) -> bool {
        matches!(
            self,
            Schedule::Interval { .. }
                | Schedule::Daily { .. }
                | Schedule::Weekly { .. }
                | Schedule::Monthly { .. }
                | Schedule::Once { .. }
                | Schedule::Realtime
        )
    }

    /// `after` 之後的下一次（當地時間）。手動、接在別組之後：沒有。
    pub fn next_after(&self, after: i64) -> Option<i64> {
        self.next_after_tz(after, &Local)
    }

    pub fn next_after_tz<Tz: TimeZone>(&self, after: i64, tz: &Tz) -> Option<i64> {
        match self {
            Schedule::Manual | Schedule::After { .. } => None,
            Schedule::Interval { minutes } => Some(after + i64::from(*minutes) * 60),
            Schedule::Realtime => Some(after + REALTIME_POLL_SECS),
            Schedule::Daily { at } => next_at(after, parse_hhmm(at)?, None, tz),
            Schedule::Weekly { days, at } => next_at(after, parse_hhmm(at)?, Some(days), tz),
            Schedule::Monthly { day, at } => next_monthly(after, *day, parse_hhmm(at)?, tz),
            Schedule::Once { date, at } => {
                let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
                let t = tz.from_local_datetime(&d.and_time(parse_hhmm(at)?)).earliest()?.timestamp();
                (t > after).then_some(t)
            }
        }
    }

    /// 給人看的一句話。
    pub fn describe(&self) -> String {
        const WD: [&str; 7] = ["一", "二", "三", "四", "五", "六", "日"];
        match self {
            Schedule::Manual => "手動".into(),
            Schedule::Interval { minutes } if minutes % 60 == 0 => format!("每 {} 小時", minutes / 60),
            Schedule::Interval { minutes } => format!("每 {minutes} 分鐘"),
            Schedule::Daily { at } => format!("每天 {at}"),
            Schedule::Weekly { days, at } => {
                let mut d = days.clone();
                d.sort();
                d.dedup();
                format!("每週{} {at}", d.iter().map(|x| WD[*x as usize % 7]).collect::<Vec<_>>().join("、"))
            }
            Schedule::Monthly { day, at } => format!("每月 {day} 日 {at}"),
            Schedule::Once { date, at } => format!("{date} {at} 一次"),
            Schedule::After { .. } => "接在另一組之後".into(),
            Schedule::Realtime => "即時".into(),
        }
    }
}

/// 下一個「當地時間 `at`」，且（有指定的話）落在 `days` 裡的星期，嚴格晚於 `after`。
fn next_at<Tz: TimeZone>(after: i64, at: NaiveTime, days: Option<&Vec<u8>>, tz: &Tz) -> Option<i64> {
    let now = tz.timestamp_opt(after, 0).single()?;
    let mut date = now.date_naive();
    for _ in 0..9 {
        let wd = date.weekday().num_days_from_monday() as u8;
        if days.map(|d| d.contains(&wd)).unwrap_or(true) {
            // 夏令時間跳過的那一小時不存在：那天就跳過。
            if let Some(t) = tz.from_local_datetime(&date.and_time(at)).earliest() {
                if t.timestamp() > after {
                    return Some(t.timestamp());
                }
            }
        }
        date = date.succ_opt()?;
    }
    None
}

/// 下一個「每月第 `day` 天的 `at`」（那個月沒有這一天就用月底），嚴格晚於 `after`。
fn next_monthly<Tz: TimeZone>(after: i64, day: u8, at: NaiveTime, tz: &Tz) -> Option<i64> {
    let now = tz.timestamp_opt(after, 0).single()?;
    let (mut y, mut m) = (now.year(), now.month());
    for _ in 0..14 {
        let last = (28..=31).rev().find(|d| NaiveDate::from_ymd_opt(y, m, *d).is_some())?;
        let d = NaiveDate::from_ymd_opt(y, m, u32::from(day).min(last))?;
        if let Some(t) = tz.from_local_datetime(&d.and_time(at)).earliest() {
            if t.timestamp() > after {
                return Some(t.timestamp());
            }
        }
        if m == 12 {
            y += 1;
            m = 1;
        } else {
            m += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn tw() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).unwrap()
    }

    /// 台灣時間的 年月日 時分 → 秒。
    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        tw().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp()
    }

    #[test]
    fn daily_picks_today_or_tomorrow() {
        let s = Schedule::Daily { at: "23:30".into() };
        assert_eq!(s.next_after_tz(at(2026, 11, 7, 10, 0), &tw()), Some(at(2026, 11, 7, 23, 30)));
        assert_eq!(s.next_after_tz(at(2026, 11, 7, 23, 30), &tw()), Some(at(2026, 11, 8, 23, 30)), "剛好那一刻：算下一天");
        assert_eq!(s.next_after_tz(at(2026, 11, 7, 23, 31), &tw()), Some(at(2026, 11, 8, 23, 30)));
    }

    #[test]
    fn weekly_skips_to_the_chosen_days() {
        // 2026-11-07 是星期六
        let s = Schedule::Weekly { days: vec![0, 2], at: "08:15".into() };
        assert_eq!(s.next_after_tz(at(2026, 11, 7, 9, 0), &tw()), Some(at(2026, 11, 9, 8, 15)), "下一個星期一");
        assert_eq!(s.next_after_tz(at(2026, 11, 9, 8, 15), &tw()), Some(at(2026, 11, 11, 8, 15)), "接著星期三");
        let sun = Schedule::Weekly { days: vec![6], at: "00:00".into() };
        assert_eq!(sun.next_after_tz(at(2026, 11, 7, 23, 59), &tw()), Some(at(2026, 11, 8, 0, 0)));
    }

    #[test]
    fn monthly_uses_the_last_day_when_the_month_is_short() {
        let s = Schedule::Monthly { day: 31, at: "23:00".into() };
        assert_eq!(s.next_after_tz(at(2026, 11, 7, 0, 0), &tw()), Some(at(2026, 11, 30, 23, 0)), "11 月沒有 31 日：用 30 日");
        assert_eq!(s.next_after_tz(at(2026, 11, 30, 23, 0), &tw()), Some(at(2026, 12, 31, 23, 0)));
        assert_eq!(s.next_after_tz(at(2027, 1, 31, 23, 0), &tw()), Some(at(2027, 2, 28, 23, 0)));
        let first = Schedule::Monthly { day: 1, at: "08:00".into() };
        assert_eq!(first.next_after_tz(at(2026, 12, 15, 0, 0), &tw()), Some(at(2027, 1, 1, 8, 0)), "跨年");
        assert!(Schedule::Monthly { day: 0, at: "08:00".into() }.validate().is_err());
    }

    #[test]
    fn once_runs_only_once() {
        let s = Schedule::Once { date: "2026-12-24".into(), at: "18:30".into() };
        assert_eq!(s.next_after_tz(at(2026, 11, 7, 0, 0), &tw()), Some(at(2026, 12, 24, 18, 30)));
        assert_eq!(s.next_after_tz(at(2026, 12, 24, 18, 30), &tw()), None, "跑過就沒有下一次");
        assert!(Schedule::Once { date: "2026/12/24".into(), at: "18:30".into() }.validate().is_err());
        assert_eq!(s.describe(), "2026-12-24 18:30 一次");
    }

    #[test]
    fn interval_and_realtime_count_from_the_last_time() {
        let s = Schedule::Interval { minutes: 90 };
        assert_eq!(s.next_after_tz(1000, &tw()), Some(1000 + 5400));
        assert_eq!(Schedule::Realtime.next_after_tz(0, &tw()), Some(REALTIME_POLL_SECS));
        assert_eq!(Schedule::Manual.next_after_tz(0, &tw()), None);
        assert_eq!(Schedule::After { pair: "x".into() }.next_after_tz(0, &tw()), None);
    }

    #[test]
    fn bad_schedules_are_rejected() {
        assert!(Schedule::Interval { minutes: 4 }.validate().is_err());
        assert!(Schedule::Interval { minutes: 5 }.validate().is_ok());
        assert!(Schedule::Daily { at: "24:00".into() }.validate().is_err());
        assert!(Schedule::Daily { at: "7:5".into() }.validate().is_ok());
        assert!(Schedule::Daily { at: "abc".into() }.validate().is_err());
        assert!(Schedule::Weekly { days: vec![], at: "10:00".into() }.validate().is_err());
        assert!(Schedule::Weekly { days: vec![7], at: "10:00".into() }.validate().is_err());
        assert!(Schedule::After { pair: String::new() }.validate().is_err());
    }

    #[test]
    fn descriptions_read_naturally() {
        assert_eq!(Schedule::Interval { minutes: 120 }.describe(), "每 2 小時");
        assert_eq!(Schedule::Interval { minutes: 30 }.describe(), "每 30 分鐘");
        assert_eq!(Schedule::Weekly { days: vec![4, 0, 0], at: "09:00".into() }.describe(), "每週一、五 09:00");
    }

    #[test]
    fn json_shape_is_stable() {
        let s: Schedule = serde_json::from_str(r#"{"kind":"weekly","days":[1],"at":"10:00"}"#).unwrap();
        assert_eq!(s, Schedule::Weekly { days: vec![1], at: "10:00".into() });
        let m: Schedule = serde_json::from_str(r#"{"kind":"manual"}"#).unwrap();
        assert_eq!(m, Schedule::Manual);
    }
}
