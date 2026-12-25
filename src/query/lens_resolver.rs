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

//! # 物理解決器（Lens Resolver）
//!
//! Query AST を OneView の物理構造にマッピングします。
//!
//! ## 責務
//!
//! 1. **StorageMappingの決定: Fixed/Basic/Composite の判定
//! 2. **SQL型の解決**: タグに対応する物理的なSQL型を決定
//! 3. **物理解決済みノードの生成**: ResolvedNode への変換
//!
//! ## 処理フロー
//!
//! ```text
//! QueryNode (論理展開済み)
//!   ↓ resolve_query_node()
//! ResolvedNode (物理解決済み)
//!   ↓ sql.rs
//! SQL文（OneViewに対するクエリ）
//! ```

use crate::db::{BiticalType, Col};
use crate::query::ast::{
    ComparisonNode, ComparisonOp, NestNode, Operand, QueryNode,
};
use crate::query::lens_schema::{
    definition_candidates, definition_reserved_names, Lens, StorageMapping,
};
use crate::query::logical_schema::LogicalSchema;
use crate::query::sql::definition::{
    DefinitionBranch, NameFilter, ResolvedDefinition,
};
use crate::tag::OrderSource;
use crate::types::{
    Bitical, ItemKind, Label, Order, Origin, Rank, SType, TagType, TypedTag,
};
use anyhow::{bail, Result};
use duckdb::types::Value;
use sea_query::{BinOper, Condition, Expr, SelectStatement, SimpleExpr};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use strum::IntoEnumIterator;

/// 集約がまとめ直す group と、その group ごとの値。
pub struct AggregatedGroups<'a> {
    pub keys: &'a [ResolvedOperand],
    /// `|` で並ぶ投影のように、値が決まらない group なら None。
    pub nvalue: Option<&'a ResolvedOperand>,
    pub context: Option<&'a ResolvedNode>,
    /// nvalue が全て満たすべき比較。
    pub conditions: Vec<(ComparisonOp, NvalueRhs)>,
}

/// 物理マッピングが解決された後のクエリノード。
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedNode {
    And(Vec<ResolvedNode>),
    Or(Vec<ResolvedNode>),
    Difference(Box<ResolvedNode>, Box<ResolvedNode>),
    /// 投影クエリ用（ネスト構造を含む）。
    /// 深さ1の純粋なプロジェクション（例: `extension:`）も `keys: vec![op]` として表現する。
    Nest {
        keys: Vec<ResolvedOperand>,
        /// nvalue（評価値）。付与されている場合、算術演算や比較において
        /// 実際のラベル値の代わりに使用される（集合演算を除く）。
        /// 集約・スカラー・算術式のいずれも取りうる。
        nvalue: Option<ResolvedOperand>,
        /// このプロジェクション（およびそのnvalue集計）に適用されるべきフィルタ
        context: Option<Box<ResolvedNode>>,
    },
    /// 物理カラムへの直接マッチ。
    ColumnMatch {
        tag: SType,
        label: Label,
    },
    /// 物理カラムへの複数値 IN マッチ（オプティマイザによる集約）。
    ColumnMatchIn {
        target_col: Col,
        labels: Vec<Label>,
    },
    /// 物理カラムへの複数値 NOT IN マッチ（外部条件除外用）。
    ColumnMatchNotIn {
        target_col: Col,
        labels: Vec<Label>,
    },
    /// 定義アイテム参照 (`tag:"X"` / `type:"X"`)。
    /// definitions の定義行（item_kind=kind, definition=value）を参照し、
    /// 未登録なら value を representative とする Volatile を1行合成する。
    DefinitionRef {
        def: crate::query::sql::definition::ResolvedDefinition,
        /// representative の型解決用オペランド（value.tag_type() の TagRef）。
        operand: ResolvedOperand,
    },
    /// 物理的な条件。
    Match {
        tag_type: TagType,
        storage: StorageMapping,
        bitical_type: BiticalType,
        op: ComparisonOp,
        label: Label,
    },
    /// 物理的な複数値 IN マッチ（オプティマイザによる集約）。
    MatchIn {
        tag_type: Option<TagType>,
        target_col: Col,
        labels: Vec<Label>,
    },
    Aggregation(ResolvedAggregationNode),
    /// 集約結果との比較。
    AggregationMatch {
        agg: ResolvedAggregationNode,
        op: ComparisonOp,
        rhs: NvalueRhs,
    },
    /// 算術演算とリテラルの比較 (例: (1 + 2) :> size:)
    CalculationMatch {
        calc: ResolvedCalculationNode,
        op: ComparisonOp,
        rhs: NvalueRhs,
    },
    /// タグと算術演算の比較 (例: size: > (1000 + 500))
    TagCalculationMatch {
        tag: ResolvedOperand,
        op: ComparisonOp,
        calc: ResolvedCalculationNode,
    },
    AggregationCalculationMatch {
        agg: ResolvedAggregationNode,
        op: ComparisonOp,
        calc: ResolvedCalculationNode,
    },
    /// 集約関数同士の比較 (例: sum(size:) > sum(extension:h & size:))
    AggregationAggregationMatch {
        left: ResolvedAggregationNode,
        op: ComparisonOp,
        right: ResolvedAggregationNode,
    },
    /// 集約関数とタグの比較 (例: max(size:) == size:)
    AggregationTagMatch {
        agg: ResolvedAggregationNode,
        op: ComparisonOp,
        tag: ResolvedOperand,
    },
    /// タグ同士の比較 (例: width: > height:)
    TagTagMatch {
        left: ResolvedOperand,
        op: ComparisonOp,
        right: ResolvedOperand,
    },
    /// 算術演算同士の比較 (例: (size: - 100) :> (size: * 0.1))
    CalculationCalculationMatch {
        left_calc: ResolvedCalculationNode,
        op: ComparisonOp,
        right_calc: ResolvedCalculationNode,
    },
    /// リテラル同士のスカラー比較 (例: 10 > 2)
    ScalarMatch {
        left: Label,
        op: ComparisonOp,
        right: Label,
    },
    /// ラベル集合演算（Projection / Nest 同士の And/Or/Difference）。
    /// 例: `cat: & flavor:` → Intersect, `cat: | flavor:` → Union, `fruit: -: veggie:` → Except
    LabelSetOp {
        op: LabelSetOpKind,
        operands: Vec<ResolvedNode>,
    },
    /// nvalue 付き Nest への比較。フィルタされたラベル集合を返す。
    /// 例: `(parentdir: &: count(ext:jpg)) :> 10`
    NestMatch {
        keys: Vec<ResolvedOperand>,
        nvalue: ResolvedOperand,
        op: ComparisonOp,
        rhs: NvalueRhs,
        /// このプロジェクション（およびそのnvalue集計）に適用されるべきフィルタ
        context: Option<Box<ResolvedNode>>,
    },
    /// nvalue 付き Nest 同士の比較または算術演算。
    /// - op: Comparison → フィルタ結果（どのグループが条件を満たすか）
    /// - op: Arithmetic → nvalue 付き Nest 結果（各グループの計算値）
    NestNestMatch {
        left_keys: Vec<ResolvedOperand>,
        left_nvalue: ResolvedOperand,
        left_context: Option<Box<ResolvedNode>>,
        op: NestMatchOp,
        right_keys: Vec<ResolvedOperand>,
        right_nvalue: ResolvedOperand,
        right_context: Option<Box<ResolvedNode>>,
    },
    /// 同じキーの比較を、同じ group で全て満たすかどうかで判定する連鎖比較。
    ChainedComparison(Vec<ResolvedNode>),
    /// 日付の絞り込み（区間 or 周期的なスロット制約）への物理マッチ。
    DateTimeMatch {
        tag_type: TagType,
        storage: StorageMapping,
        op: crate::query::ast::BasicOp,
        range: crate::types::DateTimeRange,
    },
    /// 外部 Itemfile ストレージ（`itemdata:` 等）に対する比較マッチ。
    ItemfileMatch {
        op: ComparisonOp,
        label: Label,
    },
    /// 外部 Itemfile ストレージ（`itemdata:`）の投影。
    ItemfileProjection {
        context: Option<Box<ResolvedNode>>,
    },
}

/// ラベル集合演算の種類。
#[derive(Debug, Clone, PartialEq)]
pub enum LabelSetOpKind {
    Intersect,
    Union,
    Except,
}

/// nvalue 付き Nest 同士を結ぶ演算子。
/// 比較（フィルタ）を扱う。
#[derive(Debug, Clone, PartialEq)]
pub enum NestMatchOp {
    Comparison(ComparisonOp),
}

/// nvalue 比較の右辺制約。ラベルの等値/順序比較、または日付の区間・スロット制約。
#[derive(Debug, Clone, PartialEq)]
pub enum NvalueRhs {
    Label(Label),
    DateTime(crate::types::DateTimeRange),
}

#[derive(Debug, PartialEq, Clone)]
pub enum ResolvedAggregationNode {
    Count(Box<ResolvedNode>),
    Arithmetic {
        op: crate::query::ast::ArithmeticAggOp,
        inner: Box<ResolvedNode>,
    },
}

impl ResolvedAggregationNode {
    /// 集約ノードの内部 ResolvedNode を返します。
    pub fn inner_node(&self) -> &ResolvedNode {
        match self {
            ResolvedAggregationNode::Count(inner) => inner,
            ResolvedAggregationNode::Arithmetic { inner, .. } => inner,
        }
    }

    /// 表示されるラベルの集合をそのまま数える `count` なら、その集合演算を返す。
    pub fn counted_label_set(
        &self,
    ) -> Option<(&LabelSetOpKind, &[ResolvedNode])> {
        let ResolvedAggregationNode::Count(inner) = self else {
            return None;
        };
        let ResolvedNode::LabelSetOp { op, operands } =
            inner.get_label_set_op()?
        else {
            return None;
        };
        // キーが2つ以上の差集合は、ラベルではなくアイテムを除く
        let removes_items = matches!(op, LabelSetOpKind::Except)
            && operands[0]
                .get_projection_operands()
                .is_some_and(|keys| keys.len() > 1);
        (!removes_items
            && !inner.has_definition_branch()
            && operands.iter().all(|n| n.has_selectable_labels()))
        .then_some((op, operands.as_slice()))
    }

    pub fn aggregated_groups(&self) -> Option<AggregatedGroups<'_>> {
        match self.counted_label_set() {
            Some(_) => None,
            None => self.inner_node().aggregated_groups(),
        }
    }

    pub fn is_string_type(&self) -> bool {
        match self {
            ResolvedAggregationNode::Count(_) => false,
            ResolvedAggregationNode::Arithmetic { inner, .. } => {
                // nvalue が付与されている場合は、nvalue 自体の型をチェックする
                if let Some(nvalue) = inner.aggregated_nvalue() {
                    let res = nvalue.is_string_type();
                    if std::env::var("TTFM_DEBUG").is_ok() {
                        println!("DEBUG: ResolvedAggregationNode::is_string_type: derived from nvalue={:?} -> {}", nvalue, res);
                    }
                    return res;
                }
                let (_, _, operand) = inner.extract_agg_parts();
                let res =
                    operand.map(|op| op.is_string_type()).unwrap_or(false);
                if std::env::var("TTFM_DEBUG").is_ok() {
                    println!("DEBUG: ResolvedAggregationNode::is_string_type: derived from operand={:?} -> {}", operand, res);
                }
                res
            }
        }
    }
}

/// 算術演算のオペランド（解決済み）
#[derive(Debug, PartialEq, Clone)]
pub enum ResolvedOperand {
    /// リテラル値（数値または文字列）
    Literal(Label),
    /// タグ参照（投影キー）
    TagRef {
        tag_type: TagType,
        storage: StorageMapping,
        bitical_type: BiticalType,
    },
    /// ラベルグルーピング（パターン抽出キー）
    LabelGrouping {
        tag_type: TagType,
        pattern: String,
        storage: StorageMapping,
        bitical_type: BiticalType,
    },
    /// ネストした算術演算
    Calculation(Box<ResolvedCalculationNode>),
    /// 集約関数（スカラー値を返す）
    Aggregation(ResolvedAggregationNode),
}

impl ResolvedOperand {
    /// 集約関数が含まれているかチェックします。
    pub fn contains_aggregation(&self) -> bool {
        match self {
            ResolvedOperand::Aggregation(_) => true,
            ResolvedOperand::Calculation(calc) => calc.contains_aggregation(),
            _ => false,
        }
    }

    pub fn to_condition(&self) -> Condition {
        match self {
            ResolvedOperand::Literal(_) => Condition::all(),
            ResolvedOperand::TagRef { storage, .. } => cond_projection(storage),
            ResolvedOperand::LabelGrouping {
                storage, pattern, ..
            } => crate::query::sql::util::build_label_grouping_match_cond(
                storage, pattern,
            ),
            ResolvedOperand::Calculation(calc) => calc.to_condition(),
            ResolvedOperand::Aggregation(_) => Condition::all(),
        }
    }

    /// タグ参照が含まれているかチェックします（EAV 計算比較用）。
    pub fn contains_tag(&self) -> bool {
        match self {
            ResolvedOperand::TagRef { storage, .. }
            | ResolvedOperand::LabelGrouping { storage, .. } => {
                matches!(storage, StorageMapping::Basic { .. })
            }
            ResolvedOperand::Calculation(calc) => calc.contains_tag(),
            _ => false,
        }
    }

    /// タグ参照を含まない純粋なスカラー式かどうかを判定します。
    /// リテラルと集約関数のみで構成される場合に true を返します。
    pub fn is_pure_scalar(&self) -> bool {
        match self {
            ResolvedOperand::Literal(_) | ResolvedOperand::Aggregation(_) => {
                true
            }
            ResolvedOperand::Calculation(calc) => {
                calc.left.is_pure_scalar() && calc.right.is_pure_scalar()
            }
            ResolvedOperand::TagRef { .. }
            | ResolvedOperand::LabelGrouping { .. } => false,
        }
    }

    /// オペランドの値（Value）を人間が読みやすいラベル文字列に変換します。
    pub fn resolve_label(&self, lens: &Lens, value: &Value) -> String {
        match self {
            ResolvedOperand::TagRef { tag_type, .. }
            | ResolvedOperand::LabelGrouping { tag_type, .. } => {
                lens.resolve_label(tag_type, value).as_str()
            }
            _ => {
                // Calculation 等の場合はデフォルトの 'nvalue' として解決（数値フォーマット等）。
                lens.resolve_label(&TagType::from("nvalue"), value).as_str()
            }
        }
    }

    /// 文字列型かどうかを判定します。
    pub fn is_string_type(&self) -> bool {
        match self {
            ResolvedOperand::Literal(label) => {
                matches!(label.resolved_value(), Bitical::String(_))
            }
            ResolvedOperand::TagRef {
                tag_type,
                bitical_type,
                ..
            } => {
                // 標準タグ (Base) の VARCHAR は確実に文字列として扱う。
                // カスタムタグ (Custom) は、暗黙の数値演算を許容するため、ここでの文字列判定からは除外する。
                !matches!(tag_type, TagType::Custom(_))
                    && matches!(bitical_type, BiticalType::String)
            }
            ResolvedOperand::LabelGrouping { .. } => true,
            ResolvedOperand::Calculation(calc) => {
                calc.left.is_string_type() && calc.right.is_string_type()
            }
            ResolvedOperand::Aggregation(agg) => agg.is_string_type(),
        }
    }

    pub fn get_storage(&self) -> Option<&StorageMapping> {
        extract_storage_from_operand(self)
    }

    /// 直接の子オペランドを返す。
    /// - `Calculation`: left / right
    /// - `Aggregation`: 集約内部のプロジェクションオペランド（存在する場合）
    pub fn children(&self) -> Vec<&ResolvedOperand> {
        match self {
            ResolvedOperand::Calculation(calc) => vec![&calc.left, &calc.right],
            ResolvedOperand::Aggregation(agg) => {
                let inner = match agg {
                    ResolvedAggregationNode::Count(node) => node,
                    ResolvedAggregationNode::Arithmetic { inner, .. } => inner,
                };
                let (_, _, operand) = inner.extract_agg_parts();
                operand.map(|op| vec![op]).unwrap_or_default()
            }
            _ => vec![],
        }
    }

    /// ツリーを後順（post-order）で fold する。
    /// 葉から順に `f(node, child_results)` が呼ばれる。
    pub fn fold<T, F>(&self, f: &F) -> T
    where
        F: Fn(&ResolvedOperand, Vec<T>) -> T,
    {
        let child_results =
            self.children().into_iter().map(|c| c.fold(f)).collect();
        f(self, child_results)
    }

    /// 深さ優先（前順）で全オペランドを列挙する。
    pub fn walk(&self) -> Vec<&ResolvedOperand> {
        let mut result = vec![self];
        for child in self.children() {
            result.extend(child.walk());
        }
        result
    }
}

/// 算術演算の解決済みノード
#[derive(Debug, PartialEq, Clone)]
pub struct ResolvedCalculationNode {
    pub left: ResolvedOperand,
    pub op: crate::query::ast::ArithmeticOp,
    pub right: ResolvedOperand,
}

impl ResolvedCalculationNode {
    /// 集約関数が含まれているかチェックします。
    pub fn contains_aggregation(&self) -> bool {
        self.left.contains_aggregation() || self.right.contains_aggregation()
    }

    /// タグ参照が含まれているかチェックします（EAV 計算比較用）。
    pub fn contains_tag(&self) -> bool {
        self.left.contains_tag() || self.right.contains_tag()
    }

    pub fn to_condition(&self) -> Condition {
        self.left.to_condition().add(self.right.to_condition())
    }
}

impl ResolvedNode {
    /// 直接の子 `ResolvedNode` を返す。
    /// `build_pick_sql` が再帰する対象のみを含む。
    pub fn children(&self) -> Vec<&ResolvedNode> {
        match self {
            ResolvedNode::And(nodes) | ResolvedNode::Or(nodes) => {
                nodes.iter().collect()
            }
            ResolvedNode::LabelSetOp { operands, .. } => {
                operands.iter().collect()
            }
            ResolvedNode::Difference(l, r) => vec![l.as_ref(), r.as_ref()],

            ResolvedNode::Nest {
                context: Some(ctx), ..
            }
            | ResolvedNode::ItemfileProjection { context: Some(ctx) } => {
                vec![ctx.as_ref()]
            }
            _ => vec![],
        }
    }

    /// ツリーを後順（post-order）で fold する。
    /// 葉から順に `f(node, child_results)` が呼ばれる。
    pub fn fold<T, F>(&self, f: &F) -> T
    where
        F: Fn(&ResolvedNode, Vec<T>) -> T,
    {
        let child_results =
            self.children().into_iter().map(|c| c.fold(f)).collect();
        f(self, child_results)
    }

    /// 深さ優先（前順）で全ノードを列挙する。
    /// Aggregation 系ノードの inner_node にも降りる。
    /// fold() は children() ベースのまま変更しない。
    pub fn walk(&self) -> Vec<&ResolvedNode> {
        let mut result = vec![self];
        for child in self.children() {
            result.extend(child.walk());
        }
        // children() に含まれない Aggregation の inner_node にも降りる
        match self {
            ResolvedNode::Aggregation(agg)
            | ResolvedNode::AggregationMatch { agg, .. }
            | ResolvedNode::AggregationTagMatch { agg, .. }
            | ResolvedNode::AggregationCalculationMatch { agg, .. } => {
                result.extend(agg.inner_node().walk());
            }
            ResolvedNode::AggregationAggregationMatch {
                left, right, ..
            } => {
                result.extend(left.inner_node().walk());
                result.extend(right.inner_node().walk());
            }
            ResolvedNode::ChainedComparison(nodes) => {
                result.extend(nodes.iter().flat_map(Self::walk));
            }
            _ => {}
        }
        result
    }

    /// 自身、または入れ子のいずれかに Projection / NestMatch を含むかチェックします。
    pub fn is_projection_recursive(&self) -> bool {
        match self {
            ResolvedNode::Nest { .. }
            | ResolvedNode::NestMatch { .. }
            | ResolvedNode::NestNestMatch { .. }
            | ResolvedNode::ChainedComparison(_)
            | ResolvedNode::LabelSetOp { .. }
            | ResolvedNode::ItemfileProjection { .. } => true,
            ResolvedNode::And(nodes) | ResolvedNode::Or(nodes) => {
                nodes.iter().any(|n| n.is_projection_recursive())
            }
            ResolvedNode::Difference(l, r) => {
                l.is_projection_recursive() || r.is_projection_recursive()
            }

            _ => false,
        }
    }

    /// 自身、または入れ子のいずれかが外部 Itemfile ストレージを参照するか。
    pub fn uses_external_storage(&self) -> bool {
        match self {
            ResolvedNode::ItemfileMatch { .. }
            | ResolvedNode::ItemfileProjection { .. } => true,
            ResolvedNode::And(nodes) | ResolvedNode::Or(nodes) => {
                nodes.iter().any(Self::uses_external_storage)
            }
            ResolvedNode::Difference(l, r) => {
                l.uses_external_storage() || r.uses_external_storage()
            }
            ResolvedNode::ChainedComparison(nodes) => {
                nodes.iter().any(Self::uses_external_storage)
            }
            ResolvedNode::LabelSetOp { operands, .. } => {
                operands.iter().any(Self::uses_external_storage)
            }
            ResolvedNode::Nest {
                context: Some(ctx), ..
            }
            | ResolvedNode::NestMatch {
                context: Some(ctx), ..
            } => ctx.uses_external_storage(),
            ResolvedNode::NestNestMatch {
                left_context,
                right_context,
                ..
            } => {
                left_context
                    .as_deref()
                    .is_some_and(Self::uses_external_storage)
                    || right_context
                        .as_deref()
                        .is_some_and(Self::uses_external_storage)
            }
            ResolvedNode::Aggregation(agg)
            | ResolvedNode::AggregationMatch { agg, .. }
            | ResolvedNode::AggregationTagMatch { agg, .. }
            | ResolvedNode::AggregationCalculationMatch { agg, .. } => {
                agg.inner_node().uses_external_storage()
            }
            ResolvedNode::AggregationAggregationMatch {
                left, right, ..
            } => {
                left.inner_node().uses_external_storage()
                    || right.inner_node().uses_external_storage()
            }
            _ => false,
        }
    }

    /// 外部ストレージ条件を `itemfile:*` の健全な上位集合へ置換する。
    /// `Difference` の右辺が外部ストレージを参照する場合は候補を取りこぼさないよう右辺を落とす。
    pub fn candidate_query(&self) -> ResolvedNode {
        match self {
            ResolvedNode::And(nodes) => ResolvedNode::And(
                nodes.iter().map(Self::candidate_query).collect(),
            ),
            ResolvedNode::Or(nodes) => ResolvedNode::Or(
                nodes.iter().map(Self::candidate_query).collect(),
            ),
            ResolvedNode::Difference(a, b) => {
                if b.uses_external_storage() {
                    a.candidate_query()
                } else {
                    ResolvedNode::Difference(
                        Box::new(a.candidate_query()),
                        b.clone(),
                    )
                }
            }
            ResolvedNode::ItemfileMatch { .. } => itemfile_wildcard_match(),
            ResolvedNode::ItemfileProjection { context } => match context {
                Some(ctx) => ResolvedNode::And(vec![
                    itemfile_wildcard_match(),
                    ctx.candidate_query(),
                ]),
                None => itemfile_wildcard_match(),
            },
            other => other.clone(),
        }
    }

    /// 自身、または入れ子の全ての Projection にコンテキストを注入します。
    /// group ごとの値や比較は括弧の内側で決まるので、集計範囲は狭めません。
    pub fn inject_context(&mut self, context: ResolvedNode) {
        match self {
            ResolvedNode::Nest {
                nvalue: None,
                context: ref mut ctx,
                ..
            }
            | ResolvedNode::ItemfileProjection {
                context: ref mut ctx,
            } => {
                if let Some(old) = ctx.take() {
                    // 既存のコンテキストがある場合は And で結合
                    *ctx =
                        Some(Box::new(ResolvedNode::And(vec![*old, context])));
                } else {
                    *ctx = Some(Box::new(context));
                }
            }
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::LabelSetOp {
                operands: nodes, ..
            } => {
                for n in nodes {
                    n.inject_context(context.clone());
                }
            }
            ResolvedNode::Difference(l, r) => {
                l.inject_context(context.clone());
                r.inject_context(context);
            }
            _ => {}
        }
    }

    /// 同じ group の集約を比べる比較かどうかを返します。
    fn compares_aggregates(&self) -> bool {
        match self {
            ResolvedNode::NestMatch { nvalue, .. } => {
                nvalue.contains_aggregation()
            }
            ResolvedNode::NestNestMatch {
                left_keys,
                left_nvalue,
                right_keys,
                ..
            } => left_keys == right_keys && left_nvalue.contains_aggregation(),
            _ => false,
        }
    }

    fn compared_keys(&self) -> Option<&[ResolvedOperand]> {
        match self {
            ResolvedNode::NestMatch { keys, .. }
            | ResolvedNode::NestNestMatch {
                left_keys: keys, ..
            } => Some(keys),
            ResolvedNode::ChainedComparison(nodes) => {
                nodes.first()?.compared_keys()
            }
            _ => None,
        }
    }

    /// このノードを sea_query::Condition に変換します。
    pub fn to_condition(&self) -> Condition {
        match self {
            ResolvedNode::And(nodes)
            | ResolvedNode::ChainedComparison(nodes) => cond_and(nodes),
            ResolvedNode::Or(nodes) => cond_or(nodes),
            ResolvedNode::Difference(l, _r) => {
                // DIFFERENCE は WHERE 句単体では表現しきれない（通常 EXCEPT を使用）
                // ただしサブクエリ等で使用するための基本的な条件を返す
                l.to_condition()
            }

            ResolvedNode::Nest { keys, context, .. } => {
                let mut cond = keys.first().unwrap().to_condition();
                if let Some(ctx) = context {
                    cond = cond.add(ctx.to_condition());
                }
                cond
            }
            ResolvedNode::NestMatch { keys, context, .. } => {
                let mut cond = Condition::all();
                for k in keys {
                    cond = cond.add(k.to_condition());
                }
                if let Some(ctx) = context {
                    cond = cond.add(ctx.to_condition());
                }
                cond
            }
            ResolvedNode::ColumnMatch { tag, label } => {
                cond_column_match(*tag, label)
            }
            ResolvedNode::ColumnMatchIn { target_col, labels } => {
                let exprs: Vec<SimpleExpr> = labels
                    .iter()
                    .map(|l| l.resolved_value().to_simple_expr())
                    .collect();
                Condition::all().add(Expr::col(*target_col).is_in(exprs))
            }
            ResolvedNode::ColumnMatchNotIn { target_col, labels } => {
                let exprs: Vec<SimpleExpr> = labels
                    .iter()
                    .map(|l| l.resolved_value().to_simple_expr())
                    .collect();
                Condition::all().add(Expr::col(*target_col).is_not_in(exprs))
            }
            ResolvedNode::DefinitionRef { def, .. } => {
                // 定義行: type='definition', label_str=value, item_kind=kind。
                // （Volatile fallback は pick/fetch SQL 側で合成。Condition では Stored 部分のみ表現）
                Condition::all()
                    .add(Expr::col(Col::Type).eq("definition"))
                    .add(
                        Expr::col(Col::LabelStr)
                            .eq(def.value.value().as_display_name()),
                    )
                    .add(Expr::col(Col::ItemKind).eq(def.kind.as_str()))
            }
            ResolvedNode::Match {
                storage,
                bitical_type,
                op,
                label,
                ..
            } => storage.to_condition(*op, label, *bitical_type),
            ResolvedNode::MatchIn {
                tag_type,
                target_col,
                labels,
            } => {
                let exprs: Vec<SimpleExpr> = labels
                    .iter()
                    .map(|l| l.resolved_value().to_simple_expr())
                    .collect();
                let mut cond = Condition::all();
                if let Some(tag_type) = tag_type {
                    cond =
                        cond.add(crate::query::lens_schema::check_tag_match(
                            tag_type.as_str(),
                        ));
                }
                cond.add(Expr::col(*target_col).is_in(exprs))
            }
            ResolvedNode::Aggregation(_)
            | ResolvedNode::AggregationMatch { .. } => {
                // 集約は基本的に SELECT 句または HAVING 句で扱われる
                Condition::any()
            }
            ResolvedNode::CalculationMatch { .. }
            | ResolvedNode::TagCalculationMatch { .. }
            | ResolvedNode::AggregationCalculationMatch { .. }
            | ResolvedNode::AggregationAggregationMatch { .. }
            | ResolvedNode::AggregationTagMatch { .. }
            | ResolvedNode::TagTagMatch { .. }
            | ResolvedNode::CalculationCalculationMatch { .. }
            | ResolvedNode::NestNestMatch { .. }
            | ResolvedNode::ScalarMatch { .. }
            | ResolvedNode::LabelSetOp { .. }
            | ResolvedNode::DateTimeMatch { .. }
            | ResolvedNode::ItemfileMatch { .. }
            | ResolvedNode::ItemfileProjection { .. } => {
                // 算術演算や集約比較は、単一の WHERE 句の Condition だけでは不十分な場合が多いため、
                // build_pick_sql 側で完全に SelectStatement を構築する。
                // 連結用には Condition::any() を返しておく。
                Condition::any()
            }
        }
    }

    /// このノードが投影（Nest）を目的としている場合、その対象の型を返します。
    pub fn get_projection(&self) -> Option<TagType> {
        match self {
            ResolvedNode::Nest { keys, .. } => {
                extract_tag_type_from_operand(keys.first().unwrap())
            }
            ResolvedNode::NestMatch { keys, .. } => {
                extract_tag_type_from_operand(keys.first().unwrap())
            }
            ResolvedNode::NestNestMatch { .. } => None, // 比較演算子 → フラットリスト (Lv.1)
            ResolvedNode::ItemfileProjection { .. } => {
                Some(TagType::Base(SType::Itemdata))
            }
            // Intersect: 常に先頭オペランドの投影型を返す
            // 仕様: Proj/Nest の & 演算は結果が必ず Lv.2+ Projection になる
            ResolvedNode::LabelSetOp {
                op: LabelSetOpKind::Intersect,
                operands,
            } => operands.first().and_then(|n| n.get_projection()),
            // Union:
            //   同一キー構造 → Lv.n（ラベル値の和集合）
            //   Lv.2 | Lv.2（異なるキー）→ Lv.2（混合 Projection）
            //   Lv.3+ | Lv.3+（共通プレフィックスなし）→ Lv.1（フラット、None）
            ResolvedNode::LabelSetOp {
                op: LabelSetOpKind::Union,
                operands,
            } => {
                let first =
                    operands.first().and_then(|n| n.get_projection())?;
                if operands
                    .iter()
                    .all(|n| n.get_projection() == Some(first.clone()))
                {
                    Some(first)
                } else {
                    // Lv.2 | Lv.2（異なるキー）→ Lv.2 混合 Projection
                    let all_lv2 = operands
                        .iter()
                        .all(|n| get_nest_keys_len(n) == Some(1));
                    if all_lv2 {
                        Some(first)
                    } else {
                        None
                    }
                }
            }
            // Except: 左辺が Proj/Nest なら左辺の投影型を返す
            //   仕様: Lv.n(Proj/Nest) -: Lv.m → Lv.n
            //         TypedTag -: Proj → Lv.1 (左辺の get_projection が None → None)
            ResolvedNode::LabelSetOp {
                op: LabelSetOpKind::Except,
                operands,
            } => operands.first().and_then(|n| n.get_projection()),
            ResolvedNode::And(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                nodes.iter().find_map(|n| n.get_projection())
            }
            ResolvedNode::Or(nodes) => {
                // Or は全オペランドが同一ルートタグの場合のみ Some を返す（混在は None → 2-C フラット）
                let first = nodes.first().and_then(|n| n.get_projection())?;
                if nodes
                    .iter()
                    .all(|n| n.get_projection() == Some(first.clone()))
                {
                    Some(first)
                } else {
                    None
                }
            }
            ResolvedNode::Difference(l, _) => l.get_projection(),
            _ => None,
        }
    }

    /// 結果行が representative を持ち nest decode 経路でデコードすべきか。
    /// projection に加え、Or 経由で到達可能な DefinitionRef 枝を含む場合も
    /// true（fetch SQL の representative 列の有無と decode 経路の選択を
    /// 同一条件に揃える）。
    pub fn has_representative(&self) -> bool {
        self.get_projection().is_some() || self.has_definition_branch()
    }

    pub fn is_pure_definition(&self) -> bool {
        match self {
            ResolvedNode::DefinitionRef { .. } => true,
            ResolvedNode::Or(nodes) | ResolvedNode::And(nodes) => {
                !nodes.is_empty()
                    && nodes.iter().all(|n| n.is_pure_definition())
            }
            ResolvedNode::Difference(l, r) => {
                l.is_pure_definition() && r.is_pure_definition()
            }
            _ => false,
        }
    }

    pub(crate) fn has_definition_branch(&self) -> bool {
        self.is_pure_definition() || !self.definition_branches(true).is_empty()
    }

    pub(crate) fn definition_branches(
        &self,
        unregistered_only: bool,
    ) -> Vec<DefinitionBranch> {
        match self {
            ResolvedNode::DefinitionRef { def, .. } => {
                vec![DefinitionBranch::new(if unregistered_only {
                    def.unregistered()
                } else {
                    def.clone()
                })]
            }
            ResolvedNode::Or(nodes) => nodes
                .iter()
                .flat_map(|n| n.definition_branches(unregistered_only))
                .collect(),
            ResolvedNode::And(nodes) => {
                let per_node: Vec<Vec<DefinitionBranch>> = nodes
                    .iter()
                    .map(|n| n.definition_branches(unregistered_only))
                    .collect();
                if per_node.iter().any(Vec::is_empty) {
                    return Vec::new();
                }
                let Some((first, others)) = per_node.split_first() else {
                    return Vec::new();
                };
                first
                    .iter()
                    .map(|b| {
                        others.iter().fold(b.clone(), |b, o| {
                            b.filtered(NameFilter::In(o.clone()))
                        })
                    })
                    .collect()
            }
            ResolvedNode::Difference(l, r) => {
                let right = r.definition_branches(unregistered_only);
                l.definition_branches(unregistered_only)
                    .into_iter()
                    .map(|b| {
                        if right.is_empty() {
                            b
                        } else {
                            b.filtered(NameFilter::NotIn(right.clone()))
                        }
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    pub(crate) fn without_unregistered_definitions(&self) -> Cow<'_, Self> {
        let ResolvedNode::Or(nodes) = self else {
            return Cow::Borrowed(self);
        };
        let mut kept: Vec<ResolvedNode> = nodes
            .iter()
            .filter(|n| {
                !matches!(n, ResolvedNode::DefinitionRef { def, .. } if !def.recorded)
            })
            .cloned()
            .collect();
        match kept.len() {
            0 => Cow::Borrowed(self),
            n if n == nodes.len() => Cow::Borrowed(self),
            1 => Cow::Owned(kept.remove(0)),
            _ => Cow::Owned(ResolvedNode::Or(kept)),
        }
    }

    pub(crate) fn is_boolean_only(&self) -> bool {
        match self {
            ResolvedNode::AggregationMatch { .. }
            | ResolvedNode::AggregationAggregationMatch { .. }
            | ResolvedNode::AggregationCalculationMatch { .. }
            | ResolvedNode::AggregationTagMatch { .. }
            | ResolvedNode::ScalarMatch { .. } => true,
            ResolvedNode::CalculationMatch { calc, .. } => !calc.contains_tag(),
            ResolvedNode::CalculationCalculationMatch {
                left_calc,
                right_calc,
                ..
            } => !left_calc.contains_tag() && !right_calc.contains_tag(),
            _ => false,
        }
    }

    pub(crate) fn is_scalar(&self) -> bool {
        match self {
            ResolvedNode::Aggregation(_)
            | ResolvedNode::AggregationMatch { .. }
            | ResolvedNode::AggregationAggregationMatch { .. }
            | ResolvedNode::AggregationCalculationMatch { .. }
            | ResolvedNode::AggregationTagMatch { .. }
            | ResolvedNode::ScalarMatch { .. }
            | ResolvedNode::NestMatch { .. } => true,
            ResolvedNode::Nest { keys, .. } => keys.first().is_some_and(|k| {
                k.contains_aggregation() || k.is_pure_scalar()
            }),
            ResolvedNode::CalculationMatch { calc, .. } => !calc.contains_tag(),
            ResolvedNode::CalculationCalculationMatch {
                left_calc,
                right_calc,
                ..
            } => !left_calc.contains_tag() && !right_calc.contains_tag(),
            ResolvedNode::NestNestMatch {
                op: NestMatchOp::Comparison(_),
                right_nvalue: ResolvedOperand::Literal(_),
                ..
            } => true,
            ResolvedNode::And(nodes) | ResolvedNode::Or(nodes) => {
                !nodes.is_empty() && nodes.iter().all(|n| n.is_boolean_only())
            }
            _ => false,
        }
    }

    /// Or が異なるタグ型のオペランドを混在させる「混在投影」クエリかどうかを返します。
    pub fn is_mixed_projection_query(&self) -> bool {
        match self {
            ResolvedNode::Or(nodes) => {
                // すべてのオペランドが同一ルートタグを持てば混在ではない
                let projs: Vec<_> =
                    nodes.iter().map(|n| n.get_projection()).collect();
                let first = projs.first().and_then(|t| t.clone());
                first.is_none() || projs.iter().any(|t| *t != first)
            }
            ResolvedNode::And(nodes) => {
                nodes.iter().any(|n| n.is_mixed_projection_query())
            }
            _ => false,
        }
    }

    pub fn get_nvalue(&self) -> Option<&ResolvedOperand> {
        match self {
            ResolvedNode::Nest { nvalue, .. } => nvalue.as_ref(),
            ResolvedNode::NestMatch { nvalue, .. } => Some(nvalue),
            ResolvedNode::NestNestMatch { left_nvalue, .. } => {
                Some(left_nvalue)
            }
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                Self::projecting_first(nodes).find_map(|n| n.get_nvalue())
            }
            ResolvedNode::Difference(l, _) => l.get_nvalue(),
            _ => None,
        }
    }

    /// nvalueの再構築（主に算術演算のNestNestMatch用）
    /// get_nvalue() は参照を返すが、NestNestMatch(Arithmetic) の場合は
    /// 左右のオペランドを結合したCalculationを所有権付きで返す必要があるため新設。
    pub fn get_nvalue_combined(&self) -> Option<ResolvedOperand> {
        match self {
            ResolvedNode::Nest { nvalue, .. } => nvalue.clone(),
            ResolvedNode::NestMatch { nvalue, .. } => Some(nvalue.clone()),
            ResolvedNode::NestNestMatch { left_nvalue, .. } => {
                Some(left_nvalue.clone())
            }
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                Self::projecting_first(nodes)
                    .find_map(|n| n.get_nvalue_combined())
            }
            ResolvedNode::Difference(l, _) => l.get_nvalue_combined(),
            _ => None,
        }
    }

    /// Nest が Calculation を含むかどうか（ラベルグループ取得時に使用）
    pub fn get_projection_operand(&self) -> Option<&ResolvedOperand> {
        match self {
            ResolvedNode::Nest { keys, .. } => keys.first(),
            ResolvedNode::NestMatch { keys, .. } => keys.first(),
            ResolvedNode::NestNestMatch { left_keys, .. } => left_keys.first(),
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                Self::projecting_first(nodes)
                    .find_map(|n| n.get_projection_operand())
            }
            ResolvedNode::Difference(l, _) => l.get_projection_operand(),
            ResolvedNode::DefinitionRef { operand, .. } => Some(operand),
            _ => None,
        }
    }

    pub fn get_projection_operands(&self) -> Option<&[ResolvedOperand]> {
        match self {
            ResolvedNode::Nest { keys, .. }
            | ResolvedNode::NestMatch { keys, .. } => Some(keys.as_slice()),
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                Self::projecting_first(nodes)
                    .find_map(|n| n.get_projection_operands())
            }
            ResolvedNode::Difference(l, _) => l.get_projection_operands(),
            node => node
                .get_projection_operand()
                .map(|op| std::slice::from_ref(op)),
        }
    }

    /// nvalue の集計範囲を取得します。
    pub fn get_context(&self) -> Option<&ResolvedNode> {
        match self {
            ResolvedNode::Nest { context, .. }
            | ResolvedNode::NestMatch { context, .. } => context.as_deref(),
            ResolvedNode::NestNestMatch { left_context, .. } => {
                left_context.as_deref()
            }
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                Self::projecting_first(nodes)
                    .find(|n| n.get_nvalue().is_some())?
                    .get_context()
            }
            ResolvedNode::Difference(l, _) => l.get_context(),
            _ => None,
        }
    }

    /// `&` などで並ぶノードを、投影として表示されるものから順に返します。
    fn projecting_first(
        nodes: &[ResolvedNode],
    ) -> impl Iterator<Item = &ResolvedNode> + Clone {
        let (projecting, others): (Vec<_>, Vec<_>) =
            nodes.iter().partition(|n| n.get_projection().is_some());
        projecting.into_iter().chain(others)
    }

    /// nvalue を持たない投影を返します。nvalue 付きの投影や比較と組み合わされて、
    /// 集約の対象がそちらになるときは None。
    pub fn bare_projection(&self) -> Option<&ResolvedOperand> {
        match self {
            ResolvedNode::Nest {
                keys, nvalue: None, ..
            } => keys.first(),
            ResolvedNode::And(nodes) if self.projected_groups().is_none() => {
                nodes.iter().find_map(|n| n.bare_projection())
            }
            ResolvedNode::Or(nodes) if !self.has_group_values() => {
                nodes.iter().find_map(|n| n.bare_projection())
            }
            ResolvedNode::Difference(l, _) => l.bare_projection(),
            _ => None,
        }
    }

    /// group ごとの値や、その比較を含むかどうかを返します。
    fn has_group_values(&self) -> bool {
        match self {
            ResolvedNode::Nest { nvalue, .. } => nvalue.is_some(),
            ResolvedNode::And(nodes) | ResolvedNode::Or(nodes) => {
                nodes.iter().any(Self::has_group_values)
            }
            ResolvedNode::Difference(l, _) => l.has_group_values(),
            _ => self.compared_keys().is_some(),
        }
    }

    /// このノードを表示したときに並ぶ投影を返します。比較の結果はフラットリストなので含めません。
    fn projections(&self) -> Vec<&ResolvedNode> {
        match self {
            ResolvedNode::Nest { .. } => vec![self],
            ResolvedNode::And(nodes) => {
                nodes.iter().flat_map(Self::projections).collect()
            }
            ResolvedNode::Or(nodes)
                if self.get_projection().is_some()
                    && self.get_nvalue_condition().is_none() =>
            {
                nodes.iter().flat_map(Self::projections).collect()
            }
            ResolvedNode::Difference(l, _) => l.projections(),
            _ => Vec::new(),
        }
    }

    /// 集約がまとめ直す group を返します。
    pub fn aggregated_groups(&self) -> Option<AggregatedGroups<'_>> {
        self.projected_groups().or_else(|| self.compared_groups())
    }

    /// nvalue 付きの投影として表示される group を返します。
    fn projected_groups(&self) -> Option<AggregatedGroups<'_>> {
        let projections = self.projections();
        let keys = projections.first()?.get_projection_operands()?;
        let nvalue =
            projections
                .iter()
                .find_map(|n| n.get_nvalue())
                .or_else(|| match self.get_nvalue_condition() {
                    Some(_) => None,
                    None => self.get_nvalue(),
                })?;
        // `|` で並ぶ投影は、条件も枝ごとに違う
        let has_nvalue = !self.joins_nvalues();
        Some(AggregatedGroups {
            keys,
            nvalue: has_nvalue.then_some(nvalue),
            context: self.get_context().filter(|_| has_nvalue),
            conditions: Vec::new(),
        })
    }

    /// 表示される nvalue が、`|` で並ぶ投影から来ているかどうかを返します。
    fn joins_nvalues(&self) -> bool {
        match self {
            ResolvedNode::Or(_) => true,
            ResolvedNode::And(nodes) => nodes
                .iter()
                .find(|n| {
                    n.projections().iter().any(|p| p.get_nvalue().is_some())
                })
                .is_some_and(Self::joins_nvalues),
            ResolvedNode::Difference(l, _) => l.joins_nvalues(),
            _ => false,
        }
    }

    /// nvalue の比較を満たす group を返します。複数の比較を組み合わせた結果は、
    /// どの group にも属しません。
    fn compared_groups(&self) -> Option<AggregatedGroups<'_>> {
        match self {
            ResolvedNode::NestMatch {
                keys,
                nvalue,
                op,
                rhs,
                context,
            } => Some(AggregatedGroups {
                keys,
                nvalue: Some(nvalue),
                context: context.as_deref(),
                conditions: vec![(*op, rhs.clone())],
            }),
            ResolvedNode::ChainedComparison(nodes) => {
                let mut all = nodes.iter().map(Self::compared_groups);
                let mut groups = all.next()??;
                for other in all {
                    let other = other.filter(|o| o.nvalue == groups.nvalue)?;
                    groups.conditions.extend(other.conditions);
                }
                Some(groups)
            }
            ResolvedNode::And(nodes) if self.projections().is_empty() => {
                let mut compared =
                    nodes.iter().filter(|n| n.has_group_values());
                let groups = compared.next()?.compared_groups()?;
                compared.next().is_none().then_some(groups)
            }
            ResolvedNode::Difference(l, _) => l.compared_groups(),
            _ => None,
        }
    }

    /// `aggregated_groups` を `aggregated_group_items` で絞り込む必要があるかどうかを返します。
    pub fn narrows_aggregated_groups(&self) -> bool {
        !matches!(
            self,
            ResolvedNode::Nest { .. }
                | ResolvedNode::NestMatch { .. }
                | ResolvedNode::ChainedComparison(_)
        )
    }

    /// 別の Type を引く差集合が除くのはラベルなので、左辺のアイテムを残す。
    fn items_keeping_labels(&self) -> ResolvedNode {
        match self {
            ResolvedNode::And(nodes) => ResolvedNode::And(
                nodes.iter().map(|n| n.items_keeping_labels()).collect(),
            ),
            ResolvedNode::LabelSetOp {
                op: LabelSetOpKind::Except,
                operands,
            } => {
                let kept = operands[0].items_keeping_labels();
                let removed = &operands[1];
                let keys = kept.projection_key_types();
                if keys.len() == 1
                    && keys.first() != removed.projection_key_types().first()
                {
                    return kept;
                }
                ResolvedNode::LabelSetOp {
                    op: LabelSetOpKind::Except,
                    operands: vec![kept, removed.clone()],
                }
            }
            _ => self.clone(),
        }
    }

    /// `aggregated_groups` を絞り込むアイテムを返します。
    /// group の値や比較は外側の group ごとに変わるので、キーを持つかどうかに置き換えます。
    pub fn aggregated_group_items(&self) -> ResolvedNode {
        match self {
            ResolvedNode::Nest { .. }
            | ResolvedNode::NestMatch { .. }
            | ResolvedNode::ChainedComparison(_) => ResolvedNode::Nest {
                keys: self
                    .get_projection_operands()
                    .unwrap_or_default()
                    .to_vec(),
                nvalue: None,
                context: None,
            },
            ResolvedNode::And(nodes) => {
                let source = nodes
                    .iter()
                    .position(|n| !n.projections().is_empty())
                    .or_else(|| {
                        nodes.iter().position(|n| n.compared_groups().is_some())
                    });
                let items = nodes
                    .iter()
                    .enumerate()
                    .map(|(i, n)| {
                        if Some(i) == source {
                            n.aggregated_group_items()
                        } else {
                            n.items_keeping_labels()
                        }
                    })
                    .collect();
                ResolvedNode::And(items)
            }
            ResolvedNode::Difference(l, r) => ResolvedNode::Difference(
                Box::new(l.aggregated_group_items()),
                r.clone(),
            ),
            _ => self.clone(),
        }
    }

    fn all_required(nodes: &[ResolvedNode], condition: &ResolvedNode) -> bool {
        nodes.iter().any(|n| n.requires(condition))
            || matches!(condition, ResolvedNode::And(parts)
                if parts.iter().all(|part| Self::all_required(nodes, part)))
    }

    fn requires(&self, condition: &ResolvedNode) -> bool {
        self == condition
            || matches!(self, ResolvedNode::And(nodes)
                if nodes.iter().any(|n| n.requires(condition)))
    }

    /// 集約が group ごとの nvalue をまとめ直すものなら、その nvalue を返します。
    pub fn aggregated_nvalue(&self) -> Option<&ResolvedOperand> {
        self.aggregated_groups()?.nvalue
    }

    /// 比較や nvalue 付きの投影を組み合わせた結果、集計する値が決まらないかどうかを返します。
    fn has_no_value_to_aggregate(&self) -> bool {
        self.has_group_values()
            && self.aggregated_nvalue().is_none()
            && self.bare_projection().is_none()
    }

    /// 集約のために、このノードから投影（集計対象）とフィルタ条件を分離して返します。
    pub fn extract_agg_parts(
        &self,
    ) -> (
        Option<&StorageMapping>,
        Option<ResolvedNode>,
        Option<&ResolvedOperand>,
    ) {
        if let Some(nvalue) = self.aggregated_nvalue() {
            return (extract_storage_from_operand(nvalue), None, Some(nvalue));
        }
        if let Some(op) = self.bare_projection() {
            let storage = extract_storage_from_operand(op);

            // 1. 自身が Nest の場合は、その集計範囲だけがフィルタになる
            if let ResolvedNode::Nest { context, .. } = self {
                return (storage, context.as_deref().cloned(), Some(op));
            }

            // 2. And ノードの場合は、プロジェクションを含むノードを除外または部分的に除外
            if let ResolvedNode::And(nodes) = self {
                let mut filter_nodes = nodes.clone();
                if let Some(i) =
                    nodes.iter().position(|n| n.bare_projection().is_some())
                {
                    let projection = filter_nodes.remove(i);
                    let (_, inner_filter, _) = projection.extract_agg_parts();
                    // `&` で並ぶ条件は、集計範囲にも含まれている
                    if let Some(f) = inner_filter
                        .filter(|f| !Self::all_required(&filter_nodes, f))
                    {
                        filter_nodes.insert(i, f);
                    }
                }

                let final_filter = match filter_nodes.len() {
                    0 => None,
                    1 => Some(filter_nodes[0].clone()),
                    _ => Some(ResolvedNode::And(filter_nodes)),
                };
                return (storage, final_filter, Some(op));
            }

            // 3. その他（通常はここには来ないが、Or など）は自身をフィルタとして返す
            (storage, Some(self.clone()), Some(op))
        } else {
            (None, Some(self.clone()), None)
        }
    }

    /// NestMatch の比較条件を再帰的に探索して返します。
    pub fn get_nvalue_condition(&self) -> Option<(ComparisonOp, NvalueRhs)> {
        match self {
            ResolvedNode::NestMatch { op, rhs, .. } => Some((*op, rhs.clone())),
            ResolvedNode::And(nodes)
            | ResolvedNode::Or(nodes)
            | ResolvedNode::ChainedComparison(nodes) => {
                nodes.iter().find_map(|n| n.get_nvalue_condition())
            }
            ResolvedNode::Difference(l, _) => l.get_nvalue_condition(),
            _ => None,
        }
    }

    /// スカラー集計・計算の結果ラベル型を返す。
    /// 集計に使用したラベルが単一種類の場合のみ Some(TagType) を返す。
    /// count() / Literal は型を伝播しない。
    pub fn get_scalar_result_label_type(&self) -> Option<TagType> {
        match self {
            ResolvedNode::And(nodes) => {
                nodes.iter().find_map(|n| n.get_scalar_result_label_type())
            }
            ResolvedNode::Aggregation(ResolvedAggregationNode::Count(_)) => {
                None
            }
            ResolvedNode::Aggregation(
                ResolvedAggregationNode::Arithmetic { inner, .. },
            ) => {
                let (_, _, operand) = inner.extract_agg_parts();
                let operand = operand?;
                let mut types = collect_tag_types_from_operand(operand);
                types.sort();
                types.dedup();
                if types.len() == 1 {
                    Some(types.remove(0))
                } else {
                    None
                }
            }
            ResolvedNode::Nest {
                nvalue: Some(nvalue),
                ..
            } => {
                let mut types = collect_tag_types_from_operand(nvalue);
                types.sort();
                types.dedup();
                if types.len() == 1 {
                    Some(types.remove(0))
                } else {
                    None
                }
            }
            // sum(size:) + count() 等、top-level Nest{keys:[Calculation(Agg,...)]}
            ResolvedNode::Nest {
                keys, nvalue: None, ..
            } => {
                let op = keys.first()?;
                if !op.contains_aggregation() && !op.is_pure_scalar() {
                    return None;
                }
                let mut types = collect_tag_types_from_operand(op);
                types.sort();
                types.dedup();
                if types.len() == 1 {
                    Some(types.remove(0))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn projection_key_types(&self) -> Vec<Option<TagType>> {
        match self.get_label_set_op() {
            Some(ResolvedNode::LabelSetOp { operands, .. }) => operands
                .iter()
                .flat_map(|n| n.projection_key_types())
                .collect::<indexmap::IndexSet<_>>()
                .into_iter()
                .collect(),
            _ => self
                .get_projection_operands()
                .unwrap_or_default()
                .iter()
                .map(extract_tag_type_from_operand)
                .collect(),
        }
    }

    fn has_selectable_labels(&self) -> bool {
        let is_stored = |key: &ResolvedOperand| {
            matches!(
                key,
                ResolvedOperand::TagRef { storage, .. }
                | ResolvedOperand::LabelGrouping { storage, .. }
                    if matches!(
                        storage,
                        StorageMapping::Basic { .. } | StorageMapping::Fixed(_)
                    )
            )
        };
        match self {
            ResolvedNode::Nest { keys, .. } => match keys.as_slice() {
                [ResolvedOperand::Calculation(_)] => true,
                [ResolvedOperand::TagRef { .. }, ..] => {
                    keys.iter().all(is_stored)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// このノードがラベル集合演算（LabelSetOp）かどうかを返します。
    pub fn is_label_set_op(&self) -> bool {
        matches!(self, ResolvedNode::LabelSetOp { .. })
    }

    /// ラベル集合演算ノードを探索して返す（And でラップされている場合も透過する）。
    pub fn get_label_set_op(&self) -> Option<&ResolvedNode> {
        match self {
            ResolvedNode::LabelSetOp { .. } => Some(self),
            ResolvedNode::And(nodes) => {
                nodes.iter().find_map(|n| n.get_label_set_op())
            }
            _ => None,
        }
    }

    /// LabelSetOp 積集合のオペランドとして使える純粋な Projection ノードを返す。
    ///
    /// - `Nest { nvalue: None, .. }` → `Some(self.clone())`
    /// - `LabelSetOp { .. }` → `Some(self.clone())`
    /// - `And([filters..., Nest{nvalue:None}])` → Nest を取り出して返す
    ///   （`extension:` が `And([is_dir:false, Nest{ext, ctx}])` に展開されるケース）
    /// - その他 → `None`
    pub fn as_label_set_op_operand(&self) -> Option<ResolvedNode> {
        match self {
            ResolvedNode::Nest { nvalue: None, .. }
            | ResolvedNode::ItemfileProjection { .. }
            | ResolvedNode::LabelSetOp { .. } => Some(self.clone()),
            ResolvedNode::And(nodes) => {
                let nests: Vec<_> = nodes
                    .iter()
                    .filter(|n| {
                        matches!(
                            n,
                            ResolvedNode::Nest { nvalue: None, .. }
                                | ResolvedNode::ItemfileProjection { .. }
                        )
                    })
                    .collect();
                let non_proj: Vec<_> = nodes
                    .iter()
                    .filter(|n| !n.is_projection_recursive())
                    .collect();
                // フィルタ1つ以上 + 純粋 Nest 1つ のパターンのみ許容
                if nests.len() == 1 && non_proj.len() == nodes.len() - 1 {
                    Some(nests[0].clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// ResolvedNode が Nest である場合の keys.len() を返す（And ラッパーを透過）
/// Union の Lv 判定に使用: Lv.2 = Some(1), Lv.3+ = Some(n>=2), Proj/Nest 以外 = None
fn get_nest_keys_len(node: &ResolvedNode) -> Option<usize> {
    match node {
        ResolvedNode::Nest { keys, .. } => Some(keys.len()),
        ResolvedNode::ItemfileProjection { .. } => Some(1),
        ResolvedNode::And(nodes) => {
            nodes.iter().find_map(|n| get_nest_keys_len(n))
        }
        _ => None,
    }
}

fn single_nest_projection(
    node: &ResolvedNode,
) -> Option<(TagType, Option<&ResolvedNode>)> {
    match node {
        ResolvedNode::Nest {
            keys,
            nvalue: None,
            context,
        } if keys.len() == 1 => {
            Some((extract_tag_type_from_operand(&keys[0])?, context.as_deref()))
        }
        ResolvedNode::And(nodes) => {
            nodes.iter().find_map(single_nest_projection)
        }
        _ => None,
    }
}

/// ResolvedOperand から再帰的に最初の TagRef の TagType を抽出するヘルパー
fn extract_tag_type_from_operand(op: &ResolvedOperand) -> Option<TagType> {
    match op {
        ResolvedOperand::TagRef { tag_type, .. }
        | ResolvedOperand::LabelGrouping { tag_type, .. } => {
            Some(tag_type.clone())
        }
        ResolvedOperand::Calculation(calc) => {
            extract_tag_type_from_operand(&calc.left)
                .or_else(|| extract_tag_type_from_operand(&calc.right))
        }
        _ => None,
    }
}

/// 算術演算の中から再帰的に最初の TagRef のストレージを抽出するヘルパー
fn extract_storage_from_operand(
    op: &ResolvedOperand,
) -> Option<&StorageMapping> {
    match op {
        ResolvedOperand::TagRef { storage, .. }
        | ResolvedOperand::LabelGrouping { storage, .. } => Some(storage),
        ResolvedOperand::Calculation(calc) => {
            extract_storage_from_operand(&calc.left)
                .or_else(|| extract_storage_from_operand(&calc.right))
        }
        _ => None,
    }
}

/// Operand ツリーに含まれる TagRef のタグ型を収集する。
/// - Calculation: 左右を展開してキューに積む
/// - Aggregation(Arithmetic): extract_agg_parts() で内部 operand を取り出してキューに積む
/// - Aggregation(Count) / Literal: 型を持たないため空
fn collect_tag_types_from_operand(root: &ResolvedOperand) -> Vec<TagType> {
    let mut result = Vec::new();
    let mut queue: Vec<ResolvedOperand> = vec![root.clone()];

    while let Some(op) = queue.pop() {
        match op {
            ResolvedOperand::TagRef { tag_type, .. }
            | ResolvedOperand::LabelGrouping { tag_type, .. } => {
                result.push(tag_type);
            }
            ResolvedOperand::Calculation(calc) => {
                queue.push(calc.left.clone());
                queue.push(calc.right.clone());
            }
            ResolvedOperand::Aggregation(
                ResolvedAggregationNode::Arithmetic { ref inner, .. },
            ) => {
                if let (_, _, Some(operand)) = inner.extract_agg_parts() {
                    queue.push(operand.clone());
                }
            }
            ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(_))
            | ResolvedOperand::Literal(_) => {}
        }
    }

    result
}

fn cond_and(nodes: &[ResolvedNode]) -> Condition {
    let mut cond = Condition::all();
    for n in nodes {
        cond = cond.add(n.to_condition());
    }
    cond
}

fn cond_or(nodes: &[ResolvedNode]) -> Condition {
    let mut cond = Condition::any();
    for n in nodes {
        cond = cond.add(n.to_condition());
    }
    cond
}

fn cond_projection(storage: &StorageMapping) -> Condition {
    // Nest は「存在する」ことが条件
    match storage {
        StorageMapping::Fixed(col) => {
            Condition::all().add(Expr::col(*col).is_not_null())
        }
        StorageMapping::Basic { tag_type, .. } => {
            Condition::all().add(check_tag_match(tag_type))
        }
        StorageMapping::Composite | StorageMapping::Itemfile => {
            Condition::any()
        }
    }
}

fn itemfile_wildcard_match() -> ResolvedNode {
    ResolvedNode::Match {
        tag_type: TagType::Base(SType::Itemfile),
        storage: StorageMapping::Basic {
            column: Col::LabelStr,
            tag_type: SType::Itemfile.as_str().to_string(),
        },
        bitical_type: BiticalType::String,
        op: ComparisonOp::Label(crate::query::ast::BasicOp::Eq),
        label: Label::other(Bitical::String("*".to_string())),
    }
}

fn is_external_storage(lens: &Lens, tt: &TagType) -> bool {
    matches!(
        lens.look_up(tt).map(|d| &d.storage),
        Some(StorageMapping::Itemfile)
    )
}

fn reject_external_operand(op: &ResolvedOperand) -> Result<()> {
    let has_external = op.walk().into_iter().any(|o| {
        matches!(
            o,
            ResolvedOperand::TagRef {
                storage: StorageMapping::Itemfile,
                ..
            } | ResolvedOperand::LabelGrouping {
                storage: StorageMapping::Itemfile,
                ..
            }
        )
    });
    if has_external {
        bail!("'itemdata:' is not supported in arithmetic expressions");
    }
    Ok(())
}

fn validate_external_storage(node: &ResolvedNode) -> Result<()> {
    if node.uses_external_storage() {
        let has_nest = node.walk().into_iter().any(|n| match n {
            ResolvedNode::Nest { keys, nvalue, .. } => {
                keys.len() > 1 || nvalue.is_some()
            }
            ResolvedNode::NestMatch { .. }
            | ResolvedNode::NestNestMatch { .. } => true,
            _ => false,
        });
        if has_nest {
            bail!("'itemdata:' cannot be combined with a Nest query");
        }
    }
    for n in node.walk() {
        if let ResolvedNode::ItemfileMatch { op, label } = n {
            let is_eq = matches!(
                op,
                ComparisonOp::Scalar(
                    crate::query::ast::BasicOp::Eq
                        | crate::query::ast::BasicOp::Ne
                ) | ComparisonOp::Label(
                    crate::query::ast::BasicOp::Eq
                        | crate::query::ast::BasicOp::Ne
                )
            );
            if is_eq {
                crate::itemdata::validate_itemdata_pattern(&label.as_str())?;
            }
        }
    }
    Ok(())
}

fn cond_column_match(tag: SType, label: &Label) -> Condition {
    // 直接の物理カラム指定
    let col = tag;
    let val = label.value().to_simple_expr();
    // ColumnMatch の場合は型固有のルールは適用せず、単純にマッピング
    Condition::all().add(Expr::col(col).eq(val))
}

fn check_tag_match(tag_type: &str) -> SimpleExpr {
    let mut tag_op = BinOper::Equal;
    if crate::util::is_glob_pattern(tag_type) {
        tag_op = BinOper::Custom("GLOB");
    }
    Expr::col(Col::Type).binary(tag_op, tag_type)
}

// ========== 物理解決関数群 ==========

pub(crate) fn resolve_operand(
    lens: &Lens,
    op: &Operand,
) -> Result<ResolvedOperand> {
    match op {
        Operand::Literal(label) => Ok(ResolvedOperand::Literal(label.clone())),
        Operand::TypeRef(tt) => resolve_type_ref_operand(lens, tt),
        Operand::LabelGrouping { tag_type, pattern } => {
            let (storage, bitical_type) = match lens.look_up(tag_type) {
                Some(desc) => {
                    (desc.storage.clone(), desc.logical_type.to_bitical())
                }
                None => (
                    StorageMapping::Basic {
                        column: Col::LabelStr,
                        tag_type: tag_type.as_str().to_string(),
                    },
                    BiticalType::String,
                ),
            };
            Ok(ResolvedOperand::LabelGrouping {
                tag_type: tag_type.clone(),
                pattern: pattern.clone(),
                storage,
                bitical_type,
            })
        }
        Operand::Calculation(calc) => {
            let resolved_calc = resolve_calculation_node(lens, calc)?;
            Ok(ResolvedOperand::Calculation(Box::new(resolved_calc)))
        }
        Operand::Aggregation(agg) => {
            let resolved_agg = resolve_aggregation(lens, *agg.clone())?;
            Ok(ResolvedOperand::Aggregation(resolved_agg))
        }
        Operand::Query(_) => {
            // 論理リゾルバで展開されているはずなので、ここに来ることはないはずだが、
            // 型定義上はあり得るのでエラーを返す
            bail!(
                "Operand::Query should have been flattened by logical resolver"
            );
        }
    }
}

fn resolve_type_ref_operand(
    lens: &Lens,
    tt: &TagType,
) -> Result<ResolvedOperand> {
    let (storage, bitical_type) = match lens.look_up(tt) {
        Some(desc) => (desc.storage.clone(), desc.logical_type.to_bitical()),
        None => (
            StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: tt.as_str().to_string(),
            },
            BiticalType::String,
        ),
    };
    let res = Ok(ResolvedOperand::TagRef {
        tag_type: tt.clone(),
        storage,
        bitical_type,
    });
    if std::env::var("TTFM_DEBUG").is_ok() {
        println!(
            "DEBUG: resolve_type_ref_operand: tag={:?}, bitical_type={:?}",
            tt, bitical_type
        );
    }
    res
}

fn resolve_calculation_node(
    lens: &Lens,
    calc: &crate::query::ast::CalculationNode,
) -> Result<ResolvedCalculationNode> {
    let left = resolve_operand(lens, &calc.left)?;
    let right = resolve_operand(lens, &calc.right)?;
    reject_external_operand(&left)?;
    reject_external_operand(&right)?;
    validate_calculation_types(&left, &right, calc.op)?;
    Ok(ResolvedCalculationNode {
        left,
        op: calc.op,
        right,
    })
}

/// 算術演算の型バリデーション（共通関数）
fn validate_calculation_types(
    left: &ResolvedOperand,
    right: &ResolvedOperand,
    op: crate::query::ast::ArithmeticOp,
) -> Result<()> {
    use crate::query::ast::ArithmeticOp;

    let left_is_str = left.is_string_type();
    let right_is_str = right.is_string_type();

    // String と non-String の混合演算はエラー
    if left_is_str != right_is_str {
        return Err(crate::query::error::unsupported_mixed_type_arithmetic(
            if left_is_str { "String" } else { "non-String" },
            if right_is_str { "String" } else { "non-String" },
        ));
    }

    // String 同士の場合、+ と * のみ許可
    if left_is_str
        && right_is_str
        && !matches!(op, ArithmeticOp::Add | ArithmeticOp::Mul)
    {
        return Err(crate::query::error::unsupported_string_arithmetic(
            &format!("{:?}", op),
        ));
    }

    Ok(())
}

/// 同じキーの集約の比較をまとめます。まとめる比較が2つ以上無いときは None。
fn chain_nvalue_comparisons(nodes: Vec<ResolvedNode>) -> Option<ResolvedNode> {
    let mut result: Vec<ResolvedNode> = Vec::new();
    let mut chains: Vec<Vec<ResolvedNode>> = Vec::new();
    for node in nodes {
        let parts = match node {
            ResolvedNode::And(parts) => parts,
            node => vec![node],
        };
        for part in parts {
            if part.compares_aggregates() {
                let same_keys = chains
                    .iter_mut()
                    .find(|c| c[0].compared_keys() == part.compared_keys());
                match same_keys {
                    Some(chain) => chain.push(part),
                    None => chains.push(vec![part]),
                }
            } else if !result.contains(&part) {
                result.push(part);
            }
        }
    }
    if chains.iter().all(|chain| chain.len() < 2) {
        return None;
    }
    result.extend(chains.into_iter().map(|mut chain| match chain.len() {
        1 => chain.remove(0),
        _ => ResolvedNode::ChainedComparison(chain),
    }));
    Some(match result.len() {
        1 => result.remove(0),
        _ => ResolvedNode::And(result),
    })
}

/// 定義アイテム参照の解決に要る材料（投影先・候補・予約名・既定 rank）を集める。
fn definition_context(
    lens: &Lens,
    tag_type: &TagType,
    target_name: &str,
    kind: ItemKind,
    origins: &[Origin],
) -> Result<(
    ResolvedOperand,
    Vec<crate::query::ast::Candidate>,
    Vec<String>,
    Rank,
)> {
    let operand = resolve_type_ref_operand(lens, tag_type)?;
    let default_rank = lens
        .look_up(&TagType::from(target_name))
        .and_then(|desc| desc.logical_function.as_ref())
        .map(|f| f.default_rank())
        .unwrap_or(crate::rank::SystemRank::DEFAULT);
    let entries = lens.iter_all_for_rank();
    let candidates = definition_candidates(&entries, kind, origins);
    let reserved = definition_reserved_names(&entries);
    Ok((operand, candidates, reserved, default_rank))
}

pub(crate) fn resolve_query_node(
    lens: &Lens,
    node: QueryNode,
) -> Result<ResolvedNode> {
    match node {
        QueryNode::TypedTag(tt) => {
            if tt.is_all_items_wildcard() {
                let items = resolve_query_node(lens, typed_tag_inner(&tt)?)?;
                return Ok(ResolvedNode::Or(vec![
                    items,
                    unregistered_definition_ref(
                        lens,
                        TypedTag::new(SType::Type, "*"),
                    )?,
                    unregistered_definition_ref(
                        lens,
                        TypedTag::new(SType::TypedTag, "*"),
                    )?,
                ]));
            }
            if let Some(kind) = lens.item_kind(&tt.tag_type()) {
                return definition_ref(lens, tt, kind);
            }
            resolve_query_node(lens, typed_tag_inner(&tt)?)
        }
        QueryNode::ColumnMatch { tag, label } => {
            let tag_type = TagType::Base(tag);
            let desc = lens
                .look_up(&tag_type)
                .ok_or_else(|| anyhow::anyhow!("Unknown SType: {:?}", tag))?;
            if desc.storage == StorageMapping::Itemfile {
                return Ok(ResolvedNode::ItemfileMatch {
                    op: ComparisonOp::Scalar(crate::query::ast::BasicOp::Eq),
                    label,
                });
            }
            Ok(ResolvedNode::Match {
                tag_type,
                storage: desc.storage.clone(),
                bitical_type: desc.logical_type.to_bitical(),
                op: ComparisonOp::Scalar(crate::query::ast::BasicOp::Eq),
                label,
            })
        }
        QueryNode::OriginRef(origin) => {
            let (operand, candidates, reserved, default_rank) =
                definition_context(
                    lens,
                    &TagType::Base(crate::types::SType::Type),
                    "*",
                    ItemKind::Type,
                    &[origin],
                )?;
            Ok(ResolvedNode::DefinitionRef {
                def: ResolvedDefinition::for_origin(
                    origin,
                    candidates,
                    reserved,
                    default_rank,
                ),
                operand,
            })
        }
        QueryNode::Comparison(cmp) => resolve_comparison(lens, cmp),
        QueryNode::And(nodes) => {
            let mut resolved = Vec::new();
            for n in nodes {
                resolved.push(resolve_query_node(lens, n)?);
            }

            // コンテキストの抽出とプロジェクションへの注入
            let mut filters = Vec::new();
            let mut projections = Vec::new();

            for (i, node) in resolved.iter().enumerate() {
                if node.is_projection_recursive() {
                    projections.push(i);
                } else {
                    filters.push(node.clone());
                }
            }

            // Phase 2（純粋ケース）: フィルタなしで 2+ Projection → LabelSetOp { Intersect }
            // as_label_set_op_operand() で And([filter, Nest]) → Nest の正規化も行う
            if filters.is_empty() && projections.len() >= 2 {
                let operands: Vec<_> = projections
                    .iter()
                    .filter_map(|&idx| resolved[idx].as_label_set_op_operand())
                    .collect();
                if operands.len() == projections.len() {
                    return Ok(ResolvedNode::LabelSetOp {
                        op: LabelSetOpKind::Intersect,
                        operands,
                    });
                }
            }

            if !filters.is_empty() && !projections.is_empty() {
                let context = if filters.len() == 1 {
                    filters.remove(0)
                } else {
                    ResolvedNode::And(filters)
                };

                for node in &mut resolved {
                    node.inject_context(context.clone());
                }

                // Phase 2（フィルタ付きケース）: コンテキスト注入後も 2+ Projection →
                // LabelSetOp { Intersect }（各オペランドにフィルタが注入済み）
                if projections.len() >= 2 {
                    let operands: Vec<_> = projections
                        .iter()
                        .filter_map(|&idx| {
                            resolved[idx].as_label_set_op_operand()
                        })
                        .collect();
                    if operands.len() == projections.len() {
                        return Ok(ResolvedNode::LabelSetOp {
                            op: LabelSetOpKind::Intersect,
                            operands,
                        });
                    }
                }
            }

            Ok(ResolvedNode::And(resolved))
        }
        QueryNode::ChainedComparison(nodes) => {
            let resolved = nodes
                .iter()
                .map(|n| resolve_query_node(lens, n.clone()))
                .collect::<Result<Vec<_>>>()?;
            match chain_nvalue_comparisons(resolved) {
                Some(chained) => Ok(chained),
                None => resolve_query_node(lens, QueryNode::And(nodes)),
            }
        }
        QueryNode::Or(nodes) => {
            let mut resolved = Vec::new();
            for n in nodes {
                resolved.push(resolve_query_node(lens, n)?);
            }
            // すべてのノードが Projection の場合 LabelSetOp{Union} に変換（型違いも許容）
            let operands: Vec<_> = resolved
                .iter()
                .filter_map(|n| n.as_label_set_op_operand())
                .collect();
            if operands.len() == resolved.len() && operands.len() >= 2 {
                return Ok(ResolvedNode::LabelSetOp {
                    op: LabelSetOpKind::Union,
                    operands,
                });
            }
            Ok(ResolvedNode::Or(resolved))
        }
        QueryNode::Difference(l, r) => {
            let rl = resolve_query_node(lens, *l)?;
            let rr = resolve_query_node(lens, *r)?;
            // 両辺が Projection の場合 LabelSetOp{Except} に変換
            if let (Some(lo), Some(ro)) =
                (rl.as_label_set_op_operand(), rr.as_label_set_op_operand())
            {
                return Ok(ResolvedNode::LabelSetOp {
                    op: LabelSetOpKind::Except,
                    operands: vec![lo, ro],
                });
            }
            Ok(ResolvedNode::Difference(Box::new(rl), Box::new(rr)))
        }

        // Projection(Calculation{Query(Nest(A,agg1)), op, Query(Nest(A,agg2))})
        // → logical_resolver が算術分配した形式。resolve_projection_arithmetic に委譲。
        QueryNode::Nest(NestNode {
            left: None,
            right: Operand::Calculation(calc),
        }) if calc_has_nest_operands(&calc) => {
            resolve_projection_arithmetic(lens, *calc)
        }
        QueryNode::Nest(NestNode {
            left: None,
            right: op,
        }) => {
            let resolved_op = resolve_operand(lens, &op)?;
            if matches!(
                &resolved_op,
                ResolvedOperand::TagRef {
                    storage: StorageMapping::Itemfile,
                    ..
                }
            ) {
                return Ok(ResolvedNode::ItemfileProjection { context: None });
            }
            if matches!(
                &resolved_op,
                ResolvedOperand::LabelGrouping {
                    storage: StorageMapping::Itemfile,
                    ..
                }
            ) {
                bail!("'itemdata:' cannot be used with label grouping");
            }
            Ok(ResolvedNode::Nest {
                keys: vec![resolved_op],
                nvalue: None,
                context: None,
            })
        }
        QueryNode::Aggregation(agg) => {
            let res = resolve_aggregation(lens, agg)?;
            Ok(ResolvedNode::Aggregation(res))
        }
        QueryNode::Nest(nest) => resolve_nest(lens, nest),
        QueryNode::DateTimeRange { first, op, range } => {
            resolve_date_time_range(lens, first, op, range)
        }
        QueryNode::Eval(_) => {
            anyhow::bail!(
                "QueryNode::Eval must be pre-expanded before lens resolution"
            )
        }
    }
}

fn typed_tag_inner(tt: &TypedTag) -> Result<QueryNode> {
    match tt.node().into_owned() {
        crate::query::Node::Query(qn) | crate::query::Node::Expanded(qn) => {
            Ok(*qn)
        }
        crate::query::Node::Resolved(_) => bail!(
            "TypedTag's Node must not already be Resolved before lens resolution"
        ),
    }
}

fn definition_ref(
    lens: &Lens,
    tt: TypedTag,
    kind: ItemKind,
) -> Result<ResolvedNode> {
    let (operand, candidates, reserved, default_rank) = definition_context(
        lens,
        &tt.tag_type(),
        &tt.value().as_display_name(),
        kind,
        &[],
    )?;
    Ok(ResolvedNode::DefinitionRef {
        def: ResolvedDefinition::for_tag(
            kind,
            tt,
            candidates,
            reserved,
            default_rank,
        ),
        operand,
    })
}

fn unregistered_definition_ref(
    lens: &Lens,
    tt: TypedTag,
) -> Result<ResolvedNode> {
    let kind = lens
        .item_kind(&tt.tag_type())
        .expect("type and tag are definition types");
    let ResolvedNode::DefinitionRef { def, operand } =
        definition_ref(lens, tt, kind)?
    else {
        unreachable!()
    };
    Ok(ResolvedNode::DefinitionRef {
        def: def.unregistered(),
        operand,
    })
}

fn resolve_date_time_range(
    lens: &Lens,
    first: Operand,
    op: crate::query::ast::BasicOp,
    range: crate::types::DateTimeRange,
) -> Result<ResolvedNode> {
    match first {
        Operand::TypeRef(tag) => {
            let storage = match lens.look_up(&tag) {
                Some(desc) => desc.storage.clone(),
                None => StorageMapping::Basic {
                    column: Col::LabelStr,
                    tag_type: tag.as_str().to_string(),
                },
            };
            if storage == StorageMapping::Itemfile {
                bail!(
                    "'itemdata:' is not supported in date/time range queries"
                );
            }
            Ok(ResolvedNode::DateTimeMatch {
                tag_type: tag,
                storage,
                op,
                range,
            })
        }
        Operand::Aggregation(agg) => {
            let res_agg = resolve_aggregation(lens, *agg)?;
            Ok(ResolvedNode::AggregationMatch {
                agg: res_agg,
                op: ComparisonOp::Label(op),
                rhs: NvalueRhs::DateTime(range),
            })
        }
        Operand::Calculation(calc) => {
            let res_calc = resolve_calculation(lens, *calc)?;
            Ok(ResolvedNode::CalculationMatch {
                calc: res_calc,
                op: ComparisonOp::Label(op),
                rhs: NvalueRhs::DateTime(range),
            })
        }
        Operand::Query(node) => {
            let resolved = resolve_query_node(lens, *node)?;
            match resolved {
                ResolvedNode::Nest {
                    keys,
                    nvalue,
                    context,
                } => {
                    let nv = nvalue.unwrap_or_else(|| {
                        keys.last()
                            .cloned()
                            .expect("Nest must have at least one key")
                    });
                    Ok(ResolvedNode::NestMatch {
                        keys,
                        nvalue: nv,
                        op: ComparisonOp::Label(op),
                        rhs: NvalueRhs::DateTime(range),
                        context,
                    })
                }
                ResolvedNode::And(ref nodes)
                    if nodes.iter().any(|n| n.get_projection().is_some()) =>
                {
                    Ok(resolved)
                }
                _ => bail!(
                    "DateTimeRange comparison must resolve to Nest, got: {:?}",
                    resolved
                ),
            }
        }
        Operand::Literal(_) => {
            bail!("DateTimeRange comparison first operand cannot be a literal")
        }
        Operand::LabelGrouping { .. } => {
            bail!("DateTimeRange comparison first operand cannot be a LabelGrouping")
        }
    }
}

fn resolve_aggregation(
    lens: &Lens,
    agg: crate::query::ast::AggregationNode,
) -> Result<ResolvedAggregationNode> {
    use crate::query::ast::AggregationNode;
    match agg {
        AggregationNode::Count(node) => {
            let inner = resolve_query_node(lens, *node)?;
            if inner.uses_external_storage() {
                bail!("'itemdata:' is not supported in aggregation queries");
            }
            Ok(ResolvedAggregationNode::Count(Box::new(inner)))
        }
        AggregationNode::Arithmetic { op, inner } => {
            let resolved_inner = resolve_query_node(lens, *inner)?;
            if resolved_inner.uses_external_storage() {
                bail!("'itemdata:' is not supported in aggregation queries");
            }
            if resolved_inner.has_no_value_to_aggregate() {
                return Err(
                    crate::query::error::invalid_aggregation_inner_item_set(),
                );
            }
            Ok(ResolvedAggregationNode::Arithmetic {
                op,
                inner: Box::new(resolved_inner),
            })
        }
    }
}

/// Nest ノードの物理解決。
///
/// 深さ1: `Nest(Proj, Agg/Scalar)` → `Nest { keys, nvalue }`
/// 深さ2+
fn merge_nest_keys(
    left: Vec<ResolvedOperand>,
    right: Vec<ResolvedOperand>,
) -> Vec<ResolvedOperand> {
    let mut merged = left;
    for r in right {
        if !merged.contains(&r) {
            merged.push(r);
        }
    }
    merged
}

fn resolve_nest(
    lens: &Lens,
    nest: crate::query::ast::NestNode,
) -> Result<ResolvedNode> {
    if std::env::var("TTFM_DEBUG").is_ok() {
        println!("DEBUG resolve_nest: entering");
    }
    let left = resolve_query_node(lens, *nest.left.unwrap())?;
    if left.uses_external_storage() {
        bail!("'itemdata:' cannot be combined with a Nest query");
    }
    let right_node = nest.right.into_node();

    let (keys, context) = extract_projection_operand_with_context(left)?;

    match right_node {
        // 深さ1: 右辺が Aggregation → nvalue 付き Nest
        QueryNode::Aggregation(agg) => {
            let resolved_agg = resolve_aggregation(lens, agg)?;
            Ok(ResolvedNode::Nest {
                keys,
                nvalue: Some(ResolvedOperand::Aggregation(resolved_agg)),
                context,
            })
        }
        // 深さ1: 右辺が Projection(Literal) → nvalue にスカラー値を付与
        QueryNode::Nest(NestNode {
            left: None,
            right: Operand::Literal(label),
        }) => Ok(ResolvedNode::Nest {
            keys,
            nvalue: Some(ResolvedOperand::Literal(label)),
            context,
        }),
        // 深さ1: 右辺が Projection(Calculation)
        QueryNode::Nest(NestNode {
            left: None,
            right: Operand::Calculation(calc),
        }) => {
            let resolved_calc = resolve_calculation(lens, *calc)?;
            let operand = ResolvedOperand::Calculation(Box::new(resolved_calc));

            // 投影演算（タグ参照を含む）の場合、現在のグループ階層を深化させる。
            // これにより、グループ内の各アイテムに対して計算が行われ、結果がリストとして返される。
            if !operand.is_pure_scalar() {
                let mut new_keys = keys;
                new_keys.push(operand);
                Ok(ResolvedNode::Nest {
                    keys: new_keys,
                    nvalue: None,
                    context,
                })
            } else {
                // スカラー演算（集約やリテラルのみ）の場合、現在のグループの評価値として保持する。
                Ok(ResolvedNode::Nest {
                    keys,
                    nvalue: Some(operand),
                    context,
                })
            }
        }
        // 右辺を一般的に解決し、その結果に応じて分岐する（深さ2+）
        right_node => {
            let resolved_right = resolve_query_node(lens, right_node)?;
            if resolved_right.uses_external_storage() {
                bail!("'itemdata:' cannot be combined with a Nest query");
            }
            match resolved_right {
                ResolvedNode::Nest {
                    keys: inner_keys,
                    nvalue: inner_nvalue,
                    context: inner_ctx,
                } => {
                    // プロジェクションの場合はキーをマージ
                    let merged_keys = merge_nest_keys(keys, inner_keys);
                    if std::env::var("TTFM_DEBUG").is_ok() {
                        println!(
                            "DEBUG resolve_nest: merged_keys.len() = {}",
                            merged_keys.len()
                        );
                    }
                    let merged_ctx = match (context, inner_ctx) {
                        (None, ic) => ic,
                        (c, None) => c,
                        (Some(c), Some(ic)) => {
                            Some(Box::new(ResolvedNode::And(vec![*c, *ic])))
                        }
                    };
                    Ok(ResolvedNode::Nest {
                        keys: merged_keys,
                        nvalue: inner_nvalue,
                        context: merged_ctx,
                    })
                }
                // And([filters..., Nest{inner_keys, nvalue, ctx}]) の形:
                // extension: などが And([is_dir:false, Nest{extension}]) に展開された場合
                ResolvedNode::And(nodes)
                    if nodes
                        .iter()
                        .any(|n| matches!(n, ResolvedNode::Nest { .. })) =>
                {
                    let mut inner_keys = Vec::new();
                    let mut inner_nvalue = None;
                    let mut inner_ctx: Option<Box<ResolvedNode>> = None;
                    let mut filters = Vec::new();
                    for n in nodes {
                        match n {
                            ResolvedNode::Nest {
                                keys: k,
                                nvalue: nv,
                                context: c,
                            } => {
                                inner_keys = k;
                                inner_nvalue = nv;
                                inner_ctx = c;
                            }
                            other => filters.push(other),
                        }
                    }
                    let merged_keys = merge_nest_keys(keys, inner_keys);
                    // フィルタを context にマージ
                    let filter_node = match filters.len() {
                        0 => None,
                        1 => Some(Box::new(filters.remove(0))),
                        _ => Some(Box::new(ResolvedNode::And(filters))),
                    };
                    let base_ctx = match (context, inner_ctx) {
                        (None, ic) => ic,
                        (c, None) => c,
                        (Some(c), Some(ic)) => {
                            Some(Box::new(ResolvedNode::And(vec![*c, *ic])))
                        }
                    };
                    let merged_ctx = match (base_ctx, filter_node) {
                        (None, f) => f,
                        (c, None) => c,
                        (Some(c), Some(f)) => {
                            Some(Box::new(ResolvedNode::And(vec![*c, *f])))
                        }
                    };
                    Ok(ResolvedNode::Nest {
                        keys: merged_keys,
                        nvalue: inner_nvalue,
                        context: merged_ctx,
                    })
                }
                // LabelSetOp{Union, [Nest{k1}, Nest{k2}, ...]} が右辺に来た場合:
                // 左辺キーを各オペランドにマージして LabelSetOp に昇格させる。
                // 例: `parentdir: &: (tagA: | tagB:)`
                //     → LabelSetOp{Union, [Nest{parentdir+tagA}, Nest{parentdir+tagB}]}
                ResolvedNode::LabelSetOp {
                    op: LabelSetOpKind::Union,
                    operands: right_operands,
                } if right_operands.iter().all(|n| {
                    matches!(
                        n,
                        ResolvedNode::Nest { .. } | ResolvedNode::And(_)
                    )
                }) =>
                {
                    let merged_operands: Vec<ResolvedNode> = right_operands
                        .into_iter()
                        .map(|rn| {
                            // 右辺の各 Nest のキー/コンテキストを取得し、左辺キーとマージ
                            let (inner_keys, inner_nvalue, inner_ctx) = match rn
                            {
                                ResolvedNode::Nest {
                                    keys: k,
                                    nvalue: nv,
                                    context: c,
                                } => (k, nv, c),
                                ResolvedNode::And(nodes) => {
                                    let mut k = Vec::new();
                                    let mut nv = None;
                                    let mut c = None;
                                    for n in nodes {
                                        match n {
                                            ResolvedNode::Nest {
                                                keys: ik,
                                                nvalue: inv,
                                                context: ic,
                                            } => {
                                                k = ik;
                                                nv = inv;
                                                c = ic;
                                            }
                                            other => {
                                                c = Some(Box::new(match c {
                                                    None => other,
                                                    Some(ec) => {
                                                        ResolvedNode::And(vec![
                                                            *ec, other,
                                                        ])
                                                    }
                                                }));
                                            }
                                        }
                                    }
                                    (k, nv, c)
                                }
                                other => (vec![], None, Some(Box::new(other))),
                            };
                            let merged_keys =
                                merge_nest_keys(keys.clone(), inner_keys);
                            let merged_ctx = match (context.clone(), inner_ctx)
                            {
                                (None, ic) => ic,
                                (c, None) => c,
                                (Some(c), Some(ic)) => {
                                    Some(Box::new(ResolvedNode::And(vec![
                                        *c, *ic,
                                    ])))
                                }
                            };
                            ResolvedNode::Nest {
                                keys: merged_keys,
                                nvalue: inner_nvalue,
                                context: merged_ctx,
                            }
                        })
                        .collect();
                    Ok(ResolvedNode::LabelSetOp {
                        op: LabelSetOpKind::Union,
                        operands: merged_operands,
                    })
                }
                // 右辺が Aggregation に解決された場合 (expand_query_node 経由で And([filter, Agg]) 等):
                // nvalue として保持する（QueryNode::Aggregation の直接ケースと同じ扱い）
                ResolvedNode::Aggregation(agg) => Ok(ResolvedNode::Nest {
                    keys,
                    nvalue: Some(ResolvedOperand::Aggregation(agg)),
                    context,
                }),
                filtered_node => {
                    // プロジェクションでない（単なるフィルタなどの）場合は context に追加
                    let merged_ctx = match context {
                        None => Some(Box::new(filtered_node)),
                        Some(c) => Some(Box::new(ResolvedNode::And(vec![
                            *c,
                            filtered_node,
                        ]))),
                    };
                    Ok(ResolvedNode::Nest {
                        keys,
                        nvalue: None,
                        context: merged_ctx,
                    })
                }
            }
        }
    }
}

/// Calculation 内に Query(Nest(...)) オペランドが含まれるか確認するヘルパー。
fn calc_has_nest_operands(calc: &crate::query::ast::CalculationNode) -> bool {
    operand_has_nest(&calc.left) || operand_has_nest(&calc.right)
}

fn operand_has_nest(op: &Operand) -> bool {
    match op {
        Operand::Query(node) => query_node_contains_nest(node.as_ref()),
        Operand::Calculation(calc) => {
            operand_has_nest(&calc.left) || operand_has_nest(&calc.right)
        }
        _ => false,
    }
}

/// QueryNode が Nest を含むか判定（And/Or 透過）
fn query_node_contains_nest(node: &QueryNode) -> bool {
    match node {
        QueryNode::Nest(_) => true,
        QueryNode::And(nodes) | QueryNode::Or(nodes) => {
            nodes.iter().any(|n| query_node_contains_nest(n))
        }
        _ => false,
    }
}

/// Projection(Calculation{Query(Nest(A,agg1)), op, Query(Nest(B,agg2))}) を
/// 両辺のキーをマージした Nest に解決する。
/// キー: left_keys ∪ right_keys、nvalue: left_nv op right_nv
fn resolve_mixed_key_arithmetic(
    left_nest: ResolvedNode,
    right_nest: ResolvedNode,
    op: crate::query::ast::ArithmeticOp,
) -> Result<ResolvedNode> {
    // And([Nest, Filter]) パターンも透過的に処理する (Issue #4)
    let (left_keys, left_nvalue, left_ctx) =
        extract_nvalue_projection_parts(left_nest)?;
    let (right_keys, right_nvalue, right_ctx) =
        extract_nvalue_projection_parts(right_nest)?;
    // 左辺 nvalue と右辺 nvalue の演算結果を nvalue とする
    let calc_operand =
        ResolvedOperand::Calculation(Box::new(ResolvedCalculationNode {
            left: left_nvalue,
            op,
            right: right_nvalue,
        }));
    // 両辺のキーをマージして多段 Nest を構成し、演算結果を nvalue に置く
    let merged_keys = merge_nest_keys(left_keys, right_keys);
    // 両辺のコンテキスト（path フィルタ等）をマージ
    let merged_ctx = match (left_ctx, right_ctx) {
        (None, None) => None,
        (Some(c), None) | (None, Some(c)) => Some(c),
        (Some(l), Some(r)) => Some(Box::new(ResolvedNode::And(vec![*l, *r]))),
    };
    Ok(ResolvedNode::Nest {
        keys: merged_keys,
        nvalue: Some(calc_operand),
        context: merged_ctx,
    })
}

fn resolve_projection_arithmetic(
    lens: &Lens,
    calc: crate::query::ast::CalculationNode,
) -> Result<ResolvedNode> {
    let arith_op = calc.op;
    let (left_key, left_nv, left_ctx) =
        resolve_nest_operand_extract_key(lens, calc.left.clone())?;
    let (right_key, right_nv, right_ctx) =
        resolve_nest_operand_extract_key(lens, calc.right.clone())?;

    validate_calculation_types(&left_nv, &right_nv, arith_op)?;

    let final_left_key = left_key.clone().or_else(|| right_key.clone());
    let final_right_key = right_key.or(left_key);

    match (final_left_key, final_right_key) {
        (Some(lk), Some(rk)) if lk == rk => {
            // 同一キー演算: resolve_nest_operand_extract_key で得たコンテキストをマージ
            let merged_ctx = match (left_ctx, right_ctx) {
                (None, None) => None,
                (Some(c), None) | (None, Some(c)) => Some(c),
                (Some(l), Some(r)) => {
                    Some(Box::new(ResolvedNode::And(vec![*l, *r])))
                }
            };

            Ok(ResolvedNode::Nest {
                keys: vec![lk],
                nvalue: Some(ResolvedOperand::Calculation(Box::new(
                    ResolvedCalculationNode {
                        left: left_nv,
                        op: arith_op,
                        right: right_nv,
                    },
                ))),
                context: merged_ctx,
            })
        }
        (Some(_), Some(_)) => {
            // 異種キー演算: NestNestMatch::Arithmetic を返す代わりに、
            // 左辺 Nest の keys に演算結果を追加して1段深い Nest を返す
            let left_nest = match calc.left {
                Operand::Query(node) => resolve_query_node(lens, *node)?,
                op => resolve_query_node(lens, QueryNode::base_nest(op))?,
            };
            let right_nest = match calc.right {
                Operand::Query(node) => resolve_query_node(lens, *node)?,
                op => resolve_query_node(lens, QueryNode::base_nest(op))?,
            };
            resolve_mixed_key_arithmetic(left_nest, right_nest, arith_op)
        }
        _ => bail!("Could not extract key from either side of arithmetic Nest"),
    }
}

/// Operand を解決し、GROUP BY キー (operand) と nvalue を返す。
/// Nest(A, agg) → (A_resolved, agg_resolved)
/// Calculation{...} → (common_key, Calculation{resolved_agg, op, resolved_agg})
fn resolve_nest_operand_extract_key(
    lens: &Lens,
    operand: Operand,
) -> Result<(
    Option<ResolvedOperand>,
    ResolvedOperand,
    Option<Box<ResolvedNode>>,
)> {
    match operand {
        Operand::Query(node) => {
            let resolved = resolve_query_node(lens, *node)?;
            // And([Nest, Filter]) パターンも透過的に処理する (Issue #4)
            match extract_nvalue_projection_parts(resolved) {
                Ok((mut keys, nv, ctx)) => Ok((Some(keys.remove(0)), nv, ctx)),
                Err(e) => bail!(
                    "Arithmetic Nest operand must resolve to Nest with nvalue: {}",
                    e
                ),
            }
        }
        Operand::Calculation(calc) => {
            let arith_op = calc.op;
            let (left_key, left_nv, left_ctx) =
                resolve_nest_operand_extract_key(lens, calc.left)?;
            let (right_key, right_nv, right_ctx) =
                resolve_nest_operand_extract_key(lens, calc.right)?;

            let key = left_key.or(right_key);
            let merged_ctx = match (left_ctx, right_ctx) {
                (None, None) => None,
                (Some(c), None) | (None, Some(c)) => Some(c),
                (Some(l), Some(r)) => {
                    Some(Box::new(ResolvedNode::And(vec![*l, *r])))
                }
            };

            validate_calculation_types(&left_nv, &right_nv, arith_op)?;
            let combined = ResolvedOperand::Calculation(Box::new(
                ResolvedCalculationNode {
                    left: left_nv,
                    op: arith_op,
                    right: right_nv,
                },
            ));
            Ok((key, combined, merged_ctx))
        }
        Operand::Literal(l) => Ok((None, ResolvedOperand::Literal(l), None)),
        _ => bail!(
            "Expected Query(Nest), Calculation or Literal in arithmetic Nest"
        ),
    }
}

fn find_and_extract_nest(
    nodes: &mut Vec<ResolvedNode>,
) -> Option<(Vec<ResolvedOperand>, Option<Box<ResolvedNode>>)> {
    for i in 0..nodes.len() {
        if matches!(nodes[i], ResolvedNode::Nest { .. }) {
            let nest = nodes.remove(i);
            let ResolvedNode::Nest { keys, context, .. } = nest else {
                unreachable!()
            };
            return Some((keys, context));
        }
        if let ResolvedNode::And(ref mut inner) = nodes[i] {
            if let Some(res) = find_and_extract_nest(inner) {
                if inner.is_empty() {
                    nodes.remove(i);
                }
                return Some(res);
            }
        }
    }
    None
}

/// Nest の左辺から ResolvedOperand と、付随するコンテキスト (And などのフィルタ) を抽出するヘルパー。
fn extract_projection_operand_with_context(
    left: ResolvedNode,
) -> Result<(Vec<ResolvedOperand>, Option<Box<ResolvedNode>>)> {
    match left {
        ResolvedNode::Nest { keys, context, .. } => Ok((keys, context)),
        ResolvedNode::And(mut nodes) => {
            if let Some((keys, context)) = find_and_extract_nest(&mut nodes) {
                // 残りのノード（is_dir:false などのフィルタ）をコンテキストとして統合
                let filter_ctx = if nodes.is_empty() {
                    None
                } else if nodes.len() == 1 {
                    Some(Box::new(nodes.remove(0)))
                } else {
                    Some(Box::new(ResolvedNode::And(nodes)))
                };

                // context と filter_ctx をマージ
                let merged_ctx = match (context, filter_ctx) {
                    (None, fc) => fc,
                    (pc, None) => pc,
                    (Some(pc), Some(fc)) => {
                        Some(Box::new(ResolvedNode::And(vec![*pc, *fc])))
                    }
                };
                Ok((keys, merged_ctx))
            } else {
                bail!("Nest left side And must contain a Nest node")
            }
        }
        _ => bail!("Nest left side must resolve to Nest or And"),
    }
}

/// nvalue 付き Nest を ResolvedNode から抽出するヘルパー。
///
/// `extension:` などは展開後に `And([TypedTag(is_dir:false), Nest { nvalue }])` に
/// なるため、And の中から Nest を取り出し、残りをコンテキストフィルタとして返す。
///
/// # 戻り値
/// `(operand, nvalue, context)` — context は is_dir:false などのフィルタノード
pub(crate) fn extract_nvalue_projection_parts(
    node: ResolvedNode,
) -> Result<(
    Vec<ResolvedOperand>,
    ResolvedOperand,
    Option<Box<ResolvedNode>>,
)> {
    match node {
        ResolvedNode::Nest {
            keys,
            nvalue: Some(nvalue),
            context,
        } => Ok((keys, nvalue, context.clone())),
        ResolvedNode::Nest { nvalue: None, .. } => {
            // nvalue: None の Nest は build_deduplicated_agg_subquery で処理するため Err を返す
            bail!("Nest has no nvalue")
        }
        ResolvedNode::NestMatch {
            keys,
            nvalue,
            context,
            ..
        } => Ok((keys, nvalue, context)),
        ResolvedNode::And(mut nodes) => {
            // nvalue 付き Nest または NestMatch の位置を探す。
            // NestMatch / Nest{nvalue:Some} を優先し、
            // Nest{nvalue:None} はフォールバックとする。
            let proj_idx = nodes
                .iter()
                .position(|n| {
                    matches!(
                        n,
                        ResolvedNode::NestMatch { .. }
                            | ResolvedNode::Nest { nvalue: Some(_), .. }
                    )
                })
                .or_else(|| {
                    nodes
                        .iter()
                        .position(|n| matches!(n, ResolvedNode::Nest { nvalue: None, .. }))
                });
            if let Some(idx) = proj_idx {
                let proj = nodes.remove(idx);
                let (keys, nv, proj_ctx) = match proj {
                    ResolvedNode::Nest {
                        keys,
                        nvalue: Some(nvalue),
                        context,
                    } => (keys, nvalue, context),
                    ResolvedNode::Nest { nvalue: None, .. } => {
                        bail!("Nest has no nvalue")
                    }
                    ResolvedNode::NestMatch {
                        keys,
                        nvalue: nv,
                        context,
                        ..
                    } => (keys, nv, context),
                    _ => unreachable!(),
                };

                // 残りのノード（is_dir:false などのフィルタ）をコンテキストとして統合
                let filter_ctx = if nodes.is_empty() {
                    None
                } else if nodes.len() == 1 {
                    Some(Box::new(nodes.remove(0)))
                } else {
                    Some(Box::new(ResolvedNode::And(nodes)))
                };

                // proj_ctx と filter_ctx をマージ
                let merged_ctx = match (proj_ctx, filter_ctx) {
                    (None, fc) => fc,
                    (pc, None) => pc,
                    (Some(pc), Some(fc)) => {
                        Some(Box::new(ResolvedNode::And(vec![*pc, *fc])))
                    }
                };
                Ok((keys, nv, merged_ctx))
            } else {
                // 直接の子に Nest/NestMatch がない場合、ネストした And を再帰的に探索する。
                // 例: Count(And([And([..., NestMatch{...}]), Match(path)]))
                let nested_idx =
                    nodes.iter().position(|n| matches!(n, ResolvedNode::And(_)));
                if let Some(idx) = nested_idx {
                    let nested = nodes.remove(idx);
                    let (keys, nv, nested_ctx) =
                        extract_nvalue_projection_parts(nested)?;
                    // 残りの要素を追加フィルタとして統合
                    let extra_filter = match nodes.len() {
                        0 => None,
                        1 => Some(Box::new(nodes.remove(0))),
                        _ => Some(Box::new(ResolvedNode::And(nodes))),
                    };
                    let merged_ctx = match (nested_ctx, extra_filter) {
                        (None, f) => f,
                        (c, None) => c,
                        (Some(c), Some(f)) => {
                            Some(Box::new(ResolvedNode::And(vec![*c, *f])))
                        }
                    };
                    Ok((keys, nv, merged_ctx))
                } else {
                    bail!("And node does not contain a nvalue-bearing Nest")
                }
            }
        }
        other => bail!(
            "Both sides of Nest comparison must resolve to nvalue-bearing Nest, got: {:?}",
            other
        ),
    }
}

pub(crate) fn resolve_calculation(
    lens: &Lens,
    calc: crate::query::ast::CalculationNode,
) -> Result<ResolvedCalculationNode> {
    let left = resolve_operand_for_calc(lens, calc.left)?;
    let right = resolve_operand_for_calc(lens, calc.right)?;
    reject_external_operand(&left)?;
    reject_external_operand(&right)?;
    validate_calculation_types(&left, &right, calc.op)?;
    Ok(ResolvedCalculationNode {
        left,
        op: calc.op,
        right,
    })
}

fn resolve_operand_for_calc(
    lens: &Lens,
    operand: Operand,
) -> Result<ResolvedOperand> {
    match operand {
        Operand::Literal(lab) => Ok(ResolvedOperand::Literal(lab)),
        Operand::TypeRef(tt) => Ok(resolve_tag_ref(lens, tt)),
        Operand::LabelGrouping { tag_type, pattern } => {
            let (storage, bitical_type) = get_storage_and_type(lens, &tag_type);
            Ok(ResolvedOperand::LabelGrouping {
                tag_type,
                pattern,
                storage,
                bitical_type,
            })
        }
        Operand::Calculation(calc) => {
            let resolved = resolve_calculation(lens, *calc)?;
            Ok(ResolvedOperand::Calculation(Box::new(resolved)))
        }
        Operand::Aggregation(agg) => {
            let resolved = resolve_aggregation(lens, *agg)?;
            Ok(ResolvedOperand::Aggregation(resolved))
        }
        Operand::Query(node) => {
            // Query(Nest with nvalue) が Calculation 内に現れる場合（expand_nest 後）、
            // Nest の nvalue オペランドを抽出して返す。
            let resolved = resolve_query_node(lens, *node)?;
            let nvalue = resolved.get_nvalue().cloned().or_else(|| {
                // And([filter, Nest{nvalue}]) パターン
                if let ResolvedNode::And(ref nodes) = resolved {
                    nodes.iter().find_map(|n| n.get_nvalue()).cloned()
                } else {
                    None
                }
            });
            nvalue.ok_or_else(|| anyhow::anyhow!(
                "Operand::Query inside Calculation must resolve to Nest with nvalue, got: {:?}",
                resolved
            ))
        }
    }
}

fn resolve_comparison(
    lens: &Lens,
    mut cmp: ComparisonNode,
) -> Result<ResolvedNode> {
    if cmp.rest.len() != 1 {
        bail!("Logical resolver should have flattened the comparison chain");
    }

    let (op, right) = cmp.rest.pop().unwrap();
    let resolved = resolve_single_match(lens, cmp.first, op, right)?;
    validate_order_op_not_partial_glob(&resolved)?;
    Ok(resolved)
}

/// 文字列型の順序演算子（Gt/Ge/Lt/Le）× 部分 glob をエラーにする。
/// 全一致 glob（`*`）は全域規則（Gt/Lt→FALSE、Ge/Le→TRUE）で扱うため対象外。
/// Eq/Ne は GLOB / NOT GLOB へ翻訳できるため対象外。
fn validate_order_op_not_partial_glob(node: &ResolvedNode) -> Result<()> {
    use crate::query::ast::BasicOp;

    let (op, rhs, is_string) = match node {
        ResolvedNode::ItemfileMatch { op, label } => (*op, Some(label), true),
        ResolvedNode::Match {
            tag_type,
            bitical_type,
            op,
            label,
            ..
        } => {
            let is_string = !matches!(tag_type, TagType::Custom(_))
                && matches!(bitical_type, BiticalType::String);
            (*op, Some(label), is_string)
        }
        ResolvedNode::AggregationMatch { agg, op, rhs } => {
            let label = match rhs {
                NvalueRhs::Label(l) => Some(l),
                NvalueRhs::DateTime(_) => None,
            };
            (*op, label, agg.is_string_type())
        }
        ResolvedNode::CalculationMatch { calc, op, rhs } => {
            let label = match rhs {
                NvalueRhs::Label(l) => Some(l),
                NvalueRhs::DateTime(_) => None,
            };
            (
                *op,
                label,
                calc.left.is_string_type() && calc.right.is_string_type(),
            )
        }
        ResolvedNode::NestMatch {
            nvalue, op, rhs, ..
        } => {
            let label = match rhs {
                NvalueRhs::Label(l) => Some(l),
                NvalueRhs::DateTime(_) => None,
            };
            (*op, label, nvalue.is_string_type())
        }
        _ => return Ok(()),
    };

    if !is_string {
        return Ok(());
    }
    let Some(label) = rhs else {
        return Ok(());
    };
    let basic_op = match op {
        ComparisonOp::Label(b) | ComparisonOp::Scalar(b) => b,
    };
    if matches!(basic_op, BasicOp::Eq | BasicOp::Ne) {
        return Ok(());
    }

    let s = label.as_str();
    if crate::util::is_glob_pattern(&s) && !crate::util::is_full_match_glob(&s)
    {
        return Err(crate::query::error::order_op_partial_glob(
            &format!("{:?}", basic_op),
            &s,
        ));
    }
    Ok(())
}

fn resolve_proj_node_with_literal(
    lens: &Lens,
    proj: ResolvedNode,
    op: ComparisonOp,
    lit: Label,
    lit_is_lhs: bool,
) -> Result<ResolvedNode> {
    match proj {
        ResolvedNode::Nest {
            keys,
            nvalue,
            context,
        } => {
            if keys.len() == 1 && nvalue.is_none() {
                match keys.into_iter().next().unwrap() {
                    ResolvedOperand::TagRef { tag_type, .. } => {
                        let node = if lit_is_lhs {
                            resolve_single_match(
                                lens,
                                Operand::Literal(lit),
                                op,
                                Operand::TypeRef(tag_type),
                            )?
                        } else {
                            resolve_single_match(
                                lens,
                                Operand::TypeRef(tag_type),
                                op,
                                Operand::Literal(lit),
                            )?
                        };
                        Ok(if let Some(ctx) = context {
                            ResolvedNode::And(vec![*ctx, node])
                        } else {
                            node
                        })
                    }
                    ResolvedOperand::Calculation(calc) => {
                        let final_op =
                            if lit_is_lhs { flip_op(op) } else { op };
                        Ok(ResolvedNode::CalculationMatch {
                            calc: *calc,
                            op: final_op,
                            rhs: NvalueRhs::Label(lit),
                        })
                    }
                    other => {
                        let final_op =
                            if lit_is_lhs { flip_op(op) } else { op };
                        Ok(ResolvedNode::NestMatch {
                            keys: vec![other.clone()],
                            nvalue: other,
                            op: final_op,
                            rhs: NvalueRhs::Label(lit),
                            context,
                        })
                    }
                }
            } else {
                let nv = nvalue.unwrap_or_else(|| {
                    keys.last()
                        .cloned()
                        .expect("Nest must have at least one key")
                });
                let final_op = if lit_is_lhs { flip_op(op) } else { op };
                Ok(ResolvedNode::NestMatch {
                    keys,
                    nvalue: nv,
                    op: final_op,
                    rhs: NvalueRhs::Label(lit),
                    context,
                })
            }
        }
        ResolvedNode::ItemfileProjection { context } => {
            let final_op = if lit_is_lhs { flip_op(op) } else { op };
            let m = ResolvedNode::ItemfileMatch {
                op: final_op,
                label: lit,
            };
            Ok(match context {
                Some(ctx) => ResolvedNode::And(vec![*ctx, m]),
                None => m,
            })
        }
        other => bail!(
            "Query operand in comparison must resolve to Nest, got: {:?}",
            other
        ),
    }
}

/// メイン解決ロジック（15パターンの比較処理）
fn resolve_single_match(
    lens: &Lens,
    left: Operand,
    op: ComparisonOp,
    right: Operand,
) -> Result<ResolvedNode> {
    match (left, right) {
        (Operand::TypeRef(tt), Operand::Literal(lab)) => {
            let (storage, bitical_type) = get_storage_and_type(lens, &tt);
            if storage == StorageMapping::Itemfile {
                return Ok(ResolvedNode::ItemfileMatch { op, label: lab });
            }
            Ok(ResolvedNode::Match {
                tag_type: tt,
                storage,
                bitical_type,
                op,
                label: lab,
            })
        }
        (Operand::Literal(lab), Operand::TypeRef(tt)) => {
            let (storage, bitical_type) = get_storage_and_type(lens, &tt);
            if storage == StorageMapping::Itemfile {
                return Ok(ResolvedNode::ItemfileMatch {
                    op: flip_op(op),
                    label: lab,
                });
            }
            Ok(ResolvedNode::Match {
                tag_type: tt,
                storage,
                bitical_type,
                op: flip_op(op),
                label: lab,
            })
        }
        (Operand::Aggregation(agg), Operand::Literal(lab)) => {
            let res_agg = resolve_aggregation(lens, *agg)?;
            Ok(ResolvedNode::AggregationMatch {
                agg: res_agg,
                op,
                rhs: NvalueRhs::Label(lab),
            })
        }
        (Operand::Literal(lab), Operand::Aggregation(agg)) => {
            let res_agg = resolve_aggregation(lens, *agg)?;
            Ok(ResolvedNode::AggregationMatch {
                agg: res_agg,
                op: flip_op(op),
                rhs: NvalueRhs::Label(lab),
            })
        }
        // (nest_calc) :> 100 → Nest 算術演算子の NestMatch に変換
        (Operand::Calculation(calc), Operand::Literal(lab))
            if calc_has_nest_operands(&calc) =>
        {
            let arithmetic_op = calc.op;
            let resolved = resolve_projection_arithmetic(lens, *calc)?;
            match resolved {
                // 異なるキーの算術演算: NestNestMatch 経由 (old path)
                ResolvedNode::NestNestMatch {
                    left_keys,
                    left_nvalue,
                    left_context,
                    op: _,
                    right_keys: _,
                    right_nvalue,
                    right_context: _,
                } => Ok(ResolvedNode::NestMatch {
                    keys: left_keys, // Arithmetic results usually keep left key
                    nvalue: ResolvedOperand::Calculation(Box::new(
                        ResolvedCalculationNode {
                            left: left_nvalue,
                            op: arithmetic_op,
                            right: right_nvalue,
                        },
                    )),
                    op,
                    rhs: NvalueRhs::Label(lab),
                    context: left_context,
                }),
                // 同一キーの算術演算: Nest { keys: [k], nvalue: calc } として返る
                ResolvedNode::Nest {
                    keys,
                    nvalue: Some(nv),
                    context,
                } => Ok(ResolvedNode::NestMatch {
                    keys,
                    nvalue: nv,
                    op,
                    rhs: NvalueRhs::Label(lab),
                    context,
                }),
                // 多段キー (keys > 1): 比較演算子は未サポート
                ResolvedNode::Nest { ref keys, .. } if keys.len() > 1 => {
                    let tag_name = |op: &ResolvedOperand| match op {
                        ResolvedOperand::TagRef { tag_type, .. } => {
                            format!("{}", tag_type)
                        }
                        other => format!("{:?}", other),
                    };
                    Err(crate::query::error::mismatched_arithmetic_keys(
                        &tag_name(&keys[0]),
                        &tag_name(&keys[1]),
                    ))
                }
                _ => Ok(resolved),
            }
        }
        // (1 + 2) :> size:
        (Operand::Calculation(calc), Operand::Literal(lab)) => {
            crate::query::error::check_label_calc_not_scalar(&calc, &op)?;
            let res_calc = resolve_calculation(lens, *calc)?;
            Ok(ResolvedNode::CalculationMatch {
                calc: res_calc,
                op,
                rhs: NvalueRhs::Label(lab),
            })
        }
        // size: > (1000 + 500)
        (Operand::TypeRef(tt), Operand::Calculation(calc)) => {
            if is_external_storage(lens, &tt) {
                bail!("'itemdata:' is not supported in this comparison");
            }
            let res_calc = resolve_calculation(lens, *calc)?;
            Ok(ResolvedNode::TagCalculationMatch {
                tag: resolve_tag_ref(lens, tt),
                op,
                calc: res_calc,
            })
        }
        // (1 + 2) :> size:
        // 意味: size: が (1+2) より大きい → size: > (1+2)
        // 解決後の TagCalculationMatch は (tag op calc) の順なので、演算子を反転させる必要がある
        (Operand::Calculation(calc), Operand::TypeRef(tt)) => {
            if is_external_storage(lens, &tt) {
                bail!("'itemdata:' is not supported in this comparison");
            }
            let res_calc = resolve_calculation(lens, *calc)?;
            Ok(ResolvedNode::TagCalculationMatch {
                tag: resolve_tag_ref(lens, tt),
                op: flip_op(op),
                calc: res_calc,
            })
        }
        // sum(size:) > (100 * 2)
        (Operand::Aggregation(agg), Operand::Calculation(calc)) => {
            let res_agg = resolve_aggregation(lens, *agg)?;
            let res_calc = resolve_calculation(lens, *calc)?;
            Ok(ResolvedNode::AggregationCalculationMatch {
                agg: res_agg,
                op,
                calc: res_calc,
            })
        }
        // (100 * 2) < sum(size:)
        (Operand::Calculation(calc), Operand::Aggregation(agg)) => {
            let res_agg = resolve_aggregation(lens, *agg)?;
            let res_calc = resolve_calculation(lens, *calc)?;
            Ok(ResolvedNode::AggregationCalculationMatch {
                agg: res_agg,
                op: flip_op(op),
                calc: res_calc,
            })
        }
        // sum(size:) > sum(extension:h & size:)
        (Operand::Aggregation(l_agg), Operand::Aggregation(r_agg)) => {
            let res_l = resolve_aggregation(lens, *l_agg)?;
            let res_r = resolve_aggregation(lens, *r_agg)?;
            Ok(ResolvedNode::AggregationAggregationMatch {
                left: res_l,
                op,
                right: res_r,
            })
        }
        // max(size:) == size:
        (Operand::Aggregation(agg), Operand::TypeRef(tt)) => {
            if is_external_storage(lens, &tt) {
                bail!("'itemdata:' is not supported in this comparison");
            }
            let res_agg = resolve_aggregation(lens, *agg)?;
            Ok(ResolvedNode::AggregationTagMatch {
                agg: res_agg,
                op,
                tag: resolve_tag_ref(lens, tt),
            })
        }
        // size: == max(size:)
        (Operand::TypeRef(tt), Operand::Aggregation(agg)) => {
            if is_external_storage(lens, &tt) {
                bail!("'itemdata:' is not supported in this comparison");
            }
            let res_agg = resolve_aggregation(lens, *agg)?;
            Ok(ResolvedNode::AggregationTagMatch {
                agg: res_agg,
                op: flip_op(op),
                tag: resolve_tag_ref(lens, tt),
            })
        }
        // 100 :< (nest_calc) → Nest 算術演算子の NestMatch に変換（flip）
        (Operand::Literal(lab), Operand::Calculation(calc))
            if calc_has_nest_operands(&calc) =>
        {
            let arithmetic_op = calc.op;
            let resolved = resolve_projection_arithmetic(lens, *calc)?;
            match resolved {
                // 異なるキーの算術演算: NestNestMatch 経由 (old path)
                ResolvedNode::NestNestMatch {
                    left_keys,
                    left_nvalue,
                    left_context,
                    op: _,
                    right_keys: _,
                    right_nvalue,
                    right_context: _,
                } => Ok(ResolvedNode::NestMatch {
                    keys: left_keys,
                    nvalue: ResolvedOperand::Calculation(Box::new(
                        ResolvedCalculationNode {
                            left: left_nvalue,
                            op: arithmetic_op,
                            right: right_nvalue,
                        },
                    )),
                    op: flip_op(op),
                    rhs: NvalueRhs::Label(lab),
                    context: left_context,
                }),
                // 同一キーの算術演算: Nest { keys: [k], nvalue: calc } として返る
                ResolvedNode::Nest {
                    keys,
                    nvalue: Some(nv),
                    context,
                } => Ok(ResolvedNode::NestMatch {
                    keys,
                    nvalue: nv,
                    op: flip_op(op),
                    rhs: NvalueRhs::Label(lab),
                    context,
                }),
                _ => Ok(resolved),
            }
        }
        // Literal < Calculation のパターン (例: 100MB < (size: / 2))
        (Operand::Literal(lab), Operand::Calculation(calc)) => {
            let res_calc = resolve_calculation(lens, *calc)?;
            // 値のパースは行わない（sql.rsに任せる）
            Ok(ResolvedNode::CalculationMatch {
                calc: res_calc,
                op: flip_op(op),
                rhs: NvalueRhs::Label(lab),
            })
        }
        // width: > height:
        (Operand::TypeRef(tt_l), Operand::TypeRef(tt_r)) => {
            if is_external_storage(lens, &tt_l)
                || is_external_storage(lens, &tt_r)
            {
                bail!("'itemdata:' is not supported in this comparison");
            }
            Ok(ResolvedNode::TagTagMatch {
                left: resolve_tag_ref(lens, tt_l),
                op,
                right: resolve_tag_ref(lens, tt_r),
            })
        }
        // 10 > 2 (リテラル同士のスカラー比較)
        (Operand::Literal(left), Operand::Literal(right)) => {
            Ok(ResolvedNode::ScalarMatch { left, op, right })
        }
        // nvalue 付き Nest への比較
        // (parentdir: &: count(ext:jpg)) :> 10 → NestMatch
        (Operand::Query(node), Operand::Literal(lit)) => {
            let resolved = resolve_query_node(lens, *node)?;
            match resolved {
                ResolvedNode::ItemfileProjection { context } => {
                    let m = ResolvedNode::ItemfileMatch { op, label: lit };
                    Ok(match context {
                        Some(ctx) => ResolvedNode::And(vec![*ctx, m]),
                        None => m,
                    })
                }
                ResolvedNode::Nest {
                    keys,
                    nvalue,
                    context,
                } => {
                    // 比較値は常に Nest の「最後の値」。
                    // nvalue はその最後の値を明示したもの。ない場合は keys の最後が最後の値。
                    let nv = nvalue.unwrap_or_else(|| {
                        keys.last().cloned().expect("Nest must have at least one key")
                    });
                    Ok(ResolvedNode::NestMatch {
                        keys,
                        nvalue: nv,
                        op,
                        rhs: NvalueRhs::Label(lit),
                        context,
                    })
                }
                ResolvedNode::And(mut nodes) => {
                    if let Some(idx) =
                        nodes.iter().position(|n| n.get_projection().is_some())
                    {
                        let proj = nodes.remove(idx);
                        let matched_proj = resolve_proj_node_with_literal(
                            lens, proj, op, lit, false,
                        )?;
                        match matched_proj {
                            ResolvedNode::And(inner) => nodes.extend(inner),
                            other => nodes.push(other),
                        }
                        Ok(ResolvedNode::And(nodes))
                    } else {
                        bail!("Query operand in comparison must contain projection")
                    }
                }
                _ => bail!(
                    "Query operand in comparison must resolve to Nest, got: {:?}",
                    resolved
                ),
            }
        }
        (Operand::Literal(lit), Operand::Query(node)) => {
            let resolved = resolve_query_node(lens, *node)?;
            match resolved {
                ResolvedNode::ItemfileProjection { context } => {
                    let m = ResolvedNode::ItemfileMatch {
                        op: flip_op(op),
                        label: lit,
                    };
                    Ok(match context {
                        Some(ctx) => ResolvedNode::And(vec![*ctx, m]),
                        None => m,
                    })
                }
                ResolvedNode::Nest {
                    keys,
                    nvalue,
                    context,
                } => {
                    let nv = nvalue.unwrap_or_else(|| {
                        keys.last().cloned().expect("Nest must have at least one key")
                    });
                    Ok(ResolvedNode::NestMatch {
                        keys,
                        nvalue: nv,
                        op: flip_op(op),
                        rhs: NvalueRhs::Label(lit),
                        context,
                    })
                }
                ResolvedNode::And(mut nodes) => {
                    if let Some(idx) =
                        nodes.iter().position(|n| n.get_projection().is_some())
                    {
                        let proj = nodes.remove(idx);
                        let matched_proj = resolve_proj_node_with_literal(
                            lens, proj, op, lit, true,
                        )?;
                        match matched_proj {
                            ResolvedNode::And(inner) => nodes.extend(inner),
                            other => nodes.push(other),
                        }
                        Ok(ResolvedNode::And(nodes))
                    } else {
                        bail!("Query operand in comparison must contain projection")
                    }
                }
                _ => bail!(
                    "Query operand in comparison must resolve to Nest, got: {:?}",
                    resolved
                ),
            }
        }
        // Query vs Query (両辺が Nest、比較演算子)
        // extension: などが And([is_dir:false, Nest { nvalue }]) に展開されるケースも処理する
        (Operand::Query(l_node), Operand::Query(r_node)) => {
            let res_l = resolve_query_node(lens, *l_node)?;
            let res_r = resolve_query_node(lens, *r_node)?;

            let (left_keys, left_nvalue, left_context) =
                extract_nvalue_projection_parts(res_l)?;
            let (right_keys, right_nvalue, right_context) =
                extract_nvalue_projection_parts(res_r)?;

            Ok(ResolvedNode::NestNestMatch {
                left_keys,
                left_nvalue,
                left_context,
                op: NestMatchOp::Comparison(op),
                right_keys,
                right_nvalue,
                right_context,
            })
        }
        // (size: - 100) :> (size: * 0.1)
        (Operand::Calculation(l_calc), Operand::Calculation(r_calc)) => {
            let left_calc = resolve_calculation(lens, *l_calc)?;
            let right_calc = resolve_calculation(lens, *r_calc)?;
            Ok(ResolvedNode::CalculationCalculationMatch {
                left_calc,
                op,
                right_calc,
            })
        }
        // (Query(Nest), >, Calculation(Query(Nest), /, Literal))
        // expand_nest 後に Nest が Calculation 内に Query として現れるパターン
        (Operand::Query(l_node), Operand::Calculation(calc)) => {
            let res_l = resolve_query_node(lens, *l_node)?;
            let (left_keys, left_nvalue, left_context) =
                extract_nvalue_projection_parts(res_l)?;
            let right_calc = resolve_calculation(lens, *calc)?;
            let right_nvalue =
                ResolvedOperand::Calculation(Box::new(right_calc));
            Ok(ResolvedNode::NestNestMatch {
                left_keys: left_keys.clone(),
                left_nvalue,
                left_context: left_context.clone(),
                op: NestMatchOp::Comparison(op),
                right_keys: left_keys,
                right_nvalue,
                right_context: left_context,
            })
        }
        (Operand::Calculation(calc), Operand::Query(r_node)) => {
            let res_r = resolve_query_node(lens, *r_node)?;
            let (right_keys, right_nvalue, right_context) =
                extract_nvalue_projection_parts(res_r)?;
            let left_calc = resolve_calculation(lens, *calc)?;
            let left_nvalue = ResolvedOperand::Calculation(Box::new(left_calc));
            Ok(ResolvedNode::NestNestMatch {
                left_keys: right_keys.clone(),
                left_nvalue,
                left_context: right_context.clone(),
                op: NestMatchOp::Comparison(op),
                right_keys,
                right_nvalue,
                right_context,
            })
        }
        _ => Err(anyhow::anyhow!("Unsupported comparison pattern")),
    }
}

fn get_storage_and_type(
    lens: &Lens,
    tt: &TagType,
) -> (StorageMapping, BiticalType) {
    match lens.look_up(tt) {
        Some(desc) => (desc.storage.clone(), desc.logical_type.to_bitical()),
        None => (
            StorageMapping::Basic {
                column: Col::LabelStr,
                tag_type: tt.as_str().to_string(),
            },
            BiticalType::String,
        ),
    }
}

fn resolve_tag_ref(lens: &Lens, tag_type: TagType) -> ResolvedOperand {
    let (storage, bitical_type) = get_storage_and_type(lens, &tag_type);
    ResolvedOperand::TagRef {
        tag_type,
        storage,
        bitical_type,
    }
}

pub fn flip_op(op: ComparisonOp) -> ComparisonOp {
    match op {
        ComparisonOp::Scalar(b) => ComparisonOp::Scalar(flip_basic_op(b)),
        ComparisonOp::Label(b) => ComparisonOp::Label(flip_basic_op(b)),
    }
}

pub fn flip_basic_op(
    op: crate::query::ast::BasicOp,
) -> crate::query::ast::BasicOp {
    use crate::query::ast::BasicOp;
    match op {
        BasicOp::Gt => BasicOp::Lt,
        BasicOp::Ge => BasicOp::Le,
        BasicOp::Lt => BasicOp::Gt,
        BasicOp::Le => BasicOp::Ge,
        other => other,
    }
}

// ========== ResolvedOrder ==========

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemOrderKey {
    Column(Col),
    Attribute(Col),
    Tag {
        tag_type: String,
        value: TagOrderValue,
        guard: Option<TagGuard>,
    },
    Presence {
        tag_type: String,
    },
    Random {
        seed: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagGuard {
    pub tag_type: String,
    pub column: Col,
    pub value: Bitical,
}

fn random_order_seed(seed: Option<u64>) -> anyhow::Result<u64> {
    seed.ok_or_else(|| anyhow::anyhow!("random order requires a seed"))
}

fn stored_order_key(storage: StorageMapping) -> Option<ItemOrderKey> {
    match storage {
        StorageMapping::Fixed(col) => Some(ItemOrderKey::Attribute(col)),
        StorageMapping::Basic {
            column: Col::LabelStr,
            tag_type,
        } => Some(ItemOrderKey::Tag {
            tag_type,
            value: TagOrderValue::LabelText,
            guard: None,
        }),
        StorageMapping::Basic { column, tag_type } => Some(ItemOrderKey::Tag {
            tag_type,
            value: TagOrderValue::Column(column),
            guard: None,
        }),
        StorageMapping::Composite | StorageMapping::Itemfile => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagOrderValue {
    Column(Col),
    LabelText,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelOrderKey {
    Label { index: usize },
    Random { seed: u64 },
}

/// 検索結果の並び順（types::Order）の物理解決結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOrder<K> {
    pub key: K,
    pub desc: bool,
}

pub type ItemOrder = ResolvedOrder<ItemOrderKey>;
pub type LabelOrder = ResolvedOrder<LabelOrderKey>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedOrders {
    Items(Vec<ItemOrder>),
    Labels(Vec<LabelOrder>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSource {
    TagsPartition,
    OneView,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DefinitionStorage {
    pub definitions: Option<PathBuf>,
    pub tags_dir: Option<PathBuf>,
    pub indexed: bool,
    pub attach_item_tags: bool,
}

fn oneview_sources_exist(store: &crate::db::Store) -> bool {
    use crate::db::TargetTable;
    [
        TargetTable::BaseTags,
        TargetTable::TagsByLocation,
        TargetTable::SystemTags,
        TargetTable::UserTags,
        TargetTable::ItemReferences,
        TargetTable::Definitions,
        TargetTable::RemovedFiles,
    ]
    .into_iter()
    .all(|target| store.path_for_target(target).exists())
}

fn has_parquet_file(dir: &Path) -> bool {
    dir.read_dir().is_ok_and(|mut entries| {
        entries.any(|e| {
            e.is_ok_and(|p| {
                p.path().extension().is_some_and(|ext| ext == "parquet")
            })
        })
    })
}

fn has_any_parquet(dir: &Path) -> bool {
    dir.read_dir().is_ok_and(|entries| {
        entries.flatten().any(|e| has_parquet_file(&e.path()))
    })
}

impl DefinitionStorage {
    pub fn from_store(store: &crate::db::Store) -> Self {
        let definitions =
            Some(store.path_for_target(crate::db::TargetTable::Definitions))
                .filter(|p| p.exists());
        let tags_dir = Some(store.tags_dir()).filter(|d| d.exists());
        Self {
            definitions,
            tags_dir,
            indexed: store.is_indexed(),
            attach_item_tags: oneview_sources_exist(store),
        }
    }

    pub fn valid_origins(&self) -> Vec<Origin> {
        Origin::iter()
            .filter(|o| *o != Origin::File || self.indexed)
            .collect()
    }

    pub fn type_origin_dirs(&self, tag_type: &str) -> Vec<PathBuf> {
        let Some(dir) = &self.tags_dir else {
            return Vec::new();
        };
        self.valid_origins()
            .into_iter()
            .map(|o| {
                crate::db::tags::type_partition_dir(
                    &dir.join(format!("origin={}", o.as_str())),
                    tag_type,
                )
            })
            .filter(|p| has_parquet_file(p))
            .collect()
    }

    pub fn type_exists(
        &self,
        conn: &duckdb::Connection,
        t: &TagType,
    ) -> Result<bool> {
        let exists = |q: SelectStatement| -> Result<bool> {
            let sql = format!(
                "SELECT EXISTS ({})",
                q.to_string(sea_query::PostgresQueryBuilder)
            );
            Ok(conn.query_row(&sql, [], |r| r.get(0))?)
        };
        if let Some(q) = self.tags_query(Some(t.as_str()), None) {
            if exists(q)? {
                return Ok(true);
            }
        }
        let Some(ir) = &self.definitions else {
            return Ok(false);
        };
        let mut q = crate::util::parquet_query(&ir.to_string_lossy());
        q.and_where(Expr::col(Col::ItemKind).eq(ItemKind::Type.as_str()))
            .and_where(Expr::col(Col::Definition).eq(t.as_str()));
        exists(q)
    }

    pub fn tags_query(
        &self,
        tag_type: Option<&str>,
        origins: Option<&[Origin]>,
    ) -> Option<SelectStatement> {
        let dir = self.tags_dir.as_ref()?;
        let readable: Vec<&str> = self
            .valid_origins()
            .into_iter()
            .filter(|o| origins.is_none_or(|os| os.contains(o)))
            .filter(|o| {
                let origin_dir = dir.join(format!("origin={}", o.as_str()));
                if let Some(t) = tag_type {
                    has_parquet_file(&crate::db::tags::type_partition_dir(
                        &origin_dir,
                        t,
                    ))
                } else {
                    has_any_parquet(&origin_dir)
                }
            })
            .map(|o| o.as_str())
            .collect();
        if readable.is_empty() {
            return None;
        }
        let mut q = crate::util::hive_parquet_query(dir);
        q.and_where(Expr::col(Col::Origin).is_in(readable));
        if let Some(t) = tag_type {
            q.and_where(Expr::col(Col::Type).eq(t));
        }
        Some(q)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ItemfileStorage {
    pub villas: Vec<PathBuf>,
    pub db_hash: String,
    pub strict_errors: bool,
    pub attach_tags: bool,
}

// ========== Resolver 構造体 ==========

/// クエリの論理展開と物理解決を統合する構造体
pub struct Resolver {
    lens: Lens,
    pub expanded_query: QueryNode,
    pub resolved_query: ResolvedNode,
    /// 解決済みの並び順（with_order で設定。空 = SQL 側の既定の並び）
    resolved_order: ResolvedOrders,
    short: bool,
    pub definition_storage: DefinitionStorage,
    pub itemfile_storage: ItemfileStorage,
}

impl Resolver {
    /// 展開済み QueryNode (AST) と TagRegistry から Resolver を直接生成
    pub fn from_node(
        node: QueryNode,
        registry: &crate::tag::TagRegistry,
        sink: &mut dyn crate::query::error::WarningSink,
    ) -> Result<Self> {
        let lens = Lens::from_registry(registry);

        // 論理展開 + 型チェック（logical_resolver.rsに委譲）
        let expanded = crate::query::logical_resolver::expand_query_node(
            &lens, node, sink,
        )?;

        // 物理解決（このファイル内のresolve_query_node）
        let resolved = resolve_query_node(&lens, expanded.clone())?;
        validate_external_storage(&resolved)?;

        // Phase 5: 最適化パスの適用
        let optimized = crate::query::lens_optimizer::optimize(resolved);

        Ok(Self {
            lens,
            expanded_query: expanded,
            resolved_query: optimized,
            resolved_order: ResolvedOrders::Items(Vec::new()),
            short: false,
            definition_storage: DefinitionStorage::default(),
            itemfile_storage: ItemfileStorage::default(),
        })
    }

    /// クエリ文字列と TagRegistry から Resolver を生成
    ///
    /// 処理フロー:
    /// 1. パース: Query文字列 → QueryNode (AST)
    /// 2. 論理展開: logical_resolver::expand_query_node()
    /// 3. 物理解決: resolve_query_node() → ResolvedNode
    ///
    /// 動的登録プラグインの interpret / expand_comparison を反映するには
    /// 実際の TagRegistry を渡すこと。テストなど標準タグのみでよい場合は
    /// `&TagRegistry::with_standard()` を渡す。
    ///
    /// パース時・論理展開時に検出された警告は `sink` へ即時発出される。
    pub fn new(
        query: &str,
        registry: &crate::tag::TagRegistry,
        sink: &mut dyn crate::query::error::WarningSink,
    ) -> Result<Self> {
        let node = if query.trim().is_empty() {
            QueryNode::And(vec![])
        } else {
            crate::query::parser::parse(query, sink)?
        };
        Self::from_node(node, registry, sink)
    }

    /// 警告を捨てて Resolver を生成する薄いラッパー。
    /// 警告の宛先を持たないテスト・内部呼び出し用。
    pub fn new_nowarn(
        query: &str,
        registry: &crate::tag::TagRegistry,
    ) -> Result<Self> {
        let mut discard: Vec<crate::query::error::Warning> = Vec::new();
        Self::new(query, registry, &mut discard)
    }

    /// Lens への参照を返す（Fetcherで使用）
    pub fn lens(&self) -> &Lens {
        &self.lens
    }

    pub fn with_short(mut self, short: bool) -> Self {
        self.short = short;
        self
    }

    pub fn short(&self) -> bool {
        self.short
    }

    pub fn with_store(mut self, store: &crate::db::Store) -> Result<Self> {
        self.definition_storage = DefinitionStorage::from_store(store);
        if self.uses_external_storage() {
            self.itemfile_storage.villas = store.try_villa_paths()?;
            self.itemfile_storage.db_hash = store
                .try_load_db_info()?
                .map(|info| info.db_created_hash)
                .unwrap_or_default();
        }
        Ok(self)
    }

    pub fn with_external_read(
        mut self,
        strict_errors: bool,
        attach_tags: bool,
    ) -> Self {
        self.itemfile_storage.strict_errors = strict_errors;
        self.itemfile_storage.attach_tags = attach_tags;
        self
    }

    pub fn uses_external_storage(&self) -> bool {
        self.resolved_query.uses_external_storage()
    }

    pub(crate) fn with_subquery(&self, resolved_query: ResolvedNode) -> Self {
        Self {
            lens: self.lens.clone(),
            expanded_query: self.expanded_query.clone(),
            resolved_query,
            resolved_order: ResolvedOrders::Items(Vec::new()),
            short: false,
            definition_storage: self.definition_storage.clone(),
            itemfile_storage: self.itemfile_storage.clone(),
        }
    }

    pub(crate) fn with_subquery_preserving_options(
        &self,
        resolved_query: ResolvedNode,
    ) -> Self {
        Self {
            lens: self.lens.clone(),
            expanded_query: self.expanded_query.clone(),
            resolved_query,
            resolved_order: self.resolved_order.clone(),
            short: self.short,
            definition_storage: self.definition_storage.clone(),
            itemfile_storage: self.itemfile_storage.clone(),
        }
    }

    pub(crate) fn candidate_resolver(&self) -> Self {
        let cand_node = crate::query::lens_optimizer::optimize(
            self.resolved_query.candidate_query(),
        );
        Self {
            lens: self.lens.clone(),
            expanded_query: self.expanded_query.clone(),
            resolved_query: cand_node,
            resolved_order: self.resolved_order.clone(),
            short: false,
            definition_storage: self.definition_storage.clone(),
            itemfile_storage: self.itemfile_storage.clone(),
        }
    }

    pub fn with_store_tags_dir(mut self, tags_dir: Option<PathBuf>) -> Self {
        self.definition_storage.tags_dir = tags_dir;
        self.definition_storage.indexed = true;
        self.definition_storage.attach_item_tags = true;
        self
    }

    pub fn get_single_direct_projection(&self) -> Option<String> {
        let (tag_type, ctx) = single_nest_projection(&self.resolved_query)?;
        let func = self.lens.look_up(&tag_type)?.logical_function.as_ref()?;
        func.query()
            .allows_direct_projection(ctx)
            .then(|| tag_type.as_str().to_string())
    }

    pub fn data_source(&self, tag_type: &str) -> DataSource {
        if self.short
            && !self
                .definition_storage
                .type_origin_dirs(tag_type)
                .is_empty()
        {
            return DataSource::TagsPartition;
        }
        DataSource::OneView
    }

    pub fn with_order(
        mut self,
        order: &[Order],
        seed: Option<u64>,
        conn: &duckdb::Connection,
    ) -> anyhow::Result<Self> {
        self.resolved_order = if self.returns_items() {
            ResolvedOrders::Items(self.resolve_item_orders(order, seed, conn)?)
        } else {
            ResolvedOrders::Labels(self.resolve_label_orders(order, seed)?)
        };
        Ok(self)
    }

    fn resolve_label_orders(
        &self,
        order: &[Order],
        seed: Option<u64>,
    ) -> anyhow::Result<Vec<LabelOrder>> {
        if !self.applies_order() {
            return Ok(Vec::new());
        }
        let types = self.resolved_query.projection_key_types();
        let merged = self.is_label_set_op();
        order
            .iter()
            .map(|o| self.resolve_label_order(o, &types, merged, seed))
            .collect()
    }

    fn resolve_label_order(
        &self,
        order: &Order,
        types: &[Option<TagType>],
        merged: bool,
        seed: Option<u64>,
    ) -> anyhow::Result<LabelOrder> {
        let Order::Type { tag_type, desc } = order else {
            return Ok(ResolvedOrder {
                key: LabelOrderKey::Random {
                    seed: random_order_seed(seed)?,
                },
                desc: false,
            });
        };
        if is_external_storage(&self.lens, tag_type) {
            bail!("ordering by '{}' is not supported", tag_type);
        }
        let index = types
            .iter()
            .position(|k| k.as_ref() == Some(tag_type))
            .ok_or_else(|| {
                crate::query::error::order_key_not_applicable(
                    tag_type,
                    &self.label_order_types(),
                )
            })?;
        Ok(ResolvedOrder {
            key: LabelOrderKey::Label {
                index: if merged { 0 } else { index },
            },
            desc: *desc,
        })
    }

    fn resolve_item_orders(
        &self,
        order: &[Order],
        seed: Option<u64>,
        conn: &duckdb::Connection,
    ) -> anyhow::Result<Vec<ItemOrder>> {
        let effective = if order.is_empty() {
            self.preferred_order_from_query()
        } else {
            order.to_vec()
        };
        effective
            .iter()
            .map(|o| self.resolve_item_order(o, seed, conn))
            .collect()
    }

    fn resolve_item_order(
        &self,
        order: &Order,
        seed: Option<u64>,
        conn: &duckdb::Connection,
    ) -> anyhow::Result<ItemOrder> {
        let Order::Type { tag_type, desc } = order else {
            return Ok(ResolvedOrder {
                key: ItemOrderKey::Random {
                    seed: random_order_seed(seed)?,
                },
                desc: false,
            });
        };
        let key = match tag_type.as_str() {
            "rank" => ItemOrderKey::Column(Col::Rank),
            "item_id" => ItemOrderKey::Column(Col::ItemId),
            _ => {
                if is_external_storage(&self.lens, tag_type) {
                    bail!("ordering by '{}' is not supported", tag_type);
                }
                self.ensure_order_type_exists(tag_type, conn)?;
                self.item_order_key(tag_type)
            }
        };
        Ok(ResolvedOrder { key, desc: *desc })
    }

    fn ensure_order_type_exists(
        &self,
        tag_type: &TagType,
        conn: &duckdb::Connection,
    ) -> anyhow::Result<()> {
        if self.lens.look_up(tag_type).is_some()
            || self.definition_storage.type_exists(conn, tag_type)?
        {
            return Ok(());
        }
        Err(crate::query::error::order_type_not_found(tag_type))
    }

    fn item_order_key(&self, tag_type: &TagType) -> ItemOrderKey {
        let descriptor = self.lens.look_up_or_default(tag_type);
        let own = ItemOrderKey::Tag {
            tag_type: tag_type.to_string(),
            value: TagOrderValue::LabelText,
            guard: None,
        };
        let Some(func) = descriptor.logical_function.filter(|_| {
            matches!(descriptor.storage, StorageMapping::Composite)
        }) else {
            return stored_order_key(descriptor.storage).unwrap_or(own);
        };
        match func.query().order_source() {
            Some(OrderSource::LabelOf(base)) => {
                match stored_order_key(
                    self.lens.look_up_or_default(&base).storage,
                ) {
                    Some(ItemOrderKey::Tag {
                        tag_type, value, ..
                    }) => ItemOrderKey::Tag {
                        tag_type,
                        value,
                        guard: func
                            .query()
                            .implies()
                            .and_then(|(t, label)| self.tag_guard(&t, label)),
                    },
                    other => other.unwrap_or(own),
                }
            }
            Some(OrderSource::Presence(t)) => {
                match self.lens.look_up_or_default(&t).storage {
                    StorageMapping::Basic { tag_type, .. } => {
                        ItemOrderKey::Presence { tag_type }
                    }
                    _ => own,
                }
            }
            None => own,
        }
    }

    fn tag_guard(&self, tag_type: &TagType, label: Label) -> Option<TagGuard> {
        match self.lens.look_up_or_default(tag_type).storage {
            StorageMapping::Basic { column, tag_type } => Some(TagGuard {
                tag_type,
                column,
                value: label.value,
            }),
            _ => None,
        }
    }

    /// resolve 済みクエリが単独の DefinitionRef なら、その定義種別の
    /// TagFunction が Display で宣言する優先 Order を返す。
    /// 複合クエリ（And/Or 等）や宣言が無い場合は空（= 既定の並び）。
    fn preferred_order_from_query(&self) -> Vec<Order> {
        let ResolvedNode::DefinitionRef { def, .. } = &self.resolved_query
        else {
            return Vec::new();
        };
        self.lens
            .look_up(&TagType::from(def.kind.as_str()))
            .and_then(|d| d.logical_function.as_ref())
            .and_then(|f| f.display())
            .map(|d| d.preferred_order())
            .unwrap_or_default()
    }

    /// 解決済みの並び順を返す（SQL 生成で使用。空 = 既定の並び）。
    pub fn item_order(&self) -> &[ItemOrder] {
        match &self.resolved_order {
            ResolvedOrders::Items(v) => v,
            ResolvedOrders::Labels(_) => &[],
        }
    }

    pub fn label_order(&self) -> &[LabelOrder] {
        match &self.resolved_order {
            ResolvedOrders::Labels(v) => v,
            ResolvedOrders::Items(_) => &[],
        }
    }

    pub fn applies_order(&self) -> bool {
        self.returns_items() || self.get_projection().is_some()
    }

    pub fn label_order_types(&self) -> Vec<TagType> {
        self.resolved_query
            .projection_key_types()
            .into_iter()
            .flatten()
            .collect::<indexmap::IndexSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn returns_items(&self) -> bool {
        if self.resolved_query.has_definition_branch() {
            return true;
        }
        if self.get_projection().is_some() {
            return !self.is_label_set_op()
                && self.get_nvalue_condition().is_some();
        }
        !self.resolved_query.is_scalar()
    }

    /// 投影対象の型を返す
    pub fn get_projection(&self) -> Option<TagType> {
        self.resolved_query.get_projection()
    }

    /// 結果が representative を持ち nest decode 経路でデコードすべきか。
    pub fn has_representative(&self) -> bool {
        self.resolved_query.has_representative()
    }

    /// ラベル集合演算クエリかどうかを返す（And でラップされた内部の LabelSetOp も検出する）
    pub fn is_label_set_op(&self) -> bool {
        self.resolved_query.get_label_set_op().is_some()
    }

    /// ラベル集合演算ノードを返す（And[LabelSetOp, filter] の場合も内部を返す）
    pub fn get_label_set_op_node(&self) -> Option<&ResolvedNode> {
        self.resolved_query.get_label_set_op()
    }

    /// トップレベル集約を返す
    pub fn get_aggregation(&self) -> Option<ResolvedAggregationNode> {
        match &self.resolved_query {
            ResolvedNode::Aggregation(agg) => Some(agg.clone()),
            _ => None,
        }
    }

    /// nvalue（評価値）定義を返す
    pub fn get_nvalue(&self) -> Option<&ResolvedOperand> {
        self.resolved_query.get_nvalue()
    }

    pub fn get_nvalue_combined(&self) -> Option<ResolvedOperand> {
        self.resolved_query.get_nvalue_combined()
    }

    /// nvalue に対するフィルタ条件を返す（resolved_query から再帰的に探索）
    pub fn get_nvalue_condition(&self) -> Option<(ComparisonOp, NvalueRhs)> {
        self.resolved_query.get_nvalue_condition()
    }

    /// スカラー集計結果のラベル型を返す。
    /// 集計に使用したラベルが単一種類の場合のみ Some(TagType) を返す。
    pub fn get_scalar_result_label_type(&self) -> Option<TagType> {
        self.resolved_query.get_scalar_result_label_type()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::BiticalType;
    use crate::query::ast::ArithmeticOp;
    use crate::query::lens_schema::build_str_condition;
    use crate::query::lens_schema::StorageMapping;
    use crate::tag::TagRegistry;
    use crate::types::{Label, SType};

    fn resolve(query: &str) -> ResolvedNode {
        let registry = TagRegistry::with_standard();
        Resolver::new_nowarn(query, &registry)
            .unwrap()
            .resolved_query
    }

    #[test]
    fn definition_branches_intersect_by_name_only_when_every_operand_has_definitions(
    ) {
        assert_eq!(
            resolve("type:* & origin:builtin")
                .definition_branches(true)
                .len(),
            1
        );
        assert!(resolve("type:score & bitical_type:integer")
            .definition_branches(true)
            .is_empty());
    }

    #[test]
    fn wildcard_all_resolves_to_items_and_unregistered_definitions() {
        let ResolvedNode::Or(nodes) = resolve("*:*") else {
            panic!("*:* should resolve to Or")
        };
        assert_eq!(nodes.len(), 3);
        assert!(nodes[1..].iter().all(|n| {
            matches!(
                n,
                ResolvedNode::DefinitionRef { def, .. } if !def.recorded
            )
        }));
    }

    #[test]
    fn test_resolver_determine_data_source_dynamically() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let tags_dir = dir.path().join("tags");
        let file_ext = tags_dir.join("origin=file/type=extension");
        std::fs::create_dir_all(&file_ext).unwrap();
        std::fs::File::create(file_ext.join("data.parquet")).unwrap();

        let registry = TagRegistry::with_standard();
        let resolver_short = Resolver::new_nowarn("extension:", &registry)
            .unwrap()
            .with_short(true)
            .with_store_tags_dir(Some(tags_dir.clone()));

        assert_eq!(
            resolver_short.data_source("extension"),
            DataSource::TagsPartition,
        );
        assert_eq!(resolver_short.data_source("size"), DataSource::OneView,);
        assert_eq!(resolver_short.data_source("mtime"), DataSource::OneView,);

        let resolver_normal = Resolver::new_nowarn("extension:", &registry)
            .unwrap()
            .with_short(false)
            .with_store_tags_dir(Some(tags_dir));

        assert_eq!(
            resolver_normal.data_source("extension"),
            DataSource::OneView,
        );
    }

    #[test]
    fn test_definition_storage_type_origin_dirs_respect_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(dir.path().join("db")).unwrap();
        let file = store.tags_origin_dir(Origin::File);
        let user = store.tags_origin_dir(Origin::User);
        for part in [
            user.join("type=project"),
            user.join("type=name"),
            file.join("type=name"),
        ] {
            std::fs::create_dir_all(&part).unwrap();
            std::fs::File::create(part.join("data.parquet")).unwrap();
        }
        let storage = DefinitionStorage::from_store(&store);
        assert_eq!(storage.type_origin_dirs("name"), [user.join("type=name")]);

        std::fs::File::create(store.complete_path()).unwrap();
        let storage = DefinitionStorage::from_store(&store);
        let mut names = storage.type_origin_dirs("name");
        let mut expected = vec![user.join("type=name"), file.join("type=name")];
        names.sort();
        expected.sort();
        assert_eq!(names, expected);
        assert_eq!(
            storage.type_origin_dirs("project"),
            [user.join("type=project")]
        );
        assert!(storage.type_origin_dirs("extension").is_empty());
    }

    #[test]
    fn test_definition_storage_finds_escaped_type_partition() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(dir.path().join("db")).unwrap();
        let part = store
            .tags_origin_dir(Origin::User)
            .join("type=%E6%97%A5%E6%9C%AC");
        std::fs::create_dir_all(&part).unwrap();
        std::fs::File::create(part.join("data.parquet")).unwrap();
        let storage = DefinitionStorage::from_store(&store);

        assert_eq!(storage.type_origin_dirs("日本"), [part]);
        assert!(storage.tags_query(Some("日本"), None).is_some());
    }

    #[test]
    fn test_is_pure_scalar() {
        // Literal is pure scalar
        let lit = ResolvedOperand::Literal(Label::from(10));
        assert!(lit.is_pure_scalar());

        // TagRef is NOT pure scalar
        let tag = ResolvedOperand::TagRef {
            tag_type: TagType::Base(SType::Size),
            storage: StorageMapping::Fixed(crate::db::Col::LabelInt),
            bitical_type: BiticalType::Integer,
        };
        assert!(!tag.is_pure_scalar());

        // Aggregation is pure scalar
        let agg = ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(
            Box::new(ResolvedNode::And(vec![])),
        ));
        assert!(agg.is_pure_scalar());

        // Calculation of pure scalars is pure scalar
        let calc_pure =
            ResolvedOperand::Calculation(Box::new(ResolvedCalculationNode {
                left: lit.clone(),
                op: ArithmeticOp::Add,
                right: agg.clone(),
            }));
        assert!(calc_pure.is_pure_scalar());

        // Calculation with TagRef is NOT pure scalar
        let calc_not_pure =
            ResolvedOperand::Calculation(Box::new(ResolvedCalculationNode {
                left: tag.clone(),
                op: ArithmeticOp::Add,
                right: lit.clone(),
            }));
        assert!(!calc_not_pure.is_pure_scalar());
    }

    #[test]
    fn test_cond_and_basic() {
        let node = ResolvedNode::ColumnMatch {
            tag: SType::LabelStr,
            label: Label::from("val"),
        };

        let nodes = vec![node];
        let cond = cond_and(&nodes);
        let debug_str = format!("{:?}", cond);
        assert!(!debug_str.is_empty());
    }

    #[test]
    fn test_build_str_condition() {
        let cond =
            build_str_condition(Col::LabelStr, BinOper::Equal, "test_val");
        let debug_str = format!("{:?}", cond);
        assert!(!debug_str.is_empty());
    }

    #[test]
    fn test_extract_agg_parts_logic() {
        use crate::db::Col;
        use crate::query::lens_schema::StorageMapping;
        use crate::types::{Label, SType, TagType};

        // Prepare nodes
        // Case 1: And(Nest, Filter)
        let projection = ResolvedNode::Nest {
            keys: vec![ResolvedOperand::TagRef {
                tag_type: TagType::Base(SType::Size),
                storage: StorageMapping::Fixed(Col::Size),
                bitical_type: BiticalType::Integer,
            }],
            nvalue: None,
            context: None,
        };
        let filter = ResolvedNode::ColumnMatch {
            tag: SType::Extension,
            label: Label::from("txt"),
        };

        let and_node =
            ResolvedNode::And(vec![projection.clone(), filter.clone()]);

        let (storage, extracted_filter, _) = and_node.extract_agg_parts();

        // Verification
        assert!(storage.is_some(), "Storage should be extracted");
        assert_eq!(
            storage.unwrap(),
            &StorageMapping::Fixed(Col::Size),
            "Storage content mismatch"
        );

        assert!(extracted_filter.is_some(), "Filter should be extracted");
        assert_eq!(
            extracted_filter.unwrap(),
            filter,
            "Filter content mismatch"
        );
    }

    #[test]
    fn test_resolve_calculation_literal() {
        use crate::query::ast::{ArithmeticOp, CalculationNode, Operand};
        use crate::types::Label;

        let lens = Lens::base_standard();
        let calc = CalculationNode {
            left: Operand::Literal(Label::from(1)),
            op: ArithmeticOp::Add,
            right: Operand::Literal(Label::from(2)),
        };

        let result = resolve_calculation(&lens, calc);
        assert!(result.is_ok());

        let resolved = result.unwrap();
        assert_eq!(resolved.op, ArithmeticOp::Add);
        assert_eq!(resolved.left, ResolvedOperand::Literal(Label::from(1)));
        assert_eq!(resolved.right, ResolvedOperand::Literal(Label::from(2)));
    }

    #[test]
    fn test_resolve_calculation_with_tag_ref() {
        use crate::query::ast::{ArithmeticOp, CalculationNode, Operand};
        use crate::types::{Label, SType, TagType};

        let lens = Lens::base_standard();
        let calc = CalculationNode {
            left: Operand::TypeRef(TagType::Base(SType::Size)),
            op: ArithmeticOp::Add,
            right: Operand::Literal(Label::from(100)),
        };

        let result = resolve_calculation(&lens, calc);
        assert!(result.is_ok());

        let resolved = result.unwrap();
        assert_eq!(resolved.op, ArithmeticOp::Add);

        // 左側がTagRefであることを確認
        match &resolved.left {
            ResolvedOperand::TagRef {
                tag_type, storage, ..
            } => {
                assert_eq!(*tag_type, TagType::Base(SType::Size));
                // size: は Basic（EAV）として保存されている
                assert!(matches!(storage, StorageMapping::Basic { .. }));
            }
            _ => panic!("Expected TagRef"),
        }

        // 右側がLiteralであることを確認
        assert_eq!(resolved.right, ResolvedOperand::Literal(Label::from(100)));
    }

    #[test]
    fn test_resolve_calculation_nested() {
        use crate::query::ast::{ArithmeticOp, CalculationNode, Operand};
        use crate::types::Label;

        let lens = Lens::base_standard();

        // ((1 + 2) * 3) のような入れ子構造
        let inner_calc = CalculationNode {
            left: Operand::Literal(Label::from(1)),
            op: ArithmeticOp::Add,
            right: Operand::Literal(Label::from(2)),
        };

        let outer_calc = CalculationNode {
            left: Operand::Calculation(Box::new(inner_calc)),
            op: ArithmeticOp::Mul,
            right: Operand::Literal(Label::from(3)),
        };

        let result = resolve_calculation(&lens, outer_calc);
        assert!(result.is_ok());

        let resolved = result.unwrap();
        assert_eq!(resolved.op, ArithmeticOp::Mul);

        // 左側がCalculationであることを確認
        match &resolved.left {
            ResolvedOperand::Calculation(nested) => {
                assert_eq!(nested.op, ArithmeticOp::Add);
                assert_eq!(
                    nested.left,
                    ResolvedOperand::Literal(Label::from(1))
                );
                assert_eq!(
                    nested.right,
                    ResolvedOperand::Literal(Label::from(2))
                );
            }
            _ => panic!("Expected Calculation"),
        }

        // 右側がLiteralであることを確認
        assert_eq!(resolved.right, ResolvedOperand::Literal(Label::from(3)));
    }

    #[test]
    fn test_resolve_operand_with_aggregation() {
        use crate::query::ast::{
            AggregationNode, ArithmeticAggOp, ArithmeticOp, CalculationNode,
            Operand, QueryNode,
        };
        use crate::types::{Label, SType, TagType};

        let lens = Lens::base_standard();

        // sum(size:) のAggregationNode
        let agg_node = AggregationNode::Arithmetic {
            op: ArithmeticAggOp::Sum,
            inner: Box::new(QueryNode::base_nest(Operand::TypeRef(
                TagType::Base(SType::Size),
            ))),
        };

        // (sum(size:) + 100) のCalculationNode
        let calc = CalculationNode {
            left: Operand::Aggregation(Box::new(agg_node)),
            op: ArithmeticOp::Add,
            right: Operand::Literal(Label::from(100)),
        };

        let result = resolve_calculation(&lens, calc);
        assert!(result.is_ok());

        let resolved = result.unwrap();
        assert_eq!(resolved.op, ArithmeticOp::Add);

        // 左側がAggregationであることを確認
        match &resolved.left {
            ResolvedOperand::Aggregation(agg) => {
                // ResolvedAggregationNode::Arithmeticであることを確認
                match agg {
                    ResolvedAggregationNode::Arithmetic { op, .. } => {
                        assert_eq!(*op, ArithmeticAggOp::Sum);
                    }
                    _ => panic!("Expected Arithmetic aggregation"),
                }
            }
            _ => panic!("Expected Aggregation"),
        }

        // 右側がLiteralであることを確認
        assert_eq!(resolved.right, ResolvedOperand::Literal(Label::from(100)));
    }

    #[test]
    fn test_resolve_operand_literal() {
        use crate::query::ast::Operand;
        use crate::types::Label;

        let lens = Lens::base_standard();
        let op = Operand::Literal(Label::from(42));
        let resolved = resolve_operand(&lens, &op).unwrap();

        match resolved {
            ResolvedOperand::Literal(l) => assert_eq!(l.as_i64(), 42),
            _ => panic!("Expected Literal"),
        }
    }

    #[test]
    fn test_resolve_operand_tag_ref() {
        use crate::query::ast::Operand;
        use crate::types::{SType, TagType};

        let lens = Lens::base_standard();
        let op = Operand::TypeRef(TagType::Base(SType::Size));
        let resolved = resolve_operand(&lens, &op).unwrap();

        match resolved {
            ResolvedOperand::TagRef { tag_type, .. } => {
                assert_eq!(tag_type, TagType::Base(SType::Size));
            }
            _ => panic!("Expected TagRef"),
        }
    }

    #[test]
    fn test_resolve_comparison_simple() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        let lens = Lens::base_standard();

        // size: > 100
        let cmp = ComparisonNode {
            first: Operand::TypeRef("size".into()),
            rest: vec![(
                ComparisonOp::Scalar(BasicOp::Gt),
                Operand::Literal(crate::types::Label::from(100i64)),
            )],
        };

        let resolved = resolve_comparison(&lens, cmp).unwrap();
        if let crate::query::lens_resolver::ResolvedNode::Match {
            op,
            label,
            ..
        } = resolved
        {
            assert_eq!(op, ComparisonOp::Scalar(BasicOp::Gt));
            assert_eq!(label.as_i64(), 100);
        } else {
            panic!("Expected Match, got {:?}", resolved);
        }
    }

    #[test]
    fn test_resolve_tag_tag_comparison() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::TagType;
        let lens = Lens::base_standard();

        // width: > height:
        let cmp = ComparisonNode {
            first: Operand::TypeRef(TagType::from("width")),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Gt),
                Operand::TypeRef(TagType::from("height")),
            )],
        };

        let resolved = resolve_comparison(&lens, cmp).unwrap();
        if let ResolvedNode::TagTagMatch { op, .. } = resolved {
            assert_eq!(op, ComparisonOp::Label(BasicOp::Gt));
        } else {
            panic!("Expected TagTagMatch, got {:?}", resolved);
        }
    }

    #[test]
    fn test_extract_agg_parts_calculation() {
        use crate::query::ast::{ArithmeticOp, CalculationNode, Operand};
        use crate::types::{Label, SType, TagType};

        let lens = Lens::base_standard();
        // size: - 100
        let calc = CalculationNode {
            left: Operand::TypeRef(TagType::Base(SType::Size)),
            op: ArithmeticOp::Sub,
            right: Operand::Literal(Label::from(100)),
        };
        let resolved_calc = resolve_calculation(&lens, calc).unwrap();
        let operand = ResolvedOperand::Calculation(Box::new(resolved_calc));
        let node = ResolvedNode::Nest {
            keys: vec![operand.clone()],
            nvalue: None,
            context: None,
        };

        // 修正後の期待値: (Some(storage), None, Some(operand))
        let (storage, filter, res_op) = node.extract_agg_parts();
        assert!(storage.is_some());
        assert!(matches!(storage.unwrap(), StorageMapping::Basic { .. }));
        assert!(filter.is_none());
        assert!(res_op.is_some());
        assert_eq!(res_op.unwrap(), &operand);
    }

    #[test]
    fn test_validate_calculation_types_string_sub_rejected() {
        use crate::query::ast::ArithmeticOp;
        use crate::types::Label;

        let left = ResolvedOperand::Literal(Label::other(
            crate::types::Bitical::String("a".into()),
        ));
        let right = ResolvedOperand::Literal(Label::other(
            crate::types::Bitical::String("b".into()),
        ));

        let result =
            validate_calculation_types(&left, &right, ArithmeticOp::Sub);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Unsupported arithmetic"));
    }

    #[test]
    fn test_validate_calculation_types_mixed_type_rejected() {
        use crate::query::ast::ArithmeticOp;
        use crate::types::Label;

        let left = ResolvedOperand::Literal(Label::other(
            crate::types::Bitical::String("a".into()),
        ));
        let right = ResolvedOperand::Literal(Label::from(1i64));

        let result =
            validate_calculation_types(&left, &right, ArithmeticOp::Add);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("String and non-String"));
    }

    #[test]
    fn test_validate_calculation_types_string_add_allowed() {
        use crate::query::ast::ArithmeticOp;
        use crate::types::Label;

        let left = ResolvedOperand::Literal(Label::other(
            crate::types::Bitical::String("a".into()),
        ));
        let right = ResolvedOperand::Literal(Label::other(
            crate::types::Bitical::String("b".into()),
        ));

        let result =
            validate_calculation_types(&left, &right, ArithmeticOp::Add);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_calculation_types_int_sub_allowed() {
        use crate::query::ast::ArithmeticOp;
        use crate::types::Label;

        let left = ResolvedOperand::Literal(Label::from(10i64));
        let right = ResolvedOperand::Literal(Label::from(5i64));

        let result =
            validate_calculation_types(&left, &right, ArithmeticOp::Sub);
        assert!(result.is_ok());
    }

    // ========== Nest (Phase 3) テスト ==========

    #[test]
    fn test_resolve_nest_nvalue() {
        // parentdir: &: count(extension:jpg) → Nest { nvalue: Some(Count) }
        let resolver = Resolver::new_nowarn(
            "parentdir: &: count(extension:jpg)",
            &TagRegistry::with_standard(),
        )
        .expect("nest with agg should resolve");
        match &resolver.resolved_query {
            ResolvedNode::Nest { nvalue, keys, .. } => {
                assert!(nvalue.is_some(), "nvalue should be present");
                match nvalue.as_ref().unwrap() {
                    ResolvedOperand::Aggregation(
                        ResolvedAggregationNode::Count(_),
                    ) => {}
                    other => panic!("Expected Count nvalue, got {:?}", other),
                }
                // operand は parentdir の TagRef
                match keys.first().unwrap() {
                    ResolvedOperand::TagRef { tag_type, .. } => {
                        assert_eq!(tag_type.as_str(), "parentdir");
                    }
                    _ => panic!(
                        "Expected TagRef operand, got {:?}",
                        keys.first().unwrap()
                    ),
                }
            }
            other => panic!("Expected Nest with nvalue, got {:?}", other),
        }
    }

    #[test]
    fn test_resolve_nest_sum_nvalue() {
        // project: &: sum(size:) → Nest { nvalue: Some(Sum) }
        let resolver = Resolver::new_nowarn(
            "project: &: sum(size:)",
            &TagRegistry::with_standard(),
        )
        .expect("nest with sum should resolve");
        match &resolver.resolved_query {
            ResolvedNode::Nest { nvalue, keys, .. } => {
                assert!(nvalue.is_some());
                match nvalue.as_ref().unwrap() {
                    ResolvedOperand::Aggregation(
                        ResolvedAggregationNode::Arithmetic {
                            op: crate::query::ast::ArithmeticAggOp::Sum,
                            ..
                        },
                    ) => {}
                    other => panic!("Expected Sum nvalue, got {:?}", other),
                }
                match keys.first().unwrap() {
                    ResolvedOperand::TagRef { tag_type, .. } => {
                        assert_eq!(tag_type.as_str(), "project");
                    }
                    _ => panic!("Expected TagRef operand"),
                }
            }
            other => panic!("Expected Nest with nvalue, got {:?}", other),
        }
    }

    #[test]
    fn test_projection_no_regression() {
        // size: → Nest { nvalue: None }
        let resolver =
            Resolver::new_nowarn("size:", &TagRegistry::with_standard())
                .expect("simple projection should resolve");
        match &resolver.resolved_query {
            ResolvedNode::Nest { nvalue, .. } => {
                assert!(
                    nvalue.is_none(),
                    "plain projection should have no nvalue"
                );
            }
            other => panic!("Expected Nest, got {:?}", other),
        }
    }

    /// `extension:` のように展開後 And([filter, Nest]) になるケースでも
    /// get_nvalue() が再帰的に nvalue を取得できることを確認
    #[test]
    fn test_get_nvalue_through_and() {
        // extension: は And([is_dir:false, Nest(extension)]) に展開される
        let resolver = Resolver::new_nowarn(
            "extension: &: count(name:test)",
            &TagRegistry::with_standard(),
        )
        .unwrap();

        // get_projection は And 内の Projection を見つける
        assert!(
            resolver.get_projection().is_some(),
            "Should find projection inside And"
        );

        // get_nvalue も And 内の Nest の nvalue を見つける
        assert!(
            resolver.get_nvalue().is_some(),
            "Should find nvalue inside And (extension: expands to And)"
        );
    }

    /// And でラップされていない純粋な Nest の nvalue も取得できる
    #[test]
    fn test_get_nvalue_direct_projection() {
        // parentdir は展開後も Nest のまま (And でラップされない)
        let resolver = Resolver::new_nowarn(
            "parentdir: &: count(extension:jpg)",
            &TagRegistry::with_standard(),
        )
        .unwrap();

        assert!(resolver.get_projection().is_some());
        assert!(
            resolver.get_nvalue().is_some(),
            "Should find nvalue on direct Nest"
        );
    }

    /// 右辺 Comparison (agg vs literal) → logical_resolver で分配され
    /// (parentdir: &: count(ext:jpg)) :> 1 のラベル比較に変換される。
    /// nvalue 付き Nest として解決される（nvalue でフィルタ済み）。
    #[test]
    fn test_resolve_nest_comparison_distributed() {
        let resolver = Resolver::new_nowarn(
            "parentdir: &: (count(extension:jpg) > 1)",
            &TagRegistry::with_standard(),
        )
        .expect("nest comparison should resolve");

        // Nest として解決される（nvalue 付き比較は Projection を返す）
        assert!(resolver.get_projection().is_some(), "Should return Nest");
        let tag = resolver.get_projection().unwrap();
        assert_eq!(tag.as_str(), "parentdir");

        // nvalue が付与されている
        let nvalue = resolver.get_nvalue();
        assert!(nvalue.is_some(), "Should have nvalue");
        assert!(
            matches!(
                nvalue.unwrap(),
                ResolvedOperand::Aggregation(ResolvedAggregationNode::Count(_))
            ),
            "nvalue should be Count"
        );

        // nvalue に対するフィルタ条件が保持されている
        let cond = resolver.get_nvalue_condition();
        assert!(cond.is_some(), "Should have nvalue_condition");
    }

    /// 右辺 Comparison (literal op agg) → 反転して分配
    /// `parentdir: &: (1 < count(ext:jpg))` は
    /// `(parentdir: &: count(ext:jpg)) :> 1` に正規化される
    #[test]
    fn test_resolve_nest_comparison_flipped_distributed() {
        let resolver = Resolver::new_nowarn(
            "parentdir: &: (1 < count(extension:jpg))",
            &TagRegistry::with_standard(),
        )
        .expect("flipped nest comparison should resolve");

        assert!(resolver.get_projection().is_some());
        assert!(resolver.get_nvalue().is_some());
        assert!(
            resolver.get_nvalue_condition().is_some(),
            "Should have nvalue_condition"
        );
    }

    /// 右辺 Comparison (agg vs agg) → 両辺が Nest で包まれて分配
    /// `parentdir: &: (avg(size:) == sum(size:))`
    /// → `(parentdir: &: avg(size:)) := (parentdir: &: sum(size:))`
    /// 両辺が Query の場合は Phase 4 では未対応
    #[test]
    fn test_resolve_nest_comparison_agg_agg_distributed() {
        // 両辺が Query(Nest) の比較をサポート済み
        let resolver = Resolver::new_nowarn(
            "parentdir: &: (avg(size:) == sum(size:))",
            &TagRegistry::with_standard(),
        )
        .expect("Query-vs-Query comparison (nested) should now resolve");

        // 解析結果が NestNestMatch であることを確認
        assert!(
            matches!(
                resolver.resolved_query,
                ResolvedNode::NestNestMatch { .. }
            ),
            "Expected NestNestMatch, got: {:?}",
            resolver.resolved_query
        );
    }

    /// 右辺スカラー → nvalue: Some(Literal(100))
    #[test]
    fn test_resolve_nest_scalar_right() {
        let resolver = Resolver::new_nowarn(
            "parentdir: &: 100",
            &TagRegistry::with_standard(),
        )
        .expect("nest with scalar right should resolve");

        assert!(resolver.get_projection().is_some());
        let nvalue = resolver.get_nvalue();
        assert!(nvalue.is_some(), "Scalar right should have nvalue");
        assert!(
            matches!(nvalue.unwrap(), ResolvedOperand::Literal(_)),
            "nvalue should be Literal(100)"
        );
    }

    /// 右辺 Calculation → nvalue: Some(Calculation(...))
    /// `parentdir: &: (size: * 2)` は深さ1、nvalue が算術式
    #[test]
    fn test_resolve_nest_calculation_right() {
        // TypeRef を含む Calculation は純粋スカラーではないため、
        // nvalue ではなく複合キーの一つとして Nest を深化させる。
        // QUERY.md Level n 例: `project: &: (extension: + 1)`
        let resolver = Resolver::new_nowarn(
            "parentdir: &: (size: * 2)",
            &TagRegistry::with_standard(),
        )
        .expect("nest with calculation right should resolve");

        assert!(resolver.get_projection().is_some());
        // size: * 2 は TypeRef を含むため key として扱われる → nvalue は None
        assert!(
            resolver.get_nvalue().is_none(),
            "TypeRef calculation should be a key (Level n), not nvalue, got: {:?}",
            resolver.get_nvalue()
        );
        // Nest { keys: [parentdir, Calculation(size*2)], nvalue: None } になる
        let operands = resolver.resolved_query.get_projection_operands();
        assert!(
            matches!(operands, Some(s) if s.len() >= 2),
            "size: * 2 should be added as a key (depth 2+), got operands: {:?}",
            operands
        );
    }

    #[test]
    fn test_condition_beside_nest_with_nvalue_stays_outside() {
        let query = "extension:html & parentdir: &: count(extension:jpg)";
        let result = Resolver::new_nowarn(query, &TagRegistry::with_standard())
            .expect("Should resolve query");
        let ResolvedNode::And(nodes) = &result.resolved_query else {
            panic!("Expected And node, got {:?}", result.resolved_query);
        };
        assert!(
            matches!(
                nodes.as_slice(),
                [
                    _,
                    ResolvedNode::Nest {
                        nvalue: Some(_),
                        context: None,
                        ..
                    },
                ]
            ),
            "got {nodes:?}"
        );
    }

    #[test]
    fn test_resolve_query_vs_query_comparison() {
        // クエリ: (parentdir: &: count(ext:jpg)) == (parentdir: &: count(ext:png))
        let query = "(parentdir: &: count(extension:jpg)) == (parentdir: &: count(extension:png))";
        // 現在は解決ロジックを実装済みなので、Ok(NestNestMatch) が返るはず
        let result = Resolver::new_nowarn(query, &TagRegistry::with_standard())
            .expect("Should resolve Query vs Query comparison");
        assert!(
            matches!(result.resolved_query, ResolvedNode::NestNestMatch { .. }),
            "Expected NestNestMatch, got: {:?}",
            result.resolved_query
        );
    }

    #[test]
    fn test_resolve_nest_depth1_produces_nest_variant() {
        let query = "parentdir: &: count()";
        let result = Resolver::new_nowarn(query, &TagRegistry::with_standard())
            .expect("Should resolve query");
        match result.resolved_query {
            ResolvedNode::Nest { keys, nvalue, .. } => {
                assert_eq!(keys.len(), 1);
                assert!(nvalue.is_some());
            }
            _ => {
                panic!("Expected Nest variant, got {:?}", result.resolved_query)
            }
        }
    }

    #[test]
    fn test_resolve_projection_produces_nest_variant() {
        let query = "extension:";
        let result = Resolver::new_nowarn(query, &TagRegistry::with_standard())
            .expect("Should resolve query");
        match result.resolved_query {
            ResolvedNode::And(ref nodes) => {
                let has_nest = nodes.iter().any(|n| {
                    matches!(n, ResolvedNode::Nest { nvalue: None, .. })
                });
                assert!(has_nest, "Expected Nest variant with nvalue: None in And node. Got: {:?}", nodes);
            }
            ResolvedNode::Nest { nvalue, .. } => {
                assert!(nvalue.is_none());
            }
            _ => panic!(
                "Expected Nest variant (or And containing Nest), got {:?}",
                result.resolved_query
            ),
        }
    }

    // --- 文字列型の順序演算子 × 部分 glob のエラー化 ---

    #[test]
    fn test_order_op_partial_glob_context_b_direct_tag_is_error() {
        let reg = TagRegistry::with_standard();
        let result = Resolver::new_nowarn("name: :> *.rs", &reg);
        assert!(result.is_err(), "expected error");
    }

    #[test]
    fn test_order_op_full_match_glob_context_b_is_not_error() {
        let reg = TagRegistry::with_standard();
        let result = Resolver::new_nowarn("name: :> *", &reg);
        assert!(result.is_ok(), "expected ok, got {}", result.err().unwrap());
    }

    #[test]
    fn test_order_op_partial_glob_eq_ne_context_b_is_not_error() {
        let reg = TagRegistry::with_standard();
        assert!(Resolver::new_nowarn("name:*.rs", &reg).is_ok());
        assert!(Resolver::new_nowarn("name: :^ *.rs", &reg).is_ok());
    }

    #[test]
    fn test_order_op_partial_glob_context_c_aggregation_is_error() {
        let reg = TagRegistry::with_standard();
        let result = Resolver::new_nowarn("max(name:) > *.rs", &reg);
        assert!(result.is_err(), "expected error");
    }

    #[test]
    fn test_nest_match_preserves_rightmost_key() {
        let resolved = resolve("extension: &: size: :> 50KB");
        let nest_match = match resolved {
            ResolvedNode::NestMatch { .. } => resolved,
            ResolvedNode::And(nodes) => nodes
                .into_iter()
                .find(|n| matches!(n, ResolvedNode::NestMatch { .. }))
                .expect("expected NestMatch in And"),
            other => panic!("expected NestMatch, got: {:?}", other),
        };
        match nest_match {
            ResolvedNode::NestMatch { keys, nvalue, .. } => {
                assert_eq!(keys.len(), 2);
                assert!(matches!(
                    nvalue,
                    ResolvedOperand::TagRef {
                        tag_type: TagType::Base(SType::Size),
                        ..
                    }
                ));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_nest_datetime_match_preserves_rightmost_key() {
        let resolved = resolve(r#"extension: &: mtime: :> "2025-01-01""#);
        let nest_match = match resolved {
            ResolvedNode::NestMatch { .. } => resolved,
            ResolvedNode::And(nodes) => nodes
                .into_iter()
                .find(|n| matches!(n, ResolvedNode::NestMatch { .. }))
                .expect("expected NestMatch in And"),
            other => panic!("expected NestMatch, got: {:?}", other),
        };
        match nest_match {
            ResolvedNode::NestMatch {
                keys,
                nvalue,
                rhs: NvalueRhs::DateTime(_),
                ..
            } => {
                assert_eq!(keys.len(), 2);
                assert!(matches!(
                    nvalue,
                    ResolvedOperand::TagRef {
                        tag_type: TagType::Base(SType::Mtime),
                        ..
                    }
                ));
            }
            other => panic!("expected DateTime NestMatch, got: {:?}", other),
        }
    }

    #[test]
    fn test_label_comparison_with_parenthesized_and_projection() {
        let resolved = resolve("(extension:rs & size:) :> 50KB");
        match resolved {
            ResolvedNode::And(nodes) => {
                let found = nodes.iter().find(|n| {
                    matches!(
                        n,
                        ResolvedNode::Match {
                            tag_type: TagType::Base(SType::Size),
                            ..
                        }
                    )
                });
                assert!(found.is_some());
            }
            other => panic!("expected And, got: {:?}", other),
        }
    }

    #[test]
    fn test_resolve_single_match_parenthesized_and_projection_direct() {
        let lens = Lens::base_standard();
        let query_node = QueryNode::And(vec![
            QueryNode::TypedTag(TypedTag::new("extension", "rs")),
            QueryNode::Nest(NestNode {
                left: None,
                right: Operand::TypeRef(TagType::Base(SType::Size)),
            }),
        ]);
        let resolved = resolve_single_match(
            &lens,
            Operand::Query(Box::new(query_node)),
            ComparisonOp::Label(crate::query::ast::BasicOp::Gt),
            Operand::Literal(Label::from(51200)),
        )
        .unwrap();
        match resolved {
            ResolvedNode::And(nodes) => {
                assert!(nodes.iter().any(|n| matches!(
                    n,
                    ResolvedNode::Match {
                        tag_type: TagType::Base(SType::Size),
                        ..
                    }
                )));
            }
            other => panic!("expected And, got: {:?}", other),
        }
    }
}

#[cfg(test)]
mod tests_integration {
    use super::*;
    use crate::tag::TagRegistry;

    #[test]
    fn test_resolver_new_applies_optimization() {
        let resolver = Resolver::new_nowarn(
            "project:a | project:b",
            &TagRegistry::with_standard(),
        )
        .unwrap();

        assert!(
            matches!(resolver.resolved_query, ResolvedNode::MatchIn { .. }),
            "Resolved query should be optimized (collapsed). Got: {:?}",
            resolver.resolved_query
        );
    }

    fn find_nest(node: &ResolvedNode) -> Option<&ResolvedNode> {
        match node {
            ResolvedNode::And(nodes) => nodes
                .iter()
                .find(|n| matches!(n, ResolvedNode::Nest { .. })),
            n @ ResolvedNode::Nest { .. } => Some(n),
            _ => None,
        }
    }

    #[test]
    fn test_resolve_nest_depth2_produces_nest_with_two_keys() {
        let query = "parentdir: &: filename:";
        let resolver =
            Resolver::new_nowarn(query, &TagRegistry::with_standard()).unwrap();
        assert!(
            matches!(
                find_nest(&resolver.resolved_query),
                Some(ResolvedNode::Nest { keys, .. }) if keys.len() == 2
            ),
            "Depth 2 nest should resolve to Nest with 2 keys, got: {:?}",
            resolver.resolved_query
        );
    }

    #[test]
    fn test_resolve_nest_left_is_nest() {
        let query = "(parentdir: &: filename:) &: extension:";
        let resolver =
            Resolver::new_nowarn(query, &TagRegistry::with_standard()).unwrap();
        assert!(
            matches!(
                find_nest(&resolver.resolved_query),
                Some(ResolvedNode::Nest { keys, .. }) if keys.len() >= 2
            ),
            "Left-is-Nest should produce Nest with 2+ keys, got: {:?}",
            resolver.resolved_query
        );
    }

    #[test]
    fn test_mixed_key_arithmetic_returns_deeper_nest() {
        let query = "(parentdir: &: count()) + (extension: &: count())";
        let resolver =
            Resolver::new_nowarn(query, &TagRegistry::with_standard()).unwrap();
        // extension: expands to And([is_dir:false, Nest(extension)]), so the result
        // may be And([filter, Nest { keys: [parentdir, extension], ... }]).
        // Find the Nest node inside And if necessary.
        let inner_nest = match &resolver.resolved_query {
            crate::query::ResolvedNode::And(nodes) => nodes
                .iter()
                .find(|n| matches!(n, crate::query::ResolvedNode::Nest { .. })),
            n @ crate::query::ResolvedNode::Nest { .. } => Some(n),
            _ => None,
        };
        assert!(
            matches!(inner_nest, Some(crate::query::ResolvedNode::Nest { keys, .. }) if keys.len() >= 2),
            "Mixed-key arithmetic should produce a deeper Nest with >=2 keys, got: {:?}",
            resolver.resolved_query
        );
    }

    // ── LabelSetOp (Phase 2) ─────────────────────────────────────────────────

    // ── LabelSetOp メソッド挙動 ───────────────────────────────────────────────

    fn make_nest(tag: &str) -> ResolvedNode {
        make_nest_with_keys(tag, 1)
    }

    fn make_nest_with_keys(root_tag: &str, key_count: usize) -> ResolvedNode {
        use crate::query::lens_schema::StorageMapping;
        let make_key = |t: &str| ResolvedOperand::TagRef {
            tag_type: crate::types::TagType::from(t),
            storage: StorageMapping::Basic {
                column: crate::db::Col::LabelStr,
                tag_type: t.to_string(),
            },
            bitical_type: crate::db::BiticalType::String,
        };
        let keys = (0..key_count)
            .map(|i| {
                if i == 0 {
                    make_key(root_tag)
                } else {
                    make_key(&format!("key{}", i))
                }
            })
            .collect();
        ResolvedNode::Nest {
            keys,
            nvalue: None,
            context: None,
        }
    }

    #[test]
    fn test_label_set_op_is_projection_recursive() {
        let node = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Intersect,
            operands: vec![make_nest("cat"), make_nest("flavor")],
        };
        assert!(
            node.is_projection_recursive(),
            "LabelSetOp should be projection_recursive"
        );
    }

    #[test]
    fn test_label_set_op_get_projection_returns_first_operand_for_intersect() {
        // Intersect: 常に先頭オペランドの投影型を返す (仕様: & 結果は必ず Projection)
        // 異なるルートタグ (1-key×2)
        let node_diff_root = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Intersect,
            operands: vec![make_nest("cat"), make_nest("flavor")],
        };
        assert!(
            node_diff_root.get_projection().is_some(),
            "LabelSetOp{{Intersect}} with different root tags should return Some"
        );
        // 同一ルートタグ (1-key×2: name: & name: 相当)
        let node_same_1key = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Intersect,
            operands: vec![make_nest("tagA"), make_nest("tagA")],
        };
        assert!(
            node_same_1key.get_projection().is_some(),
            "LabelSetOp{{Intersect}} same root 1-key should return Some"
        );
        // 同一ルートタグ (2-key×2)
        let node_same_2key = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Intersect,
            operands: vec![
                make_nest_with_keys("tagA", 2),
                make_nest_with_keys("tagA", 2),
            ],
        };
        assert!(
            node_same_2key.get_projection().is_some(),
            "LabelSetOp{{Intersect}} same root 2-key should return Some"
        );
        // 同一ルートタグ (2-key + 3-key)
        let node_deep = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Intersect,
            operands: vec![
                make_nest_with_keys("tagA", 2),
                make_nest_with_keys("tagA", 3),
            ],
        };
        assert!(
            node_deep.get_projection().is_some(),
            "LabelSetOp{{Intersect}} 2+3 key should return Some"
        );
    }

    #[test]
    fn test_label_set_op_union_get_projection() {
        // Lv.2 | Lv.2 (異なるキー) → Lv.2 混合 Projection → Some
        let lv2_union = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Union,
            operands: vec![make_nest("cat"), make_nest("flavor")],
        };
        assert!(
            lv2_union.get_projection().is_some(),
            "Lv.2 | Lv.2 (different keys): should return Some (mixed Projection)"
        );

        // Lv.3 | Lv.3 (異なるキー、共通プレフィックスなし) → Lv.1 フラット → None
        let lv3_union = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Union,
            operands: vec![
                make_nest_with_keys("cat", 2),
                make_nest_with_keys("shape", 2),
            ],
        };
        assert!(
            lv3_union.get_projection().is_none(),
            "Lv.3 | Lv.3 (different keys, no common prefix): should return None (flat)"
        );
    }

    fn make_definition_ref(value_type: &str, value_str: &str) -> ResolvedNode {
        use crate::query::lens_schema::StorageMapping;
        use crate::types::TypedTag;
        let value = TypedTag::new(
            crate::types::TagType::from(value_type),
            crate::types::Bitical::String(value_str.to_string()),
        );
        let tag_type = value.tag_type();
        ResolvedNode::DefinitionRef {
            def: ResolvedDefinition::for_tag(
                ItemKind::Tag,
                value,
                Vec::new(),
                Vec::new(),
                0,
            ),
            operand: ResolvedOperand::TagRef {
                tag_type,
                storage: StorageMapping::Basic {
                    column: crate::db::Col::LabelStr,
                    tag_type: value_type.to_string(),
                },
                bitical_type: crate::db::BiticalType::String,
            },
        }
    }

    #[test]
    fn test_definition_ref_is_not_a_projection() {
        // 単独 DefinitionRef は projection ではない。get_projection は投影型を問う関数なので None。
        let node = make_definition_ref("project", "A");
        assert_eq!(node.get_projection(), None);
    }

    #[test]
    fn test_definition_ref_yields_to_real_projection_in_and() {
        // `tag:"project:A" & rank:` 相当: And([DefinitionRef, Nest{rank}])。
        // DefinitionRef は projection ではないので、複合の投影型は rank 側になるべき
        // （現状は DefinitionRef が Some を返し find_map に拾われて壊れる）。
        let node = ResolvedNode::And(vec![
            make_definition_ref("project", "A"),
            make_nest("rank"),
        ]);
        assert_eq!(
            node.get_projection(),
            Some(crate::types::TagType::from("rank")),
            "DefinitionRef must yield the projection type to the real `rank:` projection"
        );
    }

    #[test]
    fn test_label_set_op_inject_context_propagates_to_all_operands() {
        use crate::query::lens_schema::StorageMapping;

        let filter = ResolvedNode::Match {
            tag_type: crate::types::TagType::from("path"),
            storage: StorageMapping::Basic {
                column: crate::db::Col::LabelStr,
                tag_type: "path".to_string(),
            },
            bitical_type: crate::db::BiticalType::String,
            op: crate::query::ast::ComparisonOp::Label(
                crate::query::ast::BasicOp::Eq,
            ),
            label: crate::types::Label::other(crate::types::Bitical::String(
                "/foo/*".to_string(),
            )),
        };

        let mut node = ResolvedNode::LabelSetOp {
            op: LabelSetOpKind::Intersect,
            operands: vec![make_nest("cat"), make_nest("flavor")],
        };
        node.inject_context(filter);

        let ResolvedNode::LabelSetOp { operands, .. } = &node else {
            panic!("Expected LabelSetOp");
        };
        for (i, op) in operands.iter().enumerate() {
            assert!(
                matches!(op, ResolvedNode::Nest { context: Some(_), .. }),
                "operand[{}] should have context after inject_context, got: {:?}", i, op
            );
        }
    }

    // ── ヘルパー ──────────────────────────────────────────────────────────────

    /// Nest の最初のキーのタグ型文字列を取得する
    fn first_key_tag(node: &ResolvedNode) -> Option<String> {
        if let ResolvedNode::Nest { keys, .. } = node {
            if let Some(ResolvedOperand::TagRef { tag_type, .. }) = keys.first()
            {
                return Some(tag_type.to_string());
            }
        }
        None
    }

    // ── LabelSetOp ────────────────────────────────────────────────────────────

    #[test]
    fn test_and_two_projections_produces_label_set_op_intersect() {
        // And([Proj(cat), Proj(flavor)]) → LabelSetOp { Intersect, [Nest{cat}, Nest{flavor}] }
        let resolver = Resolver::new_nowarn(
            "cat: & flavor:",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        let ResolvedNode::LabelSetOp { op, operands } =
            &resolver.resolved_query
        else {
            panic!("Expected LabelSetOp, got: {:?}", resolver.resolved_query);
        };
        assert_eq!(*op, LabelSetOpKind::Intersect);
        assert_eq!(operands.len(), 2);
        // 各オペランドが単一キーの Nest であることを確認
        let tags: Vec<_> = operands.iter().filter_map(first_key_tag).collect();
        assert!(
            tags.contains(&"cat".to_string()),
            "operands: {:?}",
            operands
        );
        assert!(
            tags.contains(&"flavor".to_string()),
            "operands: {:?}",
            operands
        );
        assert!(resolver.is_label_set_op());
    }

    #[test]
    fn test_and_proj_nest_produces_label_set_op_intersect() {
        // And([Proj(tagA), Nest{tagA,tagB}]) → LabelSetOp { Intersect, 2 operands }
        let resolver = Resolver::new_nowarn(
            "tagA: & (tagA: &: tagB:)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        let ResolvedNode::LabelSetOp { op, operands } =
            &resolver.resolved_query
        else {
            panic!("Expected LabelSetOp, got: {:?}", resolver.resolved_query);
        };
        assert_eq!(*op, LabelSetOpKind::Intersect);
        assert_eq!(operands.len(), 2);
        // 2番目のオペランドは 2 キー Nest（tagA &: tagB）
        let second = &operands[1];
        assert!(
            matches!(second, ResolvedNode::Nest { keys, .. } if keys.len() == 2),
            "second operand should be 2-key Nest, got: {:?}",
            second
        );
    }

    #[test]
    fn test_and_nest_nest_produces_label_set_op_intersect() {
        // And([Nest{tagA,tagB}, Nest{tagA,tagC}]) → LabelSetOp { Intersect, 2 operands }
        let resolver = Resolver::new_nowarn(
            "(tagA: &: tagB:) & (tagA: &: tagC:)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        let ResolvedNode::LabelSetOp { op, operands } =
            &resolver.resolved_query
        else {
            panic!("Expected LabelSetOp, got: {:?}", resolver.resolved_query);
        };
        assert_eq!(*op, LabelSetOpKind::Intersect);
        assert_eq!(operands.len(), 2);
        // 両オペランドとも 2 キー Nest
        for (i, op_node) in operands.iter().enumerate() {
            assert!(
                matches!(op_node, ResolvedNode::Nest { keys, .. } if keys.len() == 2),
                "operand[{}] should be 2-key Nest, got: {:?}",
                i,
                op_node
            );
        }
    }

    #[test]
    fn test_and_proj_proj_with_filter_context_injected() {
        // (cat: & flavor:) & path:foo/* — フィルタが各オペランドのコンテキストに注入される
        let resolver = Resolver::new_nowarn(
            "cat: & flavor: & path:foo/*",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        let ResolvedNode::LabelSetOp { op, operands } =
            &resolver.resolved_query
        else {
            panic!("Expected LabelSetOp, got: {:?}", resolver.resolved_query);
        };
        assert_eq!(*op, LabelSetOpKind::Intersect);
        assert_eq!(operands.len(), 2);
        // 各オペランドにパスフィルタが context として注入されていることを確認
        for (i, op_node) in operands.iter().enumerate() {
            assert!(
                matches!(
                    op_node,
                    ResolvedNode::Nest {
                        context: Some(_),
                        ..
                    }
                ),
                "operand[{}] should have context injected, got: {:?}",
                i,
                op_node
            );
        }
    }

    #[test]
    fn test_and_expanded_proj_and_proj_produces_label_set_op() {
        // extension: は And([is_dir:false, Nest{ext}]) に展開される。
        // extension: & size: → And([And([is_dir:false, Nest{ext}]), Nest{size}])
        // as_label_set_op_operand() で And ラッパーを透過して LabelSetOp になるべき。
        let resolver = Resolver::new_nowarn(
            "extension: & size:",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert!(
            matches!(
                &resolver.resolved_query,
                ResolvedNode::LabelSetOp {
                    op: LabelSetOpKind::Intersect,
                    ..
                }
            ),
            "extension: & size: should resolve to LabelSetOp{{Intersect}}, got: {:?}",
            resolver.resolved_query
        );
        assert!(resolver.is_label_set_op());
    }

    #[test]
    fn test_and_nest2_nest3_produces_label_set_op_intersect() {
        // Nest{2keys} & Nest{3keys} → LabelSetOp { Intersect, 2 operands }
        // (tagA: &: tagB:) & (tagA: &: tagC: &: tagD:)
        let resolver = Resolver::new_nowarn(
            "(tagA: &: tagB:) & (tagA: &: tagC: &: tagD:)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        let ResolvedNode::LabelSetOp { op, operands } =
            &resolver.resolved_query
        else {
            panic!("Expected LabelSetOp, got: {:?}", resolver.resolved_query);
        };
        assert_eq!(*op, LabelSetOpKind::Intersect);
        assert_eq!(operands.len(), 2);
        // 第1オペランド: 2キー Nest
        assert!(
            matches!(&operands[0], ResolvedNode::Nest { keys, .. } if keys.len() == 2),
            "first operand should be 2-key Nest, got: {:?}",
            operands[0]
        );
        // 第2オペランド: 3キー Nest
        assert!(
            matches!(&operands[1], ResolvedNode::Nest { keys, .. } if keys.len() == 3),
            "second operand should be 3-key Nest, got: {:?}",
            operands[1]
        );
    }

    #[test]
    fn test_and_proj_typedtag_does_not_produce_label_set_op() {
        // Proj & TypedTag → LabelSetOp にはならず Nest にコンテキスト注入される
        // 単一 Projection の場合は And ラッパーが剥がれ Nest{ctx:TypedTag} として返る
        let resolver = Resolver::new_nowarn(
            "cat: & animal:dog",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert!(
            !resolver.is_label_set_op(),
            "cat: & animal:dog should NOT be LabelSetOp, got: {:?}",
            resolver.resolved_query
        );
        // Nest に TypedTag フィルタが context として注入されていることを確認
        let has_context = match &resolver.resolved_query {
            ResolvedNode::Nest {
                context: Some(_), ..
            } => true,
            ResolvedNode::And(nodes) => nodes.iter().any(|n| {
                matches!(
                    n,
                    ResolvedNode::Nest {
                        context: Some(_),
                        ..
                    }
                )
            }),
            _ => false,
        };
        assert!(
            has_context,
            "cat: should have context injected, got: {:?}",
            resolver.resolved_query
        );
    }
}

#[cfg(test)]
mod tests_walk_fold {
    use super::*;
    use crate::query::ast::ArithmeticOp;
    use crate::tag::TagRegistry;
    use crate::types::{Bitical, Label, SType};

    fn leaf(name: &str) -> ResolvedNode {
        ResolvedNode::ColumnMatch {
            tag: SType::Name,
            label: Label::other(Bitical::String(name.to_string())),
        }
    }

    fn lit(n: i64) -> ResolvedOperand {
        ResolvedOperand::Literal(Label::from(n))
    }

    fn calc(left: ResolvedOperand, right: ResolvedOperand) -> ResolvedOperand {
        ResolvedOperand::Calculation(Box::new(ResolvedCalculationNode {
            left,
            op: ArithmeticOp::Add,
            right,
        }))
    }

    // ── ResolvedNode::walk ────────────────────────────────────────────────

    #[test]
    fn test_node_walk_leaf() {
        let n = leaf("a");
        let got = n.walk();
        assert_eq!(got.len(), 1);
        assert!(std::ptr::eq(got[0], &n));
    }

    #[test]
    fn test_node_walk_and() {
        let a = leaf("a");
        let b = leaf("b");
        let root = ResolvedNode::And(vec![a, b]);
        // 前順: root, child0, child1
        let got = root.walk();
        assert_eq!(got.len(), 3);
        assert!(matches!(got[0], ResolvedNode::And(_)));
        assert!(matches!(got[1], ResolvedNode::ColumnMatch { .. }));
        assert!(matches!(got[2], ResolvedNode::ColumnMatch { .. }));
    }

    #[test]
    fn test_node_walk_nested() {
        // And([Or([a, b]), c])  → And + Or + a + b + c = 5 nodes
        let inner = ResolvedNode::Or(vec![leaf("a"), leaf("b")]);
        let root = ResolvedNode::And(vec![inner, leaf("c")]);
        assert_eq!(root.walk().len(), 5);
    }

    // ── ResolvedNode::fold ────────────────────────────────────────────────

    #[test]
    fn test_node_fold_count() {
        // And([a, Or([b, c])]) = 5 nodes
        let root = ResolvedNode::And(vec![
            leaf("a"),
            ResolvedNode::Or(vec![leaf("b"), leaf("c")]),
        ]);
        let count = root.fold(&|_node, child_counts: Vec<usize>| {
            1 + child_counts.into_iter().sum::<usize>()
        });
        assert_eq!(count, 5);
    }

    #[test]
    fn test_node_fold_depth() {
        let root = ResolvedNode::And(vec![
            leaf("a"),
            ResolvedNode::Or(vec![leaf("b"), leaf("c")]),
        ]);
        // depth = max child depth + 1
        let depth = root.fold(&|_node, child_depths: Vec<usize>| {
            1 + child_depths.into_iter().max().unwrap_or(0)
        });
        // And depth=3: Or depth=2: leaves depth=1
        assert_eq!(depth, 3);
    }

    #[test]
    fn test_node_fold_postorder() {
        // fold は後順（子が先に処理される）ことを確認
        use std::cell::RefCell;
        let order: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let root = ResolvedNode::And(vec![leaf("a"), leaf("b")]);
        root.fold(&|node, _: Vec<()>| match node {
            ResolvedNode::And(_) => order.borrow_mut().push("And".to_string()),
            ResolvedNode::ColumnMatch { label, .. } => {
                order.borrow_mut().push(label.as_str().to_string())
            }
            _ => {}
        });
        // 後順なので "a", "b", "And" の順
        assert_eq!(*order.borrow(), vec!["a", "b", "And"]);
    }

    // ── ResolvedOperand::walk ─────────────────────────────────────────────

    #[test]
    fn test_operand_walk_leaf() {
        let op = lit(1);
        let got = op.walk();
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn test_operand_walk_calc() {
        // (1 + 2)  → 3 nodes
        let op = calc(lit(1), lit(2));
        assert_eq!(op.walk().len(), 3);
    }

    #[test]
    fn test_operand_walk_nested_calc() {
        // ((1 + 2) + 3)  → 5 nodes
        let op = calc(calc(lit(1), lit(2)), lit(3));
        assert_eq!(op.walk().len(), 5);
    }

    // ── ResolvedOperand::fold ─────────────────────────────────────────────

    #[test]
    fn test_operand_fold_sum_literals() {
        // fold で Literal の合計を計算
        let op = calc(calc(lit(1), lit(2)), lit(3));
        let sum = op.fold(&|node, child_sums: Vec<i64>| match node {
            ResolvedOperand::Literal(label) => label.as_i64(),
            _ => child_sums.into_iter().sum(),
        });
        assert_eq!(sum, 6);
    }

    #[test]
    fn test_operand_fold_count_leaves() {
        let op = calc(calc(lit(1), lit(2)), lit(3));
        let count = op.fold(&|node, child_counts: Vec<usize>| match node {
            ResolvedOperand::Calculation(_) => child_counts.into_iter().sum(),
            _ => 1,
        });
        assert_eq!(count, 3);
    }

    #[test]
    fn test_operand_fold_postorder() {
        use std::cell::RefCell;
        let order: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let op = calc(lit(1), lit(2));
        op.fold(&|node, _: Vec<()>| match node {
            ResolvedOperand::Literal(label) => {
                order.borrow_mut().push(label.as_i64().to_string())
            }
            ResolvedOperand::Calculation(_) => {
                order.borrow_mut().push("calc".to_string())
            }
            _ => {}
        });
        assert_eq!(*order.borrow(), vec!["1", "2", "calc"]);
    }

    // ─── get_scalar_result_label_type ───────────────────────────────────────

    #[test]
    fn test_get_scalar_result_label_type_size() {
        use crate::types::{SType, TagType};
        let r =
            Resolver::new_nowarn("sum(size:)", &TagRegistry::with_standard())
                .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            Some(TagType::Base(SType::Size)),
            "sum(size:) should yield Some(Size)"
        );
        let r =
            Resolver::new_nowarn("avg(size:)", &TagRegistry::with_standard())
                .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            Some(TagType::Base(SType::Size)),
            "avg(size:) should yield Some(Size)"
        );
        let r =
            Resolver::new_nowarn("min(size:)", &TagRegistry::with_standard())
                .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            Some(TagType::Base(SType::Size)),
            "min(size:) should yield Some(Size)"
        );
    }

    #[test]
    fn test_get_scalar_result_label_type_mtime() {
        use crate::types::{SType, TagType};
        let r =
            Resolver::new_nowarn("max(mtime:)", &TagRegistry::with_standard())
                .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            Some(TagType::Base(SType::Mtime)),
            "max(mtime:) should yield Some(Mtime)"
        );
    }

    #[test]
    fn test_get_scalar_result_label_type_count_is_none() {
        let r = Resolver::new_nowarn(
            "count(extension:rs)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            None,
            "count() should yield None (no type propagation)"
        );
        let r = Resolver::new_nowarn("count()", &TagRegistry::with_standard())
            .unwrap();
        assert_eq!(r.get_scalar_result_label_type(), None);
    }

    #[test]
    fn test_get_scalar_result_label_type_mixed_is_none() {
        // sum(size: + mtime:) — two different tag types → None
        // Note: arithmetic inside sum() does not require extra parens
        let r = Resolver::new_nowarn(
            "sum(size: + mtime:)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            None,
            "sum(size: + mtime:) should yield None (2 types)"
        );
    }

    #[test]
    fn test_get_scalar_result_label_type_calc_with_literal() {
        use crate::types::{SType, TagType};
        // sum(size: - 1000) — Calculation(TagRef{size}, Literal) → size only
        let r = Resolver::new_nowarn(
            "sum(size: - 1000)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            Some(TagType::Base(SType::Size)),
            "sum(size: - 1000) should yield Some(Size)"
        );
    }

    #[test]
    fn test_get_scalar_result_label_type_outer_calc() {
        use crate::types::{SType, TagType};
        // sum(size:) + count() — Calculation of Agg{size} + Agg{Count} → size only
        let r = Resolver::new_nowarn(
            "sum(size:) + count()",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            Some(TagType::Base(SType::Size)),
            "sum(size:) + count() should yield Some(Size)"
        );
        // sum(size:) + sum(mtime:) → None (2 types)
        let r = Resolver::new_nowarn(
            "sum(size:) + sum(mtime:)",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(
            r.get_scalar_result_label_type(),
            None,
            "sum(size:) + sum(mtime:) should yield None"
        );
    }

    #[test]
    fn test_get_single_direct_projection_with_extension() {
        let r =
            Resolver::new_nowarn("extension:", &TagRegistry::with_standard())
                .unwrap();
        assert_eq!(
            r.get_single_direct_projection(),
            Some("extension".to_string())
        );

        let r2 = Resolver::new_nowarn(
            "extension: & mtime:>2020-01-01",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(r2.get_single_direct_projection(), None);
    }

    #[test]
    fn test_get_single_direct_projection_with_stem() {
        let r = Resolver::new_nowarn("stem:", &TagRegistry::with_standard())
            .unwrap();
        assert_eq!(r.get_single_direct_projection(), Some("stem".to_string()));

        let r2 = Resolver::new_nowarn(
            "stem: & mtime:>2020-01-01",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        assert_eq!(r2.get_single_direct_projection(), None);
    }

    #[test]
    fn test_get_single_direct_projection_same_type_prefix_glob_when_short() {
        let reg = TagRegistry::with_standard();
        let r = Resolver::new_nowarn("extension:r* & extension:", &reg)
            .unwrap()
            .with_short(true);
        assert_eq!(r.get_single_direct_projection(), None);

        let r_name = Resolver::new_nowarn("name:a* & name:", &reg)
            .unwrap()
            .with_short(true);
        assert_eq!(r_name.get_single_direct_projection(), None);

        let r_off =
            Resolver::new_nowarn("extension:r* & extension:", &reg).unwrap();
        assert_eq!(r_off.get_single_direct_projection(), None);

        let r_mtime =
            Resolver::new_nowarn("extension: & mtime:>2020-01-01", &reg)
                .unwrap()
                .with_short(true);
        assert_eq!(r_mtime.get_single_direct_projection(), None);
    }

    #[test]
    fn test_resolver_itemdata_uses_itemfile_variants() {
        let reg = TagRegistry::with_standard();

        let r_match = Resolver::new_nowarn("itemdata:*", &reg).unwrap();
        assert!(r_match.uses_external_storage());
        assert!(matches!(
            r_match.resolved_query,
            ResolvedNode::ItemfileMatch { .. }
        ));

        let r_eq_empty =
            Resolver::new_nowarn(r#"itemdata: := """#, &reg).unwrap();
        assert!(r_eq_empty.uses_external_storage());
        assert!(matches!(
            r_eq_empty.resolved_query,
            ResolvedNode::ItemfileMatch { .. }
        ));

        let r_rev_empty =
            Resolver::new_nowarn(r#""" := itemdata:"#, &reg).unwrap();
        assert!(r_rev_empty.uses_external_storage());
        assert!(matches!(
            r_rev_empty.resolved_query,
            ResolvedNode::ItemfileMatch { .. }
        ));

        let r_proj = Resolver::new_nowarn("itemdata:", &reg).unwrap();
        assert!(r_proj.uses_external_storage());
        assert!(!r_proj.returns_items());
        assert!(matches!(
            r_proj.resolved_query,
            ResolvedNode::ItemfileProjection { .. }
        ));

        let r_and =
            Resolver::new_nowarn("project:S3 & itemdata:", &reg).unwrap();
        assert!(r_and.uses_external_storage());
        assert!(!r_and.returns_items());
        assert!(matches!(
            r_and.resolved_query,
            ResolvedNode::And(ref xs)
                if xs.iter().any(|n| {
                    matches!(n, ResolvedNode::ItemfileProjection { .. })
                })
        ));
    }

    #[test]
    fn test_resolver_allows_itemdata_set_ops_and_single_projections() {
        let reg = TagRegistry::with_standard();
        for q in [
            "itemdata: | project:",
            "itemdata: & project:",
            "itemdata: -: project:",
            "itemdata: & itemfile:",
            "project: & itemdata:*TODO*",
            "project: - itemdata:*TODO*",
        ] {
            let r = Resolver::new_nowarn(q, &reg)
                .unwrap_or_else(|e| panic!("expected ok for {q}: {e}"));
            assert!(r.uses_external_storage(), "{q}");
            assert!(!r.returns_items(), "expected projection for {q}");
        }
        for q in ["project:alpha | itemdata:", "itemdata:*TODO* | project:"] {
            let r = Resolver::new_nowarn(q, &reg)
                .unwrap_or_else(|e| panic!("expected ok for {q}: {e}"));
            assert!(r.uses_external_storage(), "{q}");
            assert!(r.returns_items(), "expected flat list for {q}");
        }
    }

    #[test]
    fn test_parenthesized_itemdata_projection_comparison_preserves_context() {
        let reg = TagRegistry::with_standard();
        let r =
            Resolver::new_nowarn(r#"(project:A & itemdata:) := "hello""#, &reg)
                .unwrap();
        assert!(r.uses_external_storage());
        assert!(r.returns_items());
        assert!(matches!(
            r.resolved_query,
            ResolvedNode::And(ref xs)
                if xs.iter().any(|n| matches!(n, ResolvedNode::Match { .. }))
                    && xs.iter().any(|n| {
                        matches!(n, ResolvedNode::ItemfileMatch { .. })
                    })
        ));
    }

    #[test]
    fn test_itemdata_projection_order_itemdata_unsupported_and_random_ok() {
        let reg = TagRegistry::with_standard();
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let order_itemdata = [Order::Type {
            tag_type: TagType::Base(SType::Itemdata),
            desc: false,
        }];
        for q in ["itemdata:", "itemdata: | project:"] {
            let err = Resolver::new_nowarn(q, &reg)
                .unwrap()
                .with_order(&order_itemdata, None, &conn)
                .err()
                .expect("expected order error");
            assert!(
                err.to_string()
                    .contains("ordering by 'itemdata' is not supported"),
                "unexpected error for {q}: {err}"
            );
        }
        let r_rand = Resolver::new_nowarn("itemdata:", &reg)
            .unwrap()
            .with_order(&[Order::Random], Some(42), &conn)
            .unwrap();
        assert_eq!(r_rand.label_order().len(), 1);
        assert!(r_rand.label_order_types().is_empty());
    }

    #[test]
    fn test_resolver_itemdata_error_messages_match_behavior() {
        let reg = TagRegistry::with_standard();
        assert!(
            Resolver::new_nowarn("itemdata: | project:", &reg).is_ok(),
            "itemdata: with Projection should succeed"
        );
        for q in [
            "itemdata:*TODO* | (project: &: status:)",
            "itemdata: &: count()",
            "parentdir: &: itemdata:",
        ] {
            let err = Resolver::new_nowarn(q, &reg)
                .err()
                .expect("expected nest error")
                .to_string();
            assert!(
                err.contains(
                    "'itemdata:' cannot be combined with a Nest query"
                ),
                "unexpected error for {q}: {err}"
            );
            assert!(!err.contains("Projection or Nest"), "stale msg: {err}");
        }
        let lens = Lens::base_standard();
        let lg_err = resolve_query_node(
            &lens,
            QueryNode::base_nest(Operand::LabelGrouping {
                tag_type: TagType::Base(SType::Itemdata),
                pattern: "foo*".to_string(),
            }),
        )
        .err()
        .expect("expected label grouping error")
        .to_string();
        assert!(
            lg_err.contains("'itemdata:' cannot be used with label grouping"),
            "unexpected label grouping error: {lg_err}"
        );
    }

    #[test]
    fn test_resolver_rejects_unsupported_itemdata_usages() {
        let reg = TagRegistry::with_standard();
        for q in [
            "count(itemdata:*)",
            "itemdata:* & (parentdir: &: count())",
            "itemdata:* & (parentdir: &: extension:)",
            "itemdata: | (parentdir: &: extension:)",
            "parentdir: &: itemdata:",
            r#"(itemdata: + "x")"#,
            "itemdata: > size:",
        ] {
            assert!(
                Resolver::new_nowarn(q, &reg).is_err(),
                "expected error for unsupported query: {q}"
            );
        }
    }

    #[test]
    fn test_resolver_rejects_order_by_itemdata() {
        let reg = TagRegistry::with_standard();
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let order = [Order::Type {
            tag_type: TagType::Base(SType::Itemdata),
            desc: false,
        }];
        for q in ["itemdata:*", "extension:txt"] {
            let err = Resolver::new_nowarn(q, &reg)
                .unwrap()
                .with_order(&order, None, &conn)
                .err()
                .expect("expected order error");
            assert!(
                err.to_string()
                    .contains("ordering by 'itemdata' is not supported"),
                "unexpected error for {q}: {err}"
            );
        }
    }

    #[test]
    fn test_resolved_node_candidate_query_drops_external_diff_rhs() {
        let reg = TagRegistry::with_standard();
        let r =
            Resolver::new_nowarn(r#"project:A - itemdata:*x*"#, &reg).unwrap();
        let cand = r.resolved_query.candidate_query();
        assert!(!cand.uses_external_storage());
        assert!(matches!(cand, ResolvedNode::Match { .. }));

        let r2 = Resolver::new_nowarn("itemdata:*", &reg).unwrap();
        let cand2 = r2.resolved_query.candidate_query();
        assert!(!cand2.uses_external_storage());
        assert!(matches!(
            cand2,
            ResolvedNode::Match {
                tag_type: TagType::Base(SType::Itemfile),
                ..
            }
        ));
    }

    #[test]
    fn test_resolver_rejects_malformed_itemdata_glob() {
        let reg = TagRegistry::with_standard();
        assert!(Resolver::new_nowarn("itemdata:[abc", &reg).is_err());
    }

    #[test]
    fn test_column_match_on_itemdata_preserves_label() {
        let lens = Lens::base_standard();
        let node = resolve_query_node(
            &lens,
            QueryNode::ColumnMatch {
                tag: SType::Itemdata,
                label: Label::from("abc"),
            },
        )
        .unwrap();
        assert!(matches!(
            node,
            ResolvedNode::ItemfileMatch { label, .. }
                if label.as_str() == "abc"
        ));
    }

    #[test]
    fn test_resolver_with_external_read_and_candidate_resolver() {
        let reg = TagRegistry::with_standard();
        let r = Resolver::new_nowarn("itemdata:*x* - project:A", &reg)
            .unwrap()
            .with_external_read(true, false);
        assert!(r.itemfile_storage.strict_errors);
        assert!(!r.itemfile_storage.attach_tags);

        let r2 = r.with_external_read(false, true);
        assert!(!r2.itemfile_storage.strict_errors);
        assert!(r2.itemfile_storage.attach_tags);

        let cand = r2.candidate_resolver();
        assert!(!cand.uses_external_storage());
        assert!(!cand.itemfile_storage.strict_errors);
        assert!(cand.itemfile_storage.attach_tags);
    }
}
