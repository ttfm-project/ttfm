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

use tempfile::TempDir;
use ttfm::{
    db::Store,
    edit::{
        edit,
        write::{write, TagOp, WriteAction},
        EditOp, WriteOptions,
    },
    indexing::Indexer,
    rank::SystemRank,
    response::Item,
    tag::{TagFunction, TagRegistry},
    types::{BiticalType, ItemId, ItemKind, Origin, SType, TagType, TypedTag},
    SearchOptions,
};

fn setup() -> (Store, TagRegistry, TempDir) {
    crate::cases::raise_fd_limit();
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("foo.txt"), "content").unwrap();

    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    (store, registry, dir)
}

// `type:*` は型定義アイテムをフラットリストで返すべき: 組み込み登録型は固定
// Sys id の Stored、データ中で使用中のユーザー定義タグの型は Volatile として
// 両方を含む。
#[test]
fn type_includes_builtin_and_user_defined_types() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // (b) の準備: project:x を付与。edit 経由なので type 定義行は作られない。
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    // (a) 組み込み登録型（hash）が固定 Sys id の Stored で載る。未登録なので rank は default_rank - 20。
    let hash_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: query should include built-in type 'hash'");
    assert!(
        hash_item.id.is_stored(),
        "hash should be Stored with a fixed Sys id (built-in type definition)"
    );
    assert_eq!(
        ttfm::types::Origin::within(hash_item.id.as_i64()),
        ttfm::types::Origin::Builtin,
    );
    assert_eq!(
        hash_item.rank,
        ttfm::rank::get_rank_by_name(&registry, "hash") - 20,
        "unregistered hash rank is the registry default_rank minus 20"
    );

    // (b) ユーザー定義タグの型（project）が Volatile で載る
    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("type: query should include user-defined tag type 'project'");
    assert!(
        !project_item.id.is_stored(),
        "project type should not be Stored (no definition row was ever created)"
    );

    Ok(())
}

// `tag:*` は全 tag 定義アイテムを返すべき: ユーザーが実際に付与したタグ
// （実体化されていない Volatile 合成）を含む。
#[test]
fn tag_includes_used_tag_definitions() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:*",
        SearchOptions::default(),
    )?;

    let tag_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project:x")
        .expect("tag: query should include used tag 'project:x'");
    assert!(
        !tag_item.id.is_stored(),
        "project:x should not be Stored (no definition row was ever created)"
    );

    Ok(())
}

// 定義アイテムが Stored（write で実体化済み）の場合、type: query はその
// Stored 行だけを返すべきで、同名の Volatile 合成と重複してはいけない。
#[test]
fn type_prefers_stored_definition_over_volatile_duplicate() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup();

    let resp = write(
        &store,
        &registry,
        vec![WriteAction::Add {
            item: ItemId::Volatile(0),
            kind: ttfm::types::ItemKind::Type,
            tags: vec![
                TagOp::Append(TypedTag::new(SType::ItemKind, "type")),
                TagOp::Append(TypedTag::new(SType::Definition, "hash")),
                TagOp::Append(TypedTag::new(SType::Rank, 999)),
            ],
        }],
        None,
    )?;
    let stored_id = resp.new_item_ids[0];

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let hash_items: Vec<_> = results
        .results
        .iter()
        .filter(|r| r.raw_repr() == "hash")
        .collect();
    assert_eq!(
        hash_items.len(),
        1,
        "hash should appear exactly once (Stored, not duplicated by Volatile), got {:?}",
        hash_items
    );
    assert!(
        !hash_items[0].id.is_volatile(),
        "hash should be Stored after materialization"
    );
    assert_eq!(hash_items[0].id, ItemId::from(stored_id));
    assert_eq!(
        hash_items[0].rank, 999,
        "hash rank should be the Stored (user-edited) rank, not the registry default"
    );

    Ok(())
}

// Step 9.1: Stored 定義行にユーザーが付けたタグ（実 EAV タグ）は、
// type:* の表示に実タグとして出るべき。
#[test]
fn type_stored_row_shows_user_attached_tags() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let resp = write(
        &store,
        &registry,
        vec![WriteAction::Add {
            item: ItemId::Volatile(0),
            kind: ttfm::types::ItemKind::Type,
            tags: vec![
                TagOp::Append(TypedTag::new(SType::ItemKind, "type")),
                TagOp::Append(TypedTag::new(SType::Definition, "hash")),
                TagOp::Append(TypedTag::new(SType::Rank, 999)),
            ],
        }],
        None,
    )?;
    let stored_id = resp.new_item_ids[0];

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &format!("item_id:{stored_id}"),
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let hash_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("hash should still be in the type: result");
    assert!(
        hash_item
            .get_all_values("project")
            .contains(&"x".to_string()),
        "Stored definition item's user-attached tag should be visible \
         in type:* display, got tags: {:?}",
        hash_item.tags
    );

    Ok(())
}

// type:* の Volatile 行には type:"type" タグが合成されるべき。
// (組み込み型は Step 4 以降 Sys id の Stored になるため、Volatile のままの
// データ中で使用中の型（project）を例に使う。)
#[test]
fn type_volatile_items_get_type_instance_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("project should be in the type: result as Volatile");
    assert!(!project_item.id.is_stored());
    assert!(
        project_item.get_all_values("type").contains(&"type".to_string()),
        "Volatile type-definition item should carry type:\"type\", got tags: {:?}",
        project_item.tags
    );

    Ok(())
}

// tag:* の Volatile 行には type:"tag" タグが合成されるべき。
#[test]
fn tag_volatile_items_get_type_instance_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:*",
        SearchOptions::default(),
    )?;

    let tag_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project:x")
        .expect("project:x should be in the tag: result as Volatile");
    assert!(!tag_item.id.is_stored());
    assert!(
        tag_item.get_all_values("type").contains(&"tag".to_string()),
        "Volatile tag-definition item should carry type:\"tag\", got tags: {:?}",
        tag_item.tags
    );

    Ok(())
}

// type:* の Volatile 行には name タグ（型名）が tags.entries に
// 実体として乗るべき（representative 経由の get_all_values フォールバックに
// 頼らず、iter_type_groups のカラム検出が使う経路そのものを検証する）。
// (組み込み型は Step 4 以降 Sys id の Stored になるため、Volatile のままの
// データ中で使用中の型（project）を例に使う。)
#[test]
fn type_volatile_items_get_name_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("project should be in the type: result as Volatile");
    assert!(
        project_item.tags.entries.iter().any(|e| {
            e.typed_tag.tag_type() == TagType::from("name") && e.typed_tag.as_str() == "project"
        }),
        "Volatile type-definition item should have a real name tag entry, got tags: {:?}",
        project_item.tags
    );

    Ok(())
}

// tag:* の Volatile 行にも同様に name タグが tags.entries に乗るべき。
#[test]
fn tag_volatile_items_get_name_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:*",
        SearchOptions::default(),
    )?;

    let tag_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project:x")
        .expect("project:x should be in the tag: result as Volatile");
    assert!(
        tag_item.tags.entries.iter().any(|e| {
            e.typed_tag.tag_type() == TagType::from("name")
                && e.typed_tag.as_str() == "project:x"
        }),
        "Volatile tag-definition item should have a real name tag entry, got tags: {:?}",
        tag_item.tags
    );

    Ok(())
}

// バグA: Or の一方の枝が type: プロジェクション、もう一方が定義参照の完全一致検索
// （未登録の値）の場合、完全一致検索側が合成する Volatile 行が fetch の src 再結合で
// 脱落してはいけない。
#[test]
fn definition_ref_exact_match_survives_or_with_projection() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup();

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type: | type:\"nosuchtype\"",
        SearchOptions::default(),
    )?;

    let nosuchtype_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "nosuchtype")
        .expect(
            "Or should include the Volatile row synthesized by the exact-match branch",
        );
    assert!(
        !nosuchtype_item.id.is_stored(),
        "nosuchtype should not be Stored (never registered as a definition row)"
    );

    Ok(())
}

// バグA (glob検索側): Or の一方の枝が type:* の glob検索、もう一方が未登録の
// 完全一致検索の場合も同様に脱落してはいけない。
#[test]
fn definition_ref_exact_match_survives_or_with_glob_search(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:* | type:\"nosuchtype\"",
        SearchOptions::default(),
    )?;

    let nosuchtype_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "nosuchtype")
        .expect(
            "Or should include the Volatile row synthesized by the exact-match branch",
        );
    assert!(!nosuchtype_item.id.is_stored());

    Ok(())
}

// Step 7: count(type:*) は type: の列挙アイテム数（type:* の fetch 結果件数）と
// 一致すべき。
#[test]
fn count_type_matches_enumeration_row_count() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let enum_results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let expected = enum_results.results.len();

    let count_results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "count(type:*)",
        SearchOptions::default(),
    )?;
    let val: f64 = count_results.results[0].raw_repr().parse()?;

    assert_eq!(val as usize, expected);

    Ok(())
}

// Step 7: count(type:"nosuchtype") は未登録値の完全一致検索が合成する Volatile
// 行1件を数えるべき。
#[test]
fn count_type_exact_match_unregistered_value_is_one() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "count(type:\"nosuchtype\")",
        SearchOptions::default(),
    )?;
    let val: f64 = results.results[0].raw_repr().parse()?;

    assert_eq!(val as usize, 1);

    Ok(())
}

// Step 7: count(type:* | extension:rs) は type: の distinct 型数と
// extension:rs にマッチする実アイテム数の和（両者は素な集合）になるべき。
#[test]
fn count_definition_ref_mixed_or_with_projection() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("files");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join("foo.txt"), "content")?;
    std::fs::write(root.join("a.rs"), "fn main() {}")?;
    std::fs::write(root.join("b.rs"), "fn main() {}")?;

    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir)?;
    Indexer::new(&store, &registry).initialize_tables()?;
    Indexer::new(&store, &registry).run_single(&root, None, false)?;

    let type_count = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?
    .results
    .len();

    let rs_count = ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:rs",
        SearchOptions::default(),
    )?
    .results
    .len();

    let count_results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "count(type:* | extension:rs)",
        SearchOptions::default(),
    )?;
    let val: f64 = count_results.results[0].raw_repr().parse()?;

    assert_eq!(val as usize, type_count + rs_count);

    Ok(())
}

// Plan: 定義アイテムの id 区画 — Step 1(a)
// 組み込み型（hash）は type:* に Sys(x) の Stored id で載り、
// 同一クエリを2回実行しても id が変わらない（列挙順固定・安定性）。
#[test]
fn builtin_type_appears_as_stable_sys_stored_id() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let first = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let hash_first = first
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: query should include built-in type 'hash'");
    assert!(
        hash_first.id.is_stored(),
        "built-in type 'hash' should be Stored with a fixed Sys id, got {:?}",
        hash_first.id
    );
    assert_eq!(
        ttfm::types::Origin::within(hash_first.id.as_i64()),
        ttfm::types::Origin::Builtin,
        "built-in type 'hash' id should live in the Builtin block"
    );

    let second = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let hash_second = second
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: query should include built-in type 'hash'");
    assert_eq!(
        hash_first.id, hash_second.id,
        "built-in type 'hash' id should be stable across repeated queries"
    );

    Ok(())
}

// Plan: 定義アイテムの id 区画 — Step 1(b)
// データ中で使用中の型（例: project）は従来通り Volatile のまま。
#[test]
fn used_type_remains_volatile() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("type: query should include user-defined tag type 'project'");
    assert!(
        !project_item.id.is_stored(),
        "source-3 type 'project' should remain not-Stored"
    );

    Ok(())
}

// Plan: 定義アイテムの id 区画 — Step 4
// 組み込み型（hash）は固定 Sys id を持ち Stored になるが、まだ実体化（write）
// されていない限りは実 EAV 行を持たない。tags は type:/name: の合成のままで
// あるべきで、実 EAV への LEFT JOIN が空になって tags が空リストに落ちては
// いけない（Stored/Volatile の判別に item_id の非NULL性ではなく
// Volatile CTE 由来フラグを使うことの直接的な検証）。
#[test]
fn builtin_type_stored_via_sys_id_still_gets_synthetic_tags(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let hash_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: query should include built-in type 'hash'");
    assert!(hash_item.id.is_stored());
    assert!(
        hash_item
            .get_all_values("type")
            .contains(&"type".to_string()),
        "built-in Stored (Sys id) type-definition item should still carry \
         synthetic type:\"type\", got tags: {:?}",
        hash_item.tags
    );
    assert!(
        hash_item.tags.entries.iter().any(|e| {
            e.typed_tag.tag_type() == TagType::from("name")
                && e.typed_tag.as_str() == "hash"
        }),
        "built-in Stored (Sys id) type-definition item should still carry \
         a synthetic name tag entry, got tags: {:?}",
        hash_item.tags
    );

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "type:hash",
            edit_query: Some("memo:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let edited = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:hash",
        SearchOptions::default(),
    )?;
    let edited = &edited.results[0];
    assert_eq!(edited.get_all_values("memo"), ["x"]);
    assert_eq!(edited.get_all_values("type"), ["type"]);

    Ok(())
}

// Step 5/6: 定義アイテムの合成行は fetch 時に区画（Origin）を判定する。
// 組み込み（Sys id）は最初から Stored なので id 自体から Builtin と分かる。
// データ中で使用中の型・プラグイン型は Settling(Origin, _) になり、
// 内部信号である origin: タグ自体は res.tags には残らない（Rust 側では
// ItemId::Stored/Settling が区画を代用するため、タグとして露出する必要がない）。
#[test]
fn builtin_type_origin_is_derivable_from_stored_id() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let hash_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: query should include built-in type 'hash'");
    assert!(hash_item.id.is_stored());
    assert_eq!(
        ttfm::types::Origin::within(hash_item.id.as_i64()),
        ttfm::types::Origin::Builtin
    );
    assert!(
        !hash_item
            .tags
            .entries
            .iter()
            .any(|e| e.typed_tag.tag_type() == TagType::from("origin")),
        "origin should not be exposed as a tag, got tags: {:?}",
        hash_item.tags
    );

    Ok(())
}

#[test]
fn used_type_settles_into_user_block() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("type: query should include user-defined tag type 'project'");
    assert!(matches!(
        project_item.id,
        ttfm::types::ItemId::Settling(ttfm::types::Origin::User, _)
    ));
    assert!(
        !project_item
            .tags
            .entries
            .iter()
            .any(|e| e.typed_tag.tag_type() == TagType::from("origin")),
        "origin should not be exposed as a tag, got tags: {:?}",
        project_item.tags
    );

    Ok(())
}

// プラグイン登録型（register_plugin、固定 Sys id を持たない）は Plugin 区画へ settle される。
#[test]
fn plugin_type_settles_into_plugin_block() -> anyhow::Result<()> {
    let (store, mut registry, _dir) = setup();

    struct MockPluginType;
    impl TagFunction for MockPluginType {
        fn name(&self) -> &str {
            "qtest"
        }
    }
    registry.register_plugin(MockPluginType);

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let qtest_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "qtest")
        .expect("type: query should include plugin-registered type 'qtest'");
    assert!(matches!(
        qtest_item.id,
        ttfm::types::ItemId::Settling(ttfm::types::Origin::Plugin, _)
    ));
    assert!(
        !qtest_item
            .tags
            .entries
            .iter()
            .any(|e| e.typed_tag.tag_type() == TagType::from("origin")),
        "origin should not be exposed as a tag, got tags: {:?}",
        qtest_item.tags
    );

    Ok(())
}

// Step 6: 組み込み型を編集すると、同じ固定 Sys id のまま Stored 化される
// （id は不変。§4 の指定 id での insert）。
#[test]
fn builtin_type_edit_materializes_with_stable_sys_id() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let before = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let hash_before = before
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: should include built-in 'hash'");
    assert_eq!(
        hash_before.item_kind,
        ItemKind::Type,
        "built-in 'hash' has a fixed Sys id and is Stored by spec even before materialization"
    );
    let sys_id = hash_before.id;

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "type:\"hash\"",
            edit_query: Some("rank:5"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let after = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let hash_after = after
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect(
            "type: should still include built-in 'hash' after materialization",
        );

    assert_eq!(
        hash_after.id, sys_id,
        "materialization must keep the same fixed Sys id"
    );
    assert_eq!(
        hash_after.item_kind,
        ItemKind::Type,
        "should now be a real Stored 'type' item, not Volatile"
    );
    assert_eq!(hash_after.rank, 5);

    Ok(())
}

// DB 未登録の組み込み型（固定 Sys id）は仕様上 Stored であり、item_kind は
// 'type' であるべき（'volatile' ではない）。TypedTag から抽出された使用中の型
// （Settling）は Volatile のまま。
#[test]
fn builtin_type_item_kind_is_type_without_db_row() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // 使用中の型（Settling）の対照例として project:x を付与
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    let hash_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "hash")
        .expect("type: query should include built-in type 'hash'");
    assert_eq!(
        hash_item.item_kind,
        ItemKind::Type,
        "built-in type with a fixed Sys id is Stored by spec; item_kind must be 'type'"
    );

    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("type: query should include used type 'project'");
    assert_eq!(
        project_item.item_kind,
        ItemKind::Volatile,
        "used type extracted from TypedTags is Volatile (Settling)"
    );

    Ok(())
}

// `type:*` の検索結果は TypeFn の優先 Order（item_id 降順、区画をまたぐ生 id 順）
// で並ぶべき。id 未確定（Settling）の行は item_id を持たないため末尾に載る。
#[test]
fn type_results_are_ordered_by_item_id_desc() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // id 未確定（Settling）の対照例として project:x を付与
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;

    // Stored（固定 Sys id の組み込み）は生 id の降順で並ぶ
    let stored_ids: Vec<i64> = results
        .results
        .iter()
        .filter(|r| r.id.is_stored())
        .map(|r| r.id.as_i64())
        .collect();
    assert!(!stored_ids.is_empty());
    assert!(
        stored_ids.windows(2).all(|w| w[0] > w[1]),
        "stored ids must be in descending raw-id order, got: {:?}",
        stored_ids
    );

    // id 未確定（Settling）の行は Stored の後に載る
    let last_stored = results
        .results
        .iter()
        .rposition(|r| r.id.is_stored())
        .unwrap();
    let first_non_stored = results
        .results
        .iter()
        .position(|r| !r.id.is_stored())
        .expect("used type 'project' should be included as Settling");
    assert!(
        last_stored < first_non_stored,
        "Settling rows (no item_id yet) must come after all Stored rows"
    );

    Ok(())
}

// データ中で使用中の型を編集すると、従来通り User 区画に採番される（回帰確認）。
#[test]
fn used_type_edit_materializes_in_user_block() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "type:\"project\"",
            edit_query: Some("rank:5"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let project_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "project")
        .expect("type: should still include 'project' after materialization");

    assert!(project_item.id.is_stored());
    assert_eq!(
        ttfm::types::Origin::within(project_item.id.as_i64()),
        ttfm::types::Origin::User
    );
    assert_eq!(project_item.rank, 5);

    Ok(())
}

// プラグイン登録型を編集すると、Plugin 区画から動的採番される。
#[test]
fn plugin_type_edit_materializes_in_plugin_block() -> anyhow::Result<()> {
    let (store, mut registry, _dir) = setup();

    struct MockPluginType;
    impl TagFunction for MockPluginType {
        fn name(&self) -> &str {
            "qtest"
        }
    }
    registry.register_plugin(MockPluginType);

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "type:\"qtest\"",
            edit_query: Some("rank:5"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    let qtest_item = results
        .results
        .iter()
        .find(|r| r.raw_repr() == "qtest")
        .expect("type: should still include 'qtest' after materialization");

    assert!(qtest_item.id.is_stored());
    assert_eq!(
        ttfm::types::Origin::within(qtest_item.id.as_i64()),
        ttfm::types::Origin::Plugin
    );
    assert_eq!(qtest_item.rank, 5);

    Ok(())
}

// Step 7: Nest 文脈内の count(type:*) はグループに依存しない定数（type: は
// group ごとに変わらない）になり、意味論としては正しいが count(type:) との
// 混同が起きやすいため誘導 warning を出すべき。
#[test]
fn count_type_in_nest_context_emits_guidance_warning() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let mut warnings: Vec<ttfm::query::error::Warning> = Vec::new();
    ttfm::search::search(
        &store,
        &registry,
        "parentdir: &: count(type:*)",
        SearchOptions::default(),
        &mut warnings,
    )?;

    assert!(
        warnings.iter().any(|w| w.0.contains("count(type:)")),
        "expected a guidance warning mentioning count(type:), got {:?}",
        warnings
    );

    Ok(())
}

#[test]
fn test_origin_builtin_and_system_search_does_not_contain_user_or_plugin_types(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // ユーザー定義タグ (project:x) を付与することで、DB 上に user origin のタグ行を存在させる
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // 1. origin:builtin の検証
    let results_builtin = ttfm::search::search_nowarn(
        &store,
        &registry,
        "origin:builtin",
        SearchOptions::default(),
    )?;
    for item in &results_builtin.results {
        let labels = item.get_all_labels(&ttfm::types::TagType::Base(
            ttfm::types::SType::Origin,
        ));
        assert!(!labels.is_empty(), "each item must have an origin label");
        let origin_str = labels[0].as_str();
        assert_eq!(
            origin_str, "builtin",
            "expected origin: builtin, but got item with origin: {} (name: {:?})",
            origin_str, item.representative
        );
    }

    // 2. origin:system の検証 (system 由来のみ: builtin, file, plugin)
    let results_system = ttfm::search::search_nowarn(
        &store,
        &registry,
        "origin:system",
        SearchOptions::default(),
    )?;
    for item in &results_system.results {
        let labels = item.get_all_labels(&ttfm::types::TagType::Base(
            ttfm::types::SType::Origin,
        ));
        assert!(!labels.is_empty(), "each item must have an origin label");
        let origin_str = labels[0].as_str();
        assert!(
            origin_str == "builtin" || origin_str == "file" || origin_str == "plugin",
            "expected origin: builtin/file/plugin, but got item with origin: {} (name: {:?})",
            origin_str, item.representative
        );
    }

    Ok(())
}

// 定義アイテム二重表示バグ:
// - 問題1: プラグイン型を実体化(materialize)すると、oneview が
//   item_references の item_kind/content 列を unpivot した合成行が
//   Plugin origin 判定に紛れ込み、builtin の Stored 定義（content/item_kind 等）
//   と重複するスプリアスな Volatile 行が生まれうる。レジストリ登録名は同名の
//   二重登録ができないはずなので、search "origin:*" の結果にレジストリ登録名が
//   複数回出現してはいけない（特定の2名に限らず、登録名全体で確認する）。
// - 問題2: OriginFn::expand は Or([ColumnMatch(origin), DefinitionRef]) を
//   生成するため、定義が materialize されると同じ item が物理行
//   （ColumnMatch枝）と定義行（DefinitionRef枝）の両方にマッチし、
//   UNION で重複排除されず同一 item_id が2行表示されうる。
#[test]
fn origin_search_has_no_duplicate_registered_definition_names(
) -> anyhow::Result<()> {
    let (store, mut registry, _dir) = setup();

    struct MockPluginType;
    impl TagFunction for MockPluginType {
        fn name(&self) -> &str {
            "qtest"
        }
    }
    registry.register_plugin(MockPluginType);

    // プラグイン型 qtest を実体化。
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "type:\"qtest\"",
            edit_query: Some("rank:5"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "origin:*",
        SearchOptions::default(),
    )?;

    for (name, _rank) in registry.iter_all_for_rank() {
        let matches: Vec<_> = results
            .results
            .iter()
            .filter(|r| r.raw_repr() == name)
            .collect();
        assert!(
            matches.len() <= 1,
            "registered name {:?} should not appear more than once \
             (registry names cannot be double-registered), got {:?}",
            name,
            matches
        );
    }

    let mut seen: std::collections::HashSet<ItemId> =
        std::collections::HashSet::new();
    for r in &results.results {
        assert!(
            seen.insert(r.id),
            "item {:?} should appear at most once in origin:* results",
            r.id
        );
    }

    Ok(())
}

// `type:` の glob検索結果に、実在しない型定義アイテムが混入してはいけない。
// （TypeFn::expand が origin 推測用に押し込んでいたダミー candidate が
// 定数行として UNION され、検索結果に漏れていたバグの回帰テスト）
#[test]
fn type_glob_does_not_include_nonexistent_types() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    for query in ["type:*", "type:__*"] {
        let results = ttfm::search::search_nowarn(
            &store,
            &registry,
            query,
            SearchOptions::default(),
        )?;
        assert!(
            results
                .results
                .iter()
                .all(|r| !r.raw_repr().starts_with("__dummy")),
            "{} must not include a dummy type item, got: {:?}",
            query,
            results
                .results
                .iter()
                .map(|r| r.raw_repr())
                .collect::<Vec<_>>()
        );
    }

    Ok(())
}

fn setup_with_files(names: &[&str]) -> (Store, TagRegistry, TempDir) {
    crate::cases::raise_fd_limit();
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(&root).unwrap();
    for name in names {
        std::fs::write(root.join(name), "content").unwrap();
    }

    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    (store, registry, dir)
}

// ──────────────────────────────────────────────
// Type Definition Customization & Tag Cast
// ──────────────────────────────────────────────

#[test]
fn custom_type_display_unit_formats_output() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("quota:1048576"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:quota",
            edit_query: Some("display_unit:binary"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    reg.load_type_configs(&store)?;
    let res = ttfm::search::search_nowarn(
        &store,
        &reg,
        "filename:a.txt",
        SearchOptions::default(),
    )?;
    let raw_quota = &res.results[0].get_all_values("quota")[0];
    assert_eq!(reg.format_display("quota", raw_quota), "1.00MiB");
    Ok(())
}

#[test]
fn custom_type_strategy_replaces_previous_tag() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:status",
            edit_query: Some("strategy:replace"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("status:wip"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("status:done"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let res = ttfm::search::search_nowarn(
        &store,
        &reg,
        "filename:a.txt",
        SearchOptions::default(),
    )?;
    assert_eq!(
        res.results[0].get_all_values("status"),
        vec!["done".to_string()]
    );
    Ok(())
}

#[test]
fn type_mismatch_produces_helpful_error_message() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("score:100"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some(r#"score:"high""#),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("type 'score' is integer"));
    assert!(err.to_string().contains("change type definition"));
    Ok(())
}

#[test]
fn builtin_type_rejects_structural_metadata_override() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:path",
            edit_query: Some("strategy:append"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("cannot modify strategy of built-in/plugin type"));
    Ok(())
}

#[test]
fn cast_fails_atomically_reporting_invalid_labels() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt", "b.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some(r#"score:"100""#),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:b.txt",
            edit_query: Some(r#"score:"invalid""#),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:integer"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("invalid"));

    let ut_path = store.path_for_target(ttfm::TargetTable::UserTags);
    let count: i64 = store.conn.query_row(
        &format!(
            "SELECT count(*) FROM read_parquet('{}') WHERE type = 'score' AND label_int = 100",
            ut_path.to_string_lossy()
        ),
        [],
        |r| r.get(0),
    )?;
    assert_eq!(count, 0);

    let type_count: i64 = store.conn.query_row(
        &format!(
            "SELECT count(*) FROM read_parquet('{}') WHERE type = 'bitical_type' AND label_str = 'integer'",
            ut_path.to_string_lossy()
        ),
        [],
        |r| r.get(0),
    )?;
    assert_eq!(type_count, 0);

    Ok(())
}

#[test]
fn cast_migrates_column_storage_on_success() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some(r#"score:"100""#),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:integer"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let ut_path = store.path_for_target(ttfm::TargetTable::UserTags);
    let count: i64 = store.conn.query_row(
        &format!(
            "SELECT count(*) FROM read_parquet('{}') WHERE type = 'score' AND label_int = 100",
            ut_path.to_string_lossy()
        ),
        [],
        |r| r.get(0),
    )?;
    assert_eq!(count, 1);

    Ok(())
}

#[test]
fn multiple_type_cast_in_single_command_is_rejected() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:*",
            edit_query: Some("bitical_type:integer"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("multiple type cast is not supported"));
    Ok(())
}

#[test]
fn multiple_type_cast_error_lists_changing_types() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("lvl:1 memo2:2"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:lvl",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:memo2",
            edit_query: Some("bitical_type:integer"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:lvl | type:memo2",
            edit_query: Some("bitical_type:string"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("multiple type cast is not supported in a single command")
            && err.contains("changing bitical_type:")
            && err.contains("lvl")
            && err.contains("memo2"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn single_changing_cast_with_unset_string_type_succeeds() -> anyhow::Result<()>
{
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("score:10 status:open"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score | type:status",
            edit_query: Some("bitical_type:string"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    Ok(())
}

#[test]
fn cast_to_uuid_is_rejected() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    let valid_uuid = "550e8400-e29b-41d4-a716-446655440000";
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some(&format!(r#"my_id:"{}""#, valid_uuid)),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let res = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:my_id",
            edit_query: Some("bitical_type:uuid"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    );
    assert!(res.is_err(), "Casting to uuid must be rejected");

    Ok(())
}

#[test]
fn meta_tag_multiple_edits_replace_previous_value() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:quota",
            edit_query: Some("display_unit:binary"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // 2回目の設定（si に変更）
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:quota",
            edit_query: Some("display_unit:si"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let ut_path = store.path_for_target(ttfm::TargetTable::UserTags);
    let count: i64 = store.conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM read_parquet('{}') WHERE type = 'display_unit'",
            ut_path.to_string_lossy()
        ),
        [],
        |r| r.get(0),
    )?;
    // 重複せず1行だけ残っていること
    assert_eq!(count, 1);

    let val: String = store.conn.query_row(
        &format!(
            "SELECT label_str FROM read_parquet('{}') WHERE type = 'display_unit'",
            ut_path.to_string_lossy()
        ),
        [],
        |r| r.get(0),
    )?;
    assert_eq!(val, "si");

    Ok(())
}

#[test]
fn double_type_accepts_integer_literal_and_promotes() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // 整数リテラル 100 を付与
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("score:100"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let ut_path = store.path_for_target(ttfm::TargetTable::UserTags);
    let dbl_val: f64 = store.conn.query_row(
        &format!(
            "SELECT label_double FROM read_parquet('{}') WHERE type = 'score'",
            ut_path.to_string_lossy()
        ),
        [],
        |r| r.get(0),
    )?;
    assert_eq!(dbl_val, 100.0);

    Ok(())
}

#[test]
fn cast_builtin_type_fails_early_with_forbidden_error() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:size",
            edit_query: Some("bitical_type:integer"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();

    assert!(
        err.to_string()
            .contains("cannot modify bitical_type of built-in/plugin type"),
        "expected forbidden error, got: {}",
        err
    );

    Ok(())
}

#[test]
fn double_type_projection_search_returns_item() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("strategy:replace"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("score:20"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    reg.load_type_configs(&store)?;
    let res = ttfm::search::search(
        &store,
        &reg,
        "filename:main.rs & score:",
        SearchOptions::default(),
        &mut Vec::new(),
    )?;
    assert_eq!(res.results.len(), 1);
    Ok(())
}

#[test]
fn lens_resolves_double_storage_mapping() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    reg.load_type_configs(&store)?;
    let lens = ttfm::query::lens_schema::Lens::from_registry(&reg);
    let desc = lens.look_up_or_default(&TagType::from("score"));
    assert_eq!(
        desc.storage,
        ttfm::query::lens_schema::StorageMapping::Basic {
            column: ttfm::db::Col::LabelDouble,
            tag_type: "score".to_string(),
        }
    );
    Ok(())
}

#[test]
fn double_type_display_unit_formats_correctly() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:size_mb",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:size_mb",
            edit_query: Some("display_unit:binary"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    reg.load_type_configs(&store)?;
    let formatted = reg.format_display("size_mb", "1048576");
    assert_eq!(formatted, "1.00MiB");
    Ok(())
}

#[test]
fn display_unit_invalid_value_rejected() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    let err = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("display_unit:invalid_unit"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("invalid display_unit"));
    Ok(())
}

#[test]
fn lens_preserves_rank_fixed_storage_mapping() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("rank:10"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    reg.load_type_configs(&store)?;
    let lens = ttfm::query::lens_schema::Lens::from_registry(&reg);
    let desc = lens.look_up_or_default(&TagType::Base(SType::Rank));
    assert_eq!(
        desc.storage,
        ttfm::query::lens_schema::StorageMapping::Fixed(ttfm::db::Col::Rank)
    );
    Ok(())
}

#[test]
fn cast_reloads_type_configs_before_oneview_recreate() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("score:10"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let res = ttfm::search::search(
        &store,
        &reg,
        "score:>5",
        SearchOptions::default(),
        &mut Vec::new(),
    )?;
    assert_eq!(res.results.len(), 1);
    Ok(())
}

#[test]
fn comparison_string_and_non_string_on_cast_types_is_error(
) -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("score:10 lvl:2"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:score",
            edit_query: Some("bitical_type:string"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:lvl",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    for q in ["score:>5", r#"lvl:>"abc""#] {
        let err = ttfm::search::search(
            &store,
            &reg,
            q,
            SearchOptions::default(),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "Comparison between String and non-String is not allowed"
            ),
            "unexpected error for {q}: {err}"
        );
    }
    assert!(ttfm::search::search(
        &store,
        &reg,
        r#"score:>"2""#,
        SearchOptions::default(),
        &mut Vec::new(),
    )
    .is_ok());
    assert!(ttfm::search::search(
        &store,
        &reg,
        "lvl:>1",
        SearchOptions::default(),
        &mut Vec::new(),
    )
    .is_ok());
    Ok(())
}

#[test]
fn regular_file_item_accepts_multiple_strategy_tags_as_append(
) -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("strategy:draft"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("strategy:final"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let res = ttfm::search::search(
        &store,
        &reg,
        "filename:main.rs",
        SearchOptions::default(),
        &mut Vec::new(),
    )?;
    let strategy_values = res.results[0].get_all_values("strategy");
    assert_eq!(strategy_values.len(), 2, "expected both draft and final to be preserved as append on regular file");
    assert!(strategy_values.contains(&"draft".to_string()));
    assert!(strategy_values.contains(&"final".to_string()));
    Ok(())
}

#[test]
fn lens_protects_builtin_and_plugin_types_from_type_config_overwrite(
) -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    let default_reg = TagRegistry::with_standard();
    let default_lens =
        ttfm::query::lens_schema::Lens::from_registry(&default_reg);
    let orig_desc =
        default_lens.look_up_or_default(&TagType::Base(SType::Size));

    edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:size",
            edit_query: Some("display_unit:binary"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    reg.load_type_configs(&store)?;
    let lens = ttfm::query::lens_schema::Lens::from_registry(&reg);
    let desc = lens.look_up_or_default(&TagType::Base(SType::Size));
    assert_eq!(
        desc.logical_type, orig_desc.logical_type,
        "size must maintain original logical_type"
    );
    assert_eq!(
        desc.logical_function.is_some(),
        orig_desc.logical_function.is_some(),
        "size must maintain original logical_function"
    );
    Ok(())
}

#[test]
fn zero_affected_cast_skips_conversion() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["main.rs"]);
    let mut warnings = Vec::new();
    // unused_tag を持つアイテムは 0 件の状態で bitical_type:double を設定
    let resp = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:unused_tag",
            edit_query: Some("bitical_type:double"),
        },
        WriteOptions::default(),
        &mut warnings,
    )?;
    assert_eq!(resp.updated, 5);
    assert_eq!(resp.deleted, 0);

    reg.load_type_configs(&store)?;
    assert_eq!(
        reg.type_config(&TagType::from("unused_tag"))
            .and_then(|c| c.bitical_type),
        Some(ttfm::types::BiticalType::Double)
    );
    Ok(())
}

#[test]
fn test_uuid_tag_assignment_and_validation() -> anyhow::Result<()> {
    let (store, reg, _tmp) = setup_with_files(&["a.txt"]);
    let res = edit(
        &store,
        &reg,
        EditOp::Tag {
            search_query: "type:session_id",
            edit_query: Some("bitical_type:uuid"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    );
    assert!(res.is_err(), "Setting bitical_type:uuid must be rejected");

    Ok(())
}

#[test]
fn test_definition_search_unindexed_and_indexed() -> anyhow::Result<()> {
    // 1. Without complete marker (unindexed):
    // is_indexed() returns false, resolving in-memory built-in types
    // without accessing storage.
    let dir = tempfile::tempdir()?;
    let db_dir = dir.path().join("db");
    let store = Store::open(&db_dir)?;
    let registry = TagRegistry::with_standard();
    assert!(!store.is_indexed());

    let list_empty = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    assert!(list_empty
        .results
        .iter()
        .any(|i| i.raw_repr() == "filename"));
    let count_empty = ttfm::search::search_nowarn(
        &store,
        &registry,
        "count(type:*)",
        SearchOptions::default(),
    )?;
    assert_eq!(
        count_empty.results[0].raw_repr(),
        list_empty.results.len().to_string()
    );

    let res_tag = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:*\"",
        SearchOptions::default(),
    )?;
    assert!(res_tag.results.is_empty());

    let res_system = ttfm::search::search_nowarn(
        &store,
        &registry,
        "origin:system",
        SearchOptions::default(),
    )?;
    assert!(!res_system.results.is_empty());
    assert!(res_system.results.iter().all(|i| {
        let org = i.origin();
        matches!(org, Origin::Builtin | Origin::File | Origin::Plugin)
    }));

    // 2. With complete marker created upon index completion:
    // is_indexed() returns true, reading from tags/ and item_references.
    let (store, registry, _dir) = setup_with_files(&["main.rs"]);
    assert!(store.is_indexed());
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:main.rs",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    assert!(store.tags_dir().exists());

    let list_populated = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:*",
        SearchOptions::default(),
    )?;
    assert_eq!(
        list_populated
            .results
            .iter()
            .filter(|i| i.raw_repr() == "filename")
            .count(),
        1
    );
    let count_populated = ttfm::search::search_nowarn(
        &store,
        &registry,
        "count(type:*)",
        SearchOptions::default(),
    )?;
    assert_eq!(
        count_populated.results[0].raw_repr(),
        list_populated.results.len().to_string()
    );

    let res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:*\"",
        SearchOptions::default(),
    )?;
    assert!(res.results.iter().any(|i| i.raw_repr() == "project:x"));

    let nest = ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension: &: count()",
        SearchOptions::default(),
    )?;
    assert_eq!(
        nest.results
            .iter()
            .map(|i| i.raw_repr())
            .collect::<Vec<_>>(),
        vec!["rs"]
    );

    let diff = ttfm::search::search_nowarn(
        &store,
        &registry,
        "type:* - type:\"ext*\"",
        SearchOptions::default(),
    )?;
    assert!(!diff.results.iter().any(|i| i.raw_repr().starts_with("ext")));
    assert!(diff.results.iter().any(|i| i.raw_repr() == "filename"));

    Ok(())
}

fn origin_labels(store: &Store, origin: Origin, tag_type: &str) -> Vec<String> {
    let dir = store
        .tags_origin_dir(origin)
        .join(format!("type={tag_type}"));
    let sql = format!(
        "SELECT label FROM read_parquet('{}/*.parquet') ORDER BY label",
        dir.display().to_string().replace('\'', "''")
    );
    let mut stmt = store.conn.prepare(&sql).unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn setup_empty_store() -> (Store, TagRegistry, tempfile::TempDir) {
    crate::cases::raise_fd_limit();
    let dir = tempfile::tempdir().unwrap();
    let registry = TagRegistry::with_standard();
    let store = Store::open(dir.path().join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    (store, registry, dir)
}

fn setup_name_overlap() -> (Store, TagRegistry, tempfile::TempDir) {
    let (store, registry, dir) = setup_with_files(&["foo.txt", "bar.txt"]);
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:bar.txt",
            edit_query: Some("name:foo.txt"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap();
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )
    .unwrap();
    (store, registry, dir)
}

fn tag_names(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<Vec<String>> {
    let res = ttfm::search::search_nowarn(
        store,
        registry,
        query,
        SearchOptions::default(),
    )?;
    Ok(res.results.iter().map(|i| i.raw_repr()).collect())
}

#[test]
fn test_tags_dictionary_partitioned_by_origin() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_name_overlap();
    assert_eq!(origin_labels(&store, Origin::User, "name"), ["foo.txt"]);
    assert_eq!(
        origin_labels(&store, Origin::File, "name"),
        ["files", "foo.txt"]
    );
    assert_eq!(origin_labels(&store, Origin::User, "project"), ["x"]);
    assert!(!store
        .tags_origin_dir(Origin::File)
        .join("type=project")
        .exists());
    assert!(store
        .tags_origin_dir(Origin::File)
        .join("type=extension")
        .exists());
    assert!(!store
        .tags_origin_dir(Origin::User)
        .join("type=extension")
        .exists());
    let mut names = tag_names(&store, &registry, "tag:\"name:*\"")?;
    names.sort();
    assert_eq!(names, ["name:files", "name:foo.txt"]);
    assert!(tag_names(&store, &registry, "tag:\"project:*\"")?
        .contains(&"project:x".to_string()));
    Ok(())
}

#[test]
fn test_clear_keeps_non_file_tags_dictionary() -> anyhow::Result<()> {
    let (store, registry, dir) = setup_name_overlap();
    store.clear_index()?;
    assert!(!store.is_indexed());
    assert!(!store.tags_origin_dir(Origin::File).exists());
    assert_eq!(origin_labels(&store, Origin::User, "name"), ["foo.txt"]);
    assert_eq!(
        tag_names(&store, &registry, "tag:\"name:*\"")?,
        ["name:foo.txt"]
    );

    Indexer::new(&store, &registry).run_single(
        &dir.path().canonicalize()?.join("files"),
        None,
        false,
    )?;
    assert!(store.is_indexed());
    assert_eq!(
        origin_labels(&store, Origin::File, "name"),
        ["bar.txt", "files", "foo.txt"]
    );
    assert_eq!(origin_labels(&store, Origin::User, "name"), ["foo.txt"]);
    Ok(())
}

#[test]
fn test_unindexed_edit_creates_user_tags_dictionary() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_empty_store();
    let id = ttfm::tagging::add_item(&store, &registry, "note", "memo")?;
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &format!("item_id:{id}"),
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    assert!(!store.is_indexed());
    assert!(!store.tags_origin_dir(Origin::File).exists());
    assert_eq!(origin_labels(&store, Origin::User, "project"), ["x"]);
    assert!(tag_names(&store, &registry, "tag:\"project:*\"")?
        .contains(&"project:x".to_string()));
    Ok(())
}

#[test]
fn test_difference_mixed_definition_and_item_subtracts_items_and_keeps_definitions(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.rs", "bar.txt"]);
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.rs",
            edit_query: Some("project:x"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:bar.txt",
            edit_query: Some("project:y"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "(tag:\"project:*\" | extension:rs) - project:x",
        SearchOptions::default(),
    )?;
    let names: Vec<String> = res.results.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(
        sorted(names),
        vec!["project:x".to_string(), "project:y".to_string()]
    );
    Ok(())
}

#[test]
fn test_difference_pure_definitions_returns_subtracted_definitions(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_empty_store();
    ttfm::tagging::add_item(&store, &registry, "tag", "project:a")?;
    ttfm::tagging::add_item(&store, &registry, "tag", "project:b")?;
    ttfm::tagging::add_item(&store, &registry, "tag", "project:c")?;
    let res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:*\" - tag:\"project:b\"",
        SearchOptions::default(),
    )?;
    let names: Vec<String> = res.results.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(names, ["project:a", "project:c"]);
    Ok(())
}

#[test]
fn test_difference_count_matches_definition_fetch_count() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_empty_store();
    ttfm::tagging::add_item(&store, &registry, "tag", "project:a")?;
    ttfm::tagging::add_item(&store, &registry, "tag", "project:b")?;
    ttfm::tagging::add_item(&store, &registry, "tag", "project:c")?;
    let list_res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:*\" - tag:\"project:b\"",
        SearchOptions::default(),
    )?;
    let count_res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "count(tag:\"project:*\" - tag:\"project:b\")",
        SearchOptions::default(),
    )?;
    assert_eq!(count_res.results.len(), 1);
    assert_eq!(
        count_res.results[0].raw_repr(),
        list_res.results.len().to_string()
    );
    Ok(())
}

#[test]
fn test_tags_dictionary_schema_contains_is_attached_column(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);
    ttfm::tagging::add_item(&store, &registry, "tag", "project:unused")?;
    let sql = format!(
        "SELECT label, is_attached FROM read_parquet('{}/origin=user/type=project/*.parquet')",
        store.tags_dir().display()
    );
    let mut stmt = store.conn.prepare(&sql)?;
    let rows: Vec<(String, bool)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .map(Result::unwrap)
        .collect();
    assert!(rows.iter().any(|(l, att)| l == "unused" && !*att));
    Ok(())
}

#[test]
fn test_short_projection_excludes_unused_registered_definitions(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:foo.txt",
            edit_query: Some("project:used"),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    ttfm::tagging::add_item(&store, &registry, "tag", "project:unused")?;
    let short_res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:",
        SearchOptions {
            short: true,
            ..Default::default()
        },
    )?;
    let labels: Vec<String> =
        short_res.results.iter().map(|i| i.raw_repr()).collect();
    assert!(labels.contains(&"used".to_string()));
    assert!(!labels.contains(&"unused".to_string()));
    Ok(())
}

fn search_all(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<Vec<Item>> {
    Ok(ttfm::search::search_nowarn(
        store,
        registry,
        query,
        SearchOptions::default(),
    )?
    .results)
}

fn find<'a>(items: &'a [Item], repr: &str) -> Option<&'a Item> {
    items.iter().find(|i| i.raw_repr() == repr)
}

fn position(items: &[Item], repr: &str) -> usize {
    items
        .iter()
        .position(|i| i.raw_repr() == repr)
        .unwrap_or_else(|| panic!("{repr} should be in the results"))
}

fn scalar(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<usize> {
    let items = search_all(store, registry, query)?;
    assert_eq!(items.len(), 1, "{query} should return one scalar");
    Ok(items[0].raw_repr().parse()?)
}

fn nest_counts(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<Vec<(String, Option<String>)>> {
    let mut counts: Vec<(String, Option<String>)> =
        search_all(store, registry, query)?
            .iter()
            .map(|i| (i.raw_repr(), i.representative.display_nvalue()))
            .collect();
    counts.sort();
    Ok(counts)
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

struct Hits(Vec<Item>);

impl Hits {
    fn find(&self, repr: &str) -> Option<&Item> {
        self.0.iter().find(|i| i.raw_repr() == repr)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn search(store: &Store, registry: &TagRegistry, query: &str) -> Hits {
    Hits(search_all(store, registry, query).unwrap())
}

fn tag(
    store: &Store,
    registry: &TagRegistry,
    search_query: &str,
    edit_query: &str,
) -> anyhow::Result<()> {
    edit(
        store,
        registry,
        EditOp::Tag {
            search_query: search_query,
            edit_query: Some(edit_query),
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    Ok(())
}

fn untag(
    store: &Store,
    registry: &TagRegistry,
    search_query: &str,
    edit_query: &str,
) -> anyhow::Result<()> {
    edit(
        store,
        registry,
        EditOp::Untag {
            search_query,
            tag_query: edit_query,
            tag_condition: None,
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    Ok(())
}

#[test]
fn string_user_type_accepts_unquoted_number_and_untags_by_raw_value(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:weight", "bitical_type:string")?;
    tag(&store, &registry, "filename:a.txt", "weight:130")?;
    assert!(search(&store, &registry, "weight:\"130\"")
        .find("a.txt")
        .is_some());
    untag(&store, &registry, "filename:a.txt", "weight:130")?;
    assert!(search(&store, &registry, "weight:*").is_empty());
    Ok(())
}

#[test]
fn double_user_type_untags_by_integer_literal_matching_saved_double(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["b.txt"]);
    tag(&store, &registry, "type:height", "bitical_type:double")?;
    tag(&store, &registry, "filename:b.txt", "height:120")?;
    assert!(search(&store, &registry, "height:").find("120").is_some());
    untag(&store, &registry, "filename:b.txt", "height:120")?;
    assert!(search(&store, &registry, "height:*").is_empty());
    Ok(())
}

#[test]
fn cast_to_string_user_type_untags_by_unquoted_formatted_representation(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:weight", "bitical_type:integer")?;
    tag(&store, &registry, "filename:a.txt", "weight:120")?;
    tag(&store, &registry, "type:weight", "bitical_type:double")?;
    tag(&store, &registry, "type:weight", "bitical_type:string")?;
    untag(&store, &registry, "filename:a.txt", "weight:120.0")?;
    assert!(search(&store, &registry, "weight:*").is_empty());
    Ok(())
}

#[test]
fn integer_user_type_rejects_invalid_string_on_tag_and_untag(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:weight", "bitical_type:integer")?;
    let err_tag =
        tag(&store, &registry, "filename:a.txt", "weight:hoge").unwrap_err();
    assert!(err_tag
        .to_string()
        .contains("type 'weight' is integer, cannot assign \"hoge\""));
    let err_untag =
        untag(&store, &registry, "filename:a.txt", "weight:hoge").unwrap_err();
    assert!(err_untag
        .to_string()
        .contains("type 'weight' is integer, cannot assign \"hoge\""));
    Ok(())
}

#[test]
fn system_rank_untags_quoted_integer_matching_saved_rank() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "rank:3")?;
    untag(&store, &registry, "filename:a.txt", "rank:\"3\"")?;
    assert!(search(&store, &registry, "rank:3").is_empty());
    Ok(())
}

#[test]
fn stem_and_extension_reject_path_separators_on_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    assert!(tag(&store, &registry, "filename:a.txt", "stem:sub/inner").is_err());
    assert!(tag(&store, &registry, "filename:a.txt", "stem:..").is_err());
    assert!(
        tag(&store, &registry, "filename:a.txt", "extension:tar/gz").is_err()
    );
    assert!(tag(&store, &registry, "filename:a.txt", "filename:..").is_err());
    assert!(
        tag(&store, &registry, "filename:a.txt", "filename:../out.txt")
            .is_err()
    );
    Ok(())
}

#[test]
fn implicit_string_user_type_registered_by_quoted_value() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "proj:\"12\"")?;
    let desc = registry.type_config(&TagType::from("proj"));
    assert_eq!(desc.and_then(|c| c.bitical_type), Some(BiticalType::String));
    Ok(())
}

#[test]
fn implicit_integer_user_type_projection_returns_matching_rows(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "proj:12")?;
    let res = search(&store, &registry, "proj:");
    assert!(res.find("12").is_some_and(|i| i.id.is_file()));
    Ok(())
}

#[test]
fn batch_mixed_type_inference_rejected_with_error() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["1.txt", "x.txt"]);
    let err = tag(&store, &registry, "filename:*.txt", "proj:{1}").unwrap_err();
    assert!(err.to_string().contains("cannot assign"));
    Ok(())
}

#[test]
fn wildcard_query_includes_unregistered_definitions() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    let items = search_all(&store, &registry, "*:*")?;
    assert!(
        find(&items, "a.txt").is_some_and(|i| i.item_kind == ItemKind::File)
    );
    assert!(find(&items, "size")
        .is_some_and(|i| Origin::within(i.id.as_i64()) == Origin::Builtin));
    assert!(find(&items, "filename:a.txt").is_some_and(|i| !i.id.is_stored()));
    Ok(())
}

#[test]
fn wildcard_query_lists_registered_definition_once() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "tag:\"project:a\"",
            edit_query: None,
        },
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let items = search_all(&store, &registry, "*:*")?;
    assert_eq!(
        items.iter().filter(|i| i.raw_repr() == "project:a").count(),
        1
    );
    Ok(())
}

#[test]
fn unregistered_definitions_rank_below_files() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    let items = search_all(&store, &registry, "*:*")?;
    assert!(position(&items, "a.txt") < position(&items, "name"));
    assert_eq!(find(&items, "name").unwrap().rank, SystemRank::NAME - 20);
    Ok(())
}

#[test]
fn count_all_matches_wildcard_result_count() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    assert_eq!(
        scalar(&store, &registry, "count()")?,
        search_all(&store, &registry, "*:*")?.len()
    );
    Ok(())
}

#[test]
fn removed_file_false_includes_definitions() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    let items = search_all(&store, &registry, "removed_file:false")?;
    assert!(find(&items, "size").is_some());
    Ok(())
}

#[test]
fn nest_count_of_all_items_excludes_definitions() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt", "b.txt"]);
    assert_eq!(
        nest_counts(&store, &registry, "parentdir: &: count()")?,
        nest_counts(&store, &registry, "parentdir: &: count(item_kind:file)")?,
    );
    Ok(())
}

#[test]
fn builtin_type_and_origin_builtin_returns_builtin_types() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_empty_store();
    let builtin = sorted(tag_names(&store, &registry, "origin:builtin")?);
    assert!(!builtin.is_empty());
    assert_eq!(
        sorted(tag_names(&store, &registry, "type:* & origin:builtin")?),
        builtin
    );
    assert_eq!(
        sorted(tag_names(&store, &registry, "origin:builtin & type:*")?),
        builtin
    );
    Ok(())
}

#[test]
fn definition_ref_and_typed_tag_intersect() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:score", "bitical_type:integer")?;
    tag(&store, &registry, "filename:a.txt", "project:ttfm")?;
    tag(&store, &registry, "tag:\"project:ttfm\"", "milestone:m1")?;
    assert_eq!(
        tag_names(&store, &registry, "type:score & bitical_type:integer")?,
        ["score"]
    );
    assert_eq!(
        tag_names(&store, &registry, "type:score & bitical_type:")?,
        ["integer"]
    );
    assert_eq!(
        tag_names(&store, &registry, "tag:\"project:ttfm\" & milestone:m1")?,
        ["project:ttfm"]
    );
    Ok(())
}

#[test]
fn or_of_definition_ref_and_items_lists_registered_once() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_empty_store();
    tag(&store, &registry, "type:score", "bitical_type:integer")?;
    assert_eq!(
        tag_names(&store, &registry, "type:score | bitical_type:integer")?,
        ["score"]
    );
    assert_eq!(
        scalar(
            &store,
            &registry,
            "count(type:score | bitical_type:integer)"
        )?,
        1
    );
    Ok(())
}

#[test]
fn name_and_item_kind_do_not_match_unregistered_definitions(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_empty_store();
    assert!(tag_names(&store, &registry, "name:size")?.is_empty());
    assert!(tag_names(&store, &registry, "item_kind:type")?.is_empty());
    Ok(())
}

#[test]
fn tag_wildcard_registers_all_definitions() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "*:*", "milestone:m1")?;
    assert!(
        tag_names(&store, &registry, "item_kind:type & milestone:m1")?
            .contains(&"size".to_string())
    );
    assert!(
        tag_names(&store, &registry, "item_kind:tag & milestone:m1")?
            .contains(&"filename:a.txt".to_string())
    );
    assert_eq!(
        tag_names(&store, &registry, "filename:a.txt & milestone:m1")?,
        ["a.txt"]
    );
    Ok(())
}

#[test]
fn wildcard_type_groups_follow_result_order() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let response = ttfm::search::search_nowarn(
        &store,
        &registry,
        "*:*",
        SearchOptions::default(),
    )?;
    let position = |item: &Item| {
        response
            .results
            .iter()
            .position(|r| std::ptr::eq(r, item))
            .unwrap()
    };

    for _ in 0..32 {
        let firsts: Vec<usize> = response
            .iter_type_groups()
            .iter()
            .map(|g| position(g.results[0]))
            .collect();
        assert!(firsts.len() >= 2);
        assert!(firsts.windows(2).all(|w| w[0] < w[1]));

        let groups = response.iter_type_groups();
        let group_of = |name: &str| {
            groups
                .iter()
                .position(|g| g.results.iter().any(|r| r.raw_repr() == name))
                .unwrap()
        };
        assert!(group_of("name") < group_of("filename:foo.txt"));
    }
    Ok(())
}
