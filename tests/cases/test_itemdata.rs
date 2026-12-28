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

use crate::cases::{find, one, setup, tag, untag, values};
use ttfm::cli::format::{print_results_with_options, FormatOptions};
use ttfm::itemdata::{read_itemdata, MAX_ITEMDATA_BYTES};
use ttfm::types::{ItemKind, Origin};

fn itemfile_path_of(item: &ttfm::response::Item) -> std::path::PathBuf {
    std::path::PathBuf::from(item.get_tag_value("itemfile").unwrap())
}

fn body_of(item: &ttfm::response::Item) -> String {
    let is_gztext = values(item, "itemfile_type") == ["gztext"];
    read_itemdata(&itemfile_path_of(item), is_gztext, MAX_ITEMDATA_BYTES)
        .unwrap()
}

#[test]
fn new_itemdata_creates_itemfile_and_promotes_item_kind_item() {
    let (store, registry, _d, root) = setup(&["a.txt"]);

    // new:: creates item_kind:item (User)
    tag(&store, &registry, "new::", "project:P").unwrap();
    let plain = one(&store, &registry, "project:P");
    assert_eq!(plain.item_kind, ItemKind::Item);
    assert_eq!(plain.origin(), Origin::User);
    assert!(plain.get_tag_value("itemfile").is_none());

    // Promoting item_kind:item with itemdata: creates Itemfile and renumbers to File(n)
    let resp =
        tag(&store, &registry, "project:P", "itemdata:\"hello\"").unwrap();
    let promoted = one(&store, &registry, "project:P");
    assert_eq!(promoted.item_kind, ItemKind::File);
    assert_eq!(promoted.origin(), Origin::File);
    assert_eq!(resp.renumbered, [(plain.id, promoted.id)]);
    assert_eq!(values(&promoted, "itemfile_type"), ["gztext"]);
    assert_eq!(body_of(&promoted), "hello");

    // new:: itemdata:"..." creates directly as File(n) Itemfile
    tag(&store, &registry, "new::", "project:Q itemdata:\"direct\"").unwrap();
    let direct = one(&store, &registry, "project:Q");
    assert_eq!(direct.origin(), Origin::File);
    assert_eq!(values(&direct, "itemfile_type"), ["gztext"]);
    assert_eq!(body_of(&direct), "direct");

    // new::/a.txt itemdata:"..." and existing path: + itemdata: error
    let dst = root.join("created.txt");
    assert!(tag(
        &store,
        &registry,
        &format!("new::{}", dst.display()),
        "itemdata:\"x\""
    )
    .is_err());
    assert!(tag(&store, &registry, "filename:a.txt", "itemdata:\"x\"").is_err());
    // itemfile_type: without itemdata: on item_kind:item errors
    tag(&store, &registry, "new::", "project:R").unwrap();
    assert!(
        tag(&store, &registry, "project:R", "itemfile_type:gztext").is_err()
    );
}

#[test]
fn new_triple_colon_with_gztext_and_itemdata_writes_in_one_step() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:G name:memo.txt itemfile_type:gztext itemdata:\"compressed body\"",
    )
    .unwrap();
    let item = one(&store, &registry, "project:G");
    assert_eq!(values(&item, "itemfile_type"), ["gztext"]);
    let ip = itemfile_path_of(&item);
    assert_eq!(
        read_itemdata(&ip, true, MAX_ITEMDATA_BYTES).unwrap(),
        "compressed body"
    );
    // Re-index keeps gztext and suppresses auto-detected binary.
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    let after = one(&store, &registry, "project:G");
    assert_eq!(values(&after, "itemfile_type"), ["gztext"]);
}

#[test]
fn itemfile_type_conversion_and_untag_itemdata_work() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:T name:t.txt itemdata:\"abc\" itemfile_type:text",
    )
    .unwrap();
    let item = one(&store, &registry, "project:T");

    assert!(itemfile_path_of(&item).ends_with("t.txt"));

    // text -> gztext adds .gz to the slot filename
    tag(&store, &registry, "project:T", "itemfile_type:gztext").unwrap();
    let gz = one(&store, &registry, "project:T");
    assert_eq!(values(&gz, "itemfile_type"), ["gztext"]);
    let gz_path = itemfile_path_of(&gz);
    assert!(gz_path.ends_with("t.txt.gz"));
    assert_eq!(
        read_itemdata(&gz_path, true, MAX_ITEMDATA_BYTES).unwrap(),
        "abc"
    );

    // untag itemdata: on gztext keeps gztext and writes empty gzip
    untag(&store, &registry, "project:T", "itemdata:").unwrap();
    let emptied = one(&store, &registry, "project:T");
    assert_eq!(values(&emptied, "itemfile_type"), ["gztext"]);
    assert!(std::fs::metadata(itemfile_path_of(&emptied)).unwrap().len() > 0);
    assert_eq!(body_of(&emptied), "");

    // untag itemfile_type: errors
    assert!(untag(&store, &registry, "project:T", "itemfile_type:").is_err());

    // path: to a .gz file keeps the gzip and removes user itemfile_type
    let out_gz = root.join("out.txt.gz");
    tag(
        &store,
        &registry,
        "project:T",
        &format!("path:{}", out_gz.display()),
    )
    .unwrap();
    let restored = one(&store, &registry, "project:T");
    assert!(values(&restored, "itemfile_type").is_empty());
    assert!(out_gz.exists());

    // Re-housing external .gz detects as binary and refuses gztext conversion
    untag(&store, &registry, "project:T", "path:").unwrap();
    let rehoused = one(&store, &registry, "project:T");
    assert_eq!(values(&rehoused, "itemfile_type"), ["binary"]);
    assert!(
        tag(&store, &registry, "project:T", "itemfile_type:gztext").is_err()
    );
}

#[test]
fn itemdata_search_and_projection_work_on_demand() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:S1 name:s1.txt itemdata:\"hello world\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:S2 name:s2.txt itemdata:\"\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:S3 name:s3.txt itemfile_type:gztext itemdata:\"gzipped TODO\"",
    )
    .unwrap();

    // itemdata:* does not match empty body ""
    let non_empty = find(&store, &registry, "itemdata:*");
    let mut projects: Vec<String> = non_empty
        .iter()
        .flat_map(|i| values(i, "project"))
        .collect();
    projects.sort();
    assert_eq!(projects, ["S1", "S3"]);

    // Non-projection filter search keeps itemdata out of item.tags
    let todo = find(&store, &registry, "itemdata:*TODO*");
    assert_eq!(todo.len(), 1);
    assert_eq!(values(&todo[0], "project"), ["S3"]);
    assert!(todo[0].get_tag_value("itemdata").is_none());

    // Projection returns grouped itemdata text with item_count and item tags
    let proj_resp = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:S3 & itemdata:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(proj_resp.has_projection_results());
    assert_eq!(proj_resp.results.len(), 1);
    assert_eq!(proj_resp.results[0].raw_repr(), "gzipped TODO");
    assert_eq!(
        proj_resp.results[0]
            .item_count
            .as_ref()
            .map(|l| l.as_str())
            .as_deref(),
        Some("1")
    );
    let members = values(&proj_resp.results[0], "item");
    assert_eq!(members.len(), 1);
    assert!(members[0].starts_with("s3.txt#"), "got {members:?}");

    // Mixed OR returns a flat list (QUERY.md: Proj | TypedTag -> flat list)
    let mixed_resp = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:S1 | (project:S3 & itemdata:)",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(!mixed_resp.has_projection_results());
    let mut mixed_names: Vec<String> =
        mixed_resp.results.iter().map(|i| i.raw_repr()).collect();
    mixed_names.sort();
    assert_eq!(mixed_names, ["s1.txt", "s3.txt"]);
    for it in &mixed_resp.results {
        assert!(it.get_tag_value("itemdata").is_none());
    }

    // Single-key Projection filtered by itemdata: succeeds
    let proj_filtered = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project: & itemdata:*TODO*",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(proj_filtered.has_projection_results());
    assert_eq!(proj_filtered.results.len(), 1);
    assert_eq!(proj_filtered.results[0].raw_repr(), "S3");

    // Empty literal matches only empty body
    for query in ["itemdata: := \"\"", "itemdata:\"\"", "itemdata:''"] {
        let empty = find(&store, &registry, query);
        assert_eq!(empty.len(), 1, "{query}");
        assert_eq!(values(&empty[0], "project"), ["S2"], "{query}");
    }
    let filtered = find(&store, &registry, "project: & itemdata:\"\"");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].raw_repr(), "S2");
    tag(&store, &registry, "filename:a.txt", "set:\"\"").unwrap();
    tag(&store, &registry, "project:S1", "set:v").unwrap();
    let empty_tag = find(&store, &registry, "set:\"\"");
    assert_eq!(empty_tag.len(), 1);
    assert_eq!(empty_tag[0].raw_repr(), "a.txt");
    let ne_empty = find(&store, &registry, "itemdata: :^= \"\"");
    let mut ne_projects: Vec<String> =
        ne_empty.iter().flat_map(|i| values(i, "project")).collect();
    ne_projects.sort();
    assert_eq!(ne_projects, ["S1", "S3"]);
}

#[test]
fn replace_rejects_cross_type_itemdata_and_decal_excludes_it() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:A name:a1.txt itemfile_type:gztext itemdata:\"body\"",
    )
    .unwrap();
    assert!(ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Replace {
            old: "itemdata:*body*",
            new: "status:todo",
        },
        ttfm::edit::WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());

    // decal *: new::: carries over gztext
    ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Decal {
            from: "project:A",
            type_query: "*:",
            to: "new:::",
        },
        ttfm::edit::WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
    let copies = find(&store, &registry, "project:A");
    assert_eq!(copies.len(), 2);
    for c in &copies {
        assert_eq!(values(c, "itemfile_type"), ["gztext"]);
        assert_eq!(body_of(c), "body");
    }
}

#[test]
fn cli_note_escapes_globs_and_creates_an_itemfile() {
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir().unwrap();
    let ttfm_home = dir.path().canonicalize().unwrap().join(".ttfm");
    let store_dir = ttfm_home.join("db");
    std::fs::create_dir_all(&store_dir).unwrap();
    let registry = ttfm::tag::TagRegistry::with_standard();
    ttfm::indexing::Indexer::new(
        &ttfm::db::Store::open(&store_dir).unwrap(),
        &registry,
    )
    .initialize_tables()
    .unwrap();

    let memo = r#"TODO? [x] **bold** {1} "quoted" \slash"#;
    let out = std::process::Command::new(ttfm_bin)
        .env("TTFM_HOME", &ttfm_home)
        .args(["-y", "note", memo])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "note failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let store = ttfm::db::Store::open(&store_dir).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .initialize_tables()
        .unwrap();
    let items = find(&store, &registry, "itemfile_type:gztext");
    assert_eq!(items.len(), 1);
    assert_eq!(body_of(&items[0]), memo);
}

#[test]
fn batch_promotion_assigns_distinct_itemfile_ids() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "new::", "batch:yes name:one.txt").unwrap();
    tag(&store, &registry, "new::", "batch:yes name:two.txt").unwrap();
    tag(&store, &registry, "batch:yes", "itemdata:\"promoted\"").unwrap();

    let items = find(&store, &registry, "batch:yes");
    assert_eq!(items.len(), 2);
    assert_ne!(items[0].id, items[1].id);
    for it in &items {
        assert_eq!(it.item_kind, ItemKind::File);
        assert_eq!(values(it, "itemfile_type"), ["gztext"]);
        assert_eq!(body_of(it), "promoted");
    }
}

#[test]
fn multi_itemdata_and_snapshot_modify_injection_are_rejected() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    assert!(
        tag(&store, &registry, "new:::", "itemdata:\"a\" itemdata:\"b\"")
            .is_err()
    );
    assert!(tag(
        &store,
        &registry,
        "new:::",
        "itemfile_type:text itemfile_type:gztext itemdata:\"a\""
    )
    .is_err());
    assert!(tag(
        &store,
        &registry,
        "count(filename:a.txt)",
        "item_kind:type definition:hack"
    )
    .is_err());
    assert!(tag(
        &store,
        &registry,
        "count(filename:a.txt)",
        "itemdata:\"override\""
    )
    .is_err());
}

#[test]
fn itemdata_or_and_difference_evaluate_non_itemdata_subtrees_exactly() {
    let (store, registry, _d, _root) = setup(&["small.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:O1 name:o1.txt itemdata:\"has TODO\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:O2 name:o2.txt itemdata:\"plain\"",
    )
    .unwrap();

    // OR with non-itemdata predicate: only small.txt and o1.txt match
    let or_hits =
        find(&store, &registry, "filename:small.txt | itemdata:*TODO*");
    let mut names: Vec<String> = or_hits.iter().map(|i| i.raw_repr()).collect();
    names.sort();
    assert_eq!(names, ["o1.txt", "small.txt"]);

    // Difference with compound RHS: o2.txt stays, o1.txt excluded
    let diff_hits = find(
        &store,
        &registry,
        "itemfile_type:gztext - (itemdata:*TODO* & project:O1)",
    );
    let diff_names: Vec<String> =
        diff_hits.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(diff_names, ["o2.txt"]);

    for (query, expected) in [
        (
            "filename:small.txt | itemdata:*TODO* & project:",
            vec!["o1.txt", "small.txt"],
        ),
        (
            "itemdata:*TODO* & project: | itemdata:*plain*",
            vec!["o1.txt", "o2.txt"],
        ),
        (
            "itemfile_type:gztext - (itemdata:*TODO* & project:)",
            vec!["o2.txt"],
        ),
        (
            "filename:small.txt | \
             ((itemdata:*TODO* & project:) | (itemdata:*plain* & name:))",
            vec!["o1.txt", "o2.txt", "small.txt"],
        ),
        (
            "itemdata: & (filename:small.txt | itemdata:*TODO* & project:)",
            vec!["has TODO"],
        ),
    ] {
        let hits = find(&store, &registry, query);
        let mut names: Vec<_> = hits.iter().map(|i| i.raw_repr()).collect();
        names.sort();
        assert_eq!(names, expected, "{query}");
    }

    let unsupported = "filename:small.txt | \
         ((itemdata:*TODO* & project:) -: (itemdata:*plain* & project:))";
    let options = ttfm::search::SearchOptions::default();
    let found =
        ttfm::search::search_nowarn(&store, &registry, unsupported, options);
    assert!(format!("{:#}", found.err().unwrap()).contains("unsupported"));
}

#[test]
fn batch_skips_unsupported_item_completely_without_writing_other_tags() {
    let (store, registry, _d, _root) = setup(&["reg.txt"]);
    tag(&store, &registry, "filename:reg.txt", "mixed:yes").unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "mixed:yes name:note.txt itemdata:\"old\"",
    )
    .unwrap();

    // Mixed batch: reg.txt is skipped with warning (neither itemdata nor status written)
    tag(
        &store,
        &registry,
        "mixed:yes",
        "itemdata:\"updated\" status:done",
    )
    .unwrap();
    let reg = one(&store, &registry, "filename:reg.txt");
    assert!(values(&reg, "status").is_empty());
    let note = one(&store, &registry, "name:note.txt");
    assert_eq!(values(&note, "status"), ["done"]);
    assert_eq!(body_of(&note), "updated");
}

#[test]
fn or_query_with_itemdata_keeps_volatile_matches() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "proj:Alpha").unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "name:m.txt itemdata:\"findme\"",
    )
    .unwrap();

    // Unregistered tag def is Volatile; OR with itemdata: must retain it.
    let hits =
        find(&store, &registry, "tag:\"proj:Alpha\" | itemdata:*findme*");
    let mut reprs: Vec<String> = hits.iter().map(|i| i.raw_repr()).collect();
    reprs.sort();
    assert_eq!(reprs, ["m.txt", "proj:Alpha"]);
}

#[test]
fn partial_failure_converting_gztext_preserves_failed_item_type() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "conv:yes name:ok.txt itemfile_type:gztext itemdata:\"good\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "conv:yes name:bad.txt itemfile_type:gztext itemdata:\"temp\"",
    )
    .unwrap();
    let bad = one(&store, &registry, "name:bad.txt");
    let bad_path = itemfile_path_of(&bad);
    std::fs::write(&bad_path, b"not valid gzip bytes").unwrap();

    assert!(tag(&store, &registry, "conv:yes", "itemfile_type:text").is_err());
    // Planning validates source itemfiles upfront, so neither ok.txt nor bad.txt changed.
    let ok_after = one(&store, &registry, "name:ok.txt");
    assert_eq!(values(&ok_after, "itemfile_type"), ["gztext"]);
    let bad_after = one(&store, &registry, "name:bad.txt");
    assert_eq!(values(&bad_after, "itemfile_type"), ["gztext"]);
}

#[test]
fn binary_itemfile_skips_in_batch_and_errors_when_single() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let bin = root.join("raw.bin");
    std::fs::write(&bin, [0xff, 0x00, 0xfe]).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    untag(&store, &registry, "filename:raw.bin", "path:").unwrap();
    tag(&store, &registry, "name:raw.bin", "mixbin:yes").unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "mixbin:yes name:txt.txt itemdata:\"hi\" itemfile_type:text",
    )
    .unwrap();

    // Single explicit target errors
    assert!(
        tag(&store, &registry, "name:raw.bin", "itemfile_type:gztext").is_err()
    );
    // Mixed batch skips binary with warning and converts txt.txt cleanly
    tag(&store, &registry, "mixbin:yes", "itemfile_type:gztext").unwrap();
    assert_eq!(
        values(&one(&store, &registry, "name:raw.bin"), "itemfile_type"),
        ["binary"]
    );
    assert_eq!(
        values(&one(&store, &registry, "name:txt.txt"), "itemfile_type"),
        ["gztext"]
    );
}

#[test]
fn batch_binary_skip_does_not_mutate_mtime() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let bin = root.join("raw.bin");
    std::fs::write(&bin, [0xff, 0x00, 0xfe]).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    untag(&store, &registry, "filename:raw.bin", "path:").unwrap();
    tag(&store, &registry, "name:raw.bin", "mixbin2:yes").unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "mixbin2:yes name:txt2.txt itemdata:\"hi\" itemfile_type:text",
    )
    .unwrap();

    let bin_path = itemfile_path_of(&one(&store, &registry, "name:raw.bin"));
    let orig_mtime = std::fs::metadata(&bin_path).unwrap().modified().unwrap();

    tag(
        &store,
        &registry,
        "mixbin2:yes",
        "itemfile_type:gztext mtime:2020-01-01",
    )
    .unwrap();

    let after_bin_mtime =
        std::fs::metadata(&bin_path).unwrap().modified().unwrap();
    assert_eq!(
        after_bin_mtime, orig_mtime,
        "skipped binary itemfile must not have its mtime mutated"
    );
    let txt = one(&store, &registry, "name:txt2.txt");
    let txt_path = itemfile_path_of(&txt);
    assert_eq!(body_of(&txt), "hi");
    let txt_mtime = std::fs::metadata(&txt_path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let target_2020 = chrono::NaiveDate::from_ymd_opt(2020, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp() as u64;
    assert!(
        txt_mtime.abs_diff(target_2020) <= 86400,
        "txt2.txt mtime should be set near 2020-01-01, got {txt_mtime}"
    );
}

#[test]
fn itemdata_and_itemfile_type_preserve_explicit_mtime() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    let target_2020 = chrono::NaiveDate::from_ymd_opt(2020, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp() as u64;
    let assert_near_2020 = |path: &std::path::Path, label: &str| {
        let secs = std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            secs.abs_diff(target_2020) <= 86400,
            "{label}: mtime should be near 2020-01-01, got {secs}"
        );
    };

    // 1. Existing itemfile: itemdata + mtime
    tag(&store, &registry, "new:::", "name:m1.txt itemdata:\"old\"").unwrap();
    tag(
        &store,
        &registry,
        "name:m1.txt",
        "itemdata:\"new\" mtime:2020-01-01",
    )
    .unwrap();
    let m1 = one(&store, &registry, "name:m1.txt");
    let m1_path = itemfile_path_of(&m1);
    assert_eq!(body_of(&m1), "new");
    assert_near_2020(&m1_path, "existing itemdata+mtime");

    // 2. Existing itemfile: itemfile_type conversion + mtime
    tag(
        &store,
        &registry,
        "new:::",
        "name:m2.txt itemdata:\"conv\" itemfile_type:text",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "name:m2.txt",
        "itemfile_type:gztext mtime:2020-01-01",
    )
    .unwrap();
    let m2 = one(&store, &registry, "name:m2.txt");
    assert_eq!(values(&m2, "itemfile_type"), ["gztext"]);
    let m2_path = itemfile_path_of(&m2);
    assert_eq!(
        read_itemdata(&m2_path, true, MAX_ITEMDATA_BYTES).unwrap(),
        "conv"
    );
    assert_near_2020(&m2_path, "itemfile_type+mtime");

    // 3. Promoting item_kind:item via itemdata + mtime
    tag(&store, &registry, "new::", "name:m3.txt").unwrap();
    tag(
        &store,
        &registry,
        "name:m3.txt",
        "itemdata:\"promo\" mtime:2020-01-01",
    )
    .unwrap();
    let m3 = one(&store, &registry, "name:m3.txt");
    assert_eq!(m3.item_kind, ItemKind::File);
    let m3_path = itemfile_path_of(&m3);
    assert_eq!(body_of(&m3), "promo");
    assert_near_2020(&m3_path, "promotion itemdata+mtime");
}

#[test]
fn batch_path_and_itemdata_on_multiple_regular_files_aborts() {
    let (store, registry, _d, root) = setup(&["r1.txt", "r2.txt"]);
    tag(&store, &registry, "filename:r1.txt", "grp:both").unwrap();
    tag(&store, &registry, "filename:r2.txt", "grp:both").unwrap();
    let dst = root.join("moved.txt");
    let err = tag(
        &store,
        &registry,
        "grp:both",
        &format!("path:{} itemdata:\"x\"", dst.display()),
    );
    assert!(
        err.is_err(),
        "combining path: and itemdata: must always abort even in a batch"
    );
}

#[test]
fn cache_hit_pagination_does_not_duplicate_warnings() {
    let (store, registry, _d, _root) = setup(&["f1.txt", "f2.txt"]);
    let warn_q = "extension:txt | width:>height:";
    let cid = "test-no-dup-warn";
    ttfm::search::run_cache_worker(store.db_dir.clone(), cid, warn_q).unwrap();

    let mut w_once = Vec::new();
    let _ = ttfm::query::parser::parse(warn_q, &mut w_once).unwrap();
    assert!(!w_once.is_empty(), "expected parse warning for {warn_q}");

    let mut w_cached = Vec::new();
    let resp = ttfm::search::search(
        &store,
        &registry,
        warn_q,
        ttfm::search::SearchOptions {
            n: Some(1),
            offset: Some(0),
            cid: Some(cid.to_string()),
            cache: true,
            ..Default::default()
        },
        &mut w_cached,
    )
    .unwrap();
    assert_eq!(resp.cid.as_deref(), Some(cid));
    assert!(resp.progress.is_done, "expected cache hit");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(
        w_cached.len(),
        w_once.len(),
        "cache hit must parse/warn exactly once, got {w_cached:?} vs {w_once:?}"
    );
}

#[test]
fn or_query_short_circuits_corrupt_gztext_on_non_external_match() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:SAFE name:safe.txt itemfile_type:gztext itemdata:\"ok\"",
    )
    .unwrap();
    let safe_path = itemfile_path_of(&one(&store, &registry, "project:SAFE"));
    std::fs::write(&safe_path, b"corrupt gzip bytes").unwrap();

    let mut warnings = Vec::new();
    let resp = ttfm::search::search(
        &store,
        &registry,
        "project:SAFE | itemdata:*TODO*",
        ttfm::search::SearchOptions::default(),
        &mut warnings,
    )
    .unwrap();
    assert_eq!(resp.results.len(), 1);
    assert_eq!(values(&resp.results[0], "project"), ["SAFE"]);
    assert!(
        warnings.is_empty(),
        "short-circuited OR must not warn/read corrupt itemfile: {warnings:?}"
    );

    // Strict edit mode must also succeed when matched by non-external branch.
    tag(
        &store,
        &registry,
        "project:SAFE | itemdata:*TODO*",
        "safe_ok:true",
    )
    .unwrap();
    assert_eq!(
        values(&one(&store, &registry, "project:SAFE"), "safe_ok"),
        ["TRUE"]
    );
}

#[test]
fn snapshot_save_preserves_nest_nvalue() {
    let (store, registry, _d, root) = setup(&["n1.txt"]);
    std::fs::write(root.join("n1.txt"), vec![b'x'; 128]).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    tag(&store, &registry, "filename:n1.txt", "projn:NP").unwrap();

    tag(&store, &registry, "projn: &: sum(size:)", "saved:nest").unwrap();
    let saved = one(&store, &registry, "saved:nest");
    assert_eq!(values(&saved, "itemfile_type"), ["gztext"]);
    let body = body_of(&saved);
    assert!(
        body.contains("NP") && body.contains(" - "),
        "saved Nest snapshot must include both key and nvalue, got {body:?}"
    );
}

#[test]
fn or_query_edit_capture_binds_itemdata_when_both_branches_match() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:SAFE name:cap.txt itemdata:\"hello TODO\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "itemdata:*TODO* | project:SAFE",
        "memo:{1}",
    )
    .unwrap();
    assert_eq!(
        values(&one(&store, &registry, "name:cap.txt"), "memo"),
        ["hello "]
    );
}

#[test]
fn or_query_projection_branch_formats_when_both_branches_match() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:P1 project:P2 name:both.txt itemdata:\"proj body\"",
    )
    .unwrap();
    // QUERY.md: Proj | TypedTag returns a flat list even when both branches hit
    let resp = ttfm::search::search_nowarn(
        &store,
        &registry,
        "(project:P1 & itemdata:) | project:P2",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(resp.results.len(), 1);
    assert!(!resp.has_projection_results());
    assert_eq!(resp.results[0].raw_repr(), "both.txt");
}

#[test]
fn difference_with_non_external_rhs_skips_reading_excluded_corrupt_itemfile() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:EXCL name:excl.txt itemfile_type:gztext itemdata:\"ok\"",
    )
    .unwrap();
    let excl_path = itemfile_path_of(&one(&store, &registry, "project:EXCL"));
    std::fs::write(&excl_path, b"corrupt gzip bytes").unwrap();

    let mut warnings = Vec::new();
    let resp = ttfm::search::search(
        &store,
        &registry,
        "itemdata:*TODO* - project:EXCL",
        ttfm::search::SearchOptions::default(),
        &mut warnings,
    )
    .unwrap();
    assert!(resp.results.is_empty());
    assert!(
        warnings.is_empty(),
        "excluded corrupt itemfile must not warn: {warnings:?}"
    );

    tag(
        &store,
        &registry,
        "itemdata:*TODO* - project:EXCL",
        "hit:true",
    )
    .unwrap();
}

#[test]
fn itemdata_rejects_nul_byte_and_invalid_glob() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    assert!(tag(&store, &registry, "new:::", "itemdata:\"a\0b\"").is_err());
    assert!(ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata:[abc",
        ttfm::search::SearchOptions::default(),
    )
    .is_err());
}

#[test]
fn test_search_itemdata_does_not_create_info_toml() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("db");
    let store = ttfm::db::Store::open(&db_dir).unwrap();
    let registry = ttfm::tag::TagRegistry::with_standard();
    ttfm::indexing::Indexer::new(&store, &registry)
        .initialize_tables()
        .unwrap();
    let info_path = store.db_dir.join("info.toml");
    if info_path.exists() {
        std::fs::remove_file(&info_path).unwrap();
    }
    let mut warnings = Vec::new();
    let resp = ttfm::search::search(
        &store,
        &registry,
        "itemdata:*",
        ttfm::search::SearchOptions::default(),
        &mut warnings,
    )
    .unwrap();
    assert!(resp.results.is_empty());
    assert!(
        !info_path.exists(),
        "read-only itemdata search must not create db/info.toml"
    );
}

#[test]
fn test_search_options_strict_external_and_attach_external_are_independent() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:OK name:ok.txt itemdata:\"hello world\"",
    )
    .unwrap();
    let ok_id = one(&store, &registry, "project:OK").id;
    tag(
        &store,
        &registry,
        "new:::",
        "project:BAD name:bad.txt itemfile_type:gztext itemdata:\"tmp\"",
    )
    .unwrap();
    let bad_path = itemfile_path_of(&one(&store, &registry, "project:BAD"));
    std::fs::write(&bad_path, b"corrupt gzip").unwrap();

    // Non-strict + attach: warns & skips corrupt gztext, attaches text body
    let mut warnings = Vec::new();
    let resp = ttfm::search::search(
        &store,
        &registry,
        "itemdata:*hello*",
        ttfm::search::SearchOptions {
            cache: false,
            strict_external: false,
            attach_external: true,
            ..Default::default()
        },
        &mut warnings,
    )
    .unwrap();
    assert!(!warnings.is_empty());
    assert_eq!(resp.results.len(), 1);
    assert_eq!(
        resp.results[0].get_tag_value("itemdata").as_deref(),
        Some("hello world")
    );

    // Strict + no attach: errors on corrupt gztext
    assert!(ttfm::search::search(
        &store,
        &registry,
        "itemdata:*hello*",
        ttfm::search::SearchOptions {
            cache: false,
            strict_external: true,
            attach_external: false,
            ..Default::default()
        },
        &mut Vec::new(),
    )
    .is_err());

    // Strict + no attach on readable item: succeeds without attaching itemdata
    let resp = ttfm::search::search(
        &store,
        &registry,
        &format!("item_id:{ok_id} & itemdata:*hello*"),
        ttfm::search::SearchOptions {
            cache: false,
            strict_external: true,
            attach_external: false,
            ..Default::default()
        },
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(resp.results.len(), 1);
    assert!(resp.results[0].get_tag_value("itemdata").is_none());
}

#[test]
fn eval_q_itemdata_propagates_warnings_for_corrupt_gztext() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:OK name:ok.txt itemdata:\"findme\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:BAD name:bad.txt itemfile_type:gztext itemdata:\"tmp\"",
    )
    .unwrap();
    let bad_path = itemfile_path_of(&one(&store, &registry, "project:BAD"));
    std::fs::write(&bad_path, b"corrupt gzip").unwrap();

    let mut warnings = Vec::new();
    let resp = ttfm::search::search(
        &store,
        &registry,
        "q(itemdata:*)",
        ttfm::search::SearchOptions::default(),
        &mut warnings,
    )
    .unwrap();
    assert_eq!(resp.results.len(), 1);
    assert_eq!(values(&resp.results[0], "project"), ["OK"]);
    assert!(
        !warnings.is_empty(),
        "q(itemdata:*) must propagate corrupt gztext warning"
    );
}

#[test]
fn untag_itemdata_reports_cleared_count() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:CLR name:clr.txt itemdata:\"body\"",
    )
    .unwrap();
    let resp = untag(&store, &registry, "project:CLR", "itemdata:").unwrap();
    assert_eq!(resp.cleared_itemdata, 1);
}

#[test]
fn itemdata_set_ops_and_grouped_projection_match_spec() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:alpha name:d1.txt itemdata:\"dup\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:alpha name:d2.txt itemdata:\"dup\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:beta name:t1.txt itemdata:\"beta TODO\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:beta name:t2.txt itemdata:\"beta\"",
    )
    .unwrap();

    // D1: duplicate itemdata bodies group into 1 Projection item
    let proj = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:alpha & itemdata:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(proj.has_projection_results());
    assert_eq!(proj.results.len(), 1);
    assert_eq!(proj.results[0].raw_repr(), "dup");
    assert_eq!(proj.results[0].item_count.as_ref().unwrap().as_str(), "2");

    // S2: Projection set operations
    let union = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata: | project:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(union.has_projection_results());
    let mut u_labels: Vec<String> =
        union.results.iter().map(|i| i.raw_repr()).collect();
    u_labels.sort();
    assert_eq!(u_labels, ["alpha", "beta", "beta TODO", "dup"]);

    let inter = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata: & project:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(inter.has_projection_results());
    assert_eq!(inter.results.len(), 1);
    assert_eq!(inter.results[0].raw_repr(), "beta");

    let except = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata: -: project:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(except.has_projection_results());
    let mut e_labels: Vec<String> =
        except.results.iter().map(|i| i.raw_repr()).collect();
    e_labels.sort();
    assert_eq!(e_labels, ["beta TODO", "dup"]);

    let itemfile_inter = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata: & itemfile:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(itemfile_inter.results.is_empty());

    // S2: SQL single-key Projection minus external predicate
    let proj_diff = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project: - itemdata:*TODO*",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(proj_diff.has_projection_results());
    let mut pd_labels: Vec<String> =
        proj_diff.results.iter().map(|i| i.raw_repr()).collect();
    pd_labels.sort();
    assert_eq!(pd_labels, ["alpha", "beta"]);

    // S3: TypedTag | Projection returns a flat list
    let mixed_or = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project:alpha | itemdata:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(!mixed_or.has_projection_results());
    let mut mo_names: Vec<String> =
        mixed_or.results.iter().map(|i| i.raw_repr()).collect();
    mo_names.sort();
    assert_eq!(mo_names, ["d1.txt", "d2.txt", "t1.txt", "t2.txt"]);

    let mixed_or_rev = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata:*TODO* | project:",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(!mixed_or_rev.has_projection_results());
    assert_eq!(mixed_or_rev.results.len(), 4);
}

#[test]
fn result_snapshot_consolidates_projection_rows_into_one_itemfile() {
    let (store, registry, _d, _root) = setup(&["a.txt", "b.txt", "c.txt"]);
    tag(&store, &registry, "filename:a.txt", "grp:one").unwrap();
    tag(&store, &registry, "filename:b.txt", "grp:one").unwrap();
    tag(&store, &registry, "filename:c.txt", "grp:two").unwrap();

    tag(&store, &registry, "grp:", "kind:report").unwrap();
    let saved = find(&store, &registry, "kind:report");
    assert_eq!(saved.len(), 1, "expected 1 consolidated snapshot itemfile");
    assert_eq!(values(&saved[0], "itemfile_type"), ["gztext"]);
    assert_eq!(values(&saved[0], "query"), ["grp:"]);
    let body = body_of(&saved[0]);
    assert!(body.contains(":one (2 items)"), "got {body:?}");
    assert!(body.contains("a.txt#"), "got {body:?}");
    assert!(body.contains("b.txt#"), "got {body:?}");
    assert!(body.contains(":two (1 items)"), "got {body:?}");
    assert!(body.contains("c.txt#"), "got {body:?}");
}

#[test]
fn itemdata_multivalue_capture_uses_replace_conflict_resolution() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "name:mv.txt itemdata:\"init\" topic:beta topic:alpha",
    )
    .unwrap();
    let base_opts = ttfm::edit::WriteOptions::noconfirm();

    // abort (default with -y) errors
    assert!(ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:mv.txt & topic:*",
            edit_query: Some("itemdata:{1}"),
        },
        base_opts.clone(),
        &mut Vec::new(),
    )
    .is_err());

    // serial errors for Replace tags
    assert!(ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:mv.txt & topic:*",
            edit_query: Some("itemdata:{1}"),
        },
        base_opts
            .clone()
            .on_conflict(ttfm::config::ConflictPolicy::Serial),
        &mut Vec::new(),
    )
    .is_err());

    // skip leaves body untouched and sets has_skipped
    let skip_resp = ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:mv.txt & topic:*",
            edit_query: Some("itemdata:{1}"),
        },
        base_opts
            .clone()
            .on_conflict(ttfm::config::ConflictPolicy::Skip),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(skip_resp.has_skipped);
    let mv_body = || body_of(&one(&store, &registry, "name:mv.txt"));
    assert_eq!(mv_body(), "init");

    // first chooses lexicographically first candidate ("alpha")
    ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:mv.txt & topic:*",
            edit_query: Some("itemdata:{1}"),
        },
        base_opts.on_conflict(ttfm::config::ConflictPolicy::First),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(mv_body(), "alpha");

    // interactive choice [2] picks "beta"
    let mut input = std::io::Cursor::new(b"2\ny\n");
    let mut output = Vec::new();
    ttfm::edit::edit_with_io(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:mv.txt & topic:*",
            edit_query: Some("itemdata:{1}"),
        },
        ttfm::edit::WriteOptions::interactive(),
        &mut Vec::new(),
        &mut input,
        &mut output,
    )
    .unwrap();
    let prompt_text = String::from_utf8(output).unwrap();
    assert!(prompt_text.contains("[1] alpha"), "got {prompt_text}");
    assert!(prompt_text.contains("[2] beta"), "got {prompt_text}");
    assert_eq!(mv_body(), "beta");

    // Identical captures deduplicate without prompting
    tag(&store, &registry, "name:mv.txt", "dup1:same dup2:same").unwrap();
    let mut input_y = std::io::Cursor::new(b"y\n");
    let mut output_y = Vec::new();
    ttfm::edit::edit_with_io(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:mv.txt & (dup1:* | dup2:*)",
            edit_query: Some("itemdata:{1}"),
        },
        ttfm::edit::WriteOptions::interactive(),
        &mut Vec::new(),
        &mut input_y,
        &mut output_y,
    )
    .unwrap();
    let out_str = String::from_utf8(output_y).unwrap();
    assert!(!out_str.contains("Multiple candidate"), "got {out_str}");
    assert_eq!(mv_body(), "same");
}

#[test]
fn decal_warns_and_marks_skipped_when_no_transferable_types() {
    let (store, registry, _d, _root) = setup(&["dst.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "name:src.txt itemdata:\"body\"",
    )
    .unwrap();
    for tq in ["itemdata:", "itemfile_type:"] {
        let mut warnings = Vec::new();
        let resp = ttfm::edit::edit(
            &store,
            &registry,
            ttfm::edit::EditOp::Decal {
                from: "name:src.txt",
                type_query: tq,
                to: "filename:dst.txt",
            },
            ttfm::edit::WriteOptions::noconfirm(),
            &mut warnings,
        )
        .unwrap();
        assert!(resp.has_skipped, "expected has_skipped for {tq}");
        assert!(
            !warnings.is_empty(),
            "expected warning for skipped type {tq}"
        );
    }
}

#[test]
fn tag_itemdata_projection_saves_snapshot_and_rejects_itemdata_edit() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:P1 name:s1.txt itemdata:\"body TODO\"",
    )
    .unwrap();

    // C1: tag 'itemdata:' 'itemdata:"x"' must error without overwriting s1.txt
    assert!(tag(&store, &registry, "itemdata:", "itemdata:\"x\"").is_err());
    let s1 = one(&store, &registry, "name:s1.txt");
    assert_eq!(body_of(&s1), "body TODO");

    // C1: tag 'itemdata:' 'saved:snap' creates 1 snapshot itemfile
    tag(&store, &registry, "itemdata:", "saved:snap").unwrap();
    let snaps = find(&store, &registry, "saved:snap");
    assert_eq!(snaps.len(), 1);
    assert_eq!(values(&snaps[0], "itemfile_type"), ["gztext"]);
    assert!(values(&one(&store, &registry, "name:s1.txt"), "saved").is_empty());

    // C1: tag 'project: & itemdata:*TODO*' 'saved:proj' creates 1 snapshot
    tag(
        &store,
        &registry,
        "project: & itemdata:*TODO*",
        "saved:proj",
    )
    .unwrap();
    let p_snaps = find(&store, &registry, "saved:proj");
    assert_eq!(p_snaps.len(), 1);
    assert_eq!(values(&p_snaps[0], "itemfile_type"), ["gztext"]);
}

#[test]
fn nested_difference_with_itemdata_does_not_panic() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:keep name:k.txt itemdata:\"has TODO\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:drop status:old name:d.txt itemdata:\"has TODO\"",
    )
    .unwrap();

    let r1 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "(project: - status:old) & itemdata:*TODO*",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert_eq!(r1.results.len(), 1);
    assert_eq!(r1.results[0].raw_repr(), "keep");

    let r2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "(project: - status:old) - itemdata:*TODO*",
        ttfm::search::SearchOptions::default(),
    )
    .unwrap();
    assert!(r2.results.is_empty());
}

#[test]
fn itemdata_queries_respect_order_and_short() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:P1 name:small.txt itemdata:\"a TODO\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:P2 name:large.txt itemdata:\"longer body TODO\"",
    )
    .unwrap();
    let parse_order = |s: &str| vec![s.parse::<ttfm::types::Order>().unwrap()];

    let asc = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata:*TODO*",
        ttfm::search::SearchOptions {
            order: parse_order("size: ::asc"),
            ..Default::default()
        },
    )
    .unwrap();
    let asc_names: Vec<String> =
        asc.results.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(asc_names, ["small.txt", "large.txt"]);

    let desc = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata:*TODO*",
        ttfm::search::SearchOptions {
            order: parse_order("size: ::desc"),
            ..Default::default()
        },
    )
    .unwrap();
    let desc_names: Vec<String> =
        desc.results.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(desc_names, ["large.txt", "small.txt"]);

    let proj_desc = ttfm::search::search_nowarn(
        &store,
        &registry,
        "project: & itemdata:*TODO*",
        ttfm::search::SearchOptions {
            order: parse_order("project: ::desc"),
            short: true,
            ..Default::default()
        },
    )
    .unwrap();
    let proj_names: Vec<String> =
        proj_desc.results.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(proj_names, ["P2", "P1"]);
    assert!(proj_desc.results[0].tags.entries.is_empty());

    let r1 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata:",
        ttfm::search::SearchOptions {
            order: parse_order("random"),
            seed: ttfm::types::Seed::Value(42),
            short: true,
            ..Default::default()
        },
    )
    .unwrap();
    let r2 = ttfm::search::search_nowarn(
        &store,
        &registry,
        "itemdata:",
        ttfm::search::SearchOptions {
            order: parse_order("random"),
            seed: ttfm::types::Seed::Value(42),
            short: true,
            ..Default::default()
        },
    )
    .unwrap();
    let l1: Vec<String> = r1.results.iter().map(|i| i.raw_repr()).collect();
    let l2: Vec<String> = r2.results.iter().map(|i| i.raw_repr()).collect();
    assert_eq!(l1, l2);
    assert!(r1.results.iter().all(|i| i.tags.entries.is_empty()));
}

#[test]
fn itemfile_conflict_skip_respects_fs_only_and_sets_has_skipped() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "name:sk.txt itemdata:\"init\" topic:one topic:two",
    )
    .unwrap();
    let opts = ttfm::edit::WriteOptions::noconfirm()
        .on_conflict(ttfm::config::ConflictPolicy::Skip)
        .skip_scope(ttfm::config::SkipScope::FsOnly);
    let resp = ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "name:sk.txt & topic:*",
            edit_query: Some("itemdata:{1} status:done"),
        },
        opts,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(resp.has_skipped);
    let item = one(&store, &registry, "name:sk.txt");
    assert_eq!(values(&item, "status"), ["done"]);
    assert_eq!(body_of(&item), "init");
}

#[test]
fn parenthesized_itemdata_projection_comparison_filters_by_context() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:A name:hit.txt itemdata:\"hello\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:B name:miss.txt itemdata:\"hello\"",
    )
    .unwrap();
    let hits = find(&store, &registry, r#"(project:A & itemdata:) := "hello""#);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].raw_repr(), "hit.txt");
}

#[test]
fn eval_and_decal_to_itemdata_abort_on_corrupt_gztext() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        "project:SRC name:ok.txt itemdata:\"target\"",
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "project:BAD name:bad.txt itemfile_type:gztext itemdata:\"tmp\"",
    )
    .unwrap();
    let bad_path = itemfile_path_of(&one(&store, &registry, "project:BAD"));
    std::fs::write(&bad_path, b"corrupt gzip").unwrap();

    assert!(tag(&store, &registry, "q(itemdata:*)", "eval_hit:yes").is_err());
    assert!(ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Decal {
            from: "project:SRC",
            type_query: "project:",
            to: "itemdata:*target*",
        },
        ttfm::edit::WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .is_err());
}

#[test]
fn cli_search_short_sends_warnings_to_stderr_only() {
    let ttfm_bin = env!("CARGO_BIN_EXE_ttfm");
    let dir = tempfile::tempdir().unwrap();
    let ttfm_home = dir.path().canonicalize().unwrap().join(".ttfm");
    let store_dir = ttfm_home.join("db");
    std::fs::create_dir_all(&store_dir).unwrap();
    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&store_dir).unwrap();
    ttfm::indexing::Indexer::new(&store, &registry)
        .initialize_tables()
        .unwrap();
    tag(&store, &registry, "new:::", "name:ok.txt itemdata:\"good\"").unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        "name:bad.txt itemfile_type:gztext itemdata:\"tmp\"",
    )
    .unwrap();
    let bad_path = itemfile_path_of(&one(&store, &registry, "name:bad.txt"));
    std::fs::write(&bad_path, b"corrupt gzip").unwrap();

    let out = std::process::Command::new(ttfm_bin)
        .env("TTFM_HOME", &ttfm_home)
        .args(["search", "--short", "itemdata:*"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !stdout.contains("Warning:") && !stdout.contains('\x1b'),
        "stdout polluted: {stdout:?}"
    );
    assert!(
        stderr.contains("Warning:"),
        "missing stderr warning: {stderr:?}"
    );
}

#[test]
fn search_itemdata_exact_double_backslash_matches_literally() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        r#"name:one.txt itemdata:"a\\b""#,
    )
    .unwrap();
    tag(
        &store,
        &registry,
        "new:::",
        r#"name:two.txt itemdata:"a\\\\b""#,
    )
    .unwrap();
    let hits = find(&store, &registry, r#"itemdata:"a\\\\b""#);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].raw_repr(), "two.txt");
}

#[test]
fn tag_type_projection_does_not_persist_builtin_item_tag() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(&store, &registry, "filename:a.txt", "mytype:val").unwrap();
    tag(&store, &registry, "type:mytype", "rank:10").unwrap();
    let rows: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM _oneview WHERE type = 'item'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "builtin item projection tag must not be persisted");
}

#[test]
fn decal_gztext_to_new_itemfile_does_not_list_itemfile_type_as_skipped() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    tag(
        &store,
        &registry,
        "new:::",
        r#"project:src name:note.txt itemfile_type:gztext itemdata:"hello""#,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    ttfm::edit::edit_with_io(
        &store,
        &registry,
        ttfm::edit::EditOp::Decal {
            from: "project:src",
            type_query: "*:",
            to: "new:::",
        },
        ttfm::edit::WriteOptions::interactive(),
        &mut warnings,
        &mut b"y\n".as_slice(),
        &mut out,
    )
    .unwrap();
    let prompt = String::from_utf8(out).unwrap();
    assert!(
        !prompt.contains("itemfile_type"),
        "itemfile_type must not be listed as skipped on new::: copy: {prompt}"
    );
    assert!(
        prompt.contains("itemdata"),
        "itemdata should remain listed as skipped: {prompt}"
    );
}

fn printed_table(
    store: &ttfm::db::Store,
    registry: &ttfm::tag::TagRegistry,
    query: &str,
) -> String {
    let response =
        ttfm::search::search_nowarn(store, registry, query, Default::default())
            .unwrap();
    let mut out = Vec::new();
    print_results_with_options(
        store,
        registry,
        &response,
        query,
        100,
        &mut out,
        FormatOptions {
            wide: true,
            ..Default::default()
        },
    );
    console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned()
}

#[test]
fn result_table_shows_the_start_of_itemdata() {
    let (store, registry, _d, _root) = setup(&["a.txt"]);
    let long = "あいうえおかきくけこさしすせそたちつてとな";
    for (name, edit) in [
        ("short", "itemdata:\"買い物\n牛乳\"".to_string()),
        ("plain", "itemdata:abc itemfile_type:text".to_string()),
        ("long", format!("itemdata:\"{long}\"")),
        ("bin", "itemdata::base64(AAEC)".to_string()),
        ("empty", "itemdata:\"\"".to_string()),
        ("lost", "itemdata:gone".to_string()),
    ] {
        tag(&store, &registry, "new:::", &format!("name:{name} {edit}"))
            .unwrap();
    }
    let lost = one(&store, &registry, "name:lost");
    std::fs::remove_file(itemfile_path_of(&lost)).unwrap();

    let table = printed_table(&store, &registry, "itemfile:*");
    let header = table.lines().find(|l| l.starts_with("item_id")).unwrap();
    let columns: Vec<&str> = header.split_whitespace().take(6).collect();
    assert_eq!(
        columns,
        ["item_id", "name", "size", "mtime", "item_kind", "itemdata"]
    );
    let cell = |name: &str| {
        let row = table
            .lines()
            .find(|l| l.split_whitespace().nth(1) == Some(name))
            .unwrap();
        row.split_whitespace().nth(6).unwrap().to_string()
    };
    assert_eq!(cell("short"), r"買い物\n牛乳");
    assert_eq!(cell("plain"), "abc");
    assert_eq!(cell("long"), "あいうえおかきくけこさしすせそたちつてと…");
    assert_eq!(cell("bin"), "(binary)");
    assert_eq!(cell("lost"), "(unreadable)");
    let next_column = one(&store, &registry, "name:empty")
        .get_tag_value("file_id")
        .unwrap();
    assert_eq!(cell("empty"), next_column);

    let regular = printed_table(&store, &registry, "extension:txt");
    assert!(regular.contains("a.txt"));
    assert!(!regular.contains("itemdata"));
}
