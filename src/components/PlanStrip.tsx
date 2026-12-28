import { useEffect, useRef, useState } from "react";
import type { PlanStep, PlanStepStatus, PlanView } from "../types";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import { ChevronDown, StopIcon } from "./icons";

/**
 * 会话计划的状态条，常驻在顶部状态栏的左侧（2026-11-18 从输入框上方搬来）。
 *
 * 步骤只读（用户 2026-11-18 定）：这里展示后端算好的进度和模型写下的
 * 计划正文，不提供改步骤的按钮——要改就在对话里说，模型通过
 * `kivai_plan` 工具整份重写。唯一写入口是浮层底部的「结束计划」：
 * 把未完成步骤记为跳过，旧计划不再注入、不再收尾核对。进度口径和注入给
 * 模型的「第 2/5 步」是同一份判据（`PlanView` 的字段），界面不自己另算。
 *
 * 深度AI 开着时它一直占着这一行的左边，没有计划也显示「还没有计划」；
 * 深度AI 关着时由 `StatusBar` 整块不渲染。
 */

const STATUS_TEXT: Record<PlanStepStatus, string> = {
  pending: "未开始",
  in_progress: "进行中",
  blocked: "待答复",
  done: "已完成",
  skipped: "已跳过",
};

function statusTone(status: PlanStepStatus): string {
  switch (status) {
    case "in_progress":
      return "text-accent";
    case "blocked":
      return "text-danger";
    case "done":
      return "text-ink";
    case "skipped":
      return "text-muted line-through";
    default:
      return "text-muted";
  }
}

function statusMark(status: PlanStepStatus): string {
  switch (status) {
    case "in_progress":
      return "~";
    case "blocked":
      return "!";
    case "done":
      return "✓";
    case "skipped":
      return "–";
    default:
      return "·";
  }
}

/** 弹层底部那行时间：当天只写时分，隔天补上月日。 */
function fmtUpdatedAt(ms: number): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  const clock = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
  const sameDay = d.toDateString() === new Date().toDateString();
  return sameDay ? clock : `${d.getMonth() + 1}-${d.getDate()} ${clock}`;
}

function stripText(plan: PlanView): string {
  if (plan.ended) {
    return `计划已结束 · ${plan.finishedSteps}/${plan.totalSteps} 步已落定`;
  }
  if (plan.finished) {
    const skipped =
      plan.skippedSteps > 0 ? `（跳过 ${plan.skippedSteps}）` : "";
    return `计划已完成 · ${plan.finishedSteps}/${plan.totalSteps} 步${skipped}`;
  }
  if (plan.needsInput) {
    // 问题正文和可选项放在对话区那张「需要你回答」卡里；计划条只说明现在
    // 卡在哪一步，避免同一件事在两个地方各说一遍。
    const i = plan.steps.findIndex((s) => s.status === "blocked");
    return i >= 0
      ? `第 ${i + 1}/${plan.totalSteps} 步 · 等你回答`
      : "计划停下来等你回答";
  }
  const index = (plan.currentStepIndex ?? 0) + 1;
  const title = plan.currentStepTitle ?? plan.steps[plan.currentStepIndex ?? 0]?.title;
  return title
    ? `第 ${index}/${plan.totalSteps} 步 · ${title}`
    : `第 ${index}/${plan.totalSteps} 步`;
}

function StepRow({
  step,
  current,
  requirements,
}: {
  step: PlanStep;
  current: boolean;
  requirements: string[];
}) {
  const covers = step.covers
    .filter((i) => i < requirements.length)
    .map((i) => `R${i + 1}`);
  return (
    <div
      className={`rounded-md px-2 py-1.5 ${
        current ? "bg-selected/60" : ""
      }`}
    >
      <div className="flex items-start gap-1.5 text-[12px] leading-relaxed">
        <span
          className={`w-3 shrink-0 text-center font-mono ${statusTone(step.status)}`}
        >
          {statusMark(step.status)}
        </span>
        <div className="min-w-0 flex-1">
          <div className="flex items-baseline gap-2">
            <span className={`min-w-0 flex-1 ${current ? "text-ink" : "text-ink/90"}`}>
              {step.title}
            </span>
            <span className={`shrink-0 text-[10px] ${statusTone(step.status)}`}>
              {STATUS_TEXT[step.status]}
            </span>
          </div>
          <div className="text-[11px] leading-snug text-muted">
            完成标准：{step.doneWhen}
            {covers.length > 0 && ` · 覆盖 ${covers.join("、")}`}
          </div>
          {step.note && (
            <div className="mt-0.5 text-[11px] leading-snug text-muted">
              {step.note}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

export function PlanStrip({
  plan,
  stale = false,
  onEndPlan,
}: {
  plan: PlanView | null;
  /**
   * 上一项任务已完成、之后用户又发了新消息：模型写新计划之前把这行降成灰色，
   * 免得旧计划的「已完成」一直看起来像当前任务。
   */
  stale?: boolean;
  /** 结束一份还没落定的计划（未完成步骤记为跳过）。 */
  onEndPlan?: () => Promise<void>;
}) {
  const [open, setOpen] = useState(false);
  const [confirmEnd, setConfirmEnd] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);

  // 普通进度更新静默改字，只有「计划换了一份」才闪一下。判据是目标文本变了，
  // 或者上一份已经完成、这一份又回到未完成——正好覆盖「旧任务收尾后开了
  // 新任务」，又不会被每完成一步都触发。
  const [changed, setChanged] = useState(false);
  const prevPlan = useRef<PlanView | null>(null);
  const changedTimer = useRef<number | null>(null);
  useEffect(() => {
    const prev = prevPlan.current;
    prevPlan.current = plan;
    if (!plan) {
      setChanged(false);
      return;
    }
    // 首次读到计划（换会话、启动）不算换计划；只有前后两份都在才比较。
    if (!prev) return;
    const replaced =
      prev.goal !== plan.goal || (prev.finished && !plan.finished);
    if (!replaced) return;
    setChanged(true);
    if (changedTimer.current !== null) {
      window.clearTimeout(changedTimer.current);
    }
    changedTimer.current = window.setTimeout(() => {
      changedTimer.current = null;
      setChanged(false);
    }, 2000);
  }, [plan]);
  useEffect(
    () => () => {
      if (changedTimer.current !== null) {
        window.clearTimeout(changedTimer.current);
      }
    },
    [],
  );

  // 展开的计划可能很长，点外面或按 Esc 收起。这里不用 PopMenu 的
  // 鼠标移出收起：读计划时鼠标会移出去，菜单那套会让它一闪就没。
  useEffect(() => {
    if (!open) return;
    function onPointerDown(e: MouseEvent) {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    }
    function onKeyDown(e: KeyboardEvent) {
      if (e.key !== "Escape") return;
      // 收起浮层，不要把这一次 Esc 再交给全局快捷键（那是「停止生成」）。
      e.stopPropagation();
      setOpen(false);
    }
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  // 有 blockage 时这一行只写「等你回答」；完整问题和可选项在对话区的
  // 「需要你回答」卡片里，计划条不再重复一遍。状态栏只有一行高。
  const staleDone = stale && !!plan?.finished && !plan.ended;
  const text = plan
    ? staleDone
      ? `上一项任务已完成 · ${plan.finishedSteps}/${plan.totalSteps} 步`
      : stripText(plan)
    : "还没有计划";
  // 和会话统计/上下文用量同一套交互：平时用状态栏的灰字，悬停变深，展开变
  // 强调色。语义色（等待回答的红、完成的青）只在静止态保留，悬停仍然压深。
  const tone =
    plan == null || staleDone || plan.ended
      ? ""
      : plan.needsInput
        ? "text-danger group-hover:text-ink"
        : plan.finished
          ? "text-accent group-hover:text-ink"
          : "";

  // 宽度跟着内容走，不占满整行；太长时截断，箭头就贴在进度后面。
  return (
    <>
    <div
      ref={rootRef}
      className="relative -ml-1 min-w-0 max-w-[min(560px,50vw)]"
    >
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
        className={`group flex max-w-full cursor-pointer items-center gap-2 rounded px-1 py-0.5 text-left text-[11px] transition-colors hover:bg-hover hover:text-ink ${
          open ? "text-accent" : "text-muted"
        }`}
        data-tip={
          plan?.ended
            ? "计划已结束；点开可以看完整记录。新任务会在对话里另写一份计划。"
            : staleDone
              ? "这是上一项任务留下的计划，已经完成；你发了新消息，模型写新计划后这一行会更新。点开可以看上一项任务的完整计划。"
              : plan?.needsInput
                ? "计划停在等你回答；问题和可选项在对话末尾。点开查看完整计划"
                : plan
                  ? "点开查看完整计划；要改就在对话里说，也可以在这里结束计划"
                  : "点开查看计划；深度AI 遇到多步骤任务时会先把计划拆在这里"
        }
      >
        <span className="shrink-0 tracking-wider">计划</span>
        <span className={`min-w-0 truncate ${tone}`}>{text}</span>
        {changed && (
          <span className="shrink-0 rounded bg-accent-soft px-1 text-[10px] text-accent">
            计划已更新
          </span>
        )}
        {/* 进度 `x/y` 已经在左边文案里；右边不再另挂一个已做步数，两个口径
            并排会让人以为是两件事（2026-11-18 用户指出）。 */}
        <ChevronDown
          className={`h-3 w-3 shrink-0 transition-transform ${
            open ? "rotate-180" : ""
          }`}
        />
      </button>

      {/* 状态栏在窗口上方，弹层要向下开。宽度跟着文字走，但不超过窗口。 */}
      {open && (
        <div className="menu-pop selectable absolute left-0 top-full z-40 mt-1 max-h-[60vh] w-[min(560px,calc(100vw-2.5rem))] overflow-y-auto rounded-lg border border-line bg-panel px-3 py-2 text-[12px] shadow-lg">
          {plan ? (
            <>
              <div className="font-medium leading-relaxed text-ink">
                {plan.goal}
              </div>
              {plan.requirements.length > 0 && (
                <div className="mt-2">
                  <div className="text-[10px] tracking-wider text-muted">需求</div>
                  <ol className="mt-0.5 list-inside list-decimal text-[11px] leading-relaxed text-ink/90">
                    {plan.requirements.map((r, i) => (
                      <li key={i}>{r}</li>
                    ))}
                  </ol>
                </div>
              )}
              <div className="mt-2">
                <div className="text-[10px] tracking-wider text-muted">步骤</div>
                <div className="mt-1 flex flex-col gap-0.5">
                  {plan.steps.map((s, i) => (
                    <StepRow
                      key={s.id}
                      step={s}
                      current={plan.currentStepIndex === i}
                      requirements={plan.requirements}
                    />
                  ))}
                </div>
              </div>
              {plan.needsInput && (
                <div className="mt-2 text-[11px] leading-snug text-muted">
                  有一项在等你回答；问题和可选项在对话末尾。
                </div>
              )}
              {plan.decisions.length > 0 && (
                <div className="mt-2">
                  <div className="text-[10px] tracking-wider text-muted">已定的事</div>
                  <ul className="mt-0.5 list-inside list-disc text-[11px] leading-relaxed text-muted">
                    {plan.decisions.map((d, i) => (
                      <li key={i}>{d}</li>
                    ))}
                  </ul>
                </div>
              )}
              {plan.assumptions.length > 0 && (
                <div className="mt-2">
                  <div className="text-[10px] tracking-wider text-muted">暂定假设</div>
                  <ul className="mt-0.5 list-inside list-disc text-[11px] leading-relaxed text-muted">
                    {plan.assumptions.map((a, i) => (
                      <li key={i}>{a}</li>
                    ))}
                  </ul>
                </div>
              )}
              <div className="mt-2 border-t border-line/60 pt-1 text-[10px] leading-snug text-muted">
                <div className="flex items-center justify-between gap-2">
                  <div className="font-mono tabular-nums">
                    更新于 {fmtUpdatedAt(plan.updatedAt)} · 第 {plan.version} 版
                  </div>
                  {!plan.finished && !plan.ended && onEndPlan && (
                    <button
                      type="button"
                      onClick={() => setConfirmEnd(true)}
                      className="flex shrink-0 cursor-pointer items-center gap-1 rounded px-1 py-0.5 text-muted transition-colors hover:bg-hover hover:text-danger"
                      data-tip="结束这份计划：未完成步骤记为已跳过，记录保留"
                    >
                      <StopIcon className="h-3 w-3" />
                      结束计划
                    </button>
                  )}
                </div>
                <div className="mt-0.5">
                  {plan.ended
                    ? "计划已结束，不再注入模型；要开新任务直接在对话里说。"
                    : "计划只是执行路线，不扩大工具权限；要改计划直接在对话里说。"}
                </div>
              </div>
            </>
          ) : (
            <>
              <div className="font-medium leading-relaxed text-ink">
                还没有计划
              </div>
              <div className="mt-1 text-[11px] leading-relaxed text-muted">
                深度AI 遇到多步骤任务时会先拆出执行计划，进度会显示在状态栏这一行。
              </div>
              <div className="mt-2 border-t border-line/60 pt-1 text-[10px] leading-snug text-muted">
                计划只是执行路线，不扩大工具权限；要改计划直接在对话里说。
              </div>
            </>
          )}
        </div>
      )}
    </div>
    {confirmEnd && plan && onEndPlan && (
      <ConfirmActionDialog
        title="结束计划"
        actionLabel="结束计划"
        busyLabel="结束中…"
        tone="accent"
        icon={<StopIcon className="h-3.5 w-3.5" />}
        onCancel={() => setConfirmEnd(false)}
        onConfirm={async () => {
          await onEndPlan();
          setConfirmEnd(false);
          setOpen(false);
        }}
      >
        <p>结束「{plan.goal}」这份计划？</p>
        <p className="text-muted">
          未完成的步骤会记为「已跳过」并保留记录；旧计划不再注入模型，也不会再触发收尾核对。之后换新任务，模型会另写一份新计划。
        </p>
      </ConfirmActionDialog>
    )}
    </>
  );
}
