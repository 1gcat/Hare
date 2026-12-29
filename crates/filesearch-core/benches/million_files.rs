//! 1,000,000 条目合成卷索引检索延迟与 `ZLFS` 快照冷加载性能基准。
//!
//! 仅使用标准库 `std::time::Instant`（`harness = false`），无需外部基准测试依赖即可在离线环境运行：
//! `cargo bench -p filesearch-core --bench million_files`

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use filesearch_core::proto::SortMode;
use filesearch_core::snapshot::{load_verified, save_atomic};
use filesearch_core::{CompactName, EntryId, EntryRecord, QuerySpec, SyncCursor, VolumeIndex};
use tempfile::TempDir;

/// 基准目标条目总数（1,000,000 个真实卷内条目：10,000 目录 + 990,000 文件）。
const TOTAL_ENTRIES: usize = 1_000_000;
/// 合成目录数量。
const DIR_COUNT: usize = 10_000;
/// 单次基准查询重复次数，用于统计平均与分位延迟。
const QUERY_ITERS: usize = 7;

/// 构造包含 1,000,000 条目录与文件（含部分中文文件名）的合成 [`VolumeIndex`]。
fn build_million_entry_index() -> (SyncCursor, VolumeIndex) {
    let root_id = EntryId(5);
    let mut records = Vec::with_capacity(TOTAL_ENTRIES + 1);
    records.push(EntryRecord {
        entry_id: root_id,
        parent_id: EntryId(0),
        name: CompactName::from_utf8(""),
        is_dir: true,
        size: None,
        modified_ft: Some(133_800_000_000_000_000),
        attributes: Some(0x10),
    });

    for d in 0..DIR_COUNT {
        let dir_id = EntryId(100 + d as u64);
        let parent_id = if d < 100 {
            root_id
        } else {
            EntryId(100 + (d % 100) as u64)
        };
        let name = if d % 25 == 0 {
            format!("项目目录_{d:04}")
        } else {
            format!("module_dir_{d:04}")
        };
        records.push(EntryRecord {
            entry_id: dir_id,
            parent_id,
            name: CompactName::from_utf8(name),
            is_dir: true,
            size: None,
            modified_ft: Some(133_800_000_000_000_000 - (d as i64) * 10_000_000),
            attributes: Some(0x10),
        });
    }

    let exts = ["rs", "txt", "pdf", "log", "dll", "docx"];
    let file_count = TOTAL_ENTRIES - DIR_COUNT;
    for i in 0..file_count {
        let parent_id = EntryId(100 + (i % DIR_COUNT) as u64);
        let ext = exts[i % exts.len()];
        let name = if i % 50 == 0 {
            format!("2026年度报告_{i:06}.{ext}")
        } else if i % 100 == 1 {
            format!("report_{i:06}.{ext}")
        } else if i % 100 == 2 {
            format!("annualReport_{i:06}.{ext}")
        } else {
            format!("asset_item_{i:06}.{ext}")
        };
        records.push(EntryRecord {
            entry_id: EntryId(100_000 + i as u64),
            parent_id,
            name: CompactName::from_utf8(name),
            is_dir: false,
            size: Some(((i as u64 % 4096) + 1) * 512),
            modified_ft: Some(133_800_000_000_000_000 - (i as i64 % 60) * 864_000_000_000),
            attributes: Some(0x20),
        });
    }

    let cursor = SyncCursor::NtfsUsn {
        volume_serial: 0x1122_3344_5566_7788,
        journal_id: 99,
        next_usn: 1_234_567_890,
    };
    let mut index = VolumeIndex::with_root(root_id);
    index.set_mount_prefix(r"C:\");
    index.apply_bootstrap(&records, Some(cursor));
    (cursor, index)
}

/// 统计指定查询在 `index` 上的最小/中位/平均耗时并输出基准摘要。
fn bench_query(
    label: &str,
    index: &VolumeIndex,
    raw_query: &str,
    sort_mode: SortMode,
    enable_pinyin: bool,
) {
    let cancel = AtomicBool::new(false);
    let spec = QuerySpec {
        raw_query: raw_query.to_string(),
        offset: 0,
        limit: Some(50),
        sort_mode,
        enable_pinyin,
        ..QuerySpec::default()
    };

    // 预热一次，同时对拼音查询可观测懒加载侧表首次构建耗时。
    let warm_start = Instant::now();
    let warm_out = index.query(&spec, &cancel, Duration::from_secs(10));
    let warm_ms = warm_start.elapsed().as_secs_f64() * 1_000.0;

    let mut samples_ms = Vec::with_capacity(QUERY_ITERS);
    for _ in 0..QUERY_ITERS {
        let t0 = Instant::now();
        let out = index.query(&spec, &cancel, Duration::from_secs(10));
        samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        assert_eq!(out.total_matched, warm_out.total_matched);
    }
    samples_ms.sort_by(f64::total_cmp);
    let min_ms = samples_ms[0];
    let median_ms = samples_ms[samples_ms.len() / 2];
    let avg_ms = samples_ms.iter().sum::<f64>() / (samples_ms.len() as f64);

    println!(
        "[{label}] query={raw_query:?} matched={} hits={} | cold={warm_ms:.2} ms | min={min_ms:.2} ms median={median_ms:.2} ms avg={avg_ms:.2} ms",
        warm_out.total_matched,
        warm_out.hits.len(),
    );
}

fn main() {
    println!("=== Hare filesearch-core 1M-Entry Benchmark ===");
    let build_start = Instant::now();
    let (cursor, index) = build_million_entry_index();
    let build_ms = build_start.elapsed().as_secs_f64() * 1_000.0;
    println!(
        "Bootstrap {} entries in {:.2} ms",
        index.entry_count(),
        build_ms
    );

    bench_query(
        "relevance-literal",
        &index,
        "report",
        SortMode::LauncherRelevance,
        false,
    );
    bench_query(
        "relevance-multi-or",
        &index,
        "report|annual|asset|module",
        SortMode::LauncherRelevance,
        false,
    );
    bench_query(
        "relevance-ext",
        &index,
        "ext:pdf report",
        SortMode::LauncherRelevance,
        false,
    );
    bench_query(
        "relevance-wildcard-size",
        &index,
        "*.rs size:>1kb",
        SortMode::LauncherRelevance,
        false,
    );
    bench_query(
        "relevance-pinyin",
        &index,
        "baogao",
        SortMode::LauncherRelevance,
        true,
    );
    bench_query(
        "relevance-fuzzy",
        &index,
        "~anrp",
        SortMode::LauncherRelevance,
        false,
    );
    bench_query(
        "explicit-dm-desc",
        &index,
        "sort:dm-desc ext:log",
        SortMode::Explicit,
        false,
    );

    let tmp = TempDir::new().expect("create benchmark tempdir");
    let snap_path = tmp.path().join("million_bench.zlfs.zst");

    let save_start = Instant::now();
    save_atomic(&snap_path, &cursor, &index).expect("save 1M snapshot");
    let save_ms = save_start.elapsed().as_secs_f64() * 1_000.0;
    let file_bytes = std::fs::metadata(&snap_path)
        .expect("stat 1M snapshot")
        .len();

    let load_start = Instant::now();
    let (loaded_cursor, loaded_index) =
        load_verified(&snap_path, 512 * 1024 * 1024).expect("load_verified 1M snapshot");
    let load_ms = load_start.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(loaded_cursor, cursor);
    assert_eq!(loaded_index.entry_count(), index.entry_count());

    println!(
        "[snapshot] size={:.2} MiB | save_atomic={save_ms:.2} ms | load_verified={load_ms:.2} ms",
        (file_bytes as f64) / (1024.0 * 1024.0),
    );
}
