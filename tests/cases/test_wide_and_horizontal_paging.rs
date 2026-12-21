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
use tempfile::TempDir;
use ttfm::{
    cli::args::{Cli, Commands},
    cli::format::{print_results_with_options, FormatOptions},
    cli::interactive::command::{dispatch_command, parse_command},
    cli::interactive::state::State,
    config::Config,
    db::Store,
    edit::WriteOptions,
    indexing::Indexer,
    tag::TagRegistry,
    SearchOptions,
};

use super::test_terminal_width_formatting::TEST_MUTEX;

struct EnvVarGuard<'a>(&'a str);
impl<'a> Drop for EnvVarGuard<'a> {
    fn drop(&mut self) {
        std::env::remove_var(self.0);
    }
}

fn setup_wide_fixture() -> (Store, TagRegistry, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..21 {
        std::fs::write(root.join(format!("sample{i:02}.txt")), "hello")
            .unwrap();
    }

    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();
    (store, registry, dir)
}

#[test]
fn test_cli_wide_argument_parsing() {
    let cli = Cli::try_parse_from(["ttfm", "search", "extension:rs", "--wide"])
        .unwrap();
    match cli.command {
        Some(Commands::Search { wide, .. }) => assert!(wide),
        _ => panic!("Expected Search command with wide=true"),
    }
    let cli_short =
        Cli::try_parse_from(["ttfm", "search", "extension:rs", "-w"]).unwrap();
    match cli_short.command {
        Some(Commands::Search { wide, .. }) => assert!(wide),
        _ => panic!("Expected Search command with wide=true"),
    }
}

#[test]
fn test_search_wide_option_prints_all_columns_without_truncation() {
    let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("COLUMNS", "60");
    let _env_guard = EnvVarGuard("COLUMNS");
    let (store, registry, _dir) = setup_wide_fixture();
    let response = ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:txt",
        SearchOptions::default(),
    )
    .unwrap();

    let mut out_normal = Vec::new();
    print_results_with_options(
        &store,
        &registry,
        &response,
        "extension:txt",
        100,
        &mut out_normal,
        FormatOptions {
            is_interactive: false,
            wide: false,
            col_offset: 0,
            ..Default::default()
        },
    );

    let mut out_wide = Vec::new();
    print_results_with_options(
        &store,
        &registry,
        &response,
        "extension:txt",
        100,
        &mut out_wide,
        FormatOptions {
            is_interactive: false,
            wide: true,
            col_offset: 0,
            ..Default::default()
        },
    );

    let text_normal = String::from_utf8(out_normal).unwrap();
    let text_wide = String::from_utf8(out_wide).unwrap();
    assert!(text_normal.contains("..."));
    assert!(!text_wide.contains("..."));
}

#[test]
fn test_interactive_column_scroll_redraws_the_shown_page_without_searching() {
    let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("COLUMNS", "60");
    let _env_guard = EnvVarGuard("COLUMNS");
    let (store, registry, _dir) = setup_wide_fixture();
    let mut state = State::new();
    let mut shown = |line: &str| {
        let cmd = parse_command(line, state.last_query().is_some()).unwrap();
        let mut out = Vec::new();
        dispatch_command(
            cmd,
            &mut state,
            &store,
            &registry,
            &Config::default(),
            WriteOptions::default(),
            &mut String::new(),
            &mut std::io::Cursor::new(b""),
            &mut out,
            &mut Vec::new(),
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let text = console::strip_ansi_codes(&out).to_string();
        let ids: Vec<String> = text
            .lines()
            .filter(|l| l.starts_with("File("))
            .map(|l| l.split_whitespace().next().unwrap().to_string())
            .collect();
        (text, ids)
    };
    let is_scrolled = |text: &str| {
        text.lines().any(|l| {
            l.strip_prefix("item_id")
                .is_some_and(|rest| rest.trim_start().starts_with("..."))
        })
    };

    let (text, first_page) = shown("s extension:txt");
    assert!(text.contains("...") && !is_scrolled(&text), "{text}");
    assert_eq!(first_page.len(), 20);

    let (_, second_page) = shown("n");
    assert_eq!(second_page.len(), 1);
    assert!(!first_page.contains(&second_page[0]));
    for (key, scrolled) in [(">", true), ("<", false)] {
        let (text, ids) = shown(key);
        assert_eq!(is_scrolled(&text), scrolled, "{key}: {text}");
        assert_eq!(ids, second_page, "{key}");
    }

    let (text, _) = shown("s extension:txt");
    assert!(text.contains("Searching..."), "{text}");
    std::fs::remove_dir_all(&store.db_dir).unwrap();
    for (key, scrolled) in [(">", true), ("<", false)] {
        let (text, ids) = shown(key);
        assert_eq!(is_scrolled(&text), scrolled, "{key}: {text}");
        assert!(!text.contains("Searching..."), "{key}: {text}");
        assert_eq!(ids, first_page, "{key}");
    }
}

#[test]
fn test_search_wide_projection_bypasses_truncation() {
    let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("COLUMNS", "40");
    let _env_guard = EnvVarGuard("COLUMNS");
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..20 {
        std::fs::write(
            root.join(format!("file_long_name_{i:02}.txt")),
            "hello",
        )
        .unwrap();
    }
    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();

    let response = ttfm::search::search_nowarn(
        &store,
        &registry,
        "extension:",
        SearchOptions::default(),
    )
    .unwrap();

    let mut out_normal = Vec::new();
    print_results_with_options(
        &store,
        &registry,
        &response,
        "extension:",
        100,
        &mut out_normal,
        FormatOptions {
            is_interactive: false,
            wide: false,
            col_offset: 0,
            ..Default::default()
        },
    );

    let mut out_wide = Vec::new();
    print_results_with_options(
        &store,
        &registry,
        &response,
        "extension:",
        100,
        &mut out_wide,
        FormatOptions {
            is_interactive: false,
            wide: true,
            col_offset: 0,
            ..Default::default()
        },
    );

    let text_normal = String::from_utf8(out_normal).unwrap();
    let text_wide = String::from_utf8(out_wide).unwrap();
    assert!(text_normal.contains("..."));
    assert!(!text_wide.contains("..."));
}

#[test]
fn test_table_wrapping_for_oversized_column() {
    let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("COLUMNS", "60");
    let _env_guard = EnvVarGuard("COLUMNS");
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("files");
    std::fs::create_dir_all(&root).unwrap();
    let long_name = "this_is_an_extremely_long_filename_that_exceeds_sixty_columns_terminal_width_test.txt";
    std::fs::write(root.join(long_name), "hello").unwrap();

    let db_dir = base.join("db");
    let registry = TagRegistry::with_standard();
    let store = Store::open(&db_dir).unwrap();
    Indexer::new(&store, &registry).initialize_tables().unwrap();
    Indexer::new(&store, &registry)
        .run_single(&root, None, false)
        .unwrap();

    let response = ttfm::search::search_nowarn(
        &store,
        &registry,
        "filename:*extremely_long*",
        SearchOptions::default(),
    )
    .unwrap();

    let mut out = Vec::new();
    print_results_with_options(
        &store,
        &registry,
        &response,
        "filename:*extremely_long*",
        100,
        &mut out,
        FormatOptions {
            is_interactive: true,
            wide: false,
            col_offset: 0,
            ..Default::default()
        },
    );

    let text =
        console::strip_ansi_codes(&String::from_utf8(out).unwrap()).to_string();
    assert!(text.contains("extremely_long_filename"));
    assert!(text.lines().count() >= 3);
}
