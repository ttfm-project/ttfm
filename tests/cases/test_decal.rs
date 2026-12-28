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

use crate::cases::{
    apply_tags_batch, find, one, path_q, reindex, setup, tag, values,
};
use std::path::PathBuf;
use ttfm::edit::create_note;
use ttfm::edit::{
    edit, edit_with_io, ConflictPolicy, EditOp, EditResponse, IncludeDirPolicy,
    WriteOptions,
};
use ttfm::tag::TagRegistry;
use ttfm::Store;

fn run(
    store: &Store,
    registry: &TagRegistry,
    from: &str,
    types: &str,
    to: &str,
    options: WriteOptions,
) -> anyhow::Result<EditResponse> {
    edit(
        store,
        registry,
        EditOp::Decal {
            from,
            type_query: types,
            to,
        },
        options,
        &mut Vec::new(),
    )
}

fn copy(
    store: &Store,
    registry: &TagRegistry,
    from: &str,
    types: &str,
    to: &str,
) -> anyhow::Result<EditResponse> {
    run(store, registry, from, types, to, WriteOptions::noconfirm())
}

#[test]
fn user_tags_are_copied_to_the_items_of_to() {
    let (store, registry, _d, root) = setup(&[
        "a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "p1.src", "p2.src",
        "p1.md", "p2.md",
    ]);
    let specs = [
        ("a.txt", "project:A project:B name:alias rank:5"),
        ("d.txt", "project:A project:B status:x memo:y"),
        ("p1.src", "area:1"),
        ("p2.src", "area:2"),
    ]
    .map(|(f, tags)| (root.join(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let copied = |from: &str, types: &str, to: &str| {
        copy(&store, &registry, from, types, to).unwrap();
        find(&store, &registry, to).remove(0)
    };

    let b = copied("filename:a.txt", "*:", "filename:b.txt");
    assert_eq!(values(&b, "project"), ["A", "B"]);
    assert_eq!((values(&b, "name"), b.rank), (vec!["b.txt".into()], 5));
    let a = one(&store, &registry, "filename:a.txt").id;
    assert_eq!(values(&b, "filelink"), [a.to_string()]);

    let c = copied("filename:d.txt", "*: - path:", "filename:c.txt");
    assert_eq!(
        (c.raw_repr(), values(&c, "memo").len()),
        ("c.txt".into(), 1)
    );

    let types = "(project: | status:) - project:A";
    let e = copied("filename:d.txt", types, "filename:e.txt");
    assert_eq!(values(&e, "project"), ["B"]);
    assert_eq!(values(&e, "status"), ["x"]);
    assert!(values(&e, "memo").is_empty() && values(&e, "filelink").is_empty());

    let to = format!("path:{}/{{1}}.md", root.display());
    copy(&store, &registry, "filename:*.src", "area:", &to).unwrap();
    for n in ["1", "2"] {
        let md = one(&store, &registry, &format!("filename:p{n}.md"));
        assert_eq!(values(&md, "area"), [n]);
    }

    tag(&store, &registry, "tag:\"area:1\"", "memo:m rank:9").unwrap();
    tag(&store, &registry, "filename:p1.md", "zone:1").unwrap();
    copy(
        &store,
        &registry,
        "tag:\"area:*\"",
        "*:",
        "tag:\"zone:{1}\"",
    )
    .unwrap();
    let zone = one(&store, &registry, "tag:\"zone:1\"");
    assert_eq!(
        (zone.raw_repr(), values(&zone, "memo"), zone.rank),
        ("zone:1".into(), vec!["m".into()], 9)
    );

    for (from, types, to) in [
        ("project:", "*:", "filename:a.txt"),
        ("filename:a.txt", "*:", "project:"),
        ("filename:a.txt", "*: & path:", "filename:a.txt"),
    ] {
        assert!(
            copy(&store, &registry, from, types, to).is_err(),
            "{from} {types} {to}"
        );
    }
}

#[test]
fn links_never_point_to_the_item_that_holds_them() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "p/b.txt", "p/c.txt", "p/main.md"]);
    let id = |q: &str| one(&store, &registry, q).id.to_string();
    let (b, c) = (id("filename:b.txt"), id("filename:c.txt"));
    let edit = format!("filelink:{b} filelink:{c}");
    tag(&store, &registry, "filename:a.txt", &edit).unwrap();
    let files = format!("path:{}/*", root.join("p").display());
    let mut both = vec![b, c.clone()];
    both.sort();
    for (from, types, to, expected) in [
        ("filename:a.txt", "filelink:", "filename:b.txt", vec![c]),
        (files.as_str(), "path:", "filename:main.md", both),
    ] {
        copy(&store, &registry, from, types, to).unwrap();
        let item = one(&store, &registry, to);
        assert_eq!(values(&item, "filelink"), expected, "{to}");
    }
}

#[test]
fn new_gathers_tags_and_links_into_new_items() {
    let (store, registry, _d, root) =
        setup(&["x/a.txt", "x/b.txt", "y/c.txt", "d.md"]);
    let specs = [
        ("x/a.txt", "project:A name:one"),
        ("x/b.txt", "project:B name:two"),
    ]
    .map(|(f, tags)| (root.join(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let links = |q: &str| {
        let items = find(&store, &registry, q);
        let mut n: Vec<usize> =
            items.iter().map(|i| values(i, "filelink").len()).collect();
        n.sort();
        n
    };

    let groups = "path:*/files/*/*.txt";
    copy(&store, &registry, groups, "path:", "new{2}::").unwrap();
    assert_eq!(links("item_kind:item"), [1, 2]);

    let index = root.join("index.md");
    let to = format!("new::{}", index.display());
    copy(&store, &registry, "extension:txt", "path:", &to).unwrap();
    assert_eq!(links(&path_q(&index)), [3]);

    copy(&store, &registry, "extension:txt", "*:", "new::").unwrap();
    let note = one(&store, &registry, "item_kind:item & project:A");
    assert_eq!(note.raw_repr(), "_new_ttfm_item");
    assert_eq!(values(&note, "project"), ["A", "B"]);
    assert_eq!(values(&note, "filelink").len(), 3);

    for to in ["filename:d.md", "new::"] {
        let from = "extension:txt";
        assert!(copy(&store, &registry, from, "name:", to).is_err(), "{to}");
        let first =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::First);
        run(&store, &registry, from, "name:", to, first).unwrap();
    }
    assert_eq!(find(&store, &registry, "name:c.txt").len(), 3);
}

#[test]
fn new_itemfile_copies_files_with_their_tags() {
    let (store, registry, _d, root) =
        setup(&["from/a.txt", "from/b.txt", "log/a.txt", "log/b.log"]);
    let specs = [
        ("from/a.txt", "project:A"),
        ("from/b.txt", "project:B"),
        ("log/a.txt", "project:X"),
        ("log/b.log", "project:X"),
    ]
    .map(|(f, tags)| (root.join(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let a = path_q(&root.join("from/a.txt"));
    let from = format!("path:{}/*.txt", root.join("from").display());
    let copy = |from: &str, types: &str, to: &str| {
        copy(&store, &registry, from, types, to)
    };

    copy(&a, "*:", "new:::").unwrap();
    let copied = one(&store, &registry, "itemfile:*");
    let path = PathBuf::from(copied.get_tag_value("itemfile").unwrap());
    assert_eq!(path.file_name().unwrap(), "a.txt");
    assert_eq!(std::fs::read(&path).unwrap(), b"from/a.txt");
    assert_eq!(values(&copied, "project"), ["A"]);
    assert!(values(&copied, "filelink").is_empty());
    assert!(
        path.starts_with(store.itemfile_dir())
            && root.join("from/a.txt").exists()
    );
    assert!(copy(&a, "project:", "new:::").is_err());
    assert!(copy(&from, "path:", "new:::").is_err());
    copy(&from, "path:", "new{1}:::").unwrap();
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 3);

    let to = format!("new:::{}/{{1}}.txt", root.join("to").display());
    let resp = copy(&from, "*:", &to).unwrap();
    assert_eq!((resp.fs_ops, resp.new_items), (2, 2));
    for (name, project) in [("a.txt", "A"), ("b.txt", "B")] {
        let to = root.join("to").join(name);
        let item = one(&store, &registry, &path_q(&to));
        assert_eq!(values(&item, "project"), [project]);
        assert!(values(&item, "filelink").is_empty());
        let original = std::fs::read(root.join("from").join(name)).unwrap();
        assert_eq!(std::fs::read(to).unwrap(), original);
    }
    let one_file = root.join("one.txt");
    for new in ["new", "new{1}"] {
        let to = format!("{new}:::{}", one_file.display());
        assert!(copy(&from, "path:", &to).is_err(), "{new}");
        assert!(!one_file.exists());
    }

    std::fs::create_dir_all(root.join("ig/.git")).unwrap();
    std::fs::write(root.join("ig/.gitignore"), "*.log").unwrap();
    let from = format!("path:{}/*", root.join("log").display());
    let to = format!("new:::{}/{{1}}", root.join("ig").display());
    let err = copy(&from, "*:", &to).unwrap_err().to_string();
    assert!(err.contains("b.log") && !err.contains("a.txt"), "{err}");
    assert!(!root.join("ig/a.txt").exists());
}

#[test]
fn tags_of_a_saved_result_are_copied_except_its_automatic_name() {
    let (store, registry, _d, _root) = setup(&["a.txt", "bb.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A").unwrap();
    tag(&store, &registry, "count(project:)", "memo:count").unwrap();
    tag(&store, &registry, "avg(filename:*.txt & size:)", "memo:avg").unwrap();
    tag(&store, &registry, "project: &: size:", "memo:nest").unwrap();
    tag(&store, &registry, "new::", "memo:new").unwrap();
    create_note(&store, &registry, "body").unwrap();
    let saved_queries: Vec<String> = find(&store, &registry, "query:*")
        .iter()
        .flat_map(|i| values(i, "query"))
        .collect();
    assert!(saved_queries.contains(&"count(project:)".to_string()));
    copy(
        &store,
        &registry,
        "query:* | (item_kind:item & memo:new)",
        "*:",
        "filename:bb.txt",
    )
    .unwrap();
    let b = one(&store, &registry, "filename:bb.txt");
    assert_eq!(
        (b.raw_repr(), values(&b, "memo")),
        (
            "bb.txt".into(),
            vec!["avg".into(), "count".into(), "nest".into(), "new".into()]
        )
    );
    // query: uses ModifyInjection, so decal *: does not transfer it.
    assert!(values(&b, "query").is_empty());
    assert_eq!(values(&b, "name"), ["bb.txt"]);
}

#[cfg(unix)]
#[test]
fn directories_are_copied_only_as_declared() {
    let (store, registry, dir, root) = setup(&[
        "from/a.txt",
        "from/sub/b.txt",
        "linked/a.txt",
        "p/data/foo/x.txt",
        "q/data/foo/bar.txt",
    ]);
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("o.txt"), "o").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("linked/link")).unwrap();
    reindex(&store, &registry, &root);
    let specs = [
        ("from/sub", "memo:dir"),
        ("from/sub/b.txt", "memo:file"),
        ("p/data/foo", "project:X"),
        ("q/data/foo/bar.txt", "project:X"),
    ]
    .map(|(f, tags)| (root.join(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    std::fs::create_dir(root.join("from/sub/empty")).unwrap();
    std::fs::write(root.join("from/sub/late.txt"), "late").unwrap();

    use IncludeDirPolicy::{Files, Recursive};
    let with = |policy, from: &str, types: &str, to: &str| {
        let opts = WriteOptions::noconfirm().on_include_dir(policy);
        run(&store, &registry, from, types, to, opts)
    };
    let copy = |from: &str, types: &str, to: &str| {
        copy(&store, &registry, from, types, to)
    };
    let all = |d: &str| format!("path:{}/*", root.join(d).display());
    let each = |d: &str| format!("new:::{}/{{1}}", root.join(d).display());
    let has = |p: &str| root.join(p).exists();
    let memo = |p: &str| {
        values(&one(&store, &registry, &path_q(&root.join(p))), "memo")
    };

    let from = all("from");
    let err = copy(&from, "*:", &each("to")).unwrap_err().to_string();
    assert!(err.contains("is_dir:false") && !has("to"), "{err}");
    let files = format!("{from} & is_dir:false");
    copy(&files, "*:", &each("to")).unwrap();
    assert!(has("to/sub/b.txt") && !has("to/sub/empty"));

    with(Recursive, &from, "*:", &each("rec")).unwrap();
    for p in ["a.txt", "sub/b.txt", "sub/empty", "sub/late.txt"] {
        assert!(has(&format!("rec/{p}")), "{p}");
    }
    assert!(has("from/sub/b.txt"));
    assert_eq!(memo("rec/sub"), ["dir"]);
    assert_eq!(memo("rec/sub/b.txt"), ["file"]);

    with(Files, &from, "*:", &each("files")).unwrap();
    assert!(has("files/a.txt") && !has("files/sub"));
    let single = format!("new:::{}", root.join("only.txt").display());
    for (policy, copied) in [(Recursive, false), (Files, true)] {
        let resp = with(policy, &from, "path:", &single);
        assert_eq!((resp.is_ok(), has("only.txt")), (copied, copied));
    }

    assert!(copy(&all("linked"), "path:", &each("links")).is_err());
    assert!(!has("links"));
    let link = path_q(&root.join("linked/link"));
    assert!(copy(&link, "path:", "new:::").unwrap().has_skipped);
    assert!(find(&store, &registry, "itemfile:*").is_empty());

    let from = format!("path:{}/*/data/* & project:X", root.display());
    let to = format!("new:::{}/out/{{2}}", root.display());
    assert!(with(Recursive, &from, "path:", &to).is_err() && !has("out"));
    with(Files, &from, "path:", &to).unwrap();
    assert!(has("out/foo/bar.txt") && !has("out/foo/x.txt"));
}

#[test]
fn decal_replace_conflict_skip_sets_has_skipped() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt", "c.txt"]);
    let specs = [("a.txt", "name:one"), ("b.txt", "name:two")]
        .map(|(f, tags)| (root.join(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let opts = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Skip);
    let resp = run(
        &store,
        &registry,
        "filename:a.txt | filename:b.txt",
        "name:",
        "filename:c.txt",
        opts,
    )
    .unwrap();
    assert!(resp.has_skipped);
    let c = one(&store, &registry, "filename:c.txt");
    assert_eq!(c.raw_repr(), "c.txt");
}

#[test]
fn name_is_transferred_only_when_explicitly_named() {
    let (store, registry, _d, root) = setup(&[
        "src.txt",
        "plain.txt",
        "t1.txt",
        "t2.txt",
        "t3.txt",
        "t4.txt",
        "t5.txt",
        "t6.txt",
        "t7.txt",
    ]);
    tag(
        &store,
        &registry,
        "filename:src.txt",
        "project:A name:alias",
    )
    .unwrap();
    tag(&store, &registry, "new::", "project:prov").unwrap();

    // `*: | name:` transfers both regular tags and user-defined name.
    copy(
        &store,
        &registry,
        "filename:src.txt",
        "*: | name:",
        "filename:t1.txt",
    )
    .unwrap();
    let t1 = one(&store, &registry, "filename:t1.txt");
    assert_eq!(values(&t1, "project"), ["A"]);
    assert_eq!(values(&t1, "name"), ["alias"]);

    // Explicit `name:` and `*: | name:` transfer origin:file name too.
    copy(
        &store,
        &registry,
        "filename:plain.txt",
        "name:",
        "filename:t2.txt",
    )
    .unwrap();
    assert_eq!(
        values(&one(&store, &registry, "filename:t2.txt"), "name"),
        ["plain.txt"]
    );
    copy(
        &store,
        &registry,
        "filename:plain.txt",
        "*: | name:",
        "new::",
    )
    .unwrap();
    assert_eq!(
        find(&store, &registry, "item_kind:item & name:plain.txt").len(),
        1
    );

    // Wildcard type `na*:` does not transfer `name`.
    copy(
        &store,
        &registry,
        "filename:src.txt",
        "na*:",
        "filename:t3.txt",
    )
    .unwrap();
    assert_eq!(
        values(&one(&store, &registry, "filename:t3.txt"), "name"),
        ["t3.txt"]
    );

    // Label filter on explicit `name:` transfers only matching labels.
    copy(
        &store,
        &registry,
        "filename:src.txt",
        "*: | name:al*",
        "filename:t4.txt",
    )
    .unwrap();
    assert_eq!(
        values(&one(&store, &registry, "filename:t4.txt"), "name"),
        ["alias"]
    );
    copy(
        &store,
        &registry,
        "filename:src.txt",
        "*: | name:oth*",
        "filename:t5.txt",
    )
    .unwrap();
    let t5 = one(&store, &registry, "filename:t5.txt");
    assert_eq!(values(&t5, "project"), ["A"]);
    assert_eq!(values(&t5, "name"), ["t5.txt"]);

    // Difference excludes matching `name` while keeping other tags.
    copy(
        &store,
        &registry,
        "filename:src.txt",
        "*: | name: - name:alias",
        "filename:t6.txt",
    )
    .unwrap();
    let t6 = one(&store, &registry, "filename:t6.txt");
    assert_eq!(values(&t6, "project"), ["A"]);
    assert_eq!(values(&t6, "name"), ["t6.txt"]);

    // Provisional `_new_ttfm_item` is never transferred even on explicit `name:`.
    copy(
        &store,
        &registry,
        "project:prov",
        "name:",
        "filename:t7.txt",
    )
    .unwrap();
    assert_eq!(
        values(&one(&store, &registry, "filename:t7.txt"), "name"),
        ["t7.txt"]
    );

    // `*:` does not list `name` as skipped in the confirmation prompt.
    let mut out = Vec::new();
    let _ = root;
    edit_with_io(
        &store,
        &registry,
        EditOp::Decal {
            from: "filename:src.txt",
            type_query: "*:",
            to: "filename:t7.txt",
        },
        WriteOptions::interactive(),
        &mut Vec::new(),
        &mut b"n\n".as_slice(),
        &mut out,
    )
    .unwrap();
    let prompt = String::from_utf8(out).unwrap();
    let skipped = prompt
        .split_once("Skipped non-transferable types: ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(list, _)| list.split(", ").collect::<Vec<_>>())
        .unwrap_or_default();
    assert!(
        !skipped.contains(&"name"),
        "prompt must not list name: {prompt}"
    );
}

#[cfg(unix)]
#[test]
fn a_decal_that_overwrites_keeps_the_item_and_adds_the_chosen_tags() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "c.txt", "index.md", "hard.txt"]);
    let p = |name: &str| root.join(name);
    std::os::unix::fs::symlink(p("a.txt"), p("soft.txt")).unwrap();
    std::fs::hard_link(p("hard.txt"), p("link.txt")).unwrap();
    reindex(&store, &registry, &root);
    tag(&store, &registry, "type:status", "strategy:replace").unwrap();
    let specs = [
        ("a.txt", "project:A project:S status:old memo:kept rank:3"),
        ("b.txt", "project:B project:S status:new rank:5"),
        ("hard.txt", "memo:hard"),
    ]
    .map(|(f, tags)| (p(f), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let get = |name: &str| one(&store, &registry, &format!("filename:{name}"));
    let read = |name: &str| std::fs::read_to_string(p(name)).unwrap();
    let [a, b, c, index, hard] =
        ["a.txt", "b.txt", "c.txt", "index.md", "link.txt"].map(|n| get(n).id);
    let overwrite = |from: &str, types: &str, to: &str| {
        let options =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::Overwrite);
        run(&store, &registry, from, types, to, options).unwrap()
    };
    let copy_b = |types: &str, to: &str| {
        let to = format!("new:::{}", p(to).display());
        overwrite("filename:b.txt", types, &to)
    };

    for _ in 0..2 {
        let resp = copy_b("path: | project: | status: | rank:", "a.txt");
        assert_eq!((resp.new_items, resp.edited_items), (0, vec![a]));
        let kept = get("a.txt");
        assert_eq!((kept.id, kept.rank, read("a.txt")), (a, 5, "b.txt".into()));
        assert_eq!(values(&kept, "project"), ["A", "B", "S"]);
        assert_eq!(values(&kept, "status"), ["new"]);
        assert_eq!(values(&kept, "memo"), ["kept"]);
        assert_eq!((get("soft.txt").id, get("b.txt").id), (a, b));
    }

    copy_b("path:", "c.txt");
    let kept = get("c.txt");
    assert_eq!((kept.id, read("c.txt")), (c, "b.txt".into()));
    assert!(values(&kept, "project").is_empty());

    copy_b("path: | project:", "hard.txt");
    assert_eq!(
        (get("link.txt").id, read("link.txt")),
        (hard, "hard.txt".into())
    );
    let replaced = get("hard.txt");
    assert_ne!(replaced.id, hard);
    assert!(values(&replaced, "memo").is_empty());
    assert_eq!(values(&replaced, "project"), ["B", "S"]);

    let every = format!("path:{}/*", root.display());
    let to = format!("new::{}", p("index.md").display());
    overwrite(&every, "path:", &to);
    let page = get("index.md");
    assert_eq!((page.id, read("index.md")), (index, String::new()));
    let links = values(&page, "filelink");
    assert!(links.contains(&a.to_string()), "{links:?}");
    assert!(!links.contains(&index.to_string()), "{links:?}");

    assert!(find(&store, &registry, "removed_file:true").is_empty());
}
