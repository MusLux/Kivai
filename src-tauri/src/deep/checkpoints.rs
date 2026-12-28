//! 内容寻址的检查点：每次**会改文件**的工具调用之前，把工作目录整份记一份。
//!
//! ## 为什么不是「每次调用记下它改了什么」
//!
//! 工具自己已经会备份被覆盖的那一个文件（见 `fs_common::backup`），但那只够回答
//! 「这个文件原来是什么」。用户在聊天里真正会问的是**另一个问题**：
//! 「它从哪儿开始把东西改乱了，能不能退回那之前」——那一下往往横跨好几个文件、
//! 好几个工具调用，中间还夹着删除和改名。只按单个文件备份的话，用户得自己一层层
//! 翻备份目录猜顺序。
//!
//! 所以这里记的是**工作目录在那个时刻的完整清单**：每个文件的内容按 SHA-256 存进
//! `blobs/`，清单落一份 JSON。内容寻址带来两个好处，都是必须的：
//!
//! - 同一份内容只存一次。连续几十次改动里，每次真正新增的通常只有几个文件；
//!   没变的文件只是清单里多一行，不会再抄一份。
//! - 清单可以按「上一份的 mtime + 大小」直接复用哈希，**不用每次把整个目录重新读一遍**。
//!
//! ## 不碰用户仓库的 git
//!
//! 这套东西是 Kivai 自己的账，放在 `%APPDATA%\com.kivai\app\checkpoints\<工作目录哈希>\`，
//! 和用户的 `.git` 没有关系：不建提交、不碰索引、不需要用户装 git。工作目录不是
//! git 仓库时它照样能用。
//!
//! ## 范围与上限
//!
//! 只记工作目录根之下（`Workspace::root`）的文件，不记额外根（MCP 源码目录）和
//! `mcp.json`——那两处工具也能写，但那是配置，不是用户的工程；回滚工程时把它们
//! 一起翻回去反而会让人意外。**`.git` / `node_modules` / `target` / `dist` 等目录
//! 整个跳过**：它们的体积远大于工程本身，而且不是人改的东西。
//!
//! 单个文件超过 [`limits::BACKUP_BYTES`]（8 MB）只记元数据、不存内容——工具本身
//! 也覆盖不了这么大的文件。这类文件如果后来变了，回滚会**拒绝执行**并点名它，
//! 而不是悄悄跳过：跳过的话用户以为退回去了，其实没有。
//!
//! 每个工作目录保留最近 [`KEEP`]（40）份检查点，更旧的清单和没人再引用的 blob
//! 一起清掉。
//!
//! ## 失败时是「尽力而为」
//!
//! 快照发生在确认之后、工具执行之前。写清单/存 blob 失败时**不拦这次工具调用**：
//! 工具自己的逐文件备份还在，而且因为数据目录不可写就把整个写文件功能停掉，代价
//! 比少一个回滚点大得多。调用方只把失败记一行日志（`agent::run_tool`）。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::tools::{human_size, limits};
use crate::workspace::{display, Workspace};

/// 每个工作目录保留多少份检查点。
pub const KEEP: usize = 40;

/// 清理没人再引用的 blob 的间隔。清单每次都裁，但 blob GC 要重读保留的清单，
/// 不适合每次快照都跑；没人引用的内容多放一会儿不危险，只是占盘。
const GC_INTERVAL_NS: i64 = 10 * 60 * 1_000_000_000;
const GC_MARKER: &str = ".last-gc";

/// 单个文件最多存多少内容（和工具层「旧文件备份上限」是同一个数）。
const MAX_FILE_BYTES: u64 = limits::BACKUP_BYTES;

/// 一次快照最多列多少个文件。超过的目录会**不再往下走**（不是截断清单：
/// 没列进去的文件在回滚时会被当成「检查点里没有的」，那样删除会很危险——
/// 所以超限时整次快照直接失败，见 [`snapshot`] 里的注释）。
const MAX_FILES: usize = 50_000;

/// 一次快照最多往 blob 里新写多少字节。只是不再抄新内容，已有的照常引用；
/// 超过之后新文件记成「没存内容」，回滚时会拒绝并点名。
const MAX_NEW_BYTES: u64 = 512 * 1024 * 1024;

use crate::deep::skip_dirs::skip_dir;

/// 一份检查点的清单文件。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    created_ns: i64,
    tool: String,
    call_id: String,
    /// 工作目录（给人看的路径，`/` 或 `\` 原样）。
    root: String,
    files: Vec<Entry>,
    /// 快照时有没有漏读的目录/文件。
    ///
    /// 漏读时这份清单**不能**当成完整清单回滚：磁盘上现在有、清单里没有的文件
    /// 会被算成「后来新增的」删掉。老清单没有这个字段，按完整处理（那时也确实
    /// 没有记录漏读情况；这是升级兼容，不是新逻辑）。
    #[serde(default = "default_true")]
    complete: bool,
    /// 漏读的位置，最多列 [`MAX_SKIPPED_DETAILS`] 条。回滚被拒时给用户看。
    #[serde(default)]
    skipped: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// 相对工作目录的路径，一律 `/` 分隔。
    path: String,
    size: u64,
    mtime_ns: i64,
    /// 内容哈希；`None` 表示这个文件只记了元数据（原因见 `skipped`）。
    hash: Option<String>,
    #[serde(default)]
    skipped: Option<String>,
}

impl Entry {
    fn same_metadata(&self, size: u64, mtime_ns: i64) -> bool {
        self.size == size && self.mtime_ns == mtime_ns
    }
}

/// 一份检查点的概况（给界面列表）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointInfo {
    pub id: String,
    pub created_ns: i64,
    pub tool: String,
    pub call_id: String,
    /// 清单里记了多少个文件（含只记了元数据的）。
    pub files: usize,
    /// 这些文件当前在清单里登记的大小总和。
    pub bytes: u64,
}

impl Manifest {
    fn info(&self, id: &str) -> CheckpointInfo {
        CheckpointInfo {
            id: id.to_string(),
            created_ns: self.created_ns,
            tool: self.tool.clone(),
            call_id: self.call_id.clone(),
            files: self.files.len(),
            bytes: self.files.iter().map(|f| f.size).sum(),
        }
    }
}

/// 回滚时对某一个文件的动作。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    /// `create` / `overwrite` / `delete`。
    pub kind: &'static str,
    /// 相对工作目录的路径（`/` 分隔）。
    pub path: String,
    /// 会写下去 / 拿掉的那个文件的大小。
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub checkpoint: CheckpointInfo,
    /// 按路径排好序；**只含真正会变的文件**。
    pub actions: Vec<Action>,
    /// 没法还原的文件（当时就没存内容、现在又变了）。非空时回滚会拒绝执行。
    pub conflicts: Vec<String>,
    pub total_bytes: u64,
}

/// 快照目录（`<checkpoints>/<工作目录哈希>`）。同一个工作目录永远落在同一个地方。
fn store_for(store_root: &Path, ws: &Workspace) -> PathBuf {
    let key = display(ws.root()).to_lowercase();
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    store_root.join(&hex[..16])
}

fn snaps_dir(store: &Path) -> PathBuf {
    store.join("snapshots")
}

fn blobs_dir(store: &Path) -> PathBuf {
    store.join("blobs")
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 工具调用 id 只用来给人认，文件名里不能有路径分隔符之类的东西。
fn safe_id(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(40)
        .collect();
    if out.is_empty() {
        out.push_str("call");
    }
    out
}

/// 相对路径：一律 `/` 分隔；`..`、盘符、根一律无法构造出来（它们是恶意清单的入口）。
fn rel_of(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().to_string()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn path_of(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return None;
    }
    let mut out = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

/// 一趟扫描的结果。
struct Walked {
    files: Vec<(PathBuf, fs::Metadata)>,
    /// 没读到的目录/条目。非空时这份清单不完整，回滚必须拒绝。
    skipped: Vec<String>,
}

/// 漏读细节最多记几条；再多就只写一句「还有更多」。
const MAX_SKIPPED_DETAILS: usize = 20;

fn note_skipped(skipped: &mut Vec<String>, detail: String) {
    if skipped.len() < MAX_SKIPPED_DETAILS {
        skipped.push(detail);
    } else if skipped.len() == MAX_SKIPPED_DETAILS {
        skipped.push("……（还有更多没读到的位置，没有全列）".into());
    }
}

/// 列出工作目录里的普通文件（不跟符号链接、跳过生成物目录）。
///
/// 超过 [`MAX_FILES`] 时返回 `Err`：清单不完整时**不能**当成一份检查点用，
/// 否则回滚会删掉「清单里没有」的文件。
///
/// 读不动的子目录/条目不再静默 `continue`：它们会被记进 [`Walked::skipped`]，
/// 这份清单随之标成不完整，回滚时整次拒绝（见 [`preview`]）。
fn walk(root: &Path) -> Result<Walked, String> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let dir_label = rel_of(root, &dir).unwrap_or_else(|| display(&dir));
        let entries = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                note_skipped(&mut skipped, format!("{dir_label}（目录读不了：{e}）"));
                continue;
            }
        };
        for item in entries {
            let item = match item {
                Ok(item) => item,
                Err(e) => {
                    note_skipped(
                        &mut skipped,
                        format!("{dir_label}（有目录项读不出来：{e}）"),
                    );
                    continue;
                }
            };
            let path = item.path();
            let label = rel_of(root, &path).unwrap_or_else(|| display(&path));
            let Ok(ft) = item.file_type() else {
                note_skipped(&mut skipped, format!("{label}（认不出是文件还是目录）"));
                continue;
            };
            if ft.is_symlink() {
                // 符号链接本来就不跟：回滚时也不会碰它。
                continue;
            }
            if ft.is_dir() {
                let name = item.file_name().to_string_lossy().to_string();
                if !skip_dir(&name) {
                    stack.push(path);
                }
            } else if ft.is_file() {
                let Ok(md) = item.metadata() else {
                    note_skipped(&mut skipped, format!("{label}（读不了文件信息）"));
                    continue;
                };
                out.push((path, md));
                if out.len() > MAX_FILES {
                    return Err(format!(
                        "工作目录里的文件超过 {} 个，这一份检查点记不下。",
                        MAX_FILES
                    ));
                }
            }
        }
    }
    Ok(Walked {
        files: out,
        skipped,
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".kivai-tmp-{}-{}",
        std::process::id(),
        now_ns()
    ));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

fn read_manifest(path: &Path) -> Option<Manifest> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 按文件名从新到旧，**只读文件名、不解析清单内容**。
/// 文件名以定宽的纳秒时间戳开头，所以字符串排序就是时间排序。
///
/// 以前这里顺手把每份清单都解析了：一份清单可能列几万个文件，而 `snapshot`
/// 每次都要先找「上一份」。大仓库里这等于每改一次文件就先反序列化几十份
/// 几十万条记录——真正的耗时点，不是走目录。
fn manifest_ids(store: &Path) -> Vec<String> {
    let dir = snaps_dir(store);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("json") {
                return None;
            }
            path.file_stem()?.to_str().map(str::to_string)
        })
        .collect();
    out.sort_by(|a, b| b.cmp(a));
    out
}

/// 全部清单（给界面列表用）。只在用户打开回滚列表时调用，不在每次快照的热路径上。
fn manifests(store: &Path) -> Vec<(String, Manifest)> {
    let dir = snaps_dir(store);
    manifest_ids(store)
        .into_iter()
        .filter_map(|id| {
            let manifest = read_manifest(&dir.join(format!("{id}.json")))?;
            Some((id, manifest))
        })
        .collect()
}

/// 上一份清单。只解析最新那一个文件，别把整摞都读一遍。
fn newest(store: &Path) -> Option<Manifest> {
    let id = manifest_ids(store).into_iter().next()?;
    read_manifest(&snaps_dir(store).join(format!("{id}.json")))
}

/// 在新清单里复用上一份的哈希：mtime + 大小都没变就不重读内容。
///
/// 直接搬走条目，不做逐条克隆：上一份清单本身马上就不用了。
fn cache_of(prev: Option<Manifest>) -> HashMap<String, Entry> {
    match prev {
        Some(m) => m
            .files
            .into_iter()
            .map(|e| (e.path.clone(), e))
            .collect(),
        None => HashMap::new(),
    }
}

/// 记一份检查点。`call_id` 是触发它的那次工具调用（回滚列表按它归到消息上）。
///
/// 失败时返回一句给人看的原因；调用方是**尽力而为**，不因此拦住工具。
pub fn snapshot(
    store_root: &Path,
    ws: &Workspace,
    call_id: &str,
    tool: &str,
) -> Result<CheckpointInfo, String> {
    let root = ws.root();
    let store = store_for(store_root, ws);
    let blobs = blobs_dir(&store);
    fs::create_dir_all(&blobs).map_err(|e| format!("建检查点目录失败：{e}"))?;

    let prev = newest(&store);
    let mut cache = cache_of(prev);
    let Walked {
        files,
        mut skipped,
    } = walk(root)?;

    let created_ns = now_ns();
    let mut entries = Vec::with_capacity(files.len());
    let mut new_bytes = 0u64;

    for (path, md) in files {
        let Some(rel) = rel_of(root, &path) else {
            note_skipped(&mut skipped, format!("{}（不在工作目录里）", display(&path)));
            continue;
        };
        let size = md.len();
        let mtime = mtime_ns(&md);

        if let Some(old) = cache.remove(&rel) {
            if old.same_metadata(size, mtime) {
                entries.push(Entry {
                    path: rel,
                    size,
                    mtime_ns: mtime,
                    hash: old.hash,
                    skipped: old.skipped,
                });
                continue;
            }
        }

        if size > MAX_FILE_BYTES {
            entries.push(Entry {
                path: rel,
                size,
                mtime_ns: mtime,
                hash: None,
                skipped: Some(format!("超过 {}", human_size(MAX_FILE_BYTES))),
            });
            continue;
        }

        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                entries.push(Entry {
                    path: rel,
                    size,
                    mtime_ns: mtime,
                    hash: None,
                    skipped: Some(format!("读不了：{e}")),
                });
                continue;
            }
        };
        let hash = hex(&Sha256::digest(&bytes));
        let blob = blobs.join(&hash);
        if !blob.exists() {
            if new_bytes.saturating_add(size) > MAX_NEW_BYTES {
                entries.push(Entry {
                    path: rel,
                    size,
                    mtime_ns: mtime,
                    hash: None,
                    skipped: Some("这一份检查点的容量用完了".into()),
                });
                continue;
            }
            write_atomic(&blob, &bytes)
                .map_err(|e| format!("写检查点内容失败：{e}"))?;
            new_bytes += size;
        }
        entries.push(Entry {
            path: rel,
            size,
            mtime_ns: mtime,
            hash: Some(hash),
            skipped: None,
        });
    }

    let manifest = Manifest {
        version: 1,
        created_ns,
        tool: tool.to_string(),
        call_id: call_id.to_string(),
        root: display(root),
        files: entries,
        complete: skipped.is_empty(),
        skipped,
    };
    let id = format!(
        "{:020}-{}-{}",
        created_ns.max(0),
        safe_id(call_id),
        &hex(&Sha256::digest(format!("{created_ns}:{call_id}").as_bytes()))[..6]
    );
    let text = serde_json::to_vec(&manifest).map_err(|e| format!("检查点清单写不成：{e}"))?;
    write_atomic(&snaps_dir(&store).join(format!("{id}.json")), &text)
        .map_err(|e| format!("写检查点清单失败：{e}"))?;

    prune(&store);
    Ok(manifest.info(&id))
}

/// 同一个工作目录下的全部检查点，从新到旧。
pub fn list(store_root: &Path, ws: &Workspace) -> Vec<CheckpointInfo> {
    let store = store_for(store_root, ws);
    manifests(&store)
        .into_iter()
        .map(|(id, m)| m.info(&id))
        .collect()
}

fn load(store_root: &Path, ws: &Workspace, id: &str) -> Result<Manifest, String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("检查点编号不对。".into());
    }
    let store = store_for(store_root, ws);
    read_manifest(&snaps_dir(&store).join(format!("{id}.json")))
        .ok_or_else(|| "找不到这一份检查点（可能已经过了保留期被清掉了）。".to_string())
}

/// 对比清单和现在的磁盘，算出回滚会做什么。**不写任何文件。**
pub fn preview(store_root: &Path, ws: &Workspace, id: &str) -> Result<Preview, String> {
    let manifest = load(store_root, ws, id)?;
    if !manifest.complete {
        let detail = if manifest.skipped.is_empty() {
            String::new()
        } else {
            format!("\n当时没读到的位置：\n{}", manifest.skipped.join("\n"))
        };
        return Err(format!(
            "这份检查点当时没把工作目录读全，回滚可能把没记到的文件当成新文件删掉，\
             所以没有执行。先让模型再改一次（会记一份新的检查点），或者手动处理。{detail}"
        ));
    }
    let root = ws.root();
    let known: HashSet<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    let mut actions = Vec::new();
    let mut conflicts = Vec::new();

    for entry in &manifest.files {
        let Some(path) = path_of(root, &entry.path) else {
            conflicts.push(format!("{}（路径不合法）", entry.path));
            continue;
        };
        let now = fs::metadata(&path).ok();
        let Some(md) = now else {
            if entry.hash.is_none() {
                conflicts.push(format!("{}（当时没存内容，现在也不见了）", entry.path));
            } else {
                actions.push(Action {
                    kind: "create",
                    path: entry.path.clone(),
                    size: entry.size,
                });
            }
            continue;
        };
        let size = md.len();
        let mtime = mtime_ns(&md);
        if entry.same_metadata(size, mtime) {
            continue;
        }
        let Some(want) = &entry.hash else {
            // 当时就没存内容（太大 / 读不了），现在元数据也变了：没法还原。
            conflicts.push(format!(
                "{}（{}，内容没有存，回滚不了）",
                entry.path,
                entry.skipped.as_deref().unwrap_or("没有内容")
            ));
            continue;
        };
        // 大小变了就一定不同；大小没变就再读一遍比对哈希（mtime 可能被工具改回）。
        let differs = if size > MAX_FILE_BYTES {
            true
        } else {
            match fs::read(&path) {
                Ok(bytes) => hex(&Sha256::digest(&bytes)) != *want,
                Err(e) => {
                    conflicts.push(format!("{}（读不了：{e}）", entry.path));
                    continue;
                }
            }
        };
        if differs {
            actions.push(Action {
                kind: "overwrite",
                path: entry.path.clone(),
                size: entry.size,
            });
        }
    }

    // 现在的目录读不全时，只影响「少删几个文件」——不会误删，所以这里不拒绝。
    let current = walk(root)?.files;
    for (path, md) in current {
        let Some(rel) = rel_of(root, &path) else {
            continue;
        };
        if !known.contains(rel.as_str()) {
            actions.push(Action {
                kind: "delete",
                path: rel,
                size: md.len(),
            });
        }
    }

    actions.sort_by(|a, b| a.path.cmp(&b.path));
    let total_bytes = actions
        .iter()
        .filter(|a| a.kind != "delete")
        .map(|a| a.size)
        .sum();
    Ok(Preview {
        checkpoint: manifest.info(id),
        actions,
        conflicts,
        total_bytes,
    })
}

/// 退回某一份检查点的状态。
///
/// 先**再做一份当前状态的快照**（`call_id` 记成 `restore-<id>`），这样「回滚本身」
/// 也能再退回去。那份快照失败就不动任何文件——不然用户会失去这次回滚之前的状态。
pub fn restore(store_root: &Path, ws: &Workspace, id: &str) -> Result<String, String> {
    let manifest = load(store_root, ws, id)?;
    let plan = preview(store_root, ws, id)?;
    if !plan.conflicts.is_empty() {
        return Err(format!(
            "这些文件没法还原，所以整次回滚都没有做：\n{}",
            plan.conflicts.join("\n")
        ));
    }
    if plan.actions.is_empty() {
        return Ok("工作目录已经和这份检查点一样了，没有改动。".into());
    }

    // 回滚之前先记下现在是什么样。
    snapshot(store_root, ws, &format!("restore-{id}"), "restore")
        .map_err(|e| format!("为了让你还能撤回这次回滚，先保存当前状态时失败：{e}"))?;

    let store = store_for(store_root, ws);
    let blobs = blobs_dir(&store);
    let root = ws.root();
    let mut writes = 0usize;
    let mut deletes = 0usize;

    // 先写、后删：中途失败时，至少不会出现「新文件还没写、旧文件已经没了」。
    for action in plan.actions.iter().filter(|a| a.kind != "delete") {
        let Some(path) = path_of(root, &action.path) else {
            return Err(format!("检查点里的路径不合法：{}", action.path));
        };
        let entry = manifest
            .files
            .iter()
            .find(|f| f.path == action.path)
            .ok_or_else(|| format!("检查点清单里没有 {}", action.path))?;
        let hash = entry
            .hash
            .as_ref()
            .ok_or_else(|| format!("{} 的内容没有存，回滚不了。", action.path))?;
        let bytes = fs::read(blobs.join(hash))
            .map_err(|e| format!("读检查点内容失败（{}）：{e}", action.path))?;
        // 目标可能在回滚途中被别人改成目录；`write_atomic` 会失败，整次停下。
        write_atomic(&path, &bytes)
            .map_err(|e| format!("写回 {} 失败：{e}", action.path))?;
        writes += 1;
    }
    for action in plan.actions.iter().filter(|a| a.kind == "delete") {
        let Some(path) = path_of(root, &action.path) else {
            return Err(format!("检查点里的路径不合法：{}", action.path));
        };
        fs::remove_file(&path).map_err(|e| format!("删除 {} 失败：{e}", action.path))?;
        deletes += 1;
    }

    Ok(format!(
        "已经退回到 {} 那次调用之前：写回 {writes} 个文件、删掉 {deletes} 个。\
         回滚之前的状态也记了一份，可以再退回来。",
        manifest.tool
    ))
}

/// 保留最近 [`KEEP`] 份；再删掉没人引用的 blob。
///
/// 清单每次裁（只看文件名，很便宜）；blob GC 最多 [`GC_INTERVAL_NS`] 跑一次——
/// 它要读保留的每一份清单，和「每改一次文件就清一遍」相比不值得。多留一会儿
/// 没人引用的内容不危险，只是占盘。
fn prune(store: &Path) {
    let ids = manifest_ids(store);
    let keep_n = ids.len().min(KEEP);
    let (keep_ids, drop_ids) = ids.split_at(keep_n);
    let dir = snaps_dir(store);
    for id in drop_ids {
        let _ = fs::remove_file(dir.join(format!("{id}.json")));
    }

    let marker = store.join(GC_MARKER);
    let now = now_ns();
    let last = fs::read_to_string(&marker)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if now.saturating_sub(last) < GC_INTERVAL_NS {
        return;
    }

    let mut used = HashSet::new();
    for id in keep_ids {
        if let Some(m) = read_manifest(&dir.join(format!("{id}.json"))) {
            for f in &m.files {
                if let Some(h) = &f.hash {
                    used.insert(h.clone());
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(blobs_dir(store)) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if !used.contains(&name) {
                let _ = fs::remove_file(item.path());
            }
        }
    }
    let _ = write_atomic(&marker, now.to_string().as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-cp-{tag}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        fn file(&self, rel: &str, text: &str) {
            let p = self.path(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }

        fn store(&self) -> PathBuf {
            self.0.join(".checkpoints")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ws_of(tmp: &TempDir) -> Workspace {
        Workspace::new(&tmp.path("work")).unwrap()
    }

    fn root_of(tmp: &TempDir) -> PathBuf {
        tmp.path("work")
    }

    fn snap(tmp: &TempDir, ws: &Workspace, id: &str) -> CheckpointInfo {
        snapshot(&tmp.store(), ws, id, "kivai_edit_file").unwrap()
    }

    #[test]
    fn snapshot_then_restore_brings_back_overwrites_and_deletes() {
        let tmp = TempDir::new("undo");
        tmp.file("work/a.txt", "旧 A\n");
        tmp.file("work/keep.txt", "不动\n");
        let ws = ws_of(&tmp);

        let cp = snap(&tmp, &ws, "call-1");
        assert_eq!(cp.files, 2);

        fs::write(root_of(&tmp).join("a.txt"), "新 A\n").unwrap();
        fs::write(root_of(&tmp).join("new.txt"), "后来加的\n").unwrap();

        let p = preview(&tmp.store(), &ws, &cp.id).unwrap();
        assert!(p.conflicts.is_empty(), "{:?}", p.conflicts);
        let kinds: Vec<(&str, &str)> = p
            .actions
            .iter()
            .map(|a| (a.kind, a.path.as_str()))
            .collect();
        assert_eq!(
            kinds,
            vec![("overwrite", "a.txt"), ("delete", "new.txt")]
        );

        restore(&tmp.store(), &ws, &cp.id).unwrap();
        assert_eq!(
            fs::read_to_string(root_of(&tmp).join("a.txt")).unwrap(),
            "旧 A\n"
        );
        assert!(!root_of(&tmp).join("new.txt").exists());
        assert_eq!(
            fs::read_to_string(root_of(&tmp).join("keep.txt")).unwrap(),
            "不动\n"
        );
    }

    #[test]
    fn restore_can_be_undone_by_its_own_safety_snapshot() {
        let tmp = TempDir::new("reundo");
        tmp.file("work/a.txt", "一\n");
        let ws = ws_of(&tmp);
        let cp = snap(&tmp, &ws, "call-1");

        fs::write(root_of(&tmp).join("a.txt"), "二\n").unwrap();
        restore(&tmp.store(), &ws, &cp.id).unwrap();
        assert_eq!(
            fs::read_to_string(root_of(&tmp).join("a.txt")).unwrap(),
            "一\n"
        );

        let list = list(&tmp.store(), &ws);
        let safety = list
            .iter()
            .find(|c| c.call_id == format!("restore-{}", cp.id))
            .expect("回滚本身也要留一份");
        restore(&tmp.store(), &ws, &safety.id).unwrap();
        assert_eq!(
            fs::read_to_string(root_of(&tmp).join("a.txt")).unwrap(),
            "二\n"
        );
    }

    #[test]
    fn unchanged_files_are_not_copied_again() {
        let tmp = TempDir::new("dedup");
        tmp.file("work/a.txt", "同一份\n");
        let ws = ws_of(&tmp);
        let a = snap(&tmp, &ws, "call-1");
        let b = snap(&tmp, &ws, "call-2");
        assert_ne!(a.id, b.id);
        let blobs = blobs_dir(&store_for(&tmp.store(), &ws));
        assert_eq!(fs::read_dir(blobs).unwrap().count(), 1);
    }

    #[test]
    fn skipped_too_large_files_block_restore_instead_of_being_ignored() {
        let tmp = TempDir::new("large");
        fs::create_dir_all(tmp.path("work")).unwrap();
        let ws = ws_of(&tmp);
        let big = root_of(&tmp).join("big.bin");
        fs::write(&big, vec![7u8; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let cp = snap(&tmp, &ws, "call-1");

        fs::write(&big, vec![8u8; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let p = preview(&tmp.store(), &ws, &cp.id).unwrap();
        assert!(!p.conflicts.is_empty());
        let e = restore(&tmp.store(), &ws, &cp.id).unwrap_err();
        assert!(e.contains("big.bin"), "{e}");
    }

    #[test]
    fn generated_directories_are_not_tracked() {
        let tmp = TempDir::new("skip");
        tmp.file("work/target/x.txt", "构建产物\n");
        tmp.file("work/node_modules/y.js", "依赖\n");
        tmp.file("work/bin/x.dll", "构建产物\n");
        tmp.file("work/obj/x.cs", "自动生成的代码\n");
        tmp.file("work/src/main.rs", "fn main() {}\n");
        let ws = ws_of(&tmp);
        let cp = snap(&tmp, &ws, "call-1");
        assert_eq!(cp.files, 1);
    }

    #[test]
    fn ids_are_checked_before_touching_disk() {
        let tmp = TempDir::new("id");
        tmp.file("work/a.txt", "x\n");
        let ws = ws_of(&tmp);
        assert!(load(&tmp.store(), &ws, "../x").is_err());
        assert!(load(&tmp.store(), &ws, "…").is_err());
    }

    #[test]
    fn an_incomplete_manifest_refuses_to_roll_back() {
        let tmp = TempDir::new("incomplete");
        tmp.file("work/a.txt", "a\n");
        let ws = ws_of(&tmp);
        let store = store_for(&tmp.store(), &ws);
        fs::create_dir_all(snaps_dir(&store)).unwrap();
        let manifest = Manifest {
            version: 1,
            created_ns: 1,
            tool: "kivai_edit_file".into(),
            call_id: "call-1".into(),
            root: display(ws.root()),
            files: Vec::new(),
            complete: false,
            skipped: vec!["locked（目录读不了：拒绝访问）".into()],
        };
        let id = "00000000000000000001-call-1-abcdef";
        write_atomic(
            &snaps_dir(&store).join(format!("{id}.json")),
            &serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let e = preview(&tmp.store(), &ws, id).unwrap_err();
        assert!(e.contains("没把工作目录读全"), "{e}");
        assert!(e.contains("locked"), "得点名没读到哪儿：{e}");
        assert!(restore(&tmp.store(), &ws, id).is_err(), "回滚也必须拒绝");
    }

    #[test]
    fn manifest_paths_cannot_escape_the_workspace() {
        let root = Path::new(r"E:\proj");
        assert!(path_of(root, "../x").is_none());
        assert!(path_of(root, "a/../../x").is_none());
        assert!(path_of(root, "a\\b").is_none());
        assert!(path_of(root, "C:/x").is_none());
        assert_eq!(path_of(root, "a/b").unwrap(), root.join("a").join("b"));
    }
}
