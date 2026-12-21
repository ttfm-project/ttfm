use crate::db::{Col, Store, TargetTable, Tbl};
use crate::edit::modify::{self, ResolvedNode};
use crate::edit::QueryType;
use crate::indexing::indexer::top_level;
use crate::itemfile::{
    contains_managed_dir, detect_absent_villa, device_of, existing_parent,
    is_managed_excluded_path, resolve_itemfile_destination,
    resolve_itemfile_destination_excluding_dir, writable, ItemfileDest,
    PlannedVilla,
};
use crate::query::error::{Warning, WarningSink};
use crate::response::Item;
use crate::tag::{EditStrategy, FileAttr, TagRegistry};
use crate::types::{
    ItemId, ItemKind, Label, PathComponents, SType, TagType, TypedTag,
};
use crate::util::parquet_query;
use anyhow::{anyhow, bail, Context, Result};
use path_slash::PathExt as _;
use sea_query::{Expr, PostgresQueryBuilder, Query};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::{self, Formatter};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub fn path_components(
    tag_type: &TagType,
    registry: &TagRegistry,
) -> &'static [SType] {
    registry
        .get(tag_type.as_str())
        .and_then(|f| f.edit())
        .map(|e| e.path_components())
        .unwrap_or(&[])
}

pub fn check_location_tag(
    tag_types: &[TagType],
    registry: &TagRegistry,
) -> Result<()> {
    let mut seen: Vec<(SType, TagType)> = vec![];
    for tt in tag_types {
        for c in path_components(tt, registry) {
            if let Some((_, prev)) = seen.iter().find(|(s, _)| s == c) {
                bail!("'{tt}' and '{prev}' both set the path component '{c}'");
            }
            seen.push((*c, tt.clone()));
        }
    }
    Ok(())
}

pub(crate) fn is_itemfile_edit_type(tt: &TagType) -> bool {
    matches!(tt, TagType::Base(SType::Itemdata | SType::ItemfileType))
}

pub fn is_fs_strategy(s: EditStrategy) -> bool {
    matches!(s, EditStrategy::Relocate | EditStrategy::SetFileAttr)
}

pub fn is_fs_node(n: &ResolvedNode, query_type: QueryType) -> bool {
    if is_fs_strategy(n.strategy) || is_itemfile_edit_type(&n.tag_type) {
        return true;
    }
    query_type == QueryType::Untag
        && matches!(n.tag_type, TagType::Base(SType::ItemId | SType::Itemfile))
}

pub fn file_attr_of(
    tag_type: &TagType,
    label: &Label,
    registry: &TagRegistry,
) -> Result<FileAttr> {
    registry
        .get(tag_type.as_str())
        .and_then(|f| f.edit())
        .map(|e| e.file_attr(label))
        .unwrap_or_else(|| {
            bail!("tag type '{tag_type}' sets no file attribute")
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsMove {
    pub item: ItemId,
    pub from: PathBuf,
    pub to: PathBuf,
    pub crossed: bool,
    pub(super) index_dir: PathBuf,
    pub is_itemfile_restore: bool,
    pub clears_user_itemfile_type: bool,
    pub needs_rebind: bool,
    pub replaced_notice: bool,
    pub rebind_target: Option<(crate::types::FileRef, Option<i64>, bool)>,
}

pub struct FsAttr {
    pub item: ItemId,
    pub from: PathBuf,
    pub attr: FileAttr,
    pub is_itemfile: bool,
}

#[derive(Clone, Debug)]
pub struct FsDelete {
    pub item: ItemId,
    pub path: PathBuf,
    pub is_itemfile: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateSource {
    Content(String),
    Bytes(Vec<u8>),
    Copy(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FsCreate {
    pub item: ItemId,
    pub source: CreateSource,
    pub to: PathBuf,
    pub slot: Option<i64>,
    pub members: Vec<(PathBuf, ItemId)>,
    pub carried: Vec<TypedTag>,
    pub is_gztext: bool,
    pub(super) index_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsItemdata {
    pub item: ItemId,
    pub slot_file: PathBuf,
    pub itemfile_root: PathBuf,
    pub data: String,
    pub gz: bool,
    pub is_untag: bool,
    pub type_change: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsItemfileType {
    pub item: ItemId,
    pub slot_file: PathBuf,
    pub itemfile_root: PathBuf,
    pub to_gz: bool,
}

impl FsCreate {
    pub fn entries(&self) -> impl Iterator<Item = (ItemId, PathBuf)> + '_ {
        std::iter::once((self.item, self.to.clone())).chain(
            self.members
                .iter()
                .map(|(rel, id)| (*id, self.to.join(rel))),
        )
    }
}

pub enum Place {
    Path(PathBuf),
    Itemfile(String),
}

pub struct CreateRequest {
    pub item: ItemId,
    pub source: CreateSource,
    pub place: Place,
    pub members: Vec<(PathBuf, ItemId)>,
    pub carried: Vec<TypedTag>,
    pub is_gztext: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsHouse {
    pub item: ItemId,
    pub real_path: PathBuf,
    pub symlinks: Vec<PathBuf>,
    pub itemfile_path: PathBuf,
    pub crossed: bool,
    pub candidate_names: Vec<String>,
    pub resolved_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsDeleteItemfile {
    pub item: ItemId,
    pub path: PathBuf,
    pub clears_user_itemfile_type: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescendantFile {
    pub item: ItemId,
    pub symlinks: Vec<PathBuf>,
    pub real_path: Option<PathBuf>,
    pub all_in_dir_paths: Vec<PathBuf>,
    pub has_outside_links: bool,
    pub itemfile_dest: Option<ItemfileDest>,
    pub candidate_names: Vec<String>,
    pub has_user_name: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonEmptyDirPlan {
    pub dir_item: ItemId,
    pub dir_path: PathBuf,
    pub all_delete_items: Vec<ItemId>,
    pub all_delete_paths: Vec<PathBuf>,
    pub sub_dir_items: Vec<ItemId>,
    pub sub_dir_paths: Vec<PathBuf>,
    pub descendants: Vec<DescendantFile>,
    pub planned_villas: Vec<PlannedVilla>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FsItemfileConflict {
    pub item: ItemId,
    /// `Some(slot_file)` for existing `Itemfile`, `None` for `item_kind:item`.
    pub path: Option<PathBuf>,
    pub current_type: String,
    pub data_candidates: Vec<String>,
    pub type_candidates: Vec<String>,
    pub filename: Option<String>,
    pub carried: Vec<TypedTag>,
    pub pending_attrs: Vec<FileAttr>,
}

#[derive(Default)]
pub struct FsPlan {
    pub moves: Vec<FsMove>,
    pub creates: Vec<FsCreate>,
    pub attrs: Vec<FsAttr>,
    pub itemdatas: Vec<FsItemdata>,
    pub itemfile_types: Vec<FsItemfileType>,
    pub itemfile_conflicts: Vec<FsItemfileConflict>,
    pub deletes: Vec<FsDelete>,
    pub houses: Vec<FsHouse>,
    pub delete_itemfiles: Vec<FsDeleteItemfile>,
    pub non_empty_dirs: Vec<NonEmptyDirPlan>,
    pub new_villas: Vec<PlannedVilla>,
    pub mkdirs: Vec<PathBuf>,
    pub issues: Vec<FsIssue>,
    pub outside_index: HashSet<PathBuf>,
    pub replaced_files: Vec<(ItemId, PathBuf)>,
}

impl FsPlan {
    pub fn merge(mut self, other: FsPlan) -> FsPlan {
        self.moves.extend(other.moves);
        self.creates.extend(other.creates);
        self.attrs.extend(other.attrs);
        self.itemdatas.extend(other.itemdatas);
        self.itemfile_types.extend(other.itemfile_types);
        self.itemfile_conflicts.extend(other.itemfile_conflicts);
        self.deletes.extend(other.deletes);
        self.houses.extend(other.houses);
        self.delete_itemfiles.extend(other.delete_itemfiles);
        self.non_empty_dirs.extend(other.non_empty_dirs);
        self.new_villas.extend(other.new_villas);
        self.mkdirs.extend(other.mkdirs);
        self.issues.extend(other.issues);
        self.outside_index.extend(other.outside_index);
        self.replaced_files.extend(other.replaced_files);
        self
    }

    pub fn warn_unsupported(
        &mut self,
        sink: &mut dyn WarningSink,
    ) -> HashSet<ItemId> {
        self.warn_unsupported_split(sink).0
    }

    /// 対象外アイテムを警告出力しつつ `issues` から取り除き、
    /// `(全スキップ対象, itemdata 対象外により編集自体を中断すべき対象)` を返す。
    pub fn warn_unsupported_split(
        &mut self,
        sink: &mut dyn WarningSink,
    ) -> (HashSet<ItemId>, HashSet<ItemId>) {
        let mut skipped = HashSet::new();
        let mut itemdata_skipped = HashSet::new();
        self.issues.retain(|i| {
            let (item, is_itemdata) = match i {
                FsIssue::CreateUnsupported(item) => (*item, false),
                FsIssue::ItemdataUnsupported(item, _) => (*item, true),
                _ => return true,
            };
            sink.warn(Warning(format!("{i} (not performed)")));
            skipped.insert(item);
            if is_itemdata {
                itemdata_skipped.insert(item);
            }
            false
        });
        if !itemdata_skipped.is_empty() {
            self.attrs.retain(|a| !itemdata_skipped.contains(&a.item));
            self.moves.retain(|m| !itemdata_skipped.contains(&m.item));
            self.creates.retain(|c| !itemdata_skipped.contains(&c.item));
            self.itemdatas
                .retain(|d| !itemdata_skipped.contains(&d.item));
            self.itemfile_types
                .retain(|ft| !itemdata_skipped.contains(&ft.item));
            self.itemfile_conflicts
                .retain(|c| !itemdata_skipped.contains(&c.item));
        }
        (skipped, itemdata_skipped)
    }

    pub fn warn_villa_fallbacks(&self, sink: &mut dyn WarningSink) {
        for v in &self.new_villas {
            if v.fallback_from_root {
                let name = v.path.file_name().unwrap_or_default();
                let root_villa = v.drive_root.join(name);
                sink.warn(Warning(format!(
                    "cannot create Villa at {root_villa:?}; \
                     falling back to {:?}",
                    v.path
                )));
            }
        }
    }
}

#[derive(Debug)]
pub struct Moved {
    pub item: ItemId,
    pub from: PathBuf,
    pub to: PathBuf,
    pub crossed: bool,
    index_dir: PathBuf,
    pub is_itemfile_restore: bool,
    pub clears_user_itemfile_type: bool,
    pub needs_rebind: bool,
    pub rebind_target: Option<(crate::types::FileRef, Option<i64>, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrSet {
    pub item: ItemId,
    pub path: PathBuf,
    pub is_itemfile: bool,
    pub itemfile_type_change: Option<bool>,
    pub cleared_itemdata: bool,
}

#[derive(Default, Debug)]
pub struct FsOutcome {
    pub moved: Vec<Moved>,
    pub created: Vec<FsCreate>,
    pub new_ids: HashMap<ItemId, ItemId>,
    pub attrs_set: Vec<AttrSet>,
    pub deleted: Vec<FsDelete>,
    pub housed: Vec<FsHouse>,
    pub deleted_itemfiles: Vec<FsDeleteItemfile>,
}

impl FsOutcome {
    pub fn target_of(&self, item: &ItemId) -> Option<&PathBuf> {
        let moved = self.moved.iter().find(|m| &m.item == item).map(|m| &m.to);
        moved.or_else(|| {
            self.created.iter().find(|c| &c.item == item).map(|c| &c.to)
        })
    }

    pub fn count(&self) -> usize {
        self.moved.len()
            + self.created.len()
            + self.attrs_set.len()
            + self.deleted.len()
            + self.housed.len()
            + self.deleted_itemfiles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FsIssue {
    NotAnItem(ItemId),
    SourceMissing(ItemId, PathBuf),
    ChainedMove(ItemId, PathBuf),
    TargetInsideSource(ItemId, PathBuf, PathBuf),
    TargetNotWritable(ItemId, PathBuf),
    MultipleLocations(ItemId, Vec<PathBuf>, Vec<FsMove>),
    NoLocation(ItemId),
    CreateUnsupported(ItemId),
    ItemdataUnsupported(ItemId, String),
    DirectoryNotEmpty(ItemId, PathBuf),
    DirectoryContainsUnindexed(ItemId, PathBuf),
    VillaAbsent(ItemId, PathBuf),
    NotEnoughSpace(PathBuf, u64),
}

impl fmt::Display for FsIssue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceMissing(i, p) => write!(f, "{i}: source {p:?} is gone"),
            Self::ChainedMove(i, p) => {
                write!(f, "{i}: {p:?} is another item's source in this edit")
            }
            Self::TargetInsideSource(i, s, p) => {
                write!(f, "{i}: {p:?} is inside {s:?}")
            }
            Self::TargetNotWritable(i, p) => {
                write!(f, "{i}: cannot write {p:?}")
            }
            Self::MultipleLocations(i, paths, _) => {
                let list: Vec<String> =
                    paths.iter().map(|p| format!("{p:?}")).collect();
                write!(f, "{i}: has several paths: {}", list.join(", "))
            }
            Self::NoLocation(i) => write!(f, "{i}: has no file to act on"),
            Self::CreateUnsupported(i) => write!(
                f,
                "{i}: has no file, and only a full 'path:' can create one"
            ),
            Self::ItemdataUnsupported(i, reason) => {
                write!(f, "{i}: {reason}")
            }
            Self::NotAnItem(i) => {
                write!(
                    f,
                    "{i}: only an item (item_kind:item) can be given a file \
                     by 'path:'"
                )
            }
            Self::DirectoryNotEmpty(i, p) => {
                write!(f, "{i}: directory {p:?} is not empty")
            }
            Self::DirectoryContainsUnindexed(i, p) => write!(
                f,
                "{i}: directory {p:?} contains unindexed files or directories"
            ),
            Self::VillaAbsent(i, p) => {
                write!(f, "{i}: itemfile {p:?} is on an absent Villa")
            }
            Self::NotEnoughSpace(d, n) => write!(f, "{d:?}: needs {n} bytes"),
        }
    }
}

fn types_of(nodes: &[ResolvedNode]) -> Vec<TagType> {
    nodes.iter().map(|n| n.tag_type.clone()).collect()
}

fn label_of(node: &ResolvedNode) -> Result<Label> {
    node.label
        .clone()
        .ok_or_else(|| anyhow!("tag type '{}' requires a value", node.tag_type))
}

fn apply_node(parts: &mut PathComponents, comps: &[SType], value: &str) {
    match comps {
        [SType::Parentdir, SType::Stem, SType::Extension] => {
            *parts = PathComponents::decompose(Path::new(value))
        }
        [SType::Stem, SType::Extension] => parts.set_filename(value),
        [SType::Parentdir] => parts.parentdir = value.to_string(),
        [SType::Stem] => parts.stem = value.to_string(),
        [SType::Extension] => parts.extension = Some(value.to_string()),
        _ => {}
    }
}

fn location_paths(item: &Item) -> Vec<PathBuf> {
    item.tags
        .get_values(&TagType::Base(SType::Path))
        .iter()
        .map(|v| PathBuf::from(v.label.as_str()))
        .collect()
}

fn writes_path(nodes: &[ResolvedNode]) -> bool {
    nodes.iter().any(|n| n.strategy == EditStrategy::Relocate)
}

fn itemfile_path(item: &Item) -> Option<PathBuf> {
    item.tags
        .get_values(&TagType::Base(SType::Itemfile))
        .first()
        .map(|v| PathBuf::from(v.label.as_str()))
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

pub(super) fn is_non_symlink(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn matches_itemfile_label(ip: &Path, label: Option<&Label>) -> bool {
    let Some(l) = label else {
        return true;
    };
    let lp = PathBuf::from(l.as_str());
    if ip == lp {
        return true;
    }
    if let (Some(a), Some(b)) =
        (canonical_location(ip), canonical_location(&lp))
    {
        return a == b;
    }
    ip.to_slash_lossy() == lp.to_slash_lossy()
}

pub(super) fn default_house_filename(
    candidate_names: &[String],
    real_path: &Path,
    item_id: i64,
) -> String {
    candidate_names
        .first()
        .cloned()
        .or_else(|| {
            real_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| item_id.to_string())
}

fn ensure_itemfile_dest_vacant(
    plan: &FsPlan,
    slot_dir: &Path,
    item_id: i64,
) -> Result<()> {
    if std::fs::symlink_metadata(slot_dir).is_ok()
        || plan
            .houses
            .iter()
            .any(|h| h.itemfile_path.parent() == Some(slot_dir))
        || plan.creates.iter().any(|c| c.to.parent() == Some(slot_dir))
    {
        bail!(
            "itemfile destination {:?} already exists (item_id {} collision)",
            slot_dir,
            item_id
        );
    }
    Ok(())
}

fn canonicalize_lenient(p: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(p)?;
    let anchor = existing_parent(&abs);
    let mut canonical = anchor
        .canonicalize()
        .with_context(|| format!("cannot resolve {anchor:?}"))?;
    canonical.extend(abs.strip_prefix(anchor)?);
    Ok(canonical)
}

fn canonical_location(p: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(p).ok()?;
    let name = abs.file_name()?;
    Some(canonicalize_lenient(abs.parent()?).ok()?.join(name))
}

fn delete_targets(item: &Item, nodes: &[ResolvedNode]) -> Vec<PathBuf> {
    let paths = location_paths(item);
    let mut seen = HashSet::new();
    nodes
        .iter()
        .flat_map(|n| match &n.label {
            None => paths.clone(),
            Some(l) => {
                let target = canonical_location(Path::new(&l.as_str()));
                paths
                    .iter()
                    .filter(|p| target.as_ref() == Some(*p))
                    .cloned()
                    .collect()
            }
        })
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

fn check_deletable_cached(
    plan: &mut FsPlan,
    item: ItemId,
    path: &Path,
    mut checked_parents: Option<&mut HashSet<PathBuf>>,
) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            plan.issues
                .push(FsIssue::SourceMissing(item, path.to_path_buf()));
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("cannot inspect {path:?}")),
        Ok(meta) => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let already_checked = checked_parents
                .as_deref()
                .is_some_and(|set| set.contains(parent));
            if !already_checked {
                if !writable(parent) {
                    plan.issues.push(FsIssue::TargetNotWritable(
                        item,
                        parent.to_path_buf(),
                    ));
                    return Ok(None);
                }
                if let Some(set) = checked_parents.as_deref_mut() {
                    set.insert(parent.to_path_buf());
                }
            }
            Ok(Some(meta))
        }
    }
}

fn check_deletable(
    plan: &mut FsPlan,
    item: ItemId,
    path: &Path,
) -> Result<Option<std::fs::Metadata>> {
    check_deletable_cached(plan, item, path, None)
}

fn plan_delete(
    plan: &mut FsPlan,
    item: ItemId,
    path: PathBuf,
    is_itemfile: bool,
) -> Result<()> {
    if check_deletable(plan, item, &path)?.is_some() {
        plan.deletes.push(FsDelete {
            item,
            path,
            is_itemfile,
        });
    }
    Ok(())
}

fn sort_bottom_up(deletes: &mut [FsDelete]) {
    deletes.sort_by(|a, b| {
        b.path
            .components()
            .count()
            .cmp(&a.path.components().count())
            .then_with(|| b.path.cmp(&a.path))
    });
}

#[derive(Clone, Debug)]
struct FileRefRecord {
    file_id: crate::types::FileRef,
    btime: Option<i64>,
    is_dir: bool,
}

fn same_live_file_identity(
    a: (crate::types::FileRef, Option<i64>),
    b: (crate::types::FileRef, Option<i64>),
) -> bool {
    a.0 == b.0 && a.1 == b.1
}

fn identity_mismatch(
    db: &FileRefRecord,
    actual_fid: crate::types::FileRef,
    actual_btime: Option<i64>,
) -> bool {
    if db.file_id.as_u64_pair().1 != actual_fid.as_u64_pair().1 {
        return true;
    }
    db.btime.is_some() && actual_btime.is_some() && db.btime != actual_btime
}

fn actual_identity(
    path: &Path,
) -> Option<(crate::types::FileRef, Option<i64>, bool)> {
    // 欠損・権限不可など取得不可の場合は呼び出し側が None として扱う
    let meta = std::fs::metadata(path).ok()?;
    let fid = crate::get_file_ref(path).ok()?;
    let btime = crate::util::SafeMetadata::new(&meta).btime();
    Some((fid, btime, meta.is_dir()))
}

fn record_if_replaced(
    plan: &mut FsPlan,
    item: ItemId,
    path: &Path,
    db_rec: Option<&FileRefRecord>,
) {
    let Some(db) = db_rec else {
        return;
    };
    let Some((fid, btime, _)) = actual_identity(path) else {
        return;
    };
    if identity_mismatch(db, fid, btime) {
        plan.replaced_files.push((item, path.to_path_buf()));
    }
}

fn ensure_same_unlink_identity(
    targets: &[PathBuf],
    remaining_reals: &[&PathBuf],
) -> Result<()> {
    for t in targets {
        if !is_non_symlink(t) {
            continue;
        }
        let Some((t_fid, t_bt, _)) = actual_identity(t) else {
            bail!(
                "cannot inspect file identity for {t:?}; \
                 run `ttfm index` first"
            );
        };
        for rem in remaining_reals {
            let Some((r_fid, r_bt, _)) = actual_identity(rem) else {
                bail!(
                    "cannot inspect file identity for {rem:?}; \
                     run `ttfm index` first"
                );
            };
            if !same_live_file_identity((t_fid, t_bt), (r_fid, r_bt)) {
                bail!(
                    "cannot unlink {t:?}: remaining path {rem:?} no longer \
                     refers to the same file; run `ttfm index` first"
                );
            }
        }
    }
    Ok(())
}

fn query_file_refs_by_items(
    store: &Store,
    item_ids: &[i64],
) -> Result<HashMap<i64, FileRefRecord>> {
    if item_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let fr_path = store.path_for_target(crate::db::TargetTable::FileReferences);
    if !fr_path.exists() {
        return Ok(HashMap::new());
    }
    let sql = sea_query::Query::select()
        .column(crate::db::Col::ItemId)
        .expr(
            sea_query::Expr::col(crate::db::Col::FileId)
                .cast_as(crate::db::BiticalType::String),
        )
        .column(crate::db::Col::Btime)
        .column(crate::db::Col::IsDir)
        .from_subquery(
            crate::util::parquet_query(&fr_path.to_string_lossy()),
            crate::db::Tbl::FileReferences,
        )
        .and_where(
            sea_query::Expr::col(crate::db::Col::ItemId)
                .is_in(item_ids.to_vec()),
        )
        .to_string(sea_query::PostgresQueryBuilder);
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, fid_str, btime, is_dir) = row?;
        if let Ok(file_id) = uuid::Uuid::parse_str(&fid_str) {
            out.insert(
                id,
                FileRefRecord {
                    file_id,
                    btime,
                    is_dir,
                },
            );
        }
    }
    Ok(out)
}

fn is_rebind_target_free(
    store: &Store,
    self_item_id: i64,
    actual_fid: crate::types::FileRef,
    actual_btime: Option<i64>,
) -> Result<bool> {
    use crate::db::{BiticalType, Col, TargetTable, Tbl};
    use sea_query::{Expr, PostgresQueryBuilder, Query};

    let fr_path = store.path_for_target(TargetTable::FileReferences);
    if fr_path.exists() {
        let mut q = Query::select();
        q.expr(Expr::cust("COUNT(*)"))
            .from_subquery(
                crate::util::parquet_query(&fr_path.to_string_lossy()),
                Tbl::FileReferences,
            )
            .and_where(Expr::col(Col::ItemId).ne(self_item_id))
            .and_where(Expr::col(Col::FileId).eq(
                Expr::val(actual_fid.to_string()).cast_as(BiticalType::Uuid),
            ));
        if let Some(bt) = actual_btime {
            q.and_where(
                Expr::col(Col::Btime)
                    .is_null()
                    .or(Expr::col(Col::Btime).eq(bt)),
            );
        }
        let sql = q.to_string(PostgresQueryBuilder);
        let count: i64 = store.conn.query_row(&sql, [], |r| r.get(0))?;
        if count > 0 {
            return Ok(false);
        }
    }

    let rf_path = store.path_for_target(TargetTable::RemovedFiles);
    if rf_path.exists() {
        let mut q = Query::select();
        q.expr(Expr::cust("COUNT(*)")).from_subquery(
            crate::util::parquet_query(&rf_path.to_string_lossy()),
            Tbl::RemovedFiles,
        );
        if let Some(bt) = actual_btime {
            let low =
                crate::util::CustomExpr::uuid_lower64(Expr::col(Col::FileId));
            let target_low = crate::util::CustomExpr::uuid_lower64(Expr::val(
                actual_fid.to_string(),
            ));
            let strict = Expr::col(Col::Btime)
                .is_not_null()
                .and(low.eq(target_low))
                .and(Expr::col(Col::Btime).eq(bt));
            let fallback = Expr::col(Col::Btime).is_null().and(
                Expr::col(Col::FileId).eq(Expr::val(actual_fid.to_string())
                    .cast_as(BiticalType::Uuid)),
            );
            q.and_where(strict.or(fallback));
        } else {
            q.and_where(Expr::col(Col::FileId).eq(
                Expr::val(actual_fid.to_string()).cast_as(BiticalType::Uuid),
            ));
        }
        let sql = q.to_string(PostgresQueryBuilder);
        let count: i64 = store.conn.query_row(&sql, [], |r| r.get(0))?;
        if count > 0 {
            return Ok(false);
        }
    }

    Ok(true)
}

fn rebind_keys_conflict(
    a: (crate::types::FileRef, Option<i64>),
    b: (crate::types::FileRef, Option<i64>),
) -> bool {
    a.0 == b.0 && (a.1.is_none() || b.1.is_none() || a.1 == b.1)
}

fn clear_colliding_rebinds(
    moves: &mut [FsMove],
    keys: &[Option<(crate::types::FileRef, Option<i64>)>],
) {
    let mut collides = vec![false; keys.len()];
    for i in 0..keys.len() {
        let Some(ki) = keys[i] else {
            continue;
        };
        for j in (i + 1)..keys.len() {
            let Some(kj) = keys[j] else {
                continue;
            };
            if rebind_keys_conflict(ki, kj) {
                collides[i] = true;
                collides[j] = true;
            }
        }
    }
    for (m, hit) in moves.iter_mut().zip(collides) {
        if hit {
            m.needs_rebind = false;
            m.rebind_target = None;
        }
    }
}

fn classify_paths_for_housing(
    plan: &mut FsPlan,
    item: ItemId,
    targets: &[PathBuf],
) -> Result<Option<(Option<PathBuf>, Vec<PathBuf>, Vec<String>)>> {
    let mut real_path: Option<PathBuf> = None;
    let mut real_identity: Option<(crate::types::FileRef, Option<i64>)> = None;
    let mut extra_links: Vec<PathBuf> = Vec::new();
    let mut candidate_names: Vec<String> = Vec::new();
    for p in targets {
        let Some(meta) = check_deletable(plan, item, p)? else {
            return Ok(None);
        };
        if meta.file_type().is_symlink() {
            extra_links.push(p.clone());
            continue;
        }
        let Some((fid, btime, _)) = actual_identity(p) else {
            bail!(
                "cannot inspect file identity for {:?}; run `ttfm index` first",
                p
            );
        };
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if !candidate_names.iter().any(|s| s == name) {
                candidate_names.push(name.to_string());
            }
        }
        if real_path.is_none() {
            real_path = Some(p.clone());
            real_identity = Some((fid, btime));
        } else {
            if !same_live_file_identity(real_identity.unwrap(), (fid, btime)) {
                bail!(
                    "cannot house item {item}: {p:?} no longer shares the \
                     same file identity as {:?}; run `ttfm index` first",
                    real_path.as_ref().unwrap()
                );
            }
            extra_links.push(p.clone());
        }
    }
    candidate_names.sort();
    Ok(Some((real_path, extra_links, candidate_names)))
}

fn plan_house_file(
    plan: &mut FsPlan,
    store: &Store,
    item: ItemId,
    targets: &[PathBuf],
    registered_villas: &[PathBuf],
    planned_villas: &mut Vec<PlannedVilla>,
) -> Result<()> {
    let Some((real_opt, extra_links, candidate_names)) =
        classify_paths_for_housing(plan, item, targets)?
    else {
        return Ok(());
    };
    let Some(real_path) = real_opt else {
        for link in extra_links {
            plan.deletes.push(FsDelete {
                item,
                path: link,
                is_itemfile: false,
            });
        }
        return Ok(());
    };
    let db_hash = store.db_created_hash()?;
    let dest = resolve_itemfile_destination(
        item.as_i64(),
        &real_path,
        &store.home_dir(),
        &db_hash,
        registered_villas,
        planned_villas,
    )?;
    ensure_itemfile_dest_vacant(plan, &dest.path, item.as_i64())?;
    if let Some(v) = &dest.new_villa {
        planned_villas.push(v.clone());
        plan.new_villas.push(v.clone());
    }
    let crossed =
        device_of(&real_path)? != device_of(existing_parent(&dest.path))?;
    let fname =
        default_house_filename(&candidate_names, &real_path, item.as_i64());
    plan.houses.push(FsHouse {
        item,
        real_path,
        symlinks: extra_links,
        itemfile_path: dest.path.join(fname),
        crossed,
        candidate_names,
        resolved_name: None,
    });
    Ok(())
}

fn query_locations_by_paths(
    store: &Store,
    keys: &[String],
) -> Result<HashMap<String, i64>> {
    let locs_path = store.path_for_target(TargetTable::Locations);
    if !locs_path.exists() || keys.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = Query::select()
        .columns([Col::Path, Col::ItemId])
        .from_subquery(
            parquet_query(&locs_path.to_string_lossy()),
            Tbl::Locations,
        )
        .and_where(Expr::col(Col::Path).is_in(keys.to_vec()))
        .to_string(PostgresQueryBuilder);
    let mut stmt = store.conn.prepare(&sql)?;
    let mut map = HashMap::new();
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (p, id) = row?;
        map.insert(p, id);
    }
    Ok(map)
}

fn query_locations_by_items(
    store: &Store,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<PathBuf>>> {
    let locs_path = store.path_for_target(TargetTable::Locations);
    if !locs_path.exists() || ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = Query::select()
        .columns([Col::ItemId, Col::Path])
        .from_subquery(
            parquet_query(&locs_path.to_string_lossy()),
            Tbl::Locations,
        )
        .and_where(Expr::col(Col::ItemId).is_in(ids.to_vec()))
        .to_string(PostgresQueryBuilder);
    let mut stmt = store.conn.prepare(&sql)?;
    let mut map: HashMap<i64, Vec<PathBuf>> = HashMap::new();
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (id, p) = row?;
        map.entry(id).or_default().push(PathBuf::from(p));
    }
    Ok(map)
}

fn query_items_with_user_name(
    store: &Store,
    ids: &[i64],
) -> Result<HashSet<i64>> {
    let ut_path = store.path_for_target(TargetTable::UserTags);
    if !ut_path.exists() || ids.is_empty() {
        return Ok(HashSet::new());
    }
    let sql = Query::select()
        .column(Col::ItemId)
        .distinct()
        .from_subquery(parquet_query(&ut_path.to_string_lossy()), Tbl::UserTags)
        .and_where(Expr::col(Col::ItemId).is_in(ids.to_vec()))
        .and_where(Expr::col(Col::Type).eq("name"))
        .to_string(PostgresQueryBuilder);
    let mut stmt = store.conn.prepare(&sql)?;
    let mut set = HashSet::new();
    for id in stmt.query_map([], |r| r.get::<_, i64>(0))? {
        set.insert(id?);
    }
    Ok(set)
}

fn path_belongs_to_dir(p: &Path, dir: &Path, canon_dir: Option<&Path>) -> bool {
    if p.starts_with(dir) {
        return true;
    }
    match (canon_dir, canonical_location(p)) {
        (Some(cd), Some(cp)) => cp.starts_with(cd),
        _ => false,
    }
}

fn sort_paths_bottom_up(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });
}

pub(super) struct DiskEntry {
    pub path: PathBuf,
    pub is_real_dir: bool,
}

pub(super) fn collect_dir_disk_entries(
    dir_path: &Path,
) -> Result<Vec<DiskEntry>> {
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(dir_path).min_depth(1) {
        let entry =
            entry.with_context(|| format!("cannot read {dir_path:?}"))?;
        let is_real_dir = entry.file_type().is_dir();
        entries.push(DiskEntry {
            path: entry.into_path(),
            is_real_dir,
        });
    }
    Ok(entries)
}

fn check_dir_entries_deletable(
    plan: &mut FsPlan,
    dir_item: ItemId,
    disk_entries: &[DiskEntry],
) -> Result<bool> {
    let mut checked_parents = HashSet::new();
    for entry in disk_entries {
        if check_deletable_cached(
            plan,
            dir_item,
            &entry.path,
            Some(&mut checked_parents),
        )?
        .is_none()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn resolve_indexed_child_ids<'a>(
    store: &Store,
    disk_entries: &'a [DiskEntry],
    dir_item: ItemId,
) -> Result<Option<HashMap<i64, Vec<&'a DiskEntry>>>> {
    let mut lookup_keys: Vec<String> = Vec::new();
    for entry in disk_entries {
        lookup_keys.push(entry.path.to_slash_lossy().to_string());
        if let Some(c) = canonical_location(&entry.path) {
            lookup_keys.push(c.to_slash_lossy().to_string());
        }
    }
    lookup_keys.sort();
    lookup_keys.dedup();
    let path_to_id = query_locations_by_paths(store, &lookup_keys)?;

    let mut by_id: HashMap<i64, Vec<&'a DiskEntry>> = HashMap::new();
    for entry in disk_entries {
        let exact = entry.path.to_slash_lossy().to_string();
        let found = path_to_id.get(&exact).copied().or_else(|| {
            canonical_location(&entry.path).and_then(|c| {
                path_to_id.get(&c.to_slash_lossy().to_string()).copied()
            })
        });
        let Some(id) = found else {
            return Ok(None);
        };
        if id != dir_item.as_i64() {
            by_id.entry(id).or_default().push(entry);
        }
    }
    Ok(Some(by_id))
}

struct DirInspectionCtx<'a> {
    plan: &'a mut FsPlan,
    store: &'a Store,
    dir_path: &'a Path,
    canon_dir: Option<&'a Path>,
    registered_villas: &'a [PathBuf],
    local_villas: &'a mut Vec<PlannedVilla>,
}

fn build_descendant_entry(
    ctx: &mut DirInspectionCtx<'_>,
    id: i64,
    paths: &[PathBuf],
    in_dir_entries: &[&DiskEntry],
    has_user_name: bool,
    planned_dests: &[PathBuf],
) -> Result<(bool, bool, bool, Option<DescendantFile>)> {
    let child_item = ItemId::Stored(id);
    let mut in_dir_paths = Vec::new();
    let mut has_outside_real_link = false;
    for p in paths {
        if path_belongs_to_dir(p, ctx.dir_path, ctx.canon_dir) {
            in_dir_paths.push(p.clone());
        } else if is_non_symlink(p) {
            has_outside_real_link = true;
        }
    }
    let is_real_subdir = in_dir_entries.iter().any(|e| e.is_real_dir);
    if is_real_subdir {
        return Ok((false, true, has_outside_real_link, None));
    }
    if in_dir_paths.is_empty() {
        return Ok((true, false, has_outside_real_link, None));
    }
    let Some((real_opt, symlinks, candidate_names)) =
        classify_paths_for_housing(ctx.plan, child_item, &in_dir_paths)?
    else {
        return Ok((false, false, has_outside_real_link, None));
    };
    let itemfile_dest = match (&real_opt, has_outside_real_link) {
        (Some(real), false) => {
            let db_hash = ctx.store.db_created_hash()?;
            let dest = resolve_itemfile_destination_excluding_dir(
                id,
                real,
                ctx.dir_path,
                &ctx.store.home_dir(),
                &db_hash,
                ctx.registered_villas,
                ctx.local_villas,
            )?;
            ensure_itemfile_dest_vacant(ctx.plan, &dest.path, id)?;
            if planned_dests.contains(&dest.path) {
                bail!(
                    "duplicate itemfile destination {:?} for item {}",
                    dest.path,
                    id
                );
            }
            if let Some(v) = &dest.new_villa {
                ctx.local_villas.push(v.clone());
            }
            Some(dest)
        }
        _ => None,
    };
    let desc = DescendantFile {
        item: child_item,
        symlinks,
        real_path: real_opt,
        all_in_dir_paths: in_dir_paths,
        has_outside_links: has_outside_real_link,
        itemfile_dest,
        candidate_names,
        has_user_name,
    };
    Ok((true, false, has_outside_real_link, Some(desc)))
}

fn inspect_non_empty_dir(
    plan: &mut FsPlan,
    store: &Store,
    dir_item: ItemId,
    dir_path: PathBuf,
    registered_villas: &[PathBuf],
) -> Result<()> {
    let disk_entries = collect_dir_disk_entries(&dir_path)?;
    if disk_entries.is_empty() {
        return plan_delete(plan, dir_item, dir_path, false);
    }
    if !check_dir_entries_deletable(plan, dir_item, &disk_entries)? {
        return Ok(());
    }
    let Some(by_id) =
        resolve_indexed_child_ids(store, &disk_entries, dir_item)?
    else {
        plan.issues
            .push(FsIssue::DirectoryContainsUnindexed(dir_item, dir_path));
        return Ok(());
    };

    let mut sorted_ids: Vec<i64> = by_id.keys().copied().collect();
    sorted_ids.sort();
    let all_locs = query_locations_by_items(store, &sorted_ids)?;
    let named_ids = query_items_with_user_name(store, &sorted_ids)?;
    let canon_dir = canonical_location(&dir_path);

    let mut all_delete_paths = vec![dir_path.clone()];
    let mut sub_dir_paths = vec![dir_path.clone()];
    for e in &disk_entries {
        if e.is_real_dir && !sub_dir_paths.contains(&e.path) {
            sub_dir_paths.push(e.path.clone());
        }
        if !all_delete_paths.contains(&e.path) {
            all_delete_paths.push(e.path.clone());
        }
    }

    let mut all_delete_items = vec![dir_item];
    let mut sub_dir_items = Vec::new();
    let mut descendants = Vec::new();
    let mut local_villas = Vec::new();
    let mut planned_dests = Vec::new();
    let mut ctx = DirInspectionCtx {
        plan,
        store,
        dir_path: &dir_path,
        canon_dir: canon_dir.as_deref(),
        registered_villas,
        local_villas: &mut local_villas,
    };

    for id in sorted_ids {
        let child_item = ItemId::Stored(id);
        let paths = all_locs.get(&id).cloned().unwrap_or_default();
        let in_dir_entries = by_id.get(&id).map(Vec::as_slice).unwrap_or(&[]);
        let (ok, is_subdir, has_outside, desc_opt) = build_descendant_entry(
            &mut ctx,
            id,
            &paths,
            in_dir_entries,
            named_ids.contains(&id),
            &planned_dests,
        )?;
        if is_subdir {
            if !has_outside {
                all_delete_items.push(child_item);
                sub_dir_items.push(child_item);
            }
            continue;
        }
        if !ok {
            return Ok(());
        }
        if !has_outside {
            all_delete_items.push(child_item);
        }
        if let Some(desc) = desc_opt {
            if let Some(dest) = &desc.itemfile_dest {
                planned_dests.push(dest.path.clone());
            }
            descendants.push(desc);
        }
    }

    sort_paths_bottom_up(&mut all_delete_paths);
    sort_paths_bottom_up(&mut sub_dir_paths);
    plan.non_empty_dirs.push(NonEmptyDirPlan {
        dir_item,
        dir_path,
        all_delete_items,
        all_delete_paths,
        sub_dir_items,
        sub_dir_paths,
        descendants,
        planned_villas: local_villas,
    });
    Ok(())
}

pub fn plan_fs(
    store: &Store,
    registry: &TagRegistry,
    inputs: Vec<(Item, Vec<ResolvedNode>)>,
    query_type: QueryType,
) -> Result<FsPlan> {
    let item_ids: Vec<i64> = inputs
        .iter()
        .filter(|(item, _)| item.id.is_stored())
        .map(|(item, _)| item.id.as_i64())
        .collect();
    let file_refs = query_file_refs_by_items(store, &item_ids)?;
    if query_type == QueryType::Untag {
        return plan_untags(store, inputs, &file_refs);
    }
    let registered_villas = store.try_villa_paths()?;
    let single_target = inputs.len() == 1;
    let mut plan = FsPlan::default();
    let mut rebind_keys: Vec<Option<(crate::types::FileRef, Option<i64>)>> =
        Vec::new();
    for (item, nodes) in inputs {
        if nodes.is_empty() {
            continue;
        }
        check_location_tag(&types_of(&nodes), registry)?;
        let db_rec = file_refs.get(&item.id.as_i64());
        if let Some(ip) = itemfile_path(&item) {
            plan_itemfile_tag(
                &mut plan,
                store,
                registry,
                &item,
                &nodes,
                ip,
                &registered_villas,
                db_rec,
                &mut rebind_keys,
            )?;
            debug_assert_eq!(plan.moves.len(), rebind_keys.len());
            continue;
        }
        plan_regular_tag(
            &mut plan,
            store,
            registry,
            &item,
            &nodes,
            &registered_villas,
            db_rec,
            &mut rebind_keys,
        )?;
        debug_assert_eq!(plan.moves.len(), rebind_keys.len());
    }
    clear_colliding_rebinds(&mut plan.moves, &rebind_keys);
    classify_targets(&mut plan);
    check_free_space(&mut plan)?;
    if single_target {
        if let Some(FsIssue::ItemdataUnsupported(id, reason)) = plan
            .issues
            .iter()
            .find(|i| matches!(i, FsIssue::ItemdataUnsupported(..)))
        {
            bail!("{id}: {reason}");
        }
    }
    Ok(plan)
}

#[allow(clippy::too_many_arguments)]
fn plan_itemfile_tag(
    plan: &mut FsPlan,
    store: &Store,
    registry: &TagRegistry,
    item: &Item,
    nodes: &[ResolvedNode],
    ip: PathBuf,
    registered_villas: &[PathBuf],
    db_rec: Option<&FileRefRecord>,
    rebind_keys: &mut Vec<Option<(crate::types::FileRef, Option<i64>)>>,
) -> Result<()> {
    let db_hash = store.db_created_hash()?;
    if detect_absent_villa(&ip, registered_villas, &db_hash).is_some() {
        plan.issues.push(FsIssue::VillaAbsent(item.id, ip));
        return Ok(());
    }
    for n in nodes {
        if n.strategy == EditStrategy::Relocate
            && n.tag_type != TagType::Base(SType::Path)
        {
            bail!(
                "cannot modify '{}' on an itemfile; \
                 specify full 'path:' to restore",
                n.tag_type
            );
        }
    }
    if !ip.exists() {
        plan.issues.push(FsIssue::SourceMissing(item.id, ip));
        return Ok(());
    }
    let mut restore_to: Option<PathBuf> = None;
    let mut data_vals: Vec<String> = Vec::new();
    let mut type_vals: Vec<String> = Vec::new();
    let mut pending_attrs: Vec<FsAttr> = Vec::new();
    for n in nodes {
        match n.tag_type {
            TagType::Base(SType::Itemdata) => {
                let val = label_of(n)?.as_str();
                crate::itemdata::validate_itemdata_content(&val)?;
                if !data_vals.contains(&val) {
                    data_vals.push(val);
                }
                continue;
            }
            TagType::Base(SType::ItemfileType) => {
                let val = label_of(n)?.as_str();
                if !type_vals.contains(&val) {
                    type_vals.push(val);
                }
                continue;
            }
            _ => {}
        }
        match n.strategy {
            EditStrategy::Relocate => {
                let to = PathBuf::from(label_of(n)?.as_str());
                if !to.is_absolute() {
                    bail!(
                        "cannot restore itemfile to relative path {:?}; \
                         specify a full path",
                        to
                    );
                }
                restore_to = Some(to);
            }
            EditStrategy::SetFileAttr => pending_attrs.push(FsAttr {
                item: item.id,
                from: ip.clone(),
                attr: file_attr_of(&n.tag_type, &label_of(n)?, registry)?,
                is_itemfile: true,
            }),
            _ => {}
        }
    }
    if restore_to.is_some() && (!data_vals.is_empty() || !type_vals.is_empty())
    {
        bail!("cannot combine 'path:' and 'itemdata:' / 'itemfile_type:'");
    }
    let current_type = item
        .get_tag_value("itemfile_type")
        .unwrap_or_else(|| "binary".to_string());
    if let Some(to) = restore_to {
        if current_type == "gztext" && !to.to_string_lossy().ends_with(".gz") {
            bail!(
                "restoring gztext itemfile requires a '.gz' extension: {}",
                to.display()
            );
        }
        let before = plan.moves.len();
        verify_move(
            plan,
            store,
            registered_villas,
            item.id,
            ip.clone(),
            to,
            true,
        )?;
        if plan.moves.len() > before {
            if current_type == "gztext" {
                plan.moves[before].clears_user_itemfile_type = true;
            }
            let key =
                assess_move_rebind(store, &mut plan.moves[before], db_rec)?;
            rebind_keys.push(key);
        }
    }
    if !data_vals.is_empty() || !type_vals.is_empty() {
        if current_type == "binary" {
            let reason = match type_vals.first().map(String::as_str) {
                Some(to) => {
                    format!("cannot convert itemfile_type:binary to {to}")
                }
                None => {
                    "cannot edit binary itemfile with 'itemdata:'".to_string()
                }
            };
            plan.issues
                .push(FsIssue::ItemdataUnsupported(item.id, reason));
            return Ok(());
        }
        if data_vals.len() > 1 || type_vals.len() > 1 {
            plan.itemfile_conflicts.push(FsItemfileConflict {
                item: item.id,
                path: Some(ip),
                current_type,
                data_candidates: data_vals,
                type_candidates: type_vals,
                filename: None,
                carried: vec![],
                pending_attrs: pending_attrs
                    .into_iter()
                    .map(|a| a.attr)
                    .collect(),
            });
            return Ok(());
        }
        push_existing_itemfile_edit(
            plan,
            item.id,
            ip,
            &current_type,
            data_vals.into_iter().next(),
            type_vals.into_iter().next(),
        )?;
    }
    plan.attrs.extend(pending_attrs);
    Ok(())
}

fn push_existing_itemfile_edit(
    plan: &mut FsPlan,
    item: ItemId,
    ip: PathBuf,
    current_type: &str,
    new_data: Option<String>,
    new_type: Option<String>,
) -> Result<()> {
    let Some(root) =
        crate::itemdata::itemfile_root_for_slot(&ip).map(Path::to_path_buf)
    else {
        bail!("invalid itemfile slot path: {}", ip.display());
    };
    let target_gz = match new_type.as_deref() {
        Some("gztext") => true,
        Some("text") => false,
        Some(other) => bail!("invalid itemfile_type: {other:?}"),
        None => current_type == "gztext",
    };
    if let Some(data) = new_data {
        let type_change = match new_type.as_deref() {
            Some("gztext") => Some(true),
            Some("text") => Some(false),
            _ => None,
        };
        plan.itemdatas.push(FsItemdata {
            item,
            slot_file: ip,
            itemfile_root: root,
            data,
            gz: target_gz,
            is_untag: false,
            type_change,
        });
    } else if let Some(ft) = new_type.as_deref() {
        let to_gz = ft == "gztext";
        if to_gz != (current_type == "gztext") {
            // 展開破損やサイズ上限超過はディスク変更前（計画段階）で検出し、全体中断させる。
            let _ = crate::itemdata::read_itemdata(
                &ip,
                current_type == "gztext",
                crate::itemdata::MAX_ITEMDATA_BYTES,
            )?;
            plan.itemfile_types.push(FsItemfileType {
                item,
                slot_file: ip,
                itemfile_root: root,
                to_gz,
            });
        }
    }
    Ok(())
}

pub(super) fn materialize_itemfile_conflict(
    plan: &mut FsPlan,
    store: &Store,
    conflict: FsItemfileConflict,
    chosen_data: Option<String>,
    chosen_type: Option<String>,
) -> Result<()> {
    if let Some(ip) = conflict.path {
        push_existing_itemfile_edit(
            plan,
            conflict.item,
            ip.clone(),
            &conflict.current_type,
            chosen_data,
            chosen_type,
        )?;
        for attr in conflict.pending_attrs {
            plan.attrs.push(FsAttr {
                item: conflict.item,
                from: ip.clone(),
                attr,
                is_itemfile: true,
            });
        }
        return Ok(());
    }
    let Some(data) = chosen_data else {
        return Ok(());
    };
    let gz = match chosen_type.as_deref() {
        Some("gztext") => true,
        Some("text") | None => false,
        Some(other) => bail!("invalid itemfile_type: {other:?}"),
    };
    let bytes = if gz {
        crate::itemdata::compress_gz(&data)?
    } else {
        data.into_bytes()
    };
    let filename = conflict
        .filename
        .unwrap_or_else(|| crate::edit::new_target::PROVISIONAL_NAME.into());
    let registered_villas = store.try_villa_paths()?;
    let reserved_max = plan
        .creates
        .iter()
        .filter_map(|c| c.slot)
        .chain(plan.houses.iter().map(|h| h.item.as_i64()))
        .max();
    let ids =
        next_itemfile_ids_after(store, &registered_villas, reserved_max, 1)?;
    let req = CreateRequest {
        item: conflict.item,
        source: CreateSource::Bytes(bytes),
        place: Place::Itemfile(filename.clone()),
        members: vec![],
        carried: conflict.carried,
        is_gztext: gz,
    };
    place_in_itemfile(plan, store, &registered_villas, req, filename, ids[0])?;
    if let Some(created) = plan.creates.last() {
        for attr in conflict.pending_attrs {
            plan.attrs.push(FsAttr {
                item: conflict.item,
                from: created.to.clone(),
                attr,
                is_itemfile: true,
            });
        }
    }
    Ok(())
}

fn check_source(
    plan: &mut FsPlan,
    store: &Store,
    registered_villas: &[PathBuf],
    req: &CreateRequest,
    to: &Path,
) -> Result<bool> {
    let CreateSource::Copy(from) = &req.source else {
        return Ok(true);
    };
    if !from.exists() {
        plan.issues
            .push(FsIssue::SourceMissing(req.item, from.clone()));
        return Ok(false);
    }
    if from.is_dir() {
        reject_managed_contents(store, registered_villas, from)?;
        let (source, target) =
            (from.canonicalize()?, canonicalize_lenient(to)?);
        if target != source && target.starts_with(&source) {
            plan.issues.push(FsIssue::TargetInsideSource(
                req.item,
                from.clone(),
                to.to_path_buf(),
            ));
            return Ok(false);
        }
    }
    Ok(true)
}

fn place_at_path(
    plan: &mut FsPlan,
    store: &Store,
    registered_villas: &[PathBuf],
    req: CreateRequest,
    to: PathBuf,
) -> Result<()> {
    if !to.is_absolute() {
        bail!(
            "cannot create a file at relative path {to:?}; specify a full path"
        );
    }
    if to.to_string_lossy().ends_with('/') || to.file_name().is_none() {
        bail!("{to:?} does not name a file");
    }
    if !check_source(plan, store, registered_villas, &req, &to)? {
        return Ok(());
    }
    let Some(index_dir) = check_destination(
        &mut plan.issues,
        store,
        registered_villas,
        req.item,
        &to,
    )?
    else {
        return Ok(());
    };
    plan.creates.push(FsCreate {
        item: req.item,
        source: req.source,
        to,
        slot: None,
        members: req.members,
        carried: req.carried,
        is_gztext: req.is_gztext,
        index_dir,
    });
    Ok(())
}

fn place_in_itemfile(
    plan: &mut FsPlan,
    store: &Store,
    registered_villas: &[PathBuf],
    req: CreateRequest,
    filename: String,
    id: i64,
) -> Result<()> {
    if Path::new(&filename).file_name() != Some(OsStr::new(&filename)) {
        bail!("{filename:?} cannot be the filename of an itemfile");
    }
    let slot_dir = store
        .itemfile_dir()
        .join(crate::itemfile::itemfile_dir_name(id));
    let to = slot_dir.join(filename);
    if !check_source(plan, store, registered_villas, &req, &to)? {
        return Ok(());
    }
    ensure_itemfile_dest_vacant(plan, &slot_dir, id)?;
    plan.creates.push(FsCreate {
        item: req.item,
        source: req.source,
        to,
        slot: Some(id),
        members: vec![],
        carried: req.carried,
        is_gztext: req.is_gztext,
        index_dir: slot_dir,
    });
    Ok(())
}

fn next_itemfile_ids(
    store: &Store,
    registered_villas: &[PathBuf],
    count: usize,
) -> Result<Vec<i64>> {
    next_itemfile_ids_after(store, registered_villas, None, count)
}

fn next_itemfile_ids_after(
    store: &Store,
    registered_villas: &[PathBuf],
    reserved_max: Option<i64>,
    count: usize,
) -> Result<Vec<i64>> {
    let on_disk = crate::itemfile::scan_accessible_itemfiles(
        &store.itemfile_dir(),
        registered_villas,
        &store.db_created_hash()?,
    )?;
    let max_id = on_disk
        .items
        .iter()
        .map(|(id, _)| *id)
        .chain(reserved_max)
        .max();
    crate::indexing::triage::allocate_file_ids(store, count, max_id)
}

pub fn plan_creates(
    store: &Store,
    registry: &TagRegistry,
    requests: Vec<CreateRequest>,
) -> Result<FsPlan> {
    let registered_villas = store.try_villa_paths()?;
    let slots = requests
        .iter()
        .filter(|r| matches!(r.place, Place::Itemfile(_)))
        .count();
    let mut ids =
        next_itemfile_ids(store, &registered_villas, slots)?.into_iter();
    let mut plan = FsPlan::default();
    for mut req in requests {
        match std::mem::replace(&mut req.place, Place::Itemfile(String::new()))
        {
            Place::Path(to) => {
                place_at_path(&mut plan, store, &registered_villas, req, to)?
            }
            Place::Itemfile(name) => place_in_itemfile(
                &mut plan,
                store,
                &registered_villas,
                req,
                name,
                ids.next().unwrap(),
            )?,
        }
    }
    check_free_space(&mut plan)?;
    mark_outside_index(store, registry, &mut plan)?;
    Ok(plan)
}

fn has_itemdata_or_type(nodes: &[ResolvedNode]) -> bool {
    nodes.iter().any(|n| is_itemfile_edit_type(&n.tag_type))
}

fn plan_item_file(
    plan: &mut FsPlan,
    store: &Store,
    registry: &TagRegistry,
    item: &Item,
    nodes: &[ResolvedNode],
    registered_villas: &[PathBuf],
) -> Result<()> {
    let path_node = nodes
        .iter()
        .find(|n| n.tag_type == TagType::Base(SType::Path));
    let mut data_vals: Vec<String> = Vec::new();
    for n in nodes
        .iter()
        .filter(|n| n.tag_type == TagType::Base(SType::Itemdata))
    {
        let val = label_of(n)?.as_str();
        crate::itemdata::validate_itemdata_content(&val)?;
        if !data_vals.contains(&val) {
            data_vals.push(val);
        }
    }
    let mut type_vals: Vec<String> = Vec::new();
    for n in nodes
        .iter()
        .filter(|n| n.tag_type == TagType::Base(SType::ItemfileType))
    {
        let val = label_of(n)?.as_str();
        if !type_vals.contains(&val) {
            type_vals.push(val);
        }
    }

    if path_node.is_some() && (!data_vals.is_empty() || !type_vals.is_empty()) {
        bail!("cannot combine 'path:' and 'itemdata:' / 'itemfile_type:'");
    }
    if !data_vals.is_empty() || !type_vals.is_empty() {
        if item.item_kind != ItemKind::Item {
            plan.issues.push(FsIssue::ItemdataUnsupported(
                item.id,
                "cannot set 'itemdata:' on a definition item".to_string(),
            ));
            return Ok(());
        }
        if data_vals.is_empty() {
            bail!(
                "'itemfile_type:' on an item without file requires 'itemdata:'"
            );
        }
        let filename = item
            .get_tag_value("name")
            .filter(|n| {
                !n.is_empty() && Path::new(n).file_name() == Some(OsStr::new(n))
            })
            .unwrap_or_else(|| {
                crate::edit::new_target::PROVISIONAL_NAME.to_string()
            });
        let carried: Vec<TypedTag> =
            modify::carried_tags(item, registry).cloned().collect();
        let mut pending_attrs = Vec::new();
        for n in nodes
            .iter()
            .filter(|n| n.strategy == EditStrategy::SetFileAttr)
        {
            pending_attrs.push(file_attr_of(
                &n.tag_type,
                &label_of(n)?,
                registry,
            )?);
        }
        if data_vals.len() > 1 || type_vals.len() > 1 {
            plan.itemfile_conflicts.push(FsItemfileConflict {
                item: item.id,
                path: None,
                current_type: String::new(),
                data_candidates: data_vals,
                type_candidates: type_vals,
                filename: Some(filename),
                carried,
                pending_attrs,
            });
            return Ok(());
        }
        let conflict = FsItemfileConflict {
            item: item.id,
            path: None,
            current_type: String::new(),
            data_candidates: data_vals.clone(),
            type_candidates: type_vals.clone(),
            filename: Some(filename),
            carried,
            pending_attrs,
        };
        materialize_itemfile_conflict(
            plan,
            store,
            conflict,
            data_vals.into_iter().next(),
            type_vals.into_iter().next(),
        )?;
        return Ok(());
    }
    let Some(node) = path_node else {
        plan.issues.push(FsIssue::CreateUnsupported(item.id));
        return Ok(());
    };
    if item.item_kind != ItemKind::Item {
        plan.issues.push(FsIssue::NotAnItem(item.id));
        return Ok(());
    }
    let to = PathBuf::from(label_of(node)?.as_str());
    for n in nodes
        .iter()
        .filter(|n| n.strategy == EditStrategy::SetFileAttr)
    {
        plan.attrs.push(FsAttr {
            item: item.id,
            from: to.clone(),
            attr: file_attr_of(&n.tag_type, &label_of(n)?, registry)?,
            is_itemfile: false,
        });
    }
    let req = CreateRequest {
        item: item.id,
        source: CreateSource::Content(String::new()),
        place: Place::Path(to.clone()),
        members: vec![],
        carried: modify::carried_tags(item, registry).cloned().collect(),
        is_gztext: false,
    };
    place_at_path(plan, store, registered_villas, req, to)
}

#[allow(clippy::too_many_arguments)]
fn plan_regular_tag(
    plan: &mut FsPlan,
    store: &Store,
    registry: &TagRegistry,
    item: &Item,
    nodes: &[ResolvedNode],
    registered_villas: &[PathBuf],
    db_rec: Option<&FileRefRecord>,
    rebind_keys: &mut Vec<Option<(crate::types::FileRef, Option<i64>)>>,
) -> Result<()> {
    let paths = location_paths(item);
    if writes_path(nodes) && has_itemdata_or_type(nodes) {
        bail!("cannot combine 'path:' and 'itemdata:' / 'itemfile_type:'");
    }
    if paths.len() > 1 && writes_path(nodes) {
        let mut candidate_moves = Vec::new();
        for from in &paths {
            let mut parts = PathComponents::decompose(from);
            for n in nodes {
                if n.strategy == EditStrategy::Relocate {
                    let comps = path_components(&n.tag_type, registry);
                    let label = label_of(n)?;
                    apply_node(&mut parts, comps, &label.as_str());
                }
            }
            let mut checked = checked_move(
                &mut plan.issues,
                store,
                registered_villas,
                item.id,
                from.clone(),
                parts.join(),
                false,
            )?;
            if let (Some(ref mut m), Some(db)) = (checked.as_mut(), db_rec) {
                if let Some((fid, btime, _)) = actual_identity(&m.from) {
                    if identity_mismatch(db, fid, btime) {
                        m.replaced_notice = true;
                    }
                }
            }
            candidate_moves.extend(checked);
        }
        plan.issues.push(FsIssue::MultipleLocations(
            item.id,
            paths,
            candidate_moves,
        ));
        return Ok(());
    }
    let from = match paths.as_slice() {
        [] if writes_path(nodes) || has_itemdata_or_type(nodes) => {
            return plan_item_file(
                plan,
                store,
                registry,
                item,
                nodes,
                registered_villas,
            );
        }
        [] => {
            plan.issues.push(FsIssue::NoLocation(item.id));
            return Ok(());
        }
        [from, ..] => {
            if has_itemdata_or_type(nodes) {
                plan.issues.push(FsIssue::ItemdataUnsupported(
                    item.id,
                    "cannot use 'itemdata:' or 'itemfile_type:' \
                     on a regular file"
                        .to_string(),
                ));
                return Ok(());
            }
            from.clone()
        }
    };
    let mut parts = PathComponents::decompose(&from);
    for n in nodes {
        match n.strategy {
            EditStrategy::Relocate => {
                let comps = path_components(&n.tag_type, registry);
                let label = label_of(n)?;
                apply_node(&mut parts, comps, &label.as_str());
            }
            EditStrategy::SetFileAttr => plan.attrs.push(FsAttr {
                item: item.id,
                from: from.clone(),
                attr: file_attr_of(&n.tag_type, &label_of(n)?, registry)?,
                is_itemfile: false,
            }),
            _ => {}
        }
    }
    let before = plan.moves.len();
    verify_move(
        plan,
        store,
        registered_villas,
        item.id,
        from,
        parts.join(),
        false,
    )?;
    if plan.moves.len() > before {
        let key = assess_move_rebind(store, &mut plan.moves[before], db_rec)?;
        rebind_keys.push(key);
    }
    Ok(())
}

fn assess_move_rebind(
    store: &Store,
    m: &mut FsMove,
    db_rec: Option<&FileRefRecord>,
) -> Result<Option<(crate::types::FileRef, Option<i64>)>> {
    let Some(db) = db_rec else {
        return Ok(None);
    };
    let Some((fid, btime, is_dir)) = actual_identity(&m.from) else {
        return Ok(None);
    };
    if !identity_mismatch(db, fid, btime) {
        return Ok(None);
    }
    m.replaced_notice = true;
    if db.is_dir != is_dir {
        return Ok(None);
    }
    if !is_rebind_target_free(store, m.item.as_i64(), fid, btime)? {
        return Ok(None);
    }
    m.needs_rebind = true;
    m.rebind_target = Some((fid, btime, is_dir));
    Ok(Some((fid, btime)))
}

fn plan_untags(
    store: &Store,
    inputs: Vec<(Item, Vec<ResolvedNode>)>,
    file_refs: &HashMap<i64, FileRefRecord>,
) -> Result<FsPlan> {
    let registered_villas = store.try_villa_paths()?;
    let single_target = inputs.len() == 1;
    let mut planned_villas: Vec<PlannedVilla> = Vec::new();
    let mut plan = FsPlan::default();

    for (item, nodes) in inputs {
        let item_id_nodes: Vec<&ResolvedNode> = nodes
            .iter()
            .filter(|n| n.tag_type == TagType::Base(SType::ItemId))
            .collect();
        if item_id_nodes.iter().any(|n| {
            n.label.as_ref().map_or(true, |l| {
                crate::edit::modify::matches_item_id(&item.id, l)
            })
        }) {
            plan_untag_item_id(
                &mut plan,
                store,
                &item,
                &registered_villas,
                file_refs.get(&item.id.as_i64()),
            )?;
            continue;
        }

        let itemfile_nodes: Vec<&ResolvedNode> = nodes
            .iter()
            .filter(|n| n.tag_type == TagType::Base(SType::Itemfile))
            .collect();
        if let Some(ip) = itemfile_path(&item) {
            let matched = itemfile_nodes
                .iter()
                .any(|n| matches_itemfile_label(&ip, n.label.as_ref()));
            if matched {
                let db_hash = store.db_created_hash()?;
                if detect_absent_villa(&ip, &registered_villas, &db_hash)
                    .is_some()
                {
                    plan.issues.push(FsIssue::VillaAbsent(item.id, ip));
                } else if check_deletable(&mut plan, item.id, &ip)?.is_some() {
                    let clears_user_itemfile_type =
                        item.get_tag_value("itemfile_type").as_deref()
                            == Some("gztext")
                            || item.tags.entries.iter().any(|e| {
                                e.origin == crate::types::Origin::User
                                    && e.typed_tag.tag_type()
                                        == TagType::Base(SType::ItemfileType)
                            });
                    plan.delete_itemfiles.push(FsDeleteItemfile {
                        item: item.id,
                        path: ip,
                        clears_user_itemfile_type,
                    });
                }
                continue;
            }
        }

        let itemdata_nodes: Vec<&ResolvedNode> = nodes
            .iter()
            .filter(|n| n.tag_type == TagType::Base(SType::Itemdata))
            .collect();
        if !itemdata_nodes.is_empty() {
            let Some(ip) = itemfile_path(&item) else {
                plan.issues.push(FsIssue::ItemdataUnsupported(
                    item.id,
                    "cannot untag 'itemdata:' on an item without itemfile"
                        .to_string(),
                ));
                continue;
            };
            let db_hash = store.db_created_hash()?;
            if detect_absent_villa(&ip, &registered_villas, &db_hash).is_some()
            {
                bail!("itemfile {ip:?} is on an absent Villa");
            }
            if !ip.exists() {
                plan.issues.push(FsIssue::SourceMissing(item.id, ip));
                continue;
            }
            let ft = item
                .get_tag_value("itemfile_type")
                .unwrap_or_else(|| "binary".to_string());
            if ft == "binary" {
                plan.issues.push(FsIssue::ItemdataUnsupported(
                    item.id,
                    "cannot untag 'itemdata:' on a binary itemfile".to_string(),
                ));
                continue;
            }
            let gz = ft == "gztext";
            let matched = if itemdata_nodes.iter().any(|n| n.label.is_none()) {
                true
            } else {
                let current = crate::itemdata::read_itemdata(
                    &ip,
                    gz,
                    crate::itemdata::MAX_ITEMDATA_BYTES,
                )?;
                itemdata_nodes.iter().any(|n| {
                    n.label.as_ref().is_some_and(|l| current == l.as_str())
                })
            };
            if matched {
                let Some(root) = crate::itemdata::itemfile_root_for_slot(&ip)
                    .map(Path::to_path_buf)
                else {
                    bail!("invalid itemfile slot path: {}", ip.display());
                };
                plan.itemdatas.push(FsItemdata {
                    item: item.id,
                    slot_file: ip,
                    itemfile_root: root,
                    data: String::new(),
                    gz,
                    is_untag: true,
                    type_change: None,
                });
            }
            continue;
        }

        let path_nodes: Vec<ResolvedNode> = nodes
            .into_iter()
            .filter(|n| n.tag_type == TagType::Base(SType::Path))
            .collect();
        if path_nodes.is_empty() {
            continue;
        }
        let paths = location_paths(&item);
        if paths.is_empty() {
            continue;
        }
        if paths.iter().any(|p| is_real_dir(p)) {
            bail!(
                "cannot untag 'path' on a directory; \
                 use 'item_id:' to remove directories"
            );
        }
        let targets = delete_targets(&item, &path_nodes);
        if targets.is_empty() {
            continue;
        }
        let remaining_reals: Vec<&PathBuf> = paths
            .iter()
            .filter(|p| !targets.contains(p))
            .filter(|p| is_non_symlink(p))
            .collect();
        if !remaining_reals.is_empty() {
            ensure_same_unlink_identity(&targets, &remaining_reals)?;
            for t in targets {
                plan_delete(&mut plan, item.id, t, false)?;
            }
        } else {
            plan_house_file(
                &mut plan,
                store,
                item.id,
                &paths,
                &registered_villas,
                &mut planned_villas,
            )?;
        }
    }
    normalize_non_empty_dir_plans(&mut plan);
    sort_bottom_up(&mut plan.deletes);
    check_free_space(&mut plan)?;
    if single_target {
        if let Some(FsIssue::ItemdataUnsupported(id, reason)) = plan
            .issues
            .iter()
            .find(|i| matches!(i, FsIssue::ItemdataUnsupported(..)))
        {
            bail!("{id}: {reason}");
        }
    }
    Ok(plan)
}

fn normalize_non_empty_dir_plans(plan: &mut FsPlan) {
    if plan.non_empty_dirs.is_empty() {
        return;
    }
    plan.non_empty_dirs.sort_by(|a, b| {
        a.dir_path
            .components()
            .count()
            .cmp(&b.dir_path.components().count())
            .then_with(|| a.dir_path.cmp(&b.dir_path))
    });
    let mut kept: Vec<(PathBuf, Option<PathBuf>, NonEmptyDirPlan)> = Vec::new();
    for dir_plan in std::mem::take(&mut plan.non_empty_dirs) {
        let covered = kept.iter().any(|(root, canon_root, _)| {
            path_belongs_to_dir(&dir_plan.dir_path, root, canon_root.as_deref())
        });
        if !covered {
            let canon = canonical_location(&dir_plan.dir_path);
            kept.push((dir_plan.dir_path.clone(), canon, dir_plan));
        }
    }
    plan.deletes.retain(|del| {
        !kept.iter().any(|(root, canon_root, _)| {
            path_belongs_to_dir(&del.path, root, canon_root.as_deref())
        })
    });
    plan.non_empty_dirs = kept.into_iter().map(|(_, _, p)| p).collect();
}

fn plan_untag_item_id(
    plan: &mut FsPlan,
    store: &Store,
    item: &Item,
    registered_villas: &[PathBuf],
    db_rec: Option<&FileRefRecord>,
) -> Result<()> {
    if let Some(ip) = itemfile_path(item) {
        let db_hash = store.db_created_hash()?;
        if detect_absent_villa(&ip, registered_villas, &db_hash).is_some() {
            plan.issues.push(FsIssue::VillaAbsent(item.id, ip));
            return Ok(());
        }
        record_if_replaced(plan, item.id, &ip, db_rec);
        return plan_delete(plan, item.id, ip, true);
    }
    for p in location_paths(item) {
        if check_deletable(plan, item.id, &p)?.is_none() {
            continue;
        }
        record_if_replaced(plan, item.id, &p, db_rec);
        if is_real_dir(&p) {
            inspect_non_empty_dir(plan, store, item.id, p, registered_villas)?;
        } else {
            plan.deletes.push(FsDelete {
                item: item.id,
                path: p,
                is_itemfile: false,
            });
        }
    }
    Ok(())
}

fn check_destination(
    issues: &mut Vec<FsIssue>,
    store: &Store,
    registered_villas: &[PathBuf],
    item: ItemId,
    to: &Path,
) -> Result<Option<PathBuf>> {
    if is_managed_excluded_path(
        to,
        &store.db_dir,
        &store.itemfile_dir(),
        registered_villas,
        &store.villa_dir_name(),
    ) {
        bail!("cannot put a file into TTFM managed directory: {to:?}");
    }
    let parent = to.parent().unwrap_or(Path::new(""));
    if parent.exists() && !writable(parent) {
        issues.push(FsIssue::TargetNotWritable(item, to.to_path_buf()));
        return Ok(None);
    }
    Ok(Some(canonical_index_dir(to)?))
}

fn reject_managed_contents(
    store: &Store,
    registered_villas: &[PathBuf],
    dir: &Path,
) -> Result<()> {
    if contains_managed_dir(
        dir,
        &store.db_dir,
        &store.itemfile_dir(),
        registered_villas,
    ) {
        bail!(
            "cannot move or copy a directory containing TTFM managed directory: {dir:?}"
        );
    }
    Ok(())
}

fn checked_move(
    issues: &mut Vec<FsIssue>,
    store: &Store,
    registered_villas: &[PathBuf],
    item: ItemId,
    from: PathBuf,
    to: PathBuf,
    is_itemfile_restore: bool,
) -> Result<Option<FsMove>> {
    if !from.exists() {
        issues.push(FsIssue::SourceMissing(item, from));
        return Ok(None);
    }
    if to == from {
        return Ok(None);
    }
    if !is_itemfile_restore && from.is_dir() {
        reject_managed_contents(store, registered_villas, &from)?;
    }
    let Some(index_dir) =
        check_destination(issues, store, registered_villas, item, &to)?
    else {
        return Ok(None);
    };
    let parent = to.parent().unwrap_or(Path::new(""));
    let crossed = device_of(&from)? != device_of(existing_parent(parent))?;
    Ok(Some(FsMove {
        item,
        from,
        to,
        crossed,
        index_dir,
        is_itemfile_restore,
        clears_user_itemfile_type: false,
        needs_rebind: false,
        replaced_notice: false,
        rebind_target: None,
    }))
}

fn verify_move(
    plan: &mut FsPlan,
    store: &Store,
    registered_villas: &[PathBuf],
    item: ItemId,
    from: PathBuf,
    to: PathBuf,
    is_itemfile_restore: bool,
) -> Result<()> {
    let Some(m) = checked_move(
        &mut plan.issues,
        store,
        registered_villas,
        item,
        from,
        to,
        is_itemfile_restore,
    )?
    else {
        return Ok(());
    };
    let parent = m.to.parent().unwrap_or(Path::new(""));
    if !parent.exists() {
        plan.mkdirs.push(parent.to_path_buf());
    }
    plan.moves.push(m);
    Ok(())
}

fn classify_one(moves: &[FsMove], m: &FsMove) -> Option<FsIssue> {
    let (item, to) = (m.item.clone(), m.to.clone());
    if m.to.starts_with(&m.from) {
        return Some(FsIssue::TargetInsideSource(item, m.from.clone(), to));
    }
    if moves.iter().any(|o| o.from == m.to) {
        return Some(FsIssue::ChainedMove(item, to));
    }
    None
}

fn classify_targets(plan: &mut FsPlan) {
    let verdicts: Vec<Option<FsIssue>> = plan
        .moves
        .iter()
        .map(|m| classify_one(&plan.moves, m))
        .collect();
    let mut keep = verdicts.iter().map(|v| v.is_none());
    plan.moves.retain(|_| keep.next().unwrap_or(false));
    plan.issues.extend(verdicts.into_iter().flatten());
}

fn add_total(totals: &mut Vec<(PathBuf, u64)>, dir: &Path, size: u64) {
    match totals.iter_mut().find(|(d, _)| d == dir) {
        Some((_, n)) => *n += size,
        None => totals.push((dir.to_path_buf(), size)),
    }
}

fn tree_size(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in walkdir::WalkDir::new(path) {
        let entry = entry?;
        if entry.file_type().is_file() {
            total += entry.metadata()?.len();
        }
    }
    Ok(total)
}

fn bytes_per_target_dir(plan: &FsPlan) -> Result<Vec<(PathBuf, u64)>> {
    let mut totals: Vec<(PathBuf, u64)> = vec![];
    for m in plan.moves.iter().filter(|m| m.crossed) {
        let size = std::fs::metadata(&m.from)?.len();
        add_total(&mut totals, existing_parent(&m.to), size);
    }
    for h in plan.houses.iter().filter(|h| h.crossed) {
        let size = std::fs::metadata(&h.real_path)?.len();
        add_total(&mut totals, existing_parent(&h.itemfile_path), size);
    }
    for c in &plan.creates {
        let CreateSource::Copy(from) = &c.source else {
            continue;
        };
        add_total(&mut totals, existing_parent(&c.to), tree_size(from)?);
    }
    Ok(totals)
}

pub(super) fn check_free_space(plan: &mut FsPlan) -> Result<()> {
    for (dir, needed) in bytes_per_target_dir(plan)? {
        if fs4::available_space(&dir)? < needed {
            plan.issues.push(FsIssue::NotEnoughSpace(dir, needed));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CopiedMtime {
    Keep,
    Now,
}

fn copy_file(from: &Path, to: &Path, mtime: CopiedMtime) -> Result<()> {
    let meta = std::fs::metadata(from)?;
    std::fs::copy(from, to)?;
    let time = match mtime {
        CopiedMtime::Keep => {
            filetime::FileTime::from_last_modification_time(&meta)
        }
        CopiedMtime::Now => filetime::FileTime::now(),
    };
    filetime::set_file_mtime(to, time).map_err(Into::into)
}

#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
        .map_err(Into::into)
}

#[cfg(windows)]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    let target = std::fs::read_link(from)?;
    if from.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)?;
    } else {
        std::os::windows::fs::symlink_file(target, to)?;
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path, mtime: CopiedMtime) -> Result<()> {
    if from.is_file() {
        return copy_file(from, to, mtime);
    }
    std::fs::create_dir_all(to)?;
    for entry in walkdir::WalkDir::new(from).min_depth(1) {
        let entry = entry?;
        let target = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if entry.file_type().is_symlink() {
            copy_symlink(entry.path(), &target)?;
        } else {
            copy_file(entry.path(), &target, mtime)?;
        }
    }
    Ok(())
}

fn copy_and_delete(from: &Path, to: &Path) -> Result<()> {
    copy_tree(from, to, CopiedMtime::Keep)?;
    if from.is_file() {
        std::fs::remove_file(from)?;
    } else {
        std::fs::remove_dir_all(from)?;
    }
    Ok(())
}

fn set_attr(path: &Path, attr: &FileAttr) -> Result<()> {
    match attr {
        FileAttr::Mtime(ts) => {
            let ft = filetime::FileTime::from_unix_time(ts.0, 0);
            filetime::set_file_mtime(path, ft)?;
            Ok(())
        }
    }
}

fn update_file_ref_identity(
    store: &crate::db::Store,
    updates: &[(i64, crate::types::Bitical, Option<i64>)],
) -> Result<()> {
    use crate::db::{TargetTable, Tbl};
    use crate::util::{ExecuteSql, IdenExt, ParquetExt, SelectExt};
    use sea_query::{Asterisk, Order, Query};

    let path = store.path_for_target(TargetTable::FileReferences);
    let tmp = Tbl::Target;
    crate::util::parquet_query(&path.to_string_lossy())
        .create_table_as(&store.conn, tmp)?;
    crate::edit::sql::file_ref_rebind_update(tmp, updates)
        .execute(&store.conn)?;
    Query::select()
        .column(Asterisk)
        .from(tmp)
        .order_by(crate::db::Col::ItemId, Order::Asc)
        .to_owned()
        .save_parquet(&store.conn, &path)?;
    tmp.drop_table(&store.conn)?;
    Ok(())
}

fn rebind(store: &crate::db::Store, outcome: &FsOutcome) -> Result<()> {
    let mut seen = HashSet::new();
    let mut updates: Vec<(i64, crate::types::Bitical, Option<i64>)> =
        Vec::new();
    for m in outcome.moved.iter().filter(|m| m.crossed || m.needs_rebind) {
        if !seen.insert(m.item.as_i64()) {
            continue;
        }
        let fid = crate::get_file_ref(&m.to)?;
        let btime = crate::util::file_btime(&m.to);
        if !m.crossed {
            if let Some((exp_fid, exp_bt, exp_dir)) = m.rebind_target {
                let actual_dir = std::fs::metadata(&m.to)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(!exp_dir);
                if fid != exp_fid || btime != exp_bt || actual_dir != exp_dir {
                    eprintln!(
                        "Warning: skipping rebind for {:?} (file changed \
                         during operation); run `ttfm index`.",
                        m.to
                    );
                    continue;
                }
            }
        }
        updates.push((
            m.item.as_i64(),
            crate::types::Bitical::Uuid(fid),
            btime,
        ));
    }
    if updates.is_empty() {
        return Ok(());
    }
    update_file_ref_identity(store, &updates)
}

fn index_dir_of(to: &Path) -> PathBuf {
    let parent = to.parent().unwrap_or(Path::new(""));
    let anchor = existing_parent(parent);
    match parent
        .strip_prefix(anchor)
        .ok()
        .and_then(|rest| rest.components().next())
    {
        Some(first) => anchor.join(first),
        None => parent.to_path_buf(),
    }
}

fn canonical_index_dir(to: &Path) -> Result<PathBuf> {
    canonicalize_lenient(&index_dir_of(&std::path::absolute(to)?))
}

pub fn mark_outside_index(
    store: &crate::db::Store,
    registry: &TagRegistry,
    plan: &mut FsPlan,
) -> Result<()> {
    let candidates = plan.issues.iter().flat_map(|i| match i {
        FsIssue::MultipleLocations(_, _, moves) => moves.as_slice(),
        _ => &[],
    });
    let anchors: Vec<(&Path, &Path)> = plan
        .moves
        .iter()
        .chain(candidates)
        .map(|m| &m.index_dir)
        .chain(
            plan.creates
                .iter()
                .filter(|c| c.slot.is_none())
                .map(|c| &c.index_dir),
        )
        .map(|dir| (dir.as_path(), existing_parent(dir)))
        .collect();
    let parents: Vec<&Path> = anchors.iter().map(|(_, a)| *a).collect();
    let indexed = crate::indexing::indexer::Indexer::new(store, registry)
        .indexed_paths(&parents)?;
    let outside = anchors
        .iter()
        .filter(|(_, anchor)| !indexed.contains(*anchor))
        .map(|(dir, _)| dir.to_path_buf())
        .collect();
    plan.outside_index = outside;
    Ok(())
}

fn delete_path(path: &Path) -> Result<()> {
    if is_real_dir(path) {
        std::fs::remove_dir(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn indexed_parent(p: &Path, indexed: &HashSet<PathBuf>) -> Option<PathBuf> {
    p.parent()
        .filter(|q| indexed.contains(*q))
        .map(Path::to_path_buf)
}

fn vacated_ranges(
    vacated: Vec<&Path>,
    indexed: &HashSet<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut parents, mut gone) = (Vec::new(), Vec::new());
    for p in top_level(vacated) {
        match indexed_parent(p, indexed) {
            Some(q) if !parents.contains(&q) => parents.push(q),
            Some(_) => {}
            None => gone.push(p.to_path_buf()),
        }
    }
    (parents, gone)
}

fn attr_root(path: PathBuf, indexed: &HashSet<PathBuf>) -> PathBuf {
    indexed_parent(&path, indexed).unwrap_or(path)
}

fn vacated<'a>(_plan: &'a FsPlan, outcome: &'a FsOutcome) -> Vec<&'a Path> {
    outcome
        .moved
        .iter()
        .filter(|m| !m.is_itemfile_restore)
        .map(|m| m.from.as_path())
        .chain(
            outcome
                .deleted
                .iter()
                .filter(|d| !d.is_itemfile)
                .map(|d| d.path.as_path()),
        )
        .chain(outcome.housed.iter().flat_map(|h| {
            std::iter::once(h.real_path.as_path())
                .chain(h.symlinks.iter().map(PathBuf::as_path))
        }))
        .collect()
}

fn attr_paths(outcome: &FsOutcome) -> Vec<PathBuf> {
    outcome
        .attrs_set
        .iter()
        .filter(|a| !a.is_itemfile)
        .map(|a| canonical_location(&a.path).unwrap_or_else(|| a.path.clone()))
        .collect()
}

fn has_itemfile_activity(outcome: &FsOutcome) -> bool {
    !outcome.housed.is_empty()
        || outcome.moved.iter().any(|m| m.is_itemfile_restore)
        || outcome.created.iter().any(|c| c.slot.is_some())
        || outcome.attrs_set.iter().any(|a| a.is_itemfile)
        || outcome.deleted.iter().any(|d| d.is_itemfile)
}

fn apply_deleted_itemfiles(
    store: &Store,
    registry: &TagRegistry,
    outcome: &FsOutcome,
) -> Result<()> {
    if outcome.deleted_itemfiles.is_empty() {
        return Ok(());
    }
    let ids: Vec<ItemId> =
        outcome.deleted_itemfiles.iter().map(|d| d.item).collect();
    let affected_types: rustc_hash::FxHashSet<String> =
        crate::edit::write::collect_types_for_items(
            &store.conn,
            store,
            registry,
            &ids,
        )?
        .into_iter()
        .collect();
    crate::indexing::merge::record_removed_files_unconditional(
        &store.conn,
        store,
        &ids,
    )?;
    crate::edit::write::cascade_delete_file_tables(store, &ids)?;
    if !affected_types.is_empty() {
        crate::edit::write::sync_tags_partitions(
            store,
            registry,
            &affected_types,
        )?;
    }
    Ok(())
}

fn reindex_ranges(
    plan: &FsPlan,
    outcome: &FsOutcome,
    indexed: &HashSet<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (parents, gone) = vacated_ranges(vacated(plan, outcome), indexed);
    let attr_roots = attr_paths(outcome)
        .into_iter()
        .map(|p| attr_root(p, indexed));
    let mut dirs: Vec<PathBuf> = outcome
        .moved
        .iter()
        .map(|m| m.index_dir.clone())
        .chain(
            outcome
                .created
                .iter()
                .filter(|c| c.slot.is_none())
                .map(|c| c.index_dir.clone()),
        )
        .chain(attr_roots)
        .chain(parents)
        .collect();
    dirs.sort();
    dirs.dedup();
    (dirs, gone)
}

fn itemfile_type_write_actions(
    outcome: &FsOutcome,
) -> Vec<crate::edit::write::WriteAction> {
    use crate::edit::write::{DeleteTarget, TagOp, WriteAction};

    let mut actions = Vec::new();
    let del_type = || DeleteTarget::Type(TagType::Base(SType::ItemfileType));
    let push_clear = |actions: &mut Vec<WriteAction>, item: ItemId| {
        actions.push(WriteAction::Delete {
            item,
            kind: ItemKind::File,
            tags: vec![del_type()],
        });
    };
    let push_set = |actions: &mut Vec<WriteAction>, item: ItemId| {
        actions.push(WriteAction::Delete {
            item,
            kind: ItemKind::File,
            tags: vec![del_type()],
        });
        actions.push(WriteAction::Add {
            item,
            kind: ItemKind::File,
            tags: vec![TagOp::Append(TypedTag::new(
                SType::ItemfileType,
                "gztext",
            ))],
        });
    };

    for m in &outcome.moved {
        if m.clears_user_itemfile_type {
            push_clear(&mut actions, m.item);
        }
    }
    for c in &outcome.created {
        if c.is_gztext {
            if let Some(slot) = c.slot {
                push_set(&mut actions, ItemId::Stored(slot));
            }
        }
    }
    for a in &outcome.attrs_set {
        match a.itemfile_type_change {
            Some(true) => push_set(&mut actions, a.item),
            Some(false) => push_clear(&mut actions, a.item),
            None => {}
        }
    }
    for d in &outcome.deleted_itemfiles {
        if d.clears_user_itemfile_type {
            push_clear(&mut actions, d.item);
        }
    }
    actions
}

fn reindex(
    store: &crate::db::Store,
    registry: &TagRegistry,
    plan: &FsPlan,
    outcome: &FsOutcome,
) -> Result<()> {
    if outcome.is_empty() {
        return Ok(());
    }
    // user_tags の itemfile_type 更新を再 index の直前に実行し、
    // triage_itemfiles が常に最新の user 由来 gztext 状態を参照できるようにする。
    // 部分失敗後の abort() でも未変更アイテムのメタデータを壊さないよう、
    // 実際にディスク操作が成功した outcome ベースで WriteAction を組む。
    let type_actions = itemfile_type_write_actions(outcome);
    if !type_actions.is_empty() {
        crate::edit::write::write(store, registry, type_actions, None)?;
    }
    rebind(store, outcome)?;
    apply_deleted_itemfiles(store, registry, outcome)?;
    let parents: Vec<PathBuf> = top_level(vacated(plan, outcome))
        .into_iter()
        .map(Path::to_path_buf)
        .chain(attr_paths(outcome))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    let indexer = crate::indexing::indexer::Indexer::new(store, registry);
    let indexed = indexer.indexed_paths(&parents)?;
    let (dirs, gone) = reindex_ranges(plan, outcome, &indexed);
    let sync_if = has_itemfile_activity(outcome);
    if !dirs.is_empty() || !gone.is_empty() {
        indexer
            .run_with_gone_and_itemfiles(&dirs, &gone, sync_if, None, false)?;
    } else if sync_if {
        indexer.sync_itemfiles()?;
    } else if !outcome.deleted_itemfiles.is_empty() {
        registry.load_type_configs(store)?;
        let all_cols = registry.get_all_columns();
        let reader =
            crate::query::lens_reader::Reader::build(registry, Tbl::_OneView);
        crate::oneview::OneView::recreate(
            &store.conn,
            registry,
            &all_cols,
            reader,
            &store.db_dir,
        )?;
    }
    Ok(())
}

fn abort(
    store: &crate::db::Store,
    registry: &TagRegistry,
    plan: &FsPlan,
    outcome: FsOutcome,
    failed: &Path,
    cause: anyhow::Error,
) -> Result<FsOutcome> {
    reindex(store, registry, plan, &outcome)?;
    let done: Vec<String> = outcome
        .moved
        .iter()
        .map(|m| format!("{:?}", m.to))
        .chain(
            outcome
                .created
                .iter()
                .map(|c| format!("{:?} (created)", c.to)),
        )
        .chain(
            outcome
                .housed
                .iter()
                .map(|h| format!("{:?} (housed)", h.itemfile_path)),
        )
        .chain(
            outcome
                .deleted
                .iter()
                .map(|d| format!("{:?} (deleted)", d.path)),
        )
        .chain(
            outcome
                .deleted_itemfiles
                .iter()
                .map(|d| format!("{:?} (deleted)", d.path)),
        )
        .collect();
    bail!(
        "failed on {failed:?}: {cause}\ncompleted before the failure:\n{}",
        done.join("\n")
    )
}

fn create_one(c: &FsCreate) -> Result<()> {
    if let (Some(_), Some(slot_dir)) = (c.slot, c.to.parent()) {
        std::fs::create_dir_all(slot_dir)?;
    }
    match &c.source {
        CreateSource::Content(body) => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&c.to)?
            .write_all(body.as_bytes())
            .map_err(Into::into),
        CreateSource::Bytes(bytes) => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&c.to)?
            .write_all(bytes)
            .map_err(Into::into),
        CreateSource::Copy(from) => copy_tree(from, &c.to, CopiedMtime::Now),
    }
}

fn move_path(m: &FsMove) -> Result<()> {
    if m.crossed {
        copy_and_delete(&m.from, &m.to)
    } else {
        std::fs::rename(&m.from, &m.to).map_err(Into::into)
    }
}

fn house_one(
    h: &FsHouse,
    outcome: &mut FsOutcome,
) -> std::result::Result<(), (PathBuf, anyhow::Error)> {
    let slot_dir = h.itemfile_path.parent();
    if slot_dir.is_some_and(|d| std::fs::symlink_metadata(d).is_ok())
        || std::fs::symlink_metadata(&h.itemfile_path).is_ok()
    {
        return Err((
            h.itemfile_path.clone(),
            anyhow!(
                "itemfile destination {:?} already exists \
                 (item_id {} collision)",
                h.itemfile_path,
                h.item
            ),
        ));
    }
    if let Some(parent) = slot_dir {
        std::fs::create_dir_all(parent)
            .map_err(|e| (h.itemfile_path.clone(), e.into()))?;
    }
    let move_res = if h.crossed {
        copy_and_delete(&h.real_path, &h.itemfile_path)
    } else {
        std::fs::rename(&h.real_path, &h.itemfile_path).map_err(Into::into)
    };
    if let Err(e) = move_res {
        crate::itemfile::remove_empty_itemfile_slot(&h.itemfile_path);
        return Err((h.real_path.clone(), e));
    }
    // 実体を itemfile へ移動した直後に記録し、後続のリンク削除失敗時にも abort が整合復旧できるようにする。
    outcome.housed.push(h.clone());
    for link in &h.symlinks {
        std::fs::remove_file(link).map_err(|e| (link.clone(), e.into()))?;
    }
    Ok(())
}

fn perform(
    plan: &FsPlan,
    outcome: &mut FsOutcome,
) -> std::result::Result<(), (PathBuf, anyhow::Error)> {
    for m in &plan.moves {
        move_path(m).map_err(|e| (m.from.clone(), e))?;
        if m.is_itemfile_restore {
            crate::itemfile::remove_empty_itemfile_slot(&m.from);
        }
        outcome.moved.push(Moved {
            item: m.item,
            from: m.from.clone(),
            to: m.to.clone(),
            crossed: m.crossed,
            index_dir: m.index_dir.clone(),
            is_itemfile_restore: m.is_itemfile_restore,
            clears_user_itemfile_type: m.clears_user_itemfile_type,
            needs_rebind: m.needs_rebind,
            rebind_target: m.rebind_target,
        });
    }
    for c in &plan.creates {
        if let Err(e) = create_one(c) {
            crate::itemfile::remove_empty_itemfile_slot(&c.to);
            return Err((c.to.clone(), e));
        }
        outcome.created.push(c.clone());
    }
    for d in &plan.itemdatas {
        crate::itemdata::write_itemdata_atomic(
            &d.itemfile_root,
            &d.slot_file,
            &d.data,
            d.gz,
        )
        .map_err(|e| (d.slot_file.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: d.item,
            path: d.slot_file.clone(),
            is_itemfile: true,
            itemfile_type_change: d.type_change,
            cleared_itemdata: d.is_untag,
        });
    }
    for ft in &plan.itemfile_types {
        crate::itemdata::convert_itemfile_type_atomic(
            &ft.itemfile_root,
            &ft.slot_file,
            ft.to_gz,
        )
        .map_err(|e| (ft.slot_file.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: ft.item,
            path: ft.slot_file.clone(),
            is_itemfile: true,
            itemfile_type_change: Some(ft.to_gz),
            cleared_itemdata: false,
        });
    }
    for a in &plan.attrs {
        let path = outcome.target_of(&a.item).unwrap_or(&a.from).clone();
        set_attr(&path, &a.attr).map_err(|e| (path.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: a.item,
            path,
            is_itemfile: a.is_itemfile,
            itemfile_type_change: None,
            cleared_itemdata: false,
        });
    }
    for h in &plan.houses {
        house_one(h, outcome)?;
    }
    for d in &plan.deletes {
        delete_path(&d.path).map_err(|e| (d.path.clone(), e))?;
        if d.is_itemfile {
            crate::itemfile::remove_empty_itemfile_slot(&d.path);
        }
        outcome.deleted.push(d.clone());
    }
    for d in &plan.delete_itemfiles {
        std::fs::remove_file(&d.path)
            .map_err(|e| (d.path.clone(), e.into()))?;
        crate::itemfile::remove_empty_itemfile_slot(&d.path);
        outcome.deleted_itemfiles.push(d.clone());
    }
    Ok(())
}

fn created_ids(
    store: &Store,
    created: &[FsCreate],
) -> Result<HashMap<ItemId, ItemId>> {
    let keys: Vec<(ItemId, String)> = created
        .iter()
        .filter(|c| c.slot.is_none())
        .flat_map(FsCreate::entries)
        .filter_map(|(item, path)| {
            Some((
                item,
                canonical_location(&path)?.to_slash_lossy().to_string(),
            ))
        })
        .collect();
    let paths: Vec<String> = keys.iter().map(|(_, p)| p.clone()).collect();
    let by_path = query_locations_by_paths(store, &paths)?;
    let indexed = keys.iter().filter_map(|(item, p)| {
        Some((*item, ItemId::Stored(*by_path.get(p)?)))
    });
    let slots = created
        .iter()
        .filter_map(|c| Some((c.item, ItemId::Stored(c.slot?))));
    Ok(indexed.chain(slots).collect())
}

pub fn apply(
    store: &crate::db::Store,
    registry: &TagRegistry,
    plan: FsPlan,
) -> Result<FsOutcome> {
    for dir in &plan.mkdirs {
        std::fs::create_dir_all(dir)?;
    }
    let db_info = store.db_info()?;
    for villa in &plan.new_villas {
        let cur_dir = crate::itemfile::current_villa_dir(
            &villa.path,
            &db_info.db_created_hash,
        );
        let if_dir = cur_dir.join(crate::itemfile::ITEMFILE_DIR_NAME);
        std::fs::create_dir_all(&if_dir)?;
        crate::itemfile::write_db_info(&cur_dir, &db_info)?;
        crate::config::Config::register_villa_path(
            &store.config_path(),
            &villa.path,
        )?;
    }
    let home_if = store.itemfile_dir();
    for h in &plan.houses {
        let Some(if_dir) = h.itemfile_path.parent().and_then(Path::parent)
        else {
            continue;
        };
        std::fs::create_dir_all(if_dir)?;
        if if_dir != home_if {
            if let Some(gen_dir) = if_dir.parent() {
                if !gen_dir.join(crate::itemfile::INFO_FILE_NAME).exists() {
                    crate::itemfile::write_db_info(gen_dir, &db_info)?;
                }
            }
        }
    }
    let mut outcome = FsOutcome::default();
    if let Err((failed, cause)) = perform(&plan, &mut outcome) {
        return abort(store, registry, &plan, outcome, &failed, cause);
    }
    reindex(store, registry, &plan, &outcome)?;
    outcome.new_ids = created_ids(store, &outcome.created)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Bitical, Intrinsic, Origin, Rank, Tags, TypedTag};

    fn located_item(id: i64, paths: &[&Path]) -> Item {
        let mut tags = Tags::new();
        for p in paths {
            tags.push(
                TypedTag::new(
                    TagType::Base(SType::Path),
                    Bitical::String(p.to_string_lossy().to_string()),
                ),
                Origin::File,
            );
        }
        Item {
            id: ItemId::Stored(id),
            item_kind: crate::ItemKind::File,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags,
            item_count: None,
        }
    }

    fn untag_node(stype: SType, label: Option<&Path>) -> Vec<ResolvedNode> {
        let strategy = match stype {
            SType::Path => EditStrategy::Relocate,
            _ => EditStrategy::RemoveOnly,
        };
        vec![ResolvedNode {
            tag_type: TagType::Base(stype),
            label: label.map(|p| Label::from(p.to_string_lossy().as_ref())),
            strategy,
        }]
    }

    fn untag_path(label: Option<&Path>) -> Vec<ResolvedNode> {
        untag_node(SType::Path, label)
    }

    fn delete_paths(plan: &FsPlan) -> Vec<PathBuf> {
        plan.deletes.iter().map(|d| d.path.clone()).collect()
    }

    fn itemfile_item(id: i64, ip: &Path) -> Item {
        let mut tags = Tags::new();
        tags.push(
            TypedTag::new(
                TagType::Base(SType::Itemfile),
                Bitical::String(ip.to_string_lossy().to_string()),
            ),
            Origin::File,
        );
        Item {
            id: ItemId::Stored(id),
            item_kind: crate::ItemKind::File,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags,
            item_count: None,
        }
    }

    fn note(id: i64, body: &str) -> Item {
        let mut item = located_item(id, &[]);
        item.item_kind = crate::ItemKind::Item;
        item.tags
            .push(TypedTag::new(SType::Itemdata, body), Origin::User);
        item
    }

    fn node_of(stype: SType, value: &str) -> Vec<ResolvedNode> {
        vec![ResolvedNode {
            tag_type: TagType::Base(stype),
            label: Some(Label::from(value)),
            strategy: EditStrategy::Relocate,
        }]
    }

    #[test]
    fn tagging_path_on_items_without_files() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let x = base.join("x.md");
        let plan = plan_fs(
            &store,
            &reg,
            vec![(note(0, "body"), node_of(SType::Path, x.to_str().unwrap()))],
            QueryType::Tag,
        )
        .unwrap();
        assert_eq!(
            plan.creates[0].source,
            CreateSource::Content(String::new())
        );
        assert_eq!(plan.creates[0].to, x);

        let mut definition = note(0, "");
        definition.item_kind = crate::ItemKind::Tag;
        let plan = plan_fs(
            &store,
            &reg,
            vec![(definition, node_of(SType::Path, x.to_str().unwrap()))],
            QueryType::Tag,
        )
        .unwrap();
        assert!(matches!(plan.issues[..], [FsIssue::NotAnItem(..)]));
        assert!(!plan.issues[0].to_string().contains("note"));

        let plan = plan_fs(
            &store,
            &reg,
            vec![(note(0, ""), node_of(SType::Filename, "x.md"))],
            QueryType::Tag,
        )
        .unwrap();
        assert!(matches!(plan.issues[..], [FsIssue::CreateUnsupported(..)]));

        assert!(plan_fs(
            &store,
            &reg,
            vec![(note(0, ""), node_of(SType::Path, "x.md"))],
            QueryType::Tag,
        )
        .is_err());
    }

    #[test]
    fn itemfile_ids_start_after_the_slots_on_disk() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let slot =
            store
                .itemfile_dir()
                .join(crate::itemfile::itemfile_dir_name(
                    Origin::File.block_lo() + 9,
                ));
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(slot.join("a"), "").unwrap();
        assert_eq!(
            next_itemfile_ids(&store, &[], 1).unwrap(),
            [Origin::File.block_lo() + 10]
        );
    }

    fn indexed_store(
        names: &[&str],
    ) -> (Store, TagRegistry, tempfile::TempDir, PathBuf) {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap().join("files");
        std::fs::create_dir_all(&base).unwrap();
        for n in names {
            std::fs::write(base.join(n), n).unwrap();
        }
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        crate::indexing::indexer::Indexer::new(&store, &reg)
            .run(&[&base], None, false)
            .unwrap();
        (store, reg, dir, base)
    }

    fn create(item: ItemId, source: CreateSource, to: PathBuf) -> FsCreate {
        let index_dir = to.parent().unwrap().to_path_buf();
        FsCreate {
            item,
            source,
            to,
            slot: None,
            members: vec![],
            carried: vec![],
            is_gztext: false,
            index_dir,
        }
    }

    #[test]
    fn apply_creates_indexes_and_reports_ids() {
        let (store, reg, _dir, base) = indexed_store(&["a.txt"]);
        let (x, y) = (ItemId::Stored(0), ItemId::new_volatile());
        let creates = vec![
            create(x, CreateSource::Content("body".into()), base.join("x.md")),
            create(
                y,
                CreateSource::Copy(base.join("a.txt")),
                base.join("y.txt"),
            ),
        ];
        let outcome = apply(
            &store,
            &reg,
            FsPlan {
                creates,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(base.join("x.md")).unwrap(), b"body");
        assert_eq!(
            std::fs::read(base.join("y.txt")).unwrap(),
            std::fs::read(base.join("a.txt")).unwrap()
        );
        assert!(outcome.new_ids[&x].is_file() && outcome.new_ids[&y].is_file());
        assert_ne!(outcome.new_ids[&x], outcome.new_ids[&y]);
    }

    #[test]
    fn apply_creates_an_itemfile_in_its_reserved_slot() {
        let (store, reg, _dir, _base) = indexed_store(&["a.txt"]);
        let id = Origin::File.block_lo() + 40;
        let to = store
            .itemfile_dir()
            .join(crate::itemfile::itemfile_dir_name(id))
            .join("memo.txt");
        let c = FsCreate {
            slot: Some(id),
            ..create(
                ItemId::new_volatile(),
                CreateSource::Content(String::new()),
                to,
            )
        };
        let outcome = apply(
            &store,
            &reg,
            FsPlan {
                creates: vec![c.clone()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.new_ids[&c.item], ItemId::Stored(id));
        assert_eq!(query_locations_by_items(&store, &[id]).unwrap().len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_copies_everything_and_sets_the_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir_all(from.join("empty")).unwrap();
        std::fs::create_dir_all(from.join("real")).unwrap();
        std::fs::write(from.join("old.txt"), "o").unwrap();
        std::os::unix::fs::symlink(from.join("real"), from.join("link"))
            .unwrap();
        filetime::set_file_mtime(
            from.join("old.txt"),
            filetime::FileTime::from_unix_time(1_000_000_000, 0),
        )
        .unwrap();
        copy_tree(&from, &to, CopiedMtime::Now).unwrap();
        let mtime = |p: &Path| {
            filetime::FileTime::from_last_modification_time(
                &std::fs::metadata(p).unwrap(),
            )
        };
        assert!(to.join("empty").is_dir());
        assert!(std::fs::symlink_metadata(to.join("link"))
            .unwrap()
            .is_symlink());
        assert!(mtime(&to.join("old.txt")) > mtime(&from.join("old.txt")));
    }

    #[test]
    fn test_plan_fs_untag_path_houses_all_or_unlinks_partial_hardlink() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let base = dir.path().canonicalize().unwrap();
        let (a, b) = (base.join("a.txt"), base.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let item = located_item(1, &[&a, &b]);

        let all = plan_fs(
            &store,
            &reg,
            vec![(item.clone(), untag_path(None))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(all.deletes.is_empty());
        assert_eq!(all.houses.len(), 1);
        assert_eq!(all.houses[0].real_path, a);
        assert_eq!(all.houses[0].symlinks, vec![b.clone()]);
        assert_eq!(
            all.houses[0].candidate_names,
            vec!["a.txt".to_string(), "b.txt".to_string()]
        );
        assert!(all.issues.is_empty());

        let one = plan_fs(
            &store,
            &reg,
            vec![(item.clone(), untag_path(Some(&b)))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(one.houses.is_empty());
        assert_eq!(delete_paths(&one), vec![b]);

        let other = base.join("other.txt");
        let none = plan_fs(
            &store,
            &reg,
            vec![(item, untag_path(Some(&other)))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(delete_paths(&none).is_empty() && none.issues.is_empty());
    }

    #[test]
    fn test_plan_fs_untag_path_dedups_listed_paths_when_housing() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let base = dir.path().canonicalize().unwrap();
        let (a, b) = (base.join("a.txt"), base.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let nodes: Vec<ResolvedNode> = [untag_path(None), untag_path(Some(&b))]
            .into_iter()
            .flatten()
            .collect();
        let plan = plan_fs(
            &store,
            &reg,
            vec![(located_item(1, &[&a, &b]), nodes)],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(plan.houses.len(), 1);
        assert_eq!(plan.houses[0].real_path, a);
        assert_eq!(plan.houses[0].symlinks, vec![b]);
    }

    #[test]
    fn test_canonicalize_lenient_appends_the_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        assert_eq!(canonicalize_lenient(dir.path()).unwrap(), base);
        assert_eq!(
            canonicalize_lenient(&dir.path().join("x/y")).unwrap(),
            base.join("x/y")
        );
    }

    #[test]
    fn test_plan_fs_untag_path_rejects_a_directory() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let d = dir.path().join("d");
        std::fs::create_dir(&d).unwrap();
        assert!(plan_fs(
            &store,
            &reg,
            vec![(located_item(1, &[&d]), untag_path(None))],
            QueryType::Untag,
        )
        .is_err());
    }

    #[test]
    fn test_plan_fs_untag_item_id_inspects_non_empty_dir_and_unindexed() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let d = base.join("d");
        let c = d.join("c.txt");
        let sub = d.join("sub");
        let e = sub.join("e.txt");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&c, "c").unwrap();
        std::fs::write(&e, "e").unwrap();

        crate::indexing::indexer::Indexer::new(&store, &reg)
            .run(&[&d], None, false)
            .unwrap();
        let found = crate::search::search_nowarn(
            &store,
            &reg,
            &format!("path:{:?}", d.to_string_lossy()),
            crate::SearchOptions::default(),
        )
        .unwrap();
        let dir_item = found.results[0].clone();

        let plan = plan_fs(
            &store,
            &reg,
            vec![(dir_item.clone(), untag_node(SType::ItemId, None))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(plan.issues.is_empty());
        assert_eq!(plan.non_empty_dirs.len(), 1);
        assert_eq!(plan.non_empty_dirs[0].descendants.len(), 2);
        assert_eq!(plan.non_empty_dirs[0].sub_dir_items.len(), 1);

        std::fs::write(d.join("unindexed.txt"), "u").unwrap();
        let bad = plan_fs(
            &store,
            &reg,
            vec![(dir_item, untag_node(SType::ItemId, None))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(matches!(
            bad.issues.as_slice(),
            [FsIssue::DirectoryContainsUnindexed(_, _)]
        ));
    }

    #[test]
    fn test_plan_fs_untag_path_reports_a_missing_source() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let gone = dir.path().join("gone.txt");
        let plan = plan_fs(
            &store,
            &reg,
            vec![(located_item(1, &[&gone]), untag_path(None))],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(
            plan.issues,
            vec![FsIssue::SourceMissing(ItemId::Stored(1), gone)]
        );
        assert!(plan.deletes.is_empty() && plan.houses.is_empty());
    }

    #[test]
    fn test_plan_fs_itemfile_tag_restore_and_reject_partial() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let ip = base.join("home/itemfile/1/a.txt");
        std::fs::create_dir_all(ip.parent().unwrap()).unwrap();
        std::fs::write(&ip, "data").unwrap();
        let item = itemfile_item(1, &ip);

        // Partial relocate fails on Itemfile
        let bad = vec![ResolvedNode {
            tag_type: TagType::Base(SType::Filename),
            label: Some(Label::from("x.txt")),
            strategy: EditStrategy::Relocate,
        }];
        assert!(plan_fs(
            &store,
            &reg,
            vec![(item.clone(), bad)],
            QueryType::Tag
        )
        .is_err());

        // Full path restore succeeds
        let target = base.join("restored/a.txt");
        let ok = vec![ResolvedNode {
            tag_type: TagType::Base(SType::Path),
            label: Some(Label::from(target.to_string_lossy().as_ref())),
            strategy: EditStrategy::Relocate,
        }];
        let plan =
            plan_fs(&store, &reg, vec![(item, ok)], QueryType::Tag).unwrap();
        assert_eq!(plan.moves.len(), 1);
        assert!(plan.moves[0].is_itemfile_restore);
        assert_eq!(plan.moves[0].from, ip);
        assert_eq!(plan.moves[0].to, target);
    }

    #[test]
    fn test_apply_itemfile_delete_moves_to_removed_files() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let files = base.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let f = files.join("a.txt");
        std::fs::write(&f, "hello").unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        crate::indexing::indexer::Indexer::new(&store, &reg)
            .run(&[&files], None, false)
            .unwrap();
        let item = crate::search::search_nowarn(
            &store,
            &reg,
            "filename:a.txt",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results
        .remove(0);

        let mut plan = plan_fs(
            &store,
            &reg,
            vec![(item.clone(), untag_path(None))],
            QueryType::Untag,
        )
        .unwrap();
        plan.houses[0].resolved_name = Some("a.txt".to_string());
        let slot_dir =
            plan.houses[0].itemfile_path.parent().unwrap().to_path_buf();
        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.housed.len(), 1);
        assert!(!f.exists());

        let housed_item = crate::search::search_nowarn(
            &store,
            &reg,
            "itemfile:*",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results
        .remove(0);

        let del_plan = plan_fs(
            &store,
            &reg,
            vec![(housed_item, untag_node(SType::Itemfile, None))],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(del_plan.delete_itemfiles.len(), 1);
        let del_outcome = apply(&store, &reg, del_plan).unwrap();
        assert_eq!(del_outcome.deleted_itemfiles.len(), 1);
        assert!(
            !slot_dir.exists(),
            "empty slot dir must be removed on delete"
        );
        assert!(crate::search::search_nowarn(
            &store,
            &reg,
            "itemfile:*",
            crate::SearchOptions::default(),
        )
        .unwrap()
        .results
        .is_empty());
        assert_eq!(
            crate::search::search_nowarn(
                &store,
                &reg,
                "removed_file:true",
                crate::SearchOptions::default(),
            )
            .unwrap()
            .results
            .len(),
            1
        );
    }

    #[test]
    fn test_check_location_tag_duplicates() {
        let reg = TagRegistry::with_standard();

        // 互いに重複しない組み合わせは OK
        assert!(check_location_tag(
            &[TagType::Base(SType::Parentdir), TagType::Base(SType::Stem)],
            &reg
        )
        .is_ok());

        assert!(check_location_tag(
            &[TagType::Base(SType::Stem), TagType::Base(SType::Extension)],
            &reg
        )
        .is_ok());

        // 重複する組み合わせはエラー
        assert!(check_location_tag(
            &[TagType::Base(SType::Path), TagType::Base(SType::Stem)],
            &reg
        )
        .is_err());

        assert!(check_location_tag(
            &[TagType::Base(SType::Filename), TagType::Base(SType::Stem)],
            &reg
        )
        .is_err());

        assert!(check_location_tag(
            &[
                TagType::Base(SType::Filename),
                TagType::Base(SType::Extension)
            ],
            &reg
        )
        .is_err());

        assert!(check_location_tag(
            &[TagType::Base(SType::Stem), TagType::Base(SType::Stem)],
            &reg
        )
        .is_err());
    }

    #[test]
    fn test_is_fs_strategy() {
        assert!(is_fs_strategy(EditStrategy::Relocate));
        assert!(is_fs_strategy(EditStrategy::SetFileAttr));
        assert!(!is_fs_strategy(EditStrategy::Append));
        assert!(!is_fs_strategy(EditStrategy::Replace));
        assert!(!is_fs_strategy(EditStrategy::RemoveOnly));
        assert!(!is_fs_strategy(EditStrategy::ModifyInjection));
        assert!(is_itemfile_edit_type(&TagType::Base(SType::Itemdata)));
        assert!(is_itemfile_edit_type(&TagType::Base(SType::ItemfileType)));
        assert!(!is_itemfile_edit_type(&TagType::Base(SType::Name)));
        assert!(!is_itemfile_edit_type(&TagType::Base(SType::Itemfile)));
    }

    #[test]
    fn test_file_attr_of() {
        let reg = TagRegistry::with_standard();
        let attr = file_attr_of(
            &TagType::Base(SType::Mtime),
            &Label::from("2020-01-01"),
            &reg,
        )
        .unwrap();
        assert!(matches!(attr, FileAttr::Mtime(_)));

        assert!(file_attr_of(
            &TagType::Base(SType::Path),
            &Label::from("foo.txt"),
            &reg,
        )
        .is_err());
    }

    #[test]
    fn test_fs_issue_display() {
        let id = ItemId::Stored(42);
        let p1 = PathBuf::from("/a/b.txt");
        let p2 = PathBuf::from("/a/c.txt");
        let issue = FsIssue::MultipleLocations(id, vec![p1, p2], Vec::new());
        let s = issue.to_string();
        assert!(s.contains("42"));
        assert!(s.contains("/a/b.txt"));
        assert!(s.contains("/a/c.txt"));
    }

    fn open_test_store(dir: &Path, registry: &TagRegistry) -> crate::db::Store {
        let store = crate::db::Store::open(dir).unwrap();
        crate::indexing::indexer::Indexer::new(&store, registry)
            .initialize_tables()
            .unwrap();
        store
    }

    #[test]
    fn test_plan_fs_basic_rename() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.txt");
        std::fs::write(&p, "hello").unwrap();
        let item = located_item(1, &[&p]);

        let nodes = vec![ResolvedNode {
            tag_type: TagType::Base(SType::Stem),
            label: Some(Label::from("b")),
            strategy: EditStrategy::Relocate,
        }];

        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let plan =
            plan_fs(&store, &reg, vec![(item, nodes)], QueryType::Tag).unwrap();
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, p);
        assert_eq!(plan.moves[0].to, dir.path().join("b.txt"));
        assert!(plan.issues.is_empty());

        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.count(), 1);
        assert!(!p.exists());
        assert!(dir.path().join("b.txt").exists());
    }

    #[test]
    fn test_apply_crossed_copy_and_delete() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file.txt");
        let to = dir.path().join("sub").join("file.txt");
        std::fs::write(&p, "content").unwrap();

        let plan = FsPlan {
            moves: vec![FsMove {
                item: ItemId::Stored(1),
                from: p.clone(),
                to: to.clone(),
                crossed: true,
                index_dir: dir.path().join("sub"),
                is_itemfile_restore: false,
                clears_user_itemfile_type: false,
                needs_rebind: false,
                replaced_notice: false,
                rebind_target: None,
            }],
            mkdirs: vec![dir.path().join("sub")],
            ..FsPlan::default()
        };

        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.count(), 1);
        assert_eq!(outcome.moved[0].crossed, true);
        assert!(!p.exists());
        assert!(to.exists());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "content");
    }

    #[test]
    fn test_apply_sets_mtime() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file.txt");
        std::fs::write(&p, "content").unwrap();

        let plan = FsPlan {
            attrs: vec![FsAttr {
                item: ItemId::Stored(1),
                from: p.clone(),
                attr: FileAttr::Mtime(crate::types::FileTimestamp(1577836800)),
                is_itemfile: false,
            }],
            ..FsPlan::default()
        };

        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.count(), 1);
        assert_eq!(
            outcome.attrs_set,
            vec![AttrSet {
                item: ItemId::Stored(1),
                path: p.clone(),
                is_itemfile: false,
                itemfile_type_change: None,
                cleared_itemdata: false,
            }]
        );

        let meta = std::fs::metadata(&p).unwrap();
        let ft = filetime::FileTime::from_last_modification_time(&meta);
        assert_eq!(ft.unix_seconds(), 1577836800);
    }

    #[test]
    fn test_index_dir_of_is_the_parent_or_the_topmost_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        assert_eq!(index_dir_of(&base.join("a.txt")), base);
        assert_eq!(index_dir_of(&base.join("x/y/a.txt")), base.join("x"));
    }

    #[test]
    fn test_apply_deletes_files_and_directories() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("d");
        let c = d.join("c.txt");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(&c, "x").unwrap();
        let plan = FsPlan {
            deletes: vec![
                FsDelete {
                    item: ItemId::Stored(2),
                    path: c.clone(),
                    is_itemfile: false,
                },
                FsDelete {
                    item: ItemId::Stored(1),
                    path: d.clone(),
                    is_itemfile: false,
                },
            ],
            ..FsPlan::default()
        };
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.count(), 2);
        assert!(!d.exists());
    }

    #[test]
    fn test_apply_deletes_a_symlink_but_not_its_target() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let (target, link) =
            (dir.path().join("t.txt"), dir.path().join("l.txt"));
        std::fs::write(&target, "x").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let plan = FsPlan {
            deletes: vec![FsDelete {
                item: ItemId::Stored(1),
                path: link.clone(),
                is_itemfile: false,
            }],
            ..FsPlan::default()
        };
        let store = open_test_store(&dir.path().join("home/db"), &reg);
        apply(&store, &reg, plan).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert!(target.exists());
    }

    #[test]
    fn test_apply_stops_at_a_failed_deletion_reflecting_completed_ones() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().canonicalize().unwrap().join("f");
        let (c, gone) = (files.join("c.txt"), files.join("gone.txt"));
        std::fs::create_dir(&files).unwrap();
        std::fs::write(&c, "x").unwrap();
        let store = open_test_store(&dir.path().join("db"), &reg);
        crate::indexing::indexer::Indexer::new(&store, &reg)
            .run(&[&files], None, false)
            .unwrap();
        let plan = FsPlan {
            deletes: vec![
                FsDelete {
                    item: ItemId::Stored(1),
                    path: c.clone(),
                    is_itemfile: false,
                },
                FsDelete {
                    item: ItemId::Stored(2),
                    path: gone.clone(),
                    is_itemfile: false,
                },
            ],
            ..FsPlan::default()
        };
        let err = apply(&store, &reg, plan).unwrap_err().to_string();
        assert!(!c.exists());
        assert!(err.contains("gone.txt"));
        assert!(err.contains(&format!("{c:?} (deleted)")));
        let found = crate::search::search_nowarn(
            &store,
            &reg,
            "filename:c.txt",
            crate::SearchOptions::default(),
        )
        .unwrap();
        assert!(found.results.is_empty());
    }

    #[test]
    fn test_vacated_ranges_keep_siblings_sharing_a_name_prefix_apart() {
        let vacated = ["/r/ab", "/r/a/x", "/r/a"].map(Path::new).to_vec();
        assert_eq!(
            top_level(vacated.clone()),
            ["/r/a", "/r/ab"].map(Path::new).to_vec()
        );
        let (parents, gone) = vacated_ranges(vacated, &HashSet::new());
        assert!(parents.is_empty());
        assert_eq!(gone, ["/r/a", "/r/ab"].map(PathBuf::from).to_vec());
    }

    #[test]
    fn test_vacated_ranges_use_an_indexed_parent_or_the_path_itself() {
        let vacated = ["/r/d/c.txt", "/r/d", "/r/x.txt", "/top"]
            .map(Path::new)
            .to_vec();
        let indexed = HashSet::from([PathBuf::from("/r")]);
        let (parents, gone) = vacated_ranges(vacated, &indexed);
        assert_eq!(parents, vec![PathBuf::from("/r")]);
        assert_eq!(gone, vec![PathBuf::from("/top")]);
    }

    fn planned_move(from: &str, to: &str, index_dir: &str) -> FsMove {
        FsMove {
            item: ItemId::Stored(1),
            from: PathBuf::from(from),
            to: PathBuf::from(to),
            crossed: false,
            index_dir: PathBuf::from(index_dir),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
        }
    }

    fn moved(m: &FsMove) -> Moved {
        Moved {
            item: m.item.clone(),
            from: m.from.clone(),
            to: m.to.clone(),
            crossed: m.crossed,
            index_dir: m.index_dir.clone(),
            is_itemfile_restore: m.is_itemfile_restore,
            clears_user_itemfile_type: m.clears_user_itemfile_type,
            needs_rebind: m.needs_rebind,
            rebind_target: m.rebind_target,
        }
    }

    fn indexed(paths: &[&str]) -> HashSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn test_reindex_ranges_index_an_indexed_source_parent() {
        let m = planned_move("/r/a.txt", "/s/a.txt", "/s");
        let outcome = FsOutcome {
            moved: vec![moved(&m)],
            ..FsOutcome::default()
        };
        let plan = FsPlan {
            moves: vec![m],
            ..FsPlan::default()
        };
        let (dirs, gone) =
            reindex_ranges(&plan, &outcome, &indexed(&["/r", "/s"]));
        assert_eq!(dirs, ["/r", "/s"].map(PathBuf::from).to_vec());
        assert!(gone.is_empty());
    }

    #[test]
    fn test_reindex_ranges_drop_a_moved_indexing_directory() {
        let m = planned_move("/r", "/s/r", "/s");
        let outcome = FsOutcome {
            moved: vec![moved(&m)],
            ..FsOutcome::default()
        };
        let plan = FsPlan {
            moves: vec![m],
            ..FsPlan::default()
        };
        let (dirs, gone) = reindex_ranges(&plan, &outcome, &indexed(&["/s"]));
        assert_eq!(dirs, vec![PathBuf::from("/s")]);
        assert_eq!(gone, vec![PathBuf::from("/r")]);
    }

    #[test]
    fn test_reindex_ranges_index_an_attr_path_whose_parent_is_not_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("x.txt");
        let outcome = FsOutcome {
            attrs_set: vec![AttrSet {
                item: ItemId::Stored(1),
                path: path.clone(),
                is_itemfile: false,
                itemfile_type_change: None,
                cleared_itemdata: false,
            }],
            ..FsOutcome::default()
        };
        let (dirs, gone) =
            reindex_ranges(&FsPlan::default(), &outcome, &HashSet::new());
        assert_eq!(dirs, vec![path]);
        assert!(gone.is_empty());
    }

    #[test]
    fn test_reindex_ranges_index_the_parent_of_a_deleted_path() {
        let outcome = FsOutcome {
            deleted: vec![
                FsDelete {
                    item: ItemId::Stored(1),
                    path: PathBuf::from("/r/a.txt"),
                    is_itemfile: false,
                },
                FsDelete {
                    item: ItemId::Stored(2),
                    path: PathBuf::from("/top"),
                    is_itemfile: false,
                },
            ],
            ..FsOutcome::default()
        };
        let (dirs, gone) =
            reindex_ranges(&FsPlan::default(), &outcome, &indexed(&["/r"]));
        assert_eq!(dirs, vec![PathBuf::from("/r")]);
        assert_eq!(gone, vec![PathBuf::from("/top")]);
    }

    fn a_move() -> FsMove {
        planned_move("/a/x.txt", "/b/x.txt", "/b")
    }

    #[test]
    fn merged_plan_keeps_both_sides() {
        let a = FsPlan {
            moves: vec![a_move()],
            issues: vec![FsIssue::NoLocation(ItemId::Stored(1))],
            ..FsPlan::default()
        };
        let b = FsPlan {
            deletes: vec![FsDelete {
                item: ItemId::Stored(2),
                path: PathBuf::from("/x"),
                is_itemfile: false,
            }],
            ..FsPlan::default()
        };
        let m = a.merge(b);
        assert_eq!((m.moves.len(), m.deletes.len(), m.issues.len()), (1, 1, 1));
    }

    #[test]
    fn warn_unsupported_returns_the_items_it_skips() {
        let mut plan = FsPlan {
            issues: vec![
                FsIssue::CreateUnsupported(ItemId::Stored(1)),
                FsIssue::NoLocation(ItemId::Stored(2)),
            ],
            ..FsPlan::default()
        };
        let mut warnings: Vec<crate::query::error::Warning> = Vec::new();
        assert_eq!(
            plan.warn_unsupported(&mut warnings),
            HashSet::from([ItemId::Stored(1)])
        );
        assert_eq!((plan.issues.len(), warnings.len()), (1, 1));
    }

    #[test]
    fn test_plan_fs_untag_specific_item_id_and_itemfile_labels() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let if1 = base.join("home/itemfile/1/a.txt");
        let if2 = base.join("home/itemfile/2/b.txt");
        std::fs::create_dir_all(if1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(if2.parent().unwrap()).unwrap();
        std::fs::write(&if1, "1").unwrap();
        std::fs::write(&if2, "2").unwrap();
        let f1 = base.join("f1.txt");
        let f2 = base.join("f2.txt");
        std::fs::write(&f1, "a").unwrap();
        std::fs::write(&f2, "b").unwrap();

        let p_if = plan_fs(
            &store,
            &reg,
            vec![
                (
                    itemfile_item(1, &if1),
                    untag_node(SType::Itemfile, Some(&if1)),
                ),
                (
                    itemfile_item(2, &if2),
                    untag_node(SType::Itemfile, Some(&if1)),
                ),
            ],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(p_if.delete_itemfiles.len(), 1);
        assert_eq!(p_if.delete_itemfiles[0].item, ItemId::Stored(1));

        let p_id = plan_fs(
            &store,
            &reg,
            vec![
                (
                    located_item(10, &[&f1]),
                    vec![ResolvedNode {
                        tag_type: TagType::Base(SType::ItemId),
                        label: Some(Label::other(Bitical::Integer(10))),
                        strategy: EditStrategy::RemoveOnly,
                    }],
                ),
                (
                    located_item(11, &[&f2]),
                    vec![ResolvedNode {
                        tag_type: TagType::Base(SType::ItemId),
                        label: Some(Label::other(Bitical::Integer(10))),
                        strategy: EditStrategy::RemoveOnly,
                    }],
                ),
            ],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(p_id.deletes.len(), 1);
        assert_eq!(p_id.deletes[0].item, ItemId::Stored(10));
    }

    #[test]
    fn test_plan_fs_untag_itemfile_plus_path_falls_through_for_regular() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let f = base.join("a.txt");
        std::fs::write(&f, "a").unwrap();

        let mut nodes = untag_node(SType::Itemfile, None);
        nodes.extend(untag_path(None));
        let plan = plan_fs(
            &store,
            &reg,
            vec![(located_item(1, &[&f]), nodes)],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(plan.houses.len(), 1);
        assert_eq!(plan.houses[0].real_path, f);
    }

    #[cfg(unix)]
    #[test]
    fn test_plan_fs_untag_real_path_with_only_symlink_remaining_houses() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let target = base.join("t.txt");
        let link = base.join("l.txt");
        std::fs::write(&target, "a").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let item = located_item(1, &[&target, &link]);
        let plan = plan_fs(
            &store,
            &reg,
            vec![(item, untag_path(Some(&target)))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(plan.deletes.is_empty());
        assert_eq!(plan.houses.len(), 1);
        assert_eq!(plan.houses[0].real_path, target);
        assert_eq!(plan.houses[0].symlinks, vec![link]);
    }

    #[test]
    fn test_plan_fs_rejects_relative_restore_managed_dir_and_collision() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = open_test_store(&base.join("home/db"), &reg);
        let fid = Origin::File.block_lo() + 1;
        let ip = store.itemfile_dir().join(format!("{fid}/body.txt"));
        std::fs::create_dir_all(ip.parent().unwrap()).unwrap();
        std::fs::write(&ip, "body").unwrap();

        let rel = vec![ResolvedNode {
            tag_type: TagType::Base(SType::Path),
            label: Some(Label::from("rel.txt")),
            strategy: EditStrategy::Relocate,
        }];
        assert!(plan_fs(
            &store,
            &reg,
            vec![(itemfile_item(fid, &ip), rel)],
            QueryType::Tag,
        )
        .is_err());

        let reg_file = base.join("reg.txt");
        std::fs::write(&reg_file, "r").unwrap();
        let bad_target = store.db_dir.join("leak.txt");
        let mv_bad = vec![ResolvedNode {
            tag_type: TagType::Base(SType::Path),
            label: Some(Label::from(bad_target.to_string_lossy().as_ref())),
            strategy: EditStrategy::Relocate,
        }];
        assert!(plan_fs(
            &store,
            &reg,
            vec![(located_item(fid + 1, &[&reg_file]), mv_bad)],
            QueryType::Tag,
        )
        .is_err());

        // Collision at destination itemfile slot rejects plan
        assert!(plan_fs(
            &store,
            &reg,
            vec![(located_item(fid, &[&reg_file]), untag_path(None))],
            QueryType::Untag,
        )
        .is_err());
    }

    #[test]
    fn test_house_one_records_housed_before_symlink_removal_error() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let src = base.join("src.txt");
        let fid = Origin::File.block_lo() + 1;
        let dst = base.join(format!("itemfile/{fid}/src.txt"));
        std::fs::write(&src, "data").unwrap();
        let h = FsHouse {
            item: ItemId::Stored(fid),
            real_path: src.clone(),
            symlinks: vec![base.join("missing_link.txt")],
            itemfile_path: dst.clone(),
            crossed: false,
            candidate_names: vec!["src.txt".to_string()],
            resolved_name: Some("src.txt".to_string()),
        };
        let mut outcome = FsOutcome::default();
        assert!(house_one(&h, &mut outcome).is_err());
        assert!(dst.exists());
        assert_eq!(outcome.housed.len(), 1);
        assert_eq!(outcome.housed[0].itemfile_path, dst);

        // Missing source cleans up newly created empty slot directory
        let fid2 = Origin::File.block_lo() + 2;
        let dst2 = base.join(format!("itemfile/{fid2}/gone.txt"));
        let h2 = FsHouse {
            item: ItemId::Stored(fid2),
            real_path: base.join("gone.txt"),
            symlinks: Vec::new(),
            itemfile_path: dst2.clone(),
            crossed: false,
            candidate_names: vec!["gone.txt".to_string()],
            resolved_name: None,
        };
        assert!(house_one(&h2, &mut outcome).is_err());
        assert!(!dst2.parent().unwrap().exists());
    }

    #[test]
    fn test_normalize_non_empty_dir_plans_drops_nested_subdir_and_deletes() {
        let d = PathBuf::from("/root/d");
        let sub = PathBuf::from("/root/d/sub");
        let f = PathBuf::from("/root/d/sub/a.txt");
        let empty_sub_plan = |id, p: PathBuf| NonEmptyDirPlan {
            dir_item: ItemId::Stored(id),
            dir_path: p.clone(),
            all_delete_items: vec![ItemId::Stored(id)],
            all_delete_paths: vec![p.clone()],
            sub_dir_items: vec![],
            sub_dir_paths: vec![p],
            descendants: vec![],
            planned_villas: vec![],
        };
        let mut plan = FsPlan {
            non_empty_dirs: vec![
                empty_sub_plan(2, sub),
                empty_sub_plan(1, d.clone()),
            ],
            deletes: vec![
                FsDelete {
                    item: ItemId::Stored(3),
                    path: f,
                    is_itemfile: false,
                },
                FsDelete {
                    item: ItemId::Stored(4),
                    path: PathBuf::from("/root/other.txt"),
                    is_itemfile: false,
                },
            ],
            ..FsPlan::default()
        };
        normalize_non_empty_dir_plans(&mut plan);
        assert_eq!(plan.non_empty_dirs.len(), 1);
        assert_eq!(plan.non_empty_dirs[0].dir_path, d);
        assert_eq!(plan.deletes.len(), 1);
        assert_eq!(plan.deletes[0].path, PathBuf::from("/root/other.txt"));
    }

    #[test]
    fn test_identity_mismatch_compares_inode_and_btime() {
        let f1 = uuid::Uuid::from_u64_pair(1, 100);
        let f1_diff_dev = uuid::Uuid::from_u64_pair(9, 100);
        let f2 = uuid::Uuid::from_u64_pair(1, 200);
        let db = FileRefRecord {
            file_id: f1,
            btime: Some(500),
            is_dir: false,
        };
        assert!(!identity_mismatch(&db, f1_diff_dev, Some(500)));
        assert!(identity_mismatch(&db, f2, Some(500)));
        assert!(identity_mismatch(&db, f1, Some(501)));
        assert!(!identity_mismatch(&db, f1_diff_dev, None));
    }

    #[test]
    fn test_clear_colliding_rebinds_disables_duplicate_keys() {
        let f1 = uuid::Uuid::from_u64_pair(1, 10);
        let f2 = uuid::Uuid::from_u64_pair(1, 20);
        let mut m1 = planned_move("/a", "/a2", "/");
        let mut m2 = planned_move("/b", "/b2", "/");
        let mut m3 = planned_move("/c", "/c2", "/");
        m1.needs_rebind = true;
        m2.needs_rebind = true;
        m3.needs_rebind = true;
        let mut moves = vec![m1, m2, m3];
        // (f1, None) と (f1, Some(1)) も衝突として両方解除する
        let keys =
            vec![Some((f1, None)), Some((f1, Some(1))), Some((f2, Some(2)))];
        clear_colliding_rebinds(&mut moves, &keys);
        assert!(!moves[0].needs_rebind);
        assert!(!moves[1].needs_rebind);
        assert!(moves[2].needs_rebind);
    }

    #[test]
    fn test_same_live_file_identity_is_strict() {
        let f1 = uuid::Uuid::from_u64_pair(1, 100);
        let f1_diff_dev = uuid::Uuid::from_u64_pair(2, 100);
        assert!(same_live_file_identity((f1, Some(10)), (f1, Some(10))));
        assert!(!same_live_file_identity(
            (f1, Some(10)),
            (f1_diff_dev, Some(10))
        ));
        assert!(!same_live_file_identity((f1, None), (f1, Some(10))));
    }

    #[test]
    fn test_is_rebind_target_free_rejects_fr_and_rf_collisions() -> Result<()> {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir()?;
        let store = open_test_store(&dir.path().join("db"), &reg);
        let f_fr = uuid::Uuid::from_u64_pair(1, 701);
        let f_rf = uuid::Uuid::from_u64_pair(1, 702);
        let f_free = uuid::Uuid::from_u64_pair(1, 703);

        store.conn.execute(
            &format!(
                "COPY (SELECT 20::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{f_fr}'::UUID AS file_id, false AS is_dir, \
                 1::BIGINT AS size, 1::BIGINT AS mtime, 100::BIGINT AS btime) \
                 TO '{}' (FORMAT PARQUET)",
                store
                    .path_for_target(crate::db::TargetTable::FileReferences)
                    .display()
            ),
            [],
        )?;
        store.conn.execute(
            &format!(
                "COPY (SELECT 30::BIGINT AS item_id, 0::BIGINT AS rank, \
                 '{f_rf}'::UUID AS file_id, 0::BIGINT AS scan_hash, \
                 0::BIGINT AS basename_scan_hash, '/old'::VARCHAR AS path, \
                 1::BIGINT AS size, 1::BIGINT AS mtime, false AS is_dir, \
                 1::BIGINT AS removed_file_at, 200::BIGINT AS btime) \
                 TO '{}' (FORMAT PARQUET)",
                store
                    .path_for_target(crate::db::TargetTable::RemovedFiles)
                    .display()
            ),
            [],
        )?;

        assert!(!is_rebind_target_free(&store, 10, f_fr, Some(100))?);
        assert!(is_rebind_target_free(&store, 20, f_fr, Some(100))?);
        assert!(!is_rebind_target_free(&store, 10, f_rf, Some(200))?);
        assert!(is_rebind_target_free(&store, 10, f_free, Some(300))?);
        Ok(())
    }

    #[test]
    fn test_itemfile_type_write_actions_from_outcome() {
        use crate::edit::write::{DeleteTarget, TagOp, WriteAction};

        let del = |id: i64| WriteAction::Delete {
            item: ItemId::Stored(id),
            kind: ItemKind::File,
            tags: vec![DeleteTarget::Type(TagType::Base(SType::ItemfileType))],
        };
        let add_gz = |id: i64| WriteAction::Add {
            item: ItemId::Stored(id),
            kind: ItemKind::File,
            tags: vec![TagOp::Append(TypedTag::new(
                SType::ItemfileType,
                "gztext",
            ))],
        };
        let mk_move = |id: i64, clears: bool| Moved {
            item: ItemId::Stored(id),
            from: PathBuf::from("/from"),
            to: PathBuf::from("/to"),
            crossed: false,
            index_dir: PathBuf::from("/to"),
            is_itemfile_restore: clears,
            clears_user_itemfile_type: clears,
            needs_rebind: false,
            rebind_target: None,
        };
        let mk_create = |slot: i64, is_gztext: bool| FsCreate {
            item: ItemId::new_volatile(),
            source: CreateSource::Content(String::new()),
            to: PathBuf::from("/if/s/a.txt"),
            slot: Some(slot),
            members: vec![],
            carried: vec![],
            is_gztext,
            index_dir: PathBuf::from("/if/s"),
        };
        let mk_attr = |id: i64, change: Option<bool>| AttrSet {
            item: ItemId::Stored(id),
            path: PathBuf::from("/if/a"),
            is_itemfile: true,
            itemfile_type_change: change,
            cleared_itemdata: false,
        };

        let outcome = FsOutcome {
            moved: vec![mk_move(1, true), mk_move(2, false)],
            created: vec![mk_create(10, true), mk_create(11, false)],
            attrs_set: vec![
                mk_attr(20, Some(true)),
                mk_attr(21, Some(false)),
                mk_attr(22, None),
            ],
            deleted_itemfiles: vec![
                FsDeleteItemfile {
                    item: ItemId::Stored(30),
                    path: PathBuf::from("/if/30/a.txt"),
                    clears_user_itemfile_type: true,
                },
                FsDeleteItemfile {
                    item: ItemId::Stored(31),
                    path: PathBuf::from("/if/31/b.txt"),
                    clears_user_itemfile_type: false,
                },
            ],
            ..FsOutcome::default()
        };

        assert_eq!(
            itemfile_type_write_actions(&outcome),
            vec![
                del(1),
                del(10),
                add_gz(10),
                del(20),
                add_gz(20),
                del(21),
                del(30),
            ]
        );
    }
}
