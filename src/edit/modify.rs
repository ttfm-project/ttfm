use super::{
    data_source::DataSource,
    new_target::PROVISIONAL_NAME,
    parse::EditQuery,
    write::{DeleteTarget, TagOp, WriteAction},
    EditStrategy, QueryType,
};
use crate::response::Item;
use crate::tag::TagRegistry;
use crate::types::{ItemId, Label, Origin, SType, TagType, TypedTag};
use crate::util::DotOk;
use anyhow::{bail, Result};

// ──────────────────────────────────────────────
// 内部型
// ──────────────────────────────────────────────

// Tag/Untag と EditStrategy を組み合わせた解決済み編集指示。
// into_actions がすべての分岐を1段フラットマッチで担う。
enum Directive {
    Tag(TypedTag, EditStrategy),
    DeleteType(TagType),
    DeleteTag(TypedTag),
}

fn user_tags(item: &Item) -> impl Iterator<Item = &TypedTag> {
    item.tags
        .entries
        .iter()
        .filter(|e| e.origin == Origin::User)
        .map(|e| &e.typed_tag)
}

pub(super) fn is_transferable(
    registry: &TagRegistry,
    tag_type: &TagType,
) -> bool {
    registry.edit_of(tag_type).is_ok_and(|e| e.can_transfer())
}

pub(super) fn is_automatic_name(tag: &TypedTag) -> bool {
    tag.tag_type() == TagType::Base(SType::Name)
        && crate::itemdata::without_gz(&tag.as_str()) == PROVISIONAL_NAME
}

pub(super) fn carried_tags<'a>(
    item: &'a Item,
    registry: &'a TagRegistry,
) -> impl Iterator<Item = &'a TypedTag> {
    user_tags(item).filter(move |t| {
        let tag_type = t.tag_type();
        let is_kept = !matches!(tag_type, TagType::Base(_))
            || is_transferable(registry, &tag_type);
        is_kept && !is_automatic_name(t)
    })
}

fn append_actions(id: &ItemId, item: &Item, tag: TypedTag) -> Vec<WriteAction> {
    if user_tags(item).any(|t| *t == tag) {
        return vec![];
    }
    vec![WriteAction::Add {
        item: id.clone(),
        kind: item.item_kind,
        tags: vec![TagOp::Append(tag)],
    }]
}

impl Directive {
    // Tag/Untag × strategy の全分岐をここ1箇所で処理する。
    fn into_actions(
        self,
        id: &ItemId,
        item: &Item,
    ) -> Result<Vec<WriteAction>> {
        let target_type = match &self {
            Directive::Tag(tag, _) | Directive::DeleteTag(tag) => {
                tag.tag_type()
            }
            Directive::DeleteType(tag_type) => tag_type.clone(),
        };
        if super::fs_operate::is_itemfile_edit_type(&target_type) {
            bail!(
                "tag type '{}' requires fs_operate, not modify \
                 (plan contract violation)",
                target_type
            );
        }
        match self {
            Directive::Tag(tag, strategy) => {
                match effective_strategy(item, &tag.tag_type(), strategy) {
                    EditStrategy::Append => append_actions(id, item, tag),
                    EditStrategy::Replace => vec![
                        WriteAction::Delete {
                            item: id.clone(),
                            kind: item.item_kind,
                            tags: vec![DeleteTarget::Type(tag.tag_type())],
                        },
                        WriteAction::Add {
                            item: id.clone(),
                            kind: item.item_kind,
                            tags: vec![TagOp::Replace(tag)],
                        },
                    ],
                    EditStrategy::ModifyInjection => bail!(
                        "tag type '{}' cannot be set via EditQuery (ModifyInjection)",
                        tag.tag_type()
                    ),
                    EditStrategy::Relocate | EditStrategy::SetFileAttr => bail!(
                        "tag type '{}' requires fs_operate, not modify (plan contract violation)",
                        tag.tag_type()
                    ),
                    EditStrategy::RemoveOnly => bail!(
                        "tag type '{}' cannot be added, only removed (RemoveOnly)",
                        tag.tag_type()
                    ),
                }
            }
            Directive::DeleteType(tag_type) => {
                let deletes_item = tag_type == TagType::Base(SType::ItemId);
                (deletes_item
                    || user_tags(item).any(|t| t.tag_type() == tag_type))
                .then(|| WriteAction::Delete {
                    item: id.clone(),
                    kind: item.item_kind,
                    tags: vec![DeleteTarget::Type(tag_type)],
                })
                .into_iter()
                .collect()
            }
            Directive::DeleteTag(tag) => {
                if tag.tag_type() == TagType::Base(SType::ItemId) {
                    return matches_item_id(id, &tag.label)
                        .then(|| WriteAction::Delete {
                            item: id.clone(),
                            kind: item.item_kind,
                            tags: vec![DeleteTarget::Type(TagType::Base(
                                SType::ItemId,
                            ))],
                        })
                        .into_iter()
                        .collect::<Vec<_>>()
                        .to_ok();
                }
                user_tags(item)
                    .any(|t| *t == tag)
                    .then(|| WriteAction::Delete {
                        item: id.clone(),
                        kind: item.item_kind,
                        tags: vec![DeleteTarget::Tag(tag)],
                    })
                    .into_iter()
                    .collect()
            }
        }
        .to_ok()
    }
}

impl QueryType {
    fn to_directive(
        &self,
        tag_type: TagType,
        value: Option<Label>,
        strategy: EditStrategy,
        registry: &TagRegistry,
    ) -> Result<Directive> {
        match (self, value) {
            (QueryType::Tag, None) => bail!(
                "Projection '{}:' is not allowed in EditQuery (Tag direction)",
                tag_type.as_str()
            ),
            (QueryType::Tag, Some(v)) => {
                let tag = TypedTag::retag(tag_type, &v);
                Ok(Directive::Tag(tag, strategy))
            }
            (QueryType::Untag, None) => {
                check_untag_allowed(&tag_type, registry)?;
                Ok(Directive::DeleteType(tag_type))
            }
            (QueryType::Untag, Some(v)) => {
                check_untag_allowed(&tag_type, registry)?;
                Ok(Directive::DeleteTag(TypedTag::retag(tag_type, &v)))
            }
        }
    }
}

// ──────────────────────────────────────────────
// ヘルパー
// ──────────────────────────────────────────────

pub(crate) fn matches_item_id(id: &ItemId, label: &Label) -> bool {
    let target = match label.value() {
        crate::types::Bitical::Integer(n) => n,
        _ => match crate::db::identifier::parse(&label.as_str()) {
            Ok(n) => n,
            Err(_) => return false,
        },
    };
    *id == ItemId::Stored(target)
}

pub(crate) fn effective_strategy(
    item: &Item,
    tag_type: &TagType,
    strategy: EditStrategy,
) -> EditStrategy {
    if is_type_item(item)
        && matches!(
            tag_type.as_str(),
            "display_unit" | "strategy" | "bitical_type"
        )
    {
        EditStrategy::Replace
    } else {
        strategy
    }
}

pub(crate) fn is_type_item(item: &Item) -> bool {
    item.item_kind == crate::types::ItemKind::Type
        || item.tags.entries.iter().any(|e| {
            e.typed_tag.tag_type() == TagType::Base(SType::ItemKind)
                && e.typed_tag.as_str() == "type"
        })
        || item
            .representative
            .tags
            .iter()
            .any(|t| t.tag_type() == TagType::Base(SType::Type))
}

fn validate_type_config_assignment(
    tag: &TypedTag,
    target_type: &str,
    registry: &TagRegistry,
) -> Result<()> {
    if registry.get(target_type).is_some()
        && matches!(tag.tag_type().as_str(), "strategy" | "bitical_type")
    {
        bail!(
            "cannot modify {} of built-in/plugin type '{}'",
            tag.tag_type(),
            target_type
        );
    }
    match tag.tag_type().as_str() {
        "strategy" => {
            if !matches!(tag.label.as_str().as_str(), "append" | "replace") {
                bail!(
                    "invalid strategy '{}', must be 'append' or 'replace'",
                    tag.label.as_str()
                );
            }
        }
        "bitical_type" => {
            let label_s = tag.label.as_str();
            match label_s.as_str() {
                "integer" | "double" | "boolean" | "string" => {}
                "uuid" => bail!("type cast to 'uuid' is not allowed"),
                _ => bail!("invalid bitical_type '{}'", label_s),
            }
        }
        "display_unit" => {
            validate_display_unit(
                registry,
                target_type,
                tag.label.as_str().as_str(),
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn validate_display_unit(
    registry: &TagRegistry,
    target_type: &str,
    unit: &str,
) -> Result<()> {
    if let Some(disp) = registry.get(target_type).and_then(|f| f.display()) {
        let valid_options: Vec<_> =
            disp.formats().options.into_iter().map(|f| f.id).collect();
        if !valid_options.iter().any(|o| o == unit) {
            bail!(
                "invalid display_unit '{unit}' for type '{target_type}'. Valid values are: {}",
                valid_options.join(", ")
            );
        }
        return Ok(());
    }
    const VALID_UNITS: &[&str] = &["binary", "si"];
    if !VALID_UNITS.contains(&unit) {
        bail!(
            "invalid display_unit '{unit}'. Valid values are: {}",
            VALID_UNITS.join(", ")
        );
    }
    Ok(())
}

#[derive(Clone)]
pub struct ResolvedNode {
    pub tag_type: TagType,
    pub label: Option<Label>,
    pub strategy: EditStrategy,
    pub source: Option<DataSource>,
}

pub fn resolve_nodes(
    query: Option<&EditQuery>,
    query_type: QueryType,
    registry: &TagRegistry,
) -> Result<Vec<ResolvedNode>> {
    query
        .map(|q| q.nodes.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|n| {
            let tag_type = TagType::from(n.tag_type.value().as_str());
            if tag_type.as_str().is_empty() {
                bail!("empty tag type in EditQuery");
            }
            let edit = registry.edit_of(&tag_type)?;
            if matches!(query_type, QueryType::Untag) {
                check_untag_allowed(&tag_type, registry)?;
            }
            let label = match (&n.label, &n.source) {
                (Some(l), Some(_)) => Some(Label::from(l.value().as_str())),
                (Some(l), None) => Some(edit.validate(&l.value(), l.quoted)?),
                (None, _) => None,
            };
            let strategy = edit.strategy();
            Ok(ResolvedNode {
                tag_type,
                label,
                strategy,
                source: n.source.clone(),
            })
        })
        .collect()
}

fn check_untag_allowed(
    tag_type: &TagType,
    registry: &TagRegistry,
) -> Result<()> {
    let Some(f) = registry.get(tag_type.as_str()) else {
        return Ok(());
    };
    let Some(e) = f.edit() else {
        bail!(
            "tag type '{tag_type}' is registered but not editable (Forbidden)"
        );
    };
    if e.can_untag() {
        return Ok(());
    }
    match e.strategy() {
        EditStrategy::Relocate => bail!(
            "tag type '{tag_type}' is only part of a location; \
             remove 'path:' to remove the location itself"
        ),
        _ => bail!("tag type '{tag_type}' has no removal to perform"),
    }
}

// ──────────────────────────────────────────────
// 公開 API
// ──────────────────────────────────────────────

// name が無い場合に representative または item_kind から name タグを out に補完する。
// existing は既存タグ（directives 適用済み）、out は注入先（registry ラベルが既にある）。
fn inject_name(item: &Item, existing: &[TypedTag], out: &mut Vec<TypedTag>) {
    if item.origin() == Origin::File {
        return;
    }
    if existing
        .iter()
        .chain(out.iter())
        .any(|t| t.tag_type() == TagType::Base(SType::Name))
    {
        return;
    }
    let name = if let Some(repr) = item.representative.tags.first() {
        repr.as_str()
    } else {
        out.iter()
            .find(|t| t.tag_type() == TagType::Base(SType::ItemKind))
            .map(|t| t.as_str())
            .unwrap_or_default()
    };
    if !name.is_empty() {
        out.push(TypedTag::new(SType::Name, name));
    }
}

// Volatile 登録時に item から注入するタグ群。
// ModifyInjection 戦略のタグ（definition / item_kind / query）と name 補完をまとめて返す。
fn injection_labels(
    item: &Item,
    current_tags: &[TypedTag],
    registry: &TagRegistry,
) -> Vec<TypedTag> {
    let mut tags: Vec<TypedTag> = registry
        .iter_arcs()
        .filter(|f| {
            !current_tags
                .iter()
                .any(|t| t.tag_type().as_str() == f.name())
        })
        .filter_map(|f| {
            let e = f.edit()?;
            matches!(e.strategy(), EditStrategy::ModifyInjection)
                .then(|| e.inject(item).map(|l| TypedTag::retag(f.name(), &l)))
                .flatten()
        })
        .collect();
    inject_name(item, current_tags, &mut tags);
    tags
}

// WriteAction（DB の Delete/Add encoding）を原子的なタグ操作へ平坦化したもの。
// 平坦化後の適用（apply）は完全にフラットな1段 match で済む。
enum TagDelta {
    Add(TagOp),
    DropType(TagType),
    DropTag(TypedTag),
}

impl TagDelta {
    // WriteAction 1件を原子 delta 列へ平坦化する。
    fn flatten(action: WriteAction) -> Vec<TagDelta> {
        match action {
            WriteAction::Add { tags, .. } => {
                tags.into_iter().map(TagDelta::Add).collect()
            }
            WriteAction::Delete { tags, .. } => tags
                .into_iter()
                .map(|t| match t {
                    DeleteTarget::Type(tt) => TagDelta::DropType(tt),
                    DeleteTarget::Tag(t) => TagDelta::DropTag(t),
                })
                .collect(),
        }
    }

    // 作業集合へ適用する（フラットな1段 match）。
    fn apply(self, ops: &mut Vec<TagOp>) {
        match self {
            TagDelta::Add(op) => ops.push(op),
            TagDelta::DropType(tt) => ops.retain(|op| {
                matches!(op, TagOp::Replace(_)) || op.tag().tag_type() != tt
            }),
            TagDelta::DropTag(t) => ops.retain(|op| *op.tag() != t),
        }
    }
}

// Volatile アイテムへの編集: directive の delta（into_actions 由来）を原子 delta へ平坦化し、
// item.tags を種に順次適用、注入を加えて単一 Add にする。
// 意味（Append/Replace/Untag）は into_actions が唯一源。
fn fold_volatile(
    item: &Item,
    actions: Vec<WriteAction>,
    registry: &TagRegistry,
) -> Vec<WriteAction> {
    let mut ops: Vec<TagOp> = if item.origin() == Origin::File {
        Vec::new()
    } else {
        item.tags
            .entries
            .iter()
            .filter(|e| {
                !(e.origin == Origin::Builtin
                    && e.typed_tag.tag_type().as_str() == "item")
            })
            .map(|e| TagOp::Append(e.typed_tag.clone()))
            .collect()
    };
    actions
        .into_iter()
        .flat_map(TagDelta::flatten)
        .for_each(|d| d.apply(&mut ops));
    let tags: Vec<TypedTag> = ops.iter().map(|op| op.tag().clone()).collect();
    ops.extend(
        injection_labels(item, &tags, registry)
            .into_iter()
            .map(TagOp::Append),
    );
    let kind = ops
        .iter()
        .find(|op| op.tag().tag_type() == TagType::Base(SType::ItemKind))
        .and_then(|op| op.tag().as_str().parse::<crate::types::ItemKind>().ok())
        .unwrap_or(item.item_kind);
    vec![WriteAction::Add {
        item: item.id.clone(),
        kind,
        tags: ops,
    }]
}

pub fn modify(
    item: &Item,
    nodes: &[ResolvedNode],
    query_type: QueryType,
    registry: &TagRegistry,
) -> Result<Vec<WriteAction>> {
    let directives = nodes
        .iter()
        .map(|n| {
            query_type.to_directive(
                n.tag_type.clone(),
                n.label.clone(),
                n.strategy,
                registry,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    if is_type_item(item) {
        let type_name = item.raw_repr();
        for d in &directives {
            match d {
                Directive::Tag(tag, _) => {
                    validate_type_config_assignment(tag, &type_name, registry)?;
                }
                Directive::DeleteTag(tag) => {
                    if tag.tag_type().as_str() == "bitical_type" {
                        bail!("cannot untag 'bitical_type' on type definition, use cast instead");
                    }
                }
                Directive::DeleteType(tag_type) => {
                    if tag_type.as_str() == "bitical_type" {
                        bail!("cannot untag 'bitical_type' on type definition, use cast instead");
                    }
                }
            }
        }
    }

    let actions: Vec<WriteAction> = directives
        .into_iter()
        .map(|d| d.into_actions(&item.id, item))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();

    if !item.id.is_stored() {
        fold_volatile(item, actions, registry).to_ok()
    } else {
        actions.to_ok()
    }
}

// ──────────────────────────────────────────────
// テスト
// ──────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::Item;
    use crate::tag::TagRegistry;
    use crate::types::{Bitical, ItemId, ItemKind, SType, TagType, Tags};

    fn make_item(item_id: i64, typed_tags: Vec<TypedTag>) -> Item {
        use crate::types::{Intrinsic, Origin, Rank};
        let mut tags = Tags::new();
        for tag in typed_tags {
            tags.push(tag, Origin::User);
        }
        Item {
            id: ItemId::Stored(item_id),
            item_kind: ItemKind::File,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags,
            item_count: None,
        }
    }

    fn registry() -> TagRegistry {
        TagRegistry::with_standard()
    }

    struct ReadOnlyPluginTag;
    impl crate::tag::TagFunction for ReadOnlyPluginTag {
        fn name(&self) -> &str {
            "genre"
        }
    }

    #[test]
    fn tags_of_an_uneditable_plugin_type_are_carried_to_the_file() {
        let mut registry = registry();
        registry.register(ReadOnlyPluginTag);
        let tags = [("item_kind", "item"), ("genre", "jazz"), ("project", "A")];
        let item =
            make_item(0, tags.map(|(t, v)| TypedTag::new(t, v)).to_vec());
        let carried: Vec<String> =
            carried_tags(&item, &registry).map(|t| t.as_str()).collect();
        assert_eq!(carried, ["jazz", "A"]);
    }

    #[test]
    fn only_the_provisional_name_is_automatic() {
        let is_automatic =
            |name: &str| is_automatic_name(&TypedTag::new(SType::Name, name));
        assert!(is_automatic(PROVISIONAL_NAME));
        assert!(is_automatic(&format!("{PROVISIONAL_NAME}.gz")));
        for name in ["plan", "plan.gz", "1"] {
            assert!(!is_automatic(name), "{name}");
        }
    }

    fn eq(q: &str, qt: QueryType) -> EditQuery {
        crate::edit::parse::parse_edit_query(q, qt, &registry()).unwrap()
    }

    fn modify_query(
        item: &Item,
        query: Option<&EditQuery>,
        query_type: QueryType,
        registry: &TagRegistry,
    ) -> Result<Vec<WriteAction>> {
        let nodes = resolve_nodes(query, query_type, registry)?;
        modify(item, &nodes, query_type, registry)
    }

    fn make_type_item(name: &str) -> Item {
        use crate::types::{Intrinsic, Rank};
        Item {
            id: ItemId::Stored(10),
            item_kind: ItemKind::Type,
            representative: vec![TypedTag::new(SType::Type, name)].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        }
    }

    #[test]
    fn type_config_tags_on_type_items_are_single_valued() {
        let type_item = make_type_item("project");
        let file_item = make_item(1, vec![]);
        let bt = TagType::from("bitical_type");
        assert_eq!(
            effective_strategy(&type_item, &bt, EditStrategy::Append),
            EditStrategy::Replace
        );
        assert_eq!(
            effective_strategy(&file_item, &bt, EditStrategy::Append),
            EditStrategy::Append
        );
        assert_eq!(
            effective_strategy(
                &type_item,
                &TagType::from("memo"),
                EditStrategy::Append
            ),
            EditStrategy::Append
        );
    }

    fn make_volatile_item(stype: SType, repr_value: &str) -> Item {
        use crate::types::{Bitical, Intrinsic, Rank};
        let repr_label = TypedTag::new(
            TagType::Base(stype),
            Bitical::String(repr_value.to_string()),
        );
        Item {
            id: ItemId::Volatile(0),
            item_kind: ItemKind::Volatile,
            representative: vec![repr_label].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        }
    }

    #[test]
    fn test_validate_default_and_user_type() -> Result<()> {
        let reg = TagRegistry::default();
        let edit = reg.edit_of(&TagType::from("weight"))?;
        let l = edit.validate("130", false)?;
        assert_eq!(l.value(), Bitical::Integer(130));
        Ok(())
    }

    // ── modify テスト ─────────────────────────

    #[test]
    fn modify_append_custom_type() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("project:A", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(&actions[0], WriteAction::Add { tags, .. } if matches!(&tags[0], TagOp::Append(_)))
        );
    }

    #[test]
    fn modify_tag_multiple_tokens() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("project:A status:done", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn modify_replace_rank_generates_delete_then_add() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("rank:5", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 2);
        assert!(
            matches!(&actions[0], WriteAction::Delete { tags, .. } if matches!(&tags[0], DeleteTarget::Type(TagType::Base(SType::Rank))))
        );
        assert!(
            matches!(&actions[1], WriteAction::Add { tags, .. } if matches!(&tags[0], TagOp::Replace(t) if t.tag_type() == TagType::Base(SType::Rank) && t.label.as_i64() == 5))
        );
    }

    #[test]
    fn modify_tag_relocate_is_error() {
        let item = make_item(1, vec![]);
        assert!(modify_query(
            &item,
            Some(&eq("filename:foo.txt", QueryType::Tag)),
            QueryType::Tag,
            &registry()
        )
        .is_err());
    }

    // ── EDIT.md §2 Forbidden (バグ C) ─────────────────

    #[test]
    fn modify_tag_registered_without_edit_is_forbidden() {
        assert!(
            crate::edit::parse::parse_edit_query(
                "hash:xxx",
                QueryType::Tag,
                &registry()
            )
            .is_err(),
            "registered type without edit() must be Forbidden, not Append"
        );
    }

    #[test]
    fn modify_tag_type_value_is_forbidden() {
        assert!(
            crate::edit::parse::parse_edit_query(
                "type:foo",
                QueryType::Tag,
                &registry()
            )
            .is_err(),
            "type: is a meta type and must be Forbidden as an EditQuery value"
        );
    }

    #[test]
    fn modify_tag_item_id_is_forbidden() {
        let item = make_item(1, vec![]);
        assert!(
            modify_query(&item, Some(&eq("item_id:5", QueryType::Tag)), QueryType::Tag, &registry())
                .is_err(),
            "item_id: must reject Tag direction (RemoveOnly: append not allowed)"
        );
    }

    #[test]
    fn modify_untag_registered_without_edit_is_forbidden() {
        assert!(
            crate::edit::parse::parse_edit_query(
                "hash:xxx",
                QueryType::Untag,
                &registry()
            )
            .is_err(),
            "Forbidden must also block Untag direction"
        );
    }

    #[test]
    fn modify_untag_item_id_is_allowed() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("item_id:", QueryType::Untag)),
            QueryType::Untag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(&actions[0], WriteAction::Delete { tags, .. } if matches!(&tags[0], DeleteTarget::Type(TagType::Base(SType::ItemId)))),
            "untag item_id: must be allowed (RemoveOnly) and produce item deletion"
        );
    }

    #[test]
    fn modify_tag_stem_is_relocate_not_forbidden() {
        let item = make_item(1, vec![]);
        let err = modify_query(
            &item,
            Some(&eq("stem:foo", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("fs_operate"),
            "stem must be classified as Relocate, not Forbidden: {err}"
        );
    }

    #[test]
    fn modify_tag_modify_injection_is_error() {
        let item = make_item(1, vec![]);
        assert!(modify_query(
            &item,
            Some(&eq("item_kind:note", QueryType::Tag)),
            QueryType::Tag,
            &registry()
        )
        .is_err());
    }

    #[test]
    fn modify_tag_projection_is_error() {
        assert!(
            crate::edit::parse::parse_edit_query(
                "project:",
                QueryType::Tag,
                &registry()
            )
            .is_err(),
            "Projection form must be rejected at parse time in Tag direction"
        );
    }

    #[test]
    fn modify_untag_existing_label() {
        let tag = TypedTag::new("project", Bitical::String("A".into()));
        let item = make_item(1, vec![tag.clone()]);
        let actions = modify_query(
            &item,
            Some(&eq("project:A", QueryType::Untag)),
            QueryType::Untag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(&actions[0], WriteAction::Delete { tags, .. } if matches!(&tags[0], DeleteTarget::Tag(_)))
        );
    }

    #[test]
    fn modify_untag_nonexistent_label_is_noop() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("project:Z", QueryType::Untag)),
            QueryType::Untag,
            &registry(),
        )
        .unwrap();
        assert!(actions.is_empty());
    }

    #[test]
    fn modify_untag_projection() {
        let tag = TypedTag::new("project", Bitical::String("A".into()));
        let item = make_item(1, vec![tag]);
        let actions = modify_query(
            &item,
            Some(&eq("project:", QueryType::Untag)),
            QueryType::Untag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(&actions[0], WriteAction::Delete { tags, .. } if matches!(&tags[0], DeleteTarget::Type(_)))
        );
    }

    #[test]
    fn modify_untag_projection_the_item_lacks_is_noop() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("project:", QueryType::Untag)),
            QueryType::Untag,
            &registry(),
        )
        .unwrap();
        assert!(actions.is_empty());
    }

    #[test]
    fn modify_untag_ignores_tags_not_from_user() {
        use crate::types::Origin;
        let mut item = make_item(1, vec![]);
        item.tags
            .push(TypedTag::new(SType::Name, "foo.txt"), Origin::File);
        for q in ["name:", "name:foo.txt"] {
            let actions = modify_query(
                &item,
                Some(&eq(q, QueryType::Untag)),
                QueryType::Untag,
                &registry(),
            )
            .unwrap();
            assert!(actions.is_empty(), "{q}: {actions:?}");
        }
    }

    #[test]
    fn modify_untag_multiple_gives_separate_deletes() {
        let tags = vec![
            TypedTag::new("project", Bitical::String("A".into())),
            TypedTag::new("status", Bitical::String("done".into())),
        ];
        let item = make_item(1, tags);
        let actions = modify_query(
            &item,
            Some(&eq("project:A status:done", QueryType::Untag)),
            QueryType::Untag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 2);
        assert!(
            matches!(&actions[0], WriteAction::Delete { tags, .. } if matches!(&tags[0], DeleteTarget::Tag(_)))
        );
        assert!(
            matches!(&actions[1], WriteAction::Delete { tags, .. } if matches!(&tags[0], DeleteTarget::Tag(_)))
        );
    }

    // ── Volatile item 登録注入テスト ─────────────────────────

    // Volatile は常に単一 Add（item.tags に into_actions の delta を畳み込んだ結果＋注入）。
    // DB Delete は出さない。
    fn add_tags(actions: &[WriteAction]) -> &[TagOp] {
        assert_eq!(actions.len(), 1, "Volatile must yield exactly one Add");
        let WriteAction::Add { tags, .. } = &actions[0] else {
            panic!("expected Add")
        };
        tags
    }
    fn has_tag(tags: &[TagOp], pred: impl Fn(&TypedTag) -> bool) -> bool {
        tags.iter().any(|t| pred(t.tag()))
    }

    #[test]
    fn modify_settling_item_also_folds_into_single_add() {
        use crate::types::Origin;
        let mut item = make_volatile_item(SType::Type, "project");
        item.id = ItemId::Volatile(0).settle(Origin::User);
        let actions = modify_query(
            &item,
            Some(&eq("rank:5", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 1, "Settling item must fold into one Add");
        match &actions[0] {
            WriteAction::Add { item: id, .. } => {
                assert_eq!(*id, item.id, "Add must target the same Settling id")
            }
            other => panic!("expected Add, got {:?}", other),
        }
    }

    #[test]
    fn modify_volatile_injects_name_from_representative() {
        let item = make_volatile_item(SType::TypedTag, "project:A");
        let actions =
            modify_query(&item, None, QueryType::Tag, &registry()).unwrap();
        let tags = add_tags(&actions);
        assert!(
            has_tag(tags, |l| l.tag_type() == TagType::Base(SType::Name)
                && l.as_str() == "project:A"),
            "name must be injected from representative when no name tag exists"
        );
    }

    #[test]
    fn modify_volatile_existing_name_not_duplicated() {
        use crate::types::Origin;
        let mut item = make_volatile_item(SType::TypedTag, "project:A");
        item.tags
            .push(TypedTag::new(SType::Name, "custom name"), Origin::User);
        let actions =
            modify_query(&item, None, QueryType::Tag, &registry()).unwrap();
        let tags = add_tags(&actions);
        let names: Vec<_> = tags
            .iter()
            .filter(|t| matches!(t, TagOp::Append(l) if l.tag_type() == TagType::Base(SType::Name)))
            .collect();
        assert_eq!(names.len(), 1, "must not duplicate name tag");
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Name)
            && l.as_str() == "custom name"));
    }

    #[test]
    fn modify_volatile_no_representative_falls_back_to_item_kind() {
        use crate::types::{Intrinsic, Rank};
        let item = Item {
            id: ItemId::Volatile(0),
            item_kind: ItemKind::Volatile,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        };
        let actions = modify_query(
            &item,
            Some(&eq("project:X", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        assert!(
            has_tag(tags, |l| l.tag_type() == TagType::Base(SType::Name)
                && l.as_str() == "item"),
            "name must fall back to item_kind when representative is empty"
        );
    }

    #[test]
    fn modify_volatile_tag_def_replace_single_add() {
        let item = make_volatile_item(SType::TypedTag, "project:A");
        let actions = modify_query(
            &item,
            Some(&eq("rank:5", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Rank)
            && l.label.as_i64() == 5));
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Definition)
            && l.as_str() == "project:A"));
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::ItemKind)
            && l.as_str() == "tag"));
    }

    // item.tags に同 type が既存なら Replace は EditQuery 側のみ採用（重複しない）
    #[test]
    fn modify_volatile_replace_dedups_against_item_tags() {
        use crate::types::Origin;
        let mut item = make_volatile_item(SType::TypedTag, "project:A");
        item.tags.push(TypedTag::new(SType::Rank, 1), Origin::User);
        let actions = modify_query(
            &item,
            Some(&eq("rank:5", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        let ranks: Vec<_> = tags
            .iter()
            .filter(|t| t.tag().tag_type() == TagType::Base(SType::Rank))
            .collect();
        assert_eq!(
            ranks.len(),
            1,
            "old rank dropped, only EditQuery rank remains"
        );
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Rank)
            && l.label.as_i64() == 5));
    }

    #[test]
    fn several_replace_values_on_an_unregistered_item_stay_distinct() {
        let item = make_volatile_item(SType::TypedTag, "status:A");
        let replace_node = |value: &str| ResolvedNode {
            tag_type: TagType::Base(SType::Name),
            label: Some(TypedTag::new(SType::Name, value).label),
            strategy: EditStrategy::Replace,
            source: None,
        };
        let nodes = [replace_node("one"), replace_node("two")];
        let actions =
            modify(&item, &nodes, QueryType::Tag, &registry()).unwrap();
        let names: Vec<String> = actions
            .iter()
            .flat_map(WriteAction::replaced_tags)
            .map(|(_, t)| t.as_str())
            .collect();
        assert_eq!(names, ["one", "two"]);
    }

    #[test]
    fn modify_volatile_tag_def_append_single_add() {
        let item = make_volatile_item(SType::TypedTag, "project:A");
        let actions = modify_query(
            &item,
            Some(&eq("project:X", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Definition)
            && l.as_str() == "project:A"));
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::ItemKind)
            && l.as_str() == "tag"));
    }

    #[test]
    fn modify_volatile_type_def_single_add() {
        let item = make_volatile_item(SType::Type, "project");
        let actions = modify_query(
            &item,
            Some(&eq("project:X", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Definition)
            && l.as_str() == "project"));
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::ItemKind)
            && l.as_str() == "type"));
    }

    #[test]
    fn modify_volatile_other_projection_single_add_item() {
        let item = make_volatile_item(SType::Parentdir, "/home/aki/projects");
        let actions = modify_query(
            &item,
            Some(&eq("project:X", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::ItemKind)
            && l.as_str() == "item"));
    }

    #[test]
    fn modify_stored_item_no_registration_action() {
        let item = make_item(1, vec![]);
        let actions = modify_query(
            &item,
            Some(&eq("project:X", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
    }

    #[test]
    fn modify_volatile_definition_kind_follows_type_tag() {
        use crate::types::Origin;
        let mut item = make_volatile_item(SType::Type, "filename:a.txt");
        item.tags
            .push(TypedTag::new(SType::Type, "tag"), Origin::Builtin);
        let actions = modify_query(
            &item,
            Some(&eq("milestone:m1", QueryType::Tag)),
            QueryType::Tag,
            &registry(),
        )
        .unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| {
            l.tag_type() == TagType::Base(SType::ItemKind)
                && l.as_str() == "tag"
        }));
    }

    #[test]
    fn modify_volatile_no_edit_query_registration_only() {
        let item = make_volatile_item(SType::TypedTag, "project:A");
        let actions =
            modify_query(&item, None, QueryType::Tag, &registry()).unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Definition)
            && l.as_str() == "project:A"));
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::ItemKind)
            && l.as_str() == "tag"));
    }

    #[test]
    fn modify_stored_no_edit_query_is_noop() {
        let item = make_item(1, vec![]);
        let actions =
            modify_query(&item, None, QueryType::Tag, &registry()).unwrap();
        assert!(actions.is_empty());
    }

    // 複合 representative（複数要素）の Volatile item: item_kind=note, content=全要素連結。
    #[test]
    fn modify_volatile_multi_repr_is_note_with_joined_content() {
        use crate::types::{Bitical, Intrinsic, Rank};
        let repr = vec![
            TypedTag::new(
                TagType::Base(SType::TypedTag),
                Bitical::String("project:A".to_string()),
            ),
            TypedTag::new(
                TagType::Base(SType::TypedTag),
                Bitical::String("status:done".to_string()),
            ),
        ];
        let item = Item {
            id: ItemId::Volatile(0),
            item_kind: ItemKind::Volatile,
            representative: repr.into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        };
        let actions =
            modify_query(&item, None, QueryType::Tag, &registry()).unwrap();
        let tags = add_tags(&actions);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::ItemKind)
            && l.as_str() == "item"));
    }

    // bitical_type: 移行後、type: タグはもうリネームされず素通りする。
    #[test]
    fn modify_type_tag_no_longer_renamed() {
        use crate::types::Origin;
        let mut item = make_volatile_item(SType::TypedTag, "project:A");
        item.tags.push(
            TypedTag::new(SType::Type, Bitical::String("integer".to_string())),
            Origin::Builtin,
        );
        let actions =
            modify_query(&item, None, QueryType::Tag, &registry()).unwrap();
        let tags = add_tags(&actions);
        assert!(
            has_tag(tags, |l| l.tag_type() == TagType::Base(SType::Type)
                && matches!(
                    l.value(),
                    Bitical::String(s) if s == "integer"
                )),
            "type: tag must pass through unchanged"
        );
    }

    #[test]
    fn test_check_untag_allowed_rejections() {
        let reg = registry();
        assert!(check_untag_allowed(&TagType::Base(SType::Path), &reg).is_ok());
        assert!(check_untag_allowed(&TagType::Base(SType::Name), &reg).is_ok());
        assert!(
            check_untag_allowed(&TagType::Base(SType::ItemId), &reg).is_ok()
        );
        assert!(check_untag_allowed(
            &TagType::Custom("custom_tag".into()),
            &reg
        )
        .is_ok());

        assert!(check_untag_allowed(&TagType::Base(SType::Stem), &reg).is_err());
        assert!(
            check_untag_allowed(&TagType::Base(SType::Filename), &reg).is_err()
        );
        assert!(check_untag_allowed(&TagType::Base(SType::Extension), &reg)
            .is_err());
        assert!(check_untag_allowed(&TagType::Base(SType::Parentdir), &reg)
            .is_err());
        assert!(
            check_untag_allowed(&TagType::Base(SType::Mtime), &reg).is_err()
        );
        assert!(check_untag_allowed(&TagType::Base(SType::Size), &reg).is_err());
    }

    #[test]
    fn test_validate_type_config_assignment() {
        let reg = registry();
        let tag_strategy = TypedTag::new(TagType::from("strategy"), "append");
        assert!(validate_type_config_assignment(&tag_strategy, "path", &reg)
            .is_err());
        assert!(
            validate_type_config_assignment(&tag_strategy, "quota", &reg)
                .is_ok()
        );

        let tag_invalid_strategy =
            TypedTag::new(TagType::from("strategy"), "invalid");
        assert!(validate_type_config_assignment(
            &tag_invalid_strategy,
            "quota",
            &reg
        )
        .is_err());

        let tag_bitical =
            TypedTag::new(TagType::from("bitical_type"), "integer");
        assert!(validate_type_config_assignment(&tag_bitical, "path", &reg)
            .is_err());
        assert!(validate_type_config_assignment(&tag_bitical, "quota", &reg)
            .is_ok());

        let tag_invalid_bitical =
            TypedTag::new(TagType::from("bitical_type"), "invalid");
        assert!(validate_type_config_assignment(
            &tag_invalid_bitical,
            "quota",
            &reg
        )
        .is_err());
    }

    #[test]
    fn test_modify_type_definition_rejects_bitical_type_untag() {
        let reg = registry();
        let item = Item {
            id: ItemId::Stored(10),
            item_kind: ItemKind::Type,
            representative: vec![TypedTag::new(SType::Definition, "score")]
                .into(),
            rank: 0,
            intrinsic: crate::types::Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        };
        let nodes = vec![ResolvedNode {
            tag_type: TagType::from("bitical_type"),
            label: None,
            strategy: EditStrategy::RemoveOnly,
            source: None,
        }];
        let err = modify(&item, &nodes, QueryType::Untag, &reg).unwrap_err();
        assert!(err
            .to_string()
            .contains("cannot untag 'bitical_type' on type definition"));
    }

    #[test]
    fn test_untag_specific_item_id_only_deletes_matching_item() {
        let reg = registry();
        let fid = Origin::File.block_lo();
        let make_item = |id: i64| Item {
            id: ItemId::Stored(id),
            item_kind: ItemKind::File,
            representative: vec![].into(),
            rank: 0,
            intrinsic: crate::types::Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        };
        let nodes = vec![ResolvedNode {
            tag_type: TagType::Base(SType::ItemId),
            label: Some(Label::other(crate::types::Bitical::Integer(fid))),
            strategy: EditStrategy::RemoveOnly,
            source: None,
        }];
        let hit =
            modify(&make_item(fid), &nodes, QueryType::Untag, &reg).unwrap();
        assert_eq!(hit.len(), 1);
        let miss = modify(&make_item(fid + 1), &nodes, QueryType::Untag, &reg)
            .unwrap();
        assert!(miss.is_empty());
    }

    #[test]
    fn modify_result_snapshot_injects_query_only() {
        let reg = registry();
        let mut tags = Tags::new();
        tags.push(
            TypedTag::new(SType::Query, "count(extension:txt)"),
            Origin::Builtin,
        );
        tags.push(
            TypedTag::new(SType::Value, Bitical::Integer(2)),
            Origin::Builtin,
        );
        tags.push(TypedTag::new("item", "foo#1"), Origin::Builtin);
        tags.push(TypedTag::new(SType::Name, "2"), Origin::Builtin);
        let item = Item {
            id: ItemId::Settling(Origin::File, 0),
            item_kind: ItemKind::File,
            representative: vec![TypedTag::new(SType::Name, "2")].into(),
            rank: 0,
            intrinsic: crate::types::Intrinsic::default(),
            tags,
            item_count: None,
        };
        let actions = modify_query(
            &item,
            Some(&eq("rank:5", QueryType::Tag)),
            QueryType::Tag,
            &reg,
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        let WriteAction::Add {
            item: id,
            kind,
            tags,
        } = &actions[0]
        else {
            panic!("expected WriteAction::Add");
        };
        assert_eq!(*id, ItemId::Settling(Origin::File, 0));
        assert_eq!(*kind, ItemKind::File);
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Rank)
            && l.as_str() == "5"));
        assert!(has_tag(tags, |l| l.tag_type()
            == TagType::Base(SType::Query)
            && l.as_str() == "count(extension:txt)"));
        for forbidden in ["item", "value", "name", "item_kind", "definition"] {
            assert!(
                !has_tag(tags, |l| l.tag_type().as_str() == forbidden),
                "snapshot action must not contain '{forbidden}'"
            );
        }
    }

    #[test]
    fn modify_rejects_user_query_tag_as_modify_injection() {
        let reg = registry();
        let item = make_item(1, vec![]);
        let err = modify_query(
            &item,
            Some(&eq("query:foo", QueryType::Tag)),
            QueryType::Tag,
            &reg,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("query")
                || err.to_string().contains("cannot be set"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn modify_rejects_itemdata_and_itemfile_type_as_plan_contract_violation() {
        let reg = registry();
        let item = make_item(1, vec![]);
        for (q, qt) in [
            ("itemdata:\"hello\"", QueryType::Tag),
            ("itemdata:", QueryType::Untag),
            ("itemfile_type:gztext", QueryType::Tag),
        ] {
            let err =
                modify_query(&item, Some(&eq(q, qt)), qt, &reg).unwrap_err();
            assert!(
                err.to_string().contains("requires fs_operate"),
                "unexpected error for {q}: {err}"
            );
        }
        let err = modify(
            &item,
            &[ResolvedNode {
                tag_type: TagType::Base(SType::ItemfileType),
                label: None,
                strategy: EditStrategy::Replace,
                source: None,
            }],
            QueryType::Untag,
            &reg,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("cannot be removed")
                || err.to_string().contains("has no removal")
                || err.to_string().contains("requires fs_operate"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fold_volatile_drops_builtin_item_projection_tag() {
        let reg = TagRegistry::with_standard();
        let mut item = Item::new_empty(ItemId::Volatile(0), ItemKind::Type);
        item.representative = vec![TypedTag::new(SType::Type, "size")].into();
        item.tags
            .push(TypedTag::new("item", "a.txt#File(1)"), Origin::Builtin);
        item.tags.push(TypedTag::new("memo", "keep"), Origin::User);
        let actions = fold_volatile(&item, vec![], &reg);
        assert_eq!(actions.len(), 1);
        let WriteAction::Add { tags, .. } = &actions[0] else {
            panic!("expected Add");
        };
        assert!(
            tags.iter().all(|op| op.tag().tag_type().as_str() != "item"),
            "builtin item tag must not be persisted: {tags:?}"
        );
        assert!(
            tags.iter().any(|op| op.tag().tag_type().as_str() == "memo"),
            "user tag must be preserved: {tags:?}"
        );
    }
}
