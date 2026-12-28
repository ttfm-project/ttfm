use crate::cases::{
    btime_supported, change_recorded_device, find, one, path_q, reindex,
    run_tag, setup, values,
};
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use ttfm::{
    db::Store,
    edit::{
        create_note, edit, ConflictPolicy, EditOp, EditResponse,
        HardlinkPolicy, QueryType, WriteOptions,
    },
    response::Item,
    tag::TagRegistry,
    types::ItemId,
};

fn op_of<'a>(q: &'a str, e: &'a str, t: QueryType) -> EditOp<'a> {
    match t {
        QueryType::Tag => EditOp::Tag {
            search_query: q,
            edit_query: Some(e),
        },
        QueryType::Untag => EditOp::Untag {
            search_query: q,
            tag_query: e,
            tag_condition: None,
        },
    }
}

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
        op_of(q, e, t),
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
fn location_edits_move_the_file_and_keep_the_item_and_its_tags() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "x1.log", "x2.log", "d/c.txt"]);
    let base = root.parent().unwrap().to_path_buf();
    let (other, outside) = (base.join("other"), base.join("outside"));
    for dir in [&other, &outside] {
        std::fs::create_dir(dir).unwrap();
    }
    reindex(&store, &registry, &other);
    let tag = |q: &str, e: &str| {
        run(&store, &registry, q, e, QueryType::Tag).unwrap()
    };
    tag("filename:a.txt", "project:A");
    let id = find(&store, &registry, "filename:a.txt")[0].id;

    let resp = tag("filename:a.txt", "mtime:2020-01-01");
    assert_eq!((resp.fs_ops, resp.has_skipped), (1, false));
    assert_eq!(
        std::fs::metadata(root.join("a.txt")).unwrap().mtime(),
        expected_epoch("2020-01-01T00:00:00")
    );
    assert_eq!(ids(find(&store, &registry, "mtime:2020")), [id]);

    let mut from = root.join("a.txt");
    for (edit, to) in [
        ("stem:b".to_string(), root.join("b.txt")),
        (path_q(&root.join("c.txt")), root.join("c.txt")),
        (path_q(&other.join("x/y/a.txt")), other.join("x/y/a.txt")),
        (path_q(&outside.join("a.txt")), outside.join("a.txt")),
    ] {
        let resp = tag(&path_q(&from), &edit);
        assert_eq!((resp.fs_ops, resp.has_skipped), (1, false), "{edit}");
        assert!(to.exists() && !from.exists(), "{edit}");
        assert_eq!(ids(find(&store, &registry, &path_q(&to))), [id], "{edit}");
        assert_eq!(ids(find(&store, &registry, "project:A")), [id], "{edit}");
        from = to;
    }
    for dir in [other.join("x"), other.join("x/y")] {
        assert_eq!(find(&store, &registry, &path_q(&dir)).len(), 1, "{dir:?}");
    }

    let logs = format!("path:{}/*.log", root.display());
    let to = format!("path:{}/logs/{{1}}.txt", root.display());
    assert_eq!(tag(&logs, &to).fs_ops, 2);
    assert!(
        root.join("logs/x1.txt").exists() && root.join("logs/x2.txt").exists()
    );

    let child = ids(find(&store, &registry, &path_q(&root.join("d/c.txt"))));
    assert_eq!(child.len(), 1);
    tag(&path_q(&root.join("d")), &path_q(&root.join("e")));
    let moved = root.join("e/c.txt");
    assert!(moved.exists() && !root.join("d").exists());
    assert_eq!(ids(find(&store, &registry, &path_q(&moved))), child);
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
fn impossible_edits_are_rejected_and_leave_the_files() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "d/c.txt", "gone/g.txt", "ro/r.txt"]);
    let empty = root.join("empty");
    std::fs::create_dir(&empty).unwrap();
    reindex(&store, &registry, &root);
    let (tag, untag) = (QueryType::Tag, QueryType::Untag);
    let error = |q: &str, e: &str, t| match run(&store, &registry, q, e, t) {
        Ok(_) => panic!("{q} {e} must be rejected"),
        Err(err) => err.to_string(),
    };

    let a = "filename:a.txt";
    let onto_b = path_q(&root.join("b.txt"));
    let twice = format!("path:{}/z.txt stem:y", root.display());
    let (empty_q, d_q) = (path_q(&empty), path_q(&root.join("d")));
    let a_and_d = format!("{d_q} | {a}");
    for (q, e, t, part) in [
        (a, "stem:b", tag, "b.txt"),
        (a, onto_b.as_str(), tag, "b.txt"),
        (a, twice.as_str(), tag, ""),
        (a, "stem:", untag, ""),
        (a, "mtime:", untag, ""),
        (empty_q.as_str(), "path:", untag, ""),
        (a_and_d.as_str(), "item_id:", untag, "not empty"),
    ] {
        let err = error(q, e, t);
        assert!(err.contains(part), "{q} {e}: {err}");
    }

    let ro = root.join("ro");
    if !running_as_root() {
        std::fs::set_permissions(&ro, Permissions::from_mode(0o555)).unwrap();
        let q = "filename:r.txt | filename:b.txt";
        let res = run(&store, &registry, q, "path:", untag);
        std::fs::set_permissions(&ro, Permissions::from_mode(0o755)).unwrap();
        let err = res.unwrap_err().to_string();
        assert!(err.contains("cannot write"), "{err}");
    }

    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a.txt");
    std::fs::remove_file(root.join("a.txt")).unwrap();
    std::fs::remove_dir_all(root.join("gone")).unwrap();
    let gone_q = path_q(&root.join("gone/g.txt"));
    for (q, e, part) in [
        ("filename:a.txt | filename:b.txt", "path:", "a.txt"),
        ("filename:g.txt", gone_q.as_str(), "is gone"),
    ] {
        let err = error(q, e, untag);
        assert!(err.contains(part), "{q} {e}: {err}");
    }
    assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"b.txt");
    for kept in ["d/c.txt", "ro/r.txt", "empty"] {
        assert!(root.join(kept).exists(), "{kept}");
    }
}

#[test]
fn path_untag_with_labels_deletes_only_those_links() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "other.txt", "sub/x.txt", "t/target.txt"]);
    for link in ["b.txt", "c.txt", "d.txt", "e.txt", "f.txt"] {
        std::fs::hard_link(root.join("a.txt"), root.join(link)).unwrap();
    }
    let symlink = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
    let alias = root.parent().unwrap().join("alias");
    symlink(root.clone(), alias.clone()).unwrap();
    symlink(root.join("t/target.txt"), root.join("link.txt")).unwrap();
    reindex(&store, &registry, &root);

    let labels = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|p| path_q(p))
            .collect::<Vec<_>>()
            .join(" ")
    };
    for (q, paths, fs_ops) in [
        ("filename:a.txt", vec![root.join("other.txt")], 0),
        ("filename:a.txt", vec![root.join("b.txt")], 1),
        (
            "filename:a.txt",
            vec![root.join("c.txt"), root.join("d.txt")],
            2,
        ),
        ("filename:a.txt", vec![root.join("sub/../e.txt")], 1),
        ("filename:a.txt", vec![alias.join("f.txt")], 1),
        ("filename:link.txt", vec![root.join("link.txt")], 1),
    ] {
        let mut warnings = Vec::new();
        let resp = edit(
            &store,
            &registry,
            EditOp::Untag {
                search_query: q,
                tag_query: &labels(&paths),
                tag_condition: None,
            },
            WriteOptions::default(),
            &mut warnings,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{paths:?}");
        assert_eq!(resp.fs_ops, fs_ops, "{paths:?}");
        for p in &paths {
            assert_eq!(p.symlink_metadata().is_err(), fs_ops > 0, "{p:?}");
        }
    }
    assert!(root.join("a.txt").exists() && root.join("t/target.txt").exists());
    assert_eq!(find(&store, &registry, "filename:a.txt").len(), 1);
    assert!(find(&store, &registry, "filename:b.txt | itemfile:*").is_empty());
}

#[test]
fn editing_an_indexing_directory_leaves_its_parent_unindexed() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let base = root.parent().unwrap().to_path_buf();
    let (sibling, other) = (base.join("sibling"), base.join("other"));
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(sibling.join("s.txt"), "s").unwrap();
    std::fs::create_dir(&other).unwrap();
    reindex(&store, &registry, &other);
    let id_of = |p: &Path| ids(find(&store, &registry, &path_q(p)));
    let (dir_id, file_id) = (id_of(&root), id_of(&root.join("a.txt")));
    assert_eq!((dir_id.len(), file_id.len()), (1, 1));

    let tag = |q: &str, e: &str| {
        run(&store, &registry, q, e, QueryType::Tag).unwrap();
        assert!(find(&store, &registry, "filename:s.txt").is_empty(), "{e}");
    };
    tag("filename:a.txt", "project:A");
    tag(&path_q(&root), "mtime:2020-01-01");
    assert_eq!(
        std::fs::metadata(&root).unwrap().mtime(),
        expected_epoch("2020-01-01T00:00:00")
    );
    assert_eq!(id_of(&root), dir_id);

    let to = other.join("moved");
    tag(&path_q(&root), &path_q(&to));
    assert!(to.join("a.txt").exists() && !root.exists());
    assert_eq!(id_of(&to.join("a.txt")), file_id);
    assert_eq!(ids(find(&store, &registry, "project:A")), file_id);
    assert!(id_of(&root).is_empty());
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

fn overwriting() -> WriteOptions {
    WriteOptions::noconfirm().on_conflict(ConflictPolicy::Overwrite)
}

/// Rewrites the recorded device part as if the drive had been remounted.

#[test]
fn a_move_keeps_the_items_after_the_device_number_changed() {
    let files = [
        "a.txt",
        "b.txt",
        "c.txt",
        "h.txt",
        "d/e/f.txt",
        "d/s.txt",
        "x/l/i.txt",
    ];
    let (store, registry, _d, root) = setup(&files);
    let p = |name: &str| root.join(name);
    if !btime_supported(&p("a.txt")) {
        return;
    }
    std::fs::hard_link(p("h.txt"), p("h2.txt")).unwrap();
    std::fs::hard_link(p("x/l/i.txt"), p("i2.txt")).unwrap();
    reindex(&store, &registry, &root);
    let tag = |q: &str, e: &str| {
        let options = overwriting().on_hardlink(HardlinkPolicy::All);
        run_tag(&store, &registry, q, e, options).unwrap()
    };
    let id = |name: &str| one(&store, &registry, &path_q(&p(name))).id;
    for name in files {
        tag(&path_q(&p(name)), "memo:kept");
    }
    let overwritten = id("c.txt");

    let [dir, new_dir, linked_dir, new_linked_dir] =
        ["d", "g", "x/l", "x/k"].map(|name| path_q(&p(name)));
    for (query, edit, moved) in [
        ("filename:a.txt", "stem:a2", vec![("a.txt", "a2.txt")]),
        ("filename:b.txt", "stem:c", vec![("b.txt", "c.txt")]),
        (
            "filename:h.txt",
            "extension:md",
            vec![("h.txt", "h.md"), ("h2.txt", "h2.md")],
        ),
        (
            dir.as_str(),
            new_dir.as_str(),
            vec![("d/e/f.txt", "g/e/f.txt"), ("d/s.txt", "g/s.txt")],
        ),
        (
            linked_dir.as_str(),
            new_linked_dir.as_str(),
            vec![("x/l/i.txt", "x/k/i.txt")],
        ),
    ] {
        change_recorded_device(&store);
        let before: Vec<ItemId> = moved.iter().map(|(f, _)| id(f)).collect();
        tag(query, edit);
        for ((from, to), before) in moved.into_iter().zip(before) {
            assert!(!p(from).exists(), "{from}");
            let item = one(&store, &registry, &path_q(&p(to)));
            assert_eq!(item.id, before, "{from} -> {to}");
            assert_eq!(values(&item, "memo"), ["kept"], "{from} -> {to}");
        }
    }
    assert_eq!(id("i2.txt"), id("x/k/i.txt"));
    let removed = one(&store, &registry, "removed_file:true");
    assert_eq!(removed.id, overwritten);
}

#[test]
fn nothing_changes_when_the_index_would_leave_the_target_out() {
    let (store, registry, _d, root) = setup(&[
        "a.txt",
        "b.txt",
        "d/t.log",
        "e/u.log",
        "repo/x.log",
        "repo/out/o.txt",
    ]);
    let p = |name: &str| root.join(name);
    std::fs::create_dir(p("repo/.git")).unwrap();
    std::fs::write(p("repo/.gitignore"), "*.log\nout/\nhidden/").unwrap();
    let tag =
        |q: &str, e: &str| run_tag(&store, &registry, q, e, overwriting());
    tag("filename:a.txt", "memo:a").unwrap();
    tag("filename:t.log", "memo:t").unwrap();
    create_note(&store, &registry, "body").unwrap();
    let kept = || {
        ["memo:a", "memo:t"].map(|q| {
            let item = one(&store, &registry, q);
            (item.id, values(&item, "path"))
        })
    };
    let before = kept();

    let new_file = format!("new::{}", p("repo/x.log").display());
    let dir = path_q(&p("d"));
    for (query, edit, left_out) in [
        ("filename:a.txt", path_q(&p("repo/x.log")), "x.log"),
        ("filename:a.txt", path_q(&p("repo/y.log")), "y.log"),
        ("filename:a.txt", path_q(&p("repo/n/m/y.log")), "y.log"),
        ("filename:a.txt", path_q(&p("repo/n/hidden/y.txt")), "y.txt"),
        ("filename:a.txt", path_q(&p("repo/out/a.txt")), "a.txt"),
        ("itemfile:*", path_q(&p("repo/y.log")), "y.log"),
        (new_file.as_str(), "memo:n".into(), "x.log"),
        (dir.as_str(), path_q(&p("repo/d")), "t.log"),
    ] {
        let err = tag(query, &edit).unwrap_err().to_string();
        assert!(
            err.contains(left_out) && err.contains(".gitignore"),
            "{query} {edit}: {err}"
        );
        assert_eq!(kept(), before, "{query} {edit}");
        assert_eq!(std::fs::read(p("repo/x.log")).unwrap(), b"repo/x.log");
        assert!(!p("repo/y.log").exists() && !p("repo/n").exists());
        assert!(p("d/t.log").exists() && !p("repo/d").exists());
    }
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);

    tag(&path_q(&p("e")), &path_q(&p("repo/e"))).unwrap();
    assert!(p("repo/e/u.log").exists());
    reindex(&store, &registry, &p("repo/out"));
    let listed = one(&store, &registry, "filename:o.txt").id;
    tag("filename:o.txt", "stem:o2").unwrap();
    assert_eq!(one(&store, &registry, "filename:o2.txt").id, listed);
}

#[test]
fn removed_files_keep_the_state_at_the_time_of_removal() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "c.txt", "y/d.txt", "y/e.txt"]);
    let p = |name: &str| root.join(name);
    let tag = |q: &str, e: &str| {
        run_tag(&store, &registry, q, e, overwriting()).unwrap()
    };
    let untag = |q: &str, e: &str| {
        run(&store, &registry, q, e, QueryType::Untag).unwrap()
    };
    for name in ["b", "c", "d"] {
        tag(&format!("filename:{name}.txt"), &format!("memo:{name}"));
    }
    untag("memo:c", "path:");
    let slot = one(&store, &registry, "memo:c").get_tag_value("itemfile");
    let slot = PathBuf::from(slot.unwrap());

    for (file, text) in [(p("b.txt"), "a longer text"), (slot, "the longest")] {
        std::fs::write(&file, text).unwrap();
        let time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        filetime::set_file_mtime(&file, time).unwrap();
    }
    let elsewhere = root.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::hard_link(p("b.txt"), elsewhere.join("link.txt")).unwrap();
    std::fs::rename(p("y/d.txt"), elsewhere.join("d2.txt")).unwrap();
    std::fs::write(p("y/d.txt"), "another file").unwrap();
    let ids = ["memo:b", "memo:d"].map(|q| one(&store, &registry, q).id);

    tag("filename:e.txt", "stem:d");
    tag("filename:a.txt", "stem:b");
    untag("memo:c", "itemfile:");
    for (query, size) in [("memo:b", 13), ("memo:c", 11), ("memo:d", 12)] {
        let item = one(&store, &registry, query);
        assert_eq!(values(&item, "removed_file_size"), [size.to_string()]);
        if query != "memo:d" {
            assert_eq!(values(&item, "removed_file_mtime"), ["1600000000"]);
        }
    }

    reindex(&store, &registry, &elsewhere);
    for ((query, name, size), id) in
        [("memo:b", "link.txt", "13"), ("memo:d", "d2.txt", "7")]
            .into_iter()
            .zip(ids)
    {
        let item = one(&store, &registry, query);
        assert_eq!((item.id, item.raw_repr()), (id, name.to_string()));
        assert_eq!(values(&item, "size"), [size]);
        assert!(values(&item, "removed_file_size").is_empty());
    }
}

#[test]
fn a_file_made_at_a_vacated_path_leaves_the_old_item_to_its_own_file() {
    let (store, registry, _d, root) =
        setup(&["x/a.txt", "y/b.txt", "z/c.txt", "s.txt"]);
    let p = |name: &str| root.join(name);
    let elsewhere = root.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let tag =
        |q: &str, e: &str| run_tag(&store, &registry, q, e, overwriting());
    let ids = ["a", "b", "c"].map(|name| {
        let query = format!("filename:{name}.txt");
        tag(&query, &format!("memo:{name}")).unwrap();
        one(&store, &registry, &query).id
    });
    std::fs::rename(p("x/a.txt"), p("x/a2.txt")).unwrap();
    std::fs::rename(p("y/b.txt"), elsewhere.join("b2.txt")).unwrap();
    std::fs::remove_file(p("z/c.txt")).unwrap();

    for name in ["x/a.txt", "y/b.txt"] {
        let target = format!("new::{}", p(name).display());
        assert_eq!(tag(&target, "memo:new").unwrap().new_items, 1, "{name}");
    }
    let to = format!("new:::{}", p("z/c.txt").display());
    let copy = EditOp::Decal {
        from: "filename:s.txt",
        type_query: "path:",
        to: &to,
    };
    let resp =
        edit(&store, &registry, copy, overwriting(), &mut Vec::new()).unwrap();
    assert_eq!(resp.new_items, 1);

    reindex(&store, &registry, &elsewhere);
    let removed = one(&store, &registry, "removed_file:true");
    assert_eq!(
        (removed.id, values(&removed, "memo")),
        (ids[2], vec!["c".into()])
    );
    for (path, id, memo) in [
        (p("x/a2.txt"), ids[0], "a"),
        (elsewhere.join("b2.txt"), ids[1], "b"),
    ] {
        let item = one(&store, &registry, &path_q(&path));
        assert_eq!((item.id, values(&item, "memo")), (id, vec![memo.into()]));
    }
    for (name, memo) in [
        ("x/a.txt", vec!["new"]),
        ("y/b.txt", vec!["new"]),
        ("z/c.txt", vec![]),
    ] {
        let item = one(&store, &registry, &path_q(&p(name)));
        assert!(!ids.contains(&item.id), "{name}");
        assert_eq!(values(&item, "memo"), memo, "{name}");
    }
}
