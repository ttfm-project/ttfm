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
use std::io::IsTerminal;
use ttfm::cli::args::{build_write_options, Cli, Commands};
use ttfm::cli::format::{
    format_replace_result, format_tag_result, format_untag_result,
    print_results_with_options, print_simple_results, ColorWarningSink,
    FormatOptions,
};
use ttfm::cli::progress::MultiStageProgressView;
use ttfm::config::Config;
use ttfm::db::Store;
use ttfm::edit::{edit, EditOp};
use ttfm::safe_println;
use ttfm::tag::TagRegistry;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if ttfm::search::maybe_run_worker()? {
        return Ok(());
    }

    let cli = Cli::parse();
    run(cli)
}

fn open_store_and_initialize(
    db_dir: &std::path::Path,
    registry: &TagRegistry,
) -> Result<Store, Box<dyn std::error::Error>> {
    let store = Store::open(db_dir)?;
    ttfm::indexing::Indexer::new(&store, registry).initialize_tables()?;
    registry.load_type_configs(&store)?;
    Ok(store)
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(Commands::Clear { all: true, target }) = &cli.command {
        let home = ttfm::get_ttfm_home()?;
        let config = Config::try_load_from_dir(&home)?;
        let write_opts = build_write_options(&cli, &config);
        let clear_target = ttfm::itemfile::resolve_clear_all_for_home(
            &home,
            target.as_deref(),
        )?;
        let plan = ttfm::itemfile::inspect_clear_all(&home, clear_target)?;
        let hint_hash = plan
            .delete_db
            .then_some(plan.current_db_hash.as_deref())
            .flatten();
        {
            let mut stderr = std::io::stderr();
            let mut sink = ColorWarningSink {
                writer: &mut stderr,
            };
            ttfm::itemfile::warn_absent_villas_for_clear(
                &plan.absent_villas,
                hint_hash,
                &mut sink,
            );
        }
        let has_prompt_work = plan.itemfile_count > 0
            || !plan.absent_villas.is_empty()
            || (!plan.delete_db && !plan.villa_gen_dirs.is_empty());
        if write_opts.confirm != ttfm::config::ConfirmMode::Never
            && has_prompt_work
        {
            let warn = ttfm::itemfile::format_clear_all_warning(
                plan.itemfile_count,
                &plan.absent_villas,
                hint_hash,
            );
            if plan.delete_db {
                eprint!(
                    "{warn} Clear entire database including itemfiles? [y/N]: "
                );
            } else {
                eprint!("{warn} Delete selected villa generation? [y/N]: ");
            }
            use std::io::Write as _;
            std::io::stderr().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let ans = line.trim().to_lowercase();
            if ans != "y" && ans != "yes" {
                safe_println!("Cancelled.");
                return Ok(());
            }
        }
        ttfm::itemfile::execute_clear_all_itemfiles(&plan)?;
        if plan.delete_db {
            Store::delete_database(home.join("db").as_path())?;
            safe_println!("Database cleared successfully.");
        } else {
            safe_println!("Villa generation cleared successfully.");
        }
        return Ok(());
    }

    if let Some(Commands::Completion { shell }) = &cli.command {
        print!("{}", shell.script());
        return Ok(());
    }

    if let Some(Commands::Complete {
        offset,
        point,
        wordbreaks,
        shell,
        query,
    }) = &cli.command
    {
        let line = query.join(" ");
        let default_wb = ttfm::cli::shell_completion::BASH_DEFAULT_WORDBREAKS;
        let wb = wordbreaks.as_deref().unwrap_or(default_wb);
        let pt = point.unwrap_or(line.len());
        let off = offset.unwrap_or(0);
        let lim = ttfm::cli::shell_completion::DEFAULT_SHELL_COMPLETION_LIMIT;
        let dry_outcome =
            ttfm::cli::shell_completion::evaluate_shell_completion(
                None, &line, pt, wb, *shell, off, lim,
            );
        match dry_outcome {
            ttfm::cli::shell_completion::ShellCompletionOutcome::Completed(
                cands,
            ) if !cands.is_empty() => {
                for c in cands {
                    println!("{c}");
                }
                return Ok(());
            }
            ttfm::cli::shell_completion::ShellCompletionOutcome::Fallback => {
                std::process::exit(
                    ttfm::cli::shell_completion::EXIT_SHELL_FALLBACK,
                );
            }
            _ => {}
        }
        let home = ttfm::get_ttfm_home()?;
        let db_dir = home.join("db");
        if !db_dir.exists() {
            return Ok(());
        }
        let mut registry = TagRegistry::with_standard();
        let config = Config::load();
        if config.plugins.enabled {
            registry
                .load_from_dir(home.join("plugins"), &config.plugins.status)?;
            registry.load_builtins(&config.plugins.status)?;
        }
        let store = open_store_and_initialize(&db_dir, &registry)?;
        let outcome = ttfm::cli::shell_completion::evaluate_shell_completion(
            Some((&store, &registry)),
            &line,
            pt,
            wb,
            *shell,
            off,
            lim,
        );
        if let ttfm::cli::shell_completion::ShellCompletionOutcome::Completed(
            cands,
        ) = outcome
        {
            for c in cands {
                println!("{c}");
            }
        }
        return Ok(());
    }

    if let Some(Commands::Clear { all: false, .. }) = cli.command {
        let home = ttfm::get_ttfm_home()?;
        let store = Store::open(home.join("db"))?;
        store.clear_index()?;
        safe_println!("File indexes cleared successfully.");
        return Ok(());
    }

    let home = ttfm::get_ttfm_home()?;
    let plugins_dir = home.join("plugins");
    if !plugins_dir.exists() {
        std::fs::create_dir_all(&plugins_dir)?;
    }

    let mut registry = TagRegistry::with_standard();
    let config = Config::load();

    if config.plugins.enabled {
        registry.load_from_dir(
            ttfm::get_ttfm_plugins_dir()?,
            &config.plugins.status,
        )?;
        registry.load_builtins(&config.plugins.status)?;
    }

    let store = open_store_and_initialize(&home.join("db"), &registry)?;

    let write_opts = build_write_options(&cli, &config);

    if let Some(opt_query) = cli.interactive {
        let initial_query = opt_query.as_deref();
        let mut interactive_write_options = write_opts.clone();
        if !cli.yes && cli.confirm != Some(ttfm::config::ConfirmMode::Never) {
            interactive_write_options.confirm =
                ttfm::config::ConfirmMode::Always;
        }
        if std::io::stdin().is_terminal() {
            return ttfm::cli::interactive::runner::run_interactive_terminal(
                &store,
                &registry,
                &config,
                interactive_write_options,
                initial_query,
                cli.quiet,
            );
        } else {
            return ttfm::cli::interactive::runner::run_interactive_stream(
                &store,
                &registry,
                &config,
                interactive_write_options,
                initial_query,
                std::io::stdin(),
                &mut std::io::stdout(),
                &mut std::io::stderr(),
                cli.quiet,
            )
            .map_err(|e| e.into());
        }
    }

    match &cli.command {
        Some(cmd) => match cmd {
            Commands::Index { paths, dry_run } => {
                safe_println!(
                    "Indexing directories: {:?} (dry-run: {})",
                    paths,
                    dry_run
                );

                let enabled = !cli.quiet && std::io::stderr().is_terminal();
                let view = MultiStageProgressView::for_stderr(enabled);
                let summary = ttfm::indexing::Indexer::new(&store, &registry)
                    .run_with_summary(
                    paths,
                    Some(&|p| view.handle_progress(p)),
                    *dry_run,
                )?;

                if *dry_run {
                    view.finish_dry_run();
                } else {
                    view.finish();
                }

                safe_println!(
                    "Done! Successfully indexed {} files.",
                    summary.indexed
                );
                if summary.inherited_by_path > 0 {
                    safe_println!(
                        "Notice: {} item(s) inherited by matching path.",
                        summary.inherited_by_path
                    );
                }
                if summary.removed_tagged > 0 {
                    safe_println!(
                        "Notice: {} tagged item(s) moved to removed_files.",
                        summary.removed_tagged
                    );
                }
            }
            Commands::Search {
                query,
                short,
                wide,
                n,
                offset,
                cid,
                order,
                seed,
            } => {
                let order = order
                    .as_deref()
                    .map(ttfm::types::Order::parse_list)
                    .transpose()
                    .map_err(anyhow::Error::msg)?
                    .unwrap_or_default();
                let opts = ttfm::SearchOptions {
                    n: Some(n.unwrap_or(100)),
                    offset: *offset,
                    cid: cid.clone(),
                    order,
                    seed: *seed,
                    ..Default::default()
                };
                let mut stderr = std::io::stderr();
                let mut sink = ColorWarningSink {
                    writer: &mut stderr,
                };
                if *short {
                    let response = ttfm::search::search_short(
                        &store, &registry, query, opts, &mut sink,
                    )?;
                    print_simple_results(&registry, &response);
                } else {
                    safe_println!("Searching for: '{}'", query);
                    let response = ttfm::search::search(
                        &store,
                        &registry,
                        query,
                        opts.clone(),
                        &mut sink,
                    )?;
                    print_results_with_options(
                        &store,
                        &registry,
                        &response,
                        query,
                        n.unwrap_or(100),
                        &mut std::io::stdout(),
                        FormatOptions {
                            is_interactive: false,
                            wide: *wide,
                            col_offset: 0,
                            current_offset: Some(
                                offset.unwrap_or(0) + response.results.len(),
                            ),
                            search: opts,
                        },
                    );
                }
            }
            Commands::Tag {
                search_query,
                edit_query,
            } => {
                let edit_query_opt = if edit_query.is_empty() {
                    None
                } else {
                    Some(edit_query.as_str())
                };
                let mut stderr = std::io::stderr();
                let resp = edit(
                    &store,
                    &registry,
                    EditOp::Tag {
                        search_query,
                        edit_query: edit_query_opt,
                    },
                    write_opts,
                    &mut ColorWarningSink {
                        writer: &mut stderr,
                    },
                )?;
                safe_println!("{}", format_tag_result(&resp));
            }
            Commands::Untag {
                search_query,
                tag_query,
                condition,
            } => {
                let mut stderr = std::io::stderr();
                let resp = edit(
                    &store,
                    &registry,
                    EditOp::Untag {
                        search_query,
                        tag_query: tag_query.as_str(),
                        tag_condition: condition.as_deref(),
                    },
                    write_opts,
                    &mut ColorWarningSink {
                        writer: &mut stderr,
                    },
                )?;
                safe_println!("{}", format_untag_result(&resp));
            }
            Commands::Replace { old, new_tag } => {
                let mut stderr = std::io::stderr();
                let resp = edit(
                    &store,
                    &registry,
                    EditOp::Replace { old, new: new_tag },
                    write_opts,
                    &mut ColorWarningSink {
                        writer: &mut stderr,
                    },
                )?;
                safe_println!("{}", format_replace_result(&resp));
            }
            Commands::Decal {
                from,
                type_query,
                to,
            } => {
                let mut stderr = std::io::stderr();
                let resp = edit(
                    &store,
                    &registry,
                    EditOp::Decal {
                        from,
                        type_query,
                        to,
                    },
                    write_opts,
                    &mut ColorWarningSink {
                        writer: &mut stderr,
                    },
                )?;
                safe_println!("{}", format_tag_result(&resp));
            }
            Commands::Clear { .. } => unreachable!("Handled early"),
            Commands::Complete { .. } => unreachable!("Handled early"),
            Commands::Completion { .. } => unreachable!("Handled early"),
            Commands::Note { content } => {
                let mut stderr = std::io::stderr();
                let edit_query = ttfm::edit::note_edit_query(content);
                let resp = edit(
                    &store,
                    &registry,
                    EditOp::Tag {
                        search_query: "new:::",
                        edit_query: Some(edit_query.as_str()),
                    },
                    write_opts,
                    &mut ColorWarningSink {
                        writer: &mut stderr,
                    },
                )?;
                safe_println!("{}", format_tag_result(&resp));
            }
        },
        None => {
            safe_println!("No command specified. Run with --help for usage.");
        }
    }

    Ok(())
}
