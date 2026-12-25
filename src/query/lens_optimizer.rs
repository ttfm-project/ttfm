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

use crate::query::lens_resolver::{
    NestMatchOp, NvalueRhs, ResolvedAggregationNode,
};
use crate::query::{ResolvedNode, ResolvedOperand};

/// Performs various optimizations on the resolved AST.
pub fn optimize(node: ResolvedNode) -> ResolvedNode {
    match node {
        ResolvedNode::And(children) => {
            let mut optimized_children: Vec<ResolvedNode> =
                children.into_iter().map(optimize).collect();
            if optimized_children.len() == 1 {
                optimized_children.pop().unwrap()
            } else {
                ResolvedNode::And(optimized_children)
            }
        }
        ResolvedNode::Or(children) => {
            let mut optimized_children: Vec<ResolvedNode> =
                children.into_iter().map(optimize).collect();
            collapse_same_column_matches(&mut optimized_children);
            if optimized_children.len() == 1 {
                optimized_children.pop().unwrap()
            } else {
                ResolvedNode::Or(optimized_children)
            }
        }
        ResolvedNode::ChainedComparison(nodes) => {
            ResolvedNode::ChainedComparison(
                nodes.into_iter().map(optimize).collect(),
            )
        }
        ResolvedNode::Difference(l, r) => ResolvedNode::Difference(
            Box::new(optimize(*l)),
            Box::new(optimize(*r)),
        ),
        ResolvedNode::NestNestMatch {
            left_keys,
            left_nvalue,
            left_context,
            op: NestMatchOp::Comparison(op),
            right_keys,
            right_nvalue: ResolvedOperand::Literal(label),
            right_context,
        } if left_keys == right_keys && left_context == right_context => {
            ResolvedNode::NestMatch {
                keys: left_keys,
                nvalue: left_nvalue,
                op,
                rhs: NvalueRhs::Label(label),
                context: left_context,
            }
        }
        ResolvedNode::AggregationMatch { agg, op, rhs } => {
            ResolvedNode::AggregationMatch {
                agg: flatten_aggregation(agg),
                op,
                rhs,
            }
        }
        ResolvedNode::AggregationCalculationMatch { agg, op, calc } => {
            ResolvedNode::AggregationCalculationMatch {
                agg: flatten_aggregation(agg),
                op,
                calc,
            }
        }
        ResolvedNode::AggregationAggregationMatch { left, op, right } => {
            ResolvedNode::AggregationAggregationMatch {
                left: flatten_aggregation(left),
                op,
                right: flatten_aggregation(right),
            }
        }
        ResolvedNode::AggregationTagMatch { agg, op, tag } => {
            ResolvedNode::AggregationTagMatch {
                agg: flatten_aggregation(agg),
                op,
                tag,
            }
        }
        _ => node,
    }
}

fn flatten_aggregation(
    agg: ResolvedAggregationNode,
) -> ResolvedAggregationNode {
    use crate::query::ast::ArithmeticAggOp::*;
    use crate::query::lens_resolver::ResolvedAggregationNode::Arithmetic;
    use crate::query::ResolvedNode::Nest;
    use crate::query::ResolvedOperand::Aggregation;

    // 1. Check if outer is an arithmetic aggregation
    let Arithmetic { op: outer, inner } = &agg else {
        return agg;
    };

    // 2. Check if inner is a projection without context
    let Nest {
        nvalue: Some(nval),
        context: None,
        ..
    } = &**inner
    else {
        return agg;
    };

    // 3. Check if the value is another aggregation (specifically arithmetic)
    let Aggregation(inner_agg) = nval else {
        return agg;
    };
    let Arithmetic {
        op: inner_op,
        inner: inner_inner,
    } = inner_agg
    else {
        return agg;
    };

    // 4. Verify they are combinable (Sum+Sum, Max+Max, Min+Min)
    let is_combinable =
        matches!((outer, inner_op), (Sum, Sum) | (Max, Max) | (Min, Min));
    if !is_combinable {
        return agg;
    }

    Arithmetic {
        op: *outer,
        inner: inner_inner.clone(),
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum CollapseKey {
    Col(crate::db::Col),
    Match(Option<crate::types::TagType>, crate::db::Col),
}

impl CollapseKey {
    fn extract(node: &ResolvedNode) -> Option<(Self, crate::types::Label)> {
        match node {
            ResolvedNode::ColumnMatch { tag, label } if is_plain(label) => {
                let target_col = if *tag == crate::types::SType::Label {
                    crate::db::Col::from(label.value().name().to_column())
                } else {
                    crate::db::Col::from(*tag)
                };
                Some((Self::Col(target_col), label.clone()))
            }
            ResolvedNode::Match {
                tag_type,
                storage,
                op,
                label,
                ..
            } if is_plain(label)
                && matches!(
                    op,
                    crate::query::ast::ComparisonOp::Scalar(
                        crate::query::ast::BasicOp::Eq
                    ) | crate::query::ast::ComparisonOp::Label(
                        crate::query::ast::BasicOp::Eq
                    )
                ) =>
            {
                match storage {
                    crate::query::lens_schema::StorageMapping::Fixed(col) => {
                        Some((Self::Match(None, *col), label.clone()))
                    }
                    crate::query::lens_schema::StorageMapping::Basic {
                        ..
                    } => {
                        let target_col = crate::db::Col::from(
                            label.value().name().to_column(),
                        );
                        Some((
                            Self::Match(Some(tag_type.clone()), target_col),
                            label.clone(),
                        ))
                    }
                    crate::query::lens_schema::StorageMapping::Composite
                    | crate::query::lens_schema::StorageMapping::Itemfile => {
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn into_node(self, labels: Vec<crate::types::Label>) -> ResolvedNode {
        let mut unique_labels: Vec<crate::types::Label> = Vec::new();
        for l in labels {
            if !unique_labels.iter().any(|u| u.value() == l.value()) {
                unique_labels.push(l);
            }
        }
        match self {
            Self::Col(target_col) => ResolvedNode::ColumnMatchIn {
                target_col,
                labels: unique_labels,
            },
            Self::Match(tag_type, target_col) => ResolvedNode::MatchIn {
                tag_type,
                target_col,
                labels: unique_labels,
            },
        }
    }
}

fn is_plain(label: &crate::types::Label) -> bool {
    let s = label.to_string();
    !s.contains(['*', '?', '[', '\\'])
}

fn collapse_same_column_matches(children: &mut Vec<ResolvedNode>) {
    use std::collections::{HashMap, HashSet};

    let mut groups: HashMap<CollapseKey, Vec<crate::types::Label>> =
        HashMap::new();
    for (key, label) in children.iter().filter_map(CollapseKey::extract) {
        groups.entry(key).or_default().push(label);
    }
    groups.retain(|_, v| v.len() >= 2);
    if groups.is_empty() {
        return;
    }

    let target_keys: HashSet<CollapseKey> = groups.keys().cloned().collect();
    let mut new_children = Vec::new();

    for child in children.drain(..) {
        let Some((key, _)) = CollapseKey::extract(&child) else {
            new_children.push(child);
            continue;
        };

        if let Some(labels) = groups.remove(&key) {
            new_children.push(key.into_node(labels));
        } else if !target_keys.contains(&key) {
            new_children.push(child);
        }
    }

    *children = new_children;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::ResolvedOperand;
    use crate::tag::TagRegistry;
    use crate::types::{Label, SType};

    use crate::query::lens_resolver::Resolver;

    #[test]
    fn test_collapse_same_column_matches_into_in_list() {
        let node = ResolvedNode::Or(vec![
            ResolvedNode::ColumnMatch {
                tag: SType::ItemId,
                label: Label::from("1"),
            },
            ResolvedNode::ColumnMatch {
                tag: SType::ItemId,
                label: Label::from("2"),
            },
        ]);
        let optimized = optimize(node);
        assert_eq!(
            optimized,
            ResolvedNode::ColumnMatchIn {
                target_col: crate::db::Col::ItemId,
                labels: vec![Label::from("1"), Label::from("2")],
            }
        );
    }

    #[test]
    fn test_collapse_does_not_group_mixed_bitical_types_for_basic_tags() {
        use crate::query::ast::{BasicOp, ComparisonOp};
        use crate::query::lens_schema::StorageMapping;
        use crate::types::{BiticalType, TagType};

        let storage = StorageMapping::Basic {
            column: crate::db::Col::LabelStr,
            tag_type: "x".to_string(),
        };
        let node = ResolvedNode::Or(vec![
            ResolvedNode::Match {
                tag_type: TagType::from("x"),
                storage: storage.clone(),
                bitical_type: BiticalType::String,
                op: ComparisonOp::Scalar(BasicOp::Eq),
                label: Label::from(1i64),
            },
            ResolvedNode::Match {
                tag_type: TagType::from("x"),
                storage,
                bitical_type: BiticalType::String,
                op: ComparisonOp::Scalar(BasicOp::Eq),
                label: Label::from("abc"),
            },
        ]);
        let optimized = optimize(node);
        assert!(
            matches!(optimized, ResolvedNode::Or(_)),
            "Mixed integer and string on basic tags must not be grouped into single IN"
        );
    }

    #[test]
    fn test_collapse_ignores_glob_and_non_eq_matches() {
        let node = ResolvedNode::Or(vec![
            ResolvedNode::ColumnMatch {
                tag: SType::ItemId,
                label: Label::from("*1"),
            },
            ResolvedNode::ColumnMatch {
                tag: SType::ItemId,
                label: Label::from("2"),
            },
        ]);
        let optimized = optimize(node);
        assert!(matches!(optimized, ResolvedNode::Or(_)));
    }

    #[test]
    fn test_optimize_keeps_nest_comparisons_independent() {
        for query in [
            "parentdir: &: (count(ext:rs) > 0) & parentdir: &: (sum(size:) > 1000)",
            "parentdir: &: (count(ext:rs) > 0) | parentdir: &: (sum(size:) > 1000)",
            "parentdir: &: (sum(size:) > 0) & project: &: (sum(size:) > 0)",
        ] {
            let resolved =
                Resolver::new_nowarn(query, &TagRegistry::with_standard())
                    .unwrap()
                    .resolved_query;
            let (ResolvedNode::And(children) | ResolvedNode::Or(children)) =
                optimize(resolved)
            else {
                panic!("Expected And or Or as root: {query}");
            };
            assert!(
                children.len() == 2
                    && children
                        .iter()
                        .all(|c| matches!(c, ResolvedNode::NestMatch { .. })),
                "{query}: {children:?}"
            );
        }
    }

    #[test]
    fn test_condition_beside_nest_match_stays_outside() {
        let query_str = "parentdir: &: (count(*:*) > 0) & file:*";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let ResolvedNode::And(nodes) = optimize(resolved) else {
            panic!("Expected And node");
        };

        let context = nodes.iter().find_map(|n| match n {
            ResolvedNode::NestMatch { context, .. } => Some(context),
            _ => None,
        });
        assert_eq!(context, Some(&None));
        assert!(
            nodes.iter().any(|n| matches!(n,
                ResolvedNode::Match { tag_type, .. }
                    if tag_type.as_str() == "file")),
            "file:* should filter the result: {nodes:?}"
        );
    }

    #[test]
    fn test_optimize_flatten_sum_sum() {
        // Query: sum(parentdir: &: sum(size:)) > 0
        // Outer sum should be flattened to essentially sum(size:) > 0.
        let query_str = "sum(parentdir: &: sum(size:)) > 0";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        // Compare with explicitly flat sum(size:) > 0
        let flat_query_str = "sum(size:) > 0";
        let flat_resolved =
            Resolver::new_nowarn(flat_query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;

        match (optimized, flat_resolved) {
            (
                ResolvedNode::AggregationMatch { agg: opt_agg, .. },
                ResolvedNode::AggregationMatch { agg: flat_agg, .. },
            ) => {
                assert_eq!(opt_agg, flat_agg, "The optimized double sum should exactly match the single flat sum inner aggregation");
            }
            (o, f) => panic!(
                "Expected both to be AggregationMatch, got {:?} and {:?}",
                o, f
            ),
        }
    }

    #[test]
    fn test_optimize_same_key_comparison() {
        // ((parentdir: &: count(size:))) := ((parentdir: &: sum(size:)))
        // agg vs agg の比較: right が Aggregation なので NestNestMatch のまま保持される
        let query_str =
            "((parentdir: &: count(size:))) := ((parentdir: &: sum(size:)))";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        match optimized {
            ResolvedNode::NestNestMatch {
                left_keys,
                op,
                right_nvalue,
                ..
            } => {
                match &left_keys[0] {
                    ResolvedOperand::TagRef { tag_type, .. } => {
                        assert_eq!(tag_type.as_str(), "parentdir");
                    }
                    _ => panic!(
                        "Expected TagRef(parentdir) as left_keys, got: {:?}",
                        left_keys
                    ),
                }
                assert!(
                    matches!(op, NestMatchOp::Comparison(_)),
                    "op should be Comparison, got: {:?}",
                    op
                );
                // right は Aggregation であること (sum(size:))
                assert!(
                    matches!(right_nvalue, ResolvedOperand::Aggregation(_)),
                    "right_nvalue should be Aggregation, got: {:?}",
                    right_nvalue
                );
            }
            _ => panic!(
                "Expected NestNestMatch (agg vs agg comparison), got: {:?}",
                optimized
            ),
        }
    }

    #[test]
    fn test_optimize_same_key_arithmetic() {
        // (parentdir: &: count(ext:rs)) / (parentdir: &: count()) :> 100
        // 同一キーの算術演算 nvalue → Calculation を持つ NestMatch に変換されること
        let query_str =
            "((parentdir: &: count(ext:rs)) / (parentdir: &: count())) :> 100";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        match optimized {
            ResolvedNode::NestMatch { keys, nvalue, .. } => {
                match &keys[0] {
                    ResolvedOperand::TagRef { tag_type, .. } => {
                        assert_eq!(tag_type.as_str(), "parentdir");
                    }
                    _ => {
                        panic!("Expected TagRef(parentdir), got: {:?}", keys)
                    }
                }
                // nvalue は Calculation (count / count の算術式) であること
                assert!(
                    matches!(nvalue, ResolvedOperand::Calculation(_)),
                    "nvalue should be Calculation, got: {:?}",
                    nvalue
                );
            }
            _ => panic!("Expected NestMatch, got: {:?}", optimized),
        }
    }

    #[test]
    fn test_optimize_no_flatten_avg_avg() {
        // avg(parentdir: &: avg(size:)) は sum と違いフラット化されないこと
        let query_str = "avg(parentdir: &: avg(size:)) > 0";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        // 比較対象: avg(size:) > 0 (フラット版)
        let flat_resolved = Resolver::new_nowarn(
            "avg(size:) > 0",
            &TagRegistry::with_standard(),
        )
        .unwrap()
        .resolved_query;

        match (optimized, flat_resolved) {
            (
                ResolvedNode::AggregationMatch { agg: opt_agg, .. },
                ResolvedNode::AggregationMatch { agg: flat_agg, .. },
            ) => {
                assert_ne!(
                    opt_agg, flat_agg,
                    "avg(avg(...)) should NOT be flattened (unlike sum)"
                );
            }
            (o, f) => panic!(
                "Expected both to be AggregationMatch, got {:?} and {:?}",
                o, f
            ),
        }
    }
}
