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

use crate::db::{Col, Pronoun, Src};
use crate::itemdata::{read_itemdata, MAX_ITEMDATA_BYTES};
use crate::itemfile::detect_absent_villa;
use crate::query::ast::{BasicOp, ComparisonOp};
use crate::query::error::{Warning, WarningSink};
use crate::query::fetcher::Fetcher;
use crate::query::lens_resolver::{
    DefinitionStorage, LabelOrder, LabelOrderKey, LabelSetOpKind, ResolvedNode,
    Resolver,
};
use crate::query::sql::{BuildPick, PickNode};
use crate::response::Item;
use crate::types::{
    Bitical, ItemId, ItemKind, Label, Origin, SType, TagType, TypedTag,
};
use anyhow::{bail, Result};
use indexmap::IndexMap;
use sea_query::{PostgresQueryBuilder, Query};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const UNSUPPORTED_COMBINATION: &str =
    "unsupported combination of 'itemdata:' with Projection/Nest query";

/// Stable key across separate `Fetcher::fetch_from_sql` calls.
/// `Volatile` items receive a fresh counter on every fetch, so match them
/// by `(item_kind, raw_repr)` instead of transient `ItemId::Volatile(_)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum MatchKey {
    Stored(i64),
    Volatile { kind: ItemKind, repr: String },
}

pub(crate) fn match_key(item: &Item) -> MatchKey {
    match item.id {
        ItemId::Stored(id) => MatchKey::Stored(id),
        _ => MatchKey::Volatile {
            kind: item.item_kind,
            repr: item.raw_repr(),
        },
    }
}

/// Result of attempting to load `itemdata` for a single candidate item.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoadOutcome {
    /// Readable `text` or `gztext` `Itemfile`.
    Text(String),
    /// Non-Itemfile, `item_kind:item`, or `binary` `Itemfile`.
    NotText,
    /// Absent Villa, corrupt `gztext`, or >16 MiB (warning already emitted).
    Skipped,
}

fn eval_basic_op(op: BasicOp, lhs: &str, rhs: &str) -> Result<bool> {
    match op {
        BasicOp::Eq => crate::itemdata::matches_itemdata_pattern(rhs, lhs),
        BasicOp::Ne => {
            Ok(!crate::itemdata::matches_itemdata_pattern(rhs, lhs)?)
        }
        BasicOp::Gt => Ok(lhs > rhs),
        BasicOp::Ge => Ok(lhs >= rhs),
        BasicOp::Lt => Ok(lhs < rhs),
        BasicOp::Le => Ok(lhs <= rhs),
    }
}

fn eval_itemfile_match(
    op: ComparisonOp,
    rhs: &str,
    loaded: Option<&str>,
) -> Result<bool> {
    let Some(text) = loaded else {
        return Ok(false);
    };
    let basic = match op {
        ComparisonOp::Scalar(b) | ComparisonOp::Label(b) => b,
    };
    eval_basic_op(basic, text, rhs)
}

fn fetch_matching_item_ids(
    conn: &duckdb::Connection,
    src: &Src,
    def_storage: &DefinitionStorage,
    node: &ResolvedNode,
) -> Result<HashSet<MatchKey>> {
    let pick = PickNode::new(src, node, def_storage).build_pick();
    let sql = Query::select()
        .distinct()
        .column(Col::ItemId)
        .from_subquery(pick, Pronoun::Sub)
        .to_owned()
        .to_string(PostgresQueryBuilder);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| row.get::<_, Option<i64>>(0))?;
    let mut out = HashSet::new();
    for r in rows {
        if let Some(id) = r? {
            out.insert(MatchKey::Stored(id));
        }
    }
    Ok(out)
}

/// Pre-evaluates every maximal subtree that does NOT use external storage via
/// SQL so `Or` / `Difference` / `And` mixed with `itemdata:` evaluate cleanly.
fn collect_non_external_matches(
    node: &ResolvedNode,
    base_resolver: &Resolver,
    conn: &duckdb::Connection,
    src: &Src,
    out: &mut HashMap<usize, HashSet<MatchKey>>,
) -> Result<()> {
    if !node.uses_external_storage() {
        let keys = if node.is_projection_recursive() {
            fetch_matching_item_ids(
                conn,
                src,
                &base_resolver.definition_storage,
                node,
            )?
        } else {
            let sub_resolver = base_resolver.with_subquery(node.clone());
            Fetcher::new(&sub_resolver, conn)
                .fetch_from_sql(src, 0, 0)?
                .iter()
                .map(match_key)
                .collect()
        };
        out.insert(node as *const ResolvedNode as usize, keys);
        return Ok(());
    }
    match node {
        ResolvedNode::And(xs) | ResolvedNode::Or(xs) => {
            for x in xs {
                collect_non_external_matches(x, base_resolver, conn, src, out)?;
            }
        }
        ResolvedNode::Difference(a, b) => {
            collect_non_external_matches(a, base_resolver, conn, src, out)?;
            collect_non_external_matches(b, base_resolver, conn, src, out)?;
        }
        ResolvedNode::ItemfileProjection { context: Some(ctx) } => {
            collect_non_external_matches(ctx, base_resolver, conn, src, out)?;
        }
        _ => {}
    }
    Ok(())
}

/// The same items as `node`, with the `itemdata:` conditions of projections
/// outside of them, as SQL cannot evaluate those.
fn lift_external_contexts(node: &ResolvedNode) -> Result<ResolvedNode> {
    if !node.uses_external_storage() {
        return Ok(node.clone());
    }
    let lift_all = |nodes: &[ResolvedNode]| -> Result<Vec<_>> {
        nodes.iter().map(lift_external_contexts).collect()
    };
    let lift = |node: &ResolvedNode| lift_external_contexts(node).map(Box::new);
    Ok(match node {
        ResolvedNode::ItemfileMatch { .. } => node.clone(),
        ResolvedNode::ItemfileProjection { context } => {
            ResolvedNode::ItemfileProjection {
                context: context.as_deref().map(lift).transpose()?,
            }
        }
        ResolvedNode::Nest {
            keys,
            context: Some(context),
            ..
        } => ResolvedNode::And(vec![
            lift_external_contexts(context)?,
            ResolvedNode::Nest {
                keys: keys.clone(),
                nvalue: None,
                context: None,
            },
        ]),
        ResolvedNode::And(nodes) => ResolvedNode::And(lift_all(nodes)?),
        ResolvedNode::Or(nodes)
        | ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Union,
            operands: nodes,
        } => ResolvedNode::Or(lift_all(nodes)?),
        ResolvedNode::Difference(l, r) => {
            ResolvedNode::Difference(lift(l)?, lift(r)?)
        }
        _ => bail!(UNSUPPORTED_COMBINATION),
    })
}

fn evaluable_resolver(
    base: &Resolver,
    resolved: &ResolvedNode,
) -> Result<Resolver> {
    let lifted = lift_external_contexts(resolved)?;
    Ok(if std::ptr::eq(resolved, &base.resolved_query) {
        base.with_subquery_preserving_options(lifted)
    } else {
        base.with_subquery(lifted)
    })
}

struct LazyItemdata<'a> {
    item: &'a Item,
    villas: &'a [PathBuf],
    db_hash: &'a str,
    strict: bool,
    sink: &'a mut dyn WarningSink,
    loaded: Option<LoadOutcome>,
}

impl<'a> LazyItemdata<'a> {
    fn new(
        item: &'a Item,
        villas: &'a [PathBuf],
        db_hash: &'a str,
        strict: bool,
        sink: &'a mut dyn WarningSink,
    ) -> Self {
        Self {
            item,
            villas,
            db_hash,
            strict,
            sink,
            loaded: None,
        }
    }

    fn load(&mut self) -> Result<&LoadOutcome> {
        if self.loaded.is_none() {
            let outcome = load_itemdata_for_item(
                self.item,
                self.villas,
                self.db_hash,
                self.strict,
                self.sink,
            )?;
            self.loaded = Some(outcome);
        }
        Ok(self.loaded.as_ref().expect("just initialized"))
    }

    fn try_load_best_effort(&mut self) -> &LoadOutcome {
        if self.loaded.is_none() {
            let mut discard: Vec<Warning> = Vec::new();
            let outcome = load_itemdata_for_item(
                self.item,
                self.villas,
                self.db_hash,
                false,
                &mut discard,
            )
            // Unreachable when strict == false, but stay fail-closed.
            .unwrap_or(LoadOutcome::Skipped);
            self.loaded = Some(outcome);
        }
        self.loaded.as_ref().expect("just initialized")
    }

    fn take_text(self) -> Option<String> {
        match self.loaded? {
            LoadOutcome::Text(s) => Some(s),
            _ => None,
        }
    }
}

/// Evaluates `node` lazily, reading `itemdata` only when a non-short-circuited
/// external predicate is reached. Returns `Ok(None)` if a needed external read
/// was skipped (absent Villa, corrupt `gztext`, or >16 MiB).
fn eval_resolved_lazy(
    node: &ResolvedNode,
    item: &Item,
    lazy: &mut LazyItemdata<'_>,
    sub_matches: &HashMap<usize, HashSet<MatchKey>>,
) -> Result<Option<bool>> {
    if !node.uses_external_storage() {
        let key = match_key(item);
        return Ok(Some(
            sub_matches
                .get(&(node as *const ResolvedNode as usize))
                .is_some_and(|keys| keys.contains(&key)),
        ));
    }
    match node {
        ResolvedNode::And(xs) => eval_and_lazy(xs, item, lazy, sub_matches),
        ResolvedNode::Or(xs) => eval_or_lazy(xs, item, lazy, sub_matches),
        ResolvedNode::Difference(a, b) => {
            if !b.uses_external_storage() {
                if eval_resolved_lazy(b, item, lazy, sub_matches)? == Some(true)
                {
                    return Ok(Some(false));
                }
                return eval_resolved_lazy(a, item, lazy, sub_matches);
            }
            let Some(left) = eval_resolved_lazy(a, item, lazy, sub_matches)?
            else {
                return Ok(None);
            };
            if !left {
                return Ok(Some(false));
            }
            let Some(right) = eval_resolved_lazy(b, item, lazy, sub_matches)?
            else {
                return Ok(None);
            };
            Ok(Some(!right))
        }
        ResolvedNode::ItemfileMatch { op, label } => match lazy.load()? {
            LoadOutcome::Text(s) => {
                Ok(Some(eval_itemfile_match(*op, &label.as_str(), Some(s))?))
            }
            LoadOutcome::NotText => Ok(Some(false)),
            LoadOutcome::Skipped => Ok(None),
        },
        ResolvedNode::ItemfileProjection { context } => {
            let mut skipped = false;
            if let Some(ctx) = context {
                match eval_resolved_lazy(ctx, item, lazy, sub_matches)? {
                    Some(false) => return Ok(Some(false)),
                    Some(true) => {}
                    None => skipped = true,
                }
            }
            match lazy.load()? {
                LoadOutcome::Text(_) => Ok((!skipped).then_some(true)),
                LoadOutcome::NotText => Ok(Some(false)),
                LoadOutcome::Skipped => Ok(None),
            }
        }
        _ => Ok(Some(false)),
    }
}

fn eval_and_lazy(
    xs: &[ResolvedNode],
    item: &Item,
    lazy: &mut LazyItemdata<'_>,
    sub_matches: &HashMap<usize, HashSet<MatchKey>>,
) -> Result<Option<bool>> {
    // Evaluate non-external children first so we never read itemdata when
    // an indexed predicate already rules the item out.
    let mut skipped = false;
    for pass_external in [false, true] {
        for x in xs {
            if x.uses_external_storage() != pass_external {
                continue;
            }
            match eval_resolved_lazy(x, item, lazy, sub_matches)? {
                Some(false) => return Ok(Some(false)),
                Some(true) => {}
                None => skipped = true,
            }
        }
    }
    Ok((!skipped).then_some(true))
}

fn eval_or_lazy(
    xs: &[ResolvedNode],
    item: &Item,
    lazy: &mut LazyItemdata<'_>,
    sub_matches: &HashMap<usize, HashSet<MatchKey>>,
) -> Result<Option<bool>> {
    // Evaluate non-external children first so matches on indexed branches
    // succeed even when an item's external file is absent or corrupt.
    let mut skipped = false;
    for pass_external in [false, true] {
        for x in xs {
            if x.uses_external_storage() != pass_external {
                continue;
            }
            match eval_resolved_lazy(x, item, lazy, sub_matches)? {
                Some(true) => return Ok(Some(true)),
                Some(false) => {}
                None => skipped = true,
            }
        }
    }
    Ok((!skipped).then_some(false))
}

/// Evaluates a `ResolvedNode` against a candidate item with loaded `itemdata`
/// and pre-evaluated SQL matches for external-storage-free subtrees.
#[cfg(test)]
pub(crate) fn eval_resolved_node(
    node: &ResolvedNode,
    item: &Item,
    loaded: Option<&str>,
    sub_matches: &HashMap<usize, HashSet<MatchKey>>,
) -> Result<bool> {
    if !node.uses_external_storage() {
        let key = match_key(item);
        return Ok(sub_matches
            .get(&(node as *const ResolvedNode as usize))
            .is_some_and(|keys| keys.contains(&key)));
    }
    match node {
        ResolvedNode::And(xs) => {
            for x in xs {
                if !eval_resolved_node(x, item, loaded, sub_matches)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        ResolvedNode::Or(xs) => {
            for x in xs {
                if eval_resolved_node(x, item, loaded, sub_matches)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ResolvedNode::Difference(a, b) => {
            Ok(eval_resolved_node(a, item, loaded, sub_matches)?
                && !eval_resolved_node(b, item, loaded, sub_matches)?)
        }
        ResolvedNode::ItemfileMatch { op, label } => {
            eval_itemfile_match(*op, &label.as_str(), loaded)
        }
        ResolvedNode::ItemfileProjection { context } => {
            if let Some(ctx) = context {
                if !eval_resolved_node(ctx, item, loaded, sub_matches)? {
                    return Ok(false);
                }
            }
            Ok(loaded.is_some())
        }
        _ => Ok(false),
    }
}

fn member_display_name(item: &Item) -> String {
    let raw = item.raw_repr();
    if !raw.is_empty() {
        return raw;
    }
    item.tags
        .entries
        .iter()
        .find(|e| e.typed_tag.tag_type() == TagType::Base(SType::Name))
        .or_else(|| {
            item.tags.entries.iter().find(|e| {
                e.typed_tag.tag_type() == TagType::Base(SType::Definition)
            })
        })
        .or_else(|| {
            item.tags.entries.iter().find(|e| {
                e.typed_tag.tag_type() == TagType::Base(SType::RemovedFilePath)
            })
        })
        .map(|e| e.typed_tag.as_str())
        .unwrap_or_else(|| "unknown".to_string())
}

fn apply_label_order(items: &mut [Item], orders: &[LabelOrder]) {
    if orders.is_empty() {
        return;
    }
    items.sort_by(|a, b| {
        for o in orders {
            let ord = match o.key {
                LabelOrderKey::Label { .. } => a.raw_repr().cmp(&b.raw_repr()),
                LabelOrderKey::Random { seed } => {
                    use std::hash::{Hash, Hasher};
                    let hash_key = |s: &str| {
                        let mut h =
                            std::collections::hash_map::DefaultHasher::new();
                        seed.hash(&mut h);
                        s.hash(&mut h);
                        h.finish()
                    };
                    hash_key(&a.raw_repr()).cmp(&hash_key(&b.raw_repr()))
                }
            };
            let ord = if o.desc { ord.reverse() } else { ord };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
}

fn build_projection_groups(
    grouped: IndexMap<String, Vec<Item>>,
    short: bool,
    orders: &[LabelOrder],
    offset: usize,
    n: usize,
) -> Vec<Item> {
    let mut results: Vec<Item> = grouped
        .into_iter()
        .enumerate()
        .map(|(idx, (text, members))| {
            let mut item = Item::new_empty(
                ItemId::Volatile(idx as u64),
                ItemKind::Volatile,
            );
            item.representative =
                vec![TypedTag::new(SType::Itemdata, text)].into();
            item.item_count =
                Some(Label::other(Bitical::Integer(members.len() as i64)));
            if !short {
                for m in members {
                    let label = format!("{}#{}", member_display_name(&m), m.id);
                    item.tags.push(
                        TypedTag::new("item", Bitical::String(label)),
                        Origin::Builtin,
                    );
                }
            }
            item
        })
        .collect();
    apply_label_order(&mut results, orders);
    let mut sliced: Vec<Item> = results.into_iter().skip(offset).collect();
    if n > 0 && sliced.len() > n + 1 {
        sliced.truncate(n + 1);
    }
    sliced
}

fn merge_projection_group(dst: &mut Item, src: Item) {
    let src_has_itemdata = src
        .representative
        .tags
        .iter()
        .any(|t| t.tag_type() == TagType::Base(SType::Itemdata));
    if src_has_itemdata
        && dst
            .representative
            .tags
            .first()
            .is_some_and(|t| t.tag_type() != TagType::Base(SType::Itemdata))
    {
        let label = dst.representative.tags[0].as_str();
        dst.representative.tags[0] = TypedTag::new(SType::Itemdata, label);
    }
    let mut seen: HashSet<String> = dst
        .tags
        .entries
        .iter()
        .filter(|e| {
            e.typed_tag.tag_type().as_str() == "item"
                && matches!(e.origin, Origin::Builtin)
        })
        .map(|e| e.typed_tag.as_str())
        .collect();
    let dst_count = dst
        .item_count
        .as_ref()
        .and_then(|l| l.as_str().parse::<usize>().ok())
        .unwrap_or(seen.len());
    let mut added = 0usize;
    for e in src.tags.entries {
        if e.typed_tag.tag_type().as_str() == "item"
            && matches!(e.origin, Origin::Builtin)
            && seen.insert(e.typed_tag.as_str())
        {
            dst.tags.push(e.typed_tag, e.origin);
            added += 1;
        }
    }
    let total = seen.len().max(dst_count.saturating_add(added));
    dst.item_count = Some(Label::other(Bitical::Integer(total as i64)));
}

fn combine_label_set_op(
    op: &LabelSetOpKind,
    mut sets: Vec<Vec<Item>>,
    orders: &[LabelOrder],
    offset: usize,
    n: usize,
) -> Vec<Item> {
    if sets.is_empty() {
        return Vec::new();
    }
    let mut results: Vec<Item> = match op {
        LabelSetOpKind::Union => {
            let mut merged: IndexMap<String, Item> = IndexMap::new();
            for group_items in sets {
                for item in group_items {
                    let key = item.raw_repr();
                    match merged.get_mut(&key) {
                        Some(dst) => merge_projection_group(dst, item),
                        None => {
                            merged.insert(key, item);
                        }
                    }
                }
            }
            merged.into_values().collect()
        }
        LabelSetOpKind::Intersect => {
            let first = sets.remove(0);
            let mut rest_maps: Vec<IndexMap<String, Item>> = sets
                .into_iter()
                .map(|v| v.into_iter().map(|i| (i.raw_repr(), i)).collect())
                .collect();
            let mut out = Vec::new();
            for mut item in first {
                let key = item.raw_repr();
                if rest_maps.iter().all(|m| m.contains_key(&key)) {
                    for m in &mut rest_maps {
                        if let Some(other) = m.shift_remove(&key) {
                            merge_projection_group(&mut item, other);
                        }
                    }
                    out.push(item);
                }
            }
            out
        }
        LabelSetOpKind::Except => {
            let first = sets.remove(0);
            let excluded: HashSet<String> =
                sets.into_iter().flatten().map(|i| i.raw_repr()).collect();
            first
                .into_iter()
                .filter(|i| !excluded.contains(&i.raw_repr()))
                .collect()
        }
    };
    for (idx, item) in results.iter_mut().enumerate() {
        item.id = ItemId::Volatile(idx as u64);
    }
    apply_label_order(&mut results, orders);
    let mut sliced: Vec<Item> = results.into_iter().skip(offset).collect();
    if n > 0 && sliced.len() > n + 1 {
        sliced.truncate(n + 1);
    }
    sliced
}

fn column_match_in_item_ids(ids: Vec<i64>) -> ResolvedNode {
    ResolvedNode::ColumnMatchIn {
        target_col: Col::ItemId,
        labels: ids
            .into_iter()
            .map(|id| Label::other(Bitical::Integer(id)))
            .collect(),
    }
}

fn exclude_item_ids_node(ids: Vec<i64>) -> ResolvedNode {
    ResolvedNode::ColumnMatchNotIn {
        target_col: Col::ItemId,
        labels: ids
            .into_iter()
            .map(|id| Label::other(Bitical::Integer(id)))
            .collect(),
    }
}

fn resolve_sql_projection_node(
    fetcher: &Fetcher,
    src: &Src,
    node: &ResolvedNode,
    sink: &mut dyn WarningSink,
) -> Result<Option<ResolvedNode>> {
    if !node.uses_external_storage() {
        return Ok(Some(node.clone()));
    }
    match node {
        ResolvedNode::Nest {
            keys,
            nvalue,
            context,
        } => {
            let new_ctx = match context {
                Some(ctx) if ctx.uses_external_storage() => {
                    let matched = fetch_flat_itemfile_items(
                        fetcher, src, ctx, 0, 0, sink,
                    )?;
                    let ids: Vec<i64> = matched
                        .into_iter()
                        .filter(|i| i.id.is_stored())
                        .map(|i| i.id.as_i64())
                        .collect();
                    if ids.is_empty() {
                        return Ok(None);
                    }
                    Some(Box::new(column_match_in_item_ids(ids)))
                }
                other => other.clone(),
            };
            Ok(Some(ResolvedNode::Nest {
                keys: keys.clone(),
                nvalue: nvalue.clone(),
                context: new_ctx,
            }))
        }
        ResolvedNode::And(xs) => {
            let mut out = Vec::with_capacity(xs.len());
            for x in xs {
                if x.is_projection_recursive() {
                    let Some(resolved_x) =
                        resolve_sql_projection_node(fetcher, src, x, sink)?
                    else {
                        return Ok(None);
                    };
                    out.push(resolved_x);
                } else if x.uses_external_storage() {
                    continue;
                } else {
                    out.push(x.clone());
                }
            }
            if out.is_empty() {
                return Ok(None);
            }
            Ok(Some(if out.len() == 1 {
                out.remove(0)
            } else {
                ResolvedNode::And(out)
            }))
        }
        ResolvedNode::Difference(lhs, rhs) => {
            let Some(mut new_lhs) =
                resolve_sql_projection_node(fetcher, src, lhs, sink)?
            else {
                return Ok(None);
            };
            if rhs.uses_external_storage() {
                let excluded =
                    fetch_flat_itemfile_items(fetcher, src, rhs, 0, 0, sink)?;
                let ids: Vec<i64> = excluded
                    .into_iter()
                    .filter(|i| i.id.is_stored())
                    .map(|i| i.id.as_i64())
                    .collect();
                if !ids.is_empty() {
                    new_lhs.inject_context(exclude_item_ids_node(ids));
                }
                Ok(Some(new_lhs))
            } else {
                Ok(Some(ResolvedNode::Difference(
                    Box::new(new_lhs),
                    rhs.clone(),
                )))
            }
        }
        other => Ok(Some(other.clone())),
    }
}

/// Loads `itemdata` on demand for a single `Itemfile`.
fn load_itemdata_for_item(
    item: &Item,
    registered_villas: &[PathBuf],
    db_hash: &str,
    strict: bool,
    sink: &mut dyn WarningSink,
) -> Result<LoadOutcome> {
    let Some(ip_str) = item.get_tag_value("itemfile") else {
        return Ok(LoadOutcome::NotText);
    };
    let ft = item
        .get_tag_value("itemfile_type")
        .unwrap_or_else(|| "binary".to_string());
    if ft == "binary" {
        return Ok(LoadOutcome::NotText);
    }
    let ip = Path::new(&ip_str);
    if detect_absent_villa(ip, registered_villas, db_hash).is_some() {
        let msg = format!("{}: itemfile {ip:?} is on an absent Villa", item.id);
        if strict {
            bail!("{msg}");
        }
        sink.warn(Warning(msg));
        return Ok(LoadOutcome::Skipped);
    }
    let gz = ft == "gztext";
    match read_itemdata(ip, gz, MAX_ITEMDATA_BYTES) {
        Ok(text) => Ok(LoadOutcome::Text(text)),
        Err(e) => {
            if strict {
                Err(e)
            } else {
                sink.warn(Warning(format!("{}: {e}", item.id)));
                Ok(LoadOutcome::Skipped)
            }
        }
    }
}

/// Attaches loaded `itemdata` text to `item.tags` for edit captures.
fn attach_itemdata(item: &mut Item, text: String) {
    item.tags
        .push(TypedTag::new(SType::Itemdata, text), Origin::File);
}

fn fetch_flat_itemfile_items(
    fetcher: &Fetcher,
    src: &Src,
    resolved: &ResolvedNode,
    n: usize,
    offset: usize,
    sink: &mut dyn WarningSink,
) -> Result<Vec<Item>> {
    let resolver = evaluable_resolver(fetcher.resolver, resolved)?;
    let resolved = &resolver.resolved_query;
    let mut sub_matches = HashMap::new();
    collect_non_external_matches(
        resolved,
        &resolver,
        fetcher.conn,
        src,
        &mut sub_matches,
    )?;
    let candidates = Fetcher::new(&resolver.candidate_resolver(), fetcher.conn)
        .fetch_from_sql(src, 0, 0)?;
    let storage = &fetcher.resolver.itemfile_storage;
    let villas = &storage.villas;
    let db_hash = &storage.db_hash;
    let strict_errors = storage.strict_errors;
    let attach_tags = storage.attach_tags;

    let mut matched = Vec::new();
    for mut item in candidates {
        let mut lazy =
            LazyItemdata::new(&item, villas, db_hash, strict_errors, sink);
        if eval_resolved_lazy(resolved, &item, &mut lazy, &sub_matches)?
            != Some(true)
        {
            continue;
        }
        // When attaching tags, populate itemdata on readable items matched via
        // a short-circuited OR branch without failing on unrelated bad files.
        if attach_tags {
            if lazy.loaded.is_none() {
                lazy.try_load_best_effort();
            }
            if let Some(text) = lazy.take_text() {
                attach_itemdata(&mut item, text);
            }
        }
        matched.push(item);
    }

    let mut results: Vec<Item> = matched.into_iter().skip(offset).collect();
    if n > 0 && results.len() > n + 1 {
        results.truncate(n + 1);
    }
    Ok(results)
}

fn fetch_itemdata_projection(
    fetcher: &Fetcher,
    src: &Src,
    resolved: &ResolvedNode,
    n: usize,
    offset: usize,
    sink: &mut dyn WarningSink,
) -> Result<Vec<Item>> {
    let resolver = evaluable_resolver(fetcher.resolver, resolved)?;
    let resolved = &resolver.resolved_query;
    let mut sub_matches = HashMap::new();
    collect_non_external_matches(
        resolved,
        &resolver,
        fetcher.conn,
        src,
        &mut sub_matches,
    )?;
    let candidates = Fetcher::new(&resolver.candidate_resolver(), fetcher.conn)
        .fetch_from_sql(src, 0, 0)?;
    let storage = &fetcher.resolver.itemfile_storage;
    let villas = &storage.villas;
    let db_hash = &storage.db_hash;
    let strict_errors = storage.strict_errors;

    let mut grouped: IndexMap<String, Vec<Item>> = IndexMap::new();
    for item in candidates {
        let mut lazy =
            LazyItemdata::new(&item, villas, db_hash, strict_errors, sink);
        if eval_resolved_lazy(resolved, &item, &mut lazy, &sub_matches)?
            != Some(true)
        {
            continue;
        }
        if let Some(text) = lazy.take_text() {
            grouped.entry(text).or_default().push(item);
        }
    }

    Ok(build_projection_groups(
        grouped,
        fetcher.resolver.short(),
        fetcher.resolver.label_order(),
        offset,
        n,
    ))
}

fn fetch_label_set_op(
    fetcher: &Fetcher,
    src: &Src,
    label_op: &ResolvedNode,
    n: usize,
    offset: usize,
    sink: &mut dyn WarningSink,
) -> Result<Vec<Item>> {
    let ResolvedNode::LabelSetOp { op, operands } = label_op else {
        unreachable!("expected LabelSetOp");
    };
    let mut sets = Vec::with_capacity(operands.len());
    for operand in operands {
        let sub_resolver = if fetcher.resolver.short() {
            let mut r = fetcher.resolver.with_subquery(operand.clone());
            r = r.with_short(true);
            r
        } else {
            fetcher.resolver.with_subquery(operand.clone())
        };
        let sub_fetcher = Fetcher::new(&sub_resolver, fetcher.conn);
        let items = if operand.uses_external_storage() {
            fetch_itemfile_query(&sub_fetcher, src, 0, 0, sink)?
        } else {
            sub_fetcher.fetch_from_sql(src, 0, 0)?
        };
        sets.push(items);
    }
    Ok(combine_label_set_op(
        op,
        sets,
        fetcher.resolver.label_order(),
        offset,
        n,
    ))
}

fn fetch_sql_projection_with_external_filter(
    fetcher: &Fetcher,
    src: &Src,
    resolved: &ResolvedNode,
    n: usize,
    offset: usize,
    sink: &mut dyn WarningSink,
) -> Result<Vec<Item>> {
    let Some(final_node) =
        resolve_sql_projection_node(fetcher, src, resolved, sink)?
    else {
        return Ok(Vec::new());
    };
    if final_node.uses_external_storage() {
        bail!(UNSUPPORTED_COMBINATION);
    }
    let sub_resolver = fetcher
        .resolver
        .with_subquery_preserving_options(final_node);
    Fetcher::new(&sub_resolver, fetcher.conn).fetch_from_sql(src, n, offset)
}

/// Executes a query that references external `Itemfile` storage (`itemdata:`).
/// Returns up to `n + 1` items when `n > 0` to match `fetch_from_sql`.
pub(crate) fn fetch_itemfile_query(
    fetcher: &Fetcher,
    src: &Src,
    n: usize,
    offset: usize,
    sink: &mut dyn WarningSink,
) -> Result<Vec<Item>> {
    let resolved = &fetcher.resolver.resolved_query;
    if let Some(label_op) = resolved.get_label_set_op() {
        return fetch_label_set_op(fetcher, src, label_op, n, offset, sink);
    }
    if resolved.get_projection() == Some(TagType::Base(SType::Itemdata)) {
        return fetch_itemdata_projection(
            fetcher, src, resolved, n, offset, sink,
        );
    }
    if resolved.get_projection().is_some() {
        return fetch_sql_projection_with_external_filter(
            fetcher, src, resolved, n, offset, sink,
        );
    }
    fetch_flat_itemfile_items(fetcher, src, resolved, n, offset, sink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Col;
    use crate::query::lens_schema::StorageMapping;
    use crate::types::{Label, TagType};

    fn dummy_item(tags: Vec<(&str, &str)>) -> Item {
        let mut item = Item::new_empty(ItemId::Stored(1), ItemKind::File);
        for (t, v) in tags {
            item.tags.push(TypedTag::new(t, v), Origin::User);
        }
        item
    }

    #[test]
    fn eval_resolved_handles_difference_and_match() {
        let item = dummy_item(vec![("project", "A")]);
        let lhs = ResolvedNode::Match {
            tag_type: TagType::from("project"),
            storage: StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: "project".to_string(),
            },
            bitical_type: crate::db::BiticalType::String,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from("A"),
        };
        let diff = ResolvedNode::Difference(
            Box::new(lhs),
            Box::new(ResolvedNode::ItemfileMatch {
                op: ComparisonOp::Label(BasicOp::Eq),
                label: Label::from("*secret*"),
            }),
        );
        let mut sub_matches = HashMap::new();
        if let ResolvedNode::Difference(ref a, _) = diff {
            sub_matches.insert(
                a.as_ref() as *const ResolvedNode as usize,
                HashSet::from([match_key(&item)]),
            );
        }
        assert!(
            eval_resolved_node(&diff, &item, Some("public"), &sub_matches)
                .unwrap()
        );
        assert!(!eval_resolved_node(
            &diff,
            &item,
            Some("top secret"),
            &sub_matches
        )
        .unwrap());

        let exact = ResolvedNode::ItemfileMatch {
            op: ComparisonOp::Scalar(BasicOp::Eq),
            label: Label::from("exact"),
        };
        assert!(
            eval_resolved_node(&exact, &item, Some("exact"), &sub_matches)
                .unwrap()
        );
        assert!(!eval_resolved_node(
            &exact,
            &item,
            Some("other"),
            &sub_matches
        )
        .unwrap());
    }

    #[test]
    fn eval_or_lazy_short_circuits_without_loading_corrupt_itemfile() {
        let dir = tempfile::tempdir().unwrap();
        let bad_file = dir.path().join("bad.gz");
        std::fs::write(&bad_file, b"not gzip").unwrap();
        let item = dummy_item(vec![
            ("project", "SAFE"),
            ("itemfile", &bad_file.to_string_lossy()),
            ("itemfile_type", "gztext"),
        ]);
        let lhs = ResolvedNode::Match {
            tag_type: TagType::from("project"),
            storage: StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: "project".to_string(),
            },
            bitical_type: crate::db::BiticalType::String,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from("SAFE"),
        };
        let node = ResolvedNode::Or(vec![
            ResolvedNode::ItemfileMatch {
                op: ComparisonOp::Label(BasicOp::Eq),
                label: Label::from("*TODO*"),
            },
            lhs,
        ]);
        let mut sub_matches = HashMap::new();
        if let ResolvedNode::Or(ref xs) = node {
            sub_matches.insert(
                &xs[1] as *const ResolvedNode as usize,
                HashSet::from([match_key(&item)]),
            );
        }
        let mut warnings = Vec::new();
        let mut lazy = LazyItemdata::new(&item, &[], "", true, &mut warnings);
        assert_eq!(
            eval_resolved_lazy(&node, &item, &mut lazy, &sub_matches).unwrap(),
            Some(true)
        );
        assert!(lazy.loaded.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn eval_difference_short_circuits_on_true_non_external_rhs() {
        let dir = tempfile::tempdir().unwrap();
        let bad_file = dir.path().join("bad.gz");
        std::fs::write(&bad_file, b"not gzip").unwrap();
        let item = dummy_item(vec![
            ("project", "EXCLUDED"),
            ("itemfile", &bad_file.to_string_lossy()),
            ("itemfile_type", "gztext"),
        ]);
        let rhs = ResolvedNode::Match {
            tag_type: TagType::from("project"),
            storage: StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: "project".to_string(),
            },
            bitical_type: crate::db::BiticalType::String,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from("EXCLUDED"),
        };
        let node = ResolvedNode::Difference(
            Box::new(ResolvedNode::ItemfileMatch {
                op: ComparisonOp::Label(BasicOp::Eq),
                label: Label::from("*TODO*"),
            }),
            Box::new(rhs),
        );
        let mut sub_matches = HashMap::new();
        if let ResolvedNode::Difference(_, ref b) = node {
            sub_matches.insert(
                b.as_ref() as *const ResolvedNode as usize,
                HashSet::from([match_key(&item)]),
            );
        }
        let mut warnings = Vec::new();
        let mut lazy = LazyItemdata::new(&item, &[], "", true, &mut warnings);
        assert_eq!(
            eval_resolved_lazy(&node, &item, &mut lazy, &sub_matches).unwrap(),
            Some(false)
        );
        assert!(lazy.loaded.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn load_itemdata_for_item_fails_closed_when_itemfile_type_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("untyped.bin");
        std::fs::write(&path, b"hello").unwrap();
        let item = dummy_item(vec![("itemfile", &path.to_string_lossy())]);
        let mut warnings = Vec::new();
        let out = load_itemdata_for_item(&item, &[], "", true, &mut warnings)
            .unwrap();
        assert_eq!(out, LoadOutcome::NotText);
        assert!(warnings.is_empty());
    }

    #[test]
    fn build_projection_groups_deduplicates_by_text_with_item_count() {
        let mut a = dummy_item(vec![("name", "a.txt")]);
        a.id = ItemId::Stored(1);
        let mut b = dummy_item(vec![("name", "b.txt")]);
        b.id = ItemId::Stored(2);
        let mut def = Item::new_empty(ItemId::Stored(3), ItemKind::Type);
        def.tags
            .push(TypedTag::new("definition", "size"), Origin::Builtin);
        let mut grouped = IndexMap::new();
        grouped.insert("dup".to_string(), vec![a, b]);
        grouped.insert("one".to_string(), vec![def]);
        let out = build_projection_groups(grouped, false, &[], 0, 0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].raw_repr(), "dup");
        assert_eq!(out[0].item_count.as_ref().unwrap().as_str(), "2");
        let members: Vec<String> = out[0]
            .tags
            .entries
            .iter()
            .filter(|e| e.typed_tag.tag_type().as_str() == "item")
            .map(|e| e.typed_tag.as_str())
            .collect();
        assert_eq!(members, ["a.txt#User(1)", "b.txt#User(2)"]);
        let def_members: Vec<String> = out[1]
            .tags
            .entries
            .iter()
            .filter(|e| e.typed_tag.tag_type().as_str() == "item")
            .map(|e| e.typed_tag.as_str())
            .collect();
        assert_eq!(def_members, ["size#User(3)"]);
    }

    #[test]
    fn combine_label_set_op_handles_union_intersect_and_except() {
        let mk = |lbl: &str, members: &[&str]| {
            let mut item =
                Item::new_empty(ItemId::Volatile(0), ItemKind::Volatile);
            item.representative =
                vec![TypedTag::new(SType::Itemdata, lbl)].into();
            item.item_count =
                Some(Label::other(Bitical::Integer(members.len() as i64)));
            for m in members {
                item.tags.push(
                    TypedTag::new("item", Bitical::String((*m).to_string())),
                    Origin::Builtin,
                );
            }
            item
        };
        let a = vec![mk("x", &["a#1"]), mk("y", &["b#2"])];
        let b = vec![mk("y", &["b#2", "c#3"]), mk("z", &["d#4"])];

        let u = combine_label_set_op(
            &LabelSetOpKind::Union,
            vec![a.clone(), b.clone()],
            &[],
            0,
            0,
        );
        let u_labels: Vec<String> = u.iter().map(Item::raw_repr).collect();
        assert_eq!(u_labels, ["x", "y", "z"]);
        assert_eq!(u[1].item_count.as_ref().unwrap().as_str(), "2");

        let i = combine_label_set_op(
            &LabelSetOpKind::Intersect,
            vec![a.clone(), b.clone()],
            &[],
            0,
            0,
        );
        let i_labels: Vec<String> = i.iter().map(Item::raw_repr).collect();
        assert_eq!(i_labels, ["y"]);
        assert_eq!(i[0].item_count.as_ref().unwrap().as_str(), "2");

        let e = combine_label_set_op(
            &LabelSetOpKind::Except,
            vec![a, b],
            &[],
            0,
            0,
        );
        let e_labels: Vec<String> = e.iter().map(Item::raw_repr).collect();
        assert_eq!(e_labels, ["x"]);
    }

    #[test]
    fn exclude_item_ids_node_uses_single_column_match_not_in() {
        let node = exclude_item_ids_node(vec![10, 20, 30]);
        assert!(matches!(
            node,
            ResolvedNode::ColumnMatchNotIn {
                target_col: Col::ItemId,
                ref labels,
            } if labels.len() == 3
        ));
        let sql =
            PickNode::new(&Src::OneView, &node, &DefinitionStorage::default())
                .build_pick()
                .to_string(PostgresQueryBuilder);
        assert!(sql.contains("NOT IN"), "expected NOT IN SQL: {sql}");
        assert!(!sql.contains("INTERSECT"), "unexpected INTERSECT: {sql}");
    }

    #[test]
    fn intersect_label_set_op_is_symmetric_for_itemdata_tag_type() {
        let mk = |tt: SType, lbl: &str| {
            let mut item =
                Item::new_empty(ItemId::Volatile(0), ItemKind::Volatile);
            item.representative = vec![TypedTag::new(tt, lbl)].into();
            item.item_count = Some(Label::other(Bitical::Integer(1)));
            item.tags.push(
                TypedTag::new("item", Bitical::String("a#1".into())),
                Origin::Builtin,
            );
            item
        };
        let id_first = combine_label_set_op(
            &LabelSetOpKind::Intersect,
            vec![
                vec![mk(SType::Itemdata, "x\ny")],
                vec![mk(SType::Name, "x\ny")],
            ],
            &[],
            0,
            0,
        );
        let other_first = combine_label_set_op(
            &LabelSetOpKind::Intersect,
            vec![
                vec![mk(SType::Name, "x\ny")],
                vec![mk(SType::Itemdata, "x\ny")],
            ],
            &[],
            0,
            0,
        );
        assert_eq!(
            id_first[0].representative.tags[0].tag_type(),
            TagType::Base(SType::Itemdata)
        );
        assert_eq!(
            other_first[0].representative.tags[0].tag_type(),
            TagType::Base(SType::Itemdata)
        );
    }

    #[test]
    fn test_member_display_name_falls_back_to_removed_file_path() {
        let mut item = Item::new_empty(
            ItemId::Stored(42).settle(Origin::File),
            ItemKind::File,
        );
        item.tags.push(
            TypedTag::new(SType::RemovedFilePath, "/tmp/gone.txt"),
            Origin::File,
        );
        assert_eq!(member_display_name(&item), "/tmp/gone.txt");
    }
}
