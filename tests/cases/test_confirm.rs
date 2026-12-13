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

use crate::cases::{find, path_q, reindex, setup};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use ttfm::{
    config::{ConfirmMode, ConflictPolicy, HardlinkPolicy, SkipScope},
    db::Store,
    edit::{
        confirm::{
            ConfirmPrompt, ConfirmSummary, ConflictChoice, HardlinkChoice,
            NonEmptyDirChoice, ReplaceChoice, TargetConflict,
        },
        edit, edit_with_io, edit_with_prompt, replace_with_prompt,
        EditResponse, QueryType, WriteOptions,
    },
    itemfile::PlannedVilla,
    tag::TagRegistry,
    types::{ItemId, Label, TagType},
};

fn tag_item(
    store: &Store,
    registry: &TagRegistry,
    search_q: &str,
    edit_q: &str,
) {
    edit(
        store,
        registry,
        search_q,
        Some(edit_q),
        QueryType::Tag,
        None,
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
}

struct MockPrompt {
    answer: bool,
    conflict_answer: ConflictChoice,
    hardlink_answer: HardlinkChoice,
    replace_answer: Option<ReplaceChoice>,
    mkdir_answer: bool,
    recorded_summary: Option<ConfirmSummary>,
    index_answer: bool,
    index_asked: Vec<PathBuf>,
    confirmations: usize,
}

impl Default for MockPrompt {
    fn default() -> Self {
        Self {
            answer: true,
            conflict_answer: ConflictChoice::Abort,
            hardlink_answer: HardlinkChoice::Abort,
            replace_answer: None,
            mkdir_answer: true,
            recorded_summary: None,
            index_answer: true,
            index_asked: Vec::new(),
            confirmations: 0,
        }
    }
}

impl ConfirmPrompt for MockPrompt {
    fn ask_confirmation(
        &mut self,
        summary: &ConfirmSummary,
    ) -> anyhow::Result<bool> {
        self.confirmations += 1;
        self.recorded_summary = Some(summary.clone());
        Ok(self.answer)
    }

    fn ask_replace_resolution(
        &mut self,
        _item: &ItemId,
        _tag_type: &TagType,
        candidates: &[Label],
    ) -> anyhow::Result<ReplaceChoice> {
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
        Ok(self.conflict_answer)
    }

    fn ask_hardlink_resolution(
        &mut self,
        _item: &ItemId,
        _candidate_moves: &[ttfm::edit::FsMove],
    ) -> anyhow::Result<HardlinkChoice> {
        Ok(self.hardlink_answer.clone())
    }

    fn ask_mkdir_confirmation(&mut self, _dir: &Path) -> anyhow::Result<bool> {
        Ok(self.mkdir_answer)
    }

    fn ask_index_confirmation(&mut self, dir: &Path) -> anyhow::Result<bool> {
        self.index_asked.push(dir.to_path_buf());
        Ok(self.index_answer)
    }

    fn ask_villa_confirmation(
        &mut self,
        _villa: &PlannedVilla,
    ) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn ask_non_empty_dir_delete(
        &mut self,
        _item: &ItemId,
        _dir: &Path,
        _file_count: usize,
    ) -> anyhow::Result<NonEmptyDirChoice> {
        Ok(NonEmptyDirChoice::Cancel)
    }
}

#[test]
fn prompt_yes_applies_changes_with_structured_summary() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let mut prompt = MockPrompt::default();
    let res = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:renamed.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("renamed.txt").exists());
    assert!(!root.join("a.txt").exists());
    assert_eq!(
        prompt.recorded_summary,
        Some(ConfirmSummary {
            matched_items: 1,
            fs_ops: 1,
            tag_ops: 0,
            deleted_items: 0,
            deleted_files: 0,
            housed_files: 0,
            is_registration: false,
            skipped_types: Vec::new(),
            cast_info: None,
            replacing: None,
        })
    );
}

#[test]
fn prompt_interactive_conflict_serial_resolves() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let mut prompt = MockPrompt {
        conflict_answer: ConflictChoice::Serial,
        ..MockPrompt::default()
    };
    let res = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:b.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("b.txt").exists());
    assert!(root.join("b_1.txt").exists());
}

#[test]
fn prompt_interactive_replace_resolution_with_cache() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:alpha");
    tag_item(&store, &registry, "filename:a.txt", "project:beta");

    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let mut prompt = MockPrompt {
        replace_answer: Some(ReplaceChoice {
            label: Label::from("beta"),
            for_all: true,
        }),
        ..MockPrompt::default()
    };
    let res = edit_with_prompt(
        &store,
        &registry,
        "project:*",
        Some("name:{1}"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert!(res.updated > 0);
    assert!(!find(&store, &registry, "name:beta").is_empty());
}

#[test]
fn prompt_interactive_hardlink_path_selection() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::hard_link(root.join("a.txt"), sub.join("a.txt")).unwrap();
    reindex(&store, &registry, &root);

    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let mut prompt = MockPrompt {
        hardlink_answer: HardlinkChoice::Selected(vec![0]),
        ..MockPrompt::default()
    };
    let res = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:renamed.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("renamed.txt").exists());
    assert!(sub.join("a.txt").exists());
}

#[test]
fn test_hardlink_interactive_candidate_move_index_alignment() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::hard_link(root.join("a.txt"), sub.join("a.txt")).unwrap();
    reindex(&store, &registry, &root);

    let dest = root.join("dest");
    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let mut prompt = MockPrompt {
        hardlink_answer: HardlinkChoice::Selected(vec![0]),
        ..MockPrompt::default()
    };
    let res = edit_with_prompt(
        &store,
        &registry,
        "filename:a.txt",
        Some(&format!("parentdir:{}", dest.display())),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(res.fs_ops, 1);
}

#[test]
fn prompt_no_cancels_operation() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let mut input = Cursor::new(b"n\n");
    let mut output = Vec::new();
    let res = edit_with_io(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:renamed.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
        &mut input,
        &mut output,
    )
    .unwrap();
    assert_eq!(res.fs_ops, 0);
    assert!(root.join("a.txt").exists());
    assert!(!root.join("renamed.txt").exists());
}

#[test]
fn conflict_abort_aborts_and_reports_error_when_target_exists() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let opts = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Abort);
    let res = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:b.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    );
    assert!(res.is_err());
    assert!(root.join("a.txt").exists());
    assert!(root.join("b.txt").exists());
}

#[test]
fn conflict_skip_skips_conflicting_item_and_syncs_db_actions() {
    let (store, registry, _d, root) = setup(&["a.txt", "c.txt"]);
    let opts = WriteOptions::noconfirm()
        .on_conflict(ConflictPolicy::Skip)
        .skip_scope(SkipScope::Item);
    let res = edit(
        &store,
        &registry,
        "filename:a.txt | filename:c.txt",
        Some("filename:b.txt project:active"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(res.has_skipped);
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("a.txt").exists());
    assert!(
        find(&store, &registry, "filename:a.txt & project:active").is_empty()
    );
    assert!(
        !find(&store, &registry, "filename:b.txt & project:active").is_empty()
    );
}

#[test]
fn conflict_serial_renames_with_numeric_suffix() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let opts = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Serial);
    let res = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:b.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("b.txt").exists());
    assert!(root.join("b_1.txt").exists());
}

#[test]
fn conflict_first_picks_first_candidate_for_replace() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:alpha");
    tag_item(&store, &registry, "filename:a.txt", "project:beta");

    let opts = WriteOptions::noconfirm().on_conflict(ConflictPolicy::First);
    let res = edit(
        &store,
        &registry,
        "project:*",
        Some("name:{1}"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(res.updated > 0);
    assert!(!find(&store, &registry, "name:alpha").is_empty());
}

#[test]
fn hardlink_abort_aborts_and_lists_paths() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("a_link.txt")).unwrap();
    reindex(&store, &registry, &root);

    let opts = WriteOptions::noconfirm().on_hardlink(HardlinkPolicy::Abort);
    let res = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:c.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    );
    assert!(res.is_err());
    let err_str = res.unwrap_err().to_string();
    assert!(err_str.contains("a.txt"));
    assert!(err_str.contains("a_link.txt"));
}

#[test]
fn hardlink_all_moves_all_links() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::hard_link(root.join("a.txt"), sub.join("a.txt")).unwrap();
    reindex(&store, &registry, &root);

    let opts = WriteOptions::noconfirm().on_hardlink(HardlinkPolicy::All);
    let res = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some("filename:renamed.txt"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(res.fs_ops, 2);
    assert!(root.join("renamed.txt").exists());
    assert!(sub.join("renamed.txt").exists());
}

#[test]
fn conflict_skip_preserves_existing_replace_tag() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "name:original");
    tag_item(&store, &registry, "filename:a.txt", "project:alpha");
    tag_item(&store, &registry, "filename:a.txt", "project:beta");

    let opts = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Skip);
    let _res = edit(
        &store,
        &registry,
        "project:*",
        Some("name:{1}"),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!find(&store, &registry, "name:original").is_empty());
}

#[test]
fn hardlink_all_moves_all_links_to_new_directory() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::hard_link(root.join("a.txt"), sub.join("a_sub.txt")).unwrap();
    reindex(&store, &registry, &root);

    let new_dir = root.join("new_parent/nested");
    let opts = WriteOptions::noconfirm().on_hardlink(HardlinkPolicy::All);
    let res = edit(
        &store,
        &registry,
        "filename:a.txt",
        Some(&format!("parentdir:{}", new_dir.to_str().unwrap())),
        QueryType::Tag,
        None,
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(res.fs_ops, 2);
    assert!(new_dir.join("a.txt").exists());
    assert!(new_dir.join("a_sub.txt").exists());
}

#[test]
fn untag_confirm_counts_only_items_it_can_untag() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:A");
    let mut prompt = MockPrompt::default();
    edit_with_prompt(
        &store,
        &registry,
        "*:*",
        Some("project:A"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    let stored = find(&store, &registry, "item_id:*").len();
    assert_eq!(prompt.recorded_summary.unwrap().matched_items, stored);
}

#[test]
fn replace_tag_counts_one_modification_per_label() {
    let (store, registry, _d, _root) = setup(&["a.txt", "b.txt"]);
    tag_item(&store, &registry, "type:status", "strategy:replace");
    let mut prompt = MockPrompt::default();
    edit_with_prompt(
        &store,
        &registry,
        "extension:txt",
        Some("status:done"),
        QueryType::Tag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.recorded_summary.unwrap().tag_ops, 2);
}

#[test]
fn replace_conflict_counts_one_modification_per_label() {
    let (store, registry, _d, _root) = setup(&["beta.txt"]);
    tag_item(&store, &registry, "type:status", "strategy:replace");
    tag_item(
        &store,
        &registry,
        "filename:beta.txt",
        "project:ttfm project:other",
    );
    let mut prompt = MockPrompt {
        replace_answer: Some(ReplaceChoice {
            label: Label::from("ttfm"),
            for_all: false,
        }),
        ..MockPrompt::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        "filename:beta.txt & project:*",
        Some("status:{1}"),
        QueryType::Tag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.recorded_summary.unwrap().tag_ops, 1);
}

#[test]
fn unmaterialized_item_counts_one_modification_per_label() {
    let (store, registry, _d, _root) = setup(&["beta.txt"]);
    tag_item(&store, &registry, "filename:beta.txt", "project:ttfm");
    let mut prompt = MockPrompt::default();
    edit_with_prompt(
        &store,
        &registry,
        "tag:\"project:ttfm\"",
        Some("rank:100 memo:x"),
        QueryType::Tag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.recorded_summary.unwrap().tag_ops, 2);
}

#[test]
fn piped_stdin_without_yes_asks_confirmation() -> anyhow::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let ttfm_home = root.join(".ttfm");
    let files = root.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("notes.md"), "x")?;
    std::fs::write(files.join("beta.txt"), "b")?;
    let run =
        |args: &[&str], input: &str| -> anyhow::Result<std::process::Output> {
            let mut child = Command::new(ttfm_bin)
                .env("TTFM_HOME", &ttfm_home)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child.stdin.take().unwrap().write_all(input.as_bytes())?;
            Ok(child.wait_with_output()?)
        };

    run(&["index", files.to_str().unwrap()], "")?;
    run(&["-y", "tag", "filename:notes.md", "project:cx2"], "")?;

    let cancelled = run(&["untag", "*:*", "project:cx2"], "n\n")?;
    assert!(String::from_utf8_lossy(&cancelled.stderr)
        .contains("Apply these changes? [y/N]: "));
    let kept = run(&["search", "--short", "project:"], "")?;
    assert!(String::from_utf8_lossy(&kept.stdout).contains("cx2"));

    run(&["-y", "untag", "*:*", "project:cx2"], "")?;
    let removed = run(&["search", "--short", "project:"], "")?;
    assert!(!String::from_utf8_lossy(&removed.stdout).contains("cx2"));

    run(&["-y", "tag", "type:status", "strategy:replace"], "")?;
    run(
        &[
            "-y",
            "tag",
            "filename:beta.txt",
            "project:ttfm project:other",
        ],
        "",
    )?;
    let chosen = run(
        &["tag", "filename:beta.txt & project:*", "status:{1}"],
        "2\ny\n",
    )?;
    assert!(String::from_utf8_lossy(&chosen.stderr).contains("Choice [1-4]: "));
    let status =
        run(&["search", "--short", "filename:beta.txt & status:"], "")?;
    assert!(String::from_utf8_lossy(&status.stdout).contains("ttfm"));
    Ok(())
}

#[test]
fn relocate_target_duplicate_aborts_with_duplicate_message() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let err = edit(
        &store,
        &registry,
        "filename:a.txt | filename:b.txt",
        Some("filename:same.txt"),
        QueryType::Tag,
        None,
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("duplicates another target"), "{err}");
    assert!(!err.contains("already exists"), "{err}");
    assert!(root.join("a.txt").exists() && root.join("b.txt").exists());
    assert!(!root.join("same.txt").exists());
}

#[test]
fn relocate_target_duplicate_prompt_names_duplicate() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let mut input = Cursor::new(b"1\n".to_vec());
    let mut output = Vec::new();
    let _ = edit_with_io(
        &store,
        &registry,
        "filename:a.txt | filename:b.txt",
        Some("filename:same.txt"),
        QueryType::Tag,
        None,
        WriteOptions::interactive(),
        &mut Vec::new(),
        &mut input,
        &mut output,
    );
    let out = String::from_utf8(output).unwrap();
    assert!(out.contains("duplicates another target"), "{out}");
    assert!(!out.contains("already exists"), "{out}");
    assert!(!root.join("same.txt").exists());
}

#[test]
fn path_untag_prompt_warns_the_file_count_and_no_keeps_the_files() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let mut prompt = MockPrompt {
        answer: false,
        ..MockPrompt::default()
    };
    let res = edit_with_prompt(
        &store,
        &registry,
        "extension:txt",
        Some("path:"),
        QueryType::Untag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    let summary = prompt.recorded_summary.unwrap();
    assert_eq!(summary.fs_ops, 2);
    assert_eq!(summary.housed_files, 2);
    assert_eq!(summary.deleted_files, 0);
    assert!(summary
        .to_string()
        .contains("[WARNING: 2 files will be housed into itemfile]"));
    assert_eq!(res.fs_ops, 0);
    assert!(root.join("a.txt").exists() && root.join("b.txt").exists());
}

fn index_prompt(answer: bool) -> MockPrompt {
    MockPrompt {
        index_answer: answer,
        ..MockPrompt::default()
    }
}

fn move_interactively(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    to: &Path,
    prompt: &mut MockPrompt,
) -> EditResponse {
    edit_with_prompt(
        store,
        registry,
        q,
        Some(&path_q(to)),
        QueryType::Tag,
        None,
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        prompt,
    )
    .unwrap()
}

#[test]
fn path_edit_out_of_the_indexed_directories_asks_and_no_keeps_the_file() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let outside = root.parent().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let mut prompt = index_prompt(false);
    let res = move_interactively(
        &store,
        &registry,
        "filename:a.txt",
        &outside.join("a.txt"),
        &mut prompt,
    );
    assert_eq!(prompt.index_asked, vec![outside]);
    assert_eq!(res.fs_ops, 0);
    assert!(root.join("a.txt").exists());
}

#[test]
fn path_edit_renaming_an_indexing_directory_asks_to_index_its_parent() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let base = root.parent().unwrap().to_path_buf();
    let mut prompt = index_prompt(false);
    let res = move_interactively(
        &store,
        &registry,
        &path_q(&root),
        &base.join("renamed"),
        &mut prompt,
    );
    assert_eq!(prompt.index_asked, vec![base]);
    assert_eq!(res.fs_ops, 0);
    assert!(root.join("a.txt").exists());
}

#[test]
fn path_edit_inside_the_indexed_directories_does_not_ask_to_index() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let mut prompt = index_prompt(false);
    let res = move_interactively(
        &store,
        &registry,
        "filename:a.txt",
        &root.join("x/y/a.txt"),
        &mut prompt,
    );
    assert!(prompt.index_asked.is_empty());
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("x/y/a.txt").exists());
}

#[test]
fn path_edit_through_a_symlink_out_of_the_index_asks_with_the_real_directory() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let elsewhere = root.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, root.join("ext")).unwrap();
    reindex(&store, &registry, &root);
    let mut prompt = index_prompt(false);
    let res = move_interactively(
        &store,
        &registry,
        "filename:a.txt",
        &root.join("ext/a.txt"),
        &mut prompt,
    );
    assert_eq!(prompt.index_asked, vec![elsewhere.clone()]);
    assert_eq!(res.fs_ops, 0);
    assert!(root.join("a.txt").exists());
}

#[test]
fn path_edit_through_dot_dot_inside_the_index_does_not_ask_to_index() {
    let (store, registry, _d, root) = setup(&["a.txt", "sub/x.txt"]);
    let mut prompt = index_prompt(false);
    let res = move_interactively(
        &store,
        &registry,
        "filename:a.txt",
        &root.join("sub/../b.txt"),
        &mut prompt,
    );
    assert!(prompt.index_asked.is_empty());
    assert_eq!(res.fs_ops, 1);
    assert_eq!(
        find(&store, &registry, &path_q(&root.join("b.txt"))).len(),
        1
    );
}

#[test]
fn path_edit_through_a_symlink_to_the_index_does_not_ask_to_index() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let alias = root.parent().unwrap().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let mut prompt = index_prompt(false);
    let res = move_interactively(
        &store,
        &registry,
        "filename:a.txt",
        &alias.join("b.txt"),
        &mut prompt,
    );
    assert!(prompt.index_asked.is_empty());
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("b.txt").exists());
}

#[test]
fn replace_asks_once_with_old_and_new() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:A");
    let mut prompt = MockPrompt::default();
    let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    replace_with_prompt(
        &store,
        &registry,
        "project:A",
        "status:A",
        opts,
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.confirmations, 1);
    let summary = prompt.recorded_summary.unwrap();
    assert!(summary
        .to_string()
        .starts_with("Replace project:A → status:A\n"));
    assert_eq!(summary.tag_ops, 2);
}

#[test]
fn replace_choice_deletes_only_the_old_label_behind_the_chosen_new() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:A project:B");
    let mut prompt = MockPrompt {
        replace_answer: Some(ReplaceChoice {
            label: Label::from("B"),
            for_all: false,
        }),
        ..MockPrompt::default()
    };
    let res = replace_with_prompt(
        &store,
        &registry,
        "project:*",
        "name:{1}",
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!((res.updated, res.deleted), (1, 1));
    assert_eq!(find(&store, &registry, "name:B & project:A").len(), 1);
    assert!(find(&store, &registry, "project:B").is_empty());
}

#[test]
fn replace_prompt_warns_that_files_will_be_deleted() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let mut prompt = MockPrompt {
        answer: false,
        ..MockPrompt::default()
    };
    replace_with_prompt(
        &store,
        &registry,
        &path_q(&root.join("a.txt")),
        "project:A",
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    let summary = prompt.recorded_summary.unwrap();
    assert_eq!(summary.housed_files, 1);
    assert_eq!(summary.deleted_files, 0);
    assert!(summary
        .to_string()
        .contains("[WARNING: 1 files will be housed into itemfile]"));
    assert!(root.join("a.txt").exists());
}

#[test]
fn replace_prompt_names_the_target_under_old_and_new() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:A status:wip");
    let mut prompt = MockPrompt {
        answer: false,
        ..MockPrompt::default()
    };
    replace_with_prompt(
        &store,
        &registry,
        "project:A & status:wip",
        "status:done",
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert!(prompt.recorded_summary.unwrap().to_string().starts_with(
        "Replace project:A & status:wip → status:done\nTarget: status:wip\n"
    ));
}
