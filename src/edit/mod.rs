pub(crate) mod cast;
pub mod confirm;
mod data_source;
mod decal;
mod editor;
pub mod error;
pub(crate) mod fs_operate;
pub(crate) mod glob_capture;
mod hex_text;
mod lens_schema;
pub mod modify;
mod new_data;
mod new_item;
pub(crate) mod new_target;
pub mod parse;
mod replace;
mod search_and_apply_captures;
pub(crate) mod sql;
mod tag_filter;
mod to_query;
pub(crate) mod type_query;
pub mod write;

use crate::db::Store;
use crate::itemdata::ItemfileType;
use crate::query::error::{Warning, WarningSink};
use crate::response::Item;
use crate::tag::TagRegistry;
use crate::types::{
    Bitical, BiticalType, ItemId, ItemKind, Origin, SType, TagType, TypedTag,
};
use anyhow::{bail, Result};
use data_source::{Current, DataSource, Supply};

pub use crate::config::{
    ConfirmMode, ConflictPolicy, HardlinkPolicy, IncludeDirPolicy, SkipScope,
};
pub use crate::tag::{Edit, EditStrategy};
pub use data_source::{DataInput, ProcessInput};
pub use fs_operate::FsMove;
pub use replace::refresh_query;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditOp<'a> {
    Tag {
        search_query: &'a str,
        edit_query: Option<&'a str>,
    },
    Untag {
        search_query: &'a str,
        tag_query: &'a str,
        tag_condition: Option<&'a str>,
    },
    Replace {
        old: &'a str,
        new: &'a str,
    },
    Decal {
        from: &'a str,
        type_query: &'a str,
        to: &'a str,
    },
}

pub(in crate::edit) enum PlanOutcome {
    Done(EditResponse),
    Ready(PreparedPlan),
}

pub(in crate::edit) struct PreparedPlan {
    pub(in crate::edit) fs_plan: fs_operate::FsPlan,
    pub(in crate::edit) actions: Vec<write::WriteAction>,
    pub(in crate::edit) confirm_items: Vec<(Item, Option<parse::EditQuery>)>,
    pub(in crate::edit) notes: confirm::SummaryNotes,
    pub(in crate::edit) has_skipped: bool,
    pub(in crate::edit) force_item_skip_scope: bool,
    pub(in crate::edit) split_late_fs: bool,
    pub(in crate::edit) pending_untag: Option<replace::PendingUntag>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QueryType {
    Tag,
    Untag,
}

#[derive(Clone, Debug)]
pub struct WriteOptions {
    pub confirm: ConfirmMode,
    pub on_conflict: Option<ConflictPolicy>,
    pub on_hardlink: Option<HardlinkPolicy>,
    pub skip_scope: SkipScope,
    pub on_include_dir: Option<IncludeDirPolicy>,
    pub text_editor: Option<String>,
    pub binary_editor: Option<String>,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self::noconfirm()
    }
}

impl WriteOptions {
    pub fn noconfirm() -> Self {
        Self {
            confirm: ConfirmMode::Never,
            on_conflict: Some(ConflictPolicy::Abort),
            on_hardlink: Some(HardlinkPolicy::Abort),
            skip_scope: SkipScope::Item,
            on_include_dir: Some(IncludeDirPolicy::Abort),
            text_editor: None,
            binary_editor: None,
        }
    }

    pub fn interactive() -> Self {
        Self {
            confirm: ConfirmMode::Auto,
            on_conflict: None,
            on_hardlink: None,
            skip_scope: SkipScope::Item,
            on_include_dir: None,
            text_editor: None,
            binary_editor: None,
        }
    }

    pub fn on_confirm(mut self, mode: ConfirmMode) -> Self {
        self.confirm = mode;
        self
    }

    pub fn on_conflict(mut self, policy: ConflictPolicy) -> Self {
        self.on_conflict = Some(policy);
        self
    }

    pub fn on_hardlink(mut self, policy: HardlinkPolicy) -> Self {
        self.on_hardlink = Some(policy);
        self
    }

    pub fn on_include_dir(mut self, policy: IncludeDirPolicy) -> Self {
        self.on_include_dir = Some(policy);
        self
    }

    pub fn skip_scope(mut self, scope: SkipScope) -> Self {
        self.skip_scope = scope;
        self
    }

    pub fn is_interactive(&self) -> bool {
        !matches!(self.confirm, ConfirmMode::Never)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EditResponse {
    pub updated: usize,
    pub deleted: usize,
    pub fs_ops: usize,
    pub deleted_files: usize,
    pub cleared_itemdata: usize,
    pub housed_items: Vec<ItemId>,
    pub removed_location_tags: usize,
    pub new_items: usize,
    pub has_skipped: bool,
    pub edited_items: Vec<ItemId>,
    pub renumbered: Vec<(ItemId, ItemId)>,
}

fn static_tag_types(parsed: Option<&parse::EditQuery>) -> Vec<TagType> {
    parsed
        .map(|q| q.nodes.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter(|n| !n.tag_type.has_braced())
        .map(|n| TagType::from(n.tag_type.value().as_str()))
        .collect()
}

fn is_volatile_result(item: &Item) -> bool {
    if item.id.is_stored() || item.origin() == Origin::File {
        return false;
    }
    let has_def_type = item.tags.entries.iter().any(|e| {
        e.typed_tag.tag_type() == TagType::Base(SType::Type)
            && matches!(e.typed_tag.as_str().as_str(), "tag" | "type")
    });
    if has_def_type {
        return false;
    }
    !matches!(
        item.representative.tags.as_slice(),
        [l] if matches!(
            l.tag_type(),
            TagType::Base(SType::TypedTag | SType::Type)
        )
    )
}

fn is_result_snapshot(item: &Item) -> bool {
    !item.id.is_stored()
        && item.origin() == Origin::File
        && item.item_kind == ItemKind::File
}

fn format_snapshot_body(items: &[&Item], registry: &TagRegistry) -> String {
    let is_projection = items.iter().any(|item| {
        item.tags.entries.iter().any(|e| {
            e.typed_tag.tag_type().as_str() == "item"
                && matches!(e.origin, Origin::Builtin)
        })
    });
    if is_projection {
        items
            .iter()
            .map(|item| {
                let members: Vec<String> = item
                    .tags
                    .entries
                    .iter()
                    .filter(|e| {
                        e.typed_tag.tag_type().as_str() == "item"
                            && matches!(e.origin, Origin::Builtin)
                    })
                    .map(|e| e.typed_tag.as_str())
                    .collect();
                let count = item
                    .item_count
                    .as_ref()
                    .and_then(|l| l.as_str().parse::<usize>().ok())
                    .unwrap_or(members.len());
                let header = format!(
                    ":{} ({} items)",
                    item.representative.display(registry),
                    count
                );
                if members.is_empty() {
                    header
                } else {
                    format!("{header}\n  {}", members.join(", "))
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        items
            .iter()
            .map(|item| {
                if !item.representative.is_empty() {
                    item.representative.display(registry)
                } else {
                    item.get_tag_value(SType::Value.as_str())
                        .unwrap_or_default()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn prepare_result_snapshots(
    item_edits: Vec<(Item, Option<parse::EditQuery>)>,
    search_query: &str,
    registry: &TagRegistry,
) -> Result<Vec<(Item, Option<parse::EditQuery>)>> {
    let (snapshots, mut others): (Vec<_>, Vec<_>) = item_edits
        .into_iter()
        .partition(|(item, _)| is_volatile_result(item));
    if snapshots.is_empty() {
        return Ok(others);
    }
    let refs: Vec<&Item> = snapshots.iter().map(|(item, _)| item).collect();
    let body = format_snapshot_body(&refs, registry);
    crate::itemdata::validate_itemdata_content(&body)?;
    let mut snapshot = Item::new_empty(
        ItemId::Volatile(0).settle(Origin::File),
        ItemKind::File,
    );
    snapshot.representative = vec![TypedTag::new(SType::Itemdata, body)].into();
    snapshot
        .tags
        .push(TypedTag::new(SType::Query, search_query), Origin::Builtin);
    let mut merged_nodes: Vec<parse::EditQueryNode> = Vec::new();
    for (_, eq) in snapshots {
        if let Some(q) = eq {
            for node in q.nodes {
                if !merged_nodes.contains(&node) {
                    merged_nodes.push(node);
                }
            }
        }
    }
    let eq = (!merged_nodes.is_empty()).then_some(parse::EditQuery {
        nodes: merged_nodes,
    });
    others.push((snapshot, eq));
    Ok(others)
}

/// Returns an EditQuery wrapping `content` as a literal `itemdata:"..."` edit.
pub fn note_edit_query(content: &str) -> String {
    let escaped = crate::itemdata::escape_itemdata_literal(content);
    format!("itemdata:\"{escaped}\"")
}

pub fn create_note(
    store: &Store,
    registry: &TagRegistry,
    content: &str,
) -> Result<i64> {
    let edit_q = note_edit_query(content);
    let resp = edit(
        store,
        registry,
        EditOp::Tag {
            search_query: "new:::",
            edit_query: Some(&edit_q),
        },
        WriteOptions::noconfirm(),
        &mut Vec::new(),
    )?;
    resp.edited_items
        .first()
        .map(ItemId::as_i64)
        .ok_or_else(|| anyhow::anyhow!("failed to create note itemfile"))
}

pub fn edit(
    store: &Store,
    registry: &TagRegistry,
    op: EditOp<'_>,
    options: WriteOptions,
    sink: &mut dyn WarningSink,
) -> Result<EditResponse> {
    let mut prompt = confirm::IoConfirmPrompt {
        input: &mut confirm::StdinLines::default(),
        output: &mut std::io::stderr(),
    };
    let mut input = ProcessInput { reads_stdin: true };
    edit_with_input(store, registry, op, options, sink, &mut prompt, &mut input)
}

pub fn edit_with_io<R: std::io::BufRead, W: std::io::Write>(
    store: &Store,
    registry: &TagRegistry,
    op: EditOp<'_>,
    options: WriteOptions,
    sink: &mut dyn WarningSink,
    input: &mut R,
    output: &mut W,
) -> Result<EditResponse> {
    let mut prompt = confirm::IoConfirmPrompt { input, output };
    edit_with_prompt(store, registry, op, options, sink, &mut prompt)
}

/// Edits without reading the standard input, which `prompt` may be using.
pub fn edit_with_prompt(
    store: &Store,
    registry: &TagRegistry,
    op: EditOp<'_>,
    options: WriteOptions,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn confirm::ConfirmPrompt,
) -> Result<EditResponse> {
    let mut input = ProcessInput { reads_stdin: false };
    edit_with_input(store, registry, op, options, sink, prompt, &mut input)
}

pub fn edit_with_input(
    store: &Store,
    registry: &TagRegistry,
    op: EditOp<'_>,
    options: WriteOptions,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn confirm::ConfirmPrompt,
    input: &mut dyn DataInput,
) -> Result<EditResponse> {
    let mut supply = Supply::new(&options, input);
    let result =
        run_edit(store, registry, op, options, sink, prompt, &mut supply);
    supply.finish(result.as_ref().is_ok_and(|r| r.fs_ops > 0), sink);
    result
}

fn retain_untaggable<T>(
    store: &Store,
    item_edits: Vec<(Item, T)>,
) -> Result<Vec<(Item, T)>> {
    let is_builtin =
        |item: &Item| Origin::within(item.id.as_i64()) == Origin::Builtin;
    let builtin_ids: Vec<i64> = item_edits
        .iter()
        .filter(|(item, _)| item.id.is_stored() && is_builtin(item))
        .map(|(item, _)| item.id.as_i64())
        .collect();
    let materialized = if builtin_ids.is_empty() {
        Default::default()
    } else {
        write::existing_item_ids(store, &builtin_ids)?
    };
    Ok(item_edits
        .into_iter()
        .filter(|(item, _)| {
            item.id.is_stored()
                && (!is_builtin(item)
                    || materialized.contains(&item.id.as_i64()))
        })
        .collect())
}

type ItemEdit = (Item, Option<parse::EditQuery>);

/// Finds what is wrong with an edit before its contents are read.
fn check_plan(
    store: &Store,
    registry: &TagRegistry,
    item_edits: Vec<ItemEdit>,
) -> Result<()> {
    let (mut fs_plan, ..) =
        plan(store, registry, item_edits, QueryType::Tag, None)?;
    fs_plan.warn_unsupported_split(&mut Vec::new());
    confirm::check_fatal_issues(&fs_plan.issues)
}

/// Reads the contents that the edits of `found` ask for. `None` means that
/// they were left as they are.
fn supply_found(
    store: &Store,
    registry: &TagRegistry,
    found: Vec<ItemEdit>,
    supply: &mut Supply,
    prompt: &mut dyn confirm::ConfirmPrompt,
) -> Result<Option<Vec<ItemEdit>>> {
    let mut queries = found.iter().filter_map(|(_, q)| q.as_ref());
    let Some(source) = queries.find_map(|q| q.pending_source().cloned()) else {
        return Ok(Some(found));
    };
    let with_read = |read: &DataSource| -> Vec<ItemEdit> {
        let edits = found.iter().cloned();
        edits
            .map(|(item, q)| (item, q.map(|q| q.with_read(read))))
            .collect()
    };
    check_plan(store, registry, with_read(&DataSource::empty()))?;
    let read = supply.read(store, &source, prompt, || {
        let [(item, _)] = found.as_slice() else {
            bail!(
                "an editor opens one item, but the query matches {} items; \
                 narrow it down to one",
                found.len()
            );
        };
        Current::of(item, &source)
    })?;
    Ok(read.map(|read| with_read(&read)))
}

fn prepare_new_item(
    store: &Store,
    registry: &TagRegistry,
    target: new_target::NewTarget,
    parsed: Option<parse::EditQuery>,
    supply: &mut Supply,
    prompt: &mut dyn confirm::ConfirmPrompt,
) -> Result<Option<(ItemEdit, fs_operate::FsPlan)>> {
    let pending = parsed.as_ref().and_then(|q| q.pending_source()).cloned();
    let Some(source) = pending else {
        return new_item::prepare(store, registry, target, parsed).map(Some);
    };
    let prepare = |read: &DataSource| {
        let parsed = parsed.clone().map(|q| q.with_read(read));
        new_item::prepare(store, registry, target.clone(), parsed)
    };
    let (item_edit, created) = prepare(&DataSource::empty())?;
    confirm::check_fatal_issues(&created.issues)?;
    check_plan(store, registry, vec![item_edit])?;
    let read = supply.read(store, &source, prompt, || {
        let created = created.creates.first();
        let name = created.and_then(|c| c.to.file_name()).unwrap_or_default();
        Ok(Current::blank(&name.to_string_lossy()))
    })?;
    read.map(|read| prepare(&read)).transpose()
}

fn left_unchanged(sink: &mut dyn WarningSink) -> PlanOutcome {
    sink.warn(Warning(
        "the contents were not changed, so nothing was edited".to_string(),
    ));
    PlanOutcome::Done(EditResponse::default())
}

fn prepare_plan(
    store: &Store,
    registry: &TagRegistry,
    op: EditOp<'_>,
    options: &WriteOptions,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn confirm::ConfirmPrompt,
    supply: &mut Supply,
) -> Result<PlanOutcome> {
    match op {
        EditOp::Tag {
            search_query,
            edit_query,
        } => prepare_tag_or_untag(
            store,
            registry,
            search_query,
            edit_query,
            QueryType::Tag,
            None,
            sink,
            prompt,
            supply,
        ),
        EditOp::Untag {
            search_query,
            tag_query,
            tag_condition,
        } => prepare_tag_or_untag(
            store,
            registry,
            search_query,
            Some(tag_query),
            QueryType::Untag,
            tag_condition,
            sink,
            prompt,
            supply,
        ),
        EditOp::Replace { old, new } => {
            replace::prepare(store, registry, old, new, sink, prompt, supply)
        }
        EditOp::Decal {
            from,
            type_query,
            to,
        } => decal::prepare(
            store, registry, from, type_query, to, options, sink, prompt,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_tag_or_untag(
    store: &Store,
    registry: &TagRegistry,
    search_query: &str,
    edit_query: Option<&str>,
    query_type: QueryType,
    tag_condition: Option<&str>,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn confirm::ConfirmPrompt,
    supply: &mut Supply,
) -> Result<PlanOutcome> {
    let new_target = match query_type {
        QueryType::Tag => new_target::NewTarget::parse(search_query)?,
        QueryType::Untag => None,
    };
    if query_type == QueryType::Untag
        && !crate::search::result_shape(store, registry, search_query)?
            .returns_items
    {
        bail!(
            "untag cannot use a Projection, Nest, or aggregation as the SearchQuery: '{search_query}'"
        );
    }
    let parsed = edit_query
        .map(|q| parse::parse_edit_query(q, query_type, registry))
        .transpose()?;
    if query_type != QueryType::Untag {
        fs_operate::check_location_tag(
            &static_tag_types(parsed.as_ref()),
            registry,
        )?;
    }
    if let Some(source) = parsed.as_ref().and_then(|q| q.pending_source()) {
        supply.check(source)?;
    }
    let is_new_target = new_target.is_some();
    let (item_edits, created) = match new_target {
        Some(target) => {
            let prepared = prepare_new_item(
                store, registry, target, parsed, supply, prompt,
            )?;
            let Some((item_edit, created)) = prepared else {
                return Ok(left_unchanged(sink));
            };
            (vec![item_edit], created)
        }
        None => {
            let found = search_and_apply_captures::search_and_apply_captures(
                store,
                registry,
                search_query,
                parsed.as_ref(),
                sink,
            )?;
            (found, fs_operate::FsPlan::default())
        }
    };
    let item_edits = if query_type == QueryType::Untag {
        retain_untaggable(store, item_edits)?
    } else {
        item_edits
    };
    let item_edits = if query_type == QueryType::Tag && !is_new_target {
        prepare_result_snapshots(item_edits, search_query, registry)?
    } else {
        item_edits
    };
    let Some(item_edits) =
        supply_found(store, registry, item_edits, supply, prompt)?
    else {
        return Ok(left_unchanged(sink));
    };
    let confirm_items = item_edits.clone();
    let (fs_plan, actions, cast_summary) =
        plan(store, registry, item_edits, query_type, tag_condition)?;
    let notes = confirm::SummaryNotes {
        cast_info: cast_summary,
        ..Default::default()
    };
    Ok(PlanOutcome::Ready(PreparedPlan {
        fs_plan: fs_plan.merge(created),
        actions,
        confirm_items,
        notes,
        has_skipped: false,
        force_item_skip_scope: false,
        split_late_fs: false,
        pending_untag: None,
    }))
}

fn take_late_fs_plan(fs_plan: &mut fs_operate::FsPlan) -> fs_operate::FsPlan {
    fs_operate::FsPlan {
        deletes: std::mem::take(&mut fs_plan.deletes),
        houses: std::mem::take(&mut fs_plan.houses),
        new_villas: std::mem::take(&mut fs_plan.new_villas),
        ..fs_operate::FsPlan::default()
    }
}

fn run_edit(
    store: &Store,
    registry: &TagRegistry,
    op: EditOp<'_>,
    options: WriteOptions,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn confirm::ConfirmPrompt,
    supply: &mut Supply,
) -> Result<EditResponse> {
    registry.load_type_configs(store)?;
    let mut plan = match prepare_plan(
        store, registry, op, &options, sink, prompt, supply,
    )? {
        PlanOutcome::Done(resp) => return Ok(resp),
        PlanOutcome::Ready(p) => p,
    };
    let options = if plan.force_item_skip_scope {
        options.skip_scope(SkipScope::Item)
    } else {
        options
    };
    let (fs_skipped, itemdata_skipped) =
        plan.fs_plan.warn_unsupported_split(sink);
    if !itemdata_skipped.is_empty() {
        plan.actions
            .retain(|a| !itemdata_skipped.contains(&a.item()));
    }
    confirm::check_fatal_issues(&plan.fs_plan.issues)?;
    let mut skipped = std::collections::HashSet::new();
    confirm::resolve_itemfile_conflicts(
        store,
        &mut plan.fs_plan,
        options.on_conflict,
        options.is_interactive(),
        prompt,
        &mut skipped,
    )?;
    let has_itemfile_skipped = !skipped.is_empty();
    if has_itemfile_skipped && options.skip_scope == SkipScope::Item {
        plan.actions.retain(|a| !skipped.contains(&a.item()));
    }
    let mut actions = confirm::resolve_replace_conflicts(
        plan.actions,
        options.on_conflict,
        options.is_interactive(),
        prompt,
        &mut skipped,
    )?;
    if let Some(pending) = plan.pending_untag {
        let (untag_fs, untag_actions) = pending.into_plan(
            store,
            registry,
            &actions,
            &fs_skipped,
            &skipped,
        )?;
        confirm::check_fatal_issues(&untag_fs.issues)?;
        plan.fs_plan = plan.fs_plan.merge(untag_fs);
        actions.extend(untag_actions);
    }
    let has_skipped =
        plan.has_skipped || !fs_skipped.is_empty() || has_itemfile_skipped;
    let cast_summary = plan.notes.cast_info.clone();
    fs_operate::prepare_index_check(store, registry, &mut plan.fs_plan)?;
    let Some((mut fs_plan, actions)) = confirm::confirm_resolved(
        plan.fs_plan,
        actions,
        skipped,
        &plan.confirm_items,
        &options,
        plan.notes,
        prompt,
    )?
    else {
        return Ok(EditResponse::default());
    };
    if !options.is_interactive() {
        fs_plan.warn_villa_fallbacks(sink);
    }
    let late_fs_plan = if plan.split_late_fs {
        take_late_fs_plan(&mut fs_plan)
    } else {
        fs_operate::FsPlan::default()
    };
    apply_confirmed(
        store,
        registry,
        fs_plan,
        actions,
        late_fs_plan,
        cast_summary,
        plan.confirm_items.len(),
        has_skipped,
    )
    .map_err(|e| error::ApplyError(e).into())
}

fn unindexed_paths(
    outcome: &fs_operate::FsOutcome,
    actions: &[write::WriteAction],
) -> Vec<std::path::PathBuf> {
    let tagged: std::collections::HashSet<ItemId> =
        actions.iter().map(write::WriteAction::item).collect();
    outcome
        .created
        .iter()
        .flat_map(|c| {
            c.entries()
                .filter(|(item, _)| *item == c.item || tagged.contains(item))
        })
        .filter(|(item, _)| !outcome.new_ids.contains_key(item))
        .map(|(_, path)| path)
        .collect()
}

fn renumber_items(
    store: &Store,
    registry: &TagRegistry,
    outcome: &fs_operate::FsOutcome,
) -> Result<Vec<(ItemId, ItemId)>> {
    let mut pairs = Vec::new();
    let mut actions = Vec::new();
    for c in outcome.created.iter().filter(|c| c.item.is_stored()) {
        let Some(id) = outcome.new_ids.get(&c.item).copied() else {
            continue;
        };
        pairs.push((c.item, id));
        if !c.carried.is_empty() {
            let add = write::WriteAction::Add {
                item: id,
                kind: ItemKind::File,
                tags: c
                    .carried
                    .iter()
                    .map(|t| write::TagOp::of(registry, t.clone()))
                    .collect(),
            };
            match outcome.inherited_items.contains(&id) {
                true => actions.extend(add.onto_existing(id)),
                false => actions.push(add),
            }
        }
        actions.push(write::WriteAction::Delete {
            item: c.item,
            kind: ItemKind::Item,
            tags: vec![write::DeleteTarget::Type(TagType::Base(SType::ItemId))],
        });
    }
    if !actions.is_empty() {
        write::write(store, registry, actions, None)?;
    }
    Ok(pairs)
}

fn bind_created(
    outcome: &fs_operate::FsOutcome,
    actions: Vec<write::WriteAction>,
) -> Vec<write::WriteAction> {
    let created: std::collections::HashSet<ItemId> = outcome
        .created
        .iter()
        .flat_map(fs_operate::FsCreate::entries)
        .map(|(item, _)| item)
        .collect();
    actions
        .into_iter()
        .flat_map(|a| match outcome.new_ids.get(&a.item()) {
            Some(id) if outcome.inherited_items.contains(id) => {
                a.onto_existing(*id)
            }
            Some(id) => vec![a.with_item(*id)],
            None if created.contains(&a.item()) => vec![],
            None => vec![a],
        })
        .collect()
}

fn apply_confirmed(
    store: &Store,
    registry: &TagRegistry,
    fs_plan: fs_operate::FsPlan,
    actions: Vec<write::WriteAction>,
    late_fs_plan: fs_operate::FsPlan,
    cast_summary: Option<confirm::CastSummary>,
    original_item_count: usize,
    has_skipped_unsupported: bool,
) -> Result<EditResponse> {
    let mut processed_items: std::collections::HashSet<ItemId> =
        actions.iter().map(write::WriteAction::item).collect();
    let cascade_items = collect_cascade_delete_items(&actions);
    let outcome = fs_operate::apply(store, registry, fs_plan)?;
    let unindexed = unindexed_paths(&outcome, &actions);
    let renumbered = renumber_items(store, registry, &outcome)?;
    let actions = bind_created(&outcome, actions);
    let resp = write::write_and_refresh(
        store,
        registry,
        actions,
        cast_summary
            .filter(|c| c.count > 0)
            .map(|c| (c.tag_type, c.to_type)),
    )?;
    let late_outcome = fs_operate::apply(store, registry, late_fs_plan)?;
    for o in [&outcome, &late_outcome] {
        processed_items.extend(o.moved.iter().map(|m| m.item));
        processed_items.extend(o.created.iter().map(|c| c.item));
        processed_items.extend(o.attrs_set.iter().map(|a| a.item));
        processed_items.extend(o.deleted.iter().map(|d| d.item));
        processed_items.extend(o.housed.iter().map(|h| h.item));
        processed_items.extend(o.deleted_itemfiles.iter().map(|d| d.item));
    }
    let fs_ops = outcome.count() + late_outcome.count();
    let cleared_itemdata = [&outcome, &late_outcome]
        .iter()
        .flat_map(|o| &o.attrs_set)
        .filter(|a| a.cleared_itemdata)
        .count();
    let (deleted_files, housed_items, removed_location_tags) =
        summarize_fs_outcomes(&cascade_items, &[&outcome, &late_outcome]);
    if fs_ops > 0 {
        crate::search::clear_cache(&store.db_dir);
    }
    if !unindexed.is_empty() {
        let overwritten: Vec<std::path::PathBuf> = outcome
            .overwritten
            .iter()
            .map(|o| o.path.clone())
            .filter(|p| unindexed.contains(p))
            .collect();
        let note = match overwritten.is_empty() {
            true => String::new(),
            false => format!(
                " (overwritten: {})",
                crate::util::list_paths(&overwritten)
            ),
        };
        bail!(
            "created {}{note}, but the index leaves them out (check .gitignore); their tags were not written",
            crate::util::list_paths(&unindexed)
        );
    }
    let mut edited_items: Vec<ItemId> = processed_items
        .iter()
        .map(|i| *outcome.new_ids.get(i).unwrap_or(i))
        .filter(ItemId::is_stored)
        .chain(resp.new_item_ids.iter().map(|id| ItemId::Stored(*id)))
        .collect();
    edited_items.sort();
    edited_items.dedup();
    Ok(EditResponse {
        updated: resp.updated,
        deleted: resp.deleted,
        fs_ops,
        deleted_files,
        cleared_itemdata,
        housed_items,
        removed_location_tags,
        new_items: resp.new_item_ids.len()
            + outcome
                .new_ids
                .iter()
                .filter(|(item, id)| {
                    !item.is_stored() && !outcome.inherited_items.contains(id)
                })
                .count(),
        has_skipped: has_skipped_unsupported
            || processed_items.len() < original_item_count,
        edited_items,
        renumbered,
    })
}

fn collect_cascade_delete_items(
    actions: &[write::WriteAction],
) -> std::collections::HashSet<ItemId> {
    actions
        .iter()
        .filter_map(|a| match a {
            write::WriteAction::Delete { item, tags, .. }
                if tags.iter().any(|t| {
                    matches!(
                        t,
                        write::DeleteTarget::Type(TagType::Base(SType::ItemId))
                    )
                }) =>
            {
                Some(*item)
            }
            _ => None,
        })
        .collect()
}

fn summarize_fs_outcomes(
    cascade_items: &std::collections::HashSet<ItemId>,
    outcomes: &[&fs_operate::FsOutcome],
) -> (usize, Vec<ItemId>, usize) {
    let mut deleted_files = 0usize;
    let mut housed_items = Vec::new();
    let mut removed_location_tags = 0usize;

    for o in outcomes {
        deleted_files += o.deleted.len() + o.deleted_itemfiles.len();
        for h in &o.housed {
            if !housed_items.contains(&h.item) {
                housed_items.push(h.item);
            }
            removed_location_tags += 1 + h.symlinks.len();
        }
        removed_location_tags += o.deleted_itemfiles.len();
        removed_location_tags += o
            .deleted
            .iter()
            .filter(|d| !cascade_items.contains(&d.item))
            .count();
    }

    (deleted_files, housed_items, removed_location_tags)
}

fn detect_type_casts(
    item_edits: &[(crate::response::Item, Option<parse::EditQuery>)],
    registry: &TagRegistry,
) -> Result<
    Vec<(
        TagType,
        crate::types::BiticalType,
        crate::types::BiticalType,
    )>,
> {
    use std::str::FromStr;
    let mut casts = Vec::new();
    for (item, tag_query) in item_edits {
        if modify::is_type_item(item) {
            let type_name = item.raw_repr();
            if let Some(q) = tag_query {
                for node in &q.nodes {
                    if node.tag_type.value() == "bitical_type" {
                        if let Some(leaf) = &node.label {
                            if let Ok(new_type) =
                                crate::types::BiticalType::from_str(
                                    &leaf.value(),
                                )
                            {
                                if new_type == crate::types::BiticalType::Uuid {
                                    bail!("type cast to 'uuid' is not allowed");
                                }
                                let tag_type =
                                    TagType::from(type_name.as_str());
                                let current_bitical_type = registry
                                    .type_config(&tag_type)
                                    .and_then(|c| c.bitical_type)
                                    .unwrap_or(
                                        crate::types::BiticalType::String,
                                    );
                                if new_type != current_bitical_type {
                                    casts.push((
                                        tag_type.clone(),
                                        current_bitical_type,
                                        new_type,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(casts)
}

fn reject_mixed_type_inference(
    item_edits: &[(Item, Option<parse::EditQuery>)],
    registry: &TagRegistry,
) -> Result<()> {
    use crate::query::format::OperandFormat;
    use std::collections::HashMap;

    let mut batch_types: HashMap<TagType, BiticalType> = HashMap::new();
    for (_item, q) in item_edits {
        let Some(q) = q else { continue };
        for node in &q.nodes {
            let tt = TagType::from(node.tag_type.value().as_str());
            if registry.get(tt.as_str()).is_some() {
                continue;
            }
            if registry
                .type_config(&tt)
                .and_then(|c| c.bitical_type)
                .is_some()
            {
                continue;
            }
            let Some(leaf) = &node.label else { continue };
            let inferred = if leaf.quoted {
                BiticalType::String
            } else {
                match Bitical::parse(&leaf.value()) {
                    Some(Ok(v)) => v.name(),
                    _ => BiticalType::String,
                }
            };
            if let Some(&first) = batch_types.get(&tt) {
                if first != inferred {
                    return Err(crate::tag::type_cannot_assign(
                        &tt,
                        first,
                        &leaf.value(),
                    ));
                }
            } else {
                batch_types.insert(tt, inferred);
            }
        }
    }
    Ok(())
}

fn plan_cast(
    store: &Store,
    registry: &TagRegistry,
    item_edits: &[(Item, Option<parse::EditQuery>)],
) -> Result<Option<confirm::CastSummary>> {
    let cast_targets = detect_type_casts(item_edits, registry)?;
    if cast_targets.len() > 1 {
        let names: Vec<&str> =
            cast_targets.iter().map(|(tt, _, _)| tt.as_str()).collect();
        bail!(
            "multiple type cast is not supported in a single command \
             (types changing bitical_type: {})",
            names.join(", ")
        );
    }
    let mut cast_summary = None;
    if let Some((target_type, old_type, new_type)) =
        cast_targets.into_iter().next()
    {
        if registry.get(target_type.as_str()).is_some() {
            bail!(
                "cannot modify bitical_type of built-in/plugin type '{}'",
                target_type
            );
        }
        let count = cast::pre_validate_cast(store, &target_type, new_type)?;
        cast_summary = Some(confirm::CastSummary {
            tag_type: target_type,
            from_type: old_type,
            to_type: new_type,
            count,
        });
    }

    Ok(cast_summary)
}

fn plan(
    store: &Store,
    registry: &TagRegistry,
    item_edits: Vec<(crate::response::Item, Option<parse::EditQuery>)>,
    query_type: QueryType,
    tag_condition: Option<&str>,
) -> Result<(
    fs_operate::FsPlan,
    Vec<write::WriteAction>,
    Option<confirm::CastSummary>,
)> {
    if matches!(query_type, QueryType::Tag) {
        reject_mixed_type_inference(&item_edits, registry)?;
    }
    let cast_summary = plan_cast(store, registry, &item_edits)?;

    let item_nodes = item_edits.into_iter().map(|(item, q)| {
        let nodes = modify::resolve_nodes(q.as_ref(), query_type, registry)?;
        Ok((item, nodes))
    });
    let (fs_plan, actions) =
        plan_resolved(store, registry, item_nodes, query_type, tag_condition)?;
    Ok((fs_plan, actions, cast_summary))
}

fn plan_resolved<I>(
    store: &Store,
    registry: &TagRegistry,
    item_nodes: I,
    query_type: QueryType,
    tag_condition: Option<&str>,
) -> Result<(fs_operate::FsPlan, Vec<write::WriteAction>)>
where
    I: IntoIterator<Item = Result<(Item, Vec<modify::ResolvedNode>)>>,
{
    let condition = tag_condition
        .map(tag_filter::parse_tag_condition)
        .transpose()?;
    let mut fs_inputs = Vec::new();
    let mut snapshot_creates = Vec::new();
    let mut actions = Vec::new();
    for entry in item_nodes {
        let (item, all_nodes) = entry?;
        let is_snapshot =
            query_type == QueryType::Tag && is_result_snapshot(&item);
        if is_snapshot {
            validate_snapshot_nodes(&all_nodes)?;
        }
        let fs_nodes: Vec<_> = all_nodes
            .iter()
            .filter(|n| fs_operate::is_fs_node(n, query_type))
            .cloned()
            .collect();
        let tag_nodes: Vec<_> = all_nodes
            .into_iter()
            .filter(|n| {
                !fs_operate::is_fs_strategy(n.strategy)
                    && !fs_operate::is_itemfile_edit_type(&n.tag_type)
                    && !(query_type == QueryType::Untag
                        && n.tag_type == TagType::Base(SType::Itemfile))
            })
            .collect();
        let applies = match &condition {
            Some(node) => tag_filter::eval_tag_predicate(node, None)?,
            None => true,
        };
        let filtered_fs: Vec<_> = fs_nodes
            .into_iter()
            .filter(|n| {
                !(query_type == QueryType::Untag
                    && n.tag_type == TagType::Base(SType::Itemdata)
                    && !applies)
            })
            .collect();
        if is_snapshot && applies {
            let query_str = item
                .get_tag_value(SType::Query.as_str())
                .unwrap_or_default();
            let filename =
                crate::itemdata::sanitize_result_filename(&query_str);
            let body = item
                .representative
                .tags
                .first()
                .map(|t| t.as_str())
                .unwrap_or_default();
            let stored = new_data::store_new(
                Some(new_data::NewData::text(body)),
                Some(ItemfileType::Gztext),
                &filename,
            )?;
            snapshot_creates.push(fs_operate::CreateRequest::itemfile(
                item.id,
                stored,
                vec![],
            ));
        }
        if !is_snapshot && !filtered_fs.is_empty() {
            fs_inputs.push((item.clone(), filtered_fs));
        }
        if applies {
            actions.extend(modify::modify(
                &item, &tag_nodes, query_type, registry,
            )?);
        }
    }
    let mut fs_plan =
        fs_operate::plan_fs(store, registry, fs_inputs, query_type)?;
    if !snapshot_creates.is_empty() {
        let created_plan =
            fs_operate::plan_creates(store, registry, snapshot_creates)?;
        fs_plan = fs_plan.merge(created_plan);
    }
    fs_operate::mark_outside_index(store, registry, &mut fs_plan)?;
    Ok((fs_plan, actions))
}

fn validate_snapshot_nodes(nodes: &[modify::ResolvedNode]) -> Result<()> {
    if nodes.iter().any(|n| {
        matches!(
            n.tag_type,
            TagType::Base(SType::Path | SType::Itemdata | SType::ItemfileType)
        )
    }) {
        bail!(
            "cannot use 'path:', 'itemdata:', or 'itemfile_type:' \
             when saving a Projection, Nest, or calculation result"
        );
    }
    if let Some(bad) = nodes.iter().find(|n| {
        matches!(
            n.strategy,
            EditStrategy::Relocate
                | EditStrategy::SetFileAttr
                | EditStrategy::RemoveOnly
        )
    }) {
        bail!(
            "cannot use '{}' ({:?}) when saving a Projection, Nest, \
             or calculation result",
            bad.tag_type,
            bad.strategy
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tag::TagRegistry;

    #[test]
    fn forbidden_tags_return_none() {
        let reg = TagRegistry::with_standard();
        assert!(reg.get("size").and_then(|f| f.edit()).is_none());
        assert!(reg.get("hash").and_then(|f| f.edit()).is_none());
        assert!(reg.get("is_dir").and_then(|f| f.edit()).is_none());
        assert!(reg.get("file_id").and_then(|f| f.edit()).is_none());
    }

    #[test]
    fn editable_tags_have_correct_strategies() {
        let reg = TagRegistry::with_standard();
        let strategy = |name: &str| {
            reg.get(name).and_then(|f| f.edit()).map(|e| e.strategy())
        };
        assert!(matches!(strategy("rank"), Some(EditStrategy::Replace)));
        assert!(matches!(strategy("name"), Some(EditStrategy::Replace)));
        assert!(matches!(strategy("itemdata"), Some(EditStrategy::Replace)));
        assert!(matches!(
            strategy("itemfile_type"),
            Some(EditStrategy::Replace)
        ));
        assert!(reg
            .get("rank")
            .and_then(|f| f.edit())
            .is_some_and(|e| e.can_transfer()));
        assert!(reg
            .get("name")
            .and_then(|f| f.edit())
            .is_some_and(|e| e.can_transfer()));
        assert!(reg
            .get("itemdata")
            .and_then(|f| f.edit())
            .is_some_and(|e| !e.can_transfer() && e.can_untag()));
        assert!(reg
            .get("itemfile_type")
            .and_then(|f| f.edit())
            .is_some_and(|e| !e.can_transfer() && !e.can_untag()));
        assert!(matches!(strategy("filename"), Some(EditStrategy::Relocate)));
        assert!(matches!(strategy("path"), Some(EditStrategy::Relocate)));
        assert!(matches!(
            strategy("extension"),
            Some(EditStrategy::Relocate)
        ));
        assert!(matches!(
            strategy("parentdir"),
            Some(EditStrategy::Relocate)
        ));
        assert!(matches!(strategy("mtime"), Some(EditStrategy::SetFileAttr)));
        assert!(matches!(
            strategy("item_kind"),
            Some(EditStrategy::ModifyInjection)
        ));
        assert!(matches!(
            strategy("definition"),
            Some(EditStrategy::ModifyInjection)
        ));
    }

    #[test]
    fn test_write_options_is_interactive() {
        let noconfirm = WriteOptions::noconfirm();
        assert!(!noconfirm.is_interactive());

        let always = WriteOptions::noconfirm().on_confirm(ConfirmMode::Always);
        assert!(always.is_interactive());

        let never = WriteOptions::interactive().on_confirm(ConfirmMode::Never);
        assert!(!never.is_interactive());

        let with_conflict_policy =
            WriteOptions::interactive().on_conflict(ConflictPolicy::Serial);
        assert!(with_conflict_policy.is_interactive());

        let with_hardlink_policy =
            WriteOptions::interactive().on_hardlink(HardlinkPolicy::All);
        assert!(with_hardlink_policy.is_interactive());
    }

    fn dummy_house(item: ItemId, symlinks: usize) -> fs_operate::FsHouse {
        fs_operate::FsHouse {
            item,
            real_path: std::path::PathBuf::from("/tmp/a.txt"),
            symlinks: (0..symlinks)
                .map(|i| std::path::PathBuf::from(format!("/tmp/l{i}")))
                .collect(),
            itemfile_path: std::path::PathBuf::from("/tmp/1.itemfile"),
            crossed: false,
            candidate_names: Vec::new(),
            resolved_name: None,
        }
    }

    fn dummy_delete(item: ItemId) -> fs_operate::FsDelete {
        fs_operate::FsDelete {
            item,
            path: std::path::PathBuf::from("/tmp/d"),
            is_itemfile: false,
        }
    }

    #[test]
    fn test_summarize_fs_outcomes() {
        let f1 = ItemId::Stored(1);
        let f2 = ItemId::Stored(2);
        let d1 = ItemId::Stored(10);
        let empty = std::collections::HashSet::new();

        let single_house = fs_operate::FsOutcome {
            housed: vec![dummy_house(f1, 0)],
            ..Default::default()
        };
        assert_eq!(
            summarize_fs_outcomes(&empty, &[&single_house]),
            (0, vec![f1], 1)
        );

        let house_with_links = fs_operate::FsOutcome {
            housed: vec![dummy_house(f1, 2)],
            ..Default::default()
        };
        assert_eq!(
            summarize_fs_outcomes(&empty, &[&house_with_links]),
            (0, vec![f1], 3)
        );

        let del_itemfile = fs_operate::FsOutcome {
            deleted_itemfiles: vec![fs_operate::FsDeleteItemfile {
                item: f1,
                path: std::path::PathBuf::from("/tmp/1.itemfile"),
                clears_user_itemfile_type: false,
            }],
            ..Default::default()
        };
        assert_eq!(
            summarize_fs_outcomes(&empty, &[&del_itemfile]),
            (1, vec![], 1)
        );

        let partial_unlink = fs_operate::FsOutcome {
            deleted: vec![dummy_delete(f1)],
            ..Default::default()
        };
        assert_eq!(
            summarize_fs_outcomes(&empty, &[&partial_unlink]),
            (1, vec![], 1)
        );

        let actions = vec![write::WriteAction::Delete {
            item: f1,
            kind: ItemKind::File,
            tags: vec![write::DeleteTarget::Type(TagType::Base(SType::ItemId))],
        }];
        let cascade = collect_cascade_delete_items(&actions);
        assert_eq!(
            summarize_fs_outcomes(&cascade, &[&partial_unlink]),
            (1, vec![], 0)
        );

        let dir_actions = vec![write::WriteAction::Delete {
            item: d1,
            kind: ItemKind::File,
            tags: vec![write::DeleteTarget::Type(TagType::Base(SType::ItemId))],
        }];
        let dir_cascade = collect_cascade_delete_items(&dir_actions);
        let dir_outcome = fs_operate::FsOutcome {
            deleted: vec![dummy_delete(d1)],
            ..Default::default()
        };
        let late_outcome = fs_operate::FsOutcome {
            housed: vec![dummy_house(f1, 0), dummy_house(f2, 0)],
            ..Default::default()
        };
        assert_eq!(
            summarize_fs_outcomes(&dir_cascade, &[&dir_outcome, &late_outcome],),
            (1, vec![f1, f2], 2)
        );
    }

    #[test]
    fn format_snapshot_body_formats_projections_and_scalars() {
        let reg = TagRegistry::with_standard();
        let mut p1 = Item::new_empty(ItemId::Volatile(0), ItemKind::Volatile);
        p1.representative = vec![TypedTag::new("project", "alpha")].into();
        p1.item_count = Some(crate::types::Label::other(
            crate::types::Bitical::Integer(2),
        ));
        p1.tags
            .push(TypedTag::new("item", "a.txt#File(1)"), Origin::Builtin);
        p1.tags
            .push(TypedTag::new("item", "b.txt#File(2)"), Origin::Builtin);
        let mut p2 = Item::new_empty(ItemId::Volatile(1), ItemKind::Volatile);
        p2.representative = vec![TypedTag::new("project", "beta")].into();
        p2.item_count = Some(crate::types::Label::other(
            crate::types::Bitical::Integer(1),
        ));
        p2.tags
            .push(TypedTag::new("item", "c.txt#File(3)"), Origin::Builtin);
        let proj_body = format_snapshot_body(&[&p1, &p2], &reg);
        assert_eq!(
            proj_body,
            ":alpha (2 items)\n  a.txt#File(1), b.txt#File(2)\n\
             :beta (1 items)\n  c.txt#File(3)"
        );

        let mut s1 = Item::new_empty(ItemId::Volatile(0), ItemKind::Volatile);
        s1.tags.push(TypedTag::new("value", "42"), Origin::Builtin);
        assert_eq!(format_snapshot_body(&[&s1], &reg), "42");
    }

    #[test]
    fn prepare_result_snapshots_merges_distinct_edit_query_nodes() {
        let reg = TagRegistry::with_standard();
        let mut a = Item::new_empty(ItemId::Volatile(0), ItemKind::Volatile);
        a.representative = vec![TypedTag::new("project", "alpha")].into();
        let mut b = Item::new_empty(ItemId::Volatile(1), ItemKind::Volatile);
        b.representative = vec![TypedTag::new("project", "beta")].into();
        let q1 =
            parse::parse_edit_query("src:a", QueryType::Tag, &reg).unwrap();
        let q2 = parse::parse_edit_query("src:a src:b", QueryType::Tag, &reg)
            .unwrap();
        let out = prepare_result_snapshots(
            vec![(a, Some(q1)), (b, Some(q2))],
            "project:",
            &reg,
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        let nodes = &out[0].1.as_ref().unwrap().nodes;
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn take_late_fs_plan_moves_only_deletes_houses_and_new_villas() {
        let mut fs_plan = fs_operate::FsPlan::default();
        fs_plan.deletes.push(dummy_delete(ItemId::Stored(1)));
        fs_plan.houses.push(dummy_house(ItemId::Stored(2), 0));
        fs_plan.new_villas.push(crate::itemfile::PlannedVilla {
            path: std::path::PathBuf::from("/tmp/villa"),
            drive_root: std::path::PathBuf::from("/tmp"),
            fallback_from_root: false,
        });
        fs_plan.attrs.push(fs_operate::FsAttr {
            item: ItemId::Stored(3),
            from: std::path::PathBuf::from("/tmp/a.txt"),
            attr: crate::tag::FileAttr::Mtime(crate::types::FileTimestamp(0)),
            is_itemfile: false,
        });

        let late = take_late_fs_plan(&mut fs_plan);
        assert_eq!(late.deletes.len(), 1);
        assert_eq!(late.houses.len(), 1);
        assert_eq!(late.new_villas.len(), 1);
        assert!(late.attrs.is_empty());
        assert!(fs_plan.deletes.is_empty());
        assert!(fs_plan.houses.is_empty());
        assert!(fs_plan.new_villas.is_empty());
        assert_eq!(fs_plan.attrs.len(), 1);
    }

    #[test]
    fn prepare_plan_dispatches_all_edit_op_variants() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("files");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        let store = Store::open(dir.path().join("home/db")).unwrap();
        let reg = TagRegistry::with_standard();
        let indexer = crate::indexing::indexer::Indexer::new(&store, &reg);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&root], None, false).unwrap();

        let opts = WriteOptions::noconfirm();
        let mut input = std::io::empty();
        let mut output = Vec::new();
        let mut prompt = confirm::IoConfirmPrompt {
            input: &mut input,
            output: &mut output,
        };
        let mut data_input = ProcessInput { reads_stdin: false };
        let mut supply = Supply::new(&opts, &mut data_input);
        let tag_out = prepare_plan(
            &store,
            &reg,
            EditOp::Tag {
                search_query: "filename:a.txt",
                edit_query: Some("project:alpha"),
            },
            &opts,
            &mut Vec::new(),
            &mut prompt,
            &mut supply,
        )
        .unwrap();
        assert!(matches!(tag_out, PlanOutcome::Ready(_)));

        let untag_out = prepare_plan(
            &store,
            &reg,
            EditOp::Untag {
                search_query: "filename:a.txt",
                tag_query: "project:alpha",
                tag_condition: None,
            },
            &opts,
            &mut Vec::new(),
            &mut prompt,
            &mut supply,
        )
        .unwrap();
        assert!(matches!(untag_out, PlanOutcome::Ready(_)));

        let replace_out = prepare_plan(
            &store,
            &reg,
            EditOp::Replace {
                old: "project:alpha",
                new: "project:beta",
            },
            &opts,
            &mut Vec::new(),
            &mut prompt,
            &mut supply,
        )
        .unwrap();
        match replace_out {
            PlanOutcome::Ready(p) => {
                assert!(p.force_item_skip_scope && p.split_late_fs);
            }
            PlanOutcome::Done(_) => panic!("expected ready"),
        }

        let decal_out = prepare_plan(
            &store,
            &reg,
            EditOp::Decal {
                from: "filename:a.txt",
                type_query: "project:",
                to: "filename:b.txt",
            },
            &opts,
            &mut Vec::new(),
            &mut prompt,
            &mut supply,
        )
        .unwrap();
        assert!(matches!(decal_out, PlanOutcome::Done(_)));
    }
}
