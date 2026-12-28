//! 宿主 embedding 缓存：按 {文本, 供应商, 模型, 维度} 的 SHA-256 键缓存向量化结果。
//!
//! 两层结构：L1 为进程内 LRU（热命中零 IO），L2 为经 PluginHandle::cache_* 落盘的
//! 分片文件（<domain>/<sha前2位>/<sha>.bin）。缓存只存 provider 原始输出向量，
//! 不改变归一化等向量语义；L2 文件损坏/版本不符时删除并视为未命中（自愈）。

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::runtime;
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::model::ModelEmbeddingRequest;
use lru::LruCache;
use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

/// 缓存域（PluginHandle::cache_* 的 domain 参数）。
pub const CACHE_DOMAIN: &str = "model-embedding";
/// L1 内存缓存条数上限。
const L1_CAPACITY: usize = 4096;
/// L2 磁盘缓存条数上限（必须大于 L1：L1 是热数据 LRU，L2 是全量落盘）。
const L2_MAX_ENTRIES: usize = 4096 * 4;
/// L2 后台落盘有界通道容量，防止批量写入时派生无界后台任务与堆积内存。
const L2_WRITE_QUEUE_CAPACITY: usize = 512;
/// L2 容量清理的写入节流间隔（单 worker 每成功落盘该次数才执行一次 `cache_cleanup`）。
const L2_CLEANUP_INTERVAL: usize = 256;
/// L2 文件 magic（ZLEB + version 1，小端 f32）。
const L2_MAGIC: &[u8; 4] = b"ZLEB";
const L2_VERSION: u8 = 1;

/// L2 后台落盘队列条目（仅限本文件内单一写入 worker 消费）。
struct CacheWriteItem {
    /// 分片后的相对缓存键（`<sha前2位>/<sha>.bin`）。
    rel_key: String,
    /// 已按 L2 线格式编码的向量字节载荷。
    data: Vec<u8>,
}

/// 缓存键载荷：提供方身份 + 单条输入请求（全字段参与键）。
///
/// 仅限本文件内使用；序列化整个单元素请求，未来新增请求字段自动参与键，
/// 无需在键计算处同步维护字段清单。
#[derive(Serialize)]
struct CacheKeyPayload<'a> {
    /// 提供方身份（如 "openai"），与 model_id 前缀独立：不同提供方的相同 model_id 相互隔离。
    provider: &'a str,
    /// 单条输入请求（input 仅含该条文本及其对应的 task_type/dimensions）。
    request: &'a ModelEmbeddingRequest,
}

/// 计算缓存键：`sha256(serde_json(provider ‖ 单条输入请求))`。
/// 提供方/模型/文本/任务类型/维度任一不同即不同条目；
/// 组装由提供方内部完成，键直接覆盖请求参数全集，无需感知最终输入文本。
pub fn compute_key(provider: &str, single: &ModelEmbeddingRequest) -> [u8; 32] {
    let payload = CacheKeyPayload {
        provider,
        request: single,
    };
    let bytes = serde_json::to_vec(&payload).expect("缓存键载荷序列化不应失败");
    Sha256::digest(&bytes).into()
}

/// 缓存键对应的分片路径（<sha前2位>/<sha>.bin）。
fn l2_rel_key(key: &[u8; 32]) -> String {
    let hex = hex_bytes(key);
    format!("{}/{}.bin", &hex[..2], hex)
}

fn hex_bytes(key: &[u8; 32]) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

/// 向量序列化：magic + version + dimensions(u32 LE) + f32s(LE)。
fn encode_vector(dimensions: u32, vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + vec.len() * 4);
    out.extend_from_slice(L2_MAGIC);
    out.push(L2_VERSION);
    out.extend_from_slice(&dimensions.to_le_bytes());
    for v in vec {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// 向量反序列化；格式不符返回 None（调用方视为未命中并删除）。
fn decode_vector(data: &[u8]) -> Option<(u32, Vec<f32>)> {
    if data.len() < 9 || &data[..4] != L2_MAGIC || data[4] != L2_VERSION {
        return None;
    }
    let dimensions = u32::from_le_bytes(data[5..9].try_into().ok()?);
    let rest = &data[9..];
    if !rest.len().is_multiple_of(4) {
        return None;
    }
    let vec: Vec<f32> = rest
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    if vec.len() != dimensions as usize {
        return None;
    }
    Some((dimensions, vec))
}

/// embedding 向量缓存：L1（LRU）+ L2（经单后台 worker 与有界队列调用 `PluginHandle::cache_*` 落盘）。
pub struct EmbeddingCache {
    /// 核心插件宿主句柄，提供 L2 缓存读写与清理能力。
    handle: Arc<PluginHandle>,
    /// L1 进程内热向量 LRU 缓存。
    l1: Mutex<LruCache<[u8; 32], Arc<Vec<f32>>>>,
    /// 懒启动的 L2 有界后台写入通道；单一 worker 顺序消费并节流触发容量清理。
    writer_tx: OnceLock<mpsc::Sender<CacheWriteItem>>,
    /// 仅测试用：记录后台 worker 实际触发 `cache_cleanup` 的次数。
    #[cfg(test)]
    cleanup_runs: Arc<AtomicUsize>,
    /// 仅测试用：记录后台 worker 已成功执行 `cache_put` 的次数。
    #[cfg(test)]
    persisted_runs: Arc<AtomicUsize>,
}

impl EmbeddingCache {
    /// 创建缓存实例；`handle` 提供底层缓存服务（经 core `PluginHandle` 的 `cache_*` 存取）。
    /// 参数：`handle` - 核心插件宿主句柄。
    /// 返回：构造完成的 `EmbeddingCache` 实例（后台落盘 worker 在首次写入时懒启动）。
    pub fn new(handle: Arc<PluginHandle>) -> Self {
        Self {
            handle,
            l1: Mutex::new(LruCache::new(
                std::num::NonZeroUsize::new(L1_CAPACITY).unwrap(),
            )),
            writer_tx: OnceLock::new(),
            #[cfg(test)]
            cleanup_runs: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            persisted_runs: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 获取或懒启动单一 L2 后台写入 worker 的有界通道发送端。
    /// 返回：容量为 `L2_WRITE_QUEUE_CAPACITY` 的 `mpsc::Sender<CacheWriteItem>` 引用。
    fn writer_sender(&self) -> &mpsc::Sender<CacheWriteItem> {
        self.writer_tx.get_or_init(|| {
            let (tx, mut rx) = mpsc::channel::<CacheWriteItem>(L2_WRITE_QUEUE_CAPACITY);
            let handle = self.handle.clone();
            #[cfg(test)]
            let cleanup_runs = self.cleanup_runs.clone();
            #[cfg(test)]
            let persisted_runs = self.persisted_runs.clone();
            runtime::spawn(async move {
                let mut writes_since_cleanup: usize = 0;
                while let Some(item) = rx.recv().await {
                    if let Err(e) = handle
                        .cache_put(CACHE_DOMAIN, &item.rel_key, &item.data)
                        .await
                    {
                        tracing::warn!("embedding 缓存落盘失败: {}", e);
                        continue;
                    }
                    #[cfg(test)]
                    persisted_runs.fetch_add(1, Ordering::Release);
                    writes_since_cleanup += 1;
                    if writes_since_cleanup >= L2_CLEANUP_INTERVAL {
                        writes_since_cleanup = 0;
                        #[cfg(test)]
                        cleanup_runs.fetch_add(1, Ordering::Release);
                        // 容量控制：每累计 L2_CLEANUP_INTERVAL 次成功落盘才触发一次 L2 淘汰，
                        // 避免每次写入全目录遍历造成磁盘与锁风暴。
                        if let Err(e) = handle.cache_cleanup(CACHE_DOMAIN, L2_MAX_ENTRIES).await {
                            tracing::debug!("embedding L2 容量清理失败: {}", e);
                        }
                    }
                }
            });
            tx
        })
    }

    /// 读缓存：L1 命中即返回；L2 命中进 L1；损坏时删除并视为未命中。
    pub async fn get(&self, key: &[u8; 32]) -> Option<Arc<Vec<f32>>> {
        if let Some(vec) = self.l1.lock().get(key) {
            return Some(vec.clone());
        }
        let rel = l2_rel_key(key);
        let data = self.handle.cache_get(CACHE_DOMAIN, &rel).await.ok()??;
        match decode_vector(&data) {
            Some((_dims, vec)) => {
                let arc = Arc::new(vec);
                self.l1.lock().put(*key, arc.clone());
                Some(arc)
            }
            None => {
                let _ = self.handle.cache_delete(CACHE_DOMAIN, &rel).await;
                None
            }
        }
    }

    /// 写缓存：进 L1 并经有界队列非阻塞投递到单一后台 worker 落盘（队列满或写盘失败仅记录日志）。
    /// 参数：`key` - 32 字节 SHA-256 缓存键；`dimensions` - 向量维度；`vec` - 原始浮点向量。
    /// 返回：无。
    pub async fn put(&self, key: &[u8; 32], dimensions: u32, vec: Vec<f32>) {
        let data = encode_vector(dimensions, &vec);
        self.l1.lock().put(*key, Arc::new(vec));
        let item = CacheWriteItem {
            rel_key: l2_rel_key(key),
            data,
        };
        if let Err(err) = self.writer_sender().try_send(item) {
            tracing::debug!(
                "embedding 缓存 L2 写入队列已满或已关闭，跳过本次落盘: {}",
                err
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::services::model::SemanticTask;

    /// 构造单条输入请求（task_type 恒空，单独用例覆盖）。
    fn single_request(
        model_id: &str,
        text: &str,
        dimensions: Option<u32>,
    ) -> ModelEmbeddingRequest {
        ModelEmbeddingRequest {
            model_id: model_id.to_string(),
            input: vec![text.to_string()],
            template_args: None,
            task_type: SemanticTask::RetrievalDocument,
            dimensions,
        }
    }

    #[test]
    fn compute_key_is_sensitive_to_all_segments() {
        let a = compute_key("openai", &single_request("openai/m", "text", Some(256)));
        assert_eq!(
            a,
            compute_key("openai", &single_request("openai/m", "text", Some(256)))
        );
        // 任意一段不同 → 键不同
        assert_ne!(
            a,
            compute_key("openai", &single_request("openai/m", "text2", Some(256)))
        );
        // 不同 provider 的相同 model_id 相互隔离
        assert_ne!(
            a,
            compute_key("ollama", &single_request("openai/m", "text", Some(256)))
        );
        assert_ne!(
            a,
            compute_key("openai", &single_request("openai/m2", "text", Some(256)))
        );
        assert_ne!(
            a,
            compute_key("openai", &single_request("openai/m", "text", None))
        );
        assert_ne!(
            a,
            compute_key("openai", &single_request("openai/m", "text", Some(512)))
        );
        // task_type 参与键
        let mut with_task = single_request("openai/m", "text", Some(256));
        with_task.task_type = SemanticTask::RetrievalQuery;
        assert_ne!(a, compute_key("openai", &with_task));
    }

    #[test]
    fn vector_encode_decode_roundtrip() {
        let vec = vec![0.1_f32, -0.2, 3.3, 4.4];
        let data = encode_vector(4, &vec);
        let (dims, decoded) = decode_vector(&data).unwrap();
        assert_eq!(dims, 4);
        assert_eq!(decoded, vec);
    }

    #[test]
    fn decode_rejects_corrupted_payload() {
        let vec = vec![0.1_f32];
        let mut data = encode_vector(1, &vec);
        data[0] = b'X'; // 破坏 magic
        assert!(decode_vector(&data).is_none());

        let mut data = encode_vector(2, &[0.1, 0.2]);
        data[5] = 99; // 破坏版本
        assert!(decode_vector(&data).is_none());

        // 仅含部分维度头时应视为损坏，不能触发切片 panic。
        assert!(decode_vector(b"ZLEB\x01\x00\x00\x00").is_none());
    }

    #[test]
    fn l2_rel_key_uses_two_level_sharding() {
        let key = compute_key("openai", &single_request("openai/m", "text", Some(256)));
        let rel = l2_rel_key(&key);
        assert_eq!(rel.len(), 2 + 1 + 64 + 4); // "ab/"+hex(64)+".bin"
        assert_eq!(rel.as_bytes()[2], b'/');
        assert!(rel.ends_with(".bin"));
    }

    /// 验证批量 `put` 经单后台 worker 顺利落盘且 `cache_cleanup` 严格按 `L2_CLEANUP_INTERVAL` 节流。
    #[tokio::test]
    async fn batch_put_persists_via_single_worker_and_throttles_cleanup() {
        use hare_plugin_api::mock::helpers::mock_plugin_handle;

        let cache = EmbeddingCache::new(mock_plugin_handle());
        let batch_size = L2_CLEANUP_INTERVAL + 44;
        for idx in 0..batch_size {
            let key = compute_key(
                "openai",
                &single_request("openai/m", &format!("doc-{idx}"), Some(4)),
            );
            cache.put(&key, 4, vec![idx as f32, 1.0, 2.0, 3.0]).await;
            assert!(cache.get(&key).await.is_some(), "写入后应立即可从 L1 命中");
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while cache.persisted_runs.load(Ordering::Acquire) < batch_size {
            assert!(
                tokio::time::Instant::now() < deadline,
                "后台落盘 worker 应在超时前完成全部 {} 条写入，当前={}",
                batch_size,
                cache.persisted_runs.load(Ordering::Acquire)
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        assert_eq!(
            cache.cleanup_runs.load(Ordering::Acquire),
            batch_size / L2_CLEANUP_INTERVAL,
            "300 次写入仅应触发 1 次节流后的 L2 cache_cleanup"
        );
    }
}
