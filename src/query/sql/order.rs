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

//! 解決済みの並び順（ResolvedOrder）を SQL の ORDER BY に適用する。
//! 直接カラムはそのまま、EAV タグ値のキーは src への相関サブクエリで引く。
//! キーのタグを持たない行は NULLS LAST で末尾に置く。

use super::subquery;
use super::util::coalesce_label_columns_as_string_for_row;
use crate::db::{
    Col, DuckDbFunc,
    Pronoun::{OrdGuard, OrdSrc},
    Src, Tbl,
};
use crate::query::lens_resolver::{
    ItemOrder, ItemOrderKey, LabelOrder, LabelOrderKey, TagOrderValue,
};
use sea_query::{
    Alias, BinOper, Expr, Func, NullOrdering, Order as SqlOrder, Query,
    SelectStatement, SimpleExpr,
};

/// `src` の item_id を FROM 句の外（相関サブクエリ内）から一意に参照する式。
/// OneView はテーブル名、Parquet は IntoTableRef が付ける別名 "src" で修飾する。
pub(super) fn src_item_id(src: &Src) -> SimpleExpr {
    match src {
        Src::OneView => Expr::col((Tbl::OneView, Col::ItemId)).into(),
        Src::Parquet(_) => Expr::col((Alias::new("src"), Col::ItemId)).into(),
    }
}

pub(super) fn hash_with_seed(keys: &[SimpleExpr], seed: u64) -> SimpleExpr {
    let combined: SimpleExpr = Func::cust(DuckDbFunc::Hash)
        .args(keys.iter().cloned().chain([Expr::val(seed).into()]))
        .into();
    Func::cust(DuckDbFunc::Hash).arg(combined).into()
}

/// 解決済みの並び順を `q` の ORDER BY に適用する。
/// `outer_item_id` は EAV タグ相関に使う「この行の item_id」を指す式
/// （呼び出し側の FROM/GROUP BY スコープで一意に参照できるもの）。
pub(super) fn apply_item_order(
    q: &mut SelectStatement,
    resolved: &[ItemOrder],
    src: &Src,
    outer_item_id: SimpleExpr,
    random_keys: &[SimpleExpr],
) {
    for ro in resolved {
        let order = if ro.desc {
            SqlOrder::Desc
        } else {
            SqlOrder::Asc
        };
        match &ro.key {
            ItemOrderKey::Column(col) => {
                q.order_by_with_nulls(*col, order, NullOrdering::Last);
            }
            ItemOrderKey::Attribute(col) => {
                let sub = row_value_of(
                    src,
                    &outer_item_id,
                    Expr::col((OrdSrc, *col)).into(),
                    ro.desc,
                );
                q.order_by_expr_with_nulls(
                    subquery(sub),
                    order,
                    NullOrdering::Last,
                );
            }
            ItemOrderKey::Tag {
                tag_type,
                value,
                guard,
            } => {
                let value = match value {
                    TagOrderValue::Column(col) => {
                        Expr::col((OrdSrc, *col)).into()
                    }
                    TagOrderValue::LabelText => {
                        coalesce_label_columns_as_string_for_row(Some(OrdSrc))
                    }
                };
                let mut sub = row_value_of(src, &outer_item_id, value, ro.desc);
                sub.and_where(
                    Expr::col((OrdSrc, Col::Type)).eq(tag_type.as_str()),
                );
                if let Some(guard) = guard {
                    sub.and_where(Expr::exists(
                        tag_rows_of(src, &outer_item_id, &guard.tag_type)
                            .cond_where(guard.value.to_condition(
                                guard.column,
                                BinOper::Equal,
                                false,
                            ))
                            .to_owned(),
                    ));
                }
                q.order_by_expr_with_nulls(
                    subquery(sub),
                    order,
                    NullOrdering::Last,
                );
            }
            ItemOrderKey::Presence { tag_type } => {
                q.order_by_expr(
                    Expr::exists(tag_rows_of(src, &outer_item_id, tag_type)),
                    order,
                );
            }
            ItemOrderKey::Random { seed } => {
                q.order_by_expr(
                    hash_with_seed(random_keys, *seed),
                    SqlOrder::Asc,
                );
            }
        }
    }
}

fn tag_rows_of(
    src: &Src,
    outer_item_id: &SimpleExpr,
    tag_type: &str,
) -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from_as(src, OrdGuard)
        .and_where(Expr::col((OrdGuard, Col::ItemId)).eq(outer_item_id.clone()))
        .and_where(Expr::col((OrdGuard, Col::Type)).eq(tag_type))
        .to_owned()
}

fn row_value_of(
    src: &Src,
    outer_item_id: &SimpleExpr,
    value: SimpleExpr,
    desc: bool,
) -> SelectStatement {
    let mut sub = Query::select();
    sub.expr(if desc {
        Func::max(value)
    } else {
        Func::min(value)
    })
    .from_as(src, OrdSrc)
    .and_where(Expr::col((OrdSrc, Col::ItemId)).eq(outer_item_id.clone()));
    sub
}

pub(super) fn apply_label_order(
    q: &mut SelectStatement,
    resolved: &[LabelOrder],
    labels: &[SimpleExpr],
) {
    for ro in resolved {
        let order = if ro.desc {
            SqlOrder::Desc
        } else {
            SqlOrder::Asc
        };
        match &ro.key {
            LabelOrderKey::Label { index } => {
                q.order_by_expr(labels[*index].clone(), order);
            }
            LabelOrderKey::Random { seed } => {
                q.order_by_expr(hash_with_seed(labels, *seed), SqlOrder::Asc);
            }
        }
    }
}
