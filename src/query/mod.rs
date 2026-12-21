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

pub mod ast;
pub mod error;
pub mod fetcher;
pub mod format;
pub(crate) mod itemfile_fetch;
pub mod lens_builder;
pub mod lens_optimizer;
pub mod lens_reader;
pub mod lens_resolver;
pub mod lens_schema;
pub mod logical_resolver;
pub mod logical_schema;
pub mod parser;
pub mod sql;

pub use ast::*;
pub use lens_optimizer::*;
pub use lens_resolver::*;
pub use parser::*;
pub use sql::*;

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Query(Box<QueryNode>),
    Expanded(Box<QueryNode>),
    Resolved(Box<ResolvedNode>),
}

impl QueryNode {
    pub fn to_tag_condition(&self) -> sea_query::Condition {
        sql::to_tag_condition(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tag::TagRegistry;

    #[test]
    fn test_query_types() {
        let node = parse_nowarn("extension:rs").expect("Failed to parse");
        if let QueryNode::TypedTag(tt) = node {
            assert_eq!(tt.tag_type().as_str(), "extension");
            assert_eq!(tt.as_str(), "rs");
        } else {
            panic!("Should be a TypedTag");
        }
    }

    #[test]
    fn test_basic_structure() {
        let q = "extension:rs";
        let node = parse_nowarn(q).expect("Failed to parse");
        if let QueryNode::TypedTag(tt) = node {
            assert_eq!(tt.tag_type().as_str(), "extension");
            assert_eq!(tt.as_str(), "rs");
        } else {
            panic!("Expected TypedTag");
        }
    }

    #[test]
    fn test_pest_grammar_basics() {
        // Basic parsing test using the new grammar
        let queries = [
            "type:file",
            "size:>1024",
            "size:>=1024",
            "size:<2048",
            "size:<=2048",
            "rank: := 5",
            "rank:^1", // Not Equal
            "50 :< width: :< 100",
            "10 :<= height: :<= 20",
            "name:\"My File\" | name:'Other File'",
            "extension:pdf - filename:test.pdf",
        ];

        for q in queries {
            parse_nowarn(q)
                .map_err(|e| panic!("Failed to parse query '{}': {}", q, e))
                .unwrap();
        }
    }

    #[test]
    fn test_pest_grammar_strict_conformance() {
        // Test spaces (should fail according to DESIGN.md / Rule 80)
        let fail_queries = [
            "extension : rs", // Space around :
            "size: :== 100",  // Old syntax :== should fail (now :=)
            "size : >100",    // Space between : and > is invalid
        ];
        for q in fail_queries {
            assert!(
                parse_nowarn(q).is_err(),
                "Query '{}' should fail due to space constraints",
                q
            );
        }

        // Test unary minus (should fail according to DESIGN.md)
        let q_unary = "-type:file";
        assert!(
            parse_nowarn(q_unary).is_ok(),
            "Unary minus should be valid now"
        );
    }

    #[test]
    fn test_set_operator_space_requirement() {
        // DESIGN.md:26 - Set operators require spaces around them
        // "type:file&project:ttfm" is NOT a set operation, parsed as TypedTag

        // Without spaces: parsed as TypedTag (label contains &)
        let q1 = parse_nowarn("type:file&project:ttfm").unwrap();
        if let QueryNode::TypedTag(tt) = q1 {
            assert_eq!(tt.tag_type().as_str(), "type");
            assert_eq!(tt.as_str(), "file&project:ttfm");
        } else {
            panic!("Expected TypedTag, got {:?}", q1);
        }

        // Without spaces: parsed as TypedTag (label contains |)
        let q2 = parse_nowarn("extension:rs|txt").unwrap();
        if let QueryNode::TypedTag(tt) = q2 {
            assert_eq!(tt.tag_type().as_str(), "extension");
            assert_eq!(tt.as_str(), "rs|txt");
        } else {
            panic!("Expected TypedTag, got {:?}", q2);
        }

        // With spaces: parsed as set AND operation
        let q3 = parse_nowarn("type:file & project:ttfm").unwrap();
        if let QueryNode::And(_) = q3 {
            // OK
        } else {
            panic!("Expected And, got {:?}", q3);
        }

        // With spaces: parsed as set OR operation
        let q4 = parse_nowarn("extension:rs | extension:txt").unwrap();
        if let QueryNode::Or(_) = q4 {
            // OK
        } else {
            panic!("Expected Or, got {:?}", q4);
        }
    }

    #[test]
    fn test_pest_grammar_complex_math() {
        // Multi-level math and negative numbers
        let q = "(size: - -100) :> (width: * (height: / 2))";
        parse_nowarn(q)
            .map_err(|e| panic!("Failed to parse math query '{}': {}", q, e))
            .unwrap();
    }

    #[test]
    fn test_query_to_sql_ranking() {
        use crate::db::Src;
        use crate::query::lens_resolver::Resolver;
        use crate::query::sql::{BuildPick, PickNode};
        use sea_query::PostgresQueryBuilder;
        let resolver =
            Resolver::new_nowarn("extension:rs", &TagRegistry::with_standard())
                .unwrap();
        let sql = PickNode::new(
            &Src::OneView,
            &resolver.resolved_query,
            &resolver.definition_storage,
        )
        .build_pick()
        .to_string(PostgresQueryBuilder);

        assert!(
            sql.contains("\"rank\""),
            "SQL should select rank column: {}",
            sql
        );
        assert!(
            sql.contains("\"item_id\""),
            "SQL should select item_id column: {}",
            sql
        );
        assert!(
            sql.contains("\"item_kind\""),
            "SQL should select item_kind column: {}",
            sql
        );
    }

    #[test]
    fn test_query_to_sql_and_precedence() {
        use crate::db::Src;
        use crate::query::lens_resolver::Resolver;
        use crate::query::sql::{BuildPick, PickNode};
        use sea_query::PostgresQueryBuilder;
        let resolver = Resolver::new_nowarn(
            "type:file & extension:rs",
            &TagRegistry::with_standard(),
        )
        .unwrap();
        let sql = PickNode::new(
            &Src::OneView,
            &resolver.resolved_query,
            &resolver.definition_storage,
        )
        .build_pick()
        .to_string(PostgresQueryBuilder);

        assert!(
            sql.contains("INTERSECT"),
            "AND query should use INTERSECT: {}",
            sql
        );
        assert!(
            sql.contains("\"rank\""),
            "Subqueries should select rank: {}",
            sql
        );
        assert!(
            sql.contains("\"item_kind\""),
            "Subqueries should select item_kind: {}",
            sql
        );
    }

    #[test]
    fn test_numeric_type_name_is_allowed() {
        assert!(
            parse_nowarn("123:foo").is_ok(),
            "Numeric-only type should parse"
        );

        assert!(
            parse_nowarn("\"123\":foo").is_ok(),
            "Quoted numeric type should pass"
        );

        assert!(
            parse_nowarn("type123:foo").is_ok(),
            "Alphanumeric type should pass"
        );
        assert!(
            parse_nowarn("123a:foo").is_ok(),
            "Type starting with numbers but containing non-digits should pass"
        );

        assert!(
            parse_nowarn("50:<").is_err(),
            "Invalid fragment '50:<' should fail"
        );

        assert!(
            parse_nowarn("size:50:<").is_err(),
            "Tag with invalid stuck operator suffix should fail"
        );

        assert!(
            parse_nowarn("50 :< size:").is_ok(),
            "Valid label comparison '50 :< size:' should pass"
        );
    }
}
