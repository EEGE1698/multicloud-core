//! 核心型別和存檔格式之間的轉換。核心刻意不相依任何函式庫，所以存檔用的型別放在這裡。

use serde::{Deserialize, Serialize};
use sync_core::model::{Baseline, Fingerprint, Hash, HashKind};

pub fn kind_name(k: HashKind) -> &'static str {
    match k {
        HashKind::Sampled => "sampled",
        HashKind::Md5 => "md5",
        HashKind::Sha1 => "sha1",
        HashKind::QuickXor => "quickxor",
        HashKind::DropboxContent => "dropbox",
    }
}

pub fn kind_from_name(s: &str) -> Option<HashKind> {
    Some(match s {
        "sampled" => HashKind::Sampled,
        "md5" => HashKind::Md5,
        "sha1" => HashKind::Sha1,
        "quickxor" => HashKind::QuickXor,
        "dropbox" => HashKind::DropboxContent,
        _ => return None,
    })
}

/// 指紋的存檔形式。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FpRec {
    pub size: u64,
    pub mtime: i64,
    pub hashes: Vec<(String, u64)>,
}

impl From<&Fingerprint> for FpRec {
    fn from(f: &Fingerprint) -> FpRec {
        FpRec {
            size: f.size,
            mtime: f.mtime,
            hashes: f
                .hashes
                .iter()
                .map(|h| (kind_name(h.kind).to_string(), h.digest))
                .collect(),
        }
    }
}

impl FpRec {
    pub fn into_fingerprint(self) -> Result<Fingerprint, String> {
        let mut hashes = Vec::with_capacity(self.hashes.len());
        for (k, digest) in self.hashes {
            let kind = kind_from_name(&k).ok_or_else(|| format!("不認得的雜湊種類 {k:?}"))?;
            hashes.push(Hash { kind, digest });
        }
        Ok(Fingerprint {
            size: self.size,
            mtime: self.mtime,
            hashes,
        })
    }
}

/// 基準的存檔形式：A 側（核心稱 local）和 B 側（remote）各一份。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseRec {
    pub a: FpRec,
    pub b: FpRec,
}

impl From<&Baseline> for BaseRec {
    fn from(b: &Baseline) -> BaseRec {
        BaseRec {
            a: (&b.local).into(),
            b: (&b.remote).into(),
        }
    }
}

impl BaseRec {
    pub fn into_baseline(self) -> Result<Baseline, String> {
        Ok(Baseline {
            local: self.a.into_fingerprint()?,
            remote: self.b.into_fingerprint()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_names_round_trip_and_are_distinct() {
        let all = [
            HashKind::Sampled,
            HashKind::Md5,
            HashKind::Sha1,
            HashKind::QuickXor,
            HashKind::DropboxContent,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for k in all {
            assert_eq!(kind_from_name(kind_name(k)), Some(k));
            assert!(seen.insert(kind_name(k)));
        }
        assert_eq!(kind_from_name("crc32"), None);
    }

    #[test]
    fn a_fingerprint_round_trips_through_json_exactly_including_large_digests() {
        let f = Fingerprint::new(u64::MAX, i64::MIN)
            .with_hash(HashKind::Md5, u64::MAX)
            .with_hash(HashKind::Sha1, 0x8000_0000_0000_0001);
        let s = serde_json::to_string(&FpRec::from(&f)).unwrap();
        let back: FpRec = serde_json::from_str(&s).unwrap();
        assert_eq!(back.into_fingerprint().unwrap(), f);
    }

    #[test]
    fn hash_order_is_preserved() {
        let f = Fingerprint::new(1, 1)
            .with_hash(HashKind::Sha1, 1)
            .with_hash(HashKind::Md5, 2);
        let back = FpRec::from(&f).into_fingerprint().unwrap();
        assert_eq!(back.hashes, f.hashes);
    }

    #[test]
    fn an_unknown_kind_is_an_error_not_a_silent_drop() {
        let rec = FpRec {
            size: 1,
            mtime: 1,
            hashes: vec![("crc32".into(), 5)],
        };
        assert!(rec.into_fingerprint().is_err());
    }

    #[test]
    fn baselines_round_trip() {
        let b = Baseline {
            local: Fingerprint::new(3, 10).with_hash(HashKind::Md5, 7),
            remote: Fingerprint::new(3, 11).with_hash(HashKind::Md5, 7),
        };
        let s = serde_json::to_string(&BaseRec::from(&b)).unwrap();
        let rec: BaseRec = serde_json::from_str(&s).unwrap();
        assert_eq!(rec.into_baseline().unwrap(), b);
    }
}
