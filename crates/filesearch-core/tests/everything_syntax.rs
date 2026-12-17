// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! Everything 1.5 查询语法黄金集、名池共享与多卷排序集成测试。

mod golden_s1 {
    // Everything 1.5's own answers, as goz must give them.
    //
    // The fixture tree of the query-language work (DESIGN.md §0) is mirrored
    // as a volume, below a mount prefix as deep as the one Everything indexed
    // it under, and each query below runs on it. The expected entries are what
    // a live Everything 1.5.0.1424b answered for the same query over the same
    // tree, through its IPC; `All` is every entry, `AllBut` every entry but
    // those listed. Only queries whose meaning goz shares with Everything are
    // here: operators, groups, quotes, entities, precedence switches and
    // 1.5 wildcards (DESIGN.md §2.1-§2.2; its §3 lists where goz differs).
    // The queries of the same battery whose answers differ for a documented
    // reason are listed, with it, in `DIFFERENT`.

    use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN, VolumeIndex};
    use filesearch_core::query::{parse_query, run_query};
    use filesearch_core::types::{Frn, SortSpec};
    use filesearch_core::usn::record::{
        FILE_ATTRIBUTE_DIRECTORY, ParsedUsnRecord, USN_REASON_FILE_CREATE,
    };
    use std::collections::{BTreeSet, HashMap};

    /// Everything's mount prefix for the tree, depth for depth, with the user's
    /// folder and the session's renamed.
    const PREFIX: &str = r"C:\Users\user\AppData\Local\Temp\goztmp\s0\s1\scratchpad\gozd\ev\";

    /// The tree: `D` for a folder, `F` for a file, then the path below the
    /// volume root.
    const TREE: &str = r#"D fx
D fx\case1
D fx\case2
D fx\case3
D fx\d2
D fx\dates
D fx\desktop
D fx\dia
D fx\dia3
D fx\ext
D fx\len
D fx\p
D fx\size
D fx\w
D fx\words
F fx\case1\Foo.txt
F fx\case2\FOO.TXT
F fx\case3\foo.txt
F fx\d2\dec2025.txt
F fx\d2\fut10d.txt
F fx\d2\fut3d.txt
F fx\d2\jan2026.txt
F fx\d2\may2025.txt
F fx\d2\mon1109.txt
F fx\d2\oct2026b.txt
F fx\d2\rel29d.txt
F fx\d2\rel2h.txt
F fx\d2\rel32d.txt
F fx\d2\rel6d12h.txt
F fx\d2\rel7d1h.txt
F fx\d2\sat1107.txt
F fx\d2\sep2026.txt
F fx\d2\sun1108.txt
F fx\d2\t1015.txt
F fx\d2\thu1105.txt
F fx\d2\wed1104.txt
F fx\d2\y1930.txt
F fx\d2\y1950.txt
F fx\d2\y2029.txt
F fx\d2\y2049.txt
F fx\dates\d1999.txt
F fx\dates\d2020a.txt
F fx\dates\d2020b.txt
F fx\dates\d2021.txt
F fx\dates\d2024may.txt
F fx\dates\d2024wed.txt
F fx\dates\d2026nov.txt
F fx\dates\d2026oct.txt
D fx\desktop\First Level First
D fx\desktop\other
D fx\desktop\First Level First\inner
F fx\desktop\First Level First\f.txt
F fx\desktop\First Level First\inner\g.txt
F fx\desktop\other\h.txt
F fx\dia\CAFÉ2.txt
F fx\dia\Straße.txt
F fx\dia\aeble.txt
F fx\dia\ano.txt
F fx\dia\año.txt
F fx\dia\cafe.txt
F fx\dia\cafénfd.txt
F fx\dia\café.txt
F fx\dia\cag.txt
F fx\dia\dak.txt
F fx\dia\file.txt
F fx\dia\full.txt
F fx\dia\istanbul.txt
F fx\dia\kirmizi.txt
F fx\dia\kırmızı.txt
F fx\dia\lodz.txt
F fx\dia\naive.txt
F fx\dia\naïve.txt
F fx\dia\oeuvre.txt
F fx\dia\pho.txt
F fx\dia\phở.txt
F fx\dia\q.txt
F fx\dia\q́.txt
F fx\dia\soren.txt
F fx\dia\strasse.txt
F fx\dia\søren.txt
F fx\dia\thdr.txt
F fx\dia\x2y.txt
F fx\dia\x²y.txt
F fx\dia\Æble2.txt
F fx\dia\æble.txt
F fx\dia\çağ.txt
F fx\dia\þðr.txt
F fx\dia\đak.txt
F fx\dia\İstanbul.txt
F fx\dia\łodź.txt
F fx\dia\œuvre.txt
F fx\dia\άλφα.txt
F fx\dia\αλφα.txt
F fx\dia\ẞ3.txt
F fx\dia\ﬁle.txt
F fx\dia\ｆｕｌｌ.txt
F fx\dia3\dzx.txt
F fx\dia3\eb.txt
F fx\dia3\hal.txt
F fx\dia3\ijs.txt
F fx\dia3\la.txt
F fx\dia3\na.txt
F fx\dia3\sun.txt
F fx\dia3\tarx.txt
F fx\dia3\ħal.txt
F fx\dia3\ĳs.txt
F fx\dia3\ŀa.txt
F fx\dia3\ŋa.txt
F fx\dia3\ŧar.txt
F fx\dia3\ſun.txt
F fx\dia3\ǆx.txt
F fx\dia3\əb.txt
F fx\dia3\ας.txt
F fx\dia3\ασ.txt
F fx\dia3\еж.txt
F fx\dia3\иод.txt
F fx\dia3\йод.txt
F fx\dia3\ёж.txt
D fx\ext\dir.txt
D fx\ext\folder.with.dot
F fx\ext\.hidden
F fx\ext\a.txt
F fx\ext\b.TXT
F fx\ext\c.tar.gz
F fx\ext\d.pdf
F fx\ext\e.exe
F fx\ext\exe
F fx\ext\i.jpg
F fx\ext\m.mpeg
F fx\ext\noext
F fx\ext\q.Txt
F fx\ext\two..dots
F fx\ext\x.mp3
F fx\ext\xexe.dat
F fx\ext\y.mp4
F fx\ext\z.zip
F fx\len\l10.abcdef
F fx\len\l7.abcd
F fx\len\lllllllllllllllllllllllll.txt
F fx\len\😀.txt
F fx\p\a#b.txt
F fx\p\a$b.txt
F fx\p\a%b.txt
F fx\p\a&b.txt
F fx\p\a'b.txt
F fx\p\a(b).txt
F fx\p\a,b.txt
F fx\p\a1b.txt
F fx\p\a;b.txt
F fx\p\a=b.txt
F fx\p\a@b.txt
F fx\p\a[b.txt
F fx\p\a^b.txt
F fx\p\a`b.txt
F fx\p\a{b.txt
F fx\p\a~b.txt
F fx\p\a b.txt
F fx\p\a©b.txt
F fx\p\a·b.txt
F fx\p\aéb.txt
F fx\p\áb.txt
F fx\p\aאb.txt
F fx\p\a—b.txt
F fx\p\a€b.txt
F fx\p\a　b.txt
F fx\size\s0.bin
F fx\size\s1.bin
F fx\size\s1023.bin
F fx\size\s1024.bin
F fx\size\s10240.bin
F fx\size\s102400.bin
F fx\size\s102401.bin
F fx\size\s10241.bin
F fx\size\s1048576.bin
F fx\size\s1048577.bin
F fx\size\s1500.bin
F fx\size\s1572864.bin
F fx\size\s1600.bin
F fx\size\s2047.bin
F fx\size\s2048.bin
F fx\size\s2097151.bin
F fx\size\s2097152.bin
D fx\w\mywindows
D fx\w\windows
D fx\w\windows.old
D fx\w\windows2
F fx\w\mywindows\c.exe
D fx\w\windows\emptydir
D fx\w\windows\sub
D fx\w\windows\system32
F fx\w\windows\cmd.exe
F fx\w\windows\notepad.exe
D fx\w\windows\sub\deep
F fx\w\windows\sub\deep\a.exe
D fx\w\windows\system32\drivers
F fx\w\windows\system32\cmd.exe
F fx\w\windows\system32\drivers\x.sys
F fx\w\windows.old\d.exe
F fx\w\windows2\b.exe
F fx\words\!bang.txt
F fx\words\123ever.txt
F fx\words\a+b.txt
F fx\words\ab12cd.txt
F fx\words\camelCaseEver.txt
F fx\words\ever's.txt
F fx\words\ever-and-ever.txt
F fx\words\ever.txt
F fx\words\ever123.txt
F fx\words\everest.txt
F fx\words\foo bar.txt
F fx\words\foo-bar.txt
F fx\words\foo_bar.txt
F fx\words\foobar.txt
F fx\words\foot.txt
F fx\words\forever.txt
F fx\words\gray.txt
F fx\words\grey.txt
F fx\words\hosts
F fx\words\hosts.txt
F fx\words\myhosts
F fx\words\never.txt
F fx\words\spider man.txt
F fx\words\spider-man.txt
F fx\words\spider.man.txt
F fx\words\spider_man.txt
F fx\words\spiderman.txt
F fx\words\wow!.txt
F fx\words\x(1).txt"#;

    enum Expected {
        All,
        AllBut(&'static [&'static str]),
        Only(&'static [&'static str]),
    }

    use Expected::{All, AllBut, Only};

    fn frn(rec: u64) -> Frn {
        Frn(rec | (1u64 << 48))
    }

    fn volume() -> VolumeIndex {
        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        let mut frns: HashMap<&str, Frn> = HashMap::new();
        for (i, line) in TREE.lines().enumerate() {
            let (kind, path) = line.split_at(2);
            let (parent, name) = match path.rsplit_once('\\') {
                Some((parent, name)) => (frns[parent], name),
                None => (NTFS_ROOT_FRN, path),
            };
            let f = frn(1000 + i as u64);
            frns.insert(path, f);
            let is_dir = kind == "D ";
            idx.insert_enum(&ParsedUsnRecord {
                major_version: 2,
                frn: f,
                parent_frn: parent,
                usn: 0,
                timestamp_ft: 0,
                reason: USN_REASON_FILE_CREATE,
                attributes: if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 },
                name: name.as_bytes().to_vec(),
                name_lossy: false,
            });
        }
        idx.optimize_storage();
        idx
    }

    /// Every entry, as Everything names it: below `fx`, and `fx` itself as "".
    fn every_entry() -> BTreeSet<String> {
        TREE.lines().map(|line| below_fx(&line[2..])).collect()
    }

    fn below_fx(path: &str) -> String {
        path.strip_prefix("fx\\")
            .unwrap_or(if path == "fx" { "" } else { path })
            .to_string()
    }

    #[test]
    fn goz_answers_as_everything_does() {
        let idx = volume();
        let every = every_entry();
        assert_eq!(every.len(), 228);
        let mut failures = Vec::new();
        for (query, expected) in GOLDEN {
            let want: BTreeSet<String> = match expected {
                All => every.clone(),
                AllBut(gone) => every
                    .iter()
                    .filter(|p| !gone.contains(&p.as_str()))
                    .cloned()
                    .collect(),
                Only(listed) => listed.iter().map(|p| p.to_string()).collect(),
            };
            let parsed = match parse_query(query) {
                Ok(parsed) => parsed,
                Err(e) => {
                    failures.push(format!("{query}: {e}"));
                    continue;
                }
            };
            let out = run_query(&idx, PREFIX, &parsed, None, SortSpec::default(), 0, None);
            let got: BTreeSet<String> = out
                .hits
                .iter()
                .map(|h| below_fx(&String::from_utf8_lossy(&h.path)))
                .collect();
            if got != want || out.total != want.len() as u64 {
                let missing: Vec<&String> = want.difference(&got).collect();
                let extra: Vec<&String> = got.difference(&want).collect();
                failures.push(format!("{query}: missing {missing:?}, extra {extra:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ:\n{}",
            failures.len(),
            GOLDEN.len(),
            failures.join("\n")
        );
    }

    #[rustfmt::skip]
    const GOLDEN: &[(&str, Expected)] = &[
        (r#"foo bar|ever"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"<foo bar>|ever"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"foo|ever bar"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"!foo \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"!foo|ever \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"!<foo|ever> \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"foo|"#, All),
        (r#"|foo"#, All),
        (r#"foo||ever"#, All),
        (r#"foo | ever"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"foo ! ever \words\"#, Only(&[])),
        (r#"foo !ever \words\"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"wow!.txt"#, Only(&[r#"words\wow!.txt"#])),
        (r#"wow!"#, Only(&[r#"words\wow!.txt"#])),
        (r#"!bang"#, AllBut(&[r#"words\!bang.txt"#])),
        (r#"\words\ !!foo"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"<>"#, All),
        (r#"<> foo"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"foo and: bar"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"foo AND bar"#, Only(&[])),
        (r#"foo or: ever"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"not: foo \words\"#, Only(&[])),
        (r#"!"#, Only(&[])),
        (r#"|"#, All),
        (r#"spider "|" man"#, Only(&[])),
        (r#""spider man""#, Only(&[r#"words\spider man.txt"#])),
        (r#""spider|man""#, Only(&[])),
        (r#"<spider|foo>"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#])),
        (r#"<<spider>>"#, Only(&[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#])),
        (r#"!<foo> \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"!foo !ever \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"!foo|!ever \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"<foo|ever> ext:txt \words\"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"<foo>|<ever> \words\"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"!<<foo>|<ever>> \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#""foo bar"|ever"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"foo " " bar"#, Only(&[r#"words\foo bar.txt"#])),
        (r#"!"foo bar" \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#""!bang""#, Only(&[r#"words\!bang.txt"#])),
        (r#"| ever foo"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"|ever foo"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"ever foo|"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"foo not:ever \words\"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"not:not:foo \words\"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"!not:foo \words\"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"! <foo> \words\"#, Only(&[])),
        (r#"<!foo> \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"foo !<ever|bar> \words\"#, Only(&[r#"words\foot.txt"#])),
        (r#"<"foo|bar">"#, Only(&[])),
        (r#""spider"man"#, Only(&[r#"words\spiderman.txt"#])),
        (r#"spider"man""#, Only(&[r#"words\spiderman.txt"#])),
        (r#"NOT:foo \words\"#, Only(&[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"foo AND: bar"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"foo bar and:"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"foo or:"#, All),
        (r#"foo|<>"#, All),
        (r#"&excl:bang"#, Only(&[r#"words\!bang.txt"#])),
        (r#""&excl:bang""#, Only(&[r#"words\!bang.txt"#])),
        (r#"&#33:bang"#, Only(&[r#"words\!bang.txt"#])),
        (r#"&#x21:bang"#, Only(&[r#"words\!bang.txt"#])),
        (r#"foo&sp:bar"#, Only(&[r#"words\foo bar.txt"#])),
        (r#""foo&sp:bar""#, Only(&[r#"words\foo bar.txt"#])),
        (r#"spider&vert:man"#, Only(&[])),
        (r#"a&b"#, Only(&[r#"p\a&b.txt"#])),
        (r#"&ast:.exe"#, Only(&[])),
        (r#"*.exe&ast:"#, Only(&[])),
        (r#"&quest:.exe"#, Only(&[])),
        (r#"&amp:"#, Only(&[r#"p\a&b.txt"#])),
        (r#"?and-precedence: foo bar|ever"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"foo bar|ever ?and-precedence:"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"and-precedence: foo bar|ever"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"?or-precedence: foo bar|ever"#, Only(&[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#])),
        (r#"no-!:!bang"#, Only(&[r#"words\!bang.txt"#])),
        (r#"no-!: !bang"#, AllBut(&[r#"words\!bang.txt"#])),
        (r#"?no-!: !bang"#, Only(&[r#"words\!bang.txt"#])),
        (r#"no!:!bang"#, Only(&[r#"words\!bang.txt"#])),
        (r#"!no-!:!bang \words\"#, Only(&[r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"file:!a \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"file:<!a> \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"!file:a \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"file: !a \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"folder:!dot \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"folder:<!dot> \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"!folder:dot \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"folder: !dot \ext\"#, Only(&[r#"ext\dir.txt"#])),
        (r#"folder:dot \ext\"#, Only(&[r#"ext\folder.with.dot"#])),
        (r#"folder:!zzz \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"file:!zzz \ext\"#, Only(&[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#])),
        (r#"dir:!dot \ext\"#, Only(&[r#"ext\dir.txt"#])),
        (r#"path:!words \case1\"#, Only(&[r#"case1\Foo.txt"#])),
        (r#"path:<words ever>"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"path:<words|case1> foo"#, Only(&[r#"case1\Foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#])),
        (r#"file:path:words ever"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"path:words ever"#, Only(&[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#])),
        (r#"path:words"#, Only(&[r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"*.exe"#, Only(&[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"windows\*"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#])),
        (r#"windows\*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"windows\**"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\**.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"\windows\*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"w*\n*"#, Only(&[r#"w\windows\notepad.exe"#, r#"words\never.txt"#])),
        (r#"windows\*\"#, Only(&[r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\sys*\"#, Only(&[r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\sys*"#, Only(&[r#"w\windows\system32"#])),
        (r#"**\cmd.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"**cmd*"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"*cmd*"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"cmd*"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#""*.exe""#, Only(&[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#""First Level*""#, Only(&[r#"desktop\First Level First"#])),
        (r#"desktop\*Level" "Fir*"#, Only(&[r#"desktop\First Level First"#])),
        (r#"desktop\*Level" "Fir*\"#, Only(&[r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#, r#"desktop\First Level First\inner\g.txt"#])),
        (r#"C:\Users\user\AppData\Local\Temp\goztmp\s0\s1\scratchpad\gozd\ev\fx\w\windows\*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"C:\Users\user\AppData\Local\Temp\goztmp\s0\s1\scratchpad\gozd\ev\fx\w\windows\*"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#])),
        (r#"C:\Users\user\AppData\Local\Temp\goztmp\s0\s1\scratchpad\gozd\ev\fx\w\*\*.exe"#, Only(&[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"*\windows\*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"windows\*\*.exe"#, Only(&[r#"w\windows\system32\cmd.exe"#])),
        (r#"?.exe"#, Only(&[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\sub\deep\a.exe"#])),
        (r#"??.exe"#, Only(&[])),
        (r#"*.?xe"#, Only(&[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"windows*"#, Only(&[r#"w\windows"#, r#"w\windows.old"#, r#"w\windows2"#])),
        (r#"windows.*"#, Only(&[r#"w\windows.old"#])),
        (r#"*windows*"#, Only(&[r#"w\mywindows"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows2"#])),
        (r#"*\"#, All),
        (r#"w/windows/*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"windows/*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"*"#, All),
        (r#"**"#, All),
        (r#"\*"#, All),
        (r#"*\*\*.exe"#, Only(&[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"w\**\x.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"**\x.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"**x.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"*.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"w*\*\*\x.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\**\*.exe"#, Only(&[r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"windows\*\**"#, Only(&[r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"path:*\ever*"#, Only(&[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#])),
        (r#"path:words\ever*"#, Only(&[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#])),
        (r#"path:ever*"#, Only(&[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#])),
        (r#""w\windows\*.exe""#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"w\windows\*.EXE"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"w\**\*.exe"#, Only(&[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"\**\x.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"C:\**\x.sys"#, Only(&[r#"w\windows\system32\drivers\x.sys"#])),
        (r#"*\cmd.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#])),
        (r#"?\cmd.exe"#, Only(&[])),
        (r#"w?ndows\*.exe"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#])),
        (r#"a*\"#, All),
        (r#"!*.exe \w\"#, Only(&[r#"w\mywindows"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows2"#, r#"w\windows\emptydir"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\system32"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"<*.exe|*.sys> \w\"#, Only(&[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\*.exe|*.sys"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"*\*"#, All),
        (r#"*\*\*\*\*"#, All),
        (r#"w\*\*\*\*"#, Only(&[r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\**\"#, Only(&[r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\**\**"#, Only(&[r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"**windows**"#, Only(&[r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"*windows*\*"#, Only(&[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#])),
        (r#"w\windows\"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#""w\windows\*""#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#])),
        (r#"*.exe\"#, Only(&[])),
        (r#"case1\*"#, Only(&[r#"case1\Foo.txt"#])),
        (r#"case*\foo.txt"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#])),
        (r#"CASE1\*.TXT"#, Only(&[r#"case1\Foo.txt"#])),
        (r#"*\Foo.txt"#, Only(&[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#])),
        (r#"**\*"#, All),
        (r#"**\**"#, All),
        (r#"w**\"#, Only(&[r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#])),
        (r#"*\**"#, All),
        (r#"a\"#, All),
        (r#"**\x.sys\"#, Only(&[])),
        (r#"\words\ever"#, Only(&[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#])),
        (r#"\windows\"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"\windows"#, Only(&[r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"windows\"#, Only(&[r#"w\mywindows\c.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"/windows/"#, Only(&[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
        (r#"w\windows"#, Only(&[r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#])),
    ];

    /// Queries of the battery left out, each with why goz answers otherwise.
    const DIFFERENT: &[(&str, &str)] = &[(
        r#"**\a*"#,
        r#"p\áb.txt is stored decomposed; Everything matches `a*` on the raw code points, goz folds NFC and NFD alike (DESIGN.md §3.4), so the name starts with a composed á until the diacritic folding of step S3"#,
    )];

    /// Each query left out says why, and is no golden case.
    #[test]
    fn each_difference_is_explained_and_left_out() {
        for (query, why) in DIFFERENT {
            assert!(!why.is_empty(), "{query}");
            assert!(GOLDEN.iter().all(|(golden, _)| golden != query), "{query}");
        }
    }
}

mod golden_s2 {
    // Everything 1.5's own answers to the modifiers, functions, sizes and
    // dates of step S2 of the query-language work, as goz must give them.
    //
    // The fixture tree (DESIGN.md §0), each entry with its size and date
    // modified, is mirrored as a volume below a mount prefix as long as the one
    // Everything indexed it under, so the length functions measure the same
    // paths, and each query below runs on it with the clock its battery ran at.
    // The expected entries are what a live Everything 1.5.0.1424b answered for
    // the same query over the same tree, through its IPC. Queries whose answer
    // differs for a documented reason are listed with it in `DIFFERENT`; those
    // goz refuses with a precise error, where Everything answers nothing or
    // something odd, in `REFUSED`, with Everything's count.

    use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN, VolumeIndex};
    use filesearch_core::query::{DateOrder, LocalClock, parse_query_at, run_query};
    use filesearch_core::types::{Frn, SortSpec};
    use filesearch_core::usn::record::{
        FILE_ATTRIBUTE_DIRECTORY, ParsedUsnRecord, USN_REASON_FILE_CREATE,
    };
    use std::collections::{BTreeSet, HashMap};

    /// Everything's mount prefix for the tree, character for character.
    const PREFIX: &str = r"C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\";

    /// The tree: `D` for a folder, `F` for a file, its size and date modified
    /// (FILETIME), then the path below the volume root.
    const TREE: &str = r#"D 0 134387749313416199 fx
D 0 134387741803691098 fx\case1
D 0 134387741803691098 fx\case2
D 0 134387741803696099 fx\case3
D 0 134387745361691679 fx\d2
D 0 134387741803934693 fx\dates
D 0 134387741803884599 fx\desktop
D 0 134387741803596061 fx\dia
D 0 134387749313476340 fx\dia3
D 0 134387749313476340 fx\ext
D 0 134387741803904615 fx\len
D 0 134387745361781825 fx\p
D 0 134387749313476340 fx\size
D 0 134387741803874603 fx\w
D 0 134387741803686101 fx\words
F 0 134387741803691098 fx\case1\Foo.txt
F 0 134387741803691098 fx\case2\FOO.TXT
F 0 134387741803696099 fx\case3\foo.txt
F 0 134102628000000000 fx\d2\dec2025.txt
F 0 134396385360000000 fx\d2\fut10d.txt
F 0 134390337360000000 fx\d2\fut3d.txt
F 0 134133732000000000 fx\d2\jan2026.txt
F 0 133917732000000000 fx\d2\may2025.txt
F 0 134386884000000000 fx\d2\mon1109.txt
F 0 134356644000000000 fx\d2\oct2026b.txt
F 0 134362689360000000 fx\d2\rel29d.txt
F 0 134387673360000000 fx\d2\rel2h.txt
F 0 134360097360000000 fx\d2\rel32d.txt
F 0 134382129360000000 fx\d2\rel6d12h.txt
F 0 134381661360000000 fx\d2\rel7d1h.txt
F 0 134385156000000000 fx\d2\sat1107.txt
F 0 134339364000000000 fx\d2\sep2026.txt
F 0 134386020000000000 fx\d2\sun1108.txt
F 0 132235461000000000 fx\d2\t1015.txt
F 0 134383428000000000 fx\d2\thu1105.txt
F 0 134382564000000000 fx\d2\wed1104.txt
F 0 103952484000000000 fx\d2\y1930.txt
F 0 110264004000000000 fx\d2\y1950.txt
F 0 135194724000000000 fx\d2\y2029.txt
F 0 141506244000000000 fx\d2\y2049.txt
F 0 125649867670000000 fx\dates\d1999.txt
F 0 132235470000000000 fx\dates\d2020a.txt
F 0 132539219400000000 fx\dates\d2020b.txt
F 0 132670008000000000 fx\dates\d2021.txt
F 0 133590276000000000 fx\dates\d2024may.txt
F 0 133596180000000000 fx\dates\d2024wed.txt
F 0 134380656000000000 fx\dates\d2026nov.txt
F 0 134369424000000000 fx\dates\d2026oct.txt
D 0 134387741803879603 fx\desktop\First Level First
D 0 134387741803889602 fx\desktop\other
D 0 134387741803884599 fx\desktop\First Level First\inner
F 0 134387741803879603 fx\desktop\First Level First\f.txt
F 0 134387741803884599 fx\desktop\First Level First\inner\g.txt
F 0 134387741803889602 fx\desktop\other\h.txt
F 0 134387741803462077 fx\dia\CAFÉ2.txt
F 0 134387741803472076 fx\dia\Straße.txt
F 0 134387741803482069 fx\dia\aeble.txt
F 0 134387741803566066 fx\dia\ano.txt
F 0 134387741803561061 fx\dia\año.txt
F 0 134387741803457029 fx\dia\cafe.txt
F 0 134387741803467077 fx\dia\cafénfd.txt
F 0 134387741803448891 fx\dia\café.txt
F 0 134387741803532239 fx\dia\cag.txt
F 0 134387741803507152 fx\dia\dak.txt
F 0 134387741803546057 fx\dia\file.txt
F 0 134387741803551067 fx\dia\full.txt
F 0 134387741803522238 fx\dia\istanbul.txt
F 0 134387741803517192 fx\dia\kirmizi.txt
F 0 134387741803507152 fx\dia\kırmızı.txt
F 0 134387741803507152 fx\dia\lodz.txt
F 0 134387741803581065 fx\dia\naive.txt
F 0 134387741803581065 fx\dia\naïve.txt
F 0 134387741803487065 fx\dia\oeuvre.txt
F 0 134387741803576060 fx\dia\pho.txt
F 0 134387741803571063 fx\dia\phở.txt
F 0 134387741803591066 fx\dia\q.txt
F 0 134387741803586063 fx\dia\q́.txt
F 0 134387741803497102 fx\dia\soren.txt
F 0 134387741803472076 fx\dia\strasse.txt
F 0 134387741803497102 fx\dia\søren.txt
F 0 134387741803596061 fx\dia\thdr.txt
F 0 134387741803556063 fx\dia\x2y.txt
F 0 134387741803556063 fx\dia\x²y.txt
F 0 134387741803487065 fx\dia\Æble2.txt
F 0 134387741803482069 fx\dia\æble.txt
F 0 134387741803527236 fx\dia\çağ.txt
F 0 134387741803591066 fx\dia\þðr.txt
F 0 134387741803507152 fx\dia\đak.txt
F 0 134387741803522238 fx\dia\İstanbul.txt
F 0 134387741803502145 fx\dia\łodź.txt
F 0 134387741803487065 fx\dia\œuvre.txt
F 0 134387741803566066 fx\dia\άλφα.txt
F 0 134387741803571063 fx\dia\αλφα.txt
F 0 134387741803477065 fx\dia\ẞ3.txt
F 0 134387741803532239 fx\dia\ﬁle.txt
F 0 134387741803551067 fx\dia\ｆｕｌｌ.txt
F 0 134387749313476340 fx\dia3\dzx.txt
F 0 134387749313446327 fx\dia3\eb.txt
F 0 134387749313421198 fx\dia3\hal.txt
F 0 134387749313441338 fx\dia3\ijs.txt
F 0 134387749313471329 fx\dia3\la.txt
F 0 134387749313436343 fx\dia3\na.txt
F 0 134387749313446327 fx\dia3\sun.txt
F 0 134387749313421198 fx\dia3\tarx.txt
F 0 134387749313421198 fx\dia3\ħal.txt
F 0 134387749313436343 fx\dia3\ĳs.txt
F 0 134387749313471329 fx\dia3\ŀa.txt
F 0 134387749313431265 fx\dia3\ŋa.txt
F 0 134387749313421198 fx\dia3\ŧar.txt
F 0 134387749313441338 fx\dia3\ſun.txt
F 0 134387749313471329 fx\dia3\ǆx.txt
F 0 134387749313446327 fx\dia3\əb.txt
F 0 134387749313461307 fx\dia3\ας.txt
F 0 134387749313466336 fx\dia3\ασ.txt
F 0 134387749313461307 fx\dia3\еж.txt
F 0 134387749313456327 fx\dia3\иод.txt
F 0 134387749313451339 fx\dia3\йод.txt
F 0 134387749313456327 fx\dia3\ёж.txt
D 0 134387741803744336 fx\ext\dir.txt
D 0 134387741803739334 fx\ext\folder.with.dot
F 0 134387741803711150 fx\ext\.hidden
F 0 134387741803701095 fx\ext\a.txt
F 0 134387741803701095 fx\ext\b.TXT
F 0 134387741803706101 fx\ext\c.tar.gz
F 0 134387741803724332 fx\ext\d.pdf
F 0 134387741803724332 fx\ext\e.exe
F 0 134387749313476340 fx\ext\exe
F 0 134387741803729331 fx\ext\i.jpg
F 0 134387741803734337 fx\ext\m.mpeg
F 0 134387741803706101 fx\ext\noext
F 0 134387741803739334 fx\ext\q.Txt
F 0 134387741803734337 fx\ext\two..dots
F 0 134387741803714293 fx\ext\x.mp3
F 0 134387749313476340 fx\ext\xexe.dat
F 0 134387741803719335 fx\ext\y.mp4
F 0 134387741803719335 fx\ext\z.zip
F 0 134387741803894602 fx\len\l10.abcdef
F 0 134387741803894602 fx\len\l7.abcd
F 0 134387741803904615 fx\len\lllllllllllllllllllllllll.txt
F 0 134387741803899604 fx\len\😀.txt
F 0 134387745361721664 fx\p\a#b.txt
F 0 134387745361701656 fx\p\a$b.txt
F 0 134387745361721664 fx\p\a%b.txt
F 0 134387745361721664 fx\p\a&b.txt
F 0 134387745361731693 fx\p\a'b.txt
F 0 134387745361696658 fx\p\a(b).txt
F 0 134387745361706655 fx\p\a,b.txt
F 0 134387745361776789 fx\p\a1b.txt
F 0 134387745361711656 fx\p\a;b.txt
F 0 134387745361716656 fx\p\a=b.txt
F 0 134387745361716656 fx\p\a@b.txt
F 0 134387745361746745 fx\p\a[b.txt
F 0 134387745361741751 fx\p\a^b.txt
F 0 134387745361736744 fx\p\a`b.txt
F 0 134387745361741751 fx\p\a{b.txt
F 0 134387745361701656 fx\p\a~b.txt
F 0 134387745361756736 fx\p\a b.txt
F 0 134387745361766760 fx\p\a©b.txt
F 0 134387745361751738 fx\p\a·b.txt
F 0 134387745361776789 fx\p\aéb.txt
F 0 134387745361766760 fx\p\áb.txt
F 0 134387745361781825 fx\p\aאb.txt
F 0 134387745361751738 fx\p\a—b.txt
F 0 134387745361706655 fx\p\a€b.txt
F 0 134387745361761736 fx\p\a　b.txt
F 0 134387741803744336 fx\size\s0.bin
F 1 134387741803754376 fx\size\s1.bin
F 1023 134387741803759418 fx\size\s1023.bin
F 1024 134387741803764422 fx\size\s1024.bin
F 10240 134387741803779422 fx\size\s10240.bin
F 102400 134387741803784421 fx\size\s102400.bin
F 102401 134387741803794463 fx\size\s102401.bin
F 10241 134387741803784421 fx\size\s10241.bin
F 1048576 134387741803804516 fx\size\s1048576.bin
F 1048577 134387741803809518 fx\size\s1048577.bin
F 1500 134387741803764422 fx\size\s1500.bin
F 1572864 134387741803819514 fx\size\s1572864.bin
F 1600 134387749313476340 fx\size\s1600.bin
F 2047 134387741803769925 fx\size\s2047.bin
F 2048 134387741803774425 fx\size\s2048.bin
F 2097151 134387741803829517 fx\size\s2097151.bin
F 2097152 134387741803839515 fx\size\s2097152.bin
D 0 134387741803869607 fx\w\mywindows
D 0 134387741803889602 fx\w\windows
D 0 134387741803874603 fx\w\windows.old
D 0 134387741803869607 fx\w\windows2
F 0 134387741803869607 fx\w\mywindows\c.exe
D 0 134387741803889602 fx\w\windows\emptydir
D 0 134387741803864616 fx\w\windows\sub
D 0 134387741803849517 fx\w\windows\system32
F 0 134387741803849517 fx\w\windows\cmd.exe
F 0 134387741803849517 fx\w\windows\notepad.exe
D 0 134387741803864616 fx\w\windows\sub\deep
F 0 134387741803864616 fx\w\windows\sub\deep\a.exe
D 0 134387741803859555 fx\w\windows\system32\drivers
F 0 134387741803849517 fx\w\windows\system32\cmd.exe
F 0 134387741803859555 fx\w\windows\system32\drivers\x.sys
F 0 134387741803874603 fx\w\windows.old\d.exe
F 0 134387741803869607 fx\w\windows2\b.exe
F 0 134387741803666102 fx\words\!bang.txt
F 0 134387741803641101 fx\words\123ever.txt
F 0 134387741803676097 fx\words\a+b.txt
F 0 134387741803686101 fx\words\ab12cd.txt
F 0 134387741803646096 fx\words\camelCaseEver.txt
F 0 134387741803651103 fx\words\ever's.txt
F 0 134387741803681103 fx\words\ever-and-ever.txt
F 0 134387741803631097 fx\words\ever.txt
F 0 134387741803641101 fx\words\ever123.txt
F 0 134387741803636103 fx\words\everest.txt
F 0 134387741803621122 fx\words\foo bar.txt
F 0 134387741803626101 fx\words\foo-bar.txt
F 0 134387741803616099 fx\words\foo_bar.txt
F 0 134387741803621122 fx\words\foobar.txt
F 0 134387741803661097 fx\words\foot.txt
F 0 134387741803636103 fx\words\forever.txt
F 0 134387741803671100 fx\words\gray.txt
F 0 134387741803671100 fx\words\grey.txt
F 0 134387741803651103 fx\words\hosts
F 0 134387741803656101 fx\words\hosts.txt
F 0 134387741803656101 fx\words\myhosts
F 0 134387741803626101 fx\words\never.txt
F 0 134387741803611112 fx\words\spider man.txt
F 0 134387741803601101 fx\words\spider-man.txt
F 0 134387741803601101 fx\words\spider.man.txt
F 0 134387741803611112 fx\words\spider_man.txt
F 0 134387741803606099 fx\words\spiderman.txt
F 0 134387741803666102 fx\words\wow!.txt
F 0 134387741803681103 fx\words\x(1).txt"#;

    /// The clock of a battery: UTC+3, weeks from Sunday, dates written M/D/Y
    /// (en-US), at the time it ran.
    struct Battery(i64);

    const HOUR: i64 = 36_000_000_000;

    impl LocalClock for Battery {
        fn now(&self) -> i64 {
            self.0
        }
        fn to_local(&self, utc: i64) -> Option<i64> {
            utc.checked_add(3 * HOUR)
        }
        fn to_utc(&self, local: i64) -> Option<i64> {
            local.checked_sub(3 * HOUR)
        }
        fn week_start(&self) -> u8 {
            6
        }
        fn date_order(&self) -> DateOrder {
            DateOrder::MonthDayYear
        }
    }

    /// 2026-11-10T18:28:49Z, while battery 7 ran (18:28:47-51).
    const L7: Battery = Battery(134388089290000000);
    /// 2026-11-10T18:32:12Z, while battery 8 ran (18:32:11-12).
    const L8: Battery = Battery(134388091320000000);

    fn frn(rec: u64) -> Frn {
        Frn(rec | (1u64 << 48))
    }

    fn volume() -> VolumeIndex {
        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        let mut frns: HashMap<&str, Frn> = HashMap::new();
        let mut stats = Vec::new();
        for (i, line) in TREE.lines().enumerate() {
            let mut fields = line.splitn(4, ' ');
            let (kind, size, mtime, path) = (
                fields.next().unwrap(),
                fields.next().unwrap().parse::<u64>().unwrap(),
                fields.next().unwrap().parse::<i64>().unwrap(),
                fields.next().unwrap(),
            );
            let (parent, name) = match path.rsplit_once('\\') {
                Some((parent, name)) => (frns[parent], name),
                None => (NTFS_ROOT_FRN, path),
            };
            let f = frn(1000 + i as u64);
            frns.insert(path, f);
            let is_dir = kind == "D";
            idx.insert_enum(&ParsedUsnRecord {
                major_version: 2,
                frn: f,
                parent_frn: parent,
                usn: 0,
                timestamp_ft: 0,
                reason: USN_REASON_FILE_CREATE,
                attributes: if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 },
                name: name.as_bytes().to_vec(),
                name_lossy: false,
            });
            stats.push((f, size, mtime));
        }
        for (f, size, mtime) in stats {
            idx.set_stat(f, size, mtime);
        }
        idx.optimize_storage();
        idx
    }

    fn below_fx(path: &str) -> String {
        path.strip_prefix("fx\\")
            .unwrap_or(if path == "fx" { "" } else { path })
            .to_string()
    }

    #[test]
    fn goz_answers_as_everything_does() {
        let idx = volume();
        assert_eq!(TREE.lines().count(), 228);
        let mut failures = Vec::new();
        for &(battery, query, want) in GOLDEN {
            let clock = match battery {
                "L7" => &L7,
                _ => &L8,
            };
            let want: BTreeSet<String> = want.iter().map(|p| p.to_string()).collect();
            let parsed = match parse_query_at(query, false, clock) {
                Ok(parsed) => parsed,
                Err(e) => {
                    failures.push(format!("{query}: {e}"));
                    continue;
                }
            };
            let out = run_query(&idx, PREFIX, &parsed, None, SortSpec::default(), 0, None);
            let got: BTreeSet<String> = out
                .hits
                .iter()
                .map(|h| below_fx(&String::from_utf8_lossy(&h.path)))
                .collect();
            if got != want || out.total != want.len() as u64 {
                let missing: Vec<&String> = want.difference(&got).collect();
                let extra: Vec<&String> = got.difference(&want).collect();
                failures.push(format!("{query}: missing {missing:?}, extra {extra:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ:\n{}",
            failures.len(),
            GOLDEN.len(),
            failures.join("\n")
        );
    }

    /// The queries goz refuses with an error rather than answer as Everything
    /// does (DESIGN.md §3.2-§3.3): each is refused.
    #[test]
    fn goz_refuses_what_it_cannot_read() {
        for &(query, _everything_found) in REFUSED {
            assert!(parse_query_at(query, false, &L8).is_err(), "{query}");
        }
    }

    /// The battery, the query, and the entries Everything found, below `fx`.
    #[rustfmt::skip]
    const GOLDEN: &[(&str, &str, &[&str])] = &[
        (r#"L7"#, r#"case:Foo"#, &[r#"case1\Foo.txt"#]),
        (r#"L7"#, r#"case:FOO"#, &[r#"case2\FOO.TXT"#]),
        (r#"L7"#, r#"case:foo"#, &[r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"nocase:FOO"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"no-case:FOO"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"case:"#, &[r#""#, r#"case1"#, r#"case1\Foo.txt"#, r#"case2"#, r#"case2\FOO.TXT"#, r#"case3"#, r#"case3\foo.txt"#, r#"d2"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other"#, r#"desktop\other\h.txt"#, r#"dia"#, r#"dia3"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext"#, r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"len"#, r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"size"#, r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#, r#"w"#, r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#, r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"?case: Foo"#, &[r#"case1\Foo.txt"#]),
        (r#"L7"#, r#"::case:Foo"#, &[r#"case1\Foo.txt"#]),
        (r#"L7"#, r#"case:<Foo FOO>"#, &[]),
        (r#"L7"#, r#"case:nocase:Foo"#, &[r#"case1\Foo.txt"#]),
        (r#"L7"#, r#"nocase:case:Foo"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"path:words"#, &[r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"words"#, &[r#"words"#]),
        (r#"L7"#, r#"nopath:words"#, &[r#"words"#]),
        (r#"L7"#, r#"path:words ever"#, &[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"\:words ever"#, &[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"file: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"folder: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"files: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"folders: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"dir: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"folder:dot"#, &[r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"file:dot"#, &[r#"ext\two..dots"#]),
        (r#"L7"#, r#"file: folder: \ext\"#, &[]),
        (r#"L7"#, r#"folder:dir"#, &[r#"ext\dir.txt"#, r#"w\windows\emptydir"#]),
        (r#"L7"#, r#"whole:hosts"#, &[r#"words\hosts"#]),
        (r#"L7"#, r#"exact:hosts"#, &[r#"words\hosts"#]),
        (r#"L7"#, r#"wfn:hosts"#, &[r#"words\hosts"#]),
        (r#"L7"#, r#"whole-filename:hosts"#, &[r#"words\hosts"#]),
        (r#"L7"#, r#"entire:hosts"#, &[r#"words\hosts"#]),
        (r#"L7"#, r#"whole:hosts.txt"#, &[r#"words\hosts.txt"#]),
        (r#"L7"#, r#"whole:HOSTS"#, &[r#"words\hosts"#]),
        (r#"L7"#, r#"startwith:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"start-with:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"^:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"endwith:hosts"#, &[r#"words\hosts"#, r#"words\myhosts"#]),
        (r#"L7"#, r#"$:hosts"#, &[r#"words\hosts"#, r#"words\myhosts"#]),
        (r#"L7"#, r#"endwith:ever"#, &[]),
        (r#"L7"#, r#"endwith:.txt"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other\h.txt"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\dir.txt"#, r#"ext\q.Txt"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts.txt"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"startwith:*ver"#, &[]),
        (r#"L7"#, r#"ww:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"ww:spider"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#]),
        (r#"L7"#, r#"ww:man"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#]),
        (r#"L7"#, r#"ww:foo"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#]),
        (r#"L7"#, r#"ww:bar"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#]),
        (r#"L7"#, r#"ww:123"#, &[]),
        (r#"L7"#, r#"ww:ever's"#, &[r#"words\ever's.txt"#]),
        (r#"L7"#, r#"ww:case"#, &[]),
        (r#"L7"#, r#"ww:Ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"wholeword:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"whole-word:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"whole-words:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"ww:spider-man"#, &[r#"words\spider-man.txt"#]),
        (r#"L7"#, r#"ww:"spider man""#, &[r#"words\spider man.txt"#]),
        (r#"L7"#, r#"ww:ab12cd"#, &[r#"words\ab12cd.txt"#]),
        (r#"L7"#, r#"ww:ab"#, &[r#"p\áb.txt"#]),
        (r#"L7"#, r#"ww:12"#, &[]),
        (r#"L7"#, r#"ww:txt"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other\h.txt"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\dir.txt"#, r#"ext\q.Txt"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts.txt"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"ww:*ever"#, &[]),
        (r#"L7"#, r#"ww:ev*"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"prefix:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"prefix:man"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#]),
        (r#"L7"#, r#"prefix:foo"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"prefix:bar"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#]),
        (r#"L7"#, r#"prefix:ab"#, &[r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"p\áb.txt"#, r#"words\ab12cd.txt"#]),
        (r#"L7"#, r#"prefix:12"#, &[r#"words\123ever.txt"#]),
        (r#"L7"#, r#"prefix:case"#, &[r#"case1"#, r#"case2"#, r#"case3"#]),
        (r#"L7"#, r#"suffix:ever"#, &[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"suffix:man"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"suffix:foo"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#]),
        (r#"L7"#, r#"suffix:bar"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#]),
        (r#"L7"#, r#"suffix:hosts"#, &[r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#]),
        (r#"L7"#, r#"suffix:cd"#, &[r#"len\l7.abcd"#, r#"words\ab12cd.txt"#]),
        (r#"L7"#, r#"suffix:12"#, &[]),
        (r#"L7"#, r#"nopunc:spiderman"#, &[r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"ignore-punctuation:spiderman"#, &[r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"nows:spiderman"#, &[r#"words\spider man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"ignore-whitespace:spiderman"#, &[r#"words\spider man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"nopunc:nows:spiderman"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"nopunc:foobar"#, &[r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#]),
        (r#"L7"#, r#"nows:foobar"#, &[r#"words\foo bar.txt"#, r#"words\foobar.txt"#]),
        (r#"L7"#, r#"nopunc:ab"#, &[r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\áb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#]),
        (r#"L7"#, r#"len:7 \len\"#, &[r#"len\l7.abcd"#]),
        (r#"L7"#, r#"len:10 \len\"#, &[r#"len\l10.abcdef"#]),
        (r#"L7"#, r#"len:>20 \len\"#, &[r#"len\lllllllllllllllllllllllll.txt"#]),
        (r#"L7"#, r#"len:<8 \len\"#, &[r#"len\l7.abcd"#, r#"len\😀.txt"#]),
        (r#"L7"#, r#"len:6 \len\"#, &[r#"len\😀.txt"#]),
        (r#"L7"#, r#"len:5 \len\"#, &[]),
        (r#"L7"#, r#"len:7..10 \len\"#, &[r#"len\l10.abcdef"#, r#"len\l7.abcd"#]),
        (r#"L7"#, r#"path:len:>100 \len\"#, &[r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#]),
        (r#"L7"#, r#"name-length:7 \len\"#, &[r#"len\l7.abcd"#]),
        (r#"L7"#, r#"namelen:7"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"desktop"#, r#"dia3\dzx.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\sun.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\ﬁle.txt"#, r#"ext\.hidden"#, r#"ext\dir.txt"#, r#"len\l7.abcd"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"w\windows"#, r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"words\a+b.txt"#, r#"words\myhosts"#]),
        (r#"L7"#, r#"full-path-length:>200"#, &[]),
        (r#"L7"#, r#"len:"#, &[r#""#, r#"case1"#, r#"case1\Foo.txt"#, r#"case2"#, r#"case2\FOO.TXT"#, r#"case3"#, r#"case3\foo.txt"#, r#"d2"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other"#, r#"desktop\other\h.txt"#, r#"dia"#, r#"dia3"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext"#, r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"len"#, r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"size"#, r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#, r#"w"#, r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#, r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"ext:txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:TXT \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:.txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:*.txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:*txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:mp* \ext\"#, &[r#"ext\m.mpeg"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#]),
        (r#"L7"#, r#"ext:mp? \ext\"#, &[r#"ext\x.mp3"#, r#"ext\y.mp4"#]),
        (r#"L7"#, r#"ext: \ext\"#, &[r#"ext\exe"#, r#"ext\noext"#]),
        (r#"L7"#, r#"ext:txt;exe \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:txt ext:exe \ext\"#, &[]),
        (r#"L7"#, r#"!ext:txt \ext\"#, &[r#"ext\.hidden"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"ext:gz \ext\"#, &[r#"ext\c.tar.gz"#]),
        (r#"L7"#, r#"ext:tar.gz \ext\"#, &[r#"ext\c.tar.gz"#]),
        (r#"L7"#, r#"ext:dot \ext\"#, &[]),
        (r#"L7"#, r#"ext:dots \ext\"#, &[r#"ext\two..dots"#]),
        (r#"L7"#, r#"ext:hidden \ext\"#, &[r#"ext\.hidden"#]),
        (r#"L7"#, r#"ext:txt|ext:exe \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"case:ext:TXT \ext\"#, &[r#"ext\b.TXT"#]),
        (r#"L7"#, r#"case:ext:txt \ext\"#, &[r#"ext\a.txt"#]),
        (r#"L7"#, r#"extension:t \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\xexe.dat"#]),
        (r#"L7"#, r#"extension:mp \ext\"#, &[r#"ext\m.mpeg"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#]),
        (r#"L7"#, r#"!extension: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\noext"#]),
        (r#"L7"#, r#"ext:t \ext\"#, &[]),
        (r#"L7"#, r#"ext:"txt;exe" \ext\"#, &[]),
        (r#"L7"#, r#"size:1kb \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#]),
        (r#"L7"#, r#"size:=1kb \size\"#, &[r#"size\s1024.bin"#]),
        (r#"L7"#, r#"size:==1kb \size\"#, &[r#"size\s1024.bin"#]),
        (r#"L7"#, r#"size:>1kb \size\"#, &[r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:>=1kb \size\"#, &[r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:<1kb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#]),
        (r#"L7"#, r#"size:<=1kb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#]),
        (r#"L7"#, r#"size:1kb..2kb \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:1kb-2kb \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:!=1kb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:!1kb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:1024 \size\"#, &[r#"size\s1024.bin"#]),
        (r#"L7"#, r#"size:1500 \size\"#, &[r#"size\s1500.bin"#]),
        (r#"L7"#, r#"size:1.5kb \size\"#, &[r#"size\s1600.bin"#]),
        (r#"L7"#, r#"size:1.5mb \size\"#, &[r#"size\s1572864.bin"#]),
        (r#"L7"#, r#"size:1mb \size\"#, &[r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2097151.bin"#]),
        (r#"L7"#, r#"size:>1mb \size\"#, &[r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:<2mb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#]),
        (r#"L7"#, r#"size:tiny \size\"#, &[r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:empty \size\"#, &[r#"size\s0.bin"#]),
        (r#"L7"#, r#"size:small \size\"#, &[r#"size\s102400.bin"#, r#"size\s10241.bin"#]),
        (r#"L7"#, r#"size:medium \size\"#, &[r#"size\s102401.bin"#, r#"size\s1048576.bin"#]),
        (r#"L7"#, r#"size:large \size\"#, &[r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size: \size\"#, &[r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:unknown \size\"#, &[]),
        (r#"L7"#, r#"size:1024;2048 \size\"#, &[r#"size\s1024.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:<1024|2048> \size\"#, &[r#"size\s1024.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:1kib \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#]),
        (r#"L7"#, r#"size:1k \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#]),
        (r#"L7"#, r#"size:1KB \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#]),
        (r#"L7"#, r#"size:2mb \size\"#, &[r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:>1mb size:<2mb \size\"#, &[r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2097151.bin"#]),
        (r#"L7"#, r#"size:10kb..1mb \size\"#, &[r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#]),
        (r#"L7"#, r#"!size:1kb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:0 \size\"#, &[r#"size\s0.bin"#]),
        (r#"L7"#, r#"size:1b \size\"#, &[r#"size\s1.bin"#]),
        (r#"L7"#, r#"size:2kb.. \size\"#, &[r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:..1kb \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#]),
        (r#"L7"#, r#"size:1048576 \size\"#, &[r#"size\s1048576.bin"#]),
        (r#"L7"#, r#"size:>1048576 \size\"#, &[r#"size\s1048577.bin"#, r#"size\s1572864.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"dm:2020 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"dm:20 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"dm:99 \dates\"#, &[r#"dates\d1999.txt"#]),
        (r#"L7"#, r#"dm:2020-01 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020-01-15 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020-01-15T10 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020-01-15T10:30 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020-01-15T11 \dates\"#, &[]),
        (r#"L7"#, r#"dm:20200115 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:200115 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:1/15/2020 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:01/2020 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020/01 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020/01/15 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:jan \dates\"#, &[]),
        (r#"L7"#, r#"dm:january \dates\"#, &[]),
        (r#"L7"#, r#"dm:may \dates\"#, &[]),
        (r#"L7"#, r#"dm:wed \dates\"#, &[]),
        (r#"L7"#, r#"dm:wednesday \dates\"#, &[]),
        (r#"L7"#, r#"dm:mtd \dates\"#, &[r#"dates\d2026nov.txt"#]),
        (r#"L7"#, r#"dm:ytd \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:qtd \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:today \dates\"#, &[]),
        (r#"L7"#, r#"dm:yesterday \dates\"#, &[]),
        (r#"L7"#, r#"dm:thisweek \dates\"#, &[]),
        (r#"L7"#, r#"dm:currentweek \dates\"#, &[]),
        (r#"L7"#, r#"dm:lastweek \dates\"#, &[]),
        (r#"L7"#, r#"dm:prevweek \dates\"#, &[r#"dates\d2026nov.txt"#]),
        (r#"L7"#, r#"dm:previousweek \dates\"#, &[r#"dates\d2026nov.txt"#]),
        (r#"L7"#, r#"dm:prev2weeks \dates\"#, &[r#"dates\d2026nov.txt"#]),
        (r#"L7"#, r#"dm:thismonth \dates\"#, &[r#"dates\d2026nov.txt"#]),
        (r#"L7"#, r#"dm:lastmonth \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:last2months \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:past2months \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:pastmonth \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:lastyear \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:thisyear \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:nextweek \dates\"#, &[]),
        (r#"L7"#, r#"dm:comingweek \dates\"#, &[]),
        (r#"L7"#, r#"dm:next2days \dates\"#, &[]),
        (r#"L7"#, r#"dm:tomorrow \dates\"#, &[]),
        (r#"L7"#, r#"dm:now \dates\"#, &[]),
        (r#"L7"#, r#"dm:30days \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:last30days \dates\"#, &[r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:3weeks \dates\"#, &[r#"dates\d2026nov.txt"#]),
        (r#"L7"#, r#"dm:>2020 \dates\"#, &[r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:>=2020 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:<2020 \dates\"#, &[r#"dates\d1999.txt"#]),
        (r#"L7"#, r#"dm:<=2020 \dates\"#, &[r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"dm:2020..2021 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#]),
        (r#"L7"#, r#"dm:2020-2021 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#]),
        (r#"L7"#, r#"dm:!2020 \dates\"#, &[r#"dates\d1999.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:!=2020 \dates\"#, &[r#"dates\d1999.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:2020;2024 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#]),
        (r#"L7"#, r#"date:2020 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"datemodified:2020 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"date-modified:2020 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"dm:unknown \dates\"#, &[]),
        (r#"L7"#, r#"dm: \dates\"#, &[r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#]),
        (r#"L7"#, r#"dm:2020-1-15 \dates\"#, &[r#"dates\d2020a.txt"#]),
        (r#"L7"#, r#"dm:2020-13 \dates\"#, &[r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows\"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"infolder:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"in-folder:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"nosubfolders:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"no-sub-folders:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\W\WINDOWS"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"!parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows \w\"#, &[r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows|parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows\system32"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows;C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows\system32"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows *.exe"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\win*"#, &[]),
        (r#"L7"#, r#"ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"c: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"!c: \words\"#, &[]),
        (r#"L7"#, r#"d: \words\"#, &[]),
        (r#"L7"#, r#"c:|d: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"c:\ \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"C: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"c:spider"#, &[]),
        (r#"L7"#, r#"audio:"#, &[r#"ext\x.mp3"#]),
        (r#"L7"#, r#"zip:"#, &[r#"ext\c.tar.gz"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"doc: \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"exe:"#, &[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L7"#, r#"image:"#, &[r#"ext\i.jpg"#]),
        (r#"L7"#, r#"video:"#, &[r#"ext\m.mpeg"#, r#"ext\y.mp4"#]),
        (r#"L7"#, r#"pic:"#, &[r#"ext\i.jpg"#]),
        (r#"L7"#, r#"audio:|video:"#, &[r#"ext\m.mpeg"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#]),
        (r#"L7"#, r#"!exe: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"audio:x"#, &[r#"ext\x.mp3"#]),
        (r#"L7"#, r#"name:spider"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"stem:spider \words\"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"stem:txt \ext\"#, &[r#"ext\dir.txt"#]),
        (r#"L7"#, r#"extension:txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"full-path:windows\cmd"#, &[r#"w\windows\cmd.exe"#]),
        (r#"L7"#, r#"location:windows"#, &[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"path-part:windows"#, &[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"pp:windows"#, &[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"basename:hosts"#, &[r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#]),
        (r#"L7"#, r#"name:hosts"#, &[r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#]),
        (r#"L7"#, r#"?ww: ever spider"#, &[]),
        (r#"L7"#, r#"?path: words ever"#, &[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"?nopunc: spiderman"#, &[r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"dm:50 \d2\"#, &[r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:49 \d2\"#, &[r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:30 \d2\"#, &[]),
        (r#"L7"#, r#"dm:29 \d2\"#, &[r#"d2\y2029.txt"#]),
        (r#"L7"#, r#"dm:jan \d2\"#, &[r#"d2\jan2026.txt"#]),
        (r#"L7"#, r#"dm:january \d2\"#, &[r#"d2\jan2026.txt"#]),
        (r#"L7"#, r#"dm:may \d2\"#, &[]),
        (r#"L7"#, r#"dm:nov \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:november \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:oct \d2\"#, &[r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#]),
        (r#"L7"#, r#"dm:dec \d2\"#, &[r#"d2\dec2025.txt"#]),
        (r#"L7"#, r#"dm:monday \d2\"#, &[r#"d2\mon1109.txt"#]),
        (r#"L7"#, r#"dm:wed \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:thu \d2\"#, &[r#"d2\thu1105.txt"#]),
        (r#"L7"#, r#"dm:sat \d2\"#, &[r#"d2\sat1107.txt"#]),
        (r#"L7"#, r#"dm:sun \d2\"#, &[r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:thisweek \d2\"#, &[r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:currentweek \d2\"#, &[r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:lastweek \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:last1week \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:1week \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:pastweek \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:prevweek \d2\"#, &[r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:previousweek \d2\"#, &[r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:prevmonth \d2\"#, &[r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#]),
        (r#"L7"#, r#"dm:previousmonth \d2\"#, &[r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#]),
        (r#"L7"#, r#"dm:prevyear \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\may2025.txt"#]),
        (r#"L7"#, r#"dm:lastmonth \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:pastmonth \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:thismonth \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:currentmonth \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:lastyear \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:pastyear \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:thisyear \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:currentyear \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:prev2months \d2\"#, &[r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\sep2026.txt"#]),
        (r#"L7"#, r#"dm:last2weeks \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:7days \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:today \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:yesterday \d2\"#, &[r#"d2\mon1109.txt"#]),
        (r#"L7"#, r#"dm:tomorrow \d2\"#, &[]),
        (r#"L7"#, r#"dm:nextweek \d2\"#, &[r#"d2\fut10d.txt"#]),
        (r#"L7"#, r#"dm:comingweek \d2\"#, &[r#"d2\fut10d.txt"#]),
        (r#"L7"#, r#"dm:next5days \d2\"#, &[r#"d2\fut3d.txt"#]),
        (r#"L7"#, r#"dm:coming5days \d2\"#, &[r#"d2\fut3d.txt"#]),
        (r#"L7"#, r#"dm:nextmonth \d2\"#, &[]),
        (r#"L7"#, r#"dm:now \d2\"#, &[]),
        (r#"L7"#, r#"dm:>now \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:<now \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:>today \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:>=today \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:<yesterday \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:2hours \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:3hours \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:1hour \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:mtd \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:qtd \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:ytd \d2\"#, &[r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:lastweek..today \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026-11-04..2026-11-08 \d2\"#, &[r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026-11-08..2026-11-04 \d2\"#, &[r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2020-01-15T10:00..2020-01-15T10:20 \d2\"#, &[r#"d2\t1015.txt"#]),
        (r#"L7"#, r#"dm:>=2020-01-15T10:15 \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:2020-01-15T10:15:00 \d2\"#, &[r#"d2\t1015.txt"#]),
        (r#"L7"#, r#"dm:11/2026 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026/11 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:11/4/2026 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:4/11/2026 \d2\"#, &[]),
        (r#"L7"#, r#"dm:2026-11 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:202611 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:261104 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:20261104 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"nopunc:ab \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\áb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#]),
        (r#"L7"#, r#"nows:ab \p\"#, &[r#"p\a b.txt"#, r#"p\áb.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"nopunc:nows:ab \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\áb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"ww:a \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"ww:b \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"prefix:b \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"suffix:a \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"ww:ab \p\"#, &[r#"p\áb.txt"#]),
        (r#"L7"#, r#"len:7 \p\"#, &[r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"len:8 \p\"#, &[r#"p\a(b).txt"#]),
        (r#"L7"#, r#"size:<1kb dm:>2020 \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#]),
        (r#"L7"#, r#"size:<1kb|2048> \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:>1kb <\size\>"#, &[r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"dm:<2021 \dates\"#, &[r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#]),
        (r#"L7"#, r#"dm:<2021|2024> \dates\"#, &[r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#]),
        (r#"L7"#, r#"ext:ar.gz \ext\"#, &[]),
        (r#"L7"#, r#"ext:tar \ext\"#, &[]),
        (r#"L7"#, r#"ext:.tar.gz \ext\"#, &[r#"ext\c.tar.gz"#]),
        (r#"L7"#, r#"ext:txt|exe \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\q.Txt"#, r#"ext\xexe.dat"#]),
        (r#"L7"#, r#"ext:txt;;exe \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\noext"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:; \ext\"#, &[r#"ext\exe"#, r#"ext\noext"#]),
        (r#"L7"#, r#"!case:foo \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"case:!foo \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"!size: \size\"#, &[r#"size\s0.bin"#]),
        (r#"L7"#, r#"!file: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"case:<Foo|FOO>"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#]),
        (r#"L7"#, r#"case:<foo bar>"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#]),
        (r#"L7"#, r#"<case:Foo>"#, &[r#"case1\Foo.txt"#]),
        (r#"L7"#, r#"ww:<ever|spider>"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#]),
        (r#"L7"#, r#"!ww:ever \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"\windows\"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"\windows"#, &[r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"windows\"#, &[r#"w\mywindows\c.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"/windows/"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"\words\ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"path:*\ever*"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"path:words\ever*"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"path:ever*"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"nopath:windows\cmd.exe"#, &[]),
        (r#"L7"#, r#"name:*.exe"#, &[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L7"#, r#"case:W*\c*"#, &[]),
        (r#"L7"#, r#"case:w*\c*"#, &[r#"w\windows\cmd.exe"#, r#"words\camelCaseEver.txt"#]),
        (r#"L7"#, r#""w\windows\*.exe""#, &[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#]),
        (r#"L7"#, r#"w\windows\*.EXE"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#]),
        (r#"L7"#, r#"\ \words\"#, &[]),
        (r#"L7"#, r#"\|foo"#, &[r#""#, r#"case1"#, r#"case1\Foo.txt"#, r#"case2"#, r#"case2\FOO.TXT"#, r#"case3"#, r#"case3\foo.txt"#, r#"d2"#, r#"dates"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\inner"#, r#"desktop\other"#, r#"dia"#, r#"dia3"#, r#"ext"#, r#"ext\dir.txt"#, r#"ext\folder.with.dot"#, r#"len"#, r#"p"#, r#"size"#, r#"w"#, r#"w\mywindows"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows2"#, r#"w\windows\emptydir"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\system32"#, r#"w\windows\system32\drivers"#, r#"words"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"!\ \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"\ \"#, &[r#""#, r#"case1"#, r#"case2"#, r#"case3"#, r#"d2"#, r#"dates"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\inner"#, r#"desktop\other"#, r#"dia"#, r#"dia3"#, r#"ext"#, r#"ext\dir.txt"#, r#"ext\folder.with.dot"#, r#"len"#, r#"p"#, r#"size"#, r#"w"#, r#"w\mywindows"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows2"#, r#"w\windows\emptydir"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\system32"#, r#"w\windows\system32\drivers"#, r#"words"#]),
        (r#"L7"#, r#""\""#, &[r#""#, r#"case1"#, r#"case2"#, r#"case3"#, r#"d2"#, r#"dates"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\inner"#, r#"desktop\other"#, r#"dia"#, r#"dia3"#, r#"ext"#, r#"ext\dir.txt"#, r#"ext\folder.with.dot"#, r#"len"#, r#"p"#, r#"size"#, r#"w"#, r#"w\mywindows"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows2"#, r#"w\windows\emptydir"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\system32"#, r#"w\windows\system32\drivers"#, r#"words"#]),
        (r#"L7"#, r#"c:\"#, &[r#""#, r#"case1"#, r#"case1\Foo.txt"#, r#"case2"#, r#"case2\FOO.TXT"#, r#"case3"#, r#"case3\foo.txt"#, r#"d2"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other"#, r#"desktop\other\h.txt"#, r#"dia"#, r#"dia3"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext"#, r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"len"#, r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"size"#, r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#, r#"w"#, r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#, r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"!c:\"#, &[]),
        (r#"L7"#, r#"foo " " bar"#, &[r#"words\foo bar.txt"#]),
        (r#"L7"#, r#""foo bar"|ever"#, &[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"startwith:foo bar"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#]),
        (r#"L7"#, r#"endwith:.txt ever"#, &[r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"whole:"foo bar.txt""#, &[r#"words\foo bar.txt"#]),
        (r#"L7"#, r#"whole:foo*"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"whole:*.txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\dir.txt"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"startwith:a \ext\"#, &[r#"ext\a.txt"#]),
        (r#"L7"#, r#"path:startwith:c:\users \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"path:endwith:.txt \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts.txt"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"dm:tue \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:tuesday \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"ext:exe \ext\"#, &[r#"ext\e.exe"#]),
        (r#"L7"#, r#"nopunc:a.b \p\"#, &[]),
        (r#"L7"#, r#"nopunc:"a b" \p\"#, &[r#"p\a b.txt"#, r#"p\a　b.txt"#]),
        (r#"L7"#, r#"nopunc:a_b \p\"#, &[]),
        (r#"L7"#, r#"size:1.6kb \size\"#, &[]),
        (r#"L7"#, r#"size:1.56kb \size\"#, &[r#"size\s1600.bin"#]),
        (r#"L7"#, r#"path:\ \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"nopath:\ \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"/ \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"\\ \ext\"#, &[]),
        (r#"L7"#, r#""\" \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"path:"\" \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"stem: \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"stem:hidden \ext\"#, &[]),
        (r#"L7"#, r#"stem:.hidden \ext\"#, &[]),
        (r#"L7"#, r#"extension:hidden \ext\"#, &[r#"ext\.hidden"#]),
        (r#"L7"#, r#"extension: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"extlen:3 \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\i.jpg"#, r#"ext\q.Txt"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"extension-length:3 \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\i.jpg"#, r#"ext\q.Txt"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"extlen:0 \ext\"#, &[r#"ext\exe"#, r#"ext\noext"#]),
        (r#"L7"#, r#"name-length:5 \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\i.jpg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"path-part-length:>10 \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"location: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"location:ext \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"parent-name:ext"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"parent-name:fx"#, &[r#"case1"#, r#"case2"#, r#"case3"#, r#"d2"#, r#"dates"#, r#"desktop"#, r#"dia"#, r#"dia3"#, r#"ext"#, r#"len"#, r#"p"#, r#"size"#, r#"w"#, r#"words"#]),
        (r#"L7"#, r#"parent-name:windows"#, &[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"parent-name:"First Level First""#, &[r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#]),
        (r#"L7"#, r#"name: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"full-path: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"len:>5 \ext\"#, &[r#"ext\.hidden"#, r#"ext\c.tar.gz"#, r#"ext\dir.txt"#, r#"ext\folder.with.dot"#, r#"ext\m.mpeg"#, r#"ext\two..dots"#, r#"ext\xexe.dat"#]),
        (r#"L7"#, r#"len:5 \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\i.jpg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\x.mp3"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"size: \ext\"#, &[]),
        (r#"L7"#, r#"size:unknown \ext\"#, &[]),
        (r#"L7"#, r#"!size: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"?file: dot"#, &[r#"ext\two..dots"#]),
        (r#"L7"#, r#"?folder: dot"#, &[r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"?folder: dot ?file: x"#, &[]),
        (r#"L7"#, r#"nofile:dot"#, &[r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"no-folder: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"no-files: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"folders-only: \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L7"#, r#"files-only: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"file:folder: \ext\"#, &[]),
        (r#"L7"#, r#"folder:!dot \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"dir:!dot \ext\"#, &[r#"ext\dir.txt"#]),
        (r#"L7"#, r#"file:!dot \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"startwith:ever endwith:.txt"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L7"#, r#"whole:ever.txt"#, &[r#"words\ever.txt"#]),
        (r#"L7"#, r#"ww:ever.txt"#, &[r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"ww:txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\dir.txt"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"prefix:ever.t"#, &[r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"suffix:r.txt"#, &[r#"dia3\ŧar.txt"#, r#"dia\thdr.txt"#, r#"dia\þðr.txt"#, r#"ext\dir.txt"#, r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L7"#, r#"nopunc:ww:spiderman"#, &[r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"nopunc:startwith:spiderman"#, &[r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"nows:endwith:man.txt"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L7"#, r#"case:ww:Ever"#, &[]),
        (r#"L7"#, r#"case:ww:ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#]),
        (r#"L7"#, r#"case:prefix:Ever"#, &[]),
        (r#"L7"#, r#"?case: foo nocase:FOO"#, &[r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L7"#, r#"starall:windows*.exe"#, &[]),
        (r#"L7"#, r#"starall:w*x.sys"#, &[]),
        (r#"L7"#, r#"starall:*\windows\*.exe"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L7"#, r#"star-all:w\*.exe"#, &[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L7"#, r#"no-star-all:w\*.exe"#, &[]),
        (r#"L7"#, r#"nowildcards:*.exe"#, &[]),
        (r#"L7"#, r#"no-wildcards:x(1).txt"#, &[r#"words\x(1).txt"#]),
        (r#"L7"#, r#"no-filename-wildcards:*.exe"#, &[]),
        (r#"L7"#, r#"filename-wildcards:*.exe"#, &[r#"ext\e.exe"#, r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L7"#, r#"metric:size:1kb \size\"#, &[r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#]),
        (r#"L7"#, r#"metric:size:=1kb \size\"#, &[]),
        (r#"L7"#, r#"metric:size:1000 \size\"#, &[]),
        (r#"L7"#, r#"size:2kb..1kb \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:1kb;2kb \size\"#, &[r#"size\s1024.bin"#, r#"size\s1500.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#]),
        (r#"L7"#, r#"size:!=0 \size\"#, &[r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L7"#, r#"size:huge;gigantic \size\"#, &[]),
        (r#"L7"#, r#"len:!7 \len\"#, &[r#"len\l10.abcdef"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#]),
        (r#"L7"#, r#"namelen:>9 \len\"#, &[r#"len\l10.abcdef"#, r#"len\lllllllllllllllllllllllll.txt"#]),
        (r#"L7"#, r#"fullpathlen:>130 \len\"#, &[r#"len\l10.abcdef"#, r#"len\lllllllllllllllllllllllll.txt"#]),
        (r#"L7"#, r#"ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w ext:exe"#, &[r#"w\mywindows\c.exe"#, r#"w\windows.old\d.exe"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L7"#, r#"!ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w exe:"#, &[r#"ext\e.exe"#]),
        (r#"L7"#, r#"ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows\"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w"#, &[r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#]),
        (r#"L7"#, r#"ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows;C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\ext dot"#, &[r#"ext\folder.with.dot"#, r#"ext\two..dots"#]),
        (r#"L7"#, r#"parent:"C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\desktop\First Level First""#, &[r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\desktop\first level first\"#, &[]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx"#, &[r#"case1"#, r#"case2"#, r#"case3"#, r#"d2"#, r#"dates"#, r#"desktop"#, r#"dia"#, r#"dia3"#, r#"ext"#, r#"len"#, r#"p"#, r#"size"#, r#"w"#, r#"words"#]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\nosuch"#, &[]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows\cmd.exe"#, &[]),
        (r#"L7"#, r#"ancestor:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows\cmd.exe"#, &[]),
        (r#"L7"#, r#"parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows|parent:C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\ext"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"parent:<C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w\windows|C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\ext>"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\system32"#]),
        (r#"L7"#, r#"d:|ext:exe \ext\"#, &[r#"ext\e.exe"#]),
        (r#"L7"#, r#"c:|nosuch"#, &[r#""#, r#"case1"#, r#"case1\Foo.txt"#, r#"case2"#, r#"case2\FOO.TXT"#, r#"case3"#, r#"case3\foo.txt"#, r#"d2"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other"#, r#"desktop\other\h.txt"#, r#"dia"#, r#"dia3"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext"#, r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"len"#, r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"size"#, r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#, r#"w"#, r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#, r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"!d: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"C:\ \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"c:\| \ext\"#, &[r#""#, r#"case1"#, r#"case1\Foo.txt"#, r#"case2"#, r#"case2\FOO.TXT"#, r#"case3"#, r#"case3\foo.txt"#, r#"d2"#, r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#, r#"dates"#, r#"dates\d1999.txt"#, r#"dates\d2020a.txt"#, r#"dates\d2020b.txt"#, r#"dates\d2021.txt"#, r#"dates\d2024may.txt"#, r#"dates\d2024wed.txt"#, r#"dates\d2026nov.txt"#, r#"dates\d2026oct.txt"#, r#"desktop"#, r#"desktop\First Level First"#, r#"desktop\First Level First\f.txt"#, r#"desktop\First Level First\inner"#, r#"desktop\First Level First\inner\g.txt"#, r#"desktop\other"#, r#"desktop\other\h.txt"#, r#"dia"#, r#"dia3"#, r#"dia3\dzx.txt"#, r#"dia3\eb.txt"#, r#"dia3\hal.txt"#, r#"dia3\ijs.txt"#, r#"dia3\la.txt"#, r#"dia3\na.txt"#, r#"dia3\sun.txt"#, r#"dia3\tarx.txt"#, r#"dia3\ħal.txt"#, r#"dia3\ĳs.txt"#, r#"dia3\ŀa.txt"#, r#"dia3\ŋa.txt"#, r#"dia3\ŧar.txt"#, r#"dia3\ſun.txt"#, r#"dia3\ǆx.txt"#, r#"dia3\əb.txt"#, r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#, r#"dia3\еж.txt"#, r#"dia3\иод.txt"#, r#"dia3\йод.txt"#, r#"dia3\ёж.txt"#, r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\aeble.txt"#, r#"dia\ano.txt"#, r#"dia\año.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\cag.txt"#, r#"dia\dak.txt"#, r#"dia\file.txt"#, r#"dia\full.txt"#, r#"dia\istanbul.txt"#, r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#, r#"dia\lodz.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#, r#"dia\oeuvre.txt"#, r#"dia\pho.txt"#, r#"dia\phở.txt"#, r#"dia\q.txt"#, r#"dia\q́.txt"#, r#"dia\soren.txt"#, r#"dia\strasse.txt"#, r#"dia\søren.txt"#, r#"dia\thdr.txt"#, r#"dia\x2y.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"ext"#, r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#, r#"len"#, r#"len\l10.abcdef"#, r#"len\l7.abcd"#, r#"len\lllllllllllllllllllllllll.txt"#, r#"len\😀.txt"#, r#"p"#, r#"p\a#b.txt"#, r#"p\a$b.txt"#, r#"p\a%b.txt"#, r#"p\a&b.txt"#, r#"p\a'b.txt"#, r#"p\a(b).txt"#, r#"p\a,b.txt"#, r#"p\a1b.txt"#, r#"p\a;b.txt"#, r#"p\a=b.txt"#, r#"p\a@b.txt"#, r#"p\a[b.txt"#, r#"p\a^b.txt"#, r#"p\a`b.txt"#, r#"p\a{b.txt"#, r#"p\a~b.txt"#, r#"p\a b.txt"#, r#"p\a©b.txt"#, r#"p\a·b.txt"#, r#"p\aéb.txt"#, r#"p\áb.txt"#, r#"p\aאb.txt"#, r#"p\a—b.txt"#, r#"p\a€b.txt"#, r#"p\a　b.txt"#, r#"size"#, r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#, r#"w"#, r#"w\mywindows"#, r#"w\mywindows\c.exe"#, r#"w\windows"#, r#"w\windows.old"#, r#"w\windows.old\d.exe"#, r#"w\windows2"#, r#"w\windows2\b.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\emptydir"#, r#"w\windows\notepad.exe"#, r#"w\windows\sub"#, r#"w\windows\sub\deep"#, r#"w\windows\sub\deep\a.exe"#, r#"w\windows\system32"#, r#"w\windows\system32\cmd.exe"#, r#"w\windows\system32\drivers"#, r#"w\windows\system32\drivers\x.sys"#, r#"words"#, r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L7"#, r#"audio:|zip: \ext\"#, &[r#"ext\c.tar.gz"#, r#"ext\x.mp3"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"exe:e \ext\"#, &[r#"ext\e.exe"#]),
        (r#"L7"#, r#"!audio: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"zip:!z \ext\"#, &[]),
        (r#"L7"#, r#"doc:!a \ext\"#, &[r#"ext\b.TXT"#, r#"ext\d.pdf"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"pic:|video: \ext\"#, &[r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\y.mp4"#]),
        (r#"L7"#, r#"ext:z*;t* \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"ext:*.t?t \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:!txt \ext\"#, &[]),
        (r#"L7"#, r#"ext:<txt|exe> \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:<txt exe> \ext\"#, &[]),
        (r#"L7"#, r#"!ext: \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"ext:.hidden \ext\"#, &[r#"ext\.hidden"#]),
        (r#"L7"#, r#"ext:tar.* \ext\"#, &[]),
        (r#"L7"#, r#"ext:*.* \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"ext:* \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L7"#, r#"ext:a.txt \ext\"#, &[]),
        (r#"L7"#, r#"ext:TXT;Exe \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\q.Txt"#]),
        (r#"L7"#, r#"ext:dir.txt \ext\"#, &[]),
        (r#"L7"#, r#"ext:with.dot \ext\"#, &[]),
        (r#"L7"#, r#"case:ext:TXT;txt \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#]),
        (r#"L7"#, r#"dm:2026-11-04T09 \d2\"#, &[]),
        (r#"L7"#, r#"dm:2026-11-04T08 \d2\"#, &[]),
        (r#"L7"#, r#"dm:2026-11-04T09:00:00 \d2\"#, &[]),
        (r#"L7"#, r#"dm:2026-11-04T09:00 \d2\"#, &[]),
        (r#"L7"#, r#"dm:20261104T09 \d2\"#, &[]),
        (r#"L7"#, r#"dm:20261104T0900 \d2\"#, &[]),
        (r#"L7"#, r#"dm:11/4/26 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:11/4 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026/11/4 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026/11/04 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026-11-4 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026-1-20 \d2\"#, &[r#"d2\jan2026.txt"#]),
        (r#"L7"#, r#"dm:last2years \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:prev2years \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\may2025.txt"#]),
        (r#"L7"#, r#"dm:previous2years \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\may2025.txt"#]),
        (r#"L7"#, r#"dm:prev2weeks \d2\"#, &[r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:prev3days \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:prevday \d2\"#, &[r#"d2\mon1109.txt"#]),
        (r#"L7"#, r#"dm:next2weeks \d2\"#, &[r#"d2\fut10d.txt"#]),
        (r#"L7"#, r#"dm:coming2months \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#]),
        (r#"L7"#, r#"dm:next1week \d2\"#, &[r#"d2\fut10d.txt"#]),
        (r#"L7"#, r#"dm:nextyear \d2\"#, &[]),
        (r#"L7"#, r#"dm:nextday \d2\"#, &[]),
        (r#"L7"#, r#"dm:next2days \d2\"#, &[]),
        (r#"L7"#, r#"dm:thisweek..today \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:sep..oct \d2\"#, &[r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\sep2026.txt"#]),
        (r#"L7"#, r#"dm:==today \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:=today \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:thisday \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:lasthour \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:<=yesterday \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:>sun \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:<2026-11-05T00:00:00 \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sep2026.txt"#, r#"d2\t1015.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:134382564000000000 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:0x1dd6c3adf39e800 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:>=134382564000000000 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:134382564000000000..134383428000000000 \d2\"#, &[r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2026-11-04.. \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:..2025 \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\may2025.txt"#, r#"d2\t1015.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:!today \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:today;yesterday \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:sun..sat \d2\"#, &[r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:dec..jan \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#]),
        (r#"L7"#, r#"dm:yesterday..tomorrow \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#]),
        (r#"L7"#, r#"dm:2d \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:2w \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:3h \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:2y \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:2mo \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:5min \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:30sec \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:2hrs \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:1d..3d \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L7"#, r#"dm:2026 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2025-2026 \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:2025-12-15-2026-01-20 \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#]),
        (r#"L7"#, r#"dm:may2025 \d2\"#, &[r#"d2\may2025.txt"#]),
        (r#"L7"#, r#"dm:31 \d2\"#, &[]),
        (r#"L7"#, r#"dm:dec2025 \d2\"#, &[r#"d2\dec2025.txt"#]),
        (r#"L7"#, r#"dm:dec-2025 \d2\"#, &[r#"d2\dec2025.txt"#]),
        (r#"L7"#, r#"dm:december \d2\"#, &[r#"d2\dec2025.txt"#]),
        (r#"L7"#, r#"dm:thismonth..nextmonth \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:jan..nov \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:nov..jan \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:mtd..today \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L7"#, r#"dm:today.. \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:..yesterday \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:>2026-11 \d2\"#, &[r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L7"#, r#"dm:<=2025 \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\may2025.txt"#, r#"d2\t1015.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L7"#, r#"dm:>=2026-11-08 dm:<=2026-11-09 \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\sun1108.txt"#]),
        (r#"L8"#, r#"dm:2026-11-04T12 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:2026-11-04T11 \d2\"#, &[]),
        (r#"L8"#, r#"dm:20261104T12 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:20261104T1200 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:2026-11-04T12:00:00 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:2026-11-04T12:00 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:>2days \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L8"#, r#"dm:<2days \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:>=7days \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sep2026.txt"#, r#"d2\t1015.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L8"#, r#"dm:<=1week \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:>1hour \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L8"#, r#"dm:<1hour \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:=2days \d2\"#, &[]),
        (r#"L8"#, r#"dm:!2days \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L8"#, r#"dm:2days..7days \d2\"#, &[r#"d2\rel6d12h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:>last2days \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L8"#, r#"dm:<last2days \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:>past2days \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#]),
        (r#"L8"#, r#"dm:next2months \d2\"#, &[]),
        (r#"L8"#, r#"dm:coming2weeks \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#]),
        (r#"L8"#, r#"dm:coming3days \d2\"#, &[r#"d2\fut3d.txt"#]),
        (r#"L8"#, r#"dm:next3days \d2\"#, &[r#"d2\fut3d.txt"#]),
        (r#"L8"#, r#"dm:comingmonth \d2\"#, &[]),
        (r#"L8"#, r#"dm:coming1month \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#]),
        (r#"L8"#, r#"dm:next1month \d2\"#, &[]),
        (r#"L8"#, r#"dm:coming1week \d2\"#, &[r#"d2\fut3d.txt"#]),
        (r#"L8"#, r#"dm:coming2days \d2\"#, &[]),
        (r#"L8"#, r#"dm:coming1day \d2\"#, &[]),
        (r#"L8"#, r#"dm:comingday \d2\"#, &[]),
        (r#"L8"#, r#"dm:comingyear \d2\"#, &[]),
        (r#"L8"#, r#"dm:coming2years \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#]),
        (r#"L8"#, r#"dm:next2years \d2\"#, &[]),
        (r#"L8"#, r#"dm:30s \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:2m \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:2secs \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:2h \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:12h \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:previousday \d2\"#, &[r#"d2\mon1109.txt"#]),
        (r#"L8"#, r#"dm:lastday \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:pastday \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:last1day \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:1day \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\rel2h.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:prev1week \d2\"#, &[r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:prev1month \d2\"#, &[r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel32d.txt"#]),
        (r#"L8"#, r#"dm:nextweek..next2weeks \d2\"#, &[r#"d2\fut10d.txt"#]),
        (r#"L8"#, r#"dm:tues \d2\"#, &[r#"d2\rel2h.txt"#]),
        (r#"L8"#, r#"dm:thur \d2\"#, &[r#"d2\thu1105.txt"#]),
        (r#"L8"#, r#"dm:thurs \d2\"#, &[r#"d2\thu1105.txt"#]),
        (r#"L8"#, r#"dm:4/11 \d2\"#, &[]),
        (r#"L8"#, r#"dm:11/04/2026 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:2026.11.04 \d2\"#, &[r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:04.11.2026 \d2\"#, &[]),
        (r#"L8"#, r#"dm:2026-11-04..2026-11-05 \d2\"#, &[r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:2026-11-04-2026-11-05 \d2\"#, &[r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:20261104..20261105 \d2\"#, &[r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:nov2026 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:november2026 \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:2026nov \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#]),
        (r#"L8"#, r#"dm:jan2026..mar2026 \d2\"#, &[r#"d2\jan2026.txt"#]),
        (r#"L8"#, r#"dm:yesterday;today \d2\"#, &[r#"d2\mon1109.txt"#, r#"d2\rel2h.txt"#]),
        (r#"L8"#, r#"dm:ytd.. \d2\"#, &[r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"dm:unknown \d2\"#, &[]),
        (r#"L8"#, r#"dm: \d2\"#, &[r#"d2\dec2025.txt"#, r#"d2\fut10d.txt"#, r#"d2\fut3d.txt"#, r#"d2\jan2026.txt"#, r#"d2\may2025.txt"#, r#"d2\mon1109.txt"#, r#"d2\oct2026b.txt"#, r#"d2\rel29d.txt"#, r#"d2\rel2h.txt"#, r#"d2\rel32d.txt"#, r#"d2\rel6d12h.txt"#, r#"d2\rel7d1h.txt"#, r#"d2\sat1107.txt"#, r#"d2\sep2026.txt"#, r#"d2\sun1108.txt"#, r#"d2\t1015.txt"#, r#"d2\thu1105.txt"#, r#"d2\wed1104.txt"#, r#"d2\y1930.txt"#, r#"d2\y1950.txt"#, r#"d2\y2029.txt"#, r#"d2\y2049.txt"#]),
        (r#"L8"#, r#"name:!spider \words\"#, &[]),
        (r#"L8"#, r#"stem:!spider \words\"#, &[]),
        (r#"L8"#, r#"extension:!txt \ext\"#, &[]),
        (r#"L8"#, r#"full-path:!words \words\"#, &[]),
        (r#"L8"#, r#"location:!words \words\"#, &[]),
        (r#"L8"#, r#"parent-name:!words \words\"#, &[]),
        (r#"L8"#, r#"len:!5 \ext\"#, &[r#"ext\.hidden"#, r#"ext\c.tar.gz"#, r#"ext\dir.txt"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\m.mpeg"#, r#"ext\two..dots"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"extlen:!3 \ext\"#, &[r#"ext\.hidden"#, r#"ext\c.tar.gz"#, r#"ext\exe"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\two..dots"#]),
        (r#"L8"#, r#"ext:!txt;exe \ext\"#, &[r#"ext\e.exe"#]),
        (r#"L8"#, r#"ext:"!txt" \ext\"#, &[]),
        (r#"L8"#, r#"size:!0 \size\"#, &[r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L8"#, r#"size:!unknown \size\"#, &[r#"size\s0.bin"#, r#"size\s1.bin"#, r#"size\s1023.bin"#, r#"size\s1024.bin"#, r#"size\s10240.bin"#, r#"size\s102400.bin"#, r#"size\s102401.bin"#, r#"size\s10241.bin"#, r#"size\s1048576.bin"#, r#"size\s1048577.bin"#, r#"size\s1500.bin"#, r#"size\s1572864.bin"#, r#"size\s1600.bin"#, r#"size\s2047.bin"#, r#"size\s2048.bin"#, r#"size\s2097151.bin"#, r#"size\s2097152.bin"#]),
        (r#"L8"#, r#"nofile:!dot \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"nofolder:!dot \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"nofolder:dot"#, &[r#"ext\two..dots"#]),
        (r#"L8"#, r#"!nofile:dot \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"\:\ \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L8"#, r#"nopath:/ \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L8"#, r#"<\> \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L8"#, r#"\|ext:exe \ext\"#, &[r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\folder.with.dot"#]),
        (r#"L8"#, r#"case:\ \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L8"#, r#"\* \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"ext:t* \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L8"#, r#"ext:*t \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"ext:?? \ext\"#, &[r#"ext\c.tar.gz"#]),
        (r#"L8"#, r#"ext:?? ext:z* \ext\"#, &[]),
        (r#"L8"#, r#"ext:.* \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"ext:t?t;exe \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\q.Txt"#]),
        (r#"L8"#, r#"ext:TXT;Exe;; \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\e.exe"#, r#"ext\q.Txt"#]),
        (r#"L8"#, r#"!ext:*;txt \ext\"#, &[r#"ext\dir.txt"#, r#"ext\folder.with.dot"#]),
        (r#"L8"#, r#"extension:t* \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#]),
        (r#"L8"#, r#"extension:*t \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\q.Txt"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"stem:*x* \ext\"#, &[r#"ext\dir.txt"#, r#"ext\exe"#, r#"ext\noext"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"stem:x* \ext\"#, &[r#"ext\x.mp3"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"name:x* \ext\"#, &[r#"ext\x.mp3"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"location:*ext \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"parent-name:e?t \ext\"#, &[r#"ext\.hidden"#, r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\c.tar.gz"#, r#"ext\d.pdf"#, r#"ext\dir.txt"#, r#"ext\e.exe"#, r#"ext\exe"#, r#"ext\folder.with.dot"#, r#"ext\i.jpg"#, r#"ext\m.mpeg"#, r#"ext\noext"#, r#"ext\q.Txt"#, r#"ext\two..dots"#, r#"ext\x.mp3"#, r#"ext\xexe.dat"#, r#"ext\y.mp4"#, r#"ext\z.zip"#]),
        (r#"L8"#, r#"full-path:*ext\a.txt"#, &[r#"ext\a.txt"#]),
        (r#"L8"#, r#"full-path:*\a.txt"#, &[r#"ext\a.txt"#]),
        (r#"L8"#, r#"startwith:x* \ext\"#, &[r#"ext\x.mp3"#, r#"ext\xexe.dat"#]),
        (r#"L8"#, r#"ww:spider* \words\"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#]),
        (r#"L8"#, r#"startwith:"spider " \words\"#, &[r#"words\spider man.txt"#]),
        (r#"L8"#, r#"whole:"" \words\"#, &[]),
        (r#"L8"#, r#"whole: \words\"#, &[]),
        (r#"L8"#, r#"startwith: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L8"#, r#"ww: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L8"#, r#"nopunc: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
        (r#"L8"#, r#"case: \words\"#, &[r#"words\!bang.txt"#, r#"words\123ever.txt"#, r#"words\a+b.txt"#, r#"words\ab12cd.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\gray.txt"#, r#"words\grey.txt"#, r#"words\hosts"#, r#"words\hosts.txt"#, r#"words\myhosts"#, r#"words\never.txt"#, r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#, r#"words\spiderman.txt"#, r#"words\wow!.txt"#, r#"words\x(1).txt"#]),
    ];

    /// Queries of the same batteries that goz refuses, with how many entries
    /// Everything found for them.
    #[rustfmt::skip]
    const REFUSED: &[(&str, usize)] = &[
        (r#"len:abc"#, 0),
        (r#"dm:15/1/2020 \dates\"#, 0),
        (r#"dm:*-05 \dates\"#, 2),
        (r#"dm:*-*-*T10:00..*-*-*T13:00 \dates\"#, 2),
        (r#"dm:43845 \dates\"#, 0),
        (r#"dm:soon \dates\"#, 0),
        (r#"parent:w\windows"#, 0),
        (r#"parent:windows"#, 0),
        (r#"dm:2026-W45 \d2\"#, 15),
        (r#"size:<1024 | 2048> \size\"#, 3),
        (r#"size:<1kb \size\ x>"#, 0),
        (r#"size:<1kb|>1mb \size\"#, 8),
        (r#"size:>=10kb..1mb \size\"#, 9),
        (r#"len:<len:8 \len\"#, 58),
        (r#"dm:26-11-04 \d2\"#, 0),
        (r#"dm:thisquarter \d2\"#, 0),
        (r#"dm:lastquarter \d2\"#, 0),
        (r#"dm:prevquarter \d2\"#, 0),
        (r#"dm:thishour \d2\"#, 0),
        (r#"dm:thisminute \d2\"#, 0),
        (r#"dm:<today|>now> \d2\"#, 0),
        (r#"dm:2hr \d2\"#, 0),
        (r#"dm:2wk \d2\"#, 0),
        (r#"dm:2yr \d2\"#, 0),
        (r#"dm:2mos \d2\"#, 0),
        (r#"dm:2ds \d2\"#, 0),
        (r#"dm:2ws \d2\"#, 0),
        (r#"dm:2ys \d2\"#, 0),
        (r#"dm:2hs \d2\"#, 0),
        (r#"dm:prevhour \d2\"#, 0),
        (r#"dm:sept \d2\"#, 1),
        (r#"dm:<yesterday|>today> \d2\"#, 0),
        (r#"parent:!C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\ext \ext\"#, 0),
        (r#"ancestor:!C:\Users\user1\AppData\Local\Temp\goztmp\0000000000000000\00000000-0000-0000-0000-000000000000\scratchpad\gozd\ev\fx\w \ext\"#, 0),
        (r#"nodir: \ext\"#, 0),
        (r#"no-dir: \ext\"#, 0),
    ];

    /// Queries of the same batteries whose answer differs, and why.
    #[rustfmt::skip]
    const DIFFERENT: &[(&str, &str)] = &[
        (r#"case: Foo"#, r#"bare case: and case:1 are goz's whole-query switch (DESIGN.md §3.1); Everything reads bare case: as nothing and case:1 as text"#),
        (r#"case:1 Foo"#, r#"bare case: and case:1 are goz's whole-query switch (DESIGN.md §3.1); Everything reads bare case: as nothing and case:1 as text"#),
        (r#"dm:mon \d2\"#, r#"dm:mon: a live Everything reads mon as one month; goz as Monday, as the docs list it (DESIGN.md §3.7)"#),
        (r#"nopunc:a-b \p\"#, r#"Everything matches an em dash with a hyphen under nopunc:; goz compares them as the characters they are"#),
        (r#"size:<10 \ext\"#, r#"Everything sums folder sizes, goz does not: a folder matches no size: term (DESIGN.md §2.4 #51)"#),
        (r#"len:7;10 \len\"#, r#"len:7;10: a live Everything reads only the first value of a length list; goz reads every value, as for size:"#),
        (r#"dm:mon..wed \d2\"#, r#"dm:mon: a live Everything reads mon as one month; goz as Monday, as the docs list it (DESIGN.md §3.7)"#),
        (r#"dm:>=mon \d2\"#, r#"dm:mon: a live Everything reads mon as one month; goz as Monday, as the docs list it (DESIGN.md §3.7)"#),
    ];

    /// Everything's answers to `regex:` and to accents (batteries 1-3, DESIGN.md
    /// §9 and §10), each compared within `folders`, whose entries were all there
    /// when its battery ran (a battery 3 answer, within every folder).
    #[test]
    fn regex_and_accents_as_everything_matches_them() {
        let idx = volume();
        let mut failures = Vec::new();
        for &(at, folders, query, want) in ACCENTS_AND_REGEX {
            let within = |path: &str| {
                folders.is_empty()
                    || folders
                        .iter()
                        .any(|f| path == *f || path.starts_with(&format!("{f}\\")))
            };
            let want: BTreeSet<String> = want
                .iter()
                .map(|p| p.to_string())
                .filter(|p| within(p))
                .collect();
            let parsed = match parse_query_at(query, false, &L7) {
                Ok(parsed) => parsed,
                Err(e) => {
                    failures.push(format!("{at} {query}: {e}"));
                    continue;
                }
            };
            let out = run_query(&idx, PREFIX, &parsed, None, SortSpec::default(), 0, None);
            let got: BTreeSet<String> = out
                .hits
                .iter()
                .map(|h| below_fx(&String::from_utf8_lossy(&h.path)))
                .filter(|p| within(p))
                .collect();
            if got != want {
                let missing: Vec<&String> = want.difference(&got).collect();
                let extra: Vec<&String> = got.difference(&want).collect();
                failures.push(format!(
                    "{at} {query}: missing {missing:?}, extra {extra:?}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ:\n{}",
            failures.len(),
            ACCENTS_AND_REGEX.len(),
            failures.join("\n")
        );
    }

    /// The folders whose entries batteries 1 and 2 saw.
    const OLD: &[&str] = &[
        "case1", "case2", "case3", "dates", "desktop", "dia", "len", "w", "words", "ext",
    ];

    /// Where Everything answered, the folders to compare within (none: all),
    /// the query, and the entries it found, below `fx`.
    #[rustfmt::skip]
    const ACCENTS_AND_REGEX: &[(&str, &[&str], &str, &[&str])] = &[
        (r#"L1:169"#, OLD, r#"cafe"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#]),
        (r#"L1:170"#, OLD, r#"café"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#]),
        (r#"L1:171"#, OLD, r#"CAFÉ"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#]),
        (r#"L1:175"#, OLD, r#"nodiacritics:café"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#]),
        (r#"L1:176"#, OLD, r#"strasse"#, &[r#"dia\Straße.txt"#, r#"dia\strasse.txt"#]),
        (r#"L1:177"#, OLD, r#"straße"#, &[r#"dia\Straße.txt"#, r#"dia\strasse.txt"#]),
        (r#"L1:178"#, OLD, r#"ss \dia\"#, &[r#"dia\Straße.txt"#, r#"dia\strasse.txt"#, r#"dia\ẞ3.txt"#]),
        (r#"L1:179"#, OLD, r#"ß"#, &[r#"dia\Straße.txt"#, r#"dia\strasse.txt"#, r#"dia\ẞ3.txt"#]),
        (r#"L1:180"#, OLD, r#"ẞ"#, &[r#"dia\Straße.txt"#, r#"dia\strasse.txt"#, r#"dia\ẞ3.txt"#]),
        (r#"L1:181"#, OLD, r#"diacritics:straße"#, &[r#"dia\Straße.txt"#]),
        (r#"L1:182"#, OLD, r#"diacritics:strasse"#, &[r#"dia\strasse.txt"#]),
        (r#"L1:183"#, OLD, r#"ae \dia\"#, &[r#"dia\aeble.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#]),
        (r#"L1:184"#, OLD, r#"æ"#, &[r#"dia\aeble.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#]),
        (r#"L1:185"#, OLD, r#"aeble"#, &[r#"dia\aeble.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#]),
        (r#"L1:186"#, OLD, r#"æble"#, &[r#"dia\aeble.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#]),
        (r#"L1:187"#, OLD, r#"oe \dia\"#, &[r#"dia\oeuvre.txt"#, r#"dia\œuvre.txt"#]),
        (r#"L1:188"#, OLD, r#"œ"#, &[r#"dia\oeuvre.txt"#, r#"dia\œuvre.txt"#, r#"ext\noext"#]),
        (r#"L1:189"#, OLD, r#"soren"#, &[r#"dia\soren.txt"#, r#"dia\søren.txt"#]),
        (r#"L1:190"#, OLD, r#"søren"#, &[r#"dia\soren.txt"#, r#"dia\søren.txt"#]),
        (r#"L1:191"#, OLD, r#"lodz"#, &[r#"dia\lodz.txt"#, r#"dia\łodź.txt"#]),
        (r#"L1:192"#, OLD, r#"łódź"#, &[r#"dia\lodz.txt"#, r#"dia\łodź.txt"#]),
        (r#"L1:193"#, OLD, r#"dak"#, &[r#"dia\dak.txt"#, r#"dia\đak.txt"#]),
        (r#"L1:194"#, OLD, r#"đak"#, &[r#"dia\dak.txt"#, r#"dia\đak.txt"#]),
        (r#"L1:195"#, OLD, r#"kirmizi"#, &[r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#]),
        (r#"L1:196"#, OLD, r#"kırmızı"#, &[r#"dia\kirmizi.txt"#, r#"dia\kırmızı.txt"#]),
        (r#"L1:197"#, OLD, r#"istanbul"#, &[r#"dia\istanbul.txt"#, r#"dia\İstanbul.txt"#]),
        (r#"L1:198"#, OLD, r#"İstanbul"#, &[r#"dia\istanbul.txt"#, r#"dia\İstanbul.txt"#]),
        (r#"L1:199"#, OLD, r#"cag"#, &[r#"dia\cag.txt"#, r#"dia\çağ.txt"#]),
        (r#"L1:200"#, OLD, r#"çağ"#, &[r#"dia\cag.txt"#, r#"dia\çağ.txt"#]),
        (r#"L1:201"#, OLD, r#"file \dia\"#, &[r#"dia\file.txt"#, r#"dia\ﬁle.txt"#]),
        (r#"L1:202"#, OLD, r#"ﬁle"#, &[r#"dia\file.txt"#, r#"dia\ﬁle.txt"#]),
        (r#"L1:203"#, OLD, r#"full"#, &[r#"dia\full.txt"#, r#"dia\ｆｕｌｌ.txt"#]),
        (r#"L1:204"#, OLD, r#"ｆｕｌｌ"#, &[r#"dia\full.txt"#, r#"dia\ｆｕｌｌ.txt"#]),
        (r#"L1:205"#, OLD, r#"x2y"#, &[r#"dia\x2y.txt"#, r#"dia\x²y.txt"#]),
        (r#"L1:206"#, OLD, r#"x²y"#, &[r#"dia\x2y.txt"#, r#"dia\x²y.txt"#]),
        (r#"L1:207"#, OLD, r#"ano"#, &[r#"dia\ano.txt"#, r#"dia\año.txt"#]),
        (r#"L1:208"#, OLD, r#"año"#, &[r#"dia\ano.txt"#, r#"dia\año.txt"#]),
        (r#"L1:209"#, OLD, r#"αλφα"#, &[r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#]),
        (r#"L1:210"#, OLD, r#"άλφα"#, &[r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#]),
        (r#"L1:211"#, OLD, r#"pho"#, &[r#"dia\pho.txt"#, r#"dia\phở.txt"#]),
        (r#"L1:212"#, OLD, r#"phở"#, &[r#"dia\pho.txt"#, r#"dia\phở.txt"#]),
        (r#"L1:213"#, OLD, r#"naive"#, &[r#"dia\naive.txt"#, r#"dia\naïve.txt"#]),
        (r#"L1:214"#, OLD, r#"naïve"#, &[r#"dia\naive.txt"#, r#"dia\naïve.txt"#]),
        (r#"L1:215"#, OLD, r#"q \dia\"#, &[r#"dia\q.txt"#, r#"dia\q́.txt"#]),
        (r#"L1:216"#, OLD, r#"thdr"#, &[r#"dia\thdr.txt"#, r#"dia\þðr.txt"#]),
        (r#"L1:217"#, OLD, r#"þðr"#, &[r#"dia\thdr.txt"#, r#"dia\þðr.txt"#]),
        (r#"L1:218"#, OLD, r#"th \dia\"#, &[r#"dia\thdr.txt"#, r#"dia\þðr.txt"#]),
        (r#"L1:220"#, OLD, r#"case:Café"#, &[]),
        (r#"L1:224"#, OLD, r#"caf?.txt"#, &[r#"dia\cafe.txt"#, r#"dia\café.txt"#]),
        (r#"L1:225"#, OLD, r#"caf?nfd.txt"#, &[r#"dia\cafénfd.txt"#]),
        (r#"L1:226"#, OLD, r#"café* \dia\"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#]),
        (r#"L1:413"#, OLD, r#"regex:^foo"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L1:414"#, OLD, r#"regex:^foo|^ever"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L1:415"#, OLD, r#"regex:^foo |ever"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L1:416"#, OLD, r#"regex:^foo | ever"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\123ever.txt"#, r#"words\camelCaseEver.txt"#, r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#, r#"words\forever.txt"#, r#"words\never.txt"#]),
        (r#"L1:417"#, OLD, r#"regex:"^foo bar""#, &[r#"words\foo bar.txt"#]),
        (r#"L1:418"#, OLD, r#"regex:^Foo"#, &[r#"case1\Foo.txt"#, r#"case2\FOO.TXT"#, r#"case3\foo.txt"#, r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
        (r#"L1:419"#, OLD, r#"case:regex:^Foo"#, &[r#"case1\Foo.txt"#]),
        (r#"L1:420"#, OLD, r#"regex:spider.man"#, &[r#"words\spider man.txt"#, r#"words\spider-man.txt"#, r#"words\spider.man.txt"#, r#"words\spider_man.txt"#]),
        (r#"L1:421"#, OLD, r#"regex:\.TXT$ \ext\"#, &[r#"ext\a.txt"#, r#"ext\b.TXT"#, r#"ext\dir.txt"#, r#"ext\q.Txt"#]),
        (r#"L1:422"#, OLD, r#"regex:windows\\cmd"#, &[r#"w\windows\cmd.exe"#]),
        (r#"L1:423"#, OLD, r#"path:regex:windows\\cmd"#, &[r#"w\windows\cmd.exe"#]),
        (r#"L1:424"#, OLD, r#"regex:^c.*\.exe$"#, &[r#"w\mywindows\c.exe"#, r#"w\windows\cmd.exe"#, r#"w\windows\system32\cmd.exe"#]),
        (r#"L1:425"#, OLD, r#"regex:caf."#, &[r#"dia\CAFÉ2.txt"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#]),
        (r#"L1:426"#, OLD, r#"regex:^ca.e"#, &[r#"case1"#, r#"case2"#, r#"case3"#, r#"dia\cafe.txt"#, r#"dia\cafénfd.txt"#, r#"words\camelCaseEver.txt"#]),
        (r#"L1:429"#, OLD, r#"regex*:^foo bar$"#, &[]),
        (r#"L1:430"#, OLD, r#"regex:^foo bar"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#]),
        (r#"L1:431"#, OLD, r#"regex:[^\x00-\x7f]"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\Straße.txt"#, r#"dia\año.txt"#, r#"dia\cafénfd.txt"#, r#"dia\café.txt"#, r#"dia\kırmızı.txt"#, r#"dia\naïve.txt"#, r#"dia\phở.txt"#, r#"dia\q́.txt"#, r#"dia\søren.txt"#, r#"dia\x²y.txt"#, r#"dia\Æble2.txt"#, r#"dia\æble.txt"#, r#"dia\çağ.txt"#, r#"dia\þðr.txt"#, r#"dia\đak.txt"#, r#"dia\İstanbul.txt"#, r#"dia\łodź.txt"#, r#"dia\œuvre.txt"#, r#"dia\άλφα.txt"#, r#"dia\αλφα.txt"#, r#"dia\ẞ3.txt"#, r#"dia\ﬁle.txt"#, r#"dia\ｆｕｌｌ.txt"#, r#"len\😀.txt"#]),
        (r#"L1:432"#, OLD, r#"regex:é"#, &[r#"dia\CAFÉ2.txt"#, r#"dia\café.txt"#]),
        (r#"L1:434"#, OLD, r#"diacritics:regex:caf.\."#, &[r#"dia\cafe.txt"#, r#"dia\café.txt"#]),
        (r#"L2:163"#, OLD, r#"regex:^a\. \ext\"#, &[r#"ext\a.txt"#]),
        (r#"L2:164"#, OLD, r#"regex:^(?i)A \ext\"#, &[r#"ext\a.txt"#]),
        (r#"L2:165"#, OLD, r#"regex:(?-i)^A \ext\"#, &[]),
        (r#"L2:166"#, OLD, r#"nocase:regex:^A \ext\"#, &[r#"ext\a.txt"#]),
        (r#"L2:167"#, OLD, r#"case:regex:^a \ext\"#, &[r#"ext\a.txt"#]),
        (r#"L2:168"#, OLD, r#"regex:\\words\\e \words\"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L2:169"#, OLD, r#"path:regex:fx\\words\\ever"#, &[r#"words\ever's.txt"#, r#"words\ever-and-ever.txt"#, r#"words\ever.txt"#, r#"words\ever123.txt"#, r#"words\everest.txt"#]),
        (r#"L2:170"#, OLD, r#"regex:^.{5}$ \words\"#, &[r#"words\hosts"#]),
        (r#"L3:1"#, &[], r#"hal \dia3\"#, &[r#"dia3\hal.txt"#, r#"dia3\ħal.txt"#]),
        (r#"L3:2"#, &[], r#"ħal"#, &[r#"dia3\hal.txt"#, r#"dia3\ħal.txt"#]),
        (r#"L3:3"#, &[], r#"tar \dia3\"#, &[r#"dia3\tarx.txt"#, r#"dia3\ŧar.txt"#]),
        (r#"L3:4"#, &[], r#"ŧar"#, &[r#"dia3\tarx.txt"#, r#"dia3\ŧar.txt"#, r#"ext\c.tar.gz"#]),
        (r#"L3:5"#, &[], r#"na \dia3\"#, &[r#"dia3\na.txt"#, r#"dia3\ŋa.txt"#]),
        (r#"L3:6"#, &[], r#"ŋa"#, &[r#"dia3\na.txt"#, r#"dia3\ŋa.txt"#, r#"dia\naive.txt"#, r#"dia\naïve.txt"#]),
        (r#"L3:7"#, &[], r#"ijs"#, &[r#"dia3\ijs.txt"#, r#"dia3\ĳs.txt"#]),
        (r#"L3:8"#, &[], r#"ĳs"#, &[r#"dia3\ijs.txt"#, r#"dia3\ĳs.txt"#]),
        (r#"L3:9"#, &[], r#"sun \dia3\"#, &[r#"dia3\sun.txt"#, r#"dia3\ſun.txt"#]),
        (r#"L3:10"#, &[], r#"ſun"#, &[r#"d2\sun1108.txt"#, r#"dia3\sun.txt"#, r#"dia3\ſun.txt"#]),
        (r#"L3:11"#, &[], r#"eb \dia3\"#, &[r#"dia3\eb.txt"#]),
        (r#"L3:12"#, &[], r#"əb"#, &[r#"dia3\əb.txt"#]),
        (r#"L3:13"#, &[], r#"иод"#, &[r#"dia3\иод.txt"#, r#"dia3\йод.txt"#]),
        (r#"L3:14"#, &[], r#"йод"#, &[r#"dia3\иод.txt"#, r#"dia3\йод.txt"#]),
        (r#"L3:15"#, &[], r#"diacritics:йод"#, &[r#"dia3\йод.txt"#]),
        (r#"L3:16"#, &[], r#"еж"#, &[r#"dia3\еж.txt"#, r#"dia3\ёж.txt"#]),
        (r#"L3:17"#, &[], r#"ёж"#, &[r#"dia3\еж.txt"#, r#"dia3\ёж.txt"#]),
        (r#"L3:18"#, &[], r#"ασ"#, &[r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#]),
        (r#"L3:19"#, &[], r#"ας"#, &[r#"dia3\ας.txt"#, r#"dia3\ασ.txt"#]),
        (r#"L3:20"#, &[], r#"la \dia3\"#, &[r#"dia3\la.txt"#, r#"dia3\ŀa.txt"#]),
        (r#"L3:22"#, &[], r#"dzx"#, &[r#"dia3\dzx.txt"#, r#"dia3\ǆx.txt"#]),
        (r#"L3:23"#, &[], r#"ǆx"#, &[r#"dia3\dzx.txt"#, r#"dia3\ǆx.txt"#]),
        (r#"L3:34"#, &[], r#"regex:"foo|bar" \words\"#, &[r#"words\foo bar.txt"#, r#"words\foo-bar.txt"#, r#"words\foo_bar.txt"#, r#"words\foobar.txt"#, r#"words\foot.txt"#]),
    ];

    /// Queries of the same batteries whose answer differs, and why.
    #[rustfmt::skip]
    const ACCENTS_AND_REGEX_DIFFERENT: &[(&str, &str, &str)] = &[
        (r#"L1:172"#, r#"diacritics:cafe"#, r#"Everything compares raw code points under diacritics:, so the decomposed name holds cafe; goz folds NFC and NFD alike (DESIGN.md §3.4)"#),
        (r#"L1:173"#, r#"diacritics:café"#, r#"Everything compares raw code points under diacritics:, so the decomposed name lacks é; goz folds NFC and NFD alike (DESIGN.md §3.4)"#),
        (r#"L1:174"#, r#"diac:café"#, r#"Everything compares raw code points under diacritics:, so the decomposed name lacks é; goz folds NFC and NFD alike (DESIGN.md §3.4)"#),
        (r#"L1:219"#, r#"case:café"#, r#"case: in goz compares the name as stored, accents included; Everything's case: still ignores accents (DESIGN.md §3.5)"#),
        (r#"L1:221"#, r#"case:cafe"#, r#"case: in goz compares the name as stored, accents included; Everything's case: still ignores accents (DESIGN.md §3.5)"#),
        (r#"L1:222"#, r#"case:CAFE"#, r#"case: in goz compares the name as stored, accents included; Everything's case: still ignores accents (DESIGN.md §3.5)"#),
        (r#"L1:427"#, r#"regex:(a|b) \ext\"#, r#"the fixture's ext folder gained xexe.dat after battery 1 ran"#),
        (r#"L1:428"#, r#"regex:\d{3}"#, r#"Everything lists its folder index's root by its full path, which holds digits; goz's root is the volume's"#),
        (r#"L3:21"#, r#"ŀa"#, r#"Everything lists its folder index's root by its full path, which holds la; goz's root is the volume's"#),
    ];
    #[test]
    fn documented_differences_remain_non_empty() {
        for &(q, why) in DIFFERENT {
            assert!(!q.is_empty() && !why.is_empty());
        }
        for &(id, q, why) in ACCENTS_AND_REGEX_DIFFERENT {
            assert!(!id.is_empty() && !q.is_empty() && !why.is_empty());
        }
    }
}

mod interned_names {
    // Shared-name regression: entries that share an interned name must all be
    // found by the folded-arena fast path, before and after storage
    // optimization. Guards the scan-hit -> name-id -> chain expansion pipeline.
    #[test]
    fn interned_shared_names_are_found() {
        use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN, VolumeIndex};
        use filesearch_core::types::Frn;
        use filesearch_core::usn::record::{
            FILE_ATTRIBUTE_DIRECTORY, ParsedUsnRecord, USN_REASON_FILE_CREATE,
        };
        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        let rec = |frn: u64, parent: u64, name: &str, is_dir: bool| ParsedUsnRecord {
            major_version: 3,
            frn: Frn(frn | (1u64 << 48)),
            parent_frn: Frn(if parent < 100 {
                NTFS_ROOT_FRN.0
            } else {
                parent | (1u64 << 48)
            }),
            usn: 0,
            timestamp_ft: 0,
            reason: USN_REASON_FILE_CREATE,
            attributes: if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 },
            name: name.as_bytes().to_vec(),
            name_lossy: false,
        };
        let root = NTFS_ROOT_FRN.record_number();
        idx.insert_enum(&rec(1000, root, "dir_a", true));
        idx.insert_enum(&rec(1001, root, "dir_b", true));
        idx.insert_enum(&rec(1002, 1000, "index.js", false));
        idx.insert_enum(&rec(1003, 1001, "index.js", false));
        idx.insert_enum(&rec(1004, 1001, "other.txt", false));
        let parsed = filesearch_core::query::parse_query("index.js").unwrap();
        let out = filesearch_core::query::run_query(
            &idx,
            r"C:\",
            &parsed,
            None,
            filesearch_core::types::SortSpec::default(),
            0,
            None,
        );
        assert_eq!(out.total, 2, "both index.js files must match");
        idx.optimize_storage();
        let out2 = filesearch_core::query::run_query(
            &idx,
            r"C:\",
            &parsed,
            None,
            filesearch_core::types::SortSpec::default(),
            0,
            None,
        );
        assert_eq!(out2.total, 2, "matches must survive optimize_storage");
    }

    /// A folder-scoped query (answered by the subtree walk) must return exactly
    /// the unscoped results whose paths fall under the scope: same hits, same
    /// total, regardless of which internal path answered.
    #[test]
    fn scoped_results_equal_prefix_filtered_unscoped_results() {
        use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN, VolumeIndex};
        use filesearch_core::types::Frn;
        use filesearch_core::usn::record::{
            FILE_ATTRIBUTE_DIRECTORY, ParsedUsnRecord, USN_REASON_FILE_CREATE,
        };

        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        let rec = |frn: u64, parent: u64, name: &str, is_dir: bool| ParsedUsnRecord {
            major_version: 3,
            frn: Frn(frn | (1u64 << 48)),
            parent_frn: Frn(if parent < 100 {
                NTFS_ROOT_FRN.0
            } else {
                parent | (1u64 << 48)
            }),
            usn: 0,
            timestamp_ft: 0,
            reason: USN_REASON_FILE_CREATE,
            attributes: if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 },
            name: name.as_bytes().to_vec(),
            name_lossy: false,
        };
        // root/{downloads,documents}/sub{0,1}/report-N.txt plus decoys at root.
        idx.insert_enum(&rec(1000, 0, "downloads", true));
        idx.insert_enum(&rec(1001, 0, "documents", true));
        let mut frn = 2000u64;
        for (dir, base) in [(1000u64, "downloads"), (1001, "documents")] {
            for s in 0..2u64 {
                let sub = frn;
                frn += 1;
                idx.insert_enum(&rec(sub, dir, &format!("{base}-sub{s}"), true));
                for f in 0..25u64 {
                    idx.insert_enum(&rec(frn, sub, &format!("report-{f:02}.txt"), false));
                    frn += 1;
                }
            }
        }
        idx.insert_enum(&rec(frn, 0, "report-root.txt", false));

        let parsed = filesearch_core::query::parse_query("report").unwrap();
        let scope = filesearch_core::query::resolve_scope(&idx, b"downloads", false)
            .expect("scope resolves");

        let scoped = filesearch_core::query::run_query(
            &idx,
            r"C:\",
            &parsed,
            Some(scope),
            filesearch_core::types::SortSpec::default(),
            0,
            None,
        );
        let unscoped = filesearch_core::query::run_query(
            &idx,
            r"C:\",
            &parsed,
            None,
            filesearch_core::types::SortSpec::default(),
            0,
            None,
        );

        let mut want: Vec<Vec<u8>> = unscoped
            .hits
            .iter()
            .filter(|h| h.path.starts_with(b"downloads\\"))
            .map(|h| h.path.clone())
            .collect();
        let mut got: Vec<Vec<u8>> = scoped.hits.iter().map(|h| h.path.clone()).collect();
        want.sort();
        got.sort();
        assert_eq!(
            scoped.total,
            want.len() as u64,
            "scoped total must count only in-scope hits"
        );
        assert_eq!(
            got, want,
            "scoped hits must equal prefix-filtered unscoped hits"
        );
        assert_eq!(got.len(), 50, "fixture sanity: 2 subdirs x 25 reports");
    }
}

mod sort_and_multi_volume {
    use filesearch_core::proto::SortMode;
    use filesearch_core::types::{SortDir, SortKey, SortSpec};
    use filesearch_core::{
        CompactName, EntryId, EntryRecord, IndexStore, QueryExecError, QuerySpec, SyncCursor,
        SyncLostReason, VolumeDelta, VolumeIndex, VolumeKey, VolumeStatus,
    };
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn make_rec(
        id: u64,
        parent: u64,
        name: &str,
        is_dir: bool,
        size: Option<u64>,
        mtime: Option<i64>,
    ) -> EntryRecord {
        EntryRecord {
            entry_id: EntryId(id),
            parent_id: EntryId(parent),
            name: CompactName::from_utf8(name),
            is_dir,
            size,
            modified_ft: mtime,
            attributes: None,
        }
    }

    #[test]
    fn launcher_relevance_ranks_exact_stem_prefix_word_boundary_and_depth() {
        let mut idx = VolumeIndex::with_root(EntryId(1));
        idx.set_mount_prefix(r"C:\");
        let recs = vec![
            make_rec(1, 0, "", true, None, None),
            make_rec(10, 1, "deep", true, None, None),
            make_rec(11, 10, "sub", true, None, None),
            make_rec(20, 11, "xfoox.txt", false, Some(10), None),
            make_rec(21, 1, "my_foo.txt", false, Some(10), None),
            make_rec(22, 1, "foobar.txt", false, Some(10), None),
            make_rec(23, 11, "foo.txt", false, Some(10), None),
            make_rec(24, 1, "foo.txt", false, Some(10), None),
            make_rec(25, 1, "foo", false, Some(10), None),
        ];
        idx.apply_bootstrap(&recs, None);

        let cancel = AtomicBool::new(false);
        let req = QuerySpec {
            raw_query: "foo".to_string(),
            sort_mode: SortMode::LauncherRelevance,
            limit: Some(10),
            ..QuerySpec::default()
        };
        let out = idx.query(&req, &cancel, Duration::from_secs(5));
        let paths: Vec<&str> = out.hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                r"C:\foo",
                r"C:\foo.txt",
                r"C:\deep\sub\foo.txt",
                r"C:\foobar.txt",
                r"C:\my_foo.txt",
                r"C:\deep\sub\xfoox.txt",
            ]
        );
        assert!(
            out.hits
                .windows(2)
                .all(|w| w[0].match_score >= w[1].match_score)
        );
        assert!(out.hits.iter().all(|h| !h.matched_via_pinyin));
    }

    #[test]
    fn explicit_sort_directive_and_explicit_mode_are_honored_verbatim() {
        let mut idx = VolumeIndex::with_root(EntryId(1));
        idx.set_mount_prefix(r"C:\");
        let recs = vec![
            make_rec(1, 0, "", true, None, None),
            make_rec(2, 1, "small_foo.txt", false, Some(100), Some(1_000)),
            make_rec(3, 1, "large_foo.txt", false, Some(9_000), Some(500)),
            make_rec(4, 1, "mid_foo.txt", false, Some(2_000), Some(3_000)),
        ];
        idx.apply_bootstrap(&recs, None);

        let cancel = AtomicBool::new(false);
        let by_size_desc = idx.query(
            &QuerySpec {
                raw_query: "foo sort:size-descending".to_string(),
                sort_mode: SortMode::LauncherRelevance,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let names_desc: Vec<&str> = by_size_desc.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names_desc,
            vec!["large_foo.txt", "mid_foo.txt", "small_foo.txt"]
        );

        let by_dm_asc = idx.query(
            &QuerySpec {
                raw_query: "foo sort:dm-asc".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let names_dm: Vec<&str> = by_dm_asc.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names_dm,
            vec!["large_foo.txt", "small_foo.txt", "mid_foo.txt"]
        );

        let explicit_fallback = idx.query(
            &QuerySpec {
                raw_query: "foo".to_string(),
                sort_mode: SortMode::Explicit,
                fallback_sort: SortSpec {
                    key: SortKey::Size,
                    dir: SortDir::Asc,
                },
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let names_asc: Vec<&str> = explicit_fallback
            .hits
            .iter()
            .map(|h| h.name.as_str())
            .collect();
        assert_eq!(
            names_asc,
            vec!["small_foo.txt", "mid_foo.txt", "large_foo.txt"]
        );
    }

    #[test]
    fn index_store_merges_multi_volume_handles_deltas_and_cancel() {
        let mut store = IndexStore::new();
        let win_key = VolumeKey::from_bytes([1; 16]);
        let posix_key = VolumeKey::from_bytes([2; 16]);

        store.apply_bootstrap(
            win_key,
            r"C:\",
            EntryId(1),
            &[
                make_rec(1, 0, "", true, None, None),
                make_rec(2, 1, "report_alpha.pdf", false, Some(300), Some(200)),
                make_rec(3, 1, "temp.txt", false, Some(50), Some(100)),
            ],
            Some(SyncCursor::NtfsUsn {
                volume_serial: 10,
                journal_id: 20,
                next_usn: 30,
            }),
        );

        store.apply_bootstrap(
            posix_key,
            "/Users/dev",
            EntryId(1),
            &[
                make_rec(1, 0, "", true, None, None),
                make_rec(10, 1, "docs", true, None, None),
                make_rec(11, 10, "report.pdf", false, Some(900), Some(400)),
            ],
            Some(SyncCursor::LocalWatch {
                roots_hash: [7; 32],
                snapshot_unix_secs: 1_765_000_000,
            }),
        );

        // 验证硬链接对账与增量删除
        assert!(store.apply_delta(
            &win_key,
            VolumeDelta::HardLinkReconcile {
                entry_id: EntryId(3),
                links: vec![(EntryId(1), CompactName::from_utf8("report_beta.pdf"))],
            },
        ));
        assert!(!store.apply_delta(
            &VolumeKey::from_bytes([99; 16]),
            VolumeDelta::Remove {
                entry_id: EntryId(1),
            },
        ));

        let cancel = AtomicBool::new(false);
        let merged = store
            .try_query(
                &QuerySpec {
                    raw_query: "ext:pdf sort:size-descending".to_string(),
                    offset: 1,
                    limit: Some(2),
                    sort_mode: SortMode::Explicit,
                    ..QuerySpec::default()
                },
                &cancel,
                Duration::from_secs(5),
            )
            .expect("multi-volume query succeeds");
        assert!(!merged.incomplete);
        assert_eq!(merged.total_matched, 3);
        assert_eq!(merged.hits.len(), 2);
        // 大小依次为: POSIX 900 (/Users/dev/docs/report.pdf) -> WIN 300 (report_alpha.pdf) -> WIN 50 (report_beta.pdf)
        // offset=1, limit=2 应恰好返回 300 与 50 两条
        assert_eq!(merged.hits[0].path, r"C:\report_alpha.pdf");
        assert_eq!(merged.hits[1].path, r"C:\report_beta.pdf");

        // 验证 POSIX 前缀 + Relevance 排序将 /Users/dev/docs/report.pdf 排在首位（exact stem = report）
        let rel = store
            .try_query(
                &QuerySpec {
                    raw_query: "report".to_string(),
                    sort_mode: SortMode::LauncherRelevance,
                    limit: Some(5),
                    ..QuerySpec::default()
                },
                &cancel,
                Duration::from_secs(5),
            )
            .expect("relevance query succeeds");
        assert_eq!(rel.hits[0].path, "/Users/dev/docs/report.pdf");

        // 触发 SyncLost 并验证 StatusResp 与 incomplete 传播
        store.apply_delta(
            &posix_key,
            VolumeDelta::SyncLost {
                reason: SyncLostReason::EventOverflow,
            },
        );
        let status = store.status_resp();
        assert_eq!(status.volumes.len(), 2);
        assert!(
            status
                .volumes
                .iter()
                .any(|v| v.volume_key == posix_key && v.status == VolumeStatus::Rescanning)
        );

        let after_loss = store.query(&QuerySpec::new("report"), &cancel, Duration::from_secs(5));
        assert!(after_loss.incomplete);

        // 验证取消令牌返回 Cancelled 错误
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            store.try_query(&QuerySpec::new("report"), &cancel, Duration::from_secs(5)),
            Err(QueryExecError::Cancelled)
        );
    }

    #[test]
    fn multi_volume_extension_sort_keeps_folders_before_extensionless_files_and_extensions() {
        let mut store = IndexStore::new();
        let v1 = VolumeKey::from_bytes([10; 16]);
        let v2 = VolumeKey::from_bytes([20; 16]);

        store.apply_bootstrap(
            v1,
            r"C:\",
            EntryId(1),
            &[
                make_rec(1, 0, "", true, None, None),
                make_rec(2, 1, "zebra", true, None, None),
                make_rec(3, 1, "Makefile", false, Some(10), None),
                make_rec(4, 1, "a.rs", false, Some(20), None),
            ],
            None,
        );
        store.apply_bootstrap(
            v2,
            r"D:\",
            EntryId(1),
            &[
                make_rec(1, 0, "", true, None, None),
                make_rec(2, 1, "alpha", true, None, None),
                make_rec(3, 1, "LICENSE", false, Some(10), None),
                make_rec(4, 1, "b.pdf", false, Some(20), None),
            ],
            None,
        );

        let cancel = AtomicBool::new(false);
        let asc = store
            .try_query(
                &QuerySpec {
                    raw_query: "sort:extension-ascending".to_string(),
                    sort_mode: SortMode::Explicit,
                    ..QuerySpec::default()
                },
                &cancel,
                Duration::from_secs(5),
            )
            .expect("ext asc query");
        let asc_names: Vec<&str> = asc.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            asc_names,
            vec!["alpha", "zebra", "LICENSE", "Makefile", "b.pdf", "a.rs"]
        );

        let desc = store
            .try_query(
                &QuerySpec {
                    raw_query: "sort:extension-descending".to_string(),
                    sort_mode: SortMode::Explicit,
                    ..QuerySpec::default()
                },
                &cancel,
                Duration::from_secs(5),
            )
            .expect("ext desc query");
        let desc_names: Vec<&str> = desc.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            desc_names,
            vec!["a.rs", "b.pdf", "Makefile", "LICENSE", "zebra", "alpha"]
        );
    }

    #[test]
    fn posix_mount_prefix_supports_path_terms_path_prefix_and_wildcards() {
        let cancel = AtomicBool::new(false);

        let mut home_idx = VolumeIndex::with_root(EntryId(1));
        home_idx.set_mount_prefix("/Users/dev");
        home_idx.apply_bootstrap(
            &[
                make_rec(1, 0, "", true, None, None),
                make_rec(2, 1, "docs", true, None, None),
                make_rec(3, 2, "spec.pdf", false, Some(100), None),
                make_rec(4, 1, "mydocs", true, None, None),
                make_rec(5, 4, "notes.txt", false, Some(50), None),
            ],
            None,
        );

        let q1 = home_idx.query(
            &QuerySpec {
                raw_query: "path:/Users/dev/docs".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let mut p1: Vec<&str> = q1.hits.iter().map(|h| h.path.as_str()).collect();
        p1.sort_unstable();
        assert_eq!(p1, vec!["/Users/dev/docs", "/Users/dev/docs/spec.pdf"]);

        let q2 = home_idx.query(
            &QuerySpec {
                raw_query: "/Users/dev/docs".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let mut p2: Vec<&str> = q2.hits.iter().map(|h| h.path.as_str()).collect();
        p2.sort_unstable();
        assert_eq!(p2, vec!["/Users/dev/docs", "/Users/dev/docs/spec.pdf"]);

        let q_prefix = home_idx.query(
            &QuerySpec {
                raw_query: "path:/Users/dev".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        assert_eq!(q_prefix.total_matched, 4);

        let q_wild = home_idx.query(
            &QuerySpec {
                raw_query: "path:*.pdf".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let pw: Vec<&str> = q_wild.hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(pw, vec!["/Users/dev/docs/spec.pdf"]);

        // 根目录 `/` 挂载前缀测试
        let mut root_idx = VolumeIndex::with_root(EntryId(1));
        root_idx.set_mount_prefix("/");
        root_idx.apply_bootstrap(
            &[
                make_rec(1, 0, "", true, None, None),
                make_rec(2, 1, "docs", true, None, None),
                make_rec(3, 2, "guide.pdf", false, Some(200), None),
                make_rec(4, 1, "other", true, None, None),
                make_rec(5, 4, "mydocs.txt", false, Some(10), None),
            ],
            None,
        );

        let rq1 = root_idx.query(
            &QuerySpec {
                raw_query: "path:/docs".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let mut rp1: Vec<&str> = rq1.hits.iter().map(|h| h.path.as_str()).collect();
        rp1.sort_unstable();
        assert_eq!(rp1, vec!["/docs", "/docs/guide.pdf"]);

        let rq2 = root_idx.query(
            &QuerySpec {
                raw_query: "/docs".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let mut rp2: Vec<&str> = rq2.hits.iter().map(|h| h.path.as_str()).collect();
        rp2.sort_unstable();
        assert_eq!(rp2, vec!["/docs", "/docs/guide.pdf"]);

        let rq_wild = root_idx.query(
            &QuerySpec {
                raw_query: "path:*.pdf".to_string(),
                sort_mode: SortMode::Explicit,
                ..QuerySpec::default()
            },
            &cancel,
            Duration::from_secs(5),
        );
        let rpw: Vec<&str> = rq_wild.hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(rpw, vec!["/docs/guide.pdf"]);
    }
}
