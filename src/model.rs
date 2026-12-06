//! 指紋與基準（§2.8）。
//!
//! 規則（每一條都有測試）：
//! 1. 雜湊只在「同一種類」之間才能比。本機抽樣雜湊與雲端各家雜湊是不同域，不能互比。
//! 2. 大小不同 → 一定不同，不需要雜湊。
//! 3. 沒有共同雜湊、大小又相同 → 只能看修改時間猜。「不確定」獨立成一類，不併進相同或不同。
//! 4. 基準每一側各記一份（[`Baseline`]）：本機與雲端的修改時間、雜湊種類可能不同，不能共用一份。

/// 雜湊種類。只有種類相同的雜湊才能比。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HashKind {
    /// 本機抽樣雜湊（硬碟專案配方）：只有「本機檔案對本機自己的舊紀錄」能比，雲端沒有這種。
    Sampled,
    Md5,
    Sha1,
    /// OneDrive 的 QuickXorHash。
    QuickXor,
    /// Dropbox 的 content_hash。
    DropboxContent,
}

/// 一個雜湊值。`digest` 在模型裡用 64 位元代替；真實的是各家的位元組串。
/// 比較規則只看「種類相同」與「摘要相等」，不受這個替身影響。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hash {
    pub kind: HashKind,
    pub digest: u64,
}

/// 一個檔案在某一側的樣子。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub size: u64,
    /// 修改時間（秒）。各後端精度不同，比較時留容差。
    pub mtime: i64,
    /// 此後端此刻給得出的雜湊（可能是空的：MEGA 走 rclone、部分 PikPak）。
    pub hashes: Vec<Hash>,
}

/// 兩個指紋的比較結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    /// 確定相同：大小相等，且至少有一種共同雜湊、所有共同雜湊都相等。
    Same,
    /// 確定不同：大小不同，或某種共同雜湊不相等。
    Different,
    /// 無法確定：大小相同但沒有共同雜湊。`looks_same` ＝修改時間在容差內。
    Uncertain { looks_same: bool },
}

/// mtime 容差（秒）。FAT 只有 2 秒精度、雲端常只到秒。
pub const MTIME_TOLERANCE_SECS: i64 = 2;

impl Fingerprint {
    pub fn new(size: u64, mtime: i64) -> Self {
        Fingerprint {
            size,
            mtime,
            hashes: Vec::new(),
        }
    }

    pub fn with_hash(mut self, kind: HashKind, digest: u64) -> Self {
        self.hashes.retain(|h| h.kind != kind);
        self.hashes.push(Hash { kind, digest });
        self
    }

    /// 以內容算出指定種類的雜湊（模型用 FNV-1a 加種類鹽，代替各家演算法）。
    pub fn of_bytes(bytes: &[u8], mtime: i64, kinds: &[HashKind]) -> Self {
        let mut fp = Fingerprint::new(bytes.len() as u64, mtime);
        for &k in kinds {
            fp = fp.with_hash(k, digest_of(bytes, k));
        }
        fp
    }

    /// 同一內容但雜湊被抹掉。
    pub fn without_hashes(mut self) -> Self {
        self.hashes.clear();
        self
    }

    pub fn hash_of(&self, kind: HashKind) -> Option<u64> {
        self.hashes
            .iter()
            .find(|h| h.kind == kind)
            .map(|h| h.digest)
    }

    fn mtime_close(&self, other: &Fingerprint) -> bool {
        self.mtime.abs_diff(other.mtime) <= MTIME_TOLERANCE_SECS as u64
    }

    pub fn compare(&self, other: &Fingerprint) -> Match {
        // 規則 2：大小不同一定不同。連「雜湊相等但大小不同」這種矛盾資料也當不同——
        // 證據互相矛盾時，不可宣稱相同。
        if self.size != other.size {
            return Match::Different;
        }
        // 規則 1：只比同種類。
        let mut common = false;
        for a in &self.hashes {
            if let Some(b) = other.hashes.iter().find(|b| b.kind == a.kind) {
                if a.digest != b.digest {
                    return Match::Different;
                }
                common = true;
            }
        }
        if common {
            Match::Same
        } else {
            // 規則 3。
            Match::Uncertain {
                looks_same: self.mtime_close(other),
            }
        }
    }
}

/// 某一組同步、某一路徑的基準：上次同步完成時，**兩側各自**的樣子。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Baseline {
    pub local: Fingerprint,
    pub remote: Fingerprint,
}

/// 模型用的摘要：FNV-1a，再混入種類（同內容、不同種類 → 不同摘要，
/// 這樣「不分種類亂比」的錯誤會被測出來，而不是剛好因內容相同而蒙混過關）。
pub fn digest_of(bytes: &[u8], kind: HashKind) -> u64 {
    let salt = (kind as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    fnv1a(bytes) ^ salt
}

pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use HashKind::*;

    fn fp(content: &[u8], mtime: i64, kinds: &[HashKind]) -> Fingerprint {
        Fingerprint::of_bytes(content, mtime, kinds)
    }

    #[test]
    fn same_content_same_kind_is_same() {
        assert_eq!(
            fp(b"hello", 1, &[Md5]).compare(&fp(b"hello", 99, &[Md5])),
            Match::Same
        );
    }

    #[test]
    fn same_size_different_content_same_kind_is_different_even_if_mtime_equal() {
        // 大小一樣（5）、時間一樣，只有雜湊能看出差別。
        assert_eq!(
            fp(b"hello", 1, &[Md5]).compare(&fp(b"world", 1, &[Md5])),
            Match::Different
        );
    }

    #[test]
    fn different_size_is_different_without_any_hash() {
        let a = Fingerprint::new(10, 100);
        let b = Fingerprint::new(20, 100);
        assert_eq!(a.compare(&b), Match::Different);
    }

    #[test]
    fn equal_hash_but_different_size_is_contradiction_so_different() {
        let a = Fingerprint::new(10, 1).with_hash(Md5, 7);
        let b = Fingerprint::new(11, 1).with_hash(Md5, 7);
        assert_eq!(a.compare(&b), Match::Different);
    }

    #[test]
    fn no_common_kind_is_uncertain_not_same() {
        // 內容其實一樣，但本機只有抽樣雜湊、雲端只有 MD5 → 不同域，不可宣稱相同。
        let local = fp(b"hello", 100, &[Sampled]);
        let cloud = fp(b"hello", 100, &[Md5]);
        assert_eq!(local.compare(&cloud), Match::Uncertain { looks_same: true });
    }

    #[test]
    fn kind_salt_makes_cross_kind_digests_differ() {
        // 守門：若有人把比較改成「不看種類」，同內容跨種類會被判成不同，測試會失敗。
        assert_ne!(digest_of(b"x", Md5), digest_of(b"x", Sha1));
    }

    #[test]
    fn missing_hash_one_side_is_uncertain() {
        let a = fp(b"hello", 100, &[Md5]);
        let b = fp(b"hello", 100, &[]);
        assert_eq!(a.compare(&b), Match::Uncertain { looks_same: true });
        assert_eq!(b.compare(&a), Match::Uncertain { looks_same: true });
    }

    #[test]
    fn mtime_tolerance_boundary_is_inclusive_at_2_seconds() {
        let a = Fingerprint::new(10, 100);
        assert_eq!(
            a.compare(&Fingerprint::new(10, 102)),
            Match::Uncertain { looks_same: true }
        );
        assert_eq!(
            a.compare(&Fingerprint::new(10, 98)),
            Match::Uncertain { looks_same: true }
        );
        assert_eq!(
            a.compare(&Fingerprint::new(10, 103)),
            Match::Uncertain { looks_same: false }
        );
        assert_eq!(
            a.compare(&Fingerprint::new(10, 97)),
            Match::Uncertain { looks_same: false }
        );
    }

    #[test]
    fn mtime_extremes_do_not_overflow() {
        let a = Fingerprint::new(1, i64::MIN);
        let b = Fingerprint::new(1, i64::MAX);
        assert_eq!(a.compare(&b), Match::Uncertain { looks_same: false });
    }

    #[test]
    fn any_disagreeing_common_kind_wins_over_agreeing_ones() {
        let a = Fingerprint::new(3, 1).with_hash(Md5, 1).with_hash(Sha1, 2);
        let b = Fingerprint::new(3, 1)
            .with_hash(Md5, 1)
            .with_hash(Sha1, 999);
        assert_eq!(a.compare(&b), Match::Different);
    }

    #[test]
    fn extra_non_common_kinds_are_ignored() {
        let a = Fingerprint::new(3, 1)
            .with_hash(Md5, 1)
            .with_hash(Sampled, 5);
        let b = Fingerprint::new(3, 1)
            .with_hash(Md5, 1)
            .with_hash(QuickXor, 6);
        assert_eq!(a.compare(&b), Match::Same);
    }

    #[test]
    fn with_hash_replaces_same_kind() {
        let a = Fingerprint::new(1, 1).with_hash(Md5, 1).with_hash(Md5, 2);
        assert_eq!(a.hashes.len(), 1);
        assert_eq!(a.hash_of(Md5), Some(2));
    }

    #[test]
    fn compare_is_symmetric() {
        let cases = [
            (fp(b"a", 1, &[Md5]), fp(b"a", 1, &[Md5])),
            (fp(b"a", 1, &[Md5]), fp(b"b", 1, &[Md5])),
            (fp(b"a", 1, &[Md5]), fp(b"a", 9, &[])),
            (fp(b"a", 1, &[Md5]), fp(b"ab", 1, &[])),
        ];
        for (x, y) in cases {
            assert_eq!(x.compare(&y), y.compare(&x));
        }
    }
}
