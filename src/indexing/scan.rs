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

use super::indexer::{
    calc_basename_scan_hash, calc_scanhash, IndexProgress, ScanHash,
    TempScanEntry,
};
use crate::db::{Col, Tbl};
use crate::indexing::ScanEntry;
use crate::types::ItemId;
use crate::util::{ExecuteSql, ParquetExt, SafeMetadata, TableCreateExt};
use anyhow::Result;
use duckdb::Connection;
use rustc_hash::FxHashMap;
use sea_query::{Expr, Iden, Query, Table};
use std::path::{Path, PathBuf};

pub(crate) mod ignore_rules;

// ========================================================
// Scan Phase Orchestrator
// ========================================================

/// スキャンスレッドからメインスレッドへ送られるメッセージ。
pub(crate) enum ScanMessage {
    /// 新規・変更あり：フルデータを一時テーブルに書く。
    Found(TempScanEntry),
    /// 変更なし：生存している既存の Item ID を一時テーブルに書く。
    Live(ItemId, ScanHash),
}

pub(crate) fn run_scan<'a, 'r>(
    conn: &'a Connection,
    db_dir: &Path,
    itemfile_dir: &Path,
    villa_paths: &[PathBuf],
    self_villa_name: &str,
    temp_scan_path: &Path,
    temp_live_path: &Path,
    roots: &[PathBuf],
    cache: &'a FxHashMap<ScanHash, ItemId>,
    on_progress: Option<&'r (dyn Fn(IndexProgress) + Sync + Send)>,
    dry_run: bool,
) -> Result<usize> {
    let (mut scanner, rx) = FileScanner::new(
        conn,
        roots,
        db_dir.to_path_buf(),
        itemfile_dir.to_path_buf(),
        villa_paths,
        self_villa_name.to_string(),
        cache,
        dry_run,
        on_progress,
    );

    scanner.prepare_tray()?;

    let count = if roots.is_empty() {
        drop(rx);
        0
    } else {
        std::thread::scope(|s| {
            scanner.scan(s);
            scanner.write(rx)
        })?
    };

    scanner.finalize_tables(temp_scan_path, temp_live_path)?;

    Ok(count)
}

// ========================================================
// File Scanner Implementation
// ========================================================

pub(crate) struct FileScanner<'a, 'r> {
    pub(crate) conn: &'a Connection,
    pub(crate) cache: &'a FxHashMap<ScanHash, ItemId>,
    pub(crate) dry_run: bool,
    pub(crate) on_progress: Option<&'r (dyn Fn(IndexProgress) + Sync + Send)>,
    pub(crate) walker: Option<ignore::WalkParallel>,
    pub(crate) tx: Option<std::sync::mpsc::Sender<ScanMessage>>,
}

fn walk_builder(root: &Path) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder.hidden(false).git_ignore(true);
    builder
}

fn push_with_canonical(out: &mut Vec<PathBuf>, p: PathBuf) {
    if let Ok(canon) = p.canonicalize() {
        if canon != p {
            out.push(canon);
        }
    }
    out.push(p);
}

impl<'a, 'r> FileScanner<'a, 'r> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        conn: &'a Connection,
        roots: &[PathBuf],
        db_dir: PathBuf,
        itemfile_dir: PathBuf,
        villa_paths: &[PathBuf],
        self_villa_name: String,
        cache: &'a FxHashMap<ScanHash, ItemId>,
        dry_run: bool,
        on_progress: Option<&'r (dyn Fn(IndexProgress) + Sync + Send)>,
    ) -> (Self, std::sync::mpsc::Receiver<ScanMessage>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let excl_db = db_dir.canonicalize().unwrap_or(db_dir.clone());
        let excl_if =
            itemfile_dir.canonicalize().unwrap_or(itemfile_dir.clone());
        let mut excl_extras = Vec::new();
        if excl_db != db_dir {
            excl_extras.push(db_dir);
        }
        if excl_if != itemfile_dir {
            excl_extras.push(itemfile_dir);
        }
        for v in villa_paths {
            push_with_canonical(&mut excl_extras, v.clone());
        }

        let walker = if roots.is_empty() {
            None
        } else {
            let mut builder = walk_builder(&roots[0]);
            for r in &roots[1..] {
                builder.add(r);
            }
            Some(
                builder
                    .filter_entry(move |entry| {
                        !crate::itemfile::is_managed_excluded_path_fast(
                            entry.path(),
                            &excl_db,
                            &excl_if,
                            &excl_extras,
                            &self_villa_name,
                        )
                    })
                    .threads(rayon::current_num_threads())
                    .build_parallel(),
            )
        };

        (
            Self {
                conn,
                cache,
                on_progress,
                dry_run,
                walker,
                tx: Some(tx),
            },
            rx,
        )
    }

    pub(crate) fn prepare_tray(&self) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }

        // 変更ありエントリ用テーブル
        Table::create()
            .table(Tbl::Scan)
            .temporary()
            .add_columns(TempScanEntry::columns_with_type())
            .execute(self.conn)?;

        // 生存 ID 用テーブル (item_id + scan_hash)
        Table::create()
            .table(Tbl::Live)
            .temporary()
            .col(sea_query::ColumnDef::new(Col::ItemId).big_integer())
            .col(sea_query::ColumnDef::new(Col::ScanHash).big_integer())
            .execute(self.conn)?;

        Ok(())
    }

    pub(crate) fn scan<'s, 'e>(&mut self, s: &'s std::thread::Scope<'s, 'e>)
    where
        'a: 's,
    {
        let Some(walker) = self.walker.take() else {
            self.tx.take();
            return;
        };
        let tx = self.tx.take().expect("Sender already consumed");
        let cache = self.cache;

        s.spawn(move || {
            // ignore クレートの API に合わせ、Visitor (クロージャ) を生成する工場を渡す
            walker.run(|| {
                let tx = tx.clone();
                Box::new(move |res| process_entry(res, cache, &tx))
            });
            // 走査スレッドが終了した際、キャプチャしていた tx を明示的にドロップ。
            // これにより、チャンネルの送信機が全て消え、受信側(write)がループを抜けられる。
            drop(tx);
        });
    }

    pub(crate) fn write(
        &self,
        rx: std::sync::mpsc::Receiver<ScanMessage>,
    ) -> Result<usize> {
        let mut current_count = 0;
        let mut app_scan = (!self.dry_run)
            .then(|| {
                self.conn.appender(&Tbl::Scan.to_string().replace('"', ""))
            })
            .transpose()?;
        let mut app_live = (!self.dry_run)
            .then(|| {
                self.conn.appender(&Tbl::Live.to_string().replace('"', ""))
            })
            .transpose()?;

        for msg in rx {
            match msg {
                ScanMessage::Found(temp_entry) => {
                    if let Some(ref mut app) = app_scan {
                        app.append_row(&*temp_entry.params())?;
                    }
                }
                ScanMessage::Live(id, hash) => {
                    if let Some(ref mut app) = app_live {
                        app.append_row([
                            &id as &dyn duckdb::ToSql,
                            &hash as &dyn duckdb::ToSql,
                        ])?;
                    }
                }
            }

            current_count += 1;
            if let Some(on_p) = self.on_progress {
                if current_count % 1000 == 0 {
                    on_p(IndexProgress::Scanning {
                        count: current_count,
                    });
                }
            }
        }

        if let Some(on_p) = self.on_progress {
            on_p(IndexProgress::Scanning {
                count: current_count,
            });
        }

        Ok(current_count)
    }

    pub(crate) fn finalize_tables(
        &self,
        scan_path: &Path,
        live_path: &Path,
    ) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }

        // Tbl::Scan を Parquet に保存
        Query::select()
            .expr(Expr::cust("*"))
            .from(Tbl::Scan)
            .save_parquet(self.conn, scan_path)?;

        // Tbl::Live を Parquet に保存
        Query::select()
            .expr(Expr::cust("*"))
            .from(Tbl::Live)
            .save_parquet(self.conn, live_path)?;

        Table::drop().table(Tbl::Scan).execute(self.conn).ok();
        Table::drop().table(Tbl::Live).execute(self.conn).ok();
        Ok(())
    }
}

// --- Helper Functions for Scanning ---

/// 個別のファイルエントリを処理する独立した関数。
/// ネストを浅く保ち、テスタビリティを向上させるために scan メソッドから切り出されました。
fn process_entry(
    res: Result<ignore::DirEntry, ignore::Error>,
    cache: &FxHashMap<ScanHash, ItemId>,
    tx: &std::sync::mpsc::Sender<ScanMessage>,
) -> ignore::WalkState {
    let e = match res {
        Ok(entry) => entry,
        Err(_) => return ignore::WalkState::Continue,
    };

    // メタデータの取得。シンボリックリンクのみリンク先 (stat) を使い、
    // FileIdFn::scan (get_file_ref) と整合させる。
    let is_symlink = e.file_type().is_some_and(|ft| ft.is_symlink());
    let m = if is_symlink {
        match std::fs::metadata(e.path()) {
            Ok(real_m) => SafeMetadata::new(&real_m),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return ignore::WalkState::Continue
            }
            Err(_) => SafeMetadata::recovered(),
        }
    } else {
        match e.metadata() {
            Ok(real_m) => SafeMetadata::new(&real_m),
            Err(err) if crate::util::is_not_found_err(&err) => {
                return ignore::WalkState::Continue
            }
            Err(_) => SafeMetadata::recovered(),
        }
    };

    // ScanEntry の作成
    let Ok(entry) = ScanEntry::from_path_metadata(e.path(), &m) else {
        return ignore::WalkState::Continue;
    };

    let btime = m.btime();
    let is_dir = m.is_dir();
    let hash = calc_scanhash(
        &entry.path.value,
        entry.mtime.value.0,
        entry.size.value.0,
        entry.inode.value,
        btime,
    );
    let basename_hash = calc_basename_scan_hash(
        &entry.path.value,
        entry.mtime.value.0,
        entry.size.value.0,
        entry.inode.value,
    );

    // ハッシュがキャッシュにあれば生存 ID として報告
    if let Some(id) = cache.get(&hash) {
        if tx.send(ScanMessage::Live(id.clone(), hash)).is_err() {
            return ignore::WalkState::Quit;
        }
        return ignore::WalkState::Continue;
    }

    // 変更ありならフルデータを送信
    if tx
        .send(ScanMessage::Found(TempScanEntry {
            entry,
            hash,
            basename_hash,
            is_dir,
            btime,
        }))
        .is_err()
    {
        return ignore::WalkState::Quit;
    }

    ignore::WalkState::Continue
}

/// 指定されたパスが DB ディレクトリ内かどうかを判定します。
#[cfg(test)]
fn is_db_dir(path: &Path, db_dir: &Path) -> bool {
    path.canonicalize()
        .map(|p| p.starts_with(db_dir))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_is_db_dir() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().join(".ttfm/db");
        std::fs::create_dir_all(&db_dir).unwrap();

        let db_file = db_dir.join("entities.parquet");
        std::fs::write(&db_file, "data").unwrap();

        let normal_file = dir.path().join("normal.txt");
        std::fs::write(&normal_file, "content").unwrap();

        let db_dir_abs = db_dir.canonicalize().unwrap();

        assert!(is_db_dir(&db_file, &db_dir_abs));
        assert!(!is_db_dir(&normal_file, &db_dir_abs));
    }

    #[test]
    fn test_file_scanner_reports_scanning_progress() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        std::fs::write(&file_path, "hello").unwrap();

        let called =
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let called_clone = std::sync::Arc::clone(&called);
        let cb = move |p: IndexProgress| {
            if let IndexProgress::Scanning { count } = p {
                called_clone.store(count, std::sync::atomic::Ordering::SeqCst);
            }
        };

        let conn = duckdb::Connection::open_in_memory().unwrap();
        let roots = vec![dir.path().to_path_buf()];
        let cache = FxHashMap::default();
        let (mut scanner, rx) = FileScanner::new(
            &conn,
            &roots,
            dir.path().join("db"),
            dir.path().join("itemfile"),
            &[],
            String::new(),
            &cache,
            true,
            Some(&cb),
        );
        scanner.prepare_tray().unwrap();

        let count = std::thread::scope(|s| {
            scanner.scan(s);
            scanner.write(rx)
        })
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn test_file_scanner_excludes_itemfile_and_villa_dirs() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let db_dir = base.join("db");
        let if_dir = base.join("itemfile");
        let self_villa = crate::itemfile::villa_dir_name_for_home(&base);
        let villa_dir = base
            .join("drv")
            .join(&self_villa)
            .join("db_11111111/itemfile");
        let other_villa_name = if self_villa == ".ttfm_villa_00000000" {
            ".ttfm_villa_ffffffff"
        } else {
            ".ttfm_villa_00000000"
        };
        let other_villa = base
            .join("drv")
            .join(other_villa_name)
            .join("db_22222222/itemfile");
        let custom_villa = base.join("drv/my_custom_villa");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::create_dir_all(if_dir.join("1")).unwrap();
        std::fs::create_dir_all(villa_dir.join("2")).unwrap();
        std::fs::create_dir_all(custom_villa.join("itemfile/3")).unwrap();
        std::fs::create_dir_all(other_villa.join("4")).unwrap();
        std::fs::write(if_dir.join("1/a.txt"), "x").unwrap();
        std::fs::write(villa_dir.join("2/b.txt"), "y").unwrap();
        std::fs::write(custom_villa.join("itemfile/3/c.txt"), "w").unwrap();
        std::fs::write(other_villa.join("4/d.txt"), "v").unwrap();
        std::fs::write(base.join("normal.txt"), "z").unwrap();

        let conn = duckdb::Connection::open_in_memory().unwrap();
        let roots = vec![base.clone()];
        let cache = FxHashMap::default();
        let villas = vec![custom_villa];
        let (mut scanner, rx) = FileScanner::new(
            &conn,
            &roots,
            db_dir,
            if_dir,
            &villas,
            self_villa.clone(),
            &cache,
            false,
            None,
        );
        scanner.prepare_tray().unwrap();
        let mut found = Vec::new();
        std::thread::scope(|s| {
            scanner.scan(s);
            for msg in rx {
                if let ScanMessage::Found(e) = msg {
                    found.push(e.entry.path.value);
                }
            }
        });
        assert!(found.iter().any(|p| p.ends_with("normal.txt")));
        assert!(found.iter().any(|p| p.ends_with("4/d.txt")));
        assert!(!found.iter().any(|p| p.contains("1/a.txt")));
        assert!(!found.iter().any(|p| p.contains("2/b.txt")));
        assert!(!found.iter().any(|p| p.contains("3/c.txt")));
        assert!(!found.iter().any(|p| p.contains(&self_villa)));
        assert!(!found.iter().any(|p| p.contains("my_custom_villa")));
    }

    #[cfg(unix)]
    #[test]
    fn test_file_scanner_uses_target_metadata_for_symlinks() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let target = base.join("target.txt");
        let body = "target content with measurable length";
        std::fs::write(&target, body).unwrap();
        let link = base.join("link.txt");
        let broken = base.join("broken.txt");
        let loop_a = base.join("loop_a");
        let loop_b = base.join("loop_b");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::os::unix::fs::symlink(base.join("missing"), &broken).unwrap();
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();

        let conn = duckdb::Connection::open_in_memory().unwrap();
        let roots = vec![base];
        let cache = FxHashMap::default();
        let (mut scanner, rx) = FileScanner::new(
            &conn,
            &roots,
            dir.path().join("db"),
            dir.path().join("itemfile"),
            &[],
            String::new(),
            &cache,
            false,
            None,
        );
        scanner.prepare_tray().unwrap();
        let mut found = FxHashMap::default();
        std::thread::scope(|s| {
            scanner.scan(s);
            for msg in rx {
                if let ScanMessage::Found(e) = msg {
                    found.insert(e.entry.path.value.clone(), e);
                }
            }
        });

        let link_entry =
            found.get(&link.to_string_lossy().to_string()).unwrap();
        assert_eq!(link_entry.entry.size.value.0, body.len() as i64);
        assert_eq!(
            link_entry.entry.inode.value,
            Some(crate::get_file_ref(&target).unwrap())
        );
        assert!(!found.contains_key(&broken.to_string_lossy().to_string()));
        let loop_entry =
            found.get(&loop_a.to_string_lossy().to_string()).unwrap();
        assert_eq!(loop_entry.entry.size.value.0, crate::types::METADATA_ERROR);
        assert_eq!(loop_entry.btime, None);
        assert_eq!(loop_entry.entry.inode.value, None);
    }
}
