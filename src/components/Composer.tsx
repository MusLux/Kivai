import {
  useCallback,
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { Ref } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { api, errText } from "../lib/ipc";
import type {
  AttachmentArg,
  AttachmentInfo,
  Endpoint,
  PermissionMode,
  ThinkingLevel,
  VoiceStatus,
} from "../types";
import {
  ArrowUpIcon,
  BookIcon,
  ChevronDown,
  Eye,
  FolderOpenIcon,
  MessageIcon,
  MicIcon,
  NewProjectIcon,
  PluginDefaultIcon,
  PlusIcon,
  ShieldAlertIcon,
  ShieldCheckIcon,
  StopIcon,
  ToolDefaultIcon,
  XIcon,
} from "./icons";
import { McpPromptDialog } from "./McpPromptDialog";
import { ModelPicker } from "./ModelPicker";
import { fmtBytes, fmtClock } from "./MessageFiles";
import { PopMenu, PopMenuDivider, PopMenuItem, PopMenuLabel } from "./PopMenu";

export interface SlashCommand {
  name: string;
  hint: string;
  /**
   * 只在深度AI 开着时出现。
   *
   * 深度AI 关着时，关于它的一切都不该露出来——包括命令菜单和帮助里的这一行。
   * 真正的判据在后端（命令层会再拒一次），这里只负责不给入口。
   */
  deepOnly?: boolean;
}

export const SLASH_COMMANDS: SlashCommand[] = [
  { name: "/new", hint: "开一个新会话" },
  { name: "/model", hint: "选择当前会话的模型" },
  { name: "/memory", hint: "打开记忆面板" },
  { name: "/et", hint: "让 AI 写一个工具（自建扩展，在后面写需求）", deepOnly: true },
  { name: "/ep", hint: "让 AI 写一个插件（自建扩展，在后面写需求）", deepOnly: true },
  { name: "/settings", hint: "管理 AI 模型" },
  { name: "/clear", hint: "清空当前会话的消息" },
  {
    name: "/compress",
    hint: "把较早的消息压缩成摘要，省 token；可在后面写额外要求（深度AI 开关都可用）",
  },
  { name: "/uncompress", hint: "取消压缩，恢复完整历史" },
  { name: "/help", hint: "查看快捷键和斜杠命令" },
];

/** 三档权限的显示名。和 Rust 侧 `PermissionMode::label()` 是同一组词。 */
export const PERMISSION_LABEL: Record<PermissionMode, string> = {
  read_only: "仅可查看",
  default: "默认权限",
  full: "完全权限",
};

/** 悬停说明：一句话讲清这一档**实际**能做什么，别让用户靠猜。 */
export const PERMISSION_TIP: Record<PermissionMode, string> = {
  read_only: "仅可查看：只能看工作目录/项目目录里的文件，不能写、改、删除、运行命令",
  default: "默认权限：工作目录内可读写、可打开应用；终端、覆盖、修改按确认框来",
  full: "完全权限：跳过所有确认，可操作整台电脑和 Kivai 浏览器工具（需要深度AI 开着）",
};

/**
 * 推理等级的显示名。
 *
 * 界面上**只出现这一列英文**：「推理等级」四个字只进悬停提示和浮层标题，
 * 不出现在关闭状态的按钮上。中文解释放在 `THINKING_TIP` 里。
 */
const THINKING_LABEL: Record<ThinkingLevel, string> = {
  auto: "Auto",
  off: "Off",
  minimal: "Minimal",
  low: "Low",
  medium: "Medium",
  high: "High",
};

/** 菜单顺序：不干涉 → 关闭 → 由浅到深。 */
const THINKING_LEVELS: ThinkingLevel[] = [
  "auto",
  "off",
  "minimal",
  "low",
  "medium",
  "high",
];

/** 悬停说明：讲清这一档实际会发生什么。 */
const THINKING_TIP: Record<ThinkingLevel, string> = {
  auto: "不干涉，模型默认怎么想就怎么想",
  off: "明确要求不输出推理",
  minimal: "极简推理",
  low: "轻量推理",
  medium: "中等推理",
  high: "深度推理",
};

/**
 * 一条消息最多带几个附件。
 *
 * 和后端 `attachment::MAX_ATTACHMENTS` 是同一个数：这里只负责不让用户一直加下去，
 * 真正的上限只认后端那一处（前端状态是改得了的）。
 */
export const MAX_ATTACHMENTS = 8;

/** 界面上的附件 = 后端给的那份 + 一个本地 key（React 列表用，不进请求）。 */
type LocalAttachment = AttachmentInfo & { key: string };

/** File/Blob → 纯 base64（去掉 `data:...;base64,` 前缀，后端要的是这一份）。 */
export function blobToBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const text = String(reader.result ?? "");
      const comma = text.indexOf(",");
      resolve(comma >= 0 ? text.slice(comma + 1) : text);
    };
    reader.onerror = () => reject(reader.error ?? new Error("读不出这个文件"));
    reader.readAsDataURL(blob);
  });
}

/**
 * 外面（语音识别完成后）往输入框里放文字用的句柄。
 *
 * 只做两件事：把一段文字插到光标处（有选区就替换），和把焦点放回输入框。
 * **不发送**——说错的话用户要能改，发不发由用户自己点。
 */
export interface ComposerHandle {
  insertText: (text: string) => void;
  /**
   * 录音中的临时文字。同一次录音里**整段替换**上一次的临时文字——后端每轮
   * 都是把已经录到的声音整段重识别，结果不是增量，追加会越滚越长。
   */
  previewVoiceText: (text: string) => void;
  /** 最终识别结果：替换临时文字；空串表示这段没听出字，撤掉临时文字。 */
  commitVoiceText: (text: string) => void;
  /** 放弃这次录音的文字（切会话/取消）：只撤掉还没提交的临时文字。 */
  clearVoicePreview: () => void;
  /**
   * 把待发队列取回输入框（停止/失败时由 App 调）。多条按顺序用空行连接，
   * 放在当前草稿前面；附件一起加回来。
   */
  restoreDrafts: (
    items: { text: string; attachments: AttachmentArg[] }[],
  ) => void;
  /** 展开输入框旁的模型选择框（`/model` 用）。 */
  openModelPicker: () => void;
  focus: () => void;
}

export function Composer({
  ref,
  disabled,
  compacting = false,
  readOnly,
  busy,
  dialogOpen,
  thinkingLevel,
  thinkingSupported,
  onThinkingChange,
  deepEnabled,
  endpoints,
  modelEndpointId,
  model,
  onPickModel,
  sessionId,
  promptPickerOpen,
  onOpenPrompts,
  onClosePrompts,
  permissionMode,
  onPermissionMode,
  onNewProject,
  onFeedback,
  onSend,
  onQueue,
  onAbort,
  onCommand,
  showDisclaimer = true,
  autoFocus = false,
  tall = false,
  voiceStatus = null,
  onVoiceToggle,
}: {
  /** 生成中或压缩中。输入框仍然可编辑、回车会排队，不再锁住。 */
  disabled: boolean;
  /** 正在压缩会话。只用来把 placeholder 说准一点。 */
  compacting?: boolean;
  /**
   * 归档项目里的会话：能看历史，不能发消息。
   *
   * 和 `disabled`（生成中）分开，是因为**原因不同、出路也不同**：
   * 这里要明说「去归档里恢复这个项目」，而不是复用「正在生成…」那句。
   */
  readOnly?: boolean;
  busy: boolean;
  /**
   * 有对话框开着（设置/记忆/帮助）。
   *
   * 开着的时候 Esc 归对话框——`App.tsx` 里那个监听器负责把最上面一层关掉。
   * 这里必须知道这件事，否则在设置里按 Esc 会变成「关掉设置 **顺便**把生成也中断了」。
   */
  dialogOpen: boolean;
  /** 当前会话的推理等级（存在 `sessions.thinking_level`）。 */
  thinkingLevel: ThinkingLevel;
  /**
   * 当前接入点是否能真正翻译推理等级（后端算好随接入点下发）。
   *
   * Ollama 有 `think`（布尔值或等级字符串），Anthropic Messages 有
   * `thinking.budget_tokens` / `thinking.disabled`，Responses 有
   * `reasoning.effort`；OpenAI 兼容的流式接口没有统一字段，只有随包目录
   * 为这家声明了思考开关时才算支持（如 Agnes）。不支持的接入点整块不出现——
   * 用户选了档位、实际什么都没有，比没有这个控件更糟。
   */
  thinkingSupported: boolean;
  onThinkingChange: (level: ThinkingLevel) => void;
  /**
   * 深度AI 总开关。关着时「＋」里不出现「项目」——项目是深度AI 的功能，
   * 关着的时候后端建项目本来就会被拒，摆出来只会点了报错。
   */
  deepEnabled: boolean;
  /**
   * 对话模型选择。模型按会话记：这里显示的就是当前会话自己的模型，
   * 选择也只写当前会话（设置页不再管对话模型）。
   */
  endpoints: Endpoint[];
  modelEndpointId: string | null;
  model: string | null;
  onPickModel: (endpointId: string, model: string) => void;
  /** 当前会话 id；MCP 提示词要按会话取项目目录。 */
  sessionId: string | null;
  /**
   * MCP 提示词选择框开着没有。
   *
   * 状态放在 App 里是为了让它参与 `anyDialog`：否则框开着时全局快捷键还照样
   * 生效。框本身由 Composer 渲染——插入文本要用 Composer 私有的正文和光标。
   */
  promptPickerOpen: boolean;
  onOpenPrompts: () => void;
  onClosePrompts: () => void;
  /**
   * 当前生效的三档权限。**全局设置**，不是这条会话的属性：改一次，重启和
   * 新会话都按它来，只有用户手动再选才会变。
   */
  permissionMode: PermissionMode;
  /**
   * 用户选了某一档。`full` 不直接生效——App 要先弹确认框（用户看过风险提示
   * 才算授权），所以这里只是把意图交上去，等后端回了新的 `DeepState` 再刷新。
   */
  onPermissionMode: (mode: PermissionMode) => void;
  /** 「＋ → 项目」：跟侧边栏的新建项目是同一个对话框，只是建完把当前会话挂进去。 */
  onNewProject: () => void;
  /** 「＋ → 反馈」：打开意见反馈。 */
  onFeedback: () => void;
  onSend: (text: string, attachments: AttachmentArg[]) => void;
  /**
   * 生成/压缩中按回车：排进待发队列，**不打断当前这一轮**。
   * 返回 false 表示 App 拒绝入队（生成中的斜杠命令等），输入框要保留草稿。
   */
  onQueue: (text: string, attachments: AttachmentArg[]) => boolean;
  onAbort: () => void;
  onCommand: (name: string) => void;
  /**
   * 画不画底部那句「内容由AI生成，请注意核实」。
   *
   * 新会话首屏把输入框摆到了标题下面，这句脚注跟过去会像是给输入框贴标签；
   * 它本来就是整块界面的脚注，那些屏传 `false`，由 App 在窗口最底下单独摆回原位。
   */
  showDisclaimer?: boolean;
  /**
   * 挂载时把光标放进输入框。
   *
   * 首屏和会话底部都用 `true`：首屏进来就能直接打字；发第一条消息时输入框
   * 从中间挪回底部、实例重新挂载，不补这一次 focus 光标就丢了，得再点一下。
   * 只影响挂载那一刻，切会话不会抢焦点。
   */
  autoFocus?: boolean;
  /**
   * 输入区比平时高一点。新会话首屏用：那里只有这一个输入框，给一个更从容的
   * 落笔区；会话底部保持原高度，别白白占掉消息的空间。
   */
  tall?: boolean;
  /**
   * 语音输入状态。`null` = 还没读到；`enabled=false`（主开关关着）时话筒不显示；
   * 开关开着但 `available=false`（没配模型、没授权）时话筒显示但禁用，原因在
   * tooltip 里。
   */
  voiceStatus?: VoiceStatus | null;
  /** 点话筒：空闲时开始录音，录音中结束并识别，识别中忽略。 */
  onVoiceToggle: () => void;
  /** 语音识别结果由 App 调 `previewVoiceText` / `commitVoiceText` 放进来；这里只声明句柄。 */
  ref?: Ref<ComposerHandle>;
}) {
  const [text, setText] = useState("");
  const [menuIndex, setMenuIndex] = useState(0);
  const taRef = useRef<HTMLTextAreaElement>(null);
  /** 打开提示词选择框前光标在哪儿；关框时放回去，插入时从这儿插。 */
  const promptCaretRef = useRef<{ start: number; end: number } | null>(null);

  /**
   * 输入框里已经加好、还没随消息发出去的附件。
   *
   * 图片带着 `data`（完整 base64）和 `thumb`（预览）；文本带着原文。发出去那一刻
   * 原样交给 `send()`，由后端重新校验、落库。
   */
  const [attachments, setAttachments] = useState<LocalAttachment[]>([]);
  const [addOpen, setAddOpen] = useState(false);
  /** 权限选择器开着没有。和「＋」互斥，同一个位置不叠两个浮层。 */
  const [permOpen, setPermOpen] = useState(false);
  /** 推理等级浮层开着没有。和「＋」/权限选择器互斥。 */
  const [thinkOpen, setThinkOpen] = useState(false);
  /** `/model` 每调一次加一；ModelPicker 看到变化就展开。 */
  const [modelPickerNonce, setModelPickerNonce] = useState(0);
  /**
   * 「＋ → 扩展 → 工具/插件」选中的创作模式。
   *
   * 点一下之后输入框上方挂一个 `@新建工具` 的标记，发送时在正文前补上
   * `/et ` / `/ep `。也就是说这和手打斜杠命令走同一条路，标记只是让用户知道
   * 这一条消息在干什么，不是第二套协议。
   */
  const [composeMode, setComposeMode] = useState<null | "tool" | "plugin">(null);
  const [attachBusy, setAttachBusy] = useState(false);
  const [attachError, setAttachError] = useState<string | null>(null);
  /** 拖文件经过窗口时铺一层提示。 */
  const [dragging, setDragging] = useState(false);
  const addRef = useRef<HTMLDivElement>(null);
  const permRef = useRef<HTMLDivElement>(null);
  const thinkRef = useRef<HTMLDivElement>(null);
  /**
   * 拖拽回调是在挂载时注册一次的，拿不到最新的 `attachments`；用 ref 跟着走。
   * 不加这个的话，拖第二个文件时上限判断会按「一个都没有」算。
   */
  const attachmentsRef = useRef<LocalAttachment[]>([]);

  const setAttachmentList = useCallback((next: LocalAttachment[]) => {
    attachmentsRef.current = next;
    setAttachments(next);
  }, []);

  // 输入以 / 开头且还没打空格时，弹斜杠命令菜单。
  // 创作模式下不弹：这时候正文是需求描述，打 `/` 不是在找命令。
  const menu = useMemo(() => {
    const t = text.trimStart();
    // 生成中不弹命令菜单：这时候回车是「排队」，不是执行命令。
    if (disabled || composeMode || !t.startsWith("/") || t.includes(" ")) return [];
    return SLASH_COMMANDS.filter(
      (c) => (!c.deepOnly || deepEnabled) && c.name.startsWith(t.toLowerCase()),
    );
  }, [text, composeMode, deepEnabled, disabled]);

  useEffect(() => setMenuIndex(0), [text]);

  // 自增高：先归零再按内容撑开，最多 8 行左右
  useLayoutEffect(() => {
    const el = taRef.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(el.scrollHeight, 240)}px`;
  }, [text]);

  // Esc 中断生成——必须挂在 window 上，不能只写在输入框的 onKeyDown 里。
  //
  // 原来这个判断在输入框的处理器里，于是**只有光标还在输入框里**时 Esc 才管用。
  // 发消息之后焦点往往已经不在那儿了（点过别处、划过消息），Esc 就变成按了没反应；
  // 而界面上两处都写着「esc 中断」（输入框底下那行提示、发送/停止按钮的 tooltip）。
  // 那颗按钮一直好使，原因很直白：它跟焦点无关。中断也必须是全局的。
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Escape" || !busy) return;
      // 正在用输入法打字：这个 Esc 是「取消候选词」，不是「中断生成」。
      if (e.isComposing) return;
      // 斜杠菜单开着时 Esc 是「关菜单」，交给输入框自己处理（那时它必然有焦点）。
      if (menu.length > 0) return;
      // 对话框开着时 Esc 归对话框——不然会变成「关掉设置 顺便 把生成也中断了」。
      if (dialogOpen) return;
      e.preventDefault();
      onAbort();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [busy, menu.length, dialogOpen, onAbort]);

  // 「＋」、权限选择器、推理等级：点各自外面关掉。三个浮层互斥——同时开着会叠在
  // 同一个位置，而且用户也分不清自己点的是哪一个。
  useEffect(() => {
    if (!addOpen && !permOpen && !thinkOpen) return;
    function onDown(e: MouseEvent) {
      const target = e.target as Node;
      if (addOpen && !addRef.current?.contains(target)) setAddOpen(false);
      if (permOpen && !permRef.current?.contains(target)) setPermOpen(false);
      if (thinkOpen && !thinkRef.current?.contains(target)) setThinkOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [addOpen, permOpen, thinkOpen]);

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

  /**
   * 把待发的几条取回输入框。
   *
   * 顺序：多条按顺序用空行连接，放在当前草稿**前面**；附件一起加回来
   * （超上限沿用 `attachError`）。
   */
  function restoreDrafts(
    items: { text: string; attachments: AttachmentArg[] }[],
  ) {
    if (items.length === 0) return;
    const joined = items
      .map((item) => item.text.trim())
      .filter((t) => t.length > 0)
      .join("\n\n");
    if (joined) {
      setText((prev) => (prev.trim() ? `${joined}\n\n${prev}` : joined));
    }
    addInfos(
      items.flatMap((item) =>
        item.attachments.map((a): AttachmentInfo => ({
          kind: a.kind,
          name: a.name,
          mime: a.mime ?? "",
          size: a.size,
          width: a.width,
          height: a.height,
          thumb: a.thumb,
          data: a.data,
          text: a.text,
          handle: a.handle,
          durationMs: a.durationMs,
          truncated: a.truncated ?? false,
        })),
      ),
    );
    taRef.current?.focus();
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
      // **不设过滤器**：用户要的是「能打开所有文件」。图片走图片那条，文本走文本那条，
      // 两种都不像的由后端给一句能照着做的拒绝。
      const picked = await open({ multiple: true, title: "添加文件" });
      if (!picked) return;
      await addPaths(typeof picked === "string" ? [picked] : picked);
    } catch (e) {
      setAttachError(errText(e));
    }
  }

  /**
   * 拖文件进窗口。
   *
   * 用 Tauri 的窗口拖拽事件而不是 HTML5 的 drop：Windows 上开启文件拖拽之后
   * 网页拿不到 `dragover/drop`（事件被宿主接走了），只有 `onDragDropEvent` 能拿到
   * 真实路径。路径直接进 `attach_path`，不用把文件读进 JS。
   */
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
          // 有对话框盖着时（比如技能导入的拖拽区）这次 drop 不归输入框：
          // 路径已经交给那个窗口了，别再收成附件、更别报「目录不能当附件」。
          if (document.querySelector(".dialog-backdrop")) return;
          void addPaths(payload.paths);
        }
      })
      .then((fn) => {
        if (alive) unlisten = fn;
        else fn();
      })
      .catch(() => {
        // 拿不到拖拽事件（宿主权限/平台差异）不影响别的入口：选择器和粘贴照常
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

  function submit() {
    const t = text.trim();
    if (readOnly) return;
    if (!t && attachments.length === 0) return;
    // 创作模式下正文就是需求：只有附件、没有正文时发出去，模型拿不到要做什么。
    if (composeMode && !t) return;
    if (!composeMode) {
      // 只打 `/et` / `/ep` 时不发空命令，而是进和「＋ → 扩展」完全一样的创作模式：
      // 标记、placeholder、发送时的翻译都走同一条路。后面直接带需求
      // （`/et 做一个画板`）则照常一次发出去。
      const lower = t.toLowerCase();
      // 深度AI 关着时这两条命令不在菜单里，也不该进创作模式——交给 App.send
      // 按同一份开关给出那句指路的话。
      if (deepEnabled && (lower === "/et" || lower === "/ep")) {
        setText("");
        startCompose(lower === "/et" ? "tool" : "plugin");
        return;
      }
      // `/compress` 可以带一句额外要求（`/compress 重点保留接口约定`）。命令
      // 菜单一打空格就收了，所以这里单独认一次：整句交给 App 拆命令和参数。
      if (lower === "/compress" || lower.startsWith("/compress ")) {
        setText("");
        onCommand(t);
        return;
      }
      if (menu.length > 0 && menu[menuIndex] && t.startsWith("/")) {
        const cmd = menu[menuIndex].name;
        if (t === cmd) {
          setText("");
          onCommand(cmd);
          return;
        }
      }
    }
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
    const outgoing = composeMode
      ? `${composeMode === "tool" ? "/et" : "/ep"} ${t}`
      : t;
    // 生成/压缩中回车**不是**「停止再发」：只排进待发队列，由 App 在
    // 下一轮开头发出去。被 App 拒（例如生成中打斜杠命令）时保留草稿。
    if (disabled) {
      if (!onQueue(outgoing, attached)) return;
    } else {
      onSend(outgoing, attached);
    }
    setText("");
    setComposeMode(null);
    setAttachmentList([]);
    setAttachError(null);
  }

  /** 「＋ → 扩展 → 工具/插件」：挂上创作标记，光标回输入框。 */
  function startCompose(kind: "tool" | "plugin") {
    setAddOpen(false);
    setComposeMode(kind);
    // 菜单项已经拦了 mousedown；这里补一次是防「点之前焦点本来就不在输入框」。
    taRef.current?.focus();
  }

  /** 「＋ → MCP 提示词」：记下光标位置，交给 App 打开选择框。 */
  function openPrompts() {
    const el = taRef.current;
    promptCaretRef.current =
      el && document.activeElement === el
        ? { start: el.selectionStart, end: el.selectionEnd }
        : null;
    setAddOpen(false);
    onOpenPrompts();
  }

  /**
   * 取回的提示词填进输入框。**不发送**——用户可以改完再发。
   *
   * 有选区就替换选区，没有就插在光标处；只在两边粘着非空白文字时补空行，
   * 免得提示词和用户自己的话连成一句。
   */
  function insertPrompt(inserted: string) {
    const total = text.length;
    const caret = promptCaretRef.current ?? { start: total, end: total };
    const start = Math.max(0, Math.min(caret.start, total));
    const end = Math.max(start, Math.min(caret.end, total));
    const before = start > 0 && !/\s/.test(text[start - 1]) ? "\n\n" : "";
    const after = end < total && !/\s/.test(text[end]) ? "\n\n" : "";
    const next = text.slice(0, start) + before + inserted + after + text.slice(end);

    setText(next);
    setAttachError(null);
    onClosePrompts();

    const at = start + before.length + inserted.length;
    requestAnimationFrame(() => {
      const ta = taRef.current;
      ta?.focus();
      ta?.setSelectionRange(at, at);
    });
  }

  /** 关掉选择框但没插入：光标回到打开前的位置。 */
  function closePrompts() {
    onClosePrompts();
    requestAnimationFrame(() => {
      const ta = taRef.current;
      if (!ta) return;
      ta.focus();
      const caret = promptCaretRef.current;
      if (caret) ta.setSelectionRange(caret.start, caret.end);
    });
  }

  /**
   * 把语音识别出的文字插进输入框。**只插不送**。
   *
   * 有焦点就插光标处（有选区就替换），没有就接在末尾；两边粘着非空白文字时
   * 补一个空格，免得「我说的话」和已经打好的字连成一个词。插完把光标放到
   * 新文字后面，用户可以直接接着改。
   */
  function insertText(inserted: string) {
    const adding = inserted.trim();
    if (!adding) return;
    const el = taRef.current;
    const focused = el != null && document.activeElement === el;
    const start = focused ? el.selectionStart : text.length;
    const end = focused ? el.selectionEnd : text.length;
    const before = start > 0 && !/\s/.test(text[start - 1]) ? " " : "";
    const after = end < text.length && !/\s/.test(text[end]) ? " " : "";
    const at = start + before.length + adding.length;
    setText(text.slice(0, start) + before + adding + after + text.slice(end));
    setAttachError(null);
    requestAnimationFrame(() => {
      const ta = taRef.current;
      ta?.focus();
      ta?.setSelectionRange(at, at);
    });
  }

  /**
   * 录音中的临时文字在正文里的位置。
   *
   * 它只覆盖「我们自己插进去的那一段」：用户中途改了输入框，位置就对不上，
   * 下一次临时结果改成在光标处重新插一段——**绝不删用户已经打好的字**。
   */
  const voiceDraftRef = useRef<{ start: number; end: number; text: string } | null>(null);

  /** 和 `insertText` 同一套留白规则：粘着非空白字符就补一个空格。 */
  function padVoice(core: string, start: number, end: number, body: string) {
    const before = start > 0 && !/\s/.test(body[start - 1]) ? " " : "";
    const after = end < body.length && !/\s/.test(body[end]) ? " " : "";
    return before + core + after;
  }

  /**
   * 把临时文字换成新的内容，返回替换后文字的结束位置（没有文字时为 null）。
   *
   * 后端每次给的都是「整段重识别」的结果，所以这里是**替换**不是追加。
   */
  function replaceVoiceDraft(next: string): number | null {
    const core = next.trim();
    const draft = voiceDraftRef.current;

    if (draft && text.slice(draft.start, draft.end) === draft.text) {
      const ta = taRef.current;
      const focused = ta != null && document.activeElement === ta;
      const caret = focused ? ta.selectionStart : null;

      if (!core) {
        voiceDraftRef.current = null;
        setText(text.slice(0, draft.start) + text.slice(draft.end));
        return null;
      }

      const addition = padVoice(core, draft.start, draft.end, text);
      const oldEnd = draft.end;
      voiceDraftRef.current = {
        start: draft.start,
        end: draft.start + addition.length,
        text: addition,
      };
      setText(text.slice(0, draft.start) + addition + text.slice(draft.end));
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
    voiceDraftRef.current = { start, end: start + addition.length, text: addition };
    setText(text.slice(0, start) + addition + text.slice(end));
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
    if (text.slice(draft.start, draft.end) !== draft.text) return;
    setText(text.slice(0, draft.start) + text.slice(draft.end));
  }

  // 句柄每次渲染都换成当前闭包：这些方法要用最新的正文和光标。
  useImperativeHandle(ref, () => ({
    insertText,
    previewVoiceText: (next: string) => {
      replaceVoiceDraft(next);
    },
    commitVoiceText,
    clearVoicePreview,
    restoreDrafts,
    openModelPicker: () => setModelPickerNonce((n) => n + 1),
    focus: () => taRef.current?.focus(),
  }));

  /** 录音中的秒数只用于界面倒计时；真正的 30 秒封顶在采集回调里。 */
  const [recordedMs, setRecordedMs] = useState(0);
  useEffect(() => {
    if (voiceStatus?.phase !== "recording") {
      setRecordedMs(0);
      return;
    }
    // 已经有 `recordingMs` 就从它接着数：输入框可能因为首条消息发出去而重挂载，
    // 从 0 重新数会让倒计时比真实录音短一截。
    const start = Date.now() - (voiceStatus?.recordingMs ?? 0);
    const timer = window.setInterval(() => {
      setRecordedMs(Date.now() - start);
    }, 200);
    return () => window.clearInterval(timer);
  }, [voiceStatus?.phase]);

  const voicePhase = voiceStatus?.phase ?? "idle";
  /** 主开关：关着时话筒整个不渲染，不是置灰。 */
  const voiceOn = voiceStatus?.enabled === true;
  const voiceReady = voiceStatus?.available === true;
  const voiceActive = voiceStatus?.providers.find((p) => p.active) ?? null;
  const voiceTip =
    voicePhase === "recording"
      ? voiceActive?.kind === "cloud"
        ? "点击结束，随后上传识别"
        : "点击结束并识别"
      : voicePhase === "transcribing"
        ? "正在识别…"
        : !voiceReady
          ? (voiceStatus?.reason || "语音输入暂不可用")
          : voiceActive?.kind === "cloud"
            ? voiceActive.endpointKind === "local"
              ? "语音输入（发往本机服务识别）"
              : "语音输入（停止后上传识别）"
            : "语音输入（在本地识别）";

  function onKeyDown(e: React.KeyboardEvent<HTMLTextAreaElement>) {
    if (menu.length > 0) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setMenuIndex((i) => (i + 1) % menu.length);
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        setMenuIndex((i) => (i - 1 + menu.length) % menu.length);
        return;
      }
      if (e.key === "Tab") {
        e.preventDefault();
        setText(menu[menuIndex].name);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        setText("");
        return;
      }
    }

    // Esc：清空输入。
    //
    // **中断生成不在这里**——中断是全局动作，挂在下面那个 window 监听器上。
    // 这里只留「没在生成时清空输入」，因为它只在这个输入框有焦点时才收得到，正合适。
    if (e.key === "Escape") {
      if (!busy) {
        e.preventDefault();
        // 先清正文，正文已经空了再退出创作模式：连着按两下才是「整个放弃」。
        if (text.length > 0) setText("");
        else setComposeMode(null);
      }
      return;
    }

    // Enter 发送；Shift+Enter 换行。中文输入法组合期间不拦截。
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      submit();
    }
  }

  return (
    // 悬浮输入框：不贴边，靠阴影浮在会话区上。
    // 位置由布局固定，不做任何拖拽——用户不能把它挪走。
    // 顶部不再留白（2026-11-11）：输入框紧贴在会话滚动区下面，滚动区的裁切线
    // 正好落在输入框上边框——内容滚到那儿就像被输入框盖住，中间不留一条缝。
    // 底部留白收小：小字提示移到了框外，那一行自己会占掉这段空间。
    <div className="relative shrink-0 px-4 pb-2.5">
      {/* 底色和会话区（`bg-canvas`）一致，让输入框像是直接浮在对话内容上，
          而不是另铺一块面板；边界只靠边框和投影（用户 2026-10-28）。 */}
      {/* 获得焦点时边框不变色（用户 2026-10-29）：原来聚焦会加深成 accent，
          视觉上像整块框被“选中”，用户要它保持和平时一样。 */}
      {/* 宽度对着正文的可见范围定：消息列 800px、行内左右各 `px-5`，可见正文
          760px；输入框 780px，正好比正文每边宽 10px、比消息列每边窄 10px。
          用户 2026-10-29、2026-11-11 多次要求「只比聊天内容宽一点点」。 */}
      {/* 换外观后输入框也要能透出背景图；但它同时是打字的地方，所以只铺
          一半浓度再加一层模糊（`glass`）。对话框/菜单那种 `raised` 仍保持
          近乎不透明（见 index.css）。 */}
      <div
        className="relative mx-auto w-full max-w-[780px] rounded-2xl border border-line bg-canvas shadow-lg shadow-black/5"
        data-surface="glass"
      >
        {menu.length > 0 && (
          <div className="menu-pop absolute bottom-full left-3 mb-2 w-72 overflow-hidden rounded-lg border border-line bg-panel shadow-lg">
            {menu.map((c, i) => (
              <button
                key={c.name}
                onMouseEnter={() => setMenuIndex(i)}
                onClick={() => {
                  // `/et` / `/ep` 点一下就直接进创作模式，和「＋ → 扩展」里点
                  // 工具/插件的效果一致；其余命令仍然只是补全到输入框。
                  if (c.name === "/et" || c.name === "/ep") {
                    // 输入框里现在是 `/e` 这样的命令片段，不能当成需求描述带进去。
                    setText("");
                    startCompose(c.name === "/et" ? "tool" : "plugin");
                    return;
                  }
                  setText(c.name);
                  taRef.current?.focus();
                }}
                className={`flex w-full cursor-pointer items-baseline gap-3 px-3 py-1.5 text-left ${
                  i === menuIndex ? "bg-accent-soft text-accent" : "hover:bg-accent-soft/50"
                }`}
              >
                <span className="font-semibold">{c.name}</span>
                <span className="text-[11px] text-muted">{c.hint}</span>
              </button>
            ))}
          </div>
        )}
  
        {/* 创作标记和已加好的附件。放在输入行**上面**：它们属于这条还没发出去的
            消息，和输入的文字是一个整体；放到下面那一行提示里会被当成工具栏的一部分。 */}
        {(composeMode || attachments.length > 0 || attachBusy || attachError) && (
          <div className="flex flex-wrap items-center gap-1.5 px-3.5 pt-2 text-[11px]">
            {/* 创作标记：和附件同一行。它不是“附件”，但同样属于这条还没发出去的
                消息；发送时由 `submit()` 翻译成 `/et ` / `/ep `。 */}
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
                  aria-label={composeMode === "tool" ? "取消新建工具" : "取消新建插件"}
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
                  <img src={a.thumb} alt="" className="size-7 rounded object-cover" />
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
                  // 移除完还打算接着打字，光标不该丢。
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
              <span className="max-w-full truncate text-danger" data-tip={attachError}>
                {attachError}
              </span>
            )}
          </div>
        )}

        {/* 这一行**整行**都能点进输入框。
            原来只有那一条 20 来像素高的文字行能点，它左右和上下的留白点下去没反应；
            可视觉上这一整行看起来就是输入区（同一个底色、同一个边框），
            所以点到留白时给人的感觉是「输入框坏了」。
            只挑非交互元素接这一下：点到按钮（发送/停止）时不能抢焦点，
            否则点按钮会顺手把光标塞回输入框。`preventDefault` 也不可少——
            不拦的话浏览器在 `focus()` 之后又会把焦点交给被点的那个元素。
            2026-11-05 起发送按钮挪到了下面那行工具栏；2026-11-13 起停止也
            由它兼任，这里仍然只留输入区。 */}
        <div
          className="flex items-start gap-2.5 px-3.5 pb-1 pt-3"
          onMouseDown={(e) => {
            if ((e.target as HTMLElement).closest("button, textarea")) return;
            e.preventDefault();
            taRef.current?.focus();
          }}
        >
          {/* 固定从两行高起步：一行太扁，输入区整体显得局促（用户 2026-10-28）。 */}
          <textarea
            ref={taRef}
            rows={1}
            autoFocus={autoFocus}
            value={text}
            // 生成中也能打字：只有归档只读才禁用。回车交给 `submit()` 排队。
            disabled={readOnly}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={onKeyDown}
            // Ctrl+V 粘贴图片/文件：有文件就当附件，纯文字照常交给输入框。
            onPaste={onPaste}
            placeholder={
              readOnly
                ? "归档项目是只读记录：要接着聊，先在侧边栏项目栏里点这个项目右边的恢复图标"
                : compacting
                  ? "正在压缩会话…回车先把这句排到下一轮"
                  : disabled
                    ? "正在生成…回车先把这句排到下一轮"
                    : composeMode === "tool"
                      ? "请添加你的工具描述…"
                      : composeMode === "plugin"
                        ? "请添加你的插件描述…"
                        : "说点什么… /调用指令"
            }
            className={`max-h-[240px] ${tall ? "min-h-[4rem]" : "min-h-[3rem]"} min-w-0 flex-1 resize-none bg-transparent leading-relaxed outline-none placeholder:text-muted disabled:cursor-not-allowed`}
          />
        </div>

        {/* 底部工具栏。以前这里和输入区之间有一条 `border-t` 横杠，用户 2026-11-05
            要求去掉：输入区和工具栏是同一个控件，不需要再画一道分割线。
            发送按钮也挪到了这一行最右边（原来在输入区右侧），推理等级往左让位；
            生成时「停止」出现在发送左边，发送本身仍然固定在右端不动。 */}
        <div className="flex flex-wrap items-center gap-x-3.5 gap-y-1 px-3.5 pb-2 pt-1 text-[11px] text-muted">
          {/* 「＋」：名字就叫「添加」，点开分两组：
              「添加」= 文件 / 项目 / MCP 提示词 / 反馈；「扩展」= 工具 / 插件。
              以前只有侧边栏的「新建项目」和标题栏的帮助，加文件根本没有入口；
              用户 2026-10-24 定的是「＋ = 添加」，模型那一项明确不要。
              深度AI 关着时不摆「项目」和整个「扩展」组：它们都是深度AI 的功能，
              摆出来只会点了报错。 */}
          {!readOnly && (
            <div className="flex items-center gap-2">
            <div ref={addRef} className="relative flex items-center">
              <button
                type="button"
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  setPermOpen(false);
                  setThinkOpen(false);
                  setAddOpen((v) => !v);
                }}
                aria-label="添加"
                data-tip="添加"
                className={`flex size-5 cursor-pointer items-center justify-center rounded-full border transition-colors ${
                  addOpen
                    ? "border-accent/60 bg-accent-soft text-accent"
                    // 圆里填一层比输入框底色深一点的颜色，让这个 ＋ 有个清楚的
                    // 圆形轮廓；不然只有 1px 边框，在浅色底上几乎看不出来。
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
                        onNewProject();
                      }}
                    >
                      项目
                    </PopMenuItem>
                  )}
                  {/* MCP 提示词和「项目」同一条门禁：深度AI 开着才有。具体哪台
                      服务器可用由各自的开关决定，窗口里再列。 */}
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
                      onFeedback();
                    }}
                  >
                    反馈
                  </PopMenuItem>
                  {/* 扩展这两项和「项目」同一条门禁：深度AI 关着时后端连包都不扫，
                      摆出来只会点了报错，所以干脆不显示。 */}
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

            {/* 权限选择器：和「＋」隔开一点，不要挤成一组（用户 2026-10-29）。
                没有外框：悬停只把这一块底色压深，选中态靠浮层自己表达。
                全局设置，不是这条会话的；生成中禁用——这一轮已经按开始时的档
                跑着，中途改只会让「这轮到底按哪档」说不清。 */}
            <div ref={permRef} className="relative ml-2 flex items-center">
              <button
                type="button"
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  if (busy) return;
                  setAddOpen(false);
                  setThinkOpen(false);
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
                      onPermissionMode("read_only");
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
                      onPermissionMode("default");
                    }}
                  >
                    默认权限
                  </PopMenuItem>
                  {/* 完全权限和项目、扩展一样属于深度AI：关着的时候整项不出现，
                      不是置灰——置灰只会让人去猜为什么点不了。 */}
                  {deepEnabled && (
                    <PopMenuItem
                      keepFocus
                      checked={permissionMode === "full"}
                      icon={<ShieldAlertIcon className="h-3.5 w-3.5" />}
                      onClick={() => {
                        setPermOpen(false);
                        onPermissionMode("full");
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

          {/* 快捷键提示一行（⏎ 发送 / ⇧⏎ 换行 / esc 清空 / / 命令）用户 2026-10-29
              要求全部去掉，只留只读时的状态说明。 */}
          {readOnly && <span>归档项目 · 只读</span>}
  
          {/* 右边这一簇：推理等级 → 发送/停止。
              联网已经从这一簇拿走了，开关在「设置 → 联网设置」；上下文用量
              圆环也搬到了状态栏右上角（和会话统计并排）。
              - 推理等级去掉外框：它和权限选择器一样，悬停只压深底色；
                 按钮上只写当前档位的英文名，「推理等级」四个字只进悬停提示
                 和浮层顶部；云端模型没有可发的字段，整颗按钮不出现（不是置灰）；
              - 不再有独立的「停止」文字按钮：生成中由最右边那颗发送按钮
                原地变成停止（箭头换成方块图标），中断后自动变回发送。
                位置和形状都不动，用户不用追着按钮找。 */}
          <div className="ml-auto flex items-center gap-1.5">
            {/* 对话模型：按会话选，位置在这一簇最左边；发送/停止始终最右。
                生成中也能换——正在跑的那一轮用发送时的快照，下一轮才生效。 */}
            <ModelPicker
              compact
              align="right"
              endpoints={endpoints}
              activeEndpointId={modelEndpointId}
              activeModel={model}
              openNonce={modelPickerNonce}
              disabled={readOnly === true}
              useDirectory
              onPick={onPickModel}
            />

            {thinkingSupported && (
              <div ref={thinkRef} className="relative flex items-center">
                <button
                  type="button"
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => {
                    if (readOnly) return;
                    setAddOpen(false);
                    setPermOpen(false);
                    setThinkOpen((v) => !v);
                  }}
                  disabled={readOnly === true}
                  aria-label="推理等级"
                  data-tip={`推理等级 · ${THINKING_TIP[thinkingLevel]}`}
                  className="flex cursor-pointer items-center gap-1 rounded px-1.5 py-1 text-[12px] text-muted transition-colors hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <span>{THINKING_LABEL[thinkingLevel]}</span>
                  <ChevronDown
                    className={`h-3 w-3 shrink-0 text-muted transition-transform ${
                      thinkOpen ? "rotate-180" : ""
                    }`}
                  />
                </button>
                {thinkOpen && (
                  <PopMenu
                    label="推理等级"
                    onClose={() => setThinkOpen(false)}
                    className="absolute bottom-full right-0 z-20 mb-2 w-40"
                  >
                    <PopMenuLabel>推理等级</PopMenuLabel>
                    {THINKING_LEVELS.map((level) => (
                      <PopMenuItem
                        key={level}
                        keepFocus
                        checked={thinkingLevel === level}
                        onClick={() => {
                          setThinkOpen(false);
                          onThinkingChange(level);
                        }}
                      >
                        {THINKING_LABEL[level]}
                      </PopMenuItem>
                    ))}
                  </PopMenu>
                )}
              </div>
            )}

            {/* 话筒：**主开关关着时整个不出现**（2026-11-08 用户定的）。
                开关开着、但没有可用提供方（没配模型、没授权）时按钮显示但置灰，
                原因写在 tooltip 里。录音中按钮变成会呼吸的红色，再点一下结束并
                识别；云端是停止后才上传识别一次，没有实时预览。识别结果只写进
                输入框，不自动发送（用户自己改完再点发送）。 */}
            {voiceOn && (
              <>
                {voicePhase === "recording" && (
                  <span className="tabular-nums text-danger" aria-live="polite">
                    {Math.min(
                      Math.floor(recordedMs / 1000),
                      Math.floor((voiceStatus?.maxRecordingMs ?? 30_000) / 1000),
                    )}
                    s
                  </span>
                )}
                {/* tooltip 挂在包一层的 span 上：按钮 disabled 时浏览器不派鼠标事件，
                    挂在按钮自己身上就永远看不到「为什么点不了」。禁用时再让按钮
                    `pointer-events-none`，悬停目标落到这层 span 上。 */}
                <span className="flex shrink-0" data-tip={voiceTip}>
                  <button
                    type="button"
                    // 点话筒不进录音时也**不抢焦点**：录音结束后文字要插回输入框，
                    // 光标留在原处最顺。
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => {
                      if (voicePhase !== "transcribing" && voiceReady && !readOnly) {
                        onVoiceToggle();
                      }
                    }}
                    disabled={!voiceReady || readOnly || voicePhase === "transcribing"}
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

            {/* 发送按钮，生成中原地变成停止。
                本来只有 ⏎ 一条路，界面上没有任何可点的发送入口——用户找不到它是必然的
                （底下那行提示写的是「⏎ 发送」，但那是给键盘的人的）。
                2026-11-13 起不再单独放「停止」文字按钮：助手工作时最顺手的位置就是
                发送按钮本身，所以让它原地换图标（方块）并改为中断，结束后自动变回箭头。
                位置、大小、形状都不动，用户不用追着按钮找。
                不能发送时不换成透明底：那是强调色的「变淡版」，和可发送时同一个颜色、
                同一个形状，只是弱下去，一眼能看出是同一颗按钮（用户 2026-10-28）。 */}
            {/* tooltip 挂在包一层的 span 上，和话筒同一个理由：按钮 disabled 时
                浏览器不派鼠标事件，挂在按钮自己身上就永远看不到提示。禁用时让按钮
                `pointer-events-none`，悬停目标落到这层 span 上。 */}
            <span
              className="ml-0.5 flex shrink-0"
              data-tip={busy ? "停止思考（Esc）" : "发送（⏎）"}
            >
              <button
                type="button"
                // 点它之后光标要**留在输入框里**（接着打下一句是常态）。
                // 不拦 mousedown 的话焦点会跑到这个按钮上，用户接着打字就等于没打；
                // onClick 里再补一次 focus，是为了「点之前焦点本来就不在输入框」那种情形。
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  if (busy) {
                    onAbort();
                    return;
                  }
                  submit();
                  taRef.current?.focus();
                }}
                // 生成中这颗按钮是「停止」，不能跟着上层传下来的 disabled 一起禁用；
                // 只有空闲时没有可发内容（以及归档只读）才禁用。
                disabled={
                  readOnly ||
                  (!busy && (disabled || (!text.trim() && attachments.length === 0)))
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

      {/* AI 内容提示放在**输入框外面**、交互界面最底部居中：它是整块界面的免责
          说明，不属于输入框这个控件；放在框里会被当成工具栏的一部分，也把框
          撑高了（用户 2026-10-28 纠正）。比快捷键提示更淡一档。
          新会话首屏把输入框挪到标题下面时由 App 传 `false`——那句话留在窗口
          最底下，不跟着输入框跑上去（用户 2026-11-04）。 */}
      {showDisclaimer && (
        <div className="mt-1.5 text-center text-[10px] leading-snug tracking-[0.16em] text-muted/70">
          内容由AI生成，请注意核实
        </div>
      )}

      {/* 拖着文件经过窗口时给一句明确的落点提示：不说的话用户不知道松手会发生什么。 */}
      {dragging && !readOnly && (
        <div className="pointer-events-none absolute inset-x-4 inset-y-2 z-30 flex items-center justify-center rounded-2xl border-2 border-dashed border-accent bg-panel/85 text-xs font-medium text-accent shadow-lg">
          松开鼠标，把文件加进这条消息
        </div>
      )}

      {promptPickerOpen && (
        <McpPromptDialog
          sessionId={sessionId}
          onClose={closePrompts}
          onInsert={insertPrompt}
        />
      )}
    </div>
  );
}
