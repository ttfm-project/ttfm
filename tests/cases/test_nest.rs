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

/// ネスト演算子 (`&:`) の統合テスト
use super::{
    default_scope, get_nvalue, get_nvalue_display, get_nvalue_f64,
    has_item_tags, inject_path_scope, scope_path_from_dir,
};
use tempfile::tempdir;
use ttfm::tag::TagRegistry;
use ttfm::{search, tagging};

/// 集計範囲を各ケースのディレクトリに限るため、Nest の左辺に `path:` の条件を付ける。
fn scope_group_keys(query: &str, dir: &std::path::Path) -> String {
    let dir = dir.display();
    ["extension:", "parentdir:"]
        .iter()
        .fold(query.to_string(), |query, key| {
            query.replace(
                &format!("{key} &:"),
                &format!("({key} & path:{dir}/*) &:"),
            )
        })
}

// ──────────────────────────────────────────────
// 全E2Eテストケースの定義
// ──────────────────────────────────────────────

define_cases! {
    // ── 基本 nest クエリ（default_scope） ─────────────────────
    count_e2e: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("photo1.jpg"), "jpg1")?;
            std::fs::write(src.join("photo2.jpg"), "jpg2")?;
            std::fs::write(src.join("image.png"), "png1")?;
            std::fs::write(docs.join("scan.jpg"), "jpg3")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: count(extension:jpg)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results), "Should be projection");
            let src = res.results.iter().find(|r| r.raw_repr().contains("src")).expect("src");
            let docs = res.results.iter().find(|r| r.raw_repr().contains("docs")).expect("docs");
            assert_eq!(get_nvalue(src).as_deref(), Some("2"), "src: 2 jpg");
            assert_eq!(get_nvalue(docs).as_deref(), Some("1"), "docs: 1 jpg");
            Ok(())
        },
    },
    sum_e2e: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(sub.join("a.txt"), vec![0u8; 100])?;
            std::fs::write(sub.join("b.txt"), vec![0u8; 200])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: sum(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let sub = res.results.iter().find(|r| r.raw_repr().contains("sub")).expect("sub");
            assert_eq!(get_nvalue(sub).as_deref(), Some("300"), "sub sum=300");
            Ok(())
        },
    },
    sum_nvalue_formats_by_single_tag_type: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(sub.join("a.bin"), vec![0u8; 1024])?;
            std::fs::write(sub.join("b.bin"), vec![0u8; 1024])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: sum(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let sub = res.results.iter().find(|r| r.raw_repr().contains("sub")).expect("sub");
            assert_eq!(get_nvalue(sub).as_deref(), Some("2048"), "raw nvalue stays untouched");
            assert_eq!(get_nvalue_display(sub).as_deref(), Some("2.05KB"), "display nvalue is size-formatted");
            Ok(())
        },
    },
    count_nvalue_stays_unformatted: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(sub.join("a.jpg"), "jpg1")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: count(extension:jpg)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let sub = res.results.iter().find(|r| r.raw_repr().contains("sub")).expect("sub");
            assert_eq!(get_nvalue_display(sub).as_deref(), Some("1"), "count has no type to format, stays raw");
            Ok(())
        },
    },
    no_regression_plain_projection: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), "")?;
            std::fs::write(dir.join("b.txt"), "")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "extension:",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            assert!(res.results.iter().any(|r| r.raw_repr() == "rs"));
            assert!(res.results.iter().any(|r| r.raw_repr() == "txt"));
            for item in &res.results {
                let has_nvalue = item.tags.entries.iter()
                    .any(|e| e.typed_tag.tag_type() == ttfm::types::TagType::from("nvalue"));
                assert!(!has_nvalue, "Plain projection should NOT have nvalue for '{}'", item.raw_repr());
            }
            Ok(())
        },
    },
    extension_left_count: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), "a")?;
            std::fs::write(dir.join("b.rs"), "bb")?;
            std::fs::write(dir.join("c.txt"), "ccc")?;
            Ok(())
        },
        modify: None,
        format_query: scope_group_keys,
        query: "extension: &: count(*:*)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let rs = res.results.iter().find(|r| r.raw_repr() == "rs").expect("rs");
            let txt = res.results.iter().find(|r| r.raw_repr() == "txt").expect("txt");
            assert_eq!(get_nvalue(rs).as_deref(), Some("2"), "rs count=2");
            assert_eq!(get_nvalue(txt).as_deref(), Some("1"), "txt count=1");
            Ok(())
        },
    },
    extension_left_sum_size: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), vec![0u8; 100])?;
            std::fs::write(dir.join("b.rs"), vec![0u8; 200])?;
            std::fs::write(dir.join("c.txt"), vec![0u8; 50])?;
            Ok(())
        },
        modify: None,
        format_query: scope_group_keys,
        query: "extension: &: sum(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let rs = res.results.iter().find(|r| r.raw_repr() == "rs").expect("rs");
            let txt = res.results.iter().find(|r| r.raw_repr() == "txt").expect("txt");
            assert_eq!(get_nvalue(rs).as_deref(), Some("300"), "rs sum=300");
            assert_eq!(get_nvalue(txt).as_deref(), Some("50"), "txt sum=50");
            Ok(())
        },
    },
    max_size: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(sub.join("small.txt"), vec![0u8; 10])?;
            std::fs::write(sub.join("large.txt"), vec![0u8; 500])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: max(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let sub = res.results.iter().find(|r| r.raw_repr().contains("sub")).expect("sub");
            assert_eq!(get_nvalue(sub).as_deref(), Some("500"), "max=500");
            Ok(())
        },
    },
    min_size: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(sub.join("small.txt"), vec![0u8; 10])?;
            std::fs::write(sub.join("large.txt"), vec![0u8; 500])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: min(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let sub = res.results.iter().find(|r| r.raw_repr().contains("sub")).expect("sub");
            assert_eq!(get_nvalue(sub).as_deref(), Some("10"), "min=10");
            Ok(())
        },
    },
    avg_size: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(sub.join("a.txt"), vec![0u8; 100])?;
            std::fs::write(sub.join("b.txt"), vec![0u8; 200])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: avg(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let sub = res.results.iter().find(|r| r.raw_repr().contains("sub")).expect("sub");
            let nv: f64 = get_nvalue(sub).expect("nvalue").parse().expect("numeric");
            assert!((nv - 150.0).abs() < 1.0, "avg~150, got {}", nv);
            Ok(())
        },
    },
    count_all: {
        setup: |dir| {
            let alpha = dir.join("alpha");
            let beta = dir.join("beta");
            std::fs::create_dir_all(&alpha)?;
            std::fs::create_dir_all(&beta)?;
            std::fs::write(alpha.join("x.txt"), "x")?;
            std::fs::write(alpha.join("y.txt"), "y")?;
            std::fs::write(alpha.join("z.txt"), "z")?;
            std::fs::write(beta.join("w.txt"), "w")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: count(*:*)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let alpha = res.results.iter().find(|r| r.raw_repr().contains("alpha")).expect("alpha");
            let beta = res.results.iter().find(|r| r.raw_repr().contains("beta")).expect("beta");
            assert_eq!(get_nvalue(alpha).as_deref(), Some("3"), "alpha=3");
            assert_eq!(get_nvalue(beta).as_deref(), Some("1"), "beta=1");
            Ok(())
        },
    },
    filename_left: {
        setup: |dir| {
            std::fs::write(dir.join("hello.txt"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "filename: &: sum(size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let hello = res.results.iter().find(|r| r.raw_repr() == "hello.txt").expect("hello.txt");
            assert_eq!(get_nvalue(hello).as_deref(), Some("100"), "sum=100");
            Ok(())
        },
    },
    comparison_count_gt: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(src.join("c.jpg"), "c")?;
            std::fs::write(docs.join("d.jpg"), "d")?;
            std::fs::write(docs.join("e.txt"), "e")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (count(extension:jpg) > 1)",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(names.iter().any(|n| n == "a.jpg" || n == "b.jpg" || n == "c.jpg"),
                "src items should appear: {:?}", names);
            assert!(!names.contains(&"d.jpg".to_string()),
                "docs should be excluded: {:?}", names);
            Ok(())
        },
    },
    comparison_sum_gt: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), vec![0u8; 50])?;
            std::fs::write(dir.join("b.rs"), vec![0u8; 60])?;
            std::fs::write(dir.join("c.txt"), vec![0u8; 30])?;
            Ok(())
        },
        modify: None,
        format_query: scope_group_keys,
        query: "extension: &: (sum(size:) > 100)",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(names.iter().any(|n| n == "a.rs" || n == "b.rs"),
                "rs (sum=110) should appear: {:?}", names);
            assert!(!names.contains(&"c.txt".to_string()),
                "txt (sum=30) excluded: {:?}", names);
            Ok(())
        },
    },
    context_propagation: {
        setup: |dir| {
            std::fs::write(dir.join("a.html"), vec![0u8; 100])?;
            std::fs::write(dir.join("b.html"), vec![0u8; 200])?;
            std::fs::write(dir.join("c.txt"), vec![0u8; 50])?;
            Ok(())
        },
        modify: None,
        format_query: scope_group_keys,
        query: "stem:a & extension: &: sum(size:)",
        assert: |res, _dir| {
            let html = res.results.iter().find(|r| r.raw_repr() == "html").expect("html");
            assert_eq!(get_nvalue(html).as_deref(), Some("300"), "html=300");
            assert!(res.results.iter().find(|r| r.raw_repr() == "txt").is_none(), "txt filtered");
            Ok(())
        },
    },
    pick_filter: {
        setup: |dir| {
            let dir_a = dir.join("dirA");
            let dir_b = dir.join("dirB");
            std::fs::create_dir(&dir_a)?;
            std::fs::create_dir(&dir_b)?;
            std::fs::write(dir_a.join("f1.jpg"), "1")?;
            std::fs::write(dir_a.join("f2.jpg"), "2")?;
            for i in 0..11 {
                std::fs::write(dir_b.join(format!("g{}.jpg", i)), "x")?;
            }
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (count(extension:jpg) > 10)",
        assert: |res, _dir| {
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(!names.iter().any(|n| n == "f1.jpg" || n == "f2.jpg"),
                "dirA excluded: {:?}", names);
            assert!(names.iter().any(|n| n.starts_with('g')),
                "dirB included: {:?}", names);
            Ok(())
        },
    },
    scenario_a: {
        setup: |dir| {
            let dira = dir.join("dirA");
            let dirb = dir.join("dirB");
            std::fs::create_dir(&dira)?;
            std::fs::create_dir(&dirb)?;
            std::fs::write(dira.join("f1.html"), "html")?;
            std::fs::write(dira.join("f2.jpg"), "jpg")?;
            std::fs::write(dirb.join("f3.html"), "html")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "extension:html & parentdir: &: count(extension:html) > 0",
        assert: |res, _dir| {
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(names.iter().any(|n| n == "f1.html" || n == "f3.html"),
                "html files should appear: {:?}", names);
            Ok(())
        },
    },
    scenario_b: {
        setup: |dir| {
            let dira = dir.join("dirA");
            let dirb = dir.join("dirB");
            std::fs::create_dir(&dira)?;
            std::fs::create_dir(&dirb)?;
            std::fs::write(dira.join("f1.txt"), vec![0u8; 100])?;
            std::fs::write(dirb.join("f2.txt"), vec![0u8; 100])?;
            std::fs::write(dirb.join("f3.txt"), vec![0u8; 200])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (avg(size:) == sum(size:))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            let parentdirs: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter()
                    .filter(|e| e.typed_tag.tag_type().as_str() == "parentdir")
                    .map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(parentdirs.iter().any(|p| p.contains("dirA")),
                "dirA should appear: {:?}", parentdirs);
            assert!(!parentdirs.iter().any(|p| p.contains("dirB")),
                "dirB excluded: {:?}", parentdirs);
            Ok(())
        },
    },
    scenario_stem_wildcard: {
        setup: |dir| {
            let dira = dir.join("dirA");
            let dirb = dir.join("dirB");
            std::fs::create_dir(&dira)?;
            std::fs::create_dir(&dirb)?;
            std::fs::write(dira.join("apple.html"), "h")?;
            std::fs::write(dira.join("banana.html"), "h")?;
            std::fs::write(dira.join("cherry.jpg"), "j")?;
            std::fs::write(dirb.join("apple.html"), "h")?;
            std::fs::write(dirb.join("grape.txt"), "t")?;
            std::fs::write(dirb.join("berry.html"), "h")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "extension:html & parentdir: &: count(stem:*a*) == 2",
        assert: |res, _dir| {
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(names.iter().any(|n| n == "apple.html" || n == "banana.html"),
                "dirA html expected: {:?}", names);
            assert_eq!(names.len(), 4, "html of both dirs: {:?}", names);
            Ok(())
        },
    },
    chained_comparison: {
        setup: |dir| {
            let dira = dir.join("dirA");
            let dirb = dir.join("dirB");
            let dirc = dir.join("dirC");
            std::fs::create_dir_all(&dira)?;
            std::fs::create_dir_all(&dirb)?;
            std::fs::create_dir_all(&dirc)?;
            std::fs::write(dira.join("a.txt"), vec![0u8; 60])?;
            std::fs::write(dira.join("b.txt"), vec![0u8; 40])?;
            std::fs::write(dirb.join("c.txt"), vec![0u8; 150])?;
            std::fs::write(dirb.join("d.txt"), vec![0u8; 200])?;
            std::fs::write(dirc.join("e.txt"), vec![0u8; 10])?;
            std::fs::write(dirc.join("f.txt"), vec![0u8; 20])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (200 > sum(size:) > 50)",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(names.iter().any(|n| n == "a.txt" || n == "b.txt"), "dirA included: {:?}", names);
            assert!(!names.iter().any(|n| n == "c.txt" || n == "d.txt"), "dirB excluded: {:?}", names);
            assert!(!names.iter().any(|n| n == "e.txt" || n == "f.txt"), "dirC excluded: {:?}", names);
            Ok(())
        },
    },
    arithmetic_mul: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (sum(size:) * count(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("60"), "dir1: 30*2=60");
            let d2 = res.results.iter().find(|r| r.raw_repr().contains("dir2")).expect("dir2");
            assert_eq!(get_nvalue(d2).as_deref(), Some("100"), "dir2: 100*1=100");
            Ok(())
        },
    },
    arithmetic_add: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (sum(size:) + count(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("32"), "dir1: 30+2=32");
            Ok(())
        },
    },
    arithmetic_sub: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (sum(size:) - count(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("28"), "dir1: 30-2=28");
            Ok(())
        },
    },
    arithmetic_div: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (sum(size:) / count(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("15"), "dir1: 30/2=15");
            Ok(())
        },
    },
    arithmetic_avg_sum: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (avg(size:) + sum(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("45"), "dir1: avg(15)+sum(30)=45");
            Ok(())
        },
    },
    arithmetic_max_lit: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (max(size:) * 2)",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("40"), "dir1: max(20)*2=40");
            Ok(())
        },
    },
    arithmetic_lit_min: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (1000 / min(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("100"), "dir1: 1000/min(10)=100");
            Ok(())
        },
    },
    arithmetic_nested: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("file1"), vec![0u8; 10])?;
            std::fs::write(dir1.join("file2"), vec![0u8; 20])?;
            std::fs::write(dir2.join("file3"), vec![0u8; 100])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: ((sum(size:) + 10) * count(size:))",
        assert: |res, _dir| {
            let d1 = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            assert_eq!(get_nvalue(d1).as_deref(), Some("80"), "dir1: (30+10)*2=80");
            Ok(())
        },
    },
    or_merged_projection: {
        setup: |dir| {
            let dira = dir.join("dirA");
            let dirb = dir.join("dirB");
            let dirc = dir.join("dirC");
            std::fs::create_dir(&dira)?;
            std::fs::create_dir(&dirb)?;
            std::fs::create_dir(&dirc)?;
            std::fs::write(dira.join("main.rs"), vec![0u8; 10])?;
            std::fs::write(dirb.join("a.txt"), vec![0u8; 20])?;
            std::fs::write(dirb.join("b.txt"), vec![0u8; 30])?;
            std::fs::write(dirc.join("c.txt"), vec![0u8; 40])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (count(extension:rs) > 0) | parentdir: &: (count(*:*) > 1)",
        assert: |res, _dir| {
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(names.contains(&"main.rs".to_string()), "dirA included: {:?}", names);
            assert!(names.contains(&"a.txt".to_string()) || names.contains(&"b.txt".to_string()), "dirB included: {:?}", names);
            assert!(!names.contains(&"c.txt".to_string()), "dirC excluded: {:?}", names);
            Ok(())
        },
    },
    arithmetic_null_propagation: {
        setup: |dir| {
            let dir_rs = dir.join("dir_rs");
            let dir_txt = dir.join("dir_txt");
            std::fs::create_dir(&dir_rs)?;
            std::fs::create_dir(&dir_txt)?;
            std::fs::write(dir_rs.join("main.rs"), vec![0u8; 10])?;
            std::fs::write(dir_txt.join("readme.txt"), vec![0u8; 50])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (sum(size:) + count(extension:rs))",
        assert: |res, _dir| {
            let dir_rs = res.results.iter().find(|r| r.raw_repr().contains("dir_rs")).expect("dir_rs");
            assert_eq!(get_nvalue(dir_rs).as_deref(), Some("11"), "10+1=11");
            let dir_txt = res.results.iter().find(|r| r.raw_repr().contains("dir_txt")).expect("dir_txt");
            assert_eq!(get_nvalue(dir_txt).as_deref(), Some("50"), "50+0=50");
            Ok(())
        },
    },
    groups_without_matching_items_count_zero: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir1)?;
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "code")?;
            std::fs::write(dir2.join("b.txt"), "text")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: count(extension:rs)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results));
            let nvalue = |name: &str| {
                let group = res.results.iter().find(|r| r.raw_repr().contains(name));
                group.and_then(get_nvalue)
            };
            assert_eq!(nvalue("dir1").as_deref(), Some("1"));
            assert_eq!(nvalue("dir2").as_deref(), Some("0"));
            Ok(())
        },
    },
    dedup_keys: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), "content")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: parentdir: &: count()",
        assert: |_res, _dir| Ok(()),
    },
    level3_projection: {
        setup: |dir| {
            let work = dir.join("work");
            std::fs::create_dir(&work)?;
            std::fs::write(work.join("a.rs"), "content")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: filename:",
        assert: |res, _dir| {
            assert!(res.results.iter().any(|r| r.raw_repr().contains("work") && r.raw_repr().contains("a.rs")),
                "work/a.rs expected: {:?}", res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>());
            Ok(())
        },
    },
    level3_projection_with_agg: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir1)?;
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?;    // 7
            std::fs::write(dir1.join("a.txt"), "0123456789")?; // 10
            std::fs::write(dir2.join("a.rs"), "abcde")?;       // 5
            std::fs::write(dir2.join("a.txt"), "xyz")?;         // 3
            std::fs::write(dir2.join("b.txt"), "ok")?;          // 2
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: extension: &: sum(size:)",
        assert: |res, _dir| {
            assert_eq!(res.results.len(), 4, "4 groups: {:?}", res.results);
            let find_nv = |pdir: &str, ext: &str| -> f64 {
                let g = res.results.iter()
                    .find(|r| r.raw_repr().contains(pdir) && r.raw_repr().contains(ext))
                    .unwrap_or_else(|| panic!("Should find {}/{}", pdir, ext));
                get_nvalue_f64(g).expect("nvalue")
            };
            assert!((find_nv("dir1", "rs") - 7.0).abs() < 0.001);
            assert!((find_nv("dir1", "txt") - 10.0).abs() < 0.001);
            assert!((find_nv("dir2", "rs") - 5.0).abs() < 0.001);
            assert!((find_nv("dir2", "txt") - 5.0).abs() < 0.001);
            Ok(())
        },
    },
    level3_projection_with_agg_filter: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir1)?;
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?; // 7
            std::fs::write(dir1.join("b.txt"), "x")?;       // 1
            std::fs::write(dir2.join("a.rs"), "abcde")?;   // 5
            std::fs::write(dir2.join("c.txt"), "ok")?;      // 2
            std::fs::write(dir2.join("d.txt"), "z")?;        // 1
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: extension: &: (sum(size:) > 2)",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            let files: Vec<_> = res.results.iter().filter(|r| {
                !r.tags.entries.iter().any(|e| {
                    e.typed_tag.tag_type().to_string() == "is_dir" && e.typed_tag.as_str() == "true"
                })
            }).collect();
            assert_eq!(files.len(), 4, "4 files: {:?}", files);
            let names: Vec<_> = files.iter().map(|r| r.raw_repr()).collect();
            assert!(names.contains(&"a.rs".to_string()));
            assert!(names.contains(&"c.txt".to_string()));
            assert!(names.contains(&"d.txt".to_string()));
            assert!(!names.contains(&"b.txt".to_string()), "b.txt filtered");
            Ok(())
        },
    },
    level4_nest: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir1)?;
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?;
            std::fs::write(dir1.join("b.rs"), "content")?;
            std::fs::write(dir2.join("c.txt"), "content2")?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: extension: &: size:",
        assert: |res, _dir| {
            let dir1_rs = res.results.iter().filter(|r| r.raw_repr().contains("dir1") && r.raw_repr().contains("rs")).count();
            let dir2_txt = res.results.iter().filter(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("txt")).count();
            assert_eq!(dir1_rs, 1);
            assert_eq!(dir2_txt, 1);
            Ok(())
        },
    },
    level3_agg_internal_filter: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            std::fs::create_dir_all(&dir1)?;
            std::fs::write(dir1.join("small.rs"), "12345")?;           // 5
            std::fs::write(dir1.join("large.rs"), "0123456789ABCDE")?; // 15
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: extension: &: sum(size: :> 10 & size:)",
        assert: |res, _dir| {
            let dir1_rs = res.results.iter()
                .find(|r| r.raw_repr().contains("dir1") && r.raw_repr().contains("rs"))
                .expect("dir1/rs");
            let val = get_nvalue_f64(dir1_rs).expect("nvalue");
            assert_eq!(val, 15.0, "only >10 bytes included: {}", val);
            Ok(())
        },
    },
    query_vs_calc_e2e: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), vec![0u8; 10])?;
            std::fs::write(dir.join("b.rs"), vec![0u8; 20])?;
            std::fs::write(dir.join("c.rs"), vec![0u8; 30])?;
            std::fs::write(dir.join("d.txt"), vec![0u8; 5])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "extension: &: (sum(size:) > (sum(size:) / 2))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results), "flat list");
            assert!(!res.results.is_empty(), "has results");
            Ok(())
        },
    },
    // ── outer-agg クエリ（scope_with_sum / scope_with_count） ──
    agg_over_nvalue_sum_count: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(docs.join("c.jpg"), "c")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: count(extension:jpg))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            assert_eq!(res.results.len(), 1);
            let val: f64 = res.results[0].raw_repr().parse().unwrap_or(-1.0);
            assert_eq!(val, 3.0, "scalar 3.0, got {}", val);
            Ok(())
        },
    },
    agg_over_nvalue_count: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(docs.join("c.jpg"), "c")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "count(parentdir: &: count(extension:jpg))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            assert_eq!(res.results.len(), 1);
            let val: f64 = res.results[0].raw_repr().parse().unwrap_or(-1.0);
            assert_eq!(val, 3.0, "src, docs and their parent: {}", val);
            Ok(())
        },
    },
    agg_over_nvalue_with_comparison: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(src.join("c.jpg"), "c")?;
            std::fs::write(docs.join("d.jpg"), "d")?;
            std::fs::write(docs.join("e.txt"), "e")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "count(parentdir: &: (count(extension:jpg) > 1))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            assert_eq!(res.results.len(), 1);
            let val: f64 = res.results[0].raw_repr().parse().unwrap_or(-1.0);
            assert_eq!(val, 1.0, "scalar 1.0, got {}", val);
            Ok(())
        },
    },
    agg_over_nvalue_sum_with_comparison: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(src.join("c.jpg"), "c")?;
            std::fs::write(docs.join("d.jpg"), "d")?;
            std::fs::write(docs.join("e.txt"), "e")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: (count(extension:jpg) > 1))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            assert_eq!(res.results.len(), 1);
            let val: f64 = res.results[0].raw_repr().parse().unwrap_or(-1.0);
            assert_eq!(val, 3.0, "scalar 3.0, got {}", val);
            Ok(())
        },
    },
    agg_calc_wrap: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(src.join("c.jpg"), "c")?;
            std::fs::write(docs.join("d.jpg"), "d")?;
            std::fs::write(docs.join("e.txt"), "e")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "100 - count(parentdir: &: (count(extension:jpg) > 1))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            assert_eq!(res.results.len(), 1);
            let val: f64 = res.results[0].raw_repr().parse().unwrap_or(-1.0);
            assert_eq!(val, 99.0, "99.0, got {}", val);
            Ok(())
        },
    },
    agg_sum_calc_wrap: {
        setup: |dir| {
            let src = dir.join("src");
            let docs = dir.join("docs");
            std::fs::create_dir_all(&src)?;
            std::fs::create_dir_all(&docs)?;
            std::fs::write(src.join("a.jpg"), "a")?;
            std::fs::write(src.join("b.jpg"), "b")?;
            std::fs::write(src.join("c.jpg"), "c")?;
            std::fs::write(docs.join("d.jpg"), "d")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: (count(extension:jpg) > 1)) * 2",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results));
            assert_eq!(res.results.len(), 1);
            let val: f64 = res.results[0].raw_repr().parse().unwrap_or(-1.0);
            assert_eq!(val, 6.0, "6.0, got {}", val);
            Ok(())
        },
    },
    // ── mixed-key（各オペランドに個別でpath注入） ──────────────
    mixed_key_calculation: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "rust")?;
            std::fs::write(dir1.join("b.rs"), "rust")?;
            std::fs::write(dir2.join("c.rs"), "rust")?;
            Ok(())
        },
        modify: None,
        format_query: scope_group_keys,
        query: "(parentdir: &: count()) + (extension: &: count())",
        assert: |res, _dir| {
            let dir1_group = res.results.iter()
                .find(|r| r.raw_repr().contains("dir1") && r.raw_repr().contains("rs"))
                .expect("(dir1, rs)");
            assert_eq!(get_nvalue_f64(dir1_group), Some(5.0), "dir1 nvalue=5");
            let dir2_group = res.results.iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("rs"))
                .expect("(dir2, rs)");
            assert_eq!(get_nvalue_f64(dir2_group), Some(4.0), "dir2 nvalue=4");
            Ok(())
        },
    },
    mixed_key_arithmetic_deepens_nest: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            std::fs::create_dir_all(&dir1)?;
            std::fs::write(dir1.join("a.rs"), "a")?; // 1 byte
            Ok(())
        },
        modify: None,
        format_query: scope_group_keys,
        query: "(parentdir: &: sum(size:)) + (extension: &: sum(size:))",
        assert: |res, _dir| {
            assert_eq!(res.results.len(), 1, "1 merged group");
            let group = &res.results[0];
            assert!(group.raw_repr().contains("rs"), "key has rs: {}", group.raw_repr());
            assert_eq!(get_nvalue_f64(group), Some(2.0), "1+1=2");
            Ok(())
        },
    },
    // ── unnest クエリ（scope_with_sum / scope_with_count） ────────
    unnest_sum_basic: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?;    // 7
            std::fs::write(dir1.join("b.rs"), "0123456789")?; // 10
            std::fs::write(dir2.join("c.rs"), "abcde")?;      // 5
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results), "projection");
            let dir1_r = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            let dir2_r = res.results.iter().find(|r| r.raw_repr().contains("dir2")).expect("dir2");
            assert_eq!(get_nvalue_f64(dir1_r), Some(17.0), "dir1 sum=17");
            assert_eq!(get_nvalue_f64(dir2_r), Some(5.0), "dir2 sum=5");
            Ok(())
        },
    },
    unnest_count_basic: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "x")?;
            std::fs::write(dir1.join("b.txt"), "y")?;
            std::fs::write(dir2.join("c.rs"), "z")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "count(parentdir: &: extension:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results), "projection");
            let dir1_r = res.results.iter().find(|r| r.raw_repr().contains("dir1")).expect("dir1");
            let dir2_r = res.results.iter().find(|r| r.raw_repr().contains("dir2")).expect("dir2");
            assert_eq!(get_nvalue_f64(dir1_r), Some(2.0), "dir1 count=2");
            assert_eq!(get_nvalue_f64(dir2_r), Some(1.0), "dir2 count=1");
            Ok(())
        },
    },
    unnest_deep: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?;    // 7
            std::fs::write(dir1.join("b.txt"), "0123456789")?; // 10
            std::fs::write(dir2.join("c.rs"), "abcde")?;      // 5
            std::fs::write(dir2.join("d.txt"), "xyz")?;        // 3
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: extension: &: size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results), "projection");
            assert_eq!(res.results.len(), 4, "4 groups");
            let find_nv = |pdir: &str, ext: &str| -> f64 {
                let g = res.results.iter()
                    .find(|r| r.raw_repr().contains(pdir) && r.raw_repr().contains(ext))
                    .unwrap_or_else(|| panic!("{}/{}", pdir, ext));
                get_nvalue_f64(g).expect("nvalue")
            };
            assert_eq!(find_nv("dir1", "rs"), 7.0);
            assert_eq!(find_nv("dir1", "txt"), 10.0);
            assert_eq!(find_nv("dir2", "rs"), 5.0);
            assert_eq!(find_nv("dir2", "txt"), 3.0);
            Ok(())
        },
    },
    unnest_regression_plain_agg: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), "content")?;    // 7
            std::fs::write(dir.join("b.rs"), "0123456789")?; // 10
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(extension:rs & size:)",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results), "scalar");
            assert_eq!(res.results[0].raw_repr(), "17B", "sum=17B");
            Ok(())
        },
    },
    unnest_regression_nvalue_agg: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "x")?;
            std::fs::write(dir1.join("b.rs"), "y")?;
            std::fs::write(dir2.join("c.rs"), "z")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: count())",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results), "scalar");
            let val: f64 = res.results[0].raw_repr().parse().expect("numeric");
            assert_eq!(val, 5.0, "sum of counts=5");
            Ok(())
        },
    },
    unnest_depth4_to_3: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?;    // 7
            std::fs::write(dir1.join("b.rs"), "0123456789")?; // 10
            std::fs::write(dir2.join("c.txt"), "abcde")?;     // 5
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: extension: &: filename: &: size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results), "projection");
            assert_eq!(res.results.len(), 3, "3 groups");
            let find_nv = |pdir: &str, ext: &str, fname: &str| -> f64 {
                let g = res.results.iter()
                    .find(|r| r.raw_repr().contains(pdir) && r.raw_repr().contains(ext) && r.raw_repr().contains(fname))
                    .unwrap_or_else(|| panic!("{}/{}/{}", pdir, ext, fname));
                get_nvalue_f64(g).expect("nvalue")
            };
            assert_eq!(find_nv("dir1", "rs", "a.rs"), 7.0);
            assert_eq!(find_nv("dir1", "rs", "b.rs"), 10.0);
            assert_eq!(find_nv("dir2", "txt", "c.txt"), 5.0);
            Ok(())
        },
    },
    unnest_multistage_4_to_0: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "content")?;    // 7
            std::fs::write(dir1.join("b.rs"), "0123456789")?; // 10
            std::fs::write(dir2.join("c.rs"), "abcde")?;      // 5
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(sum(parentdir: &: extension: &: size:))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results), "scalar");
            // raw_repr() is size-formatted; use value tag for numeric check
            let value_strs = res.results[0].get_all_values("value");
            let val: f64 = value_strs[0].parse().expect("numeric value tag");
            assert_eq!(val, 22.0, "22.0, got {}", val);
            Ok(())
        },
    },
    unnest_multistage_3_to_0: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir(&dir1)?;
            std::fs::create_dir(&dir2)?;
            std::fs::write(dir1.join("a.rs"), "x")?;
            std::fs::write(dir1.join("b.txt"), "y")?;
            std::fs::write(dir2.join("c.rs"), "z")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(count(parentdir: &: extension:))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results), "scalar");
            let val: f64 = res.results[0].raw_repr().parse().expect("numeric");
            assert_eq!(val, 3.0, "3.0, got {}", val);
            Ok(())
        },
    },
    unnest_multistage_with_context: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), "12345")?;            // 5
            std::fs::write(dir.join("b.txt"), "123456789012345")?; // 15
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "count(extension: &: parentdir: &: (sum(size:) > 10))",
        assert: |res, _dir| {
            assert!(!has_item_tags(&res.results), "scalar");
            let val: f64 = res.results[0].raw_repr().parse().expect("numeric");
            assert_eq!(val, 1.0, "1 valid group, got {}", val);
            Ok(())
        },
    },
    level3_arithmetic_add: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            std::fs::create_dir_all(&dir1)?;
            std::fs::write(dir1.join("a.rs"), "content")?; // size: 7

            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir2.join("b.rs"), "0123456789")?; // size: 10
            std::fs::write(dir2.join("c.rs"), "abcde")?; // size: 5
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (size: + 1)",
        assert: |res, _dir| {
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir1") && r.raw_repr().contains("8"))
                .expect("Should find dir1 8.0 result");

            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("11"))
                .expect("Should find dir2 11.0 result (b.rs)");
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("6"))
                .expect("Should find dir2 6.0 result (c.rs)");
            Ok(())
        },
    },
    level3_arithmetic_mul_size: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            std::fs::create_dir_all(&dir1)?;
            std::fs::write(dir1.join("a.rs"), "content")?; // size: 7

            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir2.join("b.rs"), "0123456789")?; // size: 10
            std::fs::write(dir2.join("c.rs"), "abcde")?; // size: 5
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "parentdir: &: (size: * 2)",
        assert: |res, _dir| {
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir1") && r.raw_repr().contains("14"))
                .expect("Should find dir1 14.0 result");
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("20"))
                .expect("Should find dir2 20.0 result");
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("10"))
                .expect("Should find dir2 10.0 result");
            Ok(())
        },
    },
    level3_arithmetic_width_height: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            std::fs::create_dir_all(&dir1)?;
            std::fs::write(dir1.join("a.rs"), "content")?; // size: 7

            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir2.join("b.rs"), "0123456789")?; // size: 10
            std::fs::write(dir2.join("c.rs"), "abcde")?; // size: 5
            Ok(())
        },
        tags: &[
            ("dir1/a.rs", "width:10 height:20"),
            ("dir2/b.rs", "width:15 height:30"),
            ("dir2/c.rs", "width:5 height:6"),
        ],
        format_query: default_scope,
        query: "parentdir: &: (width: * height:)",
        assert: |res, _dir| {
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir1") && r.raw_repr().contains("200"))
                .expect("Should find dir1 200.0 result");
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("450"))
                .expect("Should find dir2 450.0 result");
            res.results
                .iter()
                .find(|r| r.raw_repr().contains("dir2") && r.raw_repr().contains("30"))
                .expect("Should find dir2 30.0 result");
            Ok(())
        },
    },
    // ── Phase 0: ラベル集合演算 ───────────────────────────────────────────────
    // ケース① Proj & Proj → ラベル値積集合
    // 両タグに共通するラベル値 "one" のみが label_results に返る
    label_set_intersect_proj_proj: {
        setup: |dir| {
            // a.txt : cat:one, flavor:one → 積集合に入る
            // b.txt : cat:two            → cat のみ
            // c.txt : flavor:three       → flavor のみ
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:one"),
            ("b.txt", "cat:two"),
            ("c.txt", "flavor:three"),
        ],
        format_query: default_scope,
        query: "cat: & flavor:",
        assert: |res, _dir| {
            // 仕様: 共通プレフィックスなし → Lv.2 Projection (type_for_projection = Some)
            assert!(
                has_item_tags(&res.results),
                "Proj & Proj (different keys) should set type_for_projection (Lv.2 by spec)"
            );
            assert_eq!(
                res.results.len(),
                1,
                "Intersection should yield exactly 1 group ('one'), got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert_eq!(res.results[0].raw_repr(), "one");
            assert!(res.results[0].tags.entries.iter().any(|r| r.typed_tag.as_str().contains("a.txt")));
            let all_names: Vec<String> = res
                .results
                .iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(!all_names.iter().any(|n| n.contains("b.txt")));
            assert!(!all_names.iter().any(|n| n.contains("c.txt")));
            Ok(())
        },
    },
    // ケース② Proj | Proj → ラベル値和集合
    // 異なるタグ型のラベル値が混合した Projection が返る
    label_set_union_proj_proj: {
        setup: |dir| {
            // a.txt : tagX:alpha
            // b.txt : tagY:beta
            // c.txt : tagX:alpha, tagY:beta → 両グループに属する
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagX:alpha"),
            ("b.txt", "tagY:beta"),
            ("c.txt", "tagX:alpha tagY:beta"),
        ],
        format_query: default_scope,
        query: "tagX: | tagY:",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Proj | Proj (異なるキー) は Lv.2 混合 Projection → type_for_projection = Some"
            );
            assert_eq!(
                res.results.len(),
                2,
                "Union should yield 2 groups ('alpha' and 'beta'), got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            let alpha = res.results.iter().find(|r| r.raw_repr() == "alpha")
                .expect("Should have 'alpha' group");
            let beta  = res.results.iter().find(|r| r.raw_repr() == "beta")
                .expect("Should have 'beta' group");
            assert!(alpha.tags.entries.iter().any(|e| e.typed_tag.as_str().contains("a.txt")));
            assert!(alpha.tags.entries.iter().any(|e| e.typed_tag.as_str().contains("c.txt")));
            assert!(beta.tags.entries.iter().any(|e| e.typed_tag.as_str().contains("b.txt")));
            assert!(beta.tags.entries.iter().any(|e| e.typed_tag.as_str().contains("c.txt")));
            Ok(())
        },
    },
    // ケース③ Proj -: Proj → ラベル値差集合
    // 右辺 veggie: に存在する "apple" が除かれ、"banana" と "cherry" のみ返る
    label_set_except_proj_proj: {
        setup: |dir| {
            std::fs::write(dir.join("apple.txt"), "a")?;
            std::fs::write(dir.join("banana.txt"), "b")?;
            std::fs::write(dir.join("cherry.txt"), "c")?;
            std::fs::write(dir.join("also_apple.txt"), "d")?;
            Ok(())
        },
        tags: &[
            ("apple.txt", "fruit:apple"),
            ("banana.txt", "fruit:banana"),
            ("cherry.txt", "fruit:cherry"),
            ("also_apple.txt", "veggie:apple"),
        ],
        format_query: default_scope,
        query: "fruit: -: veggie:",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Proj -: Proj (左辺 Lv.2) は Lv.2 Projection → type_for_projection = Some"
            );
            assert_eq!(
                res.results.len(),
                2,
                "Except should yield 2 groups ('banana' and 'cherry'), got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert!(!res.results.iter().any(|g| g.raw_repr() == "apple"),
                "'apple' must be excluded");
            assert!(res.results.iter().any(|g| g.raw_repr() == "banana"));
            assert!(res.results.iter().any(|g| g.raw_repr() == "cherry"));
            Ok(())
        },
    },
    // ケース⑤ Nest 右辺への LabelSetOp 適用
    // parentdir: &: (tagA: | tagB:) → parentdir グループ内に tagA/tagB 混合サブラベル
    nest_right_side_label_set_op_union: {
        setup: |dir| {
            let dir_a = dir.join("dir_a");
            let dir_b = dir.join("dir_b");
            std::fs::create_dir_all(&dir_a)?;
            std::fs::create_dir_all(&dir_b)?;
            std::fs::write(dir_a.join("file1.txt"), "content")?;
            std::fs::write(dir_b.join("file2.txt"), "content")?;
            Ok(())
        },
        tags: &[
            ("dir_a/file1.txt", "tagA:x tagB:y"),
            ("dir_b/file2.txt", "tagA:p"),
        ],
        format_query: default_scope,
        query: "parentdir: &: (tagA: | tagB:)",
        assert: |res, dir| {
            assert!(has_item_tags(&res.results), "Should return Projection result");
            println!("nest_right_side_label_set_op_union results: {:#?}", res.results);
            let dir_a = dir.join("dir_a").to_string_lossy().into_owned();
            let dir_b = dir.join("dir_b").to_string_lossy().into_owned();
            let mut a_tags = vec![];
            let mut b_tags = vec![];
            for r in &res.results {
                let group = r.raw_repr();
                for e in &r.tags.entries {
                    let label_str = e.typed_tag.as_str();
                    let file_name = label_str.split('#').next().unwrap().to_string();
                    if group == dir_a {
                        a_tags.push(file_name);
                    } else if group == dir_b {
                        b_tags.push(file_name);
                    }
                }
            }
            a_tags.sort_unstable();
            b_tags.sort_unstable();

            assert_eq!(a_tags, vec!["file1.txt", "file1.txt"]);
            assert_eq!(b_tags, vec!["file2.txt"]);
            Ok(())
        },
    },
    // ケース⑥-A Unnest の And 透過（Issue #4）
    // sum(parentdir: &: size:) に inject_path_scope が適用されると
    // sum((parentdir: &: size:) & path:dir/*) になり、Unnest が機能するべき
    unnest_transparent_and_filter: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir1)?;
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir1.join("a.txt"), "0123456789")?;           // 10 bytes
            std::fs::write(dir1.join("b.txt"), "01234567890123456789")?;  // 20 bytes
            std::fs::write(dir2.join("c.txt"), "01234")?;                 // 5 bytes
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(parentdir: &: size:)",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "sum(Nest & path_filter) must Unnest and return Projection, not scalar"
            );
            let dir1_group = res.results.iter()
                .find(|r| r.raw_repr().contains("dir1"))
                .expect("Should have dir1 group");
            let dir2_group = res.results.iter()
                .find(|r| r.raw_repr().contains("dir2"))
                .expect("Should have dir2 group");
            assert_eq!(get_nvalue(dir1_group).as_deref(), Some("30"), "dir1 sum=30");
            assert_eq!(get_nvalue(dir2_group).as_deref(), Some("5"),  "dir2 sum=5");
            Ok(())
        },
    },
    // ケース⑧ Proj & Proj → 警告を生成する
    label_set_intersect_warns: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:one"),
            ("b.txt", "cat:two"),
        ],
        format_query: default_scope,
        query: "cat: & flavor:",
        assert_warnings: |warnings| {
            assert!(
                !warnings.is_empty(),
                "Proj & Proj should generate a warning"
            );
            assert!(
                warnings.iter().any(|w| w.0.contains("&:")),
                "Warning should suggest using '&:'"
            );
            Ok(())
        },
    },
    definition_count_in_nest_warns: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one"),
        ],
        format_query: default_scope,
        query: "cat: &: count(type:*)",
        assert_warnings: |warnings| {
            assert!(
                warnings.iter().any(|w| w.0.contains("count(type:)")),
                "count() over a definition reference inside a Nest should \
                 suggest count(type:), got: {:?}",
                warnings
            );
            Ok(())
        },
    },
    // ケース④-A Proj | TypedTag → Lv.1 フラットリスト
    // format_query で "dir_a" を絶対パスに置換してから隔離フィルタを付ける
    proj_or_typedtag_flat: {
        setup: |dir| {
            let dir_a = dir.join("dir_a");
            let dir_b = dir.join("dir_b");
            std::fs::create_dir_all(&dir_a)?;
            std::fs::create_dir_all(&dir_b)?;
            std::fs::write(dir_a.join("a.rs"), "x")?;
            std::fs::write(dir_a.join("b.txt"), "y")?;
            std::fs::write(dir_b.join("c.rs"), "z")?;
            Ok(())
        },
        modify: None,
        format_query: scope_path_from_dir,
        query: "extension: | path:dir_a/*",
        assert: |res, _dir| {
            assert!(
                !has_item_tags(&res.results),
                "Proj | TypedTag should return Lv.1 (flat list), not Lv.2 Projection"
            );
            // extension: が全3ファイルをカバーするため Union 結果は過不足なく3ファイル
            let mut filenames: Vec<_> = res.results.iter()
                .map(|r| {
                    let s = r.raw_repr();
                    std::path::Path::new(&s).file_name().unwrap_or_default().to_str().unwrap_or("").to_string()
                })
                .collect();
            filenames.sort_unstable();
            assert_eq!(
                filenames,
                vec!["a.rs", "b.txt", "c.rs"],
                "Proj | TypedTag flat results should contain exactly all 3 files"
            );
            Ok(())
        },
    },
    // ケース④-B Proj - TypedTag → Projection（アイテム除外後も Lv.2 維持）
    // format_query で "exclude" を絶対パスに置換してから隔離フィルタを付ける
    proj_minus_typedtag_keeps_projection: {
        setup: |dir| {
            let dir_include = dir.join("include");
            let dir_exclude = dir.join("exclude");
            std::fs::create_dir_all(&dir_include)?;
            std::fs::create_dir_all(&dir_exclude)?;
            std::fs::write(dir_include.join("a.rs"), "x")?;
            std::fs::write(dir_include.join("b.txt"), "y")?;
            std::fs::write(dir_exclude.join("c.rs"), "z")?;
            std::fs::write(dir_exclude.join("d.txt"), "w")?;
            Ok(())
        },
        modify: None,
        format_query: scope_path_from_dir,
        query: "extension: - path:exclude/*",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Proj - TypedTag should still return Projection (Lv.2)"
            );
            // rs グループ: include/a.rs のみ（exclude/c.rs は除外済み）
            let rs_group = res.results.iter().find(|r| r.raw_repr() == "rs").expect("'rs' group");
            assert!(
                rs_group.tags.entries.len() == 1
                    && rs_group.tags.entries.iter().any(|e| e.typed_tag.as_str().starts_with("a.rs")),
                "rs group must contain only a.rs, got: {:?}",
                rs_group.tags.entries.iter().map(|e| e.typed_tag.as_str()).collect::<Vec<_>>()
            );
            // txt グループ: include/b.txt のみ（exclude/d.txt は除外済み）
            let txt_group = res.results.iter().find(|r| r.raw_repr() == "txt").expect("'txt' group");
            assert!(
                txt_group.tags.entries.len() == 1
                    && txt_group.tags.entries.iter().any(|e| e.typed_tag.as_str().starts_with("b.txt")),
                "txt group must contain only b.txt, got: {:?}",
                txt_group.tags.entries.iter().map(|e| e.typed_tag.as_str()).collect::<Vec<_>>()
            );
            Ok(())
        },
    },
    // ケース⑦ LabelSetOp と TypedTag フィルタの And（build_pick_sql 経由）
    // (tagA: & tagB:) & grade:A → grade:A を持つアイテムのみ積集合に含まれる
    label_set_op_filter_context: {
        setup: |dir| {
            // a.txt : tagA:one, tagB:one, grade:A → 積集合かつフィルタ通過
            // b.txt : tagA:one, tagB:one          → 積集合だが grade:A なし → 除外
            // c.txt : tagA:two, grade:A           → 積集合に入らない（tagB なし）
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:one tagB:one grade:A"),
            ("b.txt", "tagA:one tagB:one"),
            ("c.txt", "tagA:two grade:A"),
        ],
        format_query: default_scope,
        query: "(tagA: & tagB:) & grade:A",
        assert: |res, _dir| {
            // grade:A で絞ると積集合のラベル "one" は a.txt のみになるべき
            assert_eq!(
                res.results.len(),
                1,
                "LabelSetOp & TypedTag should return 1 group ('one'), got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert_eq!(res.results[0].raw_repr(), "one");
            // a.txt が含まれる（grade:A あり）
            assert!(
                res.results[0].tags.entries.iter().any(|r| r.typed_tag.as_str().contains("a.txt")),
                "a.txt (grade:A) should be in the result"
            );
            // b.txt は除外される（grade:A なし）
            assert!(
                !res.results[0].tags.entries.iter().any(|r| r.typed_tag.as_str().contains("b.txt")),
                "b.txt (no grade:A) must not appear"
            );
            Ok(())
        },
    },
    // ケース⑥-B Unnest の And 透過（タグごとにフィルタ注入）
    // sum((parentdir: & path:filter) &: (size: & path:filter)) が Unnest される
    unnest_transparent_and_filter_per_tag: {
        setup: |dir| {
            let dir1 = dir.join("dir1");
            let dir2 = dir.join("dir2");
            std::fs::create_dir_all(&dir1)?;
            std::fs::create_dir_all(&dir2)?;
            std::fs::write(dir1.join("a.txt"), "0123456789")?;           // 10 bytes
            std::fs::write(dir1.join("b.txt"), "01234567890123456789")?;  // 20 bytes
            std::fs::write(dir2.join("c.txt"), "01234")?;                 // 5 bytes
            Ok(())
        },
        modify: None,
        format_query: |_q, dir| {
            let p = dir.to_string_lossy();
            format!("sum((parentdir: & path:{p}/*) &: (size: & path:{p}/*))")
        },
        query: "sum((parentdir: & path:dir/*) &: (size: & path:dir/*))",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "sum((parentdir: & filter) &: (size: & filter)) must return Projection"
            );
            let dir1_group = res.results.iter()
                .find(|r| r.raw_repr().contains("dir1"))
                .expect("Should have dir1 group");
            assert_eq!(
                get_nvalue(dir1_group).as_deref(),
                Some("30"),
                "dir1 size sum should be 30"
            );
            Ok(())
        },
    },
    // ── Nest × TypedTag 集合演算 ─────────────────────────────────────
    // Nest & TypedTag → Lv.3 維持（現状正しい、リグレッション確認）
    nest_and_typedtag_regression: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:sweet grade:A"), // grade:A あり → Nest 結果に残る
            ("b.txt", "cat:two flavor:bitter"),        // grade:A なし → 除外される
        ],
        format_query: default_scope,
        query: "(cat: &: flavor:) & grade:A",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Nest & TypedTag should maintain Nest structure (Lv.3)"
            );
            // a.txt の cat:one/flavor:sweet グループが存在する
            assert!(
                res.results.iter().any(|r| r.raw_repr().contains("one") || r.raw_repr().contains("sweet")),
                "cat:one/flavor:sweet group should exist, got: {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            // b.txt (grade:A なし) の cat:two/flavor:bitter グループは除外される
            assert!(
                !res.results.iter().any(|r| r.raw_repr().contains("two") || r.raw_repr().contains("bitter")),
                "cat:two/flavor:bitter group must be absent (no grade:A)"
            );
            Ok(())
        },
    },
    // Nest | TypedTag → Lv.1 フラット（Phase 5）
    nest_or_typedtag_flat: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:sweet"), // cat/flavor のみ
            ("b.txt", "grade:A"),              // grade:A のみ
            // c.txt: タグなし → どちらにも属さない
        ],
        format_query: default_scope,
        query: "(cat: &: flavor:) | grade:A",
        assert: |res, _dir| {
            assert!(
                !has_item_tags(&res.results),
                "Nest | TypedTag should flatten to Lv.1"
            );
            assert!(
                res.results.iter().any(|r| r.raw_repr().contains("a.txt")),
                "a.txt (cat/flavor) should appear in flat results"
            );
            assert!(
                res.results.iter().any(|r| r.raw_repr().contains("b.txt")),
                "b.txt (grade:A) should appear in flat results"
            );
            assert!(
                !res.results.iter().any(|r| r.raw_repr().contains("c.txt")),
                "c.txt (no tags) must NOT appear"
            );
            Ok(())
        },
    },
    // Nest - TypedTag → Lv.3 維持・grade:A アイテム除外（Phase 5）
    nest_minus_typedtag_filter: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:sweet"),         // grade:A なし → 除外されない
            ("b.txt", "cat:one flavor:sour grade:A"),  // grade:A あり → 除外される
            ("c.txt", "cat:two flavor:bitter"),        // grade:A なし → 除外されない
        ],
        format_query: default_scope,
        query: "(cat: &: flavor:) - grade:A",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Nest - TypedTag should maintain Nest structure (Lv.3)"
            );
            // b.txt (grade:A) の "one &: sour" グループが消える
            assert!(
                !res.results.iter().any(|r| r.raw_repr().contains("sour")),
                "flavor:sour group (b.txt, grade:A) must be excluded"
            );
            // a.txt の "one &: sweet" グループが残る
            assert!(
                res.results.iter().any(|r| r.raw_repr().contains("sweet")),
                "flavor:sweet group (a.txt, no grade:A) should remain"
            );
            // c.txt の "two &: bitter" グループが残る
            assert!(
                res.results.iter().any(|r| r.raw_repr().contains("bitter")),
                "flavor:bitter group (c.txt, no grade:A) should remain"
            );
            Ok(())
        },
    },
    // ── Nest × Projection 集合演算 ──────────────────────────────────
    // Proj & Nest → LabelSetOp Intersect（Phase 2）
    // tagA: と tagA:&:tagB: の積集合: tagB: を持つファイルのみ残る
    proj_and_nest_intersect: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1"), // tagA: & Nest 両方に属す
            ("b.txt", "tagA:y"),        // tagA: のみ（tagB: なし）→ Nest に非存在 → 除外
        ],
        format_query: default_scope,
        query: "tagA: & (tagA: &: tagB:)",
        assert: |res, _dir| {
            // 仕様: & 演算の結果は常に Projection → is_some()
            assert!(
                has_item_tags(&res.results),
                "Proj & Nest should produce LabelSetOp (with type_for_projection)"
            );
            let all_items: Vec<String> = res.results.iter().flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(
                !all_items.iter().any(|n| n.contains("b.txt")),
                "b.txt (tagA only, no tagB) must NOT appear in intersection"
            );
            Ok(())
        },
    },
    // Nest & Nest → LabelSetOp Intersect（Phase 2）
    // (tagA:&:tagB:) & (tagA:&:tagC:): 両 Nest に属すファイルのみ残る
    nest_and_nest_intersect: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1 tagC:red"), // 両 Nest に存在 → 積集合に残る
            ("b.txt", "tagA:x tagB:2"),          // tagC なし → 第2 Nest に非存在 → 除外
            ("c.txt", "tagA:y tagC:blue"),       // tagB なし → 第1 Nest に非存在 → 除外
        ],
        format_query: default_scope,
        query: "(tagA: &: tagB:) & (tagA: &: tagC:)",
        assert: |res, _dir| {
            // 仕様: & 演算の結果は常に Projection → is_some()
            assert!(
                has_item_tags(&res.results),
                "Nest & Nest should produce LabelSetOp (with type_for_projection)"
            );
            let all_items: Vec<String> = res.results.iter().flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(
                all_items.iter().any(|n| n.contains("a.txt")),
                "a.txt (in both nests) should appear in intersection result"
            );
            // b.txt は tagA:x を持ち、ラベル値 "x" は積集合に含まれる → 含まれる
            assert!(
                all_items.iter().any(|n| n.contains("b.txt")),
                "b.txt (has tagA:x in first Nest, label 'x' in intersection) should appear"
            );
            // c.txt は tagA:y を持ち、ラベル値 "y" は積集合に含まれない → 除外
            assert!(
                !all_items.iter().any(|n| n.contains("c.txt")),
                "c.txt (tagA:y not in label intersection) must NOT appear"
            );
            Ok(())
        },
    },
    // Nest{2keys} & Nest{3keys} → LabelSetOp Intersect
    // (tagA:&:tagB:) & (tagA:&:tagC:&:tagD:): 深さの異なる Nest の積集合
    nest2_and_nest3_intersect: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1 tagC:red tagD:alpha"), // 両 Nest に存在 → 積集合に残る
            ("b.txt", "tagA:x tagB:2"),                     // tagC/tagD なし → 第2 Nest に非存在 → 除外
            ("c.txt", "tagA:y tagC:blue tagD:beta"),        // tagB なし → 第1 Nest に非存在 → 除外
        ],
        format_query: default_scope,
        query: "(tagA: &: tagB:) & (tagA: &: tagC: &: tagD:)",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Nest2 & Nest3 should produce LabelSetOp (with type_for_projection)"
            );
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(
                all_items.iter().any(|n| n.contains("a.txt")),
                "a.txt (in both nests) should appear in intersection, got: {:?}", all_items
            );
            // b.txt は tagA:x を持ち、ラベル値 "x" は積集合に含まれる → 含まれる
            assert!(
                all_items.iter().any(|n| n.contains("b.txt")),
                "b.txt (has tagA:x, label 'x' in intersection) should appear, got: {:?}", all_items
            );
            // c.txt は tagA:y を持ち、ラベル値 "y" は積集合に含まれない → 除外
            assert!(
                !all_items.iter().any(|n| n.contains("c.txt")),
                "c.txt (tagA:y not in label intersection) must NOT appear"
            );
            Ok(())
        },
    },
    // extension: & size: → LabelSetOp Intersect（Phase 2 regression）
    // extension: が And([is_dir:false, Nest{ext}]) に展開されても積集合になることを確認
    // 仕様: extension ラベル値集合 {"rs","txt"} と size ラベル値集合 {100,200} は型違いで完全不一致
    //       → ラベル値積集合 = 空 → 空 Projection
    extension_and_size_intersect: {
        setup: |dir| {
            std::fs::write(dir.join("a.rs"), vec![0u8; 100])?;
            std::fs::write(dir.join("b.txt"), vec![0u8; 200])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "extension: & size:",
        assert: |res, _dir| {
            // 仕様: 共通プレフィックスなし、かつラベル値型不一致 → 空結果
            assert!(
                res.results.is_empty(),
                "extension: & size: label value sets are disjoint (string vs int) → empty result, got: {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            Ok(())
        },
    },
    // size: & size: → 同一キー Lv.2 & Lv.2 積集合（同一集合との積 = 全体）
    // 整数型ラベル (label_int) でも type_for_projection が Some になることを確認
    size_and_size_intersect: {
        setup: |dir| {
            std::fs::write(dir.join("small.txt"), vec![0u8; 10])?;
            std::fs::write(dir.join("large.txt"), vec![0u8; 200])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "size: & size:",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "size: & size: should produce Projection (with item: tags)"
            );
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(
                all_items.iter().any(|n| n.contains("small.txt")),
                "small.txt should appear in size: & size: result, got: {:?}", all_items
            );
            assert!(
                all_items.iter().any(|n| n.contains("large.txt")),
                "large.txt should appear in size: & size: result, got: {:?}", all_items
            );
            Ok(())
        },
    },
    // Proj | Nest → LabelSetOp Union（Phase 3）
    // tagA: | (tagA:&:tagB:): 両方の結果を合わせた和集合
    proj_or_nest: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x"),        // tagA のみ（tagB なし）→ tagA: に存在するが Nest には非存在
            ("b.txt", "tagA:y tagB:1"), // tagA + tagB → 両方に存在
        ],
        format_query: default_scope,
        query: "tagA: | (tagA: &: tagB:)",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Proj | Nest should produce LabelSetOp (with type_for_projection)"
            );
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(
                all_items.iter().any(|n| n.contains("a.txt")),
                "a.txt (tagA only) should appear in union"
            );
            assert!(
                all_items.iter().any(|n| n.contains("b.txt")),
                "b.txt (tagA+tagB) should appear in union"
            );
            Ok(())
        },
    },
    // Nest | Nest（異なるキー）→ Lv.1 フラット（Phase 3）
    // (cat: &: flavor:) | (shape: &: color:): キー構造が異なる → Lv.1 平坦化
    nest_or_nest_flat: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:sweet"),                        // 第1 Nest のみ
            ("b.txt", "shape:round color:red"),                       // 第2 Nest のみ
            ("c.txt", "cat:two flavor:bitter shape:square color:blue"), // 両 Nest に存在
        ],
        format_query: default_scope,
        query: "(cat: &: flavor:) | (shape: &: color:)",
        assert: |res, _dir| {
            assert!(
                !has_item_tags(&res.results),
                "Nest | Nest (Lv.3 異なるキー、共通プレフィックスなし) → Lv.1 フラット"
            );
            // LabelSetOp SQL はラベル値グループを返すため r.raw_repr() はラベル値
            // ファイルパスは各グループの entries に格納される
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(
                all_items.iter().any(|n| n.contains("a.txt")),
                "a.txt should appear in label group entries, got: {:?}", all_items
            );
            assert!(
                all_items.iter().any(|n| n.contains("b.txt")),
                "b.txt should appear in label group entries, got: {:?}", all_items
            );
            assert!(
                all_items.iter().any(|n| n.contains("c.txt")),
                "c.txt should appear in label group entries, got: {:?}", all_items
            );
            Ok(())
        },
    },
    // Proj -: Nest → LabelSetOp Except（Phase 4）
    // tagA: -: (tagA:&:tagB:): Nest に属すアイテムを Proj 結果から除外
    proj_minus_nest_except: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1"), // Nest に存在 → tagA: 結果から除外
            ("b.txt", "tagA:y"),        // tagB なし → Nest に非存在 → tagA: 結果に残る
        ],
        format_query: default_scope,
        query: "tagA: -: (tagA: &: tagB:)",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Proj -: Nest should produce LabelSetOp Except (with type_for_projection)"
            );
            // ラベルの確認（メイン）: "y" グループのみ残り "x" は除外される
            assert_eq!(
                res.results.len(), 1,
                "should have exactly 1 label group, got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert!(
                res.results.iter().any(|r| r.raw_repr() == "y"),
                "'y' label group must remain (b.txt has tagA:y, not in Nest)"
            );
            assert!(
                !res.results.iter().any(|r| r.raw_repr() == "x"),
                "'x' label group must be excluded (a.txt has tagA:x and is in Nest)"
            );
            // アイテムの確認（サブ）
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(all_items.iter().any(|n| n.contains("b.txt")), "b.txt must be in result");
            assert!(!all_items.iter().any(|n| n.contains("a.txt")), "a.txt must be excluded");
            Ok(())
        },
    },
    // Nest -: Proj → LabelSetOp Except（Phase 4）
    // (cat: &: flavor:) -: grade:: grade: を持つアイテムを Nest から除外
    nest_minus_proj_except: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "cat:one flavor:sweet"),         // grade: なし → Nest に残る
            ("b.txt", "cat:two flavor:bitter grade:A"), // grade: あり → grade: Proj に存在 → Nest から除外
        ],
        format_query: default_scope,
        query: "(cat: &: flavor:) -: grade:",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Nest -: Proj should produce LabelSetOp Except (with type_for_projection)"
            );
            // ラベルの確認（メイン）: "one" グループのみ残り "two" は除外される
            assert_eq!(
                res.results.len(), 1,
                "should have exactly 1 label group, got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert!(
                res.results.iter().any(|r| r.raw_repr() == "one"),
                "'one' label group must remain (a.txt has no grade:)"
            );
            assert!(
                !res.results.iter().any(|r| r.raw_repr() == "two"),
                "'two' label group must be excluded (b.txt has grade:A)"
            );
            // アイテムの確認（サブ）
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(all_items.iter().any(|n| n.contains("a.txt")), "a.txt must be in result");
            assert!(!all_items.iter().any(|n| n.contains("b.txt")), "b.txt must be excluded");
            Ok(())
        },
    },
    // Nest -: Nest → LabelSetOp Except（Phase 4）
    // (tagA:&:tagB:) -: (tagA:&:tagC:): 第2 Nest に属すアイテムを第1 Nest から除外
    nest_minus_nest_except: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1 tagC:red"), // 両 Nest に存在 → 第1 Nest から除外
            ("b.txt", "tagA:x tagB:2"),          // tagC なし → 第2 Nest に非存在 → 第1 Nest に残る
            ("c.txt", "tagA:y tagC:blue"),       // tagB なし → 第1 Nest に非存在 → 結果に影響なし
        ],
        format_query: default_scope,
        query: "(tagA: &: tagB:) -: (tagA: &: tagC:)",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Nest -: Nest should produce LabelSetOp Except (with type_for_projection)"
            );
            // ラベルの確認（メイン）: "x" グループのみ残る（a.txt が除外されても b.txt が "x" に残る）
            assert_eq!(
                res.results.len(), 1,
                "should have exactly 1 label group, got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert!(
                res.results.iter().any(|r| r.raw_repr() == "x"),
                "'x' label group must remain (b.txt has tagA:x and is only in Nest1)"
            );
            // アイテムの確認（サブ）
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(all_items.iter().any(|n| n.contains("b.txt")), "b.txt must be in result");
            assert!(!all_items.iter().any(|n| n.contains("a.txt")), "a.txt must be excluded");
            Ok(())
        },
    },
    // Lv.4 Nest -: Proj → LabelSetOp Except（Phase 4 深いネスト）
    // (tagA: &: tagB: &: tagC:) -: grade:: grade: を持つアイテムを Lv.4 Nest から除外
    nest_lv4_minus_proj_except: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1 tagC:red"),          // grade: なし → 残る
            ("b.txt", "tagA:x tagB:2 tagC:blue grade:A"), // grade: あり → 除外
            ("c.txt", "tagA:y tagB:3 tagC:green"),        // grade: なし → 残る
        ],
        format_query: default_scope,
        query: "(tagA: &: tagB: &: tagC:) -: grade:",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Lv.4 Nest -: Proj should produce LabelSetOp Except (with type_for_projection)"
            );
            // ラベルの確認（メイン）: "x"（a.txt のみ）と "y"（c.txt）が残る
            assert_eq!(
                res.results.len(), 2,
                "should have 2 label groups ('x' and 'y'), got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert!(res.results.iter().any(|r| r.raw_repr() == "x"), "'x' group must remain");
            assert!(res.results.iter().any(|r| r.raw_repr() == "y"), "'y' group must remain");
            // "x" グループに a.txt のみ（b.txt は grade: で除外）
            let x_group = res.results.iter().find(|r| r.raw_repr() == "x").unwrap();
            let x_items: Vec<_> = x_group.tags.entries.iter()
                .map(|e| e.typed_tag.as_str())
                .collect();
            assert!(x_items.iter().any(|n| n.contains("a.txt")), "a.txt must be in 'x' group");
            assert!(!x_items.iter().any(|n| n.contains("b.txt")), "b.txt must not be in 'x' group");
            Ok(())
        },
    },
    // Lv.4 Nest -: Lv.4 Nest → LabelSetOp Except（Phase 4 深いネスト同士）
    // (tagA: &: tagB: &: tagC:) -: (tagA: &: tagB: &: tagD:)
    nest_lv4_minus_nest_lv4_except: {
        setup: |dir| {
            std::fs::write(dir.join("a.txt"), "a")?;
            std::fs::write(dir.join("b.txt"), "b")?;
            std::fs::write(dir.join("c.txt"), "c")?;
            Ok(())
        },
        tags: &[
            ("a.txt", "tagA:x tagB:1 tagC:red tagD:alpha"), // 両 Nest に存在 → 除外
            ("b.txt", "tagA:x tagB:2 tagC:blue"),           // tagD なし → 第2 Nest に非存在 → 残る
            ("c.txt", "tagA:y tagB:3 tagD:beta"),           // tagC なし → 第1 Nest に非存在 → 結果に影響なし
        ],
        format_query: default_scope,
        query: "(tagA: &: tagB: &: tagC:) -: (tagA: &: tagB: &: tagD:)",
        assert: |res, _dir| {
            assert!(
                has_item_tags(&res.results),
                "Lv.4 Nest -: Lv.4 Nest should produce LabelSetOp Except (with type_for_projection)"
            );
            // ラベルの確認（メイン）: "x" グループのみ（b.txt）
            assert_eq!(
                res.results.len(), 1,
                "should have exactly 1 label group, got {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>()
            );
            assert!(res.results.iter().any(|r| r.raw_repr() == "x"), "'x' group must remain");
            // アイテムの確認（サブ）
            let all_items: Vec<String> = res.results.iter()
                .flat_map(|r| r.tags.entries.iter().map(|e| e.typed_tag.as_str().to_string()))
                .collect();
            assert!(all_items.iter().any(|n| n.contains("b.txt")), "b.txt must be in result");
            assert!(!all_items.iter().any(|n| n.contains("a.txt")), "a.txt must be excluded");
            Ok(())
        },
    },
    unnest_with_filter: {
        setup: |dir| {
            // a.rs(7), b.rs(10) → rs: sum=17
            // c.txt(5) → txt: sum=5
            std::fs::write(dir.join("a.rs"), "content")?;
            std::fs::write(dir.join("b.rs"), "0123456789")?;
            std::fs::write(dir.join("c.txt"), "abcde")?;
            Ok(())
        },
        modify: None,
        format_query: inject_path_scope,
        query: "sum(extension: &: size:)",
        assert: |res, _dir| {
            assert!(has_item_tags(&res.results), "Should return projection result");
            let rs_group = res.results.iter().find(|r| r.raw_repr().contains("rs")).expect("rs group");
            let txt_group = res.results.iter().find(|r| r.raw_repr().contains("txt")).expect("txt group");
            assert_eq!(get_nvalue_f64(rs_group), Some(17.0));
            assert_eq!(get_nvalue_f64(txt_group), Some(5.0));
            Ok(())
        },
    },
    // Issue 1: nvalue なし Nest への比較は最後のキーが比較値として機能する
    // nvalue は「最後のキー」を明示的に上書きするもの。nvalue がなければ最後のキーを直接使う。
    // 修正前は "Comparison on Nest without nvalue is not supported" エラーになる
    nest_no_nvalue_comparison_last_key: {
        setup: |dir| {
            let big = dir.join("big");
            let small = dir.join("small");
            std::fs::create_dir_all(&big)?;
            std::fs::create_dir_all(&small)?;
            std::fs::write(big.join("large.txt"), vec![0u8; 200])?;
            std::fs::write(small.join("tiny.txt"), vec![0u8; 10])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "(parentdir: &: size:) :> 100",
        assert: |res, _dir| {
            // NestMatch はファイルアイテムを返す（nvalue タグなし）
            assert!(!has_item_tags(&res.results));
            let names: Vec<_> = res.results.iter().map(|r| r.raw_repr()).collect();
            assert!(
                names.iter().any(|n| n.contains("large.txt")),
                "large.txt (200B) should be included: {:?}", names
            );
            assert!(
                !names.iter().any(|n| n.contains("tiny.txt")),
                "tiny.txt (10B) should be excluded: {:?}", names
            );
            Ok(())
        },
    },
    // item_references アイテムに rank を付けて rank: projection で検索したとき重複しないことを確認。
    // OneView は item_references を Name/ItemKind/Content に unpivot するため、修正前は
    // all_hits で同一 item_id が3重に返っていた。
    rank_projection_no_duplicate_items: {
        setup: |_dir| Ok(()),
        modify: Some(|store, registry, _dir| {
            let id = tagging::add_item(store, registry, "tag", "rank_projection_no_duplicate_items")?;
            ttfm::rank::set_rank_by_id(
                store,
                registry,
                id,
                ttfm::types::ItemKind::Tag,
                50,
            )
        }),
        format_query: |q, _dir| format!("({}) & tag:\"rank_projection_no_duplicate_items\"", q),
        query: "rank:",
        assert: |res, _dir| {
            assert_eq!(res.results.len(), 1, "should be exactly 1 rank group: {:?}",
                res.results.iter().map(|r| r.raw_repr()).collect::<Vec<_>>());
            let group = &res.results[0];
            let item_vals: Vec<String> = group.tags.entries.iter()
                .filter(|e| e.typed_tag.tag_type() == ttfm::types::TagType::from("item"))
                .map(|e| e.typed_tag.value().as_display_name())
                .collect();
            assert_eq!(item_vals.len(), 1,
                "rank=50 group must have exactly 1 item (no duplicates), got: {:?}", item_vals);
            Ok(())
        },
    },
    scalar_left_label_comparison_unparenthesized_nest_right: {
        setup: |dir| {
            let sub = dir.join("sub");
            std::fs::create_dir_all(&sub)?;
            std::fs::write(dir.join("small.rs"), vec![0u8; 100])?;
            std::fs::write(dir.join("big.rs"), vec![0u8; 60000])?;
            std::fs::write(sub.join("big.txt"), vec![0u8; 60000])?;
            Ok(())
        },
        modify: None,
        format_query: default_scope,
        query: "50KB :< extension: &: size:",
        assert: |res, _dir| {
            let mut names: Vec<String> = res
                .results
                .iter()
                .flat_map(|r| r.get_all_values("filename"))
                .collect();
            names.sort();
            assert_eq!(names, ["big.rs", "big.txt"]);
            Ok(())
        },
    },
}

// ──────────────────────────────────────────────
// Phase 1: パース
// ──────────────────────────────────────────────

#[test]
fn test_nest_parse_basic() {
    let node = ttfm::query::parse_nowarn("extension: &: parentdir:").unwrap();
    if let ttfm::query::QueryNode::Nest(nest) = &node {
        assert!(
            matches!(
                nest.left.as_deref(),
                Some(ttfm::query::QueryNode::Nest(n)) if n.left.is_none()
            ),
            "left=Projection"
        );
        assert!(
            matches!(nest.right, ttfm::query::Operand::TypeRef(_)),
            "right=TypeRef"
        );
    } else {
        panic!("Expected Nest, got {:?}", node);
    }
}

#[test]
fn test_nest_parse_chain() {
    let node =
        ttfm::query::parse_nowarn("extension: &: parentdir: &: name:").unwrap();
    if let ttfm::query::QueryNode::Nest(outer) = &node {
        assert!(
            matches!(
                outer.left.as_deref(),
                Some(ttfm::query::QueryNode::Nest(_))
            ),
            "left=Nest"
        );
        assert!(
            matches!(outer.right, ttfm::query::Operand::TypeRef(_)),
            "right=TypeRef"
        );
    } else {
        panic!("Expected Nest, got {:?}", node);
    }
}

#[test]
fn test_nest_priority_over_and() {
    let node =
        ttfm::query::parse_nowarn("extension: &: parentdir: & extension:rs")
            .unwrap();
    assert!(
        matches!(node, ttfm::query::QueryNode::And(_)),
        "top-level And, got {:?}",
        node
    );
}

#[test]
fn test_nest_parse_with_aggregation() {
    let node = ttfm::query::parse_nowarn("parentdir: &: count(extension:jpg)")
        .unwrap();
    if let ttfm::query::QueryNode::Nest(nest) = &node {
        assert!(
            matches!(nest.right, ttfm::query::Operand::Aggregation(_)),
            "right=Aggregation"
        );
    } else {
        panic!("Expected Nest, got {:?}", node);
    }
}

// ──────────────────────────────────────────────
// Phase 2: 論理解決
// ──────────────────────────────────────────────

#[test]
fn test_nest_left_must_be_projection() {
    let result = ttfm::query::lens_resolver::Resolver::new_nowarn(
        "extension:rs &: name:",
        &TagRegistry::with_standard(),
    );
    assert!(result.is_err(), "non-projection left should fail");
}

// ──────────────────────────────────────────────
// Phase 3: 物理解決
// ──────────────────────────────────────────────

#[test]
fn test_nest_resolves_to_projection_with_nvalue() {
    let resolver = ttfm::query::lens_resolver::Resolver::new_nowarn(
        "parentdir: &: count(extension:jpg)",
        &TagRegistry::with_standard(),
    )
    .unwrap();
    assert!(resolver.get_projection().is_some());
    assert!(resolver.get_nvalue().is_some());
}

#[test]
fn test_nest_resolves_sum_nvalue() {
    let resolver = ttfm::query::lens_resolver::Resolver::new_nowarn(
        "parentdir: &: sum(size:)",
        &TagRegistry::with_standard(),
    )
    .unwrap();
    assert!(resolver.get_projection().is_some());
    assert!(resolver.get_nvalue().is_some());
}

#[test]
fn test_plain_projection_no_nvalue() {
    let resolver = ttfm::query::lens_resolver::Resolver::new_nowarn(
        "extension:",
        &TagRegistry::with_standard(),
    )
    .unwrap();
    assert!(resolver.get_projection().is_some());
    assert!(
        resolver.get_nvalue().is_none(),
        "plain projection has no nvalue"
    );
}

// ──────────────────────────────────────────────
// エラーケース
// ──────────────────────────────────────────────

#[test]
fn test_nest_error_typed_tag_left() {
    assert!(ttfm::query::lens_resolver::Resolver::new_nowarn(
        "extension:rs &: count(*:*)",
        &TagRegistry::with_standard()
    )
    .is_err());
}

#[test]
fn test_nest_error_aggregation_left() {
    assert!(ttfm::query::lens_resolver::Resolver::new_nowarn(
        "count(*:*) &: extension:",
        &TagRegistry::with_standard()
    )
    .is_err());
}

#[test]
fn test_nest_error_comparison_left() {
    assert!(ttfm::query::lens_resolver::Resolver::new_nowarn(
        "(size: > 100) &: extension:",
        &TagRegistry::with_standard()
    )
    .is_err());
}

#[test]
fn test_nest_right_comparison_resolves() {
    let resolver = ttfm::query::lens_resolver::Resolver::new_nowarn(
        "parentdir: &: (count(extension:jpg) > 1)",
        &TagRegistry::with_standard(),
    )
    .unwrap();
    assert!(resolver.get_projection().is_some());
    assert!(resolver.get_nvalue().is_some());
    assert!(resolver.get_nvalue_condition().is_some());
}

// ──────────────────────────────────────────────
// 解決レベルのパターン確認
// ──────────────────────────────────────────────

#[test]
fn test_nest_resolver_all_aggregations() {
    let queries = [
        "parentdir: &: count(extension:rs)",
        "parentdir: &: sum(size:)",
        "parentdir: &: max(size:)",
        "parentdir: &: min(size:)",
        "parentdir: &: avg(size:)",
        "parentdir: &: count(*:*)",
        "extension: &: count(*:*)",
        "extension: &: sum(size:)",
        "extension: &: max(size:)",
        "extension: &: min(size:)",
        "extension: &: avg(size:)",
        "filename: &: count(*:*)",
        "filename: &: sum(size:)",
    ];
    for query in &queries {
        let result = ttfm::query::lens_resolver::Resolver::new_nowarn(
            query,
            &TagRegistry::with_standard(),
        );
        assert!(
            result.is_ok(),
            "'{}' should resolve: {}",
            query,
            result.err().map(|e| e.to_string()).unwrap_or_default()
        );
        let resolver = result.unwrap();
        assert!(
            resolver.get_projection().is_some(),
            "'{}' has projection",
            query
        );
        assert!(resolver.get_nvalue().is_some(), "'{}' has nvalue", query);
    }
}

#[test]
fn test_nest_scalar_right_resolves() {
    let resolver = ttfm::query::lens_resolver::Resolver::new_nowarn(
        "parentdir: &: 100",
        &TagRegistry::with_standard(),
    )
    .unwrap();
    assert!(resolver.get_projection().is_some());
    assert!(resolver.get_nvalue().is_some());
}

#[test]
fn test_nest_comparison_resolver_patterns() {
    let queries = [
        "parentdir: &: (count(extension:rs) > 1)",
        "parentdir: &: (sum(size:) > 100)",
        "parentdir: &: (max(size:) > 500)",
        "parentdir: &: (min(size:) > 10)",
        "parentdir: &: (avg(size:) > 50)",
        "extension: &: (count(*:*) > 2)",
    ];
    for query in &queries {
        let result = ttfm::query::lens_resolver::Resolver::new_nowarn(
            query,
            &TagRegistry::with_standard(),
        );
        assert!(
            result.is_ok(),
            "'{}': {}",
            query,
            result.err().map(|e| e.to_string()).unwrap_or_default()
        );
        let resolver = result.unwrap();
        assert!(
            resolver.get_projection().is_some(),
            "'{}' has projection",
            query
        );
        assert!(resolver.get_nvalue().is_some(), "'{}' has nvalue", query);
        assert!(
            resolver.get_nvalue_condition().is_some(),
            "'{}' has nvalue_condition",
            query
        );
    }
}

#[test]
fn test_nest_query_vs_calc_resolves() {
    let queries = [
        "extension: &: (sum(size:) > (sum(size:) / 2))",
        "parentdir: &: (sum(size:) > (sum(size:) / 2))",
        "parentdir: &: (avg(size:) > (sum(size:) / count()))",
    ];
    for query in &queries {
        let result = ttfm::query::lens_resolver::Resolver::new_nowarn(
            query,
            &TagRegistry::with_standard(),
        );
        assert!(
            result.is_ok(),
            "'{}': {}",
            query,
            result.err().map(|e| e.to_string()).unwrap_or_default()
        );
    }
}

/// スコープなしで `parentdir: &: extension:` を実行する。
/// Bug 1 が存在する場合はここで panic する。
#[test]
fn test_nest_proj_proj_no_scope() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let dir1 = root.join("dir1");
    let dir2 = root.join("dir2");
    std::fs::create_dir_all(&dir1)?;
    std::fs::create_dir_all(&dir2)?;
    std::fs::write(dir1.join("a.rs"), "hello")?;
    std::fs::write(dir1.join("b.txt"), "world")?;
    std::fs::write(dir2.join("c.rs"), "foo")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "parentdir: &: extension:",
        ttfm::SearchOptions::default(),
    )?;
    assert!(!res.results.is_empty());
    Ok(())
}

/// スコープなしで `parentdir: &: (size: * 2)` を実行する。
/// Bug 1 が存在する場合はここで panic する。
#[test]
fn test_nest_proj_calc_no_scope() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let dir1 = root.join("dir1");
    std::fs::create_dir_all(&dir1)?;
    std::fs::write(dir1.join("a.rs"), "hello")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "parentdir: &: (size: * 2)",
        ttfm::SearchOptions::default(),
    )?;
    assert!(!res.results.is_empty());
    Ok(())
}

/// `type: & parentdir:` を実行する。
/// Bug 2 が存在する場合は "cannot determine label type from operand 0" エラーになる。
#[test]
fn test_label_set_op_column_storage() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let dir1 = root.join("dir1");
    let dir2 = root.join("dir2");
    std::fs::create_dir_all(&dir1)?;
    std::fs::create_dir_all(&dir2)?;
    std::fs::write(dir1.join("a.rs"), "hello")?;
    std::fs::write(dir1.join("b.txt"), "world")?;
    std::fs::write(dir2.join("c.rs"), "foo")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    // type: の値（タグタイプ名）と parentdir: の値（パス）は交わらないため空
    let res = search::search_nowarn(
        &store,
        &registry,
        "type: & parentdir:",
        ttfm::SearchOptions::default(),
    )?;
    assert!(res.results.is_empty(), "type: & parentdir: should be empty");

    // type: | extension: は Union。type ラベル値と extension ラベル値の両方が返るため非空
    let res = search::search_nowarn(
        &store,
        &registry,
        "type: | extension:",
        ttfm::SearchOptions::default(),
    )?;
    assert!(
        !res.results.is_empty(),
        "type: | extension: should return labels from both"
    );

    Ok(())
}

#[test]
fn test_nest_label_grouping_sum_size() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let app1 = root.join("projects/app1/src");
    let app2 = root.join("projects/app2");
    let docs = root.join("docs");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&app2)?;
    std::fs::create_dir_all(&docs)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(root.join("projects/app1/Cargo.toml"), "[package]")?;
    std::fs::write(app2.join("index.js"), "console.log();")?;
    std::fs::write(docs.join("readme.md"), "# Hello")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "path:/projects/*/: &: sum(size:)",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(res.results.len(), 2, "Should group into app1 and app2");
    for item in &res.results {
        assert_eq!(
            item.representative.tags.first().map(|t| t.tag_type()),
            Some(ttfm::types::TagType::from("path")),
            "Representative tag type must be 'path'"
        );
    }
    Ok(())
}

#[test]
fn test_nest_label_grouping_commutative_and_composition() -> anyhow::Result<()>
{
    let dir = tempdir()?;
    let root = dir.path();
    let app1 = root.join("projects/app1");
    let app2 = root.join("projects/app2");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&app2)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(app1.join("Cargo.toml"), "[package]")?;
    std::fs::write(app2.join("index.js"), "console.log();")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res1 = search::search_nowarn(
        &store,
        &registry,
        "(path:/projects/*/: & extension:rs) &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(res1.results.len(), 1, "Only app1 has .rs files");

    let res2 = search::search_nowarn(
        &store,
        &registry,
        "(extension:rs & path:/projects/*/:) &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(
        res2.results.len(),
        1,
        "Commutative order should yield same result"
    );

    Ok(())
}

#[test]
fn test_nest_label_grouping_anchored_and_quoted_pattern() -> anyhow::Result<()>
{
    let dir = tempdir()?;
    let root = dir.path();
    let app1 = root.join("projects/app1");
    let other = root.join("other/projects/app2");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&other)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(other.join("index.js"), "console.log();")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res1 = search::search_nowarn(
        &store,
        &registry,
        &format!("path:^{}/projects/*/: &: count()", root.display()),
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(
        res1.results.len(),
        1,
        "Only root /projects should match anchored pattern"
    );

    let res2 = search::search_nowarn(
        &store,
        &registry,
        &format!("path:\"^{}/projects/*/\": &: count()", root.display()),
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(
        res2.results.len(),
        1,
        "Quoted pattern should match anchored pattern"
    );

    Ok(())
}

#[test]
fn test_nest_label_grouping_unmatched_rows_excluded() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let docs = root.join("docs");
    std::fs::create_dir_all(&docs)?;
    std::fs::write(docs.join("readme.md"), "# Hello")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "path:/nonexistent/*/: &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(res.results.len(), 0, "Unmatched rows must be excluded");

    Ok(())
}

#[test]
fn test_nest_label_grouping_multi_key() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let app1 = root.join("projects/app1");
    let app2 = root.join("projects/app2");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&app2)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(app1.join("lib.rs"), "pub fn f() {}")?;
    std::fs::write(app2.join("index.js"), "console.log();")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "(path:/projects/*/: &: extension:) &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(res.results.len(), 2, "app1:rs and app2:js");

    Ok(())
}

#[test]
fn test_nest_label_grouping_count_typed() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let app1 = root.join("projects/app1");
    let app2 = root.join("projects/app2");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&app2)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(app1.join("lib.rs"), "pub fn f() {}")?;
    std::fs::write(app2.join("index.js"), "console.log();")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "path:/projects/*/: &: count(size:)",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(
        res.results.len(),
        2,
        "app1 and app2 groups with count(size:)"
    );

    Ok(())
}

#[test]
fn test_nest_label_grouping_multi_key_comparison() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let app1 = root.join("projects/app1");
    let app2 = root.join("projects/app2");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&app2)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(app1.join("lib.rs"), "pub fn f() {}")?;
    std::fs::write(app2.join("index.js"), "console.log();")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "(path:/projects/*/: &: extension:) &: count() > 0",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(
        res.results.len(),
        3,
        "3 files matched (main.rs, lib.rs, index.js)"
    );

    Ok(())
}

#[test]
fn test_nest_label_grouping_scalar_comparison() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let app1 = root.join("projects/app1");
    let app2 = root.join("projects/app2");
    std::fs::create_dir_all(&app1)?;
    std::fs::create_dir_all(&app2)?;
    std::fs::write(app1.join("main.rs"), "fn main() {}")?;
    std::fs::write(app1.join("lib.rs"), "pub fn f() {}")?;
    std::fs::write(app2.join("index.js"), "console.log();")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "path:/projects/*/: &: count() > 1",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(
        res.results.len(),
        2,
        "Only app1 files (main.rs, lib.rs) match count > 1"
    );

    Ok(())
}

#[test]
fn test_label_grouping_on_user_defined_tag() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    std::fs::write(root.join("a.txt"), "a")?;
    std::fs::write(root.join("b.txt"), "b")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("project:alpha_1"),
        },
        ttfm::edit::WriteOptions::default(),
        &mut Vec::new(),
    )?;
    ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "filename:b.txt",
            edit_query: Some("project:alpha_2"),
        },
        ttfm::edit::WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let res = search::search_nowarn(
        &store,
        &registry,
        "project:*alpha*: &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert!(
        !res.results.is_empty(),
        "LabelGrouping on user-defined tag must succeed"
    );

    Ok(())
}

#[test]
fn test_label_grouping_boundary_wildcards() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    std::fs::write(root.join("a.txt"), "a")?;
    std::fs::write(root.join("b.txt"), "b")?;

    let registry = ttfm::tag::TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "filename:a.txt",
            edit_query: Some("project:alpha_1"),
        },
        ttfm::edit::WriteOptions::default(),
        &mut Vec::new(),
    )?;
    ttfm::edit::edit(
        &store,
        &registry,
        ttfm::edit::EditOp::Tag {
            search_query: "filename:b.txt",
            edit_query: Some("project:alpha_2"),
        },
        ttfm::edit::WriteOptions::default(),
        &mut Vec::new(),
    )?;

    let res_wildcard_all = search::search_nowarn(
        &store,
        &registry,
        "project:*: &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(res_wildcard_all.results.len(), 2);

    let res_trailing_wildcard = search::search_nowarn(
        &store,
        &registry,
        "project:alpha*: &: count()",
        ttfm::SearchOptions::default(),
    )?;
    assert_eq!(res_trailing_wildcard.results.len(), 2);

    Ok(())
}

#[test]
fn test_nest_rightmost_mtime_comparison_sieves_per_item() -> anyhow::Result<()>
{
    let dir = tempdir()?;
    let root = dir.path();
    for (name, unix) in [
        ("old.rs", 1_577_836_800),
        ("new.rs", 1_767_225_600),
        ("new.txt", 1_767_225_600),
    ] {
        let path = root.join(name);
        std::fs::write(&path, "")?;
        filetime::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(unix, 0),
        )?;
    }

    let registry = TagRegistry::with_standard();
    let store = ttfm::db::Store::open(&root.join(".ttfm/db"))?;
    ttfm::indexing::Indexer::new(&store, &registry).initialize_tables()?;
    ttfm::indexing::Indexer::new(&store, &registry)
        .run_single(root, None, false)?;

    let sorted_names = |query: &str| -> anyhow::Result<Vec<String>> {
        let res = search::search_nowarn(
            &store,
            &registry,
            query,
            ttfm::SearchOptions::default(),
        )?;
        let mut names: Vec<String> =
            res.results.iter().map(|r| r.raw_repr()).collect();
        names.sort();
        Ok(names)
    };

    assert_eq!(
        sorted_names(r#"extension: &: mtime: :> "2025-01-01""#)?,
        ["new.rs", "new.txt"]
    );
    assert_eq!(
        sorted_names(r#"extension: &: mtime: :< "2025-01-01""#)?,
        ["old.rs"]
    );
    Ok(())
}

fn nest_rows(
    store: &ttfm::db::Store,
    registry: &TagRegistry,
    query: &str,
) -> anyhow::Result<Vec<String>> {
    let res = search::search_nowarn(
        store,
        registry,
        query,
        ttfm::SearchOptions::default(),
    )?;
    let mut rows: Vec<String> = res
        .results
        .iter()
        .map(|r| match get_nvalue(r) {
            Some(nv) => format!("{} = {nv}", r.raw_repr()),
            None => r.raw_repr(),
        })
        .collect();
    rows.sort();
    Ok(rows)
}

fn items_holding_several_values() -> &'static super::SharedFixture {
    static FIXTURE: std::sync::OnceLock<super::SharedFixture> =
        std::sync::OnceLock::new();
    FIXTURE.get_or_init(|| {
        let root = tempdir().unwrap();
        let file = |name: &str| root.path().join(name);
        let registry = TagRegistry::with_standard();
        let store = ttfm::db::Store::open(&file(".ttfm/db")).unwrap();
        ttfm::indexing::Indexer::new(&store, &registry)
            .initialize_tables()
            .unwrap();
        std::fs::write(file("one.md"), "1").unwrap();
        std::fs::write(file("two.md"), "22").unwrap();
        std::fs::write(file("three.rs"), "333").unwrap();
        std::fs::write(file("linked.log"), "4444").unwrap();
        std::fs::hard_link(file("linked.log"), file("twin.log")).unwrap();
        ttfm::indexing::Indexer::new(&store, &registry)
            .run_single(root.path(), None, false)
            .unwrap();
        for (name, tags) in [
            (
                "one.md",
                "p:A p:B q:1 q:2 g:\"u/1\" g:\"u/2\" g:\"v/1\" s:3 r:10",
            ),
            ("two.md", "p:A q:1 s:4 r:20"),
            ("three.rs", "p:B p:C"),
        ] {
            super::tag(&store, &registry, &format!("filename:{name}"), tags)
                .unwrap();
        }
        super::SharedFixture {
            root,
            store: std::sync::Mutex::new(store),
            registry,
        }
    })
}

fn assert_nest_rows(cases: &[(&str, &[&str])]) {
    let (store, registry) = items_holding_several_values().connect();
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(query, expected)| {
            match nest_rows(&store, registry, query) {
                Ok(rows) if rows == *expected => None,
                Ok(rows) => Some(format!(
                    "{query}\n   got  {rows:?}\n   want {expected:?}"
                )),
                Err(e) => Some(format!("{query}\n   error {e:#}")),
            }
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn nest_puts_an_item_into_the_group_of_each_of_its_values() {
    assert_nest_rows(&[
        ("p: &: q:", &["A &: 1", "A &: 2", "B &: 1", "B &: 2"]),
        (
            "p: &: q: &: count()",
            &["A &: 1 = 2", "A &: 2 = 1", "B &: 1 = 1", "B &: 2 = 1"],
        ),
        (
            "extension: &: p: &: count()",
            &["md &: A = 2", "md &: B = 1", "rs &: B = 1", "rs &: C = 1"],
        ),
        (
            "p: &: extension: &: sum(size:)",
            &["A &: md = 3", "B &: md = 1", "B &: rs = 3", "C &: rs = 3"],
        ),
        (
            "p: &: q: &: extension:",
            &[
                "A &: 1 &: md",
                "A &: 2 &: md",
                "B &: 1 &: md",
                "B &: 2 &: md",
            ],
        ),
        (
            "(p: & q:1) &: extension: &: count()",
            &["A &: md = 2", "B &: md = 1"],
        ),
        (
            "(p: &: extension:) & (p:A | p:C)",
            &["A &: md", "B &: md", "B &: rs", "C &: rs"],
        ),
        (
            "g:^*/: &: extension: &: count()",
            &["u/ &: md = 1", "v/ &: md = 1"],
        ),
        (
            "(p: &: extension: &: count() :> 1) & (p: &: extension: &: sum(size:) :> 2)",
            &["one.md", "two.md"],
        ),
        ("count(p: &: extension:)", &["A = 1", "B = 2", "C = 1"]),
        ("p: &: (q: * r:)", &["A &: 10", "A &: 20", "B &: 10", "B &: 20"]),
        ("p: &: (q: * r:) &: count()", &["A &: 10 = 1", "A &: 20 = 2", "B &: 10 = 1", "B &: 20 = 1"]),
        ("p: &: (s: - avg(s:))", &["A &: -0.5", "A &: 0.5", "B &: -0.5"]),
    ]);
}

#[test]
fn aggregation_uses_every_value_of_every_item() {
    assert_nest_rows(&[
        ("sum(q:)", &["4"]),
        ("max(q:)", &["2"]),
        ("avg(q:) > 1.33", &["TRUE"]),
        ("count(q:)", &["2"]),
        ("sum(p:B & q:)", &["3"]),
        ("sum(is_dir:false & size:)", &["10B"]),
        ("sum(q: * 2)", &["8"]),
        ("sum(s: * r:)", &["110"]),
        ("p: &: sum(s: * r:)", &["A = 110", "B = 30", "C = NULL"]),
        ("sum((p: &: sum(q:) :> 3) & q:)", &["4"]),
        ("sum((extension: &: count() :> 1) & size:)", &["3B"]),
        ("sum(size: & (extension: &: count() :> 1))", &["3B"]),
        ("sum(q:) == 4", &["TRUE"]),
        ("q: :> max(q:)", &["FALSE"]),
        ("sum(p: &: q:)", &["A = 4", "B = 3", "C = NULL"]),
        ("sum(sum(p: &: q:))", &["7"]),
        (
            "p: &: avg(q:)",
            &["A = 1.3333333333333333", "B = 1.5", "C = NULL"],
        ),
        ("p: &: sum(q:2 & q:)", &["A = 3", "B = 3", "C = NULL"]),
        ("p: &: (sum(q:) + 1)", &["A = 5", "B = 4", "C = NULL"]),
        ("p: &: avg(q:) :> 1.4", &["one.md", "three.rs"]),
        ("p: &: (sum(q:) > 3)", &["one.md", "two.md"]),
        (
            "(p: &: sum(q:)) :> (p: &: max(q:))",
            &["one.md", "three.rs", "two.md"],
        ),
        (
            "(p: &: sum(q:) :> 3) & (p: &: sum(size:) :> 2)",
            &["one.md", "two.md"],
        ),
        (
            "(p: &: avg(q:) :> 1.4) & (p: &: sum(size:) :> 3)",
            &["one.md", "three.rs"],
        ),
        ("sum(q: * r:)", &["50"]),
        ("sum(q: * r:) > 45", &["TRUE"]),
        ("(sum(s:) * 2) > (avg(s:) + count(q:1))", &["TRUE"]),
        ("(sum(s:) * 2) < (avg(s:) + count(q:1))", &["FALSE"]),
        ("sum(s: * r: * 0 + 1)", &["2"]),
        ("sum(s: - avg(s:))", &["0"]),
        ("count(q: * r:)", &["2"]),
        ("count(s: * 0)", &["1"]),
        ("p: &: sum(q: * r:)", &["A = 50", "B = 30", "C = NULL"]),
        (
            "p: &: sum(extension: &: count())",
            &["A = 2", "B = 2", "C = 1"],
        ),
        (
            "p: &: sum(extension: &: (count() * 2))",
            &["A = 4", "B = 4", "C = 2"],
        ),
        (
            "p: &: max(extension: &: count())",
            &["A = 2", "B = 1", "C = 1"],
        ),
        (
            "p: &: sum(extension: &: count()) :> 1",
            &["one.md", "three.rs", "two.md"],
        ),
        (
            "p: &: count(extension: &: count() :> 1)",
            &["A = 1", "B = 0", "C = 0"],
        ),
        ("p: &: sum(q: * r:) :> 40", &["one.md", "two.md"]),
        (
            "(p: &: sum(q: * r:)) :> (p: &: sum(r:))",
            &["one.md", "three.rs", "two.md"],
        ),
        ("p: &: sum(s: - avg(s:))", &["A = 0", "B = 0", "C = NULL"]),
        (
            "p: &: sum(s: - count(q:1))",
            &["A = 3", "B = 2", "C = NULL"],
        ),
        (
            "p: &: extension: &: sum(s: - avg(s:))",
            &[
                "A &: md = 0",
                "B &: md = 0",
                "B &: rs = NULL",
                "C &: rs = NULL",
            ],
        ),
        ("p: &: max(s: - avg(s:)) :> 0", &["one.md", "two.md"]),
        ("p: &: count(q:) :> 1", &["one.md", "three.rs", "two.md"]),
        ("p: &: count(q:1) :> 1", &["one.md", "two.md"]),
        ("p: &: count(q:2) := 0", &["three.rs"]),
        ("(p: &: count(q:2) := 0) & p:C", &["three.rs"]),
    ]);
}

#[test]
fn nested_groups_aggregate_every_value_of_every_item() {
    assert_nest_rows(&[
        (
            "p: &: extension: &: avg(q:)",
            &[
                "A &: md = 1.3333333333333333",
                "B &: md = 1.5",
                "B &: rs = NULL",
                "C &: rs = NULL",
            ],
        ),
        (
            "p: &: extension: &: max(q:)",
            &["A &: md = 2", "B &: md = 2", "B &: rs = NULL", "C &: rs = NULL"],
        ),
        ("p: &: extension: &: avg(q:) :> 1.4", &["one.md"]),
        (
            "(p: &: extension: &: avg(q:) :> 1.4) & (p: &: extension: &: sum(size:) :< 2)",
            &["one.md"],
        ),
        (
            "(p: &: extension: &: sum(q:) :> 3) & (p: &: extension: &: sum(size:) :> 2)",
            &["one.md", "two.md"],
        ),
        ("sum(sum(p: &: extension: &: q:))", &["7"]),
        ("g:^*/: &: sum(q:)", &["u/ = 3", "v/ = 3"]),
        ("g:^*/: &: sum(size:)", &["u/ = 1", "v/ = 1"]),
        ("g:^*/: &: sum(q:) :> 3", &[]),
        ("(g:^*/: &: sum(q:) :> 2) & (g:^*/: &: count() :> 0)", &["one.md"]),
        ("extension: &: sum(size:)", &["log = 4", "md = 3", "rs = 3"]),
        ("extension: &: sum(size:) :> 4", &[]),
        ("extension: &: item_kind: &: sum(size:) :> 4", &[]),
        ("item_kind: &: avg(is_dir:false & size:)", &["file = 2.5"]),
        ("p: &: extension: &: count(q:)", &["A &: md = 2", "B &: md = 2", "B &: rs = 0", "C &: rs = 0"]),
        ("p: &: extension: &: count(q:1)", &["A &: md = 2", "B &: md = 1", "B &: rs = 0", "C &: rs = 0"]),
        ("p: &: extension: &: count(q:) :> 2", &[]),
        ("p: &: extension: &: count(q:) := 0", &["three.rs"]),
        ("p: &: extension: &: sum(q: * r:)", &["A &: md = 50", "B &: md = 30", "B &: rs = NULL", "C &: rs = NULL"]),
    ]);
}

#[test]
fn comparing_a_nest_uses_each_label_of_the_rightmost_projection() {
    assert_nest_rows(&[
        ("p: &: q: :> 1", &["one.md"]),
        ("p: &: q: :< 2", &["one.md", "two.md"]),
        ("p: &: q: := 1", &["one.md", "two.md"]),
        ("p: &: q: := 2", &["one.md"]),
        ("p: &: q: :^ 1", &["one.md"]),
        ("extension: &: q: :> 1", &["one.md"]),
        ("p: &: s: &: q: :> 1", &["one.md"]),
        ("p: &: q: &: s: :> 3", &["two.md"]),
        ("p: &: size: :> 2", &["three.rs"]),
        ("(p: &: q: :> 1) & (p: &: q: :< 2)", &["one.md"]),
        ("(p: &: q: :> 1) | (p: &: q: :< 1)", &["one.md"]),
        ("p: &: extension: := md", &["one.md", "two.md"]),
        ("(p: &: count() :> 1) & (p: &: count() :< 2)", &["three.rs"]),
    ]);
}

#[test]
fn a_chained_comparison_is_met_within_one_group() {
    assert_nest_rows(&[
        ("p: &: (2 > count() > 1)", &[]),
        (
            "p: &: (\"2000-01-01\" < max(mtime:) < \"2100-01-01\")",
            &["one.md", "three.rs", "two.md"],
        ),
        ("p: &: (\"2000-01-01\" < max(mtime:) < \"2001-01-01\")", &[]),
        ("p: &: (3 > count() > 1)", &["one.md", "three.rs", "two.md"]),
        (
            "p: &: ((q: &: count() :> 1) & (q: &: count() :< 2) & s:3)",
            &[],
        ),
        (
            "p: &: ((q: &: count() :> 1) & (q: &: count() :< 2) & (r: &: count() :> 0))",
            &[],
        ),
        (
            "p: &: ((q: &: count() :> 1) & (q: &: count() :< 3) & (r: &: count() :> 0))",
            &["one.md", "two.md"],
        ),
        ("p: &: (count() > count(q:) > 0)", &[]),
        ("p: &: (4 > sum(q:) > count())", &["one.md", "three.rs"]),
        ("p: &: extension: &: (2 > count() > 1)", &[]),
        ("extension: &: (3 > count() > 1)", &["one.md", "two.md"]),
        ("1 :< (p: &: count()) :< 2", &[]),
        ("(p: &: (3 > count() > 1)) & s:3", &["one.md"]),
        (
            "(p: &: (2 > count() > 0)) & (p: &: count() :> 1)",
            &["three.rs"],
        ),
        (
            "(p: &: count() :> 1) & (p: &: count() :< 3) & r:10",
            &["one.md"],
        ),
        (
            "s:3 & (p: &: count() :> 1) & (p: &: sum(q:) :> 1)",
            &["one.md"],
        ),
    ]);
}

#[test]
fn conditions_beside_a_group_comparison_filter_its_items() {
    assert_nest_rows(&[
        ("(p: & s:3) &: count() :> 1", &[]),
        ("(p: & s:3) &: count() := 1", &["one.md"]),
        ("(p: &: count()) :> ((p: & s:3) &: count())", &["one.md"]),
        ("(p: &: count()) := ((p: & s:3) &: count())", &[]),
        ("((p: &: count()) :> (p: &: count(q:2))) & q:2", &["one.md"]),
        (
            "((p: &: count()) :> (extension: &: count())) & p:B",
            &["three.rs"],
        ),
        ("((p: &: count() :> 1) | p:C) & s:3", &["one.md"]),
        ("((p: &: count() :> 1) - q:2) & s:4", &["two.md"]),
        ("(extension:md - (p: &: count() :> 1)) & s:4", &[]),
        (
            "((p: &: count() :> 1) & (p: &: count() :< 3)) & r:10",
            &["one.md"],
        ),
    ]);
}

#[test]
fn counting_a_label_set_counts_its_displayed_labels() {
    assert_nest_rows(&[
        ("count(q: -: p:)", &["2"]),
        ("count(p: | q:)", &["5"]),
        ("count(p: & q:)", &["0"]),
        ("count((p: &: (r: / 2)) | q:)", &["2"]),
        ("count((p: -: q:) & s:3)", &["2"]),
        ("count(p: -: (p: & s:3))", &["1"]),
        ("count((q: -: p:) & ((q: &: count()) | s:3))", &["2"]),
        (
            "extension: &: count(q: -: p:)",
            &["log = 0", "md = 2", "rs = 0"],
        ),
        (
            "extension: &: count(p: -: (p: & s:3))",
            &["log = 0", "md = 0", "rs = 2"],
        ),
        (
            "extension: &: count(p: | q:)",
            &["log = 0", "md = 4", "rs = 2"],
        ),
        (
            "extension: &: count(p: & (p: & s:3))",
            &["log = 0", "md = 2", "rs = 0"],
        ),
        (
            "s: &: extension: &: count(p: -: (p: & s:3))",
            &["3 &: md = 0", "4 &: md = 1"],
        ),
    ]);
}

#[test]
fn conditions_narrow_only_what_they_are_written_on() {
    assert_nest_rows(&[
        ("(p: &: count() :> 1) & s:3", &["one.md"]),
        ("s:3 & (p: &: count() :> 1)", &["one.md"]),
        ("(p: &: count()) & s:3", &["A = 2", "B = 2"]),
        ("(p: &: q: &: count()) & s:4", &["A &: 1 = 2"]),
        ("sum((p: &: count()) & s:3)", &["4"]),
        ("count((p: &: count() :> 1) & s:3)", &["2"]),
        (
            "extension: &: count((p: &: count() :> 1) & s:3)",
            &["md = 1", "rs = 0"],
        ),
        ("(p: & s:3) &: count()", &["A = 1", "B = 1"]),
        ("(p: & s:3) &: count() :> 1", &[]),
        ("(p: & s:3) &: max(q: &: count())", &["A = 1", "B = 1"]),
        ("((p: & s:3) &: count()) & r:10", &["A = 1", "B = 1"]),
        ("p: &: count(q:2)", &["A = 1", "B = 1", "C = 0"]),
        ("(p: & q:2) &: count()", &["A = 1", "B = 1"]),
        ("p: &: sum(q:)", &["A = 4", "B = 3", "C = NULL"]),
        ("p: &: (count(q:2) + 1)", &["A = 2", "B = 2", "C = 1"]),
        ("p: &: count(q:2) := 0", &["three.rs"]),
        ("(p: &: count(q:2)) & p:C", &["B = 1", "C = 0"]),
        ("count(p: &: count(q:2))", &["3"]),
        ("sum(p: &: count(q:2))", &["2"]),
        ("count(p: &: sum(q:))", &["3"]),
        ("p: &: count(type:p)", &["A = 1", "B = 1", "C = 1"]),
        (
            "(p: &: count()) - (p: &: sum(q:))",
            &["A = -2", "B = -1", "C = 1"],
        ),
        (
            "p: &: (sum(q:) / count())",
            &["A = 2", "B = 1.5", "C = NULL"],
        ),
        ("sum((p: &: count()) + (extension: &: count()))", &["13"]),
        (
            "sum((extension: &: count()) - (p: &: extension: &: count()))",
            &["-1"],
        ),
    ]);
}

#[test]
fn conditions_beside_a_projection_narrow_what_is_aggregated() {
    assert_nest_rows(&[
        ("((p: &: q: &: count()) | (p: &: q: &: sum(r:))) & s:4", &["A &: 1 = 2"]),
        ("((p: &: q: &: sum(r:)) | (p: &: q: &: count())) & s:4", &["A &: 1 = 30"]),
        ("(p: &: count()) & (((p: &: count()) & s:4) | ((p: &: count()) & s:3))", &["A = 2", "B = 2"]),
        ("count(p: &: ((q: &: count() :> 1) & s:4))", &["1"]),
        ("count(q:1 & (p: & s:4))", &["1"]),
        ("sum(q:1 & (r: & s:4))", &["20"]),
        ("(p: &: q: &: count()) & (p: & s:4)", &["A &: 1 = 2"]),
        ("sum((p: &: q: &: count()) & (p: & s:4))", &["2"]),
        ("(p: &: q: &: sum(r:)) & (p: & s:4)", &["A &: 1 = 30"]),
        ("count((q: -: s:3) & p:B)", &["0"]),
        ("count((p: -: s:3) & p:B)", &["2"]),
        ("count((q: -: p:) & (q: &: count()))", &["2"]),
        ("count((p: -: q:) & (p: &: count()))", &["3"]),
        ("((p: &: q: &: count()) | (p: &: q: &: sum(r:))) & (p: & s:4)", &["A &: 1 = 2"]),
        ("((p: &: q: &: sum(r:)) | (p: &: q: &: count())) & (p: & s:4)", &["A &: 1 = 30"]),
        ("(p: &: q: &: count()) & (((p: & s:4) | s:3) & is_dir:false)", &["A &: 1 = 2", "A &: 2 = 1", "B &: 1 = 1", "B &: 2 = 1"]),
        ("count((q: &: count()) & ((q: -: p:) & s:3))", &["2"]),
        ("count((q: -: (p: &: q:)) & (q: &: count()))", &["2"]),
        ("count(((p: &: extension:) -: r:) & (p: &: extension: &: count()))", &["B = 1", "C = 1"]),
        ("sum(q: &: ((p: &: count() :> 1) & s:4))", &["1"]),
    ]);
}

#[test]
fn aggregating_combined_groups_uses_the_displayed_values() {
    assert_nest_rows(&[
        ("count((p: &: count() :> 1) & (p: &: count() :< 2))", &["1"]),
        ("count((p: &: count() :> 1) | p:C)", &["3"]),
        ("sum((p: &: count() :> 1) - q:1)", &["2"]),
        ("count((p: &: count() :> 1) - q:1)", &["1"]),
        ("sum((p: &: sum(q:)) & (p: &: count() :> 1))", &["7"]),
        ("count(((p: &: count() :> 0) & q:1) - s:3)", &["1"]),
        ("sum(((p: &: count()) & q:1) - s:3)", &["2"]),
        ("sum((p: &: count()) - s:3)", &["5"]),
        ("(p: &: max(q: &: count())) - s:3", &["A = 2", "B = 1"]),
        ("sum((p: &: max(q: &: count())) - s:3)", &["3"]),
        ("sum((p: &: count()) & q:)", &["4"]),
        ("sum((p: &: sum(q:)) - p:B)", &["4"]),
        ("count((p: &: sum(q:)) - s:3)", &["3"]),
        ("sum(p: & (p: &: count()))", &["5"]),
        ("sum(q: & (p: &: sum(q:)))", &["7"]),
        ("count(p: & (p: &: sum(q:)))", &["3"]),
        ("sum(q: & (p: &: extension: &: count()))", &["3"]),
        ("count((p: &: count()) | q:)", &["3"]),
        ("count(q: | (p: &: count() :> 1))", &["3"]),
        (
            "count((p: &: extension: &: count()) | (p: &: count()))",
            &["4"],
        ),
        ("count((p: &: sum(q:)) | (p: &: count()))", &["3"]),
        ("p: &: (sum(q:) > count()) & q:", &["1 = 4", "2 = 3"]),
        (
            "p: &: (sum(q:) > count()) & (p: &: count())",
            &["A = 2", "B = 2", "C = 1"],
        ),
        ("sum((p: &: 1) & s:3)", &["2"]),
        (
            "count(((p: &: q: &: count()) & s:4) | ((p: &: q: &: count()) & s:3))",
            &["4"],
        ),
        (
            "extension: &: count(((p: &: count()) & s:4) | ((p: &: count()) & s:3))",
            &["md = 2", "rs = 0"],
        ),
        (
            "count((p: &: count() :> 1) & ((extension: &: count() :> 1) & (r: &: sum(q:) :> 2)))",
            &["1"],
        ),
        ("sum((p: &: sum(q:)) & (p: &: sum(r:)))", &["7"]),
        ("sum((p: &: sum(q:)) & r:)", &["7"]),
        ("sum((p: &: sum(q:)) & (p: &: count()) & s:4)", &["4"]),
        (
            "count((extension: &: sum(size:)) & (extension: &: count()))",
            &["3"],
        ),
    ]);
}

#[test]
fn aggregating_compared_groups_counts_groups() {
    assert_nest_rows(&[
        ("count(p: &: (3 > count() > 1))", &["2"]),
        ("sum(p: &: (3 > count() > 1))", &["4"]),
        ("count(extension: &: (3 > count() > 0))", &["3"]),
        (
            "p: &: count(extension: &: (3 > count() > 1))",
            &["A = 1", "B = 0", "C = 0"],
        ),
        (
            "p: &: count(extension: &: count() :< 2)",
            &["A = 0", "B = 2", "C = 1"],
        ),
        (
            "p: &: sum(extension: &: count() :< 2)",
            &["A = NULL", "B = 2", "C = 1"],
        ),
        (
            "p: &: count((extension: &: count() :< 2) & q:1)",
            &["A = 0", "B = 1", "C = 0"],
        ),
        (
            "p: &: count((extension: &: count() :> 1) - q:1)",
            &["A = 0", "B = 0", "C = 0"],
        ),
        (
            "(p: &: count() :> 1) & (p: &: count() :< 2) & p:B",
            &["three.rs"],
        ),
    ]);
}

#[test]
fn arithmetic_uses_every_value_of_an_item_and_aggregates_over_all_items() {
    assert_nest_rows(&[
        ("q: * r:", &["10", "20"]),
        ("q: * r: * s:", &["30", "60", "80"]),
        ("q: * q:", &["1", "4"]),
        ("(q: * r:) | (s: * 1)", &["10", "20", "3", "4"]),
        ("(q: * r:) :< 15", &["one.md"]),
        ("(q: * r:) := (s: * 5 - 5)", &["one.md"]),
        ("r: := (q: * 5)", &["one.md"]),
        ("r: := (q: * 10)", &["one.md"]),
        ("q: :< (s: - 1)", &["one.md", "two.md"]),
        ("(filename: := name:) & p:B", &["one.md", "three.rs"]),
        ("avg(s:) - s:", &["-0.5", "0.5"]),
        ("s: - avg(s:)", &["-0.5", "0.5"]),
        ("(q: & (s: :> (avg(s:) + 0))) | r:", &["1", "10", "20"]),
        ("q: -: (q: & (s: :> (avg(s:) + 0)))", &["2"]),
        ("s: :> (avg(s:) + 0)", &["two.md"]),
        ("(s: - avg(s:)) :> 0", &["two.md"]),
        ("(s: * 2) :> (avg(s:) + 4)", &["two.md"]),
        (
            "(size: :> (avg(is_dir:false & size:) + 0)) & is_dir:false",
            &["linked.log", "three.rs"],
        ),
        ("s: - sum((p: &: sum(q:) :> 3) & q:)", &["-1", "0"]),
    ]);
}

#[test]
fn summing_a_combination_of_comparisons_is_an_error() {
    let (store, registry) = items_holding_several_values().connect();
    for query in [
        "sum((p: &: count() :> 1) & (p: &: count() :< 3))",
        "max((p: &: count() :> 1) | p:C)",
        "sum((p: &: count()) :> (extension: &: count()))",
        "sum((p: &: count() :> 1) & ((p: &: count()) :> (extension: &: count())))",
        "sum((p: &: count() :> 1) & ((extension: &: count() :> 1) & (r: &: sum(q:) :> 2)))",
        "sum((p: &: sum(q:)) | q:1)",
        "sum((p: &: sum(q:)) | (p: &: count()))",
        "sum(((p: &: sum(q:)) | (p: &: count())) & s:3)",
        "extension: &: sum((p: &: sum(q:)) | (p: &: count()))",
        "p: &: sum((extension: &: count() :> 1) & (extension: &: count() :< 3))",
    ] {
        let error = nest_rows(&store, registry, query).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Invalid argument to aggregation"),
            "{query}: {error:#}"
        );
    }
}
