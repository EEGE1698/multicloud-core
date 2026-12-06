//! 保留期（§2.8 樞紐、§4.5 保留期管理）。
//!
//! 你的規則：預設 7 天，可手動改，單位可選天或小時；設 0 ＝ 驗證完就移出（純擺渡）。
//! 保留期從「兩朵雲都驗證過」那一刻起算；內容再有變動，驗證作廢、計時重來（由樞紐處理）。

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetentionUnit {
    Hours,
    Days,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    pub amount: u32,
    pub unit: RetentionUnit,
}

impl Retention {
    /// 預設：7 天。
    pub const DEFAULT: Retention = Retention {
        amount: 7,
        unit: RetentionUnit::Days,
    };

    /// 驗證完就移出。
    pub const IMMEDIATE: Retention = Retention {
        amount: 0,
        unit: RetentionUnit::Hours,
    };

    pub fn secs(&self) -> i64 {
        let per_unit: i64 = match self.unit {
            RetentionUnit::Hours => 3_600,
            RetentionUnit::Days => 86_400,
        };
        // u32 × 86400 放得進 i64，不會溢位。
        self.amount as i64 * per_unit
    }
}

/// 保留期是否已滿。`verified_at` 為 `None`（還沒驗證，或內容又變了）永遠不算滿。
/// 時鐘倒退（`now` 早於 `verified_at`）不算滿——寧可晚移出，不可早移出。
pub fn elapsed(verified_at: Option<i64>, now: i64, retention: Retention) -> bool {
    match verified_at {
        None => false,
        Some(t) => match now.checked_sub(t) {
            Some(d) => d >= retention.secs(),
            None => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_7_days() {
        assert_eq!(Retention::DEFAULT.secs(), 7 * 24 * 3600);
    }

    #[test]
    fn units_hours_and_days() {
        assert_eq!(
            Retention {
                amount: 36,
                unit: RetentionUnit::Hours
            }
            .secs(),
            36 * 3600
        );
        assert_eq!(
            Retention {
                amount: 1,
                unit: RetentionUnit::Days
            }
            .secs(),
            86_400
        );
    }

    #[test]
    fn max_amount_does_not_overflow() {
        let r = Retention {
            amount: u32::MAX,
            unit: RetentionUnit::Days,
        };
        assert_eq!(r.secs(), u32::MAX as i64 * 86_400);
    }

    #[test]
    fn zero_means_due_as_soon_as_verified() {
        assert!(elapsed(Some(100), 100, Retention::IMMEDIATE));
        assert!(elapsed(Some(100), 101, Retention::IMMEDIATE));
    }

    #[test]
    fn never_due_if_not_verified() {
        assert!(!elapsed(None, i64::MAX, Retention::IMMEDIATE));
        assert!(!elapsed(None, 1_000_000_000, Retention::DEFAULT));
    }

    #[test]
    fn boundary_is_inclusive() {
        let r = Retention {
            amount: 2,
            unit: RetentionUnit::Hours,
        };
        assert!(!elapsed(Some(1000), 1000 + 7199, r));
        assert!(elapsed(Some(1000), 1000 + 7200, r));
    }

    #[test]
    fn clock_going_backwards_is_not_due() {
        assert!(!elapsed(Some(1000), 999, Retention::IMMEDIATE));
        assert!(!elapsed(Some(i64::MAX), i64::MIN, Retention::IMMEDIATE)); // 差值溢位
    }
}
