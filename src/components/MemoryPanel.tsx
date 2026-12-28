import { useEffect, useState } from "react";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import {
  InfoIcon,
  MemoryBatchIcon,
  MessageIcon,
  PencilIcon,
  RefreshIcon,
  SearchIcon,
  TrashIcon,
  XIcon,
} from "./icons";
import { MemoryHelpDialog } from "./MemoryHelpDialog";
import { Notice, type NoticeData } from "./Notice";
import { PanelHeader } from "./PanelHeader";
import type {
  CleanupDigest,
  DailyRetention,
  Memory,
  MemoryDigest,
} from "../types";

// 档位只露名字，天数不上面（用户 2026-11-06 定的）：天数属于实现细节，
// 界面上给人看的是「记得住多久」这个直觉。名字也不常驻在横线下面了，
// 改成鼠标移到对应刻度时的提示。
const RETENTION_OPTIONS: { value: DailyRetention; hint: string }[] = [
  { value: 7, hint: "弱：日常记忆保留得短一些" },
  { value: 15, hint: "中等：日常记忆保留得适中" },
  { value: 60, hint: "强：日常记忆保留得久一些" },
];

/**
 * 日常行正文的编辑上限。和 Rust 的 `memory::DAILY_MERGE_MAX_CHARS` 对齐：
 * 日常合并可以到 120 字（事实和经历同一口径），晋升后深度层才按各自的
 * 上限收窄（chunk 80、fact 200）。这里按深度 chunk 的 80 字卡会把合法的
 * 81–120 字日常行（尤其是事实）挡在面板外。
 */
const MEMORY_MAX_CHARS = 120;

/** 三档保留强度：横线上三个刻度，点哪个跳哪个，移上去给档位提示。 */
function RetentionSlider({
  value,
  onChange,
}: {
  value: DailyRetention;
  onChange: (v: DailyRetention) => void;
}) {
  const index = Math.max(
    0,
    RETENTION_OPTIONS.findIndex((o) => o.value === value),
  );
  return (
    <div
      className="flex min-w-0 flex-1 items-center"
      data-tip="日常记忆保留多久。超过之后不再注入给 AI；已经沉淀过的条目到期清理。不改 800 字总预算。"
    >
      <div className="relative flex flex-1 items-center justify-between">
        <span
          aria-hidden="true"
          className="pointer-events-none absolute inset-x-2 top-1/2 h-px -translate-y-1/2 bg-line"
        />
        {RETENTION_OPTIONS.map((o, i) => {
          const on = i === index;
          return (
            <button
              key={o.value}
              type="button"
              onClick={() => onChange(o.value)}
              data-tip={o.hint}
              aria-label={o.hint}
              aria-pressed={on}
              className="group relative flex h-4 w-4 shrink-0 cursor-pointer items-center justify-center"
            >
              <span
                className={`block w-[2px] rounded-full transition-all ${
                  on
                    ? "h-3.5 bg-accent"
                    : "h-2 bg-line group-hover:h-3 group-hover:bg-muted"
                }`}
              />
            </button>
          );
        })}
      </div>
    </div>
  );
}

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
 * 「上次整理怎么样」那一行。
 *
 * 抽取用的是当前会话模型，本地小模型跑结构化提炼容易失败。如果不说，
 * 用户只会觉得「它怎么没记住」，且完全无从排查。
 *
 * 顶部只回执两个数：新增几条、更正几条（用户 2026-11-05 定的）。更正不能并进
 * 「新增」：用户当场纠正过的事只说「新增 0 条」，他会以为纠正没生效。失败原因和
 * `note` 这类交代不铺在界面上，点旁边的详情图标再展开。
 */
function DigestLine({
  digest,
  onRefresh,
}: {
  digest: MemoryDigest | null;
  /** 刷新从外面那行挪进详情里了：只有看详情的时候才需要重新读库。 */
  onRefresh: () => void;
}) {
  const [open, setOpen] = useState(false);
  const when = digest ? relTime(digest.at) : "";
  const line = digest
    ? `上次整理新增 ${digest.added} 条、更正 ${digest.corrected} 条（${when}）`
    : "还没整理过日常记忆。";

  return (
    <div>
      {/* 图标和这行文字居中对齐：原来 items-start 时图标贴顶，看起来像掉出去了。 */}
      <div className="flex items-center gap-1.5">
        <span className={`min-w-0 ${digest?.error ? "text-danger" : ""}`}>{line}</span>
        <button
          type="button"
          onClick={() => setOpen((v) => !v)}
          aria-label={open ? "收起整理详情" : "整理详情"}
          aria-expanded={open}
          className={`-mr-1 flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded ${
            open
              ? "bg-selected text-ink"
              : "text-muted hover:bg-hover hover:text-ink"
          }`}
        >
          <InfoIcon className="h-3 w-3" />
        </button>
      </div>

      {open && (
        <div className="mt-1.5 border-t border-line/60 pt-1.5 text-[11px]">
          {/* 刷新和第一条详情（整理时间）同一行、靠右：原来它自己占一行，
              和下面的内容之间空出一块，看起来像两块东西。 */}
          <div className="flex items-start gap-2">
            <div className="min-w-0 flex-1 space-y-1">
              {digest && (
                <>
                  <DetailRow label="整理时间" value={when} />
                  <DetailRow label="新增" value={`${digest.added} 条`} />
                  <DetailRow label="更正" value={`${digest.corrected} 条`} />
                  {digest.error && (
                    <DetailRow label="失败原因" value={digest.error} danger />
                  )}
                  {digest.note && <DetailRow label="说明" value={digest.note} />}
                </>
              )}
            </div>
            <button
              type="button"
              onClick={onRefresh}
              className="flex shrink-0 cursor-pointer items-center gap-1 rounded border border-line px-1.5 py-0.5 text-[11px] text-muted hover:border-accent hover:text-accent"
            >
              <RefreshIcon className="h-3 w-3" />
              刷新
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

function DetailRow({
  label,
  value,
  danger = false,
}: {
  label: string;
  value: string;
  danger?: boolean;
}) {
  return (
    <div className="flex gap-2">
      <span className="w-14 shrink-0 text-muted">{label}</span>
      <span
        className={`min-w-0 flex-1 selectable ${danger ? "text-danger" : "text-ink"}`}
      >
        {value}
      </span>
    </div>
  );
}

/**
 * 一条记忆的「跳到来源对话」按钮。
 *
 * - 来源会话没了：图标上画一道斜杠、整体变灰，鼠标移上去说「会话已删除」；
 * - 会话还在但那条消息被 `/clear` 了：按钮照常可用，只打开会话；
 * - 锚点推不出来（老库升级时也补不上的）：同样只打开会话。
 */
function MemoryJumpButton({
  memory,
  onJump,
}: {
  memory: Memory;
  onJump: (sessionId: string, messageId: string | null) => void;
}) {
  const sessionId = memory.sourceSessionId;
  const gone = !sessionId || !memory.sourceSessionExists;
  const toMessage = !!memory.sourceMessageId && memory.sourceMessageExists;
  const tip = !sessionId
    ? "这条记忆没有来源会话"
    : !memory.sourceSessionExists
      ? "会话已删除"
      : toMessage
        ? "跳到来源消息"
        : "打开来源会话";

  return (
    <button
      type="button"
      onClick={() => {
        if (!sessionId || !memory.sourceSessionExists) return;
        onJump(sessionId, toMessage ? memory.sourceMessageId : null);
      }}
      // 不用 `disabled`：禁用按钮在部分浏览器里收不到悬停事件，提示就出不来。
      // 视觉上靠颜色和斜杠说明它不可用，点击本身是无操作。
      aria-disabled={gone}
      data-tip={tip}
      aria-label={tip}
      className={`flex h-6 w-6 shrink-0 items-center justify-center rounded ${
        gone
          ? "cursor-not-allowed text-muted/60"
          : "cursor-pointer text-muted hover:bg-hover hover:text-accent"
      }`}
    >
      <span className="relative flex items-center justify-center">
        <MessageIcon className="h-3.5 w-3.5" />
        {gone && (
          <span className="pointer-events-none absolute left-1/2 top-1/2 h-[1.5px] w-[18px] -translate-x-1/2 -translate-y-1/2 rotate-45 rounded-full bg-current" />
        )}
      </span>
    </button>
  );
}

// 这里原来有 `phaseLabel` / `DreamEntry` / `DreamLog` 三块，就是面板上的「梦境日志」。
// 2026-10-16 用户要求一起删掉，一个字不提：「长期记忆和梦境记忆都是隐藏机制，
// 只给开关，内容不给用户看」。**代价是明说过的**——做梦改了什么、有没有失败，
// 界面上从此看不到了，`dreams` 表还在库里，要查得查库。

export function MemoryPanel({
  memories,
  digest,
  cleanup,
  retention,
  width,
  onClose,
  onRefresh,
  onUpdate,
  onDelete,
  onDeleteMany,
  onRetention,
  onJump,
  notice,
  onDismissNotice,
}: {
  memories: Memory[];
  digest: MemoryDigest | null;
  cleanup: CleanupDigest | null;
  /** 日常记忆保留档位（7 / 15 / 60 天）。 */
  retention: DailyRetention;
  /** 宽度（px）。和产出面板共用 App 里同一个值——来回切换时主区域不该跟着变。 */
  width: number;
  onClose: () => void;
  onRefresh: () => void;
  onUpdate: (id: string, content: string) => void;
  onDelete: (id: string) => void;
  /** 批量删选中的日常记忆。失败时抛出，由确认框显示。 */
  onDeleteMany: (ids: string[]) => Promise<void>;
  onRetention: (v: DailyRetention) => void;
  /**
   * 跳到这条记忆的来源对话。
   *
   * `messageId` 为空 = 只打开会话（老记忆没有锚点，或那条消息已经被清掉了）。
   */
  onJump: (sessionId: string, messageId: string | null) => void;
  /** 记忆面板里的读/改/删失败提示。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  /** 编辑框里的本地校验提示。超长时不关编辑框，草稿不能丢。 */
  const [editError, setEditError] = useState<string | null>(null);
  /** 批量清理模式：每条日常记忆前出现勾选框，底部出现操作栏。 */
  const [batchMode, setBatchMode] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(() => new Set());
  const [confirmDelete, setConfirmDelete] = useState(false);
  /** 关键词过滤。空串 = 不筛。大小写不敏感，只按内容子串匹配。 */
  const [query, setQuery] = useState("");
  // 「记忆说明」弹框。原来常驻在面板底部的三段解释都收进那里了
  // （用户 2026-10-30 定的右侧面板版面标准：标题行只留 ? 和收起，正文只留列表）。
  const [helpOpen, setHelpOpen] = useState(false);

  // 关键词只筛内容，不碰原始列表：搜不到时列表要能一键回到全部，
  // 不需要重新读库。
  const keyword = query.trim().toLowerCase();
  const shown = keyword
    ? memories.filter((m) => m.content.toLowerCase().includes(keyword))
    : memories;

  // 「全部」只作用于当前可见的（有搜索词时就是搜索结果）。
  const pickedVisible = shown.filter((m) => picked.has(m.id)).length;
  const allVisiblePicked = shown.length > 0 && pickedVisible === shown.length;
  const someVisiblePicked = pickedVisible > 0 && !allVisiblePicked;

  // 列表变了（后台整理、手动刷新）：已经不存在的 id 从勾选里拿掉，免得计数里
  // 留着一条点不动的幽灵。
  useEffect(() => {
    setPicked((prev) => {
      if (prev.size === 0) return prev;
      const live = new Set(memories.map((m) => m.id));
      const next = new Set([...prev].filter((id) => live.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [memories]);

  function enterBatch() {
    // 正在编辑的那条先收掉：批量模式下整张卡片都是选择区，编辑框留着会和
    // 「点哪都能选」打架，而且双击编辑在批量模式下已经关掉了。
    setEditingId(null);
    setDraft("");
    setEditError(null);
    setPicked(new Set());
    setBatchMode(true);
  }

  function exitBatch() {
    setBatchMode(false);
    setPicked(new Set());
    setConfirmDelete(false);
  }

  function togglePick(id: string) {
    setPicked((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function toggleAllVisible() {
    setPicked((prev) => {
      const next = new Set(prev);
      if (allVisiblePicked) {
        for (const m of shown) next.delete(m.id);
      } else {
        for (const m of shown) next.add(m.id);
      }
      return next;
    });
  }

  return (
    // 宽度和 `OutputPanel` 共用 App 里同一个状态：两边都是右侧那一栏，来回切换时
    // 主区域不该跟着变宽变窄——那看起来像界面在闪。拖拽和范围也由 App 统一管。
    <div
      style={{ width }}
      className="panel-in panel-edge flex shrink-0 flex-col bg-panel"
      // 和左栏一样是「面板级」一级区域：换外观后要按同一层浓度上色，
      // 否则整块不透明地把背景图挡住（用户 2026-11-06）。
      data-surface="panel"
    >
      <PanelHeader
        title="记忆"
        helpLabel="记忆说明"
        onHelp={() => setHelpOpen(true)}
        onClose={onClose}
      />

      {notice && (
        <div className="shrink-0 px-3 pt-2">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 顶部只留「上次整理」这一条简短回执；清理的回执和相关提示都收进
          「记忆说明」（用户 2026-10-31 定的）。 */}
      <div className="border-b border-line/60 px-3 py-2 text-[12px] text-muted">
        <DigestLine digest={digest} onRefresh={onRefresh} />
      </div>

      <div className="border-b border-line/60 px-3 py-2">
        <div className="flex items-center gap-2 text-[12px] text-muted">
          <span className="shrink-0">记忆依赖：</span>
          <RetentionSlider value={retention} onChange={onRetention} />
        </div>
        {/* 搜索框和批量清理图标同一行：搜索占剩余宽度，图标永远在最右边。
            放大镜不是常驻装饰——它和「关键词搜索」一起当提示词用，一输入就一起消失。 */}
        <div className="mt-2 flex items-center gap-2">
          <div className="relative flex h-7 min-w-0 flex-1 items-center rounded-md border border-line bg-canvas">
            <input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              aria-label="关键词搜索"
              className="min-w-0 flex-1 bg-transparent px-2 py-1 text-[12px] text-ink outline-none"
            />
            {!query && (
              <span className="pointer-events-none absolute inset-y-0 left-2 flex items-center gap-1 text-[12px] text-muted">
                <SearchIcon className="h-3.5 w-3.5 shrink-0" />
                关键词搜索
              </span>
            )}
            {query && (
              <button
                type="button"
                onClick={() => setQuery("")}
                aria-label="清除搜索"
                data-tip="清除搜索"
                className="mr-1 flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
              >
                <XIcon className="h-3 w-3" />
              </button>
            )}
          </div>
          {(memories.length > 0 || batchMode) && (
            <button
              type="button"
              onClick={() => (batchMode ? exitBatch() : enterBatch())}
              // 进入后图标本身也是「退出」入口（用户 2026-11-20 定的：再点一次
              // 就回到原来的界面）。批量模式下用强调色底说明现在处在选择状态。
              data-tip={batchMode ? "退出批量清理" : "批量清理"}
              aria-label={batchMode ? "退出批量清理" : "批量清理"}
              aria-pressed={batchMode}
              // `h-7` 和搜索框同高：鼠标移入时那块背景和搜索框上下齐平。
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
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-2">
        {memories.length === 0 ? (
          <div className="px-2 py-4 text-[12px] leading-relaxed text-muted">
            还没有记住任何事。聊几轮之后，AI 会自动把关于你的稳定信息挑出来放在这里，
            你随时可以改或删。
          </div>
        ) : shown.length === 0 ? (
          <div className="px-2 py-4 text-[12px] leading-relaxed text-muted">
            没有找到包含「{query.trim()}」的日常记忆。
          </div>
        ) : (
          shown.map((m) => (
            <div
              key={m.id}
              // 批量模式下整张卡片就是选择区：点范围内任意位置都切换选中。
              // 双击只算第一次点击（`detail === 1`），否则会「选中又取消」。
              onClick={
                batchMode
                  ? (e) => {
                      if (e.detail === 1) togglePick(m.id);
                    }
                  : undefined
              }
              // 批量模式下在卡片左侧让出勾选框的位置（`pl-7`），选中时整条
              // 换成强调色边框——和项目/子 Agent 的多选列表保持同一种反馈。
              className={`group relative mb-1.5 rounded border p-2 ${
                batchMode ? "cursor-pointer pl-7" : ""
              } ${
                batchMode && picked.has(m.id)
                  ? "border-accent/50 bg-accent-soft/30"
                  : "border-line/60 bg-canvas"
              }`}
            >
              {batchMode && (
                <input
                  type="checkbox"
                  checked={picked.has(m.id)}
                  onChange={() => togglePick(m.id)}
                  // 勾选框自己已经切换过一次，别再冒泡到卡片的 onClick。
                  onClick={(e) => e.stopPropagation()}
                  aria-label="勾选这条日常记忆"
                  className="absolute left-2 top-2.5 cursor-pointer accent-current"
                />
              )}
              {editingId === m.id ? (
                <>
                  <textarea
                    autoFocus
                    value={draft}
                    onChange={(e) => {
                      setDraft(e.target.value);
                      if (editError) setEditError(null);
                    }}
                    onBlur={() => {
                      const text = draft.trim();
                      // 日常行正文有 120 字上限（合并口径）。这里不截断、直接拦住：
                      // 悄悄砍掉半句比报错更糟。编辑框和草稿都留着让用户改。
                      const len = [...text].length;
                      if (len > MEMORY_MAX_CHARS) {
                        setEditError(
                          `最多 ${MEMORY_MAX_CHARS} 个字符，现在 ${len} 个。删减后再保存。`,
                        );
                        return;
                      }
                      if (text && text !== m.content) {
                        onUpdate(m.id, text);
                      }
                      setEditingId(null);
                      setEditError(null);
                    }}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && !e.shiftKey) e.currentTarget.blur();
                      if (e.key === "Escape") {
                        setEditingId(null);
                        setEditError(null);
                      }
                    }}
                    rows={2}
                    className="w-full resize-none bg-transparent text-[12px] outline-none"
                  />
                  <div className="mt-0.5 flex items-start justify-between gap-2 text-[10px] text-muted">
                    <span className="text-danger">{editError}</span>
                    <span className="shrink-0">
                      {[...draft.trim()].length}/{MEMORY_MAX_CHARS}
                    </span>
                  </div>
                </>
              ) : (
                <div
                  // 批量模式下不能双击编辑：整条都是选择区，光标也换成手型。
                  className={`selectable break-words text-[12px] leading-relaxed ${
                    batchMode ? "cursor-pointer" : "cursor-text"
                  }`}
                  onDoubleClick={
                    batchMode
                      ? undefined
                      : () => {
                          setEditingId(m.id);
                          setDraft(m.content);
                          setEditError(null);
                        }
                  }
                  data-tip={batchMode ? undefined : "双击编辑"}
                >
                  {m.content}
                </div>
              )}

              {/* 信号是**常显**的（不像右边那几个按钮只在悬停时出现）：
                  它们解释了「这条为什么会被挑走」，藏起来就等于没解释。 */}
              <div className="mt-1 flex items-center gap-2 text-[11px] text-muted">
                {/* 层徽章（日常/深度）删掉了：这一栏里只有日常记忆，标一层名字
                    只会让人问「那深度在哪」。 */}
                {m.corrected && (
                  <span
                    className="shrink-0 rounded bg-accent-soft px-1 text-[11px] text-accent"
                    data-tip="这条被你纠正过：可能是在对话里当场纠正的，也可能是在这里手动改的。内容以你后来的说法为准；手动改的会在下次整理时同步进深度记忆，之后深度层再合并、改写也不会把它锁死。"
                  >
                    已更正
                  </span>
                )}

                {/* 「从工作目录里来的」要标出来：它解释这条记忆是怎么来的。
                    2026-10-28 起本机工具属于基础功能，这类记忆和别的日常记忆一样
                    参与对话，不再随深度AI 开关封存。 */}
                {m.fromTools && (
                  <span
                    className="shrink-0 rounded bg-accent-soft px-1 text-[11px] text-accent"
                    data-tip="这条提到的路径或文件名，是工具真的看过的东西。"
                  >
                    工作目录
                  </span>
                )}

                {/* 这两个信号摆出来用户才看得懂为什么某几条会被挑走。
                    是 0 就不显示，免得满屏 ×0。 */}
                {m.hits > 0 && (
                  <span className="shrink-0" data-tip={`被重复提到过 ${m.hits} 次`}>
                    ×{m.hits}
                  </span>
                )}
                {m.sourceSessions > 1 && (
                  <span className="shrink-0" data-tip={`来自 ${m.sourceSessions} 个不同会话`}>
                    {m.sourceSessions} 会话
                  </span>
                )}

                <span className="flex-1" />
                {/* 行尾操作自己处理点击，别冒泡成「切换选中」——一次点击只做一件事。 */}
                <span
                  onClick={(e) => e.stopPropagation()}
                  className="flex shrink-0 items-center gap-2 opacity-0 transition-opacity group-hover:opacity-100"
                >
                  <span>{relTime(m.updatedAt)}</span>
                  <span className="flex items-center gap-1">
                    <MemoryJumpButton memory={m} onJump={onJump} />
                    {/* 批量模式下没有编辑：铅笔藏掉后这一组右对齐，跳转图标自然右移。 */}
                    {!batchMode && (
                      <button
                        onClick={() => {
                          setEditingId(m.id);
                          setDraft(m.content);
                        }}
                        className={`flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded ${
                          editingId === m.id
                            ? "bg-selected text-ink"
                            : "text-muted hover:bg-hover hover:text-ink"
                        }`}
                        data-tip="编辑这条记忆"
                        aria-label="编辑这条记忆"
                      >
                        <PencilIcon className="h-4 w-4" />
                      </button>
                    )}
                    <button
                      onClick={() => onDelete(m.id)}
                      className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-danger"
                      data-tip="删除这条记忆（不能恢复）"
                      aria-label="删除这条记忆"
                    >
                      <TrashIcon className="h-4 w-4" />
                    </button>
                  </span>
                </span>
              </div>
            </div>
          ))
        )}
      </div>

      {/* 批量清理的操作栏贴在面板底部：左侧「全部」+ 已选计数，右侧取消/清理。
          只在批量模式下出现；退出后整条消失，回到原来的列表界面。 */}
      {batchMode && (
        <div className="flex shrink-0 items-center gap-2 border-t border-line/60 px-3 py-2 text-[12px]">
          <label className="flex cursor-pointer items-center gap-1.5 text-muted">
            <input
              type="checkbox"
              ref={(el) => {
                // 部分选中画成横线（原生复选框的第三态），点一下才是全选。
                if (el) el.indeterminate = someVisiblePicked;
              }}
              checked={allVisiblePicked}
              onChange={toggleAllVisible}
              disabled={shown.length === 0}
              aria-label="全选当前显示的日常记忆"
              className="cursor-pointer accent-current disabled:cursor-not-allowed"
            />
            全部
          </label>
          {/* 计数是**小字**，一条都没勾时不占位置（用户 2026-11-20 定的）。 */}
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
            onClick={() => setConfirmDelete(true)}
            disabled={picked.size === 0}
            className="flex cursor-pointer items-center gap-1.5 rounded bg-danger px-2.5 py-1 font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
          >
            <TrashIcon className="h-3 w-3" />
            清理
          </button>
        </div>
      )}

      {/* 清理前再确认一次（用户 2026-11-20 定的）：删除不可恢复。确认框里的
          取消只关框，批量模式和已勾选的状态都留着，方便改选。 */}
      {confirmDelete && (
        <ConfirmActionDialog
          title="清理日常记忆"
          actionLabel="清理"
          busyLabel="清理中…"
          tone="danger"
          icon={<TrashIcon className="h-3.5 w-3.5" />}
          onCancel={() => setConfirmDelete(false)}
          onConfirm={async () => {
            await onDeleteMany([...picked]);
            setConfirmDelete(false);
            setBatchMode(false);
            setPicked(new Set());
          }}
        >
          <div>选中的 {picked.size} 条日常记忆会被删掉。</div>
          <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
            删除不可恢复（没有回收站）。
          </div>
          <div className="text-muted">
            已经进入长期记忆的条目，在深度 AI 和梦境都开着时会连带删除对应的长期记忆；来源会话和对话记录不会跟着删。
          </div>
        </ConfirmActionDialog>
      )}

      {/* 底部原来常驻三段解释（日常记忆是什么、内容会自己变、工作目录标记），
          2026-10-30 全部收进「记忆说明」弹框，面板只留列表和状态行。 */}
      {helpOpen && (
        <MemoryHelpDialog
          cleanup={cleanup}
          onClose={() => setHelpOpen(false)}
        />
      )}
    </div>
  );
}
