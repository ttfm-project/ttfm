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

use crate::cases::{one, reindex, setup, tag, untag, values};
use ttfm::cli::format::{
    print_results_with_options, print_simple_results_to_writer, FormatOptions,
};
use ttfm::edit::create_note;
use ttfm::response::SearchResponse;
use ttfm::search::search_nowarn;
use ttfm::tag::TagRegistry;
use ttfm::types::{Bitical, ItemId};
use ttfm::{SearchOptions, Store};

fn shown(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    short: bool,
) -> SearchResponse {
    search_nowarn(
        store,
        registry,
        q,
        SearchOptions {
            short,
            ..Default::default()
        },
    )
    .unwrap()
}

fn printed(store: &Store, registry: &TagRegistry, q: &str) -> String {
    let mut out = Vec::new();
    let options = FormatOptions {
        wide: true,
        ..Default::default()
    };
    print_results_with_options(
        store,
        registry,
        &shown(store, registry, q, false),
        q,
        0,
        &mut out,
        options,
    );
    String::from_utf8(out).unwrap()
}

fn printed_short(store: &Store, registry: &TagRegistry, q: &str) -> String {
    let mut out = Vec::new();
    print_simple_results_to_writer(
        registry,
        &shown(store, registry, q, true),
        &mut out,
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn a_link_holds_and_shows_the_id_of_a_file() {
    let (store, registry, _d, _root) = setup(&["a.txt", "b.png", "c.png"]);
    let [b, c] = ["filename:b.png", "filename:c.png"]
        .map(|q| one(&store, &registry, q).id);
    let a = || one(&store, &registry, "filename:a.txt");
    let tag_a = |e: &str| tag(&store, &registry, "filename:a.txt", e);
    tag_a(&format!("filelink:{b}")).unwrap();
    for q in [
        format!("filelink:{b}"),
        "filelink:File(*)".into(),
        "filelink:*".into(),
    ] {
        assert_eq!(one(&store, &registry, &q).raw_repr(), "a.txt");
    }
    let item = a();
    assert_eq!(values(&item, "filelink"), [b.to_string()]);
    let link = item
        .tags
        .entries
        .iter()
        .find(|e| e.typed_tag.tag_type().as_str() == "filelink")
        .unwrap();
    assert_eq!(link.typed_tag.value(), Bitical::Integer(b.as_i64()));

    for (q, shown) in [
        ("filelink:", format!(":{b}\x1b")),
        ("filename:a.txt", format!(" {b} ")),
    ] {
        let out = printed(&store, &registry, q);
        assert!(out.contains(&shown) && !out.contains("b.png"), "{out}");
    }
    assert_eq!(
        printed_short(&store, &registry, "filelink:"),
        format!("{b}\n")
    );

    tag(&store, &registry, "filelink:File(*)", "memo:n{1}").unwrap();
    let number = b.to_string().replace("File(", "").replace(')', "");
    assert_eq!(values(&a(), "memo"), [format!("n{number}")]);

    tag_a(&format!("filelink:{c}")).unwrap();
    assert_eq!(values(&a(), "filelink").len(), 2);
    for bad in [
        "filelink:User(0)",
        "filelink:2",
        "filelink:x",
        "filelink:File(*)",
    ] {
        assert!(tag_a(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_link_keeps_its_target_id_while_the_file_is_missing_or_deleted() {
    let (store, registry, dir, root) = setup(&["a.txt", "z.png"]);
    let z = one(&store, &registry, "filename:z.png").id;
    let edit = format!("filelink:{z}");
    tag(&store, &registry, "filename:a.txt", &edit).unwrap();
    let assert_shown = || {
        let out = printed(&store, &registry, "filelink:");
        assert!(out.contains(&format!(":{z}\x1b")), "{out}");
    };
    let (here, away) = (root.join("z.png"), dir.path().join("z.png"));
    for (from, to) in [(&here, &away), (&away, &here)] {
        std::fs::rename(from, to).unwrap();
        reindex(&store, &registry, &root);
        assert_shown();
    }
    assert_eq!(one(&store, &registry, "filename:z.png").id, z);

    untag(&store, &registry, "filename:z.png", "item_id:").unwrap();
    assert_shown();
    std::fs::write(root.join("other.txt"), "o").unwrap();
    reindex(&store, &registry, &root);
    assert_ne!(one(&store, &registry, "filename:other.txt").id, z);
    let a = one(&store, &registry, "filename:a.txt");
    assert_eq!(values(&a, "filelink"), [z.to_string()]);
}

#[test]
fn short_results_follow_link_edits_after_a_rebuild() {
    let (store, registry, _d, root) = setup(&["a.txt"]);
    let note = ItemId::Stored(create_note(&store, &registry, "n").unwrap());
    let note = format!("item_id:{note}");
    tag(&store, &registry, &note, "filelink:File(0)").unwrap();
    store.clear_index().unwrap();
    reindex(&store, &registry, &root);
    tag(&store, &registry, &note, "filelink:File(7)").unwrap();
    assert_eq!(
        printed_short(&store, &registry, "filelink:")
            .lines()
            .count(),
        2
    );
    untag(&store, &registry, &note, "filelink:").unwrap();
    assert_eq!(printed_short(&store, &registry, "filelink:"), "");
}
