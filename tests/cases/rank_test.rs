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

use std::fs;
use tempfile::tempdir;
use ttfm::edit::{edit, EditOp, WriteOptions};
use ttfm::types::ItemId;
use ttfm::{search, tagging};

#[test]
fn test_rank_sorting_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db_dir = root.join(".ttfm/db");

    // 1. ファイルを3つ作成
    fs::write(root.join("low.txt"), "low").unwrap();
    fs::write(root.join("high.txt"), "high").unwrap();
    fs::write(root.join("mid.txt"), "mid").unwrap();

    let db_dir_registry = ttfm::tag::TagRegistry::with_standard();
    let db_dir_store = ttfm::db::Store::open(&db_dir).unwrap();
    ttfm::indexing::Indexer::new(&db_dir_store, &db_dir_registry)
        .initialize_tables()
        .unwrap();
    let (store, registry) = (db_dir_store, db_dir_registry);
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)
        .unwrap();

    // 2. クエリでランクを設定
    // high.txt を 100 に
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:high.txt",
            edit_query: Some("rank:100"),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();

    // mid.txt を 50 に
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:mid.txt",
            edit_query: Some("rank:50"),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();

    // 3. 検索して順序を確認
    let results = search::search_nowarn(
        &store,
        &registry,
        "extension:txt",
        Default::default(),
    )
    .unwrap();
    assert_eq!(results.results.len(), 3);

    // 順序: high (100) -> mid (50) -> low (0)
    assert!(results.results[0]
        .primary_value()
        .unwrap()
        .contains("high.txt"));
    assert!(results.results[1]
        .primary_value()
        .unwrap()
        .contains("mid.txt"));
    assert!(results.results[2]
        .primary_value()
        .unwrap()
        .contains("low.txt"));
}

#[test]
fn test_rank_batch_update() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db_dir = root.join(".ttfm/db");

    fs::write(root.join("a.txt"), "a").unwrap();
    fs::write(root.join("b.txt"), "b").unwrap();
    fs::write(root.join("c.rs"), "c").unwrap();

    let db_dir_registry = ttfm::tag::TagRegistry::with_standard();
    let db_dir_store = ttfm::db::Store::open(&db_dir).unwrap();
    ttfm::indexing::Indexer::new(&db_dir_store, &db_dir_registry)
        .initialize_tables()
        .unwrap();
    let (store, registry) = (db_dir_store, db_dir_registry);
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)
        .unwrap();

    // 1. *.txt のランクを一括で 10 に設定
    let results = search::search_nowarn(
        &store,
        &registry,
        "extension:txt",
        Default::default(),
    )
    .unwrap();
    assert_eq!(results.results.len(), 2);
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "extension:txt",
            edit_query: Some("rank:10"),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();

    // 2. 結果を確認
    let res = search::search_nowarn(
        &store,
        &registry,
        "extension:txt | extension:rs",
        Default::default(),
    )
    .unwrap();
    // ランク順に a.txt(10), b.txt(10), c.rs(0) のはず
    assert_eq!(res.results.len(), 3);
    assert!(res.results[0].primary_value().unwrap().contains(".txt"));
    assert!(res.results[1].primary_value().unwrap().contains(".txt"));
    assert!(res.results[2].primary_value().unwrap().contains(".rs"));
}

#[test]
fn test_rank_set_by_id_low_level() {
    let dir = tempdir().unwrap();
    let db_dir = dir.path().join(".ttfm/db");
    let db_dir_registry = ttfm::tag::TagRegistry::with_standard();
    let db_dir_store = ttfm::db::Store::open(&db_dir).unwrap();
    ttfm::indexing::Indexer::new(&db_dir_store, &db_dir_registry)
        .initialize_tables()
        .unwrap();
    let (store, registry) = (db_dir_store, db_dir_registry);

    fs::create_dir_all(&db_dir).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(dir.path(), None, false)
        .unwrap();

    let id = tagging::add_item(&store, &registry, "item", "test item").unwrap();
    ttfm::rank::set_rank_by_id(
        &store,
        &registry,
        id,
        ttfm::types::ItemKind::Item,
        500,
    )
    .unwrap();

    let results = search::search_nowarn(
        &store,
        &registry,
        "item_kind:item",
        Default::default(),
    )
    .unwrap();
    assert_eq!(results.results[0].id, ItemId::from(id));
    // ランクに基づいたソートが効いているか（他にアイテムがあればより明確）
}

#[test]
fn user_rank_survives_reindex() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db_dir = root.join(".ttfm/db");

    fs::write(root.join("a.txt"), "original content").unwrap();

    let db_dir_registry = ttfm::tag::TagRegistry::with_standard();
    let db_dir_store = ttfm::db::Store::open(&db_dir).unwrap();
    ttfm::indexing::Indexer::new(&db_dir_store, &db_dir_registry)
        .initialize_tables()
        .unwrap();
    let (store, registry) = (db_dir_store, db_dir_registry);
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)
        .unwrap();

    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("rank:9"),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();

    fs::write(root.join("a.txt"), "changed content").unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)
        .unwrap();

    let results = search::search_nowarn(
        &store,
        &registry,
        "filename:a.txt",
        Default::default(),
    )
    .unwrap();
    assert_eq!(results.results[0].rank, 9);
}

// `type:filename` (DefinitionRef) の rank は、定義行が未登録(Volatile)の場合
// ハードコードされた 0 ではなく、registry の default_rank にフォールバックすべき。
#[test]
fn test_definition_ref_rank_falls_back_to_registry_default() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db_dir = root.join(".ttfm/db");

    fs::write(root.join("a.txt"), "a").unwrap();

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&db_dir).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .initialize_tables()
        .unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)
        .unwrap();

    // `filename` の type 定義行は index 時に registry のデフォルト rank を
    // ベタ書きされて eager 登録される。これを物理的に削除し、
    // 「未登録（Volatile）」な type 定義を再現する。
    let path = store.path_for_target(ttfm::db::TargetTable::Definitions);
    let tmp = path.with_extension("parquet.tmp");
    store
        .conn
        .execute(
            &format!(
                "COPY (SELECT * FROM read_parquet('{p}') WHERE NOT (item_kind = 'type' AND definition = 'filename')) TO '{t}' (FORMAT PARQUET)",
                p = path.to_string_lossy(),
                t = tmp.to_string_lossy(),
            ),
            [],
        )
        .unwrap();
    std::fs::rename(&tmp, &path).unwrap();

    // `type:filename` は DefinitionRef。未登録なので registry の default_rank から
    // 20 引いた値になる。ハードコードされた 0 から 20 引いただけになってはいけない。
    let expected = ttfm::rank::get_rank_by_name(&registry, "filename");
    assert_ne!(
        expected, 0,
        "sanity: filename should have a nonzero default rank in the registry"
    );

    let results = search::search_nowarn(
        &store,
        &registry,
        "type:filename",
        Default::default(),
    )
    .unwrap();
    assert_eq!(results.results.len(), 1);
    assert_eq!(
        results.results[0].rank,
        expected - 20,
        "unregistered DefinitionRef rank is the registry default_rank ({expected}) minus 20, not the COALESCE default of 0"
    );
}
