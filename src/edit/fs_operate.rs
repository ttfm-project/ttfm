use crate::edit::modify::ResolvedNode;
use crate::edit::QueryType;
use crate::indexing::indexer::top_level;
use crate::response::Item;
use crate::tag::{EditStrategy, FileAttr, TagRegistry};
use crate::types::{ItemId, Label, PathComponents, SType, TagType};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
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
}

pub struct FsAttr {
    pub item: ItemId,
    pub from: PathBuf,
    pub attr: FileAttr,
}

#[derive(Clone, Debug)]
pub struct FsDelete {
    pub item: ItemId,
    pub path: PathBuf,
}

#[derive(Default)]
pub struct FsPlan {
    pub moves: Vec<FsMove>,
    pub attrs: Vec<FsAttr>,
    pub deletes: Vec<FsDelete>,
    pub mkdirs: Vec<PathBuf>,
    pub issues: Vec<FsIssue>,
    pub outside_index: HashSet<PathBuf>,
}

impl FsPlan {
    pub fn warn_unsupported(
        &mut self,
        sink: &mut dyn crate::query::error::WarningSink,
    ) -> bool {
        let mut skipped = false;
        self.issues.retain(|i| {
            let unsupported = matches!(i, FsIssue::CreateUnsupported(_));
            if unsupported {
                sink.warn(crate::query::error::Warning(format!(
                    "{i} (not performed)"
                )));
                skipped = true;
            }
            !unsupported
        });
        skipped
    }
}

#[derive(Debug)]
pub struct Moved {
    pub item: ItemId,
    pub to: PathBuf,
    pub crossed: bool,
    index_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrSet {
    pub item: ItemId,
    pub path: PathBuf,
}

#[derive(Default, Debug)]
pub struct FsOutcome {
    pub moved: Vec<Moved>,
    pub attrs_set: Vec<AttrSet>,
    pub deleted: Vec<FsDelete>,
}

impl FsOutcome {
    pub fn target_of(&self, item: &ItemId) -> Option<&PathBuf> {
        self.moved.iter().find(|m| &m.item == item).map(|m| &m.to)
    }

    pub fn count(&self) -> usize {
        self.moved.len() + self.attrs_set.len() + self.deleted.len()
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

fn existing_parent(p: &Path) -> &Path {
    let mut cur = p;
    while !cur.exists() {
        match cur.parent() {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    cur
}

fn device_of(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(std::fs::metadata(path)?.dev())
    }
    #[cfg(not(unix))]
    {
        match file_id::get_file_id(path)? {
            file_id::FileId::Inode { device_id, .. } => Ok(device_id),
            file_id::FileId::LowRes {
                volume_serial_number,
                ..
            } => Ok(volume_serial_number as u64),
            file_id::FileId::HighRes {
                volume_serial_number,
                ..
            } => Ok(volume_serial_number),
        }
    }
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir())
        .unwrap_or(false)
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

fn plan_delete(plan: &mut FsPlan, item: ItemId, path: PathBuf) -> Result<()> {
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            plan.issues.push(FsIssue::SourceMissing(item, path));
            return Ok(());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("cannot inspect {path:?}"))
        }
        Ok(_) => {}
    }
    let parent = path.parent().unwrap_or(Path::new("")).to_path_buf();
    if !writable(&parent) {
        plan.issues.push(FsIssue::TargetNotWritable(item, parent));
        return Ok(());
    }
    plan.deletes.push(FsDelete { item, path });
    Ok(())
}

fn check_deleted_dirs_empty(plan: &mut FsPlan) -> Result<()> {
    let targets: HashSet<&PathBuf> =
        plan.deletes.iter().map(|d| &d.path).collect();
    let mut issues = Vec::new();
    for d in plan.deletes.iter().filter(|d| is_real_dir(&d.path)) {
        let entries = std::fs::read_dir(&d.path)
            .with_context(|| format!("cannot read {:?}", d.path))?;
        for entry in entries {
            if !targets.contains(&entry?.path()) {
                issues.push(FsIssue::DirectoryNotEmpty(
                    d.item.clone(),
                    d.path.clone(),
                ));
                break;
            }
        }
    }
    plan.issues.extend(issues);
    Ok(())
}

pub fn plan_fs(
    registry: &TagRegistry,
    inputs: Vec<(Item, Vec<ResolvedNode>)>,
    query_type: QueryType,
) -> Result<FsPlan> {
    if query_type == QueryType::Untag {
        return plan_deletes(inputs);
    }
    let mut plan = FsPlan::default();
    for (item, nodes) in inputs {
        if nodes.is_empty() {
            continue;
        }
        check_location_tag(&types_of(&nodes), registry)?;
        let paths = location_paths(&item);
        if paths.len() > 1 && writes_path(&nodes) {
            let mut candidate_moves = Vec::new();
            for from in &paths {
                let mut parts = PathComponents::decompose(from);
                for n in &nodes {
                    if n.strategy == EditStrategy::Relocate {
                        let comps = path_components(&n.tag_type, registry);
                        let label = label_of(n)?;
                        apply_node(&mut parts, comps, &label.as_str());
                    }
                }
                let checked = checked_move(
                    &mut plan.issues,
                    item.id.clone(),
                    from.clone(),
                    parts.join(),
                )?;
                candidate_moves.extend(checked);
            }
            plan.issues.push(FsIssue::MultipleLocations(
                item.id.clone(),
                paths,
                candidate_moves,
            ));
            continue;
        }
        let from = match paths.as_slice() {
            [] if writes_path(&nodes) => {
                plan.issues
                    .push(FsIssue::CreateUnsupported(item.id.clone()));
                continue;
            }
            [] => {
                plan.issues.push(FsIssue::NoLocation(item.id.clone()));
                continue;
            }
            [from, ..] => from.clone(),
        };
        let mut parts = PathComponents::decompose(&from);
        for n in &nodes {
            match n.strategy {
                EditStrategy::Relocate => {
                    let comps = path_components(&n.tag_type, registry);
                    let label = label_of(n)?;
                    apply_node(&mut parts, comps, &label.as_str());
                }
                EditStrategy::SetFileAttr => plan.attrs.push(FsAttr {
                    item: item.id.clone(),
                    from: from.clone(),
                    attr: file_attr_of(&n.tag_type, &label_of(n)?, registry)?,
                }),
                _ => {}
            }
        }
        verify(&mut plan, item.id.clone(), from, parts.join())?;
    }
    classify_targets(&mut plan);
    check_free_space(&mut plan)?;
    Ok(plan)
}

fn plan_deletes(inputs: Vec<(Item, Vec<ResolvedNode>)>) -> Result<FsPlan> {
    let mut plan = FsPlan::default();
    for (item, nodes) in inputs {
        for path in delete_targets(&item, &nodes) {
            plan_delete(&mut plan, item.id.clone(), path)?;
        }
    }
    plan.deletes.sort_by(|a, b| b.path.cmp(&a.path));
    check_deleted_dirs_empty(&mut plan)?;
    Ok(plan)
}

fn checked_move(
    issues: &mut Vec<FsIssue>,
    item: ItemId,
    from: PathBuf,
    to: PathBuf,
) -> Result<Option<FsMove>> {
    if !from.exists() {
        issues.push(FsIssue::SourceMissing(item, from));
        return Ok(None);
    }
    if to == from {
        return Ok(None);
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
    }))
}

fn verify(
    plan: &mut FsPlan,
    item: ItemId,
    from: PathBuf,
    to: PathBuf,
) -> Result<()> {
    let Some(m) = checked_move(&mut plan.issues, item, from, to)? else {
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

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".ttfm-write-probe-{}", std::process::id()));
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    std::fs::remove_file(&probe).ok();
    ok
}

fn bytes_per_target_dir(moves: &[FsMove]) -> Result<Vec<(PathBuf, u64)>> {
    let mut totals: Vec<(PathBuf, u64)> = vec![];
    for m in moves {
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
    Ok(totals)
}

fn check_free_space(plan: &mut FsPlan) -> Result<()> {
    for (dir, needed) in bytes_per_target_dir(&plan.moves)? {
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
        .map(|m| m.from.as_path())
        .chain(outcome.deleted.iter().map(|d| d.path.as_path()))
        .collect()
}

fn attr_paths(outcome: &FsOutcome) -> Vec<PathBuf> {
    outcome
        .attrs_set
        .iter()
        .map(|a| canonical_location(&a.path).unwrap_or_else(|| a.path.clone()))
        .collect()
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
    let parents: Vec<PathBuf> = top_level(vacated(plan, outcome))
        .into_iter()
        .map(Path::to_path_buf)
        .chain(attr_paths(outcome))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    let indexer = crate::indexing::indexer::Indexer::new(store, registry);
    let indexed = indexer.indexed_paths(&parents)?;
    let (dirs, gone) = reindex_ranges(plan, outcome, &indexed);
    indexer.run_with_gone(&dirs, &gone, None, false)?;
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
                .deleted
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

fn perform(
    plan: &FsPlan,
    outcome: &mut FsOutcome,
) -> std::result::Result<(), (PathBuf, anyhow::Error)> {
    for m in &plan.moves {
        move_path(m).map_err(|e| (m.from.clone(), e))?;
        outcome.moved.push(Moved {
            item: m.item.clone(),
            to: m.to.clone(),
            crossed: m.crossed,
            index_dir: m.index_dir.clone(),
        });
    }
    for a in &plan.attrs {
        let path = outcome.target_of(&a.item).unwrap_or(&a.from).clone();
        set_attr(&path, &a.attr).map_err(|e| (path.clone(), e))?;
        outcome.attrs_set.push(AttrSet {
            item: a.item.clone(),
            path,
        });
    }
    for d in &plan.deletes {
        delete_path(&d.path).map_err(|e| (d.path.clone(), e))?;
        outcome.deleted.push(d.clone());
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

    fn untag_path(label: Option<&Path>) -> Vec<ResolvedNode> {
        vec![ResolvedNode {
            tag_type: TagType::Base(SType::Path),
            label: label.map(|p| Label::from(p.to_string_lossy().as_ref())),
            strategy: EditStrategy::Relocate,
        }]
    }

    fn delete_paths(plan: &FsPlan) -> Vec<PathBuf> {
        plan.deletes.iter().map(|d| d.path.clone()).collect()
    }

    #[test]
    fn test_plan_fs_untag_path_deletes_every_location_or_the_labelled_one() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (a, b) = (base.join("a.txt"), base.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let item = located_item(1, &[&a, &b]);

        let all = plan_fs(
            &reg,
            vec![(item.clone(), untag_path(None))],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(delete_paths(&all), vec![b.clone(), a.clone()]);
        assert!(all.issues.is_empty());

        let one = plan_fs(
            &reg,
            vec![(item.clone(), untag_path(Some(&b)))],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(delete_paths(&one), vec![b]);

        let other = base.join("other.txt");
        let none = plan_fs(
            &reg,
            vec![(item, untag_path(Some(&other)))],
            QueryType::Untag,
        )
        .unwrap();
        assert!(delete_paths(&none).is_empty() && none.issues.is_empty());
    }

    #[test]
    fn test_plan_fs_untag_path_deletes_a_path_listed_twice_once() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (a, b) = (base.join("a.txt"), base.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let nodes: Vec<ResolvedNode> = [untag_path(None), untag_path(Some(&b))]
            .into_iter()
            .flatten()
            .collect();
        let plan = plan_fs(
            &reg,
            vec![(located_item(1, &[&a, &b]), nodes)],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(delete_paths(&plan), vec![b, a]);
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
    fn test_plan_fs_untag_path_rejects_a_directory_left_non_empty() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("d");
        let (c, x) = (d.join("c.txt"), d.join("x.txt"));
        std::fs::create_dir(&d).unwrap();
        std::fs::write(&c, "c").unwrap();
        std::fs::write(&x, "x").unwrap();
        let input = |items: Vec<Item>| {
            items
                .into_iter()
                .map(|i| (i, untag_path(None)))
                .collect::<Vec<_>>()
        };

        let partial = plan_fs(
            &reg,
            input(vec![located_item(1, &[&d]), located_item(2, &[&c])]),
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(
            partial.issues,
            vec![FsIssue::DirectoryNotEmpty(ItemId::Stored(1), d.clone())]
        );

        let whole = plan_fs(
            &reg,
            input(vec![
                located_item(1, &[&d]),
                located_item(2, &[&c]),
                located_item(3, &[&x]),
            ]),
            QueryType::Untag,
        )
        .unwrap();
        assert!(whole.issues.is_empty());
        assert_eq!(delete_paths(&whole), vec![x, c, d]);
    }

    #[test]
    fn test_plan_fs_untag_path_reports_a_missing_source() {
        let reg = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone.txt");
        let plan = plan_fs(
            &reg,
            vec![(located_item(1, &[&gone]), untag_path(None))],
            QueryType::Untag,
        )
        .unwrap();
        assert_eq!(
            plan.issues,
            vec![FsIssue::SourceMissing(ItemId::Stored(1), gone)]
        );
        assert!(plan.deletes.is_empty());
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

        let plan = plan_fs(&reg, vec![(item, nodes)], QueryType::Tag).unwrap();
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, p);
        assert_eq!(plan.moves[0].to, dir.path().join("b.txt"));
        assert!(plan.issues.is_empty());

        let store = open_test_store(dir.path(), &reg);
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
            }],
            attrs: vec![],
            deletes: vec![],
            mkdirs: vec![dir.path().join("sub")],
            issues: vec![],
            outside_index: HashSet::new(),
        };

        let store = open_test_store(dir.path(), &reg);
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
            moves: vec![],
            attrs: vec![FsAttr {
                item: ItemId::Stored(1),
                from: p.clone(),
                attr: FileAttr::Mtime(crate::types::FileTimestamp(1577836800)),
            }],
            deletes: vec![],
            mkdirs: vec![],
            issues: vec![],
            outside_index: HashSet::new(),
        };

        let store = open_test_store(dir.path(), &reg);
        let outcome = apply(&store, &reg, plan).unwrap();
        assert_eq!(outcome.count(), 1);
        assert_eq!(
            outcome.attrs_set,
            vec![AttrSet {
                item: ItemId::Stored(1),
                path: p.clone(),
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
                },
                FsDelete {
                    item: ItemId::Stored(1),
                    path: d.clone(),
                },
            ],
            ..FsPlan::default()
        };
        let store = open_test_store(dir.path(), &reg);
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
            }],
            ..FsPlan::default()
        };
        let store = open_test_store(dir.path(), &reg);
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
                },
                FsDelete {
                    item: ItemId::Stored(2),
                    path: gone.clone(),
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
        }
    }

    fn moved(m: &FsMove) -> Moved {
        Moved {
            item: m.item.clone(),
            to: m.to.clone(),
            crossed: m.crossed,
            index_dir: m.index_dir.clone(),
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
                },
                FsDelete {
                    item: ItemId::Stored(2),
                    path: PathBuf::from("/top"),
                },
            ],
            ..FsOutcome::default()
        };
        let (dirs, gone) =
            reindex_ranges(&FsPlan::default(), &outcome, &indexed(&["/r"]));
        assert_eq!(dirs, vec![PathBuf::from("/r")]);
        assert_eq!(gone, vec![PathBuf::from("/top")]);
    }
}
