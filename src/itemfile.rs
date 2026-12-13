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

use crate::config::Config;
use crate::db::identifier;
use crate::query::error::{Warning, WarningSink};
use crate::types::Origin;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const ITEMFILE_DIR_NAME: &str = "itemfile";
pub const VILLA_DIR_PREFIX: &str = ".ttfm_villa_";
pub const INFO_FILE_NAME: &str = "info.toml";

#[cfg(not(unix))]
static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_CREATED_NS: AtomicU64 = AtomicU64::new(0);
static INFO_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbInfo {
    pub created_at: String,
    pub db_created_hash: String,
}

/// `TTFM_HOME` パスから 8 桁の小文字 16 進ハッシュを算出する。
pub fn home_hash(home_dir: &Path) -> String {
    use path_slash::PathExt as _;
    let norm =
        canonical_with_existing_ancestor(home_dir).unwrap_or_else(|| {
            std::path::absolute(home_dir)
                .unwrap_or_else(|_| home_dir.to_path_buf())
        });
    let key = norm.to_slash_lossy();
    let u = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, key.as_bytes());
    let b = u.as_bytes();
    format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
}

/// 指定ホームに対応する Villa ディレクトリ名（`.ttfm_villa_<home_hash>`）を返す。
pub fn villa_dir_name_for_home(home_dir: &Path) -> String {
    format!("{VILLA_DIR_PREFIX}{}", home_hash(home_dir))
}

/// DB 作成日時文字列から `db_<8桁小文字16進>` を算出する。
pub fn db_created_hash(created_at: &str) -> String {
    let u =
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, created_at.as_bytes());
    let b = u.as_bytes();
    format!("db_{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
}

/// 妥当な `<db_created_hash>`（`db_` + 8 桁小文字 16 進）か判定する。
pub fn is_valid_db_created_hash(s: &str) -> bool {
    let Some(hex) = s.strip_prefix("db_") else {
        return false;
    };
    hex.len() == 8
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 指定ディレクトリ内の `info.toml` を読み込む（存在しなければ `None`）。
pub fn load_db_info(dir: &Path) -> Result<Option<DbInfo>> {
    let path = dir.join(INFO_FILE_NAME);
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let info: DbInfo = toml::from_str(&raw).with_context(|| {
                format!("failed to parse {}", path.display())
            })?;
            if !is_valid_db_created_hash(&info.db_created_hash) {
                bail!(
                    "invalid db_created_hash '{}' in {}",
                    info.db_created_hash,
                    path.display()
                );
            }
            Ok(Some(info))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("failed to read {}", path.display()))
        }
    }
}

/// `info.toml` を指定ディレクトリへアトミックに書き出す。
pub fn write_db_info(dir: &Path, info: &DbInfo) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let body = toml::to_string_pretty(info)?;
    let seq = INFO_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".ttfm-info-{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, dir.join(INFO_FILE_NAME))?;
    Ok(())
}

fn next_created_at() -> String {
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as u64)
        .unwrap_or(0);
    let mut prev = LAST_CREATED_NS.load(Ordering::Relaxed);
    let chosen = loop {
        let cand = now_ns.max(prev.saturating_add(1));
        match LAST_CREATED_NS.compare_exchange_weak(
            prev,
            cand,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break cand,
            Err(cur) => prev = cur,
        }
    };
    chrono::DateTime::from_timestamp_nanos(chosen as i64)
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// `db/info.toml` が無ければ新規発行して保存し、存在すれば読み込んで返す。
pub fn ensure_db_info(db_dir: &Path) -> Result<DbInfo> {
    if let Some(info) = load_db_info(db_dir)? {
        return Ok(info);
    }
    let created_at = next_created_at();
    let hash = db_created_hash(&created_at);
    let info = DbInfo {
        created_at,
        db_created_hash: hash,
    };
    write_db_info(db_dir, &info)?;
    Ok(info)
}

/// Villa ルート配下の指定世代ディレクトリ (`<villa>/<db_created_hash>`) を返す。
pub fn current_villa_dir(villa_root: &Path, db_hash: &str) -> PathBuf {
    villa_root.join(db_hash)
}

/// Villa ルート配下の指定世代の `itemfile/` ディレクトリを返す。
pub fn current_villa_itemfile_dir(villa_root: &Path, db_hash: &str) -> PathBuf {
    villa_root.join(db_hash).join(ITEMFILE_DIR_NAME)
}

/// `$item_id` 形式のスロットディレクトリ名を返す。
pub fn itemfile_dir_name(item_id: i64) -> String {
    item_id.to_string()
}

/// スロットディレクトリ名から元の `item_id` を復元する（`Origin::File` 区画のみ許可）。
pub fn parse_itemfile_dir_id(name: &str) -> Option<i64> {
    // 整数または File(...) 表記を順に試すため片側の変換失敗は無視する。
    let id = name
        .parse::<i64>()
        .ok()
        .or_else(|| identifier::parse(name).ok())?;
    (Origin::within(id) == Origin::File).then_some(id)
}

/// `itemfile/<item_id>/<filename>` から親ディレクトリ名の `item_id` を復元する。
pub fn parse_itemfile_id(path: &Path) -> Option<i64> {
    let _ = path.file_name()?;
    let dir_name = path.parent()?.file_name()?.to_str()?;
    parse_itemfile_dir_id(dir_name)
}

/// `<item_id>/<filename>` の相対パスを返す。
pub fn itemfile_relative_path(item_id: i64, filename: &str) -> PathBuf {
    PathBuf::from(itemfile_dir_name(item_id)).join(filename)
}

/// Itemfile 実ファイル削除・移動後に空になった `<item_id>/` スロットディレクトリを削除する。
pub fn remove_empty_itemfile_slot(itemfile_path: &Path) {
    let Some(slot_dir) = itemfile_path.parent() else {
        return;
    };
    let Some(name) = slot_dir.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if parse_itemfile_dir_id(name).is_none() {
        return;
    }
    // 非空または既に存在しない場合は削除対象外として無害に無視する。
    let _ = std::fs::remove_dir(slot_dir);
}

/// パス自身または存在する最寄りの祖先ディレクトリを返す。
pub fn existing_parent(p: &Path) -> &Path {
    let mut cur = p;
    while !cur.exists() {
        match cur.parent() {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    cur
}

/// パスが属するファイルシステムのデバイス識別子を返す。
pub fn device_of(path: &Path) -> Result<u64> {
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

/// ディレクトリに書き込み可能か判定する（Unix では `access` を用い mtime を変更しない）。
pub fn writable(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let target = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        if !target.is_dir() {
            return false;
        }
        let Ok(c_path) = CString::new(target.as_os_str().as_bytes()) else {
            // NUL バイトを含む無効なパスのため書き込み不可とする。
            return false;
        };
        // SAFETY: c_path is a valid NUL-terminated string alive for this call.
        unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe =
            dir.join(format!(".ttfm-write-probe-{}-{seq}", std::process::id()));
        let ok = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .is_ok();
        if ok {
            // 直前に自分が作成したプローブファイルのみ後始末として削除する。
            std::fs::remove_file(&probe).ok();
        }
        ok
    }
}

/// パスが属するマウントポイントを返す（シンボリックリンク解決済み）。
pub fn find_mount_root(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let anchor = existing_parent(&abs);
    let resolved =
        std::fs::canonicalize(anchor).unwrap_or_else(|_| anchor.to_path_buf());
    find_mount_root_with(&resolved, &device_of)
}

/// `dev_fn` を注入してマウントルートを探索するテスト可能な実装。
pub fn find_mount_root_with(
    abs: &Path,
    dev_fn: &dyn Fn(&Path) -> Result<u64>,
) -> Result<PathBuf> {
    let anchor = existing_parent(abs);
    let target_dev = dev_fn(anchor)?;
    let mut cur = anchor.to_path_buf();
    while let Some(parent) = cur.parent() {
        if parent.as_os_str().is_empty() {
            break;
        }
        match dev_fn(parent) {
            Ok(d) if d == target_dev => cur = parent.to_path_buf(),
            Ok(_) => break,
            Err(_) => break,
        }
    }
    Ok(cur)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedVilla {
    pub path: PathBuf,
    pub drive_root: PathBuf,
    pub fallback_from_root: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemfileDest {
    pub path: PathBuf,
    pub new_villa: Option<PlannedVilla>,
}

/// Itemfile の移動先（Home または TTFM Villa）を解決する。
pub fn resolve_itemfile_destination(
    item_id: i64,
    src_path: &Path,
    home_dir: &Path,
    db_hash: &str,
    registered_villas: &[PathBuf],
    planned_villas: &[PlannedVilla],
) -> Result<ItemfileDest> {
    resolve_itemfile_destination_core(
        item_id,
        src_path,
        None,
        home_dir,
        db_hash,
        registered_villas,
        planned_villas,
        &device_of,
        &writable,
        &|p| p.exists(),
        &find_mount_root,
    )
}

/// 削除対象ディレクトリ配下をフォールバック候補から除外して Itemfile の移動先を解決する。
pub fn resolve_itemfile_destination_excluding_dir(
    item_id: i64,
    src_path: &Path,
    exclude_dir: &Path,
    home_dir: &Path,
    db_hash: &str,
    registered_villas: &[PathBuf],
    planned_villas: &[PlannedVilla],
) -> Result<ItemfileDest> {
    resolve_itemfile_destination_core(
        item_id,
        src_path,
        Some(exclude_dir),
        home_dir,
        db_hash,
        registered_villas,
        planned_villas,
        &device_of,
        &writable,
        &|p| p.exists(),
        &find_mount_root,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_itemfile_destination_with(
    item_id: i64,
    src_path: &Path,
    home_dir: &Path,
    db_hash: &str,
    registered_villas: &[PathBuf],
    planned_villas: &[PlannedVilla],
    dev_fn: &dyn Fn(&Path) -> Result<u64>,
    writable_fn: &dyn Fn(&Path) -> bool,
    exists_fn: &dyn Fn(&Path) -> bool,
    mount_root_fn: &dyn Fn(&Path) -> Result<PathBuf>,
) -> Result<ItemfileDest> {
    resolve_itemfile_destination_core(
        item_id,
        src_path,
        None,
        home_dir,
        db_hash,
        registered_villas,
        planned_villas,
        dev_fn,
        writable_fn,
        exists_fn,
        mount_root_fn,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_itemfile_destination_core(
    item_id: i64,
    src_path: &Path,
    exclude_dir: Option<&Path>,
    home_dir: &Path,
    db_hash: &str,
    registered_villas: &[PathBuf],
    planned_villas: &[PlannedVilla],
    dev_fn: &dyn Fn(&Path) -> Result<u64>,
    writable_fn: &dyn Fn(&Path) -> bool,
    exists_fn: &dyn Fn(&Path) -> bool,
    mount_root_fn: &dyn Fn(&Path) -> Result<PathBuf>,
) -> Result<ItemfileDest> {
    let home_itemfile_dir = home_dir.join(ITEMFILE_DIR_NAME);
    let src_anchor = existing_parent_with(src_path, exists_fn);
    let src_dev = dev_fn(src_anchor)?;
    let home_anchor = existing_parent_with(&home_itemfile_dir, exists_fn);
    let home_dev = dev_fn(home_anchor)?;
    let slot_dir = itemfile_dir_name(item_id);

    if src_dev == home_dev {
        if !writable_fn(home_anchor) {
            bail!("cannot write {:?}", home_anchor);
        }
        return Ok(ItemfileDest {
            path: home_itemfile_dir.join(&slot_dir),
            new_villa: None,
        });
    }

    if let Some(villa) =
        find_existing_villa(src_dev, registered_villas, dev_fn, exists_fn)
    {
        check_villa_writable(&villa, db_hash, writable_fn, exists_fn)?;
        return Ok(ItemfileDest {
            path: current_villa_itemfile_dir(&villa, db_hash).join(&slot_dir),
            new_villa: None,
        });
    }

    if let Some(pv) =
        find_planned_villa(src_dev, planned_villas, dev_fn, exists_fn)
    {
        return Ok(ItemfileDest {
            path: current_villa_itemfile_dir(&pv.path, db_hash).join(&slot_dir),
            new_villa: None,
        });
    }

    let villa_name = villa_dir_name_for_home(home_dir);
    let drive_root = mount_root_fn(src_path)?;
    let root_villa = drive_root.join(&villa_name);
    if can_place_villa(
        &root_villa,
        &drive_root,
        db_hash,
        writable_fn,
        exists_fn,
    ) {
        let pv = PlannedVilla {
            path: root_villa.clone(),
            drive_root,
            fallback_from_root: false,
        };
        return Ok(ItemfileDest {
            path: current_villa_itemfile_dir(&root_villa, db_hash)
                .join(&slot_dir),
            new_villa: Some(pv),
        });
    }

    let fallback_parent = fallback_parent_for(src_path, exclude_dir);
    let parent_villa = fallback_parent.join(&villa_name);
    if can_place_villa(
        &parent_villa,
        fallback_parent,
        db_hash,
        writable_fn,
        exists_fn,
    ) {
        let pv = PlannedVilla {
            path: parent_villa.clone(),
            drive_root,
            fallback_from_root: true,
        };
        return Ok(ItemfileDest {
            path: current_villa_itemfile_dir(&parent_villa, db_hash)
                .join(&slot_dir),
            new_villa: Some(pv),
        });
    }

    bail!(
        "cannot create {} on {:?} or {:?}",
        villa_name,
        drive_root,
        fallback_parent
    )
}

fn fallback_parent_for<'a>(
    src_path: &'a Path,
    exclude_dir: Option<&'a Path>,
) -> &'a Path {
    let raw_parent = src_path.parent().unwrap_or_else(|| Path::new("."));
    let Some(excl) = exclude_dir else {
        return raw_parent;
    };
    if raw_parent.starts_with(excl) {
        excl.parent().unwrap_or_else(|| Path::new("."))
    } else {
        raw_parent
    }
}

fn existing_parent_with<'a>(
    p: &'a Path,
    exists_fn: &dyn Fn(&Path) -> bool,
) -> &'a Path {
    let mut cur = p;
    while !exists_fn(cur) {
        match cur.parent() {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    cur
}

fn find_existing_villa(
    src_dev: u64,
    registered_villas: &[PathBuf],
    dev_fn: &dyn Fn(&Path) -> Result<u64>,
    exists_fn: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    for v in registered_villas {
        if !exists_fn(v) {
            continue;
        }
        // 未接続・アクセス不可 Villa の dev 取得失敗は次候補探索を続けるため無視する。
        if let Ok(d) = dev_fn(v) {
            if d == src_dev {
                return Some(v.clone());
            }
        }
    }
    None
}

fn find_planned_villa<'a>(
    src_dev: u64,
    planned_villas: &'a [PlannedVilla],
    dev_fn: &dyn Fn(&Path) -> Result<u64>,
    exists_fn: &dyn Fn(&Path) -> bool,
) -> Option<&'a PlannedVilla> {
    for pv in planned_villas {
        let anchor = if exists_fn(&pv.path) {
            pv.path.as_path()
        } else if exists_fn(&pv.drive_root) {
            pv.drive_root.as_path()
        } else {
            existing_parent_with(&pv.path, exists_fn)
        };
        // 計画中アンカーの dev 取得失敗は一致なしとして次候補へ進む。
        if let Ok(d) = dev_fn(anchor) {
            if d == src_dev {
                return Some(pv);
            }
        }
    }
    None
}

fn can_place_villa(
    villa: &Path,
    parent: &Path,
    db_hash: &str,
    writable_fn: &dyn Fn(&Path) -> bool,
    exists_fn: &dyn Fn(&Path) -> bool,
) -> bool {
    if !exists_fn(villa) {
        return exists_fn(parent) && writable_fn(parent);
    }
    let if_dir = current_villa_itemfile_dir(villa, db_hash);
    if exists_fn(&if_dir) {
        return writable_fn(&if_dir);
    }
    let gen_dir = current_villa_dir(villa, db_hash);
    if exists_fn(&gen_dir) {
        return writable_fn(&gen_dir);
    }
    writable_fn(villa)
}

fn check_villa_writable(
    villa: &Path,
    db_hash: &str,
    writable_fn: &dyn Fn(&Path) -> bool,
    exists_fn: &dyn Fn(&Path) -> bool,
) -> Result<()> {
    let if_dir = current_villa_itemfile_dir(villa, db_hash);
    let gen_dir = current_villa_dir(villa, db_hash);
    let check_dir = if exists_fn(&if_dir) {
        if_dir
    } else if exists_fn(&gen_dir) {
        gen_dir
    } else {
        villa.to_path_buf()
    };
    if !writable_fn(&check_dir) {
        bail!("cannot write {:?}", check_dir);
    }
    Ok(())
}

/// 登録済み Villa またはパス内の `.ttfm_villa_*` の現行世代が不在ならそのパスを返す。
pub fn detect_absent_villa(
    itemfile_path: &Path,
    registered_villas: &[PathBuf],
    db_hash: &str,
) -> Option<PathBuf> {
    for v in registered_villas {
        if itemfile_path.starts_with(v) {
            let if_dir = current_villa_itemfile_dir(v, db_hash);
            if !v.exists() || !if_dir.exists() {
                return Some(v.clone());
            }
            return None;
        }
    }
    let mut cur = PathBuf::new();
    for comp in itemfile_path.components() {
        cur.push(comp);
        if let Component::Normal(name) = comp {
            if name.to_string_lossy().starts_with(VILLA_DIR_PREFIX) {
                let if_dir = current_villa_itemfile_dir(&cur, db_hash);
                if !cur.exists() || !if_dir.exists() {
                    return Some(cur);
                }
                return None;
            }
        }
    }
    None
}

/// システムコールを発行せず、事前正規化済みの管理領域と照合する高速除外判定。
pub fn is_managed_excluded_path_fast(
    path: &Path,
    db_dir: &Path,
    itemfile_dir: &Path,
    villa_paths: &[PathBuf],
    self_villa_name: &str,
) -> bool {
    if path_has_component(path, self_villa_name) {
        return true;
    }
    if path.starts_with(db_dir) || path.starts_with(itemfile_dir) {
        return true;
    }
    villa_paths.iter().any(|v| path.starts_with(v))
}

/// 通常スキャンや移動先検証で除外すべき管理ディレクトリ（db / itemfile / 自 Home Villa / 登録 Villa）か判定する。
pub fn is_managed_excluded_path(
    path: &Path,
    db_dir: &Path,
    itemfile_dir: &Path,
    villa_paths: &[PathBuf],
    self_villa_name: &str,
) -> bool {
    if is_managed_excluded_path_fast(
        path,
        db_dir,
        itemfile_dir,
        villa_paths,
        self_villa_name,
    ) {
        return true;
    }
    let Some(canon) = canonical_with_existing_ancestor(path) else {
        return false;
    };
    let canon_db = db_dir
        .canonicalize()
        .unwrap_or_else(|_| db_dir.to_path_buf());
    let canon_if = itemfile_dir
        .canonicalize()
        .unwrap_or_else(|_| itemfile_dir.to_path_buf());
    if canon.starts_with(&canon_db) || canon.starts_with(&canon_if) {
        return true;
    }
    villa_paths.iter().any(|v| {
        let cv = v.canonicalize().unwrap_or_else(|_| v.clone());
        canon.starts_with(&cv)
    })
}

/// 指定ディレクトリが管理領域（db / itemfile / 登録 Villa）自身またはその親であるか判定する。
pub fn contains_managed_dir(
    dir: &Path,
    db_dir: &Path,
    itemfile_dir: &Path,
    villa_paths: &[PathBuf],
) -> bool {
    let managed = std::iter::once(db_dir)
        .chain(std::iter::once(itemfile_dir))
        .chain(villa_paths.iter().map(PathBuf::as_path));
    let canon_dir = canonical_with_existing_ancestor(dir);
    for m in managed {
        if m.starts_with(dir) {
            return true;
        }
        let Some(ref cd) = canon_dir else {
            continue;
        };
        let cm = canonical_with_existing_ancestor(m)
            .unwrap_or_else(|| m.to_path_buf());
        if cm.starts_with(cd) {
            return true;
        }
    }
    false
}

fn canonical_with_existing_ancestor(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let abs = std::path::absolute(path).ok()?;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        let name = cur.file_name()?.to_os_string();
        tail.push(name);
        cur = cur.parent()?;
    }
    let mut resolved = cur.canonicalize().ok()?;
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    Some(resolved)
}

fn path_has_component(path: &Path, target: &str) -> bool {
    !target.is_empty()
        && path.components().any(|c| match c {
            Component::Normal(s) => s == target,
            _ => false,
        })
}

fn list_villa_generation_dirs(villa: &Path) -> Option<Vec<(String, PathBuf)>> {
    // 権限不足等で read_dir できない Villa はアクセス不可として None を返す。
    let entries = std::fs::read_dir(villa).ok()?;
    let mut gens = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            // 読み取り中に失敗したエントリがあれば不完全走査を避けスキップする。
            return None;
        };
        let Ok(ft) = entry.file_type() else {
            // 種別取得不能なエントリがあれば安全側でアクセス不可扱いとする。
            return None;
        };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_valid_db_created_hash(&name) {
            gens.push((name, entry.path()));
        }
    }
    gens.sort_by(|a, b| a.0.cmp(&b.0));
    Some(gens)
}

/// アクセス可能な `itemfile/` ディレクトリ一覧と、不在の Villa パス一覧を返す。
pub fn accessible_itemfile_dirs(
    home_itemfile_dir: &Path,
    villas: &[PathBuf],
    db_hash: &str,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let mut absent = Vec::new();

    if home_itemfile_dir.is_dir() {
        dirs.push(home_itemfile_dir.to_path_buf());
    }

    for villa in villas {
        let if_dir = current_villa_itemfile_dir(villa, db_hash);
        // 権限不足等で read_dir できない Villa はアクセス不可として absent 扱いとする。
        if villa.is_dir()
            && if_dir.is_dir()
            && std::fs::read_dir(&if_dir).is_ok()
        {
            if !dirs.contains(&if_dir) {
                dirs.push(if_dir);
            }
        } else {
            absent.push(villa.clone());
        }
    }

    (dirs, absent)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessibleItemfiles {
    pub items: Vec<(i64, PathBuf)>,
    pub accessible_dirs: Vec<PathBuf>,
    pub absent_villas: Vec<PathBuf>,
    pub stale_generations: Vec<(PathBuf, String)>,
    pub invalid_dirs: Vec<PathBuf>,
}

enum SlotContent {
    Empty,
    Single(PathBuf),
    Invalid,
}

fn inspect_slot_dir(slot_dir: &Path) -> Result<SlotContent> {
    let mut regular: Option<PathBuf> = None;
    let mut count = 0usize;
    for entry in std::fs::read_dir(slot_dir)? {
        let entry = entry?;
        count += 1;
        if count > 1 || !entry.file_type()?.is_file() {
            return Ok(SlotContent::Invalid);
        }
        regular = Some(entry.path());
    }
    Ok(match regular {
        Some(p) => SlotContent::Single(p),
        None => SlotContent::Empty,
    })
}

fn read_itemfile_dir(
    dir: &Path,
) -> Result<(Vec<(i64, PathBuf)>, Vec<PathBuf>)> {
    let mut out = Vec::new();
    let mut invalid = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(id) = parse_itemfile_dir_id(name_str) else {
            continue;
        };
        let slot_path = entry.path();
        match inspect_slot_dir(&slot_path)? {
            SlotContent::Empty => {}
            SlotContent::Single(p) => out.push((id, p)),
            SlotContent::Invalid => invalid.push(slot_path),
        }
    }
    Ok((out, invalid))
}

/// Home と登録済み Villa を走査し、Itemfile 一覧・対象ディレクトリ・不在 Villa・旧世代一覧を返す。
pub fn scan_accessible_itemfiles(
    home_itemfile_dir: &Path,
    villas: &[PathBuf],
    db_hash: &str,
) -> Result<AccessibleItemfiles> {
    let mut items = Vec::new();
    let mut accessible_dirs = Vec::new();
    let mut absent_villas = Vec::new();
    let mut stale_generations = Vec::new();
    let mut invalid_dirs = Vec::new();

    if home_itemfile_dir.is_dir() {
        let (home_items, bad) = read_itemfile_dir(home_itemfile_dir)
            .with_context(|| {
                format!("cannot read itemfile dir {home_itemfile_dir:?}")
            })?;
        items.extend(home_items);
        invalid_dirs.extend(bad);
        accessible_dirs.push(home_itemfile_dir.to_path_buf());
    }

    for villa in villas {
        if !villa.is_dir() {
            absent_villas.push(villa.clone());
            continue;
        }
        let Some(gens) = list_villa_generation_dirs(villa) else {
            absent_villas.push(villa.clone());
            continue;
        };
        for (gen_hash, _) in &gens {
            if gen_hash != db_hash {
                stale_generations.push((villa.clone(), gen_hash.clone()));
            }
        }
        let if_dir = current_villa_itemfile_dir(villa, db_hash);
        if accessible_dirs.contains(&if_dir) {
            continue;
        }
        let gen_dir = current_villa_dir(villa, db_hash);
        if if_dir.is_dir() {
            match read_itemfile_dir(&if_dir) {
                Ok((villa_items, bad)) => {
                    accessible_dirs.push(if_dir);
                    items.extend(villa_items);
                    invalid_dirs.extend(bad);
                }
                // 権限不足等で読み取れない Villa はスキップし absent 扱いとする。
                Err(_) => absent_villas.push(villa.clone()),
            }
        } else if gen_dir.exists() && std::fs::read_dir(&gen_dir).is_err() {
            absent_villas.push(villa.clone());
        } else {
            accessible_dirs.push(if_dir);
        }
    }

    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(AccessibleItemfiles {
        items,
        accessible_dirs,
        absent_villas,
        stale_generations,
        invalid_dirs,
    })
}

/// アクセス可能な全 Itemfile (`(item_id, path)`) と不在の Villa パス一覧を収集する（シンボリックリンク除外）。
pub fn collect_accessible_itemfiles(
    home_itemfile_dir: &Path,
    villas: &[PathBuf],
    db_hash: &str,
) -> Result<(Vec<(i64, PathBuf)>, Vec<PathBuf>)> {
    let scanned =
        scan_accessible_itemfiles(home_itemfile_dir, villas, db_hash)?;
    Ok((scanned.items, scanned.absent_villas))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearAllTarget {
    Current,
    Generation(String),
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearAllPlan {
    pub target: ClearAllTarget,
    pub current_db_hash: Option<String>,
    pub delete_db: bool,
    pub home_itemfiles: Vec<PathBuf>,
    pub villa_gen_dirs: Vec<PathBuf>,
    pub itemfile_count: usize,
    pub absent_villas: Vec<PathBuf>,
}

/// ホームディレクトリ配下の `db/info.toml` を参照して `clear --all` 対象を解決する。
pub fn resolve_clear_all_for_home(
    home_dir: &Path,
    arg: Option<&str>,
) -> Result<ClearAllTarget> {
    let cur = load_db_info(&home_dir.join("db"))?
        .map(|i| i.db_created_hash)
        .unwrap_or_default();
    resolve_clear_all_target(arg, &cur)
}

/// `ttfm clear --all` の対象指定（省略 / `<db_created_hash>` / `*`）を解決する。
pub fn resolve_clear_all_target(
    arg: Option<&str>,
    current_db_hash: &str,
) -> Result<ClearAllTarget> {
    match arg {
        None => Ok(ClearAllTarget::Current),
        Some("*") => Ok(ClearAllTarget::All),
        Some(s) if !current_db_hash.is_empty() && s == current_db_hash => {
            Ok(ClearAllTarget::Current)
        }
        Some(s) if is_valid_db_created_hash(s) => {
            Ok(ClearAllTarget::Generation(s.to_string()))
        }
        Some(s) => {
            bail!("invalid generation id '{s}'; expected 'db_<8 hex>' or '*'")
        }
    }
}

fn collect_villa_clear_targets(
    villa: &Path,
    target: &ClearAllTarget,
    current_db_hash: Option<&str>,
) -> Option<(Vec<PathBuf>, usize)> {
    let gens = list_villa_generation_dirs(villa)?;
    let mut dirs = Vec::new();
    let mut count = 0usize;
    for (gen_hash, gen_path) in gens {
        let matched = match target {
            ClearAllTarget::Current => {
                current_db_hash == Some(gen_hash.as_str())
            }
            ClearAllTarget::Generation(ref g) => g == &gen_hash,
            ClearAllTarget::All => true,
        };
        if !matched {
            continue;
        }
        let if_dir = gen_path.join(ITEMFILE_DIR_NAME);
        if if_dir.is_dir() {
            // 権限不足等で読めない場合は Villa 全体を不在扱いとして中断する。
            let (items, _) = read_itemfile_dir(&if_dir).ok()?;
            count += items.len();
        }
        dirs.push(gen_path);
    }
    Some((dirs, count))
}

/// `ttfm clear --all` 用の削除計画を組み立てる。
pub fn inspect_clear_all(
    home_dir: &Path,
    target: ClearAllTarget,
) -> Result<ClearAllPlan> {
    let config = Config::try_load_from_dir(home_dir)?;
    let current_db_hash =
        load_db_info(&home_dir.join("db"))?.map(|i| i.db_created_hash);
    let delete_db =
        matches!(target, ClearAllTarget::Current | ClearAllTarget::All);
    let home_if = home_dir.join(ITEMFILE_DIR_NAME);
    let home_itemfiles = if delete_db && home_if.is_dir() {
        let (items, _) = read_itemfile_dir(&home_if)
            .with_context(|| format!("cannot read itemfile dir {home_if:?}"))?;
        items.into_iter().map(|(_, p)| p).collect()
    } else {
        Vec::new()
    };

    let mut villa_gen_dirs = Vec::new();
    let mut absent_villas = Vec::new();
    let mut itemfile_count = home_itemfiles.len();

    for villa in &config.villa.paths {
        if !villa.is_dir() {
            absent_villas.push(villa.clone());
            continue;
        }
        let Some((dirs, count)) = collect_villa_clear_targets(
            villa,
            &target,
            current_db_hash.as_deref(),
        ) else {
            absent_villas.push(villa.clone());
            continue;
        };
        itemfile_count += count;
        villa_gen_dirs.extend(dirs);
    }

    Ok(ClearAllPlan {
        target,
        current_db_hash,
        delete_db,
        home_itemfiles,
        villa_gen_dirs,
        itemfile_count,
        absent_villas,
    })
}

/// `ttfm clear --all` 用にアクセス可能な Itemfile パス一覧と不在 Villa 一覧を返す。
pub fn inspect_itemfiles_for_clear(
    home_dir: &Path,
    target: ClearAllTarget,
) -> Result<(ClearAllPlan, Vec<PathBuf>)> {
    let plan = inspect_clear_all(home_dir, target)?;
    let absent = plan.absent_villas.clone();
    Ok((plan, absent))
}

/// `clear --all` 確認プロンプト用の Itemfile / 不在 Villa 警告文面を生成する。
pub fn format_clear_all_warning(
    accessible_count: usize,
    absent_villas: &[PathBuf],
    current_hash: Option<&str>,
) -> String {
    let absent_list: Vec<String> = absent_villas
        .iter()
        .map(|v| v.display().to_string())
        .collect();
    let cleanup_hint = current_hash
        .map(|h| {
            format!(
                "; run 'ttfm clear --all {h}' after reconnecting to clean up"
            )
        })
        .unwrap_or_default();
    match (accessible_count > 0, !absent_villas.is_empty()) {
        (true, true) => format!(
            "[WARNING: {accessible_count} itemfile(s) will be permanently \
             deleted; {} absent villa(s) skipped: {}{cleanup_hint}]",
            absent_villas.len(),
            absent_list.join(", ")
        ),
        (true, false) => format!(
            "[WARNING: {accessible_count} itemfile(s) will be permanently deleted]"
        ),
        (false, true) => format!(
            "[WARNING: {} absent villa(s) skipped ({}); DB records \
             including tags for their itemfiles will be deleted{cleanup_hint}]",
            absent_villas.len(),
            absent_list.join(", ")
        ),
        (false, false) => String::new(),
    }
}

/// 不在 Villa 一覧を `WarningSink` へ出力する。
pub fn warn_absent_villas(absent: &[PathBuf], sink: &mut dyn WarningSink) {
    for villa in absent {
        sink.warn(Warning(format!(
            "TTFM Villa '{}' is not accessible; its itemfiles were skipped.",
            villa.display()
        )));
    }
}

/// `clear --all` で不在 Villa が残った場合に再接続後の削除コマンドを案内する。
pub fn warn_absent_villas_for_clear(
    absent: &[PathBuf],
    current_hash: Option<&str>,
    sink: &mut dyn WarningSink,
) {
    warn_absent_villas(absent, sink);
    if !absent.is_empty() {
        if let Some(h) = current_hash {
            sink.warn(Warning(format!(
                "After reconnecting absent Villa(s), run \
                 'ttfm clear --all {h}' to remove leftover generation data."
            )));
        }
    }
}

/// 計画された Home の Itemfile および対象世代ディレクトリを削除する（親 Villa ルートは残す）。
pub fn execute_clear_all_itemfiles(plan: &ClearAllPlan) -> Result<usize> {
    let mut removed = delete_itemfile_paths(&plan.home_itemfiles)?;
    for gen_dir in &plan.villa_gen_dirs {
        let if_dir = gen_dir.join(ITEMFILE_DIR_NAME);
        if if_dir.is_dir() {
            let (items, _) = read_itemfile_dir(&if_dir)?;
            removed += items.len();
        }
        std::fs::remove_dir_all(gen_dir).with_context(|| {
            format!("failed to remove villa generation {gen_dir:?}")
        })?;
    }
    Ok(removed)
}

/// 指定された Itemfile パス群を削除し、空になった `<item_id>/` ディレクトリも取り除く。
pub fn delete_itemfile_paths(paths: &[PathBuf]) -> Result<usize> {
    let mut removed = 0usize;
    for path in paths {
        std::fs::remove_file(path)
            .with_context(|| format!("failed to remove itemfile {path:?}"))?;
        remove_empty_itemfile_slot(path);
        removed += 1;
    }
    Ok(removed)
}

/// `ttfm clear --all` でアクセス可能な現行世代の Itemfile 実ファイルを削除する（空 Villa は残す）。
pub fn clear_all_itemfiles(
    home_dir: &Path,
    sink: &mut dyn WarningSink,
) -> Result<usize> {
    let plan = inspect_clear_all(home_dir, ClearAllTarget::Current)?;
    warn_absent_villas_for_clear(
        &plan.absent_villas,
        plan.current_db_hash.as_deref(),
        sink,
    );
    execute_clear_all_itemfiles(&plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_itemfile_dir_name_and_parse_id() {
        use crate::types::Origin;
        assert_eq!(itemfile_dir_name(42), "42");
        let file_id = Origin::File.block_lo() + 42;
        let p = PathBuf::from(format!("/tmp/itemfile/{file_id}/report.txt"));
        assert_eq!(parse_itemfile_id(&p), Some(file_id));
        assert_eq!(
            itemfile_relative_path(file_id, "report.txt"),
            PathBuf::from(format!("{file_id}/report.txt"))
        );
        assert_eq!(
            parse_itemfile_id(Path::new("/tmp/File(7)/a.txt")),
            Some(Origin::File.block_lo() + 7)
        );
        // Reject non-File blocks, negative IDs, i64::MAX, and invalid names
        assert_eq!(parse_itemfile_id(Path::new("/tmp/10/a.txt")), None);
        assert_eq!(parse_itemfile_id(Path::new("/tmp/-1/a.txt")), None);
        assert_eq!(
            parse_itemfile_id(Path::new("/tmp/576460752303423488/a.txt")),
            None
        );
        assert_eq!(parse_itemfile_id(Path::new("/tmp/Plg(0)/a.txt")), None);
        assert_eq!(
            parse_itemfile_id(Path::new(&format!("/tmp/{}/a.txt", i64::MAX))),
            None
        );
        assert_eq!(parse_itemfile_id(Path::new("/tmp/abc/a.txt")), None);
        assert_eq!(parse_itemfile_id(Path::new("/a.txt")), None);
    }

    #[test]
    fn test_remove_empty_itemfile_slot() {
        let dir = tempdir().unwrap();
        let file_id = Origin::File.block_lo() + 3;
        let slot = dir.path().join(file_id.to_string());
        std::fs::create_dir_all(&slot).unwrap();
        let fp = slot.join("a.txt");
        std::fs::write(&fp, "x").unwrap();

        // Non-empty slot is kept
        remove_empty_itemfile_slot(&fp);
        assert!(slot.exists());

        // Empty slot is removed
        std::fs::remove_file(&fp).unwrap();
        remove_empty_itemfile_slot(&fp);
        assert!(!slot.exists());

        // Non-slot directory (e.g. non-File id or normal name) is never removed
        let non_slot = dir.path().join("normal_dir");
        std::fs::create_dir_all(&non_slot).unwrap();
        remove_empty_itemfile_slot(&non_slot.join("a.txt"));
        assert!(non_slot.exists());
    }

    #[test]
    fn test_writable_concurrent_threads_and_no_probe_leftover() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_path_buf();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let p = path.clone();
                    s.spawn(move || writable(&p))
                })
                .collect();
            for h in handles {
                assert!(h.join().unwrap());
            }
        });
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_find_mount_root_resolves_symlink_path() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let real_sub = base.join("real/sub");
        std::fs::create_dir_all(&real_sub).unwrap();
        let link = base.join("link_sub");
        std::os::unix::fs::symlink(&real_sub, &link).unwrap();
        let file_via_link = link.join("a.txt");
        let root_via_link = find_mount_root(&file_via_link).unwrap();
        let root_direct = find_mount_root(&real_sub.join("a.txt")).unwrap();
        assert_eq!(root_via_link, root_direct);
    }

    #[test]
    fn test_find_mount_root_with_mock_devices() {
        let dir = tempdir().unwrap();
        let mount = dir.path().join("mnt");
        let sub = mount.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("f.txt");
        std::fs::write(&file, "x").unwrap();

        let dev_fn = |p: &Path| -> Result<u64> {
            if p.starts_with(&mount) {
                Ok(200)
            } else {
                Ok(100)
            }
        };
        let root = find_mount_root_with(&file, &dev_fn).unwrap();
        assert_eq!(root, mount);
    }

    #[test]
    fn test_resolve_destination_same_device_uses_home() {
        let dev_fn = |_: &Path| Ok(100);
        let writable_fn = |_: &Path| true;
        let exists_fn =
            |p: &Path| p == Path::new("/") || p == Path::new("/home");
        let mount_fn = |_: &Path| Ok(PathBuf::from("/"));

        let res = resolve_itemfile_destination_with(
            123,
            Path::new("/home/user/doc.txt"),
            Path::new("/home/.ttfm"),
            "db_11111111",
            &[],
            &[],
            &dev_fn,
            &writable_fn,
            &exists_fn,
            &mount_fn,
        )
        .unwrap();
        assert_eq!(res.path, PathBuf::from("/home/.ttfm/itemfile/123"));
        assert!(res.new_villa.is_none());
    }

    #[test]
    fn test_resolve_destination_cross_device_root_and_fallback() {
        let dev_fn = |p: &Path| -> Result<u64> {
            if p.starts_with("/mnt/d") {
                Ok(200)
            } else {
                Ok(100)
            }
        };
        let exists_fn = |p: &Path| {
            p == Path::new("/")
                || p == Path::new("/home")
                || p == Path::new("/mnt/d")
                || p == Path::new("/mnt/d/work")
        };
        let mount_fn = |_: &Path| Ok(PathBuf::from("/mnt/d"));
        let home = Path::new("/home/.ttfm");
        let v_name = villa_dir_name_for_home(home);
        let db_hash = "db_aaaaaaaa";

        // Case 1: mount root writable -> /mnt/d/.ttfm_villa_<home_hash>
        let writable_all = |_: &Path| true;
        let res1 = resolve_itemfile_destination_with(
            9,
            Path::new("/mnt/d/work/a.txt"),
            home,
            db_hash,
            &[],
            &[],
            &dev_fn,
            &writable_all,
            &exists_fn,
            &mount_fn,
        )
        .unwrap();
        let expected_root = PathBuf::from("/mnt/d").join(&v_name);
        assert_eq!(res1.path, expected_root.join(db_hash).join("itemfile/9"));
        assert_eq!(
            res1.new_villa,
            Some(PlannedVilla {
                path: expected_root,
                drive_root: PathBuf::from("/mnt/d"),
                fallback_from_root: false,
            })
        );

        // Case 2: mount root read-only -> fallback to parent/.ttfm_villa_<home_hash>
        let writable_parent_only = |p: &Path| p != Path::new("/mnt/d");
        let res2 = resolve_itemfile_destination_with(
            9,
            Path::new("/mnt/d/work/a.txt"),
            home,
            db_hash,
            &[],
            &[],
            &dev_fn,
            &writable_parent_only,
            &exists_fn,
            &mount_fn,
        )
        .unwrap();
        let expected_parent = PathBuf::from("/mnt/d/work").join(&v_name);
        assert_eq!(res2.path, expected_parent.join(db_hash).join("itemfile/9"));
        assert_eq!(
            res2.new_villa,
            Some(PlannedVilla {
                path: expected_parent.clone(),
                drive_root: PathBuf::from("/mnt/d"),
                fallback_from_root: true,
            })
        );

        // Case 3: fallback parent override excludes target directory itself
        let exists_with_dir = |p: &Path| {
            p == Path::new("/")
                || p == Path::new("/home")
                || p == Path::new("/mnt/d")
                || p == Path::new("/mnt/d/work")
                || p == Path::new("/mnt/d/work/dir")
        };
        let res3 = resolve_itemfile_destination_core(
            9,
            Path::new("/mnt/d/work/dir/a.txt"),
            Some(Path::new("/mnt/d/work/dir")),
            home,
            db_hash,
            &[],
            &[],
            &dev_fn,
            &writable_parent_only,
            &exists_with_dir,
            &mount_fn,
        )
        .unwrap();
        assert_eq!(res3.path, expected_parent.join(db_hash).join("itemfile/9"));
    }

    #[test]
    fn test_resolve_destination_reuses_registered_or_planned_villa() {
        let dev_fn = |p: &Path| -> Result<u64> {
            if p.starts_with("/mnt/d") {
                Ok(200)
            } else {
                Ok(100)
            }
        };
        let writable_fn = |_: &Path| true;
        let exists_fn = |p: &Path| {
            p == Path::new("/home")
                || p == Path::new("/mnt/d")
                || p == Path::new("/mnt/d/custom_villa")
                || p == Path::new("/mnt/d/work")
        };
        let mount_fn = |_: &Path| Ok(PathBuf::from("/mnt/d"));
        let home = Path::new("/home/.ttfm");
        let db_hash = "db_bbbbbbbb";

        let registered = vec![PathBuf::from("/mnt/d/custom_villa")];
        let res = resolve_itemfile_destination_with(
            5,
            Path::new("/mnt/d/work/a.txt"),
            home,
            db_hash,
            &registered,
            &[],
            &dev_fn,
            &writable_fn,
            &exists_fn,
            &mount_fn,
        )
        .unwrap();
        assert_eq!(
            res.path,
            PathBuf::from("/mnt/d/custom_villa/db_bbbbbbbb/itemfile/5")
        );
        assert!(res.new_villa.is_none());

        let v_name = villa_dir_name_for_home(home);
        let planned_path = PathBuf::from("/mnt/d").join(&v_name);
        let planned = vec![PlannedVilla {
            path: planned_path.clone(),
            drive_root: PathBuf::from("/mnt/d"),
            fallback_from_root: false,
        }];
        let res_planned = resolve_itemfile_destination_with(
            6,
            Path::new("/mnt/d/work/b.txt"),
            home,
            db_hash,
            &[],
            &planned,
            &dev_fn,
            &writable_fn,
            &exists_fn,
            &mount_fn,
        )
        .unwrap();
        assert_eq!(
            res_planned.path,
            planned_path.join(db_hash).join("itemfile/6")
        );
        assert!(res_planned.new_villa.is_none());
    }

    #[test]
    fn test_detect_absent_villa_and_managed_exclusion() {
        let dir = tempdir().unwrap();
        let home = dir.path().join(".ttfm");
        let db = home.join("db");
        let if_dir = home.join("itemfile");
        let self_villa = villa_dir_name_for_home(&home);
        let db_hash = "db_12345678";
        let villa = dir.path().join("mnt").join(&self_villa);
        std::fs::create_dir_all(&db).unwrap();
        std::fs::create_dir_all(&if_dir).unwrap();

        // Absent villa detected
        let missing_if = villa.join(db_hash).join("itemfile/1/a.txt");
        assert_eq!(
            detect_absent_villa(&missing_if, &[villa.clone()], db_hash),
            Some(villa.clone())
        );

        // Present villa not flagged as absent
        std::fs::create_dir_all(villa.join(db_hash).join("itemfile")).unwrap();
        assert_eq!(
            detect_absent_villa(&missing_if, &[villa.clone()], db_hash),
            None
        );

        // Home itemfile is not a villa
        assert_eq!(
            detect_absent_villa(
                &if_dir.join("2/a.txt"),
                &[villa.clone()],
                db_hash
            ),
            None
        );

        let custom_villa = dir.path().join("mnt/custom_villa");
        let other_home_villa = dir.path().join("mnt/.ttfm_villa_00000000");
        let villas = vec![custom_villa.clone()];
        assert!(is_managed_excluded_path(
            &db.join("a.parquet"),
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
        assert!(is_managed_excluded_path(
            &if_dir.join("2/a.txt"),
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
        assert!(is_managed_excluded_path(
            &missing_if,
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
        assert!(is_managed_excluded_path(
            &custom_villa.join(db_hash).join("itemfile/3/a.txt"),
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
        assert!(is_managed_excluded_path(
            &db.join("new_sub/new_file.txt"),
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
        assert!(!is_managed_excluded_path(
            &other_home_villa.join("db_99999999/itemfile/4/a.txt"),
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
        assert!(!is_managed_excluded_path(
            &dir.path().join("normal.txt"),
            &db,
            &if_dir,
            &villas,
            &self_villa
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_collect_accessible_itemfiles_skips_symlinks() {
        let dir = tempdir().unwrap();
        let home_if = dir.path().join("itemfile");
        let outside_dir = dir.path().join("outside_dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("a.txt"), "secret").unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, "secret").unwrap();

        let id1 = crate::types::Origin::File.block_lo() + 1;
        let id2 = crate::types::Origin::File.block_lo() + 2;
        let id3 = crate::types::Origin::File.block_lo() + 3;
        let id4 = crate::types::Origin::File.block_lo() + 4;
        let slot1 = home_if.join(id1.to_string());
        let slot2 = home_if.join(id2.to_string());
        let slot3 = home_if.join(id3.to_string());
        let slot4 = home_if.join(id4.to_string());
        std::fs::create_dir_all(&slot1).unwrap();
        std::fs::create_dir_all(&slot2).unwrap();
        std::fs::create_dir_all(&slot4).unwrap();
        let real_if = slot1.join("ok.txt");
        std::fs::write(&real_if, "ok").unwrap();
        // Symlinked file inside slot2 -> flagged in invalid_dirs
        std::os::unix::fs::symlink(&outside, slot2.join("sym.txt")).unwrap();
        // Symlinked slot dir id3 -> skipped
        std::os::unix::fs::symlink(&outside_dir, &slot3).unwrap();
        // Multi-file slot dir id4 -> flagged in invalid_dirs
        std::fs::write(slot4.join("one.txt"), "1").unwrap();
        std::fs::write(slot4.join("two.txt"), "2").unwrap();

        let scanned =
            scan_accessible_itemfiles(&home_if, &[], "db_11111111").unwrap();
        assert_eq!(scanned.items, vec![(id1, real_if)]);
        assert!(scanned.invalid_dirs.contains(&slot2));
        assert!(scanned.invalid_dirs.contains(&slot4));
        assert_eq!(scanned.invalid_dirs.len(), 2);
    }

    #[test]
    fn test_clear_all_itemfiles_deletes_accessible_and_warns_absent() {
        let dir = tempdir().unwrap();
        let home = dir.path().join(".ttfm");
        let db = home.join("db");
        let home_if = home.join("itemfile");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::create_dir_all(&home_if).unwrap();
        let info = ensure_db_info(&db).unwrap();
        let cur_hash = info.db_created_hash.clone();

        let v_ok = dir.path().join("drv1").join(villa_dir_name_for_home(&home));
        let v_absent =
            dir.path().join("drv2").join(villa_dir_name_for_home(&home));
        let cur_gen = v_ok.join(&cur_hash);
        let stale_gen = v_ok.join("db_00000001");
        std::fs::create_dir_all(cur_gen.join("itemfile")).unwrap();
        std::fs::create_dir_all(stale_gen.join("itemfile")).unwrap();
        let id10 = crate::types::Origin::File.block_lo() + 10;
        let id11 = crate::types::Origin::File.block_lo() + 11;
        let slot10 = home_if.join(id10.to_string());
        let slot11_cur = cur_gen.join(format!("itemfile/{id11}"));
        let slot11_stale = stale_gen.join(format!("itemfile/{id11}"));
        std::fs::create_dir_all(&slot10).unwrap();
        std::fs::create_dir_all(&slot11_cur).unwrap();
        std::fs::create_dir_all(&slot11_stale).unwrap();
        let f10 = slot10.join("a.txt");
        let f11 = slot11_cur.join("b.txt");
        let f_stale = slot11_stale.join("s.txt");
        std::fs::write(&f10, "a").unwrap();
        std::fs::write(&f11, "b").unwrap();
        std::fs::write(&f_stale, "s").unwrap();

        Config::register_villa_path(&home.join("ttfm.toml"), &v_ok).unwrap();
        Config::register_villa_path(&home.join("ttfm.toml"), &v_absent)
            .unwrap();

        let mut warnings = Vec::new();
        let removed = clear_all_itemfiles(&home, &mut warnings).unwrap();
        assert_eq!(removed, 2);
        assert!(!f10.exists());
        assert!(!slot10.exists(), "empty home slot dir must be removed");
        assert!(!cur_gen.exists());
        assert!(stale_gen.exists(), "other generation must be preserved");
        assert!(v_ok.exists(), "empty villa root must be preserved");
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].0.contains("drv2"));
        assert!(warnings[1].0.contains(&cur_hash));

        let msg = format_clear_all_warning(0, &[v_absent], Some(&cur_hash));
        assert!(msg.contains("drv2"));
        assert!(msg.contains("absent"));
        assert!(msg.contains(&cur_hash));

        std::fs::write(home.join("ttfm.toml"), "[broken").unwrap();
        assert!(inspect_itemfiles_for_clear(&home, ClearAllTarget::Current)
            .is_err());
    }

    #[test]
    fn test_contains_managed_dir() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("home");
        let db = home.join("db");
        let if_dir = home.join("itemfile");
        let parent_dir = base.join("work");
        let villa = parent_dir.join("sub/.ttfm_villa");
        let sibling = base.join("sibling");
        let file = base.join("file.txt");

        std::fs::create_dir_all(&db).unwrap();
        std::fs::create_dir_all(&if_dir).unwrap();
        std::fs::create_dir_all(villa.join("itemfile")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(&file, "x").unwrap();
        let villas = vec![villa.clone()];

        assert!(contains_managed_dir(&parent_dir, &db, &if_dir, &villas));
        assert!(contains_managed_dir(&villa, &db, &if_dir, &villas));
        assert!(contains_managed_dir(&home, &db, &if_dir, &villas));
        assert!(contains_managed_dir(&db, &db, &if_dir, &villas));
        assert!(contains_managed_dir(&if_dir, &db, &if_dir, &villas));
        assert!(!contains_managed_dir(&sibling, &db, &if_dir, &villas));
        assert!(!contains_managed_dir(&file, &db, &if_dir, &villas));

        #[cfg(unix)]
        {
            let link = base.join("work_link");
            std::os::unix::fs::symlink(&parent_dir, &link).unwrap();
            assert!(contains_managed_dir(&link, &db, &if_dir, &villas));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_scan_accessible_itemfiles_skips_unreadable_villa() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() == 0 } {
            return;
        }
        let dir = tempdir().unwrap();
        let home_if = dir.path().join("home_itemfile");
        let cur_hash = "db_11111111";
        let v_ok = dir.path().join("v_ok/.ttfm_villa_12345678");
        let v_bad = dir.path().join("v_bad/.ttfm_villa_12345678");
        let v_bad_if = v_bad.join(cur_hash).join("itemfile");
        std::fs::create_dir_all(&home_if).unwrap();
        std::fs::create_dir_all(v_ok.join(cur_hash).join("itemfile")).unwrap();
        std::fs::create_dir_all(&v_bad_if).unwrap();

        let id1 = crate::types::Origin::File.block_lo() + 1;
        let id2 = crate::types::Origin::File.block_lo() + 2;
        let id3 = crate::types::Origin::File.block_lo() + 3;
        std::fs::create_dir_all(home_if.join(id1.to_string())).unwrap();
        std::fs::create_dir_all(
            v_ok.join(cur_hash).join(format!("itemfile/{id2}")),
        )
        .unwrap();
        std::fs::create_dir_all(v_bad_if.join(id3.to_string())).unwrap();
        let p1 = home_if.join(format!("{id1}/a.txt"));
        let p2 = v_ok.join(cur_hash).join(format!("itemfile/{id2}/b.txt"));
        let p3 = v_bad_if.join(format!("{id3}/c.txt"));
        std::fs::write(&p1, "a").unwrap();
        std::fs::write(&p2, "b").unwrap();
        std::fs::write(&p3, "c").unwrap();

        std::fs::set_permissions(
            &v_bad_if,
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();

        let villas = vec![v_ok.clone(), v_bad.clone()];
        let (dirs, absent_dirs) =
            accessible_itemfile_dirs(&home_if, &villas, cur_hash);
        let collected =
            collect_accessible_itemfiles(&home_if, &villas, cur_hash);
        let scanned = scan_accessible_itemfiles(&home_if, &villas, cur_hash);

        std::fs::set_permissions(
            &v_bad_if,
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let ok_if = v_ok.join(cur_hash).join("itemfile");
        assert_eq!(dirs, vec![home_if.clone(), ok_if.clone()]);
        assert_eq!(absent_dirs, vec![v_bad.clone()]);

        let (c_items, c_absent) = collected.unwrap();
        assert_eq!(c_items, vec![(id1, p1.clone()), (id2, p2.clone())]);
        assert_eq!(c_absent, vec![v_bad.clone()]);

        let s = scanned.unwrap();
        assert_eq!(s.items, vec![(id1, p1), (id2, p2)]);
        assert_eq!(s.accessible_dirs, vec![home_if, ok_if]);
        assert_eq!(s.absent_villas, vec![v_bad]);
    }

    #[cfg(unix)]
    #[test]
    fn test_writable_does_not_change_directory_mtime() {
        let dir = tempdir().unwrap();
        let fixed = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(dir.path(), fixed).unwrap();
        let before = std::fs::metadata(dir.path()).unwrap().modified().unwrap();

        assert!(writable(dir.path()));

        let after = std::fs::metadata(dir.path()).unwrap().modified().unwrap();
        assert_eq!(after, before);
    }

    #[cfg(unix)]
    #[test]
    fn test_writable_rejects_readonly_dir_and_non_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let sub = dir.path().join("ro");
        std::fs::create_dir_all(&sub).unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        let missing = dir.path().join("missing");

        assert!(!writable(&file));
        assert!(!writable(&missing));

        if unsafe { libc::geteuid() != 0 } {
            std::fs::set_permissions(
                &sub,
                std::fs::Permissions::from_mode(0o555),
            )
            .unwrap();
            let ro_res = writable(&sub);
            std::fs::set_permissions(
                &sub,
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            assert!(!ro_res);
        }
        assert!(writable(&sub));
    }

    #[test]
    fn test_home_and_db_hashes_and_stale_generation_detection() {
        let dir = tempdir().unwrap();
        let home1 = dir.path().join("home1");
        let home2 = dir.path().join("home2");
        let h1 = home_hash(&home1);
        assert_eq!(h1.len(), 8);
        assert!(h1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(h1, home_hash(&home1));
        assert_ne!(h1, home_hash(&home2));
        assert_eq!(
            villa_dir_name_for_home(&home1),
            format!(".ttfm_villa_{h1}")
        );

        let d1 = db_created_hash("2026-12-13T00:00:00.000000001Z");
        assert!(is_valid_db_created_hash(&d1));
        assert!(!is_valid_db_created_hash("db_123"));
        assert!(!is_valid_db_created_hash("db_1234567G"));
        assert!(!is_valid_db_created_hash("../db_12345678"));

        let villa = dir.path().join("v");
        let home_if = home1.join("itemfile");
        std::fs::create_dir_all(&home_if).unwrap();
        std::fs::create_dir_all(villa.join("db_aaaaaaaa/itemfile")).unwrap();
        let scanned =
            scan_accessible_itemfiles(&home_if, &[villa.clone()], &d1).unwrap();
        assert_eq!(
            scanned.stale_generations,
            vec![(villa.clone(), "db_aaaaaaaa".to_string())]
        );
        assert!(scanned
            .accessible_dirs
            .contains(&villa.join(&d1).join("itemfile")));
    }

    #[test]
    fn test_resolve_clear_all_target_and_execute_generation_modes() {
        let cur = "db_aaaaaaaa";
        assert_eq!(
            resolve_clear_all_target(None, cur).unwrap(),
            ClearAllTarget::Current
        );
        assert_eq!(
            resolve_clear_all_target(Some(cur), cur).unwrap(),
            ClearAllTarget::Current
        );
        assert_eq!(
            resolve_clear_all_target(Some("db_bbbbbbbb"), cur).unwrap(),
            ClearAllTarget::Generation("db_bbbbbbbb".to_string())
        );
        assert_eq!(
            resolve_clear_all_target(Some("*"), cur).unwrap(),
            ClearAllTarget::All
        );
        assert!(resolve_clear_all_target(Some("../evil"), cur).is_err());

        let dir = tempdir().unwrap();
        let home = dir.path().join(".ttfm");
        let db = home.join("db");
        let home_if = home.join("itemfile");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::create_dir_all(&home_if).unwrap();
        let info = ensure_db_info(&db).unwrap();
        let villa = dir.path().join("v");
        let g_cur = villa.join(&info.db_created_hash);
        let g_old = villa.join("db_bbbbbbbb");
        std::fs::create_dir_all(g_cur.join("itemfile")).unwrap();
        std::fs::create_dir_all(g_old.join("itemfile")).unwrap();
        let fid = crate::types::Origin::File.block_lo() + 2;
        let home_slot = home_if.join(fid.to_string());
        let old_slot = g_old.join(format!("itemfile/{fid}"));
        std::fs::create_dir_all(&home_slot).unwrap();
        std::fs::create_dir_all(&old_slot).unwrap();
        std::fs::write(home_slot.join("a.txt"), "h").unwrap();
        std::fs::write(old_slot.join("o.txt"), "o").unwrap();
        Config::register_villa_path(&home.join("ttfm.toml"), &villa).unwrap();

        let plan_old = inspect_clear_all(
            &home,
            ClearAllTarget::Generation("db_bbbbbbbb".to_string()),
        )
        .unwrap();
        assert!(!plan_old.delete_db);
        execute_clear_all_itemfiles(&plan_old).unwrap();
        assert!(!g_old.exists());
        assert!(g_cur.exists());
        assert!(home_slot.join("a.txt").exists());

        let plan_all = inspect_clear_all(&home, ClearAllTarget::All).unwrap();
        assert!(plan_all.delete_db);
        execute_clear_all_itemfiles(&plan_all).unwrap();
        assert!(!g_cur.exists());
        assert!(!home_slot.exists());
        assert!(villa.exists());
    }
}
