use crate::cases::{find, path_q, reindex, setup};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use ttfm::{
    config::{ConfirmMode, ConflictPolicy},
    db::Store,
    edit::{
        confirm::{
            ConfirmPrompt, ConfirmSummary, ConflictChoice, HardlinkChoice,
            IncludeDirChoice, NonEmptyDirChoice, ReplaceChoice, TargetConflict,
        },
        edit, edit_with_prompt, EditOp, EditResponse, QueryType, WriteOptions,
    },
    indexing::Indexer,
    itemfile::PlannedVilla,
    response::Item,
    tag::TagRegistry,
    types::{ItemId, Label, Origin, TagType},
};

fn op_of<'a>(q: &'a str, e: &'a str, qt: QueryType) -> EditOp<'a> {
    match qt {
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

fn run_edit(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    e: &str,
    qt: QueryType,
    opts: WriteOptions,
) -> anyhow::Result<EditResponse> {
    edit(store, registry, op_of(q, e, qt), opts, &mut Vec::new())
}

fn run_noconfirm(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    e: &str,
    qt: QueryType,
) -> anyhow::Result<EditResponse> {
    run_edit(store, registry, q, e, qt, WriteOptions::noconfirm())
}

fn user_names_of(item: &Item) -> Vec<String> {
    item.tags
        .entries
        .iter()
        .filter(|e| {
            e.origin == Origin::User
                && e.typed_tag.tag_type().as_str() == "name"
        })
        .map(|e| e.typed_tag.as_str())
        .collect()
}

fn itemfile_path_of(item: &Item) -> Option<PathBuf> {
    item.tags
        .entries
        .iter()
        .find(|e| e.typed_tag.tag_type().as_str() == "itemfile")
        .map(|e| PathBuf::from(e.typed_tag.as_str()))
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

struct ItemfileMockPrompt {
    answer: bool,
    villa_answer: bool,
    dir_choice: NonEmptyDirChoice,
    replace_answer: Option<ReplaceChoice>,
    recorded_summary: Option<ConfirmSummary>,
    villa_asked: Vec<PlannedVilla>,
    dir_asked: usize,
    replace_asked: usize,
}

impl Default for ItemfileMockPrompt {
    fn default() -> Self {
        Self {
            answer: true,
            villa_answer: true,
            dir_choice: NonEmptyDirChoice::Cancel,
            replace_answer: None,
            recorded_summary: None,
            villa_asked: Vec::new(),
            dir_asked: 0,
            replace_asked: 0,
        }
    }
}

impl ConfirmPrompt for ItemfileMockPrompt {
    fn ask_confirmation(
        &mut self,
        summary: &ConfirmSummary,
    ) -> anyhow::Result<bool> {
        self.recorded_summary = Some(summary.clone());
        Ok(self.answer)
    }

    fn ask_replace_resolution(
        &mut self,
        _item: &ItemId,
        _tag_type: &TagType,
        candidates: &[Label],
    ) -> anyhow::Result<ReplaceChoice> {
        self.replace_asked += 1;
        Ok(self
            .replace_answer
            .clone()
            .unwrap_or_else(|| ReplaceChoice {
                label: candidates[0].clone(),
                for_all: false,
            }))
    }

    fn ask_include_dir(
        &mut self,
        _dirs: &[PathBuf],
    ) -> anyhow::Result<IncludeDirChoice> {
        Ok(IncludeDirChoice::Cancel)
    }

    fn ask_conflict_resolution(
        &mut self,
        _item: &ItemId,
        _target: &Path,
        _conflict: TargetConflict,
    ) -> anyhow::Result<ConflictChoice> {
        Ok(ConflictChoice::Abort)
    }

    fn ask_hardlink_resolution(
        &mut self,
        _item: &ItemId,
        _candidate_moves: &[ttfm::edit::FsMove],
    ) -> anyhow::Result<HardlinkChoice> {
        Ok(HardlinkChoice::Abort)
    }

    fn ask_mkdir_confirmation(&mut self, _dir: &Path) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn ask_index_confirmation(&mut self, _dir: &Path) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn ask_villa_confirmation(
        &mut self,
        villa: &PlannedVilla,
    ) -> anyhow::Result<bool> {
        self.villa_asked.push(villa.clone());
        Ok(self.villa_answer)
    }

    fn ask_non_empty_dir_delete(
        &mut self,
        _item: &ItemId,
        _dir: &Path,
        _file_count: usize,
    ) -> anyhow::Result<NonEmptyDirChoice> {
        self.dir_asked += 1;
        Ok(self.dir_choice)
    }
}

fn ask(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    e: &str,
    opts: WriteOptions,
    prompt: &mut ItemfileMockPrompt,
) -> anyhow::Result<EditResponse> {
    let opts = opts.on_confirm(ConfirmMode::Always);
    let untag = QueryType::Untag;
    let out = &mut Vec::new();
    edit_with_prompt(store, registry, op_of(q, e, untag), opts, out, prompt)
}

fn answering(dir_choice: NonEmptyDirChoice) -> ItemfileMockPrompt {
    ItemfileMockPrompt {
        dir_choice,
        ..Default::default()
    }
}

fn only(store: &Store, registry: &TagRegistry, q: &str) -> Item {
    let mut items = find(store, registry, q);
    assert_eq!(items.len(), 1, "{q}");
    items.remove(0)
}

#[test]
fn untag_path_houses_file_in_itemfile_and_keeps_item_and_tags() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "project:A",
        QueryType::Tag,
    )
    .unwrap();
    let id = only(&store, &registry, "filename:a.txt").id;
    let orig_inode = std::fs::metadata(root.join("a.txt")).unwrap().ino();
    std::fs::write(root.join("new.md"), "n").unwrap();

    let resp = run_noconfirm(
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

    let expected_path =
        store.itemfile_dir().join(format!("{}/a.txt", id.as_i64()));
    assert_eq!(std::fs::metadata(&expected_path).unwrap().ino(), orig_inode);
    assert!(find(
        &store,
        &registry,
        "filename:a.txt | extension:txt | stem:a | (itemfile:* & \
         (path:* | filename:* | parentdir:* | extension:* | stem:*))"
    )
    .is_empty());

    let housed = only(&store, &registry, "itemfile:*");
    assert_eq!(housed.id, id);
    assert_eq!(itemfile_path_of(&housed), Some(expected_path));
    assert!(user_names_of(&housed).is_empty());
    assert_eq!(housed.raw_repr(), "a.txt");
    assert_eq!(only(&store, &registry, "project:A & name:a.txt").id, id);
    assert_eq!(find(&store, &registry, "filename:new.md").len(), 1);
}

#[test]
fn untag_path_of_a_linked_file_houses_it_once_under_one_name() {
    let (store, registry, _d, root) = setup(&[
        "d1/same.txt",
        "d2/x.txt",
        "a.txt",
        "c.txt",
        "e.txt",
        "t/target.txt",
        "t/real.txt",
    ]);
    for (file, link) in [
        ("d1/same.txt", "d2/same.txt"),
        ("a.txt", "b.txt"),
        ("c.txt", "d.txt"),
        ("e.txt", "f.txt"),
    ] {
        std::fs::hard_link(root.join(file), root.join(link)).unwrap();
    }
    for (file, link) in [
        ("t/target.txt", "link.txt"),
        ("t/real.txt", "real_link.txt"),
    ] {
        std::os::unix::fs::symlink(root.join(file), root.join(link)).unwrap();
    }
    reindex(&store, &registry, &root);
    run_noconfirm(
        &store,
        &registry,
        "filename:e.txt",
        "name:keep",
        QueryType::Tag,
    )
    .unwrap();

    let untag = |q: &str, e: &str, opts| {
        run_edit(&store, &registry, q, e, QueryType::Untag, opts)
    };
    let check =
        |resp: EditResponse, id: ItemId, name: &str, gone: [&str; 2]| {
            assert_eq!(resp.fs_ops, 1, "{name}");
            for file in gone {
                assert!(root.join(file).symlink_metadata().is_err(), "{file}");
            }
            let housed =
                only(&store, &registry, &format!("itemfile:* & name:{name}"));
            assert_eq!((housed.id, housed.raw_repr()), (id, name.to_string()));
            assert!(itemfile_path_of(&housed).unwrap().exists());
            user_names_of(&housed)
        };
    let id_of = |q: &str| only(&store, &registry, q).id;

    let noconfirm = WriteOptions::noconfirm;
    let id = id_of("filename:same.txt");
    let resp = untag("filename:same.txt", "path:", noconfirm()).unwrap();
    let gone = ["d1/same.txt", "d2/same.txt"];
    assert!(check(resp, id, "same.txt", gone).is_empty());

    assert!(untag("filename:a.txt", "path:", noconfirm()).is_err());
    assert!(root.join("a.txt").exists() && root.join("b.txt").exists());
    let id = id_of("filename:a.txt");
    let mut prompt = ItemfileMockPrompt {
        replace_answer: Some(ReplaceChoice {
            label: Label::from("b.txt"),
            for_all: false,
        }),
        ..Default::default()
    };
    let interactive = WriteOptions::interactive;
    let resp = ask(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        interactive(),
        &mut prompt,
    )
    .unwrap();
    assert!(check(resp, id, "b.txt", ["a.txt", "b.txt"]).is_empty());
    assert_eq!(prompt.replace_asked, 1);
    assert_eq!(prompt.recorded_summary.unwrap().housed_files, 1);

    let id = id_of("filename:c.txt");
    let first = noconfirm().on_conflict(ConflictPolicy::First);
    let resp = untag("filename:c.txt", "path:", first).unwrap();
    assert!(check(resp, id, "c.txt", ["c.txt", "d.txt"]).is_empty());

    let id = id_of("filename:e.txt");
    let mut prompt = ItemfileMockPrompt::default();
    let resp = ask(
        &store,
        &registry,
        "filename:e.txt",
        "path:",
        interactive(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(check(resp, id, "keep", ["e.txt", "f.txt"]), ["keep"]);
    assert_eq!(prompt.replace_asked, 0);

    let id = id_of("filename:target.txt");
    let resp = untag("filename:link.txt", "path:", noconfirm()).unwrap();
    check(resp, id, "target.txt", ["t/target.txt", "link.txt"]);

    let id = id_of("filename:real.txt");
    let real = path_q(&root.join("t/real.txt"));
    let resp = untag("filename:real.txt", &real, noconfirm()).unwrap();
    check(resp, id, "real.txt", ["t/real.txt", "real_link.txt"]);
}

#[test]
fn an_itemfile_takes_mtime_but_no_partial_or_managed_location() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let managed = [
        store.itemfile_dir().join("999/a.txt"),
        store.db_dir.join("x.txt"),
        root.join(store.villa_dir_name()).join("x.txt"),
    ]
    .map(|p| path_q(&p));
    let partial = [
        "filename:b.txt",
        "parentdir:/tmp",
        "extension:md",
        "stem:b",
        "itemfile:/tmp/x",
        "path:rel.txt",
    ];
    let managed = managed.iter().map(String::as_str);
    let on_itemfile = partial.into_iter().chain(managed.clone());
    for (q, edit) in on_itemfile
        .map(|e| ("itemfile:*", e))
        .chain(managed.map(|e| ("filename:b.txt", e)))
    {
        assert!(
            run_noconfirm(&store, &registry, q, edit, QueryType::Tag).is_err(),
            "{q} {edit}"
        );
    }
    assert!(root.join("b.txt").exists());

    let resp = run_noconfirm(
        &store,
        &registry,
        "itemfile:*",
        "mtime:2020-01-01",
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert_eq!(find(&store, &registry, "itemfile:* & mtime:2020").len(), 1);
}

#[test]
fn itemfile_restore_updates_auto_name_and_preserves_user_name() {
    let (store, registry, _d, root) = setup(&["a.txt", "u.txt", "r.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:u.txt",
        "name:custom_name",
        QueryType::Tag,
    )
    .unwrap();
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt | filename:r.txt",
        "project:X",
        QueryType::Tag,
    )
    .unwrap();
    let id_a = find(&store, &registry, "filename:a.txt")[0].id;
    let id_u = find(&store, &registry, "filename:u.txt")[0].id;
    let id_r = find(&store, &registry, "filename:r.txt")[0].id;

    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt | filename:u.txt | filename:r.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();

    let if_dir = store.itemfile_dir();
    let slot_a = if_dir.join(id_a.as_i64().to_string());
    let slot_u = if_dir.join(id_u.as_i64().to_string());
    assert!(slot_a.join("a.txt").exists());
    assert!(slot_u.join("u.txt").exists());

    let housed_a = &find(&store, &registry, "name:a.txt")[0];
    assert_eq!(housed_a.id, id_a);
    assert!(user_names_of(housed_a).is_empty());
    assert_eq!(housed_a.raw_repr(), "a.txt");

    let housed_u = &find(&store, &registry, "name:custom_name")[0];
    assert_eq!(housed_u.id, id_u);
    assert_eq!(user_names_of(housed_u), vec!["custom_name"]);

    // Restore a.txt as restored/b.md -> name becomes b.md
    let b_md = root.join("restored/b.md");
    let resp = run_noconfirm(
        &store,
        &registry,
        "name:a.txt",
        &path_q(&b_md),
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!slot_a.exists() && b_md.exists());
    let restored_a = &find(
        &store,
        &registry,
        "name:b.md & filename:b.md & extension:md & project:X",
    )[0];
    assert_eq!(restored_a.id, id_a);
    assert!(user_names_of(restored_a).is_empty());
    assert_eq!(restored_a.raw_repr(), "b.md");
    assert!(find(&store, &registry, "name:a.txt").is_empty());

    // Renaming restored/b.md -> restored/c.md updates name to c.md
    let c_md = root.join("restored/c.md");
    run_noconfirm(
        &store,
        &registry,
        &path_q(&b_md),
        &path_q(&c_md),
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(find(&store, &registry, "name:c.md")[0].id, id_a);
    assert!(find(&store, &registry, "name:b.md").is_empty());

    // Restore u.txt as restored/v.md -> user name custom_name stays
    let v_md = root.join("restored/v.md");
    run_noconfirm(
        &store,
        &registry,
        "name:custom_name",
        &path_q(&v_md),
        QueryType::Tag,
    )
    .unwrap();
    assert!(!slot_u.exists());
    let restored_u = &find(&store, &registry, "filename:v.md")[0];
    assert_eq!(restored_u.id, id_u);
    assert_eq!(user_names_of(restored_u), vec!["custom_name"]);

    let home = store.db_dir.parent().unwrap();
    reindex(&store, &registry, home);
    let housed_path = format!("path:*{}*", id_r.as_i64());
    assert!(find(&store, &registry, &housed_path).is_empty());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);

    store.clear_index().unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&root], None, false)
        .unwrap();
    let rebuilt_r =
        &find(&store, &registry, "name:r.txt & itemfile:* & project:X")[0];
    assert_eq!(rebuilt_r.id, id_r);
    assert!(user_names_of(rebuilt_r).is_empty());
    assert_eq!(rebuilt_r.raw_repr(), "r.txt");
}

#[test]
fn untag_itemfile_deletes_only_the_matching_files() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "if1.txt", "if2.txt", "reg1.txt", "reg2.txt"]);
    let edit = |q: &str, e: &str, t| {
        run_noconfirm(&store, &registry, q, e, t).unwrap()
    };
    edit("filename:a.txt", "memo:keep", QueryType::Tag);
    let id = only(&store, &registry, "filename:a.txt").id;
    edit("filename:a.txt | filename:if*", "path:", QueryType::Untag);
    let housed = |name: &str| {
        let item =
            only(&store, &registry, &format!("itemfile:* & name:{name}"));
        itemfile_path_of(&item).unwrap()
    };
    let [a, if1, if2] = ["a.txt", "if1.txt", "if2.txt"].map(housed);

    let mut prompt = ItemfileMockPrompt::default();
    let resp = ask(
        &store,
        &registry,
        "name:a.txt",
        "itemfile:",
        WriteOptions::interactive(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    let summary = prompt.recorded_summary.unwrap();
    assert_eq!(summary.deleted_files, 1);
    assert!(summary.to_string().contains("files will be deleted"));
    assert!(!a.parent().unwrap().exists());
    for q in ["removed_file:true", "memo:keep"] {
        assert_eq!(only(&store, &registry, q).id, id, "{q}");
    }

    let label = format!("itemfile:{}", if1.display());
    edit("*:*", &label, QueryType::Untag);
    assert!(!if1.exists() && if2.exists());
    assert!(root.join("reg1.txt").exists() && root.join("reg2.txt").exists());

    let reg1 = only(&store, &registry, "filename:reg1.txt").id;
    edit("*:*", &format!("item_id:\"{reg1}\""), QueryType::Untag);
    assert!(!root.join("reg1.txt").exists());
    assert!(if2.exists() && root.join("reg2.txt").exists());
    assert!(find(&store, &registry, "filename:reg1.txt").is_empty());

    edit(
        "filename:reg2.txt | itemfile:*",
        "itemfile: path:",
        QueryType::Untag,
    );
    assert!(!if2.exists() && !root.join("reg2.txt").exists());
    let left = only(&store, &registry, "itemfile:*");
    assert!(user_names_of(&left).is_empty());
    assert_eq!(left.raw_repr(), "reg2.txt");
}

#[test]
fn untag_item_id_deletes_files_itemfiles_and_empty_dirs_once_confirmed() {
    let (store, registry, _d, root) = setup(&["d/a.txt", "b.txt"]);
    let (parent, empty) = (root.join("d"), root.join("empty"));
    std::fs::hard_link(parent.join("a.txt"), root.join("a_link.txt")).unwrap();
    std::fs::create_dir(&empty).unwrap();
    reindex(&store, &registry, &root);

    let fixed = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    filetime::set_file_mtime(&parent, fixed).unwrap();
    let mtime = || std::fs::metadata(&parent).unwrap().modified().unwrap();
    let before = mtime();
    let interactive = WriteOptions::interactive;
    for opts in [
        interactive().on_confirm(ConfirmMode::Always),
        interactive().on_conflict(ConflictPolicy::Serial),
    ] {
        let mut prompt = ItemfileMockPrompt {
            answer: false,
            ..Default::default()
        };
        let resp = edit_with_prompt(
            &store,
            &registry,
            EditOp::Untag {
                search_query: "filename:a.txt",
                tag_query: "item_id:",
                tag_condition: None,
            },
            opts,
            &mut Vec::new(),
            &mut prompt,
        )
        .unwrap();
        assert_eq!(resp, EditResponse::default());
        assert!(prompt.recorded_summary.is_some());
        assert!(parent.join("a.txt").exists());
        assert_eq!(mtime(), before);
    }

    run_noconfirm(
        &store,
        &registry,
        "filename:b.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let housed =
        itemfile_path_of(&only(&store, &registry, "itemfile:*")).unwrap();
    let q = format!("filename:a.txt | itemfile:* | {}", path_q(&empty));
    run_noconfirm(&store, &registry, &q, "item_id:", QueryType::Untag).unwrap();
    assert!(!parent.join("a.txt").exists());
    assert!(!root.join("a_link.txt").exists());
    assert!(!housed.exists() && !empty.exists());
    assert!(find(&store, &registry, &q).is_empty());
}

#[test]
fn untag_item_id_on_a_non_empty_dir_follows_the_answer() {
    let (store, registry, _d, root) = setup(&[
        "skip/a.txt",
        "house/in.txt",
        "house/sub/x.txt",
        "delete/c.txt",
        "delete/sub/e.txt",
        "outside.txt",
        "outside_dir/sub.txt",
    ]);
    std::fs::hard_link(root.join("skip/a.txt"), root.join("skip/b.txt"))
        .unwrap();
    for (target, link) in [
        ("outside.txt", "house/link_to_outside"),
        ("outside_dir", "house/link_to_outside_dir"),
        ("outside.txt", "delete/link_to_outside"),
        ("outside_dir", "delete/link_to_outside_dir"),
        ("house/in.txt", "ext_link"),
    ] {
        std::os::unix::fs::symlink(root.join(target), root.join(link)).unwrap();
    }
    reindex(&store, &registry, &root);
    run_noconfirm(
        &store,
        &registry,
        "filename:in.txt",
        "memo:x",
        QueryType::Tag,
    )
    .unwrap();
    let in_id = only(&store, &registry, "filename:in.txt").id;
    let dir_q = |d: &str| path_q(&root.join(d));
    let untag = |q: &str, opts: WriteOptions, prompt: &mut _| {
        ask(&store, &registry, q, "item_id:", opts, prompt)
    };
    let interactive = WriteOptions::interactive;

    assert!(run_noconfirm(
        &store,
        &registry,
        &dir_q("house"),
        "item_id:",
        QueryType::Untag,
    )
    .is_err());
    let unindexed = root.join("house/unindexed.txt");
    std::fs::write(&unindexed, "u").unwrap();
    let mut delete = answering(NonEmptyDirChoice::DeleteAll);
    assert!(untag(&dir_q("house"), interactive(), &mut delete).is_err());
    std::fs::remove_file(&unindexed).unwrap();
    assert!(root.join("house/in.txt").exists());

    let mut house = answering(NonEmptyDirChoice::HouseFilesAndDeleteDir);
    let skip = interactive().on_conflict(ConflictPolicy::Skip);
    let resp = untag(&dir_q("skip"), skip, &mut house).unwrap();
    assert!(resp.has_skipped && root.join("skip/a.txt").exists());
    assert!(find(&store, &registry, "itemfile:*").is_empty());

    let mut house = answering(NonEmptyDirChoice::HouseFilesAndDeleteDir);
    let nested = format!("{} | {}", dir_q("house"), dir_q("house/sub"));
    untag(&nested, interactive(), &mut house).unwrap();
    assert_eq!(house.dir_asked, 1);
    assert!(!root.join("house").exists());
    assert!(find(&store, &registry, &nested).is_empty());
    let housed = find(&store, &registry, "itemfile:*");
    assert_eq!(housed.len(), 2);
    assert!(housed.iter().all(|i| itemfile_path_of(i).unwrap().exists()));
    assert_eq!(only(&store, &registry, "itemfile:* & memo:x").id, in_id);

    untag(&dir_q("delete"), interactive(), &mut delete).unwrap();
    assert!(!root.join("delete").exists());
    let deleted = "filename:c.txt | filename:e.txt | name:c.txt | name:e.txt";
    assert!(find(&store, &registry, deleted).is_empty());

    for (file, name) in [
        ("outside.txt", "outside.txt"),
        ("outside_dir/sub.txt", "sub.txt"),
    ] {
        assert!(root.join(file).exists(), "{file}");
        only(&store, &registry, &format!("filename:{name}"));
    }
}

#[test]
fn villa_cross_device_housing_and_absent_villa_guards() {
    let Some(other_dev) = second_device_dir() else {
        return warn_skip();
    };
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let other_root =
        other_dev.join(format!("ttfm_villa_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&other_root);
    std::fs::create_dir_all(&other_root).unwrap();
    let f1 = other_root.join("v1.txt");
    let f2 = other_root.join("v2.txt");
    std::fs::write(&f1, "v1").unwrap();
    std::fs::write(&f2, "v2").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&other_root], None, false)
        .unwrap();

    // First cross-device house asks villa confirmation
    let mut prompt = ItemfileMockPrompt::default();
    edit_with_prompt(
        &store,
        &registry,
        EditOp::Untag {
            search_query: "filename:v1.txt",
            tag_query: "path:",
            tag_condition: None,
        },
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.villa_asked.len(), 1);
    let villa_path = prompt.villa_asked[0].path.clone();
    assert!(villa_path.exists());
    assert_eq!(
        villa_path.file_name().and_then(|s| s.to_str()),
        Some(store.villa_dir_name().as_str())
    );
    let cur_hash = store.db_created_hash().unwrap();
    let cur_villa = villa_path.join(&cur_hash);
    assert!(cur_villa.join("itemfile").exists());
    assert!(cur_villa.join("info.toml").exists());
    assert!(store.villa_paths().contains(&villa_path));

    // Second house reuses existing villa without asking again
    let mut prompt2 = ItemfileMockPrompt::default();
    edit_with_prompt(
        &store,
        &registry,
        EditOp::Untag {
            search_query: "filename:v2.txt",
            tag_query: "path:",
            tag_condition: None,
        },
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt2,
    )
    .unwrap();
    assert!(prompt2.villa_asked.is_empty());

    // Simulate unmount by moving villa outside scan root
    let hidden_villa = other_dev
        .join(format!("ttfm_hidden_villa_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&hidden_villa);
    std::fs::rename(&villa_path, &hidden_villa).unwrap();

    // Index skips absent villa and preserves itemfile records
    Indexer::new(&store, &registry)
        .run(&[&other_root], None, false)
        .unwrap();
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 2);

    // Operations on absent villa itemfiles must error
    assert!(run_noconfirm(
        &store,
        &registry,
        "name:v1.txt",
        "item_id:",
        QueryType::Untag,
    )
    .is_err());
    assert!(run_noconfirm(
        &store,
        &registry,
        "name:v1.txt",
        "itemfile:",
        QueryType::Untag,
    )
    .is_err());
    assert!(run_noconfirm(
        &store,
        &registry,
        "name:v1.txt",
        &path_q(&other_root.join("restored.txt")),
        QueryType::Tag,
    )
    .is_err());

    std::fs::rename(&hidden_villa, &villa_path).unwrap();
    let _ = std::fs::remove_dir_all(&hidden_villa);
    let _ = std::fs::remove_dir_all(&villa_path);
    let _ = std::fs::remove_dir_all(&other_root);
}

#[test]
fn cli_clear_all_deletes_itemfiles_and_warns_absent_villa() -> anyhow::Result<()>
{
    use std::process::Command;
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let ttfm_home = root.join(".ttfm");
    let files = root.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("a.txt"), "a")?;

    let run = |args: &[&str]| {
        Command::new(ttfm_bin)
            .env("TTFM_HOME", &ttfm_home)
            .args(args)
            .output()
    };
    run(&["index", files.to_str().unwrap()])?;
    run(&["-y", "untag", "filename:a.txt", "path:"])?;

    let itemfile_dir = ttfm_home.join("itemfile");
    assert_eq!(std::fs::read_dir(&itemfile_dir)?.count(), 1);

    // Register a non-existent villa in ttfm.toml
    std::fs::write(
        ttfm_home.join("ttfm.toml"),
        "[villa]\npaths = [\"/nonexistent_ttfm_villa_drive/.ttfm_villa_01234567\"]\n",
    )?;
    let db_info = ttfm::itemfile::load_db_info(&ttfm_home.join("db"))?
        .expect("db/info.toml must exist");

    let out = run(&["-y", "clear", "--all"])?;
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nonexistent_ttfm_villa_drive"), "{stderr}");
    assert!(stderr.contains(&db_info.db_created_hash), "{stderr}");
    assert_eq!(std::fs::read_dir(&itemfile_dir)?.count(), 0);
    Ok(())
}

#[test]
fn replace_with_itemfile_transitions_and_guards() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt", "c.txt"]);
    std::fs::create_dir(root.join("dir")).unwrap();
    std::fs::hard_link(root.join("c.txt"), root.join("c2.txt")).unwrap();
    reindex(&store, &registry, &root);

    // 1. replace path:<p> project:A -> houses file and sets project:A + name:a.txt
    let r1 = edit(
        &store,
        &registry,
        EditOp::Replace {
            old: &path_q(&root.join("a.txt")),
            new: "project:A",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(r1.fs_ops, 1);
    assert!(!root.join("a.txt").exists());
    assert_eq!(
        find(&store, &registry, "project:A & itemfile:* & name:a.txt").len(),
        1
    );

    // 2. replace path:<p> name:custom -> houses file and uses custom name
    edit(
        &store,
        &registry,
        EditOp::Replace {
            old: &path_q(&root.join("b.txt")),
            new: "name:custom",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    let b_housed = &find(&store, &registry, "name:custom & itemfile:*")[0];
    assert_eq!(user_names_of(b_housed), vec!["custom"]);

    // 3. replace 'itemfile:* & project:A' path:<full> -> restores file and removes project:A
    let restored_a = root.join("a_restored.txt");
    edit(
        &store,
        &registry,
        EditOp::Replace {
            old: "itemfile:* & project:A",
            new: &path_q(&restored_a),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(restored_a.exists());
    assert!(find(&store, &registry, "project:A").is_empty());
    assert_eq!(find(&store, &registry, &path_q(&restored_a)).len(), 1);

    // 4. RemoveOnly errors on itemfile
    assert!(edit(
        &store,
        &registry,
        EditOp::Replace {
            old: "itemfile:*",
            new: "project:Z",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());
    assert!(edit(
        &store,
        &registry,
        EditOp::Replace {
            old: "project:X",
            new: "itemfile:/tmp/foo",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());

    // 5. Directory cannot be housed by replace
    assert!(edit(
        &store,
        &registry,
        EditOp::Replace {
            old: &path_q(&root.join("dir")),
            new: "project:DirTag",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());
    assert!(find(&store, &registry, "project:DirTag").is_empty());

    // 6. Hardlink: partial replace unlinks only, all links replace houses
    edit(
        &store,
        &registry,
        EditOp::Replace {
            old: &path_q(&root.join("c2.txt")),
            new: "project:C1",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(root.join("c.txt").exists() && !root.join("c2.txt").exists());
    assert_eq!(
        find(&store, &registry, "project:C1 & filename:c.txt").len(),
        1
    );
}

#[test]
fn itemfile_collision_is_rejected_on_housing_and_skipped_on_index() {
    // 1. Housing refuses to overwrite an existing destination slot dir
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let id = find(&store, &registry, "filename:a.txt")[0].id;
    let if_dir = store.itemfile_dir();
    let slot = if_dir.join(id.as_i64().to_string());
    std::fs::create_dir_all(&slot).unwrap();
    let dest = slot.join("existing.txt");
    std::fs::write(&dest, "existing-itemfile").unwrap();

    assert!(run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .is_err());
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing-itemfile");
    assert!(root.join("a.txt").exists());

    // 2. Indexing skips itemfiles colliding with a live regular file
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "memo:regular",
        QueryType::Tag,
    )
    .unwrap();
    Indexer::new(&store, &registry)
        .run(&[&root], None, false)
        .unwrap();
    let found_reg = find(&store, &registry, "filename:a.txt");
    assert_eq!(found_reg.len(), 1);
    assert_eq!(found_reg[0].id, id);
    assert_eq!(find(&store, &registry, "memo:regular").len(), 1);
    assert!(find(&store, &registry, "itemfile:*").is_empty());
}

#[test]
fn a_custom_villa_is_left_out_of_the_scan_and_kept_while_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let custom_villa = base.join("custom_villa");
    ttfm::config::Config::register_villa_path(
        &ttfm_home.join("ttfm.toml"),
        &custom_villa,
    )
    .unwrap();

    let files = base.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.txt"), "hello").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    let db_hash = store.db_created_hash().unwrap();
    std::fs::create_dir_all(custom_villa.join(&db_hash).join("itemfile"))
        .unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    let orig_id = find(&store, &registry, "filename:a.txt")[0].id;
    let slot = custom_villa
        .join(&db_hash)
        .join("itemfile")
        .join(orig_id.as_i64().to_string());
    std::fs::create_dir_all(&slot).unwrap();
    let villa_if = slot.join("a.txt");
    std::fs::write(&villa_if, "custom").unwrap();
    std::fs::remove_file(files.join("a.txt")).unwrap();

    // Scanning parent base should exclude custom_villa from normal scan
    Indexer::new(&store, &registry)
        .run(&[&base], None, false)
        .unwrap();
    assert!(find(&store, &registry, "filename:a.txt").is_empty());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);

    // Explicit user name overrides <filename>; untagging reverts to <filename>
    run_noconfirm(
        &store,
        &registry,
        "itemfile:*",
        "name:custom",
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(find(&store, &registry, "name:custom").len(), 1);
    run_noconfirm(&store, &registry, "itemfile:*", "name:", QueryType::Untag)
        .unwrap();
    let search_resp = ttfm::search::search(
        &store,
        &registry,
        "itemfile:*",
        Default::default(),
        &mut Vec::new(),
    )
    .unwrap();
    let mut out = Vec::new();
    ttfm::cli::format::print_simple_results_to_writer(
        &registry,
        &search_resp,
        &mut out,
    )
    .unwrap();
    let line = String::from_utf8(out).unwrap();
    assert_eq!(line.trim(), "a.txt");

    if unsafe { libc::geteuid() == 0 } {
        return;
    }
    let villa_if = custom_villa.join(&db_hash).join("itemfile");
    let set_mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&villa_if, mode).unwrap();
    };
    set_mode(0o000);
    let res = Indexer::new(&store, &registry).run(&[&files], None, false);
    set_mode(0o755);
    assert!(res.is_ok());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
}

#[test]
fn only_villas_of_this_database_are_managed() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let files = base.join("files");
    let write = |path: PathBuf| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "content").unwrap();
    };
    let registry = TagRegistry::with_standard();
    let store = Store::open(base.join(".ttfm/db")).unwrap();
    let villa_name = store.villa_dir_name();
    let src_dir = files.join("parent");
    let villa = src_dir.join(&villa_name);
    let stale_villa = base.join(&villa_name);
    let stale_id = ttfm::types::Origin::File.block_lo();
    let db_hash = store.db_created_hash().unwrap();
    for path in [
        files.join("live.txt"),
        files.join(".ttfm_villa_deadbeef/db_abcdef01/itemfile/123/other.txt"),
        files
            .join(&villa_name)
            .join("db_11111111/itemfile/456/mine.txt"),
        src_dir.join("note.txt"),
        stale_villa.join(format!("db_00000001/itemfile/{stale_id}/old.txt")),
    ] {
        write(path);
    }
    std::fs::create_dir_all(villa.join(&db_hash).join("itemfile")).unwrap();
    for villa in [&villa, &stale_villa] {
        ttfm::config::Config::register_villa_path(&store.config_path(), villa)
            .unwrap();
    }
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    reindex(&store, &registry, &files);

    only(&store, &registry, "filename:live.txt");
    only(&store, &registry, "filename:other.txt");
    assert!(
        find(&store, &registry, "itemfile:* | filename:mine.txt").is_empty()
    );

    let dest = files.join("moved_parent");
    assert!(run_noconfirm(
        &store,
        &registry,
        &path_q(&src_dir),
        &path_q(&dest),
        QueryType::Tag,
    )
    .is_err());
    assert!(src_dir.exists() && villa.exists() && !dest.exists());
}

#[test]
fn test_cli_clear_all_generation_and_wildcard() -> anyhow::Result<()> {
    use std::process::Command;
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let ttfm_home = root.join(".ttfm");
    let files = root.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("a.txt"), "a")?;

    let run = |args: &[&str]| {
        Command::new(ttfm_bin)
            .env("TTFM_HOME", &ttfm_home)
            .args(args)
            .output()
    };
    assert!(run(&["index", files.to_str().unwrap()])?.status.success());
    let cur_info = ttfm::itemfile::load_db_info(&ttfm_home.join("db"))?
        .expect("db/info.toml must exist");
    let cur_hash = cur_info.db_created_hash.clone();

    let villa = root.join("my_villa");
    let cur_gen_dir = villa.join(&cur_hash);
    let old_gen_dir = villa.join("db_11223344");
    std::fs::create_dir_all(cur_gen_dir.join("itemfile"))?;
    std::fs::create_dir_all(old_gen_dir.join("itemfile"))?;
    let fid = ttfm::types::Origin::File.block_lo() + 50;
    let old_slot = old_gen_dir.join(format!("itemfile/{fid}"));
    std::fs::create_dir_all(&old_slot)?;
    std::fs::write(old_slot.join("stale.txt"), "stale")?;
    ttfm::config::Config::register_villa_path(
        &ttfm_home.join("ttfm.toml"),
        &villa,
    )?;

    // 1. Old generation only: preserves DB & current generation
    let out_old = run(&["-y", "clear", "--all", "db_11223344"])?;
    assert!(out_old.status.success());
    assert!(!old_gen_dir.exists());
    assert!(cur_gen_dir.exists());
    assert!(ttfm_home.join("db/info.toml").exists());

    // 2. Wildcard '*' deletes DB and all generations in registered villas
    let another_old = villa.join("db_99887766");
    std::fs::create_dir_all(another_old.join("itemfile"))?;
    let out_all = run(&["-y", "clear", "--all", "*"])?;
    assert!(out_all.status.success());
    assert!(!ttfm_home.join("db").exists());
    assert!(!cur_gen_dir.exists());
    assert!(!another_old.exists());
    assert!(villa.exists());
    Ok(())
}
