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
use std::sync::OnceLock;
use tempfile::TempDir;

use super::SharedFixture;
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

fn files_fixture() -> &'static SharedFixture {
    static FILES: OnceLock<SharedFixture> = OnceLock::new();
    FILES.get_or_init(|| shared(setup()))
}

fn files() -> (Store, &'static TagRegistry) {
    files_fixture().connect()
}

fn tagged_files() -> (Store, &'static TagRegistry) {
    static TAGGED: OnceLock<SharedFixture> = OnceLock::new();
    let fixture = TAGGED.get_or_init(|| {
        let (store, registry, dir) = setup();
        for (query, edit) in [
            ("filename:at00.txt", "year:5 proj:A proj:Z random:b"),
            ("filename:at01.txt", "year:10 proj:M random:a"),
            ("filename:at02.txt", "year:9 proj:B random:c"),
            ("type:priority", "strategy:replace"),
            ("new::", "name:2 score:2"),
            ("new::", "name:10 score:10"),
            ("new::", "name:20 score:20"),
        ] {
            tag(&store, &registry, query, edit);
        }
        shared((store, registry, dir))
    });
    fixture.connect()
}

fn shared(
    (store, registry, root): (Store, TagRegistry, TempDir),
) -> SharedFixture {
    SharedFixture {
        root,
        store: std::sync::Mutex::new(store),
        registry,
    }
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
    let (asc, desc) = (Order::asc, Order::desc);
    for (text, expected) in [
        ("size:", vec![asc("size")]),
        ("size: ::desc", vec![desc("size")]),
        ("size:::desc", vec![desc("size")]),
        ("size:::asc", vec![asc("size")]),
        (" size:  ::asc ", vec![asc("size")]),
        ("random", vec![Order::random()]),
        ("random:", vec![asc("random")]),
        ("random:::desc", vec![desc("random")]),
        ("desc:", vec![asc("desc")]),
        ("a:b:", vec![asc("a:b")]),
        ("default", vec![]),
        (" default ", vec![]),
        ("default:", vec![asc("default")]),
        ("default:::desc", vec![desc("default")]),
        (
            "extension:, size: ::desc, random",
            vec![asc("extension"), desc("size"), Order::random()],
        ),
    ] {
        assert_eq!(Order::parse_list(text), Ok(expected), "{text}");
    }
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
        "size:, ",
        "default ::desc",
        "size:, default",
        "default, random",
        "",
    ] {
        assert!(Order::parse_list(bad).is_err(), "{bad}");
    }
    assert_eq!(
        Order::format_list(&[asc("size"), desc("mtime"), Order::random()]),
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

#[test]
fn random_order_is_fixed_by_the_seed_and_reports_it() {
    let (store, registry) = files();
    for q in ["extension:txt", "type:*", "filename:"] {
        let by = |seed| run(&store, registry, q, random_opts(seed));
        let [a, b, c] = [1, 1, 2].map(|n| by(Seed::Value(n)));
        assert_eq!((a.seed, c.seed), (Some(1), Some(2)), "{q}");
        let [a, b, c] = [a, b, c].map(|resp| names(&resp));
        assert_eq!(a, b, "{q}");
        assert_ne!(a, c, "{q}");
        assert_eq!(sorted(a), sorted(c), "{q}");
    }
    let q = "extension:txt";
    let all = names(&run(&store, registry, q, random_opts(Seed::Value(1))));
    let unordered = run(&store, registry, q, SearchOptions::default());
    assert_eq!(sorted(all), sorted(names(&unordered)));
    assert_eq!(unordered.seed, None);
    let seed_of = |opts| run(&store, registry, q, opts).seed;
    let rand = seed_of(random_opts(Seed::Rand));
    assert!(rand.is_some());
    assert_ne!(rand, seed_of(random_opts(Seed::Rand)));
}

#[test]
fn random_top_n_sets_are_independent_across_seeds() {
    let (store, registry) = files();
    let mut pairs = HashSet::new();
    for seed in 0..32 {
        let top = sorted(names(&run(
            &store,
            registry,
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
    assert!(pairs.len() >= 90, "{}", pairs.len());
}

#[test]
fn seed_without_random_order_is_error() {
    let (store, registry) = files();
    let opts = SearchOptions {
        order: vec![Order::desc("size")],
        seed: Seed::Value(5),
        ..Default::default()
    };
    assert!(ttfm::search::search_nowarn(
        &store,
        registry,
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
        registry,
        "extension:txt",
        opts
    )
    .is_err());
}

#[test]
fn random_pages_match_between_live_and_cache() {
    let (store, registry) = files();
    for q in ["extension:txt", "filename:", "*:*", "type:*"] {
        let page = |n, offset, cid: Option<&String>| {
            let opts = SearchOptions {
                n: Some(n),
                offset: Some(offset),
                cid: cid.cloned(),
                ..random_opts(Seed::Default)
            };
            run(&store, registry, q, opts)
        };
        let first = page(5, 0, None);
        let cid = first.cid.clone().unwrap();
        let second = page(5, 5, Some(&cid));
        assert_eq!(second.cid.as_ref(), Some(&cid), "{q}");
        assert!(!second.progress.is_done, "{q}");
        ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
        let cached = page(5, 5, Some(&cid));
        assert!(cached.progress.is_done && cached.has_more, "{q}");
        assert_eq!(names(&cached), names(&second), "{q}");
        let both = names(&page(10, 0, Some(&cid)));
        assert_eq!(both, [names(&first), names(&second)].concat(), "{q}");
    }
}

#[test]
fn same_cid_can_be_reordered_from_cache() {
    let (store, registry) = files();
    let q = "extension:txt";
    ttfm::search::run_cache_worker(store.db_dir.clone(), "c1", q).unwrap();
    let by_size = run(
        &store,
        registry,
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
            registry,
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
fn random_default_seed_does_not_take_over_cid_of_another_query() {
    let (store, registry) = files();
    let other = run(
        &store,
        registry,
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
        registry,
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
fn random_default_seed_never_writes_cache_under_a_non_uuid_cid() {
    let (store, registry) = files();
    let resp = run(
        &store,
        registry,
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
    let (store, registry) = files();
    let q = "extension:txt";
    let cid = run(
        &store,
        registry,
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
    let short = names(
        &ttfm::search::search_short(
            &store,
            registry,
            q,
            opts(),
            &mut Vec::new(),
        )
        .unwrap(),
    );
    assert_eq!(short, names(&run(&store, registry, q, opts())));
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
fn projections_are_ordered_by_the_keys_they_show() {
    let (store, registry) = files();
    let by = |q: &str, order: Order| {
        let opts = SearchOptions {
            order: vec![order],
            ..Default::default()
        };
        run(&store, registry, q, opts)
    };
    let extensions = |order| names(&by("extension:", order));
    assert_eq!(extensions(Order::asc("extension")), ["md", "rs", "txt"]);
    assert_eq!(extensions(Order::desc("extension")), ["txt", "rs", "md"]);

    let nest = by("parentdir: &: extension:", Order::desc("extension"));
    let shown: Vec<String> = nest
        .results
        .iter()
        .map(|r| {
            let tags = &r.representative.tags;
            tags.iter()
                .find(|t| t.tag_type().as_str() == "extension")
                .unwrap()
                .as_str()
        })
        .collect();
    assert!(shown.len() > 1);
    assert_eq!(shown, sorted_desc(shown.clone()));

    let merged =
        names(&by("extension: | parentdir:", Order::desc("extension")));
    assert!(merged.len() > 3);
    assert_eq!(merged, sorted_desc(merged.clone()));

    for key in ["parentdir", "extension", "filename"] {
        by(NESTS, Order::desc(key));
    }
}

const NESTS: &str = "(parentdir: &: extension:) | (parentdir: &: filename:)";

#[test]
fn a_key_the_projection_lacks_is_an_error() {
    let (store, registry) = files();
    let error = |q: &str, order: Vec<Order>| {
        let opts = SearchOptions {
            order,
            ..Default::default()
        };
        ttfm::search::search_nowarn(&store, registry, q, opts)
            .unwrap_err()
            .to_string()
    };
    for order in [
        vec![Order::desc("size")],
        vec![Order::asc("extension"), Order::asc("size")],
    ] {
        let err = error("extension:", order);
        assert!(err.contains("size") && err.contains("extension"), "{err}");
    }
    let err = error(NESTS, vec![Order::asc("size")]);
    assert_eq!(err.matches("parentdir").count(), 1, "{err}");
}

#[test]
fn a_scalar_result_takes_no_order() {
    let mut s = Session::read_only();
    let q = "count(extension:txt)";
    let order = vec![Order::desc("size"), Order::random()];
    assert_eq!(s.expected_names(q, order), s.expected_names(q, vec![]));

    s.dispatch(&format!("s {q}"));
    assert!(!s.out.contains("o \x1b[2morder"), "{}", s.out);
    s.dispatch("o size:");
    assert!(s.state.order().is_empty());
    assert_eq!(s.state.prompt_string(200), format!("[{q}] "));
    s.dispatch("s extension:");
    assert!(s.out.contains("o \x1b[2morder"), "{}", s.out);
}

#[test]
fn next_page_hint_carries_order_and_explicit_seed() {
    let (store, registry) = files();
    let q = "extension:txt";
    let hint = |opts: SearchOptions| {
        let resp = run(&store, registry, q, opts.clone());
        let out = print_to_string(
            &store,
            registry,
            &resp,
            q,
            FormatOptions {
                current_offset: Some(5),
                search: opts,
                ..Default::default()
            },
        );
        (out, resp.cid.unwrap(), resp.seed)
    };

    let (out, cid, _) = hint(SearchOptions {
        n: Some(5),
        ..random_opts(Seed::Value(7))
    });
    let expected = format!(
        "ttfm search 'extension:txt' -n 5 --order 'random' --offset 5 --seed 7 --cid {cid}"
    );
    assert!(out.contains(&expected), "{out}");

    let (out, _, _) = hint(SearchOptions {
        n: Some(5),
        order: vec![Order::desc("size")],
        ..Default::default()
    });
    assert!(
        out.contains("--order 'size: ::desc' --offset 5 --cid "),
        "{out}"
    );
    assert!(!out.contains("--seed"), "{out}");

    let (out, _, _) = hint(SearchOptions {
        n: Some(5),
        ..random_opts(Seed::Default)
    });
    assert!(out.contains("--order 'random' --offset 5 --cid "), "{out}");
    assert!(!out.contains("--seed"), "{out}");

    let (out, cid, seed) = hint(SearchOptions {
        n: Some(5),
        ..random_opts(Seed::Rand)
    });
    let expected = format!("--seed {} --cid {cid}", seed.unwrap());
    assert!(out.contains(&expected), "{out}");
}

#[test]
fn random_order_output_shows_seed() {
    let (store, registry) = files();
    let printed = |q: &str, opts: SearchOptions, is_interactive: bool| {
        let resp = run(&store, registry, q, opts);
        let options = FormatOptions {
            is_interactive,
            ..FormatOptions::default()
        };
        print_to_string(&store, registry, &resp, q, options)
    };
    for (q, is_interactive, line, end) in [
        ("extension:txt", false, "Total: ", " seed = 7"),
        ("extension:", false, "Total: ", " seed = 7"),
        (
            "extension:txt",
            true,
            "items matched.",
            "items matched. seed = 7",
        ),
    ] {
        let out = printed(q, random_opts(Seed::Value(7)), is_interactive);
        assert!(!out.contains("Seed:"), "{q}: {out}");
        let count_line = out.lines().find(|l| l.contains(line)).unwrap();
        assert!(count_line.ends_with(end), "{q}: {out}");
    }
    for (q, opts) in [
        ("count(extension:txt)", random_opts(Seed::Value(7))),
        ("extension:txt", SearchOptions::default()),
    ] {
        let out = printed(q, opts, false);
        assert!(!out.contains("Seed:") && !out.contains("seed = "), "{out}");
    }
}

struct Session {
    store: Store,
    registry: TagRegistry,
    _dir: Option<TempDir>,
    state: State,
    out: String,
    err: String,
}

impl Session {
    fn new() -> Self {
        let (store, registry, dir) = setup();
        Self::open(store, registry, Some(dir))
    }

    fn read_only() -> Self {
        Self::open(files().0, TagRegistry::with_standard(), None)
    }

    fn open(store: Store, registry: TagRegistry, dir: Option<TempDir>) -> Self {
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
fn interactive_order_is_kept_while_paging_until_the_default_is_chosen() {
    let mut s = Session::read_only();
    let q = "extension:txt | extension:rs";
    s.dispatch(&format!("s {q}"));
    s.dispatch("o size: ::desc");
    assert_eq!(s.page_start(), 0);
    assert!(s.out.contains("o \x1b[2morder\x1b[0m"), "{}", s.out);
    let mut shown = s.shown_names();
    assert_eq!(shown.len(), 20);
    s.dispatch("n");
    assert!(s.page_start() > 0);
    shown.extend(s.shown_names());
    assert_eq!(shown, s.expected_names(q, vec![Order::desc("size")]));

    s.dispatch("o random");
    s.dispatch("n");
    assert!(s.page_start() > 0);
    s.dispatch("o default");
    assert!(s.state.order().is_empty(), "{:?}", s.state.order());
    assert_eq!(s.state.seed(), Seed::Default);
    assert_eq!(s.page_start(), 0);
    assert_eq!(s.state.prompt_string(200), format!("[{q}] "));
    assert_eq!(s.shown_names(), s.expected_names(q, vec![])[..20]);
}

#[test]
fn interactive_random_reshuffles_each_time_and_keeps_seed_while_paging() {
    let mut s = Session::read_only();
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
fn interactive_order_lasts_until_a_new_search() {
    let mut s = Session::read_only();
    let offers_default =
        |s: &Session, line| s.complete(line).iter().any(|k| k == "default");
    s.dispatch("s extension:txt");
    assert_eq!(s.state.prompt_string(200), "[extension:txt] ");
    assert!(!offers_default(&s, "o "));
    s.dispatch("o size: ::desc");
    assert_eq!(
        s.state.prompt_string(200),
        "[extension:txt] (size: ::desc) "
    );
    assert!(offers_default(&s, "o ") && offers_default(&s, "o de"));
    s.dispatch("s extension:rs");
    assert!(s.state.order().is_empty());
    assert_eq!(s.state.seed(), Seed::Default);
}

#[test]
fn interactive_order_that_does_not_apply_keeps_the_current_view() {
    let mut s = Session::read_only();
    for (search, order, key) in [
        ("s extension:", "o size: ::desc", "size"),
        ("s extension:txt", "o nosuch:", "nosuch"),
    ] {
        s.dispatch(search);
        let before = s.state.clone();
        s.dispatch(order);
        assert!(s.err.contains(key), "{}", s.err);
        assert_eq!(s.state, before);
    }
}

#[test]
fn order_completion_offers_only_the_keys_the_shown_result_accepts() {
    let mut s = Session::read_only();
    s.dispatch("s extension:");
    let keys = s.complete("o ");
    assert!(keys.iter().any(|k| k == "extension:"), "{keys:?}");
    assert!(keys.iter().any(|k| k == "random"), "{keys:?}");
    assert!(!keys.iter().any(|k| k == "size:"), "{keys:?}");
    s.dispatch(&format!("s {NESTS}"));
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

fn tag(store: &Store, registry: &TagRegistry, query: &str, edit_query: &str) {
    ttfm::edit::edit(
        store,
        registry,
        ttfm::edit::EditOp::Tag {
            search_query: query,
            edit_query: (!edit_query.is_empty()).then_some(edit_query),
        },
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
    let cid = uuid::Uuid::new_v4().to_string();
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
fn order_key_on_items_must_be_an_existing_type() {
    let (store, registry) = tagged_files();
    let q = "extension:txt";
    let search = |key: &str, n: Option<usize>, cid: Option<String>| {
        let opts = SearchOptions {
            order: vec![Order::asc(key)],
            n,
            cid,
            ..Default::default()
        };
        ttfm::search::search_nowarn(&store, registry, q, opts)
    };
    for key in ["rank", "item_id", "year", "priority"] {
        let res = search(key, None, None);
        assert!(res.is_ok(), "{key}: {:?}", res.err());
    }
    let cid = search("size", Some(5), None).unwrap().cid.unwrap();
    ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
    for (n, cid) in [(None, None), (Some(5), None), (Some(5), Some(cid))] {
        let err = search("nosuch", n, cid).unwrap_err();
        assert!(err.to_string().contains("nosuch"), "{err}");
    }
}

#[test]
fn user_types_order_numbers_by_size_and_several_labels_by_the_first_one() {
    let (store, registry) = tagged_files();
    let check = |q, order, expected: [&str; 3]| {
        let expected = expected.map(|n| format!("{n}.txt"));
        let expected = expected.each_ref().map(String::as_str);
        assert_order(&store, registry, q, order, &expected);
    };
    check("year:*", Order::asc("year"), ["at00", "at02", "at01"]);
    check("year:*", Order::desc("year"), ["at01", "at02", "at00"]);
    check("proj:*", Order::asc("proj"), ["at00", "at02", "at01"]);
    check("proj:*", Order::desc("proj"), ["at00", "at01", "at02"]);
    let named_random = Order::parse_list("random:").unwrap().remove(0);
    check("random:*", named_random, ["at01", "at00", "at02"]);
}

#[test]
fn notes_are_ordered_by_their_value_and_kind() {
    let (store, registry) = tagged_files();
    let q = "item_kind:item";
    let (asc, desc) = (["2", "10", "20"], ["20", "10", "2"]);
    assert_order(&store, registry, q, Order::asc("score"), &asc);
    assert_order(&store, registry, q, Order::desc("score"), &desc);

    let q = "extension:md | item_kind:item";
    for (order, files) in [
        (Order::asc("item_kind"), 0..2),
        (Order::desc("item_kind"), 3..5),
    ] {
        let (live, cached) =
            ordered_names_live_and_cached(&store, registry, q, order);
        assert_eq!(live, cached);
        assert_eq!(sorted(live[files].to_vec()), ["am.md", "bm.md"]);
    }
}

#[test]
fn ordering_by_directory_sorts_directories_by_name_and_files_last() {
    let (store, registry) = files();
    let root = files_fixture().root.path().canonicalize().unwrap();
    let parent = root.join("files");
    let q = format!("parentdir:{} | filename:am.md", parent.display());
    let (asc, desc) = (["a", "b", "am.md"], ["b", "a", "am.md"]);
    assert_order(&store, registry, &q, Order::asc("directory"), &asc);
    assert_order(&store, registry, &q, Order::desc("directory"), &desc);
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
    let cid = uuid::Uuid::new_v4().to_string();
    ttfm::search::run_cache_worker(store.db_dir.clone(), &cid, q).unwrap();
    let cached = run(store, registry, q, opts(Some(cid)));
    assert!(cached.progress.is_done, "{q}");
    (ids(live), ids(cached))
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
fn interactive_edits_keep_the_order_until_the_result_is_a_scalar() {
    let mut s = Session::new();
    let (q, order) = ("extension:txt", vec![Order::desc("size")]);
    s.dispatch("s extension:txt");
    s.dispatch("o size: ::desc");
    s.dispatch("t \"extension:txt\" project:alpha");
    assert_eq!(s.state.order(), order);
    let expected = s.expected_names(q, order.clone());
    assert_eq!(s.shown_names(), expected);

    s.dispatch("t \"filename:at05.txt | filename:bt02.txt\" mood:happy");
    s.dispatch("s extension:txt");
    s.dispatch("o size: ::desc");
    assert_eq!(s.shown_names(), expected);
    let search = SearchOptions {
        order,
        ..Default::default()
    };
    let resp = run(&s.store, &s.registry, q, search.clone());
    let options = FormatOptions {
        search,
        ..Default::default()
    };
    s.out = print_to_string(&s.store, &s.registry, &resp, q, options);
    assert_eq!(s.shown_names(), expected);

    s.dispatch("t \"count(extension:txt)\" \"\"");
    assert_eq!(s.state.last_query(), Some("count(extension:txt)"));
    assert!(s.state.order().is_empty(), "{:?}", s.state.order());
    assert_eq!(s.state.prompt_string(200), "[count(extension:txt)] ");
}

#[test]
fn interactive_edit_that_removes_the_order_key_guides_how_to_reorder() {
    let mut s = Session::new();
    let q = "extension:txt | extension:md";
    s.dispatch("s extension:md");
    s.dispatch("t \"extension:md\" project:alpha");
    s.dispatch(&format!("s {q}"));
    s.dispatch("o project:");
    s.dispatch("u \"extension:md\" project:");
    for part in [
        "project",
        "The list above is from before the edit.",
        "'o default'",
        "'o <order>'",
    ] {
        assert!(s.err.contains(part), "{part}: {}", s.err);
    }
    assert_eq!(s.state.last_query(), Some(q));
    assert_eq!(s.state.order(), [Order::asc("project")]);
    assert!(s.state.prompt_string(200).contains("(project:)"));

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
