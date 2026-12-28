import {
  useEffect,
  useRef,
  useState,
  type Dispatch,
  type MouseEvent as ReactMouseEvent,
  type RefObject,
  type SetStateAction,
} from "react";
import { errText } from "../lib/ipc";
import { skillOwnershipLabel, skillScopeLabel } from "../lib/skill-labels";
import {
  AUTOMATION_VIEWS,
  GLOBAL_FILTER_KEY,
  defaultSkillFilter,
  filterDrafts,
  filterSkills,
  isScopeSelected,
  writeSkillFilter,
  type AutomationView,
  type SkillFilter,
} from "../lib/skill-filter";
import { PREF_KEYS, readFlag, writeFlag } from "../lib/sidebar-prefs";
import { readSkillPins, writeSkillPins } from "../lib/skill-pins";
import type {
  ArchivedSkillListItem,
  Project,
  SkillDraftListItem,
  SkillListItem,
  SkillOrigin,
  SkillScope,
} from "../types";
import { Notice, type NoticeData } from "./Notice";
import { PopMenu, PopMenuDivider, PopMenuItem } from "./PopMenu";
import { KivaiWordmark } from "./Wordmark";
import {
  CheckIcon,
  ChevronDown,
  ChevronRight,
  EllipsisIcon,
  FilterIcon,
  FolderIcon,
  PanelLeftIcon,
  PinIcon,
  PinOffIcon,
  PlusIcon,
  SearchIcon,
  SkillImportIcon,
  TrashIcon,
  XIcon,
} from "./icons";

/**
 * 一条技能在界面里的稳定身份：项目 + 来源 + 目录名。
 *
 * 管理侧栏可能同时列出多个项目的技能，同名技能完全可能出现在不同项目里；
 * 只看「来源 + 目录名」会把它们当成同一条，选中态和 React key 都会串。
 * 全局技能的 `projectId` 是 `null`。
 */
export function skillKey(
  projectId: string | null,
  origin: string,
  dirName: string,
): string {
  return `${projectId ?? GLOBAL_FILTER_KEY}:${origin}:${dirName}`;
}

function scopeLabel(
  skill: Pick<SkillListItem, "scope" | "projectName">,
): string {
  return skillScopeLabel(skill.scope, skill.projectName);
}

/** 来源对应的作用域：全局根来的就是全局，其余都是项目。 */
function originScope(origin: SkillOrigin): SkillScope {
  return origin === "global" ? "global" : "project";
}

/**
 * 分区标题行被搜索框顶替后的那一行。外观和项目/会话的搜索框一致：
 * 放大镜 + 输入框 + ✕，Esc 也能收起（用户 2026-11-16 定的）。
 */
function SearchRow({
  boxRef,
  value,
  placeholder,
  onChange,
  onClose,
}: {
  boxRef: RefObject<HTMLDivElement | null>;
  value: string;
  placeholder: string;
  onChange: (value: string) => void;
  onClose: () => void;
}) {
  return (
    <div
      ref={boxRef}
      className="mb-0.5 flex shrink-0 items-center gap-1.5 rounded-md border border-accent bg-canvas px-2.5 py-1"
    >
      <SearchIcon className="h-3.5 w-3.5 shrink-0 text-muted" />
      <input
        autoFocus
        value={value}
        onChange={(e) => onChange(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose();
        }}
        placeholder={placeholder}
        className="min-w-0 flex-1 bg-transparent text-[13px] text-ink outline-none placeholder:text-muted"
        aria-label={placeholder}
      />
      <button
        onClick={onClose}
        className="shrink-0 cursor-pointer text-muted hover:text-ink"
        data-tip="关闭搜索"
        aria-label="关闭搜索"
      >
        <XIcon className="h-3.5 w-3.5" />
      </button>
    </div>
  );
}

/**
 * 技能/待审核的空态提示。句子里内嵌一个漏斗图标（**纯展示**，不响应点击），
 * 和品牌行的筛选按钮对得上，用户知道去哪儿改。
 */
function FilterHint({ before, after }: { before: string; after: string }) {
  return (
    <div className="px-2 py-1 text-[11px] leading-relaxed text-muted">
      {before}
      <FilterIcon
        aria-hidden
        className="mx-0.5 inline h-3 w-3 -translate-y-px"
      />
      {after}
    </div>
  );
}

/** 自动化下面的三项；筛选浮窗和自动化分区共用同一份文案。 */
const AUTOMATION_OPTIONS: {
  key: AutomationView;
  label: string;
  note: string;
}[] = [
  {
    key: "review",
    label: "自动沉淀",
    note: "一轮结束后评审轨迹，写成待审核草稿",
  },
  {
    key: "curator",
    label: "技能维护",
    note: "长期没用就标过期，可选自动归档",
  },
  {
    key: "index",
    label: "提示词索引",
    note: "每轮注入的技能清单，控制条数",
  },
];

const FILTER_ROW =
  "flex w-full min-w-0 cursor-pointer items-center gap-2 rounded-md text-left text-[12px] outline-none transition-colors";

/**
 * 筛选行的右侧状态：勾 / 横杠 / 留白。
 *
 * 二级列表的父行（项目技能、自动化）不自己勾选，只显示「子项全选 / 选了一部分」
 * 的状态；点击仍然是展开/收起。
 */
function FilterMark({
  checked,
  mixed = false,
}: {
  checked: boolean;
  mixed?: boolean;
}) {
  if (mixed) {
    return (
      <span className="flex h-3.5 w-3.5 shrink-0 items-center justify-center text-accent">
        <span className="h-[2px] w-2.5 rounded-full bg-current" />
      </span>
    );
  }
  return checked ? (
    <CheckIcon className="h-3.5 w-3.5 shrink-0 text-accent" />
  ) : (
    <span className="h-3.5 w-3.5 shrink-0" />
  );
}

/** 可直接勾选的一行。`indent` 给二级列表里的子项用。 */
function FilterLeaf({
  label,
  checked,
  onClick,
  indent = false,
  title,
}: {
  label: string;
  checked: boolean;
  onClick: () => void;
  indent?: boolean;
  title?: string;
}) {
  return (
    <button
      type="button"
      role="menuitemcheckbox"
      aria-checked={checked}
      title={title}
      onClick={onClick}
      className={`${FILTER_ROW} ${
        checked
          ? "bg-selected text-ink hover:bg-selected"
          : "text-ink hover:bg-hover"
      } ${indent ? "py-1.5 pl-5 pr-2.5" : "px-2.5 py-2"}`}
    >
      <span className="min-w-0 flex-1 truncate">{label}</span>
      <FilterMark checked={checked} />
    </button>
  );
}

/** 带二级列表的父行：右侧同时显示子项状态和展开箭头。 */
function FilterBranch({
  label,
  all,
  some,
  expanded,
  onClick,
}: {
  label: string;
  all: boolean;
  some: boolean;
  expanded: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      role="menuitem"
      aria-expanded={expanded}
      onClick={onClick}
      className={`${FILTER_ROW} px-2.5 py-2 text-ink hover:bg-hover`}
    >
      <span className="min-w-0 flex-1 truncate">{label}</span>
      <FilterMark checked={all} mixed={some} />
      {expanded ? (
        <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted" />
      ) : (
        <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted" />
      )}
    </button>
  );
}

/**
 * 左栏的「技能」面孔。和项目/会话、子 Agent 共用同一栏、同一个宽度、同一套
 * 外观（品牌行、`bg-panel`、左上圆角、分区标题行）。
 *
 * 四块：**在用技能**列出筛选勾选的项目 + 全局技能（全局始终读进来，取消勾选只
 * 影响显示，因为要和项目做同名比较）；**归档技能**列出筛选范围内已经进了
 * `.archive/` 的记录（只在筛选里勾了「归档技能」时才有这一块，App 也只在那时
 * 才读）；**待审核**列出模型写进 `.drafts/` 还没采纳的草稿（全局草稿只在勾选
 * 全局时读）；**自动化**里是「自动沉淀」「技能维护」「提示词索引」三块设置。
 * 选中一条之后主区域换成编辑器（`SkillEditorPanel`）或设置面板
 * （`SkillAutomationPanel`）。
 *
 * 品牌行的漏斗控制显示范围（2026-11-17 第二次定稿）：项目/全局的选择同时筛
 * 「在用技能」「归档技能」和「待审核」，自动化三项只筛自动化分区。浮窗按 SXS
 * 那种纵向列表：全部选中（全选 / 再点全不选）、项目技能（就地展开项目清单）、
 * 全局技能、归档技能、自动化（就地展开三项）、重置筛选条件。项目 + 全局一个
 * 都没选时，各块仍然显示，内容区换成一句「请在筛选 [漏斗] 中勾选」的提示
 * （2026-11-17 定）；自动化一个没选时自动化分区隐藏，归档技能没勾时整块不显示。
 * 默认只选全局技能 + 自动沉淀 / 技能维护，提示词索引、所有项目和归档技能默认
 * 不选。
 *
 * 被项目同名技能盖住的全局条目仍然列出来（虚线感 + 一行说明）——用户可能要
 * 改它或者归档它。覆盖判定只按**勾选的项目**算，不做跨项目并集：没勾选的项目
 * 不影响全局条目的状态。同名冲突的那几条照常可点，编辑器里会标明模型读不了。
 */
export function SkillsSidebar({
  skills,
  drafts,
  archived,
  projects,
  filter,
  setFilter,
  selectedKey,
  selectedDraftKey,
  selectedArchivedKey,
  selectedAutomation,
  width,
  onSelect,
  onSelectDraft,
  onSelectArchived,
  onSelectAutomation,
  onImportSkills,
  onCreateSkill,
  onRevealSkill,
  onRevealArchived,
  onDeleteArchived,
  onClose,
  notice,
  onDismissNotice,
}: {
  skills: SkillListItem[];
  drafts: SkillDraftListItem[];
  /** 筛选范围内的归档记录；只在勾选「归档技能」时由 App 读。 */
  archived: ArchivedSkillListItem[];
  /** 所有在建项目；筛选里的「项目技能」给它们各留一个勾选项。 */
  projects: Project[];
  /**
   * 当前筛选。状态由 App 持有：App 按它决定读哪些项目（懒加载），这里只负责
   * 浮窗交互和展示层的过滤。`skills` / `drafts` 已经只包含读取范围，
   * 这里的过滤只用来隐藏「读了但没勾选显示」的全局条目。
   */
  filter: SkillFilter;
  setFilter: Dispatch<SetStateAction<SkillFilter>>;
  /** 当前正在编辑的技能，`skillKey(projectId, origin, dirName)`。 */
  selectedKey: string | null;
  /** 当前正在审核的草稿，`skillKey(projectId, origin, dirName)`。 */
  selectedDraftKey: string | null;
  /** 当前正在预览的归档，`skillKey(projectId, origin, archiveName)`。 */
  selectedArchivedKey: string | null;
  /** 主区正在看哪一块自动化设置；null = 没在看。 */
  selectedAutomation: AutomationView | null;
  width: number;
  onSelect: (skill: SkillListItem) => void;
  onSelectDraft: (draft: SkillDraftListItem) => void;
  onSelectArchived: (skill: ArchivedSkillListItem) => void;
  onSelectAutomation: (view: AutomationView) => void;
  /** 「在用技能」标题行右侧的导入入口。 */
  onImportSkills: () => void;
  /** 导入图标旁的 `＋`：主区打开新建技能页（用户 2026-12-11 定）。 */
  onCreateSkill: () => void;
  /** 行尾 `··· → 打开文件夹`（在用技能）。 */
  onRevealSkill: (skill: SkillListItem) => void;
  /** 行尾 `··· → 打开文件夹`（归档技能）。 */
  onRevealArchived: (skill: ArchivedSkillListItem) => void;
  /** 归档技能 `··· → 删除`；调用方负责真正删除，这边先弹确认框。 */
  onDeleteArchived: (skill: ArchivedSkillListItem) => Promise<void>;
  onClose: () => void;
  /** 技能界面的提示（读列表/读正文失败、保存/采纳回执）。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  const [skillsOpen, setSkillsOpen] = useState(() =>
    readFlag(PREF_KEYS.skillsSectionOpen, true),
  );
  const [archivedOpen, setArchivedOpen] = useState(() =>
    readFlag(PREF_KEYS.archivedSectionOpen, true),
  );
  const [draftsOpen, setDraftsOpen] = useState(() =>
    readFlag(PREF_KEYS.draftsSectionOpen, true),
  );
  const [automationOpen, setAutomationOpen] = useState(() =>
    readFlag(PREF_KEYS.automationSectionOpen, true),
  );
  useEffect(() => {
    writeFlag(PREF_KEYS.skillsSectionOpen, skillsOpen);
  }, [skillsOpen]);
  useEffect(() => {
    writeFlag(PREF_KEYS.archivedSectionOpen, archivedOpen);
  }, [archivedOpen]);
  useEffect(() => {
    writeFlag(PREF_KEYS.draftsSectionOpen, draftsOpen);
  }, [draftsOpen]);
  useEffect(() => {
    writeFlag(PREF_KEYS.automationSectionOpen, automationOpen);
  }, [automationOpen]);

  // 筛选浮窗。选择本身和左栏的展开状态一样要记住；搜索内容不记。
  const [filterOpen, setFilterOpen] = useState(false);
  const [filterProjectsOpen, setFilterProjectsOpen] = useState(false);
  const [filterAutomationOpen, setFilterAutomationOpen] = useState(false);
  const filterRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    writeSkillFilter(filter);
  }, [filter]);
  useEffect(() => {
    if (!filterOpen) return;
    function onDown(e: MouseEvent) {
      if (filterRef.current?.contains(e.target as Node)) return;
      setFilterOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [filterOpen]);
  // 浮窗收起后下次重新点开，二级列表回到收起状态（和 Excel 的筛选一样）。
  useEffect(() => {
    if (filterOpen) return;
    setFilterProjectsOpen(false);
    setFilterAutomationOpen(false);
  }, [filterOpen]);

  // 当前项目里实际被选中的有几个。删掉的项目可能还留在存下来的 id 里，
  // 计算全选/半选时只看现在还在列表里的项目。
  const selectedProjectCount = projects.filter((project) =>
    filter.projects.includes(project.id),
  ).length;
  const projectsAll = projects.every((project) =>
    filter.projects.includes(project.id),
  );
  const projectsSome = selectedProjectCount > 0 && !projectsAll;
  const automationAll = AUTOMATION_VIEWS.every((view) =>
    filter.automation.includes(view),
  );
  const automationSome =
    filter.automation.length > 0 && !automationAll;
  const allSelected =
    filter.global && projectsAll && filter.archived && automationAll;
  // 项目 + 全局一个都没选时，技能和待审核两块**仍然显示**，内容区换成一句
  // 提示（2026-11-17 定）；不再整块隐藏。
  const nothingSelected = !filter.global && selectedProjectCount === 0;

  function selectAll() {
    if (allSelected) {
      setFilter({
        projects: [],
        global: false,
        archived: false,
        automation: [],
      });
      return;
    }
    setFilter({
      projects: projects.map((project) => project.id),
      global: true,
      archived: true,
      automation: [...AUTOMATION_VIEWS],
    });
  }

  function toggleProject(projectId: string) {
    setFilter((prev) => ({
      ...prev,
      projects: prev.projects.includes(projectId)
        ? prev.projects.filter((id) => id !== projectId)
        : [...prev.projects, projectId],
    }));
  }

  function toggleGlobal() {
    setFilter((prev) => ({ ...prev, global: !prev.global }));
  }

  function toggleArchived() {
    setFilter((prev) => ({ ...prev, archived: !prev.archived }));
    // 整块要藏起来时把搜索一起收掉，免得下次勾回来还停在半截搜索框上。
    if (filter.archived) {
      setArchivedSearchOpen(false);
      setArchivedQuery("");
    }
  }

  function toggleAutomation(view: AutomationView) {
    setFilter((prev) => ({
      ...prev,
      automation: prev.automation.includes(view)
        ? prev.automation.filter((item) => item !== view)
        : [...prev.automation, view],
    }));
  }

  function resetFilter() {
    setFilter(defaultSkillFilter());
  }

  // 三块各自独立的搜索（技能/草稿 2026-11-16 定，归档 2026-11-17 补）：搜索
  // 图标平时藏着，鼠标移到标题行才出现；点开之后这一行换成搜索框，和项目/会话
  // 的搜索逻辑一致——打开时展开该分区，空着点别处收起，有内容时保留（免得点
  // 结果时筛选丢了）。
  const [skillsSearchOpen, setSkillsSearchOpen] = useState(false);
  const [skillsQuery, setSkillsQuery] = useState("");
  const skillsSearchRef = useRef<HTMLDivElement>(null);
  const [draftsSearchOpen, setDraftsSearchOpen] = useState(false);
  const [draftsQuery, setDraftsQuery] = useState("");
  const draftsSearchRef = useRef<HTMLDivElement>(null);
  const [archivedSearchOpen, setArchivedSearchOpen] = useState(false);
  const [archivedQuery, setArchivedQuery] = useState("");
  const archivedSearchRef = useRef<HTMLDivElement>(null);

  function openSkillsSearch() {
    setSkillsOpen(true);
    setSkillsSearchOpen(true);
  }

  function closeSkillsSearch() {
    setSkillsSearchOpen(false);
    setSkillsQuery("");
  }

  function openDraftsSearch() {
    setDraftsOpen(true);
    setDraftsSearchOpen(true);
  }

  function closeDraftsSearch() {
    setDraftsSearchOpen(false);
    setDraftsQuery("");
  }

  function openArchivedSearch() {
    setArchivedOpen(true);
    setArchivedSearchOpen(true);
  }

  function closeArchivedSearch() {
    setArchivedSearchOpen(false);
    setArchivedQuery("");
  }

  useEffect(() => {
    if (!skillsSearchOpen) return;
    function onDown(e: MouseEvent) {
      if (skillsSearchRef.current?.contains(e.target as Node)) return;
      if (skillsQuery.trim()) return;
      setSkillsSearchOpen(false);
      setSkillsQuery("");
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [skillsSearchOpen, skillsQuery]);

  useEffect(() => {
    if (!draftsSearchOpen) return;
    function onDown(e: MouseEvent) {
      if (draftsSearchRef.current?.contains(e.target as Node)) return;
      if (draftsQuery.trim()) return;
      setDraftsSearchOpen(false);
      setDraftsQuery("");
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [draftsSearchOpen, draftsQuery]);

  useEffect(() => {
    if (!archivedSearchOpen) return;
    function onDown(e: MouseEvent) {
      if (archivedSearchRef.current?.contains(e.target as Node)) return;
      if (archivedQuery.trim()) return;
      setArchivedSearchOpen(false);
      setArchivedQuery("");
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [archivedSearchOpen, archivedQuery]);

  // 置顶（2026-11-23）：只把条目浮到「在用技能」最上面，和置顶会话一样整体
  // 上浮、不做单独分区；和 `.state` 里的「固定」不是一回事（见 skill-pins.ts）。
  const [pins, setPins] = useState<Set<string>>(() => readSkillPins());
  useEffect(() => {
    writeSkillPins(pins);
  }, [pins]);

  // 行尾 `···` 浮层：在用技能和归档技能共用一套，`kind` 区分是哪一区。
  // 浮层用 fixed 定位跟着按钮走，和会话的操作菜单一致。
  const [menu, setMenu] = useState<{
    kind: "skill" | "archived";
    key: string;
    top: number;
    right: number;
  } | null>(null);
  useEffect(() => {
    if (!menu) return;
    function onDown(e: MouseEvent) {
      if ((e.target as HTMLElement).closest("[data-skill-menu]")) return;
      setMenu(null);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [menu]);
  // fixed 浮层不跟滚动，缩放/滚动就收起来（和会话菜单一样）。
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

  function openMenu(
    kind: "skill" | "archived",
    key: string,
    e: ReactMouseEvent<HTMLButtonElement>,
  ) {
    if (menu?.kind === kind && menu.key === key) {
      setMenu(null);
      return;
    }
    const rect = e.currentTarget.getBoundingClientRect();
    setMenu({
      kind,
      key,
      top: rect.bottom + 4,
      right: window.innerWidth - rect.right,
    });
  }

  function togglePin(key: string) {
    setPins((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
    setMenu(null);
  }

  // 归档删除的二次确认。
  const [pendingDelete, setPendingDelete] =
    useState<ArchivedSkillListItem | null>(null);
  const [deleteBusy, setDeleteBusy] = useState(false);
  const [deleteError, setDeleteError] = useState<string | null>(null);
  async function confirmDeleteArchived() {
    if (!pendingDelete) return;
    setDeleteBusy(true);
    setDeleteError(null);
    try {
      await onDeleteArchived(pendingDelete);
      setPendingDelete(null);
    } catch (e) {
      setDeleteError(errText(e));
    } finally {
      setDeleteBusy(false);
    }
  }

  // 先按筛选里的项目/全局收窄，再按搜索命中。
  // 技能按显示名/目录名/描述/作用域/所属项目命中，草稿按显示名/目录名/描述/
  // 来源/所属项目命中。
  const selectedSkills = filterSkills(skills, filter);
  const selectedDrafts = filterDrafts(drafts, filter);

  const skillQ = skillsQuery.trim().toLowerCase();
  const skillHit = (s: SkillListItem) =>
    !skillQ ||
    s.name.toLowerCase().includes(skillQ) ||
    s.dirName.toLowerCase().includes(skillQ) ||
    s.description.toLowerCase().includes(skillQ) ||
    scopeLabel(s).toLowerCase().includes(skillQ) ||
    (s.scope === "project" &&
      skillOwnershipLabel(s.origin).toLowerCase().includes(skillQ));
  // 置顶的浮到最上面；两组内部保持原来的顺序（Array 排序在现代引擎里稳定）。
  const visibleSkills = selectedSkills.filter(skillHit).sort((a, b) => {
    const ap = pins.has(skillKey(a.projectId, a.origin, a.dirName)) ? 0 : 1;
    const bp = pins.has(skillKey(b.projectId, b.origin, b.dirName)) ? 0 : 1;
    return ap - bp;
  });

  const draftQ = draftsQuery.trim().toLowerCase();
  const draftHit = (d: SkillDraftListItem) =>
    !draftQ ||
    d.name.toLowerCase().includes(draftQ) ||
    d.dirName.toLowerCase().includes(draftQ) ||
    d.description.toLowerCase().includes(draftQ) ||
    skillScopeLabel(d.scope, d.projectName).toLowerCase().includes(draftQ) ||
    (d.source || "模型草稿").toLowerCase().includes(draftQ);
  const visibleDrafts = selectedDrafts.filter(draftHit);

  // 归档：App 读取时已经只读勾选的项目 + 全局，这里再按同一份筛选收一遍
  // （用户在 App 读回之前又动了勾选时也不会露出不该显示的条目）。
  const selectedArchived = archived.filter((item) =>
    isScopeSelected(item.projectId, filter),
  );

  // 归档按显示名/目录名/描述/作用域/归档时间命中。
  const archivedQ = archivedQuery.trim().toLowerCase();
  const archivedHit = (item: ArchivedSkillListItem) =>
    !archivedQ ||
    item.name.toLowerCase().includes(archivedQ) ||
    item.dirName.toLowerCase().includes(archivedQ) ||
    item.description.toLowerCase().includes(archivedQ) ||
    item.archivedAt.toLowerCase().includes(archivedQ) ||
    skillScopeLabel(
      originScope(item.origin),
      item.projectName,
    ).toLowerCase().includes(archivedQ);
  const visibleArchived = selectedArchived.filter(archivedHit);

  const header =
    "group relative flex shrink-0 items-center gap-0.5 rounded px-1.5 py-1 text-[13px] text-ink transition-colors hover:bg-hover";
  const headerButton =
    "flex min-w-0 flex-1 cursor-pointer items-center gap-1 text-left";

  return (
    <aside
      style={{ width }}
      className="sidebar-in flex shrink-0 flex-col overflow-hidden rounded-tl-[10px] bg-panel"
      data-surface="panel"
    >
      <div className="flex min-w-0 items-center gap-2 px-3 py-3">
        <img
          src="/logo-transparent.png"
          alt=""
          draggable={false}
          className="h-5 w-5 shrink-0"
        />
        <KivaiWordmark className="text-[15px]" />
        <div ref={filterRef} className="relative ml-auto shrink-0">
          <button
            onClick={() => setFilterOpen((open) => !open)}
            className={`flex h-6 w-6 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover ${
              filterOpen ? "bg-selected" : ""
            }`}
            data-tip="筛选显示范围"
            aria-label="筛选显示范围"
            aria-haspopup="menu"
            aria-expanded={filterOpen}
          >
            <FilterIcon className="h-4 w-4" />
          </button>
          {filterOpen && (
            <PopMenu
              label="筛选显示范围"
              className="absolute right-0 top-full z-40 mt-1 w-52"
            >
              <FilterLeaf
                label="全部选中"
                checked={allSelected}
                onClick={selectAll}
              />
              <PopMenuDivider />

              <FilterBranch
                label="项目技能"
                all={projects.length > 0 && projectsAll}
                some={projectsSome}
                expanded={filterProjectsOpen}
                onClick={() => setFilterProjectsOpen((open) => !open)}
              />
              {filterProjectsOpen && (
                <div
                  role="group"
                  aria-label="项目技能"
                  className="mb-1 ml-3 max-h-[32vh] overflow-y-auto border-l border-line/70 pl-1"
                >
                  {projects.length === 0 ? (
                    <div className="px-2.5 py-1.5 text-[11px] text-muted">
                      还没有在建项目
                    </div>
                  ) : (
                    projects.map((project) => (
                      <FilterLeaf
                        key={project.id}
                        label={project.name}
                        title={project.name}
                        checked={filter.projects.includes(project.id)}
                        onClick={() => toggleProject(project.id)}
                        indent
                      />
                    ))
                  )}
                </div>
              )}
              <FilterLeaf
                label="全局技能"
                checked={filter.global}
                onClick={toggleGlobal}
              />
              <FilterLeaf
                label="归档技能"
                title="左栏「归档技能」分区；项目/全局的勾选也筛它"
                checked={filter.archived}
                onClick={toggleArchived}
              />

              <PopMenuDivider />
              <FilterBranch
                label="自动化"
                all={automationAll}
                some={automationSome}
                expanded={filterAutomationOpen}
                onClick={() => setFilterAutomationOpen((open) => !open)}
              />
              {filterAutomationOpen && (
                <div
                  role="group"
                  aria-label="自动化"
                  className="mb-1 ml-3 border-l border-line/70 pl-1"
                >
                  {AUTOMATION_OPTIONS.map((item) => (
                    <FilterLeaf
                      key={item.key}
                      label={item.label}
                      checked={filter.automation.includes(item.key)}
                      onClick={() => toggleAutomation(item.key)}
                      indent
                    />
                  ))}
                </div>
              )}

              <PopMenuDivider />
              <button
                type="button"
                role="menuitem"
                onClick={resetFilter}
                className={`${FILTER_ROW} px-2.5 py-2 text-muted hover:bg-hover hover:text-ink`}
              >
                重置筛选条件
              </button>
            </PopMenu>
          )}
        </div>
        <button
          onClick={onClose}
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
          data-tip="收起侧边栏"
          aria-label="收起侧边栏"
        >
          <PanelLeftIcon className="h-4 w-4" />
        </button>
      </div>

      <div className="flex min-h-0 flex-1 flex-col px-2 pb-3">
        {/* 三个分区的标题行都固定，滚轮只带动标题下面的条目（用户 2026-11-17
            定的）。只有技能列表吃剩余高度；待审核和自动化保持自身高度，草稿
            特别多时在 30vh 内自己滚，不会再被上面的技能列表挤扁（2026-11-17）。 */}
        {/* ── 技能 ─────────────────────────────────────────── */}
        <section className="flex min-h-7 flex-initial flex-col">
        {skillsSearchOpen ? (
          <SearchRow
            boxRef={skillsSearchRef}
            value={skillsQuery}
            placeholder="搜索在用技能"
            onChange={setSkillsQuery}
            onClose={closeSkillsSearch}
          />
        ) : (
          <div className={header}>
            <button
              onClick={() => setSkillsOpen((v) => !v)}
              className={headerButton}
              data-tip={skillsOpen ? "收起在用技能" : "展开在用技能"}
            >
              <span className="truncate group-hover:font-semibold">在用技能</span>
              {skillsOpen ? (
                <ChevronDown className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              ) : (
                <ChevronRight className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              )}
            </button>
            <button
              onClick={openSkillsSearch}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink opacity-0 transition-opacity hover:bg-selected focus-visible:opacity-100 group-hover:opacity-100"
              data-tip="搜索在用技能"
              aria-label="搜索在用技能"
            >
              <SearchIcon className="h-3.5 w-3.5" />
            </button>
            <button
              onClick={onImportSkills}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink opacity-0 transition-opacity hover:bg-selected focus-visible:opacity-100 group-hover:opacity-100"
              data-tip="技能导入"
              aria-label="技能导入"
            >
              <SkillImportIcon className="h-3.5 w-3.5" />
            </button>
            <button
              onClick={onCreateSkill}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink opacity-0 transition-opacity hover:bg-selected focus-visible:opacity-100 group-hover:opacity-100"
              data-tip="新建技能"
              aria-label="新建技能"
            >
              <PlusIcon className="h-3.5 w-3.5" />
            </button>
          </div>
        )}

        {skillsOpen && (
          <div className="mt-0.5 min-h-0 flex-1 overflow-y-auto">
            {nothingSelected ? (
              <FilterHint
                before="未选中任何项目/全局技能，请在筛选"
                after="中勾选"
              />
            ) : selectedSkills.length === 0 ? (
              <FilterHint
                before="当前的项目/全局下没有技能，可在筛选"
                after="中更换"
              />
            ) : visibleSkills.length === 0 ? (
              <div className="px-2 py-1 text-[11px] leading-relaxed text-muted">
                没有匹配「{skillsQuery.trim()}」的技能。
              </div>
            ) : (
              <div className="mt-0.5">
                {visibleSkills.map((s) => {
                  const key = skillKey(s.projectId, s.origin, s.dirName);
                  const active = key === selectedKey;
                  const pinned = pins.has(key);
                  const menuOpen = menu?.kind === "skill" && menu.key === key;
                  const ownership =
                    s.scope === "project" ? skillOwnershipLabel(s.origin) : "";
                  const flags = [
                    !s.enabled ? "已停用" : "",
                    s.origin === "agents" ? (s.managed ? "已托管" : "只读") : "",
                    s.pinned ? "固定" : "",
                    s.locked ? "锁定" : "",
                  ]
                    .filter(Boolean)
                    .join(" · ");
                  const note = `${
                    ownership ? `${ownership} · ` : ""
                  }${
                    s.ambiguous
                      ? "同名冲突，模型读不了"
                      : s.shadowed
                        ? "被项目同名技能覆盖"
                        : s.duplicate
                          ? "同名完全副本，模型只读另一份"
                          : s.description || "没有描述"
                  }${flags ? ` · ${flags}` : ""}`;
                  return (
                    <div
                      key={key}
                      className={`group relative mb-0.5 flex items-center rounded pr-2 ${
                        active ? "bg-selected" : "hover:bg-hover"
                      }`}
                    >
                      <button
                        onClick={() => onSelect(s)}
                        className="flex min-w-0 flex-1 cursor-pointer items-start gap-2 rounded px-2 py-1.5 text-left"
                      >
                        <span
                          className={`mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full ${
                            !s.enabled
                              ? "bg-line"
                              : s.ambiguous
                                ? "bg-danger"
                                : s.shadowed || s.duplicate
                                  ? "bg-line"
                                  : "bg-accent"
                          }`}
                        />
                        <span className="min-w-0 flex-1">
                          <span
                            className={`block truncate text-[13px] ${
                              s.shadowed || !s.enabled
                                ? "text-muted"
                                : "text-ink"
                            } ${active ? "font-medium" : ""}`}
                          >
                            {s.name}
                          </span>
                          <span className="block truncate text-[10px] text-muted">
                            {scopeLabel(s)}
                          </span>
                          <span className="block truncate text-[10px] text-muted/80">
                            {note}
                          </span>
                        </span>
                      </button>
                      {/* 置顶标记占着 `···` 的位置：不悬停时看得到，鼠标一进
                          这一行就让位给操作按钮。 */}
                      {pinned && (
                        <span
                          className={`shrink-0 p-0.5 text-muted/70 ${
                            menuOpen ? "hidden" : "group-hover:hidden"
                          }`}
                        >
                          <PinIcon className="h-3.5 w-3.5" />
                        </span>
                      )}
                      <div
                        data-skill-menu
                        onClick={(e) => e.stopPropagation()}
                        className={`shrink-0 ${
                          menuOpen ? "block" : "hidden group-hover:block"
                        }`}
                      >
                        <button
                          type="button"
                          onClick={(e) => openMenu("skill", key, e)}
                          className="flex cursor-pointer p-0.5 text-muted hover:text-ink"
                          aria-label="技能操作"
                          aria-haspopup="menu"
                          aria-expanded={menuOpen}
                        >
                          <EllipsisIcon className="h-3.5 w-3.5" />
                        </button>
                        {menuOpen && menu && (
                          <PopMenu
                            label="技能操作"
                            className="fixed z-50 w-40"
                            style={{ top: menu.top, right: menu.right }}
                            onClose={() => setMenu(null)}
                          >
                            <PopMenuItem
                              icon={
                                pinned ? <PinOffIcon /> : <PinIcon />
                              }
                              onClick={() => togglePin(key)}
                            >
                              {pinned ? "取消置顶" : "置顶"}
                            </PopMenuItem>
                            <PopMenuItem
                              icon={<FolderIcon />}
                              onClick={() => {
                                setMenu(null);
                                onRevealSkill(s);
                              }}
                            >
                              打开文件夹
                            </PopMenuItem>
                          </PopMenu>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        )}
        </section>

        {/* ── 归档技能 ─────────────────────────────────────── */}
        {filter.archived && (
        <section className="mt-2 flex shrink-0 flex-col">
        {archivedSearchOpen ? (
          <SearchRow
            boxRef={archivedSearchRef}
            value={archivedQuery}
            placeholder="搜索归档技能"
            onChange={setArchivedQuery}
            onClose={closeArchivedSearch}
          />
        ) : (
          <div className={header}>
            <button
              onClick={() => setArchivedOpen((v) => !v)}
              className={headerButton}
              data-tip={archivedOpen ? "收起归档技能" : "展开归档技能"}
            >
              <span className="truncate group-hover:font-semibold">归档技能</span>
              {archivedOpen ? (
                <ChevronDown className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              ) : (
                <ChevronRight className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              )}
            </button>
            <button
              onClick={openArchivedSearch}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink opacity-0 transition-opacity hover:bg-selected focus-visible:opacity-100 group-hover:opacity-100"
              data-tip="搜索归档技能"
              aria-label="搜索归档技能"
            >
              <SearchIcon className="h-3.5 w-3.5" />
            </button>
          </div>
        )}
        {archivedOpen && (
          <div className="mt-0.5 max-h-[30vh] overflow-y-auto">
            {nothingSelected ? (
              <FilterHint
                before="未选中任何项目/全局技能，请在筛选"
                after="中勾选"
              />
            ) : selectedArchived.length === 0 ? (
              <FilterHint
                before="当前的项目/全局下没有归档的技能，可在筛选"
                after="中更换"
              />
            ) : visibleArchived.length === 0 ? (
              <div className="px-2 py-1 text-[11px] leading-relaxed text-muted">
                没有匹配「{archivedQuery.trim()}」的归档技能。
              </div>
            ) : (
              visibleArchived.map((item) => {
                const key = skillKey(
                  item.projectId,
                  item.origin,
                  item.archiveName,
                );
                const active = key === selectedArchivedKey;
                const menuOpen =
                  menu?.kind === "archived" && menu.key === key;
                return (
                  <div
                    key={key}
                    className={`group relative mb-0.5 flex items-center rounded pr-2 ${
                      active ? "bg-selected" : "hover:bg-hover"
                    }`}
                  >
                    <button
                      onClick={() => onSelectArchived(item)}
                      className="flex min-w-0 flex-1 cursor-pointer items-start gap-2 rounded px-2 py-1.5 text-left"
                    >
                      <span className="mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full bg-line" />
                      <span className="min-w-0 flex-1">
                        <span className="block truncate text-[13px] text-ink">
                          {item.name}
                        </span>
                        <span className="block truncate text-[10px] text-muted">
                          {skillScopeLabel(
                            originScope(item.origin),
                            item.projectName,
                          )}{" "}
                          · 归档于 {item.archivedAt}
                        </span>
                        <span className="block truncate text-[10px] text-muted/80">
                          {item.description || "没有描述"}
                        </span>
                      </span>
                    </button>
                    <div
                      data-skill-menu
                      onClick={(e) => e.stopPropagation()}
                      className={`shrink-0 ${
                        menuOpen ? "block" : "hidden group-hover:block"
                      }`}
                    >
                      <button
                        type="button"
                        onClick={(e) => openMenu("archived", key, e)}
                        className="flex cursor-pointer p-0.5 text-muted hover:text-ink"
                        aria-label="归档操作"
                        aria-haspopup="menu"
                        aria-expanded={menuOpen}
                      >
                        <EllipsisIcon className="h-3.5 w-3.5" />
                      </button>
                      {menuOpen && menu && (
                        <PopMenu
                          label="归档操作"
                          className="fixed z-50 w-40"
                          style={{ top: menu.top, right: menu.right }}
                          onClose={() => setMenu(null)}
                        >
                          <PopMenuItem
                            icon={<FolderIcon />}
                            onClick={() => {
                              setMenu(null);
                              onRevealArchived(item);
                            }}
                          >
                            打开文件夹
                          </PopMenuItem>
                          <PopMenuDivider />
                          <PopMenuItem
                            danger
                            icon={<TrashIcon />}
                            onClick={() => {
                              setMenu(null);
                              setDeleteError(null);
                              setPendingDelete(item);
                            }}
                          >
                            删除
                          </PopMenuItem>
                        </PopMenu>
                      )}
                    </div>
                  </div>
                );
              })
            )}
          </div>
        )}
        </section>
        )}

        {/* ── 待审核 ───────────────────────────────────────── */}
        <section className="mt-2 flex shrink-0 flex-col">
        {draftsSearchOpen ? (
          <SearchRow
            boxRef={draftsSearchRef}
            value={draftsQuery}
            placeholder="搜索待审核草稿"
            onChange={setDraftsQuery}
            onClose={closeDraftsSearch}
          />
        ) : (
          <div className={header}>
            <button
              onClick={() => setDraftsOpen((v) => !v)}
              className={headerButton}
              data-tip={draftsOpen ? "收起待审核" : "展开待审核"}
            >
              <span className="truncate group-hover:font-semibold">待审核</span>
              {draftsOpen ? (
                <ChevronDown className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              ) : (
                <ChevronRight className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
              )}
            </button>
            <button
              onClick={openDraftsSearch}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink opacity-0 transition-opacity hover:bg-selected focus-visible:opacity-100 group-hover:opacity-100"
              data-tip="搜索待审核草稿"
              aria-label="搜索待审核草稿"
            >
              <SearchIcon className="h-3.5 w-3.5" />
            </button>
          </div>
        )}

        {draftsOpen && (
          <div className="mt-0.5 max-h-[30vh] overflow-y-auto">
            {nothingSelected ? (
              <FilterHint
                before="未选中任何项目/全局技能，请在筛选"
                after="中勾选"
              />
            ) : selectedDrafts.length === 0 ? (
              <FilterHint
                before="当前的项目/全局下没有待审核的技能，可在筛选"
                after="中更换"
              />
            ) : visibleDrafts.length === 0 ? (
              <div className="px-2 py-1 text-[11px] leading-relaxed text-muted">
                没有匹配「{draftsQuery.trim()}」的待审核草稿。
              </div>
            ) : (
              visibleDrafts.map((d) => {
                const key = skillKey(d.projectId, d.origin, d.dirName);
                const active = key === selectedDraftKey;
                return (
                  <button
                    key={key}
                    onClick={() => onSelectDraft(d)}
                    className={`mb-0.5 flex w-full min-w-0 cursor-pointer items-start gap-2 rounded px-2 py-1.5 text-left ${
                      active ? "bg-selected" : "hover:bg-hover"
                    }`}
                  >
                    <span className="mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full bg-muted" />
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-[13px] text-ink">
                        {d.name}
                      </span>
                      <span className="block truncate text-[10px] text-muted">
                        {skillScopeLabel(d.scope, d.projectName)} ·{" "}
                        {d.source || "模型草稿"}
                        {d.targetExists ? " · 采纳会覆盖已有技能" : ""}
                      </span>
                      <span className="block truncate text-[10px] text-muted/80">
                        {d.description || "没有描述"}
                      </span>
                    </span>
                  </button>
                );
              })
            )}
          </div>
        )}
        </section>

        {/* ── 自动化 ───────────────────────────────────────── */}
        {filter.automation.length > 0 && (
        <section className="mt-2 flex shrink-0 flex-col">
        <div className={header}>
          <button
            onClick={() => setAutomationOpen((v) => !v)}
            className={headerButton}
            data-tip={automationOpen ? "收起自动化" : "展开自动化"}
          >
            <span className="truncate group-hover:font-semibold">自动化</span>
            {automationOpen ? (
              <ChevronDown className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
            ) : (
              <ChevronRight className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
            )}
          </button>
        </div>
        {automationOpen && (
          <div className="mt-0.5">
            {AUTOMATION_OPTIONS.filter((item) =>
              filter.automation.includes(item.key),
            ).map((item) => (
              <button
                key={item.key}
                onClick={() => onSelectAutomation(item.key)}
                className={`mb-0.5 flex w-full min-w-0 cursor-pointer items-start gap-2 rounded px-2 py-1.5 text-left ${
                  selectedAutomation === item.key
                    ? "bg-selected"
                    : "hover:bg-hover"
                }`}
              >
                <span className="mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full bg-accent" />
                <span className="min-w-0 flex-1">
                  <span className="block truncate text-[13px] text-ink">
                    {item.label}
                  </span>
                  <span className="block truncate text-[10px] text-muted">
                    {item.note}
                  </span>
                </span>
              </button>
            ))}
          </div>
        )}
        </section>
        )}
      </div>

      {notice && (
        <div className="shrink-0 px-2 pb-2">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 归档删除的二次确认；按钮顺序和编辑器里那个对话框一致。 */}
      {pendingDelete && (
        <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
          <div className="dialog-card w-[420px] rounded-lg border border-line bg-canvas shadow-2xl">
            <div className="flex items-center justify-between border-b border-line px-4 py-3">
              <span className="min-w-0 truncate font-semibold">
                删除归档 · {pendingDelete.name}
              </span>
              <button
                onClick={() => setPendingDelete(null)}
                disabled={deleteBusy}
                className="shrink-0 cursor-pointer text-muted hover:text-ink disabled:cursor-not-allowed"
                aria-label="关闭"
              >
                <XIcon className="h-4 w-4" />
              </button>
            </div>
            <div className="space-y-3 p-4 text-[12px] leading-relaxed">
              <div>
                会把
                <code className="mx-0.5 rounded bg-hover px-1 py-0.5">
                  .archive/
                </code>
                里的这条归档<strong className="text-ink">彻底删掉</strong>
                ，<strong className="text-danger">删除后不可恢复</strong>。
                还想留着就点「取消」，改用恢复。
              </div>
              {deleteError && (
                <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
                  {deleteError}
                </div>
              )}
              <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
                <button
                  onClick={() => setPendingDelete(null)}
                  disabled={deleteBusy}
                  className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink disabled:cursor-not-allowed"
                >
                  取消
                </button>
                <button
                  onClick={() => void confirmDeleteArchived()}
                  disabled={deleteBusy}
                  className="flex cursor-pointer items-center gap-1.5 rounded bg-danger px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  {deleteBusy ? "删除中…" : "彻底删除"}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </aside>
  );
}
