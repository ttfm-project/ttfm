use crate::db::{Col, Tbl};
use crate::types::{Bitical, BiticalType, TagType, TypedTag};
use crate::util::{parquet_query, subquery, ExecuteSql};
use anyhow::Result;
use duckdb::Connection;
use sea_query::{
    CaseStatement, Expr, Order, Query, SelectStatement, SimpleExpr, UnionType,
    UpdateStatement, Value,
};

pub(crate) fn file_ref_rebind_update(
    tmp: Tbl,
    updates: &[(i64, Bitical, Option<i64>)],
) -> UpdateStatement {
    let fid_case: SimpleExpr = updates
        .iter()
        .fold(CaseStatement::new(), |acc, (id, fid, _)| {
            acc.case(
                Expr::col(Col::ItemId).eq(*id),
                fid.to_simple_expr().cast_as(BiticalType::Uuid),
            )
        })
        .finally(Expr::col(Col::FileId))
        .into();

    let btime_case: SimpleExpr = updates
        .iter()
        .fold(CaseStatement::new(), |acc, (id, _, bt)| {
            let val = match bt {
                Some(ns) => Expr::val(*ns).cast_as(BiticalType::Integer),
                None => crate::util::null_as(BiticalType::Integer),
            };
            acc.case(Expr::col(Col::ItemId).eq(*id), val)
        })
        .finally(Expr::col(Col::Btime))
        .into();

    Query::update()
        .table(tmp)
        .value(Col::FileId, fid_case)
        .value(Col::Btime, btime_case)
        .and_where(
            Expr::col(Col::ItemId)
                .is_in(updates.iter().map(|(id, _, _)| Value::from(*id))),
        )
        .to_owned()
}

pub(crate) struct UserTagDelete {
    pub(crate) item_id: i64,
    pub(crate) tag_type: String,
    pub(crate) value: Option<Bitical>,
}

pub(crate) fn rank_staging_query(updates: Vec<(i64, i64)>) -> SelectStatement {
    let mut q = Query::select();
    q.expr_as(Expr::val(None::<i64>), Col::ItemId)
        .expr_as(Expr::val(None::<i64>), Col::Rank)
        .and_where(Expr::val(1).eq(0));
    if !updates.is_empty() {
        let rows = Query::select()
            .column(sea_query::Asterisk)
            .from_values(updates, crate::db::Pronoun::Sub)
            .to_owned();
        q.union(UnionType::All, rows);
    }
    q
}

pub(crate) fn update_table_ranks(
    conn: &Connection,
    target: Tbl,
    staging: Tbl,
) -> Result<()> {
    let sub = Query::select()
        .column((staging, Col::Rank))
        .from(staging)
        .and_where(
            Expr::col((staging, Col::ItemId))
                .eq(Expr::col((target, Col::ItemId))),
        )
        .to_owned();
    let in_sub = Query::select()
        .column((staging, Col::ItemId))
        .from(staging)
        .to_owned();
    let mut q = Query::update();
    q.table(target)
        .value(Col::Rank, subquery(sub))
        .and_where(Expr::col((target, Col::ItemId)).in_subquery(in_sub));
    q.execute(conn)?;
    Ok(())
}

pub(crate) fn item_references_write(
    path: &str,
    inserts: Vec<(i64, Option<i64>, String)>,
    cascade_ids: &[i64],
) -> SelectStatement {
    let mut q = Query::select();
    q.column(Col::ItemId)
        .column(Col::Rank)
        .column(Col::ItemKind);
    q.from_subquery(parquet_query(path), Tbl::ItemReferences);
    if !cascade_ids.is_empty() {
        q.and_where(Expr::col(Col::ItemId).is_not_in(cascade_ids.to_vec()));
    }
    if !inserts.is_empty() {
        let values = Query::select()
            .column(sea_query::Asterisk)
            .from_values(inserts, crate::db::Pronoun::Sub)
            .to_owned();
        q.union(UnionType::All, values);
    }
    q.order_by(Col::ItemId, Order::Asc);
    q
}

pub(crate) fn definitions_write(
    path: &str,
    inserts: Vec<(i64, Option<i64>, String, String)>,
    cascade_ids: &[i64],
) -> SelectStatement {
    let mut q = Query::select();
    q.column(Col::ItemId)
        .column(Col::Rank)
        .column(Col::ItemKind)
        .column(Col::Definition);
    q.from_subquery(parquet_query(path), Tbl::Definitions);
    if !cascade_ids.is_empty() {
        q.and_where(Expr::col(Col::ItemId).is_not_in(cascade_ids.to_vec()));
    }
    if !inserts.is_empty() {
        let values = Query::select()
            .column(sea_query::Asterisk)
            .from_values(inserts, crate::db::Pronoun::Sub)
            .to_owned();
        q.union(UnionType::All, values);
    }
    q.order_by(Col::ItemId, Order::Asc);
    q
}

pub(crate) fn user_tags_write(
    path: &str,
    inserts: Vec<(i64, TypedTag)>,
    deletes: Vec<UserTagDelete>,
    cascade_ids: &[i64],
    casts: &[(TagType, BiticalType)],
) -> SelectStatement {
    let mut q = Query::select();
    q.column(Col::ItemId).column(Col::Type);

    let coalesce_expr = BiticalType::label_coalesce_expr();

    for target_col in BiticalType::to_columns() {
        if casts.is_empty() {
            q.column(target_col);
        } else {
            let col_bitical_type = BiticalType::from_col(target_col);
            let mut case_stmt = CaseStatement::new();
            for (tag_type, new_type) in casts {
                if new_type.to_column() == target_col {
                    case_stmt = case_stmt.case(
                        Expr::col(Col::Type).eq(tag_type.as_str()),
                        coalesce_expr.clone().cast_as(col_bitical_type),
                    );
                } else {
                    case_stmt = case_stmt.case(
                        Expr::col(Col::Type).eq(tag_type.as_str()),
                        crate::util::null_as(col_bitical_type),
                    );
                }
            }
            q.expr_as(case_stmt.finally(Expr::col(target_col)), target_col);
        }
    }

    let ut_sub = parquet_query(path);
    q.from_subquery(ut_sub, Tbl::UserTags);

    if !cascade_ids.is_empty() {
        q.and_where(Expr::col(Col::ItemId).is_not_in(cascade_ids.to_vec()));
    }

    for d in &deletes {
        let mut row_match = Expr::col(Col::ItemId)
            .eq(d.item_id)
            .and(Expr::col(Col::Type).eq(d.tag_type.clone()));
        if let Some(ref v) = d.value {
            let (col, val_expr) = v.to_col_expr();
            row_match = row_match.and(Expr::col(col).eq(val_expr));
        }
        q.and_where(row_match.not());
    }

    if !inserts.is_empty() {
        let rows: Vec<(
            i64,
            String,
            Option<String>,
            Option<i64>,
            Option<f64>,
            Option<bool>,
        )> = inserts
            .into_iter()
            .map(|(item_id, tag)| {
                let tag_type = tag.tag_type().to_string();
                let (ls, li, ld, lb) =
                    Bitical::to_eav_columns(Some(tag.value()));
                (item_id, tag_type, ls, li, ld, lb)
            })
            .collect();
        q.union(
            UnionType::All,
            Query::select()
                .column(sea_query::Asterisk)
                .from_values(rows, crate::db::Pronoun::Sub)
                .to_owned(),
        );
    }

    q.order_by(Col::Type, Order::Asc)
        .order_by(Col::LabelInt, Order::Asc)
        .order_by(Col::LabelStr, Order::Asc)
        .order_by(Col::ItemId, Order::Asc);
    q
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::save_parquet;
    use duckdb::Connection;
    use tempfile::tempdir;

    // 既存の user_tags.parquet を空スキーマで用意する。
    fn make_empty_user_tags(conn: &Connection, path: &std::path::Path) {
        conn.execute(
            &format!(
                "COPY (SELECT \
                    1::BIGINT AS item_id, \
                    'x'::VARCHAR AS type, \
                    'x'::VARCHAR AS label_str, \
                    1::BIGINT AS label_int, \
                    1.0::DOUBLE AS label_double, \
                    true AS label_bool \
                 WHERE FALSE) TO '{}' (FORMAT 'parquet')",
                path.to_string_lossy()
            ),
            [],
        )
        .unwrap();
    }

    // 既存の item_references.parquet を空スキーマで用意する。
    fn make_empty_item_references(conn: &Connection, path: &std::path::Path) {
        conn.execute(
            &format!(
                "COPY (SELECT \
                    1::BIGINT AS item_id, \
                    1::BIGINT AS rank, \
                    'x'::VARCHAR AS item_kind \
                 WHERE FALSE) TO '{}' (FORMAT 'parquet')",
                path.to_string_lossy()
            ),
            [],
        )
        .unwrap();
    }

    // 挿入内容は正しく反映される（少数件で実際に実行して確認）。
    #[test]
    fn item_ref_insert_rows_are_all_present() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("item_references.parquet");
        let conn = Connection::open_in_memory().unwrap();
        make_empty_item_references(&conn, &path);

        let inserts = vec![
            (1i64, None, "item".to_string()),
            (2i64, None, "item".to_string()),
            (3i64, None, "item".to_string()),
        ];
        let q = item_references_write(&path.to_string_lossy(), inserts, &[]);
        save_parquet(&conn, &q, &path, None).unwrap();

        let count: i64 = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM read_parquet('{}')",
                    path.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 3);
    }

    // user_tags_write と同じ理由（挿入行1件ごとの UNION ALL 分岐は分岐数に対して
    // 破滅的にスケールする）で、item_references_write でも分岐数が挿入件数に
    // 比例しないことを保証する。
    #[test]
    fn item_ref_union_all_branch_count_does_not_scale_with_insert_count() {
        fn union_all_count(n: usize) -> usize {
            let inserts: Vec<(i64, Option<i64>, String)> = (0..n as i64)
                .map(|i| (i, None, "item".to_string()))
                .collect();
            let q = item_references_write("dummy_path.parquet", inserts, &[]);
            let sql = q.to_string(sea_query::PostgresQueryBuilder);
            sql.matches("UNION ALL").count()
        }

        let small = union_all_count(3);
        let large = union_all_count(2000);
        assert_eq!(
            small, large,
            "UNION ALL branch count must not grow with the number of inserted rows"
        );
    }

    // 挿入内容は正しく反映される（少数件で実際に実行して確認）。
    #[test]
    fn insert_rows_are_all_present() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("user_tags.parquet");
        let conn = Connection::open_in_memory().unwrap();
        make_empty_user_tags(&conn, &path);

        let inserts = vec![
            (1i64, TypedTag::new("cate", "a")),
            (2i64, TypedTag::new("cate", "b")),
            (3i64, TypedTag::new("cate", "c")),
        ];
        let q =
            user_tags_write(&path.to_string_lossy(), inserts, vec![], &[], &[]);
        save_parquet(&conn, &q, &path, None).unwrap();

        let count: i64 = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM read_parquet('{}')",
                    path.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 3);
    }

    // 挿入行1件ごとに UNION ALL の分岐を1本積む実装だと、分岐数に対して
    // DuckDB のプランナ/オプティマイザのコストが破滅的に増大し、大量件数の
    // 一括タグ付けが現実的な時間・メモリで終わらなくなる（実機で25GiBの
    // メモリ上限到達を確認済み）。生成される SQL 中の UNION ALL 出現回数が
    // 挿入件数に比例して増えないことを、実行時間ではなく SQL の形そのもので保証する。
    #[test]
    fn union_all_branch_count_does_not_scale_with_insert_count() {
        fn union_all_count(n: usize) -> usize {
            let inserts: Vec<(i64, TypedTag)> = (0..n as i64)
                .map(|i| (i, TypedTag::new("cate", format!("v{i}"))))
                .collect();
            let q = user_tags_write(
                "dummy_path.parquet",
                inserts,
                vec![],
                &[],
                &[],
            );
            let sql = q.to_string(sea_query::PostgresQueryBuilder);
            sql.matches("UNION ALL").count()
        }

        let small = union_all_count(3);
        let large = union_all_count(2000);
        assert_eq!(
            small, large,
            "UNION ALL branch count must not grow with the number of inserted rows"
        );
    }

    #[test]
    fn test_user_tags_write_cast_migration() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("user_tags.parquet");
        let conn = Connection::open_in_memory().unwrap();
        make_empty_user_tags(&conn, &path);

        let inserts = vec![
            (1i64, TypedTag::new("score", "100")),
            (2i64, TypedTag::new("category", "alpha")),
        ];
        let q =
            user_tags_write(&path.to_string_lossy(), inserts, vec![], &[], &[]);
        save_parquet(&conn, &q, &path, None).unwrap();

        let casts = vec![(TagType::from("score"), BiticalType::Integer)];
        let q_cast = user_tags_write(
            &path.to_string_lossy(),
            vec![],
            vec![],
            &[],
            &casts,
        );
        save_parquet(&conn, &q_cast, &path, None).unwrap();

        let int_val: i64 = conn
            .query_row(
                &format!(
                    "SELECT label_int FROM read_parquet('{}') WHERE type = 'score'",
                    path.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(int_val, 100);

        let str_val: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT label_str FROM read_parquet('{}') WHERE type = 'score'",
                    path.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(str_val, None);
    }

    #[test]
    fn test_file_ref_rebind_update_sql_handles_some_and_none_btime() {
        let u1 = uuid::Uuid::from_u64_pair(1, 2);
        let u2 = uuid::Uuid::from_u64_pair(3, 4);
        let stmt = file_ref_rebind_update(
            Tbl::Target,
            &[
                (10, Bitical::Uuid(u1), Some(999)),
                (20, Bitical::Uuid(u2), None),
            ],
        );
        let sql = stmt.to_string(sea_query::PostgresQueryBuilder);
        assert!(sql.contains("UPDATE \"target\""));
        assert!(sql.contains("\"file_id\" = (CASE"));
        assert!(sql.contains("\"btime\" = (CASE"));
        assert!(sql.contains("999"));
        assert!(sql.contains("NULL"));
    }
}
