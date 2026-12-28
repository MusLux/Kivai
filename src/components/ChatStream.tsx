import {
  Fragment,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { ArrowDownIcon, FolderPlusIcon, GearIcon, HelpIcon } from "./icons";
import { ErrorBoundary } from "./ErrorBoundary";
import { MessageView } from "./MessageView";
import type { CompactionBoundary, OutputItem, StreamItem } from "../types";
import { CompactionDivider } from "./CompactionDivider";

/** 右侧目录里每条内容截多长（用户原话和 AI 回答各截这么多）。 */
const OUTLINE_EXCERPT = 60;

interface OutlineEntry {
  id: string;
  ask: string;
  answer: string;
}

/** 计划停下来等用户回答时，显示在对话区末尾的那张卡。 */
export interface PlanAsk {
  /** 计划里那一步的 id：点选项时后端靠它确认选的是哪一问。 */
  stepId: string;
  question: string;
  options: string[];
  checked: string[];
}

/** 压成一行再截断：目录是速览，不展示换行、代码块和链接语法。 */
function excerpt(text: string): string {
  const flat = text
    .replace(/```[\s\S]*?```/g, "〔代码〕")
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
  return flat.length > OUTLINE_EXCERPT ? `${flat.slice(0, OUTLINE_EXCERPT)}…` : flat;
}

/**
 * 消息流。
 *
 * 自动吸底只在用户本来就贴着底部时才生效——否则用户往上翻看历史时，
 * 新吐出来的字会一直把他拽回底部，完全没法读。
 */
export function ChatStream({
  items,
  compactions,
  outputs,
  focus,
  pinBottomAt,
  onOpenSettings,
  onOpenWorkspace,
  onOpenHelp,
  emptyComposer,
  planAsk,
  onPickPlanOption,
}: {
  items: StreamItem[];
  /**
   * 会话时间线上的压缩边界。每条画在 `anchorMessageId` 那条消息下面：上面的
   * 原文还在库里、界面上也照常显示，但发给模型时由摘要代替。
   */
  compactions: CompactionBoundary[];
  /**
   * 产出列表（全局）。用来把产出系统登记的交付物按 `messageId` 挂回对应
   * 助手消息的结果区，不在这里展示完整列表。
   */
  outputs?: OutputItem[];
  /**
   * 「回到对话」要跳到的那条消息。
   *
   * 带 `at` 是为了**同一条消息能再跳一次**：只存 id 的话，第二次点「回到对话」
   * 状态没变、effect 不会重跑。`at` 是 App 点按钮那一刻的时间戳。
   */
  focus?: { id: string; at: number } | null;
  /**
   * 发消息那一刻自增：不管用户刚才翻到多早，都拉回最新一轮。
   *
   * 值本身没有意义，只用来区分「又发了一次」。1 是初值，所以第一次发送
   * 从 1 变 2 也照样能触发。
   */
  pinBottomAt?: number;
  /**
   * 新会话首屏用的输入框。由 App 把整个 `<Composer>` 作为元素传进来：
   * 草稿、附件这些状态都在 Composer 内部，这里再渲染一份会分叉。有消息时
   * App 把它放回底部——位置变了实例会重新挂载，但那一刻草稿已经清空、
   * 附件也已经交给发送，不会丢东西。
   */
  emptyComposer: React.ReactNode;
  /** 空状态卡片的动作。由 App 给，空状态自己不知道那些入口在谁手里。 */
  onOpenSettings: () => void;
  onOpenWorkspace: () => void;
  onOpenHelp: () => void;
  /**
   * 计划停在 blocked、之后用户还没发新消息时，把问题放在对话末尾。
   *
   * 数据来自计划里的 `blocked`，不在这里解析模型正文；计划一更新或用户
   * 一发消息，App 就传 `null`，这张卡自动消失。
   */
  planAsk?: PlanAsk | null;
  /** 点某个可选项（0 起）：直接确认，返回 false = 后端没接住。 */
  onPickPlanOption?: (index: number) => boolean | void | Promise<boolean>;
}) {
  const boxRef = useRef<HTMLDivElement>(null);
  const [stuck, setStuck] = useState(true);
  const stuckRef = useRef(true);
  // 已经处理过哪一次跳转。存 `at` 而不是 id：同一条消息的第二次跳转是**新的一次**。
  const appliedFocus = useRef<number | null>(null);
  const [highlightId, setHighlightId] = useState<string | null>(null);
  // 每条助手消息的产出记录（按 messageId 分组）；outputs 没变时引用稳定，
  // 不破坏 MessageView 的 memo。结果区渲染哪些类型由 MessageView 按路径判断。
  const outputsByMessage = useMemo(() => {
    const map = new Map<string, OutputItem[]>();
    for (const o of outputs ?? []) {
      if (!o.messageId) continue;
      const list = map.get(o.messageId);
      if (list) list.push(o);
      else map.set(o.messageId, [o]);
    }
    return map;
  }, [outputs]);

  /**
   * 右侧会话标签：**一轮一枚小横杠**，竖着排在主区右缘、整体居中。
   *
   * 它是「速览 + 跳转」，不是第二份聊天记录：每条只截固定长度，鼠标移上去
   * 放大并在左边浮出这一问一答的预览，点了滚到那条消息（和「回到对话」
   * 同一种高亮）。当前读到的那一轮横杠更长、更深，位置跟着滚动走。
   */
  const [activeAskId, setActiveAskId] = useState<string | null>(null);
  /** 正在预览哪一轮、预览卡的中心落在消息流里的哪个高度。 */
  const [preview, setPreview] = useState<{ id: string; top: number } | null>(null);
  const hoverTimer = useRef<number | null>(null);
  const highlightTimer = useRef<number | null>(null);
  /**
   * 点标签跳转后，这段时间内不按滚动位置改写「选中」——
   * 目标靠底时 `scrollIntoView` 会被夹到最底，按中线算会算成别的轮次。
   * 用户真的接着滚了，600ms 早过去了，照常跟随。
   */
  const jumpSuppressUntil = useRef(0);

  // 一遍扫完：每一问配它紧随其后的第一条回答。流式时 items 每个字都会变，
  // 这里不能对每条消息再 slice + find（长对话会变成平方级）。
  const outlineEntries = useMemo<OutlineEntry[]>(() => {
    const out: OutlineEntry[] = [];
    let pending: OutlineEntry | null = null;
    for (const m of items) {
      // 子 Agent 的结果通知、失败/空输出的系统通知都不是「某一问的回答」：
      // 它们夹在中间时，这一问的答案仍然是后面那条助手消息，不能被通知顶掉。
      if (m.role === "subagent" || m.role === "notice") continue;
      if (m.role === "user") {
        pending = { id: m.id, ask: excerpt(m.content), answer: "" };
        out.push(pending);
      } else if (pending) {
        pending.answer = excerpt(m.content);
        pending = null;
      }
    }
    return out;
  }, [items]);

  function onScroll() {
    const el = boxRef.current;
    if (!el) return;
    // 距底部 80px 内算「贴着底」
    const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
    stuckRef.current = atBottom;
    setStuck(atBottom);

    // 标签里标出「现在读到哪一问」。只在值真的变了时 set，滚动时不会额外渲染。
    // 刚点过标签的那一下不覆盖：那一下的选中已经定了。
    if (performance.now() < jumpSuppressUntil.current) return;
    const active = findActiveAsk();
    setActiveAskId((prev) => (prev === active ? prev : active));
  }

  /**
   * 现在读到哪一轮：取消息流**垂直中线**所在的那条消息，再往前找它的提问。
   *
   * 原来用的是「容器顶部往下 120px 以内最后一条用户消息」——跳转是按 `center`
   * 对齐的，被跳的那条落在中线，中线往上那段还是上一轮，于是标出来的永远是
   * **上一根**横杠（用户 2026-10-28 发现）。中线法对「跳转后」「读回答时」
   * 「一问一答都只露一半」都对得上。
   */
  function findActiveAsk(): string | null {
    const el = boxRef.current;
    if (!el) return null;
    const nodes = Array.from(el.querySelectorAll<HTMLElement>("[data-mid]"));
    if (nodes.length === 0) return null;

    // 整段一屏放得下：眼前就是全部，标最后一轮（最新）最不误导。
    if (el.scrollHeight <= el.clientHeight + 1) {
      for (let i = nodes.length - 1; i >= 0; i--) {
        if (nodes[i].dataset.role === "user") return nodes[i].dataset.mid ?? null;
      }
      return null;
    }

    const boxRect = el.getBoundingClientRect();
    const center = boxRect.top + boxRect.height / 2;

    // 中线落在哪条消息里；落在两条之间的空隙时取离中线近的那条。
    let hit: HTMLElement | null = null;
    let prev: HTMLElement | null = null;
    let prevBottom = -Infinity;
    for (const node of nodes) {
      const r = node.getBoundingClientRect();
      if (r.bottom >= center) {
        if (r.top <= center) hit = node;
        else if (prev && center - prevBottom <= r.top - center) hit = prev;
        else hit = node;
        break;
      }
      prev = node;
      prevBottom = r.bottom;
    }
    // 中线在所有消息下面（消息还没铺满）：标最后一轮。
    hit ??= nodes[nodes.length - 1];

    // 答案也属于它那一轮：从命中那条往前找最近的用户消息。
    for (let i = nodes.indexOf(hit); i >= 0; i--) {
      if (nodes[i].dataset.role === "user") return nodes[i].dataset.mid ?? null;
    }
    // 中线在第一条提问之前：标第一问。
    for (const node of nodes) {
      if (node.dataset.role === "user") return node.dataset.mid ?? null;
    }
    return null;
  }

  // 内容变化时，如果之前是贴底的，就继续贴底
  useEffect(() => {
    const el = boxRef.current;
    if (el && stuckRef.current) el.scrollTop = el.scrollHeight;
  }, [items]);

  // 发送消息：无条件回到最新。用户正翻着历史时也必须跳回来——他自己刚发的那条
  // 和马上要来的回答就在底下，不回就是「点了发送、界面没反应」（用户 2026-10-28）。
  useEffect(() => {
    if (!pinBottomAt) return;
    const el = boxRef.current;
    if (!el) return;
    stuckRef.current = true;
    setStuck(true);
    el.scrollTop = el.scrollHeight;
  }, [pinBottomAt]);

  useEffect(() => {
    return () => {
      if (hoverTimer.current) window.clearTimeout(hoverTimer.current);
      if (highlightTimer.current) window.clearTimeout(highlightTimer.current);
    };
  }, []);

  function cancelHide() {
    if (hoverTimer.current) {
      window.clearTimeout(hoverTimer.current);
      hoverTimer.current = null;
    }
  }

  function showPreview(id: string, bar: HTMLElement) {
    cancelHide();
    const box = boxRef.current;
    if (!box) return;
    // 记下这一枚横杠在消息流里的纵向中心，预览卡按它对位。百分比居中的
    // 是整条标签栏，不是某一枚，所以这里必须现量。
    const barRect = bar.getBoundingClientRect();
    const boxRect = box.getBoundingClientRect();
    const top = barRect.top + barRect.height / 2 - boxRect.top;
    // 首屏可能还没滚动过，`onScroll` 没机会标当前那一轮；伸手过来时对一次。
    // 刚点过标签的那 600ms 里不覆盖：那一下的选中已经定了。
    if (performance.now() >= jumpSuppressUntil.current) {
      setActiveAskId(findActiveAsk());
    }
    // 靠近上下边缘时把卡片拉回来，别被主区裁掉一半。
    const half = 64;
    setPreview({
      id,
      top: Math.max(half, Math.min(top, boxRect.height - half)),
    });
  }

  // 延迟关：从横杠移到预览卡要跨过一条几像素的缝，立刻关会闪。
  function hidePreviewSoon() {
    cancelHide();
    hoverTimer.current = window.setTimeout(() => setPreview(null), 150);
  }

  /** 跳到某条用户消息，短暂高亮（和焦点跳转同一套视觉）。 */
  function jumpToAsk(id: string) {
    const el = boxRef.current;
    if (!el) return;
    const target = Array.from(el.querySelectorAll<HTMLElement>("[data-mid]")).find(
      (n) => n.dataset.mid === id,
    );
    if (!target) return;
    target.scrollIntoView({ block: "center" });
    // 点的是哪一枚就标哪一枚：滚动位置没变时不会再有 scroll 事件来纠正，
    // 靠底被夹住时也不能让中线算法把它算成别的轮次。
    jumpSuppressUntil.current = performance.now() + 600;
    setActiveAskId(id);
    setHighlightId(id);
    if (highlightTimer.current) window.clearTimeout(highlightTimer.current);
    highlightTimer.current = window.setTimeout(() => setHighlightId(null), 2000);
    setPreview(null);
  }

  // 「回到对话」：等那条消息出现在 DOM 里（换会话时 items 是异步来的），滚到中间，
  // 短暂高亮一下。没找到就什么都不做——下一次 items 变化会再试。
  useEffect(() => {
    if (!focus || appliedFocus.current === focus.at) return;
    const el = boxRef.current;
    if (!el) return;
    const target = Array.from(el.querySelectorAll<HTMLElement>("[data-mid]")).find(
      (n) => n.dataset.mid === focus.id,
    );
    if (!target) return;

    appliedFocus.current = focus.at;
    target.scrollIntoView({ block: "center" });
    setHighlightId(focus.id);
    const timer = window.setTimeout(() => setHighlightId(null), 2000);
    return () => window.clearTimeout(timer);
  }, [focus, items]);

  function jumpToBottom() {
    const el = boxRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }

  // 锚点消息没加载出来（理论上不会，消息只会追加）时，至少把压缩边界
  // 显示在顶部，别让用户以为压缩丢了。
  const loadedIds = new Set(items.map((m) => m.id));
  const orphanCompactions = compactions.filter(
    (c) => !loadedIds.has(c.anchorMessageId),
  );
  const compactionsByAnchor = new Map<string, CompactionBoundary[]>();
  for (const c of compactions) {
    const list = compactionsByAnchor.get(c.anchorMessageId);
    if (list) list.push(c);
    else compactionsByAnchor.set(c.anchorMessageId, [c]);
  }

  const previewEntry = preview
    ? outlineEntries.find((e) => e.id === preview.id) ?? null
    : null;

  return (
    <div className="relative min-h-0 flex-1">
      <div
        ref={boxRef}
        onScroll={onScroll}
        // 只做纵向滚动。`overflow-y-auto` 会让浏览器把另一轴也算成 auto，
        // 于是任何一行比主区宽的内容都会在这里冒出一条横向滚动条，正好压在
        // 输入框上方。横向溢出交给内容自己处理（长词换行、表格/代码块内部滚）。
        className="h-full overflow-x-hidden overflow-y-auto overscroll-contain"
      >
        {items.length === 0 ? (
          <EmptyState
            composer={emptyComposer}
            onOpenSettings={onOpenSettings}
            onOpenWorkspace={onOpenWorkspace}
            onOpenHelp={onOpenHelp}
          />
        ) : (
          <div className="mx-auto w-full max-w-[800px] pt-2">
            {/* 整个消息列居中、限宽（用户 2026-10-29 先收窄、2026-11-11 又按
                千问的参考图放宽：最大化时两侧留白太多）。限宽放在这一层而不是只给
                助手正文：用户气泡和助手正文必须落在同一条列里，右边才会对齐；
                只限助手的话，用户气泡还是贴在面板最右缘。
                只留顶部内边距：滚动区底边就是输入框上边框，滚到底时内容正好顶到
                那条线，不再在中间留一层空白带（用户 2026-11-11）。 */}
            {orphanCompactions.length > 0 && (
              <div className="px-5">
                {orphanCompactions.map((c) => (
                  <CompactionDivider key={c.id} boundary={c} />
                ))}
              </div>
            )}
            {items.map((m) => (
              <Fragment key={m.id}>
                <div
                  data-mid={m.id}
                  data-role={m.role}
                  className={`rounded-md transition-colors duration-500 ${
                    highlightId === m.id ? "bg-accent-soft/70" : ""
                  }`}
                >
                  {/* 一条消息的数据坏了，只坏这一条：不能让整棵消息流跟着卸载。 */}
                  <ErrorBoundary scope="message">
                    <MessageView
                      item={m}
                      outputs={outputsByMessage.get(m.id)}
                    />
                  </ErrorBoundary>
                </div>
                {compactionsByAnchor.get(m.id)?.map((c) => (
                  <CompactionDivider key={c.id} boundary={c} />
                ))}
              </Fragment>
            ))}
            {planAsk && (
              <div className="px-5 pt-2">
                <PlanAskCard ask={planAsk} onPick={onPickPlanOption} />
              </div>
            )}
          </div>
        )}
      </div>

      {!stuck && items.length > 0 && (
        <button
          onClick={jumpToBottom}
          className="absolute bottom-4 left-1/2 flex -translate-x-1/2 cursor-pointer items-center gap-1 rounded-full border border-line bg-panel px-3 py-1 text-[11px] text-muted shadow-lg hover:text-ink"
        >
          <ArrowDownIcon className="h-3 w-3" />
          回到最新
        </button>
      )}

      {/* 会话标签：一轮一枚小横杠（用户 2026-10-28 给的示例图），竖着排在主区
          右缘、整体垂直居中。当前读到的那一轮更长更深；鼠标移到某一枚上，
          它在左边浮出这一问一答的预览，点了跳到那一条。
          轮数多时标签栏自己滚——只藏滚动条槽，不藏横杠。
          间距比示例图紧得多（一行 8px、不留缝）：横杠本身只有 2px 高，
          按 20px 一格排会显得散（用户 2026-10-28 两次要求收紧）。
          未选中的横杠里，**从上往下数前一半**缩为原长的四分之三（用户
          2026-10-29 两次改口径），后一半保持原长；选中状态不受影响。
          标签栏整体往左挪了 8px，不再贴着面板右缘。 */}
      {outlineEntries.length > 0 && (
        <div
          onScroll={() => setPreview(null)}
          className="absolute right-3 top-1/2 z-20 flex max-h-[calc(100%-1.5rem)] -translate-y-1/2 flex-col items-end gap-0 overflow-y-auto py-1 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
        >
          {outlineEntries.map((e, i) => {
            // 指到哪一枚，哪一枚就是“选中”的那一枚：和正在读的那一轮同样标深。
            const marked = activeAskId === e.id || preview?.id === e.id;
            // 从上往下数前一半（奇数时向上取整）缩成一半长。
            const short = i < Math.ceil(outlineEntries.length / 2);
            return (
              <div
                key={e.id}
                className="group flex h-2 shrink-0 items-center justify-end"
                onMouseEnter={(ev) => showPreview(e.id, ev.currentTarget)}
                onMouseLeave={hidePreviewSoon}
              >
                <button
                  type="button"
                  onClick={() => jumpToAsk(e.id)}
                  aria-label={`跳到：${e.ask || "这一条消息"}`}
                  className="flex h-full w-6 cursor-pointer items-center justify-end"
                >
                  <span
                    className={`block rounded-full transition-all duration-150 ${
                      // 选中只加长、改色，不加粗（用户 2026-10-29）：所有横杠
                      // 都保持 2px 高，悬停也同理，只有长度和颜色在变。
                      marked
                        ? "h-[2px] w-5 bg-ink"
                        : `h-[2px] bg-[var(--kivai-outline-line)] group-hover:w-5 group-hover:bg-accent ${
                            short ? "w-[9px]" : "w-3"
                          }`
                    }`}
                  />
                </button>
              </div>
            );
          })}
        </div>
      )}

      {/* 预览卡单独浮在消息流上（不塞进可滚动的标签栏里），按被指到的那枚
          横杠的高度对位；卡片本身也算悬停区，移进去不会闪掉。 */}
      {preview && previewEntry && (
        <div
          // 浮在消息流上的速览卡，按「浮起来的」那一档铺底：开了背景图时
          // `--c-panel` 会被调成半透明，不兜住的话底下的字会透上来。
          data-surface="raised"
          style={{ top: preview.top }}
          onMouseEnter={cancelHide}
          onMouseLeave={hidePreviewSoon}
          className="absolute right-9 z-20 w-72 -translate-y-1/2 rounded-xl border border-line bg-panel p-3 shadow-xl"
        >
          <div className="line-clamp-2 text-[12px] font-medium leading-snug text-ink">
            {previewEntry.ask || "（没有文字）"}
          </div>
          <div className="mt-1 line-clamp-3 text-[11px] leading-relaxed text-muted">
            {previewEntry.answer || "（还没有回答）"}
          </div>
        </div>
      )}
    </div>
  );
}

/**
 * 没有消息时的首屏。
 *
 * 输入框直接落在标题下面——新会话的第一件事是打字，不是找按钮；有消息之后
 * App 会把它换回底部。下面三张卡片是最常要做的三件事：配模型、设工作目录、
 * 看快捷键与命令（用户 2026-11-04）。
 */
function EmptyState({
  composer,
  onOpenSettings,
  onOpenWorkspace,
  onOpenHelp,
}: {
  composer: React.ReactNode;
  onOpenSettings: () => void;
  onOpenWorkspace: () => void;
  onOpenHelp: () => void;
}) {
  return (
    // 上下留白不对称（下多上少），整块内容比正中间略高一点：视觉重心落在
    // 输入框上，而不是沉到屏幕下半截。
    <div className="flex h-full flex-col justify-center overflow-x-hidden overflow-y-auto pb-32 pt-8">
      {/* 图标和标题同一行：图标在左，「开元」当招牌，竖线后面是副题。
          副题只比正文大一档，不和「开元」抢字号。标题这层自己带左右留白，
          不和输入框共用，窗口再窄也不会把它挤到边上。 */}
      <div className="mb-6 flex items-center justify-center gap-3 px-8">
        {/* 和侧栏、关于框用同一份透明底图标；没有底色就不需要圆角和投影。 */}
        <img
          src="/logo-transparent.png"
          alt=""
          draggable={false}
          className="h-11 w-11 shrink-0"
        />
        <div className="flex flex-wrap items-baseline justify-center gap-x-2 gap-y-1">
          <span className="text-[26px] font-bold tracking-[0.08em] text-ink">
            开元
          </span>
          <span className="text-[19px] font-light text-muted/50">|</span>
          <span className="text-[17px] font-semibold tracking-[0.08em] text-ink">
            所想即所得
          </span>
        </div>
      </div>

      {/* 输入框铺满主区，和会话底部那份完全同宽：Composer 自己带 px-4 和
          max-w-[780px]，这一层不能再套左右内边距，否则会比别处窄一圈。 */}
      <div className="w-full">{composer}</div>

      {/* 卡片和输入框同宽：Composer 是 `px-4 + max-w-[780px]`，这一层用
          `max-w-[812px] + px-4` 复刻同样的内容宽度，左右边缘正好落在输入框边框上。
          三张卡片放不下就换行（右边面板展开时主区会变窄）。 */}
      <div className="mx-auto mt-4 w-full max-w-[812px] px-4">
        <div className="flex flex-wrap gap-2.5">
          <div className="min-w-[200px] flex-1">
            <EmptyAction
              icon={<GearIcon className="h-4 w-4" />}
              title="配置模型"
              hint="第三方或自定义"
              onClick={onOpenSettings}
            />
          </div>
          <div className="min-w-[200px] flex-1">
            <EmptyAction
              icon={<FolderPlusIcon className="h-4 w-4" />}
              title="添加工作目录"
              hint="让 AI 读写本机文件"
              onClick={onOpenWorkspace}
            />
          </div>
          <div className="min-w-[200px] flex-1">
            <EmptyAction
              icon={<HelpIcon className="h-4 w-4" />}
              title="快捷键与命令"
              hint="斜杠命令都在这里"
              onClick={onOpenHelp}
            />
          </div>
        </div>
      </div>
    </div>
  );
}

function EmptyAction({
  icon,
  title,
  hint,
  onClick,
}: {
  icon: React.ReactNode;
  title: string;
  hint: string;
  onClick: () => void;
}) {
  // 横排：图标装在淡色小方块里当锚点，标题和说明叠在右侧。首屏的主人是
  // 输入框，卡片只是几条路，不该占掉和输入框一样的高度。
  return (
    <button
      onClick={onClick}
      className="group flex w-full cursor-pointer items-center gap-3 rounded-xl border border-line bg-panel/60 px-3.5 py-2.5 text-left transition-colors hover:border-accent/60 hover:bg-accent-soft/30"
    >
      <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-accent-soft/50 text-accent">
        {icon}
      </span>
      <span className="min-w-0">
        <span className="block truncate text-[13px] leading-snug text-ink">{title}</span>
        <span className="block truncate text-[11px] leading-snug text-muted">{hint}</span>
      </span>
    </button>
  );
}

/**
 * 压缩水位线上的分隔线。点一下展开摘要。
 *
 * 没有任何「压缩」按钮——入口是 `/compress` 命令。这里只负责让人看得见
 * 「上面的消息已经换成摘要了」，以及怎么恢复（`/uncompress`）。
 */
/**
 * 计划停下来等回答时，挂在对话末尾的卡片。
 *
 * 这是**对话区**，不是计划弹层：问题、可选项和「问之前已查」都只在这里出现。
 * 数据直接来自计划里的 `blocked` 字段，不解析模型正文，所以刷新后还在，弱模型
 * 忘了在回复里写问题也有兜底。
 *
 * 选项是**单选**：点一下（数字或整行）就直接确认，不等输入框、不自动填字。
 * 确认后卡片立刻收起；App 不写用户消息，只把选择交给后端写进计划，模型接着跑。
 * 没选之前，↑/↓ 移动高亮、Enter 确认——只在卡片自己或空输入框里接管键盘，
 * 用户一开始打字就交还输入框。不加重选按钮：选错了按 Esc 停下再打字说明。
 */
function PlanAskCard({
  ask,
  onPick,
}: {
  ask: PlanAsk;
  /** 返回 false = 后端没接住（计划已经变了），卡片会放回来。 */
  onPick?: (index: number) => boolean | void | Promise<boolean>;
}) {
  const [highlight, setHighlight] = useState(0);
  const [picked, setPicked] = useState<number | null>(null);
  const [failed, setFailed] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);
  const optionRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const busyRef = useRef(false);

  // 换了一个问题（新的一步）就从头开始：高亮第一项，清掉上一次的收起/失败。
  useEffect(() => {
    setHighlight(0);
    setPicked(null);
    setFailed(false);
    busyRef.current = false;
  }, [ask.stepId]);

  async function choose(index: number) {
    if (!onPick || busyRef.current) return;
    if (index < 0 || index >= ask.options.length) return;
    busyRef.current = true;
    // 先收起再等网络往返：点了就是确认，不该还挂在屏幕上等。
    setPicked(index);
    setFailed(false);
    try {
      const ok = await onPick(index);
      if (ok === false) {
        setPicked(null);
        setFailed(true);
        busyRef.current = false;
      }
    } catch {
      // 没有走到 send 的内部错误处理（例如调用本身出了问题）：把卡片放回来。
      setPicked(null);
      setFailed(true);
      busyRef.current = false;
    }
  }

  /** 把高亮和焦点一起挪到第 index 项（越界会绕回）。 */
  function moveTo(index: number) {
    const n = ask.options.length;
    if (n === 0) return;
    const next = ((index % n) + n) % n;
    setHighlight(next);
    const el = optionRefs.current[next];
    el?.focus();
    el?.scrollIntoView({ block: "nearest" });
  }

  // 键盘只在焦点进卡片之后才接管：点一下卡片（或按 Tab 进来）聚焦到某一项，
  // 之后 ↑/↓ 换项、Enter 确认；点别处失焦，方向键就回到对话区去滚动。
  // 卡片出现时不自动抢焦点，所以正在输入框里打字、或者在别的页面都不会被打断。
  function onCardKeyDown(e: ReactKeyboardEvent<HTMLDivElement>) {
    if (e.nativeEvent.isComposing) return;
    if (ask.options.length === 0) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      // 从当前真正聚焦的那一项算起；焦点不在选项上时按高亮项算。
      const focused = optionRefs.current.findIndex(
        (el) => el === document.activeElement,
      );
      const base = focused >= 0 ? focused : highlight;
      moveTo(e.key === "ArrowDown" ? base + 1 : base - 1);
    }
    // Enter / 空格不在这里处理：焦点在按钮上时浏览器原生就会发 click，
    // 再调一次 choose 会重复确认。
  }

  // 已确认：整张卡收起。后端成功时父组件随后会把 planAsk 换成 null；
  // 失败时父组件保持原样，这里已经把 picked 清掉，卡片会重新出现。
  if (picked !== null) return null;

  const hl = ask.options.length
    ? Math.min(highlight, ask.options.length - 1)
    : 0;

  return (
    <div
      ref={cardRef}
      onKeyDown={onCardKeyDown}
      onClick={(e) => {
        // 点行本身时按钮会自然拿到焦点；点到问题文字或留白时，把焦点放到
        // 当前高亮的选项上，点一下就进入键盘模式。
        const t = e.target as HTMLElement;
        if (t.closest("button")) return;
        optionRefs.current[hl]?.focus();
      }}
      className="rounded-lg border border-accent/30 bg-accent-soft/40 px-3 py-2.5"
    >
      <div className="flex items-center gap-1.5 text-[11px] font-medium text-accent">
        <span
          aria-hidden
          className="flex size-4 shrink-0 items-center justify-center rounded-full bg-accent text-[10px] font-semibold text-canvas"
        >
          ?
        </span>
        需要你回答
      </div>
      <div className="mt-1.5 text-[13px] leading-relaxed text-ink">{ask.question}</div>
      {ask.options.length > 0 && (
        <div className="mt-2 flex flex-col gap-1">
          {ask.options.map((option, i) => (
            <button
              key={i}
              ref={(el) => {
                optionRefs.current[i] = el;
              }}
              type="button"
              // 只有高亮那一项在 Tab 序列里；↑/↓ 移动高亮时一起挪焦点。
              tabIndex={hl === i ? 0 : -1}
              onClick={() => void choose(i)}
              onFocus={() => setHighlight(i)}
              onMouseEnter={() => {
                // 焦点已经在卡片里时由焦点决定高亮，鼠标划过不改它，
                // 免得高亮和 ↑/↓ 的起点对不上。
                if (!cardRef.current?.contains(document.activeElement)) {
                  setHighlight(i);
                }
              }}
              className={`flex w-full cursor-pointer items-start gap-2 rounded-md border px-2.5 py-1.5 text-left text-[12px] leading-snug transition-colors outline-none ${
                hl === i
                  ? "border-accent bg-panel text-accent"
                  : "border-line bg-panel text-ink hover:border-accent hover:text-accent"
              }`}
            >
              <span
                aria-hidden
                className={`mt-px flex size-4 shrink-0 items-center justify-center rounded-full text-[10px] font-semibold tabular-nums ${
                  hl === i
                    ? "bg-accent text-canvas"
                    : "bg-line/70 text-muted"
                }`}
              >
                {i + 1}
              </span>
              <span className="min-w-0 flex-1">{option}</span>
            </button>
          ))}
        </div>
      )}
      {ask.checked.length > 0 && (
        <div className="mt-2 border-t border-line/60 pt-1.5 text-[11px] leading-snug text-muted">
          问之前已查：{ask.checked.join("；")}
        </div>
      )}
      {failed && (
        <div className="mt-1 text-[11px] leading-snug text-danger">
          计划刚更新过，这个选项没接住。直接在下方输入框回答即可。
        </div>
      )}
      <div className="mt-1 text-[10px] leading-snug text-muted">
        点选项直接确认；点一下卡片后也可按 ↑/↓ 选择、Enter 确认，或在下方输入框里回答。
      </div>
    </div>
  );
}
