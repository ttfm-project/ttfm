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

use sea_query::PostgresQueryBuilder;
use ttfm::db::Src;
use ttfm::query::lens_resolver::{DefinitionStorage, Resolver};
use ttfm::query::sql::BuildPick;
use ttfm::tag::TagRegistry;

fn normalize_sql(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("( ", "(")
        .replace(" )", ")")
}

fn pick_sql(query: &str) -> String {
    let resolved = Resolver::new_nowarn(query, &TagRegistry::with_standard())
        .unwrap()
        .resolved_query;
    let optimized = ttfm::query::lens_optimizer::optimize(resolved);
    let stmt = ttfm::query::sql::PickNode::new(
        &Src::OneView,
        &optimized,
        &DefinitionStorage::default(),
    )
    .build_pick();
    normalize_sql(&stmt.to_string(PostgresQueryBuilder))
}

/// 集約 1 つにつき group 化は 1 回だけで、アイテムごとに集約し直さないこと。
fn assert_groups_once_per_aggregate(sql: &str, aggregates: &[&str]) {
    for aggregate in aggregates {
        assert_eq!(sql.matches(aggregate).count(), 1, "{aggregate}: {sql}");
    }
    assert_eq!(sql.matches("GROUP BY").count(), aggregates.len(), "{sql}");
    assert_eq!(
        sql.matches(r#"GROUP BY "pivot"."key0""#).count(),
        aggregates.len(),
        "{sql}"
    );
}

const COUNT: &str = r#"COUNT(DISTINCT "deduped"."val")"#;
const SUM: &str = r#"SUM("deduped"."val")"#;
const SIZES: &str = r#"SELECT DISTINCT "item_id", "label_int" AS "val""#;

#[test]
fn test_build_optimized_projection_sql_logical() {
    let sql = pick_sql(
        "parentdir: &: (count(extension:rs) > 0) & parentdir: &: (sum(size:) > 1000)",
    );
    assert_groups_once_per_aggregate(&sql, &[COUNT, SUM]);
    assert!(sql.contains(SIZES), "{sql}");
    assert!(sql.contains(r#"WHERE "nvalue" > 0"#), "{sql}");
    assert!(sql.contains(r#"WHERE "nvalue" > 1000"#), "{sql}");
}

#[test]
fn test_build_optimized_projection_sql_arithmetic() {
    let sql = pick_sql(
        "(((parentdir: &: count(extension:rs))) / ((parentdir: &: count()))) :> 100",
    );
    assert_eq!(sql.matches(COUNT).count(), 2, "{sql}");
    assert_eq!(sql.matches("GROUP BY").count(), 2, "{sql}");
    assert!(
        sql.contains(r#"ON "term0"."key0" = "term1"."key0""#),
        "{sql}"
    );
    assert!(sql.ends_with(r#"WHERE "nvalue" > 100"#), "{sql}");
}

#[test]
fn test_build_optimized_projection_sql_comparison() {
    let sql = pick_sql(
        "((parentdir: &: count(size:))) := ((parentdir: &: sum(size:)))",
    );
    assert_groups_once_per_aggregate(&sql, &[COUNT, SUM]);
    assert_eq!(sql.matches(SIZES).count(), 2, "{sql}");
    assert!(
        sql.ends_with(r#"WHERE "L"."nvalue" = "R"."nvalue""#),
        "{sql}"
    );
}
