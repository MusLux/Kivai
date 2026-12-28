import { useEffect, useMemo, useRef, useState } from "react";
import type { GenStats, Message } from "../types";
import { PopMenu } from "./PopMenu";
import { GaugeIcon } from "./icons";

/**
 * 状态栏右侧的「会话统计」。
 *
 * 2026-11-05 起把原来并排显示的「输出速率」和「这一轮秒数」收进这里：
 * 触发按钮旁边只留「几轮 · 当前速度」，点开才在小浮窗里看分项——
 * 模型用时、工具调用用时、首 token 平均、输出速度。浮窗外壳和交互与
 * 上下文用量一致（`PopMenu`、点击展开、点外面收起），内容排布参考用户给的
 * `HHTJ.png`。
 *
 * 数字全部从当前会话已落库的消息里现算：
 * - 轮 = 用户消息数；
 * - 模型用时 = 每条助手消息 `stats.durationMs` 之和（只含请求本身，不含工具执行）；
 * - 工具调用用时 = 轨迹里的 `durationMs` 之和（只算工具自己执行的那一段，
 *   等用户点确认的时间后端计时时已经扣掉，被拒的调用是 0）；
 * - TTFT = 有 `firstTokenMs` 的那几轮求平均（老消息没有这个字段，跳过）；
 * - 输出速度 = 总输出 token / 总模型用时，缺数据时退回最后一轮的速率。
 */
export function SessionStats({
  messages,
  lastStats,
}: {
  messages: Message[];
  lastStats: GenStats | null;
}) {
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    function onDown(e: MouseEvent) {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const stats = useMemo(() => {
    let rounds = 0;
    let modelMs = 0;
    let toolMs = 0;
    let inTokens = 0;
    let outTokens = 0;
    let hasInput = false;
    let hasOutput = false;
    // 「缓存输入」只算「服务商报了缓存字段」的那些轮：没报的轮次不知道
    // 命中多少，混进来只会把数字稀释成假的低值。**缓存命中率的分母就是它**，
    // 不是上面的「输入 token」——两者不是一回事。
    let measuredInput = 0;
    let ttftSum = 0;
    let ttftCount = 0;
    // 缓存 token 不是每个协议/每一轮都有。缺数据要显示「—」而不是 0——
    // 0 是「量过，确实没有」，没有是「这次没报」，两者不能混。
    let cacheRead = 0;
    let hasCacheRead = false;

    for (const m of messages) {
      if (m.role === "user") rounds += 1;
      for (const t of m.tools ?? []) {
        toolMs += t.durationMs;
      }
      if (m.role !== "assistant" || !m.stats) continue;
      modelMs += m.stats.durationMs;
      const it = m.stats.promptTokens;
      if (it != null) {
        hasInput = true;
        inTokens += it;
      }
      const ot = m.stats.outputTokens;
      if (ot != null) {
        hasOutput = true;
        outTokens += ot;
      }
      const ttft = m.stats.firstTokenMs;
      if (ttft != null && ttft >= 0) {
        ttftSum += ttft;
        ttftCount += 1;
      }
      // 分子分母只收同一组消息：既有缓存上报、又有输入量。
      const cr = m.stats.cacheReadTokens;
      if (cr != null && it != null) {
        hasCacheRead = true;
        cacheRead += cr;
        measuredInput += it;
      }
    }

    const speed =
      modelMs > 0 && outTokens > 0
        ? outTokens / (modelMs / 1000)
        : (lastStats?.tokensPerSec ?? null);
    // 缓存命中率 = Σ缓存读取 ÷ Σ缓存输入。分母是「缓存输入」，只含报了缓存
    // 字段的消息，不含没上报的轮次；会话第一条也照常计入。
    const overallHitRate =
      measuredInput > 0 ? cacheRead / measuredInput : null;
    // 未缓存输入 = Σ(缓存输入 − 缓存命中)，即缓存输入里没吃到缓存的部分。
    // 注意它包含每轮新增的内容——新内容本来就不可能命中缓存，不是「漏命中」。
    const cacheMissedInput =
      measuredInput > 0 ? measuredInput - cacheRead : null;
    return {
      rounds,
      modelMs,
      toolMs,
      speed,
      ttftAvg: ttftCount > 0 ? ttftSum / ttftCount : null,
      inTokens,
      outTokens,
      hasInput,
      hasOutput,
      measuredInput,
      cacheRead,
      overallHitRate,
      cacheMissedInput,
      hasCacheRead,
    };
  }, [messages, lastStats]);

  const speedText = fmtSpeed(stats.speed);
  const summary =
    stats.rounds > 0
      ? `${stats.rounds} 轮${speedText ? ` · ${speedText}` : ""}`
      : "会话统计";

  return (
    <div ref={rootRef} className="relative flex items-center">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-label={`会话统计 ${summary}`}
        aria-expanded={open}
        data-tip={stats.rounds > 0 ? `会话统计：${summary}` : "会话统计"}
        className={`flex cursor-pointer items-center gap-1.5 rounded px-1.5 py-0.5 font-sans tabular-nums transition-colors hover:bg-hover hover:text-ink ${
          open ? "text-accent" : "text-muted"
        }`}
      >
        <GaugeIcon className="h-4 w-4 shrink-0" />
        <span className="whitespace-nowrap">{summary}</span>
      </button>

      {open && (
        <PopMenu
          label="会话统计"
          className="selectable absolute right-0 top-full z-30 mt-2 w-72 font-sans"
        >
          <div className="flex items-center gap-1.5 px-3 pb-2 pt-2.5">
            <GaugeIcon className="h-3.5 w-3.5 text-ink" />
            <span className="text-[12px] font-medium text-ink">会话统计</span>
          </div>
          <div className="border-t border-line/60 px-3 pb-1 pt-1">
            <StatRow label="模型用时" value={fmtDuration(stats.modelMs)} />
            <StatRow label="工具调用用时" value={fmtDuration(stats.toolMs)} />
            <StatRow label="首 token 平均 (TTFT)" value={fmtTtft(stats.ttftAvg)} />
            <StatRow label="输出速度 (TPS)" value={speedText ?? "—"} />
            <StatRow
              label="输入 token"
              value={stats.hasInput ? `${stats.inTokens} tok` : "—"}
              tip="整个会话输入的累计"
            />
            <StatRow
              label="缓存输入"
              value={stats.measuredInput > 0 ? `${stats.measuredInput} tok` : "—"}
              tip="整个会话中有缓存上报的输入累计"
            />
            <StatRow
              label="缓存读取"
              value={stats.hasCacheRead ? `${stats.cacheRead} tok` : "—"}
            />
            <StatRow
              label="缓存命中率"
              value={
                stats.overallHitRate != null
                  ? `${(stats.overallHitRate * 100).toFixed(1)}%`
                  : "—"
              }
              tip={"整个会话的缓存命中率\n计算公式：Σ缓存读取 ÷ Σ缓存输入"}
            />
            <StatRow
              label="未缓存输入"
              value={
                stats.cacheMissedInput != null
                  ? `${stats.cacheMissedInput} tok`
                  : "—"
              }
              tip={
                "缓存输入里没吃到缓存的部分\n计算公式：Σ(缓存输入 − 缓存读取)\n包含每轮新增的内容"
              }
            />
            <StatRow
              label="输出 token"
              value={stats.hasOutput ? `${stats.outTokens} tok` : "—"}
            />
          </div>
        </PopMenu>
      )}
    </div>
  );
}

function StatRow({
  label,
  value,
  tip,
}: {
  label: string;
  value: string;
  tip?: string;
}) {
  return (
    <div
      className="flex items-center justify-between gap-4 py-1.5 text-[11px]"
      data-tip={tip}
    >
      <span className="text-muted">{label}</span>
      <span className="shrink-0 tabular-nums text-ink">{value}</span>
    </div>
  );
}

function fmtSpeed(n: number | null | undefined): string | null {
  if (n == null || !isFinite(n) || n <= 0) return null;
  if (n >= 100) return `${Math.round(n)} tok/s`;
  if (n >= 10) return `${n.toFixed(1)} tok/s`;
  return `${n.toFixed(2)} tok/s`;
}

function fmtDuration(ms: number | null | undefined): string {
  if (ms == null || ms <= 0) return "—";
  const total = ms / 1000;
  if (total < 60) return `${total.toFixed(1)}秒`;
  let minutes = Math.floor(total / 60);
  let seconds = Math.round(total % 60);
  if (seconds === 60) {
    minutes += 1;
    seconds = 0;
  }
  return `${minutes}分${seconds}秒`;
}

function fmtTtft(ms: number | null | undefined): string {
  if (ms == null || !isFinite(ms) || ms < 0) return "—";
  return `${(ms / 1000).toFixed(1)}秒`;
}
