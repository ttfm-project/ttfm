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

use crate::db::{BiticalType, TargetTable};
use crate::itemdata::ItemfileType;
use crate::query::ast::{
    BasicOp, ComparisonNode, ComparisonOp, Operand, QueryNode,
};
use crate::query::format::OperandFormat;
use crate::query::lens_resolver::ResolvedNode;
use crate::response::Item;
use crate::types::{
    Bitical, BiticalAssociate, Biticals, ItemKind, Label, LargeOrigin, Origin,
    Rank, SType, TagEntry, TagType, TypedTag,
};
use crate::util::{DotOk, SafeMetadata};
use anyhow::{bail, Result};
use chrono::TimeZone as _;
use indexmap::IndexMap;
use path_slash::PathExt as _;
use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;

// ============================================================
// ScanRole
// ============================================================

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum ScanRole {
    Location,
    ScanId,
    Integrity,
    Other,
    /// インデックス作成時の抽出対象外（定義とランクのみ提供）
    DefinitionOnly,
}

// ============================================================
// Scan trait — スキャン時の型付きデータ取得 (Phase 4)
// ============================================================

pub struct ScanColumn {
    pub name: &'static str,
    pub bitical_type: BiticalType,
    pub role: ScanRole,
}

/// スキャン時の型安全なフィールドコンテナ。
pub struct ScanField<F: Scan> {
    pub value: F::Value,
}

impl<F: Scan> std::fmt::Debug for ScanField<F>
where
    F::Value: Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.value.fmt(f)
    }
}

impl<F: Scan> PartialEq for ScanField<F>
where
    F::Value: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<F: Scan> Clone for ScanField<F>
where
    F::Value: Clone,
{
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
        }
    }
}

/// スキャン時の型付きデータ取得トレイト。
/// associated type を持つため object-safe ではなく、`define_scan_entry!` マクロ経由でのみ使用する。
pub trait Scan {
    fn name() -> &'static str;
    type Value: BiticalAssociate + Debug + PartialEq + Clone;
    const SCAN_ROLE: ScanRole;
    fn scan(path: &Path, metadata: &SafeMetadata) -> Result<Self::Value>;
}

// ============================================================
// DisplayFormat / DisplayFormats
// ============================================================

/// タグ値の表示フォーマット定義。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayFormat {
    pub id: String,
    pub label: String,
}

impl DisplayFormat {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
        }
    }
}

impl Default for DisplayFormat {
    fn default() -> Self {
        DisplayFormat {
            id: "raw".into(),
            label: "Raw".into(),
        }
    }
}

/// 利用可能な表示フォーマット一覧とデフォルト。
pub struct DisplayFormats {
    pub default: DisplayFormat,
    pub options: Vec<DisplayFormat>,
}

impl Default for DisplayFormats {
    fn default() -> Self {
        Self {
            default: DisplayFormat::default(),
            options: vec![],
        }
    }
}

// ============================================================
// Index trait
// ============================================================

/// インデックス時のファイルからタグ値を抽出するロジック。
pub trait Index: Send + Sync {
    fn role(&self) -> ScanRole {
        ScanRole::Other
    }

    fn extract(&self, path: &Path) -> Result<Option<Bitical>>;

    /// DB カラムの SQL 型。
    fn sql_type(&self) -> BiticalType {
        BiticalType::String
    }

    /// 書き込み先テーブル。
    fn target_table(&self) -> TargetTable {
        TargetTable::Locations
    }
}

// ============================================================
// LogicalType / LogicalSchema
// ============================================================

pub use crate::query::logical_schema::{LogicalSchema, LogicalType};

// ============================================================
// LogicalRole
// ============================================================

/// タグの論理的な格納役割。Lens が TagDescriptor を自動生成するために使用。
pub enum LogicalRole {
    /// 他タグへ展開する論理タグ。物理ストレージなし（例: directory:）。
    Composite,
    /// 汎用行テーブルに格納。デフォルト。プラグイン定義タグも含む。
    Basic,
    /// 専用 DB カラム（rank, origin 等）。宣言のみ。カラム定義は base_column_descriptors が管理。
    Fixed,
    /// 外部 Itemfile ストレージに格納（例: itemdata:）。
    Itemfile,
}

pub enum OrderSource {
    LabelOf(TagType),
    Presence(TagType),
}

// ============================================================
// Query trait
// ============================================================

/// クエリ展開と正規化のロジック。
pub trait Query: Send + Sync {
    /// read 時の値解決。デフォルトは passthrough（空＝reduce 無し）。
    /// type 固有の選別（name の user 由来優先など）を宣言する type のみ上書きする。
    fn read(&self) -> crate::query::lens_reader::ReadResolution {
        crate::query::lens_reader::ReadResolution::default()
    }

    fn expand(
        &self,
        tagtype: &TagType,
        label: &Label,
        tag: &TypedTag,
        schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        if self.item_kind().is_some() {
            // 定義参照の述語が生えるのは解決段なので、展開しても内容は変わらない。
            // 呼ぶ側が未展開と区別できるよう段だけ刻む。
            let tag = tag.clone();
            let form = tag.default_form();
            QueryNode::TypedTag(
                tag.with_node(crate::query::Node::Expanded(Box::new(form))),
            )
            .to_ok()
        } else {
            let predicate = self.interpret(
                &Operand::TypeRef(tagtype.clone()),
                ComparisonOp::Label(BasicOp::Eq),
                label,
            )?;
            let predicate =
                compose_implication(predicate, self.implies(), schema)?;
            QueryNode::TypedTag(
                tag.clone().with_node(crate::query::Node::Expanded(Box::new(
                    predicate,
                ))),
            )
            .to_ok()
        }
    }

    /// この TagFunction が「定義アイテム」を表すなら、その ItemKind を返す。
    /// `tag:`→Tag, `type:`→Type のように、item_references の定義行を参照する種別を宣言する。
    /// None（既定）の場合は通常のタグとして扱う。
    fn item_kind(&self) -> Option<ItemKind> {
        None
    }

    /// `expand`/`expand_projection` を上書きする実装は自分で `compose_implication` /
    /// `compose_projection_implication` を呼ぶこと（既定実装以外には自動適用されない）。
    fn implies(&self) -> Option<(TagType, Label)> {
        None
    }

    fn allows_direct_projection(&self, context: Option<&ResolvedNode>) -> bool {
        context.is_none()
    }

    fn order_source(&self) -> Option<OrderSource> {
        None
    }

    /// Projection（type:形式）を QueryNode へ展開する。
    fn expand_projection(&self, tagtype: &TagType) -> QueryNode {
        compose_projection_implication(
            QueryNode::base_nest(Operand::from(tagtype.clone())),
            self.implies(),
        )
    }

    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        QueryNode::Comparison(ComparisonNode {
            first: first.clone(),
            rest: vec![(op, Operand::Literal(label.clone()))],
        })
        .to_ok()
    }

    /// タグのストレージ上の役割。
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Basic
    }

    /// Label の論理型。
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }

    /// DB の `type` カラムに格納されるキー。None = タグ名をそのまま使用。
    fn storage_key(&self) -> Option<&'static str> {
        None
    }

    fn expand_comparison(&self, node: ComparisonNode) -> Result<QueryNode> {
        let mut first = node.first;
        if let (Operand::Literal(label), Some((_, rhs))) =
            (&first, node.rest.first())
        {
            let placeholder =
                self.interpret(rhs, ComparisonOp::Label(BasicOp::Eq), label)?;
            let point = match placeholder {
                QueryNode::Comparison(ComparisonNode { rest, .. }) => {
                    match rest.as_slice() {
                        [(_, Operand::Literal(value))] => Some(value.clone()),
                        _ => None,
                    }
                }
                QueryNode::DateTimeRange { range, .. } => {
                    range.as_interval().map(|(start, _)| Label::other(start))
                }
                _ => None,
            };
            let Some(value) = point else {
                return Err(
                    crate::query::error::comparison_operand_not_a_single_value(
                        &label.as_str(),
                    ),
                );
            };
            first = Operand::Literal(value);
        }

        let mut conditions = Vec::new();
        for (op, rhs) in node.rest {
            match &rhs {
                Operand::Literal(label) => {
                    conditions.push(self.interpret(&first, op, label)?)
                }
                _ => conditions.push(QueryNode::Comparison(ComparisonNode {
                    first: first.clone(),
                    rest: vec![(op, rhs)],
                })),
            }
        }
        match conditions.len() {
            1 => conditions.remove(0),
            _ => QueryNode::And(conditions),
        }
        .to_ok()
    }

    /// SearchQuery が書いた notation へ自分の値を嵌め込み、`{n}` の穴を読む。
    /// 既定は自分自身の型のエントリへ glob を適用する。値の在り処や嵌め方が
    /// 既定と異なる型（name/type/tag/rank/label/mtime）のみ上書きする。
    fn capture(
        &self,
        tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        default_capture(tagtype, pattern, item)
    }
}

pub(crate) fn entries_of<'a, 'b>(
    item: &'a Item,
    tagtype: &'b TagType,
) -> impl Iterator<Item = &'a TagEntry> + use<'a, 'b> {
    item.tags
        .entries
        .iter()
        .filter(move |e| e.typed_tag.tag_type() == *tagtype)
}

fn repr_of<'a, 'b>(
    item: &'a Item,
    tagtype: &'b TagType,
) -> impl Iterator<Item = &'a TypedTag> + use<'a, 'b> {
    item.representative
        .tags
        .iter()
        .filter(move |t| t.tag_type() == *tagtype)
}

fn fit(pattern: &str, text: &str) -> Vec<Vec<String>> {
    crate::edit::glob_capture::glob_captures(pattern, text)
        .into_iter()
        .collect()
}

fn fit_tags<'a>(
    pattern: &str,
    tags: impl Iterator<Item = &'a TypedTag>,
) -> Vec<(&'a TypedTag, Vec<String>)> {
    tags.flat_map(|t| {
        fit(pattern, &t.as_str()).into_iter().map(move |c| (t, c))
    })
    .collect()
}

fn fit_each<'a>(
    pattern: &str,
    tags: impl Iterator<Item = &'a TypedTag>,
) -> Vec<Vec<String>> {
    fit_tags(pattern, tags)
        .into_iter()
        .map(|(_, c)| c)
        .collect()
}

pub(crate) fn fit_entries<'a>(
    item: &'a Item,
    tagtype: &TagType,
    pattern: &str,
) -> Vec<(&'a TypedTag, Vec<String>)> {
    fit_tags(pattern, entries_of(item, tagtype).map(|e| &e.typed_tag))
}

pub(crate) fn default_capture(
    tagtype: &TagType,
    pattern: &str,
    item: &Item,
) -> Vec<Vec<String>> {
    fit_entries(item, tagtype, pattern)
        .into_iter()
        .map(|(_, c)| c)
        .collect()
}

fn local_calendar_fields(
    local_epoch: i64,
) -> [u32; crate::types::DateField::COUNT] {
    use chrono::{Datelike, Timelike};
    // local_epoch は utc_epoch_to_local_epoch 適用済み。ここで chrono::Local を
    // 通すとオフセットが二重に載るため、UTC として読む。
    let dt =
        chrono::DateTime::from_timestamp(local_epoch, 0).unwrap_or_default();
    [
        dt.year() as u32,
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    ]
}

fn zero_pad(field: crate::types::DateField, value: u32) -> String {
    match field {
        crate::types::DateField::Year => format!("{value:04}"),
        _ => format!("{value:02}"),
    }
}

fn compose_implication(
    own: QueryNode,
    implies: Option<(TagType, Label)>,
    schema: &dyn LogicalSchema,
) -> Result<QueryNode> {
    match implies {
        Some((imp_type, imp_label)) => {
            QueryNode::And(vec![own, schema.expand_tag(&imp_type, &imp_label)?])
                .to_ok()
        }
        None => own.to_ok(),
    }
}

fn compose_projection_implication(
    own: QueryNode,
    implies: Option<(TagType, Label)>,
) -> QueryNode {
    match implies {
        Some((imp_type, imp_label)) => QueryNode::And(vec![
            QueryNode::TypedTag(TypedTag::retag(imp_type, &imp_label)),
            own,
        ]),
        None => own,
    }
}

// ============================================================
// Display trait
// ============================================================

/// タグ値の表示フォーマット変換ロジック。
/// `show` メソッド名は std::fmt::Display::fmt との混同を避けるため採用。
pub trait Display: Send + Sync {
    fn formats(&self) -> DisplayFormats {
        DisplayFormats::default()
    }

    /// この型のアイテムを表示するときの優先 Order（複数キー可）。
    /// 既定は空 = 優先なし（検索側の既定の並びに従う）。
    fn preferred_order(&self) -> Vec<crate::types::Order> {
        Vec::new()
    }

    fn show(&self, value: &Bitical, format: DisplayFormat) -> String;
}

// ============================================================
// Edit trait
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditStrategy {
    Append,
    Replace,
    RemoveOnly,
    ModifyInjection,
    Relocate,
    SetFileAttr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileAttr {
    Mtime(crate::types::FileTimestamp),
}

pub trait Edit: Send + Sync {
    fn strategy(&self) -> EditStrategy;
    fn path_components(&self) -> &'static [SType] {
        &[]
    }
    fn file_attr(&self, _label: &Label) -> Result<FileAttr> {
        bail!("this tag type has no file attribute to set")
    }
    fn can_untag(&self) -> bool {
        match self.strategy() {
            EditStrategy::Append
            | EditStrategy::Replace
            | EditStrategy::RemoveOnly => true,
            EditStrategy::SetFileAttr | EditStrategy::ModifyInjection => false,
            EditStrategy::Relocate => {
                self.path_components() == SType::path_components()
            }
        }
    }
    fn can_transfer(&self) -> bool {
        matches!(
            self.strategy(),
            EditStrategy::Append | EditStrategy::Replace
        )
    }
    fn validate(&self, raw: &str, quoted: bool) -> Result<Label> {
        label_from_raw(raw, quoted)
    }
    fn inject(&self, _item: &Item) -> Option<Label> {
        None
    }
}

fn label_from_raw(raw: &str, quoted: bool) -> Result<Label> {
    if quoted {
        return Label::other(Bitical::String(raw.to_string())).to_ok();
    }
    match Bitical::parse(raw) {
        Some(Ok(b)) => {
            crate::query::format::attach_formatted_node(Label::other(b)).to_ok()
        }
        Some(Err(e)) => bail!("invalid value {raw:?}: {e}"),
        None => bail!("invalid value {raw:?}"),
    }
}

pub(crate) fn type_cannot_assign(
    tag_type: &TagType,
    expected: BiticalType,
    raw: &str,
) -> anyhow::Error {
    let article = match expected {
        BiticalType::Integer => "an",
        _ => "a",
    };
    anyhow::anyhow!(
        concat!(
            "type '{}' is {}, cannot assign \"{}\". ",
            "Please enter {article} {} or change type definition."
        ),
        tag_type,
        expected,
        raw,
        expected,
        article = article,
    )
}

// ============================================================
// TagFunction trait
// ============================================================

/// タグの統合定義単位。Index・Query・Display・Edit の4コンポーネントを束ねる。
pub trait TagFunction: Send + Sync {
    fn name(&self) -> &str;

    fn index(&self) -> Option<&dyn Index> {
        None
    }

    /// クエリ展開・正規化のロジック。宣言しない場合は Query の全デフォルト実装が使われる。
    fn query(&self) -> &dyn Query {
        struct DefaultQuery;
        impl Query for DefaultQuery {}
        static DEFAULT: DefaultQuery = DefaultQuery;
        &DEFAULT
    }

    fn display(&self) -> Option<&dyn Display> {
        None
    }

    fn edit(&self) -> Option<&dyn Edit> {
        None
    }

    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::DEFAULT
    }

    fn exclude_in_tags_table(&self) -> bool {
        false
    }

    fn format_suggestions(&self) -> Vec<String> {
        vec![]
    }
}

// ============================================================
// TypeConfig / TypeRegistry
// ============================================================

/// 定義アイテムに付与された型の設定（フォーマット、編集戦略、基本型）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TypeConfig {
    pub display_unit: Option<String>,
    pub strategy: Option<EditStrategy>,
    pub bitical_type: Option<crate::types::BiticalType>,
    pub is_explicit: bool,
}

impl TypeConfig {
    pub const fn new() -> Self {
        Self {
            display_unit: None,
            strategy: None,
            bitical_type: None,
            is_explicit: false,
        }
    }
}

/// タグ型の個別設定（TypeConfig）を保持するインメモリレジストリ。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TypeRegistry {
    types: std::collections::HashMap<crate::types::TagType, TypeConfig>,
}

impl TypeRegistry {
    pub fn get(&self, tag_type: &crate::types::TagType) -> Option<&TypeConfig> {
        self.types.get(tag_type)
    }

    pub fn insert(&mut self, tag_type: crate::types::TagType, cfg: TypeConfig) {
        self.types.insert(tag_type, cfg);
    }

    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }

    pub fn len(&self) -> usize {
        self.types.len()
    }

    pub fn iter(
        &self,
    ) -> impl Iterator<Item = (&crate::types::TagType, &TypeConfig)> {
        self.types.iter()
    }
}

pub struct UserTypeEdit {
    pub tag_type: TagType,
    pub config: TypeConfig,
}

impl Edit for UserTypeEdit {
    fn strategy(&self) -> EditStrategy {
        self.config.strategy.unwrap_or(EditStrategy::Append)
    }

    fn validate(&self, raw: &str, quoted: bool) -> Result<Label> {
        if let Some(bt) = self.config.bitical_type {
            match Bitical::parse_as(raw, bt) {
                Some(b) => Label::other(b).to_ok(),
                None => Err(type_cannot_assign(&self.tag_type, bt, raw)),
            }
        } else {
            label_from_raw(raw, quoted)
        }
    }
}

pub enum EditRef<'a> {
    Builtin(&'a dyn Edit),
    User(UserTypeEdit),
}

impl<'a> std::ops::Deref for EditRef<'a> {
    type Target = dyn Edit + 'a;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Builtin(e) => *e,
            Self::User(e) => e,
        }
    }
}

// ============================================================
// TagRegistry
// ============================================================

/// TagFunction を一括管理するレジストリ。
pub struct TagRegistry {
    /// 登録順序を保持しつつ名前でのルックアップも O(1) で行える IndexMap
    functions: IndexMap<String, Arc<dyn TagFunction>>,
    /// `register()` 呼び出し順に採番される固定オフセット（Sys id の基）。
    /// `register_plugin()` では採番しない（プラグインは Sys 区画対象外）。
    builtin_offsets: std::collections::HashMap<String, u32>,
    next_builtin_offset: u32,
    type_configs: std::sync::RwLock<TypeRegistry>,
}

impl Clone for TagRegistry {
    fn clone(&self) -> Self {
        let type_configs = self.type_configs.read().unwrap().clone();
        Self {
            functions: self.functions.clone(),
            builtin_offsets: self.builtin_offsets.clone(),
            next_builtin_offset: self.next_builtin_offset,
            type_configs: std::sync::RwLock::new(type_configs),
        }
    }
}

impl Default for TagRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TagRegistry {
    pub fn new() -> Self {
        Self {
            functions: IndexMap::new(),
            builtin_offsets: std::collections::HashMap::new(),
            next_builtin_offset: 0,
            type_configs: std::sync::RwLock::new(TypeRegistry::default()),
        }
    }

    pub fn load_type_configs(
        &self,
        store: &crate::db::Store,
    ) -> anyhow::Result<()> {
        let loaded = store.load_type_registry()?;
        *self.type_configs.write().unwrap() = loaded;
        Ok(())
    }

    pub fn type_config(
        &self,
        tag_type: &crate::types::TagType,
    ) -> Option<TypeConfig> {
        self.type_configs.read().unwrap().get(tag_type).cloned()
    }

    pub fn type_configs(&self) -> TypeRegistry {
        self.type_configs.read().unwrap().clone()
    }

    pub fn edit_of(&self, tag_type: &TagType) -> Result<EditRef<'_>> {
        if let Some(f) = self.get(tag_type.as_str()) {
            if let Some(e) = f.edit() {
                Ok(EditRef::Builtin(e))
            } else {
                bail!(
                    "tag type '{tag_type}' is registered but not editable (Forbidden)"
                );
            }
        } else {
            let cfg =
                self.type_config(tag_type).unwrap_or_else(TypeConfig::new);
            Ok(EditRef::User(UserTypeEdit {
                tag_type: tag_type.clone(),
                config: cfg,
            }))
        }
    }

    #[cfg(test)]
    pub fn set_type_configs_for_test(&self, reg: TypeRegistry) {
        *self.type_configs.write().unwrap() = reg;
    }

    pub fn register(&mut self, func: impl TagFunction + 'static) {
        let arc = Arc::new(func);
        let name = arc.name().to_string();
        if !self.functions.contains_key(&name) {
            self.builtin_offsets
                .insert(name.clone(), self.next_builtin_offset);
            self.next_builtin_offset += 1;
        }
        self.functions.insert(name, arc);
    }

    /// append-only 規律に従い、廃止された組み込み型の Sys id を欠番にする。
    pub(crate) fn skip_builtin_offset(&mut self) {
        self.next_builtin_offset += 1;
    }

    /// `register()` で登録された組み込み関数の列挙順オフセット。
    /// `register_plugin()` 経由の登録には存在しない（Sys 区画対象外）。
    pub fn builtin_offset(&self, name: &str) -> Option<u32> {
        self.builtin_offsets.get(name).copied()
    }

    /// 固定 Sys id のオフセットから組み込み型名を逆引きする（builtin_offset の逆写像）。
    pub fn builtin_name_for_offset(&self, offset: u32) -> Option<&str> {
        self.builtin_offsets
            .iter()
            .find(|(_, &v)| v == offset)
            .map(|(k, _)| k.as_str())
    }

    pub fn get(&self, name: &str) -> Option<&dyn TagFunction> {
        self.functions.get(name).map(|f| f.as_ref())
    }

    pub fn get_arc(&self, name: &str) -> Option<Arc<dyn TagFunction>> {
        self.functions.get(name).cloned()
    }

    pub fn iter_arcs(&self) -> impl Iterator<Item = Arc<dyn TagFunction>> + '_ {
        self.functions.values().cloned()
    }

    pub fn is_excluded_from_tags(&self, name: &str) -> bool {
        self.get(name)
            .map(|f| f.exclude_in_tags_table())
            .unwrap_or(false)
    }

    pub fn get_excluded_from_tags(&self) -> Vec<String> {
        self.functions
            .iter()
            .filter_map(|(name, func)| {
                if func.exclude_in_tags_table() {
                    Some(name.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn location_tag_types(&self) -> Vec<String> {
        self.functions
            .iter()
            .filter(|(_, f)| {
                f.edit()
                    .map(|e| e.strategy() == EditStrategy::Relocate)
                    .unwrap_or(false)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn iter_all_for_rank(&self) -> impl Iterator<Item = (&str, Rank)> + '_ {
        self.functions
            .values()
            .map(|f| (f.name(), f.default_rank()))
    }

    /// 標準タグを全登録したレジストリを返す。
    /// 最初の 9 つは Index 実装あり（カラム順序 = 旧 FunctionRegistry と同一）。
    pub fn with_standard() -> Self {
        let mut reg = Self::new();
        // --- インデックス関数（カラム順序を維持） ---
        reg.register(FileIdFn);
        reg.register(PathFn);
        reg.register(ParentDirFn);
        reg.register(FilenameFn);
        reg.register(StemFn);
        reg.register(ExtensionFn);
        reg.register(IsDirFn);
        reg.register(SizeFn);
        reg.register(MtimeFn);
        // --- クエリ専用関数 ---
        reg.register(DirectoryFn);
        reg.register(HashFn);
        // 旧 ContentFn (offset 11) は append-only の固定 offset 維持のため欠番にする。
        reg.skip_builtin_offset();
        reg.register(NameFn);
        reg.register(ItemIdFn);
        reg.register(ItemKindFn);
        reg.register(RankFn);
        reg.register(OriginFn);
        reg.register(TypeFn);
        reg.register(LabelFn);
        reg.register(TypedTagFn);
        reg.register(RemovedFileAtFn);
        reg.register(RemovedFilePathFn);
        reg.register(RemovedFileSizeFn);
        reg.register(RemovedFileMtimeFn);
        reg.register(RemovedFileIsDirFn);
        reg.register(RemovedFileFn);
        reg.register(ItemfileFn);
        reg.register(FilelinkFn);
        // offsets 28..=31 を末尾追加する。
        reg.register(DefinitionFn);
        reg.register(ItemfileTypeFn);
        reg.register(ItemdataFn);
        reg.register(QueryFn);
        reg
    }

    pub fn get_all_columns(&self) -> Vec<crate::db::ColumnDef> {
        self.functions
            .values()
            .filter_map(|f| {
                f.index().map(|idx| crate::db::ColumnDef {
                    name: f.name().to_string(),
                    bitical_type: idx.sql_type(),
                    target_table: idx.target_table(),
                })
            })
            .collect()
    }

    pub fn process_file(&self, path: &Path) -> Result<Biticals> {
        self.functions
            .values()
            .filter_map(|f| f.index())
            .map(|idx| idx.extract(path))
            .collect()
    }

    pub fn process_file_location_only(&self, path: &Path) -> Result<Biticals> {
        self.functions
            .values()
            .filter_map(|f| f.index())
            .map(|idx| {
                if idx.target_table() == crate::db::TargetTable::Locations
                    || idx.target_table()
                        == crate::db::TargetTable::TagsByLocation
                {
                    idx.extract(path)
                } else {
                    Ok(None)
                }
            })
            .collect()
    }

    pub fn process_file_itemfile(&self, path: &Path) -> Result<Biticals> {
        self.functions
            .values()
            .filter_map(|f| f.index())
            .map(|idx| {
                if matches!(
                    idx.target_table(),
                    crate::db::TargetTable::FileReferences
                        | crate::db::TargetTable::BaseTags
                ) {
                    idx.extract(path)
                } else {
                    Ok(None)
                }
            })
            .collect()
    }

    pub fn register_plugin(&mut self, func: impl TagFunction + 'static) {
        let arc = Arc::new(func);
        self.functions.insert(arc.name().to_string(), arc);
    }

    pub fn format_display(&self, tag_name: &str, raw: &str) -> String {
        let lv = raw
            .parse::<i64>()
            .map(Bitical::Integer)
            .or_else(|_| raw.parse::<f64>().map(Bitical::Double))
            .unwrap_or_else(|_| Bitical::String(raw.to_string()));

        let cfg = self.type_config(&crate::types::TagType::from(tag_name));

        if let Some(disp) = self.get(tag_name).and_then(|f| f.display()) {
            let format = cfg
                .as_ref()
                .and_then(|c| c.display_unit.as_deref())
                .and_then(|u| {
                    disp.formats().options.into_iter().find(|f| f.id == u)
                })
                .unwrap_or_else(|| disp.formats().default);
            return disp.show(&lv, format);
        }

        if let Some(unit) = cfg.and_then(|c| c.display_unit) {
            let bytes = match lv {
                Bitical::Integer(bytes) => Some(bytes),
                Bitical::Double(d) => Some(d as i64),
                _ => None,
            };
            if let Some(bytes) = bytes {
                match unit.as_str() {
                    "binary" => return format_size_binary(bytes),
                    "si" => return format_size_si(bytes),
                    _ => {}
                }
            }
        }

        raw.to_string()
    }

    /// ディレクトリから `.wasm` プラグインをロードし登録する。
    pub fn load_from_dir(
        &mut self,
        dir: impl AsRef<std::path::Path>,
        status: &std::collections::HashMap<String, bool>,
    ) -> Result<()> {
        let dir = dir.as_ref();
        if !dir.exists() || !dir.is_dir() {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("wasm") {
                match crate::plugins::WasmPlugin::new(&path) {
                    Ok(plugin) => {
                        let adapter = plugin.into_adapter()?;
                        if !*status.get(&adapter.name).unwrap_or(&true) {
                            continue;
                        }
                        if self.get(&adapter.name).is_some() {
                            eprintln!(
                                "Warning: Plugin with name '{}' already registered. Skipping {:?}.",
                                adapter.name, path
                            );
                            continue;
                        }
                        self.register_plugin(adapter);
                    }
                    Err(e) => {
                        eprintln!(
                            "Warning: Failed to load plugin {:?}: {}",
                            path, e
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// ビルトインWasmプラグインをロードし登録する。
    pub fn load_builtins(
        &mut self,
        status: &std::collections::HashMap<String, bool>,
    ) -> Result<()> {
        let builtins: &[&[u8]] =
            &[include_bytes!("../plugins/mimetype_plugin.component.wasm")];
        for bytes in builtins {
            match crate::plugins::WasmPlugin::from_bytes(bytes) {
                Ok(plugin) => {
                    let adapter = plugin.into_adapter()?;
                    if !*status.get(&adapter.name).unwrap_or(&true) {
                        continue;
                    }
                    if self.get(&adapter.name).is_some() {
                        continue;
                    }
                    self.register_plugin(adapter);
                }
                Err(e) => {
                    eprintln!("Warning: Failed to load built-in plugin: {}", e);
                }
            }
        }
        Ok(())
    }
}

// ============================================================
// ttql_parse / ttql!
// ============================================================

/// TTQL クエリ文字列を QueryNode に変換する。
/// パースエラー時はパニックする（expand() 内での使用を想定）。
pub fn ttql_parse(query: &str) -> QueryNode {
    crate::query::parser::parse_nowarn(query).unwrap_or_else(|e| panic!("{e}"))
}

/// format!() を内包する ttql_parse 呼び出しマクロ。
/// 例: ttql!("is_dir:false & {}", tag_name)
#[macro_export]
macro_rules! ttql {
    ($($arg:tt)*) => {
        $crate::tag::ttql_parse(&::std::format!($($arg)*))
    };
}

// ============================================================
// Standard tag implementations
// ============================================================

fn normalize_path_str(s: &str) -> String {
    Path::new(s).to_slash_lossy().to_string()
}

fn get_safe_meta(path: &Path) -> Result<SafeMetadata> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(SafeMetadata::new(&m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(e.into()),
        Err(_) => Ok(SafeMetadata::recovered()),
    }
}

// --- DirectoryFn ---
pub(crate) struct DirectoryFn;
impl TagFunction for DirectoryFn {
    fn name(&self) -> &str {
        SType::Directory.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
}
impl Query for DirectoryFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Composite
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn implies(&self) -> Option<(TagType, Label)> {
        Some((SType::IsDir.into(), Label::from(true)))
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        tag: &TypedTag,
        schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        // 自分の述語は `schema.expand_tag(Filename, ..)` を経由してはならない。
        // FilenameFn も `implies()` で `is_dir:false` を宣言しているため、経由すると
        // その含意まで取り込んで自分の `is_dir:true` と矛盾し、常に0件になる。
        let own = QueryNode::TypedTag(TypedTag::retag(SType::Filename, label));
        let predicate = compose_implication(own, self.implies(), schema)?;
        QueryNode::TypedTag(
            tag.clone()
                .with_node(crate::query::Node::Expanded(Box::new(predicate))),
        )
        .to_ok()
    }
    fn expand_projection(&self, _tt: &TagType) -> QueryNode {
        compose_projection_implication(
            QueryNode::base_nest(Operand::from(TagType::Base(SType::Filename))),
            self.implies(),
        )
    }
    fn order_source(&self) -> Option<OrderSource> {
        Some(OrderSource::LabelOf(SType::Filename.into()))
    }
}

// --- FilenameFn ---
pub(crate) struct FilenameFn;
impl TagFunction for FilenameFn {
    fn name(&self) -> &str {
        SType::Filename.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::FILENAME
    }
}
impl Edit for FilenameFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Relocate
    }
    fn path_components(&self) -> &'static [SType] {
        &[SType::Stem, SType::Extension]
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        if raw.is_empty()
            || raw == "."
            || raw == ".."
            || raw.chars().any(std::path::is_separator)
        {
            bail!("filename cannot contain path separator or parent reference");
        }
        Label::other(Bitical::String(raw.to_string())).to_ok()
    }
}
impl Index for FilenameFn {
    fn role(&self) -> ScanRole {
        ScanRole::Location
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        get_safe_meta(path)?;
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        Ok(Some(Bitical::String(name)))
    }
}
impl Query for FilenameFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn implies(&self) -> Option<(TagType, Label)> {
        Some((SType::IsDir.into(), Label::from(false)))
    }
}

fn is_only_is_dir_false_context(context: Option<&ResolvedNode>) -> bool {
    match context {
        None => true,
        Some(ctx) => match ctx {
            ResolvedNode::Match {
                tag_type,
                op,
                label,
                ..
            } if tag_type.as_str() == "is_dir"
                && matches!(
                    op,
                    ComparisonOp::Label(BasicOp::Eq)
                        | ComparisonOp::Scalar(BasicOp::Eq)
                )
                && (*label == Label::from(false)
                    || label.as_str().eq_ignore_ascii_case("false")) =>
            {
                true
            }
            _ => false,
        },
    }
}

// --- ExtensionFn ---
pub(crate) struct ExtensionFn;
impl TagFunction for ExtensionFn {
    fn name(&self) -> &str {
        SType::Extension.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
}
impl Edit for ExtensionFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Relocate
    }
    fn path_components(&self) -> &'static [SType] {
        &[SType::Extension]
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        if raw.is_empty() || raw.chars().any(std::path::is_separator) {
            bail!("extension cannot contain path separator");
        }
        Label::other(Bitical::String(raw.to_string())).to_ok()
    }
}
impl Index for ExtensionFn {
    fn role(&self) -> ScanRole {
        ScanRole::Location
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        let m = get_safe_meta(path)?;
        if m.is_dir() {
            return Ok(None);
        }
        Ok(path
            .extension()
            .map(|e| Bitical::String(e.to_string_lossy().to_lowercase())))
    }
}
impl Query for ExtensionFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn implies(&self) -> Option<(TagType, Label)> {
        Some((SType::IsDir.into(), Label::from(false)))
    }
    fn allows_direct_projection(&self, context: Option<&ResolvedNode>) -> bool {
        is_only_is_dir_false_context(context)
    }
    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        let s = label.as_str().to_lowercase();
        let s = s.trim_start_matches('.');
        let has_alnum = s.chars().any(|c| c.is_ascii_alphanumeric());
        let has_disallowed_symbol =
            s.chars().any(|c| !matches!(c, '#' | '$' | '~' | '_'));
        let normalized = if !has_alnum && has_disallowed_symbol {
            label.clone()
        } else {
            TypedTag::new(SType::Extension, s.to_string()).label
        };
        QueryNode::Comparison(ComparisonNode {
            first: first.clone(),
            rest: vec![(op, Operand::Literal(normalized))],
        })
        .to_ok()
    }
}

// --- PathFn ---
pub struct PathFn;
impl TagFunction for PathFn {
    fn name(&self) -> &str {
        SType::Path.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::PATH
    }
}
impl Edit for PathFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Relocate
    }
    fn path_components(&self) -> &'static [SType] {
        SType::path_components()
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        if raw.is_empty() {
            bail!("path cannot be empty");
        }
        Label::other(Bitical::String(raw.to_string())).to_ok()
    }
}
impl Scan for PathFn {
    fn name() -> &'static str {
        "path"
    }
    type Value = String;
    const SCAN_ROLE: ScanRole = ScanRole::Location;
    fn scan(path: &Path, _: &SafeMetadata) -> Result<String> {
        Ok(path.to_slash_lossy().to_string())
    }
}
impl Index for PathFn {
    fn role(&self) -> ScanRole {
        ScanRole::Location
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        Ok(Some(Bitical::String(path.to_slash_lossy().to_string())))
    }
}
impl Query for PathFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        let normalized = normalize_path_str(&label.as_str());
        let new_label = Label::other(Bitical::String(normalized));
        QueryNode::TypedTag(TypedTag::retag(SType::Path, &new_label)).to_ok()
    }
}

// --- ParentDirFn ---
pub(crate) struct ParentDirFn;
impl TagFunction for ParentDirFn {
    fn name(&self) -> &str {
        SType::Parentdir.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::PARENT_DIR
    }
}
impl Edit for ParentDirFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Relocate
    }
    fn path_components(&self) -> &'static [SType] {
        &[SType::Parentdir]
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        if raw.is_empty() {
            bail!("parentdir cannot be empty");
        }
        Label::other(Bitical::String(raw.to_string())).to_ok()
    }
}
impl Index for ParentDirFn {
    fn role(&self) -> ScanRole {
        ScanRole::Location
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        let parent = path
            .parent()
            .map(|p| p.to_slash_lossy().to_string())
            .unwrap_or_default();
        Ok(Some(Bitical::String(parent)))
    }
}
impl Query for ParentDirFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        let normalized = normalize_path_str(&label.as_str());
        let new_label = Label::other(Bitical::String(normalized));
        QueryNode::TypedTag(TypedTag::retag(SType::Parentdir, &new_label))
            .to_ok()
    }
}

// --- StemFn ---
pub(crate) struct StemFn;
impl TagFunction for StemFn {
    fn name(&self) -> &str {
        SType::Stem.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
}
impl Edit for StemFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Relocate
    }
    fn path_components(&self) -> &'static [SType] {
        &[SType::Stem]
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        if raw.is_empty()
            || raw == "."
            || raw == ".."
            || raw.chars().any(std::path::is_separator)
        {
            bail!("stem cannot contain path separator or parent reference");
        }
        Label::other(Bitical::String(raw.to_string())).to_ok()
    }
}
impl Index for StemFn {
    fn role(&self) -> ScanRole {
        ScanRole::Location
    }

    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        let m = get_safe_meta(path)?;
        if m.is_dir() {
            return Ok(None);
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        Ok(Some(Bitical::String(stem)))
    }

    fn target_table(&self) -> TargetTable {
        TargetTable::TagsByLocation
    }
}
impl Query for StemFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn implies(&self) -> Option<(TagType, Label)> {
        Some((SType::IsDir.into(), Label::from(false)))
    }
    fn allows_direct_projection(&self, context: Option<&ResolvedNode>) -> bool {
        is_only_is_dir_false_context(context)
    }
}

// --- IsDirFn ---
pub(crate) struct IsDirFn;
impl TagFunction for IsDirFn {
    fn name(&self) -> &str {
        SType::IsDir.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn format_suggestions(&self) -> Vec<String> {
        vec!["true".to_string(), "false".to_string()]
    }
}
impl Index for IsDirFn {
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        let m = get_safe_meta(path)?;
        Ok(Some(Bitical::Boolean(m.is_dir())))
    }
    fn sql_type(&self) -> BiticalType {
        BiticalType::Boolean
    }
    fn target_table(&self) -> TargetTable {
        TargetTable::FileReferences
    }
}
impl Query for IsDirFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::Boolean
    }
    fn expand(
        &self,
        tt: &TagType,
        label: &Label,
        tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        let s = label.as_str();
        if !crate::util::is_glob_pattern(&s) {
            let predicate = self.interpret(
                &Operand::TypeRef(tt.clone()),
                ComparisonOp::Label(BasicOp::Eq),
                label,
            )?;
            return QueryNode::TypedTag(
                tag.clone().with_node(crate::query::Node::Expanded(Box::new(
                    predicate,
                ))),
            )
            .to_ok();
        }
        let first = Operand::TypeRef(SType::IsDir.into());
        let nodes: Vec<QueryNode> = [true, false]
            .into_iter()
            .filter(|b| crate::util::glob_match(&s, &b.to_string()))
            .map(|b| {
                QueryNode::Comparison(ComparisonNode {
                    first: first.clone(),
                    rest: vec![(
                        ComparisonOp::Label(BasicOp::Eq),
                        Operand::Literal(TypedTag::new(SType::IsDir, b).label),
                    )],
                })
            })
            .collect();
        match nodes.len() {
            1 => nodes.into_iter().next().unwrap(),
            _ => QueryNode::Or(nodes),
        }
        .to_ok()
    }
    fn expand_comparison(&self, node: ComparisonNode) -> Result<QueryNode> {
        let first = node.first;

        let mut conditions = Vec::new();
        for (op, rhs) in node.rest {
            if let Operand::Literal(label) = &rhs {
                let s = label.as_str();
                if crate::util::is_glob_pattern(&s) {
                    let basic_op = match op {
                        ComparisonOp::Label(b) | ComparisonOp::Scalar(b) => b,
                    };
                    let ctor: fn(BasicOp) -> ComparisonOp = match op {
                        ComparisonOp::Label(_) => ComparisonOp::Label,
                        ComparisonOp::Scalar(_) => ComparisonOp::Scalar,
                    };
                    match basic_op {
                        BasicOp::Eq | BasicOp::Ne => {
                            let want_match = basic_op == BasicOp::Eq;
                            let nodes: Vec<QueryNode> = [true, false]
                                .into_iter()
                                .filter(|b| {
                                    crate::util::glob_match(&s, &b.to_string())
                                        == want_match
                                })
                                .map(|b| {
                                    QueryNode::Comparison(ComparisonNode {
                                        first: first.clone(),
                                        rest: vec![(
                                            ctor(BasicOp::Eq),
                                            Operand::Literal(
                                                TypedTag::new(SType::IsDir, b)
                                                    .label,
                                            ),
                                        )],
                                    })
                                })
                                .collect();
                            conditions.push(match nodes.len() {
                                1 => nodes.into_iter().next().unwrap(),
                                _ => QueryNode::Or(nodes),
                            });
                            continue;
                        }
                        BasicOp::Gt
                        | BasicOp::Ge
                        | BasicOp::Lt
                        | BasicOp::Le
                            if crate::util::is_full_match_glob(&s) =>
                        {
                            // 全一致 glob × 順序演算子は全型共通の全域規則（Gt/Lt→FALSE、Ge/Le→TRUE）に揃える
                            let always_true =
                                matches!(basic_op, BasicOp::Ge | BasicOp::Le);
                            conditions.push(if always_true {
                                QueryNode::And(vec![])
                            } else {
                                QueryNode::Or(vec![])
                            });
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            conditions.push(QueryNode::Comparison(ComparisonNode {
                first: first.clone(),
                rest: vec![(op, rhs)],
            }));
        }

        match conditions.len() {
            1 => conditions.remove(0),
            _ => QueryNode::And(conditions),
        }
        .to_ok()
    }
}

// --- HashFn ---
pub(crate) struct HashFn;
impl TagFunction for HashFn {
    fn name(&self) -> &str {
        SType::Hash.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
}
impl Query for HashFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
}

// --- DefinitionFn ---
pub(crate) struct DefinitionFn;
impl TagFunction for DefinitionFn {
    fn name(&self) -> &str {
        SType::Definition.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::DEFINITION
    }
}
impl Edit for DefinitionFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::ModifyInjection
    }
    fn inject(&self, item: &Item) -> Option<Label> {
        if item.origin() == Origin::File {
            return None;
        }
        if matches!(infer_item_kind(item), ItemKind::Type | ItemKind::Tag) {
            Some(Label::other(Bitical::String(item.raw_repr())))
        } else {
            None
        }
    }
}
impl Query for DefinitionFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
}

// --- ItemfileTypeFn ---
pub(crate) struct ItemfileTypeFn;
impl TagFunction for ItemfileTypeFn {
    fn name(&self) -> &str {
        SType::ItemfileType.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn format_suggestions(&self) -> Vec<String> {
        vec!["text".into(), "gztext".into(), "binary".into()]
    }
}
impl Edit for ItemfileTypeFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Replace
    }
    fn can_untag(&self) -> bool {
        false
    }
    fn can_transfer(&self) -> bool {
        false
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        let Ok(itemfile_type) = raw.parse::<ItemfileType>() else {
            bail!(
                "invalid itemfile_type {raw:?}; \
                 expected 'text', 'gztext' or 'binary'"
            );
        };
        Ok(Label::from(itemfile_type.as_str()))
    }
}
impl Query for ItemfileTypeFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
}

// --- ItemdataFn ---
pub(crate) struct ItemdataFn;
impl TagFunction for ItemdataFn {
    fn name(&self) -> &str {
        SType::Itemdata.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::ITEMDATA
    }
    fn exclude_in_tags_table(&self) -> bool {
        true
    }
}
impl Edit for ItemdataFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Replace
    }
    fn can_transfer(&self) -> bool {
        false
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        crate::itemdata::validate_itemdata_content(raw)?;
        Ok(Label::other(Bitical::String(raw.to_string())))
    }
}
impl Query for ItemdataFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Itemfile
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
}

// --- QueryFn ---
pub(crate) struct QueryFn;
impl TagFunction for QueryFn {
    fn name(&self) -> &str {
        SType::Query.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
}
impl Edit for QueryFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::ModifyInjection
    }
    fn inject(&self, item: &Item) -> Option<Label> {
        item.get_tag_value(SType::Query.as_str())
            .map(|q| Label::other(Bitical::String(q)))
    }
}
impl Query for QueryFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
}

// --- FileIdFn ---
pub struct FileIdFn;
impl FileIdFn {
    /// 取得できないファイルは None。すでに無いファイルはエラーのまま返す。
    fn file_ref(path: &Path) -> Result<Option<crate::types::FileRef>> {
        match crate::get_file_ref(path) {
            Err(e) if !crate::util::is_not_found(&e) => Ok(None),
            found => found.map(Some),
        }
    }
}
impl TagFunction for FileIdFn {
    fn name(&self) -> &str {
        SType::FileId.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
}
impl Scan for FileIdFn {
    fn name() -> &'static str {
        "file_id"
    }
    type Value = Option<crate::types::FileRef>;
    const SCAN_ROLE: ScanRole = ScanRole::ScanId;
    fn scan(path: &Path, _: &SafeMetadata) -> Result<Self::Value> {
        Self::file_ref(path)
    }
}
impl Index for FileIdFn {
    fn role(&self) -> ScanRole {
        ScanRole::ScanId
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        Ok(Self::file_ref(path)?.map(Bitical::Uuid))
    }
    fn sql_type(&self) -> BiticalType {
        BiticalType::Uuid
    }
    fn target_table(&self) -> TargetTable {
        TargetTable::FileReferences
    }
}
impl Query for FileIdFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
}

// --- NameFn ---
pub(crate) struct NameFn;
impl TagFunction for NameFn {
    fn name(&self) -> &str {
        SType::Name.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::NAME
    }
}
impl Edit for NameFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Replace
    }
}
impl Query for NameFn {
    fn read(&self) -> crate::query::lens_reader::ReadResolution {
        // §4.1: name は user 由来を優先し、無ければ filename にフォールバック。
        crate::query::lens_reader::ReadResolution::default()
            .prefer(TypedTag::new(SType::Origin, Origin::User.to_string()))
            .fallback(TagType::Base(SType::Filename))
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        QueryNode::TypedTag(TypedTag::retag(SType::Name, label)).to_ok()
    }
    fn capture(
        &self,
        tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        fit_each(pattern, repr_of(item, tagtype))
    }
}

// --- SizeFn ---
pub struct SizeFn;
impl TagFunction for SizeFn {
    fn name(&self) -> &str {
        SType::Size.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn display(&self) -> Option<&dyn Display> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::SIZE
    }
    fn exclude_in_tags_table(&self) -> bool {
        true
    }
    fn format_suggestions(&self) -> Vec<String> {
        vec!["10.0MB", "10.0GB", "10.0KB", "10.0TB", "10.0PB", "1B"]
            .into_iter()
            .map(String::from)
            .collect()
    }
}
impl Scan for SizeFn {
    fn name() -> &'static str {
        "size"
    }
    type Value = crate::types::FileSize;
    const SCAN_ROLE: ScanRole = ScanRole::Integrity;
    fn scan(_: &Path, meta: &SafeMetadata) -> Result<crate::types::FileSize> {
        Ok(crate::types::FileSize(meta.len()))
    }
}
impl Index for SizeFn {
    fn role(&self) -> ScanRole {
        ScanRole::Integrity
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        let m = get_safe_meta(path)?;
        Ok(Some(Bitical::Integer(m.len())))
    }
    fn sql_type(&self) -> BiticalType {
        BiticalType::Integer
    }
    fn target_table(&self) -> TargetTable {
        TargetTable::FileReferences
    }
}
impl Query for SizeFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::Integer
    }
    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        use crate::query::format::ByteSizeRange;
        let point = |bytes: i64| {
            QueryNode::Comparison(ComparisonNode {
                first: first.clone(),
                rest: vec![(op, Operand::Literal(Label::other(bytes)))],
            })
        };
        if let Bitical::Integer(bytes) = label.resolved_value() {
            return point(bytes).to_ok();
        }
        let s = label.as_str();
        // 単位の無い数値は ByteSizeRange が主張しないので、SizeFn 自身がバイトと読む
        // （MtimeFn が裸の整数を年と読むのと同じ構造）。
        if let Ok(bytes) = s.parse::<i64>() {
            return point(bytes).to_ok();
        }
        if let Some(Ok(range)) = ByteSizeRange::parse(&s) {
            let (basic_op, ctor): (BasicOp, fn(BasicOp) -> ComparisonOp) =
                match op {
                    ComparisonOp::Label(b) => (b, ComparisonOp::Label),
                    ComparisonOp::Scalar(b) => (b, ComparisonOp::Scalar),
                };
            return crate::query::format::byte_size_range_condition(
                first.clone(),
                ctor,
                basic_op,
                range,
            )
            .to_ok();
        }
        if crate::util::is_full_match_glob(&s) {
            return QueryNode::Comparison(ComparisonNode {
                first: first.clone(),
                rest: vec![(op, Operand::Literal(label.clone()))],
            })
            .to_ok();
        }
        Err(crate::query::error::tag_value_not_interpretable("size", &s))
    }
}
impl Display for SizeFn {
    fn formats(&self) -> DisplayFormats {
        DisplayFormats {
            default: DisplayFormat::new("si", "KB / MB"),
            options: vec![
                DisplayFormat::new("si", "KB / MB"),
                DisplayFormat::new("binary", "KiB / MiB"),
            ],
        }
    }
    fn show(&self, value: &Bitical, format: DisplayFormat) -> String {
        let bytes = match value {
            Bitical::Integer(i) => *i,
            _ => return value.as_display_name(),
        };
        match format.id.as_str() {
            "binary" => format_size_binary(bytes),
            _ => format_size_si(bytes),
        }
    }
}

fn format_size(bytes: i64, base: f64, units: &[&str]) -> String {
    if (bytes as f64) < base {
        return format!("{bytes}B");
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= base && idx < units.len() - 1 {
        val /= base;
        idx += 1;
    }
    format!("{:.2}{}", val, units[idx])
}

fn format_size_si(bytes: i64) -> String {
    format_size(bytes, 1000.0, &["B", "KB", "MB", "GB", "TB", "PB"])
}

fn format_size_binary(bytes: i64) -> String {
    format_size(bytes, 1024.0, &["B", "KiB", "MiB", "GiB", "TiB", "PiB"])
}

// --- MtimeFn ---
pub struct MtimeFn;
impl TagFunction for MtimeFn {
    fn name(&self) -> &str {
        SType::Mtime.into()
    }
    fn index(&self) -> Option<&dyn Index> {
        Some(self)
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn display(&self) -> Option<&dyn Display> {
        Some(self)
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::MTIME
    }
    fn exclude_in_tags_table(&self) -> bool {
        true
    }
    fn format_suggestions(&self) -> Vec<String> {
        let now = chrono::Local::now();
        vec![
            now.format("%Y-%m-%d").to_string(),
            now.format("%Y-%m-%d %H:%M").to_string(),
            now.format("%Y-%m-%d %H:%M:%S").to_string(),
            now.format("%Y-%m").to_string(),
            now.format("%Y").to_string(),
            "today".to_string(),
            "yesterday".to_string(),
            "7d ago".to_string(),
        ]
    }
}
impl Edit for MtimeFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::SetFileAttr
    }
    fn file_attr(&self, label: &Label) -> Result<FileAttr> {
        let node = self.interpret(
            &Operand::TypeRef(SType::Mtime.into()),
            ComparisonOp::Label(BasicOp::Eq),
            label,
        )?;
        match node {
            QueryNode::DateTimeRange { range, .. } => match range.as_interval()
            {
                Some((start, _)) => {
                    Ok(FileAttr::Mtime(crate::types::FileTimestamp(start)))
                }
                None => bail!("mtime: cannot set a repeating slot '{label}'"),
            },
            _ => bail!("mtime: needs a date, got '{label}'"),
        }
    }
}
impl Scan for MtimeFn {
    fn name() -> &'static str {
        "mtime"
    }
    type Value = crate::types::FileTimestamp;
    const SCAN_ROLE: ScanRole = ScanRole::Integrity;
    fn scan(
        _: &Path,
        meta: &SafeMetadata,
    ) -> Result<crate::types::FileTimestamp> {
        Ok(crate::types::FileTimestamp(meta.modified()))
    }
}
impl Index for MtimeFn {
    fn role(&self) -> ScanRole {
        ScanRole::Integrity
    }
    fn extract(&self, path: &Path) -> Result<Option<Bitical>> {
        let m = get_safe_meta(path)?;
        Ok(Some(Bitical::Integer(m.modified())))
    }
    fn sql_type(&self) -> BiticalType {
        BiticalType::Integer
    }
    fn target_table(&self) -> TargetTable {
        TargetTable::FileReferences
    }
}
fn format_mtime_relative(secs: i64) -> String {
    let diff = chrono::Local::now().timestamp() - secs;
    let abs = diff.unsigned_abs();
    let (val, unit) = if abs < 60 {
        (abs, "second")
    } else if abs < 3600 {
        (abs / 60, "minute")
    } else if abs < 86400 {
        (abs / 3600, "hour")
    } else if abs < 86400 * 30 {
        (abs / 86400, "day")
    } else if abs < 86400 * 365 {
        (abs / (86400 * 30), "month")
    } else {
        (abs / (86400 * 365), "year")
    };
    let s = if val == 1 { "" } else { "s" };
    if diff >= 0 {
        format!("{} {}{} ago", val, unit, s)
    } else {
        format!("in {} {}{}", val, unit, s)
    }
}

fn parse_mtime_bare_year(s: &str) -> Option<crate::types::DateTimeRange> {
    if s.len() != 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i32 = s.parse().ok()?;
    crate::types::DateTime::Year(y).to_interval()
}

impl Query for MtimeFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::Integer
    }
    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        let basic_op = match op {
            ComparisonOp::Label(b) | ComparisonOp::Scalar(b) => b,
        };
        let s = label.as_str();
        let range = crate::types::DateTimeRange::parse(&s)
            .and_then(|r| r.ok())
            .or_else(|| parse_mtime_bare_year(&s));
        if let Some(range) = range {
            return Ok(QueryNode::DateTimeRange {
                first: first.clone(),
                op: basic_op,
                range,
            });
        }
        if crate::util::is_full_match_glob(&s) {
            return QueryNode::Comparison(ComparisonNode {
                first: first.clone(),
                rest: vec![(op, Operand::Literal(label.clone()))],
            })
            .to_ok();
        }
        Err(crate::query::error::tag_value_not_interpretable(
            "mtime", &s,
        ))
    }
    fn capture(
        &self,
        tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        use crate::types::{DateSlot, DateTimeRange};
        if crate::util::is_full_match_glob(pattern) {
            return default_capture(tagtype, pattern, item);
        }
        let (Some(fields), Some(DateTimeRange::Slots(slots))) = (
            DateTimeRange::split_slot_fields(pattern),
            DateTimeRange::parse_slot_glob(pattern),
        ) else {
            return Vec::new();
        };
        entries_of(item, tagtype)
            .map(|e| {
                local_calendar_fields(
                    crate::types::DateTime::utc_epoch_to_local_epoch(
                        e.typed_tag.label.as_i64(),
                    ),
                )
            })
            .filter(|cal| {
                slots.iter().zip(cal).all(|(slot, &v)| match slot {
                    DateSlot::Free => true,
                    DateSlot::Value(n) => *n == i64::from(v),
                })
            })
            .map(|cal| {
                fields
                    .iter()
                    .filter(|(_, txt)| *txt == "*")
                    .map(|(f, _)| zero_pad(*f, cal[*f as usize]))
                    .collect()
            })
            .collect()
    }
    fn expand_projection(&self, tagtype: &TagType) -> QueryNode {
        QueryNode::base_nest(Operand::from(tagtype.clone()))
    }
}
impl Display for MtimeFn {
    fn formats(&self) -> DisplayFormats {
        DisplayFormats {
            default: DisplayFormat::new("human", "Human Readable"),
            options: vec![
                DisplayFormat::new("human", "Human Readable"),
                DisplayFormat::new("relative", "Relative"),
                DisplayFormat::new("iso", "ISO 8601"),
                DisplayFormat::new("raw", "Raw"),
            ],
        }
    }
    fn show(&self, value: &Bitical, format: DisplayFormat) -> String {
        let secs = match value {
            Bitical::Integer(i) => *i,
            _ => return value.as_display_name(),
        };
        match format.id.as_str() {
            "raw" => secs.to_string(),
            "iso" => chrono::DateTime::from_timestamp(secs, 0)
                .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                .unwrap_or_else(|| secs.to_string()),
            "relative" => format_mtime_relative(secs),
            _ => chrono::Local
                .timestamp_opt(secs, 0)
                .single()
                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| secs.to_string()),
        }
    }
}

// --- ItemIdFn ---
pub(crate) struct ItemIdFn;
impl TagFunction for ItemIdFn {
    fn name(&self) -> &str {
        SType::ItemId.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
}
impl Edit for ItemIdFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::RemoveOnly
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        let id = crate::db::identifier::parse(raw)?;
        Label::other(Bitical::Integer(id)).to_ok()
    }
}
fn interpret_item_id(
    stype: SType,
    first: &Operand,
    op: ComparisonOp,
    label: &Label,
) -> Result<QueryNode> {
    let s = label.as_str();
    if crate::util::is_glob_pattern(&s) {
        if let Some(Ok(crate::query::format::ItemIdRange { lo, hi })) =
            crate::query::format::ItemIdRange::parse(&s)
        {
            return QueryNode::And(vec![
                QueryNode::Comparison(ComparisonNode {
                    first: first.clone(),
                    rest: vec![(
                        ComparisonOp::Label(BasicOp::Ge),
                        Operand::Literal(TypedTag::new(stype, lo).label),
                    )],
                }),
                QueryNode::Comparison(ComparisonNode {
                    first: first.clone(),
                    rest: vec![(
                        ComparisonOp::Label(BasicOp::Le),
                        Operand::Literal(TypedTag::new(stype, hi).label),
                    )],
                }),
            ])
            .to_ok();
        }
        if !crate::util::is_full_match_glob(&s) {
            return Err(crate::query::error::tag_value_not_interpretable(
                stype.as_str(),
                &s,
            ));
        }
        return QueryNode::Comparison(ComparisonNode {
            first: first.clone(),
            rest: vec![(op, Operand::Literal(label.clone()))],
        })
        .to_ok();
    }
    let normalized =
        Label::other(crate::db::identifier::parse(&s).map_err(|_| {
            crate::query::error::tag_value_not_interpretable(stype.as_str(), &s)
        })?);
    QueryNode::Comparison(ComparisonNode {
        first: first.clone(),
        rest: vec![(op, Operand::Literal(normalized))],
    })
    .to_ok()
}

impl Query for ItemIdFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::Integer
    }
    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        interpret_item_id(SType::ItemId, first, op, label)
    }
    fn expand_projection(&self, tagtype: &TagType) -> QueryNode {
        QueryNode::base_nest(Operand::from(tagtype.clone()))
    }
}

// --- FilelinkFn ---
pub(crate) struct FilelinkFn;
impl TagFunction for FilelinkFn {
    fn name(&self) -> &str {
        SType::Filelink.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
}
impl Edit for FilelinkFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Append
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        let id = crate::db::identifier::parse(raw)?;
        if Origin::within(id) != Origin::File {
            bail!(
                "filelink needs the id of an item with a file, such as File(2): {raw:?}"
            );
        }
        Label::other(Bitical::Integer(id)).to_ok()
    }
}
impl Query for FilelinkFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::Integer
    }
    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        interpret_item_id(SType::Filelink, first, op, label)
    }
}

// --- ItemKindFn ---
pub(crate) struct ItemKindFn;
impl TagFunction for ItemKindFn {
    fn name(&self) -> &str {
        SType::ItemKind.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::ITEM_KIND
    }
    fn format_suggestions(&self) -> Vec<String> {
        use strum::IntoEnumIterator;
        crate::types::ItemKind::iter()
            .map(|k| k.to_string())
            .collect()
    }
}
pub(crate) fn infer_item_kind(item: &Item) -> ItemKind {
    if matches!(item.item_kind, ItemKind::Type | ItemKind::Tag) {
        return item.item_kind;
    }
    let from_type_tag = item.tags.entries.iter().find_map(|e| {
        if e.typed_tag.tag_type() != TagType::Base(SType::Type) {
            return None;
        }
        match e.typed_tag.as_str().as_str() {
            "tag" => Some(ItemKind::Tag),
            "type" => Some(ItemKind::Type),
            _ => None,
        }
    });
    from_type_tag.unwrap_or(match item.representative.tags.as_slice() {
        [l] if l.tag_type() == TagType::Base(SType::TypedTag) => ItemKind::Tag,
        [l] if l.tag_type() == TagType::Base(SType::Type) => ItemKind::Type,
        _ => ItemKind::Item,
    })
}

impl Edit for ItemKindFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::ModifyInjection
    }
    fn inject(&self, item: &Item) -> Option<Label> {
        if item.origin() == Origin::File {
            return None;
        }
        Some(Label::from(infer_item_kind(item)))
    }
}
impl Query for ItemKindFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        QueryNode::ColumnMatch {
            tag: SType::ItemKind,
            label: label.clone(),
        }
        .to_ok()
    }
}

// --- RankFn ---
pub(crate) struct RankFn;
impl TagFunction for RankFn {
    fn name(&self) -> &str {
        SType::Rank.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
}
impl Edit for RankFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::Replace
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        let n: i64 = raw.parse().map_err(|_| {
            crate::query::error::tag_value_not_interpretable("rank", raw)
        })?;
        Label::other(Bitical::Integer(n)).to_ok()
    }
}
impl Query for RankFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::Integer
    }
    fn interpret(
        &self,
        first: &Operand,
        op: ComparisonOp,
        label: &Label,
    ) -> Result<QueryNode> {
        let s = label.as_str();
        let normalized = match label.resolved_value() {
            Bitical::Integer(n) => Label::other(n),
            _ => match s.parse::<i64>() {
                Ok(n) => Label::other(n),
                Err(_) if crate::util::is_full_match_glob(&s) => label.clone(),
                Err(_) => {
                    return Err(
                        crate::query::error::tag_value_not_interpretable(
                            "rank", &s,
                        ),
                    );
                }
            },
        };
        QueryNode::Comparison(ComparisonNode {
            first: first.clone(),
            rest: vec![(op, Operand::Literal(normalized))],
        })
        .to_ok()
    }
    fn capture(
        &self,
        _tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        fit(pattern, &item.rank.to_string())
    }
}

// --- OriginFn ---
pub(crate) struct OriginFn;
impl TagFunction for OriginFn {
    fn name(&self) -> &str {
        SType::Origin.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn format_suggestions(&self) -> Vec<String> {
        use strum::IntoEnumIterator;
        crate::types::Origin::iter()
            .map(|o| o.to_string())
            .collect()
    }
}
impl Query for OriginFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        // "system" は大分類のエイリアス。実値である小分類 (Builtin/File/Plugin)
        // への Or として展開する (ITEM.md の Origin 大分類)。
        if label.as_str() == LargeOrigin::System.as_str() {
            use strum::IntoEnumIterator;
            return QueryNode::Or(
                Origin::iter()
                    .filter(|o| o.is_system())
                    .map(|o| {
                        let sub_label = Label::other(Bitical::String(
                            o.as_str().to_string(),
                        ));
                        self.expand(_tt, &sub_label, _tag, schema)
                    })
                    .collect::<Result<Vec<_>>>()?,
            )
            .to_ok();
        }

        let origin_str = label.as_str();
        let mut sub_queries = vec![QueryNode::ColumnMatch {
            tag: SType::Origin,
            label: label.clone(),
        }];

        use strum::IntoEnumIterator;
        let matched_origins: Vec<Origin> = Origin::iter()
            .filter(|o| crate::util::glob_match(&origin_str, o.as_str()))
            .collect();

        let entries = schema.iter_all_for_rank();
        for target_org in matched_origins {
            let has_candidates = entries.iter().any(|(_, _, id)| {
                crate::query::lens_schema::origin_matches(id, target_org)
            });
            if has_candidates {
                sub_queries.push(QueryNode::OriginRef(target_org));
            }
        }

        if sub_queries.len() == 1 {
            sub_queries.remove(0)
        } else {
            QueryNode::Or(sub_queries)
        }
        .to_ok()
    }
    fn expand_projection(&self, tagtype: &TagType) -> QueryNode {
        QueryNode::base_nest(Operand::from(tagtype.clone()))
    }
}

// --- TypeFn ---
pub(crate) struct TypeFn;
impl TagFunction for TypeFn {
    fn name(&self) -> &str {
        SType::Type.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn display(&self) -> Option<&dyn Display> {
        Some(self)
    }
}
impl Query for TypeFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn item_kind(&self) -> Option<ItemKind> {
        Some(ItemKind::Type)
    }
    fn capture(
        &self,
        tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        fit_each(pattern, repr_of(item, tagtype))
    }
}
impl Display for TypeFn {
    // 型定義アイテムは item_id 降順（区画をまたぐ生 id 順）で表示する
    fn preferred_order(&self) -> Vec<crate::types::Order> {
        vec![crate::types::Order::desc(SType::ItemId)]
    }
    fn show(&self, value: &Bitical, _format: DisplayFormat) -> String {
        value.as_display_name()
    }
}

// --- LabelFn ---
pub(crate) struct LabelFn;
impl TagFunction for LabelFn {
    fn name(&self) -> &str {
        SType::Label.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
}
impl Query for LabelFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        QueryNode::ColumnMatch {
            tag: SType::Label,
            label: label.clone(),
        }
        .to_ok()
    }
    fn expand_projection(&self, tagtype: &TagType) -> QueryNode {
        QueryNode::base_nest(Operand::from(tagtype.clone()))
    }
    fn capture(
        &self,
        _tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        fit_each(
            pattern,
            item.tags
                .entries
                .iter()
                .filter(|e| {
                    e.typed_tag.label.value.to_col_value().0 == SType::LabelStr
                })
                .map(|e| &e.typed_tag),
        )
    }
}

// --- TypedTagFn ---
pub(crate) struct TypedTagFn;
impl TagFunction for TypedTagFn {
    fn name(&self) -> &str {
        SType::TypedTag.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
}
impl Query for TypedTagFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Fixed
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn item_kind(&self) -> Option<ItemKind> {
        Some(ItemKind::Tag)
    }
    fn capture(
        &self,
        tagtype: &TagType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        fit_each(pattern, repr_of(item, tagtype))
    }
}

// --- RemovedFile*Fn ---
macro_rules! removed_file_fn {
    ($name:ident, $stype:expr, $lt:expr) => {
        pub(crate) struct $name;
        impl TagFunction for $name {
            fn name(&self) -> &str {
                $stype.into()
            }
            fn query(&self) -> &dyn Query {
                self
            }
        }
        impl Query for $name {
            fn logical_type(&self) -> LogicalType {
                $lt
            }
        }
    };
}

removed_file_fn!(RemovedFileAtFn, SType::RemovedFileAt, LogicalType::Integer);
removed_file_fn!(
    RemovedFilePathFn,
    SType::RemovedFilePath,
    LogicalType::String
);
removed_file_fn!(
    RemovedFileSizeFn,
    SType::RemovedFileSize,
    LogicalType::Integer
);
removed_file_fn!(
    RemovedFileMtimeFn,
    SType::RemovedFileMtime,
    LogicalType::Integer
);
removed_file_fn!(
    RemovedFileIsDirFn,
    SType::RemovedFileIsDir,
    LogicalType::Boolean
);

// --- RemovedFileFn ---
pub(crate) struct RemovedFileFn;
impl TagFunction for RemovedFileFn {
    fn name(&self) -> &str {
        SType::RemovedFile.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
}
impl Query for RemovedFileFn {
    fn logical_role(&self) -> LogicalRole {
        LogicalRole::Composite
    }
    fn logical_type(&self) -> LogicalType {
        LogicalType::Boolean
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        let removed = QueryNode::TypedTag(TypedTag::retag(
            SType::RemovedFilePath,
            &Label::other(Bitical::String("*".into())),
        ));
        let all = QueryNode::TypedTag(TypedTag::new(TagType::from("*"), "*"));
        match label.value {
            Bitical::Boolean(true) => removed,
            Bitical::Boolean(false) => {
                QueryNode::Difference(Box::new(all), Box::new(removed))
            }
            _ => bail!("removed_file: takes true or false"),
        }
        .to_ok()
    }
    fn order_source(&self) -> Option<OrderSource> {
        Some(OrderSource::Presence(SType::RemovedFilePath.into()))
    }
}

// --- ItemfileFn ---
pub(crate) struct ItemfileFn;
impl TagFunction for ItemfileFn {
    fn name(&self) -> &str {
        SType::Itemfile.into()
    }
    fn query(&self) -> &dyn Query {
        self
    }
    fn edit(&self) -> Option<&dyn Edit> {
        Some(self)
    }
    fn default_rank(&self) -> Rank {
        crate::rank::SystemRank::ITEMFILE
    }
}
impl Edit for ItemfileFn {
    fn strategy(&self) -> EditStrategy {
        EditStrategy::RemoveOnly
    }
    fn validate(&self, raw: &str, _quoted: bool) -> Result<Label> {
        Label::other(Bitical::String(raw.to_string())).to_ok()
    }
}
impl Query for ItemfileFn {
    fn logical_type(&self) -> LogicalType {
        LogicalType::String
    }
    fn expand(
        &self,
        _tt: &TagType,
        label: &Label,
        _tag: &TypedTag,
        _schema: &dyn LogicalSchema,
    ) -> Result<QueryNode> {
        let normalized = normalize_path_str(&label.as_str());
        let new_label = Label::other(Bitical::String(normalized));
        QueryNode::TypedTag(TypedTag::retag(SType::Itemfile, &new_label))
            .to_ok()
    }
}

// ============================================================
// Tests
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn filelink_keeps_an_integer_and_reads_the_local_form() {
        let reg = TagRegistry::with_standard();
        let edit = reg.edit_of(&SType::Filelink.into()).unwrap();
        let label = edit.validate("File(2)", false).unwrap();
        assert_eq!(
            label.value(),
            Bitical::Integer(Origin::File.block_lo() + 2)
        );
        assert_eq!(
            TypedTag::retag(SType::Filelink, &label).as_str(),
            "File(2)"
        );
        assert!(edit.validate("User(2)", false).is_err());
    }

    struct SimpleTag;
    impl TagFunction for SimpleTag {
        fn name(&self) -> &str {
            "simple"
        }
    }

    struct IndexedTag;
    impl TagFunction for IndexedTag {
        fn name(&self) -> &str {
            "indexed"
        }
        fn index(&self) -> Option<&dyn Index> {
            Some(self)
        }
        fn default_rank(&self) -> Rank {
            42
        }
    }
    impl Index for IndexedTag {
        fn extract(&self, _path: &Path) -> Result<Option<Bitical>> {
            Ok(Some(Bitical::String("value".to_string())))
        }
        fn role(&self) -> ScanRole {
            ScanRole::Location
        }
    }

    struct QueryTag;
    impl TagFunction for QueryTag {
        fn name(&self) -> &str {
            "qtest"
        }
        fn query(&self) -> &dyn Query {
            self
        }
    }
    impl Query for QueryTag {
        fn interpret(
            &self,
            first: &Operand,
            op: ComparisonOp,
            label: &Label,
        ) -> Result<QueryNode> {
            let normalized =
                Label::other(Bitical::String(label.as_str().to_uppercase()));
            QueryNode::Comparison(ComparisonNode {
                first: first.clone(),
                rest: vec![(op, Operand::Literal(normalized))],
            })
            .to_ok()
        }
    }

    fn interpret_literal(q: &dyn Query, label: &Label) -> Result<Label> {
        let node = q.interpret(
            &Operand::TypeRef(TagType::from("x")),
            ComparisonOp::Label(BasicOp::Eq),
            label,
        )?;
        let QueryNode::Comparison(ComparisonNode { rest, .. }) = node else {
            panic!("expected Comparison, got {:?}", node)
        };
        let [(_, Operand::Literal(value))] = rest.as_slice() else {
            panic!("expected a single Literal operand, got {:?}", rest)
        };
        value.clone().to_ok()
    }

    // --- TagRegistry ---

    #[test]
    fn test_registry_register_and_get() {
        let mut reg = TagRegistry::new();
        reg.register(SimpleTag);
        assert!(reg.get("simple").is_some());
        assert!(reg.get("unknown").is_none());
    }

    #[test]
    fn test_tag_function_exclude_in_tags_table() {
        assert!(!PathFn.exclude_in_tags_table());
        assert!(SizeFn.exclude_in_tags_table());
        assert!(MtimeFn.exclude_in_tags_table());
        assert!(!NameFn.exclude_in_tags_table());
    }

    #[test]
    fn test_tag_registry_excluded_from_tags() {
        let reg = TagRegistry::with_standard();
        assert!(reg.is_excluded_from_tags("size"));
        assert!(reg.is_excluded_from_tags("mtime"));
        assert!(!reg.is_excluded_from_tags("path"));
        assert!(!reg.is_excluded_from_tags("name"));

        let excluded = reg.get_excluded_from_tags();
        assert!(excluded.contains(&"size".to_string()));
        assert!(excluded.contains(&"mtime".to_string()));
        assert!(!excluded.contains(&"path".to_string()));
    }

    #[test]
    fn test_tag_registry_location_tag_types() {
        let reg = TagRegistry::with_standard();
        let loc_types = reg.location_tag_types();
        assert!(loc_types.contains(&"path".to_string()));
        assert!(loc_types.contains(&"filename".to_string()));
        assert!(loc_types.contains(&"parentdir".to_string()));
        assert!(loc_types.contains(&"extension".to_string()));
        assert!(loc_types.contains(&"stem".to_string()));
        assert!(!loc_types.contains(&"name".to_string()));
        assert!(!loc_types.contains(&"is_dir".to_string()));
        assert!(!loc_types.contains(&"size".to_string()));
        assert!(!loc_types.contains(&"mtime".to_string()));
    }

    #[test]
    fn test_extension_fn_extract_skips_directory() {
        let dir = tempfile::tempdir().unwrap();
        let dir_with_ext = dir.path().join("sub.dir");
        std::fs::create_dir(&dir_with_ext).unwrap();
        let file_with_ext = dir.path().join("file.rs");
        std::fs::write(&file_with_ext, "content").unwrap();

        let ext_fn = ExtensionFn;
        assert_eq!(ext_fn.extract(&dir_with_ext).unwrap(), None);
        assert_eq!(
            ext_fn.extract(&file_with_ext).unwrap(),
            Some(Bitical::String("rs".to_string()))
        );
    }

    #[test]
    fn test_extension_fn_allows_direct_projection() {
        let is_dir_false = ResolvedNode::Match {
            tag_type: TagType::from("is_dir"),
            storage: crate::query::lens_schema::StorageMapping::Basic {
                column: SType::IsDir,
                tag_type: "is_dir".to_string(),
            },
            bitical_type: BiticalType::Boolean,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from(false),
        };
        let is_dir_true = ResolvedNode::Match {
            tag_type: TagType::from("is_dir"),
            storage: crate::query::lens_schema::StorageMapping::Basic {
                column: SType::IsDir,
                tag_type: "is_dir".to_string(),
            },
            bitical_type: BiticalType::Boolean,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from(true),
        };
        let other_node = ResolvedNode::Match {
            tag_type: TagType::from("name"),
            storage: crate::query::lens_schema::StorageMapping::Basic {
                column: SType::Name,
                tag_type: "name".to_string(),
            },
            bitical_type: BiticalType::String,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from("test"),
        };

        assert!(ExtensionFn.query().allows_direct_projection(None));
        assert!(ExtensionFn
            .query()
            .allows_direct_projection(Some(&is_dir_false)));
        assert!(!ExtensionFn
            .query()
            .allows_direct_projection(Some(&is_dir_true)));
        assert!(!ExtensionFn
            .query()
            .allows_direct_projection(Some(&other_node)));

        assert!(FilenameFn.query().allows_direct_projection(None));
        assert!(!FilenameFn
            .query()
            .allows_direct_projection(Some(&is_dir_false)));
    }

    #[test]
    fn test_stem_fn_extract_skips_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sub_dir = dir.path().join("sub.dir");
        std::fs::create_dir(&sub_dir).unwrap();
        let file = dir.path().join("file.tar.gz");
        std::fs::write(&file, "content").unwrap();

        let stem_fn = StemFn;
        assert_eq!(stem_fn.extract(&sub_dir).unwrap(), None);
        assert_eq!(
            stem_fn.extract(&file).unwrap(),
            Some(Bitical::String("file.tar".to_string()))
        );
    }

    #[test]
    fn test_stem_fn_allows_direct_projection() {
        let is_dir_false = ResolvedNode::Match {
            tag_type: TagType::from("is_dir"),
            storage: crate::query::lens_schema::StorageMapping::Basic {
                column: SType::IsDir,
                tag_type: "is_dir".to_string(),
            },
            bitical_type: BiticalType::Boolean,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from(false),
        };
        let is_dir_true = ResolvedNode::Match {
            tag_type: TagType::from("is_dir"),
            storage: crate::query::lens_schema::StorageMapping::Basic {
                column: SType::IsDir,
                tag_type: "is_dir".to_string(),
            },
            bitical_type: BiticalType::Boolean,
            op: ComparisonOp::Label(BasicOp::Eq),
            label: Label::from(true),
        };

        assert!(StemFn.query().allows_direct_projection(None));
        assert!(StemFn.query().allows_direct_projection(Some(&is_dir_false)));
        assert!(!StemFn.query().allows_direct_projection(Some(&is_dir_true)));
        assert_eq!(
            StemFn.query().implies(),
            Some((SType::IsDir.into(), Label::from(false)))
        );
    }

    #[test]
    fn test_registry_overwrite() {
        let mut reg = TagRegistry::new();
        reg.register(SimpleTag);
        reg.register(SimpleTag);
        assert!(reg.get("simple").is_some());
    }

    // Plan: 定義アイテムの id 区画 — Step 3
    // register() は呼び出し順に builtin_offset を採番する（宣言不要・列挙順固定）。
    #[test]
    fn test_register_assigns_sequential_builtin_offset() {
        let mut reg = TagRegistry::new();
        reg.register(SimpleTag);
        reg.register(IndexedTag);
        assert_eq!(reg.builtin_offset("simple"), Some(0));
        assert_eq!(reg.builtin_offset("indexed"), Some(1));
    }

    // register_plugin() は builtin_offset を採番しない（Sys 区画対象外）。
    #[test]
    fn test_register_plugin_has_no_builtin_offset() {
        let mut reg = TagRegistry::new();
        reg.register_plugin(SimpleTag);
        assert!(reg.get("simple").is_some());
        assert_eq!(reg.builtin_offset("simple"), None);
    }

    // Plan: 定義アイテムの id 区画 — Step 6
    // builtin_name_for_offset は builtin_offset の逆写像（Sys id 実体化時の名前解決に使う）。
    #[test]
    fn test_builtin_name_for_offset_reverses_builtin_offset() {
        let mut reg = TagRegistry::new();
        reg.register(SimpleTag);
        reg.register(IndexedTag);
        assert_eq!(reg.builtin_name_for_offset(0), Some("simple"));
        assert_eq!(reg.builtin_name_for_offset(1), Some("indexed"));
        assert_eq!(reg.builtin_name_for_offset(99), None);
    }

    // with_standard() の登録順がそのまま builtin_offset になる（先頭は file_id）。
    #[test]
    fn test_with_standard_builtin_offsets_follow_declaration_order() {
        let reg = TagRegistry::with_standard();
        assert_eq!(reg.builtin_offset("file_id"), Some(0));
        assert_eq!(reg.builtin_offset("path"), Some(1));
        assert_eq!(reg.builtin_offset("hash"), Some(10));
    }

    #[test]
    fn test_registry_get_arc() {
        let mut reg = TagRegistry::new();
        reg.register(SimpleTag);
        let arc = reg.get_arc("simple");
        assert!(arc.is_some());
    }

    #[test]
    fn test_registry_iter_arcs() {
        let mut reg = TagRegistry::new();
        reg.register(SimpleTag);
        let count = reg.iter_arcs().count();
        assert_eq!(count, 1);
    }

    // --- TagFunction defaults ---

    #[test]
    fn test_tag_function_defaults() {
        assert!(SimpleTag.index().is_none());
        assert!(SimpleTag.display().is_none());
        // query は常に存在し、宣言しなければ Query の全デフォルト実装が使われる
        let label = Label::from("x");
        assert_eq!(
            interpret_literal(SimpleTag.query(), &label).unwrap(),
            label
        );
        assert_eq!(SimpleTag.query().logical_type(), LogicalType::String);
    }

    // --- Index ---

    #[test]
    fn test_index_role_and_rank() {
        let f = IndexedTag;
        assert_eq!(f.index().unwrap().role(), ScanRole::Location);
        assert_eq!(f.default_rank(), 42);
    }

    #[test]
    fn test_index_extract() {
        let result = IndexedTag.extract(Path::new("/dummy")).unwrap();
        assert_eq!(result, Some(Bitical::String("value".to_string())));
    }

    // --- Query ---

    #[test]
    fn test_query_interpret() {
        let q = QueryTag;
        let label = Label::other(Bitical::String("hello".to_string()));
        let normalized = interpret_literal(q.query(), &label).unwrap();
        assert_eq!(normalized.as_str(), "HELLO");
    }

    // --- Phase 3 → Step 7: interpret ---

    #[test]
    fn test_size_interpret_glob_pattern_becomes_range() {
        let q = SizeFn;
        // 比較右辺のリテラルは Label::from(&str) と同じ形（TagType::Custom("")）で来る
        let label = Label::from("*MB");
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from("size")),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        assert!(
            !matches!(node, QueryNode::Comparison(_)),
            "a glob pattern must interpret to a range, not a single-point Comparison, got {:?}",
            node
        );
    }

    #[test]
    fn test_rank_interpret_numeric_string_converts() {
        let q = RankFn;
        let label = Label::other(Bitical::String("3".to_string()));
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from(SType::Rank)),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        assert_eq!(
            node,
            QueryNode::Comparison(ComparisonNode {
                first: Operand::TypeRef(TagType::from(SType::Rank)),
                rest: vec![(
                    ComparisonOp::Label(BasicOp::Eq),
                    Operand::Literal(TypedTag::new(SType::Rank, 3i64).label),
                )],
            }),
        );
    }

    #[test]
    fn test_rank_expand_unparseable_is_error() {
        let q = RankFn;
        let label = Label::other(Bitical::String("abc".to_string()));
        let tag = TypedTag::retag(SType::Rank, &label);
        let lens = crate::query::lens_schema::Lens::base_standard();
        let result =
            q.query()
                .expand(&TagType::from("rank"), &label, &tag, &lens);
        assert!(
            result.is_err(),
            "rank:abc must not be silently passed through"
        );
    }

    // --- ExtensionFn::interpret の記号のみ判定 ---

    #[test]
    fn test_extension_interpret_glob_star_not_treated_as_extension() {
        let q = ExtensionFn;
        let label = Label::other(Bitical::String("*".to_string()));
        let normalized = interpret_literal(q.query(), &label).unwrap();
        assert_eq!(normalized, label);
    }

    #[test]
    fn test_extension_interpret_glob_question_mark_not_treated_as_extension() {
        let q = ExtensionFn;
        let label = Label::other(Bitical::String("?".to_string()));
        let normalized = interpret_literal(q.query(), &label).unwrap();
        assert_eq!(normalized, label);
    }

    #[test]
    fn test_extension_interpret_allowed_symbol_only_stays_extension() {
        let q = ExtensionFn;
        let label = Label::other(Bitical::String("~".to_string()));
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from(SType::Extension)),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        assert_eq!(
            node,
            QueryNode::Comparison(ComparisonNode {
                first: Operand::TypeRef(TagType::from(SType::Extension)),
                rest: vec![(
                    ComparisonOp::Label(BasicOp::Eq),
                    Operand::Literal(
                        TypedTag::new(SType::Extension, "~").label
                    ),
                )],
            }),
        );
    }

    #[test]
    fn test_mtime_interpret_date_string_becomes_range() {
        let q = MtimeFn;
        let label = Label::other(Bitical::String("2026-02-01".to_string()));
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from(SType::Mtime)),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let QueryNode::DateTimeRange { range, .. } = node else {
            panic!("expected DateTimeRange, got {:?}", node)
        };
        let date = crate::types::DateTime::Date(
            chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
        );
        assert_eq!(
            range.as_interval(),
            date.to_interval().unwrap().as_interval()
        );
    }

    #[test]
    fn test_mtime_interpret_year_string_becomes_range() {
        let q = MtimeFn;
        let label = Label::other(Bitical::String("2026".to_string()));
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from(SType::Mtime)),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        assert!(
            matches!(node, QueryNode::DateTimeRange { .. }),
            "bare YYYY must interpret to a DateTimeRange, got {:?}",
            node
        );
    }

    #[test]
    fn test_mtime_interpret_non_date_is_error() {
        let q = MtimeFn;
        let label = Label::other(Bitical::String("not-a-date".to_string()));
        let result = q.query().interpret(
            &Operand::TypeRef(TagType::from(SType::Mtime)),
            ComparisonOp::Label(BasicOp::Eq),
            &label,
        );
        assert!(
            result.is_err(),
            "mtime:not-a-date must not be silently passed through"
        );
    }

    #[test]
    fn test_mtime_interpret_year_month_string_becomes_range() {
        let q = MtimeFn;
        let label = Label::other(Bitical::String("2026-02".to_string()));
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from(SType::Mtime)),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let QueryNode::DateTimeRange { range, .. } = node else {
            panic!("expected DateTimeRange, got {:?}", node)
        };
        let year_month = crate::types::DateTime::YearMonth {
            year: 2026,
            month: 2,
        };
        assert_eq!(
            range.as_interval(),
            year_month.to_interval().unwrap().as_interval()
        );
    }

    #[test]
    fn test_mtime_interpret_natural_language_becomes_range() {
        let q = MtimeFn;
        let label = Label::other(Bitical::String("today".to_string()));
        let node = q
            .query()
            .interpret(
                &Operand::TypeRef(TagType::from(SType::Mtime)),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        assert!(
            matches!(node, QueryNode::DateTimeRange { .. }),
            "natural language must interpret to a DateTimeRange, got {:?}",
            node
        );
    }

    // --- DisplayFormat / DisplayFormats ---

    #[test]
    fn test_display_format_default() {
        let fmt = DisplayFormat::default();
        assert_eq!(fmt.id, "raw");
        assert_eq!(fmt.label, "Raw");
    }

    #[test]
    fn test_display_formats_default() {
        let fmts = DisplayFormats::default();
        assert_eq!(fmts.default.id, "raw");
        assert!(fmts.options.is_empty());
    }

    // --- Display: 優先 Order ---

    // TypeFn は Display で優先 Order（item_id 降順）を宣言する
    #[test]
    fn typefn_display_declares_item_id_order() {
        use crate::types::{Order, SType};
        let display =
            TypeFn.display().expect("TypeFn should declare a Display");
        assert_eq!(display.preferred_order(), vec![Order::desc(SType::ItemId)]);
    }

    // 優先 Order の既定は空（SizeFn は Display を持つが宣言しない）
    #[test]
    fn display_preferred_order_defaults_to_empty() {
        let display = SizeFn.display().expect("SizeFn declares a Display");
        assert!(display.preferred_order().is_empty());
    }

    // --- ttql_parse / ttql! ---

    #[test]
    fn test_ttql_parse_basic() {
        let node = ttql_parse("extension:rs");
        match node {
            QueryNode::TypedTag(_) | QueryNode::And(_) => {}
            other => panic!("Unexpected QueryNode: {:?}", other),
        }
    }

    #[test]
    fn test_ttql_macro() {
        let tag = "extension";
        let node = crate::ttql!("{tag}:rs");
        match node {
            QueryNode::TypedTag(_) | QueryNode::And(_) => {}
            other => panic!("Unexpected QueryNode: {:?}", other),
        }
    }

    // --- SizeFn::interpret の glob 翻訳（数値部のフィールド単位 glob） ---

    /// (first, op) -> bytes のペアを取り出す。first の形は問わない
    /// （TypeRef=単純な範囲 / Calculation=剰余の周期条件）。
    fn extract_size_bounds(
        result: &QueryNode,
    ) -> (Option<i64>, Option<i64>, crate::query::ast::Operand) {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::Label;
        let QueryNode::And(nodes) = result else {
            panic!("expected And, got {:?}", result)
        };
        assert_eq!(nodes.len(), 2);
        let mut ge = None;
        let mut le = None;
        let mut first = None;
        for n in nodes {
            let QueryNode::Comparison(c) = n else {
                panic!("expected Comparison, got {:?}", n)
            };
            first = Some(c.first.clone());
            let (op, val) = &c.rest[0];
            let Operand::Literal(Label {
                value: Bitical::Integer(bytes),
                ..
            }) = val
            else {
                panic!("expected Label::Size literal, got {:?}", val)
            };
            match op {
                ComparisonOp::Label(BasicOp::Ge) => ge = Some(*bytes),
                ComparisonOp::Label(BasicOp::Le) => le = Some(*bytes),
                other => panic!("unexpected op {:?}", other),
            }
        }
        (ge, le, first.unwrap())
    }

    #[test]
    fn test_size_expand_glob_star_mb_matches_all_sizes() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("*MB".to_string()));
        let result = SizeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let (ge, le, first) = extract_size_bounds(&result);
        assert_eq!(ge, Some(0));
        assert_eq!(le, Some(i64::MAX));
        assert!(matches!(first, Operand::TypeRef(_)));
    }

    #[test]
    fn test_size_expand_glob_star_b_matches_all_sizes() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("*B".to_string()));
        let result = SizeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let (ge, le, first) = extract_size_bounds(&result);
        assert_eq!(ge, Some(0));
        assert_eq!(le, Some(i64::MAX));
        assert!(matches!(first, Operand::TypeRef(_)));
    }

    #[test]
    fn test_size_expand_glob_decimal_free_integer_literal_translates_to_single_range(
    ) {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("2.*MB".to_string()));
        let result = SizeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let (ge, le, first) = extract_size_bounds(&result);
        // 整数部が2で小数部が自由 → [2.00MB, 3.00MB)。
        assert_eq!(ge, Some(2_097_152));
        assert_eq!(le, Some(3_145_727));
        assert!(matches!(first, Operand::TypeRef(_)));
    }

    #[test]
    fn test_size_expand_glob_integer_free_decimal_literal_translates_to_periodic_condition(
    ) {
        use crate::query::ast::{ArithmeticOp, BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("*.5MB".to_string()));
        let result = SizeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let (ge, le, first) = extract_size_bounds(&result);
        // 小数第1位が5・第2位は自由 → 1MBごとの剰余が [0.50MB, 0.60MB) に入る周期条件。
        assert_eq!(ge, Some(524_288));
        assert_eq!(le, Some(629_145));
        let Operand::Calculation(calc) = first else {
            panic!("expected Calculation (modulo), got {:?}", first)
        };
        assert_eq!(calc.op, ArithmeticOp::Mod);
        assert!(matches!(calc.left, Operand::TypeRef(_)));
        assert_eq!(
            calc.right,
            Operand::Literal(TypedTag::new(SType::Size, 1024 * 1024i64).label)
        );
    }

    #[test]
    fn test_size_expand_glob_two_digit_decimal_narrows_to_second_place() {
        use crate::query::ast::{ArithmeticOp, BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("*.55MB".to_string()));
        let result = SizeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let (ge, le, first) = extract_size_bounds(&result);
        // 2桁とも指定されたので [0.55MB, 0.56MB) に狭まる。
        assert_eq!(ge, Some(576_717));
        assert_eq!(le, Some(587_202));
        let Operand::Calculation(calc) = first else {
            panic!("expected Calculation (modulo), got {:?}", first)
        };
        assert_eq!(calc.op, ArithmeticOp::Mod);
    }

    #[test]
    fn test_size_expand_glob_three_digit_decimal_narrows_to_third_place() {
        use crate::query::ast::{ArithmeticOp, BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("*.555MB".to_string()));
        let result = SizeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let (ge, le, first) = extract_size_bounds(&result);
        // 桁数に上限はない。3桁とも指定されたので [0.555MB, 0.556MB) に狭まる。
        assert_eq!(ge, Some(581_960));
        assert_eq!(le, Some(583_008));
        let Operand::Calculation(calc) = first else {
            panic!("expected Calculation (modulo), got {:?}", first)
        };
        assert_eq!(calc.op, ArithmeticOp::Mod);
    }

    #[test]
    fn test_size_expand_glob_digit_prefix_partial_glob_is_error() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType};
        let tag_type = TagType::from(SType::Size);
        let label = Label::other(Bitical::String("1*".to_string()));
        let result = SizeFn.query().interpret(
            &Operand::TypeRef(tag_type),
            ComparisonOp::Label(BasicOp::Eq),
            &label,
        );
        // フィールド内の部分 glob は整数部/小数部いずれの形式でも解釈できないので、
        // 元のタグ一致へ黙って通さずエラーにする。
        assert!(result.is_err());
    }

    // --- SizeFn::expand_comparison の glob 翻訳（B・C・D・F の size 列） ---

    /// 単一の Comparison ノードから (first, op, バイト値) を取り出す。
    fn extract_single_size_comparison(
        result: &QueryNode,
    ) -> (crate::query::ast::Operand, crate::query::ast::BasicOp, i64) {
        use crate::query::ast::{ComparisonOp, Operand};
        use crate::types::Label;
        let QueryNode::Comparison(c) = result else {
            panic!("expected Comparison, got {:?}", result)
        };
        assert_eq!(c.rest.len(), 1);
        let (op, val) = &c.rest[0];
        let basic_op = match op {
            ComparisonOp::Label(b) | ComparisonOp::Scalar(b) => *b,
        };
        let Operand::Literal(Label {
            value: Bitical::Integer(bytes),
            ..
        }) = val
        else {
            panic!("expected Label::Size literal, got {:?}", val)
        };
        (c.first.clone(), basic_op, *bytes)
    }

    fn size_glob_comparison_node(
        op: crate::query::ast::BasicOp,
        pattern: &str,
    ) -> crate::query::ast::ComparisonNode {
        use crate::query::ast::{ComparisonOp, Operand};
        use crate::types::{Bitical, SType, TagType};
        crate::query::ast::ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::Size)),
            rest: vec![(
                ComparisonOp::Label(op),
                Operand::Literal(Label::other(Bitical::String(
                    pattern.to_string(),
                ))),
            )],
        }
    }

    /// 整数部リテラル・小数部自由（範囲形）は、順序演算子ごとに区間の境界へ翻訳される。
    /// Gt/Le は上限側、Ge/Lt は下限側の境界を使う（日付の区間形と同じ行列）。
    #[test]
    fn test_size_expand_comparison_range_glob_order_ops_use_interval_bounds() {
        use crate::query::ast::{BasicOp, Operand};
        use crate::types::SType;
        let size_ref = Operand::TypeRef(SType::Size.into());

        let gt = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Gt, "2.*MB"))
            .unwrap();
        let (first, op, val) = extract_single_size_comparison(&gt);
        assert_eq!(first, size_ref);
        assert_eq!(op, BasicOp::Gt);
        assert_eq!(val, 3_145_727);

        let ge = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Ge, "2.*MB"))
            .unwrap();
        let (_, op, val) = extract_single_size_comparison(&ge);
        assert_eq!(op, BasicOp::Ge);
        assert_eq!(val, 2_097_152);

        let lt = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Lt, "2.*MB"))
            .unwrap();
        let (_, op, val) = extract_single_size_comparison(&lt);
        assert_eq!(op, BasicOp::Lt);
        assert_eq!(val, 2_097_152);

        let le = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Le, "2.*MB"))
            .unwrap();
        let (_, op, val) = extract_single_size_comparison(&le);
        assert_eq!(op, BasicOp::Le);
        assert_eq!(val, 3_145_727);
    }

    /// 範囲形の Eq/Ne は、素の値と同じ And/Or の2条件に翻訳される。
    #[test]
    fn test_size_expand_comparison_range_glob_eq_and_ne() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::Label;

        let eq = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Eq, "2.*MB"))
            .unwrap();
        let (ge, le, _) = extract_size_bounds(&eq);
        assert_eq!(ge, Some(2_097_152));
        assert_eq!(le, Some(3_145_727));

        let ne = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Ne, "2.*MB"))
            .unwrap();
        let QueryNode::Or(nodes) = &ne else {
            panic!("expected Or, got {:?}", ne)
        };
        assert_eq!(nodes.len(), 2);
        for n in nodes {
            let QueryNode::Comparison(c) = n else {
                panic!("expected Comparison, got {:?}", n)
            };
            let (op, val) = &c.rest[0];
            let Operand::Literal(Label {
                value: Bitical::Integer(bytes),
                ..
            }) = val
            else {
                panic!("expected Label::Size literal, got {:?}", val)
            };
            match op {
                ComparisonOp::Label(BasicOp::Lt) => {
                    assert_eq!(*bytes, 2_097_152)
                }
                ComparisonOp::Label(BasicOp::Gt) => {
                    assert_eq!(*bytes, 3_145_727)
                }
                other => panic!("unexpected op {:?}", other),
            }
        }
    }

    /// 整数部自由・小数部リテラル（周期形）は first を剰余（Calculation）へ包んだうえで
    /// 同じ区間の境界行列を適用する。
    #[test]
    fn test_size_expand_comparison_periodic_glob_order_ops_wrap_modulo() {
        use crate::query::ast::{ArithmeticOp, BasicOp, Operand};

        let gt = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Gt, "*.5MB"))
            .unwrap();
        let (first, op, val) = extract_single_size_comparison(&gt);
        assert_eq!(op, BasicOp::Gt);
        assert_eq!(val, 629_145);
        let Operand::Calculation(calc) = first else {
            panic!("expected Calculation (modulo), got {:?}", gt)
        };
        assert_eq!(calc.op, ArithmeticOp::Mod);
        assert!(matches!(calc.left, Operand::TypeRef(_)));

        let ge = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Ge, "*.5MB"))
            .unwrap();
        let (_, op, val) = extract_single_size_comparison(&ge);
        assert_eq!(op, BasicOp::Ge);
        assert_eq!(val, 524_288);
    }

    /// first が単純な TypeRef でない場合（例: max(size:) :> *.5MB）でも、first の構造が
    /// 剰余の Calculation の内側にそのまま保持される必要がある（Mtime と同じ回帰防止）。
    #[test]
    fn test_size_expand_comparison_aggregation_wrapped_size_preserves_first() {
        use crate::query::ast::{
            AggregationNode, ArithmeticAggOp, ArithmeticOp, BasicOp,
            ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Bitical, SType, TagType};
        let agg = Operand::Aggregation(Box::new(AggregationNode::Arithmetic {
            op: ArithmeticAggOp::Max,
            inner: Box::new(QueryNode::base_nest(Operand::TypeRef(
                TagType::from(SType::Size),
            ))),
        }));
        let node = ComparisonNode {
            first: agg.clone(),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Gt),
                Operand::Literal(Label::other(Bitical::String(
                    "*.5MB".to_string(),
                ))),
            )],
        };
        let result = SizeFn.query().expand_comparison(node).unwrap();
        let (first, op, _) = extract_single_size_comparison(&result);
        assert_eq!(op, BasicOp::Gt);
        let Operand::Calculation(calc) = first else {
            panic!("expected Calculation (modulo), got {:?}", result)
        };
        assert_eq!(calc.op, ArithmeticOp::Mod);
        assert_eq!(calc.left, agg, "first（集約）が保持されているべき");
    }

    /// フィールド内の部分 glob は解釈できないので、比較の右辺でもエラーにする。
    #[test]
    fn test_size_expand_comparison_digit_prefix_partial_glob_is_error() {
        use crate::query::ast::BasicOp;
        let result = SizeFn
            .query()
            .expand_comparison(size_glob_comparison_node(BasicOp::Gt, "1*"));
        assert!(result.is_err(), "got: {:?}", result);
    }

    // --- MtimeFn::expand の glob 翻訳 ---

    #[test]
    fn test_mtime_expand_glob_month_day_slot_translates_to_slots_range() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, DateTimeRange, Label, SType, TagType};
        let tag_type = TagType::from(SType::Mtime);
        let label = Label::other(Bitical::String("*-02-01".to_string()));
        let result = MtimeFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type.clone()),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let QueryNode::DateTimeRange { first, op, range } = result else {
            panic!("expected DateTimeRange, got {:?}", result)
        };
        assert_eq!(first, crate::query::ast::Operand::TypeRef(tag_type));
        assert_eq!(op, BasicOp::Eq);
        assert_eq!(range, DateTimeRange::parse_slot_glob("*-02-01").unwrap());
    }

    // --- ItemIdFn::expand の glob 翻訳 ---

    #[test]
    fn test_item_id_expand_glob_origin_star_translates_to_block_range() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, Origin, SType, TagType};
        let tag_type = TagType::from(SType::ItemId);
        let label = Label::other(Bitical::String("File(*)".to_string()));
        let result = ItemIdFn
            .query()
            .interpret(
                &Operand::TypeRef(tag_type),
                ComparisonOp::Label(BasicOp::Eq),
                &label,
            )
            .unwrap();
        let QueryNode::And(nodes) = result else {
            panic!("expected And, got {:?}", result)
        };
        assert_eq!(nodes.len(), 2);
        let mut ge = None;
        let mut le = None;
        for n in &nodes {
            let QueryNode::Comparison(c) = n else {
                panic!("expected Comparison, got {:?}", n)
            };
            let (op, val) = &c.rest[0];
            let Operand::Literal(Label {
                value: Bitical::Integer(id),
                ..
            }) = val
            else {
                panic!("expected Label::ItemId literal, got {:?}", val)
            };
            match op {
                ComparisonOp::Label(BasicOp::Ge) => ge = Some(*id),
                ComparisonOp::Label(BasicOp::Le) => le = Some(*id),
                other => panic!("unexpected op {:?}", other),
            }
        }
        assert_eq!(ge, Some(Origin::File.block_lo()));
        assert_eq!(le, Some(Origin::File.block_hi() - 1));
    }

    // --- IsDirFn::expand の glob 翻訳 ---

    #[test]
    fn test_isdir_expand_glob_star_translates_to_true_or_false() {
        use crate::query::ast::{BasicOp, ComparisonOp, Operand};
        use crate::types::{Bitical, Label, SType, TagType, TypedTag};
        let tag_type = TagType::from(SType::IsDir);
        let label = Label::other(Bitical::String("*".to_string()));
        let typed_tag = TypedTag::retag(SType::IsDir, &label);
        let result = IsDirFn
            .query()
            .expand(
                &tag_type,
                &label,
                &typed_tag,
                &crate::query::lens_schema::Lens::base_standard(),
            )
            .unwrap();
        let QueryNode::Or(nodes) = result else {
            panic!("expected Or, got {:?}", result)
        };
        assert_eq!(nodes.len(), 2);
        let bools: Vec<bool> = nodes
            .iter()
            .map(|n| {
                let QueryNode::Comparison(c) = n else {
                    panic!("expected Comparison, got {:?}", n)
                };
                assert_eq!(c.rest[0].0, ComparisonOp::Label(BasicOp::Eq));
                let Operand::Literal(Label {
                    value: Bitical::Boolean(b),
                    ..
                }) = &c.rest[0].1
                else {
                    panic!(
                        "expected Label::IsDir literal, got {:?}",
                        c.rest[0].1
                    )
                };
                *b
            })
            .collect();
        assert!(bools.contains(&true));
        assert!(bools.contains(&false));
    }

    // --- IsDirFn::expand_comparison の glob 翻訳 ---

    #[test]
    fn test_isdir_expand_comparison_glob_eq_enumerates_matching_boolean() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Bitical, Label, SType, TagType};
        let node = ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::IsDir)),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Eq),
                Operand::Literal(Label::other(Bitical::String(
                    "tr*".to_string(),
                ))),
            )],
        };
        let result = IsDirFn.query().expand_comparison(node).unwrap();
        let QueryNode::Comparison(c) = result else {
            panic!("expected Comparison, got {:?}", result)
        };
        assert_eq!(c.rest[0].0, ComparisonOp::Label(BasicOp::Eq));
        assert_eq!(
            c.rest[0].1,
            Operand::Literal(TypedTag::new(SType::IsDir, true).label)
        );
    }

    #[test]
    fn test_isdir_expand_comparison_glob_ne_enumerates_non_matching_boolean() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Bitical, Label, SType, TagType};
        let node = ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::IsDir)),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Ne),
                Operand::Literal(Label::other(Bitical::String(
                    "tr*".to_string(),
                ))),
            )],
        };
        let result = IsDirFn.query().expand_comparison(node).unwrap();
        let QueryNode::Comparison(c) = result else {
            panic!("expected Comparison, got {:?}", result)
        };
        assert_eq!(c.rest[0].0, ComparisonOp::Label(BasicOp::Eq));
        assert_eq!(
            c.rest[0].1,
            Operand::Literal(TypedTag::new(SType::IsDir, false).label)
        );
    }

    #[test]
    fn test_isdir_expand_comparison_full_match_glob_ne_becomes_false() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Bitical, Label, SType, TagType};
        let node = ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::IsDir)),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Ne),
                Operand::Literal(Label::other(Bitical::String(
                    "*".to_string(),
                ))),
            )],
        };
        let result = IsDirFn.query().expand_comparison(node).unwrap();
        assert_eq!(result, QueryNode::Or(vec![]));
    }

    #[test]
    fn test_isdir_expand_comparison_full_match_glob_order_ops_follow_domain_rule(
    ) {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Bitical, Label, SType, TagType};
        let case = |op: BasicOp| {
            let node = ComparisonNode {
                first: Operand::TypeRef(TagType::from(SType::IsDir)),
                rest: vec![(
                    ComparisonOp::Label(op),
                    Operand::Literal(Label::other(Bitical::String(
                        "*".to_string(),
                    ))),
                )],
            };
            IsDirFn.query().expand_comparison(node).unwrap()
        };
        // Gt/Lt は全域 glob に対して 0 件（FALSE）
        assert_eq!(case(BasicOp::Gt), QueryNode::Or(vec![]));
        assert_eq!(case(BasicOp::Lt), QueryNode::Or(vec![]));
        // Ge/Le は全域 glob に対して全件（TRUE）
        assert_eq!(case(BasicOp::Ge), QueryNode::And(vec![]));
        assert_eq!(case(BasicOp::Le), QueryNode::And(vec![]));
    }

    // --- Phase 5: MtimeFn::expand_comparison ---

    #[test]
    fn test_mtime_expand_comparison_date_label_gt() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{DateTime, Label, SType, TagType};
        use chrono::NaiveDate;
        let date = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let dt = DateTime::Date(date);
        let node = ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::Mtime)),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Gt),
                Operand::Literal(Label::from("2026-02-01")),
            )],
        };
        let result = MtimeFn.query().expand_comparison(node).unwrap();
        let QueryNode::DateTimeRange { first, op, range } = result else {
            panic!("expected DateTimeRange, got {:?}", result)
        };
        assert_eq!(first, Operand::TypeRef(TagType::from(SType::Mtime)));
        assert_eq!(op, BasicOp::Gt);
        assert_eq!(
            range.as_interval(),
            dt.to_interval().unwrap().as_interval()
        );
    }

    #[test]
    fn test_mtime_expand_comparison_date_label_eq_is_date_time_range() {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Label, SType, TagType};
        let node = ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::Mtime)),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Eq),
                Operand::Literal(Label::from("2026-02-01")),
            )],
        };
        let result = MtimeFn.query().expand_comparison(node).unwrap();
        let QueryNode::DateTimeRange { op, .. } = result else {
            panic!("expected DateTimeRange for Eq, got {:?}", result)
        };
        assert_eq!(op, BasicOp::Eq);
    }

    #[test]
    fn test_mtime_expand_comparison_aggregation_wrapped_date_preserves_first() {
        // first が単純な TypeRef でない場合（例: max(mtime:) < 2026-02-01）でも、
        // DateTimeRange.first に集約の構造がそのまま保持される必要がある
        // （集約が消えて単純タグ一致に化ける回帰を test_fetch_boolean が実データで検出した）。
        use crate::query::ast::{
            AggregationNode, ArithmeticAggOp, BasicOp, ComparisonNode,
            ComparisonOp, Operand,
        };
        use crate::types::{DateTime, Label, SType, TagType};
        use chrono::NaiveDate;
        let date = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let dt = DateTime::Date(date);
        let agg = Operand::Aggregation(Box::new(AggregationNode::Arithmetic {
            op: ArithmeticAggOp::Max,
            inner: Box::new(QueryNode::base_nest(Operand::TypeRef(
                TagType::from(SType::Mtime),
            ))),
        }));
        let node = ComparisonNode {
            first: agg.clone(),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Lt),
                Operand::Literal(Label::from("2026-02-01")),
            )],
        };
        let result = MtimeFn.query().expand_comparison(node).unwrap();
        let QueryNode::DateTimeRange { first, op, range } = result else {
            panic!(
                "expected DateTimeRange preserving the aggregation first, got {:?}",
                result
            )
        };
        assert_eq!(first, agg, "first（集約）が保持されているべき");
        assert_eq!(op, BasicOp::Lt);
        assert_eq!(
            range.as_interval(),
            dt.to_interval().unwrap().as_interval()
        );
    }

    #[test]
    fn test_mtime_expand_comparison_slot_glob_direct_tag_becomes_date_time_range(
    ) {
        use crate::query::ast::{
            BasicOp, ComparisonNode, ComparisonOp, Operand,
        };
        use crate::types::{Bitical, DateTimeRange, SType, TagType};
        let node = ComparisonNode {
            first: Operand::TypeRef(TagType::from(SType::Mtime)),
            rest: vec![(
                ComparisonOp::Label(BasicOp::Gt),
                Operand::Literal(Label::other(Bitical::String(
                    "*-02-01".to_string(),
                ))),
            )],
        };
        let result = MtimeFn.query().expand_comparison(node).unwrap();
        let QueryNode::DateTimeRange { first, op, range } = result else {
            panic!("expected DateTimeRange, got {:?}", result)
        };
        assert_eq!(first, Operand::TypeRef(TagType::from(SType::Mtime)));
        assert_eq!(op, BasicOp::Gt);
        assert_eq!(range, DateTimeRange::parse_slot_glob("*-02-01").unwrap());
    }

    // --- implies(): 宣言した含意が両形で実際に合成されるか ---

    fn mentions_tag(
        node: &QueryNode,
        tag_type: &TagType,
        label: &Label,
    ) -> bool {
        match node {
            QueryNode::TypedTag(tt) => {
                (tt.tag_type() == *tag_type && tt.value() == label.value())
                    || match tt.node().as_ref() {
                        crate::query::Node::Query(inner)
                        | crate::query::Node::Expanded(inner) => {
                            mentions_tag(inner, tag_type, label)
                        }
                        crate::query::Node::Resolved(_) => false,
                    }
            }
            QueryNode::And(nodes) | QueryNode::Or(nodes) => {
                nodes.iter().any(|n| mentions_tag(n, tag_type, label))
            }
            _ => false,
        }
    }

    #[test]
    fn test_declared_implication_is_composed_in_tag_and_projection_forms() {
        use crate::query::lens_schema::Lens;
        use crate::types::TypedTag;
        let registry = TagRegistry::with_standard();
        let lens = Lens::from_registry(&registry);
        for (stype, q) in [
            (SType::Directory, DirectoryFn.query()),
            (SType::Filename, FilenameFn.query()),
            (SType::Extension, ExtensionFn.query()),
        ] {
            let (imp_type, imp_label) = q
                .implies()
                .unwrap_or_else(|| panic!("{stype:?} must declare implies()"));
            let tag_type = TagType::from(stype);
            let label = Label::from("x");
            let tag = TypedTag::retag(tag_type.clone(), &label);

            let expanded = q.expand(&tag_type, &label, &tag, &lens).unwrap();
            assert!(
                mentions_tag(&expanded, &imp_type, &imp_label),
                "{stype:?} tag form dropped its declared implication: {expanded:?}"
            );

            let projection = q.expand_projection(&tag_type);
            assert!(
                mentions_tag(&projection, &imp_type, &imp_label),
                "{stype:?} projection form dropped its declared implication: {projection:?}"
            );
        }
    }

    // --- TypeFn::expand: Literal=完全一致検索 / String=glob検索 の振り分け ---

    fn resolve_definition_candidates(
        tag_fn: &dyn Query,
        stype: SType,
        label: Label,
        registry: &TagRegistry,
    ) -> Vec<crate::query::ast::Candidate> {
        use crate::query::lens_resolver::resolve_query_node;
        use crate::query::lens_schema::Lens;
        use crate::query::ResolvedNode;
        use crate::types::{TagType, TypedTag};
        let tag_type = TagType::from(stype);
        let tag = TypedTag::retag(tag_type.clone(), &label);
        let lens = Lens::from_registry(registry);
        let expanded = tag_fn.expand(&tag_type, &label, &tag, &lens).unwrap();
        let ResolvedNode::DefinitionRef { def, .. } =
            resolve_query_node(&lens, expanded).unwrap()
        else {
            panic!("expected DefinitionRef")
        };
        def.candidates
    }

    #[test]
    fn test_type_expand_string_pattern_bakes_registered_candidates() {
        use crate::query::ast::Candidate;
        use crate::types::ItemId;
        // `type:*`（unquoted String パターン）は glob検索。
        // resolve 段で schema の登録型名＋default_rank＋固定 Sys id が candidates になる。
        let registry = TagRegistry::with_standard();
        let candidates = resolve_definition_candidates(
            TypeFn.query(),
            SType::Type,
            Label::from("*"),
            &registry,
        );
        let hash_rank = registry.get("hash").unwrap().default_rank();
        let filename_rank = registry.get("filename").unwrap().default_rank();
        let hash_sys_id = Origin::Builtin.block_lo()
            + registry.builtin_offset("hash").unwrap() as i64;
        let filename_sys_id = Origin::Builtin.block_lo()
            + registry.builtin_offset("filename").unwrap() as i64;
        assert!(
            candidates.contains(&Candidate {
                name: "hash".to_string(),
                rank: hash_rank,
                id: ItemId::Stored(hash_sys_id)
            }),
            "candidates should include unused registered type 'hash' with its fixed Sys id, got {:?}",
            candidates
        );
        assert!(
            candidates.contains(&Candidate {
                name: "filename".to_string(),
                rank: filename_rank,
                id: ItemId::Stored(filename_sys_id)
            }),
            "candidates should include registered type 'filename' with its fixed Sys id, got {:?}",
            candidates
        );
    }

    // プラグイン登録型（register_plugin）は candidates に載るが固定 Sys id は持たない。
    #[test]
    fn test_type_expand_string_pattern_plugin_candidate_has_no_sys_id() {
        use crate::types::{Bitical, ItemId};
        let mut registry = TagRegistry::with_standard();
        registry.register_plugin(QueryTag);
        let candidates = resolve_definition_candidates(
            TypeFn.query(),
            SType::Type,
            Label::other(Bitical::String("*".to_string())),
            &registry,
        );
        let qtest_rank = registry.get("qtest").unwrap().default_rank();
        assert!(
            candidates.iter().any(|c| {
                c.name == "qtest"
                    && c.rank == qtest_rank
                    && matches!(c.id, ItemId::Settling(Origin::Plugin, _))
            }),
            "plugin-registered candidate should have no fixed Sys id, got {:?}",
            candidates
        );
    }

    #[test]
    fn test_type_expand_literal_is_exact_match_lookup_with_registry_candidates()
    {
        use crate::query::ast::Candidate;
        use crate::types::ItemId;
        // `type:"filename"`（quoted Literal）は完全一致検索だが、Stored/Volatile
        // の区別（固定 Sys id を持つ組み込みかどうか）のため、registry 由来の
        // candidates は resolve 段で glob検索と同様に含める。
        let registry = TagRegistry::with_standard();
        let candidates = resolve_definition_candidates(
            TypeFn.query(),
            SType::Type,
            Label::from("filename".to_string()),
            &registry,
        );
        let filename_rank = registry.get("filename").unwrap().default_rank();
        let filename_sys_id = Origin::Builtin.block_lo()
            + registry.builtin_offset("filename").unwrap() as i64;
        assert!(
            candidates.contains(&Candidate {
                name: "filename".to_string(),
                rank: filename_rank,
                id: ItemId::Stored(filename_sys_id)
            }),
            "exact-match lookup should still recognize a registered built-in's fixed Sys id, got {:?}",
            candidates
        );
    }

    #[test]
    fn test_typed_tag_expand_string_pattern_has_no_registry_candidates() {
        use crate::types::Bitical;
        // `tag:*` のソースは Stored 定義行と使用中ペアのみ。
        // registry は型のソースなので tag: の candidates にはならない。
        let registry = TagRegistry::with_standard();
        let candidates = resolve_definition_candidates(
            TypedTagFn.query(),
            SType::TypedTag,
            Label::other(Bitical::String("*".to_string())),
            &registry,
        );
        assert!(
            candidates.is_empty(),
            "tag: has no registry source, got {:?}",
            candidates
        );
    }

    // --- OriginFn::expand ---

    #[test]
    fn test_origin_expand_system_alias_becomes_or_of_small_classification() {
        use crate::query::lens_schema::Lens;
        use crate::types::{Bitical, SType, TagType, TypedTag};
        let tag_type = TagType::from(SType::Origin);
        let label = Label::other(Bitical::String("system".to_string()));
        let typed_tag = TypedTag::retag(SType::Origin, &label);
        let result = OriginFn
            .query()
            .expand(&tag_type, &label, &typed_tag, &Lens::base_standard())
            .unwrap();
        let QueryNode::Or(nodes) = result else {
            panic!("expected Or, got {:?}", result)
        };
        let mut labels = Vec::new();
        for node in &nodes {
            match node {
                QueryNode::ColumnMatch { label, .. } => {
                    labels.push(label.as_str().to_string());
                }
                QueryNode::Or(sub_nodes) => {
                    for sub in sub_nodes {
                        if let QueryNode::ColumnMatch { label, .. } = sub {
                            labels.push(label.as_str().to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        assert_eq!(labels.len(), 3);
        assert!(labels.contains(&"builtin".to_string()));
        assert!(labels.contains(&"file".to_string()));
        assert!(labels.contains(&"plugin".to_string()));
    }

    #[test]
    fn test_origin_expand_non_alias_label_is_direct_column_match() {
        use crate::query::lens_schema::Lens;
        use crate::types::{Bitical, SType, TagType, TypedTag};
        let tag_type = TagType::from(SType::Origin);
        let label = Label::other(Bitical::String("user".to_string()));
        let typed_tag = TypedTag::retag(SType::Origin, &label);
        let result = OriginFn
            .query()
            .expand(&tag_type, &label, &typed_tag, &Lens::base_standard())
            .unwrap();
        let QueryNode::ColumnMatch { tag, label: l } = result else {
            panic!("expected ColumnMatch, got {:?}", result)
        };
        assert_eq!(tag, SType::Origin);
        assert_eq!(l.as_str(), "user");
    }

    #[test]
    fn test_origin_expand_glob_generates_definition_ref_and_column_match() {
        use crate::query::lens_schema::Lens;
        use crate::types::{Bitical, SType, TagType, TypedTag};
        let tag_type = TagType::from(SType::Origin);
        let label = Label::other(Bitical::String("b*".to_string()));
        let typed_tag = TypedTag::retag(SType::Origin, &label);
        let result = OriginFn
            .query()
            .expand(&tag_type, &label, &typed_tag, &Lens::base_standard())
            .unwrap();
        let QueryNode::Or(nodes) = result else {
            panic!("expected Or, got {:?}", result)
        };
        assert_eq!(nodes.len(), 2);

        let has_column_match = nodes
            .iter()
            .any(|n| matches!(n, QueryNode::ColumnMatch { .. }));
        let has_origin_ref =
            nodes.iter().any(|n| matches!(n, QueryNode::OriginRef(_)));
        assert!(has_column_match, "should contain ColumnMatch");
        assert!(has_origin_ref, "should contain OriginRef");
    }

    #[test]
    fn definition_tag_expands_to_annotated_typed_tag() {
        use crate::query::lens_schema::Lens;
        let lens = Lens::base_standard();
        for (stype, fun) in [
            (SType::Type, TypeFn.query()),
            (SType::TypedTag, TypedTagFn.query()),
        ] {
            let label = Label::other(Bitical::String("foo".to_string()));
            let tag_type = TagType::from(stype);
            let tag = TypedTag::retag(stype, &label);
            let expanded = fun.expand(&tag_type, &label, &tag, &lens).unwrap();

            let QueryNode::TypedTag(tt) = expanded else {
                panic!("{stype:?}: expected TypedTag, got {expanded:?}")
            };
            assert_eq!(tt.tag_type(), tag_type);
            assert!(
                !tt.is_default_node(),
                "{stype:?}: expand must stamp the stage"
            );
        }
    }

    // --- Query::capture ---

    fn item_with(entries: Vec<TypedTag>) -> Item {
        let mut tags = crate::types::Tags::new();
        for t in entries {
            tags.push(t, Origin::User);
        }
        Item {
            id: crate::types::ItemId::Stored(1),
            item_kind: ItemKind::File,
            representative: vec![].into(),
            rank: 0,
            intrinsic: crate::types::Intrinsic::default(),
            tags,
            item_count: None,
        }
    }

    fn mtime_item(local: chrono::DateTime<chrono::Local>) -> Item {
        item_with(vec![TypedTag::new(SType::Mtime, local.timestamp())])
    }

    fn local_at(
        y: i32,
        m: u32,
        d: u32,
        h: u32,
    ) -> chrono::DateTime<chrono::Local> {
        chrono::Local.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    fn capture_of(
        fun: &dyn Query,
        stype: SType,
        pattern: &str,
        item: &Item,
    ) -> Vec<Vec<String>> {
        fun.capture(&TagType::from(stype), pattern, item)
    }

    #[test]
    fn slot_star_binds_that_slot_only() {
        let item = mtime_item(local_at(2026, 8, 3, 12));
        assert_eq!(
            capture_of(MtimeFn.query(), SType::Mtime, "2026-*", &item),
            vec![vec!["08".to_string()]]
        );
    }

    #[test]
    fn leading_slot_star_binds_year() {
        let item = mtime_item(local_at(2026, 8, 3, 12));
        assert_eq!(
            capture_of(MtimeFn.query(), SType::Mtime, "*-08-03", &item),
            vec![vec!["2026".to_string()]]
        );
    }

    #[test]
    fn two_slot_stars_bind_left_to_right() {
        let item = mtime_item(local_at(2026, 8, 3, 12));
        assert_eq!(
            capture_of(MtimeFn.query(), SType::Mtime, "*-*-03", &item),
            vec![vec!["2026".to_string(), "08".to_string()]]
        );
    }

    #[test]
    fn implicit_free_slots_bind_nothing() {
        let item = mtime_item(local_at(2026, 8, 3, 12));
        // `2026-*` writes only year and month; day is unwritten, so not a hole.
        assert_eq!(
            capture_of(MtimeFn.query(), SType::Mtime, "2026-*", &item)[0].len(),
            1
        );
    }

    #[test]
    fn year_pads_to_four_others_pad_to_two() {
        let item = mtime_item(local_at(2026, 8, 3, 4));
        assert_eq!(
            capture_of(MtimeFn.query(), SType::Mtime, "*-*-*T*", &item),
            vec![vec![
                "2026".to_string(),
                "08".to_string(),
                "03".to_string(),
                "04".to_string(),
            ]]
        );
    }

    #[test]
    fn slot_capture_uses_local_calendar() {
        use chrono::Datelike as _;
        let local = local_at(2026, 8, 3, 0);
        let item = mtime_item(local);
        let day = capture_of(MtimeFn.query(), SType::Mtime, "2026-08-*", &item);
        assert_eq!(day, vec![vec![format!("{:02}", local.day())]]);
    }

    #[test]
    fn slot_glob_with_a_mismatching_literal_captures_nothing() {
        let item = mtime_item(local_at(2026, 8, 3, 12));
        for pattern in ["2025-*", "*-09-03", "2026-08-*T13"] {
            assert!(
                capture_of(MtimeFn.query(), SType::Mtime, pattern, &item)
                    .is_empty(),
                "{pattern}"
            );
        }
    }

    #[test]
    fn pattern_that_is_not_a_slot_glob_captures_nothing() {
        let item = mtime_item(local_at(2026, 8, 3, 12));
        for pattern in ["x*", "2026-0*", "*-*-*-*", "1?????????"] {
            assert!(
                capture_of(MtimeFn.query(), SType::Mtime, pattern, &item)
                    .is_empty(),
                "{pattern}"
            );
        }
    }

    #[test]
    fn mtime_full_match_star_falls_back_to_default() {
        let local = local_at(2026, 8, 3, 12);
        let item = mtime_item(local);
        assert_eq!(
            capture_of(MtimeFn.query(), SType::Mtime, "*", &item),
            vec![vec![local.timestamp().to_string()]]
        );
    }

    #[test]
    fn name_fn_binds_from_representative() {
        let mut item = item_with(vec![]);
        item.representative =
            vec![TypedTag::new(SType::Name, "proj_alpha")].into();
        assert_eq!(
            capture_of(NameFn.query(), SType::Name, "proj_*", &item),
            vec![vec!["alpha".to_string()]]
        );
    }

    #[test]
    fn type_fn_binds_from_representative() {
        let mut item = item_with(vec![]);
        item.representative =
            vec![TypedTag::new(SType::Type, "extension")].into();
        assert_eq!(
            capture_of(TypeFn.query(), SType::Type, "ext*", &item),
            vec![vec!["ension".to_string()]]
        );
    }

    #[test]
    fn tag_fn_binds_from_representative() {
        let mut item = item_with(vec![]);
        item.representative =
            vec![TypedTag::new(SType::TypedTag, "proj_alpha")].into();
        assert_eq!(
            capture_of(TypedTagFn.query(), SType::TypedTag, "proj_*", &item),
            vec![vec!["alpha".to_string()]]
        );
    }

    #[test]
    fn rank_fn_binds_from_item_rank() {
        let mut item = item_with(vec![]);
        item.rank = 120;
        assert_eq!(
            capture_of(RankFn.query(), SType::Rank, "1*", &item),
            vec![vec!["20".to_string()]]
        );
    }

    #[test]
    fn label_fn_binds_string_and_uuid_labels() {
        let uuid = uuid::Uuid::nil();
        let item = item_with(vec![
            TypedTag::new("project", "alpha"),
            TypedTag::new("file_id", uuid),
        ]);
        assert_eq!(
            capture_of(LabelFn.query(), SType::Label, "*", &item),
            vec![vec!["alpha".to_string()], vec![uuid.to_string()]]
        );
    }

    #[test]
    fn label_fn_skips_non_str_column_labels() {
        let item = item_with(vec![
            TypedTag::new(SType::Size, 1024i64),
            TypedTag::new(SType::IsDir, false),
            TypedTag::new("project", "alpha"),
        ]);
        assert_eq!(
            capture_of(LabelFn.query(), SType::Label, "*", &item),
            vec![vec!["alpha".to_string()]]
        );
    }

    #[test]
    fn multi_valued_tag_yields_one_set_per_entry() {
        let item = item_with(vec![
            TypedTag::new("project", "proj_alpha"),
            TypedTag::new("project", "proj_beta"),
        ]);
        assert_eq!(
            default_capture(&TagType::from("project"), "proj_*", &item),
            vec![vec!["alpha".to_string()], vec!["beta".to_string()]]
        );
    }

    #[test]
    fn string_type_uses_default_capture() {
        let item =
            item_with(vec![TypedTag::new(SType::Filename, "proj_alpha.txt")]);
        let tagtype = TagType::from(SType::Filename);
        assert_eq!(
            FilenameFn.query().capture(&tagtype, "proj_*.txt", &item),
            default_capture(&tagtype, "proj_*.txt", &item)
        );
    }

    #[test]
    fn every_impl_returns_one_binding_per_metachar() {
        let local = local_at(2026, 8, 3, 12);
        let mut item = item_with(vec![
            TypedTag::new(SType::Mtime, local.timestamp()),
            TypedTag::new("project", "proj_alpha"),
        ]);
        item.representative = vec![
            TypedTag::new(SType::Name, "proj_alpha"),
            TypedTag::new(SType::Type, "extension"),
            TypedTag::new(SType::TypedTag, "proj_alpha"),
        ]
        .into();
        item.rank = 120;

        let cases: [(&dyn Query, SType, &str); 6] = [
            (NameFn.query(), SType::Name, "proj_*"),
            (TypeFn.query(), SType::Type, "ext*"),
            (TypedTagFn.query(), SType::TypedTag, "proj_?lpha"),
            (RankFn.query(), SType::Rank, "1*"),
            (LabelFn.query(), SType::Label, "proj_*"),
            (MtimeFn.query(), SType::Mtime, "*-*-03"),
        ];
        for (fun, stype, pattern) in cases {
            let metachars = crate::edit::glob_capture::lex(pattern)
                .iter()
                .filter(|a| a.is_metachar())
                .count();
            let bindings = capture_of(fun, stype, pattern, &item);
            assert!(!bindings.is_empty(), "{stype:?} pattern={pattern:?}");
            for binding in bindings {
                assert_eq!(
                    binding.len(),
                    metachars,
                    "{stype:?} pattern={pattern:?} binding={binding:?}"
                );
            }
        }
    }

    // --- RemovedFile*Fn ---

    #[test]
    fn removed_file_types_are_registered_as_query_only() {
        let reg = TagRegistry::with_standard();

        for name in [
            "removed_file",
            "removed_file_at",
            "removed_file_path",
            "removed_file_size",
            "removed_file_mtime",
            "removed_file_is_dir",
        ] {
            let f = reg.get(name).expect("must be registered");
            assert!(f.index().is_none(), "{name} must not add a column");
        }
        assert_eq!(
            reg.get("removed_file_is_dir")
                .unwrap()
                .query()
                .logical_type(),
            LogicalType::Boolean
        );
        assert_eq!(
            reg.get("removed_file_size").unwrap().query().logical_type(),
            LogicalType::Integer
        );
    }

    #[test]
    fn test_relocate_path_components() {
        use crate::types::SType;
        let reg = TagRegistry::with_standard();

        assert_eq!(
            reg.get("path").unwrap().edit().unwrap().path_components(),
            SType::path_components()
        );
        assert_eq!(
            reg.get("filename")
                .unwrap()
                .edit()
                .unwrap()
                .path_components(),
            &[SType::Stem, SType::Extension]
        );
        assert_eq!(
            reg.get("parentdir")
                .unwrap()
                .edit()
                .unwrap()
                .path_components(),
            &[SType::Parentdir]
        );
        assert_eq!(
            reg.get("stem").unwrap().edit().unwrap().path_components(),
            &[SType::Stem]
        );
        assert_eq!(
            reg.get("extension")
                .unwrap()
                .edit()
                .unwrap()
                .path_components(),
            &[SType::Extension]
        );
        assert_eq!(
            reg.get("name").unwrap().edit().unwrap().path_components(),
            &[]
        );
    }

    #[test]
    fn test_can_untag_strategy() {
        let reg = TagRegistry::with_standard();

        assert!(reg.get("path").unwrap().edit().unwrap().can_untag());
        assert!(!reg.get("filename").unwrap().edit().unwrap().can_untag());
        assert!(!reg.get("stem").unwrap().edit().unwrap().can_untag());
        assert!(!reg.get("extension").unwrap().edit().unwrap().can_untag());
        assert!(!reg.get("parentdir").unwrap().edit().unwrap().can_untag());
        assert!(!reg.get("mtime").unwrap().edit().unwrap().can_untag());
        assert!(reg.get("name").unwrap().edit().unwrap().can_untag());
        assert!(reg.get("item_id").unwrap().edit().unwrap().can_untag());
    }

    #[test]
    fn test_mtime_file_attr() {
        let reg = TagRegistry::with_standard();
        let mtime_fn = reg.get("mtime").unwrap();
        let edit = mtime_fn.edit().unwrap();

        let label = Label::from("2020-01-01");
        let attr = edit.file_attr(&label).unwrap();
        assert!(matches!(attr, FileAttr::Mtime(_)));

        let bad_label = Label::from("2020-*-01");
        assert!(edit.file_attr(&bad_label).is_err());
    }

    #[test]
    fn test_type_registry_insert_and_get() {
        let mut reg = TypeRegistry::default();
        assert!(reg.is_empty());
        assert_eq!(reg.len(), 0);

        let cfg = TypeConfig {
            display_unit: Some("si".to_string()),
            strategy: Some(EditStrategy::Replace),
            bitical_type: Some(crate::types::BiticalType::Integer),
            is_explicit: true,
        };
        reg.insert(crate::types::TagType::from("quota"), cfg.clone());

        assert!(!reg.is_empty());
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get(&crate::types::TagType::from("quota")), Some(&cfg));
        assert_eq!(reg.get(&crate::types::TagType::from("other")), None);
    }

    #[test]
    fn test_tag_registry_type_configs_empty_default() {
        let reg = TagRegistry::with_standard();
        assert_eq!(
            reg.type_config(&crate::types::TagType::from("quota")),
            None
        );
    }

    #[test]
    fn test_size_display_si_uses_decimal_divisor() {
        let si = DisplayFormat::new("si", "KB / MB");
        let binary = DisplayFormat::new("binary", "KiB / MiB");
        assert_eq!(SizeFn.show(&Bitical::Integer(999), si.clone()), "999B");
        assert_eq!(SizeFn.show(&Bitical::Integer(1000), si.clone()), "1.00KB");
        assert_eq!(SizeFn.show(&Bitical::Integer(2000), si), "2.00KB");
        assert_eq!(SizeFn.show(&Bitical::Integer(2000), binary), "1.95KiB");
    }

    #[test]
    fn test_itemfile_fn_is_registered_remove_only_and_string() {
        let reg = TagRegistry::with_standard();
        let f = reg.get("itemfile").expect("itemfile must be registered");
        assert!(f.index().is_none());
        assert_eq!(f.default_rank(), crate::rank::SystemRank::ITEMFILE);
        assert_eq!(f.query().logical_type(), LogicalType::String);
        let edit = f.edit().expect("itemfile must have Edit");
        assert_eq!(edit.strategy(), EditStrategy::RemoveOnly);
        assert!(edit.can_untag());
    }

    #[test]
    fn test_item_id_fn_validate_parses_local_and_numeric_ids() {
        let reg = TagRegistry::with_standard();
        let edit = reg.get("item_id").unwrap().edit().unwrap();
        let expected = Origin::File.block_lo();
        assert_eq!(
            edit.validate("File(0)", false).unwrap().value(),
            Bitical::Integer(expected)
        );
        assert_eq!(
            edit.validate(&expected.to_string(), false).unwrap().value(),
            Bitical::Integer(expected)
        );
        assert!(edit.validate("not_an_id", false).is_err());
    }

    #[test]
    fn test_path_and_parentdir_validate_numeric_like_strings() {
        let reg = TagRegistry::with_standard();
        let path_lbl = reg
            .get("path")
            .unwrap()
            .edit()
            .unwrap()
            .validate("123", false)
            .unwrap();
        assert_eq!(path_lbl.value(), Bitical::String("123".to_string()));
        let pd_lbl = reg
            .get("parentdir")
            .unwrap()
            .edit()
            .unwrap()
            .validate("456", false)
            .unwrap();
        assert_eq!(pd_lbl.value(), Bitical::String("456".to_string()));
    }

    #[test]
    fn test_process_file_itemfile_skips_location_columns() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sample.txt");
        std::fs::write(&p, "abc").unwrap();

        let reg = TagRegistry::with_standard();
        let cols = reg.get_all_columns();
        let vals = reg.process_file_itemfile(&p).unwrap();
        assert_eq!(cols.len(), vals.len());
        for (col, val) in cols.iter().zip(vals.iter()) {
            match col.target_table {
                TargetTable::Locations | TargetTable::TagsByLocation => {
                    assert!(val.is_none(), "{} must be None", col.name);
                }
                TargetTable::FileReferences => {
                    assert!(val.is_some(), "{} must be Some", col.name);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod suggestion_tests {
    use super::*;

    #[test]
    fn test_size_fn_format_suggestions() {
        let suggestions = SizeFn.format_suggestions();
        assert_eq!(
            suggestions,
            vec!["10.0MB", "10.0GB", "10.0KB", "10.0TB", "10.0PB", "1B"]
        );
    }

    #[test]
    fn test_mtime_fn_format_suggestions() {
        let suggestions = MtimeFn.format_suggestions();
        let now_str = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(suggestions.first(), Some(&now_str));
        assert!(suggestions.contains(&"today".to_string()));
        assert!(!suggestions.iter().any(|s| s.ends_with(' ')));
    }
}
