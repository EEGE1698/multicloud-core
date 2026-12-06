//! 產品用後端的介面：核心的 [`Store`] 契約，再加上「串流」與幾個產品需要的小東西。
//!
//! 核心的 `Store` 是同步、整個檔案放進記憶體的示意版（`read`／`stage` 吃 `Vec<u8>`），
//! 契約不變、但吃不下大檔。產品的傳輸走這裡的 [`Backend::open_read`]／[`Backend::stage_stream`]：
//! 來源一邊讀、目的一邊寫，兩邊的雜湊都在經手時算好，驗證不必再讀一遍。

use std::io::Read;
use sync_core::model::{Fingerprint, HashKind};
use sync_core::store::{StagingId, Store, StoreResult};

pub trait Backend: Store {
    /// 這個後端算（或讀）得出來的雜湊種類。指紋裡的雜湊依這個順序排。
    fn hash_kinds(&self) -> &[HashKind];

    /// 開啟來源檔串流。檔案不存在是 `Err`（呼叫端剛 `stat` 過；這時才消失是競態，不是「確定不存在」）。
    fn open_read(&mut self, path: &str) -> StoreResult<Box<dyn Read>>;

    /// 把串流寫進暫存檔（同一個 `id` 再寫＝覆蓋）。回傳寫入當下算出的指紋：
    /// 大小是實際寫進去的位元組數，修改時間是 `mtime`，雜湊是這個後端自己的種類。
    /// 後端無法確定寫進去的就是這些位元組（例如寫入途中失敗）一律回 `Err`。
    fn stage_stream(
        &mut self,
        id: &StagingId,
        src: &mut dyn Read,
        mtime: i64,
    ) -> StoreResult<Fingerprint>;

    /// 把後端自己的暫存資料（雜湊快取…）寫回磁碟。快取只是加速，寫不進去不影響正確性。
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    /// 最近一次 `list` 沒能納入同步的東西（讀不了的檔案、符號連結…），給使用者看。
    fn scan_warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// 根目錄下殘留的暫存檔名（沒有任何意圖日誌對得上的，要請使用者確認，不自動丟，規劃書 §8）。
    fn staging_leftovers(&self) -> Vec<String> {
        Vec::new()
    }
}

/// 時間來源（秒）。測試可以換成手動撥的時鐘。
pub trait Clock {
    fn now(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs() as i64),
        }
    }
}
