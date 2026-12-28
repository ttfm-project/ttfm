use super::sql::{self, UserTagDelete};
use crate::db::{Col, Store, TargetTable, Tbl};
use crate::tag::EditStrategy;
use crate::types::{
    BiticalType, ItemId, ItemKind, Origin, SType, TagType, TypedTag,
};
use crate::util::{parquet_query, IdenExt, ParquetExt, SelectExt};
use anyhow::Result;
use sea_query::{Expr, Order, PostgresQueryBuilder, Query, UnionType};
use strum::IntoEnumIterator;

#[derive(Clone, Debug, PartialEq)]
pub enum WriteAction {
    Add {
        item: ItemId,
        kind: ItemKind,
        tags: Vec<TagOp>,
    },
    Delete {
        item: ItemId,
        kind: ItemKind,
        tags: Vec<DeleteTarget>,
    },
}

impl WriteAction {
    pub(crate) fn item(&self) -> ItemId {
        match self {
            WriteAction::Add { item, .. }
            | WriteAction::Delete { item, .. } => *item,
        }
    }

    pub(crate) fn with_item(self, item: ItemId) -> Self {
        match self {
            WriteAction::Add { kind, tags, .. } => {
                WriteAction::Add { item, kind, tags }
            }
            WriteAction::Delete { kind, tags, .. } => {
                WriteAction::Delete { item, kind, tags }
            }
        }
    }

    /// Gives the tags to an item that already has tags of its own.
    pub(crate) fn onto_existing(self, item: ItemId) -> Vec<Self> {
        let WriteAction::Add { kind, tags, .. } = self else {
            return vec![self.with_item(item)];
        };
        let own_link = TypedTag::new(SType::Filelink, item.as_i64());
        let tags: Vec<TagOp> = tags
            .into_iter()
            .filter(|op| *op.tag() != own_link)
            .collect();
        let replaced = tags
            .iter()
            .map(|op| match op {
                TagOp::Append(t) => DeleteTarget::Tag(t.clone()),
                TagOp::Replace(t) => DeleteTarget::Type(t.tag_type()),
            })
            .collect();
        vec![
            WriteAction::Delete {
                item,
                kind,
                tags: replaced,
            },
            WriteAction::Add { item, kind, tags },
        ]
    }

    fn added_tags(&self) -> impl Iterator<Item = (ItemId, &TypedTag)> {
        let (item, ops) = match self {
            WriteAction::Add { item, tags, .. } => (*item, tags.as_slice()),
            WriteAction::Delete { item, .. } => (*item, &[][..]),
        };
        ops.iter().map(move |op| (item, op.tag()))
    }

    pub(crate) fn replaced_tags(
        &self,
    ) -> impl Iterator<Item = (ItemId, &TypedTag)> {
        let (item, ops) = match self {
            WriteAction::Add { item, tags, .. } => (*item, tags.as_slice()),
            WriteAction::Delete { item, .. } => (*item, &[][..]),
        };
        ops.iter().filter_map(move |op| match op {
            TagOp::Replace(t) => Some((item, t)),
            TagOp::Append(_) => None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TagOp {
    Append(TypedTag),
    Replace(TypedTag),
}

impl TagOp {
    pub(crate) fn of(
        registry: &crate::tag::TagRegistry,
        tag: TypedTag,
    ) -> Self {
        let strategy = registry
            .edit_of(&tag.tag_type())
            .map(|edit| edit.strategy());
        match strategy {
            Ok(EditStrategy::Replace) => TagOp::Replace(tag),
            _ => TagOp::Append(tag),
        }
    }

    pub(crate) fn tag(&self) -> &TypedTag {
        match self {
            TagOp::Append(t) | TagOp::Replace(t) => t,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DeleteTarget {
    Type(TagType),
    Tag(TypedTag),
}

pub struct WriteResponse {
    pub updated: usize,
    pub deleted: usize,
    pub new_item_ids: Vec<i64>,
}

// ──────────────────────────────────────────────
// rank 列の解決
// ──────────────────────────────────────────────

fn builtin_default_rank(registry: &crate::tag::TagRegistry, id: i64) -> i64 {
    if Origin::within(id) != Origin::Builtin {
        return 0;
    }
    let offset = (id - Origin::Builtin.block_lo()) as u32;
    registry
        .builtin_name_for_offset(offset)
        .map(|name| crate::rank::get_rank_by_name(registry, name))
        .unwrap_or(0)
}

fn extract_rank_op(op: &TagOp) -> Option<i64> {
    let tag = match op {
        TagOp::Append(t) | TagOp::Replace(t) => t,
    };
    if tag.tag_type() != TagType::Base(SType::Rank) {
        return None;
    }
    tag.as_str().parse::<i64>().ok()
}

fn is_rank_delete(target: &DeleteTarget) -> bool {
    match target {
        DeleteTarget::Type(tt) => tt.as_str() == "rank",
        DeleteTarget::Tag(t) => t.tag_type().as_str() == "rank",
    }
}

fn non_file_target(id: i64, kind: ItemKind) -> Option<TargetTable> {
    if Origin::within(id) == Origin::File {
        return None;
    }
    if Origin::within(id) == Origin::Builtin
        || matches!(kind, ItemKind::Type | ItemKind::Tag)
    {
        Some(TargetTable::Definitions)
    } else {
        Some(TargetTable::ItemReferences)
    }
}

#[derive(Default)]
struct RankTargets {
    items: rustc_hash::FxHashMap<i64, i64>,
    defs: rustc_hash::FxHashMap<i64, i64>,
    files: rustc_hash::FxHashMap<i64, i64>,
}

impl RankTargets {
    fn map_mut(
        &mut self,
        id: i64,
        kind: ItemKind,
    ) -> &mut rustc_hash::FxHashMap<i64, i64> {
        match non_file_target(id, kind) {
            None => &mut self.files,
            Some(TargetTable::Definitions) => &mut self.defs,
            Some(_) => &mut self.items,
        }
    }

    fn initial_rank(
        &self,
        registry: &crate::tag::TagRegistry,
        id: i64,
        kind: ItemKind,
    ) -> i64 {
        let map = match non_file_target(id, kind) {
            None => &self.files,
            Some(TargetTable::Definitions) => &self.defs,
            Some(_) => &self.items,
        };
        map.get(&id)
            .copied()
            .unwrap_or_else(|| builtin_default_rank(registry, id))
    }
}

fn record_rank_change(
    registry: &crate::tag::TagRegistry,
    action: &WriteAction,
    targets: &mut RankTargets,
) {
    match action {
        WriteAction::Delete { item, kind, tags } => {
            if !tags.iter().any(is_rank_delete) {
                return;
            }
            let id = item.as_i64();
            let rank = builtin_default_rank(registry, id);
            targets.map_mut(id, *kind).insert(id, rank);
        }
        WriteAction::Add { item, kind, tags } => {
            let Some(val) = tags.iter().find_map(extract_rank_op) else {
                return;
            };
            let id = item.as_i64();
            let rank = builtin_default_rank(registry, id) + val;
            targets.map_mut(id, *kind).insert(id, rank);
        }
    }
}

fn resolve_target_ranks(
    registry: &crate::tag::TagRegistry,
    actions: &[WriteAction],
) -> RankTargets {
    let mut targets = RankTargets::default();
    for action in actions {
        record_rank_change(registry, action, &mut targets);
    }
    targets
}

type IrInsertRow = (i64, Option<i64>, String);
type DefInsertRow = (i64, Option<i64>, String, String);

fn apply_ranks_and_save(
    store: &Store,
    tmp: Tbl,
    path: &std::path::Path,
    rank_updates: Vec<(i64, i64)>,
) -> Result<()> {
    if !rank_updates.is_empty() {
        let staging = Tbl::Item;
        sql::rank_staging_query(rank_updates)
            .create_table_as(&store.conn, staging)?;
        sql::update_table_ranks(&store.conn, tmp, staging)?;
        staging.drop_table(&store.conn)?;
    }
    Query::select()
        .column(sea_query::Asterisk)
        .from(tmp)
        .order_by(Col::ItemId, Order::Asc)
        .to_owned()
        .save_parquet(&store.conn, path)?;
    tmp.drop_table(&store.conn)?;
    Ok(())
}

fn write_item_references_set(
    store: &Store,
    inserts: Vec<IrInsertRow>,
    rank_updates: Vec<(i64, i64)>,
    cascade_ids: &[i64],
) -> Result<()> {
    let path = store.path_for_target(TargetTable::ItemReferences);
    let tmp = Tbl::Target;
    sql::item_references_write(&path.to_string_lossy(), inserts, cascade_ids)
        .create_table_as(&store.conn, tmp)?;
    apply_ranks_and_save(store, tmp, &path, rank_updates)
}

fn write_definitions_set(
    store: &Store,
    inserts: Vec<DefInsertRow>,
    rank_updates: Vec<(i64, i64)>,
    cascade_ids: &[i64],
) -> Result<()> {
    let path = store.path_for_target(TargetTable::Definitions);
    let tmp = Tbl::Target;
    sql::definitions_write(&path.to_string_lossy(), inserts, cascade_ids)
        .create_table_as(&store.conn, tmp)?;
    apply_ranks_and_save(store, tmp, &path, rank_updates)
}

fn write_file_and_removed_ranks_set(
    store: &Store,
    rank_updates: Vec<(i64, i64)>,
) -> Result<()> {
    for target in [TargetTable::FileReferences, TargetTable::RemovedFiles] {
        let path = store.path_for_target(target);
        if !path.exists() {
            continue;
        }
        let tmp = Tbl::Target;
        let staging = Tbl::Item;
        sql::rank_staging_query(rank_updates.clone())
            .create_table_as(&store.conn, staging)?;
        parquet_query(&path.to_string_lossy())
            .create_table_as(&store.conn, tmp)?;
        sql::update_table_ranks(&store.conn, tmp, staging)?;
        Query::select()
            .column(sea_query::Asterisk)
            .from(tmp)
            .order_by(Col::ItemId, Order::Asc)
            .to_owned()
            .save_parquet(&store.conn, &path)?;
        tmp.drop_table(&store.conn)?;
        staging.drop_table(&store.conn)?;
    }
    Ok(())
}

fn count_changes(actions: &[WriteAction]) -> (usize, usize) {
    use std::collections::HashSet;
    let mut updated = 0;
    let key = |item: ItemId, t: &TypedTag| (item, t.tag_type(), t.as_str());
    let added: HashSet<(ItemId, TagType, String)> = actions
        .iter()
        .flat_map(WriteAction::added_tags)
        .map(|(item, t)| key(item, t))
        .collect();
    let mut removed_tags = 0;
    let mut removed_types: HashSet<(ItemId, &TagType)> = HashSet::new();
    for action in actions {
        match action {
            WriteAction::Add { tags, .. } => updated += tags.len(),
            WriteAction::Delete { item, tags, .. } => {
                for target in tags {
                    match target {
                        DeleteTarget::Tag(t)
                            if added.contains(&key(*item, t)) => {}
                        DeleteTarget::Tag(_) => removed_tags += 1,
                        DeleteTarget::Type(t) => {
                            removed_types.insert((*item, t));
                        }
                    }
                }
            }
        }
    }
    let replaced: HashSet<(ItemId, TagType)> = actions
        .iter()
        .flat_map(WriteAction::replaced_tags)
        .map(|(item, t)| (item, t.tag_type()))
        .collect();
    let removed_values = removed_types
        .into_iter()
        .filter(|(item, t)| !replaced.contains(&(*item, (*t).clone())))
        .count();
    (updated, removed_tags + removed_values)
}

// ──────────────────────────────────────────────
// 公開 API
// ──────────────────────────────────────────────

pub fn write(
    store: &Store,
    registry: &crate::tag::TagRegistry,
    actions: Vec<WriteAction>,
    cast_migration: Option<(TagType, BiticalType)>,
) -> Result<WriteResponse> {
    let mut modified_types = extract_action_tag_types(&actions);
    modified_types.extend(definition_partition_types(store, &actions));
    if let Some((cast_type, _)) = &cast_migration {
        modified_types.insert(cast_type.as_str().to_string());
    }

    let cascade_ids = extract_cascade_item_ids(&actions);
    if !cascade_ids.is_empty() {
        let cascade_types = collect_types_for_items(
            &store.conn,
            store,
            registry,
            &cascade_ids,
        )?;
        modified_types.extend(cascade_types);
    }
    modified_types.retain(|t| !registry.is_excluded_from_tags(t));
    for tag_type in &modified_types {
        crate::db::tags::sanitize_tag_type(tag_type)?;
    }

    // 1. Volatile/Settling → Stored 採番
    let (resolved, new_item_ids) = resolve_volatiles(store, actions)?;
    // 2. 未実体化の組み込み型定義（Sys 区画・行なし）に kind/definition を補う
    let resolved = inject_builtin_definitions(store, registry, resolved)?;
    modified_types.extend(definition_partition_types(store, &resolved));
    modified_types.retain(|t| !registry.is_excluded_from_tags(t));

    let ranks = resolve_target_ranks(registry, &resolved);

    // 3. カウント
    let (updated, deleted) = count_changes(&resolved);

    // 4. 変更を収集
    let mut ir_inserts: Vec<IrInsertRow> = vec![];
    let mut def_inserts: Vec<DefInsertRow> = vec![];
    let mut ut_inserts: Vec<(i64, TypedTag)> = vec![];
    let mut ut_deletes: Vec<UserTagDelete> = vec![];
    let mut item_cascade: Vec<i64> = vec![];
    let mut def_cascade: Vec<i64> = vec![];
    let mut file_cascade: Vec<i64> = vec![];

    for action in resolved {
        match action {
            WriteAction::Add { item, kind, tags } => {
                let item_id = item.as_i64();
                let mut item_kind: Option<String> = None;
                let mut definition: Option<String> = None;

                for op in tags {
                    let tag = match op {
                        TagOp::Append(t) | TagOp::Replace(t) => t,
                    };
                    match tag.tag_type() {
                        TagType::Base(SType::ItemKind) => {
                            item_kind = Some(tag.as_str())
                        }
                        TagType::Base(SType::Definition) => {
                            definition = Some(tag.as_str())
                        }
                        _ => ut_inserts.push((item_id, tag)),
                    }
                }

                if item_kind.is_some() || definition.is_some() {
                    let rank = ranks.initial_rank(registry, item_id, kind);
                    let kind_str =
                        item_kind.unwrap_or_else(|| kind.as_str().to_string());
                    if matches!(kind_str.as_str(), "type" | "tag")
                        || definition.is_some()
                    {
                        def_inserts.push((
                            item_id,
                            Some(rank),
                            kind_str,
                            definition.unwrap_or_default(),
                        ));
                    } else {
                        ir_inserts.push((item_id, Some(rank), kind_str));
                    }
                }
            }
            WriteAction::Delete { item, kind, tags } => {
                let item_id = item.as_i64();
                for target in tags {
                    match target {
                        DeleteTarget::Type(TagType::Base(SType::ItemId)) => {
                            match non_file_target(item_id, kind) {
                                None => file_cascade.push(item_id),
                                Some(TargetTable::Definitions) => {
                                    def_cascade.push(item_id)
                                }
                                Some(_) => item_cascade.push(item_id),
                            }
                        }
                        DeleteTarget::Type(tt) => {
                            ut_deletes.push(UserTagDelete {
                                item_id,
                                tag_type: tt.to_string(),
                                value: None,
                            })
                        }
                        DeleteTarget::Tag(tag) => {
                            ut_deletes.push(UserTagDelete {
                                item_id,
                                tag_type: tag.tag_type().to_string(),
                                value: Some(tag.value()),
                            })
                        }
                    }
                }
            }
        }
    }

    let mut seen = rustc_hash::FxHashSet::default();
    ut_inserts.retain(|(id, tag)| {
        seen.insert((*id, tag.tag_type().as_str().to_string(), tag.as_str()))
    });

    let casts: Vec<(TagType, BiticalType)> =
        cast_migration.into_iter().collect();

    // 5. 書き込み（順序固定: item_references / definitions → user_tags → rank 更新）
    if !ir_inserts.is_empty()
        || !ranks.items.is_empty()
        || !item_cascade.is_empty()
    {
        let updates: Vec<(i64, i64)> = ranks.items.into_iter().collect();
        write_item_references_set(store, ir_inserts, updates, &item_cascade)?;
    }
    if !def_inserts.is_empty()
        || !ranks.defs.is_empty()
        || !def_cascade.is_empty()
    {
        let updates: Vec<(i64, i64)> = ranks.defs.into_iter().collect();
        write_definitions_set(store, def_inserts, updates, &def_cascade)?;
    }
    let all_cascade: Vec<i64> = item_cascade
        .iter()
        .chain(def_cascade.iter())
        .chain(file_cascade.iter())
        .copied()
        .collect();
    if !ut_inserts.is_empty()
        || !ut_deletes.is_empty()
        || !all_cascade.is_empty()
        || !casts.is_empty()
    {
        let path = store.path_for_target(TargetTable::UserTags);
        sql::user_tags_write(
            &path.to_string_lossy(),
            ut_inserts,
            ut_deletes,
            &all_cascade,
            &casts,
        )
        .save_parquet(&store.conn, &path)?;
    }
    if !ranks.files.is_empty() {
        let updates: Vec<(i64, i64)> = ranks.files.into_iter().collect();
        write_file_and_removed_ranks_set(store, updates)?;
    }
    if !file_cascade.is_empty() {
        for target in [
            TargetTable::FileReferences,
            TargetTable::Locations,
            TargetTable::TagsByLocation,
            TargetTable::BaseTags,
            TargetTable::RemovedFiles,
        ] {
            cascade_delete_from(store, target, &file_cascade)?;
        }
    }

    if !modified_types.is_empty() {
        sync_tags_partitions(store, registry, &modified_types)?;
    }

    Ok(WriteResponse {
        updated,
        deleted,
        new_item_ids,
    })
}

pub fn write_and_refresh(
    store: &Store,
    registry: &crate::tag::TagRegistry,
    actions: Vec<WriteAction>,
    cast_migration: Option<(TagType, BiticalType)>,
) -> Result<WriteResponse> {
    let resp = write(store, registry, actions, cast_migration)?;
    registry.load_type_configs(store)?;
    let all_cols = registry.get_all_columns();
    let reader = crate::query::lens_reader::Reader::build(
        registry,
        crate::db::Tbl::_OneView,
    );
    crate::oneview::OneView::recreate(
        &store.conn,
        registry,
        &all_cols,
        reader,
        &store.db_dir,
    )?;
    if resp.updated > 0 || resp.deleted > 0 {
        crate::search::clear_cache(&store.db_dir);
    }
    Ok(resp)
}

// ──────────────────────────────────────────────
// Volatile/Settling 採番
// ──────────────────────────────────────────────

fn resolve_volatiles(
    store: &Store,
    actions: Vec<WriteAction>,
) -> Result<(Vec<WriteAction>, Vec<i64>)> {
    use std::collections::HashMap;

    if let Some(item) = actions.iter().find_map(|a| match a {
        WriteAction::Delete { item, .. } if !item.is_stored() => {
            Some(item.clone())
        }
        _ => None,
    }) {
        anyhow::bail!(
            "cannot delete an unresolved item ({item}) that has not been stored yet"
        );
    }

    // Volatile は User 区画、Settling は指定された区画へ、それぞれ採番する。
    // counter 空間は共有するが variant が違うため衝突しない。
    let mut by_origin: HashMap<Origin, Vec<u64>> = HashMap::new();
    for action in &actions {
        if let WriteAction::Add { item, .. } = action {
            match item {
                ItemId::Volatile(c) => {
                    by_origin.entry(Origin::User).or_default().push(*c)
                }
                ItemId::Settling(origin, c) => {
                    by_origin.entry(*origin).or_default().push(*c)
                }
                ItemId::Stored(_) => {}
            }
        }
    }

    if by_origin.is_empty() {
        return Ok((actions, vec![]));
    }

    let mut mapping: HashMap<u64, i64> = HashMap::new();
    let mut new_ids: Vec<i64> = vec![];
    for (origin, mut counters) in by_origin {
        counters.sort_unstable();
        counters.dedup();
        let ids = crate::db::identifier::next(store, origin, counters.len())?;
        new_ids.extend(ids.iter().copied());
        mapping.extend(counters.into_iter().zip(ids));
    }

    let resolved = actions
        .into_iter()
        .map(|action| match action {
            WriteAction::Add {
                item: ItemId::Volatile(c),
                kind,
                tags,
            } => WriteAction::Add {
                item: ItemId::Stored(*mapping.get(&c).unwrap()),
                kind,
                tags,
            },
            WriteAction::Add {
                item: ItemId::Settling(_, c),
                kind,
                tags,
            } => WriteAction::Add {
                item: ItemId::Stored(*mapping.get(&c).unwrap()),
                kind,
                tags,
            },
            other => other,
        })
        .collect();

    Ok((resolved, new_ids))
}

// ──────────────────────────────────────────────
// 組み込み型定義（Sys 区画）の初回実体化
// ──────────────────────────────────────────────

// Sys 区画の id を持つが definitions にまだ行が無い Add に、
// registry から導出した kind/definition を補って行を作れるようにする。
// 行が既にあれば触らない（通常の rank/tag 更新に任せる）。
fn inject_builtin_definitions(
    store: &Store,
    registry: &crate::tag::TagRegistry,
    actions: Vec<WriteAction>,
) -> Result<Vec<WriteAction>> {
    let sys_ids: Vec<i64> = actions
        .iter()
        .filter_map(|a| match a {
            WriteAction::Add { item, .. } if item.is_stored() => {
                let id = item.as_i64();
                (Origin::within(id) == Origin::Builtin).then_some(id)
            }
            _ => None,
        })
        .collect();

    if sys_ids.is_empty() {
        return Ok(actions);
    }

    let existing = existing_item_ids(store, &sys_ids)?;

    Ok(actions
        .into_iter()
        .map(|action| match action {
            WriteAction::Add {
                item,
                kind,
                mut tags,
            } if item.is_stored() => {
                let id = item.as_i64();
                if Origin::within(id) == Origin::Builtin
                    && !existing.contains(&id)
                {
                    let offset = (id - Origin::Builtin.block_lo()) as u32;
                    if let Some(name) = registry.builtin_name_for_offset(offset)
                    {
                        tags.push(TagOp::Append(TypedTag::new(
                            SType::ItemKind,
                            "type",
                        )));
                        tags.push(TagOp::Append(TypedTag::new(
                            SType::Definition,
                            name.to_string(),
                        )));
                    }
                }
                WriteAction::Add { item, kind, tags }
            }
            other => other,
        })
        .collect())
}

// 指定 id のうち、既に definitions / item_references に行があるものの集合を返す。
pub(super) fn existing_item_ids(
    store: &Store,
    ids: &[i64],
) -> Result<std::collections::HashSet<i64>> {
    let mut out = std::collections::HashSet::new();
    for (target, tbl) in [
        (TargetTable::Definitions, Tbl::Definitions),
        (TargetTable::ItemReferences, Tbl::ItemReferences),
    ] {
        let path = store.path_for_target(target);
        if !path.exists() {
            continue;
        }
        let sql = Query::select()
            .column(Col::ItemId)
            .from_subquery(parquet_query(&path.to_string_lossy()), tbl)
            .and_where(Expr::col(Col::ItemId).is_in(ids.to_vec()))
            .to_owned();
        out.extend(crate::query::fetcher::fetch_ids(&store.conn, &sql)?);
    }
    Ok(out)
}

// ──────────────────────────────────────────────
// カスケード削除（File-origin）
// ──────────────────────────────────────────────

pub(crate) fn cascade_delete_file_tables(
    store: &Store,
    item_ids: &[ItemId],
) -> Result<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = item_ids.iter().map(|id| id.as_i64()).collect();
    for target in [
        TargetTable::FileReferences,
        TargetTable::Locations,
        TargetTable::TagsByLocation,
        TargetTable::BaseTags,
    ] {
        cascade_delete_from(store, target, &ids)?;
    }
    Ok(())
}

fn cascade_delete_from(
    store: &Store,
    target: TargetTable,
    ids: &[i64],
) -> Result<()> {
    let path = store.path_for_target(target);
    if !path.exists() {
        return Ok(());
    }
    let mut q = parquet_query(&path.to_string_lossy());
    q.and_where(Expr::col(Col::ItemId).is_not_in(ids.to_vec()));
    q.save_parquet(&store.conn, &path)
}

// ──────────────────────────────────────────────
// 単体テスト（型確認）
// ──────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tag::TagRegistry;
    use crate::types::{SType, TagType};

    fn add(id: i64, ops: Vec<TagOp>) -> WriteAction {
        WriteAction::Add {
            item: ItemId::Stored(id),
            kind: ItemKind::Item,
            tags: ops,
        }
    }

    fn del(id: i64, targets: Vec<DeleteTarget>) -> WriteAction {
        WriteAction::Delete {
            item: ItemId::Stored(id),
            kind: ItemKind::Item,
            tags: targets,
        }
    }

    #[test]
    fn replaced_single_values_count_as_updates_only() {
        let actions = [
            del(1, vec![DeleteTarget::Type(TagType::from("name"))]),
            add(1, vec![TagOp::Replace(TypedTag::new("name", "foo"))]),
        ];
        assert_eq!(count_changes(&actions), (1, 0));
    }

    #[test]
    fn removed_tags_count_even_beside_additions() {
        let actions = [
            add(1, vec![TagOp::Append(TypedTag::new("status", "A"))]),
            del(1, vec![DeleteTarget::Tag(TypedTag::new("project", "A"))]),
            add(2, vec![TagOp::Replace(TypedTag::new("name", "foo"))]),
            del(
                2,
                vec![
                    DeleteTarget::Type(TagType::from("name")),
                    DeleteTarget::Tag(TypedTag::new("project", "A")),
                ],
            ),
        ];
        assert_eq!(count_changes(&actions), (2, 2));
    }

    #[test]
    fn a_type_replaced_once_counts_once_however_many_times_it_was_cleared() {
        let actions = [
            del(1, vec![DeleteTarget::Type(TagType::from("name"))]),
            del(1, vec![DeleteTarget::Type(TagType::from("name"))]),
            add(1, vec![TagOp::Replace(TypedTag::new("name", "A"))]),
            del(1, vec![DeleteTarget::Tag(TypedTag::new("project", "A"))]),
        ];
        assert_eq!(count_changes(&actions), (1, 1));
    }

    #[test]
    fn tags_given_to_an_existing_item_do_not_pile_up() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        crate::indexing::Indexer::new(&store, &reg)
            .initialize_tables()
            .unwrap();
        let id = Origin::File.block_lo() + 7;
        let append = |t: &str, l: &str| TagOp::Append(TypedTag::new(t, l));
        let own = vec![
            append("project", "S"),
            append("status", "old"),
            append("memo", "kept"),
        ];
        write(&store, &reg, vec![add(id, own)], None).unwrap();
        let given = add(
            0,
            vec![
                append("project", "B"),
                append("project", "S"),
                TagOp::Replace(TypedTag::new("status", "new")),
                TagOp::Append(TypedTag::new(SType::Filelink, id)),
            ],
        );
        for _ in 0..2 {
            let actions = given.clone().onto_existing(ItemId::Stored(id));
            assert_eq!(count_changes(&actions), (3, 0));
            write(&store, &reg, actions, None).unwrap();
            let path = store.path_for_target(TargetTable::UserTags);
            let sql = Query::select()
                .column(Col::Type)
                .expr(BiticalType::label_coalesce_expr())
                .from_subquery(
                    parquet_query(&path.to_string_lossy()),
                    Tbl::UserTags,
                )
                .to_string(PostgresQueryBuilder);
            let mut stmt = store.conn.prepare(&sql).unwrap();
            let mut tags: Vec<String> = stmt
                .query_map([], |r| {
                    let (tag_type, label): (String, String) =
                        (r.get(0)?, r.get(1)?);
                    Ok(format!("{tag_type}:{label}"))
                })
                .unwrap()
                .collect::<duckdb::Result<_>>()
                .unwrap();
            tags.sort();
            assert_eq!(
                tags,
                ["memo:kept", "project:B", "project:S", "status:new"]
            );
        }
    }

    #[test]
    fn removed_types_without_additions_count_as_deletions() {
        let actions = [del(
            1,
            vec![
                DeleteTarget::Type(TagType::from("project")),
                DeleteTarget::Type(SType::ItemId.into()),
            ],
        )];
        assert_eq!(count_changes(&actions), (0, 2));
    }

    #[test]
    fn write_action_variants_are_constructible() {
        let add = WriteAction::Add {
            item: ItemId::Volatile(0),
            kind: ItemKind::Tag,
            tags: vec![
                TagOp::Append(TypedTag::new("project", "A")),
                TagOp::Append(TypedTag::new(SType::ItemKind, "tag")),
                TagOp::Append(TypedTag::new(SType::Definition, "project:A")),
            ],
        };
        assert!(matches!(add, WriteAction::Add { .. }));

        let del = WriteAction::Delete {
            item: ItemId::Stored(42),
            kind: ItemKind::Item,
            tags: vec![
                DeleteTarget::Type(TagType::from("project")),
                DeleteTarget::Tag(TypedTag::new("project", "A")),
            ],
        };
        assert!(matches!(del, WriteAction::Delete { .. }));
    }

    #[test]
    fn write_response_tracks_new_ids() {
        let resp = WriteResponse {
            updated: 3,
            deleted: 1,
            new_item_ids: vec![0, 1],
        };
        assert_eq!(resp.new_item_ids.len(), 2);
        assert_eq!(resp.updated, 3);
        assert_eq!(resp.deleted, 1);
    }

    #[test]
    fn delete_target_type_item_id_for_cascade() {
        let target = DeleteTarget::Type(TagType::Base(SType::ItemId));
        assert!(matches!(
            target,
            DeleteTarget::Type(TagType::Base(SType::ItemId))
        ));
    }

    #[test]
    fn rank_tag_is_stored_as_a_user_tags_row() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db")).unwrap();
        crate::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();

        write(
            &store,
            &registry,
            vec![WriteAction::Add {
                item: ItemId::Volatile(0),
                kind: ItemKind::Item,
                tags: vec![TagOp::Append(TypedTag::new(SType::Rank, 9i64))],
            }],
            None,
        )
        .unwrap();

        let path = store.path_for_target(TargetTable::UserTags);
        let count: i64 = store
            .conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM read_parquet('{}') \
                     WHERE type = 'rank' AND label_int = 9",
                    path.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_collect_types_for_items() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db")).unwrap();
        crate::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();

        write(
            &store,
            &registry,
            vec![WriteAction::Add {
                item: ItemId::Volatile(0),
                kind: ItemKind::Item,
                tags: vec![TagOp::Append(TypedTag::new("category", "docs"))],
            }],
            None,
        )
        .unwrap();

        let types = collect_types_for_items(
            &store.conn,
            &store,
            &registry,
            &[ItemId::from(0)],
        )
        .unwrap();
        assert!(types.contains(&"category".to_string()));
    }

    #[test]
    fn test_write_updates_tags_partition() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tag::TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db")).unwrap();
        crate::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        crate::db::tags::generate_tags_hive_partitioned(
            &store,
            &store.conn,
            &registry,
        )
        .unwrap();

        write(
            &store,
            &registry,
            vec![WriteAction::Add {
                item: ItemId::Volatile(0),
                kind: ItemKind::Item,
                tags: vec![TagOp::Append(TypedTag::new("category", "docs"))],
            }],
            None,
        )
        .unwrap();

        let part_dir =
            store.tags_origin_dir(Origin::User).join("type=category");
        assert!(part_dir.exists());
        assert!(part_dir.join("data.parquet").exists());
    }

    #[test]
    fn test_extract_action_tag_types_and_cascade_ids() {
        let actions = vec![
            WriteAction::Add {
                item: ItemId::from(1),
                kind: ItemKind::Item,
                tags: vec![TagOp::Append(TypedTag::new("project", "alpha"))],
            },
            WriteAction::Delete {
                item: ItemId::from(1),
                kind: ItemKind::Item,
                tags: vec![
                    DeleteTarget::Tag(TypedTag::new("status", "done")),
                    DeleteTarget::Type(TagType::Custom("priority".to_string())),
                    DeleteTarget::Type(TagType::Base(SType::ItemId)),
                ],
            },
        ];
        let types = extract_action_tag_types(&actions);
        assert!(types.contains("project"));
        assert!(types.contains("status"));
        assert!(types.contains("priority"));
        assert!(!types.contains("item_id"));

        let cascade_ids = extract_cascade_item_ids(&actions);
        assert_eq!(cascade_ids, vec![ItemId::from(1)]);
    }

    #[test]
    fn test_write_filters_excluded_tags() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        crate::indexing::Indexer::new(&store, &TagRegistry::with_standard())
            .initialize_tables()
            .unwrap();

        let registry = TagRegistry::with_standard();
        let actions = vec![WriteAction::Add {
            item: ItemId::from(1),
            kind: ItemKind::Item,
            tags: vec![TagOp::Append(TypedTag::new("mtime", "2026-01-01"))],
        }];

        write(&store, &registry, actions, None).unwrap();
        assert!(!store
            .tags_origin_dir(Origin::File)
            .join("type=mtime")
            .exists());
    }

    #[test]
    fn test_sync_tags_partitions_cleanup_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // create a dummy corrupted partition dir
        let part_dir = store.tags_origin_dir(Origin::User).join("type=broken");
        std::fs::create_dir_all(&part_dir).unwrap();
        assert!(part_dir.exists());

        let mut modified = rustc_hash::FxHashSet::default();
        modified.insert("broken".to_string());
        let reg = crate::tag::TagRegistry::with_standard();
        let res = sync_tags_partitions(&store, &reg, &modified);
        assert!(res.is_err());
        assert!(part_dir.exists());
        assert!(store.tags_dir().exists());
    }

    #[test]
    fn test_sync_tags_partitions_keeps_partition_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let part_dir = store.tags_origin_dir(Origin::User).join("type=broken");
        std::fs::create_dir_all(&part_dir).unwrap();
        std::fs::write(part_dir.join("data.parquet"), b"keep").unwrap();
        let tmp_part = store.temp_tags_dir().join("type=broken");
        std::fs::create_dir_all(&tmp_part).unwrap();
        std::fs::write(tmp_part.join("data.parquet.tmp"), b"tmp").unwrap();
        let mut modified = rustc_hash::FxHashSet::default();
        modified.insert("broken".to_string());
        let reg = crate::tag::TagRegistry::with_standard();
        let res = sync_tags_partitions(&store, &reg, &modified);
        assert!(res.is_err());
        assert!(part_dir.join("data.parquet").exists());
        assert!(store.tags_dir().exists());
        assert!(!tmp_part.exists());
    }

    #[test]
    fn test_definition_partition_types_from_actions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let actions = vec![
            WriteAction::Add {
                item: ItemId::Volatile(0),
                kind: ItemKind::Tag,
                tags: vec![
                    TagOp::Append(TypedTag::new(SType::ItemKind, "tag")),
                    TagOp::Append(TypedTag::new(
                        SType::Definition,
                        "project:foo",
                    )),
                ],
            },
            WriteAction::Add {
                item: ItemId::Volatile(1),
                kind: ItemKind::Type,
                tags: vec![
                    TagOp::Append(TypedTag::new(SType::ItemKind, "type")),
                    TagOp::Append(TypedTag::new(SType::Definition, "score")),
                ],
            },
        ];
        let types = definition_partition_types(&store, &actions);
        assert!(types.contains("project"));
        assert!(types.contains("type"));
    }

    fn partition_labels(store: &Store, tag_type: &str) -> Vec<String> {
        let part = store
            .tags_origin_dir(Origin::User)
            .join(format!("type={tag_type}/data.parquet"));
        if !part.exists() {
            return Vec::new();
        }
        store
            .conn
            .prepare(&format!(
                "SELECT label FROM read_parquet('{}')",
                part.display().to_string().replace('\'', "''")
            ))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn test_definition_item_write_refreshes_tag_partition() {
        let dir = tempfile::tempdir().unwrap();
        let registry = TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db")).unwrap();
        crate::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        crate::db::tags::generate_tags_hive_partitioned(
            &store,
            &store.conn,
            &registry,
        )
        .unwrap();
        let resp = write(
            &store,
            &registry,
            vec![WriteAction::Add {
                item: ItemId::Volatile(0),
                kind: ItemKind::Tag,
                tags: vec![
                    TagOp::Append(TypedTag::new(SType::ItemKind, "tag")),
                    TagOp::Append(TypedTag::new(
                        SType::Definition,
                        "project:orphan",
                    )),
                ],
            }],
            None,
        )
        .unwrap();
        let labels = partition_labels(&store, "project");
        assert!(labels.contains(&"orphan".to_string()), "{labels:?}");
        let id = resp.new_item_ids[0];
        write(
            &store,
            &registry,
            vec![WriteAction::Delete {
                item: ItemId::Stored(id),
                kind: ItemKind::Tag,
                tags: vec![DeleteTarget::Type(TagType::Base(SType::ItemId))],
            }],
            None,
        )
        .unwrap();
        let labels = partition_labels(&store, "project");
        assert!(!labels.contains(&"orphan".to_string()), "{labels:?}");
    }

    #[test]
    fn test_cascade_delete_file_tables_keeps_user_tags() {
        let dir = tempfile::tempdir().unwrap();
        let registry = TagRegistry::with_standard();
        let store = Store::open(dir.path().join("db")).unwrap();
        crate::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        let id = Origin::File.block_lo() + 1;
        write(
            &store,
            &registry,
            vec![WriteAction::Add {
                item: ItemId::Stored(id),
                kind: ItemKind::File,
                tags: vec![TagOp::Append(TypedTag::new("memo", "keep"))],
            }],
            None,
        )
        .unwrap();
        let bt_p = store.path_for_target(TargetTable::BaseTags);
        store
            .conn
            .execute(
                &format!(
                    "COPY (SELECT {}::BIGINT AS item_id, 'itemfile'::VARCHAR AS type, \
                     '/tmp/1.itemfile'::VARCHAR AS label_str, \
                     NULL::BIGINT AS label_int, NULL::DOUBLE AS label_double, \
                     NULL::BOOLEAN AS label_bool) TO '{}' (FORMAT PARQUET)",
                    id,
                    bt_p.to_string_lossy()
                ),
                [],
            )
            .unwrap();

        cascade_delete_file_tables(&store, &[ItemId::Stored(id)]).unwrap();
        let bt_cnt: i64 = store
            .conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM read_parquet('{}')",
                    bt_p.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bt_cnt, 0);
        let ut_p = store.path_for_target(TargetTable::UserTags);
        let ut_cnt: i64 = store
            .conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM read_parquet('{}')",
                    ut_p.to_string_lossy()
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ut_cnt, 1);
    }
}

pub(crate) fn collect_types_for_items(
    conn: &duckdb::Connection,
    store: &Store,
    registry: &crate::tag::TagRegistry,
    item_ids: &[ItemId],
) -> Result<Vec<String>> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = item_ids.iter().map(|id| id.as_i64()).collect();

    let mut queries = Vec::new();

    let loc_path = store.path_for_target(TargetTable::TagsByLocation);
    if loc_path.exists() {
        let mut loc_q = Query::select();
        loc_q
            .column(Col::Type)
            .from_subquery(
                crate::util::parquet_query(&loc_path.to_string_lossy()),
                Tbl::TagsByLocation,
            )
            .and_where(Expr::col(Col::ItemId).is_in(ids.clone()));
        queries.push(loc_q);
    }

    let user_path = store.path_for_target(TargetTable::UserTags);
    if user_path.exists() {
        let mut user_q = Query::select();
        user_q
            .column(Col::Type)
            .from_subquery(
                crate::util::parquet_query(&user_path.to_string_lossy()),
                Tbl::UserTags,
            )
            .and_where(Expr::col(Col::ItemId).is_in(ids.clone()));
        queries.push(user_q);
    }

    let base_path = store.path_for_target(TargetTable::BaseTags);
    if base_path.exists() {
        let mut base_q = Query::select();
        base_q
            .column(Col::Type)
            .from_subquery(
                crate::util::parquet_query(&base_path.to_string_lossy()),
                Tbl::BaseTags,
            )
            .and_where(Expr::col(Col::ItemId).is_in(ids));
        let excluded = registry.get_excluded_from_tags();
        if !excluded.is_empty() {
            base_q.and_where(Expr::col(Col::Type).is_not_in(excluded));
        }
        queries.push(base_q);
    }

    if queries.is_empty() {
        return Ok(Vec::new());
    }

    let mut combined_q = queries.remove(0);
    for q in queries {
        combined_q.union(UnionType::All, q);
    }

    let mut q = Query::select();
    q.distinct()
        .column(Col::Type)
        .from_subquery(combined_q, Tbl::ItemTags);

    let sql = q.to_string(PostgresQueryBuilder);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    rows.collect::<duckdb::Result<Vec<_>>>().map_err(Into::into)
}

fn push_definition_type(
    out: &mut rustc_hash::FxHashSet<String>,
    kind: &str,
    content: &str,
) {
    match kind {
        "tag" => {
            let Some((ty, label)) = content.split_once(':') else {
                return;
            };
            if !ty.is_empty() && !label.is_empty() {
                out.insert(ty.to_string());
            }
        }
        "type" if !content.is_empty() => {
            out.insert("type".to_string());
        }
        _ => {}
    }
}

fn push_stored_definition(
    store: &Store,
    id: i64,
    out: &mut rustc_hash::FxHashSet<String>,
) {
    let path = store.path_for_target(TargetTable::Definitions);
    if !path.exists() {
        return;
    }
    let mut q = Query::select();
    q.column(Col::ItemKind)
        .column(Col::Definition)
        .from_subquery(parquet_query(&path.to_string_lossy()), Tbl::Definitions)
        .and_where(Expr::col(Col::ItemId).eq(id));
    let sql = q.to_string(PostgresQueryBuilder);
    let Ok(mut stmt) = store.conn.prepare(&sql) else {
        return;
    };
    let Ok(mut rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) else {
        return;
    };
    if let Some(Ok((kind, definition))) = rows.next() {
        push_definition_type(out, &kind, &definition);
    }
}

fn definition_kind_and_def(tags: &[TagOp]) -> (Option<String>, Option<String>) {
    let mut kind = None;
    let mut definition = None;
    for op in tags {
        let tag = match op {
            TagOp::Append(t) | TagOp::Replace(t) => t,
        };
        match tag.tag_type() {
            TagType::Base(SType::ItemKind) => kind = Some(tag.as_str()),
            TagType::Base(SType::Definition) => definition = Some(tag.as_str()),
            _ => {}
        }
    }
    (kind, definition)
}

fn definition_partition_types(
    store: &Store,
    actions: &[WriteAction],
) -> rustc_hash::FxHashSet<String> {
    let mut out = rustc_hash::FxHashSet::default();
    for action in actions {
        match action {
            WriteAction::Add { item, tags, .. } => {
                let (kind, definition) = definition_kind_and_def(tags);
                if let (Some(k), Some(d)) = (kind, definition) {
                    push_definition_type(&mut out, &k, &d);
                }
                if let ItemId::Stored(id) = item {
                    push_stored_definition(store, *id, &mut out);
                }
            }
            WriteAction::Delete { item, tags, .. } => {
                for target in tags {
                    let DeleteTarget::Tag(tag) = target else {
                        continue;
                    };
                    if tag.tag_type() != TagType::Base(SType::Definition) {
                        continue;
                    }
                    push_definition_type(&mut out, "tag", &tag.as_str());
                }
                if let ItemId::Stored(id) = item {
                    push_stored_definition(store, *id, &mut out);
                }
            }
        }
    }
    out
}

fn extract_action_tag_types(
    actions: &[WriteAction],
) -> rustc_hash::FxHashSet<String> {
    let mut types = rustc_hash::FxHashSet::default();
    for action in actions {
        match action {
            WriteAction::Add { tags, .. } => {
                for tag_op in tags {
                    let tag = match tag_op {
                        TagOp::Append(t) | TagOp::Replace(t) => t,
                    };
                    types.insert(tag.tag_type().as_str().to_string());
                }
            }
            WriteAction::Delete { tags, .. } => {
                for target in tags {
                    match target {
                        DeleteTarget::Tag(t) => {
                            types.insert(t.tag_type().as_str().to_string());
                        }
                        DeleteTarget::Type(tt) => {
                            if tt.as_str() != "item_id" {
                                types.insert(tt.as_str().to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    types
}

fn extract_cascade_item_ids(actions: &[WriteAction]) -> Vec<ItemId> {
    let mut ids = Vec::new();
    for action in actions {
        if let WriteAction::Delete { item, tags, .. } = action {
            for target in tags {
                if matches!(
                    target,
                    DeleteTarget::Type(TagType::Base(SType::ItemId))
                ) {
                    ids.push(*item);
                }
            }
        }
    }
    ids
}

pub(crate) fn sync_tags_partitions(
    store: &Store,
    registry: &crate::tag::TagRegistry,
    modified_types: &rustc_hash::FxHashSet<String>,
) -> Result<()> {
    let types_vec: Vec<&str> =
        modified_types.iter().map(|s| s.as_str()).collect();
    let result = crate::db::tags::update_tags_partitions(
        store,
        &store.conn,
        registry,
        &types_vec,
    );
    if result.is_err() {
        if store.temp_tags_dir().exists() {
            let _ = std::fs::remove_dir_all(store.temp_tags_dir());
        }
        for origin in Origin::iter() {
            for tag_type in &types_vec {
                let tmp_file = crate::db::tags::type_partition_dir(
                    &store.tags_origin_dir(origin),
                    tag_type,
                )
                .join("data.parquet.tmp");
                if tmp_file.exists() {
                    let _ = std::fs::remove_file(tmp_file);
                }
            }
        }
    }
    result
}
