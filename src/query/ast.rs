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

use crate::types::{
    DateTimeRange, ItemId, Label, Origin, Rank, SType, TagType, TypedTag,
};
use std::collections::HashSet;

// ========== Type Aliases ==========
/// 比較演算子とオペランドのペアのリスト（連鎖比較用）
pub type ComparisonChain = Vec<(ComparisonOp, Operand)>;

// ========== Enums & Structs ==========

/// 比較演算子の種類。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ComparisonOp {
    Scalar(BasicOp), // スカラー比較 (>)
    Label(BasicOp),  // ラベル比較 (:>)
}

/// 基本的な比較演算子。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum BasicOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

/// 算術演算子の種類。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ArithmeticOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// 算術集約演算子（Projection 必須）
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ArithmeticAggOp {
    Sum,
    Avg,
    Max,
    Min,
}

/// 集約ノード
#[derive(Debug, PartialEq, Clone)]
pub enum AggregationNode {
    /// 件数カウント: `count(query)` または `count(tag:)`
    Count(Box<QueryNode>),
    /// 算術集約: `sum(tag:)`, `avg(tag:)` など
    Arithmetic {
        op: ArithmeticAggOp,
        inner: Box<QueryNode>,
    },
}

/// 比較演算または算術演算のオペランド。
///
/// タグへの参照（TypeRef）またはリテラル値（Literal）のいずれか。
#[derive(Debug, PartialEq, Clone)]
pub enum Operand {
    Literal(Label),
    TypeRef(TagType),
    LabelGrouping {
        tag_type: TagType,
        pattern: String,
    },
    Calculation(Box<CalculationNode>),
    /// 集約演算結果 (sum(size:), count(*) など)
    Aggregation(Box<AggregationNode>),
    /// 括弧で囲まれた式 (集合演算を含む): `(is_dir:false & size:)`
    Query(Box<QueryNode>),
}

/// 算術演算ノード（加算、減算、乗算、除算）。
#[derive(Debug, PartialEq, Clone)]
pub struct CalculationNode {
    pub left: Operand,
    pub op: ArithmeticOp,
    pub right: Operand,
}

/// 比較演算ノード（`a == b`, `a < b < c` など）。
///
/// 最初のオペランドと、それに続く比較演算子とオペランドのチェーン。
#[derive(Debug, PartialEq, Clone)]
pub struct ComparisonNode {
    pub first: Operand,
    pub rest: ComparisonChain,
}

// ComparisonNode impl (expandメソッド) は functions.rs または mod.rs で扱うのが適切だが、
// ここではデータ構造に専念させ、ロジックは分離したい。
// しかし expand は QueryFunctionRegistry に依存するため、ast.rs には置けない（循環依存回避）。
// したがって、expand は struct impl から削除し、外部関数として定義するか、
// functions.rs に置く。

/// ネスト演算ノード (`Projection &: Projection` 等)
#[derive(Debug, PartialEq, Clone)]
pub struct NestNode {
    /// 左辺: ベースキーの場合は None、それ以外は Projection または Nest
    pub left: Option<Box<QueryNode>>,
    /// 右辺: Projection, Scalar, Comparison, Aggregation, Nest
    pub right: Operand,
}

/// 定義アイテムの候補（レジストリ登録済み型/タグ名 1件分）。
#[derive(Debug, PartialEq, Clone)]
pub struct Candidate {
    pub name: String,
    pub rank: Rank,
    pub id: ItemId,
}

/// 検索クエリの構造を表す抽象構文木（AST）ノード。
/// 論理演算（AND, OR, NOT）や検索語（単語、型付きタグ）を保持します。
#[derive(Debug, PartialEq, Clone)]
pub enum QueryNode {
    /// AND条件 (`A & B` または `A B`)。多分木構造。
    And(Vec<QueryNode>),
    /// OR条件 (`A | B`)。多分木構造。
    Or(Vec<QueryNode>),
    /// 二項差集合 (`A - B`)
    Difference(Box<QueryNode>, Box<QueryNode>),
    /// 比較演算
    Comparison(ComparisonNode),
    /// 連鎖比較 (`a < b < c`) のうち、Nest を比べるもの。
    /// 同じ group で全ての比較を満たす必要があるので、`And` とは区別する。
    ChainedComparison(Vec<QueryNode>),
    /// 汎用タグ検索 (TypedTag 型を使用)
    TypedTag(TypedTag),
    /// 物理カラムに対する検索 (rank, size, mtime, name, id 等)
    ColumnMatch { tag: SType, label: Label },
    /// 集約演算 (count(query), sum(size:) など)
    Aggregation(AggregationNode),
    /// ネスト演算 (`Projection &: Projection` 等)
    Nest(NestNode),
    /// ある id 区画に属する型定義アイテムの参照 (`origin:system`)。
    OriginRef(Origin),
    /// 日付の絞り込み（区間 or 周期的なスロット制約）。
    /// `first` は比較対象（TypeRef=直接タグ / Aggregation=集約 / Calculation=算術ラップ /
    /// Query(Nest)=Nest 内集約比較）。
    DateTimeRange {
        first: Operand,
        op: BasicOp,
        range: DateTimeRange,
    },
    /// 動的クエリ展開（Eval: `q([query])`）
    Eval(Box<QueryNode>),
}

impl QueryNode {
    /// ベースキー（左辺のない Nest）を構築します。
    pub fn base_nest(op: Operand) -> QueryNode {
        QueryNode::Nest(NestNode {
            left: None,
            right: op,
        })
    }

    /// 自身がベースキーであれば、その Operand を返します。
    pub fn as_base_projection(&self) -> Option<&Operand> {
        match self {
            QueryNode::Nest(n) if n.left.is_none() => Some(&n.right),
            _ => None,
        }
    }

    /// Nest の右辺として格納するため、自身を Operand に変換します。
    /// ベースキーはその Operand をそのまま返し、Aggregation は `Operand::Aggregation`
    /// に、それ以外は `Operand::Query` に包みます。
    pub fn into_operand(self) -> Operand {
        match self {
            QueryNode::Nest(n) if n.left.is_none() => n.right,
            QueryNode::Aggregation(agg) => Operand::Aggregation(Box::new(agg)),
            other => Operand::Query(Box::new(other)),
        }
    }

    /// このノードおよび子ノードに含まれるすべてのタグの型（`key`）を収集します。
    pub fn get_all_types(&self) -> Vec<String> {
        let mut types = HashSet::new();
        self.collect_types(&mut types);
        types.into_iter().collect()
    }

    /// このクエリで投影（Projection）されているタグ型の一覧を取得します。
    pub fn get_projections(&self) -> Vec<String> {
        let mut projections = HashSet::new();
        self.collect_projections(&mut projections);
        projections.into_iter().collect()
    }

    fn collect_types(&self, types: &mut HashSet<String>) {
        match self {
            QueryNode::And(nodes) | QueryNode::ChainedComparison(nodes) => {
                for node in nodes {
                    node.collect_types(types);
                }
            }
            QueryNode::Or(nodes) => {
                for node in nodes {
                    node.collect_types(types);
                }
            }
            QueryNode::Difference(l, r) => {
                l.collect_types(types);
                r.collect_types(types);
            }
            QueryNode::Comparison(cmp) => {
                cmp.collect_types(types);
            }
            QueryNode::ColumnMatch { tag, label } => {
                if *tag == SType::Type {
                    types.insert(label.as_str());
                } else {
                    types.insert(tag.to_string());
                }
            }
            QueryNode::TypedTag(tt) => {
                types.insert(tt.tag_type().as_str().to_string());
            }
            QueryNode::Aggregation(agg) => {
                agg.collect_types(types);
            }
            QueryNode::Nest(nest) => {
                if let Some(left) = &nest.left {
                    left.collect_types(types);
                }
                nest.right.collect_types(types);
            }
            QueryNode::OriginRef(_) => {
                types.insert(SType::Type.as_str().to_string());
            }
            QueryNode::DateTimeRange { first, .. } => {
                first.collect_types(types);
            }
            QueryNode::Eval(inner) => {
                inner.collect_types(types);
            }
        }
    }

    fn collect_projections(&self, projections: &mut HashSet<String>) {
        match self {
            QueryNode::And(nodes) | QueryNode::Or(nodes) => {
                for node in nodes {
                    node.collect_projections(projections);
                }
            }
            QueryNode::Difference(l, _) => {
                l.collect_projections(projections);
            }
            QueryNode::Aggregation(agg) => {
                agg.collect_projections(projections);
            }
            QueryNode::Nest(nest) => {
                if let Some(left) = &nest.left {
                    left.collect_projections(projections);
                }
                nest.right.collect_projections(projections);
            }
            QueryNode::Eval(inner) => {
                inner.collect_projections(projections);
            }
            _ => {}
        }
    }
}

impl ComparisonNode {
    fn collect_types(&self, types: &mut HashSet<String>) {
        self.first.collect_types(types);
        for (_, op) in &self.rest {
            op.collect_types(types);
        }
    }
}

impl AggregationNode {
    fn collect_types(&self, types: &mut HashSet<String>) {
        match self {
            AggregationNode::Count(node) => {
                node.collect_types(types);
            }
            AggregationNode::Arithmetic { inner, .. } => {
                inner.collect_types(types);
            }
        }
    }

    fn collect_projections(&self, projections: &mut HashSet<String>) {
        match self {
            AggregationNode::Count(node) => {
                node.collect_projections(projections);
            }
            AggregationNode::Arithmetic { inner, .. } => {
                inner.collect_projections(projections);
            }
        }
    }
}

impl Operand {
    fn collect_types(&self, types: &mut HashSet<String>) {
        match self {
            Operand::Literal(_) => {}
            Operand::TypeRef(tt) => {
                types.insert(tt.as_str().to_string());
            }
            Operand::LabelGrouping { tag_type, .. } => {
                types.insert(tag_type.as_str().to_string());
            }
            Operand::Calculation(calc) => {
                calc.left.collect_types(types);
                calc.right.collect_types(types);
            }
            Operand::Aggregation(agg) => {
                agg.collect_types(types);
            }
            Operand::Query(node) => {
                node.collect_types(types);
            }
        }
    }

    fn collect_projections(&self, projections: &mut HashSet<String>) {
        match self {
            Operand::Literal(_) => {}
            Operand::TypeRef(tt) => {
                projections.insert(tt.as_str().to_string());
            }
            Operand::LabelGrouping { tag_type, .. } => {
                projections.insert(tag_type.as_str().to_string());
            }
            Operand::Calculation(calc) => {
                calc.left.collect_projections(projections);
                calc.right.collect_projections(projections);
            }
            Operand::Aggregation(agg) => {
                agg.collect_projections(projections);
            }
            Operand::Query(node) => {
                node.collect_projections(projections);
            }
        }
    }

    /// Nest の右辺から取り出すため、自身を QueryNode に変換します。
    /// `QueryNode::into_operand` の逆変換です。
    pub fn into_node(self) -> QueryNode {
        match self {
            Operand::Query(node) => *node,
            Operand::Aggregation(agg) => QueryNode::Aggregation(*agg),
            other => QueryNode::base_nest(other),
        }
    }
}

impl From<TagType> for Operand {
    fn from(tt: TagType) -> Self {
        Operand::TypeRef(tt)
    }
}

impl From<SType> for Operand {
    fn from(st: SType) -> Self {
        Operand::TypeRef(TagType::from(st))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TagType;

    #[test]
    fn test_get_all_types_simple() {
        // Simple TypedTag
        let node = QueryNode::TypedTag(TypedTag::new("size", "100"));
        let types = node.get_all_types();
        assert_eq!(types.len(), 1);
        assert!(types.contains(&"size".to_string()));

        // Projection
        let node =
            QueryNode::base_nest(Operand::TypeRef(TagType::from("rank")));
        let types = node.get_all_types();
        assert_eq!(types.len(), 1);
        assert!(types.contains(&"rank".to_string()));
    }

    #[test]
    fn test_get_all_types_nested() {
        // And(TypedTag(name), Or(TypedTag(size), TypedTag(mtime)))
        let node = QueryNode::And(vec![
            QueryNode::TypedTag(TypedTag::new("name", "foo")),
            QueryNode::Or(vec![
                QueryNode::TypedTag(TypedTag::new("size", "100")),
                QueryNode::TypedTag(TypedTag::new("mtime", "today")),
            ]),
        ]);
        let types = node.get_all_types();
        assert_eq!(types.len(), 3);
        assert!(types.contains(&"name".to_string()));
        assert!(types.contains(&"size".to_string()));
        assert!(types.contains(&"mtime".to_string()));
    }

    #[test]
    fn test_get_all_types_ops() {
        // Comparison
        // size > 100
        let node = QueryNode::Comparison(ComparisonNode {
            first: Operand::TypeRef(TagType::from("size")),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Gt),
                Operand::Literal("100".into()),
            )],
        });
        let types = node.get_all_types();
        assert_eq!(types.len(), 1);
        assert!(types.contains(&"size".to_string()));

        // Difference
        // name:foo - extension:txt
        let node = QueryNode::Difference(
            Box::new(QueryNode::TypedTag(TypedTag::new("name", "foo"))),
            Box::new(QueryNode::TypedTag(TypedTag::new("extension", "txt"))),
        );
        let types = node.get_all_types();
        assert!(types.contains(&"name".to_string()));
        assert!(types.contains(&"extension".to_string()));
    }

    #[test]
    fn test_get_projections() {
        // Projection only
        let node =
            QueryNode::base_nest(Operand::TypeRef(TagType::from("path")));
        let projs = node.get_projections();
        assert_eq!(projs.len(), 1);
        assert!(projs.contains(&"path".to_string()));

        // Mixed with filters (projections should still be collected)
        // name:foo AND project:size
        let node = QueryNode::And(vec![
            QueryNode::TypedTag(TypedTag::new("name", "foo")),
            QueryNode::base_nest(Operand::TypeRef(TagType::from("size"))),
        ]);
        let projs = node.get_projections();
        assert_eq!(projs.len(), 1);
        assert!(projs.contains(&"size".to_string()));
    }

    #[test]
    fn test_projection_with_calculation_collect() {
        // (width * height) as projection
        let calc = CalculationNode {
            left: Operand::TypeRef(TagType::from("width")),
            op: ArithmeticOp::Mul,
            right: Operand::TypeRef(TagType::from("height")),
        };
        let node = QueryNode::base_nest(Operand::Calculation(Box::new(calc)));

        let types = node.get_all_types();
        assert!(types.contains(&"width".to_string()));
        assert!(types.contains(&"height".to_string()));

        let projs = node.get_projections();
        assert!(projs.contains(&"width".to_string()));
        assert!(projs.contains(&"height".to_string()));
    }

    #[test]
    fn test_operand_calculation_collect() {
        // Arithmetic operand using types: width * height
        let calc = CalculationNode {
            left: Operand::TypeRef(TagType::from("width")),
            op: ArithmeticOp::Mul,
            right: Operand::TypeRef(TagType::from("height")),
        };
        let op = Operand::Calculation(Box::new(calc));

        // Wrap in a comparison to test via QueryNode or manually helper
        // Let's test helper directly via ComparisonNode
        let node = QueryNode::Comparison(ComparisonNode {
            first: op,
            rest: vec![(
                ComparisonOp::Label(BasicOp::Gt),
                Operand::Literal("100".into()),
            )],
        });

        let types = node.get_all_types();
        assert!(types.contains(&"width".to_string()));
        assert!(types.contains(&"height".to_string()));
    }

    #[test]
    fn test_date_time_range_node_collects_tag_type() {
        use crate::types::DateTimeRange;
        let node = QueryNode::DateTimeRange {
            first: Operand::TypeRef(TagType::from("mtime")),
            op: BasicOp::Eq,
            range: DateTimeRange::interval(0, 100),
        };
        let types = node.get_all_types();
        assert_eq!(types, vec!["mtime".to_string()]);
        // Projection ではないので get_projections には含まれない
        assert!(node.get_projections().is_empty());
    }
}
