use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};

/// 最多允许缓存的未消费等待条目上限，防止长期未被取走的深链接等条目无限堆积。
const MAX_WAITING_ENTRIES: usize = 256;

/// 内部数据与 FIFO 插入顺序容器（仅限本文件内 `AsyncWaitingHashMap` 使用）。
#[derive(Debug)]
struct WaitingData<K, V> {
    /// 键值映射表。
    entries: HashMap<K, V>,
    /// 插入顺序队列，达到 `MAX_WAITING_ENTRIES` 上限时淘汰最早插入的键。
    order: VecDeque<K>,
}

/// 一个支持异步等待的 HashMap（用于深链接回调等生产者/消费者异步交接）。
///
/// 全程严格遵循 `data -> notifiers` 加锁顺序，避免并发 `insert` 与 `get_or_wait` 死锁。
#[derive(Debug)]
pub struct AsyncWaitingHashMap<K, V> {
    /// 受异步互斥锁保护的键值表及 FIFO 淘汰队列。
    data: Arc<Mutex<WaitingData<K, V>>>,
    /// 按键索引的通知器表；无其他等待者持有 `Arc<Notify>` 时自动回收条目。
    notifiers: Arc<Mutex<HashMap<K, Arc<Notify>>>>,
}

impl<K, V> AsyncWaitingHashMap<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// 创建一个新的 AsyncWaitingHashMap。
    pub fn new() -> Self {
        AsyncWaitingHashMap {
            data: Arc::new(Mutex::new(WaitingData {
                entries: HashMap::new(),
                order: VecDeque::new(),
            })),
            notifiers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 异步插入键值对并唤醒所有等待该键的任务；达到容量上限时淘汰最早插入的未消费条目。
    /// 参数：`key` - 待插入键；`value` - 关联值。
    /// 返回：若键已存在则返回旧值，否则返回 `None`。
    pub async fn insert(&self, key: K, value: V) -> Option<V> {
        let mut data = self.data.lock().await;
        let is_new = !data.entries.contains_key(&key);
        if is_new {
            while data.entries.len() >= MAX_WAITING_ENTRIES {
                let Some(oldest) = data.order.pop_front() else {
                    break;
                };
                data.entries.remove(&oldest);
            }
            data.order.push_back(key.clone());
        }
        let result = data.entries.insert(key.clone(), value);

        // 在仍持有 data 锁时通知等待者（遵守 data -> notifiers 锁序），
        // 若表中仅余本映射自身持有强引用则顺带清理已取消等待者留下的孤立通知器。
        let mut notifiers = self.notifiers.lock().await;
        if let Entry::Occupied(entry) = notifiers.entry(key) {
            if Arc::strong_count(entry.get()) == 1 {
                entry.remove();
            } else {
                entry.get().notify_waiters();
            }
        }

        result
    }

    /// 异步获取键对应的值；若当前不存在则挂起等待直至其他任务插入该键。
    ///
    /// 在持有 `data` 锁期间创建并调用 `notified.as_mut().enable()`，消除检查空值与挂起等待之间的唤醒丢失窗口；
    /// 命中返回时在无其他等待者持有句柄的前提下回收 `notifiers` 条目防止泄漏。
    /// 参数：`key` - 待获取或等待的键。
    /// 返回：键对应的值克隆。
    pub async fn get_or_wait(&self, key: K) -> V {
        loop {
            // 第一步：按 data -> notifiers 锁序查表；命中直接清理孤立通知器并返回，否则取出/创建通知器。
            let notifier = {
                let data = self.data.lock().await;
                if let Some(value) = data.entries.get(&key) {
                    let value = value.clone();
                    let mut notifiers = self.notifiers.lock().await;
                    if let Entry::Occupied(entry) = notifiers.entry(key.clone())
                        && Arc::strong_count(entry.get()) == 1
                    {
                        entry.remove();
                    }
                    return value;
                }
                let mut notifiers = self.notifiers.lock().await;
                match notifiers.entry(key.clone()) {
                    Entry::Occupied(entry) => entry.get().clone(),
                    Entry::Vacant(entry) => {
                        let notify = Arc::new(Notify::new());
                        entry.insert(notify.clone());
                        notify
                    }
                }
            };

            // 第二步：持 data 锁完成 `notified.as_mut().enable()` 与二次查表，确保释放 data 锁前已完成等待注册。
            let early_hit = {
                let notified = notifier.notified();
                tokio::pin!(notified);
                let hit = {
                    let data = self.data.lock().await;
                    if let Some(value) = data.entries.get(&key) {
                        Some(value.clone())
                    } else {
                        let mut notifiers = self.notifiers.lock().await;
                        let aligned = match notifiers.entry(key.clone()) {
                            Entry::Occupied(entry) => Arc::ptr_eq(entry.get(), &notifier),
                            Entry::Vacant(entry) => {
                                entry.insert(notifier.clone());
                                true
                            }
                        };
                        if !aligned {
                            // 通知器在两步间隙被替换为新实例：释放锁并立即重试对齐。
                            drop(notifiers);
                            drop(data);
                            continue;
                        }
                        notified.as_mut().enable();
                        None
                    }
                };

                if let Some(value) = hit {
                    Some(value)
                } else {
                    notified.await;
                    None
                }
            };

            drop(notifier);

            if let Some(value) = early_hit {
                let data = self.data.lock().await;
                let mut notifiers = self.notifiers.lock().await;
                if let Entry::Occupied(entry) = notifiers.entry(key.clone())
                    && Arc::strong_count(entry.get()) == 1
                {
                    entry.remove();
                }
                drop(notifiers);
                drop(data);
                return value;
            }
        }
    }

    /// 异步尝试获取值，但不等待（返回 Option）。
    pub async fn get(&self, key: &K) -> Option<V> {
        let data = self.data.lock().await;
        data.entries.get(key).cloned()
    }

    /// 异步删除键值对。
    pub async fn remove(&self, key: &K) -> Option<V> {
        let mut data = self.data.lock().await;
        let removed = data.entries.remove(key);
        if removed.is_some() {
            data.order.retain(|existing| existing != key);
        }
        removed
    }

    /// 异步检查键是否存在。
    pub async fn contains_key(&self, key: &K) -> bool {
        let data = self.data.lock().await;
        data.entries.contains_key(key)
    }

    /// 异步获取当前 HashMap 中的键值对数量。
    pub async fn len(&self) -> usize {
        let data = self.data.lock().await;
        data.entries.len()
    }

    /// 异步检查 HashMap 是否为空。
    pub async fn is_empty(&self) -> bool {
        let data = self.data.lock().await;
        data.entries.is_empty()
    }

    /// 异步清空 HashMap（保留仍被活跃等待者持有的通知器，清理孤立通知器）。
    pub async fn clear(&self) {
        let mut data = self.data.lock().await;
        data.entries.clear();
        data.order.clear();
        let mut notifiers = self.notifiers.lock().await;
        notifiers.retain(|_, notifier| Arc::strong_count(notifier) > 1);
    }
}

impl<K, V> Default for AsyncWaitingHashMap<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;
    use std::time::Duration;

    /// 回归测试 [H-14]：高频并发 `insert` 与 `get_or_wait` 绝不丢唤醒且退出后不泄漏 `notifiers`。
    #[tokio::test]
    async fn concurrent_insert_and_get_or_wait_never_loses_wakeup_or_leaks_notifiers() {
        let map = Arc::new(AsyncWaitingHashMap::<String, usize>::new());

        for iter in 0..300usize {
            let key = format!("deeplink-{iter}");
            let waiter_map_a = Arc::clone(&map);
            let waiter_map_b = Arc::clone(&map);
            let inserter_map = Arc::clone(&map);
            let key_a = key.clone();
            let key_b = key.clone();
            let key_insert = key.clone();

            let waiter_a = runtime::spawn(async move { waiter_map_a.get_or_wait(key_a).await });
            let waiter_b = runtime::spawn(async move { waiter_map_b.get_or_wait(key_b).await });
            let inserter = runtime::spawn(async move {
                inserter_map.insert(key_insert, iter).await;
            });

            let (res_a, res_b, res_insert) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(waiter_a, waiter_b, inserter)
            })
            .await
            .expect("并发 get_or_wait 不得出现唤醒丢失或死锁");

            assert_eq!(res_a.unwrap(), iter);
            assert_eq!(res_b.unwrap(), iter);
            res_insert.unwrap();
            map.remove(&key).await;
        }

        assert!(
            map.notifiers.lock().await.is_empty(),
            "全部等待结束后 notifiers 表不得残留条目"
        );
    }

    /// 回归测试 [H-14]：`insert` 受 `MAX_WAITING_ENTRIES` 上限约束并按 FIFO 淘汰最早未消费条目。
    #[tokio::test]
    async fn insert_bounds_unconsumed_entries_with_fifo_eviction() {
        let map = AsyncWaitingHashMap::<usize, usize>::new();
        for idx in 0..(MAX_WAITING_ENTRIES + 50) {
            map.insert(idx, idx * 10).await;
        }

        assert_eq!(map.len().await, MAX_WAITING_ENTRIES);
        assert!(!map.contains_key(&0).await, "最早条目 0 应已被淘汰");
        assert!(!map.contains_key(&49).await, "早期条目 49 应已被淘汰");
        assert_eq!(map.get(&50).await, Some(500));
        assert_eq!(
            map.get(&(MAX_WAITING_ENTRIES + 49)).await,
            Some((MAX_WAITING_ENTRIES + 49) * 10)
        );
    }
}
