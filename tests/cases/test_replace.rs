use crate::cases::{find, path_q, setup};
use ttfm::{
    config::{ConflictPolicy, SkipScope},
    db::Store,
    edit::{edit, replace, EditResponse, QueryType, WriteOptions},
    tag::TagRegistry,
};

fn tag(store: &Store, registry: &TagRegistry, q: &str, e: &str) {
    edit(
        store,
        registry,
        q,
        Some(e),
        QueryType::Tag,
        None,
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
}

fn run(
    store: &Store,
    registry: &TagRegistry,
    old: &str,
    new: &str,
) -> anyhow::Result<EditResponse> {
    replace(
        store,
        registry,
        old,
        new,
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
}

fn names(store: &Store, registry: &TagRegistry, q: &str) -> Vec<String> {
    let mut v: Vec<String> = find(store, registry, q)
        .iter()
        .map(|i| i.raw_repr())
        .collect();
    v.sort();
    v
}

#[test]
fn replace_moves_an_append_tag_to_another_type() {
    let (store, registry, _d, _root) = setup(&["a.txt", "b.txt"]);
    tag(&store, &registry, "extension:txt", "project:A");
    let resp = run(&store, &registry, "project:A", "status:A").unwrap();
    assert_eq!((resp.updated, resp.deleted), (2, 2));
    assert_eq!(names(&store, &registry, "status:A"), ["a.txt", "b.txt"]);
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn replace_changes_only_items_matched_by_old() {
    let (store, registry, _d, _root) = setup(&["a.txt", "b.txt"]);
    tag(&store, &registry, "extension:txt", "project:A");
    run(&store, &registry, "filename:a.txt & project:A", "project:B").unwrap();
    assert_eq!(names(&store, &registry, "project:B"), ["a.txt"]);
    assert_eq!(names(&store, &registry, "project:A"), ["b.txt"]);
}

#[test]
fn replace_glob_target_keeps_the_new_label() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A project:B");
    run(&store, &registry, "project:*", "project:B").unwrap();
    assert_eq!(names(&store, &registry, "project:B"), ["a.txt"]);
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn replace_capture_carries_each_label_to_the_new_type() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A project:B");
    run(&store, &registry, "project:*", "proj:{1}").unwrap();
    assert_eq!(names(&store, &registry, "proj:A & proj:B"), ["a.txt"]);
    assert!(names(&store, &registry, "project:*").is_empty());
}

#[test]
fn replace_same_type_single_value_overwrites() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "rank:5");
    tag(&store, &registry, "filename:a.txt", "name:foo");
    run(&store, &registry, "rank:5", "rank:10").unwrap();
    run(&store, &registry, "name:foo", "name:bar").unwrap();
    assert_eq!(names(&store, &registry, "rank:10 & name:bar"), ["bar"]);
    assert!(names(&store, &registry, "rank:5").is_empty());
    assert!(names(&store, &registry, "name:foo").is_empty());
}

#[test]
fn replace_append_tag_with_a_single_value_of_another_type() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A");
    run(&store, &registry, "project:A", "name:foo").unwrap();
    assert_eq!(names(&store, &registry, "name:foo"), ["foo"]);
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn replace_name_or_rank_with_another_type_is_rejected() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "name:nice rank:5");
    assert!(run(&store, &registry, "name:nice", "project:x").is_err());
    assert!(run(&store, &registry, "name:nice", "rank:10").is_err());
    assert!(run(&store, &registry, "rank:5", "project:x").is_err());
    assert!(run(&store, &registry, "rank:5", "name:other").is_err());
    assert!(
        run(&store, &registry, &path_q(&root.join("a.txt")), "rank:10")
            .is_err()
    );
    assert_eq!(names(&store, &registry, "name:nice & rank:5"), ["nice"]);
    assert!(names(&store, &registry, "project:x").is_empty());
    assert!(root.join("a.txt").exists());
}

#[test]
fn replace_extension_renames_the_file() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let resp = run(&store, &registry, "extension:txt", "extension:md").unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(root.join("a.md").exists() && !root.join("a.txt").exists());
}

#[test]
fn replace_path_with_a_non_location_type_houses_the_file_in_itemfile() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let resp =
        run(&store, &registry, &path_q(&root.join("a.txt")), "project:A")
            .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!root.join("a.txt").exists());
    assert_eq!(find(&store, &registry, "project:A").len(), 1);
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
}

#[test]
fn replace_path_with_another_path_moves_the_file() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    let resp = run(&store, &registry, &path_q(&a), &path_q(&b)).unwrap();
    assert_eq!((resp.fs_ops, resp.deleted), (1, 0));
    assert!(b.exists() && !a.exists());
    assert_eq!(find(&store, &registry, &path_q(&b)).len(), 1);
}

#[test]
fn replace_mtime_with_another_mtime_sets_the_file_time() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "mtime:2020-01-01");
    let resp =
        run(&store, &registry, "mtime:2020", "mtime:2021-06-01").unwrap();
    assert_eq!((resp.fs_ops, resp.deleted), (1, 0));
    assert_eq!(names(&store, &registry, "mtime:2021-06-01"), ["a.txt"]);
    assert!(names(&store, &registry, "mtime:2020").is_empty());
}

#[test]
fn replace_with_the_same_tag_writes_nothing() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:B");
    let resp = run(&store, &registry, "project:B", "project:B").unwrap();
    assert_eq!((resp.updated, resp.deleted, resp.fs_ops), (0, 0, 0));
    assert_eq!(names(&store, &registry, "project:B"), ["a.txt"]);
}

#[test]
fn replace_errors_and_changes_nothing_on_unreplaceable_pairs() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A");
    let a = path_q(&root.join("a.txt"));
    for (old, new) in [
        ("extension:txt", "project:A"),
        ("mtime:2020", "project:A"),
        ("filename:a.txt", path_q(&root.join("b.txt")).as_str()),
        (a.as_str(), "filename:b.txt"),
        (a.as_str(), "extension:md"),
        (a.as_str(), "mtime:2020"),
        ("size:5", "project:A"),
        ("item_kind:file", "project:A"),
        ("project:A", "size:5"),
        ("project:A", "content:x"),
        ("project:A", "item_id:1"),
    ] {
        assert!(run(&store, &registry, old, new).is_err(), "{old} -> {new}");
    }
    assert!(root.join("a.txt").exists() && !root.join("b.txt").exists());
    assert_eq!(names(&store, &registry, "project:A"), ["a.txt"]);
}

#[test]
fn replace_errors_say_whether_old_or_new_is_wrong() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A");
    for (old, new, side) in [
        ("project:A", "size:5", "NEW"),
        ("size:2", "project:C", "OLD"),
        ("project:A", "status:a*", "NEW"),
        ("project:A", "status:A status:B", "NEW"),
        ("project:A & (size:)", "project:B", "OLD"),
    ] {
        let err = run(&store, &registry, old, new).unwrap_err().to_string();
        assert!(err.starts_with(side), "{old} -> {new}: {err}");
    }
}

#[test]
fn replace_glob_type_hitting_an_unreplaceable_tag_names_it() {
    let (store, registry, _d, _root) = setup(&["Alpha.txt"]);
    tag(&store, &registry, "filename:Alpha.txt", "project:Alpha");
    let err = run(&store, &registry, "*:Alpha*", "project:B").unwrap_err();
    assert!(err.to_string().contains("filename"), "{err}");
    assert_eq!(names(&store, &registry, "project:Alpha"), ["Alpha.txt"]);
    assert!(names(&store, &registry, "project:B").is_empty());
}

#[test]
fn replace_glob_type_errors_list_every_item_once_per_type_and_reason() {
    let (store, registry, _d, _root) = setup(&["Alpha1.txt", "Alpha2.txt"]);
    let err = run(&store, &registry, "*:Alpha*", "project:B")
        .unwrap_err()
        .to_string();
    let lines: Vec<&str> = err.lines().skip(1).collect();
    let mut sorted = lines.clone();
    sorted.sort();
    assert_eq!(lines, sorted, "{err}");
    for ty in ["filename", "stem"] {
        let hits: Vec<&&str> = lines
            .iter()
            .filter(|l| l.contains(&format!("{ty}:Alpha")))
            .collect();
        assert_eq!(hits.len(), 1, "{err}");
        assert!(
            hits[0].contains(&format!("{ty}:Alpha1"))
                && hits[0].contains(&format!("{ty}:Alpha2")),
            "{err}"
        );
    }
}

#[test]
fn replace_glob_type_does_not_hit_bare_labels() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A");
    run(&store, &registry, "*:A", "status:A").unwrap();
    assert_eq!(names(&store, &registry, "status:A"), ["a.txt"]);
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn replace_glob_type_does_not_hit_mtime_the_pattern_does_not_match() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "memo:x1");
    run(&store, &registry, "*:x*", "status:B").unwrap();
    assert_eq!(names(&store, &registry, "status:B"), ["a.txt"]);
    assert!(names(&store, &registry, "memo:x1").is_empty());
}

#[test]
fn replace_captured_new_type_is_checked_per_item() {
    let (store, registry, _d, _root) = setup(&["a.txt", "b.txt"]);
    tag(&store, &registry, "filename:a.txt", "kind:project");
    tag(&store, &registry, "filename:b.txt", "kind:item_kind");
    assert!(run(&store, &registry, "kind:*", "{1}:x").is_err());
    assert!(run(&store, &registry, "kind:* - memo:x*", "{1}:x").is_err());
    assert!(names(&store, &registry, "project:x").is_empty());
    assert_eq!(names(&store, &registry, "kind:project"), ["a.txt"]);
}

#[test]
fn replace_keeps_old_on_items_new_cannot_reach() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "memo:A");
    tag(&store, &registry, "type:memo", "memo:A");
    let resp = run(&store, &registry, "memo:A", "extension:md").unwrap();
    assert!(resp.has_skipped);
    assert!(root.join("a.md").exists());
    assert_eq!(find(&store, &registry, "type:memo & memo:A").len(), 1);
    assert!(find(&store, &registry, "extension:md & memo:A").is_empty());
}

#[test]
fn replace_rejects_what_the_top_level_cannot_hold() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A status:wip");
    for old in [
        "project:A | project:B",
        "(project:A | project:B)",
        "(project:A & status:wip) - size:>1GB",
        "project:A & (size:)",
        "project:",
        "count()",
    ] {
        assert!(run(&store, &registry, old, "project:B").is_err(), "{old}");
    }
    assert!(names(&store, &registry, "project:B").is_empty());
}

#[test]
fn replace_top_level_errors_show_how_to_fix_old() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    for old in [
        "project:A | project:B",
        "(project:A & status:wip) - size:>1GB",
        "count()",
    ] {
        let err = run(&store, &registry, old, "project:B")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'(project:A | project:B) & status:wip'"),
            "{old}: {err}"
        );
    }
}

#[test]
fn replace_target_outside_parentheses_wins() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A status:wip");
    run(
        &store,
        &registry,
        "project:A & (status:wip | status:todo)",
        "project:B",
    )
    .unwrap();
    assert_eq!(
        names(&store, &registry, "project:B & status:wip"),
        ["a.txt"]
    );
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn replace_target_inside_the_only_parentheses() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A status:wip");
    run(&store, &registry, "(project:A & status:wip)", "status:done").unwrap();
    assert_eq!(
        names(&store, &registry, "project:A & status:done"),
        ["a.txt"]
    );
    assert!(names(&store, &registry, "status:wip").is_empty());
}

#[test]
fn replace_target_on_the_difference_side_still_adds_new() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A status:wip");
    run(
        &store,
        &registry,
        "(project:A & status:wip) - archived:yes",
        "archived:no",
    )
    .unwrap();
    assert_eq!(
        names(&store, &registry, "project:A & status:wip & archived:no"),
        ["a.txt"]
    );
}

#[test]
fn replace_new_must_be_one_typed_tag() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A");
    assert!(run(&store, &registry, "project:A", "status:A status:B").is_err());
    assert_eq!(names(&store, &registry, "project:A"), ["a.txt"]);
}

#[test]
fn replace_accepts_volatile_items_inside_parentheses() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A");
    run(&store, &registry, "project:A - (type:*)", "project:B").unwrap();
    assert_eq!(names(&store, &registry, "project:B"), ["a.txt"]);
}

#[test]
fn replace_skipped_item_keeps_its_files_in_either_skip_scope() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    crate::cases::reindex(&store, &registry, &root);
    for scope in [SkipScope::Item, SkipScope::FsOnly] {
        let resp = replace(
            &store,
            &registry,
            "filename:a.txt & path:*",
            "name:{1}",
            WriteOptions::noconfirm()
                .on_conflict(ConflictPolicy::Skip)
                .skip_scope(scope),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(resp.has_skipped);
        assert_eq!((resp.updated, resp.deleted, resp.fs_ops), (0, 0, 0));
        assert!(root.join("a.txt").exists() && root.join("b.txt").exists());
    }
}

#[test]
fn replace_ignores_fs_only_skip_scope_on_a_rename_conflict() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    tag(&store, &registry, "extension:txt", "project:A");
    let resp = replace(
        &store,
        &registry,
        "project:A",
        "filename:same.txt",
        WriteOptions::noconfirm()
            .on_conflict(ConflictPolicy::Skip)
            .skip_scope(SkipScope::FsOnly),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(resp.has_skipped);
    assert!(root.join("same.txt").exists());
    let kept: Vec<&str> = ["a.txt", "b.txt"]
        .into_iter()
        .filter(|f| root.join(f).exists())
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(names(&store, &registry, "project:A"), kept);
    assert!(
        names(&store, &registry, "filename:same.txt & project:A").is_empty()
    );
}

fn run_first(
    store: &Store,
    registry: &TagRegistry,
    old: &str,
    new: &str,
) -> EditResponse {
    replace(
        store,
        registry,
        old,
        new,
        WriteOptions::noconfirm().on_conflict(ConflictPolicy::First),
        &mut Vec::new(),
    )
    .unwrap()
}

#[test]
fn replace_first_deletes_only_the_old_label_behind_the_adopted_new() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A project:B");
    let resp = run_first(&store, &registry, "project:*", "name:{1}");
    assert_eq!((resp.updated, resp.deleted), (1, 1));
    assert_eq!(names(&store, &registry, "name:A & project:B"), ["A"]);
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn replace_first_without_target_captures_deletes_the_target() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "filename:a.txt",
        "status:x status:y project:A",
    );
    let resp = run_first(&store, &registry, "status:* & project:A", "name:{1}");
    assert_eq!((resp.updated, resp.deleted), (1, 1));
    assert_eq!(
        names(&store, &registry, "name:x & status:x & status:y"),
        ["x"]
    );
    assert!(names(&store, &registry, "project:A").is_empty());
}

#[test]
fn cli_replace_reports_updated_and_deleted_tags() -> anyhow::Result<()> {
    use std::process::Command;
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let files = root.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("a.txt"), "a")?;
    let run = |args: &[&str]| {
        Command::new(ttfm_bin)
            .env("TTFM_HOME", root.join(".ttfm"))
            .args(args)
            .output()
    };
    run(&["index", files.to_str().unwrap()])?;
    run(&["-y", "tag", "filename:a.txt", "project:A"])?;
    let out = run(&["-y", "replace", "project:A", "status:A"])?;
    assert!(String::from_utf8_lossy(&out.stdout).contains("deleted tags: 1"));
    let status = run(&["search", "--short", "status:A"])?;
    assert!(String::from_utf8_lossy(&status.stdout).contains("a.txt"));
    Ok(())
}

#[test]
fn cli_replace_help_explains_target_and_file_deletion() -> anyhow::Result<()> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttfm"))
        .args(["replace", "--help"])
        .output()?;
    let help = String::from_utf8(out.stdout)?;
    for phrase in [
        "最も外側にあるタグのうち最後のタグ",
        "NEW を付け",
        "実ファイルを Itemfile へ移動",
    ] {
        assert!(help.contains(phrase), "{phrase}: {help}");
    }
    Ok(())
}
