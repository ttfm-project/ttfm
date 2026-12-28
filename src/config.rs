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

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 確認プロンプトの動作モード。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmMode {
    Auto,
    Always,
    Never,
}

/// 移動先の重複・衝突時の解決ポリシー。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    Abort,
    Skip,
    Serial,
    Overwrite,
    First,
}

/// ハードリンク（複数location）検出時の解決ポリシー。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum HardlinkPolicy {
    Abort,
    Skip,
    All,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum IncludeDirPolicy {
    Abort,
    Recursive,
    Files,
}

/// スキップ発生時の除外範囲。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SkipScope {
    Item,
    #[serde(rename = "fs_only")]
    #[value(name = "fs-only")]
    FsOnly,
}

/// 編集操作に関する設定。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EditConfig {
    #[serde(default = "default_confirm")]
    pub confirm: ConfirmMode,
    #[serde(default)]
    pub on_conflict: Option<ConflictPolicy>,
    #[serde(default)]
    pub on_hardlink: Option<HardlinkPolicy>,
    #[serde(default)]
    pub on_include_dir: Option<IncludeDirPolicy>,
    /// `itemdata:` で開くテキストエディタのコマンド
    #[serde(default)]
    pub text_editor: Option<String>,
    /// `itemdata::` で開くバイナリエディタのコマンド
    #[serde(default)]
    pub binary_editor: Option<String>,
    #[serde(default = "default_skip_scope")]
    pub skip_scope: SkipScope,
}

fn default_confirm() -> ConfirmMode {
    ConfirmMode::Auto
}

fn default_skip_scope() -> SkipScope {
    SkipScope::Item
}

impl Default for EditConfig {
    fn default() -> Self {
        Self {
            confirm: default_confirm(),
            on_conflict: None,
            on_hardlink: None,
            on_include_dir: None,
            text_editor: None,
            binary_editor: None,
            skip_scope: default_skip_scope(),
        }
    }
}

/// TTFM Villa（別ドライブ補助管理ディレクトリ）に関する設定。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct VillaConfig {
    /// 登録済みの `.ttfm_villa` ディレクトリパス一覧
    #[serde(default)]
    pub paths: Vec<PathBuf>,
}

/// TTFMの全体設定を保持する構造体。
#[derive(Debug, Deserialize)]
pub struct Config {
    /// プラグインに関する設定
    #[serde(default)]
    pub plugins: PluginsConfig,

    /// 編集操作に関する設定
    #[serde(default)]
    pub edit: EditConfig,

    /// TTFM Villa に関する設定
    #[serde(default)]
    pub villa: VillaConfig,
}

/// プラグインに関する設定。
#[derive(Debug, Deserialize)]
pub struct PluginsConfig {
    /// Wasmプラグインをロードするかどうか
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// 個別プラグインの有効/無効設定
    #[serde(default)]
    pub status: HashMap<String, bool>,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            status: HashMap::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    /// デフォルトの設定を生成します。
    pub fn new() -> Self {
        Self {
            plugins: PluginsConfig::default(),
            edit: EditConfig::default(),
            villa: VillaConfig::default(),
        }
    }

    /// 指定されたホームディレクトリから `ttfm.toml` を読み込みます。
    /// ファイルが存在しない場合のみデフォルト設定を返し、構文エラー等はエラーにします。
    pub fn try_load_from_dir(home_dir: &Path) -> Result<Self> {
        let config_path = home_dir.join("ttfm.toml");
        match fs::read_to_string(&config_path) {
            Ok(content) => toml::from_str(&content).with_context(|| {
                format!("failed to parse config '{}'", config_path.display())
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Self::new())
            }
            Err(e) => Err(e).with_context(|| {
                format!("failed to read config '{}'", config_path.display())
            }),
        }
    }

    /// 指定されたホームディレクトリから `ttfm.toml` を読み込みます。
    pub fn load_from_dir(home_dir: &Path) -> Self {
        match Self::try_load_from_dir(home_dir) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("Warning: {e}");
                Self::new()
            }
        }
    }

    /// 指定されたパスまたは標準的な場所から設定ファイルを読み込みます。
    pub fn load() -> Self {
        if let Ok(home) = crate::get_ttfm_home() {
            return Self::load_from_dir(&home);
        }

        // ファイルが見つからない場合はデフォルト値を返す
        Self::new()
    }

    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let content = fs::read_to_string(path)?;
        let config: Config = toml::from_str(&content)?;
        Ok(config)
    }

    /// `ttfm.toml` の `[villa].paths` に新しい Villa パスを重複なく追記します。
    pub fn register_villa_path(
        config_path: &Path,
        villa_dir: &Path,
    ) -> Result<()> {
        let raw = read_raw_toml(config_path)?;
        let mut root = parse_toml_table(&raw)?;
        let had_villa = root.contains_key("villa");
        let villa_tbl = ensure_sub_table(&mut root, "villa")?;
        let paths = ensure_string_array(villa_tbl, "paths")?;
        let target = villa_dir.to_string_lossy().into_owned();
        if paths.iter().any(|v| v.as_str() == Some(target.as_str())) {
            return Ok(());
        }
        let was_empty = paths.is_empty();
        paths.push(toml::Value::String(target.clone()));
        let text =
            preserve_or_serialize(&raw, &target, had_villa, was_empty, &root)?;
        write_text_atomic(config_path, &text)
    }
}

fn read_raw_toml(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

fn parse_toml_table(raw: &str) -> Result<toml::map::Map<String, toml::Value>> {
    if raw.trim().is_empty() {
        return Ok(toml::map::Map::new());
    }
    Ok(toml::from_str(raw)?)
}

fn preserve_or_serialize(
    raw: &str,
    target: &str,
    had_villa: bool,
    was_empty: bool,
    expected: &toml::map::Map<String, toml::Value>,
) -> Result<String> {
    if let Some(candidate) =
        append_villa_path_preserving_format(raw, target, had_villa, was_empty)
    {
        if let Ok(parsed) =
            toml::from_str::<toml::map::Map<String, toml::Value>>(&candidate)
        {
            if &parsed == expected {
                return Ok(candidate);
            }
        }
    }
    Ok(toml::to_string_pretty(expected)?)
}

fn append_villa_path_preserving_format(
    raw: &str,
    target: &str,
    had_villa: bool,
    was_empty: bool,
) -> Option<String> {
    let encoded = toml::Value::String(target.to_string()).to_string();
    if raw.trim().is_empty() {
        return Some(format!("[villa]\npaths = [{encoded}]\n"));
    }
    if !had_villa {
        let sep = if raw.ends_with("\n\n") {
            ""
        } else if raw.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        return Some(format!("{raw}{sep}[villa]\npaths = [{encoded}]\n"));
    }
    let (sec_start, sec_end) = find_table_section(raw, "villa")?;
    let sec = &raw[sec_start..sec_end];
    if let Some(eq_rel) = find_paths_assignment(sec) {
        let (open_rel, close_rel) = find_array_bounds(sec, eq_rel)?;
        return insert_into_paths_array(
            raw,
            sec_start + open_rel,
            sec_start + close_rel,
            &encoded,
            was_empty,
        );
    }
    let prefix = raw[..sec_end].trim_end_matches('\n');
    let rest = &raw[sec_end..];
    let sep = if rest.is_empty() { "\n" } else { "\n\n" };
    Some(format!("{prefix}\npaths = [{encoded}]{sep}{rest}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MultilineQuote {
    None,
    Basic,
    Literal,
}

fn advance_multiline_state(
    line: &str,
    state: MultilineQuote,
) -> MultilineQuote {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut cur = state;
    while i < bytes.len() {
        cur = step_multiline_char(bytes, &mut i, cur);
    }
    cur
}

fn step_multiline_char(
    bytes: &[u8],
    i: &mut usize,
    cur: MultilineQuote,
) -> MultilineQuote {
    match cur {
        MultilineQuote::Basic => {
            if bytes[*i] == b'\\' {
                *i += 2;
                return MultilineQuote::Basic;
            }
            if bytes[*i..].starts_with(b"\"\"\"") {
                *i += 3;
                return MultilineQuote::None;
            }
            *i += 1;
            MultilineQuote::Basic
        }
        MultilineQuote::Literal => {
            if bytes[*i..].starts_with(b"'''") {
                *i += 3;
                return MultilineQuote::None;
            }
            *i += 1;
            MultilineQuote::Literal
        }
        MultilineQuote::None => step_plain_char(bytes, i),
    }
}

fn step_plain_char(bytes: &[u8], i: &mut usize) -> MultilineQuote {
    if bytes[*i] == b'#' {
        *i = bytes.len();
        return MultilineQuote::None;
    }
    if bytes[*i..].starts_with(b"\"\"\"") {
        *i += 3;
        return MultilineQuote::Basic;
    }
    if bytes[*i..].starts_with(b"'''") {
        *i += 3;
        return MultilineQuote::Literal;
    }
    if bytes[*i] == b'"' {
        *i = skip_single_line_basic(bytes, *i + 1);
        return MultilineQuote::None;
    }
    if bytes[*i] == b'\'' {
        *i = skip_single_line_literal(bytes, *i + 1);
        return MultilineQuote::None;
    }
    *i += 1;
    MultilineQuote::None
}

fn skip_single_line_basic(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'"' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_single_line_literal(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn parse_table_header_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let rest = &trimmed[1..];
    let end = rest.find(']')?;
    let after = rest[end + 1..].trim();
    if !after.is_empty() && !after.starts_with('#') {
        return None;
    }
    Some(rest[..end].trim())
}

fn is_any_table_header(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('[') && trimmed.contains(']')
}

fn find_table_section(raw: &str, name: &str) -> Option<(usize, usize)> {
    let mut state = MultilineQuote::None;
    let mut offset = 0;
    let mut found_start: Option<usize> = None;

    for chunk in raw.split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        if state == MultilineQuote::None {
            if let Some(sec_start) = found_start {
                if is_any_table_header(line) {
                    return Some((sec_start, offset));
                }
            } else if parse_table_header_name(line) == Some(name) {
                found_start = Some(offset + chunk.len());
            }
        }
        state = advance_multiline_state(line, state);
        offset += chunk.len();
    }
    found_start.map(|s| (s, raw.len()))
}

fn find_paths_assignment(sec: &str) -> Option<usize> {
    let mut state = MultilineQuote::None;
    let mut offset = 0;
    for chunk in sec.split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        if state == MultilineQuote::None {
            let trimmed = line.trim_start();
            if let Some(after_key) = trimmed.strip_prefix("paths") {
                let after_ws = after_key.trim_start();
                if after_ws.starts_with('=') {
                    let eq_off = chunk.find('=')?;
                    return Some(offset + eq_off);
                }
            }
        }
        state = advance_multiline_state(line, state);
        offset += chunk.len();
    }
    None
}

fn find_array_bounds(sec: &str, eq_rel: usize) -> Option<(usize, usize)> {
    let bytes = sec.as_bytes();
    let mut i = eq_rel + 1;
    let open = loop {
        if i >= bytes.len() {
            return None;
        }
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => i = skip_comment(bytes, i),
            b'[' => break i,
            _ => return None,
        }
    };
    let mut depth = 0usize;
    let mut j = open;
    while j < bytes.len() {
        match bytes[j] {
            b'[' => {
                depth += 1;
                j += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, j));
                }
                j += 1;
            }
            b'#' => j = skip_comment(bytes, j),
            b'"' if bytes[j..].starts_with(b"\"\"\"") => {
                j = skip_multiline_basic(bytes, j + 3);
            }
            b'\'' if bytes[j..].starts_with(b"'''") => {
                j = skip_multiline_literal(bytes, j + 3);
            }
            b'"' => j = skip_single_line_basic(bytes, j + 1),
            b'\'' => j = skip_single_line_literal(bytes, j + 1),
            _ => j += 1,
        }
    }
    None
}

fn skip_comment(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_multiline_basic(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i..].starts_with(b"\"\"\"") {
            return i + 3;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_multiline_literal(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i..].starts_with(b"'''") {
            return i + 3;
        }
        i += 1;
    }
    bytes.len()
}

fn last_code_end(bytes: &[u8], start: usize, end: usize) -> usize {
    let mut i = start;
    let mut last_end = start;
    while i < end {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => i = skip_comment(bytes, i),
            b'"' if bytes[i..].starts_with(b"\"\"\"") => {
                i = skip_multiline_basic(bytes, i + 3).min(end);
                last_end = i;
            }
            b'\'' if bytes[i..].starts_with(b"'''") => {
                i = skip_multiline_literal(bytes, i + 3).min(end);
                last_end = i;
            }
            b'"' => {
                i = skip_single_line_basic(bytes, i + 1).min(end);
                last_end = i;
            }
            b'\'' => {
                i = skip_single_line_literal(bytes, i + 1).min(end);
                last_end = i;
            }
            _ => {
                i += 1;
                last_end = i;
            }
        }
    }
    last_end
}

fn detect_elem_indent(raw: &str, open_idx: usize, close_idx: usize) -> String {
    let inner = &raw[open_idx + 1..close_idx];
    for line in inner.lines() {
        let trimmed = line.trim_start();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            let len = line.len() - trimmed.len();
            return line[..len].to_string();
        }
    }
    "  ".to_string()
}

fn insert_into_paths_array(
    raw: &str,
    open_idx: usize,
    close_idx: usize,
    encoded: &str,
    was_empty: bool,
) -> Option<String> {
    let inner = &raw[open_idx + 1..close_idx];
    if was_empty && !inner.contains('\n') {
        let out =
            format!("{}{encoded}{}", &raw[..open_idx + 1], &raw[close_idx..]);
        return Some(out);
    }
    if !inner.contains('\n') {
        let tok_end = last_code_end(raw.as_bytes(), open_idx + 1, close_idx);
        let sep = if raw[..tok_end].ends_with(',') {
            " "
        } else {
            ", "
        };
        return Some(format!(
            "{}{sep}{encoded}{}",
            &raw[..tok_end],
            &raw[tok_end..]
        ));
    }
    let line_start = raw[..close_idx].rfind('\n').map(|p| p + 1)?;
    let indent = detect_elem_indent(raw, open_idx, close_idx);
    if was_empty {
        return Some(format!(
            "{}{indent}{encoded},\n{}",
            &raw[..line_start],
            &raw[line_start..]
        ));
    }
    let tok_end = last_code_end(raw.as_bytes(), open_idx + 1, close_idx);
    let comma = if raw[..tok_end].ends_with(',') {
        ""
    } else {
        ","
    };
    Some(format!(
        "{}{comma}{}{indent}{encoded},\n{}",
        &raw[..tok_end],
        &raw[tok_end..line_start],
        &raw[line_start..]
    ))
}

fn ensure_sub_table<'a>(
    root: &'a mut toml::map::Map<String, toml::Value>,
    key: &str,
) -> Result<&'a mut toml::map::Map<String, toml::Value>> {
    let entry = root
        .entry(key)
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    entry
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("'{key}' in ttfm.toml must be a table"))
}

fn ensure_string_array<'a>(
    tbl: &'a mut toml::map::Map<String, toml::Value>,
    key: &str,
) -> Result<&'a mut Vec<toml::Value>> {
    let entry = tbl
        .entry(key)
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    entry
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("'{key}' in ttfm.toml must be an array"))
}

static TOML_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn write_text_atomic(path: &Path, serialized: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = TOML_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp =
        parent.join(format!(".ttfm-toml-{}-{seq}.tmp", std::process::id()));
    fs::write(&tmp, serialized)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::new();
        assert!(config.plugins.enabled);
        assert!(config.plugins.status.is_empty());
    }

    #[test]
    fn test_parse_enabled_false() {
        let toml = r#"[plugins]
enabled = false"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(!config.plugins.enabled);
    }

    #[test]
    fn test_parse_plugin_status() {
        let toml = r#"[plugins]
enabled = true

[plugins.status]
sample = false
mimetype = true"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.plugins.enabled);
        assert_eq!(config.plugins.status.get("sample"), Some(&false));
        assert_eq!(config.plugins.status.get("mimetype"), Some(&true));
    }

    #[test]
    fn test_empty_toml_uses_defaults() {
        let toml = "";
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.plugins.enabled);
        assert_eq!(config.edit.confirm, ConfirmMode::Auto);
        assert_eq!(config.edit.on_conflict, None);
        assert_eq!(config.edit.on_hardlink, None);
        assert_eq!(config.edit.skip_scope, SkipScope::Item);
        assert_eq!(config.edit.text_editor, None);
        assert_eq!(config.edit.binary_editor, None);
    }

    #[test]
    fn test_parse_edit_config() {
        let toml = r#"[edit]
confirm = "never"
on_conflict = "serial"
on_hardlink = "all"
skip_scope = "fs_only""#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.edit.confirm, ConfirmMode::Never);
        assert_eq!(config.edit.on_conflict, Some(ConflictPolicy::Serial));
        assert_eq!(config.edit.on_hardlink, Some(HardlinkPolicy::All));
        assert_eq!(config.edit.skip_scope, SkipScope::FsOnly);
    }

    #[test]
    fn directory_policy_and_editors_are_read_from_the_edit_table() {
        let config: Config = toml::from_str(
            "[edit]\non_include_dir = \"recursive\"\n\
             text_editor = \"code -w\"\nbinary_editor = \"hexedit\"\n",
        )
        .unwrap();
        assert_eq!(
            config.edit.on_include_dir,
            Some(IncludeDirPolicy::Recursive)
        );
        assert_eq!(config.edit.text_editor.as_deref(), Some("code -w"));
        assert_eq!(config.edit.binary_editor.as_deref(), Some("hexedit"));
    }

    #[test]
    fn test_parse_and_register_villa_paths_preserves_other_sections() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("ttfm.toml");
        fs::write(
            &cfg_path,
            "[plugins]\nenabled = false\n\n[edit]\nconfirm = \"never\"\n",
        )
        .unwrap();

        let v1 = PathBuf::from("/mnt/d/.ttfm_villa");
        let v2 = PathBuf::from("/mnt/e/.ttfm_villa");
        Config::register_villa_path(&cfg_path, &v1).unwrap();
        Config::register_villa_path(&cfg_path, &v1).unwrap();
        Config::register_villa_path(&cfg_path, &v2).unwrap();

        let loaded = Config::load_from_dir(dir.path());
        assert!(!loaded.plugins.enabled);
        assert_eq!(loaded.edit.confirm, ConfirmMode::Never);
        assert_eq!(loaded.villa.paths, vec![v1, v2]);
        assert!(!dir.path().join("ttfm.toml.tmp").exists());
    }

    #[test]
    fn test_try_load_from_dir_errors_on_corrupt_toml_and_defaults_on_missing() {
        let dir = tempfile::tempdir().unwrap();
        let ok = Config::try_load_from_dir(dir.path()).unwrap();
        assert!(ok.villa.paths.is_empty());

        fs::write(dir.path().join("ttfm.toml"), "[villa\nbroken =").unwrap();
        assert!(Config::try_load_from_dir(dir.path()).is_err());
    }

    #[test]
    fn test_register_villa_path_preserves_comments_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("ttfm.toml");
        let initial = concat!(
            "# Top comment\n",
            "[edit]\n",
            "confirm = \"always\" # inline edit comment\n",
            "\n",
            "# Plugins section\n",
            "[plugins]\n",
            "enabled = false\n",
        );
        fs::write(&cfg_path, initial).unwrap();

        let v1 = PathBuf::from("/mnt/d/.ttfm_villa");
        Config::register_villa_path(&cfg_path, &v1).unwrap();
        let after_first = fs::read_to_string(&cfg_path).unwrap();
        assert!(after_first.starts_with(initial));
        assert!(after_first.contains("# Top comment"));
        assert!(after_first.contains("# inline edit comment"));
        assert!(after_first.contains("# Plugins section"));
        let edit_pos = after_first.find("[edit]").unwrap();
        let plug_pos = after_first.find("[plugins]").unwrap();
        let villa_pos = after_first.find("[villa]").unwrap();
        assert!(edit_pos < plug_pos && plug_pos < villa_pos);

        // Duplicate registration must keep exact byte content
        Config::register_villa_path(&cfg_path, &v1).unwrap();
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), after_first);

        let v2 = PathBuf::from("/mnt/e/.ttfm_villa");
        Config::register_villa_path(&cfg_path, &v2).unwrap();
        let after_second = fs::read_to_string(&cfg_path).unwrap();
        assert!(after_second.contains("# Top comment"));
        assert!(after_second.contains("# inline edit comment"));
        assert!(after_second.contains("# Plugins section"));

        let loaded = Config::try_load_from_dir(dir.path()).unwrap();
        assert_eq!(loaded.edit.confirm, ConfirmMode::Always);
        assert!(!loaded.plugins.enabled);
        assert_eq!(loaded.villa.paths, vec![v1, v2]);
    }

    #[test]
    fn test_register_villa_multiline_and_inline() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("ttfm.toml");
        let multiline = concat!(
            "# Header\n",
            "[villa]\n",
            "paths = [\n",
            "  \"/a\", # first villa\n",
            "]\n",
            "\n",
            "[plugins]\n",
            "enabled = true\n",
        );
        fs::write(&cfg_path, multiline).unwrap();
        Config::register_villa_path(&cfg_path, Path::new("/b")).unwrap();
        let out = fs::read_to_string(&cfg_path).unwrap();
        assert!(out.contains("# Header"));
        assert!(out.contains("# first villa"));
        assert!(out.find("[villa]").unwrap() < out.find("[plugins]").unwrap());
        let loaded = Config::try_load_from_dir(dir.path()).unwrap();
        assert_eq!(
            loaded.villa.paths,
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );

        let inline_cfg = dir.path().join("inline.toml");
        fs::write(&inline_cfg, "villa = { paths = [\"/a\"] }\n").unwrap();
        Config::register_villa_path(&inline_cfg, Path::new("/b")).unwrap();
        let loaded_inline = Config::load_from_file(&inline_cfg).unwrap();
        assert_eq!(
            loaded_inline.villa.paths,
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
    }
}
