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

use super::confirm::{ConfirmPrompt, IncludeDirChoice, SummaryNotes};
use super::fs_operate::{
    self, collect_dir_disk_entries, is_non_symlink, CreateRequest,
    CreateSource, Place,
};
use super::modify::{self, ResolvedNode};
use super::new_item::{blank, node_of};
use super::new_target::{provisional_name, NewTarget};
use super::parse::{EditQuery, EditQueryLeaf};
use super::search_and_apply_captures::{
    materialise_leaf, search_with_captures, Captured,
};
use super::to_query::ToQuery;
use super::type_query::TypeQuery;
use super::{
    EditResponse, IncludeDirPolicy, PlanOutcome, PreparedPlan, QueryType,
    WriteOptions,
};
use crate::autocomplete::escape_in_quote_glob;
use crate::db::Store;
use crate::query::error::{Warning, WarningSink};
use crate::response::Item;
use crate::search::SearchOptions;
use crate::tag::TagRegistry;
use crate::types::{
    ItemId, ItemKind, Origin, SType, TagEntry, TagType, TypedTag,
};
use crate::util::{distinct, list_paths};
use anyhow::{bail, Result};
use indexmap::IndexMap;
use path_slash::PathExt as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

struct Picked {
    tags: Vec<TypedTag>,
    files: Vec<PathBuf>,
    skipped: Vec<TagType>,
}

impl Picked {
    fn new(item: &Item, types: &TypeQuery, registry: &TagRegistry) -> Self {
        let is_file = |t: &TypedTag| {
            matches!(t.tag_type(), TagType::Base(SType::Path | SType::Itemfile))
        };
        let is_excluded_name = |e: &TagEntry| {
            let is_name = e.typed_tag.tag_type() == TagType::Base(SType::Name);
            is_name
                && (!matches!(e.origin, Origin::User | Origin::File)
                    || modify::is_automatic_name(&e.typed_tag))
        };
        let chosen =
            item.tags.entries.iter().filter(|e| {
                types.matches(&e.typed_tag) && !is_excluded_name(e)
            });
        let (files, others): (Vec<&TagEntry>, Vec<&TagEntry>) =
            chosen.partition(|e| is_file(&e.typed_tag));
        let (tags, skipped): (Vec<&TagEntry>, Vec<&TagEntry>) =
            others.into_iter().partition(|e| {
                modify::is_transferable(registry, &e.typed_tag.tag_type())
            });
        let mut skipped_types =
            distinct(skipped.iter().map(|e| e.typed_tag.tag_type()));
        let itemdata_tt = TagType::Base(SType::Itemdata);
        if item.get_tag_value(SType::Itemfile.as_str()).is_some()
            && types.matches(&TypedTag::new(SType::Itemdata, ""))
            && !skipped_types.contains(&itemdata_tt)
        {
            skipped_types.push(itemdata_tt);
        }
        let mut tags: Vec<TypedTag> =
            tags.into_iter().map(|e| e.typed_tag.clone()).collect();
        let has_name_entry = item
            .tags
            .entries
            .iter()
            .any(|e| e.typed_tag.tag_type() == TagType::Base(SType::Name));
        if !has_name_entry && item.item_kind == ItemKind::File {
            let rep_names = item
                .representative
                .tags
                .iter()
                .filter(|t| t.tag_type() == TagType::Base(SType::Name))
                .filter(|t| types.matches(t) && !modify::is_automatic_name(t))
                .cloned();
            tags.extend(rep_names);
        }
        Self {
            tags,
            files: files
                .iter()
                .map(|e| PathBuf::from(e.typed_tag.as_str()))
                .collect(),
            skipped: skipped_types,
        }
    }

    fn file(&self) -> Option<&PathBuf> {
        self.files
            .iter()
            .find(|p| is_non_symlink(p))
            .or(self.files.first())
    }
}

struct Source {
    item: Item,
    captured: Vec<Captured>,
    picked: Picked,
}

enum Target {
    Query(ToQuery),
    New(NewTarget),
}

impl Target {
    fn parse(to: &str) -> Result<Self> {
        Ok(match NewTarget::parse(to)? {
            Some(target) => Self::New(target),
            None => Self::Query(ToQuery::parse(to)),
        })
    }

    fn braced(&self) -> Vec<&str> {
        match self {
            Self::Query(q) => q.braced().collect(),
            Self::New(t) => t.braced().collect(),
        }
    }
}

#[derive(Default)]
struct Draft {
    edits: Vec<(Item, Vec<TypedTag>)>,
    creates: Vec<CreateRequest>,
    skipped_types: Vec<TagType>,
    has_skipped: bool,
}

impl Draft {
    fn push(&mut self, item: Item, tags: Vec<TypedTag>) {
        self.edits.push((item, tags));
    }

    fn queries(&self) -> Vec<(Item, Option<EditQuery>)> {
        let query = |tags: &[TypedTag]| EditQuery {
            nodes: tags.iter().map(node_of).collect(),
        };
        self.edits
            .iter()
            .map(|(item, tags)| (item.clone(), Some(query(tags))))
            .collect()
    }
}

fn copy_request(
    item: &Item,
    from: &Path,
    place: Place,
    members: Vec<(PathBuf, ItemId)>,
) -> CreateRequest {
    CreateRequest {
        item: item.id,
        source: CreateSource::Copy(from.to_path_buf()),
        place,
        members,
        carried: vec![],
        is_gztext: false,
    }
}

fn stored_nodes(
    registry: &TagRegistry,
    tags: &[TypedTag],
) -> Result<Vec<ResolvedNode>> {
    tags.iter()
        .map(|t| {
            let strategy = registry.edit_of(&t.tag_type())?.strategy();
            Ok(ResolvedNode {
                tag_type: t.tag_type(),
                label: Some(t.label.clone()),
                strategy,
            })
        })
        .collect()
}

fn link_to(item: &Item) -> TypedTag {
    TypedTag::new(SType::Filelink, item.id.as_i64())
}

fn tags_for<'a>(
    sources: impl IntoIterator<Item = &'a Source>,
    links_files: bool,
) -> Vec<TypedTag> {
    let tags = sources.into_iter().flat_map(|s| {
        let link =
            (links_files && s.item.id.is_file() && !s.picked.files.is_empty())
                .then(|| link_to(&s.item));
        s.picked.tags.iter().cloned().chain(link)
    });
    distinct(tags)
}

fn named(mut tags: Vec<TypedTag>) -> Vec<TypedTag> {
    if !tags
        .iter()
        .any(|t| t.tag_type() == TagType::Base(SType::Name))
    {
        tags.push(provisional_name());
    }
    tags
}

fn keys_of(
    source: &Source,
    key: &dyn Fn(&Captured) -> Option<String>,
) -> Vec<String> {
    distinct(source.captured.iter().filter_map(key))
}

fn grouped<'a>(
    sources: &'a [Source],
    key: &dyn Fn(&Captured) -> Option<String>,
    draft: &mut Draft,
) -> IndexMap<String, Vec<&'a Source>> {
    let mut groups: IndexMap<String, Vec<&Source>> = IndexMap::new();
    for s in sources {
        let keys = keys_of(s, key);
        draft.has_skipped |= keys.is_empty();
        for k in keys {
            groups.entry(k).or_default().push(s);
        }
    }
    groups
}

fn group_key(
    group: &Option<String>,
) -> impl Fn(&Captured) -> Option<String> + '_ {
    move |c| match group {
        Some(n) => c.get(&n.parse().ok()?).cloned(),
        None => Some(String::new()),
    }
}

fn path_key(path: &EditQueryLeaf) -> impl Fn(&Captured) -> Option<String> + '_ {
    move |c| materialise_leaf(path, c).map(|l| l.value())
}

fn same_item(a: &Item, b: &Item) -> bool {
    if a.id.is_stored() || b.id.is_stored() {
        a.id == b.id
    } else {
        (a.item_kind, a.raw_repr()) == (b.item_kind, b.raw_repr())
    }
}

fn require_items(
    store: &Store,
    registry: &TagRegistry,
    side: &str,
    query: &str,
) -> Result<()> {
    if !crate::search::result_shape(store, registry, query)?.returns_items {
        bail!(
            "{side} of decal must return items, not a Projection, Nest, or aggregation: '{query}'"
        );
    }
    Ok(())
}

fn top_level(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort();
    dirs.into_iter()
        .fold(Vec::new(), |mut top: Vec<PathBuf>, dir| {
            if !top.iter().any(|t| dir.starts_with(t)) {
                top.push(dir);
            }
            top
        })
}

fn reject_targets_inside<'a>(
    dirs: &[PathBuf],
    targets: impl Iterator<Item = &'a PathBuf>,
) -> Result<()> {
    for to in targets {
        if let Some(dir) = dirs.iter().find(|d| *d != to && to.starts_with(d)) {
            bail!(
                "cannot copy to {to:?}: another directory is being copied to {dir:?}"
            );
        }
    }
    Ok(())
}

struct Decal<'a> {
    store: &'a Store,
    registry: &'a TagRegistry,
    types: TypeQuery,
    options: &'a WriteOptions,
    sink: &'a mut dyn WarningSink,
    prompt: &'a mut dyn ConfirmPrompt,
}

impl Decal<'_> {
    fn sources(&mut self, from: &str, target: &Target) -> Result<Vec<Source>> {
        require_items(self.store, self.registry, "From", from)?;
        let found = search_with_captures(
            self.store,
            self.registry,
            from,
            target.braced().into_iter(),
            self.sink,
        )?;
        Ok(found
            .into_iter()
            .map(|(item, captured)| Source {
                picked: Picked::new(&item, &self.types, self.registry),
                item,
                captured,
            })
            .collect())
    }

    fn draft_existing(
        &mut self,
        to: &ToQuery,
        sources: &[Source],
    ) -> Result<Draft> {
        let mut draft = Draft::default();
        let mut targets: Vec<(Item, Vec<&Source>)> = Vec::new();
        for (query, group) in grouped(sources, &|c| to.expand(c), &mut draft) {
            require_items(self.store, self.registry, "To", &query)?;
            let found = crate::search::search(
                self.store,
                self.registry,
                &query,
                SearchOptions {
                    cache: false,
                    strict_external: true,
                    ..SearchOptions::default()
                },
                self.sink,
            )?;
            for item in found.results {
                let givers = group
                    .iter()
                    .copied()
                    .filter(|s| !same_item(&s.item, &item));
                match targets.iter_mut().find(|(t, _)| same_item(t, &item)) {
                    Some((_, all)) => all.extend(givers),
                    None => targets.push((item.clone(), givers.collect())),
                }
            }
        }
        for (item, givers) in targets {
            let mut tags = tags_for(givers, true);
            if item.id.is_stored() {
                tags.retain(|t| *t != link_to(&item));
            }
            if !tags.is_empty() {
                draft.push(item, tags);
            }
        }
        Ok(draft)
    }

    fn draft_notes(
        &mut self,
        group: &Option<String>,
        sources: &[Source],
    ) -> Draft {
        let mut draft = Draft::default();
        for (_, givers) in grouped(sources, &group_key(group), &mut draft) {
            draft.push(blank(Origin::User), named(tags_for(givers, true)));
        }
        draft
    }

    fn draft_new_files(
        &mut self,
        path: &EditQueryLeaf,
        sources: &[Source],
    ) -> Draft {
        let mut draft = Draft::default();
        for (to, givers) in grouped(sources, &path_key(path), &mut draft) {
            let mut tags = tags_for(givers, true);
            tags.push(TypedTag::new(SType::Path, to.as_str()));
            draft.push(blank(Origin::File), tags);
        }
        draft
    }

    fn with_files(
        &mut self,
        sources: Vec<Source>,
        draft: &mut Draft,
    ) -> Vec<(PathBuf, Source)> {
        let mut with_file = Vec::new();
        for s in sources {
            match s.picked.file().cloned() {
                Some(path) => with_file.push((path, s)),
                None => {
                    self.sink.warn(Warning(format!(
                        "{}: has no file to copy (not copied)",
                        s.item.id
                    )));
                    draft.has_skipped = true;
                }
            }
        }
        with_file
    }

    fn draft_itemfiles(
        &mut self,
        group: &Option<String>,
        sources: Vec<Source>,
    ) -> Result<Draft> {
        let mut draft = Draft::default();
        let (dirs, files): (Vec<_>, Vec<_>) = self
            .with_files(sources, &mut draft)
            .into_iter()
            .partition(|(p, _)| p.is_dir());
        for (path, s) in &dirs {
            self.sink.warn(Warning(format!(
                "{}: {path:?} is a directory and cannot be an itemfile (not copied)",
                s.item.id
            )));
            draft.has_skipped = true;
        }
        let files: Vec<Source> = files.into_iter().map(|(_, s)| s).collect();
        for (_, givers) in grouped(&files, &group_key(group), &mut draft) {
            let [giver] = givers.as_slice() else {
                bail!(
                    "cannot give {} files to one item; use `new{{n}}:::` or `new:::<path>`",
                    givers.len()
                );
            };
            let path = giver.picked.file().unwrap();
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let item = blank(Origin::File);
            let is_gztext =
                giver.item.get_tag_value("itemfile_type").as_deref()
                    == Some("gztext");
            let mut req =
                copy_request(&item, path, Place::Itemfile(filename), vec![]);
            req.is_gztext = is_gztext;
            draft.creates.push(req);
            draft.push(item, tags_for([*giver], false));
        }
        Ok(draft)
    }

    fn choose_dirs(&mut self, dirs: &[PathBuf]) -> Result<IncludeDirChoice> {
        match self.options.on_include_dir {
            Some(IncludeDirPolicy::Recursive) => Ok(IncludeDirChoice::Recursive),
            Some(IncludeDirPolicy::Files) => Ok(IncludeDirChoice::Files),
            None if self.options.is_interactive() => {
                self.prompt.ask_include_dir(dirs)
            }
            Some(IncludeDirPolicy::Abort) | None => bail!(
                "From includes directories: {}; add `& is_dir:false` to copy only files, or choose with --on-include-dir <recursive|files>",
                list_paths(dirs)
            ),
        }
    }

    fn indexed_below(&mut self, dir: &Path) -> Result<HashMap<PathBuf, Item>> {
        let query = format!(
            "path:\"{}/*\"",
            escape_in_quote_glob(&dir.to_slash_lossy())
        );
        let found = crate::search::search(
            self.store,
            self.registry,
            &query,
            SearchOptions::default(),
            self.sink,
        )?;
        Ok(found
            .results
            .into_iter()
            .flat_map(|item| {
                item.get_all_values("path")
                    .into_iter()
                    .map(move |p| (PathBuf::from(p), item.clone()))
            })
            .collect())
    }

    fn draft_tree(
        &mut self,
        dir: &Path,
        source: &Source,
        to: PathBuf,
        draft: &mut Draft,
    ) -> Result<()> {
        let indexed = self.indexed_below(dir)?;
        let mut members = Vec::new();
        for entry in collect_dir_disk_entries(dir)?
            .into_iter()
            .filter(|e| is_non_symlink(&e.path))
        {
            let item = blank(Origin::File);
            members
                .push((entry.path.strip_prefix(dir)?.to_path_buf(), item.id));
            let Some(original) = indexed.get(&entry.path) else {
                continue;
            };
            let picked = Picked::new(original, &self.types, self.registry);
            draft.skipped_types.extend(picked.skipped);
            if !picked.tags.is_empty() {
                draft.push(item, picked.tags);
            }
        }
        let item = blank(Origin::File);
        draft
            .creates
            .push(copy_request(&item, dir, Place::Path(to), members));
        draft.push(item, tags_for([source], false));
        Ok(())
    }

    fn draft_copies(
        &mut self,
        path: &EditQueryLeaf,
        sources: Vec<Source>,
    ) -> Result<Option<Draft>> {
        let mut draft = Draft::default();
        let files = self.with_files(sources, &mut draft);
        let dirs = top_level(
            files
                .iter()
                .map(|(p, _)| p.clone())
                .filter(|p| p.is_dir())
                .collect::<Vec<_>>(),
        );
        let inside = |p: &Path| dirs.iter().any(|d| p.starts_with(d));
        let (roots, rest): (Vec<_>, Vec<_>) =
            files.into_iter().partition(|(p, _)| dirs.contains(p));
        let files: Vec<_> = rest
            .into_iter()
            .filter(|(_, s)| !s.picked.files.iter().all(|p| inside(p)))
            .collect();
        let choice = match dirs.is_empty() {
            true => IncludeDirChoice::Files,
            false => self.choose_dirs(&dirs)?,
        };
        let copied_dirs = match choice {
            IncludeDirChoice::Cancel => return Ok(None),
            IncludeDirChoice::Recursive => roots.len(),
            IncludeDirChoice::Files => 0,
        };
        if !path.has_braced() && copied_dirs + files.len() > 1 {
            bail!(
                "cannot copy {} items to one path; use a capture such as `{{1}}` in the path",
                copied_dirs + files.len()
            );
        }
        let mut dir_targets: Vec<PathBuf> = Vec::new();
        let mut file_targets: Vec<PathBuf> = Vec::new();
        for (dir, s) in &roots {
            let targets = keys_of(s, &path_key(path));
            draft.has_skipped |= targets.is_empty();
            for to in targets.into_iter().map(PathBuf::from) {
                if choice == IncludeDirChoice::Recursive {
                    self.draft_tree(dir, s, to.clone(), &mut draft)?;
                }
                dir_targets.push(to);
            }
        }
        for (from, s) in &files {
            let leads_inside = s.picked.files.iter().any(|p| inside(p));
            let targets = keys_of(s, &path_key(path));
            draft.has_skipped |= targets.is_empty();
            for to in targets.into_iter().map(PathBuf::from) {
                if leads_inside && dir_targets.iter().any(|d| to.starts_with(d))
                {
                    continue;
                }
                file_targets.push(to.clone());
                let item = blank(Origin::File);
                let is_gztext =
                    s.item.get_tag_value("itemfile_type").as_deref()
                        == Some("gztext");
                if is_gztext && !to.to_string_lossy().ends_with(".gz") {
                    bail!(
                        "copying gztext itemfile to a path requires \
                         a '.gz' extension: {}",
                        to.display()
                    );
                }
                draft.creates.push(copy_request(
                    &item,
                    from,
                    Place::Path(to),
                    vec![],
                ));
                draft.push(item, tags_for([s], false));
            }
        }
        if choice == IncludeDirChoice::Recursive {
            reject_targets_inside(
                &dir_targets,
                dir_targets.iter().chain(&file_targets),
            )?;
        }
        Ok(Some(draft))
    }

    fn draft(
        &mut self,
        target: &Target,
        sources: Vec<Source>,
    ) -> Result<Option<Draft>> {
        match target {
            Target::Query(to) => self.draft_existing(to, &sources).map(Some),
            Target::New(NewTarget {
                copies_file: false,
                path: None,
                group,
            }) => Ok(Some(self.draft_notes(group, &sources))),
            Target::New(NewTarget {
                copies_file: false,
                path: Some(path),
                ..
            }) => Ok(Some(self.draft_new_files(path, &sources))),
            Target::New(NewTarget {
                copies_file: true,
                path: None,
                group,
            }) => self.draft_itemfiles(group, sources).map(Some),
            Target::New(NewTarget {
                copies_file: true,
                path: Some(path),
                ..
            }) => self.draft_copies(path, sources),
        }
    }

    fn prepare(mut self, from: &str, to: &str) -> Result<PlanOutcome> {
        let target = Target::parse(to)?;
        let copies = matches!(&target, Target::New(t) if t.copies_file);
        if copies
            && !self.types.may_select(SType::Path)
            && !self.types.may_select(SType::Itemfile)
        {
            bail!(
                "`new:::` copies files, but TypeQuery selects neither `path:` nor `itemfile:`; add `path:`"
            );
        }
        let sources = self.sources(from, &target)?;
        if sources.is_empty() {
            return Ok(PlanOutcome::Done(EditResponse::default()));
        }
        let is_new_itemfile = matches!(
            &target,
            Target::New(NewTarget {
                copies_file: true,
                path: None,
                ..
            })
        );
        let skipped_types = distinct(
            sources
                .iter()
                .flat_map(|s| s.picked.skipped.clone())
                .filter(|tt| {
                    !(is_new_itemfile
                        && *tt == TagType::Base(SType::ItemfileType))
                }),
        );
        let Some(draft) = self.draft(&target, sources)? else {
            return Ok(PlanOutcome::Done(EditResponse::default()));
        };
        if draft.edits.is_empty() {
            let all_skipped =
                distinct(skipped_types.into_iter().chain(draft.skipped_types));
            if !all_skipped.is_empty() {
                let names: Vec<String> =
                    all_skipped.iter().map(ToString::to_string).collect();
                self.sink.warn(Warning(format!(
                    "Skipped non-transferable tag types: {}",
                    names.join(", ")
                )));
            }
            return Ok(PlanOutcome::Done(EditResponse {
                has_skipped: draft.has_skipped || !all_skipped.is_empty(),
                ..Default::default()
            }));
        }
        let queries = draft.queries();
        let cast = super::plan_cast(self.store, self.registry, &queries)?;
        let nodes = draft.edits.into_iter().map(|(item, tags)| {
            Ok((item, stored_nodes(self.registry, &tags)?))
        });
        let (fs_plan, actions) = super::plan_resolved(
            self.store,
            self.registry,
            nodes,
            QueryType::Tag,
            None,
        )?;
        let created =
            fs_operate::plan_creates(self.store, self.registry, draft.creates)?;
        let notes = SummaryNotes {
            cast_info: cast,
            skipped_types: distinct(
                skipped_types.into_iter().chain(draft.skipped_types),
            ),
            ..Default::default()
        };
        Ok(PlanOutcome::Ready(PreparedPlan {
            fs_plan: fs_plan.merge(created),
            actions,
            confirm_items: queries,
            notes,
            has_skipped: draft.has_skipped,
            force_item_skip_scope: false,
            split_late_fs: false,
            pending_untag: None,
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    store: &Store,
    registry: &TagRegistry,
    from: &str,
    type_query: &str,
    to: &str,
    options: &WriteOptions,
    sink: &mut dyn WarningSink,
    prompt: &mut dyn ConfirmPrompt,
) -> Result<PlanOutcome> {
    let types = TypeQuery::parse(type_query)?;
    Decal {
        store,
        registry,
        types,
        options,
        sink,
        prompt,
    }
    .prepare(from, to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::confirm;
    use crate::tag::{Edit, EditStrategy, TagFunction};
    use crate::types::{Intrinsic, ItemId, ItemKind, Rank, Tags};

    fn item_with(entries: &[(&str, &str, Origin)]) -> Item {
        let mut tags = Tags::new();
        for (t, v, origin) in entries {
            tags.push(TypedTag::new(*t, *v), *origin);
        }
        Item {
            id: ItemId::Stored(1),
            item_kind: ItemKind::File,
            representative: vec![].into(),
            rank: Rank::default(),
            intrinsic: Intrinsic::default(),
            tags,
            item_count: None,
        }
    }

    fn strings<T: ToString>(items: &[T]) -> Vec<String> {
        items.iter().map(T::to_string).collect()
    }

    struct PluginType {
        name: &'static str,
        editable: bool,
    }
    impl Edit for PluginType {
        fn strategy(&self) -> EditStrategy {
            EditStrategy::Append
        }
    }
    impl TagFunction for PluginType {
        fn name(&self) -> &str {
            self.name
        }
        fn edit(&self) -> Option<&dyn Edit> {
            self.editable.then_some(self as &dyn Edit)
        }
    }

    #[test]
    fn editable_tags_are_picked_whoever_attached_them_but_only_given_names() {
        let mut registry = TagRegistry::with_standard();
        for (name, editable) in [("artist", true), ("genre", false)] {
            registry.register_plugin(PluginType { name, editable });
        }
        let picked = |entries: &[(&str, &str, Origin)]| {
            let picked = Picked::new(
                &item_with(entries),
                &TypeQuery::parse("*:").unwrap(),
                &registry,
            );
            let tags: Vec<String> =
                picked.tags.iter().map(|t| t.as_str()).collect();
            (tags, strings(&picked.skipped))
        };
        let of_file = [
            ("artist", "x", Origin::Plugin),
            ("disabled", "y", Origin::Plugin),
            ("genre", "jazz", Origin::Plugin),
            ("name", "a.txt", Origin::File),
            ("size", "1", Origin::File),
        ];
        assert_eq!(
            picked(&of_file),
            (
                vec!["x".into(), "y".into()],
                vec!["genre".into(), "size".into()]
            )
        );
        let pick_with = |tq: &str, entries: &[(&str, &str, Origin)]| {
            let picked = Picked::new(
                &item_with(entries),
                &TypeQuery::parse(tq).unwrap(),
                &registry,
            );
            let tags: Vec<String> =
                picked.tags.iter().map(|t| t.as_str()).collect();
            (tags, strings(&picked.skipped))
        };
        let names = [
            ("name", "plan", Origin::User),
            ("name", "a.txt", Origin::File),
            (
                "name",
                super::super::new_target::PROVISIONAL_NAME,
                Origin::User,
            ),
            ("name", "def", Origin::Builtin),
        ];
        assert_eq!(pick_with("*:", &names), (vec![], vec![]));
        assert_eq!(pick_with("na*:", &names), (vec![], vec![]));
        for tq in ["name:", "*: | name:"] {
            assert_eq!(
                pick_with(tq, &names),
                (vec!["plan".into(), "a.txt".into()], vec![]),
                "{tq}"
            );
        }
    }

    #[test]
    fn explicit_name_reads_file_representative_when_no_name_entry_exists() {
        let registry = TagRegistry::with_standard();
        let pick_item = |tq: &str, kind: ItemKind, rep: &str| {
            let mut item = item_with(&[]);
            item.item_kind = kind;
            item.representative = vec![TypedTag::new(SType::Name, rep)].into();
            let picked =
                Picked::new(&item, &TypeQuery::parse(tq).unwrap(), &registry);
            let tags: Vec<String> =
                picked.tags.iter().map(|t| t.as_str()).collect();
            (tags, strings(&picked.skipped))
        };
        assert_eq!(
            pick_item("*:", ItemKind::File, "plain.txt"),
            (vec![], vec![])
        );
        for tq in ["name:", "*: | name:"] {
            assert_eq!(
                pick_item(tq, ItemKind::File, "plain.txt"),
                (vec!["plain.txt".into()], vec![]),
                "{tq}"
            );
        }
        assert_eq!(
            pick_item(
                "name:",
                ItemKind::File,
                super::super::new_target::PROVISIONAL_NAME,
            ),
            (vec![], vec![])
        );
        assert_eq!(
            pick_item("name:", ItemKind::Tag, "project:A"),
            (vec![], vec![])
        );
    }

    fn indexed_tree(
        names: &[&str],
    ) -> (Store, TagRegistry, tempfile::TempDir, PathBuf) {
        let registry = TagRegistry::with_standard();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("files");
        for n in names {
            let file = root.join(n);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, n).unwrap();
        }
        let store = Store::open(dir.path().join("home/db")).unwrap();
        let indexer = crate::indexing::indexer::Indexer::new(&store, &registry);
        indexer.initialize_tables().unwrap();
        indexer.run(&[&root], None, false).unwrap();
        (store, registry, dir, root)
    }

    #[test]
    fn the_prompt_decides_once_for_every_directory() {
        for (input, whole, file) in [
            ("1\ny\ny\ny\ny\n", true, true),
            ("2\ny\ny\ny\ny\n", false, true),
            ("3\n", false, false),
        ] {
            let (store, registry, _dir, root) =
                indexed_tree(&["from/a.txt", "from/d1/b.txt", "from/d2/c.txt"]);
            let from = format!("path:{}/*", root.join("from").display());
            let to = format!("new:::{}/{{1}}", root.join("to").display());
            crate::edit::edit_with_io(
                &store,
                &registry,
                crate::edit::EditOp::Decal {
                    from: &from,
                    type_query: "path:",
                    to: &to,
                },
                WriteOptions::interactive(),
                &mut Vec::new(),
                &mut input.as_bytes(),
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(
                root.join("to/d1/b.txt").exists()
                    && root.join("to/d2/c.txt").exists(),
                whole
            );
            assert_eq!(root.join("to/a.txt").exists(), file);
        }
    }

    struct StubPrompt {
        answer: bool,
        confirmations: usize,
    }

    impl ConfirmPrompt for StubPrompt {
        fn ask_confirmation(
            &mut self,
            _summary: &confirm::ConfirmSummary,
        ) -> Result<bool> {
            self.confirmations += 1;
            Ok(self.answer)
        }

        fn ask_replace_resolution(
            &mut self,
            _item: &ItemId,
            _tag_type: &TagType,
            _candidates: &[crate::types::Label],
        ) -> Result<confirm::ReplaceChoice> {
            unreachable!()
        }

        fn ask_conflict_resolution(
            &mut self,
            _item: &ItemId,
            _target: &Path,
            _conflict: confirm::TargetConflict,
        ) -> Result<confirm::ConflictChoice> {
            unreachable!()
        }

        fn ask_hardlink_resolution(
            &mut self,
            _item: &ItemId,
            _candidate_moves: &[fs_operate::FsMove],
        ) -> Result<confirm::HardlinkChoice> {
            unreachable!()
        }

        fn ask_mkdir_confirmation(&mut self, _dir: &Path) -> Result<bool> {
            unreachable!()
        }

        fn ask_index_confirmation(&mut self, _dir: &Path) -> Result<bool> {
            unreachable!()
        }

        fn ask_villa_confirmation(
            &mut self,
            _villa: &crate::itemfile::PlannedVilla,
        ) -> Result<bool> {
            unreachable!()
        }

        fn ask_non_empty_dir_delete(
            &mut self,
            _item: &ItemId,
            _dir: &Path,
            _file_count: usize,
        ) -> Result<confirm::NonEmptyDirChoice> {
            unreachable!()
        }

        fn ask_include_dir(
            &mut self,
            _dirs: &[PathBuf],
        ) -> Result<IncludeDirChoice> {
            unreachable!()
        }
    }

    #[test]
    fn decal_with_prompt_delegates_confirmation_to_prompt() {
        let (store, registry, _dir, _root) = indexed_tree(&["a.txt", "b.txt"]);
        crate::edit::edit(
            &store,
            &registry,
            crate::edit::EditOp::Tag {
                search_query: "filename:a.txt",
                edit_query: Some("project:alpha"),
            },
            WriteOptions::noconfirm(),
            &mut Vec::new(),
        )
        .unwrap();

        let mut cancel_prompt = StubPrompt {
            answer: false,
            confirmations: 0,
        };
        let cancelled = crate::edit::edit_with_prompt(
            &store,
            &registry,
            crate::edit::EditOp::Decal {
                from: "filename:a.txt",
                type_query: "project:",
                to: "filename:b.txt",
            },
            WriteOptions::interactive(),
            &mut Vec::new(),
            &mut cancel_prompt,
        )
        .unwrap();
        assert_eq!(cancel_prompt.confirmations, 1);
        assert_eq!(cancelled.updated, 0);

        let mut apply_prompt = StubPrompt {
            answer: true,
            confirmations: 0,
        };
        let applied = crate::edit::edit_with_prompt(
            &store,
            &registry,
            crate::edit::EditOp::Decal {
                from: "filename:a.txt",
                type_query: "project:",
                to: "filename:b.txt",
            },
            WriteOptions::interactive(),
            &mut Vec::new(),
            &mut apply_prompt,
        )
        .unwrap();
        assert_eq!(apply_prompt.confirmations, 1);
        assert_eq!(applied.updated, 1);
    }

    #[test]
    fn prepare_returns_done_for_empty_sources_and_ready_for_transfer() {
        let (store, registry, _dir, _root) = indexed_tree(&["a.txt", "b.txt"]);
        let mut prompt = StubPrompt {
            answer: true,
            confirmations: 0,
        };
        let empty = prepare(
            &store,
            &registry,
            "project:missing",
            "project:",
            "filename:b.txt",
            &WriteOptions::noconfirm(),
            &mut Vec::new(),
            &mut prompt,
        )
        .unwrap();
        assert!(matches!(empty, crate::edit::PlanOutcome::Done(_)));

        crate::edit::edit(
            &store,
            &registry,
            crate::edit::EditOp::Tag {
                search_query: "filename:a.txt",
                edit_query: Some("project:alpha"),
            },
            WriteOptions::noconfirm(),
            &mut Vec::new(),
        )
        .unwrap();
        let no_edit = prepare(
            &store,
            &registry,
            "filename:a.txt",
            "size:",
            "filename:b.txt",
            &WriteOptions::noconfirm(),
            &mut Vec::new(),
            &mut prompt,
        )
        .unwrap();
        match no_edit {
            crate::edit::PlanOutcome::Done(resp) => assert!(resp.has_skipped),
            crate::edit::PlanOutcome::Ready(_) => panic!("expected done"),
        }

        let ready = prepare(
            &store,
            &registry,
            "filename:a.txt",
            "project:",
            "filename:b.txt",
            &WriteOptions::noconfirm(),
            &mut Vec::new(),
            &mut prompt,
        )
        .unwrap();
        let crate::edit::PlanOutcome::Ready(plan) = ready else {
            panic!("expected ready plan");
        };
        assert!(!plan.force_item_skip_scope);
        assert!(!plan.split_late_fs);
        assert!(plan.pending_untag.is_none());
        assert_eq!(plan.confirm_items.len(), 1);
    }
}
