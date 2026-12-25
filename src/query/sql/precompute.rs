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

use super::{
    label_set_rows, resolve_count_target, AggregationContext, BuildPick,
    NestContext, PickNode,
};
use crate::db::Src;
use crate::query::lens_resolver::{
    DefinitionStorage, ResolvedAggregationNode, ResolvedNode, ResolvedOperand,
};
use sea_query::SelectStatement;

/// クエリに現れる集約と、集計範囲を絞り込むコンテキスト。
#[derive(Default)]
struct Requirements<'a> {
    aggs: Vec<&'a ResolvedAggregationNode>,
    contexts: Vec<&'a ResolvedNode>,
    /// group を絞り込む条件が並ぶ、集約の括弧内のノード。
    filtered_groups: Vec<&'a ResolvedNode>,
}

impl<'a> Requirements<'a> {
    fn of_node(node: &'a ResolvedNode) -> Self {
        let mut found = Self::default();
        found.collect_node(node);
        found
    }

    fn of_operand(operand: &'a ResolvedOperand) -> Self {
        let mut found = Self::default();
        found.collect_operand(operand);
        found
    }

    fn collect_node(&mut self, node: &'a ResolvedNode) {
        for n in node.walk() {
            match n {
                ResolvedNode::Aggregation(agg)
                | ResolvedNode::AggregationMatch { agg, .. }
                | ResolvedNode::AggregationTagMatch { agg, .. } => {
                    self.collect_agg(agg);
                }
                ResolvedNode::AggregationCalculationMatch {
                    agg, calc, ..
                } => {
                    self.collect_agg(agg);
                    self.collect_operands([&calc.left, &calc.right]);
                }
                ResolvedNode::AggregationAggregationMatch {
                    left,
                    right,
                    ..
                } => {
                    self.collect_agg(left);
                    self.collect_agg(right);
                }
                ResolvedNode::Nest {
                    keys,
                    nvalue,
                    context,
                } => {
                    self.collect_operands(keys.iter().chain(nvalue));
                    self.contexts.extend(context.as_deref());
                }
                ResolvedNode::NestMatch {
                    keys,
                    nvalue,
                    context,
                    ..
                } => {
                    self.collect_operands(keys.iter().chain([nvalue]));
                    self.contexts.extend(context.as_deref());
                }
                ResolvedNode::NestNestMatch {
                    left_keys,
                    left_nvalue,
                    left_context,
                    right_keys,
                    right_nvalue,
                    right_context,
                    ..
                } => {
                    self.collect_operands(
                        left_keys
                            .iter()
                            .chain(right_keys)
                            .chain([left_nvalue, right_nvalue]),
                    );
                    self.contexts.extend(left_context.as_deref());
                    self.contexts.extend(right_context.as_deref());
                }
                ResolvedNode::CalculationMatch { calc, .. }
                | ResolvedNode::TagCalculationMatch { calc, .. } => {
                    self.collect_operands([&calc.left, &calc.right]);
                }
                ResolvedNode::CalculationCalculationMatch {
                    left_calc,
                    right_calc,
                    ..
                } => self.collect_operands([
                    &left_calc.left,
                    &left_calc.right,
                    &right_calc.left,
                    &right_calc.right,
                ]),
                _ => {}
            }
        }
    }

    fn collect_agg(&mut self, agg: &'a ResolvedAggregationNode) {
        self.aggs.push(agg);
        let inner = agg.inner_node();
        if agg.aggregated_groups().is_some()
            && inner.narrows_aggregated_groups()
        {
            self.filtered_groups.push(inner);
        }
    }

    fn collect_operands(
        &mut self,
        operands: impl IntoIterator<Item = &'a ResolvedOperand>,
    ) {
        for operand in operands {
            self.collect_operand(operand);
        }
    }

    fn collect_operand(&mut self, operand: &'a ResolvedOperand) {
        match operand {
            ResolvedOperand::Aggregation(agg) => {
                self.collect_agg(agg);
                self.collect_node(agg.inner_node());
            }
            ResolvedOperand::Calculation(calc) => {
                self.collect_operands([&calc.left, &calc.right]);
            }
            ResolvedOperand::Literal(_)
            | ResolvedOperand::TagRef { .. }
            | ResolvedOperand::LabelGrouping { .. } => {}
        }
    }

    fn needs_nest_context(&self) -> bool {
        !self.contexts.is_empty() || !self.filtered_groups.is_empty()
    }

    fn aggregation_context(
        &self,
        src: &Src,
        storage: &DefinitionStorage,
    ) -> AggregationContext {
        let mut ctx = AggregationContext::new();
        for agg in &self.aggs {
            precompute_agg_into(agg, &mut ctx);
        }
        materialize_agg_context(src, &mut ctx, storage);
        ctx
    }

    fn nest_context(
        &self,
        src: &Src,
        storage: &DefinitionStorage,
    ) -> NestContext {
        let mut ctx = NestContext::new();
        for context in &self.contexts {
            precompute_ctx_into(context, &mut ctx);
        }
        for inner in &self.filtered_groups {
            let key = *inner as *const ResolvedNode as usize;
            ctx.context_nodes
                .entry(key)
                .or_insert_with(|| inner.aggregated_group_items());
        }
        materialize_nest_context(src, &mut ctx, storage);
        ctx
    }
}

/// 他のアイテムとの集約を使うかどうかを返します。
/// 使う場合、条件に合うアイテムだけからは同じ結果を計算し直せません。
pub fn uses_aggregation(node: &ResolvedNode) -> bool {
    !Requirements::of_node(node).aggs.is_empty()
}

pub fn needs_aggregation_context(node: &ResolvedNode) -> bool {
    node.walk().into_iter().any(|n| {
        matches!(
            n,
            ResolvedNode::CalculationMatch { .. }
                | ResolvedNode::TagCalculationMatch { .. }
                | ResolvedNode::CalculationCalculationMatch { .. }
                | ResolvedNode::Nest {
                    nvalue: Some(_),
                    ..
                }
        )
    }) || uses_aggregation(node)
}

pub fn build_aggregation_context(
    src: &Src,
    node: &ResolvedNode,
    storage: &DefinitionStorage,
) -> AggregationContext {
    Requirements::of_node(node).aggregation_context(src, storage)
}

pub fn build_aggregation_context_for_operand(
    src: &Src,
    op: &ResolvedOperand,
    storage: &DefinitionStorage,
) -> AggregationContext {
    Requirements::of_operand(op).aggregation_context(src, storage)
}

pub fn needs_nest_context(node: &ResolvedNode) -> bool {
    node.walk().into_iter().any(|n| {
        matches!(
            n,
            ResolvedNode::NestMatch { .. } | ResolvedNode::NestNestMatch { .. }
        )
    }) || Requirements::of_node(node).needs_nest_context()
}

pub fn build_nest_context(
    src: &Src,
    node: &ResolvedNode,
    storage: &DefinitionStorage,
) -> NestContext {
    Requirements::of_node(node).nest_context(src, storage)
}

pub fn build_nest_context_for_operand(
    src: &Src,
    op: &ResolvedOperand,
    storage: &DefinitionStorage,
) -> NestContext {
    Requirements::of_operand(op).nest_context(src, storage)
}

fn precompute_agg_into(
    agg: &ResolvedAggregationNode,
    ctx: &mut AggregationContext,
) {
    let inner = agg.inner_node();
    let key = inner as *const ResolvedNode as usize;

    if matches!(agg, ResolvedAggregationNode::Count(_)) {
        if inner.is_pure_definition() {
            if !ctx.definition_counts.contains_key(&key)
                && !ctx.definition_count_nodes.contains_key(&key)
            {
                ctx.definition_count_nodes
                    .insert(key, inner.definition_branches(false));
            }
            return;
        }
        let branches = inner.definition_branches(true);
        if !branches.is_empty()
            && !ctx.definition_counts.contains_key(&key)
            && !ctx.definition_count_nodes.contains_key(&key)
        {
            ctx.definition_count_nodes.insert(key, branches);
        }
    }

    if let Some((op, operands)) = agg.counted_label_set() {
        if !ctx.agg_inner_sqls.contains_key(&key) {
            ctx.label_set_nodes
                .entry(key)
                .or_insert_with(|| (op.clone(), operands.to_vec()));
        }
        return;
    }

    if agg.aggregated_groups().is_some() {
        return;
    }

    if !ctx.agg_filters.contains_key(&key)
        && !ctx.filter_nodes.contains_key(&key)
    {
        let (_, filter_opt, _) =
            inner.without_unregistered_definitions().extract_agg_parts();
        if let Some(filter) = filter_opt {
            ctx.filter_nodes.insert(key, filter);
        }
    }

    if matches!(agg, ResolvedAggregationNode::Count(_))
        && !ctx.agg_inner_sqls.contains_key(&key)
        && !ctx.inner_nodes.contains_key(&key)
    {
        let items = inner.without_unregistered_definitions();
        let (_, inner_tag_type) = resolve_count_target(&items);
        if inner_tag_type.is_none() {
            ctx.inner_nodes.insert(key, items.into_owned());
        }
    }
}

fn precompute_ctx_into(ctx_node: &ResolvedNode, ctx: &mut NestContext) {
    let key = ctx_node as *const ResolvedNode as usize;
    if !ctx.contexts.contains_key(&key) && !ctx.context_nodes.contains_key(&key)
    {
        ctx.context_nodes.insert(key, ctx_node.clone());
    }
}

fn materialize_nest_context(
    src: &Src,
    ctx: &mut NestContext,
    storage: &DefinitionStorage,
) {
    let nodes: Vec<(usize, ResolvedNode)> = ctx.context_nodes.drain().collect();
    for (key, node) in nodes {
        ctx.contexts
            .insert(key, build_filter_sql(src, &node, storage));
    }
}

fn materialize_agg_context(
    src: &Src,
    ctx: &mut AggregationContext,
    storage: &DefinitionStorage,
) {
    let filter_nodes: Vec<(usize, ResolvedNode)> =
        ctx.filter_nodes.drain().collect();
    for (key, node) in filter_nodes {
        ctx.agg_filters
            .insert(key, build_filter_sql(src, &node, storage));
    }
    let inner_nodes: Vec<(usize, ResolvedNode)> =
        ctx.inner_nodes.drain().collect();
    for (key, node) in inner_nodes {
        ctx.agg_inner_sqls
            .insert(key, build_filter_sql(src, &node, storage));
    }
    for (key, (op, operands)) in ctx.label_set_nodes.drain() {
        let rows = label_set_rows(src, &op, &operands, storage)
            .expect("labels must be selectable");
        ctx.agg_inner_sqls.insert(key, rows);
    }
    for (key, branches) in ctx.definition_count_nodes.drain() {
        let sql =
            crate::query::lens_builder::count_definitions(&branches, storage);
        ctx.definition_counts.insert(key, sql);
    }
}

fn build_filter_sql(
    src: &Src,
    node: &ResolvedNode,
    storage: &DefinitionStorage,
) -> SelectStatement {
    PickNode::new(src, node, storage).build_pick()
}
