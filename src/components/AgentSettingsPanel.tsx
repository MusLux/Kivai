import { useEffect, useRef, useState } from "react";
import { errText } from "../lib/ipc";
import type {
  Endpoint,
  PermissionMode,
  Project,
  Subagent,
  SubagentDraft,
  SubagentToolCatalog,
} from "../types";
import { ModelPicker } from "./ModelPicker";
import { Notice, type NoticeData } from "./Notice";
import {
  CheckIcon,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  SearchIcon,
  SubagentsIcon,
  XIcon,
} from "./icons";

const MODE_LABEL: Record<PermissionMode, string> = {
  read_only: "仅可查看",
  default: "默认权限",
  full: "完全权限",
};

const MODE_HINT: Record<PermissionMode, string> = {
  read_only: "只能读项目目录里的文件。",
  default: "项目目录内读写；需要确认的终端和危险动作会被拒绝。",
  full: "主对话是完全权限时不再确认；子 Agent 只能收窄，不能超过当前轮。",
};

function draftOf(
  agent: Subagent | null,
  catalog: SubagentToolCatalog | null,
): SubagentDraft {
  return {
    name: agent?.name ?? "",
    purpose: agent?.purpose ?? "",
    projectIds: agent?.projectIds ?? [],
    endpointId: agent?.endpointId ?? null,
    model: agent?.model ?? null,
    tools: agent?.tools ?? catalog?.defaultTools ?? [],
    modeCeiling: agent?.modeCeiling ?? "default",
    backgroundOk: agent?.backgroundOk ?? false,
    readProjectDocs: agent?.readProjectDocs ?? true,
    enabled: agent?.enabled ?? true,
  };
}

/**
 * 主区里的子 Agent 设置。
 *
 * 它盖在对话上面，不占右侧面板：用户点左栏一条定义，左边仍是列表、右边
 * 整块用来编辑「名称 / 用途 / 模型 / 应用项目 / 工具分配」。保存之前改动只在本组件里，
 * 切走就丢——和设置面板同一条规矩。
 *
 * 运行中改配置只影响下一次：后端每次派发都会冻结快照（Phase 1）。
 */
export function AgentSettingsPanel({
  projects,
  archivedProjects,
  agent,
  catalog,
  endpoints,
  catalogLoading,
  onSave,
  onSetEnabled,
  onCopy,
  onCancel,
  notice,
  onDismissNotice,
}: {
  projects: Project[];
  archivedProjects: Project[];
  /** `null` = 新建。 */
  agent: Subagent | null;
  catalog: SubagentToolCatalog | null;
  endpoints: Endpoint[];
  catalogLoading: boolean;
  onSave: (draft: SubagentDraft) => Promise<void>;
  /** 内置只读，停用/启用立刻落库。 */
  onSetEnabled: (enabled: boolean) => Promise<void>;
  /** 内置只读，复制为可编辑的自定义定义。 */
  onCopy: () => void;
  /** 回到列表（不保存）。 */
  onCancel: () => void;
  /** 保存/复制的回执，显示在设置面板里。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  const readOnly = agent?.builtIn === true;
  const initial = draftOf(agent, catalog);
  const [name, setName] = useState(initial.name);
  const [purpose, setPurpose] = useState(initial.purpose);
  const [projectIds, setProjectIds] = useState<string[]>(initial.projectIds);
  /** 项目列表的搜索词；只影响显示和「全选/清空」的作用范围。 */
  const [projectSearch, setProjectSearch] = useState("");
  const [endpointId, setEndpointId] = useState<string | null>(initial.endpointId);
  const [model, setModel] = useState<string | null>(initial.model);
  const [tools, setTools] = useState<string[]>(initial.tools);
  /** 「应用项目」「工具分配」两块默认收起，点标题行再展开。 */
  const [projectsOpen, setProjectsOpen] = useState(false);
  const [toolsOpen, setToolsOpen] = useState(false);
  const [mode, setMode] = useState<PermissionMode>(initial.modeCeiling);
  const [backgroundOk, setBackgroundOk] = useState(initial.backgroundOk);
  const [readProjectDocs, setReadProjectDocs] = useState(initial.readProjectDocs);
  const [enabled, setEnabled] = useState(initial.enabled);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /**
   * 用户动过工具清单没有。
   *
   * 目录是异步读的：打开编辑器时它可能还没回来。回来了再补默认勾选，
   * 但只在用户没动过的时候补——否则会把刚取消掉的默认项又勾回去。
   */
  const toolsTouched = useRef(agent !== null);

  // 目录晚到时补默认勾选（只对新建、且用户还没动过的情况）。
  useEffect(() => {
    if (agent || !catalog || toolsTouched.current || tools.length > 0) return;
    toolsTouched.current = true;
    setTools(catalog.defaultTools);
  }, [agent, catalog, tools.length]);

  function toggleTool(name: string) {
    toolsTouched.current = true;
    setTools((prev) =>
      prev.includes(name) ? prev.filter((x) => x !== name) : [...prev, name],
    );
  }

  function toggleProject(id: string) {
    setProjectIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );
  }

  const allProjects = [...projects, ...archivedProjects];
  const projectQuery = projectSearch.trim().toLowerCase();
  const visibleProjects = allProjects.filter(
    (p) =>
      !projectQuery ||
      p.name.toLowerCase().includes(projectQuery) ||
      p.path.toLowerCase().includes(projectQuery),
  );

  /** 全选只勾**看得到的、能新增的**：归档项目没勾上的不允许勾（和单点一致）。 */
  function pickVisibleProjects() {
    const add = visibleProjects
      .filter((p) => p.archivedAt === null)
      .map((p) => p.id);
    setProjectIds((prev) => [...prev, ...add.filter((id) => !prev.includes(id))]);
  }

  /** 清空只取消看得到的；归档项目已勾的也能从这里取消。 */
  function clearVisibleProjects() {
    const ids = new Set(visibleProjects.map((p) => p.id));
    setProjectIds((prev) => prev.filter((id) => !ids.has(id)));
  }

  async function toggleEnabled() {
    if (busy) return;
    if (!readOnly) {
      setEnabled((v) => !v);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await onSetEnabled(!enabled);
      setEnabled((v) => !v);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await onSave({
        name,
        purpose,
        projectIds,
        endpointId,
        model,
        tools,
        modeCeiling: mode,
        backgroundOk,
        readProjectDocs,
        enabled,
      });
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  const input =
    "w-full rounded border border-line bg-transparent px-2.5 py-1.5 text-[12px] text-ink outline-none placeholder:text-muted/60 focus:border-accent disabled:cursor-not-allowed disabled:opacity-50";
  const label = "mb-1 block text-[11px] text-muted";

  return (
    // 整屏盖在主区画布里面，不能再铺一层画布：两层半透明白底叠起来会把
    // 背景图闷死，和会话界面不一致（用户 2026-12-11 定）。没有外观时
    // `bg-canvas` 仍是实色。
    <div className="absolute inset-0 z-30 flex flex-col bg-canvas" data-surface="none">
      <header className="flex items-center gap-3 border-b border-line/50 px-5 py-2.5">
        <button
          onClick={onCancel}
          className="flex shrink-0 cursor-pointer items-center gap-1 rounded-md border border-line px-2 py-1 text-[12px] text-muted hover:border-accent hover:text-accent"
        >
          <ChevronLeft className="h-3.5 w-3.5" />
          子 Agent
        </button>
        <SubagentsIcon className="h-4 w-4 shrink-0 text-accent" />
        <span className="min-w-0 flex-1 truncate text-[13px] font-medium">
          {agent ? agent.name : "新建子 Agent"}
        </span>
        <span className="max-w-[40%] shrink-0 truncate rounded bg-line/40 px-1.5 py-px text-[11px] text-muted">
          {projectIds.length === 0
            ? "未应用任何项目"
            : `应用到 ${projectIds.length} 个项目`}
        </span>
      </header>

      {notice && (
        <div className="shrink-0 px-5 pt-2.5">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 内容框跟内容走、不撑满：内容少时底条紧跟表单；内容多时才封顶到
          可用高度、框内滚动（用户 2026-12-11 定）。 */}
      <div className="min-h-0 overflow-y-auto">
        <div className="mx-auto w-full max-w-3xl px-6 py-5">
          {readOnly && (
            <div className="mb-4 rounded border border-line bg-panel px-3 py-2 text-[11px] leading-relaxed text-muted">
              内置子 Agent：内容随包提供，不能修改；应用项目可以改，也可以停用或复制为自定义。
            </div>
          )}
          <div className="grid grid-cols-[1fr_220px] gap-4">
            <div>
              <label className={label}>名称</label>
              <input
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="例如：代码审查"
                className={input}
                disabled={busy || readOnly}
                autoFocus
              />
              <div className="mt-1 text-[10px] text-muted">
                全局唯一。主对话按这个名字派活。
              </div>
            </div>
            <div>
              <label className={label}>启用</label>
              <button
                type="button"
                onClick={() => void toggleEnabled()}
                disabled={busy}
                className={`flex h-[30px] w-full cursor-pointer items-center gap-2 rounded border px-2.5 text-[12px] disabled:cursor-not-allowed disabled:opacity-50 ${
                  enabled
                    ? "border-accent/50 bg-accent-soft text-ink"
                    : "border-line text-muted"
                }`}
              >
                <span
                  className={`h-1.5 w-1.5 rounded-full ${
                    enabled ? "bg-accent" : "bg-line"
                  }`}
                />
                {enabled ? "启用中" : "已停用"}
              </button>
            </div>
          </div>

          <div className="mt-4">
            <label className={label}>用途</label>
            <textarea
              value={purpose}
              onChange={(e) => setPurpose(e.target.value)}
              placeholder="它长期负责什么。子 Agent 看不到主对话，这段说明就是它唯一的职责来源。"
              rows={4}
              className={`${input} resize-y leading-relaxed`}
              disabled={busy || readOnly}
            />
          </div>

          <div className="mt-4 rounded-lg border border-line/60 p-3">
            <button
              type="button"
              onClick={() => setProjectsOpen((v) => !v)}
              aria-expanded={projectsOpen}
              data-tip={projectsOpen ? "收起应用项目" : "展开应用项目"}
              className="flex w-full cursor-pointer items-center gap-1.5 text-left"
            >
              {projectsOpen ? (
                <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted" />
              ) : (
                <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted" />
              )}
              <span className="shrink-0 text-[12px] font-medium">应用项目</span>
              <span className="min-w-0 truncate text-[10px] text-muted">
                {projectsOpen
                  ? "勾选的项目里，主对话才能看到并派活给它。"
                  : projectIds.length === 0
                    ? "未应用任何项目"
                    : `应用到 ${projectIds.length} 个项目`}
              </span>
            </button>
            {projectsOpen && (
              <div className="mt-2">
                {allProjects.length === 0 ? (
                  <div className="px-1 py-1 text-[11px] text-muted">
                    还没有项目。先建一个项目，再回来选。
                  </div>
                ) : (
                  <>
                    <div className="mb-2 flex items-center gap-1.5">
                      <div className="relative min-w-0 flex-1">
                        <SearchIcon className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
                        <input
                          value={projectSearch}
                          onChange={(e) => setProjectSearch(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === "Escape") {
                              e.stopPropagation();
                              setProjectSearch("");
                            }
                          }}
                          placeholder="搜索项目名或目录"
                          aria-label="搜索项目"
                          spellCheck={false}
                          disabled={busy}
                          className="w-full rounded-md border border-line bg-canvas py-1.5 pl-8 pr-8 text-[11.5px] text-ink outline-none transition-colors placeholder:text-muted/70 focus:border-accent focus:ring-2 focus:ring-accent/15 disabled:opacity-50"
                        />
                        {projectSearch && (
                          <button
                            type="button"
                            onClick={() => setProjectSearch("")}
                            disabled={busy}
                            className="absolute right-1.5 top-1/2 flex h-5 w-5 -translate-y-1/2 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink disabled:opacity-50"
                            data-tip="清除搜索"
                            aria-label="清除搜索"
                          >
                            <XIcon className="h-3 w-3" />
                          </button>
                        )}
                      </div>
                      <button
                        type="button"
                        onClick={pickVisibleProjects}
                        disabled={busy || visibleProjects.length === 0}
                        className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                        data-tip={
                          projectQuery ? "勾上搜索结果里能新增的项目" : "勾上全部在建项目"
                        }
                      >
                        全选
                      </button>
                      <button
                        type="button"
                        onClick={clearVisibleProjects}
                        disabled={busy || visibleProjects.length === 0}
                        className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                        data-tip={
                          projectQuery ? "取消搜索结果里的全部勾选" : "取消全部勾选"
                        }
                      >
                        清空
                      </button>
                    </div>

                    {visibleProjects.length === 0 ? (
                      <div className="px-1 py-1 text-[11px] text-muted">没有匹配的项目。</div>
                    ) : (
                      <div className="grid grid-cols-2 gap-1">
                        {visibleProjects.map((p) => {
                          const checked = projectIds.includes(p.id);
                          const archived = p.archivedAt !== null;
                          // 归档项目不能新增，但已经勾上的可以取消——否则归档之后
                          // 这条关联就永远解不掉了。
                          const locked = busy || (archived && !checked);
                          return (
                            <label
                              key={p.id}
                              className={`flex items-start gap-2 rounded border px-2 py-1.5 transition-colors ${
                                checked
                                  ? "border-accent/50 bg-accent-soft/40"
                                  : "border-line hover:bg-panel/70"
                              } ${locked ? "cursor-not-allowed opacity-60" : "cursor-pointer"}`}
                            >
                              <input
                                type="checkbox"
                                checked={checked}
                                disabled={locked}
                                onChange={() => toggleProject(p.id)}
                                className="mt-0.5 accent-current"
                              />
                              <span className="min-w-0 flex-1">
                                <span className="flex items-center gap-1.5">
                                  <span className="truncate text-[12px] text-ink">{p.name}</span>
                                  {archived && (
                                    <span className="shrink-0 rounded border border-line px-1 text-[10px] text-muted">
                                      已归档
                                    </span>
                                  )}
                                </span>
                                <span className="block truncate text-[10px] text-muted">
                                  {p.path}
                                </span>
                              </span>
                            </label>
                          );
                        })}
                      </div>
                    )}
                  </>
                )}
                <div className="mt-1.5 text-[10px] leading-relaxed text-muted">
                  一个都不勾 = 保留定义，但任何项目都用不了。归档项目不能新增，只能取消。
                </div>
              </div>
            )}
          </div>

          <div className="mt-4 rounded-lg border border-line/60 p-3">
            <div className="mb-2 flex items-center gap-2">
              <span className="text-[12px] font-medium">模型</span>
              <span className="text-[10px] text-muted">为子Agent选择模型</span>
              <span className="flex-1" />
              <button
                type="button"
                onClick={() => {
                  setEndpointId(null);
                  setModel(null);
                }}
                disabled={busy || readOnly}
                className={`cursor-pointer rounded px-2 py-0.5 text-[11px] disabled:cursor-not-allowed disabled:opacity-50 ${
                  endpointId === null
                    ? "bg-selected text-ink"
                    : "text-muted hover:text-ink"
                }`}
              >
                继承调用方
              </button>
            </div>
            <ModelPicker
              endpoints={endpoints}
              activeEndpointId={endpointId}
              activeModel={model}
              emptyLabel={endpointId === null ? "继承主对话" : "选模型"}
              disabled={busy || readOnly}
              useDirectory
              onPick={(ep, m) => {
                setEndpointId(ep);
                setModel(m);
              }}
            />
            <div className="mt-1.5 text-[11px] leading-relaxed text-muted">
              {endpointId === null
                ? "用主对话这一轮的模型服务商和模型。主对话换模型时，子 Agent 跟着换。"
                : "固定用这个模型服务商里的模型，主对话换模型不影响它。"}
            </div>
          </div>

          <div className="mt-4 rounded-lg border border-line/60 p-3">
            <div className="mb-2 text-[12px] font-medium">权限天花板</div>
            <div className="grid grid-cols-3 gap-2">
              {(["read_only", "default", "full"] as PermissionMode[]).map((m) => (
                <button
                  key={m}
                  type="button"
                  onClick={() => setMode(m)}
                  disabled={busy || readOnly}
                  className={`cursor-pointer rounded border px-2 py-2 text-left disabled:cursor-not-allowed disabled:opacity-50 ${
                    mode === m
                      ? "border-accent bg-accent-soft"
                      : "border-line hover:border-accent/60"
                  }`}
                >
                  <div className="text-[12px]">{MODE_LABEL[m]}</div>
                  <div className="mt-0.5 text-[10px] leading-relaxed text-muted">
                    {MODE_HINT[m]}
                  </div>
                </button>
              ))}
            </div>
            <div className="mt-2 text-[10px] leading-relaxed text-muted">
              真正生效的是 min(当前轮档位, 这里)。子 Agent 只能收窄，不能放大。
            </div>
          </div>

          <div className="mt-4 rounded-lg border border-line/60 p-3">
            <div
              role="button"
              tabIndex={0}
              aria-expanded={toolsOpen}
              onClick={() => setToolsOpen((v) => !v)}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  setToolsOpen((v) => !v);
                }
              }}
              data-tip={toolsOpen ? "收起工具分配" : "展开工具分配"}
              className="flex cursor-pointer items-center gap-1.5"
            >
              {toolsOpen ? (
                <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted" />
              ) : (
                <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted" />
              )}
              <span className="shrink-0 text-[12px] font-medium">工具分配</span>
              <span className="shrink-0 text-[10px] text-muted">
                已选 {tools.length} 个
              </span>
              <span className="flex-1" />
              {catalog && toolsOpen && !readOnly && (
                <button
                  type="button"
                  onClick={(e) => {
                    e.stopPropagation();
                    toolsTouched.current = true;
                    setTools([]);
                  }}
                  onKeyDown={(e) => e.stopPropagation()}
                  className="cursor-pointer text-[11px] text-muted hover:text-ink"
                >
                  清空
                </button>
              )}
            </div>
            {toolsOpen && (
              <>
                <div className="mt-1.5 mb-2 text-[10px] leading-relaxed text-muted">
                  运行时还要再过一遍「当前轮可用 ∩ 这里 − 禁止项」。写文件、跑命令默认
                  不给：子 Agent 没有确认框；只有主对话和这里都设了完全权限时才会直接放行。
                </div>
                {catalogLoading && !catalog ? (
                  <div className="py-3 text-[11px] text-muted">正在读工具目录…</div>
                ) : !catalog ? (
                  <div className="py-3 text-[11px] text-danger">工具目录没读到。</div>
                ) : (
                  <div className="space-y-3">
                    {catalog.groups.map((g) => (
                      <div key={g.id}>
                        <div className="mb-1 text-[10px] tracking-wider text-muted">
                          {g.label}
                        </div>
                        <div className="flex flex-wrap gap-1.5">
                          {g.tools.map((t) => {
                            const on = tools.includes(t.name);
                            return (
                              <button
                                key={t.name}
                                type="button"
                                disabled={busy || readOnly || t.blocked}
                                onClick={() => toggleTool(t.name)}
                                data-tip={t.blocked ? "子 Agent 不能使用这个工具" : t.name}
                                className={`flex cursor-pointer items-center gap-1 rounded border px-2 py-1 text-[11px] disabled:cursor-not-allowed disabled:opacity-40 ${
                                  on
                                    ? "border-accent bg-accent-soft text-ink"
                                    : "border-line text-muted hover:border-accent/60"
                                }`}
                              >
                                {on && <CheckIcon className="h-3 w-3 text-accent" />}
                                {t.label}
                              </button>
                            );
                          })}
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </>
            )}
          </div>

          <div className="mt-4 space-y-2 rounded-lg border border-line/60 p-3">
            <button
              type="button"
              onClick={() => setReadProjectDocs((v) => !v)}
              disabled={busy || readOnly}
              className="flex w-full cursor-pointer items-start gap-2 text-left disabled:cursor-not-allowed disabled:opacity-50"
            >
              <span
                className={`mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded border ${
                  readProjectDocs
                    ? "border-accent bg-accent text-white"
                    : "border-line"
                }`}
              >
                {readProjectDocs && <CheckIcon className="h-3 w-3" />}
              </span>
              <span className="min-w-0">
                <span className="block text-[12px]">读取项目说明</span>
                <span className="block text-[10px] leading-relaxed text-muted">
                  有 KIVAI.md / AGENTS.md 就读。深度记忆和你的身份永远不注入子 Agent。
                </span>
              </span>
            </button>
            <button
              type="button"
              onClick={() => setBackgroundOk((v) => !v)}
              disabled={busy || readOnly}
              className="flex w-full cursor-pointer items-start gap-2 text-left disabled:cursor-not-allowed disabled:opacity-50"
            >
              <span
                className={`mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded border ${
                  backgroundOk
                    ? "border-accent bg-accent text-white"
                    : "border-line"
                }`}
              >
                {backgroundOk && <CheckIcon className="h-3 w-3" />}
              </span>
              <span className="min-w-0">
                <span className="block text-[12px]">允许后台运行</span>
                <span className="block text-[10px] leading-relaxed text-muted">
                  不占主对话这一轮，完成后把摘要回灌，自动接着聊（同一句话最多续 3 轮）。
                </span>
              </span>
            </button>
          </div>

          {error && (
            <div className="mt-3 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
              {error}
            </div>
          )}

        </div>
      </div>

      {/* 底部操作条固定在滚动区外（用户 2026-12-11 定）：表单怎么滚，取消/保存
          都不动；取消在左、主操作在右，提示留在最左边。 */}
      <footer className="border-t border-line/60">
        <div className="mx-auto flex w-full max-w-3xl items-center justify-end gap-2 px-6 py-2.5">
          {agent && !readOnly && (
            <span className="mr-auto text-[10px] text-muted">
              改完只影响下一次派发
            </span>
          )}
          {readOnly && (
            <span className="mr-auto text-[10px] text-muted">
              内置内容只读，应用项目可改
            </span>
          )}
          <button
            onClick={onCancel}
            disabled={busy}
            className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink"
          >
            取消
          </button>
          {readOnly && (
            <button
              onClick={onCopy}
              disabled={busy}
              className="cursor-pointer rounded border border-line px-3.5 py-1.5 text-[12px] text-ink hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              复制为自定义
            </button>
          )}
          <button
            onClick={() => void save()}
            disabled={busy}
            className="cursor-pointer rounded bg-accent px-4 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
          >
            {busy ? "保存中…" : "保存"}
          </button>
        </div>
      </footer>
    </div>
  );
}
