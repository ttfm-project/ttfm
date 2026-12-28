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
    apply_tags_batch, find, one, path_q, reindex, run_tag, setup, values,
};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use ttfm::{
    config::{ConfirmMode, ConflictPolicy, HardlinkPolicy, SkipScope},
    db::Store,
    edit::{
        confirm::{
            ConfirmPrompt, ConfirmSummary, ConflictChoice, HardlinkChoice,
            IncludeDirChoice, NonEmptyDirChoice, ReplaceChoice, TargetConflict,
        },
        edit, edit_with_io, edit_with_prompt, EditOp, EditResponse, QueryType,
        WriteOptions,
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
        EditOp::Tag {
            search_query: search_q,
            edit_query: Some(edit_q),
        },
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
    include_dir_answer: IncludeDirChoice,
    include_dir_asked: Vec<Vec<PathBuf>>,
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
            include_dir_answer: IncludeDirChoice::Cancel,
            include_dir_asked: Vec::new(),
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

    fn ask_include_dir(
        &mut self,
        dirs: &[PathBuf],
    ) -> anyhow::Result<IncludeDirChoice> {
        self.include_dir_asked.push(dirs.to_vec());
        Ok(self.include_dir_answer)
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

fn prompted(
    store: &Store,
    registry: &TagRegistry,
    (q, e, t): (&str, &str, QueryType),
    prompt: &mut MockPrompt,
) -> EditResponse {
    edit_with_prompt(
        store,
        registry,
        op_of(q, e, t),
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        prompt,
    )
    .unwrap()
}

fn choosing(label: &str, for_all: bool) -> MockPrompt {
    MockPrompt {
        replace_answer: Some(ReplaceChoice {
            label: Label::from(label),
            for_all,
        }),
        ..MockPrompt::default()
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
        EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("filename:renamed.txt"),
        },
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
            replaced_files: Vec::new(),
            overwritten_files: Vec::new(),
            emptied_files: Vec::new(),
            type_changes: Vec::new(),
        })
    );
}

#[test]
fn the_prompt_summarizes_what_the_edit_would_change() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let specs = [
        (root.join("a.txt"), "project:A memo:wip"),
        (root.join("b.txt"), "area:x area:y"),
    ];
    apply_tags_batch(&store, &registry, &specs).unwrap();
    tag_item(&store, &registry, "type:status", "strategy:replace");
    let summary = |q: &str, e: &str, t| {
        let mut prompt = MockPrompt {
            answer: false,
            ..choosing("x", false)
        };
        let res = prompted(&store, &registry, (q, e, t), &mut prompt);
        assert_eq!((res.updated, res.deleted, res.fs_ops), (0, 0, 0), "{q}");
        prompt.recorded_summary.unwrap()
    };
    let (tag, untag) = (QueryType::Tag, QueryType::Untag);

    let housing = summary("extension:txt", "path:", untag);
    assert_eq!(
        (housing.fs_ops, housing.housed_files, housing.deleted_files),
        (2, 2, 0)
    );
    assert!(housing
        .to_string()
        .contains("[WARNING: 2 files will be housed into itemfile]"));
    let stored = find(&store, &registry, "item_id:*").len();
    assert_eq!(summary("*:*", "project:A", untag).matched_items, stored);
    for (q, e, tag_ops) in [
        ("extension:txt", "status:done", 2),
        ("filename:b.txt & area:*", "status:{1}", 1),
        ("tag:\"project:A\"", "rank:100 memo:x", 2),
    ] {
        assert_eq!(summary(q, e, tag).tag_ops, tag_ops, "{q}");
    }

    let ask = |op: EditOp| {
        let mut prompt = MockPrompt {
            answer: false,
            ..MockPrompt::default()
        };
        let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
        let sink = &mut Vec::new();
        edit_with_prompt(&store, &registry, op, opts, sink, &mut prompt)
            .unwrap();
        assert_eq!(prompt.confirmations, 1);
        prompt.recorded_summary.unwrap()
    };
    let a = path_q(&root.join("a.txt"));
    for (old, new, start, tag_ops, housed) in [
        (
            "project:A",
            "state:A",
            "Replace project:A → state:A\n",
            2,
            0,
        ),
        (
            "project:A & memo:wip",
            "memo:done",
            "Replace project:A & memo:wip → memo:done\nTarget: memo:wip\n",
            2,
            0,
        ),
        (a.as_str(), "project:B", "Replace path:", 1, 1),
    ] {
        let summary = ask(EditOp::Replace { old, new });
        let text = summary.to_string();
        assert!(text.starts_with(start), "{old}: {text}");
        assert_eq!(
            (summary.tag_ops, summary.housed_files, summary.deleted_files),
            (tag_ops, housed, 0),
            "{old}"
        );
        let warning = "[WARNING: 1 files will be housed into itemfile]";
        assert_eq!(text.contains(warning), housed == 1, "{old}: {text}");
    }

    let nothing = "Matched: 0 items (0 file operations, 0 tag modifications)";
    let register = EditOp::Tag {
        search_query: "tag:\"project:A\" | extension:txt",
        edit_query: None,
    };
    for (op, text) in [
        (op_of("filename:none", "memo:x", tag), nothing),
        (op_of("filename:none", "memo:", untag), nothing),
        (register, "Registering 1 items"),
    ] {
        assert_eq!(ask(op).to_string(), text);
    }
    assert!(root.join("a.txt").exists() && root.join("b.txt").exists());
}

#[test]
fn a_declined_or_aborted_move_keeps_the_files() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    let both = "filename:a.txt | filename:b.txt";
    let exists = |f: &str| root.join(f).exists();
    let answered = |q: &str, opts, answer: &[u8]| {
        let mut output = Vec::new();
        let res = edit_with_io(
            &store,
            &registry,
            EditOp::Tag {
                search_query: q,
                edit_query: Some("filename:new.txt"),
            },
            opts,
            &mut Vec::new(),
            &mut Cursor::new(answer),
            &mut output,
        )
        .map(|res| res.fs_ops);
        (res, String::from_utf8(output).unwrap())
    };
    let always = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
    let (declined, asked) = answered("filename:a.txt", always, b"n\n");
    assert_eq!(declined.unwrap(), 0);
    assert!(asked.contains("[y/N]"), "{asked}");
    let (_, named) = answered(both, WriteOptions::interactive(), b"1\n");

    let error = |q: &str, e: &str| {
        let opts = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Abort);
        let (t, warnings) = (QueryType::Tag, &mut Vec::new());
        edit(&store, &registry, op_of(q, e, t), opts, warnings)
            .unwrap_err()
            .to_string()
    };
    for text in [named, error(both, "filename:new.txt")] {
        assert!(text.contains("duplicates another target"), "{text}");
        assert!(!text.contains("already exists"), "{text}");
    }
    let err = error("filename:a.txt", "filename:b.txt");
    assert!(err.contains("already exists"), "{err}");
    assert!(exists("a.txt") && exists("b.txt") && !exists("new.txt"));
}

#[test]
fn a_taken_filename_follows_the_conflict_policy() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"]);
    let tag = QueryType::Tag;
    let mut prompt = MockPrompt {
        conflict_answer: ConflictChoice::Serial,
        ..MockPrompt::default()
    };
    let edit_q = ("filename:a.txt", "filename:b.txt", tag);
    let res = prompted(&store, &registry, edit_q, &mut prompt);
    assert_eq!(res.fs_ops, 1);

    let with = |q: &str, e: &str, opts: WriteOptions| {
        edit(&store, &registry, op_of(q, e, tag), opts, &mut Vec::new())
            .unwrap()
    };
    let serial = WriteOptions::noconfirm().on_conflict(ConflictPolicy::Serial);
    let res = with("filename:c.txt", "filename:d.txt", serial);
    assert_eq!(res.fs_ops, 1);
    for file in ["b.txt", "b_1.txt", "d.txt", "d_1.txt"] {
        assert!(root.join(file).exists(), "{file}");
    }

    let skip = WriteOptions::noconfirm()
        .on_conflict(ConflictPolicy::Skip)
        .skip_scope(SkipScope::Item);
    let res = with(
        "filename:e.txt | filename:f.txt",
        "filename:new.txt project:active",
        skip,
    );
    assert!(res.has_skipped);
    assert_eq!(res.fs_ops, 1);
    assert!(root.join("e.txt").exists());
    let active = find(&store, &registry, "project:active");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].raw_repr(), "new.txt");
}

#[test]
fn several_values_of_a_single_value_type_follow_the_choice() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "c.txt", "d.txt"]);
    let two = "project:A project:B";
    let named = format!("{two} name:original");
    let specs = [("a", two), ("b", two), ("c", named.as_str()), ("d", two)]
        .map(|(f, tags)| (root.join(format!("{f}.txt")), tags));
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let (tag, edit_q) = (QueryType::Tag, "name:{1}");
    let count = |q: &str| find(&store, &registry, q).len();

    let mut prompt = choosing("B", true);
    let chosen = ("filename:a.txt & project:*", edit_q, tag);
    let res = prompted(&store, &registry, chosen, &mut prompt);
    assert_eq!(res.updated, 1);
    assert_eq!(count("filename:a.txt & name:B"), 1);

    for (file, policy, name) in [
        ("b.txt", ConflictPolicy::First, "A"),
        ("c.txt", ConflictPolicy::Skip, "original"),
    ] {
        let q = format!("filename:{file} & project:*");
        let opts = WriteOptions::noconfirm().on_conflict(policy);
        let warnings = &mut Vec::new();
        edit(&store, &registry, op_of(&q, edit_q, tag), opts, warnings)
            .unwrap();
        assert_eq!(count(&format!("filename:{file} & name:{name}")), 1);
    }

    let res = edit_with_prompt(
        &store,
        &registry,
        EditOp::Replace {
            old: "filename:d.txt & project:*",
            new: edit_q,
        },
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        &mut Vec::new(),
        &mut choosing("B", false),
    )
    .unwrap();
    assert_eq!((res.updated, res.deleted), (1, 1));
    assert_eq!(count("filename:d.txt & name:B & project:A"), 1);
    assert_eq!(count("filename:d.txt & project:B"), 0);
}

#[test]
fn hardlinks_move_as_chosen() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "c.txt", "d.txt", "sub/x.txt"]);
    for (file, link) in [
        ("a.txt", "sub/a.txt"),
        ("b.txt", "sub/b_link.txt"),
        ("c.txt", "sub/c.txt"),
        ("d.txt", "sub/d.txt"),
    ] {
        std::fs::hard_link(root.join(file), root.join(link)).unwrap();
    }
    reindex(&store, &registry, &root);
    let exists = |f: &str| root.join(f).exists();
    let with = |policy, q: &str, e: &str| {
        let opts = WriteOptions::noconfirm().on_hardlink(policy);
        let (t, warnings) = (QueryType::Tag, &mut Vec::new());
        edit(&store, &registry, op_of(q, e, t), opts, warnings)
    };
    let into = |dir: &str| format!("parentdir:{}", root.join(dir).display());

    let err = with(HardlinkPolicy::Abort, "filename:b.txt", "filename:z.txt")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("/b.txt") && err.contains("b_link.txt"),
        "{err}"
    );

    for (q, e, moved) in [
        (
            "filename:a.txt",
            "filename:renamed.txt".to_string(),
            ["renamed.txt", "sub/renamed.txt"],
        ),
        (
            "filename:b.txt",
            into("new/nested"),
            ["new/nested/b.txt", "new/nested/b_link.txt"],
        ),
    ] {
        assert_eq!(with(HardlinkPolicy::All, q, &e).unwrap().fs_ops, 2, "{q}");
        assert!(moved.into_iter().all(exists), "{q}");
    }

    for (q, e, moved) in [
        ("filename:c.txt", "filename:one.txt".to_string(), "one.txt"),
        ("filename:d.txt", into("dest"), "dest/d.txt"),
    ] {
        let mut prompt = MockPrompt {
            hardlink_answer: HardlinkChoice::Selected(vec![0]),
            ..MockPrompt::default()
        };
        let edit_q = (q, e.as_str(), QueryType::Tag);
        let res = prompted(&store, &registry, edit_q, &mut prompt);
        assert_eq!(res.fs_ops, 1, "{q}");
        assert!(exists(moved), "{q}");
    }
    assert!(exists("sub/c.txt") && exists("sub/d.txt"));
}

#[test]
fn a_move_asks_before_indexing_a_directory_outside_the_index() {
    let (store, registry, _d, root) = setup(&["a.txt", "sub/x.txt"]);
    let base = root.parent().unwrap().to_path_buf();
    let (outside, alias) = (base.join("outside"), base.join("alias"));
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("ext")).unwrap();
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    reindex(&store, &registry, &root);
    let move_to = |from: &Path, to: &Path| {
        let mut prompt = MockPrompt {
            index_answer: false,
            ..MockPrompt::default()
        };
        let (q, e) = (path_q(from), path_q(to));
        let edit_q = (q.as_str(), e.as_str(), QueryType::Tag);
        let res = prompted(&store, &registry, edit_q, &mut prompt);
        (prompt.index_asked, res.fs_ops)
    };

    let a = root.join("a.txt");
    for (from, to, asked) in [
        (&a, outside.join("a.txt"), &outside),
        (&a, root.join("ext/a.txt"), &outside),
        (&root, base.join("renamed"), &base),
    ] {
        assert_eq!(move_to(from, &to), (vec![asked.clone()], 0), "{to:?}");
        assert!(a.exists(), "{to:?}");
    }
    let mut from = a;
    for (to, real) in [
        (root.join("x/y/a.txt"), root.join("x/y/a.txt")),
        (root.join("sub/../b.txt"), root.join("b.txt")),
        (alias.join("c.txt"), root.join("c.txt")),
    ] {
        assert_eq!(move_to(&from, &to), (vec![], 1), "{to:?}");
        assert_eq!(find(&store, &registry, &path_q(&real)).len(), 1);
        from = real;
    }
}

#[test]
fn piped_stdin_without_yes_asks_confirmation() -> anyhow::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let home = tempfile::tempdir()?;
    let files = home.path().canonicalize()?.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("beta.txt"), "b")?;
    let registry = TagRegistry::with_standard();
    let opened = || -> anyhow::Result<Store> {
        let store = Store::open(home.path().join("db"))?;
        ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
        Ok(store)
    };
    let store = opened()?;
    reindex(&store, &registry, &files);
    tag_item(&store, &registry, "type:status", "strategy:replace");
    let two = "project:ttfm project:other";
    tag_item(&store, &registry, "filename:beta.txt", two);
    drop(store);

    let run = |args: &[&str], input: &str| -> anyhow::Result<String> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ttfm"))
            .env("TTFM_HOME", home.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
        Ok(String::from_utf8(child.wait_with_output()?.stderr)?)
    };
    let count = |q: &str| -> anyhow::Result<usize> {
        Ok(find(&opened()?, &registry, q).len())
    };

    let asked = run(&["untag", "*:*", "project:ttfm"], "n\n")?;
    assert!(asked.contains("Apply these changes? [y/N]: "), "{asked}");
    assert_eq!(count("project:ttfm & project:other")?, 1);

    let q = "filename:beta.txt & project:*";
    let asked = run(&["tag", q, "status:{1}"], "2\ny\n")?;
    assert!(asked.contains("Choice [1-4]: "), "{asked}");
    assert_eq!(count("filename:beta.txt & status:ttfm")?, 1);
    Ok(())
}

#[test]
fn an_edit_that_asks_nothing_does_not_wait_for_stdin() {
    let held = std::io::stdin().lock();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let dir = tempfile::tempdir().unwrap();
        let registry = TagRegistry::with_standard();
        let store = ttfm::db::Store::open(dir.path().join(".ttfm/db")).unwrap();
        ttfm::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        let options = WriteOptions::noconfirm;
        crate::cases::tag(&store, &registry, "note:memo", "kind:a").unwrap();
        ttfm::edit::edit(
            &store,
            &registry,
            EditOp::Replace {
                old: "kind:a",
                new: "kind:b",
            },
            options(),
            &mut Vec::new(),
        )
        .unwrap();
        ttfm::edit::edit(
            &store,
            &registry,
            EditOp::Decal {
                from: "kind:b",
                type_query: "kind:",
                to: "new::",
            },
            options(),
            &mut Vec::new(),
        )
        .unwrap();
        done.send(()).unwrap();
    });
    let outcome = finished.recv_timeout(std::time::Duration::from_secs(60));
    drop(held);
    outcome.expect("the edit waited for stdin");
}

#[test]
fn decal_with_prompt_uses_injected_prompt_for_cancel_and_apply() {
    let (store, registry, _dir, _root) = setup(&["a.txt", "b.txt"]);
    tag_item(&store, &registry, "filename:a.txt", "project:alpha");

    let mut cancel_prompt = MockPrompt {
        answer: false,
        ..Default::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        EditOp::Decal {
            from: "filename:a.txt",
            type_query: "project:",
            to: "filename:b.txt",
        },
        WriteOptions::interactive(),
        &mut Vec::new(),
        &mut cancel_prompt,
    )
    .unwrap();
    assert_eq!(cancel_prompt.confirmations, 1);
    assert!(cancel_prompt.recorded_summary.is_some());
    assert!(
        find(&store, &registry, "filename:b.txt & project:alpha").is_empty()
    );

    let mut apply_prompt = MockPrompt {
        answer: true,
        ..Default::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        EditOp::Decal {
            from: "filename:a.txt",
            type_query: "project:",
            to: "filename:b.txt",
        },
        WriteOptions::interactive(),
        &mut Vec::new(),
        &mut apply_prompt,
    )
    .unwrap();
    assert_eq!(apply_prompt.confirmations, 1);
    assert_eq!(
        find(&store, &registry, "filename:b.txt & project:alpha").len(),
        1
    );
}

#[test]
fn decal_with_prompt_asks_include_dir_during_planning() {
    let (store, registry, _dir, root) = setup(&["from/sub/a.txt"]);
    let from = format!("path:{}/*", root.join("from").display());
    let to = format!("new:::{}/{{1}}", root.join("to").display());
    let mut prompt = MockPrompt {
        include_dir_answer: IncludeDirChoice::Recursive,
        answer: true,
        ..Default::default()
    };
    edit_with_prompt(
        &store,
        &registry,
        EditOp::Decal {
            from: &from,
            type_query: "path:",
            to: &to,
        },
        WriteOptions::interactive(),
        &mut Vec::new(),
        &mut prompt,
    )
    .unwrap();
    assert_eq!(prompt.include_dir_asked.len(), 1);
    assert_eq!(prompt.confirmations, 1);
    assert!(root.join("to/sub/a.txt").exists());
}

fn overwriting() -> WriteOptions {
    WriteOptions::noconfirm().on_conflict(ConflictPolicy::Overwrite)
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[cfg(unix)]
#[test]
fn an_overwriting_move_keeps_its_item_and_removes_the_overwritten_one() {
    let (store, registry, _d, root) =
        setup(&["a.txt", "b.txt", "c.txt", "d.txt"]);
    let p = |name: &str| root.join(name);
    std::os::unix::fs::symlink(p("a.txt"), p("soft.txt")).unwrap();
    reindex(&store, &registry, &root);
    let specs = [
        (p("a.txt"), "project:A memo:old"),
        (p("b.txt"), "project:B rank:5"),
    ];
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let get = |q: &str| one(&store, &registry, q);
    let [a, b, c, d] = ["a.txt", "b.txt", "c.txt", "d.txt"]
        .map(|n| get(&format!("filename:{n}")).id);

    for (q, e) in [
        ("filename:b.txt", "filename:a.txt status:new"),
        ("filename:c.txt", "filename:d.txt"),
    ] {
        run_tag(&store, &registry, q, e, overwriting()).unwrap();
    }

    for _ in 0..2 {
        let moved = get("filename:a.txt");
        assert_eq!((moved.id, moved.rank), (b, 5));
        assert_eq!(values(&moved, "project"), ["B"]);
        assert_eq!(values(&moved, "status"), ["new"]);
        assert!(values(&moved, "memo").is_empty());
        assert_eq!(get("filename:soft.txt").id, b);

        let removed = get("removed_file:true");
        assert_eq!(removed.id, a);
        assert_eq!(values(&removed, "project"), ["A"]);
        assert_eq!(values(&removed, "memo"), ["old"]);
        assert!(values(&removed, "path").is_empty());

        assert_eq!(get("filename:d.txt").id, c);
        assert!(find(&store, &registry, &format!("item_id:{d}")).is_empty());
        reindex(&store, &registry, &root);
    }
    assert_eq!(
        (read(p("a.txt")), read(p("d.txt"))),
        ("b.txt".into(), "c.txt".into())
    );
    assert!(!p("b.txt").exists() && !p("c.txt").exists());
}

#[cfg(unix)]
#[test]
fn an_overwritten_hard_link_leaves_the_item_on_its_other_paths() {
    let (store, registry, _d, root) = setup(&["a.txt", "b.txt"]);
    std::fs::hard_link(root.join("a.txt"), root.join("link.txt")).unwrap();
    reindex(&store, &registry, &root);
    let get = |q: &str| one(&store, &registry, q);
    let (a, b) = (get("filename:link.txt").id, get("filename:b.txt").id);

    let (q, e) = ("filename:b.txt", "filename:a.txt");
    run_tag(&store, &registry, q, e, overwriting()).unwrap();

    assert_eq!(get("filename:link.txt").id, a);
    assert_eq!(read(root.join("link.txt")), "a.txt");
    assert_eq!(get("filename:a.txt").id, b);
    assert!(find(&store, &registry, "removed_file:true").is_empty());
}

#[test]
fn overwriting_is_refused_where_no_single_file_can_be_replaced() {
    let names = ["a.txt", "b.txt", "c.txt", "dir/x.txt"];
    let (store, registry, _d, root) = setup(&names);
    let specs = [(root.join("a.txt"), "project:A project:B")];
    apply_tags_batch(&store, &registry, &specs).unwrap();
    let duplicate = "duplicates another target";
    let refused = "cannot be overwritten";
    let used = "is used by this edit";
    for (q, e, text) in [
        ("filename:b.txt", "filename:dir", refused),
        (
            "filename:b.txt | filename:c.txt",
            "filename:new.txt",
            duplicate,
        ),
        (
            "filename:b.txt | filename:c.txt",
            "filename:a.txt",
            duplicate,
        ),
        ("filename:a.txt | filename:b.txt", "filename:a.txt", used),
        (
            "filename:a.txt & project:*",
            "name:{1}",
            "ambiguous Replace",
        ),
    ] {
        let err = run_tag(&store, &registry, q, e, overwriting())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains(text), "{q} {e}: {err}");
    }
    for name in names {
        assert_eq!(read(root.join(name)), name);
    }
}

#[test]
fn the_prompt_offers_overwriting_only_for_files() {
    let (store, registry, _d, root) = setup(&[
        "1.txt",
        "2.txt",
        "3.txt",
        "dir/x.txt",
        "to/1.txt",
        "to/2.txt",
        "to/3.txt",
    ]);
    let p = |name: &str| root.join(name);
    let ask = |q: &str, e: &str, answers: &str| {
        let mut output = Vec::new();
        let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
        let done = edit_with_io(
            &store,
            &registry,
            op_of(q, e, QueryType::Tag),
            opts,
            &mut Vec::new(),
            &mut Cursor::new(answers.as_bytes()),
            &mut output,
        )
        .is_ok();
        (done, String::from_utf8(output).unwrap())
    };

    let (done, asked) = ask(&path_q(&p("3.txt")), "filename:dir", "6\n");
    assert!(!done && asked.contains("Choice [1-5]"), "{asked}");
    assert!(!asked.contains("overwrite"), "{asked}");

    let to = path_q(&p("to/3.txt"));
    let (done, asked) = ask(&path_q(&p("3.txt")), &to, "6\ny\n");
    assert!(done && asked.contains("[6] overwrite, [7] overwrite all"));
    let warning = "[WARNING: file will be overwritten: ";
    let warning = format!("{warning}{}]", p("to/3.txt").display());
    assert!(asked.contains(&warning), "{asked}");

    let both = format!("{} | {}", path_q(&p("1.txt")), path_q(&p("2.txt")));
    let to = format!("parentdir:{}", p("to").display());
    let (done, asked) = ask(&both, &to, "7\ny\n");
    assert!(done, "{asked}");
    assert_eq!(asked.matches("Conflict for item").count(), 1);
    assert!(asked.contains("[WARNING: 2 files will be overwritten: "));
    for name in ["1.txt", "2.txt", "3.txt"] {
        assert_eq!(read(p("to").join(name)), name);
    }

    let (done, asked) = ask(
        &format!("new::{}", p("to/1.txt").display()),
        "memo:x",
        "6\ny\n",
    );
    let warning = "[WARNING: file will be replaced with an empty file: ";
    let warning = format!("{warning}{}]", p("to/1.txt").display());
    assert!(done && asked.contains(&warning), "{asked}");
    assert_eq!(read(p("to/1.txt")), "");
}
