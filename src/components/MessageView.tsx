import { memo, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import {
  CheckIcon,
  ChevronDown,
  ChevronRight,
  CopyIcon,
  LocateIcon,
  RollbackIcon,
  SparkleIcon,
  UsageIcon,
} from "./icons";
import { CheckpointDialog } from "./CheckpointDialog";
import { PopMenu } from "./PopMenu";
import { Markdown } from "./Markdown";
import { NoticeEvent } from "./NoticeEvent";
import { MessageImages } from "./MessageImages";
import { MessageFiles, MessageAudioFiles } from "./MessageFiles";
import { MessageVideos } from "./MessageVideos";
import { MessageAudios } from "./MessageAudios";
import { api, errText } from "../lib/ipc";
import {
  clipForDetail,
  describeTool,
  groupLabel,
  prettyArgs,
  processSummary,
  rowTitle,
  thinkingExcerpt,
} from "../lib/toolSteps";
import {
  isPending,
  type MessageSegment,
  type OutputItem,
  type StreamItem,
  type ToolArtifact,
  type ToolRow,
  type TurnMeta,
} from "../types";

/**
 * 消息脚注里的时间（用户 2026-10-29 定的口径）：
 *
 * - 当天：`14:32`；
 * - 往前 1/2/3 个自然日：`昨天 14:32` / `前天 14:32` / `三天前 14:32`；
 * - 再早：`2026年10月20日 14:32`。
 *
 * 按**自然日**算，不是按 24 小时：早上 8 点看昨晚 23 点的消息算「昨天」，
 * 而不是「9 小时前」。日期标签后面一律带时分（用户 2026-10-29 补的要求）。
 */
function timeOf(ms: number): string {
  const d = new Date(ms);
  const now = new Date();
  const dayStart = (x: Date) =>
    new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  // 两家都归一化到本地零点再相减，跨夏令时也不会差一小时——四舍五入兜住。
  const days = Math.round((dayStart(now) - dayStart(d)) / 86_400_000);
  const hhmm = `${String(d.getHours()).padStart(2, "0")}:${String(
    d.getMinutes(),
  ).padStart(2, "0")}`;

  if (days <= 0) return hhmm;
  if (days === 1) return `昨天 ${hhmm}`;
  if (days === 2) return `前天 ${hhmm}`;
  if (days === 3) return `三天前 ${hhmm}`;
  return `${d.getFullYear()}年${d.getMonth() + 1}月${d.getDate()}日 ${hhmm}`;
}

/**
 * 会改文件、因而在动手前留了检查点的工具。
 *
 * 只用于决定「这条消息下面画不画回滚入口」——真正的有没有检查点由后端说
 * （`list_checkpoints` 按工具调用 id 查，查不到就显示「没有可以回滚的改动」）。
 * 扩展动作的名字是每个包自己定的，没法列全，所以**非 `kivai_` 开头的工具**
 * （扩展、MCP）一律给入口：多问一次后端，比漏掉一次扩展写的文件好。
 */
const MUTATING_TOOLS = new Set([
  "kivai_write_file",
  "kivai_edit_file",
  "kivai_apply_patch",
  "kivai_run_command",
  "kivai_shell",
  "kivai_skill_draft",
]);

/**
 * 名字不带 `kivai_` 前缀、但**不会留下检查点**的内置编排工具。
 *
 * 它们不是扩展/MCP，不能套用下面“非 kivai_ 开头就给回滚入口”的兜底：
 * - `list_subagents` 只读名单；
 * - `spawn_subagent` 目前不记检查点（子 Agent 的写操作还没有接回滚），
 *   给了入口点进去也是空的。等派活接上检查点后把它从这里删掉。
 */
const NO_CHECKPOINT_TOOLS = new Set(["list_subagents", "spawn_subagent"]);

/** 一次工具调用的耗时。几毫秒的写「37ms」，跑了一会儿的写「1.2s」。 */
function fmtDur(ms: number): string {
  if (ms <= 0) return "";
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
}

/** 一次调用的状态字形和颜色。 */
function glyphOf(t: ToolRow): [glyph: string, cls: string] {
  switch (t.outcome) {
    case "running":
      return ["○", "animate-pulse text-accent"];
    case "preparing":
      return ["◌", "animate-pulse text-muted"];
    case "awaiting":
      return ["◔", "animate-pulse text-accent"];
    case "ok":
      return ["✓", "text-muted"];
    case "denied":
      return ["⊘", "text-danger"];
    default:
      return ["✕", "text-danger"];
  }
}

/** 单步右边那句状态/摘要。 */
function rowNote(t: ToolRow): string {
  switch (t.outcome) {
    case "running": {
      if (t.progressNote) {
        return t.progress != null
          ? `${t.progress}% · ${t.progressNote}`
          : t.progressNote;
      }
      return "运行中…";
    }
    case "preparing":
      return "准备中…";
    case "awaiting":
      return "等你确认…";
    case "ok":
      return t.summary;
    case "denied":
      return t.summary ? `没执行：${t.summary}` : "没执行";
    default:
      return t.summary ? `失败：${t.summary}` : "失败";
  }
}

/**
 * 一次写工具调用改出的 diff。**默认折叠**：正常看完工具名和结果就走，想核对
 * 具体改了哪几行才展开。改用 `+`/`-` 着色，文件头（`---` / `+++`）和 `@@` 用
 * 弱色——它们只是定位信息，不是改动本身。
 *
 * 用原生 `<details>`，不另存一份展开状态：这块会随着消息重渲染，状态放外面反而
 * 容易和历史消息的展开/收起对不上。
 */
/** 一行 diff 是什么。**不能只看前缀**：正文里也会出现 `++` / `--`。 */
type DiffLineKind = "meta" | "file" | "hunk" | "add" | "del" | "ctx";

/**
 * 按 unified diff 的结构认行，而不是只 `startsWith("+++")`：
 * 一行新增内容如果本身就是 `+ b/foo`，渲染出来是 `+++ b/foo`，和文件头长得一样。
 * 文件头一定紧跟着 `@@`（旧路径行后面先跟新路径行），用这一点区分。
 */
function classifyDiff(lines: string[]): DiffLineKind[] {
  const kinds: DiffLineKind[] = new Array(lines.length);
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const next = lines[i + 1] ?? "";
    if (
      line.startsWith("diff --git ") ||
      line.startsWith("index ") ||
      line.startsWith("new file mode") ||
      line.startsWith("deleted file mode") ||
      line.startsWith("similarity index") ||
      line.startsWith("rename from") ||
      line.startsWith("rename to") ||
      line.startsWith("\\ No newline")
    ) {
      kinds[i] = "meta";
    } else if (
      line.startsWith("--- ") &&
      next.startsWith("+++ ") &&
      (lines[i + 2] ?? "").startsWith("@@")
    ) {
      kinds[i] = "file";
    } else if (line.startsWith("+++ ") && next.startsWith("@@")) {
      kinds[i] = "file";
    } else if (line.startsWith("@@")) {
      kinds[i] = "hunk";
    } else if (line.startsWith("+")) {
      kinds[i] = "add";
    } else if (line.startsWith("-")) {
      kinds[i] = "del";
    } else {
      kinds[i] = "ctx";
    }
  }
  return kinds;
}

/** 一次最多画多少行 diff。48 KB 的改动可能有上千行，全塞进 DOM 会拖慢整条消息。 */
const MAX_DIFF_LINES = 300;

function ToolDiff({ text }: { text: string }) {
  const lines = text.split("\n");
  // 最后一项通常是结尾的空串，不占一行。
  if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  const kinds = classifyDiff(lines);
  // 统计用**全部**行，显示才截断：折叠标题上的 +/− 要反映真实改动量。
  let added = 0;
  let removed = 0;
  for (const kind of kinds) {
    if (kind === "add") added += 1;
    else if (kind === "del") removed += 1;
  }
  const shown = Math.min(lines.length, MAX_DIFF_LINES);
  return (
    <details className="mt-1.5 rounded border border-line bg-panel">
      <summary className="cursor-pointer select-none px-1.5 py-0.5 text-[11px] text-muted hover:text-ink">
        查看改动
        <span className="ml-1.5 text-accent">+{added}</span>
        <span className="ml-1 text-danger">−{removed}</span>
      </summary>
      <pre className="max-h-60 overflow-auto px-1.5 pb-1 text-[11px] leading-[1.5]">
        {lines.slice(0, shown).map((line, i) => {
          const kind = kinds[i];
          const cls =
            kind === "file" || kind === "hunk" || kind === "meta"
              ? "text-muted"
              : kind === "add"
                ? "text-accent"
                : kind === "del"
                  ? "text-danger"
                  : "";
          return (
            <div key={i} className={cls}>
              {line || " "}
            </div>
          );
        })}
        {lines.length > shown && (
          <div className="text-muted">
            ……（diff 太长，只显示前 {MAX_DIFF_LINES} 行，还有 {lines.length - shown} 行没显示）
          </div>
        )}
      </pre>
    </details>
  );
}

type LoadedOutput = { output: string; truncated: boolean; evicted: boolean };

/** 单步展开后的详情：参数、完整输出/错误/拒绝原因、diff。 */
function ToolStepDetail({ tool, messageId }: { tool: ToolRow; messageId: string | null }) {
  const [remote, setRemote] = useState<LoadedOutput | "loading" | "missing" | "error" | null>(
    null,
  );
  const liveOutput = typeof tool.output === "string" ? tool.output : undefined;

  useEffect(() => {
    if (!messageId || liveOutput !== undefined) return;
    let alive = true;
    setRemote("loading");
    void api
      .getToolOutput(messageId, tool.id)
      .then((res) => {
        if (alive) setRemote(res ?? "missing");
      })
      .catch(() => {
        if (alive) setRemote("error");
      });
    return () => {
      alive = false;
    };
  }, [messageId, tool.id, liveOutput]);

  const argsText = prettyArgs(tool.arguments);
  const argsClip = clipForDetail(argsText);
  const liveStatus =
    tool.outcome === "preparing" ||
    tool.outcome === "running" ||
    tool.outcome === "awaiting";

  let resultText: string | null = null;
  let truncated = false;
  let note: string | null = null;
  if (liveOutput !== undefined) {
    resultText = liveOutput;
    truncated = !!tool.outputTruncated;
  } else if (liveStatus) {
    note =
      tool.outcome === "awaiting"
        ? "等确认后执行，完整输出会显示在这里。"
        : "这一步还没结束，结果出来后可以在这里查看完整输出。";
  } else if (!messageId) {
    resultText = tool.summary;
    if (tool.outcome !== "denied") {
      note = "这次调用没有附带完整输出，先显示摘要。";
    }
  } else if (remote === "loading" || remote === null) {
    note = "正在读取完整输出…";
  } else if (typeof remote === "object") {
    if (remote.evicted) {
      resultText = tool.summary;
      note = "原始输出已清理，先显示摘要。";
    } else {
      resultText = remote.output;
      truncated = remote.truncated;
    }
  } else if (remote === "missing") {
    resultText = tool.summary;
    note = "这条调用只保存了摘要，完整输出没有存下来。";
  } else {
    resultText = tool.summary;
    note = "完整输出读取失败，先显示摘要。";
  }

  const resultClip = resultText !== null ? clipForDetail(resultText) : null;
  const resultLabel =
    tool.outcome === "denied"
      ? "拒绝原因"
      : tool.outcome === "failed"
        ? "错误输出"
        : "完整输出";
  const notes = [
    note,
    truncated ? "输出超过 256 KB，界面只保留了前 256 KB。" : "",
    resultClip?.clipped ? "输出较长，这里只显示前 2 万字符。" : "",
  ].filter(Boolean);

  return (
    <div className="mt-1 mb-1.5 border-l-2 border-line/70 py-0.5 pl-3 text-[11.5px]">
      <div className="text-[11px] text-muted">参数</div>
      <pre className="mt-0.5 max-h-48 selectable overflow-auto whitespace-pre-wrap break-words rounded border border-line/70 bg-tool px-1.5 py-1 font-mono text-[11px] leading-[1.5]">
        {argsClip.text}
      </pre>
      {argsClip.clipped && (
        <div className="mt-0.5 text-[11px] text-muted">参数较长，这里只显示前 2 万字符。</div>
      )}

      <div className="mt-2 text-[11px] text-muted">{resultLabel}</div>
      {resultClip !== null ? (
        <pre className="mt-0.5 max-h-64 selectable overflow-auto whitespace-pre-wrap break-words rounded border border-line/70 bg-tool px-1.5 py-1 font-mono text-[11px] leading-[1.5]">
          {resultClip.text || "（没有输出）"}
        </pre>
      ) : null}
      {notes.map((text) => (
        <div key={text} className="mt-1 text-[11px] text-muted">
          {text}
        </div>
      ))}
      {tool.diff && <ToolDiff text={tool.diff} />}
    </div>
  );
}

/**
 * 工具行定位图标的路径。
 *
 * 媒体工具用自己的 `artifact`；登记产出的调用用后端挂在轨迹上的 `outputPath`。
 * 老消息没有 `outputPath`：按 `kivai_output` 的参数路径在本条消息的产出记录里找
 * 唯一匹配的那条，找不到/有歧义就不给图标（宁可空着，也不要指错文件）。
 */
function locateOf(
  tool: ToolRow,
  outputs?: OutputItem[],
): { path: string; media: boolean } | null {
  if (tool.artifact) return { path: tool.artifact.path, media: true };
  if (tool.outputPath) return { path: tool.outputPath, media: false };
  if (tool.name !== "kivai_output" || tool.outcome !== "ok" || !outputs?.length) return null;
  let raw = "";
  try {
    const parsed = JSON.parse(tool.arguments) as { path?: unknown } | null;
    raw = typeof parsed?.path === "string" ? parsed.path : "";
  } catch {
    return null;
  }
  const norm = (p: string) => p.replace(/\\/g, "/").replace(/^\.\//, "").replace(/\/+$/, "").toLowerCase();
  const target = norm(raw);
  if (!target) return null;
  const rel = target.replace(/^\/+/, "");
  const hits = outputs.filter((o) => {
    const candidate = norm(o.path);
    return candidate === target || candidate.endsWith(`/${rel}`);
  });
  return hits.length === 1 ? { path: hits[0].path, media: false } : null;
}

/** 定位失败气泡的锚点：定位图标中心点的视口坐标，气泡显示在它正上方。 */
type LocateAnchor = { x: number; y: number };

/** 时间线里的单个工具步骤。默认只占一行，点开才看详情。 */
function ToolStepRow({
  tool,
  messageId,
  outputs,
  onLocateError,
}: {
  tool: ToolRow;
  messageId: string | null;
  outputs?: OutputItem[];
  onLocateError: (text: string, anchor: LocateAnchor) => void;
}) {
  const [open, setOpen] = useState(false);
  const info = describeTool(tool);
  const [glyph, cls] = glyphOf(tool);
  const note = rowNote(tool);
  const locate = locateOf(tool, outputs);
  const live =
    tool.outcome === "running" ||
    tool.outcome === "preparing" ||
    tool.outcome === "awaiting";

  return (
    <div>
      <div className="flex min-w-0 items-center gap-1.5 py-0.5">
        <button
          type="button"
          onClick={() => setOpen(!open)}
          aria-expanded={open}
          className="flex min-w-0 flex-1 cursor-pointer items-center gap-1.5 text-left hover:text-ink"
          data-tip={open ? "收起这一步的详情" : "点开看这一步的参数、完整输出和改动"}
        >
          <span className={`w-3 shrink-0 text-center ${cls}`} aria-hidden>
            {glyph}
          </span>
          <span className="min-w-0 max-w-[70%] shrink truncate text-ink" data-tip={info.label}>
            {rowTitle(tool)}
          </span>
          {live && (
            <span className="animate-pulse text-accent" aria-hidden>
              ▊
            </span>
          )}
          <span className={`min-w-0 flex-1 truncate text-right text-[11px] ${cls}`} data-tip={note}>
            {note}
          </span>
        </button>
        {locate && (
          <button
            type="button"
            aria-label="定位文件位置"
            data-tip="定位文件位置"
            onClick={(ev) => {
              // 和媒体类定位图标同一套行为：文件不在/改名时由后端给出同一条提示，
              // 界面统一把气泡显示在这个图标正上方。
              const rect = ev.currentTarget.getBoundingClientRect();
              const anchor = { x: rect.left + rect.width / 2, y: rect.top };
              const request = locate.media
                ? api.revealMedia(locate.path)
                : api.revealOutputPath(locate.path);
              void request.catch((e) => {
                onLocateError(errText(e), anchor);
              });
            }}
            className="shrink-0 cursor-pointer self-center text-muted hover:text-accent"
          >
            <LocateIcon className="h-3 w-3" />
          </button>
        )}
        <span className="w-10 shrink-0 text-right text-[11px] text-muted">
          {fmtDur(tool.durationMs)}
        </span>
      </div>
      {open && <ToolStepDetail tool={tool} messageId={messageId} />}
    </div>
  );
}

/** 连续同一类调用的合并组。默认只占一行，点开才逐条列出。 */
function ToolGroupRow({
  category,
  steps,
  messageId,
  outputs,
  onLocateError,
}: {
  category: string;
  steps: ToolRow[];
  messageId: string | null;
  outputs?: OutputItem[];
  onLocateError: (text: string, anchor: LocateAnchor) => void;
}) {
  const [open, setOpen] = useState(false);
  const totalMs = steps.reduce((n, t) => n + t.durationMs, 0);
  const failed = steps.filter((t) => t.outcome === "failed").length;
  const denied = steps.filter((t) => t.outcome === "denied").length;
  const awaiting = steps.find((t) => t.outcome === "awaiting");
  const running = steps.find((t) => t.outcome === "running");
  const preparing = steps.find((t) => t.outcome === "preparing");

  const [glyph, cls] = awaiting
    ? ["◔", "animate-pulse text-accent"]
    : running
      ? ["○", "animate-pulse text-accent"]
      : preparing
        ? ["◌", "animate-pulse text-muted"]
        : failed > 0
          ? ["✕", "text-danger"]
          : denied > 0
            ? ["⊘", "text-danger"]
            : ["✓", "text-muted"];

  let note = "";
  if (awaiting) note = "等你确认…";
  else if (running) {
    const info = describeTool(running);
    note = running.progressNote
      ? running.progress != null
        ? `${running.progress}% · ${running.progressNote}`
        : running.progressNote
      : info.liveLabel;
  } else if (preparing) note = "准备中…";
  else {
    const parts: string[] = [];
    if (failed > 0) parts.push(`失败 ${failed}`);
    if (denied > 0) parts.push(`被拒 ${denied}`);
    note = parts.join(" · ");
  }

  const info = describeTool(steps[0]);
  const groupedTitle = groupLabel(category, steps.length, info.toolName);
  const moved = /^(.+?)了(?:\s*(.+))?$/.exec(groupedTitle);
  const title = moved ? (moved[2] ? `${moved[1]} · ${moved[2]}` : moved[1]) : groupedTitle;
  const live = !!(awaiting || running || preparing);

  return (
    <div>
      <div className="flex min-w-0 items-center gap-1.5 py-0.5">
        <button
          type="button"
          onClick={() => setOpen(!open)}
          aria-expanded={open}
          className="flex min-w-0 flex-1 cursor-pointer items-center gap-1.5 text-left hover:text-ink"
          data-tip={open ? "收起这一组调用" : "点开看这一组里的每次调用"}
        >
          {open ? (
            <ChevronDown className="h-3 w-3 shrink-0" />
          ) : (
            <ChevronRight className="h-3 w-3 shrink-0" />
          )}
          <span className={`w-3 shrink-0 text-center ${cls}`} aria-hidden>
            {glyph}
          </span>
          <span className="min-w-0 max-w-[70%] shrink truncate text-ink" data-tip={title}>
            {title}
          </span>
          {live && (
            <span className="animate-pulse text-accent" aria-hidden>
              ▊
            </span>
          )}
          <span className={`min-w-0 flex-1 truncate text-right text-[11px] ${cls}`} data-tip={note}>
            {note}
          </span>
        </button>
        <span className="w-10 shrink-0 text-right text-[11px] text-muted">
          {fmtDur(totalMs)}
        </span>
      </div>
      {open && (
        <div className="mt-0.5 mb-1 ml-2 border-l border-line/70 pl-2">
          {steps.map((step) => (
            <ToolStepRow
              key={step.id}
              tool={step}
              messageId={messageId}
              outputs={outputs}
              onLocateError={onLocateError}
            />
          ))}
        </div>
      )}
    </div>
  );
}

type TimelineItem =
  | { kind: "thinking"; key: string; text: string; live: boolean }
  | { kind: "group"; key: string; category: string; steps: ToolRow[] };

/**
 * 把一轮里的思考和工具按真实发生顺序排成一条时间线，并把连续同类调用合并成组。
 * 老消息没有 segments 时退回「思考在前、工具在后」的旧顺序。
 */
function buildTimeline(
  thinking: string,
  tools: ToolRow[],
  segments: MessageSegment[] | null | undefined,
  streaming: boolean,
): TimelineItem[] {
  type Raw =
    | { kind: "thinking"; key: string; text: string; live: boolean }
    | { kind: "tool"; key: string; tool: ToolRow };
  const raw: Raw[] = [];
  const usingSegments = !!segments && segments.length > 0;
  if (usingSegments && segments) {
    const byId = new Map(tools.map((t) => [t.id, t]));
    const seen = new Set<string>();
    let thinkIndex = 0;
    const lastIndex = segments.length - 1;
    segments.forEach((seg, index) => {
      if (seg.kind === "thinking") {
        const key = `t-${thinkIndex++}`;
        if (seg.text.trim()) {
          raw.push({
            kind: "thinking",
            key,
            text: seg.text,
            live: streaming && index === lastIndex,
          });
        }
      } else if (seg.kind === "tool") {
        const t = byId.get(seg.id);
        if (t && !seen.has(t.id)) {
          seen.add(t.id);
          raw.push({ kind: "tool", key: `tool-${t.id}`, tool: t });
        }
      }
    });
    // 兜底：没有出现在 segments 里的工具（老数据/事件顺序异常）补在末尾，别漏显示。
    for (const t of tools) {
      if (!seen.has(t.id)) raw.push({ kind: "tool", key: `tool-${t.id}`, tool: t });
    }
  } else {
    if (thinking.trim()) {
      raw.push({
        kind: "thinking",
        key: "t-0",
        text: thinking,
        live: streaming && tools.length === 0,
      });
    }
    for (const t of tools) raw.push({ kind: "tool", key: `tool-${t.id}`, tool: t });
  }

  const timeline: TimelineItem[] = [];
  for (const item of raw) {
    if (item.kind === "thinking") {
      timeline.push(item);
      continue;
    }
    const category = describeTool(item.tool).category;
    const last = timeline[timeline.length - 1];
    if (last && last.kind === "group" && last.category === category) {
      last.steps.push(item.tool);
    } else {
      timeline.push({
        kind: "group",
        key: `g-${item.key}`,
        category,
        steps: [item.tool],
      });
    }
  }
  return timeline;
}

/** 头部「用时」：按参考图写成「2分57秒」「12秒」。 */
function fmtElapsed(ms: number): string {
  const total = Math.max(1, Math.round(ms / 1000));
  if (total >= 3600) {
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const sec = total % 60;
    return `${h}小时${m}分${sec}秒`;
  }
  if (total >= 60) {
    const m = Math.floor(total / 60);
    const sec = total % 60;
    return sec > 0 ? `${m}分${sec}秒` : `${m}分钟`;
  }
  return `${total}秒`;
}

/**
 * 运行中过程头的文案：状态文字后面跟「，用时 X」，省略号放到用时后面
 * （和完成后的「已完成，用时 X」同一个格式）。
 */
function liveHeadText(label: string, elapsedMs: number | null): string {
  const base = label.replace(/…+$/, "");
  const used = elapsedMs != null ? `，用时 ${fmtElapsed(elapsedMs)}` : "";
  return `${base}${used}…`;
}

/** 过程运行期间每秒刷新一次的耗时；没在跑或没有开始时间时返回 null。 */
function useLiveElapsed(
  startedAt: number | null | undefined,
  active: boolean,
): number | null {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active || startedAt == null) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [active, startedAt]);
  return active && startedAt != null ? Math.max(0, now - startedAt) : null;
}

/** 汇总行左侧的展开/收起图标：收起时是 `>_`，悬停换成向下箭头；展开是向上箭头。 */
function SummaryChevron({ open }: { open: boolean }) {
  return (
    <span className="relative flex h-3 w-3.5 shrink-0 items-center">
      {open ? (
        <ChevronDown className="h-3 w-3 rotate-180" />
      ) : (
        <>
          <span className="flex items-start group-hover/summary:hidden">
            <ChevronRight className="h-3 w-3 shrink-0" />
            <span
              className="ml-[1px] mt-[9px] h-[1.5px] w-[5px] shrink-0 bg-current"
              aria-hidden
            />
          </span>
          <ChevronDown className="hidden h-3 w-3 group-hover/summary:block" />
        </>
      )}
    </span>
  );
}

/** 刚开始、还没有过程内容时的占位头；同样从这一轮开始动态计时。 */
function EmptyHintHead({ hint, startedAt }: { hint: string; startedAt: number | null }) {
  const elapsed = useLiveElapsed(startedAt, startedAt != null);
  return (
    <div className="mb-1.5">
      <div className="flex w-full items-center gap-1.5 text-[12px] text-muted">
        <span className="min-w-0 truncate text-ink">
          {liveHeadText(hint, elapsed)}
        </span>
        <span className="animate-pulse text-accent" aria-hidden>
          ▊
        </span>
      </div>
      <div className="mt-1 kivai-rule" />
    </div>
  );
}

/**
 * 头部/汇总行用的错误摘要。`full` 表示摘要本身就已经是全部报错内容
 * （没有归并、没有截断），此时不用再给用户展开详情。
 */
function errorHeadline(raw: string): { text: string; full: boolean } {
  const s = raw.replace(/\s+/g, " ").trim();
  if (!s) return { text: "", full: true };
  const code = /返回了? HTTP (\d{3})/.exec(s);
  const text = code
    ? `服务商返回 HTTP ${code[1]}`
    : s.length > 72
      ? `${s.slice(0, 72)}…`
      : s;
  return { text, full: text === s };
}

/** 无过程报错汇总行左侧的红色圆点（大小和助手回复前的 `●` 接近）。 */
function ErrorDot() {
  return (
    <span
      className="h-1.5 w-1.5 shrink-0 translate-y-px rounded-full bg-danger"
      aria-hidden
    />
  );
}

/**
 * 旧版本会在「这个模型不能聊天」的报错后面缀一句指路（设为图像/视频模型、换对话模型）。
 * 新报错不再拼这些；老消息里已经落库的，显示时按固定开头整段剥掉。
 */
const LEGACY_MODEL_HINTS = [
  /^这个模型看起来不是对话模型——可以把它设为(?:图像|视频)模型/,
  /^这个模型没能完成对话。如果它其实是图像模型或视频模型/,
];

function stripLegacyModelHint(raw: string): string {
  return raw
    .split(/\n{2,}/)
    .filter((part) => !LEGACY_MODEL_HINTS.some((re) => re.test(part.trim())))
    .join("\n\n");
}

/** 失败原因：直接放服务商原始报错，字号/行距和过程汇总行一致，整段红字、可选中。 */
function FailureRow({ text, className = "" }: { text: string; className?: string }) {
  return (
    <div
      className={`selectable whitespace-pre-wrap break-words text-[12px] leading-[1.7] text-danger ${className}`}
    >
      {text}
    </div>
  );
}

/**
 * 定位失败的短暂气泡：显示在刚点过的定位图标正上方（水平居中于图标，
 * 底边留一点空隙）；靠边时水平方向夹在视口内，别被裁掉。
 * 只展示、不拦截点击，也没有关闭按钮，定时器和动画同为 2.2s 自动消失。
 */
function LocateTip({ text, anchor }: { text: string; anchor: LocateAnchor }) {
  const ref = useRef<HTMLDivElement>(null);
  const [left, setLeft] = useState(anchor.x);
  useLayoutEffect(() => {
    const half = (ref.current?.offsetWidth ?? 0) / 2;
    const margin = 8;
    setLeft(
      Math.min(Math.max(anchor.x, half + margin), window.innerWidth - half - margin),
    );
  }, [anchor.x, text]);
  return (
    <div
      className="pointer-events-none fixed z-[70]"
      style={{ left, top: anchor.y - 6, transform: "translate(-50%, -100%)" }}
    >
      <div
        ref={ref}
        className="locate-tip max-w-[min(420px,80vw)] rounded-lg border border-line bg-panel px-4 py-2.5 text-center text-[13px] text-ink shadow-2xl"
      >
        {text}
      </div>
    </div>
  );
}

/**
 * 一整轮的过程容器：头部状态 + 分隔线 + 可展开的时间线。
 *
 * 视觉照 `dshgc.png`：没有卡片边框和底色，展开内容直接排在消息画布上；
 * 思考和工具仍按真实顺序穿插，连续同类工具合并成组。
 */
function ProcessBlock({
  thinking,
  tools,
  segments,
  streaming,
  stopping,
  messageId,
  outputs,
  turnMeta,
  elapsedMs,
  startedAt,
  liveRounds,
}: {
  thinking: string;
  tools: ToolRow[];
  segments: MessageSegment[] | null | undefined;
  streaming: boolean;
  stopping?: boolean;
  messageId: string | null;
  outputs?: OutputItem[];
  turnMeta?: TurnMeta | null;
  elapsedMs?: number | null;
  /** 这一轮在前端开始的时间（正在生成的那条消息的 createdAt），用于动态计时。 */
  startedAt?: number | null;
  /**
   * 正在生成这一轮的实时轮次（首轮也算 1）。
   * 完成后的消息从 `turnMeta.rounds` 里读，老消息没有就不显示。
   */
  liveRounds?: number | null;
}) {
  const [open, setOpen] = useState(false);
  // 过程展开后的汇总行是第二层折叠组：默认收起，只露汇总句；点开才看明细。
  const [openSummary, setOpenSummary] = useState(false);
  const [openThinking, setOpenThinking] = useState<Record<string, boolean>>({});
  const [revealTip, setRevealTip] = useState<{
    id: number;
    text: string;
    anchor: LocateAnchor;
  } | null>(null);
  useEffect(() => {
    if (!revealTip) return;
    const timer = window.setTimeout(() => setRevealTip(null), 2200);
    return () => window.clearTimeout(timer);
  }, [revealTip]);

  const timeline = buildTimeline(thinking, tools, segments, streaming);
  const activeTool =
    tools.find((t) => t.outcome === "awaiting") ??
    tools.find((t) => t.outcome === "running") ??
    tools.find((t) => t.outcome === "preparing");
  const lastSeg = segments && segments.length > 0 ? segments[segments.length - 1] : null;
  const thinkingLive =
    streaming &&
    !activeTool &&
    (lastSeg ? lastSeg.kind === "thinking" : tools.length === 0 && thinking.length > 0);

  let liveHead = "";
  if (activeTool) {
    const info = describeTool(activeTool);
    if (activeTool.outcome === "awaiting") {
      liveHead = `等你确认 · ${info.plain}`;
    } else if (activeTool.outcome === "running") {
      let extra = "";
      if (activeTool.progress != null || activeTool.progressNote) {
        extra = ` · ${[
          activeTool.progress != null ? `${activeTool.progress}%` : "",
          activeTool.progressNote ?? "",
        ]
          .filter(Boolean)
          .join(" · ")}`;
      }
      liveHead = `${info.liveLabel}${extra}`;
    } else {
      liveHead = `正在准备 · ${info.plain}…`;
    }
  } else if (thinkingLive) {
    liveHead = "正在思考…";
  }
  const live = streaming && !stopping;
  const status = turnMeta?.status ?? "done";
  const failed = !live && status === "failed";
  const stopped = !live && status === "stopped";
  const rawError = stripLegacyModelHint(turnMeta?.error ?? "").trim();
  const summary = processSummary(tools);
  // 汇总行末尾：「N 次工具调用 · M 轮」（联网调用也算在工具调用里）；
  // 第 1 轮省略轮次。运行中用实时轮次和已出现的调用数，完成后用落库的
  // `turnMeta.rounds`；老消息没有轮次记录，整段不显示。
  const rounds = liveRounds ?? turnMeta?.rounds ?? null;
  const counts =
    summary && rounds != null
      ? ` · ${tools.length} 次工具调用${rounds > 1 ? ` · ${rounds} 轮` : ""}`
      : "";
  const hasTimeline = timeline.length > 0;
  const hasError = failed && rawError.length > 0;
  const headline = hasError ? errorHeadline(rawError) : null;
  const brief = headline?.text ?? "";
  const briefFull = headline?.full ?? false;
  // 已停止和报错的消息不能收起过程头，过程内容强制展开；里面的汇总行仍默认收起。
  const pinnedOpen = failed || stopped;
  const expanded = pinnedOpen || open;
  const liveElapsed = useLiveElapsed(startedAt, live || !!stopping);
  const shownElapsed = live || stopping ? liveElapsed ?? elapsedMs : elapsedMs;
  const hasBody = hasTimeline || hasError;

  // 刚开始跑、还没有任何过程内容：交给外面的「正在思考…」占位行，别先画一条空过程头。
  if (streaming && !stopping && timeline.length === 0 && !activeTool && !thinkingLive) {
    return null;
  }

  let head = "";
  if (stopping) {
    head = liveHeadText("正在停止", shownElapsed ?? null);
  } else if (live) {
    head = liveHeadText(liveHead || "正在生成", shownElapsed ?? null);
  } else if (failed) {
    head = "处理失败";
  } else if (stopped) {
    head = "已停止";
  } else {
    const used = elapsedMs != null && elapsedMs > 0 ? `，用时 ${fmtElapsed(elapsedMs)}` : "";
    head = `已完成${used}`;
  }

  const headInner = (
    <>
      <span
        className={`min-w-0 truncate ${
          failed ? "text-danger" : live || stopping ? "text-ink" : ""
        }`}
      >
        {head}
      </span>
      {(live || streaming) && (
        <span className="animate-pulse text-accent" aria-hidden>
          ▊
        </span>
      )}
      {hasBody &&
        !pinnedOpen &&
        (expanded ? (
          <ChevronDown className="h-3 w-3 shrink-0" />
        ) : (
          <ChevronRight className="h-3 w-3 shrink-0" />
        ))}
    </>
  );

  return (
    <div className="mb-1.5">
      {hasBody && !pinnedOpen ? (
        <button
          type="button"
          onClick={() => {
            // 外层收起时汇总行、已展开的思考一并收起，和工具行一样不保留展开状态。
            setOpenSummary(false);
            setOpenThinking({});
            setOpen(!open);
          }}
          aria-expanded={open}
          className="flex w-full cursor-pointer items-center gap-1.5 text-left text-[12px] text-muted hover:text-ink"
          data-tip="这一轮的过程。点开按时间顺序看思考和每一步工具；单步还能展开看参数、完整输出和改动。"
        >
          {headInner}
        </button>
      ) : (
        <div className="flex w-full items-center gap-1.5 text-left text-[12px] text-muted">
          {headInner}
        </div>
      )}
      <div className="mt-1 kivai-rule" />

      {expanded && hasBody && (
        <div className="mt-1.5 mb-1.5 pr-1 pl-3 text-[12px]">
          {summary && (
            <button
              type="button"
              onClick={() => {
                setOpenThinking({});
                setOpenSummary(!openSummary);
              }}
              aria-expanded={openSummary}
              className="group/summary mb-1 flex w-full cursor-pointer items-center gap-1.5 text-left text-muted hover:text-ink"
              data-tip={openSummary ? "收起这一轮的具体过程" : "展开这一轮的具体过程"}
            >
              {/* 固定宽度图标位：收起时是参考图那种 `>_`，悬停换成向下箭头藏掉小横杠，
                  展开是向上箭头——切换时后面的汇总文字不跟着左右跳。 */}
              <SummaryChevron open={openSummary} />
              <span className="min-w-0 flex-1 truncate">{summary}{counts}</span>
              {hasError && brief && (
                <span
                  className="max-w-[55%] shrink-0 truncate text-danger"
                  data-tip={rawError}
                >
                  · {brief}
                </span>
              )}
            </button>
          )}
          {hasError && !summary && (
            briefFull ? (
              <div className="mb-1 flex w-full items-center gap-1.5 text-left text-danger">
                <ErrorDot />
                <span className="selectable min-w-0 flex-1 truncate">{brief}</span>
              </div>
            ) : (
              <button
                type="button"
                onClick={() => {
                  setOpenThinking({});
                  setOpenSummary(!openSummary);
                }}
                aria-expanded={openSummary}
                className="mb-1 flex w-full cursor-pointer items-center gap-1.5 text-left text-danger"
                data-tip={openSummary ? "收起报错详情" : "展开报错详情"}
              >
                <ErrorDot />
                <span className="min-w-0 flex-1 truncate">
                  {brief.endsWith("…") ? brief : `${brief}…`}
                </span>
              </button>
            )
          )}
          {(summary || (hasError && !briefFull) ? openSummary : true) && (
            <div className="max-h-[420px] overflow-x-hidden overflow-y-auto">
            <>
            {timeline.map((item) =>
            item.kind === "thinking" ? (
              <div key={item.key} className="py-0.5">
                <button
                  type="button"
                  onClick={() =>
                    setOpenThinking((prev) => ({
                      ...prev,
                      [item.key]: !prev[item.key],
                    }))
                  }
                  aria-expanded={!!openThinking[item.key]}
                  className="flex min-w-0 w-full cursor-pointer items-center gap-1.5 py-0.5 text-left text-[12px] text-muted hover:text-ink"
                  data-tip={openThinking[item.key] ? "收起这段思考" : "点开看这段思考的原文"}
                >
                  {openThinking[item.key] && <ChevronDown className="h-3 w-3 shrink-0" />}
                  <SparkleIcon className="h-3 w-3 shrink-0 text-muted" />
                  <span className="min-w-0 flex-1 truncate">
                    {item.live
                      ? `思考 · ${thinkingExcerpt(item.text) || "…"}`
                      : `思考 · ${thinkingExcerpt(item.text)}`}
                  </span>
                  {item.live && (
                    <span className="animate-pulse text-accent" aria-hidden>
                      ▊
                    </span>
                  )}
                </button>
                {openThinking[item.key] && (
                  <div className="mt-1 mb-1.5 max-h-72 selectable overflow-x-hidden overflow-y-auto whitespace-pre-wrap break-words border-l-2 border-line/70 py-0.5 pl-3 text-[12px] leading-relaxed text-muted">
                    {item.text}
                  </div>
                )}
              </div>
            ) : item.steps.length === 1 ? (
              <ToolStepRow
                key={item.key}
                tool={item.steps[0]}
                messageId={messageId}
                outputs={outputs}
                onLocateError={(text, anchor) =>
                  setRevealTip({ id: Date.now(), text, anchor })
                }
              />
            ) : (
              <ToolGroupRow
                key={item.key}
                category={item.category}
                steps={item.steps}
                messageId={messageId}
                outputs={outputs}
                onLocateError={(text, anchor) =>
                  setRevealTip({ id: Date.now(), text, anchor })
                }
              />
            ),
            )}
            {hasError && (summary || !briefFull) && (
              <FailureRow className="mt-1.5" text={rawError} />
            )}
            </>
            </div>
          )}
        </div>
      )}

      {revealTip &&
        createPortal(
          <LocateTip
            key={revealTip.id}
            text={revealTip.text}
            anchor={revealTip.anchor}
          />,
          document.body,
        )}
    </div>
  );
}

/**
 * 旧版本留下的系统通知消息：新版本失败/停止已并入过程头（turnMeta），
 * 这里仅为了老库兼容保留。失败型老通知也按新失败样式显示，过程头可收起、默认收起：
 * 左侧消息标记位置是红色 `!`，过程头只写红色 `处理失败`，展开后才看剥掉旧提示后的原始报错。
 */
function LegacyNotice({ content, details }: { content: string; details: string }) {
  const [open, setOpen] = useState(false);
  const rawDetails = details.trim();
  const failed = rawDetails.length > 0;
  const errorText = stripLegacyModelHint(rawDetails).trim();

  if (!failed) {
    return (
      <div
        className="kivai-msg-row group relative flex gap-2.5 px-5 py-3"
        data-role="notice"
      >
        <span
          className="kivai-msg-marker w-3 shrink-0 select-none pt-[3px] font-bold leading-relaxed text-muted"
          aria-hidden
        >
          !
        </span>
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5 text-[12px] text-muted">
            <span>提示</span>
            <span className="min-w-0 truncate">{content}</span>
          </div>
          <div className="mt-1 kivai-rule" />
        </div>
      </div>
    );
  }

  return (
    <div
      className="kivai-msg-row group relative flex gap-2.5 px-5 py-3"
      data-role="notice"
    >
      <span
        className="kivai-msg-marker w-3 shrink-0 select-none pt-[3px] font-bold leading-relaxed text-danger"
        aria-hidden
      >
        !
      </span>
      <div className="min-w-0 flex-1">
        <button
          type="button"
          onClick={() => setOpen(!open)}
          aria-expanded={open}
          className="flex w-full cursor-pointer items-center gap-1.5 text-left text-[12px] text-danger"
          data-tip={open ? "收起失败原因" : "点开看失败原因"}
        >
          <span>处理失败</span>
          {open ? (
            <ChevronDown className="h-3 w-3 shrink-0" />
          ) : (
            <ChevronRight className="h-3 w-3 shrink-0" />
          )}
        </button>
        <div className="mt-1 kivai-rule" />
        {open && (
          <div className="mt-1.5">
            <FailureRow text={errorText} />
          </div>
        )}
      </div>
    </div>
  );
}

function fmtSpeed(n: number | null): string | null {
  if (n == null || !isFinite(n) || n <= 0) return null;
  return n >= 10 ? `${n.toFixed(1)} tok/s` : `${n.toFixed(2)} tok/s`;
}

/** 脚注胶囊上的短数量：`30.9K`、`1.2M`，一千以下原样。 */
function fmtTokShort(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(1)}K`;
  return String(n);
}

/** 浮窗标题里的完整数量：`30,870`。 */
function fmtTokFull(n: number): string {
  return n.toLocaleString("en-US");
}

/**
 * 消息脚注的「用量」胶囊。
 *
 * 服务商、模型、token 和缓存全部收进这一颗图标：脚注上只留
 * 「用量 30.9K tok」，点开才是分项。交互和「会话统计」一致——点外面收起，
 * 右上角 × 也能关。
 *
 * 标题里的「本轮用量」= 输入 + 输出。缺字段显示「—」而不是 0：0 是
 * 「量过，确实没有」，缺是「这次没报」，两者不能混（会话统计同口径）。
 */
/** 用量浮层的基准宽度（和原来的 `w-64` 一致）与离消息流左右边缘的最小空隙。 */
const USAGE_MENU_W = 256;
const USAGE_MENU_EDGE = 8;

/** 最近的可滚动祖先（消息流）：浮层超出它就会被裁掉。 */
function scrollBoxOf(el: HTMLElement): HTMLElement | null {
  let box = el.parentElement;
  while (box) {
    const oy = getComputedStyle(box).overflowY;
    if (oy === "auto" || oy === "scroll") return box;
    box = box.parentElement;
  }
  return null;
}

function UsageMenu({
  endpointLabel,
  modelText,
  totalTokens,
  cacheHitRate,
  uncachedInput,
  cacheMissExpected,
  cacheRead,
  cacheWrite,
  outputTokens,
  reasoningTokens,
  onOpenChange,
}: {
  endpointLabel: string | null;
  modelText: string | null;
  totalTokens: number | null;
  cacheHitRate: number | null;
  uncachedInput: number | null;
  /** 这次漏命中是回放改写（预览/整对丢/冷清理）引起的，属预期。 */
  cacheMissExpected: boolean;
  cacheRead: number | null;
  cacheWrite: number | null;
  outputTokens: number | null;
  reasoningTokens: number | null;
  /** 浮窗开着时脚注要常显（悬停消失后不能把浮窗一起藏掉）。 */
  onOpenChange: (open: boolean) => void;
}) {
  const [open, setOpen] = useState(false);
  // 向上弹会被消息流顶边裁掉；重开时量一次空间，决定往上还是往下。
  const [below, setBelow] = useState(false);
  // 浮窗窄时，按「和按钮左对齐、宽 256px」摆会伸出消息流右边被裁掉：
  // 打开时按消息流的左右边界夹一次位置，右边放不下就往左挪，再窄就收窄
  // （用户 2026-12-21 定，主窗口宽度足够时算出来仍是原来的位置）。
  const [place, setPlace] = useState({ left: 0, width: USAGE_MENU_W });
  const rootRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    if (!open) return;
    function placeMenu() {
      const el = rootRef.current;
      if (!el) return;
      const box = scrollBoxOf(el);
      const boxRect = box?.getBoundingClientRect();
      const bounds = boxRect
        ? { left: boxRect.left, right: boxRect.left + box!.clientWidth }
        : { left: 0, right: window.innerWidth };
      const rect = el.getBoundingClientRect();
      const width = Math.min(
        USAGE_MENU_W,
        Math.max(120, bounds.right - bounds.left - USAGE_MENU_EDGE * 2),
      );
      let left = rect.left;
      if (left + width > bounds.right - USAGE_MENU_EDGE) {
        left = bounds.right - USAGE_MENU_EDGE - width;
      }
      if (left < bounds.left + USAGE_MENU_EDGE) {
        left = bounds.left + USAGE_MENU_EDGE;
      }
      // 浮层是相对按钮容器（根节点）定位的，换成相对它左边缘的偏移。
      setPlace({ left: left - rect.left, width });
    }
    placeMenu();
    window.addEventListener("resize", placeMenu);
    return () => window.removeEventListener("resize", placeMenu);
  }, [open]);

  useEffect(() => {
    if (!open) return;
    function onDown(e: MouseEvent) {
      if (!rootRef.current?.contains(e.target as Node)) {
        setOpen(false);
        onOpenChange(false);
      }
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open, onOpenChange]);

  /**
   * 浮窗应该朝哪边弹。
   *
   * 消息流自己是一个滚动容器，浮窗超出去会被它裁掉，所以按**最近的可滚动祖先**
   * 的上下边缘算空间，而不是窗口。浮窗大约 250–280px 高：上方不够、下方更宽裕
   * 就翻到下面；两边都紧张时选空间大的一边。
   */
  function shouldOpenBelow(): boolean {
    const el = rootRef.current;
    if (!el) return false;
    const box = scrollBoxOf(el);
    const rect = el.getBoundingClientRect();
    const bounds = box ? box.getBoundingClientRect() : null;
    const top = bounds ? bounds.top : 0;
    const bottom = bounds ? bounds.bottom : window.innerHeight;
    const above = rect.top - top;
    const belowSpace = bottom - rect.bottom;
    return above < 280 && belowSpace > above;
  }

  function toggle() {
    const next = !open;
    if (next) setBelow(shouldOpenBelow());
    setOpen(next);
    onOpenChange(next);
  }

  const modelValue =
    endpointLabel && modelText
      ? `${endpointLabel}/${modelText}`
      : modelText ?? "—";
  const amount =
    totalTokens != null ? `${fmtTokShort(totalTokens)} tok` : null;
  const label = amount ? `用量 ${amount}` : "用量";

  return (
    <div ref={rootRef} className="relative flex items-center">
      <button
        type="button"
        onClick={toggle}
        aria-label={label}
        aria-expanded={open}
        data-tip="本轮token用量"
        className={`flex cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 tabular-nums transition-colors hover:bg-hover hover:text-ink ${
          open ? "bg-hover text-accent" : "text-muted"
        }`}
      >
        <UsageIcon className="h-3.5 w-3.5 shrink-0" />
        <span className="whitespace-nowrap">{label}</span>
      </button>

      {open && (
        <PopMenu
          label="本轮用量"
          className={`selectable absolute z-30 font-sans ${
            below ? "top-full mt-2" : "bottom-full mb-2"
          }`}
          style={{ left: place.left, width: place.width }}
        >
          <div className="flex items-center gap-1.5 px-3 pb-2 pt-2.5">
            <UsageIcon className="h-3.5 w-3.5 text-ink" />
            <span className="text-[12px] font-medium text-ink">本轮用量</span>
            <span className="ml-auto tabular-nums text-[11px] text-ink">
              {totalTokens != null ? `${fmtTokFull(totalTokens)} tok` : "—"}
            </span>
          </div>
          <div className="max-h-[min(360px,60vh)] overflow-y-auto border-t border-line/60 px-3 pb-1 pt-1">
            <UsageRow
              label="提供方 / 模型"
              value={modelValue}
              tip="生成这条回复的服务商 / 模型；老消息没记服务商时只显示模型"
            />
            <UsageRow
              label="本轮命中率"
              value={
                cacheHitRate != null
                  ? `${(cacheHitRate * 100).toFixed(1)}%`
                  : "—"
              }
              tip={
                "本条回复的缓存命中率\n计算公式：缓存读取 ÷ 输入 token（只算本轮）\n这次没报缓存时显示 —，不是 0%"
              }
            />
            <UsageRow
              label="未缓存输入"
              value={uncachedInput != null ? `${uncachedInput} tok` : "—"}
              tip={
                "本轮输入里没有命中缓存的 token 量\n计算公式：缓存输入 − 缓存读取（只算本轮）\n包含本轮新增、本来就不可能命中的内容"
              }
            />
            {cacheMissExpected && (
              <div className="pb-1 text-[10px] leading-relaxed text-muted">
                本轮前缀被回放改写（较早的工具结果压成了预览或整对省略），
                缓存漏命中属预期。
              </div>
            )}
            <UsageRow
              label="缓存读取"
              value={cacheRead != null ? `${cacheRead} tok` : "—"}
              tip="服务商报的本轮缓存读取 token"
            />
            {/* 缓存写入和推理不是每个协议/模型都会报；没有就整行不画，
                不拿一排「—」占地方（用户 2026-12-09 定）。 */}
            {cacheWrite != null && (
              <UsageRow
                label="缓存写入"
                value={`${cacheWrite} tok`}
                tip="服务商报的本轮缓存写入 token"
              />
            )}
            <UsageRow
              label="输出"
              value={outputTokens != null ? `${outputTokens} tok` : "—"}
              tip="本轮输出 token 数"
            />
            {reasoningTokens != null && (
              <UsageRow
                label="推理"
                value={`${reasoningTokens} tok`}
                tip="本轮推理 token 数；不是每个模型都会报"
              />
            )}
          </div>
        </PopMenu>
      )}
    </div>
  );
}

function UsageRow({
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
      className="flex items-center justify-between gap-3 py-1.5 text-[11px]"
      data-tip={tip}
    >
      <span className="shrink-0 text-muted">{label}</span>
      <span
        className="min-w-0 truncate text-right tabular-nums text-ink"
        data-tip={value}
      >
        {value}
      </span>
    </div>
  );
}

/**
 * 终端风格的标记：助手 `●`、失败 `!`。
 *
 * 失败时的红色 `!` 代替这里原来的圆点，和处理失败的过程头一起表示同一条失败消息；
 * 过程头内部不再另挂感叹号。
 *
 * 只在助手那侧画。用户的话靠右对齐、外面还有一层气泡，已经足够说明「这是谁在说话」，
 * 右边缘再挂一个 `>` 只是噪音。
 */
function Marker({ item }: { item: StreamItem }) {
  const pending = isPending(item);
  const failed = pending ? !!item.error : item.turnMeta?.status === "failed";

  const [glyph, cls] = failed ? ["!", "text-danger"] : ["●", "text-accent"];

  return (
    <span
      className={`kivai-msg-marker w-3 shrink-0 select-none pt-[3px] font-bold leading-relaxed ${cls} ${
        pending && item.streaming ? "animate-pulse" : ""
      }`}
      aria-hidden
    >
      {glyph}
    </span>
  );
}

/** 媒体路径去重键：Windows 路径大小写不敏感，分隔符也可能混用。 */
function mediaKey(path: string): string {
  return path.replace(/\//g, "\\").toLowerCase();
}

/** 结果区媒体带折叠时的最大高度（px）：约两排缩略图或一个完整视频的高度。 */
const MEDIA_BAND_MAX_H = 400;

function bandBreakdown(images: number, videos: number, audios: number): string {
  const parts: string[] = [];
  if (images > 0) parts.push(`图片 ${images}`);
  if (videos > 0) parts.push(`视频 ${videos}`);
  if (audios > 0) parts.push(`音频 ${audios}`);
  return parts.join(" · ");
}

/**
 * 消息结果区的媒体带（图片 / 视频 / 音频）统一封高。
 *
 * 超过 `MEDIA_BAND_MAX_H` 就折叠：底部渐变遮罩 + 「展开全部」按钮（按钮上带
 * 各类数量）；展开后不限高、直接跟随消息流滚动，底部给「收起」。没超出时
 * 不显示任何折叠控件。内容高度用 ResizeObserver 盯着：图片缩略图异步加载
 * 完高度会变。
 */
function MediaBand({
  images,
  videos,
  audios,
  children,
}: {
  images: number;
  videos: number;
  audios: number;
  children: ReactNode;
}) {
  const [expanded, setExpanded] = useState(false);
  const [contentH, setContentH] = useState(0);
  const contentRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    const el = contentRef.current;
    if (!el) return;
    const measure = () => setContentH(el.scrollHeight);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const total = images + videos + audios;
  const overflowing = contentH > MEDIA_BAND_MAX_H + 1;
  const label = `展开全部（共 ${total} 项：${bandBreakdown(images, videos, audios)}）`;

  return (
    <div
      className={`relative ${expanded ? "" : "overflow-hidden"}`}
      style={expanded ? undefined : { maxHeight: MEDIA_BAND_MAX_H }}
    >
      <div ref={contentRef} className="flow-root">
        {children}
      </div>
      {overflowing && !expanded && (
        <>
          <div className="pointer-events-none absolute inset-x-0 bottom-0 h-20 bg-gradient-to-t from-canvas via-canvas/80 to-transparent" />
          <button
            type="button"
            onClick={() => setExpanded(true)}
            data-tip={label}
            className="absolute bottom-3 left-1/2 max-w-[calc(100%-24px)] -translate-x-1/2 cursor-pointer truncate rounded-full border border-line bg-panel px-3 py-1 text-[11px] text-accent shadow-lg hover:border-accent"
          >
            {label}
          </button>
        </>
      )}
      {overflowing && expanded && (
        <div className="mb-2 flex justify-center">
          <button
            type="button"
            onClick={() => setExpanded(false)}
            className="cursor-pointer rounded-full border border-line bg-panel px-3 py-1 text-[11px] text-muted shadow hover:border-accent hover:text-accent"
          >
            收起
          </button>
        </div>
      )}
    </div>
  );
}

export const MessageView = memo(function MessageView({
  item,
  outputs,
}: {
  item: StreamItem;
  /** 这条消息在产出系统里登记的交付物（视频 / 音频等按路径映射到结果区）。 */
  outputs?: OutputItem[];
}) {
  const [copied, setCopied] = useState(false);
  // 回滚对话框：只有定了的助手消息才有入口（正在流的那条还没有工具结局）。
  const [rollbackOpen, setRollbackOpen] = useState(false);
  // 「用量」浮窗开着时，脚注要强制常显（悬停消失后不能把浮窗一起藏掉）。
  const [usageOpen, setUsageOpen] = useState(false);

  // 子 Agent / 外部任务的结果通知：既不是用户说的话，也不是主模型的回答，
  // 是一条系统转交的资料。按和过程头同一套折叠事件行渲染（详情见 NoticeEvent）。
  if (item.role === "subagent") {
    return <NoticeEvent item={item} />;
  }

  // 旧版本留下的系统通知消息由 `LegacyNotice` 按新失败样式渲染（老库兼容）。
  if (item.role === "notice") {
    return <LegacyNotice content={item.content} details={item.thinking ?? ""} />;
  }

  const pending = isPending(item);
  const isUser = item.role === "user";

  // Message.thinking 是 string | null，PendingMessage.thinking 是 string；
  // 这里统一成「没有就是空串」
  const thinking = item.thinking ?? "";
  const streamingNow = pending && item.streaming;

  // 工具轨迹有两个来源：正在流的在 `PendingMessage.tools`（多一个「运行中」），
  // 从库里读回来的在 `Message.tools`（已经定了）。两者形状一致，所以这里合成一个。
  // 用户那一侧永远没有轨迹。
  //
  // 工具轨迹一直显示：2026-10-28 起本机工具属于基础功能，历史里真跑过的轮次
  // 和联网轨迹都不再跟深度AI 开关走。
  const tools: ToolRow[] = isUser ? [] : (item.tools ?? []);
  const segments = !isUser ? (item.segments ?? null) : null;
  // 有会改文件的调用才给回滚入口。`!pending` 时 `item` 一定是落过库的 `Message`，
  // 它的 id 和工具 id 都是稳定的；正在流的那条等这一轮结束再说。
  const canRollback =
    !isUser &&
    !pending &&
    tools.some(
      (t) =>
        MUTATING_TOOLS.has(t.name) ||
        (!NO_CHECKPOINT_TOOLS.has(t.name) && !(t.name ?? "").startsWith("kivai_")),
    );
  // 这一轮工具取回、并已经落库的图片。只在定了的消息上显示：正在流的那条还没有 id，
  // 图片要等这一轮结束、和助手消息一起落库之后才能按 id 取。
  //
  // 用户自己加的图当然显示；助手消息里的图要等落库之后才有 id
  // （乐观消息上还没有 id，缩略图靠 `ImageMeta.preview` 先顶着）。
  const images = isUser ? item.images : !pending ? item.images : [];
  // 结果区的视频 / 音频只来自交付物：产出系统登记在这条消息下的记录（视频 mp4 等、
  // 音频 mp3/wav），加上正在流式、还没落库为产出记录的工具 artifact（模型显式标了
  // deliver: true）以及旧 schema 里没有 deliver 字段的历史 artifact。明确标了
  // deliver: false 的中间素材不显示，也不做「没标就展示最后一条」的兜底。
  const videos: ToolArtifact[] = [];
  const audios: ToolArtifact[] = [];
  if (!isUser) {
    const seenVideo = new Set<string>();
    const seenAudio = new Set<string>();
    const pushVideo = (a: ToolArtifact) => {
      const key = mediaKey(a.path);
      if (seenVideo.has(key)) return;
      seenVideo.add(key);
      videos.push(a);
    };
    const pushAudio = (a: ToolArtifact) => {
      const key = mediaKey(a.path);
      if (seenAudio.has(key)) return;
      seenAudio.add(key);
      audios.push(a);
    };
    for (const o of outputs ?? []) {
      if (o.kind !== "file") continue;
      if (/\.(mp4|webm|mov|m4v)$/i.test(o.path)) {
        pushVideo({ kind: "video", path: o.path, label: o.title, deliver: true });
      } else if (/\.(mp3|wav)$/i.test(o.path)) {
        pushAudio({ kind: "speech", path: o.path, label: o.title, deliver: true });
      }
    }
    for (const t of tools) {
      const a = t.artifact;
      if (!a || (a.kind !== "video" && a.kind !== "speech")) continue;
      if (a.deliver === false) continue;
      if (a.kind === "video") pushVideo(a);
      else pushAudio(a);
    }
  }
  // 文本附件同理，只可能是用户消息。乐观消息上的 `files` 是发出去那一刻由
  // `App.send` 按附件参数拼的临时项，回读之后换成库里那份（名字/大小一致）。
  const files = isUser && !pending ? item.files : [];
  // 音频附件同理，只可能是用户消息；乐观消息上的 `audios` 由 `App.send` 拼。
  const attachedAudios = isUser && !pending ? item.audios : [];

  // 「正在思考…」是过程头之前的占位行。思考和工具已经出现时不能显示它——
  // 过程折叠条已经在报告当前状态（正在思考/正在读文件），再说一句会重复。
  const hasThinkingSeg = !!segments?.some((seg) => seg.kind === "thinking");
  const showEmptyHint =
    streamingNow &&
    !(pending && item.stopping) &&
    item.content.length === 0 &&
    thinking.length === 0 &&
    tools.length === 0 &&
    !hasThinkingSeg;
  // 占位行平时和过程头一样说「正在思考…」；发送前的自动压缩可能要先跑几十秒，
  // 那时候后端会发 `status`（空串表示结束），照它说一句「正在整理较早的对话…」。
  const emptyHint = pending ? item.status || "正在思考…" : "正在思考…";

  async function copy() {
    try {
      await navigator.clipboard.writeText(item.content);
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    } catch {
      /* 剪贴板不可用就算了 */
    }
  }

  const stats = !isUser && !pending ? item.stats : null;
  const speed = fmtSpeed(stats?.tokensPerSec ?? null);
  const outputTokens = stats?.outputTokens ?? null;
  // 输入 token 是这一轮所有请求的累计（工具轮次重复计入），不是上下文占用。
  const inputTokens = stats?.promptTokens ?? null;
  // 缓存和推理 token 只有部分协议会报。没有就显示「—」，不当成 0。
  const cacheRead = stats?.cacheReadTokens ?? null;
  const cacheWrite = stats?.cacheWriteTokens ?? null;
  // 「本轮命中率」：缓存读取 ÷ 输入（只算这一条回复）。
  // 判据是**字段存在**，不是值 > 0：每个会话第一条回复的缓存读取必然是 0，
  // 拿值当门槛会让这条回复永远不显示命中率。字段缺失才是「这次没报缓存」。
  const cacheHitRate =
    inputTokens != null && inputTokens > 0 && cacheRead != null
      ? cacheRead / inputTokens
      : null;
  // 未缓存输入 = 本轮输入里没吃到缓存的部分。
  // 公式和会话统计一致（缓存输入 − 缓存读取），只是范围收窄到这一条回复：
  // 单轮的「缓存输入」就是这一轮的输入 token。没报缓存字段就是「—」，不当成 0。
  const uncachedInput =
    inputTokens != null && cacheRead != null
      ? inputTokens - cacheRead
      : null;
  // 本轮用量 = 输入 + 输出。
  const totalTokens =
    inputTokens != null || outputTokens != null
      ? (inputTokens ?? 0) + (outputTokens ?? 0)
      : null;
  const reasoning = stats?.reasoningTokens ?? null;
  // 这条回复是谁答的。老消息（和还没落库的正在流的那条）可能没有，没有就不显示——
  // 宁可空着，也不要拿会话当前选的模型冒充，用户中途换过模型时那会标错。
  const model = !isUser ? item.model ?? null : null;
  // 优先显示目录里的显示名（落库时按消息存了快照）；老消息没有这列、或目录里
  // 没填显示名时，退回模型 ID。
  const modelLabel = !isUser ? item.modelLabel ?? null : null;
  const modelText = modelLabel ?? model;
  // 「用量」浮窗里的写法：服务商名在前、模型名在后，中间一个斜杠。
  // 老消息没有服务商名，只显示模型名——不拿会话当前的服务商冒充。
  const endpointLabel = !isUser ? item.endpointLabel ?? null : null;
  // 有模型名或 token 数据才画「用量」胶囊；老消息两样都没有就不画。
  const showUsage = !isUser && (modelText != null || totalTokens != null);

  return (
    // 用户的话靠右、模型的回答靠左。
    //
    // 靠右不是把文字设成右对齐就完事：外面这层 `items-end` 让整块**缩到内容宽度**
    // 并停在右边缘，短消息才会贴着右边而不是撑满一整行。气泡里的文字仍然左对齐：
    // 多行消息右对齐会让每行的起点都不一样，读起来反而费劲。
    //
    // 行长由 ChatStream 那一层的消息列统一限制（`max-w-[800px]`，用户 2026-10-29
    // 先收窄、2026-11-11 按千问参考图放宽）。这里不再单独给助手正文限宽：两边都在同一条列里，
    // 用户气泡靠右、助手正文靠左，右边才落在同一条线上。
    <div className="kivai-msg-row group relative flex gap-2.5 px-5 py-3">
      {!isUser && <Marker item={item} />}

      <div
        className={`min-w-0 flex-1 ${
          isUser ? "flex flex-col items-end" : ""
        }`}
      >
        {/* 一整轮一个过程折叠条：默认收起，只报当前状态；点开才是按 segments
            排好的思考/工具时间线。 */}
        {!isUser && (
          <ProcessBlock
            thinking={thinking}
            tools={tools}
            segments={segments}
            streaming={streamingNow}
            stopping={pending ? !!item.stopping : false}
            messageId={pending ? null : item.id}
            outputs={outputs}
            turnMeta={
              !pending
                ? item.turnMeta ?? null
                : item.error
                  ? { status: "failed", error: item.error }
                  : null
            }
            elapsedMs={
              !pending
                ? item.turnMeta?.elapsedMs ?? stats?.durationMs ?? null
                : item.stats?.durationMs ?? null
            }
            startedAt={pending ? item.createdAt : null}
            liveRounds={pending ? (item.round?.index ?? 1) : null}
          />
        )}

        {/* 它这一轮看到的图和做出来的媒体。放在轨迹和正文之间，和实际发生的
            顺序一致；用户自己加的图也走这一块（在气泡上面，靠右）。整块封高，
            多了折叠（见 MediaBand）。 */}
        {(images.length > 0 || videos.length > 0 || audios.length > 0) && (
          <MediaBand
            images={images.length}
            videos={videos.length}
            audios={audios.length}
          >
            {images.length > 0 && <MessageImages images={images} />}
            {videos.length > 0 && <MessageVideos videos={videos} />}
            {audios.length > 0 && <MessageAudios audios={audios} />}
          </MediaBand>
        )}
        {/* 用户加的文本附件：只显示文件名/大小，正文在请求里（不给界面塞一整页文本）。 */}
        {files.length > 0 && <MessageFiles files={files} />}
        {attachedAudios.length > 0 && <MessageAudioFiles audios={attachedAudios} />}

        {showEmptyHint ? (
          // 和 ProcessBlock 运行中的头部完全同款：进过程态时原地接上，位置和样式都不跳。
          <EmptyHintHead
            hint={emptyHint}
            startedAt={pending ? item.createdAt : null}
          />
        ) : isUser ? (
          // 用户的话按纯文本渲染：用户写的东西里出现 markdown 语法时，
          // 原样显示比渲染成富文本更可预期
          //
          // 单独给一层浅底（原来那层是铺满整行的 bg-panel/60）：靠右之后
          // 每行的左边缘是参差不齐的，没有底色就看不出哪儿到哪儿算一句。
          //
          // 只带了附件、一个字没写时不画空气泡：那一行会是一块什么都没有的底色。
          item.content.length > 0 ? (
            // `tint` 不是一级区域：气泡嵌在画布区域里面，画布已经铺过一层
            // alpha，这里再按同样的 alpha 叠一层几乎就全不透明了。所以只铺
            // 淡色，背景图还能透出来（换外观时才生效，见 index.css）。
            <div
              className="selectable max-w-[85%] whitespace-pre-wrap break-words rounded-md bg-panel px-2.5 py-1.5 text-left"
              data-surface="tint"
            >
              {item.content}
            </div>
          ) : null
        ) : item.content.length > 0 ? (
          <div className="selectable">
            <Markdown text={item.content} />
            {streamingNow && (
              <span className="ml-0.5 inline-block animate-pulse text-accent">▊</span>
            )}
          </div>
        ) : null}

        {/* 底部一栏：复制 / 回滚做成图标放最前，接着是生成速度；
            服务商、模型和 token 全部收进「用量」胶囊，
            点开看分项；时间最后。仍然只在悬停时显示；浮窗开着时强制常显，
            否则鼠标一移开，浮窗会跟着脚注一起隐形。
            允许换行：主区窄到放不下一排时折成两行，而不是把消息流撑出横向滚动条。 */}
        <div
          className={`mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-muted transition-opacity group-hover:opacity-100 ${
            usageOpen ? "opacity-100" : "opacity-0"
          }`}
        >
          {!pending && item.content.length > 0 && (
            <button
              type="button"
              onClick={copy}
              aria-label="复制"
              data-tip="复制"
              className={`flex cursor-pointer items-center rounded p-0.5 hover:bg-hover hover:text-ink ${
                copied ? "text-accent" : ""
              }`}
            >
              {copied ? (
                <CheckIcon className="h-3.5 w-3.5" />
              ) : (
                <CopyIcon className="h-3.5 w-3.5" />
              )}
            </button>
          )}
          {canRollback && !isPending(item) && (
            <button
              type="button"
              onClick={() => setRollbackOpen(true)}
              aria-label="回滚"
              data-tip="回滚"
              className="flex cursor-pointer items-center rounded p-0.5 hover:bg-hover hover:text-ink"
            >
              <RollbackIcon className="h-3.5 w-3.5" />
            </button>
          )}
          {speed && <span data-tip="生成速度">{speed}</span>}
          {showUsage && (
            <UsageMenu
              endpointLabel={endpointLabel}
              modelText={modelText}
              totalTokens={totalTokens}
              cacheHitRate={cacheHitRate}
              uncachedInput={uncachedInput}
              cacheMissExpected={stats?.cacheMissExpected ?? false}
              cacheRead={cacheRead}
              cacheWrite={cacheWrite}
              outputTokens={outputTokens}
              reasoningTokens={reasoning}
              onOpenChange={setUsageOpen}
            />
          )}
          <span>{timeOf(item.createdAt)}</span>
        </div>
      </div>

      {rollbackOpen && !isPending(item) && (
        <CheckpointDialog
          sessionId={item.sessionId}
          callIds={tools.map((t) => t.id)}
          onClose={() => setRollbackOpen(false)}
        />
      )}
    </div>
  );
});
