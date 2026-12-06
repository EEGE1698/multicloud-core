//! 限速與頻寬排程（§5.8）。
//!
//! 核心只做一件事：算出「此刻該用的速率」，再由各傳輸路徑各自套用（原生令牌桶、
//! rclone `core/bwlimit`、BaiduPCS-Go 設定、yt-dlp `--limit-rate`、librqbit）。
//! 這裡是「算速率」的純邏輯：時段表求值、三層取最嚴、單位換算、各程式的格式。
//!
//! 速率一律以位元組／秒存放。`None` ＝ 不限。
//!
//! 一條不可破的規則：**限速不能在換算途中悄悄變成不限。** 已對照 rclone 原始碼驗證——
//! rclone 把 `0` 當成不限（`Tx > 0` 才建桶），所以換算結果絕不輸出 0：
//! 使用者輸入 0 ＝ 不限（介面慣例）；小於 1 KiB/s 的正數一律抬到 1 KiB/s。
//! 另一頭，rclone 的 `SizeSuffix` 是 int64，超過就整個被拒，所以超過 1 TiB/s 一律視為不限。

use std::num::NonZeroU32;

pub const BYTES_PER_MB: u64 = 1_048_576; // 1 MiB，與 rclone 的 M 一致
pub const BYTES_PER_MBIT: u64 = 125_000; // 1 Mbps = 1e6/8 位元組／秒
/// 下限：換算後小於此值就抬到此值（避免變成 0 而被各程式當成不限）。
pub const MIN_BYTES_PER_SEC: u64 = 1024;
/// 上限：超過此值視為不限（任何家用連線都到不了；也避開 rclone int64、librqbit u32 的邊界）。
pub const MAX_BYTES_PER_SEC: u64 = 1 << 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateError {
    NotANumber,
    Negative,
}

/// 單位量 → 位元組／秒。0＝不限；NaN、負數＝錯誤；太小抬高；太大＝不限。
fn to_limit(value: f64, bytes_per_unit: u64) -> Result<Option<u64>, RateError> {
    if value.is_nan() {
        return Err(RateError::NotANumber);
    }
    if value < 0.0 {
        return Err(RateError::Negative);
    }
    if value == 0.0 {
        return Ok(None);
    }
    let bytes = value * bytes_per_unit as f64;
    if bytes > MAX_BYTES_PER_SEC as f64 {
        return Ok(None);
    }
    Ok(Some((bytes.round() as u64).max(MIN_BYTES_PER_SEC)))
}

/// 以 MB/s（MiB/s）換算。
pub fn mb_to_bytes(mb: f64) -> Result<Option<u64>, RateError> {
    to_limit(mb, BYTES_PER_MB)
}

/// 以 Mbps（ISP 標法）換算。
pub fn mbit_to_bytes(mbit: f64) -> Result<Option<u64>, RateError> {
    to_limit(mbit, BYTES_PER_MBIT)
}

/// 位元組／秒 → MB/s，給介面顯示用。
pub fn bytes_to_mb(b: u64) -> f64 {
    b as f64 / BYTES_PER_MB as f64
}

fn normalize(v: Option<u64>) -> Option<u64> {
    match v {
        None | Some(0) => None,
        Some(x) if x > MAX_BYTES_PER_SEC => None,
        Some(x) => Some(x.max(MIN_BYTES_PER_SEC)),
    }
}

/// 一組上行／下行上限。欄位私有：只能經過正規化的建構子，所以永遠不會含 0 或超界的值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rate {
    up: Option<u64>,
    down: Option<u64>,
}

impl Rate {
    pub const UNLIMITED: Rate = Rate {
        up: None,
        down: None,
    };

    /// 位元組／秒。0 與超過上限＝不限；不足下限抬到下限。
    pub fn from_bytes(up: Option<u64>, down: Option<u64>) -> Rate {
        Rate {
            up: normalize(up),
            down: normalize(down),
        }
    }

    pub fn mbps(up: f64, down: f64) -> Result<Rate, RateError> {
        Ok(Rate {
            up: mb_to_bytes(up)?,
            down: mb_to_bytes(down)?,
        })
    }

    pub fn mbit(up: f64, down: f64) -> Result<Rate, RateError> {
        Ok(Rate {
            up: mbit_to_bytes(up)?,
            down: mbit_to_bytes(down)?,
        })
    }

    pub fn up(&self) -> Option<u64> {
        self.up
    }
    pub fn down(&self) -> Option<u64> {
        self.down
    }

    pub fn is_unlimited(&self) -> bool {
        self.up.is_none() && self.down.is_none()
    }

    /// rclone `core/bwlimit` 的 rate 字串，格式 `Tx:Rx`（Tx＝上傳），不限的一邊用 `off`。
    /// 數字一律加 `B`：沒有後綴的數字 rclone 會當成 KiB。
    /// 已用 rclone 原始碼的解析函式逐筆驗證（tools/rclone-check）。
    pub fn to_rclone_rate(&self) -> String {
        if self.is_unlimited() {
            return "off".to_string();
        }
        let f = |v: Option<u64>| match v {
            Some(b) => format!("{}B", b),
            None => "off".to_string(),
        };
        format!("{}:{}", f(self.up), f(self.down))
    }

    /// librqbit：`LimitsConfig { upload_bps, download_bps }`，`Option<NonZeroU32>`（位元組／秒）。
    /// u32 的上限約 4 GiB/s，超過的壓到上限（本來就遠高於 `MAX_BYTES_PER_SEC` 以下的實際用途）。
    pub fn to_rqbit(&self) -> (Option<NonZeroU32>, Option<NonZeroU32>) {
        let f = |v: Option<u64>| v.and_then(|b| NonZeroU32::new(b.min(u32::MAX as u64) as u32));
        (f(self.up), f(self.down))
    }

    /// BaiduPCS-Go 設定檔：`(max_upload_rate, max_download_rate)`，int64 位元組／秒，0＝不限。
    pub fn to_baidupcs(&self) -> (i64, i64) {
        let f = |v: Option<u64>| v.map(|b| b as i64).unwrap_or(0);
        (f(self.up), f(self.down))
    }

    /// yt-dlp `--limit-rate`：只管下載，無號整數位元組／秒；不限回 `None`（不帶這個參數）。
    pub fn to_ytdlp_limit_rate(&self) -> Option<String> {
        self.down.map(|b| b.to_string())
    }
}

/// 星期。0＝週一 … 6＝週日。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weekday(u8);

impl Weekday {
    pub const MON: Weekday = Weekday(0);
    pub const TUE: Weekday = Weekday(1);
    pub const WED: Weekday = Weekday(2);
    pub const THU: Weekday = Weekday(3);
    pub const FRI: Weekday = Weekday(4);
    pub const SAT: Weekday = Weekday(5);
    pub const SUN: Weekday = Weekday(6);

    pub fn new(n: u8) -> Option<Weekday> {
        (n < 7).then_some(Weekday(n))
    }
    pub fn index(self) -> u8 {
        self.0
    }
}

/// 一天中的第幾分鐘，0..1440。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MinuteOfDay(u16);

impl MinuteOfDay {
    pub fn new(minutes: u16) -> Option<MinuteOfDay> {
        (minutes < 1440).then_some(MinuteOfDay(minutes))
    }
    pub fn hm(hour: u16, minute: u16) -> Option<MinuteOfDay> {
        // 用 `then`（惰性）而不是 `then_some`（先算再判斷）：小時填很大時，
        // `hour * 60 + minute` 會在 u16 溢位，本來該回 None 的輸入反而 panic。
        (hour < 24 && minute < 60).then(|| MinuteOfDay(hour * 60 + minute))
    }
    pub fn minutes(self) -> u16 {
        self.0
    }
}

/// 星期集合。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DaySet(u8);

impl DaySet {
    pub fn all() -> DaySet {
        DaySet(0b0111_1111)
    }
    pub fn weekdays() -> DaySet {
        DaySet(0b0001_1111) // 一~五
    }
    pub fn weekend() -> DaySet {
        DaySet(0b0110_0000) // 六、日
    }
    pub fn of(days: &[Weekday]) -> DaySet {
        DaySet(days.iter().fold(0u8, |m, d| m | (1 << d.0)))
    }
    pub fn has(&self, day: Weekday) -> bool {
        self.0 & (1 << day.0) != 0
    }
    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimetableError {
    /// 沒有勾任何星期的時段永遠不會生效，多半是設定錯誤。
    EmptyDays,
    /// 同一天同一分鐘有兩段，不知道聽誰的。
    DuplicateStart { day: Weekday, start: MinuteOfDay },
}

/// 一個時段：在 `days` 的每一天，從 `start` 起生效，直到下一段起點。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    days: DaySet,
    start: MinuteOfDay,
    rate: Rate,
}

impl Slot {
    pub fn new(days: DaySet, start: MinuteOfDay, rate: Rate) -> Result<Slot, TimetableError> {
        if days.is_empty() {
            return Err(TimetableError::EmptyDays);
        }
        Ok(Slot { days, start, rate })
    }
}

const WEEK_MINUTES: i32 = 7 * 1440;

/// 時段表。空表＝全天不限。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timetable {
    slots: Vec<Slot>,
}

impl Timetable {
    pub fn empty() -> Timetable {
        Timetable { slots: Vec::new() }
    }

    pub fn new(slots: Vec<Slot>) -> Result<Timetable, TimetableError> {
        for (i, a) in slots.iter().enumerate() {
            for b in &slots[i + 1..] {
                if a.start == b.start {
                    for d in 0..7u8 {
                        let day = Weekday(d);
                        if a.days.has(day) && b.days.has(day) {
                            return Err(TimetableError::DuplicateStart {
                                day,
                                start: a.start,
                            });
                        }
                    }
                }
            }
        }
        Ok(Timetable { slots })
    }

    /// 此刻生效的速率：往回（含這一刻、跨日、跨週）找最近一次「時段起點」，用那一段的速率。
    /// 只有一段時，這一段整週都生效（週一 08:00 的限速在週一 07:00 時仍是上週一留下來的）。
    /// 語意與 rclone 的 `BwTimetable.LimitAt` 一致（tools/rclone-check 逐分鐘比對過）。
    pub fn rate_at(&self, day: Weekday, at: MinuteOfDay) -> Rate {
        let now = day.0 as i32 * 1440 + at.0 as i32; // 本週內的第幾分鐘
        let mut best: Option<(i32, Rate)> = None; // (多久以前, 速率)
        for s in &self.slots {
            for d in 0..7u8 {
                if !s.days.has(Weekday(d)) {
                    continue;
                }
                let start = d as i32 * 1440 + s.start.0 as i32;
                let ago = (now - start).rem_euclid(WEEK_MINUTES); // 0＝剛好此刻起算
                if best.is_none_or(|(a, _)| ago < a) {
                    best = Some((ago, s.rate));
                }
            }
        }
        best.map(|(_, r)| r).unwrap_or(Rate::UNLIMITED)
    }
}

/// 三層（全域／帳號／任務）取最嚴：每個方向取所有「有限值」的最小者；全都不限才不限。
pub fn strictest(layers: &[Rate]) -> Rate {
    let min_of = |f: fn(&Rate) -> Option<u64>| layers.iter().filter_map(f).min();
    Rate {
        up: min_of(|r| r.up),
        down: min_of(|r| r.down),
    }
}

/// 目前要套用的速率：時段表算出基準，再和帳號、任務層取最嚴；
/// `temp_unlimited`（系統匣「暫時不限速」）為真時直接不限。
pub fn effective(
    table: &Timetable,
    day: Weekday,
    at: MinuteOfDay,
    account_layer: Option<Rate>,
    task_layer: Option<Rate>,
    temp_unlimited: bool,
) -> Rate {
    if temp_unlimited {
        return Rate::UNLIMITED;
    }
    let mut layers = vec![table.rate_at(day, at)];
    layers.extend(account_layer);
    layers.extend(task_layer);
    strictest(&layers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mb(up: f64, down: f64) -> Rate {
        Rate::mbps(up, down).unwrap()
    }
    fn t(h: u16, m: u16) -> MinuteOfDay {
        MinuteOfDay::hm(h, m).unwrap()
    }
    fn slot(days: DaySet, h: u16, m: u16, rate: Rate) -> Slot {
        Slot::new(days, t(h, m), rate).unwrap()
    }

    // ---- 單位與正規化 ----

    #[test]
    fn unit_conversions() {
        assert_eq!(mb_to_bytes(1.0), Ok(Some(1_048_576)));
        assert_eq!(mb_to_bytes(2.5), Ok(Some(2_621_440)));
        assert_eq!(mbit_to_bytes(100.0), Ok(Some(12_500_000)));
        assert!((bytes_to_mb(1_048_576) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn zero_means_unlimited_by_convention() {
        assert_eq!(mb_to_bytes(0.0), Ok(None));
        assert_eq!(mb_to_bytes(-0.0), Ok(None));
        assert_eq!(mbit_to_bytes(0.0), Ok(None));
    }

    #[test]
    fn invalid_input_is_an_error_not_silently_unlimited() {
        assert_eq!(mb_to_bytes(f64::NAN), Err(RateError::NotANumber));
        assert_eq!(mb_to_bytes(-1.0), Err(RateError::Negative));
        assert_eq!(Rate::mbps(1.0, f64::NAN), Err(RateError::NotANumber));
    }

    #[test]
    fn tiny_positive_limit_never_becomes_zero_or_unlimited() {
        // 1e-9 MB/s 四捨五入會變 0；rclone 把 0 當不限 → 必須抬到下限。
        assert_eq!(mb_to_bytes(1e-9), Ok(Some(MIN_BYTES_PER_SEC)));
        assert_eq!(
            Rate::from_bytes(Some(1), Some(1023)).up(),
            Some(MIN_BYTES_PER_SEC)
        );
        assert_eq!(
            Rate::from_bytes(Some(1), Some(1023)).down(),
            Some(MIN_BYTES_PER_SEC)
        );
        assert_eq!(
            Rate::from_bytes(Some(MIN_BYTES_PER_SEC), None).up(),
            Some(MIN_BYTES_PER_SEC)
        );
    }

    #[test]
    fn huge_values_are_unlimited_instead_of_overflowing_downstream() {
        assert_eq!(mb_to_bytes(f64::INFINITY), Ok(None));
        assert_eq!(mb_to_bytes(1e30), Ok(None));
        assert_eq!(
            Rate::from_bytes(Some(u64::MAX), Some(MAX_BYTES_PER_SEC + 1)),
            Rate::UNLIMITED
        );
        assert_eq!(
            Rate::from_bytes(Some(MAX_BYTES_PER_SEC), None).up(),
            Some(MAX_BYTES_PER_SEC)
        );
    }

    #[test]
    fn the_ceiling_itself_is_kept_on_the_unit_conversion_path_too() {
        // 2^40 位元組／秒剛好等於上限：保留；再多一個單位才算不限。
        let mb_at_cap = (MAX_BYTES_PER_SEC / BYTES_PER_MB) as f64;
        assert_eq!(mb_to_bytes(mb_at_cap), Ok(Some(MAX_BYTES_PER_SEC)));
        assert_eq!(mb_to_bytes(mb_at_cap + 1.0), Ok(None));
        assert_eq!(
            mb_to_bytes(mb_at_cap - 1.0),
            Ok(Some(MAX_BYTES_PER_SEC - BYTES_PER_MB))
        );
    }

    #[test]
    fn from_bytes_zero_is_unlimited() {
        assert_eq!(Rate::from_bytes(Some(0), Some(0)), Rate::UNLIMITED);
    }

    // ---- 各程式的格式 ----

    #[test]
    fn rclone_rate_string_is_tx_colon_rx_with_b_suffix() {
        assert_eq!(Rate::UNLIMITED.to_rclone_rate(), "off");
        assert_eq!(
            Rate::from_bytes(Some(1_048_576), Some(524_288)).to_rclone_rate(),
            "1048576B:524288B"
        );
        assert_eq!(
            Rate::from_bytes(Some(1_048_576), None).to_rclone_rate(),
            "1048576B:off"
        );
        assert_eq!(
            Rate::from_bytes(None, Some(5_242_880)).to_rclone_rate(),
            "off:5242880B"
        );
    }

    #[test]
    fn rqbit_limits_are_nonzero_u32_and_clamped() {
        assert_eq!(Rate::UNLIMITED.to_rqbit(), (None, None));
        let (u, d) = Rate::from_bytes(Some(2048), Some(MAX_BYTES_PER_SEC)).to_rqbit();
        assert_eq!(u, NonZeroU32::new(2048));
        assert_eq!(d, NonZeroU32::new(u32::MAX)); // 1 TiB/s 壓到 u32 上限
    }

    #[test]
    fn baidupcs_uses_zero_for_unlimited_and_plain_bytes_otherwise() {
        assert_eq!(Rate::UNLIMITED.to_baidupcs(), (0, 0));
        assert_eq!(
            Rate::from_bytes(Some(1_048_576), None).to_baidupcs(),
            (1_048_576, 0)
        );
        assert_eq!(
            Rate::from_bytes(None, Some(MAX_BYTES_PER_SEC)).to_baidupcs(),
            (0, MAX_BYTES_PER_SEC as i64)
        );
    }

    #[test]
    fn ytdlp_only_limits_download() {
        assert_eq!(Rate::UNLIMITED.to_ytdlp_limit_rate(), None);
        assert_eq!(
            Rate::from_bytes(Some(5000), None).to_ytdlp_limit_rate(),
            None
        );
        assert_eq!(
            Rate::from_bytes(Some(5000), Some(2_097_152)).to_ytdlp_limit_rate(),
            Some("2097152".into())
        );
    }

    // ---- 三層取最嚴 ----

    #[test]
    fn strictest_takes_min_per_direction_and_unlimited_loses() {
        let a = Rate::from_bytes(Some(1_000_000), None);
        let b = Rate::from_bytes(Some(500_000), Some(2_000_000));
        let s = strictest(&[a, b]);
        assert_eq!(s.up(), Some(500_000));
        assert_eq!(s.down(), Some(2_000_000));
        assert_eq!(
            strictest(&[Rate::UNLIMITED, Rate::UNLIMITED]),
            Rate::UNLIMITED
        );
        assert_eq!(strictest(&[]), Rate::UNLIMITED);
    }

    #[test]
    fn strictest_keeps_up_and_down_separate() {
        let a = Rate::from_bytes(Some(10_000), Some(90_000));
        let b = Rate::from_bytes(Some(90_000), Some(10_000));
        let s = strictest(&[a, b]);
        assert_eq!((s.up(), s.down()), (Some(10_000), Some(10_000)));
        let c = Rate::from_bytes(Some(10_000), None);
        let s = strictest(&[c]);
        assert_eq!((s.up(), s.down()), (Some(10_000), None));
    }

    // ---- 時段表 ----

    fn example() -> Timetable {
        // §5.8 的例子：週一~五 08:00 起下載 5MB/s、上傳 1MB/s；23:00 起不限。
        Timetable::new(vec![
            slot(DaySet::weekdays(), 8, 0, mb(1.0, 5.0)),
            slot(DaySet::weekdays(), 23, 0, Rate::UNLIMITED),
        ])
        .unwrap()
    }

    #[test]
    fn example_daytime_limited_night_unlimited() {
        let tb = example();
        let r = tb.rate_at(Weekday::WED, t(10, 0));
        assert_eq!(
            (r.up(), r.down()),
            (mb_to_bytes(1.0).unwrap(), mb_to_bytes(5.0).unwrap())
        );
        assert_eq!(tb.rate_at(Weekday::WED, t(23, 30)), Rate::UNLIMITED);
    }

    #[test]
    fn slot_start_minute_belongs_to_the_new_slot_and_the_minute_before_to_the_old() {
        let tb = example();
        assert_eq!(
            tb.rate_at(Weekday::WED, t(7, 59)),
            Rate::UNLIMITED,
            "前一晚 23:00 的不限"
        );
        assert_eq!(
            tb.rate_at(Weekday::WED, t(8, 0)),
            mb(1.0, 5.0),
            "起點那一分鐘就生效"
        );
        assert_eq!(tb.rate_at(Weekday::WED, t(22, 59)), mb(1.0, 5.0));
        assert_eq!(tb.rate_at(Weekday::WED, t(23, 0)), Rate::UNLIMITED);
    }

    #[test]
    fn midnight_wraps_to_the_previous_days_last_slot() {
        // 單一段：週五 18:00 限速。之後整個週末到下週五 18:00 前都是這一段。
        let tb =
            Timetable::new(vec![slot(DaySet::of(&[Weekday::FRI]), 18, 0, mb(1.0, 1.0))]).unwrap();
        assert_eq!(tb.rate_at(Weekday::SAT, t(12, 0)), mb(1.0, 1.0));
        assert_eq!(tb.rate_at(Weekday::MON, t(0, 0)), mb(1.0, 1.0));
        assert_eq!(
            tb.rate_at(Weekday::FRI, t(17, 59)),
            mb(1.0, 1.0),
            "跨週：上週五留下來的"
        );
        assert_eq!(tb.rate_at(Weekday::FRI, t(18, 0)), mb(1.0, 1.0));
    }

    #[test]
    fn wraps_across_the_week_boundary_even_for_the_same_weekday() {
        // 只有「週一 08:00 限速、週一 20:00 不限」。週一 07:00 → 往回找到上週一 20:00 → 不限。
        let tb = Timetable::new(vec![
            slot(DaySet::of(&[Weekday::MON]), 8, 0, mb(1.0, 1.0)),
            slot(DaySet::of(&[Weekday::MON]), 20, 0, Rate::UNLIMITED),
        ])
        .unwrap();
        assert_eq!(tb.rate_at(Weekday::MON, t(7, 0)), Rate::UNLIMITED);
        assert_eq!(tb.rate_at(Weekday::MON, t(9, 0)), mb(1.0, 1.0));
        assert_eq!(tb.rate_at(Weekday::TUE, t(9, 0)), Rate::UNLIMITED);
        // 只有一段「週一 08:00 限速」：整週都是限速，包含週一 07:00（上週一留下的）。
        let one =
            Timetable::new(vec![slot(DaySet::of(&[Weekday::MON]), 8, 0, mb(2.0, 2.0))]).unwrap();
        assert_eq!(one.rate_at(Weekday::MON, t(7, 0)), mb(2.0, 2.0));
        assert_eq!(one.rate_at(Weekday::SUN, t(23, 59)), mb(2.0, 2.0));
    }

    #[test]
    fn latest_start_wins_regardless_of_insertion_order() {
        let a = slot(DaySet::all(), 6, 0, mb(1.0, 1.0));
        let b = slot(DaySet::all(), 12, 0, mb(2.0, 2.0));
        for slots in [vec![a, b], vec![b, a]] {
            let tb = Timetable::new(slots).unwrap();
            assert_eq!(tb.rate_at(Weekday::TUE, t(13, 0)), mb(2.0, 2.0));
            assert_eq!(tb.rate_at(Weekday::TUE, t(7, 0)), mb(1.0, 1.0));
        }
    }

    #[test]
    fn empty_table_is_unlimited() {
        assert_eq!(
            Timetable::empty().rate_at(Weekday::MON, t(0, 0)),
            Rate::UNLIMITED
        );
    }

    #[test]
    fn invalid_timetables_are_rejected() {
        assert_eq!(
            Slot::new(DaySet::of(&[]), t(1, 0), Rate::UNLIMITED),
            Err(TimetableError::EmptyDays)
        );
        let a = slot(DaySet::weekdays(), 8, 0, mb(1.0, 1.0));
        let b = slot(DaySet::of(&[Weekday::WED]), 8, 0, mb(2.0, 2.0));
        assert_eq!(
            Timetable::new(vec![a, b]),
            Err(TimetableError::DuplicateStart {
                day: Weekday::WED,
                start: t(8, 0)
            })
        );
        // 同分鐘但星期不重疊就沒事。
        let c = slot(DaySet::weekend(), 8, 0, mb(2.0, 2.0));
        assert!(Timetable::new(vec![a, c]).is_ok());
    }

    #[test]
    fn time_and_day_constructors_reject_out_of_range() {
        assert!(Weekday::new(6).is_some());
        assert!(Weekday::new(7).is_none());
        assert!(MinuteOfDay::new(1439).is_some());
        assert!(MinuteOfDay::new(1440).is_none());
        assert!(MinuteOfDay::hm(24, 0).is_none());
        assert!(MinuteOfDay::hm(23, 60).is_none());
        assert_eq!(MinuteOfDay::hm(23, 59).unwrap().minutes(), 1439);
    }

    #[test]
    fn dayset_membership() {
        assert!(DaySet::weekdays().has(Weekday::FRI) && !DaySet::weekdays().has(Weekday::SAT));
        assert!(DaySet::weekend().has(Weekday::SAT) && DaySet::weekend().has(Weekday::SUN));
        assert!(!DaySet::weekend().has(Weekday::MON));
        assert!(DaySet::all().has(Weekday::SUN) && DaySet::all().has(Weekday::MON));
        assert!(!DaySet::of(&[Weekday::MON, Weekday::SUN]).has(Weekday::TUE));
    }

    // ---- 合併 ----

    #[test]
    fn temp_unlimited_overrides_everything() {
        let r = effective(
            &example(),
            Weekday::WED,
            t(10, 0),
            Some(mb(0.5, 0.5)),
            Some(mb(0.1, 0.1)),
            true,
        );
        assert_eq!(r, Rate::UNLIMITED);
    }

    #[test]
    fn effective_combines_all_three_layers_strictest() {
        // 週三 10:00 時段＝上 1MB 下 5MB；帳號層壓下載到 2MB；任務層壓上傳到 0.5MB。
        let acct = Rate::from_bytes(None, mb_to_bytes(2.0).unwrap());
        let task = Rate::from_bytes(mb_to_bytes(0.5).unwrap(), None);
        let r = effective(
            &example(),
            Weekday::WED,
            t(10, 0),
            Some(acct),
            Some(task),
            false,
        );
        assert_eq!(r.down(), mb_to_bytes(2.0).unwrap());
        assert_eq!(r.up(), mb_to_bytes(0.5).unwrap());
        // 沒有帳號層、任務層：就是時段表的值。
        let r = effective(&example(), Weekday::WED, t(10, 0), None, None, false);
        assert_eq!(r, mb(1.0, 5.0));
    }

    #[test]
    fn effective_with_only_task_layer() {
        let task = Rate::from_bytes(Some(4096), None);
        let r = effective(
            &Timetable::empty(),
            Weekday::MON,
            t(0, 0),
            None,
            Some(task),
            false,
        );
        assert_eq!(r.up(), Some(4096));
    }
}
