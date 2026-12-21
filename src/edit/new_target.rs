use super::parse::{build_leaf, strip_braces, EditParser, EditQueryLeaf, Rule};
use super::search_and_apply_captures::reject_glob_leaf;
use crate::types::{SType, TypedTag};
use anyhow::{anyhow, bail, Result};
use pest::Parser;

pub const PROVISIONAL_NAME: &str = "_new_ttfm_item";

pub fn provisional_name() -> TypedTag {
    TypedTag::new(SType::Name, PROVISIONAL_NAME)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTarget {
    pub group: Option<String>,
    pub copies_file: bool,
    pub path: Option<EditQueryLeaf>,
}

fn looks_like_new(query: &str) -> bool {
    let Some(rest) = query.strip_prefix("new") else {
        return false;
    };
    let rest = match rest.strip_prefix('{') {
        Some(inner) => inner.split_once('}').map_or("", |(_, r)| r),
        None => rest,
    };
    rest.starts_with("::")
}

impl NewTarget {
    pub fn parse(query: &str) -> Result<Option<Self>> {
        let query = query.trim();
        if !looks_like_new(query) {
            return Ok(None);
        }
        let pair = EditParser::parse(Rule::new_target, query)
            .map_err(|e| {
                anyhow!(
                    "write only `new::` with an optional path, and quote a path that has spaces or symbols: {query:?}\n{e}"
                )
            })?
            .next()
            .unwrap();
        let mut target = Self {
            group: None,
            copies_file: false,
            path: None,
        };
        for part in pair.into_inner() {
            match part.as_rule() {
                Rule::braced => {
                    target.group = Some(strip_braces(part.as_str()))
                }
                Rule::new_mark => target.copies_file = part.as_str() == ":::",
                Rule::label_tpl => {
                    let path = build_leaf(part)?;
                    reject_glob_leaf(&path)?;
                    target.path = Some(path);
                }
                _ => {}
            }
        }
        if target.group.is_some() && target.path.is_some() {
            bail!("`new{{n}}` takes no path; write the capture inside the path instead: {query:?}");
        }
        Ok(Some(target))
    }

    pub fn braced(&self) -> impl Iterator<Item = &str> {
        self.group
            .as_deref()
            .into_iter()
            .chain(self.path.iter().flat_map(EditQueryLeaf::braced))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_targets_are_told_apart() {
        let parse = |q: &str| NewTarget::parse(q).unwrap().unwrap();
        assert_eq!(
            parse("new::"),
            NewTarget {
                group: None,
                copies_file: false,
                path: None
            }
        );
        assert!(parse("new:::").copies_file);
        assert_eq!(parse(" new::/a/b.txt ").path.unwrap().value(), "/a/b.txt");
        assert_eq!(
            parse("new:::\"/a/b (1).txt\"").path.unwrap().value(),
            "/a/b (1).txt"
        );
        assert_eq!(parse("new{2}:::").group.as_deref(), Some("2"));
        assert_eq!(
            parse("new:::/to/{1}.txt").braced().collect::<Vec<_>>(),
            ["1"]
        );
        for q in ["newest:a", "new:a", "project:new::", "news::"] {
            assert!(NewTarget::parse(q).unwrap().is_none(), "{q}");
        }
        for q in [
            "new:: & a:b",
            "new::/a b",
            "new{1}::/a",
            "new::::",
            "new::/a/*.txt",
            "new:::\"/a/?.txt\"",
        ] {
            assert!(NewTarget::parse(q).is_err(), "{q}");
        }
    }
}
