import { useEffect, useRef, useState } from "react";
import type { ContextBreakdown } from "../types";
import { PopMenu } from "./PopMenu";

/**
 * 「上下文用量」圆环。2026-11-05 起从输入框右下角挪到 AI 交互区右上角的
 * 状态栏，和会话统计并排；旁边的百分比就是这里算出的占窗口比例。
 *
 * 数值来源分两截：
 * - **总量**优先用会话里**最近一条带可用统计的助手消息**实测的
 *   `GenStats.contextTokens`——那才是最近一次请求真正发出去的上下文；基线直接取自
 *   `messages`，不依赖发送时会清空的 `lastStats`，否则生成中会掉进漏算固定开销的
 *   纯正文估算、显示成百分之零点几。不能用 `promptTokens` 直接当占用量：它是那一轮
 *   所有请求的输入总和，会随工具轮次累加。唯一的例外是老消息没存 `contextTokens`、
 *   而且那一轮没调过工具——只有一次请求，`promptTokens` 就是完整输入（含系统提示和
 *   工具声明）。没有实测基线又在生成中时显示「—」等本轮实测；压缩完成后如果摘要比
 *   基线那条助手消息新，旧实测基线作废，改按压缩后的摘要和水位线之后的消息估算并
 *   标「约」，等下一轮实测替换；非生成状态两者都没有时同样按当前对话字数估算并标
 *   「约」；
 * - **分类**只能按字数估。2026-11-22 起后端把最近一次请求的构成一起记下来
 *   （`contextBreakdown`）：系统提示词、工具及子Agent（含子 Agent 名单）、
 *   工具参数、工具结果、压缩摘要。几项是分开量的，不再拿「实测总量减对话」
 *   当残差——回放块不是系统提示词，以前都被算进了那一桶。12-14 起工具参数
 *   和工具结果再拆开（老消息没有拆分数据，仍按一块显示）。
 * - 分类估算合计和服务商实测**不会正好相等**。多出来的部分按比例缩回实测
 *   空间，少掉的部分单列「估算误差」，不摊回任何一类。
 *
 * 交互和会话统计一致（2026-11-05 用户定的）：图标和百分比是一整颗按钮，
 * 悬停时整块压深底色并给一句当前用量提示，点击才展开明细浮窗；不再有单独的
 * 圆形悬停背景。
 */
export function ContextUsage({
  contextWindow,
  usedTokens,
  estimated,
  messagesTokens,
  summaryTokens,
  breakdown = null,
  measuredAt = null,
  showPercent = false,
  placement = "top",
}: {
  /** 接入点的上下文窗口；0 / 缺失时由调用方按后端兜底值传进来。 */
  contextWindow: number;
  /** 当前上下文用量；还没发过消息时是 null。 */
  usedTokens: number | null;
  /** `usedTokens` 是纯估算（没有实测值）时为 true。 */
  estimated: boolean;
  /** 当前会话里可回放消息的估算值（压缩水位线之前的不算，生成中的也算）。 */
  messagesTokens: number;
  /** 会话压缩摘要的估算值；没有摘要就是 0。 */
  summaryTokens: number;
  /**
   * 最近一次请求的构成（后端按真实发出去的那一份量）。
   *
   * 老消息没有这个字段；为 null 时退回旧的「系统提示词与工具」残差画法。
   */
  breakdown?: ContextBreakdown | null;
  /**
   * 实测用量是什么时候量的（那条助手消息的 `createdAt`）。
   *
   * 老会话的实测可能是几天前的，这中间新增消息、工具回放都可能已经加上去了；
   * 浮窗里把时间标出来，过时就提醒一句。纯估算时为 null。
   */
  measuredAt?: number | null;
  /** 在图标旁边画百分比。状态栏用，输入框里原来的圆环不画。 */
  showPercent?: boolean;
  /**
   * 浮窗往哪边弹。默认 `top`；状态栏在界面顶部，要传 `bottom`，
   * 否则浮窗会顶出窗口。
   */
  placement?: "top" | "bottom";
}) {
  const [open, setOpen] = useState(false);
  const [hovered, setHovered] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const below = placement === "bottom";

  useEffect(() => {
    if (!open) return;
    function onDown(e: MouseEvent) {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const windowSize = Math.max(1, contextWindow);
  const hasValue = usedTokens != null;
  const used = Math.min(Math.max(0, usedTokens ?? 0), windowSize);
  const pct = hasValue ? (used / windowSize) * 100 : 0;
  const warn = pct >= 90;

  // 分类都按「占窗口的百分比」画。总量还没出时整条都是剩余空间。
  // 只有实测总量才能把后端记下的构成对上号；纯估算时不假装知道。
  const bd = hasValue && !estimated ? breakdown : null;
  const conversation = hasValue ? Math.min(messagesTokens, used) : 0;
  const summary = hasValue
    ? Math.min(
        bd ? bd.summaryTokens : summaryTokens,
        Math.max(0, used - conversation),
      )
    : 0;

  // 对话和摘要之外，实测里还剩多少空间给这几类。
  const rest = hasValue ? Math.max(0, used - conversation - summary) : 0;

  let system = 0;
  let tools = 0;
  let replay = 0;
  /** `replay` 里属于工具参数的部分；没有拆分数据时保持 0。 */
  let replayArgs = 0;
  /** 估算合计**少于**实测的差额；多于实测时按比例缩，不留这一项。 */
  let drift = 0;
  /** 估算多过实测时的缩放系数；只对上面三类等比缩，没有缩放就是 1。 */
  let scale = 1;
  /** 没有构成数据的老消息：这几类分不开，退回一桶。 */
  let legacySystem = false;
  if (hasValue) {
    if (bd) {
      const raw = [bd.systemTokens, bd.toolsTokens, bd.replayTokens];
      const rawSum = raw[0] + raw[1] + raw[2];
      if (rawSum > rest) {
        // 估算把实测空间撑爆了：按比例缩回实测里，保证条不溢出。
        scale = rest / rawSum;
        system = raw[0] * scale;
        tools = raw[1] * scale;
        replay = raw[2] * scale;
      } else {
        system = raw[0];
        tools = raw[1];
        replay = raw[2];
        drift = rest - rawSum;
      }
      // 工具参数是工具那一块里拆出来的，按同一个缩放系数还原到实测空间。
      if (bd.replayArgsTokens != null) {
        replayArgs = Math.min(bd.replayArgsTokens * scale, replay);
      }
    } else if (!estimated) {
      // 老消息：有实测、但没有构成数据，只能退回残差。
      system = rest;
      legacySystem = true;
    }
    // 纯估算时不拆固定开销：总量本身是按字数拍的，再倒推一类只会更假。
  }
  // 新消息才有参数/结果的拆分（`replayArgsTokens`）；老消息 `replayArgs` 保持
  // 0，整块都算「工具结果」，和以前一样。
  const replayResults = replay - replayArgs;
  // 小于窗口 1% 的差额不值得单列一行（多半是分词器口径差）。
  const showDrift = drift >= Math.max(256, windowSize * 0.01);
  const remaining = Math.max(0, windowSize - used);

  const share = (n: number) => `${(n / windowSize) * 100}%`;
  const percentOf = (n: number) => `${((n / windowSize) * 100).toFixed(1)}%`;
  const percentText = hasValue
    ? `${estimated ? "约 " : ""}${percentOf(used)}`
    : "";
  // 实测来自哪一轮、什么时候：状态栏显示的是「上一轮请求」的量，从那以后
  // 新增的消息和工具回放都不在里面，所以把测量时间标出来。
  const measuredDate =
    hasValue && !estimated && measuredAt != null ? fmtMeasuredAt(measuredAt) : null;
  /**
   * 悬停提示由本组件自己渲染（不走全局 `data-tip`）。
   *
   * 全局提示在显示的那一刻就把文字抄走了；生成过程中用量一直在涨，挂在
   * `data-tip` 上的那行不会跟着变。这里直接用当前 props 渲染，每一帧都是
   * 最新的数——用户停着不动也能看到它往上走。
   */
  const tipText = hasValue
    ? `${percentText} · ${fmtTokens(used)} / ${fmtTokens(windowSize)} 上下文已使用${
        estimated ? "（估算）" : ""
      }${measuredDate ? ` · 实测于 ${measuredDate}` : ""}`
    : `上下文窗口 ${fmtTokens(windowSize)} · 还没有用量`;

  return (
    <div
      ref={rootRef}
      className="relative flex items-center"
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => setHovered(false)}
    >
      <button
        type="button"
        onClick={() => {
          setHovered(false);
          setOpen((v) => !v);
        }}
        aria-label={`上下文用量 ${tipText}`}
        aria-expanded={open}
        className={`flex cursor-pointer items-center gap-1.5 rounded px-1.5 py-0.5 transition-colors hover:bg-hover hover:text-ink ${
          warn ? "text-danger" : open ? "text-accent" : "text-muted"
        }`}
      >
        <span className="flex size-5 shrink-0 items-center justify-center">
          <Ring percent={pct} />
        </span>
        {showPercent && (
          <span className="shrink-0 tabular-nums">
            {hasValue ? percentText : "—"}
          </span>
        )}
      </button>

      {/* 悬停提示：一行跟上最新用量，不挡鼠标，也不和点击浮窗同时出现。
          状态栏在窗口顶部，所以贴在按钮下方弹。 */}
      {hovered && !open && (
        <div className="pointer-events-none absolute right-0 top-full z-30 mt-1.5 whitespace-nowrap rounded-md border border-line/60 bg-ink px-2 py-1 text-[11px] leading-snug text-canvas shadow-lg">
          {tipText}
        </div>
      )}

      {open && (
        <PopMenu
          label="上下文用量"
          className={`selectable absolute right-0 z-30 w-72 font-sans ${
            below ? "top-full mt-2" : "bottom-full mb-2"
          }`}
        >
          <div className="flex items-center gap-1.5 px-3 pb-2 pt-2.5">
            <Ring percent={pct} className="size-3.5 shrink-0 text-ink" />
            <span className="text-[12px] font-medium text-ink">上下文用量</span>
          </div>

          <div className="border-t border-line/60 px-3 pb-1 pt-2.5">
            {hasValue ? (
              <>
                <div className="flex items-baseline gap-1.5">
                  <span className="text-[22px] font-semibold leading-none text-ink">
                    {percentText}
                  </span>
                  <span className="text-[11px] text-muted">已使用</span>
                </div>
                <div className="mt-1 text-[11px] text-muted">
                  {fmtTokens(used)} / {fmtTokens(windowSize)}
                </div>
                {measuredDate && (
                  <div className="mt-1 text-[10px] leading-relaxed text-muted">
                    上一轮实测 · {measuredDate}
                  </div>
                )}
              </>
            ) : (
              <>
                <div className="text-[13px] text-ink">
                  窗口 {fmtTokens(windowSize)}
                </div>
                <div className="mt-1 text-[11px] text-muted">
                  发出消息后显示实测用量
                </div>
              </>
            )}
          </div>

          <div className="px-3 pb-2.5">
            <div className="flex h-1.5 w-full overflow-hidden rounded-full bg-line/60">
              {hasValue && conversation > 0 && (
                <span className="bg-accent" style={{ width: share(conversation) }} />
              )}
              {hasValue && summary > 0 && (
                <span className="bg-accent/70" style={{ width: share(summary) }} />
              )}
              {hasValue && system > 0 && (
                <span className="bg-accent/50" style={{ width: share(system) }} />
              )}
              {hasValue && tools > 0 && (
                <span className="bg-accent/35" style={{ width: share(tools) }} />
              )}
              {hasValue && replayArgs > 0 && (
                <span className="bg-accent/25" style={{ width: share(replayArgs) }} />
              )}
              {hasValue && replayResults > 0 && (
                <span
                  className="bg-accent/20"
                  style={{ width: share(replayResults) }}
                />
              )}
              {hasValue && showDrift && (
                <span className="bg-accent/15" style={{ width: share(drift) }} />
              )}
              {!hasValue && <span className="bg-line" style={{ width: "100%" }} />}
            </div>

            <div className="mt-2 space-y-1 text-[11px]">
              {hasValue ? (
                <>
                  <LegendRow
                    color="bg-accent"
                    label={estimated ? "对话消息（估算）" : "对话消息"}
                    tokens={conversation}
                    percent={percentOf(conversation)}
                  />
                  {summary > 0 && (
                    <LegendRow
                      color="bg-accent/70"
                      label={estimated ? "压缩摘要（估算）" : "压缩摘要"}
                      tokens={summary}
                      percent={percentOf(summary)}
                    />
                  )}
                  {system > 0 && (
                    <LegendRow
                      color="bg-accent/50"
                      label={
                        legacySystem ? "系统提示词与工具" : "系统提示词"
                      }
                      tokens={system}
                      percent={percentOf(system)}
                    />
                  )}
                  {tools > 0 && (
                    <LegendRow
                      color="bg-accent/35"
                      label="工具及子Agent"
                      tokens={tools}
                      percent={percentOf(tools)}
                    />
                  )}
                  {replayArgs > 0 && (
                    <LegendRow
                      color="bg-accent/25"
                      label="工具参数"
                      tokens={replayArgs}
                      percent={percentOf(replayArgs)}
                    />
                  )}
                  {replayResults > 0 && (
                    <LegendRow
                      color="bg-accent/20"
                      label="工具结果"
                      tokens={replayResults}
                      percent={percentOf(replayResults)}
                    />
                  )}
                  {showDrift && (
                    <LegendRow
                      color="bg-accent/15"
                      label="估算误差"
                      tokens={drift}
                      percent={percentOf(drift)}
                    />
                  )}
                  <LegendRow
                    color="bg-line"
                    label="剩余空间"
                    tokens={remaining}
                    percent={percentOf(remaining)}
                  />
                </>
              ) : (
                <div className="text-muted">还没有用量：发出第一条消息后开始计算。</div>
              )}
            </div>
          </div>

          <div className="border-t border-line/60 px-3 py-2 text-[10px] leading-relaxed text-muted">
            {hasValue && !estimated
              ? "系统提示词、工具及子Agent、工具参数、工具结果分别量的是最近一次请求里的那几段（按字数估），总量以服务商实测为准。估算合计与实测的差额单列为估算误差，不摊回任何一类。"
              : hasValue
                ? "还没有实测值：当前按对话字数实时估算，完成一轮后换成服务商返回的实测值。"
                : "上下文窗口来自服务商的模型目录；发出第一条消息后开始计算用量。"}
          </div>
        </PopMenu>
      )}
    </div>
  );
}

function LegendRow({
  color,
  label,
  tokens,
  percent,
}: {
  color: string;
  label: string;
  tokens: number;
  percent: string;
}) {
  return (
    <div className="flex items-center gap-2">
      <span className={`size-2 shrink-0 rounded-full ${color}`} aria-hidden />
      <span className="min-w-0 flex-1 truncate text-muted">{label}</span>
      <span className="shrink-0 tabular-nums text-ink">
        {fmtTokens(tokens)} · {percent}
      </span>
    </div>
  );
}

/**
 * 圆环：一圈淡底 + 一段强调色弧。百分比超过 100 时按满圈画（数字仍显示真实值）。
 *
 * 状态栏触发按钮的图标和浮窗标题里的图标都是它：同一颗圆环、同一个百分比，
 * 标题处只是画小一号。
 */
function Ring({
  percent,
  className = "size-4",
}: {
  percent: number;
  className?: string;
}) {
  const r = 6;
  const circumference = 2 * Math.PI * r;
  const filled = circumference * (Math.min(100, Math.max(0, percent)) / 100);
  return (
    <svg
      viewBox="0 0 16 16"
      className={`${className} -rotate-90`}
      aria-hidden
    >
      <circle
        cx="8"
        cy="8"
        r={r}
        fill="none"
        stroke="currentColor"
        strokeOpacity="0.18"
        strokeWidth="2"
      />
      {filled > 0 && (
        <circle
          cx="8"
          cy="8"
          r={r}
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
          strokeDasharray={`${filled} ${circumference}`}
        />
      )}
    </svg>
  );
}

/** 实测时间：今天/昨天带时分，更早带月日；跨年再带年份。 */
function fmtMeasuredAt(ms: number): string {
  const d = new Date(ms);
  const now = new Date();
  const sameDay = (a: Date, b: Date) =>
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate();
  const hhmm = `${String(d.getHours()).padStart(2, "0")}:${String(
    d.getMinutes(),
  ).padStart(2, "0")}`;
  if (sameDay(d, now)) return `今天 ${hhmm}`;
  const yesterday = new Date(now);
  yesterday.setDate(now.getDate() - 1);
  if (sameDay(d, yesterday)) return `昨天 ${hhmm}`;
  const md = `${String(d.getMonth() + 1).padStart(2, "0")}-${String(
    d.getDate(),
  ).padStart(2, "0")}`;
  return d.getFullYear() === now.getFullYear()
    ? `${md} ${hhmm}`
    : `${d.getFullYear()}-${md} ${hhmm}`;
}

/** 53.5K / 300.0K 这种写法，和参考图一致；小于 1000 时直接给整数。 */
function fmtTokens(n: number): string {
  const v = Math.max(0, n);
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(1)}M`;
  if (v >= 1_000) return `${(v / 1_000).toFixed(1)}K`;
  return String(Math.round(v));
}
