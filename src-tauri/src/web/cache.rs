//! 一轮之内、以及相邻几轮之间的抓取缓存。
//!
//! 目的只有一个：**别为同一个网址重复抓**。搜索页和网页正文都按 URL 存，
//! 提炼结果按「网址 + 问题」存。15 分钟足够覆盖一次对话里的连续追问，
//! 又不至于让用户看到一天前的价格。
//!
//! 容量有两道上限：条数和字节。条数挡住「小条目很多」，字节挡住「条目很少但
//! 每一页都接近正文上限」——抓一页最多 30,000 字符，中文 UTF-8 约 90KB，
//! 光靠 200 条能封到 20MB 左右，加一道 24MB 的字节上限把最坏情况也钉死。
//!
//! 过期条目仍然只在读写时清理：`get` 命中过期值会删掉它，`put` 时顺手把整张
//! 表扫一遍。不引后台线程，因为这个规模下 O(200) 的扫描可以忽略。

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const TTL: Duration = Duration::from_secs(15 * 60);
const CAPACITY: usize = 200;
/// 键 + 值的 UTF-8 字节总量上限。按 `String::len()` 算，不追求精确分配器开销。
const MAX_BYTES: usize = 24 * 1024 * 1024;

struct Entry<V> {
    value: V,
    at: Instant,
}

pub struct WebCache {
    entries: HashMap<String, Entry<String>>,
    order: Vec<String>,
    capacity: usize,
    max_bytes: usize,
    /// 当前所有条目 `key.len() + value.len()` 的和。
    bytes: usize,
}

impl Default for WebCache {
    fn default() -> Self {
        Self::with_limits(CAPACITY, MAX_BYTES)
    }
}

impl WebCache {
    #[cfg(test)]
    pub fn new(capacity: usize) -> Self {
        Self::with_limits(capacity, MAX_BYTES)
    }

    pub fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: Vec::new(),
            capacity: capacity.max(1),
            max_bytes: max_bytes.max(1),
            bytes: 0,
        }
    }

    pub fn get(&mut self, key: &str) -> Option<String> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|e| e.at.elapsed() > TTL);
        if expired {
            if let Some(e) = self.entries.remove(key) {
                self.bytes = self.bytes.saturating_sub(key.len() + e.value.len());
            }
            self.order.retain(|k| k != key);
            return None;
        }
        self.entries.get(key).map(|e| e.value.clone())
    }

    pub fn put(&mut self, key: String, value: String) {
        self.sweep_expired();
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(key.len() + old.value.len());
            self.order.retain(|k| k != &key);
        }
        self.bytes += key.len() + value.len();
        self.entries.insert(
            key.clone(),
            Entry {
                value,
                at: Instant::now(),
            },
        );
        self.order.push(key);
        // 至少留一条：单条就超过字节上限时也让它活到下次写入，
        // 否则刚放进来的值会立刻被自己挤掉，缓存等于永远不命中。
        while self.order.len() > 1
            && (self.order.len() > self.capacity || self.bytes > self.max_bytes)
        {
            let oldest = self.order.remove(0);
            if let Some(e) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(oldest.len() + e.value.len());
            }
        }
    }

    /// 删掉所有已经过期的条目。`put` 时调用，避免「过期但不读」的值一直占着字节。
    fn sweep_expired(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .order
            .iter()
            .filter(|k| {
                self.entries
                    .get(*k)
                    .is_some_and(|e| now.duration_since(e.at) > TTL)
            })
            .cloned()
            .collect();
        for key in expired {
            if let Some(e) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(key.len() + e.value.len());
            }
        }
        self.order.retain(|k| self.entries.contains_key(k));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_reads() {
        let mut c = WebCache::new(2);
        c.put("a".into(), "1".into());
        assert_eq!(c.get("a").as_deref(), Some("1"));
        assert_eq!(c.get("b"), None);
    }

    #[test]
    fn evicts_the_oldest() {
        let mut c = WebCache::new(2);
        c.put("a".into(), "1".into());
        c.put("b".into(), "2".into());
        c.put("c".into(), "3".into());
        assert_eq!(c.get("a"), None);
        assert_eq!(c.get("b").as_deref(), Some("2"));
        assert_eq!(c.get("c").as_deref(), Some("3"));
    }

    #[test]
    fn byte_limit_evicts_the_oldest() {
        // 每条键 1 字节 + 值 4 字节 = 5；两条就超过 6。
        let mut c = WebCache::with_limits(10, 6);
        c.put("a".into(), "1111".into());
        c.put("b".into(), "2222".into());
        assert_eq!(c.get("a"), None, "超字节上限时先挤掉最老的");
        assert_eq!(c.get("b").as_deref(), Some("2222"));
        assert_eq!(c.bytes, 5);
    }

    #[test]
    fn a_single_oversized_entry_is_kept() {
        let mut c = WebCache::with_limits(10, 4);
        c.put("a".into(), "1111".into());
        assert_eq!(
            c.get("a").as_deref(),
            Some("1111"),
            "单条就超上限时也得留着，否则缓存永远不命中"
        );
    }

    #[test]
    fn expired_entries_are_swept_on_put() {
        let mut c = WebCache::with_limits(10, 1000);
        c.put("a".into(), "1".into());
        // 直接把时间往回拨，模拟 15 分钟已经过去。
        if let Some(e) = c.entries.get_mut("a") {
            e.at = Instant::now() - TTL - Duration::from_secs(1);
        }
        c.put("b".into(), "2".into());
        assert_eq!(c.get("a"), None);
        assert_eq!(c.get("b").as_deref(), Some("2"));
        assert_eq!(c.bytes, 2, "过期条目占的字节要一起扣掉");
    }
}
