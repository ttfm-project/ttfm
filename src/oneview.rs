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

use crate::db::{BiticalType, Col, ColumnDef, TargetTable, Tbl};
use crate::query::lens_reader::Reader;
use crate::tag::TagRegistry;
use crate::types::{ItemKind, SType};
use duckdb::{Connection, Result};
use sea_query::{
    CaseStatement, Expr, ExprTrait, Func, IntoIden, PostgresQueryBuilder, Query,
};
use std::path::Path;

// ============================================================================
// データ駆動設計のための型定義
// ============================================================================

/// タグテーブルのソース定義
#[derive(Clone, Copy)]
struct TagSource {
    table: Tbl,
    target: TargetTable,
}

/// タグテーブルのソース一覧
const TAG_SOURCES: &[TagSource] = &[
    TagSource {
        table: Tbl::BaseTags,
        target: TargetTable::BaseTags,
    },
    TagSource {
        table: Tbl::TagsByLocation,
        target: TargetTable::TagsByLocation,
    },
    TagSource {
        table: Tbl::SystemTags,
        target: TargetTable::SystemTags,
    },
    TagSource {
        table: Tbl::UserTags,
        target: TargetTable::UserTags,
    },
];

// ============================================================================
// ヘルパー関数（ロジック1箇所化）
// ============================================================================

/// label_str の COALESCE 式を生成
pub(crate) fn build_label_str_expr(tbl: Tbl) -> sea_query::SimpleExpr {
    Func::cust(crate::db::DuckDbFunc::Coalesce)
        .args([
            Expr::col((tbl, Col::LabelStr)).into(),
            Expr::col((tbl, Col::LabelInt))
                .cast_as(BiticalType::String)
                .into(),
            Expr::col((tbl, Col::LabelDouble))
                .cast_as(BiticalType::String)
                .into(),
            CaseStatement::new()
                .case(Expr::col((tbl, Col::LabelBool)).eq(true), "true")
                .finally("false")
                .into(),
        ])
        .into()
}

fn carries_definitions(tbl: Tbl) -> bool {
    matches!(tbl, Tbl::UserTags | Tbl::SystemTags)
}

/// Oneview のデータソースを識別するための型
enum OneViewSource<'a> {
    /// タグテーブル (BaseTags, TagsByLocation, SystemTags, UserTags)
    Tag(&'a TagSource),
    /// ItemReferences (素の Item) の unpivot カラム
    ItemRef(Col),
    /// Definitions (type / tag 定義) の unpivot カラム
    Def(Col),
    /// RemovedFiles の unpivot カラム (removed_file_* 型)。
    /// `ty` は投影する論理型 (removed_file_path 等)、`col` はその値を
    /// 保持する RemovedFiles 上の物理カラム (Path 等)。
    Removed { ty: SType, col: Col },
}

// ----------------------------------------------------------------------------
// 各カラムの「仕様（Spec）」を定義する関数群
// ----------------------------------------------------------------------------

fn spec_origin(source: &OneViewSource) -> sea_query::SimpleExpr {
    use crate::types::Origin;
    match source {
        OneViewSource::Tag(s) if s.table == Tbl::UserTags => {
            Expr::val(Origin::User.as_str())
                .cast_as(BiticalType::String)
                .into()
        }
        OneViewSource::Tag(s) if s.table == Tbl::SystemTags => {
            Expr::val(Origin::Builtin.as_str())
                .cast_as(BiticalType::String)
                .into()
        }
        OneViewSource::ItemRef(_) => sea_query::Expr::cust(
            &crate::db::CustomFunc::item_id_origin_qualified(
                Tbl::ItemReferences,
                Col::ItemId,
            ),
        )
        .into(),
        OneViewSource::Def(_) => sea_query::Expr::cust(
            &crate::db::CustomFunc::item_id_origin_qualified(
                Tbl::Definitions,
                Col::ItemId,
            ),
        )
        .into(),
        OneViewSource::Tag(_) | OneViewSource::Removed { .. } => {
            // base_tags (スキャン抽出タグ)・tags_by_location・
            // Removed (RemovedFiles) はいずれも File 由来。
            Expr::val(Origin::File.as_str())
                .cast_as(BiticalType::String)
                .into()
        }
    }
}

fn spec_rank(source: &OneViewSource) -> sea_query::SimpleExpr {
    match source {
        OneViewSource::ItemRef(_) => {
            Expr::col((Tbl::ItemReferences, Col::Rank)).into()
        }
        OneViewSource::Def(_) => {
            Expr::col((Tbl::Definitions, Col::Rank)).into()
        }
        OneViewSource::Tag(s) if carries_definitions(s.table) => {
            Expr::col((Tbl::ItemReferences, Col::Rank)).into()
        }
        OneViewSource::Tag(_) | OneViewSource::Removed { .. } => {
            crate::util::null_as(BiticalType::Integer)
        }
    }
}

fn spec_item_kind(source: &OneViewSource) -> sea_query::SimpleExpr {
    match source {
        OneViewSource::Tag(s) if s.table == Tbl::UserTags => {
            CaseStatement::new()
                .case(
                    Expr::col((Tbl::ItemReferences, Col::ItemId)).is_not_null(),
                    Expr::col((Tbl::ItemReferences, Col::ItemKind)),
                )
                .finally(Expr::val(Into::<&'static str>::into(ItemKind::File)))
                .cast_as(BiticalType::String)
                .into()
        }
        OneViewSource::Tag(s) if s.table == Tbl::SystemTags => {
            Expr::val(Into::<&'static str>::into(ItemKind::Type))
                .cast_as(BiticalType::String)
                .into()
        }
        OneViewSource::Tag(_) | OneViewSource::Removed { .. } => {
            Expr::val(Into::<&'static str>::into(ItemKind::File))
                .cast_as(BiticalType::String)
                .into()
        }
        OneViewSource::ItemRef(_) | OneViewSource::Def(_) => {
            Expr::col(Col::ItemKind).cast_as(BiticalType::String).into()
        }
    }
}

fn spec_type(source: &OneViewSource) -> sea_query::SimpleExpr {
    let expr = match source {
        OneViewSource::Tag(s) => Expr::col((s.table, Col::Type)),
        OneViewSource::ItemRef(col) | OneViewSource::Def(col) => {
            Expr::val(Into::<&'static str>::into(*col))
        }
        OneViewSource::Removed { ty, .. } => Expr::val(ty.as_str()),
    };
    expr.cast_as(BiticalType::String).into()
}

fn spec_typed_tag(source: &OneViewSource) -> sea_query::SimpleExpr {
    // 素材を集める
    let type_expr = spec_type(source);
    let val_expr: sea_query::SimpleExpr = match source {
        OneViewSource::Tag(s) => build_label_str_expr(s.table),
        OneViewSource::ItemRef(col) | OneViewSource::Def(col) => {
            Expr::col(*col).into()
        }
        OneViewSource::Removed { col, .. } => {
            Expr::col((Tbl::RemovedFiles, *col)).into()
        }
    };

    // "type:value" 形式で結合
    Func::cust(crate::db::DuckDbFunc::Concat)
        .args([
            type_expr.into(),
            Expr::val(":").into(),
            val_expr.cast_as(BiticalType::String).into(),
        ])
        .into()
}

/// Oneview の共通カラム群を一括設定する「真の集約エンジン」
fn apply_oneview_schema(
    q: &mut sea_query::SelectStatement,
    source: OneViewSource,
) {
    let s = &source;
    add_col(Col::Origin, spec_origin, q, s);
    add_col(Col::Rank, spec_rank, q, s);
    add_col(Col::ItemKind, spec_item_kind, q, s);
    add_col(Col::Type, spec_type, q, s);
    add_col(Col::TypedTag, spec_typed_tag, q, s);
}

fn add_col(
    col: Col,
    f: fn(&OneViewSource) -> sea_query::SimpleExpr,
    q: &mut sea_query::SelectStatement,
    s: &OneViewSource,
) {
    q.expr_as(f(s), col);
}

/// ラベルカラム（label_str, label_int, label_double, label_bool）をクエリに追加
///
/// SQLTypeに応じて適切なカラムに値を設定し、他はNULLで埋める。
/// - VARCHAR/UUID → LabelStr にキャスト
/// - BIGINT → LabelInt に直接、LabelStr にもキャスト
/// - DOUBLE → LabelDouble に直接、LabelStr にもキャスト
/// - BOOLEAN → LabelBool に直接、LabelStr にもキャスト
fn apply_label_columns(
    q: &mut sea_query::SelectStatement,
    tbl: Tbl,
    iden: &sea_query::DynIden,
    bitical_type: BiticalType,
) {
    let label_col = bitical_type.to_column();

    let label_columns = [
        (Col::LabelStr, BiticalType::String),
        (Col::LabelInt, BiticalType::Integer),
        (Col::LabelDouble, BiticalType::Double),
        (Col::LabelBool, BiticalType::Boolean),
    ];

    for (col, null_type) in label_columns {
        if col == label_col {
            let expr = Expr::col((tbl, iden.clone()));
            if col == Col::LabelStr {
                q.expr_as(expr.cast_as(BiticalType::String), col);
            } else {
                q.expr_as(expr, col);
            }
        } else {
            q.expr_as(crate::util::null_as(null_type), col);
        }
    }
}

/// ItemReferences / Definitions のカラムからクエリを生成
fn build_ref_col_query(
    source: OneViewSource,
    tbl: Tbl,
    col: Col,
    parquet_path: &str,
) -> String {
    let label_col = BiticalType::String.to_column();
    let mut q = Query::select();
    q.column((tbl, Col::ItemId))
        .expr_as(Expr::col((tbl, col)), label_col);

    // 【仕様の完全集約】全共通カラムをエンジンに委託
    apply_oneview_schema(&mut q, source);

    q.from_subquery(crate::util::parquet_query(parquet_path), tbl);
    q.and_where(Expr::col((tbl, col)).is_not_null());

    q.to_string(PostgresQueryBuilder)
}

/// RemovedFiles のカラムから removed_file_* 型の SELECT 文を生成
fn build_removed_file_query(
    registry: &TagRegistry,
    ty: SType,
    col: Col,
    removed_path: &str,
) -> String {
    let bitical = registry
        .get(ty.into())
        .map(|f| f.query().logical_type().to_bitical())
        .unwrap_or(BiticalType::String);

    let mut q = Query::select();
    q.column((Tbl::RemovedFiles, Col::ItemId));
    apply_label_columns(&mut q, Tbl::RemovedFiles, &col.into_iden(), bitical);
    apply_oneview_schema(&mut q, OneViewSource::Removed { ty, col });
    q.from_subquery(
        crate::util::parquet_query(removed_path),
        Tbl::RemovedFiles,
    );

    q.to_string(PostgresQueryBuilder)
}

/// タグソースからSELECT文を生成
fn build_tag_query(
    source: &TagSource,
    path_fn: impl Fn(TargetTable) -> String,
) -> String {
    let tbl = source.table;

    let mut q = Query::select();
    q.column((tbl, Col::ItemId))
        .column((tbl, Col::LabelStr))
        .column((tbl, Col::LabelInt))
        .column((tbl, Col::LabelDouble))
        .column((tbl, Col::LabelBool));

    // 【仕様の完全集約】全共通カラムをエンジンに委託
    apply_oneview_schema(&mut q, OneViewSource::Tag(source));

    q.from_subquery(crate::util::parquet_query(&path_fn(source.target)), tbl);

    if carries_definitions(tbl) {
        let mut refs_union = Query::select();
        refs_union
            .columns([Col::ItemId, Col::Rank, Col::ItemKind])
            .from_subquery(
                crate::util::parquet_query(&path_fn(
                    TargetTable::ItemReferences,
                )),
                Tbl::ItemReferences,
            );
        let mut defs = Query::select();
        defs.columns([Col::ItemId, Col::Rank, Col::ItemKind])
            .from_subquery(
                crate::util::parquet_query(&path_fn(TargetTable::Definitions)),
                Tbl::Definitions,
            );
        refs_union.union(sea_query::UnionType::All, defs.take());
        q.join_subquery(
            sea_query::JoinType::LeftJoin,
            refs_union,
            Tbl::ItemReferences,
            Expr::col((tbl, Col::ItemId))
                .eq(Expr::col((Tbl::ItemReferences, Col::ItemId))),
        );
    }

    q.to_string(PostgresQueryBuilder)
}

pub struct OneView;

impl OneView {
    /// データベース上に oneview ビューを構築（または置換）します。
    pub fn recreate(
        conn: &Connection,
        registry: &TagRegistry,
        _all_columns: &[ColumnDef],
        reader: Option<Reader>,
        db_dir: &Path,
    ) -> anyhow::Result<()> {
        let path = |t| {
            db_dir
                .join(format!("{}.parquet", t))
                .to_string_lossy()
                .into_owned()
        };

        let mut query_parts = Vec::new();
        let user_tags_path = path(TargetTable::UserTags);

        // Tag系テーブル（BaseTags, SystemTags, UserTags）
        for source in TAG_SOURCES {
            query_parts.push(build_tag_query(source, &path));
        }

        // 5. ItemReferences (素の Item) と Definitions (type/tag 定義) の unpivot
        let items_path = path(TargetTable::ItemReferences);
        for col in Col::item_references_columns() {
            if col == Col::ItemId || col == Col::Rank {
                continue;
            }
            query_parts.push(build_ref_col_query(
                OneViewSource::ItemRef(col),
                Tbl::ItemReferences,
                col,
                &items_path,
            ));
        }
        let defs_path = path(TargetTable::Definitions);
        for col in Col::definitions_columns() {
            if col == Col::ItemId || col == Col::Rank {
                continue;
            }
            query_parts.push(build_ref_col_query(
                OneViewSource::Def(col),
                Tbl::Definitions,
                col,
                &defs_path,
            ));
        }

        // 6. RemovedFiles の unpivot (removed_file_* 型)
        let removed_path = path(TargetTable::RemovedFiles);
        for (ty, col) in Col::removed_file_columns() {
            query_parts.push(build_removed_file_query(
                registry,
                ty,
                col,
                &removed_path,
            ));
        }

        // read 解決（reader）があれば、生の合流を中間ビュー `_oneview` に置き、
        // 解決済み SELECT 群を `oneview` として合成する（fetcher/nest は解決済みを読むだけ）。
        // rank/item_kind の解決（user_rank・removed_files JOIN）はここで union の
        // 外側に1回だけ適用する（各ブランチへの重複 JOIN を避ける）。
        let raw = resolved_sources_sql(
            &query_parts.join("\nUNION ALL BY NAME\n"),
            &user_tags_path,
            &removed_path,
        );
        let oneview = sea_query::Iden::to_string(&Tbl::OneView);
        match reader {
            None => create_view(conn, &oneview, &raw)?,
            Some(reader) => {
                let _oneview = sea_query::Iden::to_string(&Tbl::_OneView);
                create_view(conn, &_oneview, &raw)?;
                create_view_union_by_name(conn, &oneview, reader.selects())?;
            }
        }

        Ok(())
    }
}

/// union の外側で user_rank・removed_files を1回だけ JOIN し、
/// rank と item_kind を解決した SELECT 文を生成します。
fn resolved_sources_sql(
    union_sql: &str,
    user_tags_path: &str,
    removed_path: &str,
) -> String {
    let volatile: &str = ItemKind::Volatile.into();
    let file: &str = ItemKind::File.into();
    format!(
        "SELECT \"u\".* REPLACE(\
           coalesce(\"u\".\"rank\", \"user_rank\".\"rank\", 0) AS \"rank\", \
           (CASE WHEN \"u\".\"item_kind\" = '{volatile}' \
                  AND \"rf\".\"item_id\" IS NOT NULL \
                 THEN '{file}' ELSE \"u\".\"item_kind\" END) AS \"item_kind\") \
         FROM ({union_sql}) AS \"u\" \
         LEFT JOIN (SELECT \"item_id\", MAX(\"label_int\") AS \"rank\" \
                    FROM read_parquet('{user_tags_path}') \
                    WHERE \"type\" = 'rank' GROUP BY \"item_id\") \
                AS \"user_rank\" \
           ON \"u\".\"item_id\" = \"user_rank\".\"item_id\" \
         LEFT JOIN (SELECT DISTINCT \"item_id\" \
                    FROM read_parquet('{removed_path}')) AS \"rf\" \
           ON \"u\".\"item_id\" = \"rf\".\"item_id\""
    )
}

/// 指定された SQL をそのままビューとして作成します。
fn create_view(conn: &Connection, view_name: &str, sql: &str) -> Result<()> {
    if std::env::var("TTFM_DEBUG").is_ok() {
        println!("DEBUG ONEVIEW SQL:\n{}", sql);
    }
    conn.execute(
        &format!("CREATE OR REPLACE VIEW {} AS {}", view_name, sql),
        [],
    )?;
    Ok(())
}

/// 指定されたSQLパーツを UNION ALL BY NAME で結合し、ビューを作成します。
fn create_view_union_by_name(
    conn: &Connection,
    view_name: &str,
    select_sqls: &[String],
) -> Result<()> {
    // DuckDB 独自の UNION ALL BY NAME を使用するため、ここでは文字列結合を行います。
    // select_sqls の各要素は sea-query で安全に構築されていることが前提です。
    let combined_sql = select_sqls.join("\nUNION ALL BY NAME\n");
    if std::env::var("TTFM_DEBUG").is_ok() {
        println!("DEBUG ONEVIEW SQL:\n{}", combined_sql);
    }
    conn.execute(
        &format!("CREATE OR REPLACE VIEW {} AS {}", view_name, combined_sql),
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Store;
    use crate::tag::TagRegistry;
    use crate::{indexing, tagging};
    use tempfile::tempdir;

    #[test]
    fn resolved_sources_sql_projects_only_the_union_columns() {
        let sql = resolved_sources_sql(
            "SELECT 1 AS item_id",
            "u.parquet",
            "r.parquet",
        );
        assert!(sql.contains("SELECT \"u\".*"));
        assert!(!sql.contains("SELECT * "));
    }

    #[test]
    fn test_oneview_consistency() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().join(".ttfm/db");
        let store = Store::open(&db_dir).unwrap();
        let registry = TagRegistry::with_standard();
        indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();

        // Itemを作成してタグを付ける
        let note_id = tagging::add_item(
            &store,
            &registry,
            "item",
            "Consistency Test Memo",
        )
        .unwrap();
        crate::edit::edit(
            &store,
            &registry,
            crate::edit::EditOp::Tag {
                search_query: &format!("item_id:{note_id}"),
                edit_query: Some("testtag:true"),
            },
            crate::edit::WriteOptions::noconfirm(),
            &mut Vec::new(),
        )
        .unwrap();

        // oneview ビューを直接クエリして不整合をチェック
        // 同じIDなのに異なるNameまたは異なるRankを持つグループがあるか探す
        let sql = "
            SELECT item_id
            FROM oneview
            WHERE type = 'name' OR type = 'rank'
            GROUP BY item_id
            HAVING COUNT(DISTINCT label_str) > 1 OR COUNT(DISTINCT label_int) > 1
        ";

        let mut stmt = store.conn.prepare(sql).unwrap();
        let inconsistent_ids: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert!(
            inconsistent_ids.is_empty(),
            "Inconsistency found in oneview for IDs: {:?}. \
             Each item must have exactly one unique Name and Rank \
             across all its tag rows.",
            inconsistent_ids
        );
    }

    #[test]
    fn test_oneview_tag_sources_includes_tags_by_location() {
        assert!(TAG_SOURCES
            .iter()
            .any(|s| s.target == TargetTable::TagsByLocation));
    }

    #[test]
    fn test_oneview_spec_resolution_without_physical_sources_joins() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        let all_cols = registry.get_all_columns();
        OneView::recreate(
            &store.conn,
            &registry,
            &all_cols,
            None,
            &store.db_dir,
        )
        .unwrap();

        let sql: String = store
            .conn
            .query_row(
                "SELECT sql FROM duckdb_views() WHERE view_name = 'oneview'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!sql.contains("file_references.parquet"));
        assert!(!sql.contains("locations.parquet"));
    }
}
