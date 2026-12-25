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

use crate::cases::{find, one, reindex, setup, tag, untag, values};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use ttfm::edit::confirm::IoConfirmPrompt;
use ttfm::edit::{
    edit_with_input, ConfirmMode, DataInput, EditOp, EditResponse, WriteOptions,
};
use ttfm::query::error::Warning;
use ttfm::response::Item;
use ttfm::tag::TagRegistry;
use ttfm::Store;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNG_BASE64: &str = "itemdata::base64(iVBORw0KGgo=)";
const PROVISIONAL: &str = "_new_ttfm_item";

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
    out
}

fn slot_of(item: &Item) -> PathBuf {
    PathBuf::from(item.get_tag_value("itemfile").unwrap())
}

/// `(itemfile_type, filename, contents)`; `gztext` contents are expanded.
fn stored(item: &Item) -> (String, String, Vec<u8>) {
    let slot = slot_of(item);
    let itemfile_type = values(item, "itemfile_type").join(",");
    let bytes = std::fs::read(&slot).unwrap();
    let contents = match itemfile_type.as_str() {
        "gztext" => gunzip(&bytes),
        _ => bytes,
    };
    let filename = slot.file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(
        std::fs::read_dir(slot.parent().unwrap()).unwrap().count(),
        1,
        "a slot holds one file"
    );
    (itemfile_type, filename, contents)
}

fn expect(ty: &str, filename: &str, body: &[u8]) -> (String, String, Vec<u8>) {
    (ty.to_string(), filename.to_string(), body.to_vec())
}

/// Writes the source files used by the tests and returns their directory.
fn sources(root: &Path) -> PathBuf {
    let dir = root.parent().unwrap().join("sources");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in [
        ("pic.png", PNG.to_vec()),
        ("note.txt", b"from a file\n".to_vec()),
        ("note.txt.gz", gz(b"compressed before\n")),
        ("backup.tar.gz", gz(b"tar\0ball")),
    ] {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    dir
}

enum Edit {
    Save(&'static [u8]),
    SaveAndFail(&'static [u8]),
    /// Another process removes the file or changes it in the meantime.
    Overtaken(PathBuf, Option<&'static [u8]>),
    Close,
}

struct FakeInput {
    stdin: &'static [u8],
    terminal: bool,
    edits: VecDeque<Edit>,
    opened: Vec<(String, String, Vec<u8>)>,
}

impl FakeInput {
    fn new(edits: impl IntoIterator<Item = Edit>) -> Self {
        Self {
            stdin: b"",
            terminal: true,
            edits: edits.into_iter().collect(),
            opened: Vec::new(),
        }
    }
}

impl DataInput for FakeInput {
    fn stdin(&mut self) -> anyhow::Result<Box<dyn Read + '_>> {
        Ok(Box::new(self.stdin))
    }

    fn check_terminal(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.terminal, "no terminal");
        Ok(())
    }

    fn open_editor(
        &mut self,
        command: &str,
        file: &Path,
    ) -> anyhow::Result<bool> {
        self.opened.push((
            command.to_string(),
            file.file_name().unwrap().to_string_lossy().to_string(),
            std::fs::read(file).unwrap(),
        ));
        Ok(
            match self.edits.pop_front().expect("an unexpected editor") {
                Edit::Save(bytes) => {
                    std::fs::write(file, bytes).unwrap();
                    true
                }
                Edit::Overtaken(slot, by) => {
                    std::fs::write(file, b"mine").unwrap();
                    match by {
                        Some(bytes) => std::fs::write(slot, bytes).unwrap(),
                        None => std::fs::remove_file(slot).unwrap(),
                    }
                    true
                }
                Edit::SaveAndFail(bytes) => {
                    std::fs::write(file, bytes).unwrap();
                    false
                }
                Edit::Close => true,
            },
        )
    }
}

fn editors() -> WriteOptions {
    WriteOptions {
        text_editor: Some("text-ed".to_string()),
        binary_editor: Some("bin-ed".to_string()),
        ..WriteOptions::noconfirm()
    }
}

struct Outcome {
    result: anyhow::Result<EditResponse>,
    warnings: String,
    prompts: String,
}

fn tag_with(
    (store, registry): (&Store, &TagRegistry),
    (search_query, edit_query): (&str, &str),
    options: WriteOptions,
    answers: &str,
    input: &mut FakeInput,
) -> Outcome {
    let mut warnings: Vec<Warning> = Vec::new();
    let mut prompts = Vec::new();
    let result = edit_with_input(
        store,
        registry,
        EditOp::Tag {
            search_query,
            edit_query: Some(edit_query),
        },
        options,
        &mut warnings,
        &mut IoConfirmPrompt {
            input: &mut answers.as_bytes(),
            output: &mut prompts,
        },
        input,
    );
    Outcome {
        result,
        warnings: warnings.iter().map(|w| format!("{}\n", w.0)).collect(),
        prompts: String::from_utf8(prompts).unwrap(),
    }
}

#[test]
fn every_source_is_classified_and_named() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let dir = sources(&root);
    let file = |name: &str| format!("itemdata:::{}/{name}", dir.display());
    let text: &[u8] = b"from a file\n";
    let packed: &[u8] = b"compressed before\n";
    let provisional_gz = format!("{PROVISIONAL}.gz");
    let cases: Vec<(String, _)> = vec![
        (
            "itemdata:\"::x\"".into(),
            expect("gztext", &provisional_gz, b"::x"),
        ),
        (
            "name:a.md itemdata:\"x\"".into(),
            expect("gztext", "a.md.gz", b"x"),
        ),
        (
            "itemdata:\"x\" itemfile_type:binary".into(),
            expect("binary", PROVISIONAL, b"x"),
        ),
        (PNG_BASE64.into(), expect("binary", PROVISIONAL, PNG)),
        (
            "name:h.png itemdata::hex(89504E47 0d0a1a0a)".into(),
            expect("binary", "h.png", PNG),
        ),
        (
            "itemdata::hex(68656c6c6f)".into(),
            expect("gztext", &provisional_gz, b"hello"),
        ),
        (
            "itemdata::base64( aGVs\nbG8 )".into(),
            expect("gztext", &provisional_gz, b"hello"),
        ),
        (file("pic.png"), expect("binary", "pic.png", PNG)),
        (file("note.txt"), expect("gztext", "note.txt.gz", text)),
        (
            file("note.txt") + " itemfile_type:text",
            expect("text", "note.txt", text),
        ),
        (file("note.txt.gz"), expect("gztext", "note.txt.gz", packed)),
        (
            file("note.txt.gz") + " itemfile_type:binary",
            expect("binary", "note.txt.gz", &gz(packed)),
        ),
        (
            file("backup.tar.gz"),
            expect("binary", "backup.tar.gz", &gz(b"tar\0ball")),
        ),
    ];
    for (n, (query, _)) in cases.iter().enumerate() {
        tag(&store, &registry, "new::", &format!("case:c{n} {query}"))
            .unwrap_or_else(|e| panic!("{query}: {e}"));
    }
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    for (n, (query, want)) in cases.iter().enumerate() {
        let item = one(&store, &registry, &format!("case:c{n}"));
        assert_eq!(stored(&item), *want, "{query}");
    }
    let packed_as_is = one(&store, &registry, "itemdata:*before*");
    assert_eq!(
        std::fs::read(slot_of(&packed_as_is)).unwrap(),
        gz(packed),
        "a compressed text is not compressed twice"
    );
}

#[test]
fn contents_replace_any_previous_type() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let dir = sources(&root);
    let png = format!("itemdata:::{}/pic.png", dir.display());
    for query in [
        "name:t.txt itemdata:\"old\" itemfile_type:text",
        "name:g.txt itemdata:\"old\"",
        &format!("name:b.bin {PNG_BASE64}"),
        "name:pinned.bin itemdata:\"old\" itemfile_type:binary",
    ] {
        tag(&store, &registry, "new::", &format!("batch:yes {query}")).unwrap();
    }
    let all = |want: &[(&str, &str, &[u8])]| {
        let mut got: Vec<_> = find(&store, &registry, "batch:yes")
            .iter()
            .map(stored)
            .collect();
        got.sort();
        let mut want: Vec<_> =
            want.iter().map(|(t, n, b)| expect(t, n, b)).collect();
        want.sort();
        assert_eq!(got, want);
    };
    let put = |query: &str| {
        let resp = tag(&store, &registry, "batch:yes", query).unwrap();
        assert!(!resp.has_skipped, "{query}");
    };

    put("itemdata:\"new\" status:done");
    all(&[
        ("gztext", "b.bin.gz", b"new"),
        ("gztext", "g.txt.gz", b"new"),
        ("gztext", "pinned.bin.gz", b"new"),
        ("text", "t.txt", b"new"),
    ]);
    assert_eq!(find(&store, &registry, "status:done").len(), 4);

    put(PNG_BASE64);
    all(&[
        ("binary", "b.bin", PNG),
        ("binary", "g.txt", PNG),
        ("binary", "pinned.bin", PNG),
        ("binary", "t.txt", PNG),
    ]);

    put("itemdata:\"plain\" itemfile_type:text mtime:2020-01-01");
    all(&[
        ("text", "b.bin", b"plain"),
        ("text", "g.txt", b"plain"),
        ("text", "pinned.bin", b"plain"),
        ("text", "t.txt", b"plain"),
    ]);
    assert_eq!(find(&store, &registry, "mtime:<2021-01-01").len(), 4);

    put("itemdata::hex(6869)");
    all(&[
        ("text", "b.bin", b"hi"),
        ("text", "g.txt", b"hi"),
        ("text", "pinned.bin", b"hi"),
        ("text", "t.txt", b"hi"),
    ]);

    let note = format!("itemdata:::{}/note.txt", dir.display());
    put(&note);
    all(&[("text", "note.txt", &b"from a file\n"[..]); 4]);
    put(&format!("{note}.gz"));
    all(&[("gztext", "note.txt.gz", &b"compressed before\n"[..]); 4]);

    put(&png);
    all(&[("binary", "pic.png", PNG); 4]);
}

#[test]
fn a_source_file_stays_and_captures_choose_it() {
    let (store, registry, _d, root) = setup(&["one.txt", "two.txt"]);
    tag(&store, &registry, "filename:one.txt", "keep:me").unwrap();
    for name in ["one", "two"] {
        tag(&store, &registry, "new::", &format!("topic:{name} set:yes"))
            .unwrap();
    }
    tag(
        &store,
        &registry,
        "set:yes & topic:*",
        &format!("itemdata:::\"{}/{{1}}.txt\"", root.display()),
    )
    .unwrap();
    for name in ["one", "two"] {
        let file = format!("{name}.txt");
        let item = one(&store, &registry, &format!("set:yes & topic:{name}"));
        assert_eq!(
            stored(&item),
            expect("gztext", &format!("{file}.gz"), file.as_bytes())
        );
        assert!(root.join(&file).exists());
    }
    let source = one(&store, &registry, "keep:me");
    assert_eq!(source.raw_repr(), "one.txt");
}

#[test]
fn bad_sources_change_nothing() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let dir = sources(&root);
    tag(&store, &registry, "new::", "k:v topic:pic itemdata:\"old\"").unwrap();
    tag(
        &store,
        &registry,
        "new::",
        "k:v topic:none itemdata:\"old\"",
    )
    .unwrap();
    let file = |name: &str| format!("itemdata:::{}/{name}", dir.display());
    let all = "k:v & topic:*";
    for (query, message) in [
        ("itemdata::base64(!!!)".to_string(), "base64"),
        ("itemdata::hex(xyz)".to_string(), "hex"),
        ("itemdata::/a/b.png".to_string(), "itemdata:::"),
        ("itemdata:::pic.png".to_string(), "full path"),
        (file("missing.png"), "missing.png"),
        (file("{1}.png"), "none.png"),
        (format!("itemdata:::{}", dir.display()), "directory"),
        (file("pic.png") + " itemfile_type:text", "not text"),
        (format!("{PNG_BASE64} itemfile_type:gztext"), "not text"),
        (file("pic.png") + " itemdata:\"x\"", "multiple times"),
        ("itemdata: itemdata:\"x\"".to_string(), "multiple times"),
        (file("pic.png") + " path:/tmp/x", "path:"),
    ] {
        let err = tag(&store, &registry, all, &query).expect_err(&query);
        assert!(err.to_string().contains(message), "{query}: {err}");
    }
    let mut no_terminal = FakeInput::new([]);
    no_terminal.terminal = false;
    for query in ["itemdata:", "itemdata::"] {
        let refused = tag_with(
            (&store, &registry),
            (all, query),
            editors(),
            "",
            &mut no_terminal,
        );
        let err = refused.result.expect_err(query).to_string();
        assert!(err.contains("terminal"), "{query}: {err}");
    }
    for query in ["itemdata::base64(eA==)", "itemdata:::/a/b", "itemdata::"] {
        let err = untag(&store, &registry, "k:v", query).unwrap_err();
        assert!(err.to_string().contains("quote"), "{query}: {err}");
    }
    let err = tag(&store, &registry, "filename:a.txt", PNG_BASE64).unwrap_err();
    assert!(err.to_string().contains("regular file"), "{err}");
    let items = find(&store, &registry, "k:v");
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(
            stored(&item),
            expect("gztext", &format!("{PROVISIONAL}.gz"), b"old")
        );
    }
}

#[test]
fn stdin_needs_yes_and_feeds_every_item() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "new::", "k:v name:one.png").unwrap();
    tag(&store, &registry, "new::", "k:v name:two.png").unwrap();
    let db = (&store, &registry);
    let mut input = FakeInput::new([]);
    input.stdin = PNG;

    let refused = tag_with(
        db,
        ("k:v", "itemdata:::"),
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        "y\n",
        &mut input,
    );
    assert!(refused.result.unwrap_err().to_string().contains("-y"));
    assert!(refused.prompts.is_empty());

    let read = |input: &mut FakeInput| {
        tag_with(
            db,
            ("k:v", "itemdata:::"),
            WriteOptions::noconfirm(),
            "",
            input,
        )
    };
    read(&mut input).result.unwrap();
    let mut got: Vec<_> =
        find(&store, &registry, "k:v").iter().map(stored).collect();
    got.sort();
    assert_eq!(
        got,
        [
            expect("binary", "one.png", PNG),
            expect("binary", "two.png", PNG)
        ]
    );

    let mut interactive = Vec::new();
    let err = ttfm::edit::edit_with_io(
        &store,
        &registry,
        EditOp::Tag {
            search_query: "k:v",
            edit_query: Some("itemdata:::"),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
        &mut b"typed\n".as_slice(),
        &mut interactive,
    )
    .unwrap_err();
    assert!(err.to_string().contains("standard input"), "{err}");
}

#[test]
fn exporting_follows_the_gz_ending() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let dir = sources(&root);
    let cases = [
        ("itemdata:\"text\"", "t1.txt", b"text".to_vec()),
        ("itemdata:\"text\"", "t2.txt.gz", gz(b"text")),
        (
            "itemdata:\"text\" itemfile_type:text",
            "t3.txt",
            b"text".to_vec(),
        ),
        (
            "itemdata:\"text\" itemfile_type:text",
            "t4.txt.gz",
            gz(b"text"),
        ),
        (PNG_BASE64, "p1.png", PNG.to_vec()),
        (PNG_BASE64, "p2.png.gz", gz(PNG)),
        ("BACKUP", "b1.tar.gz", gz(b"tar\0ball")),
        ("BACKUP", "b2.bin", gz(b"tar\0ball")),
    ];
    let backup = format!("itemdata:::{}/backup.tar.gz", dir.display());
    let of = |kind: &str, name: &str| root.join(format!("{kind}_{name}"));
    for (query, name, _) in &cases {
        let query = query.replace("BACKUP", &backup);
        let item = format!("case:{name} mtime:2020-01-01 {query}");
        tag(&store, &registry, "new::", &item).unwrap();
        ttfm::edit::edit(
            &store,
            &registry,
            EditOp::Decal {
                from: &format!("case:{name}"),
                type_query: "path: | itemfile: | mark:",
                to: &format!("new:::{}", of("copy", name).display()),
            },
            WriteOptions::noconfirm(),
            &mut Vec::new(),
        )
        .unwrap();
    }
    let moved = format!("path:{}", of("moved", "{1}").display());
    tag(&store, &registry, "case:*", &moved).unwrap();
    for (_, name, want) in &cases {
        for kind in ["copy", "moved"] {
            let got = std::fs::read(of(kind, name)).unwrap();
            assert_eq!(got, *want, "{kind} {name}");
        }
        let item = one(&store, &registry, &format!("case:{name}"));
        assert!(values(&item, "itemfile_type").is_empty(), "{name}");
        assert!(values(&item, "itemfile").is_empty(), "{name}");
        let path = of("moved", name).display().to_string();
        assert_eq!(values(&item, "path"), [path], "{name}");
    }
    assert_eq!(
        find(&store, &registry, "case:* & mtime:<2021-01-01").len(),
        cases.len(),
        "an export keeps mtime"
    );
}

#[test]
fn itemfile_type_alone_renames_and_never_crosses_binary() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "new::", "k:t name:n.txt itemdata:\"x\"").unwrap();
    tag(&store, &registry, "new::", &format!("k:b {PNG_BASE64}")).unwrap();
    let retype = |q: &str, ty: &str| {
        tag(&store, &registry, q, &format!("itemfile_type:{ty}"))
    };

    retype("k:t", "text").unwrap();
    let item = one(&store, &registry, "k:t");
    assert_eq!(stored(&item), expect("text", "n.txt", b"x"));
    retype("k:t", "gztext").unwrap();
    let item = one(&store, &registry, "k:t");
    assert_eq!(stored(&item), expect("gztext", "n.txt.gz", b"x"));

    assert!(retype("k:t", "binary").is_err());
    assert!(retype("k:b", "text").is_err());
    assert!(retype("k:b", "gztext").is_err());
    assert!(retype("k:b", "nonsense").is_err());

    let pinned = "k:pin itemdata:\"text\" itemfile_type:binary";
    tag(&store, &registry, "new::", pinned).unwrap();
    ttfm::edit::edit(
        &store,
        &registry,
        EditOp::Decal {
            from: "k:pin",
            type_query: "*:",
            to: "new:::",
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    let copies = find(&store, &registry, "k:pin");
    assert_eq!(copies.len(), 2);
    for item in &copies {
        assert_eq!(stored(item), expect("binary", PROVISIONAL, b"text"));
    }
}

#[test]
fn untag_empties_a_binary_itemfile() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new::",
        &format!("name:p.png {PNG_BASE64}"),
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new::",
        "name:q.png itemdata:\"x\" itemfile_type:binary",
    )
    .unwrap();
    assert!(untag(&store, &registry, "name:p.png", "itemdata:\"x\"").is_err());
    for name in ["p.png", "q.png"] {
        let q = format!("name:{name}");
        let resp = untag(&store, &registry, &q, "itemdata:").unwrap();
        assert_eq!(resp.cleared_itemdata, 1);
        let item = one(&store, &registry, &q);
        assert_eq!(stored(&item), expect("text", name, b""));
    }
}

#[test]
fn the_editor_keeps_the_type_unless_it_cannot_hold_the_contents() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    for query in [
        "k:gz name:memo.txt itemdata:\"old\"",
        "k:text name:memo.txt itemdata:\"old\" itemfile_type:text",
        &format!("k:bin name:memo.txt {PNG_BASE64}"),
        "k:item name:draft.md",
    ] {
        tag(&store, &registry, "new::", query).unwrap();
    }
    type Case = (
        &'static str,
        &'static str,
        &'static [u8],
        &'static [u8],
        (&'static str, &'static str),
    );
    let cases: [Case; 7] = [
        (
            "k:gz",
            "itemdata:",
            b"old",
            b"new",
            ("gztext", "memo.txt.gz"),
        ),
        ("k:text", "itemdata:", b"old", b"new", ("text", "memo.txt")),
        (
            "k:item",
            "itemdata:",
            b"",
            b"first",
            ("gztext", "draft.md.gz"),
        ),
        ("k:bin", "itemdata::", PNG, b"text", ("binary", "memo.txt")),
        ("k:gz", "itemdata::", b"new", PNG, ("binary", "memo.txt")),
        (
            "k:gz",
            "itemdata:: itemfile_type:text",
            PNG,
            b"plain",
            ("text", "memo.txt"),
        ),
        ("new::", "k:new itemdata:", b"", b"hi", ("gztext", "")),
    ];
    for (target, query, before, after, (ty, filename)) in cases {
        let mut input = FakeInput::new([Edit::Save(after)]);
        let db = (&store, &registry);
        tag_with(db, (target, query), editors(), "", &mut input)
            .result
            .unwrap_or_else(|e| panic!("{target} {query}: {e}"));
        let (command, shown, opened) = &input.opened[0];
        let editor = match query.contains("itemdata::") {
            true => "bin-ed",
            false => "text-ed",
        };
        assert_eq!(command, editor, "{target} {query}");
        assert_eq!(opened, before, "{target} {query}");
        assert!(!shown.ends_with(".gz"), "{shown}");
        let is_new = target == "new::";
        let item =
            one(&store, &registry, if is_new { "k:new" } else { target });
        let filename = match is_new {
            true => format!("{PROVISIONAL}.gz"),
            false => filename.to_string(),
        };
        assert_eq!(
            stored(&item),
            expect(ty, &filename, after),
            "{target} {query}"
        );
    }
    reindex(&store, &registry, &root);
    let pinned = one(&store, &registry, "k:bin");
    assert_eq!(values(&pinned, "itemfile_type"), ["binary"]);
}

#[test]
fn the_binary_editor_falls_back_to_a_hex_text() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new::",
        &format!("k:v name:p.png {PNG_BASE64}"),
    )
    .unwrap();
    let options = || WriteOptions {
        binary_editor: None,
        ..editors()
    };
    let db = (&store, &registry);
    let mut input = FakeInput::new([
        Edit::Save(b"00000000: 8950 zz"),
        Edit::Save(b"8950 00"),
    ]);
    let asked = tag_with(
        db,
        ("k:v", "itemdata::"),
        options().on_confirm(ConfirmMode::Always),
        "y\ny\n",
        &mut input,
    );
    asked.result.unwrap();
    assert!(asked.prompts.contains("zz"), "{}", asked.prompts);
    let (command, filename, shown) = &input.opened[0];
    assert_eq!(command, "text-ed");
    assert_eq!(filename, "p.png.hex");
    let shown = String::from_utf8(shown.clone()).unwrap();
    assert!(
        shown.starts_with("00000000: 8950 4e47 0d0a 1a0a"),
        "{shown}"
    );
    assert_eq!(
        input.opened[1].2, b"00000000: 8950 zz",
        "the unreadable text is opened again"
    );
    let item = one(&store, &registry, "k:v");
    assert_eq!(stored(&item), expect("binary", "p.png", b"\x89\x50\0"));

    let big = vec![0u8; 1024 * 1024 + 1];
    std::fs::write(slot_of(&item), &big).unwrap();
    let mut input = FakeInput::new([Edit::Save(b"8950")]);
    let edited = tag_with(db, ("k:v", "itemdata::"), options(), "", &mut input);
    edited.result.unwrap();
    let rows = input.opened[0].2.split(|b| *b == b'\n').count() - 1;
    assert_eq!(rows, big.len().div_ceil(16), "contents of any size open");
    let item = one(&store, &registry, "k:v");
    assert_eq!(stored(&item), expect("binary", "p.png", b"\x89\x50"));
}

#[test]
fn closing_unchanged_failing_or_several_items_edits_nothing() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(&store, &registry, "new::", "k:v n:1 itemdata:\"old\"").unwrap();
    tag(&store, &registry, "new::", &format!("k:v n:2 {PNG_BASE64}")).unwrap();
    let db = (&store, &registry);
    let run = |q: &str, e: &str, input: &mut FakeInput| {
        tag_with(db, (q, e), editors(), "", input)
    };

    let mut input = FakeInput::new([Edit::Close, Edit::Close]);
    let closed = run("n:1", "itemdata: status:done", &mut input);
    assert_eq!(closed.result.unwrap(), EditResponse::default());
    assert!(
        closed.warnings.contains("not changed"),
        "{}",
        closed.warnings
    );
    let closed = run("new::", "k:blank itemdata:", &mut input);
    assert_eq!(closed.result.unwrap(), EditResponse::default());
    assert!(find(&store, &registry, "k:blank | status:done").is_empty());

    let mut input = FakeInput::new([Edit::SaveAndFail(b"lost?")]);
    let failed = run("n:1", "itemdata:", &mut input);
    assert!(failed.result.unwrap_err().to_string().contains("text-ed"));
    assert_eq!(kept_file(&failed.warnings), b"lost?");

    let mut nothing = FakeInput::new([]);
    for (q, e, message) in [
        ("k:v", "itemdata:", "2 items"),
        ("k:v", "itemdata::", "2 items"),
        ("n:2", "itemdata:", "itemdata::"),
        ("filename:a.txt", "itemdata:", "regular file"),
        ("count(k:v)", "itemdata:", "itemdata:"),
        ("n:1", "itemdata: path:/tmp/x", "path:"),
        ("n:1", "itemdata: size:3", "size"),
    ] {
        let err = run(q, e, &mut nothing).result.expect_err(q).to_string();
        assert!(err.contains(message), "{q} {e}: {err}");
    }
    assert!(run("k:nobody", "itemdata:", &mut nothing).result.is_ok());
    let old = one(&store, &registry, "n:1");
    assert_eq!(stored(&old).2, b"old");
    assert!(root.join("a.txt").exists());
}

fn kept_file(warnings: &str) -> Vec<u8> {
    let path = warnings
        .lines()
        .find_map(|l| l.rsplit_once(": ").filter(|(m, _)| m.contains("kept")))
        .unwrap_or_else(|| panic!("no kept file in {warnings:?}"))
        .1;
    let bytes = std::fs::read(path).unwrap();
    std::fs::remove_dir_all(Path::new(path).parent().unwrap()).unwrap();
    bytes
}

#[test]
fn edited_contents_survive_a_declined_edit() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "new::", "k:v itemdata:\"old\"").unwrap();
    let mut input = FakeInput::new([Edit::Save(b"new"), Edit::Save(PNG)]);
    let mut run = |edit_query: &str, answers: &str| {
        tag_with(
            (&store, &registry),
            ("k:v", edit_query),
            editors().on_confirm(ConfirmMode::Always),
            answers,
            &mut input,
        )
    };
    let declined = run("itemdata:", "n\n");
    assert_eq!(declined.result.unwrap(), EditResponse::default());
    assert_eq!(kept_file(&declined.warnings), b"new");

    let rejected = run("itemdata: itemfile_type:gztext", "y\n");
    assert!(rejected
        .result
        .unwrap_err()
        .to_string()
        .contains("not text"));
    assert_eq!(kept_file(&rejected.warnings), PNG);
    assert_eq!(stored(&one(&store, &registry, "k:v")).2, b"old");
}

#[test]
fn an_edit_does_not_overwrite_what_another_process_stored() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    let text = "k:text itemfile_type:text itemdata:\"old\"";
    tag(&store, &registry, "new::", text).unwrap();
    let binary = format!("k:binary {PNG_BASE64}");
    tag(&store, &registry, "new::", &binary).unwrap();
    for (item, query, by) in [
        ("k:text", "itemdata:", Some(&b"theirs"[..])),
        ("k:text", "itemdata:", None),
        ("k:binary", "itemdata::", Some(b"theirs, again")),
        ("k:binary", "itemdata::", None),
    ] {
        let slot = slot_of(&one(&store, &registry, item));
        std::fs::write(&slot, b"old").unwrap();
        let refused = tag_with(
            (&store, &registry),
            (item, query),
            editors(),
            "",
            &mut FakeInput::new([Edit::Overtaken(slot.clone(), by)]),
        );
        let err = refused.result.expect_err(query).to_string();
        assert!(err.contains("while the editor was open"), "{query}: {err}");
        assert_eq!(kept_file(&refused.warnings), b"mine");
        assert_eq!(std::fs::read(&slot).ok().as_deref(), by);
    }
}

#[test]
fn the_prompt_counts_type_changes() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    for query in [
        "itemdata:\"old\"",
        "itemdata:\"old\" itemfile_type:text",
        PNG_BASE64,
        PNG_BASE64,
    ] {
        tag(&store, &registry, "new::", &format!("k:v {query}")).unwrap();
    }
    let asked = tag_with(
        (&store, &registry),
        ("k:v", "itemdata::hex(00)"),
        WriteOptions::interactive().on_confirm(ConfirmMode::Always),
        "y\n",
        &mut FakeInput::new([]),
    );
    asked.result.unwrap();
    for line in [
        "itemfile_type: text → binary (1 items)",
        "itemfile_type: gztext → binary (1 items)",
    ] {
        assert!(asked.prompts.contains(line), "{}", asked.prompts);
    }
    assert_eq!(asked.prompts.matches("→").count(), 2, "{}", asked.prompts);
}

#[test]
fn cli_reads_stdin_and_refuses_an_editor_without_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap().join(".ttfm");
    let run = |args: &[&str]| {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ttfm"))
            .env("TTFM_HOME", &home)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // A refused command exits without reading, which closes the pipe.
        let _ = child.stdin.take().unwrap().write_all(PNG);
        let out = child.wait_with_output().unwrap();
        (out.status.success(), String::from_utf8(out.stderr).unwrap())
    };
    let (ok, err) = run(&["-y", "tag", "new::", "k:v itemdata:::"]);
    assert!(ok, "{err}");
    let (ok, err) = run(&["tag", "k:v", "itemdata:::"]);
    assert!(!ok && err.contains("-y"), "{err}");
    let (ok, err) = run(&["-y", "tag", "k:v", "itemdata::"]);
    assert!(!ok && err.contains("terminal"), "{err}");

    let registry = TagRegistry::with_standard();
    let store = Store::open(home.join("db")).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .initialize_tables()
        .unwrap();
    let item = one(&store, &registry, "k:v");
    assert_eq!(stored(&item), expect("binary", PROVISIONAL, PNG));
}
