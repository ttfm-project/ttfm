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

use crate::tag::TagRegistry;
use crate::types::Rank;
use crate::util::{IdenExt, ParquetExt, SelectExt};
use sea_query::{CaseStatement, Condition, SimpleExpr};

/// システムにおける標準的なランク（優先度）の定義。
/// 数値が大きいほど、検索結果やカラム表示において優先されます。
pub struct SystemRank;

impl SystemRank {
    pub const NAME: Rank = 10;
    pub const SIZE: Rank = 8;
    pub const MTIME: Rank = 7;
    pub const PARENT_DIR: Rank = 6;
    pub const ITEM_KIND: Rank = 5;
    pub const DEFINITION: Rank = 4;
    pub const ITEMDATA: Rank = 3;
    pub const FILENAME: Rank = 2;
    pub const DEFAULT: Rank = 0;
    pub const PATH: Rank = -1;
    pub const ITEMFILE: Rank = -1;
}

/// TagRegistry の情報に基づき、ランク決定用の SQL 式を構築します。
///
/// # Arguments
/// * `registry` - タグ定義（名前とデフォルトランク）を持つレジストリ
/// * `guard_condition` - ランク付けルールを適用するための条件（例: `ItemKind == "type"`）
/// * `key_expr` - ランク決定のキーとなる値を持つ式（例: `Content`）
/// * `default_rank` - 条件に合致しない、またはキーに対応するランクがない場合のデフォルト値
pub fn build_rank_expr(
    registry: &TagRegistry,
    guard_condition: Condition,
    key_expr: impl Into<SimpleExpr>,
    default_rank: Rank,
) -> SimpleExpr {
    let key: SimpleExpr = key_expr.into();
    let mut key_case = CaseStatement::new();

    for (name, rank) in registry.iter_all_for_rank() {
        if rank != 0 {
            key_case = key_case.case(key.clone().eq(name), rank);
        }
    }

    let key_rank_expr = key_case.finally(default_rank);

    CaseStatement::new()
        .case(guard_condition, key_rank_expr)
        .finally(default_rank)
        .into()
}

/// IDを指定して優先度を設定します。
pub fn set_rank_by_id(
    store: &crate::db::Store,
    registry: &TagRegistry,
    id: i64,
    kind: crate::types::ItemKind,
    rank: i64,
) -> anyhow::Result<()> {
    batch_update_rank(store, &[id], kind, rank)?;
    let all_columns = registry.get_all_columns();
    let reader = crate::query::lens_reader::Reader::build(
        registry,
        crate::db::Tbl::_OneView,
    );
    crate::oneview::OneView::recreate(
        &store.conn,
        registry,
        &all_columns,
        reader,
        &store.db_dir,
    )?;
    crate::search::clear_cache(&store.db_dir);
    Ok(())
}

/// 全てのタグ型の優先度（RANK）を取得します。
pub fn get_type_ranks(
    store: &crate::db::Store,
) -> anyhow::Result<std::collections::HashMap<String, i64>> {
    use crate::db::{Col, Tbl};
    use crate::util;
    use sea_query::{Expr, PostgresQueryBuilder, Query};

    let path = store.path_for_target(crate::db::TargetTable::Definitions);
    if !path.exists() {
        return Ok(Default::default());
    }

    let query = Query::select()
        .column(Col::Definition)
        .column(Col::Rank)
        .from_subquery(
            util::parquet_query(&path.to_string_lossy()),
            Tbl::Definitions,
        )
        .and_where(Expr::col(Col::ItemKind).eq("type"))
        .to_string(PostgresQueryBuilder);

    let mut stmt = store.conn.prepare(&query)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;

    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (name, r) = row?;
        map.insert(name, r);
    }
    Ok(map)
}

pub(crate) fn batch_update_rank(
    store: &crate::db::Store,
    ids: &[i64],
    kind: crate::types::ItemKind,
    rank: i64,
) -> anyhow::Result<()> {
    use crate::db::TargetTable;
    use crate::types::ItemKind;
    if ids.is_empty() {
        return Ok(());
    }
    let target = match kind {
        ItemKind::File => TargetTable::FileReferences,
        ItemKind::Type | ItemKind::Tag => TargetTable::Definitions,
        ItemKind::Item | ItemKind::Volatile => TargetTable::ItemReferences,
    };
    batch_update_rank_for_target(store, ids, target, rank)
}

pub(crate) fn batch_update_rank_for_target(
    store: &crate::db::Store,
    ids: &[i64],
    target: crate::db::TargetTable,
    rank: i64,
) -> anyhow::Result<()> {
    let path = store.path_for_target(target);
    let tmp = crate::db::Tbl::Target;
    let staging = crate::db::Tbl::Item;
    let updates: Vec<(i64, i64)> = ids.iter().map(|id| (*id, rank)).collect();
    crate::edit::sql::rank_staging_query(updates)
        .create_table_as(&store.conn, staging)?;
    crate::util::parquet_query(&path.to_string_lossy())
        .create_table_as(&store.conn, tmp)?;
    crate::edit::sql::update_table_ranks(&store.conn, tmp, staging)?;
    sea_query::Query::select()
        .column(sea_query::Asterisk)
        .from(tmp)
        .order_by(crate::db::Col::ItemId, sea_query::Order::Asc)
        .to_owned()
        .save_parquet(&store.conn, &path)?;
    tmp.drop_table(&store.conn)?;
    staging.drop_table(&store.conn)?;
    Ok(())
}

/// 指定されたタグ名に対応するデフォルトランクを取得します。
pub fn get_rank_by_name(registry: &TagRegistry, name: &str) -> Rank {
    for (n, rank) in registry.iter_all_for_rank() {
        if n == name {
            return rank;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Col, Pronoun::*};
    use crate::tag::TagFunction;
    use sea_query::{Expr, PostgresQueryBuilder, Query};

    struct MockFunc {
        name: &'static str,
        rank: Rank,
    }
    impl TagFunction for MockFunc {
        fn name(&self) -> &str {
            self.name
        }
        fn default_rank(&self) -> Rank {
            self.rank
        }
    }

    fn create_registry() -> TagRegistry {
        let mut reg = TagRegistry::new();
        reg.register_plugin(MockFunc {
            name: "high",
            rank: 100,
        });
        reg.register_plugin(MockFunc {
            name: "low",
            rank: 1,
        });
        reg.register_plugin(MockFunc {
            name: "zero",
            rank: 0,
        });
        reg.register_plugin(MockFunc {
            name: "name",
            rank: 10,
        });
        reg.register_plugin(MockFunc {
            name: "kind",
            rank: 5,
        });
        reg
    }

    #[test]
    fn test_get_rank_by_name() {
        let reg = create_registry();
        assert_eq!(get_rank_by_name(&reg, "high"), 100);
        assert_eq!(get_rank_by_name(&reg, "low"), 1);
        assert_eq!(get_rank_by_name(&reg, "zero"), 0);
        assert_eq!(get_rank_by_name(&reg, "unknown"), 0); // Default for unknown

        // System defaults check
        assert_eq!(get_rank_by_name(&reg, "name"), 10);
        assert_eq!(get_rank_by_name(&reg, "kind"), 5);
    }

    #[test]
    fn test_build_rank_expr_sql_generation() {
        let reg = create_registry();

        // Build the expression
        // Guard: col("kind") = "type"
        // Key: col("definition")
        let expr = build_rank_expr(
            &reg,
            Condition::all().add(Expr::col(Kind).eq("type")),
            Expr::col(Col::Definition),
            0,
        );

        // Convert to SQL string for verification
        let sql = Query::select().expr(expr).to_string(PostgresQueryBuilder);

        // Verification
        // "SELECT CASE WHEN "kind" = 'type' THEN CASE ... END ELSE 0 END"
        assert!(sql.contains(r#"CASE WHEN ("kind" = 'type') THEN"#));

        // Verify inner cases (Registry items)
        assert!(sql.contains(r#"WHEN ("definition" = 'high') THEN 100"#));
        assert!(sql.contains(r#"WHEN ("definition" = 'low') THEN 1"#));

        // "zero" (rank 0) should NOT be in the CASE statement (optimization)
        assert!(!sql.contains(r#"WHEN ("definition" = 'zero'"#));

        // Verify system defaults
        assert!(sql.contains(r#"WHEN ("definition" = 'name') THEN 10"#));
    }

    #[test]
    fn test_system_rank_itemfile_is_minus_one() {
        assert_eq!(SystemRank::ITEMFILE, -1);
    }
}
