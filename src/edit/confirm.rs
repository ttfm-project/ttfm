// Copyright (C) 2026 The TTFM Project Contributors
// See the CONTRIBUTORS file at the top-level directory of this distribution
// for a list of copyright holders.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

use super::{
    fs_operate::{
        can_overwrite, entry_id, location_key, location_paths, source_keys,
        FileIdentity, FsCreate, FsDelete, FsHouse, FsIssue, FsItemdata, FsMove,
        FsPlan, NonEmptyDirPlan,
    },
    parse::EditQuery,
    write::{DeleteTarget, TagOp, WriteAction},
    WriteOptions,
};
use crate::config::{ConflictPolicy, HardlinkPolicy, SkipScope};
use crate::itemdata::ItemfileType;
use crate::itemfile::{device_of, existing_parent, PlannedVilla};
use crate::response::Item;
use crate::types::{ItemId, Label, Origin, SType, TagType, TypedTag};
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceChoice {
    pub label: Label,
    pub for_all: bool,
}

fn choose_replace_label(
    item: &ItemId,
    tag_type: &TagType,
    labels: &[Label],
    policy_override: Option<ConflictPolicy>,
    interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
    cache: &mut HashMap<(TagType, Vec<String>), Label>,
) -> Result<Option<Label>> {
    let mut distinct: Vec<Label> = Vec::new();
    for l in labels {
        if !distinct.contains(l) {
            distinct.push(l.clone());
        }
    }
    distinct.sort_by(|a, b| a.as_str().cmp(&b.as_str()));

    if distinct.len() == 1 {
        return Ok(Some(distinct[0].clone()));
    }
    let distinct_strings: Vec<String> =
        distinct.iter().map(|l| l.as_str().to_string()).collect();
    if let Some(cached) =
        cache.get(&(tag_type.clone(), distinct_strings.clone()))
    {
        return Ok(Some(cached.clone()));
    }
    let chosen = match policy_override {
        Some(ConflictPolicy::First) => {
            let c = distinct[0].clone();
            cache.insert((tag_type.clone(), distinct_strings), c.clone());
            Some(c)
        }
        Some(ConflictPolicy::Abort | ConflictPolicy::Overwrite) => {
            bail!(
                "ambiguous Replace for tag type '{tag_type}' on item {item}: \
                 multiple distinct candidate values"
            );
        }
        Some(ConflictPolicy::Skip) => None,
        Some(ConflictPolicy::Serial) => {
            bail!("serial policy is not supported for Replace tags");
        }
        None if interactive => {
            let choice =
                prompt.ask_replace_resolution(item, tag_type, &distinct)?;
            if choice.for_all {
                cache.insert(
                    (tag_type.clone(), distinct_strings),
                    choice.label.clone(),
                );
            }
            Some(choice.label)
        }
        None => {
            bail!(
                "ambiguous Replace for tag type '{tag_type}' on item {item}: \
                 multiple distinct candidate values"
            );
        }
    };
    Ok(chosen)
}

pub(super) fn resolve_itemfile_conflicts(
    store: &crate::db::Store,
    fs_plan: &mut FsPlan,
    policy_override: Option<ConflictPolicy>,
    interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
    skipped: &mut HashSet<ItemId>,
) -> Result<()> {
    let conflicts = std::mem::take(&mut fs_plan.itemfile_conflicts);
    if conflicts.is_empty() {
        return Ok(());
    }
    let mut cache: HashMap<(TagType, Vec<String>), Label> = HashMap::new();
    for edit in conflicts {
        let mut choose = |tag_type: SType, labels: Vec<Label>| {
            if labels.is_empty() {
                return Ok(Some(None));
            }
            let chosen = choose_replace_label(
                &edit.item,
                &TagType::Base(tag_type),
                &labels,
                policy_override,
                interactive,
                prompt,
                &mut cache,
            )?;
            anyhow::Ok(
                chosen.map(|c| labels.iter().position(|label| *label == c)),
            )
        };
        let contents = &edit.wanted.contents;
        let labels = contents.iter().map(|d| d.label.clone()).collect();
        let Some(data) = choose(SType::Itemdata, labels)? else {
            skipped.insert(edit.item);
            continue;
        };
        let types = &edit.wanted.types;
        let labels = types.iter().map(|t| Label::from(t.as_str())).collect();
        let Some(itemfile_type) = choose(SType::ItemfileType, labels)? else {
            skipped.insert(edit.item);
            continue;
        };
        let data = data.map(|i| contents[i].clone());
        let itemfile_type = itemfile_type.map(|i| types[i]);
        super::fs_operate::plan_chosen_itemdata(
            fs_plan,
            store,
            edit,
            data,
            itemfile_type,
        )?;
    }
    Ok(())
}

pub(super) fn resolve_replace_conflicts(
    actions: Vec<WriteAction>,
    policy_override: Option<ConflictPolicy>,
    interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
    skipped: &mut HashSet<ItemId>,
) -> Result<Vec<WriteAction>> {
    // 1. (ItemId, TagType) ごとの全 Replace ラベルを収集
    let mut item_replace_groups: HashMap<(ItemId, TagType), Vec<Label>> =
        HashMap::new();
    for (item, tag) in actions.iter().flat_map(WriteAction::replaced_tags) {
        item_replace_groups
            .entry((item, tag.tag_type()))
            .or_default()
            .push(tag.label.clone());
    }

    // 2. 競合解決を行い、(ItemId, TagType) ごとの確定ラベルまたはスキップを決定
    let mut chosen_map: HashMap<(ItemId, TagType), Option<Label>> =
        HashMap::new();
    let mut cache: HashMap<(TagType, Vec<String>), Label> = HashMap::new();

    let mut sorted_keys: Vec<(ItemId, TagType)> =
        item_replace_groups.keys().cloned().collect();
    sorted_keys.sort_by(|(i1, t1), (i2, t2)| {
        i1.cmp(i2).then_with(|| t1.as_str().cmp(t2.as_str()))
    });

    for (item, tag_type) in sorted_keys {
        let labels = &item_replace_groups[&(item.clone(), tag_type.clone())];
        let chosen = choose_replace_label(
            &item,
            &tag_type,
            labels,
            policy_override,
            interactive,
            prompt,
            &mut cache,
        )?;
        chosen_map.insert((item, tag_type), chosen);
    }

    let mut skipped_replace_types: HashSet<(ItemId, TagType)> = HashSet::new();
    for ((item, tag_type), chosen) in &chosen_map {
        if chosen.is_none() {
            skipped_replace_types.insert((item.clone(), tag_type.clone()));
            skipped.insert(item.clone());
        }
    }

    // 3. actions を再構築（各 (ItemId, TagType) につき確定した Replace を1回だけ出力）
    let mut resolved_actions = Vec::new();
    let mut emitted_replace: HashSet<(ItemId, TagType)> = HashSet::new();

    for action in actions {
        match action {
            WriteAction::Add { item, kind, tags } => {
                let mut new_tags = Vec::new();
                for op in tags {
                    match op {
                        TagOp::Append(tag) => new_tags.push(TagOp::Append(tag)),
                        TagOp::Replace(tag) => {
                            let key = (item.clone(), tag.tag_type());
                            if !emitted_replace.contains(&key) {
                                if let Some(Some(chosen_label)) =
                                    chosen_map.get(&key)
                                {
                                    new_tags.push(TagOp::Replace(
                                        TypedTag::retag(
                                            tag.tag_type(),
                                            chosen_label,
                                        ),
                                    ));
                                    emitted_replace.insert(key);
                                }
                            }
                        }
                    }
                }
                if !new_tags.is_empty() {
                    resolved_actions.push(WriteAction::Add {
                        item,
                        kind,
                        tags: new_tags,
                    });
                }
            }
            WriteAction::Delete { item, kind, tags } => {
                let new_tags: Vec<DeleteTarget> = tags
                    .into_iter()
                    .filter(|t| match t {
                        DeleteTarget::Type(tt) => !skipped_replace_types
                            .contains(&(item.clone(), tt.clone())),
                        _ => true,
                    })
                    .collect();
                if !new_tags.is_empty() {
                    resolved_actions.push(WriteAction::Delete {
                        item,
                        kind,
                        tags: new_tags,
                    });
                }
            }
        }
    }

    Ok(resolved_actions)
}

fn is_taken(p: &Path) -> bool {
    p.symlink_metadata().is_ok()
}

fn next_serial_path(target: &Path, reserved: &ClaimedPaths) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let ext = target.extension().and_then(|s| s.to_str());

    let mut n = 1;
    loop {
        let name = match ext {
            Some(e) => format!("{}_{}.{}", stem, n, e),
            None => format!("{}_{}", stem, n),
        };
        let cand = parent.join(name);
        if !is_taken(&cand) && !reserved.contains(&location_key(&cand)) {
            return cand;
        }
        n += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetConflict {
    Exists,
    Irreplaceable,
    Used,
    Duplicate,
}

impl TargetConflict {
    pub fn can_overwrite(self) -> bool {
        self == Self::Exists
    }
}

impl std::fmt::Display for TargetConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Exists => "target already exists",
            Self::Irreplaceable => {
                "target already exists and cannot be overwritten"
            }
            Self::Used => "target already exists and is used by this edit",
            Self::Duplicate => "target duplicates another target in this edit",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Abort,
    Skip,
    Serial,
    Overwrite,
    SkipAll,
    SerialAll,
    OverwriteAll,
}

trait Placed: Sized {
    fn item(&self) -> ItemId;
    fn to(&self) -> &Path;
    fn source(&self) -> Option<&Path>;
    fn placed_at(self, to: PathBuf) -> Self;
    fn overwriting(self) -> Self;
}

impl Placed for FsMove {
    fn item(&self) -> ItemId {
        self.item
    }
    fn to(&self) -> &Path {
        &self.to
    }
    fn source(&self) -> Option<&Path> {
        Some(&self.from)
    }
    fn placed_at(self, to: PathBuf) -> Self {
        Self { to, ..self }
    }
    fn overwriting(self) -> Self {
        Self {
            overwrites: true,
            ..self
        }
    }
}

impl Placed for FsCreate {
    fn item(&self) -> ItemId {
        self.item
    }
    fn to(&self) -> &Path {
        &self.to
    }
    fn source(&self) -> Option<&Path> {
        self.source_file()
    }
    fn placed_at(self, to: PathBuf) -> Self {
        Self { to, ..self }
    }
    fn overwriting(self) -> Self {
        Self {
            overwrites: true,
            ..self
        }
    }
}

#[derive(Default)]
struct ClaimedPaths {
    paths: HashSet<PathBuf>,
    entries: HashSet<(String, FileIdentity)>,
}

impl ClaimedPaths {
    fn insert(&mut self, path: PathBuf) {
        self.entries.extend(entry_id(&path));
        self.paths.insert(path);
    }

    fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
            || entry_id(path).is_some_and(|e| self.entries.contains(&e))
    }
}

impl FromIterator<PathBuf> for ClaimedPaths {
    fn from_iter<I: IntoIterator<Item = PathBuf>>(paths: I) -> Self {
        let mut claimed = Self::default();
        paths.into_iter().for_each(|p| claimed.insert(p));
        claimed
    }
}

#[derive(Default)]
struct ConflictState {
    sources: ClaimedPaths,
    edited: ClaimedPaths,
    reserved: ClaimedPaths,
    for_all: Option<ConflictChoice>,
}

impl ConflictState {
    fn new(
        plan: &FsPlan,
        moves: &[FsMove],
        item_edits: &[(Item, Option<EditQuery>)],
    ) -> Self {
        let mut targets = moves
            .iter()
            .map(Placed::to)
            .chain(plan.creates.iter().map(Placed::to));
        if !targets.any(is_taken) {
            return Self::default();
        }
        let edited = item_edits.iter().filter(|(_, query)| query.is_some());
        Self {
            sources: source_keys(plan, moves).collect(),
            edited: edited.flat_map(|(i, _)| location_paths(i)).collect(),
            ..Self::default()
        }
    }

    fn conflict_of(
        &self,
        entry: &impl Placed,
        key: &Path,
    ) -> Option<TargetConflict> {
        if self.reserved.contains(key) {
            return Some(TargetConflict::Duplicate);
        }
        if !is_taken(entry.to()) {
            return None;
        }
        let is_used = self.edited.contains(key)
            || key.ancestors().any(|p| self.sources.contains(p));
        Some(if is_used {
            TargetConflict::Used
        } else if can_overwrite(entry.source(), entry.to()) {
            TargetConflict::Exists
        } else {
            TargetConflict::Irreplaceable
        })
    }

    fn decided(&self, conflict: TargetConflict) -> Option<ConflictChoice> {
        self.for_all.filter(|c| {
            *c != ConflictChoice::OverwriteAll || conflict.can_overwrite()
        })
    }
}

fn resolve_conflicts<T: Placed>(
    entries: Vec<T>,
    policy_override: Option<ConflictPolicy>,
    interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
    state: &mut ConflictState,
    skipped_items: &mut HashSet<ItemId>,
) -> Result<Vec<T>> {
    let mut resolved = Vec::new();

    for e in entries {
        let (item, to) = (e.item(), e.to().to_path_buf());
        let key = location_key(&to);
        let Some(conflict) = state.conflict_of(&e, &key) else {
            state.reserved.insert(key);
            resolved.push(e);
            continue;
        };
        let choice = match policy_override {
            Some(ConflictPolicy::Abort | ConflictPolicy::First) => {
                ConflictChoice::Abort
            }
            Some(ConflictPolicy::Skip) => ConflictChoice::Skip,
            Some(ConflictPolicy::Serial) => ConflictChoice::Serial,
            Some(ConflictPolicy::Overwrite) => ConflictChoice::Overwrite,
            None => match state.decided(conflict) {
                Some(c) => c,
                None if interactive => {
                    let c =
                        prompt.ask_conflict_resolution(&item, &to, conflict)?;
                    if matches!(
                        c,
                        ConflictChoice::SkipAll
                            | ConflictChoice::SerialAll
                            | ConflictChoice::OverwriteAll
                    ) {
                        state.for_all = Some(c);
                    }
                    c
                }
                None => ConflictChoice::Abort,
            },
        };

        match choice {
            ConflictChoice::Skip | ConflictChoice::SkipAll => {
                skipped_items.insert(item);
            }
            ConflictChoice::Serial | ConflictChoice::SerialAll => {
                let new_to = next_serial_path(&to, &state.reserved);
                state.reserved.insert(location_key(&new_to));
                resolved.push(e.placed_at(new_to));
            }
            ConflictChoice::Overwrite | ConflictChoice::OverwriteAll
                if conflict.can_overwrite() =>
            {
                state.reserved.insert(key);
                resolved.push(e.overwriting());
            }
            ConflictChoice::Abort
            | ConflictChoice::Overwrite
            | ConflictChoice::OverwriteAll => {
                bail!("{conflict}: {}", to.display());
            }
        }
    }
    Ok(resolved)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardlinkChoice {
    Abort,
    Skip,
    All,
    Selected(Vec<usize>),
    SkipAll,
    AllForSubsequent,
}

fn register_missing_parents<'a>(
    targets: impl Iterator<Item = &'a Path>,
    mkdirs: &mut Vec<PathBuf>,
) {
    let mut known: HashSet<PathBuf> = mkdirs.iter().cloned().collect();
    let new_dirs = targets
        .filter(|p| !p.exists())
        .map(Path::to_path_buf)
        .filter(|p| known.insert(p.clone()))
        .collect::<Vec<_>>();
    mkdirs.extend(new_dirs);
}

fn resolve_hardlinks(
    mut moves: Vec<FsMove>,
    issues: &[FsIssue],
    policy_override: Option<HardlinkPolicy>,
    interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
    skipped_items: &mut HashSet<ItemId>,
    mkdirs: &mut Vec<PathBuf>,
) -> Result<Vec<FsMove>> {
    let mut for_all_choice: Option<HardlinkChoice> = None;

    for issue in issues {
        if let FsIssue::MultipleLocations(item, paths, candidate_moves) = issue
        {
            if candidate_moves.is_empty() {
                continue;
            }
            let choice = match policy_override {
                Some(HardlinkPolicy::Abort) => HardlinkChoice::Abort,
                Some(HardlinkPolicy::Skip) => HardlinkChoice::Skip,
                Some(HardlinkPolicy::All) => HardlinkChoice::All,
                None => match for_all_choice.clone() {
                    Some(c) => c,
                    None if interactive => {
                        let c = prompt
                            .ask_hardlink_resolution(item, candidate_moves)?;
                        if matches!(
                            c,
                            HardlinkChoice::SkipAll
                                | HardlinkChoice::AllForSubsequent
                        ) {
                            for_all_choice = Some(c.clone());
                        }
                        c
                    }
                    None => HardlinkChoice::Abort,
                },
            };

            match choice {
                HardlinkChoice::Abort => {
                    let path_list = paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    bail!(
                        "item {} has multiple hardlinks: {}",
                        item,
                        path_list
                    );
                }
                HardlinkChoice::Skip | HardlinkChoice::SkipAll => {
                    skipped_items.insert(item.clone());
                }
                HardlinkChoice::All | HardlinkChoice::AllForSubsequent => {
                    moves.extend(candidate_moves.clone());
                }
                HardlinkChoice::Selected(indices) => {
                    for idx in indices {
                        if let Some(m) = candidate_moves.get(idx) {
                            moves.push(m.clone());
                        }
                    }
                }
            }
        }
    }
    register_missing_parents(
        moves.iter().filter_map(|m| m.to.parent()),
        mkdirs,
    );
    Ok(moves)
}

fn sync_write_actions(
    actions: Vec<WriteAction>,
    skipped: &HashSet<ItemId>,
    scope: SkipScope,
) -> Vec<WriteAction> {
    actions
        .into_iter()
        .filter(|a| {
            !skipped.contains(&a.item())
                || (scope == SkipScope::FsOnly && a.item().is_stored())
        })
        .collect()
}

pub(super) fn check_fatal_issues(issues: &[FsIssue]) -> Result<()> {
    for issue in issues {
        match issue {
            FsIssue::SourceMissing(..)
            | FsIssue::TargetNotWritable(..)
            | FsIssue::TargetInsideSource(..)
            | FsIssue::NotEnoughSpace(..)
            | FsIssue::ChainedMove(..)
            | FsIssue::NoLocation(..)
            | FsIssue::NotAnItem(..)
            | FsIssue::DirectoryNotEmpty(..)
            | FsIssue::DirectoryContainsUnindexed(..)
            | FsIssue::VillaAbsent(..) => {
                bail!("{issue}");
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonEmptyDirChoice {
    DeleteAll,
    HouseFilesAndDeleteDir,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastSummary {
    pub tag_type: TagType,
    pub from_type: crate::types::BiticalType,
    pub to_type: crate::types::BiticalType,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceSummary {
    pub old: String,
    pub new: String,
    pub target: String,
}

/// How many items a write moves from one `itemfile_type` to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeChange {
    pub from: ItemfileType,
    pub to: ItemfileType,
    pub items: usize,
}

impl std::fmt::Display for TypeChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { from, to, items } = self;
        write!(f, "itemfile_type: {from} → {to} ({items} items)")
    }
}

fn count_type_changes(itemdatas: &[FsItemdata]) -> Vec<TypeChange> {
    let mut changes: Vec<TypeChange> = Vec::new();
    for d in itemdatas.iter().filter(|d| d.from_type != d.to_type) {
        match changes
            .iter_mut()
            .find(|c| (c.from, c.to) == (d.from_type, d.to_type))
        {
            Some(change) => change.items += 1,
            None => changes.push(TypeChange {
                from: d.from_type,
                to: d.to_type,
                items: 1,
            }),
        }
    }
    changes
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmSummary {
    pub matched_items: usize,
    pub fs_ops: usize,
    pub tag_ops: usize,
    pub deleted_items: usize,
    pub deleted_files: usize,
    pub housed_files: usize,
    pub is_registration: bool,
    pub skipped_types: Vec<TagType>,
    pub cast_info: Option<CastSummary>,
    pub replacing: Option<ReplaceSummary>,
    pub replaced_files: Vec<PathBuf>,
    pub overwritten_files: Vec<PathBuf>,
    pub emptied_files: Vec<PathBuf>,
    pub type_changes: Vec<TypeChange>,
}

fn write_file_warning(
    f: &mut std::fmt::Formatter<'_>,
    files: &[PathBuf],
    state: &str,
) -> std::fmt::Result {
    match files {
        [] => Ok(()),
        [only] => {
            write!(f, "\n[WARNING: file {state}: {}]", only.display())
        }
        [first, rest @ ..] => write!(
            f,
            "\n[WARNING: {} files {state}: {} and {} more]",
            files.len(),
            first.display(),
            rest.len()
        ),
    }
}

impl std::fmt::Display for ConfirmSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(r) = &self.replacing {
            writeln!(f, "Replace {} → {}", r.old, r.new)?;
            writeln!(f, "Target: {}", r.target)?;
        }
        if let Some(c) = &self.cast_info {
            if c.count > 0 {
                writeln!(
                    f,
                    "Converting {} item(s) of type '{}' from {} to {}",
                    c.count, c.tag_type, c.from_type, c.to_type
                )?;
            }
        }
        if self.is_registration {
            write!(f, "Registering {} items", self.matched_items)?;
        } else {
            write!(
                f,
                "Matched: {} items ({} file operations, {} tag modifications)",
                self.matched_items, self.fs_ops, self.tag_ops
            )?;
        }
        if self.deleted_items > 0 {
            write!(
                f,
                " [WARNING: {} items will be deleted]",
                self.deleted_items
            )?;
        }
        if self.deleted_files > 0 {
            write!(
                f,
                " [WARNING: {} files will be deleted]",
                self.deleted_files
            )?;
        }
        if self.housed_files > 0 {
            write!(
                f,
                " [WARNING: {} files will be housed into itemfile] \
                 (physical files are not deleted and remain under TTFM management)",
                self.housed_files
            )?;
        }
        if !self.skipped_types.is_empty() {
            let types = self
                .skipped_types
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            write!(f, " (Skipped non-transferable types: {})", types)?;
        }
        for change in &self.type_changes {
            write!(f, "\n{change}")?;
        }
        write_file_warning(f, &self.overwritten_files, "will be overwritten")?;
        write_file_warning(
            f,
            &self.emptied_files,
            "will be replaced with an empty file",
        )?;
        write_file_warning(f, &self.replaced_files, "replaced since last index")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncludeDirChoice {
    Recursive,
    Files,
    Cancel,
}

pub trait ConfirmPrompt {
    fn ask_confirmation(&mut self, summary: &ConfirmSummary) -> Result<bool>;
    fn ask_replace_resolution(
        &mut self,
        item: &ItemId,
        tag_type: &TagType,
        candidates: &[Label],
    ) -> Result<ReplaceChoice>;
    fn ask_conflict_resolution(
        &mut self,
        item: &ItemId,
        target: &Path,
        conflict: TargetConflict,
    ) -> Result<ConflictChoice>;
    fn ask_hardlink_resolution(
        &mut self,
        item: &ItemId,
        candidate_moves: &[FsMove],
    ) -> Result<HardlinkChoice>;
    fn ask_mkdir_confirmation(&mut self, dir: &Path) -> Result<bool>;
    fn ask_index_confirmation(&mut self, dir: &Path) -> Result<bool>;
    fn ask_villa_confirmation(&mut self, villa: &PlannedVilla) -> Result<bool>;
    fn ask_non_empty_dir_delete(
        &mut self,
        item: &ItemId,
        dir: &Path,
        file_count: usize,
    ) -> Result<NonEmptyDirChoice>;
    fn ask_include_dir(&mut self, dirs: &[PathBuf])
        -> Result<IncludeDirChoice>;

    /// Asked when an edited text cannot be read back.
    fn ask_reopen_editor(&mut self, _error: &str) -> Result<bool> {
        Ok(false)
    }
}

/// `StdinLock` はプロセスに 1 つしかなく、質問しない編集まで互いを待たせるため、
/// 1 行読む間だけロックする。
#[derive(Default)]
pub(crate) struct StdinLines {
    line: Vec<u8>,
    consumed: usize,
}

impl BufRead for StdinLines {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.consumed == self.line.len() {
            self.line.clear();
            self.consumed = 0;
            std::io::stdin().lock().read_until(b'\n', &mut self.line)?;
        }
        Ok(&self.line[self.consumed..])
    }

    fn consume(&mut self, amount: usize) {
        self.consumed += amount;
    }
}

impl Read for StdinLines {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.fill_buf()?.read(buf)?;
        self.consume(count);
        Ok(count)
    }
}

pub struct IoConfirmPrompt<'a, R: BufRead, W: Write> {
    pub input: &'a mut R,
    pub output: &'a mut W,
}

impl<'a, R: BufRead, W: Write> IoConfirmPrompt<'a, R, W> {
    fn ask_yes_no(&mut self, question: &str) -> Result<bool> {
        write!(self.output, "{question} [y/N]: ")?;
        self.output.flush()?;
        let mut buf = String::new();
        self.input.read_line(&mut buf)?;
        Ok(buf.trim().eq_ignore_ascii_case("y"))
    }
}

impl<'a, R: BufRead, W: Write> ConfirmPrompt for IoConfirmPrompt<'a, R, W> {
    fn ask_reopen_editor(&mut self, error: &str) -> Result<bool> {
        write!(self.output, "{error}\nOpen the editor again? [Y/n]: ")?;
        self.output.flush()?;
        let mut buf = String::new();
        let is_open = self.input.read_line(&mut buf)? > 0;
        Ok(is_open && !buf.trim().eq_ignore_ascii_case("n"))
    }

    fn ask_confirmation(&mut self, summary: &ConfirmSummary) -> Result<bool> {
        writeln!(self.output, "{summary}")?;
        self.ask_yes_no("Apply these changes?")
    }

    fn ask_replace_resolution(
        &mut self,
        item: &ItemId,
        tag_type: &TagType,
        candidates: &[Label],
    ) -> Result<ReplaceChoice> {
        writeln!(
            self.output,
            "Multiple candidate values for tag '{tag_type}' on item {item}:"
        )?;
        let len = candidates.len();
        for (i, c) in candidates.iter().enumerate() {
            writeln!(self.output, "  [{}] {}", i + 1, c.as_str())?;
        }
        for (i, c) in candidates.iter().enumerate() {
            writeln!(
                self.output,
                "  [{}] {} (all subsequent)",
                len + i + 1,
                c.as_str()
            )?;
        }
        let total = len * 2;
        loop {
            write!(self.output, "Choice [1-{}]: ", total)?;
            self.output.flush()?;
            let mut buf = String::new();
            let bytes = self.input.read_line(&mut buf)?;
            if bytes == 0 {
                bail!("input stream closed while reading choice");
            }
            let trimmed = buf.trim();
            if let Ok(idx) = trimmed.parse::<usize>() {
                if idx >= 1 && idx <= total {
                    let idx_0 = idx - 1;
                    let for_all = idx_0 >= len;
                    let cand_idx = if for_all { idx_0 - len } else { idx_0 };
                    let label = candidates
                        .get(cand_idx)
                        .unwrap_or(&candidates[0])
                        .clone();
                    return Ok(ReplaceChoice { label, for_all });
                }
            }
            writeln!(
                self.output,
                "Invalid choice: '{}'. Please enter a number between 1 and {}.",
                trimmed, total
            )?;
        }
    }

    fn ask_include_dir(
        &mut self,
        dirs: &[PathBuf],
    ) -> Result<IncludeDirChoice> {
        writeln!(self.output, "From includes {} directory(s):", dirs.len())?;
        for d in dirs {
            writeln!(self.output, "  {}", d.display())?;
        }
        writeln!(
            self.output,
            "  [1] copy each directory with all its contents"
        )?;
        writeln!(
            self.output,
            "  [2] copy only the files outside these directories"
        )?;
        writeln!(self.output, "  [3] cancel (default)")?;
        write!(self.output, "Choice [1-3]: ")?;
        self.output.flush()?;
        let mut buf = String::new();
        self.input.read_line(&mut buf)?;
        Ok(match buf.trim() {
            "1" => IncludeDirChoice::Recursive,
            "2" => IncludeDirChoice::Files,
            _ => IncludeDirChoice::Cancel,
        })
    }

    fn ask_conflict_resolution(
        &mut self,
        item: &ItemId,
        target: &Path,
        conflict: TargetConflict,
    ) -> Result<ConflictChoice> {
        writeln!(
            self.output,
            "Conflict for item {item}: {conflict}: {}",
            target.display()
        )?;
        let (overwrite, last) = match conflict.can_overwrite() {
            true => (", [6] overwrite, [7] overwrite all", 7),
            false => ("", 5),
        };
        writeln!(
            self.output,
            "Resolve conflict: [1] abort (default), [2] skip, [3] serial, [4] skip all, [5] serial all{overwrite}"
        )?;
        write!(self.output, "Choice [1-{last}]: ")?;
        self.output.flush()?;
        let mut buf = String::new();
        self.input.read_line(&mut buf)?;
        match buf.trim() {
            "2" => Ok(ConflictChoice::Skip),
            "3" => Ok(ConflictChoice::Serial),
            "4" => Ok(ConflictChoice::SkipAll),
            "5" => Ok(ConflictChoice::SerialAll),
            "6" if conflict.can_overwrite() => Ok(ConflictChoice::Overwrite),
            "7" if conflict.can_overwrite() => Ok(ConflictChoice::OverwriteAll),
            _ => Ok(ConflictChoice::Abort),
        }
    }

    fn ask_hardlink_resolution(
        &mut self,
        item: &ItemId,
        candidate_moves: &[FsMove],
    ) -> Result<HardlinkChoice> {
        writeln!(self.output, "Multiple hardlinks detected for item {item}:")?;
        let n = candidate_moves.len();
        for (i, m) in candidate_moves.iter().enumerate() {
            writeln!(
                self.output,
                "  [{}] move \"{}\" only",
                i + 1,
                m.from.display()
            )?;
        }
        writeln!(self.output, "  [{}] move all paths", n + 1)?;
        writeln!(
            self.output,
            "  [{}] move all for all subsequent hardlinks",
            n + 2
        )?;
        writeln!(self.output, "  [{}] skip this item", n + 3)?;
        writeln!(
            self.output,
            "  [{}] skip for all subsequent hardlinks",
            n + 4
        )?;
        writeln!(
            self.output,
            "  [{}] abort (cancel operation, default)",
            n + 5
        )?;
        writeln!(
            self.output,
            "  [Or enter comma-separated numbers, e.g. 1,2]"
        )?;
        write!(self.output, "Choice [1-{}]: ", n + 5)?;
        self.output.flush()?;
        let mut buf = String::new();
        self.input.read_line(&mut buf)?;
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            return Ok(HardlinkChoice::Abort);
        }
        if trimmed.contains(',') {
            let indices: Vec<usize> = trimmed
                .split(',')
                .filter_map(|s| s.trim().parse::<usize>().ok())
                .filter(|&idx| idx >= 1 && idx <= n)
                .map(|idx| idx - 1)
                .collect();
            return if indices.is_empty() {
                Ok(HardlinkChoice::Abort)
            } else {
                Ok(HardlinkChoice::Selected(indices))
            };
        }
        if let Ok(idx) = trimmed.parse::<usize>() {
            if idx >= 1 && idx <= n {
                return Ok(HardlinkChoice::Selected(vec![idx - 1]));
            }
            if idx == n + 1 {
                return Ok(HardlinkChoice::All);
            }
            if idx == n + 2 {
                return Ok(HardlinkChoice::AllForSubsequent);
            }
            if idx == n + 3 {
                return Ok(HardlinkChoice::Skip);
            }
            if idx == n + 4 {
                return Ok(HardlinkChoice::SkipAll);
            }
            if idx == n + 5 {
                return Ok(HardlinkChoice::Abort);
            }
        }
        Ok(HardlinkChoice::Abort)
    }

    fn ask_mkdir_confirmation(&mut self, dir: &Path) -> Result<bool> {
        self.ask_yes_no(&format!(
            "Create missing directory '{}'?",
            dir.display()
        ))
    }

    fn ask_index_confirmation(&mut self, dir: &Path) -> Result<bool> {
        self.ask_yes_no(&format!(
            "'{}' is outside the indexed directories. Index it?",
            dir.display()
        ))
    }

    fn ask_villa_confirmation(&mut self, villa: &PlannedVilla) -> Result<bool> {
        if villa.fallback_from_root {
            let name = villa.path.file_name().unwrap_or_default();
            let root_villa = villa.drive_root.join(name);
            writeln!(
                self.output,
                "Warning: cannot create Villa at '{}'; falling back to '{}'",
                root_villa.display(),
                villa.path.display()
            )?;
        }
        self.ask_yes_no(&format!(
            "Create TTFM Villa at '{}' for cross-device itemfile?",
            villa.path.display()
        ))
    }

    fn ask_non_empty_dir_delete(
        &mut self,
        item: &ItemId,
        dir: &Path,
        file_count: usize,
    ) -> Result<NonEmptyDirChoice> {
        writeln!(
            self.output,
            "Directory for item {item} is not empty \
             ({file_count} indexed file(s)): {}",
            dir.display()
        )?;
        writeln!(
            self.output,
            "  [1] delete directory and all contents inside"
        )?;
        writeln!(
            self.output,
            "  [2] move indexed files inside into itemfile and delete directory"
        )?;
        writeln!(self.output, "  [3] cancel (default)")?;
        write!(self.output, "Choice [1-3]: ")?;
        self.output.flush()?;
        let mut buf = String::new();
        self.input.read_line(&mut buf)?;
        match buf.trim() {
            "1" => Ok(NonEmptyDirChoice::DeleteAll),
            "2" => Ok(NonEmptyDirChoice::HouseFilesAndDeleteDir),
            _ => Ok(NonEmptyDirChoice::Cancel),
        }
    }
}

#[allow(dead_code)]
pub fn confirm(
    fs_plan: FsPlan,
    actions: Vec<WriteAction>,
    item_edits: &[(Item, Option<EditQuery>)],
    options: &WriteOptions,
) -> Result<Option<(FsPlan, Vec<WriteAction>)>> {
    let mut input = StdinLines::default();
    let mut output = std::io::stderr();
    confirm_with_io(
        fs_plan,
        actions,
        item_edits,
        options,
        &mut input,
        &mut output,
    )
}

pub fn confirm_with_io<R: BufRead, W: Write>(
    fs_plan: FsPlan,
    actions: Vec<WriteAction>,
    item_edits: &[(Item, Option<EditQuery>)],
    options: &WriteOptions,
    input: &mut R,
    output: &mut W,
) -> Result<Option<(FsPlan, Vec<WriteAction>)>> {
    let mut prompt = IoConfirmPrompt { input, output };
    confirm_with_prompt(
        fs_plan,
        actions,
        item_edits,
        options,
        None,
        &mut prompt,
    )
}

fn count_tag_modifications(
    actions: &[WriteAction],
    item_edits: &[(Item, Option<EditQuery>)],
) -> usize {
    let replaced: HashSet<(ItemId, TagType)> = actions
        .iter()
        .flat_map(WriteAction::replaced_tags)
        .map(|(item, t)| (item, t.tag_type()))
        .collect();
    let stored = actions
        .iter()
        .filter(|a| match a {
            WriteAction::Add { item, .. }
            | WriteAction::Delete { item, .. } => item.is_stored(),
        })
        .filter(|a| {
            !matches!(a, WriteAction::Delete { item, tags, .. }
                if tags.iter().all(|t| matches!(t, DeleteTarget::Type(tt)
                    if replaced.contains(&(*item, tt.clone())))))
        })
        .count();
    let unmaterialized: usize = item_edits
        .iter()
        .filter(|(item, _)| !item.id.is_stored())
        .map(|(_, q)| q.as_ref().map_or(0, |q| q.nodes.len()))
        .sum();
    stored + unmaterialized
}

#[derive(Default)]
pub(super) struct SummaryNotes {
    pub cast_info: Option<CastSummary>,
    pub replacing: Option<ReplaceSummary>,
    pub skipped_types: Vec<TagType>,
}

pub fn confirm_with_prompt(
    fs_plan: FsPlan,
    actions: Vec<WriteAction>,
    item_edits: &[(Item, Option<EditQuery>)],
    options: &WriteOptions,
    cast_info: Option<CastSummary>,
    prompt: &mut dyn ConfirmPrompt,
) -> Result<Option<(FsPlan, Vec<WriteAction>)>> {
    check_fatal_issues(&fs_plan.issues)?;
    let mut skipped = HashSet::new();
    let actions = resolve_replace_conflicts(
        actions,
        options.on_conflict,
        options.is_interactive(),
        prompt,
        &mut skipped,
    )?;
    let notes = SummaryNotes {
        cast_info,
        ..Default::default()
    };
    confirm_resolved(
        fs_plan, actions, skipped, item_edits, options, notes, prompt,
    )
}

fn sort_deletes_bottom_up(deletes: &mut [FsDelete]) {
    deletes.sort_by(|a, b| {
        b.path
            .components()
            .count()
            .cmp(&a.path.components().count())
            .then_with(|| b.path.cmp(&a.path))
    });
}

fn push_item_delete_action(actions: &mut Vec<WriteAction>, item: ItemId) {
    let exists = actions.iter().any(|a| {
        matches!(a, WriteAction::Delete { item: id, tags, .. } if *id == item
            && tags.iter().any(|t| matches!(t, DeleteTarget::Type(tt)
                if *tt == TagType::Base(SType::ItemId))))
    });
    if !exists {
        actions.push(WriteAction::Delete {
            item,
            kind: crate::types::ItemKind::File,
            tags: vec![DeleteTarget::Type(TagType::Base(SType::ItemId))],
        });
    }
}

fn drop_item_delete_action(actions: &mut Vec<WriteAction>, item: ItemId) {
    actions.retain_mut(|a| {
        let WriteAction::Delete { item: id, tags, .. } = a else {
            return true;
        };
        if *id != item {
            return true;
        }
        tags.retain(|t| {
            !matches!(
                t,
                DeleteTarget::Type(tt)
                    if *tt == TagType::Base(SType::ItemId)
            )
        });
        !tags.is_empty()
    });
}

fn push_unique_delete(
    deletes: &mut Vec<FsDelete>,
    item: ItemId,
    path: PathBuf,
) {
    if !deletes.iter().any(|d| d.path == path) {
        deletes.push(FsDelete {
            item,
            path,
            is_itemfile: false,
        });
    }
}

struct DirHousingRecord {
    dir_item: ItemId,
    sub_dir_items: Vec<ItemId>,
    sub_dir_paths: Vec<PathBuf>,
    housed_items: Vec<ItemId>,
}

fn apply_delete_all(
    dir_plan: NonEmptyDirPlan,
    fs_plan: &mut FsPlan,
    actions: &mut Vec<WriteAction>,
) {
    for p in dir_plan.all_delete_paths {
        push_unique_delete(&mut fs_plan.deletes, dir_plan.dir_item, p);
    }
    for item in dir_plan.all_delete_items {
        push_item_delete_action(actions, item);
    }
    sort_deletes_bottom_up(&mut fs_plan.deletes);
}

fn apply_house_and_delete_dir(
    dir_plan: NonEmptyDirPlan,
    fs_plan: &mut FsPlan,
    actions: &mut Vec<WriteAction>,
    named_from_dir: &mut HashSet<ItemId>,
) -> Result<DirHousingRecord> {
    for v in dir_plan.planned_villas {
        if !fs_plan.new_villas.iter().any(|pv| pv.path == v.path) {
            fs_plan.new_villas.push(v);
        }
    }
    let mut housed_items = Vec::new();
    for desc in dir_plan.descendants {
        if desc.has_outside_links || desc.real_path.is_none() {
            for p in desc.all_in_dir_paths {
                push_unique_delete(&mut fs_plan.deletes, desc.item, p);
            }
            continue;
        }
        let real = desc.real_path.unwrap();
        let Some(dest) = desc.itemfile_dest else {
            continue;
        };
        if fs_plan
            .houses
            .iter()
            .any(|h| h.itemfile_path.parent() == Some(dest.path.as_path()))
        {
            bail!(
                "duplicate itemfile destination {:?} for item {}",
                dest.path,
                desc.item
            );
        }
        let crossed =
            device_of(&real)? != device_of(existing_parent(&dest.path))?;
        if desc.has_user_name {
            named_from_dir.insert(desc.item);
        }
        let fname = super::fs_operate::default_house_filename(
            &desc.candidate_names,
            &real,
            desc.item.as_i64(),
        );
        drop_item_delete_action(actions, desc.item);
        housed_items.push(desc.item);
        fs_plan.houses.push(FsHouse {
            item: desc.item,
            real_path: real,
            symlinks: desc.symlinks,
            itemfile_path: dest.path.join(fname),
            crossed,
            candidate_names: desc.candidate_names,
            resolved_name: None,
        });
    }
    for p in &dir_plan.sub_dir_paths {
        push_unique_delete(&mut fs_plan.deletes, dir_plan.dir_item, p.clone());
    }
    for item in &dir_plan.sub_dir_items {
        push_item_delete_action(actions, *item);
    }
    sort_deletes_bottom_up(&mut fs_plan.deletes);
    Ok(DirHousingRecord {
        dir_item: dir_plan.dir_item,
        sub_dir_items: dir_plan.sub_dir_items,
        sub_dir_paths: dir_plan.sub_dir_paths,
        housed_items,
    })
}

fn apply_non_empty_dir_choice(
    dir_plan: NonEmptyDirPlan,
    choice: NonEmptyDirChoice,
    fs_plan: &mut FsPlan,
    actions: &mut Vec<WriteAction>,
    named_from_dir: &mut HashSet<ItemId>,
    housing_records: &mut Vec<DirHousingRecord>,
) -> Result<bool> {
    match choice {
        NonEmptyDirChoice::Cancel => return Ok(false),
        NonEmptyDirChoice::DeleteAll => {
            apply_delete_all(dir_plan, fs_plan, actions);
        }
        NonEmptyDirChoice::HouseFilesAndDeleteDir => {
            let rec = apply_house_and_delete_dir(
                dir_plan,
                fs_plan,
                actions,
                named_from_dir,
            )?;
            housing_records.push(rec);
        }
    }
    Ok(true)
}

fn resolve_non_empty_dir_deletes(
    fs_plan: &mut FsPlan,
    actions: &mut Vec<WriteAction>,
    is_interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
) -> Result<Option<(HashSet<ItemId>, Vec<DirHousingRecord>)>> {
    let plans = std::mem::take(&mut fs_plan.non_empty_dirs);
    if plans.is_empty() {
        return Ok(Some((HashSet::new(), Vec::new())));
    }
    if !is_interactive {
        bail!(
            "directory '{}' is not empty; non-interactive deletion is not allowed",
            plans[0].dir_path.display()
        );
    }
    let mut named_from_dir = HashSet::new();
    let mut housing_records = Vec::new();
    for dir_plan in plans {
        let choice = prompt.ask_non_empty_dir_delete(
            &dir_plan.dir_item,
            &dir_plan.dir_path,
            dir_plan.descendants.len(),
        )?;
        if !apply_non_empty_dir_choice(
            dir_plan,
            choice,
            fs_plan,
            actions,
            &mut named_from_dir,
            &mut housing_records,
        )? {
            return Ok(None);
        }
    }
    Ok(Some((named_from_dir, housing_records)))
}

fn item_has_user_name(item: &Item) -> bool {
    item.tags.entries.iter().any(|e| {
        e.origin == Origin::User
            && e.typed_tag.tag_type() == TagType::Base(SType::Name)
    })
}

fn action_sets_name(actions: &[WriteAction], item: &ItemId) -> bool {
    actions.iter().any(|a| match a {
        WriteAction::Add { item: id, tags, .. } if id == item => {
            tags.iter().any(|op| match op {
                TagOp::Append(t) | TagOp::Replace(t) => {
                    t.tag_type() == TagType::Base(SType::Name)
                }
            })
        }
        _ => false,
    })
}

fn set_house_filename(h: &mut FsHouse, name: String) {
    if let Some(slot_dir) = h.itemfile_path.parent() {
        h.itemfile_path = slot_dir.join(&name);
    }
    h.resolved_name = Some(name);
}

fn resolve_housing_names(
    houses: &mut [FsHouse],
    item_edits: &[(Item, Option<EditQuery>)],
    actions: &[WriteAction],
    named_from_dir: &HashSet<ItemId>,
    policy_override: Option<ConflictPolicy>,
    interactive: bool,
    prompt: &mut dyn ConfirmPrompt,
    skipped: &mut HashSet<ItemId>,
) -> Result<()> {
    let name_type = TagType::Base(SType::Name);
    let mut cache: HashMap<Vec<String>, String> = HashMap::new();
    for h in houses.iter_mut() {
        if skipped.contains(&h.item) {
            continue;
        }
        let already_named = item_edits
            .iter()
            .find(|(it, _)| it.id == h.item)
            .map(|(it, _)| item_has_user_name(it))
            .unwrap_or_else(|| named_from_dir.contains(&h.item))
            || action_sets_name(actions, &h.item);
        if already_named || h.candidate_names.is_empty() {
            continue;
        }
        if h.candidate_names.len() == 1 {
            set_house_filename(h, h.candidate_names[0].clone());
            continue;
        }
        if let Some(cached) = cache.get(&h.candidate_names) {
            set_house_filename(h, cached.clone());
            continue;
        }
        let chosen = match policy_override {
            Some(ConflictPolicy::First) => {
                let c = h.candidate_names[0].clone();
                cache.insert(h.candidate_names.clone(), c.clone());
                Some(c)
            }
            Some(ConflictPolicy::Abort | ConflictPolicy::Overwrite) => {
                bail!(
                    "ambiguous filename for itemfile on item {}: \
                     multiple distinct hardlink filenames",
                    h.item
                );
            }
            Some(ConflictPolicy::Skip) => {
                skipped.insert(h.item);
                None
            }
            Some(ConflictPolicy::Serial) => {
                bail!(
                    "serial policy is not supported for itemfile name inheritance"
                );
            }
            None if interactive => {
                let labels: Vec<Label> = h
                    .candidate_names
                    .iter()
                    .map(|s| Label::from(s.as_str()))
                    .collect();
                let choice = prompt
                    .ask_replace_resolution(&h.item, &name_type, &labels)?;
                let chosen_str = choice.label.as_str().to_string();
                if choice.for_all {
                    cache.insert(h.candidate_names.clone(), chosen_str.clone());
                }
                Some(chosen_str)
            }
            None => {
                bail!(
                    "ambiguous filename for itemfile on item {}: \
                     multiple distinct hardlink filenames",
                    h.item
                );
            }
        };
        if let Some(name) = chosen {
            set_house_filename(h, name);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn confirm_resolved(
    mut fs_plan: FsPlan,
    mut actions: Vec<WriteAction>,
    mut skipped: HashSet<ItemId>,
    item_edits: &[(Item, Option<EditQuery>)],
    options: &WriteOptions,
    notes: SummaryNotes,
    prompt: &mut dyn ConfirmPrompt,
) -> Result<Option<(FsPlan, Vec<WriteAction>)>> {
    let is_interactive = options.is_interactive();

    let raw_moves = std::mem::take(&mut fs_plan.moves);
    let moves = resolve_hardlinks(
        raw_moves,
        &fs_plan.issues,
        options.on_hardlink,
        is_interactive,
        prompt,
        &mut skipped,
        &mut fs_plan.mkdirs,
    )?;
    let mut conflicts = ConflictState::new(&fs_plan, &moves, item_edits);
    let moves = resolve_conflicts(
        moves,
        options.on_conflict,
        is_interactive,
        prompt,
        &mut conflicts,
        &mut skipped,
    )?;
    let planned: Vec<FsCreate> = std::mem::take(&mut fs_plan.creates);
    let planned_items: HashSet<ItemId> = planned
        .iter()
        .flat_map(FsCreate::entries)
        .map(|(id, _)| id)
        .collect();
    let wanted = planned
        .into_iter()
        .filter(|c| !skipped.contains(&c.item))
        .collect();
    fs_plan.creates = resolve_conflicts(
        wanted,
        options.on_conflict,
        is_interactive,
        prompt,
        &mut conflicts,
        &mut skipped,
    )?;
    let kept: HashSet<ItemId> = fs_plan
        .creates
        .iter()
        .flat_map(FsCreate::entries)
        .map(|(id, _)| id)
        .collect();
    skipped.extend(planned_items.difference(&kept));
    register_missing_parents(
        fs_plan
            .creates
            .iter()
            .filter(|c| c.slot.is_none())
            .filter_map(|c| c.to.parent()),
        &mut fs_plan.mkdirs,
    );

    let Some((named_from_dir, housing_records)) =
        resolve_non_empty_dir_deletes(
            &mut fs_plan,
            &mut actions,
            is_interactive,
            prompt,
        )?
    else {
        return Ok(None);
    };
    let check_space_after_dir = !housing_records.is_empty();

    resolve_housing_names(
        &mut fs_plan.houses,
        item_edits,
        &actions,
        &named_from_dir,
        options.on_conflict,
        is_interactive,
        prompt,
        &mut skipped,
    )?;

    for rec in housing_records {
        if rec.housed_items.iter().any(|id| skipped.contains(id)) {
            fs_plan
                .deletes
                .retain(|d| !rec.sub_dir_paths.contains(&d.path));
            skipped.insert(rec.dir_item);
            drop_item_delete_action(&mut actions, rec.dir_item);
            for sub_id in rec.sub_dir_items {
                skipped.insert(sub_id);
                drop_item_delete_action(&mut actions, sub_id);
            }
        }
    }

    fs_plan.moves = moves;
    fs_plan.attrs.retain(|a| !skipped.contains(&a.item));
    fs_plan.deletes.retain(|d| !skipped.contains(&d.item));
    fs_plan.houses.retain(|h| !skipped.contains(&h.item));
    fs_plan
        .delete_itemfiles
        .retain(|d| !skipped.contains(&d.item));
    fs_plan.itemdatas.retain(|d| !skipped.contains(&d.item));
    fs_plan.new_villas.retain(|v| {
        fs_plan
            .houses
            .iter()
            .any(|h| h.itemfile_path.starts_with(&v.path))
    });
    if check_space_after_dir {
        super::fs_operate::check_free_space(&mut fs_plan)?;
        check_fatal_issues(&fs_plan.issues)?;
    }
    super::fs_operate::check_index_targets(
        &fs_plan,
        &actions.iter().map(WriteAction::item).collect(),
    )?;

    if is_interactive {
        let mut asked = HashSet::new();
        for mkdir in &fs_plan.mkdirs {
            if asked.insert(mkdir.clone())
                && !prompt.ask_mkdir_confirmation(mkdir)?
            {
                return Ok(None);
            }
        }
        let mut asked_index = HashSet::new();
        let index_dirs = fs_plan
            .moves
            .iter()
            .map(|m| &m.index_dir)
            .chain(fs_plan.creates.iter().map(|c| &c.index_dir));
        for dir in index_dirs {
            if fs_plan.outside_index.contains(dir)
                && asked_index.insert(dir)
                && !prompt.ask_index_confirmation(dir)?
            {
                return Ok(None);
            }
        }
        let mut asked_villas = HashSet::new();
        for villa in &fs_plan.new_villas {
            if asked_villas.insert(villa.path.clone())
                && !prompt.ask_villa_confirmation(villa)?
            {
                return Ok(None);
            }
        }
    }

    let actions = sync_write_actions(actions, &skipped, options.skip_scope);

    let needs_prompt = is_interactive;

    if needs_prompt {
        let deleted_items = actions
            .iter()
            .filter(|a| match a {
                WriteAction::Delete { tags, .. } => tags.iter().any(|t| {
                    matches!(t, crate::edit::write::DeleteTarget::Type(tt) if tt.as_str() == "item_id")
                }),
                _ => false,
            })
            .count();
        let deleted_files =
            fs_plan.deletes.len() + fs_plan.delete_itemfiles.len();
        let housed_files = fs_plan.houses.len();
        let fs_ops = fs_plan.moves.len()
            + fs_plan.creates.len()
            + fs_plan.attrs.len()
            + fs_plan.itemdatas.len()
            + deleted_files
            + housed_files;
        let mut replaced_files: Vec<PathBuf> = fs_plan
            .moves
            .iter()
            .filter(|m| m.replaced_notice)
            .map(|m| m.from.clone())
            .chain(
                fs_plan
                    .replaced_files
                    .iter()
                    .filter(|(id, _)| !skipped.contains(id))
                    .map(|(_, p)| p.clone()),
            )
            .collect();
        replaced_files.sort();
        replaced_files.dedup();
        let is_registration = !item_edits.is_empty()
            && item_edits.iter().all(|(_, q)| q.is_none());
        let matched_items = if is_registration {
            item_edits
                .iter()
                .filter(|(i, _)| !i.id.is_stored() && !skipped.contains(&i.id))
                .count()
        } else {
            item_edits.len()
        };
        let moved_over = fs_plan
            .moves
            .iter()
            .filter(|m| m.overwrites)
            .map(|m| m.to.clone());
        let (emptied, filled): (Vec<&FsCreate>, Vec<&FsCreate>) = fs_plan
            .creates
            .iter()
            .filter(|c| c.overwrites)
            .partition(|c| c.is_empty_file());
        let created_over = filled.iter().map(|c| c.to.clone());
        let summary = ConfirmSummary {
            matched_items,
            fs_ops,
            tag_ops: count_tag_modifications(&actions, item_edits),
            deleted_items,
            deleted_files,
            housed_files,
            is_registration,
            skipped_types: notes.skipped_types,
            cast_info: notes.cast_info,
            replacing: notes.replacing,
            replaced_files,
            overwritten_files: moved_over.chain(created_over).collect(),
            emptied_files: emptied.iter().map(|c| c.to.clone()).collect(),
            type_changes: count_type_changes(&fs_plan.itemdatas),
        };
        if !prompt.ask_confirmation(&summary)? {
            return Ok(None);
        }
    }

    Ok(Some((fs_plan, actions)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfirmMode;
    use crate::ItemKind;
    use tempfile::tempdir;

    #[test]
    fn test_count_tag_modifications_counts_labels_of_unmaterialized_item() {
        use crate::edit::QueryType;
        use crate::types::{Intrinsic, ItemKind, Rank, Tags};
        let registry = crate::tag::TagRegistry::with_standard();
        let item = Item {
            id: ItemId::Volatile(0),
            item_kind: ItemKind::Tag,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags: Tags::new(),
            item_count: None,
        };
        let query = crate::edit::parse::parse_edit_query(
            "rank:100 memo:x",
            QueryType::Tag,
            &registry,
        )
        .unwrap();
        let folded = vec![WriteAction::Add {
            item: ItemId::Volatile(0),
            kind: ItemKind::Tag,
            tags: vec![
                TagOp::Append(TypedTag::new("name", "project:ttfm")),
                TagOp::Append(TypedTag::new("rank", "100")),
                TagOp::Append(TypedTag::new("memo", "x")),
            ],
        }];
        assert_eq!(count_tag_modifications(&folded, &[(item, Some(query))]), 2);
    }

    #[test]
    fn test_count_tag_modifications_excludes_replace_companion_delete() {
        let replace = |id: i64, label: &str| {
            vec![
                WriteAction::Delete {
                    item: ItemId::Stored(id),
                    kind: ItemKind::File,
                    tags: vec![DeleteTarget::Type(TagType::from("status"))],
                },
                WriteAction::Add {
                    item: ItemId::Stored(id),
                    kind: ItemKind::File,
                    tags: vec![TagOp::Replace(TypedTag::new("status", label))],
                },
            ]
        };
        let mut actions = replace(1, "done");
        actions.extend(replace(2, "done"));
        assert_eq!(count_tag_modifications(&actions, &[]), 2);

        let mut conflict = replace(1, "ttfm");
        conflict.insert(
            0,
            WriteAction::Delete {
                item: ItemId::Stored(1),
                kind: ItemKind::File,
                tags: vec![DeleteTarget::Type(TagType::from("status"))],
            },
        );
        assert_eq!(count_tag_modifications(&conflict, &[]), 1);

        let untag = vec![WriteAction::Delete {
            item: ItemId::Stored(1),
            kind: ItemKind::File,
            tags: vec![DeleteTarget::Type(TagType::from("project"))],
        }];
        assert_eq!(count_tag_modifications(&untag, &[]), 1);
    }

    #[test]
    fn test_next_serial_path() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("foo.txt");
        let reserved = ClaimedPaths::default();
        assert_eq!(
            next_serial_path(&p, &reserved),
            dir.path().join("foo_1.txt")
        );

        std::fs::write(dir.path().join("foo_1.txt"), "x").unwrap();
        assert_eq!(
            next_serial_path(&p, &reserved),
            dir.path().join("foo_2.txt")
        );
    }

    struct DummyPrompt;
    impl ConfirmPrompt for DummyPrompt {
        fn ask_confirmation(
            &mut self,
            _summary: &ConfirmSummary,
        ) -> Result<bool> {
            Ok(true)
        }
        fn ask_replace_resolution(
            &mut self,
            _item: &ItemId,
            _tag_type: &TagType,
            candidates: &[Label],
        ) -> Result<ReplaceChoice> {
            Ok(ReplaceChoice {
                label: candidates[0].clone(),
                for_all: false,
            })
        }
        fn ask_include_dir(
            &mut self,
            _: &[PathBuf],
        ) -> Result<IncludeDirChoice> {
            Ok(IncludeDirChoice::Cancel)
        }
        fn ask_conflict_resolution(
            &mut self,
            _item: &ItemId,
            _target: &Path,
            _conflict: TargetConflict,
        ) -> Result<ConflictChoice> {
            Ok(ConflictChoice::Abort)
        }
        fn ask_hardlink_resolution(
            &mut self,
            _item: &ItemId,
            _candidate_moves: &[FsMove],
        ) -> Result<HardlinkChoice> {
            Ok(HardlinkChoice::Abort)
        }
        fn ask_mkdir_confirmation(&mut self, _dir: &Path) -> Result<bool> {
            Ok(true)
        }
        fn ask_index_confirmation(&mut self, _: &Path) -> Result<bool> {
            Ok(true)
        }
        fn ask_villa_confirmation(&mut self, _: &PlannedVilla) -> Result<bool> {
            Ok(true)
        }
        fn ask_non_empty_dir_delete(
            &mut self,
            _: &ItemId,
            _: &Path,
            _: usize,
        ) -> Result<NonEmptyDirChoice> {
            Ok(NonEmptyDirChoice::Cancel)
        }
    }

    fn creation(item: ItemId, to: PathBuf, dir: &Path) -> FsCreate {
        FsCreate {
            item,
            source: super::super::fs_operate::CreateSource::empty(),
            to,
            slot: None,
            members: vec![],
            carried: vec![],
            user_type: Default::default(),
            index_dir: dir.to_path_buf(),
            overwrites: false,
            is_decal: false,
        }
    }

    fn targets<T: Placed>(entries: &[T]) -> Vec<String> {
        entries
            .iter()
            .map(|e| e.to().file_name().unwrap().to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn created_and_moved_files_share_one_conflict_state() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("existing.txt"), "e").unwrap();
        let mv = FsMove {
            item: ItemId::Stored(1),
            from: dir.path().join("a.txt"),
            to: dir.path().join("x.txt"),
            crossed: false,
            recode: Default::default(),
            index_dir: dir.path().to_path_buf(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        };
        let plan = FsPlan {
            moves: vec![mv],
            creates: vec![
                creation(
                    ItemId::new_volatile(),
                    dir.path().join("x.txt"),
                    dir.path(),
                ),
                creation(
                    ItemId::new_volatile(),
                    dir.path().join("existing.txt"),
                    dir.path(),
                ),
            ],
            ..FsPlan::default()
        };
        let serial =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::Serial);
        let (done, _) = confirm_with_prompt(
            plan,
            vec![],
            &[],
            &serial,
            None,
            &mut DummyPrompt,
        )
        .unwrap()
        .unwrap();
        assert_eq!(targets(&done.moves), ["x.txt"]);
        assert_eq!(targets(&done.creates), ["x_1.txt", "existing_1.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_at_the_target_is_a_conflict() {
        let dir = tempdir().unwrap();
        for name in ["x.txt", "x_1.txt"] {
            std::os::unix::fs::symlink(
                dir.path().join("missing"),
                dir.path().join(name),
            )
            .unwrap();
        }
        let resolve = |policy| {
            let created = creation(
                ItemId::new_volatile(),
                dir.path().join("x.txt"),
                dir.path(),
            );
            resolve_conflicts(
                vec![created],
                Some(policy),
                false,
                &mut DummyPrompt,
                &mut ConflictState::default(),
                &mut HashSet::new(),
            )
        };
        assert!(resolve(ConflictPolicy::Abort).is_err());
        assert!(resolve(ConflictPolicy::Skip).unwrap().is_empty());
        let serial = resolve(ConflictPolicy::Serial).unwrap();
        assert_eq!(targets(&serial), ["x_2.txt"]);
    }

    #[test]
    fn a_skipped_creation_takes_its_tags_along_in_either_scope() {
        for scope in [SkipScope::Item, SkipScope::FsOnly] {
            let dir = tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), "a").unwrap();
            let item = ItemId::new_volatile();
            let member = ItemId::new_volatile();
            let mut directory =
                creation(item, dir.path().join("a.txt"), dir.path());
            directory.members = vec![(PathBuf::from("in.txt"), member)];
            let plan = FsPlan {
                creates: vec![directory],
                ..FsPlan::default()
            };
            let actions = [item, member]
                .map(|item| WriteAction::Add {
                    item,
                    kind: ItemKind::File,
                    tags: vec![TagOp::Append(TypedTag::new("memo", "x"))],
                })
                .to_vec();
            let options = WriteOptions::noconfirm()
                .on_conflict(ConflictPolicy::Skip)
                .skip_scope(scope);
            let (done, actions) = confirm_with_prompt(
                plan,
                actions,
                &[],
                &options,
                None,
                &mut DummyPrompt,
            )
            .unwrap()
            .unwrap();
            assert!(done.creates.is_empty() && actions.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_target_is_overwritten_once_and_never_while_it_is_used() {
        use super::super::fs_operate::CreateSource;
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let p = |name: &str| base.join(name);
        for name in ["a", "b", "taken", "real", "dir/x"] {
            std::fs::create_dir_all(p(name).parent().unwrap()).unwrap();
            std::fs::write(p(name), name).unwrap();
        }
        std::os::unix::fs::symlink(&base, p("alias")).unwrap();
        std::os::unix::fs::symlink(p("real"), p("link")).unwrap();
        // Stands for another spelling on a case-insensitive file system.
        std::fs::hard_link(p("taken"), p("TAKEN")).unwrap();
        let mv = |from: &str, to: &str| FsMove {
            item: ItemId::new_volatile(),
            from: p(from),
            to: p(to),
            ..a_move(&base)
        };
        let copy = |from: &str, to: &str| FsCreate {
            source: CreateSource::Copy(p(from)),
            ..creation(ItemId::new_volatile(), p(to), &base)
        };
        let moves = |moves: Vec<FsMove>| FsPlan {
            moves,
            ..FsPlan::default()
        };
        let creates = |creates: Vec<FsCreate>| FsPlan {
            creates,
            ..FsPlan::default()
        };
        let options =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::Overwrite);
        let confirm = |plan: FsPlan| {
            let prompt = &mut DummyPrompt;
            confirm_with_prompt(plan, vec![], &[], &options, None, prompt)
        };

        let (done, _) =
            confirm(moves(vec![mv("a", "taken")])).unwrap().unwrap();
        assert!(done.moves[0].overwrites);
        let (done, _) =
            confirm(creates(vec![copy("a", "taken"), copy("a", "new")]))
                .unwrap()
                .unwrap();
        let overwrites: Vec<bool> =
            done.creates.iter().map(|c| c.overwrites).collect();
        assert_eq!(overwrites, [true, false]);

        let duplicate = "duplicates another target";
        let used = "already exists and is used by this edit";
        let refused = "cannot be overwritten";
        for (i, (plan, text)) in [
            (moves(vec![mv("a", "taken"), mv("b", "taken")]), duplicate),
            (
                moves(vec![mv("a", "taken"), mv("b", "alias/taken")]),
                duplicate,
            ),
            (moves(vec![mv("a", "taken"), mv("b", "TAKEN")]), duplicate),
            (moves(vec![mv("a", "TAKEN"), mv("taken", "new")]), used),
            (moves(vec![mv("a", "dir/x"), mv("dir", "new")]), used),
            (moves(vec![mv("a", "dir")]), refused),
            (creates(vec![copy("a", "b"), copy("b", "new")]), used),
            (creates(vec![copy("a", "real"), copy("link", "new")]), used),
        ]
        .into_iter()
        .enumerate()
        {
            let err = confirm(plan).err().unwrap().to_string();
            assert!(err.contains(text), "{i}: {err}");
        }
    }

    #[test]
    fn the_last_answer_for_all_wins() {
        let dir = tempdir().unwrap();
        let p = |name: &str| dir.path().join(name);
        for name in ["a", "b", "c", "to1", "dir/x", "to2"] {
            std::fs::create_dir_all(p(name).parent().unwrap()).unwrap();
            std::fs::write(p(name), name).unwrap();
        }
        for (answers, done) in [
            ("7\n4\ny\n", vec!["to1"]),
            ("7\n2\ny\n", vec!["to1", "to2"]),
        ] {
            let moves = [("a", "to1"), ("b", "dir"), ("c", "to2")]
                .map(|(from, to)| FsMove {
                    item: ItemId::new_volatile(),
                    from: p(from),
                    to: p(to),
                    ..a_move(dir.path())
                })
                .to_vec();
            let plan = FsPlan {
                moves,
                ..FsPlan::default()
            };
            let mut output = Vec::new();
            let mut prompt = IoConfirmPrompt {
                input: &mut std::io::Cursor::new(answers),
                output: &mut output,
            };
            let options =
                WriteOptions::interactive().on_confirm(ConfirmMode::Always);
            let (plan, _) = confirm_with_prompt(
                plan,
                vec![],
                &[],
                &options,
                None,
                &mut prompt,
            )
            .unwrap()
            .unwrap();
            assert_eq!(targets(&plan.moves), done);
            let asked = String::from_utf8(output).unwrap();
            assert_eq!(asked.matches("Conflict for item").count(), 2);
        }
    }

    fn a_move(dir: &Path) -> FsMove {
        FsMove {
            item: ItemId::Stored(1),
            from: dir.join("from"),
            to: dir.join("to"),
            crossed: false,
            recode: Default::default(),
            index_dir: dir.to_path_buf(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        }
    }

    #[test]
    fn test_resolve_conflicts_serial() {
        let dir = tempdir().unwrap();
        let from = dir.path().join("a.txt");
        let to = dir.path().join("b.txt");
        std::fs::write(&to, "exists").unwrap();

        let moves = vec![FsMove {
            item: ItemId::Stored(1),
            from: from.clone(),
            to: to.clone(),
            crossed: false,
            recode: Default::default(),
            index_dir: dir.path().to_path_buf(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        }];
        let mut skipped = HashSet::new();
        let mut prompt = DummyPrompt;
        let res = resolve_conflicts(
            moves,
            Some(ConflictPolicy::Serial),
            false,
            &mut prompt,
            &mut ConflictState::default(),
            &mut skipped,
        )
        .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].to, dir.path().join("b_1.txt"));
        assert_eq!(res[0].index_dir, dir.path());
        assert!(skipped.is_empty());
    }

    #[test]
    fn test_resolve_conflicts_skip() {
        let dir = tempdir().unwrap();
        let from = dir.path().join("a.txt");
        let to = dir.path().join("b.txt");
        std::fs::write(&to, "exists").unwrap();

        let moves = vec![FsMove {
            item: ItemId::Stored(1),
            from,
            to,
            crossed: false,
            recode: Default::default(),
            index_dir: dir.path().to_path_buf(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        }];
        let mut skipped = HashSet::new();
        let mut prompt = DummyPrompt;
        let res = resolve_conflicts(
            moves,
            Some(ConflictPolicy::Skip),
            false,
            &mut prompt,
            &mut ConflictState::default(),
            &mut skipped,
        )
        .unwrap();
        assert_eq!(res.len(), 0);
        assert!(skipped.contains(&ItemId::Stored(1)));
    }

    #[test]
    fn test_resolve_conflicts_abort() {
        let dir = tempdir().unwrap();
        let from = dir.path().join("a.txt");
        let to = dir.path().join("b.txt");
        std::fs::write(&to, "exists").unwrap();

        let moves = vec![FsMove {
            item: ItemId::Stored(1),
            from,
            to,
            crossed: false,
            recode: Default::default(),
            index_dir: dir.path().to_path_buf(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        }];
        let mut skipped = HashSet::new();
        let mut prompt = DummyPrompt;
        let res = resolve_conflicts(
            moves,
            Some(ConflictPolicy::Abort),
            false,
            &mut prompt,
            &mut ConflictState::default(),
            &mut skipped,
        );
        assert!(res.is_err());
    }

    #[test]
    fn test_resolve_hardlinks_all_and_skip() {
        let p1 = PathBuf::from("/a/1.txt");
        let p2 = PathBuf::from("/a/2.txt");
        let cand = vec![
            FsMove {
                item: ItemId::Stored(1),
                from: p1.clone(),
                to: PathBuf::from("/b/1.txt"),
                crossed: false,
                recode: Default::default(),
                index_dir: PathBuf::from("/b"),
                is_itemfile_restore: false,
                clears_user_itemfile_type: false,
                needs_rebind: false,
                replaced_notice: false,
                rebind_target: None,
                overwrites: false,
            },
            FsMove {
                item: ItemId::Stored(1),
                from: p2.clone(),
                to: PathBuf::from("/b/2.txt"),
                crossed: false,
                recode: Default::default(),
                index_dir: PathBuf::from("/b"),
                is_itemfile_restore: false,
                clears_user_itemfile_type: false,
                needs_rebind: false,
                replaced_notice: false,
                rebind_target: None,
                overwrites: false,
            },
        ];
        let issues = vec![FsIssue::MultipleLocations(
            ItemId::Stored(1),
            vec![p1, p2],
            cand,
        )];

        let mut skipped = HashSet::new();
        let mut mkdirs = Vec::new();
        let mut prompt = DummyPrompt;
        let moves = resolve_hardlinks(
            Vec::new(),
            &issues,
            Some(HardlinkPolicy::All),
            false,
            &mut prompt,
            &mut skipped,
            &mut mkdirs,
        )
        .unwrap();
        assert_eq!(moves.len(), 2);
        assert!(skipped.is_empty());

        let mut skipped_skip = HashSet::new();
        let mut mkdirs_skip = Vec::new();
        let moves_skip = resolve_hardlinks(
            Vec::new(),
            &issues,
            Some(HardlinkPolicy::Skip),
            false,
            &mut prompt,
            &mut skipped_skip,
            &mut mkdirs_skip,
        )
        .unwrap();
        assert_eq!(moves_skip.len(), 0);
        assert!(skipped_skip.contains(&ItemId::Stored(1)));
    }

    #[test]
    fn test_sync_write_actions_item_vs_fsonly() {
        let mut skipped = HashSet::new();
        skipped.insert(ItemId::Stored(1));

        let actions = vec![
            WriteAction::Add {
                item: ItemId::Stored(1),
                kind: ItemKind::File,
                tags: Vec::new(),
            },
            WriteAction::Add {
                item: ItemId::Stored(2),
                kind: ItemKind::File,
                tags: Vec::new(),
            },
        ];

        let item_synced =
            sync_write_actions(actions.clone(), &skipped, SkipScope::Item);
        assert_eq!(item_synced.len(), 1);

        let fs_synced =
            sync_write_actions(actions, &skipped, SkipScope::FsOnly);
        assert_eq!(fs_synced.len(), 2);
    }

    #[test]
    fn test_confirm_with_io_prompt_yes_and_no() {
        let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);

        // yes
        let mut input_yes = std::io::Cursor::new(b"y\n");
        let mut output_yes = Vec::new();
        let res_yes = confirm_with_io(
            FsPlan::default(),
            Vec::new(),
            &[],
            &opts,
            &mut input_yes,
            &mut output_yes,
        )
        .unwrap();
        assert!(res_yes.is_some());

        // no
        let mut input_no = std::io::Cursor::new(b"n\n");
        let mut output_no = Vec::new();
        let res_no = confirm_with_io(
            FsPlan::default(),
            Vec::new(),
            &[],
            &opts,
            &mut input_no,
            &mut output_no,
        )
        .unwrap();
        assert!(res_no.is_none());
    }

    #[test]
    fn test_confirm_summary_display() {
        let summary = ConfirmSummary {
            matched_items: 3,
            fs_ops: 2,
            tag_ops: 5,
            deleted_items: 0,
            deleted_files: 0,
            housed_files: 0,
            is_registration: false,
            skipped_types: Vec::new(),
            cast_info: None,
            replacing: None,
            replaced_files: Vec::new(),
            overwritten_files: vec![],
            emptied_files: vec![],
            type_changes: Vec::new(),
        };
        assert_eq!(
            summary.to_string(),
            "Matched: 3 items (2 file operations, 5 tag modifications)"
        );

        let cast_summary = ConfirmSummary {
            matched_items: 1,
            fs_ops: 0,
            tag_ops: 1,
            deleted_items: 0,
            deleted_files: 0,
            housed_files: 0,
            is_registration: false,
            skipped_types: Vec::new(),
            cast_info: Some(CastSummary {
                tag_type: TagType::from("score"),
                from_type: crate::types::BiticalType::String,
                to_type: crate::types::BiticalType::Integer,
                count: 10,
            }),
            replacing: None,
            replaced_files: Vec::new(),
            overwritten_files: vec![],
            emptied_files: vec![],
            type_changes: Vec::new(),
        };
        assert!(cast_summary.to_string().contains(
            "Converting 10 item(s) of type 'score' from string to integer"
        ));
    }

    #[test]
    fn test_confirm_summary_display_warns_deleted_files() {
        let summary = ConfirmSummary {
            matched_items: 2,
            fs_ops: 2,
            tag_ops: 0,
            deleted_items: 0,
            deleted_files: 2,
            housed_files: 0,
            is_registration: false,
            skipped_types: Vec::new(),
            cast_info: None,
            replacing: None,
            replaced_files: Vec::new(),
            overwritten_files: vec![],
            emptied_files: vec![],
            type_changes: Vec::new(),
        };
        assert_eq!(
            summary.to_string(),
            "Matched: 2 items (2 file operations, 0 tag modifications) [WARNING: 2 files will be deleted]"
        );

        let housed_summary = ConfirmSummary {
            matched_items: 1,
            fs_ops: 1,
            tag_ops: 0,
            deleted_items: 0,
            deleted_files: 0,
            housed_files: 1,
            is_registration: false,
            skipped_types: Vec::new(),
            cast_info: None,
            replacing: None,
            replaced_files: Vec::new(),
            overwritten_files: vec![],
            emptied_files: vec![],
            type_changes: Vec::new(),
        };
        assert!(housed_summary
            .to_string()
            .contains("[WARNING: 1 files will be housed into itemfile]"));
        assert!(housed_summary
            .to_string()
            .contains("physical files are not deleted"));
    }

    #[derive(Default)]
    struct CountingPrompt {
        pub mkdir_count: usize,
        pub index_count: usize,
        pub villa_count: usize,
        pub villa_answer: Option<bool>,
        pub dir_choice: Option<NonEmptyDirChoice>,
        pub replace_count: usize,
        pub replace_pick_idx: usize,
    }
    impl ConfirmPrompt for CountingPrompt {
        fn ask_confirmation(&mut self, _: &ConfirmSummary) -> Result<bool> {
            Ok(true)
        }
        fn ask_replace_resolution(
            &mut self,
            _: &ItemId,
            _: &TagType,
            c: &[Label],
        ) -> Result<ReplaceChoice> {
            self.replace_count += 1;
            let idx = self.replace_pick_idx.min(c.len().saturating_sub(1));
            Ok(ReplaceChoice {
                label: c[idx].clone(),
                for_all: false,
            })
        }
        fn ask_include_dir(
            &mut self,
            _: &[PathBuf],
        ) -> Result<IncludeDirChoice> {
            Ok(IncludeDirChoice::Cancel)
        }
        fn ask_conflict_resolution(
            &mut self,
            _: &ItemId,
            _: &Path,
            _: TargetConflict,
        ) -> Result<ConflictChoice> {
            Ok(ConflictChoice::Abort)
        }
        fn ask_hardlink_resolution(
            &mut self,
            _: &ItemId,
            _: &[FsMove],
        ) -> Result<HardlinkChoice> {
            Ok(HardlinkChoice::Abort)
        }
        fn ask_mkdir_confirmation(&mut self, _: &Path) -> Result<bool> {
            self.mkdir_count += 1;
            Ok(true)
        }
        fn ask_index_confirmation(&mut self, _: &Path) -> Result<bool> {
            self.index_count += 1;
            Ok(true)
        }
        fn ask_villa_confirmation(&mut self, _: &PlannedVilla) -> Result<bool> {
            self.villa_count += 1;
            Ok(self.villa_answer.unwrap_or(true))
        }
        fn ask_non_empty_dir_delete(
            &mut self,
            _: &ItemId,
            _: &Path,
            _: usize,
        ) -> Result<NonEmptyDirChoice> {
            Ok(self.dir_choice.unwrap_or(NonEmptyDirChoice::Cancel))
        }
    }

    #[test]
    fn test_mkdir_confirmation_deduplicates_prompts() {
        let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
        let same_dir = PathBuf::from("/tmp/some_new_dir");
        let fs_plan = FsPlan {
            mkdirs: vec![same_dir.clone(), same_dir.clone(), same_dir.clone()],
            ..FsPlan::default()
        };
        let mut prompt = CountingPrompt::default();
        let res =
            confirm_with_prompt(fs_plan, vec![], &[], &opts, None, &mut prompt)
                .unwrap();
        assert!(res.is_some());
        assert_eq!(prompt.mkdir_count, 1);
    }

    #[test]
    fn test_index_confirmation_is_asked_once_per_directory_besides_mkdir() {
        let opts = WriteOptions::interactive().on_confirm(ConfirmMode::Always);
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let new_dir = base.join("new");
        let mv = |name: &str, id: i64| FsMove {
            item: ItemId::Stored(id),
            from: base.join(name),
            to: new_dir.join(name),
            crossed: false,
            recode: Default::default(),
            index_dir: new_dir.clone(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: false,
            rebind_target: None,
            overwrites: false,
        };
        let fs_plan = FsPlan {
            moves: vec![mv("a.txt", 1), mv("b.txt", 2)],
            mkdirs: vec![new_dir.clone()],
            outside_index: HashSet::from([new_dir.clone()]),
            ..FsPlan::default()
        };
        let mut prompt = CountingPrompt::default();
        confirm_with_prompt(fs_plan, vec![], &[], &opts, None, &mut prompt)
            .unwrap();
        assert_eq!(prompt.mkdir_count, 1);
        assert_eq!(prompt.index_count, 1);
    }

    #[test]
    fn test_ask_replace_resolution_reprompts_on_invalid_input() {
        use std::io::Cursor;
        let mut input = Cursor::new(b"zz\n0\n9\n2\n");
        let mut output = Vec::new();
        let mut prompter = IoConfirmPrompt {
            input: &mut input,
            output: &mut output,
        };
        let candidates = vec![Label::from("a"), Label::from("b")];
        let res = prompter
            .ask_replace_resolution(
                &ItemId::Stored(1),
                &TagType::from("status"),
                &candidates,
            )
            .unwrap();
        assert_eq!(res.label, Label::from("b"));
        assert!(!res.for_all);
        let out_str = String::from_utf8(output).unwrap();
        assert!(out_str.contains("Invalid choice"));
    }

    #[test]
    fn include_dir_prompt_reads_three_choices() {
        use std::io::Cursor;
        for (text, choice) in [
            ("1\n", IncludeDirChoice::Recursive),
            ("2\n", IncludeDirChoice::Files),
            ("\n", IncludeDirChoice::Cancel),
        ] {
            let mut input = Cursor::new(text.as_bytes().to_vec());
            let mut output = Vec::new();
            let mut prompter = IoConfirmPrompt {
                input: &mut input,
                output: &mut output,
            };
            assert_eq!(
                prompter.ask_include_dir(&["/d".into()]).unwrap(),
                choice
            );
        }
    }

    #[test]
    fn test_ask_replace_resolution_fails_on_eof() {
        use std::io::Cursor;
        let mut input = Cursor::new(b"");
        let mut output = Vec::new();
        let mut prompter = IoConfirmPrompt {
            input: &mut input,
            output: &mut output,
        };
        let candidates = vec![Label::from("a")];
        assert!(prompter
            .ask_replace_resolution(
                &ItemId::Stored(1),
                &TagType::from("status"),
                &candidates,
            )
            .is_err());
    }

    fn summary_fixture() -> ConfirmSummary {
        ConfirmSummary {
            matched_items: 1,
            fs_ops: 0,
            tag_ops: 2,
            deleted_items: 0,
            deleted_files: 0,
            housed_files: 0,
            is_registration: false,
            skipped_types: Vec::new(),
            cast_info: None,
            replacing: None,
            replaced_files: Vec::new(),
            overwritten_files: vec![],
            emptied_files: vec![],
            type_changes: Vec::new(),
        }
    }

    #[test]
    fn summary_displays_single_and_multiple_replaced_files() {
        let one = ConfirmSummary {
            replaced_files: vec![PathBuf::from("/dir/a.txt")],
            ..summary_fixture()
        };
        assert!(one
            .to_string()
            .contains("[WARNING: file replaced since last index: /dir/a.txt]"));

        let many = ConfirmSummary {
            replaced_files: vec![
                PathBuf::from("/dir/a.txt"),
                PathBuf::from("/dir/b.txt"),
                PathBuf::from("/dir/c.txt"),
            ],
            ..summary_fixture()
        };
        assert!(many.to_string().contains(
            "[WARNING: 3 files replaced since last index: \
             /dir/a.txt and 2 more]"
        ));
    }

    #[test]
    fn skipped_move_is_excluded_from_replaced_files_notice() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let existing = dir.path().join("b.txt");
        std::fs::write(&a, "src").unwrap();
        std::fs::write(&existing, "dst").unwrap();
        let mv = FsMove {
            item: ItemId::Stored(1),
            from: a,
            to: existing,
            crossed: false,
            recode: Default::default(),
            index_dir: dir.path().to_path_buf(),
            is_itemfile_restore: false,
            clears_user_itemfile_type: false,
            needs_rebind: false,
            replaced_notice: true,
            rebind_target: None,
            overwrites: false,
        };
        let opts = WriteOptions::noconfirm()
            .on_confirm(ConfirmMode::Always)
            .on_conflict(ConflictPolicy::Skip);
        struct CapturePrompt {
            seen: Option<ConfirmSummary>,
        }
        impl ConfirmPrompt for CapturePrompt {
            fn ask_confirmation(
                &mut self,
                summary: &ConfirmSummary,
            ) -> Result<bool> {
                self.seen = Some(summary.clone());
                Ok(false)
            }
            fn ask_replace_resolution(
                &mut self,
                _: &ItemId,
                _: &TagType,
                candidates: &[Label],
            ) -> Result<ReplaceChoice> {
                Ok(ReplaceChoice {
                    label: candidates[0].clone(),
                    for_all: false,
                })
            }
            fn ask_conflict_resolution(
                &mut self,
                _: &ItemId,
                _: &Path,
                _: TargetConflict,
            ) -> Result<ConflictChoice> {
                Ok(ConflictChoice::Skip)
            }
            fn ask_hardlink_resolution(
                &mut self,
                _: &ItemId,
                _: &[FsMove],
            ) -> Result<HardlinkChoice> {
                Ok(HardlinkChoice::Abort)
            }
            fn ask_mkdir_confirmation(&mut self, _: &Path) -> Result<bool> {
                Ok(true)
            }
            fn ask_index_confirmation(&mut self, _: &Path) -> Result<bool> {
                Ok(true)
            }
            fn ask_villa_confirmation(
                &mut self,
                _: &PlannedVilla,
            ) -> Result<bool> {
                Ok(true)
            }
            fn ask_non_empty_dir_delete(
                &mut self,
                _: &ItemId,
                _: &Path,
                _: usize,
            ) -> Result<NonEmptyDirChoice> {
                Ok(NonEmptyDirChoice::Cancel)
            }
            fn ask_include_dir(
                &mut self,
                _: &[PathBuf],
            ) -> Result<IncludeDirChoice> {
                Ok(IncludeDirChoice::Cancel)
            }
        }
        let mut prompt = CapturePrompt { seen: None };
        let res = confirm_with_prompt(
            FsPlan {
                moves: vec![mv],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &opts,
            None,
            &mut prompt,
        )
        .unwrap();
        assert!(res.is_none());
        assert!(prompt.seen.unwrap().replaced_files.is_empty());
    }

    fn name(label: &str) -> TypedTag {
        TypedTag::new("name", label)
    }

    fn prompt() -> DummyPrompt {
        DummyPrompt
    }

    #[test]
    fn summary_leads_with_old_new_and_target() {
        let summary = ConfirmSummary {
            replacing: Some(ReplaceSummary {
                old: "project:A & status:wip".into(),
                new: "status:done".into(),
                target: "status:wip".into(),
            }),
            ..summary_fixture()
        };
        assert!(summary.to_string().starts_with(
            "Replace project:A & status:wip → status:done\nTarget: status:wip\n"
        ));
    }

    #[test]
    fn skipped_item_loses_its_deletions_in_either_scope() {
        let fs_plan = || FsPlan {
            deletes: vec![
                FsDelete {
                    item: ItemId::Stored(1),
                    path: PathBuf::from("/a"),
                    is_itemfile: false,
                },
                FsDelete {
                    item: ItemId::Stored(2),
                    path: PathBuf::from("/b"),
                    is_itemfile: false,
                },
            ],
            ..FsPlan::default()
        };
        let conflict = || {
            vec![WriteAction::Add {
                item: ItemId::Stored(1),
                kind: ItemKind::File,
                tags: vec![
                    TagOp::Replace(name("x")),
                    TagOp::Replace(name("y")),
                ],
            }]
        };
        for scope in [SkipScope::Item, SkipScope::FsOnly] {
            let opts = WriteOptions::noconfirm()
                .on_conflict(ConflictPolicy::Skip)
                .skip_scope(scope);
            let (plan, _) = confirm_with_prompt(
                fs_plan(),
                conflict(),
                &[],
                &opts,
                None,
                &mut prompt(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                plan.deletes.iter().map(|d| d.item).collect::<Vec<_>>(),
                [ItemId::Stored(2)]
            );
        }
    }

    #[test]
    fn test_resolve_housing_names_policies_and_preset() {
        let make_house = |id: i64, names: &[&str]| FsHouse {
            item: ItemId::Stored(id),
            real_path: PathBuf::from(format!("/{id}")),
            symlinks: Vec::new(),
            itemfile_path: PathBuf::from(format!(
                "/home/itemfile/{id}/{}",
                names.first().copied().unwrap_or("file")
            )),
            crossed: false,
            candidate_names: names.iter().map(|s| s.to_string()).collect(),
            resolved_name: None,
        };
        let opts_first =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::First);
        let plan = FsPlan {
            houses: vec![
                make_house(1, &["only.txt"]),
                make_house(2, &["a.txt", "b.txt"]),
            ],
            ..FsPlan::default()
        };
        let (res_plan, _) = confirm_with_prompt(
            plan,
            vec![],
            &[],
            &opts_first,
            None,
            &mut DummyPrompt,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            res_plan.houses[0].resolved_name.as_deref(),
            Some("only.txt")
        );
        assert_eq!(res_plan.houses[1].resolved_name.as_deref(), Some("a.txt"));

        let opts_skip =
            WriteOptions::noconfirm().on_conflict(ConflictPolicy::Skip);
        let (skip_plan, _) = confirm_with_prompt(
            FsPlan {
                houses: vec![make_house(2, &["a.txt", "b.txt"])],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &opts_skip,
            None,
            &mut DummyPrompt,
        )
        .unwrap()
        .unwrap();
        assert!(skip_plan.houses.is_empty());

        let mut tags = crate::types::Tags::new();
        tags.push(TypedTag::new(SType::Name, "keep"), Origin::User);
        let preset_item = Item {
            id: ItemId::Stored(3),
            item_kind: crate::ItemKind::File,
            representative: vec![].into(),
            rank: crate::types::Rank::default(),
            intrinsic: crate::types::Intrinsic::default(),
            tags,
            item_count: None,
        };
        let mut p = CountingPrompt::default();
        let (preset_plan, _) = confirm_with_prompt(
            FsPlan {
                houses: vec![make_house(3, &["a.txt", "b.txt"])],
                ..FsPlan::default()
            },
            vec![],
            &[(preset_item, None)],
            &WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            None,
            &mut p,
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.replace_count, 0);
        assert_eq!(preset_plan.houses[0].resolved_name, None);

        let mut pick_second = CountingPrompt {
            replace_pick_idx: 1,
            ..Default::default()
        };
        let (picked_plan, _) = confirm_with_prompt(
            FsPlan {
                houses: vec![make_house(4, &["a.txt", "b.txt"])],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            None,
            &mut pick_second,
        )
        .unwrap()
        .unwrap();
        assert_eq!(pick_second.replace_count, 1);
        assert_eq!(
            picked_plan.houses[0].itemfile_path,
            PathBuf::from("/home/itemfile/4/b.txt")
        );
    }

    #[test]
    fn test_villa_confirmation_dedups_and_aborts_on_reject() {
        let villa = PlannedVilla {
            path: PathBuf::from("/mnt/usb/.ttfm_villa"),
            drive_root: PathBuf::from("/mnt/usb"),
            fallback_from_root: false,
        };
        let make_house = |id: i64| FsHouse {
            item: ItemId::Stored(id),
            real_path: PathBuf::from(format!("/mnt/usb/{id}.txt")),
            symlinks: Vec::new(),
            itemfile_path: PathBuf::from(format!(
                "/mnt/usb/.ttfm_villa/itemfile/{id}/{id}.txt"
            )),
            crossed: false,
            candidate_names: vec![format!("{id}.txt")],
            resolved_name: None,
        };
        let mut accept = CountingPrompt::default();
        let res = confirm_with_prompt(
            FsPlan {
                houses: vec![make_house(1), make_house(2)],
                new_villas: vec![villa.clone(), villa.clone()],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            None,
            &mut accept,
        )
        .unwrap();
        assert!(res.is_some());
        assert_eq!(accept.villa_count, 1);

        let mut reject = CountingPrompt {
            villa_answer: Some(false),
            ..Default::default()
        };
        let res2 = confirm_with_prompt(
            FsPlan {
                houses: vec![make_house(1)],
                new_villas: vec![villa],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            None,
            &mut reject,
        )
        .unwrap();
        assert!(res2.is_none());
    }

    #[test]
    fn test_resolve_non_empty_dir_deletes_non_interactive_and_choices() {
        let dir_plan = || NonEmptyDirPlan {
            dir_item: ItemId::Stored(10),
            dir_path: PathBuf::from("/d"),
            all_delete_items: vec![ItemId::Stored(10), ItemId::Stored(11)],
            all_delete_paths: vec![
                PathBuf::from("/d/c.txt"),
                PathBuf::from("/d"),
            ],
            sub_dir_items: vec![],
            sub_dir_paths: vec![PathBuf::from("/d")],
            descendants: vec![super::super::fs_operate::DescendantFile {
                item: ItemId::Stored(11),
                symlinks: Vec::new(),
                real_path: Some(PathBuf::from("/d/c.txt")),
                all_in_dir_paths: vec![PathBuf::from("/d/c.txt")],
                has_outside_links: false,
                itemfile_dest: Some(crate::itemfile::ItemfileDest {
                    path: PathBuf::from("/tmp/home/itemfile/11.itemfile"),
                    new_villa: None,
                }),
                candidate_names: vec!["c.txt".to_string()],
                has_user_name: false,
            }],
            planned_villas: Vec::new(),
        };

        assert!(confirm_with_prompt(
            FsPlan {
                non_empty_dirs: vec![dir_plan()],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &WriteOptions::noconfirm(),
            None,
            &mut DummyPrompt,
        )
        .is_err());

        let mut del_prompt = CountingPrompt {
            dir_choice: Some(NonEmptyDirChoice::DeleteAll),
            ..Default::default()
        };
        let (p, a) = confirm_with_prompt(
            FsPlan {
                non_empty_dirs: vec![dir_plan()],
                ..FsPlan::default()
            },
            vec![],
            &[],
            &WriteOptions::interactive().on_confirm(ConfirmMode::Always),
            None,
            &mut del_prompt,
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.deletes.len(), 2);
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn test_io_prompt_ask_villa_confirmation_warns_before_prompt_on_fallback() {
        let villa = PlannedVilla {
            path: PathBuf::from("/mnt/usb/work/.ttfm_villa"),
            drive_root: PathBuf::from("/mnt/usb"),
            fallback_from_root: true,
        };
        let mut input = std::io::Cursor::new(b"n\n");
        let mut output = Vec::new();
        let mut prompt = IoConfirmPrompt {
            input: &mut input,
            output: &mut output,
        };
        assert!(!prompt.ask_villa_confirmation(&villa).unwrap());
        let text = String::from_utf8(output).unwrap();
        let warn_pos = text.find("falling back to").unwrap();
        let ask_pos = text.find("[y/N]").unwrap();
        assert!(warn_pos < ask_pos);
    }

    #[test]
    fn test_confirm_merges_dir_planned_villas_skips_parent_and_attrs() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("a.txt");
        std::fs::write(&f1, "x").unwrap();
        let villa = PlannedVilla {
            path: PathBuf::from("/mnt/usb/.ttfm_villa"),
            drive_root: PathBuf::from("/mnt/usb"),
            fallback_from_root: false,
        };
        let d_plan = NonEmptyDirPlan {
            dir_item: ItemId::Stored(10),
            dir_path: PathBuf::from("/mnt/usb/d"),
            all_delete_items: vec![ItemId::Stored(10), ItemId::Stored(11)],
            all_delete_paths: vec![
                PathBuf::from("/mnt/usb/d/a.txt"),
                PathBuf::from("/mnt/usb/d"),
            ],
            sub_dir_items: vec![],
            sub_dir_paths: vec![PathBuf::from("/mnt/usb/d")],
            descendants: vec![super::super::fs_operate::DescendantFile {
                item: ItemId::Stored(11),
                symlinks: Vec::new(),
                real_path: Some(f1.clone()),
                all_in_dir_paths: vec![
                    PathBuf::from("/mnt/usb/d/a.txt"),
                    PathBuf::from("/mnt/usb/d/b.txt"),
                ],
                has_outside_links: false,
                itemfile_dest: Some(crate::itemfile::ItemfileDest {
                    path: PathBuf::from(
                        "/mnt/usb/.ttfm_villa/itemfile/11/a.txt",
                    ),
                    new_villa: Some(villa.clone()),
                }),
                candidate_names: vec!["a.txt".to_string(), "b.txt".to_string()],
                has_user_name: false,
            }],
            planned_villas: vec![villa],
        };
        let mut p_dir = CountingPrompt {
            dir_choice: Some(NonEmptyDirChoice::HouseFilesAndDeleteDir),
            ..Default::default()
        };
        let attr_skipped = ItemId::Stored(99);
        let conflict_target = dir.path().join("existing.txt");
        std::fs::write(&conflict_target, "busy").unwrap();
        let src = dir.path().join("src.txt");
        std::fs::write(&src, "src").unwrap();
        let (plan, actions) = confirm_with_prompt(
            FsPlan {
                moves: vec![FsMove {
                    item: attr_skipped,
                    from: src,
                    to: conflict_target,
                    crossed: false,
                    recode: Default::default(),
                    index_dir: dir.path().to_path_buf(),
                    is_itemfile_restore: false,
                    clears_user_itemfile_type: false,
                    needs_rebind: false,
                    replaced_notice: false,
                    rebind_target: None,
                    overwrites: false,
                }],
                attrs: vec![super::super::fs_operate::FsAttr {
                    item: attr_skipped,
                    from: f1,
                    attr: crate::tag::FileAttr::Mtime(
                        crate::types::FileTimestamp(100),
                    ),
                    is_itemfile: false,
                }],
                non_empty_dirs: vec![d_plan],
                ..FsPlan::default()
            },
            vec![WriteAction::Delete {
                item: ItemId::Stored(10),
                kind: ItemKind::File,
                tags: vec![DeleteTarget::Type(TagType::Base(SType::ItemId))],
            }],
            &[],
            &WriteOptions::interactive()
                .on_confirm(ConfirmMode::Always)
                .on_conflict(ConflictPolicy::Skip),
            None,
            &mut p_dir,
        )
        .unwrap()
        .unwrap();
        // Child skipped due to multiple filenames + ConflictPolicy::Skip -> dir delete & actions dropped
        assert!(plan.houses.is_empty());
        assert!(plan.deletes.is_empty());
        assert!(plan.new_villas.is_empty());
        assert!(actions.is_empty());
        // L-5: skipped item's attrs dropped too
        assert!(plan.attrs.is_empty());
    }

    #[test]
    fn choose_replace_label_error_avoids_capture_expansion_wording() {
        let mut cache = HashMap::new();
        let mut prompt = DummyPrompt;
        let err = choose_replace_label(
            &ItemId::Stored(1),
            &TagType::from("status"),
            &[Label::from("a"), Label::from("b")],
            Some(ConflictPolicy::Abort),
            false,
            &mut prompt,
            &mut cache,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("multiple distinct candidate values"), "{err}");
        assert!(!err.contains("capture expansion"), "{err}");
    }
}
