//! 搜索流水线 RPC 载荷对比测量（2.0 全量传入 vs 3.0 缓存版本同步 + 轻量热路径）。
//!
//! 测量对象：
//! - 2.0 基线：每次按键携带全量 `Vec<SearchCandidate>`（含 `IconRequest` 与 `triggerKeywords`）
//! - 3.0 同步：刷新期一次性分片发送 `plugin/sync_candidates`（2,000 条/片，`CandidateIndexEntry`）
//! - 3.0 热路径：每次按键仅发送 `CalculateScoresParams`（`cacheVersion` + `query`）
//!
//! 运行：cargo run --release --example perf_payload -p hare-plugin-protocol

use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CachedCandidateData, ExecutionTarget, ScoreDetail, ScoreDetailKind, ScoredCandidate,
    SearchCandidate,
};
use hare_plugin_protocol::messages::{
    BoosterBoostParams, CalculateScoresParams, SyncCandidatesParams,
};
use serde::Serialize;
use std::borrow::Cow;
use std::time::Instant;

/// 2.0 协议基线载荷镜像（仅用于本基准对比旧版每次按键全量传输体积与耗时）。
#[derive(Serialize)]
struct LegacyCalculateScoresPayload<'a> {
    #[serde(rename = "componentId")]
    component_id: &'a str,
    #[serde(rename = "candidates")]
    candidates: &'a [SearchCandidate],
    #[serde(rename = "query")]
    query: &'a str,
}

/// 模拟一个典型数据源候选项（文件名/应用名 + 图标路径 + 执行目标）。
fn make_candidate(i: u64) -> SearchCandidate {
    SearchCandidate {
        id: i,
        name: format!("示例应用/文件名称{:04}.exe", i),
        icon: IconRequest::Path(format!("C:\\Program Files\\Hare\\apps\\item{}.exe", i)),
        target: ExecutionTarget::Path(format!("C:\\Program Files\\Hare\\apps\\item{}.exe", i)),
        keywords: vec!["keyword".into(), format!("kw{}", i % 100)],
        bias: 0.5,
        trigger_keywords: Vec::new(),
    }
}

/// 模拟引擎打分结果（含 2 条分数明细）。
fn make_scored(i: u64) -> ScoredCandidate {
    ScoredCandidate {
        candidate_id: i,
        score: 3.5,
        detailed_score: vec![
            ScoreDetail {
                score: 2.0,
                weight: 1.0,
                description: Cow::Borrowed("名称相似度"),
                kind: ScoreDetailKind::Add,
            },
            ScoreDetail {
                score: 1.5,
                weight: 1.0,
                description: Cow::Borrowed("关键词命中"),
                kind: ScoreDetailKind::Add,
            },
        ],
    }
}

fn fmt_us(d: std::time::Duration) -> String {
    format!("{:.0}µs", d.as_secs_f64() * 1e6)
}

fn main() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stdout)
        .init();
    const CHUNK_SIZE: usize = 2_000;

    for n in [500usize, 2000, 10000] {
        // 模拟宿主侧候选缓存（add_candidate 顺序分配 id）
        let candidates: Vec<SearchCandidate> = (1..=n as u64).map(make_candidate).collect();
        let mut cache = CachedCandidateData::new();
        for c in candidates {
            cache.add_candidate(c);
        }

        // 2.0 基线：每次按键全量传输 SearchCandidate
        let t = Instant::now();
        let legacy_payload = serde_json::to_vec(&LegacyCalculateScoresPayload {
            component_id: "com.example.engine",
            candidates: cache.get_candidates(),
            query: "示例查询词",
        })
        .unwrap();
        let legacy_ser = t.elapsed();

        // 3.0 刷新期冷同步：to_index() + 按 2,000 条分片 sync_candidates
        let t = Instant::now();
        let index = cache.to_index();
        let to_index = t.elapsed();

        let total_chunks = index.entries.len().div_ceil(CHUNK_SIZE).max(1);
        let t = Instant::now();
        let mut sync_bytes = 0usize;
        for (chunk_idx, entries) in index.entries.chunks(CHUNK_SIZE).enumerate() {
            let sync_params = SyncCandidatesParams {
                version: index.version,
                chunk_index: chunk_idx as u32,
                total_chunks: total_chunks as u32,
                entries: entries.to_vec(),
            };
            let bytes = serde_json::to_vec(&sync_params).unwrap();
            let back: SyncCandidatesParams = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(back.version, index.version);
            sync_bytes += bytes.len();
        }
        let sync_roundtrip = t.elapsed();

        // 3.0 热路径：calculate_scores 仅传 cacheVersion + query
        let t = Instant::now();
        let params = CalculateScoresParams {
            component_id: "com.example.engine".into(),
            cache_version: index.version,
            query: "示例查询词".into(),
        };
        let payload = serde_json::to_vec(&params).unwrap();
        let req_ser = t.elapsed();

        let t = Instant::now();
        let back: CalculateScoresParams = serde_json::from_slice(&payload).unwrap();
        let req_de = t.elapsed();
        assert_eq!(back.cache_version, index.version);

        // 3.0 响应方向与 booster_boost 热路径（仅带 cacheVersion + scored）
        let scored: Vec<ScoredCandidate> = (1..=n as u64).map(make_scored).collect();
        let t = Instant::now();
        let resp = serde_json::to_vec(&scored).unwrap();
        let resp_ser = t.elapsed();

        let t = Instant::now();
        let boost_params = BoosterBoostParams {
            component_id: "com.example.booster".into(),
            cache_version: index.version,
            scored: scored.clone(),
            query: "示例查询词".into(),
        };
        let boost_payload = serde_json::to_vec(&boost_params).unwrap();
        let boost_ser = t.elapsed();

        tracing::info!(
            n = n,
            legacy_req_bytes = legacy_payload.len(),
            legacy_ser_us = format_args!("{}", fmt_us(legacy_ser)),
            sync_chunks = total_chunks,
            sync_total_bytes = sync_bytes,
            to_index_us = format_args!("{}", fmt_us(to_index)),
            sync_roundtrip_us = format_args!("{}", fmt_us(sync_roundtrip)),
            v3_req_bytes = payload.len(),
            v3_req_ser_us = format_args!("{}", fmt_us(req_ser)),
            v3_req_de_us = format_args!("{}", fmt_us(req_de)),
            resp_bytes = resp.len(),
            resp_ser_us = format_args!("{}", fmt_us(resp_ser)),
            v3_boost_bytes = boost_payload.len(),
            v3_boost_ser_us = format_args!("{}", fmt_us(boost_ser)),
            "payload perf (2.0 legacy vs 3.0 sync + hot path)"
        );
    }
}
