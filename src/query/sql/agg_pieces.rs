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

use super::util::build_storage_column_expr;
use super::{
    apply_arithmetic_agg, apply_arithmetic_op, build_label_grouping_expr,
    label_set_operand, label_to_simple_expr, nvalue_rhs_condition, subquery,
    tag_condition, wrap_to_item_ids, AggregationContext, NestContext,
    ValueRows,
};
use crate::db::{Col, CustomFunc, Pronoun, Pronoun::*, Src};
use crate::query::lens_resolver::{
    AggregatedGroups, LabelSetOpKind, ResolvedAggregationNode,
    ResolvedCalculationNode, ResolvedNode, ResolvedOperand,
};
use crate::query::lens_schema::StorageMapping;
use crate::types::Label;
use sea_query::{
    Alias, Asterisk, BinOper, Condition, Expr, Func, Iden, IntoIden, JoinType,
    Query, SelectStatement, SimpleExpr,
};

// ── 低レベルユーティリティ ──────────────────────────────────────────────────

/// Count の引数ノードから、カウント対象のカラムと内部タグタイプを決定する。
pub(super) fn resolve_count_target(
    inner: &ResolvedNode,
) -> (Col, Option<String>) {
    inner
        .bare_projection()
        .and_then(|op| match op.get_storage() {
            Some(StorageMapping::Basic {
                column, tag_type, ..
            }) => Some((*column, Some(tag_type.clone()))),
            Some(StorageMapping::Fixed(col)) => Some((*col, None)),
            _ => None,
        })
        .unwrap_or((Col::ItemId, None))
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

/// キーのラベルを持つ行の Type と、ラベルの式を返す。1 行から読めないキーなら None。
pub(super) fn resolve_proj_operand_parts(
    proj_operand: &ResolvedOperand,
) -> Option<(Option<&str>, SimpleExpr)> {
    match proj_operand {
        ResolvedOperand::TagRef { storage, .. } => {
            let tag_type = match storage {
                StorageMapping::Basic { tag_type, .. } => {
                    Some(tag_type.as_str())
                }
                StorageMapping::Fixed(_) => None,
                _ => return None,
            };
            Some((tag_type, build_storage_column_expr(storage)))
        }
        ResolvedOperand::LabelGrouping {
            tag_type, storage, ..
        } => {
            let is_basic = matches!(storage, StorageMapping::Basic { .. });
            Some((
                is_basic.then(|| tag_type.as_str()),
                build_label_grouping_expr(proj_operand),
            ))
        }
        _ => None,
    }
}

// ── nvalue SQL ─────────────────────────────────────────────────────────────

/// 集計範囲を、そこに含まれるアイテムの一覧で返す。
pub(super) fn context_scope(
    context: Option<&ResolvedNode>,
    nest_ctx: Option<&NestContext>,
) -> Vec<SelectStatement> {
    context
        .map(|c| context_ids(c, nest_ctx))
        .into_iter()
        .collect()
}

pub(super) fn context_ids(
    context: &ResolvedNode,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let key = context as *const ResolvedNode as usize;
    wrap_to_item_ids(
        nest_ctx
            .expect("NestContext required for context lookup")
            .contexts
            .get(&key)
            .expect("context SQL must be pre-computed")
            .clone(),
    )
}

/// `label_set_rows` を `Deduped` として結合した行から、演算後に残るラベルを数える式。
fn count_label_set(op: &LabelSetOpKind, operands: usize) -> SimpleExpr {
    let value =
        format!("{}.{}", Iden::to_string(&Deduped), Iden::to_string(&Val));
    let of_operand = |i: usize| {
        format!(
            "FILTER (WHERE {}.{} = {i})",
            Iden::to_string(&Deduped),
            Iden::to_string(&label_set_operand())
        )
    };
    let count = format!("COUNT(DISTINCT {value})");
    Expr::cust(match op {
        LabelSetOpKind::Union => count,
        LabelSetOpKind::Except => {
            format!("{count} - {count} {}", of_operand(1))
        }
        LabelSetOpKind::Intersect => {
            let common = (0..operands)
                .map(|i| format!("LIST(DISTINCT {value}) {}", of_operand(i)))
                .reduce(|all, next| format!("LIST_INTERSECT({all}, {next})"))
                .unwrap_or_default();
            format!("COALESCE(LEN({common}), 0)")
        }
    })
}

/// `build_aggregated_values` を `Deduped` として結合した行を集約する式。
fn aggregate_values(agg: &ResolvedAggregationNode) -> SimpleExpr {
    let value = Expr::col((Deduped, Val));
    match agg {
        ResolvedAggregationNode::Count(_) => match agg.counted_label_set() {
            Some((op, operands)) => count_label_set(op, operands.len()),
            None => value.count_distinct().into(),
        },
        ResolvedAggregationNode::Arithmetic { op, .. } => {
            apply_arithmetic_agg(op, value.into(), agg.is_string_type())
        }
    }
}

/// 集約の対象になる (item_id, 値) の組を、重複なしで返すサブクエリを構築します。
fn build_aggregated_values(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if agg.counted_label_set().is_some() {
        let key = agg.inner_node() as *const ResolvedNode as usize;
        return agg_ctx
            .agg_inner_sqls
            .get(&key)
            .expect("label rows must be pre-computed")
            .clone();
    }
    match agg {
        ResolvedAggregationNode::Count(inner) => {
            build_counted_values(src, inner, agg_ctx, nest_ctx)
        }
        ResolvedAggregationNode::Arithmetic { inner, .. } => {
            build_item_values(src, inner, agg_ctx, nest_ctx)
        }
    }
}

/// Projection のラベル、または Projection の無いクエリならアイテム自身を、数える値とする。
fn build_counted_values(
    src: &Src,
    inner: &ResolvedNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let items = inner.without_unregistered_definitions();
    if counts_calculation(&items) {
        return build_item_values(src, inner, agg_ctx, nest_ctx);
    }
    let key = inner as *const ResolvedNode as usize;
    let (count_col, tag_type) = resolve_count_target(&items);
    let mut stmt = Query::select();
    stmt.distinct()
        .column(Col::ItemId)
        .expr_as(Expr::col(count_col), Val);
    let Some(tag_type) = tag_type else {
        let picked = agg_ctx
            .agg_inner_sqls
            .get(&key)
            .expect("inner SQL must be pre-computed")
            .clone();
        if count_col == Col::ItemId {
            return stmt
                .from_subquery(wrap_to_item_ids(picked), Sub)
                .to_owned();
        }
        return stmt
            .from(src)
            .and_where(
                Expr::col(Col::ItemId).in_subquery(wrap_to_item_ids(picked)),
            )
            .to_owned();
    };
    stmt.from(src).and_where(Expr::col(Col::Type).eq(tag_type));
    if let Some(filter) = agg_ctx.agg_filters.get(&key) {
        stmt.and_where(
            Expr::col(Col::ItemId)
                .in_subquery(wrap_to_item_ids(filter.clone())),
        );
    }
    stmt
}

fn counts_calculation(inner: &ResolvedNode) -> bool {
    matches!(
        inner.extract_agg_parts().2,
        Some(ResolvedOperand::Calculation(_))
    )
}

/// 式の値を (item_id, 値) の重複なしの組で返すサブクエリを構築します。
fn build_item_values(
    src: &Src,
    inner: &ResolvedNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let (_storage, cond, operand) = inner.extract_agg_parts();
    let values = match operand {
        Some(operand) => ValueRows::new(src, &[operand], agg_ctx, nest_ctx)
            .item_values(operand),
        None => Query::select()
            .distinct()
            .column(Col::ItemId)
            .expr_as(Expr::val(0), Val)
            .from(src)
            .to_owned(),
    };
    retain_filtered(values, inner, cond.is_some(), agg_ctx)
}

fn retain_filtered(
    values: SelectStatement,
    inner: &ResolvedNode,
    has_filter: bool,
    agg_ctx: &AggregationContext,
) -> SelectStatement {
    if !has_filter {
        return values;
    }
    let key = inner as *const ResolvedNode as usize;
    let filter = agg_ctx
        .agg_filters
        .get(&key)
        .expect("filter SQL must be pre-computed")
        .clone();
    Query::select()
        .column(Asterisk)
        .from_subquery(values, Sub)
        .and_where(Expr::col(Col::ItemId).in_subquery(wrap_to_item_ids(filter)))
        .to_owned()
}

/// 集約の括弧内に別の集約があるとき、それを外側の group ごとに求めた値を
/// (key0.., item_id, 値) の行で返す。
fn build_group_item_values(
    src: &Src,
    keys: &[&ResolvedOperand],
    agg: &ResolvedAggregationNode,
    scopes: &[SelectStatement],
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> Option<SelectStatement> {
    if agg.counted_label_set().is_some() {
        return None;
    }
    let inner = agg.inner_node();
    let (_, cond, operand) = inner.extract_agg_parts();
    let operand = operand.filter(|o| o.contains_aggregation())?;
    let values = ValueRows::in_groups(src, operand, agg_ctx, nest_ctx)
        .group_item_values(keys, operand, scopes);
    Some(retain_filtered(values, inner, cond.is_some(), agg_ctx))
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

/// 集約の結果を、どの行からも同じ値として参照できる式にする。
pub(super) fn build_scalar_agg(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SimpleExpr {
    subquery(build_agg(src, agg, agg_ctx, nest_ctx))
}

pub(super) fn build_agg(
    src: &Src,
    agg: &ResolvedAggregationNode,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if let Some(groups) =
        build_nested_group_nvalue_sql(src, &[], agg, &[], agg_ctx, nest_ctx)
    {
        return Query::select()
            .expr_as(Expr::col(Nvalue), Scalar)
            .from_subquery(groups, Sub)
            .to_owned();
    }
    let mut stmt = Query::select();
    match agg {
        ResolvedAggregationNode::Count(inner)
            if agg.counted_label_set().is_some()
                || counts_calculation(
                    &inner.without_unregistered_definitions(),
                ) =>
        {
            let values = build_aggregated_values(src, agg, agg_ctx, nest_ctx);
            stmt.expr_as(aggregate_values(agg), Scalar)
                .from_subquery(values, Deduped);
        }
        ResolvedAggregationNode::Count(inner) => {
            stmt = build_count_stmt(src, inner, agg_ctx);
        }
        ResolvedAggregationNode::Arithmetic { op, inner } => {
            let is_string = agg.is_string_type();
            let sub = build_item_values(src, inner, agg_ctx, nest_ctx);
            stmt.expr_as(
                apply_arithmetic_agg(op, Expr::col(Val).into(), is_string),
                Scalar,
            );
            stmt.from_subquery(sub, Deduped);
        }
    }
    stmt
}

/// group ごとの nvalue をまとめ直す式。`picks` を満たさない group は数えない。
fn aggregate_group_nvalues(
    agg: &ResolvedAggregationNode,
    nvalue: &ResolvedOperand,
    picks: Condition,
) -> SimpleExpr {
    let picked = |value: SimpleExpr| {
        if picks.is_empty() {
            value
        } else {
            Expr::case(picks.clone(), value).into()
        }
    };
    match agg {
        ResolvedAggregationNode::Count(_) => {
            Expr::expr(picked(Expr::val(1).into())).count().into()
        }
        ResolvedAggregationNode::Arithmetic { op, .. } => apply_arithmetic_agg(
            op,
            picked(Expr::col((Agg, Nvalue)).into()),
            nvalue.is_string_type(),
        ),
    }
}

// ── Nest / Pivot SQL ───────────────────────────────────────────────────────

pub(super) fn nest_key_alias(index: usize) -> Alias {
    Alias::new(format!("key{index}"))
}

struct NestPivot<'a> {
    src: &'a Src,
    keys: &'a [&'a ResolvedOperand],
    agg_ctx: &'a AggregationContext,
    nest_ctx: Option<&'a NestContext>,
    stmt: SelectStatement,
    type_filters: std::collections::HashSet<String>,
    multi_valued: Vec<usize>,
    calculated: Vec<usize>,
}

impl<'a> NestPivot<'a> {
    fn new(
        src: &'a Src,
        keys: &'a [&'a ResolvedOperand],
        agg_ctx: &'a AggregationContext,
        nest_ctx: Option<&'a NestContext>,
    ) -> Self {
        let mut calculated = Vec::new();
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
                ResolvedOperand::Calculation(_) => {
                    calculated.push(i);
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
            src,
            keys,
            agg_ctx,
            nest_ctx,
            stmt,
            type_filters,
            multi_valued,
            calculated,
        }
    }

    /// 同じ SELECT に並べた unnest は組み合わせにならず横に並ぶため、1 キーずつ重ねる。
    fn into_rows(mut self, last_label: Option<Pronoun>) -> SelectStatement {
        if !self.type_filters.is_empty() {
            self.stmt.and_where(
                Expr::col(Col::Type).is_in(self.type_filters.clone()),
            );
        }
        let last = self.keys.len() - 1;
        let mut rows = self.stmt.clone();
        for &i in &self.multi_valued {
            let label = CustomFunc::unnest(Expr::col(nest_key_alias(i)));
            let mut unnested = Query::select();
            unnested
                .expr(CustomFunc::star_replace(
                    nest_key_alias(i),
                    CustomFunc::as_representative(label.clone()),
                ))
                .from_subquery(rows, Sub);
            if let Some(alias) = last_label.filter(|_| i == last) {
                unnested
                    .expr_as(comparable_label(&self.keys[last], label), alias);
            }
            rows = unnested;
        }
        for &i in &self.calculated {
            let mut joined = self.join_calculation(rows, i);
            if let Some(alias) = last_label.filter(|_| i == last) {
                joined.expr_as(Expr::col((Deduped, Val)), alias);
            }
            rows = joined;
        }
        rows
    }

    fn join_calculation(
        &self,
        rows: SelectStatement,
        key_index: usize,
    ) -> SelectStatement {
        let key = &self.keys[key_index];
        let item_values =
            ValueRows::new(self.src, &[key], self.agg_ctx, self.nest_ctx)
                .item_values(key);
        Query::select()
            .column((Sub, Asterisk))
            .expr_as(
                CustomFunc::as_representative(Expr::col((Deduped, Val))),
                nest_key_alias(key_index),
            )
            .from_subquery(rows, Sub)
            .join_subquery(
                JoinType::InnerJoin,
                item_values,
                Deduped,
                Expr::col((Sub, Col::ItemId)).equals((Deduped, Col::ItemId)),
            )
            .to_owned()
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

/// アイテムが属する group を (item_id, rank, item_kind, key0..) の行で返す。
/// `last_label` を渡すと、最後のキーのラベルを比較できる値のまま、その名前の列に加える。
pub(super) fn build_nest_rows(
    src: &Src,
    keys: &[&ResolvedOperand],
    last_label: Option<Pronoun>,
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let single_key = match keys {
        [key] if last_label.is_none() => resolve_proj_operand_parts(key),
        _ => None,
    };
    let Some((_, label)) = single_key else {
        return NestPivot::new(src, keys, agg_ctx, nest_ctx)
            .into_rows(last_label);
    };
    Query::select()
        .distinct()
        .columns([Col::ItemId, Col::Rank, Col::ItemKind])
        .expr_as(CustomFunc::as_representative(label), nest_key_alias(0))
        .from(src)
        .cond_where(tag_condition(keys[0]))
        .to_owned()
}

/// group ごとの nvalue を (key0.., nvalue) の行で返す。集計する値が無い group も残す。
pub(super) fn build_group_nvalue_sql(
    src: &Src,
    keys: &[&ResolvedOperand],
    nvalue: &ResolvedOperand,
    scopes: &[SelectStatement],
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    if let ResolvedOperand::Calculation(calc) = nvalue {
        return if keys.len() > 1 {
            build_mixed_key_calc_nvalue_sql(
                src, keys, calc, scopes, agg_ctx, nest_ctx,
            )
        } else {
            build_same_group_calc_nvalue_sql(
                src, keys, nvalue, scopes, agg_ctx, nest_ctx,
            )
        };
    }

    if let ResolvedOperand::Aggregation(agg) = nvalue {
        if let Some(nested) = build_nested_group_nvalue_sql(
            src, keys, agg, scopes, agg_ctx, nest_ctx,
        ) {
            return nested;
        }
    }

    let is_last_key = keys.last() == Some(&nvalue);
    let rows = build_nest_rows(
        src,
        keys,
        is_last_key.then_some(Nvalue),
        agg_ctx,
        nest_ctx,
    );
    let group_values = match nvalue {
        ResolvedOperand::Aggregation(agg) => {
            build_group_item_values(src, keys, agg, scopes, agg_ctx, nest_ctx)
        }
        _ => None,
    };
    let mut same_item = Condition::all()
        .add(Expr::col((Pivot, Col::ItemId)).equals((Deduped, Col::ItemId)));
    if group_values.is_some() {
        same_item = same_item.add(same_group(Pivot, Deduped, keys.len()));
    }
    let mut stmt = Query::select();
    stmt.from_subquery(rows, Pivot);
    let (value, values) = match nvalue {
        _ if is_last_key => {
            (CustomFunc::any_value(Expr::col((Pivot, Nvalue))), None)
        }
        ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(inner))
            if inner.is_pure_definition() =>
        {
            let key = inner.as_ref() as *const ResolvedNode as usize;
            (lookup_definition_count_expr(key, agg_ctx), None)
        }
        ResolvedOperand::Aggregation(agg) => (
            aggregate_values(agg),
            Some(group_values.unwrap_or_else(|| {
                build_aggregated_values(src, agg, agg_ctx, nest_ctx)
            })),
        ),
        ResolvedOperand::Literal(label) => (label_to_simple_expr(label), None),
        _ => (
            CustomFunc::any_value(Expr::col((Deduped, Val))),
            Some(
                ValueRows::new(src, &[nvalue], agg_ctx, nest_ctx)
                    .item_values(nvalue),
            ),
        ),
    };
    if let Some(values) = values {
        stmt.join_subquery(JoinType::LeftJoin, values, Deduped, same_item);
    }
    for i in 0..keys.len() {
        stmt.column((Pivot, nest_key_alias(i)))
            .group_by_col((Pivot, nest_key_alias(i)));
    }
    stmt.expr_as(value, Nvalue);
    for scope in scopes {
        stmt.and_where(
            Expr::col((Pivot, Col::ItemId)).in_subquery(scope.clone()),
        );
    }
    stmt
}

fn nvalue_conditions(
    groups: &AggregatedGroups,
    nvalue: &ResolvedOperand,
) -> Option<Condition> {
    groups
        .conditions
        .iter()
        .map(|(op, rhs)| {
            nvalue_rhs_condition(
                Expr::col((Agg, Nvalue)).into(),
                *op,
                rhs,
                nvalue.is_string_type(),
            )
        })
        .fold(None, |all: Option<Condition>, cond| {
            Some(all.unwrap_or_else(Condition::all).add(cond))
        })
}

/// 集約の入れ子。外側と内側のキーを合わせた group ごとの nvalue を、外側の group でまとめ直す。
fn build_nested_group_nvalue_sql(
    src: &Src,
    keys: &[&ResolvedOperand],
    agg: &ResolvedAggregationNode,
    scopes: &[SelectStatement],
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> Option<SelectStatement> {
    let inner = agg.inner_node();
    let groups = agg.aggregated_groups()?;
    let one = ResolvedOperand::Literal(Label::from(1));
    let nvalue = groups.nvalue.unwrap_or(&one);
    let all_keys: Vec<_> = keys.iter().copied().chain(groups.keys).collect();
    let scopes = [scopes, &context_scope(groups.context, nest_ctx)].concat();
    let build_values = |nvalue: &ResolvedOperand,
                        scopes: &[SelectStatement]| {
        let build = match nvalue {
            ResolvedOperand::Calculation(_) if !keys.is_empty() => {
                build_same_group_calc_nvalue_sql
            }
            _ => build_group_nvalue_sql,
        };
        build(src, &all_keys, nvalue, scopes, agg_ctx, nest_ctx)
    };

    let mut stmt = Query::select();
    let mut picks = Condition::all();
    if inner.narrows_aggregated_groups() {
        let picked_scopes =
            [scopes.as_slice(), &[context_ids(inner, nest_ctx)]].concat();
        stmt.from_subquery(build_values(nvalue, &scopes), Agg)
            .join_subquery(
                JoinType::LeftJoin,
                build_values(&one, &picked_scopes),
                Pivot,
                same_group(Agg, Pivot, all_keys.len()),
            );
        picks = picks.add(Expr::col((Pivot, nest_key_alias(0))).is_not_null());
    } else {
        stmt.from_subquery(build_values(nvalue, &scopes), Agg);
    }
    if let Some(cond) = nvalue_conditions(&groups, nvalue) {
        picks = picks.add(cond);
    }
    let value = aggregate_group_nvalues(agg, nvalue, picks);
    for i in 0..keys.len() {
        stmt.column((Agg, nest_key_alias(i)))
            .group_by_col((Agg, nest_key_alias(i)));
    }
    Some(stmt.expr_as(value, Nvalue).to_owned())
}

/// 同じ group の集約どうしの演算。集約ごとに求めた nvalue を group で突き合わせる。
fn build_same_group_calc_nvalue_sql(
    src: &Src,
    keys: &[&ResolvedOperand],
    nvalue: &ResolvedOperand,
    scopes: &[SelectStatement],
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let mut terms = Vec::new();
    let value = group_calculation_expr(nvalue, &mut terms);
    let mut stmt = Query::select();
    for i in 0..keys.len() {
        stmt.column((term_alias(0), nest_key_alias(i)));
    }
    stmt.expr_as(value, Nvalue);
    for (i, term) in terms.into_iter().enumerate() {
        let sub =
            build_group_nvalue_sql(src, keys, term, scopes, agg_ctx, nest_ctx);
        if i == 0 {
            stmt.from_subquery(sub, term_alias(i));
        } else {
            stmt.join_subquery(
                JoinType::InnerJoin,
                sub,
                term_alias(i),
                same_group(term_alias(0), term_alias(i), keys.len()),
            );
        }
    }
    stmt
}

pub(super) fn term_alias(index: usize) -> Alias {
    Alias::new(format!("term{index}"))
}

fn zero_if_missing(value: SimpleExpr, is_string: bool) -> SimpleExpr {
    let zero = if is_string {
        Expr::val("")
    } else {
        Expr::val(0.0f64)
    };
    Func::coalesce([value, zero.into()]).into()
}

fn group_calculation_expr<'a>(
    operand: &'a ResolvedOperand,
    terms: &mut Vec<&'a ResolvedOperand>,
) -> SimpleExpr {
    if let ResolvedOperand::Calculation(calc) = operand {
        let is_string =
            calc.left.is_string_type() && calc.right.is_string_type();
        let left = group_calculation_expr(&calc.left, terms);
        let right = group_calculation_expr(&calc.right, terms);
        let right = zero_if_missing(right, is_string);
        return apply_arithmetic_op(&calc.op, left, right, is_string);
    }
    terms.push(operand);
    let value = Expr::col((term_alias(terms.len() - 1), Nvalue));
    if operand.is_string_type() {
        value.into()
    } else {
        value.cast_as(crate::db::BiticalType::Double).into()
    }
}

/// アイテムが属する group と、その group の nvalue を 1 行ずつ並べる。
/// 最後のキー自身が nvalue のときは、アイテムごとのラベルがそのまま nvalue になる。
pub(super) fn build_item_group_nvalues(
    src: &Src,
    keys: &[ResolvedOperand],
    nvalue: &ResolvedOperand,
    scopes: &[SelectStatement],
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let key_refs: Vec<_> = keys.iter().collect();
    let mut stmt = Query::select();
    if keys.len() > 1 && keys.last() == Some(nvalue) {
        stmt.column(Asterisk).from_subquery(
            build_nest_rows(src, &key_refs, Some(Nvalue), agg_ctx, nest_ctx),
            Pivot,
        );
    } else {
        stmt.column((Pivot, Asterisk))
            .column((Agg, Nvalue))
            .from_subquery(
                build_nest_rows(src, &key_refs, None, agg_ctx, nest_ctx),
                Pivot,
            )
            .join_subquery(
                JoinType::InnerJoin,
                build_group_nvalue_sql(
                    src, &key_refs, nvalue, scopes, agg_ctx, nest_ctx,
                ),
                Agg,
                same_group(Pivot, Agg, keys.len()),
            );
    }
    for scope in scopes {
        stmt.and_where(
            Expr::col((Pivot, Col::ItemId)).in_subquery(scope.clone()),
        );
    }
    stmt
}

pub(super) fn same_group(
    left: impl IntoIden,
    right: impl IntoIden,
    key_count: usize,
) -> Condition {
    let (left, right) = (left.into_iden(), right.into_iden());
    (0..key_count).fold(Condition::all(), |cond, i| {
        cond.add(
            Expr::col((left.clone(), nest_key_alias(i)))
                .equals((right.clone(), nest_key_alias(i))),
        )
    })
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
    keys: &[&ResolvedOperand],
    calc: &ResolvedCalculationNode,
    scopes: &[SelectStatement],
    agg_ctx: &AggregationContext,
    nest_ctx: Option<&NestContext>,
) -> SelectStatement {
    let n_left = count_nvalue_keys(&calc.left).max(1).min(keys.len() - 1);
    let [left_sub, right_sub] =
        [(keys[0], &calc.left), (keys[n_left], &calc.right)].map(
            |(key, nvalue)| {
                build_group_nvalue_sql(
                    src,
                    &[key],
                    nvalue,
                    scopes,
                    agg_ctx,
                    nest_ctx,
                )
            },
        );
    let pivot_sub = build_nest_rows(src, keys, None, agg_ctx, nest_ctx);

    let is_string = calc.left.is_string_type() && calc.right.is_string_type();
    let nvalue_of = |side: Pronoun| {
        zero_if_missing(Expr::col((side, Nvalue)).into(), is_string)
    };

    let mut stmt = Query::select();
    stmt.distinct();
    for i in 0..keys.len() {
        stmt.expr_as(Expr::col((Pivot, nest_key_alias(i))), nest_key_alias(i));
    }
    stmt.expr_as(
        apply_arithmetic_op(&calc.op, nvalue_of(L), nvalue_of(R), is_string),
        Nvalue,
    );
    stmt.from_subquery(pivot_sub, Pivot);
    stmt.join_subquery(
        sea_query::JoinType::LeftJoin,
        left_sub,
        L,
        Expr::col((Pivot, nest_key_alias(0))).equals((L, nest_key_alias(0))),
    );
    stmt.join_subquery(
        sea_query::JoinType::LeftJoin,
        right_sub,
        R,
        Expr::col((Pivot, nest_key_alias(n_left)))
            .equals((R, nest_key_alias(0))),
    );
    for i in 0..keys.len() {
        stmt.and_where(Expr::col((Pivot, nest_key_alias(i))).is_not_null());
    }
    for scope in scopes {
        stmt.and_where(
            Expr::col((Pivot, Col::ItemId)).in_subquery(scope.clone()),
        );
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
        let (tt, _) = resolve_proj_operand_parts(&op).unwrap();
        assert_eq!(tt, Some("extension"));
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
        let (tt, expr) = resolve_proj_operand_parts(&op).unwrap();
        assert_eq!(tt, Some("path"));
        let mut select = Query::select();
        select.expr(expr);
        let sql = select.to_string(PostgresQueryBuilder);
        assert!(sql.contains("regexp_extract"));
    }
}
