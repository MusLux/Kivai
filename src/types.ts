/** 与 Rust 侧 `domain.rs` 一一对应。改一边记得改另一边。 */

export type Protocol = "ollama" | "openai" | "anthropic" | "openai-responses";
/**
 * 服务商类型。
 *
 * `third_party` = 我们内置维护的第三方服务商（目前只有 DeepSeek），协议固定；
 * `custom` = 用户自己填地址和协议的「自定义模型 API」。
 * `local` / `cloud` / `builtin` 是迁移前的老值：`local`/`cloud` 按自定义服务商
 * 使用且界面不画类型徽章；`builtin` 只用于内置 embedding。
 */
export type EndpointKind = "local" | "cloud" | "builtin" | "custom" | "third_party";
/**
 * `notice` = 一轮失败/没产出时落库的系统通知。
 *
 * 只用于界面和落库：模型回放会滤掉它，记忆抽取也跳过（见 Rust `turn::NOTICE_ROLE`）。
 */
export type Role = "system" | "user" | "assistant" | "subagent" | "notice";

/** 接入点的协议覆盖：自动 = 用探测结果；否则强制按指定协议调用。 */
export type ProtocolOverride = "auto" | "openai" | "anthropic";

/**
 * 会话的推理等级。和 Rust 侧 `ThinkingLevel` 一一对应。
 *
 * 档位是 Kivai 的统一词汇：`auto` 不干涉模型默认，`off` 明确关闭，
 * 其余表示明确的推理量。各协议怎么发由适配器翻译；表达不了就不发。
 */
export type ThinkingLevel = "auto" | "off" | "minimal" | "low" | "medium" | "high";

/** Anthropic Messages 专属设置。 */
export interface AnthropicSettings {
  /** 每次主对话请求的 `max_tokens`；null = 适配器默认 8192。 */
  maxTokens: number | null;
}

/**
 * 接入点的协议专属设置。**没有模型字段**：模型属于会话
 * （`sessions.endpointId/model`），新会话沿用上一次会话的选择。
 */
export interface EndpointSettings {
  protocolOverride: ProtocolOverride;
  anthropic: AnthropicSettings;
}

/** 服务商目录里的一个模型。和 `models.yml` 的字段一一对应。 */
export interface ProviderModel {
  /** 发给服务商的模型 id。 */
  id: string;
  /** 界面显示名；空 = 按 id 显示。 */
  name: string;
  /** 0 = 没填，运行时回退通用兜底值 64000。 */
  contextWindow: number;
  /** 0 = 没填，请求里不写输出上限；Anthropic 回退旧的 maxTokens。 */
  maxTokens: number;
}

/** 内置第三方服务商的参考定义（`providers` 表）。 */
export interface ProviderCatalogEntry {
  id: string;
  name: string;
  protocol: Protocol;
  baseUrl: string;
  models: ProviderModel[];
}

export interface Endpoint {
  id: string;
  kind: EndpointKind;
  label: string;
  baseUrl: string;
  protocol: Protocol;
  /** 只告诉界面「配过没有」。明文密钥永远不离开 Rust 侧。 */
  hasApiKey: boolean;
  /**
   * 迁移前老接入点填的上下文窗口。新界面不再写、运行时也不再读它：
   * 窗口只看 `models` 里对应模型的值，没填按 [`DEFAULT_CONTEXT_LENGTH`] 估算。
   * 字段留着只为兼容老库和现有 IPC 形状。
   */
  contextLength: number;
  settings: EndpointSettings;
  /** 这个服务商的模型目录（`models.yml` 同步来的镜像）。 */
  models: ProviderModel[];
  /**
   * 这个接入点能不能真正翻译「推理等级」。
   *
   * Ollama / Anthropic / Responses 协议天然支持；OpenAI 兼容只有随包目录
   * （`providers.json`）为这家声明了思考开关时才是 true（如 Agnes）。
   * false 时界面整块不显示档位控件。
   */
  thinkingSupported: boolean;
}

/** 与 Rust 侧 `context_budget::DEFAULT_CONTEXT_WINDOW` 保持一致。 */
export const DEFAULT_CONTEXT_LENGTH = 64_000;

/**
 * 模型大致是干什么的。后端按 id 猜（`/v1/models` 不报模态），所以 `unknown`
 * 是常态——对话/提炼选择器把 `unknown` 当文本模型用。
 */
export type ModelKind = "text" | "image" | "video" | "audio" | "speech" | "unknown";

export interface ModelInfo {
  id: string;
  size: number | null;
  family: string | null;
  kind: ModelKind;
  /**
   * 模型目录里的显示名。只有走 `useDirectory` 的选择器会填；实时 `/v1/models`
   * 没有显示名这个概念，保持缺省。空串/缺省时界面退回显示 `id`。
   */
  label?: string | null;
}

export interface ProbeResult {
  protocol: Protocol;
  protocolLabel: string;
  models: ModelInfo[];
  suggestedLabel: string;
}

/**
 * 这一轮**最近一次请求**的上下文构成（按字数估）。
 *
 * 后端在发请求前按真正发出去的那一份量：system、tools 数组、工具调用与结果、
 * 摘要。四项相加和服务商实测的 `contextTokens` 不保证相等——差额在界面上
 * 单列为「估算误差」，不摊回任何一类。
 */
export interface ContextBreakdown {
  /** 系统提示词（已扣掉压缩摘要和子 Agent 名单）。 */
  systemTokens: number;
  /** 工具声明 + 子 Agent 名单。 */
  toolsTokens: number;
  /** 请求里所有工具调用与结果：历史回放、本轮刚执行的都算。 */
  replayTokens: number;
  /**
   * 上面 `replayTokens` 里属于**工具参数**（assistant `tool_calls`）的部分；
   * 剩下的都是工具结果。老消息没有这个字段（缺省），界面按整块显示。
   */
  replayArgsTokens?: number | null;
  /** 压缩摘要那一段（含说明文字）。 */
  summaryTokens: number;
}

export interface GenStats {
  outputTokens: number | null;
  /** 这一轮所有请求的输入 token 之和（成本总账），会随工具轮次累加。 */
  promptTokens: number | null;
  /**
   * 这一轮最近一次请求的输入 token（含本轮已追加的工具结果），**不相加**。
   *
   * 上下文用量圆环看的是它。老会话里没有这个字段（只存了累加值）：没调过工具的
   * 一轮可以退回用 `promptTokens`（单次请求的完整输入），调过工具的一轮则退回
   * 按字数估算，不拿累加值冒充上下文占用。
   */
  contextTokens?: number | null;
  /**
   * 这一轮最近一次请求的上下文构成。老消息没有这个字段，界面退回旧的残差画法。
   */
  contextBreakdown?: ContextBreakdown | null;
  /**
   * 这一轮第一次请求的首 token 时间（毫秒）。老消息没有这个字段。
   * 会话统计里的「首 token 平均 (TTFT)」只对非空值求平均。
   */
  firstTokenMs?: number | null;
  durationMs: number;
  tokensPerSec: number | null;
  /** 命中缓存的输入 token（Anthropic 单列；OpenAI 兼容从 details 里取）。 */
  cacheReadTokens?: number | null;
  /** 写入缓存的输入 token（目前只有 Anthropic 报）。 */
  cacheWriteTokens?: number | null;
  /**
   * 单次超过 1024 token 的缓存漏命中之和（断点噪声不计）。
   *
   * `0` 表示这条回复比较过、没有漏命中；`null`/缺字段表示没参与比较
   * （首个请求、压缩后的第一条，或老消息）。
   */
  cacheMissedTokens?: number | null;
  /** 上述漏命中的次数（与 `cacheMissedTokens` 同进同出）。 */
  cacheMissCount?: number | null;
  /**
   * 可复用前缀 `min(上一请求输入, 本请求输入)`（Kivai 自算，非服务商口径）。
   *
   * 与漏命中共用同一条比较链：`0` 表示比较过，`null`/缺字段表示没参与比较。
   * 会话面板用 `ΣcacheHitTokens ÷ ΣcacheBaseTokens` 显示「可复用前缀命中率」。
   */
  cacheBaseTokens?: number | null;
  /** 可比前缀里命中缓存的 token：`min(缓存读取, cacheBaseTokens)`。 */
  cacheHitTokens?: number | null;
  /**
   * 这次请求的缓存漏命中是**回放改写**引起的（前缀和上一轮分叉），属预期。
   *
   * 只在真正计了一次漏命中时才有，缺字段/`false` 表示没有改写。
   */
  cacheMissExpected?: boolean;
  /** 推理 token（OpenAI 兼容的 completion_tokens_details / Anthropic 不含）。 */
  reasoningTokens?: number | null;
}

export interface Session {
  id: string;
  title: string;
  /**
   * 挂在哪个项目下。null = 未分组会话，用设置里的全局工作目录。
   *
   * 只存项目 id，目录每次现查项目的 `path`——项目改了目录，会话跟着走。
   */
  projectId: string | null;
  endpointId: string | null;
  model: string | null;
  /**
   * 这条会话的思考档位。属于会话而不是接入点：模型按会话选，同一个接入点下
   * 不同会话可以要不同的思考行为。
   */
  thinkingLevel: ThinkingLevel;
  /** 用户置顶：列表里浮到最上面（项目内同样）。只影响排序。 */
  pinned: boolean;
  createdAt: number;
  updatedAt: number;
}

/**
 * 一个项目。对应 Rust 侧 `deep::project::Project`。
 *
 * 项目属于深度AI：总开关关着的时候，项目列表、目录、归档记录都不读。
 */
export interface Project {
  id: string;
  name: string;
  /** 规范化后的绝对路径。挂在项目下的会话，工作目录就是它。 */
  path: string;
  /** 非空 = 已归档。项目栏按视图选项决定显不显示这类项目。 */
  archivedAt: number | null;
  createdAt: number;
  /**
   * 目录现在打不打得到。**每次读列表时现算**：目录被删/改名/拔盘都会立刻反映出来。
   * 失效时门禁给 `Broken`，不会回落到全局工作目录。
   */
  pathOk: boolean;
  /** 项目下有几条会话（项目栏和归档确认框显示用）。 */
  sessionCount: number;
}

/**
 * 独立的子 Agent 定义。对应 Rust 侧 `domain::Subagent`。
 *
 * 只是配置，不是运行中的进程，也不归属单个项目：`projectIds` 决定它应用到
 * 哪些项目（空 = 保留定义，但任何项目都用不了）。主对话通过 `spawn_subagent`
 * 把它拉起来，运行中改这里只影响下一次。
 */
export interface Subagent {
  id: string;
  /** 应用到哪些项目；空数组 = 不可用。 */
  projectIds: string[];
  name: string;
  /** 长期职责，原样进入子代理的 system prompt。 */
  purpose: string;
  /** 两者要么都有、要么都为 null（null = 继承调用方）。 */
  endpointId: string | null;
  model: string | null;
  /** 允许使用的工具名。运行时还会再与当前轮可用工具取交集。 */
  tools: string[];
  /** 权限天花板：read_only / default / full。运行时取 min(当前轮, 这里)。 */
  modeCeiling: PermissionMode;
  backgroundOk: boolean;
  /** 子代理读不读 KIVAI.md / AGENTS.md；深度记忆永远不注入。 */
  readProjectDocs: boolean;
  enabled: boolean;
  /** 随包内置：只影响界面能否修改/删除，不参与运行时权限或工具判断。 */
  builtIn: boolean;
  createdAt: number;
  updatedAt: number;
}

/**
 * 一条正在后台跑的子 Agent。对应 Rust 侧 `state::BackgroundRunInfo`。
 *
 * 这是运行期状态，不落库：进程退出就没了。`id` 是这次运行的 id（不是子会话
 * 的 id——排队时子会话还没建出来）。
 */
export interface SubagentRun {
  id: string;
  parentSessionId: string;
  definitionId: string;
  name: string;
  /** 这次派活对应计划里的哪一步（模型传了 `step_id` 时才有）。 */
  planStepId: string | null;
  /** 开始时间（毫秒）。 */
  startedAt: number;
}

/** 计划步骤的状态。`blocked` = 停下来等用户回答，不是失败。 */
export type PlanStepStatus =
  | "pending"
  | "in_progress"
  | "blocked"
  | "done"
  | "skipped";

/** 模型要打断用户时问的那一件事。`checked` 是问之前已经查过什么。 */
export interface PlanBlockedQuestion {
  question: string;
  options: string[];
  checked: string[];
}

export interface PlanStep {
  id: string;
  title: string;
  /** 可判定的完成标准。模型不能在没有达到它时标 done。 */
  doneWhen: string;
  status: PlanStepStatus;
  note: string | null;
  /** 对应 requirements 的下标，用来检查每条需求都有步骤覆盖。 */
  covers: number[];
  blocked: PlanBlockedQuestion | null;
}

/**
 * 一条会话的完整执行计划。对应 Rust 侧 `plan::PlanView`。
 *
 * 步骤只读：模型通过对话写回，用户唯一的写入口是「结束计划」。进度字段由
 * 后端算好，和注入给模型的「第 2/5 步」是同一份判据。
 */
export interface PlanView {
  sessionId: string;
  /** 保存那一刻的工作区快照，例如 `dir:E:\项目`。可能为 null。 */
  workspaceId: string | null;
  goal: string;
  requirements: string[];
  steps: PlanStep[];
  decisions: string[];
  assumptions: string[];
  version: number;
  createdAt: number;
  updatedAt: number;
  totalSteps: number;
  doneSteps: number;
  skippedSteps: number;
  /** 已落定 = done + skipped。 */
  finishedSteps: number;
  /** 0 起的下标；null = 全部落定。 */
  currentStepIndex: number | null;
  currentStepId: string | null;
  currentStepTitle: string | null;
  needsInput: boolean;
  finished: boolean;
  /** 用户或模型主动结束了这份计划；未完成步骤已记为 skipped。 */
  ended: boolean;
}

/** 状态条/左栏用的轻量摘要。对应 Rust 侧 `plan::PlanSummary`。 */
export interface PlanSummary {
  sessionId: string;
  goal: string;
  totalSteps: number;
  doneSteps: number;
  skippedSteps: number;
  finishedSteps: number;
  currentStepIndex: number | null;
  currentStepTitle: string | null;
  needsInput: boolean;
  /** 有一步是 `in_progress`。看板用它区分「进行中」和「未开始」。 */
  inProgress: boolean;
  finished: boolean;
  ended: boolean;
  updatedAt: number;
  version: number;
  /**
   * 用户把这一版从任务看板清掉了。计划正文还在（浮层照常显示）；
   * 模型下次写回计划时版本 +1，这个标记自动失效。
   */
  boardHidden: boolean;
}

/**
 * 派给本机其他 Agent 应用的一条外部任务。对应 Rust 侧 `relay::db::Task`
 * （camelCase 序列化，和 MCP 返回的形状一致）。
 *
 * 中转插件关着时后端一条都不返回——「关着的插件不该还能被读到它派过什么」。
 */
export interface RelayTask {
  id: string;
  title: string;
  instructions: string;
  payload: unknown | null;
  /** 指定只能由哪个对端领；null = 任何连上来的 Agent 都能领。 */
  peer: string | null;
  /** queued / working / input_required / completed / failed / canceled */
  status: string;
  priority: number;
  etaAt: number | null;
  createdAt: number;
  updatedAt: number;
  claimedBy: string | null;
  attempts: number;
  maxAttempts: number;
  progress: string | null;
  question: string | null;
  result: string | null;
  error: string | null;
  /** 哪条会话派的；点了要跳回去。 */
  parentSessionId: string | null;
  completedAt: number | null;
  version: number;
  /** 交回几个产物。看板只显示个数，路径在结果通知里。 */
  artifactCount: number;
  /** 对端最近一次来问活的时间；从没来过是 null。 */
  workerLastSeenAt: number | null;
}

/** 中转当前状态。对应 Rust 侧 `relay::RelayInfo`，只有本机界面看。 */
export interface RelayInfo {
  enabled: boolean;
  running: boolean;
  port: number;
  agentUrl: string;
  orchestratorUrl: string;
  healthUrl: string;
  dbPath: string;
  /** 中转运行配置（端口 + 两个令牌）的路径；只给界面显示，不含内容。 */
  configPath: string;
  /** WorkBuddy 用的连接器文件夹（plugin.json + mcp.json + SKILL.md）。 */
  adapterDir: string;
  /** 通用连接器文件夹：任何支持 MCP HTTP 的客户端都能用（mcp.json + README + SKILL.md）。 */
  genericAdapterDir: string;
  /** 两份连接器里的 mcp.json 是否已经生成。 */
  workbuddyConnectorReady: boolean;
  genericConnectorReady: boolean;
  /** 非空表示中转在降级运行（库已备份重建、临时库或临时令牌），原样显示给用户。 */
  degraded: string | null;
}

/** 新建 / 修改子 Agent 时提交的那一份。`projectIds` 是全量替换。 */
export interface SubagentDraft {
  name: string;
  purpose: string;
  projectIds: string[];
  endpointId: string | null;
  model: string | null;
  tools: string[];
  modeCeiling: PermissionMode;
  backgroundOk: boolean;
  readProjectDocs: boolean;
  enabled: boolean;
}

export interface SubagentToolChoice {
  name: string;
  label: string;
  /** true = 子代理不能分配（递归、宿主状态、用户桌面）。 */
  blocked: boolean;
}

export interface SubagentToolGroup {
  id: string;
  label: string;
  tools: SubagentToolChoice[];
}

/** 工具分配界面的整份目录。 */
export interface SubagentToolCatalog {
  groups: SubagentToolGroup[];
  /** 新建时的默认勾选（只读 + 联网 + 技能）。 */
  defaultTools: string[];
}

// ── 技能（项目 + 全局）──────────────────────────────────────

/** 技能来源。项目里两档，`.agents` 压 `.kivai`；`global` 是应用数据目录。 */
export type SkillOrigin = "agents" | "kivai" | "global";
export type SkillScope = "project" | "global";

/**
 * 左栏里的一条。身份是 `origin + dirName`，不是显示名——显示名可以重名，
 * 目录名不能。`shadowed` = 被项目同名技能盖住的全局技能；`ambiguous` = 同层
 * 同名不同内容，模型读不了，得用户自己处理。
 */
export interface SkillSummary {
  dirName: string;
  name: string;
  description: string;
  scope: SkillScope;
  origin: SkillOrigin;
  /** `SKILL.md` 的绝对路径，界面上只用于提示。 */
  path: string;
  ambiguous: boolean;
  shadowed: boolean;
  /** 同名的完全副本：模型只看优先级最高的那条，界面上照常列出。 */
  duplicate: boolean;
  /** 用户固定：技能维护不会把它标成过期或归档。 */
  pinned: boolean;
  /** 用户锁定：模型不能写它。 */
  locked: boolean;
  /**
   * 归不归 Kivai 维护。项目自带的 `.agents` 技能默认 `false`（只读），
   * 用户逐条允许托管之后才是 `true`；`.kivai` 和全局始终是 `true`。
   */
  managed: boolean;
  /**
   * 用户启用 / 停用。停用的技能还在目录里，但不进提示词索引，模型也读不到；
   * 只有托管技能能改它（未托管的 `.agents` 技能永远是 `true`）。
   */
  enabled: boolean;
}

/**
 * 管理侧栏里的技能列表项：技能本身 + 它属于哪个项目。
 * 全局技能的两个字段都是 `null`。
 */
export interface SkillListItem extends SkillSummary {
  projectId: string | null;
  projectName: string | null;
}

/** `references/` / `templates/` / `assets/` 下的一个文件。 */
export interface SkillSupportFile {
  dir: string;
  /** 相对技能目录的路径，例如 `references/api.md`。 */
  path: string;
}

/** 技能正文 + 元数据。编辑器的数据源。 */
export interface SkillDetail {
  dirName: string;
  name: string;
  description: string;
  /** frontmatter 之后的正文。 */
  body: string;
  scope: SkillScope;
  origin: SkillOrigin;
  support: SkillSupportFile[];
  ambiguous: boolean;
  shadowed: boolean;
  /** 用户固定：技能维护不会把它标成过期或归档。 */
  pinned: boolean;
  /** 用户锁定：模型不能写它。 */
  locked: boolean;
  /** 归不归 Kivai 维护；项目自带的 `.agents` 技能默认只读。 */
  managed: boolean;
  /** 用户启用 / 停用；停用的技能模型读不到。 */
  enabled: boolean;
}

/**
 * 技能/草稿编辑器提交的一份改动。名字就是目录名（身份），作用域换位置在保存时
 * 才落盘：项目技能只能选全局，全局技能可以选任意在建项目。
 */
export interface SkillSaveFields {
  name: string;
  description: string;
  body: string;
  scope: SkillScope;
  /** `scope === "project"` 时的目标项目 id；全局为 `null`。 */
  projectId: string | null;
}

// ── 技能导入（文件夹 / zip）────────────────────────────────

/** 确认页里的一条技能。目录名是导入后的身份。 */
export interface SkillImportItem {
  dirName: string;
  /** frontmatter 里的显示名；没写就是目录名。 */
  name: string;
  description: string;
  /** 选中的作用域里已经有同目录名的技能。 */
  conflict: boolean;
}

/** 看一眼来源的结果：能导入的条目 + 被忽略的条数。 */
export interface SkillImportInspection {
  items: SkillImportItem[];
  /** 没有合法 `SKILL.md`、名字不合法或被上限截掉的条数。 */
  ignored: number;
}

/** 逐条的选择：这条同名冲突要不要覆盖。 */
export interface SkillImportPick {
  dirName: string;
  overwrite: boolean;
}

export interface SkillImportFailure {
  dirName: string;
  error: string;
}

/** 导入结果。跳过的同名条目和真正失败的条目分开。 */
export interface SkillImportReport {
  imported: number;
  skipped: string[];
  failed: SkillImportFailure[];
}

/** 一份技能历史版本（保存前留下的旧 `SKILL.md`）。 */
export interface SkillHistoryEntry {
  /** 文件名，读和恢复都拿它定位。 */
  file: string;
  /** 已经格式化好的人读时间。 */
  savedAt: string;
  size: number;
}

/** 待审核的技能草稿（模型写进 `.drafts/` 的那一份）。 */
export interface SkillDraftSummary {
  dirName: string;
  name: string;
  description: string;
  scope: SkillScope;
  origin: SkillOrigin;
  /** RFC3339。 */
  createdAt: string;
  /** 谁写的，例如 subagent 名字。 */
  source: string;
  /** 采纳会覆盖已有技能（旧版进归档）。 */
  targetExists: boolean;
}

export interface SkillDraftDetail extends SkillDraftSummary {
  body: string;
  support: SkillSupportFile[];
}

/** 管理侧栏里的待审核草稿列表项：草稿本身 + 它属于哪个项目。 */
export interface SkillDraftListItem extends SkillDraftSummary {
  projectId: string | null;
  projectName: string | null;
}

// ── 技能自动化（左栏「自动化」里的两块面板）──────────────────

/** 「自动沉淀」：一轮结束后要不要、多频繁地跑后台技能评审。 */
export interface SkillReviewSettings {
  /** 总开关。默认开：它只写待审核草稿。 */
  enabled: boolean;
  /** 一轮成功调用 ≥ 这个数才评审（有失败后修正常见时门槛降 2）。 */
  minCalls: number;
  /** 同一个会话在进程里最多评审几次。 */
  maxPerSession: number;
  /** 两次评审之间的冷却（分钟），0 = 不冷却。 */
  cooldownMinutes: number;
  /** 评审单独使用的接入点 id；null = 跟随当前会话。 */
  endpointId: string | null;
  /** 上面那个接入点用的模型名；和 endpointId 都非空才生效。 */
  model: string | null;
}

/** 提示词「可用技能」索引的参数。 */
export interface SkillIndexSettings {
  /** 最多列多少条技能（10–500）。只影响提示词里的清单，不影响 list/search。 */
  maxEntries: number;
}

/** 「测试评审模型」的结果。 */
export interface SkillReviewProbe {
  ok: boolean;
  detail: string;
  model: string;
}

/** 最近一次**实际调用模型**的后台评审结果。 */
export interface SkillReviewStatus {
  /** Unix 秒；null = 还没评审过。 */
  lastAt: number | null;
  /** 写成什么：草稿 / 没有建议 / 失败；null = 还没评审过。 */
  outcome: "draft" | "none" | "failed" | null;
  /** 草稿名，或者一句说明（为什么没写、为什么失败）。 */
  detail: string | null;
}

/** 「技能维护」：过期标记和自动归档的参数。 */
export interface SkillCuratorSettings {
  /** 总开关。默认关。 */
  enabled: boolean;
  /** 多久自动检查一次（小时）。 */
  intervalHours: number;
  /** 多久没用算过期（天）。 */
  staleDays: number;
  /** 过期之后再多久才允许自动归档（天）。 */
  archiveDays: number;
  /** 自动归档开关。默认关（只标过期）。 */
  autoArchive: boolean;
}

/** 当前会话范围里的技能维护状态。 */
export interface SkillCuratorStatus {
  /** Unix 秒；null = 还没跑过。 */
  lastRunAt: number | null;
  /** 下次自动检查的时间；总开关关着时是 null。 */
  nextDueAt: number | null;
  /** 被标成过期的技能数。 */
  stale: number;
  /** 归档记录数。 */
  archived: number;
}

/** `.archive/` 里的一条记录。 */
export interface ArchivedSkill {
  origin: SkillOrigin;
  /** 归档目录名，恢复时用它定位。 */
  archiveName: string;
  /** 恢复后会用的原目录名。 */
  dirName: string;
  name: string;
  description: string;
  /** 本地时间字符串。 */
  archivedAt: string;
  path: string;
}

/** 左栏「归档技能」分区的一条：归档记录 + 它属于哪个项目（全局是 `null`）。 */
export interface ArchivedSkillListItem extends ArchivedSkill {
  projectId: string | null;
  projectName: string | null;
}

/** 归档技能的只读预览。 */
export interface ArchivedSkillDetail {
  dirName: string;
  name: string;
  description: string;
  body: string;
  /** 归档时间（本地时间字符串）。 */
  archivedAt: string;
}

/** `get_skill_automation` 的返回：两块设置 + 状态 + 归档列表。 */
export interface SkillAutomation {
  review: SkillReviewSettings;
  reviewStatus: SkillReviewStatus;
  curator: SkillCuratorSettings;
  index: SkillIndexSettings;
  status: SkillCuratorStatus;
  archived: ArchivedSkill[];
}

/** 手动跑一次技能维护的结果（后端 `CuratorReport`）。 */
export interface CuratorReport {
  ranAt: number;
  staleMarked: number;
  archived: number;
  /** 处理失败的条数；失败不会中止整轮检查。 */
  failed: number;
}

/** 一次工具调用走完的结局，对应 Rust 侧 `ToolOutcome`。 */
export type ToolOutcome = "ok" | "failed" | "denied";

/**
 * 这次调用属于哪一层。对应 Rust 侧 `ToolSource`。
 *
 * - `"deep"`：深度AI 的工具（读文件、跑命令、MCP、自定义…），需要深度AI 开着；
 * - `"web"`：联网（搜索/读网页）。它是**基础功能**，深度AI 关着的时候也会出现
 *   （基础对话的预检索）。界面上据此决定「深度AI 关着时哪些轨迹还要显示」。
 * - `"media"`：图像 / 视频 / 配音生成。不碰工作目录，基础对话和深度AI 都会出现。
 */
export type ToolSource = "deep" | "web" | "media";

/** 媒体工具产出的本地文件（视频 / 配音 / 图片）。对应 Rust 侧 `MediaArtifact`。 */
export interface ToolArtifact {
  kind: "video" | "speech" | "image";
  /** 绝对路径。界面点「打开」时后端会再校验一次，不能只信这个字符串。 */
  path: string;
  /** 按钮上的短标签，比如「视频（5 秒）」。 */
  label: string;
  /**
   * 模型显式标了「这是给用户看的成品」。新轨迹里为 `true` 的产物会登记进
   * 产出系统、在消息结果区按产出记录渲染；`false` 是明确的中间素材，不显示。
   * 老轨迹没有这个字段（`undefined`），结果区沿用旧渲染。
   */
  deliver?: boolean;
}

/** 一次工具调用的轨迹。对应 Rust 侧 `ToolTrace`。 */
export interface ToolTrace {
  id: string;
  name: string;
  /** 原样的参数文本，可能是非法 JSON——那正是要留痕的情况。 */
  arguments: string;
  outcome: ToolOutcome;
  /** 结果或错误的摘要，不是全文。 */
  summary: string;
  /**
   * 工具**真正执行**用了多久（毫秒）。不含等用户点确认的时间；没执行的调用是 0。
   * 会话统计里的「工具调用用时」就是把这些数加起来。
   */
  durationMs: number;
  source: ToolSource;
  /** 这次调用产出的本地文件（视频 / 配音 / 图片）。老库数据里没有这个字段。 */
  artifact?: ToolArtifact;
  /**
   * 这次调用登记到产出列表的文件/目录路径（`kivai_output` 成功时）。
   * 工具行据此放「定位文件位置」图标；老库数据里没有这个字段。
   */
  outputPath?: string;
  /**
   * 写工具这次改了什么的 unified diff（`--- a/… / +++ b/… / @@ …`）。
   * **只给人看**，不进模型请求；老库数据里没有这个字段。
   */
  diff?: string;
}

/**
 * 一张已经落库的图片的元数据（图片本身在 Rust 侧按 id 取）。
 *
 * 只出现在助手消息上：这一轮深度AI 用 `kivai_screenshot` / `kivai_read_image`
 * 取回来的图，挂在这条回答上给用户回看「它到底看了什么」。
 */
export interface ImageMeta {
  id: string;
  /**
   * `"screenshot"` / `"file"` / `"attachment"`（用户自己加的图）/
   * `"generated"`（图像模型生成、只给用户看的图）。
   */
  source: "screenshot" | "file" | "attachment" | "generated" | string;
  /** 「窗口「记事本」（pid 1234，1280×720）」这种一行说明。 */
  caption: string;
  mime: string;
  width: number;
  height: number;
  /** 编码后的字节数。 */
  bytes: number;
  createdAt: number;
  /**
   * **只在前端的乐观消息上存在**：用户刚发出去、库里还没回读时，用这张 data URL
   * 先顶上。从库里读回来的消息没有这个字段，图片按 id 现取（见 `MessageImages`）。
   */
  preview?: string;
  /**
   * 同上，但点开大图时用：附件返回的完整图（进模型的那份，长边已按上限缩过）。
   * 库里回读后不必再传，点开会按 id 取**原图**。
   */
  previewFull?: string;
}

/** 用户随消息添加的文本附件（元数据；正文只给模型，界面不展示）。 */
export interface FileMeta {
  id: string;
  /** 用户添加时的文件名。 */
  name: string;
  mime: string;
  /** 原文的字节数（截断前）。 */
  bytes: number;
  /** 原文太长，只带了前面一部分。 */
  truncated: boolean;
  createdAt: number;
}

/** 用户随消息添加的音频附件（元数据；WAV 文件在数据目录里）。 */
export interface AudioMeta {
  id: string;
  /** 用户添加时的文件名（`meeting.wav`）。 */
  name: string;
  mime: string;
  bytes: number;
  /** 音频时长（毫秒）。 */
  durationMs: number;
  createdAt: number;
}

/** 刚加进输入框的附件（`attach_path` / `attach_bytes` 的返回）。 */
export interface AttachmentInfo {
  kind: "image" | "text" | "audio";
  name: string;
  mime: string;
  size: number;
  width?: number;
  height?: number;
  /** 图片：缩略图 data URL，输入框里预览用。 */
  thumb?: string;
  /** 图片：完整图 base64（不带前缀），发消息时原样带回后端。 */
  data?: string;
  /** 文本：原文（可能已截断）。 */
  text?: string;
  /** 音频：暂存文件的引用（handle），发消息时原样带回后端。 */
  handle?: string;
  /** 音频：时长（毫秒），给界面显示。 */
  durationMs?: number;
  truncated: boolean;
}

/**
 * 发消息时带回去的附件。
 *
 * 形状是 `AttachmentInfo` 的子集——界面不用重新组装，减掉只给预览用的缩略图就行。
 * 后端会**重新校验**一遍（上限只认后端那一处）。
 */
export interface AttachmentArg {
  kind: "image" | "text" | "audio";
  name: string;
  size: number;
  data?: string;
  text?: string;
  /** 音频：添加时拿到的暂存引用，原样带回后端。 */
  handle?: string;
  /**
   * 加进来时是否已经截断过（文档抽取超预算/文本超 20 万字）。后端会把它
   * 和库里那条附件的 mark 一起用：工具读全文时要能说「库里也只有这么多」。
   */
  truncated?: boolean;
  /**
   * 下面这几个**只给界面用**（发出去之前乐观显示这一条消息里的图和文件），
   * 后端反序列化时不认识它们、会直接忽略，校验和落库都不看这些。
   */
  mime?: string;
  thumb?: string;
  width?: number;
  height?: number;
  durationMs?: number;
}

/**
 * 一条助手消息内部的有序内容块。对应 Rust 侧 `domain::MessageSegment`。
 *
 * 工具块只存 id，参数和结局仍在 `tools` 里。老消息没有 `segments`，界面退回
 * 「思考 → 工具 → 正文」的旧布局。
 */
export type MessageSegment =
  | { kind: "text"; text: string }
  | { kind: "thinking"; text: string }
  | { kind: "tool"; id: string };

/**
 * 模型这一轮为什么停下来。对应 Rust 侧 `domain::FinishReason`。
 *
 * `length` = 撞到输出上限被截断；`toolCall` = 停在工具调用上；`unknown` =
 * 服务商没给或给的词不认识（不猜）。
 */
export type FinishReason =
  | "unknown"
  | "stop"
  | "length"
  | "toolCall"
  | "contentFilter"
  | "other";

/**
 * 一轮助手回复的终态和总耗时。对应 Rust 侧 `domain::TurnMeta`。
 * 老消息没有这个字段，界面按正常完成处理。
 */
export interface TurnMeta {
  status: "done" | "stopped" | "failed";
  /** 从这一轮开始到收尾的总耗时（毫秒），不是工具耗时之和。 */
  elapsedMs?: number | null;
  /** 失败时的原始错误原文；只给人看，不进模型回放。 */
  error?: string | null;
  /**
   * 这一轮实际发起的模型请求数（含首轮和后续工具轮、收尾核对/自动验证）。
   * 老消息没有这个字段；过程汇总行据此显示「N 轮」，没有就不显示。
   */
  rounds?: number | null;
}

/**
 * 系统转交通知（`role = "subagent"`）的结构化展示摘要。
 *
 * Rust 侧 `domain::NoticeMeta`：`messages.content` 仍是给模型回放的正文，
 * 这里只给界面画事件行。老消息没有这个字段，前端从正文兜底解析。
 */
export interface NoticeMeta {
  /** `subagent` / `relay_result` / `relay_question` */
  kind: string;
  /** 子 Agent 名字或外部任务标题。 */
  title: string;
  /** `done` / `failed` / `cancelled` / `question` */
  status: string;
  task: string | null;
  usage: string | null;
  reportPath: string | null;
  preview: string | null;
  body: string | null;
  error: string | null;
}

export interface Message {
  id: string;
  sessionId: string;
  role: Role;
  content: string;
  /** 生成这条回复的模型名（只有助手消息有；老消息没有这个字段）。 */
  model?: string | null;
  /**
   * 生成这条回复的接入点名称（只有助手消息有；老消息没有这个字段）。
   *
   * 和 `model` 一样是**按消息存的快照**：用户中途换过接入点时，会话上的选择
   * 已经指向新的那个，不能拿它反查。界面上写成「接入点名 · 模型名」。
   */
  endpointLabel?: string | null;
  /**
   * 生成这条回复的模型显示名（只有助手消息有；老消息没有这个字段）。
   *
   * 和 `model` 一样按消息存快照：模型目录里的显示名可以改，历史回答不能跟着
   * 变。目录里没填显示名时快照的就是模型 ID；读不到时界面退回 `model`。
   */
  modelLabel?: string | null;
  /** 这一轮的推理过程，没有就是 null。只给人看，不会回放给模型。 */
  thinking: string | null;
  stats: GenStats | null;
  /** 这一轮工具取回来的图片（助手）或用户自己加的图（用户），没有就是空数组。 */
  images: ImageMeta[];
  /** 用户随这条消息添加的文本附件。只有用户消息会有。 */
  files: FileMeta[];
  /** 用户随这条消息添加的音频附件（WAV）。只有用户消息会有。 */
  audios: AudioMeta[];
  /**
   * 这一轮的工具调用轨迹，没有就是 null。
   *
   * 基础对话里也可能是**非空**的：联网预检索会留下 `source: "web"` 的轨迹
   * （深度AI 关着时也有）。`source: "deep"` 的只会在深度AI 那一轮出现。
   */
  tools: ToolTrace[] | null;
  /**
   * 这一条助手消息内部的有序内容块。界面按它把思考和工具排成一条时间线；
   * 老消息没有这个字段（`null`/缺省）时退回「思考在前、工具在后」的旧顺序。
   */
  segments?: MessageSegment[] | null;
  /** 这一轮的过程终态和总耗时。老消息没有，界面按正常完成处理。 */
  turnMeta?: TurnMeta | null;
  /** 系统转交通知的结构化摘要（只给界面展示；老消息没有）。 */
  notice?: NoticeMeta | null;
  createdAt: number;
}

/**
 * 界面上的记忆**只有日常那一层**（`list_memories` 只回这层）。
 *
 * 长期记忆（Rust 侧的 `Tier::Deep`）和做梦这套机制是**隐藏机制**：只给开关，
 * 内容不给用户看，界面上也没有删改入口（用户 2026-10-16 定的）。所以这里没有
 * `tier` 字段——不是漏了，是界面上不该有「这条是哪层」这个概念。
 */
export interface Memory {
  id: string;
  content: string;
  sourceSessionId: string | null;
  /**
   * 抽取这条记忆时最近的一条用户消息（见 Rust 侧
   * `domain::Memory::source_message_id`）。老记忆在升级时按时间反推补上；
   * 推不出来的（消息被清空等）为 null，跳转只打开会话。
   */
  sourceMessageId: string | null;
  /**
   * 来源会话还在不在。面板据此把跳转按钮画成失效态。
   *
   * 这两个标记由 `list_memories` 在 SQL 里算好（和产出列表的 `messageExists`
   * 同一个理由）：会话**归档**不算删，但 `list_sessions` 会把它滤掉，
   * 前端自己拿侧边栏列表判断会误报「已删除」。
   */
  sourceSessionExists: boolean;
  /** 那条来源消息还在不在（会话被 `/clear` 之后就没了）。 */
  sourceMessageExists: boolean;
  createdAt: number;
  updatedAt: number;
  /** 被重复抽到过几次。 */
  hits: number;
  /** 来自几个不同会话。 */
  sourceSessions: number;
  /**
   * 这条被用户纠正过：对话里当场纠正，或在记忆面板里手动改过。
   *
   * 要显示出来（一个「已更正」小标记）：它解释了「我没改过它，内容怎么变了」，
   * 而且这类记忆在提示词里是**压过长期层**的（见 `memory::build_system_prompt`）。
   * 面板手动改的还会带一个待同步标记，下次做梦时把新说法写进深度 chunk。
   */
  corrected: boolean;
  /**
   * 这条是从**工具看过的东西**里来的（提到了深度AI 真碰过的路径或文件名）。
   *
   * 它只是**来源标记**：本机工具是基础功能，关掉深度AI 不影响这类日常记忆
   * 参与对话（2026-10-28 起）。界面上标出来是为了让用户知道这条是从文件/工具
   * 看来的。对应 Rust 侧 `Memory::from_tools`。
   */
  fromTools: boolean;
}

/** 这件产出是文件还是目录。对应 Rust 侧 `domain::OutputKind`。 */
export type OutputKind = "file" | "dir";

/**
 * 「产出」列表里的一件。对应 Rust 侧 `deep::commands::OutputView`。
 *
 * 它不是某条会话的附属：**所有会话共用一张列表**（用户 2026-10-19 定的）。
 * `sessionId` / `messageId` 只用来「回到对话」——会话删了、`/clear` 了，记录照样在。
 */
export interface OutputItem {
  id: string;
  sessionId: string;
  /** 来源会话的名字。会话被删之后是 null。 */
  sessionTitle: string | null;
  /** 登记这条产出的助手消息；消息结果区按它把产出挂回对应的那一轮。 */
  messageId: string | null;
  /** 那条助手消息还在不在（`/clear` 之后就不在了）。不在就藏掉「回到对话」。 */
  messageExists: boolean;
  kind: OutputKind;
  /** 列表上显示的名字。每一件都有，登记时必填。 */
  title: string;
  /** 一句简单介绍，可选。 */
  summary: string | null;
  /** 绝对路径。文件或目录。 */
  path: string;
  createdAt: number;
  /**
   * 磁盘上现在找不到了（被挪走、删掉，或者盘符不在了）。
   *
   * **每次读列表时现算**，不落库：用户昨天挪走的文件，今天打开列表就该显示
   * 「不在了」，而不是永远停在登记那天的样子。
   */
  missing: boolean;
}

// ─────────────────────────── 扩展 ───────────────────────────

/** 扩展包只有两类：带工具界面的工具，和只有声明式动作的插件。 */
export type ExtensionKind = "tool" | "plugin";
/** 工具界面的载体：独立窗口（默认），或主窗口内嵌。作者在清单里选，互斥。 */
export type ExtensionUiHost = "window" | "embedded";
/** 作用域由包所在的位置推导，扩展清单不能自己报。 */
export type ExtensionScope = "global" | "workspace" | "project";
/**
 * 动作类型。插件和工具共用：
 *
 * - `file_read` / `file_write` / `http`：扩展自己执行；
 * - `native`：转发给一个原生工具（路径边界、白名单、确认框按那个工具）；
 * - `run`：以 argv 方式运行一个程序（capture 取回输出 / detach 新控制台）。
 */
export type ExtensionActionKind =
  | "file_read"
  | "file_write"
  | "http"
  | "native"
  | "run";
/** 这个动作给谁用：模型、扩展界面，或两边。 */
export type ExtensionExpose = "both" | "model" | "ui";

/** 工具界面的尺寸/标题（来自 `ui`）。插件没有这一块。 */
export interface ExtensionUiInfo {
  /** `window` 独立窗口；`embedded` 主窗口内嵌。尺寸字段只对 window 有意义。 */
  host: ExtensionUiHost;
  title: string;
  entry: string;
  width: number;
  height: number;
  minWidth: number;
  minHeight: number;
}

/** 管理器里展示的一个动作。 */
export interface ExtensionActionInfo {
  id: string;
  title: string;
  description: string;
  expose: ExtensionExpose;
  requiresWindow: boolean;
  needsConfirmation: boolean;
  kind: ExtensionActionKind;
  /**
   * 第 3 层：这个动作现在给不给模型。能进模型的动作默认 `true`；关掉只从
   * 模型工具表移除，工具界面的 `kivai.action` 不受影响。`expose: "ui"` 的
   * 动作恒为 `false`，也没有这个开关。
   */
  modelEnabled: boolean;
}

/**
 * 管理器里的一个模块。`builtIn` 的属于「开元工具/开元插件」分类，只读；
 * 其余属于「自建工具/自建插件」分类，可删除（连同成员一起移除）。
 *
 * `isDefault` 的「未分类」模块不在面板里画成模块：它的成员直接显示在二级
 * 层级（「自建工具/自建插件」下面），是「不属于任何模块的工具」的归宿。
 */
export interface ExtensionModuleInfo {
  id: string;
  kind: ExtensionKind;
  name: string;
  builtIn: boolean;
  isDefault: boolean;
  /**
   * 固定模块（目前只有「MCP（自建）」）：不能改名/删除，里面的 MCP 插件卡片
   * 也不能拖出去。只影响界面归属，不参与任何运行时权限判断。
   */
  locked: boolean;
  /**
   * 模块里卡片的显示顺序（扩展 id 数组）。列表接口按发现顺序 + 用户保存过
   * 的拖拽顺序算好；其它接口返回的模块对象里是空数组。
   */
  members: string[];
}

/** 本地 MCP 插件要启动什么。管理器在装包/首次启用时摆给用户看。 */
export interface ExtensionMcpInfo {
  command: string;
  args: string[];
  /** 清单声明的环境变量名。值可能含密钥，不往界面送。 */
  envNames: string[];
  /** 清单里这份命令的哈希；首次启用确认记的就是它。 */
  commandHash: string;
  /** 当前命令 + 当前目录已经确认过。内置包恒为 true。 */
  approved: boolean;
}

/** `inspect_extension_package` 的结果：只解析、不登记。 */
export interface ExtensionPackageInspection {
  extensionId: string;
  name: string;
  version: string;
  description: string;
  kind: ExtensionKind;
  mcp: {
    command: string;
    args: string[];
    envNames: string[];
  } | null;
}

/** 二级层级上的一个条目：模块，或直接挂在分类下的工具/插件。 */
export interface Level2EntryRef {
  entryKind: "module" | "extension";
  id: string;
}

/** 一套（工具/插件）的二级层级顺序，只针对「自建工具/自建插件」分类。 */
export interface Level2OrderInfo {
  kind: ExtensionKind;
  entries: Level2EntryRef[];
}

// ───────────────────── 确认策略（自动放行） ─────────────────────

/**
 * 自动放行的范围。一个范围对应工具层里**同一档**确认，和具体工具名解耦：
 * 换一个模型、换一个工具，只要还是「改文件」，就归 `kivai.write`。
 *
 * 策略只能决定「问不问」，不能决定「能不能」：路径边界、程序黑名单、输出上限、
 * 扩展能力授权、门禁本身都不在可放行之列（后端在放行之前就把这些判完了）。
 */
export type AutoScopeId =
  | "kivai.write"
  | "kivai.command"
  | "kivai.shell"
  | "kivai.ui"
  | "mcp.call"
  | "ext.write"
  | "ext.http"
  | "ext.run";

/** 当下生效的一条范围，以及替它背书的是哪个插件。 */
export interface ActiveScopeInfo {
  scope: AutoScopeId;
  label: string;
  extensionId: string;
}

/**
 * 管理器详情里的策略状态。`requested` 是清单要的，`approved` 是用户勾过、
 * 且清单没被改过的，`active` 还要再加「插件开着 + 没全局暂停」两个条件。
 */
export interface PolicySummary {
  requested: AutoScopeId[];
  approved: AutoScopeId[];
  active: AutoScopeId[];
  paused: boolean;
  /** 插件开着，但还没有有效授权（或者清单一改，旧授权就作废了）。 */
  needsApproval: boolean;
  /** 有旧授权，但清单哈希对不上——要用户重新看一遍。 */
  manifestChanged: boolean;
}

/** 授权框里的一行。`defaultOn` 只有终端那一档是 `false`。 */
export interface PolicyScopeInfo {
  id: AutoScopeId;
  label: string;
  detail: string;
  risk: string;
  defaultOn: boolean;
  approved: boolean;
  active: boolean;
}

/** `extensionPolicyStatus` / `extensionPolicyApprove` 的返回。 */
export interface PolicyDetail {
  extensionId: string;
  name: string;
  builtIn: boolean;
  enabled: boolean;
  paused: boolean;
  needsApproval: boolean;
  manifestChanged: boolean;
  /** 现有授权的有效期；没有有效授权时为 `null`。授权框据此回显。 */
  validity: "always" | "session" | null;
  scopes: PolicyScopeInfo[];
}

/** 状态栏徽标要的那一份：哪些范围生效、有没有暂停。 */
export interface PolicyState {
  paused: boolean;
  active: ActiveScopeInfo[];
}

/** 一条「这次没问你」的审计记录。 */
export interface PolicyAuditEntry {
  at: number;
  extensionId: string;
  scope: AutoScopeId;
  tool: string;
  summary: string;
  sessionId: string | null;
}

// ───────────────────── 扩展能力（第 2 层） ─────────────────────

/** 授权框/管理器详情里的一项能力。 */
export interface CapabilityInfo {
  id: string;
  title: string;
  description: string;
  /** 清单里显式写了。 */
  declared: boolean;
  /** 哪些动作推断了这项能力（动作标题）。 */
  inferredBy: string[];
  granted: boolean;
  /**
   * `false` 的是旧的 `mcp.*` / `policy.*`：它们各自已有授权机制，这里只展示，
   * 不在能力对话框里勾选。
   */
  needsGrant: boolean;
}

/** `extensionCapabilityStatus` / `approve` 的返回。 */
export interface CapabilityDetail {
  extensionId: string;
  name: string;
  builtIn: boolean;
  enabled: boolean;
  /** 一次都没授权过（或清单改过）：打开/启用前要弹对话框。 */
  needsApproval: boolean;
  /** 有旧授权、但清单哈希对不上——旧授权已作废。 */
  manifestChanged: boolean;
  validity: "always" | "session" | null;
  requested: CapabilityInfo[];
  granted: string[];
}

/**
 * 扩展工具应用在 Kivai 主窗口上的外观。对应 Rust 侧 `appearance::AppearanceState`。
 *
 * 没装/没授权/没应用时 `active=false`，主窗口一个 CSS 变量都不改——
 * 外观和功能与没有这项能力时完全一样。
 */
export interface AppearanceState {
  active: boolean;
  sourceId: string | null;
  sourceName: string | null;
  /** data URL；`null` = 只改了字体/透明度。 */
  background: string | null;
  /** `cover` / `contain` / `center` / `repeat`。 */
  fit: string;
  /** 背景图不透明度（0.3–1）。 */
  opacity: number;
  /** 遮罩浓度（0–0.9），用来压暗/提亮背景保证文字可读。 */
  scrim: number;
  /** 画布/面板底色的不透明度（0.55–0.98）。 */
  surfaceAlpha: number;
  fontFamily: string | null;
}

/** 管理器列表里的一条扩展。对应 Rust 侧 `host::ExtensionInfo`。 */
export interface ExtensionInfo {
  id: string;
  kind: ExtensionKind;
  name: string;
  version: string;
  description: string;
  /** 所属模块的 id（多对多）；名字和内置标记在 `ExtensionList.modules` 里。 */
  moduleIds: string[];
  /** 清单里声明的图标路径；空字符串/`null` 表示没有图标文件。 */
  icon: string | null;
  /** 管理器直接可用的图标 data URL；读不到时为 `null`，界面回退默认图标。 */
  iconDataUrl: string | null;
  scope: ExtensionScope;
  /** 随程序内置的包。只读，管理器里不给删除入口。 */
  builtIn: boolean;
  /**
   * 清单声明的公开能力，例如 `mcp.manage`（工具窗口获得 MCP 管理桥）。
   * `mcp.connect` 已废弃：本地 MCP 现在由插件清单里的 `mcp` 块声明，所有插件的
   * 可用性只看它们自己的开关。内置包和用户包同一张表。
   */
  capabilities: string[];
  /** 实际请求的能力：清单声明 ∪ 动作推断。授权框按它展示。 */
  requestedCapabilities: string[];
  /** 能力授权状态；待授权时打开/启用会先弹能力对话框。 */
  capability: CapabilityDetail;
  /** 从管理器关联进来的外部包（只记路径，不复制文件）。 */
  linked: boolean;
  /** 插件开关；工具恒为 true。 */
  enabled: boolean;
  windowOpen: boolean;
  /** 这个工具已经在标题栏里（显式引用，或作为模块成员自动显示）。 */
  inTitlebar: boolean;
  path: string;
  ui: ExtensionUiInfo | null;
  actions: ExtensionActionInfo[];
  /** 只有确认策略插件有；其余为 `null`。 */
  policy: PolicySummary | null;
  /** 本地 MCP 插件声明的服务器；不是 MCP 插件时为 `null`。 */
  mcp: ExtensionMcpInfo | null;
}

/** 关联一个外部扩展包的结果。 */
export interface LinkedPackageInfo {
  extensionId: string;
  name: string;
  kind: ExtensionKind;
  /** 声明了本地 MCP 服务器：已经自动钉进「MCP（自建）」，不会被放进刚点的模块。 */
  mcp: boolean;
  /** 关联后会被它覆盖的同 id 包（工作目录/安装目录里的）。 */
  shadows: string[];
}

/** 一条没有生效的外部关联（目录没了、清单坏了，或被同 id 的项目包覆盖）。 */
export interface InactiveLinkInfo {
  extensionId: string;
  kind: ExtensionKind;
  path: string;
  reason: string;
}

/**
 * 一次扩展列表加载。
 *
 * **可见性只跟深度AI 开关有关**：`ready` 等于 `enabled`，工作目录没设/打不开
 * 也照常列包、照常打开工具。工作目录是数据边界，只决定其中**读写文件、跑程序**
 * 的动作能不能执行；`workspaceReady` 报的就是这件事，不影响列表和窗口本身。
 */
export interface ExtensionList {
  enabled: boolean;
  ready: boolean;
  workspaceReady: boolean;
  packages: ExtensionInfo[];
  /** 工具模块和插件模块；按 `kind` 分两套。 */
  modules: ExtensionModuleInfo[];
  /** 「自建工具/自建插件」二级层级的顺序；开元分类固定，不在这里。 */
  level2: Level2OrderInfo[];
  errors: string[];
  /** 被更高优先级同 id 包覆盖的包（`"id @ path（被 … 覆盖）"`）。 */
  shadowed: string[];
  /** 关联了但没生效的外部包。它们不在 `packages` 里，但可以在这里移除关联。 */
  inactiveLinks: InactiveLinkInfo[];
}

/** 打开独立工具窗口后的信息（宿主页和主界面共用）。 */
export interface ExtensionWindowInfo {
  extensionId: string;
  name: string;
  title: string;
  entryUrl: string;
  icon: string | null;
  windowLabel: string;
  capabilities: string[];
}

/** 主窗口里运行的一个内嵌工具进程。只在本次运行期存在。 */
export interface EmbeddedProcessInfo {
  processId: string;
  extensionId: string;
  name: string;
  title: string;
  /**
   * 界面形态，由清单的 `ui.mode` 决定，调用方不能选。
   *
   * `html` 是扩展自己的沙箱页面（`entryUrl`）；`terminal` 是 Kivai 自己画的
   * 终端；`browser` 是 Kivai 自己画的浏览器。后两种都没有 `entryUrl`，也不
   * 加载任何包里的代码。
   */
  mode: "html" | "terminal" | "browser";
  entryUrl: string;
  iconDataUrl: string | null;
  sessionId: string;
  capabilities: string[];
  openedMs: number;
}

/** 终端里能选的壳。字面量和后端 `terminal::Shell` 一一对应。 */
export type TerminalShell = "powershell" | "cmd";

/** 终端里的一个标签页（后端一个 ConPTY 会话）。 */
export interface TerminalSessionInfo {
  sessionId: string;
  processId: string;
  shell: TerminalShell;
  rows: number;
  cols: number;
}

/** 浏览器里的一个标签页。`url` 为空表示还没打开过页面。 */
export interface BrowserTabInfo {
  tabId: string;
  url: string | null;
  title: string;
  canBack: boolean;
  canForward: boolean;
  loading: boolean;
  loaded: boolean;
}

/** 一个浏览器进程的全部标签页。主 webview 重载后靠它恢复。 */
export interface BrowserTabsInfo {
  processId: string;
  tabs: BrowserTabInfo[];
  activeTabId: string | null;
}

/** `browser:state`：某一页的状态变了，只发给主 webview。 */
export type BrowserStateEvent = BrowserTabInfo & { processId: string };

/** `terminal:data`：PTY 输出的原始字节，base64 编码。 */
export interface TerminalDataEvent {
  processId: string;
  sessionId: string;
  data: string;
}

/** `terminal:exit`：壳自己退出了（用户敲了 `exit`，或者进程被杀）。 */
export interface TerminalExitEvent {
  processId: string;
  sessionId: string;
  /** 拿不到退出码时是 null（比如这个标签页是用户自己关的）。 */
  code: number | null;
}

/** 统一打开入口的结果：形态由清单决定，调用方不能选。 */
export type OpenToolResult =
  | { host: "window"; info: ExtensionWindowInfo }
  | { host: "embedded"; process: EmbeddedProcessInfo };

/**
 * 标题栏节点。树最多三层：component → module → tool。
 *
 * 根节点可以是 component、module 或 tool；模块/工具直接放在根上时就相当于
 * 一个标题栏组件，组件只是可选的分组。`refId` 的含义按 `kind` 分：component
 * 是它自己的 id，module 是扩展面板里工具模块的 id，tool 是扩展 id。模块节点
 * 在添加时把模块当时的工具成员拷成自己的子引用；之后两边各改各的，互不回写。
 * 插件永远不会出现在这里——后端在写入前拒绝。
 */
export interface TitlebarNode {
  id: string;
  parentId: string | null;
  kind: "component" | "module" | "tool";
  refId: string;
  label: string;
  sort: number;
}

/** 加标题栏节点的结果。`duplicates` 是添加前这个工具所在的位置。 */
export interface TitlebarAddResult {
  node: TitlebarNode;
  duplicates: string[];
}

export interface MemoryDigest {
  added: number;
  /** 这次整理更正了几条（用户当场纠正、原地改掉了旧内容） */
  corrected: number;
  at: number;
  error: string | null;
  /**
   * 这次整理里被拦下 / 没落地的东西（模型照抄提示词示例、更正引错了原文）。
   *
   * 存在的理由是让两种情形分得开：**模型在跑偏** 和 **这段对话确实没什么可记的**——
   * 不说的话，两者在界面上都是「什么都没记住」。对应 Rust 侧 `MemoryDigest::note`。
   */
  note: string | null;
}

/** 一次日常记忆清理的结果。对应 Rust 侧 `CleanupDigest`。 */
export interface CleanupDigest {
  /** 这次是真清了，还是只是「还没到日子」 */
  ran: boolean;
  deleted: number;
  /** 够格晋升、留给梦境的那些有几条 */
  kept: number;
  cutoff: number;
  /** 这次清理用的保留档位（7 / 15 / 60 天）。界面文案按它生成。 */
  retentionDays: number;
  /** 被删的前几条内容。硬删没有回收站，这是唯一能回头看删了什么的地方。 */
  samples: string[];
  at: number;
  note: string | null;
}

/**
 * 日常记忆的保留档位。弱：7 天 / 中等：15 天 / 强：60 天。
 *
 * 既决定清理天数，也决定注入窗口：超过保留期的日常记忆不再出现在 prompt 里，
 * 但仍然参加做梦聚类（沉淀过的才会被清理删掉）。800 字预算是另一道上限。
 */
export type DailyRetention = 7 | 15 | 60;

/** 深度记忆的整体状态，给设置页/记忆面板显示「为什么还没跑」。 */
export interface MemoryStatusInfo {
  /** 还没被做梦处理过的日常记忆条数。 */
  pendingDaily: number;
  /**
   * 已经收下、等深度流程处理的深度操作条数（带标记的日常行）。
   * 这些行不在记忆面板里，也不进 `pendingDaily`，要单独让用户看见积压。
   */
  queuedDeepOps: number;
  /** 其中升级前就存在、要等用户点「开始回填」才处理的那部分。 */
  backfillPending: number;
  deepTotal: number;
  deepActive: number;
  /** 是否处于存量回填模式。 */
  backfillRunning: boolean;
  backfillStartedAt: number | null;
  embeddingConfigured: boolean;
  /**
   * 实际会不会用随包分发的内置模型：显式选了「内置」，或者一条 embedding
   * 接入点都没配时的兜底。内置模型不可用时为 false。
   */
  embeddingBuiltin: boolean;
  /**
   * 随包的内置模型文件在不在。和 `embeddingBuiltin` 是两件事：配了云端接入点时
   * `embeddingBuiltin` 为 false，但内置仍可能可用，用户可以随时切回来。
   */
  embeddingBuiltinAvailable: boolean;
  embeddingLabel: string | null;
  embeddingModel: string | null;
  embeddingDim: number;
  /** 最后一次 embedding 失败的原因；成功时是 null。 */
  lastError: string | null;
  lastDreamSuccessAt: number | null;
  lastMaintenanceAt: number | null;
}

/**
 * Embedding 接入点。和聊天接入点分开：这里的模型绑定在接入点上（向量维度和
 * 模型绑定，换模型就得整套重算）。对应 Rust 侧 `domain::EmbeddingEndpoint`。
 */
export interface EmbeddingEndpoint {
  id: string;
  kind: EndpointKind;
  label: string;
  baseUrl: string;
  protocol: "ollama" | "openai";
  model: string;
  dim: number;
  hasApiKey: boolean;
}

/**
 * 一次「压缩会话」的结果。原文不删，只是发给模型时，`uptoMessageId` 及其之前的
 * 消息由 `summary` 代替。
 */
export interface SessionSummary {
  sessionId: string;
  summary: string;
  /** 水位线：这条消息及其之前的消息已经折进摘要。 */
  uptoMessageId: string;
  uptoCreatedAt: number;
  /** 从会话开头到水位线一共有多少条消息。 */
  coveredCount: number;
  /**
   * 压缩那一刻深度AI 开着。关着时这份摘要不能用——它可能带着文件内容、
   * 命令输出；开着时压缩出来的摘要不受影响。
   */
  deepOn: boolean;
  createdAt: number;
}

/**
 * 一次成功压缩在会话时间线上的可见边界。每次压缩一条，只追加不改写；界面据此
 * 在锚点消息下面画分隔线，展开看**当时那份**摘要。当前生效摘要仍在
 * `SessionDetail.summary` 里，两者不要混用。
 */
export interface CompactionBoundary {
  id: string;
  sessionId: string;
  /** 分隔线画在这条消息下面。 */
  anchorMessageId: string;
  /** 有值 = 只覆盖锚点消息名下前 k 轮工具调用（轮内压缩），展开时可提示。 */
  anchorToolRoundSeq: number | null;
  coveredCount: number;
  summary: string;
  /** "auto" / "overflow" / "manual" / "legacy"，只做记录与提示。 */
  source: string;
  createdAt: number;
}

export interface SessionDetail {
  session: Session;
  messages: Message[];
  /**
   * 这条会话所在的项目已经归档。归档是只读记录：能看历史，不能发消息、
   * 不能改名/清空/换模型。要接着聊，先在项目栏里点它的恢复图标。
   */
  archived: boolean;
  /** 当前的会话压缩摘要；没有就是 null。 */
  summary: SessionSummary | null;
  /** 会话时间线上的压缩边界（每次成功压缩一条，按时间升序）。 */
  compactions: CompactionBoundary[];
}

export interface AppInfo {
  dbPath: string;
  version: string;
  /** Tauri 的版本，关于对话框里展示。 */
  tauriVersion: string;
  /** 系统名和架构（`windows` / `x86_64`）。 */
  os: string;
  arch: string;
}

/**
 * 三档全局权限（输入框「＋」旁边那个选择器）。对应 Rust 侧 `PermissionMode`。
 *
 * - `read_only`：只看工作目录/项目目录里的文件；
 * - `default`：工作目录内读写、打开应用，终端/覆盖等按原来的规则确认；
 * - `full`：只有深度AI 开着才能选；跳过**所有**确认，可操作整台电脑。
 *
 * 这是**全局设置**：存后端 `meta` 表，重启、开新会话都保持，只有用户手动再选
 * 才会变。完全权限在深度AI 关掉时自动落回默认权限（后端 `effective()` 一处判）。
 */
export type PermissionMode = "read_only" | "default" | "full";

/** 深度AI 的开关与工作目录。对应 Rust 侧 `deep::commands::DeepState`。 */
export interface DeepState {
  enabled: boolean;
  /** 设置里存着的那个工作目录。null = 没设（这是正常状态，不是错误）。 */
  workspace: string | null;
  /** 上面那个路径**现在**还打得开吗。和「没设」是两回事，界面上要分开说。 */
  workspaceOk: boolean;
  /** 已知不支持工具调用的模型，`endpointId/model`。 */
  unsupportedModels: string[];
  /**
   * 做梦开不开。默认开，但**总开关关着的时候它什么都不会发生**。
   *
   * 两个开关关掉之后是**两件不同的事**（用户 2026-10-17 钉的措辞）：关做梦 →
   * 长期记忆还在、照旧注入，只是**停止更新**；关总开关 → **封存**（那一层整个
   * 不参与对话，等于没有）。界面上别把这两句写成一句。
   */
  dreaming: boolean;
  /**
   * MCP 的配置文件在哪（`数据目录/mcp.json`）。
   *
   * 只报**路径**，不报内容。增删改服务器在「扩展 → 工具 → 开元工具 → MCP → MCP 配置」的窗口里，
   * 写回的也是这个文件（沿用通用的 `mcpServers` 形状，手改同样生效）。
   * 设置里只留一行指路。
   */
  mcpConfigPath: string;
  /**
   * 当前**生效**的三档权限。
   *
   * 报的是生效值：深度AI 关着时后端已经把它降成 `default`，界面不会显示一个
   * 实际不生效的「完全权限」。改它只有 `setPermissionMode` 一个入口。
   */
  permissionMode: PermissionMode;
  /**
   * 工具按需加载：`off` = 全部常驻；`auto` = 工具声明超过阈值才按需（默认）；
   * `on` = 始终只常驻核心工具。
   *
   * 只改「请求里带不带全部工具声明」，不改任何权限。
   */
  toolLoading: "off" | "auto" | "on";
  /**
   * 会话并行开关。**深度AI 关着时界面不渲染这一项**，值仍原样保留。
   *
   * 关闭 = 同时只跑一轮，和并行功能出现以前完全一样。
   */
  parallelEnabled: boolean;
  /** 并行上限（2–8）。关闭时后端按 1 处理，这里仍报库里存的值。 */
  parallelLimit: number;
}

/** MCP 提示词的一个参数。对应 Rust 侧 `McpPromptArgumentView`。 */
export interface McpPromptArgumentView {
  name: string;
  description: string;
  required: boolean;
}

/** 一条 MCP 提示词。对应 Rust 侧 `McpPromptItem`。 */
export interface McpPromptItem {
  /** 内部服务器名，取提示词时原样传回去。 */
  server: string;
  /** 给人看的服务器名。 */
  serverDisplay: string;
  name: string;
  title: string | null;
  description: string;
  arguments: McpPromptArgumentView[];
}

/** 一台可选的 MCP 服务器。对应 Rust 侧 `McpPromptServerView`。 */
export interface McpPromptServer {
  /** 内部服务器名，读提示词时原样传回去。 */
  server: string;
  /** 给人看的服务器名。 */
  serverDisplay: string;
}

/** `mcp_prompt_servers` 的结果：只读配置，不连接。 */
export interface McpPromptServerList {
  servers: McpPromptServer[];
  /** 配置本身有问题的服务器。 */
  errors: string[];
}

/** `mcp_prompts_list` 的结果：一台服务器的提示词。 */
export interface McpPromptList {
  /** 服务器有没有声明 prompts 能力；false 时 prompts 恒为空。 */
  supported: boolean;
  prompts: McpPromptItem[];
}

/** `mcp_prompt_get` 的结果。 */
export interface McpPromptText {
  text: string;
}

/** 当前生效的提炼模型。对应 Rust 侧 `web::settings::ExtractorInfo`。 */
export interface ExtractorInfo {
  endpointId: string;
  endpointLabel: string;
  model: string;
}

/** 联网服务商提供的能力。一个服务商可以只有其中一种。 */
export type WebRole = "search" | "fetch";

/** 同厂商、可以借用 Key 的 AI 接入点。对应 Rust 侧 `web::provider::EndpointRef`。 */
export interface WebCredentialEndpoint {
  id: string;
  label: string;
}

/** 一个联网服务商。对应 Rust 侧 `web::settings::ProviderInfo`。 */
/** 自定义服务商的请求/响应声明。对应 Rust 侧 `web::provider::custom::Spec`。 */
export interface CustomWebSpec {
  method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  /** 地址模板，支持 ${key} / ${query} / ${url}。 */
  url: string;
  headers?: Record<string, string>;
  /** 请求体模板（GET 可以没有）。 */
  body?: string;
  response: {
    /** 搜索：结果数组的 JSON 指针。 */
    hits?: string;
    /** 抓取：正文的 JSON 指针。 */
    text?: string;
    /** 标题的 JSON 指针（搜索和抓取共用）。 */
    title?: string;
    /** 搜索：网址的 JSON 指针。 */
    url?: string;
    /** 搜索：摘要的 JSON 指针。 */
    snippet?: string;
  };
}

export interface WebProviderInfo {
  id: string;
  label: string;
  /** 只列它真正支持的能力；两个槽位各按这个字段过滤。 */
  capabilities: WebRole[];
  /** 内置服务商不需要 Key，也不能改配置。 */
  builtin: boolean;
  needsKey: boolean;
  /** Key 可以不填（自定义服务里有些自建接口不需要鉴权）。 */
  keyOptional: boolean;
  /** 自定义服务商的声明；带适配器的服务商为 null。 */
  custom: CustomWebSpec | null;
  /** 没有默认地址、必须自己填（自建 SearXNG）。 */
  needsBaseUrl: boolean;
  /** 库里有没有配置行（Key 坏了也算有）。决定要不要显示「重置」。 */
  hasConfig: boolean;
  /** 内置恒为 true；云端要 Key 解得开才算。 */
  configured: boolean;
  /** 实际会用的地址（云端没填时是默认地址）。 */
  baseUrl: string;
  /** 配置窗口里的一句说明。 */
  note: string;
  /** `"endpoint"` = 借用接入点；`"own"` = 自己存的 Key；null = 没配。 */
  credentialSource: "endpoint" | "own" | null;
  /** 可供借 Key 的同厂商接入点（没有就是 null）。 */
  credentialEndpoint: WebCredentialEndpoint | null;
}

/** 联网设置。对应 Rust 侧 `web::settings::WebState`。 */
export interface WebState {
  /** 搜索槽当前选中的服务商 id（缺省是内置 Bing）。 */
  searchProviderId: string;
  /** 抓取槽当前选中的服务商 id（缺省是内置直连）。 */
  fetchProviderId: string;
  /** 当前绑定有什么问题；null = 可用。界面显示「不可用」，不静默回退。 */
  searchError: string | null;
  fetchError: string | null;
  /** 全部服务商（含内置）。两个槽位按 `capabilities` 过滤。 */
  providers: WebProviderInfo[];
  /** null = 没配提炼器；提炼改由当前对话主模型完成（不会跳过提炼）。 */
  extractor: ExtractorInfo | null;
}


/** 媒体模型的用途。对应 Rust 侧 `media::settings::MediaRole`。 */
export type MediaRole = "image" | "video" | "audio" | "speech" | "ocr";

/**
 * 云端语音的接口协议。对应 Rust 侧 `media::settings::AsrProtocol`。
 *
 * 语音识别和配音共用这一组取值，但各自独立保存：
 *
 * - `auto`：`*.aliyuncs.com` 走 DashScope 原生，其余走 OpenAI 兼容；
 * - `openai`：识别是 `POST /v1/audio/transcriptions`（multipart），
 *   配音是 `POST /v1/audio/speech`；
 * - `dashscope`：`POST /api/v1/services/aigc/multimodal-generation/generation`。
 */
export type AsrProtocol = "auto" | "openai" | "dashscope";

/** 当前生效的图像 / 视频 / 语音 / 文字识别模型。对应 Rust 侧 `MediaModelInfo`。 */
export interface MediaModelInfo {
  endpointId: string;
  endpointLabel: string;
  model: string;
  /**
   * 语音识别/配音/文字识别专用：`false` = 手动填的名字不在接入点的模型列表里，
   * 没验证过。图像/视频恒为 `true`。
   */
  verified: boolean;
  /** 语音识别专用：云端转写用哪种协议。其余用途没有这一项（配音的协议在 `SpeechModelState.protocol`）。 */
  asrProtocol?: AsrProtocol;
}

/** 配音槽位里的云端模型与协议。对应 Rust 侧 `media::settings::SpeechState`。 */
export interface SpeechModelState {
  /** null = 没配；云端配音提供方不可用。 */
  model: MediaModelInfo | null;
  /** 用哪种接口协议合成。模型没配时也能先选好。 */
  protocol: AsrProtocol;
}

/** 本地配音插件里的一个音色（清单内置或用户克隆）。对应 Rust 侧 `TtsVoiceInfo`。 */
export interface TtsVoiceInfo {
  id: string;
  label: string;
  default: boolean;
  /** 用户导入的克隆音色（存在插件包 `voices/` 里），可改名、可删除。 */
  cloned: boolean;
}

/** 配音提供方状态（云端或本地插件）。对应 Rust 侧 `SpeechProviderStatus`。 */
export interface SpeechProviderStatus {
  /** `cloud` 或扩展 id。 */
  id: string;
  /** `cloud` / `localPlugin`。 */
  kind: string;
  name: string;
  /** 云端：`接入点名 · 模型`；本地为 null。 */
  detail: string | null;
  endpointKind: EndpointKind | null;
  extensionId: string | null;
  available: boolean;
  reason: string;
  active: boolean;
  voices: TtsVoiceInfo[];
  /** 插件清单声明了 `tts.voiceClone: true`，界面显示克隆音色入口。 */
  voiceClone: boolean;
  supportsSpeed: boolean;
  maxChars: number;
  outputFormat: string;
}

/** 当前音色怎么选。对应 Rust 侧 `speech::config::CurrentVoice`。 */
export type CurrentVoice =
  | { kind: "auto"; voice: string | null }
  | { kind: "saved"; entryId: string };

/** 「其他」里保存的一条角色音色。对应 Rust 侧 `speech::config::SavedVoice`。 */
export interface SavedVoice {
  id: string;
  provider: string;
  label: string;
  voice: string;
}

/** 「其他」条目加上可用于界面的提供方状态。对应 Rust 侧 `SavedVoiceView`。 */
export interface SavedVoiceView extends SavedVoice {
  providerName: string;
  available: boolean;
  reason: string;
}

/** 当前音色的解析结果。对应 Rust 侧 `ResolvedView`。 */
export interface SpeechResolvedView {
  ok: boolean;
  providerId: string | null;
  providerName: string | null;
  providerKind: string | null;
  target: string | null;
  voice: string | null;
  voiceLabel: string | null;
  role: string | null;
  sourceLabel: string | null;
  warnings: string[];
  error: string | null;
}

/** 设置页「配音」卡片的完整状态。对应 Rust 侧 `SpeechStateView`。 */
export interface SpeechState {
  available: boolean;
  /** 没有可用提供方时的整体说明。 */
  reason: string;
  /** 用户显式选的提供方偏好；null = 自动。 */
  provider: string | null;
  activeProviderId: string | null;
  providers: SpeechProviderStatus[];
  current: CurrentVoice;
  saved: SavedVoiceView[];
  resolved: SpeechResolvedView;
}

/** 试听结果。对应 Rust 侧 `SpeechPreview`。 */
export interface SpeechPreview {
  elapsedMs: number;
  mime: string;
  bytes: number;
  voice: string;
  voiceLabel: string | null;
  role: string | null;
  providerId: string;
  providerName: string;
  providerKind: string;
  target: string;
  sourceLabel: string;
  format: string;
  warnings: string[];
  audioDataUrl: string;
}

/**
 * 「媒体保存位置」的当前值。对应 Rust 侧 `media::commands::MediaRootState`。
 * 配置的位置不可用时，`path` 已经落回内置默认；`defaultPath` 始终是内置默认。
 */
export interface MediaRootState {
  path: string;
  defaultPath: string;
  /** 配置的位置这次不可用、已落回默认时的说明；正常是 null。 */
  note: string | null;
}

/** 图像 / 视频 / 语音识别 / 配音 / 文字识别设置。对应 Rust 侧 `media::settings::MediaState`。 */
export interface MediaState {
  /** null = 没配；图像工具不会出现，对话模型直接回答。 */
  image: MediaModelInfo | null;
  /** null = 没配；视频工具不会出现。 */
  video: MediaModelInfo | null;
  /** null = 没配；语音提供方里不会出现云端选项。 */
  audio: MediaModelInfo | null;
  /** null = 没配；文字识别提供方里不会出现云端选项。 */
  ocr: MediaModelInfo | null;
  speech: SpeechModelState;
}

/**
 * 确认框问的是哪一档。**和 Rust 侧 `confirm::AskKind` 是同一份**，字符串由
 * `AskKind::wire()` 一处给出（`"create"` / `"overwrite"` / `"edit"` /
 * `"run"` / `"mcp"` / `"shell"` / `"ui"` / `"extension"` / `"media"`）。
 *
 * **这是确认框上唯一的判据**：摆哪几块、说哪句话、给哪几个按钮，全照它分。
 * 「有没有旧内容」「内容空不空」都是**内容**，不是判据——那种写法一开始有两处
 * 判据，接着就会有一处先改，而症状是「框里说新建、落盘时把旧文件盖了」。
 *
 * 九档的分别：
 * - `"create"`：写一个新文件。2026-10-21 起**正常路径上根本不弹框**（后端 `gate`
 *   直接放行），这一档留着是为了 `ask()` 仍能描述它——界面按 `kind` 分支时别把它
 *   当成一次会发生的确认。
 * - `"overwrite"`：整份盖掉一个已有文件（框里会摆出旧内容）。
 * - `"edit"`：精确替换一个已有文件里的一段。`existing` 是**将被替换掉的旧片段**，
 *   `preview` 是**替换成的新片段**——两者都不是整份文件，所以界面不能把它们
 *   说成「全部内容」。覆盖和修改**共用**一次「本轮都允许所有文件改动」，没有
 *   「总是允许」。文件其余部分不动。
 * - `"run"`：跑一条命令。有「本轮都允许这个程序」，放行的粒度是**程序名**（放行
 *   cargo 不等于放行 git）——`cargo check` 和 `git push` 落在同一个 `kind` 上却差得远。
 * - `"mcp"`：调用一台外部 MCP 服务器上的工具。两种放行都有：「本轮都允许这个工具」
 *   （`canGrant`，按 `mcp__服务器__工具`）和「总是允许这个工具」（`canRemember`，
 *   规则写进 `mcp.json` 的 `permissions.allow`）。`preview` 是交给服务器的参数。
 * - `"shell"`：用**终端（PowerShell）**执行一条命令——结构化工具做不到的事的兜底
 *   （删文件、移动/改名、装/卸程序、改系统设置、管道、重定向）。默认每一条都要问，
 *   有「本轮都允许这个目录里的终端命令」（按工作目录），**没有「总是允许」**。
 *   `preview` 是逐字的命令正文。**工作目录只是起点，不是沙箱**：命令能
 *   `Set-Location` 或直接用绝对路径去任何地方，所以这个框不能让人以为它还受
 *   工作目录限制。
 * - `"ui"`：操作一个正在运行的 Windows 应用（点控件、设值、发按键）。有「本轮都
 *   允许操作这个窗口」（按窗口标题 + PID），**没有「总是允许」**。`preview` 是目标
 *   窗口/控件的精确条件、动作，以及这次要输入的完整值/按键。聚焦窗口和只读的
 *   列窗口/列控件/等待**根本不走这个框**。
 * - `"media"`：让图像/视频/配音模型生成内容，结果直接显示给用户。`preview` 是
 *   **完整的提示词或要念的文本**（`summary` 里写着接入点、模型、尺寸/比例/时长/
 *   音色、是否用参考图）。
 *   默认会问，但没有按接入点/模型的放行按钮；「完全权限」和「本轮全部允许」会像
 *   别的档一样跳过它（2026-10-31）。
 */
export type ToolAskKind =
  | "create"
  | "overwrite"
  | "edit"
  | "run"
  | "mcp"
  | "shell"
  | "ui"
  /**
   * 扩展动作（`ext__…`）。写文件和 HTTP 每次都要问，**没有本轮/持久放行**：
   * 扩展的清单不是用户当场写的动作，按范围放行等于把「声明式」那层保证放开。
   */
  | "extension"
  /**
   * 图像/视频/配音生成。默认会问；「完全权限」和「本轮全部允许」会跳过它。
   * 没有按接入点/模型的放行按钮。
   */
  | "media";

// 这里原来有个 `LaunchableApp`（「现在能启动哪些应用」里的一条，对应 Rust 侧
// `deep::commands::LaunchableApp`）。2026-10-17 用户要求删掉设置面板里那块名单，
// 两边的类型和命令一起删了——理由写在 `SettingsDialog` 里那块的位置上。

/** Rust 侧 `StreamEvent` 的 TS 镜像（tag = "event"、content = "data"）。 */
export type StreamEvent =
  | { event: "started"; data: { messageId: string } }
  // 发送前的等待状态（目前只有自动压缩会发）。空串 = 清除。
  // 它发生在用户消息落库、`started` 之前，所以界面上还没有可写的地方——
  // 消费方把文字挂在待生成的那条空消息上。
  | { event: "status"; data: { text: string } }
  // 一次压缩已经成功落库：界面立刻在当前对话里插入压缩边界，不用等这一轮结束。
  | { event: "compaction"; data: { boundary: CompactionBoundary } }
  // 这一轮在等同一工作目录前面的轮次，或等全局名额。`ahead` 至少 1。
  // 收到它时还没有 `started`；排队中按停止可以取消。
  | { event: "queued"; data: { ahead: number } }
  // ── 内容块生命周期 ──
  // 每一类都是 start → delta… → end。`block` 是**整轮内**的全局块序号（工具
  // 循环里跨请求累加），界面靠它把文本、思考、工具调用按真实发生顺序放进
  // `PendingMessage.segments`。
  //
  // `*End` 带权威全文：流中途断了也会由收集层补一个 end，已经生成的半截不会
  // 失去顺序。工具调用的 `*End` 只表示模型说完了要调什么，**不表示已经执行**；
  // 真正执行仍然走下面的 `toolCall` / `toolConfirm` / `toolResult` 那一组。
  | { event: "textStart"; data: { block: number } }
  | { event: "textDelta"; data: { block: number; text: string } }
  | { event: "textEnd"; data: { block: number; text: string } }
  | { event: "thinkingStart"; data: { block: number } }
  | { event: "thinkingDelta"; data: { block: number; text: string } }
  | { event: "thinkingEnd"; data: { block: number; text: string } }
  | { event: "toolCallStart"; data: { block: number; id: string; name: string } }
  | { event: "toolCallDelta"; data: { block: number; text: string } }
  | {
      event: "toolCallEnd";
      data: { block: number; id: string; name: string; arguments: string };
    }
  | { event: "done"; data: { stats: GenStats; finish: FinishReason } }
  | { event: "failed"; data: { message: string; finish: FinishReason } }
  // ── 工具调用 ──
  // 深度AI 那条命令和基础对话的联网预检索都会发；`source` 区分是哪一层。
  // **执行之前**就发：搜索能跑十秒，这十秒里一个 delta 都没有，
  // 不发的话界面看起来就是卡死了。参数不是合法 JSON 时 `args` 是 null。
  | {
      event: "toolCall";
      data: { id: string; name: string; args: unknown; source: ToolSource };
    }
  | {
      event: "toolResult";
      data: {
        id: string;
        ok: boolean;
        summary: string;
        durationMs: number;
        /** 产出了本地文件（视频/配音）时才有。 */
        artifact?: ToolArtifact;
        /** 这次调用登记到产出列表的文件/目录路径（`kivai_output` 成功时）。 */
        outputPath?: string;
        /** 写工具改了文件时才有：给人看的 unified diff。 */
        diff?: string;
        /**
         * 完整工具输出（只给界面展开单步时看，≤256 KB），不进模型请求。
         * 没有输出/老后端不发时不出现。
         */
        output?: string;
        /** `output` 超过 256 KB 被截断了。 */
        outputTruncated?: boolean;
      };
    }
  // 媒体工具的执行进度（视频轮询用，图像一般不发）。`progress` 只在「大概知道
  // 到哪了」时才有；`note` 是给人看的一句话。它挂在**这一条调用**上，
  // 所以带 `id`——不能按工具名去猜是哪一行。
  | {
      event: "toolProgress";
      data: { id: string; progress: number | null; note: string };
    }
  // 被策略层拒了（白名单之外 / 需要确认而确认还没做）：**压根没执行过**
  | { event: "toolDenied"; data: { id: string; name: string; reason: string } }
  // 这个工具要动别的东西，**执行之前**先问用户。后端此刻正挂在 await 上等
  // `confirmTool(id, verdict)` 那条命令（见 `lib/ipc.ts`）。
  //
  // `kind` 是**判别这一档的唯一出处**（Rust 侧 `confirm::AskKind`，字符串由
  // `AskKind::wire()` 那一处给出，`domain.rs` 的形状测试逐字钉着）：界面照它决定
  // 标题、摆哪几块、给哪几个按钮。别的字段都是**内容**，不是判据——
  // 「`existing` 有没有值」曾经兼任过判据，那是两处判据的开始。
  //
  // `summary` 是后端算好的那句话说「要写哪个文件、多大 / 要跑哪条命令 /
  // 要调哪个外部工具」（和真正执行的是同一次计算），`preview` 是**逐字节**会写进去
  // 的内容——不是摘要。上限由后端那一个常量管（`deep::tools::WRITE_BYTES`），
  // 所以这里不需要截断：能发过来的就一定显示得下。
  // **跑命令那一档 `preview` 是逐字的命令行**；**终端那一档是逐字的 PowerShell
  // 命令正文**；**MCP 那一档是这次调用要交给那台服务器的参数**；**扩展动作那一档
  // 是这次真正会执行的东西**；**界面那一档是目标窗口/控件的精确条件、动作和要输入的
  // 值/按键**（同样不截断）。
  // **精确替换那一档 `preview` 是替换成的新片段**，不是整份文件。
  // 大部分档 `existing` 都是 `null`。界面靠 `kind` 分开，不靠字符串空不空。
  //
  // `existing` 是「要覆盖的那个文件现在长什么样」（开头一段）；**新建时是 `null`**。
  // 精确替换那一档给的是**将被替换掉的旧片段**
  // （逐字，不截断）。空文件的覆盖也是覆盖，所以它同样是 `Some("")` 而不是 `null`。
  //
  // `canGrant` 是「本轮都允许」那个按钮**画不画**，后端算好的（`Ask::grant` 有没有
  // 值）。照它画而不是从 `kind` 推——推的话两处判据就有分家的一天，而那一天的症状
  // 是「按钮在这儿、点了没用」，用户学到的会是「这个框可以无脑点允许」。
  //
  // `grantLabel` 是那个按钮上**写什么**（后端 `RoundGrant::label`，和记账的 key
  // 装在一起）。界面直接显示，不要按 `kind` 自己拼文字——标签和 key 必须说同一件事。
  // `canGrant` 为 false 时它是 null。
  //
  // `canRemember` 对应后端 `Ask::persist`：画的是「总是允许这个工具」，点了之后
  // 规则写进 `mcp.json` 的 `permissions.allow`，**跨轮**生效。本版只有 MCP 工具为
  // true；本地动作最多只给本轮放行，跨轮永远不放。
  | {
      event: "toolConfirm";
      data: {
        id: string;
        name: string;
        kind: ToolAskKind;
        summary: string;
        preview: string;
        existing: string | null;
        canGrant: boolean;
        grantLabel: string | null;
        canRemember: boolean;
      };
    }
  // 从第二轮才开始发，第一轮是普通对话。**没有总轮数**：循环不设上限，
  // 什么时候停由模型自己决定（不再调工具＝说完了），或者用户按 Esc。
  | { event: "toolRound"; data: { index: number } };

/**
 * 流里的内容块比落库的多带一个 `block`：整轮内的全局块序号，界面靠它把
 * start/delta/end 落到同一个位置上。`block` 只在渲染顺序里用，不落库。
 */
export type PendingSegment = MessageSegment & { block?: number };

/** 界面上正在流转的那条助手消息（还没落库）。 */
export interface PendingMessage {
  id: string;
  role: "assistant";
  content: string;
  /** 这一轮用的模型名，和落库后那条回复上记的是同一个。 */
  model: string | null;
  /** 这一轮用的接入点名称（和模型一起写成「接入点名 · 模型名」）。 */
  endpointLabel: string | null;
  /** 这一轮用的模型显示名；目录里没填时就是模型 ID。 */
  modelLabel: string | null;
  /** 正在流的推理过程。带思考的模型会先在这里吐很久，回答才出来。 */
  thinking: string;
  /**
   * 这一轮按真实发生顺序排好的内容块（先说 → 调工具 → 再说）。
   *
   * 渲染顺序以它为准；`content`/`thinking` 仍照常拼接，给复制和兼容旧代码用。
   */
  segments: PendingSegment[];
  stats: GenStats | null;
  /**
   * 这一轮的工具调用，按被调用的顺序。
   *
   * 基础对话里只有联网预检索的 `source: "web"` 轨迹；深度AI 那一轮两种都可能出现。
   * 它和落库的 `Message.tools` 是同一个形状（见 `ToolRow`），所以那个折叠块两边
   * 都能渲染——流的时候用的是这里，重开界面后用的是库里的。
   */
  tools: ToolRow[];
  /** 正在第几轮（`toolRound` 事件）。第一轮是普通对话，所以一开始是 null。 */
  round: { index: number } | null;
  /**
   * 发送前的等待提示（`status` 事件，目前只有自动压缩会发）。
   *
   * 只在真正有内容时非 null；压缩结束后后端发空串清掉，界面回到「正在思考…」。
   */
  status: string | null;
  streaming: boolean;
  /** 用户已经按了停止、还没等到收尾。过程头部据此显示「正在停止…」。 */
  stopping?: boolean;
  error: string | null;
  createdAt: number;
}

/** 消息流里的一项：要么是已落库的消息，要么是正在生成的那条。 */
export type StreamItem = Message | PendingMessage;

/**
 * 工具轨迹在界面上的样子。
 *
 * 比落库的 `ToolTrace` 多两档**只在流里存在**的状态：
 *
 * - `"running"`：`toolCall` 事件在执行**之前**就发过来了（搜索能跑十秒，这十秒里
 *   没有任何 delta，不发的话界面看起来就是卡死的），所以界面上必须能表示「正在跑」；
 * - `"awaiting"`：这个工具正等着用户在确认框里点头（`toolConfirm` 之后、
 *   `toolResult`/`toolDenied` 之前）；
 * - `"preparing"`：模型刚说出口、参数还在流（`toolCallStart` 之后、真正的
 *   `toolCall` 执行事件之前）。这一档用来在正文里按顺序摆出「它打算调什么」，
 *   参数收全后由 `toolCall` 事件升级成 `"running"`。
 *
 * 落库的那份（`ToolTrace`）三档都没有——一轮结束时它必然已经定了，而**等待中的
 * 确认永远不该落库**（它不是一个「结局」）。所以这几档只加在这里，
 * `ToolOutcome` 一个字母都不许动。
 *
 * 反过来 `ToolTrace` 可以直接当 `ToolRow` 用（`ToolOutcome` 是它的子集），
 * 所以那个折叠块同时能渲染「正在流的」和「从库里读回来的」两种轨迹。
 */
export type ToolRow = Omit<ToolTrace, "outcome"> & {
  outcome: ToolOutcome | "running" | "awaiting" | "preparing";
  /** 媒体工具的执行进度（视频轮询用）。只在流里存在，不是落库字段。 */
  progress?: number | null;
  /** 进度旁边那句话（`toolProgress` 的 `note`）。 */
  progressNote?: string;
  /**
   * 完整工具输出，只给界面展开单步时看（和上下文管理无关）。
   * 流式时由 `toolResult` 事件带上；落库的走 `get_tool_output` 按需取，
   * 不放在 `tools_json` 里，所以从库里读回来的 `ToolTrace` 没有这个字段。
   */
  output?: string;
  /** 上面那份输出因为超过 256 KB 被截断了。 */
  outputTruncated?: boolean;
};

/** `get_tool_output` 的返回：某次工具调用的完整输出（只给界面看）。 */
export interface ToolOutputDetail {
  output: string;
  truncated: boolean;
  /** 原始结果文件已清理（容量/保留期/磁盘上不在了），这里只剩摘要。 */
  evicted: boolean;
}

/**
 * 用户在确认框里点的那一个按钮。**和 Rust 侧 `state::Verdict` 是同一份**——
 * 字面量照那边抄，拼错一个字母不是「报个错」：serde 拒掉整条 `confirm_tool` 命令，
 * 后端那一轮就卡在等一个永远不来的答复上。
 *
 * - `allow`：只许这一次
 * - `allowRound`：这一档的**这一轮**都不用再问了（范围由后端 `Ask::grant` 决定：
 *   文件改动 / 这个程序 / 这个目录的终端 / 这个窗口 / 这个工具 / 写定义）。授权
 *   活在后端那一轮的对象里，换一轮（用户下一句）就清零。
 * - `allowAllRound`：**本轮全部允许**——这一轮剩下的工具调用都不再问，包括终端
 *   和界面操作。后端置上 `AppState::auto_approve`，同样的清零规则；界面上还挂着
 *   一个可以随时收回的标记（`revokeAutoApprove`）。
 * - `allowAlways`：这个工具**以后**都不问了。规则写进 `mcp.json` 的
 *   `permissions.allow`（换一轮也还在，要撤就去改文件）。只有 `canRemember`
 *   为真的框才给这个按钮；没有这一档时按 `allow` 处理。
 * - `deny`：什么都不写，而且这一轮不再问同一个动作
 */
export type Verdict =
  | "allow"
  | "allowRound"
  | "allowAllRound"
  | "allowAlways"
  | "deny";

export function isPending(m: StreamItem): m is PendingMessage {
  return "streaming" in m;
}

// ── 语音输入 ────────────────────────────────────────────────
//
// 与 Rust 侧 `voice::VoiceStatus` / `voice::VoiceTranscript` 对应。语音插件是
// 普通扩展插件：`kind: "localPlugin"` 的提供方来自扩展系统，`built_in` 不影响它
// 能不能用。没有可用提供方时按钮仍然显示，只是禁用。

export interface VoiceProviderStatus {
  /** 提供方 id；本地插件就是扩展 id，云端固定是 `"cloud"`。 */
  id: string;
  /** `localPlugin`（本地插件）或 `cloud`（宿主级云端提供方）。 */
  kind: "localPlugin" | "cloud";
  name: string;
  /** 云端：`接入点名 · 模型`；本地为 null。 */
  detail: string | null;
  /** 云端：接入点本身是本机还是云端，决定隐私文案；本地插件为 null。 */
  endpointKind: EndpointKind | null;
  extensionId: string | null;
  available: boolean;
  /** 云端实时模型：录音时边说边出字；文件式模型停止后才上传识别。 */
  streaming: boolean;
  /** 不可用原因，直接显示。 */
  reason: string;
  active: boolean;
}

export type VoicePhase = "idle" | "recording" | "transcribing";

export interface VoiceStatus {
  /** 主开关。false 时话筒不显示，后端也拒绝开始录音。 */
  enabled: boolean;
  available: boolean;
  /** 开关关着，或没有可用提供方时的整体说明。 */
  reason: string;
  activeProviderId: string | null;
  providers: VoiceProviderStatus[];
  phase: VoicePhase;
  /** 这一轮已录毫秒数；不在录音时为 null。 */
  recordingMs: number | null;
  maxRecordingMs: number;
  /** 这一轮录音的序号；临时结果的 recordingId 对不上就丢掉。 */
  recordingId: number;
  /** 上一次识别失败的原因，成功后清空。 */
  lastError: string | null;
  /** 本地不可用、自动回退到云端时的一次性提示；前端弹一次横幅即可。 */
  cloudNotice: string | null;
}

/** 录音中的临时识别结果：整段覆盖上一次的临时文字，不追加。 */
export interface VoicePartial {
  text: string;
  recordingId: number;
  /** 生成这条结果时已经录了多久。 */
  recordingMs: number;
}

export interface VoiceTranscript {
  text: string;
  providerId: string;
  elapsedMs: number;
  /** 达到 30 秒上限，只识别了前 30 秒。 */
  truncated: boolean;
}

/** 「测试语音模型」的结果：内置短语音走一遍真实链路。 */
export interface VoiceCloudTest {
  elapsedMs: number;
  /** 服务商返回的文本；识别不出文字时是空串，连接本身仍算通过。 */
  text: string;
}

// ── 文字识别（OCR） ─────────────────────────────────────────
//
// 与 Rust 侧 `ocr::OcrStatus` 对应。两种提供方：
// - 本地插件：带 `ocr` 块的普通扩展（和本地语音插件同级，放在哪个模块都行），
//   识别在宿主里完成，图片不落盘、不出网；
// - 云端：AI 模型页里配好的、支持看图的对话模型，图片会上传到接入点。
//
// 自动选择时本机优先，云端在列表最后；用户也可以显式指定。

export interface OcrProviderStatus {
  /** 提供方 id；本地插件就是扩展 id，云端固定是 "cloud"。 */
  id: string;
  /** localPlugin = 本地扩展插件；cloud = 宿主级云端提供方。 */
  kind: "localPlugin" | "cloud";
  name: string;
  /** 云端：「接入点名 · 模型」；本地为 null。 */
  detail: string | null;
  /** 云端：接入点本身是本机还是云端；本地插件为 null。 */
  endpointKind: EndpointKind | null;
  extensionId: string | null;
  available: boolean;
  /** 不可用原因，直接显示。 */
  reason: string;
  active: boolean;
}

export interface OcrStatus {
  available: boolean;
  /** 没有可用提供方时的整体说明。 */
  reason: string;
  activeProviderId: string | null;
  providers: OcrProviderStatus[];
}

/** 「测试识别」的结果（Rust 侧 `ocr::OcrTestResult`）。只回给设置页预览。 */
export interface OcrTestResult {
  name: string;
  width: number;
  height: number;
  /** 读文件、解码、识别加起来的时间。 */
  elapsedMs: number;
  totalChars: number;
  /** 预览文本；超过 5 万字时只给前面一截。 */
  text: string;
  truncated: boolean;
}

/**
 * 一份回滚检查点（Rust 侧 `deep::checkpoints::CheckpointInfo`）。
 *
 * 它是**某一次会改文件的工具调用之前**工作目录的完整清单，按内容寻址存在 Kivai
 * 自己的数据目录里，和用户仓库的 git 无关。`callId` 是触发它的那次工具调用，
 * 界面按消息里的工具 id 找。
 */
export interface CheckpointInfo {
  id: string;
  /** 创建时间（纳秒，`Date` 用之前除以 1e6）。 */
  createdNs: number;
  /** 触发它的工具名。 */
  tool: string;
  callId: string;
  /** 清单里记了多少个文件。 */
  files: number;
  /** 这些文件登记的大小总和。 */
  bytes: number;
}

/** 回滚时对一个文件的动作。 */
export interface CheckpointAction {
  kind: "create" | "overwrite" | "delete";
  /** 相对工作目录的路径，`/` 分隔。 */
  path: string;
  size: number;
}

/** 回滚预览：只含**真正会变**的文件。 */
export interface CheckpointPreview {
  checkpoint: CheckpointInfo;
  actions: CheckpointAction[];
  /** 当时没存内容（太大/读不了）、现在又变了的文件；非空时不能回滚。 */
  conflicts: string[];
  totalBytes: number;
}
