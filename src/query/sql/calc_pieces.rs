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
    apply_arithmetic_op, build_group_nvalue_sql,
    build_label_grouping_match_cond, build_nest_rows,
    build_resolved_literal_expr, build_scalar_agg, nest_key_alias,
    resolve_proj_operand_parts, same_group, term_alias, AggregationContext,
    NestContext,
};
use crate::db::{BiticalType, Col, CustomFunc, Pronoun::*, Src};
use crate::query::lens_resolver::{ResolvedCalculationNode, ResolvedOperand};
use crate::query::lens_schema::StorageMapping;
use crate::types::Bitical;
use sea_query::{
    Alias, Condition, Expr, ExprTrait, JoinType, Query, SelectStatement,
    SimpleExpr,
};

/// 1 アイテムが持つ値の組を 1 行に 1 組ずつ並べ、その行の上で演算する。
/// 同じ Type への参照は同じ値を指し、異なる Type の値は総当たりで組になる。
/// 集約は、組やアイテムに依存しない 1 つの値として埋め込む。
pub(super) struct ValueRows<'a> {
    src: &'a Src,
    tags: Vec<&'a ResolvedOperand>,
    agg_ctx: &'a AggregationContext,
    nest_ctx: Option<&'a NestContext>,
    group_aggs: Option<Vec<&'a ResolvedOperand>>,
}

impl<'a> ValueRows<'a> {
    pub(super) fn new(
        src: &'a Src,
        operands: &[&'a ResolvedOperand],
        agg_ctx: &'a AggregationContext,
        nest_ctx: Option<&'a NestContext>,
    ) -> Self {
        let mut rows = Self {
            src,
            tags: Vec::new(),
            agg_ctx,
            nest_ctx,
            group_aggs: None,
        };
        for operand in operands {
            rows.collect_tags(operand);
        }
        rows
    }

    /// 式の中の集約を、全体ではなく group ごとに求める。
    pub(super) fn in_groups(
        src: &'a Src,
        operand: &'a ResolvedOperand,
        agg_ctx: &'a AggregationContext,
        nest_ctx: Option<&'a NestContext>,
    ) -> Self {
        let mut rows = Self::new(src, &[operand], agg_ctx, nest_ctx);
        let mut aggs = Vec::new();
        collect_aggregations(operand, &mut aggs);
        rows.group_aggs = Some(aggs);
        rows
    }

    pub(super) fn of_calculation(
        src: &'a Src,
        calc: &'a ResolvedCalculationNode,
        agg_ctx: &'a AggregationContext,
        nest_ctx: Option<&'a NestContext>,
    ) -> Self {
        Self::new(src, &[&calc.left, &calc.right], agg_ctx, nest_ctx)
    }

    fn collect_tags(&mut self, operand: &'a ResolvedOperand) {
        match operand {
            ResolvedOperand::TagRef { .. }
            | ResolvedOperand::LabelGrouping { .. } => {
                if !self.tags.contains(&operand) {
                    self.tags.push(operand);
                }
            }
            ResolvedOperand::Calculation(calc) => {
                self.collect_tags(&calc.left);
                self.collect_tags(&calc.right);
            }
            ResolvedOperand::Literal(_) | ResolvedOperand::Aggregation(_) => {}
        }
    }

    fn is_joined(&self) -> bool {
        self.tags.len() > 1 || self.group_aggs.is_some()
    }

    pub(super) fn item_column(&self, column: Col) -> SimpleExpr {
        if self.is_joined() {
            Expr::col((tag_alias(0), column)).into()
        } else {
            Expr::col(column).into()
        }
    }

    /// 参照する Type のどれかを持たないアイテムは、行に現れない。
    pub(super) fn select(&self) -> SelectStatement {
        let mut stmt = Query::select();
        stmt.distinct();
        match self.tags.as_slice() {
            _ if self.is_joined() => {}
            [] => return stmt.from(self.src).to_owned(),
            [tag, ..] => {
                return stmt
                    .from(self.src)
                    .cond_where(tag_condition(tag))
                    .to_owned();
            }
        }
        let first = match self.tags.first() {
            Some(tag) => self.tag_values(tag),
            None => Query::select()
                .distinct()
                .columns([Col::ItemId, Col::Rank, Col::ItemKind])
                .from(self.src)
                .to_owned(),
        };
        stmt.from_subquery(first, tag_alias(0));
        for (i, tag) in self.tags.iter().enumerate().skip(1) {
            let alias = tag_alias(i);
            stmt.join_subquery(
                JoinType::InnerJoin,
                self.tag_values(tag),
                alias.clone(),
                Expr::col((tag_alias(0), Col::ItemId))
                    .equals((alias, Col::ItemId)),
            );
        }
        stmt
    }

    fn tag_values(&self, tag: &ResolvedOperand) -> SelectStatement {
        Query::select()
            .distinct()
            .columns([Col::ItemId, Col::Rank, Col::ItemKind])
            .expr_as(tag_value(tag), Val)
            .from(self.src)
            .cond_where(tag_condition(tag))
            .to_owned()
    }

    pub(super) fn expr(
        &self,
        operand: &ResolvedOperand,
        is_string: bool,
    ) -> SimpleExpr {
        match operand {
            ResolvedOperand::Literal(label) => {
                let value = build_resolved_literal_expr(label);
                match label.value() {
                    Bitical::Boolean(_) if !is_string => {
                        value.cast_as(BiticalType::Integer).into()
                    }
                    _ => value,
                }
            }
            ResolvedOperand::Aggregation(agg) => match &self.group_aggs {
                Some(aggs) => {
                    let index = aggs
                        .iter()
                        .position(|a| *a == operand)
                        .expect("aggregation must be a part of the operand");
                    Expr::col((term_alias(index), Nvalue)).into()
                }
                None => {
                    build_scalar_agg(self.src, agg, self.agg_ctx, self.nest_ctx)
                }
            },
            ResolvedOperand::Calculation(calc) => self.calculation_expr(calc),
            ResolvedOperand::TagRef { .. }
            | ResolvedOperand::LabelGrouping { .. } => {
                let index =
                    self.tags.iter().position(|tag| *tag == operand).expect(
                        "operand must be one of the operands given to new",
                    );
                let value = if self.is_joined() {
                    Expr::col((tag_alias(index), Val)).into()
                } else {
                    tag_value(operand)
                };
                if is_string {
                    value
                } else {
                    numeric_value(operand, value)
                }
            }
        }
    }

    pub(super) fn calculation_expr(
        &self,
        calc: &ResolvedCalculationNode,
    ) -> SimpleExpr {
        let is_string =
            calc.left.is_string_type() && calc.right.is_string_type();
        apply_arithmetic_op(
            &calc.op,
            self.expr(&calc.left, is_string),
            self.expr(&calc.right, is_string),
            is_string,
        )
    }

    /// 式の値を (item_id, 値) の重複なしの行で返す。
    pub(super) fn item_values(
        &self,
        operand: &ResolvedOperand,
    ) -> SelectStatement {
        let value = self.expr(operand, operand.is_string_type());
        self.select()
            .expr(self.item_column(Col::ItemId))
            .expr_as(value.clone(), Val)
            .and_where(value.is_not_null())
            .to_owned()
    }

    /// 式の値を、アイテムが属する group ごとに (key0.., item_id, 値) の行で返す。
    pub(super) fn group_item_values(
        &self,
        keys: &[&ResolvedOperand],
        operand: &ResolvedOperand,
        scopes: &[SelectStatement],
    ) -> SelectStatement {
        let value = self.expr(operand, operand.is_string_type());
        let mut stmt = self.select();
        stmt.expr(self.item_column(Col::ItemId))
            .expr_as(value.clone(), Val)
            .and_where(value.is_not_null())
            .join_subquery(
                JoinType::InnerJoin,
                build_nest_rows(
                    self.src,
                    keys,
                    None,
                    self.agg_ctx,
                    self.nest_ctx,
                ),
                Pivot,
                Expr::col((Pivot, Col::ItemId))
                    .equals((tag_alias(0), Col::ItemId)),
            );
        for i in 0..keys.len() {
            stmt.column((Pivot, nest_key_alias(i)));
        }
        for (i, agg) in self.group_aggs.iter().flatten().enumerate() {
            stmt.join_subquery(
                JoinType::LeftJoin,
                build_group_nvalue_sql(
                    self.src,
                    keys,
                    agg,
                    scopes,
                    self.agg_ctx,
                    self.nest_ctx,
                ),
                term_alias(i),
                same_group(Pivot, term_alias(i), keys.len()),
            );
        }
        for scope in scopes {
            stmt.and_where(
                Expr::col((Pivot, Col::ItemId)).in_subquery(scope.clone()),
            );
        }
        stmt
    }

    /// 条件を満たす組を 1 つでも持つアイテムを返す。
    pub(super) fn matching_items(&self, cond: Condition) -> SelectStatement {
        let mut stmt = self.select();
        for column in [Col::ItemId, Col::Rank, Col::ItemKind] {
            stmt.expr(self.item_column(column));
        }
        stmt.cond_where(cond).to_owned()
    }
}

fn collect_aggregations<'a>(
    operand: &'a ResolvedOperand,
    found: &mut Vec<&'a ResolvedOperand>,
) {
    match operand {
        ResolvedOperand::Aggregation(_) if !found.contains(&operand) => {
            found.push(operand);
        }
        ResolvedOperand::Calculation(calc) => {
            collect_aggregations(&calc.left, found);
            collect_aggregations(&calc.right, found);
        }
        _ => {}
    }
}

fn tag_alias(index: usize) -> Alias {
    Alias::new(format!("tag{index}"))
}

fn tag_value(tag: &ResolvedOperand) -> SimpleExpr {
    match resolve_proj_operand_parts(tag) {
        Some((_, value)) => value,
        None => Expr::val(0).into(),
    }
}

pub(super) fn tag_condition(tag: &ResolvedOperand) -> Condition {
    let mut cond = Condition::all();
    let Some((tag_type, value)) = resolve_proj_operand_parts(tag) else {
        return cond;
    };
    if let Some(tag_type) = tag_type {
        cond = cond.add(Expr::col(Col::Type).eq(tag_type));
    }
    if let ResolvedOperand::LabelGrouping {
        storage, pattern, ..
    } = tag
    {
        cond = cond.add(build_label_grouping_match_cond(storage, pattern));
    }
    cond.add(value.is_not_null())
}

fn numeric_value(tag: &ResolvedOperand, value: SimpleExpr) -> SimpleExpr {
    match tag {
        ResolvedOperand::TagRef {
            bitical_type: BiticalType::Boolean,
            ..
        } => value.cast_as(BiticalType::Integer).into(),
        ResolvedOperand::TagRef {
            bitical_type: BiticalType::String,
            ..
        }
        | ResolvedOperand::TagRef {
            storage:
                StorageMapping::Basic {
                    column: Col::LabelStr,
                    ..
                },
            ..
        }
        | ResolvedOperand::LabelGrouping { .. } => {
            CustomFunc::try_cast_double(value)
        }
        _ => value,
    }
}
