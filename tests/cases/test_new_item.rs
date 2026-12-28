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

use crate::cases::{find, one, path_q, run_tag, setup, tag, values};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use ttfm::edit::{create_note, ConflictPolicy, WriteOptions};
use ttfm::types::{ItemId, ItemKind, Origin};

const NEW_NAME: &str = "_new_ttfm_item";

#[test]
fn new_creates_an_empty_item_of_the_declared_kind() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    for (edit, query, name) in [
        ("project:A", "project:A", NEW_NAME),
        ("name:plan project:B", "project:B", "plan"),
    ] {
        let resp = tag(&store, &registry, "new::", edit).unwrap();
        let item = one(&store, &registry, query);
        assert_eq!(item.item_kind, ItemKind::Item);
        assert_eq!(values(&item, "name"), [name]);
        assert_eq!((resp.new_items, resp.edited_items), (1, vec![item.id]));
    }

    let at = |file: &str| root.join(file).display().to_string();
    for (target, edit, file) in [
        (format!("new::{}", at("x.md")), "project:X".into(), "x.md"),
        (
            "new::".into(),
            format!("project:Y path:{}", at("sub/y.md")),
            "sub/y.md",
        ),
        (format!("new:::{}", at("z.md")), "project:Z".into(), "z.md"),
    ] {
        let resp = tag(&store, &registry, &target, &edit).unwrap();
        let item = one(&store, &registry, &path_q(&root.join(file)));
        assert_eq!(std::fs::read(root.join(file)).unwrap(), b"");
        assert_eq!(item.origin(), Origin::File);
        assert_eq!(item.item_kind, ItemKind::File);
        assert!(!values(&item, "name").contains(&NEW_NAME.to_string()));
        assert_eq!(values(&item, "project").len(), 1);
        assert_eq!(
            (resp.fs_ops, resp.new_items, resp.renumbered.len()),
            (1, 1, 0)
        );
    }
    assert_eq!(find(&store, &registry, "item_kind:item").len(), 2);

    let year_ago = SystemTime::now() - Duration::from_secs(365 * 24 * 60 * 60);
    for (edit, query, file, dated) in [
        ("name:memo.txt area:A", "area:A", "memo.txt", false),
        ("area:B mtime:2020-01-01", "area:B", NEW_NAME, true),
    ] {
        tag(&store, &registry, "new:::", edit).unwrap();
        let item = one(&store, &registry, query);
        let path = PathBuf::from(item.get_tag_value("itemfile").unwrap());
        assert_eq!(item.origin(), Origin::File);
        assert_eq!(path.file_name().unwrap(), file);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(modified < year_ago, dated);
    }
}

#[test]
fn what_cannot_be_created_is_rejected_and_changes_nothing() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "project:A area:A-B").unwrap();
    tag(&store, &registry, "tag:\"project:A\"", "memo:x").unwrap();
    let at = |file: &str| root.join(file).display().to_string();
    let x = at("x.md");
    let edit = "project:B".to_string();
    let definition = "tag:\"project:A\"".to_string();
    for (target, edit) in [
        (format!("new::{x}"), format!("path:{x}")),
        (format!("new::{x} & project:A"), edit.clone()),
        ("new:: & project:A".into(), edit.clone()),
        ("new{1}::".into(), edit.clone()),
        (format!("new::{}", at("{1}")), edit.clone()),
        (format!("new::{}", at("*.md")), edit.clone()),
        ("new::x.md".into(), edit.clone()),
        (format!("new::{}", at("a.txt")), edit),
        ("new::".into(), "project:{1}".into()),
        ("new::".into(), "filename:x.md project:B".into()),
        ("new::".into(), "mtime:2020-01-01 project:B".into()),
        ("new:::".into(), "name:a/b project:B".into()),
        ("new:::".into(), "filename:x.md project:B".into()),
        (definition, format!("path:{x} project:B")),
        ("tag:\"area:*-*\"".into(), "name:{1} name:{2}".into()),
    ] {
        assert!(
            tag(&store, &registry, &target, &edit).is_err(),
            "{target} {edit}"
        );
    }
    let created = "project:B | item_kind:item | itemfile:*";
    assert!(find(&store, &registry, created).is_empty());
    assert!(!root.join("x.md").exists());
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a.txt");
}

#[test]
fn path_turns_a_note_into_a_file_with_a_new_id() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "c.txt", "repo/.gitignore"]);
    std::fs::create_dir(root.join("repo/.git")).unwrap();
    std::fs::write(root.join("repo/.gitignore"), "*.log").unwrap();
    let tag = |q: &str, e: &str| tag(&store, &registry, q, e);
    let path = |file: &str| format!("path:{}", root.join(file).display());
    tag("new::", "project:A rank:7").unwrap();
    let note = one(&store, &registry, "project:A").id;

    let ignored = format!("{} memo:x", path("repo/x.log"));
    assert!(tag("project:A", &ignored).is_err());
    assert!(tag("project:A", &path("a.txt")).is_err());
    let item = one(&store, &registry, "project:A");
    assert_eq!((item.id, item.item_kind), (note, ItemKind::Item));
    assert!(values(&item, "memo").is_empty());

    let edit = format!("{} status:new", path("memo.md"));
    let resp = tag("project:A", &edit).unwrap();
    let item = one(&store, &registry, &path("memo.md"));
    assert_eq!(item.raw_repr(), "memo.md");
    assert_ne!(item.id, note);
    assert_eq!(resp.renumbered, [(note, item.id)]);
    assert!(find(&store, &registry, "item_kind:item").is_empty());
    assert_eq!(std::fs::read(root.join("memo.md")).unwrap(), b"");
    assert_eq!((item.origin(), item.rank), (Origin::File, 7));
    assert_eq!(values(&item, "project"), ["A"]);
    assert_eq!(values(&item, "status"), ["new"]);

    let n2 = ItemId::Stored(create_note(&store, &registry, "body").unwrap());
    let serial = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Serial);
    let edit = path("a.txt");
    run_tag(&store, &registry, &format!("item_id:{n2}"), &edit, serial)
        .unwrap();
    assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a.txt");
    assert_eq!(std::fs::read(root.join("a_1.txt")).unwrap(), b"body");

    let overwriting =
        || WriteOptions::noconfirm().on_conflict(ConflictPolicy::Overwrite);
    let c = one(&store, &registry, "filename:c.txt").id;
    tag("filename:c.txt", "project:C").unwrap();
    tag("new::", "project:N rank:7").unwrap();
    let edit = path("c.txt");
    run_tag(&store, &registry, "project:N", &edit, overwriting()).unwrap();
    let created = one(&store, &registry, "filename:c.txt");
    assert_eq!(
        (values(&created, "project"), created.rank),
        (vec!["N".into()], 7)
    );
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"");
    assert_eq!(one(&store, &registry, "removed_file:true").id, c);
    assert_eq!(one(&store, &registry, "project:C").id, c);

    let new_file = format!("new::{}", root.join("c.txt").display());
    let (edit, options) = ("project:M rank:3", overwriting());
    let resp = run_tag(&store, &registry, &new_file, edit, options).unwrap();
    assert_eq!(resp.new_items, 1);
    let item = one(&store, &registry, "filename:c.txt");
    assert_eq!((values(&item, "project"), item.rank), (vec!["M".into()], 3));
    assert_eq!(find(&store, &registry, "removed_file:true").len(), 2);

    for (target, project, rank, new_items) in
        [(new_file.as_str(), "Q", 8, 1), ("project:P", "P", 9, 0)]
    {
        let gone = one(&store, &registry, "filename:c.txt").id;
        std::fs::remove_file(root.join("c.txt")).unwrap();
        let mut edit = format!("project:{project} rank:{rank}");
        if target != new_file {
            tag("new::", &edit).unwrap();
            edit = path("c.txt");
        }
        let resp = tag(target, &edit).unwrap();
        assert_eq!(resp.new_items, new_items, "{target}");
        let item = one(&store, &registry, "filename:c.txt");
        assert_ne!(item.id, gone, "{target}");
        assert_eq!(values(&item, "project"), [project]);
        assert_eq!((values(&item, "rank").len(), item.rank), (1, rank));
        let removed = format!("item_id:{gone} & removed_file:true");
        assert_eq!(find(&store, &registry, &removed).len(), 1, "{target}");
    }
    let item = one(&store, &registry, "filename:c.txt");

    let kept = ItemId::Stored(create_note(&store, &registry, "over").unwrap());
    let query = format!("item_id:{kept}");
    let edit = path("c.txt");
    run_tag(&store, &registry, &query, &edit, overwriting()).unwrap();
    assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"over");
    assert_eq!(one(&store, &registry, "filename:c.txt").id, kept);
    let removed = one(&store, &registry, "project:P & removed_file:true");
    assert_eq!(removed.id, item.id);
}

#[test]
fn a_note_is_named_by_its_user_or_else_automatically() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let tag = |q: &str, e: &str| tag(&store, &registry, q, e).unwrap();
    create_note(&store, &registry, "body").unwrap();
    let unnamed = one(&store, &registry, "itemfile_type:gztext");
    assert_eq!(unnamed.raw_repr(), format!("{NEW_NAME}.gz"));

    let id = one(&store, &registry, "filename:a.txt").id.to_string();
    tag("item_id:", "memo:saved");
    let saved_items = find(&store, &registry, "memo:saved");
    assert!(saved_items
        .iter()
        .all(|i| values(i, "itemfile_type") == ["gztext"]));
    let bodies: Vec<String> = saved_items
        .iter()
        .map(|i| {
            let ip = PathBuf::from(i.get_tag_value("itemfile").unwrap());
            ttfm::itemdata::read_itemdata(
                &ip,
                true,
                ttfm::itemdata::MAX_ITEMDATA_BYTES,
            )
            .unwrap()
        })
        .collect();
    assert_eq!(saved_items.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].contains(&format!(":{id} (1 items)")),
        "{bodies:?}"
    );

    tag("new::", "project:A");
    tag("new::", "name:plan project:B");
    tag("new::", "project:C");
    tag("project:C", "name:later");
    tag("count(project:)", "project:D");
    tag("count(filename:a.txt)", "project:E");
    tag("project:E", "name:foo");
    let saved = one(&store, &registry, "project:E").id.as_i64();
    let sql = "SELECT string_agg(label_str, ',') FROM _oneview \
               WHERE type = 'name' AND origin = 'user' AND item_id = ?";
    let names: String =
        store.conn.query_row(sql, [saved], |r| r.get(0)).unwrap();
    assert_eq!(names, "foo");

    for (query, file, name) in [
        ("project:A", "a.md", "a.md"),
        ("project:B", "b.md", "plan"),
        ("project:C", "c.md", "later"),
        ("project:D", "d.txt.gz", "d.txt.gz"),
    ] {
        tag(query, &format!("path:{}", root.join(file).display()));
        assert_eq!(one(&store, &registry, query).raw_repr(), name, "{query}");
    }
}
