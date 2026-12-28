import { useEffect, useState } from "react";
import { api, errText } from "../lib/ipc";
import type { Project, Subagent } from "../types";
import { CheckIcon, SearchIcon, SubagentsIcon, XIcon } from "./icons";

/**
 * 项目操作菜单里的「子 Agent 应用」：勾选列表弹窗。
 *
 * 这是关联关系的**项目那一侧**入口，和子 Agent 设置里的「应用项目」写同一张
 * 关联表。区别只在于保存粒度：那边保存时提交这条定义的完整项目清单，这边只
 * 改**当前项目**的关联——别的项目勾没勾，这里不碰。
 *
 * 子 Agent 定义本身是全局的：这里新建不了，只能勾选已有的。一个都没勾 = 这个
 * 项目下的主对话看不到任何子 Agent。
 */
export function ProjectAgentsDialog({
  project,
  onClose,
  onSaved,
}: {
  project: Project;
  onClose: () => void;
  /** 保存成功：把最终勾选的 id 交回给 App 去写库、刷新、关框。 */
  onSaved: (subagentIds: string[]) => Promise<void>;
}) {
  const [agents, setAgents] = useState<Subagent[] | null>(null);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 重读一次列表。保存报「有子 Agent 已经不见了」时，用户得能当场刷新。 */
  const [reloadKey, setReloadKey] = useState(0);
  /** 搜索只影响显示和「全选/清空」的作用范围，不影响保存的全量清单。 */
  const [search, setSearch] = useState("");

  useEffect(() => {
    let alive = true;
    api
      .listSubagents()
      .then((list) => {
        if (!alive) return;
        setAgents(list);
        setPicked(
          new Set(
            list
              .filter((a) => a.projectIds.includes(project.id))
              .map((a) => a.id),
          ),
        );
      })
      .catch((e) => {
        if (alive) setError(errText(e));
      });
    return () => {
      alive = false;
    };
  }, [project.id, reloadKey]);

  function reread() {
    if (busy) return;
    setAgents(null);
    setError(null);
    setReloadKey((n) => n + 1);
  }

  function toggle(id: string) {
    setPicked((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  const query = search.trim().toLowerCase();
  const visible =
    agents?.filter(
      (a) =>
        !query ||
        a.name.toLowerCase().includes(query) ||
        a.purpose.toLowerCase().includes(query),
    ) ?? null;

  /** 全选/清空只作用于**当前看得到的**那些；搜索着的时候就是「搜索结果」。 */
  function pickVisible(on: boolean) {
    if (!visible) return;
    setPicked((prev) => {
      const next = new Set(prev);
      for (const a of visible) {
        if (on) next.add(a.id);
        else next.delete(a.id);
      }
      return next;
    });
  }

  async function save() {
    if (busy || !agents) return;
    setBusy(true);
    setError(null);
    try {
      await onSaved([...picked]);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
    >
      <div className="dialog-card flex max-h-full w-[560px] flex-col overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="flex items-center gap-2 font-semibold">
            <SubagentsIcon className="h-4 w-4 text-accent" />
            子 Agent 应用 · {project.name}
          </span>
          <button
            onClick={onClose}
            disabled={busy}
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink disabled:opacity-50"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto p-4 text-[12px] leading-relaxed">
          <div className="rounded border border-line bg-panel px-2.5 py-2 text-muted">
            勾上的子 Agent 会<strong className="text-ink">应用到这个项目</strong>：
            这个项目下的主对话才能看到它、按名字派活。保存只改这个项目的关联，
            别的项目不受影响。
          </div>

          {error && (
            <div className="mt-2 flex items-start gap-2 rounded border border-danger/50 px-2.5 py-2 text-danger">
              <div className="min-w-0 flex-1 selectable whitespace-pre-wrap break-words">
                {error}
              </div>
              {agents !== null && (
                <button
                  onClick={reread}
                  disabled={busy}
                  className="shrink-0 cursor-pointer rounded border border-danger/40 px-1.5 py-0.5 text-[11px] hover:bg-danger/10 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  重读列表
                </button>
              )}
            </div>
          )}

          {agents === null && !error && (
            <div className="mt-3 text-muted">正在读取子 Agent…</div>
          )}

          {agents !== null && agents.length === 0 && (
            <div className="mt-3 text-muted">
              还没有子 Agent。先去全局子 Agent 管理器建一个，再回来勾选。
            </div>
          )}

          {agents !== null && agents.length > 0 && (
            <>
              <div className="mt-2 flex items-center gap-1.5">
                <div className="relative min-w-0 flex-1">
                  <SearchIcon className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
                  <input
                    value={search}
                    onChange={(e) => setSearch(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Escape") {
                        e.stopPropagation();
                        setSearch("");
                      }
                    }}
                    placeholder="搜索名字或用途"
                    aria-label="搜索子 Agent"
                    spellCheck={false}
                    disabled={busy}
                    className="w-full rounded-md border border-line bg-canvas py-1.5 pl-8 pr-8 text-[11.5px] text-ink outline-none transition-colors placeholder:text-muted/70 focus:border-accent focus:ring-2 focus:ring-accent/15 disabled:opacity-50"
                  />
                  {search && (
                    <button
                      onClick={() => setSearch("")}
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
                  onClick={() => pickVisible(true)}
                  disabled={busy || !visible?.length}
                  className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                  data-tip={query ? "勾上搜索结果里的全部" : "勾上全部"}
                >
                  全选
                </button>
                <button
                  onClick={() => pickVisible(false)}
                  disabled={busy || !visible?.length}
                  className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                  data-tip={query ? "取消搜索结果里的全部勾选" : "取消全部勾选"}
                >
                  清空
                </button>
              </div>

              {visible && visible.length === 0 ? (
                <div className="mt-3 text-muted">没有匹配的子 Agent。</div>
              ) : (
                <div className="mt-3 space-y-1">
                  {visible?.map((a) => {
                    const on = picked.has(a.id);
                    return (
                      <label
                        key={a.id}
                        className={`flex cursor-pointer items-start gap-2 rounded border px-2.5 py-2 transition-colors ${
                          on
                            ? "border-accent/50 bg-accent-soft/40"
                            : "border-line hover:bg-panel/70"
                        } ${busy ? "cursor-not-allowed opacity-60" : ""}`}
                      >
                        <input
                          type="checkbox"
                          checked={on}
                          disabled={busy}
                          onChange={() => toggle(a.id)}
                          className="mt-0.5 accent-current"
                        />
                        <span className="min-w-0 flex-1">
                          <span className="flex flex-wrap items-center gap-1.5">
                            <span className="font-medium text-ink">{a.name}</span>
                            {a.builtIn && (
                              <span className="rounded border border-line px-1 text-[10px] text-muted">
                                内置
                              </span>
                            )}
                            {!a.enabled && (
                              <span className="rounded border border-line px-1 text-[10px] text-muted">
                                已停用
                              </span>
                            )}
                            {a.projectIds.length === 0 && (
                              <span className="rounded border border-line px-1 text-[10px] text-muted">
                                未应用任何项目
                              </span>
                            )}
                          </span>
                          <span className="mt-0.5 block truncate text-[11px] text-muted">
                            {a.purpose || "没有写用途"}
                          </span>
                        </span>
                      </label>
                    );
                  })}
                </div>
              )}
            </>
          )}

          <div className="mt-2 text-[10px] leading-relaxed text-muted">
            停用的定义也能先勾上，启用后自动生效。内置默认已应用，可在此项目取消。
            一个都不勾 = 这个项目不用任何子 Agent。
          </div>
        </div>

        {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）；
            计数提示留在最左边。 */}
        <div className="flex items-center justify-end gap-2 border-t border-line/60 p-4 pt-3">
          {agents !== null && agents.length > 0 && (
            <span className="mr-auto text-[10px] text-muted">
              已勾 {picked.size} / {agents.length}
            </span>
          )}
          <button
            onClick={onClose}
            disabled={busy}
            className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
          >
            取消
          </button>
          <button
            onClick={() => void save()}
            disabled={busy || agents === null}
            className="flex cursor-pointer items-center gap-1.5 rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
          >
            <CheckIcon className="h-3.5 w-3.5" />
            {busy ? "保存中…" : "保存"}
          </button>
        </div>
      </div>
    </div>
  );
}
