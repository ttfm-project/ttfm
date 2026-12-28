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

use super::append_to_target;
use super::indexer::{ScanEntryLoader, TempScanEntry};
use crate::db::{
    BiticalType, Col, DuckDbFunc, Pronoun, Store, TargetTable, Tbl,
};
use crate::types::ItemId;
use crate::util::{self, CustomExpr, IdenExt, ParquetExt, SelectExt};
use anyhow::Result;
use duckdb::Connection;
use path_slash::PathExt as _;
use sea_query::{
    CaseStatement, Condition, Expr, Func, Iden, IntoIden, JoinType, Order,
    PostgresQueryBuilder, Query, SelectStatement, SimpleExpr, UnionType,
};
use std::path::{Path, PathBuf};

// ========================================================
// Diff Phase Orchestrator
// ========================================================

pub(crate) fn run_diff(
    conn: &Connection,
    store: &Store,
    roots: &[PathBuf],
    found_itemfile_ids: &[i64],
    accessible_itemfile_dirs: &[PathBuf],
    created: &[String],
) -> Result<IndexDiff> {
    let scan_path = store.temp_scan_path();
    rediscover(conn, store, &scan_path)?;

    let auditor = DiffAuditor::new(store, &scan_path);
    if auditor.is_initial() {
        return Ok(IndexDiff {
            to_process: auditor.query_all_scanned().fetch_with_ids(conn)?,
            ..Default::default()
        });
    }

    if roots.is_empty() {
        let deleted_ids = auditor
            .query_deleted(roots, found_itemfile_ids, accessible_itemfile_dirs)
            .fetch_ids(conn)?;
        return Ok(IndexDiff {
            deleted_ids,
            ..Default::default()
        });
    }

    let result = auditor.run_two_stage(
        conn,
        roots,
        found_itemfile_ids,
        accessible_itemfile_dirs,
        created,
    );
    drop_temp_tables(conn);
    result
}

fn drop_temp_tables(conn: &Connection) {
    // 失敗しても接続終了時に消える一時テーブルの後始末
    for t in [
        Pronoun::MatchFr,
        Pronoun::Stage1,
        Pronoun::CandDel,
        Pronoun::Pairs,
    ] {
        let _ = t.drop_table(conn);
    }
}

fn btime_compatible(
    left_tbl: impl Iden + 'static,
    right_tbl: impl Iden + 'static,
) -> SimpleExpr {
    let l = Expr::col((left_tbl, Col::Btime));
    let r = Expr::col((right_tbl, Col::Btime));
    l.clone().is_null().or(r.clone().is_null()).or(l.eq(r))
}

fn rediscover_match_expr() -> SimpleExpr {
    let rf_bt = Expr::col((Tbl::RemovedFiles, Col::Btime));
    let sc_bt = Expr::col((Tbl::Scan, Col::Btime));
    let rf_low =
        CustomExpr::uuid_lower64(Expr::col((Tbl::RemovedFiles, Col::FileId)));
    let sc_low = CustomExpr::uuid_lower64(Expr::col((Tbl::Scan, Col::FileId)));

    let by_btime = rf_bt
        .clone()
        .is_not_null()
        .and(sc_bt.clone().is_not_null())
        .and(rf_low.eq(sc_low))
        .and(rf_bt.clone().eq(sc_bt.clone()))
        .and(
            Expr::col((Tbl::RemovedFiles, Col::IsDir))
                .eq(Expr::col((Tbl::Scan, Col::IsDir))),
        );

    let fallback = rf_bt
        .is_null()
        .or(sc_bt.is_null())
        .and(
            Expr::col((Tbl::RemovedFiles, Col::BasenameScanHash))
                .eq(Expr::col((Tbl::Scan, Col::BasenameScanHash))),
        )
        .and(Expr::col((Tbl::RemovedFiles, Col::BasenameScanHash)).ne(0i64));

    Expr::col((Tbl::Scan, Col::FileId))
        .is_not_null()
        .and(by_btime.or(fallback))
}

/// 走査した実体を区別する値。識別子を取得できないファイルはパスで区別する。
fn scanned_file_key(tbl: impl Iden + Copy + 'static) -> SimpleExpr {
    Func::cust(DuckDbFunc::Coalesce)
        .args([
            Expr::col((tbl, Col::FileId)).cast_as(BiticalType::String),
            Expr::col((tbl, Col::Path)).into(),
        ])
        .into()
}

fn partition_count(col: impl Iden + 'static) -> SimpleExpr {
    Expr::cust_with_exprs(
        "COUNT(*) OVER (PARTITION BY $1)",
        [Expr::col(col).into()],
    )
}

/// スキャン結果が removed_files と一致した場合、file_references へ復元し
/// removed_files から取り除く。btime がある場合は (inode下位64bit, btime,
/// is_dir) で照合し、片側でも NULL なら従来の basename_scan_hash に落ちる。
/// 1 対 1 制約と既存 file_references 非衝突により item_id 一意性を保つ。
fn rediscover(
    conn: &Connection,
    store: &Store,
    scan_path: &Path,
) -> Result<()> {
    let removed_path = store
        .path_for_target(TargetTable::RemovedFiles)
        .to_string_lossy()
        .into_owned();
    if removed_files_is_empty(conn, &removed_path)? {
        return Ok(());
    }

    let fr_path = store
        .path_for_target(TargetTable::FileReferences)
        .to_string_lossy()
        .into_owned();
    let fr_exists = Path::new(&fr_path).exists();
    let btime_out = Func::cust(DuckDbFunc::Coalesce).args([
        Expr::col((Tbl::Scan, Col::Btime)).into(),
        Expr::col((Tbl::RemovedFiles, Col::Btime)).into(),
    ]);

    let mut raw = Query::select()
        .distinct()
        .column((Tbl::RemovedFiles, Col::ItemId))
        .column((Tbl::RemovedFiles, Col::Rank))
        .column((Tbl::Scan, Col::FileId))
        .columns([
            (Tbl::RemovedFiles, Col::IsDir),
            (Tbl::RemovedFiles, Col::Size),
            (Tbl::RemovedFiles, Col::Mtime),
        ])
        .expr_as(btime_out, Col::Btime)
        .from_subquery(util::parquet_query(&removed_path), Tbl::RemovedFiles)
        .join_subquery(
            JoinType::InnerJoin,
            util::parquet_query(&scan_path.to_string_lossy()),
            Tbl::Scan,
            rediscover_match_expr(),
        )
        .to_owned();

    if fr_exists {
        let existing_ids = Query::select()
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&fr_path), Tbl::FileReferences)
            .to_owned();
        let colliding_scan = Query::select()
            .expr(Expr::val(1i64))
            .from_subquery(util::parquet_query(&fr_path), Tbl::FileReferences)
            .and_where(
                Expr::col((Tbl::FileReferences, Col::FileId))
                    .eq(Expr::col((Tbl::Scan, Col::FileId))),
            )
            .and_where(btime_compatible(Tbl::FileReferences, Tbl::Scan))
            .to_owned();
        raw.and_where(
            Expr::col((Tbl::RemovedFiles, Col::ItemId))
                .not_in_subquery(existing_ids),
        )
        .and_where(Expr::exists(colliding_scan).not());
    }

    let counted = Query::select()
        .column(sea_query::Asterisk)
        .expr_as(partition_count(Col::ItemId), Pronoun::L)
        .expr_as(partition_count(Col::FileId), Pronoun::R)
        .from_subquery(raw, Pronoun::Deduped)
        .to_owned();

    let hits = Query::select()
        .columns([
            Col::ItemId,
            Col::Rank,
            Col::FileId,
            Col::IsDir,
            Col::Size,
            Col::Mtime,
            Col::Btime,
        ])
        .from_subquery(counted, Pronoun::Pairs)
        .and_where(Expr::col(Pronoun::L).eq(1i64))
        .and_where(Expr::col(Pronoun::R).eq(1i64))
        .to_owned();

    // 一時テーブルが残っていても上書き前に掃除する（接続終了時にも自動破棄）
    let _ = Pronoun::Rediscover.drop_table(conn);
    hits.create_table_as(conn, Pronoun::Rediscover)?;
    let apply_res = apply_rediscover(conn, store, &removed_path);
    // 途中エラー時にも一時テーブルを確実に解放する
    let _ = Pronoun::Rediscover.drop_table(conn);
    apply_res
}

fn apply_rediscover(
    conn: &Connection,
    store: &Store,
    removed_path: &str,
) -> Result<()> {
    let hit_count = count_table(conn, Pronoun::Rediscover)?;
    if hit_count == 0 {
        return Ok(());
    }

    let to_insert = Query::select()
        .column(sea_query::Asterisk)
        .from(Pronoun::Rediscover)
        .to_owned();
    append_to_target(conn, store, TargetTable::FileReferences, to_insert)?;

    let restored = Query::select()
        .column(Col::ItemId)
        .from(Pronoun::Rediscover)
        .to_owned();
    Query::select()
        .column(sea_query::Asterisk)
        .from_subquery(util::parquet_query(removed_path), Tbl::RemovedFiles)
        .and_where(Expr::col(Col::ItemId).not_in_subquery(restored))
        .to_owned()
        .save_parquet(conn, &store.path_for_target(TargetTable::RemovedFiles))
}

/// Drops the items and the files that `pairs` has more than once.
fn one_to_one(pairs: SelectStatement) -> SelectStatement {
    let counted = Query::select()
        .column(sea_query::Asterisk)
        .expr_as(partition_count(Pronoun::Key), Pronoun::L)
        .expr_as(partition_count(Col::ItemId), Pronoun::R)
        .from_subquery(pairs, Pronoun::Deduped)
        .to_owned();
    Query::select()
        .column(Pronoun::Key)
        .column(Col::ItemId)
        .from_subquery(counted, Pronoun::Sub)
        .and_where(Expr::col(Pronoun::L).eq(1i64))
        .and_where(Expr::col(Pronoun::R).eq(1i64))
        .to_owned()
}

fn count_table(conn: &Connection, table: impl Iden + 'static) -> Result<i64> {
    let sql = Query::select()
        .expr(Expr::cust("COUNT(*)"))
        .from(table)
        .to_string(PostgresQueryBuilder);
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

fn removed_files_is_empty(
    conn: &Connection,
    removed_path: &str,
) -> Result<bool> {
    let sql = Query::select()
        .expr(Expr::cust("COUNT(*)"))
        .from_subquery(util::parquet_query(removed_path), Tbl::RemovedFiles)
        .to_string(PostgresQueryBuilder);
    let count: i64 = conn.query_row(&sql, [], |r| r.get(0))?;
    Ok(count == 0)
}

/// 指定された roots のいずれか（自身、またはその配下）に path が含まれるか判定する。
pub(crate) fn in_scope(col: Col, roots: &[PathBuf]) -> Condition {
    roots.iter().fold(Condition::any(), |cond, r| {
        let base = format!("{}/", r.to_slash_lossy());
        cond.add(Expr::col(col).eq(r.to_slash_lossy().to_string()))
            .add(SimpleExpr::from(
                Func::cust(DuckDbFunc::StartsWith)
                    .args([Expr::col(col).into(), Expr::val(base).into()]),
            ))
    })
}

fn scan_columns_from(tbl: impl Iden + Copy + 'static) -> Vec<(impl Iden, Col)> {
    TempScanEntry::columns_with_type()
        .into_iter()
        .map(|(c, _)| {
            let name = c.to_string();
            let col = Col::from_str(&name).expect("scan column must be Col");
            (tbl, col)
        })
        .collect()
}

fn btime_unchanged_expr() -> SimpleExpr {
    Expr::col((Pronoun::Stage1, Col::Btime)).binary(
        sea_query::BinOper::Custom("IS NOT DISTINCT FROM"),
        Expr::col((Pronoun::Stage1, Pronoun::Val)),
    )
}

// ========================================================
// 1. Diff Auditor
// ========================================================

pub(crate) struct DiffAuditor {
    scan: String,
    live: String,
    ents: String,
    locs: String,
    base_tags: String,
}

impl DiffAuditor {
    pub(crate) fn new(store: &Store, scan_path: &Path) -> Self {
        let path = |t| store.path_for_target(t).to_string_lossy().into_owned();
        Self {
            scan: scan_path.to_string_lossy().into_owned(),
            live: store.temp_live_path().to_string_lossy().into_owned(),
            ents: path(TargetTable::FileReferences),
            locs: path(TargetTable::Locations),
            base_tags: path(TargetTable::BaseTags),
        }
    }

    pub(crate) fn is_initial(&self) -> bool {
        !Path::new(&self.ents).exists()
    }

    /// 今回スキャンされた全データを取得（ID未定として扱う）
    pub(crate) fn query_all_scanned(&self) -> SelectStatement {
        Query::select()
            .expr_as(Expr::cust("NULL"), Col::ItemId)
            .columns(
                TempScanEntry::columns_with_type()
                    .into_iter()
                    .map(|(c, _)| c),
            )
            .from_subquery(util::parquet_query(&self.scan), Tbl::Scan)
            .to_owned()
    }

    fn absent_itemfile_ids(
        &self,
        accessible_itemfile_dirs: &[PathBuf],
    ) -> Option<SelectStatement> {
        if !Path::new(&self.base_tags).exists() {
            return None;
        }
        let mut q = Query::select();
        q.column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.base_tags), Tbl::BaseTags)
            .and_where(Expr::col(Col::Type).eq("itemfile"));
        if !accessible_itemfile_dirs.is_empty() {
            q.cond_where(
                in_scope(Col::LabelStr, accessible_itemfile_dirs).not(),
            );
        }
        Some(q)
    }

    fn build_matchable_fr(
        &self,
        conn: &Connection,
        found_itemfile_ids: &[i64],
        accessible_itemfile_dirs: &[PathBuf],
    ) -> Result<()> {
        let mut filtered = Query::select();
        filtered
            .expr(CustomExpr::distinct_on_pair(Col::FileId, Col::Btime))
            .from_subquery(util::parquet_query(&self.ents), Tbl::FileReferences)
            .order_by(Col::FileId, Order::Asc)
            .order_by_with_nulls(
                Col::Btime,
                Order::Asc,
                sea_query::NullOrdering::Last,
            )
            .order_by(Col::ItemId, Order::Asc);
        if !found_itemfile_ids.is_empty() {
            filtered.and_where(
                Expr::col(Col::ItemId).is_not_in(found_itemfile_ids.to_vec()),
            );
        }
        if let Some(absent) = self.absent_itemfile_ids(accessible_itemfile_dirs)
        {
            filtered.and_where(Expr::col(Col::ItemId).not_in_subquery(absent));
        }
        filtered.create_table_as(conn, Pronoun::MatchFr)?;
        Ok(())
    }

    fn build_stage1(&self, conn: &Connection) -> Result<()> {
        let exact_rank: SimpleExpr = CaseStatement::new()
            .case(
                Expr::col((Tbl::Scan, Col::Btime))
                    .eq(Expr::col((Pronoun::MatchFr, Col::Btime))),
                Expr::val(0i64),
            )
            .finally(Expr::val(1i64))
            .into();
        let mut q = Query::select();
        q.expr(Expr::cust_with_exprs(
            "DISTINCT ON ($1) $2",
            [
                Expr::col((Tbl::Scan, Col::Path)).into(),
                Expr::col((Pronoun::MatchFr, Col::ItemId)).into(),
            ],
        ))
        .columns(scan_columns_from(Tbl::Scan))
        .expr_as(Expr::col((Pronoun::MatchFr, Col::Btime)), Pronoun::Val)
        .from_subquery(util::parquet_query(&self.scan), Tbl::Scan)
        .join(
            JoinType::LeftJoin,
            Pronoun::MatchFr,
            Condition::all()
                .add(
                    Expr::col((Tbl::Scan, Col::FileId))
                        .eq(Expr::col((Pronoun::MatchFr, Col::FileId))),
                )
                .add(btime_compatible(Tbl::Scan, Pronoun::MatchFr)),
        )
        .order_by((Tbl::Scan, Col::Path), Order::Asc)
        .order_by_expr(exact_rank, Order::Asc)
        .order_by((Pronoun::MatchFr, Col::ItemId), Order::Asc);
        q.create_table_as(conn, Pronoun::Stage1)?;
        Ok(())
    }

    fn build_cand_del(
        &self,
        conn: &Connection,
        roots: &[PathBuf],
        found_itemfile_ids: &[i64],
        accessible_itemfile_dirs: &[PathBuf],
    ) -> Result<()> {
        let mut q = Query::select();
        q.column(Col::ItemId).from_subquery(
            util::parquet_query(&self.ents),
            Tbl::FileReferences,
        );

        let live_q = Query::select()
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.live), Tbl::Live)
            .to_owned();
        q.union(UnionType::Except, live_q);

        let s1_q = Query::select()
            .column(Col::ItemId)
            .from(Pronoun::Stage1)
            .and_where(Expr::col(Col::ItemId).is_not_null())
            .to_owned();
        q.union(UnionType::Except, s1_q);

        let mut outside_q = Query::select();
        outside_q
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.locs), Tbl::Locations);
        if !roots.is_empty() {
            outside_q.cond_where(in_scope(Col::Path, roots).not());
        }
        q.union(UnionType::Except, outside_q);

        if !found_itemfile_ids.is_empty() {
            let found_q = Query::select()
                .column(Col::ItemId)
                .from_subquery(
                    util::parquet_query(&self.ents),
                    Tbl::FileReferences,
                )
                .and_where(
                    Expr::col(Col::ItemId).is_in(found_itemfile_ids.to_vec()),
                )
                .to_owned();
            q.union(UnionType::Except, found_q);
        }

        if let Some(absent) = self.absent_itemfile_ids(accessible_itemfile_dirs)
        {
            q.union(UnionType::Except, absent);
        }
        q.create_table_as(conn, Pronoun::CandDel)?;
        Ok(())
    }

    /// Gives lost items to the scanned files that no item has. The number of
    /// those that only have the same path is returned.
    fn build_pairs(
        &self,
        conn: &Connection,
        roots: &[PathBuf],
        created: &[String],
    ) -> Result<usize> {
        one_to_one(self.pairs_by_inode(roots))
            .create_table_as(conn, Pronoun::Pairs)?;
        let by_path = Query::insert()
            .into_table(Pronoun::Pairs)
            .columns([Pronoun::Key.into_iden(), Col::ItemId.into_iden()])
            .select_from(one_to_one(self.pairs_by_path(created)))?
            .to_string(PostgresQueryBuilder);
        Ok(conn.execute(&by_path, [])?)
    }

    /// The device part of a `file_id` can change when a drive is mounted again,
    /// so it is left out. The scanned file may then be a copy on another drive:
    /// items that were found or have no location in `roots` are skipped.
    fn pairs_by_inode(&self, roots: &[PathBuf]) -> SelectStatement {
        let found = Query::select()
            .column(Col::ItemId)
            .from(Pronoun::Stage1)
            .and_where(Expr::col(Col::ItemId).is_not_null())
            .to_owned();
        let live = Query::select()
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.live), Tbl::Live)
            .to_owned();
        let in_roots = Query::select()
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.locs), Tbl::Locations)
            .cond_where(in_scope(Col::Path, roots))
            .to_owned();
        let lost = Query::select()
            .columns([Col::ItemId, Col::FileId, Col::Btime, Col::IsDir])
            .from(Pronoun::MatchFr)
            .and_where(Expr::col(Col::ItemId).in_subquery(in_roots))
            .and_where(Expr::col(Col::ItemId).not_in_subquery(live))
            .and_where(Expr::col(Col::ItemId).not_in_subquery(found))
            .to_owned();
        let inode =
            |tbl| CustomExpr::uuid_lower64(Expr::col((tbl, Col::FileId)));
        let same = |col| {
            Expr::col((Pronoun::Stage1, col)).eq(Expr::col((Pronoun::Sub, col)))
        };
        Query::select()
            .distinct()
            .expr_as(scanned_file_key(Pronoun::Stage1), Pronoun::Key)
            .column((Pronoun::Sub, Col::ItemId))
            .from(Pronoun::Stage1)
            .join_subquery(
                JoinType::InnerJoin,
                lost,
                Pronoun::Sub,
                same(Col::Btime)
                    .and(same(Col::IsDir))
                    .and(inode(Pronoun::Stage1).eq(inode(Pronoun::Sub))),
            )
            .and_where(Expr::col((Pronoun::Stage1, Col::ItemId)).is_null())
            .to_owned()
    }

    fn pairs_by_path(&self, created: &[String]) -> SelectStatement {
        let cand_ids = Query::select()
            .column(Col::ItemId)
            .from(Pronoun::CandDel)
            .to_owned();
        let colliding_alive = Query::select()
            .expr(Expr::val(1i64))
            .from_subquery(util::parquet_query(&self.ents), Pronoun::LiveFr)
            .and_where(
                Expr::col((Pronoun::LiveFr, Col::ItemId))
                    .not_in_subquery(cand_ids.clone()),
            )
            .and_where(
                Expr::col((Pronoun::LiveFr, Col::FileId))
                    .eq(Expr::col((Pronoun::Stage1, Col::FileId))),
            )
            .and_where(btime_compatible(Pronoun::LiveFr, Pronoun::Stage1))
            .to_owned();

        let created_files = Query::select()
            .expr(scanned_file_key(Pronoun::Stage1))
            .from(Pronoun::Stage1)
            .and_where(Expr::col(Col::Path).is_in(created.to_vec()))
            .to_owned();

        let paired_items = Query::select()
            .column(Col::ItemId)
            .from(Pronoun::Pairs)
            .to_owned();
        let paired_files = Query::select()
            .column(Pronoun::Key)
            .from(Pronoun::Pairs)
            .to_owned();
        Query::select()
            .distinct()
            .expr_as(scanned_file_key(Pronoun::Stage1), Pronoun::Key)
            .column((Tbl::Locations, Col::ItemId))
            .from(Pronoun::Stage1)
            .join_subquery(
                JoinType::InnerJoin,
                util::parquet_query(&self.locs),
                Tbl::Locations,
                Expr::col((Pronoun::Stage1, Col::Path))
                    .eq(Expr::col((Tbl::Locations, Col::Path))),
            )
            .join_subquery(
                JoinType::InnerJoin,
                util::parquet_query(&self.ents),
                Tbl::FileReferences,
                Expr::col((Tbl::Locations, Col::ItemId))
                    .eq(Expr::col((Tbl::FileReferences, Col::ItemId))),
            )
            .and_where(Expr::col((Pronoun::Stage1, Col::ItemId)).is_null())
            .and_where(
                Expr::col((Tbl::Locations, Col::ItemId)).in_subquery(cand_ids),
            )
            .and_where(
                Expr::col((Tbl::Locations, Col::ItemId))
                    .not_in_subquery(paired_items),
            )
            .and_where(
                Expr::expr(scanned_file_key(Pronoun::Stage1))
                    .not_in_subquery(paired_files),
            )
            .and_where(
                Expr::col((Pronoun::Stage1, Col::IsDir))
                    .eq(Expr::col((Tbl::FileReferences, Col::IsDir))),
            )
            .and_where(Expr::exists(colliding_alive).not())
            .and_where(
                Expr::expr(scanned_file_key(Pronoun::Stage1))
                    .not_in_subquery(created_files),
            )
            .to_owned()
    }

    fn run_two_stage(
        &self,
        conn: &Connection,
        roots: &[PathBuf],
        found_itemfile_ids: &[i64],
        accessible_itemfile_dirs: &[PathBuf],
        created: &[String],
    ) -> Result<IndexDiff> {
        drop_temp_tables(conn);
        self.build_matchable_fr(
            conn,
            found_itemfile_ids,
            accessible_itemfile_dirs,
        )?;
        self.build_stage1(conn)?;
        self.build_cand_del(
            conn,
            roots,
            found_itemfile_ids,
            accessible_itemfile_dirs,
        )?;
        let inherited_by_path = self.build_pairs(conn, roots, created)?;

        let dir_changed_exists = Query::select()
            .expr(Expr::val(1i64))
            .from_subquery(util::parquet_query(&self.locs), Tbl::Locations)
            .and_where(
                Expr::col((Tbl::Locations, Col::ItemId))
                    .eq(Expr::col((Pronoun::Stage1, Col::ItemId))),
            )
            .and_where(
                Expr::col((Tbl::Locations, Col::BasenameScanHash))
                    .eq(Expr::col((Pronoun::Stage1, Col::BasenameScanHash))),
            )
            .and_where(
                Expr::col((Tbl::Locations, Col::Path))
                    .ne(Expr::col((Pronoun::Stage1, Col::Path))),
            )
            .to_owned();
        let is_dir_changed =
            btime_unchanged_expr().and(Expr::exists(dir_changed_exists));

        let dir_changed = Query::select()
            .column((Pronoun::Stage1, Col::ItemId))
            .columns(scan_columns_from(Pronoun::Stage1))
            .from(Pronoun::Stage1)
            .and_where(Expr::col((Pronoun::Stage1, Col::ItemId)).is_not_null())
            .and_where(is_dir_changed.clone())
            .to_owned()
            .fetch_with_ids(conn)?;

        let mut to_process_q = Query::select()
            .column((Pronoun::Stage1, Col::ItemId))
            .columns(scan_columns_from(Pronoun::Stage1))
            .from(Pronoun::Stage1)
            .and_where(Expr::col((Pronoun::Stage1, Col::ItemId)).is_not_null())
            .and_where(is_dir_changed.not())
            .to_owned();
        let stage2_unmatched = Query::select()
            .column((Pronoun::Pairs, Col::ItemId))
            .columns(scan_columns_from(Pronoun::Stage1))
            .from(Pronoun::Stage1)
            .join(
                JoinType::LeftJoin,
                Pronoun::Pairs,
                scanned_file_key(Pronoun::Stage1)
                    .eq(Expr::col((Pronoun::Pairs, Pronoun::Key))),
            )
            .and_where(Expr::col((Pronoun::Stage1, Col::ItemId)).is_null())
            .to_owned();
        to_process_q.union(UnionType::All, stage2_unmatched);
        let to_process = to_process_q.fetch_with_ids(conn)?;

        let inherited_ids = Query::select()
            .column(Col::ItemId)
            .from(Pronoun::Pairs)
            .to_owned();
        let deleted_ids = Query::select()
            .column(Col::ItemId)
            .from(Pronoun::CandDel)
            .and_where(Expr::col(Col::ItemId).not_in_subquery(inherited_ids))
            .to_owned()
            .fetch_ids(conn)?;

        Ok(IndexDiff {
            to_process,
            dir_changed,
            deleted_ids,
            inherited_by_path,
        })
    }

    /// 移動のみ (DirChanged: basename_scan_hash が一致し path のみ変更) のエントリを取得するクエリ
    #[cfg(test)]
    pub(crate) fn query_dir_changed(&self) -> SelectStatement {
        Query::select()
            .column((Tbl::Locations, Col::ItemId))
            .columns(
                TempScanEntry::columns_with_type()
                    .into_iter()
                    .map(|(c, _)| (Tbl::Scan, c)),
            )
            .from_subquery(util::parquet_query(&self.scan), Tbl::Scan)
            .join_subquery(
                JoinType::InnerJoin,
                util::parquet_query(&self.locs),
                Tbl::Locations,
                Expr::col((Tbl::Scan, Col::BasenameScanHash))
                    .eq(Expr::col((Tbl::Locations, Col::BasenameScanHash)))
                    .and(
                        Expr::col((Tbl::Scan, Col::Path))
                            .ne(Expr::col((Tbl::Locations, Col::Path))),
                    ),
            )
            .to_owned()
    }

    /// 削除判定：生存リスト(live)にも、変更(scan)にも、roots 範囲外にも
    /// location を持たず、アクセス可能な Itemfile でもない既存 ID
    pub(crate) fn query_deleted(
        &self,
        roots: &[PathBuf],
        found_itemfile_ids: &[i64],
        accessible_itemfile_dirs: &[PathBuf],
    ) -> SelectStatement {
        let mut q = Query::select();
        q.column(Col::ItemId).from_subquery(
            util::parquet_query(&self.ents),
            Tbl::FileReferences,
        );

        let live_q = Query::select()
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.live), Tbl::Live)
            .to_owned();
        q.union(UnionType::Except, live_q);

        let scan_q = Query::select()
            .column((Tbl::FileReferences, Col::ItemId))
            .from_subquery(util::parquet_query(&self.ents), Tbl::FileReferences)
            .join_subquery(
                JoinType::InnerJoin,
                util::parquet_query(&self.scan),
                Tbl::Scan,
                Expr::col((Tbl::FileReferences, Col::FileId))
                    .eq(Expr::col((Tbl::Scan, Col::FileId)))
                    .and(btime_compatible(Tbl::FileReferences, Tbl::Scan)),
            )
            .to_owned();
        q.union(UnionType::Except, scan_q);

        let mut outside_q = Query::select();
        outside_q
            .column(Col::ItemId)
            .from_subquery(util::parquet_query(&self.locs), Tbl::Locations);
        if !roots.is_empty() {
            outside_q.cond_where(in_scope(Col::Path, roots).not());
        }
        q.union(UnionType::Except, outside_q);

        if !found_itemfile_ids.is_empty() {
            let found_q = Query::select()
                .column(Col::ItemId)
                .from_subquery(
                    util::parquet_query(&self.ents),
                    Tbl::FileReferences,
                )
                .and_where(
                    Expr::col(Col::ItemId).is_in(found_itemfile_ids.to_vec()),
                )
                .to_owned();
            q.union(UnionType::Except, found_q);
        }

        if let Some(absent) = self.absent_itemfile_ids(accessible_itemfile_dirs)
        {
            q.union(UnionType::Except, absent);
        }

        q
    }
}

// ========================================================
// 3. Execution Extensions
// ========================================================

pub(crate) trait SelectFetchExt {
    fn fetch_with_ids(
        &self,
        conn: &Connection,
    ) -> Result<Vec<(Option<ItemId>, TempScanEntry)>>;
    fn fetch_ids(&self, conn: &Connection) -> Result<Vec<ItemId>>;
}

impl SelectFetchExt for SelectStatement {
    fn fetch_with_ids(
        &self,
        conn: &Connection,
    ) -> Result<Vec<(Option<ItemId>, TempScanEntry)>> {
        let loader = ScanEntryLoader::new();
        let sql = self.to_string(PostgresQueryBuilder);
        conn.prepare(&sql)?
            .query_map([], |row| {
                let id: Option<ItemId> = row.get(0)?;
                let entry =
                    TempScanEntry::from_row_with_offset(row, 1, &loader)?;
                Ok((id, entry))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn fetch_ids(&self, conn: &Connection) -> Result<Vec<ItemId>> {
        let sql = self.to_string(PostgresQueryBuilder);
        conn.prepare(&sql)?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}

// ========================================================
// 4. Data Structures
// ========================================================

#[derive(Default)]
pub(crate) struct IndexDiff {
    pub to_process: Vec<(Option<ItemId>, TempScanEntry)>,
    pub dir_changed: Vec<(Option<ItemId>, TempScanEntry)>,
    pub deleted_ids: Vec<ItemId>,
    pub inherited_by_path: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_diff_auditor_initial() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let scan_path = store.temp_scan_path();
        let auditor = DiffAuditor::new(&store, &scan_path);
        assert!(auditor.is_initial());
    }

    #[test]
    fn removed_files_is_empty_when_table_has_no_rows() -> Result<()> {
        let dir = tempdir()?;
        let registry = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &registry).initialize_tables()?;

        let removed_path = store
            .path_for_target(TargetTable::RemovedFiles)
            .to_string_lossy()
            .into_owned();
        assert!(removed_files_is_empty(&store.conn, &removed_path)?);
        Ok(())
    }

    #[test]
    fn test_diff_auditor_dir_changed() -> Result<()> {
        let dir = tempdir()?;
        let store = Store::open(dir.path().join("db"))?;
        let scan_path = store.temp_scan_path();
        let auditor = DiffAuditor::new(&store, &scan_path);
        let q = auditor.query_dir_changed();
        assert!(!q.to_string(PostgresQueryBuilder).is_empty());
        Ok(())
    }

    #[test]
    fn test_query_deleted_protects_found_and_absent_villa_itemfiles(
    ) -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        // Prepare empty scan/live parquets
        crate::indexing::scan::run_scan(
            &store.conn,
            &store.db_dir,
            &store.itemfile_dir(),
            &[],
            &store.villa_dir_name(),
            &store.temp_scan_path(),
            &store.temp_live_path(),
            &[],
            &rustc_hash::FxHashMap::default(),
            None,
            false,
        )?;

        let fr_path = store.path_for_target(TargetTable::FileReferences);
        let bt_path = store.path_for_target(TargetTable::BaseTags);
        let fr_sql = format!(
            "COPY (SELECT 10::BIGINT AS item_id, 0::BIGINT AS rank, \
             gen_random_uuid() AS file_id, 1::BIGINT AS size, \
             1::BIGINT AS mtime, false AS is_dir, NULL::BIGINT AS btime \
             UNION ALL SELECT 11, 0, gen_random_uuid(), 1, 1, false, NULL \
             UNION ALL SELECT 12, 0, gen_random_uuid(), 1, 1, false, NULL) \
             TO '{}' (FORMAT PARQUET)",
            fr_path.to_string_lossy()
        );
        store.conn.execute(&fr_sql, [])?;
        let bt_sql = format!(
            "COPY (SELECT 10::BIGINT AS item_id, 'itemfile'::VARCHAR AS type, \
             '/home/itemfile/10.itemfile'::VARCHAR AS label_str, \
             NULL::BIGINT AS label_int, NULL::DOUBLE AS label_double, \
             NULL::BOOLEAN AS label_bool \
             UNION ALL SELECT 11, 'itemfile', \
             '/mnt/absent/.ttfm_villa/itemfile/11.itemfile', NULL, NULL, NULL \
             UNION ALL SELECT 12, 'itemfile', \
             '/home/itemfile/12.itemfile', NULL, NULL, NULL) \
             TO '{}' (FORMAT PARQUET)",
            bt_path.to_string_lossy()
        );
        store.conn.execute(&bt_sql, [])?;

        let auditor = DiffAuditor::new(&store, &store.temp_scan_path());
        let deleted = auditor
            .query_deleted(
                &[PathBuf::from("/files")],
                &[10],
                &[PathBuf::from("/home/itemfile")],
            )
            .fetch_ids(&store.conn)?;
        assert_eq!(deleted, vec![ItemId::Stored(12)]);
        Ok(())
    }

    fn write_parquet(
        conn: &Connection,
        path: &Path,
        select: &str,
    ) -> Result<()> {
        conn.execute(
            &format!(
                "COPY ({select}) TO '{}' (FORMAT PARQUET)",
                path.to_string_lossy()
            ),
            [],
        )?;
        Ok(())
    }

    #[test]
    fn rediscover_uses_inode_and_btime_and_avoids_duplicate_item_ids(
    ) -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        let old_id = uuid::Uuid::from_u64_pair(1, 500);
        let new_dev_same_inode = uuid::Uuid::from_u64_pair(9, 500);
        let fr_p = store.path_for_target(TargetTable::FileReferences);
        let rf_p = store.path_for_target(TargetTable::RemovedFiles);
        let scan_p = store.temp_scan_path();

        write_parquet(
            &store.conn,
            &rf_p,
            &format!(
                "SELECT 10::BIGINT AS item_id, 2::BIGINT AS rank, \
                 '{old_id}'::UUID AS file_id, 0::BIGINT AS scan_hash, \
                 111::BIGINT AS basename_scan_hash, \
                 '/old/a.txt'::VARCHAR AS path, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, false AS is_dir, \
                 99::BIGINT AS removed_file_at, 777::BIGINT AS btime \
                 UNION ALL SELECT 10, 2, '{old_id}'::UUID, 0, 111, \
                 '/old/b.txt', 5, 10, false, 99, 777"
            ),
        )?;
        write_parquet(
            &store.conn,
            &scan_p,
            &format!(
                "SELECT '/new/renamed.txt'::VARCHAR AS path, \
                 '{new_dev_same_inode}'::UUID AS file_id, \
                 5::BIGINT AS size, 20::BIGINT AS mtime, \
                 1::BIGINT AS scan_hash, 222::BIGINT AS basename_scan_hash, \
                 false AS is_dir, 777::BIGINT AS btime"
            ),
        )?;

        rediscover(&store.conn, &store, &scan_p)?;

        let fr_rows: Vec<(i64, String, Option<i64>)> = store
            .conn
            .prepare(&format!(
                "SELECT item_id, CAST(file_id AS VARCHAR), btime \
                 FROM read_parquet('{}')",
                fr_p.to_string_lossy()
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            fr_rows,
            vec![(10, new_dev_same_inode.to_string(), Some(777))]
        );
        assert!(removed_files_is_empty(
            &store.conn,
            &rf_p.to_string_lossy()
        )?);
        Ok(())
    }

    #[test]
    fn run_diff_stage2_dedups_symlink_pairs_and_keeps_btime_backfill(
    ) -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        let old_u = uuid::Uuid::from_u64_pair(1, 100);
        let new_u = uuid::Uuid::from_u64_pair(1, 200);
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::FileReferences),
            &format!(
                "SELECT 10::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{old_u}'::UUID AS file_id, false AS is_dir, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, 1000::BIGINT AS btime"
            ),
        )?;
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::Locations),
            "SELECT 10::BIGINT AS item_id, '/files/a.txt'::VARCHAR AS path, \
             '/files'::VARCHAR AS parentdir, 'a.txt'::VARCHAR AS filename, \
             'txt'::VARCHAR AS extension, 1::BIGINT AS scan_hash, \
             1::BIGINT AS basename_scan_hash \
             UNION ALL SELECT 10, '/files/link.txt', '/files', 'link.txt', \
             'txt', 2, 2",
        )?;
        write_parquet(
            &store.conn,
            &store.temp_live_path(),
            "SELECT 1::BIGINT AS item_id, 1::BIGINT AS scan_hash WHERE FALSE",
        )?;
        write_parquet(
            &store.conn,
            &store.temp_scan_path(),
            &format!(
                "SELECT '/files/a.txt'::VARCHAR AS path, \
                 '{new_u}'::UUID AS file_id, 8::BIGINT AS size, \
                 20::BIGINT AS mtime, 3::BIGINT AS scan_hash, \
                 3::BIGINT AS basename_scan_hash, false AS is_dir, \
                 2000::BIGINT AS btime \
                 UNION ALL SELECT '/files/link.txt', '{new_u}'::UUID, 8, 20, \
                 4, 4, false, 2000"
            ),
        )?;

        let diff = run_diff(
            &store.conn,
            &store,
            &[PathBuf::from("/files")],
            &[],
            &[],
            &[],
        )?;
        assert_eq!(diff.inherited_by_path, 1);
        assert!(diff.deleted_ids.is_empty());
        assert_eq!(diff.to_process.len(), 2);
        assert!(diff
            .to_process
            .iter()
            .all(|(id, _)| *id == Some(ItemId::Stored(10))));
        Ok(())
    }

    #[test]
    fn only_a_lost_item_is_matched_without_the_device_number() -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        let file_id = |device, inode| uuid::Uuid::from_u64_pair(device, inode);
        let (moved, live, outside, no_btime, was_dir) = (10, 11, 12, 13, 14);
        let items = [
            (moved, "/r/a.txt", false, "7"),
            (live, "/r/live.txt", false, "7"),
            (outside, "/out/o.txt", false, "7"),
            (no_btime, "/r/n.txt", false, "NULL"),
            (was_dir, "/r/d", true, "7"),
        ];
        let scanned = [
            ("/r/renamed.txt", moved, "7", Some(ItemId::Stored(moved))),
            ("/r/link.txt", moved, "7", Some(ItemId::Stored(moved))),
            ("/r/a.txt", 99, "8", None),
            ("/r/snapshot.txt", live, "7", None),
            ("/r/o.txt", outside, "7", None),
            ("/r/n2.txt", no_btime, "NULL", None),
            ("/r/f", was_dir, "7", None),
        ];
        let union = |rows: Vec<String>| rows.join(" UNION ALL ");
        let refs = items.map(|(id, _, is_dir, btime)| {
            let file_id = file_id(1, id as u64);
            format!(
                "SELECT {id}::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{file_id}'::UUID AS file_id, {is_dir} AS is_dir, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, \
                 {btime}::BIGINT AS btime"
            )
        });
        let locations = items.map(|(id, path, ..)| {
            format!(
                "SELECT {id}::BIGINT AS item_id, '{path}' AS path, \
                 '/' AS parentdir, 'x' AS filename, '' AS extension, \
                 {id}::BIGINT AS scan_hash, {id}::BIGINT AS basename_scan_hash"
            )
        });
        let scan = scanned.map(|(path, inode, btime, _)| {
            let file_id = file_id(2, inode as u64);
            format!(
                "SELECT '{path}' AS path, '{file_id}'::UUID AS file_id, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, \
                 900::BIGINT AS scan_hash, {inode}::BIGINT AS \
                 basename_scan_hash, false AS is_dir, {btime}::BIGINT AS btime"
            )
        });
        let live_ids =
            format!("SELECT {live}::BIGINT AS item_id, 1::BIGINT AS scan_hash");
        for (path, rows) in [
            (
                store.path_for_target(TargetTable::FileReferences),
                refs.to_vec(),
            ),
            (
                store.path_for_target(TargetTable::Locations),
                locations.to_vec(),
            ),
            (store.temp_scan_path(), scan.to_vec()),
            (store.temp_live_path(), vec![live_ids]),
        ] {
            write_parquet(&store.conn, &path, &union(rows))?;
        }

        let root = PathBuf::from("/r");
        let diff = run_diff(&store.conn, &store, &[root], &[], &[], &[])?;
        assert!(diff.dir_changed.is_empty());
        for (path, _, _, expected) in scanned {
            let mut found = diff.to_process.iter();
            let (id, _) =
                found.find(|(_, f)| f.entry.path.value == path).unwrap();
            assert_eq!(*id, expected, "{path}");
        }
        let mut deleted = diff.deleted_ids;
        deleted.sort();
        assert_eq!(deleted, [no_btime, was_dir].map(ItemId::Stored));
        assert_eq!(diff.inherited_by_path, 0);
        Ok(())
    }

    #[test]
    fn run_diff_excludes_itemfiles_from_stage1_matching() -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        let shared_u = uuid::Uuid::from_u64_pair(1, 300);
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::FileReferences),
            &format!(
                "SELECT 50::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{shared_u}'::UUID AS file_id, false AS is_dir, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, NULL::BIGINT AS btime"
            ),
        )?;
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::BaseTags),
            "SELECT 50::BIGINT AS item_id, 'itemfile'::VARCHAR AS type, \
             '/home/itemfile/50/a.txt'::VARCHAR AS label_str, \
             NULL::BIGINT AS label_int, NULL::DOUBLE AS label_double, \
             NULL::BOOLEAN AS label_bool",
        )?;
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::Locations),
            "SELECT 1::BIGINT AS item_id, '/x'::VARCHAR AS path, \
             '/'::VARCHAR AS parentdir, 'x'::VARCHAR AS filename, \
             ''::VARCHAR AS extension, 0::BIGINT AS scan_hash, \
             0::BIGINT AS basename_scan_hash WHERE FALSE",
        )?;
        write_parquet(
            &store.conn,
            &store.temp_live_path(),
            "SELECT 1::BIGINT AS item_id, 1::BIGINT AS scan_hash WHERE FALSE",
        )?;
        write_parquet(
            &store.conn,
            &store.temp_scan_path(),
            &format!(
                "SELECT '/files/unrelated.txt'::VARCHAR AS path, \
                 '{shared_u}'::UUID AS file_id, 9::BIGINT AS size, \
                 20::BIGINT AS mtime, 5::BIGINT AS scan_hash, \
                 5::BIGINT AS basename_scan_hash, false AS is_dir, \
                 NULL::BIGINT AS btime"
            ),
        )?;

        let diff = run_diff(
            &store.conn,
            &store,
            &[PathBuf::from("/files")],
            &[50],
            &[PathBuf::from("/home/itemfile")],
            &[],
        )?;
        assert_eq!(diff.to_process.len(), 1);
        assert_eq!(diff.to_process[0].0, None);
        assert!(diff.deleted_ids.is_empty());
        Ok(())
    }

    #[test]
    fn rediscover_null_btime_fallback_ignores_zero_hash_and_collisions(
    ) -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        let u_live = uuid::Uuid::from_u64_pair(1, 10);
        let u_zero = uuid::Uuid::from_u64_pair(1, 20);
        let u_ok = uuid::Uuid::from_u64_pair(1, 30);
        let fr_p = store.path_for_target(TargetTable::FileReferences);
        let rf_p = store.path_for_target(TargetTable::RemovedFiles);
        let scan_p = store.temp_scan_path();

        write_parquet(
            &store.conn,
            &fr_p,
            &format!(
                "SELECT 1::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{u_live}'::UUID AS file_id, false AS is_dir, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, NULL::BIGINT AS btime"
            ),
        )?;
        write_parquet(
            &store.conn,
            &rf_p,
            &format!(
                "SELECT 10::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{u_zero}'::UUID AS file_id, 0::BIGINT AS scan_hash, \
                 0::BIGINT AS basename_scan_hash, '/if/10'::VARCHAR AS path, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, false AS is_dir, \
                 1::BIGINT AS removed_file_at, NULL::BIGINT AS btime \
                 UNION ALL SELECT 11, 0, '{u_ok}'::UUID, 0, 555, \
                 '/old/c.txt', 5, 10, false, 1, NULL \
                 UNION ALL SELECT 12, 0, '{u_live}'::UUID, 0, 777, \
                 '/old/d.txt', 5, 10, false, 1, 900"
            ),
        )?;
        write_parquet(
            &store.conn,
            &scan_p,
            &format!(
                "SELECT '/new/zero.txt'::VARCHAR AS path, \
                 '{u_zero}'::UUID AS file_id, 5::BIGINT AS size, \
                 10::BIGINT AS mtime, 1::BIGINT AS scan_hash, \
                 0::BIGINT AS basename_scan_hash, false AS is_dir, \
                 NULL::BIGINT AS btime \
                 UNION ALL SELECT '/new/c.txt', '{u_ok}'::UUID, 5, 10, \
                 2, 555, false, 888 \
                 UNION ALL SELECT '/new/d.txt', '{u_live}'::UUID, 5, 10, \
                 3, 777, false, 900"
            ),
        )?;

        rediscover(&store.conn, &store, &scan_p)?;

        let fr_ids: Vec<(i64, Option<i64>)> = store
            .conn
            .prepare(&format!(
                "SELECT item_id, btime FROM read_parquet('{}') \
                 ORDER BY item_id",
                fr_p.to_string_lossy()
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(fr_ids, vec![(1, None), (11, Some(888))]);
        Ok(())
    }

    #[test]
    fn dir_changed_requires_unchanged_btime_and_backfills_null() -> Result<()> {
        let dir = tempdir()?;
        let reg = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db"))?;
        crate::indexing::Indexer::new(&store, &reg).initialize_tables()?;

        let u_null = uuid::Uuid::from_u64_pair(1, 401);
        let u_same_null = uuid::Uuid::from_u64_pair(1, 402);
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::FileReferences),
            &format!(
                "SELECT 1::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{u_null}'::UUID AS file_id, false AS is_dir, \
                 5::BIGINT AS size, 10::BIGINT AS mtime, \
                 NULL::BIGINT AS btime \
                 UNION ALL SELECT 2, 0, '{u_same_null}'::UUID, false, \
                 5, 10, NULL"
            ),
        )?;
        write_parquet(
            &store.conn,
            &store.path_for_target(TargetTable::Locations),
            "SELECT 1::BIGINT AS item_id, '/files/a/x.txt'::VARCHAR AS path, \
             '/files/a'::VARCHAR AS parentdir, 'x.txt'::VARCHAR AS filename, \
             'txt'::VARCHAR AS extension, 1::BIGINT AS scan_hash, \
             111::BIGINT AS basename_scan_hash \
             UNION ALL SELECT 2, '/files/a/y.txt', '/files/a', 'y.txt', \
             'txt', 2, 222",
        )?;
        write_parquet(
            &store.conn,
            &store.temp_live_path(),
            "SELECT 1::BIGINT AS item_id, 1::BIGINT AS scan_hash WHERE FALSE",
        )?;
        write_parquet(
            &store.conn,
            &store.temp_scan_path(),
            &format!(
                "SELECT '/files/b/x.txt'::VARCHAR AS path, \
                 '{u_null}'::UUID AS file_id, 5::BIGINT AS size, \
                 10::BIGINT AS mtime, 3::BIGINT AS scan_hash, \
                 111::BIGINT AS basename_scan_hash, false AS is_dir, \
                 999::BIGINT AS btime \
                 UNION ALL SELECT '/files/b/y.txt', '{u_same_null}'::UUID, \
                 5, 10, 4, 222, false, NULL"
            ),
        )?;

        let diff = run_diff(
            &store.conn,
            &store,
            &[PathBuf::from("/files")],
            &[],
            &[],
            &[],
        )?;
        assert_eq!(diff.to_process.len(), 1);
        assert_eq!(diff.to_process[0].0, Some(ItemId::Stored(1)));
        assert_eq!(diff.dir_changed.len(), 1);
        assert_eq!(diff.dir_changed[0].0, Some(ItemId::Stored(2)));
        Ok(())
    }
}
