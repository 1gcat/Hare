//! 主启动器离线 A/B 排序与延迟评测基准（Spec §6.2.3）。
//!
//! 零外部基准依赖（`harness = false`），使用确定性内置语料（300+ 双语应用/UWP/书签/命令/系统设置项）
//! 与 6 类共 84+ 条标注查询，同台对比：
//! 1. `StandardSearchModel`（现默认）
//! 2. `NucleoSearchModel`（纯 `nucleo-matcher`）
//! 3. `HybridNucleoPrototype`（评测内原型：`nucleo-matcher` 主打分 + 零命中时轻量 OSA Damerau-Levenshtein 兜底）
//!
//! 运行方式：`cargo bench -p hare-core --bench search_ranking_eval`

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use hare_core::builtin_plugin::keyword_optimizer::{
    FirstLetterExtractor, PinyinConverter, SpaceNormalizer, SpaceRemover, SymbolRemover,
    UpperCaseLetterExtractor, VersionNumberRemover,
};
use hare_core::builtin_plugin::search_engine::nucleo_search_model::NucleoSearchModel;
use hare_core::builtin_plugin::search_engine::standard_search_model::StandardSearchModel;
use hare_core::plugin_framework::{
    CandidatePipeline, SearchConfidence, SearchPipeline, TriggerFeedbackStore, arbitrate_results,
    arbitrate_results_with_signals,
};
use hare_core::utils::collapse_repeated_spaces;
use hare_plugin_api::config::{ComponentCore, ComponentType, Configurable, SettingDefinition};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CachedCandidateData, CandidateArbiterSignals, CandidateIndex, CandidateIndexEntry, DataSource,
    ExecutionTarget, KeywordOptimizer, QueryRevisionGate, ScoreDetail, ScoreDetailKind,
    ScoredCandidate, SearchCandidate, SearchEngine,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// 合成大索引规模（Category 6 延迟压测）。
const STRESS_CORPUS_SIZE: usize = 5_000;
/// 压测中每条查询的采样轮数，用于计算 P50/P99。
const STRESS_ITERS_PER_QUERY: usize = 7;

/// 评测用固定语料数据源。
struct StaticCorpusSource {
    core: ComponentCore,
    items: Vec<SearchCandidate>,
}

impl StaticCorpusSource {
    fn new(items: Vec<SearchCandidate>) -> Self {
        Self {
            core: ComponentCore::new(
                "bench-static-corpus".to_string(),
                "Bench Static Corpus".to_string(),
                "Deterministic launcher corpus for offline ranking evaluation".to_string(),
                ComponentType::DataSource,
                0,
            ),
            items,
        }
    }
}

#[async_trait]
impl Configurable for StaticCorpusSource {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

#[async_trait]
impl DataSource for StaticCorpusSource {
    async fn fetch_candidates(&self) -> CachedCandidateData {
        let mut data = CachedCandidateData::new();
        for item in &self.items {
            data.add_candidate(item.clone());
        }
        data
    }
}

/// 评测内实验原型：`nucleo-matcher` 主打分 + 零命中时轻量受限 Damerau-Levenshtein（OSA）错拼兜底。
struct HybridNucleoPrototype {
    core: ComponentCore,
}

impl HybridNucleoPrototype {
    fn new() -> Self {
        Self {
            core: ComponentCore::new(
                "hybrid-nucleo-prototype".to_string(),
                "Hybrid Nucleo Prototype".to_string(),
                "Benchmark-local nucleo-matcher with zero-hit OSA Damerau-Levenshtein fallback"
                    .to_string(),
                ComponentType::SearchEngine,
                30,
            ),
        }
    }
}

#[async_trait]
impl Configurable for HybridNucleoPrototype {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        Vec::new()
    }
}

/// 计算两个字符切片间的受限 Damerau-Levenshtein（OSA）编辑距离（支持相邻字符转置代价为 1）。
fn osa_damerau_levenshtein(a: &[char], b: &[char], max_dist: usize) -> usize {
    let m = a.len();
    let n = b.len();
    if m.abs_diff(n) > max_dist {
        return max_dist + 1;
    }
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let mut prev2 = vec![0usize; n + 1];
    let mut prev1: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for i in 1..=m {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (prev1[j] + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(prev2[j - 2] + 1);
            }
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[n]
}

/// 将字符串经 `filesearch_core::fold` 折叠为小写无重音字符切片。
fn fold_chars(text: &str, byte_buf: &mut Vec<u8>, char_buf: &mut Vec<char>) {
    byte_buf.clear();
    filesearch_core::fold::fold_into(text.as_bytes(), byte_buf);
    let folded = std::str::from_utf8(byte_buf).expect("valid UTF-8 folds to valid UTF-8");
    char_buf.clear();
    char_buf.extend(folded.chars());
}

/// 零命中错拼兜底：在候选关键词与按空白拆分的词元上执行有界 OSA 编辑距离匹配。
fn typo_fallback_score(
    q_chars: &[char],
    candidate: &CandidateIndexEntry,
    byte_buf: &mut Vec<u8>,
    kw_chars: &mut Vec<char>,
) -> Option<f64> {
    let q_len = q_chars.len();
    if q_len < 3 {
        return None;
    }
    let max_dist = if q_len <= 4 { 1 } else { 2 };
    let mut best: Option<f64> = None;

    for kw in &candidate.keywords {
        fold_chars(kw, byte_buf, kw_chars);
        if kw_chars.is_empty() {
            continue;
        }
        let mut best_dist = osa_damerau_levenshtein(q_chars, kw_chars, max_dist);
        let mut token_prefix_bonus = 0.0;
        let full_len = kw_chars.len();
        if best_dist > 0 && kw_chars.contains(&' ') {
            for token in kw_chars.split(|c| !c.is_alphanumeric()) {
                if token.len() < 3 {
                    continue;
                }
                let d = osa_damerau_levenshtein(q_chars, token, max_dist);
                if d < best_dist {
                    best_dist = d;
                    token_prefix_bonus = if token.first() == q_chars.first() {
                        8.0
                    } else {
                        0.0
                    };
                }
            }
        }
        if best_dist <= max_dist {
            let denom = q_len.max(full_len.min(q_len + 3)) as f64;
            let prefix_bonus = if kw_chars.first() == q_chars.first() {
                12.0
            } else {
                token_prefix_bonus
            };
            let score = 100.0 * (1.0 - (best_dist as f64) / (denom + 1.0)) + prefix_bonus;
            best = Some(best.map_or(score, |prev| prev.max(score)));
        }
    }
    best
}

/// 批量计算 `HybridNucleoPrototype` 的分数，返回 `(scores, signals)`。
async fn run_hybrid(
    index: &CandidateIndex,
    query: &str,
    with_details: bool,
    gate: Option<&QueryRevisionGate>,
) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
    if gate.is_some_and(|g| !g.is_current()) {
        return None;
    }
    let trimmed = query.trim();
    if trimmed.is_empty() {
        let scored = index
            .entries
            .iter()
            .map(|c| ScoredCandidate {
                candidate_id: c.id,
                score: c.bias,
                detailed_score: if with_details {
                    vec![ScoreDetail {
                        score: c.bias,
                        weight: 1.0,
                        description: Cow::Borrowed("固定偏移(无匹配)"),
                        kind: ScoreDetailKind::Add,
                    }]
                } else {
                    Vec::new()
                },
            })
            .collect();
        let signals = vec![CandidateArbiterSignals::default(); index.entries.len()];
        return Some((scored, signals));
    }

    let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
    let single_char_query = {
        let mut chars = trimmed.chars();
        if chars.next().is_some() && chars.next().is_none() {
            String::from_utf8(filesearch_core::fold::fold(trimmed.as_bytes())).ok()
        } else {
            None
        }
    };
    let mut config = Config::DEFAULT;
    config.prefer_prefix = true;
    let mut matcher = Matcher::new(config);
    let mut char_buf = Vec::new();
    let mut fold_buf = Vec::new();
    let mut scored = Vec::with_capacity(index.entries.len());
    let mut signals = Vec::with_capacity(index.entries.len());
    let mut any_nucleo_hit = false;

    for (idx, candidate) in index.entries.iter().enumerate() {
        let mut best_raw: Option<u32> = None;
        for kw in &candidate.keywords {
            char_buf.clear();
            let hay = Utf32Str::new(kw, &mut char_buf);
            if let Some(mut s) = pattern.score(hay, &mut matcher)
                && s > 0
            {
                if let Some(q_folded) = single_char_query.as_deref() {
                    fold_buf.clear();
                    filesearch_core::fold::fold_into(kw.as_bytes(), &mut fold_buf);
                    if fold_buf.starts_with(q_folded.as_bytes()) {
                        s = s.saturating_add(8);
                    }
                }
                best_raw = Some(best_raw.map_or(s, |p| p.max(s)));
            }
        }
        if let Some(raw) = best_raw {
            any_nucleo_hit = true;
            let raw_f = f64::from(raw);
            let final_score = raw_f + candidate.bias;
            scored.push(ScoredCandidate {
                candidate_id: candidate.id,
                score: final_score,
                detailed_score: if with_details {
                    vec![ScoreDetail {
                        score: raw_f,
                        weight: 1.0,
                        description: Cow::Borrowed("Nucleo 模糊匹配分"),
                        kind: ScoreDetailKind::Add,
                    }]
                } else {
                    Vec::new()
                },
            });
            signals.push(CandidateArbiterSignals {
                has_valid_engine_match: final_score.is_finite() && raw > 0,
                has_positive_query_affinity: false,
            });
        } else {
            scored.push(ScoredCandidate {
                candidate_id: candidate.id,
                score: candidate.bias,
                detailed_score: if with_details {
                    vec![ScoreDetail {
                        score: candidate.bias,
                        weight: 1.0,
                        description: Cow::Borrowed("固定偏移(无匹配)"),
                        kind: ScoreDetailKind::Add,
                    }]
                } else {
                    Vec::new()
                },
            });
            signals.push(CandidateArbiterSignals::default());
        }
        if (idx + 1) & 255 == 0 {
            if gate.is_some_and(|g| !g.is_current()) {
                return None;
            }
            tokio::task::consume_budget().await;
            if gate.is_some_and(|g| !g.is_current()) {
                return None;
            }
        }
    }

    // 仅当 `nucleo-matcher` 全量零命中时触发轻量受限 Damerau-Levenshtein 错拼兜底。
    if !any_nucleo_hit && trimmed.chars().count() >= 3 {
        let mut q_bytes = Vec::new();
        let mut q_chars = Vec::new();
        fold_chars(trimmed, &mut q_bytes, &mut q_chars);
        let mut kw_bytes = Vec::new();
        let mut kw_chars = Vec::new();
        for (idx, candidate) in index.entries.iter().enumerate() {
            if let Some(fb_score) =
                typo_fallback_score(&q_chars, candidate, &mut kw_bytes, &mut kw_chars)
            {
                let final_score = fb_score + candidate.bias;
                scored[idx].score = final_score;
                if with_details {
                    scored[idx].detailed_score = vec![ScoreDetail {
                        score: fb_score,
                        weight: 1.0,
                        description: Cow::Borrowed("OSA 错拼兜底分"),
                        kind: ScoreDetailKind::Add,
                    }];
                }
                signals[idx].has_valid_engine_match = final_score.is_finite() && fb_score > 0.0;
            }
        }
    }

    Some((scored, signals))
}

#[async_trait]
impl SearchEngine for HybridNucleoPrototype {
    async fn calculate_scores(&self, index: &CandidateIndex, query: &str) -> Vec<ScoredCandidate> {
        run_hybrid(index, query, true, None)
            .await
            .map(|(s, _)| s)
            .unwrap_or_default()
    }

    async fn calculate_scores_fast(
        &self,
        index: &CandidateIndex,
        query: &str,
        gate: Option<&QueryRevisionGate>,
    ) -> Option<(Vec<ScoredCandidate>, Vec<CandidateArbiterSignals>)> {
        run_hybrid(index, query, false, gate).await
    }
}

/// 构造单个候选项（名称同时作为初始关键词）。
fn mk_item(name: &str, keywords: &[&str]) -> SearchCandidate {
    let mut kws = Vec::with_capacity(keywords.len() + 1);
    kws.push(name.to_string());
    for kw in keywords {
        kws.push((*kw).to_string());
    }
    SearchCandidate {
        id: 0,
        name: name.to_string(),
        icon: IconRequest::Path(format!("{name}.exe")),
        target: ExecutionTarget::Path(format!("{name}.exe")),
        keywords: kws,
        bias: 0.0,
        trigger_keywords: Vec::new(),
    }
}

/// 构造 320+ 条确定性真实感双语桌面启动器语料（经内置 `KeywordOptimizer` 全链加工）。
fn build_realistic_corpus_items() -> Vec<SearchCandidate> {
    let mut items = vec![
        // 主流英文/跨平台应用
        mk_item("Google Chrome", &["browser", "chrome"]),
        mk_item("Visual Studio Code", &["editor", "vscode", "code"]),
        mk_item("Visual Studio 2022", &["ide", "vs2022"]),
        mk_item("Microsoft Edge", &["browser", "edge"]),
        mk_item("Mozilla Firefox", &["browser", "firefox"]),
        mk_item("Windows Terminal", &["wt", "terminal", "console"]),
        mk_item("PowerShell 7", &["pwsh", "shell"]),
        mk_item("IntelliJ IDEA", &["idea", "jetbrains", "java"]),
        mk_item("PyCharm Professional", &["pycharm", "python", "ide"]),
        mk_item("WebStorm", &["webstorm", "js", "ts"]),
        mk_item("DataGrip", &["datagrip", "sql", "db"]),
        mk_item("CLion", &["clion", "cpp", "cmake"]),
        mk_item("RustRover", &["rustrover", "rust", "ide"]),
        mk_item("GitHub Desktop", &["github", "git", "gui"]),
        mk_item("Notepad++", &["notepad++", "npp", "editor"]),
        mk_item("Notepad", &["notepad", "txt"]),
        mk_item("Obsidian", &["obsidian", "notes", "markdown"]),
        mk_item("Spotify", &["spotify", "music"]),
        mk_item("Discord", &["discord", "chat", "voice"]),
        mk_item("Telegram Desktop", &["telegram", "chat"]),
        mk_item("Slack", &["slack", "team", "chat"]),
        mk_item("Zoom Workplace", &["zoom", "meeting"]),
        mk_item("Docker Desktop", &["docker", "container"]),
        mk_item("Postman", &["postman", "api", "http"]),
        mk_item("Adobe Photoshop 2026", &["photoshop", "ps", "image"]),
        mk_item("Adobe Premiere Pro", &["premiere", "pr", "video"]),
        mk_item("Adobe After Effects", &["after effects", "ae", "vfx"]),
        mk_item("Blender", &["blender", "3d"]),
        mk_item("OBS Studio", &["obs", "stream", "record"]),
        mk_item("Microsoft Word", &["word", "doc"]),
        mk_item("Microsoft Excel", &["excel", "sheet", "xls"]),
        mk_item("Microsoft PowerPoint", &["powerpoint", "ppt"]),
        mk_item("Microsoft Outlook", &["outlook", "mail"]),
        mk_item("Microsoft Teams", &["teams", "meeting"]),
        mk_item("Paint", &["paint", "mspaint", "draw"]),
        mk_item("Steam", &["steam", "game"]),
        mk_item("7-Zip File Manager", &["7-zip", "archive"]),
        mk_item("Snipaste", &["snipaste", "screenshot"]),
        mk_item("ShareX", &["sharex", "screenshot"]),
        mk_item("Everything", &["everything", "filesearch"]),
        mk_item("Thunderbird", &["thunderbird", "email"]),
        mk_item("SQL Server Management Studio", &["ssms", "sql"]),
        mk_item("Git Bash", &["git", "bash"]),
        mk_item("Zed", &["zed", "editor"]),
        mk_item("Alacritty", &["alacritty", "terminal"]),
        mk_item("WezTerm", &["wezterm", "terminal"]),
        mk_item("Figma", &["figma", "design"]),
        mk_item("Notion", &["notion", "docs"]),
        mk_item("Linear", &["linear", "issue"]),
        mk_item("VLC media player", &["vlc", "video"]),
        mk_item("WinRAR", &["winrar", "archive"]),
        mk_item("WireGuard", &["wireguard", "vpn"]),
        mk_item("Bitwarden", &["bitwarden", "password"]),
        mk_item("1Password", &["1password", "password"]),
        mk_item("Tailscale", &["tailscale", "vpn"]),
        mk_item("Insomnia", &["insomnia", "api"]),
        mk_item("Sublime Text", &["sublime", "editor"]),
        mk_item("avscanner", &["antivirus", "scanner"]),
        mk_item("Hare", &["hare", "launcher"]),
        mk_item("Hare Docs", &["hare", "docs"]),
        mk_item("Harness", &["ci", "cd"]),
        // 中文应用与系统设置
        mk_item("微信", &["wechat", "chat"]),
        mk_item("企业微信", &["wecom", "work"]),
        mk_item("计算器", &["calc", "calculator"]),
        mk_item("系统设置", &["settings", "system"]),
        mk_item("网易云音乐", &["music", "cloudmusic"]),
        mk_item("QQ音乐", &["qqmusic", "music"]),
        mk_item("QQ", &["qq", "chat"]),
        mk_item("钉钉", &["dingtalk", "work"]),
        mk_item("飞书", &["feishu", "lark"]),
        mk_item("百度网盘", &["baidunetdisk", "cloud"]),
        mk_item("哔哩哔哩", &["bilibili", "video"]),
        mk_item("截图工具", &["snipping", "screenshot"]),
        mk_item("命令提示符", &["cmd", "command"]),
        mk_item("控制面板", &["control", "panel"]),
        mk_item("任务管理器", &["taskmgr", "process"]),
        mk_item("资源管理器", &["explorer", "files"]),
        mk_item("注册表编辑器", &["regedit", "registry"]),
        mk_item("设备管理器", &["devmgmt", "device"]),
        mk_item("磁盘管理", &["diskmgmt", "disk"]),
        mk_item("服务", &["services", "msc"]),
        mk_item("环境变量", &["env", "path"]),
        mk_item("蓝牙设置", &["bluetooth", "settings"]),
        mk_item("网络和共享中心", &["network", "settings"]),
        mk_item("声音设置", &["sound", "audio"]),
        mk_item("显示设置", &["display", "monitor"]),
        mk_item("电源选项", &["power", "battery"]),
        mk_item("远程桌面连接", &["mstsc", "rdp"]),
        mk_item("腾讯会议", &["meeting", "tencent"]),
        mk_item("支付宝", &["alipay", "pay"]),
        mk_item("淘宝", &["taobao", "shop"]),
        mk_item("知乎", &["zhihu", "qa"]),
        mk_item("文档中心", &["docs", "center"]),
        mk_item("浏览器下载", &["downloads"]),
        mk_item("壁纸切换", &["wallpaper"]),
        // 书签与带变音符号条目
        mk_item("Rust Documentation", &["bookmark", "rust", "doc"]),
        mk_item(
            "GitHub Hare Issues",
            &["bookmark", "github", "hare", "issue"],
        ),
        mk_item("Tokio Async Runtime Guide", &["bookmark", "tokio", "async"]),
        mk_item("GPUI Kit Reference", &["bookmark", "gpui", "kit"]),
        mk_item("MDN Web Docs", &["bookmark", "mdn", "web"]),
        mk_item("Stack Overflow", &["bookmark", "stack", "overflow"]),
        mk_item("Docker Hub Registry", &["bookmark", "docker", "hub"]),
        mk_item("The Cargo Book", &["bookmark", "cargo", "book"]),
        mk_item("Linux Kernel Archives", &["bookmark", "linux", "kernel"]),
        mk_item("Hacker News", &["bookmark", "hacker", "news"]),
        mk_item("AWS Management Console", &["bookmark", "aws", "console"]),
        mk_item("Visual Studio Code Docs", &["bookmark", "vscode", "docs"]),
        mk_item("Café Menu", &["bookmark", "coffee"]),
        mk_item("Über Eats", &["bookmark", "food"]),
        mk_item("Naïve Bayes Guide", &["bookmark", "ml"]),
        mk_item("Straße Maps", &["bookmark", "maps"]),
        mk_item("Crème Brûlée Recipe", &["bookmark", "recipe"]),
        mk_item("São Paulo Weather", &["bookmark", "weather"]),
        mk_item("Zürich Transit", &["bookmark", "transit"]),
        mk_item("Łódź Travel Guide", &["bookmark", "travel"]),
    ];

    // 补齐干扰/背景应用、UWP 项、命令与书签至 320 条以上。
    let prefixes = [
        "Azure",
        "Cloud",
        "Data",
        "Dev",
        "Enterprise",
        "Fast",
        "Global",
        "Hyper",
        "Light",
        "Media",
        "Net",
        "Open",
        "Pro",
        "Quick",
        "Smart",
        "Sync",
        "Tool",
        "Ultra",
        "Web",
        "Work",
    ];
    let suffixes = [
        "Analyzer",
        "Builder",
        "Client",
        "Console",
        "Dashboard",
        "Helper",
        "Monitor",
        "Player",
        "Reader",
        "Studio",
        "Updater",
    ];
    for (p_idx, p) in prefixes.iter().enumerate() {
        for (s_idx, s) in suffixes.iter().enumerate() {
            let name = format!("{p} {s}");
            let tag = format!("util-{p_idx}-{s_idx}");
            items.push(mk_item(&name, &[&tag]));
        }
    }
    items
}

/// 通过真实内置 `KeywordOptimizer` 流水线构建 `CachedCandidateData`。
async fn build_pipeline_cache(items: Vec<SearchCandidate>) -> CachedCandidateData {
    let mut pipeline = CandidatePipeline::new();
    pipeline.add_source(Arc::new(StaticCorpusSource::new(items)));
    let optimizers: Vec<Arc<dyn KeywordOptimizer>> = vec![
        Arc::new(SpaceNormalizer::new()),
        Arc::new(SpaceRemover::new()),
        Arc::new(SymbolRemover::new()),
        Arc::new(UpperCaseLetterExtractor::new()),
        Arc::new(FirstLetterExtractor::new()),
        Arc::new(PinyinConverter::new()),
        Arc::new(VersionNumberRemover::new()),
    ];
    for opt in optimizers {
        pipeline.add_keyword_optimizer(opt);
    }
    pipeline.collect().await
}

/// 构造 5,000 条合成候选索引用于 P50/P99 延迟压测。
fn build_stress_index(base_entries: &[CandidateIndexEntry]) -> CandidateIndex {
    let mut entries = Vec::with_capacity(STRESS_CORPUS_SIZE);
    let mut id = 1u64;
    for item in base_entries {
        entries.push(CandidateIndexEntry {
            id,
            name: item.name.clone(),
            target: item.target.clone(),
            keywords: item.keywords.clone(),
            bias: 0.0,
        });
        id += 1;
    }
    let domains = [
        "Project", "Module", "Service", "Report", "Archive", "Script", "Config", "Bookmark",
        "Utility", "System",
    ];
    while entries.len() < STRESS_CORPUS_SIZE {
        let i = entries.len();
        let domain = domains[i % domains.len()];
        let name = if i % 7 == 0 {
            format!("项目{domain}_{i:04}")
        } else {
            format!("{domain} Tool {i:04}")
        };
        entries.push(CandidateIndexEntry {
            id,
            name: name.clone(),
            target: ExecutionTarget::Path(format!("C:\\Apps\\app_{i:04}.exe")),
            keywords: vec![name.clone(), name.to_lowercase(), format!("t{i}")],
            bias: 0.0,
        });
        id += 1;
    }
    CandidateIndex {
        version: 99,
        entries,
    }
}

/// 单条标注评测查询。
struct LabeledQuery {
    category: &'static str,
    query: &'static str,
    expected_name: &'static str,
}

/// 构建 5 大相关性类别共 84 条标注查询。
fn build_labeled_queries() -> Vec<LabeledQuery> {
    vec![
        // 1. Exact & Prefix (18)
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "chr",
            expected_name: "Google Chrome",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "chrome",
            expected_name: "Google Chrome",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "vs",
            expected_name: "Visual Studio Code",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "note",
            expected_name: "Notepad",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "fire",
            expected_name: "Mozilla Firefox",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "edge",
            expected_name: "Microsoft Edge",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "calc",
            expected_name: "计算器",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "zoom",
            expected_name: "Zoom Workplace",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "slack",
            expected_name: "Slack",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "disc",
            expected_name: "Discord",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "spot",
            expected_name: "Spotify",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "obs",
            expected_name: "OBS Studio",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "word",
            expected_name: "Microsoft Word",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "excel",
            expected_name: "Microsoft Excel",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "paint",
            expected_name: "Paint",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "hare",
            expected_name: "Hare",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "steam",
            expected_name: "Steam",
        },
        LabeledQuery {
            category: "1.Exact/Prefix",
            query: "figma",
            expected_name: "Figma",
        },
        // 2. CamelCase & Acronyms (16)
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "vsc",
            expected_name: "Visual Studio Code",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "wt",
            expected_name: "Windows Terminal",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "pwsh",
            expected_name: "PowerShell 7",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "idea",
            expected_name: "IntelliJ IDEA",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "npp",
            expected_name: "Notepad++",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "ps",
            expected_name: "Adobe Photoshop 2026",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "pr",
            expected_name: "Adobe Premiere Pro",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "ae",
            expected_name: "Adobe After Effects",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "ssms",
            expected_name: "SQL Server Management Studio",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "ghd",
            expected_name: "GitHub Desktop",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "rr",
            expected_name: "RustRover",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "dg",
            expected_name: "DataGrip",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "ws",
            expected_name: "WebStorm",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "vlc",
            expected_name: "VLC media player",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "7z",
            expected_name: "7-Zip File Manager",
        },
        LabeledQuery {
            category: "2.Camel/Acronym",
            query: "wzt",
            expected_name: "WezTerm",
        },
        // 3. CJK Full & Initial Pinyin (18)
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "wx",
            expected_name: "微信",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "weixin",
            expected_name: "微信",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "qywx",
            expected_name: "企业微信",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "jsq",
            expected_name: "计算器",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "jisuanqi",
            expected_name: "计算器",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "xtsz",
            expected_name: "系统设置",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "shezhi",
            expected_name: "系统设置",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "wangyiyun",
            expected_name: "网易云音乐",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "wyy",
            expected_name: "网易云音乐",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "qqyy",
            expected_name: "QQ音乐",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "dingding",
            expected_name: "钉钉",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "feishu",
            expected_name: "飞书",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "bdwp",
            expected_name: "百度网盘",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "blbl",
            expected_name: "哔哩哔哩",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "kzmb",
            expected_name: "控制面板",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "rwglq",
            expected_name: "任务管理器",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "zyglq",
            expected_name: "资源管理器",
        },
        LabeledQuery {
            category: "3.CJK/Pinyin",
            query: "txhy",
            expected_name: "腾讯会议",
        },
        // 4. Typos & Transpositions (16)
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "chorme",
            expected_name: "Google Chrome",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "vscdoe",
            expected_name: "Visual Studio Code",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "wecaht",
            expected_name: "微信",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "firefxo",
            expected_name: "Mozilla Firefox",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "notepda",
            expected_name: "Notepad",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "spoitfy",
            expected_name: "Spotify",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "discrod",
            expected_name: "Discord",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "telgram",
            expected_name: "Telegram Desktop",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "terimnal",
            expected_name: "Windows Terminal",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "excle",
            expected_name: "Microsoft Excel",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "outlok",
            expected_name: "Microsoft Outlook",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "slakc",
            expected_name: "Slack",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "pychram",
            expected_name: "PyCharm Professional",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "obsiidan",
            expected_name: "Obsidian",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "githbu",
            expected_name: "GitHub Desktop",
        },
        LabeledQuery {
            category: "4.Typos/Trans",
            query: "dokcer",
            expected_name: "Docker Desktop",
        },
        // 5. Multi-word, Bookmarks & Accents (16)
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "rust doc",
            expected_name: "Rust Documentation",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "github hare issue",
            expected_name: "GitHub Hare Issues",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "cafe",
            expected_name: "Café Menu",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "uber",
            expected_name: "Über Eats",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "naive",
            expected_name: "Naïve Bayes Guide",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "strasse",
            expected_name: "Straße Maps",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "tokio async",
            expected_name: "Tokio Async Runtime Guide",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "gpui kit",
            expected_name: "GPUI Kit Reference",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "mdn web",
            expected_name: "MDN Web Docs",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "stack overflow",
            expected_name: "Stack Overflow",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "docker hub",
            expected_name: "Docker Hub Registry",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "cargo book",
            expected_name: "The Cargo Book",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "linux kernel",
            expected_name: "Linux Kernel Archives",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "hacker news",
            expected_name: "Hacker News",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "aws console",
            expected_name: "AWS Management Console",
        },
        LabeledQuery {
            category: "5.Multi/Accent",
            query: "vscode docs",
            expected_name: "Visual Studio Code Docs",
        },
    ]
}

/// 按降序分值排序（平局按 candidate_id 升序保证完全确定性），计算 MRR@5 与 Top-1。
fn rank_metrics(mut scored: Vec<ScoredCandidate>, expected_id: u64) -> (f64, bool) {
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.candidate_id.cmp(&b.candidate_id))
    });
    let top1 = scored
        .first()
        .is_some_and(|s| s.candidate_id == expected_id && s.score > 0.0);
    let mrr5 = scored
        .iter()
        .take(5)
        .position(|s| s.candidate_id == expected_id && s.score > 0.0)
        .map_or(0.0, |pos| 1.0 / (pos as f64 + 1.0));
    (mrr5, top1)
}

/// 从升序排列的耗时样本（µs）中提取指定分位数。
fn percentile_us(sorted_us: &[f64], p: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() as f64 - 1.0) * p).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    rt.block_on(async {
        let cached = build_pipeline_cache(build_realistic_corpus_items()).await;
        let index = cached.to_index();

        let mut name_to_id: HashMap<String, u64> = HashMap::new();
        for entry in &index.entries {
            name_to_id.insert(entry.name.clone(), entry.id);
        }

        let queries = build_labeled_queries();
        for q in &queries {
            assert!(
                name_to_id.contains_key(q.expected_name),
                "missing labeled target {:?} in corpus",
                q.expected_name
            );
        }

        let engines: [(&str, Arc<dyn SearchEngine>); 3] = [
            ("Standard", Arc::new(StandardSearchModel::new())),
            ("Nucleo", Arc::new(NucleoSearchModel::new())),
            ("HybridProto", Arc::new(HybridNucleoPrototype::new())),
        ];

        let categories = [
            "1.Exact/Prefix",
            "2.Camel/Acronym",
            "3.CJK/Pinyin",
            "4.Typos/Trans",
            "5.Multi/Accent",
        ];

        println!(
            "=== Hare Search Ranking Offline A/B Eval ({} corpus entries, {} labeled queries) ===",
            index.entries.len(),
            queries.len()
        );
        println!(
            "{:<18} | {:>3} | {:<18} | {:<18} | {:<18}",
            "Category", "N", "Standard(MRR/T1)", "Nucleo(MRR/T1)", "Hybrid(MRR/T1)"
        );
        println!("{}", "-".repeat(88));

        let mut overall_mrr = [0.0f64; 3];
        let mut overall_t1 = [0usize; 3];

        for cat in categories {
            let cat_queries: Vec<&LabeledQuery> =
                queries.iter().filter(|q| q.category == cat).collect();
            let mut mrr_sum = [0.0f64; 3];
            let mut t1_sum = [0usize; 3];
            for q in &cat_queries {
                let expected_id = name_to_id[q.expected_name];
                let norm = collapse_repeated_spaces(&q.query.to_lowercase());
                for (ei, (_name, engine)) in engines.iter().enumerate() {
                    let (scored, _signals) = engine
                        .calculate_scores_fast(&index, &norm, None)
                        .await
                        .expect("un-cancelled eval");
                    let (mrr5, top1) = rank_metrics(scored, expected_id);
                    mrr_sum[ei] += mrr5;
                    t1_sum[ei] += usize::from(top1);
                    overall_mrr[ei] += mrr5;
                    overall_t1[ei] += usize::from(top1);
                }
            }
            let n = cat_queries.len() as f64;
            println!(
                "{:<18} | {:>3} | {:>6.3} / {:>6.1}%   | {:>6.3} / {:>6.1}%   | {:>6.3} / {:>6.1}%",
                cat,
                cat_queries.len(),
                mrr_sum[0] / n,
                t1_sum[0] as f64 * 100.0 / n,
                mrr_sum[1] / n,
                t1_sum[1] as f64 * 100.0 / n,
                mrr_sum[2] / n,
                t1_sum[2] as f64 * 100.0 / n,
            );
        }

        let total = queries.len() as f64;
        println!("{}", "-".repeat(88));
        println!(
            "{:<18} | {:>3} | {:>6.3} / {:>6.1}%   | {:>6.3} / {:>6.1}%   | {:>6.3} / {:>6.1}%",
            "OVERALL (1..5)",
            queries.len(),
            overall_mrr[0] / total,
            overall_t1[0] as f64 * 100.0 / total,
            overall_mrr[1] / total,
            overall_t1[1] as f64 * 100.0 / total,
            overall_mrr[2] / total,
            overall_t1[2] as f64 * 100.0 / total,
        );

        // Category 6: 5,000-entry latency P50/P99 (us) & IntentArbiter confidence consistency.
        let stress_index = build_stress_index(&index.entries);
        let stress_queries = [
            "vsc", "chrome", "wx", "chorme", "rust doc", "cafe", "project", "zzzzzz",
        ];
        println!(
            "\n=== 6. Stress Latency ({} entries, {} samples/query) & IntentArbiter Parity ===",
            stress_index.entries.len(),
            STRESS_ITERS_PER_QUERY
        );
        println!(
            "{:<14} | {:>10} | {:>10} | {:>10}",
            "Engine", "P50 (us)", "P99 (us)", "Arbiter OK"
        );
        println!("{}", "-".repeat(54));

        let arbiter_cases = [
            ("vsc", SearchConfidence::Strong),
            ("chrome", SearchConfidence::Strong),
            ("studio code", SearchConfidence::Weak),
            ("zzzzzz", SearchConfidence::Miss),
            ("how to parse json", SearchConfidence::Miss),
        ];
        let feedback = TriggerFeedbackStore::new();

        for (engine_name, engine) in &engines {
            // 预热语料统计缓存 / 分支预测。
            let _ = engine
                .calculate_scores_fast(&stress_index, "warmup", None)
                .await;

            let mut timings_us = Vec::with_capacity(stress_queries.len() * STRESS_ITERS_PER_QUERY);
            for q in stress_queries {
                for _ in 0..STRESS_ITERS_PER_QUERY {
                    let start = Instant::now();
                    let _ = engine.calculate_scores_fast(&stress_index, q, None).await;
                    timings_us.push(start.elapsed().as_secs_f64() * 1_000_000.0);
                }
            }
            timings_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

            let search_pipeline = SearchPipeline::new(Arc::clone(engine), Vec::new(), 16);
            let mut arbiter_ok = 0usize;
            for (raw_q, expected_conf) in arbiter_cases {
                let norm = collapse_repeated_spaces(&raw_q.to_lowercase());
                let full_scored = search_pipeline.search(&index, &norm).await;
                let res_full = arbitrate_results(
                    raw_q,
                    false,
                    full_scored,
                    &cached,
                    Vec::new(),
                    &feedback,
                    10,
                );
                let (fast_scored, fast_signals) = engine
                    .calculate_scores_fast(&index, &norm, None)
                    .await
                    .expect("un-cancelled arbiter check");
                let mut pairs: Vec<(ScoredCandidate, CandidateArbiterSignals)> = fast_scored
                    .into_iter()
                    .zip(fast_signals)
                    .filter(|(c, _)| c.score.is_finite())
                    .collect();
                pairs.sort_by(|(a, _), (b, _)| b.score.total_cmp(&a.score));
                let (sorted_fast, sorted_signals): (Vec<_>, Vec<_>) =
                    pairs.into_iter().take(16).unzip();
                let res_fast = arbitrate_results_with_signals(
                    raw_q,
                    false,
                    sorted_fast,
                    Some(&sorted_signals),
                    &cached,
                    Vec::new(),
                    &feedback,
                    10,
                );
                if res_full.confidence == expected_conf
                    && res_fast.confidence == res_full.confidence
                {
                    arbiter_ok += 1;
                }
            }

            println!(
                "{:<14} | {:>10.1} | {:>10.1} | {:>6}/{}",
                engine_name,
                percentile_us(&timings_us, 0.50),
                percentile_us(&timings_us, 0.99),
                arbiter_ok,
                arbiter_cases.len()
            );
        }
    });
}
