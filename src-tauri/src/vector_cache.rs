//! 召回用的向量内存缓存。
//!
//! 每轮都从 SQLite 读 BLOB 再解码，是召回最贵的一步：7000 条热记忆就是 14 MB
//! 的读盘 + 解码 + 分配。向量本身是派生数据，只要没被重算过就不会变，所以按
//! `(model, generation)` 缓一份 `Arc<Vec<f32>>`，打分时只借用，不再复制。
//!
//! `generation` 是**写向量的人**递增的（见 [`bump`]）：`db::upsert_vector` 每成功
//! 写一次就加一，缓存下一次看到新代号就整体作废。不用时间戳当代号，是因为两次
//! 重算可能落在同一毫秒里——那种情况下时间戳不变，缓存会一直拿着旧向量。
//!
//! 缓存只在召回的读路径里用，绝不跨 embedding 模型复用：模型一换，向量空间就
//! 不一样了，缓存键里的 `model` 会把它隔开。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// 缓存最多留多少条。热集上限 7000 + fact，留一倍余量；超了只保留本次用到的，
/// 不让长时间运行的应用把几十万条旧向量攒在内存里。
const MAX_CACHED: usize = 16_000;

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 向量被写过一次。调用方在事务提交前后都可以调；缓存只会因此多作废一次。
pub fn bump() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

#[derive(Default)]
struct Cache {
    generation: u64,
    model: String,
    vectors: HashMap<String, Arc<Vec<f32>>>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// 取 `ids` 对应的向量。缓存里没有的才调 `load_missing` 去库里读——
/// 这个闭包在**不持缓存锁**的时候执行，避免读盘期间把别的召回线程堵住。
///
/// 返回的 `Arc` 可以直接在打分循环里借用；同一份向量在多次召回之间共享。
pub fn get_many(
    model: &str,
    ids: &[String],
    load_missing: impl FnOnce(&[String]) -> Vec<(String, Vec<f32>)>,
) -> HashMap<String, Arc<Vec<f32>>> {
    let gen_now = generation();
    let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();

    let missing: Vec<String> = {
        let Ok(mut c) = cache().lock() else {
            return HashMap::new();
        };
        if c.generation != gen_now || c.model != model {
            c.generation = gen_now;
            c.model = model.to_string();
            c.vectors.clear();
        }
        ids.iter()
            .filter(|id| !c.vectors.contains_key(*id))
            .cloned()
            .collect()
    };

    if !missing.is_empty() {
        let loaded = load_missing(&missing);
        // 这把锁一直拿到函数返回。**中途绝不能再 `cache().lock()`**：
        // std 的 Mutex 不可重入，第二次 lock 会把自己永远堵在这里，
        // 而且调用方往往正握着 DB 锁（`load_recall_input` 在 `with_db` 里）——
        // 一处自锁会把整个应用的数据库操作一起拖死。
        let Ok(mut c) = cache().lock() else {
            return HashMap::new();
        };
        // 读库期间有别的写把 generation 推走了：这批向量可能已经过期，别塞进去。
        // 但仍然可以返回给本次调用——它们刚从库里读出来，对本次打分是新鲜的。
        if c.generation == gen_now && c.model == model {
            for (id, v) in &loaded {
                c.vectors.insert(id.clone(), Arc::new(v.clone()));
            }
            if c.vectors.len() > MAX_CACHED {
                c.vectors.retain(|id, _| wanted.contains(id.as_str()));
            }
        }
        let mut out = HashMap::new();
        for (id, v) in loaded {
            out.insert(id, Arc::new(v));
        }
        // 缓存里已有的那些也一起返回（新读的覆盖同名项，值一样）。
        for id in ids {
            if let Some(v) = c.vectors.get(id) {
                out.entry(id.clone()).or_insert_with(|| v.clone());
            }
        }
        return out;
    }

    let Ok(c) = cache().lock() else {
        return HashMap::new();
    };
    let mut out = HashMap::with_capacity(ids.len());
    for id in ids {
        if let Some(v) = c.vectors.get(id) {
            out.insert(id.clone(), v.clone());
        }
    }
    out
}
