import { useEffect, useMemo, useRef, useState } from "react";
import { api, errText } from "../lib/ipc";
import { PREF_KEYS, readFlag, writeFlag } from "../lib/sidebar-prefs";
import type { Project, Session } from "../types";
import { FlowingSelection } from "./FlowingSelection";
import { Notice, type NoticeData } from "./Notice";
import { PopMenu, PopMenuItem } from "./PopMenu";
import { KivaiWordmark } from "./Wordmark";
import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ChevronDown,
  ChevronRight,
  EllipsisBoldIcon,
  Eye,
  EyeOff,
  FolderIcon,
  NewProjectIcon,
  NewSessionIcon,
  PanelLeftIcon,
  PinIcon,
  PinOffIcon,
  ProjectIcon,
  ProjectSelectedIcon,
  PencilIcon,
  SearchIcon,
  SubagentsIcon,
  TrashIcon,
  TriangleDown,
  TriangleRight,
  ViewOptionsIcon,
  XIcon,
} from "./icons";

/** 精确到天的分组键（`2026-10-22`），排序和比较都用它。 */
function dateKey(ms: number): string {
  const d = new Date(ms);
  const m = `${d.getMonth() + 1}`.padStart(2, "0");
  const day = `${d.getDate()}`.padStart(2, "0");
  return `${d.getFullYear()}-${m}-${day}`;
}

function yesterdayKey(): string {
  const y = new Date();
  y.setDate(y.getDate() - 1);
  return dateKey(y.getTime());
}

/**
 * 分组日期怎么念。
 *
 * 「今天」不写成「今天」：列表最上面那一组由固定的「基础会话」代表它（用户
 * 2026-10-22 定的）。只有往下拉到别的日子，标题才换成那一天。
 */
function dateLabel(key: string): string {
  if (key === yesterdayKey()) return "昨天";
  const [y, m, d] = key.split("-").map(Number);
  return y === new Date().getFullYear() ? `${m}月${d}日` : `${y}年${m}月${d}日`;
}

/**
 * 项目区显示哪一类项目。
 *
 * - `active`：隐藏归档项目（默认，和加归档之前一样）
 * - `all`：在建和归档都显示，靠颜色和图标区分
 * - `archived`：只看归档项目，方便一条条恢复
 */
type ProjectView = "active" | "all" | "archived";

/**
 * 会话运行状态圆点。`confirm` 最高优先：它在等用户，别被「生成中」盖住。
 *
 * 只表示**眼下正在发生的事**。「计划已完成」不再有圆点（用户 2026-11-22）：
 * 那是一个常驻状态，不是通知，放久了只会让人以为没读过。计划总览改在任务看板。
 */
export type SessionStatus = "running" | "queued" | "confirm";
const PROJECT_VIEW_KEY = "kivai.projectView";

function loadProjectView(): ProjectView {
  const v = localStorage.getItem(PROJECT_VIEW_KEY);
  return v === "all" || v === "archived" ? v : "active";
}

const VIEW_OPTIONS: {
  value: ProjectView;
  label: string;
  icon: (p: { className?: string }) => React.ReactElement;
}[] = [
  { value: "all", label: "显示归档项目", icon: Eye },
  { value: "active", label: "隐藏归档项目", icon: EyeOff },
  { value: "archived", label: "仅显示归档项目", icon: ArchiveIcon },
];

/**
 * 独立侧边栏（工具栏右边那一栏，可开可关）。
 *
 * 2026-11-12 起固定入口（产出/记忆/扩展/设置）、内嵌工具进程和收起按钮都
 * 不在这一栏里了：前两者跟着常驻工具栏，收起按钮在品牌行最右侧。这一栏
 * 只放品牌、新会话、项目树和会话列表。
 *
 * 深度AI 开着的时候，`+ 新会话` 下面多一块**项目树**：项目行点一下＝选中并打开
 * 它最近的会话（没有就新建一条），当前项目再点一下＝收起，收着时再点＝展开；
 * `+`＝在这个项目下新建会话，`···`＝重命名 / 修改目录 / 子 Agent 应用 / 归档 /
 * 删除（子 Agent 应用只在深度AI 开着时出现）。归档项目
 * 按视图选项出现在同一棵树里，用颜色和图标区分；它只有「恢复为在建项目」一个
 * 动作，且不能新建会话。
 *
 * 未分组会话仍然按日期分组，和原来一样。挂在项目下的会话**只出现在项目里**，
 * 不参与日期分组——否则同一条会话会在侧边栏出现两次，而且日期那一份看起来像
 * 是用全局工作目录的。
 *
 * 会话行（2026-11-18）：悬停时行尾出现 `···`＝置顶/取消置顶、重命名、删除
 * （删除先弹确认框）。置顶的会话平时右侧显示一枚图钉，移入时让位给 `···`；
 * **不做「置顶」分区**，置顶的会话整体浮到列表最上面，项目内同样。双击会话和
 * 单击一样，只选中打开——改名只有 `···` 菜单和对话界面标题旁的铅笔两个入口，
 * 两边打开的是同一个窗口（见 `SessionDialogs`）。
 *
 * 空白「新会话」（`blankIds`，用户 2026-11-19 定）不是普通会话，是还没成立的
 * 输入状态：不进日期分组、没有 `···`；落在哪里跟项目归属走——未分组的那条
 * 排在置顶会话前面，挂在项目下的那条排在项目里最前面。用户发出第一句话之前
 * 它只是个占位，之后才按普通会话的规则走。
 */
export function Sidebar({
  sessions,
  projects,
  archivedProjects,
  selectedProjectId,
  deepEnabled,
  currentId,
  blankIds,
  sessionStatus,
  toolActive,
  width,
  onSelect,
  onCreate,
  onDelete,
  onRename,
  onSetPinned,
  onSelectProject,
  onCreateProject,
  onCreateProjectSession,
  onRenameProject,
  onEditProjectPath,
  onManageProjectAgents,
  agentsEnabled,
  onArchiveProject,
  onDeleteProject,
  onRestoreProject,
  onClose,
  notice,
  onDismissNotice,
  searchNonce,
}: {
  sessions: Session[];
  /** 在建项目。开关关着时是空数组（后端也不读）。 */
  projects: Project[];
  /** 归档项目。按项目区上面的视图选项和在建项目一起画。 */
  archivedProjects: Project[];
  selectedProjectId: string | null;
  /** 深度AI 总开关。关着时整个项目区都不画——界面上不展示任何深度AI 的功能。 */
  deepEnabled: boolean;
  currentId: string | null;
  /**
   * 还没成立的空白「新会话」id（App 的运行期登记，判据和标题栏同一份）。
   *
   * 它们不是普通会话：没有 `···`（置顶/改名/删除都不成立），不进日期分组。
   * 落在哪里跟它的项目归属走：未分组的那条排在置顶会话前面，挂在项目下的
   * 那条就排在项目里最前面。发第一句话之前它只是输入状态。
   */
  blankIds: ReadonlySet<string>;
  /** 每条会话的运行状态（并行时的生成/排队/等确认）。 */
  sessionStatus: Record<string, SessionStatus>;
  /** 会话行的计划进度（会话行不再悬停提示，保留字段兼容调用方）。 */
  planProgress: Record<string, string>;
  /** 主区域正被内嵌工具占着：这时候不高亮会话，否则侧栏同时亮两条。 */
  toolActive: boolean;
  /** 宽度（px），由 App 管着拖拽和范围。 */
  width: number;
  onSelect: (id: string) => void;
  onCreate: () => void;
  /** 点会话菜单里的「删除」：只负责弹确认框，确认后才真删。 */
  onDelete: (id: string) => void;
  /** 打开重命名窗口（和对话界面标题旁边那支铅笔共用同一个框）。 */
  onRename: (id: string) => void;
  onSetPinned: (id: string, pinned: boolean) => void;
  onSelectProject: (project: Project) => void;
  onCreateProject: () => void;
  /** 项目行上的 `+`：在这个项目下新建会话。 */
  onCreateProjectSession: (project: Project) => void;
  /** 打开「编辑项目名称」窗口；保存逻辑由 App 的对话框负责。 */
  onRenameProject: (project: Project) => void;
  onEditProjectPath: (project: Project) => void;
  /** 项目操作 →「子 Agent 应用」：打开勾选列表，只改这个项目的关联。 */
  onManageProjectAgents: (project: Project) => void;
  /** 深度AI 总开关。关着时项目菜单里不出「子 Agent 应用」。 */
  agentsEnabled: boolean;
  onArchiveProject: (project: Project) => void;
  onDeleteProject: (project: Project) => void;
  /** 归档项目行上的恢复：取消归档，把它放回在建项目。 */
  onRestoreProject: (project: Project) => void;
  /** 品牌行最右侧的收起按钮：把这一栏收回去，只留工具栏。 */
  onClose: () => void;
  /** 项目/会话列表这一栏的提示（重命名、删除、恢复等）。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
  /** 快捷键「搜索会话」的信号：每加一次就打开搜索框并聚焦。 */
  searchNonce: number;
}) {
  // 项目区的折叠 / 展开，以及 `···` 菜单挂在哪一行。
  // 展不展开和左栏其它分区一样记进 localStorage。
  const [projectsOpen, setProjectsOpen] = useState(() =>
    readFlag(PREF_KEYS.projectsOpen, true),
  );
  useEffect(() => {
    writeFlag(PREF_KEYS.projectsOpen, projectsOpen);
  }, [projectsOpen]);
  const [expandedProjects, setExpandedProjects] = useState<string[]>([]);
  // 项目行和会话行共用一套 `···` 浮层状态，`kind` 区分是谁的。
  //
  // 用 fixed 定位：项目列表是独立滚动区（max-h + overflow-y-auto），absolute
  // 浮层会被列表边缘裁掉。fixed 直接相对窗口摆，浮层就能盖到列表外面。
  const [menu, setMenu] = useState<{
    kind: "project" | "session";
    id: string;
    top: number;
    right: number;
  } | null>(null);

  // 侧边栏搜索（2026-11-12）：搜索框顶掉 `+ 新会话` 那一栏，按项目名/目录
  // 和会话标题过滤（大小写不敏感）。深度AI 关着时只搜会话。
  const [searchOpen, setSearchOpen] = useState(false);
  const [query, setQuery] = useState("");
  const searchBoxRef = useRef<HTMLDivElement>(null);
  const [view, setView] = useState<ProjectView>(loadProjectView);
  const [viewMenuOpen, setViewMenuOpen] = useState(false);
  // 归档项目的会话不在 App 的 `sessions` 里（`list_sessions` 会滤掉），展开时现读。
  const [archivedSessions, setArchivedSessions] = useState<Record<string, Session[]>>({});
  const [archivedErrors, setArchivedErrors] = useState<Record<string, string>>({});
  const loadingArchived = useRef(new Set<string>());

  useEffect(() => {
    localStorage.setItem(PROJECT_VIEW_KEY, view);
  }, [view]);

  // 视图菜单点别处收回。
  useEffect(() => {
    if (!viewMenuOpen) return;
    function onDown(e: MouseEvent) {
      if ((e.target as HTMLElement).closest("[data-view-menu]")) return;
      setViewMenuOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [viewMenuOpen]);

  /** 打开搜索：项目区一并展开，否则搜到的项目都被折在下面看不见。 */
  function openSearch() {
    setProjectsOpen(true);
    setSearchOpen(true);
  }

  // App 的「搜索会话」快捷键：每来一次信号就打开搜索框。搜索框刚挂上时
  // 由 `autoFocus` 聚焦；已经开着时这里手动把光标放回去。
  useEffect(() => {
    if (searchNonce <= 0) return;
    openSearch();
    searchBoxRef.current?.querySelector("input")?.focus();
  }, [searchNonce]);

  /** 收起搜索框，恢复 `+ 新会话` 和品牌行的搜索图标。 */
  function closeSearch() {
    setSearchOpen(false);
    setQuery("");
  }

  // 搜索框空着时点别处就收起（用户 2026-11-12 定的）；有内容时保留，
  // 免得点一条会话结果就把筛选丢了。点 ✕ 不管有没有内容都收起。
  useEffect(() => {
    if (!searchOpen) return;
    function onDown(e: MouseEvent) {
      if (searchBoxRef.current?.contains(e.target as Node)) return;
      if (query.trim()) return;
      setSearchOpen(false);
      setQuery("");
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [searchOpen, query]);

  // 搜索词统一小写；项目按名字/目录命中，会话按标题命中。
  const q = query.trim().toLowerCase();
  const sessionHit = (s: Session) => !q || s.title.toLowerCase().includes(q);
  const projectHit = (p: Project) =>
    !q || p.name.toLowerCase().includes(q) || p.path.toLowerCase().includes(q);

  // 「基础会话」标题跟着滚动走：列表够长、往下拉过第一组之后，显示当前那一组
  // 的日期。`groupEls` 存每一组的容器，滚动时拿它的位置比对。
  const scrollRef = useRef<HTMLDivElement>(null);
  const groupEls = useRef(new Map<string, HTMLDivElement>());
  const [recentHeading, setRecentHeading] = useState("基础会话");

  // 选中一个项目时把它展开：用户刚点开它，看不见它下面的会话会以为没东西。
  useEffect(() => {
    if (!selectedProjectId) return;
    setExpandedProjects((prev) =>
      prev.includes(selectedProjectId) ? prev : [...prev, selectedProjectId],
    );
  }, [selectedProjectId]);

  // `···` 菜单点别处收回。菜单是从「···」按钮上弹出的浮层，鼠标移出也会收。
  useEffect(() => {
    if (!menu) return;
    function onDown(e: MouseEvent) {
      if ((e.target as HTMLElement).closest("[data-project-menu]")) return;
      if ((e.target as HTMLElement).closest("[data-session-menu]")) return;
      setMenu(null);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [menu]);

  // fixed 浮层不会跟着列表滚，滚动或改窗口大小时直接收起，免得停在旧位置。
  useEffect(() => {
    if (!menu) return;
    function close() {
      setMenu(null);
    }
    window.addEventListener("resize", close);
    document.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("resize", close);
      document.removeEventListener("scroll", close, true);
    };
  }, [menu]);

  // 「基础会话」列表只收**未分组**会话：项目会话在项目树里，各自归各自的项目。
  // 搜索时只留标题命中的会话；项目会话由 `renderProject` 自己过滤。
  //
  // 置顶会话（用户 2026-11-18 定）**不做分区**：整体浮到列表最上面，不按日期
  // 归组；其余会话照旧按日期分组。浮上来的那几条不再是任何日期组的一员，
  // 否则同一条会在侧栏出现两次。
  const { newSessions, pinnedList, groups } = useMemo(() => {
    // 空白「新会话」是状态，不是会话（用户 2026-11-19 定）：未分组的那条
    // 单独拎出来，永远排在置顶前面；挂在项目下的那条留在项目树里（见
    // `renderProject` 的排序），两种情况都不进日期分组。
    const blanks: Session[] = [];
    const pinned: Session[] = [];
    const map = new Map<string, Session[]>();
    for (const s of sessions) {
      if (blankIds.has(s.id)) {
        if (s.projectId === null && (!q || s.title.toLowerCase().includes(q))) {
          blanks.push(s);
        }
        continue;
      }
      if (s.projectId !== null) continue;
      if (q && !s.title.toLowerCase().includes(q)) continue;
      if (s.pinned) {
        pinned.push(s);
        continue;
      }
      const k = dateKey(s.updatedAt);
      const arr = map.get(k) ?? [];
      arr.push(s);
      map.set(k, arr);
    }
    blanks.sort((a, b) => b.updatedAt - a.updatedAt);
    pinned.sort((a, b) => b.updatedAt - a.updatedAt);
    // 新会话是插到数组前面的，不能靠插入顺序：按日期倒序、组内按更新时间倒序。
    const grouped = [...map.entries()]
      .sort((a, b) => b[0].localeCompare(a[0]))
      .map(([k, list]) => [
        k,
        list.sort((a, b) => b.updatedAt - a.updatedAt),
      ] as const);
    return { newSessions: blanks, pinnedList: pinned, groups: grouped };
  }, [sessions, q, blankIds]);

  /**
   * 标题显示哪一组：第一组固定叫「基础会话」，再往下拉到哪天就换成那天。
   *
   * 用「哪一组的顶已经越过滚动区顶部」来判，不依赖每组的标题行——这些标题行
   * 本身已经没了（不然同一屏会出现两个日期）。
   */
  function updateRecentHeading() {
    const box = scrollRef.current;
    if (!box || groups.length === 0) {
      setRecentHeading("基础会话");
      return;
    }
    const top = box.getBoundingClientRect().top;
    let idx = 0;
    groups.forEach(([key], i) => {
      const el = groupEls.current.get(key);
      if (el && el.getBoundingClientRect().top <= top + 1) idx = i;
    });
    setRecentHeading(idx === 0 ? "基础会话" : dateLabel(groups[idx][0]));
  }

  // 分组变了（新会话、跨天）之后重新量一次；滚动时由容器的 onScroll 触发。
  useEffect(() => {
    updateRecentHeading();
    // 只在分组变化时重算；滚动频率太高，不放进依赖里
  }, [groups]);

  /**
   * 读一个归档项目的会话。归档项目的会话不在 `sessions` 里，只能现读；
   * 又因为归档是只读的，读一次就能一直用，缓存到 `archivedSessions` 里。
   */
  async function loadArchivedSessions(id: string) {
    if (loadingArchived.current.has(id)) return;
    loadingArchived.current.add(id);
    setArchivedErrors((prev) => {
      const next = { ...prev };
      delete next[id];
      return next;
    });
    try {
      const rows = await api.listProjectSessions(id);
      setArchivedSessions((prev) => ({ ...prev, [id]: rows }));
    } catch (e) {
      // 读失败要说出来，不然「读不到」和「本来就没有会话」在界面上长得一样。
      setArchivedErrors((prev) => ({ ...prev, [id]: errText(e) }));
    } finally {
      loadingArchived.current.delete(id);
    }
  }

  async function toggleProject(p: Project) {
    if (expandedProjects.includes(p.id)) {
      setExpandedProjects((prev) => prev.filter((x) => x !== p.id));
      return;
    }
    setExpandedProjects((prev) => [...prev, p.id]);
    if (p.archivedAt !== null) await loadArchivedSessions(p.id);
  }

  // 兜住「项目在展开着的时候被归档」：那条路径没经过 `toggleProject`，
  // 展开区会一直停在「读取中…」。已经读过或读失败的不再重复读。
  useEffect(() => {
    if (!projectsOpen) return;
    for (const p of archivedProjects) {
      if (
        expandedProjects.includes(p.id) &&
        archivedSessions[p.id] === undefined &&
        archivedErrors[p.id] === undefined
      ) {
        void loadArchivedSessions(p.id);
      }
    }
    // loadArchivedSessions 每帧都是新函数，只把真正影响判断的状态放进依赖
  }, [projectsOpen, archivedProjects, expandedProjects, archivedSessions, archivedErrors]);

  // 项目恢复成在建之后，丢掉它归档期间缓存的那份会话：再归档时要重新读。
  useEffect(() => {
    setArchivedSessions((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const p of projects) {
        if (p.id in next) {
          delete next[p.id];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [projects]);

  /** 项目 `··· → 重命名`：打开「编辑项目名称」窗口（和会话改名同一个外壳）。 */
  function startProjectRename(p: Project) {
    setMenu(null);
    onRenameProject(p);
  }

  /**
   * 打开某一行（项目或会话）的 `···` 浮层，位置按触发按钮算。
   *
   * 会话行的 `···` 和置顶图钉共用同一个位置：不置顶的会话平时这个位置是空的，
   * 鼠标移入才换成 `···`；置顶的会话平时显示图钉，移入后图钉让位给 `···`。
   */
  function openMenu(
    kind: "project" | "session",
    id: string,
    e: React.MouseEvent<HTMLButtonElement>,
  ) {
    if (menu?.kind === kind && menu.id === id) {
      setMenu(null);
      return;
    }
    const rect = e.currentTarget.getBoundingClientRect();
    setMenu({
      kind,
      id,
      top: rect.bottom + 4,
      right: window.innerWidth - rect.right,
    });
  }

  /**
   * `readOnly` = 归档项目下的会话：能点开看历史，不能改名、不能删、不能置顶。
   *
   * 空白「新会话」同样没有会话操作（`blankIds`）：它只是个输入状态，置顶/
   * 改名/删除对它都不成立；它能点开（用户要在里面打字）。
   */
  function renderSession(s: Session, readOnly = false) {
    // 工具视图占着主区域时不高亮会话：否则侧栏同时亮两条，看起来像分屏。
    const active = s.id === currentId && !toolActive;
    const blank = blankIds.has(s.id);
    const status = sessionStatus[s.id];
    const menuOpen = menu?.kind === "session" && menu.id === s.id;
    return (
      <div
        key={s.id}
        // 点击挂在整行上（用户 2026-11-18 定）：高亮的是整行（含左右/上下
        // 内边距和行内间隙），只把标题按钮当点击目标的话，鼠标在边缘点下去
        // 行亮着却没反应。和项目行同一套做法：行负责点击，里面的标题按钮只
        // 负责键盘焦点和提示，点击冒泡上来。
        onClick={() => onSelect(s.id)}
        // 选中底色由列表里的 `FlowingSelection` 垫在下面（换行时滑过去），
        // 行自己只留文字态；行必须是 `relative` 的，字才压在选中块上面。
        data-kivai-flow-active={active ? "" : undefined}
        className={`group relative flex cursor-pointer items-center gap-1 rounded px-2 py-1 transition-colors ${
          active
            ? "text-ink"
            : readOnly
              ? "text-muted hover:bg-hover"
              : "hover:bg-hover"
        }`}
      >
        <button
          // 点击冒泡到整行处理；这里不挂 onClick。
          className={`min-w-0 flex-1 cursor-pointer truncate text-left text-[13px] ${
            active ? "font-medium" : ""
          }`}
        >
          {s.title}
        </button>
        {status && (
          <span
            className={`h-1.5 w-1.5 shrink-0 rounded-full ${
              status === "confirm"
                ? "bg-danger"
                : status === "queued"
                  ? "bg-muted"
                  : "animate-pulse bg-accent"
            }`}
          />
        )}
        {!readOnly && !blank && (
          <>
            {/* 浮层必须挂在这个带 `data-session-menu` 的盒子里：外面那个
                「点别处收起」的 mousedown 处理器靠 `closest` 判断点的是不是
                菜单自身；浮层要是放在兄弟节点，按下的那一下就会先把菜单收掉，
                后面的 click 落空——表现就是三项都点了没反应。 */}
            <div
              data-session-menu={s.id}
              // `···` 按钮和浮层里的点击不该顺带把会话切走（行本身现在可点）。
              onClick={(e) => e.stopPropagation()}
              className={`shrink-0 ${
                menuOpen ? "block" : "hidden group-hover:block"
              }`}
            >
              <button
                onClick={(e) => openMenu("session", s.id, e)}
                className="flex cursor-pointer p-0.5 text-muted hover:text-ink"
                aria-label="会话操作"
                aria-expanded={menuOpen}
                aria-haspopup="menu"
              >
                <EllipsisBoldIcon className="h-3.5 w-3.5" />
              </button>
              {menuOpen && menu && (
                <PopMenu
                  label="会话操作"
                  onClose={() => setMenu(null)}
                  className="fixed z-50 w-44"
                  style={{ top: menu.top, right: menu.right }}
                >
                  <PopMenuItem
                    icon={
                      s.pinned ? (
                        <PinOffIcon className="h-3.5 w-3.5" />
                      ) : (
                        <PinIcon className="h-3.5 w-3.5" />
                      )
                    }
                    onClick={() => {
                      setMenu(null);
                      onSetPinned(s.id, !s.pinned);
                    }}
                  >
                    {s.pinned ? "取消置顶" : "置顶"}
                  </PopMenuItem>
                  <PopMenuItem
                    icon={<PencilIcon />}
                    onClick={() => {
                      setMenu(null);
                      onRename(s.id);
                    }}
                  >
                    重命名
                  </PopMenuItem>
                  <PopMenuItem
                    danger
                    icon={<TrashIcon />}
                    onClick={() => {
                      setMenu(null);
                      onDelete(s.id);
                    }}
                  >
                    删除
                  </PopMenuItem>
                </PopMenu>
              )}
            </div>
            {/* 置顶标记和 `···` 占同一个位置、同一尺寸：鼠标移入时图钉隐藏，
                换 `···` 出来，行内其它东西不会横跳。 */}
            {s.pinned && (
              <span
                className={`shrink-0 p-0.5 text-muted/70 ${
                  menuOpen ? "hidden" : "group-hover:hidden"
                }`}
              >
                <PinIcon className="h-3.5 w-3.5" />
              </span>
            )}
          </>
        )}
      </div>
    );
  }

  // 项目区：项目名/目录命中，或它下面的会话标题命中，都把它留在列表里。
  // 归档项目的会话是按需读的，搜索不翻它的会话，只按项目名/目录过滤。
  const liveList =
    view === "archived"
      ? []
      : projects.filter(
          (p) =>
            projectHit(p) ||
            (q !== "" &&
              sessions.some((s) => s.projectId === p.id && sessionHit(s))),
        );
  const archivedList = view === "active" ? [] : archivedProjects.filter(projectHit);
  // 未分组会话一条都没命中时的兜底文案。搜索时项目树里有结果就不再喊「没有
  // 匹配的会话」——命中的会话可能正挂在项目下面。空白「新会话」本身就在列表
  // 里，不算「没有会话」。
  const emptyHint =
    newSessions.length > 0 || pinnedList.length > 0 || groups.length > 0
      ? ""
      : q
        ? liveList.length + archivedList.length > 0
          ? ""
          : "没有匹配的会话。"
        : projects.length === 0 && archivedProjects.length === 0
          ? "还没有会话"
          : "";
  // 项目栏右上角两个工具（视图 / 新建项目）用同一个 20×20 的盒子：
  // 图标本身形状不同、留白也不同，不统一尺寸就会一个高一个低、一个疏一个密。
  // 分区标题行里的功能按钮：整行有自己的悬停底色，按钮再用深一档的，
  // 鼠标停在按钮上时能看出这一下是按钮在响应。
  const toolBtn =
    "flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-selected";

  function renderProject(p: Project) {
    const archived = p.archivedAt !== null;
    const selected = !archived && p.id === selectedProjectId;
    const ownAll = archived
      ? (archivedSessions[p.id] ?? [])
      : sessions.filter((s) => s.projectId === p.id);
    // 搜索时：项目名/目录命中的展示它全部会话，只有会话标题命中的只留命中的几条。
    // 复制一份再排序：`ownAll` 可能直接是 `archivedSessions` 缓存里那份数组，
    // 原地 sort 会改到 state。
    const own = [
      ...(archived || !q || projectHit(p) ? ownAll : ownAll.filter(sessionHit)),
    ];
    // 项目下的空白「新会话」排在本项目最前面（它就是在这个项目里的输入状态，
    // 用户 2026-11-19 定）；项目内的置顶会话同样浮到最上面（2026-11-18 定）。
    const rank = (s: Session) => (blankIds.has(s.id) ? 2 : s.pinned ? 1 : 0);
    own.sort((a, b) => rank(b) - rank(a) || b.updatedAt - a.updatedAt);
    // 搜索时就地展开有命中的在建项目，搜到的东西不用再点一下才看得见；
    // 归档项目还是按它自己的展开状态来（会话是按需读的，不自动展开）。
    const open =
      q && !archived ? own.length > 0 : expandedProjects.includes(p.id);

    /**
     * 点整条项目行（用户 2026-10-27 定的）：三角不再是单独的按钮，整行都能点。
     *
     * - 当前项目：再点一下收起，收着的时候再点展开；**不重开最近会话**，否则
     *   会把用户正在聊的那条换掉。
     * - 别的在建项目：选中它，App 打开最近一条会话并自动展开。
     * - 归档项目没有「选中」这一档：按展开状态切换。
     */
    function onProjectRowClick() {
      setMenu(null);
      if (selected) {
        void toggleProject(p);
        return;
      }
      if (archived) {
        if (open) {
          void toggleProject(p);
        } else {
          void toggleProject(p);
          onSelectProject(p);
        }
        return;
      }
      onSelectProject(p);
    }

    return (
      <div key={p.id} className="mb-0.5">
        <div
          // 标记不放在整行上：放在行上时，点**另一个**项目行也会命中
          // `[data-project-menu]`，外面那个「点别处收菜单」的判据就会把这次
          // 点击放过去，旧菜单一直挂着。标记只圈住 `···` 与其浮层那一小块，
          // 点别的行（包括别的项目的 `···`）都会先把旧菜单收掉。
          onClick={onProjectRowClick}
          className={`group flex cursor-pointer items-center gap-0.5 rounded px-1 py-1 transition-colors ${
            archived ? "text-muted hover:bg-hover" : "hover:bg-hover"
          }`}
        >
          {/* 展开标记只在鼠标移入这一行时出现（用户 2026-10-27 定的）：
              常驻的三角会让一列项目看起来像每个都开着。它只是状态显示，
              点击交给整行（键盘焦点落在右边那个项目名按钮上）。 */}
          <span
            aria-hidden="true"
            className="flex w-4 shrink-0 items-center justify-center text-muted opacity-0 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100"
          >
            {open ? (
              <TriangleDown className="h-2.5 w-2.5" />
            ) : (
              <TriangleRight className="h-2.5 w-2.5" />
            )}
          </span>

          {/* 选中的项目不再加深整行底色（用户 2026-11-05）：只靠图标换成
              实心强调色来区分，形状不变（2026-11-04）。 */}
          {archived ? (
            <ArchiveIcon className="h-3.5 w-3.5 shrink-0 text-muted" />
          ) : selected ? (
            <ProjectSelectedIcon className="h-3.5 w-3.5 shrink-0 text-accent" />
          ) : (
            <ProjectIcon className="h-3.5 w-3.5 shrink-0 text-ink" />
          )}

          <button
            // 点击冒泡到整行处理；这里不再挂 onClick，键盘 Enter/空格照样会
            // 产生一次冒泡的 click。
            aria-expanded={open}
            className={`min-w-0 flex-1 cursor-pointer truncate text-left text-[13px] ${
              archived ? "text-muted" : ""
            }`}
            data-tip={
              archived
                ? `${p.name}\n归档项目 · 只读；点开看最近一条会话`
                : `${p.name}\n${p.path}`
            }
          >
            {p.name}
            {!archived && !p.pathOk && (
              <span
                className="ml-1 text-[11px] text-danger"
                data-tip="项目目录打不开（被删、改名或盘不在了）。点 ··· → 修改目录。"
              >
                目录失效
              </span>
            )}
          </button>

          {archived ? (
            <button
              onClick={(e) => {
                e.stopPropagation();
                onRestoreProject(p);
              }}
              className="shrink-0 cursor-pointer p-0.5 text-muted hover:text-accent"
              data-tip="恢复为在建项目"
              aria-label="恢复为在建项目"
            >
              <ArchiveRestoreIcon className="h-3.5 w-3.5" />
            </button>
          ) : (
            <>
              <div
                data-project-menu={p.id}
                // 菜单里的点击（包括按钮本身）不该再触发整行的选中/收起。
                onClick={(e) => e.stopPropagation()}
                className={`relative shrink-0 ${
                  menu?.kind === "project" && menu.id === p.id
                    ? "block"
                    : "hidden group-hover:block"
                }`}
              >
                <button
                  onClick={(e) => openMenu("project", p.id, e)}
                  className="flex cursor-pointer p-0.5 text-muted hover:text-ink"
                  data-tip="项目操作"
                  aria-label="项目操作"
                  aria-expanded={menu?.kind === "project" && menu.id === p.id}
                  aria-haspopup="menu"
                >
                  <EllipsisBoldIcon className="h-3.5 w-3.5" />
                </button>
                {menu?.kind === "project" && menu.id === p.id && (
                  <PopMenu
                    label="项目操作"
                    onClose={() => setMenu(null)}
                    className="fixed z-50 w-44"
                    style={{ top: menu.top, right: menu.right }}
                  >
                    <PopMenuItem
                      icon={<PencilIcon />}
                      onClick={() => startProjectRename(p)}
                    >
                      重命名
                    </PopMenuItem>
                    <PopMenuItem
                      icon={<FolderIcon />}
                      onClick={() => {
                        setMenu(null);
                        onEditProjectPath(p);
                      }}
                    >
                      修改目录
                    </PopMenuItem>
                    {agentsEnabled && (
                      <PopMenuItem
                        icon={<SubagentsIcon />}
                        onClick={() => {
                          setMenu(null);
                          onManageProjectAgents(p);
                        }}
                      >
                        子 Agent 应用
                      </PopMenuItem>
                    )}
                    <PopMenuItem
                      icon={<ArchiveIcon />}
                      onClick={() => {
                        setMenu(null);
                        onArchiveProject(p);
                      }}
                    >
                      归档
                    </PopMenuItem>
                    <PopMenuItem
                      danger
                      icon={<TrashIcon />}
                      onClick={() => {
                        setMenu(null);
                        onDeleteProject(p);
                      }}
                    >
                      删除
                    </PopMenuItem>
                  </PopMenu>
                )}
              </div>
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  onCreateProjectSession(p);
                }}
                className="hidden shrink-0 cursor-pointer p-0.5 text-muted hover:text-accent group-hover:block"
                data-tip="在这个项目下新建会话"
                aria-label="在这个项目下新建会话"
              >
                <NewSessionIcon className="h-3.5 w-3.5" />
              </button>
            </>
          )}
        </div>

        {open && (
          <div className="ml-3 border-l border-line/60 pl-1">
            {archived ? (
              archivedErrors[p.id] ? (
                <div className="selectable px-2 py-1 text-[11px] leading-relaxed text-danger">
                  {archivedErrors[p.id]}
                </div>
              ) : archivedSessions[p.id] === undefined ? (
                <div className="px-2 py-1 text-[11px] text-muted">读取中…</div>
              ) : own.length === 0 ? (
                <div className="px-2 py-1 text-[11px] text-muted">没有会话</div>
              ) : (
                own.map((s) => renderSession(s, true))
              )
            ) : own.length === 0 ? (
              <div className="px-2 py-1 text-[11px] text-muted">还没有会话</div>
            ) : (
              own.map((s) => renderSession(s))
            )}
          </div>
        )}
      </div>
    );
  }

  return (
    <aside
      style={{ width }}
      className="sidebar-in flex shrink-0 flex-col overflow-hidden rounded-tl-[10px] bg-panel"
      data-surface="panel"
    >
      {/* 品牌行最右侧是收起按钮（用户 2026-11-12 定的）；标题栏里那枚已经去掉。
          这一栏的左上角保留圆角，和工具栏/标题栏的交界处一致。 */}
      <div className="flex min-w-0 items-center gap-2 px-3 py-3">
        <img
          src="/logo-transparent.png"
          alt=""
          draggable={false}
          className="h-5 w-5 shrink-0"
        />
        <KivaiWordmark className="text-[15px]" />
        {/* 搜索图标和收起图标同尺寸、同一行对齐（用户 2026-11-12 定的）；
            点开后它自己消失，由下面顶掉 `+ 新会话` 的搜索框接手。 */}
        {!searchOpen && (
          <button
            onClick={openSearch}
            className="ml-auto flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
            data-tip="搜索"
            aria-label="搜索"
          >
            <SearchIcon className="h-4 w-4" />
          </button>
        )}
        <button
          onClick={onClose}
          className={`${searchOpen ? "ml-auto" : ""} flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover`}
          data-tip="收起侧边栏"
          aria-label="收起侧边栏"
        >
          <PanelLeftIcon className="h-4 w-4" />
        </button>
      </div>

      {searchOpen ? (
        <div
          ref={searchBoxRef}
          className="mx-3 mb-2 flex items-center gap-1.5 rounded-md border border-accent bg-canvas px-3 py-1.5"
        >
          <SearchIcon className="h-3.5 w-3.5 shrink-0 text-muted" />
          <input
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") closeSearch();
            }}
            placeholder={deepEnabled ? "搜索项目或会话名称" : "搜索会话名称"}
            className="min-w-0 flex-1 bg-transparent text-[13px] text-ink outline-none placeholder:text-muted"
            aria-label={deepEnabled ? "搜索项目或会话名称" : "搜索会话名称"}
          />
          <button
            onClick={closeSearch}
            className="shrink-0 cursor-pointer text-muted hover:text-ink"
            data-tip="关闭搜索"
            aria-label="关闭搜索"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>
      ) : (
        <button
          onClick={onCreate}
          className="mx-3 mb-2 flex cursor-pointer items-center justify-center gap-1.5 rounded-md border border-line bg-canvas px-3 py-1.5 text-[13px] text-ink hover:border-accent hover:bg-hover"
          data-tip={
            selectedProjectId
              ? "在当前选中的项目下新建会话"
              : "新建一条未分组会话（用设置里的全局工作目录）"
          }
        >
          <NewSessionIcon className="h-3.5 w-3.5 shrink-0" />
          新会话
        </button>
      )}

      {/* 项目区和会话区各自滚动：标题行固定，滚轮只带动标题下面的列表
          （用户 2026-11-17 定的）。会话列表吃剩余高度；项目区保持自身高度，
          最多 45vh，项目多时自己滚，不把会话区挤扁（2026-11-17）。 */}
      <div className="flex min-h-0 flex-1 flex-col px-2 pb-2">
        {deepEnabled && (
          <section className="mb-2 flex shrink-0 flex-col">
            <div className="group relative flex shrink-0 items-center gap-0.5 rounded px-1.5 py-1 text-[13px] text-ink transition-colors hover:bg-hover">
              <button
                onClick={() => setProjectsOpen((v) => !v)}
                className="flex min-w-0 flex-1 cursor-pointer items-center gap-1 text-left"
                data-tip={projectsOpen ? "收起项目区" : "展开项目区"}
              >
                <span className="truncate group-hover:font-semibold">项目区</span>
                {/* 状态箭头只在悬停时淡入；始终占位，文字不会因为它的出现而横跳。
                    收起指右、展开指下。 */}
                {projectsOpen ? (
                  <ChevronDown className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
                ) : (
                  <ChevronRight className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
                )}
              </button>

              <div data-view-menu className="relative shrink-0">
                <button
                  onClick={() => setViewMenuOpen((v) => !v)}
                  className={`${toolBtn} ${viewMenuOpen ? "bg-selected" : ""}`}
                  data-tip={`视图：${VIEW_OPTIONS.find((o) => o.value === view)?.label ?? ""}`}
                  aria-label={`视图：${VIEW_OPTIONS.find((o) => o.value === view)?.label ?? ""}`}
                >
                  <ViewOptionsIcon className="h-3.5 w-3.5" />
                </button>

                {viewMenuOpen && (
                  <PopMenu
                    label="视图"
                    onClose={() => setViewMenuOpen(false)}
                    className="absolute right-0 top-full z-20 mt-1 w-44 normal-case tracking-normal"
                  >
                    {VIEW_OPTIONS.map((o) => {
                      const Ico = o.icon;
                      return (
                        <PopMenuItem
                          key={o.value}
                          icon={<Ico className="h-3.5 w-3.5" />}
                          checked={view === o.value}
                          onClick={() => {
                            setView(o.value);
                            setViewMenuOpen(false);
                          }}
                        >
                          {o.label}
                        </PopMenuItem>
                      );
                    })}
                  </PopMenu>
                )}
              </div>

              {view !== "archived" && (
                <button
                  onClick={onCreateProject}
                  className={toolBtn}
                  data-tip="新建项目"
                  aria-label="新建项目"
                >
                  <NewProjectIcon className="h-3.5 w-3.5" />
                </button>
              )}
            </div>

            {projectsOpen && (
              <div className="relative max-h-[45vh] overflow-x-hidden overflow-y-auto">
                {/* 项目树里的会话行也共用流动选中块；它是这个滚动区的子元素。 */}
                <FlowingSelection />
                {liveList.length + archivedList.length === 0 ? (
                  <div className="px-2 py-1 text-[11px] leading-relaxed text-muted">
                    {q
                      ? "没有匹配的项目。"
                      : view === "archived"
                        ? "还没有归档项目。"
                        : "还没有项目。点上面的 + 新建，选一个目录。"}
                  </div>
                ) : (
                  <>
                    {liveList.map(renderProject)}
                    {archivedList.map(renderProject)}
                  </>
                )}
              </div>
            )}
          </section>
        )}

        <section className="flex min-h-7 flex-initial flex-col">
          {(newSessions.length > 0 || pinnedList.length > 0 || groups.length > 0) && (
            <div className="-mx-2 mb-1 shrink-0 bg-panel px-4 py-1 text-[11px] uppercase tracking-wider text-muted">
              {recentHeading}
            </div>
          )}

          <div
            ref={scrollRef}
            onScroll={updateRecentHeading}
            className="relative min-h-0 flex-1 overflow-x-hidden overflow-y-auto"
          >
            <FlowingSelection />
            {emptyHint && (
              <div className="px-2 py-3 text-[11px] leading-relaxed text-muted">{emptyHint}</div>
            )}

            {/* 未分组的空白「新会话」是这个界面的一种状态，永远排在置顶会话
                前面（用户 2026-11-19 定）。项目下的空白会话在项目树里排最前，
                不进这里。 */}
            {newSessions.map((s) => renderSession(s))}

            {/* 置顶会话整体浮在最上面，不归日期分组（也不加分区标题）。 */}
            {pinnedList.map((s) => renderSession(s))}

            {groups.map(([key, list]) => (
              <div
                key={key}
                ref={(el) => {
                  if (el) groupEls.current.set(key, el);
                  else groupEls.current.delete(key);
                }}
              >
                {list.map((s) => renderSession(s))}
              </div>
            ))}
          </div>
        </section>
      </div>

      {notice && (
        <div className="shrink-0 px-2 pb-2">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}
    </aside>
  );
}
