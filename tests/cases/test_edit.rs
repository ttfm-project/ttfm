use tempfile::TempDir;
use ttfm::{
    db::{Store, TargetTable},
    edit::{
        edit,
        modify::{modify, resolve_nodes},
        parse::parse_edit_query,
        write::write_and_refresh,
        QueryType, WriteOptions,
    },
    indexing::Indexer,
    tag::TagRegistry,
    types::{SType, TagType},
    SearchOptions,
};

fn setup() -> (Store, TagRegistry, TempDir) {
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

fn setup_with_files(names: &[&str]) -> (Store, TagRegistry, TempDir) {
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

// EditQuery の `{1}` に、SearchQuery のグロブ `proj_*.txt` が捕捉した部分文字列が束縛される。
#[test]
fn capture_binds_filename_fragment_into_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["proj_alpha.txt"]);

    edit(
        &store,
        &registry,
        "filename:proj_*.txt",
        Some("project:{1}"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:alpha",
        SearchOptions::default(),
    )?;
    assert_eq!(results.results.len(), 1);
    Ok(())
}

// 束縛値に空白が含まれても、そのまま1つの値としてタグ付けされる。
#[test]
fn capture_keeps_space_inside_bound_value() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["my draft.txt"]);

    edit(
        &store,
        &registry,
        "filename:my*.txt",
        Some("note:{1}"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "note:\" draft\"",
        SearchOptions::default(),
    )?;
    assert_eq!(results.results.len(), 1);
    Ok(())
}

// 1アイテムが同 type の複数ラベルを持ち、Replace 戦略のタグへ捕捉すると
// 複数の distinct Replace が積まれ confirm が曖昧としてエラーにする。
#[test]
fn product_replace_conflict_on_same_type_is_error() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:1"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:2"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let result = edit(
        &store,
        &registry,
        "project:*",
        Some("rank:{1}"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    );
    assert!(result.is_err());
    Ok(())
}

// 同じ捕捉が Append 戦略のタグへ展開されると、曖昧にはならず全 distinct 値が書き込まれる。
#[test]
fn product_append_on_same_type_writes_every_value() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:1"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:2"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    edit(
        &store,
        &registry,
        "project:*",
        Some("note:{1}"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let n1 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "note:1",
        SearchOptions::default(),
    )?;
    let n2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "note:2",
        SearchOptions::default(),
    )?;
    assert_eq!(n1.results.len(), 1);
    assert_eq!(n2.results.len(), 1);
    Ok(())
}

// EditQuery 内の未エスケープなワイルドカードは、SearchQuery が1件もヒット
// しなくてもエラーになる。
#[test]
fn glob_in_edit_query_errors_even_with_no_search_hits() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);

    let result = edit(
        &store,
        &registry,
        "project:nomatch*",
        Some("cat:*"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    );
    assert!(result.is_err());
    Ok(())
}

// 1回のマッチが異なる番号を同時に束縛し、複数ノードの EditQuery が
// 1個の Volatile な tag 定義アイテムへ畳み込まれて1回だけ登録される。
#[test]
fn tag_definition_binds_two_numbers_from_one_match() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project_x:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    edit(
        &store,
        &registry,
        "tag:\"project_*:*\"",
        Some("ta:{1} tb:{2}"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let r1 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "ta:x",
        SearchOptions::default(),
    )?;
    let r2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tb:A",
        SearchOptions::default(),
    )?;
    assert_eq!(r1.results.len(), 1);
    assert_eq!(r2.results.len(), 1);
    assert_eq!(
        r1.results[0].id, r2.results[0].id,
        "both captures must land on the same, single registered item"
    );
    Ok(())
}

// 同じ番号を複数の EditQuery ノードから参照しても、それぞれ独立に
// 同じ値へ展開され、1個の Volatile item が1回だけ登録される。
#[test]
fn tag_definition_reuses_same_number_across_nodes() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["foo.txt"]);

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:B"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    edit(
        &store,
        &registry,
        "tag:\"project:*\"",
        Some("ta:{1} tb:{1}"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let r1 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "ta:B",
        SearchOptions::default(),
    )?;
    let r2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tb:B",
        SearchOptions::default(),
    )?;
    assert_eq!(r1.results.len(), 1);
    assert_eq!(r2.results.len(), 1);
    assert_eq!(
        r1.results[0].id, r2.results[0].id,
        "both nodes must land on the same, single registered item"
    );
    Ok(())
}

// edit → tag: filename:foo.txt に project:A を付与し、search で確認できる
#[test]
fn edit_tag_adds_user_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let resp = edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    assert_eq!(resp.updated, 1);

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:A",
        SearchOptions::default(),
    )?;
    assert_eq!(results.results.len(), 1);
    Ok(())
}

// Volatile な tag 定義に EditQuery → DB に登録されて rank が付く
#[test]
fn modify_volatile_tag_def_gets_registered_with_rank() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // foo.txt に project:A を付与して tag 定義を作る
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // tag:"project:A" → Volatile な tag 定義アイテムが返る
    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert_eq!(results.results.len(), 1);
    let item = &results.results[0];
    assert!(
        !item.id.is_stored(),
        "tag def should not be Stored before registration"
    );
    assert_eq!(
        item.representative.tags.first().map(|l| l.tag_type()),
        Some(TagType::Base(SType::TypedTag))
    );

    // modify → write で登録 + rank 付与
    let eq = parse_edit_query("rank:100", QueryType::Tag, &registry)?;
    let nodes = resolve_nodes(Some(&eq), QueryType::Tag, &registry)?;
    let actions = modify(item, &nodes, QueryType::Tag, &registry)?;
    write_and_refresh(&store, &registry, actions, None)?;

    // Stored になり rank が付いている
    let results2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert_eq!(results2.results.len(), 1);
    assert!(
        results2.results[0].id.is_stored(),
        "tag def should be Stored after registration"
    );
    assert_eq!(results2.results[0].rank, 100);
    Ok(())
}

// Volatile な Projection (parentdir:) に EditQuery → note として登録される
#[test]
fn modify_volatile_projection_gets_registered_as_note() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // parentdir: → Volatile な Projection アイテムが返る
    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "parentdir:",
        SearchOptions::default(),
    )?;
    assert!(!results.results.is_empty());
    let item = &results.results[0];
    assert!(
        item.id.is_volatile(),
        "parentdir projection should be Volatile"
    );

    // modify → write で note として登録 + project:archived 付与
    let eq = parse_edit_query("project:archived", QueryType::Tag, &registry)?;
    let nodes = resolve_nodes(Some(&eq), QueryType::Tag, &registry)?;
    let actions = modify(item, &nodes, QueryType::Tag, &registry)?;
    write_and_refresh(&store, &registry, actions, None)?;

    // item_references に note 行が存在する
    let path = store.path_for_target(TargetTable::ItemReferences);
    let sql = format!(
        "SELECT COUNT(*) FROM read_parquet('{}') WHERE item_kind = 'note'",
        path.to_string_lossy()
    );
    let count: i64 = store.conn.query_row(&sql, [], |r| r.get(0))?;
    assert_eq!(count, 1, "one note item should exist in item_references");
    Ok(())
}

// EditQuery なし (§5.7) で Volatile な tag 定義を登録のみ
#[test]
fn modify_volatile_tag_def_no_edit_query_registers_only() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    let item = &results.results[0];
    assert!(!item.id.is_stored());

    // None → 登録 Add のみ生成
    let nodes = resolve_nodes(None, QueryType::Tag, &registry)?;
    let actions = modify(item, &nodes, QueryType::Tag, &registry)?;
    assert_eq!(
        actions.len(),
        1,
        "None query on Volatile should generate registration Add only"
    );
    write_and_refresh(&store, &registry, actions, None)?;

    // Stored になっている (rank は付かない)
    let results2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert!(results2.results[0].id.is_stored());
    assert_eq!(results2.results[0].rank, 0);
    Ok(())
}

// search 層: exact tag:"X" は「タグ定義アイテム」を返す。
// 未登録なら Volatile、item_references に登録済みなら Stored。
#[test]
fn tag_exact_returns_definition_item() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // foo.txt に project:A を付与（user_tag は出来るが tag 定義アイテムは未登録）
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // 定義未登録 → タグ定義は Volatile 1件（タグ付きファイル foo.txt ではない）
    let r = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert_eq!(r.results.len(), 1);
    assert!(
        !r.results[0].id.is_stored(),
        "unregistered tag def must not be Stored"
    );
    assert_eq!(
        r.results[0]
            .representative
            .tags
            .first()
            .map(|l| l.tag_type()),
        Some(TagType::Base(SType::TypedTag))
    );

    // item_references に tag 定義を登録 → Stored
    ttfm::tagging::add_item(&store, &registry, "tag", "project:A")?;
    let r2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert_eq!(r2.results.len(), 1);
    assert!(
        r2.results[0].id.is_stored(),
        "registered tag def must be Stored"
    );

    Ok(())
}

// 計算値クエリを edit() で流すと、結果 note に query: が注入され DB に保存される。
// （value タグを持つ集計／計算値のみが対象。由来保持 EDIT.md §5.7(B)）
#[test]
fn edit_calc_result_persists_query_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // count(extension:txt) は単一スカラ（value タグ持ち Volatile）を返す
    let search_query = "count(extension:txt)";
    edit(
        &store,
        &registry,
        search_query,
        Some("rank:5"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // user_tags に type='query', label_str=元クエリ の行が保存されている
    let path = store.path_for_target(TargetTable::UserTags);
    let sql = format!(
        "SELECT COUNT(*) FROM read_parquet('{}') WHERE type = 'query' AND label_str = '{}'",
        path.to_string_lossy(),
        search_query
    );
    let count: i64 = store.conn.query_row(&sql, [], |r| r.get(0))?;
    assert_eq!(
        count, 1,
        "calc result note must carry the source query: tag"
    );
    Ok(())
}

// §5.7: SearchQuery のみ（EditQuery なし）で edit() を呼ぶと定義が登録される。
#[test]
fn edit_no_edit_query_registers_definition() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // foo.txt に project:A を付与（tag 定義は未登録 Volatile のまま）
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let r = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert!(
        !r.results[0].id.is_stored(),
        "tag def is not Stored before §5.7 registration"
    );

    // EditQuery なし（None）で登録のみ
    edit(
        &store,
        &registry,
        "tag:\"project:A\"",
        None,
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    let r2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    assert!(
        r2.results[0].id.is_stored(),
        "tag def must be Stored after §5.7 registration"
    );
    Ok(())
}

// 登録済み User タグ定義は projection の item 表示で 'unknown' でなく登録名を引く。
// name は user_tags(type:name) に入り item_references.name は NULL（system専用）のため、
// representative の name 解決が非NULL（lens 一般 read）で user_tags 名を引く必要がある回帰テスト。
#[test]
fn registered_tag_def_name_shown_in_projection() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // foo.txt に project:A を付与 → tag 定義(Volatile) と user_tag が出来る
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // tag 定義を rank 付きで登録（§5.7 + rank）。name は user_tags に注入される。
    let r = ttfm::search::search_nowarn(
        &store,
        &registry,
        "tag:\"project:A\"",
        SearchOptions::default(),
    )?;
    let item = &r.results[0];
    assert!(
        !item.id.is_stored(),
        "tag def must not be Stored before registration"
    );
    let eq = parse_edit_query("rank:77", QueryType::Tag, &registry)?;
    let nodes = resolve_nodes(Some(&eq), QueryType::Tag, &registry)?;
    let actions = modify(item, &nodes, QueryType::Tag, &registry)?;
    write_and_refresh(&store, &registry, actions, None)?;

    // rank: projection の item 表示が 'unknown' でなく 'project:A' を含む
    let proj = ttfm::search::search_nowarn(
        &store,
        &registry,
        "rank:",
        SearchOptions::default(),
    )?;
    let item_names: Vec<String> = proj
        .results
        .iter()
        .flat_map(|g| g.tags.entries.iter())
        .filter(|e| e.typed_tag.tag_type() == TagType::from("item"))
        .map(|e| e.typed_tag.value().as_display_name())
        .collect();
    assert!(
        item_names.iter().any(|v| v.starts_with("project:A#")),
        "registered tag def name must show in projection, got: {:?}",
        item_names
    );
    assert!(
        !item_names.iter().any(|v| v.starts_with("unknown#")),
        "no projection item should display as 'unknown', got: {:?}",
        item_names
    );
    Ok(())
}

// TTFM 上でファイルに name: を付与（rename 相当）すると filename(locations) と
// user名(user_tags) が type='name' で併存する。§4.1 で user 名を優先表示する回帰テスト。
#[test]
fn renamed_file_shows_user_name() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    // foo.txt（name=filename）に user 名を付与（rename 相当）
    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("name:renamed_foo"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    // list() の入力順を反転させてバグを顕在化させる（user名を先頭・filename(system)を末尾へ）。
    // §4.1 が oneview で解決されていれば name は1行に畳まれ、この並べ替えに依らず user 名になる。
    let def: String = store.conn.query_row(
        "SELECT sql FROM duckdb_views() WHERE view_name = 'oneview'",
        [],
        |r| r.get(0),
    )?;
    let select = def
        .split_once(" AS ")
        .map(|(_, s)| s.trim().trim_end_matches(';'))
        .expect("oneview view def");
    store.conn.execute(
        &format!("CREATE OR REPLACE VIEW oneview AS SELECT * FROM ({select}) _o ORDER BY (origin = 'user') DESC"),
        [],
    )?;

    // ファイルを検索 → representative の name は user 名（filename ではない）
    let r = ttfm::search::search_nowarn(
        &store,
        &registry,
        "filename:foo.txt",
        SearchOptions::default(),
    )?;
    assert_eq!(r.results.len(), 1);
    let name = r.results[0].representative.tags.iter().find_map(|l| {
        if l.tag_type() == ttfm::types::TagType::Base(ttfm::types::SType::Name)
        {
            let s = l.as_str();
            Some(s.clone())
        } else {
            None
        }
    });
    assert_eq!(
        name.as_deref(),
        Some("renamed_foo"),
        "renamed file must display the user name, not the filename; got: {:?}",
        r.results[0].representative
    );
    Ok(())
}

// edit → untag: 付与済みの project:A を削除し、search で 0 件になる
#[test]
fn edit_untag_removes_user_tag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let resp = edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:A"),
        QueryType::Untag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    assert_eq!(resp.deleted, 1);

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:A",
        SearchOptions::default(),
    )?;
    assert_eq!(results.results.len(), 0);
    Ok(())
}

#[test]
fn untag_user_name_by_label_restores_filename() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();
    tag(&store, &registry, "filename:foo.txt", "name:renamed_foo")?;

    let resp =
        untag(&store, &registry, "filename:foo.txt", "name:renamed_foo")?;

    assert_eq!(resp.deleted, 1);
    assert!(!resp.has_skipped);
    let hits = search(&store, &registry, "filename:foo.txt");
    assert_eq!(hits.len(), 1);
    assert!(hits.find("foo.txt").is_some());
    Ok(())
}

#[test]
fn untag_filename_derived_name_by_label_is_skipped() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let resp = untag(&store, &registry, "filename:foo.txt", "name:foo.txt")?;

    assert_eq!(resp.deleted, 0);
    assert!(resp.has_skipped);
    Ok(())
}

#[test]
fn untag_type_the_item_lacks_deletes_nothing() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let resp = untag(&store, &registry, "filename:foo.txt", "project:")?;

    assert_eq!(resp.deleted, 0);
    assert!(resp.has_skipped);
    Ok(())
}

#[test]
fn untag_name_type_without_user_name_deletes_nothing() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();

    let resp = untag(&store, &registry, "filename:foo.txt", "name:")?;

    assert_eq!(resp.deleted, 0);
    assert!(resp.has_skipped);
    Ok(())
}

// edit → tag: 150 件（>旧仮実装の 100 件上限）を一括タグ付けし、全件に付与されることを確認。
// 旧 unwrap_or(100) では先頭 100 件で切れて RED になる回帰テスト。
#[test]
fn edit_tag_applies_to_all_over_100_files() -> anyhow::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..150 {
        std::fs::write(root.join(format!("f{i:03}.txt")), "content").unwrap();
    }

    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();

    let resp = edit(
        &store,
        &registry,
        "extension:txt",
        Some("project:bulk"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;
    assert_eq!(resp.updated, 150, "all 150 files should be tagged");

    let results = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:bulk",
        SearchOptions::default(),
    )?;
    assert_eq!(
        results.results.len(),
        150,
        "search should return all 150 tagged files"
    );
    Ok(())
}

#[test]
fn test_cli_tag_requires_edit_query_or_empty_string() -> anyhow::Result<()> {
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let ttfm_home = root.join(".ttfm");
    let store_dir = ttfm_home.join("db");
    std::fs::create_dir_all(&store_dir)?;
    let store = Store::open(&store_dir)?;
    let registry = TagRegistry::with_standard();
    Indexer::new(&store, &registry).initialize_tables()?;

    let out_err = std::process::Command::new(ttfm_bin)
        .env("TTFM_HOME", &ttfm_home)
        .args(["tag", "tag:\"project:foo\""])
        .output()?;
    assert!(
        !out_err.status.success(),
        "tag with single argument must fail"
    );
    let stderr = String::from_utf8_lossy(&out_err.stderr);
    assert!(
        stderr.contains("<EDIT_QUERY>"),
        "stderr should mention missing <EDIT_QUERY>, got:\n{stderr}"
    );

    let out_ok = std::process::Command::new(ttfm_bin)
        .env("TTFM_HOME", &ttfm_home)
        .args(["-y", "tag", "tag:\"project:foo\"", ""])
        .output()?;
    assert!(
        out_ok.status.success(),
        "tag with empty string edit_query must succeed, stderr:\n{}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    Ok(())
}

fn names(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(ttfm::search::search_nowarn(
        store,
        registry,
        query,
        SearchOptions::default(),
    )?
    .results
    .iter()
    .map(|i| i.raw_repr())
    .collect())
}

fn edit_noconfirm(
    store: &Store,
    registry: &TagRegistry,
    search_query: &str,
    edit_query: &str,
    query_type: QueryType,
) -> anyhow::Result<ttfm::edit::EditResponse> {
    edit(
        store,
        registry,
        search_query,
        Some(edit_query),
        query_type,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )
}

#[test]
fn untag_wildcard_skips_items_it_cannot_untag() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();
    edit_noconfirm(
        &store,
        &registry,
        "filename:foo.txt",
        "project:A",
        QueryType::Tag,
    )?;
    edit_noconfirm(
        &store,
        &registry,
        "type:size",
        "project:A",
        QueryType::Tag,
    )?;
    let resp = edit_noconfirm(
        &store,
        &registry,
        "*:*",
        "project:A",
        QueryType::Untag,
    )?;
    assert_eq!(resp.deleted, 2);
    assert!(names(&store, &registry, "project:A")?.is_empty());
    assert!(names(&store, &registry, "item_kind:note")?.is_empty());
    assert!(names(&store, &registry, "item_kind:tag")?.is_empty());
    Ok(())
}

#[test]
fn untag_rejects_queries_that_do_not_select_items() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();
    edit_noconfirm(
        &store,
        &registry,
        "filename:foo.txt",
        "project:A",
        QueryType::Tag,
    )?;
    for q in [
        "filename:foo.txt & project:",
        "count(filename:)",
        "filename: &: count()",
    ] {
        assert!(
            edit_noconfirm(&store, &registry, q, "project:A", QueryType::Untag)
                .is_err(),
            "untag with {q} should be rejected"
        );
    }
    assert!(names(&store, &registry, "item_kind:note")?.is_empty());
    assert_eq!(names(&store, &registry, "project:A")?, ["foo.txt"]);
    Ok(())
}

#[test]
fn test_cli_note_creates_note_item() -> anyhow::Result<()> {
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let ttfm_home = dir.path().canonicalize()?.join(".ttfm");
    let store_dir = ttfm_home.join("db");
    std::fs::create_dir_all(&store_dir)?;
    let registry = TagRegistry::with_standard();
    Indexer::new(&Store::open(&store_dir)?, &registry).initialize_tables()?;

    let out = std::process::Command::new(ttfm_bin)
        .env("TTFM_HOME", &ttfm_home)
        .args(["note", "memo A"])
        .output()?;
    assert!(
        out.status.success(),
        "note must succeed, stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let store = Store::open(&store_dir)?;
    Indexer::new(&store, &registry).initialize_tables()?;
    let notes = ttfm::search::search_nowarn(
        &store,
        &registry,
        "item_kind:note",
        SearchOptions::default(),
    )?
    .results;
    assert_eq!(notes.len(), 1);
    assert!(notes[0].id.is_stored());
    assert_eq!(notes[0].get_all_values("content"), ["memo A"]);
    Ok(())
}

fn tag(
    store: &Store,
    registry: &TagRegistry,
    search_q: &str,
    edit_q: &str,
) -> anyhow::Result<ttfm::edit::EditResponse> {
    edit(
        store,
        registry,
        search_q,
        Some(edit_q),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )
}

fn untag(
    store: &Store,
    registry: &TagRegistry,
    search_q: &str,
    edit_q: &str,
) -> anyhow::Result<ttfm::edit::EditResponse> {
    edit(
        store,
        registry,
        search_q,
        Some(edit_q),
        QueryType::Untag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )
}

struct Hits(Vec<ttfm::Item>);

impl Hits {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn find(&self, name: &str) -> Option<&ttfm::Item> {
        self.0.iter().find(|item| item.raw_repr() == name)
    }
}

fn search(store: &Store, registry: &TagRegistry, query: &str) -> Hits {
    let resp = ttfm::search::search_nowarn(
        store,
        registry,
        query,
        SearchOptions::default(),
    )
    .unwrap();
    Hits(resp.results)
}

fn table_and_short_names(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let short = ttfm::search::search_short(
        store,
        registry,
        query,
        SearchOptions::default(),
        &mut Vec::new(),
    )?
    .results
    .iter()
    .map(|i| i.raw_repr())
    .collect();
    Ok((names(store, registry, query)?, short))
}

#[test]
fn untag_after_full_tags_rebuild_leaves_no_stale_tag_of_escaped_type(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt", "b.txt"]);
    tag(&store, &registry, "filename:a.txt", "\"日本\":x")?;
    tag(&store, &registry, "filename:b.txt", "\"日本\":y")?;
    ttfm::db::tags::generate_tags_hive_partitioned(
        &store,
        &store.conn,
        &registry,
    )?;

    untag(&store, &registry, "filename:a.txt", "\"日本\":x")?;

    let expected = vec!["日本:y".to_string()];
    assert_eq!(
        table_and_short_names(&store, &registry, "tag:\"日本:*\"")?,
        (expected.clone(), expected)
    );
    Ok(())
}

#[test]
fn type_with_slash_is_tagged_and_found_in_tags_dictionary() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "\"a/b\":q")?;

    let expected = vec!["a/b:q".to_string()];
    assert_eq!(
        table_and_short_names(&store, &registry, "tag:\"a/b:*\"")?,
        (expected.clone(), expected)
    );
    Ok(())
}

#[test]
fn edit_type_candidates_name_escaped_partition_types_by_type_name(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "\"日本\":x")?;
    ttfm::db::tags::generate_tags_hive_partitioned(
        &store,
        &store.conn,
        &registry,
    )?;

    let types = ttfm::autocomplete::fetch_allowed_edit_types(
        &store, &registry, "", false,
    );
    assert!(types.contains(&"日本".to_string()), "{types:?}");
    assert!(!types.iter().any(|t| t.contains('%')), "{types:?}");
    Ok(())
}

#[test]
fn tag_pattern_finds_tags_of_types_containing_colon_in_table_view(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt", "b.txt"]);
    tag(&store, &registry, "filename:a.txt", "\"a:b\":c")?;
    tag(&store, &registry, "filename:b.txt", "a:\"b:d\"")?;

    let sorted = |query: &str| -> anyhow::Result<Vec<String>> {
        let mut found = names(&store, &registry, query)?;
        found.sort();
        Ok(found)
    };
    assert_eq!(sorted("tag:\"a:b:*\"")?, ["a:b:c", "a:b:d"]);
    assert_eq!(sorted("tag:\"a:*\"")?, ["a:b:c", "a:b:d"]);
    assert_eq!(sorted("tag:\"a:b:c\"")?, ["a:b:c"]);
    Ok(())
}

fn sorted_table_and_short_names(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let (mut table, mut short) = table_and_short_names(store, registry, query)?;
    table.sort();
    short.sort();
    Ok((table, short))
}

fn in_both(found: &[&str]) -> (Vec<String>, Vec<String>) {
    let v: Vec<String> = found.iter().map(|s| s.to_string()).collect();
    (v.clone(), v)
}

#[test]
fn tag_pattern_finds_tag_of_numeric_type_when_no_other_type_exists(
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = TagRegistry::with_standard();
    let store = Store::open(dir.path().join("db"))?;
    Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::edit::create_note(&store, &registry, "hello")?;
    tag(&store, &registry, "item_kind:note", "2024:x")?;

    assert_eq!(
        table_and_short_names(&store, &registry, "tag:\"2024:*\"")?,
        in_both(&["2024:x"])
    );
    Ok(())
}

#[test]
fn second_tag_of_type_with_long_escaped_name_reaches_tags_dictionary(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt", "b.txt"]);
    let ty = "日".repeat(27);
    tag(&store, &registry, "filename:a.txt", &format!("\"{ty}\":x"))?;
    tag(&store, &registry, "filename:b.txt", &format!("\"{ty}\":y"))?;

    let (x, y) = (format!("{ty}:x"), format!("{ty}:y"));
    assert_eq!(
        sorted_table_and_short_names(
            &store,
            &registry,
            &format!("tag:\"{ty}:*\"")
        )?,
        in_both(&[&x, &y])
    );
    Ok(())
}

#[test]
fn tag_of_type_too_long_for_partition_directory_is_rejected_before_writing(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    let ty = "日".repeat(28);

    assert!(
        tag(&store, &registry, "filename:a.txt", &format!("\"{ty}\":x"))
            .is_err()
    );
    assert!(names(&store, &registry, &format!("\"{ty}\":x"))?.is_empty());
    Ok(())
}

#[test]
fn escaped_backslash_in_query_matches_literal_backslash() -> anyhow::Result<()>
{
    let (store, registry, _dir) =
        setup_with_files(&["a.txt", "b.txt", "c.txt"]);
    tag(&store, &registry, "filename:a.txt", r#""a\\b":x"#)?;
    tag(&store, &registry, "filename:b.txt", "ab:y")?;
    tag(&store, &registry, "filename:c.txt", r#""a\\":w"#)?;

    let found =
        |query: &str| sorted_table_and_short_names(&store, &registry, query);
    assert_eq!(found(r#"tag:"a\\b:*""#)?, in_both(&[r"a\b:x"]));
    assert_eq!(found(r"tag:a\\b:*")?, in_both(&[r"a\b:x"]));
    assert_eq!(found(r#"tag:"a\\*""#)?, in_both(&[r"a\:w", r"a\b:x"]));
    assert_eq!(found(r#"tag:"a\\b:x""#)?, in_both(&[r"a\b:x"]));
    assert_eq!(found(r#""a\\*":*"#)?, in_both(&["a.txt", "c.txt"]));
    assert_eq!(found(r#""a\\b":x"#)?, in_both(&["a.txt"]));
    Ok(())
}

#[test]
fn tag_pattern_results_equal_glob_match_over_all_tags() -> anyhow::Result<()> {
    let tagged = [
        ("1.txt", "ab:1"),
        ("2.txt", r#""a\\b":2"#),
        ("3.txt", r#""a:b":3"#),
        ("4.txt", r#""a\?b":4"#),
        ("5.txt", r#""a\[b\]":5"#),
        ("6.txt", "xyz:6"),
    ];
    let files: Vec<&str> = tagged.iter().map(|(f, _)| *f).collect();
    let (store, registry, _dir) = setup_with_files(&files);
    for (file, tag_q) in tagged {
        tag(&store, &registry, &format!("filename:{file}"), tag_q)?;
    }
    let all = names(&store, &registry, "tag:\"*\"")?;

    for pattern in [
        "a?b:*",
        "a[:]b:*",
        r"a\\b:*",
        r"a\?b:*",
        r"a\[b\]:*",
        "a:*",
        "a:b:*",
        "ab:*",
        "*b:*",
        "a*",
        "x?z:6",
    ] {
        let mut expected: Vec<String> = all
            .iter()
            .filter(|name| {
                store
                    .conn
                    .query_row(
                        "SELECT ? GLOB ?",
                        [name.as_str(), pattern],
                        |r| r.get::<_, bool>(0),
                    )
                    .unwrap()
            })
            .cloned()
            .collect();
        expected.sort();
        let mut found =
            names(&store, &registry, &format!("tag:\"{pattern}\""))?;
        found.sort();
        assert_eq!(found, expected, "{pattern}");
    }
    Ok(())
}

#[test]
fn tag_pattern_with_literal_type_reads_no_partition_of_other_types(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt", "b.txt"]);
    tag(&store, &registry, "filename:a.txt", "proj:x")?;
    tag(&store, &registry, "filename:b.txt", "zzz:y")?;
    for entry in
        std::fs::read_dir(store.tags_dir().join("origin=user/type=zzz"))?
    {
        std::fs::write(entry?.path(), "not parquet")?;
    }

    assert!(names(&store, &registry, "tag:\"*\"").is_err());
    assert_eq!(names(&store, &registry, "tag:\"proj:*\"")?, ["proj:x"]);
    Ok(())
}

fn complete(
    store: &Store,
    registry: &TagRegistry,
    line: &str,
) -> anyhow::Result<Vec<String>> {
    use ttfm::cli::shell_completion::{
        shell_candidates, ShellKind, BASH_DEFAULT_WORDBREAKS,
    };
    let full = format!("ttfm {line}");
    let point = full.chars().count();
    let candidates = shell_candidates(
        store,
        registry,
        &full,
        point,
        BASH_DEFAULT_WORDBREAKS,
        ShellKind::Zsh,
        0,
        10,
    );
    Ok(candidates
        .into_iter()
        .map(|s| s.trim_end().to_string())
        .collect())
}

fn fetch_rank(store: &Store, spec: &str) -> Option<i64> {
    let content = spec
        .strip_prefix("tag:\"")
        .and_then(|s| s.strip_suffix('"'))?;
    let path = store.path_for_target(TargetTable::ItemReferences);
    let sql = format!(
        "SELECT rank FROM read_parquet('{}') \
         WHERE item_kind = 'tag' AND content = '{}'",
        path.to_string_lossy().replace('\'', "''"),
        content.replace('\'', "''"),
    );
    store.conn.query_row(&sql, [], |r| r.get(0)).ok()
}

fn fetch_file_rank(store: &Store, spec: &str) -> Option<i64> {
    let filename = spec.strip_prefix("filename:")?;
    let files = store.path_for_target(TargetTable::FileReferences);
    let locations = store.path_for_target(TargetTable::Locations);
    let sql = format!(
        "SELECT f.rank FROM read_parquet('{}') f \
         JOIN read_parquet('{}') l ON f.item_id = l.item_id \
         WHERE l.filename = '{}'",
        files.to_string_lossy().replace('\'', "''"),
        locations.to_string_lossy().replace('\'', "''"),
        filename.replace('\'', "''"),
    );
    store.conn.query_row(&sql, [], |r| r.get(0)).ok()
}

fn fetch_removed_rank(store: &Store, _spec: &str) -> Option<i64> {
    let path = store.path_for_target(TargetTable::RemovedFiles);
    let sql = format!(
        "SELECT rank FROM read_parquet('{}') WHERE path LIKE '%lost.txt'",
        path.to_string_lossy().replace('\'', "''")
    );
    store.conn.query_row(&sql, [], |r| r.get(0)).ok()
}

fn setup_with_root(
    names: &[&str],
) -> (Store, TagRegistry, TempDir, std::path::PathBuf) {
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
    (store, registry, dir, root)
}

#[test]
fn re_tagging_same_append_tag_is_noop_and_not_duplicated() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["notes.md"]);
    let r1 = tag(&store, &registry, "filename:notes.md", "project:x")?;
    assert_eq!(r1.updated, 1);
    let r2 = tag(&store, &registry, "filename:notes.md", "project:x")?;
    assert_eq!(r2.updated, 0);
    let res = search(&store, &registry, "filename:notes.md & project:");
    assert_eq!(res.len(), 1);
    Ok(())
}

#[test]
fn setting_rank_on_tag_definition_orders_completion_descending(
) -> anyhow::Result<()> {
    let files = &["a.txt", "b.txt", "c.txt", "d.txt"];
    let (store, registry, _dir) = setup_with_files(files);
    tag(&store, &registry, "filename:a.txt", "project:alpha")?;
    tag(&store, &registry, "filename:b.txt", "project:beta")?;
    tag(&store, &registry, "filename:c.txt", "project:other")?;
    tag(&store, &registry, "filename:d.txt", "project:ttfm")?;
    tag(&store, &registry, "tag:\"project:ttfm\"", "rank:100")?;
    let candidates = complete(&store, &registry, "search 'project:")?;
    assert_eq!(candidates.first().map(|s| s.as_str()), Some("project:ttfm"));
    Ok(())
}

#[test]
fn modifying_and_untagging_rank_applies_deltas_correctly() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "tag:\"project:ttfm\"", "rank:100")?;
    tag(&store, &registry, "tag:\"project:ttfm\"", "rank:50")?;
    assert_eq!(fetch_rank(&store, "tag:\"project:ttfm\""), Some(50));
    untag(&store, &registry, "tag:\"project:ttfm\"", "rank:")?;
    assert_eq!(fetch_rank(&store, "tag:\"project:ttfm\""), Some(0));
    Ok(())
}

#[test]
fn setting_rank_on_builtin_type_definition_stores_rank() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:size", "rank:1")?;
    let res = search(&store, &registry, "type:size");
    let expected = Some(ttfm::rank::SystemRank::SIZE + 1);
    assert_eq!(res.find("size").map(|i| i.rank), expected);
    untag(&store, &registry, "type:size", "rank:")?;
    let res_after = search(&store, &registry, "type:size");
    let expected_default = Some(ttfm::rank::SystemRank::SIZE);
    assert_eq!(res_after.find("size").map(|i| i.rank), expected_default);
    Ok(())
}

#[test]
fn setting_rank_on_file_item_updates_file_references_rank() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "rank:42")?;
    assert_eq!(fetch_file_rank(&store, "filename:a.txt"), Some(42));
    untag(&store, &registry, "filename:a.txt", "rank:")?;
    assert_eq!(fetch_file_rank(&store, "filename:a.txt"), Some(0));
    Ok(())
}

#[test]
fn setting_rank_on_removed_file_updates_removed_files_rank(
) -> anyhow::Result<()> {
    let (store, registry, _d, root) = setup_with_root(&["lost.txt"]);
    tag(&store, &registry, "filename:lost.txt", "color:red")?;
    std::fs::remove_file(root.join("lost.txt"))?;
    Indexer::new(&store, &registry).run_single(&root, None, false)?;
    tag(&store, &registry, "removed_file_path:*lost.txt", "rank:77")?;
    assert_eq!(
        fetch_removed_rank(&store, "removed_file_path:*lost.txt"),
        Some(77)
    );
    Ok(())
}

#[test]
fn oneview_origin_search_resolves_combined_builtin_rank() -> anyhow::Result<()>
{
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:size", "rank:1")?;
    let res = search(&store, &registry, "origin:builtin & type:size");
    let expected = Some(ttfm::rank::SystemRank::SIZE + 1);
    assert_eq!(res.find("size").map(|i| i.rank), expected);
    Ok(())
}

#[test]
fn materializing_builtin_type_does_not_pollute_user_tags_with_name(
) -> anyhow::Result<()> {
    let (store, registry, _dir) = setup_with_files(&["a.txt"]);
    tag(&store, &registry, "type:size", "rank:1")?;
    let path = store.path_for_target(TargetTable::UserTags);
    let sql = format!(
        "SELECT count(*) FROM read_parquet('{}') WHERE type = 'name'",
        path.to_string_lossy().replace('\'', "''")
    );
    let count: i64 = store.conn.query_row(&sql, [], |r| r.get(0))?;
    assert_eq!(count, 0);
    Ok(())
}

#[test]
fn tag_edit_leaves_no_temp_tags_dir() -> anyhow::Result<()> {
    let (store, registry, _dir) = setup();
    assert!(!store.temp_tags_dir().exists());

    edit(
        &store,
        &registry,
        "filename:foo.txt",
        Some("project:cx2"),
        QueryType::Tag,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )?;

    assert!(!store.temp_tags_dir().exists());
    Ok(())
}

#[test]
fn test_cli_tag_unmaterialized_item_reports_add_items() -> anyhow::Result<()> {
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let ttfm_home = root.join(".ttfm");
    let files = root.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("beta.txt"), "b")?;
    let run = |args: &[&str]| -> anyhow::Result<String> {
        let out = std::process::Command::new(ttfm_bin)
            .env("TTFM_HOME", &ttfm_home)
            .args(args)
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    };

    run(&["index", files.to_str().unwrap()])?;
    assert_eq!(
        run(&["-y", "tag", "filename:beta.txt", "project:ttfm"])?.trim(),
        "Updated tags: 1, files: 0."
    );
    assert_eq!(
        run(&["-y", "tag", "tag:\"project:ttfm\"", "rank:100"])?.trim(),
        "Updated tags: 5, files: 0, Add Items: 1."
    );
    Ok(())
}
