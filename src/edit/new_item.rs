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
        item_kind: ItemKind::Note,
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
        return Ok(((blank(Origin::File), Some(query)), FsPlan::default()));
    }
    let needs_path = |n: &&EditQueryNode| match strategy_of(registry, n) {
        Some(EditStrategy::Relocate) => true,
        Some(EditStrategy::SetFileAttr) => !target.copies_file,
        _ => false,
    };
    if let Some(node) = query.nodes.iter().find(needs_path) {
        bail!(
            "'{}' needs a file at a path; write `new::<path>`",
            node.tag_type.value()
        );
    }
    if !target.copies_file {
        let nodes = with_provisional_name(query.nodes);
        return Ok((
            (blank(Origin::User), Some(EditQuery { nodes })),
            FsPlan::default(),
        ));
    }
    let (attrs, nodes): (Vec<_>, Vec<_>) =
        query.nodes.into_iter().partition(|n| {
            strategy_of(registry, n) == Some(EditStrategy::SetFileAttr)
        });
    let item = blank(Origin::File);
    let filename = label_of(&nodes, SType::Name)
        .map_or(PROVISIONAL_NAME.to_string(), EditQueryLeaf::value);
    let request = CreateRequest {
        item: item.id,
        source: CreateSource::Content(String::new()),
        place: Place::Itemfile(filename),
        members: vec![],
        carried: vec![],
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
