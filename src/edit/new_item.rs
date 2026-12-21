use super::fs_operate::{
    self, CreateRequest, CreateSource, FsAttr, FsCreate, FsPlan, Place,
};
use super::new_target::{provisional_name, NewTarget, PROVISIONAL_NAME};
use super::parse::{EditQuery, EditQueryLeaf, EditQueryNode, LeafPart};
use super::search_and_apply_captures::{
    braced_parts, reject_glob, resolve_refs,
};
use super::static_tag_types;
use crate::db::Store;
use crate::response::Item;
use crate::search::eval::escape_glob_literal;
use crate::tag::{EditStrategy, TagRegistry};
use crate::types::{
    Bitical, Intrinsic, ItemId, ItemKind, Origin, Rank, SType, TagType, Tags,
    TypedTag,
};
use anyhow::{bail, Result};

pub(super) fn blank(origin: Origin) -> Item {
    let id = match origin {
        Origin::File => ItemId::new_volatile().settle(Origin::File),
        _ => ItemId::new_volatile(),
    };
    Item {
        id,
        item_kind: ItemKind::Item,
        representative: vec![].into(),
        rank: Rank::default(),
        intrinsic: Intrinsic::default(),
        tags: Tags::new(),
        item_count: None,
    }
}

pub(super) fn node_of(tag: &TypedTag) -> EditQueryNode {
    let leaf = |text: &str, quoted| EditQueryLeaf {
        parts: vec![LeafPart::Text(escape_glob_literal(text))],
        quoted,
    };
    let quoted = matches!(tag.value(), Bitical::String(_));
    EditQueryNode {
        tag_type: leaf(tag.tag_type().as_str(), false),
        label: Some(leaf(&tag.as_str(), quoted)),
    }
}

fn label_of<'a>(
    nodes: &'a [EditQueryNode],
    tag_type: SType,
) -> Option<&'a EditQueryLeaf> {
    nodes
        .iter()
        .find(|n| n.tag_type.value() == tag_type.as_str())
        .and_then(|n| n.label.as_ref())
}

fn with_provisional_name(mut nodes: Vec<EditQueryNode>) -> Vec<EditQueryNode> {
    if label_of(&nodes, SType::Name).is_none() {
        nodes.push(node_of(&provisional_name()));
    }
    nodes
}

fn strategy_of(
    registry: &TagRegistry,
    node: &EditQueryNode,
) -> Option<EditStrategy> {
    registry
        .edit_of(&node.tag_type.value().into())
        .ok()
        .map(|e| e.strategy())
}

fn created_attr(
    registry: &TagRegistry,
    created: &FsCreate,
    node: &EditQueryNode,
) -> Result<FsAttr> {
    let tag_type = TagType::from(node.tag_type.value());
    let Some(leaf) = &node.label else {
        bail!("'{tag_type}' needs a value")
    };
    let label = registry
        .edit_of(&tag_type)?
        .validate(&leaf.value(), leaf.quoted)?;
    Ok(FsAttr {
        item: created.item,
        from: created.to.clone(),
        attr: fs_operate::file_attr_of(&tag_type, &label, registry)?,
        is_itemfile: true,
    })
}

pub(super) fn prepare(
    store: &Store,
    registry: &TagRegistry,
    target: NewTarget,
    parsed: Option<EditQuery>,
) -> Result<((Item, Option<EditQuery>), FsPlan)> {
    if target.braced().next().is_some() {
        bail!("captures in `new::` are only available in decal");
    }
    let mut query = parsed.unwrap_or(EditQuery { nodes: vec![] });
    resolve_refs(braced_parts(&query), 0)?;
    reject_glob(&query)?;
    if let Some(path) = target.path {
        query.nodes.push(EditQueryNode {
            tag_type: node_of(&TypedTag::new(SType::Path, "")).tag_type,
            label: Some(path),
        });
    }
    fs_operate::check_location_tag(&static_tag_types(Some(&query)), registry)?;
    if label_of(&query.nodes, SType::Path).is_some() {
        if query.nodes.iter().any(|n| {
            fs_operate::is_itemfile_edit_type(&TagType::from(
                n.tag_type.value().as_str(),
            ))
        }) {
            bail!("cannot combine 'path:' and 'itemdata:' / 'itemfile_type:'");
        }
        return Ok(((blank(Origin::File), Some(query)), FsPlan::default()));
    }
    let has_itemdata = label_of(&query.nodes, SType::Itemdata).is_some();
    let has_itemfile_type =
        label_of(&query.nodes, SType::ItemfileType).is_some();
    let needs_path = |n: &&EditQueryNode| match strategy_of(registry, n) {
        Some(EditStrategy::Relocate) => true,
        Some(EditStrategy::SetFileAttr) => !target.copies_file && !has_itemdata,
        _ => false,
    };
    if let Some(node) = query.nodes.iter().find(needs_path) {
        bail!(
            "'{}' needs a file at a path; write `new::<path>`",
            node.tag_type.value()
        );
    }
    if has_itemfile_type && !target.copies_file && !has_itemdata {
        bail!(
            "'itemfile_type:' requires an itemfile; \
             write `new:::` or include `itemdata:`"
        );
    }
    if !target.copies_file && !has_itemdata {
        let nodes = with_provisional_name(query.nodes);
        return Ok((
            (blank(Origin::User), Some(EditQuery { nodes })),
            FsPlan::default(),
        ));
    }
    let mut attrs = Vec::new();
    let mut itemdata_nodes = Vec::new();
    let mut nodes = Vec::new();
    for n in query.nodes {
        let tt = TagType::from(n.tag_type.value().as_str());
        if fs_operate::is_itemfile_edit_type(&tt) {
            itemdata_nodes.push(n);
            continue;
        }
        match strategy_of(registry, &n) {
            Some(EditStrategy::SetFileAttr) => attrs.push(n),
            _ => nodes.push(n),
        }
    }
    let (source, is_gztext) =
        extract_itemdata_source(registry, &itemdata_nodes)?;
    let item = blank(Origin::File);
    let filename = label_of(&nodes, SType::Name)
        .map_or(PROVISIONAL_NAME.to_string(), EditQueryLeaf::value);
    let request = CreateRequest {
        item: item.id,
        source,
        place: Place::Itemfile(filename),
        members: vec![],
        carried: vec![],
        is_gztext,
    };
    let mut plan = fs_operate::plan_creates(store, registry, vec![request])?;
    for (created, node) in plan
        .creates
        .iter()
        .flat_map(|c| attrs.iter().map(move |n| (c, n)))
    {
        plan.attrs.push(created_attr(registry, created, node)?);
    }
    Ok(((item, Some(EditQuery { nodes })), plan))
}

fn extract_itemdata_source(
    registry: &TagRegistry,
    itemdata_nodes: &[EditQueryNode],
) -> Result<(CreateSource, bool)> {
    let mut itemdata_val: Option<String> = None;
    let mut is_gztext: Option<bool> = None;
    for n in itemdata_nodes {
        let tag_type = TagType::from(n.tag_type.value());
        let Some(leaf) = &n.label else {
            bail!("'{tag_type}' needs a value");
        };
        let label = registry
            .edit_of(&tag_type)?
            .validate(&leaf.value(), leaf.quoted)?;
        match tag_type {
            TagType::Base(SType::Itemdata) => {
                if itemdata_val.is_some() {
                    bail!("tag type 'itemdata' is specified multiple times");
                }
                itemdata_val = Some(label.as_str());
            }
            TagType::Base(SType::ItemfileType) => {
                if is_gztext.is_some() {
                    bail!(
                        "tag type 'itemfile_type' is specified multiple times"
                    );
                }
                is_gztext = Some(label.as_str() == "gztext");
            }
            _ => bail!("unsupported itemdata tag type '{tag_type}'"),
        }
    }
    let gz = is_gztext.unwrap_or(false);
    let body = itemdata_val.unwrap_or_default();
    let source = if gz {
        CreateSource::Bytes(crate::itemdata::compress_gz(&body)?)
    } else {
        CreateSource::Content(body)
    };
    Ok((source, gz))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::parse::parse_edit_query;
    use crate::edit::QueryType;
    use crate::itemdata::{read_itemdata, MAX_ITEMDATA_BYTES};

    fn parse_itemdata_nodes(reg: &TagRegistry, q: &str) -> Vec<EditQueryNode> {
        let parsed = parse_edit_query(q, QueryType::Tag, reg).unwrap();
        parsed
            .nodes
            .into_iter()
            .filter(|n| {
                fs_operate::is_itemfile_edit_type(&TagType::from(
                    n.tag_type.value().as_str(),
                ))
            })
            .collect()
    }

    #[test]
    fn extract_itemdata_source_routes_through_edit_validate() {
        let reg = TagRegistry::with_standard();

        let (src, gz) = extract_itemdata_source(
            &reg,
            &parse_itemdata_nodes(&reg, r#"itemdata:"hello""#),
        )
        .unwrap();
        assert_eq!(src, CreateSource::Content("hello".into()));
        assert!(!gz);

        let (src, gz) = extract_itemdata_source(
            &reg,
            &parse_itemdata_nodes(
                &reg,
                r#"itemdata:"hello" itemfile_type:gztext"#,
            ),
        )
        .unwrap();
        assert!(gz);
        let CreateSource::Bytes(bytes) = src else {
            panic!("expected gzip bytes");
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt.gz");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            read_itemdata(&path, true, MAX_ITEMDATA_BYTES).unwrap(),
            "hello"
        );

        let err = extract_itemdata_source(
            &reg,
            &parse_itemdata_nodes(&reg, "itemfile_type:binary"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("itemfile_type:binary"), "{err}");

        let err = extract_itemdata_source(
            &reg,
            &parse_itemdata_nodes(&reg, "itemfile_type:bogus"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid itemfile_type"), "{err}");

        let err = extract_itemdata_source(
            &reg,
            &parse_itemdata_nodes(&reg, "itemdata:\"a\0b\""),
        )
        .unwrap_err();
        assert!(err.to_string().contains("NUL"), "{err}");

        let mut dup_data = parse_itemdata_nodes(&reg, r#"itemdata:"a""#);
        dup_data.extend(parse_itemdata_nodes(&reg, r#"itemdata:"b""#));
        assert!(extract_itemdata_source(&reg, &dup_data).is_err());

        let mut dup_type = parse_itemdata_nodes(&reg, "itemfile_type:text");
        dup_type.extend(parse_itemdata_nodes(&reg, "itemfile_type:gztext"));
        assert!(extract_itemdata_source(&reg, &dup_type).is_err());
    }
}
