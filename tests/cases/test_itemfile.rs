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
            NonEmptyDirChoice, ReplaceChoice, TargetConflict,
        },
        edit, edit_with_prompt, replace, EditResponse, QueryType, WriteOptions,
    },
    indexing::Indexer,
    itemfile::PlannedVilla,
    response::Item,
    tag::TagRegistry,
    types::{ItemId, Label, Origin, TagType},
};

fn run_edit(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    e: &str,
    qt: QueryType,
    opts: WriteOptions,
) -> anyhow::Result<EditResponse> {
    edit(store, registry, q, Some(e), qt, None, opts, &mut Vec::new())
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

fn names(store: &Store, registry: &TagRegistry, q: &str) -> Vec<String> {
    let mut v: Vec<String> = find(store, registry, q)
        .iter()
        .map(|i| i.raw_repr())
        .collect();
    v.sort();
    v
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
    let orig = &find(&store, &registry, "filename:a.txt")[0];
    let id = orig.id;
    let orig_inode = std::fs::metadata(root.join("a.txt")).unwrap().ino();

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
    assert!(expected_path.exists());
    assert_eq!(std::fs::metadata(&expected_path).unwrap().ino(), orig_inode);

    assert!(find(
        &store,
        &registry,
        "itemfile:* & (path:* | filename:* | parentdir:* | extension:* | stem:*)"
    )
    .is_empty());
    assert!(find(&store, &registry, "filename:a.txt").is_empty());
    assert!(find(&store, &registry, "extension:txt").is_empty());
    assert!(find(&store, &registry, "stem:a").is_empty());

    let housed = find(&store, &registry, "itemfile:*");
    assert_eq!(housed.len(), 1);
    assert_eq!(housed[0].id, id);
    assert_eq!(itemfile_path_of(&housed[0]), Some(expected_path));
    assert!(user_names_of(&housed[0]).is_empty());
    assert_eq!(housed[0].raw_repr(), "a.txt");
    assert_eq!(find(&store, &registry, "project:A").len(), 1);
    assert_eq!(names(&store, &registry, "name:a.txt"), ["a.txt"]);
}

#[test]
fn untag_path_preserves_existing_user_defined_name() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "name:custom",
        QueryType::Tag,
    )
    .unwrap();
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    assert!(!root.join("a.txt").exists());
    let housed = &find(&store, &registry, "itemfile:*")[0];
    assert_eq!(user_names_of(housed), vec!["custom"]);
}

#[test]
fn untag_path_partial_hardlink_unlinks_without_housing() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    reindex(&store, &registry, &root);

    let resp = run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        &path_q(&root.join("b.txt")),
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(root.join("a.txt").exists() && !root.join("b.txt").exists());
    assert!(find(&store, &registry, "itemfile:*").is_empty());
    assert_eq!(find(&store, &registry, "filename:a.txt").len(), 1);
}

#[test]
fn untag_path_all_same_name_hardlinks_auto_inherits_name() {
    let (store, registry, _d, root) = setup(&["d1/same.txt"]);
    std::fs::create_dir_all(root.join("d2")).unwrap();
    std::fs::hard_link(root.join("d1/same.txt"), root.join("d2/same.txt"))
        .unwrap();
    reindex(&store, &registry, &root);

    let resp = run_noconfirm(
        &store,
        &registry,
        "filename:same.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!root.join("d1/same.txt").exists());
    assert!(!root.join("d2/same.txt").exists());
    let housed = &find(&store, &registry, "itemfile:*")[0];
    assert!(user_names_of(housed).is_empty());
    assert_eq!(housed.raw_repr(), "same.txt");
    assert!(itemfile_path_of(housed).unwrap().ends_with("same.txt"));
}

#[test]
fn untag_path_all_different_name_hardlinks_handles_name_resolution() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    reindex(&store, &registry, &root);

    // Non-interactive abort leaves files untouched
    assert!(run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .is_err());
    assert!(root.join("a.txt").exists() && root.join("b.txt").exists());

    // Interactive prompt selects candidate name
    let mut prompt = ItemfileMockPrompt {
        replace_answer: Some(ReplaceChoice {
            label: Label::from("b.txt"),
            for_all: false,
        }),
        ..Default::default()
    };
    let resp = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some("path:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert_eq!(prompt.replace_asked, 1);
    assert!(prompt.recorded_summary.unwrap().housed_files == 1);
    assert!(!root.join("a.txt").exists() && !root.join("b.txt").exists());
    let housed = &find(&store, &registry, "itemfile:*")[0];
    assert!(user_names_of(housed).is_empty());
    assert_eq!(housed.raw_repr(), "b.txt");
    assert!(itemfile_path_of(housed).unwrap().ends_with("b.txt"));
}

#[test]
fn untag_path_all_different_name_hardlinks_first_and_preset_name() {
    let (store, registry, _d, root) = setup(&["a.txt", "c.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    std::fs::hard_link(root.join("c.txt"), root.join("d.txt")).unwrap();
    reindex(&store, &registry, &root);

    // --on-conflict first picks sorted first filename ("a.txt")
    run_edit(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
        WriteOptions::noconfirm().on_conflict(ConflictPolicy::First),
    )
    .unwrap();
    let housed_a = &find(&store, &registry, "name:a.txt & itemfile:*")[0];
    assert!(user_names_of(housed_a).is_empty());
    assert_eq!(housed_a.raw_repr(), "a.txt");

    // Preset user name skips prompt
    run_noconfirm(
        &store,
        &registry,
        "filename:c.txt",
        "name:keep",
        QueryType::Tag,
    )
    .unwrap();
    let mut prompt = ItemfileMockPrompt::default();
    edit_with_prompt(
        &store,
        &registry,
        "filename:c.txt",
        Some("path:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.replace_asked, 0);
    let housed_c = &find(&store, &registry, "name:keep & itemfile:*")[0];
    assert_eq!(user_names_of(housed_c), vec!["keep"]);
}

#[test]
fn untag_path_with_symlink_unlinks_symlink_and_houses_target() {
    let (store, registry, _d, root) = setup(&["t/target.txt"]);
    std::os::unix::fs::symlink(
        root.join("t/target.txt"),
        root.join("link.txt"),
    )
    .unwrap();
    reindex(&store, &registry, &root);

    let resp = run_noconfirm(
        &store,
        &registry,
        "filename:target.txt",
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
fn untag_path_on_directory_errors_without_changes() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::create_dir(root.join("empty_dir")).unwrap();
    reindex(&store, &registry, &root);

    assert!(run_noconfirm(
        &store,
        &registry,
        &path_q(&root.join("empty_dir")),
        "path:",
        QueryType::Untag,
    )
    .is_err());
    assert!(root.join("empty_dir").exists());
}

#[test]
fn itemfile_restore_and_attribute_rules() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "memo:hi",
        QueryType::Tag,
    )
    .unwrap();
    let id = find(&store, &registry, "filename:a.txt")[0].id;
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();

    // Partial location edits & itemfile tag addition are rejected
    for bad in [
        "filename:b.txt",
        "parentdir:/tmp",
        "extension:md",
        "stem:b",
        "itemfile:/tmp/x",
    ] {
        assert!(
            run_noconfirm(&store, &registry, "itemfile:*", bad, QueryType::Tag)
                .is_err(),
            "{bad}"
        );
    }

    // mtime edit works on itemfile
    let mtime_resp = run_noconfirm(
        &store,
        &registry,
        "itemfile:*",
        "mtime:2020-01-01",
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(mtime_resp.fs_ops, 1);
    assert_eq!(find(&store, &registry, "itemfile:* & mtime:2020").len(), 1);

    // Restore via tag path:<fullpath>
    let restored = root.join("restored/b.md");
    let restore_resp = run_noconfirm(
        &store,
        &registry,
        "itemfile:*",
        &path_q(&restored),
        QueryType::Tag,
    )
    .unwrap();
    assert_eq!(restore_resp.fs_ops, 1);
    assert!(restored.exists());
    assert!(find(&store, &registry, "itemfile:*").is_empty());

    let found = find(&store, &registry, &path_q(&restored));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, id);
    assert_eq!(
        find(&store, &registry, "filename:b.md & extension:md").len(),
        1
    );
    assert_eq!(find(&store, &registry, "memo:hi").len(), 1);
}

#[test]
fn untag_itemfile_deletes_real_file_and_moves_to_removed_files() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "memo:keep",
        QueryType::Tag,
    )
    .unwrap();
    let id = find(&store, &registry, "filename:a.txt")[0].id;
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let if_path = store.itemfile_dir().join(format!("{}/a.txt", id.as_i64()));
    assert!(if_path.exists());

    let mut prompt = ItemfileMockPrompt::default();
    let resp = edit_with_prompt(
        &store,
        &registry,
        "itemfile:*",
        Some("itemfile:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    let summary = prompt.recorded_summary.unwrap();
    assert_eq!(summary.deleted_files, 1);
    assert!(summary.to_string().contains("files will be deleted"));
    assert!(!if_path.exists());
    assert!(!if_path.parent().unwrap().exists());
    assert!(!root.join("a.txt").exists());
    assert!(find(&store, &registry, "itemfile:*").is_empty());
    let rem = find(&store, &registry, "removed_file:true");
    assert_eq!(rem.len(), 1);
    assert_eq!(rem[0].id, id);
    assert_eq!(find(&store, &registry, "memo:keep").len(), 1);
}

#[test]
fn untag_item_id_deletes_files_itemfiles_and_empty_dirs() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("a_link.txt")).unwrap();
    std::fs::create_dir(root.join("empty")).unwrap();
    reindex(&store, &registry, &root);

    // House b.txt first
    run_noconfirm(
        &store,
        &registry,
        "filename:b.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let b_itemfile =
        itemfile_path_of(&find(&store, &registry, "itemfile:*")[0]).unwrap();

    // Delete a.txt (both links), b.txt (itemfile), and empty dir
    let empty_q = path_q(&root.join("empty"));
    let q = format!("filename:a.txt | itemfile:* | {empty_q}");
    run_noconfirm(&store, &registry, &q, "item_id:", QueryType::Untag).unwrap();
    assert!(!root.join("a.txt").exists());
    assert!(!root.join("a_link.txt").exists());
    assert!(!b_itemfile.exists());
    assert!(!root.join("empty").exists());
    assert!(find(&store, &registry, &q).is_empty());
}

#[test]
fn untag_item_id_on_non_empty_dir_supports_3_choices_and_guards() {
    let (store, registry, _d, root) = setup(&["d/c.txt", "d/sub/e.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:c.txt",
        "memo:x",
        QueryType::Tag,
    )
    .unwrap();

    // Non-interactive aborts
    assert!(run_noconfirm(
        &store,
        &registry,
        &path_q(&root.join("d")),
        "item_id:",
        QueryType::Untag,
    )
    .is_err());
    assert!(root.join("d/c.txt").exists());

    // Unindexed file inside directory aborts even interactively
    std::fs::write(root.join("d/unindexed.txt"), "u").unwrap();
    let mut prompt = ItemfileMockPrompt {
        dir_choice: NonEmptyDirChoice::DeleteAll,
        ..Default::default()
    };
    assert!(edit_with_prompt(
        &store,
        &registry,
        &path_q(&root.join("d")),
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .is_err());
    std::fs::remove_file(root.join("d/unindexed.txt")).unwrap();

    // Choice 2: HouseFilesAndDeleteDir
    let mut house_prompt = ItemfileMockPrompt {
        dir_choice: NonEmptyDirChoice::HouseFilesAndDeleteDir,
        ..Default::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        &path_q(&root.join("d")),
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut house_prompt,
    )
    .unwrap();
    assert!(!root.join("d").exists());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 2);
    assert_eq!(find(&store, &registry, "memo:x").len(), 1);
    assert!(find(&store, &registry, &path_q(&root.join("d"))).is_empty());
}

#[test]
fn untag_item_id_on_non_empty_dir_delete_all_deletes_everything() {
    let (store, registry, _d, root) = setup(&["d/c.txt", "d/sub/e.txt"]);
    let mut prompt = ItemfileMockPrompt {
        dir_choice: NonEmptyDirChoice::DeleteAll,
        ..Default::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        &path_q(&root.join("d")),
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert!(!root.join("d").exists());
    assert!(find(
        &store,
        &registry,
        "itemfile:* | filename:c.txt | filename:e.txt"
    )
    .is_empty());
}

#[test]
fn index_excludes_itemfile_dir_and_clear_rebuild_preserves_item_id() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let files = base.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.txt"), "hello").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "project:X",
        QueryType::Tag,
    )
    .unwrap();
    let orig_id = find(&store, &registry, "filename:a.txt")[0].id;

    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let if_path = store
        .itemfile_dir()
        .join(format!("{}/a.txt", orig_id.as_i64()));
    assert!(if_path.exists());

    // Indexing home directly does not double-index itemfile/ as normal path
    Indexer::new(&store, &registry)
        .run(&[&ttfm_home], None, false)
        .unwrap();
    assert!(
        find(&store, &registry, &format!("path:*{}*", orig_id.as_i64()))
            .is_empty()
    );
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);

    // Clear keeps itemfile, and reindex restores exact same item_id & user_tags
    store.clear_index().unwrap();
    assert!(if_path.exists());
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    let rebuilt = find(&store, &registry, "itemfile:*");
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(rebuilt[0].id, orig_id);
    assert_eq!(find(&store, &registry, "project:X").len(), 1);
    assert!(user_names_of(&rebuilt[0]).is_empty());
    assert_eq!(rebuilt[0].raw_repr(), "a.txt");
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
        "filename:v1.txt",
        Some("path:"),
        QueryType::Untag,
        None,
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
        "filename:v2.txt",
        Some("path:"),
        QueryType::Untag,
        None,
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
    let r1 = replace(
        &store,
        &registry,
        &path_q(&root.join("a.txt")),
        "project:A",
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
    replace(
        &store,
        &registry,
        &path_q(&root.join("b.txt")),
        "name:custom",
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    let b_housed = &find(&store, &registry, "name:custom & itemfile:*")[0];
    assert_eq!(user_names_of(b_housed), vec!["custom"]);

    // 3. replace 'itemfile:* & project:A' path:<full> -> restores file and removes project:A
    let restored_a = root.join("a_restored.txt");
    replace(
        &store,
        &registry,
        "itemfile:* & project:A",
        &path_q(&restored_a),
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(restored_a.exists());
    assert!(find(&store, &registry, "project:A").is_empty());
    assert_eq!(find(&store, &registry, &path_q(&restored_a)).len(), 1);

    // 4. RemoveOnly errors on itemfile
    assert!(replace(
        &store,
        &registry,
        "itemfile:*",
        "project:Z",
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());
    assert!(replace(
        &store,
        &registry,
        "project:X",
        "itemfile:/tmp/foo",
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());

    // 5. Directory cannot be housed by replace
    assert!(replace(
        &store,
        &registry,
        &path_q(&root.join("dir")),
        "project:DirTag",
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());
    assert!(find(&store, &registry, "project:DirTag").is_empty());

    // 6. Hardlink: partial replace unlinks only, all links replace houses
    replace(
        &store,
        &registry,
        &path_q(&root.join("c2.txt")),
        "project:C1",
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
fn untag_specific_itemfile_or_item_id_label_only_deletes_matching_item() {
    let (store, registry, _d, root) =
        setup(&["if1.txt", "if2.txt", "reg1.txt", "reg2.txt"]);
    run_noconfirm(&store, &registry, "filename:if*", "path:", QueryType::Untag)
        .unwrap();

    let if1_item = find(&store, &registry, "name:if1.txt")[0].clone();
    let if1_path = itemfile_path_of(&if1_item).unwrap();
    let if2_path =
        itemfile_path_of(&find(&store, &registry, "name:if2.txt")[0]).unwrap();
    let reg1_id = find(&store, &registry, "filename:reg1.txt")[0].id;

    // C-1: untag '*:*' itemfile:<if1_path> only deletes if1
    let if1_q = format!("itemfile:{}", if1_path.to_string_lossy());
    run_noconfirm(&store, &registry, "*:*", &if1_q, QueryType::Untag).unwrap();
    assert!(!if1_path.exists());
    assert!(if2_path.exists());
    assert!(root.join("reg1.txt").exists());
    assert!(root.join("reg2.txt").exists());

    // C-1: untag '*:*' item_id:"File(n)" only deletes reg1 (both FS and DB)
    let reg1_q = format!("item_id:\"{}\"", reg1_id);
    run_noconfirm(&store, &registry, "*:*", &reg1_q, QueryType::Untag).unwrap();
    assert!(!root.join("reg1.txt").exists());
    assert!(find(&store, &registry, "filename:reg1.txt").is_empty());
    assert!(if2_path.exists());
    assert!(root.join("reg2.txt").exists());
    assert_eq!(find(&store, &registry, "filename:reg2.txt").len(), 1);
}

#[cfg(unix)]
#[test]
fn untag_real_path_when_only_symlink_remains_houses_instead_of_deleting() {
    let (store, registry, _d, root) = setup(&["target.txt"]);
    std::os::unix::fs::symlink(root.join("target.txt"), root.join("link.txt"))
        .unwrap();
    reindex(&store, &registry, &root);

    let orig_id = find(&store, &registry, "filename:target.txt")[0].id;
    let resp = run_noconfirm(
        &store,
        &registry,
        "filename:target.txt",
        &path_q(&root.join("target.txt")),
        QueryType::Untag,
    )
    .unwrap();
    assert_eq!(resp.fs_ops, 1);
    assert!(!root.join("target.txt").exists());
    assert!(root.join("link.txt").symlink_metadata().is_err());

    let housed = find(&store, &registry, "itemfile:*");
    assert_eq!(housed.len(), 1);
    assert_eq!(housed[0].id, orig_id);
    assert!(itemfile_path_of(&housed[0]).unwrap().exists());
}

#[cfg(unix)]
#[test]
fn untag_item_id_non_empty_dir_protects_outside_links_and_external_symlinks() {
    // Part (a): DeleteAll removes links inside dir without touching outside targets
    {
        let (store, registry, _d, root) =
            setup(&["d/in.txt", "outside.txt", "outside_dir/sub.txt"]);
        std::os::unix::fs::symlink(
            root.join("outside.txt"),
            root.join("d/link_to_outside"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root.join("outside_dir"),
            root.join("d/link_to_outside_dir"),
        )
        .unwrap();
        reindex(&store, &registry, &root);

        let mut prompt = ItemfileMockPrompt {
            dir_choice: NonEmptyDirChoice::DeleteAll,
            ..Default::default()
        };
        edit_with_prompt(
            &store,
            &registry,
            &path_q(&root.join("d")),
            Some("item_id:"),
            QueryType::Untag,
            None,
            WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            &mut Vec::new(),
            &mut prompt,
        )
        .unwrap();

        assert!(!root.join("d").exists());
        assert!(root.join("outside.txt").exists());
        assert!(root.join("outside_dir/sub.txt").exists());
        assert_eq!(find(&store, &registry, "filename:outside.txt").len(), 1);
        assert_eq!(find(&store, &registry, "filename:sub.txt").len(), 1);
    }

    // Part (b): HouseFilesAndDeleteDir houses file with external symlink
    {
        let (store, registry, _d, root) =
            setup(&["d/in.txt", "outside.txt", "outside_dir/sub.txt"]);
        std::os::unix::fs::symlink(
            root.join("outside.txt"),
            root.join("d/link_to_outside"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root.join("outside_dir"),
            root.join("d/link_to_outside_dir"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root.join("d/in.txt"),
            root.join("ext_link"),
        )
        .unwrap();
        reindex(&store, &registry, &root);

        let in_id = find(&store, &registry, "filename:in.txt")[0].id;
        let mut prompt = ItemfileMockPrompt {
            dir_choice: NonEmptyDirChoice::HouseFilesAndDeleteDir,
            ..Default::default()
        };
        edit_with_prompt(
            &store,
            &registry,
            &path_q(&root.join("d")),
            Some("item_id:"),
            QueryType::Untag,
            None,
            WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            &mut Vec::new(),
            &mut prompt,
        )
        .unwrap();

        assert!(!root.join("d").exists());
        assert!(root.join("outside.txt").exists());
        assert!(root.join("outside_dir/sub.txt").exists());
        assert_eq!(find(&store, &registry, "filename:outside.txt").len(), 1);
        assert_eq!(find(&store, &registry, "filename:sub.txt").len(), 1);

        let housed = find(&store, &registry, "itemfile:*");
        assert_eq!(housed.len(), 1);
        assert_eq!(housed[0].id, in_id);
        assert!(itemfile_path_of(&housed[0]).unwrap().exists());
    }
}

#[test]
fn untag_item_id_on_nested_dirs_asks_once_and_houses_cleanly() {
    let (store, registry, _d, root) = setup(&["d/sub/a.txt"]);
    let mut prompt = ItemfileMockPrompt {
        dir_choice: NonEmptyDirChoice::HouseFilesAndDeleteDir,
        ..Default::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        "is_dir:true",
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();

    assert_eq!(prompt.dir_asked, 1);
    assert!(!root.join("d").exists());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
}

#[test]
fn untag_combined_itemfile_and_path_processes_regular_files_too() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:b.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();
    let b_if =
        itemfile_path_of(&find(&store, &registry, "name:b.txt")[0]).unwrap();
    assert!(b_if.exists());

    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt | itemfile:*",
        "itemfile: path:",
        QueryType::Untag,
    )
    .unwrap();
    assert!(!b_if.exists());
    assert!(!root.join("a.txt").exists());
    let housed = find(&store, &registry, "itemfile:*");
    assert_eq!(housed.len(), 1);
    assert!(user_names_of(&housed[0]).is_empty());
    assert_eq!(housed[0].raw_repr(), "a.txt");
}

#[test]
fn tag_path_rejects_relative_itemfile_restore_and_managed_directories() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    run_noconfirm(
        &store,
        &registry,
        "filename:a.txt",
        "path:",
        QueryType::Untag,
    )
    .unwrap();

    // H-3: relative path on itemfile restore is rejected
    assert!(run_noconfirm(
        &store,
        &registry,
        "itemfile:*",
        "path:rel.txt",
        QueryType::Tag,
    )
    .is_err());

    // H-9: managed directories are rejected for both restore and regular move
    let bad_if = store.itemfile_dir().join("999/a.txt");
    let bad_db = store.db_dir.join("x.txt");
    let bad_villa = root.join(store.villa_dir_name()).join("x.txt");
    for dest in [&bad_if, &bad_db, &bad_villa] {
        assert!(
            run_noconfirm(
                &store,
                &registry,
                "itemfile:*",
                &path_q(dest),
                QueryType::Tag,
            )
            .is_err(),
            "{dest:?}"
        );
        assert!(
            run_noconfirm(
                &store,
                &registry,
                "filename:b.txt",
                &path_q(dest),
                QueryType::Tag,
            )
            .is_err(),
            "{dest:?}"
        );
    }
    assert!(root.join("b.txt").exists());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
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
fn house_files_and_delete_dir_keeps_dir_when_child_is_skipped() {
    let (store, registry, _d, root) = setup(&["d/a.txt"]);
    std::fs::hard_link(root.join("d/a.txt"), root.join("d/b.txt")).unwrap();
    reindex(&store, &registry, &root);

    let mut prompt = ItemfileMockPrompt {
        dir_choice: NonEmptyDirChoice::HouseFilesAndDeleteDir,
        ..Default::default()
    };
    let resp = edit_with_prompt(
        &store,
        &registry,
        &path_q(&root.join("d")),
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive()
            .on_confirm(ConfirmMode::Always)
            .on_conflict(ConflictPolicy::Skip),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert!(resp.has_skipped);
    assert!(root.join("d").exists());
    assert!(root.join("d/a.txt").exists());
    assert!(find(&store, &registry, "itemfile:*").is_empty());
}

#[test]
fn custom_villa_is_excluded_from_scan_and_unnamed_itemfile_displays_path() {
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
}

#[test]
fn test_move_directory_containing_registered_villa_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let files = base.join("files");
    let src_dir = files.join("parent");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("note.txt"), "hello").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    let villa = src_dir.join(store.villa_dir_name());
    let db_hash = store.db_created_hash().unwrap();
    std::fs::create_dir_all(villa.join(&db_hash).join("itemfile")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    ttfm::config::Config::register_villa_path(&store.config_path(), &villa)
        .unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    let dest_dir = files.join("moved_parent");
    let res = run_noconfirm(
        &store,
        &registry,
        &path_q(&src_dir),
        &format!("path:{}", dest_dir.display()),
        QueryType::Tag,
    );
    assert!(res.is_err());
    assert!(src_dir.exists());
    assert!(villa.exists());
    assert!(!dest_dir.exists());
}

#[cfg(unix)]
#[test]
fn test_index_skips_unreadable_villa_and_keeps_its_itemfiles() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() == 0 } {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let villa = base.join("custom_villa");
    ttfm::config::Config::register_villa_path(
        &ttfm_home.join("ttfm.toml"),
        &villa,
    )
    .unwrap();

    let files = base.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.txt"), "hello").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    let db_hash = store.db_created_hash().unwrap();
    let villa_if = villa.join(&db_hash).join("itemfile");
    std::fs::create_dir_all(&villa_if).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    let orig_id = find(&store, &registry, "filename:a.txt")[0].id;
    let slot = villa_if.join(orig_id.as_i64().to_string());
    std::fs::create_dir_all(&slot).unwrap();
    let itemfile_path = slot.join("a.txt");
    std::fs::rename(files.join("a.txt"), &itemfile_path).unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);

    std::fs::set_permissions(&villa_if, std::fs::Permissions::from_mode(0o000))
        .unwrap();
    let res = Indexer::new(&store, &registry).run(&[&files], None, false);
    std::fs::set_permissions(&villa_if, std::fs::Permissions::from_mode(0o755))
        .unwrap();

    assert!(res.is_ok());
    assert_eq!(find(&store, &registry, "itemfile:*").len(), 1);
}

#[cfg(unix)]
#[test]
fn test_cancel_untag_item_id_does_not_modify_parent_dir_mtime() {
    let (store, registry, _d, root) = setup(&["d/a.txt"]);
    let parent = root.join("d");
    let fixed = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    filetime::set_file_mtime(&parent, fixed).unwrap();
    let before = std::fs::metadata(&parent).unwrap().modified().unwrap();

    let mut prompt = ItemfileMockPrompt {
        answer: false,
        ..Default::default()
    };
    let resp = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(resp, EditResponse::default());
    let after = std::fs::metadata(&parent).unwrap().modified().unwrap();
    assert_eq!(after, before);
    assert!(parent.join("a.txt").exists());
}

#[test]
fn test_policy_flags_do_not_bypass_final_confirmation_on_delete() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let mut prompt = ItemfileMockPrompt {
        answer: false,
        ..Default::default()
    };
    let resp = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some("item_id:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_conflict(ConflictPolicy::Serial),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(resp, EditResponse::default());
    assert!(prompt.recorded_summary.is_some());
    assert!(root.join("a.txt").exists());
}

#[test]
fn test_stale_generation_villa_is_isolated_from_current_db() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let files = base.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("live.txt"), "live").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();

    let villa = base.join(store.villa_dir_name());
    let stale_if = villa.join("db_00000001/itemfile");
    std::fs::create_dir_all(&stale_if).unwrap();
    let stale_id = ttfm::types::Origin::File.block_lo();
    let stale_slot = stale_if.join(stale_id.to_string());
    std::fs::create_dir_all(&stale_slot).unwrap();
    std::fs::write(stale_slot.join("old.txt"), "old").unwrap();
    ttfm::config::Config::register_villa_path(&store.config_path(), &villa)
        .unwrap();

    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    assert!(find(&store, &registry, "itemfile:*").is_empty());
    assert_eq!(find(&store, &registry, "filename:live.txt").len(), 1);
}

#[test]
fn test_other_home_villa_is_not_excluded_from_normal_scan() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ttfm_home = base.join(".ttfm");
    let files = base.join("files");
    let other_villa_dir =
        files.join(".ttfm_villa_deadbeef/db_abcdef01/itemfile");
    std::fs::create_dir_all(other_villa_dir.join("123")).unwrap();
    std::fs::write(other_villa_dir.join("123/other.txt"), "other").unwrap();

    let registry = TagRegistry::with_standard();
    let store = Store::open(ttfm_home.join("db")).unwrap();
    let my_villa_dir = files
        .join(store.villa_dir_name())
        .join("db_11111111/itemfile");
    std::fs::create_dir_all(my_villa_dir.join("456")).unwrap();
    std::fs::write(my_villa_dir.join("456/mine.txt"), "mine").unwrap();

    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&files], None, false)
        .unwrap();

    assert_eq!(find(&store, &registry, "filename:other.txt").len(), 1);
    assert!(find(&store, &registry, "filename:mine.txt").is_empty());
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
    run_noconfirm(
        &store,
        &registry,
        "name:a.txt",
        &path_q(&b_md),
        QueryType::Tag,
    )
    .unwrap();
    assert!(!slot_a.exists());
    let restored_a = &find(&store, &registry, "name:b.md")[0];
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

    // Clear and re-index preserves r.txt's Origin::File name from <id>/r.txt
    store.clear_index().unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run(&[&root], None, false)
        .unwrap();
    let rebuilt_r = &find(&store, &registry, "name:r.txt")[0];
    assert_eq!(rebuilt_r.id, id_r);
    assert!(user_names_of(rebuilt_r).is_empty());
    assert_eq!(rebuilt_r.raw_repr(), "r.txt");
}
