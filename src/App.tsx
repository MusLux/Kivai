import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { SetStateAction } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { listen } from "@tauri-apps/api/event";
import { Sidebar, type SessionStatus } from "./components/Sidebar";
import { AgentSidebar } from "./components/AgentSidebar";
import { AgentSettingsPanel } from "./components/AgentSettingsPanel";
import { SkillAutomationPanel } from "./components/SkillAutomationPanel";
import { SkillEditorPanel } from "./components/SkillEditorPanel";
import { ArchivedSkillPanel } from "./components/ArchivedSkillPanel";
import { SkillsSidebar, skillKey } from "./components/SkillsSidebar";
import { SkillImportDialog } from "./components/SkillImportDialog";
import { ProjectAgentsDialog } from "./components/ProjectAgentsDialog";
import { Toolbar } from "./components/Toolbar";
import { ChatStream, type PlanAsk } from "./components/ChatStream";
import {
  EllipsisBoldIcon,
  FloatWindowIcon,
  NewSessionIcon,
  PencilIcon,
  PinIcon,
  PinOffIcon,
  StopIcon,
  SubagentsIcon,
  TrashIcon,
  XIcon,
} from "./components/icons";
import { PopMenu, PopMenuItem } from "./components/PopMenu";
import { Composer, SLASH_COMMANDS } from "./components/Composer";
import type { ComposerHandle } from "./components/Composer";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { ExtensionPanel } from "./components/ExtensionPanel";
import { ToolViewHost } from "./components/ToolViewHost";
import { TitlebarManagerDialog } from "./components/TitlebarManagerDialog";
import { MemoryPanel } from "./components/MemoryPanel";
import { Notice, type NoticeData } from "./components/Notice";
import { StatusLine, type StatusItem, type StatusKind } from "./components/StatusLine";
import { ErrorCard } from "./components/ErrorCard";
import { OutboxBar, type QueuedDraft } from "./components/OutboxBar";
import { OutputPanel } from "./components/OutputPanel";
import { PaneResizer } from "./components/PaneResizer";
import { CapabilityDialog } from "./components/CapabilityDialog";
import { McpApprovalDialog } from "./components/McpApprovalDialog";
import type { McpPreviewData } from "./components/McpApprovalDialog";
import { PermissionDialog } from "./components/PermissionDialog";
import { PolicyDialog } from "./components/PolicyDialog";
import {
  ProjectConfirmDialog,
  ProjectDialog,
} from "./components/ProjectDialogs";
import type { ProjectDialogState } from "./components/ProjectDialogs";
import {
  ProjectRenameDialog,
  SessionDeleteDialog,
  SessionRenameDialog,
} from "./components/SessionDialogs";
import { SettingsDialog, type SectionId } from "./components/SettingsDialog";
import { StatusBar } from "./components/StatusBar";
import {
  TaskBoardPanel,
  type BoardRunStatus,
} from "./components/TaskBoardPanel";
import { TitleBar } from "./components/TitleBar";
import { TooltipLayer } from "./components/Tooltip";
import { AboutDialog } from "./components/AboutDialog";
import { FeedbackDialog } from "./components/FeedbackDialog";
import { UpdateDialog } from "./components/UpdateDialog";
import { api, errText, newOpId } from "./lib/ipc";
import { applyAppearance } from "./lib/appearance";
import {
  SHORTCUT_DEFS,
  bindingFromEvent,
  fontZoom,
  readFontScale,
  readShortcuts,
  readThemeMode,
  writeFontScale,
  writeShortcuts,
  writeThemeMode,
} from "./lib/preferences";
import type {
  FontScale,
  ShortcutId,
  ShortcutMap,
  ThemeMode,
} from "./lib/preferences";
import type {
  AppearancePreviewSettings,
  ConfirmPreview,
} from "./lib/extension-bridge";
import { needsComputer } from "./lib/needsComputer";
import {
  applyEvent,
  makePendingMessage,
  type ConfirmAsk,
  type TurnMarks,
} from "./lib/streamEvents";
import {
  EV_AUTO_APPROVE,
  EV_DEEP_CHANGED,
  EV_FLOAT_CLOSED,
  EV_FLOAT_SESSION,
  EV_PROJECTS_CHANGED,
  EV_SESSION_MODEL,
  EV_SESSION_OP,
  EV_SESSION_OP_RESULT,
  EV_SESSIONS_CHANGED,
  EV_THEME_CHANGED,
  EV_TURN_ABORT,
  EV_TURN_END,
  EV_TURN_EVENT,
  EV_TURN_START,
  EV_VOICE_CHANGED,
  FLOAT_LABEL,
  MAIN_LABEL,
  emitBridge,
  getVoiceOwner,
  onBridge,
  setVoiceOwner,
  type AutoApprovePayload,
  type FloatSessionPayload,
  type OriginPayload,
  type SessionModelPayload,
  type SessionOpPayload,
  type SessionOpResultPayload,
  type SessionsChangedPayload,
  type ThemeChangedPayload,
  type TurnAbortPayload,
  type TurnEndPayload,
  type TurnEventPayload,
  type TurnStartPayload,
} from "./lib/chatBridge";
import {
  filterDrafts,
  filterSkills,
  isScopeSelected,
  readSkillFilter,
} from "./lib/skill-filter";
import type { AutomationView, SkillFilter } from "./lib/skill-filter";
import { readSkillPins } from "./lib/skill-pins";
import { approxTokens, estimateMessageTokens } from "./lib/tokens";
import {
  AUTO_COLLAPSE_AT,
  AUTO_EXPAND_AT,
  LEFT_DEFAULT,
  LEFT_MAX,
  LEFT_MIN,
  MAIN_MIN,
  RIGHT_DEFAULT,
  RIGHT_MAX,
  RIGHT_MIN,
  TOOLBAR_WIDTH,
  clampWidth,
  readWidth,
  useViewportWidth,
} from "./lib/paneWidth";
import { DEFAULT_CONTEXT_LENGTH } from "./types";
import type {
  AppearanceState,
  AppInfo,
  AttachmentArg,
  CleanupDigest,
  DailyRetention,
  DeepState,
  EmbeddedProcessInfo,
  Endpoint,
  ExtensionKind,
  ExtensionList,
  ExtensionPackageInspection,
  GenStats,
  Level2EntryRef,
  LinkedPackageInfo,
  Memory,
  MemoryDigest,
  Message,
  OutputItem,
  PendingMessage,
  PermissionMode,
  PlanSummary,
  PlanView,
  PolicyState,
  Project,
  RelayTask,
  Session,
  CompactionBoundary,
  SessionSummary,
  ArchivedSkillDetail,
  ArchivedSkillListItem,
  SkillDetail,
  SkillDraftDetail,
  SkillDraftListItem,
  SkillImportReport,
  SkillListItem,
  SkillOrigin,
  SkillSaveFields,
  StreamEvent,
  StreamItem,
  Subagent,
  ThinkingLevel,
  SubagentDraft,
  SubagentRun,
  SubagentToolCatalog,
  OcrStatus,
  TitlebarNode,
  Verdict,
  VoicePartial,
  VoiceStatus,
  VoiceTranscript,
} from "./types";

const PICK_KEY = "kivai.lastModel";
/**
 * 联网开关。**默认关**——用户自己打开之后才联网。
 *
 * 键名带 v2 是有意的：旧版本默认开，而且首帧就把 `"on"` 写进了 `kivai.webOn`，
 * 所以老用户即使从没碰过开关，库里的值也是「开」。换个键，新默认才对所有人生效。
 */
const WEB_KEY = "kivai.webOn.v2";

/** 左右两栏拖出来的宽度。和主题一样属于「这辆车的偏好」，换个会话还该是那样。 */
const LEFT_W_KEY = "kivai.leftWidth";
const RIGHT_W_KEY = "kivai.rightWidth";

/**
 * 界面提示。`kind` 决定样式和要不要叉；`sticky` 把「需要用户照做」的信息类
 * 提示也留住（见 `Notice`）。
 */
type Banner = NoticeData;

/** 内嵌工具发来的一个动作确认，排队等用户答复。 */
interface ExtensionConfirmRequest {
  processId: string;
  toolName: string;
  preview: ConfirmPreview;
  resolve: (allowed: boolean) => void;
}


function loadPick(): { endpointId: string; model: string } | null {
  try {
    const raw = localStorage.getItem(PICK_KEY);
    if (!raw) return null;
    const v = JSON.parse(raw);
    return v?.endpointId && v?.model ? v : null;
  } catch {
    // 存的东西坏了就当没存过，别让它把启动流程带崩
    return null;
  }
}

/**
 * AI 交互区里显示的「一屏东西」：哪条会话 + 有没有内嵌工具盖在上面 +
 * 有没有盖着子 Agent 设置（全局定义之后它不再依赖当前项目，可以独立成一屏）。
 *
 * 标题栏的上一/下一视图按它比：只换工具、只换会话、只换正在编辑的子 Agent
 * 都是一次视图切换；右侧面板、对话框、独立工具窗口不进这个类型。
 */
/** 左栏当前是哪个模块的面孔。历史恢复时据此摆左栏（用户 2026-12-11 定）。 */
type ModuleFace = "session" | "skills" | "agents";

type MainView = {
  sessionId: string | null;
  toolId: string | null;
  /** `null` = 没盖子 Agent 设置；`{ id: null }` = 新建草稿（还没落库）。 */
  agent: { id: string | null } | null;
  /** `null` = 没盖技能编辑器；其余是主区那一屏在编辑什么。 */
  skill?: SkillView | null;
  /**
   * 这一屏的左栏面孔。主区是技能/子 Agent 屏时可由 `skill`/`agent` 推出，
   * 推不出来的是「编辑器返回后的对话」和「工具窗口」——它们不改左栏面孔，
   * 所以必须显式记。旧记录没有这一项时按主区那一屏推，默认会话。
   */
  face?: ModuleFace;
};

/**
 * 技能编辑器的一屏。身份是「项目 + 来源 + 目录名」：显示名可以重名，目录名
 * 是技能真正的身份（和 Rust 侧 `skills::find_exact` 一致）；管理侧栏跨项目
 * 列出技能之后，`projectId` 也必须进身份，否则两个项目里的同名技能会串。
 * 全局技能的 `projectId` / `projectName` 都是 `null`。
 */
type SkillView =
  | {
      kind: "edit";
      projectId: string | null;
      projectName: string | null;
      origin: SkillOrigin;
      dirName: string;
    }
  | {
      kind: "draft";
      projectId: string | null;
      projectName: string | null;
      origin: SkillOrigin;
      dirName: string;
    }
  /**
   * 左栏点进来的归档记录。身份是「项目 + 来源 + 归档目录名」：目录名带时间戳
   * 后缀，同一技能的多次归档互不相同。只读，恢复/删除由这一屏的图标触发。
   */
  | {
      kind: "archived";
      projectId: string | null;
      projectName: string | null;
      origin: SkillOrigin;
      archiveName: string;
    }
  /**
   * 新建技能页（2026-12-11 定）。`projectId` 是默认落点，`null` = 全局；
   * 页面上还能改作用域（全局 / 任意在建项目），和编辑器同一套表单。
   */
  | {
      kind: "new";
      projectId: string | null;
      projectName: string | null;
    }
  /** 主区盖着的自动化设置面板。几块共用一屏框架，靠 `view` 区分。 */
  | { kind: "automation"; view: AutomationView };

/** 后端 `subagent-finished` / `subagent-continued` 事件的负载。 */
type SubagentFinishedEvent = {
  sessionId: string;
  name: string;
  ok: boolean;
  cancelled: boolean;
  error?: string;
};
type SubagentContinuedEvent = {
  sessionId: string;
  status: "continuing" | "done" | "failed" | "cancelled" | "skipped";
  reason?: string;
};
/** 后台运行表变了（刚派出去、刚结束）。 */
type SubagentRunsChangedEvent = { sessionId: string };

export default function App() {
  const [endpoints, setEndpoints] = useState<Endpoint[]>([]);
  const [info, setInfo] = useState<AppInfo | null>(null);
  const [sessions, setSessions] = useState<Session[]>([]);
  /**
   * 启动加载完没有。会话列表在启动时先是空的，不能把「空」当成「项目区外
   * 一条会话都没有」去补兜底会话，否则每次启动都会多建一条。
   */
  const [booted, setBooted] = useState(false);
  const [currentId, setCurrentId] = useState<string | null>(null);
  /**
   * 当前打开的会话本身。
   *
   * 不能只靠 `sessions.find`：归档项目的会话**不在**正常列表里（`list_sessions`
   * 会滤掉），从项目树里点开归档项目时它只存在于 `load_session` 的返回里。标题、
   * 所属项目、当前模型都从这里取。
   */
  const [currentSession, setCurrentSession] = useState<Session | null>(null);
  /** 当前这条会话是不是归档项目的只读记录（由 `load_session` 现算）。 */
  const [currentArchived, setCurrentArchived] = useState(false);
  const [messages, setMessages] = useState<Message[]>([]);
  /** 当前会话的压缩摘要（水位线在 `messages` 里找）。没有就是 null。 */
  const [sessionSummary, setSessionSummary] = useState<SessionSummary | null>(null);
  /**
   * 当前会话时间线上的全部压缩边界（每次压缩一条，只追加）。界面按
   * `anchorMessageId` 把分隔线画在对应消息下面，和历史里那份当时的摘要一起展示。
   */
  const [compactions, setCompactions] = useState<CompactionBoundary[]>([]);
  /**
   * 按会话的运行态。并行开着时各会话互不影响；关着时渲染层把它们并成「全局忙」，
   * 和并行功能出现以前完全一样。
   *
   * 值只在本轮存在：`send()` 开始写、`finally` 删；删除/清空会话时一起收掉。
   */
  const [compactingBySession, setCompactingBySession] = useState<
    Record<string, boolean>
  >({});
  const [pendingBySession, setPendingBySession] = useState<
    Record<string, PendingMessage>
  >({});
  const [busySessions, setBusySessions] = useState<Record<string, boolean>>({});
  /** 排队中前面还有几轮。收到第一段流之后清掉。 */
  const [queuedAheadBySession, setQueuedAheadBySession] = useState<
    Record<string, number>
  >({});
  /**
   * 生成中按回车排进来的「待发」消息，按会话存。
   *
   * 只活在内存里：切会话保留，删会话/清空时收掉，
   * 重启就没了。当前这一轮正常结束后由 App 逐条用 `send()` 发出。
   */
  const [outboxBySession, setOutboxBySession] = useState<
    Record<string, QueuedDraft[]>
  >({});
  /** `outboxBySession` 的同步镜像：入队/出队要赶在重渲染之前读到最新值。 */
  const outboxRef = useRef<Record<string, QueuedDraft[]>>({});
  /**
   * 一次正常结束后，`pumpingRef` 的清除发生在 `send()` 整个收尾之后，
   * 单靠清 ref 不会触发重渲染。用它踢一下自动发送的 effect，接着发下一条。
   */
  const [outboxNudge, setOutboxNudge] = useState(0);
  /** 失败/停止后暂停自动发送的会话（主要是并行时的后台会话）。 */
  const pausedRef = useRef<Record<string, boolean>>({});
  /** 正在自动发送的会话：同一会话同时只能有一个泵在跑。 */
  const pumpingRef = useRef<Set<string>>(new Set());
  /**
   * 每条会话「这一轮还在收尾」的 Promise。
   *
   * 收尾 = 放开输入框之后、`finally` 里重读库里的真实消息、收掉流式气泡、
   * 失败时取回待发队列。新一轮 `send()` 必须先等它（见 `send` 开头）：不然
   * 排队自动发送（或用户在空当里手快发的下一句）会赶在重读之前开跑，`finally`
   * 的重读因为「不是最新一轮」被跳过，上一轮的回答就从界面上消失，要等这一轮
   * 结束重读才回来。
   */
  const settleRef = useRef<Record<string, Promise<void>>>({});
  const [lastStats, setLastStats] = useState<GenStats | null>(null);

  const [lastPick, setLastPick] = useState(loadPick);
  const [bootError, setBootError] = useState<string | null>(null);

  /**
   * 输入框上方的临时状态行：压缩、子 Agent、回执、语音、操作引导。
   * 单槽——新的一条直接替换旧的。
   */
  const [transient, setTransient] = useState<StatusItem | null>(null);
  /** 输入框上方的操作失败卡片（不落进对话的那种）。单槽，不自动消失。 */
  const [errorToast, setErrorToast] = useState<{ id: number; text: string } | null>(
    null,
  );
  /** 两类提示共用的递增号：定时器靠它判断自己清的是不是同一条。 */
  const noticeSeq = useRef(0);

  /** 换一条状态。 */
  function putStatus(draft: Omit<StatusItem, "id">) {
    const id = ++noticeSeq.current;
    setTransient({ ...draft, id });
  }

  /** 回执/状态：几秒后自己消失。 */
  function flash(
    text: string,
    opts?: { kind?: StatusKind; tone?: StatusItem["tone"]; ttlMs?: number },
  ) {
    putStatus({
      kind: opts?.kind ?? "receipt",
      text,
      tone: opts?.tone ?? "neutral",
      ttlMs: opts?.ttlMs ?? 3500,
    });
  }

  /** 需要用户照做的说明：常驻，直到发送/切会话/点叉/执行动作。 */
  function hint(
    text: string,
    opts?: { tone?: StatusItem["tone"]; action?: StatusItem["action"] },
  ) {
    putStatus({
      kind: "hint",
      text,
      tone: opts?.tone ?? "neutral",
      action: opts?.action,
    });
  }

  /** 不落进对话的操作失败：输入框上方一张卡片，等用户叉掉。 */
  function showError(text: string) {
    setErrorToast({ id: ++noticeSeq.current, text });
  }

  function clearStatus() {
    setTransient(null);
  }

  function clearNotices() {
    setTransient(null);
    setErrorToast(null);
  }

  // 回执/状态到点自己消失。按 id 比对，别把后来新出现的那条清掉。
  useEffect(() => {
    if (!transient?.ttlMs) return;
    const { id, ttlMs } = transient;
    const timer = window.setTimeout(() => {
      setTransient((s) => (s?.id === id ? null : s));
    }, ttlMs);
    return () => window.clearTimeout(timer);
  }, [transient]);

  /**
   * 功能界面自己的提示。来源决定挂在哪：技能、子 Agent、记忆、产出、扩展、
   * 项目和工具各管各的，不再统一挤到对话底下的全局横幅里。
   */
  const [skillNotice, setSkillNotice] = useState<Banner | null>(null);
  /** 技能导入窗口开着没有；导入本身由窗口自己调后端。 */
  const [skillImportOpen, setSkillImportOpen] = useState(false);
  const [agentNotice, setAgentNotice] = useState<Banner | null>(null);
  const [memoryNotice, setMemoryNotice] = useState<Banner | null>(null);
  const [outputNotice, setOutputNotice] = useState<Banner | null>(null);
  const [extensionNotice, setExtensionNotice] = useState<Banner | null>(null);
  const [projectNotice, setProjectNotice] = useState<Banner | null>(null);
  const [toolNotice, setToolNotice] = useState<Banner | null>(null);

  /**
   * 每条会话正挂着等用户回答的确认框（`toolConfirm`）。
   *
   * 并行时可能同时有几条会话各等一个；界面上只画**当前会话**那一个，别的会话
   * 在侧栏亮橙点。后端正等哪个，点进去才弹哪个。
   */
  const [confirmBySession, setConfirmBySession] = useState<
    Record<string, ConfirmAsk>
  >({});

  /**
   * 每条会话这一轮用户点了「本轮全部允许」没有。
   *
   * 真正的判据在后端（`AppState` 里按会话存的旗标）——这里只用于状态栏那个
   * **可以收回**的徽标。并行时 A 会话点过不能给 B 会话也画上。收回走
   * `revokeAutoApprove(sessionId)`，成功之后才收掉徽标。
   */
  const [autoApproveBySession, setAutoApproveBySession] = useState<
    Record<string, boolean>
  >({});

  const [settingsOpen, setSettingsOpen] = useState(false);
  /**
   * 设置从哪一页打开。默认通用设置；首启动没接入点、以及首屏「配置模型」在
   * 没有任何接入点时，直接落在 AI模型 页——那条路的目的就是新增接入点，
   * 进去再让用户自己找一次模块是白走一步。模型本身已经在输入框旁按会话选。
   */
  const [settingsSection, setSettingsSection] = useState<SectionId>("general");
  /**
   * 打开后要不要直接滚到「工作目录」那一块。首屏的「添加工作目录」用；
   * 别的入口一律传 false 清掉，免得进去停在上次的位置。
   */
  const [settingsFocusWorkspace, setSettingsFocusWorkspace] = useState(false);
  function openSettings(section: SectionId = "general", focusWorkspace = false) {
    setSettingsSection(section);
    setSettingsFocusWorkspace(focusWorkspace);
    setSettingsOpen(true);
    // 模型配置文件是唯一事实来源：每次进「模型」页都重读一遍，
    // 用户手改 `models.yml` 后不用重启就能生效。
    if (section === "models") {
      void api
        .reloadModelConfig()
        .then(setEndpoints)
        .catch((e) => showError(errText(e)));
    }
  }
  const [memoryOpen, setMemoryOpen] = useState(false);
  /**
   * 产出面板。**全局一张列表**，不分会话。
   *
   * 入口在侧栏里**一直显示**：产出属于基础功能，看不看得见只跟深度AI 开关有关
   * （它压根不看那个开关），没设工作目录不是藏入口的理由。登记产出要工作目录，
   * 那件事在用到的时候由工具层提示。记录本身不跟着任何开关删。
   */
  const [outputsOpen, setOutputsOpen] = useState(false);
  const [outputs, setOutputs] = useState<OutputItem[]>([]);

  /**
   * 任务看板：所有项目 + 基础会话的计划总览（用户 2026-11-22 定的）。
   *
   * 和记忆/产出/扩展共用右侧那一栏（四选一）。它只看摘要，详细步骤仍然走
   * 状态栏计划条的浮层——两处分工不重叠。
   */
  const [boardOpen, setBoardOpen] = useState(false);
  const [boardNotice, setBoardNotice] = useState<Banner | null>(null);

  /**
   * 扩展管理器。和记忆/产出/任务看板共用右侧那一栏，四选一。
   *
   * 列表按**当前会话**解析：项目目录里的扩展只有那个项目的会话看得见，所以
   * 换会话时这里要重读（见下面那个 effect）。标题栏引用树是全局的，启动时读一次，
   * 改完再读；它不属于哪条会话。
   */
  const [extensionsOpen, setExtensionsOpen] = useState(false);
  /** 加一就让扩展面板边框闪一下；只给标题栏「工具与插件」用。 */
  const [extensionsFlash, setExtensionsFlash] = useState(0);
  const [extensions, setExtensions] = useState<ExtensionList | null>(null);
  const [titlebar, setTitlebar] = useState<TitlebarNode[]>([]);
  /**
   * 确认策略的全局状态：哪几档正在被放行、有没有全局暂停。状态栏徽标用。
   *
   * 它**不按会话分**——同一档在哪个会话里都一样；但「哪些插件开着」是按会话
   * 解析出来再算的，所以换会话时也要重读一次。
   */
  const [policy, setPolicy] = useState<PolicyState | null>(null);
  /** 正在授权/调整的确认策略插件 id；`null` 表示授权框关着。 */
  const [policyEditor, setPolicyEditor] = useState<string | null>(null);
  /**
   * MCP 提示词选择框开着没有。
   *
   * 框本身由 Composer 渲染（插入文本要用它私有的正文和光标），这里只记开关，
   * 好让它参与 `anyDialog`——否则框开着时全局快捷键还会照常生效。
   */
  const [promptPickerOpen, setPromptPickerOpen] = useState(false);

  /**
   * 语音输入。`null` = 还没读到（按不可用画）。
   *
   * 真正的状态在后端：可用性由「深度AI 开着 + 语音插件开着 + 授权过 + 模型文件
   * 还在」共同决定，前端不自己拼判据。识别结果只插进输入框，**不自动发送**。
   * 录音在内存里，不落盘。
   */
  const [voice, setVoice] = useState<VoiceStatus | null>(null);

  /**
   * 本地文字识别（OCR）。`null` = 还没读到。
   *
   * 和语音不同的是：这里没有云端提供方，也没有会话维度——附件命令本身不带
   * session id，识别包一律在全局扩展目录里找。开关和模型选择分在两页
   * （通用设置 / 模型），这里只管把后端状态拿给两个地方画。
   */
  const [ocr, setOcr] = useState<OcrStatus | null>(null);
  /** 往输入框里放识别结果的句柄（Composer 内部管正文和光标）。 */
  const composerRef = useRef<ComposerHandle>(null);
  /**
   * 当前这轮录音的序号。临时结果的 `recordingId` 对不上就是上一轮的残余，
   * 直接丢——否则刚开下一轮时可能被上一轮的文字盖一下。
   */
  const voiceRecordingRef = useRef(0);

  /**
   * 正在授权能力的扩展。`then` 记住用户原本想做什么：授权成功后按原意图
   * 重试一次（打开工具 / 打开插件开关），不用用户再点一遍。
   */
  const [capabilityEditor, setCapabilityEditor] = useState<{
    extensionId: string;
    then?: "open" | "enable";
  } | null>(null);
  /**
   * 本地 MCP 插件的「它会启动什么」确认框。装包前和第一次打开开关前各一次。
   *
   * `resolve` 让调用方**等**用户答复：装包那一路取消时要返回「没装」，
   * 面板才不会照样弹「已添加」。
   */
  const [mcpPrompt, setMcpPrompt] = useState<{
    title: string;
    intro: string;
    confirmLabel: string;
    preview: McpPreviewData;
    resolve: (ok: boolean) => void;
  } | null>(null);
  /**
   * 「确认启用完全权限？」框开着没有。
   *
   * 和 `policyEditor` 那类不一样：它不读任何数据、也没有中间状态，只等一次
   * 勾选 + 确认。真正写库的是后端 `setPermissionMode("full")`，那里还会
   * 再核一次深度AI 开着没有。
   */
  const [permissionConfirm, setPermissionConfirm] = useState(false);

  /**
   * 主窗口里正在运行的内嵌工具进程。独立窗口工具不在这张表里。
   *
   * 只有运行期语义：不落库、重启不恢复；`processes` 只是后端的镜像，
   * 每次 `extension-hosts-changed` 或命令返回都以后端为准重新对齐。
   */
  const [processes, setProcesses] = useState<EmbeddedProcessInfo[]>([]);
  /** 主区域显示哪个内嵌进程；`null` = 对话。 */
  const [activeToolId, setActiveToolId] = useState<string | null>(null);
  /**
   * 标题栏「上一视图 / 下一视图」的两格历史：`[上一视图, 当前视图]`。
   *
   * 只记 AI 交互区里的内容（会话 + 内嵌工具视图）；右侧面板、对话框、独立
   * 工具窗口都不算。**只留一层**：每次用户切换视图都覆盖成「从哪来、到哪去」，
   * 不叠成浏览器的长历史；后退/前进就在这两格之间翻。
   */
  const [viewNav, setViewNav] = useState<{
    views: [MainView, MainView];
    index: 0 | 1;
  }>({
    views: [
      { sessionId: null, toolId: null, agent: null },
      { sessionId: null, toolId: null, agent: null },
    ],
    index: 0,
  });
  /**
   * 渲染后同步的当前视图。异步流程（切会话加载完再记历史）要在改动状态前
   * 读它当「上一视图」；直接从闭包里读 `currentId`/`activeToolId` 会拿到
   * 本次改动前的旧值，反而不对。
   */
  const currentViewRef = useRef<MainView>({
    sessionId: null,
    toolId: null,
    agent: null,
  });
  /**
   * 运行期「落点」记忆（用户 2026-12-11 定）：技能、子 Agent 两个模块各自
   * 记住上次打开的那一屏，切走再切回来回到原处。
   *
   * **只在内存里**：程序退出后不持久化，重开只落在会话上（技能/子 Agent 的
   * 落点由 `enterSkillsModule` / `enterAgentsModule` 重新挑：记忆没了就取
   * 左栏筛选后的第一个，再没有就开新建页）。会话模块的落点就是当前会话，
   * 它本来就持久化。
   */
  const skillLandingRef = useRef<SkillView | null>(null);
  const agentLandingRef = useRef<{ id: string | null } | null>(null);
  /** 上一/下一视图正在切会话：防止连点叠出两次加载。 */
  const navigatingView = useRef(false);
  /** 同一时刻只摆一个扩展确认框；聊天确认优先，这条排队等它结束。 */
  const [extensionConfirms, setExtensionConfirms] = useState<
    ExtensionConfirmRequest[]
  >([]);
  const processesRefreshing = useRef(false);
  const processesAgain = useRef(false);
  /**
   * 「管理组件」窗口。由标题栏「···」菜单打开；`false` 表示关着。
   * 它只改引用（组件/模块/工具节点），扩展本体的管理在右侧扩展面板。
   */
  const [titlebarManagerOpen, setTitlebarManagerOpen] = useState(false);

  /**
   * 项目（深度AI）。
   *
   * `projects` 只有在建项目；`archivedProjects` 是归档项目。两个列表都由后端过滤，
   * 界面上不再各自判断——`archived_at` 的判据只该有一处。项目栏按视图选项把它们
   * 一起画出来，归档项目用灰色和归档图标区分。
   */
  const [projects, setProjects] = useState<Project[]>([]);
  const [archivedProjects, setArchivedProjects] = useState<Project[]>([]);
  /** 侧边栏当前选中的项目。点项目行、点它下面的会话都会设它。 */
  const [selectedProjectId, setSelectedProjectId] = useState<string | null>(null);
  const [projectDialog, setProjectDialog] = useState<ProjectDialogState | null>(null);
  /** 重命名窗口要改哪条会话；null = 没开。左栏菜单和标题铅笔共用。 */
  const [sessionRename, setSessionRename] = useState<Session | null>(null);
  /** 「编辑项目名称」窗口要改哪个项目；null = 没开。 */
  const [projectRename, setProjectRename] = useState<Project | null>(null);
  /** 删除会话的确认框；null = 没开。确认后才会真删。 */
  const [sessionDelete, setSessionDelete] = useState<Session | null>(null);
  /** AI 交互区标题栏「会话操作」菜单的弹出位置；null = 收起。 */
  const [headerMenu, setHeaderMenu] = useState<{
    top: number;
    right: number;
  } | null>(null);
  /**
   * 子 Agent（全局定义 + 项目应用）。
   *
   * `agentsOpen` = 左栏现在显示的是子 Agent 列表（而不是项目/会话）。
   * `agentEditor` = 主区正在编辑哪一条；`{ id: null }` = 新建。
   * 入口只看深度AI 开关，不再依赖当前选中的项目。
   *
   * 初值是 `false`，且启动时**不**恢复上次停在哪张面孔（用户 2026-11-18 定）：
   * 每次打开左栏都是项目/会话（启动流程里的 `loadSession` 也会把这两格关掉）。
   */
  const [agentsOpen, setAgentsOpen] = useState(false);
  const [subagents, setSubagents] = useState<Subagent[]>([]);
  const [agentEditor, setAgentEditor] = useState<{ id: string | null } | null>(null);
  const [agentCatalog, setAgentCatalog] = useState<SubagentToolCatalog | null>(null);
  const [agentCatalogLoading, setAgentCatalogLoading] = useState(false);
  /**
   * 技能（项目 + 全局）。
   *
   * `skillsOpen` = 左栏现在显示技能列表；`skillView` = 主区盖着的那一屏。
   * 列表和编辑器分开存：列表是扫盘结果（轻），编辑器里的正文按需读（重）。
   */
  const [skillsOpen, setSkillsOpen] = useState(false);
  const [skillList, setSkillList] = useState<SkillListItem[]>([]);
  const [skillDrafts, setSkillDrafts] = useState<SkillDraftListItem[]>([]);
  /** 筛选范围内的归档记录；只在筛选里勾了「归档技能」时才读。 */
  const [skillArchived, setSkillArchived] = useState<ArchivedSkillListItem[]>([]);
  const [skillView, setSkillView] = useState<SkillView | null>(null);
  const [skillTarget, setSkillTarget] = useState<SkillDetail | null>(null);
  const [skillDraftTarget, setSkillDraftTarget] =
    useState<SkillDraftDetail | null>(null);
  /** 主区那一屏归档的只读正文；加载中/读取失败时是 `null`。 */
  const [archivedDetail, setArchivedDetail] =
    useState<ArchivedSkillDetail | null>(null);
  /**
   * 左栏筛选。读取范围由它决定（2026-11-17 定）：项目技能只读勾选的项目；
   * 全局技能永远读（要和项目做同名比较），全局草稿只在勾选全局时读。
   * App 和侧栏共用这一份状态——侧栏负责浮窗交互，App 负责按它取数据。
   */
  const [skillFilter, setSkillFilter] = useState<SkillFilter>(() =>
    readSkillFilter(),
  );
  const skillFilterRef = useRef(skillFilter);
  useEffect(() => {
    skillFilterRef.current = skillFilter;
  }, [skillFilter]);
  /** 连点两条技能时，晚回来的旧读取不能盖掉新的。 */
  const skillRequest = useRef(0);
  /** 筛选切换重读列表时，晚回来的旧结果不能盖掉新的。 */
  const skillListRequest = useRef(0);
  /**
   * 当前这条对话派到后台、现在还在跑的子 Agent。
   *
   * 运行期状态，后端内存里那张表就是唯一来源：换会话时重读，收到
   * `subagent-runs-changed` 时重读。**不是**历史消息的一部分——进程退出就没了。
   */
  const [subagentRuns, setSubagentRuns] = useState<SubagentRun[]>([]);
  /**
   * **所有**会话的后台运行。左栏的状态点用：一条会话自己没在生成，
   * 但下面还有子 Agent 在跑时，它也应该显示「运行中」。
   */
  const [allSubagentRuns, setAllSubagentRuns] = useState<SubagentRun[]>([]);
  /** 已经点了停止、还在等后端收尾的运行 id（按下的那一下给个反馈）。 */
  const [stoppingRuns, setStoppingRuns] = useState<string[]>([]);
  /**
   * 当前会话的计划；`null` = 还没有计划。
   *
   * 步骤只读（2026-11-18 定）：模型通过 `kivai_plan` 工具写回；用户唯一能
   * 改的是结束一份还没落定的计划。后端的 `plan-changed` 事件带摘要，收到后
   * 按当前会话重读完整计划。
   */
  const [plan, setPlan] = useState<PlanView | null>(null);
  /** 所有会话的计划摘要，左栏进度和项目汇总用。 */
  const [planSummaries, setPlanSummaries] = useState<
    Record<string, PlanSummary>
  >({});
  /**
   * 派给本机其他 Agent 应用的外部任务（中转）。插件关着时后端返回空数组，
   * 这里也会清空——关掉的通道不留旧镜像。
   */
  const [relayTasks, setRelayTasks] = useState<RelayTask[]>([]);
  /**
   * 归档/删除的确认框。两个动作都不可轻率，而且**区别必须当场讲清**
   * （归档能恢复、删除不能），所以共用这一个框。
   */
  const [projectConfirm, setProjectConfirm] = useState<{
    kind: "archive" | "delete";
    project: Project;
  } | null>(null);
  /** 项目操作里的「子 Agent 应用」弹窗；null = 没开。 */
  const [projectAgents, setProjectAgents] = useState<Project | null>(null);
  /**
   * 「回到对话」要跳到的那条消息。`at` 让同一条消息能再跳一次（见 `ChatStream`）。
   * 跳过去之后不清掉：ChatStream 自己用 `at` 判断处理过没有，而清掉会让
   * 换会话重载时那次跳转丢掉。
   */
  const [focusMessage, setFocusMessage] = useState<{ id: string; at: number } | null>(null);
  /**
   * 发消息时把消息流拉回最新。用自增计数而不是布尔：连着发两次也是两次
   * 「回到最新」，ChatStream 按值有没有变来判断。
   */
  const [pinBottomAt, setPinBottomAt] = useState(0);
  const [helpOpen, setHelpOpen] = useState(false);
  /**
   * 发往浏览器工具的一次打开请求：标题栏「操作文档」或回复正文里的链接。
   * 带进程号：别的工具进程拿到 null；`nonce` 让同一个地址再点一次也能重新打开。
   */
  const [manualRequest, setManualRequest] = useState<{
    processId: string;
    url: string;
    nonce: number;
  } | null>(null);
  const [feedbackOpen, setFeedbackOpen] = useState(false);
  const [aboutOpen, setAboutOpen] = useState(false);
  const [updateOpen, setUpdateOpen] = useState(false);
  /**
   * 独立侧边栏关没关（工具栏永远在）。手动点是按这里；窗口变窄时由下面那个
   * effect 自动改。
   *
   * 启动固定展开（用户 2026-11-18 定）：不再恢复上次手动收起的选择，只在窗口
   * 本身太窄（< AUTO_COLLAPSE_AT）时收起——那是放不下，不是偏好。启动后仍能
   * 手动收起，只是这一档不跨启动保存。
   */
  const [collapsed, setCollapsed] = useState(
    () => window.innerWidth < AUTO_COLLAPSE_AT,
  );

  /**
   * 快捷键「搜索会话」的一次性信号：每加一次，侧栏就把搜索框打开并聚焦。
   * 侧栏收着时先展开；在技能/子 Agent 面孔时先回到会话面孔，所以这里只递信号，
   * 打开动作仍归侧栏自己。
   */
  const [sidebarSearchNonce, setSidebarSearchNonce] = useState(0);

  /**
   * 左右两栏的宽度。默认值就是原来的 w-60 / w-96，所以老用户第一眼看到的是
   * 熟悉的样子；拖动之后存进 localStorage，下次启动还是他调好的宽度。
   */
  const [leftWidth, setLeftWidth] = useState(() =>
    readWidth(LEFT_W_KEY, LEFT_DEFAULT, LEFT_MIN, LEFT_MAX),
  );
  const [rightWidth, setRightWidth] = useState(() =>
    readWidth(RIGHT_W_KEY, RIGHT_DEFAULT, RIGHT_MIN, RIGHT_MAX),
  );
  // 窗口一缩窄，两栏的上限要跟着收（见下面的 leftMaxNow / rightMaxNow）
  const viewportWidth = useViewportWidth();

  /**
   * 窗口收窄到 AUTO_COLLAPSE_AT 以下时自动收起侧栏，拉回 AUTO_EXPAND_AT
   * 以上时再展开（用户 2026-11-04）。
   *
   * 记的是「上次停在窄档还是宽档」，只在**跨过**阈值的那一刻动一次，
   * 两个阈值之间的死区什么都不做——否则每次 resize 都写一遍 collapsed，
   * 用户手动展开/收起的选择会被下一次拖动立刻推翻。
   */
  const autoCollapseSide = useRef<"narrow" | "wide" | null>(
    window.innerWidth < AUTO_COLLAPSE_AT
      ? "narrow"
      : window.innerWidth >= AUTO_EXPAND_AT
        ? "wide"
        : null,
  );
  useEffect(() => {
    if (viewportWidth < AUTO_COLLAPSE_AT) {
      if (autoCollapseSide.current !== "narrow") setCollapsed(true);
      autoCollapseSide.current = "narrow";
    } else if (viewportWidth >= AUTO_EXPAND_AT) {
      if (autoCollapseSide.current !== "wide") setCollapsed(false);
      autoCollapseSide.current = "wide";
    }
  }, [viewportWidth]);

  /**
   * 用户手动展开/收起。只改这一屏，不写偏好：下次启动一律展开（用户
   * 2026-11-18 定），记下来反而会让隔天打开时左栏还是收着的。
   */
  function updateCollapsed(next: boolean) {
    setCollapsed(next);
  }
  function toggleCollapsed() {
    updateCollapsed(!collapsed);
  }

  const [memories, setMemories] = useState<Memory[]>([]);
  const [digest, setDigest] = useState<MemoryDigest | null>(null);

  // 上次清理的结果。跟记忆一起取——面板里这两块是挨着显示的，分两次取的话
  // 会出现「记忆已经变了、清理报告还是上一轮的」这种半新半旧的样子。
  // （梦境日志原来也在这里，2026-10-16 用户要求删掉了，理由见 `MemoryPanel`。）
  const [cleanup, setCleanup] = useState<CleanupDigest | null>(null);

  // 日常记忆保留档位（弱 7 / 中等 15 / 强 60 天）。默认弱；真实值在打开记忆时
  // 从后端读，读不到就按默认显示（后端同样会回退到 7 天）。
  const [retention, setRetention] = useState<DailyRetention>(7);

  /**
   * 深度AI 的开关（工作目录也在同一份状态里，但它属于基础功能）。
   *
   * 放在最顶层而不是设置面板内部：这些状态影响的不只是设置面板（状态栏的徽标、
   * 发送走的命令都跟它有关），而设置面板一关就没了。
   *
   * `null` = 还没读到（启动时那一次请求没回来），界面按「读不到」处理，
   * 而不是当成「关着」——后者会让开关显示成关的，用户一开又发现本来就是开的。
   */
  const [deep, setDeep] = useState<DeepState | null>(null);

  // 并行是否**真正生效**：深度AI 总开关和并行开关都开着。关着时后端上限恒为 1，
  // 前端也必须按「全局忙」渲染——否则用户会看到别的输入框还能点，点了却被拒。
  const parallelOn = deep?.enabled === true && deep.parallelEnabled === true;
  const anyBusy = Object.values(busySessions).some(Boolean);
  /** 当前会话在跑没有。输入框、停止按钮、Esc 都看它。 */
  const currentBusy = currentId ? busySessions[currentId] === true : false;
  /**
   * 渲染用的「忙」。
   *
   * 并行关着时**任意会话在跑**都算忙（和并行功能出现以前完全一样）；开着时
   * 只看当前会话。同一会话永远只允许一轮，所以开不开并行都不影响这一条。
   */
  const busy = parallelOn ? currentBusy : anyBusy;
  const anyCompacting = Object.values(compactingBySession).some(Boolean);
  /**
   * 渲染用的「正在压缩」，和 `busy` 同一套口径：并行关着时任意会话在压缩都算，
   * 否则切到别的会话就能在压缩跑着的时候再发一轮，和「关闭 = 和今天一样」不一致。
   */
  const compacting = parallelOn
    ? currentId
      ? compactingBySession[currentId] === true
      : false
    : anyCompacting;
  /**
   * 输入框上方的常驻状态（手动压缩期间）。生成/排队仍由顶部 `StatusBar`
   * 显示，这里不再重复。
   */
  const liveStatus: StatusItem | null = compacting
    ? { id: 0, kind: "compacting", text: "正在压缩会话…" }
    : null;
  /** 单槽显示：临时状态优先，没有时回落到压缩这类「还在进行」的状态。 */
  const shownStatus = transient ?? liveStatus;
  /** 当前会话的待生成气泡。别的会话的流仍在 Map 里，切回去还在。 */
  const pending = currentId ? (pendingBySession[currentId] ?? null) : null;
  /** 当前会话等着的确认框。后台会话的框不抢焦点。 */
  const confirm = currentId ? (confirmBySession[currentId] ?? null) : null;
  /** 当前会话的「本轮全部允许」。 */
  const autoApprove = currentId
    ? autoApproveBySession[currentId] === true
    : false;
  /** 当前会话排队中前面还有几轮；0 = 不在排队。 */
  const queuedAhead = currentId ? (queuedAheadBySession[currentId] ?? 0) : 0;

  /**
   * 确认框一出现，把 Kivai 叫到最前面。
   *
   * 要解决的是：深度AI 这一轮刚打开/聚焦了一个窗口（`kivai_open`、截图目标），
   * 那个窗口正好盖在 Kivai 上面；而后端此刻正等着用户在确认框上点「允许」。
   * 用户看到的是「程序卡住了」，实际是在等一个被挡住的问题。
   *
   * 只看**当前会话**的框：后台会话的确认不该把窗口从用户正在做的事前面抢走。
   * 只在框出现的那一刻做**一次**：每次工具调用都会弹一次框，抢一次焦点，所以
   * 不能写成「有框就一直抢」。失败（权限/系统拒绝抢前台）静默——框还在，
   * 用户切回来就能看见，没有别的后果。
   */
  useEffect(() => {
    if (!confirm) return;
    const win = getCurrentWindow();
    void win
      .unminimize()
      .then(() => win.setFocus())
      .catch(() => {});
  }, [confirm]);

  /**
   * 按会话写待生成气泡。`send()` 的闭包捕获的是**它自己那条会话**的 id，
   * 所以用户中途切走时事件仍然落到正确的位置，不会写进当前屏幕上那条。
   */
  function setPendingFor(
    sid: string,
    next: SetStateAction<PendingMessage | null>,
  ) {
    setPendingBySession((prev) => {
      const cur = prev[sid] ?? null;
      const value = typeof next === "function" ? next(cur) : next;
      const copy = { ...prev };
      if (value) copy[sid] = value;
      else delete copy[sid];
      return copy;
    });
  }

  /** 按会话写确认框。 */
  function setConfirmFor(sid: string, next: SetStateAction<ConfirmAsk | null>) {
    setConfirmBySession((prev) => {
      const cur = prev[sid] ?? null;
      const value = typeof next === "function" ? next(cur) : next;
      const copy = { ...prev };
      if (value) copy[sid] = value;
      else delete copy[sid];
      return copy;
    });
  }

  /**
   * 写一条会话的待发队列。
   *
   * 先同步改 `outboxRef` 再更新 state：入队、出队、停止取回可能在同一帧里
   * 连着发生，读 state 会读到旧值。空了就把这个 key 删掉。
   */
  function setOutboxFor(sid: string, next: QueuedDraft[]) {
    if (next.length === 0) {
      delete outboxRef.current[sid];
      // 队列空了，失败后的自动发送暂停也就没有意义了。
      delete pausedRef.current[sid];
      setOutboxBySession((p) => {
        if (!(sid in p)) return p;
        const copy = { ...p };
        delete copy[sid];
        return copy;
      });
      return;
    }
    outboxRef.current[sid] = next;
    setOutboxBySession((p) => ({ ...p, [sid]: next }));
  }

  /**
   * 生成/压缩中按回车：排到当前会话的队尾。
   *
   * 返回是否真的入队。斜杠命令不排队：
   * 只有 `/et`、`/ep` 本来就是普通消息，放行；其余在生成中直接拒绝，
   * 输入框那边会保留草稿。
   */
  function queueDraft(text: string, attachments: AttachmentArg[]): boolean {
    const sid = currentId;
    if (!sid) return false;
    const t = text.trim();
    if (t.startsWith("/") && !/^\/(et|ep)(\s|$)/i.test(t)) {
      hint("正在生成，斜杠命令等这一轮结束再用。");
      return false;
    }
    const cur = outboxRef.current[sid] ?? [];
    setOutboxFor(sid, [
      ...cur,
      { id: crypto.randomUUID(), text, attachments },
    ]);
    return true;
  }

  /** 取出并清空一条会话的待发队列（同时解除失败暂停）。 */
  function takeOutbox(sid: string): QueuedDraft[] {
    const q = outboxRef.current[sid] ?? [];
    setOutboxFor(sid, []);
    delete pausedRef.current[sid];
    return q;
  }

  /** 会话没了/清空了：把它名下的运行态一起收掉，别留一个点不进去的圆点。 */
  function forgetSessionUi(sid: string) {
    // 待发队列跟着会话走：会话都没了，排队等它发出去的消息也一起收掉。
    delete outboxRef.current[sid];
    delete pausedRef.current[sid];
    setOutboxBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    setPendingBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    setBusySessions((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    setQueuedAheadBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    setConfirmBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    setAutoApproveBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    setCompactingBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
  }

  /**
   * 子 Agent 入口的判据：只看深度AI 开关。
   *
   * 定义是全局的，不再要求先选中项目；它应用到哪些项目在设置里改。
   * 声明放在这里是因为视图历史（`restoreView`）比原来的位置更早用它。
   */
  const agentsAvailable = deep?.enabled === true;
  /**
   * 技能入口的判据：和子 Agent 一样只看深度AI 开关。
   *
   * 技能索引只进深度那一轮的提示词；开关关着时列表仍可读，但入口跟着功能一起
   * 收起来，免得用户以为有一个在生效的技能管理器。
   */
  const skillsAvailable = deep?.enabled === true;

  /**
   * 重新读一遍语音状态。判据全在后端：深度AI 开关、插件开关、能力授权、
   * 模型/词表文件是否还在。这里只负责把结果画出来。
   */
  const refreshVoice = useCallback(async () => {
    try {
      const status = await api.voiceStatus(currentId);
      // 语音录音是全局一份：浮窗开着的那一轮由浮窗自己显示，主窗口按空闲画，
      // 免得两边同时显示录音、或主窗口把浮窗那一轮提前停掉（用户 2026-12-21）。
      if (getVoiceOwner() === FLOAT_LABEL && status.phase !== "idle") {
        setVoice({
          ...status,
          phase: "idle",
          recordingMs: null,
          recordingId: 0,
          cloudNotice: null,
        });
        return;
      }
      setVoice(status);
      // 本地不可用、自动落到云端时提示一次（后端的 `cloudNotice` 只给一次）。
      if (status.cloudNotice) flash(status.cloudNotice, { kind: "voice" });
    } catch {
      // 后端还没起来 / 命令失败：按不可用画，不用弹横幅——没有语音插件本来
      // 就是最常见的情况。
    }
  }, [currentId]);

  /**
   * 重读本地文字识别状态。判据全在后端：深度AI、插件开关、能力授权、
   * 模型文件是否还在。没有会话维度——附件命令不带 session id。
   */
  const refreshOcr = useCallback(async () => {
    try {
      setOcr(await api.ocrStatus());
    } catch {
      // 后端还没起来 / 命令失败：按不可用画。没有识别插件本来就常见。
    }
  }, []);

  /** 点话筒：空闲 → 开始录音；录音中 → 停止并识别；识别中不响应。 */
  const toggleVoice = useCallback(async () => {
    const phase = voice?.phase ?? "idle";
    try {
      if (phase === "recording") {
        // 文字通过 `voice:transcript` 事件送回来（这里只等识别跑完）。
        await api.voiceStop(currentId);
      } else if (phase === "idle") {
        // 主窗口开始的那一轮：识别文字只进主窗口输入框。先写归属再开始，
        // 失败就还原（后端可能正因为浮窗在录音而拒绝）。
        const prevOwner = getVoiceOwner();
        setVoiceOwner(MAIN_LABEL);
        try {
          const status = await api.voiceStart(currentId);
          setVoice(status);
          if (status.cloudNotice) flash(status.cloudNotice, { kind: "voice" });
        } catch (e) {
          if (prevOwner !== FLOAT_LABEL) setVoiceOwner(prevOwner);
          throw e;
        }
      }
    } catch (e) {
      showError(errText(e));
      void refreshVoice();
    }
  }, [voice?.phase, currentId, refreshVoice]);

  // 启动、换会话、深度AI 开关变化时重读；扩展授权/开关之后也要重读——
  // 那两件事决定语音插件能不能用。
  useEffect(() => {
    void refreshVoice();
  }, [refreshVoice, deep?.enabled]);

  // 识别插件整块在深度AI 门禁下面：开关一变，可用性跟着变。
  useEffect(() => {
    void refreshOcr();
  }, [refreshOcr, deep?.enabled]);

  // 临时结果只在录音过程中出现：记下当前录音号和阶段，过滤掉迟到的结果
  // （上一轮录音的残余、或者已经点了停止之后才跑完的那一次）。
  const voicePhaseRef = useRef<VoiceStatus["phase"]>("idle");
  useEffect(() => {
    voiceRecordingRef.current = voice?.recordingId ?? 0;
    voicePhaseRef.current = voice?.phase ?? "idle";
  }, [voice?.recordingId, voice?.phase]);

  // 录音中切了会话：这段声音是给旧会话的输入框说的，丢弃，别把文字插进新会话。
  // 判据只看「上一轮会话 id 和现在不同」，不碰正常的状态刷新。
  const lastVoiceSession = useRef(currentId);
  useEffect(() => {
    if (lastVoiceSession.current === currentId) return;
    lastVoiceSession.current = currentId;
    if (voice?.phase === "recording") {
      // 这段声音是给旧会话说的：连临时文字一起撤掉，别留在新会话的输入框里。
      composerRef.current?.clearVoicePreview();
      void api.voiceCancel(currentId).then(setVoice).catch(() => {});
    }
  }, [currentId, voice?.phase]);

  // 录满 30 秒自动结束并识别。采集回调本身也封顶（后端是真正的判据），
  // 这一条只是让界面不等用户再点一下。多留 200ms 让采集线程收尾。
  useEffect(() => {
    if (voice?.phase !== "recording") return;
    const max = voice.maxRecordingMs || 30_000;
    // 按后端已经录了多久算剩余时间，而不是从「这次渲染」重新数 30 秒：
    // 录音中刷新状态、切会话都会重建这个定时器，从头计时会让它永远等不到。
    const remaining = Math.max(0, max - (voice.recordingMs ?? 0)) + 200;
    const timer = window.setTimeout(() => void toggleVoice(), remaining);
    return () => window.clearTimeout(timer);
  }, [voice?.phase, voice?.maxRecordingMs, voice?.recordingMs, toggleVoice]);

  useEffect(() => {
    let alive = true;
    const offs: (() => void)[] = [];
    const keep = (off: () => void) => {
      if (alive) offs.push(off);
      else off();
    };
    void listen<VoiceStatus>("voice:state", (event) => {
      if (!alive) return;
      // 浮窗发起的那一轮归浮窗显示，主窗口不跟着变（用户 2026-12-21）。
      if (getVoiceOwner() === FLOAT_LABEL) return;
      setVoice(event.payload);
      // 自动回退到云端时的一次性说明；后端已经把它标成「发过了」。
      if (event.payload.cloudNotice) {
        flash(event.payload.cloudNotice, { kind: "voice" });
      }
    }).then(keep);
    // 录音中的临时文字：整段覆盖上一次的临时文字（后端每次都是整段重识别）。
    void listen<VoicePartial>("voice:partial", (event) => {
      if (!alive) return;
      if (getVoiceOwner() === FLOAT_LABEL) return;
      const part = event.payload;
      if (part.recordingId !== voiceRecordingRef.current) return;
      if (voicePhaseRef.current !== "recording") return;
      const text = part.text?.trim();
      if (text) composerRef.current?.previewVoiceText(text);
    }).then(keep);
    void listen<VoiceTranscript>("voice:transcript", (event) => {
      if (!alive) return;
      if (getVoiceOwner() === FLOAT_LABEL) return;
      const text = event.payload.text?.trim();
      // 最终结果替换掉临时文字；空串 = 没听清，撤掉临时文字。
      // 两种都**不自动发送**，发不发由用户自己点。
      if (text) composerRef.current?.commitVoiceText(text);
      else {
        composerRef.current?.clearVoicePreview();
        // 什么都不做的话，用户只看到话筒停了、输入框还是空的，分不清
        // 「没说话」和「识别坏了」。给一句轻提示。
        flash("没识别出文字，可能是声音太小或没说话。", { kind: "voice" });
      }
    }).then(keep);
    return () => {
      alive = false;
      offs.forEach((off) => off());
    };
  }, []);

  // 扩展能力和插件开关一变，语音可用性可能跟着变。这两条事件本来就是
  // 「后端已经重新对齐过」的信号，重读一次即可。
  useEffect(() => {
    let alive = true;
    const offs: (() => void)[] = [];
    const keep = (off: () => void) => {
      if (alive) offs.push(off);
      else off();
    };
    const refresh = () => void refreshVoice();
    void listen("extension-capability-changed", refresh).then(keep);
    void listen("extension-policy-changed", refresh).then(keep);
    return () => {
      alive = false;
      offs.forEach((off) => off());
    };
  }, [refreshVoice]);

  /**
   * 主题三档：深色 / 浅色 / 跟随系统。
   *
   * 存的是用户**选的模式**，界面实际用的是 `theme`（跟随系统时由系统偏好
   * 算出来）。分开存是因为「跟随系统」不能一边跟随一边把结果写回去，否则
   * 系统一换，用户的选择就被改成了某个固定值。
   */
  const [themeMode, setThemeMode] = useState<ThemeMode>(() => readThemeMode());
  const [systemDark, setSystemDark] = useState(
    () => window.matchMedia("(prefers-color-scheme: dark)").matches,
  );
  const theme: "dark" | "light" =
    themeMode === "system" ? (systemDark ? "dark" : "light") : themeMode;

  /** 字号是整套界面缩放，不是只改正文（见 `preferences.ts` 的说明）。 */
  const [fontScale, setFontScale] = useState<FontScale>(() => readFontScale());

  /**
   * 扩展工具应用的外观（背景图 + 字体）。
   *
   * 默认 `null` / `active=false`：不写任何 CSS 变量、不挂 `data-kivai-appearance`，
   * 界面和没有这项能力时像素级一致。工具应用/收回时后端发 `appearance-changed`，
   * 这里重读一次。
   */
  const [appearance, setAppearance] = useState<AppearanceState | null>(null);

  /**
   * 主题工具拖「浓度」滑块时的临时预览，只覆盖三项数值，不落盘。
   *
   * `owner` 是发起预览的内嵌进程号：进程关掉（含直接关掉主题工具窗口）后
   * 由下面的 effect 把预览摘掉，主窗口回到上一次「应用」过的外观。
   */
  const [appearancePreview, setAppearancePreview] = useState<{
    owner: string;
    settings: AppearancePreviewSettings;
  } | null>(null);

  /** 快捷键映射。设置页和这里的全局监听读同一份，改完立刻生效。 */
  const [shortcuts, setShortcuts] = useState<ShortcutMap>(() => readShortcuts());

  /**
   * 联网**默认关**。
   *
   * 它是一句一句的许可，不是命令：打开只表示「允许你为了答好这一句去查」，
   * 查不查由后端判断（基础对话问分类器，深度AI 里由模型自己决定调不调工具）。
   * 没有打开之前，一个网络请求都不会发。
   *
   * 和「推理等级」一样存在 localStorage 里：这是用户对这辆车的偏好，不是某条会话
   * 的属性——换个会话还该是他上次选的那样。
   *
   * 开关本体在「设置 → 联网设置」（2026-11-05 从输入框底下挪过去的）：它现在是一个
   * 全局许可，不再占输入框那行的位置；真正的判据仍是每轮随消息带给后端的
   * `webEnabled`，所以这里的状态一改，下一句就按新值走。
   */
  const [webOn, setWebOn] = useState<boolean>(() => localStorage.getItem(WEB_KEY) === "on");

  /**
   * 刚建出来、还没说过话的那条空会话（标题「新会话」、零消息）。
   *
   * 用户选中别的项目/会话时把它收掉——否则点几下就会攒出一串「新会话」。
   * 只在**新建**的时候登记；一发消息（或改了标题）就取消登记，那时它已经不是
   * 空会话了。归档项目不该出现空会话：归档前会先把它收掉。
   *
   * 例外：如果它是项目区外唯一的一条会话，它就是兜底「新会话」，会被转进
   * `fallbackRef`，离开时不能再收（见 `fallbackRef` 和下面的兜底 effect）。
   */
  const blankRef = useRef<{ id: string; projectId: string | null } | null>(null);

  /**
   * 项目区外那条**兜底**的「新会话」。
   *
   * 项目区外一条会话都没有时必须永远有一条这样的空会话：它不像普通空会话
   * 那样离开就收掉，用户点进项目区再回来它还在；选中它时点「新会话」也不再
   * 建第二条。一旦发消息、改名或挂到项目下，它就转成普通会话（这个 ref 清空），
   * 等它被删掉、项目区外重新归零，才会补下一条。
   */
  const fallbackRef = useRef<string | null>(null);

  /**
   * 小对话浮窗当前停在哪条会话上（浮窗每次切会话都会报过来）。
   *
   * 浮窗停在新会话上时，主窗口切去别的会话不能把那条空会话收掉——否则浮窗
   * 里的「新会话」就没有落点了（用户 2026-12-21 定）。
   */
  const floatSessionRef = useRef<string | null>(null);

  /**
   * 浮窗占着的空白新会话（id → 所属项目；`null` = 未分组）。
   *
   * 主窗口离开它时先收进这里、不收掉；等浮窗退出（收到 `EV_FLOAT_CLOSED`）
   * 再按原来的逻辑处理：主窗口没选中就删，选中了就留。用 Map 而不是单个，
   * 是防着浮窗换过会话、手里攒了不止一条。
   */
  const floatBlanksRef = useRef(new Map<string, string | null>());

  /**
   * 空白「新会话」的 id 集合，给界面用（标题栏和左栏读同一份判据）。
   *
   * 身份只认上面三处登记：`blankRef`（刚建出来、还没说过话的那条）、
   * `fallbackRef`（项目区外那条兜底占位）和 `floatBlanksRef`（浮窗占着的）。
   * **不看标题**——用户把某条会话改名叫「新会话」不代表它是占位（用户
   * 2026-11-19 定的）。ref 负责事件处理里的同步判断（异步流程里读 state
   * 会拿到旧值），这份 state 只负责渲染；所以每次动 ref 都要跟一次
   * `syncBlankIds()`。
   */
  const [blankIds, setBlankIds] = useState<ReadonlySet<string>>(() => new Set());

  /** 把 ref 里的登记同步成渲染态。每个改 `blankRef`/`fallbackRef` 的地方都要调一次。 */
  function syncBlankIds() {
    const next = new Set<string>();
    if (blankRef.current) next.add(blankRef.current.id);
    if (fallbackRef.current) next.add(fallbackRef.current);
    for (const id of floatBlanksRef.current.keys()) next.add(id);
    setBlankIds(next);
  }

  /** 正在补兜底会话，防止 effect 连续触发建出两条。 */
  const ensuringFallback = useRef(false);
  /**
   * 正在走一次正常的新建会话。
   *
   * 删掉最后一条会话时，代码会先 `setSessions([])` 再调用 `newSession()`；
   * 那一瞬间列表确实是空的，兜底 effect 会抢着再建一条，结果冒出两条
   * 「新会话」。新建期间先按住 effect，等新会话落进列表再判断。
   */
  const creatingSession = useRef(false);

  /**
   * 正在压缩的会话。渲染态是 `compactingBySession`，同一帧里连点两下时第二下
   * 读到的还是旧值，这里用 Set 把重复的意图挡在第一个 await 之前，免得压两遍。
   * 按会话分：并行时 A 压缩不该挡住 B 压缩。
   */
  const compressing = useRef<Set<string>>(new Set());

  // 生成过程中用户可能去点侧边栏换了会话，收尾时必须知道「现在还在不在原来那个会话」
  const currentIdRef = useRef<string | null>(null);
  useEffect(() => {
    currentIdRef.current = currentId;
  }, [currentId]);

  /** 一条压缩边界刚落库：只认当前会话，按 id 去重后追加到时间线。 */
  function addCompaction(sid: string, boundary: CompactionBoundary) {
    if (currentIdRef.current !== sid) return;
    setCompactions((prev) =>
      prev.some((c) => c.id === boundary.id) ? prev : [...prev, boundary],
    );
    // 轮内压缩的锚点可能是本轮刚落库的用户消息，而界面上这条还挂着乐观的
    // `tmp-` id（流结束回读时才换成真实 id）。把锚点 id 当场认给它，分隔线
    // 立刻就能挂在这条用户消息下面，不用等收尾重读。
    setMessages((prev) => {
      if (prev.some((m) => m.id === boundary.anchorMessageId)) return prev;
      if (boundary.anchorToolRoundSeq === null) return prev;
      for (let i = prev.length - 1; i >= 0; i--) {
        if (prev[i].role === "user" && prev[i].id.startsWith("tmp-")) {
          const copy = prev.slice();
          copy[i] = { ...copy[i], id: boundary.anchorMessageId };
          return copy;
        }
      }
      return prev;
    });
  }

  // 用户按了 Esc 中断。按会话记：并行时停的只是当前那条；收尾时还要靠它区分
  // 「中断导致没内容」和「模型真的什么都没返回」。
  const abortedRef = useRef<Set<string>>(new Set());

  /**
   * 同一会话正在发送（从点发送到这一轮的收尾开始）。
   *
   * `busySessions` 是渲染态，同一帧里连点两下时第二下读到的还是旧值；这里用
   * ref 同步挡一次。后端也会拒绝第二句，但被拒的那一路收尾会把正在跑的那一轮
   * 的界面状态清掉。
   */
  const sendingRef = useRef<Set<string>>(new Set());

  /**
   * 每条会话发送的序号。收尾会先放行输入框、再去重载；这几毫秒里用户可能已经
   * 发出下一句。只有序号还是自己那一轮，收尾/后台重读才允许改消息和气泡。
   */
  const sendSeqRef = useRef<Record<string, number>>({});

  /**
   * 把一条会话的待发队列取回输入框。
   *
   * 只对**当前**会话做；别的会话留着队列并暂停自动发送（用户切回去再处理）。
   * 停止、失败、入队后根本没发出去都会走这里，且不发任何消息。
   */
  function restoreOutboxToComposer(sid: string) {
    if (sid !== currentIdRef.current) {
      pausedRef.current[sid] = true;
      return;
    }
    const q = takeOutbox(sid);
    if (q.length > 0) composerRef.current?.restoreDrafts(q);
  }

  /** 取回待发队列里的某一条（其余留在队列里）。 */
  function restoreQueued(sid: string, id: string) {
    const q = outboxRef.current[sid] ?? [];
    const item = q.find((x) => x.id === id);
    if (!item) return;
    setOutboxFor(sid, q.filter((x) => x.id !== id));
    composerRef.current?.restoreDrafts([item]);
  }

  /** 丢弃待发队列里的某一条。 */
  function removeQueued(sid: string, id: string) {
    const q = outboxRef.current[sid] ?? [];
    if (!q.some((x) => x.id === id)) return;
    setOutboxFor(sid, q.filter((x) => x.id !== id));
  }

  /**
   * 待发队列的自动发送。
   *
   * 只在当前会话空闲、且上一轮没有失败/停止时取队首，用现有的 `send()` 作为
   * 下一轮发出去。`send()` 正常结束（返回 true）后
   * effect 自己会再跑一次，接着发下一条。
   *
   * 失败、停止、以及根本没开跑（没模型/归档/同帧被另一句挡住）都不自动重试：
   * 队列整队取回输入框；后台会话则暂停，等用户切回去处理。
   */
  useEffect(() => {
    const sid = currentId;
    if (!sid || currentArchived) return;
    // 并行关着时 `busy` 是全局的：别的会话还在跑，这一条也得等。
    if (busy || compacting) return;
    if (sendingRef.current.has(sid)) return;
    if (abortedRef.current.has(sid)) return;
    if (pausedRef.current[sid]) return;
    if (pumpingRef.current.has(sid)) return;
    const q = outboxRef.current[sid] ?? [];
    if (q.length === 0) return;

    pumpingRef.current.add(sid);
    const first = q[0];
    setOutboxFor(sid, q.slice(1));
    const seqBefore = sendSeqRef.current[sid] ?? 0;
    void send(first.text, first.attachments).then((ok) => {
      pumpingRef.current.delete(sid);
      if (ok) {
        // 正常结束：还有待发就踢一下 effect 接着发（见 `outboxNudge`）。
        if ((outboxRef.current[sid] ?? []).length > 0) {
          setOutboxNudge((n) => n + 1);
        }
        return;
      }
      // 序号没变 = 这一条根本没开跑：放回队首，整队取回输入框，别原地重试。
      if ((sendSeqRef.current[sid] ?? 0) === seqBefore) {
        setOutboxFor(sid, [first, ...(outboxRef.current[sid] ?? [])]);
        restoreOutboxToComposer(sid);
      }
      // 开跑后失败/被停止：`send()` 的 catch / `abort()` 已经处理过队列。
    }).catch(() => {
      // `send()` 正常不会 reject；真出了意外也别把泵卡死在这个会话上。
      pumpingRef.current.delete(sid);
    });
  }, [
    currentId,
    currentArchived,
    busy,
    compacting,
    outboxNudge,
    outboxBySession[currentId ?? ""]?.length,
  ]);

  // 跟随系统时盯着系统的深浅色偏好。监听器只读，不往 localStorage 写结果。
  useEffect(() => {
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => setSystemDark(mq.matches);
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);

  useEffect(() => {
    document.documentElement.classList.toggle("dark", theme === "dark");
    writeThemeMode(themeMode);
    // 窗口是无边框的，拉伸时 WebView2 重绘慢半拍，新露出来的那块先由窗口
    // 自己的底色顶上。默认底色是黑的，看起来就是一道黑色残影。把窗口层和
    // webview 层都钉成当前主题的画布色，露出来的就是同色，不跳黑（用户
    // 2026-11-04 反馈的拉伸残影）。浏览器里跑没有 Tauri 全局对象，静默跳过。
    try {
      void getCurrentWebviewWindow()
        .setBackgroundColor(theme === "dark" ? "#141414" : "#ffffff")
        .catch(() => {});
    } catch {
      /* 没有 Tauri 全局对象（浏览器预览） */
    }
  }, [themeMode, theme]);

  // 深浅色模式存在 localStorage，两个窗口各读各的；主窗口改了要通过桥立刻
  // 告诉浮窗，浮窗跟着换（用户 2026-12-22 定：主窗口外观变化时浮窗跟着变）。
  useEffect(() => {
    emitBridge<ThemeChangedPayload>(EV_THEME_CHANGED, {
      origin: MAIN_LABEL,
      mode: themeMode,
    });
  }, [themeMode]);

  useEffect(() => {
    writeFontScale(fontScale);
    // 浏览器里跑 vite dev 时没有 Tauri 的 webview 对象，缩放失败不影响页面。
    try {
      void getCurrentWebview().setZoom(fontZoom(fontScale)).catch(() => {});
    } catch {
      /* 没有 Tauri 全局对象（浏览器预览） */
    }
  }, [fontScale]);

  // 扩展工具应用的外观：启动读一次，之后跟着后端事件重读。
  useEffect(() => {
    let alive = true;
    const load = () => {
      void api
        .appearanceGet()
        .then((next) => {
          if (!alive) return;
          setAppearance(next);
          // 后端已经落盘并广播了新外观（工具点「应用」/「恢复默认」）。预览
          // 在新值到手之后才摘，避免中间闪回上一版主题。
          setAppearancePreview(null);
        })
        .catch(() => {
          // 读不到就保持默认外观；外观不该把启动带崩。
        });
    };
    load();
    let unlisten: (() => void) | undefined;
    void listen("appearance-changed", load).then((off) => {
      if (alive) unlisten = off;
      else off();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, []);

  // 把外观落到 CSS 变量上（和浮窗共用同一份实现）。`active=false` 时把上一轮
  // 写过的变量全部摘掉——「恢复默认」之后必须回到和没装工具时一样的界面。
  // 主题工具正在拖「浓度」时用它的预览值，其余情况用已应用的值。
  useEffect(() => {
    applyAppearance(appearance, appearancePreview?.settings);
  }, [appearance, appearancePreview]);

  // 浏览器页面是原生子视图，盖在 HTML 上面；主 webview 刷新/热更新不会销毁它。
  // 启动时先把它们全藏起来，免得旧页面盖在新界面上闪一下。浏览器工具自己挂载
  // 时还会再对齐一次。
  useEffect(() => {
    void api.browserHideAll().catch(() => {});
  }, []);

  useEffect(() => {
    writeShortcuts(shortcuts);
  }, [shortcuts]);

  useEffect(() => {
    localStorage.setItem(WEB_KEY, webOn ? "on" : "off");
  }, [webOn]);

  useEffect(() => {
    localStorage.setItem(LEFT_W_KEY, String(leftWidth));
  }, [leftWidth]);

  useEffect(() => {
    localStorage.setItem(RIGHT_W_KEY, String(rightWidth));
  }, [rightWidth]);

  // ── 两栏宽度的实际取值 ─────────────────────────────────────
  // 右侧那一栏同一时刻只会有一个（记忆 / 产出 / 扩展 / 任务看板互斥）。
  const rightOpen = memoryOpen || outputsOpen || extensionsOpen || boardOpen;
  // 拖到上限时给中间对话留出位置。窗口缩小时上限跟着收，两栏不会合伙把主区域挤没；
  // 下限永远优先（窗口到最小宽度 860 时，两栏都拖到最小也还放得下 MAIN_MIN）。
  const leftMaxNow = Math.max(
    LEFT_MIN,
    Math.min(
      LEFT_MAX,
      viewportWidth - TOOLBAR_WIDTH - MAIN_MIN - (rightOpen ? rightWidth : 0),
    ),
  );
  const rightMaxNow = Math.max(
    RIGHT_MIN,
    Math.min(
      RIGHT_MAX,
      viewportWidth - TOOLBAR_WIDTH - MAIN_MIN - (collapsed ? 0 : leftWidth),
    ),
  );
  // 显示宽度按当前窗口再夹一次：窗口缩窄时不用去改用户存的值，宽回来就原样还原。
  const leftShown = clampWidth(leftWidth, LEFT_MIN, leftMaxNow);
  const rightShown = clampWidth(rightWidth, RIGHT_MIN, rightMaxNow);

  /**
   * 跟着当前会话（和门禁）重读扩展列表。
   *
   * 扩展本身是全局的，换会话/项目不会让包出现或消失；但列表里的 `workspace_ready`
   * 和会话的工作目录有关，所以仍然「换会话」就重读。这里**不等管理器打开**：
   * 标题栏的模块菜单要靠这份列表按归属带出成员工具，面板没开着也得有。门禁关着
   * 时后端直接返回 inactive，代价只有一次 IPC。
   *
   * `cancelled` 防止快速切换时旧结果盖新的。
   */
  useEffect(() => {
    if (deep?.enabled !== true) {
      setExtensions(null);
      return;
    }
    let cancelled = false;
    void api
      .listExtensions(currentId)
      .then((list) => {
        if (!cancelled) setExtensions(list);
      })
      .catch((e) => {
        if (!cancelled) showError(errText(e));
      });
    return () => {
      cancelled = true;
    };
  }, [deep?.enabled, currentId]);

  /**
   * 从工具窗口切回来时重读扩展列表。
   *
   * 工具窗口的 ❌ 会真的关掉窗口，后端那边「窗口开着」立刻变成假；界面手里
   * 还是打开时那份列表，详情里的运行状态就会说错。管理器开着时回到主窗口就
   * 重读一次，代价只有一次 IPC。
   */
  useEffect(() => {
    if (!extensionsOpen) return;
    let disposed = false;
    const unlisten = getCurrentWindow().onFocusChanged(({ payload: focused }) => {
      if (focused && !disposed) refreshExtensionData();
    });
    return () => {
      disposed = true;
      void unlisten.then((fn) => fn()).catch(() => {});
    };
    // currentId 变了也得换一份新的闭包，否则重读的是上一条会话的列表。
  }, [extensionsOpen, currentId]);

  /** 切会话时关掉 MCP 提示词框：列表按会话的项目目录取，不能留在上一条上。 */
  useEffect(() => {
    setPromptPickerOpen(false);
  }, [currentId]);

  /**
   * 读一次确认策略的全局状态（状态栏徽标）。
   *
   * 失败不弹横幅：策略读不到时后端本来就不放行任何一档（fail-closed），
   * 界面上少一个徽标比多一条红条更贴近事实。
   */
  function refreshPolicyState() {
    void api
      .extensionPolicyState()
      .then(setPolicy)
      .catch(() => {});
  }

  useEffect(() => {
    if (deep?.enabled !== true) {
      setPolicy(null);
      setPolicyEditor(null);
      return;
    }
    let cancelled = false;
    void api
      .extensionPolicyState()
      .then((s) => {
        if (!cancelled) setPolicy(s);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [deep?.enabled, currentId]);

  /**
   * 策略变了（授权/收回/暂停，以及插件开关）：徽标和管理器都要跟上。
   *
   * 事件不携带内容，只通知「该重读了」——连续几次变化（保存时置授权 + 开插件）
   * 只值一次读。
   */
  useEffect(() => {
    let disposed = false;
    const unlisten = listen("extension-policy-changed", () => {
      if (disposed) return;
      refreshPolicyState();
      if (extensionsOpen && currentId) {
        void api
          .listExtensions(currentId)
          .then((list) => {
            if (!disposed) setExtensions(list);
          })
          .catch(() => {});
      }
    });
    return () => {
      disposed = true;
      void unlisten.then((fn) => fn()).catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [extensionsOpen, currentId]);

  /**
   * 能力授权变了（授权/收回）：管理器卡片上的「待授权」和开关状态要跟上。
   * 和策略事件一样，只通知「该重读了」。
   */
  useEffect(() => {
    let disposed = false;
    const unlisten = listen("extension-capability-changed", () => {
      if (disposed) return;
      if (extensionsOpen && currentId) {
        void api
          .listExtensions(currentId)
          .then((list) => {
            if (!disposed) setExtensions(list);
          })
          .catch(() => {});
      }
    });
    return () => {
      disposed = true;
      void unlisten.then((fn) => fn()).catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [extensionsOpen, currentId]);

  /**
   * 后台子 Agent 的收尾事件。
   *
   * - `subagent-finished`：结果已经落成父会话里的一条通知，重读消息；
   * - `subagent-continued`：自动续聊开始/结束/跳过。
   *
   * **只重读 messages 和摘要**，不调 `loadSession`：那个会清掉正在流的那条气泡
   * （`pending`）和 `busy`，而这两件事完全可能同时发生（用户在这一条里说着话，
   * 后台的子 Agent 刚好回来）。会话不是当前这条时什么都不做——落库已经发生了，
   * 用户切过去时读到的就是新历史。
   */
  useEffect(() => {
    let disposed = false;
    function refresh(sid: string) {
      // 读的这几毫秒里用户可能已经发出了下一句：那份乐观消息还没落库，
      // 用旧结果盖上去会让它凭空消失。send() 的收尾会重新读。
      const seq = sendSeqRef.current[sid] ?? 0;
      void api
        .loadSession(sid)
        .then((d) => {
          if (disposed || currentIdRef.current !== sid) return;
          if ((sendSeqRef.current[sid] ?? 0) !== seq) return;
          setMessages(d.messages);
          setSessionSummary(d.summary);
          setCompactions(d.compactions);
        })
        .catch(() => {});
    }
    const offFinished = listen<SubagentFinishedEvent>("subagent-finished", (e) => {
      if (disposed || e.payload.sessionId !== currentIdRef.current) return;
      refresh(e.payload.sessionId);
    });
    const offContinued = listen<SubagentContinuedEvent>(
      "subagent-continued",
      (e) => {
        if (disposed || e.payload.sessionId !== currentIdRef.current) return;
        // 用户自己在这条会话里发了一轮（或正在排队）：续聊要么已经让路，要么
        // 正在让路。这里不弹横幅、也不重读——消息由 send() 的收尾统一重读；
        // 现在读库会把还没落库的用户消息顶掉。
        if (sendingRef.current.has(e.payload.sessionId)) return;
        const { status, reason, sessionId } = e.payload;
        if (status === "continuing") {
          putStatus({
            kind: "subagent",
            text: "子 Agent 完成了，Kivai 正在接着处理…",
          });
          return;
        }
        if (status === "skipped" && reason === "cap") {
          flash("子 Agent 的结果已经放进对话。这句话已经自动续了 3 轮，先停在这里。", {
            ttlMs: 5000,
          });
          return;
        }
        if (status === "failed") {
          showError("子 Agent 的结果已经放进对话，但接着处理的那一轮没有跑完。");
          return;
        }
        // done / cancelled：结果都在库里，重读就会看到。
        setTransient((s) => (s?.kind === "subagent" ? null : s));
        refresh(sessionId);
      },
    );
    // 后台运行表变了：开始、结束、被停都算。当前会话重读「运行中」列表，
    // 所有会话的那份也重读——左栏的状态点不跟着当前会话走。
    const offRuns = listen<SubagentRunsChangedEvent>(
      "subagent-runs-changed",
      (e) => {
        if (disposed) return;
        void api
          .listAllSubagentRuns()
          .then((all) => {
            if (!disposed) setAllSubagentRuns(all);
          })
          .catch(() => {});
        const sid = e.payload.sessionId;
        if (sid !== currentIdRef.current) return;
        void api
          .listSubagentRuns(sid)
          .then((runs) => {
            if (!disposed && currentIdRef.current === sid) {
              setSubagentRuns(runs);
              setStoppingRuns((prev) =>
                prev.filter((id) => runs.some((r) => r.id === id)),
              );
            }
          })
          .catch(() => {});
      },
    );
    // 计划被模型写回：先更新左栏摘要；正好是当前会话时再读完整计划。
    const offPlan = listen<PlanSummary>("plan-changed", (e) => {
      if (disposed) return;
      const summary = e.payload;
      setPlanSummaries((prev) => ({ ...prev, [summary.sessionId]: summary }));
      if (summary.sessionId !== currentIdRef.current) return;
      void api
        .getPlan(summary.sessionId)
        .then((p) => {
          if (!disposed && currentIdRef.current === summary.sessionId) {
            setPlan(p);
          }
        })
        .catch(() => {});
    });
    return () => {
      disposed = true;
      void offFinished.then((fn) => fn()).catch(() => {});
      void offContinued.then((fn) => fn()).catch(() => {});
      void offRuns.then((fn) => fn()).catch(() => {});
      void offPlan.then((fn) => fn()).catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /**
   * 换会话时重读后台运行列表。运行表在后端内存里，这里是它的镜像；
   * 进程退出后这些运行就没了，所以也不从库里补。
   */
  useEffect(() => {
    setStoppingRuns([]);
    if (!currentId) {
      setSubagentRuns([]);
      return;
    }
    let alive = true;
    void api
      .listSubagentRuns(currentId)
      .then((runs) => {
        if (alive) setSubagentRuns(runs);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [currentId]);

  /**
   * 换会话时重读计划。深度AI 关着就没有计划可读，也顺手清掉上一条会话的
   * 展示——不然关掉深度AI 之后旧计划还会挂在顶部状态栏里。
   */
  useEffect(() => {
    if (!currentId || deep?.enabled !== true) {
      setPlan(null);
      return;
    }
    const sid = currentId;
    let alive = true;
    // 换会话时先清掉上一条的展示：读得慢或读失败时，不能把旧计划挂在
    // 新会话的状态栏里。
    setPlan(null);
    void api
      .getPlan(sid)
      .then((p) => {
        if (alive && currentIdRef.current === sid) setPlan(p);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [currentId, deep?.enabled]);

  /** 重读所有会话的计划摘要（启动、深度AI 开关变化后）。 */
  const refreshPlanSummaries = useCallback(() => {
    if (deep?.enabled !== true) {
      setPlanSummaries({});
      return;
    }
    void api
      .listPlanSummaries()
      .then((list) => {
        const next: Record<string, PlanSummary> = {};
        for (const p of list) next[p.sessionId] = p;
        setPlanSummaries(next);
      })
      .catch(() => {});
  }, [deep?.enabled]);

  useEffect(() => {
    refreshPlanSummaries();
  }, [refreshPlanSummaries]);

  /**
   * 重读外部任务。中转插件关着时后端返回空数组，所以这个函数同时也是
   * 「插件关了就把看板上的外部任务清掉」的路径。
   */
  const refreshRelayTasks = useCallback(() => {
    void api
      .listRelayTasks()
      .then(setRelayTasks)
      .catch(() => {});
  }, []);

  useEffect(() => {
    refreshRelayTasks();
    let disposed = false;
    const off = listen("relay-changed", () => {
      if (!disposed) refreshRelayTasks();
    });
    return () => {
      disposed = true;
      void off.then((fn) => fn()).catch(() => {});
    };
  }, [refreshRelayTasks]);

  // 深度AI 关掉后计划不存在了，看板跟着收起（状态栏的计划条也整块不渲染）。
  useEffect(() => {
    if (deep?.enabled !== true) {
      setBoardOpen(false);
      setBoardNotice(null);
    }
  }, [deep?.enabled]);

  /** 会话删掉之后，它的摘要和后台运行都不该继续留在左栏里。 */
  useEffect(() => {
    if (sessions.length === 0) return;
    const ids = new Set(sessions.map((s) => s.id));
    setPlanSummaries((prev) => {
      let changed = false;
      const next: Record<string, PlanSummary> = {};
      for (const [sid, summary] of Object.entries(prev)) {
        if (ids.has(sid)) next[sid] = summary;
        else changed = true;
      }
      return changed ? next : prev;
    });
    setAllSubagentRuns((prev) => {
      const next = prev.filter((r) => ids.has(r.parentSessionId));
      return next.length === prev.length ? prev : next;
    });
  }, [sessions]);

  /** 重读所有会话的后台运行；左栏状态点用，不跟着当前会话走。 */
  const refreshAllSubagentRuns = useCallback(() => {
    void api
      .listAllSubagentRuns()
      .then(setAllSubagentRuns)
      .catch(() => {});
  }, []);

  useEffect(() => {
    refreshAllSubagentRuns();
  }, [refreshAllSubagentRuns]);

  // ─────────────────────────── 内嵌工具进程 ───────────────────────────

  /**
   * 重新对齐进程列表。单飞 + 尾随一次：事件和命令返回可能挨着来，
   * 并发读只会让旧结果盖新结果。
   */
  async function refreshProcesses(quiet = false) {
    if (processesRefreshing.current) {
      processesAgain.current = true;
      return;
    }
    processesRefreshing.current = true;
    try {
      do {
        processesAgain.current = false;
        const list = await api.listEmbeddedProcesses();
        setProcesses(list);
      } while (processesAgain.current);
    } catch (e) {
      if (!quiet) showError(errText(e));
    } finally {
      processesRefreshing.current = false;
    }
  }

  /**
   * 后端宿主表变了（打开/关闭/关深度AI/换项目/包被移除）。
   *
   * 事件只通知“该重读了”，不携带列表：连续几次变化只发一次读请求。
   */
  useEffect(() => {
    let disposed = false;
    const unlisten = listen("extension-hosts-changed", () => {
      if (disposed) return;
      void refreshProcesses(true);
      if (extensionsOpen && currentId) {
        void api
          .listExtensions(currentId)
          .then((list) => {
            if (!disposed) setExtensions(list);
          })
          .catch(() => {});
      }
    });
    return () => {
      disposed = true;
      void unlisten.then((fn) => fn()).catch(() => {});
    };
    // 只随这两个值重挂：事件本身不需要每次渲染都重新订阅。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [extensionsOpen, currentId]);

  /** 活动进程被关掉/被后端收走时回对话。 */
  useEffect(() => {
    if (activeToolId && !processes.some((p) => p.processId === activeToolId)) {
      setActiveToolId(null);
    }
  }, [processes, activeToolId]);

  /** 每次主区域内容变了，都把「当前视图」同步给异步流程用。 */
  useEffect(() => {
    currentViewRef.current = {
      sessionId: currentId,
      toolId: activeToolId,
      // 面板没打开时（`agentEditor === null`）主区就没有这一层，哪怕左栏
      // 还停在子 Agent 列表上。
      agent:
        agentsOpen && agentEditor !== null ? { id: agentEditor.id } : null,
      // 同上：左栏停在技能列表但没选中什么时，主区没有技能这一层。
      skill: skillsOpen ? skillView : null,
      // 左栏面孔也属于「这一屏」：编辑器返回后的对话、工具窗口都带着它。
      face: agentsOpen ? "agents" : skillsOpen ? "skills" : "session",
    };
  }, [currentId, activeToolId, agentsOpen, agentEditor, skillsOpen, skillView]);

  // 落点记忆只在主区真的摆着那一屏时更新；回退到对话（skillView=null）或收起
  // 左栏都不清掉它——下次点模块还要回到原处。程序退出自然就丢了。
  useEffect(() => {
    if (skillsOpen && skillView !== null) skillLandingRef.current = skillView;
  }, [skillsOpen, skillView]);
  useEffect(() => {
    if (agentsOpen && agentEditor !== null) agentLandingRef.current = agentEditor;
  }, [agentsOpen, agentEditor]);

  /** 两屏的子 Agent 面孔一不一样：`null`（没盖）和 `{ id: null }`（新建）不同。 */
  function sameAgent(a: MainView["agent"], b: MainView["agent"]) {
    if (a === null || b === null) return a === b;
    return a.id === b.id;
  }

  /**
   * 两屏的技能一屏一不一样：编辑/审核身份是「来源 + 目录名」，两块自动化
   * 设置之间切来切去也算一次切换。
   */
  function sameSkill(a: SkillView | null | undefined, b: SkillView | null | undefined) {
    const x = a ?? null;
    const y = b ?? null;
    if (x === null || y === null) return x === y;
    if (x.kind !== y.kind) return false;
    // 新建页的身份就是它的默认落点；同一张新建页里改作用域不算换屏。
    if (x.kind === "new") {
      return y.kind === "new" && x.projectId === y.projectId;
    }
    if (x.kind === "automation") return y.kind === "automation" && x.view === y.view;
    if (x.kind === "archived") {
      return (
        y.kind === "archived" &&
        x.projectId === y.projectId &&
        x.origin === y.origin &&
        x.archiveName === y.archiveName
      );
    }
    return (
      (y.kind === "edit" || y.kind === "draft") &&
      x.projectId === y.projectId &&
      x.origin === y.origin &&
      x.dirName === y.dirName
    );
  }

  /**
   * 历史槽的左栏面孔。新记录都显式带 `face`；旧记录（或手工拼出来的）按主区
   * 那一屏推：技能屏是技能面孔、子 Agent 屏是子 Agent 面孔，其余会话面孔。
   */
  function faceOf(view: MainView): ModuleFace {
    if (view.face) return view.face;
    if (view.skill) return "skills";
    if (view.agent) return "agents";
    return "session";
  }

  function sameView(a: MainView, b: MainView) {
    return (
      a.sessionId === b.sessionId &&
      a.toolId === b.toolId &&
      sameAgent(a.agent, b.agent) &&
      sameSkill(a.skill, b.skill) &&
      faceOf(a) === faceOf(b)
    );
  }

  /**
   * 记一次用户造成的视图切换。只留一层：直接覆盖成「从哪来、到哪去」，
   * 后退/前进都在这两格之间翻。
   */
  function recordViewTransition(before: MainView, after: MainView) {
    if (sameView(before, after)) return;
    setViewNav({ views: [before, after], index: 1 });
  }

  /** 用户点了一下 AI 交互区里的工具视图；`null` = 回到对话。 */
  function showToolView(toolId: string | null) {
    // 互斥：工具窗口要摆到主区上时，子 Agent 设置和技能编辑器先退出去。
    // 但左栏面孔不动（用户 2026-12-11 定）：扩展工具窗口不算模块落点，
    // 它不改变左侧边栏——技能列表还是技能列表。
    setAgentEditor(null);
    setSkillView(null);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    const before = currentViewRef.current;
    if (before.toolId === toolId && before.agent === null && !before.skill) return;
    recordViewTransition(before, {
      ...before,
      toolId,
      agent: null,
      skill: null,
      // 工具窗口不改左栏面孔：把刚才的面孔原样带过去。
      face: faceOf(before),
    });
    setActiveToolId(toolId);
  }

  /** 工具进程关掉后，历史里指向它的那一格退化成同一个会话的对话。 */
  useEffect(() => {
    setViewNav((prev) => {
      let changed = false;
      const views = prev.views.map((v) => {
        if (v.toolId && !processes.some((p) => p.processId === v.toolId)) {
          changed = true;
          return { ...v, toolId: null };
        }
        return v;
      }) as [MainView, MainView];
      return changed ? { ...prev, views } : prev;
    });
  }, [processes]);

  /** 会话被删/归档后历史里还指着它的话，这两格就都回不去了，直接清空。 */
  useEffect(() => {
    setViewNav((prev) => {
      const dead = prev.views.some(
        (v) => v.sessionId && !sessions.some((s) => s.id === v.sessionId),
      );
      if (!dead) return prev;
      return {
        views: [
          { sessionId: null, toolId: null, agent: null },
          { sessionId: null, toolId: null, agent: null },
        ],
        index: 0,
      };
    });
  }, [sessions]);

  /**
   * 定义被删 / 深度AI 关掉后，历史里盖着它的那一格退化成同一屏的对话。
   *
   * 新建草稿（`{ id: null }`）不受影响：它本来就不指向任何一条定义；
   * 只有整个入口没了（深度AI 关）才一并撤掉。
   */
  useEffect(() => {
    setViewNav((prev) => {
      let changed = false;
      const views = prev.views.map((v) => {
        if (!v.agent) return v;
        const gone =
          !agentsAvailable ||
          (v.agent.id !== null && !subagents.some((a) => a.id === v.agent!.id));
        if (!gone) return v;
        changed = true;
        // 退化成对话时左栏停在子 Agent 列表；入口整个没了才回会话面孔。
        return { ...v, agent: null, face: agentsAvailable ? "agents" : "session" };
      }) as [MainView, MainView];
      return changed ? { ...prev, views } : prev;
    });
  }, [agentsAvailable, subagents]);

  /**
   * 深度AI 关掉后，历史里指着技能的那一格退化成同一屏的对话。
   *
   * 技能是否还存在**不拿列表判断**（2026-11-17 定）：列表按筛选加载，只包含
   * 勾选的项目，用它判活会让历史格跟着筛选无缘无故消失。真被删/归档的条目
   * 留到恢复时由 `read_skill` 失败退回对话，那时那一步就当丢了/灰掉。
   */
  useEffect(() => {
    if (skillsAvailable) return;
    setViewNav((prev) => {
      let changed = false;
      const views = prev.views.map((v) => {
        if (!v.skill) return v;
        changed = true;
        // 技能入口整个没了（深度AI 关）：连面孔一起回会话。
        return { ...v, skill: null, face: "session" };
      }) as [MainView, MainView];
      return changed ? { ...prev, views } : prev;
    });
  }, [skillsAvailable]);

  const canGoBack =
    viewNav.index === 1 && !sameView(viewNav.views[0], viewNav.views[1]);
  const canGoForward =
    viewNav.index === 0 && !sameView(viewNav.views[0], viewNav.views[1]);

  /**
   * 把主区域切到历史里给的视图，不记历史。工具进程没了就落回对话；
   * 子 Agent 定义没了（删了、深度AI 关了）就落回这一屏的对话。
   *
   * 子 Agent 设置现在是主区的一屏：它不依赖当前项目，所以可以整屏恢复
   * （左栏跟着换成子 Agent 列表，面板里的定义跟着回来）。恢复顺序很重要：
   * `loadSession` 会先退出子 Agent 面孔，所以面板必须等它读完再盖回去。
   */
  async function restoreView(view: MainView) {
    const agent =
      view.agent &&
      (view.agent.id === null ||
        (agentsAvailable && subagents.some((a) => a.id === view.agent!.id)))
        ? view.agent
        : null;
    // 技能那一格只跟深度AI 开关走，不拿按筛选加载的列表判活：列表里没有
    // 不等于条目没了（可能只是那个项目没勾选）。真没了由 `showSkillView`
    // 的读取失败退回列表并说明。
    const skillView = view.skill ?? null;
    const skill = skillView && skillsAvailable ? skillView : null;
    // 互斥（用户 2026-12-11 定）：技能/子 Agent 屏和工具窗口不能同时摆着，
    // 恢复面板时工具窗口让位。
    const toolId =
      !skill && !agent && view.toolId && processes.some((p) => p.processId === view.toolId)
        ? view.toolId
        : null;
    if (view.sessionId && view.sessionId !== currentId) {
      await loadSession(view.sessionId, toolId);
    } else {
      setActiveToolId(toolId);
    }
    if (skill) {
      setAgentsOpen(false);
      setAgentEditor(null);
      setSkillsOpen(true);
      // 左栏要展开才看得见技能列表，和子 Agent 设置同一条理由。
      updateCollapsed(false);
      await showSkillView(skill);
    } else if (agent) {
      setSkillsOpen(false);
      setSkillView(null);
      setSkillTarget(null);
      setSkillDraftTarget(null);
      setAgentsOpen(true);
      setAgentEditor({ id: agent.id });
      // 面板的左栏面孔是子 Agent 列表：左栏收着的时候也要展开，
      // 否则主区是设置面板、工具栏图标亮着，而列表整条不见了。
      updateCollapsed(false);
    } else {
      // 主区是对话或工具时，左栏面孔只能从历史里记的 `face` 来（比如编辑器
      // 返回后的对话、开着技能列表时的工具窗口）。入口没了就落回会话。
      const remembered = faceOf(view);
      const face: ModuleFace =
        (remembered === "skills" && !skillsAvailable) ||
        (remembered === "agents" && !agentsAvailable)
          ? "session"
          : remembered;
      setSkillsOpen(face === "skills");
      setSkillView(null);
      setSkillTarget(null);
      setSkillDraftTarget(null);
      setAgentsOpen(face === "agents");
      setAgentEditor(null);
      if (face !== "session") updateCollapsed(false);
    }
  }

  function goBackView() {
    if (!canGoBack || navigatingView.current) return;
    const target = viewNav.views[0];
    navigatingView.current = true;
    void restoreView(target)
      .then(() =>
        // 加载途中要是已经记了新的切换，这两格就不是刚才那一对了，别再动下标。
        setViewNav((prev) =>
          sameView(prev.views[0], target) ? { ...prev, index: 0 } : prev,
        ),
      )
      .catch((e) => showError(errText(e)))
      .finally(() => {
        navigatingView.current = false;
      });
  }

  function goForwardView() {
    if (!canGoForward || navigatingView.current) return;
    const target = viewNav.views[1];
    navigatingView.current = true;
    void restoreView(target)
      .then(() =>
        setViewNav((prev) =>
          sameView(prev.views[1], target) ? { ...prev, index: 1 } : prev,
        ),
      )
      .catch((e) => showError(errText(e)))
      .finally(() => {
        navigatingView.current = false;
      });
  }

  /** 主题工具拖「浓度」滑块时的实时预览；只覆盖三项数值，不落盘。 */
  const handleAppearancePreview = useCallback(
    (processId: string, settings: AppearancePreviewSettings | null) => {
      setAppearancePreview((prev) => {
        if (!settings) return prev?.owner === processId ? null : prev;
        return { owner: processId, settings };
      });
    },
    [],
  );

  /**
   * 发起预览的进程被关掉/被后端收走时把预览摘掉。
   *
   * 「关掉主题工具窗口」走的就是这条路：iframe 卸载时不用自己发消息，
   * 主窗口按进程号清，回到上一次「应用」过的外观。
   */
  useEffect(() => {
    setAppearancePreview((prev) =>
      prev && !processes.some((p) => p.processId === prev.owner) ? null : prev,
    );
  }, [processes]);

  /** 切到工具视图时把焦点从输入框/消息里挪走：聊天层马上变 inert，
      焦点留在一个不可交互的子树里，键盘操作会显得“按了没反应”。 */
  useEffect(() => {
    if (activeToolId === null) return;
    const active = document.activeElement;
    if (active instanceof HTMLElement) active.blur();
  }, [activeToolId]);

  /**
   * 进程没了，它没答完的确认一律按拒绝收尾——否则 iframe 里那个 Promise
   * 会永远挂着，扩展界面看起来就是“点了一下没反应”。
   */
  useEffect(() => {
    setExtensionConfirms((prev) => {
      if (prev.length === 0) return prev;
      const alive = prev.filter((req) =>
        processes.some((p) => p.processId === req.processId),
      );
      if (alive.length === prev.length) return prev;
      for (const req of prev) {
        if (!alive.includes(req)) req.resolve(false);
      }
      return alive;
    });
  }, [processes]);

  /** 关闭一个内嵌进程：后端先收，成功后界面再删；关的是活动进程就回对话。 */
  async function closeProcess(processId: string) {
    await api.closeEmbeddedProcess(processId);
    setProcesses((prev) => prev.filter((p) => p.processId !== processId));
    setActiveToolId((current) => (current === processId ? null : current));
    if (extensionsOpen && currentId) {
      void api.listExtensions(currentId).then(setExtensions).catch(() => {});
    }
  }

  /** 内嵌工具要执行写/HTTP 动作：排队，等 App 层那个唯一的确认框。 */
  function requestExtensionConfirm(
    process: EmbeddedProcessInfo,
    preview: ConfirmPreview,
  ): Promise<boolean> {
    return new Promise((resolve) => {
      setExtensionConfirms((prev) => [
        ...prev,
        {
          processId: process.processId,
          toolName: process.title || process.name,
          preview,
          resolve,
        },
      ]);
    });
  }

  function answerExtensionConfirm(allow: boolean) {
    const head = extensionConfirms[0];
    if (!head) return;
    setExtensionConfirms((prev) => prev.slice(1));
    head.resolve(allow);
  }

  // ─────────────────────────── 启动 ───────────────────────────

  useEffect(() => {
    void boot();
    // 只跑一次
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function boot() {
    try {
      // 上次直接关应用，「+ 新会话」建出来还没说话的那条会留在库里。它的
      // `updated_at` 是建的时候，通常最新——不清掉的话每次启动都会被当成
      // 「最近一条」打开，切到别的会话上也还留在侧边栏。
      //
      // 判据在后端（标题还是默认 + 零消息），这里只负责在列出会话之前跑一遍。
      // 清不掉就当没发生：多一行空会话不值得把启动流程带崩。
      await api.discardBlankSessions().catch(() => []);
      const [eps, inf, ss, dp, outs, bar, prc] = await Promise.all([
        api.listEndpoints(),
        api.appInfo(),
        api.listSessions(),
        // 读不到就当「读不到」（null），不让它把整个启动流程带崩——
        // 深度AI 是附加能力，它出问题不该让基础对话也起不来。
        api.getDeepState().catch(() => null),
        // 产出同理：它只影响那个按钮上的数字和面板，读不到就当空列表。
        api.listOutputs().catch(() => []),
        // 标题栏节点是本地引用树，和会话无关；启动就读，深度AI 关着时只是不画。
        api.listTitlebarNodes().catch(() => []),
        // 主 webview reload 后后端进程还在：把侧栏列表恢复回来。
        api.listEmbeddedProcesses().catch(() => []),
      ]);
      setEndpoints(eps);
      setInfo(inf);
      setDeep(dp);
      setOutputs(outs);
      setTitlebar(bar);
      setProcesses(prc);
      setSessions(ss);

      // 项目列表跟着深度AI 走：开关关着时后端返回空列表，这里不另外判断。
      if (dp?.enabled) void refreshProjects(true);

      // 深度AI 关着时项目区整个不显示，项目会话也就没有入口——所以启动时优先
      // 打开未分组的会话，别让用户一进来就看着一条在侧边栏里找不到的会话。
      const openable = dp?.enabled ? ss : ss.filter((s) => s.projectId === null);
      if (openable.length === 0) {
        const s = await api.createSession(newOpId());
        // 这条也是空会话：用户随后去点项目/别的会话时一样该收掉
        blankRef.current = { id: s.id, projectId: null };
        syncBlankIds();
        setSessions([s, ...ss]);
        setCurrentId(s.id);
        setCurrentSession(s);
        setCurrentArchived(false);
        setSelectedProjectId(null);
      } else {
        await openSession(openable[0].id, false);
      }

      // 没有任何接入点时直接打开设置里的 AI模型 页——首启动不用让用户去猜从哪开始
      if (eps.length === 0) openSettings("models");

      void refreshMemory();
      // 列表已经落定，从这里开始才允许自动补项目区外的兜底会话
      setBooted(true);
    } catch (e) {
      setBootError(errText(e));
    }
  }

  /**
   * 项目区外的兜底「新会话」。
   *
   * - 一条未分组会话都没有：补一条空白「新会话」，不抢当前视图；
   * - 只剩一条、而且正是刚建的空会话：把它扶正成兜底会话（从 `blankRef`
   *   挪到 `fallbackRef`，离开时不再被收掉）。
   *
   * 放在 effect 里而不是每条创建/删除路径各写一遍，是因为会话归零的入口
   * 很多（删会话、删项目、归档、挂到项目下、关深度AI……），漏一个就断。
   */
  useEffect(() => {
    if (!booted) return;
    const ungrouped = sessions.filter((s) => s.projectId === null);

    if (ungrouped.length === 1) {
      const only = ungrouped[0];
      if (blankRef.current?.id === only.id) {
        blankRef.current = null;
        fallbackRef.current = only.id;
        syncBlankIds();
      }
      return;
    }
    if (ungrouped.length > 0) return;
    if (ensuringFallback.current || creatingSession.current) return;

    ensuringFallback.current = true;
    void (async () => {
      try {
        const s = await api.createSession(newOpId());
        fallbackRef.current = s.id;
        syncBlankIds();
        setSessions((prev) =>
          prev.some((x) => x.id === s.id) ? prev : [s, ...prev],
        );
      } catch {
        // 建不出来也不能打断当前对话；下次会话列表变化会再试。
      } finally {
        ensuringFallback.current = false;
      }
    })();
  }, [booted, sessions]);

  // ─────────────────────────── 会话 ───────────────────────────

  /**
   * 收掉上一条空会话。
   *
   * `exceptId` = 正准备打开的那条：它本身可能就是这条空会话，当然不能删。
   * `projectId` = 只收这个项目下的空会话（归档/删除项目前用；别的项目的空会话
   * 不该因为这件事被牵连）。
   */
  async function discardBlank(
    exceptId: string | null = null,
    projectId: string | null = null,
  ): Promise<string | null> {
    const blank = blankRef.current;
    if (!blank) return null;
    // 用户点回了这条空会话本身：继续记着它，等下次离开时再收。
    if (blank.id === exceptId) return null;
    if (projectId !== null && blank.projectId !== projectId) return null;

    // 项目区外只剩这一条空会话：它就是兜底的新会话，不能随跳转收掉。
    // 正常会在上面的 effect 里提前转正；这里兜住 effect 还没来得及跑的那一下。
    if (blank.projectId === null) {
      const loose = sessions.filter((s) => s.projectId === null);
      if (loose.length === 1 && loose[0].id === blank.id) {
        blankRef.current = null;
        fallbackRef.current = blank.id;
        syncBlankIds();
        return null;
      }
    }

    // 小对话浮窗正停在这条空会话上：先不收，交给 `floatBlanksRef` 记着，
    // 等浮窗退出时再按原逻辑处理（用户 2026-12-21 定）。主窗口这边清掉
    // `blankRef`，免得后面新建会话时又被当成主窗口的空会话。
    if (floatSessionRef.current === blank.id) {
      blankRef.current = null;
      floatBlanksRef.current.set(blank.id, blank.projectId);
      syncBlankIds();
      return null;
    }

    blankRef.current = null;
    syncBlankIds();
    try {
      await api.deleteSession(blank.id);
    } catch {
      // 收不掉就算了：留着只是在列表里多一行「新会话」，不值得打断当前操作。
    }
    setSessions((prev) => prev.filter((s) => s.id !== blank.id));
    return blank.id;
  }

  /**
   * 小对话浮窗退出时，处理它占着的空白新会话（用户 2026-12-21 定）。
   *
   * 回到原来的逻辑：主窗口正选中哪条，哪条就留着（重新登记成主窗口的空白
   * 新会话，以后离开时照常收）；没选中的收掉；未分组只剩这一条时转成兜底
   * 新会话（和 `discardBlank` 同一套规矩）。
   */
  async function releaseFloatBlanks(keepIdOverride?: string | null) {
    if (floatBlanksRef.current.size === 0) return;
    const entries = [...floatBlanksRef.current.entries()];
    floatBlanksRef.current.clear();
    // 「在主窗口中打开」时主窗口刚切到浮窗那条会话，但 `currentIdRef` 要等下一次
    // 渲染才更新，这里由调用方直接指定要留下的那条。
    const keepId = keepIdOverride ?? currentIdRef.current;
    for (const [id, projectId] of entries) {
      // 主窗口选中了它：待在那儿。
      if (id === keepId) {
        if (fallbackRef.current !== id) blankRef.current = { id, projectId };
        continue;
      }
      // 已经是兜底会话：本来就不收。
      if (fallbackRef.current === id) continue;
      // 项目区外只剩这一条空会话：扶正成兜底（和 `discardBlank` 一致）。
      if (projectId === null) {
        const loose = sessions.filter((s) => s.projectId === null);
        if (loose.length === 1 && loose[0].id === id) {
          fallbackRef.current = id;
          continue;
        }
      }
      try {
        await api.deleteSession(id);
      } catch {
        // 收不掉就算了，和 `discardBlank` 一样不打断操作。
      }
      setSessions((prev) => prev.filter((s) => s.id !== id));
      forgetSessionUi(id);
    }
    syncBlankIds();
  }

  /**
   * 把一条会话装进 AI 交互区。**不记视图历史**——调用方决定这一次算不算
   * 用户的一次视图切换：翻历史、删除/归档后的兜底切换都不该记。
   *
   * `toolId` 只给「上一视图」恢复用：会话内容读完再把那个内嵌工具盖回去，
   * 避免先给用户闪一下对话。
   */
  async function loadSession(id: string, toolId: string | null = null) {
    // 装进来的是新的 AI 交互界面：子 Agent 设置这个面孔先退出去，否则面板
    // 还盖在上面，用户看到的主区就不是刚装进来的这条会话（工具栏和左栏却
    // 已经跟着这条会话走了）。
    setAgentsOpen(false);
    setAgentEditor(null);
    // 技能编辑器同理：它盖在主区上，装进来的是另一条会话的对话。
    setSkillsOpen(false);
    setSkillView(null);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    // 换会话先回对话，不动进程列表/iframe：内嵌工具切到后台继续跑。
    setActiveToolId(null);
    await discardBlank(id);
    const d = await api.loadSession(id);
    setCurrentId(id);
    setCurrentSession(d.session);
    setCurrentArchived(d.archived);
    // 归档项目不在树里，别在侧边栏选着一个看不见的东西。
    setSelectedProjectId(d.archived ? null : d.session.projectId);
    setMessages(d.messages);
    setSessionSummary(d.summary);
    setCompactions(d.compactions);
    // **不清 pending**：这条会话可能正在后台流式输出，切回来要接着看到。
    // 别的会话的流本来就不在这个名字下，用户切走时各自保留。
    clearNotices();
    // 状态栏沿用这个会话最后一条回复的速度，而不是空着
    const lastAssistant = [...d.messages].reverse().find((m) => m.role === "assistant");
    setLastStats(lastAssistant?.stats ?? null);
    setActiveToolId(toolId);
  }

  /**
   * 用户切会话。`record=false` 给内部兜底用（启动、删会话/项目后换一条），
   * 那些不是用户点的「视图切换」，记进历史只会留下一条回不去的会话。
   */
  async function openSession(id: string, record = true) {
    const before = currentViewRef.current;
    await loadSession(id);
    if (record) {
      recordViewTransition(before, {
        sessionId: id,
        toolId: null,
        agent: null,
        skill: null,
        face: "session",
      });
    }
  }

  /**
   * 新建会话。`projectId` 为空 = 未分组（用设置里的全局工作目录）。
   *
   * 不传 `projectId`（侧边栏按钮、Ctrl+N、`/new`）= 跟随当前选中的项目。
   * 但如果眼前就是项目区外的兜底「新会话」，它本身就是新会话，不再建第二条。
   *
   * 放在项目下时，这条会话的工作目录就是项目目录——这条规矩由后端按会话解析，
   * 前端不需要把路径带过去（见 `deep::gate`）。
   */
  async function newSession(
    projectId?: string | null,
    record = true,
  ): Promise<{ id: string | null; error?: string }> {
    // 上一把新建还没落定时再点，是同一个意图的重复投递，不另起一次。
    if (creatingSession.current) return { id: currentIdRef.current };
    const explicit = projectId !== undefined;

    // 兜底的新会话已经被选中：它自己就是「新会话」，再点新建没有意义。
    // 还没被 effect 转正的那一下也算——项目区外只有它这一条空会话时同样不建。
    const loneBlank =
      blankRef.current?.id === currentId &&
      sessions.every((s) => s.projectId !== null || s.id === currentId);
    if (
      !explicit &&
      currentId !== null &&
      (fallbackRef.current === currentId || loneBlank)
    ) {
      return { id: currentId };
    }

    const before = currentViewRef.current;

    // 不在前端校验项目还在不在：刚创建/刚恢复的项目在这一帧的 `projects` 里
    // 还没有，前端一判就会把会话建到未分组去。项目是否可用由后端说了算
    // （`project::create_session` 会拒掉归档或不存在的项目）。
    const pid = (explicit ? projectId : selectedProjectId) ?? null;
    // op_id 标的是「这一次新建」这个意图：传输层重复投递同一个 id 只会建一个会话，
    // 用户再点一次则是新意图，理应得到新会话。
    const opId = newOpId();
    creatingSession.current = true;
    setActiveToolId(null);
    // 新建会话是换一整屏：子 Agent 设置 / 技能编辑器（如果盖着）跟着退出去。
    setAgentsOpen(false);
    setAgentEditor(null);
    setSkillsOpen(false);
    setSkillView(null);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    try {
      await discardBlank();
      const s = pid
        ? await api.createProjectSession(pid, opId)
        : await api.createSession(opId);
      blankRef.current = { id: s.id, projectId: pid };
      syncBlankIds();
      setSessions((prev) => [s, ...prev]);
      setCurrentId(s.id);
      setCurrentSession(s);
      setCurrentArchived(false);
      setSelectedProjectId(pid);
      setMessages([]);
      setSessionSummary(null);
      setCompactions([]);
      setPendingFor(s.id, null);
      setLastStats(null);
      clearNotices();
      if (record) {
        recordViewTransition(before, {
          sessionId: s.id,
          toolId: null,
          agent: null,
          skill: null,
          face: "session",
        });
      }
      notifySessionsChanged();
      return { id: s.id };
    } catch (e) {
      const msg = errText(e);
      showError(msg);
      return { id: null, error: msg };
    } finally {
      creatingSession.current = false;
    }
  }

  /** 删除会话。抛出的错误由调用方（删除确认框）显示在框里。 */
  async function deleteSession(id: string): Promise<string | null> {
    // 删除会连带停掉这条会话正在跑的一轮；那一路的 invoke 会以「已中断」
    // 回来。先按「用户主动停」标记，别让收尾把它当成模型失败弹出来。
    abortedRef.current.add(id);
    await api.deleteSession(id);
    if (blankRef.current?.id === id) blankRef.current = null;
    // 删的正是兜底会话：释放掉，列表归零后由 effect 再补一条新的。
    if (fallbackRef.current === id) fallbackRef.current = null;
    floatBlanksRef.current.delete(id);
    syncBlankIds();
    const rest = sessions.filter((s) => s.id !== id);
    setSessions(rest);
    forgetSessionUi(id);
    let nextId: string | null = currentId;
    if (id === currentId) {
      if (rest.length > 0) {
        nextId = rest[0].id;
        await openSession(rest[0].id, false);
      }
      // 删掉的是最后一条：还在哪个项目里就在那个项目下再建一条
      else {
        const r = await newSession(selectedProjectId, false);
        nextId = r.id;
      }
    }
    // 浮窗口停在被删的那条上时要换去哪条；主窗口自己改会话不广播，只有这里带着走。
    notifySessionsChanged(id, nextId);
    // 产出记录不跟着会话删（那是用户的东西），但列表里的「会话」一栏和
    // 「回到对话」会变——重读一遍，别让面板显示一个已经不存在的会话名。
    void refreshOutputs(true);
    // 记忆面板的跳转按钮也要跟着失效。存在性是后端算的，不重读就还是旧的。
    if (memoryOpen) void refreshMemory(true);
    return nextId;
  }

  /** 改名。抛出的错误由调用方（重命名窗口）显示在框里。 */
  async function renameSession(id: string, title: string) {
    await api.renameSession(id, title);
    // 改过名就不是「新会话」了，别再把它当空会话收掉
    if (blankRef.current?.id === id) blankRef.current = null;
    // 兜底会话也一样：有了名字就是普通会话，不再需要兜底身份
    if (fallbackRef.current === id) fallbackRef.current = null;
    floatBlanksRef.current.delete(id);
    syncBlankIds();
    setSessions((prev) => prev.map((s) => (s.id === id ? { ...s, title } : s)));
    setCurrentSession((c) => (c && c.id === id ? { ...c, title } : c));
    notifySessionsChanged();
  }

  /**
   * 置顶 / 取消置顶的干活那半边：失败时抛出，由调用方决定怎么报
   * （主窗口写错误横幅，浮窗把错误显示在它自己的提示里）。
   */
  async function applySessionPinned(id: string, pinned: boolean) {
    await api.setSessionPinned(id, pinned);
    // 置顶了一条还没说话的「新会话」（和改名同一个道理）：用户已经明确要
    // 留它，别再在切走时把它当空会话收掉。后端启动清理也按 pinned 放行。
    if (pinned) {
      const hadBlank = blankRef.current?.id === id;
      if (hadBlank) blankRef.current = null;
      const hadFloatBlank = floatBlanksRef.current.delete(id);
      if (hadBlank || hadFloatBlank) syncBlankIds();
    }
    setSessions((prev) =>
      prev.map((s) => (s.id === id ? { ...s, pinned } : s)),
    );
    setCurrentSession((c) => (c && c.id === id ? { ...c, pinned } : c));
    notifySessionsChanged();
  }

  /**
   * 置顶 / 取消置顶。只改排序，不动会话的更新时间：
   * 后端也不写 `updated_at`，两边保持一致。
   */
  async function setSessionPinned(id: string, pinned: boolean) {
    try {
      await applySessionPinned(id, pinned);
    } catch (e) {
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 告诉小对话浮窗：会话列表 / 标题 / 置顶变了，该重读自己那条。
   * 主窗口自己切会话不走这里——浮窗停在它自己那条上（用户 2026-12-21 定）。
   */
  function notifySessionsChanged(
    deletedId?: string | null,
    switchTo?: string | null,
  ) {
    emitBridge<SessionsChangedPayload>(EV_SESSIONS_CHANGED, {
      origin: MAIN_LABEL,
      deletedId: deletedId ?? null,
      switchTo: switchTo ?? null,
    });
  }

  /** 打开某条会话的重命名窗口（左栏 `···` 和标题铅笔共用）。 */
  function openSessionRename(id: string) {
    const s =
      sessions.find((x) => x.id === id) ??
      (currentSession?.id === id ? currentSession : null);
    if (s) setSessionRename(s);
  }

  /** 打开删除会话的确认框；确认之后才走 `deleteSession`。 */
  function openSessionDelete(id: string) {
    const s =
      sessions.find((x) => x.id === id) ??
      (currentSession?.id === id ? currentSession : null);
    if (s) setSessionDelete(s);
  }

  // ─────────────────────────── 项目 ───────────────────────────

  /** 重读两个项目列表。`quiet` = 失败不弹横幅（后台刷新用）。 */
  async function refreshProjects(quiet = false) {
    try {
      const [live, archived] = await Promise.all([
        api.listProjects(),
        api.listArchivedProjects(),
      ]);
      setProjects(live);
      setArchivedProjects(archived);
    } catch (e) {
      if (!quiet) setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  // ─────────────────────── 子 Agent（全局定义 + 项目应用）───────────────────────

  /** 读工具目录。只读一次，之后新建/编辑都用它。 */
  function refreshAgentCatalog() {
    if (agentCatalogLoading) return;
    setAgentCatalogLoading(true);
    void api
      .subagentToolCatalog()
      .then(setAgentCatalog)
      .catch((e) => setAgentNotice({ kind: "error", text: errText(e) }))
      .finally(() => setAgentCatalogLoading(false));
  }

  /** 读全部定义（每条的 `projectIds` 就是它应用到的项目）。`quiet` = 失败不弹横幅。 */
  async function refreshSubagents(quiet = true) {
    try {
      const list = await api.listSubagents();
      setSubagents(list);
      // 返回值给「刚点开模块还要选落点」那一步用：state 要等下一次渲染才更新，
      // 这里直接把读到的列表带回去，避免把「还没读到」当成「一条都没有」。
      return list;
    } catch (e) {
      if (!quiet) setAgentNotice({ kind: "error", text: errText(e) });
      return null;
    }
  }

  /**
   * 重读这段对话的后台运行。结果只认**当前**会话：中途切走了就丢掉，
   * 免得把上一个会话的运行画到这一屏上来。
   */
  function applySubagentRuns(sid: string, runs: SubagentRun[]) {
    if (currentIdRef.current !== sid) return;
    setSubagentRuns(runs);
    // 已经不在列表里的运行不必再记着「停止中」。
    setStoppingRuns((prev) => prev.filter((id) => runs.some((r) => r.id === id)));
  }

  /** 主动读一次（换会话、点了停止之后兜底）。 */
  function loadSubagentRuns(sid: string | null = currentId) {
    if (!sid) {
      setSubagentRuns([]);
      return;
    }
    void api
      .listSubagentRuns(sid)
      .then((runs) => applySubagentRuns(sid, runs))
      .catch(() => {});
  }

  /**
   * 停掉一条后台运行。
   *
   * 这一下只是把取消令牌点着；真正的收尾（回灌一条「已停止」的通知、撤掉
   * 登记）由后端那条任务自己做完。所以行不会立刻消失——在它收尾之前显示
   * 「停止中…」，这是实话。
   */
  async function stopSubagentRun(runId: string) {
    setStoppingRuns((prev) => (prev.includes(runId) ? prev : [...prev, runId]));
    try {
      await api.cancelSubagentRun(runId);
    } catch (e) {
      setStoppingRuns((prev) => prev.filter((id) => id !== runId));
      showError(errText(e));
      return;
    }
    loadSubagentRuns();
  }

  /** 停掉这段对话下的全部后台运行。 */
  async function stopAllSubagentRuns() {
    if (!currentId) return;
    setStoppingRuns(subagentRuns.map((r) => r.id));
    try {
      await api.cancelSubagentRuns(currentId);
    } catch (e) {
      showError(errText(e));
    }
    loadSubagentRuns();
  }

  /**
   * 点工具栏「项目与会话 / 会话」：左栏换回项目/会话面孔，主区落回当前会话。
   *
   * 用户 2026-12-11 定：点模块不再用来收起左栏（收起走左栏自己的按钮），
   * 点击一律回到该模块的落点。会话的落点就是当前会话的对话，所以技能屏、
   * 子 Agent 设置屏和工具窗口都先退出去。
   */
  function enterSessionModule() {
    updateCollapsed(false);
    const before = currentViewRef.current;
    setSkillsOpen(false);
    setSkillView(null);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    setArchivedDetail(null);
    setAgentsOpen(false);
    setAgentEditor(null);
    setActiveToolId(null);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: null,
      skill: null,
      face: "session",
    });
  }

  /**
   * 点工具栏「子 Agent」：左栏换面孔，主区**同时**落到这个模块的落点。
   *
   * 落点优先级（用户 2026-12-11 定）：运行期记住的上一次那一屏 → 左栏第一个
   * 子 Agent → 一个都没有就打开新建页。点击不再用来收起左栏；收起走左栏
   * 品牌行的收起按钮。
   */
  async function enterAgentsModule() {
    if (!agentsAvailable) return;
    updateCollapsed(false);
    setSkillsOpen(false);
    setSkillView(null);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    setActiveToolId(null);
    setAgentNotice(null);
    const before = currentViewRef.current;
    setAgentsOpen(true);
    // 已经摆着某个落点：点模块只是回到它，不换屏。
    if (agentEditor !== null) {
      recordViewTransition(before, {
        ...before,
        toolId: null,
        agent: agentEditor,
        skill: null,
        face: "agents",
      });
      return;
    }
    // 左栏列表还没读过：先读一次再决定落点，别把「还没读到」当成「没有」。
    let list = subagents;
    if (!agentsOpen) {
      const fresh = await refreshSubagents();
      if (fresh) list = fresh;
    }
    const remembered = agentLandingRef.current;
    const target =
      remembered &&
      (remembered.id === null ||
        list.some((agent) => agent.id === remembered.id))
        ? remembered
        : list.length > 0
          ? { id: list[0].id }
          : { id: null };
    setAgentEditor(target);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: target,
      skill: null,
      face: "agents",
    });
  }

  /**
   * 点开 / 切换正在编辑的子 Agent。面板是主区的一屏，所以这一步算一次
   * 视图切换：上一视图能回到点开之前（对话、工具视图或另一条定义）。
   *
   * `{ id: null }` = 新建草稿，按用户 2026-11-14 定的也算一屏；回来时是
   * 一张空表单，和「切走就丢草稿」的既有规矩一致。
   */
  function showAgentEditor(editor: { id: string | null }) {
    const before = currentViewRef.current;
    setActiveToolId(null);
    setAgentsOpen(true);
    setAgentEditor(editor);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: { id: editor.id },
      skill: null,
      face: "agents",
    });
  }

  /** 面板里点「返回 / 取消」：左栏仍是子 Agent 列表，主区回到对话。 */
  function leaveAgentEditor() {
    const before = currentViewRef.current;
    setAgentEditor(null);
    recordViewTransition(before, { ...before, agent: null, face: "agents" });
  }

  /** 左栏的「返回项目与会话」。 */
  function closeAgents() {
    leaveAgentEditor();
    setAgentsOpen(false);
  }

  async function saveSubagent(draft: SubagentDraft) {
    const editingBuiltIn =
      agentEditor?.id != null &&
      subagents.find((a) => a.id === agentEditor.id)?.builtIn === true;
    const saved = agentEditor?.id
      ? editingBuiltIn
        ? await api.setSubagentProjects(agentEditor.id, draft.projectIds)
        : await api.updateSubagent(agentEditor.id, draft)
      : await api.createSubagent(draft);
    setSubagents((prev) => {
      const i = prev.findIndex((x) => x.id === saved.id);
      if (i < 0) return [...prev, saved];
      return prev.map((x) => (x.id === saved.id ? saved : x));
    });
    setAgentEditor({ id: saved.id });
    // 刚保存的草稿在历史里还记着「新建」：它现在就是这条新定义，别让
    // 下一视图恢复出一张空表单。
    setViewNav((prev) => {
      const views = prev.views.map((v) =>
        v.agent && v.agent.id === null ? { ...v, agent: { id: saved.id } } : v,
      ) as [MainView, MainView];
      return { ...prev, views };
    });
    setAgentNotice({ kind: "info", text: `子 Agent「${saved.name}」已保存。` });
  }

  async function removeSubagent(id: string) {
    await api.deleteSubagent(id);
    setSubagents((prev) => prev.filter((x) => x.id !== id));
    if (agentEditor?.id === id) setAgentEditor(null);
  }

  async function copySubagent(id: string) {
    try {
      const copy = await api.duplicateSubagent(id);
      setSubagents((prev) => [...prev, copy]);
      showAgentEditor({ id: copy.id });
      setAgentNotice({ kind: "info", text: `已经复制出「${copy.name}」。` });
    } catch (e) {
      setAgentNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 内置定义只读：停用/启用直接落库，不经过「保存」。 */
  async function setSubagentEnabled(id: string, enabled: boolean) {
    const saved = await api.setSubagentEnabled(id, enabled);
    setSubagents((prev) => prev.map((x) => (x.id === saved.id ? saved : x)));
    setAgentNotice({
      kind: "info",
      text: enabled
        ? `子 Agent「${saved.name}」已启用。`
        : `子 Agent「${saved.name}」已停用。`,
    });
  }

  // ── 技能 ──────────────────────────────────────────────────

  /**
   * 重读技能列表、待审核草稿和归档。`quiet` = 失败不弹横幅（后台刷新用）。
   *
   * 读取范围跟着左栏筛选走：项目技能只读勾选的项目；全局技能永远读（要和项目
   * 做同名比较，取消勾选只是不显示）；全局草稿只在勾选全局时读；归档只在勾了
   * 「归档技能」时读，没勾时清空。模型/提示词索引那边仍然只看当前会话的项目 +
   * 全局，这一层不把列表范围带过去。
   */
  async function refreshSkills(quiet = true) {
    const filter = skillFilterRef.current;
    const seq = ++skillListRequest.current;
    try {
      const [list, drafts, archived] = await Promise.all([
        api.listSkills({ projectIds: filter.projects }),
        api.listSkillDrafts({
          projectIds: filter.projects,
          includeGlobal: filter.global,
        }),
        filter.archived
          ? api.listArchivedSkills({
              projectIds: filter.projects,
              includeGlobal: filter.global,
            })
          : Promise.resolve([] as ArchivedSkillListItem[]),
      ]);
      if (seq !== skillListRequest.current) return;
      setSkillList(list);
      setSkillDrafts(drafts);
      setSkillArchived(archived);
      // 同上：给刚点开模块选落点那一步用，不依赖下一次渲染的闭包值。
      return { list, drafts, archived };
    } catch (e) {
      if (seq !== skillListRequest.current) return;
      if (!quiet) setSkillNotice({ kind: "error", text: errText(e) });
      return null;
    }
  }

  /**
   * 技能导入窗口报告结果：关窗、刷新列表、给一条回执。
   * 用户主动导入，读列表失败要让他看见（`quiet = false`）；同名跳过不算失败。
   */
  function skillImported(report: SkillImportReport) {
    setSkillImportOpen(false);
    void refreshSkills(false);
    const parts: string[] = [];
    if (report.imported > 0) parts.push(`已导入 ${report.imported} 条技能`);
    if (report.skipped.length > 0) {
      parts.push(`跳过同名 ${report.skipped.length} 条`);
    }
    if (report.failed.length > 0) {
      const names = report.failed.map((item) => item.dirName).join("、");
      setSkillNotice({
        kind: "error",
        text: `${
          parts.length > 0 ? `${parts.join("，")}；` : ""
        }${report.failed.length} 条没导进来：${names}。${report.failed[0].error}`,
      });
      return;
    }
    setSkillNotice({
      kind: "info",
      text: parts.length > 0 ? `${parts.join("，")}。` : "没有导入任何技能。",
    });
  }

  /**
   * 点工具栏「技能」：左栏换面孔，主区**同时**落到这个模块的落点。
   *
   * 落点优先级（用户 2026-12-11 定）：运行期记住的那一条 → 左栏筛选后第一个
   * （在用 → 归档 → 待审核，和侧栏显示顺序一致）→ 一个都没有就打开新建页。
   * 「有」只按筛选结果算；搜索框、分区折叠这类侧栏本地状态不参与。
   */
  async function enterSkillsModule() {
    if (!skillsAvailable) return;
    updateCollapsed(false);
    setAgentsOpen(false);
    setAgentEditor(null);
    setActiveToolId(null);
    setSkillNotice(null);
    const before = currentViewRef.current;
    const wasOpen = skillsOpen;
    setSkillsOpen(true);
    // 已经摆着某一屏技能：点模块只是回到它，不换屏。
    if (wasOpen && skillView !== null) {
      recordViewTransition(before, {
        ...before,
        toolId: null,
        agent: null,
        skill: skillView,
        face: "skills",
      });
      return;
    }
    // 左栏列表还没读过：先读一次再决定落点，别把「还没读到」当成「没有」。
    let list = skillList;
    let drafts = skillDrafts;
    let archived = skillArchived;
    if (!wasOpen) {
      const fresh = await refreshSkills();
      if (fresh) ({ list, drafts, archived } = fresh);
    }
    const remembered = skillLandingRef.current;
    if (remembered && skillLandingVisible(remembered, list, drafts, archived)) {
      void showSkillView(remembered);
      recordViewTransition(before, {
        ...before,
        toolId: null,
        agent: null,
        skill: remembered,
        face: "skills",
      });
      return;
    }
    const first = firstVisibleSkillView(list, drafts, archived);
    if (first) {
      void showSkillView(first);
      recordViewTransition(before, {
        ...before,
        toolId: null,
        agent: null,
        skill: first,
        face: "skills",
      });
      return;
    }
    openNewSkill();
  }

  /** 记忆里的那一屏还在不在「筛选后的左栏」里。不在就按规则回落。 */
  function skillLandingVisible(
    view: SkillView,
    list: SkillListItem[],
    drafts: SkillDraftListItem[],
    archived: ArchivedSkillListItem[],
  ): boolean {
    if (view.kind === "new") return true;
    if (view.kind === "automation") {
      return skillFilter.automation.includes(view.view);
    }
    if (!isScopeSelected(view.projectId, skillFilter)) return false;
    if (view.kind === "archived") {
      return (
        skillFilter.archived &&
        archived.some(
          (item) =>
            item.projectId === view.projectId &&
            item.origin === view.origin &&
            item.archiveName === view.archiveName,
        )
      );
    }
    return view.kind === "edit"
      ? list.some(
          (item) =>
            item.projectId === view.projectId &&
            item.origin === view.origin &&
            item.dirName === view.dirName,
        )
      : drafts.some(
          (item) =>
            item.projectId === view.projectId &&
            item.origin === view.origin &&
            item.dirName === view.dirName,
        );
  }

  /**
   * 筛选后左栏的第一个技能，顺序照侧栏显示：在用技能（置顶的浮到最上面）→
   * 归档技能（只在筛选勾了归档时）→ 待审核。
   */
  function firstVisibleSkillView(
    list: SkillListItem[],
    drafts: SkillDraftListItem[],
    archived: ArchivedSkillListItem[],
  ): SkillView | null {
    const pins = readSkillPins();
    const visible = filterSkills(list, skillFilter).sort((a, b) => {
      const ap = pins.has(skillKey(a.projectId, a.origin, a.dirName)) ? 0 : 1;
      const bp = pins.has(skillKey(b.projectId, b.origin, b.dirName)) ? 0 : 1;
      return ap - bp;
    });
    const skill = visible[0];
    if (skill) {
      return {
        kind: "edit",
        projectId: skill.projectId,
        projectName: skill.projectName,
        origin: skill.origin,
        dirName: skill.dirName,
      };
    }
    if (skillFilter.archived) {
      const item = archived.find((entry) =>
        isScopeSelected(entry.projectId, skillFilter),
      );
      if (item) {
        return {
          kind: "archived",
          projectId: item.projectId,
          projectName: item.projectName,
          origin: item.origin,
          archiveName: item.archiveName,
        };
      }
    }
    const draft = filterDrafts(drafts, skillFilter)[0];
    if (draft) {
      return {
        kind: "draft",
        projectId: draft.projectId,
        projectName: draft.projectName,
        origin: draft.origin,
        dirName: draft.dirName,
      };
    }
    return null;
  }

  /** 新建技能的默认落点：当前会话的项目；没有就跟随左栏选中的项目；再没有=全局。 */
  function defaultNewSkillProjectId(): string | null {
    const candidate = current?.projectId ?? selectedProjectId ?? null;
    return candidate &&
      projects.some(
        (project) => project.id === candidate && project.archivedAt === null,
      )
      ? candidate
      : null;
  }

  /** 打开新建技能页（导入图标旁的 `＋`，或模块没有可落的技能时自动打开）。 */
  function openNewSkill() {
    if (!skillsAvailable) return;
    updateCollapsed(false);
    setAgentsOpen(false);
    setAgentEditor(null);
    setActiveToolId(null);
    const projectId = defaultNewSkillProjectId();
    const before = currentViewRef.current;
    const view: SkillView = {
      kind: "new",
      projectId,
      projectName: projectNameOf(projectId),
    };
    setSkillsOpen(true);
    setSkillView(view);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    setArchivedDetail(null);
    setSkillNotice(null);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: null,
      skill: view,
      face: "skills",
    });
  }

  /**
   * 把主区切到某一屏技能，并读它的正文。**不记视图历史**——记不记由调用方
   * 决定（用户点的那一下记，恢复历史不记）。
   *
   * 读失败时在技能界面里说明，编辑器留在空态：比悄悄退回列表好查。
   */
  async function showSkillView(view: SkillView) {
    const seq = ++skillRequest.current;
    setSkillView(view);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    setArchivedDetail(null);
    // 自动化面板自己按会话去读设置，这里没有要读的技能正文；新建页本来就是
    // 一张空表单，也没有要读的条目。
    if (view.kind === "automation" || view.kind === "new") return;
    try {
      if (view.kind === "edit") {
        const detail = await api.readSkill({
          projectId: view.projectId,
          scope: view.origin === "global" ? "global" : "project",
          origin: view.origin,
          name: view.dirName,
        });
        if (seq !== skillRequest.current) return;
        setSkillTarget(detail);
      } else if (view.kind === "draft") {
        const detail = await api.readSkillDraft({
          projectId: view.projectId,
          scope: view.origin === "global" ? "global" : "project",
          origin: view.origin,
          name: view.dirName,
        });
        if (seq !== skillRequest.current) return;
        setSkillDraftTarget(detail);
      } else {
        const detail = await api.readArchivedSkill({
          projectId: view.projectId,
          scope: view.origin === "global" ? "global" : "project",
          origin: view.origin,
          archiveName: view.archiveName,
        });
        if (seq !== skillRequest.current) return;
        setArchivedDetail(detail);
      }
    } catch (e) {
      if (seq !== skillRequest.current) return;
      // 读不到就不留一张空表单：退回列表，由技能界面自己说明原因。
      setSkillView(null);
      setSkillNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 用户点左栏一条技能：主区换成编辑器，算一次视图切换。 */
  function selectSkill(s: SkillListItem) {
    const view: SkillView = {
      kind: "edit",
      projectId: s.projectId,
      projectName: s.projectName,
      origin: s.origin,
      dirName: s.dirName,
    };
    const before = currentViewRef.current;
    setActiveToolId(null);
    setSkillsOpen(true);
    void showSkillView(view);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: null,
      skill: view,
      face: "skills",
    });
  }

  function selectSkillDraft(d: SkillDraftListItem) {
    const view: SkillView = {
      kind: "draft",
      projectId: d.projectId,
      projectName: d.projectName,
      origin: d.origin,
      dirName: d.dirName,
    };
    const before = currentViewRef.current;
    setActiveToolId(null);
    setSkillsOpen(true);
    void showSkillView(view);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: null,
      skill: view,
      face: "skills",
    });
  }

  /** 用户点左栏一条归档：主区换成只读预览，算一次视图切换。 */
  function selectArchived(item: ArchivedSkillListItem) {
    const view: SkillView = {
      kind: "archived",
      projectId: item.projectId,
      projectName: item.projectName,
      origin: item.origin,
      archiveName: item.archiveName,
    };
    const before = currentViewRef.current;
    setActiveToolId(null);
    setSkillsOpen(true);
    void showSkillView(view);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: null,
      skill: view,
      face: "skills",
    });
  }

  /** 左栏「自动化」里点一项：主区换成设置面板，算一次视图切换。 */
  function selectAutomation(view: "review" | "curator" | "index") {
    const next: SkillView = { kind: "automation", view };
    const before = currentViewRef.current;
    setActiveToolId(null);
    setSkillsOpen(true);
    void showSkillView(next);
    recordViewTransition(before, {
      ...before,
      toolId: null,
      agent: null,
      skill: next,
      face: "skills",
    });
  }

  /** 编辑器/归档预览里点「返回 / 取消」：左栏仍是技能列表，主区回到对话。 */
  function leaveSkillEditor() {
    skillRequest.current += 1;
    const before = currentViewRef.current;
    setSkillView(null);
    setSkillTarget(null);
    setSkillDraftTarget(null);
    setArchivedDetail(null);
    recordViewTransition(before, { ...before, skill: null, face: "skills" });
  }

  /** 左栏的「返回项目与会话」。 */
  function closeSkills() {
    leaveSkillEditor();
    setSkillsOpen(false);
  }

  /**
   * 编辑器头上「归档」图标：把当前这条移进 `.archive/`。不删文件；失败原样
   * 抛给编辑器，由它的确认框显示。
   */
  async function archiveSkill() {
    if (!skillTarget || !skillView || skillView.kind !== "edit") return;
    const skill = skillTarget;
    await api.archiveSkill({
      projectId: editorProjectId(),
      scope: skill.scope,
      origin: skill.origin,
      name: skill.dirName,
    });
    // 主区跟着退出去，别留一张写不回去的表单；列表刷新后左栏「归档技能」
    // 里能找回这条（筛选勾着的情况下）。
    leaveSkillEditor();
    await refreshSkills();
    setSkillNotice({
      kind: "info",
      text: `技能「${skill.name}」已归档，可在左栏「归档技能」里找回。`,
    });
  }

  /** 归档预览头上「恢复」：挪回原来的技能目录，成功后转成编辑器打开。 */
  async function restoreArchived() {
    if (!skillView || skillView.kind !== "archived") return;
    const view = skillView;
    const saved = await api.restoreArchivedSkill({
      sessionId: null,
      projectId: view.projectId,
      scope: view.origin === "global" ? "global" : "project",
      origin: view.origin,
      archiveName: view.archiveName,
    });
    const next = skillViewOf(saved, "edit", view.projectId);
    setSkillTarget(saved);
    setSkillView(next);
    replaceSkillViewInHistory(view, next);
    await refreshSkills();
    setSkillNotice({ kind: "info", text: `技能「${saved.name}」已恢复。` });
  }

  /** 归档预览头上「删除」：彻底删掉这条归档；面板已经确认过。 */
  async function deleteArchived() {
    if (!skillView || skillView.kind !== "archived") return;
    const view = skillView;
    await api.deleteArchivedSkill({
      projectId: view.projectId,
      scope: view.origin === "global" ? "global" : "project",
      origin: view.origin,
      archiveName: view.archiveName,
    });
    leaveSkillEditor();
    await refreshSkills();
    setSkillNotice({ kind: "info", text: "归档已删除。" });
  }

  /** 左栏 `··· → 打开文件夹`：在用技能。 */
  async function revealSkillFolder(item: SkillListItem) {
    try {
      await api.revealSkillFolder({
        projectId: item.projectId,
        scope: item.origin === "global" ? "global" : "project",
        origin: item.origin,
        name: item.dirName,
      });
    } catch (e) {
      setSkillNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 左栏 `··· → 打开文件夹`（归档）：打开 `.archive/` 里那一份。 */
  async function revealArchivedFolder(item: ArchivedSkillListItem) {
    try {
      await api.revealArchivedSkillFolder({
        projectId: item.projectId,
        scope: item.origin === "global" ? "global" : "project",
        origin: item.origin,
        archiveName: item.archiveName,
      });
    } catch (e) {
      setSkillNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 左栏归档分区的 `··· → 删除`；左栏那边已经弹框确认过。 */
  async function deleteArchivedItem(item: ArchivedSkillListItem) {
    await api.deleteArchivedSkill({
      projectId: item.projectId,
      scope: item.origin === "global" ? "global" : "project",
      origin: item.origin,
      archiveName: item.archiveName,
    });
    // 主区正看着这一条就跟着退出去，别留一张已经没有内容的预览。
    if (
      skillView &&
      skillView.kind === "archived" &&
      skillView.projectId === item.projectId &&
      skillView.origin === item.origin &&
      skillView.archiveName === item.archiveName
    ) {
      leaveSkillEditor();
    }
    await refreshSkills();
    setSkillNotice({ kind: "info", text: `归档「${item.name}」已删除。` });
  }

  /** 编辑器当前那条技能属于哪个项目；全局/自动化是 `null`。 */
  function editorProjectId(): string | null {
    return skillView && (skillView.kind === "edit" || skillView.kind === "draft")
      ? skillView.projectId
      : null;
  }

  /** 项目 id → 名字；全局返回 null。 */
  function projectNameOf(id: string | null): string | null {
    if (!id) return null;
    return projects.find((project) => project.id === id)?.name ?? null;
  }

  /** 保存/采纳之后的编辑器身份：作用域可能刚换到了另一个项目或全局。 */
  function skillViewOf<K extends "edit" | "draft">(
    detail: Pick<SkillDetail, "scope" | "origin" | "dirName">,
    kind: K,
    targetProjectId: string | null,
  ): Extract<SkillView, { kind: K }> {
    const projectId = detail.scope === "project" ? targetProjectId : null;
    return {
      kind,
      projectId,
      projectName: projectNameOf(projectId),
      origin: detail.origin,
      dirName: detail.dirName,
    } as Extract<SkillView, { kind: K }>;
  }

  /** 视图历史里指向旧身份的槽换成新身份：改名/换作用域后不留旧的那一格。 */
  function replaceSkillViewInHistory(oldView: SkillView, nextView: SkillView) {
    setViewNav((prev) => ({
      ...prev,
      views: prev.views.map((view) =>
        sameSkill(view.skill, oldView) ? { ...view, skill: nextView } : view,
      ) as [MainView, MainView],
    }));
  }

  async function saveSkill(fields: SkillSaveFields) {
    if (!skillTarget) return;
    const before =
      skillView && (skillView.kind === "edit" || skillView.kind === "draft")
        ? skillView
        : null;
    const saved = await api.saveSkill({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
      description: fields.description,
      body: fields.body,
      newName: fields.name,
      targetScope: fields.scope,
      targetProjectId: fields.projectId,
    });
    const next = skillViewOf(saved, "edit", fields.projectId);
    setSkillTarget(saved);
    setSkillView(next);
    if (before) replaceSkillViewInHistory(before, next);
    await refreshSkills();
    setSkillNotice({ kind: "info", text: `技能「${saved.name}」已保存。` });
  }

  /**
   * 新建技能页点「保存」：直接落成真技能（用户 2026-12-11 定）。
   *
   * 只允许 Kivai 自己的来源：项目 → `<项目>/.kivai/skills`（origin=`kivai`），
   * 全局 → 全局技能根（origin=`global`）。`.agents` 不在这个入口里建。
   * 建完主区换成它的编辑器（阅读态），历史里那格「新建」也换成新身份。
   */
  async function createSkill(fields: SkillSaveFields) {
    if (fields.scope === "project" && !fields.projectId) {
      throw new Error("请先选择要放到哪个项目。");
    }
    const origin: SkillOrigin = fields.scope === "global" ? "global" : "kivai";
    const saved = await api.createSkill({
      projectId: fields.scope === "project" ? fields.projectId : null,
      scope: fields.scope,
      origin,
      name: fields.name,
      description: fields.description,
      body: fields.body,
    });
    const next = skillViewOf(saved, "edit", fields.projectId);
    if (skillView?.kind === "new") replaceSkillViewInHistory(skillView, next);
    setSkillTarget(saved);
    setSkillDraftTarget(null);
    setSkillView(next);
    await refreshSkills();
    setSkillNotice({ kind: "info", text: `技能「${saved.name}」已创建。` });
  }

  /** 保存草稿内容/名字/作用域，返回更新后的草稿和新身份。 */
  async function persistSkillDraft(fields: SkillSaveFields) {
    if (!skillDraftTarget) throw new Error("没有正在审核的草稿。");
    const before = skillView && skillView.kind === "draft" ? skillView : null;
    const saved = await api.saveSkillDraft({
      projectId: editorProjectId(),
      scope: skillDraftTarget.scope,
      origin: skillDraftTarget.origin,
      name: skillDraftTarget.dirName,
      description: fields.description,
      body: fields.body,
      newName: fields.name,
      targetScope: fields.scope,
      targetProjectId: fields.projectId,
    });
    const next = skillViewOf(saved, "draft", fields.projectId);
    setSkillDraftTarget(saved);
    setSkillView(next);
    if (before) replaceSkillViewInHistory(before, next);
    await refreshSkills();
    setSkillNotice({ kind: "info", text: `草稿「${saved.name}」已保存。` });
    return { draft: saved, view: next };
  }

  async function saveSkillDraft(fields: SkillSaveFields) {
    await persistSkillDraft(fields);
  }

  /** 编辑器头上那两个开关：固定（自动归档不碰）、锁定（模型不能改）。 */
  async function setSkillFlags(pinned: boolean, locked: boolean) {
    if (!skillTarget) return;
    const saved = await api.setSkillFlags({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
      pinned,
      locked,
    });
    setSkillTarget(saved);
    await refreshSkills();
  }

  /** 项目自带技能逐条交给 Kivai 维护 / 收回。 */
  async function setSkillManaged(managed: boolean) {
    if (!skillTarget) return;
    const saved = await api.setSkillManaged({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
      managed,
    });
    setSkillTarget(saved);
    await refreshSkills();
    setSkillNotice({
      kind: "info",
      text: managed
        ? `技能「${saved.name}」已交给 Kivai 维护。`
        : `技能「${saved.name}」已收回，Kivai 不再维护它。`,
    });
  }

  /** 头部开关：打开 / 关掉当前这条技能。 */
  async function setSkillEnabled(enabled: boolean) {
    if (!skillTarget) return;
    const saved = await api.setSkillEnabled({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
      enabled,
    });
    setSkillTarget(saved);
    await refreshSkills();
    setSkillNotice({
      kind: "info",
      text: enabled
        ? `技能「${saved.name}」已启用。`
        : `技能「${saved.name}」已停用，模型看不到它；文件还在原位。`,
    });
  }

  async function listSkillHistory() {
    if (!skillTarget) return [];
    return api.listSkillHistory({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
    });
  }

  async function readSkillHistory(file: string) {
    if (!skillTarget) throw new Error("没有正在编辑的技能。");
    return api.readSkillHistory({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
      file,
    });
  }

  async function restoreSkillHistory(file: string) {
    if (!skillTarget) throw new Error("没有正在编辑的技能。");
    const saved = await api.restoreSkillHistory({
      projectId: editorProjectId(),
      scope: skillTarget.scope,
      origin: skillTarget.origin,
      name: skillTarget.dirName,
      file,
    });
    setSkillTarget(saved);
    await refreshSkills();
    setSkillNotice({
      kind: "info",
      text: `技能「${saved.name}」已恢复到所选历史版本。`,
    });
    return saved;
  }

  async function acceptSkillDraft(fields: SkillSaveFields, dirty: boolean) {
    if (!skillDraftTarget) return;
    let draft = skillDraftTarget;
    let targetProjectId = draft.scope === "project" ? editorProjectId() : null;
    // 表单里有改动就先按当前值保存，再采纳——看到的和采纳的是同一份。
    if (dirty) {
      const saved = await persistSkillDraft(fields);
      draft = saved.draft;
      targetProjectId = saved.view.projectId;
    }
    const before = skillView && skillView.kind === "draft" ? skillView : null;
    const saved = await api.acceptSkillDraft({
      projectId: targetProjectId,
      scope: draft.scope,
      origin: draft.origin,
      name: draft.dirName,
    });
    await refreshSkills();
    // 采纳以后转成编辑态：草稿已经变成正式技能，用户还能接着改。
    const view = skillViewOf(saved, "edit", targetProjectId);
    setSkillView(view);
    setSkillTarget(saved);
    setSkillDraftTarget(null);
    if (before) replaceSkillViewInHistory(before, view);
    setSkillNotice({ kind: "info", text: `草稿「${saved.name}」已采纳。` });
  }

  async function discardSkillDraft() {
    if (!skillDraftTarget) return;
    const name = skillDraftTarget.name;
    await api.discardSkillDraft({
      projectId: editorProjectId(),
      scope: skillDraftTarget.scope,
      origin: skillDraftTarget.origin,
      name: skillDraftTarget.dirName,
    });
    leaveSkillEditor();
    await refreshSkills();
    setSkillNotice({ kind: "info", text: `草稿「${name}」已弃用。` });
  }

  /** 项目侧弹窗保存：只改这个项目应用哪些子 Agent。 */
  async function saveProjectAssociations(project: Project, ids: string[]) {
    await api.setProjectSubagents(project.id, ids);
    await refreshSubagents();
    setProjectAgents(null);
    setProjectNotice({
      kind: "info",
      text: `「${project.name}」的子 Agent 应用已更新。`,
    });
  }

  /** 打开一个在建项目：它最近的一条会话；一条都没有就建一条。 */
  async function openProject(projectId: string) {
    setSelectedProjectId(projectId);
    // 选中项目就等于离开当前会话，上一条空会话该收掉了
    await discardBlank();
    const list = await api.listProjectSessions(projectId);
    if (list.length > 0) await openSession(list[0].id);
    else await newSession(projectId);
  }

  /** 点项目行：在建项目打开最近会话（没有就建）；归档项目只打开最近会话，只读。 */
  async function selectProject(p: Project) {
    try {
      if (p.archivedAt !== null) {
        // 归档项目不能新建会话，也不能让它成为「当前项目」（否则顶部 + 新会话
        // 会试图往一个只读项目里写）。空会话在离开时照常收掉。
        await discardBlank();
        setSelectedProjectId(null);
        const list = await api.listProjectSessions(p.id);
        if (list.length > 0) await openSession(list[0].id);
        else
          setProjectNotice({
            kind: "info",
            text: `「${p.name}」是归档项目，没有会话可看。`,
          });
        return;
      }
      await openProject(p.id);
    } catch (e) {
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  async function createProjectSession(p: Project) {
    setSelectedProjectId(p.id);
    await newSession(p.id);
  }

  function projectCreated(p: Project) {
    // 先记下是从哪条路打开的：输入框「＋ → 项目」要给**当前**会话换归属，
    // 侧边栏「新建项目」照旧建一条新会话。
    const attachId =
      projectDialog?.mode === "create" ? projectDialog.attachSessionId ?? null : null;
    setProjects((prev) => [...prev, p]);
    setProjectDialog(null);
    if (attachId && attachId === currentId) {
      void attachCurrentSessionToProject(p, attachId);
      return;
    }
    // 新项目立刻建一条会话：用户点「创建」就是要去用它，不是先看一个空项目。
    void newSession(p.id);
  }

  /**
   * 把当前会话挂到刚建的项目下（「＋ → 项目」）。
   *
   * 只改归属，消息和模型都不动；项目目录从下一句开始生效（门禁按会话现查项目）。
   * 界面上要同步三处：会话列表里的归属、当前会话本身（决定标题栏和状态栏）、
   * 项目计数（侧边栏那一行）。刷新项目树是顺手的事，失败也不打断——
   * 真正的失败（命令没成功）会走下面的横幅。
   */
  async function attachCurrentSessionToProject(p: Project, sessionId: string) {
    try {
      await api.attachSessionToProject(sessionId, p.id);
      // 兜底的新会话被挂到项目下之后，项目区外又归零了；释放身份，
      // 让 effect 补下一条（当前会话不跟着跳走）。
      if (fallbackRef.current === sessionId) {
        fallbackRef.current = null;
        syncBlankIds();
      }
      setSessions((prev) =>
        prev.map((s) => (s.id === sessionId ? { ...s, projectId: p.id } : s)),
      );
      setCurrentSession((c) =>
        c && c.id === sessionId ? { ...c, projectId: p.id } : c,
      );
      setSelectedProjectId(p.id);
      void refreshProjects(true);
      // 归属变了 = 项目扩展的扫描根变了，后端已经把旧工具窗口关掉；管理器
      // 开着的话「窗口开着」这些标记得重读。
      if (extensionsOpen) refreshExtensionData();
      setProjectNotice({ kind: "info", text: `当前会话已经挂到「${p.name}」下。` });
    } catch (e) {
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  function projectPathChanged(p: Project, path: string) {
    setProjects((prev) =>
      prev.map((x) => (x.id === p.id ? { ...x, path, pathOk: true } : x)),
    );
    setProjectDialog(null);
    // 后端改了目录之后会关掉所有扩展窗口（项目扫描根换了）；列表里的
    // 「窗口开着」和项目扩展得重读。
    if (extensionsOpen) refreshExtensionData();
    setProjectNotice({
      kind: "info",
      text: `「${p.name}」的目录改成了 ${path}。`,
    });
  }

  /** 改名。抛出的错误由调用方（「编辑项目名称」窗口）显示在框里。 */
  async function renameProject(id: string, name: string) {
    await api.renameProject(id, name);
    setProjects((prev) => prev.map((p) => (p.id === id ? { ...p, name } : p)));
  }

  /**
   * 归档/删除之后，当前会话要是属于这个项目，就换到别处去。
   *
   * 用刚重读的 `list_sessions` 挑下一条，而不是手里的旧 `sessions`：归档项目的
   * 会话已经不在那张表里了，旧状态里还留着。
   */
  async function leaveProject(projectId: string) {
    const ss = await api.listSessions();
    setSessions(ss);
    if (currentSession?.projectId !== projectId) return;
    if (ss.length > 0) await openSession(ss[0].id, false);
    else await newSession(null, false);
  }

  /** 归档一个项目。确认框已经问过了（`ProjectConfirmDialog`）。 */
  async function archiveProject(p: Project) {
    try {
      // 空会话不该跟着归档：归档之后它就是一条只读的「新会话」，没有任何内容。
      await discardBlank(null, p.id);
      // 后端会拒绝「还有会话在生成/压缩」的归档。拒绝消息要能看见，
      // 所以把确认框收掉、把原因放到项目栏的提示里。
      await api.archiveProject(p.id);
      setProjectConfirm(null);
      if (projectAgents?.id === p.id) setProjectAgents(null);
      setProjects((prev) => prev.filter((x) => x.id !== p.id));
      setSessions((prev) => prev.filter((s) => s.projectId !== p.id));
      if (selectedProjectId === p.id) setSelectedProjectId(null);
      await refreshProjects(true);
      await leaveProject(p.id);
      void refreshOutputs(true);
      if (extensionsOpen) refreshExtensionData();
    } catch (e) {
      setProjectConfirm(null);
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 硬删一个项目（项目 + 会话 + 消息，磁盘文件不动）。 */
  async function deleteProject(p: Project) {
    // 那条空会话会跟着项目一起没掉，别再记着它
    if (blankRef.current?.projectId === p.id) {
      blankRef.current = null;
      syncBlankIds();
    }
    // 项目下的会话马上会一起没掉。它们可能有轮次在跑/排队/等确认：后端会在
    // 删除时停掉，前端这边也别再记着——并行关着时，残留的 busy 会把所有
    // 输入框锁到那一轮真正结束。中断标记让收尾别把它当成模型失败。
    const gone = sessions.filter((s) => s.projectId === p.id).map((s) => s.id);
    for (const sid of gone) abortedRef.current.add(sid);
    try {
      await api.deleteProject(p.id);
      setProjectConfirm(null);
      if (projectAgents?.id === p.id) setProjectAgents(null);
      setProjects((prev) => prev.filter((x) => x.id !== p.id));
      setSessions((prev) => prev.filter((s) => s.projectId !== p.id));
      for (const sid of gone) forgetSessionUi(sid);
      if (selectedProjectId === p.id) setSelectedProjectId(null);
      await leaveProject(p.id);
      // 项目删了 → 它到子 Agent 的关联也没了；管理列表里的「应用项目」要当场更新。
      void refreshSubagents();
      void refreshOutputs(true);
      // 项目下的会话跟着没了，记忆面板里指向它们的跳转按钮要当场失效。
      if (memoryOpen) void refreshMemory(true);
      if (extensionsOpen) refreshExtensionData();
    } catch (e) {
      setProjectConfirm(null);
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 从归档里恢复。恢复之后项目回到树里，直接打开它。 */
  async function restoreProject(p: Project) {
    try {
      await api.restoreProject(p.id);
      await refreshProjects(true);
      // 归档期间这个项目的会话被 `list_sessions` 滤掉了，恢复后必须重读一遍：
      // 手里的 `sessions` 还是归档时删过的那份，不换就会展开项目却显示「还没有会话」。
      setSessions(await api.listSessions());
      await openProject(p.id);
      setProjectNotice({
        kind: "info",
        text: `「${p.name}」已经恢复为在建项目。`,
      });
    } catch (e) {
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 深度AI 被关掉：项目区（含归档视图）、项目会话一起从界面上收走（封存）。
   * 当前会话要是挂在某个项目下，就换到一条未分组会话上。
   */
  async function sealProjects() {
    setProjects([]);
    setArchivedProjects([]);
    setSelectedProjectId(null);
    setProjectDialog(null);
    setProjectConfirm(null);
    if (!currentSession?.projectId) return;
    try {
      const ss = await api.listSessions();
      setSessions(ss);
      const loose = ss.find((s) => s.projectId === null);
      if (loose) await openSession(loose.id, false);
      else await newSession(null, false);
    } catch (e) {
      setProjectNotice({ kind: "error", text: errText(e) });
    }
  }

  async function clearCurrent() {
    if (!currentId) return;
    try {
      await api.clearSessionMessages(currentId);
      setMessages([]);
      // 后端清消息时连带删了摘要；界面这份也要一起清，否则水位线指向一条
      // 已经不存在的消息，分隔线会挂在一个不存在的 id 上。
      setSessionSummary(null);
      setCompactions([]);
      // 后端清消息时也删了计划（计划是这次对话的执行路线，对话没了路线也
      // 不成立），状态条要一起消失，左栏摘要也不能再留着。
      setPlan(null);
      setPlanSummaries((prev) => {
        if (!prev[currentId]) return prev;
        const next = { ...prev };
        delete next[currentId];
        return next;
      });
      setPendingFor(currentId, null);
      setLastStats(null);
      // 会话内容都清了，排队等着发的消息也不再发（连同失败暂停一起解除）。
      takeOutbox(currentId);
      // 消息清掉之后 `messageExists` 全变了，「回到对话」不该再指过去——
      // 重读一遍，让按钮当场消失，而不是点下去跳进一个空会话。
      void refreshOutputs(true);
      // 记忆面板同理：锚点消息没了，按钮要退化成「只打开会话」。
      if (memoryOpen) void refreshMemory(true);
      flash("这个会话的消息清掉了，AI 记住的事没动。");
    } catch (e) {
      showError(errText(e));
    }
  }

  // ─────────────────────────── 压缩会话 ───────────────────────────

  /**
   * `/compress`：把较早的消息压成摘要。
   *
   * 这是**基础功能**：不看深度AI 开关。2026-10-28 起本机工具也是基础功能，
   * 所以摘要里的文件内容/命令输出不再按开关筛，生成后一律可以注入、接着折。
   *
   * 原文一条不删——界面照常显示，水位线以下的分隔线可以展开看摘要；
   * `/uncompress` 随时恢复完整历史回放。
   *
   * `instructions` 是用户写在命令后面的额外要求（`/compress 重点保留接口约定`），
   * 只影响这次压缩的提示词，不落库、不影响下一轮的自动压缩。
   */
  async function compressCurrent(instructions?: string) {
    const sid = currentId;
    if (!sid) {
      hint("先打开一个会话再压缩。");
      return;
    }
    if (compressing.current.has(sid)) return;
    if (currentArchived) {
      hint("归档项目里的会话是只读的，不能压缩。", { tone: "danger" });
      return;
    }
    if (busy || compacting) {
      hint("等这一轮结束再压缩。");
      return;
    }
    if (compressibleCount < 4) {
      flash(
        sessionSummary
          ? "上次压缩之后还没有足够的新消息。再聊几轮再试。"
          : "消息太少：至少要有 6 条消息才能压缩（最近至少保留一问一答）。",
      );
      return;
    }

    const opId = newOpId();
    compressing.current.add(sid);
    setCompactingBySession((p) => ({ ...p, [sid]: true }));
    clearNotices();
    try {
      const s = await api.compressSession(sid, opId, instructions);
      if (currentIdRef.current === sid) {
        setSessionSummary(s);
        // 边界和摘要一起落在库里了；重读一次拿回新边界的 id/时间，别让界面
        // 自己猜。重读失败也不影响压缩已经成功这件事。
        void api
          .loadSession(sid)
          .then((d) => {
            if (currentIdRef.current === sid) {
              setSessionSummary(d.summary);
              setCompactions(d.compactions);
            }
          })
          .catch(() => {});
        flash(
          `压缩完成：较早的 ${s.coveredCount} 条消息已换成摘要，原文还在，上面的分隔线可以展开查看。`,
          { ttlMs: 5000 },
        );
      }
    } catch (e) {
      const msg = errText(e);
      if (currentIdRef.current === sid) {
        if (msg.includes("已中断")) {
          flash("压缩已取消，原来的摘要没动。");
        } else {
          showError(`压缩没做成：${msg}`);
        }
      }
    } finally {
      compressing.current.delete(sid);
      setCompactingBySession((p) => {
        if (!(sid in p)) return p;
        const copy = { ...p };
        delete copy[sid];
        return copy;
      });
    }
  }

  /** `/uncompress`：删掉摘要，下一轮重新带上完整历史。原文一直在库里。 */
  async function clearCurrentSummary() {
    if (!currentId) {
      hint("先打开一个会话。");
      return;
    }
    if (currentArchived) {
      hint("归档项目里的会话是只读的，不能取消压缩。", { tone: "danger" });
      return;
    }
    if (busy || compacting) {
      hint("等这一轮结束再取消压缩。");
      return;
    }
    if (!sessionSummary) {
      flash("这个会话没有压缩摘要。");
      return;
    }

    const sid = currentId;
    try {
      await api.clearSessionSummary(sid);
      if (currentIdRef.current === sid) {
        setSessionSummary(null);
        setCompactions([]);
        flash("已取消压缩，下一轮会重新带上完整历史。");
      }
    } catch (e) {
      if (currentIdRef.current === sid) {
        showError(`取消压缩没做成：${errText(e)}`);
      }
    }
  }

  // ─────────────────────────── 当前用哪个模型 ───────────────────────────

  // 当前会话从 `currentSession` 来（归档会话不在 `sessions` 里，见那边的说明）。
  const current = currentSession;

  /**
   * 当前这条是不是还没成立的空白「新会话」（用户 2026-11-19 定）。
   *
   * 它是状态不是内容：判据只看运行期的登记（`blankIds`），不看标题、不看
   * 消息数——用户把会话改名叫「新会话」也不该被当成占位。标题栏据此不给
   * 改名入口，左栏据此不给会话操作、并把它排到置顶前面（两边同一份判据）。
   * 发第一句话时登记被清掉，它才转成普通会话。
   */
  const blankSession = current !== null && blankIds.has(current.id);

  /**
   * 当前会话所属的项目（在建或归档）。只用来在标题栏里显示项目名和只读徽标。
   */
  const currentProject = useMemo(() => {
    const pid = current?.projectId;
    if (!pid) return null;
    return (
      projects.find((p) => p.id === pid) ??
      archivedProjects.find((p) => p.id === pid) ??
      null
    );
  }, [current, projects, archivedProjects]);

  /** 主区正在编辑的那条定义；`agentEditor.id` 为空 = 新建。 */
  const editingAgent =
    agentEditor?.id != null
      ? (subagents.find((a) => a.id === agentEditor.id) ?? null)
      : null;

  // 入口消失（关深度AI）时把子 Agent 视图一起收掉；否则左栏还停在子 Agent
  // 列表上，而工具栏的入口已经没了。打开时统一在这里读列表和工具目录。
  useEffect(() => {
    if (!agentsAvailable) {
      setAgentsOpen(false);
      setAgentEditor(null);
      return;
    }
    if (!agentsOpen) return;
    void refreshSubagents();
    if (!agentCatalog) refreshAgentCatalog();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [agentsAvailable, agentsOpen]);

  // 技能的入口同样跟深度AI 开关联动；打开时和筛选范围变化时统一在这里读列表，
  // 避免每个入口各发一次请求。跟「项目 + 全局 + 归档技能」的选择走：自动化项
  // 只筛自动化分区，不触发重读；归档勾上/取消决定要不要读归档。
  const skillScopeKey = `${skillFilter.global ? "g" : ""}|${
    skillFilter.archived ? "a" : ""
  }|${[...skillFilter.projects].sort().join(",")}`;
  useEffect(() => {
    if (!skillsAvailable) {
      setSkillsOpen(false);
      setSkillView(null);
      setSkillTarget(null);
      setSkillDraftTarget(null);
      setSkillArchived([]);
      setArchivedDetail(null);
      return;
    }
    if (!skillsOpen) return;
    void refreshSkills();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [skillsAvailable, skillsOpen, skillScopeKey]);

  // 这一轮结束后重读待审核：模型可能刚写了草稿，面板开着时不能等用户切走
  // 再切回来才看见。只看当前会话的流式状态——后台会话写了草稿，切回去时上面
  // 那个 effect 会按 `currentId` 重新读一遍。
  const wasStreaming = useRef(false);
  useEffect(() => {
    const streaming = pending?.streaming ?? false;
    const finished = wasStreaming.current && !streaming;
    wasStreaming.current = streaming;
    if (finished && skillsOpen && skillsAvailable) void refreshSkills();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pending?.streaming, skillsOpen, skillsAvailable]);

  // 后台技能评审是在那一轮**结束之后**才写草稿的，所以上面的「这一轮结束」赶不上。
  // 后端写完发一条事件，这里跟着重读待审核。只在面板开着时读：按筛选懒加载后，
  // 关着的时候读来的数据下次打开会被重读覆盖，没有意义。
  useEffect(() => {
    if (!skillsAvailable || !skillsOpen) return;
    let alive = true;
    let off: (() => void) | undefined;
    void listen("skills-changed", () => {
      void refreshSkills();
    }).then((fn) => {
      if (alive) off = fn;
      else fn();
    });
    return () => {
      alive = false;
      off?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [skillsAvailable, skillsOpen]);

  /**
   * 这一轮有没有本机工具（文件、命令、启动、窗口）。
   *
   * 2026-10-28 起它属于**基础功能**：
   * - 未分组会话：只要「通用设置 → 工作目录」可用就有；
   * - 项目会话：项目仍归深度AI，所以要开关开着**而且**项目目录可用。
   *
   * 和 Rust 侧 `deep::gate::check` 一一对应——这里只决定走哪条命令、界面显不显，
   * 真正的门禁在后端（前端这份可能过期，后端那份才是判据）。
   */
  const localToolsReady =
    !currentArchived &&
    (current?.projectId
      ? deep?.enabled === true && currentProject?.pathOk === true
      : deep?.workspaceOk === true);

  /**
   * 这次 `/compress` 最多能压多少条（不含至少保留的最近一问一答）。
   *
   * Rust 侧从 2026-11-30 起按 token 算保留窗口（`compact.rs`：约 1/8 窗口、
   * 2000–16000 token，最少 2 条），这里只能拿「至少保留 2 条」做保守下限：
   * 允许的命令可能被后端再挡回来，但不会把后端本来能压的情况误拦在界面上。
   *
   * 摘要不再按深度AI 开关筛（2026-10-28 起本机工具是基础功能，摘要里的文件
   * 内容在开关关着时同样合法），只看水位线。
   */
  const compressibleCount = useMemo(() => {
    const end = messages.length - 2;
    if (end <= 0) return 0;
    if (!sessionSummary) return end;
    const idx = messages.findIndex((m) => m.id === sessionSummary.uptoMessageId);
    // 水位线找不到时后端也按从头压处理
    if (idx < 0 || idx + 1 > end) return end;
    return end - (idx + 1);
  }, [messages, sessionSummary]);

  /**
   * 当前会话用的模型：模型按会话记（2026-11-15 用户定），选择器在输入框右下角。
   *
   * 优先读当前会话自己的 `endpointId/model`；新会话还没记过时回落到本地记住的
   * 「最近一次选择」（`lastPick`）——它就是新会话的起步值。设置页不再有全局
   * 对话模型。接入点被删、或本地数据清掉时，这两层都可能失效，那就显示未配置。
   */
  const pick = useMemo(() => {
    const alive = (id: string | null) => !!id && endpoints.some((e) => e.id === id);
    if (alive(current?.endpointId ?? null) && current?.model) {
      return { endpointId: current!.endpointId!, model: current!.model! };
    }
    if (lastPick && alive(lastPick.endpointId)) return lastPick;
    return { endpointId: null, model: null };
  }, [current, endpoints, lastPick]);

  const activeEp = endpoints.find((e) => e.id === pick.endpointId) ?? null;

  /**
   * 输入框右下角的上下文用量。
   *
   * 总量优先用会话里**最近一条带可用统计的助手消息**实测的 `contextTokens`：
   * 那才是它产生之前最近一次请求真正发出去的上下文（含已追加的工具结果）。
   * **不能用 `promptTokens`**——它是那一轮所有请求的输入总和，一轮里调了几次工具
   * 就把整段对话重发几次，拿它当占用量会让工具轮多的一轮直接顶到 100%，下一轮又
   * 掉回三成（2026-11-05 用户碰到的假跳变）。
   * 基线必须从 `messages` 里取，不能跟着 `lastStats` 走：发送时 `send()` 会清掉
   * `lastStats`（避免把上一轮的实时速度当成这一轮的），如果用量也跟着丢基线，
   * 生成中会掉进只数字数、不数系统提示词/工具声明/工具回放的估算里——256k 窗口
   * 下几十 k 的上下文会被显示成百分之零点几（2026-12-27 用户遇到的假数字）。
   * 那次请求之后新加的消息（包括这一轮最终回复）按字数补估；正在流的那条回复
   * 也实时算进去，所以悬停提示在生成过程中会跟着涨，而不是等这一轮结束才动。
   * 老消息没有 `contextTokens` 时：没调过工具的一轮用它的 `promptTokens`（只发过
   * 一次请求，等于完整输入）；服务商没回 token 数且不在生成中时退回纯估算，并
   * 标记 `estimated`，界面据此写「约」而不是把它说成实测。没有实测基线又在生成中
   * （典型是会话第一轮）就保持 null，界面显示「—」，绝不拿漏算固定开销的正文
   * 估算冒充用量。
   * 压缩完成后旧实测基线作废：基线是压缩前量的，摘要比那条助手消息新就说明
   * 上下文已经被压过一轮，继续拿旧基线只会一直显示压缩前的占用。这时改成按
   * 压缩后的摘要 + 水位线之后的消息估算（界面标「约」），等下一轮实测替换。
   * 轮内压缩的摘要已经随 `compaction` 事件进了 `compactions`，但 `sessionSummary`
   * 要到收尾回读才刷新，所以这里取两者里更新的那份作为当前摘要。
   * 分类只用于浮窗展示：系统提示词和工具声明都在后端拼，前端只能把「实测总量减去
   * 对话与摘要的估算」当它们的份额。窗口按**当前会话选中的那个模型**在模型目录里的
   * `contextWindow` 算，0/没填时和后端一样兜底 64k；接入点上的旧 `contextLength`
   * 已经不在界面上维护，不能再用它。
   */
  // 当前生效摘要：轮内压缩落库后摘要表已更新、事件也到了，但 `sessionSummary`
  // 还没回读，最新的压缩边界就是那份新摘要。`/uncompress` 会把两者一起清掉。
  const activeSummary = useMemo(() => {
    const latest = compactions.length > 0 ? compactions[compactions.length - 1] : null;
    if (latest && (!sessionSummary || latest.createdAt > sessionSummary.createdAt)) {
      return {
        summary: latest.summary,
        uptoMessageId: latest.anchorMessageId,
        createdAt: latest.createdAt,
      };
    }
    return sessionSummary
      ? {
          summary: sessionSummary.summary,
          uptoMessageId: sessionSummary.uptoMessageId,
          createdAt: sessionSummary.createdAt,
        }
      : null;
  }, [compactions, sessionSummary]);

  // 已落库消息的估算单独缓存：生成过程中 `pending` 每来一个 delta 都会变，
  // 不该把整段历史重新数一遍。
  const replayedTokens = useMemo(() => {
    // 压缩水位线之前的消息不会回放，估算时整段跳过。
    let start = 0;
    if (activeSummary) {
      const i = messages.findIndex((m) => m.id === activeSummary.uptoMessageId);
      if (i >= 0) start = i + 1;
    }
    const replayed = messages.slice(start);
    // 后端只把**最新一条带附件的用户消息**的附图当图片发出去，更早的只留一行
    // 说明（`db::latest_attachment_message`）。估算必须跟着这条规矩走，否则历史里
    // 每张旧图都会按 2000 token 重复计入，一贴图就把用量估高。
    let latestAttachmentId: string | null = null;
    for (const m of replayed) {
      if (
        m.role === "user" &&
        (m.files.length > 0 || m.images.some((i) => i.source === "attachment"))
      ) {
        latestAttachmentId = m.id;
      }
    }
    let messagesTokens = 0;
    for (const m of replayed) {
      messagesTokens += estimateMessageTokens(m, {
        imagesAsBodies: m.id === latestAttachmentId,
      });
    }
    return {
      messagesTokens,
      summaryTokens: activeSummary ? approxTokens(activeSummary.summary) : 0,
      /** 只有这条消息的附图还按整图回放；最近一次实测之后的尾巴按它判。 */
      latestAttachmentId,
    };
  }, [messages, activeSummary]);

  const contextUsage = useMemo(() => {
    const declaredWindow =
      activeEp?.models.find((m) => m.id === pick.model)?.contextWindow ?? 0;
    const windowTokens =
      declaredWindow > 0 ? declaredWindow : DEFAULT_CONTEXT_LENGTH;

    // 正在生成的那条还没落库，但它马上就会成为下一轮的上下文；算进来才是「实时」。
    // 思考过程不回放，不计数。
    const pendingTokens = pending ? approxTokens(pending.content) : 0;
    const messagesTokens = replayedTokens.messagesTokens + pendingTokens;
    const summaryTokens = replayedTokens.summaryTokens;

    let usedTokens: number | null = null;
    let estimated = false;
    // 从已落库消息里找最近一条能当基线的助手消息。不读 `lastStats`：发送时
    // 它会被清掉，生成中就会丢掉几十 k 的固定开销和工具回放（见上方注释）。
    let measuredIdx = -1;
    let measured: number | null = null;
    for (let i = messages.length - 1; i >= 0; i--) {
      const msg = messages[i];
      if (msg.role !== "assistant" || msg.stats == null) continue;
      if (msg.stats.contextTokens != null) {
        measuredIdx = i;
        measured = msg.stats.contextTokens;
        break;
      }
      // 老消息没有 `contextTokens`。没调过工具的一轮只有一次请求，那时的
      // `promptTokens` 就等于完整请求的输入（系统提示 + 工具声明 + 回放的历史），
      // 可以当上下文占用用——这正是老会话看起来比新会话小的原因：只按字数估算
      // 的时候没把系统提示和工具声明算进去。
      // 调过工具的一轮不行：`promptTokens` 是几次请求的和，会随轮次膨胀。
      if ((msg.tools?.length ?? 0) === 0 && msg.stats.promptTokens != null) {
        measuredIdx = i;
        measured = msg.stats.promptTokens;
        break;
      }
    }
    if (measured != null && measuredIdx >= 0) {
      // 当前摘要比这条基线新 = 基线是压缩前量的，已经作废，不能继续拿来显示
      // 压缩前的占用；清掉后走下面的压缩后估算，等下一轮实测替换。
      if (
        activeSummary &&
        activeSummary.createdAt > messages[measuredIdx].createdAt
      ) {
        measured = null;
        measuredIdx = -1;
      }
    }
    if (measured != null && measuredIdx >= 0) {
      // `contextTokens` 是这条回复**产生之前**那次请求的量；回复本身下一轮会回放，
      // 所以从这一条（含）开始补，不能从下一条开始。工具结果不跨轮，不补。
      let tail = pendingTokens;
      for (const m of messages.slice(measuredIdx)) {
        tail += estimateMessageTokens(m, {
          // 附图同 `replayedTokens`：只有最新一条带附件的消息按整图算。
          imagesAsBodies: m.id === replayedTokens.latestAttachmentId,
        });
      }
      usedTokens = measured + tail;
    } else if (
      (!pending || activeSummary != null) &&
      messagesTokens + summaryTokens > 0
    ) {
      // 服务商没给实测值、也没在生成：至少让老会话的提示不是死的「暂无数据」。
      // 生成中（`pending` 还在）没有基线就保持 null 显示「—」，不能拿漏算固定
      // 开销和工具回放的正文估算冒充用量（第一轮尤其明显）。压缩后是例外：
      // 旧基线已作废，界面上就该显示压缩后的估算，直到下一轮实测回来。
      usedTokens = messagesTokens + summaryTokens;
      estimated = true;
    }

    // 最近一次请求的构成跟着那条基线消息一起取；老消息没有，界面退回残差画法。
    const breakdown =
      measuredIdx >= 0
        ? (messages[measuredIdx].stats?.contextBreakdown ?? null)
        : null;

    // 实测值是哪一条回复量出来的：浮窗标出时间，老会话几天前的实测不能
    // 当成「现在的用量」——这中间工具回放、新增消息都可能已经加上去了。
    const measuredAt =
      measured != null && measuredIdx >= 0 ? messages[measuredIdx].createdAt : null;

    return {
      windowTokens,
      usedTokens,
      messagesTokens,
      summaryTokens,
      estimated,
      breakdown,
      measuredAt,
    };
  }, [activeEp, pick.model, pending, replayedTokens, messages, activeSummary]);

  // 推理等级跟着会话走，不跟着接入点；只有能真正翻译它的接入点才显示控件。
  // 判断收在后端：Ollama `think`、Anthropic `thinking` 预算、Responses
  // `reasoning.effort` 原生支持；OpenAI 兼容流式没有统一字段，只有随包目录
  // （`providers.json`）为这家声明了思考开关时才算支持（如 Agnes）。
  // 照发一个会被忽略的参数会让用户以为档位生效了、实际没有，比没有控件更糟。
  const thinkingSupported = activeEp?.thinkingSupported ?? false;
  const thinkingLevel: ThinkingLevel = current?.thinkingLevel ?? "auto";

  /**
   * 输入框旁选了模型：写**当前会话**，同时记成本地「最近一次选择」，供下一条
   * 新会话起步。没有当前会话（零消息首屏）时只更新最近一次选择。
   */
  async function pickModel(endpointId: string, model: string) {
    setLastPick({ endpointId, model });
    try {
      localStorage.setItem(PICK_KEY, JSON.stringify({ endpointId, model }));
    } catch {
      /* 存不进去也无所谓，只是下次新会话要重选 */
    }
    // 归档项目只读：选择框本来就禁用，这里再加一道保险，绝不写会话。
    if (!currentId || currentArchived) return;
    try {
      await api.setSessionModel(currentId, endpointId, model);
      setSessions((prev) =>
        prev.map((s) => (s.id === currentId ? { ...s, endpointId, model } : s)),
      );
      setCurrentSession((c) =>
        c && c.id === currentId ? { ...c, endpointId, model } : c,
      );
      // 同一条会话只有一个模型：浮窗若正停在上面，让它立刻换成这个（用户
      // 2026-12-21 定）。它不自己保存模型选择，只跟随主窗口。
      emitBridge<SessionModelPayload>(EV_SESSION_MODEL, {
        origin: MAIN_LABEL,
        sessionId: currentId,
        endpointId,
        model,
      });
      clearNotices();
    } catch (e) {
      showError(errText(e));
    }
  }

  /**
   * 改当前会话的推理等级。先乐观更新，失败再退回原值——切换与会话列表同步，
   * 但档位是偏好不是会话活动，后端不会碰 `updated_at`。
   */
  async function changeThinking(level: ThinkingLevel) {
    const sid = currentId;
    if (!sid || currentArchived) return;
    const prev = current?.thinkingLevel ?? "auto";
    if (prev === level) return;
    setSessions((list) =>
      list.map((s) => (s.id === sid ? { ...s, thinkingLevel: level } : s)),
    );
    setCurrentSession((c) => (c && c.id === sid ? { ...c, thinkingLevel: level } : c));
    try {
      await api.setSessionThinking(sid, level);
      clearNotices();
    } catch (e) {
      setSessions((list) =>
        list.map((s) => (s.id === sid ? { ...s, thinkingLevel: prev } : s)),
      );
      setCurrentSession((c) =>
        c && c.id === sid ? { ...c, thinkingLevel: prev } : c,
      );
      showError(errText(e));
    }
  }

  // ─────────────────────────── 发消息 ───────────────────────────

  /**
   * 发一条用户消息。
   *
   * 想接着上一轮做时用户也是打一句话发出去——要不要续上前一轮由模型按意思判断，
   * 这里不做「继续」这种特殊入口。
   */
  /**
   * 发一轮消息。`choice` 有值时是在计划卡片上点了某个选项：这一轮**不落用户
   * 消息**，改调 `answer_plan_choice`，由后端把选择写进计划再接着跑。
   *
   * 返回值给卡片用：false = 这一轮没跑成（或刚开跑就被停止），卡片把选项放回来。
   */
  async function send(
    text: string,
    attachments: AttachmentArg[] = [],
    choice?: { stepId: string; optionIndex: number },
  ): Promise<boolean> {
    const sid = currentId;
    if (!sid) return false;

    // 同一会话同时只允许一轮。输入框要等 `setBusySessions` 之后才禁用；
    // 这里用 ref 同步挡一次，别让第二句把还没开始的那一轮顶掉。
    if (sendingRef.current.has(sid)) return false;

    // 上一轮刚结束、收尾还没做完（见 `settleRef` 的注释）：等它把消息列表和
    // 气泡收拾好再开这一轮。收尾期间输入框是开着的，排队自动发送也在这时候
    // 进来，都在这里等一下。
    const settling = settleRef.current[sid];
    if (settling) {
      await settling;
      // 等的时候可能已经切走，或者另一句先开跑了。
      if (currentIdRef.current !== sid) return false;
      if (sendingRef.current.has(sid)) return false;
    }

    if (currentArchived) {
      hint(
        "这个项目已归档，是只读记录。要接着聊，先在侧边栏项目栏里点它右边的恢复图标。",
      );
      return false;
    }
    if (!pick.endpointId || !pick.model) {
      hint(
        endpoints.length === 0
          ? "还没有模型服务商。先去「设置 → 模型」添加一个，再在输入框右下角选模型。"
          : "还没选模型。点输入框右下角的模型选择框选一个。",
        {
          action: {
            label: endpoints.length === 0 ? "打开设置" : "选择模型",
            onClick: () => {
              if (endpoints.length === 0) openSettings("models");
              else composerRef.current?.openModelPicker();
            },
          },
        },
      );
      if (endpoints.length === 0) openSettings("models");
      else composerRef.current?.openModelPicker();
      return false;
    }

    // `/et` / `/ep` 要靠文件工具把包写进工作目录，所以必须先有深度AI 和能打开的
    // 工作目录。这里先拦一次是为了把原因说清楚；后端还会按同一份门禁再判一次。
    const command = text.trim();
    const authoring = /^\/(et|ep)(?:\s|$)/i.exec(command);
    if (authoring) {
      const workspaceReady = current?.projectId
        ? currentProject?.pathOk === true
        : deep?.workspaceOk === true;
      if (deep?.enabled !== true || !workspaceReady) {
        hint(
          "写扩展需要深度AI 和一个能打开的工作目录。工作目录在「设置 → 通用设置」，深度AI 在「设置 → 深度设置」；项目会话跟着项目目录走。",
          {
            action: {
              label: "打开深度设置",
              onClick: () => openSettings("deep"),
            },
          },
        );
        return false;
      }
    }

    // 这一句真的要发出去了：这条会话不再是空会话，切换时别把它收掉。
    // 如果它正是项目区外的兜底新会话，也一并转正成普通会话。
    blankRef.current = null;
    if (fallbackRef.current === sid) fallbackRef.current = null;
    floatBlanksRef.current.delete(sid);
    syncBlankIds();

    clearNotices();
    setLastStats(null);
    // 用户点发送 = 他现在要看这条和接下来的回答。哪怕刚才正翻着更早的历史，
    // 也拉回最新（用户 2026-10-28）。
    setPinBottomAt((n) => n + 1);

    // 乐观显示：用户这句立刻上屏，等流结束再用库里的真实记录整体替换。
    //
    // 附件也得立刻显示——否则拖进来的图要等一整轮答完（最后那次 `loadSession`）
    // 才冒出来，中间那段时间看起来就像「图没加上」。这里的 id 是临时的，
    // 只在这一次渲染到回读之间活着；`MessageImages` 看到 `preview` 就不再按 id 取图。
    //
    // 卡片选择没有用户消息：选中的选项不该出现在消息列表里，模型从计划的
    // `decisions` 和这一轮的尾部说明里读到它。
    if (!choice) {
      const now = Date.now();
      const userRow: Message = {
        id: `tmp-${now}`,
        sessionId: sid,
        role: "user",
        content: text,
        thinking: null,
        stats: null,
        // 用户消息不会有工具轨迹（轨迹只挂在助手那条上）
        tools: null,
        images: attachments.flatMap((a, i) =>
          a.kind === "image" && a.thumb
            ? [
                {
                  id: `tmp-img-${now}-${i}`,
                  source: "attachment",
                  caption: `图片「${a.name}」（${a.width ?? 0}×${a.height ?? 0}）`,
                  mime: a.mime ?? "image/png",
                  width: a.width ?? 0,
                  height: a.height ?? 0,
                  bytes: a.size,
                  createdAt: now,
                  preview: a.thumb,
                  previewFull: a.data
                    ? `data:${a.mime ?? "image/png"};base64,${a.data}`
                    : undefined,
                },
              ]
            : [],
        ),
        files: attachments.flatMap((a, i) =>
          a.kind === "text"
            ? [
                {
                  id: `tmp-file-${now}-${i}`,
                  name: a.name,
                  mime: a.mime ?? "text/plain; charset=utf-8",
                  bytes: a.size,
                  truncated: a.truncated ?? false,
                  createdAt: now,
                },
              ]
            : [],
        ),
        audios: attachments.flatMap((a, i) =>
          a.kind === "audio"
            ? [
                {
                  id: `tmp-audio-${now}-${i}`,
                  name: a.name,
                  mime: a.mime ?? "audio/wav",
                  bytes: a.size,
                  durationMs: a.durationMs ?? 0,
                  createdAt: now,
                },
              ]
            : [],
        ),
        createdAt: now,
      };
      setMessages((prev) => [...prev, userRow]);
    }
    setPendingFor(sid, {
      id: "pending",
      role: "assistant",
      content: "",
      model: pick.model,
      // 和落库后那条保持同一个写法：「接入点名 · 模型名」，模型在前台、接入点在
      // 前面点明是哪家。流式这段时间就按当前选中的接入点显示。
      endpointLabel: endpoints.find((e) => e.id === pick.endpointId)?.label ?? null,
      // 和落库那条同一个取法：目录里有显示名就用显示名，没有就退回模型 ID。
      modelLabel:
        endpoints
          .find((e) => e.id === pick.endpointId)
          ?.models.find((m) => m.id === pick.model)
          ?.name.trim() || pick.model,
      thinking: "",
      // 按真实发生顺序摆内容块（先说 → 调工具 → 再说）；`content`/`thinking`
      // 仍照常拼接，给复制和旧代码用。
      segments: [],
      stats: null,
      tools: [],
      round: null,
      // 自动压缩开始时后端会发 `status`，在那之前没有提示。
      status: null,
      streaming: true,
      stopping: false,
      error: null,
      createdAt: Date.now(),
    });
    setBusySessions((p) => ({ ...p, [sid]: true }));
    setQueuedAheadBySession((p) => {
      if (!(sid in p)) return p;
      const copy = { ...p };
      delete copy[sid];
      return copy;
    });
    abortedRef.current.delete(sid);
    // 用户主动开了一轮（或待发队列自己开跑）：失败留下的自动发送暂停到此为止。
    delete pausedRef.current[sid];
    // 新一轮开始，后端按会话清掉「本轮全部允许」；界面这边跟着清，免得上一轮的
    // 徽标在新一轮还挂着。
    setAutoApproveBySession((p) => ({ ...p, [sid]: false }));

    // 这一轮到底有没有吐出正文、推理了多少字、失败了没有。
    // 用途见收尾里的说明：模型有可能把整个输出额度都花在推理上，正文一个字都不留，
    // 那时库里就没有助手消息，界面上会变成「问了一句、答复凭空消失」。
    const marks: TurnMarks = { gotText: false, failure: null };

    // 小对话浮窗开着的话，这一轮的开始/每个事件/结束都同步过去（浮窗那边
    // 按同一套 `applyEvent` 画自己的待生成气泡；确认框仍只在本窗口弹）。
    const epLabel =
      endpoints.find((e) => e.id === pick.endpointId)?.label ?? null;
    const mLabel =
      endpoints
        .find((e) => e.id === pick.endpointId)
        ?.models.find((m) => m.id === pick.model)
        ?.name.trim() || pick.model;
    emitBridge<TurnStartPayload>(EV_TURN_START, {
      origin: MAIN_LABEL,
      sessionId: sid,
      text: choice ? null : text,
      model: pick.model ?? null,
      modelLabel: mLabel,
      endpointLabel: epLabel,
      createdAt: Date.now(),
    });

    // 走哪条命令：**有本机工具**或**深度AI 开着**就走 agent 那条。
    //
    // 2026-10-28 起工作目录是基础功能，所以「开关关着、但设了可用目录」也必须走
    // agent 那条——否则用户配好了工作目录，AI 却仍然不能读写文件。
    // 项目会话在开关关着时 `localToolsReady` 为假，落回基础那条（后端也会拒）。
    //
    // 开了却没设目录时也走 agent 那条：不带工具，但 system prompt 会说明
    // 「你现在看不到文件」——而不是悄悄按基础对话跑完，让用户以为它看过。
    const useDeep = deep?.enabled === true || localToolsReady;

    // 从这里到 `finally` 开头，这条会话算「正在发送」。序号用来在收尾时认人：
    // 重载回来时如果用户已经发出了下一句，这一轮的收尾不能再改消息和气泡。
    sendingRef.current.add(sid);
    const seq = (sendSeqRef.current[sid] ?? 0) + 1;
    sendSeqRef.current[sid] = seq;
    const stillLatest = () => sendSeqRef.current[sid] === seq;

    try {
      const onEvent = (e: StreamEvent) => {
        // 用户已经按了停止：晚到的增量/工具事件不再往气泡里写。半截回答
        // 仍会由 `finally` 从库里重读出来，不会丢。
        if (abortedRef.current.has(sid)) return;
        applyEvent(
          e,
          marks,
          (next) => setPendingFor(sid, next),
          (s) => {
            // 事件可能来自后台会话；状态栏只显示当前会话的统计。
            if (currentIdRef.current === sid) setLastStats(s);
          },
          (next) => setConfirmFor(sid, next),
          (ahead) => setQueuedAheadBySession((p) => ({ ...p, [sid]: ahead })),
          (boundary) => addCompaction(sid, boundary),
        );
        // 流里来了错误：先把待发队列按住——这一轮没正常结束，队列不能自动
        // 往下发（`finally` 收尾时会把整队取回输入框）。
        if (marks.failure !== null) pausedRef.current[sid] = true;
        // 同步给浮窗。已经按了停止就不再广播（和本窗口一样，晚到的事件作废）。
        if (!abortedRef.current.has(sid)) {
          emitBridge<TurnEventPayload>(EV_TURN_EVENT, {
            origin: MAIN_LABEL,
            sessionId: sid,
            event: e,
          });
        }
      };
      if (choice) {
        // 卡片确认：选择已经由后端写进计划（`decisions`），这一轮直接接着跑。
        // 不落用户消息，也不走基础那条对话。
        await api.answerPlanChoice({
          sessionId: sid,
          stepId: choice.stepId,
          optionIndex: choice.optionIndex,
          webEnabled: webOn,
          onEvent,
        });
      } else {
        // 开头那句已经回过「还没选模型」，这里再取一次只是让类型收窄。
        const endpointId = pick.endpointId;
        const model = pick.model;
        if (!endpointId || !model) return false;
        const args = {
          sessionId: sid,
          endpointId,
          model,
          content: text,
          // 思考档位不随请求传：后端在 `turn::prepare/resume` 里读这条会话的
          // `thinking_level`，后台续聊和计划选择因此也一致。
          // 这一句像是在要求「动他电脑上的东西」——**拦不拦是另一回事**，这一轮照样
          // 发出去了（哪怕深度AI 关着）。这个标志只决定一件事：回复末尾要不要添一句
          // 说明，让用户知道「这件事为什么没成、去哪儿解决」。
          //
          // 两条路都带它（原来只有基础那条带）：基础那条用它说「没配好工作目录」
          // （项目会话则是「打开深度AI」），深度那条用它说「开着，但工作目录没设/打不开」。
          // **判据只有这一份**
          // （`lib/needsComputer.ts`），各写一份的话同一句话会在一条路上被认出来、
          // 在另一条上不被认出来。
          //
          // 状态全由后端读（`deep::off_reply::note` 和 `deep::gate` 各自读库），
          // **不信前端这份状态**：前端只知道上次读到的值，而这里连 `deep === null`
          // （启动时没读到）都不用特判——那种情况下后端知道真相。
          //
          // 判据（`needsComputer`）是个启发式，判错了的代价只是多一句或少一句话，
          // 再没有别的后果。用户 2026-10-16 定的：这类提示要添在**回复里**，
          // 而不是挂在别处（原来挂底部横幅，横幅和正文会各说各的）。
          needsComputer: needsComputer(text),
          // 联网的许可。后端据此决定：基础那条跑不跑预检索，深度那条挂不挂
          // 联网工具。**没有「关着深度AI 就不能联网」这条规则**——它是基础功能。
          webEnabled: webOn,
          // 用户随这句加的附件（图片完整 base64 + 文本原文）。后端重新校验一遍
          // （`attachment::prepare`），校验不过这条消息会整个失败——收尾时
          // 会落成一条失败通知消息，用户可以删掉附件重发。
          attachments,
          onEvent,
        };
        await (useDeep ? api.sendMessageDeep(args) : api.sendMessage(args));
      }
    } catch (e) {
      // 排队中被停止也会从这里出来（`已中断`）。那不是失败，别弹横幅。
      if (!abortedRef.current.has(sid)) {
        // invoke 本身失败（比如命令返回 Err）：后端这时还没落助手消息，
        // 补一条失败占位，让过程头能显示错误、重开也还在。
        marks.failure = errText(e);
        // 同上：`finally` 放开输入框之前先按住待发队列，别让它抢跑。
        pausedRef.current[sid] = true;
        setPendingFor(sid, (p) =>
          p
            ? { ...p, streaming: false, error: marks.failure!, status: null }
            : p,
        );
        try {
          await api.recordTurnFailure(
            sid,
            pick.endpointId ?? null,
            pick.model ?? "",
            marks.failure,
          );
        } catch {
          // 落库也失败极少见：先保住 marks.failure，别再打断收尾。
        }
      }
    } finally {
      // 浮窗那边先把待生成气泡收掉；它收到后会自己重读这条会话。
      emitBridge<TurnEndPayload>(EV_TURN_END, {
        origin: MAIN_LABEL,
        sessionId: sid,
      });
      // 从这里到下面放开 settle 是这一轮的「收尾」。先把 settle 挂上，必须
      // 赶在放开输入框之前——不然排队自动发送会从这个空当里抢跑（见
      // `settleRef` 的注释）。
      let settleResolve!: () => void;
      const settle = new Promise<void>((resolve) => {
        settleResolve = resolve;
      });
      settleRef.current[sid] = settle;

      // 输入框马上会放开；从这里起再发的消息属于下一轮，这一轮的收尾不能再
      // 清它的状态（见下面的 `stillLatest`）。
      sendingRef.current.delete(sid);
      setBusySessions((p) => {
        if (!(sid in p)) return p;
        const copy = { ...p };
        delete copy[sid];
        return copy;
      });
      setQueuedAheadBySession((p) => {
        if (!(sid in p)) return p;
        const copy = { ...p };
        delete copy[sid];
        return copy;
      });
      // 这一轮结束了，放行随之失效（后端同样只活到这一轮）。徽标不该再挂着——
      // 挂着会让人以为下一句消息也还是全部放行。
      setAutoApproveBySession((p) => {
        if (!(sid in p)) return p;
        const copy = { ...p };
        delete copy[sid];
        return copy;
      });
      // 这一轮结束了，那个框不该再挂着。挂在屏幕上会是个**能点但没用**的东西：
      // 后端那一轮的确认器已经没了，再点一下 id 对不上（后端什么都不做），
      // 用户却会以为自己刚批准了一件还没发生的事。
      setConfirmFor(sid, null);

      // 用库里的真实记录替换乐观内容：用户消息和助手回复此时都已经落库，
      // 连同会话标题、更新时间也一起刷新。
      //
      // `stillLatest()` 防的是：上面已经放开了输入框，用户可能在这几毫秒里
      // 又发了一句。旧收尾不能把新一轮的乐观消息和气泡顶掉。
      let reloaded = false;
      try {
        const [d, ss] = await Promise.all([api.loadSession(sid), api.listSessions()]);
        setSessions(ss);
        if (stillLatest() && currentIdRef.current === sid) {
          setMessages(d.messages);
          setCurrentSession(d.session);
          setCurrentArchived(d.archived);
          // 发送前的自动压缩会更新库里的摘要，但前端这份之前没人刷新。不跟着
          // 重设的话，上下文用量会把整段历史都估成「对话消息」（分类全被挤成
          // 0，只剩这一行），压缩分隔线也要等切走再回来才出现。
          setSessionSummary(d.summary);
          setCompactions(d.compactions);
        }
        if (stillLatest()) {
          const lastAssistant = [...d.messages].reverse().find((m) => m.role === "assistant");
          if (lastAssistant?.stats && currentIdRef.current === sid) {
            setLastStats(lastAssistant.stats);
          }
        }
        reloaded = true;
      } catch {
        // 重载失败就保留屏幕上的内容，至少别让它变空。
        // 失败/空输出的通知已经落库，下次打开还会在。
      }
      // 自动起标题、会话更新时间这些都在这一轮落了库：通知浮窗重读。
      notifySessionsChanged();

      // 失败（invoke 抛错或流里来了错误事件）：待发队列不再自动往下发。
      // **不放进下面的 `stillLatest()`**——新一轮接手也不能让失败的那一队抢跑。
      if (marks.failure !== null && !abortedRef.current.has(sid)) {
        restoreOutboxToComposer(sid);
      }

      // 气泡怎么收尾——失败/停止的状态现在都在过程头和落库的 `turnMeta` 里：
      // 后端已经替失败、空输出和停止落好了占位助手消息，重读会带回来；
      // 这里只把临时气泡收掉，不再画通知卡片、也不再弹错误窗体或状态行。
      //
      // 新一轮已经接手（`!stillLatest()`）时什么都不动：气泡归它。
      if (stillLatest()) {
        if (
          marks.failure ||
          abortedRef.current.has(sid) ||
          !marks.gotText ||
          reloaded
        ) {
          // 失败、用户按了停止、正常空输出、或已重读到真实消息：气泡的使命结束。
          // 只清这一条会话的气泡；别的会话可能还在流式输出。
          setPendingFor(sid, null);
        } else {
          // 重载失败：气泡里是这一轮仅存的内容，留着，但别再显示成「还在流」。
          setPendingFor(sid, (p) => (p ? { ...p, stopping: false, streaming: false } : p));
        }
      }

      // 消息列表、流式气泡、待发队列都落定了：放行等在这一轮 settle 上的
      // 下一句。后面只剩几个后台刷新（都不阻塞）。
      if (settleRef.current[sid] === settle) delete settleRef.current[sid];
      settleResolve();

      // 深度AI 那条路可能刚把这个模型记进「用不上工具调用」名单（服务商报了 400，
      // 或者它把工具调用写成了正文）。那张名单只活在**这次运行**的内存里，不问它就
      // 永远不变——不刷新的话，用户得重启应用才在设置里看得到那行提示，
      // 而刚才那句「已经记进设置里了」就成了假话。
      if (useDeep) void api.getDeepState().then(setDeep).catch(() => {});
      // 这一轮可能刚登记了产出（`kivai_output`），收尾时重读一遍列表。
      // 不弹横幅（quiet）：这是个后台刷新，失败了也不影响用户刚拿到的回答。
      if (useDeep) void refreshOutputs(true);
      // `/et` / `/ep` 可能刚把新包写进工作目录。后台重读一次，面板和标题栏不必等
      // 用户手动点刷新；失败同样不弹横幅（下一轮发现还会重新扫）。
      if (deep?.enabled === true && currentIdRef.current === sid) {
        void api.listExtensions(sid).then(setExtensions).catch(() => {});
      }

      // 卡片确认后计划已经被后端改过（blocked 解除、选择进 decisions）。这里
      // 再读一次，保证卡片收起状态和库里的计划一致——`plan-changed` 事件晚到
      // 或丢了都不会让一张已经选过的卡片一直挂着。
      if (choice) {
        void api
          .getPlan(sid)
          .then((p) => {
            if (currentIdRef.current === sid) setPlan(p);
          })
          .catch(() => {});
      }

      // 原来这里有个「3 秒后重读一次记忆」的定时器（整理是后台跑的，等它跑完再取
      // 结果）。2026-10-16 去掉了，改成**只在用户点的时候读**：打开记忆面板
      // （见上面那个面板开关）或点面板里的「刷新」。定时器的两头都会错——整理快
      // 的时候它读的是同一份，整理慢的时候它还是没读到，而它存在这件事本身会让
      // 用户把「没自动出现的那条记忆」误当成「没整理进去」（实测踩过）。
    }
    // 卡片用它决定要不要把选项放回来：失败或刚开跑就被停止都算「没跑成」。
    return marks.failure === null && !abortedRef.current.has(sid);
  }

  function abort() {
    // 并行开着时只停当前会话，别的会话还在跑，不能一起停掉。
    //
    // 并行关着时界面显示的是全局「停止」（任意会话在跑所有输入框都停用），
    // 而用户可能已经切到一条空闲会话上看着——这时要停的是那唯一在跑的一轮，
    // 不是眼前这条什么都没干的。找不到在跑的（比如刚结束）就按当前会话发，
    // 后端对没有轮次的会话什么都不做。
    const sid =
      currentId && busySessions[currentId]
        ? currentId
        : !parallelOn
          ? (Object.keys(busySessions).find((id) => busySessions[id]) ?? currentId)
          : currentId;
    if (!sid) return;
    abortedRef.current.add(sid);
    emitBridge<TurnAbortPayload>(EV_TURN_ABORT, {
      origin: MAIN_LABEL,
      sessionId: sid,
    });
    // 停止 = 待发消息不再自动发：当前会话的立即取回输入框（压缩被停也一样），
    // 后台会话留着队列并暂停，等用户切回去处理。
    restoreOutboxToComposer(sid);
    // 只有真在跑的会话才记下「正在停止」：状态直接显示在过程头里，不再往
    // 输入框上方挂临时状态行。收尾重读后过程头会按库里的 `turnMeta` 显示「已停止」。
    if (busySessions[sid]) {
      setPendingFor(sid, (p) => (p ? { ...p, stopping: true } : p));
    }
    void api.abortGeneration(sid).catch((e) => {
      setPendingFor(sid, (p) => (p ? { ...p, stopping: false } : p));
      showError(errText(e));
    });
  }

  /**
   * 用户点了确认框里的一个按钮。
   *
   * 先关框再发命令：那一轮紧接着就会发 `toolResult`/`toolDenied` 来补上轨迹里那一行，
   * 框多留几十毫秒只会让人以为点没生效——然后又点一下（第二次的 id 对不上，后端
   * 什么都不做，用户却会以为自己批准了两次）。
   */
  function answerConfirm(v: Verdict) {
    // 主窗口只管自己发起的那一轮（浮窗那一轮在浮窗里确认，用户 2026-12-21 定）。
    if (!confirm || !currentId) return;
    const sid = currentId;
    const ask = confirm;
    setConfirmFor(sid, null);
    // 「本轮全部允许」和别的答复不一样：它会在后端置上**这条会话**的标志，
    // 状态栏要一直显示那个可以收回的徽标。别的答复不碰这个状态。
    if (v === "allowAllRound") {
      setAutoApproveBySession((p) => ({ ...p, [sid]: true }));
    }
    void api.confirmTool(ask.id, v).catch((e) => {
      // 发不回去是这里最坏的一种情形：后端会一直等到 5 分钟超时，才按「没等到」拒绝。
      // 界面在这五分钟里一直是 `busy`（输入框灰着、发送按钮停在停止态），
      // 所以这句话必须让用户看见——他在等的是一件**已经不会发生**的事。
      // 全局放行那条更要收回徽标：命令没送到，后端并没有置上那个标志。
      if (v === "allowAllRound") {
        setAutoApproveBySession((p) => ({ ...p, [sid]: false }));
      }
      showError(`确认没能送回去：${errText(e)}`);
    });
  }

  /**
   * 中途收回「本轮全部允许」。
   *
   * **先等后端答复再收徽标**：反过来的话，请求失败时界面已经说「收回了」，而后端
   * 还在继续自动放行——那种分歧比多显示一个徽标危险得多。收回只影响还没发生的
   * 调用；已经跑完的收不回来。
   */
  function revokeAutoApprove() {
    const sid = currentId;
    if (!sid) return;
    void api
      .revokeAutoApprove(sid)
      .then(() =>
        setAutoApproveBySession((p) => ({ ...p, [sid]: false })),
      )
      .catch((e) => showError(`没能收回「本轮全部允许」：${errText(e)}`));
  }

  // ─────────────────────── 小对话浮窗的桥（主窗口侧） ───────────────────────
  //
  // 浮窗是一个独立 webview，自己内存里没有会话账本；所有会话操作都发回这边
  // 执行（见 `lib/chatBridge.ts` 顶上的说明）。监听只注册一次，所以最新的函数
  // 和状态每帧放进 ref，事件来的时候读 ref，不读第一次渲染的旧闭包。
  const sessionOpsRef = useRef<{
    newSession: (
      projectId?: string | null,
      record?: boolean,
    ) => Promise<{ id: string | null; error?: string }>;
    deleteSession: (id: string) => Promise<string | null>;
    renameSession: (id: string, title: string) => Promise<void>;
    applySessionPinned: (id: string, pinned: boolean) => Promise<void>;
    releaseFloatBlanks: (keepIdOverride?: string | null) => Promise<void>;
    openSession: (id: string, record?: boolean) => Promise<void>;
  } | null>(null);
  sessionOpsRef.current = {
    newSession,
    deleteSession,
    renameSession,
    applySessionPinned,
    releaseFloatBlanks,
    openSession,
  };

  useEffect(() => {
    let alive = true;
    const offs: Array<() => void> = [];
    const keep = (p: Promise<() => void>) => {
      void p
        .then((off) => {
          if (alive) offs.push(off);
          else off();
        })
        .catch(() => {});
    };

    // 浮窗报告它现在停在哪条会话上：记下来，主窗口离开这条空会话时先不收
    // （见 `floatBlanksRef` 和 `discardBlank` 里的保护）。
    keep(
      onBridge<FloatSessionPayload>(EV_FLOAT_SESSION, (p) => {
        if (p.origin === MAIN_LABEL) return;
        floatSessionRef.current = p.sessionId;
      }),
    );

    // 浮窗被关掉了：载荷是「在主窗口中打开」时浮窗那条会话的 id（主窗口要切
    // 过去），直接退出浮窗 / 别的方式关窗时是 null（主窗口保持原样）。然后把它
    // 占着的空白新会话按原逻辑处理（没选中就删，选中了就留）。
    keep(
      onBridge<string | null>(EV_FLOAT_CLOSED, (switchTo) => {
        floatSessionRef.current = null;
        void (async () => {
          const ops = sessionOpsRef.current;
          if (!ops) return;
          let opened = false;
          if (typeof switchTo === "string" && switchTo) {
            try {
              await ops.openSession(switchTo);
              opened = true;
            } catch {
              // 那条会话打不开（比如已经被删了）：保持主窗口原样。
            }
          }
          await ops.releaseFloatBlanks(opened ? switchTo : undefined);
        })();
      }),
    );

    // 按会话写待生成气泡 / 确认框（和上面的 `setPendingFor` / `setConfirmFor`
    // 同一份逻辑；这里不用依赖它们的闭包，直接走稳定的 setState）。
    const setPendingLocal = (
      sid: string,
      next: SetStateAction<PendingMessage | null>,
    ) => {
      setPendingBySession((prev) => {
        const cur = prev[sid] ?? null;
        const value = typeof next === "function" ? next(cur) : next;
        const copy = { ...prev };
        if (value) copy[sid] = value;
        else delete copy[sid];
        return copy;
      });
    };
    const clearConfirmLocal = (sid: string) => {
      setConfirmBySession((prev) => {
        if (!(sid in prev)) return prev;
        const copy = { ...prev };
        delete copy[sid];
        return copy;
      });
    };
    const clearBusyLocal = (sid: string) => {
      setBusySessions((prev) => {
        if (!(sid in prev)) return prev;
        const copy = { ...prev };
        delete copy[sid];
        return copy;
      });
      setAutoApproveBySession((prev) => {
        if (!(sid in prev)) return prev;
        const copy = { ...prev };
        delete copy[sid];
        return copy;
      });
    };

    // 浮窗发起的一轮：把乐观用户消息和待生成气泡摆到主窗口里（如果主窗口
    // 正看着这条会话）。
    keep(
      onBridge<TurnStartPayload>(EV_TURN_START, (p) => {
        if (p.origin === MAIN_LABEL) return;
        const sid = p.sessionId;
        setPendingLocal(
          sid,
          makePendingMessage({
            model: p.model,
            modelLabel: p.modelLabel,
            endpointLabel: p.endpointLabel,
          }),
        );
        setBusySessions((prev) => ({ ...prev, [sid]: true }));
        abortedRef.current.delete(sid);
        setAutoApproveBySession((prev) => ({ ...prev, [sid]: false }));
        // 浮窗在这条上开口说过话了：它不再是空白新会话（和主窗口 `send()`
        // 开头那段同一个道理），别再被当成空会话收掉。
        if (blankRef.current?.id === sid) blankRef.current = null;
        if (fallbackRef.current === sid) fallbackRef.current = null;
        floatBlanksRef.current.delete(sid);
        syncBlankIds();
        if (p.text !== null && currentIdRef.current === sid) {
          const now = Date.now();
          const userRow: Message = {
            id: `tmp-${now}`,
            sessionId: sid,
            role: "user",
            content: p.text,
            thinking: null,
            stats: null,
            tools: null,
            images: [],
            files: [],
            audios: [],
            createdAt: now,
          };
          setMessages((prev) => [...prev, userRow]);
          setLastStats(null);
        }
      }),
    );

    // 浮窗那一轮的事件：按同一套 `applyEvent` 进气泡。工具确认框在浮窗里弹
    // （用户 2026-12-21 定）：这边收到 `toolConfirm` 只把轨迹行标成「等你确认…」，
    // 不弹框、也不把主窗口叫到前面。
    keep(
      onBridge<TurnEventPayload>(EV_TURN_EVENT, (p) => {
        if (p.origin === MAIN_LABEL) return;
        const sid = p.sessionId;
        const marks: TurnMarks = { gotText: false, failure: null };
        applyEvent(
          p.event,
          marks,
          (next) => setPendingLocal(sid, next),
          (s) => {
            if (currentIdRef.current === sid) setLastStats(s);
          },
          () => {},
          () => {},
          (boundary) => addCompaction(sid, boundary),
        );
      }),
    );

    // 浮窗那一轮结束：收掉气泡/忙碌标记，主窗口正看着这条会话的话从库里重读。
    keep(
      onBridge<TurnEndPayload>(EV_TURN_END, (p) => {
        if (p.origin === MAIN_LABEL) return;
        const sid = p.sessionId;
        setPendingLocal(sid, null);
        clearBusyLocal(sid);
        clearConfirmLocal(sid);
        if (currentIdRef.current === sid) {
          void (async () => {
            try {
              const [d, ss] = await Promise.all([
                api.loadSession(sid),
                api.listSessions(),
              ]);
              setSessions(ss);
              if (currentIdRef.current !== sid) return;
              setMessages(d.messages);
              setCurrentSession(d.session);
              setCurrentArchived(d.archived);
              setSessionSummary(d.summary);
              setCompactions(d.compactions);
              const lastAssistant = [...d.messages]
                .reverse()
                .find((m) => m.role === "assistant");
              setLastStats(lastAssistant?.stats ?? null);
            } catch {
              // 重读失败保留屏上内容，至少别让它变空。
            }
            void api.listOutputs().then(setOutputs).catch(() => {});
          })();
        } else {
          void api.listSessions().then(setSessions).catch(() => {});
        }
      }),
    );

    // 浮窗按了停止：标一下「正在停止」，把可能挂着的确认框收掉。
    keep(
      onBridge<TurnAbortPayload>(EV_TURN_ABORT, (p) => {
        if (p.origin === MAIN_LABEL) return;
        abortedRef.current.add(p.sessionId);
        setPendingLocal(p.sessionId, (prev) =>
          prev ? { ...prev, stopping: true } : prev,
        );
        clearConfirmLocal(p.sessionId);
      }),
    );

    // 浮窗里点了「本轮全部允许」（或送回去失败要撤回）：同步这边状态栏的徽标。
    keep(
      onBridge<AutoApprovePayload>(EV_AUTO_APPROVE, (p) => {
        if (p.origin === MAIN_LABEL) return;
        setAutoApproveBySession((prev) => ({
          ...prev,
          [p.sessionId]: p.on,
        }));
      }),
    );

    // 浮窗发来的会话操作：用主窗口自己的函数执行，结果回给浮窗。
    keep(
      onBridge<SessionOpPayload>(EV_SESSION_OP, (p) => {
        if (p.origin === MAIN_LABEL) return;
        const reply = (r: Omit<SessionOpResultPayload, "requestId">) =>
          emitBridge<SessionOpResultPayload>(EV_SESSION_OP_RESULT, {
            requestId: p.requestId,
            ...r,
          });
        const ops = sessionOpsRef.current;
        if (!ops) {
          reply({ ok: false, error: "主窗口还没准备好，请稍后再试。" });
          return;
        }
        void (async () => {
          try {
            if (p.op === "new") {
              const r = await ops.newSession();
              if (r.id) reply({ ok: true, sessionId: r.id });
              else reply({ ok: false, error: r.error ?? "新建会话失败。" });
            } else if (p.op === "rename") {
              if (!p.sessionId) throw new Error("缺少会话。");
              await ops.renameSession(p.sessionId, p.title ?? "");
              reply({ ok: true, sessionId: p.sessionId });
            } else if (p.op === "pin") {
              if (!p.sessionId) throw new Error("缺少会话。");
              await ops.applySessionPinned(p.sessionId, p.pinned === true);
              reply({ ok: true, sessionId: p.sessionId });
            } else if (p.op === "delete") {
              if (!p.sessionId) throw new Error("缺少会话。");
              const next = await ops.deleteSession(p.sessionId);
              reply({ ok: true, sessionId: next });
            }
          } catch (e) {
            reply({ ok: false, error: errText(e) });
          }
        })();
      }),
    );

    // 浮窗改了权限档位 / 深度AI 开关：重新读一次全局深度状态，选择器和
    // 「完全权限」等门禁跟着变（用户 2026-12-21）。
    keep(
      onBridge<OriginPayload>(EV_DEEP_CHANGED, (p) => {
        if (p.origin === MAIN_LABEL) return;
        void api
          .getDeepState()
          .then((dp) => setDeep(dp))
          .catch(() => {});
      }),
    );

    // 浮窗「＋ → 项目」新建了项目并把会话挂了过去：重读项目和会话列表，
    // 当前会话若就是被挂的那条，标题栏跟着换归属。
    keep(
      onBridge<OriginPayload>(EV_PROJECTS_CHANGED, (p) => {
        if (p.origin === MAIN_LABEL) return;
        void api
          .listProjects()
          .then(setProjects)
          .catch(() => {});
        void api
          .listSessions()
          .then((ss) => {
            setSessions(ss);
            const cur = currentIdRef.current;
            if (!cur) return;
            const found = ss.find((x) => x.id === cur);
            if (found) {
              setCurrentSession((c) =>
                c && c.id === cur ? { ...c, projectId: found.projectId } : c,
              );
            }
            void refreshProjects(true);
          })
          .catch(() => {});
      }),
    );

    return () => {
      alive = false;
      for (const off of offs) off();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ─────────────────────────── 产出 ───────────────────────────

  /** 重新读一遍产出列表。`quiet` = 失败不弹横幅（收尾时那次刷新用）。 */
  async function refreshOutputs(quiet = false) {
    try {
      setOutputs(await api.listOutputs());
    } catch (e) {
      if (!quiet) setOutputNotice({ kind: "error", text: errText(e) });
    }
  }

  async function openOutput(id: string) {
    try {
      await api.openOutput(id);
    } catch (e) {
      setOutputNotice({ kind: "error", text: errText(e) });
      // 最常见的原因是文件被挪走了。重读一遍，让那一行立刻显示「不在了」，
      // 而不是让用户对着一个看起来还在的标题再点一次。
      void refreshOutputs(true);
    }
  }

  async function revealOutput(id: string) {
    try {
      await api.revealOutput(id);
    } catch (e) {
      setOutputNotice({ kind: "error", text: errText(e) });
    }
  }

  async function removeOutput(id: string) {
    try {
      await api.removeOutput(id);
      setOutputs((prev) => prev.filter((o) => o.id !== id));
    } catch (e) {
      setOutputNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 批量移除产出记录。失败直接抛给确认框——批量模式下用户正在框里等着，
   * 把错误丢到面板顶部的提示条反而会隔着弹框看不清。
   */
  async function removeOutputs(ids: string[]) {
    await api.removeOutputs(ids);
    const gone = new Set(ids);
    setOutputs((prev) => prev.filter((o) => !gone.has(o.id)));
  }

  /**
   * 跳到做出这件产出的那一轮对话。
   *
   * 跨会话时先 `openSession`——产出是全局的，用户完全可能从另一个会话的列表里点
   * 进来。`messageExists` 为假时按钮根本不画（消息被 `/clear` 掉了，跳过去只会
   * 看到一个空对话）。
   */
  async function jumpToOutput(sessionId: string, messageId: string | null) {
    try {
      if (sessionId !== currentId) {
        await openSession(sessionId);
      } else {
        showToolView(null);
      }
      setOutputsOpen(false);
      // 消息被 `/clear` 掉了就只有会话可开，没有可定位的锚点。
      if (messageId) setFocusMessage({ id: messageId, at: Date.now() });
    } catch (e) {
      setOutputNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 跳到这条日常记忆的来源对话。
   *
   * 跨会话先 `openSession`，再交给 ChatStream 的 `focus` 定位并高亮。
   * **不收记忆面板**（用户 2026-11-06 定的）：跳过去之后还要接着看/点下一条。
   * `messageId` 为空时只打开会话——锚点推不出来，或那条消息已被 `/clear`。
   *
   * 不设重复点击的闸门：点一次就跳一次（同一条记忆再点是重新定位），
   * 用户连点几条记忆时也不会吞掉后面的点击。
   */
  async function jumpToMemory(sessionId: string, messageId: string | null) {
    try {
      if (sessionId !== currentId) {
        await openSession(sessionId);
      } else {
        showToolView(null);
      }
      if (messageId) setFocusMessage({ id: messageId, at: Date.now() });
    } catch (e) {
      setMemoryNotice({ kind: "error", text: errText(e) });
    }
  }

  // ─────────────────────────── 产物 ───────────────────────────

  /** 打开/收起产物面板。右侧一栏四选一，打开那一下读库。 */
  function toggleOutputs() {
    if (outputsOpen) {
      setOutputsOpen(false);
      return;
    }
    setOutputsOpen(true);
    setMemoryOpen(false);
    setExtensionsOpen(false);
    setBoardOpen(false);
    void refreshOutputs();
  }

  // ─────────────────────────── 扩展 ───────────────────────────

  /** 打开/收起扩展面板。右侧一栏四选一，开它就收记忆、产出和任务看板。 */
  function toggleExtensions() {
    if (extensionsOpen) {
      setExtensionsOpen(false);
      setExtensionNotice(null);
      return;
    }
    setExtensionsOpen(true);
    setExtensionNotice(null);
    setMemoryOpen(false);
    setOutputsOpen(false);
    setBoardOpen(false);
    // 面板里的图标和清单都来自上一次读取；包被外部改过（比如深度AI 刚写完）
    // 时前端没有任何事件，重开面板要重读一次，否则图标还是旧的。
    void api
      .listExtensions(currentId)
      .then(setExtensions)
      .catch(() => {});
  }

  // ─────────────────────────── 任务看板 ───────────────────────────

  /** 打开/收起任务看板。右侧一栏四选一，打开那一下重读摘要。 */
  function toggleTaskBoard() {
    if (boardOpen) {
      setBoardOpen(false);
      setBoardNotice(null);
      return;
    }
    setBoardOpen(true);
    setBoardNotice(null);
    setMemoryOpen(false);
    setOutputsOpen(false);
    setExtensionsOpen(false);
    // 事件一般会实时更新摘要，但面板关着时漏过的事件、或模型在后台改过的，
    // 都要在打开这一刻补上；看板不能展示上一次的旧镜像。
    refreshPlanSummaries();
    refreshRelayTasks();
  }

  /** 结束一份还没落定的计划；错误交给调用方的确认框显示。 */
  async function endPlanEntry(sessionId: string) {
    await api.endPlan(sessionId);
    refreshPlanSummaries();
    if (sessionId === currentIdRef.current) {
      try {
        const p = await api.getPlan(sessionId);
        if (sessionId === currentIdRef.current) setPlan(p);
      } catch {
        // 事件会再推一次；这里读失败不掩盖「结束」本身的成功。
      }
    }
  }

  /**
   * 从看板清掉一条（只隐藏这一版，不删计划）。
   *
   * 事件会把更新推回 `planSummaries`，这里再读一次兜底——看板的存在意义就是
   * 「现在还有什么」，丢一条事件让它继续挂着已完成，比报错还误导人。
   */
  async function hideBoardEntry(sessionId: string) {
    try {
      await api.hidePlanFromBoard(sessionId);
      refreshPlanSummaries();
    } catch (e) {
      setBoardNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 从看板清掉一条已结束的外部任务。只藏看板，记录、产物和会话回执都不动。
   * 后端只接受已结束的状态；进行中的任务即使点到了也当没清。
   */
  async function hideRelayTask(taskId: string) {
    try {
      await api.hideRelayTaskFromBoard(taskId);
      refreshRelayTasks();
    } catch (e) {
      setBoardNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 看板统计行右侧的清理：会话任务和外部任务一起清。
   *
   * 两边是独立的库，用 allSettled：一边失败不该把另一边已经清掉的条目留在
   * 旧镜像里，所以不管成败都重读两份列表，再报第一个错误。
   */
  async function hideBoardFinishedAll() {
    const results = await Promise.allSettled([
      api.hideFinishedPlansFromBoard(),
      api.hideFinishedRelayTasksFromBoard(),
    ]);
    refreshPlanSummaries();
    refreshRelayTasks();
    const failed = results.find(
      (r): r is PromiseRejectedResult => r.status === "rejected",
    );
    if (failed) {
      setBoardNotice({ kind: "error", text: errText(failed.reason) });
    }
  }

  /**
   * 只开不收：标题栏菜单的「工具与插件」走这里。
   *
   * 面板已经开着时不再关掉，只让边框闪一下，提示「就是右侧这块」。
   * 侧边栏的「扩展」入口仍然走 `toggleExtensions`，行为不变。
   */
  function openExtensions() {
    // 已经开着时也刷新：只闪一下边框会让人以为「还是旧的那份」。
    void api
      .listExtensions(currentId)
      .then(setExtensions)
      .catch(() => {});
    if (extensionsOpen) {
      setExtensionsFlash((n) => n + 1);
      return;
    }
    setExtensionsOpen(true);
    setMemoryOpen(false);
    setOutputsOpen(false);
    setBoardOpen(false);
  }

  /**
   * 打开一个工具：形态由清单决定，前端不选。
   *
   * - `window`：照旧开/聚焦独立窗口，不进侧栏；
   * - `embedded`：后端返回一个运行期进程，界面把它加进列表并切过去。
   *   同一工具再次打开时后端返回同一个 processId，这里只是切回去。
   */
  async function openExtensionTool(
    id: string,
  ): Promise<EmbeddedProcessInfo | null> {
    if (!currentId) throw new Error("先打开一条会话，再打开工具。");
    // 一次都没授权过的包先过能力对话框；取消就什么都不发生（不留半开状态）。
    // 后端也会拦（resolve_tool_ui），这里只是让用户看到「为什么打不开」。
    const info = extensions?.packages.find((p) => p.id === id);
    if (info?.capability.needsApproval) {
      setCapabilityEditor({ extensionId: id, then: "open" });
      return null;
    }
    const result = await api.openExtensionTool(currentId, id);
    let opened: EmbeddedProcessInfo | null = null;
    if (result.host === "embedded") {
      const process = result.process;
      setProcesses((prev) => {
        const rest = prev.filter((p) => p.processId !== process.processId);
        return [process, ...rest];
      });
      showToolView(process.processId);
      opened = process;
    }
    // 「窗口开着」这个标记在列表里；不重读的话卡片上的徽标不会更新。
    // 失败不弹横幅：窗口/进程已经开了，列表晚一拍更新不值得打断。
    if (extensionsOpen) {
      void api
        .listExtensions(currentId)
        .then(setExtensions)
        .catch(() => {});
    }
    return opened;
  }

  /**
   * 用 Kivai 自带的浏览器工具打开一个网页。
   *
   * 先把浏览器工具进程打开/切回来，再给这个进程发一次打开请求。系统浏览器
   * 不在这里调：用户想用系统浏览器，由他在浏览器工具里自己点。
   */
  const openUrlInBrowser = useCallback(
    async (url: string) => {
      if (!currentId) {
        flash("会话还没准备好，稍等一下再打开链接。");
        return;
      }
      try {
        // 专用命令：内置浏览器是宿主画的，不受深度AI 开关影响。
        const process = await api.openManualBrowser(currentId);
        setProcesses((prev) => {
          const rest = prev.filter((p) => p.processId !== process.processId);
          return [process, ...rest];
        });
        showToolView(process.processId);
        setManualRequest((prev) => ({
          processId: process.processId,
          url,
          nonce: (prev?.nonce ?? 0) + 1,
        }));
      } catch (e) {
        showError(errText(e));
      }
    },
    [currentId],
  );

  /**
   * 点不可选区域时手动清掉旧选区。
   *
   * 界面默认 `user-select: none`，按 CSS UI 规范，在不可选区域里点击不得
   * 改变已有选区，Chromium/WebView2 照做——于是选中消息正文后点空白处，
   * 高亮会一直留着。这里只在左键点到「不可选、也不是输入控件」的地方时清
   * 一次；消息正文、输入框这类可选区域仍交给浏览器自己处理。
   *
   * 放在捕获阶段：面板/输入框里有些按钮会 `preventDefault` 保住焦点，
   * 那一下同样会挡住浏览器原生的清选区逻辑。
   */
  useEffect(() => {
    function onMouseDown(event: MouseEvent) {
      if (event.button !== 0) return;
      const target = event.target;
      if (!(target instanceof Element)) return;
      if (
        target.closest(
          ".selectable, textarea, input, [contenteditable]:not([contenteditable='false'])",
        )
      ) {
        return;
      }
      const selection = window.getSelection();
      if (selection && !selection.isCollapsed) selection.removeAllRanges();
    }
    document.addEventListener("mousedown", onMouseDown, true);
    return () => document.removeEventListener("mousedown", onMouseDown, true);
  }, []);

  /**
   * 正文里的链接一律交给内置浏览器。
   *
   * 主窗口的 webview 就是 Kivai 界面本身：让它做顶层导航会把整个界面顶掉，
   * 而关窗只是隐藏到托盘，再打开还是那个网页。所以在捕获阶段先拦下来，
   * 阻止默认导航；页内 `#` 锚点仍交给浏览器自己滚。相对路径和未知协议不跳，
   * 避免任何东西把界面带走。
   */
  useEffect(() => {
    function onClick(event: MouseEvent) {
      if (event.defaultPrevented || event.button !== 0) return;
      const target = event.target;
      if (!(target instanceof Element)) return;
      const anchor = target.closest("a[href]");
      if (!(anchor instanceof HTMLAnchorElement)) return;
      const raw = anchor.getAttribute("href")?.trim();
      if (!raw || raw.startsWith("#")) return;
      // 除了页内锚点，一律不许主 webview 自己走；只有 http(s) 交给浏览器工具。
      event.preventDefault();
      event.stopPropagation();
      if (/^https?:\/\//i.test(raw)) {
        void openUrlInBrowser(raw);
      }
    }
    document.addEventListener("click", onClick, true);
    return () => document.removeEventListener("click", onClick, true);
  }, [openUrlInBrowser]);

  /**
   * 标题栏「操作文档」：用浏览器工具打开随包的 HTML 说明书。
   *
   * 文档地址由后端给（`user_manual_url`），前端不拼安装路径。
   */
  async function openManual() {
    if (!currentId) {
      flash("会话还没准备好，稍等一下再打开操作文档。");
      return;
    }
    try {
      // 先确认说明书在，再开浏览器：缺文件时别留一个空工具进程。
      const url = await api.userManualUrl();
      await openUrlInBrowser(url);
    } catch (e) {
      showError(errText(e));
    }
  }

  /** 摆一次 MCP 确认框，等用户点「确认」或「取消」。 */
  function askMcp(prompt: {
    title: string;
    intro: string;
    confirmLabel: string;
    preview: McpPreviewData;
  }): Promise<boolean> {
    return new Promise((resolve) => {
      setMcpPrompt({ ...prompt, resolve });
    });
  }

  function answerMcpPrompt(ok: boolean) {
    const prompt = mcpPrompt;
    setMcpPrompt(null);
    prompt?.resolve(ok);
  }

  /**
   * 插件开关。工具没有这个入口，后端也只为插件记这一项。
   *
   * 返回 `false` = **开关没动**（转去弹了某个确认/授权框，或用户取消）。
   * 面板必须据此决定要不要说「已打开」——以前这里是 `void`，用户取消之后
   * 面板照样提示成功，看起来像开上了其实没有。
   */
  async function toggleExtension(id: string, enabled: boolean): Promise<boolean> {
    if (!currentId) throw new Error("先打开一条会话，再改插件开关。");
    const info = extensions?.packages.find((p) => p.id === id);
    // 本地 MCP 插件第一次打开：先确认它会启动什么。确认记录落在后端，
    // 命令或包目录变了会重新问。装包时已经看过一遍，这里是「真要跑了」那一次。
    if (enabled && info?.mcp && !info.mcp.approved) {
      const ok = await askMcp({
        title: "打开这个本地 MCP 插件？",
        intro: `打开之后，深度AI 的下一轮会启动「${info.name}」声明的外部程序。确认的只是现在这份命令；它改过或包换了位置会重新问。`,
        confirmLabel: "确认并打开",
        preview: {
          name: info.name,
          command: info.mcp.command,
          args: info.mcp.args,
          envNames: info.mcp.envNames,
        },
      });
      if (!ok || !currentId) return false;
      await api.approveExtensionMcp(currentId, id);
      // 先刷新一次：`approved` 变了，后面的能力/开关判断都用新列表。
      setExtensions(await api.listExtensions(currentId));
    }
    // 待授权的插件先弹能力对话框：开关和授权必须同向，后端也会拦。
    const fresh = extensions?.packages.find((p) => p.id === id);
    if (enabled && fresh?.capability.needsApproval) {
      setCapabilityEditor({ extensionId: id, then: "enable" });
      return false;
    }
    if (!currentId) return false;
    await api.setExtensionEnabled(currentId, id, enabled);
    setExtensions(await api.listExtensions(currentId));
    return true;
  }

  /**
   * 第 3 层：这个动作给不给模型。只影响下一轮的工具表；工具界面里的
   * `kivai.action` 照常可用，所以这里不需要动任何窗口/授权状态。
   */
  async function toggleExtensionAction(
    extensionId: string,
    actionId: string,
    enabled: boolean,
  ) {
    if (!currentId) return;
    try {
      await api.extensionActionSetEnabled(
        currentId,
        extensionId,
        actionId,
        enabled,
      );
      setExtensions(await api.listExtensions(currentId));
    } catch (e) {
      setExtensionNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 暂停/恢复自动放行。暂停是持久的（后端存库），重启也还是暂停。 */
  async function pausePolicy(paused: boolean) {
    try {
      setPolicy(await api.extensionPolicyPause(paused));
    } catch (e) {
      setExtensionNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 授权框保存成功：关框、重读扩展列表（插件被顺手打开了）和徽标。
   *
   * 不直接用返回值里的那份当全局状态——它只描述这一个插件，而状态栏要的是
   * 「所有插件合起来哪几档生效」。
   */
  function policyApproved() {
    setPolicyEditor(null);
    if (extensionsOpen && currentId) {
      void api
        .listExtensions(currentId)
        .then(setExtensions)
        .catch(() => {});
    }
    refreshPolicyState();
  }

  /**
   * 能力授权保存成功：关框、先重读扩展列表，再按原意图重试一次。
   *
   * 必须先等列表刷新再重试：`openExtensionTool` / `toggleExtension` 会读
   * `extensions` 里的 `capability.needsApproval`，拿旧列表去重试会再弹一遍框。
   */
  async function capabilityApproved() {
    const editor = capabilityEditor;
    setCapabilityEditor(null);
    if (!currentId) return;
    try {
      setExtensions(await api.listExtensions(currentId));
    } catch {
      // 列表晚一拍更新不值得打断：授权已经落库，用户再点一次也能开。
      return;
    }
    if (!editor?.then) return;
    try {
      if (editor.then === "open") await openExtensionTool(editor.extensionId);
      else await toggleExtension(editor.extensionId, true);
    } catch (e) {
      setExtensionNotice({ kind: "error", text: errText(e) });
    }
  }

  /**
   * 关联一个外部扩展包。后端只记路径、不复制文件；这里把列表和标题栏一起
   * 重读一遍（关联可能覆盖同 id 的扫描包）。
   *
   * 本地 MCP 插件在**装之前**先把「它会启动什么」摆出来。用户取消时返回
   * `null`——调用方（扩展面板的两个装包入口）必须据此不再提示「已添加」。
   */
  async function addExtensionPackage(
    path: string,
  ): Promise<LinkedPackageInfo | null> {
    if (!currentId) throw new Error("先打开一条会话，再添加工具或插件。");
    const inspection: ExtensionPackageInspection =
      await api.inspectExtensionPackage(path);
    if (inspection.mcp) {
      const ok = await askMcp({
        title: "这个插件会启动一个本地 MCP 服务器",
        intro: `马上要添加「${inspection.name}」。装好之后它会出现在「自建插件 → MCP（自建）」，打开开关时还会再确认一次。`,
        confirmLabel: "添加",
        preview: {
          name: inspection.name,
          command: inspection.mcp.command,
          args: inspection.mcp.args,
          envNames: inspection.mcp.envNames,
        },
      });
      if (!ok) return null;
    }
    if (!currentId) return null;
    const info = await api.addExtensionPackage(currentId, path);
    await extensionsChanged();
    return info;
  }

  /**
   * 从管理器移除一个非内置扩展。文件不动；后端会顺手关掉工具窗口、清掉
   * 模块成员和标题栏里指向它的引用，所以标题栏也要重读。
   */
  async function removeExtensionPackage(id: string) {
    await api.removeExtensionPackage(currentId, id);
    await extensionsChanged();
  }

  /** 删除用户模块：模块里的扩展一起从管理器移除。 */
  async function removeExtensionModule(id: string) {
    await api.removeExtensionModule(id);
    await extensionsChanged();
  }

  /** 新建扩展模块。工具和插件各一套，`kind` 由面板当前页签决定。 */
  async function createExtensionModule(
    kind: "tool" | "plugin",
    name: string,
  ) {
    if (!currentId) throw new Error("先打开一条会话，再建模块。");
    const module = await api.addExtensionModule(currentId, kind, name);
    await extensionsChanged();
    return module;
  }

  /** 扩展面板里的用户模块改名；标题栏已放的模块快照是独立副本，不跟着改。 */
  async function renameExtensionModule(moduleId: string, name: string) {
    const module = await api.renameExtensionModule(moduleId, name);
    await extensionsChanged();
    return module;
  }

  async function addExtensionToModule(moduleId: string, extensionId: string) {
    if (!currentId) throw new Error("先打开一条会话，再改模块。");
    await api.addExtensionToModule(currentId, moduleId, extensionId);
    await extensionsChanged();
  }

  /** 拖拽移动：只改模块成员，扩展包和标题栏引用都不动。 */
  async function moveExtensionBetweenModules(
    extensionId: string,
    fromModuleId: string,
    toModuleId: string,
    index: number | null = null,
  ) {
    if (!currentId) throw new Error("先打开一条会话，再改模块。");
    await api.moveExtensionBetweenModules(
      currentId,
      extensionId,
      fromModuleId,
      toModuleId,
      index,
    );
    await extensionsChanged();
  }

  /** 调整一个模块里工具/插件卡片的顺序（同一模块内拖拽）。 */
  async function reorderExtensionModuleMembers(
    moduleId: string,
    extensionIds: string[],
  ) {
    if (!currentId) throw new Error("先打开一条会话，再调整顺序。");
    await api.reorderExtensionModuleMembers(currentId, moduleId, extensionIds);
    await extensionsChanged();
  }

  /** 拖到分类下直接放：离开所有模块，成为二级层级上的工具/插件。 */
  async function moveExtensionToRoot(
    extensionId: string,
    fromModuleId: string | null,
    index: number | null,
  ) {
    if (!currentId) throw new Error("先打开一条会话，再改模块。");
    await api.moveExtensionToRoot(currentId, extensionId, fromModuleId, index);
    await extensionsChanged();
  }

  /** 调整「自建工具/自建插件」二级条目（模块和直接放的扩展）的顺序。 */
  async function reorderExtensionLevel2(
    kind: ExtensionKind,
    entries: Level2EntryRef[],
  ) {
    if (!currentId) throw new Error("先打开一条会话，再调整顺序。");
    await api.reorderExtensionLevel2(currentId, kind, entries);
    await extensionsChanged();
  }

  /**
   * 从扩展面板把工具拖到标题栏 = 加一份引用（快照），不是移动扩展。
   *
   * 工具只能落到标题栏这一层的某个位置（`index` 是第几个根节点之前），
   * 不能塞进组件或模块里——用户 2026-10-26 定的。新节点先按默认顺序加到
   * 末尾，再整体重排一次把它挪到落点；重排要求这一层的完整顺序。
   */
  async function dropExtensionOnTitlebar(extensionId: string, index: number) {
    if (!currentId) throw new Error("先打开一条会话，再改标题栏。");
    const p = extensions?.packages.find((x) => x.id === extensionId);
    if (!p) throw new Error("找不到这个工具。");
    if (p.kind !== "tool") throw new Error("插件不能放到标题栏；它没有窗口，只有开关。");

    const res = await api.addTitlebarNode({
      sessionId: currentId,
      parentId: null,
      kind: "tool",
      refId: p.id,
      label: p.name,
    });

    const bar = await api.listTitlebarNodes();
    const rootIds = bar
      .filter((n) => n.parentId === null)
      .sort((a, b) => a.sort - b.sort)
      .map((n) => n.id);
    const at = Math.max(0, Math.min(index, rootIds.length - 1));
    const moved = rootIds.filter((id) => id !== res.node.id);
    moved.splice(at, 0, res.node.id);
    if (moved.some((id, i) => id !== rootIds[i])) {
      await api.reorderTitlebarNodes(null, moved);
    }

    await extensionsChanged();
    setExtensionNotice(
      res.duplicates.length > 0
        ? {
            kind: "info",
            text: `「${p.name}」本来就在 ${res.duplicates.join("、")} 里；又加了一份引用。`,
          }
        : { kind: "info", text: `已把「${p.name}」引用到标题栏。` },
    );
  }

  /**
   * 把扩展面板里的模块拖到标题栏 = 加一份模块快照引用（和工具一样只落根层）。
   *
   * 「未分类」不是真的二级模块，不发；内置工具模块可以发（用户 2026-10-27
   * 定的）——快照里只复制当前可见的工具引用，之后两边各改各的。标题栏里那个
   * 「模块」节点只是引用，改名/增删成员都不会回改扩展面板。
   */
  async function dropExtensionModuleOnTitlebar(moduleId: string, index: number) {
    if (!currentId) throw new Error("先打开一条会话，再改标题栏。");
    const m = extensions?.modules.find((x) => x.id === moduleId);
    if (!m || m.kind !== "tool" || m.isDefault) {
      throw new Error("这个模块不能放到标题栏。");
    }

    const res = await api.addTitlebarNode({
      sessionId: currentId,
      parentId: null,
      kind: "module",
      refId: m.id,
      label: m.name,
    });

    const bar = await api.listTitlebarNodes();
    const rootIds = bar
      .filter((n) => n.parentId === null)
      .sort((a, b) => a.sort - b.sort)
      .map((n) => n.id);
    const at = Math.max(0, Math.min(index, rootIds.length - 1));
    const moved = rootIds.filter((id) => id !== res.node.id);
    moved.splice(at, 0, res.node.id);
    if (moved.some((id, i) => id !== rootIds[i])) {
      await api.reorderTitlebarNodes(null, moved);
    }

    await extensionsChanged();
    setExtensionNotice(
      res.duplicates.length > 0
        ? {
            kind: "info",
            text: `「${m.name}」本来就在 ${res.duplicates.join("、")} 里；又加了一份引用。`,
          }
        : { kind: "info", text: `已把模块「${m.name}」引用到标题栏。` },
    );
  }

  /**
   * 标题栏引用改完之后重读两份数据。
   *
   * 只改引用，不碰扩展包和模块归属（`extension_module_members` 是另一张表）。失败时把
   * 话留在横幅里——管理器自己那次写已经成功了，这里只是显示没跟上。
   */
  async function extensionsChanged() {
    try {
      const [bar, list] = await Promise.all([
        api.listTitlebarNodes(),
        api.listExtensions(currentId),
      ]);
      setTitlebar(bar);
      setExtensions(list);
    } catch (e) {
      setExtensionNotice({ kind: "error", text: errText(e) });
    }
  }

  /** 手动刷新（面板上的刷新按钮、切回面板时）。 */
  function refreshExtensionData() {
    void api
      .listExtensions(currentId)
      .then(setExtensions)
      .catch((e) => setExtensionNotice({ kind: "error", text: errText(e) }));
    void api
      .listTitlebarNodes()
      .then(setTitlebar)
      .catch((e) => setExtensionNotice({ kind: "error", text: errText(e) }));
  }

  // ─────────────────────────── 记忆 ───────────────────────────

  async function refreshMemory(quiet = false) {
    try {
      // 三个都是同一张 SQLite 上的读，一起成功或一起失败——所以不给后两个单独
      // `.catch`：假装「上次清理没读到」和「从来没清理过」在界面上长得一模一样，
      // 那是在骗人。真出事了，记忆列表那条报错才是该看到的东西。
      const [ms, dg, cl, rd] = await Promise.all([
        api.listMemories(),
        api.memoryDigest(),
        api.cleanupDigest(),
        api.getDailyRetention(),
      ]);
      setMemories(ms);
      setDigest(dg);
      setCleanup(cl);
      setRetention(rd);
    } catch (e) {
      if (!quiet) setMemoryNotice({ kind: "error", text: errText(e) });
    }
  }

  // 原来这里是个「立即整理」的处理函数（调 `organize_memories`）。2026-10-16
  // 用户要求把「手动催一次整理」整个去掉：整理本来就每轮对话结束自动跑一次
  // （见 `commands.rs:249` / `deep/commands.rs:317`），手动那次除了「现在就跑
  // 一次」没有多出任何能力，反而让人以为「不点就不进记忆」——而那次实测里，
  // 记忆是自动那次写进去的，点击只是让面板重读了一遍库。
  // 面板上那一格换成了「刷新」：只重读、不触发整理，走的就是下面这个
  // `refreshMemory`（同一个函数也给打开面板那一下用）。
  async function updateMemory(id: string, content: string) {
    try {
      await api.updateMemory(id, content);
      setMemories((prev) =>
        prev.map((m) => (m.id === id ? { ...m, content, updatedAt: Date.now() } : m)),
      );
    } catch (e) {
      setMemoryNotice({ kind: "error", text: errText(e) });
      // 这一下是**补读**，跟着上面那条提示一起的：读失败不该再盖一条提示上去，
      // 那会把「你这次的修改没存上」换成一句更没用的「读记忆失败了」。
      await refreshMemory(true);
    }
  }

  async function deleteMemory(id: string) {
    try {
      await api.deleteMemory(id);
      setMemories((prev) => prev.filter((m) => m.id !== id));
    } catch (e) {
      setMemoryNotice({ kind: "error", text: errText(e) });
    }
  }

  /// 批量删除选中的日常记忆。长期那一层不动。删完按 id 先从本地列表拿掉，
  /// 再重读一遍库：选中到确认之间，后台可能把某条晋升走或清掉，以库为准。
  /// 失败直接抛给确认框显示（不在这里吞成记忆面板的提示）。
  async function deleteDailyMemories(ids: string[]) {
    await api.deleteDailyMemories(ids);
    const gone = new Set(ids);
    setMemories((prev) => prev.filter((m) => !gone.has(m.id)));
    void refreshMemory(true);
  }

  /// 改日常记忆保留档位。只改清理天数；失败就退回原值并报错。
  async function changeRetention(days: DailyRetention) {
    const before = retention;
    setRetention(days);
    try {
      setRetention(await api.setDailyRetention(days));
    } catch (e) {
      setRetention(before);
      setMemoryNotice({ kind: "error", text: errText(e) });
    }
  }

  // ─────────────────────────── 命令与快捷键 ───────────────────────────

  function onCommand(text: string) {
    // 命令只认第一个词；后面的部分是参数（目前只有 `/compress <要求>` 用）。
    const trimmed = text.trimStart();
    const space = trimmed.search(/\s/);
    const key = (space === -1 ? trimmed : trimmed.slice(0, space)).toLowerCase();
    const arg = space === -1 ? "" : trimmed.slice(space + 1).trim();
    if (key === "/new") void newSession();
    else if (key === "/model") {
      // 对话模型按会话选：有接入点就直接开输入框旁的选择框；一个接入点都没有
      // 时没得选，落回设置页去新增。
      if (endpoints.length === 0 || !composerRef.current) openSettings("models");
      else composerRef.current.openModelPicker();
    }
    else if (key === "/memory") {
      // 和点记忆按钮同一条规矩：只在**打开**那一下读库，而且读失败要说出来。
      // 已经开着的时候 `/memory` 什么都不多做——列表就摆在眼前，再读一遍没有意义。
      if (!memoryOpen) void refreshMemory();
      setMemoryOpen(true);
      // 右侧那一栏同时只放一个面板（和点头部按钮同一条规矩）。
      setOutputsOpen(false);
      setExtensionsOpen(false);
      setBoardOpen(false);
    } else if (key === "/extensions") {
      // 扩展看不看得见只跟深度AI 开关有关：关着时后端连包都不扫，不给入口。
      // 工作目录不是这里的条件——没设目录照样能看扩展，只有动作会要求它。
      if (deep?.enabled !== true) {
        hint(
          "扩展跟着深度AI 开关走。先在「设置 → 深度设置」里打开深度AI，再用扩展。",
          {
            action: {
              label: "打开深度设置",
              onClick: () => openSettings("deep"),
            },
          },
        );
      } else {
        setExtensionsOpen(true);
        setMemoryOpen(false);
        setOutputsOpen(false);
        setBoardOpen(false);
      }
    } else if (key === "/settings") openSettings();
    else if (key === "/clear") void clearCurrent();
    else if (key === "/compress") void compressCurrent(arg || undefined);
    else if (key === "/uncompress") void clearCurrentSummary();
    else if (key === "/help") setHelpOpen(true);
  }

  /**
   * 当前生效的三档权限。
   *
   * **直接派生**，不另建一份 state：后端 `DeepState.permissionMode` 已经是生效值
   * （深度AI 关着时它自己会降回 `default`），再存一份就多了一个会不同步的地方。
   */
  const permissionMode: PermissionMode = deep?.permissionMode ?? "default";

  /**
   * 真正挡住快捷键的模态层：设置页、确认框、各类编辑/重命名框。
   *
   * 右侧栏（记忆/产出/扩展/任务看板）**不在**这里：它们是常驻侧边面板，不是
   * 模态层。2026-12-12 用户反馈右侧栏一开快捷键就全失效——之前它和模态层混在
   * 同一组里，整张快捷键表被一起关掉了。
   */
  // AI 交互区标题栏「会话操作」菜单：点别处收回（和侧栏会话菜单同一套做法），
  // fixed 浮层不跟滚动/缩放，改窗口尺寸或滚动时直接收起。
  useEffect(() => {
    if (!headerMenu) return;
    function onDown(e: MouseEvent) {
      if ((e.target as HTMLElement).closest("[data-header-menu]")) return;
      setHeaderMenu(null);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [headerMenu]);

  useEffect(() => {
    if (!headerMenu) return;
    const close = () => setHeaderMenu(null);
    window.addEventListener("resize", close);
    document.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("resize", close);
      document.removeEventListener("scroll", close, true);
    };
  }, [headerMenu]);

  // 当前屏幕上要画的确认框：只有主窗口自己发起的那一轮（浮窗那一轮在浮窗里弹）。
  const blockingDialog =
    settingsOpen ||
    helpOpen ||
    feedbackOpen ||
    aboutOpen ||
    updateOpen ||
    confirm !== null ||
    extensionConfirms.length > 0 ||
    projectDialog !== null ||
    projectConfirm !== null ||
    projectRename !== null ||
    sessionRename !== null ||
    sessionDelete !== null ||
    projectAgents !== null ||
    (agentsOpen && agentEditor !== null) ||
    (skillsOpen && skillView !== null) ||
    titlebarManagerOpen ||
    policyEditor !== null ||
    capabilityEditor !== null ||
    mcpPrompt !== null ||
    promptPickerOpen ||
    permissionConfirm;

  /** 所有浮层（含右侧栏）：Esc 的逐层关闭按这一份判断。 */
  const anyDialog =
    blockingDialog ||
    memoryOpen ||
    outputsOpen ||
    extensionsOpen ||
    boardOpen;
  useEffect(() => {
    if (!anyDialog) return;
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") {
        // 确认框排在**最前面**，而且处理方式和别的层不一样：它不是「关掉」，
        // 是**中断这一轮**（和输入框那边写着「生成中＝中断」是同一条规矩）。
        //
        // 为什么不能只关框：后端此刻正挂在 await 上等一个答复。框一收、答复又不发，
        // 它就会一直等到 5 分钟超时，这五分钟里 `busy` 是 true——输入框灰着、
        // 发送按钮停在停止态，看起来就是卡死了。中断会让后端从 cancel 那头醒过来，
        // 按「用户中断了这一轮」收场，`busy` 立刻落下。
        //
        // 所以这里**不发** confirm_tool：那等于替用户按了个「拒绝」，而用户说的是
        // 「别干了」——后者连这一轮剩下的回答都不要了。
        if (confirm !== null) {
          abort();
          if (currentId) setConfirmFor(currentId, null);
          return;
        }
        // 扩展确认的 Esc = 拒绝这一条（不是中断对话）。有聊天确认时它排在
        // 队列里、框还没显示，所以上面那一档永远先命中。
        if (extensionConfirms.length > 0) {
          answerExtensionConfirm(false);
          return;
        }
        // 一次只关一层，按最上面的来。MCP 确认框按「取消」处理：
        // 装包那一路会因此返回「没装」，开关那一路保持关闭。
        if (permissionConfirm) setPermissionConfirm(false);
        // 选择框自己的捕获阶段一般会先关掉它；这里兜一层，保证 Esc 至少不会
        // 落到后面的面板上。
        else if (promptPickerOpen) setPromptPickerOpen(false);
        else if (mcpPrompt !== null) answerMcpPrompt(false);
        else if (sessionDelete !== null) setSessionDelete(null);
        else if (sessionRename !== null) setSessionRename(null);
        else if (projectRename !== null) setProjectRename(null);
        else if (projectConfirm !== null) setProjectConfirm(null);
        else if (projectAgents !== null) setProjectAgents(null);
        else if (projectDialog !== null) setProjectDialog(null);
        else if (titlebarManagerOpen) setTitlebarManagerOpen(false);
        else if (policyEditor !== null) setPolicyEditor(null);
        else if (capabilityEditor !== null) setCapabilityEditor(null);
        else if (updateOpen) setUpdateOpen(false);
        else if (aboutOpen) setAboutOpen(false);
        else if (feedbackOpen) setFeedbackOpen(false);
        else if (helpOpen) setHelpOpen(false);
        else if (settingsOpen) setSettingsOpen(false);
        else if (memoryOpen) setMemoryOpen(false);
        else if (outputsOpen) setOutputsOpen(false);
        else if (extensionsOpen) setExtensionsOpen(false);
        else if (boardOpen) setBoardOpen(false);
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    anyDialog,
    helpOpen,
    feedbackOpen,
    aboutOpen,
    updateOpen,
    settingsOpen,
    memoryOpen,
    outputsOpen,
    extensionsOpen,
    boardOpen,
    confirm,
    permissionConfirm,
    extensionConfirms,
    projectDialog,
    projectConfirm,
    projectRename,
    sessionRename,
    sessionDelete,
    projectAgents,
    titlebarManagerOpen,
    policyEditor,
    capabilityEditor,
    mcpPrompt,
  ]);

  /**
   * 快捷键动作每次都取**最新一次渲染**的闭包。
   *
   * 监听器只在快捷键表或对话框状态变化时重挂；如果动作也直接写在监听器里，
   * Ctrl+N 会用到挂载那一刻的 `selectedProjectId`，切了项目还是往老项目里建。
   */
  const shortcutActions = useRef<(id: ShortcutId) => void>(() => {});
  shortcutActions.current = (id) => {
    switch (id) {
      case "newSession":
        void newSession();
        break;
      case "newProject":
        setProjectDialog({ mode: "create" });
        break;
      case "searchSessions":
        // 侧栏收着就先展开；在技能/子 Agent 面孔时先回到会话面孔。
        if (agentsOpen || skillsOpen) enterSessionModule();
        else updateCollapsed(false);
        setSidebarSearchNonce((n) => n + 1);
        break;
      case "focusComposer":
        composerRef.current?.focus();
        break;
      case "modelPicker":
        // 和 `/model` 同一条规矩：没有接入点就没得选，落回设置页去新增。
        if (endpoints.length === 0 || !composerRef.current) openSettings("models");
        else composerRef.current.openModelPicker();
        break;
      case "viewBack":
        goBackView();
        break;
      case "viewForward":
        goForwardView();
        break;
      case "sidebar":
        toggleCollapsed();
        break;
      case "outputs":
        toggleOutputs();
        break;
      case "board":
        toggleTaskBoard();
        break;
      case "memory":
        onCommand("/memory");
        break;
      case "extensions":
        onCommand("/extensions");
        break;
      case "skills":
        if (!skillsAvailable) {
          hint(
            "技能跟着深度AI 开关走。先在「设置 → 深度设置」里打开深度AI，再用技能。",
            { action: { label: "打开深度设置", onClick: () => openSettings("deep") } },
          );
        } else void enterSkillsModule();
        break;
      case "agents":
        if (!agentsAvailable) {
          hint(
            "子 Agent 跟着深度AI 开关走。先在「设置 → 深度设置」里打开深度AI，再用子 Agent。",
            { action: { label: "打开深度设置", onClick: () => openSettings("deep") } },
          );
        } else void enterAgentsModule();
        break;
      case "openTerminal":
      case "openBrowser":
      case "openAppearance":
      case "openMcpConfig": {
        const toolId = {
          openTerminal: "kivai_terminal",
          openBrowser: "kivai_browser",
          openAppearance: "kivai_appearance",
          openMcpConfig: "kivai_mcp_config",
        }[id];
        void openExtensionTool(toolId).catch((e) => showError(errText(e)));
        break;
      }
      case "voiceToggle":
        if (voice?.enabled !== true) {
          hint("语音输入还没打开。先在「设置 → 通用设置 → 语音输入」里打开它。", {
            action: { label: "打开设置", onClick: () => openSettings() },
          });
        } else void toggleVoice();
        break;
      case "nextTool":
      case "prevTool": {
        if (processes.length === 0) break;
        const step = id === "nextTool" ? 1 : -1;
        const at = processes.findIndex((p) => p.processId === activeToolId);
        const next =
          at === -1
            ? step === 1
              ? 0
              : processes.length - 1
            : (at + step + processes.length) % processes.length;
        showToolView(processes[next].processId);
        break;
      }
      case "settings":
        openSettings();
        break;
      case "docs":
        void openManual();
        break;
      case "toggleTheme":
        setThemeMode(theme === "dark" ? "light" : "dark");
        break;
    }
  };

  /**
   * 全局快捷键。
   *
   * 挂 window 的冒泡阶段而不是 capture：设置页录制快捷键时会在 capture 里
   * `stopPropagation`，这样按下组合键不会顺手把设置页关掉、也不会触发动作。
   *
   * 有模态层开着时整组不生效——F1 在设置页里应该是「帮助」，而不是再开一层
   * 操作文档；而且确认框、项目框这类正在等答复的层，不能被快捷键绕过去。
   * 右侧栏不算模态层：它开着时快捷键照常可用。
   */
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.repeat || e.isComposing || blockingDialog) return;
      const pressed = bindingFromEvent(e);
      if (!pressed) return;
      const def = SHORTCUT_DEFS.find((d) => shortcuts[d.id] === pressed);
      if (!def) return;
      e.preventDefault();
      e.stopPropagation();
      shortcutActions.current(def.id);
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [shortcuts, blockingDialog]);

  /**
   * 工具窗口/内嵌工具转发来的组合键。
   *
   * 这些页面的 keydown 到不了主窗口（独立 webview、沙箱 iframe 各是一份文档），
   * bridge 把「可能是快捷键」的组合按 `Ctrl+Shift+E` 的形状送过来。执行判据和
   * 主窗口自己按键完全一致：有模态层就不执行，只有当前快捷键表里的组合才认。
   */
  const forwardedShortcutRef = useRef<(binding: string) => void>(() => {});
  forwardedShortcutRef.current = (binding) => {
    if (blockingDialog) return;
    const def = SHORTCUT_DEFS.find((d) => shortcuts[d.id] === binding);
    if (def) shortcutActions.current(def.id);
  };

  useEffect(() => {
    const off = listen<string>("shortcut:forward", (event) => {
      if (typeof event.payload === "string") {
        forwardedShortcutRef.current(event.payload);
      }
    });
    return () => {
      void off.then((fn) => fn()).catch(() => {});
    };
  }, []);

  // ─────────────────────────── 渲染 ───────────────────────────

  const items: StreamItem[] = useMemo(
    () => (pending ? [...messages, pending] : messages),
    [messages, pending],
  );

  // 侧栏圆点：确认 > 排队 > 生成中/后台在跑。
  // 都在等用户的那条最该被看见，所以 confirm 最后写。
  // 计划已完成不再画圆点（用户 2026-11-22）：常驻的「完成」会被当成没读过的
  // 通知；计划总览挪到任务看板，这里只留眼下正在发生的事。
  const sessionStatus: Record<string, SessionStatus> = {};
  // 后台子 Agent 不等于会话在生成，但用户同样需要知道「这条还没闲着」。
  for (const run of allSubagentRuns) {
    sessionStatus[run.parentSessionId] = "running";
  }
  for (const [sid, running] of Object.entries(busySessions)) {
    if (running) sessionStatus[sid] = "running";
  }
  for (const [sid, ahead] of Object.entries(queuedAheadBySession)) {
    if (ahead > 0) sessionStatus[sid] = "queued";
  }
  for (const sid of Object.keys(confirmBySession)) {
    sessionStatus[sid] = "confirm";
  }
  // 任务看板的实时运行态。和上面的侧栏圆点同源，但细分为四档；覆盖顺序
  // 就是优先级（后台 < 生成中 < 排队 < 等确认），后写的更紧急。
  const boardRunStatus: Record<string, BoardRunStatus> = {};
  for (const run of allSubagentRuns) {
    boardRunStatus[run.parentSessionId] = "background";
  }
  for (const [sid, running] of Object.entries(busySessions)) {
    if (running) boardRunStatus[sid] = "generating";
  }
  for (const [sid, ahead] of Object.entries(queuedAheadBySession)) {
    if (ahead > 0) boardRunStatus[sid] = "queued";
  }
  for (const sid of Object.keys(confirmBySession)) {
    boardRunStatus[sid] = "confirm";
  }
  // 左栏会话行的计划进度（悬停提示）。项目汇总和这里用同一份摘要。
  // 已落定 = done + skipped；有跳过时把跳过数单独写出来，和注入/看板同口径。
  const planProgress: Record<string, string> = {};
  for (const [sid, summary] of Object.entries(planSummaries)) {
    const skipped =
      summary.skippedSteps > 0 ? ` · 跳过 ${summary.skippedSteps}` : "";
    const counts =
      summary.skippedSteps > 0
        ? `完成 ${summary.doneSteps} · 跳过 ${summary.skippedSteps} · 共 ${summary.totalSteps} 步`
        : `${summary.finishedSteps}/${summary.totalSteps} 步`;
    if (summary.ended) {
      planProgress[sid] = `计划已结束（${counts}）`;
    } else if (summary.finished) {
      planProgress[sid] = `计划已完成（${counts}）`;
    } else if (summary.needsInput) {
      planProgress[sid] = `计划 ${summary.finishedSteps}/${summary.totalSteps} 步${skipped} · 等你回答`;
    } else {
      planProgress[sid] = `计划 ${summary.finishedSteps}/${summary.totalSteps} 步${skipped}${
        summary.currentStepTitle ? ` · ${summary.currentStepTitle}` : ""
      }`;
    }
  }
  // 项目层的「计划 N 条 · 全部完成」已删（用户 2026-11-22）：那是一个常驻的
  // 完成状态，不是可操作信息；跨会话总览改由任务看板负责。
  // 排队中的会话也在 `busySessions` 里（发送那一刻就置上了），但它们没在生成；
  // 状态栏说「N 个会话在生成」时不该把它们算进去。
  const runningCount = Object.entries(busySessions).filter(
    ([sid, running]) => running && !(queuedAheadBySession[sid] > 0),
  ).length;

  const activeProcess =
    processes.find((p) => p.processId === activeToolId) ?? null;
  const toolActive = activeProcess !== null;
  // AI 交互区同时只能有一个界面（用户 2026-12-11 定）：工具窗口、技能屏、
  // 子 Agent 设置屏任何一块摆着，底下的对话层就整层藏掉。面板是半透明的
  // （外观带壁纸时 canvas 只盖 0.82），光靠不透明盖不住会话正文。
  // 子 Agent 只在面板真的摆出来时才算盖住：读定义那一刻不闪一下空白。
  const agentCovered =
    agentEditor !== null && (agentEditor.id === null || editingAgent !== null);
  const mainCovered = toolActive || skillView !== null || agentCovered;

  // 输入框只建一次，两处摆：零消息的首屏里放在标题下面（由 ChatStream 渲染），
  // 有消息之后回到主区底部。两处同时只会存在一个，不会出现两个战场。
  // 参数是「是不是给首屏用」：首屏那份不画底部免责说明（那句话另摆在窗口
  // 最底下），输入区也比会话底部那份高一点。
  const renderComposer = (emptyScreen: boolean) => (
    <Composer
      ref={composerRef}
      // 语音识别结果由事件送回来，经这个句柄插进输入框（不自动发送）。
      voiceStatus={voice}
      onVoiceToggle={() => void toggleVoice()}
      // 压缩期间和生成期间一样停用：它用的是同一个取消令牌，界面也得
      // 显示同一套「停止/Esc 可中断」。
      disabled={busy || compacting}
      compacting={compacting}
      readOnly={currentArchived}
      busy={busy || compacting}
      dialogOpen={anyDialog}
      thinkingLevel={thinkingLevel}
      thinkingSupported={thinkingSupported}
      onThinkingChange={(level) => void changeThinking(level)}
      deepEnabled={deep?.enabled === true}
      endpoints={endpoints}
      modelEndpointId={pick.endpointId}
      model={pick.model}
      onPickModel={(epId, m) => void pickModel(epId, m)}
      sessionId={currentId}
      promptPickerOpen={promptPickerOpen}
      onOpenPrompts={() => setPromptPickerOpen(true)}
      onClosePrompts={() => setPromptPickerOpen(false)}
      permissionMode={permissionMode}
      onPermissionMode={(m) => {
        // 完全权限不直接改：先摆风险提示，用户亲手勾选确认之后才落库。
        // 另外两档本来就是用户已经在用的档位，点了立刻生效。
        if (m === "full") {
          setPermissionConfirm(true);
          return;
        }
        void api
          .setPermissionMode(m)
          .then(setDeep)
          // 失败时界面不能假装改了：重新读一次后端真实状态，把选择器拨回去。
          .catch(() => void api.getDeepState().then(setDeep).catch(() => {}));
      }}
      onSend={(t, files) => void send(t, files)}
      // 生成/压缩中回车：只入队，不打断当前这一轮（不是上一版那个「停止再发」）。
      onQueue={queueDraft}
      // ＋ → 项目：和侧边栏同一个新建项目对话框，区别只在建完之后
      // **当前这条会话挂过去**，而不是另开一条（用户 2026-10-24 定的）。
      onNewProject={() =>
        setProjectDialog({
          mode: "create",
          attachSessionId: currentId ?? undefined,
        })
      }
      onFeedback={() => setFeedbackOpen(true)}
      onAbort={abort}
      onCommand={onCommand}
      showDisclaimer={!emptyScreen}
      tall={emptyScreen}
      // 首屏挂载即聚焦；发第一条消息时输入框挪回底部、重新挂载，也靠这一次
      // 找回光标（否则打完第一句就要再点一下输入框）。
      autoFocus
    />
  );

  /** 当前会话的待发队列：渲染看 state，是否暂停看 ref（暂停和队列变化同步）。 */
  const outbox = currentId ? (outboxBySession[currentId] ?? []) : [];
  const outboxPaused = currentId ? pausedRef.current[currentId] === true : false;
  const renderOutbox = () =>
    currentId && outbox.length > 0 ? (
      <OutboxBar
        items={outbox}
        paused={outboxPaused}
        onRestore={(id) => restoreQueued(currentId, id)}
        onRemove={(id) => removeQueued(currentId, id)}
        onRestoreAll={() => restoreOutboxToComposer(currentId)}
      />
    ) : null;

  /**
   * 技能/子 Agent 的面板正盖在主区上时，提示挂在面板里；否则挂在左栏。
   * 两边只挂一处，免得同一条提示出现两次。
   */
  const skillPanelVisible =
    skillsOpen &&
    (skillView?.kind === "automation" ||
      skillView?.kind === "archived" ||
      skillView?.kind === "new" ||
      (skillView !== null && (skillTarget !== null || skillDraftTarget !== null)));
  const agentPanelVisible =
    agentsOpen &&
    agentEditor !== null &&
    (agentEditor.id === null || editingAgent !== null);

  if (bootError) {
    return (
      <div className="flex h-screen items-center justify-center bg-canvas p-10">
        <div className="max-w-lg">
          <div className="mb-2 text-danger">启动失败</div>
          <div className="selectable whitespace-pre-wrap break-words text-[13px] leading-relaxed text-muted">
            {bootError}
          </div>
          <div className="mt-4 text-[12px] leading-relaxed text-muted">
            常见原因是数据目录没有写权限。日志在{" "}
            <code className="selectable text-ink">{info?.dbPath ?? "应用数据目录"}</code> 附近。
          </div>
        </div>
      </div>
    );
  }

  // 旧计划已完成、用户又发了新消息：在模型写新计划前把计划条降成灰色，
  // 免得「计划已完成」一直看起来像当前任务。只看最后一条用户消息的时间，
  // 计划是在那之后写的（updatedAt 更晚）就恢复正常口径。
  let lastUserAt = 0;
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i].role === "user") {
      lastUserAt = messages[i].createdAt;
      break;
    }
  }
  const planStale =
    plan?.finished === true && !plan.ended && lastUserAt > plan.updatedAt;
  // 计划停在等回答、且之后用户还没发新消息：把问题放到对话区末尾。
  // 用户一发消息卡片就收起，等模型写回计划；避免回答完了还挂着「等你回答」。
  //
  // 这一轮还在跑时不显示：模型是在回复中途写 blocked 的，`plan-changed` 一到
  // 卡片就会冒出来，而正文当时还在流。等这一轮跑完再显示，问题和选项才会一起
  // 到位，也不会出现卡片中途消失或位置跳动。计划条和任务看板不受这条影响，
  // 它们照常实时更新。
  const blockedStep =
    !currentBusy && plan?.needsInput && plan.updatedAt > lastUserAt
      ? plan.steps.find((s) => s.status === "blocked" && s.blocked !== null)
      : undefined;
  const planAsk: PlanAsk | null = blockedStep?.blocked
    ? {
        stepId: blockedStep.id,
        question: blockedStep.blocked.question,
        options: blockedStep.blocked.options,
        checked: blockedStep.blocked.checked,
      }
    : null;

  return (
    <div
      className="app-shell flex h-screen flex-col overflow-hidden bg-canvas text-ink"
      data-surface="none"
    >
      {/* 扩展工具背景图的画布。没应用外观时 `display:none`，不占位也不拦点击。 */}
      <div id="kivai-backdrop" aria-hidden />
      {/* 窗口无边框，整条标题栏由前端画：左边帮助/关于，右边窗口按钮。
          侧边栏开关在下面那条常驻工具栏上。 */}
      <TitleBar
        canGoBack={canGoBack}
        canGoForward={canGoForward}
        onGoBack={goBackView}
        onGoForward={goForwardView}
        onOpenDocs={() => void openManual()}
        onOpenFeedback={() => setFeedbackOpen(true)}
        onOpenSettings={() => openSettings()}
        onOpenAbout={() => setAboutOpen(true)}
        onCheckUpdate={() => setUpdateOpen(true)}
        extensionEnabled={deep?.enabled === true}
        titlebar={titlebar}
        extensions={extensions}
        onOpenExtensions={openExtensions}
        onOpenTool={(id) => {
          void openExtensionTool(id).catch((e) => showError(errText(e)));
        }}
        onManageTitlebar={() => setTitlebarManagerOpen(true)}
      />

      {/* 这一行的底色跟着工具栏/标题栏走：主区域（或侧边栏）左上角要切一个
          小圆角，圆角外面露出来的就是这层，不能让它露出窗口底色（用户
          2026-10-27）。换外观后这层是透明的，圆角外侧那一小块由
          `.corner-wedge` 补上（见下面 `<main>` 后面的楔子）。
          `relative` 是给它当定位基准的。 */}
      <div className="relative flex min-h-0 flex-1 bg-chrome" data-surface="none">
        {/* 常驻工具栏：它永远在，侧边栏是它右边独立的一栏。 */}
        <Toolbar
          deepEnabled={deep?.enabled === true}
          sessionOpen={!agentsOpen && !skillsOpen}
          onOpenSession={enterSessionModule}
          agentsAvailable={agentsAvailable}
          agentsOpen={agentsOpen}
          onOpenAgents={() => void enterAgentsModule()}
          skillsAvailable={skillsAvailable}
          skillsOpen={skillsOpen}
          onOpenSkills={() => void enterSkillsModule()}
          processes={processes}
          activeToolId={activeToolId}
          onSelectProcess={(processId) => showToolView(processId)}
          onCloseProcess={(processId) => {
            void closeProcess(processId).catch(() => {});
          }}
          onOpenOutputs={toggleOutputs}
          onOpenMemory={() => {
            // 和产出/扩展一致：再点一次收起记忆面板。
            if (memoryOpen) {
              setMemoryOpen(false);
              return;
            }
            setMemoryOpen(true);
            // 右侧那一栏同时只放一个面板：开一个就收别的。
            setOutputsOpen(false);
            setExtensionsOpen(false);
            setBoardOpen(false);
            // 打开面板 = 用户现在就要看最新的记忆，所以这一下一定读库；而且读失败
            // 要**说出来**（横幅），不能悄悄给他一个空列表——「它什么都没记住」和
            // 「我没读到」在界面上长得一模一样。
            void refreshMemory();
          }}
          onOpenExtensions={toggleExtensions}
          onOpenSettings={() => openSettings()}
          extensionsAvailable={deep?.enabled === true}
          memoryOpen={memoryOpen}
          outputsOpen={outputsOpen}
          extensionsOpen={extensionsOpen}
          settingsOpen={settingsOpen}
        />

        {/* 独立侧边栏：内容 = 原来的会话列表，少了底部四个固定入口和工具区。
            子 Agent 视图开着时，同一栏换成项目内的定义列表。 */}
        {!collapsed &&
          (agentsOpen ? (
            <AgentSidebar
              agents={subagents}
              projects={projects}
              archivedProjects={archivedProjects}
              selectedId={agentEditor?.id ?? null}
              creating={agentEditor !== null && agentEditor.id === null}
              width={leftShown}
              // 和普通侧栏的收起同一个动作：退出子 Agent 视图、收回整栏。
              onClose={() => {
                closeAgents();
                updateCollapsed(true);
              }}
              onSelect={(id) => showAgentEditor({ id })}
              onCreate={() => showAgentEditor({ id: null })}
              onDuplicate={(id) => void copySubagent(id)}
              onDelete={removeSubagent}
              notice={agentPanelVisible ? null : agentNotice}
              onDismissNotice={() => setAgentNotice(null)}
            />
          ) : skillsOpen ? (
            <SkillsSidebar
              skills={skillList}
              drafts={skillDrafts}
              archived={skillArchived}
              projects={projects}
              filter={skillFilter}
              setFilter={setSkillFilter}
              selectedKey={
                skillView?.kind === "edit"
                  ? skillKey(
                      skillView.projectId,
                      skillView.origin,
                      skillView.dirName,
                    )
                  : null
              }
              selectedDraftKey={
                skillView?.kind === "draft"
                  ? skillKey(
                      skillView.projectId,
                      skillView.origin,
                      skillView.dirName,
                    )
                  : null
              }
              selectedArchivedKey={
                skillView?.kind === "archived"
                  ? skillKey(
                      skillView.projectId,
                      skillView.origin,
                      skillView.archiveName,
                    )
                  : null
              }
              selectedAutomation={
                skillView?.kind === "automation" ? skillView.view : null
              }
              width={leftShown}
              onClose={() => {
                closeSkills();
                updateCollapsed(true);
              }}
              onSelect={selectSkill}
              onSelectDraft={selectSkillDraft}
              onSelectArchived={selectArchived}
              onSelectAutomation={selectAutomation}
              onImportSkills={() => setSkillImportOpen(true)}
              onCreateSkill={openNewSkill}
              onRevealSkill={(item) => void revealSkillFolder(item)}
              onRevealArchived={(item) => void revealArchivedFolder(item)}
              onDeleteArchived={deleteArchivedItem}
              notice={skillPanelVisible ? null : skillNotice}
              onDismissNotice={() => setSkillNotice(null)}
            />
          ) : (
            <Sidebar
              sessions={sessions}
              projects={projects}
              archivedProjects={archivedProjects}
              selectedProjectId={selectedProjectId}
              deepEnabled={deep?.enabled === true}
              agentsEnabled={agentsAvailable}
              currentId={currentId}
              sessionStatus={sessionStatus}
              planProgress={planProgress}
              toolActive={activeToolId !== null}
              width={leftShown}
              blankIds={blankIds}
              onSelect={(id) => void openSession(id)}
              onCreate={() => void newSession()}
              onDelete={openSessionDelete}
              onRename={openSessionRename}
              onSetPinned={(id, pinned) => void setSessionPinned(id, pinned)}
              onSelectProject={(p) => void selectProject(p)}
              onCreateProject={() => setProjectDialog({ mode: "create" })}
              onCreateProjectSession={(p) => void createProjectSession(p)}
              onRenameProject={(p) => setProjectRename(p)}
              onEditProjectPath={(p) => setProjectDialog({ mode: "path", project: p })}
              onManageProjectAgents={(p) => setProjectAgents(p)}
              onArchiveProject={(p) => setProjectConfirm({ kind: "archive", project: p })}
              onDeleteProject={(p) => setProjectConfirm({ kind: "delete", project: p })}
              onRestoreProject={(p) => void restoreProject(p)}
              onClose={() => updateCollapsed(true)}
              notice={projectNotice}
              onDismissNotice={() => setProjectNotice(null)}
              searchNonce={sidebarSearchNonce}
            />
          ))}
  
        {/* 能拉的只有独立侧边栏；工具栏是固定 44px，没有把手。 */}
        {!collapsed && (
          <PaneResizer
            side="left"
            width={leftShown}
            min={LEFT_MIN}
            max={leftMaxNow}
            resetTo={LEFT_DEFAULT}
            onResize={setLeftWidth}
          />
        )}
  
        {/* `border-l` 就是两栏之间那条 1px 分隔线（用户 2026-11-10 参照
            WorkBuddy）。把它画在主区自己的左边框上，而不是边界上另外画一根
            直线：侧边栏关着时，边框会自然沿着 `rounded-tl-[10px]` 的圆弧
            拐弯，圆角接缝不会出现一小截断掉的竖线；侧边栏开着时，主区与
            侧边栏的交界改直角（用户 2026-11-12 定的）。 */}
        <main
          className={`relative isolate flex min-w-0 flex-1 flex-col overflow-hidden border-l border-line/50 bg-canvas ${
            collapsed ? "rounded-tl-[10px]" : ""
          }`}
          data-surface="canvas"
        >
          {/* 对话层始终按原尺寸挂载：工具视图/技能屏/子 Agent 屏切回来后，
              ChatStream 的吸底、输入框草稿和附件都还在。被盖住时只加 inert，
              不 display:none。但盖在上面的图层是透明的（要透出壁纸），所以
              还要用 `invisible` 把对话内容藏住——`visibility:hidden` 不改变
              布局，滚到哪儿、草稿和附件都原样保留。 */}
          <div
            className={`flex min-h-0 flex-1 flex-col ${
              mainCovered ? "invisible" : ""
            }`}
            inert={mainCovered}
            aria-hidden={mainCovered}
          >
          {/* 标题居中（用户 2026-11-18 定）：左项目徽标、中间会话名、右归档徽标。
              左右两格都是 `flex-1 basis-0`，宽度永远相等，所以中间那格落在
              整栏正中；不会因为两边内容长短而偏。

              项目徽标贴着标题左侧（用户 2026-12-21 定）：放在左格里右对齐，
              不参与居中计算——标题居中只靠左右两格等宽，项目名长了就在左格内
              截断，不会把标题挤偏。垂直方向和标题同用 `items-center` 对齐。

              上下内边距不对称（用户 2026-12-21 定）：标题离上方标题栏（36px）
              的距离要和离下面「计划」文字的距离相等；原来 `py-1.5` 时标题偏上
              约 3px，改 pt-[9.5px] pb-[2.5px] 后两边视觉间距一致，整行总高不变
              （状态栏和对话区不会跟着上下跳）。 */}
          <header className="flex items-center gap-2 px-5 pt-[9.5px] pb-[2.5px]">
            <div className="flex min-w-0 flex-1 basis-0 items-center justify-between gap-2">
              {/* 新建会话（用户 2026-12-21 定）：和侧边栏「+ 新会话」、Ctrl+N、
                  `/new` 走同一个入口 `newSession()`。放在标题行最左侧，靠行
                  自己的 px-5 左边距，和右侧按钮距右边的 20px 对称；颜色/尺寸
                  照常驻工具栏的图标按钮（text-ink、悬停 bg-selected、28px 按钮、
                  16px 图标）。 */}
              <button
                type="button"
                onClick={() => void newSession()}
                className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected"
                data-tip="新建会话"
                aria-label="新建会话"
              >
                <NewSessionIcon className="h-4 w-4" />
              </button>
              {currentProject && (
                <span
                  className="min-w-0 truncate rounded bg-line/40 px-1.5 py-px text-[11px] text-muted"
                  data-tip={currentProject.path}
                >
                  {currentProject.name}
                </span>
              )}
            </div>

            {/* 会话名 + 铅笔是一个整体（用户 2026-11-19 定）：整块就是一个按钮，
                悬停时整块同色高亮，铅笔只是块里的图标、不再单独高亮；点名字、
                点图标、点块内空白都打开重命名。铅笔常驻占位、只淡入淡出，所以
                出现时标题不会横跳。没有会话、还没说过话的「新会话」和只读的
                已归档会话都不是按钮：不显示铅笔，不响应点击，也不挂悬停高亮。
                整块不弹任何悬停提示：名称提示就是名称本身，铅笔也不要
                「重命名会话」那条（用户 2026-11-19 定）。 */}
            {current && !currentArchived && !blankSession ? (
              <button
                onClick={() => openSessionRename(current.id)}
                className="group flex min-w-0 max-w-[50%] shrink cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[13px] font-medium text-ink transition-colors hover:bg-hover"
                aria-label="重命名会话"
              >
                <span className="min-w-0 truncate">{current.title}</span>
                <PencilIcon className="h-3.5 w-3.5 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              </button>
            ) : (
              <span
                className={`min-w-0 truncate rounded px-1.5 py-0.5 text-[13px] ${
                  current ? "font-medium text-ink" : "text-muted"
                }`}
              >
                {current?.title ?? "会话"}
              </span>
            )}

            <div className="flex min-w-0 flex-1 basis-0 items-center justify-end gap-2">
              {currentArchived && (
                <span
                  className="shrink-0 rounded border border-line px-1.5 py-px text-[11px] text-muted"
                  data-tip="归档项目是只读记录：能看历史，不能发消息。要接着聊，先在侧边栏项目栏里点它右边的恢复图标。"
                >
                  已归档 · 只读
                </span>
              )}
              {/* 在对话浮窗中打开（用户 2026-12-21 定）：打开一个独立的小对话
                  浮窗；已经开着就把它叫到前面并切到这条会话。图标样式和新建
                  会话按钮同一个。 */}
              {current && (
                <button
                  type="button"
                  onClick={() => {
                    // 先记下浮窗将停在哪儿：就算浮窗还没加载完、用户马上在
                    // 主窗口切走，这条空白新会话也不会被抢着收掉。
                    floatSessionRef.current = current.id;
                    void api.openChatFloat(current.id).catch((e) => {
                      floatSessionRef.current = null;
                      showError(errText(e));
                    });
                  }}
                  className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected"
                  data-tip="在对话浮窗中打开"
                  aria-label="在对话浮窗中打开"
                >
                  <FloatWindowIcon className="h-4 w-4" />
                </button>
              )}
              {/* 会话操作（用户 2026-12-21 定）：和左侧栏会话列表的 `···` 菜单
                  同一组功能（置顶/取消置顶、重命名、删除）。空白「新会话」和
                  已归档的只读会话不给入口——和侧栏同一条规矩。 */}
              {current && !currentArchived && !blankSession && (
                <div data-header-menu="1" className="relative shrink-0">
                  <button
                    type="button"
                    onClick={(e) => {
                      if (headerMenu) {
                        setHeaderMenu(null);
                        return;
                      }
                      const r = e.currentTarget.getBoundingClientRect();
                      setHeaderMenu({
                        top: r.bottom + 4,
                        right: window.innerWidth - r.right,
                      });
                    }}
                    className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected"
                    data-tip="会话操作"
                    aria-label="会话操作"
                    aria-haspopup="menu"
                    aria-expanded={headerMenu !== null}
                  >
                    <EllipsisBoldIcon className="h-4 w-4" />
                  </button>
                  {headerMenu && (
                    <PopMenu
                      label="会话操作"
                      onClose={() => setHeaderMenu(null)}
                      className="fixed z-50 w-44"
                      style={{ top: headerMenu.top, right: headerMenu.right }}
                    >
                      <PopMenuItem
                        icon={
                          current.pinned ? (
                            <PinOffIcon className="h-3.5 w-3.5" />
                          ) : (
                            <PinIcon className="h-3.5 w-3.5" />
                          )
                        }
                        onClick={() => {
                          setHeaderMenu(null);
                          void setSessionPinned(current.id, !current.pinned);
                        }}
                      >
                        {current.pinned ? "取消置顶" : "置顶"}
                      </PopMenuItem>
                      <PopMenuItem
                        icon={<PencilIcon />}
                        onClick={() => {
                          setHeaderMenu(null);
                          openSessionRename(current.id);
                        }}
                      >
                        重命名
                      </PopMenuItem>
                      <PopMenuItem
                        danger
                        icon={<TrashIcon />}
                        onClick={() => {
                          setHeaderMenu(null);
                          openSessionDelete(current.id);
                        }}
                      >
                        删除
                      </PopMenuItem>
                    </PopMenu>
                  )}
                </div>
              )}
            </div>
          </header>
  
          <StatusBar
            // 计划条占掉原来的「接入点 / 模型 · 本地/云端 · 工作目录」那一簇；
            // 接入点和模型改由输入框里的模型选择器显示（接入点名·模型名）。
            plan={plan}
            planStale={planStale}
            onEndPlan={async () => {
              if (currentId) await endPlanEntry(currentId);
            }}
            showPlan={deep?.enabled === true}
            // 未激活时状态栏左边摆激活引导；状态还没读到时传 null，不摆。
            deepEnabled={deep ? deep.enabled : null}
            onOpenDeepSettings={() => openSettings("deep")}
            boardOpen={boardOpen}
            onOpenBoard={toggleTaskBoard}
            model={pick.model}
            lastStats={lastStats}
            messages={messages}
            busy={busy}
            queuedAhead={queuedAhead}
            runningCount={runningCount}
            // 上下文用量圆环从输入框右下角搬到右上角；一条消息都没有时
            // 仍不摆空圆环（2026-11-05 的规矩没变）。
            contextWindow={contextUsage.windowTokens}
            contextUsed={contextUsage.usedTokens}
            contextEstimated={contextUsage.estimated}
            contextMessages={contextUsage.messagesTokens}
            contextSummary={contextUsage.summaryTokens}
            contextBreakdown={contextUsage.breakdown}
            contextMeasuredAt={contextUsage.measuredAt}
            showContextUsage={messages.length > 0}
            autoApprove={autoApprove}
            onRevokeAutoApprove={revokeAutoApprove}
            // 深度AI 关着时策略整块不成立（后端连包都不扫），徽标跟着藏。
            policyActive={deep?.enabled === true ? (policy?.active.length ?? 0) : 0}
            policyPaused={deep?.enabled === true && policy?.paused === true}
            onPausePolicy={(paused) => void pausePolicy(paused)}
          />

          {/* 后台子 Agent：这段对话派出去、现在还在跑的。属于这一屏的状态，
              所以摆在状态栏下面、消息上面；工具视图盖上来时跟着对话一起藏。
              停止只取消这一次运行：已经产出的内容不受影响，停完会落一条
              「已停止」的通知，但不会自动续聊。 */}
          {subagentRuns.length > 0 && (
            <div className="flex shrink-0 flex-col border-b border-line bg-panel px-5 py-1">
              {subagentRuns.map((r) => {
                const stopping = stoppingRuns.includes(r.id);
                return (
                  <div
                    key={r.id}
                    className="flex items-center gap-2 py-0.5 text-[12px]"
                  >
                    <SubagentsIcon className="h-3.5 w-3.5 shrink-0 text-accent" />
                    <span className="min-w-0 flex-1 truncate">
                      子 Agent「{r.name}」在后台运行中
                      {stopping && "，正在停止…"}
                    </span>
                    <button
                      onClick={() => void stopSubagentRun(r.id)}
                      disabled={stopping}
                      className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-selected hover:text-danger disabled:cursor-default disabled:opacity-40"
                      data-tip={stopping ? "正在停止…" : "停掉这一次后台运行"}
                      aria-label="停止这次后台运行"
                    >
                      <StopIcon className="h-3 w-3" />
                    </button>
                  </div>
                );
              })}
              {subagentRuns.length > 1 && (
                <button
                  onClick={() => void stopAllSubagentRuns()}
                  className="mt-0.5 cursor-pointer self-end rounded px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover hover:text-ink"
                >
                  全部停止
                </button>
              )}
            </div>
          )}

          {/* 工具轨迹是基础功能的一部分（2026-10-28 起本机工具不再看总开关），
              所以一直显示；历史里真跑过的轮次也一样。 */}
          <ChatStream
            items={items}
            // 压缩边界：每条挂在锚点消息下面，展开能看当时那份摘要。
            compactions={compactions}
            // 产出列表（全局）：消息结果区用它把登记的音频产出挂回对应消息。
            outputs={outputs}
            // 「回到对话」：跳过去、滚到那条消息、短暂高亮一下（见 ChatStream）。
            // 产出是全局列表，跨会话跳转是常态，所以这一步由 App 负责先换会话。
            focus={focusMessage}
            // 发送之后强制回到最新（见 `send()`）
            pinBottomAt={pinBottomAt}
            // 空状态三张卡片的动作。由 App 给，空状态自己不知道这些入口在谁手里。
            // 「配置模型」总是落到设置的模型页（用户 2026-12-02 定，恢复原来的
            // 入口行为）；「添加工作目录」落在通用设置并把工作目录滚到眼前。
            onOpenSettings={() => openSettings("models")}
            onOpenWorkspace={() => openSettings("general", true)}
            onOpenHelp={() => setHelpOpen(true)}
            // 零消息首屏的输入框，摆在标题下面（免责说明另摆在窗口最底下）。
            // 状态行/错误卡片跟着它走：全局那两处只渲染有消息的会话。
            emptyComposer={
              <div className="w-full">
                {(shownStatus || errorToast) && (
                  <div className="mx-auto w-full max-w-[812px] space-y-1.5 px-4 pb-1.5">
                    {shownStatus && (
                      <StatusLine status={shownStatus} onDismiss={clearStatus} />
                    )}
                    {errorToast && (
                      <ErrorCard
                        key={errorToast.id}
                        text={errorToast.text}
                        onDismiss={() => setErrorToast(null)}
                      />
                    )}
                  </div>
                )}
                {/* 待发队列跟着输入框走：首屏也可能入队（并行关着时别的会话在跑）。 */}
                {renderOutbox()}
                {renderComposer(true)}
              </div>
            }
            // 计划停下来等回答时，问题和可选项放在对话末尾；计划条只留状态。
            planAsk={planAsk}
            onPickPlanOption={(index) =>
              planAsk
                ? // 点选项 = 直接确认：不填输入框、不写用户消息，后端把选择写进
                  // 计划后接着跑这一轮。失败时返回 false，卡片把选项放回来。
                  send("", [], { stepId: planAsk.stepId, optionIndex: index })
                : false
            }
          />
          </div>

          {/* 对话界面的临时状态/操作失败：输入框正上方一条状态行、一张错误卡片。
              功能界面自己的提示由各自的面板渲染（见 `skillNotice`、`agentNotice`
              等），不挤到这里。回执几秒后自己消失；操作引导和错误卡片留着。

              零消息会话的输入框在首屏里，状态另由 `emptyComposer` 上面那一份
              显示——这里只管有消息的会话，否则同一个状态会在窗口底部再出现一次。 */}
          {items.length > 0 && shownStatus && (
            <div
              className={`shrink-0 px-4 ${mainCovered ? "invisible" : ""}`}
              inert={mainCovered}
              aria-hidden={mainCovered}
            >
              <StatusLine status={shownStatus} onDismiss={clearStatus} />
            </div>
          )}
          {items.length > 0 && errorToast && (
            <div
              className={`shrink-0 px-4 pb-1 ${mainCovered ? "invisible" : ""}`}
              inert={mainCovered}
              aria-hidden={mainCovered}
            >
              <ErrorCard
                key={errorToast.id}
                text={errorToast.text}
                onDismiss={() => setErrorToast(null)}
              />
            </div>
          )}
  
          {currentArchived && (
            <div
              className={`border-t border-line bg-panel px-5 py-2 text-[12px] leading-relaxed text-muted ${
                mainCovered ? "invisible" : ""
              }`}
              inert={mainCovered}
              aria-hidden={mainCovered}
            >
              这个项目已归档，是只读记录。要接着聊，先在侧边栏项目栏的视图里显示归档项目，
              再点它右边的恢复图标。
            </div>
          )}
  
          {/* 首屏（零消息）时输入框在 ChatStream 里、标题下面；这里只负责有消息
              的会话，把输入框留在底部。位置变了实例会重新挂载，但那一刻草稿
              已经清空、附件也已经交给发送，不会丢东西。
              输入框上方不再留白（2026-11-11）：滚动区的底边就是输入框的上边框，
              内容滚到那里正好被“截断”，看起来像被输入框盖住，但没有任何内容
              被永久遮挡。 */}
          {items.length > 0 && (
            <div
              className={mainCovered ? "invisible" : undefined}
              inert={mainCovered}
              aria-hidden={mainCovered}
            >
              {renderOutbox()}
              {renderComposer(false)}
            </div>
          )}

          {/* 零消息时输入框在标题下面，但这句脚注留在原处——窗口最底下，
              不跟着输入框跑上去（用户 2026-11-04）。 */}
          {items.length === 0 && (
            <div
              inert={mainCovered}
              aria-hidden={mainCovered}
              className={`shrink-0 pb-2.5 text-center text-[10px] leading-snug tracking-[0.16em] text-muted/70 ${
                mainCovered ? "invisible" : ""
              }`}
            >
              内容由AI生成，请注意核实
            </div>
          )}

          {/* 内嵌工具覆盖层：只有存在进程时才挂载；非活动时透明且不可交互，
              但 iframe 继续运行。不用 display:none，WebView2 会节流后台页面。

              这里**不铺底色**，直接用下面主区域的半透明画布和壁纸：扩展页面
              自己的背景留透明时，工具界面就和对话界面落在同一张壁纸上。底下
              的对话内容在 `toolActive` 时已经 `invisible`，不会透上来。 */}
          {processes.length > 0 && (
            <div
              className={`absolute inset-0 z-20 flex flex-col transition-opacity ${
                toolActive ? "opacity-100" : "pointer-events-none opacity-0"
              }`}
              data-surface="none"
              inert={!toolActive}
              aria-hidden={!toolActive}
            >
              {/* 工具视图不再有外层标题条（对话按钮 + 图标/名称 + 关闭）：
                  内容直接顶到主区最上面。终端/浏览器关最后一个标签页即关进程；
                  其它 HTML 工具的名称行和 × 由工具自己的页面或 `ToolViewHost`
                  补的那条细条负责（用户 2026-12-12 定）。 */}

              {toolNotice && (
                <div className="shrink-0 px-3 pt-2">
                  <Notice
                    notice={toolNotice}
                    onDismiss={() => setToolNotice(null)}
                  />
                </div>
              )}

              {/* 对话层在工具视图下整块 `invisible`，那边的状态行/错误卡片跟着
                  藏起来；工具视图自己的那份摆在这里，停止、压缩回执和操作失败
                  在工具窗口里同样看得见。不在工具视图时这层是 `inert` +
                  `opacity-0`，重复挂载不会被读到。 */}
              {(shownStatus || errorToast) && (
                <div className="shrink-0 space-y-1.5 px-4 py-2">
                  {shownStatus && (
                    <StatusLine status={shownStatus} onDismiss={clearStatus} />
                  )}
                  {errorToast && (
                    <ErrorCard
                      key={errorToast.id}
                      text={errorToast.text}
                      onDismiss={() => setErrorToast(null)}
                    />
                  )}
                </div>
              )}

              <div className="relative min-h-0 flex-1">
                {processes.map((p) => (
                  <ToolViewHost
                    key={p.processId}
                    process={p}
                    active={p.processId === activeToolId}
                    chatSessionId={currentId}
                    fontScale={fontScale}
                    theme={theme}
                    appearance={appearance}
                    requestConfirm={requestExtensionConfirm}
                    onTitle={(processId, title) =>
                      setProcesses((prev) =>
                        prev.map((item) =>
                          item.processId === processId
                            ? { ...item, title }
                            : item,
                        ),
                      )
                    }
                    onClose={closeProcess}
                    onShortcut={(binding) =>
                      forwardedShortcutRef.current(binding)
                    }
                    onAppearancePreview={handleAppearancePreview}
                    manualRequest={
                      manualRequest?.processId === p.processId
                        ? manualRequest
                        : null
                    }
                    onManualHandled={() =>
                      setManualRequest((cur) =>
                        cur && cur.processId === p.processId ? null : cur,
                      )
                    }
                  />
                ))}
              </div>
            </div>
          )}

          {/* 子 Agent 设置：盖在对话/工具之上。只在左栏停在子 Agent 视图、
              并且真的选中（或在新建）时出现；改了配置切走就丢。 */}
          {agentsOpen &&
            agentEditor &&
            (agentEditor.id === null || editingAgent !== null) && (
              <AgentSettingsPanel
                key={agentEditor.id ?? "new"}
                projects={projects}
                archivedProjects={archivedProjects}
                agent={editingAgent}
                catalog={agentCatalog}
                catalogLoading={agentCatalogLoading}
                endpoints={endpoints}
                onSave={saveSubagent}
                onSetEnabled={async (enabled) => {
                  if (!editingAgent) return;
                  await setSubagentEnabled(editingAgent.id, enabled);
                }}
                onCopy={() => {
                  if (editingAgent) void copySubagent(editingAgent.id);
                }}
                onCancel={leaveAgentEditor}
                notice={agentNotice}
                onDismissNotice={() => setAgentNotice(null)}
              />
            )}

          {/* 自动化设置：和技能编辑器同一套主区盖子，但它没有要读的正文，
              设置自己按会话去拉。 */}
          {skillsOpen && skillView?.kind === "automation" && (
            <SkillAutomationPanel
              key={skillView.view}
              kind={skillView.view}
              sessionId={currentId}
              onBack={leaveSkillEditor}
              onSkillsChanged={() => void refreshSkills()}
              notice={skillNotice}
              onDismissNotice={() => setSkillNotice(null)}
            />
          )}

          {/* 归档预览：同一套主区盖子，只读；恢复/删除是头部的图标。 */}
          {skillsOpen &&
            skillView?.kind === "archived" &&
            (archivedDetail ? (
              <ArchivedSkillPanel
                key={`archived:${skillView.projectId ?? "global"}:${skillView.origin}:${skillView.archiveName}`}
                detail={archivedDetail}
                origin={skillView.origin}
                projectName={skillView.projectName}
                onBack={leaveSkillEditor}
                onRestore={restoreArchived}
                onDelete={deleteArchived}
                notice={skillNotice}
                onDismissNotice={() => setSkillNotice(null)}
              />
            ) : (
              <div
                className="absolute inset-0 z-30 flex items-center justify-center bg-canvas text-[12px] text-muted"
                data-surface="none"
              >
                读取中…
              </div>
            ))}

          {/* 技能编辑器：同一套主区盖子。正文按需读，读到之前先占住这一屏，
              免得用户看见底下的对话以为没打开。 */}
          {skillsOpen &&
            skillView &&
            (skillView.kind === "edit" || skillView.kind === "draft") &&
            (skillTarget || skillDraftTarget ? (
              <SkillEditorPanel
                key={`${skillView.kind}:${skillView.projectId ?? "global"}:${skillView.origin}:${skillView.dirName}`}
                target={skillTarget}
                draft={skillDraftTarget}
                projectId={skillView.projectId}
                projects={projects
                  .filter((project) => project.archivedAt === null)
                  .map((project) => ({ id: project.id, name: project.name }))}
                projectName={skillView.projectName}
                onSave={saveSkill}
                onSaveDraft={saveSkillDraft}
                onSetFlags={setSkillFlags}
                onSetManaged={setSkillManaged}
                onSetEnabled={setSkillEnabled}
                onArchive={archiveSkill}
                onListHistory={listSkillHistory}
                onReadHistory={readSkillHistory}
                onRestoreHistory={restoreSkillHistory}
                onAcceptDraft={acceptSkillDraft}
                onDiscardDraft={discardSkillDraft}
                onCancel={leaveSkillEditor}
                notice={skillNotice}
                onDismissNotice={() => setSkillNotice(null)}
              />
            ) : (
              <div
                className="absolute inset-0 z-30 flex items-center justify-center bg-canvas text-[12px] text-muted"
                data-surface="none"
              >
                读取中…
              </div>
            ))}

          {/* 新建技能页：和编辑器同一套表单，保存后直接成为真技能。头部没有
              归档和历史版本（用户 2026-12-11 定），作用域默认跟着当前项目。 */}
          {skillsOpen && skillView?.kind === "new" && (
            <SkillEditorPanel
              key={`new:${skillView.projectId ?? "global"}`}
              creating
              defaultProjectId={skillView.projectId}
              target={null}
              draft={null}
              projectId={skillView.projectId}
              projects={projects
                .filter((project) => project.archivedAt === null)
                .map((project) => ({ id: project.id, name: project.name }))}
              projectName={skillView.projectName}
              onSave={saveSkill}
              onSaveDraft={saveSkillDraft}
              onCreate={createSkill}
              onSetFlags={setSkillFlags}
              onSetManaged={setSkillManaged}
              onSetEnabled={setSkillEnabled}
              onArchive={archiveSkill}
              onListHistory={listSkillHistory}
              onReadHistory={readSkillHistory}
              onRestoreHistory={restoreSkillHistory}
              onAcceptDraft={acceptSkillDraft}
              onDiscardDraft={discardSkillDraft}
              onCancel={leaveSkillEditor}
              notice={skillNotice}
              onDismissNotice={() => setSkillNotice(null)}
            />
          )}
        </main>

        {/* 左上角那个小圆角是在 `main`（侧边栏关着时）或 `Sidebar`
            （开着时）上切出来的，弧线外侧那一小块不属于它们。没换外观时
            靠这一行的 `bg-chrome` 垫着；换外观后这一行是透明的，那块会直接
            露出背景图，交角处看起来缺了一角（用户 2026-11-06）。这里补一块
            和工具栏/标题栏同色的楔子：两者左缘都在工具栏右边，所以位置固定
            是工具栏宽度（把手是 0 宽，不占位，用户 2026-11-10）。 */}
        <div
          aria-hidden
          className="corner-wedge"
          style={{ left: TOOLBAR_WIDTH }}
          data-surface="chrome"
        />

        {/* 记忆和产出是同一栏的两个面孔，共用一个把手和一个宽度。 */}
        {rightOpen && (
          <PaneResizer
            side="right"
            width={rightShown}
            min={RIGHT_MIN}
            max={rightMaxNow}
            resetTo={RIGHT_DEFAULT}
            onResize={setRightWidth}
          />
        )}
  
        {memoryOpen && (
          <MemoryPanel
            memories={memories}
            width={rightShown}
            digest={digest}
            cleanup={cleanup}
            retention={retention}
            onClose={() => {
              setMemoryOpen(false);
              setMemoryNotice(null);
            }}
            // 用户点的那一下：读库失败要**说出来**（横幅），不能悄悄给他一个空列表
            // ——「它什么都没记住」和「我没读到」在界面上长得一模一样。
            onRefresh={() => void refreshMemory()}
            onUpdate={(id, content) => void updateMemory(id, content)}
            onDelete={(id) => void deleteMemory(id)}
            onDeleteMany={deleteDailyMemories}
            onRetention={(v) => void changeRetention(v)}
            onJump={(sessionId, messageId) =>
              void jumpToMemory(sessionId, messageId)
            }
            notice={memoryNotice}
            onDismissNotice={() => setMemoryNotice(null)}
          />
        )}
  
        {outputsOpen && (
          <OutputPanel
            outputs={outputs}
            width={rightShown}
            onClose={() => {
              setOutputsOpen(false);
              setOutputNotice(null);
            }}
            onOpen={(id) => void openOutput(id)}
            onReveal={(id) => void revealOutput(id)}
            onRemove={(id) => void removeOutput(id)}
            onRemoveMany={removeOutputs}
            onJump={(sessionId, messageId) =>
              void jumpToOutput(sessionId, messageId)
            }
            notice={outputNotice}
            onDismissNotice={() => setOutputNotice(null)}
          />
        )}

        {extensionsOpen && (
          <ExtensionPanel
            list={extensions}
            width={rightShown}
            flashSignal={extensionsFlash}
            onClose={() => {
              setExtensionsOpen(false);
              setExtensionNotice(null);
            }}
            onOpenTool={(id) =>
              openExtensionTool(id).then(() => undefined)
            }
            onTogglePlugin={toggleExtension}
            onEditPolicy={setPolicyEditor}
            onEditCapability={(id) => setCapabilityEditor({ extensionId: id })}
            onToggleAction={toggleExtensionAction}
            onAddPackage={addExtensionPackage}
            onInspectPackage={(path) => api.inspectExtensionPackage(path)}
            onRemovePackage={removeExtensionPackage}
            onCreateModule={createExtensionModule}
            onRenameModule={renameExtensionModule}
            onRemoveModule={removeExtensionModule}
            onAddToModule={addExtensionToModule}
            onMoveToModule={moveExtensionBetweenModules}
            onMoveToRoot={moveExtensionToRoot}
            onReorderLevel2={reorderExtensionLevel2}
            onReorderModuleMembers={reorderExtensionModuleMembers}
            onDropOnTitlebar={dropExtensionOnTitlebar}
            onDropModuleOnTitlebar={dropExtensionModuleOnTitlebar}
            externalNotice={extensionNotice}
            onDismissExternalNotice={() => setExtensionNotice(null)}
          />
        )}

        {boardOpen && (
          <TaskBoardPanel
            summaries={planSummaries}
            runStatus={boardRunStatus}
            relayTasks={relayTasks}
            sessions={sessions}
            projects={projects}
            archivedProjects={archivedProjects}
            currentId={currentId}
            width={rightShown}
            onClose={() => {
              setBoardOpen(false);
              setBoardNotice(null);
            }}
            onSelectSession={(id) => void openSession(id)}
            onHide={(id) => void hideBoardEntry(id)}
            onHideRelayTask={(id) => void hideRelayTask(id)}
            onHideFinishedAll={() => void hideBoardFinishedAll()}
            onEndPlan={(id) => endPlanEntry(id)}
            notice={boardNotice}
            onDismissNotice={() => setBoardNotice(null)}
          />
        )}
      </div>

      {settingsOpen && (
        <SettingsDialog
          endpoints={endpoints}
          info={info}
          deep={deep}
          themeMode={themeMode}
          fontScale={fontScale}
          shortcuts={shortcuts}
          appearance={appearance}
          webOn={webOn}
          onToggleWeb={setWebOn}
          voice={voice}
          sessionId={currentId}
          onVoiceChanged={() => {
            void refreshVoice();
            emitBridge<OriginPayload>(EV_VOICE_CHANGED, {
              origin: MAIN_LABEL,
            });
          }}
          ocr={ocr}
          onOcrChanged={() => void refreshOcr()}
          onResetAppearance={async () => {
            await api.appearanceReset();
            setAppearance(await api.appearanceGet());
          }}
          initialSection={settingsSection}
          focusWorkspace={settingsFocusWorkspace}
          onThemeMode={setThemeMode}
          onFontScale={setFontScale}
          onShortcutsChanged={setShortcuts}
          onClose={() => setSettingsOpen(false)}
          onDeepChanged={(d) => {
            const wasEnabled = deep?.enabled === true;
            setDeep(d);
            // 小对话浮窗开着的话，让它的权限/深度门禁跟着重读。
            emitBridge<OriginPayload>(EV_DEEP_CHANGED, { origin: MAIN_LABEL });
            // 工作目录换了之后，能扫到的扩展来源和「动作现在能不能做」都变了。
            // 面板开着就当场重读一次，别让提示停在旧状态上。
            if (extensionsOpen && d.enabled) refreshExtensionData();
            if (!d.enabled) {
              // 关掉深度AI 时入口跟着消失（见状态声明处的说明），已经开着的面板
              // 也得收起来——否则界面上会留着一个再也关不回来（没有入口）的面板。
              // 项目区同理，而且当前会话要是挂着项目，还得换到一条未分组会话去。
              // 产出面板不收：它属于基础功能，开关关掉不影响已有产出。
              // 扩展管理器也收掉：扩展整块在门禁下面，关掉开关就没有入口能把它
              // 再打开（工具窗口由后端在门禁关掉时一起关）。
              setExtensionsOpen(false);
              setExtensions(null);
              setTitlebarManagerOpen(false);
              // 内嵌进程只在深度AI 门禁下面；后端 close_all 会清宿主，这里
              // 同步清界面，并把没答完的确认按拒绝收尾。
              setProcesses([]);
              setActiveToolId(null);
              setExtensionConfirms((prev) => {
                for (const req of prev) req.resolve(false);
                return [];
              });
              // 确认策略也在门禁下面：插件不加载，任何一档都不该再「生效」。
              setPolicy(null);
              setPolicyEditor(null);
              // 完全权限以深度AI 为前提：后端已在同一次写库里把它降回默认权限。
              // 框还开着的话也一起收掉，否则用户确认完会得到一个「深度AI 关着」的错误。
              setPermissionConfirm(false);
              void sealProjects();
            } else if (!wasEnabled) {
              // 重新打开：项目树马上回来，不用等下次启动
              void refreshProjects(true);
            }
          }}
          onSaved={(ep) =>
            setEndpoints((prev) => {
              const i = prev.findIndex((e) => e.id === ep.id);
              if (i === -1) return [...prev, ep];
              return prev.map((e) => (e.id === ep.id ? ep : e));
            })
          }
          onDeleted={(id) => setEndpoints((prev) => prev.filter((e) => e.id !== id))}
        />
      )}

      {policyEditor !== null && (
        <PolicyDialog
          sessionId={currentId}
          extensionId={policyEditor}
          onClose={() => setPolicyEditor(null)}
          onApproved={policyApproved}
        />
      )}

      {permissionConfirm && (
        <PermissionDialog
          onCancel={() => setPermissionConfirm(false)}
          onConfirm={async () => {
            const d = await api.setPermissionMode("full");
            setDeep(d);
            emitBridge<OriginPayload>(EV_DEEP_CHANGED, { origin: MAIN_LABEL });
            setPermissionConfirm(false);
          }}
        />
      )}

      {capabilityEditor !== null && (
        <CapabilityDialog
          sessionId={currentId}
          extensionId={capabilityEditor.extensionId}
          onClose={() => setCapabilityEditor(null)}
          onApproved={() => void capabilityApproved()}
        />
      )}

      {helpOpen && (
        <HelpDialog
          deepEnabled={deep?.enabled === true}
          onClose={() => setHelpOpen(false)}
        />
      )}

      {feedbackOpen && (
        <FeedbackDialog
          version={info?.version ?? "未知"}
          tauriVersion={info?.tauriVersion ?? "未知"}
          os={info?.os ?? "未知"}
          arch={info?.arch ?? "未知"}
          onClose={() => setFeedbackOpen(false)}
        />
      )}

      {aboutOpen && (
        <AboutDialog
          version={info?.version ?? "未知"}
          tauriVersion={info?.tauriVersion ?? "未知"}
          os={info?.os ?? "未知"}
          arch={info?.arch ?? "未知"}
          onClose={() => setAboutOpen(false)}
        />
      )}

      {updateOpen && (
        <UpdateDialog
          version={info?.version ?? "未知"}
          onClose={() => setUpdateOpen(false)}
        />
      )}

      {projectDialog && (
        <ProjectDialog
          state={projectDialog}
          onClose={() => setProjectDialog(null)}
          onCreated={projectCreated}
          onPathChanged={projectPathChanged}
        />
      )}

      {skillImportOpen && (
        <SkillImportDialog
          projects={projects}
          onClose={() => setSkillImportOpen(false)}
          onImported={skillImported}
        />
      )}

      {titlebarManagerOpen && (
        <TitlebarManagerDialog
          titlebar={titlebar}
          extensions={extensions}
          sessionId={currentId}
          onClose={() => setTitlebarManagerOpen(false)}
          onChanged={extensionsChanged}
        />
      )}

      {mcpPrompt && (
        <McpApprovalDialog
          title={mcpPrompt.title}
          intro={mcpPrompt.intro}
          preview={mcpPrompt.preview}
          confirmLabel={mcpPrompt.confirmLabel}
          onCancel={() => answerMcpPrompt(false)}
          onConfirm={() => answerMcpPrompt(true)}
        />
      )}

      {projectAgents && (
        <ProjectAgentsDialog
          project={projectAgents}
          onClose={() => setProjectAgents(null)}
          onSaved={(ids) => saveProjectAssociations(projectAgents, ids)}
        />
      )}

      {sessionRename && (
        <SessionRenameDialog
          session={sessionRename}
          onClose={() => setSessionRename(null)}
          onSave={(title) => renameSession(sessionRename.id, title)}
        />
      )}

      {projectRename && (
        <ProjectRenameDialog
          project={projectRename}
          onClose={() => setProjectRename(null)}
          onSave={(name) => renameProject(projectRename.id, name)}
        />
      )}

      {sessionDelete && (
        <SessionDeleteDialog
          session={sessionDelete}
          onCancel={() => setSessionDelete(null)}
          onConfirm={async () => {
            await deleteSession(sessionDelete.id);
            setSessionDelete(null);
          }}
        />
      )}

      {projectConfirm && (
        <ProjectConfirmDialog
          kind={projectConfirm.kind}
          project={projectConfirm.project}
          onCancel={() => setProjectConfirm(null)}
          onConfirm={() =>
            projectConfirm.kind === "archive"
              ? archiveProject(projectConfirm.project)
              : deleteProject(projectConfirm.project)
          }
        />
      )}

      {/* 放最后、z-50：它有可能是在别的层开着的时候弹出来的（用户一边翻设置
          一边让它写东西），被压在下面的话后端的等待就一直没人能答复。 */}
      {confirm && (
        <ConfirmDialog
          kind={confirm.kind}
          summary={confirm.summary}
          preview={confirm.preview}
          existing={confirm.existing}
          canGrant={confirm.canGrant}
          grantLabel={confirm.grantLabel}
          canRemember={confirm.canRemember}
          onAnswer={answerConfirm}
        />
      )}

      {/* 内嵌工具的确认框：队列里的第一条。有聊天确认时先不显示——聊天那条的
          Esc 是「中断这一轮」，两条叠在一起会让用户分不清 Esc 会打断谁。 */}
      {confirm === null && extensionConfirms.length > 0 && (
        <ConfirmDialog
          kind="extension"
          summary={extensionConfirms[0].preview.summary}
          preview={extensionConfirms[0].preview.preview ?? ""}
          existing={extensionConfirms[0].preview.existing}
          canGrant={false}
          grantLabel={null}
          canRemember={false}
          source={extensionConfirms[0].toolName}
          escHint="按 esc 可以拒绝这次操作"
          elevated
          onAnswer={(verdict) => answerExtensionConfirm(verdict === "allow")}
        />
      )}

      {/* 全局悬停提示（原生 title 在 WebView2 上时有时无，见 Tooltip.tsx）。
          z-70：比确认框的 z-50 高，提示永远在最上面，但 pointer-events-none，
          不会挡到下面的按钮。 */}
      <TooltipLayer />
    </div>
  );
}

// ─────────────────────────── 帮助 ───────────────────────────

function HelpDialog({
  deepEnabled,
  onClose,
}: {
  deepEnabled: boolean;
  onClose: () => void;
}) {
  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div className="dialog-card w-[520px] rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">快捷键与命令</span>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="space-y-4 p-4 text-[13px]">
          <div>
            <div className="mb-1.5 text-[11px] uppercase tracking-wider text-muted">输入框</div>
            <Row k="⏎" v="发送" />
            <Row k="⇧⏎" v="换行" />
            <Row k="esc" v="生成中＝中断，否则清空输入" />
            <Row k="↑ ↓" v="斜杠命令菜单里上下选" />
            <Row k="Tab" v="把选中的命令补全进输入框" />
          </div>

          <div>
            <div className="mb-1.5 text-[11px] uppercase tracking-wider text-muted">斜杠命令</div>
            {SLASH_COMMANDS.filter((c) => !c.deepOnly || deepEnabled).map((c) => (
              <Row key={c.name} k={c.name} v={c.hint} />
            ))}
          </div>

          <div className="border-t border-line/60 pt-3 text-[12px] leading-relaxed text-muted">
            输入框旁的「推理等级」默认是 Auto（不干涉模型默认）：带思考的模型一个
            简单问题也可能先想上一两分钟；可以选 Off 关掉，或者按难度选 Low /
            Medium / High。不是所有协议都能表达细分档位，OpenAI 兼容接入点上不显示这个按钮。
            <br />
            消息上双击可以选中复制；鼠标悬停在消息底部能看到这条回复的速度和 token 数。
            记忆面板里双击一条记忆可以直接改。
          </div>
        </div>
      </div>
    </div>
  );
}

function Row({ k, v }: { k: string; v: string }) {
  return (
    <div className="flex gap-3 py-0.5">
      <span className="w-20 shrink-0 text-accent">{k}</span>
      <span className="text-muted">{v}</span>
    </div>
  );
}
