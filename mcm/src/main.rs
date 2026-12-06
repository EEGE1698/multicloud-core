//! mcm 命令列入口。全部邏輯在函式庫裡（`mcm::cli`），這裡只負責接上標準輸出入。

use std::io::Write;

fn main() {
    let mut args = Vec::new();
    for a in std::env::args_os().skip(1) {
        match a.into_string() {
            Ok(s) => args.push(s),
            Err(bad) => {
                eprintln!("參數不是有效的 Unicode：{}", bad.to_string_lossy());
                std::process::exit(2);
            }
        }
    }
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let code = mcm::cli::run(args, &mut out, &mut err);
    let _ = out.flush();
    let _ = err.flush();
    std::process::exit(code);
}
