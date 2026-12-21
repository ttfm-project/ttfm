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
    apply_arithmetic_agg, apply_arithmetic_op, build_calculation_eav_expr,
    build_label_grouping_expr, build_label_grouping_expr_for_row,
    build_label_grouping_match_cond, build_label_grouping_match_cond_for_row,
    build_resolved_literal_expr, build_storage_column_expr,
    build_tag_value_agg_expr, coalesce_label_columns_as_string,
    fold_simple_operand, label_to_simple_expr, nvalue_rhs_condition, subquery,
    wrap_to_item_ids, AggregationContext, NestContext,
};
use crate::db::{Col, CustomFunc, Pronoun, Pronoun::*, Src, Tbl};
use crate::query::ast::ArithmeticAggOp;
use crate::query::lens_resolver::{
    ResolvedAggregationNode, ResolvedNode, ResolvedOperand,
};
use crate::query::lens_schema::StorageMapping;
use sea_query::{
    Alias, BinOper, Condition, Expr, ExprTrait, Func, Iden, Query,
    SelectStatement, SimpleExpr,
};

// ── 低レベルユーティリティ ──────────────────────────────────────────────────

/// Count の引数ノードから、カウント対象のカラムと内部タグタイプを決定する。
pub(super) fn resolve_count_target(
    inner: &ResolvedNode,
) -> (Col, Option<String>) {
    inner
        .get_nested_projection()
        .and_then(|op| match op.get_storage() {
            Some(StorageMapping::Basic {
                column, tag_type, ..
            }) => Some((*column, Some(tag_type.clone()))),
            Some(StorageMapping::Fixed(col)) => Some((*col, None)),
            _ => None,
        })
        .unwrap_or((Col::ItemId, None))
}

/// 集約対象ノードから、対象カラムと cond（フィルタ）適用済みの base 式を解決する。
/// `fallback_col` は storage が無い場合の対象カラム
/// （Count は item_id、算術集約は label_int）。
/// `filter_key` で `agg_ctx.agg_filters` を引く（呼び出し側が事前計算したキー）。
fn resolve_agg_base_expr(
    node: &ResolvedNode,
    fallback_col: Col,
    filter_key: usize,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    let (storage, cond, _) = node.extract_agg_parts();
    let col = if let Some(s) = storage {
        match s {
            StorageMapping::Fixed(c) => Col::from(*c),
            StorageMapping::Basic { column, .. } => *column,
            _ => Col::LabelInt,
        }
    } else {
        fallback_col
    };
    if cond.is_some() {
        let pick_q = agg_ctx
            .agg_filters
            .get(&filter_key)
            .expect("filter SQL must be pre-computed")
            .clone();
        let mut pick_ids = Query::select();
        pick_ids.column(Col::ItemId).from_subquery(pick_q, Filter);
        Expr::case(Expr::col(Col::ItemId).in_subquery(pick_ids), Expr::col(col))
            .into()
    } else {
        Expr::col(col).into()
    }
}

/// 事前計算済みの定義枝 distinct 件数 SQL をスカラーサブクエリ式で返す。
fn lookup_definition_count_expr(
    key: usize,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    subquery(
        agg_ctx
            .definition_counts
            .get(&key)
            .expect("definition count SQL must be pre-computed")
            .clone(),
    )
}

/// 定義枝 distinct 件数とアイテム側の count_distinct を合算した式。
fn definition_count_expr(
    items: &ResolvedNode,
    key: usize,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    let definition_expr = lookup_definition_count_expr(key, agg_ctx);
    let items_expr = resolve_agg_base_expr(items, Col::ItemId, key, agg_ctx);
    Expr::expr(definition_expr)
        .binary(BinOper::Add, Expr::expr(items_expr).count_distinct())
}

/// Count(inner) の SimpleExpr を構築する。定義枝（DefinitionRef、Or 経由も含む）を
/// 含む場合は定義枝 distinct 件数を加算する。
fn build_count_expr(
    inner: &ResolvedNode,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    let key = inner as *const ResolvedNode as usize;
    if inner.is_pure_definition() {
        return lookup_definition_count_expr(key, agg_ctx);
    }
    if inner.has_definition_branch() {
        return definition_count_expr(
            &inner.without_unregistered_definitions(),
            key,
            agg_ctx,
        );
    }
    let base_expr = resolve_agg_base_expr(inner, Col::ItemId, key, agg_ctx);
    Expr::expr(base_expr).count_distinct().into()
}

/// プロジェクションオペランドから (カラム, タグ型フィルタ, グループ化式) を抽出する共通ヘルパー
pub(super) fn resolve_proj_operand_parts(
    proj_operand: &ResolvedOperand,
    row_type: Option<Pronoun>,
) -> Option<(Col, Option<String>, SimpleExpr)> {
    match proj_operand {
        ResolvedOperand::TagRef { storage, .. } => match storage {
            StorageMapping::Basic {
                column, tag_type, ..
            } => {
                let col_expr = if *column == Col::LabelStr {
                    crate::query::sql::util::coalesce_label_columns_as_string_for_row(row_type)
                } else if let Some(p) = row_type {
                    Expr::col((p, *column)).into()
                } else {
                    Expr::col(*column).into()
                };
                Some((*column, Some(tag_type.as_str().to_string()), col_expr))
            }
            StorageMapping::Fixed(col) => {
                let col_expr = if let Some(p) = row_type {
                    Expr::col((p, *col)).into()
                } else {
                    Expr::col(*col).into()
                };
                Some((*col, None, col_expr))
            }
            _ => None,
        },
        ResolvedOperand::LabelGrouping {
            tag_type, storage, ..
        } => {
            let expr =
                build_label_grouping_expr_for_row(proj_operand, row_type);
            let tt = match storage {
                StorageMapping::Basic { .. } => {
                    Some(tag_type.as_str().to_string())
                }
                _ => None,
            };
            let col = match storage {
                StorageMapping::Basic { column, .. } => *column,
                StorageMapping::Fixed(c) => *c,
                StorageMapping::Composite => Col::LabelStr,
                StorageMapping::Itemfile => unreachable!(
                    "StorageMapping::Itemfile must be handled by Fetcher, \
                     not SQL builders"
                ),
            };
            Some((col, tt, expr))
        }
        _ => None,
    }
}

/// nvalue サブクエリ結果に item_id をアタッチしてラップします。
pub(super) fn wrap_with_item_id(
    src: &Src,
    agg_sub: SelectStatement,
    proj_operand: &ResolvedOperand,
) -> SelectStatement {
    let Some((_proj_col, proj_tag_type, proj_group_expr)) =
        resolve_proj_operand_parts(proj_operand, Some(View))
    else {
        return SelectStatement::default();
    };
    let mut wrapped = Query::select();
    wrapped
        .column((View, Col::ItemId))
        .expr_as(
            CustomFunc::as_representative(proj_group_expr.clone()),
            Group,
        )
        .column((Agg, Nvalue))
        .from_as(src, View)
        .join_subquery(
            sea_query::JoinType::InnerJoin,
            agg_sub,
            Agg,
            CustomFunc::as_representative(proj_group_expr)
                .eq(Expr::col((Agg, Group))),
        );
    if let Some(tag_type) = &proj_tag_type {
        wrapped.and_where(Expr::col((View, Col::Type)).eq(tag_type.as_str()));
    }
    if let ResolvedOperand::LabelGrouping {
        storage, pattern, ..
    } = proj_operand
    {
        wrapped.cond_where(build_label_grouping_match_cond(storage, pattern));
    }
    wrapped
}

/// 集約関数をSQL式に変換します（算術演算内で使用）。
pub(super) fn agg_expr(
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    match agg {
        ResolvedAggregationNode::Count(inner) => {
            build_count_expr(inner, agg_ctx)
        }
        ResolvedAggregationNode::Arithmetic { op, inner } => {
            let key = inner.as_ref() as *const ResolvedNode as usize;
            let base_expr =
                resolve_agg_base_expr(inner, Col::LabelInt, key, agg_ctx);
            match op {
                ArithmeticAggOp::Sum => Func::sum(base_expr).into(),
                ArithmeticAggOp::Avg => Func::avg(base_expr).into(),
                ArithmeticAggOp::Max => Func::max(base_expr).into(),
                ArithmeticAggOp::Min => Func::min(base_expr).into(),
            }
        }
    }
}

/// 算術演算のオペランドをSQL式に変換します（agg_ctx あり版）。
pub(super) fn build_agg_operand_expr(
    operand: &ResolvedOperand,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    operand.fold(&|op, child_results: Vec<SimpleExpr>| match op {
        ResolvedOperand::Literal(lab) => build_resolved_literal_expr(lab),
        ResolvedOperand::TagRef {
            storage,
            bitical_type,
            ..
        } => build_storage_column_expr(storage, *bitical_type),
        ResolvedOperand::LabelGrouping { .. } => build_label_grouping_expr(op),
        ResolvedOperand::Calculation(calc) => {
            let [left, right]: [SimpleExpr; 2] =
                child_results.try_into().unwrap();
            let is_string =
                calc.left.is_string_type() && calc.right.is_string_type();
            apply_arithmetic_op(&calc.op, left, right, is_string)
        }
        ResolvedOperand::Aggregation(agg) => agg_expr(agg, agg_ctx),
    })
}

/// 算術演算ノードをSQL式に変換します（agg_ctx あり版）。
pub(super) fn build_agg_calc_expr(
    calc: &crate::query::lens_resolver::ResolvedCalculationNode,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    let left_expr = build_agg_operand_expr(&calc.left, agg_ctx);
    let right_expr = build_agg_operand_expr(&calc.right, agg_ctx);
    let is_string = calc.left.is_string_type() && calc.right.is_string_type();
    apply_arithmetic_op(&calc.op, left_expr, right_expr, is_string)
}

/// EAV 構造用のオペランドを集約式として構築します（agg_ctx あり版）。
pub(super) fn build_agg_operand_eav_expr(
    operand: &ResolvedOperand,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    operand.fold(&|op, child_results: Vec<SimpleExpr>| match op {
        ResolvedOperand::Literal(lab) => build_resolved_literal_expr(lab),
        ResolvedOperand::TagRef {
            storage,
            bitical_type,
            ..
        } => build_tag_value_agg_expr(storage, *bitical_type),
        ResolvedOperand::LabelGrouping { .. } => build_label_grouping_expr(op),
        ResolvedOperand::Calculation(calc) => {
            let [left, right]: [SimpleExpr; 2] =
                child_results.try_into().unwrap();
            let is_string =
                calc.left.is_string_type() && calc.right.is_string_type();
            apply_arithmetic_op(&calc.op, left, right, is_string)
        }
        ResolvedOperand::Aggregation(agg) => match agg {
            ResolvedAggregationNode::Arithmetic { inner, .. } => {
                let (_, cond, operand) = inner.extract_agg_parts();
                if operand.is_some() {
                    let base_expr = child_results.into_iter().next().unwrap();
                    if cond.is_some() {
                        let inner_ptr =
                            inner.as_ref() as *const ResolvedNode as usize;
                        let pick_sql = agg_ctx
                            .agg_filters
                            .get(&inner_ptr)
                            .expect("filter SQL must be pre-computed")
                            .clone();
                        let mut sub = Query::select();
                        sub.column(Col::ItemId).from_subquery(pick_sql, Filter);
                        Expr::case(
                            Expr::col(Col::ItemId).in_subquery(sub),
                            base_expr,
                        )
                        .into()
                    } else {
                        base_expr
                    }
                } else {
                    agg_expr(agg, agg_ctx)
                }
            }
            _ => agg_expr(agg, agg_ctx),
        },
    })
}

/// EAV 構造用の算術演算ノードを集約式に変換します（agg_ctx あり版）。
pub(super) fn build_agg_calc_eav_expr(
    calc: &crate::query::lens_resolver::ResolvedCalculationNode,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    let left = build_agg_operand_eav_expr(&calc.left, agg_ctx);
    let right = build_agg_operand_eav_expr(&calc.right, agg_ctx);
    let is_string = calc.left.is_string_type() && calc.right.is_string_type();
    apply_arithmetic_op(&calc.op, left, right, is_string)
}

/// オペランドをサブクエリ形式で構築します。
pub(super) fn build_agg_operand_subquery(
    src: &Src,
    operand: &ResolvedOperand,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    operand.fold(&|op, child_results: Vec<SimpleExpr>| {
        if let Some(expr) = fold_simple_operand(op, child_results) {
            return expr;
        }
        let ResolvedOperand::Aggregation(agg) = op else {
            unreachable!()
        };
        subquery(build_agg(src, agg, agg_ctx))
    })
}

/// Nest コンテキストを参照する集約を含むオペランドをサブクエリ形式で構築します。
pub(super) fn build_agg_operand_subquery_nest(
    src: &Src,
    operand: &ResolvedOperand,
    agg_ctx: &AggregationContext,
    nest_ctx: &NestContext,
) -> SimpleExpr {
    operand.fold(&|op, child_results: Vec<SimpleExpr>| {
        if let Some(expr) = fold_simple_operand(op, child_results) {
            return expr;
        }
        let ResolvedOperand::Aggregation(agg) = op else {
            unreachable!()
        };
        subquery(build_agg_nest(src, agg, agg_ctx, nest_ctx))
    })
}

/// 算術演算ノードをサブクエリ形式で構築します。
pub(super) fn build_agg_calc_subquery(
    src: &Src,
    calc: &crate::query::lens_resolver::ResolvedCalculationNode,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    let left = build_agg_operand_subquery(src, &calc.left, agg_ctx);
    let right = build_agg_operand_subquery(src, &calc.right, agg_ctx);
    let is_string = calc.left.is_string_type() && calc.right.is_string_type();
    apply_arithmetic_op(&calc.op, left, right, is_string)
}

/// Nest コンテキストを参照する集約を含む算術演算ノードをサブクエリ形式で構築します。
pub(super) fn build_agg_calc_subquery_nest(
    src: &Src,
    calc: &crate::query::lens_resolver::ResolvedCalculationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: &NestContext,
) -> SimpleExpr {
    let left =
        build_agg_operand_subquery_nest(src, &calc.left, agg_ctx, nest_ctx);
    let right =
        build_agg_operand_subquery_nest(src, &calc.right, agg_ctx, nest_ctx);
    let is_string = calc.left.is_string_type() && calc.right.is_string_type();
    apply_arithmetic_op(&calc.op, left, right, is_string)
}

/// 算術演算用のオペランドをSQL式に変換します。
/// LabelStr (VARCHAR) は TRY_CAST で DOUBLE に変換されます。
pub(super) fn build_resolved_operand_expr_for_arithmetic(
    operand: &ResolvedOperand,
    agg_ctx: &AggregationContext,
) -> SimpleExpr {
    operand.fold(&|op, child_results: Vec<SimpleExpr>| {
        if op.is_string_type() {
            return build_agg_operand_expr(op, agg_ctx);
        }
        match op {
            ResolvedOperand::Literal(lab) => {
                let expr = build_resolved_literal_expr(lab);
                if matches!(lab.value(), crate::types::Bitical::Boolean(_)) {
                    expr.cast_as(crate::db::BiticalType::Integer).into()
                } else {
                    expr
                }
            }
            ResolvedOperand::TagRef {
                storage,
                bitical_type,
                ..
            } => {
                if *bitical_type == crate::db::BiticalType::Boolean {
                    return build_storage_column_expr(storage, *bitical_type)
                        .cast_as(crate::db::BiticalType::Integer)
                        .into();
                }
                match storage {
                    StorageMapping::Basic { column, .. }
                        if *column == Col::LabelStr =>
                    {
                        CustomFunc::try_cast_double(
                            coalesce_label_columns_as_string(),
                        )
                    }
                    StorageMapping::Basic { column, .. } => {
                        Expr::col(*column).into()
                    }
                    StorageMapping::Fixed(col) => Expr::col(*col).into(),
                    StorageMapping::Composite => {
                        Expr::col(Col::LabelStr).into()
                    }
                    StorageMapping::Itemfile => unreachable!(
                        "StorageMapping::Itemfile must be handled by Fetcher, \
                         not SQL builders"
                    ),
                }
            }
            ResolvedOperand::LabelGrouping { .. } => {
                build_label_grouping_expr(op)
            }
            ResolvedOperand::Calculation(calc) => {
                let [left, right]: [SimpleExpr; 2] =
                    child_results.try_into().unwrap();
                let is_string =
                    calc.left.is_string_type() && calc.right.is_string_type();
                apply_arithmetic_op(&calc.op, left, right, is_string)
            }
            ResolvedOperand::Aggregation(agg) => agg_expr(agg, agg_ctx),
        }
    })
}

/// オペランド内に含まれるタグのキーをすべて抽出します。
pub(super) fn collect_tag_types(
    operand: &ResolvedOperand,
    keys: &mut Vec<String>,
) {
    for op in operand.walk() {
        match op {
            ResolvedOperand::TagRef {
                storage: StorageMapping::Basic { tag_type, .. },
                ..
            } => keys.push(tag_type.clone()),
            ResolvedOperand::Aggregation(agg) => match agg {
                ResolvedAggregationNode::Count(inner) => {
                    let (storage, _, _) = inner.extract_agg_parts();
                    if let Some(StorageMapping::Basic { tag_type, .. }) =
                        storage
                    {
                        keys.push(tag_type.clone());
                    }
                }
                ResolvedAggregationNode::Arithmetic { inner, .. } => {
                    let (storage, _, _) = inner.extract_agg_parts();
                    if let Some(StorageMapping::Basic { tag_type, .. }) =
                        storage
                    {
                        keys.push(tag_type.clone());
                    }
                }
            },
            _ => {}
        }
    }
}

/// オペランド内に含まれるタグ型を HashSet に収集します。
pub(super) fn collect_tag_types_from_operand(
    operand: &ResolvedOperand,
    set: &mut std::collections::HashSet<String>,
) {
    for op in operand.walk() {
        if let ResolvedOperand::TagRef {
            storage: StorageMapping::Basic { tag_type, .. },
            ..
        } = op
        {
            set.insert(tag_type.clone());
        }
    }
}

// ── nvalue SQL ─────────────────────────────────────────────────────────────

/// Nest 文脈での Count(inner) が純定義の場合の nvalue SQL。定義枝 distinct
/// 件数は group に依存しない定数として各 group に付く。
fn build_definition_count_nvalue_sql(
    src: &Src,
    proj_operand: &ResolvedOperand,
    key: usize,
    context: Option<&ResolvedNode>,
    item_scope: Option<SelectStatement>,
    include_item_id: bool,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let Some((_proj_col, proj_tag_type, group_expr)) =
        resolve_proj_operand_parts(proj_operand, None)
    else {
        return SelectStatement::default();
    };
    let mut stmt = Query::select();
    stmt.expr_as(CustomFunc::as_representative(group_expr), Group);
    stmt.expr_as(lookup_definition_count_expr(key, agg_ctx), Nvalue);
    stmt.from(src);
    if let Some(tt) = &proj_tag_type {
        stmt.and_where(Expr::col(Col::Type).eq(tt.as_str()));
    }
    if let ResolvedOperand::LabelGrouping {
        storage, pattern, ..
    } = proj_operand
    {
        stmt.cond_where(build_label_grouping_match_cond(storage, pattern));
    }
    if let Some(scope) = item_scope {
        stmt.and_where(Expr::col(Col::ItemId).in_subquery(scope));
    }
    if let Some(ctx) = context {
        let ctx_ptr = ctx as *const ResolvedNode as usize;
        let context_pick = nest_ctx
            .expect("NestContext required for context lookup")
            .contexts
            .get(&ctx_ptr)
            .expect("context SQL must be pre-computed")
            .clone();
        stmt.and_where(
            Expr::col(Col::ItemId).in_subquery(
                Query::select()
                    .column(Col::ItemId)
                    .from_subquery(context_pick, Ctx)
                    .to_owned(),
            ),
        );
    }
    stmt.group_by_col(Group);

    if include_item_id {
        wrap_with_item_id(src, stmt, proj_operand)
    } else {
        stmt
    }
}

/// Count 集約の nvalue SQL を生成する共通ヘルパー。
pub(super) fn build_count_nvalue_sql(
    src: &Src,
    proj_operand: &ResolvedOperand,
    inner: &ResolvedNode,
    context: Option<&ResolvedNode>,
    item_scope: Option<SelectStatement>,
    include_item_id: bool,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if inner.is_pure_definition() {
        let key = inner as *const ResolvedNode as usize;
        return build_definition_count_nvalue_sql(
            src,
            proj_operand,
            key,
            context,
            item_scope,
            include_item_id,
            agg_ctx,
            nest_ctx,
        );
    }
    let items = inner.without_unregistered_definitions();
    let (count_col, inner_tag_type) = resolve_count_target(&items);
    let mut stmt = Query::select();

    if let Some(tag_type) = inner_tag_type {
        let Some((_proj_col, proj_tag_type, group_expr)) =
            resolve_proj_operand_parts(proj_operand, Some(Proj))
        else {
            return SelectStatement::default();
        };
        stmt.expr_as(CustomFunc::as_representative(group_expr), Group);
        stmt.expr_as(Expr::col((Tags, count_col)).count_distinct(), Nvalue);
        stmt.from_as(src, Proj);
        stmt.join_as(
            sea_query::JoinType::InnerJoin,
            Tbl::OneView,
            Tags,
            Expr::col((Proj, Col::ItemId)).equals((Tags, Col::ItemId)),
        );
        if let Some(tt) = &proj_tag_type {
            stmt.and_where(Expr::col((Proj, Col::Type)).eq(tt.as_str()));
        }
        if let ResolvedOperand::LabelGrouping {
            storage, pattern, ..
        } = proj_operand
        {
            stmt.cond_where(build_label_grouping_match_cond_for_row(
                storage,
                pattern,
                Some(Proj),
            ));
        }
        stmt.and_where(Expr::col((Tags, Col::Type)).eq(tag_type));
        if let Some(scope) = item_scope {
            stmt.and_where(Expr::col((Proj, Col::ItemId)).in_subquery(scope));
        }
        let (_storage, inner_filter, _operand) = items.extract_agg_parts();
        if inner_filter.is_some() {
            let inner_ptr = inner as *const ResolvedNode as usize;
            let filter_pick = agg_ctx
                .agg_filters
                .get(&inner_ptr)
                .expect("filter SQL must be pre-computed")
                .clone();
            stmt.and_where(
                Expr::col((Proj, Col::ItemId)).in_subquery(
                    Query::select()
                        .column(Col::ItemId)
                        .from_subquery(filter_pick, NvFilter)
                        .to_owned(),
                ),
            );
        }
        if let Some(ctx) = context {
            let ctx_ptr = ctx as *const ResolvedNode as usize;
            let context_pick = nest_ctx
                .expect("NestContext required for context lookup")
                .contexts
                .get(&ctx_ptr)
                .expect("context SQL must be pre-computed")
                .clone();
            stmt.and_where(
                Expr::col((Proj, Col::ItemId)).in_subquery(
                    Query::select()
                        .column(Col::ItemId)
                        .from_subquery(context_pick, Ctx)
                        .to_owned(),
                ),
            );
        }
        stmt.group_by_col(Group);
    } else {
        let Some((_proj_col, proj_tag_type, group_expr)) =
            resolve_proj_operand_parts(proj_operand, None)
        else {
            return SelectStatement::default();
        };
        stmt.expr_as(CustomFunc::as_representative(group_expr), Group);
        stmt.expr_as(Expr::col(Col::ItemId).count_distinct(), Nvalue);
        stmt.from(src);
        if let Some(tt) = &proj_tag_type {
            stmt.and_where(Expr::col(Col::Type).eq(tt.as_str()));
        }
        if let ResolvedOperand::LabelGrouping {
            storage, pattern, ..
        } = proj_operand
        {
            stmt.cond_where(build_label_grouping_match_cond(storage, pattern));
        }
        if let Some(scope) = item_scope {
            stmt.and_where(Expr::col(Col::ItemId).in_subquery(scope));
        }
        let inner_ptr = inner as *const ResolvedNode as usize;
        let inner_pick = agg_ctx
            .agg_inner_sqls
            .get(&inner_ptr)
            .expect("inner SQL must be pre-computed")
            .clone();
        stmt.and_where(
            Expr::col(Col::ItemId).in_subquery(
                Query::select()
                    .column(Col::ItemId)
                    .from_subquery(inner_pick, Sub)
                    .to_owned(),
            ),
        );
        if let Some(ctx) = context {
            let ctx_ptr = ctx as *const ResolvedNode as usize;
            let context_pick = nest_ctx
                .expect("NestContext required for context lookup")
                .contexts
                .get(&ctx_ptr)
                .expect("context SQL must be pre-computed")
                .clone();
            stmt.and_where(
                Expr::col(Col::ItemId).in_subquery(
                    Query::select()
                        .column(Col::ItemId)
                        .from_subquery(context_pick, Ctx)
                        .to_owned(),
                ),
            );
        }
        stmt.group_by_col(Group);
    }

    if include_item_id {
        wrap_with_item_id(src, stmt, proj_operand)
    } else {
        stmt
    }
}

/// `operand` が参照する Type が高々 1 つなら、1 行だけで値が決まる。
/// 外側の `None` は、複数の行を突き合わせないと値が決まらないことを表す。
fn row_tag_type(operand: &ResolvedOperand) -> Option<Option<String>> {
    if operand.walk().into_iter().any(|op| {
        matches!(
            op,
            ResolvedOperand::Aggregation(_)
                | ResolvedOperand::LabelGrouping { .. }
        )
    }) {
        return None;
    }
    let mut types = std::collections::HashSet::new();
    collect_tag_types_from_operand(operand, &mut types);
    (types.len() <= 1).then(|| types.into_iter().next())
}

/// 集約の対象になる (item_id, 値) の組を、重複なしで返すサブクエリを構築します。
pub(super) fn build_item_values(
    src: &Src,
    inner: &ResolvedNode,
    context: Option<&ResolvedNode>,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let (_storage, cond, operand) = inner.extract_agg_parts();
    let mut sub = Query::select();
    sub.column(Col::ItemId).from(src);
    match operand {
        None => {
            sub.distinct().expr_as(Expr::val(0), Val);
        }
        Some(operand) => {
            let row_expr =
                build_resolved_operand_expr_for_arithmetic(operand, agg_ctx);
            if let Some(tag_type) = row_tag_type(operand) {
                sub.distinct().expr_as(row_expr, Val);
                if let Some(tag_type) = tag_type {
                    sub.and_where(Expr::col(Col::Type).eq(tag_type));
                }
            } else {
                let mut tag_types = Vec::new();
                collect_tag_types(operand, &mut tag_types);
                let has_aggregation = operand
                    .walk()
                    .into_iter()
                    .any(|op| matches!(op, ResolvedOperand::Aggregation(_)));
                let item_expr = if has_aggregation || operand.is_string_type() {
                    CustomFunc::any_value(row_expr)
                } else {
                    build_agg_operand_eav_expr(operand, agg_ctx)
                };
                sub.expr_as(item_expr, Val).group_by_col(Col::ItemId);
                if !tag_types.is_empty() {
                    sub.and_where(Expr::col(Col::Type).is_in(tag_types));
                }
            }
        }
    }
    if let Some(ctx) = context {
        let ctx_ptr = ctx as *const ResolvedNode as usize;
        sub.and_where(
            Expr::col(Col::ItemId).in_subquery(wrap_to_item_ids(
                nest_ctx
                    .expect("NestContext required for context lookup")
                    .contexts
                    .get(&ctx_ptr)
                    .expect("context SQL must be pre-computed")
                    .clone(),
            )),
        );
    }
    if let Some(_filter_node) = cond {
        let inner_ptr = inner as *const ResolvedNode as usize;
        sub.and_where(
            Expr::col(Col::ItemId).in_subquery(wrap_to_item_ids(
                agg_ctx
                    .agg_filters
                    .get(&inner_ptr)
                    .expect("filter SQL must be pre-computed")
                    .clone(),
            )),
        );
    }
    sub
}

/// 算術集約の nvalue SQL を生成する共通ヘルパー。
fn build_arithmetic_nvalue_sql(
    src: &Src,
    proj_operand: &ResolvedOperand,
    agg: &ResolvedAggregationNode,
    context: Option<&ResolvedNode>,
    item_scope: Option<SelectStatement>,
    include_item_id: bool,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let ResolvedAggregationNode::Arithmetic { op, inner } = agg else {
        unreachable!("count is built by build_count_nvalue_sql")
    };
    let Some((_proj_col, proj_tag_type, group_expr)) =
        resolve_proj_operand_parts(proj_operand, None)
    else {
        return SelectStatement::default();
    };
    let mut groups = Query::select();
    groups
        .distinct()
        .column(Col::ItemId)
        .expr_as(group_expr, Label)
        .from(src);
    if let Some(tt) = &proj_tag_type {
        groups.and_where(Expr::col(Col::Type).eq(tt.as_str()));
    }
    if let ResolvedOperand::LabelGrouping {
        storage, pattern, ..
    } = proj_operand
    {
        groups.cond_where(build_label_grouping_match_cond(storage, pattern));
    }
    if let Some(scope) = item_scope {
        groups.and_where(Expr::col(Col::ItemId).in_subquery(scope));
    }

    let mut stmt = Query::select();
    stmt.expr_as(
        CustomFunc::as_representative(Expr::col((Proj, Label))),
        Group,
    )
    .expr_as(
        apply_arithmetic_agg(
            op,
            Expr::col((Deduped, Val)).into(),
            agg.is_string_type(),
        ),
        Nvalue,
    )
    .from_subquery(groups, Proj)
    .join_subquery(
        sea_query::JoinType::InnerJoin,
        build_item_values(src, inner, context, agg_ctx, nest_ctx),
        Deduped,
        Expr::col((Proj, Col::ItemId)).equals((Deduped, Col::ItemId)),
    )
    .group_by_col((Proj, Label));
    if include_item_id {
        wrap_with_item_id(src, stmt, proj_operand)
    } else {
        stmt
    }
}

/// nvalue サブクエリ（スタンドアロン版）。
pub(super) fn build_nvalue_standalone_subquery(
    src: &Src,
    proj_operand: &ResolvedOperand,
    nvalue: &ResolvedOperand,
    context: Option<&ResolvedNode>,
    include_item_id: bool,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let Some((_proj_col, proj_tag_type, group_expr)) =
        resolve_proj_operand_parts(proj_operand, Some(Proj))
    else {
        return SelectStatement::default();
    };

    nvalue.fold(&|op, child_results: Vec<SelectStatement>| match op {
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(inner)) => {
            build_count_nvalue_sql(
                src,
                proj_operand,
                inner,
                context,
                None,
                include_item_id,
                agg_ctx,
                nest_ctx,
            )
        }
        ResolvedOperand::Aggregation(agg) => build_arithmetic_nvalue_sql(
            src,
            proj_operand,
            agg,
            context,
            None,
            include_item_id,
            agg_ctx,
            nest_ctx,
        ),
        ResolvedOperand::Literal(label) => {
            let val = label_to_simple_expr(label);
            let mut stmt = Query::select();
            stmt.expr_as(
                CustomFunc::as_representative(group_expr.clone()),
                Group,
            );
            stmt.expr_as(val, Nvalue);
            stmt.from_as(src, Proj);
            if let Some(tt) = &proj_tag_type {
                stmt.and_where(Expr::col((Proj, Col::Type)).eq(tt.as_str()));
            }
            if let ResolvedOperand::LabelGrouping {
                storage, pattern, ..
            } = proj_operand
            {
                stmt.cond_where(build_label_grouping_match_cond(
                    storage, pattern,
                ));
            }
            if include_item_id {
                stmt.column((Proj, Col::ItemId));
                stmt.group_by_col(Group);
                stmt.group_by_col((Proj, Col::ItemId));
            } else {
                stmt.group_by_col(Group);
            }
            stmt
        }
        ResolvedOperand::Calculation(calc) => {
            let [sub_l, sub_r]: [SelectStatement; 2] =
                child_results.try_into().unwrap();
            let is_string =
                calc.left.is_string_type() && calc.right.is_string_type();
            let r_nvalue_expr: SimpleExpr = if is_string {
                Func::coalesce([
                    Expr::col((R, Nvalue)).into(),
                    Expr::val("").into(),
                ])
                .into()
            } else {
                Func::coalesce([
                    Expr::col((R, Nvalue)).into(),
                    Expr::val(0.0f64).into(),
                ])
                .into()
            };
            let mut stmt = Query::select();
            stmt.expr_as(Expr::col((L, Group)), Group);
            stmt.expr_as(
                apply_arithmetic_op(
                    &calc.op,
                    Expr::col((L, Nvalue)).into(),
                    r_nvalue_expr,
                    is_string,
                ),
                Nvalue,
            );
            if include_item_id {
                stmt.column((L, Col::ItemId));
            }
            stmt.from_subquery(sub_l, L);
            if include_item_id {
                stmt.join_subquery(
                    sea_query::JoinType::LeftJoin,
                    sub_r,
                    R,
                    Expr::col((L, Col::ItemId)).eq(Expr::col((R, Col::ItemId))),
                );
            } else {
                stmt.join_subquery(
                    sea_query::JoinType::LeftJoin,
                    sub_r,
                    R,
                    Expr::col((L, Group)).eq(Expr::col((R, Group))),
                );
            }
            let mut outer = Query::select();
            outer.column(Group).column(Nvalue);
            if include_item_id {
                outer.column(Col::ItemId);
            }
            outer.from_subquery(stmt, Sub).to_owned()
        }
        ResolvedOperand::TagRef {
            storage: nval_storage,
            ..
        } => {
            let mut stmt = Query::select();
            stmt.from_as(src, Proj);
            match nval_storage {
                StorageMapping::Fixed(nv_col) => {
                    stmt.expr_as(
                        CustomFunc::as_representative(group_expr.clone()),
                        Group,
                    );
                    stmt.expr_as(
                        CustomFunc::any_value(Expr::col((Proj, *nv_col))),
                        Nvalue,
                    );
                }
                StorageMapping::Basic {
                    column: nv_col,
                    tag_type: nv_tag_type,
                } => {
                    let nv_sub = Query::select()
                        .column(Col::ItemId)
                        .expr_as(
                            CustomFunc::try_cast_double(Expr::col(*nv_col)),
                            Val,
                        )
                        .from(src)
                        .and_where(
                            Expr::col(Col::Type).eq(nv_tag_type.as_str()),
                        )
                        .to_owned();
                    stmt.join_subquery(
                        sea_query::JoinType::LeftJoin,
                        nv_sub,
                        Sub,
                        Expr::col((Proj, Col::ItemId))
                            .equals((Sub, Col::ItemId)),
                    );

                    stmt.expr_as(
                        CustomFunc::as_representative(group_expr.clone()),
                        Group,
                    );
                    stmt.expr_as(
                        CustomFunc::any_value(Func::coalesce([
                            Expr::col((Sub, Val)).into(),
                            Expr::val(0.0f64).into(),
                        ])),
                        Nvalue,
                    );
                }
                StorageMapping::Composite => {
                    stmt.expr_as(
                        CustomFunc::as_representative(group_expr.clone()),
                        Group,
                    );
                    stmt.expr_as(Expr::val(0.0f64), Nvalue);
                }
                StorageMapping::Itemfile => unreachable!(
                    "StorageMapping::Itemfile must be handled by Fetcher, \
                     not SQL builders"
                ),
            }
            if let Some(tt) = &proj_tag_type {
                stmt.and_where(Expr::col((Proj, Col::Type)).eq(tt.as_str()));
            }
            if let ResolvedOperand::LabelGrouping {
                storage, pattern, ..
            } = proj_operand
            {
                stmt.cond_where(build_label_grouping_match_cond(
                    storage, pattern,
                ));
            }
            stmt.group_by_col(Group);
            if include_item_id {
                wrap_with_item_id(src, stmt, proj_operand)
            } else {
                stmt
            }
        }
        ResolvedOperand::LabelGrouping { .. } => {
            let mut stmt = Query::select();
            stmt.expr_as(
                CustomFunc::as_representative(group_expr.clone()),
                Group,
            );
            stmt.expr_as(Expr::val(""), Nvalue);
            stmt.from_as(src, Proj);
            if let Some(tt) = &proj_tag_type {
                stmt.and_where(Expr::col((Proj, Col::Type)).eq(tt.as_str()));
            }
            stmt.group_by_col(Group);
            if include_item_id {
                wrap_with_item_id(src, stmt, proj_operand)
            } else {
                stmt
            }
        }
    })
}

/// 集約 SQL を生成します（コンテキストなし）。
pub(super) fn build_agg(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    build_agg_inner(src, agg, agg_ctx, None)
}

/// 集約 SQL を生成します（Nest コンテキストあり）。
pub(super) fn build_agg_nest(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: &NestContext,
) -> SelectStatement {
    build_agg_inner(src, agg, agg_ctx, Some(nest_ctx))
}

/// cond（フィルタノード）から Count 対象の item_id 一覧 SQL を返す。
/// cond が None なら src 全体、Some なら `filter_key` で引く事前計算済み filter SQL。
fn resolve_count_ids_sql(
    src: &Src,
    cond: &Option<ResolvedNode>,
    filter_key: usize,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    match cond {
        Some(_) => {
            let pick_sql = agg_ctx
                .agg_filters
                .get(&filter_key)
                .expect("filter SQL must be pre-computed")
                .clone();
            Query::select()
                .column(Col::ItemId)
                .from_subquery(pick_sql, Sub)
                .to_owned()
        }
        None => Query::select().column(Col::ItemId).from(src).to_owned(),
    }
}

/// Count 対象ノードのスカラー SQL（FROM/WHERE 込み）。`definition_expr` があれば
/// カウントに加算する。
fn build_count_stmt_inner(
    src: &Src,
    node: &ResolvedNode,
    filter_key: usize,
    definition_expr: Option<SimpleExpr>,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    let (_, cond, _) = node.extract_agg_parts();
    let (count_col, tag_type) = resolve_count_target(node);
    let ids_sql = resolve_count_ids_sql(src, &cond, filter_key, agg_ctx);

    if let Some(counted) =
        crate::query::lens_builder::count_types(src, count_col, &ids_sql)
    {
        return match definition_expr {
            None => counted,
            Some(def) => Query::select()
                .expr_as(
                    Expr::expr(def).binary(BinOper::Add, subquery(counted)),
                    Scalar,
                )
                .to_owned(),
        };
    }

    let mut stmt = Query::select();
    stmt.from(src);
    let mut final_cond = Condition::all();
    if let Some(tt) = tag_type {
        final_cond = final_cond.add(Expr::col(Col::Type).eq(tt));
    }
    if cond.is_some() {
        final_cond =
            final_cond.add(Expr::col(Col::ItemId).in_subquery(ids_sql));
    }
    let count_expr: SimpleExpr = Expr::col(count_col).count_distinct().into();
    let scalar = match definition_expr {
        None => count_expr,
        Some(def) => Expr::expr(def).binary(BinOper::Add, count_expr),
    };
    stmt.expr_as(scalar, Scalar);
    stmt.cond_where(final_cond);
    stmt
}

/// Count(inner) のスカラー SQL（FROM/WHERE 込み）を構築する。定義枝を含む場合は
/// 定義枝 distinct 件数を rest の既存カウントに加算する。
fn build_count_stmt(
    src: &Src,
    inner: &ResolvedNode,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    let key = inner as *const ResolvedNode as usize;
    if inner.is_pure_definition() {
        let definition_expr = lookup_definition_count_expr(key, agg_ctx);
        return Query::select().expr_as(definition_expr, Scalar).to_owned();
    }
    if !inner.has_definition_branch() {
        return build_count_stmt_inner(src, inner, key, None, agg_ctx);
    }
    build_count_stmt_inner(
        src,
        &inner.without_unregistered_definitions(),
        key,
        Some(lookup_definition_count_expr(key, agg_ctx)),
        agg_ctx,
    )
}

fn build_agg_inner(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if let Some(nvalue_agg_sql) =
        build_agg_over_nvalue(src, agg, agg_ctx, nest_ctx)
    {
        return nvalue_agg_sql;
    }
    let mut stmt = Query::select();
    match agg {
        ResolvedAggregationNode::Count(inner) => {
            stmt = build_count_stmt(src, inner, agg_ctx);
        }
        ResolvedAggregationNode::Arithmetic { op, inner } => {
            let is_string = agg.is_string_type();
            let sub = build_item_values(src, inner, None, agg_ctx, nest_ctx);
            stmt.expr_as(
                apply_arithmetic_agg(op, Expr::col(Val).into(), is_string),
                Scalar,
            );
            stmt.from_subquery(sub, Deduped);
        }
    }
    stmt
}

fn build_agg_over_nvalue(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> Option<SelectStatement> {
    let (outer_agg_op, inner) = match agg {
        ResolvedAggregationNode::Count(inner) => (None, inner.as_ref()),
        ResolvedAggregationNode::Arithmetic { op, inner } => {
            (Some(op), inner.as_ref())
        }
    };
    let proj_operand = inner.get_projection_operands()?;
    let nvalue = inner.get_nvalue()?;
    let context = inner.get_agg_context();
    let nvalue_condition = inner.get_nvalue_condition();

    let source = if proj_operand.len() > 1 {
        let pivot_agg = build_nvalue_pivot_aggregate_sql(
            src,
            proj_operand,
            nvalue,
            context,
            agg_ctx,
            nest_ctx,
        );
        if let Some((op, value)) = &nvalue_condition {
            let cond = nvalue_rhs_condition(
                Expr::col(Nvalue).into(),
                *op,
                value,
                nvalue.is_string_type(),
            );
            Query::select()
                .column(Nvalue)
                .from_subquery(pivot_agg, Sub)
                .cond_where(cond)
                .to_owned()
        } else {
            pivot_agg
        }
    } else {
        let mut nvalue_sub = build_nvalue_standalone_subquery(
            src,
            &proj_operand[0],
            nvalue,
            context,
            true,
            agg_ctx,
            nest_ctx,
        );
        if let Some((op, value)) = &nvalue_condition {
            let cond = nvalue_rhs_condition(
                Expr::col(Nvalue).into(),
                *op,
                value,
                nvalue.is_string_type(),
            );
            nvalue_sub.cond_where(cond);
        }
        Query::select()
            .column(Group)
            .column(Nvalue)
            .from_subquery(nvalue_sub, Sub)
            .group_by_col(Group)
            .group_by_col(Nvalue)
            .to_owned()
    };

    let mut stmt = Query::select();
    match outer_agg_op {
        None => {
            stmt.expr_as(CustomFunc::count_star(), Scalar);
        }
        Some(op) => {
            let is_string = nvalue.is_string_type();
            stmt.expr_as(
                apply_arithmetic_agg(op, Expr::col(Nvalue).into(), is_string),
                Scalar,
            );
        }
    }
    stmt.from_subquery(source, Sub);
    Some(stmt)
}

/// nvalue集計用CTE（picked_ids 参照版）を構築します（コンテキストなし）。
pub(super) fn build_nvalue_cte(
    src: &Src,
    proj_operands: &[ResolvedOperand],
    nvalue: &ResolvedOperand,
    context: Option<&ResolvedNode>,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    build_nvalue_cte_inner(src, proj_operands, nvalue, context, agg_ctx, None)
}

/// nvalue集計用CTE（picked_ids 参照版）を構築します（Nest コンテキストあり）。
pub(super) fn build_nvalue_cte_nest(
    src: &Src,
    proj_operands: &[ResolvedOperand],
    nvalue: &ResolvedOperand,
    context: Option<&ResolvedNode>,
    agg_ctx: &AggregationContext,
    nest_ctx: &NestContext,
) -> SelectStatement {
    build_nvalue_cte_inner(
        src,
        proj_operands,
        nvalue,
        context,
        agg_ctx,
        Some(nest_ctx),
    )
}

fn build_nvalue_cte_inner(
    src: &Src,
    proj_operands: &[ResolvedOperand],
    nvalue: &ResolvedOperand,
    context: Option<&ResolvedNode>,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if proj_operands.len() > 1 {
        return build_nvalue_pivot_aggregate_sql(
            src,
            proj_operands,
            nvalue,
            context,
            agg_ctx,
            nest_ctx,
        );
    }
    let proj_operand = &proj_operands[0];
    let inner_q = match nvalue {
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(inner)) => {
            build_count_nvalue_sql(
                src,
                proj_operand,
                inner,
                context,
                Some(
                    Query::select()
                        .column(Col::ItemId)
                        .from(PickedIds)
                        .to_owned(),
                ),
                true,
                agg_ctx,
                nest_ctx,
            )
        }
        ResolvedOperand::Aggregation(agg) => build_arithmetic_nvalue_sql(
            src,
            proj_operand,
            agg,
            context,
            Some(
                Query::select()
                    .column(Col::ItemId)
                    .from(PickedIds)
                    .to_owned(),
            ),
            true,
            agg_ctx,
            nest_ctx,
        ),
        _ => build_nvalue_standalone_subquery(
            src,
            proj_operand,
            nvalue,
            context,
            true,
            agg_ctx,
            nest_ctx,
        ),
    };

    Query::select()
        .column(Group)
        .column(Nvalue)
        .from_subquery(inner_q, Sub)
        .group_by_col(Group)
        .group_by_col(Nvalue)
        .to_owned()
}

// ── Nest / Pivot SQL ───────────────────────────────────────────────────────

pub(super) fn nest_key_alias(index: usize) -> Alias {
    Alias::new(format!("key{index}"))
}

pub(super) struct NestPivot<'a> {
    pub(super) stmt: SelectStatement,
    pub(super) type_filters: std::collections::HashSet<String>,
    keys: &'a [ResolvedOperand],
    multi_valued: Vec<usize>,
    label_nvalues: Vec<String>,
}

impl<'a> NestPivot<'a> {
    pub(super) fn new(
        src: &Src,
        keys: &'a [ResolvedOperand],
        calc_expr_fn: impl Fn(
            &crate::query::lens_resolver::ResolvedCalculationNode,
        ) -> SimpleExpr,
    ) -> Self {
        let mut stmt = Query::select();
        stmt.column(Col::ItemId);
        stmt.expr_as(CustomFunc::any_value(Expr::col(Col::Rank)), Col::Rank);
        stmt.expr_as(
            CustomFunc::any_value(Expr::col(Col::ItemKind)),
            Col::ItemKind,
        );
        stmt.from(src);
        stmt.group_by_col(Col::ItemId);

        let mut type_filters = std::collections::HashSet::new();
        let mut multi_valued = Vec::new();

        for (i, key) in keys.iter().enumerate() {
            let value: SimpleExpr = match key {
                ResolvedOperand::TagRef { storage, .. } => match storage {
                    StorageMapping::Basic { tag_type, column } => {
                        type_filters.insert(tag_type.clone());
                        Expr::case(
                            Expr::col(Col::Type).eq(tag_type.as_str()),
                            Expr::col(*column),
                        )
                        .into()
                    }
                    StorageMapping::Fixed(col) => Expr::col(*col).into(),
                    StorageMapping::Composite => {
                        stmt.expr_as(
                            Expr::cust(format!(
                                "CAST(\"{}\" AS {}[])",
                                sea_query::Iden::to_string(
                                    &Pronoun::Representative
                                ),
                                CustomFunc::representative_union_type()
                            )),
                            nest_key_alias(i),
                        );
                        stmt.and_having(
                            Expr::col(Pronoun::Representative).is_not_null(),
                        );
                        continue;
                    }
                    StorageMapping::Itemfile => unreachable!(
                        "StorageMapping::Itemfile must be handled by Fetcher, \
                         not SQL builders"
                    ),
                },
                ResolvedOperand::LabelGrouping {
                    tag_type, storage, ..
                } => {
                    let group_expr = build_label_grouping_expr(key);
                    match storage {
                        StorageMapping::Basic { .. } => {
                            type_filters.insert(tag_type.as_str().to_string());
                            Expr::case(
                                Expr::col(Col::Type).eq(tag_type.as_str()),
                                group_expr,
                            )
                            .into()
                        }
                        _ => group_expr,
                    }
                }
                ResolvedOperand::Calculation(calc) => {
                    collect_tag_types_from_operand(
                        &calc.left,
                        &mut type_filters,
                    );
                    collect_tag_types_from_operand(
                        &calc.right,
                        &mut type_filters,
                    );
                    let calc_expr = calc_expr_fn(calc);
                    stmt.expr_as(
                        CustomFunc::as_representative(calc_expr.clone()),
                        nest_key_alias(i),
                    );
                    stmt.and_having(calc_expr.is_not_null());
                    continue;
                }
                _ => continue,
            };
            stmt.expr_as(
                CustomFunc::list_distinct_non_null(value),
                nest_key_alias(i),
            );
            multi_valued.push(i);
        }

        Self {
            stmt,
            type_filters,
            keys,
            multi_valued,
            label_nvalues: Vec::new(),
        }
    }

    pub(super) fn add_nvalue(
        &mut self,
        nvalue: &ResolvedOperand,
        alias: &str,
        agg_ctx: &AggregationContext,
    ) {
        let last = self.keys.len() - 1;
        if self.keys[last] == *nvalue && self.multi_valued.contains(&last) {
            self.label_nvalues.push(alias.to_string());
            return;
        }
        let (value, value_count) = build_item_nvalue_exprs(nvalue, agg_ctx);
        self.stmt.expr_as(value, Alias::new(alias));
        if let Some(value_count) = value_count {
            self.stmt.expr_as(value_count, value_count_alias(alias));
        }
    }

    /// 同じ SELECT に並べた unnest は組み合わせにならず横に並ぶため、1 キーずつ重ねる。
    pub(super) fn into_rows(self) -> SelectStatement {
        let last = self.keys.len() - 1;
        self.multi_valued.iter().fold(self.stmt, |inner, &i| {
            let label = CustomFunc::unnest(Expr::col(nest_key_alias(i)));
            let mut rows = Query::select();
            rows.expr(CustomFunc::star_replace(
                nest_key_alias(i),
                CustomFunc::as_representative(label.clone()),
            ))
            .from_subquery(inner, Sub);
            if i == last {
                for alias in &self.label_nvalues {
                    rows.expr_as(
                        comparable_label(&self.keys[last], label.clone()),
                        Alias::new(alias.as_str()),
                    );
                }
            }
            rows
        })
    }
}

fn comparable_label(key: &ResolvedOperand, label: SimpleExpr) -> SimpleExpr {
    let is_numeric_tag = matches!(
        key,
        ResolvedOperand::TagRef {
            storage: StorageMapping::Basic { .. },
            ..
        }
    ) && !key.is_string_type();
    if is_numeric_tag {
        CustomFunc::try_cast_double(label)
    } else {
        label
    }
}

fn value_count_alias(alias: &str) -> Alias {
    Alias::new(format!("{alias}_count"))
}

/// item 1 件の中で畳んだ nvalue と、`avg` のときだけ値の個数を返す。
/// `group_nvalue_expr` がこれを group ごとに畳み直す。
fn build_item_nvalue_exprs(
    nvalue: &ResolvedOperand,
    agg_ctx: &AggregationContext,
) -> (SimpleExpr, Option<SimpleExpr>) {
    let whole_item = build_agg_operand_eav_expr(nvalue, agg_ctx);
    let ResolvedOperand::Aggregation(ResolvedAggregationNode::Arithmetic {
        op,
        inner,
    }) = nvalue
    else {
        return (whole_item, None);
    };
    let is_avg = matches!(op, ArithmeticAggOp::Avg);
    let (_, cond, operand) = inner.extract_agg_parts();
    let row_operand = operand.filter(|operand| !operand.is_string_type());
    let Some((operand, tag_type)) =
        row_operand.and_then(|operand| Some((operand, row_tag_type(operand)?)))
    else {
        let value_count = is_avg.then(|| {
            Expr::case(whole_item.clone().is_not_null(), Expr::val(1)).into()
        });
        return (whole_item, value_count);
    };

    let row_value = CustomFunc::try_cast_double(
        build_resolved_operand_expr_for_arithmetic(operand, agg_ctx),
    );
    let row_value: SimpleExpr = match tag_type {
        Some(tag_type) => {
            Expr::case(Expr::col(Col::Type).eq(tag_type), row_value).into()
        }
        None => row_value,
    };
    let in_scope = |aggregate: SimpleExpr| -> SimpleExpr {
        if cond.is_none() {
            return aggregate;
        }
        let inner_ptr = inner.as_ref() as *const ResolvedNode as usize;
        let picked = wrap_to_item_ids(
            agg_ctx
                .agg_filters
                .get(&inner_ptr)
                .expect("filter SQL must be pre-computed")
                .clone(),
        );
        Expr::case(Expr::col(Col::ItemId).in_subquery(picked), aggregate).into()
    };
    let value = match op {
        ArithmeticAggOp::Sum | ArithmeticAggOp::Avg => {
            CustomFunc::sum_distinct(row_value.clone())
        }
        ArithmeticAggOp::Max => Func::max(row_value.clone()).into(),
        ArithmeticAggOp::Min => Func::min(row_value.clone()).into(),
    };
    let value_count =
        is_avg.then(|| in_scope(Expr::expr(row_value).count_distinct().into()));
    (in_scope(value), value_count)
}

/// `NestPivot::add_nvalue` が item ごとに畳んだ値を、group ごとの集約値にまとめる。
pub(super) fn group_nvalue_expr(
    nvalue: &ResolvedOperand,
    alias: &str,
    over_group: impl Fn(SimpleExpr) -> SimpleExpr,
) -> SimpleExpr {
    let value = Expr::col(Alias::new(alias));
    match nvalue {
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(_)) => {
            over_group(Func::sum(value).into())
        }
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Arithmetic {
            op,
            ..
        }) => match op {
            ArithmeticAggOp::Sum => over_group(Func::sum(value).into()),
            ArithmeticAggOp::Avg => {
                let total = over_group(Func::sum(value).into());
                let value_count = over_group(
                    Func::sum(Expr::col(value_count_alias(alias))).into(),
                );
                Expr::expr(total).binary(BinOper::Div, value_count)
            }
            ArithmeticAggOp::Max => over_group(Func::max(value).into()),
            ArithmeticAggOp::Min => over_group(Func::min(value).into()),
        },
        _ => over_group(Func::max(value).into()),
    }
}

/// 集約あり多キー Nest 用の Pivot CTE を構築します。
pub(super) fn build_nest_pivot_cte(
    src: &Src,
    keys: &[ResolvedOperand],
    nvalue: Option<&ResolvedOperand>,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    let mut pivot = NestPivot::new(src, keys, |calc| {
        build_agg_calc_eav_expr(calc, agg_ctx)
    });

    if let Some(nv) = nvalue {
        pivot.add_nvalue(nv, &Iden::to_string(&Nvalue), agg_ctx);
    } else if !pivot.type_filters.is_empty() {
        pivot
            .stmt
            .and_where(Expr::col(Col::Type).is_in(pivot.type_filters.clone()));
    }

    pivot.into_rows()
}

/// 集約なし多キー Nest 用の Pivot CTE を構築します。
/// `agg_ctx` 不要。Calculation キーには `build_calculation_eav_expr` を使用します。
pub(super) fn build_nest_pivot_cte_no_agg(
    src: &Src,
    keys: &[ResolvedOperand],
) -> SelectStatement {
    let mut pivot = NestPivot::new(src, keys, build_calculation_eav_expr);
    if !pivot.type_filters.is_empty() {
        pivot
            .stmt
            .and_where(Expr::col(Col::Type).is_in(pivot.type_filters.clone()));
    }
    pivot.into_rows()
}

/// 多キー Nest の nvalue Pivot 集計 SQL を構築します。
pub(super) fn build_nvalue_pivot_aggregate_sql(
    src: &Src,
    keys: &[ResolvedOperand],
    nvalue: &ResolvedOperand,
    context: Option<&ResolvedNode>,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if let ResolvedOperand::Calculation(calc) = nvalue {
        return build_mixed_key_calc_nvalue_sql(
            src, keys, calc, context, agg_ctx, nest_ctx,
        );
    }

    let pivot_q = build_nest_pivot_cte(src, keys, Some(nvalue), agg_ctx);
    let mut stmt = Query::select();
    for i in 0..keys.len() {
        stmt.column(Alias::new(&format!("key{}", i)));
    }

    let nval_expr = match nvalue {
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(_)) => {
            Expr::col(Nvalue).count().into()
        }
        ResolvedOperand::Aggregation(agg) if !agg.is_string_type() => {
            group_nvalue_expr(nvalue, &Iden::to_string(&Nvalue), |expr| expr)
        }
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Arithmetic {
            op,
            ..
        }) => apply_arithmetic_agg(op, Expr::col(Nvalue).into(), true),
        _ => CustomFunc::any_value(Expr::col(Nvalue)).into(),
    };

    stmt.expr_as(nval_expr, Nvalue);
    stmt.from_subquery(pivot_q, Pivot);
    for i in 0..keys.len() {
        stmt.group_by_col(Alias::new(&format!("key{}", i)));
    }

    if let Some(ctx) = context {
        let ctx_ptr = ctx as *const ResolvedNode as usize;
        let ctx_sub = Query::select()
            .column(Col::ItemId)
            .from_subquery(
                nest_ctx
                    .expect("NestContext required for context lookup")
                    .contexts
                    .get(&ctx_ptr)
                    .expect("context SQL must be pre-computed")
                    .clone(),
                Ctx,
            )
            .to_owned();
        stmt.and_where(Expr::col(Col::ItemId).in_subquery(ctx_sub));
    }

    stmt
}

/// ResolvedOperand が対応するキー数を返します。
pub(super) fn count_nvalue_keys(nvalue: &ResolvedOperand) -> usize {
    nvalue.fold(&|op, child_results: Vec<usize>| match op {
        ResolvedOperand::Calculation(_) => child_results.into_iter().sum(),
        ResolvedOperand::Literal(_) => 0,
        _ => 1,
    })
}

fn build_mixed_key_calc_nvalue_sql(
    src: &Src,
    keys: &[ResolvedOperand],
    calc: &crate::query::lens_resolver::ResolvedCalculationNode,
    context: Option<&ResolvedNode>,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let n_left = count_nvalue_keys(&calc.left).max(1).min(keys.len() - 1);
    let left_sub = build_nvalue_standalone_subquery(
        src, &keys[0], &calc.left, context, false, agg_ctx, nest_ctx,
    );
    let right_sub = build_nvalue_standalone_subquery(
        src,
        &keys[n_left],
        &calc.right,
        context,
        false,
        agg_ctx,
        nest_ctx,
    );
    let pivot_sub = build_nest_pivot_cte(src, keys, None, agg_ctx);

    let is_string = calc.left.is_string_type() && calc.right.is_string_type();
    let l_nvalue: SimpleExpr = Func::coalesce([
        Expr::col((L, Nvalue)).into(),
        if is_string {
            Expr::val("").into()
        } else {
            Expr::val(0.0f64).into()
        },
    ])
    .into();
    let r_nvalue: SimpleExpr = Func::coalesce([
        Expr::col((R, Nvalue)).into(),
        if is_string {
            Expr::val("").into()
        } else {
            Expr::val(0.0f64).into()
        },
    ])
    .into();

    let mut stmt = Query::select();
    stmt.distinct();
    for i in 0..keys.len() {
        stmt.expr_as(
            Expr::col((Pivot, Alias::new(&format!("key{}", i)))),
            Alias::new(&format!("key{}", i)),
        );
    }
    stmt.expr_as(
        apply_arithmetic_op(&calc.op, l_nvalue, r_nvalue, is_string),
        Nvalue,
    );
    stmt.from_subquery(pivot_sub, Pivot);
    stmt.join_subquery(
        sea_query::JoinType::LeftJoin,
        left_sub,
        L,
        Expr::col((Pivot, Alias::new("key0"))).equals((L, Group)),
    );
    stmt.join_subquery(
        sea_query::JoinType::LeftJoin,
        right_sub,
        R,
        Expr::col((Pivot, Alias::new(&format!("key{}", n_left))))
            .equals((R, Group)),
    );
    for i in 0..keys.len() {
        stmt.and_where(
            Expr::col((Pivot, Alias::new(&format!("key{}", i)))).is_not_null(),
        );
    }
    if let Some(ctx) = context {
        let ctx_ptr = ctx as *const ResolvedNode as usize;
        let ctx_sub = Query::select()
            .column(Col::ItemId)
            .from_subquery(
                nest_ctx
                    .expect("NestContext required for context lookup")
                    .contexts
                    .get(&ctx_ptr)
                    .expect("context SQL must be pre-computed")
                    .clone(),
                Ctx,
            )
            .to_owned();
        stmt.and_where(Expr::col((Pivot, Col::ItemId)).in_subquery(ctx_sub));
    }
    stmt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::BiticalType;
    use crate::query::lens_schema::StorageMapping;
    use crate::types::TagType;
    use sea_query::PostgresQueryBuilder;

    #[test]
    fn test_resolve_proj_operand_parts_tag_ref() {
        let op = ResolvedOperand::TagRef {
            tag_type: TagType::from("extension"),
            storage: StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: "extension".to_string(),
            },
            bitical_type: BiticalType::String,
        };
        let (col, tt, _expr) =
            resolve_proj_operand_parts(&op, Some(Proj)).unwrap();
        assert_eq!(col, Col::LabelStr);
        assert_eq!(tt.as_deref(), Some("extension"));

        let (col_none, tt_none, _expr_none) =
            resolve_proj_operand_parts(&op, None).unwrap();
        assert_eq!(col_none, Col::LabelStr);
        assert_eq!(tt_none.as_deref(), Some("extension"));
    }

    #[test]
    fn test_resolve_proj_operand_parts_label_grouping() {
        let op = ResolvedOperand::LabelGrouping {
            tag_type: TagType::from("path"),
            pattern: "/projects/*/".to_string(),
            storage: StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: "path".to_string(),
            },
            bitical_type: BiticalType::String,
        };
        let (col, tt, expr) =
            resolve_proj_operand_parts(&op, Some(Proj)).unwrap();
        assert_eq!(col, Col::LabelStr);
        assert_eq!(tt.as_deref(), Some("path"));
        let mut select = Query::select();
        select.expr(expr);
        let sql = select.to_string(PostgresQueryBuilder);
        assert!(sql.contains("regexp_extract"));
        assert!(sql.contains("proj"));
    }

    #[test]
    fn test_build_nvalue_standalone_subquery_literal() {
        let op = ResolvedOperand::TagRef {
            tag_type: TagType::from("parentdir"),
            storage: StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: "parentdir".to_string(),
            },
            bitical_type: BiticalType::String,
        };
        let lit = ResolvedOperand::Literal(crate::types::Label::from(10i64));
        let agg_ctx = AggregationContext::new();
        let sql = build_nvalue_standalone_subquery(
            &Src::OneView,
            &op,
            &lit,
            None,
            false,
            &agg_ctx,
            None,
        )
        .to_string(PostgresQueryBuilder);
        assert!(sql.contains("\"oneview\" AS \"proj\""));
        assert!(sql.contains("\"proj\".\"label_str\""));
    }
}
