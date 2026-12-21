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

use std::fmt;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use crate::cli::format::{
    format_replace_result, format_tag_result, format_untag_result,
    print_results_with_options, ColorWarningSink, FormatOptions,
};
use crate::cli::interactive::prompt_input::is_prompt_cancelled;
use crate::cli::interactive::state::State;
use crate::cli::progress::MultiStageProgressView;
use crate::config::Config;
use crate::db::Store;
use crate::edit::new_target::NewTarget;
use crate::edit::EditResponse;
use crate::edit::{edit_with_io, refresh_query, EditOp, WriteOptions};
use crate::indexing::Indexer;
use crate::query::error::OrderKeyNotApplicable;
use crate::response::SearchResponse;
use crate::search::{result_cache, search, SearchOptions};
use crate::tag::TagRegistry;
use crate::types::{ItemId, Order, Seed};

pub const INTERACTIVE_PAGE_SIZE: usize = 20;
const MAX_HOUSED_REFRESH_IDS: usize = 20;
const MAX_EDITED_REFRESH_IDS: usize = 1000;

const REORDER_GUIDE: &str = "Use 'o default' to return to the default order, or 'o <order>' to choose another.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Search(String),
    Tag {
        search_query: String,
        edit_query: String,
    },
    Untag {
        search_query: String,
        edit_query: String,
    },
    Replace {
        old: String,
        new: String,
    },
    Decal {
        from: String,
        type_query: String,
        to: String,
    },
    Index(Vec<PathBuf>),
    ClearIndex {
        all: bool,
        target: Option<String>,
    },
    Next,
    Prev,
    Order(Vec<Order>),
    NextCols,
    PrevCols,
    Help,
    Menu,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandParseError {
    Empty,
    UnknownCommand(String),
    DisabledInInit(char),
    DisabledInSearched(String),
    QuoteRequired(String),
    MissingArgument(String),
    InvalidOrder(String),
}

impl fmt::Display for CommandParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandParseError::Empty => Ok(()),
            CommandParseError::UnknownCommand(cmd) => {
                write!(
                    f,
                    "Unknown command '{cmd}'. Type 'm' for available commands."
                )
            }
            CommandParseError::DisabledInInit(cmd) => {
                write!(
                    f,
                    "'{cmd}' is unavailable before searching. Please search first with 's <query>'."
                )
            }
            CommandParseError::DisabledInSearched(cmd) => {
                write!(
                    f,
                    "'{cmd}' is unavailable during search. Use 'q' to return to main menu first."
                )
            }
            CommandParseError::QuoteRequired(cmd) => {
                let (last, quoted) = argument_names(cmd).split_last().unwrap();
                let usage: Vec<String> = quoted
                    .iter()
                    .map(|a| format!("\"<{a}>\""))
                    .chain([format!("<{last}>")])
                    .collect();
                write!(
                    f,
                    "Arguments to '{cmd}' except the last must be enclosed in double quotes: {cmd} {}",
                    usage.join(" ")
                )
            }
            CommandParseError::MissingArgument(arg) => {
                write!(f, "Missing required argument: {arg}")
            }
            CommandParseError::InvalidOrder(msg) => {
                write!(f, "Invalid order: {msg}")
            }
        }
    }
}

impl std::error::Error for CommandParseError {}

pub fn parse_paths(rest: &str) -> Vec<PathBuf> {
    crate::util::split_path_words(rest)
        .into_iter()
        .filter(|w| !w.text.is_empty())
        .map(|w| PathBuf::from(w.text))
        .collect()
}

fn parse_clear_args(rest: &str) -> Result<Command, CommandParseError> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Ok(Command::ClearIndex {
            all: false,
            target: None,
        });
    }
    let (head, tail) = match trimmed.split_once(char::is_whitespace) {
        Some((h, t)) => (h, t.trim()),
        None => (trimmed, ""),
    };
    if head != "all" && head != "--all" {
        return Err(CommandParseError::UnknownCommand(format!(
            "clear {trimmed}"
        )));
    }
    if tail.is_empty() {
        return Ok(Command::ClearIndex {
            all: true,
            target: None,
        });
    }
    let unquoted = strip_matching_quotes(tail);
    Ok(Command::ClearIndex {
        all: true,
        target: Some(unquoted.to_string()),
    })
}

fn strip_matching_quotes(s: &str) -> &str {
    for q in ['\'', '"'] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    s
}

fn argument_names(cmd_name: &str) -> &'static [&'static str] {
    match cmd_name {
        "r" => &["old", "new"],
        "d" => &["from", "type_query", "to"],
        _ => &["search_query", "edit_query"],
    }
}

fn take_quoted<'a>(
    rest: &'a str,
    cmd_name: &str,
    argument: &str,
) -> Result<(String, &'a str), CommandParseError> {
    let trimmed = rest.trim_start();
    if !trimmed.starts_with('"') {
        return Err(CommandParseError::QuoteRequired(cmd_name.to_string()));
    }
    let after_open = &trimmed[1..];
    let mut close_pos = None;
    let mut in_escape = false;
    for (i, c) in after_open.char_indices() {
        if in_escape {
            in_escape = false;
        } else if c == '\\' {
            in_escape = true;
        } else if c == '"' {
            let next_part = &after_open[i + 1..];
            if next_part.is_empty()
                || next_part.starts_with(char::is_whitespace)
            {
                close_pos = Some(i);
                break;
            }
        }
    }
    let Some(idx) = close_pos else {
        return Err(CommandParseError::QuoteRequired(cmd_name.to_string()));
    };
    let value = after_open[..idx].replace("\\\"", "\"");
    if value.trim().is_empty() {
        return Err(CommandParseError::MissingArgument(argument.to_string()));
    }
    Ok((value, &after_open[idx + 1..]))
}

fn last_argument(
    rest: &str,
    cmd_name: &str,
    argument: &str,
) -> Result<String, CommandParseError> {
    let remaining = rest.trim();
    if remaining.is_empty() {
        return Err(CommandParseError::MissingArgument(argument.to_string()));
    }
    if remaining == "\"\"" {
        if matches!(cmd_name, "u" | "r" | "d") {
            return Err(CommandParseError::MissingArgument(
                argument.to_string(),
            ));
        }
        return Ok(String::new());
    }
    if remaining.starts_with('"')
        && remaining.ends_with('"')
        && remaining.len() >= 2
    {
        let inner = &remaining[1..remaining.len() - 1];
        if !inner.contains('"') || inner.contains("\\\"") {
            let value = inner.replace("\\\"", "\"").trim().to_string();
            if value.is_empty() && matches!(cmd_name, "u" | "r" | "d") {
                return Err(CommandParseError::MissingArgument(
                    argument.to_string(),
                ));
            }
            return Ok(value);
        }
    }
    Ok(remaining.to_string())
}

pub fn parse_quoted_search_and_rest(
    rest: &str,
    cmd_name: &str,
) -> Result<(String, String), CommandParseError> {
    let names = argument_names(cmd_name);
    let (first, rest) = take_quoted(rest, cmd_name, names[0])?;
    Ok((first, last_argument(rest, cmd_name, names[1])?))
}

pub fn parse_command(
    line: &str,
    is_searched: bool,
) -> Result<Command, CommandParseError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(CommandParseError::Empty);
    }
    let (head, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((h, r)) => (h, r.trim()),
        None => (trimmed, ""),
    };

    match head {
        "s" => {
            let q = if rest.starts_with('"')
                && rest.ends_with('"')
                && rest.len() >= 2
            {
                let inner = &rest[1..rest.len() - 1];
                if !inner.contains('"') {
                    inner.trim()
                } else {
                    rest.trim()
                }
            } else {
                rest.trim()
            };
            if q.is_empty() {
                Err(CommandParseError::MissingArgument(
                    "search_query".to_string(),
                ))
            } else {
                Ok(Command::Search(q.to_string()))
            }
        }
        "t" => {
            if !is_searched {
                return Err(CommandParseError::DisabledInInit('t'));
            }
            let (search_query, edit_query) =
                parse_quoted_search_and_rest(rest, "t")?;
            Ok(Command::Tag {
                search_query,
                edit_query,
            })
        }
        "u" => {
            if !is_searched {
                return Err(CommandParseError::DisabledInInit('u'));
            }
            let (search_query, edit_query) =
                parse_quoted_search_and_rest(rest, "u")?;
            Ok(Command::Untag {
                search_query,
                edit_query,
            })
        }
        "r" => {
            if !is_searched {
                return Err(CommandParseError::DisabledInInit('r'));
            }
            let (old, new) = parse_quoted_search_and_rest(rest, "r")?;
            Ok(Command::Replace { old, new })
        }
        "d" => {
            if !is_searched {
                return Err(CommandParseError::DisabledInInit('d'));
            }
            let names = argument_names("d");
            let (from, rest) = take_quoted(rest, "d", names[0])?;
            let (type_query, rest) = take_quoted(rest, "d", names[1])?;
            Ok(Command::Decal {
                from,
                type_query,
                to: last_argument(rest, "d", names[2])?,
            })
        }
        "i" => {
            if is_searched {
                return Err(CommandParseError::DisabledInSearched(
                    "i".to_string(),
                ));
            }
            if rest.is_empty() {
                return Err(CommandParseError::MissingArgument(
                    "paths".to_string(),
                ));
            }
            let paths = parse_paths(rest);
            Ok(Command::Index(paths))
        }
        "n" => {
            if !is_searched {
                Err(CommandParseError::DisabledInInit('n'))
            } else {
                Ok(Command::Next)
            }
        }
        "p" | "prev" => {
            if !is_searched {
                Err(CommandParseError::DisabledInInit('p'))
            } else {
                Ok(Command::Prev)
            }
        }
        "o" => {
            if !is_searched {
                return Err(CommandParseError::DisabledInInit('o'));
            }
            if rest.is_empty() {
                return Err(CommandParseError::MissingArgument(
                    "order".to_string(),
                ));
            }
            Order::parse_list(rest)
                .map(Command::Order)
                .map_err(CommandParseError::InvalidOrder)
        }
        "h" | "help" => Ok(Command::Help),
        ">" => {
            if !is_searched {
                Err(CommandParseError::DisabledInInit('>'))
            } else {
                Ok(Command::NextCols)
            }
        }
        "<" => {
            if !is_searched {
                Err(CommandParseError::DisabledInInit('<'))
            } else {
                Ok(Command::PrevCols)
            }
        }
        "clear" => {
            if is_searched {
                Err(CommandParseError::DisabledInSearched("clear".to_string()))
            } else {
                parse_clear_args(rest)
            }
        }
        "m" => Ok(Command::Menu),
        "q" => Ok(Command::Quit),
        other => Err(CommandParseError::UnknownCommand(other.to_string())),
    }
}

fn render_response<W: Write>(
    resp: SearchResponse,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
) -> Result<(), Box<dyn std::error::Error>> {
    let cur_col_offset = state.current_col_offset();
    let cur_offset = match state {
        State::Searched { offset, .. } => Some(*offset),
        _ => None,
    };
    let paging = print_results_with_options(
        store,
        registry,
        &resp,
        &resp.query,
        INTERACTIVE_PAGE_SIZE,
        output,
        FormatOptions {
            is_interactive: true,
            wide: false,
            col_offset: cur_col_offset,
            current_offset: cur_offset,
            search: crate::search::SearchOptions {
                order: state.order().to_vec(),
                ..Default::default()
            },
        },
    );
    state.set_next_col_offset(if paging.has_next {
        Some(paging.next_col_offset)
    } else {
        None
    });
    state.set_page(resp);
    print_menu(output, state)?;
    Ok(())
}

fn redraw_page<W: Write>(
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut page) = state.take_page() else {
        return Ok(());
    };
    page.progress.is_done = !page
        .cid
        .as_deref()
        .is_some_and(|cid| result_cache(store).is_generating(cid));
    render_response(page, state, store, registry, output)
}

fn housed_refresh_query(housed_items: &[ItemId]) -> Option<String> {
    if housed_items.is_empty() {
        return None;
    }
    if housed_items.len() > MAX_HOUSED_REFRESH_IDS {
        return Some("itemfile:*".to_string());
    }
    Some(crate::search::item_ids_query(housed_items.iter().copied()))
}

fn edited_items_query<W: Write>(
    resp: &EditResponse,
    output: &mut W,
) -> std::io::Result<Option<String>> {
    if resp.edited_items.is_empty() {
        return Ok(None);
    }
    if resp.edited_items.len() > MAX_EDITED_REFRESH_IDS {
        writeln!(
            output,
            "Showing {MAX_EDITED_REFRESH_IDS} of {} edited items.",
            resp.edited_items.len()
        )?;
    }
    Ok(Some(crate::search::item_ids_query(
        resp.edited_items
            .iter()
            .take(MAX_EDITED_REFRESH_IDS)
            .copied(),
    )))
}

fn report_refresh_error<W: Write, E: Write>(
    err: &(dyn std::error::Error + 'static),
    state: &mut State,
    output: &mut W,
    err_out: &mut E,
) -> Result<(), Box<dyn std::error::Error>> {
    writeln!(err_out, "Error refreshing search: {err}")?;
    if err.downcast_ref::<OrderKeyNotApplicable>().is_some() {
        writeln!(
            err_out,
            "The list above is from before the edit. {REORDER_GUIDE}"
        )?;
    } else {
        state.clear();
    }
    print_menu(output, state)?;
    Ok(())
}

fn refresh_after_edit<W: Write, E: Write>(
    search_query: &str,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
    err_out: &mut E,
) -> Result<(), Box<dyn std::error::Error>> {
    refresh_after_edit_with_fallback(
        search_query,
        None,
        state,
        store,
        registry,
        output,
        err_out,
    )
}

#[allow(clippy::too_many_arguments)]
fn refresh_after_edit_with_fallback<W: Write, E: Write>(
    search_query: &str,
    fallback_query: Option<&str>,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
    err_out: &mut E,
) -> Result<(), Box<dyn std::error::Error>> {
    if let State::Searched { cid, .. } = state {
        *cid = None;
    }
    let (order, seed) = (state.order().to_vec(), state.seed());
    let opts = SearchOptions {
        n: Some(INTERACTIVE_PAGE_SIZE),
        offset: Some(0),
        cid: None,
        cache: true,
        order: order.clone(),
        seed,
        short: false,
        strict_external: false,
        attach_external: false,
    };
    let search_res = {
        let mut sink = ColorWarningSink {
            writer: &mut *err_out,
        };
        search(store, registry, search_query, opts, &mut sink).map_err(
            |e| -> Box<dyn std::error::Error> {
                e.reallocate_into_boxed_dyn_error_without_backtrace()
            },
        )
    };
    let resp = match search_res {
        Ok(resp) => resp,
        Err(e) => {
            report_refresh_error(&*e, state, output, err_out)?;
            return Ok(());
        }
    };
    let render_res = if let Some(fb) =
        fallback_query.filter(|_| resp.results.is_empty())
    {
        execute_search_and_render(
            fb, 0, None, order, seed, state, store, registry, output, err_out,
        )
    } else {
        render_search_response(
            search_query,
            0,
            order,
            seed,
            resp,
            state,
            store,
            registry,
            output,
        )
    };
    if let Err(e) = render_res {
        report_refresh_error(&*e, state, output, err_out)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_page_or_guide_reorder<W: Write, E: Write>(
    query: &str,
    page_start: usize,
    cid: Option<String>,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
    err_out: &mut E,
) -> Result<(), Box<dyn std::error::Error>> {
    let (order, seed) = (state.order().to_vec(), state.seed());
    match execute_search_and_render(
        query, page_start, cid, order, seed, state, store, registry, output,
        err_out,
    ) {
        Err(e) if e.downcast_ref::<OrderKeyNotApplicable>().is_some() => {
            writeln!(err_out, "Error: {e}")?;
            writeln!(err_out, "{REORDER_GUIDE}")?;
            print_menu(output, state)?;
            Ok(())
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_search_response<W: Write>(
    query: &str,
    page_start: usize,
    order: Vec<Order>,
    seed: Seed,
    resp: SearchResponse,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
) -> Result<(), Box<dyn std::error::Error>> {
    if page_start > 0 && resp.results.is_empty() {
        writeln!(output, "No more items.")?;
        if let State::Searched {
            has_more,
            next_col_offset,
            ..
        } = state
        {
            *has_more = false;
            *next_col_offset = None;
        }
        print_menu(output, state)?;
        return Ok(());
    }
    let shape = match state {
        State::Searched {
            query: q, shape, ..
        } if q == query => shape.clone(),
        _ => crate::search::result_shape(store, registry, query)?,
    };
    let (order, carried_seed) = if shape.applies_order {
        let carried_seed = match (seed, resp.seed) {
            (Seed::Default, _) | (_, None) => seed,
            (_, Some(v)) => Seed::Value(v),
        };
        (order, carried_seed)
    } else {
        (Vec::new(), Seed::Default)
    };
    state.to_searched_at_page(
        query.to_string(),
        shape,
        resp.cid.clone(),
        order,
        carried_seed,
        page_start,
        resp.results.len(),
        resp.total_count,
        resp.has_more,
    );
    render_response(resp, state, store, registry, output)
}

#[allow(clippy::too_many_arguments)]
fn execute_search_and_render<W: Write, E: Write>(
    query: &str,
    page_start: usize,
    cid: Option<String>,
    order: Vec<Order>,
    seed: Seed,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    output: &mut W,
    err_out: &mut E,
) -> Result<(), Box<dyn std::error::Error>> {
    let opts = SearchOptions {
        n: Some(INTERACTIVE_PAGE_SIZE),
        offset: Some(page_start),
        cid: cid.clone(),
        cache: true,
        order: order.clone(),
        seed,
        short: false,
        strict_external: false,
        attach_external: false,
    };
    let mut sink = ColorWarningSink { writer: err_out };
    let resp = search(store, registry, query, opts, &mut sink).map_err(
        |e| -> Box<dyn std::error::Error> {
            e.reallocate_into_boxed_dyn_error_without_backtrace()
        },
    )?;
    render_search_response(
        query, page_start, order, seed, resp, state, store, registry, output,
    )
}

pub fn dispatch_command<R: BufRead, W: Write, E: Write>(
    cmd: Command,
    state: &mut State,
    store: &Store,
    registry: &TagRegistry,
    _config: &Config,
    write_options: WriteOptions,
    last_indexed_path: &mut String,
    input: &mut R,
    output: &mut W,
    err_out: &mut E,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut sink = ColorWarningSink {
        writer: &mut *err_out,
    };
    match cmd {
        Command::Search(q) => {
            execute_search_and_render(
                &q,
                0,
                None,
                Vec::new(),
                Seed::Default,
                state,
                store,
                registry,
                output,
                err_out,
            )?;
        }
        Command::Tag {
            search_query,
            edit_query,
        } => {
            let edit_opt = if edit_query.is_empty() {
                None
            } else {
                Some(edit_query.as_str())
            };
            let resp = match edit_with_io(
                store,
                registry,
                EditOp::Tag {
                    search_query: &search_query,
                    edit_query: edit_opt,
                },
                write_options,
                &mut sink,
                input,
                output,
            ) {
                Ok(r) => r,
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(is_prompt_cancelled) =>
                {
                    writeln!(output, "Cancelled.")?;
                    print_menu(output, state)?;
                    return Ok(true);
                }
                Err(e) => {
                    writeln!(err_out, "Error: {e}")?;
                    state.clear();
                    print_menu(output, state)?;
                    return Ok(true);
                }
            };
            writeln!(output, "{}", format_tag_result(&resp))?;

            if resp.updated > 0 || resp.deleted > 0 || resp.fs_ops > 0 {
                let creates =
                    matches!(NewTarget::parse(&search_query), Ok(Some(_)));
                let edited = if creates || !resp.renumbered.is_empty() {
                    edited_items_query(&resp, output)?
                } else {
                    None
                };
                let query = edited
                    .as_deref()
                    .filter(|_| creates)
                    .unwrap_or(&search_query);
                refresh_after_edit_with_fallback(
                    query,
                    edited.as_deref(),
                    state,
                    store,
                    registry,
                    output,
                    err_out,
                )?;
            }
        }
        Command::Untag {
            search_query,
            edit_query,
        } => {
            let resp = match edit_with_io(
                store,
                registry,
                EditOp::Untag {
                    search_query: &search_query,
                    tag_query: edit_query.as_str(),
                    tag_condition: None,
                },
                write_options,
                &mut sink,
                input,
                output,
            ) {
                Ok(r) => r,
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(is_prompt_cancelled) =>
                {
                    writeln!(output, "Cancelled.")?;
                    print_menu(output, state)?;
                    return Ok(true);
                }
                Err(e) => {
                    writeln!(err_out, "Error: {e}")?;
                    state.clear();
                    print_menu(output, state)?;
                    return Ok(true);
                }
            };
            writeln!(output, "{}", format_untag_result(&resp))?;

            let fallback = housed_refresh_query(&resp.housed_items);
            if resp.updated > 0 || resp.deleted > 0 || resp.fs_ops > 0 {
                refresh_after_edit_with_fallback(
                    &search_query,
                    fallback.as_deref(),
                    state,
                    store,
                    registry,
                    output,
                    err_out,
                )?;
            }
        }
        Command::Replace { old, new } => {
            let resp = match edit_with_io(
                store,
                registry,
                EditOp::Replace {
                    old: &old,
                    new: &new,
                },
                write_options,
                &mut sink,
                input,
                output,
            ) {
                Ok(r) => r,
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(is_prompt_cancelled) =>
                {
                    writeln!(output, "Cancelled.")?;
                    print_menu(output, state)?;
                    return Ok(true);
                }
                Err(e) => {
                    writeln!(err_out, "Error: {e}")?;
                    state.clear();
                    print_menu(output, state)?;
                    return Ok(true);
                }
            };
            writeln!(output, "{}", format_replace_result(&resp))?;
            if resp.updated > 0 || resp.deleted > 0 || resp.fs_ops > 0 {
                let edited = if resp.renumbered.is_empty() {
                    None
                } else {
                    edited_items_query(&resp, output)?
                };
                let query = refresh_query(&old, &new, registry);
                refresh_after_edit_with_fallback(
                    &query,
                    edited.as_deref(),
                    state,
                    store,
                    registry,
                    output,
                    err_out,
                )?;
            }
        }
        Command::Decal {
            from,
            type_query,
            to,
        } => {
            let resp = match edit_with_io(
                store,
                registry,
                EditOp::Decal {
                    from: &from,
                    type_query: &type_query,
                    to: &to,
                },
                write_options,
                &mut sink,
                input,
                output,
            ) {
                Ok(r) => r,
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(is_prompt_cancelled) =>
                {
                    writeln!(output, "Cancelled.")?;
                    print_menu(output, state)?;
                    return Ok(true);
                }
                Err(e) => {
                    writeln!(err_out, "Error: {e}")?;
                    state.clear();
                    print_menu(output, state)?;
                    return Ok(true);
                }
            };
            writeln!(output, "{}", format_tag_result(&resp))?;
            if let Some(query) = edited_items_query(&resp, output)? {
                refresh_after_edit(
                    &query, state, store, registry, output, err_out,
                )?;
            }
        }
        Command::Next => {
            let (query, cid, offset) = match state {
                State::Searched {
                    query, cid, offset, ..
                } => (query.clone(), cid.clone(), *offset),
                _ => return Ok(true),
            };
            render_page_or_guide_reorder(
                &query, offset, cid, state, store, registry, output, err_out,
            )?;
        }
        Command::Prev => {
            let (query, cid, page_start) = match state {
                State::Searched {
                    query,
                    cid,
                    page_start,
                    ..
                } => (query.clone(), cid.clone(), *page_start),
                _ => return Ok(true),
            };
            if page_start == 0 {
                writeln!(output, "Already at first page.")?;
                print_menu(output, state)?;
            } else {
                let prev_offset =
                    page_start.saturating_sub(INTERACTIVE_PAGE_SIZE);
                render_page_or_guide_reorder(
                    &query,
                    prev_offset,
                    cid,
                    state,
                    store,
                    registry,
                    output,
                    err_out,
                )?;
            }
        }
        Command::Order(order) => {
            let (query, cid) = match state {
                State::Searched {
                    query, cid, shape, ..
                } if shape.applies_order => (query.clone(), cid.clone()),
                State::Searched { .. } => {
                    print_menu(output, state)?;
                    return Ok(true);
                }
                _ => return Ok(true),
            };
            let seed = if order.iter().any(Order::is_random) {
                Seed::Rand
            } else {
                Seed::Default
            };
            if let Err(e) = execute_search_and_render(
                &query, 0, cid, order, seed, state, store, registry, output,
                err_out,
            ) {
                writeln!(err_out, "Error: {e}")?;
                print_menu(output, state)?;
            }
        }
        Command::NextCols => {
            let next_opt = match state {
                State::Searched {
                    next_col_offset, ..
                } => *next_col_offset,
                _ => None,
            };
            if let Some(next) = next_opt {
                state.push_col_offset(next);
                redraw_page(state, store, registry, output)?;
            } else {
                writeln!(output, "No more columns.")?;
                print_menu(output, state)?;
            }
        }
        Command::PrevCols => {
            if state.can_prev_cols() {
                state.pop_col_offset();
                redraw_page(state, store, registry, output)?;
            } else {
                writeln!(output, "Already at first columns.")?;
                print_menu(output, state)?;
            }
        }
        Command::Index(paths) => {
            let expanded_paths: Vec<std::path::PathBuf> = paths
                .iter()
                .map(|p| {
                    let s = p.to_string_lossy();
                    if s == "~" {
                        dirs::home_dir().unwrap_or_else(|| p.clone())
                    } else if let Some(rest) = s.strip_prefix("~/") {
                        dirs::home_dir()
                            .map(|h| h.join(rest))
                            .unwrap_or_else(|| p.clone())
                    } else {
                        p.clone()
                    }
                })
                .collect();
            let path_refs: Vec<&std::path::Path> =
                expanded_paths.iter().map(|p| p.as_path()).collect();
            let is_interactive = std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal();
            let view = MultiStageProgressView::for_stdout(is_interactive);
            let indexer = Indexer::new(store, registry);
            let summary = indexer.run_with_summary(
                &path_refs,
                Some(&|p| view.handle_progress(p)),
                false,
            )?;
            view.finish();
            writeln!(output, "Indexed {} files.", summary.indexed)?;
            if summary.inherited_by_path > 0 {
                writeln!(
                    output,
                    "Notice: {} item(s) inherited by matching path.",
                    summary.inherited_by_path
                )?;
            }
            if summary.removed_tagged > 0 {
                writeln!(
                    output,
                    "Notice: {} tagged item(s) moved to removed_files.",
                    summary.removed_tagged
                )?;
            }
            if let Some(first) = paths.first() {
                *last_indexed_path = first.to_string_lossy().to_string();
            }
        }
        Command::ClearIndex { all, target } => {
            let should_prompt =
                write_options.confirm != crate::config::ConfirmMode::Never;
            let home = store.home_dir();
            let clear_plan = if all {
                let resolved = crate::itemfile::resolve_clear_all_for_home(
                    &home,
                    target.as_deref(),
                )?;
                let plan = crate::itemfile::inspect_clear_all(&home, resolved)?;
                let hint_hash = plan
                    .delete_db
                    .then_some(plan.current_db_hash.as_deref())
                    .flatten();
                crate::itemfile::warn_absent_villas_for_clear(
                    &plan.absent_villas,
                    hint_hash,
                    &mut sink,
                );
                Some(plan)
            } else {
                None
            };
            let proceed = if should_prompt {
                let prompt_msg = if let Some(ref plan) = clear_plan {
                    let hint_hash = plan
                        .delete_db
                        .then_some(plan.current_db_hash.as_deref())
                        .flatten();
                    let warn = crate::itemfile::format_clear_all_warning(
                        plan.itemfile_count,
                        &plan.absent_villas,
                        hint_hash,
                    );
                    let base_q = if plan.delete_db {
                        "Clear entire database including user tags?"
                    } else {
                        "Delete selected villa generation?"
                    };
                    if warn.is_empty() {
                        format!("{base_q} [y/N]: ")
                    } else {
                        format!("{base_q} {warn} [y/N]: ")
                    }
                } else {
                    "Clear indexed files? [y/N]: ".to_string()
                };
                write!(output, "{prompt_msg}")?;
                output.flush()?;
                let mut line = String::new();
                match input.read_line(&mut line) {
                    Ok(_) => {
                        let ans = line.trim().to_lowercase();
                        ans == "y" || ans == "yes"
                    }
                    Err(e) if is_prompt_cancelled(&e) => false,
                    Err(e) => return Err(e.into()),
                }
            } else {
                true
            };
            if proceed {
                if let Some(plan) = clear_plan {
                    crate::itemfile::execute_clear_all_itemfiles(&plan)?;
                    if plan.delete_db {
                        store.clear()?;
                        Indexer::new(store, registry).initialize_tables()?;
                        writeln!(output, "Database cleared successfully.")?;
                    } else {
                        writeln!(
                            output,
                            "Villa generation cleared successfully."
                        )?;
                    }
                } else {
                    store.clear_index()?;
                    Indexer::new(store, registry).initialize_tables()?;
                    writeln!(output, "File indexes cleared successfully.")?;
                }
            } else {
                writeln!(output, "Cancelled.")?;
            }
            print_menu(output, state)?;
        }
        Command::Help => {
            print_help(output)?;
            print_menu(output, state)?;
        }
        Command::Menu => {
            print_menu(output, state)?;
        }
        Command::Quit => {
            if matches!(*state, State::Searched { .. }) {
                state.clear();
                writeln!(output)?;
                print_menu(output, state)?;
                return Ok(true);
            }
            return Ok(false);
        }
    }
    Ok(true)
}

const HELP_TEXT: &str = "\
TTFM Interactive Mode Help

Commands:
  s <query>                 \x1b[2m# Search with TTQL query\x1b[0m          p \x1b[2m# Previous page of search results\x1b[0m
  t \"<search_query>\" <edit> \x1b[2m# Add or update tags (empty store)\x1b[0m n \x1b[2m# Next page of search results\x1b[0m
  u \"<search_query>\" <tag>  \x1b[2m# Remove tags from matched items\x1b[0m  < \x1b[2m# Show left columns (horizontal scroll)\x1b[0m
  r \"<old>\" <new>           \x1b[2m# Replace the last tag of <old>\x1b[0m
  d \"<from>\" \"<types>\" <to> \x1b[2m# Copy tags of <from> to <to> (or new::)\x1b[0m
  i <paths>...              \x1b[2m# Index directories (Init only)\x1b[0m   > \x1b[2m# Show right columns (horizontal scroll)\x1b[0m
  clear [all [<id> | *]]     \x1b[2m# Clear file index or database\x1b[0m    h \x1b[2m# Show this help\x1b[0m / m \x1b[2m# Show menu\x1b[0m
  q                         \x1b[2m# Clear search context / Quit\x1b[0m
  o <order>                 \x1b[2m# Sort: <type>: [::desc], random\x1b[0m

Syntax & Examples:
Basic Tags (type:label):                                              Show types/labels/tags definitions & Storing:
  s extension:rs \x1b[2m# Search items by tag\x1b[0m                                  s extension: \x1b[2m# List distinct labels of type\x1b[0m
  t \"extension:rs\" project:alpha \x1b[2m# Add tag to matched items\x1b[0m             s label: \x1b[2m# List all labels across indexed items\x1b[0m
  u \"extension:rs\" status:draft \x1b[2m# Remove tag from matched items\x1b[0m         s type:* \x1b[2m# List all type definitions\x1b[0m
  r \"project:A\" project:B \x1b[2m# Replace a tag on matched items\x1b[0m
                                                                        s type: \x1b[2m# List distinct types across indexed items\x1b[0m
Set Operations (&, |, -):                                               s tag: \x1b[2m# List all tags across indexed items\x1b[0m
  s extension:rs & project:ttfm \x1b[2m# Intersection (AND)\x1b[0m                    u \"extension:rs\" project: \x1b[2m# Remove all tags of type\x1b[0m
  s extension:rs | extension:ts \x1b[2m# Union (OR)\x1b[0m                            t \"extension:rs\" \"\" \x1b[2m# Store volatile search results\x1b[0m
  s extension:rs - status:draft \x1b[2m# Difference (DIFF / EXCLUDE)\x1b[0m
  t \"extension:rs & size:>1MB\" project:large \x1b[2m# Tag filtered set\x1b[0m       Aggregations (count, sum, avg, ...):
                                                                        s count() \x1b[2m# Total count of matched items\x1b[0m
Glob Patterns & Captures (*, {n}):                                      s sum(size:) \x1b[2m# Sum of numeric projection\x1b[0m
  s filename:*.rs \x1b[2m# Wildcard pattern search\x1b[0m                             s count(extension:) \x1b[2m# Count distinct labels of type\x1b[0m
  t \"filename:*_draft.txt\" filename:{1}.txt \x1b[2m# Rename files\x1b[0m
  t \"name:*.old\" name:{1} \x1b[2m# Rename item display name\x1b[0m                  Nesting (&:):
  t \"path:*.md\" path:/new/dir/{1} \x1b[2m# Move files to new directory\x1b[0m         s project: &: extension: \x1b[2m# Multi-key compound grouping\x1b[0m
                                                                        s path:^/mnt/*/: &: extension: \x1b[2m# Pattern grouping\x1b[0m
Comparisons & Ranges:
  s size:>100MB \x1b[2m# Stuck label comparison\x1b[0m                              Nesting with Aggregation (Combined):
  s 10MB :< size: :< 1GB \x1b[2m# Chained range comparison\x1b[0m                     s parentdir: &: count() \x1b[2m# Group and aggregate\x1b[0m
  s mtime:today \x1b[2m# Relative date search\x1b[0m                                  s path:^/mnt/*/: &: sum(size:) \x1b[2m# Pattern group with sum\x1b[0m
  t \"size:>1GB\" tag:huge \x1b[2m# Tag comparison match\x1b[0m                         s parentdir: &: count() :> 10 \x1b[2m# Filter groups\x1b[0m
                                                                        t \"parentdir: &: count() :> 10\" status:busy \x1b[2m# Tag groups\x1b[0m
Eval (q()):                                                           Ordering (o):
  s q(milestone:m1) & extension:rs \x1b[2m# Expand definition tags\x1b[0m             o size: ::desc \x1b[2m# Sort by a type, descending\x1b[0m
  t \"q(milestone:m1)\" status:ready \x1b[2m# Tag from definition\x1b[0m                o extension:, size: ::desc \x1b[2m# Multiple keys (asc by default)\x1b[0m
                                                                        o random \x1b[2m# Random order with a new seed\x1b[0m
                                                                        o default \x1b[2m# Back to the default order\x1b[0m

Key bindings:
  Tab                 Show / cycle completion candidates (dynamic paging)
  Shift+Tab / BackTab Cycle completion candidates backward
  Enter               Submit command line (or accept ghost text if tracing)
  Esc                 Cancel completion (keep line) / clear line / return
  Right / Ctrl+F      Accept ghost text
";

pub fn print_help<W: Write>(out: &mut W) -> std::io::Result<()> {
    if console::colors_enabled() {
        write!(out, "{HELP_TEXT}")
    } else {
        write!(out, "{}", console::strip_ansi_codes(HELP_TEXT))
    }
}

pub fn print_menu<W: Write>(out: &mut W, state: &State) -> std::io::Result<()> {
    match state {
        State::Init => {
            writeln!(out, "Welcome to ttfm interactive mode\n")?;
            writeln!(out, "Commands:")?;
            writeln!(out, "  s : Search")?;
            writeln!(out, "  i : Index directories")?;
            writeln!(out, "  h : Help")?;
            writeln!(out, "  m : Show menu")?;
            writeln!(out, "  q : Quit")?;
            writeln!(
                out,
                "  clear : Clear indexed files (or `clear all [<id> | *]`)"
            )?;
        }
        State::Searched {
            shape,
            page_start,
            has_more,
            next_col_offset,
            col_offsets,
            ..
        } => {
            let mut items = vec![
                "s \x1b[2msearch\x1b[0m".to_string(),
                "t \x1b[2mtag\x1b[0m".to_string(),
                "u \x1b[2muntag\x1b[0m".to_string(),
                "r \x1b[2mreplace\x1b[0m".to_string(),
                "d \x1b[2mdecal\x1b[0m".to_string(),
            ];
            if shape.applies_order {
                items.push("o \x1b[2morder\x1b[0m".to_string());
            }
            if *page_start > 0 {
                items.push("p \x1b[2mprev\x1b[0m".to_string());
            }
            if *has_more {
                items.push("n \x1b[2mnext\x1b[0m".to_string());
            }
            if col_offsets.len() > 1 {
                items.push("< \x1b[2mshow left\x1b[0m".to_string());
            }
            if next_col_offset.is_some() {
                items.push("> \x1b[2mshow right\x1b[0m".to_string());
            }
            items.push("h \x1b[2mhelp\x1b[0m".to_string());
            items.push("q \x1b[2mquit to main menu\x1b[0m".to_string());
            writeln!(out, "{}", items.join(" | "))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn searched_state() -> State {
        let mut state = State::new();
        state.to_searched(
            "foo".to_string(),
            crate::search::ResultShape::ITEMS,
            None,
            0,
            Some(10),
            false,
        );
        state
    }

    #[test]
    fn d_takes_two_quoted_arguments_and_the_rest() {
        assert_eq!(
            parse_command(
                "d \"tag:\\\"a:b\\\"\" \"*: - path:\" new:::/to/{1}",
                true
            ),
            Ok(Command::Decal {
                from: "tag:\"a:b\"".into(),
                type_query: "*: - path:".into(),
                to: "new:::/to/{1}".into()
            })
        );
        assert_eq!(
            parse_command("d \"a:b\" *: new::", true),
            Err(CommandParseError::QuoteRequired("d".into()))
        );
        assert_eq!(
            parse_command("d \"a:b\" \"*:\"", true),
            Err(CommandParseError::MissingArgument("to".into()))
        );
        assert_eq!(
            parse_command("d \"a:b\" \"*:\" new::", false),
            Err(CommandParseError::DisabledInInit('d'))
        );
    }

    #[test]
    fn r_parses_quoted_old_and_new() {
        assert_eq!(
            parse_command("r \"project:A & status:wip\" \"status:done\"", true)
                .unwrap(),
            Command::Replace {
                old: "project:A & status:wip".into(),
                new: "status:done".into(),
            }
        );
        assert_eq!(
            parse_command("r \"project:A\" status:A", false),
            Err(CommandParseError::DisabledInInit('r'))
        );
        assert_eq!(
            parse_command("r project:A status:A", true),
            Err(CommandParseError::QuoteRequired("r".into()))
        );
        assert_eq!(
            parse_command("r \"project:A\" \"\"", true),
            Err(CommandParseError::MissingArgument("new".into()))
        );
    }

    #[test]
    fn searched_menu_lists_r() {
        let mut out = Vec::new();
        print_menu(&mut out, &searched_state()).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("r \x1b[2mreplace\x1b[0m"));
    }

    #[test]
    fn test_parse_quotes_with_internal_quotes_and_requirements() {
        assert!(matches!(
            parse_command("t", false),
            Err(CommandParseError::DisabledInInit('t'))
        ));
        assert!(matches!(
            parse_command("t unquoted a:b", true),
            Err(CommandParseError::QuoteRequired(_))
        ));
        assert!(matches!(
            parse_command("t \"q & a\"", true),
            Err(CommandParseError::MissingArgument(_))
        ));
        assert!(matches!(
            parse_command("t \"\" project:alpha", true),
            Err(CommandParseError::MissingArgument(_))
        ));
        assert!(matches!(
            parse_command("t \"   \" project:alpha", true),
            Err(CommandParseError::MissingArgument(_))
        ));
        assert!(matches!(
            parse_command("s \"\"", true),
            Err(CommandParseError::MissingArgument(_))
        ));
        assert!(matches!(
            parse_command("u \"project:a\" \"\"", true),
            Err(CommandParseError::MissingArgument(_))
        ));
        assert!(matches!(
            parse_command("u \"project:a\" \"   \"", true),
            Err(CommandParseError::MissingArgument(_))
        ));

        let cmd = parse_command(
            "t \"extension:rs & filename:\\\"a b\\\"\" project:core",
            true,
        )
        .unwrap();
        assert_eq!(
            cmd,
            Command::Tag {
                search_query: "extension:rs & filename:\"a b\"".to_string(),
                edit_query: "project:core".to_string(),
            }
        );

        let cmd_single_quoted =
            parse_command("t \"extension:rs\" \"project:alpha\"", true)
                .unwrap();
        assert_eq!(
            cmd_single_quoted,
            Command::Tag {
                search_query: "extension:rs".to_string(),
                edit_query: "project:alpha".to_string(),
            }
        );

        let cmd_quoted_multi = parse_command(
            "t \"extension:rs\" \"project:alpha status:done\"",
            true,
        )
        .unwrap();
        assert_eq!(
            cmd_quoted_multi,
            Command::Tag {
                search_query: "extension:rs".to_string(),
                edit_query: "project:alpha status:done".to_string(),
            }
        );

        let cmd_empty = parse_command("t \"extension:rs\" \"\"", true).unwrap();
        assert_eq!(
            cmd_empty,
            Command::Tag {
                search_query: "extension:rs".to_string(),
                edit_query: "".to_string(),
            }
        );

        assert!(matches!(
            parse_command("u \"extension:rs\" \"\"", true),
            Err(CommandParseError::MissingArgument(_))
        ));

        assert!(matches!(
            parse_command("c", true),
            Err(CommandParseError::UnknownCommand(_))
        ));

        assert!(matches!(
            parse_command("i", false),
            Err(CommandParseError::MissingArgument(_))
        ));
        let cmd_i =
            parse_command("i \"dir with space\" another/path", false).unwrap();
        assert_eq!(
            cmd_i,
            Command::Index(vec![
                PathBuf::from("dir with space"),
                PathBuf::from("another/path")
            ])
        );
    }

    #[test]
    fn test_dispatch_menu() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        let config = Config::default();
        let write_opts = WriteOptions::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        let mut input = std::io::Cursor::new(b"");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let cont = dispatch_command(
            Command::Menu,
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(cont);
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Commands:"));
    }

    #[test]
    fn test_dispatch_quit_returns_false() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        let config = Config::default();
        let write_opts = WriteOptions::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        let mut input = std::io::Cursor::new(b"");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let cont = dispatch_command(
            Command::Quit,
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(!cont);
    }

    #[test]
    fn test_dispatch_tag_borrowing() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        let config = Config::default();
        let write_opts = WriteOptions::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        let mut input = std::io::Cursor::new(b"n\n");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let _ = dispatch_command(
            Command::Tag {
                search_query: "nonexistent".to_string(),
                edit_query: "tag:foo".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        );
    }

    #[test]
    fn test_dispatch_search_updates_state() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        let config = Config::default();
        let write_opts = WriteOptions::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        let mut input = std::io::Cursor::new(b"");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let cont = dispatch_command(
            Command::Search("*:*".to_string()),
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(cont);
        assert!(matches!(state, State::Searched { .. }));
        assert_eq!(state.last_query(), Some("*:*"));
    }

    #[test]
    fn test_dispatch_tag_and_untag_refreshes_with_edit_search_query() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();

        let file_path = dir.path().join("test_sample.txt");
        std::fs::write(&file_path, "sample content").unwrap();
        Indexer::new(&store, &registry)
            .run_single(dir.path(), None, false)
            .unwrap();

        let config = Config::default();
        let mut write_opts = WriteOptions::default();
        write_opts.confirm = crate::config::ConfirmMode::Never;
        let mut path = ".".to_string();
        let mut state = State::new();

        // 1. Initial search
        let mut out1 = Vec::new();
        let mut err1 = Vec::new();
        dispatch_command(
            Command::Search("extension:txt".to_string()),
            &mut state,
            &store,
            &registry,
            &config,
            write_opts.clone(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out1,
            &mut err1,
        )
        .unwrap();
        assert_eq!(state.last_query(), Some("extension:txt"));

        // 2. Tag with a different search_query
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        dispatch_command(
            Command::Tag {
                search_query: "extension:txt & size:>0".to_string(),
                edit_query: "project:alpha".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts.clone(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out2,
            &mut err2,
        )
        .unwrap();
        // After tag execution, state query must be the tag command's search_query
        assert_eq!(state.last_query(), Some("extension:txt & size:>0"));

        // 3. Untag with another search_query
        let mut out3 = Vec::new();
        let mut err3 = Vec::new();
        dispatch_command(
            Command::Untag {
                search_query: "project:alpha".to_string(),
                edit_query: "project:alpha".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out3,
            &mut err3,
        )
        .unwrap();
        // After untag execution, state query must be the untag command's search_query
        assert_eq!(state.last_query(), Some("project:alpha"));
    }

    #[test]
    fn test_parse_clear_command() {
        assert_eq!(
            parse_command("clear", false).unwrap(),
            Command::ClearIndex {
                all: false,
                target: None,
            }
        );
        assert_eq!(
            parse_command("clear all", false).unwrap(),
            Command::ClearIndex {
                all: true,
                target: None,
            }
        );
        assert_eq!(
            parse_command("clear --all", false).unwrap(),
            Command::ClearIndex {
                all: true,
                target: None,
            }
        );
        assert_eq!(
            parse_command("clear all db_12345678", false).unwrap(),
            Command::ClearIndex {
                all: true,
                target: Some("db_12345678".to_string()),
            }
        );
        assert_eq!(
            parse_command("clear all '*'", false).unwrap(),
            Command::ClearIndex {
                all: true,
                target: Some("*".to_string()),
            }
        );
        assert!(parse_command("clear db_12345678", false).is_err());
        assert!(matches!(
            parse_command("clear", true),
            Err(CommandParseError::DisabledInSearched(ref s)) if s == "clear"
        ));
    }

    #[test]
    fn test_dispatch_clear_index_prompt() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        let config = Config::default();
        let write_opts = WriteOptions::interactive();
        let mut path = ".".to_string();
        let mut state = State::new();
        let mut input_cancel = std::io::Cursor::new(b"n\n");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let cont = dispatch_command(
            Command::ClearIndex {
                all: false,
                target: None,
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts.clone(),
            &mut path,
            &mut input_cancel,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(cont);
        let out_str = String::from_utf8(output).unwrap();
        assert!(out_str.contains("Cancelled."));

        let mut input_yes = std::io::Cursor::new(b"y\n");
        let mut output_yes = Vec::new();
        let cont = dispatch_command(
            Command::ClearIndex {
                all: false,
                target: None,
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input_yes,
            &mut output_yes,
            &mut err_out,
        )
        .unwrap();
        assert!(cont);
        let out_yes_str = String::from_utf8(output_yes).unwrap();
        assert!(out_yes_str.contains("File indexes cleared successfully."));
    }

    #[test]
    fn test_parse_prev_and_help() {
        assert!(matches!(
            parse_command("p", false),
            Err(CommandParseError::DisabledInInit('p'))
        ));
        assert_eq!(parse_command("p", true).unwrap(), Command::Prev);
        assert_eq!(parse_command("prev", true).unwrap(), Command::Prev);
        assert_eq!(parse_command("h", false).unwrap(), Command::Help);
        assert_eq!(parse_command("help", true).unwrap(), Command::Help);
    }

    #[test]
    fn test_print_menu_init_and_searched() {
        let mut out = Vec::new();
        let state = State::new();
        print_menu(&mut out, &state).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("Welcome to ttfm interactive mode"));
        assert!(!s.contains("Examples:"));
        assert!(s.contains("h : Help"));
        let q_pos = s.find("q : Quit").unwrap();
        let clear_pos = s.find("clear : Clear indexed files").unwrap();
        assert!(q_pos < clear_pos);

        let mut out_searched = Vec::new();
        let mut searched_state = State::new();
        searched_state.to_searched(
            "foo".to_string(),
            crate::search::ResultShape::ITEMS,
            None,
            0,
            Some(10),
            false,
        );
        print_menu(&mut out_searched, &searched_state).unwrap();
        let s_searched = String::from_utf8(out_searched).unwrap();
        assert!(!s_searched.contains("Examples:"));
        assert!(s_searched.contains(
            "s \x1b[2msearch\x1b[0m | t \x1b[2mtag\x1b[0m | u \x1b[2muntag\x1b[0m"
        ));
    }

    #[test]
    fn test_print_menu_searched_dynamic_hints() {
        let mut out_first = Vec::new();
        let mut st_first = State::new();
        st_first.to_searched_at_page(
            "foo".to_string(),
            crate::search::ResultShape::ITEMS,
            None,
            Vec::new(),
            Seed::Default,
            0,
            20,
            None,
            true,
        );
        st_first.set_next_col_offset(Some(3));
        print_menu(&mut out_first, &st_first).unwrap();
        let s_first = String::from_utf8(out_first).unwrap();
        assert!(s_first.contains("n \x1b[2mnext\x1b[0m"));
        assert!(!s_first.contains("p \x1b[2mprev\x1b[0m"));
        assert!(s_first.contains("> \x1b[2mshow right\x1b[0m"));
        assert!(!s_first.contains("< \x1b[2mshow left\x1b[0m"));

        let mut out_second = Vec::new();
        let mut st_second = State::new();
        st_second.to_searched_at_page(
            "foo".to_string(),
            crate::search::ResultShape::ITEMS,
            None,
            Vec::new(),
            Seed::Default,
            20,
            10,
            None,
            false,
        );
        st_second.push_col_offset(3);
        print_menu(&mut out_second, &st_second).unwrap();
        let s_second = String::from_utf8(out_second).unwrap();
        assert!(!s_second.contains("n \x1b[2mnext\x1b[0m"));
        assert!(s_second.contains("p \x1b[2mprev\x1b[0m"));
        assert!(!s_second.contains("> \x1b[2mshow right\x1b[0m"));
        assert!(s_second.contains("< \x1b[2mshow left\x1b[0m"));
    }

    #[test]
    fn test_dispatch_quit_hierarchical() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        let config = Config::default();
        let write_opts = WriteOptions::default();
        let mut path = ".".to_string();
        let mut input = std::io::Cursor::new(b"");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let mut searched_state = State::new();
        searched_state.to_searched(
            "foo".to_string(),
            crate::search::ResultShape::ITEMS,
            Some("cid".to_string()),
            0,
            Some(10),
            false,
        );

        let cont = dispatch_command(
            Command::Quit,
            &mut searched_state,
            &store,
            &registry,
            &config,
            write_opts.clone(),
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(cont);
        assert!(matches!(searched_state, State::Init));
        let out_str = String::from_utf8(output.clone()).unwrap();
        assert!(
            out_str.starts_with("\nWelcome to ttfm interactive mode"),
            "Expected output to start with a newline to separate from previous prompt, got: {:?}",
            out_str
        );

        let cont_init = dispatch_command(
            Command::Quit,
            &mut searched_state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(!cont_init);
    }

    #[test]
    fn test_parse_search_command_quote_stripping() {
        assert_eq!(
            parse_command("s \"extension:rs\"", false).unwrap(),
            Command::Search("extension:rs".to_string())
        );
        assert_eq!(
            parse_command("s \"a:1\" | \"b:2\"", false).unwrap(),
            Command::Search("\"a:1\" | \"b:2\"".to_string())
        );
    }

    #[test]
    fn test_dispatch_clear_index_confirm_never() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        let config = Config::default();
        let mut write_opts = WriteOptions::default();
        write_opts.confirm = crate::config::ConfirmMode::Never;
        let mut path = ".".to_string();
        let mut state = State::new();
        let mut input = std::io::Cursor::new(b"");
        let mut output = Vec::new();
        let mut err_out = Vec::new();

        let cont = dispatch_command(
            Command::ClearIndex {
                all: false,
                target: None,
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut input,
            &mut output,
            &mut err_out,
        )
        .unwrap();
        assert!(cont);
        let out_str = String::from_utf8(output).unwrap();
        assert!(out_str.contains("File indexes cleared successfully."));
        assert!(!out_str.contains("[y/N]"));
    }

    #[test]
    fn test_parse_and_dispatch_column_paging() {
        assert!(matches!(
            parse_command(">", false),
            Err(CommandParseError::DisabledInInit('>'))
        ));
        assert!(matches!(
            parse_command("<", false),
            Err(CommandParseError::DisabledInInit('<'))
        ));
        assert_eq!(parse_command(">", true).unwrap(), Command::NextCols);
        assert_eq!(parse_command("<", true).unwrap(), Command::PrevCols);

        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        let config = Config::default();
        let write_opts = WriteOptions::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        state.to_searched(
            "dummy".to_string(),
            crate::search::ResultShape::ITEMS,
            None,
            0,
            Some(0),
            false,
        );

        // next_col_offset is None initially
        let mut out_next = Vec::new();
        let mut err_next = Vec::new();
        dispatch_command(
            Command::NextCols,
            &mut state,
            &store,
            &registry,
            &config,
            write_opts.clone(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out_next,
            &mut err_next,
        )
        .unwrap();
        let s_next = String::from_utf8(out_next).unwrap();
        assert!(s_next.contains("No more columns."));

        // cannot prev cols initially
        let mut out_prev = Vec::new();
        let mut err_prev = Vec::new();
        dispatch_command(
            Command::PrevCols,
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out_prev,
            &mut err_prev,
        )
        .unwrap();
        let s_prev = String::from_utf8(out_prev).unwrap();
        assert!(s_prev.contains("Already at first columns."));
    }

    #[test]
    fn test_execute_search_and_render_no_more_items_prints_menu() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        crate::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        let mut state = State::new();
        state.to_searched_at_page(
            "ext:rs".to_string(),
            crate::search::ResultShape::ITEMS,
            None,
            Vec::new(),
            Seed::Default,
            0,
            5,
            Some(5),
            false,
        );

        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_search_and_render(
            "ext:rs",
            20,
            None,
            Vec::new(),
            Seed::Default,
            &mut state,
            &store,
            &registry,
            &mut out,
            &mut err,
        )
        .unwrap();

        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("No more items."));
        assert!(s.contains("s \x1b[2msearch\x1b[0m"));
    }

    #[test]
    fn test_print_help_output_and_ansi_handling() {
        let mut out = Vec::new();
        print_help(&mut out).unwrap();
        let s = String::from_utf8(out).unwrap();

        assert!(s.contains("TTFM Interactive Mode Help"));
        assert!(s.contains("Commands:"));
        assert!(s.contains("Syntax & Examples:"));
        assert!(s.contains("Basic Tags (type:label):"));
        assert!(s.contains("Set Operations (&, |, -):"));
        assert!(s.contains("Show types/labels/tags definitions & Storing:"));
        assert!(s.contains("# Search with TTQL query"));

        // Verify that raw HELP_TEXT contains dimmed escape codes
        assert!(HELP_TEXT.contains("\x1b[2m"));
        assert!(HELP_TEXT.contains("\x1b[0m"));

        // Verify that each line's visual width is within 140 columns
        for line in HELP_TEXT.lines() {
            let visible_width = console::measure_text_width(line);
            assert!(
                visible_width <= 140,
                "Line exceeds 140 chars width ({}): {:?}",
                visible_width,
                line
            );
        }

        // Verify that strip_ansi_codes completely strips ANSI escapes
        let stripped = console::strip_ansi_codes(HELP_TEXT);
        assert!(!stripped.contains("\x1b["));
    }

    #[test]
    fn help_command_lines_fit_left_column() {
        let stripped = console::strip_ansi_codes(HELP_TEXT);
        let lines: Vec<&str> = stripped.lines().collect();
        let right_col = lines
            .iter()
            .find(|l| l.starts_with("  s <query>"))
            .and_then(|l| l.find("p #"))
            .unwrap();
        for prefix in ["  q ", "  o <order>"] {
            let line = lines.iter().find(|l| l.starts_with(prefix)).unwrap();
            assert!(line.trim_end().len() < right_col, "{line}");
        }
    }

    #[test]
    fn help_shows_order_examples() {
        let stripped = console::strip_ansi_codes(HELP_TEXT);
        let col = |needle: &str| {
            stripped
                .lines()
                .find_map(|l| l.find(needle))
                .unwrap_or_else(|| panic!("{needle}"))
        };
        assert_eq!(col("Ordering (o):"), col("Nesting (&:):"));
        for example in [
            "o size: ::desc #",
            "o extension:, size: ::desc #",
            "o random #",
            "o default #",
        ] {
            assert_eq!(col(example), col("s count() #"), "{example}");
        }
    }

    struct CancelledInput;

    impl std::io::Read for CancelledInput {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other(
                crate::cli::interactive::prompt_input::PromptCancelled,
            ))
        }
    }

    impl BufRead for CancelledInput {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            Err(std::io::Error::other(
                crate::cli::interactive::prompt_input::PromptCancelled,
            ))
        }
        fn consume(&mut self, _: usize) {}
    }

    #[test]
    fn test_dispatch_tag_cancelled_at_confirm_keeps_context() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        let file_path = dir.path().join("test_sample.txt");
        std::fs::write(&file_path, "sample content").unwrap();
        Indexer::new(&store, &registry)
            .run_single(dir.path(), None, false)
            .unwrap();
        let config = Config::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        dispatch_command(
            Command::Search("extension:txt".to_string()),
            &mut state,
            &store,
            &registry,
            &config,
            WriteOptions::interactive(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        let mut output = Vec::new();
        let cont = dispatch_command(
            Command::Tag {
                search_query: "extension:txt".to_string(),
                edit_query: "project:x".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            WriteOptions::interactive(),
            &mut path,
            &mut CancelledInput,
            &mut output,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(cont);
        assert_eq!(state.last_query(), Some("extension:txt"));
        assert!(String::from_utf8(output).unwrap().contains("Cancelled."));
        assert!(crate::search::search_nowarn(
            &store,
            &registry,
            "project:x",
            Default::default()
        )
        .unwrap()
        .results
        .is_empty());
    }

    #[test]
    fn test_dispatch_untag_cancelled_at_confirm_keeps_context() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        let file_path = dir.path().join("test_sample.txt");
        std::fs::write(&file_path, "sample content").unwrap();
        Indexer::new(&store, &registry)
            .run_single(dir.path(), None, false)
            .unwrap();
        let config = Config::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        dispatch_command(
            Command::Tag {
                search_query: "extension:txt".to_string(),
                edit_query: "project:x".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            WriteOptions::noconfirm(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        dispatch_command(
            Command::Search("extension:txt".to_string()),
            &mut state,
            &store,
            &registry,
            &config,
            WriteOptions::interactive(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        let mut output = Vec::new();
        let cont = dispatch_command(
            Command::Untag {
                search_query: "extension:txt".to_string(),
                edit_query: "project:x".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            WriteOptions::interactive(),
            &mut path,
            &mut CancelledInput,
            &mut output,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(cont);
        assert_eq!(state.last_query(), Some("extension:txt"));
        assert!(String::from_utf8(output).unwrap().contains("Cancelled."));
        assert_eq!(
            crate::search::search_nowarn(
                &store,
                &registry,
                "project:x",
                Default::default()
            )
            .unwrap()
            .results
            .len(),
            1
        );
    }

    #[test]
    fn test_dispatch_clear_index_cancelled_at_confirm_keeps_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();
        let file_path = dir.path().join("test_sample.txt");
        std::fs::write(&file_path, "sample content").unwrap();
        Indexer::new(&store, &registry)
            .run_single(dir.path(), None, false)
            .unwrap();
        let mut output = Vec::new();
        let cont = dispatch_command(
            Command::ClearIndex {
                all: false,
                target: None,
            },
            &mut State::new(),
            &store,
            &registry,
            &Config::default(),
            WriteOptions::interactive(),
            &mut ".".to_string(),
            &mut CancelledInput,
            &mut output,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(cont);
        assert!(String::from_utf8(output).unwrap().contains("Cancelled."));
        assert!(!crate::search::search_nowarn(
            &store,
            &registry,
            "extension:txt",
            Default::default()
        )
        .unwrap()
        .results
        .is_empty());
    }

    #[test]
    fn test_dispatch_clear_all_deletes_itemfiles_and_warns_absent_villa() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let store = Store::open(home.join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();

        let itemfile_dir = store.itemfile_dir();
        let fid = crate::types::Origin::File.block_lo() + 1;
        let slot = itemfile_dir.join(fid.to_string());
        std::fs::create_dir_all(&slot).unwrap();
        let ip = slot.join("a.txt");
        std::fs::write(&ip, "hello").unwrap();

        let absent_villa = dir.path().join("missing_drive/.ttfm_villa");
        Config::register_villa_path(&store.config_path(), &absent_villa)
            .unwrap();

        let mut out_no = Vec::new();
        let mut err_no = Vec::new();
        dispatch_command(
            Command::ClearIndex {
                all: true,
                target: None,
            },
            &mut State::new(),
            &store,
            &registry,
            &Config::default(),
            WriteOptions::interactive(),
            &mut ".".to_string(),
            &mut std::io::Cursor::new(b"n\n"),
            &mut out_no,
            &mut err_no,
        )
        .unwrap();
        let out_no_str = String::from_utf8(out_no).unwrap();
        assert!(out_no_str.contains("1 itemfile(s)"));
        assert!(out_no_str.contains("missing_drive"));
        let err_no_str = String::from_utf8(err_no).unwrap();
        assert!(err_no_str.contains("missing_drive"));
        assert!(ip.exists());

        let mut out_yes = Vec::new();
        let mut err_yes = Vec::new();
        dispatch_command(
            Command::ClearIndex {
                all: true,
                target: None,
            },
            &mut State::new(),
            &store,
            &registry,
            &Config::default(),
            WriteOptions::interactive(),
            &mut ".".to_string(),
            &mut std::io::Cursor::new(b"y\n"),
            &mut out_yes,
            &mut err_yes,
        )
        .unwrap();
        assert!(!ip.exists());
        assert!(!slot.exists());
        let err_str = String::from_utf8(err_yes).unwrap();
        assert!(err_str.contains("missing_drive"));

        // M-9: Absent villa still warned in prompt even with 0 accessible itemfiles
        let mut out_absent_only = Vec::new();
        let mut err_absent_only = Vec::new();
        dispatch_command(
            Command::ClearIndex {
                all: true,
                target: None,
            },
            &mut State::new(),
            &store,
            &registry,
            &Config::default(),
            WriteOptions::interactive(),
            &mut ".".to_string(),
            &mut std::io::Cursor::new(b"n\n"),
            &mut out_absent_only,
            &mut err_absent_only,
        )
        .unwrap();
        let out_ao = String::from_utf8(out_absent_only).unwrap();
        assert!(out_ao.contains("absent villa"));
        assert!(out_ao.contains("missing_drive"));

        // Generation-targeted clear in interactive mode preserves DB
        let v_ok = dir.path().join("v_ok");
        let old_gen = v_ok.join("db_11223344");
        std::fs::create_dir_all(old_gen.join("itemfile")).unwrap();
        Config::register_villa_path(&store.config_path(), &v_ok).unwrap();
        let mut out_gen = Vec::new();
        let mut err_gen = Vec::new();
        dispatch_command(
            Command::ClearIndex {
                all: true,
                target: Some("db_11223344".to_string()),
            },
            &mut State::new(),
            &store,
            &registry,
            &Config::default(),
            WriteOptions::interactive(),
            &mut ".".to_string(),
            &mut std::io::Cursor::new(b"y\n"),
            &mut out_gen,
            &mut err_gen,
        )
        .unwrap();
        assert!(!old_gen.exists());
        assert!(v_ok.exists());
        assert!(home.join("db/info.toml").exists());
    }

    #[test]
    fn test_housed_refresh_query() {
        use crate::types::Origin;
        let lo = Origin::File.block_lo();
        assert_eq!(housed_refresh_query(&[]), None);
        assert_eq!(
            housed_refresh_query(&[ItemId::Stored(lo + 1)]),
            Some("item_id:File(1)".to_string())
        );
        assert_eq!(
            housed_refresh_query(&[
                ItemId::Stored(lo + 1),
                ItemId::Stored(lo + 2),
            ]),
            Some("item_id:File(1) | item_id:File(2)".to_string())
        );
        let many: Vec<ItemId> =
            (1..=21).map(|i| ItemId::Stored(lo + i)).collect();
        assert_eq!(housed_refresh_query(&many), Some("itemfile:*".to_string()));
    }

    #[test]
    fn test_dispatch_untag_path_falls_back_to_item_id_when_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();

        let file_path = dir.path().join("a.txt");
        std::fs::write(&file_path, "hello").unwrap();
        Indexer::new(&store, &registry)
            .run_single(dir.path(), None, false)
            .unwrap();

        let config = Config::default();
        let mut write_opts = WriteOptions::default();
        write_opts.confirm = crate::config::ConfirmMode::Never;
        let mut path = ".".to_string();
        let mut state = State::new();
        let (mut out1, mut err1) = (Vec::new(), Vec::new());
        dispatch_command(
            Command::Search("filename:a.txt".to_string()),
            &mut state,
            &store,
            &registry,
            &config,
            write_opts.clone(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out1,
            &mut err1,
        )
        .unwrap();

        let (mut out2, mut err2) = (Vec::new(), Vec::new());
        dispatch_command(
            Command::Untag {
                search_query: "filename:a.txt".to_string(),
                edit_query: "path:".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            write_opts,
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out2,
            &mut err2,
        )
        .unwrap();
        let text = String::from_utf8(out2).unwrap();
        assert!(
            text.contains("Deleted (tags: 1, files: 0), Housed (files: 1)."),
            "{text}"
        );
        assert!(!text.contains("No items found."), "{text}");
        let last = state.last_query().unwrap();
        assert!(last.starts_with("item_id:File("), "got {last}");
    }

    #[test]
    fn test_dispatch_untag_path_keeps_original_query_when_non_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let registry = TagRegistry::with_standard();
        Indexer::new(&store, &registry).initialize_tables().unwrap();

        let file_path = dir.path().join("a.txt");
        std::fs::write(&file_path, "hello").unwrap();
        Indexer::new(&store, &registry)
            .run_single(dir.path(), None, false)
            .unwrap();

        let mut sink = Vec::new();
        let opts = WriteOptions::noconfirm();
        crate::edit::edit(
            &store,
            &registry,
            EditOp::Tag {
                search_query: "filename:a.txt",
                edit_query: Some("project:keep"),
            },
            opts.clone(),
            &mut sink,
        )
        .unwrap();

        let config = Config::default();
        let mut path = ".".to_string();
        let mut state = State::new();
        let (mut out1, mut err1) = (Vec::new(), Vec::new());
        dispatch_command(
            Command::Search("project:keep".to_string()),
            &mut state,
            &store,
            &registry,
            &config,
            opts.clone(),
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out1,
            &mut err1,
        )
        .unwrap();

        let (mut out2, mut err2) = (Vec::new(), Vec::new());
        dispatch_command(
            Command::Untag {
                search_query: "project:keep".to_string(),
                edit_query: "path:".to_string(),
            },
            &mut state,
            &store,
            &registry,
            &config,
            opts,
            &mut path,
            &mut std::io::Cursor::new(b""),
            &mut out2,
            &mut err2,
        )
        .unwrap();
        let text = String::from_utf8(out2).unwrap();
        assert!(
            text.contains("Deleted (tags: 1, files: 0), Housed (files: 1)."),
            "{text}"
        );
        assert_eq!(state.last_query(), Some("project:keep"));
    }
}
