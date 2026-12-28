import type { ContextBreakdown, GenStats, Message, PlanView } from "../types";
import { ContextUsage } from "./ContextUsage";
import { PlanStrip } from "./PlanStrip";
import { SessionStats } from "./SessionStats";
import { TaskBoardIcon } from "./icons";

/**
 * 标题栏下面那条细状态栏。
 *
 * 左上角原来是「接入点 / 模型 · 本地/云端 · 工作目录」一簇（2026-11-18 搬走）：
 * - 接入点和模型改由输入框里的模型选择器显示（`接入点名·模型名`）；
 * - 工作目录的「可用 / 目录不可用」徽标不再显示；
 * - 这个位置换成常驻的会话计划条，深度AI 关着时整块隐藏，改摆一条
 *   「当前未激活深度AI · 基础功能可用」的激活引导（点击直达深度设置页）。
 *
 * 右上角这一簇（2026-11-05 定的）没变：
 * - 「会话统计」把原来的输出速率和这一轮秒数收进一个浮窗，触发按钮只留
 *   「几轮 · 当前速度」；
 * - 旁边的上下文用量圆环从输入框右下角搬过来，百分比写在图标右边，
 *   和这一行原来的统计同一个字号、同一套等宽数字。
 */
export function StatusBar({
  plan,
  planStale,
  onEndPlan,
  showPlan,
  deepEnabled,
  onOpenDeepSettings,
  boardOpen,
  onOpenBoard,
  model,
  lastStats,
  messages,
  busy,
  queuedAhead,
  runningCount,
  contextWindow,
  contextUsed,
  contextEstimated,
  contextMessages,
  contextSummary,
  contextBreakdown,
  contextMeasuredAt,
  showContextUsage,
  autoApprove,
  onRevokeAutoApprove,
  policyActive,
  policyPaused,
  onPausePolicy,
}: {
  /** 当前会话的计划；没有计划时是 null，计划条仍常驻。 */
  plan: PlanView | null;
  /** 上一项任务已完成、用户又发了新消息：计划条降灰，等模型写新计划。 */
  planStale: boolean;
  /** 结束当前会话还没落定的计划（计划条浮层里的「结束计划」）。 */
  onEndPlan: () => Promise<void>;
  /** 深度AI 开着才摆计划条（计划是深度AI 的功能）。 */
  showPlan: boolean;
  /** 深度设置状态；null = 还没读到（这时不摆激活引导，免得闪一下）。 */
  deepEnabled: boolean | null;
  /** 打开设置并定位到「深度设置」。 */
  onOpenDeepSettings: () => void;
  /** 右侧任务看板开着没有。 */
  boardOpen: boolean;
  onOpenBoard: () => void;
  model: string | null;
  lastStats: GenStats | null;
  /** 当前会话的消息，会话统计从这里现算。 */
  messages: Message[];
  busy: boolean;
  /** 当前会话在排队：前面还有几轮（0 = 没排队）。 */
  queuedAhead: number;
  /** 正在生成的会话数（并行时才可能 >1）。 */
  runningCount: number;
  /** 接入点的上下文窗口；0 已由 App 换成后端兜底值。 */
  contextWindow: number;
  /** 当前上下文用量；还没有消息时是 null。 */
  contextUsed: number | null;
  /** `contextUsed` 是纯估算时为 true。 */
  contextEstimated: boolean;
  /** 可回放消息的估算 token。 */
  contextMessages: number;
  /** 压缩摘要的估算 token。 */
  contextSummary: number;
  /** 最近一次请求的构成；老消息没有时为 null（退回残差画法）。 */
  contextBreakdown: ContextBreakdown | null;
  /** 实测用量是哪一刻量的（那条助手消息的 `createdAt`）；纯估算时为 null。 */
  contextMeasuredAt: number | null;
  /** 一条消息都没有时不摆空圆环。 */
  showContextUsage: boolean;
  /** 这一轮用户点过「本轮全部允许」。徽标必须一直可见，而且能当场收回。 */
  autoApprove: boolean;
  /** 收回「本轮全部允许」。只影响还没发生的调用。 */
  onRevokeAutoApprove: () => void;
  /** 确认策略当下生效了几档（策略插件按用户授权放行，不是「本轮」）。 */
  policyActive: number;
  /** 全局暂停时全部不放行；暂停是持久的，重启也还是暂停。 */
  policyPaused: boolean;
  /** 暂停/恢复自动放行。 */
  onPausePolicy: (paused: boolean) => void;
}) {
  // 「本轮全部允许」的徽标：**必须一直可见**，而且要能当场收回。
  //
  // 它比深度AI 那个徽标更该显眼：用户可能是在某一屏之后点的，之后所有工具调用
  // 都不再问他。只靠确认框消失是不够的——「没有框」和「框被关掉了」在他眼里一样。
  // 收回只影响还没发生的调用，这句话写在 title 里，别让他以为能撤销已经写下的东西。
  const autoBadge = autoApprove ? (
    <span
      className="flex shrink-0 items-center gap-1 rounded border border-danger/50 px-1.5 text-[11px] text-danger"
      data-tip="这一轮剩下的工具调用都不再问你，包括终端和界面操作。已经跑完的收不回来；点「收回」之后，下一次工具调用重新弹确认框。下一句消息开始时也会自动清零。"
    >
      本轮全部允许
      <button
        onClick={onRevokeAutoApprove}
        className="cursor-pointer underline hover:no-underline"
        data-tip="收回「本轮全部允许」：还没发生的工具调用重新问你。"
      >
        收回
      </button>
    </span>
  ) : null;

  // 确认策略的徽标：它和上面那个「本轮全部允许」是两回事——那个只管这一轮、
  // 由用户在确认框上点的；这个是**跨轮**的授权，由策略插件清单请求、用户在
  // 授权框里勾的。它必须一直可见，理由和上面那条一样：用户可能很久以前勾过，
  // 之后所有写文件/跑命令都不再问他。暂停是全局的、持久的，所以暂停态也画出来。
  const policyBadge = policyPaused ? (
    <span
      className="flex shrink-0 items-center gap-1 rounded border border-line px-1.5 text-[11px] text-muted"
      data-tip="确认策略插件已被全局暂停：它授权的那些档现在照常每次询问。暂停状态会保留到下次启动。"
    >
      自动放行已暂停
      <button
        onClick={() => onPausePolicy(false)}
        className="cursor-pointer underline hover:no-underline"
        data-tip="恢复自动放行：重新按策略插件的授权放行那些档。"
      >
        恢复
      </button>
    </span>
  ) : policyActive > 0 ? (
    <span
      className="flex shrink-0 items-center gap-1 rounded border border-accent/40 px-1.5 text-[11px] text-accent"
      data-tip="确认策略插件正在放行这些档的确认框。它只决定问不问，放不掉任何一条能力边界（路径、程序黑名单、上限、能力授权、门禁）。每一次放行都记在审计里。"
    >
      自动放行 {policyActive} 项
      <button
        onClick={() => onPausePolicy(true)}
        className="cursor-pointer underline hover:no-underline"
        data-tip="全局暂停：所有档重新每次询问。暂停是持久的，重启也还是暂停。"
      >
        暂停
      </button>
    </span>
  ) : null;

  return (
    <div
      // 底部那条 1px 细线把「计划 / 会话统计 / 上下文用量」这一栏和下面的对话
      // 内容分开；本身不铺底色（透明，和对话区同底），高度 24px 单独收紧
      // （2026-12-18）。分隔线走 `.kivai-rule` 的深档（70%），和消息里过程头下的
      // 50% 是同一种线、只差不透明度（2026-12-20 调换，见 index.css）。
      className="kivai-subbar kivai-rule kivai-rule-strong gap-3 px-5"
      // 这一栏在 `data-surface="canvas"` 的主区**里面**，不能再铺一层 `panel`
      // 的 surface-alpha：两层叠起来接近不透明，背景图在这一条上就被盖没了。
      // 用 `none` 让它透明，直接透出主区那层 canvas 底色和下面的背景图
      // （和标题栏、对话区看到的图一样）；分隔靠底部那条细线。
      data-surface="none"
    >
      {showPlan && (
        <PlanStrip plan={plan} stale={planStale} onEndPlan={onEndPlan} />
      )}
      {/* 计划条旁边是任务看板入口：所有项目/基础会话的计划总览。
          计划条本身和它的浮层不动，看板是跨会话的另一层。 */}
      {showPlan && (
        <button
          onClick={onOpenBoard}
          className={`flex shrink-0 cursor-pointer items-center justify-center rounded px-1.5 py-0.5 transition-colors hover:bg-hover hover:text-ink ${
            boardOpen ? "text-accent" : "text-muted"
          }`}
          data-tip="任务看板"
          aria-label="任务看板"
          aria-expanded={boardOpen}
        >
          <TaskBoardIcon className="h-4 w-4" />
        </button>
      )}

      {/* 深度设置未激活：计划条和看板入口都不在，左边摆一条激活引导补位。
          它在计划条的位置上，两者互斥（激活后才出现计划条）。读状态之前
          （null）不摆，免得「未激活」闪一下又变成已激活。 */}
      {deepEnabled === false && (
        <button
          type="button"
          onClick={onOpenDeepSettings}
          className="-ml-1 shrink-0 cursor-pointer rounded px-1 py-0.5 text-[11px] text-muted transition-colors hover:bg-hover hover:text-ink"
          data-tip="解锁更多功能，点击跳转至深度设置页，激活深度AI；或者手动进入：设置 → 深度设置 → 点钥匙激活。"
        >
          当前未激活深度AI · 基础功能可用
        </button>
      )}

      {/* 计划条占了左边，没选模型的提示就收短；没有计划条时它自己占满。 */}
      {!model && (
        <span
          className={
            showPlan
              ? "shrink-0 truncate text-muted"
              : "min-w-0 flex-1 truncate text-muted"
          }
        >
          {showPlan
            ? "还没选模型"
            : "还没有选模型 —— 在输入框右下角的模型选择框里选一个（没有服务商就先在设置里新增）。"}
        </span>
      )}

      {autoBadge}
      {policyBadge}

      {/* 数字靠右、用等宽+等宽数字：生成时每帧都在变，用比例字体会左右抖。
          上下文百分比也从这里继承同一套字体。 */}
      <span className="ml-auto flex shrink-0 items-center gap-3 font-mono tabular-nums">
        {queuedAhead > 0 ? (
          <span className="text-muted">排队中：前面还有 {queuedAhead} 个轮次</span>
        ) : (
          busy && (
            <span className="animate-pulse text-accent">
              {runningCount > 1 ? `${runningCount} 个会话在生成…` : "生成中…"}
            </span>
          )
        )}
        {/* 新会话一条消息都没有，还没有可统计的东西：不摆这颗图标
            （和上下文圆环同一条规矩，2026-11-05）。 */}
        {messages.length > 0 && (
          <SessionStats messages={messages} lastStats={lastStats} />
        )}
        {showContextUsage && (
          <ContextUsage
            contextWindow={contextWindow}
            usedTokens={contextUsed}
            estimated={contextEstimated}
            messagesTokens={contextMessages}
            summaryTokens={contextSummary}
            breakdown={contextBreakdown}
            measuredAt={contextMeasuredAt}
            showPercent
            placement="bottom"
          />
        )}
      </span>
    </div>
  );
}
