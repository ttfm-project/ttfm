use crate::db::{Col, Store, TargetTable, Tbl};
use crate::edit::modify::{self, ResolvedNode};
use crate::edit::new_data::{
    self, NewData, Slot, Stored, UserType, WantedData,
};
use crate::edit::QueryType;
use crate::indexing::diff::in_scope;
use crate::indexing::indexer::{top_level, KnownChanges};
use crate::indexing::merge::{self, RemovedState, RemovedStates};
use crate::indexing::scan::ignore_rules::{IgnoreRules, Relocated};
use crate::itemdata::{DataBody, DataWrite, ItemfileType, Recode};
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
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::{self, Formatter};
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
    pub recode: Recode,
    pub(super) index_dir: PathBuf,
    pub is_itemfile_restore: bool,
    pub clears_user_itemfile_type: bool,
    pub needs_rebind: bool,
    pub replaced_notice: bool,
    pub rebind_target: Option<FileIdentity>,
    pub overwrites: bool,
}

impl FsMove {
    fn makes_new_file(&self) -> bool {
        self.crossed || self.recode != Recode::Keep
    }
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
    Data(DataWrite),
    Copy(PathBuf),
}

impl CreateSource {
    pub fn empty() -> Self {
        Self::Data(DataWrite {
            body: Vec::new().into(),
            recode: Recode::Keep,
            permissions_of: None,
        })
    }

    pub fn recoded(from: &Path, recode: Recode) -> Self {
        match recode {
            Recode::Keep => Self::Copy(from.to_path_buf()),
            recode => Self::Data(DataWrite::copy_of(from, recode)),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FsCreate {
    pub item: ItemId,
    pub source: CreateSource,
    pub to: PathBuf,
    pub slot: Option<i64>,
    pub members: Vec<(PathBuf, ItemId)>,
    pub carried: Vec<TypedTag>,
    pub user_type: UserType,
    pub(super) index_dir: PathBuf,
    pub overwrites: bool,
    pub is_decal: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsItemdata {
    pub item: ItemId,
    pub slot_file: PathBuf,
    pub to: PathBuf,
    pub itemfile_root: PathBuf,
    pub write: DataWrite,
    pub from_type: ItemfileType,
    pub to_type: ItemfileType,
    pub user_type: UserType,
    pub is_untag: bool,
}

impl FsItemdata {
    fn new(item: ItemId, slot: Slot, stored: Stored) -> Result<Self> {
        let Some(root) = crate::itemdata::itemfile_root_for_slot(&slot.file)
            .map(Path::to_path_buf)
        else {
            bail!("invalid itemfile slot path: {}", slot.file.display());
        };
        Ok(Self {
            item,
            to: slot.file.with_file_name(&stored.filename),
            itemfile_root: root,
            write: stored.write,
            from_type: slot.itemfile_type,
            to_type: stored.itemfile_type,
            user_type: stored.user_type,
            slot_file: slot.file,
            is_untag: false,
        })
    }
}

impl FsCreate {
    pub(super) fn source_file(&self) -> Option<&Path> {
        match &self.source {
            CreateSource::Copy(from) => Some(from),
            CreateSource::Data(write) => match &write.body {
                DataBody::File(from) => Some(from),
                DataBody::Bytes(_) => None,
            },
        }
    }

    pub(super) fn is_empty_file(&self) -> bool {
        self.source == CreateSource::empty()
    }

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
    pub user_type: UserType,
}

impl CreateRequest {
    pub fn itemfile(
        item: ItemId,
        stored: Stored,
        carried: Vec<TypedTag>,
    ) -> Self {
        Self {
            item,
            source: CreateSource::Data(stored.write),
            place: Place::Itemfile(stored.filename),
            members: vec![],
            carried,
            user_type: stored.user_type,
        }
    }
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
pub struct ItemdataEdit {
    pub item: ItemId,
    pub target: ItemdataTarget,
    pub wanted: WantedData,
    pub pending_attrs: Vec<FileAttr>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ItemdataTarget {
    Slot(Slot),
    /// An `item_kind:item` that gets its first file.
    New {
        filename: String,
        carried: Vec<TypedTag>,
    },
}

#[derive(Default)]
pub struct FsPlan {
    pub moves: Vec<FsMove>,
    pub creates: Vec<FsCreate>,
    pub attrs: Vec<FsAttr>,
    pub itemdatas: Vec<FsItemdata>,
    pub itemfile_conflicts: Vec<ItemdataEdit>,
    pub deletes: Vec<FsDelete>,
    pub houses: Vec<FsHouse>,
    pub delete_itemfiles: Vec<FsDeleteItemfile>,
    pub non_empty_dirs: Vec<NonEmptyDirPlan>,
    pub new_villas: Vec<PlannedVilla>,
    pub mkdirs: Vec<PathBuf>,
    pub issues: Vec<FsIssue>,
    pub outside_index: HashSet<PathBuf>,
    pub replaced_files: Vec<(ItemId, PathBuf)>,
    /// The files with user tags below each directory to move.
    pub(super) tagged_below: HashMap<PathBuf, Vec<PathBuf>>,
    /// The indexed directories among the parents of what the plan touches.
    pub(super) indexed_parents: HashSet<PathBuf>,
}

impl Overwritten {
    fn identity(&self) -> Option<FileIdentity> {
        self.old_file.map(|f| f.identity)
    }
}

impl FsPlan {
    pub fn merge(mut self, other: FsPlan) -> FsPlan {
        self.moves.extend(other.moves);
        self.creates.extend(other.creates);
        self.attrs.extend(other.attrs);
        self.itemdatas.extend(other.itemdatas);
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
        self.tagged_below.extend(other.tagged_below);
        self.indexed_parents.extend(other.indexed_parents);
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
    pub is_new_file: bool,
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
    pub user_type: UserType,
    pub cleared_itemdata: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overwritten {
    pub path: PathBuf,
    index_dir: PathBuf,
    old_file: Option<FileState>,
    is_decal: bool,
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
    pub overwritten: Vec<Overwritten>,
    pub inherited_items: HashSet<ItemId>,
    pub(super) deleted_states: HashMap<ItemId, FileState>,
}

impl FsOutcome {
    fn see_before_delete(&mut self, item: ItemId, path: &Path) {
        if let Some(state) = file_state(path) {
            self.deleted_states.insert(item, state);
        }
    }

    pub fn target_of(&self, item: &ItemId) -> Option<&PathBuf> {
        let moved = self.moved.iter().map(|m| (&m.item, &m.to));
        let created = self.created.iter().map(|c| (&c.item, &c.to));
        let itemfiles = self.attrs_set.iter().filter(|a| a.is_itemfile);
        let rewritten = itemfiles.map(|a| (&a.item, &a.path));
        moved
            .chain(created)
            .chain(rewritten)
            .find(|(i, _)| *i == item)
            .map(|(_, path)| path)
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
        self.count() == 0 && self.overwritten.is_empty()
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

pub(super) fn location_paths(item: &Item) -> Vec<PathBuf> {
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

pub(super) fn location_key(p: &Path) -> PathBuf {
    canonical_location(p).unwrap_or_else(|| p.to_path_buf())
}

/// Equal for two spellings of one entry of a case-insensitive file system.
pub(super) fn entry_id(p: &Path) -> Option<(String, FileIdentity)> {
    Some((p.to_string_lossy().to_lowercase(), actual_identity(p)?))
}

pub(super) fn can_overwrite(source: Option<&Path>, to: &Path) -> bool {
    let is_entry = to
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() || m.is_symlink());
    let is_same_file = |from: &Path| {
        actual_identity(from).is_some_and(|id| actual_identity(to) == Some(id))
    };
    is_entry
        && !to.is_dir()
        && source.is_none_or(|from| !from.is_dir() && !is_same_file(from))
}

/// The paths that this edit still reads or removes.
pub(super) fn source_keys<'a>(
    plan: &'a FsPlan,
    moves: &'a [FsMove],
) -> impl Iterator<Item = PathBuf> + 'a {
    let moved = moves.iter().map(|m| m.from.as_path());
    let copied = plan.creates.iter().filter_map(FsCreate::source_file);
    let housed = plan.houses.iter().map(|h| h.real_path.as_path());
    let deleted = plan.deletes.iter().map(|d| d.path.as_path());
    moved
        .chain(copied)
        .chain(housed)
        .chain(deleted)
        .flat_map(|p| std::iter::once(location_key(p)).chain(p.canonicalize()))
}

fn slash_key(p: &Path) -> String {
    p.to_slash_lossy().to_string()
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
    file_id: Option<crate::types::FileRef>,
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
    let inode = |fid: crate::types::FileRef| fid.as_u64_pair().1;
    if db.file_id.map(inode) != Some(inode(actual_fid)) {
        return true;
    }
    db.btime.is_some() && actual_btime.is_some() && db.btime != actual_btime
}

pub(super) type FileIdentity = (crate::types::FileRef, Option<i64>, bool);

fn actual_identity(path: &Path) -> Option<FileIdentity> {
    // 欠損・権限不可など取得不可の場合は呼び出し側が None として扱う
    let meta = std::fs::metadata(path).ok()?;
    let fid = crate::get_file_ref(path).ok()?;
    let btime = crate::util::SafeMetadata::new(&meta).btime();
    Some((fid, btime, meta.is_dir()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileState {
    identity: FileIdentity,
    size: i64,
    mtime: i64,
}

fn file_state(path: &Path) -> Option<FileState> {
    let meta = std::fs::metadata(path).ok()?;
    let meta = crate::util::SafeMetadata::new(&meta);
    Some(FileState {
        identity: actual_identity(path)?,
        size: meta.len(),
        mtime: meta.modified(),
    })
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
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, fid_str, btime, is_dir) = row?;
        let file_id = fid_str.map(|s| uuid::Uuid::parse_str(&s)).transpose()?;
        out.insert(
            id,
            FileRefRecord {
                file_id,
                btime,
                is_dir,
            },
        );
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

fn query_locations_below(
    store: &Store,
    dirs: &[PathBuf],
    only_tagged: bool,
) -> Result<Vec<(i64, PathBuf)>> {
    let locations = store.path_for_target(TargetTable::Locations);
    if dirs.is_empty() || !locations.exists() {
        return Ok(vec![]);
    }
    let mut query = Query::select();
    query
        .columns([Col::ItemId, Col::Path])
        .from_subquery(
            parquet_query(&locations.to_string_lossy()),
            Tbl::Locations,
        )
        .cond_where(in_scope(Col::Path, dirs));
    if only_tagged {
        let user_tags = store.path_for_target(TargetTable::UserTags);
        if !user_tags.exists() {
            return Ok(vec![]);
        }
        let tagged = merge::protected_ids(|| {
            parquet_query(&user_tags.to_string_lossy())
        });
        query.and_where(Expr::col(Col::ItemId).in_subquery(tagged));
    }
    let mut stmt =
        store.conn.prepare(&query.to_string(PostgresQueryBuilder))?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get(0)?, PathBuf::from(r.get::<_, String>(1)?)))
    })?;
    Ok(rows.collect::<duckdb::Result<_>>()?)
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
    let wanted = WantedData::of(nodes)?;
    let mut restore_to: Option<PathBuf> = None;
    let mut pending_attrs: Vec<FileAttr> = Vec::new();
    for n in nodes {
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
            EditStrategy::SetFileAttr => pending_attrs.push(file_attr_of(
                &n.tag_type,
                &label_of(n)?,
                registry,
            )?),
            _ => {}
        }
    }
    if restore_to.is_some() && !wanted.is_empty() {
        bail!("cannot combine 'path:' and 'itemdata:' / 'itemfile_type:'");
    }
    let slot = Slot::of(item, ip);
    if let Some(to) = restore_to {
        let recode = slot.recode_to(&to)?;
        let before = plan.moves.len();
        verify_move(
            plan,
            store,
            registered_villas,
            item.id,
            slot.file.clone(),
            to,
            true,
        )?;
        if let Some(m) = plan.moves.get_mut(before) {
            m.recode = recode;
            m.clears_user_itemfile_type = slot.has_user_type;
            rebind_keys.push(assess_move_rebind(store, m, db_rec)?);
        }
    }
    if let Some(to) = wanted.unreachable_from(slot.itemfile_type) {
        plan.issues.push(FsIssue::ItemdataUnsupported(
            item.id,
            format!(
                "cannot convert itemfile_type:{} to {to}",
                slot.itemfile_type
            ),
        ));
        return Ok(());
    }
    plan_itemdata(
        plan,
        store,
        ItemdataEdit {
            item: item.id,
            target: ItemdataTarget::Slot(slot),
            wanted,
            pending_attrs,
        },
    )
}

/// Plans one item, leaving it to the conflict resolution when several values
/// are given.
fn plan_itemdata(
    plan: &mut FsPlan,
    store: &Store,
    edit: ItemdataEdit,
) -> Result<()> {
    if edit.wanted.contents.len() > 1 || edit.wanted.types.len() > 1 {
        plan.itemfile_conflicts.push(edit);
        return Ok(());
    }
    let data = edit.wanted.contents.first().cloned();
    let itemfile_type = edit.wanted.types.first().copied();
    plan_chosen_itemdata(plan, store, edit, data, itemfile_type)
}

fn plan_rewrite(
    plan: &mut FsPlan,
    item: ItemId,
    slot: Slot,
    data: Option<NewData>,
    itemfile_type: Option<ItemfileType>,
) -> Result<()> {
    if data.is_none() {
        if itemfile_type.is_none_or(|t| t == slot.itemfile_type) {
            return Ok(());
        }
        // 展開破損やサイズ上限超過はディスク変更前（計画段階）で検出し、全体中断させる。
        crate::itemdata::read_itemdata(
            &slot.file,
            slot.itemfile_type == ItemfileType::Gztext,
            crate::itemdata::MAX_ITEMDATA_BYTES,
        )?;
    }
    let stored = new_data::store_over(&slot, data, itemfile_type)?;
    plan.itemdatas.push(FsItemdata::new(item, slot, stored)?);
    Ok(())
}

pub(super) fn plan_chosen_itemdata(
    plan: &mut FsPlan,
    store: &Store,
    conflict: ItemdataEdit,
    data: Option<NewData>,
    itemfile_type: Option<ItemfileType>,
) -> Result<()> {
    let item = conflict.item;
    let from = match conflict.target {
        ItemdataTarget::Slot(slot) => {
            let from = slot.file.clone();
            plan_rewrite(plan, item, slot, data, itemfile_type)?;
            from
        }
        ItemdataTarget::New { filename, carried } => {
            let stored = new_data::store_new(data, itemfile_type, &filename)?;
            plan_new_itemfile(plan, store, item, stored, carried)?
        }
    };
    plan.attrs
        .extend(conflict.pending_attrs.into_iter().map(|attr| FsAttr {
            item,
            from: from.clone(),
            attr,
            is_itemfile: true,
        }));
    Ok(())
}

fn plan_new_itemfile(
    plan: &mut FsPlan,
    store: &Store,
    item: ItemId,
    stored: Stored,
    carried: Vec<TypedTag>,
) -> Result<PathBuf> {
    let registered_villas = store.try_villa_paths()?;
    let reserved_max = plan
        .creates
        .iter()
        .filter_map(|c| c.slot)
        .chain(plan.houses.iter().map(|h| h.item.as_i64()))
        .max();
    let ids =
        next_itemfile_ids_after(store, &registered_villas, reserved_max, 1)?;
    let filename = stored.filename.clone();
    let req = CreateRequest::itemfile(item, stored, carried);
    place_in_itemfile(plan, store, &registered_villas, req, filename, ids[0])?;
    let created = plan.creates.last().context("no itemfile was planned")?;
    Ok(created.to.clone())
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
        user_type: req.user_type,
        index_dir,
        overwrites: false,
        is_decal: false,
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
        user_type: req.user_type,
        index_dir: slot_dir,
        overwrites: false,
        is_decal: false,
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
    let wanted = WantedData::of(nodes)?;
    if path_node.is_some() && !wanted.is_empty() {
        bail!("cannot combine 'path:' and 'itemdata:' / 'itemfile_type:'");
    }
    if !wanted.is_empty() {
        if item.item_kind != ItemKind::Item {
            plan.issues.push(FsIssue::ItemdataUnsupported(
                item.id,
                "cannot set 'itemdata:' on a definition item".to_string(),
            ));
            return Ok(());
        }
        if wanted.contents.is_empty() {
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
        let pending_attrs = nodes
            .iter()
            .filter(|n| n.strategy == EditStrategy::SetFileAttr)
            .map(|n| file_attr_of(&n.tag_type, &label_of(n)?, registry))
            .collect::<Result<_>>()?;
        let carried = modify::carried_tags(item, registry).cloned().collect();
        return plan_itemdata(
            plan,
            store,
            ItemdataEdit {
                item: item.id,
                target: ItemdataTarget::New { filename, carried },
                wanted,
                pending_attrs,
            },
        );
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
        source: CreateSource::empty(),
        place: Place::Path(to.clone()),
        members: vec![],
        carried: modify::carried_tags(item, registry).cloned().collect(),
        user_type: UserType::Unchanged,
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
                        Slot::of(&item, ip.clone()).has_user_type;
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
            let slot = Slot::of(&item, ip);
            let takes_all = itemdata_nodes.iter().any(|n| n.label.is_none());
            if !takes_all && slot.itemfile_type == ItemfileType::Binary {
                plan.issues.push(FsIssue::ItemdataUnsupported(
                    item.id,
                    "a binary itemfile has no text to match; \
                     use `untag itemdata:` to empty it"
                        .to_string(),
                ));
                continue;
            }
            let is_matched = takes_all || {
                let current = crate::itemdata::read_itemdata(
                    &slot.file,
                    slot.itemfile_type == ItemfileType::Gztext,
                    crate::itemdata::MAX_ITEMDATA_BYTES,
                )?;
                itemdata_nodes.iter().any(|n| {
                    n.label.as_ref().is_some_and(|l| current == l.as_str())
                })
            };
            if is_matched {
                let stored = new_data::emptied(&slot);
                plan.itemdatas.push(FsItemdata {
                    is_untag: true,
                    ..FsItemdata::new(item.id, slot, stored)?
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
        recode: Recode::Keep,
        index_dir,
        is_itemfile_restore,
        clears_user_itemfile_type: false,
        needs_rebind: false,
        replaced_notice: false,
        rebind_target: None,
        overwrites: false,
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
    for m in plan.moves.iter().filter(|m| m.makes_new_file()) {
        let size = std::fs::metadata(&m.from)?.len();
        add_total(&mut totals, existing_parent(&m.to), size);
    }
    for h in plan.houses.iter().filter(|h| h.crossed) {
        let size = std::fs::metadata(&h.real_path)?.len();
        add_total(&mut totals, existing_parent(&h.itemfile_path), size);
    }
    for c in &plan.creates {
        let size = match &c.source {
            CreateSource::Copy(from) => tree_size(from)?,
            CreateSource::Data(write) => write.body.size()?,
        };
        add_total(&mut totals, existing_parent(&c.to), size);
    }
    for d in &plan.itemdatas {
        add_total(&mut totals, &d.itemfile_root, d.write.body.size()?);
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
    crate::util::set_mtime(to, time).map_err(Into::into)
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

fn delete_source(from: &Path) -> Result<()> {
    match from.is_file() {
        true => std::fs::remove_file(from),
        false => std::fs::remove_dir_all(from),
    }
    .map_err(Into::into)
}

fn copy_and_delete(from: &Path, to: &Path) -> Result<()> {
    write_verified(from, to, Recode::Keep, || {
        copy_tree(from, to, CopiedMtime::Keep)
    })?;
    delete_source(from)
}

/// The source may be deleted after this. A copy that is incomplete or differs
/// is removed.
fn write_verified(
    from: &Path,
    to: &Path,
    recode: Recode,
    write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let existed = to.symlink_metadata().is_ok();
    write()
        .and_then(|()| ensure_copied(from, to, recode))
        .inspect_err(|_| {
            if !existed {
                let _ = delete_source(to);
            }
        })
}

fn ensure_copied(from: &Path, to: &Path, recode: Recode) -> Result<()> {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        let source = entry.path();
        let rest = source.strip_prefix(from)?;
        let copy = match rest.as_os_str().is_empty() {
            true => to.to_path_buf(),
            false => to.join(rest),
        };
        let is_root = source == from;
        let is_copied = if is_real_dir(source) || is_root && from.is_dir() {
            copy.is_dir()
        } else if entry.file_type().is_symlink() && !is_root {
            std::fs::read_link(source)? == std::fs::read_link(&copy)?
        } else {
            sync_file(&copy)?;
            DataWrite::copy_of(source, recode).is_written_to(&copy)?
        };
        if !is_copied {
            bail!("the copy at {copy:?} differs from {source:?}");
        }
    }
    Ok(())
}

fn ensure_vacant(to: &Path) -> Result<()> {
    if to.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        bail!("{to:?} already exists");
    }
    Ok(())
}

fn sync_file(path: &Path) -> Result<()> {
    use std::io::ErrorKind::{InvalidInput, Unsupported};

    let needs_write = cfg!(windows);
    if needs_write && std::fs::metadata(path)?.permissions().readonly() {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(needs_write)
        .open(path)?;
    match file.sync_all() {
        Err(e) if matches!(e.kind(), InvalidInput | Unsupported) => Ok(()),
        synced => synced.map_err(Into::into),
    }
}

/// `write` never sees the file to overwrite: it writes to a path in the same
/// directory, which then takes the place of `to` at once.
fn place(
    to: &Path,
    overwrites: bool,
    keeps_mode: bool,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    if !overwrites {
        ensure_vacant(to)?;
        return write(to);
    }
    let (Some(dir), Some(name)) = (to.parent(), to.file_name()) else {
        bail!("{to:?} does not name a file");
    };
    let staging = tempfile::Builder::new()
        .prefix(".tmp_overwrite_")
        .tempdir_in(dir)?;
    let staged = staging.path().join(name);
    write(&staged)?;
    sync_file(&staged)?;
    if let (true, Ok(old)) = (keeps_mode, std::fs::metadata(to)) {
        std::fs::set_permissions(&staged, access_mode(&old))?;
    }
    crate::util::rename_over(&staged, to).map_err(Into::into)
}

#[cfg(unix)]
fn access_mode(file: &std::fs::Metadata) -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::Permissions::from_mode(file.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn access_mode(file: &std::fs::Metadata) -> std::fs::Permissions {
    file.permissions()
}

fn set_attr(path: &Path, attr: &FileAttr) -> Result<()> {
    match attr {
        FileAttr::Mtime(ts) => {
            let ft = filetime::FileTime::from_unix_time(ts.0, 0);
            crate::util::set_mtime(path, ft)?;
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

fn query_items_by_files(
    store: &Store,
    files: &[FileIdentity],
) -> Result<HashMap<FileIdentity, i64>> {
    let path = store.path_for_target(TargetTable::FileReferences);
    if !path.exists() || files.is_empty() {
        return Ok(HashMap::new());
    }
    let file_ids = files.iter().map(|(file_id, ..)| {
        crate::types::Bitical::Uuid(*file_id)
            .to_simple_expr()
            .cast_as(crate::db::BiticalType::Uuid)
    });
    let sql = Query::select()
        .column(Col::ItemId)
        .from_subquery(
            parquet_query(&path.to_string_lossy()),
            Tbl::FileReferences,
        )
        .and_where(Expr::col(Col::FileId).is_in(file_ids))
        .order_by(Col::ItemId, sea_query::Order::Asc)
        .to_string(PostgresQueryBuilder);
    let mut stmt = store.conn.prepare(&sql)?;
    let ids: Vec<i64> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<duckdb::Result<_>>()?;
    let records = query_file_refs_by_items(store, &ids)?;
    let mut by_file_id: HashMap<_, Vec<(i64, &FileRefRecord)>> = HashMap::new();
    for id in ids {
        if let Some(record) = records.get(&id) {
            by_file_id
                .entry(record.file_id)
                .or_default()
                .push((id, record));
        }
    }
    Ok(files
        .iter()
        .filter_map(|file| {
            let mut same = by_file_id.get(&Some(file.0))?.iter();
            let (id, _) = same.find(|(_, r)| is_same_record(r, file))?;
            Some((*file, *id))
        })
        .collect())
}

fn is_same_record(db: &FileRefRecord, file: &FileIdentity) -> bool {
    let (file_id, btime, is_dir) = *file;
    db.is_dir == is_dir && !identity_mismatch(db, file_id, btime)
}

#[derive(Default)]
struct OverwrittenItems {
    rebound: BTreeMap<i64, PathBuf>,
    lost: Vec<ItemId>,
    states: HashMap<ItemId, FileState>,
    /// The items that a decal leaves in place.
    kept: HashSet<ItemId>,
}

fn overwritten_items(
    store: &Store,
    outcome: &FsOutcome,
) -> Result<OverwrittenItems> {
    let targets: Vec<(PathBuf, &Overwritten)> = outcome
        .overwritten
        .iter()
        .map(|o| (location_key(&o.path), o))
        .collect();
    let paths: HashSet<&PathBuf> = targets.iter().map(|(p, _)| p).collect();
    let keys: Vec<String> = paths.iter().map(|p| slash_key(p)).collect();
    let files: Vec<FileIdentity> =
        targets.iter().filter_map(|(_, o)| o.identity()).collect();
    let by_file = query_items_by_files(store, &files)?;
    let by_path = query_locations_by_paths(store, &keys)?;
    let moved: HashSet<i64> =
        outcome.moved.iter().map(|m| m.item.as_i64()).collect();

    let mut owned: Vec<(i64, &PathBuf, &Overwritten)> = Vec::new();
    for (path, o) in &targets {
        let file_owner = o.identity().and_then(|f| by_file.get(&f));
        let path_owner = by_path
            .get(&slash_key(path))
            .filter(|_| !o.is_decal || file_owner.is_none());
        let owners = file_owner.into_iter().chain(path_owner);
        owned.extend(
            owners
                .filter(|id| !moved.contains(id))
                .map(|id| (*id, path, *o)),
        );
    }

    let ids: Vec<i64> = crate::util::distinct(owned.iter().map(|(id, ..)| *id));
    let locations = query_locations_by_items(store, &ids)?;
    let records = query_file_refs_by_items(store, &ids)?;
    let has_file = |id: &i64, file: Option<FileIdentity>| {
        records
            .get(id)
            .zip(file)
            .is_some_and(|(r, f)| is_same_record(r, &f))
    };
    let survives = |id: &i64| {
        let locations = locations.get(id).into_iter().flatten();
        locations
            .filter(|p| !paths.contains(p))
            .any(|p| has_file(id, actual_identity(p)))
    };
    let mut lost: BTreeSet<i64> =
        ids.into_iter().filter(|id| !survives(id)).collect();
    let states = owned
        .iter()
        .filter_map(|(id, _, o)| Some((ItemId::Stored(*id), o.old_file?)))
        .collect();
    let kept: Vec<_> = owned
        .into_iter()
        .filter(|(id, _, o)| o.is_decal && lost.contains(id))
        .collect();
    for (id, ..) in &kept {
        lost.remove(id);
    }
    Ok(OverwrittenItems {
        kept: kept.iter().map(|(id, ..)| ItemId::Stored(*id)).collect(),
        rebound: kept
            .into_iter()
            .filter(|(id, _, o)| has_file(id, o.identity()))
            .map(|(id, path, _)| (id, path.clone()))
            .collect(),
        lost: lost.into_iter().map(ItemId::Stored).collect(),
        states,
    })
}

fn removed_states(
    store: &Store,
    states: &HashMap<ItemId, FileState>,
) -> Result<RemovedStates> {
    let ids: Vec<i64> = states.keys().map(|id| id.as_i64()).collect();
    let records = query_file_refs_by_items(store, &ids)?;
    Ok(states
        .iter()
        .map(|(item, state)| {
            let removed = RemovedState {
                size: state.size,
                mtime: state.mtime,
                is_indexed_file: records
                    .get(&item.as_i64())
                    .is_some_and(|r| is_same_record(r, &state.identity)),
            };
            (*item, removed)
        })
        .collect())
}

/// The files that a copied directory holds instead of the indexed ones. An
/// item that also has a location elsewhere keeps its file there.
fn copied_below(
    store: &Store,
    outcome: &FsOutcome,
) -> Result<BTreeMap<i64, PathBuf>> {
    let dirs: Vec<&Moved> = outcome
        .moved
        .iter()
        .filter(|m| m.is_new_file && is_real_dir(&m.to))
        .collect();
    let sources: Vec<PathBuf> = dirs.iter().map(|m| m.from.clone()).collect();
    let below = query_locations_below(store, &sources, false)?;
    let ids: Vec<i64> = below.iter().map(|(id, _)| *id).collect();
    let locations = query_locations_by_items(store, &ids)?;
    let has_left = |path: &PathBuf| sources.iter().any(|d| path.starts_with(d));
    Ok(below
        .into_iter()
        .filter(|(id, _)| locations[id].iter().all(has_left))
        .filter_map(|(id, path)| {
            let m = dirs.iter().find(|m| path.starts_with(&m.from))?;
            Some((id, m.to.join(path.strip_prefix(&m.from).ok()?)))
        })
        .filter(|(_, copy)| !copy.is_symlink())
        .collect())
}

fn rebind(
    store: &crate::db::Store,
    outcome: &FsOutcome,
    rebound: &BTreeMap<i64, PathBuf>,
) -> Result<()> {
    let mut seen = HashSet::new();
    let mut updates: Vec<(i64, crate::types::Bitical, Option<i64>)> =
        Vec::new();
    for m in outcome
        .moved
        .iter()
        .filter(|m| m.is_new_file || m.needs_rebind)
    {
        if !seen.insert(m.item.as_i64()) {
            continue;
        }
        let fid = match crate::get_file_ref(&m.to) {
            Ok(fid) => fid,
            Err(e) => {
                eprintln!(
                    "Warning: skipping rebind for {:?} ({e}); run \
                     `ttfm index`.",
                    m.to
                );
                continue;
            }
        };
        let btime = crate::util::file_btime(&m.to);
        if !m.is_new_file {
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
    let mut below = copied_below(store, outcome)?;
    below.retain(|id, _| !seen.contains(id));
    updates.extend(rebound.iter().chain(&below).filter_map(|(id, path)| {
        let (file_id, btime, _) = actual_identity(path)?;
        Some((*id, crate::types::Bitical::Uuid(file_id), btime))
    }));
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

/// Collects what `check_index_targets` needs from the database.
pub(super) fn prepare_index_check(
    store: &Store,
    registry: &TagRegistry,
    plan: &mut FsPlan,
) -> Result<()> {
    let undecided = plan.issues.iter().flat_map(|i| match i {
        FsIssue::MultipleLocations(_, _, moves) => moves.as_slice(),
        _ => &[],
    });
    let undecided = undecided
        .map(|m| m.from.as_path())
        .chain(plan.non_empty_dirs.iter().map(|d| d.dir_path.as_path()));
    let mut parents = Touched::planned(plan).parents();
    parents.extend(undecided.filter_map(Path::parent).map(Path::to_path_buf));
    let indexed = crate::indexing::indexer::Indexer::new(store, registry)
        .indexed_paths(&parents)?;

    let dirs: Vec<PathBuf> = plan
        .moves
        .iter()
        .map(|m| m.from.clone())
        .filter(|p| is_real_dir(p))
        .collect();
    let tagged = query_locations_below(store, &dirs, true)?;
    for dir in dirs {
        let below = tagged
            .iter()
            .filter_map(|(_, p)| Some(p.strip_prefix(&dir).ok()?.to_path_buf()))
            .collect();
        plan.tagged_below.insert(dir, below);
    }
    plan.indexed_parents = indexed;
    Ok(())
}

/// Fails while nothing has been changed yet if the index would not register
/// the files at their new places.
pub(super) fn check_index_targets(
    plan: &FsPlan,
    tagged: &HashSet<ItemId>,
) -> Result<()> {
    let (dirs, gone) = Touched::planned(plan).ranges(&plan.indexed_parents);
    let roots = top_level(dirs.into_iter().chain(gone).collect());
    let mut rules = IgnoreRules::new();
    let mut skips =
        |path: &Path, is_dir: bool, relocated: Option<Relocated>| {
            let root = roots.iter().find(|root| path.starts_with(root));
            root.is_some_and(|root| rules.skips(root, path, is_dir, relocated))
        };
    let mut left_out = Vec::new();
    for m in &plan.moves {
        let to = location_key(&m.to);
        let is_dir = is_real_dir(&m.from);
        let relocated = is_dir.then_some(Relocated {
            from: &m.from,
            to: &to,
        });
        if skips(&to, is_dir, relocated) {
            left_out.push(m.to.clone());
            continue;
        }
        for rest in plan.tagged_below.get(&m.from).into_iter().flatten() {
            let is_dir = is_real_dir(&m.from.join(rest));
            if skips(&to.join(rest), is_dir, relocated) {
                left_out.push(m.to.join(rest));
            }
        }
    }
    for c in plan.creates.iter().filter(|c| c.slot.is_none()) {
        let to = location_key(&c.to);
        let source = match &c.source {
            CreateSource::Copy(from) if is_real_dir(from) => Some(from),
            _ => None,
        };
        let relocated = source.map(|from| Relocated { from, to: &to });
        let files = std::iter::once((c.item, Path::new("")))
            .chain(c.members.iter().map(|(rest, id)| (*id, rest.as_path())));
        for (item, rest) in files {
            let is_target = rest.as_os_str().is_empty();
            if !is_target && !tagged.contains(&item) {
                continue;
            }
            let at = |dir: &Path| match is_target {
                true => dir.to_path_buf(),
                false => dir.join(rest),
            };
            let is_dir = source.is_some_and(|from| is_real_dir(&at(from)));
            if skips(&at(&to), is_dir, relocated) {
                left_out.push(at(&c.to));
            }
        }
    }
    if left_out.is_empty() {
        return Ok(());
    }
    bail!(
        "the index would leave out {} (check .gitignore); nothing was changed",
        crate::util::list_paths(&left_out)
    )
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

/// The places where the index has to follow an edit.
struct Touched<'a> {
    vacated: Vec<&'a Path>,
    index_dirs: Vec<&'a PathBuf>,
    attrs: Vec<PathBuf>,
}

impl<'a> Touched<'a> {
    fn planned(plan: &'a FsPlan) -> Self {
        let moves = plan.moves.iter();
        let attrs = plan.attrs.iter().filter(|a| !a.is_itemfile);
        Self::new(
            moves.map(|m| (&m.from, &m.index_dir, m.is_itemfile_restore)),
            &plan.creates,
            &plan.deletes,
            &plan.houses,
            attrs.map(|a| &a.from),
        )
    }

    fn done(outcome: &'a FsOutcome) -> Self {
        let moved = outcome.moved.iter();
        let attrs = outcome.attrs_set.iter().filter(|a| !a.is_itemfile);
        let mut touched = Self::new(
            moved.map(|m| (&m.from, &m.index_dir, m.is_itemfile_restore)),
            &outcome.created,
            &outcome.deleted,
            &outcome.housed,
            attrs.map(|a| &a.path),
        );
        let overwritten = outcome.overwritten.iter().map(|o| &o.index_dir);
        touched.index_dirs.extend(overwritten);
        touched
    }

    fn new(
        moves: impl Iterator<Item = (&'a PathBuf, &'a PathBuf, bool)>,
        creates: &'a [FsCreate],
        deletes: &'a [FsDelete],
        houses: &'a [FsHouse],
        attrs: impl Iterator<Item = &'a PathBuf>,
    ) -> Self {
        let mut vacated: Vec<&Path> = Vec::new();
        let mut index_dirs: Vec<&PathBuf> = Vec::new();
        for (from, index_dir, is_itemfile_restore) in moves {
            index_dirs.push(index_dir);
            if !is_itemfile_restore {
                vacated.push(from);
            }
        }
        let created = creates.iter().filter(|c| c.slot.is_none());
        index_dirs.extend(created.map(|c| &c.index_dir));
        let deleted = deletes.iter().filter(|d| !d.is_itemfile);
        vacated.extend(deleted.map(|d| d.path.as_path()));
        for h in houses {
            vacated.push(&h.real_path);
            vacated.extend(h.symlinks.iter().map(PathBuf::as_path));
        }
        let attrs = attrs
            .map(|p| canonical_location(p).unwrap_or_else(|| p.clone()))
            .collect();
        Self {
            vacated,
            index_dirs,
            attrs,
        }
    }

    fn parents(&self) -> Vec<PathBuf> {
        self.vacated
            .iter()
            .copied()
            .chain(self.attrs.iter().map(PathBuf::as_path))
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect()
    }

    /// The directories to scan, and the paths that are gone without an indexed
    /// parent. `indexed` holds the indexed ones among `parents`.
    fn ranges(
        self,
        indexed: &HashSet<PathBuf>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (parents, gone) = vacated_ranges(self.vacated, indexed);
        let attrs = self.attrs.into_iter().map(|p| attr_root(p, indexed));
        let mut dirs: Vec<PathBuf> = self
            .index_dirs
            .into_iter()
            .cloned()
            .chain(attrs)
            .chain(parents)
            .collect();
        dirs.sort();
        dirs.dedup();
        (dirs, gone)
    }
}

fn has_itemfile_activity(outcome: &FsOutcome) -> bool {
    !outcome.housed.is_empty()
        || outcome.moved.iter().any(|m| m.is_itemfile_restore)
        || outcome.created.iter().any(|c| c.slot.is_some())
        || outcome.attrs_set.iter().any(|a| a.is_itemfile)
        || outcome.deleted.iter().any(|d| d.is_itemfile)
}

fn remove_file_items(
    store: &Store,
    registry: &TagRegistry,
    ids: &[ItemId],
    states: &HashMap<ItemId, FileState>,
    record: impl FnOnce(
        &duckdb::Connection,
        &Store,
        &[ItemId],
        &RemovedStates,
    ) -> Result<usize>,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let affected_types: rustc_hash::FxHashSet<String> =
        crate::edit::write::collect_types_for_items(
            &store.conn,
            store,
            registry,
            ids,
        )?
        .into_iter()
        .collect();
    let states = removed_states(store, states)?;
    record(&store.conn, store, ids, &states)?;
    crate::edit::write::cascade_delete_file_tables(store, ids)?;
    if !affected_types.is_empty() {
        crate::edit::write::sync_tags_partitions(
            store,
            registry,
            &affected_types,
        )?;
    }
    Ok(())
}

fn apply_deleted_itemfiles(
    store: &Store,
    registry: &TagRegistry,
    outcome: &FsOutcome,
) -> Result<()> {
    let ids: Vec<ItemId> =
        outcome.deleted_itemfiles.iter().map(|d| d.item).collect();
    remove_file_items(
        store,
        registry,
        &ids,
        &outcome.deleted_states,
        merge::record_removed_files_unconditional,
    )
}

fn user_type_actions(
    item: ItemId,
    user_type: UserType,
) -> Vec<crate::edit::write::WriteAction> {
    use crate::edit::write::{DeleteTarget, TagOp, WriteAction};

    let clear = WriteAction::Delete {
        item,
        kind: ItemKind::File,
        tags: vec![DeleteTarget::Type(TagType::Base(SType::ItemfileType))],
    };
    match user_type {
        UserType::Unchanged => vec![],
        UserType::Clear => vec![clear],
        UserType::Set(to) => vec![
            clear,
            WriteAction::Add {
                item,
                kind: ItemKind::File,
                tags: vec![TagOp::Append(TypedTag::new(
                    SType::ItemfileType,
                    to.as_str(),
                ))],
            },
        ],
    }
}

fn itemfile_type_write_actions(
    outcome: &FsOutcome,
) -> Vec<crate::edit::write::WriteAction> {
    let moved = outcome
        .moved
        .iter()
        .filter(|m| m.clears_user_itemfile_type)
        .map(|m| (m.item, UserType::Clear));
    let created = outcome
        .created
        .iter()
        .filter_map(|c| Some((ItemId::Stored(c.slot?), c.user_type)));
    let rewritten = outcome.attrs_set.iter().map(|a| (a.item, a.user_type));
    let deleted = outcome
        .deleted_itemfiles
        .iter()
        .filter(|d| d.clears_user_itemfile_type)
        .map(|d| (d.item, UserType::Clear));
    moved
        .chain(created)
        .chain(rewritten)
        .chain(deleted)
        .flat_map(|(item, user_type)| user_type_actions(item, user_type))
        .collect()
}

fn reindex(
    store: &crate::db::Store,
    registry: &TagRegistry,
    outcome: &FsOutcome,
) -> Result<OverwrittenItems> {
    if outcome.is_empty() {
        return Ok(OverwrittenItems::default());
    }
    // user_tags の itemfile_type 更新を再 index の直前に実行し、
    // triage_itemfiles が常に最新の user 由来の itemfile_type を参照できるようにする。
    // 部分失敗後の abort() でも未変更アイテムのメタデータを壊さないよう、
    // 実際にディスク操作が成功した outcome ベースで WriteAction を組む。
    let type_actions = itemfile_type_write_actions(outcome);
    if !type_actions.is_empty() {
        crate::edit::write::write(store, registry, type_actions, None)?;
    }
    let overwritten = overwritten_items(store, outcome)?;
    rebind(store, outcome, &overwritten.rebound)?;
    remove_file_items(
        store,
        registry,
        &overwritten.lost,
        &overwritten.states,
        merge::record_removed_files,
    )?;
    apply_deleted_itemfiles(store, registry, outcome)?;
    let touched = Touched::done(outcome);
    let known = KnownChanges {
        created: new_file_paths(outcome),
        removed: removed_states(store, &outcome.deleted_states)?,
    };
    let indexer = crate::indexing::indexer::Indexer::new(store, registry)
        .after_edit(known);
    let indexed = indexer.indexed_paths(&touched.parents())?;
    let (dirs, gone) = touched.ranges(&indexed);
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
    Ok(overwritten)
}

fn abort(
    store: &crate::db::Store,
    registry: &TagRegistry,
    outcome: FsOutcome,
    failed: &Path,
    cause: anyhow::Error,
) -> Result<FsOutcome> {
    reindex(store, registry, &outcome)?;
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
        .chain(
            outcome
                .overwritten
                .iter()
                .map(|o| format!("{:?} (overwritten)", o.path)),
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
    place(&c.to, c.overwrites, true, |at| match &c.source {
        CreateSource::Data(write) => write.create(at),
        CreateSource::Copy(from) => copy_tree(from, at, CopiedMtime::Now),
    })
}

fn write_moved(m: &FsMove, at: &Path) -> Result<()> {
    write_verified(&m.from, at, m.recode, || {
        if m.recode == Recode::Keep {
            return copy_tree(&m.from, at, CopiedMtime::Keep);
        }
        let mtime = std::fs::metadata(&m.from)?;
        let mtime = filetime::FileTime::from_last_modification_time(&mtime);
        DataWrite::copy_of(&m.from, m.recode).create(at)?;
        crate::util::set_mtime(at, mtime).map_err(Into::into)
    })
}

fn move_path(m: &FsMove, overwritten: &mut Vec<Overwritten>) -> Result<()> {
    let source = actual_identity(&m.from);
    let old_file = file_state(&m.to);
    if m.makes_new_file() {
        place(&m.to, m.overwrites, false, |at| write_moved(m, at))?;
        if m.overwrites && actual_identity(&m.from) != source {
            bail!("{:?} and {:?} are the same file", m.from, m.to);
        }
    } else {
        if m.overwrites {
            crate::util::rename_over(&m.from, &m.to)?;
        } else {
            ensure_vacant(&m.to)?;
            std::fs::rename(&m.from, &m.to)?;
        }
    }
    if m.overwrites {
        overwritten.push(Overwritten {
            path: m.to.clone(),
            index_dir: m.index_dir.clone(),
            old_file,
            is_decal: false,
        });
    }
    if m.makes_new_file() {
        delete_source(&m.from)?;
    }
    Ok(())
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
        move_path(m, &mut outcome.overwritten)
            .map_err(|e| (m.from.clone(), e))?;
        if m.is_itemfile_restore {
            crate::itemfile::remove_empty_itemfile_slot(&m.from);
        }
        outcome.moved.push(Moved {
            item: m.item,
            from: m.from.clone(),
            to: m.to.clone(),
            is_new_file: m.makes_new_file(),
            index_dir: m.index_dir.clone(),
            is_itemfile_restore: m.is_itemfile_restore,
            clears_user_itemfile_type: m.clears_user_itemfile_type,
            needs_rebind: m.needs_rebind,
            rebind_target: m.rebind_target,
        });
    }
    for c in &plan.creates {
        let old_file = file_state(&c.to);
        if let Err(e) = create_one(c) {
            crate::itemfile::remove_empty_itemfile_slot(&c.to);
            return Err((c.to.clone(), e));
        }
        if c.overwrites {
            outcome.overwritten.push(Overwritten {
                path: c.to.clone(),
                index_dir: c.index_dir.clone(),
                old_file,
                is_decal: c.is_decal,
            });
        }
        outcome.created.push(c.clone());
    }
    for d in &plan.itemdatas {
        d.write
            .replace(&d.itemfile_root, &d.slot_file, &d.to)
            .map_err(|e| (d.slot_file.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: d.item,
            path: d.to.clone(),
            is_itemfile: true,
            user_type: d.user_type,
            cleared_itemdata: d.is_untag,
        });
    }
    for a in &plan.attrs {
        let path = outcome.target_of(&a.item).unwrap_or(&a.from).clone();
        set_attr(&path, &a.attr).map_err(|e| (path.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: a.item,
            path,
            is_itemfile: a.is_itemfile,
            user_type: UserType::Unchanged,
            cleared_itemdata: false,
        });
    }
    for h in &plan.houses {
        house_one(h, outcome)?;
    }
    for d in &plan.deletes {
        outcome.see_before_delete(d.item, &d.path);
        delete_path(&d.path).map_err(|e| (d.path.clone(), e))?;
        if d.is_itemfile {
            crate::itemfile::remove_empty_itemfile_slot(&d.path);
        }
        outcome.deleted.push(d.clone());
    }
    for d in &plan.delete_itemfiles {
        outcome.see_before_delete(d.item, &d.path);
        std::fs::remove_file(&d.path)
            .map_err(|e| (d.path.clone(), e.into()))?;
        crate::itemfile::remove_empty_itemfile_slot(&d.path);
        outcome.deleted_itemfiles.push(d.clone());
    }
    Ok(())
}

fn created_paths(created: &[FsCreate]) -> Vec<(ItemId, String)> {
    created
        .iter()
        .filter(|c| c.slot.is_none())
        .flat_map(FsCreate::entries)
        .filter_map(|(item, path)| {
            Some((item, slash_key(&canonical_location(&path)?)))
        })
        .collect()
}

/// The created files that did not overwrite the file of a kept item.
fn new_file_paths(outcome: &FsOutcome) -> Vec<String> {
    let kept: HashSet<String> = outcome
        .overwritten
        .iter()
        .filter(|o| o.is_decal)
        .map(|o| slash_key(&location_key(&o.path)))
        .collect();
    created_paths(&outcome.created)
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| !kept.contains(path))
        .collect()
}

fn created_ids(
    store: &Store,
    created: &[FsCreate],
) -> Result<HashMap<ItemId, ItemId>> {
    let keys = created_paths(created);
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
        return abort(store, registry, outcome, &failed, cause);
    }
    let OverwrittenItems { kept, .. } = reindex(store, registry, &outcome)?;
    outcome.new_ids = created_ids(store, &outcome.created)?;
    let new_ids: HashSet<ItemId> = outcome.new_ids.values().copied().collect();
    outcome.inherited_items = &kept & &new_ids;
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
            source: None,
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
            source: None,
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
        assert_eq!(plan.creates[0].source, CreateSource::empty());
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
            let path = base.join(n);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, n).unwrap();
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
            user_type: UserType::Unchanged,
            index_dir,
            overwrites: false,
            is_decal: false,
        }
    }

    #[test]
    fn apply_creates_indexes_and_reports_ids() {
        let (store, reg, _dir, base) = indexed_store(&["a.txt"]);
        let (x, y) = (ItemId::Stored(0), ItemId::new_volatile());
        let creates = vec![
            create(
                x,
                CreateSource::Data(DataWrite {
                    body: b"body".to_vec().into(),
                    recode: Recode::Keep,
                    permissions_of: None,
                }),
                base.join("x.md"),
            ),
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

    fn id_at(store: &Store, path: &Path) -> Option<i64> {
        let key = path.to_slash_lossy().to_string();
        let found = query_locations_by_paths(store, &[key.clone()]).unwrap();
        found.get(&key).copied()
    }

    fn tagged_id_at(store: &Store, reg: &TagRegistry, path: &Path) -> i64 {
        let id = id_at(store, path).unwrap();
        let add = crate::edit::write::WriteAction::Add {
            item: ItemId::Stored(id),
            kind: ItemKind::File,
            tags: vec![crate::edit::write::TagOp::Append(TypedTag::new(
                "project", "A",
            ))],
        };
        crate::edit::write::write(store, reg, vec![add], None).unwrap();
        id
    }

    fn removed_ids(store: &Store) -> Vec<i64> {
        let path = store.path_for_target(TargetTable::RemovedFiles);
        let sql = Query::select()
            .column(Col::ItemId)
            .from_subquery(
                parquet_query(&path.to_string_lossy()),
                Tbl::RemovedFiles,
            )
            .to_string(PostgresQueryBuilder);
        let mut stmt = store.conn.prepare(&sql).unwrap();
        let ids = stmt.query_map([], |r| r.get(0)).unwrap();
        ids.collect::<duckdb::Result<_>>().unwrap()
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Way {
        Rename,
        Cross,
        Recode,
        Note,
        New,
        DecalNew,
        DecalCopy,
    }

    impl Way {
        const ALL: [Self; 7] = [
            Self::Rename,
            Self::Cross,
            Self::Recode,
            Self::Note,
            Self::New,
            Self::DecalNew,
            Self::DecalCopy,
        ];

        fn is_move(self) -> bool {
            matches!(self, Self::Rename | Self::Cross | Self::Recode)
        }

        fn is_decal(self) -> bool {
            matches!(self, Self::DecalNew | Self::DecalCopy)
        }

        fn plan(self, store: &Store, from: &Path, to: &Path) -> FsPlan {
            let index_dir = to.parent().unwrap().to_path_buf();
            if self.is_move() {
                return FsPlan {
                    moves: vec![FsMove {
                        item: ItemId::Stored(id_at(store, from).unwrap()),
                        from: from.to_path_buf(),
                        to: to.to_path_buf(),
                        crossed: self == Self::Cross,
                        recode: match self {
                            Self::Recode => Recode::Compress,
                            _ => Recode::Keep,
                        },
                        index_dir,
                        ..a_move()
                    }],
                    ..FsPlan::default()
                };
            }
            let item = match self {
                Self::Note => ItemId::Stored(0),
                _ => ItemId::new_volatile(),
            };
            let source = match self {
                Self::DecalCopy => CreateSource::Copy(from.to_path_buf()),
                _ => CreateSource::empty(),
            };
            FsPlan {
                creates: vec![FsCreate {
                    is_decal: self.is_decal(),
                    ..create(item, source, to.to_path_buf())
                }],
                ..FsPlan::default()
            }
        }

        fn overwriting(self, store: &Store, from: &Path, to: &Path) -> FsPlan {
            let mut plan = self.plan(store, from, to);
            plan.moves.iter_mut().for_each(|m| m.overwrites = true);
            plan.creates.iter_mut().for_each(|c| c.overwrites = true);
            plan
        }
    }

    #[test]
    fn overwriting_replaces_the_file_and_only_a_decal_keeps_its_item() {
        for way in Way::ALL {
            let (store, reg, _dir, base) =
                indexed_store(&["1.txt", "2.txt", "tagged.txt", "bare.txt"]);
            let p = |name: &str| base.join(name);
            let from = id_at(&store, &p("1.txt")).unwrap();
            let tagged = tagged_id_at(&store, &reg, &p("tagged.txt"));
            let bare = id_at(&store, &p("bare.txt")).unwrap();
            let old = actual_identity(&p("tagged.txt"));
            let mut read_only =
                std::fs::metadata(p("bare.txt")).unwrap().permissions();
            read_only.set_readonly(true);
            std::fs::set_permissions(p("bare.txt"), read_only).unwrap();

            let first = way.overwriting(&store, &p("1.txt"), &p("tagged.txt"));
            let mut second =
                way.overwriting(&store, &p("2.txt"), &p("bare.txt"));
            second.creates.iter_mut().for_each(|c| {
                c.item = ItemId::new_volatile();
            });
            let outcome = apply(&store, &reg, first.merge(second)).unwrap();

            let body = std::fs::read(p("tagged.txt")).unwrap();
            match way {
                Way::Rename | Way::Cross | Way::DecalCopy => {
                    assert_eq!(body, b"1.txt", "{way:?}")
                }
                Way::Recode => {
                    assert!(body.starts_with(&[0x1f, 0x8b]), "{way:?}")
                }
                Way::Note | Way::New | Way::DecalNew => {
                    assert!(body.is_empty(), "{way:?}")
                }
            }
            assert_ne!(actual_identity(&p("tagged.txt")), old, "{way:?}");
            assert_eq!(p("1.txt").exists(), !way.is_move(), "{way:?}");
            assert_eq!(std::fs::read_dir(&base).unwrap().count(), {
                if way.is_move() {
                    2
                } else {
                    4
                }
            });
            assert_eq!(
                outcome
                    .overwritten
                    .iter()
                    .map(|o| &o.path)
                    .collect::<Vec<_>>(),
                [&p("tagged.txt"), &p("bare.txt")],
                "{way:?}"
            );

            let now = id_at(&store, &p("tagged.txt")).unwrap();
            assert_eq!(now == tagged, way.is_decal(), "{way:?}");
            assert_eq!(now == from, way.is_move(), "{way:?}");
            let (removed, inherited) = match way.is_decal() {
                true => (vec![], vec![tagged, bare]),
                false => (vec![tagged], vec![]),
            };
            assert_eq!(removed_ids(&store), removed, "{way:?}");
            let inherited: HashSet<ItemId> =
                inherited.into_iter().map(ItemId::Stored).collect();
            assert_eq!(outcome.inherited_items, inherited, "{way:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_another_file_can_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let p = |name: &str| dir.path().join(name);
        std::fs::create_dir(p("dir")).unwrap();
        std::fs::write(p("a"), "a").unwrap();
        std::fs::write(p("b"), "b").unwrap();
        std::fs::hard_link(p("a"), p("hard")).unwrap();
        std::os::unix::fs::symlink(p("a"), p("soft")).unwrap();
        std::os::unix::fs::symlink(p("dir"), p("soft_dir")).unwrap();
        std::os::unix::fs::symlink(p("gone"), p("dangling")).unwrap();
        let _socket =
            std::os::unix::net::UnixListener::bind(p("socket")).unwrap();
        for (from, to, expected) in [
            (Some("a"), "b", true),
            (None, "b", true),
            (Some("a"), "dangling", true),
            (Some("a"), "dir", false),
            (Some("a"), "soft_dir", false),
            (Some("dir"), "b", false),
            (Some("a"), "socket", false),
            (Some("a"), "hard", false),
            (Some("soft"), "a", false),
        ] {
            let from = from.map(p);
            let can = can_overwrite(from.as_deref(), &p(to));
            assert_eq!(can, expected, "{from:?} {to}");
        }
    }

    #[test]
    fn a_file_that_appeared_at_the_target_is_not_replaced() {
        let (store, reg, _dir, base) = indexed_store(&["from.txt", "to.txt"]);
        let (from, to) = (base.join("from.txt"), base.join("to.txt"));
        for way in Way::ALL {
            assert!(apply(&store, &reg, way.plan(&store, &from, &to)).is_err());
            assert_eq!(read(from.clone()), "from.txt", "{way:?}");
            assert_eq!(read(to.clone()), "to.txt", "{way:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_created_file_keeps_the_permissions_of_the_file_it_overwrites() {
        use std::os::unix::fs::PermissionsExt as _;
        let (store, reg, _dir, base) = indexed_store(&["from.txt", "to.txt"]);
        let (from, to) = (base.join("from.txt"), base.join("to.txt"));
        for (way, mode) in [
            (Way::DecalCopy, 0o600),
            (Way::New, 0o200),
            (Way::DecalNew, 0o4700),
        ] {
            let old = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&to, old).unwrap();
            apply(&store, &reg, way.overwriting(&store, &from, &to)).unwrap();
            let now = std::fs::metadata(&to).unwrap().permissions().mode();
            assert_eq!(now & 0o7777, mode & 0o777, "{way:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_overwrite_loses_no_file() {
        let (store, reg, dir, base) = indexed_store(&["from.gz", "to.txt"]);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&base, &alias).unwrap();
        let (from, to) = (base.join("from.gz"), base.join("to.txt"));

        let mut broken = Way::Recode.overwriting(&store, &from, &to);
        broken.moves[0].recode = Recode::Expand;
        let mut itself = Way::Cross.overwriting(&store, &to, &to);
        itself.moves[0].from = alias.join("to.txt");
        for plan in [broken, itself] {
            assert!(apply(&store, &reg, plan).is_err());
            assert_eq!(read(from.clone()), "from.gz");
            assert_eq!(read(to.clone()), "to.txt");
            assert_eq!(std::fs::read_dir(&base).unwrap().count(), 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_decal_follows_the_files_changed_since_the_last_index() {
        let rename = |base: &Path, from: &str, to: &str| {
            std::fs::rename(base.join(from), base.join(to)).unwrap()
        };
        let save = |base: &Path, name: &str| {
            let written = base.with_file_name("written");
            std::fs::write(&written, "saved").unwrap();
            std::fs::rename(written, base.join(name)).unwrap();
        };
        type Change<'a> = &'a dyn Fn(&Path);
        let cases: [(bool, Change, &str, &str); 6] = [
            (
                false,
                &|b| {
                    rename(b, "to.txt", "old.txt");
                    save(b, "to.txt");
                },
                "to.txt",
                "old.txt",
            ),
            (false, &|b| save(b, "to.txt"), "to.txt", "to.txt"),
            (
                false,
                &|b| rename(b, "to.txt", "new.txt"),
                "new.txt",
                "new.txt",
            ),
            (
                false,
                &|b| {
                    rename(b, "to.txt", "swap");
                    rename(b, "other.txt", "to.txt");
                    rename(b, "swap", "other.txt");
                },
                "other.txt",
                "other.txt",
            ),
            (true, &|b| save(b, "link.txt"), "to.txt", "to.txt"),
            (true, &|b| save(b, "to.txt"), "to.txt", "link.txt"),
        ];
        for (i, (is_linked, change, target, holder)) in
            cases.into_iter().enumerate()
        {
            let (store, reg, _dir, base) =
                indexed_store(&["from.txt", "to.txt", "other.txt"]);
            if is_linked {
                std::fs::hard_link(base.join("to.txt"), base.join("link.txt"))
                    .unwrap();
                crate::indexing::indexer::Indexer::new(&store, &reg)
                    .run(&[&base], None, false)
                    .unwrap();
            }
            let id = tagged_id_at(&store, &reg, &base.join("to.txt"));
            change(&base);
            let (from, to) = (base.join("from.txt"), base.join(target));
            let plan = Way::DecalCopy.overwriting(&store, &from, &to);
            let outcome = apply(&store, &reg, plan).unwrap();
            assert_eq!(read(to), "from.txt", "{i}");
            assert_eq!(id_at(&store, &base.join(holder)), Some(id), "{i}");
            assert!(removed_ids(&store).is_empty(), "{i}");
            assert_eq!(
                outcome.inherited_items.contains(&ItemId::Stored(id)),
                holder == target,
                "{i}"
            );
        }
    }

    #[test]
    fn a_decal_at_a_vacated_path_makes_a_new_item() {
        let (store, reg, _dir, base) = indexed_store(&["from.txt", "to.txt"]);
        let (from, to) = (base.join("from.txt"), base.join("to.txt"));
        let id = tagged_id_at(&store, &reg, &to);
        std::fs::remove_file(&to).unwrap();
        let plan = Way::DecalCopy.plan(&store, &from, &to);
        let outcome = apply(&store, &reg, plan).unwrap();
        assert!(id_at(&store, &to).is_some_and(|new| new != id));
        assert_eq!(removed_ids(&store), [id]);
        assert!(outcome.inherited_items.is_empty());
    }

    #[test]
    fn the_items_below_a_directory_follow_it_to_another_device() {
        let (store, reg, _dir, base) =
            indexed_store(&["d/sub/x.txt", "d/shared.txt"]);
        let shared = base.join("shared.txt");
        std::fs::hard_link(base.join("d/shared.txt"), &shared).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            base.join("d/sub/x.txt"),
            base.join("d/sub/z_link"),
        )
        .unwrap();
        crate::indexing::indexer::Indexer::new(&store, &reg)
            .run(&[&base], None, false)
            .unwrap();
        let below = tagged_id_at(&store, &reg, &base.join("d/sub/x.txt"));
        let kept = tagged_id_at(&store, &reg, &shared);
        let plan = Way::Cross.plan(&store, &base.join("d"), &base.join("to"));
        apply(&store, &reg, plan).unwrap();
        assert_eq!(id_at(&store, &base.join("to/sub/x.txt")), Some(below));
        assert_eq!(id_at(&store, &shared), Some(kept));
        assert!(removed_ids(&store).is_empty());
    }

    #[test]
    fn a_copy_that_differs_is_removed_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("a.txt"), "text").unwrap();
        DataWrite::copy_of(&at("a.txt"), Recode::Compress)
            .create(&at("a.gz"))
            .unwrap();
        std::fs::create_dir_all(at("d/sub")).unwrap();
        std::fs::write(at("d/sub/x.txt"), "x").unwrap();
        #[cfg(unix)]
        for (target, link) in [("sub/x.txt", "d/link"), ("d", "dir_link")] {
            std::os::unix::fs::symlink(target, at(link)).unwrap();
        }

        let to = at("to");
        let write = |from: &str, recode: Recode| match recode {
            Recode::Keep => copy_tree(&at(from), &to, CopiedMtime::Keep),
            _ => DataWrite::copy_of(&at(from), recode).create(&to),
        };
        fn spoil(file: PathBuf) -> std::io::Result<()> {
            std::fs::write(file, "txet")
        }
        type Damage = fn(&Path) -> std::io::Result<()>;
        let spoil_file: Damage = |to| spoil(to.to_path_buf());
        let spoil_below: Damage = |to| spoil(to.join("sub/x.txt"));
        let mut cases: Vec<(&str, Recode, Damage)> = vec![
            ("a.txt", Recode::Keep, spoil_file),
            ("a.txt", Recode::Compress, spoil_file),
            ("a.gz", Recode::Expand, spoil_file),
            ("d", Recode::Keep, spoil_below),
            ("d", Recode::Keep, |to| {
                std::fs::remove_file(to.join("sub/x.txt"))
            }),
        ];
        #[cfg(unix)]
        cases.extend::<[(&str, Recode, Damage); 2]>([
            ("d", Recode::Keep, |to| {
                std::fs::remove_file(to.join("link"))?;
                std::os::unix::fs::symlink("elsewhere", to.join("link"))
            }),
            ("dir_link", Recode::Keep, spoil_below),
        ]);
        for (i, (from, recode, damage)) in cases.into_iter().enumerate() {
            write_verified(&at(from), &to, recode, || write(from, recode))
                .unwrap_or_else(|e| panic!("{i}: {e}"));
            delete_source(&to).unwrap();
            for fails_itself in [false, true] {
                let copied = write_verified(&at(from), &to, recode, || {
                    write(from, recode)?;
                    damage(&to)?;
                    match fails_itself {
                        true => bail!("no space left"),
                        false => Ok(()),
                    }
                });
                assert!(copied.is_err(), "{i} {fails_itself}");
                assert!(to.symlink_metadata().is_err(), "{i} {fails_itself}");
                assert!(at(from).exists(), "{i}");
            }
        }

        std::fs::write(&to, "of another program").unwrap();
        let recode = Recode::Compress;
        write_verified(&at("a.txt"), &to, recode, || write("a.txt", recode))
            .unwrap_err();
        assert_eq!(read(to), "of another program");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_path_with_the_old_file_keeps_an_item_alive() {
        for survives in [true, false] {
            let (store, reg, dir, base) =
                indexed_store(&["from.txt", "to.txt"]);
            let to = base.join("to.txt");
            let elsewhere = dir.path().canonicalize().unwrap().join("other");
            std::fs::create_dir(&elsewhere).unwrap();
            let link = elsewhere.join("link.txt");
            match survives {
                true => std::fs::hard_link(&to, &link).unwrap(),
                false => std::os::unix::fs::symlink(&to, &link).unwrap(),
            }
            crate::indexing::indexer::Indexer::new(&store, &reg)
                .run(&[&elsewhere], None, false)
                .unwrap();
            let id = tagged_id_at(&store, &reg, &to);
            assert_eq!(id_at(&store, &link), Some(id));

            let from = base.join("from.txt");
            let plan = Way::Rename.overwriting(&store, &from, &to);
            apply(&store, &reg, plan).unwrap();
            assert_eq!(removed_ids(&store).is_empty(), survives);
            assert_eq!(id_at(&store, &link) == Some(id), survives);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_overwrite_is_reflected_even_if_the_source_cannot_be_deleted() {
        use std::os::unix::fs::PermissionsExt as _;
        let (store, reg, _dir, base) =
            indexed_store(&["locked/from.txt", "to.txt"]);
        let (from, to) = (base.join("locked/from.txt"), base.join("to.txt"));
        let source = id_at(&store, &from).unwrap();
        let id = tagged_id_at(&store, &reg, &to);
        let allow = |mode: u32| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(base.join("locked"), mode).unwrap()
        };
        let plan = Way::Cross.overwriting(&store, &from, &to);
        allow(0o555);
        let failed = apply(&store, &reg, plan).err().unwrap().to_string();
        allow(0o755);
        assert!(failed.contains("(overwritten)"), "{failed}");
        assert_eq!((read(from.clone()), read(to.clone())), {
            let body = String::from("locked/from.txt");
            (body.clone(), body)
        });
        assert_eq!(removed_ids(&store), [id]);
        assert_eq!(id_at(&store, &from), Some(source));
        assert!(id_at(&store, &to).is_some_and(|now| now != source));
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
            ..create(ItemId::new_volatile(), CreateSource::empty(), to)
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
            source: None,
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
            source: None,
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
            source: None,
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
                recode: Recode::Keep,
                index_dir: dir.path().join("sub"),
                is_itemfile_restore: false,
                clears_user_itemfile_type: false,
                needs_rebind: false,
                replaced_notice: false,
                rebind_target: None,
                overwrites: false,
            }],
            mkdirs: vec![dir.path().join("sub")],
            ..FsPlan::default()
        };

        let store = open_test_store(&dir.path().join("home/db"), &reg);
        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.count(), 1);
        assert!(outcome.moved[0].is_new_file);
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
                user_type: UserType::Unchanged,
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
            recode: Recode::Keep,
            index_dir: PathBuf::from(index_dir),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        }
    }

    fn moved(m: &FsMove) -> Moved {
        Moved {
            item: m.item.clone(),
            from: m.from.clone(),
            to: m.to.clone(),
            is_new_file: m.crossed,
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
        let (dirs, gone) =
            Touched::done(&outcome).ranges(&indexed(&["/r", "/s"]));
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
        let (dirs, gone) = Touched::done(&outcome).ranges(&indexed(&["/s"]));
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
                user_type: UserType::Unchanged,
                cleared_itemdata: false,
            }],
            ..FsOutcome::default()
        };
        let (dirs, gone) = Touched::done(&outcome).ranges(&HashSet::new());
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
        let (dirs, gone) = Touched::done(&outcome).ranges(&indexed(&["/r"]));
        assert_eq!(dirs, vec![PathBuf::from("/r")]);
        assert_eq!(gone, vec![PathBuf::from("/top")]);
    }

    #[test]
    fn a_plan_and_its_outcome_touch_the_same_places() {
        let house = FsHouse {
            item: ItemId::Stored(2),
            real_path: PathBuf::from("/h/a.txt"),
            symlinks: vec![PathBuf::from("/links/a.txt")],
            itemfile_path: PathBuf::from("/if/2/a.txt"),
            crossed: false,
            candidate_names: vec![],
            resolved_name: None,
        };
        let restored = FsMove {
            is_itemfile_restore: true,
            ..planned_move("/if/3/b.txt", "/t/b.txt", "/t")
        };
        let moves = vec![planned_move("/r/a.txt", "/s/a.txt", "/s"), restored];
        let deletes = vec![FsDelete {
            item: ItemId::Stored(4),
            path: PathBuf::from("/top"),
            is_itemfile: false,
        }];
        let outcome = FsOutcome {
            moved: moves.iter().map(moved).collect(),
            housed: vec![house.clone()],
            deleted: deletes.clone(),
            ..FsOutcome::default()
        };
        let plan = FsPlan {
            moves,
            houses: vec![house],
            deletes,
            ..FsPlan::default()
        };

        let indexed = indexed(&["/r", "/h", "/links"]);
        let expected = (
            ["/h", "/links", "/r", "/s", "/t"]
                .map(PathBuf::from)
                .to_vec(),
            vec![PathBuf::from("/top")],
        );
        assert_eq!(Touched::planned(&plan).ranges(&indexed), expected);
        assert_eq!(Touched::done(&outcome).ranges(&indexed), expected);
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
                        source: None,
                    }],
                ),
                (
                    located_item(11, &[&f2]),
                    vec![ResolvedNode {
                        tag_type: TagType::Base(SType::ItemId),
                        label: Some(Label::other(Bitical::Integer(10))),
                        strategy: EditStrategy::RemoveOnly,
                        source: None,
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
            source: None,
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
            source: None,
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
            file_id: Some(f1),
            btime: Some(500),
            is_dir: false,
        };
        assert!(!identity_mismatch(&db, f1_diff_dev, Some(500)));
        assert!(identity_mismatch(&db, f2, Some(500)));
        let unidentified = FileRefRecord {
            file_id: None,
            ..db.clone()
        };
        assert!(identity_mismatch(&unidentified, f1, Some(500)));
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
        use UserType::{Clear, Set, Unchanged};

        let del = |id: i64| WriteAction::Delete {
            item: ItemId::Stored(id),
            kind: ItemKind::File,
            tags: vec![DeleteTarget::Type(TagType::Base(SType::ItemfileType))],
        };
        let add_type = |id: i64, to: &str| WriteAction::Add {
            item: ItemId::Stored(id),
            kind: ItemKind::File,
            tags: vec![TagOp::Append(TypedTag::new(SType::ItemfileType, to))],
        };
        let mk_move = |id: i64, clears: bool| Moved {
            item: ItemId::Stored(id),
            from: PathBuf::from("/from"),
            to: PathBuf::from("/to"),
            is_new_file: false,
            index_dir: PathBuf::from("/to"),
            is_itemfile_restore: clears,
            clears_user_itemfile_type: clears,
            needs_rebind: false,
            rebind_target: None,
        };
        let mk_create = |slot: i64, user_type: UserType| FsCreate {
            item: ItemId::new_volatile(),
            source: CreateSource::empty(),
            to: PathBuf::from("/if/s/a.txt"),
            slot: Some(slot),
            members: vec![],
            carried: vec![],
            user_type,
            index_dir: PathBuf::from("/if/s"),
            overwrites: false,
            is_decal: false,
        };
        let mk_attr = |id: i64, user_type: UserType| AttrSet {
            item: ItemId::Stored(id),
            path: PathBuf::from("/if/a"),
            is_itemfile: true,
            user_type,
            cleared_itemdata: false,
        };

        let outcome = FsOutcome {
            moved: vec![mk_move(1, true), mk_move(2, false)],
            created: vec![
                mk_create(10, Set(ItemfileType::Gztext)),
                mk_create(11, Unchanged),
            ],
            attrs_set: vec![
                mk_attr(20, Set(ItemfileType::Binary)),
                mk_attr(21, Clear),
                mk_attr(22, Unchanged),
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
                add_type(10, "gztext"),
                del(20),
                add_type(20, "binary"),
                del(21),
                del(30),
            ]
        );
    }
}
