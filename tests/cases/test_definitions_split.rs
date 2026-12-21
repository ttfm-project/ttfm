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

use crate::cases::{find, one, setup, tag, untag};
use ttfm::db::TargetTable;
use ttfm::types::{ItemKind, Origin};

fn parquet_cols(store: &ttfm::db::Store, target: TargetTable) -> Vec<String> {
    let path = store.path_for_target(target);
    let sql = format!(
        "SELECT column_name FROM (DESCRIBE SELECT * FROM read_parquet('{}'))",
        path.to_string_lossy().replace('\'', "''")
    );
    let mut stmt = store.conn.prepare(&sql).unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn count_rows(store: &ttfm::db::Store, target: TargetTable) -> i64 {
    let path = store.path_for_target(target);
    store
        .conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM read_parquet('{}')",
                path.to_string_lossy().replace('\'', "''")
            ),
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn definitions_and_item_references_have_split_schemas_and_rows() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    assert_eq!(
        parquet_cols(&store, TargetTable::Definitions),
        ["item_id", "rank", "item_kind", "definition"]
    );
    assert_eq!(
        parquet_cols(&store, TargetTable::ItemReferences),
        ["item_id", "rank", "item_kind"]
    );

    tag(&store, &registry, "new::", "project:A").unwrap();
    tag(&store, &registry, "tag:\"project:A\"", "rank:5").unwrap();
    tag(&store, &registry, "type:project", "bitical_type:string").unwrap();

    assert_eq!(count_rows(&store, TargetTable::ItemReferences), 1);
    assert_eq!(count_rows(&store, TargetTable::Definitions), 2);

    let item = one(&store, &registry, "item_kind:item");
    assert_eq!(item.item_kind, ItemKind::Item);
    assert_eq!(item.origin(), Origin::User);

    let tag_def = one(&store, &registry, "tag:\"project:A\"");
    assert_eq!(tag_def.item_kind, ItemKind::Tag);
    assert_eq!(tag_def.origin(), Origin::User);
    assert_ne!(item.id, tag_def.id);

    let type_def = one(&store, &registry, "type:project");
    assert_eq!(type_def.item_kind, ItemKind::Type);
    assert_eq!(type_def.origin(), Origin::User);
    assert_ne!(item.id, type_def.id);
    assert_ne!(tag_def.id, type_def.id);

    // rank update and cascade delete route cleanly without colliding
    tag(&store, &registry, "item_kind:item", "rank:9").unwrap();
    assert_eq!(one(&store, &registry, "item_kind:item").rank, 9);
    assert_eq!(one(&store, &registry, "tag:\"project:A\"").rank, 5);

    untag(&store, &registry, "tag:\"project:A\"", "item_id:").unwrap();
    assert_eq!(count_rows(&store, TargetTable::ItemReferences), 1);
    assert_eq!(count_rows(&store, TargetTable::Definitions), 1);
    assert!(find(&store, &registry, "item_kind:item").len() == 1);
}

#[test]
fn builtin_offsets_keep_content_gap_and_append_new_types() {
    let (_store, registry, _d, _root) = setup(&["a.txt"]);
    assert_eq!(registry.builtin_offset("content"), None);
    assert_eq!(registry.builtin_name_for_offset(11), None);
    assert_eq!(registry.builtin_offset("name"), Some(12));
    assert_eq!(registry.builtin_offset("definition"), Some(28));
    assert_eq!(registry.builtin_offset("itemfile_type"), Some(29));
    assert_eq!(registry.builtin_offset("itemdata"), Some(30));
    assert_eq!(registry.builtin_offset("query"), Some(31));
}
