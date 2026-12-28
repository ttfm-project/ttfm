# TTFM (Typed Tag File Manager) System Design Specification

## 1. プロジェクト概要
TTFMは、**Typed Tag（型付きタグ）** を用いてファイルを管理・検索するためのファイルマネージャである。
ファイルシステムから抽出されたメタデータおよびユーザー定義のメタデータを統一的なタグ形式で扱い、高速かつ柔軟な検索を提供する。
そのため、従来のディレクトリ階層構造に依存せず、ファイルを扱うことができる。
さらに、ファイルの実体（Reference）を識別・追跡することで、場所の移動や属性の変化を管理するシステムとして設計されている。

## 2. コア・コンセプト

### 2.1 Typed Tag
全てのファイル属性は `Type:Label` 形式の「タグ(TypedTag)」として扱われる。

例: `filename:readme.md`, `extension:markdown`

タグにはその由来(**Origin**)により、2つに分かれる。
- **System**: システムによってファイルから自動的に抽出されるタグ（拡張子、サイズ、更新日時など）。
- **User**: ユーザーが手動で定義・付与するタグ。

### 2.2 参照ベース設計 (Item/Reference-Based)
システムが管理する全ての参照は **Item（アイテム）** と定義し、
永続的なアイテムは、一意のIDを持つ。
すべてのItemにはTypedTagを付与する事が可能である。
これにより、ファイルだけでなく、TypedTagやDBに格納したデータ自体に対してTypedTagを付与する事も可能。

### 2.3 Itemの詳細な設計
詳細なItemの設計については `ITEM.md` を参照。

## 3. 非ディレクトリ指向
ファイルシステム上の「パス」は単なる属性の一つとして扱われ、ユーザーは「どのフォルダにあるか」ではなく「どのようなタグを持っているか」に基づいてファイルを管理する。

## 4. アーキテクチャ

### 4.1 ストレージ戦略 (Unified Parquet)
データの保存形式は **DuckDB** エンジンを用いた **ZSTD圧縮 Parquet ファイル** に完全に統一する。
- 高い圧縮率と、ファイルをメモリに全ロードせずにクエリ可能なパフォーマンスを両立する。

### 4.2 データベース・スキーマ (File & Item Store)
実体と属性を分離し、移動検知や柔軟な拡張を可能にするため、以下の構成を採用する。
書き込みは DuckDB を介して Parquet ファイルに対して行われる。
これらのテーブルは TTFM Home ディレクトリ内の `db/` に格納される。

#### 1. File Store (System / Large Data)
ファイルの実体とパス、およびスキャンにより自動抽出されたタグを管理する。
これらのテーブルは `ttfm index` 実行時に更新・洗い替えされる。

テーブル定義・スキーマについては `STORE.md` を参照

### 4.3 プラグイン・コンポーネント設計 (TagFunction パターン)
新しいタグ機能を追加していくための拡張基盤として、`TagFunction` を中心とした構成を採用する。
これにより、インデックス・検索・表示の各機能を TypedTag の型 (Type) 単位で一元管理し、プラグインによる追加・上書きを可能にする。

#### A. `TagFunction`
特定の TypedTag に関する**定義の統合単位**。タグ名と優先度を保持し、以下の3つの機能コンポーネントを任意に束ねる（いずれも省略可能で、必要なものだけ実装する）。
- **Index**: インデックス時にファイルから Label を抽出する。抽出方法・Label の型・格納先テーブルを定義する。
- **Query**: 検索時のクエリ展開（Volatile Tag の具体化等）と Label の正規化ロジック、および各タグの論理型・論理的な格納役割を提供する。これらは論理スキーマ (LogicalSchema) を構成し、Logical Resolver による論理解決に用いられる。
- **Display**: Label の表示フォーマット変換を担う。省略時は生の値がそのまま表示される。

#### B. `TagRegistry`
個別の `TagFunction` を一括管理するハブ。
- 標準タグ群（インデックス機能を持つもの・クエリ専用のもの）をまとめて登録する。
- インデックス作成時は Index を持つ関数に抽出を委譲し、検索時はクエリに対応する関数の Query に展開・SQL変換を委譲する。
- Wasm プラグインも `TagFunction` を実装するアダプタとして本レジストリに登録され、組み込みのタグ機能と同一に扱われる（詳細は `PLUGIN.md`）。

### 4.4 永続化とアトミック性 (IndexStore)
インデックス（Parquetファイル）の更新において、データの整合性と堅牢性を確保するため、`IndexStore` は以下の設計指針に基づくアトミックな書き込みを提供する。

#### A. アトミック書き込みロジック (`save_parquet`)
DuckDB の `COPY` コマンドを使用して Parquet を書き出す際、対象のパスへ直接書き込むことは避ける。
1.  まず、対象ファイル名に `.tmp` を付与した一時ファイルへ書き出しを行う。
2.  書き出しが正常に完了したことを確認した後、`std::fs::rename` を用いて一時ファイルを本来のパスへ移動（置換）する。
これにより、書き込み中のプロセス異常終了やディスク容量不足が発生しても、既存のインデックスが破損することを防ぐ。

#### B. 構造化された永続化インターフェース (`write_parquet`)
特定のテーブル全体を Parquet として保存する場合、生SQLの `COPY` 文を直接呼び出すのではなく、`write_parquet` メソッドを使用する。
- `write_parquet` は Sea-query を用いて `SELECT * FROM [table]` というクエリを内部で構築し、`save_parquet` へ渡す。
- これにより、上位のビジネスロジックは DuckDB 固有の `COPY` 構文や一時ファイルの管理を意識することなく、安全にデータを永続化できる。

## 5. プロセス設計

### 5.1 インデックス作成 (`ttfm index`)
既存のインデックスデータと現在のファイルシステムの状態を比較し、差分のみを効率的に更新する。
大規模なファイルシステム（100万件以上）に対応するためメタデータを利用したスキャン最適化を行う。

#### A. 処理フロー

1.  **Scan Phase (並列メタデータ収集)**:
    - **高速並列トラバース**: `ignore` クレートを用いて、マルチスレッドでディレクトリ階層を走査する。
    - **メタデータ取得**: 各ファイルについて、ファイルシステムから最新のメタデータ（`file_id`, `btime`, `size`, `mtime`, `is_dir`
    等）を取得する。
      - シンボリックリンクはリンク先のメタデータを参照し、リンク先が不在の場合はスキップする。
    - **変更検知**: パス・Mtime・Size・`file_id`・`btime` から `scan_hash` を算出し、変更されたファイルを検知する。
    - **一時保存**: 変更されたファイルを`current_scan.parquet`に、変更されていないファイルを `current_ids.parquet` に書き出す。
    - **管理ディレクトリの除外**: 通常走査では `$TTFM_HOME/itemfile/` および `$ttfm_villa` 配下を走査対象から除外する。
    - **Itemfile 専用走査**: `$TTFM_HOME/itemfile/` および `ttfm.toml` に登録された TTFM Villa のうち現在アクセス可能なCurrentVillaの `itemfile/` を専用経路で走査し、ディレクトリ名 `$item_id` から元の `item_id` を維持して配下の通常ファイル (`$item_id/<filename>`) 1件を取り込む（アンマウント等で不在の Villa はスキップし、想定外の複数ファイルやシンボリックリンクがあるスロットは警告の上でスキップする）。

2.  **Diff Phase (Auditing)**:
    - **Rediscover**: `removed_files` のうち `(inode, btime)`（`btime` 取得不可時は `basename_scan_hash`）が一致する実体を`file_references` へ戻す。
    - **DiffAuditor** を用いて、`current_scan.parquet` と既存データを比較する。
      - 既存 Item との紐付けは `(file_id, btime)`一致を優先する。
      - 一致しない場合は、走査範囲内で失われた Item に限り、`(inode, btime)`の一致で引き継ぐ。
        - 一致しない場合も同パス上の置き換え保存であれば元の Item を引き継ぐ。
      - 同パス上の置き換え保存であれば元の Item を引き継ぐ。
      - 以下の通り分類を行う
        - **To Process**: 新規、または内容/Mtime/Size/ファイル名が変化したファイル。
        - **DirChanged**: `(file_id, btime)` が不変で、パスのみが変化したファイル（ディレクトリ移動のみ）。
        - **Deleted**: 走査範囲内で失われ、引き継ぎも行われなかったファイル。

3.  **Triage Phase (Selection & Assembly)**:
    - **ItemTriager** を実行し、抽出されたメタデータを各テーブルへ振り分ける。
    - **Extraction**: **To Process** に対しては全 `TagFunction` の Index を実行してメタデータを抽出する。**DirChanged** に対してはパス依存（`TargetTable::TagsByLocation`）の `TagFunction` のみを実行し、`base_tags` の再抽出をスキップする。
    - **Triage**: 抽出された「生の値」を、ItemID の付与と共に、性質に応じて適切なバケツ（Entities/Locations/BaseTags/TagsByLocation）へ選別（トリアージ）する。
    - **Itemfile の扱い**: 
      - `locations`・`tags_by_location`・`stem` は生成しない。
      - 以下の対象を更新
        - `file_references` 
        - `base_tags`
          - `<filename>` 由来の `name`, `itemfile`, `itemfile_type`, プラグインタグ
      - `itemfile_type` は`itemfile`の対象ファイルを UTF-8 検証し、`binary` / `text` に分類。
        - `user_tags` に`itemfile_type` がある間は `base_tags` 側へ`itemfile_type`を書かない。

4.  **Merge Phase (Integration)**:
    - 既存データ、新規抽出データ、および更新された場所情報をDuckDB上で統合し、最終的な `removed_files`, `file_references`, `locations`, `base_tags`, `tags_by_location` 等のParquetファイルを更新・保存する。
    - 完了時、誤判定となる可能性があるものの件数を報告する(同パス置き換えで引き継いだ件数等)

### 5.2 検索システム (`ttfm search`)

本システムの中核となる検索・集約エンジンは、`Parse` `Logical Resolver`（論理解決）、`Lens`（物理解決）、`Fetcher`（実行）の3層パイプライン構造を採用し、ユーザーの論理クエリを効率的に物理データへと変換・実行する。

#### 5.2.1 検索パイプラインとコンポーネント

検索処理は以下のフェーズ順に実行される。

1.  **Parsing Phase**:
    -   入力された TTQL クエリをパーサが解析し、抽象構文木 (AST) を構築する。
    -   TTQL (Typed Tag Query Language) の仕様については `QUERY.md` を参照。

2.  **Logical Resolution Phase (論理解決)**:
    -   **Logical Resolver** が AST を走査し、意味的な展開を行う。
    -   **機能**:
        -   **Volatile Tag の具体化**: 物理ストレージを持たないタグをクエリ時に物理的なタグ条件へ変換 (例: `directory:` → `is_dir:true`)。
        -   **日付範囲の展開**: 相対日付等を範囲条件へ展開 (例: `mtime:today` → `mtime >= Start AND mtime <= End`)。
        -   **型チェック**: 演算の論理的な妥当性検証。

3.  **DataBase Resolution Phase (DB解決)**:
    -   **Lens** が論理ノードをデータソース（OneView / Tags / Itemfile）へマッピングする。
    -   **機能**:
        -   **所在の解決**: タグが「行データ (Type/Label)」か「列データ (Metadata)」か「Itemfile (`itemdata`等)」かを判別する。
        -   **抽象化**: ストレージ構造の違い（`label_str`, `label_int` 等のデータ型カラムや、`item_kind`, `rank` 等の特殊カラム）を隠蔽し、統一的なアクセスを提供する。

4.  **Fetching Phase (データ取得)**:
    -   **Fetcher** が Lens の解決結果に基づきデータを取得する。
    -   **機能**:
        - **動的 SQL 構築**: Lens の解決結果に基づき、最適な SELECT 文や集約クエリを生成する。
        - **取得**: クエリを実行し、アイテムとタグを構造体SearchResultに格納する。
		- **種類**: cacheの際はフィルタリングのみ行う専用のFecherを使用する

5.  **Result Caching Phase**:
    -   ページングが必要な場合、結果セットをキャッシュする（後述）。

#### 5.2.2 検索インターフェイスと戦略

1.  **検索関数 `search(options)`**
    -   **引数 (`SearchOptions`)**:
        -   `query`: 検索クエリ文字列。
        -   `n`: 取得数。`None`（または0）は全取得。
        -   `offset`: 開始位置。`None`時はキャッシュから自動計算。
        -   `cid`: Cache ID。続きを取得する場合に指定。
        -   `order`: 並び順のリスト。空の場合は既定の並びになる
        -   `seed`: ランダムな並びの seed の指定。`default`、`rand`、数値のいずれか
    -   **戻り値 (`SearchResponse`)**:
        -   `results`: 結果リスト。
        -   `cid`: 生成された Cache ID。
        -   `has_more`: 続きが存在するか。
        -   `total_count`: 総件数。
        -   `progress`: キャッシュ生成進捗。
        -   `seed`: ランダムな並びに使った seed。並び順に `random` を含み、それが結果に効いた場合だけ持つ。

2.  **Strategic Fetch (n+1 Strategy)**
    -   内部的に `n + 1` 件を要求し、取得できた場合のみ `has_more = true` と判定する。
    -   `has_more` が true の場合、非同期でバックグラウンド・キャッシュ生成を開始する。

#### 5.2.3 結果キャッシュ (Result Cache)
検索結果の高速な再利用と、大規模な結果セットのページングを担う。

- **フォーマット**: Parquet 形式。KV Metadata にクエリ情報等を保持。
- **ライフサイクル**:
    -   **生成**: `has_more = true` 時に非同期生成。(itemdata: を含むクエリは対象外)
    -   **無効化**: インデックス更新時に全削除。
    -   **削除**: 容量制限 (LRU) による自動削除。

#### 5.2.4 検索における `name` の扱い
- 2.3に記載の通り、クエリ `name:foo` は、任意の名称にマッチする。
- ファイル名のみ対象とする場合は `filename:foo` を使用する。

#### 5.2.6 検索における `itemdata` の扱い
- 対象は `itemfile_type:text` / `gztext` の `Itemfile` 本文（`gztext` は展開）。
- 存在確認（`itemdata:`）、文字列比較、glob、Projection、集合演算に使用可能。
  - 空本文 `""` は `itemdata:*` に一致しない。
  - 上限は1ファイル16MiB以内。

#### 5.2.5 検索におけるエラー
検索することによって以下のエラーが発生しうる
- TTQLの構文エラー
- DB(DuckDB)のエラー
- cacheの保存失敗などのエラー

- TTQLの構文エラーについては`query/error.rs` にて明確なエラーメッセージとして記述する。
- また、`query.pest`による構文の定義を優先し、文法の定義を厳しく保ったままエラーメッセージを親切な内容に変更する

### 5.3 優先度の変更
アイテムの `rank` の変更は編集パイプラインに一本化する（`ttfm tag <SearchQuery> rank:<N>`。詳細は EDIT.md）。
対象の定義アイテムが未登録 (Volatile) の場合は、rank の付与に伴い登録 (Stored 化) される。

#### システムデフォルト優先度 (SystemRank)
標準的なタグ型には以下のデフォルト優先度が定義されている。DB への初期登録は行わず、
未登録の定義アイテムの rank (ITEM.md §7) や列の表示順序の決定に用いられる。
ユーザーが rank を登録済みの型はその値が優先される。
- 10: `name` (絶対優先)
- 8: `size`
- 7: `mtime`
- 6: `parentdir`
- 5: `item_kind`
- 4: `definition`
- 3: `itemdata`
- 2: `filename`
- 0: 未指定（デフォルト。その他システムタグ・ユーザータグ）
- -1: `path`, `itemfile`

## 6. **プラグインシステム**
詳細なプラグインシステムの設計については `PLUGIN.md` を参照。

## 7. 設定管理 (Configuration Management)

TTFMの動作をユーザーが柔軟に変更できるようにするため、TOML形式の設定ファイルを導入する。

### 7.1 設定ファイルの仕様
- **フォーマット**: TOML
- **ファイル名**: `ttfm.toml`
- **配置場所**: TTFM Home ディレクトリ直下 (`~/.ttfm/ttfm.toml`)

### 7.2 プラグイン制御設定
`[plugins]` セクションにて、Wasmプラグインシステムの有効・無効を切り替えることができる。

- `enabled` (boolean): `false` に設定した場合、`plugins/` ディレクトリからのロードをスキップする。大量のファイルを高速にインデックスしたい場合や、一時的にプラグイン機能を停止したい場合に有効である。

**設定例 (`ttfm.toml`)**:
```toml
[plugins]
enabled = false  # 全てのWasmプラグインを無効化
```

### 7.3 個別プラグインの制御
`[plugins.status]` セクションを使用することで、プラグインごとの有効・無効を個別に設定できる。

- キーにはプラグイン名（Wasmモジュールが返す名前）、値には `true` (有効) または `false` (無効) を指定する。
- `[plugins] enabled` が `false` の場合は、個別設定に関わらず全てのプラグインが停止する。
- 個別設定が存在しないプラグインは、デフォルトで `true` (有効) とみなされる。

**設定例 (`ttfm.toml`)**:
```toml
[plugins]
enabled = true

[plugins.status]
sample = false    # sampleプラグインのみ無効化
mimetype = true   # mimetypeプラグインは明示的に有効
```

### 7.4 TTFM Villa 設定
`[villa]` セクションにて、別ドライブに配置された補助管理ディレクトリ（TTFM Villa）のパス一覧を管理する。

- `paths` (array of string): 登録済みの ttfm_villa ディレクトリパスの配列。
- 未登録ドライブで `untag path` により ttfm_villa を新規作成した際、TTFM が自動で追記する。
- 空になった Villa も次回再利用のため自動削除せず残す。

**設定例 (`ttfm.toml`)**:
```toml
[villa]
paths = ["/mnt/data/.ttfm_villa_fa5f004c"]
```

### 7.5 エディタ設定
`[edit]` セクションにて、`itemdata:` / `itemdata::` での編集に使うエディタのコマンドを指定できる。

- `text_editor` (string): `itemdata:` で開くテキストエディタ
  - 未設定の場合は、環境変数 `VISUAL`、`EDITOR`、OSごとの既定の順に探す
    - 既定は Linux / macOS が `nano`、`vim`、`vi` の順、Windows が `notepad`
- `binary_editor` (string): `itemdata::` で開くバイナリエディタ
  - 未設定の場合は、中身を16進数のテキストに変換してテキストエディタで開く
    
**設定例 (`ttfm.toml`)**:
```toml
 [edit]
 text_editor = "code --wait"
 binary_editor = "hexedit"
```

## 8. Directory Structure (ディレクトリ構成)
TTFMは、全てのデータと設定をユーザーごとの単一のホームディレクトリで管理する。
カレントディレクトリごとの設定やデータベースはサポートしない。
ただし、別ドライブ上の `Itemfile` をコピーなしで収容するための補助ディレクトリ（TTFM Villa）は例外とし、`ttfm.toml` で一元管理する。

### 8.1 TTFM Home
- **Linux**: `~/.ttfm/`
- **Windows**: `%USERPROFILE%\.ttfm\`

この場所は環境変数 `TTFM_HOME` によってオーバーライド可能である。

### 8.2 内部構造
- `ttfm.toml`: 設定ファイル
- `db/`: データベースファイル (`.parquet`) 、DB情報 (`info.toml`(DB作成日時, `db_created_hash`)) の格納先
- `plugins/`: Wasmプラグインの格納先
- `itemfile/`: パス属性を外されたファイル実体 (`$item_id/<filename>`) の格納先

### 8.3 TTFM Villa
- TTFM Home と異なるドライブに配置される補助管理ディレクトリ（自動作成の場合、`.ttfm_villa_<home_hash>/`）。
  - `<home_hash>`は8桁(英小文字+数字)にhash化したTTFM_HOME
- 作成時はドライブ直下を試し、権限不可の場合は警告の上で移動対象の親ディレクトリに作成して `ttfm.toml` へ追記する。同一ドライブに既存の Villa があれば再利用する。
- アクセス可能な Villa 配下に現行以外の <db_created_hash> ディレクトリが存在すれば、ttfm index 等で警告を出し、`ttfm clear --all <db_created_hash>`を案内する。
    - `<db_created_hash>`は`db_` + 8文字のdbの作成日時のhash
- 現行の `.ttfm_villa_<home_hash>/<db_created_hash>/` に対応するディレクトリを **CurrentVilla** と呼ぶ
- 内部構造 
  - `.ttfm_villa_<home_hash>/`
    - `<db_created_hash>/itemfile/`（`$item_id/<filename>` の格納先）。
    - `<db_created_hash>/info.toml` (DB作成日時と`<db_created_hash>`の保存先)
