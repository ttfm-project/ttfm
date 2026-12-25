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

use crate::db::{identifier, ColumnDef, Store, TargetTable};
use crate::indexing::indexer::{
    DynamicRow, IndexProgress, ScanHash, TagRow, TaggingResult, TempScanEntry,
};
use crate::tag::TagRegistry;
use crate::types::{Bitical, Biticals, FileRef, ItemId, Origin};
use crate::util::{is_not_found, DotOk};
use anyhow::Result;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::Path;

// ========================================================
// Triage Phase Orchestrator
// ========================================================

pub(crate) fn run_triage(
    store: &Store,
    registry: &TagRegistry,
    to_process: Vec<(Option<ItemId>, TempScanEntry)>,
    dir_changed: Vec<(Option<ItemId>, TempScanEntry)>,
    reserved_max_itemfile_id: Option<i64>,
    on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
) -> Result<(Vec<TaggingResult>, Vec<TaggingResult>)> {
    let triager = ItemTriager::new(registry);
    let total = to_process.len() + dir_changed.len();
    let counter = std::sync::atomic::AtomicUsize::new(0);

    if let Some(on_p) = on_progress {
        on_p(IndexProgress::Extracting { current: 0, total });
    }

    // 1. 通常処理エントリからメタデータを抽出
    let raw_values =
        triager.extract_all(to_process, &counter, total, on_progress)?;

    // 2. 新規（既存 ID 無し）の分だけ、FileKey 単位で重複排除してから
    //    db に一括採番を依頼する。ハードリンクどうしには同じ id を渡す。
    let mut new_keys: Vec<FileKey> = raw_values
        .iter()
        .filter(|r| r.existing_id.is_none())
        .map(|r| r.file_key.clone())
        .collect();
    new_keys.sort();
    new_keys.dedup();
    let new_ids =
        allocate_file_ids(store, new_keys.len(), reserved_max_itemfile_id)?;
    let by_file_key: FxHashMap<FileKey, i64> =
        new_keys.into_iter().zip(new_ids).collect();

    // 3. ID の割当
    let results = triager.assemble_records(raw_values, &by_file_key)?;

    // 4. 移動のみ (DirChanged) のエントリからパス依存メタデータのみを抽出 (base_tags をスキップ)
    let raw_dir_changed = triager.extract_all_dir_changed(
        dir_changed,
        &counter,
        total,
        on_progress,
    )?;
    let dir_changed_results =
        triager.assemble_records(raw_dir_changed, &FxHashMap::default())?;

    (results, dir_changed_results).to_ok()
}

pub(crate) fn allocate_file_ids(
    store: &Store,
    count: usize,
    reserved_max_itemfile_id: Option<i64>,
) -> Result<Vec<i64>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut ids = identifier::next(store, Origin::File, count)?;
    if let Some(max_if) = reserved_max_itemfile_id {
        if Origin::within(max_if) != Origin::File {
            anyhow::bail!(
                "reserved itemfile id {max_if} is outside File origin block"
            );
        }
        if let Some(&first) = ids.first() {
            if first <= max_if {
                let hi = Origin::File.block_hi();
                let mut next_ids = Vec::with_capacity(count);
                let mut cur = max_if;
                for _ in 0..count {
                    cur = cur.checked_add(1).ok_or_else(|| {
                        anyhow::anyhow!("file item_id space overflow")
                    })?;
                    if cur >= hi {
                        anyhow::bail!(
                            "file item_id space exhausted beyond {hi}"
                        );
                    }
                    next_ids.push(cur);
                }
                ids = next_ids;
            }
        }
    }
    Ok(ids)
}

// ========================================================
// 1. Item Triager
// ========================================================

pub(crate) struct ItemTriager<'a> {
    pub(crate) registry: &'a TagRegistry,
}

impl<'a> ItemTriager<'a> {
    pub(crate) fn new(reg: &'a TagRegistry) -> Self {
        Self { registry: reg }
    }

    fn extract_entries_with_progress<F>(
        &self,
        entries: Vec<(Option<ItemId>, TempScanEntry)>,
        counter: &std::sync::atomic::AtomicUsize,
        total: usize,
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
        extract_fn: F,
    ) -> Result<Vec<ExtractedRow>>
    where
        F: Fn(Option<ItemId>, TempScanEntry) -> Result<Option<ExtractedRow>>
            + Sync
            + Send,
    {
        entries
            .into_par_iter()
            .map(|(id, e)| {
                let res = extract_fn(id, e);
                if let Some(on_p) = on_progress {
                    let current = counter
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1;
                    if current % 50 == 0 || current == total {
                        on_p(IndexProgress::Extracting { current, total });
                    }
                }
                res
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .to_ok()
    }

    pub(crate) fn extract_all(
        &self,
        entries: Vec<(Option<ItemId>, TempScanEntry)>,
        counter: &std::sync::atomic::AtomicUsize,
        total: usize,
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
    ) -> Result<Vec<ExtractedRow>> {
        self.extract_entries_with_progress(
            entries,
            counter,
            total,
            on_progress,
            |id, e| self.extract_with_hash(id, e),
        )
    }

    /// ファイルからタグを抽出し、元のハッシュ値・FileKey・ID をセットにして返します。
    fn extract_with_hash(
        &self,
        existing_id: Option<ItemId>,
        entry: TempScanEntry,
    ) -> Result<Option<ExtractedRow>> {
        let path = &entry.entry.path.value;
        let hashes = Hashes(entry.hash, entry.basename_hash);
        let file_key = FileKey::of(&entry.entry);
        let btime = entry.btime;

        match self.extract_single_file(path)? {
            Some(values) => Ok(Some(ExtractedRow {
                existing_id,
                values,
                hashes,
                file_key,
                btime,
            })),
            None => Ok(None),
        }
    }

    /// 1つのファイルに対してタグ抽出を試みます。
    fn extract_single_file(&self, path_str: &str) -> Result<Option<Biticals>> {
        let res = self.registry.process_file(Path::new(path_str));

        if let Ok(values) = res {
            return Ok(Some(values));
        }

        let err = res.unwrap_err();
        if is_not_found(&err) {
            Ok(None)
        } else {
            Err(err)
        }
    }

    pub(crate) fn extract_all_dir_changed(
        &self,
        entries: Vec<(Option<ItemId>, TempScanEntry)>,
        counter: &std::sync::atomic::AtomicUsize,
        total: usize,
        on_progress: Option<&(dyn Fn(IndexProgress) + Sync + Send)>,
    ) -> Result<Vec<ExtractedRow>> {
        self.extract_entries_with_progress(
            entries,
            counter,
            total,
            on_progress,
            |id, e| self.extract_with_hash_dir_changed(id, e),
        )
    }

    fn extract_with_hash_dir_changed(
        &self,
        existing_id: Option<ItemId>,
        entry: TempScanEntry,
    ) -> Result<Option<ExtractedRow>> {
        let path = &entry.entry.path.value;
        let hashes = Hashes(entry.hash, entry.basename_hash);
        let file_key = FileKey::of(&entry.entry);
        let btime = entry.btime;

        match self.extract_single_file_location_only(path)? {
            Some(values) => Ok(Some(ExtractedRow {
                existing_id,
                values,
                hashes,
                file_key,
                btime,
            })),
            None => Ok(None),
        }
    }

    fn extract_single_file_location_only(
        &self,
        path_str: &str,
    ) -> Result<Option<Biticals>> {
        let res = self
            .registry
            .process_file_location_only(Path::new(path_str));

        if let Ok(values) = res {
            return Ok(Some(values));
        }

        let err = res.unwrap_err();
        if is_not_found(&err) {
            Ok(None)
        } else {
            Err(err)
        }
    }

    pub(crate) fn assemble_records(
        &self,
        all_values: Vec<ExtractedRow>,
        by_file_key: &FxHashMap<FileKey, i64>,
    ) -> Result<Vec<TaggingResult>> {
        let columns = self.registry.get_all_columns();

        all_values
            .into_iter()
            .map(|r| {
                let id = match r.existing_id {
                    Some(id) => id,
                    None => ItemId::from(by_file_key[&r.file_key]),
                };
                self.triage_item(id, r.values, r.hashes, r.btime, &columns)
            })
            .collect::<Vec<_>>()
            .to_ok()
    }

    fn triage_item(
        &self,
        id: ItemId,
        values: Biticals,
        hashes: Hashes,
        btime: Option<i64>,
        cols: &[ColumnDef],
    ) -> TaggingResult {
        let id_i64 = id.as_i64();
        let mut acc = TriageAccumulator::new(id_i64);
        for (v, c) in values.into_iter().zip(cols) {
            acc.feed(v, c);
        }
        let mut res = acc.finish();

        res.scan_hash = hashes.0;
        res.basename_scan_hash = hashes.1;
        res.btime = btime;
        res
    }

    pub(crate) fn triage_itemfiles(
        &self,
        entries: Vec<(ItemId, std::path::PathBuf)>,
        user_typed_ids: &rustc_hash::FxHashSet<i64>,
    ) -> Result<Vec<TaggingResult>> {
        use path_slash::PathExt as _;
        let columns = self.registry.get_all_columns();
        let mut out = Vec::with_capacity(entries.len());
        for (id, path) in entries {
            let values = match self.registry.process_file_itemfile(&path) {
                Ok(v) => v,
                Err(err) if is_not_found(&err) => continue,
                Err(err) => return Err(err),
            };
            let btime = crate::util::file_btime(&path);
            let mut tr = self.triage_item(
                id,
                values,
                Hashes(ScanHash(0), ScanHash(0)),
                btime,
                &columns,
            );
            tr.is_itemfile = true;
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                tr.tags.push(TagRow {
                    item_id: id.as_i64(),
                    tag_type: crate::types::SType::Name.as_str().to_string(),
                    value: Bitical::String(name.to_string()),
                });
            }
            tr.tags.push(TagRow {
                item_id: id.as_i64(),
                tag_type: crate::types::SType::Itemfile.as_str().to_string(),
                value: Bitical::String(path.to_slash_lossy().to_string()),
            });
            if !user_typed_ids.contains(&id.as_i64()) {
                let ft = match crate::itemdata::detect_itemfile_type(&path) {
                    Ok(ft) => ft,
                    Err(err) if is_not_found(&err) => continue,
                    Err(err) => return Err(err),
                };
                tr.tags.push(TagRow {
                    item_id: id.as_i64(),
                    tag_type: crate::types::SType::ItemfileType
                        .as_str()
                        .to_string(),
                    value: Bitical::String(ft.as_str().to_string()),
                });
            }
            out.push(tr);
        }
        Ok(out)
    }
}

/// Loads `item_id`s that have a user-origin `itemfile_type:` tag.
pub(crate) fn load_user_itemfile_type_ids(
    store: &Store,
) -> Result<rustc_hash::FxHashSet<i64>> {
    use crate::db::{Col, Tbl};
    use sea_query::{Expr, PostgresQueryBuilder, Query};

    let ut_path = store.path_for_target(TargetTable::UserTags);
    if !ut_path.exists() {
        return Ok(Default::default());
    }
    let sql = Query::select()
        .column(Col::ItemId)
        .from_subquery(
            crate::util::parquet_query(&ut_path.to_string_lossy()),
            Tbl::UserTags,
        )
        .and_where(Expr::col(Col::Type).eq("itemfile_type"))
        .to_string(PostgresQueryBuilder);
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    let mut ids = rustc_hash::FxHashSet::default();
    for row in rows {
        ids.insert(row?);
    }
    Ok(ids)
}

// ========================================================
// 2. Triage Accumulator (Internal helper)
// ========================================================

pub(crate) struct Hashes(pub(crate) ScanHash, pub(crate) ScanHash);

/// 新規ファイルを同じアイテムとみなす単位。識別子を取得できないファイルはパスごとに分ける。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum FileKey {
    Ref(FileRef),
    Path(String),
}

impl FileKey {
    fn of(entry: &crate::indexing::ScanEntry) -> Self {
        match entry.inode.value {
            Some(file_ref) => Self::Ref(file_ref),
            None => Self::Path(entry.path.value.clone()),
        }
    }
}

pub(crate) struct ExtractedRow {
    pub(crate) existing_id: Option<ItemId>,
    pub(crate) values: Biticals,
    pub(crate) hashes: Hashes,
    pub(crate) file_key: FileKey,
    pub(crate) btime: Option<i64>,
}

pub(crate) struct TriageAccumulator {
    id: i64,
    entities: Biticals,
    locations: Biticals,
    tags: Vec<TagRow>,
    location_tags: Vec<TagRow>,
}

impl TriageAccumulator {
    pub(crate) fn new(id: i64) -> Self {
        Self {
            id,
            entities: vec![Some(Bitical::Integer(0))],
            locations: Vec::new(),
            tags: Vec::new(),
            location_tags: Vec::new(),
        }
    }

    pub(crate) fn feed(&mut self, val: Option<Bitical>, col: &ColumnDef) {
        match col.target_table {
            TargetTable::FileReferences => {
                self.entities.push(val.clone());
                if let Some(value) = val {
                    self.tags.push(TagRow {
                        item_id: self.id,
                        tag_type: col.name.clone(),
                        value,
                    });
                }
            }
            TargetTable::Locations => {
                self.locations.push(val.clone());
                if let Some(value) = val {
                    self.location_tags.push(TagRow {
                        item_id: self.id,
                        tag_type: col.name.clone(),
                        value,
                    });
                }
            }
            TargetTable::BaseTags => {
                if let Some(value) = val {
                    self.tags.push(TagRow {
                        item_id: self.id,
                        tag_type: col.name.clone(),
                        value,
                    });
                }
            }
            TargetTable::TagsByLocation => {
                if let Some(value) = val {
                    self.location_tags.push(TagRow {
                        item_id: self.id,
                        tag_type: col.name.clone(),
                        value,
                    });
                }
            }
            _ => {}
        }
    }

    pub(crate) fn finish(self) -> TaggingResult {
        TaggingResult {
            entity_row: DynamicRow {
                id: self.id,
                values: self.entities,
            },
            location_row: DynamicRow {
                id: self.id,
                values: self.locations,
            },
            tags: self.tags,
            location_tags: self.location_tags,
            scan_hash: ScanHash(0),
            basename_scan_hash: ScanHash(0),
            btime: None,
            is_itemfile: false,
        }
    }
}

// ========================================================
// Tests
// ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::BiticalType;
    use crate::indexing::indexer::{calc_basename_scan_hash, calc_scanhash};
    use crate::indexing::ScanEntry;
    use crate::util::SafeMetadata;

    #[test]
    fn test_triage_accumulator_logic() {
        let mut acc = TriageAccumulator::new(123);
        let col_file_ref = ColumnDef {
            name: "size".into(),
            bitical_type: BiticalType::Integer,
            target_table: TargetTable::FileReferences,
        };
        let col_loc = ColumnDef {
            name: "path".into(),
            bitical_type: BiticalType::String,
            target_table: TargetTable::Locations,
        };
        let col_tag = ColumnDef {
            name: "ext".into(),
            bitical_type: BiticalType::String,
            target_table: TargetTable::BaseTags,
        };
        let col_loc_tag = ColumnDef {
            name: "loc_ext".into(),
            bitical_type: BiticalType::String,
            target_table: TargetTable::TagsByLocation,
        };

        acc.feed(Some(Bitical::Integer(100)), &col_file_ref);
        acc.feed(Some(Bitical::String("/path".into())), &col_loc);
        acc.feed(Some(Bitical::String("rs".into())), &col_tag);
        acc.feed(Some(Bitical::String("rs_loc".into())), &col_loc_tag);

        let res = acc.finish();
        assert_eq!(res.entity_row.id, 123);
        assert_eq!(res.entity_row.values[1], Some(Bitical::Integer(100)));
        assert_eq!(
            res.location_row.values[0],
            Some(Bitical::String("/path".into()))
        );
        assert_eq!(res.tags.len(), 2);
        assert_eq!(res.tags[0].tag_type, "size");
        assert_eq!(res.tags[1].tag_type, "ext");
        assert_eq!(res.location_tags.len(), 2);
        assert_eq!(res.location_tags[0].tag_type, "path");
        assert_eq!(res.location_tags[1].tag_type, "loc_ext");
    }

    #[test]
    fn test_triager_triage_item_full() {
        let registry = TagRegistry::new();
        let triager = ItemTriager::new(&registry);

        let cols = vec![
            ColumnDef {
                name: "size".into(),
                bitical_type: BiticalType::Integer,
                target_table: TargetTable::FileReferences,
            },
            ColumnDef {
                name: "path".into(),
                bitical_type: BiticalType::String,
                target_table: TargetTable::Locations,
            },
            ColumnDef {
                name: "ext".into(),
                bitical_type: BiticalType::String,
                target_table: TargetTable::BaseTags,
            },
        ];
        let vals: Biticals = vec![
            Some(Bitical::Integer(500)),
            Some(Bitical::String("/foo.rs".into())),
            Some(Bitical::String("rs".into())),
        ];

        let res = triager.triage_item(
            ItemId::from(7),
            vals,
            Hashes(ScanHash(123), ScanHash(456)),
            Some(999),
            &cols,
        );

        assert_eq!(res.entity_row.id, 7);
        assert_eq!(res.scan_hash, ScanHash(123));
        assert_eq!(res.basename_scan_hash, ScanHash(456));
        assert_eq!(res.entity_row.values[1], Some(Bitical::Integer(500)));
        assert_eq!(
            res.location_row.values[0],
            Some(Bitical::String("/foo.rs".into()))
        );
    }

    #[test]
    fn test_extract_all_with_race_condition() {
        use std::fs::File;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let registry = TagRegistry::with_standard();
        let triager = ItemTriager::new(&registry);

        let paths = vec![
            dir.path().join("file1.txt"),
            dir.path().join("file2.txt"),
            dir.path().join("file3.txt"),
        ];
        for p in &paths {
            File::create(p).unwrap();
        }

        let entries: Vec<(Option<ItemId>, TempScanEntry)> = paths
            .iter()
            .map(|p| {
                let m = std::fs::metadata(p).unwrap();
                let safe = SafeMetadata::new(&m);
                let entry = ScanEntry::from_path_metadata(p, &safe).unwrap();
                let hash = calc_scanhash(
                    &entry.path.value,
                    entry.mtime.value.0,
                    entry.size.value.0,
                    entry.inode.value,
                    safe.btime(),
                );
                let basename_hash = calc_basename_scan_hash(
                    &entry.path.value,
                    entry.mtime.value.0,
                    entry.size.value.0,
                    entry.inode.value,
                );
                (
                    None,
                    TempScanEntry {
                        entry,
                        hash,
                        basename_hash,
                        is_dir: safe.is_dir(),
                        btime: safe.btime(),
                    },
                )
            })
            .collect();

        std::fs::remove_file(&paths[1]).unwrap();

        let res = triager
            .extract_all(
                entries,
                &std::sync::atomic::AtomicUsize::new(0),
                3,
                None,
            )
            .expect("Should handle missing file");

        assert_eq!(res.len(), 2);
    }

    #[test]
    fn test_assemble_records_id_reuse() {
        let registry = TagRegistry::new();
        let triager = ItemTriager::new(&registry);
        let new_file_key = FileKey::Ref(FileRef::from_u64_pair(0, 2));
        let input = vec![
            ExtractedRow {
                existing_id: Some(ItemId::from(100)),
                values: vec![],
                hashes: Hashes(ScanHash(1), ScanHash(11)),
                file_key: FileKey::Ref(FileRef::from_u64_pair(0, 1)),
                btime: Some(10),
            },
            ExtractedRow {
                existing_id: None,
                values: vec![],
                hashes: Hashes(ScanHash(2), ScanHash(22)),
                file_key: new_file_key.clone(),
                btime: Some(20),
            },
        ];
        let by_file_key: FxHashMap<FileKey, i64> =
            [(new_file_key, 501)].into_iter().collect();

        // 採番済み id（db 役割）を渡すと、新規エントリへ file_key 経由で配られる。
        let results = triager.assemble_records(input, &by_file_key).unwrap();

        assert_eq!(results[0].entity_row.id, 100, "Should reuse existing ID");
        assert_eq!(results[1].entity_row.id, 501, "Should use allocated ID");
    }

    #[test]
    fn test_triager_tags_by_location() {
        let registry = TagRegistry::new();
        let triager = ItemTriager::new(&registry);

        let cols = vec![ColumnDef {
            name: "loc_tag".into(),
            bitical_type: BiticalType::String,
            target_table: TargetTable::TagsByLocation,
        }];
        let vals: Biticals = vec![Some(Bitical::String("val".into()))];

        let res = triager.triage_item(
            ItemId::from(9),
            vals,
            Hashes(ScanHash(1), ScanHash(2)),
            None,
            &cols,
        );

        assert_eq!(res.location_tags.len(), 1);
        assert_eq!(res.location_tags[0].tag_type, "loc_tag");
    }

    #[test]
    fn test_triage_reports_extracting_progress() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let file_path = dir.path().join("file.txt");
        std::fs::write(&file_path, "hello").unwrap();

        let registry = TagRegistry::with_standard();
        let triager = ItemTriager::new(&registry);

        let m = std::fs::metadata(&file_path).unwrap();
        let safe = SafeMetadata::new(&m);
        let entry = ScanEntry::from_path_metadata(&file_path, &safe).unwrap();
        let hash = calc_scanhash(
            &entry.path.value,
            entry.mtime.value.0,
            entry.size.value.0,
            entry.inode.value,
            safe.btime(),
        );
        let basename_hash = calc_basename_scan_hash(
            &entry.path.value,
            entry.mtime.value.0,
            entry.size.value.0,
            entry.inode.value,
        );
        let entries = vec![(
            None,
            TempScanEntry {
                entry,
                hash,
                basename_hash,
                is_dir: safe.is_dir(),
                btime: safe.btime(),
            },
        )];

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = std::sync::Arc::clone(&events);
        let cb = move |p| events_clone.lock().unwrap().push(p);

        let counter = std::sync::atomic::AtomicUsize::new(0);
        let res = triager
            .extract_all(entries, &counter, 1, Some(&cb))
            .unwrap();
        assert_eq!(res.len(), 1);

        let captured = events.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0],
            IndexProgress::Extracting {
                current: 1,
                total: 1
            }
        );
    }

    #[test]
    fn test_triage_pre_flattens_locations_and_file_refs() {
        use std::fs::File;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test_file.rs");
        File::create(&file_path).unwrap();

        let registry = TagRegistry::with_standard();
        let triager = ItemTriager::new(&registry);
        let cols = registry.get_all_columns();

        let values = registry.process_file(&file_path).unwrap();
        let hashes = Hashes(ScanHash(10), ScanHash(20));

        let res =
            triager.triage_item(ItemId::from(1), values, hashes, None, &cols);

        assert!(res.location_tags.iter().any(|t| t.tag_type == "extension"));
        assert!(res.location_tags.iter().any(|t| t.tag_type == "parentdir"));
        assert!(res.location_tags.iter().any(|t| t.tag_type == "filename"));
        assert!(res.location_tags.iter().any(|t| t.tag_type == "path"));
        assert!(res.location_tags.iter().any(|t| t.tag_type == "stem"));
        assert!(res.tags.iter().any(|t| t.tag_type == "size"));
        assert!(res.tags.iter().any(|t| t.tag_type == "mtime"));
        assert!(res.tags.iter().any(|t| t.tag_type == "is_dir"));
        assert!(res.tags.iter().any(|t| t.tag_type == "file_id"));
    }

    #[test]
    fn test_triage_itemfiles_omits_location_tags_and_adds_itemfile_tag() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let slot = dir.path().join("42");
        std::fs::create_dir_all(&slot).unwrap();
        let if_path = slot.join("report.txt");
        std::fs::write(&if_path, "hello").unwrap();

        let registry = TagRegistry::with_standard();
        let triager = ItemTriager::new(&registry);
        let res = triager
            .triage_itemfiles(
                vec![(ItemId::Stored(42), if_path.clone())],
                &Default::default(),
            )
            .unwrap();
        assert_eq!(res.len(), 1);
        let r = &res[0];
        assert!(r.is_itemfile);
        assert_eq!(r.entity_row.id, 42);
        assert!(r.location_tags.is_empty());
        assert!(r.tags.iter().any(|t| t.tag_type == "size"));
        assert!(r.tags.iter().any(|t| {
            t.tag_type == "name"
                && t.value == Bitical::String("report.txt".into())
        }));
        assert!(r.tags.iter().any(|t| {
            t.tag_type == "itemfile"
                && t.value == Bitical::String(if_path.to_string_lossy().into())
        }));
    }

    #[test]
    fn test_allocate_file_ids_avoids_reserved_itemfile_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let reserved = Origin::File.block_lo() + 5;
        let ids = allocate_file_ids(&store, 2, Some(reserved)).unwrap();
        assert_eq!(ids, vec![reserved + 1, reserved + 2]);

        let at_limit = Origin::File.block_hi() - 1;
        assert!(allocate_file_ids(&store, 1, Some(at_limit)).is_err());
        let non_file_max = allocate_file_ids(&store, 1, Some(i64::MAX));
        assert!(non_file_max.is_err());
    }
}
