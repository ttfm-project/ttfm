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

use crate::db::{Col, Store, TargetTable, Tbl};
// use crate::db::{identifier, DuckDbFunc, Pronoun::*};
use crate::db::ColumnDef;
use crate::indexing::ScanEntry;
use crate::tag::TagRegistry;
use crate::types::{Bitical, Biticals, ItemId};
// use crate::types::Origin;
use crate::util::{self, ExecuteSql, IdenExt, SelectExt};
// use crate::util::ParquetExt;
use anyhow::{Context, Result};
use duckdb::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rustc_hash::FxHashMap;
use sea_query::{Expr, PostgresQueryBuilder, Query, Table};
// use sea_query::{ExprTrait, Func};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::diff;
use super::merge::{self, RemovedStates};
// use super::merge::MergeQueryParts;
use super::scan;
use super::triage;

// ========================================================
// Shared Data Structures
// ========================================================

pub struct TaggingResult {
    pub entity_row: DynamicRow,
    pub location_row: DynamicRow,
    pub tags: Vec<TagRow>,
    pub location_tags: Vec<TagRow>,
    pub scan_hash: ScanHash,
    pub basename_scan_hash: ScanHash,
    pub btime: Option<i64>,
    pub is_itemfile: bool,
}

struct ItemfileScan {
    accessible_dirs: Vec<PathBuf>,
    found_ids: Vec<i64>,
    to_process: Vec<(ItemId, PathBuf)>,
    max_id: Option<i64>,
}

struct ItemfileDbRow {
    path: String,
    size: i64,
    mtime: i64,
    file_id: Option<String>,
    btime: Option<i64>,
}

pub struct DynamicRow {
    pub id: i64,
    pub values: Biticals,
}

#[derive(Debug, PartialEq)]
pub struct TagRow {
    pub item_id: i64,
    pub tag_type: String,
    pub value: Bitical,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexSummary {
    pub indexed: usize,
    pub removed_tagged: usize,
    pub inherited_by_path: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexProgress {
    Scanning { count: usize },
    Diffing,
    Extracting { current: usize, total: usize },
    Merging,
}

// ========================================================
// Main Indexer (The Orchestrator)
// ========================================================

pub struct Indexer<'a> {
    pub(crate) store: &'a Store,
    pub(crate) registry: &'a TagRegistry,
    known: KnownChanges,
}

/// What an edit did itself, which a scan alone cannot tell.
#[derive(Default)]
pub(crate) struct KnownChanges {
    /// Files that were created rather than saved again.
    pub(crate) created: Vec<String>,
    pub(crate) removed: RemovedStates,
}

fn normalize_roots<P: AsRef<Path>>(
    roots: &[P],
    gone: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut abs: Vec<PathBuf> = roots
        .iter()
        .map(|r| r.as_ref().canonicalize())
        .collect::<std::io::Result<_>>()?;
    abs.extend(gone.iter().cloned());
    Ok(top_level(abs))
}

pub(crate) fn top_level<P: AsRef<Path>>(mut paths: Vec<P>) -> Vec<P> {
    paths.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let mut tops: Vec<P> = Vec::new();
    for p in paths {
        if !tops.last().is_some_and(|t| p.as_ref().starts_with(t)) {
            tops.push(p);
        }
    }
    tops
}

impl<'a> Indexer<'a> {
    pub fn new(store: &'a Store, registry: &'a TagRegistry) -> Self {
        Self {
            store,
            registry,
            known: KnownChanges::default(),
        }
    }

    pub(crate) fn after_edit(mut self, known: KnownChanges) -> Self {
        self.known = known;
        self
    }

    /// インデックス作成の全体ワークフローを実行します。
    pub fn run<P>(
        &self,
        roots: &[P],
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        dry_run: bool,
    ) -> Result<usize>
    where
        P: AsRef<Path>,
    {
        Ok(self.run_with_summary(roots, on_progress, dry_run)?.indexed)
    }

    /// インデックス作成を実行し、退避・引き継ぎ件数を含む結果を返します。
    pub fn run_with_summary<P>(
        &self,
        roots: &[P],
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        dry_run: bool,
    ) -> Result<IndexSummary>
    where
        P: AsRef<Path>,
    {
        self.run_with_gone_and_itemfiles_summary(
            roots,
            &[],
            true,
            on_progress,
            dry_run,
        )
    }

    #[cfg(test)]
    pub(crate) fn run_with_gone<P>(
        &self,
        roots: &[P],
        gone: &[PathBuf],
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        dry_run: bool,
    ) -> Result<usize>
    where
        P: AsRef<Path>,
    {
        self.run_with_gone_and_itemfiles(
            roots,
            gone,
            true,
            on_progress,
            dry_run,
        )
    }

    pub(crate) fn sync_itemfiles(&self) -> Result<usize> {
        self.run_with_gone_and_itemfiles::<&Path>(&[], &[], true, None, false)
    }

    pub(crate) fn run_with_gone_and_itemfiles<P>(
        &self,
        roots: &[P],
        gone: &[PathBuf],
        sync_itemfiles: bool,
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        dry_run: bool,
    ) -> Result<usize>
    where
        P: AsRef<Path>,
    {
        Ok(self
            .run_with_gone_and_itemfiles_summary(
                roots,
                gone,
                sync_itemfiles,
                on_progress,
                dry_run,
            )?
            .indexed)
    }

    pub(crate) fn run_with_gone_and_itemfiles_summary<P>(
        &self,
        roots: &[P],
        gone: &[PathBuf],
        sync_itemfiles: bool,
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        dry_run: bool,
    ) -> Result<IndexSummary>
    where
        P: AsRef<Path>,
    {
        let roots = normalize_roots(roots, gone)?;
        if roots.is_empty() && !sync_itemfiles {
            return Ok(IndexSummary::default());
        }

        let villas = self.store.try_villa_paths()?;
        let self_villa_name = self.store.villa_dir_name();
        // 既存のハッシュをロード
        let cache = self.load_metadata_cache()?;

        // 1. Scan Phase
        let count = scan::run_scan(
            &self.store.conn,
            &self.store.db_dir,
            &self.store.itemfile_dir(),
            &villas,
            &self_villa_name,
            &self.store.temp_scan_path(),
            &self.store.temp_live_path(),
            &roots,
            &cache,
            on_progress,
            dry_run,
        )?;
        let itemfile_scan = if sync_itemfiles {
            self.scan_itemfiles(&villas)?
        } else {
            ItemfileScan {
                accessible_dirs: Vec::new(),
                found_ids: Vec::new(),
                to_process: Vec::new(),
                max_id: None,
            }
        };

        if dry_run {
            return Ok(IndexSummary {
                indexed: count + itemfile_scan.found_ids.len(),
                ..Default::default()
            });
        }

        crate::search::clear_cache(&self.store.db_dir);

        // 2. Diff Phase
        if let Some(on_p) = on_progress {
            on_p(IndexProgress::Diffing);
        }
        let diff = diff::run_diff(
            &self.store.conn,
            &self.store,
            &roots,
            &itemfile_scan.found_ids,
            &itemfile_scan.accessible_dirs,
            &self.known.created,
        )?;

        // 3. Triage Phase
        let existing_modified_ids: Vec<ItemId> = diff
            .to_process
            .iter()
            .filter_map(|(id, _)| *id)
            .chain(itemfile_scan.to_process.iter().map(|(id, _)| *id))
            .collect();
        let (mut results, dir_changed_results) = triage::run_triage(
            &self.store,
            self.registry,
            diff.to_process,
            diff.dir_changed,
            itemfile_scan.max_id,
            on_progress,
        )?;
        if !itemfile_scan.to_process.is_empty() {
            let user_typed_ids =
                triage::load_user_itemfile_type_ids(&self.store)?;
            let triager = triage::ItemTriager::new(self.registry);
            results.extend(
                triager.triage_itemfiles(
                    itemfile_scan.to_process,
                    &user_typed_ids,
                )?,
            );
        }

        // 4. Merge Phase
        if let Some(on_p) = on_progress {
            on_p(IndexProgress::Merging);
        }
        // 変更された型を事前に収集
        let has_changes = !results.is_empty()
            || !dir_changed_results.is_empty()
            || !diff.deleted_ids.is_empty()
            || !gone.is_empty();
        let mut modified_types: rustc_hash::FxHashSet<String> =
            rustc_hash::FxHashSet::default();
        if !dir_changed_results.is_empty() {
            for s in ["path", "filename", "parentdir", "extension"] {
                modified_types.insert(s.to_string());
            }
        }
        for r in results.iter().chain(dir_changed_results.iter()) {
            for t in &r.tags {
                if !matches!(t.tag_type.as_str(), "size" | "mtime") {
                    modified_types.insert(t.tag_type.clone());
                }
            }
            for t in &r.location_tags {
                modified_types.insert(t.tag_type.clone());
            }
        }
        let mut old_type_ids = diff.deleted_ids.clone();
        old_type_ids.extend(existing_modified_ids);
        if !old_type_ids.is_empty() {
            let prev_types = crate::edit::write::collect_types_for_items(
                &self.store.conn,
                &self.store,
                self.registry,
                &old_type_ids,
            )?;
            modified_types.extend(prev_types);
        }
        if !gone.is_empty() {
            modified_types.extend(self.registry.location_tag_types());
        }

        let inherited_by_path = diff.inherited_by_path;
        let merge_outcome = merge::run_merge(
            &self.store.conn,
            self.registry,
            &self.store,
            results,
            dir_changed_results,
            diff.deleted_ids,
            &self.known.removed,
            &self.store.temp_scan_path(),
            &self.store.temp_live_path(),
            &roots,
            |_data| Ok(()),
        )?;
        let location_changed_ids = merge_outcome.modified_item_ids;

        if !self.store.is_indexed() {
            crate::db::tags::generate_tags_hive_partitioned(
                &self.store,
                &self.store.conn,
                self.registry,
            )?;
        } else if has_changes {
            if !location_changed_ids.is_empty() {
                for s in self.registry.location_tag_types() {
                    modified_types.insert(s);
                }
            }
            if !modified_types.is_empty() {
                let types_vec: Vec<&str> =
                    modified_types.iter().map(|s| s.as_str()).collect();
                crate::db::tags::update_tags_partitions(
                    &self.store,
                    &self.store.conn,
                    self.registry,
                    &types_vec,
                )?;
            }
        }

        let complete_path = self.store.complete_path();
        if !complete_path.exists() {
            std::fs::File::create(&complete_path)?;
        }

        Ok(IndexSummary {
            indexed: count + itemfile_scan.found_ids.len(),
            removed_tagged: merge_outcome.removed_tagged,
            inherited_by_path,
        })
    }

    fn scan_itemfiles(&self, villas: &[PathBuf]) -> Result<ItemfileScan> {
        use crate::util::SafeMetadata;
        use path_slash::PathExt as _;

        let home_if = self.store.itemfile_dir();
        let db_hash = self.store.db_created_hash()?;
        let scanned = crate::itemfile::scan_accessible_itemfiles(
            &home_if, villas, &db_hash,
        )?;
        for (villa, gen_hash) in &scanned.stale_generations {
            eprintln!(
                "Warning: stale Villa generation '{}' found in '{}'; \
                 run `ttfm clear --all {}` to remove it.",
                gen_hash,
                villa.display(),
                gen_hash
            );
        }
        for bad in &scanned.invalid_dirs {
            eprintln!(
                "Warning: skipping invalid itemfile directory {:?}; \
                 expected a single regular file.",
                bad
            );
        }
        let mut accessible_dirs = scanned.accessible_dirs;
        let home_canon = home_if.canonicalize().unwrap_or(home_if.clone());
        if !accessible_dirs.contains(&home_if)
            && !accessible_dirs.contains(&home_canon)
        {
            accessible_dirs.push(home_canon);
        }

        let disk_items = scanned.items;
        let db_state = self.load_itemfile_db_state()?;
        let live_locs = self.load_live_location_paths()?;

        let mut seen_ids: FxHashMap<i64, PathBuf> = FxHashMap::default();
        let mut found_ids = Vec::with_capacity(disk_items.len());
        let mut to_process = Vec::new();
        let mut max_id = None::<i64>;

        for (id, path) in disk_items {
            max_id = Some(max_id.map_or(id, |m| m.max(id)));
            if let Some(prev) = seen_ids.get(&id) {
                eprintln!(
                    "Warning: duplicate itemfile id {id} at {:?} \
                     (already seen at {:?}); skipping",
                    path, prev
                );
                continue;
            }
            if Self::has_live_regular_file_conflict(&live_locs, id) {
                eprintln!(
                    "Warning: itemfile {:?} collides with live regular file \
                     for item_id {id}; skipping",
                    path
                );
                continue;
            }
            seen_ids.insert(id, path.clone());
            found_ids.push(id);
            let meta = match std::fs::metadata(&path) {
                Ok(m) => SafeMetadata::new(&m),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => SafeMetadata::recovered(),
            };
            let path_str = path.to_slash_lossy().to_string();
            let size = meta.len();
            let mtime = meta.modified();
            let file_id =
                crate::get_file_ref(&path).ok().map(|f| f.to_string());
            let btime = meta.btime();
            let unchanged = db_state.get(&id).is_some_and(|st| {
                st.path == path_str
                    && st.size == size
                    && st.mtime == mtime
                    && st.file_id == file_id
                    && st.btime == btime
            });
            if !unchanged {
                to_process.push((ItemId::Stored(id), path));
            }
        }

        Ok(ItemfileScan {
            accessible_dirs,
            found_ids,
            to_process,
            max_id,
        })
    }

    fn load_live_location_paths(&self) -> Result<FxHashMap<i64, Vec<String>>> {
        let locs_path = self.store.path_for_target(TargetTable::Locations);
        if !locs_path.exists() {
            return Ok(FxHashMap::default());
        }
        let sql = Query::select()
            .columns([Col::ItemId, Col::Path])
            .from_subquery(
                util::parquet_query(&locs_path.to_string_lossy()),
                Tbl::Locations,
            )
            .to_string(PostgresQueryBuilder);
        let mut stmt = self.store.conn.prepare(&sql)?;
        let mut map: FxHashMap<i64, Vec<String>> = FxHashMap::default();
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, p) = row?;
            map.entry(id).or_default().push(p);
        }
        Ok(map)
    }

    fn has_live_regular_file_conflict(
        live_locs: &FxHashMap<i64, Vec<String>>,
        id: i64,
    ) -> bool {
        let Some(paths) = live_locs.get(&id) else {
            return false;
        };
        paths.iter().any(|p| {
            std::fs::symlink_metadata(std::path::Path::new(p))
                .map(|m| !m.file_type().is_symlink())
                .unwrap_or(false)
        })
    }

    fn load_itemfile_db_state(&self) -> Result<FxHashMap<i64, ItemfileDbRow>> {
        let fr_path = self.store.path_for_target(TargetTable::FileReferences);
        let bt_path = self.store.path_for_target(TargetTable::BaseTags);
        if !fr_path.exists() || !bt_path.exists() {
            return Ok(FxHashMap::default());
        }

        let sql = Query::select()
            .column((Tbl::FileReferences, Col::ItemId))
            .column((Tbl::BaseTags, Col::LabelStr))
            .column((Tbl::FileReferences, Col::Size))
            .column((Tbl::FileReferences, Col::Mtime))
            .expr(
                Expr::col((Tbl::FileReferences, Col::FileId))
                    .cast_as(crate::db::BiticalType::String),
            )
            .column((Tbl::FileReferences, Col::Btime))
            .from_subquery(
                util::parquet_query(&fr_path.to_string_lossy()),
                Tbl::FileReferences,
            )
            .join_subquery(
                sea_query::JoinType::InnerJoin,
                util::parquet_query(&bt_path.to_string_lossy()),
                Tbl::BaseTags,
                Expr::col((Tbl::FileReferences, Col::ItemId))
                    .equals((Tbl::BaseTags, Col::ItemId)),
            )
            .and_where(Expr::col((Tbl::BaseTags, Col::Type)).eq("itemfile"))
            .to_string(PostgresQueryBuilder);

        let mut stmt = self.store.conn.prepare(&sql)?;
        let mut map = FxHashMap::default();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })?;
        for row in rows {
            let (id, opt_p, size, mtime, file_id, btime) = row?;
            if let Some(path) = opt_p {
                map.insert(
                    id,
                    ItemfileDbRow {
                        path,
                        size,
                        mtime,
                        file_id,
                        btime,
                    },
                );
            }
        }
        Ok(map)
    }

    pub fn run_single<P>(
        &self,
        root: P,
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        dry_run: bool,
    ) -> Result<usize>
    where
        P: AsRef<Path>,
    {
        self.run(&[root], on_progress, dry_run)
    }

    /// 既存のインデックスから変更検知用のメタデータ・キャッシュをロードします。
    pub fn load_metadata_cache(&self) -> Result<FxHashMap<ScanHash, ItemId>> {
        let locs_path = self.store.path_for_target(TargetTable::Locations);
        if !locs_path.exists() {
            return Ok(FxHashMap::default());
        }

        let locs_str = locs_path.to_string_lossy();

        // item_id と scan_hash カラムを取得
        let sql = Query::select()
            .column(Col::ItemId)
            .column(Col::ScanHash)
            .from_subquery(util::parquet_query(&locs_str), Tbl::Locations)
            .to_string(PostgresQueryBuilder);

        let mut stmt = self
            .store
            .conn
            .prepare(&sql)
            .context("Failed to prepare cache load query")?;

        // カラムが存在しない初回の実行などに対応するため、安全にハンドル
        let rows = match stmt.query_map([], |row| {
            Ok((row.get::<_, ItemId>(0)?, row.get::<_, ScanHash>(1)?))
        }) {
            Ok(r) => r,
            Err(_) => return Ok(FxHashMap::default()),
        };

        let mut cache = FxHashMap::default();
        for res in rows {
            if let Ok((id, h)) = res {
                cache.insert(h, id);
            }
        }

        Ok(cache)
    }

    pub(crate) fn indexed_paths<P: AsRef<Path>>(
        &self,
        paths: &[P],
    ) -> Result<HashSet<PathBuf>> {
        use path_slash::PathExt as _;
        let by_key: HashMap<String, &Path> = paths
            .iter()
            .map(|p| (p.as_ref().to_slash_lossy().to_string(), p.as_ref()))
            .collect();
        if by_key.is_empty() {
            return Ok(HashSet::new());
        }
        let locations = self.store.path_for_target(TargetTable::Locations);
        let sql = Query::select()
            .column(Col::Path)
            .from_subquery(
                util::parquet_query(&locations.to_string_lossy()),
                Tbl::Locations,
            )
            .and_where(Expr::col(Col::Path).is_in(by_key.keys().cloned()))
            .to_string(PostgresQueryBuilder);
        let mut stmt = self.store.conn.prepare(&sql)?;
        let mut indexed = HashSet::new();
        for key in stmt.query_map([], |r| r.get::<_, String>(0))? {
            if let Some(p) = by_key.get(&key?) {
                indexed.insert(p.to_path_buf());
            }
        }
        Ok(indexed)
    }

    /// データベーステーブルとビューの初期化を行います。
    pub fn initialize_tables(&self) -> Result<()> {
        let all_cols = self.registry.get_all_columns();
        use strum::IntoEnumIterator;

        for target in TargetTable::iter() {
            let path = self.store.path_for_target(target);
            self.ensure_empty_parquet_if_missing(&path, target, &all_cols)?;
            if matches!(
                target,
                TargetTable::FileReferences | TargetTable::RemovedFiles
            ) {
                self.ensure_btime_column(&path)?;
            }
        }

        let reader = crate::query::lens_reader::Reader::build(
            self.registry,
            crate::db::Tbl::_OneView,
        );
        crate::oneview::OneView::recreate(
            &self.store.conn,
            self.registry,
            &all_cols,
            reader,
            &self.store.db_dir,
        )?;

        self.ensure_data_types()?;
        // self.update_system_items(None)?;
        Ok(())
    }

    /// `data_types` テーブルに初期データを投入します。
    fn ensure_data_types(&self) -> Result<()> {
        let path = self.store.path_for_target(TargetTable::DataTypes);
        if !path.exists() {
            // initialize_tables で空ファイルは作られているはずだが、念のため
            return Ok(());
        }

        // すでにデータがあるかチェック
        let count_sql = Query::select()
            .expr(Expr::cust("COUNT(*)"))
            .from_subquery(
                util::parquet_query(&path.to_string_lossy()),
                Tbl::DataTypes,
            )
            .to_string(PostgresQueryBuilder);

        let count: i64 = self
            .store
            .conn
            .query_row(&count_sql, [], |r| r.get(0))
            .unwrap_or(0);

        if count > 0 {
            return Ok(());
        }

        // デフォルトのデータ型定義を挿入
        use crate::db::BiticalType;
        let defaults = vec![
            ("size", BiticalType::Integer),
            ("mtime", BiticalType::Integer),
            ("rank", BiticalType::Integer),
            ("name", BiticalType::String),
            ("kind", BiticalType::String),
            ("definition", BiticalType::String),
            // 将来的にはここで標準タグも追加
            ("filename", BiticalType::String),
            ("extension", BiticalType::String),
            ("path", BiticalType::String),
            ("parent_dir", BiticalType::String),
        ];

        let mut insert = Query::insert();
        insert
            .into_table(Tbl::DataTypes)
            .columns([Col::Type, Col::DataType]);

        for (key, type_) in defaults {
            insert.values_panic([key.into(), (type_ as i32).into()]);
        }

        util::parquet_query(&path.to_string_lossy())
            .create_table_as(&self.store.conn, Tbl::DataTypes)?;

        // Append (though table is empty/newly created, we use insert)
        insert.execute(&self.store.conn)?;

        Tbl::DataTypes.write_parquet(&self.store.conn, &path)?;
        Tbl::DataTypes.drop_table(&self.store.conn)?;

        Ok(())
    }

    fn ensure_btime_column(&self, path: &Path) -> Result<()> {
        use crate::util::ParquetExt;
        let inner = util::parquet_query(&path.to_string_lossy())
            .to_string(PostgresQueryBuilder);
        let desc_sql = format!("DESCRIBE {inner}");
        let mut stmt = self.store.conn.prepare(&desc_sql)?;
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        if cols.iter().any(|c| c == "btime") {
            return Ok(());
        }
        Query::select()
            .column(sea_query::Asterisk)
            .expr_as(util::null_as(crate::db::BiticalType::Integer), Col::Btime)
            .from_subquery(
                util::parquet_query(&path.to_string_lossy()),
                Tbl::Master,
            )
            .to_owned()
            .save_parquet(&self.store.conn, path)
    }

    fn ensure_empty_parquet_if_missing(
        &self,
        path: &Path,
        target: TargetTable,
        columns: &[ColumnDef],
    ) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        let table = Tbl::Master;
        crate::db::Schema::build_table(target, table, columns)
            .execute(&self.store.conn)?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        table.write_parquet(&self.store.conn, path)?;
        Table::drop().table(table).execute(&self.store.conn).ok();
        Ok(())
    }

    //     /// システム定義アイテム（拡張子、タグ型など）をデータベースに登録・更新します。
    //     pub fn update_system_items(
    //         &self,
    //         data_candidates: Option<sea_query::SelectStatement>,
    //     ) -> Result<()> {
    //         let items_path =
    //             self.store.path_for_target(TargetTable::ItemReferences);
    //         let system_tags_path =
    //             self.store.path_for_target(TargetTable::SystemTags);
    //         let items_str = items_path.to_string_lossy();
    //
    //         let mut all_candidates =
    //             MergeQueryParts::registry_variants(self.registry);
    //         if let Some(data) = data_candidates {
    //             all_candidates.union(sea_query::UnionType::Distinct, data);
    //         }
    //
    //         MergeQueryParts::filter_new(all_candidates, &items_str)
    //             .create_temp_table_as(&self.store.conn, Tbl::Item)?;
    //
    //         if self.count_table(Tbl::Item)? == 0 {
    //             Tbl::Item.drop_table(&self.store.conn)?;
    //             return Ok(());
    //         }
    //
    //         let start_id = identifier::next(&self.store, Origin::Builtin, 1)?[0];
    //         let tmp_items = items_path.with_extension("parquet.tmp");
    //         let tmp_stags = system_tags_path.with_extension("parquet.tmp");
    //
    //         MergeQueryParts::assign_ids(start_id)
    //             .create_temp_table_as(&self.store.conn, Tbl::IdItem)?;
    //
    //         // query_union.union(sea_query::UnionType::All, ...);
    //
    //         let mut lhs = Query::select();
    //         lhs.columns(Col::item_references_columns()).from_function(
    //             Func::cust(DuckDbFunc::ReadParquet)
    //                 .arg(Expr::val(items_str.to_string())),
    //             Diff,
    //         );
    //
    //         let mut query_union = lhs;
    //         query_union.union(
    //             sea_query::UnionType::All,
    //             Query::select()
    //                 .columns(Col::item_references_columns())
    //                 .from(Tbl::IdItem)
    //                 .to_owned(),
    //         );
    //         query_union.order_by(Col::ItemId, sea_query::Order::Asc);
    //         query_union.save_parquet(&self.store.conn, &tmp_items)?;
    //         // UNION ALL BY NAME を使用して、既存のタグと新しいメタデータ/ラベルを統合します。
    //         let p1 = Query::select()
    //             .column(sea_query::Asterisk)
    //             .from_subquery(
    //                 crate::util::parquet_query(&system_tags_path.to_string_lossy()),
    //                 Tbl::SystemTags,
    //             )
    //             .to_owned();
    //
    //         // 共通のメタデータタグ (kind)
    //         let p2 = Query::select()
    //             .column(Col::ItemId)
    //             .expr_as(Expr::val("type"), Col::Type)
    //             .expr_as(
    //                 Expr::case(
    //                     Expr::col(Col::ItemKind).eq("tag"),
    //                     Expr::col(Col::Type),
    //                 )
    //                 .finally(Expr::col(Col::ItemKind))
    //                 .cast_as(crate::db::BiticalType::String),
    //                 Col::LabelStr,
    //             )
    //             .from(Tbl::IdItem)
    //             .to_owned();
    //
    //         // 型付きタグのラベル部分
    //         let p3 = Query::select()
    //             .column(Col::ItemId)
    //             .expr_as(Expr::val("label"), Col::Type)
    //             .expr_as(
    //                 Expr::col(Col::Label).cast_as(crate::db::BiticalType::String),
    //                 Col::LabelStr,
    //             )
    //             .from(Tbl::IdItem)
    //             .and_where(Expr::col(Col::ItemKind).eq("tag"))
    //             .to_owned();
    //
    //         let ordered_sql = Self::build_ordered_system_tags_sql(
    //             &p1.to_string(PostgresQueryBuilder),
    //             &p2.to_string(PostgresQueryBuilder),
    //             &p3.to_string(PostgresQueryBuilder),
    //         );
    //
    //         self.store.conn.execute(
    //             &format!(
    //                 "COPY ({}) TO '{}' (FORMAT PARQUET)",
    //                 ordered_sql,
    //                 tmp_stags.to_string_lossy()
    //             ),
    //             [],
    //         )?;
    //
    //         self.finalize_updates(
    //             &items_path,
    //             &system_tags_path,
    //             &tmp_items,
    //             &tmp_stags,
    //         )
    //     }
    //
    //     // --- Shared Helpers ---
    //
    //     /// テーブルのレコード数を取得します（共有ロジック）。
    //     pub(crate) fn count_table(
    //         &self,
    //         table: impl sea_query::Iden + Clone + 'static,
    //     ) -> Result<i64> {
    //         let sql = Query::select()
    //             .expr(Expr::cust("COUNT(*)"))
    //             .from(table)
    //             .to_string(PostgresQueryBuilder);
    //         self.store
    //             .conn
    //             .query_row(&sql, [], |r| r.get(0))
    //             .map_err(Into::into)
    //     }
    //
    //     fn finalize_updates(
    //         &self,
    //         items_path: &Path,
    //         stags_path: &Path,
    //         tmp_items: &Path,
    //         tmp_stags: &Path,
    //     ) -> Result<()> {
    //         std::fs::rename(tmp_items, items_path)?;
    //         std::fs::rename(tmp_stags, stags_path)?;
    //         Tbl::Item.drop_table(&self.store.conn)?;
    //         Tbl::IdItem.drop_table(&self.store.conn)?;
    //         Ok(())
    //     }
    //
    //     /// システムタグ更新用のソート済みUNIONクエリを構築します。
    //     fn build_ordered_system_tags_sql(
    //         p1_sql: &str,
    //         p2_sql: &str,
    //         p3_sql: &str,
    //     ) -> String {
    //         let union_sql = format!(
    //             "{} UNION ALL BY NAME {} UNION ALL BY NAME {}",
    //             p1_sql, p2_sql, p3_sql
    //         );
    //         format!(
    //             "SELECT * FROM ({}) ORDER BY type ASC, label_int ASC, label_str ASC, item_id ASC",
    //             union_sql
    //         )
    //     }
}

/// スキャン時の高速フィルタリングに使用するメタデータハッシュ。
/// データベース(BIGINT)との互換性のために内部で i64 を保持します。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScanHash(pub i64);

impl ScanHash {
    /// u64 のハッシュ値をデータベース保存用の i64 に変換します。
    pub fn from_u64(v: u64) -> Self {
        Self(v as i64)
    }
}

// DuckDB 連携用実装
impl FromSql for ScanHash {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        i64::column_result(value).map(ScanHash)
    }
}

impl ToSql for ScanHash {
    fn to_sql(&self) -> duckdb::Result<ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

/// 一時的なスキャン結果テーブル（Tbl::Scan）の 1 行を表す構造体。
/// `ScanEntry` の情報に、高速比較用のハッシュ値を付加したものです。
pub struct TempScanEntry {
    pub entry: ScanEntry,
    pub hash: ScanHash,
    pub basename_hash: ScanHash,
    pub is_dir: bool,
    pub btime: Option<i64>,
}

impl TempScanEntry {
    /// データベース書き込み用のパラメータリスト（ハッシュ込み）を返します。
    pub fn params(&self) -> Vec<&dyn duckdb::ToSql> {
        let mut p = self.entry.as_params();
        p.push(&self.hash);
        p.push(&self.basename_hash);
        p.push(&self.is_dir);
        p.push(&self.btime);
        p
    }

    /// Tbl::Scan テーブル作成用のカラム構成リストを取得します。
    pub fn columns_with_type() -> Vec<(sea_query::DynIden, sea_query::DynIden)>
    {
        use crate::db::{BiticalType, Col};
        use sea_query::IntoIden;

        let mut cols = ScanEntry::columns_with_type();
        cols.push((
            Col::ScanHash.into_iden(),
            BiticalType::Integer.into_iden(),
        ));
        cols.push((
            Col::BasenameScanHash.into_iden(),
            BiticalType::Integer.into_iden(),
        ));
        cols.push((Col::IsDir.into_iden(), BiticalType::Boolean.into_iden()));
        cols.push((Col::Btime.into_iden(), BiticalType::Integer.into_iden()));
        cols
    }

    /// 指定されたオフセットから DuckDB の Row を読み込み、TempScanEntry を復元します。
    pub fn from_row_with_offset(
        row: &duckdb::Row,
        offset: usize,
        loader: &ScanEntryLoader,
    ) -> duckdb::Result<Self> {
        let entry = ScanEntry::from_row_with_offset(row, offset)?;
        let hash: ScanHash = row.get(offset + loader.hash_idx)?;
        let basename_hash: ScanHash =
            row.get(offset + loader.basename_hash_idx)?;
        let is_dir: bool = row.get(offset + loader.is_dir_idx)?;
        let btime: Option<i64> = row.get(offset + loader.btime_idx)?;
        Ok(Self {
            entry,
            hash,
            basename_hash,
            is_dir,
            btime,
        })
    }
}

/// `TempScanEntry` をデータベースの行から効率的に読み出すためのローダー。
pub struct ScanEntryLoader {
    hash_idx: usize,
    basename_hash_idx: usize,
    is_dir_idx: usize,
    btime_idx: usize,
}

impl Default for ScanEntryLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanEntryLoader {
    /// 新しいローダーを作成します。ハッシュのカラム位置を事前に計算します。
    pub fn new() -> Self {
        let hash_idx = ScanEntry::schema().len();
        Self {
            hash_idx,
            basename_hash_idx: hash_idx + 1,
            is_dir_idx: hash_idx + 2,
            btime_idx: hash_idx + 3,
        }
    }

    /// DuckDB の Row から `TempScanEntry` を高速に読み出します。
    pub fn load(&self, row: &duckdb::Row) -> duckdb::Result<TempScanEntry> {
        let entry = ScanEntry::from_row(row)?;
        let hash: ScanHash = row.get(self.hash_idx)?;
        let basename_hash: ScanHash = row.get(self.basename_hash_idx)?;
        let is_dir: bool = row.get(self.is_dir_idx)?;
        let btime: Option<i64> = row.get(self.btime_idx)?;
        Ok(TempScanEntry {
            entry,
            hash,
            basename_hash,
            is_dir,
            btime,
        })
    }
}

/// メタデータ（パス、更新日時、サイズ、file_id、作成日時）から ScanHash を計算します。
pub(crate) fn calc_scanhash(
    path: &str,
    mtime: i64,
    size: i64,
    file_id: Option<crate::types::FileRef>,
    btime: Option<i64>,
) -> ScanHash {
    use rustc_hash::FxHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = FxHasher::default();
    (
        path,
        mtime,
        size,
        file_id.unwrap_or_default().as_u64_pair(),
        btime,
    )
        .hash(&mut hasher);
    ScanHash(hasher.finish() as i64)
}

/// basename・mtime・size・inode から ScanHash を計算します。
/// ディレクトリを跨いだ移動では一致し、別 inode への分裂では一致しません。
pub(crate) fn calc_basename_scan_hash(
    path: &str,
    mtime: i64,
    size: i64,
    inode: Option<crate::types::FileRef>,
) -> ScanHash {
    use crate::types::PathComponents;
    use rustc_hash::FxHasher;
    use std::hash::{Hash, Hasher};
    let parts = PathComponents::decompose(Path::new(path));
    let base = parts
        .join()
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut hasher = FxHasher::default();
    let inode = inode.unwrap_or_default().as_u64_pair().1;
    (base.as_str(), mtime, size, inode).hash(&mut hasher);
    ScanHash(hasher.finish() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tag::TagRegistry;
    use tempfile::tempdir;

    #[test]
    fn normalize_roots_dedups_and_drops_nested() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let outer = base.join("outer");
        let inner = outer.join("inner");
        let other = base.join("other");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let got =
            normalize_roots(&[&outer, &inner, &outer, &other], &[]).unwrap();

        assert_eq!(got, vec![other.clone(), outer.clone()]);
    }

    #[test]
    fn normalize_roots_keeps_gone_paths_as_given() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let gone = base.join("gone");
        let got =
            normalize_roots::<&Path>(&[], &[gone.clone(), gone.join("x.txt")])
                .unwrap();
        assert_eq!(got, vec![gone]);
    }

    #[test]
    fn normalize_roots_rejects_a_missing_root() {
        let dir = tempdir().unwrap();
        assert!(normalize_roots(&[dir.path().join("missing")], &[]).is_err());
    }

    fn dictionary_count(store: &Store, label: &str) -> i64 {
        let sql = format!(
            "SELECT COUNT(*) FROM read_parquet('{}/**/*.parquet', hive_partitioning=true) WHERE label = '{}'",
            store.tags_dir().display(),
            label
        );
        store.conn.query_row(&sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn run_with_gone_drops_a_removed_link_from_the_tag_dictionary() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (x, y) = (base.join("x"), base.join("y"));
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir_all(&y).unwrap();
        std::fs::write(x.join("f.txt"), "f").unwrap();
        let link = y.join("glink.txt");
        std::fs::hard_link(x.join("f.txt"), &link).unwrap();
        let registry = TagRegistry::with_standard();
        let store = Store::open(base.join("db")).unwrap();
        let indexer = Indexer::new(&store, &registry);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&x], None, false).unwrap();
        indexer.run(&[&link], None, false).unwrap();
        assert!(dictionary_count(&store, "glink.txt") > 0);
        std::fs::remove_file(&link).unwrap();

        indexer
            .run_with_gone::<&Path>(&[], &[link], None, false)
            .unwrap();

        assert_eq!(dictionary_count(&store, "glink.txt"), 0);
    }

    #[test]
    fn run_with_gone_reflects_a_deleted_directory() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let r = base.join("r");
        std::fs::create_dir_all(&r).unwrap();
        std::fs::write(r.join("a.txt"), "a").unwrap();
        let registry = TagRegistry::with_standard();
        let store = Store::open(base.join("db")).unwrap();
        let indexer = Indexer::new(&store, &registry);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&r], None, false).unwrap();
        std::fs::remove_dir_all(&r).unwrap();

        indexer
            .run_with_gone::<&Path>(&[], &[r.clone()], None, false)
            .unwrap();

        let found = |q: &str| {
            crate::search::search_nowarn(
                &store,
                &registry,
                q,
                crate::SearchOptions::default(),
            )
            .unwrap()
            .results
            .len()
        };
        assert_eq!(found("filename:a.txt"), 0);
    }

    #[test]
    fn test_calc_scanhash() {
        use crate::types::FileRef;
        let f1 = Some(FileRef::from_u64_pair(1, 10));
        let f2 = Some(FileRef::from_u64_pair(1, 20));
        let h1 = calc_scanhash("test.txt", 100, 500, f1, Some(1000));
        let h2 = calc_scanhash("test.txt", 100, 500, f1, Some(1000));
        let h3 = calc_scanhash("test.txt", 101, 500, f1, Some(1000));
        let h4 = calc_scanhash("other.txt", 100, 500, f1, Some(1000));
        let h5 = calc_scanhash("test.txt", 100, 501, f1, Some(1000));
        let h6 = calc_scanhash("test.txt", 100, 500, f2, Some(1000));
        let h7 = calc_scanhash("test.txt", 100, 500, f1, Some(1001));
        let h8 = calc_scanhash("test.txt", 100, 500, f1, None);

        assert_eq!(h1, h2, "同じ入力なら同じハッシュになること");
        assert_ne!(h1, h3, "mtimeが変わればハッシュが変わること");
        assert_ne!(h1, h4, "pathが変わればハッシュが変わること");
        assert_ne!(h1, h5, "sizeが変わればハッシュが変わること");
        assert_ne!(h1, h6, "file_idが変わればハッシュが変わること");
        assert_ne!(h1, h7, "btimeが変わればハッシュが変わること");
        assert_ne!(h1, h8, "btimeの有無が変わればハッシュが変わること");
    }

    #[test]
    fn test_ensure_btime_column_migrates_legacy_parquet() -> Result<()> {
        let dir = tempdir()?;
        let store = Store::open(dir.path().join("db"))?;
        let registry = TagRegistry::with_standard();
        let indexer = Indexer::new(&store, &registry);
        let fr = store.path_for_target(TargetTable::FileReferences);
        store.conn.execute(
            &format!(
                "COPY (SELECT 1::BIGINT AS item_id, 0::BIGINT AS rank, \
                 gen_random_uuid() AS file_id, false AS is_dir, \
                 10::BIGINT AS size, 20::BIGINT AS mtime) \
                 TO '{}' (FORMAT PARQUET)",
                fr.to_string_lossy()
            ),
            [],
        )?;
        let rf = store.path_for_target(TargetTable::RemovedFiles);
        store.conn.execute(
            &format!(
                "COPY (SELECT 2::BIGINT AS item_id, 0::BIGINT AS rank, \
                 gen_random_uuid() AS file_id, 0::BIGINT AS scan_hash, \
                 0::BIGINT AS basename_scan_hash, '/a'::VARCHAR AS path, \
                 10::BIGINT AS size, 20::BIGINT AS mtime, false AS is_dir, \
                 30::BIGINT AS removed_file_at) TO '{}' (FORMAT PARQUET)",
                rf.to_string_lossy()
            ),
            [],
        )?;

        indexer.initialize_tables()?;
        for p in [&fr, &rf] {
            let btime: Option<i64> = store.conn.query_row(
                &format!(
                    "SELECT btime FROM read_parquet('{}') LIMIT 1",
                    p.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )?;
            assert_eq!(btime, None);
        }
        Ok(())
    }

    #[test]
    fn test_calc_basename_scan_hash() {
        use crate::types::FileRef;

        let inode_a = Some(FileRef::from_u64_pair(0, 1));
        let inode_b = Some(FileRef::from_u64_pair(0, 2));

        let h1 = calc_basename_scan_hash("/one/dir/a.txt", 100, 500, inode_a);
        let h2 =
            calc_basename_scan_hash("/another/dir/a.txt", 100, 500, inode_a);
        let h3 = calc_basename_scan_hash("/one/dir/a.txt", 101, 500, inode_a);
        let h4 = calc_basename_scan_hash("/one/dir/b.txt", 100, 500, inode_a);
        let h5 = calc_basename_scan_hash("/one/dir/a.txt", 100, 501, inode_a);
        let h6 = calc_basename_scan_hash("/one/dir/a.txt", 100, 500, inode_b);

        assert_eq!(
            h1, h2,
            "hash must not change when only the directory changes"
        );
        assert_ne!(h1, h3, "hash must change when mtime changes");
        assert_ne!(h1, h4, "hash must change when basename changes");
        assert_ne!(h1, h5, "hash must change when size changes");
        assert_ne!(h1, h6, "hash must change when inode changes");
    }

    #[test]
    fn test_load_metadata_cache_empty() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().to_path_buf();
        let registry = TagRegistry::with_standard();
        let store = Store::open(&db_dir).unwrap();
        let indexer = Indexer::new(&store, &registry);

        // まだファイルがない状態でのロード
        let cache = indexer.load_metadata_cache().unwrap();
        assert!(
            cache.is_empty(),
            "Cache should be empty when no files exist"
        );
    }

    #[test]
    fn test_load_metadata_cache_with_data() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().to_path_buf();
        let registry = TagRegistry::with_standard();
        let store = Store::open(&db_dir).unwrap();
        let indexer = Indexer::new(&store, &registry);

        // 1. テーブルを初期化
        indexer.initialize_tables().unwrap();

        // 2. ダミーデータを直接 locations に書き込む (scan_hash 込み)
        let hash_val = ScanHash(123456789);
        let item_id: ItemId = ItemId::from(1);
        let locs_path = store.path_for_target(TargetTable::Locations);

        store
            .conn
            .execute(
                "CREATE TABLE temp_locs AS SELECT ? as item_id, ? as scan_hash",
                [item_id.as_i64(), hash_val.0],
            )
            .unwrap();
        store
            .conn
            .execute(
                &format!(
                    "COPY temp_locs TO '{}' (FORMAT PARQUET)",
                    locs_path.to_string_lossy()
                ),
                [],
            )
            .unwrap();

        // 3. ロードして検証
        let cache = indexer.load_metadata_cache().unwrap();
        assert_eq!(cache.len(), 1);
        assert_eq!(
            *cache.get(&hash_val).unwrap(),
            item_id,
            "Cache should contain the correct item_id"
        );
    }

    #[test]
    fn test_initialize_tables() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().join(".ttfm/db");
        let registry = TagRegistry::with_standard();
        let store = Store::open(&db_dir).unwrap();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        assert!(db_dir.join("file_references.parquet").exists());
    }

    #[test]
    fn test_indexer_run_progress_routing() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().join(".ttfm/db");
        let registry = TagRegistry::with_standard();
        let store = Store::open(&db_dir).unwrap();
        let indexer = Indexer::new(&store, &registry);
        indexer.initialize_tables().unwrap();

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ev_clone = std::sync::Arc::clone(&events);
        let cb = move |p: IndexProgress| ev_clone.lock().unwrap().push(p);

        let count = indexer.run(&[dir.path()], Some(&cb), false).unwrap();
        assert_eq!(count, 2);
        let captured = events.lock().unwrap().clone();
        assert!(captured
            .iter()
            .any(|e| matches!(e, IndexProgress::Scanning { .. })));
    }

    #[test]
    fn test_sync_itemfiles_preserves_item_id_after_clear() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join(".ttfm");
        let if_dir = home.join("itemfile");
        std::fs::create_dir_all(&if_dir).unwrap();
        let reserved_id = crate::types::Origin::File.block_lo() + 5;
        let slot_dir = if_dir.join(reserved_id.to_string());
        std::fs::create_dir_all(&slot_dir).unwrap();
        let if_path = slot_dir.join("restored.txt");
        std::fs::write(&if_path, "itemfile body").unwrap();

        let files = base.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("new.txt"), "new").unwrap();

        let registry = TagRegistry::with_standard();
        let store = Store::open(home.join("db")).unwrap();
        let indexer = Indexer::new(&store, &registry);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&files], None, false).unwrap();

        let found_if = crate::search::search_nowarn(
            &store,
            &registry,
            "itemfile:*",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results;
        assert_eq!(found_if.len(), 1);
        assert_eq!(found_if[0].id, ItemId::Stored(reserved_id));

        let found_by_name = crate::search::search_nowarn(
            &store,
            &registry,
            "name:restored.txt",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results;
        assert_eq!(found_by_name.len(), 1);
        assert_eq!(found_by_name[0].id, ItemId::Stored(reserved_id));

        let found_new = crate::search::search_nowarn(
            &store,
            &registry,
            "filename:new.txt",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results;
        assert_eq!(found_new.len(), 1);
        assert_ne!(found_new[0].id, ItemId::Stored(reserved_id));
    }

    #[test]
    fn test_indexer_skips_duplicate_and_colliding_itemfiles_and_dry_run_count()
    {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join(".ttfm");
        let if_dir = home.join("itemfile");
        let custom_villa = base.join("villa1");
        std::fs::create_dir_all(&if_dir).unwrap();
        crate::config::Config::register_villa_path(
            &home.join("ttfm.toml"),
            &custom_villa,
        )
        .unwrap();

        let files = base.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("live.txt"), "live").unwrap();

        let registry = TagRegistry::with_standard();
        let store = Store::open(home.join("db")).unwrap();
        let db_hash = store.db_created_hash().unwrap();
        std::fs::create_dir_all(custom_villa.join(&db_hash).join("itemfile"))
            .unwrap();
        let indexer = Indexer::new(&store, &registry);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&files], None, false).unwrap();

        let live_id = crate::search::search_nowarn(
            &store,
            &registry,
            "filename:live.txt",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results[0]
            .id;

        // Place colliding itemfile with same id as live.txt, and duplicate valid itemfiles
        let valid_id = crate::types::Origin::File.block_lo() + 99;
        let collide_slot = if_dir.join(live_id.as_i64().to_string());
        let valid_slot = if_dir.join(valid_id.to_string());
        let dup_slot = custom_villa
            .join(&db_hash)
            .join(format!("itemfile/{valid_id}"));
        std::fs::create_dir_all(&collide_slot).unwrap();
        std::fs::create_dir_all(&valid_slot).unwrap();
        std::fs::create_dir_all(&dup_slot).unwrap();
        std::fs::write(collide_slot.join("live.txt"), "collide").unwrap();
        std::fs::write(valid_slot.join("v1.txt"), "v1").unwrap();
        std::fs::write(dup_slot.join("dup.txt"), "dup").unwrap();

        let dry_count = indexer.run(&[&files], None, true).unwrap();
        let real_count = indexer.run(&[&files], None, false).unwrap();
        assert_eq!(real_count, dry_count);

        // live.txt must still exist as a regular file, and only one valid itemfile loaded
        assert_eq!(
            crate::search::search_nowarn(
                &store,
                &registry,
                "filename:live.txt",
                crate::SearchOptions::default(),
            )
            .unwrap()
            .results
            .len(),
            1
        );
        let ifs = crate::search::search_nowarn(
            &store,
            &registry,
            "itemfile:*",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results;
        assert_eq!(ifs.len(), 1);
        assert_eq!(ifs[0].id, ItemId::Stored(valid_id));

        // Broken symlink in live_locs does not block legitimate itemfile
        #[cfg(unix)]
        {
            let broken_link = base.join("broken_link");
            std::os::unix::fs::symlink(
                base.join("nonexistent_target"),
                &broken_link,
            )
            .unwrap();
            let mut map = FxHashMap::default();
            map.insert(
                valid_id,
                vec![broken_link.to_string_lossy().to_string()],
            );
            assert!(!Indexer::has_live_regular_file_conflict(&map, valid_id));
        }
    }

    // #[test]
    // fn test_build_ordered_system_tags_sql() {
    //     let sql = Indexer::build_ordered_system_tags_sql(
    //         "SELECT * FROM system_tags",
    //         "SELECT * FROM p2",
    //         "SELECT * FROM p3",
    //     );
    //     assert!(
    //         sql.contains("UNION ALL BY NAME"),
    //         "Should contain UNION ALL BY NAME"
    //     );
    //     assert!(
    //         sql.contains(
    //             "ORDER BY type ASC, label_int ASC, label_str ASC, item_id ASC"
    //         ),
    //         "Should contain correct ORDER BY clause"
    //     );
    //     assert!(sql.starts_with("SELECT * FROM ("));
    //     assert!(sql.ends_with("ASC"));
    // }
}
