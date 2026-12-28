import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type SetStateAction,
} from "react";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open } from "@tauri-apps/plugin-dialog";
import { ConfirmDialog } from "./ConfirmDialog";
import { ErrorBoundary } from "./ErrorBoundary";
import { FeedbackDialog } from "./FeedbackDialog";
import { McpPromptDialog } from "./McpPromptDialog";
import { MessageView } from "./MessageView";
import { CompactionDivider } from "./CompactionDivider";
import { fmtBytes, fmtClock } from "./MessageFiles";
import { PermissionDialog } from "./PermissionDialog";
import {
  PopMenu,
  PopMenuDivider,
  PopMenuItem,
  PopMenuLabel,
} from "./PopMenu";
import { ProjectDialog, type ProjectDialogState } from "./ProjectDialogs";
import {
  SessionDeleteDialog,
  SessionRenameDialog,
} from "./SessionDialogs";
import { TooltipLayer } from "./Tooltip";
import {
  ArrowUpIcon,
  BookIcon,
  ChevronDown,
  EllipsisBoldIcon,
  Eye,
  FolderOpenIcon,
  MessageIcon,
  MicIcon,
  MinimizeIcon,
  NewProjectIcon,
  NewSessionIcon,
  OpenInMainIcon,
  PinFilledIcon,
  PinIcon,
  PinOffIcon,
  PencilIcon,
  PluginDefaultIcon,
  PlusIcon,
  ShieldAlertIcon,
  ShieldCheckIcon,
  StopIcon,
  ToolDefaultIcon,
  TrashIcon,
  XIcon,
} from "./icons";
import {
  MAX_ATTACHMENTS,
  PERMISSION_LABEL,
  PERMISSION_TIP,
  blobToBase64,
} from "./Composer";
import { api, errText } from "../lib/ipc";
import { applyAppearance } from "../lib/appearance";
import { needsComputer } from "../lib/needsComputer";
import {
  applyEvent,
  makePendingMessage,
  type ConfirmAsk,
  type TurnMarks,
} from "../lib/streamEvents";
import {
  EV_AUTO_APPROVE,
  EV_DEEP_CHANGED,
  EV_FLOAT_SESSION,
  EV_FLOAT_SET_SESSION,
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
} from "../lib/chatBridge";
import {
  fontZoom,
  readFontScale,
  readThemeMode,
  type ThemeMode,
} from "../lib/preferences";
import type {
  AppearanceState,
  AppInfo,
  AttachmentArg,
  AttachmentInfo,
  CompactionBoundary,
  DeepState,
  Endpoint,
  Message,
  OutputItem,
  PendingMessage,
  PermissionMode,
  Project,
  Session,
  StreamEvent,
  StreamItem,
  Verdict,
  VoicePartial,
  VoiceStatus,
  VoiceTranscript,
} from "../types";

const PICK_KEY = "kivai.lastModel";
/** 和主窗口同一把键（`App.tsx` 的 `WEB_KEY`）：联网许可是全局偏好。 */
const WEB_KEY = "kivai.webOn.v2";

/** 主窗口记住的「最近一次选择」；坏了/没有就当没选过。 */
function loadLastPick(): { endpointId: string; model: string } | null {
  try {
    const raw = localStorage.getItem(PICK_KEY);
    if (!raw) return null;
    const v = JSON.parse(raw);
    return v?.endpointId && v?.model ? v : null;
  } catch {
    return null;
  }
}

/**
 * 模型选择和主窗口同一套判据：优先会话自己的选择，没有/接入点已删就回落到
 * 本地记住的「最近一次选择」。
 */
function resolvePick(
  session: Session | null,
  endpoints: Endpoint[],
): { endpointId: string | null; model: string | null } {
  const alive = (id: string | null) =>
    !!id && endpoints.some((e) => e.id === id);
  if (alive(session?.endpointId ?? null) && session?.model) {
    return { endpointId: session!.endpointId!, model: session!.model! };
  }
  const last = loadLastPick();
  if (last && alive(last.endpointId)) return last;
  return { endpointId: null, model: null };
}

/** 界面上的附件 = 后端给的那份 + 一个本地 key（React 列表用，不进请求）。 */
type LocalAttachment = AttachmentInfo & { key: string };

/**
 * 小对话浮窗（用户 2026-12-21 定）。
 *
 * 同一份前端，地址带 `?float=1&session=<id>` 时由 `main.tsx` 路由到这里。
 * 它是主对话界面的简化版：
 * - 没有语音通话、没有左侧最前面的最小化按钮、没有声音按钮；
 * - 保留左侧的图钉（**窗口自己的始终置顶**，和会话操作里的置顶无关），
 *   新建会话紧挨在图钉右边；右侧依次是退出对话浮窗、在主窗口中打开、
 *   会话操作 `···`；
 * - 输入框和主窗口的 Composer 保持一致：添加（文件/项目/MCP 提示词/反馈/
 *   扩展工具与插件）、权限选择、语音输入、附件，**没有**模型选择器、
 *   没有推理等级；工具确认框在浮窗里自己弹（紧凑版 `ConfirmDialog`），
 *   不再把主窗口叫出来（用户 2026-12-21 定）；
 * - 只显示消息 + 发送/停止 + 流式输出：没有计划条。
 *
 * 数据通过 `lib/chatBridge.ts` 的全局事件和主窗口联动：
 * 会话操作（新建/改名/置顶/删除）发回主窗口执行；一轮生成不管在哪边发起，
 * 事件都在两边各画一份；主窗口切会话不会改变浮窗停在哪一条。
 * 权限档位 / 深度AI 开关走 `EV_DEEP_CHANGED` 双向同步；语音录音是全局一份，
 * 用 localStorage 里的归属决定哪边消费识别结果。
 */
export function FloatChat() {
  const [currentId, setCurrentId] = useState<string | null>(null);
  const [session, setSession] = useState<Session | null>(null);
  const [archived, setArchived] = useState(false);
  const [messages, setMessages] = useState<Message[]>([]);
  const [compactions, setCompactions] = useState<CompactionBoundary[]>([]);
  const [pendingBySession, setPendingBySession] = useState<
    Record<string, PendingMessage>
  >({});
  const [endpoints, setEndpoints] = useState<Endpoint[]>([]);
  const [deep, setDeep] = useState<DeepState | null>(null);
  const [projects, setProjects] = useState<Project[]>([]);
  const [outputs, setOutputs] = useState<OutputItem[]>([]);
  const [input, setInput] = useState("");
  const [notice, setNotice] = useState<string | null>(null);
  const [topOn, setTopOn] = useState(false);
  const [creating, setCreating] = useState(false);
  const [menu, setMenu] = useState<{ top: number; right: number } | null>(
    null,
  );
  const [renameOpen, setRenameOpen] = useState(false);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [attachments, setAttachments] = useState<LocalAttachment[]>([]);
  const [attachBusy, setAttachBusy] = useState(false);
  const [attachError, setAttachError] = useState<string | null>(null);
  const [dragging, setDragging] = useState(false);
  const [composeMode, setComposeMode] = useState<null | "tool" | "plugin">(
    null,
  );
  const [addOpen, setAddOpen] = useState(false);
  const [permOpen, setPermOpen] = useState(false);
  const [permissionConfirm, setPermissionConfirm] = useState(false);
  const [projectDialog, setProjectDialog] =
    useState<ProjectDialogState | null>(null);
  const [promptPickerOpen, setPromptPickerOpen] = useState(false);
  const [feedbackOpen, setFeedbackOpen] = useState(false);
  const [appInfo, setAppInfo] = useState<AppInfo | null>(null);
  const [voice, setVoice] = useState<VoiceStatus | null>(null);
  const [recordedMs, setRecordedMs] = useState(0);
  /** 浮窗自己发起的那一轮挂着的工具确认框；主窗口那一轮的不在这边弹。 */
  const [confirmAsk, setConfirmAsk] = useState<{
    sessionId: string;
    ask: ConfirmAsk;
  } | null>(null);
  const [, setPickTick] = useState(0);

  const currentIdRef = useRef<string | null>(null);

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

  const sessionRef = useRef<Session | null>(null);
  const archivedRef = useRef(false);
  const pendingRef = useRef<Record<string, PendingMessage>>({});
  const confirmAskRef = useRef<{
    sessionId: string;
    ask: ConfirmAsk;
  } | null>(null);
  const endpointsRef = useRef<Endpoint[]>([]);
  const deepRef = useRef<DeepState | null>(null);
  const projectsRef = useRef<Project[]>([]);
  const dialogOpenRef = useRef({
    renameOpen,
    deleteOpen,
    permissionConfirm,
    projectDialog: projectDialog !== null,
    promptPickerOpen,
    feedbackOpen,
    addOpen,
    permOpen,
  });
  currentIdRef.current = currentId;
  sessionRef.current = session;
  archivedRef.current = archived;
  pendingRef.current = pendingBySession;
  confirmAskRef.current = confirmAsk;
  endpointsRef.current = endpoints;
  deepRef.current = deep;
  projectsRef.current = projects;
  dialogOpenRef.current = {
    renameOpen,
    deleteOpen,
    permissionConfirm,
    projectDialog: projectDialog !== null,
    promptPickerOpen,
    feedbackOpen,
    addOpen,
    permOpen,
  };

  /** 输入框正文的 ref：语音/事件回调是挂载时一次注册的，不能读旧闭包里的 state。 */
  const inputRef = useRef("");
  const attachmentsRef = useRef<LocalAttachment[]>([]);
  const addRef = useRef<HTMLDivElement>(null);
  const permRef = useRef<HTMLDivElement>(null);
  const promptCaretRef = useRef<{ start: number; end: number } | null>(null);
  const voiceRef = useRef<VoiceStatus | null>(null);
  const voiceRecordingRef = useRef(0);
  const voicePhaseRef = useRef<VoiceStatus["phase"]>("idle");
  const voiceDraftRef = useRef<{ start: number; end: number; text: string } | null>(
    null,
  );
  voiceRef.current = voice;
  const setAttachmentList = useCallback((next: LocalAttachment[]) => {
    attachmentsRef.current = next;
    setAttachments(next);
  }, []);
  const updateInput = useCallback((next: string) => {
    inputRef.current = next;
    setInput(next);
  }, []);

  const sendingRef = useRef<Set<string>>(new Set());
  const abortedRef = useRef<Set<string>>(new Set());
  const seqRef = useRef<Record<string, number>>({});
  const waitersRef = useRef(
    new Map<string, (r: SessionOpResultPayload) => void>(),
  );
  /** 关窗/切会话前的清理可能发生在 mount-once 监听里，始终读最新那个函数。 */
  const settleConfirmRef = useRef<() => Promise<void>>(async () => {});

  // ─────────────────────────── 主题 / 字号 ───────────────────────────
  const [themeMode, setThemeMode] = useState<ThemeMode>(() => readThemeMode());
  const [systemDark, setSystemDark] = useState(
    () => window.matchMedia("(prefers-color-scheme: dark)").matches,
  );
  const theme =
    themeMode === "system" ? (systemDark ? "dark" : "light") : themeMode;

  /**
   * 扩展工具应用的外观（背景图 / 字体 / 各项浓度）。
   *
   * 和主窗口读同一份后端配置、用同一份 `applyAppearance` 落变量（用户
   * 2026-12-22 定：主窗口外观变化时浮窗跟着变）。默认 `null`，什么都没改。
   */
  const [appearance, setAppearance] = useState<AppearanceState | null>(null);

  useEffect(() => {
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => setSystemDark(mq.matches);
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);

  useEffect(() => {
    document.documentElement.classList.toggle("dark", theme === "dark");
    // 和主窗口一样：窗口无边框，拉伸时新露出来的一块先由窗口底色顶上，
    // 钉成当前主题的画布色，不跳黑。
    try {
      void getCurrentWebviewWindow()
        .setBackgroundColor(theme === "dark" ? "#141414" : "#ffffff")
        .catch(() => {});
    } catch {
      /* 浏览器预览 */
    }
  }, [theme]);

  useEffect(() => {
    try {
      void getCurrentWebview().setZoom(fontZoom(readFontScale())).catch(() => {});
    } catch {
      /* 浏览器预览 */
    }
  }, []);

  // 扩展工具应用的外观：启动读一次，之后跟着后端的 `appearance-changed`
  // 重读（后端会同时发给主窗口和浮窗）。读不到就保持默认外观。
  useEffect(() => {
    let alive = true;
    const load = () => {
      void api
        .appearanceGet()
        .then((next) => {
          if (alive) setAppearance(next);
        })
        .catch(() => {});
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

  useEffect(() => {
    applyAppearance(appearance);
  }, [appearance]);

  // ─────────────────────────── 按会话写待生成气泡 ───────────────────────────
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

  /** 按会话写工具确认框。只留本窗口发起那一轮的那个；清别条会话的不会误伤。 */
  function setConfirmFor(sid: string, next: SetStateAction<ConfirmAsk | null>) {
    setConfirmAsk((cur) => {
      const base = cur && cur.sessionId === sid ? cur.ask : null;
      const ask = typeof next === "function" ? next(base) : next;
      if (!ask && cur && cur.sessionId !== sid) return cur;
      const val = ask ? { sessionId: sid, ask } : null;
      confirmAskRef.current = val;
      return val;
    });
  }

  // ─────────────────────────── 读会话 ───────────────────────────
  async function refreshGlobals() {
    try {
      const list = await api.listEndpoints();
      endpointsRef.current = list;
      setEndpoints(list);
      setPickTick((n) => n + 1);
    } catch {
      /* 读不到就保持现有列表 */
    }
  }

  async function openSession(id: string) {
    // 切会话时还挂着本窗口发起的确认框：按拒绝送回并中断那一轮（用户 2026-12-21 定）。
    if (confirmAskRef.current && confirmAskRef.current.sessionId !== id) {
      await settleConfirm();
    }
    try {
      const d = await api.loadSession(id);
      // 告诉主窗口自己停在哪儿：它据此保护这条空白新会话不被主窗口切走时收掉
      // （用户 2026-12-21 定），等浮窗退出时再按原逻辑处理。
      emitBridge<FloatSessionPayload>(EV_FLOAT_SESSION, {
        origin: FLOAT_LABEL,
        sessionId: id,
      });
      currentIdRef.current = id;
      setCurrentId(id);
      sessionRef.current = d.session;
      setSession(d.session);
      archivedRef.current = d.archived;
      setArchived(d.archived);
      setMessages(d.messages);
      setCompactions(d.compactions);
      inputRef.current = "";
      setInput("");
      setAttachments([]);
      attachmentsRef.current = [];
      setComposeMode(null);
      setAttachError(null);
      voiceDraftRef.current = null;
      setNotice(null);
      setMenu(null);
      stuckRef.current = true;
      void refreshGlobals();
    } catch (e) {
      setNotice(errText(e));
    }
  }

  async function reloadCurrent() {
    const sid = currentIdRef.current;
    if (!sid) return;
    try {
      const d = await api.loadSession(sid);
      if (currentIdRef.current !== sid) return;
      sessionRef.current = d.session;
      setSession(d.session);
      archivedRef.current = d.archived;
      setArchived(d.archived);
      setMessages(d.messages);
      setCompactions(d.compactions);
    } catch {
      /* 重读失败保留屏上内容 */
    }
    void refreshGlobals();
  }

  // ─────────────────────────── 会话操作请求（发给主窗口） ───────────────────────────
  function requestOp(
    op: Omit<SessionOpPayload, "origin" | "requestId">,
  ): Promise<SessionOpResultPayload> {
    const requestId =
      typeof crypto !== "undefined" && "randomUUID" in crypto
        ? crypto.randomUUID()
        : `op-${Date.now()}-${Math.random().toString(36).slice(2)}`;
    return new Promise((resolve) => {
      const timer = window.setTimeout(() => {
        if (!waitersRef.current.has(requestId)) return;
        waitersRef.current.delete(requestId);
        resolve({
          requestId,
          ok: false,
          error: "主窗口没有响应，请稍后再试。",
        });
      }, 10000);
      waitersRef.current.set(requestId, (r) => {
        window.clearTimeout(timer);
        resolve(r);
      });
      emitBridge<SessionOpPayload>(EV_SESSION_OP, {
        origin: FLOAT_LABEL,
        requestId,
        ...op,
      });
    });
  }

  async function createNewSession() {
    if (creating) return;
    setCreating(true);
    setNotice(null);
    try {
      // 和主窗口里的「新建会话」同一个入口：不带项目 = 跟随主窗口当前选中的项目；
      // 主窗口若正停在兜底空会话上，它本身就是新会话，直接切过去。
      const r = await requestOp({
        op: "new",
        sessionId: currentIdRef.current,
      });
      if (!r.ok) {
        setNotice(r.error ?? "新建会话失败。");
        return;
      }
      if (r.sessionId) await openSession(r.sessionId);
    } finally {
      setCreating(false);
    }
  }

  async function togglePinned() {
    const s = sessionRef.current;
    if (!s) return;
    const next = !s.pinned;
    setSession((cur) =>
      cur && cur.id === s.id ? { ...cur, pinned: next } : cur,
    );
    const r = await requestOp({ op: "pin", sessionId: s.id, pinned: next });
    if (!r.ok) {
      setSession((cur) =>
        cur && cur.id === s.id ? { ...cur, pinned: !next } : cur,
      );
      setNotice(r.error ?? "置顶失败。");
    }
  }

  // ─────────────────────────── 首次装载 + 桥监听 ───────────────────────────
  useEffect(() => {
    let alive = true;
    void api
      .listEndpoints()
      .then((list) => {
        if (!alive) return;
        endpointsRef.current = list;
        setEndpoints(list);
      })
      .catch(() => {});
    // 「＋ → 反馈」要带版本号/系统信息，和主窗口同一份。
    void api
      .appInfo()
      .then((i) => {
        if (alive) setAppInfo(i);
      })
      .catch(() => {});
    void api
      .getDeepState()
      .then((d) => {
        if (!alive) return;
        deepRef.current = d;
        setDeep(d);
      })
      .catch(() => {});
    void api
      .listProjects()
      .then((list) => {
        if (!alive) return;
        projectsRef.current = list;
        setProjects(list);
      })
      .catch(() => {});
    void api
      .listOutputs()
      .then((list) => {
        if (alive) setOutputs(list);
      })
      .catch(() => {});

    const wanted = new URLSearchParams(window.location.search).get("session");
    void (async () => {
      try {
        if (wanted) {
          await openSession(wanted);
          return;
        }
        const list = await api.listSessions();
        if (!alive) return;
        if (list.length > 0) {
          await openSession(list[0].id);
          return;
        }
        const r = await requestOp({ op: "new", sessionId: null });
        if (!r.ok || !r.sessionId) {
          if (alive) setNotice(r.error ?? "没有可显示的会话。");
          return;
        }
        await openSession(r.sessionId);
      } catch (e) {
        if (alive) setNotice(errText(e));
      }
    })();

    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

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

    // 主窗口又点了「在对话浮窗中打开」：浮窗已经开着，Rust 让这边切会话。
    // Rust 同时会把它恢复为默认置顶（用户 2026-12-21 定），这里重读一次
    // 窗口真实状态回填图钉，免得图标还停在之前手动取消的样子。
    keep(
      onBridge<string>(EV_FLOAT_SET_SESSION, (sid) => {
        if (typeof sid === "string" && sid) void openSession(sid);
        getCurrentWindow()
          .isAlwaysOnTop()
          .then(setTopOn)
          .catch(() => {});
      }),
    );

    // 主窗口改了深浅色模式：浮窗跟着换（用户 2026-12-22 定）。跟随系统时
    // 模式不变，系统切换由上面的 matchMedia 监听自己处理。
    keep(
      onBridge<ThemeChangedPayload>(EV_THEME_CHANGED, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        if (p.mode === "dark" || p.mode === "light" || p.mode === "system") {
          setThemeMode(p.mode);
        }
      }),
    );

    // 主窗口改了这条会话的模型：浮窗只跟随（同一条会话只有一个模型，浮窗
    // 不自己记一份），下一轮发送立刻用新的。
    keep(
      onBridge<SessionModelPayload>(EV_SESSION_MODEL, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        if (currentIdRef.current !== p.sessionId) return;
        setSession((cur) => {
          if (!cur || cur.id !== p.sessionId) return cur;
          const next = { ...cur, endpointId: p.endpointId, model: p.model };
          sessionRef.current = next;
          return next;
        });
      }),
    );

    // 主窗口改了全局深度状态（权限档位 / 深度AI 开关）：重读一次。
    keep(
      onBridge<OriginPayload>(EV_DEEP_CHANGED, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        void api
          .getDeepState()
          .then((d) => {
            deepRef.current = d;
            setDeep(d);
          })
          .catch(() => {});
      }),
    );

    keep(
      onBridge<SessionOpResultPayload>(EV_SESSION_OP_RESULT, (r) => {
        const waiter = waitersRef.current.get(r.requestId);
        if (waiter) {
          waitersRef.current.delete(r.requestId);
          waiter(r);
        }
      }),
    );

    // 主窗口那边会话列表/标题/置顶变了：重读自己这条；自己被删了就跟着主窗口
    // 换到它给的那条。
    keep(
      onBridge<SessionsChangedPayload>(EV_SESSIONS_CHANGED, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        const deleted = p.deletedId ?? null;
        if (deleted && currentIdRef.current === deleted) {
          if (p.switchTo) void openSession(p.switchTo);
          else
            void api
              .listSessions()
              .then((list) => {
                if (list.length > 0) return openSession(list[0].id);
              })
              .catch(() => {});
          return;
        }
        // 正在流式输出时不用库里的半截内容顶掉屏上气泡；那一轮的 turn-end
        // 会自己重读。
        const sid = currentIdRef.current;
        if (!sid || pendingRef.current[sid]) return;
        void reloadCurrent();
      }),
    );

    // 主窗口发起的一轮：把乐观用户消息和待生成气泡画到这边（如果浮窗正停在
    // 那条会话上；否则只在 Map 里记着，切过去才看得到）。
    keep(
      onBridge<TurnStartPayload>(EV_TURN_START, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        const sid = p.sessionId;
        setPendingFor(
          sid,
          makePendingMessage({
            model: p.model,
            modelLabel: p.modelLabel,
            endpointLabel: p.endpointLabel,
          }),
        );
        abortedRef.current.delete(sid);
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
          stuckRef.current = true;
        }
      }),
    );

    // 主窗口那一轮的事件：按同一套 `applyEvent` 进气泡。确认框在主窗口里弹
    // （谁发起谁确认），这边拿到 `toolConfirm` 只把轨迹行标成「等你确认…」
    // （`applyEvent` 自己会做），不弹框、也不叫主窗口。
    keep(
      onBridge<TurnEventPayload>(EV_TURN_EVENT, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        const sid = p.sessionId;
        const marks: TurnMarks = { gotText: false, failure: null };
        applyEvent(
          p.event,
          marks,
          (next) => setPendingFor(sid, next),
          () => {},
          () => {},
          () => {},
          (boundary) => addCompaction(sid, boundary),
        );
      }),
    );

    keep(
      onBridge<TurnEndPayload>(EV_TURN_END, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        const sid = p.sessionId;
        setPendingFor(sid, null);
        setConfirmFor(sid, null);
        if (currentIdRef.current === sid) void reloadCurrent();
      }),
    );

    keep(
      onBridge<TurnAbortPayload>(EV_TURN_ABORT, (p) => {
        if (p.origin === FLOAT_LABEL) return;
        abortedRef.current.add(p.sessionId);
        setPendingFor(p.sessionId, (prev) =>
          prev ? { ...prev, stopping: true } : prev,
        );
        setConfirmFor(p.sessionId, null);
      }),
    );

    return () => {
      alive = false;
      for (const off of offs) off();
      // 浮窗被销毁时若还挂着确认框：按拒绝送回并中断那一轮（用户 2026-12-21 定）。
      void settleConfirmRef.current();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 原生关窗（Alt+F4 等）不一定走「退出对话浮窗」按钮：离开页面前也兜一下。
  useEffect(() => {
    const onLeave = () => {
      void settleConfirmRef.current();
    };
    window.addEventListener("beforeunload", onLeave);
    window.addEventListener("pagehide", onLeave);
    return () => {
      window.removeEventListener("beforeunload", onLeave);
      window.removeEventListener("pagehide", onLeave);
    };
  }, []);

  // ─────────────────────────── 附件 / 创作模式 / 提示词 ───────────────────────────
  /** 加一批已经处理好的附件，顺手卡上限。 */
  function addInfos(infos: AttachmentInfo[]) {
    if (infos.length === 0) return;
    const room = MAX_ATTACHMENTS - attachmentsRef.current.length;
    if (room <= 0) {
      setAttachError(`一条消息最多带 ${MAX_ATTACHMENTS} 个附件。`);
      return;
    }
    if (infos.length > room) {
      setAttachError(`一条消息最多带 ${MAX_ATTACHMENTS} 个附件，超出的没有加。`);
    }
    const added: LocalAttachment[] = infos.slice(0, room).map((info) => ({
      ...info,
      key: crypto.randomUUID(),
    }));
    setAttachmentList([...attachmentsRef.current, ...added]);
  }

  /** 按路径加文件（选择器、拖拽、粘贴里有路径的都走这里）。 */
  async function addPaths(paths: string[]) {
    if (paths.length === 0) return;
    setAttachError(null);
    setAttachBusy(true);
    const infos: AttachmentInfo[] = [];
    for (const path of paths) {
      try {
        infos.push(await api.attachPath(path));
      } catch (e) {
        setAttachError(errText(e));
      }
    }
    addInfos(infos);
    setAttachBusy(false);
  }

  /** 没有路径的剪贴板文件：读成字节送后端，图片/文本由后端判断。 */
  async function addBlobs(files: File[]) {
    if (files.length === 0) return;
    setAttachError(null);
    setAttachBusy(true);
    const infos: AttachmentInfo[] = [];
    for (const file of files) {
      try {
        const base64 = await blobToBase64(file);
        infos.push(await api.attachBytes(file.name || "粘贴的文件", base64));
      } catch (e) {
        setAttachError(errText(e));
      }
    }
    addInfos(infos);
    setAttachBusy(false);
  }

  async function pickFiles() {
    setAddOpen(false);
    try {
      // 不设过滤器：图片/文本/音频由后端判断，不支持的由后端给拒绝原因。
      const picked = await open({ multiple: true, title: "添加文件" });
      if (!picked) return;
      await addPaths(typeof picked === "string" ? [picked] : picked);
    } catch (e) {
      setAttachError(errText(e));
    }
  }

  // 拖文件进窗口：走 Tauri 的窗口拖拽事件（拿真实路径），和主窗口 Composer 同一套。
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | undefined;
    void getCurrentWebview()
      .onDragDropEvent((event) => {
        const payload = event.payload;
        if (payload.type === "enter" || payload.type === "over") {
          setDragging(true);
        } else if (payload.type === "leave") {
          setDragging(false);
        } else if (payload.type === "drop") {
          setDragging(false);
          // 有对话框盖着时这次 drop 不归输入框；归档只读也不能加附件。
          if (document.querySelector(".dialog-backdrop")) return;
          if (archivedRef.current) return;
          void addPaths(payload.paths);
        }
      })
      .then((fn) => {
        if (alive) unlisten = fn;
        else fn();
      })
      .catch(() => {
        // 拿不到拖拽事件不影响别的入口：选择器和粘贴照常
      });
    return () => {
      alive = false;
      unlisten?.();
    };
    // addPaths 只读 ref 和 setter，不需要跟着重建
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  function removeAttachment(index: number) {
    setAttachError(null);
    setAttachmentList(attachmentsRef.current.filter((_, i) => i !== index));
  }

  function onPaste(e: React.ClipboardEvent<HTMLTextAreaElement>) {
    const data = e.clipboardData;
    if (!data) return;
    const files: File[] = [];
    for (const item of Array.from(data.items)) {
      if (item.kind !== "file") continue;
      const f = item.getAsFile();
      if (f) files.push(f);
    }
    if (files.length === 0) return; // 普通文字粘贴交给输入框自己
    e.preventDefault();
    const paths: string[] = [];
    const blobs: File[] = [];
    for (const file of files) {
      const path = (file as File & { path?: string }).path;
      if (path) paths.push(path);
      else blobs.push(file);
    }
    if (paths.length > 0) void addPaths(paths);
    if (blobs.length > 0) void addBlobs(blobs);
  }

  /** 「＋ → 扩展 → 工具/插件」：挂上创作标记，光标回输入框。 */
  function startCompose(kind: "tool" | "plugin") {
    setAddOpen(false);
    setComposeMode(kind);
    taRef.current?.focus();
  }

  /** 「＋ → MCP 提示词」：记下光标位置，再打开选择框。 */
  function openPrompts() {
    const el = taRef.current;
    promptCaretRef.current =
      el && document.activeElement === el
        ? { start: el.selectionStart, end: el.selectionEnd }
        : null;
    setAddOpen(false);
    setPromptPickerOpen(true);
  }

  function insertPrompt(inserted: string) {
    const text = inputRef.current;
    const total = text.length;
    const caret = promptCaretRef.current ?? { start: total, end: total };
    const start = Math.max(0, Math.min(caret.start, total));
    const end = Math.max(start, Math.min(caret.end, total));
    const before = start > 0 && !/\s/.test(text[start - 1]) ? "\n\n" : "";
    const after = end < total && !/\s/.test(text[end]) ? "\n\n" : "";
    const next =
      text.slice(0, start) + before + inserted + after + text.slice(end);
    updateInput(next);
    setAttachError(null);
    setPromptPickerOpen(false);
    const at = start + before.length + inserted.length;
    requestAnimationFrame(() => {
      const ta = taRef.current;
      ta?.focus();
      ta?.setSelectionRange(at, at);
    });
  }

  function closePrompts() {
    setPromptPickerOpen(false);
    requestAnimationFrame(() => {
      const ta = taRef.current;
      if (!ta) return;
      ta.focus();
      const caret = promptCaretRef.current;
      if (caret) ta.setSelectionRange(caret.start, caret.end);
    });
  }

  // ─────────────────────────── 语音输入 ───────────────────────────
  /** 重新读一遍语音状态（判据全在后端，和主窗口同一套）。 */
  const refreshVoice = useCallback(async () => {
    try {
      const status = await api.voiceStatus(currentIdRef.current);
      // 语音录音是全局一份：主窗口发起的那一轮归主窗口显示，这边按空闲画。
      if (getVoiceOwner() !== FLOAT_LABEL && status.phase !== "idle") {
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
      if (status.cloudNotice) setNotice(status.cloudNotice);
    } catch {
      // 后端还没起来 / 命令失败：按不可用画
    }
  }, []);

  /** 点话筒：空闲 → 开始录音；录音中 → 停止并识别；识别中不响应。 */
  const toggleVoice = useCallback(async () => {
    const phase = voiceRef.current?.phase ?? "idle";
    const sid = currentIdRef.current;
    try {
      if (phase === "recording") {
        // 文字通过 `voice:transcript` 事件送回来（这里只等识别跑完）。
        await api.voiceStop(sid);
      } else if (phase === "idle") {
        // 识别文字只进本窗口输入框：先写归属再开始，失败就还原。
        const prevOwner = getVoiceOwner();
        setVoiceOwner(FLOAT_LABEL);
        try {
          const status = await api.voiceStart(sid);
          setVoice(status);
          if (status.cloudNotice) setNotice(status.cloudNotice);
        } catch (e) {
          if (prevOwner !== FLOAT_LABEL) setVoiceOwner(prevOwner);
          throw e;
        }
      }
    } catch (e) {
      setNotice(errText(e));
      void refreshVoice();
    }
  }, [refreshVoice]);

  useEffect(() => {
    void refreshVoice();
  }, [refreshVoice, currentId, deep?.enabled]);

  // 临时结果只在录音过程中出现：记下当前录音号和阶段，过滤迟到的结果。
  useEffect(() => {
    voiceRecordingRef.current = voice?.recordingId ?? 0;
    voicePhaseRef.current = voice?.phase ?? "idle";
  }, [voice?.recordingId, voice?.phase]);

  // 录音中切了会话：这段声音是给旧会话的输入框说的，丢弃。
  const lastVoiceSession = useRef<string | null>(null);
  useEffect(() => {
    if (lastVoiceSession.current === currentId) return;
    lastVoiceSession.current = currentId;
    if (voice?.phase === "recording" && getVoiceOwner() === FLOAT_LABEL) {
      clearVoicePreview();
      void api
        .voiceCancel(currentId)
        .then((s) => setVoice(s))
        .catch(() => {});
    }
    // clearVoicePreview 只读 ref 和 setter，不需要跟着重建
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [currentId, voice?.phase]);

  // 录满上限自动结束并识别（后端采集回调本身也封顶，这条只是让界面不用等）。
  useEffect(() => {
    if (voice?.phase !== "recording") return;
    if (getVoiceOwner() !== FLOAT_LABEL) return;
    const max = voice.maxRecordingMs || 30_000;
    // 按后端已经录了多久算剩余时间：录音中刷新状态会重建这个定时器，
    // 从头计时会让它永远等不到。
    const remaining = Math.max(0, max - (voice.recordingMs ?? 0)) + 200;
    const timer = window.setTimeout(() => void toggleVoice(), remaining);
    return () => window.clearTimeout(timer);
  }, [voice?.phase, voice?.maxRecordingMs, voice?.recordingMs, toggleVoice]);

  // 录音中的秒数只用于界面倒计时；真正的封顶在采集回调里。
  useEffect(() => {
    if (voice?.phase !== "recording") {
      setRecordedMs(0);
      return;
    }
    const start = Date.now() - (voice?.recordingMs ?? 0);
    const timer = window.setInterval(() => {
      setRecordedMs(Date.now() - start);
    }, 200);
    return () => window.clearInterval(timer);
  }, [voice?.phase]);

  /** 和 `insertText` 同一套留白规则：粘着非空白字符就补一个空格。 */
  function padVoice(core: string, start: number, end: number, body: string) {
    const before = start > 0 && !/\s/.test(body[start - 1]) ? " " : "";
    const after = end < body.length && !/\s/.test(body[end]) ? " " : "";
    return before + core + after;
  }

  /**
   * 把临时文字换成新的内容，返回替换后文字的结束位置（没有文字时为 null）。
   * 后端每次给的都是整段重识别，所以是替换不是追加。
   */
  function replaceVoiceDraft(next: string): number | null {
    const text = inputRef.current;
    const core = next.trim();
    const draft = voiceDraftRef.current;

    if (draft && text.slice(draft.start, draft.end) === draft.text) {
      const ta = taRef.current;
      const focused = ta != null && document.activeElement === ta;
      const caret = focused ? ta.selectionStart : null;

      if (!core) {
        voiceDraftRef.current = null;
        updateInput(text.slice(0, draft.start) + text.slice(draft.end));
        return null;
      }

      const addition = padVoice(core, draft.start, draft.end, text);
      const oldEnd = draft.end;
      voiceDraftRef.current = {
        start: draft.start,
        end: draft.start + addition.length,
        text: addition,
      };
      updateInput(
        text.slice(0, draft.start) + addition + text.slice(draft.end),
      );
      // 录音中光标通常在末尾：跟着这段文字的伸缩走，别让它停进文字中间。
      requestAnimationFrame(() => {
        const el = taRef.current;
        if (!el || caret == null || document.activeElement !== el) return;
        const at =
          caret >= oldEnd
            ? caret + (addition.length - draft.text.length)
            : Math.min(caret, draft.start + addition.length);
        el.setSelectionRange(at, at);
      });
      return draft.start + addition.length;
    }

    voiceDraftRef.current = null;
    if (!core) return null;

    const el = taRef.current;
    const focused = el != null && document.activeElement === el;
    const start = focused ? el.selectionStart : text.length;
    const end = focused ? el.selectionEnd : text.length;
    const addition = padVoice(core, start, end, text);
    voiceDraftRef.current = {
      start,
      end: start + addition.length,
      text: addition,
    };
    updateInput(text.slice(0, start) + addition + text.slice(end));
    setAttachError(null);
    requestAnimationFrame(() => {
      const ta = taRef.current;
      if (!ta || document.activeElement !== ta) return;
      const at = start + addition.length;
      ta.setSelectionRange(at, at);
    });
    return start + addition.length;
  }

  /** 最终结果：替换临时文字并结束这一轮；空串 = 没听出字，撤掉临时文字。 */
  function commitVoiceText(finalText: string) {
    const caret = replaceVoiceDraft(finalText);
    voiceDraftRef.current = null;
    requestAnimationFrame(() => {
      const ta = taRef.current;
      if (!ta) return;
      ta.focus();
      if (caret != null) ta.setSelectionRange(caret, caret);
    });
  }

  /** 放弃这一轮的临时文字（切会话/取消），用户自己打的字一点不动。 */
  function clearVoicePreview() {
    const draft = voiceDraftRef.current;
    voiceDraftRef.current = null;
    if (!draft) return;
    const text = inputRef.current;
    if (text.slice(draft.start, draft.end) !== draft.text) return;
    updateInput(text.slice(0, draft.start) + text.slice(draft.end));
  }

  // 全局语音事件：只有本窗口发起的那一轮才消费（归属见 chatBridge 的 voiceOwner）。
  useEffect(() => {
    let alive = true;
    const offs: (() => void)[] = [];
    const keep = (off: () => void) => {
      if (alive) offs.push(off);
      else off();
    };
    void listen<VoiceStatus>("voice:state", (event) => {
      if (!alive) return;
      const status = event.payload;
      // 本窗口发起的那一轮照单全收；别的窗口的录音不在这边显示，但空闲状态
      // （设置里开关语音、提供方/授权变化）要跟着更新按钮的显隐与可用性。
      const own = getVoiceOwner() === FLOAT_LABEL;
      if (!own && status.phase !== "idle") return;
      voicePhaseRef.current = status.phase;
      voiceRecordingRef.current = status.recordingId;
      setVoice(status);
      if (own && status.cloudNotice) setNotice(status.cloudNotice);
    }).then(keep);
    // 录音中的临时文字：整段覆盖上一次的临时文字（后端每次都是整段重识别）。
    void listen<VoicePartial>("voice:partial", (event) => {
      if (!alive) return;
      if (getVoiceOwner() !== FLOAT_LABEL) return;
      const part = event.payload;
      if (part.recordingId !== voiceRecordingRef.current) return;
      if (voicePhaseRef.current !== "recording") return;
      const text = part.text?.trim();
      if (text) replaceVoiceDraft(text);
    }).then(keep);
    void listen<VoiceTranscript>("voice:transcript", (event) => {
      if (!alive) return;
      if (getVoiceOwner() !== FLOAT_LABEL) return;
      const text = event.payload.text?.trim();
      // 最终结果替换临时文字；空串 = 没听清，撤掉临时文字。都不自动发送。
      if (text) commitVoiceText(text);
      else {
        clearVoicePreview();
        setNotice("没识别出文字，可能是声音太小或没说话。");
      }
    }).then(keep);
    // 主窗口改了语音设置（提供方 / 协议 / 语音模型等）：重读一次。
    void onBridge<OriginPayload>(EV_VOICE_CHANGED, (p) => {
      if (p.origin === FLOAT_LABEL) return;
      void refreshVoice();
    }).then(keep);
    // 扩展能力授权和插件开关变了，语音可用性可能跟着变。
    const refresh = () => void refreshVoice();
    void listen("extension-capability-changed", refresh).then(keep);
    void listen("extension-policy-changed", refresh).then(keep);
    return () => {
      alive = false;
      offs.forEach((off) => off());
    };
    // replaceVoiceDraft / commitVoiceText / clearVoicePreview 只读 ref 和 setter
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ─────────────────────────── 权限 / 项目 ───────────────────────────
  const permissionMode: PermissionMode = deep?.permissionMode ?? "default";
  const deepEnabled = deep?.enabled === true;

  function choosePermission(m: PermissionMode) {
    // 完全权限不直接改：先摆风险提示，用户亲手勾选确认之后才落库。
    if (m === "full") {
      setPermissionConfirm(true);
      return;
    }
    void api
      .setPermissionMode(m)
      .then((d) => {
        deepRef.current = d;
        setDeep(d);
        emitBridge<OriginPayload>(EV_DEEP_CHANGED, { origin: FLOAT_LABEL });
      })
      .catch((e) => {
        setNotice(errText(e));
        // 失败时界面不能假装改了：重新读一次后端真实状态，把选择器拨回去。
        void api
          .getDeepState()
          .then((d) => {
            deepRef.current = d;
            setDeep(d);
          })
          .catch(() => {});
      });
  }

  async function attachSessionToProject(p: Project, sessionId: string) {
    try {
      await api.attachSessionToProject(sessionId, p.id);
      setSession((cur) => {
        if (!cur || cur.id !== sessionId) return cur;
        const next = { ...cur, projectId: p.id };
        sessionRef.current = next;
        return next;
      });
      void api
        .listProjects()
        .then((list) => {
          projectsRef.current = list;
          setProjects(list);
        })
        .catch(() => {});
      emitBridge<OriginPayload>(EV_PROJECTS_CHANGED, { origin: FLOAT_LABEL });
      setNotice(`当前会话已经挂到「${p.name}」下。`);
    } catch (e) {
      setNotice(errText(e));
    }
  }

  function projectCreated(p: Project) {
    const attachId =
      projectDialog?.mode === "create"
        ? (projectDialog.attachSessionId ?? null)
        : null;
    setProjects((prev) => {
      const next = [...prev, p];
      projectsRef.current = next;
      return next;
    });
    setProjectDialog(null);
    emitBridge<OriginPayload>(EV_PROJECTS_CHANGED, { origin: FLOAT_LABEL });
    // 「＋ → 项目」建完之后当前会话挂过去，而不是另开一条。
    if (attachId) void attachSessionToProject(p, attachId);
  }

  function projectPathChanged(p: Project, path: string) {
    setProjects((prev) => {
      const next = prev.map((x) =>
        x.id === p.id ? { ...x, path, pathOk: true } : x,
      );
      projectsRef.current = next;
      return next;
    });
    setProjectDialog(null);
    emitBridge<OriginPayload>(EV_PROJECTS_CHANGED, { origin: FLOAT_LABEL });
    setNotice(`「${p.name}」的目录改成了 ${path}。`);
  }

  // 「＋」/ 权限浮层互斥，点各自外面关掉。
  useEffect(() => {
    if (!addOpen && !permOpen) return;
    function onDown(e: MouseEvent) {
      const target = e.target as Node;
      if (addOpen && !addRef.current?.contains(target)) setAddOpen(false);
      if (permOpen && !permRef.current?.contains(target)) setPermOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [addOpen, permOpen]);

  // ─────────────────────────── 发送 / 停止 ───────────────────────────
  async function send() {
    const sid = currentIdRef.current;
    if (!sid) return;
    const t = input.trim();
    if (!t && attachments.length === 0) return;
    // 创作模式下正文就是需求：只有附件、没有正文时发出去，模型拿不到要做什么。
    if (composeMode && !t) return;
    if (sendingRef.current.has(sid)) return;
    if (archivedRef.current) {
      setNotice("这个项目已归档，是只读记录。要接着聊，先在主窗口里恢复这个项目。");
      return;
    }
    const s = sessionRef.current;
    const epList = endpointsRef.current;
    const pickNow = resolvePick(s, epList);
    if (!pickNow.endpointId || !pickNow.model) {
      setNotice(
        epList.length === 0
          ? "还没有模型服务商，请先在主窗口「设置 → 模型」里添加一个。"
          : "这条会话还没选模型，请先在主窗口里选一个。",
      );
      return;
    }
    // 只打 `/et` / `/ep` 时不发空命令，而是进和「＋ → 扩展」一样的创作模式。
    if (!composeMode && deepRef.current?.enabled === true) {
      const lower = t.toLowerCase();
      if (lower === "/et" || lower === "/ep") {
        updateInput("");
        startCompose(lower === "/et" ? "tool" : "plugin");
        return;
      }
    }
    const endpointId = pickNow.endpointId;
    const model = pickNow.model;
    const ep = epList.find((e) => e.id === endpointId) ?? null;
    const epLabel = ep?.label ?? null;
    const mLabel =
      ep?.models.find((m) => m.id === model)?.name.trim() || model;
    const attached = attachments.map(
      (a): AttachmentArg => ({
        kind: a.kind,
        name: a.name,
        size: a.size,
        // 图片带完整 base64，文本带原文，音频带暂存引用；别的字段不传
        data: a.kind === "image" ? a.data : undefined,
        text: a.kind === "text" ? a.text : undefined,
        handle: a.kind === "audio" ? a.handle : undefined,
        // truncated 后端要看（入库时是否已截断）；其余只给发出去那一刻的乐观显示。
        mime: a.mime,
        thumb: a.thumb,
        width: a.width,
        height: a.height,
        durationMs: a.durationMs,
        truncated: a.truncated,
      }),
    );
    // 标记翻译成同一条斜杠命令：后端只认 `/et` / `/ep`，不认这个 UI 状态。
    const content = composeMode
      ? `${composeMode === "tool" ? "/et" : "/ep"} ${t}`
      : t;
    const now = Date.now();

    sendingRef.current.add(sid);
    abortedRef.current.delete(sid);
    setNotice(null);
    updateInput("");
    setComposeMode(null);
    setAttachmentList([]);
    setAttachError(null);
    voiceDraftRef.current = null;
    setMenu(null);
    stuckRef.current = true;

    const userRow: Message = {
      id: `tmp-${now}`,
      sessionId: sid,
      role: "user",
      content,
      thinking: null,
      stats: null,
      tools: null,
      images: attached.flatMap((a, i) =>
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
      files: attached.flatMap((a, i) =>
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
      audios: attached.flatMap((a, i) =>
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
    setPendingFor(
      sid,
      makePendingMessage({
        model,
        modelLabel: mLabel,
        endpointLabel: epLabel,
      }),
    );
    emitBridge<TurnStartPayload>(EV_TURN_START, {
      origin: FLOAT_LABEL,
      sessionId: sid,
      text: content,
      model,
      modelLabel: mLabel,
      endpointLabel: epLabel,
      createdAt: now,
    });

    const marks: TurnMarks = { gotText: false, failure: null };
    // 和主窗口同一条走法判据：深度AI 开着、或（没归档且）本机工具可用就走 deep。
    const d = deepRef.current;
    const proj = projectsRef.current.find((p) => p.id === s?.projectId);
    const localToolsReady =
      !archivedRef.current &&
      (s?.projectId
        ? d?.enabled === true && proj?.pathOk === true
        : d?.workspaceOk === true);
    const useDeep = d?.enabled === true || localToolsReady;
    const webOn = localStorage.getItem(WEB_KEY) === "on";

    const seq = (seqRef.current[sid] ?? 0) + 1;
    seqRef.current[sid] = seq;
    const stillLatest = () => seqRef.current[sid] === seq;

    try {
      const onEvent = (e: StreamEvent) => {
        if (abortedRef.current.has(sid)) return;
        applyEvent(
          e,
          marks,
          (next) => setPendingFor(sid, next),
          () => {},
          (next) => setConfirmFor(sid, next),
          () => {},
          (boundary) => addCompaction(sid, boundary),
        );
        // 同步给主窗口（那边只跟着画轨迹行，确认框在本窗口里弹）。已经按了停止就不再广播。
        if (!abortedRef.current.has(sid)) {
          emitBridge<TurnEventPayload>(EV_TURN_EVENT, {
            origin: FLOAT_LABEL,
            sessionId: sid,
            event: e,
          });
        }
      };
      const args = {
        sessionId: sid,
        endpointId,
        model,
        content,
        needsComputer: needsComputer(content),
        webEnabled: webOn,
        attachments: attached,
        onEvent,
      };
      await (useDeep ? api.sendMessageDeep(args) : api.sendMessage(args));
    } catch (e) {
      if (!abortedRef.current.has(sid)) {
        marks.failure = errText(e);
        setPendingFor(sid, (p) =>
          p
            ? { ...p, streaming: false, error: marks.failure!, status: null }
            : p,
        );
        try {
          await api.recordTurnFailure(sid, endpointId, model, marks.failure);
        } catch {
          // 落库也失败极少见：先保住 marks.failure，别再打断收尾。
        }
      }
    } finally {
      // 这一轮结束了，挂着的确认框不该留着（和主窗口同一条理由：框还能点，
      // 但后端那一轮的确认器已经没了）。
      setConfirmFor(sid, null);
      emitBridge<TurnEndPayload>(EV_TURN_END, {
        origin: FLOAT_LABEL,
        sessionId: sid,
      });
      sendingRef.current.delete(sid);
      let reloaded = false;
      try {
        const detail = await api.loadSession(sid);
        if (stillLatest()) {
          if (currentIdRef.current === sid) {
            sessionRef.current = detail.session;
            setSession(detail.session);
            archivedRef.current = detail.archived;
            setArchived(detail.archived);
            setMessages(detail.messages);
            setCompactions(detail.compactions);
          }
          reloaded = true;
        }
      } catch {
        // 重载失败就保留屏上的内容。
      }
      if (stillLatest()) {
        if (
          marks.failure ||
          abortedRef.current.has(sid) ||
          !marks.gotText ||
          reloaded
        ) {
          setPendingFor(sid, null);
        } else {
          setPendingFor(sid, (p) =>
            p ? { ...p, stopping: false, streaming: false } : p,
          );
        }
      }
      if (useDeep) {
        void api
          .getDeepState()
          .then((next) => {
            deepRef.current = next;
            setDeep(next);
          })
          .catch(() => {});
      }
      void api
        .listOutputs()
        .then((list) => setOutputs(list))
        .catch(() => {});
      void refreshGlobals();
    }
  }

  /** 停掉某条会话正在跑的这一轮（和主窗口同一条走法）。 */
  function abortSession(sid: string) {
    abortedRef.current.add(sid);
    setPendingFor(sid, (p) => (p ? { ...p, stopping: true } : p));
    emitBridge<TurnAbortPayload>(EV_TURN_ABORT, {
      origin: FLOAT_LABEL,
      sessionId: sid,
    });
    void api.abortGeneration(sid).catch((e) => {
      setPendingFor(sid, (p) => (p ? { ...p, stopping: false } : p));
      setNotice(errText(e));
    });
  }

  function abort() {
    const sid = currentIdRef.current;
    if (!sid) return;
    if (!pendingRef.current[sid]) return;
    abortSession(sid);
  }

  /**
   * 用户点了浮窗里的确认框（用户 2026-12-21 定：浮窗那一轮在浮窗里确认）。
   * 和主窗口 `answerConfirm` 同一套次序：先关框再发命令；「本轮全部允许」要把
   * 徽标同步给主窗口，送不回去则撤回徽标并提示。
   */
  function answerConfirm(v: Verdict) {
    const c = confirmAskRef.current;
    if (!c) return;
    confirmAskRef.current = null;
    setConfirmAsk(null);
    if (v === "allowAllRound") {
      emitBridge<AutoApprovePayload>(EV_AUTO_APPROVE, {
        origin: FLOAT_LABEL,
        sessionId: c.sessionId,
        on: true,
      });
    }
    void api.confirmTool(c.ask.id, v).catch((e) => {
      if (v === "allowAllRound") {
        emitBridge<AutoApprovePayload>(EV_AUTO_APPROVE, {
          origin: FLOAT_LABEL,
          sessionId: c.sessionId,
          on: false,
        });
      }
      setNotice(`确认没能送回去：${errText(e)}`);
    });
  }

  /**
   * 浮窗要关掉/切走了但还挂着确认框：按「拒绝」送回并中断这一轮，不让后端干等
   * （用户 2026-12-21 定）。返回 promise 的地方会等它把 IPC 发完再关窗。
   */
  async function settleConfirm() {
    const c = confirmAskRef.current;
    if (!c) return;
    confirmAskRef.current = null;
    setConfirmAsk(null);
    const sid = c.sessionId;
    abortedRef.current.add(sid);
    setPendingFor(sid, (p) => (p ? { ...p, stopping: true } : p));
    emitBridge<TurnAbortPayload>(EV_TURN_ABORT, {
      origin: FLOAT_LABEL,
      sessionId: sid,
    });
    await Promise.allSettled([
      api.confirmTool(c.ask.id, "deny"),
      api.abortGeneration(sid),
    ]);
  }
  settleConfirmRef.current = settleConfirm;

  // ─────────────────────────── 窗口置顶（图钉） ───────────────────────────
  // 后端建窗时默认置顶（`chat_float.rs` 的 `.always_on_top(true)`）：挂载后
  // 按窗口真实状态回填图钉，免得默认置顶了、图标还显示成未置顶。
  useEffect(() => {
    let alive = true;
    getCurrentWindow()
      .isAlwaysOnTop()
      .then((v) => {
        if (alive) setTopOn(v);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  async function toggleTop() {
    const next = !topOn;
    try {
      await getCurrentWindow().setAlwaysOnTop(next);
      setTopOn(next);
    } catch (e) {
      setNotice(errText(e));
    }
  }

  // ─────────────────────────── 菜单 / Esc / 自动吸底 ───────────────────────────
  useEffect(() => {
    if (!menu) return;
    function onDown(e: MouseEvent) {
      if ((e.target as HTMLElement).closest("[data-float-menu]")) return;
      setMenu(null);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [menu]);

  useEffect(() => {
    if (!menu) return;
    const close = () => setMenu(null);
    window.addEventListener("resize", close);
    document.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("resize", close);
      document.removeEventListener("scroll", close, true);
    };
  }, [menu]);

  const pending =
    currentId !== null ? (pendingBySession[currentId] ?? null) : null;
  const busy = pending !== null;

  const voicePhase = voice?.phase ?? "idle";
  /** 主开关：关着时话筒整个不渲染，不是置灰（和主窗口同一条）。 */
  const voiceOn = voice?.enabled === true;
  const voiceReady = voice?.available === true;
  const voiceActive = voice?.providers.find((p) => p.active) ?? null;
  const voiceTip =
    voicePhase === "recording"
      ? voiceActive?.kind === "cloud"
        ? "点击结束，随后上传识别"
        : "点击结束并识别"
      : voicePhase === "transcribing"
        ? "正在识别…"
        : !voiceReady
          ? (voice?.reason || "语音输入暂不可用")
          : voiceActive?.kind === "cloud"
            ? voiceActive.endpointKind === "local"
              ? "语音输入（发往本机服务识别）"
              : "语音输入（停止后上传识别）"
            : "语音输入（在本地识别）";

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Escape") return;
      // 正在用输入法打字：这个 Esc 是「取消候选词」，不是关窗口/中断生成。
      if (e.isComposing) return;
      // 确认框排最前面，语义和主窗口一致：Esc 不是「关框」，是「中断这一轮」。
      if (confirmAskRef.current) {
        const sid = confirmAskRef.current.sessionId;
        confirmAskRef.current = null;
        setConfirmAsk(null);
        abortSession(sid);
        return;
      }
      const d = dialogOpenRef.current;
      if (d.renameOpen) {
        setRenameOpen(false);
        return;
      }
      if (d.deleteOpen) {
        setDeleteOpen(false);
        return;
      }
      if (d.permissionConfirm) {
        setPermissionConfirm(false);
        return;
      }
      if (d.projectDialog) {
        setProjectDialog(null);
        return;
      }
      if (d.feedbackOpen) {
        setFeedbackOpen(false);
        return;
      }
      if (d.promptPickerOpen) {
        closePrompts();
        return;
      }
      if (d.addOpen) {
        setAddOpen(false);
        return;
      }
      if (d.permOpen) {
        setPermOpen(false);
        return;
      }
      if (menu) {
        setMenu(null);
        return;
      }
      if (pendingRef.current[currentIdRef.current ?? ""]) abort();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [menu]);

  const boxRef = useRef<HTMLDivElement>(null);
  const stuckRef = useRef(true);
  const taRef = useRef<HTMLTextAreaElement>(null);
  function onScroll() {
    const el = boxRef.current;
    if (!el) return;
    stuckRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
  }

  // 输入框自增高，和主窗口的 Composer 同一套做法（最多约 240px）。
  useLayoutEffect(() => {
    const el = taRef.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(el.scrollHeight, 240)}px`;
  }, [input]);

  const items: StreamItem[] = pending ? [...messages, pending] : messages;
  const loadedMessageIds = new Set(items.map((m) => m.id));
  const orphanCompactions = compactions.filter(
    (c) => !loadedMessageIds.has(c.anchorMessageId),
  );
  const compactionsByAnchor = new Map<string, CompactionBoundary[]>();
  for (const c of compactions) {
    const list = compactionsByAnchor.get(c.anchorMessageId);
    if (list) list.push(c);
    else compactionsByAnchor.set(c.anchorMessageId, [c]);
  }
  const outputsByMessage = useMemo(() => {
    const map = new Map<string, OutputItem[]>();
    for (const o of outputs) {
      if (!o.messageId) continue;
      const list = map.get(o.messageId);
      if (list) list.push(o);
      else map.set(o.messageId, [o]);
    }
    return map;
  }, [outputs]);

  // 每次渲染都看一眼要不要贴底（只在用户本来就贴着底时生效，往上翻历史时
  // 不被新吐出来的字拽回去）。
  useEffect(() => {
    const el = boxRef.current;
    if (el && stuckRef.current) el.scrollTop = el.scrollHeight;
  });

  // 浮窗里的「空白新会话」近似判据（主窗口才知道 blankRef 账本）：会话操作
  // 菜单对空白新会话不给入口，和侧栏同一条规矩。
  const blankLike =
    !!session &&
    session.title === "新会话" &&
    messages.length === 0 &&
    !session.pinned;
  const canOperate = !!session && !archived && !blankLike;

  return (
    <div
      className="app-shell kivai-float flex h-screen flex-col overflow-hidden bg-canvas text-ink"
      data-surface="none"
    >
      {/* 和主窗口同一层背景图画布：没应用外观时 `display:none`，不占位也不拦点击。 */}
      <div id="kivai-backdrop" aria-hidden />
      <header
        data-tauri-drag-region
        className="flex h-10 shrink-0 cursor-move items-center gap-0.5 bg-canvas px-2 select-none"
        data-surface="canvas"
      >
        {/* 左侧图钉：浮窗自己的「窗口始终置顶」（用户 2026-12-21 定），
            和会话操作里的置顶无关。 */}
        <button
          type="button"
          onClick={() => void toggleTop()}
          className={`flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md hover:bg-selected ${
            topOn ? "text-accent" : "text-ink"
          }`}
          data-tip={topOn ? "取消窗口置顶" : "窗口置顶"}
          aria-label={topOn ? "取消窗口置顶" : "窗口置顶"}
          aria-pressed={topOn}
        >
          {topOn ? (
            <PinFilledIcon className="h-4 w-4" />
          ) : (
            <PinIcon className="h-4 w-4" />
          )}
        </button>
        {/* 新建会话紧挨图钉（用户 2026-12-21 定）：和主窗口的新建会话同一入口。 */}
        <button
          type="button"
          onClick={() => void createNewSession()}
          disabled={creating}
          className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected disabled:cursor-default disabled:opacity-50"
          data-tip="新建会话"
          aria-label="新建会话"
        >
          <NewSessionIcon className="h-4 w-4" />
        </button>

        <div
          data-tauri-drag-region
          className="h-full min-w-0 flex-1 cursor-move"
        />

        {/* 右组：退出对话浮窗、在主窗口中打开、会话操作。 */}
        <button
          type="button"
          onClick={() => {
            void (async () => {
              // 还挂着确认框的话先按拒绝送回并中断这一轮，再关窗（用户 2026-12-21 定）。
              await settleConfirm();
              await api.closeChatFloat().catch((e) => setNotice(errText(e)));
            })();
          }}
          className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected"
          data-tip="退出对话浮窗"
          aria-label="退出对话浮窗"
        >
          <MinimizeIcon className="h-4 w-4" />
        </button>
        <button
          type="button"
          onClick={() => {
            void (async () => {
              await settleConfirm();
              await api
                .closeFloatToMain(currentId)
                .catch((e) => setNotice(errText(e)));
            })();
          }}
          disabled={!currentId}
          className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected disabled:cursor-default disabled:opacity-50"
          data-tip="在主窗口中打开"
          aria-label="在主窗口中打开"
        >
          <OpenInMainIcon className="h-4 w-4" />
        </button>
        {canOperate && session && (
          <div data-float-menu="1" className="relative shrink-0">
            <button
              type="button"
              onClick={(e) => {
                if (menu) {
                  setMenu(null);
                  return;
                }
                const r = e.currentTarget.getBoundingClientRect();
                setMenu({
                  top: r.bottom + 4,
                  right: window.innerWidth - r.right,
                });
              }}
              className="flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md text-ink hover:bg-selected"
              data-tip="会话操作"
              aria-label="会话操作"
              aria-haspopup="menu"
              aria-expanded={menu !== null}
            >
              <EllipsisBoldIcon className="h-4 w-4" />
            </button>
            {menu && (
              <PopMenu
                label="会话操作"
                onClose={() => setMenu(null)}
                className="fixed z-50 w-44"
                style={{ top: menu.top, right: menu.right }}
              >
                <PopMenuItem
                  icon={
                    session.pinned ? (
                      <PinOffIcon className="h-3.5 w-3.5" />
                    ) : (
                      <PinIcon className="h-3.5 w-3.5" />
                    )
                  }
                  onClick={() => {
                    setMenu(null);
                    void togglePinned();
                  }}
                >
                  {session.pinned ? "取消置顶" : "置顶"}
                </PopMenuItem>
                <PopMenuItem
                  icon={<PencilIcon />}
                  onClick={() => {
                    setMenu(null);
                    setRenameOpen(true);
                  }}
                >
                  重命名
                </PopMenuItem>
                <PopMenuItem
                  danger
                  icon={<TrashIcon />}
                  onClick={() => {
                    setMenu(null);
                    setDeleteOpen(true);
                  }}
                >
                  删除
                </PopMenuItem>
              </PopMenu>
            )}
          </div>
        )}
      </header>

      {archived && (
        <div className="flex shrink-0 items-center gap-2 px-3 py-1.5 text-[11px] text-muted">
          <span className="rounded border border-line px-1.5 py-px">
            已归档 · 只读
          </span>
          <span className="min-w-0 truncate">能看历史，不能发消息。</span>
        </div>
      )}

      <div
        ref={boxRef}
        onScroll={onScroll}
        className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden"
        data-surface="canvas"
      >
        {!currentId ? (
          <div className="flex h-full items-center justify-center px-6 text-center text-[12px] text-muted">
            正在载入会话…
          </div>
        ) : items.length === 0 ? (
          <div className="flex h-full items-center justify-center px-6 text-center text-[12px] text-muted">
            {archived
              ? "这条会话没有消息。"
              : "有什么想问的，直接在下面输入。"}
          </div>
        ) : (
          <div className="mx-auto w-full pt-2 pb-2">
            {orphanCompactions.length > 0 && (
              <div className="px-3">
                {orphanCompactions.map((c) => (
                  <CompactionDivider key={c.id} boundary={c} />
                ))}
              </div>
            )}
            {items.map((m) => (
              <Fragment key={m.id}>
                <div data-mid={m.id} data-role={m.role}>
                  {/* 一条消息的数据坏了只坏这一条。 */}
                  <ErrorBoundary scope="message">
                    <MessageView
                      item={m}
                      outputs={outputsByMessage.get(m.id)}
                    />
                  </ErrorBoundary>
                </div>
                {compactionsByAnchor.get(m.id)?.map((c) => (
                  <CompactionDivider key={c.id} boundary={c} />
                ))}
              </Fragment>
            ))}
          </div>
        )}
      </div>

      {/* 输入框照主窗口的 Composer 来（用户 2026-12-21 定）：同一张浮起的圆角
          卡片、不贴边、不画分隔线；添加 / 权限 / 语音和主窗口一致，
          只去掉模型选择器和推理等级。
          整条底栏按和消息区一样的画布层铺底（用户 2026-12-22 定）：有背景图
          外观时输入框外面那一圈和消息区同底，不直接透出原图；输入框自己仍是
          下面的玻璃卡片。 */}
      <div className="relative shrink-0 px-4 pb-2.5" data-surface="canvas">
        {notice && (
          <div className="mb-1.5 rounded border border-danger/40 bg-danger/5 px-2.5 py-1 text-[11px] leading-relaxed text-danger">
            {notice}
          </div>
        )}
        <div
          className="relative mx-auto w-full rounded-2xl border border-line bg-canvas shadow-lg shadow-black/5"
          data-surface="glass"
        >
          {/* 创作标记和已加好的附件。放在输入行上面：它们属于这条还没发出去的
              消息，和输入的文字是一个整体。 */}
          {(composeMode || attachments.length > 0 || attachBusy || attachError) && (
            <div className="flex flex-wrap items-center gap-1.5 px-3.5 pt-2 text-[11px]">
              {composeMode && (
                <span className="flex items-center gap-1.5 rounded-lg border border-accent/40 bg-accent-soft/60 py-1 pl-1.5 pr-1.5 text-accent">
                  {composeMode === "tool" ? (
                    <ToolDefaultIcon className="h-3.5 w-3.5" />
                  ) : (
                    <PluginDefaultIcon className="h-3.5 w-3.5" />
                  )}
                  <span className="max-w-40 truncate">
                    {composeMode === "tool" ? "@新建工具" : "@新建插件"}
                  </span>
                  <button
                    type="button"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => setComposeMode(null)}
                    aria-label={
                      composeMode === "tool" ? "取消新建工具" : "取消新建插件"
                    }
                    data-tip="取消"
                    className="flex size-4 cursor-pointer items-center justify-center rounded text-accent/70 hover:bg-line/60 hover:text-danger"
                  >
                    <XIcon className="h-2.5 w-2.5" />
                  </button>
                </span>
              )}
              {attachments.map((a, i) => (
                <span
                  key={a.key}
                  className="flex items-center gap-1.5 rounded-lg border border-line bg-panel py-1 pl-1 pr-1.5"
                  data-tip={
                    a.kind === "audio"
                      ? `${a.name}（WAV 音频，${fmtClock(a.durationMs ?? 0)}）`
                      : a.kind === "text" && a.truncated
                        ? `${a.name}（太长，只带了前 20 万字）`
                        : a.name
                  }
                >
                  {a.kind === "image" && a.thumb ? (
                    <img
                      src={a.thumb}
                      alt=""
                      className="size-7 rounded object-cover"
                    />
                  ) : (
                    <span className="flex size-7 items-center justify-center rounded bg-accent-soft text-[9px] font-semibold text-accent">
                      {a.kind === "audio" ? "音" : "TXT"}
                    </span>
                  )}
                  <span className="max-w-40 truncate">{a.name}</span>
                  <span className="text-muted">
                    {a.kind === "audio"
                      ? fmtClock(a.durationMs ?? 0)
                      : fmtBytes(a.size)}
                    {a.truncated ? " · 已截断" : ""}
                  </span>
                  <button
                    type="button"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => removeAttachment(i)}
                    aria-label={`移除 ${a.name}`}
                    data-tip="移除"
                    className="flex size-4 cursor-pointer items-center justify-center rounded text-muted hover:bg-line/60 hover:text-danger"
                  >
                    <XIcon className="h-2.5 w-2.5" />
                  </button>
                </span>
              ))}
              {attachBusy && <span className="text-muted">正在读取…</span>}
              {attachError && (
                <span
                  className="max-w-full truncate text-danger"
                  data-tip={attachError}
                >
                  {attachError}
                </span>
              )}
            </div>
          )}
          <div
            className="flex items-start gap-2.5 px-3.5 pb-1 pt-3"
            onMouseDown={(e) => {
              if ((e.target as HTMLElement).closest("button, textarea")) return;
              e.preventDefault();
              taRef.current?.focus();
            }}
          >
            <textarea
              ref={taRef}
              value={input}
              onChange={(e) => {
                inputRef.current = e.target.value;
                setInput(e.target.value);
              }}
              onKeyDown={(e) => {
                if (
                  e.key === "Enter" &&
                  !e.shiftKey &&
                  !e.nativeEvent.isComposing
                ) {
                  e.preventDefault();
                  void send();
                }
              }}
              // Ctrl+V 粘贴图片/文件：有文件就当附件，纯文字照常交给输入框。
              onPaste={onPaste}
              disabled={archived}
              rows={1}
              placeholder={
                archived
                  ? "已归档 · 只读"
                  : busy
                    ? "正在生成…（按 Esc 停止）"
                    : composeMode === "tool"
                      ? "请添加你的工具描述…"
                      : composeMode === "plugin"
                        ? "请添加你的插件描述…"
                        : "输入消息，Enter 发送，Shift+Enter 换行"
              }
              className="max-h-[240px] min-h-[3rem] w-full min-w-0 flex-1 resize-none bg-transparent leading-relaxed outline-none placeholder:text-muted disabled:cursor-not-allowed"
            />
          </div>
          {/* 底部工具栏：左组「添加 / 权限」，右组「语音 / 发送」，和主窗口一致。 */}
          <div className="flex flex-wrap items-center gap-x-3.5 gap-y-1 px-3.5 pb-2 pt-1 text-[11px] text-muted">
            {!archived && (
              <div className="flex items-center gap-2">
                {/* 「＋」：添加 group = 文件 / 项目 / MCP 提示词 / 反馈；
                    扩展 group = 工具 / 插件。项目、MCP 提示词、扩展组跟着深度AI 门禁。 */}
                <div ref={addRef} className="relative flex items-center">
                  <button
                    type="button"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => {
                      setPermOpen(false);
                      setAddOpen((v) => !v);
                    }}
                    aria-label="添加"
                    data-tip="添加"
                    className={`flex size-5 cursor-pointer items-center justify-center rounded-full border transition-colors ${
                      addOpen
                        ? "border-accent/60 bg-accent-soft text-accent"
                        : "border-line bg-line/60 hover:border-accent/60 hover:bg-line hover:text-accent"
                    }`}
                  >
                    <PlusIcon className="h-3 w-3" />
                  </button>
                  {addOpen && (
                    <PopMenu
                      label="添加"
                      onClose={() => setAddOpen(false)}
                      className="absolute bottom-full left-0 z-20 mb-2 w-44"
                    >
                      <PopMenuLabel>添加</PopMenuLabel>
                      <PopMenuItem
                        keepFocus
                        icon={<FolderOpenIcon className="h-3.5 w-3.5" />}
                        onClick={() => void pickFiles()}
                      >
                        文件
                      </PopMenuItem>
                      {deepEnabled && (
                        <PopMenuItem
                          keepFocus
                          icon={<NewProjectIcon className="h-3.5 w-3.5" />}
                          onClick={() => {
                            setAddOpen(false);
                            setProjectDialog({
                              mode: "create",
                              attachSessionId: currentId ?? undefined,
                            });
                          }}
                        >
                          项目
                        </PopMenuItem>
                      )}
                      {deepEnabled && (
                        <PopMenuItem
                          keepFocus
                          icon={<BookIcon className="h-3.5 w-3.5" />}
                          onClick={openPrompts}
                        >
                          MCP 提示词
                        </PopMenuItem>
                      )}
                      <PopMenuItem
                        keepFocus
                        icon={<MessageIcon className="h-3.5 w-3.5" />}
                        onClick={() => {
                          setAddOpen(false);
                          setFeedbackOpen(true);
                        }}
                      >
                        反馈
                      </PopMenuItem>
                      {deepEnabled && (
                        <>
                          <PopMenuDivider />
                          <PopMenuLabel>扩展</PopMenuLabel>
                          <PopMenuItem
                            keepFocus
                            icon={<ToolDefaultIcon className="h-3.5 w-3.5" />}
                            onClick={() => startCompose("tool")}
                          >
                            工具
                          </PopMenuItem>
                          <PopMenuItem
                            keepFocus
                            icon={<PluginDefaultIcon className="h-3.5 w-3.5" />}
                            onClick={() => startCompose("plugin")}
                          >
                            插件
                          </PopMenuItem>
                        </>
                      )}
                    </PopMenu>
                  )}
                </div>

                {/* 权限选择器：全局设置，生成中禁用，和主窗口同步。 */}
                <div ref={permRef} className="relative ml-2 flex items-center">
                  <button
                    type="button"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => {
                      if (busy) return;
                      setAddOpen(false);
                      setPermOpen((v) => !v);
                    }}
                    disabled={busy}
                    aria-label="权限"
                    data-tip={PERMISSION_TIP[permissionMode]}
                    className={`flex cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[12px] transition-colors hover:bg-hover disabled:cursor-not-allowed disabled:opacity-50 ${
                      permissionMode === "full" ? "text-danger" : "text-muted"
                    }`}
                  >
                    {permissionMode === "read_only" ? (
                      <Eye className="h-3 w-3" />
                    ) : permissionMode === "full" ? (
                      <ShieldAlertIcon className="h-3 w-3" />
                    ) : (
                      <ShieldCheckIcon className="h-3 w-3" />
                    )}
                    <span>{PERMISSION_LABEL[permissionMode]}</span>
                    <ChevronDown
                      className={`h-2.5 w-2.5 opacity-70 transition-transform ${
                        permOpen ? "rotate-180" : ""
                      }`}
                    />
                  </button>
                  {permOpen && (
                    <PopMenu
                      label="权限"
                      onClose={() => setPermOpen(false)}
                      className="absolute bottom-full left-0 z-20 mb-2 w-52"
                    >
                      <PopMenuLabel>权限</PopMenuLabel>
                      <PopMenuItem
                        keepFocus
                        checked={permissionMode === "read_only"}
                        icon={<Eye className="h-3.5 w-3.5" />}
                        onClick={() => {
                          setPermOpen(false);
                          choosePermission("read_only");
                        }}
                      >
                        仅可查看
                      </PopMenuItem>
                      <PopMenuItem
                        keepFocus
                        checked={permissionMode === "default"}
                        icon={<ShieldCheckIcon className="h-3.5 w-3.5" />}
                        onClick={() => {
                          setPermOpen(false);
                          choosePermission("default");
                        }}
                      >
                        默认权限
                      </PopMenuItem>
                      {deepEnabled && (
                        <PopMenuItem
                          keepFocus
                          checked={permissionMode === "full"}
                          icon={<ShieldAlertIcon className="h-3.5 w-3.5" />}
                          onClick={() => {
                            setPermOpen(false);
                            choosePermission("full");
                          }}
                        >
                          完全权限
                        </PopMenuItem>
                      )}
                    </PopMenu>
                  )}
                </div>
              </div>
            )}

            <div className="ml-auto flex items-center gap-1.5">
              {/* 话筒：主开关关着时整个不出现；识别结果只写进输入框，不自动发送。 */}
              {voiceOn && (
                <>
                  {voicePhase === "recording" && (
                    <span
                      className="tabular-nums text-danger"
                      aria-live="polite"
                    >
                      {Math.min(
                        Math.floor(recordedMs / 1000),
                        Math.floor((voice?.maxRecordingMs ?? 30_000) / 1000),
                      )}
                      s
                    </span>
                  )}
                  <span className="flex shrink-0" data-tip={voiceTip}>
                    <button
                      type="button"
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => {
                        if (
                          voicePhase !== "transcribing" &&
                          voiceReady &&
                          !archived
                        ) {
                          void toggleVoice();
                        }
                      }}
                      disabled={
                        !voiceReady ||
                        archived ||
                        voicePhase === "transcribing"
                      }
                      aria-label="语音输入"
                      aria-pressed={voicePhase === "recording"}
                      className={`flex size-7 cursor-pointer items-center justify-center rounded-full border transition-colors disabled:cursor-not-allowed disabled:opacity-40 disabled:pointer-events-none ${
                        voicePhase === "recording"
                          ? "animate-pulse border-danger bg-danger text-white shadow-sm"
                          : voicePhase === "transcribing"
                            ? "animate-pulse border-accent/50 bg-accent-soft text-accent"
                            : "border-line bg-transparent text-muted hover:border-accent/60 hover:bg-hover hover:text-accent"
                      }`}
                    >
                      <MicIcon className="h-3.5 w-3.5" />
                    </button>
                  </span>
                </>
              )}
              <span
                className="ml-0.5 flex shrink-0"
                data-tip={busy ? "停止思考（Esc）" : "发送（⏎）"}
              >
                <button
                  type="button"
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => {
                    if (busy) {
                      abort();
                      return;
                    }
                    void send();
                    taRef.current?.focus();
                  }}
                  disabled={
                    pending?.stopping === true ||
                    (!busy &&
                      (archived ||
                        (!input.trim() && attachments.length === 0) ||
                        (composeMode !== null && !input.trim())))
                  }
                  aria-label={busy ? "停止思考" : "发送"}
                  className="flex size-7 cursor-pointer items-center justify-center rounded-full border border-accent bg-accent text-canvas shadow-sm hover:opacity-90 disabled:pointer-events-none disabled:cursor-not-allowed disabled:border-accent/25 disabled:bg-accent/10 disabled:text-accent/40 disabled:shadow-none"
                >
                  {busy ? (
                    <StopIcon className="h-3.5 w-3.5" />
                  ) : (
                    <ArrowUpIcon className="h-3.5 w-3.5" />
                  )}
                </button>
              </span>
            </div>
          </div>
        </div>
        {dragging && !archived && (
          <div className="pointer-events-none absolute inset-x-4 inset-y-2 z-30 flex items-center justify-center rounded-2xl border-2 border-dashed border-accent bg-panel/85 text-xs font-medium text-accent shadow-lg">
            松开鼠标，把文件加进这条消息
          </div>
        )}
      </div>

      {renameOpen && session && (
        <SessionRenameDialog
          session={session}
          onClose={() => setRenameOpen(false)}
          onSave={async (title) => {
            const r = await requestOp({
              op: "rename",
              sessionId: session.id,
              title,
            });
            if (!r.ok) throw new Error(r.error ?? "改名失败。");
            setSession((cur) =>
              cur && cur.id === session.id ? { ...cur, title } : cur,
            );
          }}
        />
      )}

      {deleteOpen && session && (
        <SessionDeleteDialog
          session={session}
          onCancel={() => setDeleteOpen(false)}
          onConfirm={async () => {
            const id = session.id;
            const r = await requestOp({ op: "delete", sessionId: id });
            if (!r.ok) throw new Error(r.error ?? "删除失败。");
            setDeleteOpen(false);
            if (r.sessionId) {
              await openSession(r.sessionId);
            } else {
              try {
                const list = await api.listSessions();
                if (list.length > 0) await openSession(list[0].id);
              } catch {
                /* 留给 sessions-changed 或下次操作 */
              }
            }
          }}
        />
      )}

      {promptPickerOpen && (
        <McpPromptDialog
          sessionId={currentId}
          onClose={closePrompts}
          onInsert={insertPrompt}
        />
      )}

      {permissionConfirm && (
        <PermissionDialog
          onCancel={() => setPermissionConfirm(false)}
          onConfirm={async () => {
            const d = await api.setPermissionMode("full");
            deepRef.current = d;
            setDeep(d);
            emitBridge<OriginPayload>(EV_DEEP_CHANGED, { origin: FLOAT_LABEL });
            setPermissionConfirm(false);
          }}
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

      {feedbackOpen && (
        <FeedbackDialog
          version={appInfo?.version ?? "未知"}
          tauriVersion={appInfo?.tauriVersion ?? "未知"}
          os={appInfo?.os ?? "未知"}
          arch={appInfo?.arch ?? "未知"}
          onClose={() => setFeedbackOpen(false)}
        />
      )}

      {/* 浮窗自己发起那一轮的工具确认框：盖在浮窗窗口上，紧凑版适配窄窗
          （用户 2026-12-21 定：不再把主窗口叫出来）。 */}
      {confirmAsk && (
        <ConfirmDialog
          kind={confirmAsk.ask.kind}
          summary={confirmAsk.ask.summary}
          preview={confirmAsk.ask.preview}
          existing={confirmAsk.ask.existing}
          canGrant={confirmAsk.ask.canGrant}
          grantLabel={confirmAsk.ask.grantLabel}
          canRemember={confirmAsk.ask.canRemember}
          onAnswer={answerConfirm}
          compact
        />
      )}

      <TooltipLayer />
    </div>
  );
}
