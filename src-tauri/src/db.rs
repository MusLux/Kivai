//! SQLite 存储层。
//!
//! 用 `rusqlite` 而不是官方 `tauri-plugin-sql` 的原因：会话、消息、记忆、API Key
//! 全部只在 Rust 侧读写，**不经过 webview**。前端拿不到明文密钥，也没有任意 SQL 的
//! 能力。代价是每条查询都得自己写，但这点量还划得来。

use crate::domain::{
    Dream, EmbeddingEndpoint, Endpoint, EndpointKind, EndpointSettings, GenStats, ImageMeta, Memory,
    MemoryDigest, MemoryKind, MemoryMark, MemoryStatus, Message, Protocol, ProviderModel,
    CompactionBoundary, RelationTarget, Session, SessionSummary, ThinkingLevel, Tier, ToolTrace, TurnMeta,
};
use crate::error::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

/// 老库第一次升级到「向量记忆」的时间点。做梦用它区分「升级前的老 pending」
/// 和「升级后新增的 pending」：前者只有用户点「开始回填」才处理。
pub const MEMORY_UPGRADE_KEY: &str = "memory_upgrade_at";

/// 日常记忆入口过滤（2026-11-19）上线的时间点。
///
/// 从这一刻起，只有新入口抽出来的「经历」才算正常做梦的素材；比它老的、还没
/// 被处理过的普通日常**不再计入触发、也不被 ETL 顺手带走**（用户选的 C 档：
/// 旧数据不自动删，要么手动清、要么点「开始回填」）。
///
/// 和 [`MEMORY_UPGRADE_KEY`] 是两件事：那个管「向量记忆升级」，这个管「入口
/// 过滤上线」。做梦取两者里更晚的那个。
pub const DAILY_ADMISSION_SINCE_KEY: &str = "daily_admission_since_at";

/// 增量游标初始化只做一次。新库没有这个键，但也没有历史消息，循环一遍是空跑。
const ORGANIZE_CURSOR_INIT_KEY: &str = "organize_cursor_init_at";

/// 记忆面板锚点从「最后一条消息」改成「最近一条用户消息」那次翻账的时间点。
/// 有它 = 已经按新判据重算过，不再覆盖。
const MEMORY_ANCHOR_USER_KEY: &str = "memory_anchor_user_at";

/// `add` 从「带标记的承运行」改成「普通 `kind = fact` 日常行」那次迁移的标记。
const ADD_FACT_DAILY_KEY: &str = "add_fact_daily_at";

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS endpoints (
    id          TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    label       TEXT NOT NULL,
    base_url    TEXT NOT NULL,
    protocol    TEXT NOT NULL,
    api_key_enc BLOB,
    created_at  INTEGER NOT NULL,
    -- 0 = 没填（按 64000 估算）；否则是用户声明的模型上下文长度。
    -- 它决定历史裁剪 / 工具结果的预算，Ollama 原生接入点还会作为 num_ctx 发过去。
    context_length INTEGER NOT NULL DEFAULT 0,
    -- 协议专属设置（JSON）：协议覆盖、Anthropic max_tokens。
    -- 迁移来的老接入点用它做模型目录查不到时的兜底。
    settings_json TEXT NOT NULL DEFAULT '{}',
    -- 这个服务商的模型目录（JSON 数组，`ProviderModel`）。
    -- 唯一事实来源是数据目录下的 `models.yml`，这里是它同步过来的镜像。
    models_json TEXT NOT NULL DEFAULT '[]',
    -- 这一行还在不在 `models.yml` 里。0 = 用户手删了配置，但 Key 还留着：
    -- 列表里不显示，也不参与模型选择；重新加同一个服务商时还能复用。
    in_config INTEGER NOT NULL DEFAULT 1
);

-- 项目：深度AI 里「一个目录 + 一组会话」的容器。
-- `archived_at` 非空 = 已归档：项目和它的会话都从正常列表里消失，只能在项目栏
-- （视图选「显示归档项目」）里恢复；归档不复制任何数据，只是打一个状态。
-- 联网服务商的凭据。内置服务商（Bing 搜索、本机直连抓取）不需要行：
-- 没行就是「用代码里的默认配置」。Key 和接入点一样只存密文。
--
-- `credential_endpoint_id` 非空 = 这个服务商的 Key 直接引用某个 AI 接入点
-- （只有同厂商才允许，例如 DeepSeek 的对话和 Search/Fetch 共用一个 Key）。
-- 引用而不是复制：用户改了接入点的 Key，联网这边跟着变，不会留一把旧钥匙。
CREATE TABLE IF NOT EXISTS web_providers (
    id                     TEXT PRIMARY KEY,
    base_url               TEXT NOT NULL,
    api_key_enc            BLOB,
    credential_endpoint_id TEXT,
    -- 自定义服务商的请求/响应声明（JSON）。内置和带适配器的服务商为 NULL。
    config_json            TEXT,
    updated_at             INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS projects (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    path        TEXT NOT NULL,
    archived_at INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projects_archived ON projects(archived_at, created_at);

-- 子 Agent 定义：只是配置，不是运行记录；**不归属任何单个项目**。
--
-- 它应用到哪些项目由 `subagent_projects` 决定（多对多）。删项目只删关联，
-- 定义还在；删定义只删关联，项目不动。名称全局唯一：主模型按名字派活，
-- 同一个项目里出现两个同名定义会让派活有歧义。
--
-- 注意：`UNIQUE(name)` 必须写在建表语句里，不能在 SCHEMA 里另起一条
-- `CREATE UNIQUE INDEX`。老库执行 SCHEMA 时还没跑迁移，跨项目重名会让启动
-- 直接失败；而 `CREATE TABLE IF NOT EXISTS` 对老库整句跳过，是安全的。
CREATE TABLE IF NOT EXISTS subagents (
    id                TEXT PRIMARY KEY,
    name              TEXT NOT NULL UNIQUE,
    purpose           TEXT NOT NULL,
    endpoint_id       TEXT,
    model             TEXT,
    tools_json        TEXT NOT NULL,
    -- read_only | default | full。运行时取 min(当前轮, 这里)。
    mode_ceiling      TEXT NOT NULL,
    background_ok     INTEGER NOT NULL DEFAULT 0,
    -- 子代理读不读 KIVAI.md / AGENTS.md；深度记忆永远不注入。
    read_project_docs INTEGER NOT NULL DEFAULT 1,
    enabled           INTEGER NOT NULL DEFAULT 1,
    -- 1 = 随包内置的默认定义：只读、不可删，由 `supervisor::builtin` 播种与刷新。
    built_in          INTEGER NOT NULL DEFAULT 0,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subagents_created ON subagents(created_at);

-- 子 Agent ↔ 项目（多对多）。只记「应用到哪个项目」，不碰磁盘。
-- 不加外键：迁移要能保留老数据里已经悬空的项目 id，清理统一走显式删除
-- （`defs::delete` / `db::delete_project_data`），和 extension_module_members 同一条路。
CREATE TABLE IF NOT EXISTS subagent_projects (
    subagent_id TEXT NOT NULL,
    project_id  TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (subagent_id, project_id)
);
CREATE INDEX IF NOT EXISTS idx_subagent_projects_project
    ON subagent_projects(project_id, created_at);

CREATE TABLE IF NOT EXISTS sessions (
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    -- NULL = 未分组会话（用设置里的全局工作目录）
    project_id  TEXT,
    endpoint_id TEXT,
    model       TEXT,
    -- 'chat' = 用户看得见的会话；'subagent' = 子 Agent 的一次运行记录。
    -- 子 Agent 会话挂在项目下（工作目录就是项目目录），但**不进用户的会话列表**：
    -- 它是主对话派活时留下的账，不是他自己开的对话。
    kind        TEXT NOT NULL DEFAULT 'chat',
    -- 子 Agent 会话由哪条用户会话派出来。普通会话是 NULL。
    parent_session_id TEXT,
    -- 用户置顶：列表里浮到最上面（项目内同样）。只影响排序。
    pinned      INTEGER NOT NULL DEFAULT 0,
    -- 会话的思考档位：'auto'（默认，不干涉）/ 'off'（明确关闭）。
    thinking_level TEXT NOT NULL DEFAULT 'auto',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
-- 这个索引**不能**放在这里：老库的 `sessions` 表没有 `project_id` 列，而
-- `CREATE TABLE IF NOT EXISTS` 会整个跳过它，紧接着的 `CREATE INDEX` 就会在
-- 老库上报「no such column」。它跟着 `migrate()` 里那次 ALTER 一起建。

-- 会话的执行计划：一个会话最多一条（用户 2026-11-18 定，第一期不做历史）。
--
-- `workspace_id` 是保存那一刻的**工作区快照**（`dir:<目录>`）。现在同一目录
-- 仍然串行；以后做 worktree 时，同一项目下的会话会各自落在子工作区里，
-- 计划必须能说清自己当时是在哪个工作区里拆的，不能靠项目 id 推。
--
-- `document_json` 是整份计划（目标/需求/步骤/已定/假设），校验在
-- `crate::plan` 里做。**不建外键**：删会话/删项目走显式删除（和摘要同一条路），
-- 老库里不一定开着 `foreign_keys`，靠级联会留下孤儿。
CREATE TABLE IF NOT EXISTS plans (
    session_id           TEXT PRIMARY KEY,
    workspace_id         TEXT,
    document_json        TEXT NOT NULL,
    version              INTEGER NOT NULL,
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL,
    -- 用户从任务看板清掉的版本号；等于 version 时不进看板。计划一被写回
    -- 版本号就 +1，这一行自然失效、重新出现（用户 2026-11-22 定的「只从
    -- 看板移除，不删计划」）。
    board_hidden_version INTEGER NOT NULL DEFAULT 0,
    -- 非 0 = 用户或模型主动结束了这份计划；结束后不再注入/核对。
    ended_at             INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_plans_updated ON plans(updated_at DESC);

CREATE TABLE IF NOT EXISTS messages (
    id          TEXT PRIMARY KEY,
    session_id  TEXT NOT NULL,
    role        TEXT NOT NULL,
    content     TEXT NOT NULL,
    thinking    TEXT,
    stats_json  TEXT,
    tools_json  TEXT,
    -- 按模型真实输出顺序排好的内容块（思考 / 正文 / 工具交错）。
    -- 老消息没有这一列，读出来是 NULL，界面退回旧布局。
    segments_json TEXT,
    -- 这一轮的过程终态和总耗时（完成 / 停止 / 出错）。老消息没有这列，读出来是 NULL。
    turn_meta_json TEXT,
    -- 生成这条回复的模型名 / 显示名 / 接入点名。都是**按消息记的快照**：
    -- 会话上的选择、目录里的显示名都会后来被改，历史回答不能跟着变。
    model       TEXT,
    endpoint_label TEXT,
    model_label TEXT,
    created_at  INTEGER NOT NULL,
    -- 系统转交通知（role='subagent'）的结构化展示字段；正文仍给模型看，
    -- 这里只给界面渲染事件行用。老消息为 NULL。
    notice_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, created_at);

-- 一轮里**真正执行过**的工具调用和结果。给「被打断/失败之后，用户下一句
-- 接着做」用：下一轮发消息时，把这些成对的调用/结果回放进上下文。
--
-- 为什么单独一张表而不是塞 `messages.tools_json`：
--  · `tools_json` 是给界面看的轨迹，只存 200 字摘要；工具结果全文塞进去会让
--    每次读历史都拖着几十 KB 的 JSON 过 IPC；
--  · 只调了工具、一个字没说的轮次没有 assistant 消息可以挂（`save_assistant`
--    对空正文返回 `None`），但恰恰是这种轮次最需要回放。
--
-- `anchor_message_id` 是这一轮的用户消息：回放时插在它后面。会话摘要水位线
-- 之后，每个完成轮在自己的预算内按原文回放，超出的更早 API 轮只留元数据；
-- 未完成链永远全文（见 `turn::plan_tool_replay`）。分层只看这一轮自己的成本，
-- 不随新轮变化，历史在两次压缩之间只追加。
-- `payload` 是版本化 JSON（见 `tool_replay`），解析不了就跳过，不让一条坏行
-- 拖垮整轮。`sources` 是这个链里出现过哪几层工具（位掩码，见 `tool_replay`）：
-- 基础路径据此判断有没有「能给它看的归档」，不用把整段 JSON 读出来。
-- 不加外键：删会话/删项目走显式删除，和 `session_summaries` 同一条路。
CREATE TABLE IF NOT EXISTS tool_turns (
    id                TEXT PRIMARY KEY,
    session_id        TEXT NOT NULL,
    anchor_message_id TEXT NOT NULL,
    incomplete        INTEGER NOT NULL DEFAULT 1,
    sources           INTEGER NOT NULL DEFAULT 0,
    payload           TEXT NOT NULL,
    created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tool_turns_session
    ON tool_turns(session_id, created_at);

-- 逐 API 轮落库的工具调用/结果。`tool_turns` 在新路径里只是表头（payload 为空）；
-- 老行仍把整段 JSON 存在 `payload` 里，读取时两种形状合流。
-- `seq` 是这一轮在所属工具链里的序号（0 起）；摘要游标 `upto_tool_round_seq`
-- 就是按它把摘要边界落在某条工具链的中间。
CREATE TABLE IF NOT EXISTS tool_rounds (
    tool_turn_id TEXT NOT NULL,
    session_id   TEXT NOT NULL,
    seq          INTEGER NOT NULL,
    payload      TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (tool_turn_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_tool_rounds_session
    ON tool_rounds(session_id, tool_turn_id, seq);

-- 原始工具结果文件索引（路径相对数据目录）。只有上下文需要外置（被截断）的
-- 结果才落文件；未截断的结果留在 `tool_rounds.payload` 里。
-- 配额/保留期清理只标记 `evicted_at` 并删磁盘文件，不删轮次/回放记录。
CREATE TABLE IF NOT EXISTS tool_result_files (
    archive_id    TEXT PRIMARY KEY,
    session_id    TEXT NOT NULL,
    tool_turn_id  TEXT NOT NULL,
    rel_path      TEXT NOT NULL,
    raw_bytes     INTEGER NOT NULL,
    original_bytes INTEGER NOT NULL,
    truncated     INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    evicted_at    INTEGER
);
CREATE INDEX IF NOT EXISTS idx_tool_result_files_session
    ON tool_result_files(session_id, created_at);
CREATE INDEX IF NOT EXISTS idx_tool_result_files_turn
    ON tool_result_files(tool_turn_id);

-- 已经替换过的工具结果：哪条结果的哪一份文本曾经真正进过请求。
--
-- 掩码和冷清理都只改「这一次请求」，原文仍在 `tool_turns.payload` 里。但下一轮
-- 如果又变回全文，模型看到的历史就变了：前缀缓存失效（整段后缀要重算），而且
-- 同一段结果时短时长，模型会以为那是两份不同的观察。所以替换发生时就记在这里，
-- 以后按 `archive_id` 逐字重放。
--
-- 「没有行」= 从来没替换过，按原文/分层规则走；「有行」= 冻结，必须原样用
-- `replacement`。`tool_turn_id` 只用于级联清理（归档行被删时一起删），没有外键
-- 也是同一条理由：老库不一定开着外键。
CREATE TABLE IF NOT EXISTS tool_replay_overrides (
    archive_id   TEXT PRIMARY KEY,
    session_id   TEXT NOT NULL,
    tool_turn_id TEXT NOT NULL,
    replacement  TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tool_replay_overrides_session
    ON tool_replay_overrides(session_id);
CREATE INDEX IF NOT EXISTS idx_tool_replay_overrides_turn
    ON tool_replay_overrides(tool_turn_id);

-- 记忆增量抽取的游标：这个会话已经整理到哪条消息。
--
-- 没有行 = 从头整理（新会话）；`clear_messages` 会显式删掉它（会话还在，
-- 外键级联不会触发），下次从新消息重新开始。外键只兜「删会话」那一路。
-- 存消息 id 而不是 rowid/时间戳：消息不会单条删除，清空时整表没了、游标也删，
-- 不存在「旧 id 被新消息复用」的问题。
CREATE TABLE IF NOT EXISTS organize_cursors (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

-- 会话压缩摘要：一个会话最多一条。
-- `upto_message_id` 是水位线，这条及其之前的消息不再原样回放；原文**不删**，
-- 界面照常显示，只是发给模型时由摘要代替。清空消息/删会话时一起清掉。
CREATE TABLE IF NOT EXISTS session_summaries (
    session_id      TEXT PRIMARY KEY,
    summary         TEXT NOT NULL,
    upto_message_id TEXT NOT NULL,
    upto_created_at INTEGER NOT NULL,
    covered_count   INTEGER NOT NULL,
    deep_on         INTEGER NOT NULL,
    created_at      INTEGER NOT NULL,
    -- 历史列：2026-11-19 之前摘要里的结论会自动导进日常记忆，这里记导入时间。
    -- 导入已删除，新行恒为 NULL；老行保留，界面上「摘要是在什么时候记住的」
    -- 还可能读它。
    imported_at     INTEGER,
    -- 摘要边界落在水位线那一条用户消息所属工具链的中间时，记下「已被摘要覆盖的
    -- 轮数」：`seq < upto_tool_round_seq` 的轮次不回放，之后（包括后续新产生）的
    -- 轮次从摘要边界后继续回放。NULL = 旧行为：水位线及之前的整条链都被覆盖。
    upto_tool_round_seq INTEGER
);

-- 会话压缩边界：每次成功压缩写一条、只追加不改写。
-- `session_summaries` 仍只存当前生效摘要（回放/预算用）；这张表只给界面在
-- 时间线上画压缩分隔线、展开查看当时那份摘要。清空消息/删除会话/取消压缩时
-- 和摘要一起清掉。
CREATE TABLE IF NOT EXISTS session_compactions (
    id                    TEXT PRIMARY KEY,
    session_id            TEXT NOT NULL,
    anchor_message_id     TEXT NOT NULL,
    anchor_tool_round_seq INTEGER,
    covered_count         INTEGER NOT NULL,
    summary               TEXT NOT NULL,
    source                TEXT NOT NULL,
    created_at            INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_session_compactions_session
    ON session_compactions(session_id, created_at, id);

-- 会话级记忆快照：把按轮稳定的常驻事实/日常记忆冻结进 system 头，避免每轮在
-- 请求尾部重发造成固定未命中。`base_json` 是冻结进头部的版本，`seen_json` 是
-- 模型当前已经知道的版本；之后的变化通过 `session_context_appends` 追加到历史。
-- 压缩/清空/删会话时和摘要、消息一起清掉。
CREATE TABLE IF NOT EXISTS session_memory_snapshots (
    session_id TEXT PRIMARY KEY,
    base_json  TEXT NOT NULL,
    seen_json  TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- 追加到历史里的上下文更新：记忆变化和一次性回放说明。`anchor_message_id`
-- 是它前面那条（对模型可见的）消息；回放时插在该锚点及其回放块之后。
-- 不在 `messages` 表里：界面上不是用户/助手说的话，也不进记忆抽取转录。
CREATE TABLE IF NOT EXISTS session_context_appends (
    id                TEXT PRIMARY KEY,
    session_id        TEXT NOT NULL,
    anchor_message_id TEXT NOT NULL,
    seq               INTEGER NOT NULL,
    kind              TEXT NOT NULL,
    content           TEXT NOT NULL,
    created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_context_appends_session
    ON session_context_appends(session_id, anchor_message_id, seq);

-- 按分段冻结的稳定上下文快照：项目记忆、git 快照、历史省略说明、旧工具元数据。
-- 和 `session_memory_snapshots` 同一个思路，只是每个 kind 一份纯文本：
-- `base` 是冻结进 system 头的版本，`seen` 是模型当前已经知道的版本；
-- 之后的变化通过 `session_context_appends` 以隐藏 user 更新追加进历史。
-- 压缩/清空/删会话/历史硬裁剪时清掉，下一次请求重新冻结基线。
CREATE TABLE IF NOT EXISTS session_section_snapshots (
    session_id TEXT NOT NULL,
    kind       TEXT NOT NULL,
    base       TEXT NOT NULL,
    seen       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, kind)
);

-- 图片的**元数据**（字节在文件里）。
-- `path` 是界面查看用的那份（原图；没有原图时等于模型副本）；
-- `model_path` 是发给模型的副本（长边 ≤ capture::MAX_EDGE）；`thumb_path`
-- 是界面列表用的缩略图。模型副本和缩略图永远在默认媒体目录里，跟着会话删；
-- `external = 1` 表示 `path` 落在用户指定的目录，是产出，不跟着会话删。
-- 图片**只挂在本轮最终的助手消息**上——工具执行时那条消息 id 还没生成。
CREATE TABLE IF NOT EXISTS message_images (
    id            TEXT PRIMARY KEY,
    message_id    TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    source        TEXT NOT NULL,
    caption       TEXT NOT NULL,
    mime          TEXT NOT NULL,
    width         INTEGER NOT NULL,
    height        INTEGER NOT NULL,
    bytes         INTEGER NOT NULL,
    path          TEXT NOT NULL,
    model_mime    TEXT NOT NULL,
    model_path    TEXT NOT NULL,
    thumb_path    TEXT NOT NULL,
    external      INTEGER NOT NULL DEFAULT 0,
    output_title  TEXT,
    created_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_message_images_message ON message_images(message_id);

-- 视频/配音文件的索引。工具执行时也要能把路径记下来（聊天里的「打开」入口
-- 和 `open_media` 的白名单都靠它），但那时助手消息 id 还没生成，所以和图片
-- 一样等落库时补 `message_id`。`external = 1` 表示文件在用户指定目录里，
-- 是产出，删会话/清空对话时不动。
CREATE TABLE IF NOT EXISTS media_files (
    id         TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    message_id TEXT,
    kind       TEXT NOT NULL,
    path       TEXT NOT NULL,
    path_key   TEXT NOT NULL,
    external   INTEGER NOT NULL DEFAULT 0,
    mime       TEXT NOT NULL,
    bytes      INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_files_session ON media_files(session_id);
CREATE INDEX IF NOT EXISTS idx_media_files_key ON media_files(path_key);

-- 用户随消息添加的**文本**附件（图片走 message_images，source='attachment'）。
-- 存正文而不是路径：路径过几天可能被改被删，而这条对话当时确实带了这份内容；
-- 重开会话时回放给模型的就是当时那份。随消息级联删，理由同 message_images。
CREATE TABLE IF NOT EXISTS message_files (
    id         TEXT PRIMARY KEY,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    mime       TEXT NOT NULL,
    bytes      INTEGER NOT NULL,
    truncated  INTEGER NOT NULL DEFAULT 0,
    content    TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_message_files_message ON message_files(message_id);

-- 用户随消息添加的**音频**附件（WAV）。文件在数据目录 `attachment-audio/<id>.wav`，
-- 库里只存路径和参数（音频可以到 200 MB，不能像文本一样塞进库里）。音频是用户
-- 加进来时暂存的副本：发出去时换成新 id 并改名，删会话/清空对话时一起删。
CREATE TABLE IF NOT EXISTS message_audios (
    id          TEXT PRIMARY KEY,
    message_id  TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    mime        TEXT NOT NULL,
    bytes       INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    sample_rate INTEGER NOT NULL,
    channels    INTEGER NOT NULL,
    bits        INTEGER NOT NULL,
    path        TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_message_audios_message ON message_audios(message_id);

-- 产出：模型显式登记给用户的成果文件/目录。
-- **全局一张表**（用户 2026-10-19 定的）：同一个文件在不同会话里做出来，
-- 只留一条，后做的那次覆盖标题、介绍和来源。
-- 会话删了、消息清了都不动这张表——文件还在磁盘上，记录就不该跟着消失。
CREATE TABLE IF NOT EXISTS outputs (
    id          TEXT PRIMARY KEY,
    session_id  TEXT NOT NULL,
    message_id  TEXT,
    kind        TEXT NOT NULL,
    title       TEXT NOT NULL,
    summary     TEXT,
    path        TEXT NOT NULL,
    path_key    TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_outputs_path ON outputs(path_key);
CREATE INDEX IF NOT EXISTS idx_outputs_created ON outputs(created_at DESC);

CREATE TABLE IF NOT EXISTS memories (
    id                TEXT PRIMARY KEY,
    content           TEXT NOT NULL,
    source_session_id TEXT,
    -- 抽取这条记忆时会话里最新的一条消息；面板据此跳到来源。
    source_message_id TEXT,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    tier              TEXT    NOT NULL DEFAULT 'daily',
    hits              INTEGER NOT NULL DEFAULT 0,
    source_sessions   INTEGER NOT NULL DEFAULT 0,
    last_session_id   TEXT,
    corrected         INTEGER NOT NULL DEFAULT 0,
    from_tools        INTEGER NOT NULL DEFAULT 0,
    -- 深度记忆的形态：fact / chunk。老行默认 chunk（最保守：会按时间遗忘）。
    kind              TEXT    NOT NULL DEFAULT 'chunk',
    -- active / archived / superseded。老行默认 active。
    status            TEXT    NOT NULL DEFAULT 'active',
    -- 日常记忆被做梦处理过的时间。NULL = 还没处理，清理不许碰。
    promoted_at       INTEGER,
    last_recalled_at  INTEGER,
    -- 最后一次获得「新证据」的时间：日常记忆合并进来、用户更正传播进来。
    -- 去重合并**不写**这一列（只取两条里更晚的那个），所以它不会凭空续命。
    last_evidence_at  INTEGER,
    -- 热/冷/寿命的唯一锚点 = max(召回, 新证据, 创建)。
    -- 生成列而不是应用层维护：任何一条更新路径（召回、ETL、去重、迁移）都不可能
    -- 忘了同步它，也不会出现三列和锚点对不上的情况。索引见 `migrate()`。
    last_active_at    INTEGER GENERATED ALWAYS AS (
        max(coalesce(last_recalled_at, 0), coalesce(last_evidence_at, 0), created_at)
    ) VIRTUAL,
    recall_count      INTEGER NOT NULL DEFAULT 0,
    support_count     INTEGER NOT NULL DEFAULT 1,
    superseded_by     TEXT,
    embedding_stale   INTEGER NOT NULL DEFAULT 0,
    from_summary      INTEGER NOT NULL DEFAULT 0,
    correction_pending INTEGER NOT NULL DEFAULT 0,
    -- 用户手动编辑日常记忆后、还没同步进深度 chunk 的时间（2026-11-19）。
    -- NULL = 没有待同步。它不是历史字段：同步成功（或这条日常被清理/删除）就清空。
    -- 和 `correction_pending` 是两条独立队列：面板编辑走这里，对话更正还走那边。
    manual_edit_at    INTEGER,
    -- 日常记忆上的操作标记（2026-11-11）。NULL = 普通日常，交给批量 ETL
    -- 沉淀成 chunk；add/update/delete/dedupe 是抽取模型对深度层的显式操作。
    -- 开关允许时立刻处理；做梦关着就先排队，打开后再处理。标记行不参与
    -- 日常注入、聚类和批量 ETL，也不在面板显示。
    mark              TEXT,
    -- 要改动的深度条目 id。add 之外必须给；抽取时校验不过就整条操作丢弃。
    mark_target_id    TEXT,
    -- 抽取时目标条目的正文快照。处理前目标被合并/改过就对不上，此时
    -- update/dedupe 降级成普通日常、delete 放弃，绝不覆盖别的内容。
    mark_target_snapshot TEXT,
    -- promote 专用：同槽位已有 fact 的 id 和抽取时快照。空 = 直接新建 fact；
    -- 快照对不上 = 这条 fact 在抽取后被改过，改为新建，不覆盖它。
    mark_fact_target_id       TEXT,
    mark_fact_target_snapshot TEXT,
    -- 模型给这条 add/update 指出的关联目标（JSON 数组：id + 当时的正文快照）。
    -- flush 时逐条再核对，对不上只跳过那条边，不影响主操作。
    mark_relations    TEXT,
    mark_at           INTEGER,
    mark_attempts     INTEGER NOT NULL DEFAULT 0,
    mark_last_error   TEXT
);

-- 注意：`idx_memories_tier` / `idx_memories_pending` 依赖 `migrate()` 补出来的
-- `status` / `promoted_at`，**不能**写在这里——老库执行 `SCHEMA` 时那两列还没加，
-- 整批 `execute_batch` 会直接失败、应用打不开。它们在 `migrate()` 里建。

-- 记忆向量。日常和深度共用一张表，按 `memories.tier` 区分。
-- 一个记忆可以有多行（换过 embedding 模型时旧行留着当历史），召回只认当前模型。
-- 行随记忆一起删：`ON DELETE CASCADE` + `open()` 里开了 `foreign_keys=ON`；
-- 清理路径还会显式删一遍，不把数据寿命押在一个连接级开关上。
CREATE TABLE IF NOT EXISTS memory_vectors (
    memory_id  TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    model      TEXT NOT NULL,
    dim        INTEGER NOT NULL,
    vector     BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (memory_id, model)
);
CREATE INDEX IF NOT EXISTS idx_memory_vectors_model ON memory_vectors(model);

-- 深度条目和它来自哪些日常记忆。更正传播靠它找到「这条更正该改哪条深度记忆」。
-- `daily_id` 不设外键：日常记忆会被清理删掉，但这条来源记录要留着当历史。
-- `source_text` 是这条日常**上次沉淀进深度条目时**的原文：更正传播拿它在
-- 深度正文里做替换；成功后再改成新文。日常行被清理掉后，来源文本仍在。
CREATE TABLE IF NOT EXISTS memory_links (
    deep_id     TEXT NOT NULL,
    daily_id    TEXT NOT NULL,
    source_text TEXT,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (deep_id, daily_id)
);
CREATE INDEX IF NOT EXISTS idx_memory_links_daily ON memory_links(daily_id);
CREATE INDEX IF NOT EXISTS idx_memory_links_deep ON memory_links(deep_id);

-- 深度条目之间的显式关联。目前只有一种、且是**无向**的：`related`。
-- 写入时按 id 字典序把小的放 `from_id`，一对条目只有一行；查询两边都要看。
-- 这张表只有抽取模型显式指出的边，不做自动抽边、不做多跳遍历。
-- 不设外键：删除/合并/取代都由代码显式清理，行为可见、可测。
CREATE TABLE IF NOT EXISTS memory_relations (
    from_id    TEXT NOT NULL,
    to_id      TEXT NOT NULL,
    kind       TEXT NOT NULL DEFAULT 'related',
    created_at INTEGER NOT NULL,
    PRIMARY KEY (from_id, to_id, kind),
    CHECK (from_id <> to_id)
);
CREATE INDEX IF NOT EXISTS idx_memory_relations_to ON memory_relations(to_id);

-- embedding 接入点。和聊天接入点分开：这里的模型是绑定在接入点上的。
CREATE TABLE IF NOT EXISTS embedding_endpoints (
    id          TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    label       TEXT NOT NULL,
    base_url    TEXT NOT NULL,
    protocol    TEXT NOT NULL,
    model       TEXT NOT NULL,
    dim         INTEGER NOT NULL DEFAULT 0,
    api_key_enc BLOB,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS dreams (
    id          TEXT PRIMARY KEY,
    run_at      INTEGER NOT NULL,
    phase       TEXT NOT NULL,
    detail_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_dreams_run ON dreams(run_at DESC);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 操作幂等登记（2026-11-06）。一条记录对应**一次用户意图**的 op_id，
-- 不是「一组相同参数」。状态和语义见 `ops` 模块。
CREATE TABLE IF NOT EXISTS operations (
    op_id       TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    -- 参数指纹：只用来发现「同一个 op_id 带了不同参数」的调用方 bug。
    fingerprint TEXT NOT NULL,
    -- running / done / failed / unknown
    status      TEXT NOT NULL,
    -- done 时是结果引用（会话 id 等），由各操作自己解释；其余状态为空。
    result      TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_operations_updated ON operations(updated_at);

-- 用户从扫描目录之外「关联」进来的扩展包。
--
-- 只记路径，**不复制文件**：包还在用户原来的位置，改了立刻生效；移除这一行
-- 只是不再加载它，磁盘上的东西一个字节都不动。开元扩展不写进来（只读）；
-- 全局扩展目录里的包也不写进来（它们由目录本身决定去留）。
CREATE TABLE IF NOT EXISTS extension_registry (
    extension_id TEXT PRIMARY KEY,
    kind         TEXT NOT NULL CHECK (kind IN ('tool', 'plugin')),
    root         TEXT NOT NULL,
    added_at     INTEGER NOT NULL
);

-- 扩展模块。工具和插件各用一套（`kind`），同名模块可以分别存在两套里。
-- 管理器把模块分成两个大分类：开元工具/开元插件（`built_in=1`）和
-- 自建工具/自建插件（`built_in=0`）。开元模块由发布方清单决定（当前工具是
-- 「通用」「MCP」，插件是「MCP」「安全与权限」），成员固定，不能删除。
-- 每套各有一个默认的「未分类」模块，扫描/关联进来又没有模块归属的包落到这里；
-- 空着时不显示。自建模块可以删除（连同成员一起移除）。
CREATE TABLE IF NOT EXISTS extension_modules (
    id         TEXT PRIMARY KEY,
    kind       TEXT NOT NULL CHECK (kind IN ('tool', 'plugin')),
    name       TEXT NOT NULL,
    built_in   INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    -- 开元模块在发布清单里的下标（2026-10-29）。自建模块恒为 0，仍按
    -- `created_at` 排；开元模块的顺序由每次启动的同步重写，改清单就能生效。
    sort_order INTEGER NOT NULL DEFAULT 0,
    -- 锁定模块（2026-11-01）：用户区里也不能改名/删除、成员不能拖出去的模块。
    -- 目前只有「MCP（自建）」。它和 `built_in` 是两件事：内置模块属于开元区，
    -- 锁定模块属于自建区；这个标记只影响界面和归属，不参与任何运行时判据。
    locked     INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_extension_modules_kind_name
    ON extension_modules(kind, name);

-- 模块成员（多对多）。只记引用，不碰磁盘；删模块只删这张表和模块本身。
CREATE TABLE IF NOT EXISTS extension_module_members (
    extension_id TEXT NOT NULL,
    module_id    TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (extension_id, module_id)
);
CREATE INDEX IF NOT EXISTS idx_extension_module_members_module
    ON extension_module_members(module_id);

INSERT OR IGNORE INTO extension_modules (id, kind, name, built_in, created_at)
VALUES ('builtin-mcp-tool', 'tool', 'MCP', 1, 0),
       ('builtin-mcp-plugin', 'plugin', 'MCP', 1, 0),
       ('default-custom-tool', 'tool', '未分类', 0, 0),
       ('default-custom-plugin', 'plugin', '未分类', 0, 0);

-- 旧版按模块名记归属的表。现在只用于把老库迁移到
-- `extension_modules` + `extension_module_members`，新写入不再碰它。
CREATE TABLE IF NOT EXISTS extension_links (
    extension_id TEXT NOT NULL,
    module       TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (extension_id, module)
);

-- 插件的启用开关。没有行 = 用清单的 default_enabled；有行 = 以这里为准。
-- 工具没有开关，不会出现在这张表里。
CREATE TABLE IF NOT EXISTS extension_settings (
    extension_id TEXT PRIMARY KEY,
    enabled      INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);

-- MCP 插件的首次启用确认（2026-11-01）。
--
-- 一个用户/第三方 MCP 插件第一次打开开关时，用户要在确认框里看过「它将启动
-- 什么命令」。`command_hash` 是那次确认时清单里命令/参数/默认 env 的哈希；
-- `package_root` 是当时的包目录。任一变化都要重新确认，改包目录同理——
-- 同一个 id 换个来源的包不能继承旧确认。内置包不走这张表。
CREATE TABLE IF NOT EXISTS extension_mcp_approvals (
    extension_id TEXT PRIMARY KEY,
    command_hash TEXT NOT NULL,
    package_root TEXT NOT NULL,
    approved_at  INTEGER NOT NULL
);

-- 标题栏节点树：根节点可以是 component / module / tool，模块下还可以挂 tool。
-- 模块/工具直接放根上时相当于一个组件；component 只是可选的分组。
--
-- 这张表只记标题栏**引用**，不是扩展包的一部分：删一个节点不会删扩展文件，
-- 也不会改清单里的 modules。`ref_id` 的含义按 kind 分开：
-- - component：组件自己的 id（和 id 相同）；
-- - module：扩展面板里的工具模块 id；
-- - tool：扩展 id（后端在写之前校验它确实是 kind=tool 的扩展）。
CREATE TABLE IF NOT EXISTS extension_titlebar (
    id         TEXT PRIMARY KEY,
    parent_id  TEXT,
    kind       TEXT NOT NULL CHECK (kind IN ('component', 'module', 'tool')),
    ref_id     TEXT NOT NULL,
    label      TEXT NOT NULL,
    sort       INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_extension_titlebar_parent
    ON extension_titlebar(parent_id, sort);

-- 工具 UI 的 window.kivai.storage：只有扩展自己读写，和会话/工作目录无关。
-- 每个扩展整张表最多 64 KB（在 store.rs 里算，不靠调用方自觉）。
CREATE TABLE IF NOT EXISTS extension_storage (
    extension_id TEXT NOT NULL,
    key          TEXT NOT NULL,
    value        TEXT NOT NULL,
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (extension_id, key)
);

-- 「确认策略」插件的授权：用户勾了哪些自动放行范围。
--
-- 一行一个插件。`manifest_hash` 是授权时那份 `extension.json` 的 SHA-256：
-- 清单改一个字就不再匹配，授权自动失效、要求重新授权。`validity = 'session'`
-- 的行在每次启动时清掉，所以「仅本次运行」不需要另一套存储。
CREATE TABLE IF NOT EXISTS extension_policy_grants (
    extension_id  TEXT PRIMARY KEY,
    manifest_hash TEXT NOT NULL,
    scopes        TEXT NOT NULL,
    validity      TEXT NOT NULL CHECK (validity IN ('always', 'session')),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

-- 被策略放行的动作。只记「自动放行」，用户亲自点允许的不记。
-- 保留最近 2000 条，插入时删最旧的（见 `deep::extension::policy`）。
CREATE TABLE IF NOT EXISTS auto_approve_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    at           INTEGER NOT NULL,
    extension_id TEXT NOT NULL,
    scope        TEXT NOT NULL,
    tool         TEXT NOT NULL,
    summary      TEXT NOT NULL,
    session_id   TEXT
);
CREATE INDEX IF NOT EXISTS idx_auto_approve_log_at ON auto_approve_log(at DESC);

-- 扩展能力授权：用户允许这个包使用哪些宿主能力（读文件、跑程序……）。
--
-- 和 `extension_policy_grants` 同一套规矩：绑定 `manifest_hash`，清单改一个字
-- 就要重新授权；`validity = 'session'` 的行启动时清掉。能力表只由 `capability.rs`
-- 读写，运行期判据也只从那里取。
CREATE TABLE IF NOT EXISTS extension_capability_grants (
    extension_id  TEXT PRIMARY KEY,
    manifest_hash TEXT NOT NULL,
    capabilities  TEXT NOT NULL,
    validity      TEXT NOT NULL CHECK (validity IN ('always', 'session')),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

-- 第 3 层：模型 → 扩展动作。用户逐动作决定这个动作给不给模型。
--
-- 只影响模型工具表；`expose` 是作者的声明，这里不改变它，界面的
-- `kivai.action` 也不受影响。没有行 = 开（老包和新增动作默认可见）。
-- 不绑定 `manifest_hash`：这是用户偏好而不是授权；清单里删掉的动作
-- 留下的行没有任何作用。
CREATE TABLE IF NOT EXISTS extension_action_switches (
    extension_id TEXT NOT NULL,
    action_id    TEXT NOT NULL,
    enabled      INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (extension_id, action_id)
);

-- 能力授权的变更记录（授权/撤销/会话清理），保留最近 2000 条。
-- 不记每一次放行：能力放行是常态，记下来只会把真正要看的授权变更淹掉。
CREATE TABLE IF NOT EXISTS extension_capability_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    at           INTEGER NOT NULL,
    extension_id TEXT NOT NULL,
    action       TEXT NOT NULL,
    detail       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_extension_capability_log_at
    ON extension_capability_log(at DESC);

-- 这里原来有一张 `mcp_servers` 表（深度AI 的外部工具，env/headers 是 DPAPI 密文）。
-- 现在 MCP 配置写在数据目录的 `mcp.json` 里，不走数据库，也没有单独的设置页；
-- 原来那张表跟着一起不建了。
--
-- 老库里的那张表**不主动删**：里面的密文再也没人读，但那是用户配过的东西，
-- 删数据这种事不该顺手做。留着不影响任何逻辑。
"#;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    // WAL 让读写不互相阻塞（流式生成时的写入不至于卡住界面读历史）
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // 图片是 MB 级的 BLOB，删会话之后如果不管，SQLite 只把页放回空闲表，
    // 文件不会变小。INCREMENTAL 不在每次提交时搬页（那会拖慢写入），而是让
    // 删除路径显式回收（见 `reclaim_space`）。新库要在建表之前设置；老库这里
    // 一次性 VACUUM 转换，之后启动不再走。
    let auto_vacuum: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
    if auto_vacuum == 0 {
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.execute_batch("VACUUM")?;
    }
    conn.execute_batch(SCHEMA)?;
    migrate(&conn)?;
    // 兜底扫一遍没有消息的附件行（理由见函数注释）。
    drop_orphan_attachments(&conn)?;
    Ok(conn)
}

/// 把已删除数据占的页真正还给磁盘。
///
/// 只在 `auto_vacuum=INCREMENTAL` 下有动作（见 [`open`]）。删会话 / 清空消息 /
/// 删项目之后各调一次：不回收的话库文件会一直停在高水位上，用户看到的就是
/// 「会话删了，kivai.db 还是几百 MB」。
pub fn reclaim_space(conn: &Connection) -> Result<()> {
    let free: i64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    if free == 0 {
        return Ok(());
    }
    // **必须把结果行走完**：SQLite 每回收一页返回一行，而 `execute_batch`
    // 只 step 一次（rusqlite 的实现），那样只会回收一页。
    let mut stmt = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// 图片/文本附件只应该跟着消息走。外键打开时本来删不出孤儿，但 `foreign_keys`
/// 是**每个连接**的开关：历史上任何一次没打开的写入都可能留下孤儿 BLOB，而图片
/// 一多，这些就是白占的空间。启动时按索引扫一次，代价很小。
fn drop_orphan_attachments(conn: &Connection) -> Result<()> {
    let images = conn.execute(
        "DELETE FROM message_images
         WHERE message_id NOT IN (SELECT id FROM messages)",
        [],
    )?;
    let files = conn.execute(
        "DELETE FROM message_files
         WHERE message_id NOT IN (SELECT id FROM messages)",
        [],
    )?;
    let audios = conn.execute(
        "DELETE FROM message_audios
         WHERE message_id NOT IN (SELECT id FROM messages)",
        [],
    )?;
    if images + files + audios > 0 {
        eprintln!(
            "[db] 清掉 {} 条没有消息的附件行",
            images + files + audios
        );
        reclaim_space(conn)?;
    }
    Ok(())
}

/// 给**已经存在**的库补上后加的列。
///
/// ## 为什么不能只靠 `SCHEMA`
/// `CREATE TABLE IF NOT EXISTS` 对已经存在的表是**整个跳过**，不是「补齐缺的列」。
/// 所以老用户的库里加了新列也不会自己长出来，一跑查询就是「no such column」。
///
/// ## 为什么得自己查 `PRAGMA`
/// SQLite 没有 `ADD COLUMN IF NOT EXISTS`。重复执行一次 `ALTER TABLE ADD COLUMN`
/// 会直接报「duplicate column name」，而**这个函数每次启动都要跑**，所以必须
/// 先问一下这一列在不在。
///
/// ## 加列时的纪律
/// **两处都要改**：`SCHEMA` 里 `CREATE TABLE` 那份是给新库的，这里的 `ALTER` 是给
/// 老库的。两边必须收敛到同一个形状，否则新装的用户和老用户跑的是两个库——
/// 而这类 bug 只会在别人机器上出现。
fn migrate(conn: &Connection) -> Result<()> {
    /// 这一列在不在。`PRAGMA table_xinfo` 的第 1 列（0 起算）是列名。
    ///
    /// 用 `table_xinfo` 而不是 `table_info`：生成列（`last_active_at`）不会出现在
    /// `table_info` 里，换了的话每次启动都会再去 `ALTER` 一遍，报 duplicate column。
    fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_xinfo({table})"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(1)? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // ── 取消跨对话工具索引（2026-12-03）──
    // 回放不再需要按工具名/参数反查，索引没有读者了。旧表在建新库时已经不再创建，
    // 这里把老库里的表删掉，别让它继续占空间、也别让后来的代码误以为它还在。
    conn.execute_batch("DROP TABLE IF EXISTS tool_call_index")?;

    if !has_column(conn, "messages", "tools_json")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN tools_json TEXT")?;
    }

    // ── 有序内容块（2026-11-30）──
    // 老消息没有这一列，读出来是 NULL，界面按旧的「思考 → 工具 → 正文」排。
    if !has_column(conn, "messages", "segments_json")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN segments_json TEXT")?;
    }

    // ── 一轮的过程终态和总耗时（2026-12-19）──
    // 老消息没有这一列，读出来是 NULL，界面按正常完成处理。
    if !has_column(conn, "messages", "turn_meta_json")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN turn_meta_json TEXT")?;
    }

    // ── 系统转交通知的展示摘要（2026-12-24）──
    // 老通知消息没有这一列，读出来是 NULL，界面从正文首行退化显示。
    if !has_column(conn, "messages", "notice_json")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN notice_json TEXT")?;
    }

    // ── 工具归档的来源位掩码（2026-11-21）──
    // 老库的 `tool_turns` 是 Phase 2a 建的，没有这一列。补 0 = 不做来源判断：
    // 那些行本来就没有归档句柄，取不回原文，基础路径把它们当普通回放处理即可。
    if !has_column(conn, "tool_turns", "sources")? {
        conn.execute_batch(
            "ALTER TABLE tool_turns ADD COLUMN sources INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    // ── 摘要的工具轮游标（2026-12-22）──
    // 旧摘要没有这一列：NULL 表示水位线及之前的工具链全部被摘要覆盖。
    if !has_column(conn, "session_summaries", "upto_tool_round_seq")? {
        conn.execute_batch(
            "ALTER TABLE session_summaries ADD COLUMN upto_tool_round_seq INTEGER",
        )?;
    }

    // ── 压缩边界表（2026-12-27）──
    // 老库只有当前摘要、没有历史边界：给每个还有摘要的会话补一条 `legacy` 边界，
    // 升级后原来那条分隔线不会消失。`WHERE NOT EXISTS` 保证每次启动只补一次；
    // 新库里 `session_summaries` 还是空的，这里也是空跑。
    conn.execute(
        "INSERT INTO session_compactions
             (id, session_id, anchor_message_id, anchor_tool_round_seq,
              covered_count, summary, source, created_at)
         SELECT 'legacy-' || s.session_id, s.session_id, s.upto_message_id,
                s.upto_tool_round_seq, s.covered_count, s.summary, 'legacy', s.created_at
           FROM session_summaries s
          WHERE NOT EXISTS (
                SELECT 1 FROM session_compactions c WHERE c.session_id = s.session_id
          )",
        [],
    )?;

    // ── 工具结果界面输出并回逐轮记录（2026-12-22）──
    // 旧的 `message_tool_outputs` 整表退出：后续界面输出从工具轮/原始文件取。
    conn.execute_batch("DROP TABLE IF EXISTS message_tool_outputs")?;

    // ── 消息的模型名（2026-11-05）──
    // 老库补出来的是 NULL：界面不显示「这条是谁答的」，而不是拿会话当前模型
    // 冒充——用户中途换过模型的话，那样会把历史回答标错。
    if !has_column(conn, "messages", "model")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN model TEXT")?;
    }

    // ── 消息的接入点名称（2026-12-01）──
    // 和模型名同时出现在消息脚注（「接入点名 · 模型名」）。老库补出来是 NULL，
    // 界面退回只显示模型名——不按会话当前的接入点反查，那会把换过接入点的
    // 历史回答标错。
    if !has_column(conn, "messages", "endpoint_label")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN endpoint_label TEXT")?;
    }

    // ── 消息的模型显示名（2026-12-01）──
    // 模型目录里的显示名可以改；历史回答按消息记一份快照。老库补出来是 NULL，
    // 界面退回显示模型 ID。
    if !has_column(conn, "messages", "model_label")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN model_label TEXT")?;
    }

    // ── 任务看板的清理标记（2026-11-22）──
    // 老库补 0 = 没被清过。计划一写回版本号就 +1，标记失效、重新进看板。
    if !has_column(conn, "plans", "board_hidden_version")? {
        conn.execute_batch(
            "ALTER TABLE plans ADD COLUMN board_hidden_version INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    // ── 主动结束计划（2026-12-24）──
    // 老库补 0 = 没结束过；升级不改变已有计划的行为。
    if !has_column(conn, "plans", "ended_at")? {
        conn.execute_batch("ALTER TABLE plans ADD COLUMN ended_at INTEGER NOT NULL DEFAULT 0")?;
    }

    // ── 自定义联网服务商（2026-11-03）──
    // 老库补出来的 NULL = 没有自定义声明。`web_providers` 里原有的行都是
    // 带适配器的服务商，不读这一列，升级不改变它们的行为。
    if !has_column(conn, "web_providers", "config_json")? {
        conn.execute_batch("ALTER TABLE web_providers ADD COLUMN config_json TEXT")?;
    }

    // ── 接入点上下文窗口（2026-11-03）──
    // 老库补出来的 0 = 没填。升级本身不改变任何已有接入点的行为，直到用户填值。
    if !has_column(conn, "endpoints", "context_length")? {
        conn.execute_batch(
            "ALTER TABLE endpoints ADD COLUMN context_length INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    // ── 接入点协议设置（2026-12-01）──
    // 老库补出来的 `{}` = 自动协议、Anthropic 用默认 8192，行为不变。
    if !has_column(conn, "endpoints", "settings_json")? {
        conn.execute_batch(
            "ALTER TABLE endpoints ADD COLUMN settings_json TEXT NOT NULL DEFAULT '{}'",
        )?;
    }

    // ── 服务商模型目录 / 是否还在配置里（2026-12-01）──
    // 老库补出来的 `[]` = 没有模型目录；`in_config = 1` = 先当作还在配置里，
    // 首次启动时由 `model_config` 用 `models.yml` 重算一遍。
    if !has_column(conn, "endpoints", "models_json")? {
        conn.execute_batch(
            "ALTER TABLE endpoints ADD COLUMN models_json TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    if !has_column(conn, "endpoints", "in_config")? {
        conn.execute_batch(
            "ALTER TABLE endpoints ADD COLUMN in_config INTEGER NOT NULL DEFAULT 1",
        )?;
    }

    // ── 服务商目录移出数据库（2026-12-02）──
    // 内置服务商改成随包只读文件（`builtin/providers.json`），由发布方统一
    // 维护；用户库里只留 `endpoints` 这份运行期镜像。旧表只有 seed 出来的
    // 参考值，没有用户数据，直接删。
    conn.execute_batch("DROP TABLE IF EXISTS providers")?;

    // ── 会话思考档位（2026-12-01）──
    // 老库补出来的 'auto' = 不干涉请求形状；以前那个全局开关（默认关）已经拆掉。
    if !has_column(conn, "sessions", "thinking_level")? {
        conn.execute_batch(
            "ALTER TABLE sessions ADD COLUMN thinking_level TEXT NOT NULL DEFAULT 'auto'",
        )?;
    }

    // ── 撤掉「学到的模型窗口」（2026-11-30）──
    // 窗口改成只认接入点声明，`model_meta` 不再读写；老库升级时把这张表删掉。
    conn.execute_batch("DROP TABLE IF EXISTS model_meta")?;

    // ── 图片改成文件存储（2026-12-09）──
    //
    // 旧表把字节存在 `data` / `original` / `thumb` 三个 BLOB 列里。用户确认过：
    // 旧图片全部删掉、不迁移、不留备份。判据看列本身（有 `data` 就是旧形状）：
    // 不额外记标记，万一在删表中途崩了，下次启动要么还看到旧形状（再删一次），
    // 要么已经是新形状（什么都不做），不会把新数据误删。
    if has_column(conn, "message_images", "data")? {
        conn.execute_batch(
            "BEGIN;
             DROP TABLE message_images;
             CREATE TABLE message_images (
                 id            TEXT PRIMARY KEY,
                 message_id    TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                 source        TEXT NOT NULL,
                 caption       TEXT NOT NULL,
                 mime          TEXT NOT NULL,
                 width         INTEGER NOT NULL,
                 height        INTEGER NOT NULL,
                 bytes         INTEGER NOT NULL,
                 path          TEXT NOT NULL,
                 model_mime    TEXT NOT NULL,
                 model_path    TEXT NOT NULL,
                 thumb_path    TEXT NOT NULL,
                 external      INTEGER NOT NULL DEFAULT 0,
                 output_title  TEXT,
                 created_at    INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_message_images_message
                 ON message_images(message_id);
             COMMIT;",
        )?;
        reclaim_space(conn)?;
    }

    // ── 内置模块顺序（2026-10-29）──
    // 老库补出来的默认 0 和「只有一个内置模块」时的表现一致；下一次同步会把
    // 清单里的下标重写进来（见 `builtin_config::sync_kind`）。
    if !has_column(conn, "extension_modules", "sort_order")? {
        conn.execute_batch(
            "ALTER TABLE extension_modules ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    // ── 锁定模块（2026-11-01）──
    // 老库的新列默认 0；下一次加载由 `ensure_locked_mcp_module` 挑一行标上。
    if !has_column(conn, "extension_modules", "locked")? {
        conn.execute_batch("ALTER TABLE extension_modules ADD COLUMN locked INTEGER NOT NULL DEFAULT 0")?;
    }

    // ── 项目（2026-10-22）──
    //
    // 老库里的会话全部是 `project_id = NULL`，也就是未分组会话，继续用设置里的
    // 全局工作目录——升级不会把任何已有会话塞进项目，也不会改变它们能看哪儿。
    // `projects` 表本身不用在这里补：`CREATE TABLE IF NOT EXISTS` 对新库老库都适用。
    if !has_column(conn, "sessions", "project_id")? {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN project_id TEXT")?;
    }
    // 索引放在 ALTER 之后：新库和刚补过列的老库都走这一条（见 `SCHEMA` 里那条注释）。
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_sessions_project ON sessions(project_id, updated_at DESC)",
    )?;

    // ── 项目自带技能不再用数据库开关（2026-11-17）──
    //
    // 要不要跳过 `.agents/skills` 改为按项目说明自动判断，记录在项目的
    // `.kivai/project-memory/state.json`。旧开关值没有意义了，直接删列；
    // 新库本来就没有这一列，`has_column` 会跳过。
    if has_column(conn, "projects", "skill_index_skip_agents")? {
        conn.execute_batch(
            "ALTER TABLE projects DROP COLUMN skill_index_skip_agents",
        )?;
    }

    // ── 子 Agent 的运行记录（2026-11-14）──
    //
    // 老库里的会话全是用户会话，补出来的默认值正好是 `'chat'`；它们不会因为升级
    // 突然多出或消失任何条目。`parent_session_id` 只在 `kind='subagent'` 上有值。
    if !has_column(conn, "sessions", "kind")? {
        conn.execute_batch(
            "ALTER TABLE sessions ADD COLUMN kind TEXT NOT NULL DEFAULT 'chat'",
        )?;
    }
    if !has_column(conn, "sessions", "parent_session_id")? {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN parent_session_id TEXT")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id)",
    )?;

    // ── 会话置顶（2026-11-18）──
    //
    // 老库补出来的默认 0 = 都不置顶，列表顺序和升级前完全一样。
    if !has_column(conn, "sessions", "pinned")? {
        conn.execute_batch(
            "ALTER TABLE sessions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    // ── 子 Agent 从「属于项目」改为「独立定义 + 项目多对多」（2026-11-14）──
    //
    // 老库的 `subagents` 有 `project_id NOT NULL` 和 `UNIQUE(project_id, name)`，
    // 没法原地改成全局定义：解掉这两条约束只能重建表。迁移把每个老定义原样
    // 搬过去，并回填一条到原项目的关联；跨项目重名按创建时间先到先得，后来的
    // 加「 2」「 3」……（名称全局唯一，否则按名字派活有歧义）。
    //
    // 判据是旧列还在不在。**必须**在重建之前判断，重建完就查不出来了。
    if has_column(conn, "subagents", "project_id")? {
        migrate_subagents_to_m2m(conn)?;
    }

    // ── 内置子 Agent 标记（2026-12-24）──
    //
    // 老库补出来的默认 0 = 用户自建；随包默认定义由启动时的
    // `supervisor::builtin::sync` 播种并写成 1。
    //
    // **必须放在上面 m2m 迁移之后**：那一迁移会整表重建 `subagents`，
    // 建的是没有 `built_in` 的中间形状；先加列会被重建丢掉。
    if !has_column(conn, "subagents", "built_in")? {
        conn.execute_batch(
            "ALTER TABLE subagents ADD COLUMN built_in INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    // ── 记忆分层（第十步）──
    //
    // ⚠️ 老库里的记忆行全部落到 `tier='daily'`、`hits=0`、`source_sessions=0`。
    // 这三个默认值合起来有个后果要知道：**升级上来的用户，他所有老记忆看起来都
    // 像「只出现过一次、还从没被重复确认过」**，于是 30 天前的那批会在第一次
    // 月度清理时全部命中删除条件。所以清理那边必须有一个「第一次不删、只盖章」
    // 的机制——见 `memory::cleanup_daily_once` 顶上那段。这不是可选的保险，
    // 少了它会静默删掉老用户攒了几个月的东西。
    //
    // 新增的 `dreams` 表不用在这里补：`CREATE TABLE IF NOT EXISTS` 对新库老库
    // 都是「没有就建」。但**新列上的索引**不一样——见上面 `project_id` 那一段：
    // 老库执行到 `CREATE INDEX` 时列还没补出来，所以那种索引必须跟 ALTER 放在一起。
    // 这一列是不是**这次刚补上**的。要在 `ALTER` 之前问，加完就问不出来了。
    // 它决定下面要不要翻一遍老账——见 `backfill_from_tools`。
    let from_tools_is_new = !has_column(conn, "memories", "from_tools")?;
    // 同理：老库第一次补出锚点列时，按时间把老记忆的锚点反推一遍。
    let source_message_is_new = !has_column(conn, "memories", "source_message_id")?;

    for (col, decl) in [
        ("tier", "TEXT NOT NULL DEFAULT 'daily'"),
        ("hits", "INTEGER NOT NULL DEFAULT 0"),
        ("source_sessions", "INTEGER NOT NULL DEFAULT 0"),
        ("last_session_id", "TEXT"),
        // 「用户当场纠正过」这个标记只对日常记忆有意义（长期记忆那个版本是做梦
        // 改写出来的，没有「被纠正」这回事）。老库补出来的默认 0 = 没被纠正过。
        ("corrected", "INTEGER NOT NULL DEFAULT 0"),
        // 「这条是从工具看过的东西里来的」（见 `domain::Memory::from_tools`）。
        // 老库补出来的默认 0 = 不是：升级上来的那几十条记忆全是手打字聊出来的，
        // 里头不会有工作目录。它现在只是来源标记，不参与注入判断。
        ("from_tools", "INTEGER NOT NULL DEFAULT 0"),
        // 记忆面板「跳到来源消息」用（见 `domain::Memory::source_message_id`）。
        // 老库补出来是 NULL，紧接着由 `backfill_source_message` 按时间反推一次。
        ("source_message_id", "TEXT"),
    ] {
        if !has_column(conn, "memories", col)? {
            conn.execute_batch(&format!("ALTER TABLE memories ADD COLUMN {col} {decl}"))?;
        }
    }

    // 刚补出来的 `from_tools` —— 顺手把老账翻一遍（理由见下面那个函数）。
    // 判断「刚补出来」必须在 `ALTER` **之前**做，加完就查不出来了。
    if from_tools_is_new {
        backfill_from_tools(conn)?;
    }
    // 锚点列同理：不补的话，升级上来的所有日常记忆点「跳到来源」都只能打开会话，
    // 用户会以为这个按钮坏了。
    if source_message_is_new {
        backfill_source_message(conn, true)?;
    }

    // ── 向量记忆（2026-11-06）──
    //
    // 老库里的记忆行全部按最保守的默认值补：
    // - `kind='chunk'`：会按时间遗忘，不会成为永远不退场的「核心事实」；
    // - `status='active'`：照常参与召回；
    // - `promoted_at` 为 NULL：**升级上来的 425 条 daily 一律算「未处理」**，
    //   清理不会删它们（见 `memory::cleanup_daily_once`），先等回填把它们沉淀掉。
    // - `support_count=1`：一条记忆至少代表它自己。
    //
    // 记下「这次是第一次升级到向量记忆」。做梦的「保留期到期强制跑」不能把
    // 升级上来的几百条老 daily 当成到期项——那会在用户点「开始回填」之前就
    // 自动发出 embedding 请求（用户明确要求回填只能手动开始）。判据因此只看
    // 这个时间点之后新增的 pending 行。
    let memory_upgrade_is_new = !has_column(conn, "memories", "kind")?;
    if memory_upgrade_is_new {
        set_meta(conn, MEMORY_UPGRADE_KEY, &now_ms().to_string())?;
    }
    for (col, decl) in [
        ("kind", "TEXT NOT NULL DEFAULT 'chunk'"),
        ("status", "TEXT NOT NULL DEFAULT 'active'"),
        ("promoted_at", "INTEGER"),
        ("last_recalled_at", "INTEGER"),
        ("recall_count", "INTEGER NOT NULL DEFAULT 0"),
        ("support_count", "INTEGER NOT NULL DEFAULT 1"),
        ("superseded_by", "TEXT"),
        ("embedding_stale", "INTEGER NOT NULL DEFAULT 0"),
        ("from_summary", "INTEGER NOT NULL DEFAULT 0"),
        // 用户更正后要传播到深度记忆。老行默认 0，因为升级前没有「待传播」这回事；
        // 升级前就被更正过的那几条已经直接进提示词了，不需要补传播。
        ("correction_pending", "INTEGER NOT NULL DEFAULT 0"),
        // 面板手动编辑后待同步进深度 chunk 的时间。老行全是 NULL = 没有待同步，
        // 行为不变；这一列只由面板编辑写，不需要回填。
        ("manual_edit_at", "INTEGER"),
    ] {
        if !has_column(conn, "memories", col)? {
            conn.execute_batch(&format!("ALTER TABLE memories ADD COLUMN {col} {decl}"))?;
        }
    }

    // ── 日常记忆的操作标记（2026-11-11）──
    //
    // 老库里全是 NULL = 普通日常，行为不变。标记只会由新抽取流程写到新行上，
    // 所以这里不需要回填。列必须补出来之后才能见下面的部分索引。
    for (col, decl) in [
        ("mark", "TEXT"),
        ("mark_target_id", "TEXT"),
        ("mark_target_snapshot", "TEXT"),
        ("mark_fact_target_id", "TEXT"),
        ("mark_fact_target_snapshot", "TEXT"),
        ("mark_relations", "TEXT"),
        ("mark_at", "INTEGER"),
        ("mark_attempts", "INTEGER NOT NULL DEFAULT 0"),
        ("mark_last_error", "TEXT"),
    ] {
        if !has_column(conn, "memories", col)? {
            conn.execute_batch(&format!("ALTER TABLE memories ADD COLUMN {col} {decl}"))?;
        }
    }
    // 部分索引：普通日常行（绝大多数）不占索引项，flush 只扫带标记的那一小撮。
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memories_marked
           ON memories(mark_at) WHERE mark IS NOT NULL;",
    )?;

    // 手动编辑的待同步队列。同样只给那一小撮建索引；正常 ETL 的查询都带
    // `manual_edit_at IS NULL`，不会用到它。
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memories_manual_edit
           ON memories(manual_edit_at)
           WHERE tier = 'daily' AND mark IS NULL AND manual_edit_at IS NOT NULL;",
    )?;

    // ── 日常记忆保留期收紧（2026-11-30）──
    //
    // 默认档从 15 天改成 7 天。只迁移**仍停在旧默认 15** 的库；手动选过 60
    // （「强」）的保留不动。一次性标记保证只跑一次——之后用户在面板里重新
    // 选 15 是明确的选择，不能被启动迁移再改回去。
    const RETENTION_KEY: &str = "daily_retention_days";
    const RETENTION_TIGHTENED_KEY: &str = "daily_retention_tightened_at";
    if get_meta(conn, RETENTION_TIGHTENED_KEY)?.is_none() {
        if get_meta(conn, RETENTION_KEY)?.and_then(|s| s.parse::<i64>().ok()) == Some(15) {
            set_meta(conn, RETENTION_KEY, "7")?;
        }
        set_meta(conn, RETENTION_TIGHTENED_KEY, &now_ms().to_string())?;
    }

    // ── 热/冷锚点（2026-11-11）──
    //
    // `last_evidence_at` 是「新证据时钟」：日常记忆合并进来、更正传播进来时写 now；
    // 去重合并**不写**，只取两条里更晚的那个。`last_active_at` 是生成列——
    // max(召回, 新证据, 创建)。热集/冷区/寿命都只认这一个锚点，不再看 `updated_at`。
    //
    // 老库补列时把深度条目的证据时间反推成 `created_at`：它们本来就是在那时从
    // 日常记忆沉淀下来的。之后由 ETL / 更正 / 召回各自推进。
    if !has_column(conn, "memories", "last_evidence_at")? {
        conn.execute_batch("ALTER TABLE memories ADD COLUMN last_evidence_at INTEGER")?;
        conn.execute_batch(
            "UPDATE memories SET last_evidence_at = created_at
              WHERE tier = 'deep' AND last_evidence_at IS NULL",
        )?;
    }
    // 生成列必须在 `last_evidence_at` 补出来之后再建。VIRTUAL 不占行空间，
    // 旧库也可以 `ALTER TABLE ADD COLUMN`（STORED 不允许）。
    if !has_column(conn, "memories", "last_active_at")? {
        conn.execute_batch(
            "ALTER TABLE memories ADD COLUMN last_active_at INTEGER GENERATED ALWAYS AS (
                 max(coalesce(last_recalled_at, 0), coalesce(last_evidence_at, 0), created_at)
             ) VIRTUAL",
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memories_active_at
           ON memories(tier, status, kind, last_active_at DESC);",
    )?;

    // ── 冷区关键词索引（2026-11-11）──
    //
    // 只索引 active 深度 chunk：fact 永远在热集，不需要关键词捞回；daily 有自己
    // 的注入预算，也不该混进深度召回。trigram 让中文按 3 字片段匹配；2 字查询
    // 在 `memory.rs` 里走 LIKE 回退（trigram 建不出 2 字 token）。
    //
    // 用独立 FTS 表而不是 external content：external content 没有 WHERE，
    // 会把 daily 和 fact 一起索引进去，查的时候还得每次 JOIN 过滤。
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
             memory_id UNINDEXED,
             content,
             tokenize = 'trigram'
         );

         CREATE TRIGGER IF NOT EXISTS memories_fts_ai
         AFTER INSERT ON memories
         WHEN new.tier = 'deep' AND new.status = 'active' AND new.kind = 'chunk'
         BEGIN
             INSERT INTO memory_fts(memory_id, content) VALUES (new.id, new.content);
         END;

         CREATE TRIGGER IF NOT EXISTS memories_fts_au
         AFTER UPDATE OF content, tier, status, kind ON memories
         BEGIN
             DELETE FROM memory_fts WHERE memory_id = old.id;
             INSERT INTO memory_fts(memory_id, content)
             SELECT new.id, new.content
              WHERE new.tier = 'deep' AND new.status = 'active' AND new.kind = 'chunk';
         END;

         CREATE TRIGGER IF NOT EXISTS memories_fts_ad
         AFTER DELETE ON memories
         BEGIN
             DELETE FROM memory_fts WHERE memory_id = old.id;
         END;",
    )?;
    // 第一次建表（或 FTS 被清空）时，把现有 active deep chunk 灌进去。
    // 之后全靠触发器；不再每次启动扫一遍全表。
    let fts_count: i64 = conn.query_row("SELECT COUNT(*) FROM memory_fts", [], |r| r.get(0))?;
    if fts_count == 0 {
        conn.execute(
            "INSERT INTO memory_fts(memory_id, content)
             SELECT id, content FROM memories
              WHERE tier = 'deep' AND status = 'active' AND kind = 'chunk'",
            [],
        )?;
    }

    // embedding 接入点后来才有 `kind`（内置模型这一版）。老表补一列，默认
    // `cloud`——把已有配置误判成「内置」会让它悄悄改用本地小模型，向量也跟着
    // 整套作废；宁可当云端的处理。
    if !has_column(conn, "embedding_endpoints", "kind")? {
        conn.execute_batch(
            "ALTER TABLE embedding_endpoints ADD COLUMN kind TEXT NOT NULL DEFAULT 'cloud'",
        )?;
    }

    if !has_column(conn, "session_summaries", "imported_at")? {
        conn.execute_batch("ALTER TABLE session_summaries ADD COLUMN imported_at INTEGER")?;
    }

    // ── 锚点改取「最近一条用户消息」（2026-11-06）──
    //
    // 同一天早些时候的版本先按「最后一条消息」补过一轮锚点。列已经存在，
    // `source_message_is_new` 不会再触发，所以另记一个标记，把老账按新判据重翻一遍
    // ——否则那些记忆永远停在 AI 回复上，用户点了还是觉得没定位到自己说的话。
    // 放在这里而不是第一次回填那儿：这条 UPDATE 会读 `from_summary`，而老库的
    // 那一列要到上面向量迁移那一段才补出来。
    if get_meta(conn, MEMORY_ANCHOR_USER_KEY)?.is_none() {
        // 列是这次刚补出来的话，上面那次回填已经按新判据做过了，不用再覆盖。
        if !source_message_is_new {
            backfill_source_message(conn, false)?;
        }
        set_meta(conn, MEMORY_ANCHOR_USER_KEY, &now_ms().to_string())?;
    }

    // ── 记忆来源文本（2026-11-11）──
    //
    // 更正传播要把深度正文里的旧说法**替换**掉，而不是再拼一句新的。旧说法就是
    // 这条日常上次沉淀进深度条目时的原文；老库的链接没有存，补列时按当前日常
    // 内容回填一次。只回填 `corrected = 0` 的行：`corrected = 1` 的当前内容可能
    // 已经是更正后的说法，拿它当原文会把新说法当成旧的替换掉。回填不到的行
    // 留 NULL，传播时走「老链接」兜底（supersede 旧条目、新建一条）。
    if !has_column(conn, "memory_links", "source_text")? {
        conn.execute_batch("ALTER TABLE memory_links ADD COLUMN source_text TEXT")?;
        conn.execute(
            "UPDATE memory_links
                SET source_text = (SELECT m.content FROM memories m WHERE m.id = memory_links.daily_id)
              WHERE EXISTS (
                    SELECT 1 FROM memories m
                     WHERE m.id = memory_links.daily_id AND m.corrected = 0
              )",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memory_links_deep ON memory_links(deep_id)",
    )?;

    // 索引要在列补出来之后再建（理由同 `sessions.project_id`）。
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memories_tier ON memories(tier, status, updated_at DESC);
         CREATE INDEX IF NOT EXISTS idx_memories_pending ON memories(tier, promoted_at);",
    )?;

    // ── 日常记忆入口过滤与增量游标（2026-11-19）──
    //
    // 入口过滤上线那一刻盖一个时间戳：比它老的、还没被做梦处理过的普通日常，
    // 正常 ETL 不再顺手带走（用户选的 C 档，旧数据不自动删，要么手动清、
    // 要么点「开始回填」）。这个键只写一次。
    if get_meta(conn, DAILY_ADMISSION_SINCE_KEY)?.is_none() {
        set_meta(conn, DAILY_ADMISSION_SINCE_KEY, &now_ms().to_string())?;
    }
    // 已有会话的游标一次性指到各自最后一条消息：升级后不回头重抽历史。
    // 新库没有消息，循环是空跑；标记键保证只做一次。
    if get_meta(conn, ORGANIZE_CURSOR_INIT_KEY)?.is_none() {
        init_organize_cursors(conn)?;
        set_meta(conn, ORGANIZE_CURSOR_INIT_KEY, &now_ms().to_string())?;
    }

    // ── add 事实改走日常层（2026-12-04）──
    //
    // 以前模型打 `add` 会落一条带标记的承运行：做梦关着时它一直藏在面板外，
    // 面板上也看不见、改不了。现在 `add` 落成普通的 `kind = fact` 日常行，跟着
    // 做梦一起晋升。老库里还没被 flush 消化掉的 add 承运行按同一形状转过去。
    //
    // `mark_relations` **保留**：那些关联是模型当时给出的，晋升时会照常核对快照
    // 补边（见 `deep::dream::etl_once`）。`mark_at` 等处理状态清掉，它不再是待办。
    if get_meta(conn, ADD_FACT_DAILY_KEY)?.is_none() {
        conn.execute(
            "UPDATE memories
                SET kind = 'fact', mark = NULL, mark_target_id = NULL,
                    mark_target_snapshot = NULL, mark_at = NULL,
                    mark_attempts = 0, mark_last_error = NULL
              WHERE tier = 'daily' AND mark = 'add'",
            [],
        )?;
        set_meta(conn, ADD_FACT_DAILY_KEY, &now_ms().to_string())?;
    }

    Ok(())
}

/// 把老的单项目 `subagents` 迁移成「独立定义 + 多对多应用」。
///
/// SQLite 改不了 `NOT NULL` / `UNIQUE(project_id, name)` 这两条约束，所以整表
/// 重建。旧行先全部读进内存——`DROP TABLE` 之后 `project_id` 就没了。名称在
/// 插入前完成全局去重，否则新表的 `UNIQUE(name)` 会让迁移直接失败。
fn migrate_subagents_to_m2m(conn: &Connection) -> Result<()> {
    struct OldRow {
        id: String,
        project_id: String,
        name: String,
        purpose: String,
        endpoint_id: Option<String>,
        model: Option<String>,
        tools_json: String,
        mode_ceiling: String,
        background_ok: i64,
        read_project_docs: i64,
        enabled: i64,
        created_at: i64,
        updated_at: i64,
    }

    let rows: Vec<OldRow> = {
        let mut stmt = conn.prepare(
            "SELECT id, project_id, name, purpose, endpoint_id, model, tools_json,
                    mode_ceiling, background_ok, read_project_docs, enabled,
                    created_at, updated_at
             FROM subagents ORDER BY created_at ASC, id ASC",
        )?;
        let mut query = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = query.next()? {
            out.push(OldRow {
                id: r.get(0)?,
                project_id: r.get(1)?,
                name: r.get(2)?,
                purpose: r.get(3)?,
                endpoint_id: r.get(4)?,
                model: r.get(5)?,
                tools_json: r.get(6)?,
                mode_ceiling: r.get(7)?,
                background_ok: r.get(8)?,
                read_project_docs: r.get(9)?,
                enabled: r.get(10)?,
                created_at: r.get(11)?,
                updated_at: r.get(12)?,
            });
        }
        out
    };

    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DROP TABLE IF EXISTS subagents_new;
         CREATE TABLE subagents_new (
             id                TEXT PRIMARY KEY,
             name              TEXT NOT NULL UNIQUE,
             purpose           TEXT NOT NULL,
             endpoint_id       TEXT,
             model             TEXT,
             tools_json        TEXT NOT NULL,
             mode_ceiling      TEXT NOT NULL,
             background_ok     INTEGER NOT NULL DEFAULT 0,
             read_project_docs INTEGER NOT NULL DEFAULT 1,
             enabled           INTEGER NOT NULL DEFAULT 1,
             created_at        INTEGER NOT NULL,
             updated_at        INTEGER NOT NULL
         );",
    )?;

    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut renamed = 0usize;
    for row in &rows {
        let name = unique_subagent_name(&row.name, &mut used);
        if name != row.name {
            renamed += 1;
        }
        tx.execute(
            "INSERT INTO subagents_new
               (id, name, purpose, endpoint_id, model, tools_json, mode_ceiling,
                background_ok, read_project_docs, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                row.id,
                name,
                row.purpose,
                row.endpoint_id,
                row.model,
                row.tools_json,
                row.mode_ceiling,
                row.background_ok,
                row.read_project_docs,
                row.enabled,
                row.created_at,
                row.updated_at,
            ],
        )?;
        // 老数据里如果项目行已经不在了（理论上不该有），不制造指向空行的
        // 「未知项目」幽灵关联：定义保留，关系留空。
        let project_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
            params![row.project_id],
            |r| r.get(0),
        )?;
        if project_exists {
            tx.execute(
                "INSERT OR IGNORE INTO subagent_projects (subagent_id, project_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![row.id, row.project_id, row.created_at],
            )?;
        }
    }

    tx.execute_batch(
        "DROP TABLE subagents;
         ALTER TABLE subagents_new RENAME TO subagents;
         CREATE INDEX IF NOT EXISTS idx_subagents_created ON subagents(created_at);",
    )?;
    tx.commit()?;

    if renamed > 0 {
        eprintln!("[db] 子 Agent 名称全局唯一化：改了 {renamed} 条重名定义");
    }
    Ok(())
}

/// 迁移时给重名定义找确定性后缀：先到先得，后来者加「 2」「 3」…，仍是
/// ≤40 字（和 `defs::clean_name` 的约定一致）。
fn unique_subagent_name(raw: &str, used: &mut std::collections::HashSet<String>) -> String {
    fn cut(s: &str, max: usize) -> String {
        s.chars().take(max).collect()
    }
    let trimmed = raw.trim();
    let base = if trimmed.is_empty() { "子 Agent" } else { trimmed };
    let first = cut(base, 40);
    if used.insert(first.clone()) {
        return first;
    }
    let mut n = 2u32;
    loop {
        let suffix = format!(" {n}");
        let keep = 40usize.saturating_sub(suffix.chars().count());
        let candidate = format!("{}{}", cut(base, keep), suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// 给升级上来的日常记忆补一次「来源消息」锚点。
///
/// 新记忆在抽取时会把当时最近的一条用户消息记进 `source_message_id`
/// （`commands::organize_once`）。老行写在这一列存在之前，没存过——但时间是现成的：
/// `memories.created_at` 就是这条记忆被抽出来（入库）的那一刻，同一个会话里
/// `created_at <= memories.created_at` 的最近一条用户消息，正是当时会记下的锚点；
/// 一条用户消息都没有才退回最后一条消息（和抽取那边的判据一致）。
///
/// 这仍然不是「这句话出自哪条」——抽取本来就是按整段对话做的，模型没回报出处。
/// 它给的是「它是什么时候被记住的」，比让老记忆只能打开会话有用。
///
/// 推不出来的保持 NULL：来源会话删了、消息被 `/clear` 了、或者本来就没有来源会话。
///
/// `only_missing = false` 用于「上一版已经按旧判据补过一轮」的库：把非空锚点也
/// 按新判据重算一遍。用户导入的会话摘要（`from_summary = 1`）除外——它的锚点是
/// 压缩水位线（`upto_message_id`），按时间反推会指到摘要之后的消息上。
fn backfill_source_message(conn: &Connection, only_missing: bool) -> Result<()> {
    let missing = if only_missing {
        "AND source_message_id IS NULL"
    } else {
        "AND from_summary = 0"
    };
    conn.execute(
        &format!(
            "UPDATE memories
                SET source_message_id = COALESCE(
                    (SELECT m.id FROM messages m
                      WHERE m.session_id = memories.source_session_id
                        AND m.role = 'user'
                        AND m.created_at <= memories.created_at
                      ORDER BY m.created_at DESC, m.rowid DESC
                      LIMIT 1),
                    (SELECT m.id FROM messages m
                      WHERE m.session_id = memories.source_session_id
                        AND m.created_at <= memories.created_at
                      ORDER BY m.created_at DESC, m.rowid DESC
                      LIMIT 1)
                )
              WHERE tier = 'daily'
                AND source_session_id IS NOT NULL
                {missing}"
        ),
        [],
    )?;
    Ok(())
}

/// 给**升级上来的库**补一次「这条记忆是从工具看过的东西里来的」标记。
///
/// ## 为什么非补不可
/// 判据（`memory::mentions_tool_tokens`）是在**写入时**打标的——新抽出来的记忆、
/// 用户当场纠正过的记忆，各有一次被标上的机会。可老库里的那些行写在这套机制
/// **存在之前**，默认 0。这个洞漏的恰恰就是**库里已经躺着**的那一条：从工具
/// 看过的目录里抽出的工作目录路径，跨会话一直往提示词里送。不翻这笔老账，洞就
/// 只对新记忆关上，用户手里那条照样漏。
///
/// ## 判据是同一份，不是「看着差不多」
/// 收词用 `memory::tool_touched_tokens`（只从**真跑过工具**的那些轮次里收），比对用
/// `memory::mentions_tool_tokens`——和 `commands::organize_once` 写新记忆时一字不差。
/// 这里刻意不另写一套：两处判据一旦分叉，封存和不封存就会各说各话，而这种分叉
/// 只会在用户的库上显形。
///
/// ## 这一层往 `memory` 伸了手
/// 平时是反过来的（`memory` 调 `db`）。这里破例，还是为了「判据只有一份」——
/// 把收词和比对抄一份过来，两份迟早分叉。迁移本身也确实是存储层该自己做完的事：
/// 它得知道自己迁的这一列是什么意思。
///
/// ## 方向
/// 只把 0 改成 1，绝不改回去。跟列默认值那段是同一个取捨：多标一条的代价是
/// 「关掉深度AI 时这条记忆暂时不参与对话」（开回来就恢复），少标一条的代价是把
/// 用户盘上的路径报给了一个他以为已经关掉的 AI。
///
/// ## 只跑一次
/// 由 `migrate` 在**这一列刚补出来**的那一次启动里调用。之后每次启动再用同样的
/// 判据扫一遍也不会错，只是白扫；而且那时用户可能已经**主动删掉**了某条记忆——
/// 记忆表的删除是硬删，翻旧账没必要也不该把删过的东西再"想起来"。
fn backfill_from_tools(conn: &Connection) -> Result<()> {
    // 1. 从全库的消息里收一遍「工具碰过什么」。
    //    只读有轨迹的那些行：抄件（正文里提到了路径、却没有轨迹）不算证据，
    //    这条规矩和 `memory::tool_touched_tokens` 自己的一致。
    let history: Vec<Message> = {
        let mut stmt = conn.prepare(
            "SELECT role, content, tools_json FROM messages
             WHERE tools_json IS NOT NULL AND tools_json <> ''",
        )?;
        stmt.query_map([], |r| {
            let tools_json: String = r.get(2)?;
            Ok(Message {
                // 这几个字段只有界面和落库用得上，判据一个都不看
                id: String::new(),
                session_id: String::new(),
                role: r.get(0)?,
                content: r.get(1)?,
                model: None,
                endpoint_label: None,
                model_label: None,
                thinking: None,
                stats: None,
                tools: serde_json::from_str(&tools_json).ok(),
                segments: None,
                turn_meta: None,
                notice: None,
                images: Vec::new(),
                files: Vec::new(),
                audios: Vec::new(),
                created_at: 0,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
    };

    let tainted = crate::memory::tool_touched_tokens(&history);
    if tainted.is_empty() {
        // 老用户从没用过深度AI（或者痕迹都被清掉了）——没有可对的东西，什么都不做
        return Ok(());
    }

    let candidates: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, content FROM memories WHERE tier = 'daily' AND from_tools = 0",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };

    let mut marked = 0usize;
    for (id, content) in candidates {
        if crate::memory::mentions_tool_tokens(&content, &tainted) {
            conn.execute(
                "UPDATE memories SET from_tools = 1 WHERE id = ?1",
                params![id],
            )?;
            marked += 1;
        }
    }
    if marked > 0 {
        eprintln!("[kivai] 记忆迁移：{marked} 条日常记忆被标为「来自工具看过的东西」");
    }
    Ok(())
}

// ─────────────────────────── 接入点 ───────────────────────────

/// `settings_json` 写坏/是旧格式时回默认，不让一条坏行把接入点列表带崩。
fn parse_endpoint_settings(raw: &str) -> EndpointSettings {
    serde_json::from_str(raw).unwrap_or_default()
}

/// `models_json` 写坏时回空目录，理由同上。
fn parse_provider_models(raw: &str) -> Vec<ProviderModel> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// 数据库里的接入点行。`api_key_enc` 是 DPAPI 密文，明文从不落库。
pub struct EndpointRow {
    pub id: String,
    pub kind: EndpointKind,
    pub label: String,
    pub base_url: String,
    pub protocol: Protocol,
    pub api_key_enc: Vec<u8>,
    /// 0 = 自动；否则是迁移前用户填的模型上下文窗口（目录查不到时的兜底）。
    pub context_length: u32,
    pub settings: EndpointSettings,
    pub models: Vec<ProviderModel>,
}

impl EndpointRow {
    /// 转成给前端的形状——**丢掉密钥**，只留一个「有没有配过」的布尔
    pub fn to_public(&self) -> Endpoint {
        Endpoint {
            id: self.id.clone(),
            kind: self.kind,
            label: self.label.clone(),
            base_url: self.base_url.clone(),
            protocol: self.protocol,
            has_api_key: !self.api_key_enc.is_empty(),
            context_length: self.context_length,
            settings: self.settings.clone(),
            models: self.models.clone(),
            // 协议原生支持，或随包目录为这家声明了 Chat 思考开关（如 Agnes）。
            thinking_supported: self.protocol.has_native_thinking()
                || crate::provider_catalog::chat_thinking_for(self.protocol, &self.base_url)
                    .is_some(),
        }
    }
}

pub fn upsert_endpoint(
    conn: &Connection,
    id: &str,
    kind: EndpointKind,
    label: &str,
    base_url: &str,
    protocol: Protocol,
    api_key_enc: Option<&[u8]>,
) -> Result<()> {
    match api_key_enc {
        // 传了密钥就更新（可能为空 = 清空）
        Some(key) => conn.execute(
            "INSERT INTO endpoints (id, kind, label, base_url, protocol, api_key_enc, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                 kind = excluded.kind, label = excluded.label,
                 base_url = excluded.base_url, protocol = excluded.protocol,
                 api_key_enc = excluded.api_key_enc",
            params![id, kind.as_str(), label, base_url, protocol.as_str(), key, now_ms()],
        )?,
        // 没传密钥就只改其他字段，保留原密钥（编辑接入点时不重填 Key）
        None => conn.execute(
            "INSERT INTO endpoints (id, kind, label, base_url, protocol, api_key_enc, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, X'', ?6)
             ON CONFLICT(id) DO UPDATE SET
                 kind = excluded.kind, label = excluded.label,
                 base_url = excluded.base_url, protocol = excluded.protocol",
            params![id, kind.as_str(), label, base_url, protocol.as_str(), now_ms()],
        )?,
    };
    Ok(())
}

/// 只列 `models.yml` 里还在的服务商。用户手删配置后，对应的 Key 行仍留在库里
/// （`in_config = 0`），但不该再出现在任何选择器里。
pub fn list_endpoints(conn: &Connection) -> Result<Vec<Endpoint>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, label, base_url, protocol, api_key_enc, context_length, settings_json, \
                models_json \
         FROM endpoints WHERE in_config = 1 ORDER BY created_at",
    )?;
    let rows = stmt.query_map([], endpoint_from_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.to_public());
    }
    Ok(out)
}

pub fn get_endpoint(conn: &Connection, id: &str) -> Result<Option<EndpointRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, label, base_url, protocol, api_key_enc, context_length, settings_json, \
                models_json \
         FROM endpoints WHERE id = ?1",
    )?;
    let row = stmt.query_row(params![id], endpoint_from_row).optional()?;
    Ok(row)
}

fn endpoint_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EndpointRow> {
    Ok(EndpointRow {
        id: r.get(0)?,
        kind: EndpointKind::from_db(&r.get::<_, String>(1)?),
        label: r.get(2)?,
        base_url: r.get(3)?,
        protocol: Protocol::from_str(&r.get::<_, String>(4)?),
        api_key_enc: r.get::<_, Option<Vec<u8>>>(5)?.unwrap_or_default(),
        context_length: u32::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
        settings: parse_endpoint_settings(&r.get::<_, String>(7)?),
        models: parse_provider_models(&r.get::<_, String>(8)?),
    })
}

/// 单独写窗口，不塞进 `upsert_endpoint` 的参数列表。
///
/// 内部还有几处只关心「地址/协议/Key」的 upsert 调用；保持它的签名不变，
/// 就不会为了这次改动把所有测试构造都翻一遍。插入时该列默认 0。
///
/// 现在只剩测试在用（正式流程改为整份 `models.yml` 同步），所以跟着测试编。
#[cfg(test)]
pub fn set_endpoint_context_length(
    conn: &Connection,
    id: &str,
    context_length: u32,
) -> Result<()> {
    conn.execute(
        "UPDATE endpoints SET context_length = ?1 WHERE id = ?2",
        params![context_length as i64, id],
    )?;
    Ok(())
}

/// 单独写协议设置，理由同 `set_endpoint_context_length`：`upsert_endpoint`
/// 的签名保持不动，免得所有只关心地址/协议/Key 的调用方都跟着改。
/// 和它一样，现在只剩测试在用。
#[cfg(test)]
pub fn set_endpoint_settings(
    conn: &Connection,
    id: &str,
    settings: &EndpointSettings,
) -> Result<()> {
    let raw = serde_json::to_string(settings)?;
    conn.execute(
        "UPDATE endpoints SET settings_json = ?1 WHERE id = ?2",
        params![raw, id],
    )?;
    Ok(())
}

/// 写模型目录。单独一条，理由同 `set_endpoint_context_length`。
pub fn set_endpoint_models(
    conn: &Connection,
    id: &str,
    models: &[ProviderModel],
) -> Result<()> {
    let raw = serde_json::to_string(models)?;
    conn.execute(
        "UPDATE endpoints SET models_json = ?1 WHERE id = ?2",
        params![raw, id],
    )?;
    Ok(())
}

/// 标记这一行还在不在 `models.yml` 里。置 0 不删 Key：用户手删配置后
/// 重新加同一个服务商，还能接着用原来那把钥匙。
pub fn set_endpoint_in_config(conn: &Connection, id: &str, in_config: bool) -> Result<()> {
    conn.execute(
        "UPDATE endpoints SET in_config = ?1 WHERE id = ?2",
        params![in_config as i64, id],
    )?;
    Ok(())
}

pub fn delete_endpoint(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM endpoints WHERE id = ?1", params![id])?;
    Ok(())
}

// ─────────────────────────── 联网服务商 ───────────────────────────

/// `web_providers` 的一行。和 [`EndpointRow`] 一样，**明文 Key 不在这里**。
pub struct WebProviderRow {
    pub base_url: String,
    pub api_key_enc: Vec<u8>,
    /// 非空 = Key 引用这个接入点，自己的 `api_key_enc` 不参与解析。
    pub credential_endpoint_id: Option<String>,
    /// 自定义服务商的请求/响应声明。带适配器的服务商为 `None`。
    pub config_json: Option<String>,
}

pub fn get_web_provider(conn: &Connection, id: &str) -> Result<Option<WebProviderRow>> {
    let mut stmt = conn.prepare(
        "SELECT base_url, api_key_enc, credential_endpoint_id, config_json
         FROM web_providers WHERE id = ?1",
    )?;
    let row = stmt
        .query_row(params![id], |r| {
            Ok(WebProviderRow {
                base_url: r.get(0)?,
                api_key_enc: r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default(),
                credential_endpoint_id: r.get(2)?,
                config_json: r.get(3)?,
            })
        })
        .optional()?;
    Ok(row)
}

/// 整行覆盖。调用方负责把「没改的字段」从旧行读出来再传进来——
/// 和接入点的 `upsert_endpoint` 不同，这里不做「传 None 就保留」的猜测：
/// Key 和引用二选一，必须一次说清楚。
/// 重置配置 = 整行删掉，回到「没配过」的状态。正在使用的槽位不会自动换掉，
/// 设置页会照常显示「不可用」，由用户自己另选一个。
pub fn delete_web_provider(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM web_providers WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn upsert_web_provider(
    conn: &Connection,
    id: &str,
    base_url: &str,
    api_key_enc: &[u8],
    credential_endpoint_id: Option<&str>,
    config_json: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO web_providers (id, base_url, api_key_enc, credential_endpoint_id, config_json, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
             base_url = excluded.base_url,
             api_key_enc = excluded.api_key_enc,
             config_json = excluded.config_json,
             credential_endpoint_id = excluded.credential_endpoint_id,
             updated_at = excluded.updated_at",
        params![
            id,
            base_url,
            api_key_enc,
            credential_endpoint_id,
            config_json,
            now_ms()
        ],
    )?;
    Ok(())
}

// MCP 服务器的存取不在这里：配置在数据目录的 `mcp.json` 里，由
// `deep::mcp::config` 自己读写（理由见那个模块头上）。db.rs 依旧不认识 `deep`。

// ─────────────────────────── 会话 ───────────────────────────

/// 新建会话的默认标题。第一句话会自动改掉它——**还叫这个名字**就等于还没说过话。
pub const DEFAULT_SESSION_TITLE: &str = "新会话";

pub fn create_session(
    conn: &Connection,
    project_id: Option<&str>,
    endpoint_id: Option<&str>,
    model: Option<&str>,
) -> Result<Session> {
    let id = new_id();
    let now = now_ms();
    let title = DEFAULT_SESSION_TITLE.to_string();
    conn.execute(
        "INSERT INTO sessions (id, title, project_id, endpoint_id, model, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![id, title, project_id, endpoint_id, model, now],
    )?;
    Ok(Session {
        id,
        title,
        project_id: project_id.map(str::to_string),
        endpoint_id: endpoint_id.map(str::to_string),
        model: model.map(str::to_string),
        thinking_level: ThinkingLevel::Auto,
        pinned: false,
        created_at: now,
        updated_at: now,
    })
}

/// 新建一条**子 Agent 会话**：挂在项目下、由哪条用户会话派出。
///
/// 它和普通会话共用消息、轨迹、统计那几张表，工作目录也走项目目录；区别只有
/// `kind` 和 `parent_session_id`——列表查询按 `kind` 把它挡在用户视野之外。
/// 标题由调用方给（通常带子 Agent 的名字），不要用「新会话」那个默认值，
/// 否则启动清理会把它当成用户忘关的空会话删掉。
pub fn create_subagent_session(
    conn: &Connection,
    project_id: &str,
    parent_session_id: &str,
    title: &str,
    endpoint_id: Option<&str>,
    model: Option<&str>,
) -> Result<Session> {
    let id = new_id();
    let now = now_ms();
    conn.execute(
        "INSERT INTO sessions
            (id, title, project_id, endpoint_id, model, kind, parent_session_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'subagent', ?6, ?7, ?7)",
        params![id, title, project_id, endpoint_id, model, parent_session_id, now],
    )?;
    Ok(Session {
        id,
        title: title.to_string(),
        project_id: Some(project_id.to_string()),
        endpoint_id: endpoint_id.map(str::to_string),
        model: model.map(str::to_string),
        thinking_level: ThinkingLevel::Auto,
        pinned: false,
        created_at: now,
        updated_at: now,
    })
}

/// 正常列表：**归档项目下的会话不在里面**。
///
/// 用 `LEFT JOIN` 而不是 `IN (...)`：未分组会话的 `project_id` 是 NULL，子查询里
/// `NOT IN (NULL)` 会整条变成 NULL，把未分组会话一起漏掉。LEFT JOIN 里它们对应的
/// `p.archived_at` 也是 NULL，正好被 `IS NULL` 收下。
///
/// 会话所属的项目行万一不见了（数据被手改过），LEFT JOIN 同样给 NULL——
/// 会话仍然出现在列表里，不会凭空消失。
///
/// 这里**不**按 `pinned` 排序：置顶只是侧栏的显示顺序，左栏自己在前端排
/// （置顶浮到最上面）。而调用方把 `[0]` 当「最近一条会话」用（启动时打开哪条、
/// 离开项目后切到哪条），后端要是把置顶提到前面，就会打开一条很久没动过的会话。
pub fn list_sessions(conn: &Connection) -> Result<Vec<Session>> {
    let mut stmt = conn.prepare(
        "SELECT s.id, s.title, s.project_id, s.endpoint_id, s.model, s.pinned,
                s.created_at, s.updated_at, s.thinking_level
         FROM sessions s
         LEFT JOIN projects p ON p.id = s.project_id
         WHERE p.archived_at IS NULL AND s.kind = 'chat'
         ORDER BY s.updated_at DESC",
    )?;
    let rows = stmt.query_map([], read_session)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 全部用户会话 id（**包括归档项目**）。只给「这条会话还在不在」这类判断用：
/// 归档只是只读，账还留着；展示走 [`list_sessions`]，那里会滤掉归档项目。
pub fn all_session_ids(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT id FROM sessions WHERE kind = 'chat'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 某个项目下的全部**用户会话**（**包括归档项目**）：给项目栏读记录用。
/// 正常列表用 [`list_sessions`]，那里会把归档项目整个滤掉。
///
/// 子 Agent 的会话（`kind='subagent'`）不在里面：它们是主对话派活时的账，
/// 不该出现在项目的会话列表里。将来要看运行记录，另开一个入口读。
///
/// 和 [`list_sessions`] 一样**不**按 `pinned` 排序：点项目时要打开的是它最近
/// 一条会话（调用方取 `[0]`），置顶只影响左栏里的显示顺序，前端自己排。
pub fn list_sessions_of_project(conn: &Connection, project_id: &str) -> Result<Vec<Session>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, project_id, endpoint_id, model, pinned, created_at, updated_at,
                thinking_level
         FROM sessions WHERE project_id = ?1 AND kind = 'chat'
         ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map(params![project_id], read_session)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn get_session(conn: &Connection, id: &str) -> Result<Option<Session>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, project_id, endpoint_id, model, pinned, created_at, updated_at,
                thinking_level
         FROM sessions WHERE id = ?1",
    )?;
    let row = stmt.query_row(params![id], read_session).optional()?;
    Ok(row)
}

fn read_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        title: r.get(1)?,
        project_id: r.get(2)?,
        endpoint_id: r.get(3)?,
        model: r.get(4)?,
        pinned: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        thinking_level: ThinkingLevel::from_str(&r.get::<_, String>(8)?),
    })
}

/// 这条会话是不是挂在**归档项目**下。
///
/// 会话不存在、或者未分组，都返回 false。判据只有这一条 SQL——发消息、改名、
/// 清空、换模型都问它，别各自再去查一遍 `projects.archived_at`。
pub fn session_is_archived(conn: &Connection, session_id: &str) -> Result<bool> {
    let archived: Option<i64> = conn
        .query_row(
            "SELECT p.archived_at FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?1",
            params![session_id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten();
    Ok(archived.is_some())
}

/// 「工作目录」在 `meta` 表里的键。
///
/// 2026-10-28 起工作目录属于**基础功能**，但键名是历史遗留的 `deep_ai_workspace`，
/// 不跟着改名（老库按这个键读）。定义放在基础层，是因为基础对话也要用它来
/// 找项目说明（见 [`session_root_dir`]）；深度AI 那边引用这里，不另抄一份。
pub const WORKSPACE_META: &str = "deep_ai_workspace";

/// 这条会话的**有效目录**：项目会话用项目目录，未分组会话用设置里的工作目录。
///
/// 只给「读项目说明」这类**不涉及写**的用途（[`crate::project_docs`]）。工具权限
/// 仍然只由 `deep::gate` 判，别拿这个值去放开任何读写。
///
/// 两条和门禁一致的规矩：
///
/// - 项目会话**只认项目目录**：项目行丢了就返回 `None`，绝不回落到设置里的目录；
/// - 递归的「打不开」不在这里判。读文件时自然会失败，调用方按「没有」处理。
pub fn session_root_dir(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT s.project_id, p.path
             FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((project_id, path)) = row else {
        // 会话不存在：调用方会按自己的规矩报错；这里只是没有说明可读。
        return Ok(None);
    };
    if project_id.is_some() {
        return Ok(path);
    }
    Ok(get_meta(conn, WORKSPACE_META)?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

/// 项目会话绑定的项目。未分组会话、项目行丢了都返回 `None`——项目记忆只跟着
/// **真项目**走，不跟着设置里的工作目录走。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProject {
    pub id: String,
    pub name: String,
    pub root: String,
}

/// 读这条会话绑定的项目（id / 名字 / 目录）。判断「要不要读写项目记忆」只认这里，
/// 不用 [`session_root_dir`]：后者在未分组会话里会回落到设置的工作目录。
pub fn session_project_info(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<SessionProject>> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT s.project_id, p.name, p.path
             FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((Some(id), Some(name), Some(root))) = row else {
        return Ok(None);
    };
    let root = root.trim().to_string();
    if root.is_empty() {
        return Ok(None);
    }
    Ok(Some(SessionProject { id, name, root }))
}

/// 项目的目录（不校验可用性）。删项目时用来清理 `.kivai/subagent-results`：
/// 项目行一删，路径就找不回来了，所以要在硬删之前读。
pub fn project_root(conn: &Connection, project_id: &str) -> Result<Option<String>> {
    let path: Option<String> = conn
        .query_row(
            "SELECT path FROM projects WHERE id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(path)
}

/// 硬删一个项目：它的消息、会话、项目行一起走。**不碰磁盘。**
///
/// 归档项目不走这里（归档只能恢复，不能彻底删除，用户 2026-10-22 定的）。
/// 调用方（`deep::project`）负责先确认项目存在且没归档。
///
/// 生产路径走 [`delete_project_data_with_cleanup`]，把工具结果文件交给命令层
/// 在事务提交后删除；这里只给测试用的简化入口。
#[cfg(test)]
pub fn delete_project_data(conn: &Connection, project_id: &str) -> Result<()> {
    delete_project_data_with_cleanup(conn, project_id)?;
    Ok(())
}

/// 删除项目数据，返回需要在事务提交后清理的工具结果文件/会话目录。
pub fn delete_project_data_with_cleanup(
    conn: &Connection,
    project_id: &str,
) -> Result<ToolFileCleanup> {
    let mut cleanup = ToolFileCleanup::default();
    let tx = conn.unchecked_transaction()?;
    let session_ids: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM sessions WHERE project_id = ?1")?;
        let rows = stmt.query_map(params![project_id], |r| r.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    for sid in &session_ids {
        let files = delete_session_tool_rows(&tx, sid)?;
        cleanup.files.extend(files);
        cleanup.session_dirs.push(sid.clone());
    }
    // 摘要没有外键，必须显式跟着会话一起删——**要在删 `sessions` 之前做**，
    // 之后那个子查询就一条都查不到了（和 `session_has_messages` 的规矩一样）。
    tx.execute(
        "DELETE FROM session_summaries WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute(
        "DELETE FROM session_compactions WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute(
        "DELETE FROM session_memory_snapshots WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute(
        "DELETE FROM session_context_appends WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute(
        "DELETE FROM session_section_snapshots WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    // 计划也挂在会话上，同样必须在删 `sessions` 之前清（理由同上）。
    tx.execute(
        "DELETE FROM plans WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute(
        "DELETE FROM messages WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute(
        "DELETE FROM organize_cursors WHERE session_id IN
           (SELECT id FROM sessions WHERE project_id = ?1)",
        params![project_id],
    )?;
    tx.execute("DELETE FROM sessions WHERE project_id = ?1", params![project_id])?;
    // 子 Agent 是独立定义：项目删了只解除它对这个项目的应用，定义本身保留。
    tx.execute(
        "DELETE FROM subagent_projects WHERE project_id = ?1",
        params![project_id],
    )?;
    tx.execute("DELETE FROM projects WHERE id = ?1", params![project_id])?;
    tx.commit()?;
    // 事务结束之后才能回收到磁盘（`incremental_vacuum` 不能在事务里跑）。
    reclaim_space(conn)?;
    Ok(cleanup)
}

pub fn set_session_model(conn: &Connection, id: &str, endpoint_id: &str, model: &str) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET endpoint_id = ?2, model = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, endpoint_id, model, now_ms()],
    )?;
    Ok(())
}

/// 改标题。只在用户没手动改过、且当前还是「新会话」时才由第一句话自动命名。
pub fn rename_session(conn: &Connection, id: &str, title: &str) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET title = ?2 WHERE id = ?1",
        params![id, title],
    )?;
    Ok(())
}

/// 改会话的思考档位。**不动 `updated_at`**：这是偏好，不是一次会话活动；
/// 和置顶同理，改了时间戳会把它在日期分组里的位置也挪掉。
pub fn set_session_thinking(conn: &Connection, id: &str, level: ThinkingLevel) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET thinking_level = ?2 WHERE id = ?1",
        params![id, level.as_str()],
    )?;
    Ok(())
}

/// 只读思考档位，给 `turn::prepare/resume` 用。会话不存在时回 `Auto`。
pub fn get_session_thinking(conn: &Connection, id: &str) -> Result<ThinkingLevel> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT thinking_level FROM sessions WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .map(|s| ThinkingLevel::from_str(&s))
        .unwrap_or(ThinkingLevel::Auto))
}

/// 置顶 / 取消置顶。**不动 `updated_at`**：置顶只改排序，不是会话活动；
/// 改了时间戳会顺带把它在日期分组里的位置也挪掉。
pub fn set_session_pinned(conn: &Connection, id: &str, pinned: bool) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET pinned = ?2 WHERE id = ?1",
        params![id, pinned],
    )?;
    Ok(())
}

pub fn touch_session(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
        params![id, now_ms()],
    )?;
    Ok(())
}

#[cfg(test)]
pub fn delete_session(conn: &Connection, id: &str) -> Result<()> {
    delete_session_with_cleanup(conn, id)?;
    Ok(())
}

/// 删除会话（含子 Agent 会话），返回需要在事务提交后清理的工具结果文件/目录。
pub fn delete_session_with_cleanup(conn: &Connection, id: &str) -> Result<ToolFileCleanup> {
    let mut cleanup = ToolFileCleanup::default();
    let tx = conn.unchecked_transaction()?;
    // 子 Agent 会话是这段对话派出去的账：父会话删了，它们没有归属，一起收掉。
    // 子 Agent 不能再派子 Agent（`BLOCKED_TOOLS`），一层就够。
    let children: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM sessions WHERE parent_session_id = ?1")?;
        let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    for child in &children {
        let files = delete_session_tool_rows(&tx, child)?;
        cleanup.files.extend(files);
        cleanup.session_dirs.push(child.clone());
        tx.execute(
            "DELETE FROM session_summaries WHERE session_id = ?1",
            params![child],
        )?;
        tx.execute(
            "DELETE FROM session_compactions WHERE session_id = ?1",
            params![child],
        )?;
        tx.execute(
            "DELETE FROM session_memory_snapshots WHERE session_id = ?1",
            params![child],
        )?;
        tx.execute(
            "DELETE FROM session_context_appends WHERE session_id = ?1",
            params![child],
        )?;
        tx.execute(
            "DELETE FROM session_section_snapshots WHERE session_id = ?1",
            params![child],
        )?;
        tx.execute("DELETE FROM plans WHERE session_id = ?1", params![child])?;
        tx.execute("DELETE FROM messages WHERE session_id = ?1", params![child])?;
        tx.execute("DELETE FROM organize_cursors WHERE session_id = ?1", params![child])?;
        tx.execute("DELETE FROM media_files WHERE session_id = ?1", params![child])?;
    }
    tx.execute("DELETE FROM sessions WHERE parent_session_id = ?1", params![id])?;

    let files = delete_session_tool_rows(&tx, id)?;
    cleanup.files.extend(files);
    cleanup.session_dirs.push(id.to_string());
    tx.execute("DELETE FROM session_summaries WHERE session_id = ?1", params![id])?;
    tx.execute(
        "DELETE FROM session_compactions WHERE session_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM session_memory_snapshots WHERE session_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM session_context_appends WHERE session_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM session_section_snapshots WHERE session_id = ?1",
        params![id],
    )?;
    tx.execute("DELETE FROM plans WHERE session_id = ?1", params![id])?;
    tx.execute("DELETE FROM messages WHERE session_id = ?1", params![id])?;
    tx.execute("DELETE FROM organize_cursors WHERE session_id = ?1", params![id])?;
    tx.execute("DELETE FROM media_files WHERE session_id = ?1", params![id])?;
    tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
    tx.commit()?;
    // 图片随消息级联删了，把空出来的页还给磁盘。
    reclaim_space(conn)?;
    Ok(cleanup)
}

/// 空子 Agent 会话在启动清扫里要放够多久。
///
/// 建会话和写任务是挨着的（中间只有一次 DB 调用），正常是毫秒级。留一小时是给
/// 崩溃、休眠这类情况兜底，也避免与「刚建好、还没写任务」的正常窗口抢同一行。
const SUBAGENT_BLANK_TTL_MS: i64 = 60 * 60 * 1000;

/// 清掉还没被用过的占位会话，返回被删掉的 id。
///
/// 空会话本来在用户切走时由前端收掉，但**直接关应用**没有「切走」这一步：它会
/// 留在库里，而且 `updated_at` 是建会话那一刻的，往往比别的会话都新——下次启动
/// 就被当成「最近一条」打开，用户看到的是「一进来就开着一条空会话，选别的它也
/// 不消失」。启动时先在这里清一遍，堵在数据的源头。
///
/// 判据是「一条消息都没有」加上下面任一条：
/// - 标题还是默认的（用户自己开的新会话）；
/// - 子 Agent 会话建了一小时以上——`run_child` 现在把建会话放到所有预检之后，
///   但进程在「建好」和「写任务」之间崩溃仍会留下残骸，这里兜底。
///
/// 归档项目下的是只读记录，不碰；置顶过的也不碰。
#[cfg(test)]
pub fn discard_blank_sessions(conn: &Connection) -> Result<Vec<String>> {
    Ok(discard_blank_sessions_with_cleanup(conn)?.0)
}

/// 同 [`discard_blank_sessions`]，额外返回要清理的工具结果文件/会话目录。
pub fn discard_blank_sessions_with_cleanup(
    conn: &Connection,
) -> Result<(Vec<String>, ToolFileCleanup)> {
    let ids = {
        let mut stmt = conn.prepare(
            // `pinned = 0`：用户置顶过的空会话是明确要留的，和改过名的草稿一样，
            // 不参与启动清理——否则置顶了下一次启动就没了。
            "SELECT s.id
             FROM sessions s
             LEFT JOIN projects p ON p.id = s.project_id
             WHERE (s.title = ?1
                    OR (s.kind = 'subagent' AND s.created_at < ?2))
               AND s.pinned = 0
               AND p.archived_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id)",
        )?;
        let rows = stmt.query_map(
            params![DEFAULT_SESSION_TITLE, now_ms() - SUBAGENT_BLANK_TTL_MS],
            |r| r.get::<_, String>(0),
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut cleanup = ToolFileCleanup::default();
    for id in &ids {
        let c = delete_session_with_cleanup(conn, id)?;
        cleanup.files.extend(c.files);
        cleanup.session_dirs.extend(c.session_dirs);
    }
    Ok((ids, cleanup))
}

// ─────────────────────────── 消息 ───────────────────────────

/// `messages.tools_json` 里每条 diff 最多留多少字节。
///
/// 实时事件里的 diff 仍然完整（一次调用 48 KB）；这里只压**落库**的那一份。
/// diff 只给人看、不回放给模型，长会话里几十次写文件足以把库和加载时间拖大。
const STORED_DIFF_BYTES: usize = 12 * 1024;

/// 把工具轨迹序列化进库，超长的 diff 只留开头。
fn tools_json_for_storage(tools: &[ToolTrace]) -> String {
    let mut stored = tools.to_vec();
    for trace in &mut stored {
        let Some(diff) = &mut trace.diff else {
            continue;
        };
        if diff.len() <= STORED_DIFF_BYTES {
            continue;
        }
        let mut end = STORED_DIFF_BYTES;
        while end > 0 && !diff.is_char_boundary(end) {
            end -= 1;
        }
        let mut cut = diff[..end].to_string();
        cut.push_str(
            "\n……（diff 太长，落库只保留了开头；重新打开会话时只能看到这一段）\n",
        );
        *diff = cut;
    }
    serde_json::to_string(&stored).unwrap_or_default()
}

pub fn append_message(
    conn: &Connection,
    session_id: &str,
    role: &str,
    content: &str,
    thinking: Option<&str>,
    stats: Option<&GenStats>,
    tools: Option<&[ToolTrace]>,
) -> Result<Message> {
    append_message_with_model(
        conn, session_id, role, content, thinking, stats, tools, None, None, None, None, None,
        None,
    )
}

/// 后台子 Agent / 外部任务的通知消息：正文照旧给模型和回放看，另外记一份
/// 给人看的结构化摘要（见 [`crate::domain::NoticeMeta`]）。
pub fn append_notice_message(
    conn: &Connection,
    session_id: &str,
    role: &str,
    content: &str,
    notice: &crate::domain::NoticeMeta,
) -> Result<Message> {
    append_message_with_model(
        conn,
        session_id,
        role,
        content,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(notice),
    )
}

/// 和 [`append_message`] 一样，额外记下生成这条回复的模型名、显示名和接入点名。
///
/// 助手消息走这一条；用户消息用前者就行。三项都单独一列而不是塞进 `stats_json`：
/// 统计可以没有（服务商不报 token），但「这条是谁答的」不该跟着一起消失。
/// 接入点名和显示名存成快照：用户改过名字或直接删掉之后，历史回答照样能说出
/// 「当时用的是哪一个、叫什么」。
pub fn append_message_with_model(
    conn: &Connection,
    session_id: &str,
    role: &str,
    content: &str,
    thinking: Option<&str>,
    stats: Option<&GenStats>,
    tools: Option<&[ToolTrace]>,
    segments: Option<&[crate::domain::MessageSegment]>,
    model: Option<&str>,
    endpoint_label: Option<&str>,
    model_label: Option<&str>,
    turn_meta: Option<&TurnMeta>,
    notice: Option<&crate::domain::NoticeMeta>,
) -> Result<Message> {
    let id = new_id();
    let now = now_ms();
    let stats_json = stats.map(|s| serde_json::to_string(s).unwrap_or_default());
    // 空思考过程存 NULL 而不是空串，省得界面上要区分「没思考」和「思考了个空」
    let thinking = thinking.filter(|t| !t.trim().is_empty());
    // 同上：没有工具轨迹就存 NULL。空数组和「没有」对界面是一回事，
    // 但存成 `[]` 会让「这一轮是不是深度AI 跑的」这个判断变得含糊。
    let tools = tools.filter(|t| !t.is_empty());
    let tools_json = tools.map(tools_json_for_storage);
    // 段落也是「没有就 NULL」：存 `[]` 会让界面以为有结构可排，其实是空的。
    let segments = segments.filter(|s| !s.is_empty());
    let segments_json = segments.map(|s| serde_json::to_string(s).unwrap_or_default());
    let turn_meta_json = turn_meta.map(|m| serde_json::to_string(m).unwrap_or_default());
    let notice_json = notice.map(|n| serde_json::to_string(n).unwrap_or_default());
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    let endpoint_label = endpoint_label.map(str::trim).filter(|l| !l.is_empty());
    let model_label = model_label.map(str::trim).filter(|l| !l.is_empty());
    conn.execute(
        "INSERT INTO messages (id, session_id, role, content, thinking, stats_json, tools_json, segments_json, turn_meta_json, model, endpoint_label, model_label, created_at, notice_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![id, session_id, role, content, thinking, stats_json, tools_json, segments_json, turn_meta_json, model, endpoint_label, model_label, now, notice_json],
    )?;
    Ok(Message {
        id,
        session_id: session_id.to_string(),
        role: role.to_string(),
        content: content.to_string(),
        model: model.map(str::to_string),
        endpoint_label: endpoint_label.map(str::to_string),
        model_label: model_label.map(str::to_string),
        thinking: thinking.map(str::to_string),
        stats: stats.cloned(),
        tools: tools.map(<[ToolTrace]>::to_vec),
        segments: segments.map(<[crate::domain::MessageSegment]>::to_vec),
        turn_meta: turn_meta.cloned(),
        notice: notice.cloned(),
        // 工具图片由调用方在正文落库之后单独插（见 `append_message_images`）：
        // 这条函数不知道这一轮取了哪些图，也不该多一个只为深度AI 用的参数。
        images: Vec::new(),
        // 用户附件同理，见 `append_message_files` / `append_message_audios`。
        files: Vec::new(),
        audios: Vec::new(),
        created_at: now,
    })
}

/// 这条消息还在不在（而且确实属于这个会话）。压缩落库前拿它核对水位线。
pub fn message_exists(conn: &Connection, session_id: &str, message_id: &str) -> Result<bool> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1 AND session_id = ?2)",
        params![message_id, session_id],
        |r| r.get(0),
    )?;
    Ok(exists != 0)
}

/// 一条消息属于哪个会话（回退重拼 system prompt 时用它找回冻结分段基线）。
pub fn message_session_id(conn: &Connection, message_id: &str) -> Result<Option<String>> {
    let sid: Option<String> = conn
        .query_row(
            "SELECT session_id FROM messages WHERE id = ?1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(sid)
}

/// 水位线消息的 `(created_at, 覆盖条数)`：覆盖条数是按 `(created_at, rowid)`
/// 排到这条消息为止（含）的数量，和 `list_messages` 的排序一致。
pub fn message_watermark(
    conn: &Connection,
    session_id: &str,
    message_id: &str,
) -> Result<Option<(i64, i64)>> {
    let row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT created_at, rowid FROM messages WHERE id = ?1 AND session_id = ?2",
            params![message_id, session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((created_at, rowid)) = row else {
        return Ok(None);
    };
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM messages
          WHERE session_id = ?1
            AND (created_at < ?2 OR (created_at = ?2 AND rowid <= ?3))",
        params![session_id, created_at, rowid],
        |r| r.get(0),
    )?;
    Ok(Some((created_at, count)))
}

/// 从最近一条用户消息之后，这个会话里已经回灌了几条子 Agent 通知。
///
/// 自动续聊的上限（「同一句话最多续 3 轮」）就用它数：用户每说一句，计数清零；
/// 之后每完成一个子 Agent 就多一条 `subagent` 消息。统计不落新表——消息本身就是
/// 账本，重启后照样数得对。
///
/// 按 rowid 而不是 `created_at` 切：同一毫秒里落的消息在时间上分不出先后，
/// rowid 是插入顺序的真相（`list_messages` 的排序也是这两者一起用）。
pub fn subagent_notices_since_last_user(conn: &Connection, session_id: &str) -> Result<i64> {
    let count = conn.query_row(
        "SELECT COUNT(*) FROM messages
          WHERE session_id = ?1 AND role = 'subagent'
            AND rowid > (SELECT COALESCE(MAX(rowid), 0) FROM messages
                          WHERE session_id = ?1 AND role = 'user')",
        params![session_id],
        |r| r.get(0),
    )?;
    Ok(count)
}

/// 上一条用户消息，**排除指定的这一条**。
///
/// 用户消息现在在发送入口就落库了（排队/自动压缩之前，见
/// [`crate::turn::save_user_message`]），所以 `turn::prepare` 里那句「把上一轮
/// 用户消息拼进追问召回」不能再取 `last_user_message`——那会取到这一轮自己，
/// 查询文本变成「自己 + 自己」。按 rowid 排而不是 `created_at`：同一毫秒内的
/// 两条消息靠 `created_at` 分不出先后，rowid 才是插入顺序。
pub fn previous_user_message(
    conn: &Connection,
    session_id: &str,
    current_id: &str,
) -> Result<Option<String>> {
    let content = conn
        .query_row(
            "SELECT content FROM messages
              WHERE session_id = ?1 AND role = 'user'
                AND rowid < (SELECT rowid FROM messages WHERE session_id = ?1 AND id = ?2)
              ORDER BY rowid DESC
              LIMIT 1",
            params![session_id, current_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    Ok(content)
}

/// 会话里最新一条消息的 id（按插入顺序，不按时间戳：同一毫秒靠 rowid 分先后）。
///
/// 卡片确认这一轮没有新的用户消息，但工具回放仍需要一个锚点。用当前最后一条
/// 消息当锚点，回放会插在它后面——正好是这一轮回答之前的位置。
pub fn latest_message_id(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT id FROM messages WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn list_messages(conn: &Connection, session_id: &str) -> Result<Vec<Message>> {
    let mut out = read_messages(
        conn,
        "SELECT id, session_id, role, content, thinking, stats_json, tools_json, segments_json, turn_meta_json, model, endpoint_label, model_label, created_at, notice_json
         FROM messages WHERE session_id = ?1 ORDER BY created_at ASC, rowid ASC",
        params![session_id],
    )?;
    attach_message_images(conn, session_id, &mut out)?;
    attach_message_files(conn, session_id, &mut out)?;
    attach_message_audios(conn, session_id, &mut out)?;
    Ok(out)
}

// ─────────────────────────── 工具回放与归档 ───────────────────────────

/// 每个会话最多保留几段**未完成**的工具链。
///
/// 不是越大越好：用户连着失败几次之后，旧链对「接着做」的价值已经很低。
/// 8 段足够覆盖「反复断网/停止」。已完成的归档行不受这个数限制，只受原始
/// 结果文件配额和保留期约束（结果文件被淘汰时回放记录仍然保留）。
pub const TOOL_TURNS_KEEP: usize = 8;

/// 工具结果保留天数。原始结果文件超过它标记 `evicted_at` 并删磁盘文件；
/// 会话超过它没动静，整条工具归档（含回放记录）一起清掉。
pub const TOOL_ARCHIVE_RETENTION_DAYS: i64 = 30;

/// 一段工具链。`payload` 已按当前格式合成：新路径从 `tool_rounds` 逐轮拼出，
/// 老行直接返回原来的打包 payload。
#[derive(Debug, Clone)]
pub struct ToolTurnRow {
    pub id: String,
    pub anchor_message_id: String,
    /// 未完成 = 被打断/失败留下的。回放分层用它保证「未完成链永远全文」，
    /// 不能降级成元数据。
    pub incomplete: bool,
    pub payload: String,
    /// 与 `payload` 里每个可见轮次按位置对应的 `tool_rounds.seq`。
    /// 老格式 payload 按 `0..轮数` 补齐。
    pub round_seqs: Vec<i64>,
}

/// 一条原始结果文件的索引（路径相对数据目录）。
#[derive(Debug, Clone)]
pub struct ToolResultFileRow {
    pub tool_turn_id: String,
    pub rel_path: String,
    pub original_bytes: i64,
    pub truncated: bool,
    pub evicted_at: Option<i64>,
}

/// 写一轮时随轮一起登记的新原始结果文件。
#[derive(Debug, Clone)]
pub struct NewToolResultFile {
    pub archive_id: String,
    pub rel_path: String,
    pub raw_bytes: i64,
    pub original_bytes: i64,
    pub truncated: bool,
}

/// 删除会话/清空/删项目后，交给命令层在事务提交之后清理的磁盘对象。
#[derive(Debug, Clone, Default)]
pub struct ToolFileCleanup {
    /// 要删的原始结果文件（相对数据目录）。
    pub files: Vec<String>,
    /// 要整目录删掉的会话 id（`tool-results/<session_id>/`）。
    pub session_dirs: Vec<String>,
}

/// 启动清理的结果：删了多少段工具链、哪些原始文件要由磁盘层删掉。
#[derive(Debug, Clone, Default)]
pub struct ToolArchiveCleanup {
    pub removed_turns: usize,
    pub remove_files: Vec<String>,
}

/// 落一段工具链（旧测试/旧调用入口）。新路径走 `ensure_tool_turn` +
/// `append_tool_round` 逐轮写。
#[cfg(test)]
pub fn append_tool_turn(
    conn: &Connection,
    session_id: &str,
    anchor_message_id: &str,
    rounds: &mut Vec<crate::tool_replay::ReplayRound>,
    incomplete: bool,
    overrides: &[crate::tool_replay::ReplayOverride],
) -> Result<()> {
    if rounds.is_empty() {
        return Ok(());
    }
    let id = new_id();
    if !ensure_tool_turn(conn, session_id, anchor_message_id, &id)? {
        return Ok(());
    }
    for (ri, round) in rounds.iter_mut().enumerate() {
        for (ci, call) in round.calls.iter_mut().enumerate() {
            if call.archive_id.trim().is_empty() {
                call.archive_id = crate::tool_replay::archive_id(&id, ri, ci);
            }
        }
        append_tool_round(conn, session_id, &id, round, &[], overrides, &[])?;
    }
    conn.execute(
        "UPDATE tool_turns SET incomplete = ?2 WHERE id = ?1 AND session_id = ?3",
        params![id, incomplete as i64, session_id],
    )?;
    let _ = prune_incomplete_turns(conn, session_id)?;
    Ok(())
}

/// 占位工具链表头。新路径在开始跑这一轮工具前先写表头（payload 留空），
/// 每完成一个 API 轮再追加一条 `tool_rounds`。会话或锚点消息已经不在时返回
/// `false`，调用方据此跳过这一轮的后续落库。
pub fn ensure_tool_turn(
    conn: &Connection,
    session_id: &str,
    anchor_message_id: &str,
    row_id: &str,
) -> Result<bool> {
    let id = if row_id.trim().is_empty() {
        new_id()
    } else {
        row_id.to_string()
    };
    let tx = conn.unchecked_transaction()?;
    let alive: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sessions s
             JOIN messages m ON m.id = ?2 AND m.session_id = s.id
             WHERE s.id = ?1
         )",
        params![session_id, anchor_message_id],
        |r| r.get(0),
    )?;
    if !alive {
        return Ok(false);
    }
    tx.execute(
        "INSERT OR IGNORE INTO tool_turns
            (id, session_id, anchor_message_id, incomplete, sources, payload, created_at)
         VALUES (?1, ?2, ?3, 1, 0, '', ?4)",
        params![id, session_id, anchor_message_id, now_ms()],
    )?;
    let same: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM tool_turns
              WHERE id = ?1 AND session_id = ?2 AND anchor_message_id = ?3
         )",
        params![id, session_id, anchor_message_id],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(same)
}

/// 追加一个已定稿的 API 轮（含只留元数据的 dropped 调用、冻结替换和随轮
/// 登记的原始结果文件）。返回 `false` 表示表头已经没了（会话/锚点被删）。
pub fn append_tool_round(
    conn: &Connection,
    session_id: &str,
    tool_turn_id: &str,
    round: &crate::tool_replay::ReplayRound,
    dropped: &[crate::tool_replay::ReplayCall],
    overrides: &[crate::tool_replay::ReplayOverride],
    files: &[NewToolResultFile],
) -> Result<bool> {
    if round.calls.is_empty() && dropped.is_empty() && files.is_empty() {
        return Ok(true);
    }
    let payload = crate::tool_replay::encode_round(round, dropped)?;
    let tx = conn.unchecked_transaction()?;
    let alive: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM tool_turns t
             JOIN sessions s ON s.id = t.session_id
             JOIN messages m ON m.id = t.anchor_message_id AND m.session_id = t.session_id
             WHERE t.id = ?1 AND t.session_id = ?2
         )",
        params![tool_turn_id, session_id],
        |r| r.get(0),
    )?;
    if !alive {
        return Ok(false);
    }
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq) + 1, 0) FROM tool_rounds WHERE tool_turn_id = ?1",
        params![tool_turn_id],
        |r| r.get(0),
    )?;
    let now = now_ms();
    tx.execute(
        "INSERT INTO tool_rounds (tool_turn_id, session_id, seq, payload, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![tool_turn_id, session_id, seq, payload, now],
    )?;
    // 来源位掩码：基础路径据此判断有没有「能给它看的归档」。
    let mut mask = crate::tool_replay::sources_mask(std::slice::from_ref(round));
    for call in dropped {
        mask |= match call.source {
            crate::domain::ToolSource::Deep => crate::tool_replay::SOURCE_DEEP,
            crate::domain::ToolSource::Web => crate::tool_replay::SOURCE_WEB,
            crate::domain::ToolSource::Media => crate::tool_replay::SOURCE_MEDIA,
        };
    }
    tx.execute(
        "UPDATE tool_turns SET sources = sources | ?2 WHERE id = ?1",
        params![tool_turn_id, mask],
    )?;

    let live: std::collections::HashSet<&str> = round
        .calls
        .iter()
        .map(|call| call.archive_id.as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    if !overrides.is_empty() && !live.is_empty() {
        let mut stmt = tx.prepare(
            "INSERT OR REPLACE INTO tool_replay_overrides
                (archive_id, session_id, tool_turn_id, replacement, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for o in overrides {
            if live.contains(o.archive_id.as_str()) {
                stmt.execute(params![
                    o.archive_id,
                    session_id,
                    tool_turn_id,
                    o.replacement,
                    now
                ])?;
            }
        }
    }
    for file in files {
        if file.archive_id.trim().is_empty() || file.rel_path.trim().is_empty() {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO tool_result_files
                (archive_id, session_id, tool_turn_id, rel_path, raw_bytes,
                 original_bytes, truncated, created_at, evicted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
            params![
                file.archive_id,
                session_id,
                tool_turn_id,
                file.rel_path,
                file.raw_bytes,
                file.original_bytes,
                file.truncated as i64,
                now,
            ],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// 收尾一段工具链：`complete` 为真时按老规则把会话里所有未完成链标成完成；
/// 一轮工具都没落下来的空表头直接删掉。
pub fn finish_tool_turn(
    conn: &Connection,
    session_id: &str,
    tool_turn_id: &str,
    complete: bool,
) -> Result<()> {
    if complete {
        mark_tool_turns_complete(conn, session_id)?;
    }
    conn.execute(
        "DELETE FROM tool_turns
          WHERE id = ?1 AND session_id = ?2
            AND NOT EXISTS (SELECT 1 FROM tool_rounds WHERE tool_turn_id = ?1)",
        params![tool_turn_id, session_id],
    )?;
    Ok(())
}

/// 每个会话只留最近 `TOOL_TURNS_KEEP` 段未完成链；被删掉的文件相对路径返回给
/// 调用方在事务外删磁盘。
pub fn prune_incomplete_turns(conn: &Connection, session_id: &str) -> Result<Vec<String>> {
    let victims: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM tool_turns
              WHERE session_id = ?1
                AND incomplete = 1
                AND id NOT IN (
                    SELECT id FROM tool_turns
                     WHERE session_id = ?1 AND incomplete = 1
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT ?2
                )",
        )?;
        let rows = stmt.query_map(params![session_id, TOOL_TURNS_KEEP as i64], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    if victims.is_empty() {
        return Ok(Vec::new());
    }
    let tx = conn.unchecked_transaction()?;
    let mut files = Vec::new();
    for id in &victims {
        files.extend(delete_turn_rows(&tx, id)?);
    }
    tx.commit()?;
    Ok(files)
}

/// 一个工具链表头对应的文件 + 轮次 + 替换记录一起删，返回需要删磁盘的文件。
fn delete_turn_rows(conn: &Connection, turn_id: &str) -> Result<Vec<String>> {
    let files: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT rel_path FROM tool_result_files
              WHERE tool_turn_id = ?1 AND evicted_at IS NULL",
        )?;
        let rows = stmt.query_map(params![turn_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    conn.execute(
        "DELETE FROM tool_result_files WHERE tool_turn_id = ?1",
        params![turn_id],
    )?;
    conn.execute(
        "DELETE FROM tool_rounds WHERE tool_turn_id = ?1",
        params![turn_id],
    )?;
    conn.execute(
        "DELETE FROM tool_replay_overrides WHERE tool_turn_id = ?1",
        params![turn_id],
    )?;
    conn.execute("DELETE FROM tool_turns WHERE id = ?1", params![turn_id])?;
    Ok(files)
}

/// 删除一个会话的全部工具归档行，返回要删的原始文件路径。
fn delete_session_tool_rows(conn: &Connection, session_id: &str) -> Result<Vec<String>> {
    let files: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT rel_path FROM tool_result_files
              WHERE session_id = ?1 AND evicted_at IS NULL",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    conn.execute(
        "DELETE FROM tool_result_files WHERE session_id = ?1",
        params![session_id],
    )?;
    conn.execute(
        "DELETE FROM tool_rounds WHERE session_id = ?1",
        params![session_id],
    )?;
    conn.execute(
        "DELETE FROM tool_replay_overrides WHERE session_id = ?1",
        params![session_id],
    )?;
    conn.execute(
        "DELETE FROM tool_turns WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(files)
}

/// 新表用的 payload 读取：某轮工具链的 `tool_rounds` 原始行（可按 `min_seq` 过滤）。
/// 同时返回与可见轮次对应的真实轮序号。
fn load_turn_payload(
    conn: &Connection,
    turn_id: &str,
    legacy_payload: &str,
    min_seq: Option<i64>,
) -> Result<(String, Vec<i64>)> {
    let has_rounds: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tool_rounds WHERE tool_turn_id = ?1)",
        params![turn_id],
        |r| r.get(0),
    )?;
    if !has_rounds {
        let total = crate::tool_replay::payload_round_count(legacy_payload);
        if let Some(skip) = min_seq {
            let skip = skip.max(0) as usize;
            if let Some(trimmed) =
                crate::tool_replay::skip_payload_rounds(legacy_payload, skip)
            {
                let seqs = if skip < total {
                    (skip as i64..total as i64).collect()
                } else {
                    Vec::new()
                };
                return Ok((trimmed, seqs));
            }
        } else if total > 0 {
            return Ok((legacy_payload.to_string(), (0..total as i64).collect()));
        }
        return Ok((legacy_payload.to_string(), Vec::new()));
    }
    let items: Vec<(i64, String)> = {
        let sql = if min_seq.is_some() {
            "SELECT seq, payload FROM tool_rounds
              WHERE tool_turn_id = ?1 AND seq >= ?2
              ORDER BY seq ASC"
        } else {
            "SELECT seq, payload FROM tool_rounds
              WHERE tool_turn_id = ?1
              ORDER BY seq ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(2);
        values.push(&turn_id);
        let min_ref;
        if let Some(min) = min_seq {
            min_ref = min;
            values.push(&min_ref);
        }
        let rows = stmt.query_map(values.as_slice(), |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<(i64, String)>>>()?
    };
    if items.is_empty() {
        return Ok((crate::tool_replay::combine_round_payloads(&[]), Vec::new()));
    }
    Ok(crate::tool_replay::combine_round_payloads_seq(&items))
}

/// 这个会话里的工具链，按发生顺序（旧→新）返回，完成的、未完成的都在。
pub fn tool_turns_for_session(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<ToolTurnRow>> {
    let index: Vec<(String, String, bool, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, anchor_message_id, incomplete, payload
               FROM tool_turns
              WHERE session_id = ?1
              ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, i64>(2)? != 0,
                r.get(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut out = Vec::with_capacity(index.len());
    for (id, anchor_message_id, incomplete, legacy) in index {
        let (payload, round_seqs) = load_turn_payload(conn, &id, &legacy, None)?;
        out.push(ToolTurnRow {
            id,
            anchor_message_id,
            incomplete,
            payload,
            round_seqs,
        });
    }
    Ok(out)
}

/// 和 [`tool_turns_for_session`] 一样，但只返回锚点在 `present` 里的行。
///
/// 自动压缩估算/回放用。摘要游标 `cursor_anchor` 指向水位线那条已经被
/// `apply_summary` 拿掉的消息时，它所属的工具链也要带上，但只取
/// `seq >= cursor_seq` 的剩余轮次。
pub fn tool_turns_for_session_filtered(
    conn: &Connection,
    session_id: &str,
    present: &std::collections::HashSet<String>,
) -> Result<Vec<ToolTurnRow>> {
    tool_turns_for_session_replay(conn, session_id, present, None)
}

/// 带摘要游标的版本。`cursor_anchor = Some((anchor_message_id, next_seq))`
/// 表示水位线锚点链只回放 `seq >= next_seq` 的轮次（旧格式 payload 按轮数跳过）。
pub fn tool_turns_for_session_replay(
    conn: &Connection,
    session_id: &str,
    present: &std::collections::HashSet<String>,
    cursor_anchor: Option<(&str, i64)>,
) -> Result<Vec<ToolTurnRow>> {
    let index: Vec<(String, String, bool)> = {
        let mut stmt = conn.prepare(
            "SELECT id, anchor_message_id, incomplete
               FROM tool_turns
              WHERE session_id = ?1
              ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let wanted: Vec<(String, String, bool)> = index
        .into_iter()
        .filter(|(_, anchor, _)| {
            present.contains(anchor)
                || cursor_anchor.is_some_and(|(cursor, _)| cursor == anchor.as_str())
        })
        .collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }

    let mut payloads: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for chunk in wanted.chunks(400) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, payload FROM tool_turns
              WHERE session_id = ?1 AND id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        values.push(&session_id);
        for (id, _, _) in chunk {
            values.push(id);
        }
        let rows = stmt.query_map(values.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, payload) = row?;
            payloads.insert(id, payload);
        }
    }

    let mut out = Vec::with_capacity(wanted.len());
    for (id, anchor_message_id, incomplete) in wanted {
        let Some(legacy) = payloads.remove(&id) else {
            continue;
        };
        let min_seq = cursor_anchor.and_then(|(anchor, seq)| {
            (anchor == anchor_message_id.as_str()).then_some(seq)
        });
        let (payload, round_seqs) = load_turn_payload(conn, &id, &legacy, min_seq)?;
        out.push(ToolTurnRow {
            id,
            anchor_message_id,
            incomplete,
            payload,
            round_seqs,
        });
    }
    Ok(out)
}

/// 这个会话末尾所有还没被正常完成轮次截断的工具链，按发生顺序返回。
///
/// 生产代码走 [`tool_turns_for_session`]（它要同时看完成/未完成两组）；这个保留给
/// 测试，方便断言「截断之后确实空了」。
#[cfg(test)]
pub fn trailing_incomplete_tool_turns(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<ToolTurnRow>> {
    Ok(tool_turns_for_session(conn, session_id)?
        .into_iter()
        .filter(|row| row.incomplete)
        .collect())
}

/// 一次正常完成的轮次把整条链截断：之后不再回放，但原文留在归档里等取回。
pub fn mark_tool_turns_complete(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE tool_turns SET incomplete = 0
          WHERE session_id = ?1 AND incomplete = 1",
        params![session_id],
    )?;
    Ok(())
}

/// 清空/删会话/删项目时一起删。和摘要、计划同一条路：老库不一定开着外键，
/// 不能指望级联。
#[cfg(test)]
pub fn delete_tool_turns(conn: &Connection, session_id: &str) -> Result<()> {
    delete_session_tool_rows(conn, session_id)?;
    Ok(())
}

/// 这个会话里已经冻结的结果替换：`archive_id -> replacement`。
///
/// 读的时候不筛锚点：掩码可能发生在某条链还“未完成”的时候，而回放计划会先
/// 过滤掉锚点已被摘要带走的行；多读几条短文本不碍事，漏读会让模型看到一份
/// 和上一轮不一样的历史。
pub fn replay_overrides_for_session(
    conn: &Connection,
    session_id: &str,
) -> Result<std::collections::HashMap<String, String>> {
    let mut stmt = conn.prepare(
        "SELECT archive_id, replacement
           FROM tool_replay_overrides
          WHERE session_id = ?1",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?)
}

/// 把一次请求里新发生的替换落库。`(tool_turn_id, override)` 由回放计划给出。
///
/// 用 `INSERT OR REPLACE`：同一个句柄重复写入时，后写的就是这次真正发出去的
/// 文本；正常路径下不会发生，但老库里手动修过数据时也不该整轮失败。
pub fn set_replay_overrides(
    conn: &Connection,
    session_id: &str,
    entries: &[(String, crate::tool_replay::ReplayOverride)],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT OR REPLACE INTO tool_replay_overrides
                (archive_id, session_id, tool_turn_id, replacement, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (tool_turn_id, o) in entries {
            stmt.execute(params![
                o.archive_id,
                session_id,
                tool_turn_id,
                o.replacement,
                now_ms()
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// 登记一条界面专用的原始结果文件（预检索/普通对话的工具输出）。
/// `archive_id` 直接用界面轨迹里的调用 id；`tool_turn_id` 留空，清理时按会话走。
pub fn insert_ui_tool_result_file(
    conn: &Connection,
    session_id: &str,
    file: &NewToolResultFile,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO tool_result_files
            (archive_id, session_id, tool_turn_id, rel_path, raw_bytes,
             original_bytes, truncated, created_at, evicted_at)
         VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, ?7, NULL)",
        params![
            file.archive_id,
            session_id,
            file.rel_path,
            file.raw_bytes,
            file.original_bytes,
            file.truncated as i64,
            now_ms(),
        ],
    )?;
    Ok(())
}

/// 界面工具输出回看：给一条消息找所属会话和它前面那条消息（工具链锚点）。
pub fn message_anchor_for_tool_output(
    conn: &Connection,
    message_id: &str,
) -> Result<Option<(String, String)>> {
    let row: Option<(String, i64, i64)> = conn
        .query_row(
            "SELECT session_id, created_at, rowid FROM messages WHERE id = ?1",
            params![message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((session_id, created_at, rowid)) = row else {
        return Ok(None);
    };
    let prev: Option<String> = conn
        .query_row(
            "SELECT id FROM messages
              WHERE session_id = ?1
                AND (created_at < ?2 OR (created_at = ?2 AND rowid < ?3))
              ORDER BY created_at DESC, rowid DESC
              LIMIT 1",
            params![session_id, created_at, rowid],
            |r| r.get(0),
        )
        .optional()?;
    Ok(prev.map(|p| (session_id, p)))
}

/// 查一条原始结果文件索引。
pub fn get_tool_result_file(
    conn: &Connection,
    session_id: &str,
    archive_id: &str,
) -> Result<Option<ToolResultFileRow>> {
    conn.query_row(
        "SELECT tool_turn_id, rel_path, original_bytes, truncated, evicted_at
           FROM tool_result_files
          WHERE archive_id = ?1 AND session_id = ?2",
        params![archive_id, session_id],
        |r| {
            Ok(ToolResultFileRow {
                tool_turn_id: r.get(0)?,
                rel_path: r.get(1)?,
                original_bytes: r.get(2)?,
                truncated: r.get::<_, i64>(3)? != 0,
                evicted_at: r.get(4)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// 当前有效的原始结果文件索引（还没被容量/保留期淘汰的），返回
/// `(archive_id, rel_path)`。启动清扫用它核对文件是否还在、收集孤儿判据。
pub fn active_tool_result_files(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT archive_id, rel_path FROM tool_result_files WHERE evicted_at IS NULL",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 把若干原始结果文件标成已清理（磁盘文件丢了时由启动清扫调用）。
pub fn mark_tool_result_files_evicted(conn: &Connection, archive_ids: &[String]) -> Result<()> {
    if archive_ids.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "UPDATE tool_result_files SET evicted_at = ?2
              WHERE archive_id = ?1 AND evicted_at IS NULL",
        )?;
        for id in archive_ids {
            stmt.execute(params![id, now])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// 按配额淘汰最旧的原始结果文件：先单会话 128MB，再全局 512MB。
/// 只置 `evicted_at` 并返回要删的文件相对路径；回放记录/轮次一条不动。
pub fn enforce_tool_result_quota(conn: &Connection) -> Result<Vec<String>> {
    use crate::tools::archive::{
        TOOL_RESULT_GLOBAL_MAX_BYTES, TOOL_RESULT_SESSION_MAX_BYTES,
    };
    let rows: Vec<(String, String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT archive_id, session_id, rel_path, raw_bytes
               FROM tool_result_files
              WHERE evicted_at IS NULL
              ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut active: Vec<bool> = vec![true; rows.len()];
    let mut evict: Vec<usize> = Vec::new();
    // 单会话配额
    let mut session_totals: std::collections::HashMap<&str, i64> =
        std::collections::HashMap::new();
    for (_, sid, _, bytes) in rows.iter() {
        *session_totals.entry(sid.as_str()).or_insert(0) += *bytes;
    }
    for (i, (_, sid, _, bytes)) in rows.iter().enumerate() {
        let total = session_totals.get_mut(sid.as_str()).unwrap();
        if *total > TOOL_RESULT_SESSION_MAX_BYTES {
            *total -= *bytes;
            active[i] = false;
            evict.push(i);
        }
    }
    // 全局配额
    let mut global: i64 = rows
        .iter()
        .enumerate()
        .filter(|(i, _)| active[*i])
        .map(|(_, (_, _, _, b))| *b)
        .sum();
    for (i, (_, _, _, bytes)) in rows.iter().enumerate() {
        if global <= TOOL_RESULT_GLOBAL_MAX_BYTES {
            break;
        }
        if !active[i] {
            continue;
        }
        active[i] = false;
        global -= *bytes;
        evict.push(i);
    }
    if evict.is_empty() {
        return Ok(Vec::new());
    }
    evict.sort_unstable();
    evict.dedup();
    let now = now_ms();
    let tx = conn.unchecked_transaction()?;
    let mut paths = Vec::with_capacity(evict.len());
    {
        let mut stmt = tx.prepare(
            "UPDATE tool_result_files SET evicted_at = ?2
              WHERE archive_id = ?1 AND evicted_at IS NULL",
        )?;
        for i in evict {
            stmt.execute(params![rows[i].0, now])?;
            paths.push(rows[i].2.clone());
        }
    }
    tx.commit()?;
    Ok(paths)
}

/// 启动时扫一遍归档：会话没了、锚点消息没了、或者会话 30 天没动静，都清掉；
/// 原始结果文件超过 30 天也标记淘汰并返回给磁盘层删除。
///
/// 正常删除路径（删会话/删项目/清空消息）已经显式删过；这一遍是兜底，专门接
/// 老版本留下的、或者某个删除路径漏掉的行和孤儿文件。
pub fn cleanup_tool_archives_full(conn: &Connection) -> Result<ToolArchiveCleanup> {
    let mut out = ToolArchiveCleanup::default();
    let tx = conn.unchecked_transaction()?;

    // 会话根本不在了 / 锚点消息不在了（含不属于这个会话）。
    let invalid_turns: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM tool_turns t
              WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = t.session_id)
                 OR NOT EXISTS (
                     SELECT 1 FROM messages m
                      WHERE m.id = t.anchor_message_id AND m.session_id = t.session_id
                 )",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &invalid_turns {
        out.remove_files.extend(delete_turn_rows(&tx, id)?);
        out.removed_turns += 1;
    }

    // 会话 30 天没动静：整条工具归档（含预检索等界面专用结果）一起清。
    let cutoff = now_ms() - TOOL_ARCHIVE_RETENTION_DAYS * 24 * 60 * 60 * 1000;
    let stale_sessions: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM sessions WHERE updated_at < ?1")?;
        let rows = stmt.query_map(params![cutoff], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for sid in &stale_sessions {
        let turns: i64 = tx.query_row(
            "SELECT COUNT(*) FROM tool_turns WHERE session_id = ?1",
            params![sid],
            |r| r.get(0),
        )?;
        out.removed_turns += turns as usize;
        out.remove_files.extend(delete_session_tool_rows(&tx, sid)?);
    }

    // 会话行已经不在了的孤儿结果索引/轮次/替换（老版本或漏删路径留下的）。
    let orphan_session_files: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT rel_path FROM tool_result_files
              WHERE session_id NOT IN (SELECT id FROM sessions)
                AND evicted_at IS NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    out.remove_files.extend(orphan_session_files);
    tx.execute(
        "DELETE FROM tool_result_files
          WHERE session_id NOT IN (SELECT id FROM sessions)",
        [],
    )?;
    tx.execute(
        "DELETE FROM tool_rounds
          WHERE session_id NOT IN (SELECT id FROM sessions)",
        [],
    )?;
    tx.execute(
        "DELETE FROM tool_replay_overrides
          WHERE session_id NOT IN (SELECT id FROM sessions)",
        [],
    )?;

    // 仍在使用的会话里，超过保留期的原始结果文件只淘汰原始文件（回放记录保留）。
    let expired_files: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT archive_id, rel_path FROM tool_result_files
              WHERE evicted_at IS NULL AND created_at < ?1",
        )?;
        let rows = stmt.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !expired_files.is_empty() {
        let mut stmt = tx.prepare(
            "UPDATE tool_result_files SET evicted_at = ?2 WHERE archive_id = ?1",
        )?;
        for (id, path) in expired_files {
            stmt.execute(params![id, now_ms()])?;
            out.remove_files.push(path);
        }
    }

    // 孤儿轮次/文件索引（表头已经不在了）。`tool_turn_id = ''` 是预检索等
    // 界面专用结果的占位行，不挂在工具链上，不能按孤儿删。
    let orphan_files: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT rel_path FROM tool_result_files f
              WHERE f.tool_turn_id <> ''
                AND f.evicted_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM tool_turns t WHERE t.id = f.tool_turn_id)",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    out.remove_files.extend(orphan_files);
    tx.execute(
        "DELETE FROM tool_result_files
          WHERE tool_turn_id <> ''
            AND tool_turn_id NOT IN (SELECT id FROM tool_turns)",
        [],
    )?;
    tx.execute(
        "DELETE FROM tool_rounds
          WHERE tool_turn_id NOT IN (SELECT id FROM tool_turns)",
        [],
    )?;

    // 归档行没了的替换记录也留着没用。
    tx.execute(
        "DELETE FROM tool_replay_overrides
          WHERE tool_turn_id NOT IN (SELECT id FROM tool_turns)",
        [],
    )?;
    tx.commit()?;
    if out.removed_turns > 0 || !out.remove_files.is_empty() {
        reclaim_space(conn)?;
    }
    out.remove_files.sort();
    out.remove_files.dedup();
    Ok(out)
}

/// 兼容旧调用：返回清掉的工具链段数。
#[cfg(test)]
pub fn cleanup_tool_archives(conn: &Connection) -> Result<usize> {
    Ok(cleanup_tool_archives_full(conn)?.removed_turns)
}

/// 游标之后的消息。和 `memory::messages_after_cursor` 同义，但在 SQL 里按
/// `(created_at, rowid)` 定位，只读增量——长会话不再每轮把整段历史读出来。
///
/// 游标指向的消息不在了（理论上 `clear_messages` 会一起清游标）就从头来：
/// 重抽一遍由判重和 `hits` 挡住，漏掉用户说过的话却补不回来。
///
/// 不挂图片/附件：整理只看正文、角色和工具轨迹。
pub fn list_messages_after(
    conn: &Connection,
    session_id: &str,
    cursor: Option<&str>,
) -> Result<Vec<Message>> {
    let Some(cursor) = cursor else {
        return list_messages(conn, session_id);
    };
    let Some((created_at, rowid)) = message_position(conn, session_id, cursor)? else {
        return list_messages(conn, session_id);
    };
    read_messages(
        conn,
        "SELECT id, session_id, role, content, thinking, stats_json, tools_json, segments_json, turn_meta_json, model, endpoint_label, model_label, created_at, notice_json
         FROM messages
         WHERE session_id = ?1
           AND (created_at > ?2 OR (created_at = ?2 AND rowid > ?3))
         ORDER BY created_at ASC, rowid ASC",
        params![session_id, created_at, rowid],
    )
}

/// 游标之前最近的 `limit` 条消息（按时间正序返回）。整理时给模型当「上文」，
/// 消息不存在时返回空。
pub fn list_messages_before(
    conn: &Connection,
    session_id: &str,
    cursor: &str,
    limit: usize,
) -> Result<Vec<Message>> {
    let Some((created_at, rowid)) = message_position(conn, session_id, cursor)? else {
        return Ok(Vec::new());
    };
    let mut out = read_messages(
        conn,
        "SELECT id, session_id, role, content, thinking, stats_json, tools_json, segments_json, turn_meta_json, model, endpoint_label, model_label, created_at, notice_json
         FROM messages
         WHERE session_id = ?1
           AND (created_at < ?2 OR (created_at = ?2 AND rowid < ?3))
         ORDER BY created_at DESC, rowid DESC LIMIT ?4",
        params![session_id, created_at, rowid, limit as i64],
    )?;
    out.reverse();
    Ok(out)
}

/// 「助手 + 确实用过工具」的消息，只给 `memory::tool_touched_tokens` 用。
///
/// 整理每轮都要知道「工具碰过什么」，但那件事只需要正文和工具轨迹：整段历史、
/// 图片和附件都不必读。
pub fn list_tool_touches(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<(String, Vec<crate::domain::ToolTrace>)>> {
    let mut stmt = conn.prepare(
        "SELECT content, tools_json FROM messages
          WHERE session_id = ?1 AND role = 'assistant'
            AND tools_json IS NOT NULL AND tools_json NOT IN ('', '[]')
          ORDER BY created_at ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (content, raw) = row?;
        // 坏 JSON 和 `list_messages` 一样当没有：轨迹是附加信息，不该让整理失败。
        if let Ok(tools) = serde_json::from_str::<Vec<crate::domain::ToolTrace>>(&raw) {
            out.push((content, tools));
        }
    }
    Ok(out)
}

/// 这条消息在会话里的排序位置。不存在（或不属于这个会话）时返回 `None`。
fn message_position(
    conn: &Connection,
    session_id: &str,
    id: &str,
) -> Result<Option<(i64, i64)>> {
    Ok(conn
        .query_row(
            "SELECT created_at, rowid FROM messages WHERE id = ?1 AND session_id = ?2",
            params![id, session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// 按给定 SQL 读消息（字段顺序固定为 `list_messages` 里那 13 列），不挂附件。
fn read_messages(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Message>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |r| {
        let stats_json: Option<String> = r.get(5)?;
        let tools_json: Option<String> = r.get(6)?;
        let segments_json: Option<String> = r.get(7)?;
        let turn_meta_json: Option<String> = r.get(8)?;
        let notice_json: Option<String> = r.get(13)?;
        Ok(Message {
            id: r.get(0)?,
            session_id: r.get(1)?,
            role: r.get(2)?,
            content: r.get(3)?,
            model: r.get(9)?,
            endpoint_label: r.get(10)?,
            model_label: r.get(11)?,
            thinking: r.get(4)?,
            stats: stats_json.and_then(|s| serde_json::from_str(&s).ok()),
            // 解析不了就当没有：轨迹是给人看的**附加**信息，它坏了不该让整条
            // 消息读不出来——那会连对话历史都打不开。
            tools: tools_json.and_then(|s| serde_json::from_str(&s).ok()),
            // 和轨迹同一条规矩：坏了解析就当老消息，界面退回旧布局。
            segments: segments_json.and_then(|s| serde_json::from_str(&s).ok()),
            turn_meta: turn_meta_json.and_then(|s| serde_json::from_str(&s).ok()),
            notice: notice_json.and_then(|s| serde_json::from_str(&s).ok()),
            images: Vec::new(),
            files: Vec::new(),
            audios: Vec::new(),
            created_at: r.get(12)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 这个会话的记忆整理游标（已经整理到哪条消息）。没有 = 从头开始。
pub fn get_organize_cursor(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT message_id FROM organize_cursors WHERE session_id = ?1",
        params![session_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// 推进游标。只由整理成功那条路径调用；失败/跳过的轮次不许调，否则那几轮
/// 消息会被永久跳过（见 `commands::organize_once`）。
pub fn set_organize_cursor(conn: &Connection, session_id: &str, message_id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO organize_cursors (session_id, message_id, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO UPDATE
           SET message_id = excluded.message_id, updated_at = excluded.updated_at",
        params![session_id, message_id, now_ms()],
    )?;
    Ok(())
}

/// 清空消息时一起清掉游标：否则下一批新消息会被一个指向旧历史的游标挡住。
pub fn clear_organize_cursor(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM organize_cursors WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

/// 把已有会话的游标一次性指到各自最后一条消息：升级后不回头重抽历史。
///
/// 只补没有游标的会话（`INSERT OR IGNORE`），所以这个函数是幂等的；真正调用
/// 一次由 `migrate()` 里的标记键管。
fn init_organize_cursors(conn: &Connection) -> Result<()> {
    let sessions: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM sessions")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    for session_id in sessions {
        let last: Option<String> = conn
            .query_row(
                "SELECT id FROM messages WHERE session_id = ?1
                  ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = last {
            conn.execute(
                "INSERT OR IGNORE INTO organize_cursors (session_id, message_id, updated_at)
                 VALUES (?1, ?2, ?3)",
                params![session_id, id, now_ms()],
            )?;
        }
    }
    Ok(())
}

/// 把这个会话的图片**元数据**挂到各自的消息上（不取 BLOB）。
///
/// 一条 join 查询一次取完，不是每条消息再查一次：一次列几十条消息的会话里，
/// N+1 次查询会把「打开会话」变成肉眼可见的卡顿。
fn attach_message_images(
    conn: &Connection,
    session_id: &str,
    messages: &mut [Message],
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT i.id, i.message_id, i.source, i.caption, i.mime, i.width, i.height,
                i.bytes, i.created_at
         FROM message_images i
         JOIN messages m ON m.id = i.message_id
         WHERE m.session_id = ?1
         ORDER BY i.created_at ASC, i.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((
            r.get::<_, String>(1)?,
            ImageMeta {
                id: r.get(0)?,
                source: r.get(2)?,
                caption: r.get(3)?,
                mime: r.get(4)?,
                width: r.get(5)?,
                height: r.get(6)?,
                // rusqlite 没有 u64 的 FromSql；列里存的是非负数，转一下就行
                bytes: r.get::<_, i64>(7)? as u64,
                created_at: r.get(8)?,
            },
        ))
    })?;
    let mut by_message: std::collections::HashMap<String, Vec<ImageMeta>> =
        std::collections::HashMap::new();
    for row in rows {
        let (message_id, meta) = row?;
        by_message.entry(message_id).or_default().push(meta);
    }
    if by_message.is_empty() {
        return Ok(());
    }
    for m in messages {
        if let Some(images) = by_message.remove(&m.id) {
            m.images = images;
        }
    }
    Ok(())
}

/// 把文本附件的**元数据**挂到各自的消息上（不取正文）。理由同 [`attach_message_images`]。
fn attach_message_files(
    conn: &Connection,
    session_id: &str,
    messages: &mut [Message],
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.message_id, f.name, f.mime, f.bytes, f.truncated, f.created_at
         FROM message_files f
         JOIN messages m ON m.id = f.message_id
         WHERE m.session_id = ?1
         ORDER BY f.created_at ASC, f.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((
            r.get::<_, String>(1)?,
            crate::domain::FileMeta {
                id: r.get(0)?,
                name: r.get(2)?,
                mime: r.get(3)?,
                bytes: r.get::<_, i64>(4)? as u64,
                truncated: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
            },
        ))
    })?;
    let mut by_message: std::collections::HashMap<String, Vec<crate::domain::FileMeta>> =
        std::collections::HashMap::new();
    for row in rows {
        let (message_id, meta) = row?;
        by_message.entry(message_id).or_default().push(meta);
    }
    if by_message.is_empty() {
        return Ok(());
    }
    for m in messages {
        if let Some(files) = by_message.remove(&m.id) {
            m.files = files;
        }
    }
    Ok(())
}

/// 把用户添加的文本附件挂到一条消息上。
pub struct NewMessageFile<'a> {
    pub name: &'a str,
    pub mime: &'a str,
    /// 原文的字节数（截断前）。
    pub bytes: u64,
    pub truncated: bool,
    pub content: &'a str,
}

pub fn append_message_files(
    conn: &Connection,
    message_id: &str,
    files: &[NewMessageFile<'_>],
) -> Result<()> {
    let now = now_ms();
    for file in files {
        conn.execute(
            "INSERT INTO message_files
                (id, message_id, name, mime, bytes, truncated, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                new_id(),
                message_id,
                file.name,
                file.mime,
                file.bytes as i64,
                file.truncated as i64,
                file.content,
                now,
            ],
        )?;
    }
    Ok(())
}

/// 把音频附件的**元数据**挂到各自的消息上（文件在磁盘上，库里只有路径和参数）。
fn attach_message_audios(
    conn: &Connection,
    session_id: &str,
    messages: &mut [Message],
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.message_id, a.name, a.mime, a.bytes, a.duration_ms, a.created_at
         FROM message_audios a
         JOIN messages m ON m.id = a.message_id
         WHERE m.session_id = ?1
         ORDER BY a.created_at ASC, a.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((
            r.get::<_, String>(1)?,
            crate::domain::AudioMeta {
                id: r.get(0)?,
                name: r.get(2)?,
                mime: r.get(3)?,
                bytes: r.get::<_, i64>(4)? as u64,
                duration_ms: r.get::<_, i64>(5)? as u64,
                created_at: r.get(6)?,
            },
        ))
    })?;
    let mut by_message: std::collections::HashMap<String, Vec<crate::domain::AudioMeta>> =
        std::collections::HashMap::new();
    for row in rows {
        let (message_id, meta) = row?;
        by_message.entry(message_id).or_default().push(meta);
    }
    if by_message.is_empty() {
        return Ok(());
    }
    for m in messages {
        if let Some(audios) = by_message.remove(&m.id) {
            m.audios = audios;
        }
    }
    Ok(())
}

/// 把用户添加的音频附件挂到一条消息上。
pub struct NewMessageAudio<'a> {
    /// 音频 id（也是文件名 `<id>.wav`）。调用方先生成 id、把暂存文件改成这个名字。
    pub id: &'a str,
    pub name: &'a str,
    pub mime: &'a str,
    /// WAV 文件字节数。
    pub bytes: u64,
    pub duration_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits: u16,
    /// 文件路径（数据目录 `attachment-audio/<id>.wav`）。
    pub path: &'a str,
}

pub fn append_message_audios(
    conn: &Connection,
    message_id: &str,
    audios: &[NewMessageAudio<'_>],
) -> Result<()> {
    let now = now_ms();
    for audio in audios {
        conn.execute(
            "INSERT INTO message_audios
                (id, message_id, name, mime, bytes, duration_ms, sample_rate,
                 channels, bits, path, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                audio.id,
                message_id,
                audio.name,
                audio.mime,
                audio.bytes as i64,
                audio.duration_ms as i64,
                audio.sample_rate as i64,
                audio.channels as i64,
                audio.bits as i64,
                audio.path,
                now,
            ],
        )?;
    }
    Ok(())
}

/// 回放时用到的用户图片。
#[derive(Debug, Clone)]
pub struct StoredImage {
    pub caption: String,
    pub mime: String,
    pub data: Vec<u8>,
}

/// 文本附件摘录 + 引用信息：只要开头一段，不把整份文件读进内存。
///
/// 回放和压缩会话都只用它：两处都只需要「认出这是哪份文件」，正文由模型
/// 按 `id` 调 `kivai_read_file(attachment=...)` 取。
#[derive(Debug, Clone)]
pub struct StoredFileExcerpt {
    /// `message_files.id`。模型拿它取全文。
    pub id: String,
    pub name: String,
    /// 原文件字节数（不是库里 `content` 的长度）。
    pub bytes: u64,
    pub content: String,
    /// 入库时就已经截断过（超过 20 万字），工具也读不到更后面。
    pub truncated: bool,
    /// 库里这条附件比 `max_chars` 长（SQL 里直接算长度，不读全文）。
    pub clipped: bool,
}

/// 按 id 取到的附件全文。`kivai_read_file(attachment=...)` 用。
#[derive(Debug, Clone)]
pub struct StoredAttachmentText {
    pub name: String,
    pub mime: String,
    /// 原文件字节数。
    pub bytes: u64,
    pub truncated: bool,
    pub content: String,
}

/// 回放时用到的音频附件引用：只带 id/名字/时长，文件本身留在磁盘上，
/// 模型要转写时按 id 调 `kivai_transcribe_audio(attachment=...)`。
#[derive(Debug, Clone)]
pub struct StoredAudioRef {
    pub id: String,
    pub name: String,
    #[allow(dead_code)] // 测试核对库里的字节数；界面和引用文字只看名字和时长
    pub bytes: u64,
    pub duration_ms: u64,
}

/// 按 id 取到的音频附件（`kivai_transcribe_audio(attachment=...)` 用）。
#[derive(Debug, Clone)]
pub struct StoredAudioAttachment {
    pub name: String,
    pub mime: String,
    /// WAV 文件字节数。
    pub bytes: u64,
    pub duration_ms: u64,
    #[allow(dead_code)] // 测试核对落库的 WAV 参数
    pub sample_rate: u32,
    #[allow(dead_code)] // 测试核对落库的 WAV 参数
    pub channels: u16,
    #[allow(dead_code)] // 测试核对落库的 WAV 参数
    pub bits: u16,
    pub path: String,
}

/// 回放历史时真正要带的附件。
///
/// 文本附件一律只带「引用 + 开头一段」——最新那条也不例外。附件正文可能有
/// 20 万字，整份塞进上下文会直接顶穿窗口，而历史裁剪裁不掉最新消息、自动压缩
/// 也压不动它。模型需要原文时按 `id` 调 `kivai_read_file(attachment=...)`。
///
/// 图片仍然只给最新一条带附件的消息发本体；更早的只留说明。图片的 token 按图算，
/// 且工具没法「重新取回用户当时贴的那张图」。
#[derive(Debug, Default)]
pub struct ReplayAttachments {
    /// 所有消息的文本附件摘录（含最新那条）。
    pub text_excerpts: std::collections::HashMap<String, Vec<StoredFileExcerpt>>,
    /// 最新那条的图片（BLOB 只读这一条）。
    pub images: std::collections::HashMap<String, Vec<StoredImage>>,
    /// 较早那几条的图片说明（只有 caption，不读 BLOB）。
    pub image_captions: std::collections::HashMap<String, Vec<String>>,
    /// 所有消息的音频附件引用（文件留在磁盘上，按 id 转写）。
    pub audios: std::collections::HashMap<String, Vec<StoredAudioRef>>,
}

/// 最后一条带附件（文本或图片）的用户消息。没有就返回 `None`。
pub fn latest_attachment_message(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT m.id
             FROM messages m
             WHERE m.session_id = ?1 AND m.role = 'user'
               AND (EXISTS (SELECT 1 FROM message_files f WHERE f.message_id = m.id)
                 OR EXISTS (SELECT 1 FROM message_audios a WHERE a.message_id = m.id)
                 OR EXISTS (SELECT 1 FROM message_images i
                            WHERE i.message_id = m.id AND i.source = 'attachment'))
             ORDER BY m.created_at DESC, m.rowid DESC
             LIMIT 1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// 按 [`ReplayAttachments`] 的规则取附件。`excerpt_chars` 是较早文本附件保留的字数。
pub fn replay_attachments(
    conn: &Connection,
    session_id: &str,
    latest_message_id: Option<&str>,
    excerpt_chars: usize,
) -> Result<ReplayAttachments> {
    let mut out = ReplayAttachments::default();

    if let Some(latest) = latest_message_id {
        let mut stmt = conn.prepare(
            "SELECT i.message_id, i.caption, i.model_mime, i.model_path
             FROM message_images i
             JOIN messages m ON m.id = i.message_id
             WHERE m.session_id = ?1 AND i.message_id = ?2
               AND m.role = 'user' AND i.source = 'attachment'
             ORDER BY i.created_at ASC, i.rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id, latest], |r| {
            Ok((
                r.get::<_, String>(0)?,
                StoredImage {
                    caption: r.get(1)?,
                    mime: r.get(2)?,
                    data: Vec::new(),
                },
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (message_id, mut image, path) = row?;
            // 文件没了就当这条图不在：回放时少一张图，总比整轮失败好。
            match std::fs::read(&path) {
                Ok(bytes) => {
                    image.data = bytes;
                    out.images.entry(message_id).or_default().push(image);
                }
                Err(e) => eprintln!("[db] 回放图片读不到「{path}」：{e}"),
            }
        }
    }

    // 文本附件一律只取开头。SQL 里直接截，不把整份文件读进内存。
    out.text_excerpts = message_text_excerpts(conn, session_id, excerpt_chars)?;
    out.audios = message_audio_refs(conn, session_id)?;

    // 较早的图片只留 caption，不碰 data。最新那条已经按完整图片取过了。
    let mut stmt = conn.prepare(
        "SELECT i.message_id, i.caption
         FROM message_images i
         JOIN messages m ON m.id = i.message_id
         WHERE m.session_id = ?1 AND m.role = 'user' AND i.source = 'attachment'
         ORDER BY i.created_at ASC, i.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (message_id, caption) = row?;
        if latest_message_id == Some(message_id.as_str()) {
            continue;
        }
        out.image_captions
            .entry(message_id)
            .or_default()
            .push(caption);
    }

    Ok(out)
}

/// 估算专用：和 [`replay_attachments`] 同一套筛选和摘录，但不读图片文件内容。
///
/// 返回 `(latest_message_id, attachments)`；`images` 里只保留 caption（`mime`/`data`
/// 为空），估图片成本只数张数，不为了估算把几 MB 图片读进内存。
#[cfg(test)]
pub fn replay_attachments_meta(
    conn: &Connection,
    session_id: &str,
    excerpt_chars: usize,
) -> Result<(Option<String>, ReplayAttachments)> {
    let latest = latest_attachment_message(conn, session_id)?;
    let mut out = ReplayAttachments::default();

    if let Some(latest_id) = latest.as_deref() {
        let mut stmt = conn.prepare(
            "SELECT i.message_id, i.caption, i.model_path
             FROM message_images i
             JOIN messages m ON m.id = i.message_id
             WHERE m.session_id = ?1 AND i.message_id = ?2
               AND m.role = 'user' AND i.source = 'attachment'
             ORDER BY i.created_at ASC, i.rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id, latest_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (message_id, caption, path) = row?;
            // 和真实回放一致：文件已经不在磁盘上的图片不算进回放。
            if std::path::Path::new(&path).exists() {
                out.images.entry(message_id).or_default().push(StoredImage {
                    caption,
                    mime: String::new(),
                    data: Vec::new(),
                });
            }
        }
    }

    out.text_excerpts = message_text_excerpts(conn, session_id, excerpt_chars)?;
    out.audios = message_audio_refs(conn, session_id)?;

    let mut stmt = conn.prepare(
        "SELECT i.message_id, i.caption
         FROM message_images i
         JOIN messages m ON m.id = i.message_id
         WHERE m.session_id = ?1 AND m.role = 'user' AND i.source = 'attachment'
         ORDER BY i.created_at ASC, i.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (message_id, caption) = row?;
        if latest.as_deref() == Some(message_id.as_str()) {
            continue;
        }
        out.image_captions
            .entry(message_id)
            .or_default()
            .push(caption);
    }

    Ok((latest, out))
}

pub fn message_text_excerpts(
    conn: &Connection,
    session_id: &str,
    max_chars: usize,
) -> Result<std::collections::HashMap<String, Vec<StoredFileExcerpt>>> {
    let mut out: std::collections::HashMap<String, Vec<StoredFileExcerpt>> =
        std::collections::HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT f.message_id, f.id, f.name, f.bytes, f.truncated,
                substr(f.content, 1, ?2), length(f.content) > ?2
         FROM message_files f
         JOIN messages m ON m.id = f.message_id
         WHERE m.session_id = ?1
         ORDER BY f.created_at ASC, f.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id, max_chars as i64], |r| {
        Ok((
            r.get::<_, String>(0)?,
            StoredFileExcerpt {
                id: r.get(1)?,
                name: r.get(2)?,
                bytes: r.get::<_, i64>(3)? as u64,
                truncated: r.get::<_, i64>(4)? != 0,
                content: r.get(5)?,
                clipped: r.get::<_, i64>(6)? != 0,
            },
        ))
    })?;
    for row in rows {
        let (message_id, excerpt) = row?;
        out.entry(message_id).or_default().push(excerpt);
    }
    Ok(out)
}

/// 按 id 取一条文本附件的全文，**必须属于这个会话**。
///
/// 会话作用域写在 SQL 里而不是让调用方先查会话：模型的参数是它自己生成的，
/// 万一编出一个别的会话的 id，这条 JOIN 会让它查不到。`None` 就是「没有这个
/// 附件」——调用方回一句能照着做的错误，不要泄露「它在别的会话里」。
pub fn attachment_text(
    conn: &Connection,
    session_id: &str,
    id: &str,
) -> Result<Option<StoredAttachmentText>> {
    Ok(conn
        .query_row(
            "SELECT f.name, f.mime, f.bytes, f.truncated, f.content
             FROM message_files f
             JOIN messages m ON m.id = f.message_id
             WHERE m.session_id = ?1 AND m.role = 'user' AND f.id = ?2",
            params![session_id, id],
            |r| {
                Ok(StoredAttachmentText {
                    name: r.get(0)?,
                    mime: r.get(1)?,
                    bytes: r.get::<_, i64>(2)? as u64,
                    truncated: r.get::<_, i64>(3)? != 0,
                    content: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// 所有用户消息的音频附件引用，按消息分组。回放和压缩共用。
pub fn message_audio_refs(
    conn: &Connection,
    session_id: &str,
) -> Result<std::collections::HashMap<String, Vec<StoredAudioRef>>> {
    let mut out: std::collections::HashMap<String, Vec<StoredAudioRef>> =
        std::collections::HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT a.message_id, a.id, a.name, a.bytes, a.duration_ms
         FROM message_audios a
         JOIN messages m ON m.id = a.message_id
         WHERE m.session_id = ?1 AND m.role = 'user'
         ORDER BY a.created_at ASC, a.rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            StoredAudioRef {
                id: r.get(1)?,
                name: r.get(2)?,
                bytes: r.get::<_, i64>(3)? as u64,
                duration_ms: r.get::<_, i64>(4)? as u64,
            },
        ))
    })?;
    for row in rows {
        let (message_id, audio) = row?;
        out.entry(message_id).or_default().push(audio);
    }
    Ok(out)
}

/// 按 id 取一条音频附件，**必须属于这个会话里的用户消息**（同 [`attachment_text`]）。
pub fn attachment_audio(
    conn: &Connection,
    session_id: &str,
    id: &str,
) -> Result<Option<StoredAudioAttachment>> {
    Ok(conn
        .query_row(
            "SELECT a.name, a.mime, a.bytes, a.duration_ms, a.sample_rate,
                    a.channels, a.bits, a.path
             FROM message_audios a
             JOIN messages m ON m.id = a.message_id
             WHERE m.session_id = ?1 AND m.role = 'user' AND a.id = ?2",
            params![session_id, id],
            |r| {
                Ok(StoredAudioAttachment {
                    name: r.get(0)?,
                    mime: r.get(1)?,
                    bytes: r.get::<_, i64>(2)? as u64,
                    duration_ms: r.get::<_, i64>(3)? as u64,
                    sample_rate: r.get::<_, i64>(4)? as u32,
                    channels: r.get::<_, i64>(5)? as u16,
                    bits: r.get::<_, i64>(6)? as u16,
                    path: r.get(7)?,
                })
            },
        )
        .optional()?)
}

/// 删会话/清空对话前收集音频附件文件路径（和 [`media_cleanup_paths`] 同一个用途）。
pub fn audio_cleanup_paths(conn: &Connection, session_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT a.path
         FROM message_audios a
         JOIN messages m ON m.id = a.message_id
         WHERE m.session_id = ?1
            OR m.session_id IN (SELECT id FROM sessions WHERE parent_session_id = ?1)",
    )?;
    let rows = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 启动时清理音频暂存目录里没有入库的文件（上次加了音频但没发出去就关了程序）。
/// 删掉不在 `message_audios.path` 里的文件；返回删掉的文件数。
pub fn sweep_audio_store(conn: &Connection, dir: &Path) -> Result<usize> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut known: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT path FROM message_audios")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            known.insert(std::path::PathBuf::from(row?));
        }
    }
    let mut removed = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if known.contains(&path) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!("[db] 清不掉暂存音频「{}」：{error}", path.display());
            }
        }
    }
    if removed > 0 {
        eprintln!("[db] 清掉 {removed} 个没有入库的暂存音频");
    }
    Ok(removed)
}

/// 把这一轮工具取回的图片挂到一条消息上。
///
/// `source` / `caption` / 尺寸由捕获层算好；文件由调用方在落库前写好，这里
/// 只记路径和元数据。
pub struct NewMessageImage<'a> {
    pub source: &'a str,
    pub caption: &'a str,
    /// 界面查看用的那份文件的 MIME。
    pub mime: &'a str,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub path: &'a str,
    /// 发给模型的副本。
    pub model_mime: &'a str,
    pub model_path: &'a str,
    pub thumb_path: &'a str,
    pub external: bool,
    pub output_title: Option<&'a str>,
}

pub fn append_message_images(
    conn: &Connection,
    message_id: &str,
    images: &[NewMessageImage<'_>],
) -> Result<()> {
    let now = now_ms();
    for image in images {
        conn.execute(
            "INSERT INTO message_images
                (id, message_id, source, caption, mime, width, height, bytes,
                 path, model_mime, model_path, thumb_path, external, output_title,
                 created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                new_id(),
                message_id,
                image.source,
                image.caption,
                image.mime,
                image.width,
                image.height,
                image.bytes as i64,
                image.path,
                image.model_mime,
                image.model_path,
                image.thumb_path,
                image.external as i64,
                image.output_title,
                now,
            ],
        )?;
    }
    Ok(())
}

/// 一条视频/配音文件记录。
pub struct NewMediaFile<'a> {
    pub kind: &'a str,
    pub path: &'a str,
    pub path_key: &'a str,
    pub external: bool,
    pub mime: &'a str,
    pub bytes: u64,
}

/// 把这一轮落盘的视频/配音记下来。`message_id` 是最后落库的助手消息；正文为空
/// 时传 `None`，文件仍然可以用（`open_media` 认路径，不认消息）。
pub fn append_media_files(
    conn: &Connection,
    session_id: &str,
    message_id: Option<&str>,
    files: &[NewMediaFile<'_>],
) -> Result<()> {
    let now = now_ms();
    for file in files {
        conn.execute(
            "INSERT INTO media_files
                (id, session_id, message_id, kind, path, path_key, external, mime,
                 bytes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                new_id(),
                session_id,
                message_id,
                file.kind,
                file.path,
                file.path_key,
                file.external as i64,
                file.mime,
                file.bytes as i64,
                now,
            ],
        )?;
    }
    Ok(())
}

/// 会话（含它的子 Agent 会话）里**应该跟着删**的媒体文件路径。
///
/// 只收默认目录里的：模型副本、缩略图、`external = 0` 的原图，以及
/// `external = 0` 的视频/配音。用户指定目录里的原件是产出，删会话时不动。
pub fn media_cleanup_paths(conn: &Connection, session_id: &str) -> Result<Vec<String>> {
    let mut out = std::collections::HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT i.path, i.model_path, i.thumb_path, i.external
         FROM message_images i
         JOIN messages m ON m.id = i.message_id
         WHERE m.session_id = ?1
            OR m.session_id IN (SELECT id FROM sessions WHERE parent_session_id = ?1)",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)? != 0,
        ))
    })?;
    for row in rows {
        let (path, model_path, thumb_path, external) = row?;
        out.insert(model_path);
        out.insert(thumb_path);
        if !external {
            out.insert(path);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT path FROM media_files
         WHERE external = 0
           AND (session_id = ?1
                OR session_id IN (SELECT id FROM sessions WHERE parent_session_id = ?1))",
    )?;
    let rows = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
    for row in rows {
        out.insert(row?);
    }
    Ok(out.into_iter().collect())
}

/// 删掉这些会话的媒体索引行。文件由调用方按 [`media_cleanup_paths`] 删。
pub fn delete_media_files(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM media_files
         WHERE session_id = ?1
            OR session_id IN (SELECT id FROM sessions WHERE parent_session_id = ?1)",
        params![session_id],
    )?;
    Ok(())
}

/// 这个路径在不在「已经登记过的产出」或「媒体索引」里。
///
/// `open_media` / 音频内联播放用它放行媒体目录以外的文件：用户指定目录里的
/// 产出不在媒体根下面，但确实是 Kivai 记下来的。
pub fn is_recorded_media_path(conn: &Connection, path_key: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM outputs WHERE path_key = ?1)
                            OR EXISTS (SELECT 1 FROM media_files WHERE path_key = ?1)",
            params![path_key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// 按 id 取一张图片的字节。`thumb = true` 取缩略图。
///
/// 返回 `(mime, bytes)`。文件不在了就返回 `None`：界面少一张图，不要让
/// 看历史整条命令失败。
pub fn image_bytes(conn: &Connection, id: &str, thumb: bool) -> Result<Option<(String, Vec<u8>)>> {
    let row: Option<(String, String)> = if thumb {
        conn.query_row(
            "SELECT 'image/jpeg', thumb_path FROM message_images WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT model_mime, model_path FROM message_images WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    };
    Ok(match row {
        Some((mime, path)) => std::fs::read(&path).ok().map(|bytes| (mime, bytes)),
        None => None,
    })
}

/// 界面「看大图」要的字节：页面显示的那份（原图；没有原图时是模型副本）。
///
/// **不能拿它去拼请求**——发模型的那份永远走 [`image_bytes`]（`model_path`），
/// 原图可能比接口允许的尺寸大得多。
pub fn image_display_bytes(
    conn: &Connection,
    id: &str,
) -> Result<Option<(String, Vec<u8>)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT mime, path FROM message_images WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((mime, path)) => std::fs::read(&path).ok().map(|bytes| (mime, bytes)),
        None => None,
    })
}

#[cfg(test)]
pub fn clear_messages(conn: &Connection, session_id: &str) -> Result<()> {
    clear_messages_with_cleanup(conn, session_id)?;
    Ok(())
}

/// 清空会话消息，返回要在事务提交后清理的工具结果文件/会话目录。
pub fn clear_messages_with_cleanup(
    conn: &Connection,
    session_id: &str,
) -> Result<ToolFileCleanup> {
    let mut cleanup = ToolFileCleanup::default();
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM messages WHERE session_id = ?1", params![session_id])?;
    // 消息没了，回放锚点也就没了。留着这些行只会在下一轮被跳过，白占空间。
    let files = delete_session_tool_rows(&tx, session_id)?;
    cleanup.files.extend(files);
    cleanup.session_dirs.push(session_id.to_string());
    // 消息没了，水位线指向的东西也没了。留着摘要只会让下一轮拿一段
    // 「不知道在说什么」的文字当上下文。
    tx.execute(
        "DELETE FROM session_summaries WHERE session_id = ?1",
        params![session_id],
    )?;
    tx.execute(
        "DELETE FROM session_compactions WHERE session_id = ?1",
        params![session_id],
    )?;
    // 快照锚定在旧历史上，一起清掉；下一次深度轮会按当前记忆重新建。
    reset_context_snapshot(&tx, session_id)?;
    // 整理游标同理：不清的话，下一批新消息会被一个指向旧历史的游标挡住。
    clear_organize_cursor(&tx, session_id)?;
    // 清空对话 = 这件事从头开始；旧计划留着会继续往下一轮注入一份
    // 跟当前对话对不上的任务。
    crate::plan::delete(&tx, session_id)?;
    // 媒体文件索引不随消息级联（它要活到文件真的被删掉）。文件本身由命令层
    // 按 `media_cleanup_paths` 先删，这里只清行。
    delete_media_files(&tx, session_id)?;
    tx.commit()?;
    // 图片（含原图/缩略图）随消息级联删了，把空出来的页还给磁盘。
    reclaim_space(conn)?;
    Ok(cleanup)
}

// ─────────────────────────── 会话压缩 ───────────────────────────

pub fn get_session_summary(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<SessionSummary>> {
    let mut stmt = conn.prepare(
        "SELECT session_id, summary, upto_message_id, upto_created_at,
                covered_count, deep_on, created_at, imported_at, upto_tool_round_seq
         FROM session_summaries WHERE session_id = ?1",
    )?;
    let row = stmt
        .query_row(params![session_id], |r| {
            Ok(SessionSummary {
                session_id: r.get(0)?,
                summary: r.get(1)?,
                upto_message_id: r.get(2)?,
                upto_created_at: r.get(3)?,
                covered_count: r.get(4)?,
                deep_on: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
                imported_at: r.get(7)?,
                upto_tool_round_seq: r.get(8)?,
            })
        })
        .optional()?;
    Ok(row)
}

/// 预压缩（没有工具游标）的水位线不能落在某轮用户消息上、却把该轮助手答复留在
/// 活跃历史里。那样摘要替代了用户问题，却留下一条无主的助手回复；回放时
/// `tool_metadata_section` 还会把它当成一轮工具记录重新补出元数据。
fn validate_summary_turn_boundary(conn: &Connection, s: &SessionSummary) -> Result<()> {
    if s.upto_tool_round_seq.is_some() {
        return Ok(());
    }
    let messages = list_messages(conn, &s.session_id)?;
    let Some(i) = messages.iter().position(|m| m.id == s.upto_message_id) else {
        return Ok(());
    };
    if messages[i].role != "user" {
        return Ok(());
    }
    for m in &messages[i + 1..] {
        if m.role == "user" {
            break;
        }
        if m.role == "assistant"
            && !(m.content.trim().is_empty() && m.turn_meta.is_some())
        {
            return Err(crate::error::KivaiError::Msg(
                "摘要水位线落在用户消息上，但这一轮的助手回复还留在历史里；请把整轮一起压缩。".into(),
            ));
        }
    }
    Ok(())
}

pub fn upsert_session_summary(conn: &Connection, s: &SessionSummary) -> Result<()> {
    validate_summary_turn_boundary(conn, s)?;
    if let Some(seq) = s.upto_tool_round_seq {
        if seq < 0 {
            return Err(crate::error::KivaiError::Msg(
                "摘要工具游标不能为负数。".into(),
            ));
        }
        let anchor_ok: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM messages WHERE id = ?1 AND session_id = ?2
             )",
            params![s.upto_message_id, s.session_id],
            |r| r.get(0),
        )?;
        if !anchor_ok {
            return Err(crate::error::KivaiError::Msg(
                "摘要水位线指向的消息不存在，未保存摘要。".into(),
            ));
        }
        let turn_id: Option<String> = conn
            .query_row(
                "SELECT id FROM tool_turns
                  WHERE session_id = ?1 AND anchor_message_id = ?2
                  ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![s.session_id, s.upto_message_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(turn_id) = turn_id else {
            return Err(crate::error::KivaiError::Msg(
                "摘要工具游标指向的工具链不存在，未保存摘要。".into(),
            ));
        };
        let max_seq: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM tool_rounds WHERE tool_turn_id = ?1",
            params![turn_id],
            |r| r.get(0),
        )?;
        let upper = max_seq.map(|m| m + 1).unwrap_or(0);
        if seq > upper {
            return Err(crate::error::KivaiError::Msg(
                "摘要工具游标超出工具链已有轮次，未保存摘要。".into(),
            ));
        }
    }
    conn.execute(
        "INSERT INTO session_summaries
             (session_id, summary, upto_message_id, upto_created_at, covered_count, deep_on,
              created_at, imported_at, upto_tool_round_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(session_id) DO UPDATE SET
             summary = excluded.summary,
             upto_message_id = excluded.upto_message_id,
             upto_created_at = excluded.upto_created_at,
             covered_count = excluded.covered_count,
             deep_on = excluded.deep_on,
             created_at = excluded.created_at,
             -- 水位线往前走了，旧的导入标记就作废：新摘要要重新导入一次。
             imported_at = excluded.imported_at,
             upto_tool_round_seq = excluded.upto_tool_round_seq",
        params![
            s.session_id,
            s.summary,
            s.upto_message_id,
            s.upto_created_at,
            s.covered_count,
            if s.deep_on { 1 } else { 0 },
            s.created_at,
            s.imported_at,
            s.upto_tool_round_seq,
        ],
    )?;
    Ok(())
}

pub fn delete_session_summary(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM session_summaries WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

/// 记一条压缩边界。调用方必须和 `session_summaries` 的写入放在同一事务里。
pub fn insert_compaction(conn: &Connection, b: &CompactionBoundary) -> Result<()> {
    conn.execute(
        "INSERT INTO session_compactions
             (id, session_id, anchor_message_id, anchor_tool_round_seq,
              covered_count, summary, source, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            b.id,
            b.session_id,
            b.anchor_message_id,
            b.anchor_tool_round_seq,
            b.covered_count,
            b.summary,
            b.source,
            b.created_at,
        ],
    )?;
    Ok(())
}

/// 按时间顺序列出会话里的压缩边界。锚点匹配和显示交给界面。
pub fn list_session_compactions(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<CompactionBoundary>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, anchor_message_id, anchor_tool_round_seq,
                covered_count, summary, source, created_at
           FROM session_compactions
          WHERE session_id = ?1
          ORDER BY created_at, rowid",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok(CompactionBoundary {
            id: r.get(0)?,
            session_id: r.get(1)?,
            anchor_message_id: r.get(2)?,
            anchor_tool_round_seq: r.get(3)?,
            covered_count: r.get(4)?,
            summary: r.get(5)?,
            source: r.get(6)?,
            created_at: r.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn delete_session_compactions(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM session_compactions WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

// ─────────────────────────── 上下文快照与追加 ───────────────────────────

/// 一条追加到历史里的上下文更新（记忆变化 / 一次性回放说明）。
#[derive(Debug, Clone)]
pub struct ContextAppend {
    pub id: String,
    pub session_id: String,
    pub anchor_message_id: String,
    pub seq: i64,
    pub kind: String,
    pub content: String,
    pub created_at: i64,
}

pub fn get_memory_snapshot(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<(String, String)>> {
    let row = conn
        .query_row(
            "SELECT base_json, seen_json FROM session_memory_snapshots WHERE session_id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

pub fn upsert_memory_snapshot(
    conn: &Connection,
    session_id: &str,
    base_json: &str,
    seen_json: &str,
) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO session_memory_snapshots
             (session_id, base_json, seen_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT(session_id) DO UPDATE SET
             base_json = excluded.base_json,
             seen_json = excluded.seen_json,
             updated_at = excluded.updated_at",
        params![session_id, base_json, seen_json, now],
    )?;
    Ok(())
}

pub fn delete_memory_snapshot(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM session_memory_snapshots WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

pub fn list_context_appends(conn: &Connection, session_id: &str) -> Result<Vec<ContextAppend>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, anchor_message_id, seq, kind, content, created_at
         FROM session_context_appends WHERE session_id = ?1
         ORDER BY seq ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |r| {
        Ok(ContextAppend {
            id: r.get(0)?,
            session_id: r.get(1)?,
            anchor_message_id: r.get(2)?,
            seq: r.get(3)?,
            kind: r.get(4)?,
            content: r.get(5)?,
            created_at: r.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn max_context_append_seq(conn: &Connection, session_id: &str) -> Result<i64> {
    let seq: i64 = conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM session_context_appends WHERE session_id = ?1",
        params![session_id],
        |r| r.get(0),
    )?;
    Ok(seq)
}

pub fn insert_context_append(conn: &Connection, row: &ContextAppend) -> Result<()> {
    conn.execute(
        "INSERT INTO session_context_appends
             (id, session_id, anchor_message_id, seq, kind, content, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            row.id,
            row.session_id,
            row.anchor_message_id,
            row.seq,
            row.kind,
            row.content,
            row.created_at,
        ],
    )?;
    Ok(())
}

pub fn delete_context_appends(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM session_context_appends WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

pub fn delete_context_appends_kind(
    conn: &Connection,
    session_id: &str,
    kind: &str,
) -> Result<()> {
    conn.execute(
        "DELETE FROM session_context_appends WHERE session_id = ?1 AND kind = ?2",
        params![session_id, kind],
    )?;
    Ok(())
}

pub fn get_section_snapshot(
    conn: &Connection,
    session_id: &str,
    kind: &str,
) -> Result<Option<(String, String)>> {
    let row = conn
        .query_row(
            "SELECT base, seen FROM session_section_snapshots
              WHERE session_id = ?1 AND kind = ?2",
            params![session_id, kind],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

pub fn upsert_section_snapshot(
    conn: &Connection,
    session_id: &str,
    kind: &str,
    base: &str,
    seen: &str,
    created_at: i64,
) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO session_section_snapshots
             (session_id, kind, base, seen, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(session_id, kind) DO UPDATE SET
             base = excluded.base,
             seen = excluded.seen,
             updated_at = excluded.updated_at",
        params![session_id, kind, base, seen, created_at, now],
    )?;
    Ok(())
}

pub fn delete_section_snapshots(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM session_section_snapshots WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

/// 清掉一个会话的快照和追加行。压缩、清空消息、删会话共用这一个落点。
pub fn reset_context_snapshot(conn: &Connection, session_id: &str) -> Result<()> {
    delete_memory_snapshot(conn, session_id)?;
    delete_context_appends(conn, session_id)?;
    delete_section_snapshots(conn, session_id)?;
    Ok(())
}

// ─────────────────────────── 产出 ───────────────────────────

/// 列表里的一行：产出本身 + 它来自哪个会话 + 那条消息还在不在。
///
/// 「消息还在不在」在 SQL 里一次算出来，而不是让前端拿 id 去猜：会话清空或删除
/// 之后记录要留着（文件还在），但「回到对话」必须跟着失效。
#[derive(Debug)]
pub struct OutputRow {
    pub output: crate::domain::Output,
    pub session_title: Option<String>,
    pub message_exists: bool,
}

const OUTPUT_COLS: &str = "o.id, o.session_id, o.message_id, o.kind, o.title, o.summary, \
     o.path, o.path_key, o.created_at";

fn output_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::domain::Output> {
    let kind: String = r.get(3)?;
    Ok(crate::domain::Output {
        id: r.get(0)?,
        session_id: r.get(1)?,
        message_id: r.get(2)?,
        // 认不出来的一律当文件：这是显示层，不值得为一条坏记录让整张列表读不出来。
        kind: crate::domain::OutputKind::parse(&kind).unwrap_or(crate::domain::OutputKind::File),
        title: r.get(4)?,
        summary: r.get(5)?,
        path: r.get(6)?,
        path_key: r.get(7)?,
        created_at: r.get(8)?,
    })
}

/// 登记一件产出。**按 `path_key` 全局去重**：同一个文件再次被做出来时，
/// 覆盖标题、介绍、来源消息和时间，不堆两行。
#[allow(clippy::too_many_arguments)]
pub fn upsert_output(
    conn: &Connection,
    session_id: &str,
    message_id: Option<&str>,
    kind: crate::domain::OutputKind,
    title: &str,
    summary: Option<&str>,
    path: &str,
    path_key: &str,
) -> Result<crate::domain::Output> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO outputs (id, session_id, message_id, kind, title, summary, path, path_key, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(path_key) DO UPDATE SET
             session_id = excluded.session_id,
             message_id = excluded.message_id,
             kind       = excluded.kind,
             title      = excluded.title,
             summary    = excluded.summary,
             path       = excluded.path,
             created_at = excluded.created_at",
        params![
            new_id(),
            session_id,
            message_id,
            kind.wire(),
            title,
            summary,
            path,
            path_key,
            now,
        ],
    )?;
    let out = conn
        .query_row(
            &format!("SELECT {OUTPUT_COLS} FROM outputs o WHERE o.path_key = ?1"),
            params![path_key],
            output_from_row,
        )
        .optional()?
        .ok_or_else(|| crate::error::KivaiError::Msg("产出刚落库就读不到了".into()))?;
    Ok(out)
}

pub fn list_outputs(conn: &Connection) -> Result<Vec<OutputRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {OUTPUT_COLS}, s.title,
                EXISTS(SELECT 1 FROM messages m WHERE m.id = o.message_id)
         FROM outputs o
         LEFT JOIN sessions s ON s.id = o.session_id
         ORDER BY o.created_at DESC, o.rowid DESC"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(OutputRow {
            output: output_from_row(r)?,
            session_title: r.get(9)?,
            message_exists: r.get::<_, i64>(10)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn get_output(conn: &Connection, id: &str) -> Result<Option<crate::domain::Output>> {
    Ok(conn
        .query_row(
            &format!("SELECT {OUTPUT_COLS} FROM outputs o WHERE o.id = ?1"),
            params![id],
            output_from_row,
        )
        .optional()?)
}

pub fn delete_output(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM outputs WHERE id = ?1", params![id])?;
    Ok(())
}

/// 批量删除产出记录。和 [`delete_output`] 一样**只删记录、不删文件**。
///
/// 一条一条删而不是拼 `IN (...)`：占位符个数不定，拼 SQL 是这一层唯一会引入
/// 注入面的写法；面板规模就几十条，这点开销无所谓。返回实际删掉的条数。
pub fn delete_outputs(conn: &Connection, ids: &[String]) -> Result<usize> {
    let mut n = 0;
    for id in ids {
        n += conn.execute("DELETE FROM outputs WHERE id = ?1", params![id])?;
    }
    Ok(n)
}

// ─────────────────────────── 记忆 ───────────────────────────

/// 一条记忆的所有列。**唯一一处 `SELECT` 列表**——加列时只改这里。
///
/// 之前每处查询各写一遍列名，加 `tier` 那次差点漏掉某一处（漏了的表现是
/// 「记忆列表里全都显示成日常记忆」，看着像分层没生效，其实是查询没取那一列）。
const MEMORY_COLS: &str = "id, content, source_session_id, created_at, updated_at, tier, hits, \
     source_sessions, corrected, from_tools, kind, status, promoted_at, last_recalled_at, \
     recall_count, support_count, superseded_by, embedding_stale, from_summary, \
     correction_pending, source_message_id, last_evidence_at";

/// 从一行里读出 `Memory`。**列的顺序必须和 `MEMORY_COLS` 一致。**
fn memory_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        content: r.get(1)?,
        source_session_id: r.get(2)?,
        created_at: r.get(3)?,
        updated_at: r.get(4)?,
        tier: Tier::from_db(&r.get::<_, String>(5)?),
        hits: r.get(6)?,
        source_sessions: r.get(7)?,
        // SQLite 没有 bool：0/1 ↔ false/true
        corrected: r.get::<_, i64>(8)? != 0,
        from_tools: r.get::<_, i64>(9)? != 0,
        kind: MemoryKind::from_db(&r.get::<_, String>(10)?),
        status: MemoryStatus::from_db(&r.get::<_, String>(11)?),
        promoted_at: r.get(12)?,
        last_recalled_at: r.get(13)?,
        recall_count: r.get(14)?,
        support_count: r.get(15)?,
        superseded_by: r.get(16)?,
        embedding_stale: r.get::<_, i64>(17)? != 0,
        from_summary: r.get::<_, i64>(18)? != 0,
        correction_pending: r.get::<_, i64>(19)? != 0,
        source_message_id: r.get(20)?,
        last_evidence_at: r.get(21)?,
    })
}

/// 插一条记忆。`from_tools` 是**来源**（见 `domain::Memory::from_tools`），
/// 由调用方判好了传进来——只有它手上有那段对话，判据
/// （`memory::tool_touched_tokens`）也因此留在 `memory` 那层。
pub fn insert_memory(
    conn: &Connection,
    content: &str,
    source_session_id: Option<&str>,
    tier: Tier,
    from_tools: bool,
) -> Result<Memory> {
    insert_row(
        conn,
        content,
        source_session_id,
        tier,
        from_tools,
        MemoryKind::Chunk,
        None,
        None,
        None,
    )
}

/// 插一条模型标成新事实的日常记忆（`kind = fact`，没有操作标记）。
///
/// 它和普通候选走同一层，面板上直接可见、可改；做梦 ETL 按 `kind` 把它沉淀成
/// 深度 fact，而不是 chunk。`relations` 是抽取时指出的关联目标，先原样存在
/// `mark_relations` 里，晋升时再核对快照补边（和带标记的承运行走同一份判据）。
pub fn insert_daily_fact(
    conn: &Connection,
    content: &str,
    source_session_id: Option<&str>,
    from_tools: bool,
    relations: &[RelationTarget],
) -> Result<Memory> {
    let relations_json = if relations.is_empty() {
        None
    } else {
        Some(serde_json::to_string(relations)?)
    };
    insert_row(
        conn,
        content,
        source_session_id,
        Tier::Daily,
        from_tools,
        MemoryKind::Fact,
        None,
        None,
        relations_json.as_deref(),
    )
}

/// 插一条带操作标记的日常记忆。
///
/// 标记和正文在**同一条 INSERT** 里落库：中途崩溃不会留下「内容进来了、操作
/// 丢了」的半截状态。丢了标记的 `delete` 会让用户明确要求删掉的东西继续存在。
/// （`add` 已经不走这里了：它落成普通 `kind = fact` 日常行，见
/// [`insert_daily_fact`]。）
pub fn insert_marked_daily(
    conn: &Connection,
    content: &str,
    source_session_id: Option<&str>,
    from_tools: bool,
    mark: MemoryMark,
    target_id: Option<&str>,
    target_snapshot: Option<&str>,
    // promote 专用：同槽位已有 fact 的 id + 抽取时快照。其余操作传 None。
    fact_target: Option<(&str, &str)>,
    // 模型给 update / promote 指出的关联目标。空切片 = 这条操作没有关联。
    relations: &[RelationTarget],
) -> Result<Memory> {
    let relations_json = if relations.is_empty() {
        None
    } else {
        Some(serde_json::to_string(relations)?)
    };
    insert_row(
        conn,
        content,
        source_session_id,
        Tier::Daily,
        from_tools,
        MemoryKind::Chunk,
        Some((mark, target_id, target_snapshot)),
        fact_target,
        relations_json.as_deref(),
    )
}

fn insert_row(
    conn: &Connection,
    content: &str,
    source_session_id: Option<&str>,
    tier: Tier,
    from_tools: bool,
    kind: MemoryKind,
    mark: Option<(MemoryMark, Option<&str>, Option<&str>)>,
    fact_target: Option<(&str, &str)>,
    relations: Option<&str>,
) -> Result<Memory> {
    let id = new_id();
    let now = now_ms();
    let (mark_db, target, snapshot, mark_at): (
        Option<&str>,
        Option<&str>,
        Option<&str>,
        Option<i64>,
    ) = match mark {
        Some((m, t, s)) => (Some(m.as_db()), t, s, Some(now)),
        None => (None, None, None, None),
    };
    let (fact_target_id, fact_target_snapshot) = match fact_target {
        Some((id, snapshot)) => (Some(id), Some(snapshot)),
        None => (None, None),
    };
    conn.execute(
        "INSERT INTO memories
           (id, content, source_session_id, created_at, updated_at, tier, hits, source_sessions,
            corrected, from_tools, kind, mark, mark_target_id, mark_target_snapshot,
            mark_fact_target_id, mark_fact_target_snapshot, mark_relations, mark_at)
         VALUES (?1, ?2, ?3, ?4, ?4, ?5, 0, 0, 0, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            id,
            content,
            source_session_id,
            now,
            tier.as_db(),
            from_tools,
            kind.as_db(),
            mark_db,
            target,
            snapshot,
            fact_target_id,
            fact_target_snapshot,
            relations,
            mark_at
        ],
    )?;
    Ok(Memory {
        id,
        content: content.to_string(),
        source_session_id: source_session_id.map(str::to_string),
        source_message_id: None,
        created_at: now,
        updated_at: now,
        tier,
        kind,
        status: MemoryStatus::Active,
        promoted_at: None,
        last_recalled_at: None,
        last_evidence_at: None,
        recall_count: 0,
        support_count: 1,
        superseded_by: None,
        embedding_stale: false,
        from_summary: false,
        correction_pending: false,
        hits: 0,
        source_sessions: 0,
        corrected: false,
        from_tools,
    })
}

/// 全部记忆，按更新时间倒序。
///
/// **只给测试用**：生产注入走 [`list_recent_daily`]（日常面板/整理判重）和
/// `turn::prepare` 的召回，没有任何一处需要「整库一口气读出来」。
#[cfg(test)]
pub fn list_memories(conn: &Connection) -> Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memories ORDER BY updated_at DESC"
    ))?;
    let rows = stmt.query_map([], |r| memory_from_row(r))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 最近的 `limit` 条普通日常记忆（不含带操作标记的承运行），按更新时间倒序。
///
/// 注入和抽取判重都只要「最近的一批」：全量读在 C 档下会越来越慢——升级前那批
/// 未处理的旧日常永远不会被删。比窗口更老的未处理行不参与判重，新提到的内容会
/// 新插一条，之后再走正常 ETL。
pub fn list_recent_daily(conn: &Connection, limit: usize) -> Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'daily' AND mark IS NULL
          ORDER BY updated_at DESC LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit as i64], |r| memory_from_row(r))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 最近一批**还没进深度层**的日常记忆（`promoted_at IS NULL`），按更新时间倒序。
///
/// 日常注入只该看见这一批：已经晋升过的行，内容由深度层负责召回，再按「最近」
/// 注入一遍会重复，而且用户改了面板之后深度同步有延迟，会看到新旧两份说法。
pub fn list_recent_unpromoted_daily(conn: &Connection, limit: usize) -> Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'daily' AND mark IS NULL AND promoted_at IS NULL
          ORDER BY updated_at DESC, id ASC LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit as i64], |r| memory_from_row(r))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 按层取。梦境只对 `Tier::Deep` 下手，日常那层对它永远是只读的。
///
/// 带操作标记的日常记忆**不在这里返回**：它们不是「普通日常」，正在等
/// `deep::flush` 按模型的意思写进深度层。月度清理是唯一的例外，它必须看到带标记
/// 的行，单独走 [`list_daily_memories_for_cleanup`]。
///
/// **只给测试用**：生产里日常注入和整理判重走 [`list_recent_daily`]（带窗口，
/// 不会随着未处理的旧行越读越慢），深度注入走 `turn::prepare` 的召回。整层一口气
/// 读出来只在测试里用来断言库里的最终状态。
#[cfg(test)]
pub fn list_memories_by_tier(conn: &Connection, tier: Tier) -> Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = ?1 AND (tier != 'daily' OR mark IS NULL)
          ORDER BY updated_at DESC"
    ))?;
    let rows = stmt.query_map(params![tier.as_db()], |r| memory_from_row(r))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 月度清理要看的一行日常记忆：本体 + 它是否还挂着梦境的操作标记 / 手动编辑。
///
/// 这是**唯一**故意把带标记行一起取出来的入口。原因：挂着标记只说明「在等
/// `deep::flush`」，手动编辑只说明「在等同步」，都不能变成「永远不处理」——
/// 梦境一直没跑到它（比如这段时间一直没开梦境），它就该和普通日常一样按保留期
/// 到期删除。先到先得，见 [`crate::memory::cleanup_daily_once`]。
#[derive(Debug)]
pub struct CleanupDaily {
    pub memory: Memory,
    pub marked: bool,
    /// 这条有过一次还没同步完的手动编辑。和 `marked` 一样**不享受**
    /// 「没晋升就永远不删」的豁免——用户明确要求它只重算日常生命周期。
    pub manual: bool,
}

pub fn list_daily_memories_for_cleanup(conn: &Connection) -> Result<Vec<CleanupDaily>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS}, mark IS NOT NULL, manual_edit_at IS NOT NULL FROM memories
          WHERE tier = 'daily'
          ORDER BY updated_at DESC"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(CleanupDaily {
            memory: memory_from_row(r)?,
            marked: r.get::<_, i64>(22)? != 0,
            manual: r.get::<_, i64>(23)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 记忆面板要的一行：记忆本身 + 「来源会话/来源消息还在不在」。
///
/// 和 [`OutputRow`] 同一个理由：存在性在 SQL 里一次算完，别让前端拿 id 去猜。
/// 会话被删和消息被清空是**两件事**：前者跳转按钮整个失效，后者还能打开会话。
#[derive(Debug)]
pub struct MemoryRow {
    pub memory: Memory,
    pub session_exists: bool,
    pub message_exists: bool,
}

/// 一条带操作标记的日常记忆。`flush` 只认这一种形状。
#[derive(Debug, Clone)]
pub struct MarkedDaily {
    pub memory: Memory,
    pub mark: MemoryMark,
    pub target_id: Option<String>,
    pub target_snapshot: Option<String>,
    /// `promote` 专用：同槽位已有 fact 的 id + 抽取时快照。空 = 新建 fact。
    pub fact_target_id: Option<String>,
    pub fact_target_snapshot: Option<String>,
    /// 模型给 add/update/promote 指出的关联目标，已经带着抽取那一刻的正文快照。
    /// 解析不出来就当没有关联——边是辅助信息，不能因此挡住主操作。
    pub relations: Vec<RelationTarget>,
    pub attempts: i64,
    pub last_error: Option<String>,
}

/// 所有带标记的日常记忆，按标记时间从早到晚处理。
///
/// 认不出来的标记（手工改库/未来版本回退）不会被当成任何操作：清掉标记，
/// 让它退回普通日常，内容和内容所代表的记忆都还在。
pub fn list_marked_daily(conn: &Connection) -> Result<Vec<MarkedDaily>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS}, mark, mark_target_id, mark_target_snapshot, mark_relations,
                mark_attempts, mark_last_error, mark_fact_target_id, mark_fact_target_snapshot
         FROM memories
         WHERE tier = 'daily' AND mark IS NOT NULL
         ORDER BY mark_at ASC, updated_at ASC"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            memory_from_row(r)?,
            r.get::<_, String>(22)?,
            r.get::<_, Option<String>>(23)?,
            r.get::<_, Option<String>>(24)?,
            r.get::<_, Option<String>>(25)?,
            r.get::<_, i64>(26)?,
            r.get::<_, Option<String>>(27)?,
            r.get::<_, Option<String>>(28)?,
            r.get::<_, Option<String>>(29)?,
        ))
    })?;
    let mut out = Vec::new();
    let mut unknown = Vec::new();
    for row in rows {
        let (
            memory,
            raw,
            target_id,
            target_snapshot,
            relations,
            attempts,
            last_error,
            fact_target_id,
            fact_target_snapshot,
        ) = row?;
        let relations = relations
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        match MemoryMark::from_db(&raw) {
            Some(mark) => out.push(MarkedDaily {
                memory,
                mark,
                target_id,
                target_snapshot,
                fact_target_id,
                fact_target_snapshot,
                relations,
                attempts,
                last_error,
            }),
            None => unknown.push(memory.id),
        }
    }
    for id in unknown {
        clear_daily_mark(conn, &id)?;
    }
    Ok(out)
}

/// 记一次处理失败。返回累计尝试次数，调用方据此决定是否降级。
pub fn record_mark_failure(conn: &Connection, id: &str, error: &str) -> Result<i64> {
    conn.execute(
        "UPDATE memories
            SET mark_attempts = mark_attempts + 1, mark_last_error = ?2
          WHERE id = ?1",
        params![id, error],
    )?;
    Ok(conn
        .query_row(
            "SELECT mark_attempts FROM memories WHERE id = ?1",
            params![id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// 把标记清掉，让这一行退回普通日常。**正文一个字都不动**——`update`/`dedupe`
/// 在目标快照对不上时走这条路，宁可少改一次深度层，也不能覆盖别人的内容。
pub fn clear_daily_mark(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE memories
            SET mark = NULL, mark_target_id = NULL, mark_target_snapshot = NULL,
                mark_fact_target_id = NULL, mark_fact_target_snapshot = NULL,
                mark_relations = NULL, mark_at = NULL, mark_attempts = 0, mark_last_error = NULL
          WHERE id = ?1 AND tier = 'daily'",
        params![id],
    )?;
    Ok(())
}

/// `promote` 连续失败到顶时的兜底：把承运行改成一条普通日常 fact，等做梦 ETL
/// 按事实晋升。**保留 `mark_relations`**（ETL 晋升时会核对快照补边），只清掉
/// 操作标记本身——标记不清，这条行永远不会进 ETL。
pub fn demote_promote_to_fact(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE memories
            SET kind = 'fact', mark = NULL, mark_target_id = NULL,
                mark_target_snapshot = NULL, mark_fact_target_id = NULL,
                mark_fact_target_snapshot = NULL, mark_at = NULL,
                mark_attempts = 0, mark_last_error = NULL
          WHERE id = ?1 AND tier = 'daily'",
        params![id],
    )?;
    Ok(())
}

/// 面板只显示**没有操作标记**的普通日常记忆。
///
/// 带 `mark` 的行正在等 `deep::flush` 写进深度层，处理完连承运行一起清掉；它们
/// 不是「普通日常」，展示在面板上只会让人以为可以像普通记忆一样编辑或删除。
/// 批量清理同样跳过它们（见 [`delete_memory`]）：面板上根本点不到，
/// 删的时候也不能把待写的事实、待执行的删除一起丢掉。
pub fn list_daily_memory_rows(conn: &Connection) -> Result<Vec<MemoryRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS},
                EXISTS(SELECT 1 FROM sessions s WHERE s.id = memories.source_session_id),
                EXISTS(SELECT 1 FROM messages msg WHERE msg.id = memories.source_message_id)
         FROM memories
         WHERE tier = 'daily' AND mark IS NULL
         ORDER BY updated_at DESC"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(MemoryRow {
            memory: memory_from_row(r)?,
            session_exists: r.get::<_, i64>(22)? != 0,
            message_exists: r.get::<_, i64>(23)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 记下这条记忆是从哪条消息抽出来的（面板上的「跳到来源消息」用）。
///
/// 放在插入之后单独更新，而不是给 `insert_memory` 加参数：调用它的大多是测试，
/// 真正有消息可指的只有 `organize_once` 一处（摘要导入 2026-11-19 已删除，
/// 老库里 `from_summary = 1` 的行仍保留当时的锚点）。
pub fn set_memory_source_message(
    conn: &Connection,
    id: &str,
    message_id: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE memories SET source_message_id = ?2 WHERE id = ?1",
        params![id, message_id],
    )?;
    Ok(())
}

/// 又抽到了一条已经存在的记忆：计数 +1，并刷新时间。
///
/// ## 为什么 `updated_at` 要跟着刷新
/// 这是「月度清理不误删」那条设计的**全部依据**：反复被提到的事实（「主力语言是
/// Rust」这种隔三差五就会出现的）会因为这里一直在刷新而永远年轻，只有一次性的、
/// 之后再没出现过的才会到期。按 `created_at` 判龄的话，一条长期有效的偏好在第
/// 30 天会被无差别删掉。
///
/// ## `source_sessions` 怎么算
/// 要的是「来自几个**不同**会话」，不是「被几个会话提到过几次」。所以拿
/// `last_session_id` 挡一下：和上次同一个会话就不加（`organize_once` 是每轮
/// 结束都跑的，同一个会话会连着撞很多次，不挡的话这个信号几轮就爆表了）。
///
/// 代价说清楚：这只挡**相邻**的重复。A 会话、B 会话、再回 A 会话，会被算成两个
/// 不同会话。要精确得存一份会话 id 集合，为一个只会被拿来跟 `2` 比的信号不值得。
/// 偏的方向是「更容易凑够跨会话」：可能把一条其实只在两个会话里来回说的日常判成
/// fact。多沉淀一条的代价远小于漏掉该记的——后者用户看到的是「它怎么没记住」。
///
/// 整个判断写在**一句 SQL** 里而不是先读后写：两次读之间那条记忆可能被别的
/// 路径改掉（手动编辑、月度清理），先读后写会把那次改动盖回去。
/// 判重命中、且候选正文更完整时，把新正文并进旧行。
///
/// 和 [`bump_memory_hit`] 的区别只有正文和 `promoted_at`：这条行可能已经被 ETL
/// 处理过（`promoted_at` 有值），但新并进来的半句没有。不清掉 `promoted_at` 的话，
/// ETL 不会再看它一眼，新信息就跟着旧行一起被当成「已沉淀」——那正是「命中即丢弃」
/// 换了个地方发生。`corrected` 不动：这是同一件事说得更全，不是用户更正。
pub fn merge_daily_content(
    conn: &Connection,
    id: &str,
    content: &str,
    session_id: Option<&str>,
) -> Result<usize> {
    let n = conn.execute(
        "UPDATE memories
            SET content = ?2,
                updated_at = ?3,
                promoted_at = NULL,
                embedding_stale = 1,
                hits = hits + 1,
                source_sessions = source_sessions + (
                    CASE
                        WHEN ?4 IS NULL THEN 0
                        WHEN ?4 = source_session_id THEN 0
                        WHEN ?4 = last_session_id THEN 0
                        ELSE 1
                    END
                ),
                last_session_id = COALESCE(?4, last_session_id)
          WHERE id = ?1 AND tier = 'daily' AND mark IS NULL",
        params![id, content, now_ms(), session_id],
    )?;
    Ok(n)
}

pub fn bump_memory_hit(conn: &Connection, id: &str, session_id: Option<&str>) -> Result<()> {
    // `CASE` 里那几个 `=` 和 NULL 比较时结果是 NULL（不是 false），所以
    // 「来源会话是空的」这种情况会自然落到 `ELSE 1` —— 那是**对的**：
    // 一条不知道来自哪儿的记忆，这次从一个具体会话里被抽到了，确实多了一个来源。
    conn.execute(
        "UPDATE memories
            SET hits = hits + 1,
                updated_at = ?2,
                source_sessions = source_sessions + (
                    CASE
                        WHEN ?3 IS NULL THEN 0
                        WHEN ?3 = source_session_id THEN 0
                        WHEN ?3 = last_session_id THEN 0
                        ELSE 1
                    END
                ),
                last_session_id = COALESCE(?3, last_session_id)
          WHERE id = ?1",
        params![id, now_ms(), session_id],
    )?;
    Ok(())
}


/// 批量硬删。**没有回收站**——用户明确选了不留保险，保障只有 `dreams` 日志。
///
/// 一条一条删而不是 `WHERE id IN (...)`：批量的 SQL 要拼字符串（占位符个数不定），
/// 而拼字符串是这一层里唯一会引入注入面的写法。记忆总量是几十上百条，这点开销无所谓。
pub fn delete_memories(conn: &Connection, ids: &[String]) -> Result<usize> {
    let mut n = 0;
    for id in ids {
        // 显式删向量，不把寿命押在 `foreign_keys` 这个连接级开关上：历史上
        // 任何一次没打开开关的连接都可能留下孤儿向量，而它们是纯占空间。
        conn.execute("DELETE FROM memory_vectors WHERE memory_id = ?1", params![id])?;
        // 深度条目硬删后，指向它的来源链接已经无处可指；按 `deep_id` 清掉。
        // 同一条语句对日常 id 无影响（日常只出现在 `daily_id` 列，那一侧是
        // 有意保留的历史，不在这里删）。
        conn.execute(
            "DELETE FROM memory_links WHERE deep_id = ?1",
            params![id],
        )?;
        // 关联边两个端点都要清：这条 id 可能出现在任何一侧。
        conn.execute(
            "DELETE FROM memory_relations WHERE from_id = ?1 OR to_id = ?1",
            params![id],
        )?;
        n += conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
    }
    if n > 0 {
        crate::vector_cache::bump();
    }
    Ok(n)
}

/// 标记处理成功后，把这条日常记忆**整条**清掉。
///
/// 必须和深度写入在同一个事务里：深度层写成功了、日常行还在，下一轮会被当成
/// 新证据再处理一遍（`add` 会重复记一条事实）；反过来日常行先没了、深度写入
/// 失败，内容就丢了。调用方负责包事务。
///
/// 三样一起删：向量、指向它的来源链接、行本身。`memory_links` 里以它作
/// `deep_id` 的行不存在（它是日常行），不用管。
pub fn purge_daily_row(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM memory_vectors WHERE memory_id = ?1",
        params![id],
    )?;
    conn.execute(
        "DELETE FROM memory_links WHERE daily_id = ?1",
        params![id],
    )?;
    conn.execute(
        "DELETE FROM memories WHERE id = ?1 AND tier = 'daily'",
        params![id],
    )?;
    crate::vector_cache::bump();
    Ok(())
}

pub fn record_dream(conn: &Connection, dream: &Dream) -> Result<()> {
    conn.execute(
        "INSERT INTO dreams (id, run_at, phase, detail_json) VALUES (?1, ?2, ?3, ?4)",
        params![
            dream.id,
            dream.run_at,
            dream.phase,
            serde_json::to_string(&dream.detail)?
        ],
    )?;
    Ok(())
}

/// 读做梦日志，倒序。
///
/// ## 为什么是 `#[cfg(test)]`
///
/// 用户 2026-10-16 定的：梦境日志在界面上**一个字都不提**，`list_dreams` 这个命令
/// 和面板上那块 UI 全删了。但 `dreams` 表和 [`record_dream`] 都**留着**——它是做梦
/// 那套不可逆写入的唯一事后证据（`deep::dream` 模块头上有这段交代），排查时要能查库。
///
/// 于是读者只剩测试：`deep::dream` 里那几条「这次该不该记一笔」的断言全用这个函数。
/// 放在 `#[cfg(test)]` 里而不是删掉，是为了让那些断言继续用同一份行映射
/// （读列、解 `detail_json`），不必在测试里再抄一遍 SQL。
#[cfg(test)]
pub fn list_dreams(conn: &Connection, limit: usize) -> Result<Vec<Dream>> {
    let mut stmt = conn.prepare(
        "SELECT id, run_at, phase, detail_json FROM dreams ORDER BY run_at DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], |r| {
        Ok(Dream {
            id: r.get(0)?,
            run_at: r.get(1)?,
            phase: r.get(2)?,
            detail: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 这一行的层。给「面板只能碰日常记忆」那道闸门用（见 `commands::update_memory`）。
///
/// 查不到返回 `None`——调用方必须把它当成「这条不在了」，不能当成「那就不拦了」。
pub fn memory_tier(conn: &Connection, id: &str) -> Result<Option<Tier>> {
    let mut stmt = conn.prepare("SELECT tier FROM memories WHERE id = ?1")?;
    let v = stmt
        .query_row(params![id], |r| r.get::<_, String>(0))
        .optional()?;
    Ok(v.map(|s| Tier::from_db(&s)))
}

/// 这一行上的深度操作标记（没有或查不到都是 `None`）。给面板「改/删被拒」时
/// 解释原因用：面板不显示带标记的行，但旧界面或别的调用方仍可能拿着 id 来。
pub fn memory_mark(conn: &Connection, id: &str) -> Result<Option<MemoryMark>> {
    let raw = conn
        .query_row(
            "SELECT mark FROM memories WHERE id = ?1",
            params![id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(raw.as_deref().and_then(MemoryMark::from_db))
}

/// 改一条**普通日常**记忆的内容（面板上的编辑）。返回改动的行数。
///
/// ## 层和标记为什么写在 `WHERE` 里，而不是「先查一查再改」
///
/// 因为查和改之间这一行可能已经不在了、层已经变了，或者刚被打上深度操作标记。
/// 条件在语句执行的那一刻判定，就不会把面板上的一次编辑写进「只能做梦改」的
/// 长期层，也不会改掉一条已经隐藏、正等着写进深度层的承运行。
///
/// 返回行数正是为了让调用方**分得清**「改着了」「这条是长期记忆，不给改」
/// 「这条在等深度处理 / 不在了」——这几种在界面上该说不同的话。
pub fn update_memory(conn: &Connection, id: &str, content: &str) -> Result<usize> {
    let now = now_ms();
    let n = conn.execute(
        // 面板上改内容 = 用户亲自校准过。这里走独立的 `manual_edit_at` 队列，
        // **不再复用 `correction_pending`**：那条队列会改变日常行的显示/清理语义，
        // 而用户要求这条改过的日常仍然留在面板上、按正常保留期到期。
        //
        // 同一次写里清掉 `correction_pending`：如果这条恰好还有一次对话更正没传播，
        // 面板这次编辑就是更晚的一次用户动作，以面板内容为准。
        "UPDATE memories SET content = ?2, updated_at = ?4,
                             corrected = 1, correction_pending = 0,
                             manual_edit_at = ?4, embedding_stale = 1
          WHERE id = ?1 AND tier = ?3 AND mark IS NULL",
        params![id, content, Tier::Daily.as_db(), now],
    )?;
    Ok(n)
}

/// 删一条**普通日常**记忆。返回删掉的行数，理由同 [`update_memory`]（这里的层和
/// 标记判定更是硬性的：面板上没有删长期记忆的入口，隐藏的承运行也不该被旧界面
/// 按 id 删掉）。
pub fn delete_memory(conn: &Connection, id: &str) -> Result<usize> {
    // 先确认这一行确实是**无标记的**日常记忆，再删向量和行——顺序反了的话，
    // 一条深度记忆的向量会被这里单独删掉，而正文还在（召回从此永远缺它）。
    let is_daily = conn
        .query_row(
            "SELECT tier FROM memories WHERE id = ?1 AND mark IS NULL",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|t| t == Tier::Daily.as_db())
        .unwrap_or(false);
    if !is_daily {
        return Ok(0);
    }
    conn.execute("DELETE FROM memory_vectors WHERE memory_id = ?1", params![id])?;
    // 日常行没了，指向它的来源链接无处可指；不管深度条目删不删，这些边都要清。
    conn.execute("DELETE FROM memory_links WHERE daily_id = ?1", params![id])?;
    let n = conn.execute(
        "DELETE FROM memories WHERE id = ?1 AND tier = ?2 AND mark IS NULL",
        params![id, Tier::Daily.as_db()],
    )?;
    Ok(n)
}

/// 批量删面板上的**普通日常**记忆。`delete_memory` 的批量版：逐条走同一道
/// 层和标记判定，混进来的长期行或待处理行会被跳过，返回实际删掉的条数。
///
/// 一条一条删而不是 `WHERE id IN (...)`：理由同 [`delete_memories`]——批量占位符
/// 要拼字符串，是这一层里唯一会引入注入面的写法；面板规模就几十条。
///
/// 面板的批量删除现在走 `commands::delete_daily_memories`（还要处理深度联动），
/// 这里只剩测试在用。
#[cfg(test)]
pub fn delete_daily_memories(conn: &Connection, ids: &[String]) -> Result<usize> {
    let mut n = 0;
    for id in ids {
        n += delete_memory(conn, id)?;
    }
    if n > 0 {
        crate::vector_cache::bump();
    }
    Ok(n)
}

/// 用户当场纠正了一条记忆：**原地**改内容，并打上「用户更正过」的标记。
///
/// ## 为什么不「删掉旧的、插一条新的」
/// `hits` / `source_sessions` 是「这条被反复提到过」的信号（也是 ETL 决定
/// chunk / fact 的证据）。
/// 删了重插就全归零——而**被更正过的那条恰恰是最该被反复确认的**：它是用户亲自
/// 校准过的版本。原地改把 id 和这两个计数都保住了，界面上也是同一条变了内容，
/// 不是「少了一条又多了不知所云的一条」。
///
/// ## 为什么 `WHERE` 里还要卡层
/// 调用方拿的是**日常**那份列表去匹配的，正常永远命中日常行。这里再卡一道是因为
/// 这个函数会**改内容**：万一哪天有人拿它去改长期记忆，那是做梦才有的权力
/// （见 `deep::dream`），不该从这条路过。返回改动的行数，调用方可以据此判断
/// 「到底改着没有」。
pub fn correct_memory(
    conn: &Connection,
    id: &str,
    content: &str,
    from_tools: bool,
) -> Result<usize> {
    let n = conn.execute(
        // `from_tools` 是 **或** 上去的，不是覆盖：那是**来源**，不是内容属性。
        // 一条从工作目录里来的记忆，用户把它编辑得更笼统了，它也还是从那儿来的
        // ——而这一列唯一的用处就是「关着深度AI 时要不要把它封存」，宁可多封
        // 也不能让一条知道工作目录的记忆从缝里漏回提示词。
        // 对话里后来又纠正了一次：它就是更晚的一次用户动作，把还没同步的
        // 面板编辑标记清掉，避免手动同步和更正传播抢同一条（后发生的为准）。
        "UPDATE memories SET content = ?2, corrected = 1, updated_at = ?3,
                             from_tools = from_tools | ?5,
                             correction_pending = 1, manual_edit_at = NULL,
                             embedding_stale = 1
          WHERE id = ?1 AND tier = ?4",
        params![id, content, now_ms(), Tier::Daily.as_db(), from_tools],
    )?;
    Ok(n)
}

// ─────────────────────── 向量记忆 / embedding ───────────────────────

fn endpoint_kind_from_db(s: &str) -> EndpointKind {
    // embedding 接入点只有 local/cloud/builtin 三种；新枚举值原样透传，
    // 免得以后给 embedding 加自定义服务商时又改一遍。
    EndpointKind::from_db(s)
}

/// 数据库里的 embedding 接入点行。`api_key_enc` 是 DPAPI 密文。
#[derive(Debug, Clone)]
pub struct EmbeddingEndpointRow {
    pub id: String,
    pub kind: EndpointKind,
    pub label: String,
    pub base_url: String,
    pub protocol: Protocol,
    pub model: String,
    pub dim: u32,
    pub api_key_enc: Vec<u8>,
}

impl EmbeddingEndpointRow {
    pub fn to_public(self) -> EmbeddingEndpoint {
        EmbeddingEndpoint {
            id: self.id,
            kind: self.kind,
            label: self.label,
            base_url: self.base_url,
            protocol: self.protocol,
            model: self.model,
            dim: self.dim,
            has_api_key: !self.api_key_enc.is_empty(),
        }
    }
}

/// 取当前配置的 embedding 接入点。表里正常只有一行；多行时取最后更新的那个。
pub fn get_embedding_endpoint(conn: &Connection) -> Result<Option<EmbeddingEndpointRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, label, base_url, protocol, model, dim, api_key_enc
           FROM embedding_endpoints ORDER BY updated_at DESC LIMIT 1",
    )?;
    let row = stmt
        .query_row([], |r| {
            Ok(EmbeddingEndpointRow {
                id: r.get(0)?,
                kind: endpoint_kind_from_db(&r.get::<_, String>(1)?),
                label: r.get(2)?,
                base_url: r.get(3)?,
                protocol: Protocol::from_str(&r.get::<_, String>(4)?),
                model: r.get(5)?,
                dim: r.get::<_, i64>(6)? as u32,
                api_key_enc: r.get::<_, Option<Vec<u8>>>(7)?.unwrap_or_default(),
            })
        })
        .optional()?;
    Ok(row)
}

/// `api_key_enc` 为 `None` = 不改 Key；`Some(vec![])` = 清空；`Some(密文)` = 设置。
#[allow(clippy::too_many_arguments)]
pub fn upsert_embedding_endpoint(
    conn: &Connection,
    id: &str,
    kind: EndpointKind,
    label: &str,
    base_url: &str,
    protocol: Protocol,
    model: &str,
    dim: u32,
    api_key_enc: Option<&[u8]>,
) -> Result<()> {
    let now = now_ms();
    match api_key_enc {
        None => {
            conn.execute(
                "INSERT INTO embedding_endpoints
                   (id, kind, label, base_url, protocol, model, dim, api_key_enc, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   kind = excluded.kind,
                   label = excluded.label,
                   base_url = excluded.base_url,
                   protocol = excluded.protocol,
                   model = excluded.model,
                   dim = excluded.dim,
                   updated_at = excluded.updated_at",
                params![
                    id,
                    kind.as_str(),
                    label,
                    base_url,
                    protocol.as_str(),
                    model,
                    dim,
                    now
                ],
            )?;
        }
        Some(enc) => {
            conn.execute(
                "INSERT INTO embedding_endpoints
                   (id, kind, label, base_url, protocol, model, dim, api_key_enc, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   kind = excluded.kind,
                   label = excluded.label,
                   base_url = excluded.base_url,
                   protocol = excluded.protocol,
                   model = excluded.model,
                   dim = excluded.dim,
                   api_key_enc = excluded.api_key_enc,
                   updated_at = excluded.updated_at",
                params![
                    id,
                    kind.as_str(),
                    label,
                    base_url,
                    protocol.as_str(),
                    model,
                    dim,
                    enc,
                    now
                ],
            )?;
        }
    }
    Ok(())
}

pub fn delete_embedding_endpoint(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM embedding_endpoints", [])?;
    Ok(())
}

/// 写一条向量。`vector` 必须已经 L2 归一化（归一化在 `embedding` 模块做）。
///
/// 表里只存单位向量是召回层纯点积的前提（见 `embedding::cosine`），所以在
/// 写入口把约定钉住：debug 构建里范数不对就直接炸，避免以后有人绕过
/// `embed_batch` 写进未归一化的向量、却只在排序结果上看出一堆怪值。
pub fn upsert_vector(
    conn: &Connection,
    memory_id: &str,
    model: &str,
    vector: &[f32],
    dim: u32,
) -> Result<()> {
    debug_assert!(
        {
            let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            // 零向量放行：`normalize` 对零输入原样返回零向量，召回时点积为 0。
            norm <= f32::EPSILON || (norm - 1.0).abs() < 1e-3
        },
        "memory_vectors 只接受单位向量，实际范数 {}",
        vector.iter().map(|x| x * x).sum::<f32>().sqrt()
    );

    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for v in vector {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    conn.execute(
        "INSERT INTO memory_vectors (memory_id, model, dim, vector, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(memory_id, model) DO UPDATE SET
           dim = excluded.dim,
           vector = excluded.vector,
           created_at = excluded.created_at",
        params![memory_id, model, dim, bytes, now_ms()],
    )?;
    conn.execute(
        "UPDATE memories SET embedding_stale = 0 WHERE id = ?1",
        params![memory_id],
    )?;
    // 向量变了：召回缓存下一次必须重读，不能继续拿旧值打分。
    crate::vector_cache::bump();
    Ok(())
}

/// 删掉所有记忆向量。换 embedding 模型 / 恢复默认时用。
///
/// 向量是派生数据：正文在 `memories` 里，一条不动；新向量之后按当前模型重算。
/// 不按模型分别留：旧模型和服务商可能换了空间，留着只会占空间，而且用户明确
/// 要求换模型时把旧索引清掉。
pub fn delete_all_vectors(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM memory_vectors", [])?;
    crate::vector_cache::bump();
    Ok(())
}

fn decode_vector(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// 换了 embedding 模型之后，所有没有当前模型向量的记忆都标成 stale。
pub fn mark_stale_without_model(conn: &Connection, model: &str) -> Result<()> {
    conn.execute(
        "UPDATE memories SET embedding_stale = 1
          WHERE NOT EXISTS (
            SELECT 1 FROM memory_vectors v
             WHERE v.memory_id = memories.id AND v.model = ?1
          )",
        params![model],
    )?;
    Ok(())
}

/// 已经收下、正在等深度流程处理的日常行（带 mark）。
///
/// 这些行不出现在记忆面板，也不进 [`count_unprocessed_daily`]——两条队列走的是
/// 不同路径。但用户仍然需要知道「有 N 条在等」，否则面板上看不见、状态页也不报，
/// 积压就彻底消失了。
pub fn count_queued_marked_daily(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM memories WHERE tier = 'daily' AND mark IS NOT NULL",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// 还没被做梦处理过的日常记忆条数。带标记的不算：它们走 flush，不走批量 ETL。
/// 手动编辑待同步的也不算：它们走 [`list_manual_edited_daily`] 的紧急队列。
pub fn count_unprocessed_daily(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM memories
          WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
            AND manual_edit_at IS NULL",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// 同上，但只要 `created_at >= since` 的那些。`since = None` 等于不筛。
///
/// 升级上来的老库要靠它把「回填之前不许自动消化」落成 SQL：425 条老日常的
/// `created_at` 都早于升级时间，正常做梦不该看见它们。
pub fn count_unprocessed_daily_since(conn: &Connection, since: Option<i64>) -> Result<usize> {
    let n = match since {
        Some(s) => conn.query_row(
            "SELECT COUNT(*) FROM memories
              WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
                AND manual_edit_at IS NULL AND created_at >= ?1",
            params![s],
            |r| r.get::<_, i64>(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM memories
              WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
                AND manual_edit_at IS NULL",
            [],
            |r| r.get::<_, i64>(0),
        )?,
    };
    Ok(n as usize)
}

/// 用户更正过、还没传播到深度层的日常记忆条数（做梦的立即触发条件）。
pub fn count_pending_corrections(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM memories
          WHERE tier = 'daily' AND correction_pending = 1",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// 用户在面板上手动改过、还没同步进深度 chunk 的日常记忆条数。
///
/// 和 `pending_corrections` 一样是做梦的立即触发条件：保存后尽快跑一次，
/// 不等 30 条；做梦关着就留在队列里，打开后再处理。
pub fn count_manual_edits(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM memories
          WHERE tier = 'daily' AND mark IS NULL AND manual_edit_at IS NOT NULL",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// 某个时间点之前创建、还没处理的日常记忆条数（界面上的「待回填」）。
///
/// `before` 传 [`DAILY_ADMISSION_SINCE_KEY`] 的时间戳：入口过滤上线前攒下的
/// 未处理日常（含更早的向量升级存量）都归这一档，只能手动删或点「开始回填」。
/// 和正常队列用 `>=` 互补，界面上两个数字不会重叠、也不会漏。
///
/// 和 `pending_daily` 分开：新库里的 pending 全是新对话产生的，不该显示成
/// 「还有 N 条旧记忆，要不要回填」。
pub fn count_unprocessed_daily_before(conn: &Connection, before: i64) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM memories
          WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
            AND manual_edit_at IS NULL AND created_at < ?1",
        params![before],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// 最老的未处理日常记忆的 `updated_at`（保留期到期检查用）。
///
/// `since` 限定只看 `created_at >= since` 的那些（`None` = 全部）。做梦用它
/// 判断「最老的 pending 是不是已经超过当前保留档位」——宽限期之后创建的才
/// 算数，升级前那批老记忆归回填管。
pub fn oldest_unprocessed_daily_since(
    conn: &Connection,
    since: Option<i64>,
) -> Result<Option<i64>> {
    let row = match since {
        Some(s) => conn.query_row(
            "SELECT MIN(updated_at) FROM memories
              WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
                AND manual_edit_at IS NULL AND created_at >= ?1",
            params![s],
            |r| r.get::<_, Option<i64>>(0),
        )?,
        None => conn.query_row(
            "SELECT MIN(updated_at) FROM memories
              WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
                AND manual_edit_at IS NULL",
            [],
            |r| r.get::<_, Option<i64>>(0),
        )?,
    };
    Ok(row)
}

/// 取未处理的日常记忆，最老的先处理。`since = None` 等于不筛。
///
/// 回填没开始时 `since = memory_upgrade_at`：425 条老日常不能被正常做梦顺手
/// 拿去算 embedding（那是要花钱的，用户明确要求「点一次才开始」）。
pub fn list_unprocessed_daily(
    conn: &Connection,
    since: Option<i64>,
    limit: usize,
) -> Result<Vec<Memory>> {
    let rows = match since {
        Some(s) => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {MEMORY_COLS} FROM memories
                  WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
                    AND manual_edit_at IS NULL AND created_at >= ?1
                  ORDER BY updated_at ASC LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![s, limit as i64], |r| memory_from_row(r))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {MEMORY_COLS} FROM memories
                  WHERE tier = 'daily' AND promoted_at IS NULL AND mark IS NULL
                    AND manual_edit_at IS NULL
                  ORDER BY updated_at ASC LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit as i64], |r| memory_from_row(r))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        }
    };
    Ok(rows)
}

/// 已处理、但用户又改过的日常记忆。更正传播读这一批。
pub fn list_pending_corrections(conn: &Connection, limit: usize) -> Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'daily' AND correction_pending = 1 AND mark IS NULL
          ORDER BY updated_at ASC LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit as i64], |r| memory_from_row(r))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 一条待同步的手动编辑：日常行本体 + 写入时的标记时间。
///
/// 标记时间要带出来做 CAS：从取快照到落库之间用户完全可能又改了一次，
/// 内容或标记对不上就整笔回滚，下一次拿最新文本重来。
#[derive(Debug)]
pub struct ManualEditRow {
    pub memory: Memory,
    pub edit_at: i64,
}

/// 用户在面板上手动改过、还没同步进深度的日常记忆，最早改的先处理。
pub fn list_manual_edited_daily(conn: &Connection, limit: usize) -> Result<Vec<ManualEditRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS}, manual_edit_at FROM memories
          WHERE tier = 'daily' AND mark IS NULL AND manual_edit_at IS NOT NULL
          ORDER BY manual_edit_at ASC LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit as i64], |r| {
        Ok(ManualEditRow {
            memory: memory_from_row(r)?,
            edit_at: r.get::<_, i64>(22)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 锁内重读一行待同步的日常（CAS 用）。`None` = 已经不在了 / 带 mark 了。
#[cfg(test)]
pub fn get_manual_edit_row(
    conn: &Connection,
    id: &str,
) -> Result<Option<(Memory, i64)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {MEMORY_COLS}, manual_edit_at FROM memories
                  WHERE id = ?1 AND tier = 'daily' AND mark IS NULL"
            ),
            params![id],
            |r| Ok((memory_from_row(r)?, r.get::<_, i64>(22)?)),
        )
        .optional()?)
}

/// 记一条日常记忆已经被处理过。`correction_pending` 一并清掉（本次就是来传播它的）。
///
/// **必须带上快照里的原文**：从取快照到落库之间隔着一批 embedding，用户完全可能
/// 在这段时间里更正这条日常。无条件清 pending 会把那次更正当成已处理，深度里
/// 留下旧内容，日常里是新内容，两边永久分叉。内容对不上就一行都不改，调用方
/// 据此回滚整个事务，下一轮做梦重新取快照。
///
/// 返回真正标记成功的行数；调用方拿它和传入条数比较。
pub fn mark_daily_promoted(
    conn: &Connection,
    items: &[(String, String)],
    at: i64,
) -> Result<usize> {
    let mut marked = 0;
    for (id, expected_content) in items {
        marked += conn.execute(
            "UPDATE memories SET promoted_at = ?2, correction_pending = 0
              WHERE id = ?1 AND tier = 'daily' AND content = ?3",
            params![id, at, expected_content],
        )?;
    }
    Ok(marked)
}

/// 手动同步分支 A（已有活跃 chunk 链接）成功：只清标记，`promoted_at` 不动。
///
/// CAS 同时卡 `manual_edit_at` 和 `content`：取快照后用户又改了的话，这里 0 行，
/// 调用方回滚整个事务，下一次拿最新文本重来。不能无条件清标记——那会把新一次
/// 编辑当成已处理，深度层留下旧内容。
pub fn clear_manual_edit(
    conn: &Connection,
    id: &str,
    edit_at: i64,
    content: &str,
) -> Result<usize> {
    let n = conn.execute(
        "UPDATE memories SET manual_edit_at = NULL
          WHERE id = ?1 AND tier = 'daily' AND mark IS NULL
            AND manual_edit_at = ?2 AND content = ?3",
        params![id, edit_at, content],
    )?;
    Ok(n)
}

/// 手动同步分支 B（新增/匹配替换）成功：清标记，并把 `promoted_at` 推进到本次时间。
/// CAS 条件同 [`clear_manual_edit`]。
pub fn mark_manual_edit_promoted(
    conn: &Connection,
    id: &str,
    edit_at: i64,
    content: &str,
    at: i64,
) -> Result<usize> {
    let n = conn.execute(
        "UPDATE memories SET manual_edit_at = NULL, promoted_at = ?2
          WHERE id = ?1 AND tier = 'daily' AND mark IS NULL
            AND manual_edit_at = ?3 AND content = ?4",
        params![id, at, edit_at, content],
    )?;
    Ok(n)
}

/// 挂一条「这条深度条目来自这条日常」的来源记录。
/// `source_text` 存的是这条日常**此刻**的原文；更正传播成功后再改成新文。
pub fn insert_memory_link(
    conn: &Connection,
    deep_id: &str,
    daily_id: &str,
    source_text: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO memory_links (deep_id, daily_id, source_text, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![deep_id, daily_id, source_text, now_ms()],
    )?;
    Ok(())
}

/// 确保这条日常到目标深度的来源链接存在，并把 `source_text` 推进到本次文本。
/// 手动同步两个分支成功后都用它：分支 B 可能是第一次链接，分支 A 是既有链接。
pub fn upsert_memory_link(
    conn: &Connection,
    deep_id: &str,
    daily_id: &str,
    source_text: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO memory_links (deep_id, daily_id, source_text, created_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(deep_id, daily_id) DO UPDATE SET source_text = excluded.source_text",
        params![deep_id, daily_id, source_text, now_ms()],
    )?;
    Ok(())
}

/// 这条日常记忆已经连到了哪些深度记忆，以及各条链接当时记住的原文。
pub fn linked_deep_sources(
    conn: &Connection,
    daily_id: &str,
) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt =
        conn.prepare("SELECT deep_id, source_text FROM memory_links WHERE daily_id = ?1")?;
    let rows = stmt.query_map(params![daily_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 一条普通日常行上暂存的关联目标（`mark_relations`）。
///
/// 现在 `add` 不再走承运行，但它仍然可以带 `relate`：抽取时先把边存在这一列，
/// 做梦把这条日常沉淀成深度条目时再核对快照补上。带操作标记的承运行用的是同一
/// 列，但只有 `mark IS NULL` 的行会走这里；解析失败按「没有关联」处理——关联是
/// 辅助信息，不该拖垮晋升。
pub fn pending_relations(conn: &Connection, daily_id: &str) -> Result<Vec<RelationTarget>> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT mark_relations FROM memories
              WHERE id = ?1 AND tier = 'daily' AND mark IS NULL",
            params![daily_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(Some(json)) = raw else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&json).unwrap_or_default())
}

/// 关联已经随晋升写进深度层（或判定为过期）后，把日常行上的暂存清掉。
pub fn clear_pending_relations(conn: &Connection, daily_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE memories SET mark_relations = NULL
          WHERE id = ?1 AND tier = 'daily' AND mark IS NULL",
        params![daily_id],
    )?;
    Ok(())
}

/// 一条深度条目的全部来源（日常 id + 当时记住的原文）。重建正文时用。
pub fn linked_sources_for_deep(
    conn: &Connection,
    deep_id: &str,
) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt =
        conn.prepare("SELECT daily_id, source_text FROM memory_links WHERE deep_id = ?1")?;
    let rows = stmt.query_map(params![deep_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 一条日常的原文在深度条目里已经被新说法替换掉了，把链接的快照也推进到新文。
pub fn set_memory_link_source(
    conn: &Connection,
    deep_id: &str,
    daily_id: &str,
    source_text: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE memory_links SET source_text = ?3
          WHERE deep_id = ?1 AND daily_id = ?2",
        params![deep_id, daily_id, source_text],
    )?;
    Ok(())
}

/// 两条深度条目合并后，把被合并方的来源链接搬到幸存者身上。
///
/// 不搬的话，一条日常可能只连着已经被 supersede 的旧条目：更正传播过滤掉
/// 非 active 后以为「没有链接」，于是新建一条重复的深度记忆。来源文本跟着走，
/// 因为合并后的正文仍然包含这些日常的原文。
pub fn move_memory_links(conn: &Connection, from_deep: &str, to_deep: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO memory_links (deep_id, daily_id, source_text, created_at)
         SELECT ?2, daily_id, source_text, created_at
           FROM memory_links WHERE deep_id = ?1",
        params![from_deep, to_deep],
    )?;
    conn.execute(
        "DELETE FROM memory_links WHERE deep_id = ?1",
        params![from_deep],
    )?;
    Ok(())
}

// ─────────────────────── 深度条目之间的关联 ───────────────────────

/// 目前唯一的关系类型。无向：写入时按 id 字典序排两端，一对条目只有一行。
pub const RELATION_RELATED: &str = "related";

/// 一条记忆最多连几条边（两端都算）。这是**新建边**时的闸，防止模型把什么都连上。
/// 合并/取代时的重定向不受它限制：那些边已经存在，丢掉它们只会让信息凭空消失。
pub const MAX_RELATIONS_PER_MEMORY: i64 = 4;

/// 建一条无向关联。已经存在时视作成功（幂等，返回 `true`，不重复插）；
/// 返回 `false` = 两端相同，或任一端到了 [`MAX_RELATIONS_PER_MEMORY`] 的上限。
///
/// 只有抽取模型显式指出的边才会走到这里（见 `deep::flush`），不做自动抽边。
pub fn insert_related(conn: &Connection, a: &str, b: &str) -> Result<bool> {
    if a == b {
        return Ok(false);
    }
    let (from, to) = if a <= b { (a, b) } else { (b, a) };
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM memory_relations
             WHERE from_id = ?1 AND to_id = ?2 AND kind = ?3)",
        params![from, to, RELATION_RELATED],
        |r| r.get(0),
    )?;
    if exists {
        return Ok(true);
    }
    let degree = |id: &str| -> Result<i64> {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM memory_relations WHERE from_id = ?1 OR to_id = ?1",
            params![id],
            |r| r.get(0),
        )?)
    };
    if degree(from)? >= MAX_RELATIONS_PER_MEMORY || degree(to)? >= MAX_RELATIONS_PER_MEMORY {
        return Ok(false);
    }
    conn.execute(
        "INSERT OR IGNORE INTO memory_relations (from_id, to_id, kind, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![from, to, RELATION_RELATED, now_ms()],
    )?;
    Ok(true)
}

/// 给定一批深度条目，读它们**一跳**以内的邻居。只回 active 深度条目。
///
/// 召回扩展用：关联本身不是召回理由，只有在直接命中之后、而且还有剩余预算时，
/// 才把邻居补进来。二跳永远不展开。
pub fn related_memories(conn: &Connection, ids: &[String]) -> Result<Vec<Memory>> {
    let mut out: Vec<Memory> = Vec::new();
    for chunk in ids.chunks(200) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT {MEMORY_COLS} FROM memories
              WHERE tier = 'deep' AND status = 'active' AND id IN (
                SELECT to_id FROM memory_relations WHERE from_id IN ({placeholders})
                UNION
                SELECT from_id FROM memory_relations WHERE to_id IN ({placeholders})
              )"
        );
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len());
        for id in chunk {
            values.push(id);
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(values.as_slice(), memory_from_row)?;
        for row in rows {
            let m = row?;
            if !out.iter().any(|seen| seen.id == m.id) {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// 被合并/取代的条目 `from` 上的边，全部改挂到 `to` 身上，再去重、删旧边。
///
/// 和 [`move_memory_links`] 同一个时机调用：合并、chunk 更新、更正传播。
/// 重定向**不检查** [`MAX_RELATIONS_PER_MEMORY`]：这些边本来就在，丢掉等于让
/// 用户说过的关联凭空消失。上限只约束模型新提议的边。
pub fn move_memory_relations(conn: &Connection, from_id: &str, to_id: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO memory_relations (from_id, to_id, kind, created_at)
         SELECT CASE WHEN other < ?2 THEN other ELSE ?2 END,
                CASE WHEN other < ?2 THEN ?2 ELSE other END,
                kind, created_at
           FROM (SELECT CASE WHEN from_id = ?1 THEN to_id ELSE from_id END AS other,
                        kind, created_at
                   FROM memory_relations
                  WHERE from_id = ?1 OR to_id = ?1)
          WHERE other <> ?2",
        params![from_id, to_id],
    )?;
    conn.execute(
        "DELETE FROM memory_relations WHERE from_id = ?1 OR to_id = ?1",
        params![from_id],
    )?;
    Ok(())
}

/// 插一条深度记忆。和 [`insert_memory`] 的区别：层、形态、状态、支持度都要显式给。
pub fn insert_deep_memory(
    conn: &Connection,
    content: &str,
    kind: MemoryKind,
    source_session_id: Option<&str>,
    support_count: i64,
    from_summary: bool,
) -> Result<Memory> {
    let id = new_id();
    let now = now_ms();
    conn.execute(
        "INSERT INTO memories
           (id, content, source_session_id, created_at, updated_at, tier, hits, source_sessions,
            corrected, from_tools, kind, status, support_count, from_summary, last_evidence_at)
         VALUES (?1, ?2, ?3, ?4, ?4, 'deep', 0, 0, 0, 0, ?5, 'active', ?6, ?7, ?4)",
        params![
            id,
            content,
            source_session_id,
            now,
            kind.as_db(),
            support_count.max(1),
            if from_summary { 1 } else { 0 }
        ],
    )?;
    Ok(Memory {
        id,
        content: content.to_string(),
        source_session_id: source_session_id.map(str::to_string),
        source_message_id: None,
        created_at: now,
        updated_at: now,
        tier: Tier::Deep,
        kind,
        status: MemoryStatus::Active,
        promoted_at: None,
        last_recalled_at: None,
        last_evidence_at: Some(now),
        recall_count: 0,
        support_count: support_count.max(1),
        superseded_by: None,
        embedding_stale: false,
        from_summary,
        correction_pending: false,
        hits: 0,
        source_sessions: 0,
        corrected: false,
        from_tools: false,
    })
}

pub fn get_memory(conn: &Connection, id: &str) -> Result<Option<Memory>> {
    Ok(conn
        .query_row(
            &format!("SELECT {MEMORY_COLS} FROM memories WHERE id = ?1"),
            params![id],
            memory_from_row,
        )
        .optional()?)
}

/// 深度记忆的正文 / 支持度原地更新。内容和向量分两步写：调用方先写文本，
/// 再算向量；向量失败时文本已生效，下轮会把 `embedding_stale` 补上。
///
/// 这条路径代表**有新证据进来**（ETL 合并新的日常记忆、更正传播），所以
/// `last_evidence_at` 推到 now——这就是「续命」。去重合并不要走这里，见
/// [`update_deep_memory_dedup`]。
pub fn update_deep_memory(
    conn: &Connection,
    id: &str,
    content: &str,
    kind: MemoryKind,
    support_count: i64,
) -> Result<usize> {
    let now = now_ms();
    let n = conn.execute(
        "UPDATE memories SET content = ?2, kind = ?3, updated_at = ?4, support_count = ?5,
                             last_evidence_at = ?4, embedding_stale = 1
          WHERE id = ?1 AND tier = 'deep'",
        params![id, content, kind.as_db(), now, support_count.max(1)],
    )?;
    Ok(n)
}

/// 维护阶段的**去重合并**专用：不产生新证据，只把两条里更晚的时间抄给幸存者。
///
/// `last_evidence_at` / `last_recalled_at` 由调用方算成两条的 max 再传进来。
/// 绝不能在这里写 now：那样每合并一次就凭空续命 90 天，用户明确否定了这个行为
/// （「去重合并要按照两条重复数据之中距离现在最近的那条算时间，不能重置」）。
pub fn update_deep_memory_dedup(
    conn: &Connection,
    id: &str,
    content: &str,
    kind: MemoryKind,
    support_count: i64,
    last_evidence_at: i64,
    last_recalled_at: Option<i64>,
) -> Result<usize> {
    let n = conn.execute(
        "UPDATE memories SET content = ?2, kind = ?3, updated_at = ?4, support_count = ?5,
                             last_evidence_at = ?6, last_recalled_at = ?7,
                             embedding_stale = 1
          WHERE id = ?1 AND tier = 'deep'",
        params![
            id,
            content,
            kind.as_db(),
            now_ms(),
            support_count.max(1),
            last_evidence_at,
            last_recalled_at
        ],
    )?;
    Ok(n)
}

/// 把这条日常记忆的来源指针抄给深度条目。
///
/// 标记操作不留 `memory_links` 来源记录（那套是给批量 ETL / 更正传播用的），
/// 所以来源会话和来源消息必须直接落在深度行上，否则面板上「跳到来源」会断。
pub fn set_memory_source(
    conn: &Connection,
    id: &str,
    session_id: Option<&str>,
    message_id: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE memories SET source_session_id = ?2, source_message_id = ?3 WHERE id = ?1",
        params![id, session_id, message_id],
    )?;
    Ok(())
}

/// 清掉指向这条深度条目的全部来源链接。`update` 替换正文后旧链接里的
/// `source_text` 已经和正文对不上了，留着只会让更正传播拿旧文去改新正文。
pub fn clear_links_for_deep(conn: &Connection, deep_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM memory_links WHERE deep_id = ?1",
        params![deep_id],
    )?;
    Ok(())
}

/// 硬删一条深度条目后，别让 `superseded_by` 继续指向一个不存在的 id。
pub fn clear_superseded_by(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE memories SET superseded_by = NULL WHERE superseded_by = ?1",
        params![id],
    )?;
    Ok(())
}

/// `dedupe` 专用：这次只是同一件事又出现了一次，正文/向量都不动，只加支持度、
/// 推进证据时间。**不碰 `embedding_stale`**——提前标 stale 会让下一轮维护白算
/// 一遍一模一样的向量。
pub fn bump_deep_evidence(conn: &Connection, id: &str, support_count: i64, at: i64) -> Result<usize> {
    let n = conn.execute(
        "UPDATE memories SET support_count = ?2, last_evidence_at = ?3, updated_at = ?3
          WHERE id = ?1 AND tier = 'deep' AND status = 'active'",
        params![id, support_count.max(1), at],
    )?;
    Ok(n)
}

/// 没有可用 embedding 时，仍然先把正文写进去，只标 stale 等以后补向量。
pub fn set_embedding_stale(conn: &Connection, id: &str, stale: bool) -> Result<()> {
    conn.execute(
        "UPDATE memories SET embedding_stale = ?2 WHERE id = ?1",
        params![id, if stale { 1 } else { 0 }],
    )?;
    Ok(())
}

/// 状态变更（归档 / 被取代 / 恢复）。只对深度记忆生效。
pub fn set_memory_status(
    conn: &Connection,
    id: &str,
    status: MemoryStatus,
    superseded_by: Option<&str>,
) -> Result<usize> {
    let n = conn.execute(
        "UPDATE memories SET status = ?2, superseded_by = ?3, updated_at = ?4
          WHERE id = ?1 AND tier = 'deep'",
        params![id, status.as_db(), superseded_by, now_ms()],
    )?;
    Ok(n)
}

pub fn list_deep_memories(conn: &Connection, active_only: bool) -> Result<Vec<Memory>> {
    let sql = if active_only {
        format!(
            "SELECT {MEMORY_COLS} FROM memories
              WHERE tier = 'deep' AND status = 'active'
              ORDER BY updated_at DESC"
        )
    } else {
        format!(
            "SELECT {MEMORY_COLS} FROM memories
              WHERE tier = 'deep' ORDER BY updated_at DESC"
        )
    };
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| memory_from_row(r))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 所有 active fact。fact 永远在热集，不参与 90 天遗忘，也不计入 chunk 的 7000 上限。
pub fn list_active_facts(conn: &Connection) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active' AND kind = 'fact'
          ORDER BY updated_at DESC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 所有 active chunk（含不在热集里的）。手动同步只和它们比对，
/// 不摊事实——事实不是用户能编辑的日常增量。
pub fn list_active_chunks(conn: &Connection) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active' AND kind = 'chunk'
          ORDER BY updated_at DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 热集里的 chunk：`last_active_at` 在窗口内，按锚点从新到旧，最多 `limit` 条。
/// 被上限挤出去的那些不是归档——它们还在库里，只是转冷、留给 FTS 关键词捞回。
pub fn list_hot_chunks(conn: &Connection, cutoff: i64, limit: usize) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active' AND kind = 'chunk'
            AND last_active_at >= ?1
          ORDER BY last_active_at DESC, updated_at DESC
          LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![cutoff, limit as i64], memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 维护阶段的合并窗口：只取最近活跃的一批，避免全库 O(N²)。
/// 新旧重复大多由 ETL 在写入时按向量最近邻挡掉了，维护是第二道网。
pub fn list_deep_for_maintenance(conn: &Connection, limit: usize) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active'
          ORDER BY last_active_at DESC, updated_at DESC
          LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![limit as i64], memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 需要重算向量的深度记忆。只取一批，剩下的下一轮再补。
pub fn stale_deep_memories(conn: &Connection, limit: usize) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active' AND embedding_stale = 1
          ORDER BY last_active_at DESC
          LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![limit as i64], memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 寿命到期的 chunk（`last_active_at` 早于 cutoff）。fact 不按时间淘汰。
/// `upgrade_at` 之前的老条目不动——用户明确要求升级前那两条的正文/时间保持原样。
pub fn expired_chunks(
    conn: &Connection,
    cutoff: i64,
    upgrade_at: Option<i64>,
    limit: usize,
) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active' AND kind = 'chunk'
            AND last_active_at < ?1 AND created_at >= ?2
          ORDER BY last_active_at ASC
          LIMIT ?3"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![cutoff, upgrade_at.unwrap_or(0), limit as i64],
        memory_from_row,
    )?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub fn count_active_deep(conn: &Connection) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memories WHERE tier = 'deep' AND status = 'active'",
        [],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

pub fn count_expired_chunks(
    conn: &Connection,
    cutoff: i64,
    upgrade_at: Option<i64>,
) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memories
          WHERE tier = 'deep' AND status = 'active' AND kind = 'chunk'
            AND last_active_at < ?1 AND created_at >= ?2",
        params![cutoff, upgrade_at.unwrap_or(0)],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

/// 只给指定 id 读向量。召回的读路径用它把 daily 和冷区挡在外面——
/// 之前无条件读全表，等于每轮都把日常层的向量也载入一遍。
pub fn vectors_for_ids(
    conn: &Connection,
    model: &str,
    ids: &[String],
) -> Result<Vec<(String, Vec<f32>)>> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(400) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT memory_id, vector FROM memory_vectors
              WHERE model = ?1 AND memory_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        values.push(&model);
        for id in chunk {
            values.push(id);
        }
        let rows = stmt.query_map(values.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                decode_vector(&r.get::<_, Vec<u8>>(1)?),
            ))
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

/// 冷区关键词召回（FTS5 trigram）。`query` 是调用方拼好的 MATCH 表达式，
/// 形如 `"长期记" OR "期记忆"`。返回条数按 bm25 取前 `limit`。
pub fn cold_chunks_by_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<Memory>> {
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE id IN (
              SELECT memory_id FROM memory_fts
               WHERE memory_fts MATCH ?1
               ORDER BY bm25(memory_fts)
               LIMIT ?2
          )
          AND tier = 'deep' AND status = 'active' AND kind = 'chunk'"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![query, limit as i64], memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 2 字查询的回退：trigram 建不出 2 字 token，只能按子串扫一遍。
/// 只在 FTS 不可用/没命中时走，而且最多 8 个 needle，避免拖慢正常召回。
pub fn cold_chunks_by_like(
    conn: &Connection,
    needles: &[String],
    limit: usize,
) -> Result<Vec<Memory>> {
    if needles.is_empty() {
        return Ok(Vec::new());
    }
    let len = needles.len();
    let mut sql = format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status = 'active' AND kind = 'chunk' AND ("
    );
    for i in 0..len {
        if i > 0 {
            sql.push_str(" OR ");
        }
        sql.push_str(&format!("instr(lower(content), lower(?{})) > 0", i + 1));
    }
    sql.push_str(&format!(
        ") ORDER BY last_active_at DESC LIMIT ?{}",
        len + 1
    ));
    let limit_i = limit as i64;
    let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(len + 1);
    for n in needles {
        values.push(n);
    }
    values.push(&limit_i);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(values.as_slice(), memory_from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 召回反馈：命中项的 `last_recalled_at` / `recall_count`。只用于遗忘判断。
/// `last_active_at` 是生成列，会跟着 `last_recalled_at` 自动推到 now。
pub fn mark_recalled(conn: &Connection, ids: &[String], at: i64) -> Result<()> {
    // 一条召回可能有几十个 id，逐条 UPDATE 就是几十趟 SQL。合并成 `IN (...)`，
    // 按 SQLite 的参数上限分块（500 个 id + 1 个时间戳，远低于常见的 999）。
    for chunk in ids.chunks(500) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE memories SET last_recalled_at = ?1, recall_count = recall_count + 1
              WHERE tier = 'deep' AND id IN ({placeholders})"
        );
        let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        values.push(&at);
        for id in chunk {
            values.push(id);
        }
        conn.execute(&sql, values.as_slice())?;
    }
    Ok(())
}

/// 已经归档/被取代超过 `before` 的深度记忆：宽限期过了，可以硬删。
pub fn expired_inactive_memories(conn: &Connection, before: i64) -> Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memories
          WHERE tier = 'deep' AND status <> 'active' AND updated_at < ?1
          ORDER BY updated_at ASC"
    ))?;
    let rows = stmt.query_map(params![before], |r| memory_from_row(r))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

// ─────────────────────────── 杂项键值 ───────────────────────────

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT value FROM meta WHERE key = ?1")?;
    let v = stmt
        .query_row(params![key], |r| r.get::<_, String>(0))
        .optional()?;
    Ok(v)
}

/// 记录上一次记忆整理的结果，供记忆面板显示「上次整理怎么样」
pub fn save_digest(conn: &Connection, digest: &MemoryDigest) -> Result<()> {
    let json = serde_json::to_string(digest)?;
    set_meta(conn, "last_memory_digest", &json)
}

pub fn load_digest(conn: &Connection) -> Result<Option<MemoryDigest>> {
    Ok(get_meta(conn, "last_memory_digest")?.and_then(|s| serde_json::from_str(&s).ok()))
}

/// 往「上次整理」的交代里追加一句，不动原来的新增/更正计数和时间。
///
/// 给启动、打开深度AI 时那趟 flush 用：那些时机没有当轮整理，最终放弃的删除
/// 却同样要让用户看见，不能只躺在没有界面的 `dreams` 日志里。没有旧 digest 时
/// 就用当前时间造一条只带 note 的记录。
pub fn append_digest_note(conn: &Connection, note: &str) -> Result<()> {
    let mut digest = load_digest(conn)?.unwrap_or(MemoryDigest {
        added: 0,
        corrected: 0,
        at: now_ms(),
        error: None,
        note: None,
    });
    digest.note = Some(match digest.note.take() {
        Some(prev) if !prev.is_empty() => format!("{prev} {note}"),
        _ => note.to_string(),
    });
    save_digest(conn, &digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ToolOutcome, ToolTrace};

    /// 一个临时库文件。用完自己删。
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("kivai-test-{tag}-{}.db", new_id()));
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            // WAL 会留下 -wal / -shm 两个伴生文件，一并清掉免得堆满临时目录
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    /// 临时媒体目录：图片的字节现在在文件里，测试要真写文件、真读文件。
    struct TempMedia(std::path::PathBuf);

    impl TempMedia {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("kivai-test-media-{tag}-{}", new_id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        /// 写一份文件，把路径按库里存的字符串形式回给调用方。
        fn file(&self, name: &str, bytes: &[u8]) -> String {
            let p = self.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            p.display().to_string()
        }
    }

    impl Drop for TempMedia {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// **老库升级**：加了 `tools_json` 之前的库，打开之后必须能用。
    ///
    /// 这条测的是最容易只在别人机器上出现的一类 bug：`CREATE TABLE IF NOT EXISTS`
    /// 对已存在的表是**整个跳过**，不会补列。开发者自己的库是新键的，怎么试都正常；
    /// 老用户的库一跑查询就是「no such column: tools_json」。
    ///
    /// 所以这里**手工造一个旧形状的空库**（不带 tools_json），再走正常的 `open`，
    /// 然后真读真写一遍——只断言「列存在」还不够，得确认它真的能被写进去、
    /// 读得回来。
    #[test]
    fn opening_an_old_db_adds_tools_json() {
        let tmp = TempDb::new("migrate");
        {
            // 照**改动之前**的 SCHEMA 造库：messages 没有 tools_json 那一列
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                     content TEXT NOT NULL, thinking TEXT, stats_json TEXT,
                     created_at INTEGER NOT NULL);
                 CREATE TABLE sessions (
                     id TEXT PRIMARY KEY, title TEXT NOT NULL, endpoint_id TEXT, model TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);",
            )
            .unwrap();
            // 老库里塞一条老消息，升级后它必须还在
            conn.execute(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES ('old1', 's1', 'user', '升级前就有的消息', 1)",
                [],
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let msgs = list_messages(&conn, "s1").expect("升级后的库要能读");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "升级前就有的消息");
        assert!(msgs[0].tools.is_none(), "老消息没有轨迹，读出来该是 None");

        // 新列真的能写能读
        let traces = vec![ToolTrace {
            id: "call_1".into(),
            name: "kivai_list_dir".into(),
            arguments: r#"{"path":"E:\\"}"#.into(),
            outcome: ToolOutcome::Ok,
            summary: "12 项".into(),
            duration_ms: 3,
            source: crate::domain::ToolSource::Deep,
            artifact: None,
            output_path: None,
            diff: None,
        }];
        append_message(
            &conn,
            "s1",
            "assistant",
            "看了看目录",
            None,
            None,
            Some(&traces),
        )
        .unwrap();

        let msgs = list_messages(&conn, "s1").unwrap();
        let t = msgs[1].tools.as_ref().expect("轨迹要读得回来");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].name, "kivai_list_dir");
        assert_eq!(t[0].outcome, ToolOutcome::Ok);
        assert_eq!(t[0].duration_ms, 3);
    }

    /// diff 只给人看：落库时单独压上限；当前这次会话返回的对象仍是完整内容。
    #[test]
    fn a_huge_diff_is_capped_when_stored() {
        let tmp = TempDb::new("diff-cap");
        let conn = open(tmp.path()).unwrap();
        let huge = "x".repeat(STORED_DIFF_BYTES + 500);
        let traces = vec![ToolTrace {
            id: "call_1".into(),
            name: "kivai_edit_file".into(),
            arguments: "{}".into(),
            outcome: ToolOutcome::Ok,
            summary: "改了一个文件".into(),
            duration_ms: 1,
            source: crate::domain::ToolSource::Deep,
            artifact: None,
            output_path: None,
            diff: Some(huge.clone()),
        }];

        let returned = append_message(&conn, "s1", "assistant", "改好了", None, None, Some(&traces))
            .unwrap();
        assert_eq!(
            returned.tools.unwrap()[0].diff.as_ref().unwrap().len(),
            huge.len(),
            "这次会话里还该拿完整的 diff"
        );

        let stored = list_messages(&conn, "s1").unwrap();
        let diff = stored[0].tools.as_ref().unwrap()[0]
            .diff
            .clone()
            .expect("diff 还在，只是被截了");
        assert!(diff.len() < STORED_DIFF_BYTES + 200, "落库的 diff 没压住：{}", diff.len());
        assert!(diff.contains("落库只保留了开头"), "{diff}");
    }

    /// **老库里子 Agent 定义是挂在项目上的**：升级后要变成全局定义 + 多对多应用。
    ///
    /// 这条同时盯三件事：`project_id` 列和 `UNIQUE(project_id, name)` 真的没了；
    /// 跨项目重名被确定性地改成「X 2」「X 2 2」；每个旧定义各留一条原项目关联，
    /// 而指向已不存在项目的行仍然保留定义、只是没有关联。
    #[test]
    fn opening_an_old_db_moves_subagents_to_many_to_many() {
        let tmp = TempDb::new("subagents-m2m");
        {
            // 照**改动之前**的 SCHEMA 造库：子 Agent 挂在项目上、名字只在项目内唯一
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE projects (
                     id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL,
                     archived_at INTEGER, created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL);
                 CREATE TABLE subagents (
                     id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                     name TEXT NOT NULL, purpose TEXT NOT NULL,
                     endpoint_id TEXT, model TEXT, tools_json TEXT NOT NULL,
                     mode_ceiling TEXT NOT NULL,
                     background_ok INTEGER NOT NULL DEFAULT 0,
                     read_project_docs INTEGER NOT NULL DEFAULT 1,
                     enabled INTEGER NOT NULL DEFAULT 1,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                     UNIQUE(project_id, name));
                 INSERT INTO projects VALUES ('p1', '甲', 'C:/a', NULL, 1, 1);
                 INSERT INTO projects VALUES ('p2', '乙', 'C:/b', NULL, 1, 1);
                 INSERT INTO subagents VALUES
                   ('a1', 'p1', '审查', '看代码', 'ep', NULL,
                    '[\"kivai_read_file\"]', 'default', 0, 1, 1, 1, 1),
                   ('a2', 'p2', '审查', '看代码', 'ep', NULL,
                    '[\"kivai_read_file\"]', 'default', 0, 1, 1, 2, 2),
                   ('a3', 'p2', '审查 2', '看代码', 'ep', NULL,
                    '[\"kivai_read_file\"]', 'default', 0, 1, 1, 3, 3),
                   ('a4', 'p-gone', '悬空', '看代码', 'ep', NULL,
                    '[\"kivai_read_file\"]', 'default', 0, 1, 1, 4, 4);",
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let has_project_id = {
            let mut stmt = conn.prepare("PRAGMA table_xinfo(subagents)").unwrap();
            let mut rows = stmt.query([]).unwrap();
            let mut found = false;
            while let Some(r) = rows.next().unwrap() {
                if r.get::<_, String>(1).unwrap() == "project_id" {
                    found = true;
                }
            }
            found
        };
        assert!(!has_project_id, "升级后定义表不该还有 project_id");

        let builtin_by_default: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM subagents WHERE built_in = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(builtin_by_default, 4, "老库里已有的定义升级后都是普通定义");

        let names: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT name FROM subagents ORDER BY created_at")
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(names, vec!["审查", "审查 2", "审查 2 2", "悬空"]);

        let links: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("SELECT subagent_id, project_id FROM subagent_projects ORDER BY subagent_id")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(
            links,
            vec![
                ("a1".to_string(), "p1".to_string()),
                ("a2".to_string(), "p2".to_string()),
                ("a3".to_string(), "p2".to_string()),
            ],
            "悬空项目的定义保留，但不制造幽灵关联"
        );
        drop(conn);

        // 再开一次必须原地不动（迁移是幂等的）
        let conn = open(tmp.path()).unwrap();
        let name_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM subagents", [], |r| r.get(0))
            .unwrap();
        let link_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM subagent_projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!((name_count, link_count), (4, 3));
    }

    /// 老库的接入点没有 `context_length`：升级后要补成 0（没填），setter 要能写能读。
    #[test]
    fn opening_an_old_db_adds_context_length() {
        let tmp = TempDb::new("ctxlen");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                     content TEXT NOT NULL, thinking TEXT, stats_json TEXT,
                     created_at INTEGER NOT NULL);
                 CREATE TABLE sessions (
                     id TEXT PRIMARY KEY, title TEXT NOT NULL, endpoint_id TEXT, model TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 CREATE TABLE endpoints (
                     id TEXT PRIMARY KEY, kind TEXT NOT NULL, label TEXT NOT NULL,
                     base_url TEXT NOT NULL, protocol TEXT NOT NULL, api_key_enc BLOB,
                     created_at INTEGER NOT NULL);
                 INSERT INTO endpoints
                     (id, kind, label, base_url, protocol, api_key_enc, created_at)
                 VALUES ('ep1', 'local', '老接入点', 'http://127.0.0.1:11434', 'ollama', NULL, 1);",
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let row = get_endpoint(&conn, "ep1").unwrap().expect("老接入点要还在");
        assert_eq!(row.context_length, 0, "老库补出来的默认是「没填」");

        set_endpoint_context_length(&conn, "ep1", 32_768).unwrap();
        let row = get_endpoint(&conn, "ep1").unwrap().unwrap();
        assert_eq!(row.context_length, 32_768);
        assert_eq!(list_endpoints(&conn).unwrap()[0].context_length, 32_768);
    }

    /// 接入点的「能不能翻译推理等级」：协议原生支持，或随包目录声明过 Chat 思考开关。
    #[test]
    fn endpoint_thinking_support_follows_protocol_and_catalog() {
        let make = |protocol, base_url: &str| EndpointRow {
            id: "e".into(),
            kind: EndpointKind::Custom,
            label: "接入点".into(),
            base_url: base_url.into(),
            protocol,
            api_key_enc: Vec::new(),
            context_length: 0,
            settings: EndpointSettings::default(),
            models: Vec::new(),
        };
        assert!(
            make(Protocol::OpenAiResponses, "https://example.invalid")
                .to_public()
                .thinking_supported,
            "Responses 原生支持"
        );
        assert!(
            make(Protocol::Anthropic, "https://example.invalid")
                .to_public()
                .thinking_supported,
            "Anthropic 原生支持"
        );
        assert!(
            make(Protocol::OpenAi, "https://api.agnes-ai.cn/v1")
                .to_public()
                .thinking_supported,
            "目录声明过 Chat 思考开关"
        );
        assert!(
            !make(Protocol::OpenAi, "https://api.deepseek.com")
                .to_public()
                .thinking_supported,
            "OpenAI 兼容 + 没声明"
        );
    }

    /// 老库的接入点没有 `settings_json`、会话没有 `thinking_level`：升级后要补成
    /// 默认值（自动协议、Anthropic 默认 8192、思考自动），而且新值能写能读。
    ///
    /// 同时锁住三条容易漏的读路径：`list_endpoints`、`list_sessions`、
    /// `list_sessions_of_project` 各自都有自己的 SELECT 和列下标，少补一列就
    /// 只有那一条路径报错。
    #[test]
    fn opening_an_old_db_adds_settings_and_thinking() {
        let tmp = TempDb::new("settings-thinking");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                     content TEXT NOT NULL, thinking TEXT, stats_json TEXT,
                     created_at INTEGER NOT NULL);
                 CREATE TABLE sessions (
                     id TEXT PRIMARY KEY, title TEXT NOT NULL, endpoint_id TEXT, model TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 CREATE TABLE endpoints (
                     id TEXT PRIMARY KEY, kind TEXT NOT NULL, label TEXT NOT NULL,
                     base_url TEXT NOT NULL, protocol TEXT NOT NULL, api_key_enc BLOB,
                     created_at INTEGER NOT NULL);
                 INSERT INTO sessions (id, title, endpoint_id, model, created_at, updated_at)
                 VALUES ('s1', '老会话', 'ep1', 'old-model', 1, 1);
                 INSERT INTO endpoints
                     (id, kind, label, base_url, protocol, api_key_enc, created_at)
                 VALUES ('ep1', 'cloud', '老接入点', 'https://api.example.com', 'openai', NULL, 1);",
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();

        // 老行读成默认
        let ep = get_endpoint(&conn, "ep1").unwrap().expect("老接入点要还在");
        assert_eq!(ep.settings, EndpointSettings::default());
        assert_eq!(
            get_session(&conn, "s1").unwrap().unwrap().thinking_level,
            ThinkingLevel::Auto
        );

        // 新值往返：get / list 两条读法都要一致
        let settings = EndpointSettings {
            protocol_override: crate::domain::ProtocolOverride::Anthropic,
            anthropic: crate::domain::AnthropicSettings {
                max_tokens: Some(16_384),
            },
        };
        set_endpoint_settings(&conn, "ep1", &settings).unwrap();
        assert_eq!(get_endpoint(&conn, "ep1").unwrap().unwrap().settings, settings);
        assert_eq!(list_endpoints(&conn).unwrap()[0].settings, settings);
        // 存进库的是 JSON，不是 Rust 的 Debug 形状
        let raw: String = conn
            .query_row(
                "SELECT settings_json FROM endpoints WHERE id = 'ep1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(raw.contains("\"protocolOverride\":\"anthropic\""), "{raw}");
        assert!(!raw.contains("model"), "接入点设置里不该有模型：{raw}");

        // 设置写坏时回默认，不把列表带崩
        conn.execute(
            "UPDATE endpoints SET settings_json = 'not json' WHERE id = 'ep1'",
            [],
        )
        .unwrap();
        assert_eq!(
            get_endpoint(&conn, "ep1").unwrap().unwrap().settings,
            EndpointSettings::default()
        );
        assert_eq!(list_endpoints(&conn).unwrap()[0].settings, EndpointSettings::default());

        // 会话思考档位：写 off 后三条读路径都要看到，且 updated_at 不动
        let before = get_session(&conn, "s1").unwrap().unwrap().updated_at;
        set_session_thinking(&conn, "s1", ThinkingLevel::Off).unwrap();
        assert_eq!(get_session_thinking(&conn, "s1").unwrap(), ThinkingLevel::Off);
        assert_eq!(get_session(&conn, "s1").unwrap().unwrap().thinking_level, ThinkingLevel::Off);
        assert_eq!(list_sessions(&conn).unwrap()[0].thinking_level, ThinkingLevel::Off);
        assert_eq!(
            get_session(&conn, "s1").unwrap().unwrap().updated_at,
            before,
            "改档位不是会话活动，不该动 updated_at"
        );

        // 项目会话那条 SELECT 也要带新列
        conn.execute(
            "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
             VALUES ('p1', '项目', 'C:/tmp', NULL, 1, 1)",
            [],
        )
        .unwrap();
        let p = create_session(&conn, Some("p1"), Some("ep1"), Some("m")).unwrap();
        set_session_thinking(&conn, &p.id, ThinkingLevel::Off).unwrap();
        assert_eq!(
            list_sessions_of_project(&conn, "p1").unwrap()[0].thinking_level,
            ThinkingLevel::Off
        );

        // 未知文本按自动处理，不因为一行看不懂就报错
        conn.execute(
            "UPDATE sessions SET thinking_level = 'ultra' WHERE id = 's1'",
            [],
        )
        .unwrap();
        assert_eq!(get_session(&conn, "s1").unwrap().unwrap().thinking_level, ThinkingLevel::Auto);
    }

    /// `migrate` 每次启动都跑，所以**必须幂等**——第二次不能再执行一遍 `ALTER`，
    /// 那会直接报「duplicate column name」让应用起不来。
    #[test]
    fn migration_is_idempotent() {
        let tmp = TempDb::new("idem");
        let conn = open(tmp.path()).unwrap();
        // 再跑两次，一次都不该出错
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
    }

    /// 空轨迹存 NULL 而不是 `[]`：两者对界面是一回事，但「这一轮有没有用过工具」
    /// 这个判断会因此变含糊。
    #[test]
    fn empty_traces_are_stored_as_null() {
        let tmp = TempDb::new("empty");
        let conn = open(tmp.path()).unwrap();
        append_message(&conn, "s", "assistant", "普通回答", None, None, Some(&[])).unwrap();
        assert!(list_messages(&conn, "s").unwrap()[0].tools.is_none());
    }

    /// 模型名、显示名和接入点名都是**按消息记的快照**，读回来必须原样；
    /// 没有的项（老消息 / 手动补的空串）就是 NULL，不拿当前目录或会话冒充。
    #[test]
    fn assistant_model_and_endpoint_are_stored_per_message() {
        let tmp = TempDb::new("model-endpoint");
        let conn = open(tmp.path()).unwrap();
        append_message_with_model(
            &conn,
            "s",
            "assistant",
            "第一条",
            None,
            None,
            None,
            None,
            Some("qwen3.5:4b"),
            Some("本机 Ollama"),
            Some("Qwen3.5 4B"),
            None,
            None,
        )
        .unwrap();
        append_message_with_model(
            &conn,
            "s",
            "assistant",
            "第二条",
            None,
            None,
            None,
            None,
            Some("gpt-4.1"),
            Some("   "),
            Some("   "),
            None,
            None,
        )
        .unwrap();
        let msgs = list_messages(&conn, "s").unwrap();
        assert_eq!(msgs[0].model.as_deref(), Some("qwen3.5:4b"));
        assert_eq!(msgs[0].endpoint_label.as_deref(), Some("本机 Ollama"));
        assert_eq!(msgs[0].model_label.as_deref(), Some("Qwen3.5 4B"));
        assert_eq!(msgs[1].model.as_deref(), Some("gpt-4.1"));
        assert_eq!(msgs[1].endpoint_label, None);
        assert_eq!(msgs[1].model_label, None);
    }

    #[test]
    fn notice_meta_round_trips_through_the_column() {
        let tmp = TempDb::new("notice-meta");
        let conn = open(tmp.path()).unwrap();
        let session = create_session(&conn, None, None, None).unwrap();
        let notice = crate::domain::NoticeMeta {
            kind: "subagent".into(),
            title: "代码审查".into(),
            status: "done".into(),
            task: Some("看改动".into()),
            usage: Some("输入 1.2K / 输出 300 token".into()),
            report_path: Some(".kivai/subagent-results/s/2026-x.md".into()),
            preview: Some("结论：没问题。…".into()),
            body: None,
            error: None,
        };
        append_notice_message(&conn, &session.id, "subagent", "给模型看的正文", &notice).unwrap();
        append_message(&conn, &session.id, "user", "普通消息", None, None, None).unwrap();

        let msgs = list_messages(&conn, &session.id).unwrap();
        assert_eq!(msgs[0].notice.as_ref(), Some(&notice));
        assert_eq!(msgs[0].content, "给模型看的正文", "模型看的正文不变");
        assert_eq!(msgs[1].notice, None);

        let after = list_messages_after(&conn, &session.id, Some(&msgs[0].id)).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].notice, None);
        let before = list_messages_before(&conn, &session.id, &msgs[1].id, 10).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].notice.as_ref(), Some(&notice));
    }

    /// Responses 接入点写进库里再读出来，协议必须原样回来——`from_str` 里
    /// 少一个显式分支，这里就会静默降级成 Chat Completions。
    #[test]
    fn responses_endpoint_protocol_roundtrips() {
        let tmp = TempDb::new("responses-endpoint");
        let conn = open(tmp.path()).unwrap();
        upsert_endpoint(
            &conn,
            "ep-responses",
            EndpointKind::Custom,
            "Responses 网关",
            "https://gateway.example/openai",
            Protocol::OpenAiResponses,
            None,
        )
        .unwrap();

        let row = get_endpoint(&conn, "ep-responses")
            .unwrap()
            .expect("应当能读回");
        assert_eq!(row.protocol, Protocol::OpenAiResponses);

        let listed = list_endpoints(&conn).unwrap();
        let ep = listed
            .iter()
            .find(|e| e.id == "ep-responses")
            .expect("应当出现在列表里");
        assert_eq!(ep.protocol, Protocol::OpenAiResponses);
    }

    /// 启动清理只收「默认标题 + 零消息」：说过话的、改过名的、归档项目里的都不能动。
    ///
    /// 这条防的是：上次直接关应用，空会话留在库里，`updated_at` 又是建会话那一刻，
    /// 每次启动都被当成「最近一条」打开，切到别的会话上它也不消失。
    #[test]
    fn discard_blank_sessions_only_drops_untouched() {
        let tmp = TempDb::new("blank");
        let conn = open(tmp.path()).unwrap();

        let loose_blank = create_session(&conn, None, None, None).unwrap();
        let project_blank = {
            conn.execute(
                "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
                 VALUES ('p-live', '在建项目', 'C:/tmp', NULL, 1, 1)",
                [],
            )
            .unwrap();
            create_session(&conn, Some("p-live"), None, None).unwrap()
        };

        // 说过话的（正常用法里第一句就改名了，这里模拟改名前的状态）
        let used = create_session(&conn, None, None, None).unwrap();
        append_message(&conn, &used.id, "user", "你好", None, None, None).unwrap();
        // 改过名但还没说话
        let renamed = create_session(&conn, None, None, None).unwrap();
        rename_session(&conn, &renamed.id, "起过名的草稿").unwrap();
        // 置顶过的空会话：用户明确要留，清理不该动它
        let pinned_blank = create_session(&conn, None, None, None).unwrap();
        set_session_pinned(&conn, &pinned_blank.id, true).unwrap();
        // 归档项目下的空会话是只读记录，不该碰
        conn.execute(
            "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
             VALUES ('p-old', '旧项目', 'C:/tmp', 1, 1, 1)",
            [],
        )
        .unwrap();
        let archived_blank = create_session(&conn, Some("p-old"), None, None).unwrap();
        // 子 Agent：崩溃在「建好会话」和「写任务」之间留下的残骸，放够一小时就收；
        // 标题不是默认的，只有子 Agent 这一支能碰到它。父会话用 `used`——它会留下来，
        // 免得 `delete_session` 的「父删子随删」替这一支把断言蒙混过去。
        let stale_child = create_subagent_session(
            &conn,
            "p-live",
            &used.id,
            "子 Agent：查日志",
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE sessions SET created_at = created_at - ?1 WHERE id = ?2",
            params![SUBAGENT_BLANK_TTL_MS + 1_000, stale_child.id],
        )
        .unwrap();
        // 刚建的（也许任务正写着）不能动
        let fresh_child = create_subagent_session(
            &conn,
            "p-live",
            &used.id,
            "子 Agent：还没写任务",
            None,
            None,
        )
        .unwrap();
        // 建得久但说过话的也不动——判据是「从没被用过」，不是「建得久」
        let spoke_child = create_subagent_session(
            &conn,
            "p-live",
            &used.id,
            "子 Agent：有任务",
            None,
            None,
        )
        .unwrap();
        append_message(&conn, &spoke_child.id, "user", "任务", None, None, None).unwrap();
        conn.execute(
            "UPDATE sessions SET created_at = created_at - ?1 WHERE id = ?2",
            params![SUBAGENT_BLANK_TTL_MS + 1_000, spoke_child.id],
        )
        .unwrap();

        let mut dropped = discard_blank_sessions(&conn).unwrap();
        dropped.sort();
        let mut want = vec![
            loose_blank.id.clone(),
            project_blank.id.clone(),
            stale_child.id.clone(),
        ];
        want.sort();
        assert_eq!(dropped, want, "该收的是空会话和过期的空子 Agent 会话");

        assert!(get_session(&conn, &loose_blank.id).unwrap().is_none());
        assert!(get_session(&conn, &project_blank.id).unwrap().is_none());
        assert!(get_session(&conn, &used.id).unwrap().is_some());
        assert!(get_session(&conn, &renamed.id).unwrap().is_some());
        assert!(get_session(&conn, &pinned_blank.id).unwrap().is_some());
        assert!(get_session(&conn, &archived_blank.id).unwrap().is_some());
        assert!(get_session(&conn, &stale_child.id).unwrap().is_none());
        assert!(get_session(&conn, &fresh_child.id).unwrap().is_some());
        assert!(get_session(&conn, &spoke_child.id).unwrap().is_some());

        // 再跑一次不该再删东西（启动流程可能在开发模式下跑两遍）
        assert!(discard_blank_sessions(&conn).unwrap().is_empty());
    }

    /// **老库升级**：加了 `corrected` 之前的库，打开之后必须能用。
    ///
    /// 和 `opening_an_old_db_adds_tools_json` 同一类 bug：`CREATE TABLE IF NOT EXISTS`
    /// 对已存在的表整个跳过，不会补列——开发者自己的库怎么试都正常，老用户的库
    /// 一跑 `MEMORY_COLS` 那句就是「no such column: corrected」，**记忆功能整个读不出来**。
    ///
    /// 所以手工造一个没有这一列的旧 `memories` 表，走正常 `open`，再真读真写一遍。
    #[test]
    fn opening_an_old_db_adds_corrected() {
        let tmp = TempDb::new("migrate-corrected");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE memories (
                     id TEXT PRIMARY KEY, content TEXT NOT NULL, source_session_id TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                     tier TEXT NOT NULL DEFAULT 'daily', hits INTEGER NOT NULL DEFAULT 0,
                     source_sessions INTEGER NOT NULL DEFAULT 0, last_session_id TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memories (id, content, created_at, updated_at, tier)
                 VALUES ('old1', '升级前就有的记忆', 1, 1, 'daily')",
                [],
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let all = list_memories_by_tier(&conn, Tier::Daily).expect("升级后的库要能读");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].content, "升级前就有的记忆");
        assert!(!all[0].corrected, "老记忆默认没被更正过");

        // 新列真的能写能读
        assert_eq!(correct_memory(&conn, "old1", "升级后的说法", false).unwrap(), 1);
        let after = list_memories_by_tier(&conn, Tier::Daily).unwrap();
        assert_eq!(after[0].content, "升级后的说法");
        assert!(after[0].corrected);
    }

    /// **老库升级**：加 `last_evidence_at` / `last_active_at` 之前的深度条目，
    /// 打开之后必须能直接进热集。
    ///
    /// 老条目在补列时把证据时间反推成 `created_at`。不反推的话，生成列里
    /// `last_evidence_at` 是 NULL，`last_active_at` 只剩召回和创建时间——只要
    /// 老条目从没被召回（大多数都是），它就会在升级后的第一次维护里被当成
    /// 「90 天没动静」直接归档，用户攒的记忆凭空消失。
    #[test]
    fn opening_an_old_db_gives_deep_rows_an_anchor() {
        let tmp = TempDb::new("migrate-anchor");
        let day = 24 * 60 * 60 * 1000;
        let created = now_ms() - 5 * day;
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE memories (
                     id TEXT PRIMARY KEY, content TEXT NOT NULL, source_session_id TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                     tier TEXT NOT NULL DEFAULT 'daily', hits INTEGER NOT NULL DEFAULT 0,
                     source_sessions INTEGER NOT NULL DEFAULT 0, last_session_id TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memories (id, content, created_at, updated_at, tier)
                 VALUES ('old-deep', '升级前就有的深度记忆', ?1, ?1, 'deep')",
                params![created],
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let m = get_memory(&conn, "old-deep").expect("升级后的库要能读").unwrap();
        assert_eq!(
            m.last_evidence_at,
            Some(created),
            "老深度条目的证据时间要按 created_at 补出来"
        );
        let hot = list_hot_chunks(&conn, now_ms() - 60 * day, 10).unwrap();
        assert!(
            hot.iter().any(|x| x.id == "old-deep"),
            "刚升级的老条目不能一上来就掉出热集"
        );
    }

    /// **老库升级时要把老账翻一遍**：`from_tools` 这一列刚补出来的那一次启动，
    /// 库里已经躺着的记忆要按**同一份判据**重新标一遍。
    ///
    /// 老库漏掉的恰恰是库里**已经存着**的那一条（从工具看过的目录路径里抽出来的
    /// 工作目录）。只给新记忆打标，用户手里那条会继续跨会话漏——而这条记忆
    /// 他自己是看不见「来源」的。
    #[test]
    fn opening_an_old_db_marks_memories_that_name_a_tool_path() {
        let dir = r"C:\Users\demo\AppData\Local\Temp\Kivai 测试 目录";
        let tmp = TempDb::new("migrate-from-tools");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            // 照**这一列存在之前**的形状造库：memories 没有 from_tools，
            // 但 messages 已经有 tools_json（那是更早的一次迁移，这次要能读它）
            conn.execute_batch(
                "CREATE TABLE messages (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                     content TEXT NOT NULL, thinking TEXT, stats_json TEXT,
                     tools_json TEXT, created_at INTEGER NOT NULL);
                 CREATE TABLE memories (
                     id TEXT PRIMARY KEY, content TEXT NOT NULL, source_session_id TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                     tier TEXT NOT NULL DEFAULT 'daily', hits INTEGER NOT NULL DEFAULT 0,
                     source_sessions INTEGER NOT NULL DEFAULT 0, last_session_id TEXT,
                     corrected INTEGER NOT NULL DEFAULT 0);",
            )
            .unwrap();

            // 一条真跑过工具的轮次，轨迹里带着那个路径
            let traces = serde_json::to_string(&vec![ToolTrace {
                id: "call_1".into(),
                name: "kivai_list_dir".into(),
                arguments: format!(r#"{{"path":"{dir}"}}"#),
                outcome: ToolOutcome::Ok,
                summary: format!("目录：{dir}"),
                duration_ms: 4,
                source: crate::domain::ToolSource::Deep,
                artifact: None,
                output_path: None,
                diff: None,
            }])
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, session_id, role, content, tools_json, created_at)
                 VALUES ('m1', 's1', 'assistant', '看完了', ?1, 1)",
                params![traces],
            )
            .unwrap();

            // 三条老记忆：报那个路径的、跟电脑无关的、以及一条长期记忆
            conn.execute_batch(&format!(
                "INSERT INTO memories (id, content, created_at, updated_at, tier) VALUES
                     ('old1', '他的工作目录是 {dir}', 1, 1, 'daily'),
                     ('old2', '用户主力语言是 Rust', 1, 1, 'daily'),
                     ('old3', '工作目录在 {dir} 里', 1, 1, 'deep')"
            ))
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let daily = list_memories_by_tier(&conn, Tier::Daily).unwrap();
        let named = daily.iter().find(|m| m.id == "old1").expect("老记忆要还在");
        assert!(named.from_tools, "报了工具碰过的路径，得标上：{daily:?}");
        let plain = daily.iter().find(|m| m.id == "old2").expect("老记忆要还在");
        assert!(!plain.from_tools, "跟这台电脑无关的那条不该被牵连");

        // 长期记忆不在这件事里：`from_tools` 管的是「日常记忆要不要注入」，
        // 长期那层的封存是开关自己决定的（见 `memory::build_system_prompt`）。
        let deep = list_memories_by_tier(&conn, Tier::Deep).unwrap();
        assert!(!deep[0].from_tools, "长期记忆不参与这个标记");
    }

    /// **翻旧账不许凭空白标**：从没用过深度AI 的老库（一条工具轨迹都没有），
    /// 里面那些手打字聊出来的路径不该被当成「AI 看过的东西」。
    ///
    /// 这条锁的是 `tainted.is_empty()` 那个提前返回。少了它，判据的输入就变成
    /// 「记忆里长什么样」，而不是「工具真碰过什么」——那正是这一整套设计要避免的事。
    #[test]
    fn an_old_db_without_any_tool_traces_marks_nothing() {
        let tmp = TempDb::new("migrate-no-traces");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                     content TEXT NOT NULL, thinking TEXT, stats_json TEXT,
                     tools_json TEXT, created_at INTEGER NOT NULL);
                 CREATE TABLE memories (
                     id TEXT PRIMARY KEY, content TEXT NOT NULL, source_session_id TEXT,
                     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                     tier TEXT NOT NULL DEFAULT 'daily', hits INTEGER NOT NULL DEFAULT 0,
                     source_sessions INTEGER NOT NULL DEFAULT 0, last_session_id TEXT,
                     corrected INTEGER NOT NULL DEFAULT 0);",
            )
            .unwrap();
            // 用户自己在对话里提过一个路径——**没有**任何工具碰过它
            conn.execute_batch(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                     VALUES ('m1', 's1', 'user', '我的笔记在 D:\\笔记\\重要.md', 1);
                 INSERT INTO memories (id, content, created_at, updated_at, tier)
                     VALUES ('old1', '他的笔记在 D:\\笔记\\重要.md', 1, 1, 'daily');",
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let daily = list_memories_by_tier(&conn, Tier::Daily).unwrap();
        assert!(
            !daily[0].from_tools,
            "没有工具碰过它，就不该被打上「来自工具」——封存日常记忆要凭证据，不凭形状"
        );
    }

    // ── 分层的那道闸门 ──

    /// 带深度操作标记的日常行**不在面板显示**。
    ///
    /// 它们正在等 `flush` 写进深度层；展示出来会让人以为可以编辑或删除。用户
    /// 2026-11-12 定的：「展示什么就能编辑或清理什么，隐藏的不能清」。批量清理
    /// 也不会带走它们（见 `batch_delete_only_touches_plain_daily_rows`）。
    #[test]
    fn marked_daily_rows_are_hidden_from_the_panel() {
        let tmp = TempDb::new("marked-daily");
        let conn = open(tmp.path()).unwrap();
        let normal = insert_memory(&conn, "普通日常", None, Tier::Daily, false).unwrap();
        let marked = insert_marked_daily(
            &conn,
            "待写进深度层的事实",
            None,
            false,
            MemoryMark::Add,
            None,
            None,
            None,
            &[],
        )
        .unwrap();

        let rows = list_daily_memory_rows(&conn).unwrap();
        assert!(rows.iter().any(|r| r.memory.id == normal.id));
        assert!(
            !rows.iter().any(|r| r.memory.id == marked.id),
            "带深度操作标记的日常行不该出现在面板"
        );

        let left = list_marked_daily(&conn).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].mark, MemoryMark::Add);
    }

    /// 判重命中后合并正文：新半句真的进库，已处理标记清掉（否则 ETL 不会再
    /// 看它一眼，新半句永远进不了深度层），计数照常 +1。
    #[test]
    fn merging_daily_content_keeps_new_text_and_reopens_promotion() {
        let tmp = TempDb::new("merge-daily");
        let conn = open(tmp.path()).unwrap();
        let m = insert_memory(&conn, "用户叫小杰", Some("s1"), Tier::Daily, false).unwrap();
        mark_daily_promoted(&conn, &[(m.id.clone(), m.content.clone())], 123).unwrap();
        assert_eq!(count_unprocessed_daily(&conn).unwrap(), 0);

        let n = merge_daily_content(&conn, &m.id, "用户叫小杰；做后端", Some("s2")).unwrap();
        assert_eq!(n, 1);
        let got = get_memory(&conn, &m.id).unwrap().unwrap();
        assert_eq!(got.content, "用户叫小杰；做后端");
        assert_eq!(got.promoted_at, None, "新半句要重新进入 ETL");
        assert_eq!(got.hits, 1, "命中照常记一次");
        assert!(got.embedding_stale, "正文变了，旧向量作废");
        assert_eq!(count_unprocessed_daily(&conn).unwrap(), 1);

        // 带标记的行不能从这条口子被改：它走 flush，正文是那次操作的原文。
        let marked = insert_marked_daily(
            &conn,
            "待写进深度层的事实",
            None,
            false,
            MemoryMark::Add,
            None,
            None,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(
            merge_daily_content(&conn, &marked.id, "被改过的正文", None).unwrap(),
            0
        );
        assert_eq!(
            get_memory(&conn, &marked.id).unwrap().unwrap().content,
            "待写进深度层的事实"
        );
    }

    /// 新增的 fact 先是一行普通日常：面板可见、可改，`promoted_at` 为空；
    /// 做梦晋升后日常行留着，但日常注入不再念它（只收 `promoted_at IS NULL`）。
    #[test]
    fn daily_facts_are_ordinary_rows_until_promotion() {
        let tmp = TempDb::new("fact-daily");
        let conn = open(tmp.path()).unwrap();
        let fact =
            insert_daily_fact(&conn, "用户的主力语言是 Rust", Some("s1"), false, &[]).unwrap();
        assert_eq!(fact.kind, MemoryKind::Fact);
        assert_eq!(fact.tier, Tier::Daily);
        assert_eq!(fact.promoted_at, None);

        let recent = list_recent_unpromoted_daily(&conn, 30).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].kind, MemoryKind::Fact, "日常注入要能看见它");

        // 面板改一条 fact 和改 chunk 是同一条路。
        assert_eq!(
            update_memory(&conn, &fact.id, "用户的主力语言是 Python").unwrap(),
            1
        );

        mark_daily_promoted(
            &conn,
            &[(fact.id.clone(), "用户的主力语言是 Python".into())],
            1,
        )
        .unwrap();
        assert!(
            list_recent_unpromoted_daily(&conn, 30).unwrap().is_empty(),
            "晋升后由深度层召回，不再走日常注入"
        );
        let kept = get_memory(&conn, &fact.id).unwrap().unwrap();
        assert_eq!(kept.kind, MemoryKind::Fact, "日常源行要留着，和 chunk 一样");
        assert!(kept.promoted_at.is_some());
    }

    /// 排队中的深度操作要单独报数：面板会隐藏它们，状态页不能再装看不见。
    #[test]
    fn queued_marked_rows_are_counted_separately() {
        let tmp = TempDb::new("queued-count");
        let conn = open(tmp.path()).unwrap();
        insert_memory(&conn, "普通日常", None, Tier::Daily, false).unwrap();
        insert_marked_daily(
            &conn,
            "待写进深度层的事实",
            None,
            false,
            MemoryMark::Add,
            None,
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(count_queued_marked_daily(&conn).unwrap(), 1);
        assert_eq!(count_unprocessed_daily(&conn).unwrap(), 1, "两条队列分开算");
    }

    /// 面板的跳转按钮靠这两个标记决定状态：会话没了要失效，消息被清空则退化成
    /// 「只打开会话」。这里钉住 SQL 算得对——前端不该拿 id 自己去猜，
    /// 而且归档项目的会话不在 `list_sessions` 里，前端猜会把它们误判成已删除。
    #[test]
    fn daily_memory_rows_report_missing_sources() {
        let tmp = TempDb::new("memory-sources");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let m = append_message(&conn, &s.id, "user", "你好", None, None, None).unwrap();

        let alive = insert_memory(&conn, "有来源的一条", Some(&s.id), Tier::Daily, false).unwrap();
        set_memory_source_message(&conn, &alive.id, Some(&m.id)).unwrap();
        let orphan = insert_memory(&conn, "来源没了一条", Some("gone"), Tier::Daily, false).unwrap();
        set_memory_source_message(&conn, &orphan.id, Some("gone-msg")).unwrap();

        let rows = list_daily_memory_rows(&conn).unwrap();
        let row = |id: &str| rows.iter().find(|r| r.memory.id == id).unwrap();
        assert!(row(&alive.id).session_exists);
        assert!(row(&alive.id).message_exists);
        assert!(row(&alive.id).memory.source_message_id.is_some());
        assert!(!row(&orphan.id).session_exists);
        assert!(!row(&orphan.id).message_exists);

        // 清空消息：会话还在、消息没了。按钮只能退化成「打开会话」，不能整个失效。
        conn.execute("DELETE FROM messages WHERE id = ?1", params![m.id])
            .unwrap();
        let rows = list_daily_memory_rows(&conn).unwrap();
        let again = rows.iter().find(|r| r.memory.id == alive.id).unwrap();
        assert!(again.session_exists);
        assert!(!again.message_exists);
    }

    /// 老库升级时补锚点：`created_at` 就是这条记忆被抽出来的时刻，
    /// 同一会话里不晚于它的**最近一条用户消息**就是当时的锚点。
    ///
    /// 钉四件事：优先用户消息（不是紧跟着的 AI 回复）、晚于入库的消息不算、
    /// 一条用户消息都没有才退回最后一条、只补日常层。
    #[test]
    fn backfill_source_message_prefers_the_last_user_message() {
        let tmp = TempDb::new("backfill-anchor");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let ask = append_message(&conn, &s.id, "user", "我说的事", None, None, None).unwrap();
        let reply = append_message(&conn, &s.id, "assistant", "AI 的回答", None, None, None).unwrap();
        let later = append_message(&conn, &s.id, "user", "入库之后才出现的", None, None, None).unwrap();

        // 只有助手消息的会话：没有用户消息可锚，退回最后一条。
        let s2 = create_session(&conn, None, None, None).unwrap();
        let only_reply = append_message(&conn, &s2.id, "assistant", "只有工具回执", None, None, None)
            .unwrap();

        let daily = insert_memory(&conn, "记住的事", Some(&s.id), Tier::Daily, false).unwrap();
        let tool_only = insert_memory(&conn, "工具回执里的一条", Some(&s2.id), Tier::Daily, false)
            .unwrap();
        let deep = insert_memory(&conn, "深度层不补", Some(&s.id), Tier::Deep, false).unwrap();
        let no_session = insert_memory(&conn, "没有来源会话", None, Tier::Daily, false).unwrap();

        // 显式拉开时间：100 < 200 <= 记忆的 300 < 400
        for (id, at) in [
            (&ask.id, 100),
            (&reply.id, 200),
            (&later.id, 400),
            (&only_reply.id, 200),
        ] {
            conn.execute(
                "UPDATE messages SET created_at = ?2 WHERE id = ?1",
                params![id, at],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE memories SET created_at = 300, updated_at = 300 WHERE id IN (?1, ?2)",
            params![daily.id, tool_only.id],
        )
        .unwrap();

        backfill_source_message(&conn, true).unwrap();

        let rows = list_daily_memory_rows(&conn).unwrap();
        let get = |id: &str| rows.iter().find(|r| r.memory.id == id).unwrap();
        assert_eq!(
            get(&daily.id).memory.source_message_id.as_deref(),
            Some(ask.id.as_str()),
            "取的是入库那一刻为止的最近一条用户消息，不是 AI 回复，更不是之后的消息"
        );
        assert_eq!(
            get(&tool_only.id).memory.source_message_id.as_deref(),
            Some(only_reply.id.as_str()),
            "没有用户消息时退回最后一条"
        );
        assert!(get(&no_session.id).memory.source_message_id.is_none());

        // 深度层不参与这个跳转，不补——避免拿做梦的时间反推出一条无关消息。
        let deep_row = list_memories_by_tier(&conn, Tier::Deep).unwrap();
        assert_eq!(deep_row[0].id, deep.id);
        assert!(deep_row[0].source_message_id.is_none());
    }

    /// 上一版按「最后一条消息」补过锚点的库：这一版要不覆盖空值限制，把锚点改成
    /// 最近一条用户消息；但会话摘要导入的行不能动——它的锚点是压缩水位线，
    /// 按时间反推会指到摘要之后的消息上。
    #[test]
    fn rebackfill_overwrites_old_anchors_but_keeps_summary_anchors() {
        let tmp = TempDb::new("rebackfill-anchor");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let ask = append_message(&conn, &s.id, "user", "我说的事", None, None, None).unwrap();
        let reply = append_message(&conn, &s.id, "assistant", "AI 的回答", None, None, None).unwrap();
        for (id, at) in [(&ask.id, 100), (&reply.id, 200)] {
            conn.execute(
                "UPDATE messages SET created_at = ?2 WHERE id = ?1",
                params![id, at],
            )
            .unwrap();
        }

        // 旧回填留下的锚点：指向 AI 回复。
        let old = insert_memory(&conn, "旧锚点的一条", Some(&s.id), Tier::Daily, false).unwrap();
        set_memory_source_message(&conn, &old.id, Some(&reply.id)).unwrap();

        // 摘要导入的行：锚点就是压缩水位线（这里用一个不存在的 id 足够区分）。
        let summary =
            insert_memory(&conn, "摘要里的一条", Some(&s.id), Tier::Daily, false).unwrap();
        set_memory_source_message(&conn, &summary.id, Some("watermark")).unwrap();
        conn.execute(
            "UPDATE memories SET from_summary = 1, created_at = 300, updated_at = 300 WHERE id = ?1",
            params![summary.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE memories SET created_at = 300, updated_at = 300 WHERE id = ?1",
            params![old.id],
        )
        .unwrap();

        backfill_source_message(&conn, false).unwrap();

        let rows = list_daily_memory_rows(&conn).unwrap();
        let get = |id: &str| rows.iter().find(|r| r.memory.id == id).unwrap();
        assert_eq!(
            get(&old.id).memory.source_message_id.as_deref(),
            Some(ask.id.as_str()),
            "旧锚点要改成最近一条用户消息"
        );
        assert_eq!(
            get(&summary.id).memory.source_message_id.as_deref(),
            Some("watermark"),
            "摘要导入的水位线不能被时间反推覆盖"
        );
    }

    /// 面板上的改和删**都只对日常层生效**。
    ///
    /// 层判定写在 SQL 的 `WHERE` 里（不是「先查后改」）：查和改之间另一个线程可以
    /// 把它晋升走，那一下就会落到长期层上——而那一层只有做梦能动。返回 0 行是
    /// 调用方唯一能察觉到「没改着」的信号，所以这里断言的正是这个数字。
    #[test]
    fn panel_writes_never_touch_the_deep_layer() {
        let tmp = TempDb::new("daily-writes");
        let conn = open(tmp.path()).unwrap();
        let id = insert_memory(&conn, "沉淀下去的一条", None, Tier::Deep, false)
            .unwrap()
            .id;

        assert_eq!(update_memory(&conn, &id, "面板上改的").unwrap(), 0, "改不着");
        assert_eq!(delete_memory(&conn, &id).unwrap(), 0, "删不着");
        assert_eq!(correct_memory(&conn, &id, "更正", false).unwrap(), 0, "更正也改不着");

        let deep = list_memories_by_tier(&conn, Tier::Deep).unwrap();
        assert_eq!(deep.len(), 1, "长期记忆纹丝不动");
        assert_eq!(deep[0].content, "沉淀下去的一条");

        // 日常记忆照样能改能删
        let daily = insert_memory(&conn, "日常的一条", None, Tier::Daily, false)
            .unwrap()
            .id;
        assert_eq!(update_memory(&conn, &daily, "改过了").unwrap(), 1);
        assert_eq!(delete_memory(&conn, &daily).unwrap(), 1);
        // 不在的 id 同样是 0 行——调用方要能把它和「是长期记忆」分开（见
        // `commands::daily_write_refused`）
        assert_eq!(delete_memory(&conn, "根本没有这个 id").unwrap(), 0);
        assert_eq!(memory_tier(&conn, &id).unwrap(), Some(Tier::Deep));
        assert_eq!(memory_tier(&conn, "根本没有这个 id").unwrap(), None);
    }

    /// 面板的批量删除同样只碰**无标记的日常行**：长期 id 和待处理行即使混进
    /// 选中列表也会被跳过，返回值只算真删掉的条数。
    #[test]
    fn batch_delete_only_touches_plain_daily_rows() {
        let tmp = TempDb::new("daily-batch-delete");
        let conn = open(tmp.path()).unwrap();
        let deep = insert_memory(&conn, "深层的", None, Tier::Deep, false)
            .unwrap()
            .id;
        let a = insert_memory(&conn, "要删的一", None, Tier::Daily, false)
            .unwrap()
            .id;
        let b = insert_memory(&conn, "要删的二", None, Tier::Daily, false)
            .unwrap()
            .id;
        let keep = insert_memory(&conn, "没选的", None, Tier::Daily, false)
            .unwrap()
            .id;
        let marked = insert_marked_daily(
            &conn,
            "待写进深度层的事实",
            None,
            false,
            MemoryMark::Add,
            None,
            None,
            None,
            &[],
        )
        .unwrap()
        .id;

        let n = delete_daily_memories(
            &conn,
            &[a.clone(), deep.clone(), b.clone(), marked.clone()],
        )
        .unwrap();
        assert_eq!(n, 2, "只算真删掉的日常行");
        assert!(get_memory(&conn, &a).unwrap().is_none());
        assert!(get_memory(&conn, &b).unwrap().is_none());
        assert_eq!(memory_tier(&conn, &deep).unwrap(), Some(Tier::Deep));
        assert!(
            get_memory(&conn, &marked).unwrap().is_some(),
            "待处理的深度操作不能被批量清理带走"
        );
        assert_eq!(memory_tier(&conn, &keep).unwrap(), Some(Tier::Daily));
    }


    /// 面板手动编辑会打上 `manual_edit_at`，并且**退出普通 ETL 队列**：
    /// 它由做梦里的手动同步分支处理，不能既被 ETL 当新增量、又被同步分支改一次。
    /// 对话里的更正后发生，以更新的动作为准，清掉这个标记。
    #[test]
    fn panel_edit_marks_manual_sync_and_leaves_the_normal_etl_queue() {
        let tmp = TempDb::new("manual-marker");
        let conn = open(tmp.path()).unwrap();
        let m = insert_memory(&conn, "旧说法", None, Tier::Daily, false).unwrap();

        assert_eq!(update_memory(&conn, &m.id, "面板改过的新说法").unwrap(), 1);
        assert_eq!(count_manual_edits(&conn).unwrap(), 1);
        assert_eq!(count_unprocessed_daily(&conn).unwrap(), 0, "不能重复进普通 ETL");
        assert!(
            list_unprocessed_daily(&conn, None, 50)
                .unwrap()
                .iter()
                .all(|r| r.id != m.id),
            "普通 ETL 列表里不该再出现它"
        );
        let (row, at) = get_manual_edit_row(&conn, &m.id).unwrap().expect("要在手动队列里");
        assert_eq!(row.content, "面板改过的新说法");
        assert!(row.corrected);
        assert_eq!(at, row.updated_at);

        correct_memory(&conn, &m.id, "对话里又纠正了一次", false).unwrap();
        assert_eq!(count_manual_edits(&conn).unwrap(), 0, "更新的用户动作清掉手动标记");
        assert_eq!(count_pending_corrections(&conn).unwrap(), 1);
    }

    /// 手动同步的收尾必须是**条件写**：时间戳和正文都对得上才清标记。
    /// 否则同步期间用户又改一次，旧快照会把新编辑的待办吞掉。
    #[test]
    fn manual_edit_cas_requires_the_same_time_and_text() {
        let tmp = TempDb::new("manual-cas");
        let conn = open(tmp.path()).unwrap();
        let m = insert_memory(&conn, "第一版", None, Tier::Daily, false).unwrap();
        update_memory(&conn, &m.id, "第二版").unwrap();
        let (_, at) = get_manual_edit_row(&conn, &m.id).unwrap().unwrap();

        assert_eq!(
            clear_manual_edit(&conn, &m.id, at, "别的文本").unwrap(),
            0,
            "正文对不上不能清"
        );
        assert_eq!(
            mark_manual_edit_promoted(&conn, &m.id, at, "别的文本", now_ms()).unwrap(),
            0,
            "正文对不上不能标已晋升"
        );
        assert_eq!(get_manual_edit_row(&conn, &m.id).unwrap().unwrap().0.content, "第二版");
        assert_eq!(count_manual_edits(&conn).unwrap(), 1, "两次失败都不能丢待办");

        assert_eq!(
            mark_manual_edit_promoted(&conn, &m.id, at, "第二版", 12345).unwrap(),
            1
        );
        assert_eq!(count_manual_edits(&conn).unwrap(), 0);
        let row = get_memory(&conn, &m.id).unwrap().unwrap();
        assert_eq!(row.promoted_at, Some(12345));
    }

    // ─────────────────────────── 产出 ───────────────────────────

    /// 同一个路径登记两次 → **只有一行**，而且用的是后面那一次的标题和来源。
    ///
    /// 去重是全局的（按小写路径），不是「同一个会话里」：用户在另一个会话里又做了
    /// 一遍同一个文件，产出列表里仍然只该有一行。
    #[test]
    fn an_output_is_upserted_by_path_across_sessions() {
        let tmp = TempDb::new("output-upsert");
        let conn = open(tmp.path()).unwrap();
        let a = create_session(&conn, None, None, None).unwrap();
        let b = create_session(&conn, None, None, None).unwrap();

        let first = upsert_output(
            &conn,
            &a.id,
            None,
            crate::domain::OutputKind::File,
            "旧标题",
            None,
            r"C:\out\报告.md",
            r"c:\out\报告.md",
        )
        .unwrap();
        let second = upsert_output(
            &conn,
            &b.id,
            None,
            crate::domain::OutputKind::File,
            "新标题",
            Some("第二版"),
            r"C:\out\报告.md",
            r"c:\out\报告.md",
        )
        .unwrap();

        assert_eq!(first.id, second.id, "同一个路径必须还是同一条记录");
        let rows = list_outputs(&conn).unwrap();
        assert_eq!(rows.len(), 1, "不许堆两行：{rows:?}");
        assert_eq!(rows[0].output.title, "新标题");
        assert_eq!(rows[0].output.summary.as_deref(), Some("第二版"));
        assert_eq!(rows[0].output.session_id, b.id, "来源会话跟着最后一次走");
    }

    /// 删父会话要把它派出去的子 Agent 会话一起收掉：它们是这次派活的账，
    /// 父会话没了就没有归属。子 Agent 不能再派子 Agent，所以一层就够。
    #[test]
    fn deleting_a_chat_session_also_deletes_its_subagent_sessions() {
        let tmp = TempDb::new("subagent-cascade");
        let conn = open(tmp.path()).unwrap();
        let parent = create_session(&conn, Some("p-1"), None, None).unwrap();
        let child =
            create_subagent_session(&conn, "p-1", &parent.id, "子 Agent · 审查", None, None)
                .unwrap();
        append_message(&conn, &parent.id, "user", "派个活", None, None, None).unwrap();
        append_message(&conn, &child.id, "assistant", "做完了", None, None, None).unwrap();

        delete_session(&conn, &parent.id).unwrap();

        assert!(get_session(&conn, &parent.id).unwrap().is_none());
        assert!(
            get_session(&conn, &child.id).unwrap().is_none(),
            "子会话要跟着走"
        );
        assert!(list_messages(&conn, &child.id).unwrap().is_empty());
    }

    /// 会话删了、`/clear` 了，**产出记录和文件都还在**：磁盘上的东西又没消失。
    #[test]
    fn output_records_survive_session_delete_and_clear() {
        let tmp = TempDb::new("output-survive");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let msg = append_message(&conn, &s.id, "assistant", "做好了", None, None, None).unwrap();
        upsert_output(
            &conn,
            &s.id,
            Some(&msg.id),
            crate::domain::OutputKind::File,
            "报告",
            None,
            r"C:\out\a.md",
            r"c:\out\a.md",
        )
        .unwrap();

        // 消息清掉：记录还在，但「回到对话」这条路没了
        clear_messages(&conn, &s.id).unwrap();
        let rows = list_outputs(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].message_exists, "消息没了就得说没了");

        // 会话删掉：记录照样在，会话名跟着变成空（LEFT JOIN）
        delete_session(&conn, &s.id).unwrap();
        let rows = list_outputs(&conn).unwrap();
        assert_eq!(rows.len(), 1, "产出不跟会话一起走");
        assert!(rows[0].session_title.is_none(), "{rows:?}");
    }

    /// 批量清理只删传进来的那几条；不在名单里的原样留着，重复 id 不会多删。
    #[test]
    fn batch_delete_outputs_removes_only_the_listed_records() {
        let tmp = TempDb::new("output-batch-delete");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let mut ids = Vec::new();
        for (n, path) in ["a.md", "b.md", "c.md"].iter().enumerate() {
            let out = upsert_output(
                &conn,
                &s.id,
                None,
                crate::domain::OutputKind::File,
                &format!("产出 {n}"),
                None,
                &format!(r"C:\out\{path}"),
                &format!(r"c:\out\{path}"),
            )
            .unwrap();
            ids.push(out.id);
        }

        let removed = delete_outputs(&conn, &[ids[0].clone(), ids[2].clone()]).unwrap();
        assert_eq!(removed, 2);
        let rows = list_outputs(&conn).unwrap();
        assert_eq!(rows.len(), 1, "只该剩没点名的那个：{rows:?}");
        assert_eq!(rows[0].output.id, ids[1]);

        // 表里已经没有的 id 删不动，也不报错。
        assert_eq!(delete_outputs(&conn, &[ids[0].clone()]).unwrap(), 0);
        assert_eq!(delete_outputs(&conn, &[]).unwrap(), 0);
    }

    /// 工具图片随消息落库、`list_messages` 挂上元数据、清空/删会话时一起没。
    ///
    /// 最后那一条靠外键 `ON DELETE CASCADE`（`open` 里开了 `foreign_keys=ON`）。
    /// 这条不测的话，删掉会话会留下一堆孤儿 BLOB——界面上看不见，库只会一直变大。
    #[test]
    fn message_images_attach_to_their_message_and_die_with_it() {
        let tmp = TempDb::new("images");
        let media = TempMedia::new("images");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let msg = append_message(&conn, &s.id, "assistant", "看到了", None, None, None).unwrap();

        // 第一张：界面看原图，模型拿压缩副本，缩略图另存一份。
        let full_a = media.file("a.model.png", b"full-a");
        let orig_a = media.file("a.png", b"orig-a");
        let thumb_a = media.file("a.thumb.jpg", b"thumb-a");
        // 第二张：没有另存原图，界面直接看模型副本。
        let full_b = media.file("b.model.jpg", b"full-b");
        let thumb_b = media.file("b.thumb.jpg", b"thumb-b");

        append_message_images(
            &conn,
            &msg.id,
            &[
                NewMessageImage {
                    source: "screenshot",
                    caption: "窗口「记事本」",
                    mime: "image/png",
                    width: 800,
                    height: 600,
                    bytes: 6,
                    path: &orig_a,
                    model_mime: "image/png",
                    model_path: &full_a,
                    thumb_path: &thumb_a,
                    external: false,
                    output_title: None,
                },
                NewMessageImage {
                    source: "file",
                    caption: "图片「logo.png」",
                    mime: "image/jpeg",
                    width: 10,
                    height: 20,
                    bytes: 6,
                    path: &full_b,
                    model_mime: "image/jpeg",
                    model_path: &full_b,
                    thumb_path: &thumb_b,
                    external: false,
                    output_title: None,
                },
            ],
        )
        .unwrap();

        let msgs = list_messages(&conn, &s.id).unwrap();
        assert_eq!(msgs.len(), 1);
        let imgs = &msgs[0].images;
        assert_eq!(imgs.len(), 2, "两张图都要挂在这条消息上");
        assert_eq!(imgs[0].source, "screenshot");
        assert_eq!(imgs[0].caption, "窗口「记事本」");
        assert_eq!((imgs[0].width, imgs[0].height), (800, 600));
        // 落库的是**完整图**的字节数，不是缩略图
        assert_eq!(imgs[0].bytes, 6);
        assert_eq!(imgs[1].mime, "image/jpeg");

        // 按 id 取字节：模型副本和缩略图各是各的文件
        let (mime, full) = image_bytes(&conn, &imgs[0].id, false).unwrap().unwrap();
        assert_eq!((mime.as_str(), full.as_slice()), ("image/png", b"full-a".as_slice()));
        let (mime, thumb) = image_bytes(&conn, &imgs[0].id, true).unwrap().unwrap();
        assert_eq!((mime.as_str(), thumb.as_slice()), ("image/jpeg", b"thumb-a".as_slice()));

        // 界面查看优先拿原图；模型副本不受影响
        let (mime, shown) = image_display_bytes(&conn, &imgs[0].id).unwrap().unwrap();
        assert_eq!((mime.as_str(), shown.as_slice()), ("image/png", b"orig-a".as_slice()));
        // 老图/小图没有另存原图时，显示路径就是模型副本，而不是报错
        let (mime, shown) = image_display_bytes(&conn, &imgs[1].id).unwrap().unwrap();
        assert_eq!((mime.as_str(), shown.as_slice()), ("image/jpeg", b"full-b".as_slice()));
        assert!(
            image_display_bytes(&conn, "nope").unwrap().is_none(),
            "查不到的 id 返回 None"
        );

        // 清空消息 → 图跟着没
        clear_messages(&conn, &s.id).unwrap();
        assert!(
            image_bytes(&conn, &imgs[0].id, false).unwrap().is_none(),
            "清空消息之后图片行不能留下"
        );
        // 文件本身不归 `clear_messages` 管，行没了但文件还在
        assert!(std::path::Path::new(&orig_a).exists());

        // 删会话 → 同一条路（外键在那一次删除里也生效）
        let msg = append_message(&conn, &s.id, "assistant", "又看到了", None, None, None).unwrap();
        let full_c = media.file("c.model.png", b"x");
        let thumb_c = media.file("c.thumb.jpg", b"y");
        append_message_images(
            &conn,
            &msg.id,
            &[NewMessageImage {
                source: "file",
                caption: "图片「b.png」",
                mime: "image/png",
                width: 1,
                height: 1,
                bytes: 1,
                path: &full_c,
                model_mime: "image/png",
                model_path: &full_c,
                thumb_path: &thumb_c,
                external: false,
                output_title: None,
            }],
        )
        .unwrap();
        let id = list_messages(&conn, &s.id).unwrap()[0].images[0].id.clone();
        delete_session(&conn, &s.id).unwrap();
        assert!(image_bytes(&conn, &id, false).unwrap().is_none());
    }

    /// 删掉的数据要**真的把磁盘页还回去**，不能只从表里消失。
    /// 不做这一步的话，用户删完会话一看 `kivai.db` 还是几百 MB。
    #[test]
    fn deleting_a_session_reclaims_the_space_it_took() {
        let tmp = TempDb::new("reclaim");
        let conn = open(tmp.path()).unwrap();
        let mode: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "INCREMENTAL：删除路径才能按需回收");

        let s = create_session(&conn, None, None, None).unwrap();
        // 图片字节已经不在库里了；用一大段正文把库撑大，删会话仍要回收。
        let big = "图".repeat(200_000);
        append_message(&conn, &s.id, "assistant", &big, None, None, None).unwrap();
        let before: i64 = conn
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .unwrap();

        delete_session(&conn, &s.id).unwrap();

        let free: i64 = conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap();
        assert_eq!(free, 0, "删除路径应该顺手回收空闲页");
        let after: i64 = conn
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .unwrap();
        assert!(after < before, "库文件页数要变小：{before} -> {after}");
    }

    /// 老库（`auto_vacuum=NONE`）打开一次就要转成 INCREMENTAL，否则回收无路可走。
    #[test]
    fn an_old_database_is_converted_to_incremental_vacuum() {
        let tmp = TempDb::new("legacy-vacuum");
        {
            let raw = Connection::open(tmp.path()).unwrap();
            raw.execute_batch("CREATE TABLE marker (id INTEGER)").unwrap();
        }
        let conn = open(tmp.path()).unwrap();
        let mode: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2);
    }

    /// 历史连接没开外键时可能留下孤儿附件行；启动扫一遍要能把它们清掉。
    #[test]
    fn startup_sweep_drops_attachment_rows_whose_message_is_gone() {
        let tmp = TempDb::new("orphans");
        let conn = open(tmp.path()).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "INSERT INTO message_files
               (id, message_id, name, mime, bytes, truncated, content, created_at)
             VALUES ('f1', 'ghost', 'a.txt', 'text/plain', 1, 0, 'x', 0)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();

        drop_orphan_attachments(&conn).unwrap();

        let left: i64 = conn
            .query_row("SELECT count(*) FROM message_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    /// 用户添加的文本附件：随消息落库、`list_messages` 只挂元数据、回放时拿到
    /// 「引用 + 摘录」，按 id 能取全文，清空/删会话时一起没。
    #[test]
    fn message_files_attach_and_replay_with_their_message() {
        let tmp = TempDb::new("files");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let msg = append_message(&conn, &s.id, "user", "看看这个", None, None, None).unwrap();
        append_message_files(
            &conn,
            &msg.id,
            &[
                NewMessageFile {
                    name: "a.txt",
                    mime: "text/plain; charset=utf-8",
                    bytes: 5,
                    truncated: false,
                    content: "hello",
                },
                NewMessageFile {
                    name: "b.md",
                    mime: "text/plain; charset=utf-8",
                    bytes: 900_000,
                    truncated: true,
                    content: "# 很长的东西",
                },
            ],
        )
        .unwrap();

        // 列表里只挂元数据：文件名、大小、截断标记
        let msgs = list_messages(&conn, &s.id).unwrap();
        assert_eq!(msgs.len(), 1);
        let files = &msgs[0].files;
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[0].bytes, 5);
        assert!(!files[0].truncated);
        assert!(files[1].truncated);

        // 组装请求时拿到的是引用 + 摘录，不是整份正文
        let latest = latest_attachment_message(&conn, &s.id).unwrap();
        assert_eq!(latest.as_deref(), Some(msg.id.as_str()));
        let attached = replay_attachments(&conn, &s.id, latest.as_deref(), 500).unwrap();
        let texts = attached.text_excerpts.get(&msg.id).unwrap();
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0].id.len(), 36, "附件 id 要能被工具当句柄");
        assert_eq!(texts[0].name, "a.txt");
        assert_eq!(texts[0].bytes, 5, "报的是原文件大小");
        assert_eq!(texts[0].content, "hello");
        assert!(!texts[0].clipped);
        assert_eq!(texts[1].content, "# 很长的东西");
        assert!(attached.images.is_empty());

        // 按 id 取全文：会话内拿得到，别的会话拿不到
        let got = attachment_text(&conn, &s.id, &texts[1].id).unwrap().unwrap();
        assert_eq!(got.name, "b.md");
        assert_eq!(got.content, "# 很长的东西");
        assert!(got.truncated);
        let other = create_session(&conn, None, None, None).unwrap();
        assert!(attachment_text(&conn, &other.id, &texts[1].id).unwrap().is_none());

        // 清空消息 → 附件跟着没（外键级联）
        clear_messages(&conn, &s.id).unwrap();
        assert!(latest_attachment_message(&conn, &s.id).unwrap().is_none());
        let attached = replay_attachments(&conn, &s.id, None, 500).unwrap();
        assert!(attached.text_excerpts.is_empty());
        assert!(attachment_text(&conn, &s.id, &texts[1].id).unwrap().is_none());
    }

    /// 用户添加的音频附件：元数据随消息、回放拿到引用、按 id 取路径，
    /// 删会话前能收集到文件路径，启动清理只删没入库的文件。
    #[test]
    fn message_audios_attach_replay_and_sweep_without_rows() {
        let tmp = TempDb::new("audios");
        let store = TempMedia::new("audios");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let msg = append_message(&conn, &s.id, "user", "听这段", None, None, None).unwrap();
        let kept = store.file("kept.wav", b"RIFF....WAVE");
        let dir = std::path::Path::new(&kept).parent().unwrap().to_path_buf();
        let orphan = dir.join("orphan.wav");
        std::fs::write(&orphan, b"RIFF....WAVE").unwrap();
        let id = new_id();
        append_message_audios(
            &conn,
            &msg.id,
            &[NewMessageAudio {
                id: &id,
                name: "talk.wav",
                mime: "audio/wav",
                bytes: 12,
                duration_ms: 1000,
                sample_rate: 16000,
                channels: 1,
                bits: 16,
                path: &kept,
            }],
        )
        .unwrap();

        let msgs = list_messages(&conn, &s.id).unwrap();
        assert_eq!(msgs[0].audios.len(), 1);
        assert_eq!(msgs[0].audios[0].id, id);
        assert_eq!(msgs[0].audios[0].name, "talk.wav");
        assert_eq!(msgs[0].audios[0].duration_ms, 1000);
        assert_eq!(msgs[0].audios[0].bytes, 12);

        let latest = latest_attachment_message(&conn, &s.id).unwrap();
        assert_eq!(latest.as_deref(), Some(msg.id.as_str()));
        let attached = replay_attachments(&conn, &s.id, latest.as_deref(), 500).unwrap();
        let refs = attached.audios.get(&msg.id).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].id, id);
        assert_eq!(refs[0].name, "talk.wav");
        assert_eq!(refs[0].duration_ms, 1000);

        let got = attachment_audio(&conn, &s.id, &id).unwrap().unwrap();
        assert_eq!(got.name, "talk.wav");
        assert_eq!(got.path, kept);
        assert_eq!(got.sample_rate, 16000);
        assert_eq!(got.channels, 1);
        assert_eq!(got.bits, 16);
        let other = create_session(&conn, None, None, None).unwrap();
        assert!(attachment_audio(&conn, &other.id, &id).unwrap().is_none());

        let cleanup = audio_cleanup_paths(&conn, &s.id).unwrap();
        assert_eq!(cleanup, vec![kept.clone()]);

        // 启动清理：没入库的暂存文件删掉，入库的留着
        let removed = sweep_audio_store(&conn, &dir).unwrap();
        assert_eq!(removed, 1);
        assert!(!orphan.exists());
        assert!(std::path::Path::new(&kept).is_file());

        // 清空消息 → 附件跟着没（外键级联）
        clear_messages(&conn, &s.id).unwrap();
        assert!(latest_attachment_message(&conn, &s.id).unwrap().is_none());
        assert!(attachment_audio(&conn, &s.id, &id).unwrap().is_none());
        let attached = replay_attachments(&conn, &s.id, None, 500).unwrap();
        assert!(attached.audios.is_empty());
    }

    /// 回放只取**用户自己加的**图片（`source='attachment'`）；工具截图/读图不回放。
    #[test]
    fn only_user_attachments_are_replayed_as_images() {
        let tmp = TempDb::new("attachment-replay");
        let media = TempMedia::new("attachment-replay");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let user = append_message(&conn, &s.id, "user", "看这张", None, None, None).unwrap();
        let user_model = media.file("a.model.png", b"user-image");
        let user_thumb = media.file("a.thumb.jpg", b"t");
        append_message_images(
            &conn,
            &user.id,
            &[NewMessageImage {
                source: "attachment",
                caption: "图片「a.png」（10×10）",
                mime: "image/png",
                width: 10,
                height: 10,
                bytes: 10,
                path: &user_model,
                model_mime: "image/png",
                model_path: &user_model,
                thumb_path: &user_thumb,
                external: false,
                output_title: None,
            }],
        )
        .unwrap();
        let assistant =
            append_message(&conn, &s.id, "assistant", "看到了", None, None, None).unwrap();
        let tool_model = media.file("shot.model.png", b"tool-image");
        let tool_thumb = media.file("shot.thumb.jpg", b"t2");
        append_message_images(
            &conn,
            &assistant.id,
            &[NewMessageImage {
                source: "screenshot",
                caption: "窗口「记事本」",
                mime: "image/png",
                width: 8,
                height: 8,
                bytes: 10,
                path: &tool_model,
                model_mime: "image/png",
                model_path: &tool_model,
                thumb_path: &tool_thumb,
                external: false,
                output_title: None,
            }],
        )
        .unwrap();

        let latest = latest_attachment_message(&conn, &s.id).unwrap();
        assert_eq!(latest.as_deref(), Some(user.id.as_str()));
        let attached = replay_attachments(&conn, &s.id, latest.as_deref(), 500).unwrap();
        let images = attached.images.get(&user.id).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, b"user-image");
        assert!(
            !attached.images.contains_key(&assistant.id),
            "工具截的图不该在回放列表里"
        );
    }

    /// 文本附件一律只回放摘录（最新那条也是）；图片仍然只有最新一条发本体。
    #[test]
    fn text_attachments_always_replay_as_excerpts_but_latest_images_are_sent() {
        let tmp = TempDb::new("attachment-latest");
        let media = TempMedia::new("attachment-latest");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();

        let old = append_message(&conn, &s.id, "user", "旧消息", None, None, None).unwrap();
        append_message_files(
            &conn,
            &old.id,
            &[NewMessageFile {
                name: "old.txt",
                mime: "text/plain; charset=utf-8",
                bytes: 800,
                truncated: false,
                content: &"旧".repeat(800),
            }],
        )
        .unwrap();
        let old_model = media.file("old.model.png", b"old-image");
        let old_thumb = media.file("old.thumb.jpg", b"t1");
        append_message_images(
            &conn,
            &old.id,
            &[NewMessageImage {
                source: "attachment",
                caption: "图片「old.png」（10×10）",
                mime: "image/png",
                width: 10,
                height: 10,
                bytes: 10,
                path: &old_model,
                model_mime: "image/png",
                model_path: &old_model,
                thumb_path: &old_thumb,
                external: false,
                output_title: None,
            }],
        )
        .unwrap();

        let new = append_message(&conn, &s.id, "user", "新消息", None, None, None).unwrap();
        append_message_files(
            &conn,
            &new.id,
            &[NewMessageFile {
                name: "new.txt",
                mime: "text/plain; charset=utf-8",
                bytes: 3,
                truncated: false,
                content: "全文",
            }],
        )
        .unwrap();
        let new_model = media.file("new.model.png", b"new-image");
        let new_thumb = media.file("new.thumb.jpg", b"t2");
        append_message_images(
            &conn,
            &new.id,
            &[NewMessageImage {
                source: "attachment",
                caption: "图片「new.png」（10×10）",
                mime: "image/png",
                width: 10,
                height: 10,
                bytes: 10,
                path: &new_model,
                model_mime: "image/png",
                model_path: &new_model,
                thumb_path: &new_thumb,
                external: false,
                output_title: None,
            }],
        )
        .unwrap();

        let latest = latest_attachment_message(&conn, &s.id).unwrap();
        assert_eq!(latest.as_deref(), Some(new.id.as_str()));
        let attached = replay_attachments(&conn, &s.id, latest.as_deref(), 500).unwrap();

        let new_text = &attached.text_excerpts.get(&new.id).unwrap()[0];
        assert_eq!(new_text.content, "全文", "最新附件也只带摘录");
        assert!(!new_text.clipped);
        let old_text = &attached.text_excerpts.get(&old.id).unwrap()[0];
        assert_eq!(old_text.content.chars().count(), 500);
        assert!(old_text.clipped);

        assert!(
            attached.images.get(&new.id).is_some_and(|v| !v.is_empty()),
            "最新那条的图片照发"
        );
        assert!(!attached.images.contains_key(&old.id), "旧图不读 BLOB");
        assert_eq!(
            attached.image_captions.get(&old.id).unwrap(),
            &vec!["图片「old.png」（10×10）".to_string()]
        );
        assert!(!attached.image_captions.contains_key(&new.id));
    }

    /// 列表新的在前；同一毫秒里靠 `rowid` 兜底，顺序仍是确定的。
    #[test]
    fn outputs_are_listed_newest_first() {
        let tmp = TempDb::new("output-order");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            upsert_output(
                &conn,
                &s.id,
                None,
                crate::domain::OutputKind::File,
                name,
                None,
                &format!(r"C:\out\{name}.md"),
                &format!(r"c:\out\{name}.md"),
            )
            .unwrap();
            // 保证 created_at 至少能分出先后（millisecond 粒度）
            std::thread::sleep(std::time::Duration::from_millis(2 + i as u64));
        }
        let titles: Vec<String> = list_outputs(&conn)
            .unwrap()
            .into_iter()
            .map(|r| r.output.title)
            .collect();
        assert_eq!(titles, vec!["c", "b", "a"]);
    }

    /// 移除记录只删那一行，别的记录和消息都不受影响。
    #[test]
    fn deleting_an_output_removes_only_that_row() {
        let tmp = TempDb::new("output-delete");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let msg = append_message(&conn, &s.id, "assistant", "x", None, None, None).unwrap();
        let keep = upsert_output(
            &conn,
            &s.id,
            Some(&msg.id),
            crate::domain::OutputKind::File,
            "留着",
            None,
            r"C:\out\keep.md",
            r"c:\out\keep.md",
        )
        .unwrap();
        let drop = upsert_output(
            &conn,
            &s.id,
            Some(&msg.id),
            crate::domain::OutputKind::File,
            "不要了",
            None,
            r"C:\out\drop.md",
            r"c:\out\drop.md",
        )
        .unwrap();

        delete_output(&conn, &drop.id).unwrap();
        assert!(get_output(&conn, &drop.id).unwrap().is_none());
        assert_eq!(get_output(&conn, &keep.id).unwrap().unwrap().title, "留着");
        assert_eq!(list_messages(&conn, &s.id).unwrap().len(), 1, "消息不该被带走");
    }

    /// 摘要按下会话唯一：写第二次是覆盖，不是插两行。
    /// 清空消息/删会话都要把它一起带走——水位线指向的消息已经没了。
    #[test]
    fn session_summary_round_trip_and_cleanup() {
        let tmp = TempDb::new("summary");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let m = append_message(&conn, &s.id, "user", "第一句", None, None, None).unwrap();

        assert!(get_session_summary(&conn, &s.id).unwrap().is_none());
        let first = SessionSummary {
            session_id: s.id.clone(),
            summary: "第一版".into(),
            upto_message_id: m.id.clone(),
            upto_created_at: m.created_at,
            covered_count: 1,
            deep_on: false,
            created_at: now_ms(),
            imported_at: None,
            upto_tool_round_seq: None,
        };
        upsert_session_summary(&conn, &first).unwrap();
        let got = get_session_summary(&conn, &s.id).unwrap().unwrap();
        assert_eq!(got.summary, "第一版");
        assert_eq!(got.covered_count, 1);
        assert!(!got.deep_on);

        let second = SessionSummary {
            summary: "第二版".into(),
            covered_count: 3,
            deep_on: true,
            ..first
        };
        upsert_session_summary(&conn, &second).unwrap();
        let got = get_session_summary(&conn, &s.id).unwrap().unwrap();
        assert_eq!(got.summary, "第二版");
        assert_eq!(got.covered_count, 3);
        assert!(got.deep_on);

        // 清空消息：摘要跟着没
        clear_messages(&conn, &s.id).unwrap();
        assert!(get_session_summary(&conn, &s.id).unwrap().is_none());

        // 再写一份，然后删会话：也不该留下孤儿摘要
        let m2 = append_message(&conn, &s.id, "user", "又来一句", None, None, None).unwrap();
        upsert_session_summary(
            &conn,
            &SessionSummary {
                session_id: s.id.clone(),
                summary: "第三版".into(),
                upto_message_id: m2.id,
                upto_created_at: m2.created_at,
                covered_count: 1,
                deep_on: false,
                created_at: now_ms(),
                imported_at: None,
                upto_tool_round_seq: None,
            },
        )
        .unwrap();
        delete_session(&conn, &s.id).unwrap();
        assert!(get_session_summary(&conn, &s.id).unwrap().is_none());
    }

    #[test]
    fn message_exists_is_scoped_to_the_session() {
        let tmp = TempDb::new("exists");
        let conn = open(tmp.path()).unwrap();
        let a = create_session(&conn, None, None, None).unwrap();
        let b = create_session(&conn, None, None, None).unwrap();
        let m = append_message(&conn, &a.id, "user", "x", None, None, None).unwrap();
        assert!(message_exists(&conn, &a.id, &m.id).unwrap());
        assert!(!message_exists(&conn, &b.id, &m.id).unwrap());
    }

    /// `web_providers` 加 `config_json` 时最容易漏的是老库：`CREATE TABLE IF NOT
    /// EXISTS` 会整个跳过已经存在的表。这里造一个旧形状的库，确认升级后老行
    /// 还在、新列真能写读。
    #[test]
    fn opening_an_old_db_adds_web_provider_config_json() {
        let tmp = TempDb::new("migrate-web-custom");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE web_providers (
                     id TEXT PRIMARY KEY,
                     base_url TEXT NOT NULL,
                     api_key_enc BLOB,
                     credential_endpoint_id TEXT,
                     updated_at INTEGER NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO web_providers (id, base_url, api_key_enc, credential_endpoint_id, updated_at)
                 VALUES ('tavily', 'https://api.tavily.com', NULL, NULL, 1)",
                [],
            )
            .unwrap();
        }

        let conn = open(tmp.path()).unwrap();
        let old = get_web_provider(&conn, "tavily").unwrap().unwrap();
        assert_eq!(old.base_url, "https://api.tavily.com");
        assert!(old.config_json.is_none());

        upsert_web_provider(
            &conn,
            "custom:search",
            "https://example.com/s",
            &[],
            None,
            Some(r#"{"method":"GET"}"#),
        )
        .unwrap();
        let custom = get_web_provider(&conn, "custom:search").unwrap().unwrap();
        assert_eq!(
            custom.config_json.as_deref(),
            Some(r#"{"method":"GET"}"#)
        );
    }

    /// 自动续聊的账本：只数**最近一条用户消息之后**的子 Agent 通知。
    ///
    /// 用户每说一句就清零，是「同一句话最多续 3 轮」这句话在数据上的定义。
    /// 数错了的后果是：要么一句话只能续 1 轮，要么两个互相派活的子 Agent
    /// 能把对话变成停不下来的循环。
    #[test]
    fn subagent_notices_are_counted_only_after_the_last_user_message() {
        let tmp = TempDb::new("subagent-count");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let add = |role: &str, text: &str| {
            append_message(&conn, &s.id, role, text, None, None, None).unwrap();
        };

        add("user", "第一句");
        assert_eq!(subagent_notices_since_last_user(&conn, &s.id).unwrap(), 0);
        add("subagent", "结果一");
        add("assistant", "接着处理完了");
        assert_eq!(subagent_notices_since_last_user(&conn, &s.id).unwrap(), 1);
        add("subagent", "结果二");
        assert_eq!(subagent_notices_since_last_user(&conn, &s.id).unwrap(), 2);

        // 用户再开口，账本清零
        add("user", "第二句");
        assert_eq!(subagent_notices_since_last_user(&conn, &s.id).unwrap(), 0);
    }

    /// 造一个会话 + 一条用户消息，返回消息 id。
    fn seed_turn(conn: &Connection, session_id: &str, updated_at: i64) -> String {
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, title, created_at, updated_at)
             VALUES (?1, 't', ?2, ?2)",
            params![session_id, updated_at],
        )
        .unwrap();
        let id = new_id();
        conn.execute(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES (?1, ?2, 'user', 'hi', ?3)",
            params![id, session_id, now_ms()],
        )
        .unwrap();
        id
    }

    fn replay_round(body: &str) -> Vec<crate::tool_replay::ReplayRound> {
        vec![crate::tool_replay::ReplayRound {
            calls: vec![crate::tool_replay::ReplayCall {
                id: "call_1".into(),
                ui_id: "call_1".into(),
                name: "kivai_read_file".into(),
                arguments: "{\"path\":\"a.rs\"}".into(),
                result: body.into(),
                source: crate::domain::ToolSource::Deep,
                outcome: Some(crate::domain::ToolOutcome::Ok),
                summary: "读了文件".into(),
                result_chars: body.chars().count(),
                archive_id: String::new(),
                wire: None,
            }],
        }]
    }

    fn append(conn: &Connection, session_id: &str, anchor: &str, incomplete: bool) {
        let mut rounds = replay_round("结果");
        append_tool_turn(conn, session_id, anchor, &mut rounds, incomplete, &[]).unwrap();
    }

    /// 未完成的工具链按发生顺序留着，直到某轮正常收尾把它们整条截断；
    /// 截断只影响本条会话。
    #[test]
    fn tool_turns_trail_until_a_completed_turn_cuts_them() {
        let tmp = TempDb::new("tool-turns");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        let u1 = seed_turn(&conn, "s1", now);
        let u2 = seed_turn(&conn, "s1", now);
        let v1 = seed_turn(&conn, "s2", now);

        append(&conn, "s1", &u1, true);
        append(&conn, "s1", &u2, true);
        let rows = trailing_incomplete_tool_turns(&conn, "s1").unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r.anchor_message_id.as_str())
                .collect::<Vec<_>>(),
            vec![u1.as_str(), u2.as_str()]
        );

        append(&conn, "s2", &v1, true);
        mark_tool_turns_complete(&conn, "s1").unwrap();
        assert!(trailing_incomplete_tool_turns(&conn, "s1").unwrap().is_empty());
        assert_eq!(
            trailing_incomplete_tool_turns(&conn, "s2").unwrap().len(),
            1,
            "别的会话的链不能被一起截断"
        );

        delete_tool_turns(&conn, "s2").unwrap();
        assert!(trailing_incomplete_tool_turns(&conn, "s2").unwrap().is_empty());
    }

    /// 未完成链只留最近 `TOOL_TURNS_KEEP` 段；更旧的按先后被淘汰。
    #[test]
    fn incomplete_tool_turns_keep_only_the_newest_rows() {
        let tmp = TempDb::new("tool-turns-prune");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        let total = TOOL_TURNS_KEEP + 3;
        let mut anchors = Vec::new();
        for _ in 0..total {
            let anchor = seed_turn(&conn, "s", now);
            anchors.push(anchor.clone());
            append(&conn, "s", &anchor, true);
        }
        let rows = trailing_incomplete_tool_turns(&conn, "s").unwrap();
        assert_eq!(rows.len(), TOOL_TURNS_KEEP);
        assert_eq!(rows[0].anchor_message_id, anchors[3]);
        assert_eq!(rows[rows.len() - 1].anchor_message_id, anchors[total - 1]);
    }

    /// 老库里的 `tool_call_index` 在启动时被删掉；新库也不再创建。
    #[test]
    fn legacy_tool_call_index_table_is_dropped_on_open() {
        let tmp = TempDb::new("tool-index-dropped");
        {
            let conn = open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE tool_call_index (
                    archive_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL
                );",
            )
            .unwrap();
        }
        let conn = open(tmp.path()).unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                  WHERE type = 'table' AND name = 'tool_call_index'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 0);
    }

    /// 落库只写 `tool_turns`，句柄照旧是 `ar_…`。
    #[test]
    fn append_writes_only_the_turn_row() {
        let tmp = TempDb::new("tool-turn-only");
        let conn = open(tmp.path()).unwrap();
        let u = seed_turn(&conn, "s", now_ms());
        append(&conn, "s", &u, false);

        let rows = tool_turns_for_session(&conn, "s").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].anchor_message_id, u);
        let rounds = crate::tool_replay::visible_rounds(&rows[0].payload, true);
        assert!(rounds[0].calls[0].archive_id.starts_with("ar_"));
    }

    /// 已完成的归档不受 8 段限制；同一个会话里两者共存。
    #[test]
    fn completed_archives_are_not_pruned_like_incomplete_rows() {
        let tmp = TempDb::new("tool-turns-archive");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        for _ in 0..(TOOL_TURNS_KEEP + 3) {
            let anchor = seed_turn(&conn, "s", now);
            append(&conn, "s", &anchor, false);
        }
        let rows = tool_turns_for_session(&conn, "s").unwrap();
        assert_eq!(rows.len(), TOOL_TURNS_KEEP + 3);
        assert!(rows.iter().all(|r| !r.incomplete));
    }

    /// 会话或锚点在落库前已经被删：什么都不写，不留孤儿。
    #[test]
    fn append_is_a_no_op_when_session_or_anchor_is_gone() {
        let tmp = TempDb::new("tool-turns-race");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();

        let mut rounds = replay_round("结果");
        append_tool_turn(&conn, "missing", "u1", &mut rounds, false, &[]).unwrap();
        assert!(tool_turns_for_session(&conn, "missing").unwrap().is_empty());

        let u = seed_turn(&conn, "s", now);
        let mut rounds = replay_round("结果");
        append_tool_turn(&conn, "s", "missing-message", &mut rounds, false, &[]).unwrap();
        assert!(tool_turns_for_session(&conn, "s").unwrap().is_empty());

        // 锚点存在，正常落。
        append(&conn, "s", &u, false);
        assert_eq!(tool_turns_for_session(&conn, "s").unwrap().len(), 1);
    }

    /// 新路径的行 id 与 `ar_…` 句柄在实时发送时就已定稿，落库必须原样沿用；
    /// 冻结的替换文本里写的也是这个最终句柄，不能再改。
    #[test]
    fn append_with_id_keeps_preallocated_row_id_and_handles() {
        let tmp = TempDb::new("tool-turns-preallocated");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        let u = seed_turn(&conn, "s", now);

        let mut rounds = replay_round("原文");
        rounds[0].calls[0].id = "call_row-1_0_0".into();
        rounds[0].calls[0].archive_id = "ar_row-1_0_0".into();
        let overrides = vec![crate::tool_replay::ReplayOverride {
            archive_id: "ar_row-1_0_0".into(),
            replacement: "预览\n\nkivai_tool_result(id=\"ar_row-1_0_0\")".into(),
        }];
        ensure_tool_turn(&conn, "s", &u, "row-1").unwrap();
        append_tool_round(&conn, "s", "row-1", &rounds[0], &[], &overrides, &[]).unwrap();
        finish_tool_turn(&conn, "s", "row-1", true).unwrap();

        let rows = tool_turns_for_session(&conn, "s").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "row-1");
        let archived = crate::tool_replay::visible_rounds(&rows[0].payload, true);
        assert_eq!(archived[0].calls[0].id, "call_row-1_0_0");
        assert_eq!(archived[0].calls[0].archive_id, "ar_row-1_0_0");
        let frozen = replay_overrides_for_session(&conn, "s").unwrap();
        let replacement = frozen.get("ar_row-1_0_0").expect("替换要冻结");
        assert_eq!(
            replacement,
            "预览\n\nkivai_tool_result(id=\"ar_row-1_0_0\")"
        );
    }

    /// 启动清理：孤儿会话、孤儿锚点、30 天没动静的会话。
    #[test]
    fn cleanup_removes_orphans_and_stale_sessions() {
        let tmp = TempDb::new("tool-turns-cleanup");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        let day = 24 * 60 * 60 * 1000;

        let live = seed_turn(&conn, "live", now);
        append(&conn, "live", &live, false);

        // 会话很久没动：归档清掉。
        let stale = seed_turn(&conn, "stale", now - 31 * day);
        append(&conn, "stale", &stale, false);

        // 锚点消息没了。
        let orphan_anchor = seed_turn(&conn, "live", now);
        append(&conn, "live", &orphan_anchor, false);
        conn.execute("DELETE FROM messages WHERE id = ?1", params![orphan_anchor])
            .unwrap();

        // 会话行没了。
        let orphan_session = seed_turn(&conn, "gone", now);
        append(&conn, "gone", &orphan_session, false);
        conn.execute("DELETE FROM sessions WHERE id = 'gone'", []).unwrap();

        let removed = cleanup_tool_archives(&conn).unwrap();
        assert_eq!(removed, 3);
        let rows = tool_turns_for_session(&conn, "live").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].anchor_message_id, live);
        assert!(tool_turns_for_session(&conn, "stale").unwrap().is_empty());
        assert!(tool_turns_for_session(&conn, "gone").unwrap().is_empty());
    }

    /// 每完成一轮追加一条 `tool_rounds`，读取时重新拼成一段 payload 并带上
    /// 真实轮序号；原始结果文件按句柄登记、可标淘汰，淘汰不动回放轮次。
    #[test]
    fn tool_rounds_store_seq_metadata_and_result_files() {
        let tmp = TempDb::new("tool-rounds");
        let conn = open(tmp.path()).unwrap();
        let anchor = seed_turn(&conn, "s-rounds", now_ms());
        assert!(ensure_tool_turn(&conn, "s-rounds", &anchor, "row-1").unwrap());

        let mut r0 = replay_round("第一轮结果");
        r0[0].calls[0].archive_id = "ar_row-1_0_0".into();
        let mut r1 = replay_round("第二轮结果");
        r1[0].calls[0].archive_id = "ar_row-1_1_0".into();
        let file = NewToolResultFile {
            archive_id: "ar_row-1_1_0".into(),
            rel_path: "tool-results/s-rounds/ar_row-1_1_0.txt".into(),
            raw_bytes: 12,
            original_bytes: 20,
            truncated: true,
        };
        assert!(append_tool_round(&conn, "s-rounds", "row-1", &r0[0], &[], &[], &[]).unwrap());
        assert!(append_tool_round(
            &conn,
            "s-rounds",
            "row-1",
            &r1[0],
            &[],
            &[],
            std::slice::from_ref(&file)
        )
        .unwrap());
        finish_tool_turn(&conn, "s-rounds", "row-1", true).unwrap();

        let rows = tool_turns_for_session(&conn, "s-rounds").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].incomplete);
        assert_eq!(rows[0].round_seqs, vec![0, 1]);
        let rounds = crate::tool_replay::visible_rounds(&rows[0].payload, true);
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0].calls[0].result, "第一轮结果");
        assert_eq!(rounds[1].calls[0].result, "第二轮结果");

        let saved = get_tool_result_file(&conn, "s-rounds", "ar_row-1_1_0")
            .unwrap()
            .unwrap();
        assert_eq!(saved.tool_turn_id, "row-1");
        assert_eq!(saved.rel_path, file.rel_path);
        assert_eq!(saved.original_bytes, 20);
        assert!(saved.truncated);
        assert!(saved.evicted_at.is_none());
        assert_eq!(active_tool_result_files(&conn).unwrap().len(), 1);
        mark_tool_result_files_evicted(&conn, &["ar_row-1_1_0".to_string()]).unwrap();
        assert!(get_tool_result_file(&conn, "s-rounds", "ar_row-1_1_0")
            .unwrap()
            .unwrap()
            .evicted_at
            .is_some());
        assert!(active_tool_result_files(&conn).unwrap().is_empty());
        let rows = tool_turns_for_session(&conn, "s-rounds").unwrap();
        assert_eq!(
            crate::tool_replay::visible_rounds(&rows[0].payload, true).len(),
            2,
            "原始文件被淘汰后轮次记录仍要能回放"
        );
    }

    /// 老版本整段打包在 `tool_turns.payload` 的行仍按轮下标补齐 `seq`。
    #[test]
    fn legacy_turn_payload_reads_with_implicit_round_seqs() {
        let tmp = TempDb::new("tool-legacy-payload");
        let conn = open(tmp.path()).unwrap();
        let anchor = seed_turn(&conn, "s-legacy", now_ms());
        let rounds = vec![
            replay_round("旧一")[0].clone(),
            replay_round("旧二")[0].clone(),
        ];
        conn.execute(
            "INSERT INTO tool_turns
                (id, session_id, anchor_message_id, incomplete, sources, payload, created_at)
             VALUES ('old', 's-legacy', ?1, 0, 1, ?2, ?3)",
            params![
                anchor,
                crate::tool_replay::encode(&rounds).unwrap(),
                now_ms()
            ],
        )
        .unwrap();
        let rows = tool_turns_for_session(&conn, "s-legacy").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].round_seqs, vec![0, 1]);
        let visible = crate::tool_replay::visible_rounds(&rows[0].payload, true);
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[1].calls[0].result, "旧二");
    }

    /// 配额只淘汰最旧的原始文件并置 `evicted_at`；先单会话 128MB，再全局 512MB。
    #[test]
    fn result_file_quota_evicts_oldest_and_keeps_replay_rows() {
        use crate::tools::archive::{TOOL_RESULT_GLOBAL_MAX_BYTES, TOOL_RESULT_SESSION_MAX_BYTES};
        let tmp = TempDb::new("tool-quota");
        let conn = open(tmp.path()).unwrap();
        let anchor = seed_turn(&conn, "s-quota", now_ms());
        let round = replay_round("仍可回放")[0].clone();
        ensure_tool_turn(&conn, "s-quota", &anchor, "t-quota").unwrap();
        append_tool_round(&conn, "s-quota", "t-quota", &round, &[], &[], &[]).unwrap();

        let two_thirds = TOOL_RESULT_SESSION_MAX_BYTES * 2 / 3;
        let add = |sid: &str, id: &str, bytes: i64| {
            insert_ui_tool_result_file(
                &conn,
                sid,
                &NewToolResultFile {
                    archive_id: id.into(),
                    rel_path: format!("tool-results/{sid}/{id}.txt"),
                    raw_bytes: bytes,
                    original_bytes: bytes,
                    truncated: false,
                },
            )
            .unwrap();
        };
        add("s-quota", "ui-old", two_thirds);
        add("s-quota", "ui-new", two_thirds);
        add("s-other", "other-1", TOOL_RESULT_SESSION_MAX_BYTES / 3);

        let evicted = enforce_tool_result_quota(&conn).unwrap();
        assert_eq!(evicted, vec!["tool-results/s-quota/ui-old.txt".to_string()]);
        assert!(get_tool_result_file(&conn, "s-quota", "ui-old")
            .unwrap()
            .unwrap()
            .evicted_at
            .is_some());
        assert!(get_tool_result_file(&conn, "s-quota", "ui-new")
            .unwrap()
            .unwrap()
            .evicted_at
            .is_none());
        assert!(get_tool_result_file(&conn, "s-other", "other-1")
            .unwrap()
            .unwrap()
            .evicted_at
            .is_none());
        let rows = tool_turns_for_session(&conn, "s-quota").unwrap();
        assert_eq!(
            crate::tool_replay::visible_rounds(&rows[0].payload, true)[0].calls[0].result,
            "仍可回放"
        );

        // 再塞满 4 个会话（每个都刚好没超单会话上限），全局超了按最旧淘汰。
        for i in 0..4 {
            let sid = format!("s-g{i}");
            add(
                &sid,
                &format!("g{i}-file"),
                TOOL_RESULT_SESSION_MAX_BYTES,
            );
        }
        let evicted = enforce_tool_result_quota(&conn).unwrap();
        assert!(
            evicted.contains(&"tool-results/s-quota/ui-new.txt".to_string()),
            "{evicted:?}"
        );
        let active_total: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(raw_bytes), 0) FROM tool_result_files
                  WHERE evicted_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            active_total <= TOOL_RESULT_GLOBAL_MAX_BYTES,
            "全局配额必须收住：{active_total}"
        );
    }

    /// 摘要游标校验：负数、水位线消息不存在、游标超出工具链轮次都拒绝；
    /// 合法的（包括刚好等于已有轮次数）接受。
    #[test]
    fn summary_cursor_is_validated_before_write() {
        let tmp = TempDb::new("summary-cursor");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let u = append_message(&conn, &s.id, "user", "开始", None, None, None).unwrap();
        let summary = |upto: &str, seq: Option<i64>| SessionSummary {
            session_id: s.id.clone(),
            summary: "摘要".into(),
            upto_message_id: upto.into(),
            upto_created_at: 0,
            covered_count: 1,
            deep_on: false,
            created_at: 0,
            imported_at: None,
            upto_tool_round_seq: seq,
        };

        assert!(upsert_session_summary(&conn, &summary(&u.id, Some(-1))).is_err());
        assert!(upsert_session_summary(&conn, &summary("missing", Some(0))).is_err());
        // 还没有工具链头时游标不能落。
        assert!(upsert_session_summary(&conn, &summary(&u.id, Some(0))).is_err());

        ensure_tool_turn(&conn, &s.id, &u.id, "turn").unwrap();
        assert!(upsert_session_summary(&conn, &summary(&u.id, Some(0))).is_ok());
        let round = replay_round("结果")[0].clone();
        append_tool_round(&conn, &s.id, "turn", &round, &[], &[], &[]).unwrap();
        assert!(upsert_session_summary(&conn, &summary(&u.id, Some(2))).is_err());
        assert!(upsert_session_summary(&conn, &summary(&u.id, Some(1))).is_ok());
        let stored = get_session_summary(&conn, &s.id).unwrap().unwrap();
        assert_eq!(stored.upto_tool_round_seq, Some(1));
        // 不带游标的普通持久摘要仍可覆盖。
        assert!(upsert_session_summary(&conn, &summary(&u.id, None)).is_ok());
    }

    /// 无 tool round 游标的摘要水位线不能落在用户消息上、却把同一轮的助手
    /// 回复留在活动历史里（整轮必须一起压掉）。
    #[test]
    fn summary_rejects_a_user_watermark_with_a_surviving_assistant_reply() {
        let tmp = TempDb::new("summary-turn-boundary");
        let conn = open(tmp.path()).unwrap();
        let s = create_session(&conn, None, None, None).unwrap();
        let u1 = append_message(&conn, &s.id, "user", "旧问题", None, None, None).unwrap();
        let a1 = append_message(&conn, &s.id, "assistant", "旧回复", None, None, None).unwrap();
        let u2 = append_message(&conn, &s.id, "user", "新问题", None, None, None).unwrap();
        let a2 = append_message(&conn, &s.id, "assistant", "新回复", None, None, None).unwrap();
        let summary = |upto: &str, seq: Option<i64>| SessionSummary {
            session_id: s.id.clone(),
            summary: "摘要".into(),
            upto_message_id: upto.into(),
            upto_created_at: 0,
            covered_count: 1,
            deep_on: false,
            created_at: 0,
            imported_at: None,
            upto_tool_round_seq: seq,
        };

        // 用户水位线 + 同一轮助手还在：拒绝。
        assert!(upsert_session_summary(&conn, &summary(&u1.id, None)).is_err());
        assert!(upsert_session_summary(&conn, &summary(&u2.id, None)).is_err());
        // 助手水位线（整轮结束）是合法的。
        assert!(upsert_session_summary(&conn, &summary(&a1.id, None)).is_ok());
        assert!(upsert_session_summary(&conn, &summary(&a2.id, None)).is_ok());
        // 带工具游标的水位线可以落在用户消息上（轮内压缩中途切点）。
        ensure_tool_turn(&conn, &s.id, &u2.id, "turn2").unwrap();
        assert!(upsert_session_summary(&conn, &summary(&u2.id, Some(0))).is_ok());
        // 最后一轮的助手回复还在时，再把水位线拉回它的用户消息仍被拒。
        assert!(upsert_session_summary(&conn, &summary(&u2.id, None)).is_err());
    }

    /// 清空消息 / 删会话（含子 Agent）/ 删项目 / 清空占位会话：数据库删干净，
    /// 并且把要清理的原始文件路径和会话目录一起交回调用方。
    #[test]
    fn delete_and_clear_paths_return_files_and_session_dirs() {
        let tmp = TempDb::new("tool-delete");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        conn.execute(
            "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
             VALUES ('p1', '项目一', 'C:/p1', NULL, ?1, ?1)",
            params![now],
        )
        .unwrap();
        let attach_turn = |sid: &str, anchor: &str, row: &str, file_id: &str| {
            ensure_tool_turn(&conn, sid, anchor, row).unwrap();
            let mut round = replay_round("正文")[0].clone();
            round.calls[0].archive_id = file_id.into();
            append_tool_round(
                &conn,
                sid,
                row,
                &round,
                &[],
                &[],
                &[NewToolResultFile {
                    archive_id: file_id.into(),
                    rel_path: format!("tool-results/{sid}/{file_id}.txt"),
                    raw_bytes: 4,
                    original_bytes: 4,
                    truncated: false,
                }],
            )
            .unwrap();
        };
        let add_ui = |sid: &str, id: &str| {
            insert_ui_tool_result_file(
                &conn,
                sid,
                &NewToolResultFile {
                    archive_id: id.into(),
                    rel_path: format!("tool-results/{sid}/{id}.txt"),
                    raw_bytes: 4,
                    original_bytes: 4,
                    truncated: false,
                },
            )
            .unwrap();
        };
        let s = create_session(&conn, Some("p1"), None, None).unwrap();
        let u = append_message(&conn, &s.id, "user", "问", None, None, None).unwrap();
        attach_turn(&s.id, &u.id, "t-s", "s-turn-file");
        add_ui(&s.id, "s-ui-file");
        let child = create_subagent_session(&conn, "p1", &s.id, "子", None, None).unwrap();
        let cu = append_message(&conn, &child.id, "user", "子任务", None, None, None).unwrap();
        attach_turn(&child.id, &cu.id, "t-c", "child-turn-file");

        let cleared = clear_messages_with_cleanup(&conn, &s.id).unwrap();
        let mut files = cleared.files.clone();
        files.sort();
        assert_eq!(
            files,
            vec![
                format!("tool-results/{}/s-turn-file.txt", s.id),
                format!("tool-results/{}/s-ui-file.txt", s.id),
            ]
        );
        assert_eq!(cleared.session_dirs, vec![s.id.clone()]);
        assert!(tool_turns_for_session(&conn, &s.id).unwrap().is_empty());
        assert!(get_tool_result_file(&conn, &s.id, "s-ui-file")
            .unwrap()
            .is_none());
        assert_eq!(
            tool_turns_for_session(&conn, &child.id).unwrap().len(),
            1,
            "兄弟/子会话不受清空消息影响"
        );

        let u2 = append_message(&conn, &s.id, "user", "再问", None, None, None).unwrap();
        attach_turn(&s.id, &u2.id, "t-s2", "s-after-clear");
        let deleted = delete_session_with_cleanup(&conn, &s.id).unwrap();
        let mut dirs = deleted.session_dirs.clone();
        dirs.sort();
        let mut want_dirs = vec![s.id.clone(), child.id.clone()];
        want_dirs.sort();
        assert_eq!(dirs, want_dirs, "父会话和子 Agent 会话目录都要交回");
        assert_eq!(deleted.files.len(), 2, "{:?}", deleted.files);
        assert!(get_session(&conn, &s.id).unwrap().is_none());
        assert!(get_session(&conn, &child.id).unwrap().is_none());
        assert!(tool_turns_for_session(&conn, &child.id).unwrap().is_empty());

        let s3 = create_session(&conn, Some("p1"), None, None).unwrap();
        let u3 = append_message(&conn, &s3.id, "user", "项目会话", None, None, None).unwrap();
        attach_turn(&s3.id, &u3.id, "t-s3", "s3-turn-file");
        add_ui(&s3.id, "s3-ui-file");
        let blank = create_session(&conn, Some("p1"), None, None).unwrap();
        add_ui(&blank.id, "blank-file");
        let project_cleanup = delete_project_data_with_cleanup(&conn, "p1").unwrap();
        let mut pdirs = project_cleanup.session_dirs.clone();
        pdirs.sort();
        let mut want_pdirs = vec![s3.id.clone(), blank.id.clone()];
        want_pdirs.sort();
        assert_eq!(pdirs, want_pdirs);
        assert_eq!(project_cleanup.files.len(), 3, "{:?}", project_cleanup.files);
        assert!(get_session(&conn, &s3.id).unwrap().is_none());
        assert!(get_session(&conn, &blank.id).unwrap().is_none());
        assert!(get_tool_result_file(&conn, &s3.id, "s3-ui-file")
            .unwrap()
            .is_none());

        conn.execute(
            "INSERT INTO projects (id, name, path, archived_at, created_at, updated_at)
             VALUES ('p2', '项目二', 'C:/p2', NULL, ?1, ?1)",
            params![now],
        )
        .unwrap();
        let leftover = create_session(&conn, Some("p2"), None, None).unwrap();
        add_ui(&leftover.id, "leftover-file");
        let (ids, cleanup) = discard_blank_sessions_with_cleanup(&conn).unwrap();
        assert_eq!(ids, vec![leftover.id.clone()]);
        assert_eq!(
            cleanup.files,
            vec![format!("tool-results/{}/leftover-file.txt", leftover.id)]
        );
        assert_eq!(cleanup.session_dirs, vec![leftover.id.clone()]);
        assert!(get_session(&conn, &leftover.id).unwrap().is_none());
    }

    /// 启动清理：过期会话整条归档（含界面专用行）、孤儿会话行、过期原始文件。
    #[test]
    fn cleanup_full_handles_stale_sessions_orphans_and_expired_files() {
        let tmp = TempDb::new("tool-cleanup-full");
        let conn = open(tmp.path()).unwrap();
        let now = now_ms();
        let day = 24 * 60 * 60 * 1000;

        let live_anchor = seed_turn(&conn, "live", now);
        ensure_tool_turn(&conn, "live", &live_anchor, "live-turn").unwrap();
        let mut round = replay_round("活着的结果")[0].clone();
        round.calls[0].archive_id = "live-file".into();
        append_tool_round(
            &conn,
            "live",
            "live-turn",
            &round,
            &[],
            &[],
            &[NewToolResultFile {
                archive_id: "live-file".into(),
                rel_path: "tool-results/live/live-file.txt".into(),
                raw_bytes: 10,
                original_bytes: 10,
                truncated: false,
            }],
        )
        .unwrap();
        // 还在活跃会话里、但创建时间超过保留期的原始文件：只淘汰原始文件。
        conn.execute(
            "INSERT INTO tool_result_files
                (archive_id, session_id, tool_turn_id, rel_path, raw_bytes,
                 original_bytes, truncated, created_at, evicted_at)
             VALUES ('live-expired', 'live', '', 'tool-results/live/expired.txt',
                     9, 9, 0, ?1, NULL)",
            params![now - 31 * day],
        )
        .unwrap();

        let stale_anchor = seed_turn(&conn, "stale", now - 31 * day);
        append_tool_turn(&conn, "stale", &stale_anchor, &mut replay_round("旧"), true, &[])
            .unwrap();
        insert_ui_tool_result_file(
            &conn,
            "stale",
            &NewToolResultFile {
                archive_id: "stale-ui".into(),
                rel_path: "tool-results/stale/stale-ui.txt".into(),
                raw_bytes: 4,
                original_bytes: 4,
                truncated: false,
            },
        )
        .unwrap();

        insert_ui_tool_result_file(
            &conn,
            "ghost",
            &NewToolResultFile {
                archive_id: "ghost-file".into(),
                rel_path: "tool-results/ghost/ghost-file.txt".into(),
                raw_bytes: 4,
                original_bytes: 4,
                truncated: false,
            },
        )
        .unwrap();

        let out = cleanup_tool_archives_full(&conn).unwrap();
        assert_eq!(out.removed_turns, 1, "只有过期会话里那 1 段");
        assert_eq!(
            out.remove_files,
            vec![
                "tool-results/ghost/ghost-file.txt".to_string(),
                "tool-results/live/expired.txt".to_string(),
                "tool-results/stale/stale-ui.txt".to_string(),
            ]
        );
        assert!(tool_turns_for_session(&conn, "stale").unwrap().is_empty());
        assert!(get_tool_result_file(&conn, "ghost", "ghost-file")
            .unwrap()
            .is_none());
        assert!(get_tool_result_file(&conn, "stale", "stale-ui")
            .unwrap()
            .is_none());
        assert!(get_tool_result_file(&conn, "live", "live-expired")
            .unwrap()
            .unwrap()
            .evicted_at
            .is_some());
        assert!(get_tool_result_file(&conn, "live", "live-file")
            .unwrap()
            .unwrap()
            .evicted_at
            .is_none());
        let active = active_tool_result_files(&conn).unwrap();
        assert_eq!(
            active,
            vec![(
                "live-file".to_string(),
                "tool-results/live/live-file.txt".to_string()
            )]
        );
        let rows = tool_turns_for_session(&conn, "live").unwrap();
        assert_eq!(
            crate::tool_replay::visible_rounds(&rows[0].payload, true)[0].calls[0].result,
            "活着的结果"
        );
    }
}
