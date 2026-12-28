import { useEffect, useState } from "react";
import {
  FolderOpenIcon,
  MemoryBatchIcon,
  MessageIcon,
  TrashIcon,
} from "./icons";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import { OutputHelpDialog } from "./OutputHelpDialog";
import { Notice, type NoticeData } from "./Notice";
import { PanelHeader } from "./PanelHeader";
import type { OutputItem } from "../types";

function relTime(ms: number): string {
  const diff = Date.now() - ms;
  const min = Math.floor(diff / 60000);
  if (min < 1) return "刚刚";
  if (min < 60) return `${min} 分钟前`;
  const h = Math.floor(min / 60);
  if (h < 24) return `${h} 小时前`;
  return `${Math.floor(h / 24)} 天前`;
}

/**
 * 摘要最多露 10 个字（用户 2026-10-23 定的）：列表要的是「这是什么」，
 * 不是一段介绍。被截掉的那句完整留在悬停提示里，想细看也有得看。
 */
const SUMMARY_CHARS = 10;

function clipSummary(s: string): string {
  const chars = Array.from(s.trim());
  return chars.length > SUMMARY_CHARS
    ? `${chars.slice(0, SUMMARY_CHARS).join("")}…`
    : chars.join("");
}

/**
 * 产出面板：**所有会话共用的一张列表**（用户 2026-10-19 定的）。
 *
 * 它不是「最近文件」：里面只有模型**显式登记**过的成果（`kivai_output`）。
 * 读来参考的文件、中间文件都不该出现在这里——那条判据在 `deep/output.rs` 顶上，
 * 不在界面这一层；这里只负责把记录摆出来。
 *
 * 点一下的行为按 `kind` 分：文件用默认程序打开，目录直接打开文件夹。这两件事在
 * 后端是同一个 `ShellExecuteW`（目录的默认动作就是打开它），所以界面上也只给
 * 一个「打开」按钮，不按 kind 分两个——分两个的话，用户得先看懂那行小字才知道
 * 该点哪个。
 *
 * 「移除」只删这一行记录，**不删文件**。这是刻意的：按钮的字面意思就是「不想在
 * 这个列表里看到它了」，把它做成删文件是在赌用户没看清。单条移除不再要第二次
 * 点击（用户 2026-11-28 定的）；只有批量清理才弹确认框，因为那一次会带走很多条。
 */
export function OutputPanel({
  outputs,
  width,
  onClose,
  onOpen,
  onReveal,
  onRemove,
  onRemoveMany,
  onJump,
  notice,
  onDismissNotice,
}: {
  outputs: OutputItem[];
  /** 宽度（px）。和记忆面板共用 App 里同一个值，来回切换时主区域不该跟着变。 */
  width: number;
  onClose: () => void;
  onOpen: (id: string) => void;
  onReveal: (id: string) => void;
  onRemove: (id: string) => void;
  /** 批量移除选中的记录。失败时抛出，由确认框显示。 */
  onRemoveMany: (ids: string[]) => Promise<void>;
  /**
   * 跳到那条消息。和记忆面板一样：会话还在但消息被 `/clear` 了时传 `null`，
   * 只打开会话；会话已删除时界面不会调用（图标画斜杠变灰）。
   */
  onJump: (sessionId: string, messageId: string | null) => void;
  /** 产出面板里的读/删失败提示。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  // 「产出说明」弹框。面板上的规则文字都收进那里了（用户 2026-10-30 定的
  // 右侧面板版面标准：标题行只留 ? 和收起，正文只留列表）。
  const [helpOpen, setHelpOpen] = useState(false);
  /** 批量清理模式：每条产出前出现勾选框，底部出现操作栏。 */
  const [batchMode, setBatchMode] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(() => new Set());
  const [confirmRemove, setConfirmRemove] = useState(false);

  const pickedCount = outputs.filter((o) => picked.has(o.id)).length;
  const allPicked = outputs.length > 0 && pickedCount === outputs.length;
  const somePicked = pickedCount > 0 && !allPicked;

  // 列表变了（别处登记/移除）：已经不存在的 id 从勾选里拿掉，免得计数里
  // 留着一条点不动的幽灵。
  useEffect(() => {
    setPicked((prev) => {
      if (prev.size === 0) return prev;
      const live = new Set(outputs.map((o) => o.id));
      const next = new Set([...prev].filter((id) => live.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [outputs]);

  function enterBatch() {
    setPicked(new Set());
    setBatchMode(true);
  }

  function exitBatch() {
    setBatchMode(false);
    setPicked(new Set());
    setConfirmRemove(false);
  }

  function togglePick(id: string) {
    setPicked((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function toggleAll() {
    setPicked((prev) => {
      const next = new Set(prev);
      if (allPicked) {
        for (const o of outputs) next.delete(o.id);
      } else {
        for (const o of outputs) next.add(o.id);
      }
      return next;
    });
  }

  return (
    // 宽度和 `MemoryPanel` 共用 App 里同一个状态：两边都是右侧那一栏，来回切换时
    // 主区域不该跟着变宽变窄——那看起来像界面在闪。拖拽和范围也由 App 统一管。
    <aside
      style={{ width }}
      className="panel-in panel-edge flex shrink-0 flex-col bg-panel"
      // 和左栏一样是「面板级」一级区域：换外观后要按同一层浓度上色，
      // 否则整块不透明地把背景图挡住（用户 2026-11-06）。
      data-surface="panel"
    >
      <PanelHeader
        title="产出"
        helpLabel="产出说明"
        onHelp={() => setHelpOpen(true)}
        onClose={onClose}
      />

      {notice && (
        <div className="shrink-0 px-3 pt-2">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 统计行（用户 2026-11-28 定的）：和记忆面板那行统计一样的位置和字号，
          只报条数，不带详情按钮。右侧是批量清理入口；列表空着时不画它——
          没有东西可清。 */}
      <div className="flex h-9 shrink-0 items-center justify-between gap-2 border-b border-line/60 px-3 text-[12px] text-muted">
        <span className="min-w-0 truncate">共 {outputs.length} 条产出</span>
        {(outputs.length > 0 || batchMode) && (
          <button
            type="button"
            onClick={() => (batchMode ? exitBatch() : enterBatch())}
            // 进入后图标本身也是「退出」入口（和记忆面板一致：再点一次回到列表）。
            data-tip={batchMode ? "退出批量清理" : "批量清理"}
            aria-label={batchMode ? "退出批量清理" : "批量清理"}
            aria-pressed={batchMode}
            className={`flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded ${
              batchMode
                ? "bg-selected text-ink"
                : "text-muted hover:bg-hover hover:text-ink"
            }`}
          >
            <MemoryBatchIcon className="h-4 w-4" />
          </button>
        )}
      </div>

      {outputs.length === 0 ? (
        <div className="px-4 py-6 text-[12px] leading-relaxed text-muted">
          还没有产出。让 AI 写一份文档、做一张图或者整理一个目录，它做完之后会
          在这里留一条记录。
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          {outputs.map((o) => (
            <OutputRow
              key={o.id}
              output={o}
              batchMode={batchMode}
              picked={picked.has(o.id)}
              onTogglePick={() => togglePick(o.id)}
              onOpen={() => onOpen(o.id)}
              onReveal={() => onReveal(o.id)}
              onJump={onJump}
              // 单条移除直接执行（用户 2026-11-28 定的）：按钮已经写明只删记录，
              // 再要一次点击只是多一步，不是多一层保护。
              onRemove={() => onRemove(o.id)}
            />
          ))}
        </div>
      )}

      {/* 批量清理的操作栏贴在面板底部：左侧「全部」+ 已选计数，右侧取消/清理。
          只在批量模式下出现；退出后整条消失，回到原来的列表界面。 */}
      {batchMode && (
        <div className="flex shrink-0 items-center gap-2 border-t border-line/60 px-3 py-2 text-[12px]">
          <label className="flex cursor-pointer items-center gap-1.5 text-muted">
            <input
              type="checkbox"
              ref={(el) => {
                // 部分选中画成横线（原生复选框的第三态），点一下才是全选。
                if (el) el.indeterminate = somePicked;
              }}
              checked={allPicked}
              onChange={toggleAll}
              disabled={outputs.length === 0}
              aria-label="全选当前显示的产出"
              className="cursor-pointer accent-current disabled:cursor-not-allowed"
            />
            全部
          </label>
          {/* 计数是小字，一条都没勾时不占位置（和记忆面板一致）。 */}
          {picked.size > 0 && (
            <span className="text-[11px] text-muted">已选 {picked.size} 条</span>
          )}
          <span className="flex-1" />
          <button
            type="button"
            onClick={exitBatch}
            className="cursor-pointer rounded border border-line px-2.5 py-1 hover:bg-panel"
          >
            取消
          </button>
          <button
            type="button"
            onClick={() => setConfirmRemove(true)}
            disabled={picked.size === 0}
            className="flex cursor-pointer items-center gap-1.5 rounded bg-danger px-2.5 py-1 font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
          >
            <TrashIcon className="h-3 w-3" />
            清理
          </button>
        </div>
      )}

      {/* 只有批量清理再确认一次（用户 2026-11-28 定的）：一次会带走很多条。
          取消只关框，批量模式和已勾选的状态都留着，方便改选。 */}
      {confirmRemove && (
        <ConfirmActionDialog
          title="清理产出记录"
          actionLabel="清理"
          busyLabel="清理中…"
          tone="danger"
          icon={<TrashIcon className="h-3.5 w-3.5" />}
          onCancel={() => setConfirmRemove(false)}
          onConfirm={async () => {
            await onRemoveMany([...picked]);
            setConfirmRemove(false);
            setBatchMode(false);
            setPicked(new Set());
          }}
        >
          <div>选中的 {picked.size} 条产出记录会被移除。</div>
          <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
            移除后不能在列表里找回；磁盘上的文件不会被删除。
          </div>
          <div className="text-muted">其他产出和对话记录不受影响。</div>
        </ConfirmActionDialog>
      )}

      {helpOpen && <OutputHelpDialog onClose={() => setHelpOpen(false)} />}
    </aside>
  );
}

function OutputRow({
  output: o,
  batchMode,
  picked,
  onTogglePick,
  onOpen,
  onReveal,
  onJump,
  onRemove,
}: {
  output: OutputItem;
  batchMode: boolean;
  picked: boolean;
  onTogglePick: () => void;
  onOpen: () => void;
  onReveal: () => void;
  onJump: (sessionId: string, messageId: string | null) => void;
  onRemove: () => void;
}) {
  // 跳转图标照记忆面板的提示分两种；会话已经删了干脆不画这个图标，
  // 其他图标靠右自动补位。会话还在但那条消息被 /clear 了，只打开会话就行。
  const sessionGone = !o.sessionId || o.sessionTitle === null;
  const jumpToMessage = !!o.messageId && o.messageExists;
  const jumpTip = jumpToMessage ? "跳到来源消息" : "打开来源会话";

  return (
    <div
      // 批量模式下整行都是选择区：点范围内任意位置都切换选中。双击只算
      // 第一次点击（`detail === 1`），否则会「选中又取消」。
      onClick={
        batchMode
          ? (e) => {
              if (e.detail === 1) onTogglePick();
            }
          : undefined
      }
      className={`group border-b border-line/60 px-3 py-2.5 ${
        batchMode ? "cursor-pointer" : ""
      } ${batchMode && picked ? "bg-accent-soft/30" : ""}`}
    >
      <div className="flex items-start gap-2">
        {batchMode && (
          <input
            type="checkbox"
            checked={picked}
            onChange={onTogglePick}
            // 勾选框自己已经切换过一次，别再冒泡到整行的 onClick。
            onClick={(e) => e.stopPropagation()}
            aria-label="勾选这条产出"
            className="mt-[3px] shrink-0 cursor-pointer accent-current"
          />
        )}
        <span
          className="mt-[1px] shrink-0 text-[11px] text-muted"
          data-tip={o.kind === "dir" ? "文件夹" : "文件"}
        >
          {o.kind === "dir" ? "▸" : "·"}
        </span>
        <div className="min-w-0 flex-1">
          <div className="flex items-start gap-2">
            {batchMode || o.missing ? (
              // 批量模式下标题不再当打开按钮：整行点击已经是「选中」，
              // 再让它打开文件，一次点击就有了两种意思。
              // 文件不在了也一样：标题只作展示，不能点、不弹提示。
              <span
                className={`min-w-0 flex-1 truncate text-left text-[13px] leading-snug ${
                  o.missing ? "text-muted line-through" : "text-ink"
                }`}
                data-tip={o.missing ? "文件已经不在了" : o.path}
              >
                {o.title}
              </span>
            ) : (
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  onOpen();
                }}
                className="min-w-0 flex-1 cursor-pointer truncate text-left text-[13px] leading-snug text-ink hover:text-accent"
                data-tip={o.path}
              >
                {o.title}
              </button>
            )}
            {o.missing && (
              <span
                className="shrink-0 rounded border border-danger/40 px-1 text-[11px] text-danger"
                data-tip="登记之后文件被移动或删除了。"
              >
                不在了
              </span>
            )}
          </div>

          {o.summary && (
            <div
              className="selectable mt-0.5 truncate text-[11px] leading-relaxed text-muted"
              data-tip={o.summary}
            >
              {clipSummary(o.summary)}
            </div>
          )}

          <div className="mt-1 flex items-center gap-2 text-[11px] text-muted">
            <span className="min-w-0 flex-1 truncate">
              {o.sessionTitle ?? "会话已删除"} · {relTime(o.createdAt)}
            </span>
            {/* 批量模式下右下的动作全部收起来（用户 2026-11-28 定的）：打开、
                显示、跳转、单条清理都会和「点哪都能选」打架。 */}
            {!batchMode && (
              <span className="flex shrink-0 items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
                {!o.missing && (
                  <button
                    onClick={(e) => {
                      e.stopPropagation();
                      onReveal();
                    }}
                    className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-accent"
                    data-tip="在文件夹中显示"
                    aria-label="在文件夹中显示"
                  >
                    <FolderOpenIcon className="h-3.5 w-3.5" />
                  </button>
                )}
                {!sessionGone && (
                  <button
                    type="button"
                    onClick={(e) => {
                      e.stopPropagation();
                      onJump(o.sessionId, jumpToMessage ? o.messageId : null);
                    }}
                    data-tip={jumpTip}
                    aria-label={jumpTip}
                    className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-accent"
                  >
                    <MessageIcon className="h-3.5 w-3.5" />
                  </button>
                )}
                <button
                  onClick={(e) => {
                    e.stopPropagation();
                    onRemove();
                  }}
                  className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-danger"
                  data-tip="只移除记录，不删文件"
                  aria-label="只移除记录，不删文件"
                >
                  <TrashIcon className="h-4 w-4" />
                </button>
              </span>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
