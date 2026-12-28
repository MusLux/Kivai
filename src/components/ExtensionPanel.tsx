import { useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { open } from "@tauri-apps/plugin-dialog";
import { api, errText } from "../lib/ipc";
import type {
  ExtensionActionInfo,
  ExtensionInfo,
  ExtensionKind,
  ExtensionList,
  ExtensionModuleInfo,
  ExtensionPackageInspection,
  Level2EntryRef,
  LinkedPackageInfo,
  RelayInfo,
} from "../types";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import { ExtensionGlyph } from "./ExtensionGlyph";
import { ExtensionHelpDialog } from "./ExtensionHelpDialog";
import { Notice, type NoticeData } from "./Notice";
import { PanelHeader } from "./PanelHeader";
import { PopMenu, PopMenuItem } from "./PopMenu";
import {
  ChevronDown,
  ChevronRight,
  EllipsisIcon,
  InfoIcon,
  ModuleIcon,
  PencilIcon,
  PluginDefaultIcon,
  PlusIcon,
  SearchIcon,
  ToolDefaultIcon,
  TrashIcon,
  XIcon,
} from "./icons";

type Tab = "tools" | "plugins";

/**
 * 「被高优先级目录覆盖」提示的收起记录。值是那一批覆盖名单本身（排序后），
 * 面板卸载/重开、应用重启都读它；名单变了就不再匹配，提示重新出现。
 */
const SHADOWED_DISMISSED_KEY = "kivai.extensions.shadowedDismissed";

/** 指针落到哪儿：标题栏、某个模块里、模块内某张卡片前，或者二级条目的某个位置。 */
type DropTarget =
  | { kind: "titlebar"; index: number }
  | { kind: "member"; moduleId: string; index: number }
  | { kind: "module"; moduleId: string }
  | { kind: "l2"; index: number };

/**
 * 指针拖拽会话。
 *
 * 不能用 HTML5 拖拽：Windows 上 Tauri 打开窗口级文件拖放后，网页拿不到
 * dragover/drop（Composer 的附件拖入就靠那套窗口事件），两者互斥。这里用
 * pointer 事件自己跟鼠标，既保住附件拖入，也绕过这个限制。
 *
 * `entry` 区分拖的是二级条目本身（模块）还是模块里/分类下的扩展。
 */
interface DragSession {
  entry: "module" | "extension";
  id: string;
  name: string;
  icon: string | null;
  kind: ExtensionKind;
  /** 扩展所在模块；`null` = 拖的是模块。 */
  fromModuleId: string | null;
  builtIn: boolean;
  x: number;
  y: number;
}

/** 二级层级上的一个条目：一个模块，或者直接挂在分类下的扩展。 */
type Level2Item =
  | { entryKind: "module"; id: string; module: ExtensionModuleInfo }
  | { entryKind: "extension"; id: string; pkg: ExtensionInfo };

/** 二级条目的落点：插到第几个条目前面。 */
function l2InsertIndex(section: HTMLElement, y: number): number {
  const items = Array.from(
    section.querySelectorAll<HTMLElement>("[data-kivai-l2]"),
  ).filter((el) => el.closest("[data-kivai-l2-section]") === section);
  for (let i = 0; i < items.length; i += 1) {
    const r = items[i].getBoundingClientRect();
    if (y < r.top + r.height / 2) return i;
  }
  return items.length;
}

/** 模块里卡片的落点：插到第几张卡片前面。 */
function memberInsertIndex(list: HTMLElement, y: number): number {
  const cards = Array.from(
    list.querySelectorAll<HTMLElement>("[data-kivai-member]"),
  );
  for (let i = 0; i < cards.length; i += 1) {
    const r = cards[i].getBoundingClientRect();
    if (y < r.top + r.height / 2) return i;
  }
  return cards.length;
}

/** 拖拽时通知标题栏把插入标记画在哪个位置；`null` 表示离开标题栏。 */
function emitTitlebarDrop(index: number | null) {
  window.dispatchEvent(new CustomEvent("kivai:titlebar-drop", { detail: index }));
}

/** 按横坐标算标题栏根节点的插入位置。 */
function titlebarInsertIndex(x: number): number {
  const bar = document.querySelector("[data-kivai-titlebar]");
  if (!bar) return 0;
  const roots = Array.from(bar.querySelectorAll("[data-titlebar-root]"));
  for (let i = 0; i < roots.length; i += 1) {
    const r = roots[i].getBoundingClientRect();
    if (x < r.left + r.width / 2) return i;
  }
  return roots.length;
}

/** 小圆角徽标。内置 / 关联 / 窗口开着都用它。 */
function Badge({
  children,
  tone = "muted",
}: {
  children: React.ReactNode;
  tone?: "muted" | "accent" | "danger";
}) {
  const cls =
    tone === "accent"
      ? "border-accent/40 bg-accent-soft text-accent"
      : tone === "danger"
        ? "border-danger/40 bg-danger/5 text-danger"
        : "border-line bg-canvas text-muted";
  return (
    <span className={`shrink-0 rounded border px-1.5 py-px text-[10.5px] leading-4 ${cls}`}>
      {children}
    </span>
  );
}

function kindLabel(kind: ExtensionActionInfo["kind"]): string {
  if (kind === "file_read") return "读文件";
  if (kind === "file_write") return "写文件";
  if (kind === "native") return "转发原生工具";
  if (kind === "run") return "运行程序";
  return "HTTP";
}

function Toggle({
  on,
  disabled,
  onChange,
  tip,
}: {
  on: boolean;
  disabled?: boolean;
  onChange: (on: boolean) => void;
  /** 自定义悬停提示（参数是当前状态）；默认按插件开关的措辞。 */
  tip?: (on: boolean) => string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={on}
      disabled={disabled}
      onClick={(e) => {
        e.stopPropagation();
        onChange(!on);
      }}
      // 卡片双击是「打开工具」；连点两下开关不该顺手把工具打开。
      onDoubleClick={(e) => e.stopPropagation()}
      className={`relative h-4 w-7 shrink-0 cursor-pointer rounded-full border transition-colors disabled:cursor-not-allowed disabled:opacity-50 ${
        on ? "border-accent bg-accent" : "border-line bg-line/60"
      }`}
      data-tip={tip ? tip(on) : on ? "关闭这个插件" : "打开这个插件"}
    >
      <span
        className={`absolute top-px h-3 w-3 rounded-full bg-white shadow-sm transition-all ${
          on ? "left-[13px]" : "left-px"
        }`}
      />
    </button>
  );
}

/** 默认收起的大分类：两个页签 × 开元/自建，启动后一眼看到全貌。 */
const DEFAULT_COLLAPSED_SECTIONS = [
  "tool-builtin",
  "tool-user",
  "plugin-builtin",
  "plugin-user",
];

/**
 * 只活到这次运行结束的界面状态。
 *
 * 面板关掉时整个组件被卸载（App 里是 `extensionsOpen && <ExtensionPanel>`），
 * 组件内的 useState 跟着丢，再打开就回到默认。展开/收起这类「关掉再开还该
 * 记得」的状态放模块作用域：同一次运行里跨开关保留；真正退出程序后进程结束，
 * 自然回到默认。刻意不写 localStorage——用户要的是退出后按默认来。
 */
const runState: Record<string, unknown> = {};

function useRunState<T>(key: string, init: () => T) {
  const [value, setValue] = useState<T>(() => {
    if (!(key in runState)) runState[key] = init();
    return runState[key] as T;
  });
  function set(update: React.SetStateAction<T>) {
    setValue((prev) => {
      const next =
        typeof update === "function" ? (update as (p: T) => T)(prev) : update;
      runState[key] = next;
      return next;
    });
  }
  return [value, set] as const;
}

/**
 * 扩展管理器。右侧一栏，和记忆/产出一样由 App 管宽度。
 *
 * 每页只有两个带边框的大区：开元工具/开元插件（Kivai 自带、只读）、
 * 自建工具/自建插件（用户或模型写的、可管理）。
 *
 * 层级（两个大区同一套规则）：
 * - 一级是这两个大区，固定不变；
 * - 二级是一列条目，可以是模块，也可以是直接放在大区下的工具/插件。用户区
 *   里两者混排、可以调位置；开元区是 Kivai 自带的（内置），形状一样但只读、顺序固定；
 * - 三级只能是模块里的工具/插件。
 *
 * 面板不画「未分类」这个默认模块：它的成员就是二级上直接放的那些工具。
 * 一个扩展要么在某个真模块里，要么直接挂在分类下，不会同时出现在两处。
 *
 * 页签下有一条搜索栏：一级分类（开元/自建）不参与搜索，只匹配二级模块名、
 * 二级工具名和模块里的成员；命中模块名时整个模块展开，只命中成员时只留下
 * 命中的成员。搜索期间不开放二级排序（拿过滤后的位置去改全量顺序会乱）。
 * 操作反馈（打开/关闭、添加/移除等）显示在面板最底部，不挤在内容上方。
 *
 * 界面只保留最必要的动作：
 * - 工具**双击**打开窗口，不另画「打开/聚焦」按钮；
 * - 工具/插件默认只显示名字和徽标，说明、路径、动作列表都在「详情」里；
 * - 内置区的模块和成员固定，不显示新增/改名/删除按钮；
 * - 自建模块行右侧悬停出现 `···` 更多操作：重命名、添加成员、移除模块（二次确认）；
 *   固定 MCP 模块的菜单里只有「添加 MCP 插件」；
 * - 用户模块可以行内改名，也能删掉整个模块（只拆分组，不删包和文件）；
 * - 用户模块和二级工具可以拖拽：拖进模块 = 变成三级；拖到分类下 = 回到
 *   二级；模块内、模块之间/二级条目之间可以排序；工具还能拖到标题栏加引用。
 * - 开元工具区里的内置模块不能改名/排序，但可以整块拖到标题栏加一份快照引用
 *   （用户 2026-10-27 定的）；内置插件模块照旧不能拖。
 */
export function ExtensionPanel({
  list,
  width,
  onClose,
  onOpenTool,
  onTogglePlugin,
  onEditPolicy,
  onEditCapability,
  onToggleAction,
  onAddPackage,
  onInspectPackage,
  onRemovePackage,
  onCreateModule,
  onRenameModule,
  onRemoveModule,
  onAddToModule,
  onMoveToModule,
  onMoveToRoot,
  onReorderLevel2,
  onReorderModuleMembers,
  onDropOnTitlebar,
  onDropModuleOnTitlebar,
  flashSignal = 0,
  externalNotice,
  onDismissExternalNotice,
}: {
  list: ExtensionList | null;
  width: number;
  onClose: () => void;
  onOpenTool: (id: string) => Promise<void>;
  /** 返回 `false` = 开关没动（转去弹了确认/授权框，或用户取消）。 */
  onTogglePlugin: (id: string, enabled: boolean) => Promise<boolean>;
  /** 打开确认策略的授权框。策略插件在没授权时**不能**直接打开（后端会拒），
   *  所以开关那一路会先走到这里。 */
  onEditPolicy: (id: string) => void;
  /** 打开能力授权框。待授权时双击/开关都会先走到这里（页面层也拦一次）。 */
  onEditCapability: (id: string) => void;
  /** 第 3 层：这个动作给不给模型。只动模型工具表，界面桥不受影响。 */
  onToggleAction: (extensionId: string, actionId: string, enabled: boolean) => void;
  /** `null` = 用户在装包前的 MCP 确认框里取消了，什么都没装。 */
  onAddPackage: (path: string) => Promise<LinkedPackageInfo | null>;
  /** 只读解析包目录，不登记。固定 MCP 模块的「＋」先用它挡掉非 MCP 插件。 */
  onInspectPackage: (path: string) => Promise<ExtensionPackageInspection>;
  onRemovePackage: (id: string) => Promise<void>;
  onCreateModule: (kind: "tool" | "plugin", name: string) => Promise<ExtensionModuleInfo>;
  /** 用户模块改名；内置模块后端也会拒绝。只改面板里的模块，不动标题栏快照。 */
  onRenameModule: (id: string, name: string) => Promise<ExtensionModuleInfo>;
  onRemoveModule: (id: string) => Promise<void>;
  onAddToModule: (moduleId: string, extensionId: string) => Promise<void>;
  onMoveToModule: (
    extensionId: string,
    fromModuleId: string,
    toModuleId: string,
    index: number | null,
  ) => Promise<void>;
  /** 把扩展从模块里挪到分类下（二级直接放），`index` 是落点。 */
  onMoveToRoot: (
    extensionId: string,
    fromModuleId: string,
    index: number,
  ) => Promise<void>;
  /** 保存二级顺序：模块和直接放的扩展混在同一条列表里。 */
  onReorderLevel2: (
    kind: ExtensionKind,
    entries: Level2EntryRef[],
  ) => Promise<void>;
  /** 保存一个模块里卡片的顺序（同一模块内拖拽调位置）。 */
  onReorderModuleMembers: (
    moduleId: string,
    extensionIds: string[],
  ) => Promise<void>;
  /** 工具拖到标题栏：在根层的第 `index` 个位置加一份引用。 */
  onDropOnTitlebar: (extensionId: string, index: number) => Promise<void>;
  /** 模块拖到标题栏：加一份模块快照引用。 */
  onDropModuleOnTitlebar: (moduleId: string, index: number) => Promise<void>;
  /** 每加一，面板边框闪一下。只给标题栏「工具与插件」在面板已开时用。 */
  flashSignal?: number;
  /** App 侧动作（开关、暂停、拖标题栏、后台重读）的提示，显示在面板底部。 */
  externalNotice?: NoticeData | null;
  onDismissExternalNotice?: () => void;
}) {
  const [tab, setTab] = useState<Tab>("tools");
  /** 搜索框草稿。切页签时清空——两个页签的模块和成员不是同一批。 */
  const [search, setSearch] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  /**
   * 清单错误块被用户收起了没有。
   *
   * 坏包还躺在磁盘上时，每次重读都会带回同一批错误——这块又画在页签共用区，
   * 切到「工具」页还是它，而且原来没有关闭按钮，只能把包修好或删掉才会消失。
   * 收起只对**当前这批错误**生效：错误内容一变（修好了、或者又坏了一个包）
   * 就重新展开，免得修完还看不见。
   */
  const [errorsHidden, setErrorsHidden] = useState(false);
  /**
   * 「被高优先级目录覆盖的包」收起了没有。
   *
   * 面板关掉就卸载，所以收起状态得记在 localStorage 里，不能只放组件 state：
   * 否则用户每开一次面板就被同一条提示再提示一次（用户 2026-11-06 反馈
   * 「一直在提示」）。记的是**覆盖名单本身**，名单一变就重新出现；名单清空
   * （重复的包删掉/改好）时把记录也删掉，以后再出现同样的覆盖仍然会提示。
   */
  const [shadowedHidden, setShadowedHidden] = useState(false);
  /** 「没生效的关联」收起状态，同样按内容变化重新出现。 */
  const [inactiveHidden, setInactiveHidden] = useState(false);
  /** 工作目录提示收起状态：工作目录状态一变就重新出现。 */
  const [workspaceHintHidden, setWorkspaceHintHidden] = useState(false);
  /** 没生效关联行内的两步确认用的扩展 id。 */
  const [confirmRemove, setConfirmRemove] = useState<string | null>(null);
  /** 正在等用户确认移除的模块；确认框是弹窗，`null` = 没开。 */
  const [confirmModule, setConfirmModule] = useState<ExtensionModuleInfo | null>(
    null,
  );
  /** 正在等用户确认移除的卡片；确认框是弹窗，`null` = 没开。 */
  const [confirmRemovePkg, setConfirmRemovePkg] = useState<ExtensionInfo | null>(
    null,
  );
  /**
   * 模块行 `···` 的更多操作浮层。和项目列表的 `···` 一样用 fixed 定位
   * （面板列表是滚动区，absolute 会被裁掉），top/right 按按钮矩形算。
   */
  const [moduleMenu, setModuleMenu] = useState<{
    id: string;
    top: number;
    right: number;
  } | null>(null);
  /**
   * 分类行「＋」弹出的新增菜单：`null` = 关着。
   *
   * 菜单位置按点下去那一刻的按钮矩形算，用 fixed 挂到 `document.body`，
   * 否则会被分类区（`overflow-hidden`）和面板滚动条裁掉。
   */
  const [sectionAddAnchor, setSectionAddAnchor] = useState<{
    top: number;
    left: number;
  } | null>(null);
  const [newModuleOpen, setNewModuleOpen] = useState(false);
  const [newModuleDraft, setNewModuleDraft] = useState("");
  /** 正在行内改名的模块和草稿；`null` = 没在改名。 */
  const [renamingModule, setRenamingModule] = useState<{
    id: string;
    draft: string;
  } | null>(null);
  /** Esc 取消后置位：输入框卸载可能触发 blur，别让它把草稿提交上去。 */
  const renameCancelled = useRef(false);
  const [detailId, setDetailId] = useState<string | null>(null);
  /** 「?」说明弹窗。只在面板标题行开；内容见 ExtensionHelpDialog。 */
  const [helpOpen, setHelpOpen] = useState(false);
  /** 拖拽悬停的模块 id；只用于高亮。 */
  const [dropOn, setDropOn] = useState<string | null>(null);
  /** 二级条目的插入位置；`null` = 没悬停在二级区域上。 */
  const [dropL2, setDropL2] = useState<number | null>(null);
  /** 模块内卡片的插入位置；`null` = 没悬停在某个模块的卡片列表上。 */
  const [dropMember, setDropMember] = useState<{
    moduleId: string;
    index: number;
  } | null>(null);
  /** 正在跟着鼠标的拖拽卡片；`null` 表示没在拖。 */
  const [drag, setDrag] = useState<DragSession | null>(null);
  /** 结束拖拽要解绑的监听；同一时间只允许一个拖拽。 */
  const dragCleanup = useRef<(() => void) | null>(null);
  /** 拖拽松手后短暂屏蔽 click/dblclick，免得顺手打开详情或窗口。 */
  const suppressUntil = useRef(0);
  const panelRef = useRef<HTMLDivElement>(null);
  /** 上一次闪烁的动画；连点时先取消，免得旧动画结束时把类摘掉。 */
  const flashAnim = useRef<Animation | null>(null);
  /** 记着上次的信号值：面板重新打开时值不变，不该在挂载那一下误闪。 */
  const lastFlash = useRef(flashSignal);

  useEffect(() => () => dragCleanup.current?.(), []);

  useEffect(() => {
    if (flashSignal === lastFlash.current) return;
    lastFlash.current = flashSignal;
    const el = panelRef.current;
    if (!el) return;
    flashAnim.current?.cancel();
    el.classList.add("panel-flash");
    const accent =
      getComputedStyle(el).getPropertyValue("--c-accent").trim() || "#0e7490";
    // 用 Web Animations 只动 outline-color：不碰 `animation` 属性，
    // 面板自己的入场动画（`panel-in`）不会被重新触发。
    const anim = el.animate(
      [
        { outlineColor: "transparent" },
        { outlineColor: accent },
        { outlineColor: "transparent" },
        { outlineColor: accent },
        { outlineColor: "transparent" },
        { outlineColor: accent },
        { outlineColor: "transparent" },
      ],
      { duration: 900, easing: "ease-in-out" },
    );
    anim.onfinish = () => el.classList.remove("panel-flash");
    flashAnim.current = anim;
  }, [flashSignal]);

  // 「收起清单错误」只针对用户看过的那一批：错误内容一换就重新展开。
  const errorSignature = list?.errors.join("\n") ?? "";
  useEffect(() => {
    setErrorsHidden(false);
  }, [errorSignature]);

  // 覆盖名单/坏关联/工作目录状态同理：内容变了就重新提示，问题解决了自然消失。
  // 排序后再拼：同一个目录的枚举顺序不保证稳定，顺序一变不该被当成「新问题」。
  const shadowedSignature = [...(list?.shadowed ?? [])].sort().join("\n");
  useEffect(() => {
    // 清单还没读到，不能把「空」当成「重复已经解决」，否则会把收起记录清掉，
    // 下一次数据到了提示又冒出来。
    if (!list) return;
    if (!shadowedSignature) {
      try {
        localStorage.removeItem(SHADOWED_DISMISSED_KEY);
      } catch {
        // 存储不可用就当没记过。
      }
      setShadowedHidden(false);
      return;
    }
    let dismissed = false;
    try {
      dismissed = localStorage.getItem(SHADOWED_DISMISSED_KEY) === shadowedSignature;
    } catch {
      dismissed = false;
    }
    setShadowedHidden(dismissed);
  }, [list, shadowedSignature]);
  const inactiveSignature =
    list?.inactiveLinks
      .map((l) => `${l.extensionId}@${l.path}:${l.reason}`)
      .join("\n") ?? "";
  useEffect(() => {
    setInactiveHidden(false);
  }, [inactiveSignature]);
  const workspaceReady = list?.workspaceReady ?? true;
  useEffect(() => {
    setWorkspaceHintHidden(false);
  }, [workspaceReady]);

  // 新增菜单是 fixed 的：面板一滚它就悬在原地，所以滚动/改窗口大小/Esc 都关掉。
  useEffect(() => {
    if (!sectionAddAnchor) return;
    const close = () => setSectionAddAnchor(null);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    window.addEventListener("keydown", onKey);
    window.addEventListener("resize", close);
    window.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("resize", close);
      window.removeEventListener("scroll", close, true);
    };
  }, [sectionAddAnchor]);

  // 模块 `···` 菜单点别处收回；和项目列表一样点别的 `···` 时不在这里关，
  // 由那个按钮自己的 onClick 换成新菜单。
  useEffect(() => {
    if (!moduleMenu) return;
    function onDown(e: MouseEvent) {
      if ((e.target as HTMLElement).closest("[data-module-menu]")) return;
      setModuleMenu(null);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [moduleMenu]);

  // fixed 浮层不会跟着列表滚，滚动、改窗口大小或 Esc 都关掉。
  useEffect(() => {
    if (!moduleMenu) return;
    const close = () => setModuleMenu(null);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    window.addEventListener("keydown", onKey);
    window.addEventListener("resize", close);
    document.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("resize", close);
      document.removeEventListener("scroll", close, true);
    };
  }, [moduleMenu]);

  /**
   * 收起的「开元工具/自建工具」大分类；默认全部收起（用户 2026-10-31 定的）。
   * 展开的模块默认也全部收起，和左侧项目列表一致。
   *
   * 这两样存在模块作用域、不走 localStorage：面板每次关掉都会被卸载，组件
   * 自己的 state 跟着丢，关掉再打开就回到默认了。放到模块作用域之后，同一
   * 次运行里开关面板都记得；真正退出程序（进程结束、webview 重载）自然回到
   * 默认，下次启动不会带着上次的展开状态。
   */
  const [collapsedSections, setCollapsedSections] = useRunState<string[]>(
    "collapsedSections",
    () => [...DEFAULT_COLLAPSED_SECTIONS],
  );
  const [expandedModules, setExpandedModules] = useRunState<string[]>(
    "expandedModules",
    () => [],
  );

  function toggleModule(id: string) {
    setExpandedModules((v) => (v.includes(id) ? v.filter((x) => x !== id) : [...v, id]));
  }

  function expandModule(id: string) {
    setExpandedModules((v) => (v.includes(id) ? v : [...v, id]));
  }

  function toggleSection(key: string) {
    setCollapsedSections((v) => (v.includes(key) ? v.filter((x) => x !== key) : [...v, key]));
  }

  function expandSection(key: string) {
    setCollapsedSections((v) => (v.includes(key) ? v.filter((x) => x !== key) : v));
  }

  /** 改搜索词时把行内编辑都收掉：被筛掉的模块不该留着输入框或确认条。 */
  function changeSearch(value: string) {
    setSearch(value);
    setRenamingModule(null);
    setNewModuleOpen(false);
    setNewModuleDraft("");
    setSectionAddAnchor(null);
    setModuleMenu(null);
    setConfirmModule(null);
    setConfirmRemovePkg(null);
    setConfirmRemove(null);
  }

  const tools = useMemo(
    () => (list?.packages ?? []).filter((p) => p.kind === "tool"),
    [list],
  );
  const plugins = useMemo(
    () => (list?.packages ?? []).filter((p) => p.kind === "plugin"),
    [list],
  );
  const allModules = useMemo(() => list?.modules ?? [], [list]);
  const tabKind: ExtensionKind = tab === "tools" ? "tool" : "plugin";
  const tabModules = useMemo(
    () => allModules.filter((m) => m.kind === tabKind),
    [allModules, tabKind],
  );

  const rows = tab === "tools" ? tools : plugins;
  const label = tabKind === "tool" ? "工具" : "插件";
  const sectionTitle = tabKind === "tool" ? "开元工具" : "开元插件";
  const userSectionTitle = tabKind === "tool" ? "自建工具" : "自建插件";
  const builtInSectionKey = `${tabKind}-builtin`;
  const userSectionKey = `${tabKind}-user`;

  const builtInModules = tabModules.filter((m) => m.builtIn);
  const builtInModuleIds = new Set(builtInModules.map((m) => m.id));
  /**
   * 不在任何内置模块里的内置扩展：按同一套层级规则，它们也画在二级上。
   * 现在的内置包都声明了模块，这里是结构上的对齐——以后有直接放的内置包
   * 也不会在面板里消失。内置条目只读，不参与排序。
   */
  const builtInRoot = rows.filter(
    (p) => p.builtIn && !p.moduleIds.some((id) => builtInModuleIds.has(id)),
  );
  /** 「未分类」不画出来：它的成员直接显示成二级上的工具/插件。 */
  const defaultModuleId =
    tabModules.find((m) => m.isDefault)?.id ??
    (tabKind === "tool" ? "default-custom-tool" : "default-custom-plugin");
  const userModules = tabModules.filter(
    (m) => !m.builtIn && !m.isDefault && m.id !== defaultModuleId,
  );
  const userModuleById = new Map(userModules.map((m) => [m.id, m]));

  /**
   * 二级条目：模块和直接挂在分类下的扩展混在一条顺序里。
   *
   * 顺序以后端 `list.level2` 为准。万一里面漏了条目（老数据、刚加载一半），
   * 按自然顺序补在末尾——宁可顺序旧一点，也别让东西凭空消失。
   */
  const level2Items: Level2Item[] = [];
  {
    const seen = new Set<string>();
    const order =
      (list?.level2 ?? []).find((x) => x.kind === tabKind)?.entries ?? [];
    for (const e of order) {
      const token = `${e.entryKind}:${e.id}`;
      if (seen.has(token)) continue;
      if (e.entryKind === "module") {
        const module = userModuleById.get(e.id);
        if (!module) continue;
        seen.add(token);
        level2Items.push({ entryKind: "module", id: e.id, module });
      } else {
        const pkg = rows.find(
          (p) => p.id === e.id && p.moduleIds.includes(defaultModuleId),
        );
        if (!pkg) continue;
        seen.add(token);
        level2Items.push({ entryKind: "extension", id: e.id, pkg });
      }
    }
    for (const module of userModules) {
      const token = `module:${module.id}`;
      if (seen.has(token)) continue;
      seen.add(token);
      level2Items.push({ entryKind: "module", id: module.id, module });
    }
    for (const pkg of rows) {
      const token = `extension:${pkg.id}`;
      if (seen.has(token) || pkg.builtIn) continue;
      if (!pkg.moduleIds.includes(defaultModuleId)) continue;
      seen.add(token);
      level2Items.push({ entryKind: "extension", id: pkg.id, pkg });
    }
  }

  /**
   * 一个模块里卡片的显示顺序：以后端返回的有序 `members` 为准（发现顺序叠上
   * 用户手动拖出来的顺序），列表里还没有的新包按发现顺序补在后面。
   */
  function orderedMembers(module: ExtensionModuleInfo): ExtensionInfo[] {
    const byId = new Map(
      rows
        .filter((p) => p.moduleIds.includes(module.id))
        .map((p) => [p.id, p]),
    );
    const out: ExtensionInfo[] = [];
    for (const id of module.members ?? []) {
      const p = byId.get(id);
      if (p) {
        out.push(p);
        byId.delete(id);
      }
    }
    for (const p of byId.values()) out.push(p);
    return out;
  }

  const query = search.trim();
  const q = query.toLowerCase();
  const searching = q.length > 0;
  /** 模块名或模块里任一成员命中都算这个模块命中。 */
  function moduleMatched(m: ExtensionModuleInfo): boolean {
    if (!searching) return true;
    if (m.name.toLowerCase().includes(q)) return true;
    return rows.some(
      (p) => p.moduleIds.includes(m.id) && p.name.toLowerCase().includes(q),
    );
  }
  /** 二级条目命中：模块看名字和成员，直接放的扩展只看自己的名字。 */
  function entryMatched(item: Level2Item): boolean {
    if (!searching) return true;
    if (item.entryKind === "module") return moduleMatched(item.module);
    return item.pkg.name.toLowerCase().includes(q);
  }
  const matchedBuiltIn = builtInModules.filter(moduleMatched);
  const matchedBuiltInRoot = builtInRoot.filter(
    (p) => !searching || p.name.toLowerCase().includes(q),
  );
  const matchedUser = level2Items.filter(entryMatched);
  const noMatches =
    searching &&
    matchedBuiltIn.length + matchedBuiltInRoot.length + matchedUser.length === 0;

  async function run(fn: () => Promise<void>) {
    setBusy(true);
    setError(null);
    try {
      await fn();
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  /** 提交模块改名。名字没变或为空就只收起输入框。 */
  function commitModuleRename(module: ExtensionModuleInfo, raw: string) {
    if (renameCancelled.current) {
      renameCancelled.current = false;
      return;
    }
    setRenamingModule(null);
    const name = raw.trim();
    if (!name || name === module.name) return;
    void run(async () => {
      await onRenameModule(module.id, name);
      setNotice(`模块已改名为「${name}」。标题栏里已经放下的快照不会跟着变。`);
    });
  }

  async function createModule() {
    const name = newModuleDraft.trim();
    if (!name) return;
    await run(async () => {
      const module = await onCreateModule(tabKind, name);
      setNewModuleOpen(false);
      setNewModuleDraft("");
      expandSection(userSectionKey);
      expandModule(module.id);
      setNotice(
        `已新建${label}模块「${module.name}」。用模块行的 ··· → 添加${label}放进${label}，或者把${label}拖进去。`,
      );
    });
  }

  function openModuleMenu(id: string, e: React.MouseEvent<HTMLButtonElement>) {
    e.stopPropagation();
    if (moduleMenu?.id === id) {
      setModuleMenu(null);
      return;
    }
    const rect = e.currentTarget.getBoundingClientRect();
    setModuleMenu({
      id,
      top: rect.bottom + 4,
      right: window.innerWidth - rect.right,
    });
  }

  /** 从模块里直接添加一个新包，加完就放进这个模块。 */
  async function pickAndAddToModule(module: ExtensionModuleInfo) {
    if (busy) return;
    setError(null);
    setNotice(null);
    try {
      const picked = await open({
        directory: true,
        title: "选择扩展包目录（包含 extension.json 的那一层）",
      });
      if (typeof picked !== "string") return;
      // 搜索中加包：先清掉筛选，否则刚加进来的条目可能不在结果里，看起来像没成功。
      if (searching) changeSearch("");
      await run(async () => {
        const info = await onAddPackage(picked);
        // 用户在看命令的确认框里点了取消：什么都没装，别提示「已添加」。
        if (!info) return;
        const shadow =
          info.shadows.length > 0
            ? ` 同 id 的 ${info.shadows.join("、")} 会被覆盖。`
            : "";
        if (info.mcp) {
          // MCP 插件由安装流程钉进「MCP（自建）」，不能也不该再放进刚点的
          // 模块——后端会拒绝，这一步直接跳过。
          setTab("plugins");
          expandSection(userSectionKey);
          const locked = list?.modules.find((m) => m.kind === "plugin" && m.locked);
          if (locked) expandModule(locked.id);
          setNotice(
            `已添加 MCP 插件「${info.name}」，已固定在「自建插件 → MCP（自建）」里。打开它的开关即可使用。只记了路径，没有复制文件。${shadow}`,
          );
        } else if (info.kind === module.kind) {
          await onAddToModule(module.id, info.extensionId);
          expandSection(userSectionKey);
          expandModule(module.id);
          setNotice(
            `已添加${info.kind === "tool" ? "工具" : "插件"}「${info.name}」并放进「${module.name}」。只记了路径，没有复制文件。${shadow}`,
          );
        } else {
          // 包已经加进来了，但类型对不上模块。运行时已经把它放进了对应的
          // 默认模块（也就是分类下的二级条目）；切到对应页签，别让它像没加成功。
          setTab(info.kind === "tool" ? "tools" : "plugins");
          setNotice(
            `已添加${info.kind === "tool" ? "工具" : "插件"}「${info.name}」，直接放在了${
              info.kind === "tool" ? "「自建工具」" : "「自建插件」"
            }下。${shadow}`,
          );
        }
      });
    } catch (e) {
      setError(errText(e));
    }
  }

  /**
   * 固定 MCP 模块的「＋」：只收声明了 `mcp` 块的插件。
   *
   * 先只读解析一次，非 MCP 插件直接挡掉、不登记；确认是 MCP 插件后走普通装包
   * 流程，加载/安装会把它自动钉进这个模块，所以不需要再手动加成员。
   */
  async function pickAndAddMcpPlugin() {
    if (busy) return;
    setError(null);
    setNotice(null);
    try {
      const picked = await open({
        directory: true,
        title: "选择 MCP 插件包目录（包含 extension.json 的那一层）",
      });
      if (typeof picked !== "string") return;
      const inspection = await onInspectPackage(picked);
      if (!inspection.mcp) {
        setNotice(
          `「${inspection.name}」没有声明 mcp 块，不是本地 MCP 插件，没有添加。普通插件请点分类行上的「＋」。`,
        );
        return;
      }
      if (searching) changeSearch("");
      await run(async () => {
        const info = await onAddPackage(picked);
        // 用户在看命令的确认框里点了取消：什么都没装，别提示「已添加」。
        if (!info || !info.mcp) return;
        const shadow =
          info.shadows.length > 0
            ? ` 同 id 的 ${info.shadows.join("、")} 会被覆盖。`
            : "";
        setTab("plugins");
        expandSection(userSectionKey);
        const locked = list?.modules.find((m) => m.kind === "plugin" && m.locked);
        if (locked) expandModule(locked.id);
        setNotice(
          `已添加 MCP 插件「${info.name}」，已固定在「自建插件 → MCP（自建）」里。打开它的开关即可使用。只记了路径，没有复制文件。${shadow}`,
        );
      });
    } catch (e) {
      setError(errText(e));
    }
  }

  /**
   * 从「自建工具/自建插件」大区直接添加一个包：不放进任何模块，就是二级
   * 上的一个工具/插件。后端的默认模块会收下它，面板把它画成二级条目。
   */
  async function pickAndAddToRoot() {
    if (busy) return;
    setError(null);
    setNotice(null);
    try {
      const picked = await open({
        directory: true,
        title: "选择扩展包目录（包含 extension.json 的那一层）",
      });
      if (typeof picked !== "string") return;
      // 搜索中加包：先清掉筛选，否则刚加进来的条目可能不在结果里。
      if (searching) changeSearch("");
      await run(async () => {
        const info = await onAddPackage(picked);
        // 用户在看命令的确认框里点了取消：什么都没装，别提示「已添加」。
        if (!info) return;
        const shadow =
          info.shadows.length > 0
            ? ` 同 id 的 ${info.shadows.join("、")} 会被覆盖。`
            : "";
        if (info.mcp) {
          setTab("plugins");
          expandSection(userSectionKey);
          const locked = list?.modules.find((m) => m.kind === "plugin" && m.locked);
          if (locked) expandModule(locked.id);
          setNotice(
            `已添加 MCP 插件「${info.name}」，已固定在「自建插件 → MCP（自建）」里。打开它的开关即可使用。只记了路径，没有复制文件。${shadow}`,
          );
        } else if (info.kind === tabKind) {
          expandSection(userSectionKey);
          setNotice(
            `已添加${label}「${info.name}」。没有归入模块的会直接显示在「${userSectionTitle}」下；只记了路径，没有复制文件。${shadow}`,
          );
        } else {
          setTab(info.kind === "tool" ? "tools" : "plugins");
          setNotice(
            `已添加${info.kind === "tool" ? "工具" : "插件"}「${info.name}」，直接放在了${
              info.kind === "tool" ? "「自建工具」" : "「自建插件」"
            }下。${shadow}`,
          );
        }
      });
    } catch (e) {
      setError(errText(e));
    }
  }

  /** 把扩展挪进一个模块（三级）。来源可以是别的模块，也可以是分类下。 */
  async function moveToModule(
    p: ExtensionInfo,
    fromModuleId: string,
    target: ExtensionModuleInfo,
    index: number | null = null,
  ) {
    if (fromModuleId === target.id) return;
    if (p.kind !== target.kind) {
      setNotice(
        `${p.kind === "tool" ? "工具" : "插件"}不能放进${
          target.kind === "tool" ? "工具" : "插件"
        }模块。`,
      );
      return;
    }
    if (p.builtIn) {
      setNotice("开元工具和插件的模块归属固定，不能移动。");
      return;
    }
    await run(async () => {
      await onMoveToModule(p.id, fromModuleId, target.id, index);
      expandSection(userSectionKey);
      expandModule(target.id);
      setNotice(`已把「${p.name}」移到「${target.name}」。`);
    });
  }

  /** 同一个模块里拖卡片：按当前显示顺序算出新顺序并保存。 */
  function reorderModuleMembers(
    module: ExtensionModuleInfo,
    extensionId: string,
    insertIndex: number,
  ) {
    const ids = orderedMembers(module).map((p) => p.id);
    const from = ids.indexOf(extensionId);
    if (from < 0) return;
    const without = ids.filter((_, i) => i !== from);
    let at = insertIndex;
    if (from < insertIndex) at -= 1;
    at = Math.max(0, Math.min(at, without.length));
    without.splice(at, 0, extensionId);
    if (without.every((id, i) => id === ids[i])) return;
    void run(async () => {
      await onReorderModuleMembers(module.id, without);
    });
  }

  /**
   * 把某个二级条目挪到 `insertIndex`，返回整条新顺序。
   *
   * DOM 里量出来的是「插到当前列表第几个之前」；被拖的条目本身如果已经在
   * 列表里，先摘掉再插，落点在它后面时要减一，否则会多跨一格。
   */
  function reorderTo(
    entryKind: "module" | "extension",
    id: string,
    insertIndex: number,
  ): Level2EntryRef[] {
    const base: Level2EntryRef[] = level2Items.map((item) => ({
      entryKind: item.entryKind,
      id: item.id,
    }));
    const from = base.findIndex((e) => e.entryKind === entryKind && e.id === id);
    const without = from >= 0 ? base.filter((_, i) => i !== from) : [...base];
    let at = insertIndex;
    if (from >= 0 && from < insertIndex) at -= 1;
    at = Math.max(0, Math.min(at, without.length));
    without.splice(at, 0, { entryKind, id });
    return without;
  }

  /** 二级排序（模块和直接放的扩展共用一条顺序）。 */
  function reorderLevel2(
    entryKind: "module" | "extension",
    id: string,
    insertIndex: number,
  ) {
    void run(async () => {
      await onReorderLevel2(tabKind, reorderTo(entryKind, id, insertIndex));
    });
  }

  const rowBtnBase =
    "h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-40";
  const rowBtn = `flex ${rowBtnBase}`;
  const smallBtn =
    "flex shrink-0 cursor-pointer items-center gap-1 rounded border border-line px-2 py-0.5 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50";

  /**
   * 跟指针的公共部分。移动超过 4px 才算拖拽，单纯点按/双击不受影响。
   * `allow` 决定这次拖拽能落到哪些地方，`onDrop` 在松手时拿到落点。
   */
  function trackDrag(
    e: React.PointerEvent,
    session: DragSession,
    allow: { module: boolean; member: boolean; l2: boolean; titlebar: boolean },
    onDrop: (target: DropTarget) => void,
  ) {
    if (e.button !== 0 || dragCleanup.current) return;
    // 卡片/模块行里的开关、详情、删除等按钮自己处理点击，不从它们开始拖。
    if ((e.target as HTMLElement).closest("button, input, select, textarea, a")) return;
    if (!allow.module && !allow.member && !allow.l2 && !allow.titlebar) return;

    const startX = e.clientX;
    const startY = e.clientY;
    let started = false;
    // 从按下就开始屏蔽整页文字选区：浏览器在移动超过 4px 前就可能开始选字，
    // 而且面板 .panel-in 的 user-select: text 会盖掉 body 上的内联样式。
    document.body.classList.add("kivai-dragging");

    function targetAt(x: number, y: number): DropTarget | null {
      const el = document.elementFromPoint(x, y);
      if (!el) return null;
      if (allow.titlebar && el.closest("[data-kivai-titlebar]")) {
        return { kind: "titlebar", index: titlebarInsertIndex(x) };
      }
      if (allow.member) {
        const list = el.closest<HTMLElement>("[data-kivai-member-list]");
        if (list?.dataset.kivaiMemberList) {
          const mod = list.closest<HTMLElement>("[data-kivai-module]");
          const moduleId = mod?.dataset.kivaiModule;
          // 只有自建、可编辑的模块才能改成员顺序/往里面插位置。
          if (moduleId && userModuleById.has(moduleId)) {
            return {
              kind: "member",
              moduleId,
              index: memberInsertIndex(list, y),
            };
          }
        }
      }
      if (allow.module) {
        const mod = el.closest<HTMLElement>("[data-kivai-module]");
        if (mod?.dataset.kivaiModule) {
          // 模块卡片的上下边各留一小条：落在那里算「插到这个模块前后」，
          // 落在中间才算「放进这个模块」。否则想排序就只能瞄准几像素的缝。
          const r = mod.getBoundingClientRect();
          const edge = Math.min(12, r.height / 5);
          const nearEdge = y < r.top + edge || y > r.bottom - edge;
          if (!(allow.l2 && nearEdge)) {
            return { kind: "module", moduleId: mod.dataset.kivaiModule };
          }
        }
      }
      if (allow.l2) {
        const section = el.closest<HTMLElement>("[data-kivai-l2-section]");
        if (section) return { kind: "l2", index: l2InsertIndex(section, y) };
      }
      return null;
    }

    function hover(x: number, y: number) {
      const target = targetAt(x, y);
      let moduleId: string | null = null;
      let l2: number | null = null;
      let member: { moduleId: string; index: number } | null = null;
      if (target?.kind === "member") {
        member = { moduleId: target.moduleId, index: target.index };
        if (target.moduleId !== session.fromModuleId) moduleId = target.moduleId;
      } else if (
        target?.kind === "module" &&
        target.moduleId !== session.fromModuleId
      ) {
        moduleId = target.moduleId;
      } else if (target?.kind === "l2") {
        l2 = target.index;
      }
      setDropOn(moduleId);
      setDropL2(l2);
      setDropMember(member);
      emitTitlebarDrop(target?.kind === "titlebar" ? target.index : null);
    }

    function stop() {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", stop);
      dragCleanup.current = null;
      document.body.classList.remove("kivai-dragging");
      setDrag(null);
      setDropOn(null);
      setDropL2(null);
      setDropMember(null);
      emitTitlebarDrop(null);
    }

    function onMove(ev: PointerEvent) {
      if (!started) {
        if (Math.hypot(ev.clientX - startX, ev.clientY - startY) < 4) return;
        started = true;
        // 按下前已经存在的选区也清掉，拖拽时整页不保留高亮。
        window.getSelection()?.removeAllRanges();
      }
      session.x = ev.clientX;
      session.y = ev.clientY;
      setDrag({ ...session });
      hover(ev.clientX, ev.clientY);
    }

    function onUp(ev: PointerEvent) {
      const target = targetAt(ev.clientX, ev.clientY);
      stop();
      if (!started) return;
      suppressUntil.current = performance.now() + 300;
      if (target) onDrop(target);
    }

    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", stop);
    dragCleanup.current = stop;
  }

  /**
   * 从工具/插件卡片开始拖。
   *
   * `from.moduleId` 是它现在所在的模块（直接挂在用户分类下的是默认模块，
   * 内置分类下直接放的包没有模块，为 `null`）；`from.movable` 决定能不能改
   * 归属——内置扩展不能，但内置工具仍可拖到标题栏加引用。
   */
  function beginDragExtension(
    e: React.PointerEvent,
    p: ExtensionInfo,
    from: { moduleId: string | null; movable: boolean },
  ) {
    const canMove = !p.builtIn && from.movable;
    const canTitlebar = p.kind === "tool";
    if (!canMove && !canTitlebar) return;
    const fromModuleId = from.moduleId;
    trackDrag(
      e,
      {
        entry: "extension",
        id: p.id,
        name: p.name,
        icon: p.iconDataUrl,
        kind: p.kind,
        fromModuleId,
        builtIn: p.builtIn,
        x: e.clientX,
        y: e.clientY,
      },
      // 搜索时列表是过滤过的，落点对不上全量顺序，不开放二级排序/回二级。
      {
        module: canMove,
        member: canMove && !searching,
        l2: canMove && !searching,
        titlebar: canTitlebar,
      },
      (target) => {
        if (target.kind === "titlebar") {
          if (p.kind !== "tool") return;
          void onDropOnTitlebar(p.id, target.index).catch((err) =>
            setError(errText(err)),
          );
          return;
        }
        if (target.kind === "member") {
          const mod = userModuleById.get(target.moduleId);
          if (!mod || !fromModuleId) return;
          if (fromModuleId === target.moduleId) {
            reorderModuleMembers(mod, p.id, target.index);
            return;
          }
          void moveToModule(p, fromModuleId, mod, target.index);
          return;
        }
        if (target.kind === "module") {
          const mod = userModuleById.get(target.moduleId);
          if (mod && fromModuleId) void moveToModule(p, fromModuleId, mod);
          return;
        }
        // 落回二级：分类下的工具只调位置；模块里的工具等于搬到分类下。
        if (!canMove || searching || !fromModuleId) return;
        if (fromModuleId === defaultModuleId) {
          reorderLevel2("extension", p.id, target.index);
          return;
        }
        void run(async () => {
          await onMoveToRoot(p.id, fromModuleId, target.index);
          expandSection(userSectionKey);
          setNotice(`已把「${p.name}」放到「${userSectionTitle}」下。`);
        });
      },
    );
  }

  /**
   * 拖模块行：在二级里排序，或者拖到标题栏加一份快照引用；模块不能塞进模块。
   * 搜索时不开放（排序落点对不上被过滤过的列表）。
   *
   * 内置工具模块只开放「拖到标题栏」这一条路：它的顺序归发布方清单管，不能
   * 排序（用户 2026-10-27 定的）。内置插件模块没有窗口，标题栏不收。
   */
  function beginDragModule(e: React.PointerEvent, module: ExtensionModuleInfo) {
    if (searching) return;
    const canReorder = !module.builtIn;
    const canTitlebar = module.kind === "tool";
    if (!canReorder && !canTitlebar) return;
    trackDrag(
      e,
      {
        entry: "module",
        id: module.id,
        name: module.name,
        icon: null,
        kind: module.kind,
        fromModuleId: null,
        builtIn: module.builtIn,
        x: e.clientX,
        y: e.clientY,
      },
      // 插件没有窗口，标题栏也不收插件模块；工具模块可以放一份快照引用。
      { module: false, member: false, l2: canReorder, titlebar: canTitlebar },
      (target) => {
        if (target.kind === "titlebar") {
          void onDropModuleOnTitlebar(module.id, target.index).catch((err) =>
            setError(errText(err)),
          );
          return;
        }
        if (canReorder && target.kind === "l2") {
          reorderLevel2("module", module.id, target.index);
        }
      },
    );
  }

  /**
   * 一张工具/插件卡片。`from` 是它现在挂的位置；`root` 表示它就是二级上
   * 直接放的那一条（样式上略作区分）。
   */
  function renderCard(
    p: ExtensionInfo,
    from: { moduleId: string | null; movable: boolean },
    root = false,
  ) {
    const isTool = p.kind === "tool";
    const opensEmbedded = p.ui?.host === "embedded";
    // 内置扩展不能换模块，但那几个工具可以拖到标题栏加引用。
    // 插件没有窗口，标题栏不收；只有用户插件能拖到别的插件模块。
    const canMove = !p.builtIn && from.movable;
    const detail = detailId === p.id;
    // 详情打开时这张卡片不能拖：里面的文字要能正常选中，拖拽会抢走指针。
    const draggable = !detail && (canMove || isTool);

    return (
      <div
        key={p.id}
        onPointerDown={draggable ? (e) => beginDragExtension(e, p, from) : undefined}
        onDoubleClick={
          isTool
            ? () => {
                if (performance.now() < suppressUntil.current) return;
                void run(async () => {
                  await onOpenTool(p.id);
                });
              }
            : undefined
        }
        className={`group ext-no-select rounded-md px-2 py-1.5 transition-colors ${
          // 详情打开＝选中：底色比环境色深；普通悬停浅一档。字色始终不变。
          detail ? "bg-selected" : "hover:bg-hover"
        } ${isTool ? "cursor-pointer" : ""} ${
          draggable ? "active:cursor-grabbing" : ""
        }`}
        data-tip={
          isTool
            ? detail
              ? `双击${opensEmbedded ? "在主窗口打开（内嵌工具）" : "打开"}`
              : canMove
                ? root
                  ? `双击${opensEmbedded ? "在主窗口打开（内嵌工具）" : "打开"}；拖进模块可移动，拖到标题栏可加引用`
                  : `双击${opensEmbedded ? "在主窗口打开（内嵌工具）" : "打开"}；拖到其他模块可移动，拖到分类下可回到二级，拖到标题栏可加引用`
                : `双击${opensEmbedded ? "在主窗口打开（内嵌工具）" : "打开"}；拖到标题栏可加引用`
            : draggable
              ? root
                ? "拖进模块可移动"
                : "拖到其他插件模块或分类下可移动"
              : undefined
        }
      >
        <div className="flex min-w-0 items-center gap-1.5">
          <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-panel/80 ring-1 ring-line/70">
            <ExtensionGlyph icon={p.iconDataUrl} kind={p.kind} />
          </span>
          <span className="truncate text-[12.5px] font-medium text-ink">{p.name}</span>
          {p.policy && (
            <span
              className="shrink-0 rounded border border-accent/40 px-1 text-[10px] text-accent"
              data-tip="确认策略插件：它只决定哪几档确认不用再弹，放不掉任何一条能力边界。"
            >
              确认策略
            </span>
          )}
          {p.capability.needsApproval && (
            <span
              className="shrink-0 rounded border border-danger/40 px-1 text-[10px] text-danger"
              data-tip={
                p.capability.manifestChanged
                  ? "清单改过了，旧授权已作废；双击卡片先重新授权。"
                  : "这个扩展还一次都没被授权过；双击卡片或打开开关会先弹能力对话框。"
              }
            >
              待授权
            </span>
          )}
          <span className="min-w-0 flex-1" />
          {/* 详情平时只占位不显眼（避免开关位置跟着悬停跳动），鼠标移入卡片
              或焦点在卡片里时出现；详情打开着时保持可见，方便再点一下收起。 */}
          <button
            onClick={(e) => {
              e.stopPropagation();
              setDetailId(detail ? null : p.id);
            }}
            onDoubleClick={(e) => e.stopPropagation()}
            className={`${rowBtn} transition-opacity ${
              detail
                ? "opacity-100"
                : "opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
            }`}
            data-tip="详情：介绍和运行状态"
            aria-label="详情"
            aria-expanded={detail}
          >
            <InfoIcon className="h-3.5 w-3.5" />
          </button>
          {!isTool && (
            <Toggle
              on={p.enabled}
              disabled={busy}
              onChange={(on) => {
                setError(null);
                // 待授权时开关就是关的（后端会把「开着没授权」落成关）。
                // 要打开它，必须先让用户点头：这一路不直接调开关，先送到
                // 能力/策略授权框，「保存并启用」那一步才真正打开。
                if (on && p.capability.needsApproval) {
                  onEditCapability(p.id);
                  return;
                }
                if (on && p.policy?.needsApproval) {
                  onEditPolicy(p.id);
                  return;
                }
                void run(async () => {
                  // `false` = 没动开关（转去弹确认/授权框，或用户取消了）。
                  // 这时**不能**提示「已打开」——以前这里无条件说成功，
                  // 用户取消后界面看起来像开上了。
                  const changed = await onTogglePlugin(p.id, on);
                  if (!changed) return;
                  setNotice(
                    p.id === "kivai_agent_relay"
                      ? on
                        ? `「${p.name}」已打开。本机其他 Agent 现在可以通过回环地址来领任务。`
                        : `「${p.name}」已关闭。端口不再应答，没投递的结果已作废。`
                      : p.policy
                      ? on
                        ? `「${p.name}」已打开。它放行的范围现在开始生效。`
                        : `「${p.name}」已关闭。它放行的确认重新弹出来。`
                      : p.mcp
                      ? on
                        ? `「${p.name}」已打开。深度AI 的下一轮会启动它声明的本地服务器。`
                        : `「${p.name}」已关闭。下一轮不再启动这个本地服务器。`
                      : on
                        ? `「${p.name}」已打开。它的动作会在深度AI 开着时进入工具表。`
                        : `「${p.name}」已关闭。它的动作不再给模型。`,
                  );
                });
              }}
            />
          )}
        </div>

        {detail && (
          <div
            className="selectable mt-1.5 border-t border-line/60 pt-1.5 text-[11px] leading-relaxed text-muted"
            onDoubleClick={(e) => e.stopPropagation()}
          >
            <div className="selectable whitespace-pre-wrap break-words">
              {p.description}
              {!p.builtIn && (
                <button
                  onClick={(e) => {
                    e.stopPropagation();
                    setConfirmRemovePkg(p);
                  }}
                  onDoubleClick={(e) => e.stopPropagation()}
                  disabled={busy}
                  // 和记忆面板、产出面板的删除图标同色：平时灰色，悬停带底并变危险红。
                  // `align-middle` 让图标中心和旁边说明文字的中线对齐。
                  className="ml-0.5 inline-flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded align-middle text-muted hover:bg-hover hover:text-danger disabled:cursor-not-allowed disabled:opacity-40"
                  data-tip={`从扩展面板移除这个${isTool ? "工具" : "插件"}；不删磁盘文件`}
                  aria-label={`移除${isTool ? "工具" : "插件"}`}
                >
                  <TrashIcon className="h-3.5 w-3.5" />
                </button>
              )}
            </div>
            {p.id === "kivai_agent_relay" && <RelayDetail enabled={p.enabled} />}
            <div className="mt-1">
              <span className="text-ink">运行状态：</span>
              {isTool
                ? p.windowOpen
                  ? p.ui?.host === "embedded"
                    ? "运行中（主窗口内）"
                    : "窗口已打开"
                  : `未运行（双击卡片${
                      p.ui?.host === "embedded" ? "在内嵌视图" : ""
                    }打开）`
                : p.enabled
                  ? "已启用"
                  : "已停用"}
            </div>
            <div className="mt-1">
              <span className="text-ink">能力：</span>
              {p.capability.needsApproval
                ? p.capability.manifestChanged
                  ? "清单改过了，旧授权已作废，待重新授权"
                  : "待授权"
                : p.capability.granted.length === 0
                  ? "没有需要单独授权的能力"
                  : `已授予 ${p.capability.granted.length} 项（${p.capability.requested
                      .filter((c) => p.capability.granted.includes(c.id))
                      .map((c) => c.title)
                      .join("、")}）`}
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  onEditCapability(p.id);
                }}
                onDoubleClick={(e) => e.stopPropagation()}
                className="ml-1 cursor-pointer underline hover:text-accent"
              >
                管理…
              </button>
            </div>
            {p.policy && (
              <div className="mt-1">
                <span className="text-ink">自动放行：</span>
                {p.policy.paused
                  ? "全局已暂停，全部不放行"
                  : p.policy.needsApproval
                    ? p.policy.manifestChanged
                      ? "清单改过了，授权已作废，待重新确认"
                      : "待授权"
                    : p.policy.active.length > 0
                      ? `生效 ${p.policy.active.length} 项（${p.policy.active.join("、")}）`
                      : p.enabled
                        ? "已授权，但一项都没到生效状态"
                        : "已授权，插件停用中，不放行"}
                <button
                  onClick={(e) => {
                    e.stopPropagation();
                    onEditPolicy(p.id);
                  }}
                  onDoubleClick={(e) => e.stopPropagation()}
                  className="ml-1 cursor-pointer underline hover:text-accent"
                >
                  调整…
                </button>
              </div>
            )}
            {p.inTitlebar && isTool && <div className="mt-0.5">已放到标题栏。</div>}
            {!p.builtIn && (
              <div className="mt-1 truncate font-mono text-[10px]" data-tip={p.path}>
                {p.path}
              </div>
            )}
            <ActionList
              actions={p.actions}
              onToggleModel={(actionId, on) =>
                onToggleAction(p.id, actionId, on)
              }
            />
          </div>
        )}
      </div>
    );
  }

  /** 模块内卡片拖拽时画插入线：落在哪张卡片前就画在它的上沿。 */
  function memberDropStyle(moduleId: string, index: number, count: number) {
    if (dropMember?.moduleId !== moduleId) return undefined;
    if (dropMember.index === index) {
      return { boxShadow: "inset 0 2px 0 var(--c-accent)" };
    }
    if (index === count - 1 && dropMember.index >= count) {
      return { boxShadow: "inset 0 -2px 0 var(--c-accent)" };
    }
    return undefined;
  }

  function renderModuleSection(module: ExtensionModuleInfo) {
    if (!moduleMatched(module)) return null;
    const members = orderedMembers(module);
    // 搜索只命中成员时，只留下命中的成员；命中模块名时整个模块都展开显示。
    const moduleHit = searching && module.name.toLowerCase().includes(q);
    const shownMembers =
      searching && !moduleHit
        ? members.filter((p) => p.name.toLowerCase().includes(q))
        : members;
    // 固定模块（「MCP（自建）」）只读：不能改名/删除，也不能手动挑已有包塞进来；
    // 它的「更多操作」里只有「添加 MCP 插件」这一项，走装包流程，只收声明了
    // mcp 块的插件，装完由加载流程自动钉进来。里面的卡片钉死，不能拖出去。
    const canEdit = !module.builtIn && !module.locked;
    const mlabel = module.kind === "tool" ? "工具" : "插件";
    const canMenu = canEdit || (module.locked && !searching);
    // 内置工具模块不能改名/排序，但可以整块拖到标题栏加引用。
    const canDragToTitlebar = module.builtIn && module.kind === "tool";
    const canDrag = !searching && (canEdit || canDragToTitlebar);
    const hovering = dropOn === module.id;
    // 搜索时一律展开，否则命中的成员还藏在收起的模块里，等于没搜到。
    const open = searching || expandedModules.includes(module.id);

    return (
      <div
        key={module.id}
        data-kivai-module={canEdit ? module.id : undefined}
        className={`ext-no-select transition-colors ${hovering ? "bg-accent-soft/40" : ""}`}
      >
        {/* 悬停只换底色、不改字色（用户 2026-10-29 统一悬停/选中样式）。
            工具和插件两个页签共用这一段，改一处两边一起生效。 */}
        <div
          onPointerDown={
            canDrag ? (e) => beginDragModule(e, module) : undefined
          }
          // 整行点击＝展开/收起（用户 2026-10-27 定的）。拖拽结束时浏览器还会
          // 补一次 click，`suppressUntil` 挡住它，免得拖完顺手把模块收起来。
          onClick={() => {
            if (searching || performance.now() < suppressUntil.current) return;
            toggleModule(module.id);
          }}
          onKeyDown={(e) => {
            if (searching || e.target !== e.currentTarget) return;
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              toggleModule(module.id);
            }
          }}
          role="button"
          tabIndex={0}
          aria-expanded={open}
          aria-label={`${open ? "收起" : "展开"}模块「${module.name}」`}
          className={`group flex flex-wrap items-center gap-1 px-2.5 py-2 transition-colors hover:bg-hover ${
            canDrag ? "cursor-grab active:cursor-grabbing" : "cursor-pointer"
          } ${open ? "border-b border-line/60" : ""}`}
          data-tip={
            canEdit && !searching
              ? module.kind === "tool"
                ? "点击展开/收起；拖动模块可调整它和其他二级条目的顺序，拖到标题栏可加一份引用"
                : "点击展开/收起；拖动模块可调整它和其他二级条目的顺序"
              : canDragToTitlebar && !searching
                ? "点击展开/收起；拖到标题栏可加一份引用"
                : undefined
          }
        >
          {canEdit && renamingModule?.id === module.id ? (
            <input
              autoFocus
              value={renamingModule.draft}
              onChange={(e) =>
                setRenamingModule({ id: module.id, draft: e.target.value })
              }
              onBlur={(e) => commitModuleRename(module, e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") e.currentTarget.blur();
                if (e.key === "Escape") {
                  renameCancelled.current = true;
                  setRenamingModule(null);
                }
              }}
              onClick={(e) => e.stopPropagation()}
              aria-label="模块名"
              className="min-w-0 flex-1 rounded bg-canvas px-1.5 py-0.5 text-[12px] outline-none ring-1 ring-accent"
            />
          ) : (
            <>
              <ModuleIcon className="h-3.5 w-3.5 shrink-0 text-muted" />
              <span className="min-w-0 truncate text-[12.5px] font-medium text-ink">
                {module.name}
              </span>
            </>
          )}
          {renamingModule?.id !== module.id && (
            <span className="min-w-0 flex-1" />
          )}
          {/* 模块的更多操作平时隐藏，鼠标移入模块行才出现（和项目列表的 `···`
              一样）；菜单打开时保持显示。 */}
          {canMenu && (
            <div
              data-module-menu={module.id}
              onClick={(e) => e.stopPropagation()}
              onPointerDown={(e) => e.stopPropagation()}
              onDoubleClick={(e) => e.stopPropagation()}
              className={`relative shrink-0 ${
                moduleMenu?.id === module.id ? "block" : "hidden group-hover:block"
              }`}
            >
              <button
                type="button"
                onClick={(e) => openModuleMenu(module.id, e)}
                className={`flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink ${
                  moduleMenu?.id === module.id ? "bg-selected text-ink" : ""
                }`}
                data-tip="更多操作"
                aria-label="更多操作"
                aria-expanded={moduleMenu?.id === module.id}
                aria-haspopup="menu"
              >
                <EllipsisIcon className="h-3.5 w-3.5" />
              </button>
              {moduleMenu?.id === module.id && (
                <PopMenu
                  label="更多操作"
                  onClose={() => setModuleMenu(null)}
                  className="fixed z-[81] w-44"
                  style={{ top: moduleMenu.top, right: moduleMenu.right }}
                >
                  {canEdit ? (
                    <>
                      <PopMenuItem
                        icon={<PencilIcon className="h-3.5 w-3.5" />}
                        onClick={() => {
                          setModuleMenu(null);
                          renameCancelled.current = false;
                          setRenamingModule({ id: module.id, draft: module.name });
                        }}
                        disabled={busy}
                      >
                        重命名
                      </PopMenuItem>
                      <PopMenuItem
                        icon={<PlusIcon className="h-3.5 w-3.5" />}
                        onClick={() => {
                          setModuleMenu(null);
                          void pickAndAddToModule(module);
                        }}
                        disabled={busy}
                      >
                        添加{mlabel}
                      </PopMenuItem>
                      <PopMenuItem
                        danger
                        icon={<TrashIcon className="h-3.5 w-3.5" />}
                        onClick={() => {
                          setModuleMenu(null);
                          setConfirmModule(module);
                        }}
                        disabled={busy}
                      >
                        移除模块
                      </PopMenuItem>
                    </>
                  ) : (
                    <PopMenuItem
                      icon={<PlusIcon className="h-3.5 w-3.5" />}
                      onClick={() => {
                        setModuleMenu(null);
                        void pickAndAddMcpPlugin();
                      }}
                      disabled={busy}
                      title="只收声明了 mcp 块的插件包"
                    >
                      添加 MCP 插件
                    </PopMenuItem>
                  )}
                </PopMenu>
              )}
            </div>
          )}
        </div>

        {open && (
          <>
            <div
              className="px-1.5 py-1.5"
              data-kivai-member-list={
                shownMembers.length > 0 ? module.id : undefined
              }
            >
              {shownMembers.length === 0 ? (
                <div className="px-1 py-1 text-[11px] leading-relaxed text-muted">
                  {module.locked
                    ? "还没有本地 MCP 插件。点模块行的 ··· → 添加 MCP 插件，或装一个声明了 mcp 块、actions 为空的插件包，它会自动钉在这里。"
                    : canEdit
                      ? `还没有${mlabel}。点模块行的 ··· → 添加${mlabel}。`
                      : `这个开元模块里还没有${mlabel}。`}
                </div>
              ) : (
                shownMembers.map((p, i) => (
                  <div
                    key={p.id}
                    data-kivai-member=""
                    style={memberDropStyle(module.id, i, shownMembers.length)}
                  >
                    {renderCard(p, {
                      moduleId: module.id,
                      movable: !module.builtIn && !module.locked,
                    })}
                  </div>
                ))
              )}
            </div>
          </>
        )}
      </div>
    );
  }

  /** 二级卡片外框：模块和直接放的扩展看起来是同级条目，拖拽时画插入线。 */
  function renderLevel2Item(item: Level2Item, index: number, count: number) {
    const marker =
      dropL2 === null
        ? undefined
        : dropL2 === index
          ? { boxShadow: "inset 0 2px 0 var(--c-accent)" }
          : index === count - 1 && dropL2 >= count
            ? { boxShadow: "inset 0 -2px 0 var(--c-accent)" }
            : undefined;
    return (
      <div
        key={`${item.entryKind}:${item.id}`}
        data-kivai-l2=""
        style={marker}
        className={`overflow-hidden rounded-md border ${
          item.entryKind === "extension"
            ? "border-line/70 bg-panel/50"
            : "border-line/60 bg-panel/30"
        }`}
      >
        {item.entryKind === "module"
          ? renderModuleSection(item.module)
          : renderCard(
              item.pkg,
              { moduleId: defaultModuleId, movable: true },
              true,
            )}
      </div>
    );
  }

  function renderSection(
    builtIn: boolean,
    title: string,
    count: number,
    content: React.ReactNode,
  ) {
    const key = builtIn ? builtInSectionKey : userSectionKey;
    // 搜索时只保留有命中的分类，空分类连标题一起收掉，免得一屏「没有匹配」。
    if (searching && count === 0) return null;
    const open = searching || !collapsedSections.includes(key);

    return (
      <div
        key={key}
        className="mb-3 overflow-hidden rounded-lg border border-line bg-canvas/50"
      >
        <div
          // 整行点击＝展开/收起；搜索时分类强制展开，点它没有意义，所以不接。
          onClick={() => {
            if (!searching) toggleSection(key);
          }}
          onKeyDown={(e) => {
            if (searching || e.target !== e.currentTarget) return;
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              toggleSection(key);
            }
          }}
          role="button"
          tabIndex={0}
          aria-expanded={open}
          aria-label={`${open ? "收起" : "展开"}${title}`}
          className={`flex items-center gap-1.5 px-2.5 py-2 transition-colors ${
            searching ? "" : "cursor-pointer"
          } ${
            builtIn
              ? `bg-accent-soft/60 ${searching ? "" : "hover:bg-accent-soft/80"}`
              : `bg-accent-soft/40 ${searching ? "" : "hover:bg-accent-soft/60"}`
          } ${open ? "border-b border-line/60" : ""}`}
        >
          <span className="h-3.5 w-[3px] shrink-0 rounded-full bg-accent/80" />
          <span className="min-w-0 truncate text-[13px] font-semibold tracking-wide text-ink">
            {title}
          </span>
          {builtIn && (
            <span className="shrink-0 rounded border border-accent/30 px-1.5 text-[10px] leading-4 font-medium text-accent">
              内置
            </span>
          )}
          <span className="min-w-0 flex-1" />
          {!builtIn && (
            <button
              onClick={(e) => {
                e.stopPropagation();
                if (sectionAddAnchor) {
                  setSectionAddAnchor(null);
                  return;
                }
                // 搜索中先清掉搜索，否则刚加/刚建的条目可能不在结果里。
                changeSearch("");
                expandSection(userSectionKey);
                setNewModuleOpen(false);
                setNewModuleDraft("");
                const rect = e.currentTarget.getBoundingClientRect();
                const width = 176; // w-44
                const height = 78; // 两行 + 上下内边距
                const left = Math.max(
                  8,
                  Math.min(rect.right - width, window.innerWidth - width - 8),
                );
                const below = rect.bottom + 4;
                setSectionAddAnchor({
                  left,
                  top:
                    below + height > window.innerHeight
                      ? Math.max(8, rect.top - height - 4)
                      : below,
                });
              }}
              disabled={busy}
              className={`${rowBtn} ${sectionAddAnchor ? "bg-selected" : ""}`}
              data-tip="新增"
              aria-label="新增"
              aria-expanded={sectionAddAnchor !== null}
              aria-haspopup="menu"
            >
              <PlusIcon className="h-3.5 w-3.5" />
            </button>
          )}
        </div>

        {open && (
          <>
            {!builtIn && newModuleOpen && !searching && (
              <div className="flex flex-wrap items-center gap-1.5 border-b border-line/60 bg-accent-soft/30 px-2.5 py-2">
                <input
                  autoFocus
                  value={newModuleDraft}
                  onChange={(e) => setNewModuleDraft(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") void createModule();
                    if (e.key === "Escape") {
                      setNewModuleOpen(false);
                      setNewModuleDraft("");
                    }
                  }}
                  placeholder="模块名"
                  aria-label="模块名"
                  className="min-w-0 flex-1 rounded border border-line bg-panel px-1.5 py-1 text-[11.5px] outline-none focus:border-accent"
                />
                <button
                  onClick={() => void createModule()}
                  disabled={busy || !newModuleDraft.trim()}
                  className={smallBtn}
                >
                  创建
                </button>
                <button
                  onClick={() => {
                    setNewModuleOpen(false);
                    setNewModuleDraft("");
                  }}
                  disabled={busy}
                  className={smallBtn}
                >
                  取消
                </button>
              </div>
            )}

            {content}
          </>
        )}
      </div>
    );
  }

  /**
   * 「自建工具/自建插件」区：二级条目（模块和直接放的扩展）按同一条顺序画。
   * 新增入口收在区头的「＋」里（新增工具/插件、新增模块）；拖到列表末尾仍然
   * 由整个区容器接住，落点是最后一个条目之后。
   */
  function renderUserSection() {
    return renderSection(
      false,
      userSectionTitle,
      matchedUser.length,
      <div
        data-kivai-l2-section={userSectionKey}
        className="space-y-1 px-1.5 py-1.5"
      >
        {matchedUser.length === 0 && !newModuleOpen && !sectionAddAnchor && (
          <div className="px-1 py-1 text-[11px] leading-relaxed text-muted">
            还没有模块或{label}。点{userSectionTitle}行上的＋，可以新增{label}或新增模块。
          </div>
        )}
        {matchedUser.map((item, index) =>
          renderLevel2Item(item, index, matchedUser.length),
        )}
      </div>,
    );
  }

  return (
    <div
      ref={panelRef}
      style={{ width }}
      className="panel-in panel-edge flex shrink-0 flex-col bg-panel"
      // 和左栏一样是「面板级」一级区域：换外观后要按同一层浓度上色，
      // 否则整块不透明地把背景图挡住（用户 2026-11-06）。
      data-surface="panel"
    >
      <PanelHeader
        title="扩展"
        helpLabel="扩展说明"
        onHelp={() => setHelpOpen(true)}
        onClose={onClose}
      />

      {/* 页签做成分段控件，和下面搜索框一起构成固定的顶部操作区。 */}
      <div className="shrink-0 px-2.5 pt-2">
        <div className="flex rounded-lg border border-line bg-canvas/60 p-0.5">
          {(
            [
              ["tools", "工具"],
              ["plugins", "插件"],
            ] as const
          ).map(([value, text]) => (
            <button
              key={value}
              onClick={() => {
                setTab(value);
                // 两个页签的模块/成员不是同一批，搜索和行内编辑状态都别带过去。
                changeSearch("");
                setNotice(null);
                setDetailId(null);
                setDropOn(null);
              }}
              aria-pressed={tab === value}
              className={`flex-1 cursor-pointer rounded-md px-3 py-1.5 text-[12px] font-medium text-ink ${
                tab === value ? "bg-selected" : "hover:bg-hover"
              }`}
            >
              {text}
            </button>
          ))}
        </div>
      </div>

      {/* 一级分类不参与搜索：只匹配模块名和模块里的成员。 */}
      <div className="shrink-0 border-b border-line/60 px-2.5 py-2">
        <div className="relative">
          <SearchIcon className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
          <input
            value={search}
            onChange={(e) => changeSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.stopPropagation();
                changeSearch("");
              }
            }}
            placeholder={`搜索模块或${label}`}
            aria-label={`搜索模块或${label}`}
            spellCheck={false}
            className="w-full rounded-md border border-line bg-canvas py-1.5 pl-8 pr-8 text-[11.5px] text-ink outline-none transition-colors placeholder:text-muted/70 focus:border-accent focus:ring-2 focus:ring-accent/15"
          />
          {searching && (
            <button
              onClick={() => changeSearch("")}
              className="absolute right-1.5 top-1/2 flex h-5 w-5 -translate-y-1/2 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
              data-tip="清除搜索"
              aria-label="清除搜索"
            >
              <XIcon className="h-3 w-3" />
            </button>
          )}
        </div>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-2.5">
        {!list ? (
          <div className="py-6 text-center text-[12px] text-muted">正在读取扩展…</div>
        ) : (
          <>
            {/* 可见性只看深度AI 开关：工作目录没设时包照常列出来。这里只提前
                说清楚哪些动作还要工作目录，别让用户点开一个工具才撞上错误。 */}
            {!list.workspaceReady && !workspaceHintHidden && (
              <div className="mb-3 flex items-start gap-2 rounded-md border border-line bg-canvas px-3 py-2.5 text-[11.5px] leading-relaxed text-muted">
                <div className="min-w-0 flex-1">
                  工作目录还没设（或者打不开）：扩展照常能用，但其中要读写文件、跑程序的动作
                  要等设好工作目录之后才能执行。去「设置 → 通用设置」里选一个能打开的目录；
                  项目会话跟着项目目录走。
                </div>
                <button
                  onClick={() => setWorkspaceHintHidden(true)}
                  className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
                  data-tip="收起这条提示"
                  aria-label="收起工作目录提示"
                >
                  <XIcon className="h-3 w-3" />
                </button>
              </div>
            )}
            {list.errors.length > 0 &&
              (errorsHidden ? (
                <button
                  onClick={() => setErrorsHidden(false)}
                  className="mb-3 flex w-full cursor-pointer items-center gap-1.5 rounded-md border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-left text-[11px] leading-relaxed text-danger hover:bg-danger/10"
                  data-tip="坏包还在这台电脑上：把清单修好或移除包之后，这里才会彻底消失。"
                >
                  <span className="min-w-0 flex-1 truncate">
                    {list.errors.length} 个包没有加载（清单错误）
                  </span>
                  <span className="shrink-0 opacity-70">查看</span>
                </button>
              ) : (
                <div className="mb-3 rounded-md border border-danger/40 bg-danger/5 px-2.5 py-2">
                  <div className="mb-1 flex items-center gap-2">
                    <span className="min-w-0 flex-1 text-[11px] font-medium text-danger">
                      这些包没有加载（清单错误）
                    </span>
                    <button
                      onClick={() => setErrorsHidden(true)}
                      className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
                      data-tip="收起；错误内容变了会重新展开"
                      aria-label="收起清单错误"
                    >
                      <XIcon className="h-3 w-3 text-danger" />
                    </button>
                  </div>
                  <div className="selectable space-y-1 text-[11px] leading-relaxed text-danger">
                    {list.errors.map((e) => (
                      <div key={e} className="break-words">
                        {e}
                      </div>
                    ))}
                  </div>
                </div>
              ))}

            {list.inactiveLinks.length > 0 && !inactiveHidden && (
              <div className="mb-3 rounded-md border border-danger/30 bg-danger/5 px-2.5 py-2">
                <div className="flex items-center gap-2">
                  <span className="min-w-0 flex-1 text-[11px] font-medium text-danger">
                    没生效的关联
                  </span>
                  <button
                    onClick={() => setInactiveHidden(true)}
                    className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
                    data-tip="收起；内容变了会重新出现"
                    aria-label="收起没生效的关联"
                  >
                    <XIcon className="h-3 w-3 text-danger" />
                  </button>
                </div>
                <div className="mt-1 space-y-1.5">
                  {list.inactiveLinks.map((l) => (
                    <div
                      key={`${l.extensionId}@${l.path}`}
                      className="rounded border border-line bg-canvas px-2 py-1.5"
                    >
                      <div className="flex flex-wrap items-center gap-1">
                        {l.kind === "tool" ? (
                          <ToolDefaultIcon className="h-4 w-4 shrink-0 text-muted" />
                        ) : (
                          <PluginDefaultIcon className="h-4 w-4 shrink-0 text-muted" />
                        )}
                        <span className="text-[11.5px] font-medium text-ink">
                          {l.extensionId}
                        </span>
                        <Badge>{l.kind === "tool" ? "工具" : "插件"}</Badge>
                        <span
                          className="min-w-0 flex-1 truncate font-mono text-[10px] text-muted"
                          data-tip={l.path}
                        >
                          {l.path}
                        </span>
                      </div>
                      <div className="selectable mt-0.5 whitespace-pre-wrap break-words text-[10.5px] leading-relaxed text-danger">
                        {l.reason}
                      </div>
                      <div className="mt-1 flex flex-wrap items-center gap-1.5">
                        <RemoveAction
                          confirming={confirmRemove === l.extensionId}
                          busy={busy}
                          onAsk={() => setConfirmRemove(l.extensionId)}
                          onCancel={() => setConfirmRemove(null)}
                          onConfirm={() => {
                            setConfirmRemove(null);
                            void run(async () => {
                              await onRemovePackage(l.extensionId);
                              setNotice(
                                `已移除「${l.extensionId}」；磁盘文件没有动。`,
                              );
                            });
                          }}
                        />
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {renderSection(
              true,
              sectionTitle,
              matchedBuiltIn.length + matchedBuiltInRoot.length,
              matchedBuiltIn.length + matchedBuiltInRoot.length === 0 ? (
                <div className="px-2.5 py-2 text-[11px] leading-relaxed text-muted">
                  还没有开元{label}模块。
                </div>
              ) : (
                <div className="space-y-1 px-1.5 py-1.5">
                  {matchedBuiltIn.map((m) => (
                    <div
                      key={m.id}
                      className="overflow-hidden rounded-md border border-line/60 bg-panel/30"
                    >
                      {renderModuleSection(m)}
                    </div>
                  ))}
                  {matchedBuiltInRoot.map((p) => (
                    <div
                      key={p.id}
                      className="overflow-hidden rounded-md border border-line/70 bg-panel/50"
                    >
                      {renderCard(p, { moduleId: null, movable: false }, true)}
                    </div>
                  ))}
                </div>
              ),
            )}
            {renderUserSection()}

            {noMatches && (
              <div className="flex flex-col items-center gap-1.5 px-4 py-10 text-center text-[11.5px] leading-relaxed text-muted">
                <SearchIcon className="h-6 w-6 opacity-40" />
                <div className="min-w-0 break-words">
                  没有找到匹配「{query}」的模块或{label}
                </div>
                <button
                  onClick={() => changeSearch("")}
                  className="cursor-pointer rounded border border-line px-2 py-0.5 text-[11px] text-muted hover:border-accent hover:text-accent"
                >
                  清除搜索
                </button>
              </div>
            )}
          </>
        )}
      </div>

      {/* 「被同 id 的高优先级目录覆盖」也固定在面板最底部：原来它排在列表最
          上面（搜索框下面），一进面板先看到它，还关不掉。这条只是告知加载了
          哪一份，不影响使用，放到最下面、给个关闭按钮（用户 2026-11-06）。
          收起只对当前这一批生效：覆盖情况一变（signature 变）就重新出现。 */}
      {list && list.shadowed.length > 0 && !shadowedHidden && (
        <div className="flex shrink-0 items-start gap-2 border-t border-line bg-canvas px-3 py-2 text-[11px] leading-relaxed text-muted">
          <InfoIcon className="mt-0.5 h-3.5 w-3.5 shrink-0 text-accent" />
          <div className="min-w-0 flex-1">
            <div className="mb-0.5 font-medium">被高优先级目录覆盖的包</div>
            <div className="selectable max-h-24 space-y-0.5 overflow-y-auto">
              {list.shadowed.map((s) => (
                <div key={s} className="break-words">
                  {s}
                </div>
              ))}
            </div>
          </div>
          <button
            onClick={() => {
              setShadowedHidden(true);
              try {
                localStorage.setItem(SHADOWED_DISMISSED_KEY, shadowedSignature);
              } catch {
                // 存不下就只在本次打开期间收起。
              }
            }}
            className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
            data-tip="收起；覆盖情况变了会重新出现"
            aria-label="收起被覆盖的包提示"
          >
            <XIcon className="h-3 w-3" />
          </button>
        </div>
      )}

      {/* App 侧发来的提示（开关保存、暂停策略、标题栏引用等）也固定在底部。 */}
      {externalNotice && onDismissExternalNotice && (
        <div className="shrink-0 border-t border-line/60 px-3 py-2">
          <Notice
            notice={externalNotice}
            onDismiss={onDismissExternalNotice}
          />
        </div>
      )}

      {/* 操作反馈固定在面板最底部：不跟着内容滚走，也不把上面的列表顶下去。 */}
      {notice && (
        <div className="flex shrink-0 items-start gap-2 border-t border-line bg-accent-soft/40 px-3 py-2 text-[11px] leading-relaxed text-muted">
          <InfoIcon className="mt-0.5 h-3.5 w-3.5 shrink-0 text-accent" />
          <div className="max-h-24 min-w-0 flex-1 selectable overflow-y-auto whitespace-pre-wrap break-words">
            {notice}
          </div>
          <button
            onClick={() => setNotice(null)}
            className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
            aria-label="知道了"
          >
            <XIcon className="h-3 w-3" />
          </button>
        </div>
      )}

      {/* 出错提示也固定在面板最下面：选错目录时列表往往已经滚到别处，
          提示跟着内容走就会看不见。放在操作反馈下面，作为最醒目的一条。 */}
      {error && (
        <div className="shrink-0 border-t border-danger/30 bg-danger/5 px-3 py-2 text-[11.5px] leading-relaxed text-danger">
          <div className="flex items-start gap-2">
            <span className="min-w-0 flex-1 selectable whitespace-pre-wrap break-words">
              {error}
            </span>
            <button
              onClick={() => setError(null)}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
              aria-label="知道了"
            >
              <XIcon className="h-3 w-3" />
            </button>
          </div>
        </div>
      )}

      {/* 分类栏「＋」的小浮层：样式跟项目视图菜单一致。
          挂到 body 上是因为分类区是 overflow-hidden，放里面会被裁掉。 */}
      {sectionAddAnchor &&
        createPortal(
          <>
            <div
              // 给浏览器的原生子视图认的标记：它盖不到 z-[80] 之上，只能整块让位。
              data-native-cover
              className="fixed inset-0 z-[80]"
              onClick={() => setSectionAddAnchor(null)}
              onContextMenu={(e) => {
                e.preventDefault();
                setSectionAddAnchor(null);
              }}
            />
            <PopMenu
              label="新增"
              onClose={() => setSectionAddAnchor(null)}
              className="fixed z-[81] w-44"
              style={{ top: sectionAddAnchor.top, left: sectionAddAnchor.left }}
            >
              <PopMenuItem
                onClick={() => {
                  setSectionAddAnchor(null);
                  void pickAndAddToRoot();
                }}
                disabled={busy}
                icon={
                  tabKind === "tool" ? (
                    <ToolDefaultIcon className="h-3.5 w-3.5" />
                  ) : (
                    <PluginDefaultIcon className="h-3.5 w-3.5" />
                  )
                }
              >
                新增{label}
              </PopMenuItem>
              <PopMenuItem
                onClick={() => {
                  setSectionAddAnchor(null);
                  expandSection(userSectionKey);
                  setNewModuleOpen(true);
                  setNewModuleDraft("");
                }}
                disabled={busy}
                icon={<ModuleIcon className="h-3.5 w-3.5" />}
              >
                新增模块
              </PopMenuItem>
            </PopMenu>
          </>,
          document.body,
        )}

      {/* 跟着鼠标的拖拽影子；pointer-events-none 保证命中测试仍落在下面的目标上。 */}
      {drag && (
        <div
          className="pointer-events-none fixed z-[100] flex max-w-48 items-center gap-1.5 rounded border border-line bg-canvas px-2 py-1 text-[12px] text-ink shadow-lg"
          style={{ left: drag.x + 14, top: drag.y + 14 }}
          // 跟着鼠标的浮层：换外观时保持近乎不透明，字别被背景图吃掉。
          data-surface="raised"
        >
          {drag.entry === "module" ? (
            <ModuleIcon className="h-3.5 w-3.5 shrink-0 text-accent" />
          ) : (
            <ExtensionGlyph icon={drag.icon} kind={drag.kind} className="h-3.5 w-3.5" />
          )}
          <span className="truncate">{drag.name}</span>
        </div>
      )}

      {/* 移除卡片/模块前统一弹二次确认框（和会话、项目、记忆清理用同一个外壳）。
          只解除面板里的关联，不动磁盘文件。 */}
      {confirmRemovePkg && (
        <ConfirmActionDialog
          title={`移除${confirmRemovePkg.kind === "tool" ? "工具" : "插件"}`}
          actionLabel="移除"
          busyLabel="移除中…"
          tone="danger"
          icon={<TrashIcon className="h-3.5 w-3.5" />}
          onCancel={() => setConfirmRemovePkg(null)}
          onConfirm={async () => {
            const name = confirmRemovePkg.name;
            await onRemovePackage(confirmRemovePkg.id);
            setConfirmRemovePkg(null);
            setDetailId(null);
            setNotice(`已移除「${name}」；磁盘文件没有动。`);
          }}
        >
          <div>「{confirmRemovePkg.name}」会从扩展面板移除。</div>
          <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
            只解除关联，不删磁盘文件。
          </div>
          <div className="text-muted">
            {confirmRemovePkg.kind === "tool"
              ? "它也会从所有模块成员和标题栏引用里移除；之后想再用，可以重新通过「＋」添加。"
              : "它也会从所有模块成员里移除；之后想再用，可以重新通过「＋」添加。"}
          </div>
        </ConfirmActionDialog>
      )}

      {confirmModule && (
        <ConfirmActionDialog
          title="移除模块"
          actionLabel="移除"
          busyLabel="移除中…"
          tone="danger"
          icon={<TrashIcon className="h-3.5 w-3.5" />}
          onCancel={() => setConfirmModule(null)}
          onConfirm={async () => {
            const { id, name, kind } = confirmModule;
            const mkind = kind === "tool" ? "工具" : "插件";
            await onRemoveModule(id);
            setConfirmModule(null);
            setDetailId(null);
            setNotice(
              `已移除模块「${name}」，模块里的${mkind}也一并从扩展面板移除；磁盘文件没有动。`,
            );
          }}
        >
          <div>
            模块「{confirmModule.name}」及其中所有
            {confirmModule.kind === "tool" ? "工具" : "插件"}会从扩展面板移除。
          </div>
          <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
            只拆分组，不删磁盘文件和扩展包。
          </div>
          <div className="text-muted">
            模块里的{confirmModule.kind === "tool" ? "工具" : "插件"}
            卡片会一起从面板移除；之后可以重新添加或新建模块。
          </div>
        </ConfirmActionDialog>
      )}

      {helpOpen && <ExtensionHelpDialog onClose={() => setHelpOpen(false)} />}
    </div>
  );
}

/** 「移除」的两步确认。只解除关联，不碰磁盘文件。 */
function RemoveAction({
  confirming,
  busy,
  onAsk,
  onCancel,
  onConfirm,
}: {
  confirming: boolean;
  busy: boolean;
  onAsk: () => void;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  if (!confirming) {
    return (
      <button
        onClick={(e) => {
          e.stopPropagation();
          onAsk();
        }}
        disabled={busy}
        className="cursor-pointer rounded border border-line px-2 py-0.5 text-[10.5px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
        data-tip="解除关联，并从所有模块和标题栏引用里移除；不删磁盘文件"
      >
        移除
      </button>
    );
  }
  return (
    <span
      className="flex flex-wrap items-center gap-1"
      onClick={(e) => e.stopPropagation()}
    >
      <span className="text-[10.5px] text-muted">解除关联，不动文件</span>
      <button
        onClick={onConfirm}
        disabled={busy}
        className="cursor-pointer rounded border border-danger bg-danger/5 px-2 py-0.5 text-[10.5px] text-danger hover:bg-danger/10 disabled:cursor-not-allowed disabled:opacity-50"
      >
        确认移除
      </button>
      <button
        onClick={onCancel}
        disabled={busy}
        className="cursor-pointer rounded border border-line px-2 py-0.5 text-[10.5px] text-muted hover:text-ink disabled:opacity-50"
      >
        取消
      </button>
    </span>
  );
}

function ActionList({
  actions,
  onToggleModel,
}: {
  actions: ExtensionActionInfo[];
  onToggleModel: (actionId: string, enabled: boolean) => void;
}) {
  const [open, setOpen] = useState(false);
  if (actions.length === 0) return null;
  const modelActions = actions.filter((a) => a.expose !== "ui");
  const hidden = modelActions.filter((a) => !a.modelEnabled).length;
  return (
    <div className="mt-1">
      <button
        onClick={(e) => {
          e.stopPropagation();
          setOpen((v) => !v);
        }}
        className="flex cursor-pointer items-center gap-1 text-[10.5px] text-muted hover:text-ink"
      >
        {open ? <ChevronDown className="h-3 w-3" /> : <ChevronRight className="h-3 w-3" />}
        动作
        {hidden > 0 && <span className="text-danger">（{hidden} 个已对模型关闭）</span>}
      </button>
      {open && (
        <div className="mt-1 space-y-1">
          {actions.map((a) => (
            <div key={a.id} className="rounded bg-panel px-2 py-1">
              <div className="flex flex-wrap items-center gap-1">
                <span className="text-[11px] text-ink">{a.title}</span>
                <span className="font-mono text-[10px] text-muted">{a.id}</span>
                <Badge>{kindLabel(a.kind)}</Badge>
                <Badge>
                  {a.expose === "both" ? "模型+界面" : a.expose === "ui" ? "仅界面" : "仅模型"}
                </Badge>
                {a.requiresWindow && <Badge>需窗口</Badge>}
                <Badge tone={a.needsConfirmation ? "danger" : "muted"}>
                  {a.needsConfirmation ? "每次确认" : "免确认"}
                </Badge>
                {/* 第 3 层：只有本来能进模型工具表的动作才有这个开关。 */}
                {a.expose !== "ui" && (
                  <span className="ml-auto flex items-center gap-1">
                    <span className="text-[10px] text-muted">给模型</span>
                    <Toggle
                      on={a.modelEnabled}
                      onChange={(on) => onToggleModel(a.id, on)}
                      tip={(on) =>
                        on
                          ? "不再把这个动作给模型看（界面里仍然可以调用）"
                          : "让模型在下一轮看到这个动作"
                      }
                    />
                  </span>
                )}
              </div>
              <div className="selectable mt-0.5 text-[10.5px] leading-relaxed text-muted">
                {a.description}
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/**
 * 中转插件的详情块：端口、对端接入地址、两种连接器文件夹。
 *
 * WorkBuddy 用专属连接器；其他支持 MCP HTTP 的客户端用通用连接器。对端装上
 * 之后会自己来领任务。插件关着时后端不会应答端口，这里也照实说「已停用」。
 */
function RelayDetail({ enabled }: { enabled: boolean }) {
  const [info, setInfo] = useState<RelayInfo | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setError(null);
    // 插件关着就不去读中转状态：通道整条是关的，界面只说「已停用」。
    if (!enabled) {
      setInfo(null);
      return;
    }
    let alive = true;
    void api
      .relayInfo()
      .then((v) => {
        if (alive) setInfo(v);
      })
      .catch((e) => {
        if (alive) setError(errText(e));
      });
    return () => {
      alive = false;
    };
  }, [enabled]);

  return (
    <div className="mt-1.5 rounded bg-panel px-2 py-1.5">
      <div>
        <span className="text-ink">中转状态：</span>
        {!enabled
          ? "已停用（端口不开，没投递的结果已作废）"
          : info?.running
            ? `监听中（127.0.0.1:${info.port}）`
            : "已启用，但监听没起来"}
      </div>
      {enabled && info?.degraded && (
        <div className="mt-0.5 text-danger">中转本次是降级运行：{info.degraded}</div>
      )}
      {enabled && info && (
        <>
          <div className="mt-0.5">
            <span className="text-ink">对端接入地址：</span>
            <span className="selectable break-all">{info.agentUrl}</span>
          </div>
          <div className="mt-0.5">
            <span className="text-ink">WorkBuddy 连接器：</span>
            <span className="selectable break-all">{info.adapterDir}</span>
          </div>
          <div className="mt-0.5">
            <span className="text-ink">通用连接器：</span>
            <span className="selectable break-all">{info.genericAdapterDir}</span>
          </div>
          <div className="mt-0.5">
            WorkBuddy 装前一个文件夹；其他支持 MCP HTTP 的客户端按后一个文件夹里的
            mcp.json 和 README 接入。对端会主动来领任务，任务和进度在「任务看板 →
            外部任务」里看。
          </div>
        </>
      )}
      {error && <div className="mt-0.5 text-danger">读取中转状态失败：{error}</div>}
    </div>
  );
}
