import { useEffect, useState } from "react";
import { errText } from "../lib/ipc";
import { PREF_KEYS, readFlag, writeFlag } from "../lib/sidebar-prefs";
import type { Project, Subagent } from "../types";
import { Notice, type NoticeData } from "./Notice";
import { PopMenu, PopMenuItem } from "./PopMenu";
import { KivaiWordmark } from "./Wordmark";
import {
  ChevronDown,
  ChevronRight,
  EllipsisIcon,
  PanelLeftIcon,
  PlusIcon,
  SubagentsIcon,
  TrashIcon,
  XIcon,
} from "./icons";

/**
 * 左栏的「子 Agent」面孔。
 *
 * 它和项目/会话列表共用同一栏和同一个宽度，外观也同一套：品牌行（logo +
 * Kivai + 收起）、`bg-panel` 底色、左上角圆角。品牌行下面是一块「子 Agent」
 * 分区，写法和项目区一样——点标题行收起/展开，箭头只在悬停时出现，`+` 新建。
 *
 * 定义是全局的：这里列出全部子 Agent，不再按当前选中的项目过滤；每条下面
 * 写着它应用到哪些项目（零个 = 保留定义但不可用）。
 */
export function AgentSidebar({
  agents,
  projects,
  archivedProjects,
  selectedId,
  width,
  creating,
  onSelect,
  onCreate,
  onDuplicate,
  onDelete,
  onClose,
  notice,
  onDismissNotice,
}: {
  agents: Subagent[];
  projects: Project[];
  archivedProjects: Project[];
  /** 当前正在编辑的定义；`null` = 没选，或正在新建。 */
  selectedId: string | null;
  width: number;
  /** 主区正在新建（还没落库）。 */
  creating: boolean;
  onSelect: (id: string) => void;
  onCreate: () => void;
  onDuplicate: (id: string) => void;
  onDelete: (id: string) => Promise<void>;
  /** 品牌行最右侧的收起按钮：和普通侧栏一样退出这个视图并收起整栏。 */
  onClose: () => void;
  /** 子 Agent 界面的提示（保存/复制回执、读列表失败）。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  /** 「子 Agent」分区是否展开。和项目区的折叠是同一个手感，默认展开。 */
  const [sectionOpen, setSectionOpen] = useState(() =>
    readFlag(PREF_KEYS.agentsSectionOpen, true),
  );
  useEffect(() => {
    writeFlag(PREF_KEYS.agentsSectionOpen, sectionOpen);
  }, [sectionOpen]);
  const [menuId, setMenuId] = useState<string | null>(null);
  const [confirming, setConfirming] = useState<Subagent | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const projectNames = new Map<string, string>();
  for (const p of projects) projectNames.set(p.id, p.name);
  for (const p of archivedProjects) projectNames.set(p.id, `${p.name}（已归档）`);
  /** 关联表的排序退到项目 id 上了（同一批插入的 `created_at` 相同）；显示时
   *  按左栏的项目顺序排，在职在前、归档在后，和设置面板一致。 */
  const projectOrder = [...projects, ...archivedProjects].map((p) => p.id);
  const knownProjects = new Set(projectOrder);

  function applications(a: Subagent): string {
    if (a.projectIds.length === 0) return "未应用任何项目（不可用）";
    const ids = new Set(a.projectIds);
    const names = projectOrder
      .filter((id) => ids.has(id))
      .map((id) => projectNames.get(id) ?? "未知项目");
    // 升级上来的老库、手改库可能有列表里已经没有的项目 id。
    if (a.projectIds.some((id) => !knownProjects.has(id))) names.push("未知项目");
    return `应用：${names.join("、")}`;
  }

  async function remove() {
    if (!confirming) return;
    setBusy(true);
    setError(null);
    try {
      await onDelete(confirming.id);
      setConfirming(null);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <aside
      style={{ width }}
      className="sidebar-in flex shrink-0 flex-col overflow-hidden rounded-tl-[10px] bg-panel"
      data-surface="panel"
    >
      {/* 品牌行和普通侧栏一致：logo + Kivai + 收起。 */}
      <div className="flex min-w-0 items-center gap-2 px-3 py-3">
        <img
          src="/logo-transparent.png"
          alt=""
          draggable={false}
          className="h-5 w-5 shrink-0"
        />
        <KivaiWordmark className="text-[15px]" />
        <button
          onClick={onClose}
          className="ml-auto flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
          data-tip="收起侧边栏"
          aria-label="收起侧边栏"
        >
          <PanelLeftIcon className="h-4 w-4" />
        </button>
      </div>

      <div className="flex min-h-0 flex-1 flex-col px-2 pb-3">
        {/* 分区标题行照抄「项目区」：标题 + 悬停才出现的箭头 + 新建。
            标题固定，只有下面的 Agent 列表自己滚动（用户 2026-11-17 定的）。 */}
        <div className="group relative flex shrink-0 items-center gap-0.5 rounded px-1.5 py-1 text-[13px] text-ink transition-colors hover:bg-hover">
          <button
            onClick={() => setSectionOpen((v) => !v)}
            className="flex min-w-0 flex-1 cursor-pointer items-center gap-1 text-left"
            data-tip={sectionOpen ? "收起子 Agent" : "展开子 Agent"}
          >
            <span className="truncate group-hover:font-semibold">子 Agent</span>
            {sectionOpen ? (
              <ChevronDown className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
            ) : (
              <ChevronRight className="h-3 w-3 shrink-0 text-muted opacity-0 transition-opacity group-hover:opacity-100" />
            )}
          </button>
          <button
            onClick={onCreate}
            className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-selected"
            data-tip="新建子 Agent"
            aria-label="新建子 Agent"
          >
            <PlusIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        {sectionOpen && (
          <div className="min-h-0 flex-1 overflow-y-auto">
            {agents.length === 0 && !creating ? (
              <div className="px-2 py-1 text-[11px] leading-relaxed text-muted">
                还没有子 Agent。点上面的 ＋ 建一个：给它名字、用途、模型、能用的
                工具，再选择应用到哪些项目，之后主对话就能把活派给它。
              </div>
            ) : (
              <div className="mt-0.5">
                {creating && (
                  <div className="mb-0.5 flex items-center gap-2 rounded bg-selected px-2 py-1.5 text-[13px]">
                    <SubagentsIcon className="h-3.5 w-3.5 shrink-0 text-accent" />
                    <span className="min-w-0 flex-1 truncate text-muted">
                      新建子 Agent…
                    </span>
                  </div>
                )}
                {agents.map((a) => {
                  const active = a.id === selectedId;
                  const model = a.model ?? "继承调用方";
                  return (
                    <div
                      key={a.id}
                      className={`group relative mb-0.5 flex items-center rounded ${
                        active ? "bg-selected" : "hover:bg-hover"
                      }`}
                    >
                      <button
                        onClick={() => onSelect(a.id)}
                        className="flex min-w-0 flex-1 cursor-pointer items-start gap-2 rounded px-2 py-1.5 text-left"
                      >
                        <span
                          className={`mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full ${
                            a.enabled ? "bg-accent" : "bg-line"
                          }`}
                        />
                        <span className="min-w-0 flex-1">
                          <span className="flex items-center gap-1.5">
                            <span
                              className={`min-w-0 truncate text-[13px] ${
                                active ? "font-medium text-ink" : "text-ink"
                              }`}
                            >
                              {a.name}
                            </span>
                            {a.builtIn && (
                              <span className="shrink-0 rounded border border-line bg-canvas px-1 py-px text-[10px] leading-4 text-muted">
                                内置
                              </span>
                            )}
                          </span>
                          <span className="block truncate text-[10px] text-muted">
                            {model} · {a.purpose}
                          </span>
                          <span className="block truncate text-[10px] text-muted/80">
                            {applications(a)}
                          </span>
                        </span>
                      </button>
                      <div className="relative shrink-0 pr-1">
                        <button
                          onClick={() => setMenuId(menuId === a.id ? null : a.id)}
                          className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted opacity-0 hover:bg-selected hover:text-ink group-hover:opacity-100"
                          aria-label="子 Agent 操作"
                          aria-haspopup="menu"
                          aria-expanded={menuId === a.id}
                        >
                          <EllipsisIcon className="h-3.5 w-3.5" />
                        </button>
                        {menuId === a.id && (
                          <PopMenu
                            label={`${a.name} 操作`}
                            onClose={() => setMenuId(null)}
                            className="absolute right-0 top-full z-40 mt-0.5 w-32"
                          >
                            <PopMenuItem
                              onClick={() => {
                                setMenuId(null);
                                onDuplicate(a.id);
                              }}
                            >
                              复制一份
                            </PopMenuItem>
                            {!a.builtIn && (
                              <PopMenuItem
                                icon={<TrashIcon className="h-3.5 w-3.5" />}
                                danger
                                onClick={() => {
                                  setMenuId(null);
                                  setConfirming(a);
                                }}
                              >
                                删除
                              </PopMenuItem>
                            )}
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
      </div>

      {notice && (
        <div className="shrink-0 px-2 pb-2">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {confirming && (
        <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
          <div className="dialog-card w-[420px] rounded-lg border border-line bg-canvas shadow-2xl">
            <div className="flex items-center justify-between border-b border-line px-4 py-3">
              <span className="font-semibold">删除子 Agent · {confirming.name}</span>
              <button
                onClick={() => setConfirming(null)}
                className="cursor-pointer text-muted hover:text-ink"
                aria-label="关闭"
              >
                <XIcon className="h-4 w-4" />
              </button>
            </div>
            <div className="space-y-3 p-4 text-[12px] leading-relaxed">
              <div>
                会删掉这条<strong className="text-ink">配置</strong>
                以及它到项目的关联。以前跑过的会话和报告文件还留在库里，但子 Agent
                会话不会出现在用户会话列表里。
              </div>
              {error && (
                <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
                  {error}
                </div>
              )}
              {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）。 */}
              <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
                <button
                  onClick={() => setConfirming(null)}
                  disabled={busy}
                  className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink"
                >
                  取消
                </button>
                <button
                  onClick={() => void remove()}
                  disabled={busy}
                  className="flex cursor-pointer items-center gap-1.5 rounded bg-danger px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <TrashIcon className="h-3.5 w-3.5" />
                  {busy ? "删除中…" : "删除"}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </aside>
  );
}
