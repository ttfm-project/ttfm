use crate::cases::{find, path_q, reindex, setup};
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use ttfm::{
    db::Store,
    edit::{edit, EditResponse, QueryType, WriteOptions},
    response::Item,
    tag::TagRegistry,
    types::ItemId,
};

fn run(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    e: &str,
    t: QueryType,
) -> anyhow::Result<EditResponse> {
    edit(
        store,
        registry,
        q,
        Some(e),
        t,
        None,
        WriteOptions::default(),
        &mut Vec::new(),
    )
}

fn ids(items: Vec<Item>) -> Vec<ItemId> {
    items.into_iter().map(|i| i.id).collect()
}

fn running_as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn expected_epoch(local: &str) -> i64 {
    use chrono::TimeZone;
    let naive =
        chrono::NaiveDateTime::parse_from_str(local, "%Y-%m-%dT%H:%M:%S")
            .unwrap();
    chrono::Local
        .from_local_datetime(&naive)
        .unwrap()
        .timestamp()
}

fn second_device_dir() -> Option<PathBuf> {
    let cand = std::env::var("TTFM_TEST_XDEV_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/dev/shm"));
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    (cand.is_dir() && dev(&cand) != dev(&std::env::temp_dir())).then_some(cand)
}

fn warn_skip() {
    writeln!(
        std::io::stderr(),
        "skipped cross-device test: set TTFM_TEST_XDEV_DIR to a directory on \
         another filesystem, e.g. /dev/shm or a tmpfs mount"
    )
    .ok();
}

#[test]
fn rename_by_stem_moves_the_file_and_updates_the_index() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run(
        &store,
        &registry,
        "filename:a.txt",
        "stem:b",
        QueryType::Tag,
    )
    .unwrap();
    assert!(root.join("b.txt").exists() && !root.join("a.txt").exists());
    assert_eq!(find(&store, &registry, "filename:b.txt").len(), 1);
}

#[test]
fn parentdir_change_across_devices_keeps_the_item() {
    let Some(other) = second_device_dir() else {
        return warn_skip();
    };
    let dest = other.join("ttfm_xdev_probe");
    std::fs::remove_dir_all(&dest).ok();
    std::fs::create_dir_all(&dest).unwrap();
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let id = find(&store, &registry, "filename:a.txt")[0].id.clone();
    let mtime = std::fs::metadata(root.join("a.txt")).unwrap().mtime();

    let e = format!("parentdir:{}", dest.display());
    run(&store, &registry, "filename:a.txt", &e, QueryType::Tag).unwrap();

    assert!(dest.join("a.txt").exists() && !root.join("a.txt").exists());
    assert_eq!(
        std::fs::metadata(dest.join("a.txt")).unwrap().mtime(),
        mtime
    );
    assert_eq!(find(&store, &registry, "filename:a.txt")[0].id, id);
    std::fs::remove_dir_all(&dest).ok();
}

#[test]
fn mtime_edit_sets_the_file_attribute_and_reindexes() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let resp = run(
        &store,
        &registry,
        "filename:a.txt",
        "mtime:2020-01-01",
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(
        !resp.has_skipped,
        "has_skipped should be false for successful attr edit"
    );
    let on_disk = std::fs::metadata(root.join("a.txt")).unwrap().mtime();
    assert_eq!(on_disk, expected_epoch("2020-01-01T00:00:00"));
    assert_eq!(find(&store, &registry, "mtime:2020").len(), 1);
}

#[test]
fn colliding_target_is_reported_as_an_error() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let err = run(
        &store,
        &registry,
        "filename:a.txt",
        "stem:b",
        QueryType::Tag,
    )
    .unwrap_err();
    assert!(err.to_string().contains("b.txt"));
    assert!(root.join("a.txt").exists());
}

#[test]
fn partial_location_untag_is_rejected() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    assert!(run(
        &store,
        &registry,
        "filename:a.txt",
        "stem:",
        QueryType::Untag
    )
    .is_err());
    assert!(run(
        &store,
        &registry,
        "filename:a.txt",
        "mtime:",
        QueryType::Untag
    )
    .is_err());
}

#[test]
fn overlapping_location_tags_are_rejected() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let e = format!("path:{}/z.txt stem:y", root.display());
    assert!(
        run(&store, &registry, "filename:a.txt", &e, QueryType::Tag).is_err()
    );
}

#[test]
fn path_edit_renames_the_file_and_keeps_the_item_and_its_tags() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run(
        &store,
        &registry,
        "filename:a.txt",
        "project:A",
        QueryType::Tag,
    )
    .unwrap();
    let id = find(&store, &registry, "filename:a.txt")[0].id.clone();
    let to = root.join("b.txt");
    let resp = run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&to),
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(to.exists() && !root.join("a.txt").exists());
    assert_eq!(ids(find(&store, &registry, &path_q(&to))), vec![id.clone()]);
    assert_eq!(ids(find(&store, &registry, "project:A")), vec![id]);
}

#[test]
fn path_edit_creates_missing_parent_directories() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let to = root.join("x/y/a.txt");
    run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&to),
        QueryType::Tag,
    )
    .unwrap();
    assert!(to.exists() && !root.join("a.txt").exists());
    assert_eq!(find(&store, &registry, &path_q(&to)).len(), 1);
}

#[test]
fn path_edit_of_a_directory_carries_its_contents() {
    let (store, registry, _d, root) = setup(&["d/c.txt"]);
    let child = find(&store, &registry, "filename:c.txt")[0].id.clone();
    run(
        &store,
        &registry,
        &path_q(&root.join("d")),
        &path_q(&root.join("e")),
        QueryType::Tag,
    )
    .unwrap();
    assert!(root.join("e/c.txt").exists() && !root.join("d").exists());
    assert_eq!(
        ids(find(&store, &registry, &path_q(&root.join("e/c.txt")))),
        vec![child]
    );
}

#[test]
fn path_edit_into_an_unindexed_directory_indexes_the_moved_file() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let outside = root.parent().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let id = find(&store, &registry, "filename:a.txt")[0].id.clone();
    let to = outside.join("a.txt");
    run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&to),
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(ids(find(&store, &registry, &path_q(&to))), vec![id]);
}

#[test]
fn path_edit_with_a_capture_moves_each_match() {
    let (store, registry, _d, root) = setup(&["x1.log", "x2.log"]);
    let q = format!("path:{}/*.log", root.display());
    let e = format!("path:{}/logs/{{1}}.txt", root.display());
    let resp = run(&store, &registry, &q, &e, QueryType::Tag).unwrap();
    assert_eq!(resp.fs_ops, 2);
    assert!(
        root.join("logs/x1.txt").exists() && root.join("logs/x2.txt").exists()
    );
}

#[test]
fn path_edit_onto_an_existing_file_aborts_without_moving() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let err = run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&root.join("b.txt")),
        QueryType::Tag,
    )
    .unwrap_err();
    assert!(err.to_string().contains("b.txt"));
    assert!(root.join("a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("b.txt")).unwrap(),
        "b.txt"
    );
}

#[test]
fn path_untag_houses_the_file_in_itemfile_and_keeps_the_tagged_item() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run(
        &store,
        &registry,
        "filename:a.txt",
        "project:A",
        QueryType::Tag,
    )
    .unwrap();
    let id = find(&store, &registry, "filename:a.txt")[0].id.clone();
    let resp = run(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!resp.has_skipped);
    assert!(!root.join("a.txt").exists());
    assert!(find(&store, &registry, "filename:a.txt").is_empty());
    assert_eq!(ids(find(&store, &registry, "project:A")), vec![id]);
    assert_eq!(ids(find(&store, &registry, "itemfile:*")), vec![id]);
}

#[test]
fn path_untag_of_a_file_indexes_its_parent_directory() {
    let (store, registry, _d, root) = setup(&["d/c.txt"]);
    std::fs::write(root.join("d/new.txt"), "n").unwrap();
    run(
        &store,
        &registry,
        "filename:c.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    assert!(!root.join("d/c.txt").exists());
    assert_eq!(find(&store, &registry, "filename:new.txt").len(), 1);
}

#[test]
fn path_untag_with_a_label_deletes_only_that_link() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    reindex(&store, &registry, &root);
    let resp = run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&root.join("b.txt")),
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(root.join("a.txt").exists() && !root.join("b.txt").exists());
    assert_eq!(find(&store, &registry, "filename:a.txt").len(), 1);
    assert!(find(&store, &registry, "filename:b.txt").is_empty());
}

#[test]
fn path_untag_without_a_label_houses_every_link() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    reindex(&store, &registry, &root);
    let resp = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some("path:"),
        QueryType::Untag,
        None,
        WriteOptions::noconfirm()
            .on_conflict(ttfm::config::ConflictPolicy::First),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!root.join("a.txt").exists() && !root.join("b.txt").exists());
    assert!(find(&store, &registry, "filename:a.txt").is_empty());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
}

#[test]
fn path_untag_with_a_label_the_item_lacks_deletes_nothing() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let mut warnings = Vec::new();
    let resp = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some(&path_q(&root.join("b.txt"))),
        QueryType::Untag,
        None,
        WriteOptions::default(),
        &mut warnings,
    )
    .unwrap();
    assert!(warnings.is_empty());
    assert_eq!(resp.fs_ops, 0);
    assert!(root.join("a.txt").exists() && root.join("b.txt").exists());
}

#[test]
fn path_untag_of_a_symlink_keeps_the_link_target() {
    let (store, registry, _d, root) = setup(&["t/target.txt"]);
    std::os::unix::fs::symlink(
        root.join("t/target.txt"),
        root.join("link.txt"),
    )
    .unwrap();
    reindex(&store, &registry, &root);
    let resp = run(
        &store,
        &registry,
        "filename:link.txt",
        &path_q(&root.join("link.txt")),
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(root.join("link.txt").symlink_metadata().is_err());
    assert!(root.join("t/target.txt").exists());
}

#[test]
fn path_untag_without_a_label_unlinks_symlink_and_houses_target() {
    let (store, registry, _d, root) = setup(&["t/target.txt"]);
    std::os::unix::fs::symlink(
        root.join("t/target.txt"),
        root.join("link.txt"),
    )
    .unwrap();
    reindex(&store, &registry, &root);
    let resp = run(
        &store,
        &registry,
        "filename:link.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(root.join("link.txt").symlink_metadata().is_err());
    assert!(!root.join("t/target.txt").exists());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
}

#[test]
fn path_untag_on_directory_errors_while_item_id_deletes_empty_dir() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::create_dir(root.join("empty")).unwrap();
    reindex(&store, &registry, &root);
    assert!(run(
        &store,
        &registry,
        &path_q(&root.join("empty")),
        "path:",
        QueryType::Untag,
    )
    .is_err());
    assert!(root.join("empty").exists());

    let resp = run(
        &store,
        &registry,
        &path_q(&root.join("empty")),
        "item_id:",
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!root.join("empty").exists());
}

#[test]
fn item_id_untag_of_a_non_empty_directory_aborts_non_interactively() {
    let (store, registry, _d, root) = setup(&["d/c.txt", "a.txt"]);
    let q = format!("{} | filename:a.txt", path_q(&root.join("d")));
    let err =
        run(&store, &registry, &q, "item_id:", QueryType::Untag).unwrap_err();
    assert!(err.to_string().contains("not empty"));
    assert!(root.join("d/c.txt").exists() && root.join("a.txt").exists());
}

#[test]
fn item_id_untag_of_an_indexing_directory_leaves_its_parent_unindexed() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run(
        &store,
        &registry,
        "filename:a.txt",
        "project:A",
        QueryType::Tag,
    )
    .unwrap();
    let sibling = root.parent().unwrap().join("sibling");
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(sibling.join("s.txt"), "s").unwrap();
    run(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let resp = run(
        &store,
        &registry,
        &path_q(&root),
        "item_id:",
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!root.exists());
    assert!(find(&store, &registry, "filename:s.txt").is_empty());
    assert!(find(&store, &registry, "filename:a.txt").is_empty());
    assert_eq!(find(&store, &registry, "project:A").len(), 1);
}

#[test]
fn path_untag_with_a_missing_source_aborts_without_deleting() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    std::fs::remove_file(root.join("a.txt")).unwrap();
    let err = run(
        &store,
        &registry,
        "extension:txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap_err();
    assert!(err.to_string().contains("a.txt"));
    assert!(root.join("b.txt").exists());
}

#[test]
fn path_untag_in_an_unwritable_directory_aborts_without_deleting() {
    if running_as_root() {
        return;
    }
    let (store, registry, _d, root) = setup(&["ro/a.txt", "b.txt"]);
    let ro = root.join("ro");
    std::fs::set_permissions(&ro, Permissions::from_mode(0o555)).unwrap();
    let res = run(
        &store,
        &registry,
        "extension:txt",
        "path:",
        QueryType::Untag,
    );
    std::fs::set_permissions(&ro, Permissions::from_mode(0o755)).unwrap();
    assert!(res.unwrap_err().to_string().contains("cannot write"));
    assert!(ro.join("a.txt").exists() && root.join("b.txt").exists());
}

#[test]
fn path_edit_of_an_indexing_directory_leaves_the_source_parent_unindexed() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run(
        &store,
        &registry,
        "filename:a.txt",
        "project:A",
        QueryType::Tag,
    )
    .unwrap();
    let id = find(&store, &registry, "filename:a.txt")[0].id.clone();
    let base = root.parent().unwrap().to_path_buf();
    let (sibling, other) = (base.join("sibling"), base.join("other"));
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(sibling.join("s.txt"), "s").unwrap();
    std::fs::create_dir(&other).unwrap();
    reindex(&store, &registry, &other);
    let to = other.join("moved");
    run(
        &store,
        &registry,
        &path_q(&root),
        &path_q(&to),
        QueryType::Tag,
    )
    .unwrap();
    assert!(to.join("a.txt").exists() && !root.exists());
    assert_eq!(
        ids(find(&store, &registry, &path_q(&to.join("a.txt")))),
        vec![id.clone()]
    );
    assert_eq!(ids(find(&store, &registry, "project:A")), vec![id]);
    assert!(find(&store, &registry, &path_q(&root)).is_empty());
    assert!(find(&store, &registry, "filename:s.txt").is_empty());
}

#[test]
fn path_edit_into_new_directories_indexes_each_of_them() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let other = root.parent().unwrap().join("other");
    std::fs::create_dir(&other).unwrap();
    reindex(&store, &registry, &other);
    let to = other.join("x/y/a.txt");
    run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&to),
        QueryType::Tag,
    )
    .unwrap();
    assert!(to.exists());
    assert_eq!(find(&store, &registry, &path_q(&other.join("x"))).len(), 1);
    assert_eq!(
        find(&store, &registry, &path_q(&other.join("x/y"))).len(),
        1
    );
}

#[test]
fn path_untag_with_a_non_canonical_label_deletes_that_link() {
    let (store, registry, _d, root) = setup(&["a.txt", "sub/x.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    std::fs::hard_link(root.join("a.txt"), root.join("c.txt")).unwrap();
    let alias = root.parent().unwrap().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    reindex(&store, &registry, &root);
    let dotted = run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&root.join("sub/../b.txt")),
        QueryType::Untag,
    )
    .unwrap();
    let aliased = run(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&alias.join("c.txt")),
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!((dotted.fs_ops, aliased.fs_ops), (1, 1));
    assert!(!root.join("b.txt").exists() && !root.join("c.txt").exists());
    assert!(root.join("a.txt").exists());
}

#[test]
fn mtime_edit_of_an_indexing_directory_leaves_its_parent_unindexed() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let sib = root.parent().unwrap().join("sib");
    std::fs::create_dir(&sib).unwrap();
    std::fs::write(sib.join("s.txt"), "s").unwrap();
    let id = find(&store, &registry, &path_q(&root))[0].id.clone();
    run(
        &store,
        &registry,
        &path_q(&root),
        "mtime:2020-01-01",
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&root).unwrap().mtime(),
        expected_epoch("2020-01-01T00:00:00")
    );
    assert_eq!(ids(find(&store, &registry, &path_q(&root))), vec![id]);
    assert!(find(&store, &registry, "filename:s.txt").is_empty());
}

#[test]
fn path_untag_with_a_label_under_a_vanished_directory_aborts() {
    let (store, registry, _d, root) = setup(&["d/c.txt"]);
    std::fs::remove_dir_all(root.join("d")).unwrap();
    let err = run(
        &store,
        &registry,
        "filename:c.txt",
        &path_q(&root.join("d/c.txt")),
        QueryType::Untag,
    )
    .unwrap_err();
    assert!(err.to_string().contains("is gone"), "{err}");
}

#[test]
fn path_untag_with_several_labels_deletes_each_of_them() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let (a, b, c) =
        (root.join("a.txt"), root.join("b.txt"), root.join("c.txt"));
    std::fs::hard_link(&a, &b).unwrap();
    std::fs::hard_link(&a, &c).unwrap();
    reindex(&store, &registry, &root);
    let e = format!("{} {}", path_q(&a), path_q(&b));
    let resp =
        run(&store, &registry, "filename:c.txt", &e, QueryType::Untag).unwrap();
    assert_eq!(resp.fs_ops, 2);
    assert!(!a.exists() && !b.exists() && c.exists());
    assert_eq!(find(&store, &registry, "filename:c.txt").len(), 1);
}
