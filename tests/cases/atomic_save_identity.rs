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

use crate::cases::{btime_supported, change_recorded_device, find, path_q};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::{tempdir_in, TempDir};
use ttfm::{
    config::ConfirmMode,
    db::{Store, TargetTable},
    edit::{edit, edit_with_io, EditOp, WriteOptions},
    indexing::Indexer,
    tag::TagRegistry,
    types::ItemId,
};

fn ext4_base_dir() -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp_id_tests");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup_ext4(
    files: &[(&str, &str)],
) -> (Store, TagRegistry, TempDir, PathBuf) {
    let dir = tempdir_in(ext4_base_dir()).unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    for (name, body) in files {
        let p = root.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }
    let registry = TagRegistry::with_standard();
    let store = Store::open(base.join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    (store, registry, dir, root)
}

fn run_index(store: &Store, registry: &TagRegistry, roots: &[&Path]) {
    Indexer::new(store, registry)
        .run(roots, None, false)
        .unwrap();
}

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

fn untag(store: &Store, registry: &TagRegistry, q: &str, e: &str) {
    edit(
        store,
        registry,
        EditOp::Untag {
            search_query: q,
            tag_query: e,
            tag_condition: None,
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
}

fn atomic_replace(path: &Path, body: &str) {
    let tmp = path.with_extension("atomic.tmp");
    std::fs::write(&tmp, body).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn item_id_of(store: &Store, registry: &TagRegistry, path: &Path) -> ItemId {
    let items = find(store, registry, &path_q(path));
    assert_eq!(items.len(), 1, "expected 1 item for {}", path.display());
    items[0].id
}

fn has_tagged_ids(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
    expected: &[ItemId],
) -> bool {
    let mut got: Vec<ItemId> = find(store, registry, query)
        .into_iter()
        .map(|i| i.id)
        .collect();
    let mut want = expected.to_vec();
    got.sort_by_key(|id| id.as_i64());
    want.sort_by_key(|id| id.as_i64());
    got == want
}

fn ttfm_cmd(db_dir: &Path) -> Command {
    let home = db_dir.parent().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ttfm"));
    cmd.env("TTFM_HOME", home);
    cmd
}

#[test]
fn atomic_save_single_file_keeps_item_id_and_tags() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "alpha")]);
    let a = root.join("a.txt");
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:keep");

    atomic_replace(&a, "alpha updated with more bytes");
    run_index(&store, &registry, &[&root]);

    let after_id = item_id_of(&store, &registry, &a);
    assert_eq!(after_id, orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:keep", &[orig_id]));
    assert!(find(&store, &registry, "removed_file:true").is_empty());
}

#[test]
fn atomic_save_multiple_files_no_tag_swap_on_inode_reuse() {
    let (store, registry, _d, root) =
        setup_ext4(&[("a.txt", "a"), ("b.txt", "bb"), ("c.txt", "ccc")]);
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let c = root.join("c.txt");
    run_index(&store, &registry, &[&root]);
    let id_a = item_id_of(&store, &registry, &a);
    let id_b = item_id_of(&store, &registry, &b);
    let id_c = item_id_of(&store, &registry, &c);
    tag(&store, &registry, &path_q(&a), "p:a");
    tag(&store, &registry, &path_q(&b), "p:b");
    tag(&store, &registry, &path_q(&c), "p:c");

    // 連続で置換保存し ext4 での inode 再利用を誘発する
    atomic_replace(&a, "a edited longer");
    atomic_replace(&b, "bb edited longer");
    atomic_replace(&c, "ccc edited longer");
    run_index(&store, &registry, &[&root]);

    assert_eq!(item_id_of(&store, &registry, &a), id_a);
    assert_eq!(item_id_of(&store, &registry, &b), id_b);
    assert_eq!(item_id_of(&store, &registry, &c), id_c);
    assert!(has_tagged_ids(&store, &registry, "p:a", &[id_a]));
    assert!(has_tagged_ids(&store, &registry, "p:b", &[id_b]));
    assert!(has_tagged_ids(&store, &registry, "p:c", &[id_c]));
    assert!(find(&store, &registry, "removed_file:true").is_empty());
}

#[test]
fn delete_and_create_unrelated_file_does_not_inherit_tags() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "old")]);
    let a = root.join("a.txt");
    if !btime_supported(&a) {
        return;
    }
    run_index(&store, &registry, &[&root]);
    let id_a = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:old");

    std::fs::remove_file(&a).unwrap();
    let c = root.join("c.txt");
    std::fs::write(&c, "unrelated brand new file").unwrap();
    run_index(&store, &registry, &[&root]);

    let id_c = item_id_of(&store, &registry, &c);
    assert_ne!(id_c, id_a);
    assert!(has_tagged_ids(&store, &registry, "p:old", &[id_a]));
    assert_eq!(find(&store, &registry, "removed_file:true").len(), 1);
}

#[test]
fn rename_and_create_same_name_follows_renamed_file() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "original")]);
    let a = root.join("a.txt");
    let a_old = root.join("a_old.txt");
    run_index(&store, &registry, &[&root]);
    let id_a = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:orig");

    std::fs::rename(&a, &a_old).unwrap();
    std::fs::write(&a, "fresh new file").unwrap();
    run_index(&store, &registry, &[&root]);

    assert_eq!(item_id_of(&store, &registry, &a_old), id_a);
    assert_ne!(item_id_of(&store, &registry, &a), id_a);
    assert!(has_tagged_ids(&store, &registry, "p:orig", &[id_a]));
}

#[test]
fn swap_two_filenames_keeps_tags_on_real_files() {
    let (store, registry, _d, root) =
        setup_ext4(&[("a.txt", "body_a"), ("b.txt", "body_bb")]);
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let tmp = root.join("swap.tmp");
    run_index(&store, &registry, &[&root]);
    let id_a = item_id_of(&store, &registry, &a);
    let id_b = item_id_of(&store, &registry, &b);
    tag(&store, &registry, &path_q(&a), "p:a");
    tag(&store, &registry, &path_q(&b), "p:b");

    std::fs::rename(&a, &tmp).unwrap();
    std::fs::rename(&b, &a).unwrap();
    std::fs::rename(&tmp, &b).unwrap();
    run_index(&store, &registry, &[&root]);

    assert_eq!(item_id_of(&store, &registry, &b), id_a);
    assert_eq!(item_id_of(&store, &registry, &a), id_b);
}

#[test]
fn replace_file_with_dir_does_not_inherit_tags() {
    let (store, registry, _d, root) = setup_ext4(&[("entry", "file body")]);
    let entry = root.join("entry");
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &entry);
    tag(&store, &registry, &path_q(&entry), "p:file");

    std::fs::remove_file(&entry).unwrap();
    std::fs::create_dir(&entry).unwrap();
    run_index(&store, &registry, &[&root]);

    let after_id = item_id_of(&store, &registry, &entry);
    assert_ne!(after_id, orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:file", &[orig_id]));
    assert_eq!(find(&store, &registry, "removed_file:true").len(), 1);
}

#[test]
fn hardlink_one_side_atomic_replace_keeps_tag_on_surviving_link() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "shared")]);
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    std::fs::hard_link(&a, &b).unwrap();
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    assert_eq!(item_id_of(&store, &registry, &b), orig_id);
    tag(&store, &registry, &path_q(&a), "p:hl");

    atomic_replace(&a, "a replaced independently");
    run_index(&store, &registry, &[&root]);

    assert_eq!(item_id_of(&store, &registry, &b), orig_id);
    assert_ne!(item_id_of(&store, &registry, &a), orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:hl", &[orig_id]));
}

#[cfg(unix)]
#[test]
fn symlink_target_atomic_save_keeps_item_and_tags_on_both() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "target")]);
    let a = root.join("a.txt");
    let link = root.join("link.txt");
    std::os::unix::fs::symlink(&a, &link).unwrap();
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    assert_eq!(item_id_of(&store, &registry, &link), orig_id);
    tag(&store, &registry, &path_q(&a), "p:sym");

    atomic_replace(&a, "target updated longer");
    run_index(&store, &registry, &[&root]);

    assert_eq!(item_id_of(&store, &registry, &a), orig_id);
    assert_eq!(item_id_of(&store, &registry, &link), orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:sym", &[orig_id]));
    assert!(find(&store, &registry, "removed_file:true").is_empty());
}

#[test]
fn moved_outside_and_renamed_rediscovers_by_inode_and_btime() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "move me")]);
    let a = root.join("a.txt");
    if !btime_supported(&a) {
        return;
    }
    let outside = root.parent().unwrap().join("outside");
    std::fs::create_dir_all(outside.join(".git")).unwrap();
    let moved = outside.join("renamed.txt");

    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:moved");

    std::fs::rename(&a, &moved).unwrap();
    run_index(&store, &registry, &[&root]);
    assert_eq!(find(&store, &registry, "removed_file:true").len(), 1);

    run_index(&store, &registry, &[&outside]);
    assert_eq!(item_id_of(&store, &registry, &moved), orig_id);
    assert!(find(&store, &registry, "removed_file:true").is_empty());
    assert!(has_tagged_ids(&store, &registry, "p:moved", &[orig_id]));
}

#[test]
fn renamed_files_keep_their_items_after_the_device_number_changed() {
    let (store, registry, _d, root) =
        setup_ext4(&[("a.txt", "a"), ("d/b.txt", "b"), ("c.txt", "c")]);
    let p = |name: &str| root.join(name);
    if !btime_supported(&p("a.txt")) {
        return;
    }
    run_index(&store, &registry, &[&root]);
    let names = ["a.txt", "d/b.txt", "c.txt"];
    let ids = names.map(|name| {
        tag(&store, &registry, &path_q(&p(name)), "p:kept");
        item_id_of(&store, &registry, &p(name))
    });
    change_recorded_device(&store);

    std::fs::rename(p("a.txt"), p("a2.txt")).unwrap();
    std::fs::write(p("a.txt"), "another file").unwrap();
    std::fs::rename(p("d"), p("e")).unwrap();
    atomic_replace(&p("c.txt"), "saved");
    run_index(&store, &registry, &[&root]);
    for (name, id) in ["a2.txt", "e/b.txt", "c.txt"].into_iter().zip(ids) {
        assert_eq!(item_id_of(&store, &registry, &p(name)), id, "{name}");
    }
    assert!(has_tagged_ids(&store, &registry, "p:kept", &ids));
    assert!(find(&store, &registry, "removed_file:true").is_empty());
}

#[test]
fn removed_file_does_not_rebind_by_same_path_recreation() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "gone")]);
    let a = root.join("a.txt");
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:gone");

    std::fs::remove_file(&a).unwrap();
    run_index(&store, &registry, &[&root]);
    assert_eq!(find(&store, &registry, "removed_file:true").len(), 1);

    std::fs::write(&a, "new file after removed index").unwrap();
    run_index(&store, &registry, &[&root]);
    assert_ne!(item_id_of(&store, &registry, &a), orig_id);
    assert_eq!(find(&store, &registry, "removed_file:true").len(), 1);
}

#[test]
fn itemfile_atomic_save_inode_reuse_does_not_collide_with_regular_file() {
    let (store, registry, _d, root) = setup_ext4(&[("src.txt", "initial")]);
    let src = root.join("src.txt");
    if !btime_supported(&src) {
        return;
    }
    run_index(&store, &registry, &[&root]);
    let if_id = item_id_of(&store, &registry, &src);
    tag(&store, &registry, &path_q(&src), "p:itemfile");
    untag(&store, &registry, &path_q(&src), "path:");

    let if_items = find(&store, &registry, &format!("item_id:{if_id}"));
    let if_path = if_items[0]
        .tags
        .entries
        .iter()
        .find(|e| e.typed_tag.tag_type().as_str() == "itemfile")
        .unwrap()
        .typed_tag
        .value()
        .as_display_name();
    atomic_replace(Path::new(&if_path), "itemfile edited body");
    let regular = root.join("regular.txt");
    std::fs::write(&regular, "brand new regular file").unwrap();
    run_index(&store, &registry, &[&root]);

    let reg_id = item_id_of(&store, &registry, &regular);
    assert_ne!(reg_id, if_id);
    assert!(has_tagged_ids(&store, &registry, "p:itemfile", &[if_id]));
}

#[test]
fn relocate_after_atomic_save_shows_notice_and_rebinds_on_confirm() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "before")]);
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:reloc");

    // index せずに置き換え保存
    atomic_replace(&a, "after atomic save longer");

    // 1. N でキャンセル時は注意書きが出て DB・FS 無変更
    let mut out_no = Vec::new();
    let mut in_no = Cursor::new("n\n");
    let opts = WriteOptions::default().on_confirm(ConfirmMode::Always);
    let res_no = edit_with_io(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &path_q(&a),
            edit_query: Some("filename:b.txt"),
        },
        opts.clone(),
        &mut Vec::new(),
        &mut in_no,
        &mut out_no,
    )
    .unwrap();
    assert_eq!(res_no.fs_ops, 0);
    let out_no_str = String::from_utf8_lossy(&out_no);
    assert!(
        out_no_str.contains("replaced"),
        "expected replacement notice in confirm output, got:\n{out_no_str}"
    );
    assert!(a.exists());
    assert!(!b.exists());

    // 2. y で承認時は移動後に rebind + 再 index でタグ維持
    let mut out_yes = Vec::new();
    let mut in_yes = Cursor::new("y\n");
    edit_with_io(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &path_q(&a),
            edit_query: Some("filename:b.txt"),
        },
        opts,
        &mut Vec::new(),
        &mut in_yes,
        &mut out_yes,
    )
    .unwrap();
    assert!(!a.exists());
    assert!(b.exists());
    assert_eq!(item_id_of(&store, &registry, &b), orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:reloc", &[orig_id]));
    assert!(find(&store, &registry, "removed_file:true").is_empty());

    // 3. -y (ConfirmMode::Never) でもプロンプト無しで rebind 完了
    let c = root.join("c.txt");
    atomic_replace(&b, "replaced again for yes mode");
    edit(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &path_q(&b),
            edit_query: Some("filename:c.txt"),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!b.exists());
    assert!(c.exists());
    assert_eq!(item_id_of(&store, &registry, &c), orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:reloc", &[orig_id]));
}

#[test]
fn itemfile_restore_after_atomic_save_shows_notice_and_rebinds() {
    let (store, registry, _d, root) = setup_ext4(&[("note.txt", "v1")]);
    let orig = root.join("note.txt");
    let restored = root.join("restored.txt");
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &orig);
    tag(&store, &registry, &path_q(&orig), "p:restore");
    untag(&store, &registry, &path_q(&orig), "path:");

    let if_items = find(&store, &registry, &format!("item_id:{orig_id}"));
    let if_path = if_items[0]
        .tags
        .entries
        .iter()
        .find(|e| e.typed_tag.tag_type().as_str() == "itemfile")
        .unwrap()
        .typed_tag
        .value()
        .as_display_name();
    atomic_replace(Path::new(&if_path), "v2 atomic saved in itemfile");

    let mut out = Vec::new();
    let mut input = Cursor::new("y\n");
    edit_with_io(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &format!("item_id:{orig_id}"),
            edit_query: Some(&format!("path:{}", restored.to_string_lossy())),
        },
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut input,
        &mut out,
    )
    .unwrap();
    let out_str = String::from_utf8_lossy(&out);
    assert!(out_str.contains("replaced"), "got:\n{out_str}");
    assert!(restored.exists());
    assert_eq!(item_id_of(&store, &registry, &restored), orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:restore", &[orig_id]));
}

#[test]
fn relocate_hardlink_with_one_side_replaced_does_not_corrupt_other_link() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "shared")]);
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let a_moved = root.join("a_moved.txt");
    std::fs::hard_link(&a, &b).unwrap();
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:hl");

    atomic_replace(&a, "a replaced independently");

    // ハードリンク a.txt だけ移動しても、rebind されず b.txt に旧タグが残る
    let mut in_buf = Cursor::new("1\ny\n");
    let mut out_buf = Vec::new();
    let _ = edit_with_io(
        &store,
        &registry,
        EditOp::Tag {
            search_query: &path_q(&a),
            edit_query: Some(&format!("path:{}", a_moved.to_string_lossy())),
        },
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut in_buf,
        &mut out_buf,
    )
    .unwrap();

    assert_eq!(item_id_of(&store, &registry, &b), orig_id);
    assert_ne!(item_id_of(&store, &registry, &a_moved), orig_id);
    assert!(has_tagged_ids(&store, &registry, "p:hl", &[orig_id]));
    let out_str = String::from_utf8_lossy(&out_buf);
    assert!(
        out_str.contains("replaced"),
        "expected replacement notice for hardlink move, got:\n{out_str}"
    );
}

#[test]
fn untag_path_does_not_delete_replaced_former_hardlink() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "shared")]);
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    std::fs::hard_link(&a, &b).unwrap();
    run_index(&store, &registry, &[&root]);
    let orig_id = item_id_of(&store, &registry, &a);
    tag(&store, &registry, &path_q(&a), "p:hl");

    // 片側が外部で別実体へ置き換わっている
    atomic_replace(&b, "independent file content");

    // 全パス収容 (classify_paths_for_housing 経路) で別実体を削除しないこと
    let res = edit(
        &store,
        &registry,
        EditOp::Untag {
            search_query: &format!("item_id:{orig_id}"),
            tag_query: "path:",
            tag_condition: None,
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    );
    assert!(
        res.is_err(),
        "housing item with replaced former hardlink must fail safely"
    );
    assert!(a.exists(), "a.txt must survive");
    assert!(b.exists(), "b.txt must survive");

    // 片側のみ unlink (remaining_reals 経路) も拒否すること
    let res_one = edit(
        &store,
        &registry,
        EditOp::Untag {
            search_query: &path_q(&a),
            tag_query: &path_q(&a),
            tag_condition: None,
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    );
    assert!(
        res_one.is_err(),
        "unlinking a.txt when remaining b.txt was replaced must fail safely"
    );
    assert!(a.exists(), "a.txt must survive");
    assert!(b.exists(), "b.txt must survive");
}

#[test]
fn untag_item_id_shows_notice_when_file_replaced_externally() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "orig")]);
    let a = root.join("a.txt");
    run_index(&store, &registry, &[&root]);
    atomic_replace(&a, "replaced externally");

    let mut out_buf = Vec::new();
    let mut in_buf = Cursor::new("n\n");
    let res = edit_with_io(
        &store,
        &registry,
        EditOp::Untag {
            search_query: &path_q(&a),
            tag_query: "item_id:",
            tag_condition: None,
        },
        WriteOptions::default().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut in_buf,
        &mut out_buf,
    )
    .unwrap();
    assert_eq!(res.deleted_files, 0);
    assert!(a.exists());
    let out_str = String::from_utf8_lossy(&out_buf);
    assert!(
        out_str.contains("replaced"),
        "expected replacement notice on untag item_id:, got:\n{out_str}"
    );
}

#[test]
fn migrates_legacy_db_without_btime_column_and_backfills_on_index() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "legacy")]);
    let a = root.join("a.txt");
    if !btime_supported(&a) {
        return;
    }
    run_index(&store, &registry, &[&root]);

    // file_references.parquet と removed_files.parquet から btime 列を除去
    let fr = store.path_for_target(TargetTable::FileReferences);
    let rf = store.path_for_target(TargetTable::RemovedFiles);
    for p in [&fr, &rf] {
        let tmp = p.with_extension("legacy.tmp");
        let sql = format!(
            "COPY (SELECT * EXCLUDE (btime) FROM read_parquet('{}')) \
             TO '{}' (FORMAT PARQUET)",
            p.to_string_lossy(),
            tmp.to_string_lossy()
        );
        store.conn.execute(&sql, []).unwrap();
        std::fs::rename(&tmp, p).unwrap();
    }

    // 旧 DB では locations.scan_hash も file_id/btime を含まない旧値だった
    let locs = store.path_for_target(TargetTable::Locations);
    let locs_tmp = locs.with_extension("legacy.tmp");
    let locs_sql = format!(
        "COPY (SELECT * REPLACE (0::BIGINT AS scan_hash) \
         FROM read_parquet('{}')) TO '{}' (FORMAT PARQUET)",
        locs.to_string_lossy(),
        locs_tmp.to_string_lossy()
    );
    store.conn.execute(&locs_sql, []).unwrap();
    std::fs::rename(&locs_tmp, &locs).unwrap();

    let store2 = Store::open(&store.db_dir).unwrap();
    Indexer::new(&store2, &registry)
        .initialize_tables()
        .unwrap();
    run_index(&store2, &registry, &[&root]);

    let btime_nulls: i64 = store2
        .conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM read_parquet('{}') \
                 WHERE btime IS NULL",
                fr.to_string_lossy()
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(btime_nulls, 0);

    let rf_has_btime: i64 = store2
        .conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM \
                 (DESCRIBE SELECT * FROM read_parquet('{}')) \
                 WHERE column_name = 'btime'",
                rf.to_string_lossy()
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rf_has_btime, 1);
}

#[test]
fn cli_index_reports_removed_tagged_and_path_inherited_counts() {
    let (store, registry, _d, root) = setup_ext4(&[("a.txt", "one")]);
    let a = root.join("a.txt");
    let out0 = ttfm_cmd(&store.db_dir)
        .args(["index", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out0.status.success());
    let s0 = String::from_utf8_lossy(&out0.stdout);
    assert!(s0.contains("Done! Successfully indexed"));
    assert!(!s0.contains("removed_files"));
    assert!(!s0.contains("inherited"));

    tag(&store, &registry, &path_q(&a), "p:notify");
    atomic_replace(&a, "one updated longer");
    let out1 = ttfm_cmd(&store.db_dir)
        .args(["index", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out1.status.success());
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        s1.contains("Notice: 1 item(s) inherited by matching path."),
        "expected path inheritance notice, got:\n{s1}"
    );

    std::fs::remove_file(&a).unwrap();
    let out2 = ttfm_cmd(&store.db_dir)
        .args(["index", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        s2.contains("Notice: 1 tagged item(s) moved to removed_files."),
        "expected removed tagged notice, got:\n{s2}"
    );
}

#[cfg(unix)]
#[test]
fn files_that_cannot_be_inspected_have_no_file_id_and_keep_their_tags() {
    let replace_with_loop = |path: &Path| {
        let tmp = path.with_extension("loop.tmp");
        std::os::unix::fs::symlink(path, &tmp).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    };
    let (store, registry, _d, root) =
        setup_ext4(&[("a.txt", "a"), ("b.txt", "bb")]);
    let [a, b, c, d, e] = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]
        .map(|name| root.join(name));
    run_index(&store, &registry, &[&root]);
    tag(&store, &registry, &path_q(&a), "p:a");
    tag(&store, &registry, &path_q(&b), "p:b");
    let ids = [&a, &b].map(|p| item_id_of(&store, &registry, p));

    for path in [&a, &b, &c, &d] {
        replace_with_loop(path);
    }
    for _ in 0..2 {
        run_index(&store, &registry, &[&root]);
        assert_eq!([&a, &b].map(|p| item_id_of(&store, &registry, p)), ids);
        assert!(has_tagged_ids(&store, &registry, "p:a", &ids[..1]));
        assert!(has_tagged_ids(&store, &registry, "p:b", &ids[1..]));
        assert_ne!(
            item_id_of(&store, &registry, &c),
            item_id_of(&store, &registry, &d)
        );
        assert_eq!(find(&store, &registry, "size:-1").len(), 4);
        assert!(find(&store, &registry, "size:-1 & file_id:*").is_empty());
    }

    atomic_replace(&a, "readable again");
    atomic_replace(&b, "readable again too");
    tag(&store, &registry, &path_q(&b), "filename:e.txt");
    run_index(&store, &registry, &[&root]);
    assert_eq!([&a, &e].map(|p| item_id_of(&store, &registry, p)), ids);
    assert!(has_tagged_ids(&store, &registry, "p:a", &ids[..1]));
    assert!(has_tagged_ids(&store, &registry, "p:b", &ids[1..]));
    assert_eq!(find(&store, &registry, "(p:a | p:b) & file_id:*").len(), 2);
}

#[cfg(unix)]
#[test]
fn tags_of_a_removed_file_without_file_id_do_not_move_to_another_file() {
    let (store, registry, _d, root) = setup_ext4(&[]);
    let [removed, other] = ["d/a.txt", "e/a.txt"].map(|name| root.join(name));
    for path in [&removed, &other] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    std::os::unix::fs::symlink(&removed, &removed).unwrap();
    run_index(&store, &registry, &[&root]);
    tag(&store, &registry, &path_q(&removed), "p:x");

    std::fs::remove_file(&removed).unwrap();
    run_index(&store, &registry, &[&root]);
    std::os::unix::fs::symlink(&other, &other).unwrap();
    run_index(&store, &registry, &[&root]);

    let other_id = item_id_of(&store, &registry, &other);
    assert!(find(&store, &registry, "p:x")
        .iter()
        .all(|item| item.id != other_id));
}
