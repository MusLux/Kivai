import { useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { api, errText } from "../lib/ipc";
import type {
  ExtensionInfo,
  ExtensionList,
  ExtensionModuleInfo,
  TitlebarNode,
} from "../types";
import {
  ArrowDownIcon,
  ArrowUpIcon,
  ChevronRight,
  ModuleIcon,
  PlusIcon,
  RefreshIcon,
  SearchIcon,
  TitlebarManageIcon,
  TrashIcon,
  XIcon,
} from "./icons";
import { ExtensionGlyph } from "./ExtensionGlyph";

/** 根层的伪 id：添加目标 = 标题栏根。 */
const ROOT_TARGET = "__titlebar_root__";

function sortNodes(a: TitlebarNode, b: TitlebarNode) {
  return a.sort - b.sort || a.label.localeCompare(b.label);
}

/**
 * 「管理组件」窗口。
 *
 * 左边改标题栏自己的引用树（组件、模块、工具节点）；右边从扩展里搜索模块
 * 或工具，加入当前选中的目标。两栏分工是这次重做的核心：以前模块/工具用
 * 两个原生下拉选，选完才想起来标题栏长什么样。
 *
 * 这里仍然**只改引用**：扩展包、模块成员和清单都在右侧扩展面板里管理。
 * 标题栏里的模块是加入那一刻的快照；模块下能加的工具只限来源模块当前成员，
 * 后端还会再核一次。插件永远不出现。
 *
 * 所有操作立即写后端，没有「保存」；窗口开着时所有提示都留在横幅里。
 */
export function TitlebarManagerDialog({
  titlebar,
  extensions,
  sessionId,
  onClose,
  onChanged,
}: {
  titlebar: TitlebarNode[];
  extensions: ExtensionList | null;
  sessionId: string | null;
  onClose: () => void;
  /** 节点改完之后重读标题栏和扩展列表（「在标题栏」标记也要更新）。 */
  onChanged: () => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  /** 「恢复默认」的二次确认。开着时它盖住整个管理窗口。 */
  const [confirmRestore, setConfirmRestore] = useState(false);
  const [editing, setEditing] = useState<{ id: string; draft: string } | null>(null);
  const [componentDraft, setComponentDraft] = useState("");
  /** 右栏当前添加到哪个容器：ROOT_TARGET 或组件/模块节点 id。 */
  const [targetId, setTargetId] = useState(ROOT_TARGET);
  const [search, setSearch] = useState("");
  const [collapsedIds, setCollapsedIds] = useState<string[]>([]);
  const searchRef = useRef<HTMLInputElement>(null);
  /**
   * 改名时按 Esc 只取消这一行；输入框失焦还会再调一次保存，必须用 ref
   * 把它拦下来，否则「取消」反而会把输入写回去，甚至把整个窗口关掉。
   */
  const renameCancelledRef = useRef(false);
  const renameBusyRef = useRef(false);
  /** 当前正在改哪一行；旧的保存晚到时不能把新一行的输入框收掉。 */
  const editingIdRef = useRef<string | null>(null);

  // 二次确认开着时，Esc 只关这一层：在捕获阶段拦下来，别让 App 那条
  // 「一次关一层」的链把整个「管理组件」也一起关掉。
  useEffect(() => {
    if (!confirmRestore) return;
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      setConfirmRestore(false);
    }
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [confirmRestore]);

  const tools = useMemo(
    () => (extensions?.packages ?? []).filter((p) => p.kind === "tool"),
    [extensions],
  );
  const moduleById = useMemo(() => {
    const map = new Map<string, ExtensionModuleInfo>();
    for (const m of extensions?.modules ?? []) map.set(m.id, m);
    return map;
  }, [extensions]);
  const byId = useMemo(() => {
    const map = new Map<string, ExtensionInfo>();
    for (const p of extensions?.packages ?? []) map.set(p.id, p);
    return map;
  }, [extensions]);
  // 「未分类」是扩展面板里的二级桶，不是真模块，不能做标题栏快照。
  const toolModules = useMemo(
    () => (extensions?.modules ?? []).filter((m) => m.kind === "tool" && !m.isDefault),
    [extensions],
  );
  const nodeById = useMemo(() => {
    const map = new Map<string, TitlebarNode>();
    for (const n of titlebar) map.set(n.id, n);
    return map;
  }, [titlebar]);

  function childrenOf(parentId: string | null): TitlebarNode[] {
    return titlebar.filter((n) => n.parentId === parentId).sort(sortNodes);
  }
  const roots = childrenOf(null);

  /**
   * 目标节点从当前 titlebar 派生，不在 effect 里重置。新建组件后 id 会先写进
   * state、树后到；派生能让这一小段时间自动按「标题栏根」处理，不会闪错。
   */
  const targetNode =
    targetId === ROOT_TARGET
      ? null
      : (titlebar.find(
          (n) =>
            n.id === targetId && (n.kind === "component" || n.kind === "module"),
        ) ?? null);
  const effectiveTargetId = targetNode?.id ?? ROOT_TARGET;
  const targetParentId = targetNode?.id ?? null;
  const targetSiblings = childrenOf(targetParentId);
  const targetLabel = targetNode
    ? `${targetNode.kind === "module" ? "模块" : "组件"}「${targetNode.label}」`
    : "标题栏根";
  const targetModuleSource =
    targetNode?.kind === "module" ? moduleById.get(targetNode.refId) ?? null : null;
  const targetModuleProblem: string | null =
    targetNode?.kind !== "module"
      ? null
      : extensions === null
        ? "正在读取扩展…"
        : targetModuleSource === null
          ? "来源模块已经不在扩展面板里，不能再加新引用；标题栏保留现有快照。"
          : targetModuleSource.kind !== "tool"
            ? "来源不是工具模块，不能加工具。"
            : null;

  const componentOptions = roots.filter((n) => n.kind === "component");
  const moduleOptions = titlebar.filter((n) => n.kind === "module").sort(sortNodes);

  const query = search.trim();
  const q = query.toLowerCase();
  const searching = q.length > 0;
  const matches = (text: string) => !searching || text.toLowerCase().includes(q);

  function moduleMembers(m: ExtensionModuleInfo): ExtensionInfo[] {
    return tools.filter((t) => t.moduleIds.includes(m.id));
  }
  function moduleMatched(m: ExtensionModuleInfo): boolean {
    if (!searching) return true;
    return m.name.toLowerCase().includes(q) || moduleMembers(m).some((t) => matches(t.name));
  }
  function memberSummary(m: ExtensionModuleInfo): string {
    const members = moduleMembers(m);
    if (members.length === 0) return "暂无成员";
    const shown =
      searching && !m.name.toLowerCase().includes(q)
        ? members.filter((t) => matches(t.name))
        : members;
    if (shown.length === 0) return "暂无匹配成员";
    const names = shown.slice(0, 3).map((t) => t.name).join("、");
    return `成员：${names}${shown.length > 3 ? " 等" : ""}`;
  }
  function moduleNamesOf(p: ExtensionInfo): string {
    const names = p.moduleIds
      .map((id) => moduleById.get(id))
      .filter((m): m is ExtensionModuleInfo => !!m && !m.isDefault)
      .map((m) => m.name);
    return names.length > 0 ? names.join("、") : "未分类";
  }

  const visibleModules =
    targetNode?.kind === "module" ? [] : toolModules.filter(moduleMatched);
  let toolCandidates = tools;
  if (targetNode?.kind === "module") {
    toolCandidates =
      targetModuleSource && targetModuleSource.kind === "tool"
        ? tools.filter((t) => t.moduleIds.includes(targetModuleSource.id))
        : [];
  }
  const visibleTools = toolCandidates.filter((t) => matches(t.name));
  const noMatches =
    searching && visibleModules.length === 0 && visibleTools.length === 0;
  const noAvailable =
    !searching && visibleModules.length === 0 && visibleTools.length === 0;

  /** 同一层重名在后端会被拒，提前在候选上说明，不用等点了才知道。 */
  function moduleConflictReason(m: ExtensionModuleInfo): string | null {
    if (targetNode?.kind === "module") return null;
    if (targetSiblings.some((n) => n.kind === "module" && n.refId === m.id)) {
      return "这一层已经引用了这个模块。";
    }
    if (
      targetSiblings.some(
        (n) => n.kind !== "tool" && n.label.trim() === m.name.trim(),
      )
    ) {
      return `这一层已经有叫「${m.name}」的组件或模块了。`;
    }
    return null;
  }

  async function run(fn: () => Promise<void>): Promise<boolean> {
    setBusy(true);
    setError(null);
    try {
      await fn();
      return true;
    } catch (e) {
      setError(errText(e));
      return false;
    } finally {
      setBusy(false);
    }
  }

  function focusSearch() {
    window.requestAnimationFrame(() => searchRef.current?.focus());
  }

  function expandNode(id: string) {
    const ancestors: string[] = [id];
    let node = nodeById.get(id);
    while (node?.parentId) {
      ancestors.push(node.parentId);
      node = nodeById.get(node.parentId);
    }
    setCollapsedIds((prev) => prev.filter((x) => !ancestors.includes(x)));
  }

  function selectTarget(id: string) {
    setTargetId(id);
    setError(null);
    if (id !== ROOT_TARGET) expandNode(id);
    focusSearch();
  }

  function toggleCollapsed(id: string) {
    setCollapsedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );
  }

  async function addComponent() {
    if (busy) return;
    const label = componentDraft.trim();
    if (!label) return;
    await run(async () => {
      setNotice(null);
      const res = await api.addTitlebarNode({
        kind: "component",
        refId: label,
        label,
      });
      setComponentDraft("");
      await onChanged();
      setTargetId(res.node.id);
      setNotice(`已新建组件「${label}」。右栏的添加目标已经切到它。`);
      focusSearch();
    });
  }

  async function addModule(m: ExtensionModuleInfo) {
    if (busy) return;
    if (targetNode?.kind === "module") return;
    if (!sessionId) {
      setError("先打开一条会话，再往标题栏加模块。");
      return;
    }
    const sid = sessionId;
    const conflict = moduleConflictReason(m);
    if (conflict) {
      setError(conflict);
      return;
    }
    const parentId = targetNode?.id ?? null;
    const at = targetLabel;
    const expandTargetId = targetNode?.id ?? null;
    await run(async () => {
      setNotice(null);
      await api.addTitlebarNode({
        sessionId: sid,
        parentId,
        kind: "module",
        refId: m.id,
        label: m.name,
      });
      if (expandTargetId) expandNode(expandTargetId);
      setNotice(
        `已把「${m.name}」加入${at}。这里是一份快照；之后在标题栏或扩展面板里改名、增删工具都互不影响。`,
      );
      await onChanged();
    });
  }

  async function addTool(p: ExtensionInfo) {
    if (busy) return;
    if (!sessionId) {
      setError("先打开一条会话，再往标题栏加工具。");
      return;
    }
    if (targetNode?.kind === "module" && targetModuleProblem) {
      setError(targetModuleProblem);
      return;
    }
    const sid = sessionId;
    const parentId = targetNode?.id ?? null;
    const at = targetLabel;
    const expandTargetId = targetNode?.id ?? null;
    await run(async () => {
      setNotice(null);
      const res = await api.addTitlebarNode({
        sessionId: sid,
        parentId,
        kind: "tool",
        refId: p.id,
        label: p.name,
      });
      if (expandTargetId) expandNode(expandTargetId);
      setNotice(
        res.duplicates.length > 0
          ? `「${p.name}」本来就在 ${res.duplicates.join("、")} 里；已经又加了一份。`
          : `已把「${p.name}」加入${at}。`,
      );
      await onChanged();
    });
  }

  function beginRename(node: TitlebarNode) {
    renameCancelledRef.current = false;
    editingIdRef.current = node.id;
    setEditing({ id: node.id, draft: node.label });
  }

  function cancelRename() {
    renameCancelledRef.current = true;
    editingIdRef.current = null;
    setEditing(null);
  }

  async function saveRename() {
    if (!editing || renameBusyRef.current) return;
    if (renameCancelledRef.current) {
      renameCancelledRef.current = false;
      return;
    }
    const label = editing.draft.trim();
    if (!label) return;
    const id = editing.id;
    renameBusyRef.current = true;
    try {
      await run(async () => {
        await api.renameTitlebarNode(id, label);
        // 成功收起输入框时，失焦事件不该再保存一次；如果用户已经切去改
        // 另一行，就不能把新那一行的输入框一起收掉。
        if (editingIdRef.current === id) {
          renameCancelledRef.current = true;
          editingIdRef.current = null;
          setEditing(null);
        }
        await onChanged();
      });
    } finally {
      renameBusyRef.current = false;
    }
  }

  async function removeNode(id: string) {
    const ok = await run(async () => {
      await api.deleteTitlebarNode(id);
      await onChanged();
    });
    // 目标被删掉时会自动按「标题栏根」派生；清掉旧 id，免得以后同 id 又出现。
    if (ok && targetId === id) setTargetId(ROOT_TARGET);
  }

  /** 同一层上移/下移。后端要求发完整的一层，不能只发两个 id。 */
  async function moveNode(node: TitlebarNode, delta: -1 | 1) {
    const siblings = childrenOf(node.parentId);
    const at = siblings.findIndex((n) => n.id === node.id);
    const to = at + delta;
    if (at < 0 || to < 0 || to >= siblings.length) return;
    const ids = siblings.map((n) => n.id);
    [ids[at], ids[to]] = [ids[to], ids[at]];
    await run(async () => {
      await api.reorderTitlebarNodes(node.parentId, ids);
      await onChanged();
    });
  }

  /**
   * 「恢复默认」：先弹二次确认，确认后才调用后端整体重建。
   * 后端只在默认文件读得到时才清空现有节点——失败时这里只显示横幅，标题栏不动。
   */
  async function restoreDefaults() {
    if (busy) return;
    const ok = await run(async () => {
      setNotice(null);
      await api.restoreDefaultTitlebar();
      await onChanged();
    });
    setConfirmRestore(false);
    if (!ok) return;
    // 旧节点全没了：添加目标、折叠和搜索都回到初值，别指着一个不存在的 id。
    setTargetId(ROOT_TARGET);
    setCollapsedIds([]);
    setSearch("");
    setEditing(null);
    setNotice("标题栏已恢复成随安装包的默认布局。");
  }

  const rowBtn =
    "flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-ink disabled:cursor-not-allowed disabled:opacity-40";
  const smallBtn =
    "flex shrink-0 cursor-pointer items-center gap-1 rounded border border-line px-2 py-0.5 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50";

  function renameInput(className: string) {
    return (
      <input
        autoFocus
        value={editing?.draft ?? ""}
        onChange={(e) => {
          if (editing) setEditing({ id: editing.id, draft: e.target.value });
        }}
        onBlur={() => void saveRename()}
        onKeyDown={(e) => {
          if (e.key === "Enter") void saveRename();
          if (e.key === "Escape") {
            e.stopPropagation();
            cancelRename();
          }
        }}
        className={className}
      />
    );
  }

  /**
   * 工具行只有图标和名字，都不能改：它们跟扩展包走，不是标题栏快照。
   * 标题栏里只有组件和模块可以改名。
   */
  function renderToolRow(node: TitlebarNode, depth: 0 | 1 | 2) {
    const p = byId.get(node.refId);
    const missing = extensions !== null && !p;
    const name = p?.name ?? node.label;
    const indent = depth === 1 ? "ml-4" : depth === 2 ? "ml-6" : "";
    return (
      <div
        key={node.id}
        className={`group flex items-center gap-1 rounded px-1 py-0.5 hover:bg-canvas ${indent}`}
      >
        <span
          className={`flex min-w-0 flex-1 items-center gap-1.5 text-[12px] ${
            missing ? "text-danger" : "text-ink"
          }`}
          data-tip={
            missing
              ? "当前会话里没有这个扩展（项目/工作目录换了，或者包被移走了）。节点还在，换回对应目录就恢复。"
              : `${name}\n名字和图标跟扩展包走，不能在标题栏里改`
          }
        >
          <ExtensionGlyph
            icon={p?.iconDataUrl ?? null}
            kind="tool"
            className="h-3.5 w-3.5"
          />
          <span className="truncate">{name}</span>
        </span>
        {missing && <SmallBadge tone="danger">当前看不到</SmallBadge>}
        <div className="flex shrink-0 items-center opacity-0 group-focus-within:opacity-100 group-hover:opacity-100">
          <button
            onClick={() => void moveNode(node, -1)}
            disabled={busy}
            className={rowBtn}
            data-tip="上移"
            aria-label="上移"
          >
            <ArrowUpIcon className="h-3 w-3" />
          </button>
          <button
            onClick={() => void moveNode(node, 1)}
            disabled={busy}
            className={rowBtn}
            data-tip="下移"
            aria-label="下移"
          >
            <ArrowDownIcon className="h-3 w-3" />
          </button>
          <button
            onClick={() => void removeNode(node.id)}
            disabled={busy}
            className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:text-danger disabled:cursor-not-allowed disabled:opacity-40"
            data-tip="从标题栏删掉这个引用（不删扩展文件）"
            aria-label="从标题栏删除"
          >
            <XIcon className="h-3 w-3" />
          </button>
        </div>
      </div>
    );
  }

  function renderModule(module: TitlebarNode) {
    const children = childrenOf(module.id).filter((n) => n.kind === "tool");
    // 标题栏模块是快照，只列显式引用。来源模块只用来决定「还能从这里加谁」：
    // 候选工具必须仍是扩展面板里这个模块的成员，后端也会再核一次。
    const source = moduleById.get(module.refId);
    const sourceMissing = extensions !== null && !source;
    const collapsed = collapsedIds.includes(module.id);
    const isTarget = targetNode?.id === module.id;
    return (
      <div
        key={module.id}
        className={`mb-1.5 rounded-md border p-2 ${
          isTarget ? "border-accent/50 bg-accent/5" : "border-line/70 bg-panel/40"
        }`}
      >
        <div className="group flex items-center gap-1">
          <button
            onClick={() => toggleCollapsed(module.id)}
            className={rowBtn}
            aria-expanded={!collapsed}
            data-tip={collapsed ? "展开" : "折叠"}
            aria-label={collapsed ? "展开模块" : "折叠模块"}
          >
            <ChevronRight
              className={`h-3 w-3 transition-transform ${collapsed ? "" : "rotate-90"}`}
            />
          </button>
          {editing?.id === module.id ? (
            renameInput(
              "min-w-0 flex-1 rounded bg-canvas px-1.5 py-0.5 text-[12px] outline-none ring-1 ring-accent",
            )
          ) : (
            <button
              onClick={() => beginRename(module)}
              className="min-w-0 flex-1 cursor-text truncate text-left text-[12px] font-medium text-ink"
              data-tip={`${module.label}\n只改标题栏里这份快照的名字，不动右侧扩展面板的模块名`}
            >
              {module.label}
            </button>
          )}
          {sourceMissing && <SmallBadge tone="danger">来源模块不存在</SmallBadge>}
          <div className="flex shrink-0 items-center opacity-0 group-focus-within:opacity-100 group-hover:opacity-100">
            <button
              onClick={() => selectTarget(module.id)}
              disabled={busy}
              className={rowBtn}
              data-tip="把右栏的添加目标切到这个模块"
              aria-label="添加到此模块"
            >
              <PlusIcon className="h-3 w-3" />
            </button>
            <button
              onClick={() => void moveNode(module, -1)}
              disabled={busy}
              className={rowBtn}
              data-tip="上移"
              aria-label="上移"
            >
              <ArrowUpIcon className="h-3 w-3" />
            </button>
            <button
              onClick={() => void moveNode(module, 1)}
              disabled={busy}
              className={rowBtn}
              data-tip="下移"
              aria-label="下移"
            >
              <ArrowDownIcon className="h-3 w-3" />
            </button>
            <button
              onClick={() => void removeNode(module.id)}
              disabled={busy}
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:text-danger disabled:cursor-not-allowed disabled:opacity-40"
              data-tip="删掉这个模块节点和它下面的工具引用（不删扩展文件）"
              aria-label="删除模块节点"
            >
              <XIcon className="h-3 w-3" />
            </button>
          </div>
        </div>

        {!collapsed &&
          (children.length === 0 ? (
            <div className="ml-6 py-0.5 text-[11px] leading-relaxed text-muted">
              {extensions === null
                ? "正在读取扩展…"
                : source
                  ? "这个分组里还没有工具。用右边的搜索添加成员工具。"
                  : "这个分组里还没有工具；来源模块已不在扩展面板，标题栏保留现有快照。"}
            </div>
          ) : (
            children.map((n) => renderToolRow(n, 2))
          ))}
      </div>
    );
  }

  function renderComponent(component: TitlebarNode) {
    const children = childrenOf(component.id);
    const collapsed = collapsedIds.includes(component.id);
    const isTarget = targetNode?.id === component.id;
    return (
      <div
        key={component.id}
        className={`mb-2 rounded-md border p-2 ${
          isTarget ? "border-accent/50 bg-accent/5" : "border-line bg-panel/60"
        }`}
      >
        <div className="group flex items-center gap-1">
          <button
            onClick={() => toggleCollapsed(component.id)}
            className={rowBtn}
            aria-expanded={!collapsed}
            data-tip={collapsed ? "展开" : "折叠"}
            aria-label={collapsed ? "展开组件" : "折叠组件"}
          >
            <ChevronRight
              className={`h-3 w-3 transition-transform ${collapsed ? "" : "rotate-90"}`}
            />
          </button>
          {editing?.id === component.id ? (
            renameInput(
              "min-w-0 flex-1 rounded bg-canvas px-1.5 py-0.5 text-[12px] outline-none ring-1 ring-accent",
            )
          ) : (
            <button
              onClick={() => beginRename(component)}
              className="min-w-0 flex-1 cursor-text truncate text-left text-[12px] font-semibold text-ink"
              data-tip={`${component.label}\n标题栏上的一个组件，不属于扩展包`}
            >
              {component.label}
            </button>
          )}
          <div className="flex shrink-0 items-center opacity-0 group-focus-within:opacity-100 group-hover:opacity-100">
            <button
              onClick={() => selectTarget(component.id)}
              disabled={busy}
              className={rowBtn}
              data-tip="把右栏的添加目标切到这个组件"
              aria-label="添加到此组件"
            >
              <PlusIcon className="h-3 w-3" />
            </button>
            <button
              onClick={() => void moveNode(component, -1)}
              disabled={busy}
              className={rowBtn}
              data-tip="上移"
              aria-label="上移"
            >
              <ArrowUpIcon className="h-3 w-3" />
            </button>
            <button
              onClick={() => void moveNode(component, 1)}
              disabled={busy}
              className={rowBtn}
              data-tip="下移"
              aria-label="下移"
            >
              <ArrowDownIcon className="h-3 w-3" />
            </button>
            <button
              onClick={() => void removeNode(component.id)}
              disabled={busy}
              // 和记忆面板、产出面板的删除图标同色：平时灰色，悬停变危险红。
              className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:text-danger disabled:cursor-not-allowed disabled:opacity-40"
              data-tip="删掉整个组件和里面的引用（不删扩展文件）"
              aria-label="删除组件"
            >
              <TrashIcon className="h-3 w-3" />
            </button>
          </div>
        </div>

        {!collapsed && (
          <div className="mt-1 space-y-1">
            {children.length === 0 ? (
              <div className="py-1 text-[11px] text-muted">
                空组件。用右边的搜索添加模块或工具。
              </div>
            ) : (
              children.map((n) =>
                n.kind === "module" ? renderModule(n) : renderToolRow(n, 1),
              )
            )}
          </div>
        )}
      </div>
    );
  }

  function renderRoot(node: TitlebarNode) {
    if (node.kind === "component") return renderComponent(node);
    if (node.kind === "module") return renderModule(node);
    return renderToolRow(node, 0);
  }

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-6">
      <div
        role="dialog"
        aria-modal="true"
        aria-label="管理组件"
        className="dialog-card flex h-[min(86vh,780px)] w-[900px] max-w-[calc(100vw-3rem)] flex-col overflow-hidden rounded-xl border border-line bg-canvas shadow-2xl"
        data-surface="sheet"
      >
        <div className="flex shrink-0 items-start justify-between border-b border-line px-4 py-3">
          <div className="flex min-w-0 items-start gap-2.5">
            <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-md border border-accent/30 bg-accent/5 text-accent">
              <TitlebarManageIcon className="h-4 w-4" />
            </span>
            <div className="min-w-0">
              <div className="font-semibold">管理组件</div>
              <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                管理标题栏上的组件和引用；这里不改扩展包本身。
              </div>
            </div>
          </div>
          <button
            onClick={onClose}
            className="shrink-0 cursor-pointer text-muted hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-4 w-4" />
          </button>
        </div>

        {(error || notice) && (
          <div
            className={`shrink-0 border-b px-4 py-2 text-[11.5px] leading-relaxed ${
              error
                ? "border-danger/30 bg-danger/5 text-danger"
                : "border-line bg-panel text-muted"
            }`}
          >
            <div className="flex items-start gap-2">
              <span className="min-w-0 flex-1 selectable whitespace-pre-wrap break-words">
                {error ?? notice}
              </span>
              <button
                onClick={() => {
                  setError(null);
                  setNotice(null);
                }}
                className="shrink-0 cursor-pointer opacity-70 hover:opacity-100"
                aria-label="知道了"
              >
                <XIcon className="h-3 w-3" />
              </button>
            </div>
          </div>
        )}

        <div className="flex min-h-0 flex-1">
          <section className="min-w-0 flex-1 overflow-y-auto px-4 py-3">
            <div className="mb-2 flex flex-wrap items-baseline justify-between gap-1">
              <span className="text-[12px] font-medium text-ink">标题栏结构</span>
              <span className="text-[10.5px] text-muted">
                根上可直接放模块或工具，组件只是分组
              </span>
            </div>

            {roots.length === 0 ? (
              <div className="rounded-md border border-dashed border-line px-3 py-4 text-[11.5px] leading-relaxed text-muted">
                标题栏还是空的。在右边搜索并添加模块/工具，或新建一个组件做分组。
              </div>
            ) : (
              <div className="space-y-1">{roots.map(renderRoot)}</div>
            )}

            <div className="mt-4 border-t border-line/60 pt-3">
              <div className="mb-1 text-[11px] text-muted">新建组件做分组</div>
              <div className="flex items-center gap-1">
                <input
                  value={componentDraft}
                  placeholder="新组件名，例如 我的工具"
                  onChange={(e) => setComponentDraft(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") void addComponent();
                  }}
                  className="min-w-0 flex-1 rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none focus:border-accent"
                />
                <button
                  onClick={() => void addComponent()}
                  disabled={busy || !componentDraft.trim()}
                  className={smallBtn}
                >
                  <PlusIcon className="h-3 w-3" />
                  新建组件
                </button>
              </div>
            </div>
          </section>

          <aside className="flex w-[360px] shrink-0 flex-col border-l border-line/70">
            <div className="shrink-0 space-y-2 border-b border-line/60 px-3 py-2.5">
              <label className="flex items-center gap-2 text-[11px] text-muted">
                <span className="shrink-0">添加到</span>
                <select
                  value={effectiveTargetId}
                  onChange={(e) => selectTarget(e.target.value)}
                  disabled={busy}
                  className="min-w-0 flex-1 rounded border border-line bg-canvas px-1.5 py-1 text-[11.5px] text-ink outline-none focus:border-accent"
                >
                  <option value={ROOT_TARGET}>标题栏根</option>
                  {componentOptions.length > 0 && (
                    <optgroup label="组件">
                      {componentOptions.map((n) => (
                        <option key={n.id} value={n.id}>
                          组件 · {n.label}
                        </option>
                      ))}
                    </optgroup>
                  )}
                  {moduleOptions.length > 0 && (
                    <optgroup label="模块">
                      {moduleOptions.map((n) => {
                        const parent = n.parentId ? nodeById.get(n.parentId) : null;
                        return (
                          <option key={n.id} value={n.id}>
                            模块 · {n.label}
                            {parent ? `（在「${parent.label}」下）` : "（标题栏根）"}
                          </option>
                        );
                      })}
                    </optgroup>
                  )}
                </select>
              </label>

              {!sessionId && (
                <div className="rounded border border-line bg-panel px-2 py-1.5 text-[10.5px] leading-relaxed text-muted">
                  当前没有打开的会话：可以新建组件、改名和排序；加入模块或工具前要先打开一条会话。
                </div>
              )}

              {targetNode?.kind === "module" &&
                targetModuleProblem &&
                extensions !== null && (
                  <div className="rounded border border-danger/30 bg-danger/5 px-2 py-1.5 text-[10.5px] leading-relaxed text-danger">
                    {targetModuleProblem}
                  </div>
                )}

              <div className="relative">
                <SearchIcon className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
                <input
                  ref={searchRef}
                  autoFocus
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape" && search.length > 0) {
                      e.stopPropagation();
                      setSearch("");
                    }
                  }}
                  placeholder={
                    targetNode?.kind === "module" ? "搜索成员工具" : "搜索模块或工具"
                  }
                  className="w-full rounded-md border border-line bg-canvas py-1.5 pl-8 pr-8 text-[11.5px] text-ink outline-none transition-colors placeholder:text-muted/70 focus:border-accent focus:ring-2 focus:ring-accent/15"
                />
                {search.length > 0 && (
                  <button
                    onClick={() => {
                      setSearch("");
                      focusSearch();
                    }}
                    className="absolute right-1.5 top-1/2 flex h-5 w-5 -translate-y-1/2 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink"
                    aria-label="清除搜索"
                    data-tip="清除搜索"
                  >
                    <XIcon className="h-3 w-3" />
                  </button>
                )}
              </div>
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto px-3 py-2.5">
              {extensions === null ? (
                <div className="px-2 py-6 text-center text-[11.5px] text-muted">
                  正在读取扩展…
                </div>
              ) : noMatches ? (
                <div className="px-2 py-6 text-center text-[11.5px] leading-relaxed text-muted">
                  没有匹配「{query}」的{targetNode?.kind === "module" ? "成员工具" : "模块或工具"}。
                  <div className="mt-2">
                    <button
                      onClick={() => {
                        setSearch("");
                        focusSearch();
                      }}
                      className={smallBtn}
                    >
                      清除搜索
                    </button>
                  </div>
                </div>
              ) : noAvailable ? (
                <div className="px-2 py-6 text-center text-[11.5px] leading-relaxed text-muted">
                  {targetNode?.kind === "module"
                    ? targetModuleProblem ??
                      "这个模块里还没有工具。先去「工具与插件」把工具加进这个模块。"
                    : "扩展里还没有可加入的工具。先去「工具与插件」里建模块、加工具。"}
                </div>
              ) : (
                <>
                  {targetNode?.kind !== "module" && visibleModules.length > 0 && (
                    <div className="mb-2">
                      <SectionTitle>模块</SectionTitle>
                      {visibleModules.map((m) => {
                        const conflict = moduleConflictReason(m);
                        return (
                          <div
                            key={m.id}
                            className="mb-1.5 rounded-md border border-line/70 bg-panel/40 p-2"
                          >
                            <div className="flex items-start gap-2">
                              <span className="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded border border-line bg-canvas text-muted">
                                <ModuleIcon className="h-3.5 w-3.5" />
                              </span>
                              <div className="min-w-0 flex-1">
                                <div className="flex min-w-0 items-center gap-1.5">
                                  <span className="truncate text-[12px] font-medium text-ink">
                                    {m.name}
                                  </span>
                                  <SmallBadge>{m.builtIn ? "开元" : "自建"}</SmallBadge>
                                </div>
                                <div className="mt-0.5 truncate text-[10.5px] text-muted">
                                  {memberSummary(m)}
                                </div>
                                {conflict && (
                                  <div className="mt-0.5 text-[10.5px] leading-relaxed text-danger">
                                    {conflict}
                                  </div>
                                )}
                              </div>
                              <button
                                onClick={() => void addModule(m)}
                                disabled={busy || !sessionId || conflict !== null}
                                className={smallBtn}
                                data-tip={
                                  conflict ??
                                  (sessionId
                                    ? "把整个模块加入，成员按现在的清单复制成快照"
                                    : "先打开一条会话")
                                }
                              >
                                <PlusIcon className="h-3 w-3" />
                                加入
                              </button>
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}

                  {visibleTools.length > 0 && (
                    <div>
                      <SectionTitle>
                        {targetNode?.kind === "module"
                          ? `「${targetModuleSource?.name ?? "模块"}」的成员工具`
                          : "工具"}
                      </SectionTitle>
                      {visibleTools.map((p) => {
                        const blocked =
                          busy ||
                          !sessionId ||
                          (targetNode?.kind === "module" &&
                            targetModuleProblem !== null);
                        return (
                          <div
                            key={p.id}
                            className="mb-1 flex items-start gap-2 rounded-md px-1 py-1.5 hover:bg-panel/60"
                          >
                            <ExtensionGlyph
                              icon={p.iconDataUrl}
                              kind="tool"
                              className="mt-0.5 h-4 w-4 shrink-0"
                            />
                            <div className="min-w-0 flex-1">
                              <div className="flex min-w-0 items-center gap-1.5">
                                <span className="truncate text-[12px] text-ink">
                                  {p.name}
                                </span>
                                {p.inTitlebar && (
                                  <SmallBadge tone="accent">在标题栏</SmallBadge>
                                )}
                              </div>
                              <div className="truncate text-[10.5px] text-muted">
                                {p.builtIn ? "开元" : "自建"} · {moduleNamesOf(p)}
                              </div>
                            </div>
                            <button
                              onClick={() => void addTool(p)}
                              disabled={blocked}
                              className={smallBtn}
                              data-tip={
                                sessionId
                                  ? "把工具加入当前目标；重复时会再复制一份"
                                  : "先打开一条会话"
                              }
                            >
                              <PlusIcon className="h-3 w-3" />
                              加入
                            </button>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </>
              )}
            </div>
          </aside>
        </div>

        <div className="flex shrink-0 items-center justify-between gap-3 border-t border-line/60 px-4 py-2 text-[10.5px] text-muted">
          <span>改动即时生效；标题栏上的模块是加入时的快照。</span>
          <button
            onClick={() => setConfirmRestore(true)}
            disabled={busy}
            className="flex shrink-0 cursor-pointer items-center gap-1 rounded border border-line px-2 py-0.5 text-[10.5px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
            data-tip="把标题栏整体恢复成随安装包的默认布局（会先确认）"
          >
            <RefreshIcon className="h-3 w-3" />
            恢复默认
          </button>
        </div>
      </div>

      {confirmRestore && (
        <div
          className="dialog-backdrop absolute inset-0 z-10 flex items-center justify-center p-6"
          onClick={() => setConfirmRestore(false)}
        >
          <div
            role="dialog"
            aria-modal="true"
            aria-label="恢复默认标题栏"
            className="w-[440px] max-w-full rounded-lg border border-line bg-canvas p-4 shadow-2xl"
            data-surface="sheet"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="font-semibold">恢复默认标题栏？</div>
            <div className="mt-2 space-y-2 text-[12px] leading-relaxed">
              <div>
                会先清掉标题栏上现有的组件、模块和工具引用，再换成随安装包的默认布局：
                组件「工具」下的模块「通用」（主题 / 浏览器 / 终端），外加工具「MCP 配置」。
              </div>
              <div className="text-muted">
                扩展包本身、扩展面板里的模块和工具都不受影响。恢复出来的仍是普通节点，
                之后照样可以改名、增删和排序。
              </div>
            </div>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setConfirmRestore(false)}
                disabled={busy}
                className="cursor-pointer rounded border border-line px-3 py-1.5 text-[12px] hover:bg-panel disabled:cursor-not-allowed disabled:opacity-50"
              >
                取消
              </button>
              <button
                onClick={() => void restoreDefaults()}
                disabled={busy}
                className="flex cursor-pointer items-center gap-1.5 rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
              >
                <RefreshIcon className="h-3.5 w-3.5" />
                {busy ? "恢复中…" : "恢复默认"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

function SectionTitle({ children }: { children: ReactNode }) {
  return (
    <div className="mb-1.5 flex items-center gap-2">
      <span className="shrink-0 text-[11px] font-medium text-muted">{children}</span>
      <span className="h-px flex-1 bg-line/60" />
    </div>
  );
}

function SmallBadge({
  children,
  tone = "muted",
}: {
  children: ReactNode;
  tone?: "muted" | "danger" | "accent";
}) {
  const toneClass =
    tone === "danger"
      ? "border-danger/40 bg-danger/5 text-danger"
      : tone === "accent"
        ? "border-accent/30 bg-accent/5 text-accent"
        : "border-line bg-canvas text-muted";
  return (
    <span
      className={`shrink-0 rounded border px-1.5 py-px text-[10.5px] leading-4 ${toneClass}`}
    >
      {children}
    </span>
  );
}
