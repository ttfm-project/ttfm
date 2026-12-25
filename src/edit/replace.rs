use super::confirm::{ConfirmPrompt, ReplaceSummary, SummaryNotes};
use super::data_source::Supply;
use super::modify::{effective_strategy, resolve_nodes, ResolvedNode};
use super::parse::{parse_edit_query, EditQuery};
use super::search_and_apply_captures::{
    braced_parts, build_pattern, leaf, matched_types, reject_glob,
    search_and_apply_captures, Pattern, TargetCapture,
};
use super::write::WriteAction;
use super::{
    fs_operate, left_unchanged, plan, plan_resolved, retain_untaggable,
    supply_found, EditStrategy, PlanOutcome, PreparedPlan, QueryType,
};
use crate::db::Store;
use crate::query::error::WarningSink;
use crate::query::parser::{
    unescape_glob_string, unescape_string, PestQueryParser, Rule,
};
use crate::response::Item;
use crate::tag::TagRegistry;
use crate::types::{ItemId, Label, SType, TagType, TypedTag};
use crate::util::drop_glob_escapes;
use anyhow::{anyhow, bail, Result};
use pest::iterators::Pair;
use pest::Parser as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

pub(super) struct PendingUntag {
    removals: Vec<(Item, Vec<Removal>)>,
}

impl PendingUntag {
    pub(super) fn into_plan(
        self,
        store: &Store,
        registry: &TagRegistry,
        tag_actions: &[WriteAction],
        fs_skipped: &HashSet<ItemId>,
        skipped: &HashSet<ItemId>,
    ) -> Result<(fs_operate::FsPlan, Vec<WriteAction>)> {
        let adopted = adopted_replaces(tag_actions);
        let untag = self.removals.into_iter().filter_map(|(item, removals)| {
            let skipped_item =
                fs_skipped.contains(&item.id) || skipped.contains(&item.id);
            if skipped_item {
                return None;
            }
            let nodes = replaced(item.id, removals, &adopted);
            Some(Ok((item, nodes)))
        });
        plan_resolved(store, registry, untag, QueryType::Untag, None)
    }
}

pub(super) fn prepare(
    store: &Store,
    registry: &TagRegistry,
    old: &str,
    new: &str,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn ConfirmPrompt,
    supply: &mut Supply,
) -> Result<PlanOutcome> {
    let new_query = parse_edit_query(new, QueryType::Tag, registry)
        .map_err(|e| on("NEW", e))?;
    let [new_node] = new_query.nodes.as_slice() else {
        bail!("NEW must be one TypedTag: '{new}'");
    };
    reject_glob(&new_query).map_err(|e| on("NEW", e))?;
    crate::search::result_shape(store, registry, old)
        .map_err(|e| on("OLD", e))?;
    let target = find_target(old, &mut |q| {
        Ok(crate::search::result_shape(store, registry, q)
            .map_err(|e| on("OLD", e))?
            .returns_items)
    })?;
    if !new_node.tag_type.has_braced() {
        let new_type = TagType::from(new_node.tag_type.value().as_str());
        let new_strategy = registry
            .edit_of(&new_type)
            .map_err(|e| on("NEW", e))?
            .strategy();
        check_new(&new_type, new_strategy)?;
        if let Some(old_type) = target.literal_type() {
            check_pair(registry, &old_type, &new_type, new_strategy)?;
        }
    }
    if let Some(source) = new_query.pending_source() {
        supply.check(source).map_err(|e| on("NEW", e))?;
    }
    let item_edits = search_and_apply_captures(
        store,
        registry,
        old,
        Some(&new_query),
        sink,
    )?;
    let Some(item_edits) =
        supply_found(store, registry, item_edits, supply, prompt)?
    else {
        return Ok(left_unchanged(sink));
    };
    let capture = TargetCapture::new(old, target.span.start)?;
    let removals = untag_edits(
        store,
        registry,
        &target,
        &capture,
        &new_query,
        &item_edits,
    )?;
    let (tag_fs, tag_actions, cast) =
        plan(store, registry, item_edits.clone(), QueryType::Tag, None)?;
    let notes = SummaryNotes {
        cast_info: cast,
        replacing: Some(ReplaceSummary {
            old: old.to_string(),
            new: new.to_string(),
            target: old[target.span.clone()].to_string(),
        }),
        ..Default::default()
    };
    Ok(PlanOutcome::Ready(PreparedPlan {
        fs_plan: tag_fs,
        actions: tag_actions,
        confirm_items: item_edits,
        notes,
        has_skipped: false,
        force_item_skip_scope: true,
        split_late_fs: true,
        pending_untag: Some(PendingUntag { removals }),
    }))
}

pub fn refresh_query(old: &str, new: &str, registry: &TagRegistry) -> String {
    let Ok(target) = find_target(old, &mut |_| Ok(true)) else {
        return old.to_string();
    };
    let Ok(new_query) = parse_edit_query(new, QueryType::Tag, registry) else {
        return old.to_string();
    };
    let is_literal = braced_parts(&new_query).next().is_none()
        && new_query.nodes.iter().all(|n| n.source.is_none());
    if target.right_of_minus || !is_literal {
        return old.to_string();
    }
    substituted(old, &target, new).unwrap_or_else(|| old.to_string())
}

fn substituted(old: &str, target: &ReplaceTarget, new: &str) -> Option<String> {
    let query = format!(
        "{}{new}{}",
        &old[..target.span.start],
        &old[target.span.end..]
    );
    PestQueryParser::parse(Rule::query, &query)
        .is_ok()
        .then_some(query)
}

pub(super) struct TargetLeaf {
    pub pattern: Pattern,
    pub value: String,
    pub quoted: bool,
}

impl TargetLeaf {
    fn from_pair(pair: Pair<Rule>) -> Result<Self> {
        let token = leaf(pair);
        let quoted = token.as_rule() == Rule::quoted_string;
        let raw = token.as_str();
        let text = if quoted {
            unescape_string(&raw[1..raw.len() - 1])?
        } else {
            unescape_glob_string(raw)?
        };
        Ok(Self {
            value: drop_glob_escapes(&text),
            quoted,
            pattern: build_pattern(token, &mut 1)?,
        })
    }

    pub(super) fn is_glob(&self) -> bool {
        !self.pattern.numbers().is_empty()
    }
}

pub(super) struct ReplaceTarget {
    pub ty: TargetLeaf,
    pub label: TargetLeaf,
    pub span: Range<usize>,
    pub right_of_minus: bool,
}

pub(super) struct TargetHit {
    pub tag_type: TagType,
    pub labels: Vec<Label>,
}

impl ReplaceTarget {
    pub(super) fn literal_type(&self) -> Option<TagType> {
        (!self.ty.is_glob()).then(|| TagType::from(self.ty.value.as_str()))
    }

    pub(super) fn hits(
        &self,
        registry: &TagRegistry,
        item: &Item,
    ) -> Result<Vec<TargetHit>> {
        let types = match (self.literal_type(), self.label.is_glob()) {
            (Some(tag_type), false) => {
                let label = registry
                    .edit_of(&tag_type)
                    .and_then(|e| {
                        e.validate(&self.label.value, self.label.quoted)
                    })
                    .map_err(|e| on("OLD", e))?;
                return Ok(vec![TargetHit {
                    tag_type,
                    labels: vec![label],
                }]);
            }
            (Some(tag_type), true) => vec![tag_type],
            (None, _) => matched_types(
                registry,
                item,
                &self.ty.pattern,
                &self.label.pattern,
            )
            .into_iter()
            .filter(|t| *t != TagType::Base(SType::Label))
            .collect(),
        };
        Ok(types
            .into_iter()
            .map(|tag_type| TargetHit {
                labels: self.matching_labels(item, &tag_type),
                tag_type,
            })
            .collect())
    }

    fn matching_labels(&self, item: &Item, tag_type: &TagType) -> Vec<Label> {
        crate::tag::fit_entries(item, tag_type, self.label.pattern.text())
            .into_iter()
            .map(|(t, _)| t.label.clone())
            .collect()
    }
}

impl TargetHit {
    fn tags(&self) -> Vec<String> {
        self.labels
            .iter()
            .map(|l| TypedTag::retag(self.tag_type.clone(), l).to_string())
            .collect()
    }
}

pub(super) struct Unreplaceable {
    reason: String,
    item: ItemId,
    tags: Vec<String>,
}

impl Unreplaceable {
    fn new(reason: anyhow::Error, item: &Item, tags: Vec<String>) -> Self {
        Self {
            reason: reason.to_string(),
            item: item.id,
            tags,
        }
    }
}

fn grouped(errors: Vec<Unreplaceable>) -> String {
    let mut by_reason: BTreeMap<String, BTreeMap<ItemId, Vec<String>>> =
        BTreeMap::new();
    for e in errors {
        by_reason
            .entry(e.reason)
            .or_default()
            .entry(e.item)
            .or_default()
            .extend(e.tags);
    }
    by_reason
        .into_iter()
        .map(|(reason, items)| {
            let items: Vec<String> = items
                .into_iter()
                .map(|(id, mut tags)| {
                    tags.sort();
                    tags.dedup();
                    match tags.as_slice() {
                        [] => id.to_string(),
                        tags => format!("{id} ({})", tags.join(", ")),
                    }
                })
                .collect();
            format!("{reason}: {}", items.join(", "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn on(side: &str, e: anyhow::Error) -> anyhow::Error {
    anyhow!("{side}: {e}")
}

fn top_level_err(part: &str) -> anyhow::Error {
    anyhow!(
        "'{part}' cannot be at the top level of OLD; \
         only TypedTag, '&', '-' and '()' can. \
         Put the other conditions in '()' and the tag to replace outside it, \
         e.g. '(project:A | project:B) & status:wip'"
    )
}

fn factor_of(primary: Pair<Rule>) -> Pair<Rule> {
    primary
        .into_inner()
        .next()
        .unwrap()
        .into_inner()
        .next()
        .unwrap()
}

type Operand<'a> = (Pair<'a, Rule>, bool);

fn split_level<'a>(
    (expr, mut right_of_minus): Operand<'a>,
    tags: &mut Vec<Operand<'a>>,
    groups: &mut Vec<Operand<'a>>,
) -> Result<()> {
    for p in expr.into_inner() {
        match p.as_rule() {
            Rule::ampersand => {}
            Rule::minus => right_of_minus = true,
            Rule::primary => {
                let f = factor_of(p);
                match f.as_rule() {
                    Rule::typed_tag => tags.push((f, right_of_minus)),
                    Rule::expr => groups.push((f, right_of_minus)),
                    _ => return Err(top_level_err(f.as_str())),
                }
            }
            _ => return Err(top_level_err(p.as_str())),
        }
    }
    Ok(())
}

fn check_groups(
    groups: &[Operand],
    returns_items: &mut dyn FnMut(&str) -> Result<bool>,
) -> Result<()> {
    for (g, _) in groups {
        if !returns_items(g.as_str())? {
            bail!("OLD: '({})' must return items", g.as_str());
        }
    }
    Ok(())
}

fn target_of((tag, right_of_minus): Operand) -> Result<ReplaceTarget> {
    let span = tag.as_span().start()..tag.as_span().end();
    let mut inner = tag.into_inner();
    Ok(ReplaceTarget {
        ty: TargetLeaf::from_pair(inner.next().unwrap())?,
        label: TargetLeaf::from_pair(inner.next().unwrap())?,
        span,
        right_of_minus,
    })
}

pub(super) fn find_target(
    old: &str,
    returns_items: &mut dyn FnMut(&str) -> Result<bool>,
) -> Result<ReplaceTarget> {
    let query = PestQueryParser::parse(Rule::query, old)
        .map_err(|e| anyhow!("OLD: {e}"))?
        .next()
        .unwrap();
    let expr = query
        .into_inner()
        .find(|p| p.as_rule() == Rule::expr)
        .ok_or_else(|| top_level_err(old))?;
    let mut level = vec![(expr, false)];
    while !level.is_empty() {
        let mut tags = Vec::new();
        let mut groups = Vec::new();
        for e in level {
            split_level(e, &mut tags, &mut groups)?;
        }
        if let Some(last) = tags.pop() {
            check_groups(&groups, returns_items)?;
            return target_of(last);
        }
        level = groups;
    }
    bail!("OLD has no TypedTag to replace: '{old}'")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    Keep,
    Delete,
}

pub(super) fn check_new(
    new: &TagType,
    new_strategy: EditStrategy,
) -> Result<()> {
    if matches!(
        new_strategy,
        EditStrategy::RemoveOnly | EditStrategy::ModifyInjection
    ) {
        bail!("'{new}' cannot be given by replace");
    }
    Ok(())
}

pub(super) fn check_pair(
    registry: &TagRegistry,
    old: &TagType,
    new: &TagType,
    new_strategy: EditStrategy,
) -> Result<()> {
    let old_edit = registry.edit_of(old).map_err(|e| on("OLD", e))?;
    if matches!(
        old_edit.strategy(),
        EditStrategy::RemoveOnly | EditStrategy::ModifyInjection
    ) {
        bail!("'{old}' cannot be replaced");
    }
    if old == new {
        return Ok(());
    }
    if !old_edit.can_untag() {
        bail!("'{old}' cannot be removed, so it cannot be replaced by '{new}'");
    }
    if matches!(old, TagType::Base(SType::Name | SType::Rank))
        || fs_operate::is_itemfile_edit_type(old)
        || fs_operate::is_itemfile_edit_type(new)
    {
        bail!(
            "'{old}' cannot be replaced by '{new}'; \
             replace it with another '{old}'"
        );
    }
    if old_edit.strategy() == EditStrategy::Relocate
        && (fs_operate::is_fs_strategy(new_strategy)
            || matches!(new, TagType::Base(s) if *s != SType::Name))
    {
        bail!(
            "'{old}' cannot be replaced by '{new}'; \
             replace it with another '{old}'"
        );
    }
    Ok(())
}

pub(super) fn fate(
    old: &TagType,
    new: &TagType,
    new_strategy: EditStrategy,
) -> Fate {
    match (old == new, new_strategy) {
        (
            true,
            EditStrategy::Replace
            | EditStrategy::Relocate
            | EditStrategy::SetFileAttr,
        ) => Fate::Keep,
        _ => Fate::Delete,
    }
}

pub(super) fn untag_nodes(
    registry: &TagRegistry,
    item: &Item,
    target: &ReplaceTarget,
    new_nodes: &[ResolvedNode],
) -> Result<Vec<ResolvedNode>, Vec<Unreplaceable>> {
    let mut errors: Vec<Unreplaceable> = new_nodes
        .iter()
        .filter_map(|n| check_new(&n.tag_type, n.strategy).err())
        .map(|e| Unreplaceable::new(e, item, Vec::new()))
        .collect();
    let hits = target
        .hits(registry, item)
        .map_err(|e| vec![Unreplaceable::new(e, item, Vec::new())])?;
    let new_tags = typed_tags(new_nodes);
    let mut out = Vec::new();
    for hit in hits {
        let pair_errors = pair_errors(registry, item, &hit, new_nodes);
        if !pair_errors.is_empty() {
            errors.extend(pair_errors);
            continue;
        }
        if new_nodes.is_empty() || keeps_target(item, &hit, new_nodes) {
            continue;
        }
        let old_strategy = registry
            .edit_of(&hit.tag_type)
            .map(|e| e.strategy())
            .unwrap();
        out.extend(removed_labels(hit, old_strategy, &new_tags));
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

fn pair_errors(
    registry: &TagRegistry,
    item: &Item,
    hit: &TargetHit,
    new_nodes: &[ResolvedNode],
) -> Vec<Unreplaceable> {
    new_nodes
        .iter()
        .filter_map(|n| {
            check_pair(registry, &hit.tag_type, &n.tag_type, n.strategy).err()
        })
        .map(|e| Unreplaceable::new(e, item, hit.tags()))
        .collect()
}

fn keeps_target(
    item: &Item,
    hit: &TargetHit,
    new_nodes: &[ResolvedNode],
) -> bool {
    new_nodes.iter().any(|n| {
        let strategy = effective_strategy(item, &n.tag_type, n.strategy);
        fate(&hit.tag_type, &n.tag_type, strategy) == Fate::Keep
    })
}

fn removed_labels(
    hit: TargetHit,
    strategy: EditStrategy,
    new_tags: &[TypedTag],
) -> Vec<ResolvedNode> {
    hit.labels
        .into_iter()
        .filter(|l| {
            !new_tags.contains(&TypedTag::retag(hit.tag_type.clone(), l))
        })
        .map(|l| ResolvedNode {
            tag_type: hit.tag_type.clone(),
            label: Some(l),
            strategy,
            source: None,
        })
        .collect()
}

fn typed_tags(nodes: &[ResolvedNode]) -> Vec<TypedTag> {
    nodes
        .iter()
        .filter_map(|n| {
            n.label
                .as_ref()
                .map(|l| TypedTag::retag(n.tag_type.clone(), l))
        })
        .collect()
}

pub(super) struct Removal {
    node: ResolvedNode,
    sources: Vec<TypedTag>,
}

fn sources_of(
    registry: &TagRegistry,
    capture: &TargetCapture,
    new_query: &EditQuery,
    item: &Item,
    node: &ResolvedNode,
) -> Result<Option<Vec<TypedTag>>> {
    let Some(label) = &node.label else {
        return Ok(None);
    };
    let old = TypedTag::retag(node.tag_type.clone(), label);
    capture
        .new_from(registry, item, new_query, &old)?
        .map(|q| {
            Ok(typed_tags(&resolve_nodes(
                Some(&q),
                QueryType::Tag,
                registry,
            )?))
        })
        .transpose()
}

pub(super) fn untag_edits(
    store: &Store,
    registry: &TagRegistry,
    target: &ReplaceTarget,
    capture: &TargetCapture,
    new_query: &EditQuery,
    item_edits: &[(Item, Option<EditQuery>)],
) -> Result<Vec<(Item, Vec<Removal>)>> {
    let mut errors = Vec::new();
    let mut out = Vec::new();
    for (item, q) in item_edits {
        let new_nodes = resolve_nodes(q.as_ref(), QueryType::Tag, registry)
            .map_err(|e| on("NEW", e))?;
        let nodes = match untag_nodes(registry, item, target, &new_nodes) {
            Ok(nodes) => nodes,
            Err(e) => {
                errors.extend(e);
                continue;
            }
        };
        let new_tags = typed_tags(&new_nodes);
        let removals = nodes
            .into_iter()
            .map(|node| {
                let sources =
                    sources_of(registry, capture, new_query, item, &node)?
                        .unwrap_or_else(|| new_tags.clone());
                Ok(Removal { node, sources })
            })
            .collect::<Result<_>>()?;
        out.push((item.clone(), removals));
    }
    if !errors.is_empty() {
        bail!("cannot replace:\n{}", grouped(errors));
    }
    retain_untaggable(store, out)
}

fn adopted_replaces(
    actions: &[WriteAction],
) -> HashMap<(ItemId, TagType), Label> {
    actions
        .iter()
        .flat_map(WriteAction::replaced_tags)
        .map(|(item, t)| ((item, t.tag_type()), t.label.clone()))
        .collect()
}

fn replaced(
    item: ItemId,
    removals: Vec<Removal>,
    adopted: &HashMap<(ItemId, TagType), Label>,
) -> Vec<ResolvedNode> {
    removals
        .into_iter()
        .filter(|r| {
            r.sources.iter().any(|n| {
                adopted
                    .get(&(item, n.tag_type()))
                    .is_none_or(|l| *l == n.label)
            })
        })
        .map(|r| r.node)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::confirm::IoConfirmPrompt;
    use crate::types::{Intrinsic, ItemId, ItemKind, Origin, Rank, Tags};

    fn target(old: &str) -> Result<ReplaceTarget> {
        find_target(old, &mut |_| Ok(true))
    }

    fn pair(old: &str) -> (String, String) {
        let t = target(old).unwrap();
        (t.ty.value, t.label.value)
    }

    #[test]
    fn target_is_the_last_tag_at_the_top_level() {
        for (old, ty, label) in [
            ("project:A", "project", "A"),
            ("filename:a.txt & project:A", "project", "A"),
            ("project:A & (status:wip | status:todo)", "project", "A"),
            ("(project:A & status:wip)", "status", "wip"),
            ("(project:A & status:wip) - archived:yes", "archived", "yes"),
            (
                "((project:A & status:wip) - archived:yes) & status:wip",
                "status",
                "wip",
            ),
            ("(a:1 & b:2) & (c:3 & d:4)", "d", "4"),
            ("(a:1 & (b:2 & c:3)) & ((d:4 & e:5))", "a", "1"),
            ("((a:1 | b:2)) & (c:3)", "c", "3"),
            ("(project:A) & ((status:wip | status:todo))", "project", "A"),
        ] {
            assert_eq!(pair(old), (ty.to_string(), label.to_string()), "{old}");
        }
    }

    #[test]
    fn top_level_holds_only_typed_tags_and_and_minus() {
        for old in [
            "project:A | project:B",
            "(project:A | project:B)",
            "(project:A & status:wip) - size:>1GB",
            "project:",
            "count()",
            "size: * 2",
            "project: -: status:",
            "project: &: status:",
            "(project:A) | (status:wip)",
            "((project:A)) & (size:)",
        ] {
            assert!(target(old).is_err(), "{old}");
        }
    }

    #[test]
    fn parentheses_below_the_top_level_must_return_items() {
        let mut asked = Vec::new();
        find_target("(a:1 & (b:2 | c:3)) & ((d:4 & e:5))", &mut |q| {
            asked.push(q.to_string());
            Ok(true)
        })
        .unwrap();
        assert_eq!(asked, ["b:2 | c:3", "d:4 & e:5"]);
        let rejected = find_target("project:A & (size:)", &mut |_| Ok(false));
        assert!(rejected.is_err());
    }

    #[test]
    fn target_leaves_read_glob_quote_and_escape() {
        let t = target("project:*").unwrap();
        assert!(t.label.is_glob() && !t.ty.is_glob());
        let t = target(r#""pro ject":"A b""#).unwrap();
        assert_eq!(
            (t.ty.value.as_str(), t.label.value.as_str(), t.label.quoted),
            ("pro ject", "A b", true)
        );
        let t = target(r"project:\*").unwrap();
        assert!(!t.label.is_glob());
        assert_eq!(t.label.value, "*");
        assert!(target("*:A").unwrap().ty.is_glob());
    }

    #[test]
    fn substituted_query_must_parse() {
        let old = "project:A & status:wip";
        let t = target(old).unwrap();
        assert_eq!(
            substituted(old, &t, "status:done").as_deref(),
            Some("project:A & status:done")
        );
        assert_eq!(substituted(old, &t, "memo:Sys(1)x"), None);
    }

    #[test]
    fn target_under_a_minus_is_marked_at_every_level() {
        for (old, under) in [
            ("project:A & status:wip", false),
            ("project:A - archived:yes", true),
            ("project:A - archived:yes & status:wip", true),
            (
                "((project:A & status:wip) - archived:yes) & status:wip",
                false,
            ),
            ("(a:1) & (b:2) - (c:3 & d:4)", true),
            ("(a:1 - b:2) & (c:3 & d:4)", false),
            ("(a:1) & (b:2) - ((c:3))", false),
        ] {
            assert_eq!(target(old).unwrap().right_of_minus, under, "{old}");
        }
    }

    fn tt(s: &str) -> TagType {
        TagType::from(s)
    }

    #[test]
    fn check_pair_accepts_replaceable_pairs() {
        let reg = TagRegistry::with_standard();
        for (old, new, s) in [
            ("project", "status", EditStrategy::Append),
            ("project", "project", EditStrategy::Append),
            ("project", "name", EditStrategy::Replace),
            ("project", "filename", EditStrategy::Relocate),
            ("name", "name", EditStrategy::Replace),
            ("rank", "rank", EditStrategy::Replace),
            ("itemdata", "itemdata", EditStrategy::Replace),
            ("itemfile_type", "itemfile_type", EditStrategy::Replace),
            ("extension", "extension", EditStrategy::Relocate),
            ("mtime", "mtime", EditStrategy::SetFileAttr),
            ("path", "path", EditStrategy::Relocate),
            ("path", "project", EditStrategy::Append),
            ("path", "name", EditStrategy::Replace),
        ] {
            assert!(
                check_pair(&reg, &tt(old), &tt(new), s).is_ok(),
                "{old} -> {new}"
            );
        }
    }

    #[test]
    fn check_pair_rejects_unreplaceable_pairs() {
        let reg = TagRegistry::with_standard();
        for (old, new, s) in [
            ("extension", "project", EditStrategy::Append),
            ("filename", "path", EditStrategy::Relocate),
            ("mtime", "project", EditStrategy::Append),
            ("path", "filename", EditStrategy::Relocate),
            ("path", "extension", EditStrategy::Relocate),
            ("path", "mtime", EditStrategy::SetFileAttr),
            ("path", "rank", EditStrategy::Replace),
            ("name", "project", EditStrategy::Append),
            ("name", "rank", EditStrategy::Replace),
            ("name", "filename", EditStrategy::Relocate),
            ("rank", "project", EditStrategy::Append),
            ("rank", "name", EditStrategy::Replace),
            ("rank", "mtime", EditStrategy::SetFileAttr),
            ("itemdata", "status", EditStrategy::Append),
            ("status", "itemdata", EditStrategy::Replace),
            ("itemfile_type", "status", EditStrategy::Append),
            ("path", "itemdata", EditStrategy::Replace),
            ("item_kind", "project", EditStrategy::Append),
            ("item_id", "project", EditStrategy::Append),
            ("size", "project", EditStrategy::Append),
        ] {
            assert!(
                check_pair(&reg, &tt(old), &tt(new), s).is_err(),
                "{old} -> {new}"
            );
        }
    }

    #[test]
    fn check_new_rejects_strategies_replace_cannot_give() {
        assert!(
            check_new(&tt("item_kind"), EditStrategy::ModifyInjection).is_err()
        );
        assert!(check_new(&tt("item_id"), EditStrategy::RemoveOnly).is_err());
        assert!(check_new(&tt("project"), EditStrategy::Append).is_ok());
        assert!(check_new(&tt("path"), EditStrategy::Relocate).is_ok());
    }

    #[test]
    fn only_same_type_single_values_keep_the_target() {
        let keep = [
            ("rank", "rank", EditStrategy::Replace),
            ("itemdata", "itemdata", EditStrategy::Replace),
            ("itemfile_type", "itemfile_type", EditStrategy::Replace),
            ("extension", "extension", EditStrategy::Relocate),
            ("mtime", "mtime", EditStrategy::SetFileAttr),
        ];
        for (old, new, s) in keep {
            assert_eq!(fate(&tt(old), &tt(new), s), Fate::Keep, "{old}");
        }
        let delete = [
            ("project", "project", EditStrategy::Append),
            ("project", "name", EditStrategy::Replace),
            ("path", "project", EditStrategy::Append),
        ];
        for (old, new, s) in delete {
            assert_eq!(fate(&tt(old), &tt(new), s), Fate::Delete, "{old}");
        }
    }

    fn item_with(tags: &[(&str, &str, Origin)]) -> Item {
        let mut t = Tags::new();
        for (ty, label, origin) in tags {
            t.push(TypedTag::new(*ty, *label), *origin);
        }
        Item {
            id: ItemId::Stored(1),
            item_kind: ItemKind::File,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: t,
            item_count: None,
        }
    }

    fn hit_labels(old: &str, item: &Item) -> Vec<(String, Vec<String>)> {
        let reg = TagRegistry::with_standard();
        let mut v: Vec<_> = target(old)
            .unwrap()
            .hits(&reg, item)
            .unwrap()
            .into_iter()
            .map(|h| {
                let labels = h.labels.iter().map(|l| l.as_str()).collect();
                (h.tag_type.to_string(), labels)
            })
            .collect();
        v.sort();
        v
    }

    fn owned(ty: &str, labels: &[&str]) -> (String, Vec<String>) {
        (
            ty.to_string(),
            labels.iter().map(|l| l.to_string()).collect(),
        )
    }

    #[test]
    fn literal_target_gives_its_own_label() {
        let item = item_with(&[]);
        assert_eq!(hit_labels("project:A", &item), [owned("project", &["A"])]);
    }

    #[test]
    fn glob_type_does_not_hit_bare_labels() {
        let item = item_with(&[("project", "A", Origin::User)]);
        assert_eq!(hit_labels("*:A", &item), [owned("project", &["A"])]);
    }

    #[test]
    fn literal_type_hits_even_when_no_label_matches() {
        let item = item_with(&[("status", "A", Origin::User)]);
        assert_eq!(hit_labels("memo:x*", &item), [owned("memo", &[])]);
    }

    #[test]
    fn glob_label_gives_every_matching_label_of_the_type() {
        let item = item_with(&[
            ("project", "A", Origin::User),
            ("project", "B", Origin::User),
            ("status", "A", Origin::User),
        ]);
        assert_eq!(
            hit_labels("project:*", &item),
            [owned("project", &["A", "B"])]
        );
    }

    #[test]
    fn glob_type_gives_every_matched_type() {
        let item = item_with(&[
            ("project", "Alpha", Origin::User),
            ("filename", "Alpha.txt", Origin::File),
        ]);
        let types: Vec<String> = hit_labels("*:Alpha*", &item)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert!(
            types.contains(&"project".to_string())
                && types.contains(&"filename".to_string())
        );
    }

    fn make_type_item_with(name: &str, tags: &[(&str, &str)]) -> Item {
        let mut t = Tags::new();
        for (ty, label) in tags {
            t.push(TypedTag::new(*ty, *label), Origin::User);
        }
        Item {
            id: ItemId::Stored(10),
            item_kind: ItemKind::Type,
            representative: vec![TypedTag::new(SType::Type, name)].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: t,
            item_count: None,
        }
    }

    fn new_node(ty: &str, label: &str) -> ResolvedNode {
        let reg = TagRegistry::with_standard();
        let edit = reg.edit_of(&tt(ty)).unwrap();
        ResolvedNode {
            tag_type: tt(ty),
            label: Some(edit.validate(label, false).unwrap()),
            strategy: edit.strategy(),
            source: None,
        }
    }

    fn untagged(
        old: &str,
        item: &Item,
        new: &[ResolvedNode],
    ) -> Result<Vec<String>, String> {
        let reg = TagRegistry::with_standard();
        Ok(untag_nodes(&reg, item, &target(old).unwrap(), new)
            .map_err(grouped)?
            .into_iter()
            .map(|n| format!("{}:{}", n.tag_type, n.label.unwrap().as_str()))
            .collect())
    }

    #[test]
    fn another_type_untags_the_target() {
        let item = item_with(&[("project", "A", Origin::User)]);
        assert_eq!(
            untagged("project:A", &item, &[new_node("status", "A")]).unwrap(),
            ["project:A"]
        );
    }

    #[test]
    fn same_type_append_spares_the_new_label() {
        let item = item_with(&[
            ("project", "A", Origin::User),
            ("project", "B", Origin::User),
        ]);
        assert_eq!(
            untagged("project:*", &item, &[new_node("project", "B")]).unwrap(),
            ["project:A"]
        );
    }

    #[test]
    fn same_type_single_value_untags_nothing() {
        let item = item_with(&[("rank", "5", Origin::User)]);
        assert!(untagged("rank:5", &item, &[new_node("rank", "10")])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn type_config_on_a_type_item_untags_nothing() {
        let item =
            make_type_item_with("project", &[("bitical_type", "integer")]);
        assert!(untagged(
            "bitical_type:integer",
            &item,
            &[new_node("bitical_type", "double")]
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn item_without_new_untags_nothing() {
        let item = item_with(&[("project", "A", Origin::User)]);
        assert!(untagged("project:A", &item, &[]).unwrap().is_empty());
    }

    #[test]
    fn every_unreplaceable_hit_names_the_item_and_tag() {
        let item = item_with(&[
            ("filename", "Alpha.txt", Origin::File),
            ("stem", "Alpha", Origin::File),
        ]);
        let all = untagged("*:Alpha*", &item, &[new_node("project", "B")])
            .unwrap_err();
        assert!(
            all.contains(&format!("{} (filename:Alpha.txt)", item.id)),
            "{all}"
        );
        assert!(all.contains(&format!("{} (stem:Alpha)", item.id)), "{all}");
    }

    fn removal(label: &str, sources: &[TypedTag]) -> Removal {
        Removal {
            node: ResolvedNode {
                tag_type: tt("project"),
                label: Some(Label::from(label)),
                strategy: EditStrategy::Append,
                source: None,
            },
            sources: sources.to_vec(),
        }
    }

    #[test]
    fn only_removals_behind_an_adopted_new_are_replaced() {
        let id = ItemId::Stored(1);
        let adopted = HashMap::from([((id, tt("name")), Label::from("A"))]);
        let removals = vec![
            removal("A", &[TypedTag::new("name", "A")]),
            removal("B", &[TypedTag::new("name", "B")]),
            removal("C", &[TypedTag::new("status", "C")]),
        ];
        let labels: Vec<String> = replaced(id, removals, &adopted)
            .into_iter()
            .map(|n| n.label.unwrap().as_str().to_string())
            .collect();
        assert_eq!(labels, ["A", "C"]);
    }

    #[test]
    fn new_strategy_is_checked_without_any_hit() {
        let item = item_with(&[]);
        let new = ResolvedNode {
            tag_type: tt("item_kind"),
            label: None,
            strategy: EditStrategy::ModifyInjection,
            source: None,
        };
        assert!(untagged("memo:x*", &item, &[new.clone()]).is_err());
        assert!(untagged("*:x*", &item, &[new]).is_err());
    }

    #[test]
    fn pending_untag_excludes_skipped_and_unadopted_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let reg = TagRegistry::with_standard();
        let item1 = Item {
            id: ItemId::Stored(1),
            ..item_with(&[("project", "A", Origin::User)])
        };
        let item2 = Item {
            id: ItemId::Stored(2),
            ..item_with(&[("project", "B", Origin::User)])
        };
        let item3 = Item {
            id: ItemId::Stored(3),
            ..item_with(&[("project", "C", Origin::User)])
        };
        let pending = PendingUntag {
            removals: vec![
                (
                    item1,
                    vec![
                        removal("A", &[TypedTag::new("name", "A")]),
                        removal("B", &[TypedTag::new("name", "B")]),
                    ],
                ),
                (item2, vec![removal("B", &[TypedTag::new("status", "B")])]),
                (item3, vec![removal("C", &[TypedTag::new("status", "C")])]),
            ],
        };
        let tag_actions = vec![WriteAction::Add {
            item: ItemId::Stored(1),
            kind: ItemKind::File,
            tags: vec![crate::edit::write::TagOp::Replace(TypedTag::new(
                "name", "A",
            ))],
        }];
        let fs_skipped = HashSet::from([ItemId::Stored(2)]);
        let skipped = HashSet::from([ItemId::Stored(3)]);
        let (fs_plan, actions) = pending
            .into_plan(&store, &reg, &tag_actions, &fs_skipped, &skipped)
            .unwrap();
        assert!(
            fs_plan.moves.is_empty()
                && fs_plan.deletes.is_empty()
                && fs_plan.houses.is_empty()
                && fs_plan.issues.is_empty()
        );
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            WriteAction::Delete { item, tags, .. } => {
                assert_eq!(*item, ItemId::Stored(1));
                assert_eq!(tags.len(), 1);
            }
            _ => panic!("expected delete action"),
        }
    }

    #[test]
    fn prepare_marks_replace_plan_flags_and_pending_untag() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("files");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();
        let store = Store::open(dir.path().join("home/db")).unwrap();
        let reg = TagRegistry::with_standard();
        let indexer = crate::indexing::indexer::Indexer::new(&store, &reg);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&root], None, false).unwrap();
        crate::edit::edit(
            &store,
            &reg,
            crate::edit::EditOp::Tag {
                search_query: "filename:a.txt",
                edit_query: Some("project:alpha"),
            },
            crate::edit::WriteOptions::noconfirm(),
            &mut Vec::new(),
        )
        .unwrap();
        let outcome = prepare(
            &store,
            &reg,
            "project:alpha",
            "project:beta",
            &mut Vec::new(),
            &mut IoConfirmPrompt {
                input: &mut std::io::empty(),
                output: &mut std::io::sink(),
            },
            &mut Supply::new(
                &crate::edit::WriteOptions::noconfirm(),
                &mut crate::edit::ProcessInput { reads_stdin: false },
            ),
        )
        .unwrap();
        let crate::edit::PlanOutcome::Ready(plan) = outcome else {
            panic!("expected ready plan");
        };
        assert!(plan.force_item_skip_scope);
        assert!(plan.split_late_fs);
        assert!(plan.pending_untag.is_some());
        assert!(plan.notes.replacing.is_some());
        assert_eq!(plan.confirm_items.len(), 1);
    }
}
