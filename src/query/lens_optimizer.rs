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
    NestMatchCondition, NestMatchOp, NestMatchRhs, NvalueRhs,
    ResolvedAggregationNode,
};
use crate::query::{ResolvedNode, ResolvedOperand};

/// Performs various optimizations on the resolved AST.
pub fn optimize(node: ResolvedNode) -> ResolvedNode {
    match node {
        ResolvedNode::And(children) => {
            let mut optimized_children: Vec<ResolvedNode> =
                children.into_iter().map(optimize).collect();
            merge_nest_matches(&mut optimized_children, false);
            if optimized_children.len() == 1 {
                optimized_children.pop().unwrap()
            } else {
                ResolvedNode::And(optimized_children)
            }
        }
        ResolvedNode::Or(children) => {
            let mut optimized_children: Vec<ResolvedNode> =
                children.into_iter().map(optimize).collect();
            // DuckDB has a bug evaluating `HAVING A OR B` when A or B contains an `IN` subquery with `INTERSECT`.
            // By NOT merging ORs, it falls back to UNION which works perfectly.
            // merge_nest_matches(&mut optimized_children, true);
            collapse_same_column_matches(&mut optimized_children);
            if optimized_children.len() == 1 {
                optimized_children.pop().unwrap()
            } else {
                ResolvedNode::Or(optimized_children)
            }
        }
        ResolvedNode::Difference(l, r) => ResolvedNode::Difference(
            Box::new(optimize(*l)),
            Box::new(optimize(*r)),
        ),
        ResolvedNode::NestNestMatch {
            left_keys,
            left_nvalue,
            left_context,
            op,
            right_keys,
            right_nvalue,
            right_context,
        } if left_keys == right_keys
            && left_context == right_context
            && matches!(op, NestMatchOp::Comparison(_))
            // right が Literal の場合のみ MergedNestMatch に変換する。
            // Aggregation や Calculation の場合はフラットリスト比較なので NestNestMatch を保持する。
            && matches!(right_nvalue, ResolvedOperand::Literal(_)) =>
        {
            // Convert self-comparing NestNestMatch into a MergedNestMatch
            let ResolvedOperand::Literal(right_label) = right_nvalue else {
                unreachable!("right_nvalue はガード節で Literal に限定済み")
            };
            ResolvedNode::MergedNestMatch {
                keys: left_keys,
                matches: vec![NestMatchCondition {
                    nvalue: left_nvalue,
                    op,
                    right: NestMatchRhs::Operand(ResolvedOperand::Literal(
                        right_label,
                    )),
                    context: left_context,
                }],
                is_or: false,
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
        ResolvedNode::AggregationTagMatch {
            agg,
            op,
            tag_type,
            storage,
            bitical_type,
        } => ResolvedNode::AggregationTagMatch {
            agg: flatten_aggregation(agg),
            op,
            tag_type,
            storage,
            bitical_type,
        },
        ResolvedNode::NestMatch {
            keys,
            nvalue,
            op,
            rhs,
            context,
        } if nvalue.contains_aggregation() => ResolvedNode::MergedNestMatch {
            keys: keys.clone(),
            matches: vec![NestMatchCondition {
                nvalue,
                op: NestMatchOp::Comparison(op),
                right: match rhs {
                    NvalueRhs::Label(label) => {
                        NestMatchRhs::Operand(ResolvedOperand::Literal(label))
                    }
                    NvalueRhs::DateTime(range) => NestMatchRhs::DateTime(range),
                },
                context,
            }],
            is_or: false,
        },
        _ => node,
    }
}

// (Moved import to the top)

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

fn merge_nest_matches(children: &mut Vec<ResolvedNode>, is_or: bool) {
    // We will group NestMatch nodes by (operand, context)
    // To use them as hash keys, we could derive Hash or just use a O(N^2) search since N is usually small.
    // Let's use a simple O(N^2) grouping approach to avoid requiring Hash trait on AST.
    let mut groups: Vec<(
        Vec<crate::query::ResolvedOperand>,
        Option<Box<ResolvedNode>>,
        Vec<NestMatchCondition>,
    )> = Vec::new();

    let mut remaining = Vec::new();

    for child in children.drain(..) {
        match child {
            ResolvedNode::NestNestMatch {
                left_keys,
                left_nvalue,
                left_context,
                op,
                right_keys,
                right_nvalue,
                right_context,
            } => {
                // Convert NestNestMatch into a MergedNestMatch if it's not self-comparing
                // (Self-comparing ones are handled in optimize function)
                // Here we assume left_keys == right_keys and left_context == right_context
                // If not, they cannot be merged into a single MergedNestMatch condition.
                if left_keys == right_keys && left_context == right_context {
                    let cond = NestMatchCondition {
                        nvalue: left_nvalue,
                        op,
                        right: NestMatchRhs::Operand(right_nvalue),
                        context: left_context.clone(),
                    };

                    let mut found = false;
                    for group in &mut groups {
                        if group.0 == left_keys && group.1 == left_context {
                            group.2.push(cond.clone());
                            found = true;
                            break;
                        }
                    }

                    if !found {
                        groups.push((left_keys, left_context, vec![cond]));
                    }
                } else {
                    // If keys or context don't match, it cannot be merged into a single MergedNestMatch
                    // so we add it to remaining.
                    remaining.push(ResolvedNode::NestNestMatch {
                        left_keys,
                        left_nvalue,
                        left_context,
                        op,
                        right_keys,
                        right_nvalue,
                        right_context,
                    });
                }
            }
            ResolvedNode::NestMatch {
                keys,
                nvalue,
                op,
                rhs,
                context,
            } if keys.last() != Some(&nvalue) => {
                let right = match rhs {
                    NvalueRhs::Label(label) => NestMatchRhs::Operand(
                        crate::query::ResolvedOperand::Literal(label),
                    ),
                    NvalueRhs::DateTime(range) => NestMatchRhs::DateTime(range),
                };
                let cond = NestMatchCondition {
                    nvalue,
                    op: NestMatchOp::Comparison(op),
                    right,
                    context: context.clone(),
                };

                let mut found = false;
                for group in &mut groups {
                    if group.0 == keys && group.1 == context {
                        group.2.push(cond.clone());
                        found = true;
                        break;
                    }
                }

                if !found {
                    groups.push((keys, context, vec![cond]));
                }
            }
            ResolvedNode::MergedNestMatch {
                keys,
                matches,
                is_or: child_is_or,
            } if child_is_or == is_or || matches.len() == 1 => {
                // すでにマージされているが、同じレベル (AND/OR) かつ operand が同じならさらにマージ可能
                // MergedNestMatch の各 condition は自身の context を持つが、
                let mut found = false;
                // Contextが同じ場合のみマージ可能
                let matches_context =
                    matches.first().and_then(|m| m.context.clone());
                for group in &mut groups {
                    if group.0 == keys && group.1 == matches_context {
                        group.2.extend(matches.clone());
                        found = true;
                        break;
                    }
                }

                if !found {
                    groups.push((keys, matches_context, matches));
                }
            }
            _ => remaining.push(child),
        }
    }

    // Now reconstruct the children vector
    for (operand, _context, matches) in groups {
        if matches.len() > 1 {
            remaining.push(ResolvedNode::MergedNestMatch {
                keys: operand,
                matches,
                is_or,
            });
        } else {
            // Just one match; convert back to NestMatch if right is Literal,
            // otherwise keep as NestNestMatch (e.g., right is Calculation).
            let cond = matches
                .into_iter()
                .next()
                .expect("matches should have at least one element");
            let NestMatchOp::Comparison(op) = cond.op;
            match cond.right {
                NestMatchRhs::DateTime(range) => {
                    remaining.push(ResolvedNode::NestMatch {
                        keys: operand.clone(),
                        nvalue: cond.nvalue,
                        op,
                        rhs: NvalueRhs::DateTime(range),
                        context: cond.context,
                    });
                }
                NestMatchRhs::Operand(
                    crate::query::ResolvedOperand::Literal(label),
                ) => {
                    remaining.push(ResolvedNode::NestMatch {
                        keys: operand.clone(),
                        nvalue: cond.nvalue,
                        op,
                        rhs: NvalueRhs::Label(label),
                        context: cond.context,
                    });
                }
                NestMatchRhs::Operand(right_nvalue) => {
                    // right is Calculation or other non-Literal: keep as NestNestMatch
                    remaining.push(ResolvedNode::NestNestMatch {
                        left_keys: operand.clone(),
                        left_nvalue: cond.nvalue,
                        left_context: cond.context.clone(),
                        op: NestMatchOp::Comparison(op),
                        right_keys: operand,
                        right_nvalue,
                        right_context: cond.context,
                    });
                }
            }
        }
    }

    *children = remaining;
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
    fn test_optimize_same_key_merge_logical() {
        let query_str = "parentdir: &: (count(ext:rs) > 0) & parentdir: &: (sum(size:) > 1000)";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;

        // At this point `resolved` is an `And` node containing two NestMatches.
        let optimized = optimize(resolved);

        match optimized {
            ResolvedNode::MergedNestMatch {
                keys,
                matches,
                is_or,
            } => {
                assert!(!is_or, "Should be an AND merge");
                assert_eq!(matches.len(), 2, "Should have 2 merged conditions");

                // operand (GROUP BY x) が parentdir であることを確認
                match &keys[0] {
                    ResolvedOperand::TagRef { tag_type, .. } => {
                        assert_eq!(tag_type.as_str(), "parentdir");
                    }
                    _ => panic!(
                        "Expected TagRef(parentdir) as keys, got: {:?}",
                        keys
                    ),
                }
            }
            _ => {
                panic!("Expected MergedNestMatch as root, got: {:?}", optimized)
            }
        }
    }

    #[test]
    fn test_optimize_same_key_merge_or() {
        let query_str = "parentdir: &: (count(ext:rs) > 0) | parentdir: &: (sum(size:) > 1000)";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;

        let optimized = optimize(resolved);

        match optimized {
            ResolvedNode::Or(children) => {
                assert_eq!(
                    children.len(),
                    2,
                    "Should remain an Or node with 2 children"
                );
                for child in children {
                    match child {
                        ResolvedNode::MergedNestMatch {
                            keys,
                            matches,
                            is_or,
                        } => {
                            assert!(!is_or, "Child projection match should not be OR");
                            assert_eq!(matches.len(), 1, "Child should have 1 condition");
                            match &keys[0] {
                                ResolvedOperand::TagRef { tag_type, .. } => {
                                    assert_eq!(tag_type.as_str(), "parentdir");
                                }
                                _ => panic!(
                                    "Expected TagRef(parentdir) as keys, got: {:?}",
                                    keys
                                ),
                            }
                        }
                        _ => panic!("Expected children to be MergedNestMatch, got: {:?}", child),
                    }
                }
            }
            _ => panic!("Expected Or as root, got: {:?}", optimized),
        }
    }

    #[test]
    fn test_optimize_filter_pushdown() {
        // フィルタ（非 Projection ノード）が nest context に押し込まれることを確認する。
        // 旧 `type:file` は定義参照になったため、`X:*` ルールに従い `file:*` を使用する。
        let query_str = "parentdir: &: (count(*:*) > 0) & file:*";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        let ResolvedNode::And(nodes) = optimized else {
            panic!("Expected And node, got: {:?}", optimized);
        };

        let proj_match = nodes
            .into_iter()
            .find(|n| matches!(n, ResolvedNode::NestMatch { .. }))
            .expect("Should contain a NestMatch");

        let ResolvedNode::NestMatch {
            context: Some(ctx), ..
        } = proj_match
        else {
            panic!("Context should be populated with file:*");
        };

        fn is_file_star(n: &ResolvedNode) -> bool {
            match n {
                ResolvedNode::ColumnMatch { tag, .. } => tag.as_str() == "file",
                ResolvedNode::Match { tag_type, .. } => {
                    tag_type.as_str() == "file"
                }
                ResolvedNode::And(nodes) => nodes.iter().any(is_file_star),
                _ => false,
            }
        }

        assert!(
            is_file_star(&ctx),
            "Context should contain file:*: {:?}",
            ctx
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
    fn test_optimize_same_key_merge_comparison() {
        // ((parentdir: &: count(size:))) := ((parentdir: &: sum(size:)))
        // agg vs agg の比較: right が Aggregation なので NestNestMatch のまま保持される
        // (フラットリストを返すべき比較演算のため、MergedNestMatch には変換しない)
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
    fn test_optimize_same_key_merge_arithmetic() {
        // (parentdir: &: count(ext:rs)) / (parentdir: &: count()) :> 100
        // 同一キーの算術演算 nvalue → Calculation を持つ MergedNestMatch に変換されること
        let query_str =
            "((parentdir: &: count(ext:rs)) / (parentdir: &: count())) :> 100";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        match optimized {
            ResolvedNode::MergedNestMatch {
                keys,
                matches,
                is_or,
            } => {
                assert!(!is_or, "Should be AND (is_or=false)");
                assert_eq!(matches.len(), 1, "Should have 1 merged condition");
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
                    matches!(
                        matches[0].nvalue,
                        ResolvedOperand::Calculation(_)
                    ),
                    "nvalue should be Calculation, got: {:?}",
                    matches[0].nvalue
                );
            }
            _ => panic!("Expected MergedNestMatch, got: {:?}", optimized),
        }
    }

    #[test]
    fn test_optimize_same_key_merge_with_shared_context() {
        // 同じ context (path:) を持つ2条件は、他の And 兄弟があってもマージされること
        let query_str = "(parentdir: &: (count(cat:rs) > 0) & parentdir: &: (count(dog:rs) > 0)) & path:/tmp/foo/*";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        let ResolvedNode::And(children) = &optimized else {
            panic!("Expected And as root, got: {:?}", optimized)
        };
        let merged = children
            .iter()
            .find(|c| matches!(c, ResolvedNode::MergedNestMatch { .. }))
            .unwrap_or_else(|| {
                panic!("Expected a MergedNestMatch child, got: {:?}", optimized)
            });
        match merged {
            ResolvedNode::MergedNestMatch { matches, .. } => {
                assert_eq!(
                    matches.len(),
                    2,
                    "Same key + same context should merge into 2 conditions, got: {:?}",
                    optimized
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_optimize_different_key_no_merge() {
        // parentdir と extension は異なるキーなのでマージされないこと
        let query_str =
            "parentdir: &: (count(ext:rs) > 0) & extension: &: (count(*:*) > 0)";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        // MergedNestMatch にはなってはいけない
        assert!(
            !matches!(optimized, ResolvedNode::MergedNestMatch { .. }),
            "Different keys should NOT be merged into MergedNestMatch"
        );
        // And として維持されること
        assert!(
            matches!(optimized, ResolvedNode::And(_)),
            "Different keys should remain as And, got: {:?}",
            optimized
        );
    }

    #[test]
    fn test_optimize_different_simple_key_no_merge() {
        // extension: の And ラッパーなしのシンプルな異なるキー同士はマージされないこと
        let query_str =
            "parentdir: &: (sum(size:) > 0) & stem: &: (count(*:*) > 0)";
        let resolved =
            Resolver::new_nowarn(query_str, &TagRegistry::with_standard())
                .unwrap()
                .resolved_query;
        let optimized = optimize(resolved);

        assert!(
            !matches!(optimized, ResolvedNode::MergedNestMatch { .. }),
            "Different simple keys (parentdir vs stem) should NOT be merged"
        );
        assert!(
            matches!(optimized, ResolvedNode::And(_)),
            "Should remain as And, got: {:?}",
            optimized
        );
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
