use crate::db::{Col, Store, TargetTable, Tbl};
use crate::edit::modify::ResolvedNode;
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
use crate::types::{ItemId, Label, PathComponents, SType, TagType};
use crate::util::parquet_query;
use anyhow::{anyhow, bail, Context, Result};
use path_slash::PathExt as _;
use sea_query::{Expr, PostgresQueryBuilder, Query};
use std::collections::{HashMap, HashSet};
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

pub fn is_fs_strategy(s: EditStrategy) -> bool {
    matches!(s, EditStrategy::Relocate | EditStrategy::SetFileAttr)
}

pub fn is_fs_node(n: &ResolvedNode, query_type: QueryType) -> bool {
    if is_fs_strategy(n.strategy) {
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

#[derive(Default)]
pub struct FsPlan {
    pub moves: Vec<FsMove>,
    pub attrs: Vec<FsAttr>,
    pub deletes: Vec<FsDelete>,
    pub houses: Vec<FsHouse>,
    pub delete_itemfiles: Vec<FsDeleteItemfile>,
    pub non_empty_dirs: Vec<NonEmptyDirPlan>,
    pub new_villas: Vec<PlannedVilla>,
    pub mkdirs: Vec<PathBuf>,
    pub issues: Vec<FsIssue>,
    pub outside_index: HashSet<PathBuf>,
}

impl FsPlan {
    pub fn merge(mut self, other: FsPlan) -> FsPlan {
        self.moves.extend(other.moves);
        self.attrs.extend(other.attrs);
        self.deletes.extend(other.deletes);
        self.houses.extend(other.houses);
        self.delete_itemfiles.extend(other.delete_itemfiles);
        self.non_empty_dirs.extend(other.non_empty_dirs);
        self.new_villas.extend(other.new_villas);
        self.mkdirs.extend(other.mkdirs);
        self.issues.extend(other.issues);
        self.outside_index.extend(other.outside_index);
        self
    }

    pub fn warn_unsupported(
        &mut self,
        sink: &mut dyn WarningSink,
    ) -> HashSet<ItemId> {
        let mut skipped = HashSet::new();
        self.issues.retain(|i| {
            let FsIssue::CreateUnsupported(item) = i else {
                return true;
            };
            sink.warn(Warning(format!("{i} (not performed)")));
            skipped.insert(*item);
            false
        });
        skipped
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
    pub to: PathBuf,
    pub crossed: bool,
    index_dir: PathBuf,
    pub is_itemfile_restore: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrSet {
    pub item: ItemId,
    pub path: PathBuf,
    pub is_itemfile: bool,
}

#[derive(Default, Debug)]
pub struct FsOutcome {
    pub moved: Vec<Moved>,
    pub attrs_set: Vec<AttrSet>,
    pub deleted: Vec<FsDelete>,
    pub housed: Vec<FsHouse>,
    pub deleted_itemfiles: Vec<FsDeleteItemfile>,
}

impl FsOutcome {
    pub fn target_of(&self, item: &ItemId) -> Option<&PathBuf> {
        self.moved.iter().find(|m| &m.item == item).map(|m| &m.to)
    }

    pub fn count(&self) -> usize {
        self.moved.len()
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
    SourceMissing(ItemId, PathBuf),
    ChainedMove(ItemId, PathBuf),
    TargetInsideSource(ItemId, PathBuf, PathBuf),
    TargetNotWritable(ItemId, PathBuf),
    MultipleLocations(ItemId, Vec<PathBuf>, Vec<FsMove>),
    NoLocation(ItemId),
    CreateUnsupported(ItemId),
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
            Self::CreateUnsupported(i) => {
                write!(f, "{i}: creating a file is not implemented yet")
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

fn is_non_symlink(p: &Path) -> bool {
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

fn classify_paths_for_housing(
    plan: &mut FsPlan,
    item: ItemId,
    targets: &[PathBuf],
) -> Result<Option<(Option<PathBuf>, Vec<PathBuf>, Vec<String>)>> {
    let mut real_path: Option<PathBuf> = None;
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
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if !candidate_names.iter().any(|s| s == name) {
                candidate_names.push(name.to_string());
            }
        }
        if real_path.is_none() {
            real_path = Some(p.clone());
        } else {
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

struct DiskEntry {
    path: PathBuf,
    is_real_dir: bool,
}

fn collect_dir_disk_entries(dir_path: &Path) -> Result<Vec<DiskEntry>> {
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
    if query_type == QueryType::Untag {
        return plan_untags(store, inputs);
    }
    let registered_villas = store.try_villa_paths()?;
    let mut plan = FsPlan::default();
    for (item, nodes) in inputs {
        if nodes.is_empty() {
            continue;
        }
        check_location_tag(&types_of(&nodes), registry)?;
        if let Some(ip) = itemfile_path(&item) {
            plan_itemfile_tag(
                &mut plan,
                store,
                registry,
                &item,
                &nodes,
                ip,
                &registered_villas,
            )?;
            continue;
        }
        plan_regular_tag(
            &mut plan,
            store,
            registry,
            &item,
            &nodes,
            &registered_villas,
        )?;
    }
    classify_targets(&mut plan);
    check_free_space(&mut plan)?;
    Ok(plan)
}

fn plan_itemfile_tag(
    plan: &mut FsPlan,
    store: &Store,
    registry: &TagRegistry,
    item: &Item,
    nodes: &[ResolvedNode],
    ip: PathBuf,
    registered_villas: &[PathBuf],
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
            EditStrategy::SetFileAttr => plan.attrs.push(FsAttr {
                item: item.id,
                from: ip.clone(),
                attr: file_attr_of(&n.tag_type, &label_of(n)?, registry)?,
                is_itemfile: true,
            }),
            _ => {}
        }
    }
    if let Some(to) = restore_to {
        verify_move(plan, store, registered_villas, item.id, ip, to, true)?;
    }
    Ok(())
}

fn plan_regular_tag(
    plan: &mut FsPlan,
    store: &Store,
    registry: &TagRegistry,
    item: &Item,
    nodes: &[ResolvedNode],
    registered_villas: &[PathBuf],
) -> Result<()> {
    let paths = location_paths(item);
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
            let checked = checked_move(
                &mut plan.issues,
                store,
                registered_villas,
                item.id,
                from.clone(),
                parts.join(),
                false,
            )?;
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
        [] if writes_path(nodes) => {
            plan.issues.push(FsIssue::CreateUnsupported(item.id));
            return Ok(());
        }
        [] => {
            plan.issues.push(FsIssue::NoLocation(item.id));
            return Ok(());
        }
        [from, ..] => from.clone(),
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
    verify_move(
        plan,
        store,
        registered_villas,
        item.id,
        from,
        parts.join(),
        false,
    )
}

fn plan_untags(
    store: &Store,
    inputs: Vec<(Item, Vec<ResolvedNode>)>,
) -> Result<FsPlan> {
    let registered_villas = store.try_villa_paths()?;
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
            plan_untag_item_id(&mut plan, store, &item, &registered_villas)?;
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
                    plan.delete_itemfiles.push(FsDeleteItemfile {
                        item: item.id,
                        path: ip,
                    });
                }
                continue;
            }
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
        let real_remains = paths
            .iter()
            .filter(|p| !targets.contains(p))
            .any(|p| is_non_symlink(p));
        if real_remains {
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
) -> Result<()> {
    if let Some(ip) = itemfile_path(item) {
        let db_hash = store.db_created_hash()?;
        if detect_absent_villa(&ip, registered_villas, &db_hash).is_some() {
            plan.issues.push(FsIssue::VillaAbsent(item.id, ip));
            return Ok(());
        }
        return plan_delete(plan, item.id, ip, true);
    }
    for p in location_paths(item) {
        if check_deletable(plan, item.id, &p)?.is_none() {
            continue;
        }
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
    if is_managed_excluded_path(
        &to,
        &store.db_dir,
        &store.itemfile_dir(),
        registered_villas,
        &store.villa_dir_name(),
    ) {
        bail!("cannot move file into TTFM managed directory: {:?}", to);
    }
    if !is_itemfile_restore
        && from.is_dir()
        && contains_managed_dir(
            &from,
            &store.db_dir,
            &store.itemfile_dir(),
            registered_villas,
        )
    {
        bail!(
            "cannot move directory containing TTFM managed directory: {:?}",
            from
        );
    }
    let parent = to.parent().unwrap_or(Path::new(""));
    if parent.exists() && !writable(parent) {
        issues.push(FsIssue::TargetNotWritable(item, to));
        return Ok(None);
    }
    let crossed = device_of(&from)? != device_of(existing_parent(parent))?;
    let index_dir = canonical_index_dir(&to)?;
    Ok(Some(FsMove {
        item,
        from,
        to,
        crossed,
        index_dir,
        is_itemfile_restore,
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

fn bytes_per_target_dir(plan: &FsPlan) -> Result<Vec<(PathBuf, u64)>> {
    let mut totals: Vec<(PathBuf, u64)> = vec![];
    for m in &plan.moves {
        if !m.crossed {
            continue;
        }
        let dir = existing_parent(&m.to).to_path_buf();
        let size = std::fs::metadata(&m.from)?.len();
        match totals.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, n)) => *n += size,
            None => totals.push((dir, size)),
        }
    }
    for h in &plan.houses {
        if !h.crossed {
            continue;
        }
        let dir = existing_parent(&h.itemfile_path).to_path_buf();
        let size = std::fs::metadata(&h.real_path)?.len();
        match totals.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, n)) => *n += size,
            None => totals.push((dir, size)),
        }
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

fn copy_and_delete(from: &Path, to: &Path) -> Result<()> {
    if from.is_file() {
        let meta = std::fs::metadata(from)?;
        std::fs::copy(from, to)?;
        filetime::set_file_mtime(
            to,
            filetime::FileTime::from_last_modification_time(&meta),
        )?;
        std::fs::remove_file(from)?;
        return Ok(());
    }
    std::fs::create_dir_all(to)?;
    for entry in walkdir::WalkDir::new(from).min_depth(1) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(from)?;
        let target = to.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else {
            let meta = std::fs::metadata(entry.path())?;
            std::fs::copy(entry.path(), &target)?;
            filetime::set_file_mtime(
                &target,
                filetime::FileTime::from_last_modification_time(&meta),
            )?;
        }
    }
    std::fs::remove_dir_all(from)?;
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

pub(crate) fn update_column(
    store: &crate::db::Store,
    target: crate::db::TargetTable,
    col: crate::db::Col,
    bitical_type: crate::types::BiticalType,
    updates: &[(i64, crate::types::Bitical)],
) -> Result<()> {
    use crate::db::Tbl;
    use crate::util::{ExecuteSql, IdenExt, ParquetExt, SelectExt};
    use sea_query::{Asterisk, Order, Query};

    let path = store.path_for_target(target);
    let tmp = Tbl::Target;
    crate::util::parquet_query(&path.to_string_lossy())
        .create_table_as(&store.conn, tmp)?;
    crate::edit::sql::column_case_update(tmp, col, bitical_type, updates)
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
    let updates: Vec<(i64, crate::types::Bitical)> = outcome
        .moved
        .iter()
        .filter(|m| m.crossed)
        .map(|m| {
            Ok((
                m.item.as_i64(),
                crate::types::Bitical::Uuid(crate::get_file_ref(&m.to)?),
            ))
        })
        .collect::<Result<_>>()?;
    if updates.is_empty() {
        return Ok(());
    }
    update_column(
        store,
        crate::db::TargetTable::FileReferences,
        crate::db::Col::FileId,
        crate::types::BiticalType::Uuid,
        &updates,
    )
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
        .map(|m| (m.index_dir.as_path(), existing_parent(&m.index_dir)))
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

fn vacated<'a>(plan: &'a FsPlan, outcome: &'a FsOutcome) -> Vec<&'a Path> {
    plan.moves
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
        .chain(attr_roots)
        .chain(parents)
        .collect();
    dirs.sort();
    dirs.dedup();
    (dirs, gone)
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
            to: m.to.clone(),
            crossed: m.crossed,
            index_dir: m.index_dir.clone(),
            is_itemfile_restore: m.is_itemfile_restore,
        });
    }
    for a in &plan.attrs {
        let path = outcome.target_of(&a.item).unwrap_or(&a.from).clone();
        set_attr(&path, &a.attr).map_err(|e| (path.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: a.item,
            path,
            is_itemfile: a.is_itemfile,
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
        }
    }

    fn moved(m: &FsMove) -> Moved {
        Moved {
            item: m.item.clone(),
            to: m.to.clone(),
            crossed: m.crossed,
            index_dir: m.index_dir.clone(),
            is_itemfile_restore: m.is_itemfile_restore,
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
}
