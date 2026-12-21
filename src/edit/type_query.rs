use super::glob_capture::{glob_captures, lex, Atom};
use super::parse::{build_leaf, EditParser, EditQueryLeaf, Rule};
use crate::types::{SType, TagType, TypedTag};
use anyhow::{anyhow, bail, Result};
use pest::iterators::Pair;
use pest::Parser;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeQuery {
    Pattern {
        tag_type: String,
        label: Option<String>,
    },
    Union(Box<TypeQuery>, Box<TypeQuery>),
    Difference(Box<TypeQuery>, Box<TypeQuery>),
}

fn fits(pattern: &str, text: &str) -> bool {
    glob_captures(pattern, text).is_some()
}

fn literal_type_name(pattern: &str) -> Option<String> {
    let mut name = String::new();
    for atom in lex(pattern) {
        let Atom::Ch(c) = atom else {
            return None;
        };
        name.push(c);
    }
    Some(name)
}

fn is_explicit_only(tag: &TypedTag) -> bool {
    tag.tag_type() == TagType::Base(SType::Name)
}

impl TypeQuery {
    pub fn parse(query: &str) -> Result<Self> {
        let pair = EditParser::parse(Rule::type_query, query)
            .map_err(|e| {
                anyhow!(
                    "TypeQuery takes types joined by ` | `, ` - ` and `()`: {query:?}\n{e}"
                )
            })?
            .next()
            .unwrap();
        let set = pair
            .into_inner()
            .find(|p| p.as_rule() == Rule::type_set)
            .unwrap();
        Self::build_set(set)
    }

    fn build_set(pair: Pair<Rule>) -> Result<Self> {
        let mut inner = pair.into_inner();
        let mut acc = Self::build_term(inner.next().unwrap())?;
        while let (Some(op), Some(term)) = (inner.next(), inner.next()) {
            let rhs = Box::new(Self::build_term(term)?);
            acc = match op.as_str() {
                "|" => Self::Union(Box::new(acc), rhs),
                _ => Self::Difference(Box::new(acc), rhs),
            };
        }
        Ok(acc)
    }

    fn build_term(pair: Pair<Rule>) -> Result<Self> {
        let inner = pair.into_inner().next().unwrap();
        if inner.as_rule() == Rule::type_set {
            return Self::build_set(inner);
        }
        let mut leaves = inner
            .into_inner()
            .map(build_leaf)
            .collect::<Result<Vec<_>>>()?
            .into_iter();
        let (tag_type, label) = (leaves.next().unwrap(), leaves.next());
        if tag_type.has_braced()
            || label.as_ref().is_some_and(EditQueryLeaf::has_braced)
        {
            bail!("captures cannot be used in TypeQuery");
        }
        Ok(Self::Pattern {
            tag_type: tag_type.render(),
            label: label.map(|l| l.render()),
        })
    }

    pub fn matches(&self, tag: &TypedTag) -> bool {
        self.matches_mode(tag, is_explicit_only(tag))
    }

    fn matches_mode(&self, tag: &TypedTag, require_literal: bool) -> bool {
        match self {
            Self::Pattern { tag_type, label } => {
                let ty = tag.tag_type();
                let name = ty.as_str();
                let type_ok = if require_literal {
                    literal_type_name(tag_type).is_some_and(|n| n == name)
                } else {
                    fits(tag_type, name)
                };
                type_ok && label.as_ref().is_none_or(|l| fits(l, &tag.as_str()))
            }
            Self::Union(a, b) => {
                a.matches_mode(tag, require_literal)
                    || b.matches_mode(tag, require_literal)
            }
            Self::Difference(a, b) => {
                a.matches_mode(tag, require_literal)
                    && !b.matches_mode(tag, false)
            }
        }
    }

    pub fn may_select(&self, ty: SType) -> bool {
        match self {
            Self::Pattern { tag_type, .. } => fits(tag_type, ty.as_str()),
            Self::Union(a, b) => a.may_select(ty) || b.may_select(ty),
            Self::Difference(a, b) => a.may_select(ty) && !b.covers(ty),
        }
    }

    fn covers(&self, ty: SType) -> bool {
        match self {
            Self::Pattern { tag_type, label } => {
                label.is_none() && fits(tag_type, ty.as_str())
            }
            Self::Union(a, b) => a.covers(ty) || b.covers(ty),
            Self::Difference(a, b) => a.covers(ty) && !b.may_select(ty),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_queries_select_tags() {
        let picks = |q: &str, t: &str, l: &str| {
            TypeQuery::parse(q).unwrap().matches(&TypedTag::new(t, l))
        };
        assert!(picks("*:", "project", "A"));
        assert!(!picks("*: - path:", "path", "/a"));
        assert!(!picks("*: - (path: | itemfile:)", "itemfile", "/a"));
        assert!(
            !picks("project: - project:A", "project", "A")
                && picks("project: - project:A", "project", "B")
        );
        assert!(picks("*: - project: | project:A", "project", "A"));
        assert!(!picks(
            "*: - (project: | filelink:File(2))",
            "filelink",
            "File(2)"
        ));
        assert!(
            picks("pro*:", "project", "A")
                && picks("memo:\"a b*\"", "memo", "a b c")
        );
        for bad in ["project", "*: & path:", "project:{1}", "*: -path:", ""] {
            assert!(TypeQuery::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn file_selection_is_known_before_searching() {
        let files =
            |q: &str| TypeQuery::parse(q).unwrap().may_select(SType::Path);
        assert!(files("*:") && files("path:") && files("path: - path:/a/*"));
        assert!(
            !files("project:")
                && !files("*: - path:")
                && !files("*: - (path: | itemfile:)")
        );
    }

    #[test]
    fn name_matches_only_when_specified_as_literal_type() {
        let picks = |q: &str, t: &str, l: &str| {
            TypeQuery::parse(q).unwrap().matches(&TypedTag::new(t, l))
        };
        for q in [
            "*:",
            "na*:",
            "nam?:",
            "[n]ame:",
            "*: - name:",
            "name: - *:",
            "name: - na*:",
        ] {
            assert!(!picks(q, "name", "alias"), "{q}");
        }
        for q in [
            "name:",
            "\"name\":",
            r"\name:",
            "*: | name:",
            "*: | name:al*",
        ] {
            assert!(picks(q, "name", "alias"), "{q}");
        }
        assert!(!picks("*: | name:al*", "name", "other"));
        assert!(!picks("*: | name: - name:alias", "name", "alias"));
        assert!(picks("*: | name: - name:alias", "name", "other"));
        assert!(picks("*: | name:", "project", "A"));
    }
}
