//! 每个会话「读过哪些文件」的状态。
//!
//! 两处用途：
//!
//! 1. **读取去重**：同一路径、同样的 `from_line`/`max_lines`，文件 mtime 也没变，
//!    再读一次就把结果换成一句「没变，见前文」，不再把整份正文重发一遍。判据是
//!    mtime 相等才认，编辑之后 mtime 变了自然失效；改文件成功的工具还会**显式**
//!    作废这一条（FAT 这类 mtime 精度粗的盘上，光靠 mtime 不够）。
//! 2. **压缩后的文件内容**：会话摘要把归档区折成结论之后，`turn::recent_files_section`
//!    用这里存的正文把最近读过的几个文件重新摆进 system（各自截一段）。
//!
//! ## 什么时候整份作废
//!
//! 去重的前提是「上次读到的正文还在上下文里」。压缩、时间触发清理都可能在模型
//! 背后把那段工具结果换成占位，所以这些时点会把所有条目标成 stale：正文还留着
//! （压缩后重新摆进 system 要用），但不能再拿它回答「没变，见前文」。重新摆进
//! system 的那几个文件会再标回可见。
//!
//! 状态**只活在内存里**，按会话存（`AppState::read_state`）。进程重启后重新读
//! 一次文件没有任何坏处，落库只会多一份要维护的陈旧数据。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// 一个会话最多记这么多文件。超了按最近使用淘汰。
const MAX_ENTRIES: usize = 64;
/// 每条最多存这么多个字符的正文。压缩后重新注入时还会再截一次，这里只是
/// 给内存一个上限（64 条 × 8k 中文字符 ≈ 1.5 MB，可接受）。
const CONTENT_MAX_CHARS: usize = 8_000;

/// 一条读过的记录，给「压缩后重新摆文件」用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRead {
    pub from_line: usize,
    pub max_lines: Option<usize>,
    /// 上次读时给模型看的那段正文（`<file>` 里面的部分；空文件是那句说明）。
    pub content: String,
}

struct Entry {
    mtime_ms: i64,
    from_line: usize,
    max_lines: Option<usize>,
    content: String,
    /// 这段正文现在还在上下文里吗。去重只在 `true` 时命中。
    visible: bool,
    /// 最近使用顺序，淘汰用。
    seq: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    seq: u64,
}

/// 一个会话的读取状态。形状和 `catalog::ActivationState` 一样：`Arc` 包着、
/// 放进 `AppState` 的按会话表里，工具层只拿引用。
#[derive(Default)]
pub struct ReadState {
    inner: Mutex<Inner>,
}

impl ReadState {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 记一次成功读到的正文。`key` 是 [`key`] 算出来的比对键。
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        key: &str,
        mtime_ms: i64,
        from_line: usize,
        max_lines: Option<usize>,
        content: &str,
    ) {
        let mut g = self.lock();
        g.seq += 1;
        let seq = g.seq;
        if !g.entries.contains_key(key) && g.entries.len() >= MAX_ENTRIES {
            if let Some(oldest) = g
                .entries
                .iter()
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone())
            {
                g.entries.remove(&oldest);
            }
        }
        g.entries.insert(
            key.to_string(),
            Entry {
                mtime_ms,
                from_line,
                max_lines,
                content: clip(content, CONTENT_MAX_CHARS),
                // 刚刚读到的正文就在这一轮的工具结果里。
                visible: true,
                seq,
            },
        );
    }

    /// 这次读和上次是否「完全一样」：同一路径、同参数、mtime 没变、正文还在上下文里。
    pub fn unchanged(
        &self,
        key: &str,
        mtime_ms: i64,
        from_line: usize,
        max_lines: Option<usize>,
    ) -> bool {
        self.lock().entries.get(key).is_some_and(|e| {
            e.visible && e.mtime_ms == mtime_ms && e.from_line == from_line && e.max_lines == max_lines
        })
    }

    /// 去重命中：正文还在上下文里，刷新「最近使用」，别让刚还在用的文件先被淘汰。
    pub fn refresh(&self, key: &str) {
        let mut g = self.lock();
        if g.entries.contains_key(key) {
            g.seq += 1;
            let seq = g.seq;
            if let Some(e) = g.entries.get_mut(key) {
                e.seq = seq;
            }
        }
    }

    /// 文件被我们自己的写工具改过了：这一条整个作废。
    pub fn invalidate(&self, key: &str) {
        self.lock().entries.remove(key);
    }

    /// 上下文里的工具结果被压缩或时间清理换掉了：正文先留着（压缩后要重新摆进
    /// system），但不能再拿它回答「没变，见前文」。
    pub fn mark_all_stale(&self) {
        for e in self.lock().entries.values_mut() {
            e.visible = false;
        }
    }

    /// 压缩后重新摆进 system 的文件：它的正文又回到上下文里了。
    pub fn mark_visible(&self, key: &str) {
        if let Some(e) = self.lock().entries.get_mut(key) {
            e.visible = true;
        }
    }

    /// 按展示路径找一条读过的正文。
    ///
    /// `shown` 是工具轨迹参数里那个路径（模型写的，可能是相对路径），而 `key`
    /// 是解析后的绝对路径，所以用**后缀匹配**。只在内存里比对，不碰文件系统——
    /// 拼请求时读盘会绕开工作目录闸门，能力判据必须只有工具层那一处。
    pub fn lookup(&self, shown: &str) -> Option<(String, StoredRead)> {
        let needle = normalize(shown);
        if needle.is_empty() {
            return None;
        }
        let g = self.lock();
        let mut best: Option<(&String, &Entry)> = None;
        for (k, e) in &g.entries {
            let hit = *k == needle || k.ends_with(&format!("/{needle}"));
            if hit && best.map_or(true, |(_, b)| e.seq > b.seq) {
                best = Some((k, e));
            }
        }
        best.map(|(k, e)| {
            (
                k.clone(),
                StoredRead {
                    from_line: e.from_line,
                    max_lines: e.max_lines,
                    content: e.content.clone(),
                },
            )
        })
    }
}

/// 路径的比对键：统一成斜杠、去掉开头的 `./`、折小写（Windows 不区分大小写）。
pub fn normalize(s: &str) -> String {
    let mut out = s.trim().replace('\\', "/").to_lowercase();
    while let Some(rest) = out.strip_prefix("./") {
        out = rest.to_string();
    }
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    out.trim_end_matches('/').to_string()
}

/// 解析后的路径（[`crate::workspace::display`] 的形状）的比对键。
pub fn key(path: &Path) -> String {
    normalize(&crate::workspace::display(path))
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_needs_the_same_key_params_and_mtime() {
        let s = ReadState::new();
        s.record("e:/proj/a.txt", 100, 1, None, "正文");
        assert!(s.unchanged("e:/proj/a.txt", 100, 1, None));
        assert!(!s.unchanged("e:/proj/a.txt", 101, 1, None), "mtime 变了");
        assert!(!s.unchanged("e:/proj/a.txt", 100, 2, None), "起始行变了");
        assert!(!s.unchanged("e:/proj/a.txt", 100, 1, Some(10)), "行数变了");
        assert!(!s.unchanged("e:/proj/b.txt", 100, 1, None), "别的文件");
    }

    #[test]
    fn invalidate_drops_the_entry() {
        let s = ReadState::new();
        s.record("a", 1, 1, None, "x");
        s.invalidate("a");
        assert!(!s.unchanged("a", 1, 1, None));
        assert!(s.lookup("a").is_none());
    }

    #[test]
    fn stale_entries_still_lookup_but_do_not_dedup() {
        let s = ReadState::new();
        s.record("e:/p/a.txt", 5, 1, None, "正文");
        s.mark_all_stale();
        assert!(!s.unchanged("e:/p/a.txt", 5, 1, None), "被压缩掉了不该去重");
        let (_, stored) = s.lookup("a.txt").unwrap();
        assert_eq!(stored.content, "正文", "正文要留着给压缩后重新摆");

        s.mark_visible("e:/p/a.txt");
        assert!(s.unchanged("e:/p/a.txt", 5, 1, None));
    }

    #[test]
    fn lookup_matches_relative_paths_by_suffix() {
        let s = ReadState::new();
        s.record("e:/proj/src/main.rs", 7, 1, Some(300), "fn main() {}");
        let (key, stored) = s.lookup("src/main.rs").unwrap();
        assert_eq!(key, "e:/proj/src/main.rs");
        assert_eq!(stored.from_line, 1);
        assert_eq!(stored.max_lines, Some(300));
        assert_eq!(stored.content, "fn main() {}");

        // 反斜杠、大小写、开头的 ./ 都不影响。
        assert!(s.lookup(".\\SRC\\Main.RS").is_some());
        // 不同的文件不匹配。
        assert!(s.lookup("other/main.rs").is_none());
    }

    #[test]
    fn eviction_keeps_the_table_bounded() {
        let s = ReadState::new();
        for i in 0..MAX_ENTRIES + 5 {
            s.record(&format!("f{i}"), 1, 1, None, "x");
        }
        assert_eq!(s.lock().entries.len(), MAX_ENTRIES);
        // 最早的几条被淘汰了。
        assert!(!s.unchanged("f0", 1, 1, None));
        assert!(s.unchanged(&format!("f{}", MAX_ENTRIES + 4), 1, 1, None));
    }

    #[test]
    fn stored_content_is_capped() {
        let s = ReadState::new();
        let long = "字".repeat(CONTENT_MAX_CHARS + 100);
        s.record("a", 1, 1, None, &long);
        let (_, stored) = s.lookup("a").unwrap();
        assert_eq!(stored.content.chars().count(), CONTENT_MAX_CHARS);
    }
}
