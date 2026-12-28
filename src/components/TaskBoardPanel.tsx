import { useState } from "react";
import type { PlanSummary, Project, RelayTask, Session } from "../types";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import { BroomIcon, ChevronDown, StopIcon, XIcon } from "./icons";
import { Notice, type NoticeData } from "./Notice";
import { PanelHeader } from "./PanelHeader";
import { TaskBoardHelpDialog } from "./TaskBoardHelpDialog";

/**
 * 看板上的实时运行状态。来自 App 里已有的几份会话态映射，不单开事件流。
 *
 * 优先级从高到低：confirm > queued > generating > background。App 建这份映射
 * 时也是按这个顺序覆盖写入的。
 */
export type BoardRunStatus = "confirm" | "queued" | "generating" | "background";

/**
 * 任务看板：**跨项目、跨会话**的任务进度总览（用户 2026-11-22 定的）。
 *
 * 它和状态栏那行计划条分工不同：
 * - 计划条 + 浮层 = 当前会话的详细任务步骤（为什么拆这几步、每步的完成标准）；
 * - 看板 = 所有在建项目 + 基础会话里，每个任务做到哪一步、现在是什么运行状态，
 *   点一条切过去，细看仍然走浮层。
 *
 * 每条最重要的信息是**进度和实时运行状态**，不是「这里有一条计划」。
 * 运行状态（等确认 / 生成中 / 排队 / 后台跑）来自会话的运行态；任务本身
 * 是否等你回答、做到第几步来自计划摘要。
 *
 * 会话派给别的 Agent 的**外部任务**也挂在这条会话下面（缩进一层），不再单独
 * 分区：看板以会话为锚，一个会话同时在做的计划和外部活应该在一处看。
 * 排序取两者里更急的那个；已结束的外部任务跟着会话进「已完成」组。
 *
 * 步骤只读：没有勾选/拖动改状态的入口，要改在对话里说；唯一操作是
 * 结束一份还没落定的计划（未完成步骤记为跳过，记录保留）。
 *
 * 「清理」只把这一版从看板藏掉（后端 `board_hidden_version`），**不删计划**：
 * 浮层和会话历史照常能看到。模型下次写回计划时版本 +1，这条会重新出现。
 * 外部任务同样只藏看板（后端 `board_hidden_at`），记录、产物和会话回执都不动。
 * 统计行右侧一个 broom，会话任务和外部任务一起清；没有可清的条目时置灰。
 * 标题行原来的 broom 位置换成了「?」说明（用户 2026-11-28 定的），面板底部
 * 原来那句常驻提示也收进了说明弹框。
 */
export function TaskBoardPanel({
  summaries,
  runStatus,
  relayTasks,
  sessions,
  projects,
  archivedProjects,
  currentId,
  width,
  onClose,
  onSelectSession,
  onHide,
  onHideRelayTask,
  onHideFinishedAll,
  onEndPlan,
  notice,
  onDismissNotice,
}: {
  /** 按会话 id 索引的计划摘要（App 里的事件镜像）。 */
  summaries: Record<string, PlanSummary>;
  /** 按会话 id 索引的实时运行状态；没有条目就是没在跑。 */
  runStatus: Record<string, BoardRunStatus>;
  /**
   * 派给本机其他 Agent 应用的外部任务（中转）。插件关着时后端返回空数组，
   * 这一块整段不出现。
   */
  relayTasks: RelayTask[];
  sessions: Session[];
  /** 在建项目（已归档的由 `archivedProjects` 单独传，看板不显示）。 */
  projects: Project[];
  archivedProjects: Project[];
  currentId: string | null;
  /** 宽度和记忆/产出/扩展共用 App 里同一个值。 */
  width: number;
  onClose: () => void;
  onSelectSession: (sessionId: string) => void;
  /** 从看板清掉一条（只隐藏，不删计划）。 */
  onHide: (sessionId: string) => void;
  /** 从看板清掉一条已结束的外部任务；只隐藏，不删记录和结果。 */
  onHideRelayTask: (taskId: string) => void;
  /** 一次清掉所有已结束的条目：会话任务和外部任务一起。 */
  onHideFinishedAll: () => void;
  /** 结束一条还没落定的计划（未完成步骤记为跳过）。 */
  onEndPlan: (sessionId: string) => Promise<void>;
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  // 已完成的默认收起：看板的第一眼应该是「现在在跑什么」，不是历史。
  const [finishedOpen, setFinishedOpen] = useState(false);
  const [helpOpen, setHelpOpen] = useState(false);
  const [ending, setEnding] = useState<{
    sessionId: string;
    title: string;
    goal: string;
  } | null>(null);

  const archivedIds = new Set(archivedProjects.map((p) => p.id));
  const projectIds = new Set(projects.map((p) => p.id));

  const sessionsById = new Map(sessions.map((s) => [s.id, s]));
  const knownSessions = new Set(sessionsById.keys());

  // 外部任务挂在派它的会话下面。会话已经不在的（后端按会话存在性过滤过了）
  // 和归档项目的会话一样，整条不进看板。
  const relayBySession = new Map<string, RelayTask[]>();
  for (const task of relayTasks) {
    const sessionId = task.parentSessionId;
    if (!sessionId) continue;
    const session = sessionsById.get(sessionId);
    if (!session) continue;
    if (session.projectId && archivedIds.has(session.projectId)) continue;
    const list = relayBySession.get(sessionId);
    if (list) list.push(task);
    else relayBySession.set(sessionId, [task]);
  }

  /** 这张看板当前该出现的条目。分组用的 key 见 `groupEntries`。 */
  const entries: Entry[] = [];
  for (const session of sessions) {
    // 归档项目整块不进看板；会话所属项目已经不在了的，按基础会话处理。
    if (session.projectId && archivedIds.has(session.projectId)) continue;
    const raw = summaries[session.id];
    // 这一版计划被清掉后，会话如果还有外部任务，仍然以「只有外部任务」出现。
    const summary = raw && !raw.boardHidden ? raw : undefined;
    const relay = relayBySession.get(session.id) ?? [];
    if (!summary && relay.length === 0) continue;
    entries.push({ session, summary, relay });
  }

  const updatedAtOf = (e: Entry) =>
    e.relay.reduce(
      (latest, t) => Math.max(latest, t.updatedAt),
      e.summary?.updatedAt ?? 0,
    );

  // 一个会话的活动活和已结束活分开展示：进行中那组只挂还在跑的外部任务，
  // 已结束的外部任务跟自己的计划一样进「已完成」组（默认收起）。
  // 计划已结束但外部任务还在跑时，会话会同时出现在两组，各自只带对应的条目。
  const active = entries
    .filter(
      (e) =>
        (e.summary !== undefined && !e.summary.finished && !e.summary.ended) ||
        e.relay.some((t) => !isRelayFinished(t.status)),
    )
    .map((e) => ({
      session: e.session,
      summary:
        e.summary && !e.summary.finished && !e.summary.ended
          ? e.summary
          : undefined,
      relay: e.relay.filter((t) => !isRelayFinished(t.status)),
    }))
    .sort(
      (a, b) =>
        entryRank(a, runStatus) - entryRank(b, runStatus) ||
        updatedAtOf(b) - updatedAtOf(a),
    );
  const finished = entries
    .filter(
      (e) =>
        e.summary?.finished === true ||
        e.summary?.ended === true ||
        e.relay.some((t) => isRelayFinished(t.status)),
    )
    .map((e) => ({
      session: e.session,
      summary:
        e.summary && (e.summary.finished || e.summary.ended)
          ? e.summary
          : undefined,
      relay: e.relay.filter((t) => isRelayFinished(t.status)),
    }))
    .sort((a, b) => updatedAtOf(b) - updatedAtOf(a));

  /** 统计和「已完成 N 条」同一口径：一份计划算一条，一条外部任务算一条。 */
  const activeCount = active.reduce(
    (n, e) => n + (e.summary ? 1 : 0) + e.relay.length,
    0,
  );
  const finishedCount = finished.reduce(
    (n, e) => n + (e.summary ? 1 : 0) + e.relay.length,
    0,
  );

  /** 有任何可清条目才点亮统计行的 broom（会话任务和外部任务一起算）。 */
  const cleanable = finished.length > 0;

  const groupKey = (s: Session) =>
    s.projectId && projectIds.has(s.projectId) ? s.projectId : "__base__";

  function groupEntries(list: Entry[]): Group[] {
    const buckets = new Map<string, Entry[]>();
    for (const e of list) {
      const key = groupKey(e.session);
      const bucket = buckets.get(key) ?? [];
      bucket.push(e);
      buckets.set(key, bucket);
    }
    const groups: Group[] = [];
    for (const p of projects) {
      const bucket = buckets.get(p.id);
      if (bucket?.length) {
        groups.push({ key: p.id, name: p.name, entries: bucket });
      }
    }
    const base = buckets.get("__base__");
    if (base?.length) {
      groups.push({ key: "__base__", name: "基础会话", entries: base });
    }
    return groups;
  }

  const activeGroups = groupEntries(active);
  const finishedGroups = groupEntries(finished);

  return (
    <>
    <aside
      style={{ width }}
      className="panel-in panel-edge flex shrink-0 flex-col bg-panel"
      data-surface="panel"
    >
      <PanelHeader
        title="任务看板"
        helpLabel="任务看板说明"
        onHelp={() => setHelpOpen(true)}
        onClose={onClose}
      />

      {notice && (
        <div className="shrink-0 px-3 pt-2">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 统计行（用户 2026-11-28 定的）：和记忆/产出面板同样的位置和字号，
          只报进行中和已完成的条数；清理入口在它最右侧。两个数都从当前
          列表实时算，清理完自然跟着变。 */}
      <div className="flex h-9 shrink-0 items-center justify-between gap-2 border-b border-line/60 px-3 text-[12px] text-muted">
        <span className="min-w-0 truncate">
          进行中 {activeCount} 条 · 已完成 {finishedCount} 条
        </span>
        <button
          onClick={onHideFinishedAll}
          disabled={!cleanable}
          className="flex h-7 w-7 shrink-0 items-center justify-center rounded text-muted hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-35 disabled:hover:bg-transparent disabled:hover:text-muted"
          data-tip="从看板清掉已完成任务（会话任务和外部任务），计划和记录都保留"
          aria-label="从看板清掉已完成任务"
        >
          <BroomIcon className="h-3.5 w-3.5" />
        </button>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto pb-3">
        {entries.length === 0 ? (
          <div className="px-4 py-6 text-[12px] leading-relaxed text-muted">
            还没有任务。深度AI
            开始执行多步骤任务后，运行中和等你回答的会话会出现在这里。
          </div>
        ) : (
          <>
            {active.length === 0 ? (
              <div className="px-4 pb-2 pt-3 text-[12px] text-muted">
                现在没有进行中的会话任务。
              </div>
            ) : (
              activeGroups.map((g) => (
                <GroupSection
                  key={g.key}
                  group={g}
                  runStatus={runStatus}
                  currentId={currentId}
                  onSelectSession={onSelectSession}
                  onHide={onHide}
                  onHideRelayTask={onHideRelayTask}
                  onEndPlan={(session, summary) =>
                    setEnding({
                      sessionId: session.id,
                      title: session.title,
                      goal: summary.goal,
                    })
                  }
                  knownSessions={knownSessions}
                />
              ))
            )}

            {finished.length > 0 && (
              <div className="mt-2 border-t border-line/60 pt-1">
                <div className="flex items-center gap-1 px-2 py-1">
                  <button
                    onClick={() => setFinishedOpen((v) => !v)}
                    aria-expanded={finishedOpen}
                    className="flex min-w-0 flex-1 cursor-pointer items-center gap-1 rounded px-1 py-0.5 text-left text-[11px] text-muted hover:bg-hover hover:text-ink"
                  >
                    <ChevronDown
                      className={`h-3 w-3 shrink-0 transition-transform ${
                        finishedOpen ? "rotate-180" : ""
                      }`}
                    />
                    已完成 {finishedCount} 条
                  </button>
                </div>
                {finishedOpen &&
                  finishedGroups.map((g) => (
                    <GroupSection
                      key={g.key}
                      group={g}
                      runStatus={runStatus}
                      currentId={currentId}
                      onSelectSession={onSelectSession}
                      onHide={onHide}
                      onHideRelayTask={onHideRelayTask}
                      onEndPlan={(session, summary) =>
                        setEnding({
                          sessionId: session.id,
                          title: session.title,
                          goal: summary.goal,
                        })
                      }
                      knownSessions={knownSessions}
                    />
                  ))}
              </div>
            )}
          </>
        )}
      </div>

      {helpOpen && <TaskBoardHelpDialog onClose={() => setHelpOpen(false)} />}
    </aside>
    {ending && (
      <ConfirmActionDialog
        title="结束计划"
        actionLabel="结束计划"
        busyLabel="结束中…"
        tone="accent"
        icon={<StopIcon className="h-3.5 w-3.5" />}
        onCancel={() => setEnding(null)}
        onConfirm={async () => {
          if (!ending) return;
          await onEndPlan(ending.sessionId);
          setEnding(null);
        }}
      >
        <p>
          结束会话「{ending.title}」的这份计划？
        </p>
        <p className="text-muted">目标：{ending.goal}</p>
        <p className="text-muted">
          未完成的步骤会记为「已跳过」并保留记录；旧计划不再注入模型，也不会再触发收尾核对。之后换新任务，模型会另写一份新计划。
        </p>
      </ConfirmActionDialog>
    )}
    </>
  );
}

type Entry = {
  session: Session;
  /** 计划摘要；没有计划、或这一版已被从看板清掉时为 undefined。 */
  summary?: PlanSummary;
  /** 这条会话派出的外部任务（含已结束的）。 */
  relay: RelayTask[];
};
type Group = { key: string; name: string; entries: Entry[] };

/**
 * 越靠前越该被看见：等确认 > 等你回答 > 排队 > 生成中 > 后台运行 >
 * 进行中 > 未开始。已完成不参与这个排序（它在下面单独一组）。
 */
function rank(p: PlanSummary, run: BoardRunStatus | undefined): number {
  if (run === "confirm") return 0;
  if (p.needsInput) return 1;
  if (run === "queued") return 2;
  if (run === "generating") return 3;
  if (run === "background") return 4;
  if (p.inProgress) return 5;
  return 6;
}

/** 外部任务的急迫度，和计划排序同一把尺子：等你回答 > 待领取 > 在做。 */
function relayRank(status: string): number {
  if (status === "input_required") return 1;
  if (status === "queued") return 2;
  if (status === "working") return 3;
  return 9;
}

/**
 * 一条会话的排序位次取「计划」和「它派出的外部任务」里更急的那个：
 * 外部任务在等你回答时，这条会话也要浮到上面。
 */
function entryRank(
  e: Entry,
  runStatus: Record<string, BoardRunStatus>,
): number {
  let best = 99;
  if (e.summary && !e.summary.finished && !e.summary.ended) {
    best = Math.min(best, rank(e.summary, runStatus[e.session.id]));
  }
  for (const t of e.relay) {
    if (!isRelayFinished(t.status)) {
      best = Math.min(best, relayRank(t.status));
    }
  }
  return best;
}

/** 一条会话下面挂的外部任务：没结束的在前，其余按更新时间倒序。 */
function orderedRelay(tasks: RelayTask[]): RelayTask[] {
  return [...tasks].sort(
    (a, b) =>
      relayRank(a.status) - relayRank(b.status) || b.updatedAt - a.updatedAt,
  );
}

function GroupSection({
  group,
  runStatus,
  currentId,
  onSelectSession,
  onHide,
  onHideRelayTask,
  onEndPlan,
  knownSessions,
}: {
  group: Group;
  runStatus: Record<string, BoardRunStatus>;
  currentId: string | null;
  onSelectSession: (sessionId: string) => void;
  onHide: (sessionId: string) => void;
  onHideRelayTask: (taskId: string) => void;
  onEndPlan: (session: Session, summary: PlanSummary) => void;
  knownSessions: Set<string>;
}) {
  return (
    <section className="px-2 pt-2">
      <div className="px-1 pb-0.5 text-[10px] tracking-wider text-muted">
        {group.name}
      </div>
      <div className="flex flex-col">
        {group.entries.map((e) => (
          <SessionBlock
            key={e.session.id}
            entry={e}
            run={runStatus[e.session.id]}
            current={e.session.id === currentId}
            onSelectSession={onSelectSession}
            onHide={onHide}
            onHideRelayTask={onHideRelayTask}
            onEndPlan={onEndPlan}
            knownSessions={knownSessions}
          />
        ))}
      </div>
    </section>
  );
}

/**
 * 一条会话 + 它派出去的外部任务。
 *
 * 外部任务是会话的「下挂活」，所以缩进挂在会话行下面，而不是单独一个
 * 「外部任务」分区；一个会话派了几条就列几条。计划这一版被清掉、或会话
 * 根本没有计划时，只显示一行会话名 + 外部任务，会话仍然点得回去。
 */
function SessionBlock({
  entry,
  run,
  current,
  onSelectSession,
  onHide,
  onHideRelayTask,
  onEndPlan,
  knownSessions,
}: {
  entry: Entry;
  run: BoardRunStatus | undefined;
  current: boolean;
  onSelectSession: (sessionId: string) => void;
  onHide: (sessionId: string) => void;
  onHideRelayTask: (taskId: string) => void;
  onEndPlan: (session: Session, summary: PlanSummary) => void;
  knownSessions: Set<string>;
}) {
  const { session, summary } = entry;
  const relay = orderedRelay(entry.relay);
  const indent = "ml-3 border-l border-line/50 pl-1";

  return (
    <div>
      {summary ? (
        <BoardRow
          session={session}
          summary={summary}
          run={run}
          current={current}
          onSelect={() => onSelectSession(session.id)}
          onHide={() => onHide(session.id)}
          onEnd={() => onEndPlan(session, summary)}
        />
      ) : (
        <div
          onClick={() => onSelectSession(session.id)}
          className={`group flex cursor-pointer items-center gap-1 rounded-md px-2 py-1.5 transition-colors ${
            current ? "bg-selected" : "hover:bg-hover"
          }`}
          data-tip="回到这条会话"
        >
          <span
            className={`min-w-0 flex-1 truncate text-[13px] text-ink ${
              current ? "font-medium" : ""
            }`}
          >
            {session.title}
          </span>
          <span className="shrink-0 rounded px-1 py-px text-[10px] leading-tight text-muted">
            外部任务
          </span>
        </div>
      )}
      {relay.length > 0 && (
        <div className={summary ? indent : "ml-3"}>
          {relay.map((t) => (
            <RelayRow
              key={t.id}
              task={t}
              knownSessions={knownSessions}
              currentId={current ? session.id : null}
              onSelectSession={onSelectSession}
              onHide={
                isRelayFinished(t.status)
                  ? () => onHideRelayTask(t.id)
                  : undefined
              }
            />
          ))}
        </div>
      )}
    </div>
  );
}

function isRelayFinished(status: string): boolean {
  return status === "completed" || status === "failed" || status === "canceled";
}

function RelayRow({
  task,
  knownSessions,
  currentId,
  onSelectSession,
  onHide,
}: {
  task: RelayTask;
  knownSessions: Set<string>;
  currentId: string | null;
  onSelectSession: (sessionId: string) => void;
  /** 已结束的行才有：从看板藏掉这一条。 */
  onHide?: () => void;
}) {
  const status = relayStatusOf(task.status);
  const backTo =
    task.parentSessionId && knownSessions.has(task.parentSessionId)
      ? task.parentSessionId
      : null;
  const detail = relayDetail(task);
  const peer = task.peer ?? task.claimedBy ?? "任意 Agent";
  const stale = relayStaleNote(task);
  // 最近在线只对没结束的任务有意义：它是「对端还会不会来接」的提示。
  const lastSeen =
    !isRelayFinished(task.status) && task.workerLastSeenAt
      ? `最近在线 ${relTime(task.workerLastSeenAt)}`
      : null;
  const base = "group flex items-start gap-1 rounded-md px-2 py-1.5";
  const cls = backTo
    ? `${base} cursor-pointer transition-colors ${
        backTo === currentId ? "bg-selected" : "hover:bg-hover"
      }`
    : `${base} opacity-90`;

  return (
    <div
      onClick={backTo ? () => onSelectSession(backTo) : undefined}
      className={cls}
      data-tip={backTo ? "回到派这条任务的会话" : "这条任务不是从当前会话派出的"}
    >
      <div className="min-w-0 flex-1">
        <div className="flex items-center gap-2">
          <span
            className={`min-w-0 flex-1 truncate text-[13px] text-ink ${
              backTo === currentId ? "font-medium" : ""
            }`}
          >
            {task.title}
          </span>
          <span
            className={`flex shrink-0 items-center gap-1 rounded px-1 py-px text-[10px] leading-tight ${status.badge}`}
          >
            <span
              className={`h-1 w-1 shrink-0 rounded-full ${status.dot}`}
              aria-hidden
            />
            {status.text}
          </span>
        </div>
        <div className="truncate text-[11px] leading-snug text-muted">
          {detail}
        </div>
        <div className="mt-0.5 flex items-center gap-2 text-[10px] text-muted">
          <span className="min-w-0 flex-1 truncate">
            对端：{peer}
            {lastSeen ? ` · ${lastSeen}` : ""}
          </span>
          {task.artifactCount > 0 && (
            <span className="shrink-0">产物 {task.artifactCount} 个</span>
          )}
          {stale && <span className="shrink-0 text-danger">{stale}</span>}
          <span className="shrink-0 tabular-nums">{relayTime(task)}</span>
        </div>
      </div>
      {isRelayFinished(task.status) && onHide && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onHide();
          }}
          className="mt-0.5 flex size-4 shrink-0 cursor-pointer items-center justify-center rounded text-muted opacity-0 transition-opacity hover:bg-selected hover:text-ink focus-visible:opacity-100 group-hover:opacity-100"
          data-tip="从看板清掉这条已结束的外部任务，记录和结果仍保留"
          aria-label="从看板清掉这条已结束的外部任务"
        >
          <XIcon className="h-3 w-3" />
        </button>
      )}
    </div>
  );
}

function relayStatusOf(status: string): {
  text: string;
  badge: string;
  dot: string;
} {
  switch (status) {
    case "queued":
      return { text: "待领取", badge: "text-muted", dot: "bg-muted" };
    case "working":
      return {
        text: "外部进行中",
        badge: "bg-accent/10 text-accent",
        dot: "animate-pulse bg-accent",
      };
    case "input_required":
      return {
        text: "等你回答",
        badge: "bg-danger/10 text-danger",
        dot: "bg-danger",
      };
    case "completed":
      return { text: "已完成", badge: "text-muted", dot: "bg-line" };
    case "failed":
      return {
        text: "失败",
        badge: "bg-danger/10 text-danger",
        dot: "bg-danger",
      };
    case "canceled":
      return { text: "已取消", badge: "text-muted", dot: "bg-line" };
    default:
      return { text: status, badge: "text-muted", dot: "bg-muted" };
  }
}

/** 第二行：最该被看见的那句。问句 > 进度 > 结果/报错 > 指令。 */
function relayDetail(t: RelayTask): string {
  if (t.status === "input_required") {
    return t.question ? `对端问：${t.question}` : "对端在等你回答";
  }
  if (t.status === "working") {
    return t.progress ?? "对端已领取，正在做";
  }
  if (t.status === "queued") {
    return t.instructions;
  }
  if (t.status === "completed") {
    return t.result ?? "已完成";
  }
  if (t.status === "failed") {
    return t.error ?? "对端报告失败";
  }
  return "已取消";
}

/**
 * 拖了一天以上还没结束的提示。只提示、不自动取消：对端可能只是走得慢，
 * 取不取消由用户决定。
 */
function relayStaleNote(t: RelayTask): string | null {
  const day = 24 * 60 * 60 * 1000;
  const since =
    t.status === "queued"
      ? t.createdAt
      : t.status === "input_required"
        ? t.updatedAt
        : 0;
  if (!since) return null;
  const days = Math.floor((Date.now() - since) / day);
  if (days < 1) return null;
  return t.status === "queued" ? `已排队 ${days} 天` : `已等回答 ${days} 天`;
}

/** 第三行右侧：没结束的看预计时间，结束的看最后一次更新。 */
function relayTime(t: RelayTask): string {
  if (!isRelayFinished(t.status) && t.etaAt) {
    if (Date.now() >= t.etaAt) return "已超预计时间";
    const d = new Date(t.etaAt);
    const hh = String(d.getHours()).padStart(2, "0");
    const mm = String(d.getMinutes()).padStart(2, "0");
    return `预计 ${hh}:${mm}`;
  }
  return relTime(t.updatedAt);
}

function BoardRow({
  session,
  summary,
  run,
  current,
  onSelect,
  onHide,
  onEnd,
}: {
  session: Session;
  summary: PlanSummary;
  run: BoardRunStatus | undefined;
  current: boolean;
  onSelect: () => void;
  onHide: () => void;
  onEnd: () => void;
}) {
  const status = statusOf(summary, run);
  const progress = progressOf(summary);

  return (
    <div
      onClick={onSelect}
      className={`group flex cursor-pointer items-start gap-1 rounded-md px-2 py-1.5 transition-colors ${
        current ? "bg-selected" : "hover:bg-hover"
      }`}
    >
      <div className="min-w-0 flex-1">
        <div className="flex items-center gap-2">
          <span
            className={`min-w-0 flex-1 truncate text-[13px] text-ink ${
              current ? "font-medium" : ""
            }`}
          >
            {session.title}
          </span>
          {/* 一条任务只有一个状态徽标，实时运行态优先于任务本身的状态。 */}
          <span
            className={`flex shrink-0 items-center gap-1 rounded px-1 py-px text-[10px] leading-tight ${status.badge}`}
          >
            <span
              className={`h-1 w-1 shrink-0 rounded-full ${status.dot}`}
              aria-hidden
            />
            {status.text}
          </span>
        </div>
        <div className="truncate text-[11px] leading-snug text-muted">
          {summary.goal}
        </div>
        <div className="mt-0.5 flex items-center gap-2 text-[10px] text-muted">
          <span className="min-w-0 flex-1 truncate">{progress}</span>
          <span className="shrink-0 tabular-nums">
            {relTime(summary.updatedAt)}
          </span>
        </div>
      </div>
      {!summary.finished && !summary.ended && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onEnd();
          }}
          className="mt-0.5 flex size-4 shrink-0 cursor-pointer items-center justify-center rounded text-muted opacity-0 transition-opacity hover:bg-selected hover:text-danger focus-visible:opacity-100 group-hover:opacity-100"
          data-tip="结束这份计划：未完成步骤记为已跳过，记录保留"
          aria-label="结束计划"
        >
          <StopIcon className="h-3 w-3" />
        </button>
      )}
      {summary.finished && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onHide();
          }}
          className="mt-0.5 flex size-4 shrink-0 cursor-pointer items-center justify-center rounded text-muted opacity-0 transition-opacity hover:bg-selected hover:text-ink focus-visible:opacity-100 group-hover:opacity-100"
          data-tip="从看板清掉已完成任务，当前任务计划仍保留在会话里"
          aria-label="从看板清掉已完成任务"
        >
          <XIcon className="h-3 w-3" />
        </button>
      )}
    </div>
  );
}

/**
 * 一条任务只画一个徽标。优先级就是用户 2026-11-22 定下的顺序：
 * 等确认 > 等你回答 > 排队中 > 生成中 > 后台运行 > 进行中 > 未开始 > 已完成。
 *
 * 已完成的条目固定显示「已完成」——它已经结束了，不再挂实时运行态。
 */
function statusOf(
  p: PlanSummary,
  run: BoardRunStatus | undefined,
): {
  text: string;
  badge: string;
  dot: string;
} {
  if (p.ended)
    return {
      text: "已结束",
      badge: "text-muted",
      dot: "bg-line",
    };
  if (p.finished)
    return {
      text: "已完成",
      badge: "text-muted",
      dot: "bg-line",
    };
  if (run === "confirm")
    return {
      text: "等确认",
      badge: "bg-danger/10 text-danger",
      dot: "bg-danger",
    };
  if (p.needsInput)
    return {
      text: "等你回答",
      badge: "bg-danger/10 text-danger",
      dot: "bg-danger",
    };
  if (run === "queued")
    return {
      text: "排队中",
      badge: "bg-line/20 text-muted",
      dot: "bg-muted",
    };
  if (run === "generating")
    return {
      text: "生成中",
      badge: "bg-accent/10 text-accent",
      dot: "animate-pulse bg-accent",
    };
  if (run === "background")
    return {
      text: "后台运行",
      badge: "bg-accent/10 text-accent",
      dot: "bg-accent",
    };
  if (p.inProgress)
    return {
      text: "进行中",
      badge: "bg-accent/10 text-accent",
      dot: "bg-accent",
    };
  return {
    text: "未开始",
    badge: "text-muted",
    dot: "bg-muted",
  };
}

function progressOf(p: PlanSummary): string {
  if (p.ended || p.finished) {
    if (p.skippedSteps > 0) {
      return `完成 ${p.doneSteps} · 跳过 ${p.skippedSteps} · 共 ${p.totalSteps} 步`;
    }
    return `${p.finishedSteps}/${p.totalSteps} 步已落定`;
  }
  const skipped = p.skippedSteps > 0 ? ` · 跳过 ${p.skippedSteps}` : "";
  if (p.currentStepIndex !== null) {
    const i = p.currentStepIndex + 1;
    return p.currentStepTitle
      ? `第 ${i}/${p.totalSteps} 步 · ${p.currentStepTitle}${skipped}`
      : `第 ${i}/${p.totalSteps} 步${skipped}`;
  }
  return `${p.finishedSteps}/${p.totalSteps} 步已落定${skipped}`;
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
