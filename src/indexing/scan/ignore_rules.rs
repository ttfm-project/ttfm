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

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

struct DirRules {
    ignore: Gitignore,
    gitignore: Gitignore,
    exclude: Gitignore,
    is_repository: bool,
}

/// A directory whose contents are still at `from` but will be read at `to`.
#[derive(Clone, Copy)]
pub(crate) struct Relocated<'a> {
    pub from: &'a Path,
    pub to: &'a Path,
}

/// Tells which files a scan will skip before they are in place, by the rules
/// that `walk_builder` applies to files that are.
pub(crate) struct IgnoreRules {
    dirs: HashMap<PathBuf, DirRules>,
    global: Gitignore,
}

impl IgnoreRules {
    pub(crate) fn new() -> Self {
        Self {
            dirs: HashMap::new(),
            global: Gitignore::global().0,
        }
    }

    /// `root` itself is never skipped, even when a rule matches it.
    pub(crate) fn skips(
        &mut self,
        root: &Path,
        path: &Path,
        is_dir: bool,
        relocated: Option<Relocated>,
    ) -> bool {
        path.starts_with(root)
            && path
                .ancestors()
                .take_while(|p| *p != root)
                .any(|p| self.ignores(p, is_dir || p != path, relocated))
    }

    fn ignores(
        &mut self,
        path: &Path,
        is_dir: bool,
        relocated: Option<Relocated>,
    ) -> bool {
        for dir in path.ancestors().skip(1) {
            if !self.dirs.contains_key(dir) {
                let rules = DirRules::read(dir, relocated);
                self.dirs.insert(dir.to_path_buf(), rules);
            }
        }
        let rules = || path.ancestors().skip(1).map(|dir| &self.dirs[dir]);
        let repository = rules().position(|r| r.is_repository);
        let in_repository = || rules().take(repository.map_or(0, |n| n + 1));
        let global = match repository {
            Some(_) => self.global.matched(path, is_dir),
            None => Match::None,
        };
        rules()
            .map(|r| r.ignore.matched(path, is_dir))
            .chain(in_repository().map(|r| r.gitignore.matched(path, is_dir)))
            .chain(in_repository().map(|r| r.exclude.matched(path, is_dir)))
            .chain([global])
            .find(|found| !found.is_none())
            .is_some_and(|found| found.is_ignore())
    }
}

impl DirRules {
    fn read(dir: &Path, relocated: Option<Relocated>) -> Self {
        let real = relocated
            .and_then(|r| Some(r.from.join(dir.strip_prefix(r.to).ok()?)))
            .unwrap_or_else(|| dir.to_path_buf());
        let rules = |file: PathBuf| {
            let mut builder = GitignoreBuilder::new(dir);
            if file.exists() {
                builder.add(file);
            }
            builder.build().unwrap_or_else(|_| Gitignore::empty())
        };
        Self {
            ignore: rules(real.join(".ignore")),
            gitignore: rules(real.join(".gitignore")),
            exclude: common_git_dir(&real)
                .map(|git| rules(git.join("info/exclude")))
                .unwrap_or_else(Gitignore::empty),
            is_repository: real.join(".git").exists()
                || real.join(".jj").exists(),
        }
    }
}

/// `.git` is a file in a worktree and names the directory to read instead.
fn common_git_dir(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(".git");
    if !git.is_file() {
        return Some(git);
    }
    let first_line = |file: PathBuf| {
        let text = std::fs::read_to_string(file).ok()?;
        text.lines().next().map(str::to_string)
    };
    let line = first_line(git)?;
    let worktree = PathBuf::from(line.strip_prefix("gitdir: ")?);
    let common = first_line(worktree.join("commondir"))?;
    Some(worktree.join(common))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn walked(root: &Path) -> BTreeSet<PathBuf> {
        super::super::walk_builder(root)
            .build()
            .map(|e| e.unwrap().into_path())
            .collect()
    }

    #[test]
    fn skips_exactly_what_a_scan_leaves_out() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let write = |file: &str, text: &str| {
            let file = top.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        for (file, text) in [
            (".gitignore", "*.outside"),
            (".ignore", "*.plain\n!kept.plain"),
            ("a.outside", ""),
            ("a.plain", ""),
            ("free/a.log", ""),
            ("free/.gitignore", "*.log"),
            ("repo/.git/info/exclude", "*.private\n/anchored\n!b.log"),
            (
                "repo/.gitignore",
                "*.log\n!keep.log\nout/\n/top.txt\ndeep/**/x.md\nlink",
            ),
            ("repo/a.log", ""),
            ("repo/b.log", ""),
            ("repo/keep.log", ""),
            ("repo/a.outside", ""),
            ("repo/a.plain", ""),
            ("repo/kept.plain", ""),
            ("repo/a.private", ""),
            ("repo/anchored", ""),
            ("repo/top.txt", ""),
            ("repo/out/a.txt", ""),
            ("repo/out/in/a.txt", ""),
            ("repo/sub/.gitignore", "!a.log\n.hidden"),
            ("repo/sub/a.log", ""),
            ("repo/sub/top.txt", ""),
            ("repo/sub/anchored", ""),
            ("repo/sub/.hidden", ""),
            ("repo/sub/.shown", ""),
            ("repo/deep/1/2/x.md", ""),
            ("repo/deep/1/y.md", ""),
            ("repo/inner/.git/HEAD", ""),
            ("repo/inner/a.log", ""),
            ("repo/inner/a.private", ""),
            ("jj/.jj/x", ""),
            ("jj/.gitignore", "*.log"),
            ("jj/a.log", ""),
            ("common/info/exclude", "*.shared"),
            ("tree/a.shared", ""),
            ("tree/a.txt", ""),
        ] {
            write(file, text);
        }
        write("gits/tree/commondir", "../../common");
        let git_file = format!("gitdir: {}", top.join("gits/tree").display());
        write("tree/.git", &git_file);
        #[cfg(unix)]
        std::os::unix::fs::symlink(top.join("free"), top.join("repo/link"))
            .unwrap();

        let all: Vec<_> = walkdir::WalkDir::new(&top)
            .into_iter()
            .map(|e| e.unwrap())
            .collect();
        let mut skipped = 0;
        for root in all.iter().filter(|e| e.file_type().is_dir()) {
            let walked = walked(root.path());
            let mut rules = IgnoreRules::new();
            let below =
                all.iter().filter(|e| e.path().starts_with(root.path()));
            for entry in below {
                let is_dir = entry.file_type().is_dir();
                let skips =
                    rules.skips(root.path(), entry.path(), is_dir, None);
                assert_eq!(
                    skips,
                    !walked.contains(entry.path()),
                    "{:?} below {:?}",
                    entry.path(),
                    root.path()
                );
                skipped += usize::from(skips);
            }
        }
        assert!(skipped > 30, "{skipped}");

        let relocated = Relocated {
            from: &top.join("repo/sub"),
            to: &top.join("repo/moved"),
        };
        for (file, expected) in
            [("a.log", false), (".hidden", true), ("b.log", true)]
        {
            let path = relocated.to.join(file);
            let skips = IgnoreRules::new().skips(
                &top.join("repo"),
                &path,
                false,
                Some(relocated),
            );
            assert_eq!(skips, expected, "{file}");
        }
    }
}
