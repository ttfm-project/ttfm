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

use crate::cli::shell_completion::ShellKind;
use crate::config::{
    Config, ConfirmMode, ConflictPolicy, HardlinkPolicy, IncludeDirPolicy,
    SkipScope,
};
use crate::edit::WriteOptions;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// TTFM (Typed Tag File Manager) のメインCLI構造体。
#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(arg_required_else_help = true)]
pub struct Cli {
    /// 対話型（REPL）セッションを起動します。初期クエリを任意で指定可能。
    #[arg(
        short = 'i',
        long = "interactive",
        num_args = 0..=1,
        value_name = "QUERY",
        help = "Launch interactive REPL session"
    )]
    pub interactive: Option<Option<String>>,

    /// 実行するサブコマンド
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// 全ての確認をスキップして 'yes' と回答します
    #[arg(short, long, global = true)]
    pub yes: bool,

    /// 進捗バーや詳細なメッセージの出力を抑制します
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// 確認プロンプトの動作 (auto, always, never)
    #[arg(long, global = true)]
    pub confirm: Option<ConfirmMode>,

    /// 移動先の重複・衝突時のポリシー (abort, skip, serial, overwrite, first)
    #[arg(long, global = true)]
    pub on_conflict: Option<ConflictPolicy>,

    /// ハードリンク検出時のポリシー (abort, skip, all)
    #[arg(long, global = true)]
    pub on_hardlink: Option<HardlinkPolicy>,

    /// decal の複製元にディレクトリが含まれるときのポリシー (abort, recursive, files)
    #[arg(long, global = true)]
    pub on_include_dir: Option<IncludeDirPolicy>,

    /// スキップ時の除外範囲 (item, fs-only)
    #[arg(long, global = true)]
    pub skip_scope: Option<SkipScope>,
}

/// TTFM で利用可能なサブコマンド。
#[derive(Subcommand)]
pub enum Commands {
    /// 指定されたディレクトリを再帰的にスキャンし、インデックスを作成します。
    Index {
        /// スキャンを開始するディレクトリパス（例: "." や "/home/user"。複数指定可）
        #[arg(required = true, num_args = 1..)]
        paths: Vec<PathBuf>,
        /// trueの場合、データベースへの書き込みやParquet保存を行わず、スキャン速度の計測のみを行います。
        #[arg(long)]
        dry_run: bool,
    },
    /// クエリを使用してファイルを検索します。
    Search {
        /// 検索クエリ文字列。
        query: String,
        /// シンプルな出力モード。
        #[arg(short, long)]
        short: bool,
        /// 端末幅によるカラム打ち切りを行わずに全カラムを出力します。
        #[arg(short, long)]
        wide: bool,
        /// 取得件数 (None または 0 は全件)
        #[arg(short, long)]
        n: Option<usize>,
        /// 開始位置
        #[arg(long)]
        offset: Option<usize>,
        /// キャッシュID (ページング用)
        #[arg(long)]
        cid: Option<String>,
        /// 並び順 (例: "size:", "extension:, size: ::desc", "random")
        #[arg(long)]
        order: Option<String>,
        /// ランダムな並びの seed (default: cid から決める / rand: 新しい seed / 数値)
        #[arg(long, default_value_t = crate::types::Seed::Default)]
        seed: crate::types::Seed,
    },
    /// 作成されたインデックスファイルを削除します。
    Clear {
        /// データベース全体（設定やタグ情報など）を削除します。
        #[arg(short, long)]
        all: bool,
        /// `--all` 時の対象世代 (`<db_created_hash>` または `'*'`)
        #[arg(requires = "all")]
        target: Option<String>,
    },
    /// マッチしたアイテムにタグを付与します。
    Tag {
        /// 対象を絞るクエリ（例: "filename:foo.txt"）
        search_query: String,
        /// 付与するタグ（例: "project:A status:done"。DB登録は ""）
        ///
        /// `itemdata:` は Itemfile の中身を差し替えます。
        ///
        /// - `itemdata:"<text>"`: テキスト。省くとテキストエディタで編集
        /// - `itemdata::base64(<str>)`、`itemdata::hex(<str>)`: バイナリ。
        ///   `itemdata::` だけならバイナリエディタで編集
        /// - `itemdata:::<path>`: ファイルのコピー。省くと標準入力（`-y` が必要）
        #[arg(verbatim_doc_comment)]
        edit_query: String,
    },
    /// マッチしたアイテムからタグを削除します。
    Untag {
        /// 対象を絞るクエリ
        search_query: String,
        /// 削除するタグ（TypedTag または Projection）
        tag_query: String,
        /// 削除条件（例: "tagged_at:>2024-01-01"）
        #[arg(long)]
        condition: Option<String>,
    },
    /// タグを付け替えます（OLD → NEW）。
    ///
    /// OLD にマッチしたアイテムに NEW を付け、Replace対象のタグを消します。
    ///
    /// Replace対象は、OLD の最も外側にあるタグのうち最後のタグです。
    ///
    /// Replace対象が path で NEW が別の Type のときは、実ファイルを Itemfile へ移動します。
    Replace {
        /// 対象を絞るクエリ（例: "project:A & status:wip" の Replace対象は status:wip）
        old: String,
        /// 付与する TypedTag 1つ（例: "status:done"）
        new_tag: String,
    },
    /// From のアイテムが持つタグ群を To のアイテムへ転写します。
    Decal {
        /// 転写元クエリ
        from: String,
        /// 転写する Type を選ぶ TypeQuery
        type_query: String,
        /// 転写先クエリ、または new::
        to: String,
    },
    /// メモを作成します。
    Note {
        /// メモの内容
        content: String,
    },
    /// シェル補完用候補を出力します。
    Complete {
        /// 取得開始位置
        #[arg(long)]
        offset: Option<usize>,
        /// カーソル位置（文字単位またはバイト単位）
        #[arg(long)]
        point: Option<usize>,
        /// 単語区切り文字
        #[arg(long, allow_hyphen_values = true)]
        wordbreaks: Option<String>,
        /// 対象シェル
        #[arg(long, value_enum, default_value = "bash")]
        shell: ShellKind,
        /// 補完対象の入力行
        #[arg(trailing_var_arg = true)]
        query: Vec<String>,
    },
    /// シェル補完スクリプトを出力します。
    Completion {
        /// 対象シェル
        #[arg(value_enum)]
        shell: ShellKind,
    },
}

pub fn build_write_options(cli: &Cli, config: &Config) -> WriteOptions {
    let confirm = if cli.yes {
        ConfirmMode::Never
    } else {
        cli.confirm.unwrap_or(config.edit.confirm)
    };
    WriteOptions {
        confirm,
        on_conflict: cli.on_conflict.or(config.edit.on_conflict),
        on_hardlink: cli.on_hardlink.or(config.edit.on_hardlink),
        skip_scope: cli.skip_scope.unwrap_or(config.edit.skip_scope),
        on_include_dir: cli.on_include_dir.or(config.edit.on_include_dir),
        text_editor: config.edit.text_editor.clone(),
        binary_editor: config.edit.binary_editor.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn decal_takes_three_arguments_and_a_directory_policy() {
        let cli = Cli::try_parse_from([
            "ttfm",
            "decal",
            "a:b",
            "*:",
            "new::",
            "--on-include-dir",
            "files",
        ])
        .unwrap();
        assert_eq!(
            build_write_options(&cli, &Config::default()).on_include_dir,
            Some(IncludeDirPolicy::Files)
        );
        assert!(Cli::try_parse_from(["ttfm", "decal", "a:b", "new::"]).is_err());
    }

    #[test]
    fn editors_come_from_the_config() {
        let cli = Cli::try_parse_from(["ttfm", "tag", "a:b", "itemdata:"]);
        let config: Config = toml::from_str(
            "[edit]\ntext_editor = \"hx\"\nbinary_editor = \"hexedit\"\n",
        )
        .unwrap();
        let options = build_write_options(&cli.unwrap(), &config);
        assert_eq!(options.text_editor.as_deref(), Some("hx"));
        assert_eq!(options.binary_editor.as_deref(), Some("hexedit"));
    }

    #[test]
    fn test_cli_parse_tag_requires_edit_query() {
        assert!(Cli::try_parse_from(["ttfm", "tag", "extension:txt"]).is_err());
        let parsed_empty =
            Cli::try_parse_from(["ttfm", "tag", "extension:txt", ""]).unwrap();
        match parsed_empty.command {
            Some(Commands::Tag {
                search_query,
                edit_query,
            }) => {
                assert_eq!(search_query, "extension:txt");
                assert_eq!(edit_query, "");
            }
            _ => panic!("expected Tag command"),
        }

        let parsed_with_tag =
            Cli::try_parse_from(["ttfm", "tag", "extension:txt", "project:a"])
                .unwrap();
        match parsed_with_tag.command {
            Some(Commands::Tag {
                search_query,
                edit_query,
            }) => {
                assert_eq!(search_query, "extension:txt");
                assert_eq!(edit_query, "project:a");
            }
            _ => panic!("expected Tag command"),
        }
    }

    #[test]
    fn test_cli_parse_interactive_flag() {
        let cli = Cli::try_parse_from(["ttfm", "-i"]).unwrap();
        assert_eq!(cli.interactive, Some(None));

        let cli_with_q = Cli::try_parse_from(["ttfm", "-i", "ext:rs"]).unwrap();
        assert_eq!(cli_with_q.interactive, Some(Some("ext:rs".to_string())));
    }

    #[test]
    fn test_cli_parse_complete_command_with_offset() {
        let parsed = Cli::try_parse_from([
            "ttfm", "complete", "--offset", "10", "--", "s proj:",
        ])
        .unwrap();
        match parsed.command {
            Some(Commands::Complete { offset, query, .. }) => {
                assert_eq!(offset, Some(10));
                assert_eq!(query, vec!["s proj:"]);
            }
            _ => panic!("expected Complete command"),
        }
    }

    #[test]
    fn test_cli_parse_complete_command() {
        let parsed = Cli::try_parse_from([
            "ttfm",
            "complete",
            "--shell",
            "zsh",
            "--point",
            "3",
            "--wordbreaks",
            " :",
            "--",
            "ttfm search x",
        ])
        .unwrap();
        match parsed.command {
            Some(Commands::Complete {
                point,
                wordbreaks,
                shell,
                query,
                ..
            }) => {
                assert_eq!(point, Some(3));
                assert_eq!(wordbreaks.as_deref(), Some(" :"));
                assert_eq!(shell, ShellKind::Zsh);
                assert_eq!(query, vec!["ttfm search x"]);
            }
            _ => panic!("expected Complete command"),
        }
    }

    #[test]
    fn test_cli_parse_completion_command() {
        let parsed =
            Cli::try_parse_from(["ttfm", "completion", "fish"]).unwrap();
        match parsed.command {
            Some(Commands::Completion { shell }) => {
                assert_eq!(shell, ShellKind::Fish);
            }
            _ => panic!("expected Completion command"),
        }
    }

    #[test]
    fn test_cli_parse_clear_command() {
        match Cli::try_parse_from(["ttfm", "clear"]).unwrap().command {
            Some(Commands::Clear { all, target }) => {
                assert!(!all);
                assert_eq!(target, None);
            }
            _ => panic!("expected Clear command"),
        }
        match Cli::try_parse_from(["ttfm", "clear", "--all"])
            .unwrap()
            .command
        {
            Some(Commands::Clear { all, target }) => {
                assert!(all);
                assert_eq!(target, None);
            }
            _ => panic!("expected Clear command"),
        }
        match Cli::try_parse_from(["ttfm", "clear", "--all", "db_12345678"])
            .unwrap()
            .command
        {
            Some(Commands::Clear { all, target }) => {
                assert!(all);
                assert_eq!(target.as_deref(), Some("db_12345678"));
            }
            _ => panic!("expected Clear command"),
        }
        match Cli::try_parse_from(["ttfm", "clear", "--all", "*"])
            .unwrap()
            .command
        {
            Some(Commands::Clear { all, target }) => {
                assert!(all);
                assert_eq!(target.as_deref(), Some("*"));
            }
            _ => panic!("expected Clear command"),
        }
        assert!(Cli::try_parse_from(["ttfm", "clear", "db_12345678"]).is_err());
    }
}
