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

use clap::Parser;
use std::collections::HashSet;
use std::io::Cursor;
use tempfile::TempDir;
use ttfm::cli::args::{Cli, Commands};
use ttfm::cli::format::{print_results_with_options, FormatOptions};
use ttfm::cli::interactive::command::{
    dispatch_command, parse_command, Command, CommandParseError,
};
use ttfm::cli::interactive::state::State;
use ttfm::config::Config;
use ttfm::edit::WriteOptions;
use ttfm::types::{Order, Seed};
use ttfm::{
    db::Store, indexing::Indexer, tag::TagRegistry, SearchOptions,
    SearchResponse,
};

fn file_names() -> Vec<String> {
    let mut names = Vec::new();
    for dir in ["a", "b"] {
        for i in 0..10 {
            names.push(format!("{dir}t{i:02}.txt"));
        }
        for i in 0..5 {
            names.push(format!("{dir}r{i:02}.rs"));
        }
        names.push(format!("{dir}m.md"));
    }
    names
}

fn setup() -> (Store, TagRegistry, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    for (d, sub) in ["a", "b"].iter().enumerate() {
        let sub_dir = root.join(sub);
        std::fs::create_dir_all(&sub_dir).unwrap();
        for i in 0..10 {
            std::fs::write(
                sub_dir.join(format!("{sub}t{i:02}.txt")),
                "x".repeat(10 + i + 20 * d),
            )
            .unwrap();
        }
        for i in 0..5 {
            std::fs::write(
                sub_dir.join(format!("{sub}r{i:02}.rs")),
                "x".repeat(100 + i + 10 * d),
            )
            .unwrap();
        }
        std::fs::write(sub_dir.join(format!("{sub}m.md")), "x".repeat(1 + d))
            .unwrap();
    }
    let registry = TagRegistry::with_standard();
    let store = Store::open(base.join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    (store, registry, dir)
}

fn names(resp: &SearchResponse) -> Vec<String> {
    resp.results
        .iter()
        .map(|r| r.primary_value().unwrap())
        .collect()
}

fn sizes(resp: &SearchResponse) -> Vec<u64> {
    resp.results
        .iter()
        .map(|r| r.get_tag_value("size").unwrap().parse().unwrap())
        .collect()
}

fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v
}

fn sorted_desc<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort_by(|a, b| b.cmp(a));
    v
}

fn run(
    store: &Store,
    registry: &TagRegistry,
    query: &str,
    opts: SearchOptions,
) -> SearchResponse {
    ttfm::search::search_nowarn(store, registry, query, opts).unwrap()
}

fn random_opts(seed: Seed) -> SearchOptions {
    SearchOptions {
        order: vec![Order::random()],
        seed,
        ..Default::default()
    }
}

fn print_to_string(
    store: &Store,
    registry: &TagRegistry,
    response: &SearchResponse,
    query: &str,
    options: FormatOptions,
) -> String {
    let mut out = Vec::new();
    print_results_with_options(
        store, registry, response, query, 5, &mut out, options,
    );
    String::from_utf8(out).unwrap()
}

#[test]
fn order_list_parses_and_formats() {
    assert_eq!(Order::parse_list("size:"), Ok(vec![Order::asc("size")]));
    assert_eq!(
        Order::parse_list("size: ::desc"),
        Ok(vec![Order::desc("size")])
    );
    assert_eq!(
        Order::parse_list("extension:, size: ::desc, random"),
        Ok(vec![
            Order::asc("extension"),
            Order::desc("size"),
            Order::random()
        ])
    );
    assert_eq!(Order::parse_list("desc:"), Ok(vec![Order::asc("desc")]));
    assert!(Order::parse_list("random ::desc").is_err());
    assert!(Order::parse_list("size:, ").is_err());
    assert_eq!(
        Order::format_list(
            &Order::parse_list("extension:, size:::desc, random").unwrap()
        ),
        "extension:, size: ::desc, random"
    );
}

#[test]
fn order_types_end_with_a_colon_and_directions_take_a_double_colon() {
    assert_eq!(Order::parse_list("size:"), Ok(vec![Order::asc("size")]));
    assert_eq!(
        Order::parse_list("size: ::desc"),
        Ok(vec![Order::desc("size")])
    );
    assert_eq!(
        Order::parse_list("size:::desc"),
        Ok(vec![Order::desc("size")])
    );
    assert_eq!(
        Order::parse_list("size:::asc"),
        Ok(vec![Order::asc("size")])
    );
    assert_eq!(
        Order::parse_list(" size:  ::asc "),
        Ok(vec![Order::asc("size")])
    );
    assert_eq!(Order::parse_list("random:"), Ok(vec![Order::asc("random")]));
    assert_eq!(
        Order::parse_list("random:::desc"),
        Ok(vec![Order::desc("random")])
    );
    assert_eq!(Order::parse_list("a:b:"), Ok(vec![Order::asc("a:b")]));
    assert_eq!(
        Order::parse_list("extension:, random"),
        Ok(vec![Order::asc("extension"), Order::random()])
    );
    for bad in [
        "size",
        "size desc",
        "size:desc",
        "size::desc",
        "::desc",
        ":",
        "Random",
        "RANDOM",
        "random ::desc",
        "size: ::DESC",
        "size: ::desc ::asc",
        "",
    ] {
        assert!(Order::parse_list(bad).is_err(), "{bad}");
    }
}

#[test]
fn order_display_uses_the_colon_form() {
    assert_eq!(
        Order::format_list(&[
            Order::asc("size"),
            Order::desc("mtime"),
            Order::random()
        ]),
        "size:, mtime: ::desc, random"
    );
}

#[test]
fn seed_parses_and_formats() {
    assert_eq!("default".parse(), Ok(Seed::Default));
    assert_eq!("rand".parse(), Ok(Seed::Rand));
    assert_eq!("Default".parse(), Ok(Seed::Default));
    assert_eq!("RAND".parse(), Ok(Seed::Rand));
    assert_eq!("7".parse(), Ok(Seed::Value(7)));
    assert!("-1".parse::<Seed>().is_err());
    assert_eq!(Seed::Value(7).to_string(), "7");
}

#[test]
fn cli_accepts_order_and_seed() {
    let cli = Cli::try_parse_from([
        "ttfm",
        "search",
        "extension:txt",
        "--order",
        "size: ::desc",
        "--seed",
        "rand",
    ])
    .unwrap();
    match cli.command {
        Some(Commands::Search { order, seed, .. }) => {
            assert_eq!(order.as_deref(), Some("size: ::desc"));
            assert_eq!(seed, Seed::Rand);
        }
        _ => panic!("expected search command"),
    }
    let cli = Cli::try_parse_from(["ttfm", "search", "extension:txt"]).unwrap();
    match cli.command {
        Some(Commands::Search { order, seed, .. }) => {
            assert_eq!(order, None);
            assert_eq!(seed, Seed::Default);
        }
        _ => panic!("expected search command"),
    }
    assert!(
        Cli::try_parse_from(["ttfm", "search", "x", "--seed", "abc"]).is_err()
    );
}

#[test]
fn random_order_on_items_is_fixed_by_seed() {
    let (store, registry, _dir) = setup();
    let a = names(&run(
        &store,
        &registry,
        "extension:txt",
        random_opts(Seed::Value(1)),
    ));
    let b = names(&run(
        &store,
        &registry,
        "extension:txt",
        random_opts(Seed::Value(1)),
    ));
    let c = names(&run(
        &store,
        &registry,
        "extension:txt",
        random_opts(Seed::Value(2)),
    ));
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(a.len(), 20);
    assert_eq!(sorted(a), sorted(c));
}

#[test]
fn random_top_n_sets_are_independent_across_seeds() {
    let (store, registry, _dir) = setup();
    let mut pairs = HashSet::new();
    for seed in 0..64 {
        let top = sorted(names(&run(
            &store,
            &registry,
            "extension:txt",
            SearchOptions {
                n: Some(4),
                ..random_opts(Seed::Value(seed))
            },
        )));
        assert_eq!(top.len(), 4);
        for i in 0..4 {
            for j in (i + 1)..4 {
                pairs.insert((top[i].clone(), top[j].clone()));
            }
        }
    }
    assert!(pairs.len() >= 120, "{}", pairs.len());
}

#[test]
fn random_order_reports_used_seed() {
    let (store, registry, _dir) = setup();
    let r1 = run(&store, &registry, "extension:txt", random_opts(Seed::Rand));
    let r2 = run(&store, &registry, "extension:txt", random_opts(Seed::Rand));
    assert!(r1.seed.is_some());
    assert_ne!(r1.seed, r2.seed);
    assert_eq!(
        run(
            &store,
            &registry,
            "extension:txt",
            random_opts(Seed::Value(9))
        )
        .seed,
        Some(9)
    );
    assert_eq!(
        run(&store, &registry, "extension:txt", SearchOptions::default()).seed,
        None
    );
}

#[test]
fn seed_without_random_order_is_error() {
    let (store, registry, _dir) = setup();
    let opts = SearchOptions {
        order: vec![Order::desc("size")],
        seed: Seed::Value(5),
        ..Default::default()
    };
    assert!(ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:txt",
        opts
    )
    .is_err());
    let opts = SearchOptions {
        seed: Seed::Rand,
        ..Default::default()
    };
    assert!(ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:txt",
        opts
    )
    .is_err());
}

#[test]
fn default_seed_follows_cid_across_live_and_cache_pages() {
    let (store, registry, _dir) = setup();
    let q = "extension:txt";
    let p1 = run(
        &store,
        &registry,
        q,
        SearchOptions {
            n: Some(5),
            ..random_opts(Seed::Default)
        },
    );
    let cid = p1.cid.clone().unwrap();
    let live2 = run(
        &store,
        &registry,
        q,
        SearchOptions {
            n: Some(5),
            offset: Some(5),
            cid: Some(cid.clone()),
            ..random_opts(Seed::Default)
        },
    );
    assert_eq!(live2.cid, Some(cid.clone()));
    ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
    let cached2 = run(
        &store,
        &registry,
        q,
        SearchOptions {
            n: Some(5),
            offset: Some(5),
            cid: Some(cid.clone()),
            ..random_opts(Seed::Default)
        },
    );
    assert!(cached2.progress.is_done && cached2.has_more);
    assert_eq!(names(&live2), names(&cached2));
    let all = run(
        &store,
        &registry,
        q,
        SearchOptions {
            cid: Some(cid),
            ..random_opts(Seed::Default)
        },
    );
    let all = names(&all);
    assert_eq!(all.len(), 20);
    assert_eq!(all[0..5], names(&p1)[..]);
    assert_eq!(all[5..10], names(&cached2)[..]);
}

#[test]
fn same_cid_can_be_reordered_from_cache() {
    let (store, registry, _dir) = setup();
    let q = "extension:txt";
    ttfm::search::run_cache_worker(store.db_dir.clone(), "c1", q).unwrap();
    let by_size = run(
        &store,
        &registry,
        q,
        SearchOptions {
            n: Some(5),
            cid: Some("c1".into()),
            order: vec![Order::desc("size")],
            ..Default::default()
        },
    );
    assert!(by_size.progress.is_done && by_size.has_more);
    assert_eq!(sizes(&by_size), sorted_desc(sizes(&by_size)));
    let cached = |seed: Seed| {
        run(
            &store,
            &registry,
            q,
            SearchOptions {
                n: Some(5),
                cid: Some("c1".into()),
                ..random_opts(seed)
            },
        )
    };
    let r1 = cached(Seed::Rand);
    let r2 = cached(Seed::Rand);
    assert!(r1.progress.is_done && r2.progress.is_done);
    assert_ne!(r1.seed, r2.seed);
    let d1 = cached(Seed::Default);
    let d2 = cached(Seed::Default);
    assert_eq!(names(&d1), names(&d2));
}

#[test]
fn random_order_on_definitions_is_fixed_by_seed() {
    let (store, registry, _dir) = setup();
    let a = names(&run(
        &store,
        &registry,
        "type:*",
        random_opts(Seed::Value(1)),
    ));
    let b = names(&run(
        &store,
        &registry,
        "type:*",
        random_opts(Seed::Value(1)),
    ));
    let c = names(&run(
        &store,
        &registry,
        "type:*",
        random_opts(Seed::Value(2)),
    ));
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(sorted(a), sorted(c));
}

#[test]
fn projection_orders_by_its_own_label() {
    let (store, registry, _dir) = setup();
    let by = |order: Order| {
        names(&run(
            &store,
            &registry,
            "extension:",
            SearchOptions {
                order: vec![order],
                ..Default::default()
            },
        ))
    };
    assert_eq!(by(Order::asc("extension")), ["md", "rs", "txt"]);
    assert_eq!(by(Order::desc("extension")), ["txt", "rs", "md"]);
}

#[test]
fn projection_random_order_is_fixed_by_seed() {
    let (store, registry, _dir) = setup();
    let a = names(&run(
        &store,
        &registry,
        "filename:",
        random_opts(Seed::Value(1)),
    ));
    let b = names(&run(
        &store,
        &registry,
        "filename:",
        random_opts(Seed::Value(1)),
    ));
    let c = names(&run(
        &store,
        &registry,
        "filename:",
        random_opts(Seed::Value(2)),
    ));
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(sorted(a), sorted(c));
}

#[test]
fn projection_random_paging_is_consistent_between_live_and_cache() {
    let (store, registry, _dir) = setup();
    let p1 = run(
        &store,
        &registry,
        "filename:",
        SearchOptions {
            n: Some(4),
            ..random_opts(Seed::Default)
        },
    );
    let cid = p1.cid.clone().unwrap();
    ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, "filename:")
        .unwrap();
    let all = run(
        &store,
        &registry,
        "filename:",
        SearchOptions {
            cid: Some(cid),
            ..random_opts(Seed::Default)
        },
    );
    assert_eq!(names(&all)[0..4], names(&p1)[..]);
}

#[test]
fn nest_orders_by_any_projected_key() {
    let (store, registry, _dir) = setup();
    let rows = run(
        &store,
        &registry,
        "parentdir: &: extension:",
        SearchOptions {
            order: vec![Order::desc("extension")],
            ..Default::default()
        },
    );
    let extensions: Vec<String> = rows
        .results
        .iter()
        .map(|r| {
            r.representative
                .tags
                .iter()
                .find(|t| t.tag_type().as_str() == "extension")
                .unwrap()
                .as_str()
        })
        .collect();
    assert!(extensions.len() > 1);
    assert_eq!(extensions, sorted_desc(extensions.clone()));
}

#[test]
fn label_set_union_orders_merged_labels() {
    let (store, registry, _dir) = setup();
    let desc = names(&run(
        &store,
        &registry,
        "extension: | parentdir:",
        SearchOptions {
            order: vec![Order::desc("extension")],
            ..Default::default()
        },
    ));
    assert!(desc.len() > 3);
    assert_eq!(desc, sorted_desc(desc.clone()));
}

#[test]
fn inapplicable_order_key_on_projection_is_error() {
    let (store, registry, _dir) = setup();
    let err = ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:",
        SearchOptions {
            order: vec![Order::desc("size")],
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("size"), "{err}");
    assert!(err.to_string().contains("extension"), "{err}");
    let res = ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:",
        SearchOptions {
            order: vec![Order::asc("extension"), Order::asc("size")],
            ..Default::default()
        },
    );
    assert!(res.is_err());
}

#[test]
fn scalar_result_ignores_order() {
    let (store, registry, _dir) = setup();
    let plain = names(&run(
        &store,
        &registry,
        "count(extension:txt)",
        SearchOptions::default(),
    ));
    let ordered = names(&run(
        &store,
        &registry,
        "count(extension:txt)",
        SearchOptions {
            order: vec![Order::desc("size"), Order::random()],
            ..Default::default()
        },
    ));
    assert_eq!(plain, ordered);
}

#[test]
fn next_page_hint_carries_order_and_explicit_seed() {
    let (store, registry, _dir) = setup();
    let q = "extension:txt";
    let hint = |opts: SearchOptions| {
        let resp = run(&store, &registry, q, opts.clone());
        let out = print_to_string(
            &store,
            &registry,
            &resp,
            q,
            FormatOptions {
                current_offset: Some(5),
                search: opts,
                ..Default::default()
            },
        );
        (out, resp.cid.unwrap())
    };

    let (out, cid) = hint(SearchOptions {
        n: Some(5),
        ..random_opts(Seed::Value(7))
    });
    let expected = format!(
        "ttfm search 'extension:txt' -n 5 --order 'random' --offset 5 --seed 7 --cid {cid}"
    );
    assert!(out.contains(&expected), "{out}");

    let (out, _) = hint(SearchOptions {
        n: Some(5),
        order: vec![Order::desc("size")],
        ..Default::default()
    });
    assert!(
        out.contains("--order 'size: ::desc' --offset 5 --cid "),
        "{out}"
    );
    assert!(!out.contains("--seed"), "{out}");

    let (out, _) = hint(SearchOptions {
        n: Some(5),
        ..random_opts(Seed::Default)
    });
    assert!(out.contains("--order 'random' --offset 5 --cid "), "{out}");
    assert!(!out.contains("--seed"), "{out}");
}

#[test]
fn interactive_order_command_parses() {
    assert_eq!(
        parse_command("o size: ::desc", true),
        Ok(Command::Order(vec![Order::desc("size")]))
    );
    assert_eq!(
        parse_command("o random", true),
        Ok(Command::Order(vec![Order::random()]))
    );
    assert_eq!(
        parse_command("o size:", false),
        Err(CommandParseError::DisabledInInit('o'))
    );
    assert_eq!(
        parse_command("o", true),
        Err(CommandParseError::MissingArgument("order".into()))
    );
    assert!(matches!(
        parse_command("o random ::desc", true),
        Err(CommandParseError::InvalidOrder(_))
    ));
}

struct Session {
    store: Store,
    registry: TagRegistry,
    _dir: TempDir,
    state: State,
    out: String,
    err: String,
}

impl Session {
    fn new() -> Self {
        let (store, registry, dir) = setup();
        Session {
            store,
            registry,
            _dir: dir,
            state: State::new(),
            out: String::new(),
            err: String::new(),
        }
    }

    fn complete(&self, line: &str) -> Vec<String> {
        ttfm::autocomplete::fetch_candidates_for_result(
            &self.store,
            &self.registry,
            line,
            line.len(),
            0,
            200,
            self.state.shape(),
            !self.state.order().is_empty(),
        )
        .into_iter()
        .map(|c| c.raw)
        .collect()
    }

    fn dispatch(&mut self, line: &str) {
        let is_searched = matches!(self.state, State::Searched { .. });
        let cmd = parse_command(line, is_searched).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        dispatch_command(
            cmd,
            &mut self.state,
            &self.store,
            &self.registry,
            &Config::default(),
            WriteOptions::default(),
            &mut ".".to_string(),
            &mut Cursor::new(b""),
            &mut out,
            &mut err,
        )
        .unwrap();
        self.out = String::from_utf8(out).unwrap();
        self.err = String::from_utf8(err).unwrap();
    }

    fn shown_names(&self) -> Vec<String> {
        let mut found: Vec<(usize, String)> = file_names()
            .into_iter()
            .filter_map(|n| self.out.find(&n).map(|pos| (pos, n)))
            .collect();
        found.sort();
        found.into_iter().map(|(_, n)| n).collect()
    }

    fn page_start(&self) -> usize {
        match &self.state {
            State::Searched { page_start, .. } => *page_start,
            State::Init => panic!("not searched"),
        }
    }

    fn expected_names(&self, query: &str, order: Vec<Order>) -> Vec<String> {
        names(&run(
            &self.store,
            &self.registry,
            query,
            SearchOptions {
                order,
                ..Default::default()
            },
        ))
    }
}

#[test]
fn interactive_order_reorders_and_paging_keeps_it() {
    let mut s = Session::new();
    let q = "extension:txt | extension:rs";
    s.dispatch(&format!("s {q}"));
    s.dispatch("o size: ::desc");
    assert_eq!(s.page_start(), 0);
    assert!(s.out.contains("o \x1b[2morder\x1b[0m"), "{}", s.out);
    let mut shown = s.shown_names();
    assert_eq!(shown.len(), 20);
    s.dispatch("n");
    shown.extend(s.shown_names());
    assert_eq!(shown, s.expected_names(q, vec![Order::desc("size")]));
}

#[test]
fn interactive_random_reshuffles_each_time_and_keeps_seed_while_paging() {
    let mut s = Session::new();
    s.dispatch("s filename:");
    s.dispatch("o random");
    let seed1 = s.state.seed();
    assert!(matches!(seed1, Seed::Value(_)));
    let first = s.shown_names();
    assert!(!first.is_empty());
    s.dispatch("n");
    s.dispatch("p");
    assert_eq!(s.shown_names(), first);
    assert_eq!(s.state.seed(), seed1);
    s.dispatch("o random");
    assert!(matches!(s.state.seed(), Seed::Value(_)));
    assert_ne!(s.state.seed(), seed1);
}

#[test]
fn interactive_new_search_resets_order() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    s.dispatch("o size: ::desc");
    s.dispatch("s extension:rs");
    assert!(s.state.order().is_empty());
    assert_eq!(s.state.seed(), Seed::Default);
}

#[test]
fn interactive_inapplicable_order_keeps_current_view() {
    let mut s = Session::new();
    s.dispatch("s extension:");
    let before = s.state.clone();
    s.dispatch("o size: ::desc");
    assert!(s.err.contains("size"), "{}", s.err);
    assert_eq!(s.state, before);
}

#[test]
fn interactive_edit_refresh_keeps_order() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    s.dispatch("o size: ::desc");
    s.dispatch("t \"extension:txt\" project:alpha");
    assert_eq!(s.state.order(), [Order::desc("size")]);
    assert_eq!(
        s.shown_names(),
        s.expected_names("extension:txt", vec![Order::desc("size")])
    );
}

#[test]
fn order_key_on_items_must_be_an_existing_type() {
    let mut s = Session::new();
    s.dispatch("s extension:md");
    s.dispatch("t \"extension:md\" project:alpha");
    s.dispatch("t \"type:priority\" strategy:replace");
    let q = "extension:txt";
    let search = |key: &str, n: Option<usize>, cid: Option<String>| {
        ttfm::search::search_nowarn(
            &s.store,
            &s.registry,
            q,
            SearchOptions {
                order: vec![Order::asc(key)],
                n,
                cid,
                ..Default::default()
            },
        )
    };
    for n in [None, Some(5)] {
        for key in ["size", "rank", "item_id", "project", "priority"] {
            let res = search(key, n, None);
            assert!(res.is_ok(), "{key}: {:?}", res.err());
        }
        let err = search("nosuch", n, None).unwrap_err();
        assert!(err.to_string().contains("nosuch"), "{err}");
    }
    let cid = search("size", Some(5), None).unwrap().cid.unwrap();
    ttfm::search::run_cache_worker(s.store.db_dir.clone(), &cid, q).unwrap();
    let err = search("nosuch", Some(5), Some(cid)).unwrap_err();
    assert!(err.to_string().contains("nosuch"), "{err}");
}

#[test]
fn interactive_unknown_order_type_keeps_current_view() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    let before = s.state.clone();
    s.dispatch("o nosuch:");
    assert!(s.err.contains("nosuch"), "{}", s.err);
    assert_eq!(s.state, before);
}

#[test]
fn interactive_edit_refresh_keeps_view_when_order_key_disappears() {
    let mut s = Session::new();
    s.dispatch("s extension:md");
    s.dispatch("t \"extension:md\" project:alpha");
    s.dispatch("s extension:txt");
    s.dispatch("o project:");
    s.dispatch("u \"extension:md\" project:");
    assert!(s.err.contains("project"), "{}", s.err);
    assert_eq!(s.state.last_query(), Some("extension:txt"));
    assert_eq!(s.state.order(), [Order::asc("project")]);
}

#[test]
fn random_default_seed_does_not_take_over_cid_of_another_query() {
    let (store, registry, _dir) = setup();
    let other = run(
        &store,
        &registry,
        "extension:rs",
        SearchOptions {
            n: Some(5),
            ..Default::default()
        },
    );
    let other_cid = other.cid.unwrap();
    ttfm::search::run_cache_worker(
        store.db_dir.clone(),
        &other_cid,
        "extension:rs",
    )
    .unwrap();
    let resp = run(
        &store,
        &registry,
        "extension:txt",
        SearchOptions {
            n: Some(5),
            cid: Some(other_cid.clone()),
            ..random_opts(Seed::Default)
        },
    );
    assert_ne!(resp.cid, Some(other_cid));
}

#[test]
fn interactive_prompt_shows_current_order() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    assert_eq!(s.state.prompt_string(), "[extension:txt] ");
    s.dispatch("o size: ::desc");
    assert_eq!(s.state.prompt_string(), "[extension:txt] (size: ::desc) ");
}

#[test]
fn random_order_output_shows_seed() {
    let (store, registry, _dir) = setup();
    for q in ["extension:txt", "extension:"] {
        let resp = run(&store, &registry, q, random_opts(Seed::Value(7)));
        let out = print_to_string(
            &store,
            &registry,
            &resp,
            q,
            FormatOptions::default(),
        );
        assert!(!out.contains("Seed:"), "{q}: {out}");
        let count_line =
            out.lines().find(|l| l.starts_with("Total: ")).unwrap();
        assert!(count_line.ends_with(" seed = 7"), "{q}: {out}");
    }
    let resp = run(
        &store,
        &registry,
        "extension:txt",
        random_opts(Seed::Value(7)),
    );
    let out = print_to_string(
        &store,
        &registry,
        &resp,
        "extension:txt",
        FormatOptions {
            is_interactive: true,
            ..FormatOptions::default()
        },
    );
    let count_line =
        out.lines().find(|l| l.contains("items matched.")).unwrap();
    assert!(count_line.ends_with("items matched. seed = 7"), "{out}");
    let resp = run(
        &store,
        &registry,
        "count(extension:txt)",
        random_opts(Seed::Value(7)),
    );
    assert_eq!(resp.seed, None);
    let resp =
        run(&store, &registry, "extension:txt", SearchOptions::default());
    let out = print_to_string(
        &store,
        &registry,
        &resp,
        "extension:txt",
        FormatOptions::default(),
    );
    assert!(!out.contains("Seed:") && !out.contains("seed = "), "{out}");
}

#[test]
fn interactive_menu_offers_order_only_when_it_applies() {
    let mut s = Session::new();
    s.dispatch("s count(extension:txt)");
    assert!(!s.out.contains("o \x1b[2morder"), "{}", s.out);
    s.dispatch("s extension:");
    assert!(s.out.contains("o \x1b[2morder"), "{}", s.out);
}

#[test]
fn random_default_seed_never_writes_cache_under_a_non_uuid_cid() {
    let (store, registry, _dir) = setup();
    let resp = run(
        &store,
        &registry,
        "extension:txt",
        SearchOptions {
            n: Some(3),
            cid: Some("../../escape".into()),
            ..random_opts(Seed::Default)
        },
    );
    let cid = resp.cid.unwrap();
    assert!(uuid::Uuid::parse_str(&cid).is_ok(), "{cid}");
}

#[test]
fn short_search_derives_default_seed_from_cid() {
    let (store, registry, _dir) = setup();
    let q = "extension:txt";
    let cid = run(
        &store,
        &registry,
        q,
        SearchOptions {
            n: Some(5),
            ..random_opts(Seed::Default)
        },
    )
    .cid
    .unwrap();
    let opts = || SearchOptions {
        n: Some(5),
        cid: Some(cid.clone()),
        ..random_opts(Seed::Default)
    };
    let short = || {
        names(
            &ttfm::search::search_short(
                &store,
                &registry,
                q,
                opts(),
                &mut Vec::new(),
            )
            .unwrap(),
        )
    };
    assert_eq!(short(), short());
    assert_eq!(short(), names(&run(&store, &registry, q, opts())));
}

#[test]
fn short_output_does_not_print_seed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let files = root.join("files");
    std::fs::create_dir_all(&files).unwrap();
    for i in 0..3 {
        std::fs::write(files.join(format!("f{i}.txt")), "x").unwrap();
    }
    let ttfm = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ttfm"))
            .env("TTFM_HOME", root.join("home"))
            .args(args)
            .output()
            .unwrap()
    };
    assert!(ttfm(&["-q", "-y", "index", files.to_str().unwrap()])
        .status
        .success());
    let out = ttfm(&[
        "search",
        "-s",
        "extension:txt",
        "--order",
        "random",
        "--seed",
        "rand",
    ]);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !stderr.contains("Seed:") && !stderr.contains("seed = "),
        "{stderr}"
    );
    assert!(!stdout.contains("Seed:"), "{stdout}");
    assert_eq!(stdout.lines().count(), 3, "{stdout}");
}

#[test]
fn ordered_table_keeps_row_order_across_column_sets() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    s.dispatch("t \"filename:at05.txt | filename:bt02.txt\" mood:happy");
    s.dispatch("s extension:txt");
    s.dispatch("o size: ::desc");
    let expected = s.expected_names("extension:txt", vec![Order::desc("size")]);
    assert_eq!(s.shown_names(), expected);
    let resp = run(
        &s.store,
        &s.registry,
        "extension:txt",
        SearchOptions {
            order: vec![Order::desc("size")],
            ..Default::default()
        },
    );
    let mut out = Vec::new();
    print_results_with_options(
        &s.store,
        &s.registry,
        &resp,
        "extension:txt",
        100,
        &mut out,
        FormatOptions {
            search: SearchOptions {
                order: vec![Order::desc("size")],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    s.out = String::from_utf8(out).unwrap();
    assert_eq!(s.shown_names(), expected);
}

#[test]
fn label_set_operation_of_nests_accepts_inner_types() {
    let (store, registry, _dir) = setup();
    let q = "(parentdir: &: extension:) | (parentdir: &: filename:)";
    for key in ["parentdir", "extension", "filename"] {
        let res = ttfm::search::search_nowarn(
            &store,
            &registry,
            q,
            SearchOptions {
                order: vec![Order::desc(key)],
                ..Default::default()
            },
        );
        assert!(res.is_ok(), "{key}: {:?}", res.err());
    }
}

#[test]
fn applicable_keys_in_error_are_unique() {
    let (store, registry, _dir) = setup();
    let err = ttfm::search::search_nowarn(
        &store,
        &registry,
        "(parentdir: &: extension:) | (parentdir: &: filename:)",
        SearchOptions {
            order: vec![Order::asc("size")],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert_eq!(err.matches("parentdir").count(), 1, "{err}");
}

#[test]
fn interactive_order_on_scalar_keeps_prompt_without_order() {
    let mut s = Session::new();
    s.dispatch("s count(extension:txt)");
    s.dispatch("o size:");
    assert!(s.state.order().is_empty());
    assert_eq!(s.state.prompt_string(), "[count(extension:txt)] ");
}

#[test]
fn next_page_hint_under_rand_shows_numeric_seed() {
    let (store, registry, _dir) = setup();
    let q = "extension:txt";
    let opts = SearchOptions {
        n: Some(5),
        ..random_opts(Seed::Rand)
    };
    let resp = run(&store, &registry, q, opts.clone());
    let seed = resp.seed.unwrap();
    let out = print_to_string(
        &store,
        &registry,
        &resp,
        q,
        FormatOptions {
            search: opts,
            ..Default::default()
        },
    );
    assert!(out.contains(&format!("--seed {seed} --cid ")), "{out}");
}

#[test]
fn random_pages_of_all_items_and_definitions_match_between_live_and_cache() {
    let (store, registry, _dir) = setup();
    for q in ["*:*", "type:*"] {
        let page = |offset: usize, cid: Option<String>| {
            run(
                &store,
                &registry,
                q,
                SearchOptions {
                    n: Some(5),
                    offset: Some(offset),
                    cid,
                    ..random_opts(Seed::Default)
                },
            )
        };
        let cid = page(0, None).cid.unwrap();
        let live = page(5, Some(cid.clone()));
        assert!(!live.progress.is_done, "{q}");
        ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
        let cached = page(5, Some(cid));
        assert!(cached.progress.is_done, "{q}");
        assert_eq!(names(&live), names(&cached), "{q}");
    }
}

fn tag(store: &Store, registry: &TagRegistry, query: &str, edit_query: &str) {
    ttfm::edit::edit(
        store,
        registry,
        query,
        (!edit_query.is_empty()).then_some(edit_query),
        ttfm::edit::QueryType::Tag,
        None,
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )
    .unwrap();
}

fn ordered_names_live_and_cached(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    order: Order,
) -> (Vec<String>, Vec<String>) {
    let opts = |cid: Option<String>| SearchOptions {
        cid,
        order: vec![order.clone()],
        ..Default::default()
    };
    let live = run(store, registry, q, opts(None));
    let cid = live.cid.clone().unwrap_or_else(|| "order_cache".into());
    ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
    let cached = run(store, registry, q, opts(Some(cid)));
    assert!(cached.progress.is_done, "{q}");
    (names(&live), names(&cached))
}

fn assert_order(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    order: Order,
    expected: &[&str],
) {
    let (live, cached) =
        ordered_names_live_and_cached(store, registry, q, order.clone());
    assert_eq!(live, expected, "live {q} {order}");
    assert_eq!(cached, expected, "cached {q} {order}");
}

#[test]
fn ordering_by_implicit_numeric_user_type_sorts_numerically() {
    let (store, registry, _dir) = setup();
    tag(&store, &registry, "filename:at00.txt", "year:5");
    tag(&store, &registry, "filename:at01.txt", "year:10");
    tag(&store, &registry, "filename:at02.txt", "year:9");
    let q = "year:*";
    let asc = ["at00.txt", "at02.txt", "at01.txt"];
    let desc = ["at01.txt", "at02.txt", "at00.txt"];
    assert_order(&store, &registry, q, Order::asc("year"), &asc);
    assert_order(&store, &registry, q, Order::desc("year"), &desc);
}

#[test]
fn ordering_notes_by_value_follows_the_stored_value() {
    let (store, registry, _dir) = setup();
    for q in [
        "count(extension:md)",
        "count(extension:txt)",
        "count(extension:rs)",
    ] {
        tag(&store, &registry, q, "");
    }
    let q = "item_kind:note";
    assert_order(
        &store,
        &registry,
        q,
        Order::asc("value"),
        &["2", "10", "20"],
    );
    assert_order(
        &store,
        &registry,
        q,
        Order::desc("value"),
        &["20", "10", "2"],
    );
}

#[test]
fn ordering_by_item_kind_uses_the_kind_of_every_item() {
    let (store, registry, _dir) = setup();
    tag(&store, &registry, "count(extension:md)", "");
    let q = "extension:md | item_kind:note";
    let kinds = |order: Order| {
        let (live, cached) =
            ordered_names_live_and_cached(&store, &registry, q, order);
        assert_eq!(live, cached);
        live
    };
    assert_eq!(kinds(Order::asc("item_kind")).last().unwrap(), "2");
    assert_eq!(kinds(Order::desc("item_kind")).first().unwrap(), "2");
}

#[test]
fn multi_valued_key_orders_by_smallest_label_ascending_and_largest_descending()
{
    let (store, registry, _dir) = setup();
    tag(&store, &registry, "filename:at00.txt", "proj:A");
    tag(&store, &registry, "filename:at00.txt", "proj:Z");
    tag(&store, &registry, "filename:at01.txt", "proj:M");
    tag(&store, &registry, "filename:at02.txt", "proj:B");
    let q = "proj:*";
    let asc = ["at00.txt", "at02.txt", "at01.txt"];
    let desc = ["at00.txt", "at01.txt", "at02.txt"];
    assert_order(&store, &registry, q, Order::asc("proj"), &asc);
    assert_order(&store, &registry, q, Order::desc("proj"), &desc);
}

#[test]
fn a_type_named_random_is_an_order_key() {
    let (store, registry, _dir) = setup();
    tag(&store, &registry, "filename:at00.txt", "random:b");
    tag(&store, &registry, "filename:at01.txt", "random:a");
    tag(&store, &registry, "filename:at02.txt", "random:c");
    let order = Order::parse_list("random:").unwrap().remove(0);
    let asc = ["at01.txt", "at00.txt", "at02.txt"];
    assert_order(&store, &registry, "random:*", order, &asc);
}

#[test]
fn order_completion_offers_only_the_keys_the_shown_result_accepts() {
    let mut s = Session::new();
    s.dispatch("s extension:");
    let keys = s.complete("o ");
    assert!(keys.iter().any(|k| k == "extension:"), "{keys:?}");
    assert!(keys.iter().any(|k| k == "random"), "{keys:?}");
    assert!(!keys.iter().any(|k| k == "size:"), "{keys:?}");
    s.dispatch("s (parentdir: &: extension:) | (parentdir: &: filename:)");
    let keys = s.complete("o ");
    for key in ["parentdir:", "extension:", "filename:", "random"] {
        assert!(keys.iter().any(|k| k == key), "{key}: {keys:?}");
    }
    assert!(!keys.iter().any(|k| k == "size:"), "{keys:?}");
    s.dispatch("s extension:txt");
    assert!(s.complete("o si").iter().any(|k| k == "size:"));
    s.dispatch("s count(extension:txt)");
    assert!(s.complete("o ").is_empty());
}

fn ordered_ids_live_and_cached(
    store: &Store,
    registry: &TagRegistry,
    q: &str,
    order: Order,
) -> (Vec<ttfm::types::ItemId>, Vec<ttfm::types::ItemId>) {
    let opts = |cid: Option<String>| SearchOptions {
        cid,
        order: vec![order.clone()],
        ..Default::default()
    };
    let ids = |resp: SearchResponse| -> Vec<_> {
        resp.results.iter().map(|r| r.id).collect()
    };
    let live = run(store, registry, q, opts(None));
    let cid = live.cid.clone().unwrap_or_else(|| "order_cache".into());
    ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
    let cached = run(store, registry, q, opts(Some(cid)));
    assert!(cached.progress.is_done, "{q}");
    (ids(live), ids(cached))
}

#[test]
fn ordering_by_directory_sorts_directories_by_name_and_files_last() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let parent = base.join("files");
    for d in ["b_dir", "a_dir", "c_dir"] {
        std::fs::create_dir_all(parent.join(d)).unwrap();
    }
    std::fs::write(parent.join("0.txt"), "x").unwrap();
    let registry = TagRegistry::with_standard();
    let store = Store::open(base.join("db")).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&parent, None, false)
        .unwrap();
    let q = format!("parentdir:{}", parent.display());
    let asc = ["a_dir", "b_dir", "c_dir", "0.txt"];
    assert_order(&store, &registry, &q, Order::asc("directory"), &asc);
    let desc = ["c_dir", "b_dir", "a_dir", "0.txt"];
    assert_order(&store, &registry, &q, Order::desc("directory"), &desc);
}

#[test]
fn ordering_by_removed_file_sorts_by_true_or_false() {
    let (store, registry, dir) = setup();
    let root = dir.path().canonicalize().unwrap().join("files");
    tag(
        &store,
        &registry,
        "filename:at00.txt | filename:at01.txt",
        "proj:x",
    );
    let id_of = |name: &str| {
        run(
            &store,
            &registry,
            &format!("filename:{name}"),
            SearchOptions::default(),
        )
        .results[0]
            .id
    };
    let (removed, live) = (id_of("at00.txt"), id_of("at01.txt"));
    std::fs::remove_file(root.join("a").join("at00.txt")).unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    for (order, expected) in [
        (Order::asc("removed_file"), [live, removed]),
        (Order::desc("removed_file"), [removed, live]),
    ] {
        let (l, c) =
            ordered_ids_live_and_cached(&store, &registry, "proj:x", order);
        assert_eq!(l, expected, "live");
        assert_eq!(c, expected, "cached");
    }
}

#[test]
fn tagging_into_a_scalar_result_drops_the_order() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    s.dispatch("o size: ::desc");
    assert_eq!(s.state.order(), [Order::desc("size")]);
    s.dispatch("t \"count(extension:txt)\" \"\"");
    assert_eq!(s.state.last_query(), Some("count(extension:txt)"));
    assert!(s.state.order().is_empty(), "{:?}", s.state.order());
    assert_eq!(s.state.prompt_string(), "[count(extension:txt)] ");
}

#[test]
fn default_order_key_returns_to_the_default_order() {
    assert_eq!(Order::parse_list("default"), Ok(vec![]));
    assert_eq!(Order::parse_list(" default "), Ok(vec![]));
    for bad in ["default ::desc", "size:, default", "default, random"] {
        assert!(Order::parse_list(bad).is_err(), "{bad}");
    }
    assert_eq!(
        Order::parse_list("default:"),
        Ok(vec![Order::asc("default")])
    );
    assert_eq!(
        Order::parse_list("default:::desc"),
        Ok(vec![Order::desc("default")])
    );
}

#[test]
fn interactive_o_default_restarts_from_page_one_without_order() {
    let mut s = Session::new();
    let q = "extension:txt | extension:rs";
    s.dispatch(&format!("s {q}"));
    s.dispatch("o random");
    s.dispatch("n");
    assert!(s.page_start() > 0);
    s.dispatch("o default");
    assert!(s.state.order().is_empty(), "{:?}", s.state.order());
    assert_eq!(s.state.seed(), Seed::Default);
    assert_eq!(s.page_start(), 0);
    assert_eq!(s.state.prompt_string(), format!("[{q}] "));
    let shown = s.shown_names();
    assert_eq!(shown.len(), 20);
    assert_eq!(shown, s.expected_names(q, vec![])[..20]);
}

#[test]
fn order_completion_offers_default_only_while_an_order_is_set() {
    let mut s = Session::new();
    s.dispatch("s extension:txt");
    assert!(!s.complete("o ").iter().any(|k| k == "default"));
    s.dispatch("o size: ::desc");
    assert!(s.complete("o ").iter().any(|k| k == "default"));
    assert!(s.complete("o de").iter().any(|k| k == "default"));
}

#[test]
fn interactive_edit_refresh_failure_guides_how_to_reorder() {
    let mut s = Session::new();
    s.dispatch("s extension:md");
    s.dispatch("t \"extension:md\" project:alpha");
    s.dispatch("o project:");
    s.dispatch("u \"extension:md\" project:");
    assert!(
        s.err.contains("The list above is from before the edit."),
        "{}",
        s.err
    );
    assert!(
        s.err.contains("'o default'") && s.err.contains("'o <order>'"),
        "{}",
        s.err
    );
    assert_eq!(s.state.order(), [Order::asc("project")]);
    assert!(s.state.prompt_string().contains("(project:)"));
}

#[test]
fn interactive_paging_with_an_inapplicable_order_guides_how_to_reorder() {
    let mut s = Session::new();
    s.dispatch("s extension:txt | extension:md");
    s.dispatch("t \"extension:md\" project:alpha");
    s.dispatch("o project:");
    s.dispatch("u \"extension:md\" project:");
    let before = s.state.clone();
    s.dispatch("n");
    assert!(
        s.err.contains("project") && s.err.contains("'o default'"),
        "{}",
        s.err
    );
    assert!(!s.err.contains("from before the edit"), "{}", s.err);
    assert_eq!(s.state, before);
}
