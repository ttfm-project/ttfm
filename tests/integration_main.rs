// Copyright (C) 2026 The TTFM Project Contributors
// See the CONTRIBUTORS file at the top-level directory of this distribution
// for a list of copyright holders.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

mod cases;

/// 環境変数は、テスト用のスレッドができる前に設定する。
/// - `SLURM_CPUS_ON_NODE`: DuckDB が読むスレッド数。既定では DB を開くたびに CPU 数の
///   5 倍のスレッドを作り、小さなテストデータではその切り替えだけが重くなる。
/// - `RAYON_NUM_THREADS`: 同じ理由で、並べ替えなどに使うスレッドを減らす。
/// - `TTFM_HOME`: 開発者の `~/.ttfm` の設定とプラグインを読まないようにする。
/// - `TMPDIR`: 複数のテストで共有する一時フォルダは static にあり、終了時に消えない。
///   実行ごとの 1 か所に集めて、まとめて消す。
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
static SET_TEST_ENV: extern "C" fn() = {
    fn run_dir() -> std::path::PathBuf {
        static DIR: std::sync::OnceLock<std::path::PathBuf> =
            std::sync::OnceLock::new();
        let name = format!("ttfm_test_{}", std::process::id());
        DIR.get_or_init(|| std::env::temp_dir().join(name)).clone()
    }
    extern "C" fn remove_run_dir() {
        std::fs::remove_dir_all(run_dir()).ok();
    }
    extern "C" fn init() {
        std::fs::create_dir_all(run_dir()).unwrap();
        for (key, value) in [
            ("SLURM_CPUS_ON_NODE", "1".into()),
            ("RAYON_NUM_THREADS", "2".into()),
            ("TTFM_HOME", run_dir().join("ttfm_home")),
            ("TMPDIR", run_dir()),
        ] {
            std::env::set_var(key, value);
        }
        unsafe { libc::atexit(remove_run_dir) };
    }
    init
};

/// DuckDB は DB を開くたびに glibc の `malloc_trim` を呼ぶ。これは全スレッドの
/// メモリ確保を止めるため、同時に動いているほかのテストまで待たされる。
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[no_mangle]
extern "C" fn malloc_trim(_pad: usize) -> i32 {
    0
}
