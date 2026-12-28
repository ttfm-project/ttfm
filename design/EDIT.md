# TTFM Tag Edit Design Specification

Tag Edit は、検索クエリにマッチしたアイテム群に対して、タグの付与・削除・リネーム、
ファイルの移動/リネーム (仮想 mv) を**単一の編集モデル**で扱う機構である。
「ファイルの管理操作はすべてタグの編集である」という TTFM の中心思想を体現する

## 1. コマンド体系

- **`ttfm tag <SearchQuery> <EditQuery>`**: マッチしたアイテムに編集を適用する (付与 / mv)。
- **`ttfm tag <SearchQuery>`** 結果を加工せずそのまま登録する (検索結果の Stored 化 / 結果を Itemfile として残す。§5.7)。
- **`ttfm untag <SearchQuery> <TagQuery>`**: マッチしたアイテムからタグを削除する。
  - `TagQuery` には projection も指定できる (`project:` = その type のタグ全てを除去する **type 指定の Delete**。
  ラベル値の解決は不要)。 
  - `untag <Q> item_id:` は各 item の `item_id` ラベル除去 = **item 削除**を表す (§5.1。`file_id` を持つ場合は実ファイルも削除、§7)。
- **`ttfm untag <SearchQuery> <TagQuery> <TagCondition>`**: `TagQuery` にマッチしたエントリのうち、
  - エントリ自身のタグ (`tagged_at`、タグ自身の `rank` 等) が `TagCondition` を満たすものだけを削除する。
  - 例: `untag '*:*' 'project:X' 'tagged_at:>T'` → `project:X` エントリのうち `tagged_at > T` のものだけ除去。
- **`ttfm replace <OLD> <NEW>`**: `OLD` (SearchQuery) にマッチするアイテムのReplace対象を `NEW` へ付け替える。`tag` + 条件付き `untag` の糖衣 (第6章)。
- **`ttfm decal <From> <TQ> <To>`**: `From` のアイテムが持つ`TQ`(TypeQuery)で指定したタグ群を `To` のアイテムへ転写する (第9章)。

**`SearchQuery` が編集対象アイテムを解決**し、**`EditQuery` が適用するラベル (新しい値) を解決**する。

### 1.1 対象アイテムの解決
- `<SearchQuery>` の解決は検索系の `search()` を再利用する。
  ttfm tagは、クエリ → 結果アイテムの `item_id` リスト → 編集の一括適用、という流れ。
- tag/untagを行えないタグはスキップ

### 1.2 EditQuery
`EditQuery` では、評価結果のラベル群が各対象アイテムへ適用される。以下の機能を持つ
- **リテラル `key:value`**: 単一ラベルの付与(もっとも単純な指定)。
- **複数ラベル**: Basic タグの複数 add (例: `project:A status:done`)。
- **定義型は不可**: `type:/label:/tag:` は EditQuery に記載できず、指定するとエラー。
- **キャプチャ参照 `{n}`**: SearchQuery 内のワイルドカードでキャプチャしたアイテム毎の部分文字列を参照する (第8章)。
- **ディスパッチ**: EditQuery に記載されたタグの type に設定された `EditStrategy` で実際の操作が決まる (第2章)。

### 1.3 確認プロンプト(tag / untag / replace / decal 共通)
- マッチ件数に加え、**編集操作の総数 (対象アイテム数 × EditQuery 解決ラベル数)** を表示し、ユーザーに確認を求める。
  - `-y` / `--yes` グローバルフラグでバイパス可能 (スクリプト・パイプ用途)。
  - `itemfile_type`が変換される場合の変換件数も表示される

### 1.4 新規アイテム作成(new::)(tag / decal 共通)
- tagの`SearchQuery`及びdecalの`To`では`new::`を記載する事で新規アイテムを作成できる。
- `new::`と記載した場合、新規アイテム(`item`)を作成し、新規Itemに対するタグ付与、転写が行われる。
  - `path`/`itemfile`を転写しようとすると、`path`/`itemfile`は転写されず、代わりに`filelink`が作成される。
    - `filelink`はitemidを保持する`filelink:<item_id>`の形式のタグで、単一アイテムに複数登録可能(Append戦略)
  - `new{n}::`と記載するとキャプチャ参照を行い、参照した種類数だけ新規アイテムが作成される。(decalのみ)
  - `name`が不定の場合、`_new_ttfm_item`という`name`が付与される。
  - `new::<path>`と記載すると、`<path>`に新規アイテムが作成される。
    - `<path>`内でキャプチャ参照を行える。
  - 作成時、`itemdata:` を付与すると`itemfile`となる。
- `new:::`と記載すると、`path`/`itemfile`を、新規Itemの`itemfile`として複製出来る。
  - `name`が不定の場合はファイル名が`_new_ttfm_item`の`itemfile`が作成される。
  - `new{n}:::`の場合、キャプチャ参照の種類数分の`itemfile`付きの新規アイテムが作成される。(decalのみ)
  - 複数のfileを単一のitemに付与しようとする操作はエラーとなる。
  - `new:::<path>`と記載すると、`<path>`に新規アイテムが作成される。
    - `new:::<path>`の`<path>`内でキャプチャ参照を行える。(`new{n}:::<path>`は記載不可)
      - 例: `ttfm decal path:/from/*.txt *: new:::/to/{1}.txt` (dir `/from`にある全ての.txtをdir `/to`にコピー)
  - `itemfile_type`が継承される (decalのみ)

## 2. 編集ディスパッチ

`EditQuery` が返す各ラベルについて、**その type の `TagFunction` が宣言する `EditStrategy` が操作を決定する**。
ディスパッチは `TagRegistry::get(type)` への一本道とする

- その type が registry に登録され**編集可能**なら、宣言された戦略
  (Append / Replace / RemoveOnly / Relocate / SetFileAttr) で実行する。
- ユーザー定義型（または型定義カスタム設定を持つ型）の場合、型定義に `strategy:replace` または `strategy:append` が付与されていれば、その戦略が優先適用される。
- 登録されているが**編集不可**なら **Forbidden** (即エラー)。**Forbidden は untag (`untag`/`TagQuery`)
  にも適用される** — `edit()` が `None` の type は付与も削除もできない。判定は「`edit()` が
  `Some` か否か」の一本の規則で行う (戦略の値そのものは untag 側では見ない)。
- **編集可能**だが削除出来ないtypeも存在する。
- 未登録のユーザー定義型なら、デフォルトで **Append** (重複可で追記)。

### 2.1 型定義と Tag Cast (物理型変更)
- 型定義アイテムに対し `bitical_type:<type>` を付与することで、型の物理格納型（`integer`, `double`, `boolean`, `string`, `uuid`）を指定できる。
- 型が定義されている場合、タグ付け時に値の型が自動検証され、不一致時は親切なエラー（`type '<type>' is <expected>, cannot assign <actual>`）が返される。
- 既存の型定義の `bitical_type` を変更する操作（tag cast）では、既存データがすべて新フォーマットに適合するか事前検証され、確認プロンプトに `Converting N item(s)...` の概要が表示された後、単一パスで安全にカラム移行される。単一コマンドでの複数型 cast は禁止される。

`type` / `tag` の定義アイテムをSearchQueryに記載すると、`type:` / `tag:` の定義アイテムにタグを付与できる
(例: `ttfm tag tag:"project:A" rank:100` -> `tag:"project:A"`を登録し、tagに対し`rank:100`を付与)。
EditQuery には `type:/label:/tag:` は記載できない (§1.2)。

## 3. Edit コンポーネント

`TagFunction` は従来の Index / Query / Display に加え、**第4のコンポーネント `Edit`** を束ねる。

```rust
pub trait TagFunction {
    // ... index() / query() / display() ...
    fn edit(&self) -> Option<&dyn Edit> { None } // デフォルト: 編集不可 (Forbidden)
}

pub trait Edit: Send + Sync {
    /// 編集戦略の宣言。実際の実行 (FS rename / カラム更新 / 再 index 等) はホストが担う。
    fn strategy(&self) -> EditStrategy;
    fn path_components(&self) -> &'static [SType] { &[] }
    fn file_attr(&self, _label: &Label) -> Result<FileAttr> {
        bail!("this tag type has no file attribute to set")
    }
    /// 新しい値の検証・正規化 (省略可)。
    fn validate(&self, new: &Label) -> Result<Label> { Ok(new.clone()) }
    /// Volatile item 登録時に item から注入するラベルを導出する (ModifyInjection 戦略のみ。省略可)。
    /// `item_kind`/`definition`/`query` のように関数固有の導出ロジックを持つ (§5.7)。
    fn inject(&self, _item: &Item) -> Option<Label> { None }
}

pub enum EditStrategy {
    // --- プラグイン作者が選択可能 (WIT に公開) ---
    Append,      // 重複可で追記 (一般ユーザータグ相当)
    Replace,     // 単一値・置換。
    RemoveOnly,  // 付与不可・削除可。Tag 方向は常にエラー、Untag 方向のみ許可
                 // (item_id → item 削除 §5.1 のための例外的な戦略)

    // --- ホスト内部専用 (組み込み TagFunction のみ) ---
    Relocate,        // path/filename/parentdir/extension/stem → FS rename + 再 index
    SetFileAttr,     // mtime → 実ファイルの OS ネイティブ属性 (タイムスタンプ等) を設定
    ModifyInjection, // item_kind/definition/query → ユーザーは EditQuery に書けないが、modify が
                     // Volatile item 登録時に inject() で内部注入する
}
```

### 3.1 設計方針
- **自己実装**: `Edit` は `Index` / `Query` / `Display` と同じく各 `TagFunction` が自分で実装し、
  `edit()` は `Some(self)` を返す。`strategy()` で戦略を宣言し、`ModifyInjection` の関数は
  `inject()` に関数固有の導出ロジックを持つ (`item_kind`/`definition`/`query`)。共有のゼロサイズ構造体は用いない。
- **宣言的な実行委譲**: `Edit` は「どの戦略か」を宣言し、物理的な実行 (FS rename / カラム更新 /
  再 index 等) はホストが担う。`inject()` だけは Volatile 登録ラベルを導出する純粋ロジックを持つ。
- **デフォルトは編集不可**: `edit()` を実装しない (`None` を返す) タグは編集できない。
  これにより組み込み・プラグインが意図せず編集される事故を防ぐ。
- `Forbidden` は `edit() == None` で表現する (列挙子としては持たない)。
  よって `type` / `tag` のための専用戦略は存在しない。

### 3.2 プラグイン向けの戦略公開
- プラグインが選択できる戦略は **`Append` / `Replace` / `RemoveOnly` / Forbidden (未実装)** の4つ。
- WIT の `edit` インターフェースは `enum edit-strategy { append, replace, remove-only }` とする
  (`Relocate` / `SetFileAttr` / `ModifyInjection` などのホスト内部戦略はプラグインに公開しない)。
- Wasm プラグインは `target!(edit)` で edit インターフェースを有効化し、
  `strategy()` で `append` / `replace` / `remove-only` を返すだけで opt-in できる。
  `edit()` を実装しないプラグインタグは他の組み込み型同様 Forbidden になる
  (デフォルト編集不可、§3.1)。

### 3.3 組み込みタグの戦略割当
| タグ | 戦略 |
|---|---|
| `path` | `Relocate` |
| `filename` / `parentdir` / `extension` / `stem` | `Relocate` (書き換え専用) |
| `mtime` | `SetFileAttr` (Windows/Unix 両対応) |
| `rank` | `Replace` |
| `name` | `Replace` |
| `itemdata` | `Replace` (`itemfile` 本文の上書き・クリア。§7) |
| `itemfile_type` | `Replace` (書き換え専用。`text` ↔ `gztext` 変換。§7) |
| `item_kind` / `definition` / `query` | `ModifyInjection` (ユーザー不可。Volatile 登録時に `inject()` で内部注入) |
| `itemfile` | `RemoveOnly` (§7) |
| `item_id` | `RemoveOnly` (§5.1, §7) |
| `size` / `hash` / `file_id` / `origin` / `is_dir` | Forbidden |
| `directory:` 等の Composite (複合タグ) | Forbidden |
| `type` / `tag` (定義アイテムの編集) | EditQuery の型に従う (リネーム/再分類は §6 の合成) |

## 4. 編集パイプライン (`edit`)

タグ編集は `edit` をエントリポイントとし、パース・検索・キャプチャ束縛・計画・確認・適用を束ねる
一連のパイプラインで処理される。対象アイテムの解決には `search` を再利用し (§1.1)、
最終的な永続化は `write` (第5章)、実ファイル操作は `fs_operate` (第7章) が担う。
パイプラインは物理 parquet を直接操作せず、oneview と Lens の抽象レイヤー上で動作する (第5章)。

```rust
pub enum WriteAction {
    Add    { item: ItemId, tags: Vec<TagOp> },  // この item に tags を追記 (格納先は Lens が解決)
    Delete { item: ItemId, tags: Tags },        // この item から tags を除去
}
// Add 内の各タグは由来の strategy を保持する。confirm はこれを見て
// 同一 item・同一 type に Replace が複数来た競合 (§8.2) を検出・解決する。
pub enum TagOp {
    Append(Label),   // 重複可で追記
    Replace(Label),  // 単値。同一 type が複数あれば confirm が1つに畳む
}

pub enum QueryType { Tag, Untag }  // EditQuery (Tag) / TagQuery (Untag) の二方向
```

編集は **`edit` → `parse` → `search_and_apply_captures` → `plan` → confirm → (`fs_operate` + `write`)** の流れで処理される。
- `parse` は EditQuery / TagQuery のテキストを構造化する。解釈はここで完結し、以降の工程は再パースしない。
- `search_and_apply_captures` は検索と `{n}` の束縛を行い、item ごとの EditQuery を返す (§8)。
- `plan` は strategy で fs/db に分割し、`modify` を per-item で呼んで全 WriteAction を構築する。
- `modify` は EditQuery から Add/Delete を組み立てる純関数 (§5.3)。**現値の参照には依存しない** (Replace も旧値不要、後述)。
- confirm は全件を把握して表示し、Replace の競合を解決する (§8.2)。
- `fs_operate` は実ファイル操作とインデクサー通知、`write` は Lens 経由の DB 永続化を担う。
`modify` は `TagCondition` を持たず常に純関数。`<TagCondition>` が指定された場合は
`plan` が `Store` を使って対象エントリの `tagged_at` 等を取得・評価し、`modify` の呼び方を制御する。
- `TypedTag` 指定 (`project:X`) の場合: 条件を満たすエントリがなければ `modify` を呼ばない（スキップ）。
- `Projection` 指定 (`project:`) の場合: 条件を満たす具体ラベルを取得し、per-entry で `modify` を呼ぶ。
`WriteAction` の生成はあくまで `modify` の責務。

### SearchQuery 
- 基本的にはSearchと共通
- untagの場合、クエリの全体がProjection（Nest を含む）や集約ならエラー

### EditQuery / TagQuery の構文とパース
EditQuery (`QueryType::Tag`) と TagQuery (`QueryType::Untag`) のテキストは、共通の制限付き TTQL サブセットを使う。

- `|` とスペース区切りは**同義**（「列挙された全要素を処理する」和集合）。`project:A status:done` と `project:A | status:done` は同じ意味。
- EditQuery (Tag 方向) 許可: `TypedTag`、`|`・スペース
- TagQuery (Untag 方向) 許可: `TypedTag`、`Projection`、`|`・スペース
- TagCondition 許可: ラベル比較式 (`tagged_at:>T`、`rank:>5` 等。エントリのメタ属性のみ)
- 禁止 (エラー): `&`、Nest、集約、算術演算、`type:/label:/tag:` (EditQuery §1.2)。ラベル比較は TagQuery/EditQuery に書けず TagCondition として分離する

### 4.1 modify — EditStrategy を WriteAction へ展開
`EditStrategy` は実行ロジックではなく、ユーザーの編集意図を `Vec<WriteAction>` へ**展開する規則**である。
`modify` がこの展開を担う純関数で、`write` は戦略を知らず出来上がった action 列を実行するだけ。
削除も独立したエンジンではなく単に `WriteAction::Delete` である。

`modify` は `Relocate` / `SetFileAttr` を受け取った場合はエラーにする (`plan` がこれらを `fs_operate` 側に振り分けた後に呼ぶ前提のため、受け取ること自体が `plan` の実装バグを示す)。

#### 条件付き Delete の in-memory 評価
`tag_condition` が指定された場合、`modify` は `TagQuery` にマッチしたエントリを `tag_condition` で
in-memory フィルタして Delete 対象を絞る。`TagCondition` はエントリ自身のタグ
(`tagged_at`、タグ自身の `rank` 等) に対するラベル比較式のみ許可する。
この評価器は `edit/` モジュール内に新規実装する（SQL 生成前提の `query::` 層のロジックは再利用しない）。

| QueryType | 戦略 | WriteAction への展開 |
|---|---|---|
| `Tag` | `Append` | `[Add{item, tags:[Append(tag)]}]` |
| `Tag` | `Replace` | `[Delete{item, tags:[type:]}, Add{item, tags:[Replace(type:new)]}]` (単一値化。Delete は **type 指定**で対象を指し、旧 label を知る必要はない。`Add` の `Replace` マーカーで confirm が多値競合を検出する) |
| `Tag` | `RemoveOnly` | エラー (付与不可。Untag 方向のみ許可) |
| `*` | Forbidden (`edit() == None`) | エラー |
| `*` | `Relocate` / `SetFileAttr` | エラー (`plan` の契約違反) |
| `Untag` | `*` | `[Delete{item, tags:[Tag(label)]}]` (具体指定) または `[Delete{item, tags:[Type(tag_type)]}]` (Projection 指定)。条件付きは in-memory フィルタ後に具体 Delete を生成 |

## 5. 永続化エンジン (`write`)

`write` は DBに対する永続化エンジンで、`search` と同じ階層 (free function) に置く。
FileSystemに対する操作は`write`ではなく、`fs_operate`が行う。
両者は物理 parquet を直接操作せず、**oneview と Lens が成す抽象レイヤー**を介して動作する。
oneview は物理テーブル群を統合した論理ビュー、Lens は論理タグと物理スキーマを相互に対応づける
写像であり、両者が物理配置 (`user_tags` / `item_references` 等の区別) を隠蔽する。
`search` が `Item` を読み出すのに対し、`write` は編集を表す **`WriteAction` の列**を受け取り、
Lens を通じて適用する。

### 5.1 WriteAction を入力とする
- `WriteAction` は **`{item: ItemId, tags: Tags}`** という最小の指示単位である。`search` の戻り値
  `Item` が持つ表示用情報 (`representative` / `intrinsic` / `rank` 等) は `write` に渡らない——
  `Item` から WriteAction への翻訳 (どのタグを足し/消すか) は `modify` の責務であり、
  `write` が受け取るのは確定済みの (item, tags) だけである。
- **`Add { item, tags }`** — item に `tags` を追記する。
  - 対象 `item` が Volatile (DB に無い) の場合は**item 作成**を兼ねる。
  - 定義や `item` の作成も `Add { item: Volatile, tags: [item_kind:tag, definition:"...", ...] }`のタグ列で表す
    - `item_kind` / `definition` は Lens が `item_references` / `definitions` へ振り分ける
- **`Delete { item, tags }`** — item から `tags` を除去する。
  - `item_id` は item の identity タグなので`Delete { tags: [item_id:] }` は
    タグ1本の除去ではなく **item 行ごと削除** (全タグ cascade) を意味する。
  - コマンドとしては`untag <Q> item_id:` でDeleteが発生する。 (untag の projection も tag 同様ラベルへ展開して Delete するため、
    マッチ各 item の `item_id` ラベルが対象)。
  - `write` は `Delete` のタグ型で分岐する (`item_id` なら行削除、それ以外はタグ削除)。
- `write` は渡された action 列を受け取り最適化を行うが、順番通りに適用した状態になるよう最適化する。
- `write`の内部でDBの検索等は行わない。

### 5.2 Lens による抽象化 (双方向)
- read / write は同一の StorageMapping を共有し、**read 方向は oneview への射影、write 方向は
  基底テーブルへの解決**として使う (定義は STORE.md §5)。`oneview` は読み取り専用の派生 VIEW で
  書き込めないため、`write` は Lens で各 `WriteAction` のラベルを基底テーブル/カラムへ解決して
  直接書き、完了後に `OneView::recreate` で作り直す。
- この抽象化により、action は格納先の物理差を意識しない。

### 5.3 守備範囲 (境界)
`write` の作用は **DB に限定**される。

- 対象 item の解決 (action 列の構築) は呼び出し側の責務。
- 以下は`fs_operate` (§7) の担当。
  - fs 操作 (`Relocate` / `SetFileAttr`)
  - `item_id`, `itemfile` 削除に伴う実ファイル削除
  - `itemdata` による `itemfile` の書き込み・削除
  - `itemfile_type` による形式変換
- `write` 自身は `search` / `index` / `fs::rename` を呼ばない。

これにより `write` はテスト容易な単位に保たれる。

### 5.4 抽象と SQL 最適化の分離
- 編集は **TTFM が扱いやすい抽象 (`WriteAction` の `Add` / `Delete`)** で表現することを優先し、
  SQL の都合に合わせて抽象を歪めない。
- その抽象を物理 SQL へ落とす段階で最適化する。これは `search` が論理クエリを最適化された
  SQL へ変換するのと同じ方針。たとえば同一 item の同一行を指す `Delete(旧) + Add(新)` の
  action 対は、SQL 構成側で in-place `UPDATE` へ融合してよい (parquet の書き直しを 1 回に抑える)。
- したがって `Delete` + `Add` という論理表現を採っても効率は損なわれない。効率上の懸念は
  抽象ではなく **SQL 構成側の最適化**で吸収する。

### 5.6 ItemId 採番
Stored / Volatile の定義は ITEM.md §3 を参照。

- `write` が新しいアイテム行を追加するか否かは Stored / Volatile で分岐する (Stored は既存 `item_id` を再利用、
  Volatile は新規追加)。アイテムを追加する局面では item_id の採番が行われ、採番は `write` が所有する。
- **定義アイテムは lazy に登録する**: 通常のタグ付与 (`status:done` を付ける等) では type / tag の
  定義アイテムを eager に登録しない。これらは tag 行から導出可能な Volatile として projection に現れる。
  **Volatile な定義が `Add` の対象になったとき** (例: `ttfm tag tag:"project:ttfm" rank:100` で
  定義へ rank を付与) に限り、write が採番して登録する。付与されるタグ自身が登録の契機となる。
  (`label` 単独は登録対象としない。ITEM.md §2 参照。)

### 5.7 SearchQuery 結果の登録
`ttfm tag <SearchQuery>` を **EditQuery 無し**で実行すると、結果をそのまま登録する。
確認プロンプトには「N 件を登録」と明示する。既に Stored の結果は no-op。

結果の種類で登録のされ方が分かれる:
- **定義 (tag / type) の登録 (A)**: 
  対応する定義アイテムを登録する (`item_kind` + `definition` で冪等。既存なら重複しない)。
  - `size:<1 & tag:` のように指定できる
  - `q()` (Eval) で参照したい定義の Stored 化などに使う。
- **Projection / Nest / 計算値を `itemfile` として残す (B)** (`label:` も含む):
   その時点の**結果全体を1つの `itemfile`** (`itemfile_type:gztext`, `.txt.gz`) として保存する。
   - 本文 (`itemdata`) には結果の文字列表現を入れ、EditQuery 指定時は同時にタグも付与する。
   - **由来の保持**: 元クエリを `query:"<SearchQuery>"` タグとして注入する (`ModifyInjection`)。
     - 例: `query:"project: &: sum(size:)"`
   - 固有 identity を持たないため、再実行のたび**毎回新規**に作られる (重複可)。

## 6. タグの付け替え (`ttfm replace`)

特定の TypedTag を別の TypedTag へ付け替える操作は、専用の cascade 機構を持たず、**キャプチャ付き `tag` +
条件付き `untag` の糖衣**として実現する。コマンド名 `replace` は「本来 Append なタグにも Replace 的な付け替えを
行う」意を表す (Forbidden は付け替え対象にならない)。

`ttfm replace <OLD> <NEW>` の **`OLD`** は編集対象を絞る検索式
  - トップレベルで使えるのは`&` / `-` / `TypedTag` / `()`  のみ
      - トップレベルは「それ以上外側にタグが無いレベル」であり、`()`の外側にタグが無い場合もトップレベルとなる
  - トップレベルにあるタグのうち、最後のタグをReplace対象とする。(`-` の右辺含む)
  - トップレベルより下となる`()`内は通常のTTQLに従うが、StoredItemを返さない場合はエラー

### 6.1 展開
Replace対象(Target)と`NEW`の組み合わせによって、以下の通り展開・判定する。

#### 戦略ごとの展開

| Targetの戦略 | NEWの戦略 | Target/NEWのTypeの同異 | 展開 | 補足 |
|---|---|---|---|---|
| `Append` / `Replace` | `Append` | 問わず | `tag <OLD> <NEW>` -> `untag <NEW> <Replace対象>` |  |
| `Replace` / `Relocate` / `SetFileAttr` | 全て | 同じ | `tag <OLD> <NEW>` | Labelの更新 |
| `Append` / `Replace` | `Replace` / `Relocate` / `SetFileAttr` | 違う | `tag <OLD> <NEW>` -> `untag <NEW> <Replace対象>` |  |
| `Relocate` / `SetFileAttr` | 全て | 違う | エラー | 削除不可（`path` の特例は下記） |
| `RemoveOnly` / `ModifyInjection` / Forbidden | 全て | 問わず | エラー | 編集不可 |
| 全て | `RemoveOnly` / `ModifyInjection` / Forbidden | 問わず | エラー | 編集不可 |

#### 組み込み`Type`の制約

| TargetのType | NEWのType | Target/NEWのTypeの同異 | 判定 | 補足 |
|---|---|---|---|---|
| `path` | `path` | 同じ | 可 | 移動 |
| `path` | `name` / User / Plugin | 違う | 可 | 置換が発生する場合、Itemfile への移動を伴う |
| `path` | (`name` / User / Plugin)以外 | 違う | エラー | 変換不可 |
| パス成分 / `mtime` | パス成分 / `mtime` | 同じ | 可 | Labelの更新 |
| パス成分 / `mtime` | 全て | 違う | エラー | 削除不可 |
| `name` / `rank` | `name` / `rank` | 同じ | 可 | Labelの更新 |
| `name` / `rank` | 全て | 違う | エラー | 変換不可 |
| ItemFileDetail | ItemFileDetail | 同じ | 可 | 内容更新 / 形式変換 |
| ItemFileDetail | 全て | 違う | エラー | 変換不可 |
| 全て | ItemFileDetail | 違う | エラー | 変換不可 |

- パス成分: `filename` / `parentdir` / `extension` / `stem`
- ItemFileDetail: `itemdata` / `itemfile_type`

- 各操作は通常のディスパッチに乗り、`WriteAction` の `Add` / `Delete` に帰着する (§5.3)。
- `NEW` がReplace対象と同じ型の単一値なら、一時的にでもReplace対象タグはuntagされてはいけない。(編集可能だが削除不可のTagもあるため)
- **1 論理操作**: 内部で 2 ステップでも確認プロンプトは 1 回 (`OLD → NEW` と対象数を表示)、可能なら 1 トランザクションで
  原子的に適用する。`untag` ステップの対象は step1 で `NEW` が付いたアイテム集合 (item_id) をそのまま使うため、
  `<NEW>` を再クエリせず精密に「step1 の対象から `OLD`のReplace対象を除去」できる (キャプチャ参照の曖昧さも回避)。

### 6.2 例
- `ttfm replace project:A status:A` (project:A → status:A。Append なので tag + untag)
- `ttfm replace 'item_id:123 & project:A' project:B` (item#123 の project:A だけを project:B に。スコープ付き)
- `ttfm replace 'project:*' 'proj:{1}'` (type を project → proj に一括。各 project:X → proj:X、§8.2 で複数ラベルも展開)
- `ttfm replace extension:txt extension:md` (.txt → .md。Relocate でファイルリネーム + 再 index)
- `ttfm replace rank:5 rank:10` / `ttfm replace name:foo name:bar` (Replace)
- `ttfm replace extension:txt project:A` (extensionをprojectに変更しようとしても、extensionは削除不可のためエラーとなる)

### 6.3 system / プラグイン由来タグ
- **typed tag (label) の付け替えは可**: `extension:txt → extension:md` のように、型の `EditStrategy` (Relocate 等)
  を通じて実行される (単一値なので untag なし)。
- **type 名自体のリネームは不可**: `extension` → `ext` のような型名変更は、`ext:` という型が存在せず EditQuery
  として表現不能。コードで固定された型名は変えられない。

### 6.4 定義アイテムは据え置き
旧タグ `project:A` の定義アイテムが登録済み (Stored) でも削除せず、付与済みのメタ (rank / name 等) も
新タグへ自動移動しない。新タグの定義は付与に伴い、必要なら lazy に登録される (§5.6)。

## 7. ファイルシステム操作 (`fs_operate`)

`fs_operate` は実ファイルを変更する操作を実行し、結果を DB へ反映する (§4)。
`fs_operate`の対象となる操作は以下の通り
  - `Relocate` / `SetFileAttr`
  - 実ファイル削除
  - `itemdata` / `itemfile_type` 

`Relocate` では `path` / `filename` / `parentdir` / `extension` / `stem` が1つのフルパスの射影であり、
いずれか1成分を編集すると新しいフルパスを導出し、実ファイルを移動/リネームする。
`path`を削除した場合は、ファイルを`itemfile`に移動し、上記のフルパスの射影のタグは削除される。

### 7.1 Relocate の実行フロー (2フェーズ)
1. **計画フェーズ**: マッチした全アイテムの新ターゲットパスを算出し、以下を**厳格に事前検証**する。
   - 移動先への書き込み権限。
   - 移動先のFSの判定: 同一ファイルシステムなら `fs::rename`に分岐する。
      - 別ファイルシステム (cross-device) ならcopy+delete 経路に分岐する (DB 反映は §7.5)。
          - ターゲットデバイスの空き容量も検証する。
          - cross-device 判定・空き容量・書き込み権限の検査は OS 依存のため、プラットフォーム抽象した
            「移動可能性チェック」に集約する (Unix: `st_dev` / `statvfs`、Windows: volume serial / `GetDiskFreeSpaceExW`)。
          - cross-device 判定は移動元と移動先 (存在する最も近い祖先ディレクトリ、シンボリックリンク解決後) のデバイス ID 比較で行い、
            パス文字列では判定しない。空き容量は厳密保証でなく fail-fast の見積りで、残留失敗は実行フェーズが拾う。
   - ターゲット同士の重複・既存ファイルとの衝突
   - ターゲットの親ディレクトリの存在 (不在時は「ディレクトリを作成しますか？」と確認し、
     yes で `mkdir -p` してから実行。単純な yes/no のため -y では自動作成する。§7.4)
   - 複数 location (ハードリンク) の有無
   - 外部での置き換え有無: 移動元実体の `(inode, btime)` と DB 記録を比較し、不一致があれば確認プロンプトに注意書きを添える。
2. **実行フェーズ**: 検証済みのターゲットに対して移動を実行する (同一 fs は `fs::rename`、
   cross-device は copy → 検証 → 旧削除)。事前検証を通過している前提のため、実行中の失敗は例外的事象として扱う。
   **失敗時はその時点で中断しエラーを表示する。既に完了した移動はロールバックしない**
   (原理的に困難なため、計画フェーズの厳格な事前検証で失敗確率を抑えることで担保する)。

### 7.2 衝突解決 (対話)
ターゲットパスに既存ファイルがある場合や、複数アイテムが同一ターゲットパスに衝突する場合 (例: 多数のファイルを同名へ)、
エクスプローラ風に**衝突ファイルごと**に以下を選択させる。
- スキップ / 連番サフィックス付与 / 上書き / キャンセル / スキップ (以降全て) / 連番サフィックス付与 (以降全て) / 上書き (以降全て)
  - 上書きは既存ファイルとの衝突でのみ選べる
    - 上書きされたファイルの実体は削除し、Item とユーザータグは `removed_files` へ移して保持する
    - `decal`の場合、上書きされた側の Item とユーザータグを維持し、選択したタグを転写する(ファイルの内容はコピーされる) (§9.3)

### 7.3 複数 location (ハードリンク) の扱い
1アイテムが複数の実パスを持つ場合、**パスごと**に以下を選択させる。
- スキップ / 移動する / キャンセル (および「以降全て」)

### 7.4 非対話モード (`-y`)
- プロンプトを出せないため、既定では**衝突・複数 location (ハードリンク)・中身ありディレクトリへの `untag item_id:` を検出した時点で
  error 中断**し、何も適用しない (いずれも人の選択を要するため)。ハードリンクで中断する場合、
  エラーメッセージに**当該アイテムの全実パスを列挙**する。
- 対話で決めるはずの解決は、**関心ごとのポリシーフラグ**で事前宣言すれば -y でも一括適用できる
  (対話の「以降全て」を CLI で先出しするのと同義):
  - `--on-conflict <abort|skip|serial|overwrite|first>` — ターゲット衝突時 (§7.2) および Replace 多値競合時 (§8.2)。
    - `abort` 中断 (既定)
    - `skip` 衝突アイテムを飛ばし残りを処理
    - `serial` 連番サフィックス付与 (実ファイル衝突専用、Replace 競合は abort)
    - `overwrite` 既存ファイルを上書き (実ファイル衝突専用、Replace 競合は abort)
    - `first` 先頭候補を自動採用 (Replace 多値競合専用、実ファイル衝突は安全側既定の abort)。
  - `--on-hardlink <abort|skip|all>` — 複数 location 時 (§7.3)。`abort`=中断 (既定) /
    `skip`=ハードリンクのアイテムを飛ばす / `all`=全リンクを移動。
- フラグを与えない -y は従来どおり安全側 (abort) のまま。
- 例外: **親ディレクトリ不在および未登録ドライブでの TTFM Villa 新規作成は -y でも中断せず自動作成・実行する** (`skip/serial` や
  `which link?` のような多択でなく単純な yes/no の確認であるため。§7.1, §7.6)。

### 7.5 DB への反映
DB への反映方法は、編集が**実ファイルを変更するか / DB のみを書き換えるか**で分かれる。

- **実ファイルを変更する戦略 (`Relocate` / `SetFileAttr` / `itemdata` / `itemfile_type`)**。
  - `Relocate` (同一 fs): 通常は `fs::rename` で `(file_id, btime)` が不変のため**完了後に即時再インデックス**で `locations`を再生成する。
    - 外部で置き換え保存されていた実体（Itemfile 復帰を含む）は、移動完了後に `file_references` の `(file_id, btime)`を直接更新（rebind）してから再インデックスする。
    - 複数 location を持つ場合や、`is_dir` 不一致・他エントリとの重複がある場合は rebind しない。
  - `Relocate` (cross-device): copy+delete で `(file_id, btime)` が変わるため、移動完了後に `item_id` を変えず `file_references` の `(file_id, btime)`を新実体へ直接更新（rebind）してから再インデックスする。
  - `SetFileAttr` (mtime): 変更した mtime は `file_references` のスキャン値であり DB 側が古くなる。完了後に再 index が Mtime 変化を検出して `file_references` を更新する。
  - 同一 fs の通常 `Relocate` と `SetFileAttr` は既存のインデックス機構で整合を取り、cross-device 移動や外部置き換え済み実体の `Relocate` に限り、実際に移動できた分の  `file_references` 行を直接更新する。
  - `itemdata` / `itemfile_type`: 実体差し替え後に `file_references` を rebind し、再インデックスする。
  - `user_tags` の `itemfile_type` 同期は再インデックス直前に `write` で行う (`itemfile_type` 判定へ反映するため)。

- **DB のみを書き換える戦略 (`Append` / `Replace`) → 再インデックス不要**(※`itemdata`/`itemfile_type`を除く)
  各`Append/Replace`を `WriteAction` (`Add` / `Delete`) 列へ展開し、
  `write` 関数(第5章) が Lens 経由でDBに適用する。
  タグの付け替え (`ttfm replace`, 第6章) も`Add/Delete`の合成なので、
  個々のコマンドが上記に帰着する。書き換え後`OneView::recreate` を行う。
- 更新後は、未インデックスのディレクトリへファイルを移動した場合、そのディレクトリ配下もIndexing対称に含める

### 7.6 ItemFile
- ** `itemfile` への収容 (`untag path:<path>`)**:
  - `untag path:<path>`でファイルが`itemfile`に移動する。
  - ハードリンクの一部 `path:<path>` 削除は `unlink` のみで移動しない。
  - `path`の最後の1本または全削除時は、`$item_id/<filename>` として TTFM Home または同一ドライブの CurrentVilla 配下の `itemfile/`へ移動する。
    - 未登録ドライブの場合は警告・確認の上でドライブ直下への作成を試し、権限不可なら警告付きで移動元の親ディレクトリに作成して `ttfm.toml` へ追記する。
  - 確認プロンプトで「実体は削除されず TTFM 管理下に残る」旨を警告・案内する。
  - シンボリックリンクを含む全削除はリンクを `unlink` し実体を移動する。ディレクトリへの `untag path` はエラーとする。
  - 元の `filename` をそのまま収容ファイル名 `<filename>` として保持し、ユーザー定義の `name` は自動付与しない（複数ハードリンクで異なる `filename` がある場合は確認プロンプトで `<filename>` を選択する）。
  - 複数パスを束ねて余剰リンクを `unlink` する前に、各非シンボリックリンクが同一 `(inode, btime)` か確認し、外部置き換えで別実体化していればエラー中断する。
- **ファイル化 (`tag path:<path>`)**:
  - `Itemfile` 収容済みアイテムへ `path:<path>` を付与すると、`itemfile`から通常ファイルへ復帰する
    - `itemfile/$item_id/<filename>` から`<path>`へ移動
    - `$item_id/` ディレクトリは削除
    - `mtime:`の変更も実体があるため可
    - `<path>`の保存先のデバイスが`itemfile`の保存されているVillaと異なる場合はクロスデバイスで移動する(コピー&削除)
      - その際`confirm`で確認が発生
    - ユーザー定義の `name` が未設定の場合は、復帰先パスの新しい `filename` が `name` となる。
  - `<path>`の末尾が`.gz`の場合は圧縮する(`gz`圧縮されていない場合)
  - `<path>`の末尾が`.gz`でないなら解凍する(`gztext`の場合)
  - 復帰時、`user_tags` の `itemfile_type` は削除する。
  - `origin:file`となる
  - 不在 Villa のアイテム(デバイスが外されている場合など)はエラー
- ** 削除 (`untag itemfile:` / `untag item_id:`)**:
  - `untag itemfile:`: `$item_id/<filename>` の実ファイル本体のみを警告の上で削除して空の `$item_id/` ディレクトリも取り除き、Item とユーザータグは `removed_files` へ移して保持する（不在 Villa のアイテムはエラー）。
    - 移行時、`user_tags` の `itemfile_type` は削除する。
  - `untag item_id:`: `file_id` を持つ Item は全ハードリンク・Itemfile を含め実ファイルごと警告の上で削除する
    - 不在 Villa のアイテム(デバイスが外されている場合など)はエラー
    - 対象パスで外部すり替え（`(inode,btime)` 不一致）を検知した場合は確認プロンプトに注意書きを添える。
    - 中身のあるディレクトリは確認プロンプトで以下の3択とし、未インデックスファイルが混在する場合および非対話時はエラー中断とする。
      - ディレクトリごと削除
      - 配下のインデックス済みファイルを再帰的にItemfile へ移行し空ディレクトリを削除
      - キャンセル


### 7.7 `itemdata` / `itemfile_type` の操作
  - **`itemdata:` の書き込み (`ttfm tag <SearchQuery> itemdata:<text>`)**:
    - 対象は `itemfile` と `item_kind:item`
    - `itemfile` は本文を全文上書きする
    - 既定では `itemfile_type:gztext` としてgzip圧縮して保存する
    - サイズ上限あり(TTFM.md §5.2.6)
    - `item_kind:item` は `itemfile` を新規作成し、`item_id` を `File` へ振り直す。
    - `itemdata:` だけを記載した場合、エディタでの編集となる
      - `itemfile_type:binary`はエラー
  - **`itemdata:` のクリア (`untag itemdata:`)**:
    - ファイルの本文を空にする
      - `text`, `binary`は空文字=0バイトになる
      - `binary`は空になり、`text`となる
      - `gztext` は空文字の gzip に書き換える（`gztext` は維持）。
    - 値指定 `untag itemdata:<値>` は本文一致時のみ空にする。
  - **`itemfile_type:` の形式変換 (`tag itemfile_type:<text|gztext|binary>`)**:
    - `text` ↔ `gztext` 間は圧縮・展開を行う
      - `gztext` にするとファイル名の末尾に `.gz` が付く。`text`にすると`.gz`を削除
    - `gztext` → `text` 変換時は `user_tags` の `itemfile_type` を削除する。
    - `itemdata:` と同時指定した場合は、指定形式で 1 回の書き込みにまとめる。
    - `text` ↔ `binary` 変換不可
    - `gztext` ↔ `binary` 変換不可
  - **アトミック上書き**:
    - 同一ドライブの `itemfile/` 直下に一時ファイルを作り、スロット内へ `rename` する。

  - バイナリ書き込み `itemdata::`, `itemdata:::`
    - `itemdata::`
      - `itemdata::`と記載し、何も記載しなかった場合はエディタでのバイナリ編集となる
      - `itemdata::base64(<str>)` でbase64の文字列として`<str>`が解釈され、バイナリが`itemfile`として保存される
      - `itemdata::hex(<str>)` では、16進数の文字列として`<str>`が解釈され、バイナリが`itemfile`として保存される
    - `itemdata:::` 
      - `itemdata:::<path>`でpathのファイルを`itemfile`として格納する
      - `path`のファイル名は保持される。
        - `gztext`になる場合は、末尾に`.gz`が無ければ付ける
      - ディレクトリが指定された場合はエラー。
      - `itemdata:::`でパスを指定しない場合は標準入力から取得
        - その場合は`-y`が必須
        - 対話モードではエラー
  - `itemdata`を差し替えると、`itemfile_type`も追従する
  - エディタでの編集は、対象が複数の場合はエラー
  

## 8. キャプチャと参照

SearchQuery 側のパターンでキャプチャした部分文字列を、EditQuery 側で参照し、
**アイテムごとに動的な値**を構築する機能。一括リネーム等で強力に機能する。

### 8.1 構文
- **キャプチャ**: Glob `*` / `?` / `[]` を**暗黙の位置キャプチャ**として扱う。
  捕捉されるのは **Glob メタ文字が実際にマッチした部分文字列のみ** (ラベル全体ではない)。
  例: `project:tt*` が `ttfm` にマッチした場合、`*` が捕まえるのは `fm` (接頭辞 `tt` は含まない)。
- **参照**: EditQuery 側で `{1}` / `{2}` … と記述する
  (`\1` 形式はシェルでの扱いが煩雑なため波括弧を採用)。
- **参照位置**: `{n}` は type 位置にも書ける (`{1}:{2}` で型ごと動的生成可)。
- **番号付け**: SearchQuery 全体を左から走査した通し番号とする。
- **クオート内でも有効**: SearchQuery と同様、クォート内では Glob は有効なためキャプチャされる。
- リテラルな `{1}` を書きたい場合エスケープする (`\{1}`)。
- **キャプチャされなければ追加しない**: 参照 `{n}` がそのアイテムで束縛されない場合は、そのタグを追加しない。
   (per-item で実行中断しない)。`ttfm.toml` の設定で「束縛なしをエラーにする」
  厳格モードへ切り替え可能としてもよい。
- **nが`*`の総数よりも多い場合** エラーにする。 
- **最短マッチ**: Query側の*は貪欲マッチではなく、最短マッチとする。

### 8.2 実行モデル
- キャプチャの展開は `search_and_apply_captures` が担う (§4)。各アイテムのタグ値を SearchQuery の
  glob パターンに当て、`{n}` を具体値で置換した EditQuery を per-item で返す。`modify` は
  `{n}` を含まない具体的な EditQuery のみ受け取り、キャプチャを知らない。
- **1アイテムが同 type の該当ラベルを複数持つ場合** (SearchQuery の glob が item ごとに複数マッチ): 
  マッチごとにEditQueryを展開し、列挙後、重複を削除し`(Item, Option<EditQuery>)` を生成する。
  Item毎に展開先 strategy で扱いが分かれる:
  - `Append`: 異なる label は複数行として共存 (完全一致は §5.1 の冪等性で吸収)。
  - `Replace`: 同一 item・同一 type に複数の `Replace(tag)` が積まれ、`confirm` が1候補に解決する。
- 静的な多重リテラル (`name:a name:b`) は曖昧なので **`edit` 入口で事前エラー**とする。

### 8.3 例
- `ttfm tag filename:*_draft.txt filename:{1}.txt` (各ファイルの `_draft` を剥がしてリネーム)
- `ttfm tag filename:proj_* project:{1}` (ファイル名の一部を project タグとして付与)
- `ttfm tag filename:"*=* {1}:{2}"` (`key=value` 名を型付きタグへパース。`author=tanaka` → `author:tanaka`)

## 9. タグの転写 (`ttfm decal`)

`ttfm decal <From> <TypeQuery> <To>`: `From` のアイテムが持つ指定`<TypeQuery>`のタグを `To` のアイテムへ転写する。
`From`, `To`はアイテムを返すクエリである必要がある
EditQuery は Projection (動的ラベル展開) を含められないため (§1.2)、アイテム間のタグコピーは
本コマンドが担う。内部的にはコマンド層が search(From) でタグ群を取得し、`modify` → `write` (第4章) の
通常経路で `To` へ Add する (検索はコマンド層で行い、`modify` は純関数のまま)。

### 9.1 TypeQuery

`TypeQuery`はFromで選択したアイテムのタグからtypeを選択するための構文。
`-`で差集合、`|`でOR, `()`でgroup化できる

* 例
  * `ttfm decal path:/a/b.txt '*:' path:/x/y.txt` 
  * `ttfm decal path:/a/b.txt '*: - path:' new::`
  * `ttfm decal project:A '*: - (path: | itemfile:)' new::`
  * `ttfm decal item_id:123 'project: - project:A' item_id:456`

### 9.2 対象の解決
- `To` に `{n}` が**有る**場合: `From` は複数可。各 From アイテムのマッチから `{n}` を束縛し、
  **アイテムごとに To テンプレートを展開**して転写先を解決する (per-item ペアリング。第8章と同一モデル)。
- `Replace`のタグが一意に定まらない場合、競合とし、§8.2ないし--on-conflictの規則に従って解決する

### 9.3 転写対象
- 各タグは type の `EditStrategy` でディスパッチされる (第2章)。原則、Append / Replace 型のみ転写し、
  `Relocate` / `SetFileAttr` / Forbidden 型 (filename / extension 等の構造系) は**スキップ**する
  (スキップした型は確認プロンプトに表示する)。
- `itemdata` / `itemfile_type` は `Replace` だが転写不可とする(`new:::` での `itemfile_type` 継承は §1.4)。
- `name` はワイルドカード指定 (`*:` 等) では転写せず、`TypeQuery` にリテラル `name:` を明示した場合のみ転写する。
  - 明示時はファイル名由来の `name` (`origin:file`) も対象とする
    - ただし、仮名である `_new_ttfm_item` は除外する。
  - ワイルドカード指定で除外された場合、確認プロンプトのスキップ表示には含めない。
- 確認プロンプトは tag と同様、対象アイテム数 × 転写タグ数を表示する (§1.1)。
- `path`/`itemfile`は、既存のアイテムへ転写すると`filelink`(§1.4)になる。

### 9.4 例
- `ttfm decal item_id:123 *: fileB` (file#123 の全タグを fileB へ複写)
- `ttfm decal path:/doc/image.png path: path:/doc/script.py` (script.pyのitemに/doc/image.pngの`filelink`を作成する ) 
- `ttfm decal path:/doc/*.png path: path:/doc/main.md` (main.mdに*.pngの全アイテムの各ファイルの`filelink`を作成する) 
- `ttfm decal path:/doc/* path: new::/doc/index.md` (`/doc/*`の全ファイルの`filelink`を新規ファイル`/doc/index.md`のアイテムに作成する) 
- `ttfm decal path:/doc/*.png *: new:::/projA/doc/{1}.png` (`/doc/*.png`が`/projA/doc/`にタグごとコピーされ、新規アイテムとなる) 
- `ttfm decal tag:"project:A" *: tag:"status:A"` (`project:A` の定義型を `status:A` 定義へ複写)
- `ttfm decal 'tag:"project:*"' *: 'tag:"status:{1}"'` (project:A の定義型は status:A 定義へ、
  project:B のは status:B へ、それぞれ対応相手に転写)
