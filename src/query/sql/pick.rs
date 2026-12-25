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
    build_agg, build_aggregation_context, build_chained_comparison_sql,
    build_nest_context, build_nest_match_sql, build_nest_nest_match_sql,
    build_scalar_agg, needs_aggregation_context, needs_nest_context,
    nvalue_rhs_condition, try_dispatch_common, AggregationContext, NestContext,
    ValueRows,
};
use crate::db::{Col, CustomFunc, QueryResultCol, Src};
use crate::query::ast::ComparisonOp;
use crate::query::lens_resolver::{
    DefinitionStorage, ResolvedCalculationNode, ResolvedNode, ResolvedOperand,
};
use crate::query::lens_schema::to_bin_op;
use crate::types::ItemKind;
use sea_query::{Condition, Expr, Query, SelectStatement, SimpleExpr};

// ── Pick 型システム ────────────────────────────────────────────────────────

/// SQL 生成を担当する trait。`SimplePickNode` / `AggPickNode` / `NestPickNode` に実装します。
pub trait BuildPick {
    fn build_pick(&self) -> SelectStatement;
}

/// コンテキスト不要なクエリ用ノード。
pub struct SimplePickNode<'a> {
    pub src: &'a Src,
    pub node: &'a ResolvedNode,
    pub storage: &'a DefinitionStorage,
}

/// 集約コンテキストが必要なクエリ用ノード。
pub struct AggPickNode<'a> {
    pub src: &'a Src,
    pub node: &'a ResolvedNode,
    pub agg_ctx: AggregationContext,
    pub storage: &'a DefinitionStorage,
}

/// 集約コンテキストと Nest コンテキスト両方が必要なクエリ用ノード。
pub struct NestPickNode<'a> {
    pub src: &'a Src,
    pub node: &'a ResolvedNode,
    pub agg_ctx: AggregationContext,
    pub nest_ctx: NestContext,
    pub storage: &'a DefinitionStorage,
}

impl BuildPick for SimplePickNode<'_> {
    fn build_pick(&self) -> SelectStatement {
        build_pick(self.src, self.node, self.storage)
    }
}

impl BuildPick for AggPickNode<'_> {
    fn build_pick(&self) -> SelectStatement {
        build_pick_agg(self.src, self.node, &self.agg_ctx, self.storage)
    }
}

impl BuildPick for NestPickNode<'_> {
    fn build_pick(&self) -> SelectStatement {
        build_pick_nest(
            self.src,
            self.node,
            &self.agg_ctx,
            &self.nest_ctx,
            self.storage,
        )
    }
}

/// ノード種別を保持する enum。型が実行時まで不明な call site 向け。
pub enum PickNode<'a> {
    Simple(SimplePickNode<'a>),
    Aggregation(AggPickNode<'a>),
    Nest(NestPickNode<'a>),
}

impl<'a> PickNode<'a> {
    /// ノードを走査してコンテキストを事前計算し、適切な型で包みます。
    pub fn new(
        src: &'a Src,
        node: &'a ResolvedNode,
        storage: &'a DefinitionStorage,
    ) -> Self {
        if needs_nest_context(node) {
            let agg_ctx = build_aggregation_context(src, node, storage);
            let nest_ctx = build_nest_context(src, node, storage);
            PickNode::Nest(NestPickNode {
                src,
                node,
                agg_ctx,
                nest_ctx,
                storage,
            })
        } else if needs_aggregation_context(node) {
            let agg_ctx = build_aggregation_context(src, node, storage);
            PickNode::Aggregation(AggPickNode {
                src,
                node,
                agg_ctx,
                storage,
            })
        } else {
            PickNode::Simple(SimplePickNode { src, node, storage })
        }
    }

    pub fn node(&self) -> &ResolvedNode {
        match self {
            PickNode::Simple(n) => n.node,
            PickNode::Aggregation(n) => n.node,
            PickNode::Nest(n) => n.node,
        }
    }

    pub fn agg_ctx(&self) -> Option<&AggregationContext> {
        match self {
            PickNode::Simple(_) => None,
            PickNode::Aggregation(n) => Some(&n.agg_ctx),
            PickNode::Nest(n) => Some(&n.agg_ctx),
        }
    }

    pub fn nest_ctx(&self) -> Option<&NestContext> {
        match self {
            PickNode::Simple(_) | PickNode::Aggregation(_) => None,
            PickNode::Nest(n) => Some(&n.nest_ctx),
        }
    }
}

impl BuildPick for PickNode<'_> {
    fn build_pick(&self) -> SelectStatement {
        match self {
            PickNode::Simple(n) => n.build_pick(),
            PickNode::Aggregation(n) => n.build_pick(),
            PickNode::Nest(n) => n.build_pick(),
        }
    }
}

/// コンテキストなしで SQL を生成します（集約・Nest ノードを含まないクエリ向け）。
pub fn build_pick(
    src: &Src,
    node: &ResolvedNode,
    storage: &DefinitionStorage,
) -> SelectStatement {
    node.fold(&|node, child_sqls: Vec<SelectStatement>| {
        match try_dispatch_common(src, node, child_sqls, storage) {
            Ok(sql) => sql,
            Err(_) => unreachable!("build_pick called with aggregation or nest node: use build_pick_agg or build_pick_nest"),
        }
    })
}

/// 事前計算済み `AggregationContext` を使って SQL を生成します。
pub fn build_pick_agg(
    src: &Src,
    node: &ResolvedNode,
    agg_ctx: &AggregationContext,
    storage: &DefinitionStorage,
) -> SelectStatement {
    node.fold(&|node, child_sqls: Vec<SelectStatement>| {
        try_dispatch_common(src, node, child_sqls, storage)
            .ok()
            .or_else(|| try_dispatch_scalar(src, node, agg_ctx, None))
            .expect("build_pick_agg called with nest node: use build_pick_nest")
    })
}

/// 事前計算済み `AggregationContext` と `NestContext` 両方を使って SQL を生成します。
pub fn build_pick_nest(
    src: &Src,
    node: &ResolvedNode,
    agg_ctx: &AggregationContext,
    nest_ctx: &NestContext,
    storage: &DefinitionStorage,
) -> SelectStatement {
    node.fold(&|node, child_sqls: Vec<SelectStatement>| {
        if let Ok(sql) = try_dispatch_common(src, node, child_sqls, storage) {
            return sql;
        }
        if let Some(sql) =
            try_dispatch_scalar(src, node, agg_ctx, Some(nest_ctx))
        {
            return sql;
        }
        match node {
            ResolvedNode::NestMatch {
                keys,
                nvalue,
                op,
                rhs,
                context,
            } => build_nest_match_sql(
                src, keys, nvalue, *op, rhs, context, agg_ctx, nest_ctx,
            ),
            ResolvedNode::ChainedComparison(comparisons) => {
                build_chained_comparison_sql(
                    src,
                    comparisons,
                    agg_ctx,
                    nest_ctx,
                )
            }
            ResolvedNode::NestNestMatch {
                left_keys,
                left_nvalue,
                left_context,
                op,
                right_keys,
                right_nvalue,
                right_context,
            } => build_nest_nest_match_sql(
                src,
                left_keys,
                left_nvalue,
                left_context,
                op,
                right_keys,
                right_nvalue,
                right_context,
                agg_ctx,
                nest_ctx,
            ),
            _ => unreachable!("unexpected node type in build_pick_nest"),
        }
    })
}

/// 集約・算術演算の値と、それらの比較の SQL を生成します。
fn try_dispatch_scalar(
    src: &Src,
    node: &ResolvedNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> Option<SelectStatement> {
    let scalar_agg = |agg| build_scalar_agg(src, agg, agg_ctx, nest_ctx);
    let comparison =
        |operands: &[&ResolvedOperand],
         cond: &dyn Fn(&ValueRows<'_>) -> Condition| {
            let values = ValueRows::new(src, operands, agg_ctx, nest_ctx);
            values.matching_items(cond(&values))
        };
    let sql = match node {
        ResolvedNode::Aggregation(agg) => {
            build_agg(src, agg, agg_ctx, nest_ctx)
        }
        ResolvedNode::AggregationMatch { agg, op, rhs } => {
            build_volatile_match(nvalue_rhs_condition(
                scalar_agg(agg),
                *op,
                rhs,
                agg.is_string_type(),
            ))
        }
        ResolvedNode::AggregationAggregationMatch { left, op, right } => {
            comparison(&[], &|_| {
                compare(scalar_agg(left), *op, scalar_agg(right))
            })
        }
        ResolvedNode::AggregationCalculationMatch { agg, op, calc } => {
            comparison(&operands_of(calc), &|values| {
                compare(scalar_agg(agg), *op, values.calculation_expr(calc))
            })
        }
        ResolvedNode::AggregationTagMatch { agg, op, tag } => {
            comparison(&[tag], &|values| {
                compare(
                    scalar_agg(agg),
                    *op,
                    values.expr(tag, agg.is_string_type()),
                )
            })
        }
        ResolvedNode::CalculationMatch { calc, op, rhs } => {
            let is_string =
                calc.left.is_string_type() && calc.right.is_string_type();
            comparison(&operands_of(calc), &|values| {
                nvalue_rhs_condition(
                    values.calculation_expr(calc),
                    *op,
                    rhs,
                    is_string,
                )
            })
        }
        ResolvedNode::TagCalculationMatch { tag, op, calc } => {
            let is_string = tag.is_string_type()
                && calc.left.is_string_type()
                && calc.right.is_string_type();
            comparison(&[tag, &calc.left, &calc.right], &|values| {
                compare(
                    values.expr(tag, is_string),
                    *op,
                    values.calculation_expr(calc),
                )
            })
        }
        ResolvedNode::CalculationCalculationMatch {
            left_calc,
            op,
            right_calc,
        } => comparison(
            &[operands_of(left_calc), operands_of(right_calc)].concat(),
            &|values| {
                compare(
                    values.calculation_expr(left_calc),
                    *op,
                    values.calculation_expr(right_calc),
                )
            },
        ),
        _ => return None,
    };
    Some(sql)
}

fn operands_of(calc: &ResolvedCalculationNode) -> [&ResolvedOperand; 2] {
    [&calc.left, &calc.right]
}

fn compare(left: SimpleExpr, op: ComparisonOp, right: SimpleExpr) -> Condition {
    Condition::all().add(Expr::expr(left).binary(to_bin_op(op), right))
}

/// アイテムによらない条件が成り立つとき、揮発行を 1 行だけ返す。
fn build_volatile_match(condition: Condition) -> SelectStatement {
    let volatile = || Expr::val(<&'static str>::from(ItemKind::Volatile));
    Query::select()
        .expr_as(Expr::val(0i64), Col::ItemId)
        .expr_as(volatile(), Col::ItemKind)
        .expr_as(volatile(), Col::Type)
        .expr_as(Expr::val(0i64), Col::Rank)
        .expr_as(CustomFunc::list_value([]), QueryResultCol::Tags)
        .cond_where(condition)
        .to_owned()
}
