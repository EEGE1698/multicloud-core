//! 串流雜湊：邊讀邊算，不做第二遍（規劃書 §5.6）。
//!
//! 核心的 [`Hash::digest`] 是 64 位元（模型用的替身，見 `sync_core::model`）。這裡取真實摘要的前 8 個位元組
//! （大端）當 digest：同種類、同內容一定相同；不同內容撞在一起的機率是 2⁻⁶⁴ 量級——而且只在
//! 「同一個路徑的兩個版本」之間比較，不是全域去重。

use md5::Md5;
use sha1::Digest;
use sha1::Sha1;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use sync_core::model::{Hash, HashKind};

/// 本機算得出來的種類：MD5、SHA-1，以及 OneDrive 的 QuickXorHash、Dropbox 的 content hash
/// （後兩種的演算法照兩家公開的規格，測試向量取自 rclone 的輸出）。
pub fn supported(kind: HashKind) -> bool {
    matches!(
        kind,
        HashKind::Md5 | HashKind::Sha1 | HashKind::QuickXor | HashKind::DropboxContent
    )
}

/// 雜湊種類 ↔ rclone 的名稱。
pub fn rclone_name(kind: HashKind) -> Option<&'static str> {
    match kind {
        HashKind::Md5 => Some("md5"),
        HashKind::Sha1 => Some("sha1"),
        HashKind::QuickXor => Some("quickxor"),
        HashKind::DropboxContent => Some("dropbox"),
        HashKind::Sampled => None,
    }
}

/// 十六進位的完整摘要 → 指紋用的 64 位元（前 8 個位元組，大端），跟本機算出來的一樣折法。
pub fn fold_hex(hex: &str) -> Option<u64> {
    let hex = hex.trim();
    if hex.len() < 16 || !hex.is_char_boundary(16) {
        return None;
    }
    u64::from_str_radix(&hex[..16], 16).ok()
}

/// OneDrive 的 QuickXorHash：每個位元組依位置 ×11 位元滑進 160 位元的暫存器做 XOR，最後再 XOR 上檔案長度。
/// 第 i 個與第 i+1760 個位元組落在同一個位置，所以先在 1760 格裡累積，最後才攤到暫存器上。
struct QuickXor {
    data: Box<[u8; 1760]>,
    size: u64,
}

impl QuickXor {
    const SIZE: usize = 20;
    const DATA: usize = 11 * 160;

    fn new() -> QuickXor {
        QuickXor {
            data: Box::new([0u8; 1760]),
            size: 0,
        }
    }

    fn update(&mut self, p: &[u8]) {
        let mut pos = (self.size % Self::DATA as u64) as usize;
        for &b in p {
            self.data[pos] ^= b;
            pos += 1;
            if pos == Self::DATA {
                pos = 0;
            }
        }
        self.size += p.len() as u64;
    }

    fn finish(&self) -> [u8; 20] {
        let mut h = [0u8; 21];
        for i in 0..Self::DATA {
            let shift = (i * 11) % 160;
            let (byte, bit) = (shift / 8, shift % 8);
            let v = (self.data[i] as u16) << bit;
            h[byte] ^= v as u8;
            h[byte + 1] ^= (v >> 8) as u8;
        }
        h[0] ^= h[20];
        for k in 0..8 {
            h[Self::SIZE - 8 + k] ^= (self.size >> (8 * k)) as u8;
        }
        let mut out = [0u8; 20];
        out.copy_from_slice(&h[..20]);
        out
    }
}

/// Dropbox 的 content hash：每 4 MiB 一塊各算 SHA-256，再把這些摘要接起來算一次 SHA-256。
struct DropboxHash {
    overall: sha2::Sha256,
    block: sha2::Sha256,
    in_block: usize,
}

impl DropboxHash {
    const BLOCK: usize = 4 * 1024 * 1024;

    fn new() -> DropboxHash {
        DropboxHash {
            overall: sha2::Sha256::new(),
            block: sha2::Sha256::new(),
            in_block: 0,
        }
    }

    fn update(&mut self, mut p: &[u8]) {
        while !p.is_empty() {
            let take = (Self::BLOCK - self.in_block).min(p.len());
            self.block.update(&p[..take]);
            self.in_block += take;
            p = &p[take..];
            if self.in_block == Self::BLOCK {
                let d = self.block.finalize_reset();
                self.overall.update(d);
                self.in_block = 0;
            }
        }
    }

    fn finish(mut self) -> [u8; 32] {
        if self.in_block > 0 {
            let d = self.block.finalize();
            self.overall.update(d);
        }
        self.overall.finalize().into()
    }
}

fn fold8(digest: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(b)
}

/// 一次讀取、同時算好幾種雜湊。
pub struct MultiHasher {
    kinds: Vec<HashKind>,
    md5: Option<Md5>,
    sha1: Option<Sha1>,
    qx: Option<QuickXor>,
    dbx: Option<DropboxHash>,
}

impl MultiHasher {
    pub fn new(kinds: &[HashKind]) -> Result<MultiHasher, String> {
        if let Some(k) = kinds.iter().find(|k| !supported(**k)) {
            return Err(format!("本機算不了 {k:?} 雜湊"));
        }
        Ok(MultiHasher {
            kinds: kinds.to_vec(),
            md5: kinds.contains(&HashKind::Md5).then(Md5::new),
            sha1: kinds.contains(&HashKind::Sha1).then(Sha1::new),
            qx: kinds.contains(&HashKind::QuickXor).then(QuickXor::new),
            dbx: kinds.contains(&HashKind::DropboxContent).then(DropboxHash::new),
        })
    }

    pub fn update(&mut self, data: &[u8]) {
        if let Some(h) = &mut self.md5 {
            h.update(data);
        }
        if let Some(h) = &mut self.sha1 {
            h.update(data);
        }
        if let Some(h) = &mut self.qx {
            h.update(data);
        }
        if let Some(h) = &mut self.dbx {
            h.update(data);
        }
    }

    /// 完整摘要（十六進位，小寫），依 `kinds` 的順序。給要跟雲端回報的完整雜湊比對時用。
    pub fn finish_hex(self) -> Vec<(HashKind, String)> {
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let md5 = self.md5.map(|h| hex(&h.finalize()));
        let sha1 = self.sha1.map(|h| hex(&h.finalize()));
        let qx = self.qx.map(|h| hex(&h.finish()));
        let dbx = self.dbx.map(|h| hex(&h.finish()));
        let mut out: Vec<(HashKind, String)> = Vec::new();
        for k in self.kinds {
            if out.iter().any(|(x, _)| *x == k) {
                continue;
            }
            let v = match k {
                HashKind::Md5 => md5.clone(),
                HashKind::Sha1 => sha1.clone(),
                HashKind::QuickXor => qx.clone(),
                HashKind::DropboxContent => dbx.clone(),
                HashKind::Sampled => None,
            };
            if let Some(v) = v {
                out.push((k, v));
            }
        }
        out
    }

    /// 結果依 `kinds` 的順序，重複的種類只留第一個。順序固定很重要：
    /// 核心的指紋相等是逐項比較，同一份內容兩次算出來的順序必須一樣。
    pub fn finish(self) -> Vec<Hash> {
        let md5 = self.md5.map(|h| fold8(&h.finalize()));
        let sha1 = self.sha1.map(|h| fold8(&h.finalize()));
        let qx = self.qx.map(|h| fold8(&h.finish()));
        let dbx = self.dbx.map(|h| fold8(&h.finish()));
        let mut out: Vec<Hash> = Vec::new();
        for k in self.kinds {
            if out.iter().any(|h| h.kind == k) {
                continue;
            }
            let digest = match k {
                HashKind::Md5 => md5,
                HashKind::Sha1 => sha1,
                HashKind::QuickXor => qx,
                HashKind::DropboxContent => dbx,
                HashKind::Sampled => None,
            };
            if let Some(digest) = digest {
                out.push(Hash { kind: k, digest });
            }
        }
        out
    }
}

/// 讀完整個檔案，回傳（位元組數，雜湊）。
pub fn hash_file(path: &Path, kinds: &[HashKind]) -> io::Result<(u64, Vec<Hash>)> {
    let mut f = File::open(path)?;
    let mut h = MultiHasher::new(kinds).map_err(io::Error::other)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, h.finish()))
}

/// 包住另一個讀取器：經手的每個位元組都算進雜湊。
pub struct HashingReader<R> {
    inner: R,
    hasher: MultiHasher,
    bytes: u64,
}

impl<R: Read> HashingReader<R> {
    pub fn new(inner: R, kinds: &[HashKind]) -> Result<HashingReader<R>, String> {
        Ok(HashingReader {
            inner,
            hasher: MultiHasher::new(kinds)?,
            bytes: 0,
        })
    }

    /// （讀過的位元組數，雜湊）。
    pub fn finish(self) -> (u64, Vec<Hash>) {
        (self.bytes, self.hasher.finish())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn hex8(h: &Hash) -> String {
        format!("{:016x}", h.digest)
    }

    #[test]
    fn md5_and_sha1_match_the_published_test_vectors() {
        // RFC 1321 與 FIPS 180 的標準測試向量；取前 8 個位元組。
        for (input, md5, sha1) in [
            (&b""[..], "d41d8cd98f00b204", "da39a3ee5e6b4b0d"),
            (&b"abc"[..], "900150983cd24fb0", "a9993e364706816a"),
            (
                &b"The quick brown fox jumps over the lazy dog"[..],
                "9e107d9d372bb682",
                "2fd4e1c67a2d28fc",
            ),
        ] {
            let mut h = MultiHasher::new(&[HashKind::Md5, HashKind::Sha1]).unwrap();
            h.update(input);
            let out = h.finish();
            assert_eq!(hex8(&out[0]), md5);
            assert_eq!(out[0].kind, HashKind::Md5);
            assert_eq!(hex8(&out[1]), sha1);
            assert_eq!(out[1].kind, HashKind::Sha1);
        }
    }

    fn full_hex(kind: HashKind, data: &[u8], chunk: usize) -> String {
        let mut h = MultiHasher::new(&[kind]).unwrap();
        for c in data.chunks(chunk.max(1)) {
            h.update(c);
        }
        if data.is_empty() {
            h.update(&[]);
        }
        h.finish_hex().remove(0).1
    }

    /// 測試向量是 rclone 1.60 對同樣內容算出來的（`rclone hashsum quickxor|dropbox`）。
    #[test]
    fn quickxor_and_dropbox_match_rclone() {
        let det: Vec<u8> = (0..5_000_123u64).map(|i| ((i * 31) % 251) as u8).collect();
        let q1761: Vec<u8> = (0..1761u64).map(|i| ((i * 7 + 3) % 256) as u8).collect();
        let cases: [(&[u8], &str, &str); 4] = [
            (b"", "0000000000000000000000000000000000000000", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (b"hello world", "6828031bd8f00610dce10d726b03190000000000", "bc62d4b80d9e36da29c16c5d4d9f11731f36052c72401a76c23c0fb5a9b74423"),
            (&q1761, "cbac9a27b6d83834e2ce8b8c875d26804839376b", "2486b467a63fe2e311420bbbffa61c3df02d15ca37e1564006ef614ebabfcdfe"),
            (&det, "ca54c980c33b0aa0a729332a51628e8f8ba02915", "ce2e04a36a7a58300d8f7b34da984e3b94ab7f6faea221cee3e51d0067330314"),
        ];
        for (data, qx, dbx) in cases {
            for chunk in [1usize, 1000, 1760, 4 * 1024 * 1024 + 7] {
                if data.len() > 100_000 && chunk == 1 {
                    continue;
                }
                assert_eq!(full_hex(HashKind::QuickXor, data, chunk), qx, "quickxor，長度 {}，每次 {chunk}", data.len());
                assert_eq!(full_hex(HashKind::DropboxContent, data, chunk), dbx, "dropbox，長度 {}，每次 {chunk}", data.len());
            }
        }
        // 指紋用的折法跟十六進位前 16 個字一致
        let mut h = MultiHasher::new(&[HashKind::QuickXor]).unwrap();
        h.update(b"hello world");
        assert_eq!(h.finish()[0].digest, fold_hex("6828031bd8f00610dce10d726b03190000000000").unwrap());
    }

    #[test]
    fn feeding_in_pieces_equals_feeding_at_once() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut whole = MultiHasher::new(&[HashKind::Md5]).unwrap();
        whole.update(&data);
        let mut pieces = MultiHasher::new(&[HashKind::Md5]).unwrap();
        for c in data.chunks(77) {
            pieces.update(c);
        }
        assert_eq!(whole.finish(), pieces.finish());
    }

    #[test]
    fn output_order_follows_the_requested_order_and_drops_duplicates() {
        let mut h = MultiHasher::new(&[HashKind::Sha1, HashKind::Md5, HashKind::Sha1]).unwrap();
        h.update(b"x");
        let out = h.finish();
        assert_eq!(
            out.iter().map(|h| h.kind).collect::<Vec<_>>(),
            vec![HashKind::Sha1, HashKind::Md5]
        );
    }

    #[test]
    fn unsupported_kinds_are_refused_not_silently_skipped() {
        // 抽樣雜湊是本機掃描用的另一套配方，不能在傳輸途中邊讀邊算。
        assert!(MultiHasher::new(&[HashKind::Sampled]).is_err());
        assert!(MultiHasher::new(&[HashKind::Md5, HashKind::Sampled]).is_err());
        assert!(MultiHasher::new(&[HashKind::QuickXor, HashKind::DropboxContent]).is_ok());
    }

    #[test]
    fn no_kinds_means_no_hashes() {
        let mut h = MultiHasher::new(&[]).unwrap();
        h.update(b"abc");
        assert!(h.finish().is_empty());
    }

    #[test]
    fn the_reader_hashes_exactly_what_passes_through_it() {
        let data = vec![7u8; 1_000_003];
        let mut r = HashingReader::new(Cursor::new(data.clone()), &[HashKind::Md5]).unwrap();
        let mut sink = Vec::new();
        io::copy(&mut r, &mut sink).unwrap();
        let (n, hashes) = r.finish();
        assert_eq!(n, data.len() as u64);
        assert_eq!(sink, data);
        let mut direct = MultiHasher::new(&[HashKind::Md5]).unwrap();
        direct.update(&data);
        assert_eq!(hashes, direct.finish());
    }

    #[test]
    fn hash_file_reports_the_size_and_matches_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        std::fs::write(&p, b"abc").unwrap();
        let (n, h) = hash_file(&p, &[HashKind::Md5]).unwrap();
        assert_eq!(n, 3);
        assert_eq!(hex8(&h[0]), "900150983cd24fb0");
        assert!(hash_file(&dir.path().join("nope"), &[HashKind::Md5]).is_err());
    }
}
