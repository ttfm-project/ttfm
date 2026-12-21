use crate::cases::{apply_tags_batch, find, path_q, setup};
use ttfm::{
    config::{ConflictPolicy, SkipScope},
    db::Store,
    edit::{edit, EditOp, EditResponse, WriteOptions},
    tag::TagRegistry,
};

fn tag(store: &Store, registry: &TagRegistry, q: &str, e: &str) {
    edit(
        store,
        registry,
        EditOp::Tag {
            search_query: q,
            edit_query: Some(e),
        },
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
    edit(
        store,
        registry,
        EditOp::Replace { old, new },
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
fn replace_rewrites_the_target_tag_of_the_matched_items() {
    let files = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"]
        .map(|n| format!("{n}.txt"));
    let (store, registry, _d, root) =
        setup(&files.each_ref().map(String::as_str));
    let tags = [
        "project:Both",
        "project:Both",
        "project:K1 project:K2",
        "area:A area:B",
        "rank:5 name:foo",
        "project:Named",
        "project:Same",
        "project:Bare",
        "memo:x1",
        "project:Out status:wip",
        "project:In status:wip project:Both",
        "project:Vol",
    ];
    let specs: Vec<_> = files.iter().map(|f| root.join(f)).zip(tags).collect();
    apply_tags_batch(&store, &registry, &specs).unwrap();

    for (old, new, (updated, deleted), [found, gone], expected) in [
        (
            "filename:a.txt & project:Both",
            "project:One",
            (1, 1),
            ["project:One", "project:One & project:Both"],
            vec!["a.txt"],
        ),
        (
            "project:Both",
            "status:Both",
            (2, 2),
            ["status:Both", "project:Both"],
            vec!["b.txt", "k.txt"],
        ),
        (
            "project:K*",
            "project:K2",
            (0, 1),
            ["project:K2", "project:K1"],
            vec!["c.txt"],
        ),
        (
            "area:*",
            "zone:{1}",
            (2, 2),
            ["zone:A & zone:B", "area:*"],
            vec!["d.txt"],
        ),
        (
            "rank:5",
            "rank:10",
            (1, 0),
            ["rank:10", "rank:5"],
            vec!["foo"],
        ),
        (
            "name:foo",
            "name:bar",
            (1, 0),
            ["name:bar", "name:foo"],
            vec!["bar"],
        ),
        (
            "project:Named",
            "name:named",
            (1, 1),
            ["name:named", "project:Named"],
            vec!["named"],
        ),
        (
            "project:Same",
            "project:Same",
            (0, 0),
            ["project:Same", "project:none"],
            vec!["g.txt"],
        ),
        (
            "*:Bare",
            "status:Bare",
            (1, 1),
            ["status:Bare", "project:Bare"],
            vec!["h.txt"],
        ),
        (
            "*:x*",
            "status:x",
            (1, 1),
            ["status:x", "memo:x1"],
            vec!["i.txt"],
        ),
        (
            "project:Out & (status:wip | status:todo)",
            "project:Out2",
            (1, 1),
            ["project:Out2 & status:wip", "project:Out"],
            vec!["j.txt"],
        ),
        (
            "(project:Out2 & status:wip) - archived:yes",
            "archived:no",
            (1, 0),
            ["project:Out2 & status:wip & archived:no", "archived:yes"],
            vec!["j.txt"],
        ),
        (
            "(project:In & status:wip)",
            "status:done",
            (1, 1),
            ["project:In & status:done", "project:In & status:wip"],
            vec!["k.txt"],
        ),
        (
            "project:Vol - (type:*)",
            "project:Vol2",
            (1, 1),
            ["project:Vol2", "project:Vol"],
            vec!["l.txt"],
        ),
    ] {
        let resp = run(&store, &registry, old, new)
            .unwrap_or_else(|e| panic!("{old} -> {new}: {e:#}"));
        assert_eq!(
            (resp.updated, resp.deleted, resp.fs_ops),
            (updated, deleted, 0),
            "{old} -> {new}"
        );
        assert_eq!(names(&store, &registry, found), expected, "{old} -> {new}");
        assert!(names(&store, &registry, gone).is_empty(), "{old} -> {new}");
    }
}

#[test]
fn replace_errors_explain_the_cause_and_change_nothing() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "n.txt", "Alpha1.txt", "Alpha2.txt"]);
    let specs = [
        ("a.txt", "project:A status:wip"),
        ("n.txt", "name:nice rank:5"),
        ("Alpha1.txt", "kind:project project:Alpha"),
        ("Alpha2.txt", "kind:item_kind"),
    ]
    .map(|(f, tags)| (root.join(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let error = |old: &str, new: &str| match run(&store, &registry, old, new) {
        Ok(_) => panic!("{old} -> {new} must be rejected"),
        Err(e) => e.to_string(),
    };

    let (a, b) = (path_q(&root.join("a.txt")), path_q(&root.join("b.txt")));
    let grouping = "'(project:A | project:B) & status:wip'";
    for (old, new, part) in [
        ("extension:txt", "project:A", ""),
        ("mtime:2020", "project:A", ""),
        ("filename:a.txt", b.as_str(), ""),
        (a.as_str(), "filename:b.txt", ""),
        (a.as_str(), "extension:md", ""),
        (a.as_str(), "mtime:2020", ""),
        (a.as_str(), "rank:10", ""),
        ("name:nice", "project:x", ""),
        ("name:nice", "rank:10", ""),
        ("rank:5", "project:x", ""),
        ("rank:5", "name:other", ""),
        ("item_kind:file", "project:A", ""),
        ("project:A", "definition:x", ""),
        ("project:A", "itemdata:x", ""),
        ("project:A", "item_id:1", ""),
        ("kind:*", "{1}:x", ""),
        ("kind:* - memo:x*", "{1}:x", ""),
        ("(project:A | project:B)", "project:B", ""),
        ("project:", "project:B", ""),
        ("project:A | project:B", "project:B", grouping),
        (
            "(project:A & status:wip) - size:>1GB",
            "project:B",
            grouping,
        ),
        ("count()", "project:B", grouping),
    ] {
        let err = error(old, new);
        assert!(err.contains(part), "{old} -> {new}: {err}");
    }
    for (old, new, side) in [
        ("project:A", "size:5", "NEW"),
        ("project:A", "status:a*", "NEW"),
        ("project:A", "status:A status:B", "NEW"),
        ("size:2", "project:C", "OLD"),
        ("project:A & (size:)", "project:B", "OLD"),
    ] {
        let err = error(old, new);
        assert!(err.starts_with(side), "{old} -> {new}: {err}");
    }

    let err = error("*:Alpha*", "project:B");
    let lines: Vec<&str> = err.lines().skip(1).collect();
    assert!(lines.is_sorted(), "{err}");
    for ty in ["filename", "stem"] {
        let hits: Vec<_> = lines
            .iter()
            .filter(|l| l.contains(&format!("{ty}:Alpha")))
            .collect();
        assert_eq!(hits.len(), 1, "{err}");
        for n in [1, 2] {
            assert!(hits[0].contains(&format!("{ty}:Alpha{n}")), "{err}");
        }
    }

    assert!(root.join("a.txt").exists() && !root.join("b.txt").exists());
    for (q, expected) in [
        ("project:A & status:wip", vec!["a.txt"]),
        ("name:nice & rank:5", vec!["nice"]),
        ("kind:project & project:Alpha", vec!["Alpha1.txt"]),
        ("kind:item_kind", vec!["Alpha2.txt"]),
        ("project:x | project:B | project:C", vec![]),
    ] {
        assert_eq!(names(&store, &registry, q), expected, "{q}");
    }
}

#[test]
fn replace_of_a_file_attribute_changes_the_file() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let (md, moved) = (root.join("a.md"), root.join("b.md"));
    let md_q = path_q(&md);
    tag(&store, &registry, "filename:a.txt", "mtime:2020-01-01");
    for (old, new, found) in [
        ("mtime:2020", "mtime:2021-06-01", "mtime:2021-06-01"),
        ("extension:txt", "extension:md", md_q.as_str()),
        (md_q.as_str(), path_q(&moved).as_str(), &path_q(&moved)),
    ] {
        let resp = run(&store, &registry, old, new)
            .unwrap_or_else(|e| panic!("{old} -> {new}: {e:#}"));
        assert_eq!((resp.fs_ops, resp.deleted), (1, 0), "{old}");
        assert_eq!(find(&store, &registry, found).len(), 1, "{old}");
        assert!(names(&store, &registry, old).is_empty(), "{old}");
    }
    assert!(moved.exists() && !md.exists() && !root.join("a.txt").exists());

    let resp = run(&store, &registry, &path_q(&moved), "project:A").unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!moved.exists());
    let housed = "itemfile:* & project:A";
    assert_eq!(names(&store, &registry, housed), ["b.md"]);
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
fn replace_skipped_item_keeps_its_files_in_either_skip_scope() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    crate::cases::reindex(&store, &registry, &root);
    for scope in [SkipScope::Item, SkipScope::FsOnly] {
        let resp = edit(
            &store,
            &registry,
            EditOp::Replace {
                old: "filename:a.txt & path:*",
                new: "name:{1}",
            },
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
    let resp = edit(
        &store,
        &registry,
        EditOp::Replace {
            old: "project:A",
            new: "filename:same.txt",
        },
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

#[test]
fn replace_first_deletes_only_the_old_label_behind_the_adopted_new() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let specs = [
        (root.join("a.txt"), "project:A project:B"),
        (root.join("b.txt"), "status:x status:y area:A"),
    ];
    apply_tags_batch(&store, &registry, &specs).unwrap();
    for (old, found, gone, name) in [
        ("project:*", "name:A & project:B", "project:A", "A"),
        (
            "status:* & area:A",
            "name:x & status:x & status:y",
            "area:A",
            "x",
        ),
    ] {
        let first =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::First);
        let resp = edit(
            &store,
            &registry,
            EditOp::Replace {
                old,
                new: "name:{1}",
            },
            first,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!((resp.updated, resp.deleted), (1, 1), "{old}");
        assert_eq!(names(&store, &registry, found), [name]);
        assert!(names(&store, &registry, gone).is_empty());
    }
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
