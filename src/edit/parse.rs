use super::data_source::{decode, DataSource};
use super::{EditStrategy, QueryType};
use crate::query::parser::{unescape_glob_string, unescape_string};
use crate::tag::TagRegistry;
use crate::types::SType;
use crate::util::drop_glob_escapes;
use anyhow::{anyhow, bail, Result};
use pest::iterators::Pair;
use pest::Parser;
use pest_derive::Parser;
use std::collections::HashSet;
use std::fmt;

#[derive(Parser)]
#[grammar = "query/lexical.pest"]
#[grammar = "edit/edit_query.pest"]
pub(super) struct EditParser;

// Text はメタ文字前の `\` を保持したまま持つ（クォート内外を問わない。
// `*` はクォートを貫通するので、リテラルかどうかは `\` の有無でしか判らない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafPart {
    Text(String),
    Braced(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditQueryLeaf {
    pub parts: Vec<LeafPart>,
    pub quoted: bool,
}

impl EditQueryLeaf {
    /// 既定の読み方。Braced は波括弧ごとリテラルに書き戻す。`\` は保持。
    pub fn render(&self) -> String {
        self.parts
            .iter()
            .map(|p| match p {
                LeafPart::Text(s) => s.clone(),
                LeafPart::Braced(s) => format!("{{{s}}}"),
            })
            .collect()
    }

    /// 値としての読み方。メタ文字前の `\` を落とす。
    pub fn value(&self) -> String {
        drop_glob_escapes(&self.render())
    }

    pub fn has_braced(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, LeafPart::Braced(_)))
    }

    pub fn braced(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|p| match p {
            LeafPart::Braced(s) => Some(s.as_str()),
            LeafPart::Text(_) => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditQueryNode {
    pub tag_type: EditQueryLeaf,
    pub label: Option<EditQueryLeaf>,
    pub source: Option<DataSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditQuery {
    pub nodes: Vec<EditQueryNode>,
}

impl EditQuery {
    /// The source of contents that have to be read before planning.
    pub fn pending_source(&self) -> Option<&DataSource> {
        let mut sources = self.nodes.iter().filter_map(|n| n.source.as_ref());
        sources.find(|s| s.is_pending())
    }

    /// Puts `read` in place of the pending source.
    pub fn with_read(mut self, read: &DataSource) -> Self {
        for source in self.nodes.iter_mut().filter_map(|n| n.source.as_mut()) {
            if source.is_pending() {
                *source = read.clone();
            }
        }
        self
    }
}

impl fmt::Display for EditQueryNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.tag_type.render())?;
        if let Some(label) = &self.label {
            write!(f, "{}", label.render())?;
        }
        Ok(())
    }
}

pub(super) fn strip_braces(s: &str) -> String {
    s[1..s.len() - 1].to_string()
}

fn build_unquoted_part(pair: Pair<Rule>) -> Result<LeafPart> {
    match pair.as_rule() {
        Rule::braced => Ok(LeafPart::Braced(strip_braces(pair.as_str()))),
        Rule::item_id_literal => Ok(LeafPart::Text(pair.as_str().to_string())),
        Rule::identifier | Rule::unquoted_tag_string => {
            Ok(LeafPart::Text(unescape_glob_string(pair.as_str())?))
        }
        r => Err(anyhow!("unexpected rule in unquoted template part: {r:?}")),
    }
}

fn build_quoted_part(pair: Pair<Rule>) -> Result<LeafPart> {
    match pair.as_rule() {
        Rule::braced_d | Rule::braced_s => {
            Ok(LeafPart::Braced(strip_braces(pair.as_str())))
        }
        Rule::escape | Rule::text_d | Rule::text_s | Rule::lbrace => {
            Ok(LeafPart::Text(unescape_string(pair.as_str())?))
        }
        r => Err(anyhow!("unexpected rule in quoted template part: {r:?}")),
    }
}

// pair: type_tpl | label_tpl
pub(super) fn build_leaf(pair: Pair<Rule>) -> Result<EditQueryLeaf> {
    let mut inner = pair.into_inner();
    let Some(first) = inner.next() else {
        return Ok(EditQueryLeaf {
            parts: vec![],
            quoted: false,
        });
    };
    if first.as_rule() == Rule::quoted_tpl {
        let parts = first
            .into_inner()
            .map(build_quoted_part)
            .collect::<Result<Vec<_>>>()?;
        return Ok(EditQueryLeaf {
            parts,
            quoted: true,
        });
    }
    let mut parts = vec![build_unquoted_part(first)?];
    for p in inner {
        parts.push(build_unquoted_part(p)?);
    }
    Ok(EditQueryLeaf {
        parts,
        quoted: false,
    })
}

// pair: itemdata_tpl
fn build_itemdata(pair: Pair<Rule>) -> Result<EditQueryNode> {
    let mut inner = pair.into_inner();
    let tag_type = EditQueryLeaf {
        parts: vec![LeafPart::Text(inner.next().unwrap().as_str().to_string())],
        quoted: false,
    };
    let takes_file = inner.next().unwrap().as_rule() == Rule::file_mark;
    let (source, label) = match (takes_file, inner.next()) {
        (true, None) => (DataSource::Stdin, None),
        (true, Some(path)) => (DataSource::File, Some(build_leaf(path)?)),
        (false, None) => (DataSource::BinaryEditor, None),
        (false, Some(p)) if p.as_rule() == Rule::encoded => {
            let mut parts = p.into_inner().map(|p| p.as_str());
            let (encoding, body) =
                (parts.next().unwrap(), parts.next().unwrap());
            (DataSource::Bytes(decode(encoding, body)?), None)
        }
        (false, Some(_)) => bail!(
            "'itemdata::' needs `itemdata::base64(...)` or `itemdata::hex(...)`; \
             use `itemdata:::` to read a file or stdin"
        ),
    };
    Ok(EditQueryNode {
        tag_type,
        label,
        source: Some(source),
    })
}

const META_TYPES: [&str; 3] = ["type", "label", "tag"];

// 未登録型は既定 Append で許可。登録済みかつ edit() が None のときだけ Forbidden。
fn is_forbidden(reg: &TagRegistry, name: &str) -> bool {
    reg.get(name).is_some_and(|f| f.edit().is_none())
}

// 型・ラベルとも波括弧を含まない静的な指定だけを対象に、Replace 型が同じ型名で
// 複数指定されていないかを見る。データ起因の多値（`{n}` を含む指定）は confirm 側の担当。
fn reject_static_multi_literal(
    nodes: &[EditQueryNode],
    reg: &TagRegistry,
) -> Result<()> {
    let mut seen: HashSet<String> = HashSet::new();
    for n in nodes {
        if n.tag_type.has_braced() {
            continue;
        }
        if n.label.is_none() && n.source.is_none() {
            continue;
        }
        if n.label.as_ref().is_some_and(EditQueryLeaf::has_braced) {
            continue;
        }
        let name = n.tag_type.value();
        let strategy =
            reg.get(&name).and_then(|f| f.edit()).map(|e| e.strategy());
        if strategy != Some(EditStrategy::Replace) {
            continue;
        }
        if !seen.insert(name.clone()) {
            bail!(
                "tag type '{name}' is specified multiple times with \
                 static values (ambiguous Replace)"
            );
        }
    }
    Ok(())
}

pub fn parse_edit_query(
    q: &str,
    qt: QueryType,
    reg: &TagRegistry,
) -> Result<EditQuery> {
    let mut pairs = EditParser::parse(Rule::edit_query, q)
        .map_err(|e| anyhow!("invalid edit query {q:?}: {e}"))?;
    let edit_query_pair = pairs.next().unwrap();

    let mut nodes = Vec::new();
    for tag_tpl_pair in edit_query_pair.into_inner() {
        if tag_tpl_pair.as_rule() != Rule::tag_tpl {
            continue;
        }
        let mut inner = tag_tpl_pair.into_inner();
        let first = inner.next().unwrap();
        if first.as_rule() == Rule::itemdata_tpl {
            nodes.push(build_itemdata(first)?);
            continue;
        }
        let tag_type = build_leaf(first)?;
        let label = inner.next().map(build_leaf).transpose()?;
        nodes.push(EditQueryNode {
            tag_type,
            label,
            source: None,
        });
    }

    for n in &mut nodes {
        if n.tag_type.has_braced() {
            continue;
        }
        let name = n.tag_type.value();
        if name.is_empty() {
            bail!("empty tag type in EditQuery");
        }
        if META_TYPES.contains(&name.as_str()) {
            bail!("'{name}' is a meta type and cannot be used as a literal type in EditQuery");
        }
        if is_forbidden(reg, &name) {
            bail!(
                "tag type '{name}' is registered but not editable (Forbidden)"
            );
        }
        if qt == QueryType::Untag && n.source.is_some() {
            bail!(
                "'itemdata::' and 'itemdata:::' supply contents and only \
                 work in `tag`; quote the value to match a text, \
                 like itemdata:\"::text\""
            );
        }
        if qt == QueryType::Tag && n.label.is_none() && n.source.is_none() {
            if name != SType::Itemdata.as_str() {
                bail!("Projection '{name}:' is not allowed in EditQuery (Tag direction)");
            }
            n.source = Some(DataSource::TextEditor);
        }
    }

    reject_static_multi_literal(&nodes, reg)?;

    Ok(EditQuery { nodes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(q: &str) -> EditQueryNode {
        parse_edit_query(q, QueryType::Tag, &TagRegistry::with_standard())
            .unwrap()
            .nodes
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn an_item_id_needs_no_quotes() {
        let leaf = node("filelink:File(2) project:A").label.unwrap();
        assert_eq!((leaf.value(), leaf.quoted), ("File(2)".to_string(), false));
    }

    #[test]
    fn space_and_piped_separators_are_same() {
        let reg = TagRegistry::with_standard();
        let a =
            parse_edit_query("project:a note:b", QueryType::Tag, &reg).unwrap();
        let b = parse_edit_query("project:a | note:b", QueryType::Tag, &reg)
            .unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn pipe_without_trailing_space_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("project:a |note:b", QueryType::Tag, &reg)
            .is_err());
    }

    #[test]
    fn spaced_ampersand_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("project:a & note:b", QueryType::Tag, &reg)
            .is_err());
    }

    #[test]
    fn unspaced_pipe_and_ampersand_are_part_of_label() {
        let n = node("project:x&y|z");
        assert_eq!(n.label.unwrap().value(), "x&y|z");
    }

    #[test]
    fn unquoted_backslash_escape_drops_the_backslash() {
        let n = node("note:x\\ y");
        assert_eq!(n.label.unwrap().render(), "x y");
    }

    #[test]
    fn glob_escape_survives_until_value() {
        let leaf = node("note:my\\*file").label.unwrap();
        assert_eq!(leaf.render(), "my\\*file");
        assert_eq!(leaf.value(), "my*file");
    }

    #[test]
    fn quoted_glob_escape_survives_too() {
        let leaf = node("note:\"my\\*file\"").label.unwrap();
        assert!(leaf.quoted);
        assert_eq!(leaf.render(), "my\\*file");
        assert_eq!(leaf.value(), "my*file");
    }

    #[test]
    fn braced_inside_quotes_is_a_braced_part() {
        let leaf = node("note:\"a{1}b\"").label.unwrap();
        assert!(leaf
            .parts
            .iter()
            .any(|p| *p == LeafPart::Braced("1".to_string())));
    }

    #[test]
    fn escaped_brace_inside_quotes_is_text() {
        let leaf = node("note:\"a\\{1}b\"").label.unwrap();
        assert!(!leaf.has_braced());
        assert_eq!(leaf.render(), "a{1}b");
    }

    #[test]
    fn non_numeric_braced_parses_successfully() {
        let leaf = node("note:{abc}").label.unwrap();
        assert!(leaf
            .parts
            .iter()
            .any(|p| *p == LeafPart::Braced("abc".to_string())));
    }

    #[test]
    fn unclosed_brace_inside_quotes_is_text() {
        let leaf = node("note:\"a{b\"").label.unwrap();
        assert!(!leaf.has_braced());
        assert_eq!(leaf.render(), "a{b");
    }

    #[test]
    fn bare_unclosed_brace_unquoted_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("note:a{b", QueryType::Tag, &reg).is_err());
    }

    #[test]
    fn label_splits_into_text_and_braced_parts() {
        let leaf = node("note:abc{1}def").label.unwrap();
        assert_eq!(
            leaf.parts,
            vec![
                LeafPart::Text("abc".to_string()),
                LeafPart::Braced("1".to_string()),
                LeafPart::Text("def".to_string()),
            ]
        );
    }

    #[test]
    fn braced_in_type_position_parses() {
        let n = node("{1}:val");
        assert!(n.tag_type.has_braced());
        assert_eq!(n.label.unwrap().value(), "val");
    }

    #[test]
    fn quoted_leaf_keeps_quoted_flag() {
        let n = node("note:\"hello\"");
        assert!(n.label.unwrap().quoted);
        let n2 = node("note:hello");
        assert!(!n2.label.unwrap().quoted);
    }

    #[test]
    fn render_writes_braced_back_as_literal() {
        let leaf = node("note:{1}").label.unwrap();
        assert_eq!(leaf.render(), "{1}");
    }

    #[test]
    fn forbidden_type_without_braced_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("size:100", QueryType::Tag, &reg).is_err());
    }

    #[test]
    fn unregistered_custom_type_is_accepted() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("myproj:foo", QueryType::Tag, &reg).is_ok());
    }

    #[test]
    fn meta_type_without_braced_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("tag:foo", QueryType::Tag, &reg).is_err());
    }

    #[test]
    fn empty_type_without_braced_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(parse_edit_query("\"\":val", QueryType::Tag, &reg).is_err());
    }

    #[test]
    fn static_multi_literal_on_replace_type_is_error() {
        let reg = TagRegistry::with_standard();
        assert!(
            parse_edit_query("name:a name:b", QueryType::Tag, &reg).is_err()
        );
    }

    #[test]
    fn itemdata_sources_are_told_apart() {
        use DataSource::*;
        for (q, source, label) in [
            ("itemdata:x", None, Some("x")),
            ("itemdata:\"::x\"", None, Some("::x")),
            ("itemdata:\"\"", None, Some("")),
            ("itemdata:", Some(TextEditor), None),
            ("\"itemdata\":", Some(TextEditor), None),
            ("itemdata::", Some(BinaryEditor), None),
            ("itemdata:::", Some(Stdin), None),
            ("itemdata:::/a/b.png", Some(File), Some("/a/b.png")),
            ("itemdata:::\"/a b/{1}\"", Some(File), Some("/a b/{1}")),
            (
                "itemdata::base64(aGk=)",
                Some(Bytes(b"hi".as_slice().into())),
                None,
            ),
            (
                "itemdata::base64( aG\nk )",
                Some(Bytes(b"hi".as_slice().into())),
                None,
            ),
            ("itemdata::base64()", Some(Bytes([].into())), None),
            (
                "itemdata::hex(6869)",
                Some(Bytes(b"hi".as_slice().into())),
                None,
            ),
            (
                "itemdata::hex( 8950 4E\n47 0d0A )",
                Some(Bytes(b"\x89PNG\r\n".as_slice().into())),
                None,
            ),
            ("itemdata::hex()", Some(Bytes([].into())), None),
            ("project:::x", None, Some("::x")),
        ] {
            for q in [q.to_string(), format!("{q} | memo:y")] {
                let n = node(&q);
                assert_eq!(n.source, source, "{q}");
                assert_eq!(n.label.map(|l| l.value()).as_deref(), label, "{q}");
            }
        }
    }

    #[test]
    fn unusable_itemdata_sources_are_explained() {
        let reg = TagRegistry::with_standard();
        for (q, qt, message) in [
            ("itemdata::foo", QueryType::Tag, "itemdata::base64(...)"),
            ("itemdata::/a/b", QueryType::Tag, "`itemdata:::`"),
            ("itemdata::oct(77)", QueryType::Tag, "'oct'"),
            ("itemdata::oct(77)", QueryType::Tag, "itemdata::hex(...)"),
            ("itemdata::hex(895)", QueryType::Tag, "\"895\" has 3 digits"),
            ("itemdata::hex(89 5)", QueryType::Tag, "\"5\" has 1 digits"),
            ("itemdata::hex(0x89)", QueryType::Tag, "\"x89\" is not hex"),
            ("itemdata::hex(89:50)", QueryType::Tag, "\":50\" is not hex"),
            ("itemdata::base64(a!)", QueryType::Tag, "invalid base64"),
            ("itemdata::", QueryType::Untag, "quote"),
            ("itemdata:::/a", QueryType::Untag, "quote"),
            ("itemdata: itemdata:::", QueryType::Tag, "multiple times"),
            ("project:", QueryType::Tag, "Projection"),
        ] {
            let err = parse_edit_query(q, qt, &reg).expect_err(q).to_string();
            assert!(err.contains(message), "{q}: {err}");
        }
        let untag = |q| parse_edit_query(q, QueryType::Untag, &reg).unwrap();
        for q in ["itemdata:", "itemdata:\"::foo\"", "itemdata:x"] {
            assert_eq!(untag(q).nodes[0].source, None, "{q}");
        }
    }
}
