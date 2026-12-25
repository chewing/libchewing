use std::{
    io::{BufRead, Write, stdin, stdout},
    path::Path,
    thread,
};

use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::Result;
use bstr::ByteSlice;
use chewing::dictionary::StringTable;

const PATTERNS: &[&str] = &[
    "麽", "瘔", "上麵", "前麵", "下麵", "裡麵", "裏麵", "對麵", "後麵", "市麵", "麵子",
];
const REPLACE: &[&str] = &[
    "麼", "苦", "上面", "前面", "下面", "裡面", "裡面", "對面", "後面", "市面", "面子",
];
const SKIP: &[&str] = &[
    // 廣東話常用字
    "唔", "嘅", "咗", "喺", "佢", "乜", "咁", "啲", "嗰", "嘢", "呢個", "啲", "㗎", "喎",
];

pub(crate) fn clean(static_words: &Path) -> Result<()> {
    let stdin = stdin().lock();

    let n_threads = thread::available_parallelism()?.get();
    let (work_send, work_recv) = crossbeam_channel::bounded::<String>(n_threads * 2);
    let (result_send, result_recv) = crossbeam_channel::bounded::<String>(4096);

    let extra_patterns: Vec<&str> = include_str!("sc.txt")
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    let extra_corrects: Vec<&str> = include_str!("tc.txt")
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();

    // 常用/次常用國字標準字體表
    // imported from https://github.com/ButTaiwan/cjktables
    let edu_standard = StringTable::from_lines(&include_bytes!("edu_standard.txt")[..])?;
    let string_table = StringTable::open(static_words)?;

    let mut patterns: Vec<&str> = PATTERNS.to_vec();
    patterns.extend(&extra_patterns);
    let mut replace: Vec<&str> = REPLACE.to_vec();
    replace.extend(&extra_corrects);

    let ac = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(&patterns)
        .unwrap();
    let skip = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(SKIP)
        .unwrap();

    let output_handle = thread::spawn(move || {
        let mut stdout = stdout().lock();
        loop {
            let Ok(res) = result_recv.recv() else {
                return;
            };
            writeln!(stdout, "{}", res).expect("unable to write to stdout");
        }
    });
    thread::scope(|s| {
        for _ in 0..n_threads {
            s.spawn(|| {
                'clean: loop {
                    let Ok(line) = work_recv.recv() else {
                        return;
                    };
                    if line.trim().is_empty() {
                        continue;
                    }
                    if skip.is_match(&line) {
                        continue;
                    }
                    let converted = ac.replace_all(&line, &replace);
                    for gh in converted.as_bytes().graphemes() {
                        // If our string table has the word, but it's
                        // not a word in the edu table 1 or table 2,
                        // then skip the whole line.
                        if string_table.get_wid(gh).is_some() && edu_standard.get_wid(gh).is_none()
                        {
                            continue 'clean;
                        }
                    }
                    result_send
                        .send(converted)
                        .expect("unable to send output to stdout");
                }
            });
        }
        for io in stdin.lines() {
            if let Ok(line) = io {
                work_send
                    .send(line)
                    .expect("unable to send input to worker thread");
            }
        }
        drop(work_send);
    });
    drop(result_send);
    output_handle.join().expect("failed to write to stdout");
    Ok(())
}
