/**
 * 对 Tauri `invoke` 的薄封装：把所有命令名和参数形状集中在一处，
 * 这样组件里不用到处写字符串，改接口时也只有一个地方要动。
 *
 * 注意参数名的映射：Rust 侧是 snake_case（`base_url`），Tauri 会把它转成
 * 前端惯用的 camelCase（`baseUrl`）。所以这里一律用 camelCase。
 */

import { Channel, convertFileSrc, invoke } from "@tauri-apps/api/core";
import type {
  AppearanceState,
  AppInfo,
  AttachmentArg,
  AttachmentInfo,
  BrowserTabInfo,
  BrowserTabsInfo,
  CapabilityDetail,
  CheckpointInfo,
  CheckpointPreview,
  CleanupDigest,
  DailyRetention,
  DeepState,
  EmbeddedProcessInfo,
  EmbeddingEndpoint,
  Endpoint,
  EndpointKind,
  ExtensionKind,
  ExtensionList,
  ExtensionModuleInfo,
  ExtensionPackageInspection,
  ExtensionWindowInfo,
  Level2EntryRef,
  LinkedPackageInfo,
  McpPromptList,
  McpPromptServerList,
  McpPromptText,
  AsrProtocol,
  MediaRole,
  MediaRootState,
  MediaState,
  SpeechPreview,
  SpeechState,
  CurrentVoice,
  Memory,
  MemoryDigest,
  MemoryStatusInfo,
  Message,
  ModelInfo,
  OpenToolResult,
  OutputItem,
  PolicyAuditEntry,
  PolicyDetail,
  PolicyState,
  PermissionMode,
  PlanSummary,
  PlanView,
  ProviderCatalogEntry,
  ProviderModel,
  RelayInfo,
  RelayTask,
  Project,
  Protocol,
  ThinkingLevel,
  OcrStatus,
  OcrTestResult,
  Session,
  SessionDetail,
  SessionSummary,
  CuratorReport,
  ArchivedSkillDetail,
  ArchivedSkillListItem,
  SkillAutomation,
  SkillCuratorSettings,
  SkillDetail,
  SkillDraftDetail,
  SkillDraftListItem,
  SkillHistoryEntry,
  SkillImportInspection,
  SkillImportPick,
  SkillImportReport,
  SkillIndexSettings,
  SkillOrigin,
  SkillReviewProbe,
  SkillReviewSettings,
  SkillListItem,
  SkillScope,
  StreamEvent,
  Subagent,
  SubagentDraft,
  SubagentRun,
  SubagentToolCatalog,
  TerminalSessionInfo,
  TerminalShell,
  TitlebarAddResult,
  TitlebarNode,
  ToolOutputDetail,
  Verdict,
  VoiceCloudTest,
  VoiceStatus,
  VoiceTranscript,
  WebRole,
  WebState,
} from "../types";

/** 两条发消息命令共用的参数。 */
interface SendArgs {
  sessionId: string;
  endpointId: string;
  model: string;
  content: string;
  /**
   * 这一句像是在要求动用户电脑上的东西（`lib/needsComputer.ts` 判的）。
   *
   * **两条命令都收**，各自用在不同的岔子上：
   *
   * - 基础那条（`send_message`）：深度AI 关着时，回复末尾要不要添一句「要动你电脑上的
   *   东西，得先打开深度AI」（`deep::off_reply`）。**添在回复里**，不另挂横幅。
   * - 深度那条（`send_message_deep`）：深度AI **开着**、但工作目录没设/那个目录打不开时，
   *   这一轮一个工具都发不出去——回复末尾要添一句「为什么没有工具、去哪儿解决」。
   *   工具在的时候这一项不起作用（用户问文件的事本来就有工具可用，没什么要交代的）。
   *
   * 判据只有一份（就在那个文件里）：两条路各写一份的话，同一个句子在一条路上被认出来、
   * 在另一条上不被认出来，而这种差别从界面上看不出来。
   */
  needsComputer?: boolean;
  /**
   * 联网开不开。缺省 = 关。
   *
   * 它是**许可**，不是命令：开着只表示「允许你为了答好这一句去查」，查不查由
   * 分类器/模型判断。两条命令都收这一项——基础那条用它决定要不要跑预检索，
   * 深度那条用它决定挂不挂 `kivai_web_search` / `kivai_web_fetch`。
   */
  webEnabled?: boolean;
  /**
   * 用户随这条消息加的附件（图片 / 文本）。
   *
   * 图片的完整 base64 在这里跟着走一步（几 MB）：后端发完就落库，界面不再需要它。
   * 上限在后端统一校验（`attachment::prepare`），前端只负责别让人无止境地加。
   */
  attachments?: AttachmentArg[];
  onEvent: (e: StreamEvent) => void;
}

/**
 * 发一轮消息。`cmd` 是命令名——两条命令的形状一样，只有名字不同。
 *
 * **Channel 实例必须活到整轮结束**——所以它是这里的局部变量，不是临时表达式，
 * 更不能写成 `await invoke(..., { onEvent: new Channel() })`：那个 Channel 可能在流
 * 结束前就被回收，表现为「字吐到一半就停了」。
 */
async function sendTurn(cmd: "send_message" | "send_message_deep", args: SendArgs) {
  const channel = new Channel<StreamEvent>();
  channel.onmessage = args.onEvent;
  try {
    await invoke<void>(cmd, {
      sessionId: args.sessionId,
      endpointId: args.endpointId,
      model: args.model,
      content: args.content,
      // 思考档位不从这里传：后端 `turn::prepare/resume` 读会话自己的
      // `thinking_level`，后台续聊和计划选择因此也一致。
      // 两条命令都收这一项（见 `SendArgs` 上那段：基础那条用它决定要不要指路，
      // 深度那条用它在「开着但没工作目录」时交代一句）。刻意不写条件——按命令名
      // 分着带的话，哪天有人给另一条命令加了参数就会漏掉，而漏掉的表现是
      // 「回复里少了一句话」，没有任何报错。
      needsComputer: args.needsComputer ?? false,
      // 同样不写条件：两条命令的默认值必须是同一个（都按开）。漏传时后端自己
      // 也按开处理，这里显式给值只是让「界面关着」和「没传」分得开。
      webEnabled: args.webEnabled ?? false,
      // 两条命令都收附件，形状一致。空数组 = 没有，后端按「没有」处理。
      attachments: args.attachments ?? [],
      onEvent: channel,
    });
  } finally {
    channel.onmessage = () => {};
  }
}

/**
 * 生成一次**用户意图**的幂等键（见后端 `ops` 模块）。
 *
 * 必须在动作开始的地方（click handler）生成，并且在这个动作的生命周期内
 * 复用同一个值：重试要复用，新动作要新生成。不要在 `api.*` 封装里自动生成——
 * 那样一次双击会拿到两个 id，后端会老老实实执行两次。
 */
export function newOpId(): string {
  return crypto.randomUUID();
}

export const api = {
  // ── 模型服务商 ──────────────────────────────────────────
  listEndpoints: () => invoke<Endpoint[]>("list_endpoints"),

  /** 内置第三方服务商的参考目录（新增时列服务商、「获取可用模型」、恢复默认模型）。 */
  listProviderCatalog: () => invoke<ProviderCatalogEntry[]>("list_provider_catalog"),

  /** 重新读 `models.yml` 并返回同步后的服务商列表。打开「模型」设置时调用。 */
  reloadModelConfig: () => invoke<Endpoint[]>("reload_model_config"),

  saveProvider: (draft: {
    id?: string | null;
    /** 新增第三方服务商时选的内置 id；自定义/编辑不传。 */
    catalogId?: string | null;
    /** 当前是编辑已有服务商还是新建。后端靠它拒绝「新建撞已有 id」。 */
    editing: boolean;
    /** 表单类型：第三方服务商还是自定义 API。 */
    kind: EndpointKind;
    name: string;
    baseUrl: string;
    protocol: Protocol;
    /**
     * undefined / null = 不改密钥（但地址改了时后端会清空旧 Key）；
     * "" = 编辑时清空；其他 = 设为该值。
     */
    apiKey?: string | null;
    models: ProviderModel[];
  }) =>
    invoke<Endpoint>("save_provider", {
      draft: {
        id: draft.id ?? null,
        catalogId: draft.catalogId ?? null,
        editing: draft.editing,
        name: draft.name,
        baseUrl: draft.baseUrl,
        protocol: draft.protocol,
        apiKey: draft.apiKey ?? null,
        models: draft.models,
      },
    }),

  deleteProvider: (id: string) => invoke<void>("delete_provider", { id }),

  /**
   * 用表单里的地址和 Key 去服务商那边列一次可用模型。
   * 只用于「自定义模型 API」；第三方服务商的清单来自 listProviderCatalog，
   * 不联网、不需要 Key。
   *
   * 编辑已有自定义服务商时传 `endpointId`：表单没填新 Key 且地址没改，
   * 后端才会解密并使用这个接入点已存的 Key。
   */
  fetchProviderModels: (args: {
    baseUrl: string;
    protocol: Protocol;
    apiKey?: string | null;
    endpointId?: string | null;
  }) =>
    invoke<ProviderModel[]>("fetch_provider_models", {
      baseUrl: args.baseUrl,
      protocol: args.protocol,
      apiKey: args.apiKey ?? null,
      endpointId: args.endpointId ?? null,
    }),

  /** 用系统默认程序打开数据目录下的 `models.yml`。 */
  openModelConfig: () => invoke<void>("open_model_config"),

  /** 拉某个已保存服务商的实时模型列表（媒体/语音选择器用）。 */
  listModels: (endpointId: string) =>
    invoke<ModelInfo[]>("list_models", { endpointId }),

  // ── 会话 ────────────────────────────────────────────────
  /** `opId` = 一次「新建会话」意图；重复投递同一个 id 只会建一个会话。 */
  createSession: (opId: string) => invoke<Session>("create_session", { opId }),
  listSessions: () => invoke<Session[]>("list_sessions"),
  /** 启动时收掉上次没来得及收的空会话，返回被删掉的 id。 */
  discardBlankSessions: () => invoke<string[]>("discard_blank_sessions"),
  loadSession: (id: string) => invoke<SessionDetail>("load_session", { id }),
  deleteSession: (id: string) => invoke<void>("delete_session", { id }),
  renameSession: (id: string, title: string) =>
    invoke<void>("rename_session", { id, title }),
  /** 置顶/取消置顶。只改排序，不动会话的更新时间。 */
  setSessionPinned: (id: string, pinned: boolean) =>
    invoke<void>("set_session_pinned", { id, pinned }),
  clearSessionMessages: (id: string) =>
    invoke<void>("clear_session_messages", { id }),
  /**
   * 把较早的消息压成摘要（基础功能，深度AI 开关不影响）。
   * `opId` = 一次「压缩」意图；同一次点击被重投时不会压两遍。
   */
  compressSession: (sessionId: string, opId: string, instructions?: string) =>
    invoke<SessionSummary>("compress_session", {
      sessionId,
      opId,
      instructions: instructions ?? null,
    }),
  /** 取消压缩，恢复完整历史回放。 */
  clearSessionSummary: (sessionId: string) =>
    invoke<void>("clear_session_summary", { sessionId }),
  setSessionModel: (sessionId: string, endpointId: string, model: string) =>
    invoke<void>("set_session_model", { sessionId, endpointId, model }),
  /** 改会话的思考档位；后端只写 `thinking_level`，不动 `updated_at`。 */
  setSessionThinking: (sessionId: string, level: ThinkingLevel) =>
    invoke<void>("set_session_thinking", { sessionId, level }),
  /**
   * 前端 invoke 本身失败（后端没来得及落任何助手消息）时，补一条带失败
   * `turnMeta` 的占位消息，让过程头能显示错误、重开也还在。
   */
  recordTurnFailure: (
    sessionId: string,
    endpointId: string | null,
    model: string,
    error: string,
  ) =>
    invoke<void>("record_turn_failure", {
      sessionId,
      endpointId,
      model,
      error,
    }),

  // ── 工具取回的图片 ──────────────────────────────────────
  //
  // 图片字节在数据库里（`message_images`），元数据随 `loadSession` 一起回来。
  // 界面按需取缩略图/大图，不把几 MB 的图塞进消息列表。
  imageThumb: (id: string) => invoke<string>("image_thumb", { id }),
  imageData: (id: string) => invoke<string>("image_data", { id }),

  // ── 输入框附件 ──────────────────────────────────────────
  //
  // `attachPath` 吃用户挑的文件路径（不查工作目录：那是用户自己挑的）；
  // `attachImage` 吃粘贴进来的图片字节。两个都返回图片/文本统一形状。
  attachPath: (path: string) => invoke<AttachmentInfo>("attach_path", { path }),
  attachBytes: (name: string, data: string) =>
    invoke<AttachmentInfo>("attach_bytes", { name, data }),

  // ── 项目（深度AI）────────────────────────────────────────
  /** 在建项目。开关关着时后端返回空列表，不读项目数据。 */
  listProjects: () => invoke<Project[]>("list_projects"),
  /** 归档项目。只能查看/恢复，没有彻底删除。 */
  listArchivedProjects: () => invoke<Project[]>("list_archived_projects"),
  /**
   * 项目下的全部会话。项目栏展开归档项目时用——它们的会话**不在** `listSessions`
   * 的结果里，只能从这里读。
   */
  listProjectSessions: (projectId: string) =>
    invoke<Session[]>("list_project_sessions", { projectId }),
  createProject: (name: string, path: string) =>
    invoke<Project>("create_project", { name, path }),
  /** 把一条已有会话挂到在建项目下（只改归属，不动消息）。 */
  attachSessionToProject: (sessionId: string, projectId: string) =>
    invoke<void>("attach_session_to_project", { sessionId, projectId }),
  renameProject: (id: string, name: string) =>
    invoke<void>("rename_project", { id, name }),
  /** 改目录。在建项目下的所有会话立刻跟着新目录走。 */
  setProjectPath: (id: string, path: string) =>
    invoke<void>("set_project_path", { id, path }),
  archiveProject: (id: string) => invoke<void>("archive_project", { id }),
  restoreProject: (id: string) => invoke<void>("restore_project", { id }),
  /** 项目 + 它的会话 + 消息一起硬删。磁盘文件不动。 */
  deleteProject: (id: string) => invoke<void>("delete_project", { id }),
  /** 在项目下新建会话。归档项目会被后端拒绝。 */
  createProjectSession: (projectId: string, opId: string) =>
    invoke<Session>("create_project_session", { projectId, opId }),

  // ── 子 Agent（全局定义 + 项目应用）──────────────────────
  /** 全部子 Agent 定义。深度AI 关着时后端返回空列表。 */
  listSubagents: () => invoke<Subagent[]>("list_subagents"),
  createSubagent: (draft: SubagentDraft) =>
    invoke<Subagent>("create_subagent", { draft }),
  updateSubagent: (id: string, draft: SubagentDraft) =>
    invoke<Subagent>("update_subagent", { id, draft }),
  deleteSubagent: (id: string) => invoke<void>("delete_subagent", { id }),
  duplicateSubagent: (id: string) =>
    invoke<Subagent>("duplicate_subagent", { id }),
  /** 只切换启用状态；内置定义只读，停用/启用走这一条。 */
  setSubagentEnabled: (id: string, enabled: boolean) =>
    invoke<Subagent>("set_subagent_enabled", { id, enabled }),
  /** 只改应用项目列表；内置定义内容只读，但项目关联可改。 */
  setSubagentProjects: (id: string, projectIds: string[]) =>
    invoke<Subagent>("set_subagent_projects", { id, projectIds }),
  /** 项目侧弹窗保存：这个项目应用哪些子 Agent（只改这个项目的关系）。 */
  setProjectSubagents: (projectId: string, subagentIds: string[]) =>
    invoke<void>("set_project_subagents", { projectId, subagentIds }),
  /** 工具分配界面的静态目录，含新建时的默认勾选。 */
  subagentToolCatalog: () =>
    invoke<SubagentToolCatalog>("subagent_tool_catalog"),
  /** 这段对话派到后台、现在还在跑的子 Agent。 */
  listSubagentRuns: (sessionId: string) =>
    invoke<SubagentRun[]>("list_subagent_runs", { sessionId }),
  /** 所有会话的后台运行；左栏状态点用。 */
  listAllSubagentRuns: () =>
    invoke<SubagentRun[]>("list_all_subagent_runs"),
  /** 停掉一条后台运行；返回 false = 它刚好已经跑完。 */
  cancelSubagentRun: (runId: string) =>
    invoke<boolean>("cancel_subagent_run", { runId }),
  /** 停掉这段对话下的全部后台运行，返回停了几条。 */
  cancelSubagentRuns: (sessionId: string) =>
    invoke<number>("cancel_subagent_runs", { sessionId }),
  /**
   * 读一条子 Agent 通知附带的完整报告（界面「查看报告」弹窗用）。
   * 老消息的通知里没有结构化路径，传 `reportPath` 兜底；后端照样只认
   * 这条会话报告目录里的文件。
   */
  readSubagentReport: (messageId: string, reportPath?: string | null) =>
    invoke<string>("read_subagent_report", {
      messageId,
      reportPath: reportPath ?? null,
    }),

  // ── 执行计划 ─────────────────────────────────────────────
  //
  // 步骤只读：模型通过工具写回；用户唯一能改的是结束一份还没落定的计划。
  /** 一条会话当前的计划；null = 还没有计划。 */
  getPlan: (sessionId: string) =>
    invoke<PlanView | null>("get_plan", { sessionId }),
  /**
   * 计划卡片上点某个选项。选择由后端写进计划的 `decisions`，这一轮**不写用户
   * 消息**，直接接着跑；事件流和发消息那条一样。
   */
  answerPlanChoice: async (args: {
    sessionId: string;
    stepId: string;
    optionIndex: number;
    webEnabled?: boolean;
    onEvent: (e: StreamEvent) => void;
  }) => {
    // Channel 必须活到整轮结束，所以放在局部变量里，和 `sendTurn` 同一个理由。
    const channel = new Channel<StreamEvent>();
    channel.onmessage = args.onEvent;
    try {
      await invoke<void>("answer_plan_choice", {
        sessionId: args.sessionId,
        stepId: args.stepId,
        optionIndex: args.optionIndex,
        webEnabled: args.webEnabled ?? false,
        onEvent: channel,
      });
    } finally {
      channel.onmessage = () => {};
    }
  },
  /** 所有会话的计划摘要（左栏进度 / 任务看板用）。 */
  listPlanSummaries: () =>
    invoke<PlanSummary[]>("list_plan_summaries"),
  /** 结束当前还没落定的计划：未完成步骤记为 skipped，记录保留。 */
  endPlan: (sessionId: string) =>
    invoke<void>("end_plan", { sessionId }),
  /** 从任务看板清掉一条计划（只隐藏，不删计划正文）。 */
  hidePlanFromBoard: (sessionId: string) =>
    invoke<void>("hide_plan_from_board", { sessionId }),
  /** 把已完成计划全部从看板清掉，返回清了几条。 */
  hideFinishedPlansFromBoard: () =>
    invoke<number>("hide_finished_plans_from_board"),

  // ── 外部任务（中转）────────────────────────────────────
  //
  // 中转插件关着时后端直接返回空数组：不是「没有任务」，是这条通道整条
  // 关掉了，界面也不该显示它派过什么。
  /** 中转现状：端口、接入地址、WorkBuddy 与通用两份连接器文件夹。 */
  relayInfo: () => invoke<RelayInfo>("relay_info"),
  /** 全部外部任务，按「要你回答 → 进行中 → 排队 → 已结束」排。 */
  listRelayTasks: () => invoke<RelayTask[]>("list_relay_tasks"),
  /** 某条会话派出去的外部任务，新的在前。 */
  listSessionRelayTasks: (sessionId: string) =>
    invoke<RelayTask[]>("list_session_relay_tasks", { sessionId }),
  /**
   * 从任务看板藏掉一条已结束的外部任务。只影响看板：记录、结果、会话回执和
   * 模型的中转工具清单都不变。进行中的任务会被拒绝（返回 `false`）。
   */
  hideRelayTaskFromBoard: (taskId: string) =>
    invoke<boolean>("hide_relay_task_from_board", { taskId }),
  /** 一次清掉所有已结束的外部任务，返回清了几条。 */
  hideFinishedRelayTasksFromBoard: () =>
    invoke<number>("hide_finished_relay_tasks_from_board"),

  // ── 技能（项目 + 全局）──────────────────────────────────
  //
  // 这些是**用户点出来的动作**，不经过模型的工具门禁；但路径边界仍然由后端守
  // （作用域只能是项目根或全局根）。`sessionId` 决定项目根和模型看到的一致。
  // 身份是 `origin + name`（`name` 是目录名，不是显示名）。
  /**
   * 筛选选中的项目 + 全局的技能，包括被盖住和同名冲突的条目。
   * 全局始终返回（取消勾选只影响显示）；每一条都带 `projectId`，之后的操作
   * 按它定位项目根。
   */
  listSkills: (args: { projectIds: string[] }) =>
    invoke<SkillListItem[]>("list_skills", args),
  readSkill: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<SkillDetail>("read_skill", args),
  /** 一条技能的历史版本，从新到旧。 */
  listSkillHistory: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<SkillHistoryEntry[]>("list_skill_history", args),
  /** 读一份历史快照的原文。 */
  readSkillHistory: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    file: string;
  }) => invoke<string>("read_skill_history", args),
  /** 恢复到某一版；恢复前会把当前版本也存进历史。 */
  restoreSkillHistory: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    file: string;
  }) => invoke<SkillDetail>("restore_skill_history", args),
  /**
   * 保存已有技能。名字和目录名一起改，作用域也可以换（项目 ↔ 全局）；其它
   * frontmatter 字段原样保留。目标位置有同名技能时后端拒绝。
   */
  saveSkill: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    description: string;
    body: string;
    /** 不传 = 不改名。 */
    newName?: string;
    /** 不传 = 保持原作用域。 */
    targetScope?: SkillScope;
    /** 目标是项目时的项目 id；目标全局传 null/省略。 */
    targetProjectId?: string | null;
  }) => invoke<SkillDetail>("save_skill", args),
  /**
   * 手工新建一条技能（2026-12-11 新增的入口）。只能落在 Kivai 自己的来源：
   * 项目 `.kivai/skills` 或全局技能根；同名目录会被后端拒绝。
   */
  createSkill: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    description: string;
    body: string;
  }) => invoke<SkillDetail>("create_skill", args),
  /** 归档：移到 `.archive/`，不删。 */
  archiveSkill: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<void>("archive_skill", args),

  /**
   * 筛选选中的项目 + 全局的待审核草稿。草稿不参与同名比较，`includeGlobal`
   * 为 false 时连全局草稿都不读。
   */
  listSkillDrafts: (args: { projectIds: string[]; includeGlobal: boolean }) =>
    invoke<SkillDraftListItem[]>("list_skill_drafts", args),
  readSkillDraft: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<SkillDraftDetail>("read_skill_draft", args),
  /** 保存草稿：改内容，也可改名/换作用域；采纳前不影响生效技能。 */
  saveSkillDraft: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    description: string;
    body: string;
    newName?: string;
    targetScope?: SkillScope;
    targetProjectId?: string | null;
  }) => invoke<SkillDraftDetail>("save_skill_draft", args),
  /** 采纳草稿；目标已存在时先归档旧版。 */
  acceptSkillDraft: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<SkillDetail>("accept_skill_draft", args),
  discardSkillDraft: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<void>("discard_skill_draft", args),

  // ── 技能自动化：自动沉淀 + 技能维护 ────────────────────────
  /** 两块设置 + 当前范围的维护状态和归档记录。 */
  getSkillAutomation: (sessionId: string | null) =>
    invoke<SkillAutomation>("get_skill_automation", { sessionId }),
  setSkillReviewSettings: (settings: SkillReviewSettings) =>
    invoke<SkillReviewSettings>("set_skill_review_settings", { settings }),
  setSkillIndexSettings: (settings: SkillIndexSettings) =>
    invoke<SkillIndexSettings>("set_skill_index_settings", { settings }),
  /** 用评审提示词试一次指定的模型；没指定就跟随这个会话。 */
  testSkillReviewModel: (args: {
    sessionId: string | null;
    endpointId: string | null;
    model: string | null;
  }) => invoke<SkillReviewProbe>("test_skill_review_model", args),
  setSkillCuratorSettings: (settings: SkillCuratorSettings) =>
    invoke<SkillCuratorSettings>("set_skill_curator_settings", { settings }),
  /** 手动跑一次；总开关关着也能跑。 */
  runSkillCurator: () => invoke<CuratorReport>("run_skill_curator"),
  /** 固定 / 锁定一条技能；返回更新后的完整技能。 */
  setSkillFlags: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    pinned: boolean;
    locked: boolean;
  }) => invoke<SkillDetail>("set_skill_flags", args),
  /** 项目自带技能逐条交给 Kivai 维护 / 收回；返回更新后的完整技能。 */
  setSkillManaged: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    managed: boolean;
  }) => invoke<SkillDetail>("set_skill_managed", args),
  /** 打开 / 关掉一条托管技能；返回更新后的完整技能。 */
  setSkillEnabled: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
    enabled: boolean;
  }) => invoke<SkillDetail>("set_skill_enabled", args),
  /**
   * 看一眼文件夹 / zip 里有哪些技能，以及和哪个作用域里的同名技能冲突。
   * 只读，不写盘。`projectId` 为 null = 全局；给了项目就是 `.kivai/skills`。
   */
  inspectSkillImport: (args: { projectId: string | null; source: string }) =>
    invoke<SkillImportInspection>("inspect_skill_import", args),
  /** 按确认页的逐条选择导入；同名覆盖会把旧版先归档。 */
  importSkills: (args: {
    projectId: string | null;
    source: string;
    picks: SkillImportPick[];
  }) => invoke<SkillImportReport>("import_skills", args),
  /** 在资源管理器里定位一条在用技能的目录：打开上一级并选中它。 */
  revealSkillFolder: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    name: string;
  }) => invoke<void>("reveal_skill_folder", args),
  /** 在资源管理器里定位一条归档技能：打开 `.archive/` 并选中那一份。 */
  revealArchivedSkillFolder: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    archiveName: string;
  }) => invoke<void>("reveal_archived_skill_folder", args),
  /**
   * 筛选选中的项目 + 全局的归档记录。归档不参与同名比较，全局只在勾选时读。
   */
  listArchivedSkills: (args: {
    projectIds: string[];
    includeGlobal: boolean;
  }) => invoke<ArchivedSkillListItem[]>("list_archived_skills", args),
  /** 读一条归档技能的正文（只读预览）。 */
  readArchivedSkill: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    archiveName: string;
  }) => invoke<ArchivedSkillDetail>("read_archived_skill", args),
  /** 彻底删除一条归档；不可恢复，调用前必须确认。 */
  deleteArchivedSkill: (args: {
    projectId: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    archiveName: string;
  }) => invoke<void>("delete_archived_skill", args),
  /**
   * 把一条归档恢复回来。自动化面板按会话（`sessionId`），左栏「归档技能」
   * 按项目（`projectId`）；给了项目 id 就按项目解析。
   */
  restoreArchivedSkill: (args: {
    sessionId: string | null;
    projectId?: string | null;
    scope: SkillScope;
    origin: SkillOrigin;
    archiveName: string;
  }) => invoke<SkillDetail>("restore_archived_skill", args),

  // ── 对话 ────────────────────────────────────────────────
  abortGeneration: (sessionId: string) =>
    invoke<void>("abort_generation", { sessionId }),

  /**
   * 回答一个确认框（它想写文件 / 盖掉一个文件 / 跑一条命令）。
   * `id` 来自 `toolConfirm` 事件。
   *
   * **这是另一条命令**，不是那一轮的返回值：`sendMessageDeep` 此刻还挂在 await 上
   * （后端在等这个答复），所以只能并发地再发一条 invoke 回去。id 对不上时后端
   * 什么都不做（不会落给下一次、更不会放行）。
   *
   * `"allowRound"` 只对后端给了 `Ask::grant` 的档有意义（文件改动、跑命令、
   * 终端、界面、MCP/扩展动作）；`grant: None` 时后端**不记**这条授权，
   * 界面也不给这个按钮。`"allowAllRound"` 更宽：这一轮剩下的调用都不再问，
   * 后端置上 `auto_approve`，界面可以在中途用 `revokeAutoApprove` 收回。
   */
  confirmTool: (id: string, verdict: Verdict) =>
    invoke<void>("confirm_tool", { id, verdict }),

  /**
   * 本轮中途收回「全部允许」。
   *
   * 只影响**还没发生**的调用；已经跑完的收不回来。收回之后下一次工具调用重新
   * 弹确认框。后端不为此发事件——界面点了什么，界面自己知道，状态栏徽标跟着
   * 本地状态收掉。
   */
  revokeAutoApprove: (sessionId: string) =>
    invoke<void>("revoke_auto_approve", { sessionId }),

  /**
   * 发消息（基础对话）。增量通过 Channel 回流，不走 invoke 的返回值。
   */
  async sendMessage(args: SendArgs): Promise<void> {
    await sendTurn("send_message", args);
  },

  /**
   * 发消息，走深度AI 那条路：模型可以调工具看工作目录里的文件。
   *
   * 两条命令的参数形状**完全一样**，事件流也共用一套（深度AI 只是多了四个工具事件），
   * 所以实现在下面共用一个函数——分开写的话，「Channel 必须活到整轮结束」这条
   * 纪律就有两处要维护，而违反它的症状是「字吐到一半就停了」，很难联想到 Channel。
   */
  async sendMessageDeep(args: SendArgs): Promise<void> {
    await sendTurn("send_message_deep", args);
  },

  // ── 产出 ────────────────────────────────────────────────
  //
  // **全局一张列表**，不分会话。登记由 `kivai_output` 工具在深度AI 那一轮里做，
  // 这里只有读和点开。`removeOutput` 只删记录，**不删文件**——按钮的字面意思就是
  // 「不想在这个列表里看到它了」，删文件是另一档事（终端，每次确认）。
  listOutputs: () => invoke<OutputItem[]>("list_outputs"),
  openOutput: (id: string) => invoke<void>("open_output", { id }),
  /**
   * 用默认程序打开一个 **Kivai 生成的媒体文件**（视频或配音）。
   *
   * 路径来自工具轨迹，而轨迹里的字符串是模型/工具写的——后端会再 canonicalize
   * 一遍、要求它落在 `media` 目录里、扩展名在白名单内，不能只信这个参数。
   */
  openMedia: (path: string) => invoke<void>("open_media", { path }),
  /**
   * 消息卡片上的「另存为」：后端弹系统保存框，用户选好位置后复制一份。
   *
   * 目标路径不经过前端——命令只收源路径，保存框由后端弹，前端没有「往任意
   * 位置写文件」的能力。返回最终保存的路径；用户取消时是 `null`。
   */
  saveMediaCopy: (path: string) => invoke<string | null>("save_media_copy", { path }),
  /**
   * 把一段配音产物读成 `data:audio/...;base64,...`，给聊天结果区的内嵌 `<audio>` 用。
   * 和 `openMedia` 共用同一道 `media` 目录 + 扩展名校验；超过 32 MB 会报错，
   * 界面回落成一句提示（卡片上的「用默认程序打开」仍然可用）。
   */
  mediaAudioData: (path: string) => invoke<string>("media_audio_data", { path }),
  /**
   * 把视频产物转成 `<video>` 能直接读的本地地址（Tauri asset 协议）。
   *
   * 后端先走和 `openMedia` 同一道校验，再把**这个文件**放进 asset 协议的
   * scope；前端只负责把返回的真实路径交给 `convertFileSrc`。视频最大
   * 300 MB，不能像音频那样读成 data URL，asset 协议自带 Range，拖进度条
   * 时每次只读一小段。
   */
  mediaVideoSrc: async (path: string) =>
    convertFileSrc(await invoke<string>("media_video_path", { path })),
  revealOutput: (id: string) => invoke<void>("reveal_output", { id }),
  /** 在资源管理器里打开媒体文件所在文件夹并选中它（视频 / 配音 / 图片）。 */
  revealMedia: (path: string) => invoke<void>("reveal_media", { path }),
  /**
   * 在资源管理器里定位一个**登记过的产出**（工具调用行上的定位图标用）。
   * 和 `revealMedia` 行为一致，只是路径校验按产出登记走，不套媒体扩展名白名单。
   */
  revealOutputPath: (path: string) => invoke<void>("reveal_output_path", { path }),
  /**
   * 取一条已落库助手消息里某次工具调用的完整输出（只给界面展开单步看）。
   * 老消息/基础对话没有存时返回 `null`，界面回落显示摘要。
   */
  getToolOutput: (messageId: string, callId: string) =>
    invoke<ToolOutputDetail | null>("get_tool_output", { messageId, callId }),
  removeOutput: (id: string) => invoke<void>("remove_output", { id }),
  /** 批量移除产出记录；和单条一样只删记录、不删文件。返回实际删掉的条数。 */
  removeOutputs: (ids: string[]) => invoke<number>("remove_outputs", { ids }),

  // ── 记忆 ────────────────────────────────────────────────
  listMemories: () => invoke<Memory[]>("list_memories"),
  updateMemory: (id: string, content: string) =>
    invoke<void>("update_memory", { id, content }),
  deleteMemory: (id: string) => invoke<void>("delete_memory", { id }),
  /**
   * 批量删除面板上选中的**日常**记忆，返回实际删掉的条数。长期记忆和正在等
   * 深度处理的行一条都碰不到（见 `db::delete_daily_memories`）；选中期间被
   * 做梦晋升走的条目会被跳过，界面随后重读列表。
   */
  deleteDailyMemories: (ids: string[]) =>
    invoke<number>("delete_daily_memories", { ids }),
  memoryDigest: () => invoke<MemoryDigest | null>("memory_digest"),
  /**
   * 上次日常记忆清理的结果。**只读**——清理在启动时自动跑（见
   * `memory::spawn_daily_cleanup`），没有「现在清一次」的入口。
   */
  cleanupDigest: () => invoke<CleanupDigest | null>("cleanup_digest"),
  /** 日常记忆保留档位：7 / 15 / 60 天。 */
  getDailyRetention: () => invoke<DailyRetention>("get_daily_retention"),
  setDailyRetention: (days: DailyRetention) =>
    invoke<DailyRetention>("set_daily_retention", { days }),

  // ── 深度AI ──────────────────────────────────────────────
  //
  // 几个设置命令都回同一份完整状态（不是只回被改的那一项）：开关和做梦在界面上
  // 是连在一起的（做梦开着但总开关关着 = 什么都不会发生），改一处可能影响另一处
  // 的显示，所以干脆一次拿全。理由同 `deep/commands.rs` 顶部的说明。
  getDeepState: () => invoke<DeepState>("get_deep_state"),
  setDeepEnabled: (enabled: boolean) =>
    invoke<DeepState>("set_deep_enabled", { enabled }),
  /** `null` / 空串 = 清掉工作目录 */
  setWorkspace: (path: string | null) =>
    invoke<DeepState>("set_workspace", { path }),
  /**
   * 某条消息里那几次工具调用之前的检查点（从新到旧）。
   *
   * `callIds` 为空时返回这个工作目录的全部检查点。回滚的粒度是「这一次调用之前」，
   * 不是「这条消息之前」——一条消息里可能改了好几次，用户要退的是其中某一下。
   */
  listCheckpoints: (sessionId: string, callIds: string[]) =>
    invoke<CheckpointInfo[]>("list_checkpoints", { sessionId, callIds }),
  previewCheckpoint: (sessionId: string, id: string) =>
    invoke<CheckpointPreview>("preview_checkpoint", { sessionId, id }),
  /** 真正回滚；返回值是一句给用户看的结果。 */
  restoreCheckpoint: (sessionId: string, id: string) =>
    invoke<string>("restore_checkpoint", { sessionId, id }),
  setDreaming: (enabled: boolean) =>
    invoke<DeepState>("set_dreaming", { enabled }),
  /** 工具按需加载档位：`off` / `auto` / `on`。 */
  setToolLoading: (mode: "off" | "auto" | "on") =>
    invoke<DeepState>("set_tool_loading", { mode }),
  /** 会话并行开关和上限。深度AI 关着时开关不渲染，但值仍保留。 */
  setParallel: (enabled: boolean, limit: number) =>
    invoke<DeepState>("set_parallel", { enabled, limit }),
  /** 当前 embedding 配置。**不带明文 Key**，只有「存过没存过」。 */
  getEmbeddingEndpoint: () =>
    invoke<EmbeddingEndpoint | null>("get_embedding_endpoint"),
  /**
   * 读 embedding 服务上的模型列表，同时也是「连接测试」：读不出来就不让保存。
   *
   * `apiKey` 留空（`null`）时后端沿用已存的 Key，和保存的回落规则一致。
   * 只验证地址能连上、能列模型；某个模型能不能做 embedding 仍以保存时的
   * 真实向量探测为准。
   */
  listEmbeddingModels: (args: { baseUrl: string; apiKey?: string | null }) =>
    invoke<ModelInfo[]>("list_embedding_models", {
      baseUrl: args.baseUrl,
      apiKey: args.apiKey ?? null,
    }),
  /**
   * 保存 embedding 接入点。后端会先真的算一条向量（探协议、探维度），
   * 失败时抛错，不会写入。
   *
   * `apiKey`：`null` = 不改已存的 Key，`""` = 清空，其他 = 设为该值。
   */
  saveEmbeddingEndpoint: (args: {
    kind: EndpointKind;
    label: string;
    baseUrl: string;
    model: string;
    apiKey: string | null;
  }) => invoke<EmbeddingEndpoint>("save_embedding_endpoint", args),
  deleteEmbeddingEndpoint: () =>
    invoke<void>("delete_embedding_endpoint"),
  /** 待处理条数、回填进度、embedding 配置和最后一次错误。 */
  getMemoryStatus: () => invoke<MemoryStatusInfo>("get_memory_status"),
  /** 开始存量回填；点一次之后每次做梦按批消化。 */
  startMemoryBackfill: () =>
    invoke<MemoryStatusInfo>("start_memory_backfill"),
  /**
   * 切换三档全局权限。`full` 要求深度AI 开着——关着时后端会拒，所以界面上
   * 那一项应当先置灰，并把用户引到深度AI 开关。
   */
  setPermissionMode: (mode: PermissionMode) =>
    invoke<DeepState>("set_permission_mode", { mode }),

  // ── MCP 提示词 ─────────────────────────────────────────
  //
  // 主窗口只读。后端自己判深度AI；服务器按每台自己的开关过滤（远端看
  // `mcp.json` 的 `enabled`，本地插件仍按「已启用 + 首次确认」）。
  // 取回的文本只填进输入框，不会自动发送。
  /** 先列服务器；只读配置，不连接，弹窗可以立刻打开。 */
  listMcpPromptServers: (sessionId: string | null) =>
    invoke<McpPromptServerList>("mcp_prompt_servers", { sessionId }),
  /** 点开某台服务器时才读它的提示词。 */
  listMcpPrompts: (sessionId: string | null, server: string) =>
    invoke<McpPromptList>("mcp_prompts_list", { sessionId, server }),
  getMcpPrompt: (
    sessionId: string | null,
    server: string,
    name: string,
    args: Record<string, string>,
  ) =>
    invoke<McpPromptText>("mcp_prompt_get", {
      sessionId,
      server,
      name,
      arguments: args,
    }),

  // 这里原来有个 `listDreams`（记忆面板上的「梦境日志」）。2026-10-16 用户要求
  // 连它一起删掉：长期记忆和做梦都是隐藏机制，界面上一个字不提。**代价是明说过的**
  // ——做梦失败从此在界面上不可见，只有 `dreams` 表和 stderr 留着，要查得查库。

  // ── 扩展 ────────────────────────────────────────────────
  //
  // 扩展包只在磁盘上，库里只记插件开关、模块关联、标题栏节点和 UI 小存储。
  // 管理器读列表时必须带当前会话：项目目录里的扩展只有那个项目的会话能看见。
  listExtensions: (sessionId?: string | null) =>
    invoke<ExtensionList>("list_extensions", { sessionId: sessionId ?? null }),
  /** 只有插件有开关；工具恒为可用。 */
  setExtensionEnabled: (
    sessionId: string | null,
    extensionId: string,
    enabled: boolean,
  ) =>
    invoke<void>("set_extension_enabled", {
      sessionId,
      extensionId,
      enabled,
    }),
  // 确认策略（`policy.auto_approve`）。策略插件只决定「问不问」，能力边界不在
  // 这里——放行之前后端已经把路径/程序/上限/门禁都判完了。
  /** 一个策略插件的当前状态。不是策略插件会报错。 */
  extensionPolicyStatus: (sessionId: string | null, extensionId: string) =>
    invoke<PolicyDetail>("extension_policy_status", { sessionId, extensionId }),
  /**
   * 用户点了授权框的「确定」：记授权、把插件打开、立即生效。
   * `validity` 是 `"always"`（一直有效，清单改了才作废）或 `"session"`（仅本次运行）。
   */
  extensionPolicyApprove: (
    sessionId: string | null,
    extensionId: string,
    scopes: string[],
    validity: "always" | "session",
  ) =>
    invoke<PolicyDetail>("extension_policy_approve", {
      sessionId,
      extensionId,
      scopes,
      validity,
    }),
  /** 收回授权。插件开关不动——它可能还在提供别的能力。 */
  extensionPolicyRevoke: (sessionId: string | null, extensionId: string) =>
    invoke<void>("extension_policy_revoke", { sessionId, extensionId }),
  /** 全局暂停/恢复。暂停是持久的，重启也还是暂停。 */
  extensionPolicyPause: (paused: boolean) =>
    invoke<PolicyState>("extension_policy_pause", { paused }),
  /** 徽标要的：哪些范围生效、有没有暂停。 */
  extensionPolicyState: () => invoke<PolicyState>("extension_policy_state"),
  /** 「这次没问你」的审计记录（新的在前）。 */
  extensionPolicyAudit: (extensionId?: string | null, limit?: number) =>
    invoke<PolicyAuditEntry[]>("extension_policy_audit", {
      extensionId: extensionId ?? null,
      limit: limit ?? null,
    }),
  // 能力授权（第 2 层）：扩展能用宿主的哪些能力。内置包和用户包同一套判据。
  /** 一个扩展当前请求/已被授予的能力。 */
  extensionCapabilityStatus: (sessionId: string | null, extensionId: string) =>
    invoke<CapabilityDetail>("extension_capability_status", {
      sessionId,
      extensionId,
    }),
  /**
   * 用户点了能力对话框的「确定」。`capabilities` 是勾选的能力 id；
   * `validity` 与确认策略同一套措辞：`"always"` / `"session"`。
   */
  extensionCapabilityApprove: (
    sessionId: string | null,
    extensionId: string,
    capabilities: string[],
    validity: "always" | "session",
  ) =>
    invoke<CapabilityDetail>("extension_capability_approve", {
      sessionId,
      extensionId,
      capabilities,
      validity,
    }),
  /** 收回全部能力。下一次扩展加载会把开关回落，运行期判据在各动作自己那里。 */
  extensionCapabilityRevoke: (
    sessionId: string | null,
    extensionId: string,
  ) =>
    invoke<void>("extension_capability_revoke", { sessionId, extensionId }),
  /**
   * 第 3 层：这个动作给不给模型。只影响模型工具表；工具界面的 `kivai.action`
   * 照常可用。默认开，写进用户偏好表，不绑定清单哈希。
   */
  extensionActionSetEnabled: (
    sessionId: string | null,
    extensionId: string,
    actionId: string,
    enabled: boolean,
  ) =>
    invoke<void>("extension_action_set_enabled", {
      sessionId,
      extensionId,
      actionId,
      enabled,
    }),
  /** 新建一个模块。`kind` 是当前页签：工具模块或插件模块。 */
  addExtensionModule: (
    sessionId: string | null,
    kind: ExtensionKind,
    name: string,
  ) =>
    invoke<ExtensionModuleInfo>("add_extension_module", {
      sessionId,
      kind,
      name,
    }),
  /** 只改扩展面板里的模块名；已经加到标题栏的模块不会跟着变。 */
  renameExtensionModule: (moduleId: string, name: string) =>
    invoke<ExtensionModuleInfo>("rename_extension_module", { moduleId, name }),
  /** 工具模块只收工具，插件模块只收插件。内置模块只收内置扩展。 */
  addExtensionToModule: (
    sessionId: string | null,
    moduleId: string,
    extensionId: string,
  ) =>
    invoke<ExtensionModuleInfo>("add_extension_to_module", {
      sessionId,
      moduleId,
      extensionId,
    }),
  /** 拖拽移动：把这个扩展从来源模块挪到目标模块；`index` 是落进目标模块里的位置。 */
  moveExtensionBetweenModules: (
    sessionId: string | null,
    extensionId: string,
    fromModuleId: string,
    toModuleId: string,
    index: number | null,
  ) =>
    invoke<ExtensionModuleInfo>("move_extension_between_modules", {
      sessionId,
      extensionId,
      fromModuleId,
      toModuleId,
      index,
    }),
  /** 保存一个模块里卡片的顺序（拖拽调位置）；传完整顺序。 */
  reorderExtensionModuleMembers: (
    sessionId: string | null,
    moduleId: string,
    extensionIds: string[],
  ) =>
    invoke<void>("reorder_extension_module_members", {
      sessionId,
      moduleId,
      extensionIds,
    }),
  /** 把扩展从模块挪到分类下直接放；`index` 是二级顺序里的落点。 */
  moveExtensionToRoot: (
    sessionId: string | null,
    extensionId: string,
    fromModuleId: string | null,
    index: number | null,
  ) =>
    invoke<void>("move_extension_to_root", {
      sessionId,
      extensionId,
      fromModuleId,
      index,
    }),
  /** 保存「自建工具/自建插件」二级条目的顺序（模块和根级工具混排）。 */
  reorderExtensionLevel2: (
    sessionId: string | null,
    kind: ExtensionKind,
    entries: Level2EntryRef[],
  ) =>
    invoke<void>("reorder_extension_level2", { sessionId, kind, entries }),
  /**
   * 关联一个外部扩展包。**只记路径，不复制文件**；目录必须是包目录本身
   * （里面有 extension.json，目录名等于清单 id）。
   */
  /** 只读解析一个包目录，不入库。装包前用它把 MCP 命令摆给用户看。 */
  inspectExtensionPackage: (path: string) =>
    invoke<ExtensionPackageInspection>("inspect_extension_package", { path }),
  /** 用户确认「这个本地 MCP 插件会启动什么」。首次打开开关前调。 */
  approveExtensionMcp: (sessionId: string | null, extensionId: string) =>
    invoke<void>("extension_mcp_approve", { sessionId, extensionId }),
  addExtensionPackage: (sessionId: string | null, path: string) =>
    invoke<LinkedPackageInfo>("add_extension_package", { sessionId, path }),
  /** 从管理器移除一个非内置扩展。不删磁盘文件；内置扩展会被拒绝。 */
  removeExtensionPackage: (sessionId: string | null, extensionId: string) =>
    invoke<void>("remove_extension_package", { sessionId, extensionId }),
  /** 删除一个用户模块，连同模块里的所有扩展一起移除。 */
  removeExtensionModule: (moduleId: string) =>
    invoke<void>("remove_extension_module", { moduleId }),
  /** 打开/聚焦工具窗口。插件会被后端拒绝。 */
  openExtensionWindow: (sessionId: string, extensionId: string) =>
    invoke<ExtensionWindowInfo>("open_extension_window", {
      sessionId,
      extensionId,
    }),
  /**
   * 统一打开入口：形态由清单的 `ui.host` 决定，调用方不能选。
   * `window` 照旧开独立窗口；`embedded` 在主窗口里登记一个运行期进程。
   */
  openExtensionTool: (sessionId: string, extensionId: string) =>
    invoke<OpenToolResult>("open_extension_tool", { sessionId, extensionId }),
  /** 标题栏「操作文档」：打开内置浏览器来显示随包说明书（深度AI 关着也能用）。 */
  openManualBrowser: (sessionId: string) =>
    invoke<EmbeddedProcessInfo>("open_manual_browser", { sessionId }),
  /** 主窗口 reload 后恢复内嵌进程列表。只返回属于主窗口的进程。 */
  listEmbeddedProcesses: () =>
    invoke<EmbeddedProcessInfo[]>("list_embedded_processes"),
  /** 关闭并移除一个内嵌进程（清登记、清待确认、回对话由界面负责）。 */
  closeEmbeddedProcess: (processId: string) =>
    invoke<void>("close_embedded_process", { processId }),
  /**
   * 终端：开一个新的 shell 标签页。
   *
   * 只有「内置的终端进程」能开，而且只能从主窗口调；模型那一侧没有对应的
   * 工具或动作，这几个命令它看不到也发不出来。
   */
  terminalOpen: (
    processId: string,
    /** 当前对话会话；后端据此决定新标签页站在项目目录还是工作目录。 */
    sessionId: string | null,
    shell: TerminalShell,
    rows: number,
    cols: number,
  ) =>
    invoke<TerminalSessionInfo>("terminal_open", {
      processId,
      sessionId,
      shell,
      rows,
      cols,
    }),
  /** 这个终端进程当前开着哪些标签页（界面 reload 后恢复用）。 */
  terminalList: (processId: string) =>
    invoke<TerminalSessionInfo[]>("terminal_list", { processId }),
  /** 用户敲进去的字节。`data` 是 base64：中间不经过任何编码猜测。 */
  terminalWrite: (processId: string, sessionId: string, data: string) =>
    invoke<void>("terminal_write", { processId, sessionId, data }),
  terminalResize: (
    processId: string,
    sessionId: string,
    rows: number,
    cols: number,
  ) =>
    invoke<void>("terminal_resize", { processId, sessionId, rows, cols }),
  /** 关掉一个标签页（连同它的整棵进程树）。 */
  terminalClose: (processId: string, sessionId: string) =>
    invoke<void>("terminal_close", { processId, sessionId }),
  /**
   * 浏览器：跟终端同一套准入——只有「内置的浏览器进程」能调，而且只能从
   * 主 webview 发起。这些命令**没有**对应的模型工具：模型驱动不了浏览器，
   * 也读不了导航/点击/输入，只有用户亲手操作。
   */
  browserTabOpen: (processId: string) =>
    invoke<BrowserTabInfo>("browser_tab_open", { processId }),
  /**
   * 这个浏览器进程当前开着哪些标签页。
   *
   * 除了主 webview 重载后的恢复，界面还靠它**轮询**：站点用 `history.pushState`
   * 换地址时 Tauri 不发任何事件，只有这里能把真实地址带回来。
   */
  browserTabList: (processId: string) =>
    invoke<BrowserTabsInfo>("browser_tab_list", { processId }),
  browserTabClose: (processId: string, tabId: string) =>
    invoke<BrowserTabsInfo>("browser_tab_close", { processId, tabId }),
  browserSetActive: (processId: string, tabId: string | null) =>
    invoke<void>("browser_set_active", { processId, tabId }),
  /**
   * 面板是不是在前台。原生子视图永远盖在 HTML 上面，所以对话框、菜单、
   * 切到别的工具时都要主动让它让位。
   */
  browserSetVisible: (processId: string, visible: boolean) =>
    invoke<void>("browser_set_visible", { processId, visible }),
  /** 把残留的原生子视图全藏起来。主 webview 重载后启动时调一次。 */
  browserHideAll: () => invoke<void>("browser_hide_all"),
  /**
   * 原生子视图的位置和尺寸，单位是 Tauri 的 logical px。
   * 传值 = CSS px × `fontZoom(fontScale)`（主 webview 被整体缩放过）。
   */
  browserSetBounds: (
    processId: string,
    x: number,
    y: number,
    width: number,
    height: number,
  ) =>
    invoke<void>("browser_set_bounds", { processId, x, y, width, height }),
  browserNavigate: (processId: string, tabId: string, url: string) =>
    invoke<BrowserTabInfo>("browser_navigate", { processId, tabId, url }),
  browserBack: (processId: string, tabId: string) =>
    invoke<BrowserTabInfo>("browser_back", { processId, tabId }),
  browserForward: (processId: string, tabId: string) =>
    invoke<BrowserTabInfo>("browser_forward", { processId, tabId }),
  browserReload: (processId: string, tabId: string) =>
    invoke<BrowserTabInfo>("browser_reload", { processId, tabId }),
  /** 用系统默认浏览器打开这一页（当前页面本身不动）。 */
  browserOpenExternal: (processId: string, tabId: string) =>
    invoke<void>("browser_open_external", { processId, tabId }),
  /** 随安装包的操作文档地址（file://）。只给主窗口用。 */
  userManualUrl: () => invoke<string>("user_manual_url"),
  listTitlebarNodes: () => invoke<TitlebarNode[]>("list_titlebar_nodes"),
  /**
   * 加标题栏节点。`kind=tool` 时后端还会再确认一次它是工具（插件拒绝），
   * 并回传这个工具原来在哪些位置——重复允许，但要让用户看到。
   */
  addTitlebarNode: (args: {
    sessionId?: string | null;
    parentId?: string | null;
    kind: "component" | "module" | "tool";
    refId: string;
    label?: string | null;
  }) =>
    invoke<TitlebarAddResult>("add_titlebar_node", {
      sessionId: args.sessionId ?? null,
      parentId: args.parentId ?? null,
      kind: args.kind,
      refId: args.refId,
      label: args.label ?? null,
    }),
  renameTitlebarNode: (id: string, label: string) =>
    invoke<TitlebarNode>("rename_titlebar_node", { id, label }),
  deleteTitlebarNode: (id: string) =>
    invoke<void>("delete_titlebar_node", { id }),
  /** `ids` 必须是这一层的完整顺序（不重不漏）。 */
  reorderTitlebarNodes: (parentId: string | null, ids: string[]) =>
    invoke<void>("reorder_titlebar_nodes", { parentId, ids }),
  /**
   * 把标题栏整体恢复成随安装包的默认布局：后端先清空现有节点再按默认文件重建。
   * 扩展包、模块和清单都不动；默认文件缺失/写坏时返回错误，现有标题栏不清空。
   */
  restoreDefaultTitlebar: () =>
    invoke<TitlebarNode[]>("restore_default_titlebar"),

  // ── 联网 ────────────────────────────────────────────────
  //
  // 联网本身没有开/关命令：那个开关是前端的许可，发消息时带过去就行。
  // 这里配**搜索/抓取服务商**和可选的**提炼模型**（见 `web/settings.rs`）。
  getWebState: () => invoke<WebState>("get_web_state"),
  /**
   * 设置提炼模型。两个都给 = 设为那一对；任一为 null/空 = 清掉。
   * 回的是改完之后的完整状态（和深度AI 那几个设置命令同一个约定）。
   */
  setWebExtract: (endpointId: string | null, model: string | null) =>
    invoke<WebState>("set_web_extract", { endpointId, model }),

  /** 换一个槽位的服务商。未配置好的服务商会拒绝，状态保持原样。 */
  setWebSource: (role: WebRole, providerId: string) =>
    invoke<WebState>("set_web_source", { role, providerId }),
  /**
   * 保存服务商的 Key / 地址。`apiKey` 和 `endpointId` 二选一：
   * 后者表示引用同厂商 AI 接入点的 Key；两个都不给 = 保留原 Key 来源。
   */
  setWebProviderConfig: (
    providerId: string,
    config: {
      apiKey?: string | null;
      baseUrl?: string | null;
      endpointId?: string | null;
      /** 自定义服务商的整份请求声明（JSON 字符串）。 */
      custom?: string | null;
    },
  ) =>
    invoke<WebState>("set_web_provider_config", {
      providerId,
      apiKey: config.apiKey ?? null,
      baseUrl: config.baseUrl ?? null,
      endpointId: config.endpointId ?? null,
      custom: config.custom ?? null,
    }),
  /** 重置配置：删掉已保存的 Key / 地址，回到未配置。不会自动改槽位绑定。 */
  resetWebProviderConfig: (providerId: string) =>
    invoke<WebState>("reset_web_provider_config", { providerId }),
  /** 真发一次请求验证配置。**会消耗服务商额度**（DeepSeek 成功才计费）。 */
  testWebProvider: (providerId: string, role: WebRole) =>
    invoke<string>("test_web_provider", { providerId, role }),

  // ── 图像 / 视频 / 语音 / 文字识别模型 ───────────────────
  //
  // 和提炼模型一样：这里只选模型。真正生成是对话模型调内置工具，前端没有
  // 「点一下生成」的命令。语音和文字识别的云端提供方是宿主级的：选了这里，
  // 云端语音 / 云端识别才出现在各自的设置里。
  getMediaState: () => invoke<MediaState>("get_media_state"),
  /**
   * 设置图像、视频、语音或文字识别模型。两个都给 = 设为那一对；任一为
   * null/空 = 清掉。回的是改完之后的完整状态（几类一起回）。
   *
   * `verified` 只对语音识别 / 配音 / 文字识别有意义：手动填的名字不在接入点
   * 模型列表里时传 false，设置页会标「未验证」。缺省按已验证处理。
   */
  setMediaModel: (
    role: MediaRole,
    endpointId: string | null,
    model: string | null,
    verified?: boolean,
  ) =>
    invoke<MediaState>("set_media_model", {
      role,
      endpointId,
      model,
      verified: verified ?? null,
    }),
  /**
   * 语音转写的接口协议（自动 / OpenAI 兼容 / DashScope 原生）。
   * 和模型配置分开存：清掉模型不会忘掉协议。
   */
  setAudioAsrProtocol: (protocol: AsrProtocol) =>
    invoke<MediaState>("set_audio_asr_protocol", { protocol }),
  /** 配音的接口协议。和语音识别的协议分开存。 */
  setSpeechProtocol: (protocol: AsrProtocol) =>
    invoke<MediaState>("set_speech_protocol", { protocol }),
  /** 配音卡片完整状态：云端 + 本地配音插件、当前音色配置、解析结果和警告。 */
  getSpeechState: (sessionId: string | null) =>
    invoke<SpeechState>("get_speech_state", { sessionId }),
  /** 记住提供方偏好（选提供方自带音色时前端自动切过去）：不改当前音色。 */
  speechSetProvider: (sessionId: string | null, provider: string | null) =>
    invoke<SpeechState>("speech_set_provider", { sessionId, provider }),
  /** 保存当前音色（跟随提供方的 Auto，或固定到「其他」里的某条 Saved）。 */
  speechSetCurrent: (sessionId: string | null, current: CurrentVoice) =>
    invoke<SpeechState>("speech_set_current", { sessionId, current }),
  /** 在「其他」里新增或改一条角色音色；`id` 有值 = 改已有条目。 */
  speechSaveVoice: (
    sessionId: string | null,
    id: string | null,
    provider: string,
    label: string,
    voice: string,
  ) =>
    invoke<SpeechState>("speech_save_voice", {
      sessionId,
      id,
      provider,
      label,
      voice,
    }),
  /** 从「其他」里移除一条；当前音色正固定到它时自动回到自动模式。 */
  speechRemoveVoice: (sessionId: string | null, id: string) =>
    invoke<SpeechState>("speech_remove_voice", { sessionId, id }),
  /** 重新检查本地配音插件并释放已载入的引擎。 */
  speechRescan: (sessionId: string | null) =>
    invoke<SpeechState>("speech_rescan", { sessionId }),
  /** 给本地配音插件导入克隆音色（参考音频复制进插件包 `voices/`）。 */
  speechCloneVoice: (
    sessionId: string | null,
    provider: string,
    label: string,
    path: string,
  ) =>
    invoke<SpeechState>("speech_clone_voice", {
      sessionId,
      provider,
      label,
      path,
    }),
  /** 改一条克隆音色的显示名（内置音色不能改）。 */
  speechRenameClonedVoice: (
    sessionId: string | null,
    provider: string,
    voice: string,
    label: string,
  ) =>
    invoke<SpeechState>("speech_rename_cloned_voice", {
      sessionId,
      provider,
      voice,
      label,
    }),
  /** 删一条克隆音色（内置音色不能删）。 */
  speechDeleteClonedVoice: (
    sessionId: string | null,
    provider: string,
    voice: string,
  ) =>
    invoke<SpeechState>("speech_delete_cloned_voice", {
      sessionId,
      provider,
      voice,
    }),
  /**
   * 配音卡片上的「试听」：用和正式生成相同的当前音色解析合成固定试听句。
   * **云端会带着接入点的 Key 发到服务商**，只在用户点按钮时调用；不落盘。
   */
  previewSpeech: (sessionId: string | null) =>
    invoke<SpeechPreview>("preview_speech", { sessionId }),
  /**
   * 「媒体保存位置」的当前值和内置默认位置。只给设置页看，别的界面不读。
   */
  getMediaRoot: () => invoke<MediaRootState>("get_media_root"),
  /**
   * 保存媒体保存位置。`null` / 空串 = 恢复内置默认。
   * 只验证「能不能建、能不能写」，**不搬旧文件**：老文件继续能看能删，
   * 新生成的文件从下一次开始走新位置。
   */
  setMediaRoot: (path: string | null) =>
    invoke<MediaRootState>("set_media_root", { path }),

  // ── 外观（扩展工具留的口子）─────────────────────────────
  /**
   * 读当前应用的外观。没装或没有应用时 `active=false`。
   * 扩展工具通过 `kivai.appearance.*` 走另一组命令（`extension_ui_appearance_*`），
   * 这一对只给主窗口用。
   */
  appearanceGet: () => invoke<AppearanceState>("appearance_get"),
  /** 设置页的「恢复默认」。 */
  appearanceReset: () => invoke<void>("appearance_reset"),

  // ── 语音输入 ────────────────────────────────────────────
  //
  // 录音只进内存、不落盘；本地引擎来自用户自己装的普通语音插件，云端来自
  // AI模型页配的语音模型。状态里 `available=false` 是正常态（开关关着/没配
  // 模型/没授权），不是错误。真实状态由后端 `voice:state` 事件推，这里只是
  // 首帧和兜底刷新。
  voiceStatus: (sessionId: string | null) =>
    invoke<VoiceStatus>("voice_status", { sessionId }),
  /** 重新扫一遍插件（装完包、授权、开关之后刷状态用）。 */
  voiceRescan: (sessionId: string | null) =>
    invoke<VoiceStatus>("voice_rescan", { sessionId }),
  /** 主开关。关掉时会顺手取消正在进行的录音。 */
  voiceSetEnabled: (sessionId: string | null, enabled: boolean) =>
    invoke<VoiceStatus>("voice_set_enabled", { sessionId, enabled }),
  /** 记住显式选择的提供方；传 null = 恢复「自动挑一个」（本地优先）。 */
  voiceSelectProvider: (sessionId: string | null, providerId: string | null) =>
    invoke<VoiceStatus>("voice_select_provider", { sessionId, providerId }),
  /** 点话筒开始录音。返回的新状态里 `phase="recording"`。 */
  voiceStart: (sessionId: string | null) =>
    invoke<VoiceStatus>("voice_start", { sessionId }),
  /**
   * 再点一次话筒：停止采集并**同步**识别。整段识别完才返回，同时后端会发
   * `voice:transcript` 事件。文字不会自动发送。
   */
  voiceStop: (sessionId: string | null) =>
    invoke<VoiceTranscript>("voice_stop", { sessionId }),
  /** 放弃这一段：不识别、不出文字。 */
  voiceCancel: (sessionId: string | null) =>
    invoke<VoiceStatus>("voice_cancel", { sessionId }),
  /**
   * 「测试」云端语音：拿一段内置短语音走一遍真实链路，验证接入点 + 模型 + 协议
   * 配得对不对，顺便返回识别文字。会带接入点存的 Key 发一次真实请求，只在用户
   * 主动点按钮时调用。
   */
  voiceTestCloud: () => invoke<VoiceCloudTest>("voice_test_cloud"),

  // ── 文字识别（OCR） ─────────────────────────────────────
  //
  // 本机 + 云端两种提供方（没有总开关：配了哪个就用哪个）。附件命令没有
  // 会话 id，所以这一组也不带：本机识别包一律在全局扩展目录里找。没有可用
  // 提供方是正常态，不是错误。
  ocrStatus: () => invoke<OcrStatus>("ocr_status"),
  /** 重新扫插件并丢掉已载入的本机模型（换模型文件后用它）。 */
  ocrRescan: () => invoke<OcrStatus>("ocr_rescan"),
  /** 记住显式选择的识别提供方；传 null = 恢复「自动挑第一个可用的」。 */
  ocrSelectProvider: (providerId: string | null) =>
    invoke<OcrStatus>("ocr_select_provider", { providerId }),
  /**
   * 设置页的「测试识别」：用户亲手挑一张图，用当前识别提供方识别一次。
   * 路径来自本机文件选择器，所以不查工作目录；结果只回设置页，不交给模型。
   * 云端提供方会把这张图发到接入点。
   */
  ocrTestImage: (path: string) =>
    invoke<OcrTestResult>("ocr_test_image", { path }),

  // ── 小对话浮窗 ──────────────────────────────────────────
  /** 打开（或聚焦）小对话浮窗并显示这条会话；同时只有一个。 */
  openChatFloat: (sessionId: string) =>
    invoke<void>("open_chat_float", { sessionId }),
  /** 浮窗上的「在主窗口中打开」：关掉浮窗，把主窗口叫回来并切到这条会话。 */
  closeFloatToMain: (sessionId: string | null) =>
    invoke<void>("close_float_to_main", { sessionId }),
  /** 浮窗上的「退出对话浮窗」：只关浮窗，不打开/聚焦主窗口，也不切主窗口会话。 */
  closeChatFloat: () => invoke<void>("close_chat_float"),

  // ── 其他 ────────────────────────────────────────────────
  appInfo: () => invoke<AppInfo>("app_info"),
  /**
   * **真正退出进程**。窗口右上角的 ❌ 不走这里——那个只是把窗口藏到托盘，
   * 后端在 `CloseRequested` 里拦下了。只有标题栏/托盘菜单里的「退出 Kivai」
   * 才调这条命令。
   */
  quitApp: () => invoke<void>("quit_app"),
};

/** 把任何拒绝值转成一句能显示的话。 */
export function errText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return String(e);
}

/** 消息列表转成 markdown 文本，用于「复制整段对话」。 */
export function transcriptOf(messages: Message[]): string {
  return messages
    .map((m) => (m.role === "user" ? `> ${m.content}` : m.content))
    .join("\n\n");
}
