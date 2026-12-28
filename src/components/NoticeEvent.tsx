import { useEffect, useMemo, useState } from "react";
import { ChevronDown, ChevronRight } from "./icons";
import { Markdown } from "./Markdown";
import { PanelHelpDialog } from "./PanelHelpDialog";
import { api, errText } from "../lib/ipc";
import type { Message } from "../types";

/**
 * 系统转交消息（`role = "subagent"`）的事件行。
 *
 * 子 Agent 结果和外部任务回执以前是居中的边框卡片，混在对话里像一张张便签。
 * 现在改成和过程头/工具行同一种语言：无边框、无底色、可折叠的一行事件，
 * 点开才看正文。
 *
 * - 短结果：一行事件，点开就地看完整 Markdown；
 * - 长结果：一行事件 + 预览，完整报告点「查看报告」在弹窗里读（不把全文
 *   倒进消息流）；
 * - 失败 / 取消 / 等你回答：同一行，靠字形和颜色区分，点开看错误或部分产出；
 * - 外部任务：同一套事件行，标签写「外部任务」，不冒充子 Agent。
 *
 * 新消息带 `notice` 结构化摘要；老消息没有，按正文格式兜底解析。
 */

type Status = "done" | "failed" | "cancelled" | "question";

interface NoticeView {
  kind: string;
  title: string;
  status: Status;
  task: string | null;
  usage: string | null;
  reportPath: string | null;
  preview: string | null;
  body: string | null;
  error: string | null;
}

function clean(value: string | null | undefined): string | null {
  const text = value?.trim();
  return text ? text : null;
}

function normalizeKind(kind: string): string {
  return kind === "relay_result" || kind === "relay_question" ? kind : "subagent";
}

function normalizeStatus(status: string): Status {
  if (status === "failed" || status === "cancelled" || status === "question") {
    return status;
  }
  return "done";
}

function isRelay(kind: string): boolean {
  return kind === "relay_result" || kind === "relay_question";
}

/** 老消息正文里那些只给模型看的套话，界面事件行里不重复展示。 */
const LEGACY_MODEL_ONLY_LINES = new Set([
  "（卡片只够判断相关性；要具体细节、行号或依据时，用 `kivai_read_file` 读上面的报告，不要拿预览当全文。）",
  "（报告没能落盘，上面是截断后的正文；完整内容在子会话里。）",
  "（上面的内容是它失败前已经交出来的部分。换一条路，或者自己接着做。）",
]);

function parseSupervisorLegacy(text: string): NoticeView | null {
  const first = text.match(
    /^子 Agent「([^」\n]+)」(已完成|没有跑完|被取消了|已经被停掉了|没有跑起来)[。：]?([^\n]*)/,
  );
  if (!first) return null;
  const title = first[1];
  const state = first[2];
  const rest = first[3].trim();
  const status: Status =
    state === "已完成"
      ? "done"
      : state === "被取消了" || state === "已经被停掉了"
        ? "cancelled"
        : "failed";
  const error = status === "failed" && rest ? rest : null;

  const lines = text.split(/\r?\n/);
  const reportIdx = lines.findIndex((line) => /^报告：`.+`$/.test(line.trim()));
  if (reportIdx >= 0) {
    const reportPath = lines[reportIdx].trim().slice("报告：`".length, -1);
    const taskLine = lines[reportIdx - 1]?.trim() ?? "";
    const task = taskLine.startsWith("任务：")
      ? clean(taskLine.slice("任务：".length))
      : null;
    const previewLine = lines[reportIdx + 1]?.trim() ?? "";
    const preview = previewLine.startsWith("开头：")
      ? clean(previewLine.slice("开头：".length))
      : null;
    const usageLine = lines
      .slice(1, reportIdx)
      .map((l) => l.trim())
      .find((l) => l.startsWith("用量："));
    const usage = usageLine ? clean(usageLine.slice("用量：".length)) : null;
    // 老卡片正文里还有一段只给模型看的读报告提示，界面不再显示。
    return {
      kind: "subagent",
      title,
      status,
      task,
      usage,
      reportPath: clean(reportPath),
      preview,
      body: null,
      error,
    };
  }

  let usage: string | null = null;
  const bodyLines: string[] = [];
  for (let i = 1; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.trim();
    if (!trimmed) {
      if (bodyLines.length > 0) bodyLines.push("");
      continue;
    }
    if (usage === null && trimmed.startsWith("用量：")) {
      usage = clean(trimmed.slice("用量：".length));
      continue;
    }
    if (LEGACY_MODEL_ONLY_LINES.has(trimmed)) continue;
    bodyLines.push(line);
  }
  return {
    kind: "subagent",
    title,
    status,
    task: null,
    usage,
    reportPath: null,
    preview: null,
    body: clean(bodyLines.join("\n")),
    error,
  };
}

function parseRelayLegacyBody(text: string): string | null {
  const out: string[] = [];
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) {
      if (out.length > 0 && out[out.length - 1] !== "") out.push("");
      continue;
    }
    // 只给模型看的边界提示、任务 id、工具名和收尾指令。
    if (trimmed.includes("属于外部资料")) continue;
    if (/^(任务 id|对端|原预计完成)：/.test(trimmed)) continue;
    if (trimmed.startsWith("如果问题属于用户才能决定的")) continue;
    if (trimmed.includes("kivai_relay_")) continue;
    if (trimmed.startsWith("把上面的结果作为外部资料参考")) continue;
    if (trimmed.startsWith("这次没有拿到结果")) continue;
    if (trimmed === "结果：") {
      out.push("### 结果");
      continue;
    }
    if (trimmed === "失败原因：") {
      out.push("### 失败原因");
      continue;
    }
    out.push(line);
  }
  while (out.length > 0 && out[out.length - 1] === "") out.pop();
  return clean(out.join("\n"));
}

function parseRelayLegacy(text: string): NoticeView | null {
  const result = text.match(/^任务「([^」\n]+)」已结束（([^）\n]+)）。/);
  if (result) {
    const title = result[1];
    const statusCn = result[2];
    const status: Status = statusCn.includes("取消")
      ? "cancelled"
      : statusCn.includes("失败")
        ? "failed"
        : "done";
    const bodyText = text.slice(result[0].length);
    return {
      kind: "relay_result",
      title,
      status,
      task: null,
      usage: null,
      reportPath: null,
      preview: null,
      body: parseRelayLegacyBody(bodyText),
      error: null,
    };
  }
  const question = text.match(/^任务「([^」\n]+)」在等你回答：?/);
  if (question) {
    const bodyText = text.slice(question[0].length);
    return {
      kind: "relay_question",
      title: question[1],
      status: "question",
      task: null,
      usage: null,
      reportPath: null,
      preview: null,
      body: parseRelayLegacyBody(bodyText),
      error: null,
    };
  }
  return null;
}

function noticeView(item: Message): NoticeView {
  const n = item.notice;
  if (n) {
    return {
      kind: normalizeKind(n.kind),
      title: clean(n.title) ?? "通知",
      status: normalizeStatus(n.status),
      task: clean(n.task),
      usage: clean(n.usage),
      reportPath: clean(n.reportPath),
      preview: clean(n.preview),
      body: clean(n.body),
      error: clean(n.error),
    };
  }
  const text = item.content.trim();
  const parsed = parseSupervisorLegacy(text) ?? parseRelayLegacy(text);
  if (parsed) return parsed;
  // 完全认不出的老通知：一行事件，点开看原文。
  return {
    kind: "subagent",
    title: "系统通知",
    status: "done",
    task: null,
    usage: null,
    reportPath: null,
    preview: null,
    body: clean(text),
    error: null,
  };
}

function titleOf(view: NoticeView): string {
  return view.kind === "subagent" ? `子 Agent「${view.title}」` : `外部任务「${view.title}」`;
}

function statusWord(status: Status): string {
  switch (status) {
    case "failed":
      return "没有跑完";
    case "cancelled":
      return "已取消";
    case "question":
      return "在等你回答";
    default:
      return "已完成";
  }
}

function glyphOf(status: Status): [glyph: string, cls: string] {
  switch (status) {
    case "failed":
      return ["!", "text-danger"];
    case "cancelled":
      return ["⊘", "text-muted"];
    case "question":
      return ["?", "text-accent"];
    default:
      return ["✓", "text-muted"];
  }
}

function ReportDialog({
  messageId,
  reportPath,
  title,
  onClose,
}: {
  messageId: string;
  reportPath: string | null;
  title: string;
  onClose: () => void;
}) {
  const [state, setState] = useState<{
    loading: boolean;
    text: string | null;
    error: string | null;
  }>({ loading: true, text: null, error: null });

  useEffect(() => {
    let alive = true;
    setState({ loading: true, text: null, error: null });
    api
      .readSubagentReport(messageId, reportPath)
      .then((text) => {
        if (alive) setState({ loading: false, text, error: null });
      })
      .catch((e) => {
        if (alive) setState({ loading: false, text: null, error: errText(e) });
      });
    return () => {
      alive = false;
    };
  }, [messageId, reportPath]);

  return (
    <PanelHelpDialog title={`报告 · ${title}`} onClose={onClose}>
      {state.loading ? (
        <div className="text-muted">正在读取报告…</div>
      ) : state.error ? (
        <div className="text-danger">{state.error}</div>
      ) : (
        <div className="selectable">
          <Markdown text={state.text ?? ""} />
        </div>
      )}
    </PanelHelpDialog>
  );
}

export function NoticeEvent({ item }: { item: Message }) {
  const view = useMemo(() => noticeView(item), [item]);
  const [open, setOpen] = useState(false);
  const [reportOpen, setReportOpen] = useState(false);

  const expandable = !!(
    view.preview ||
    view.body ||
    view.error ||
    view.reportPath ||
    view.usage
  );
  const relay = isRelay(view.kind);
  const [glyph, glyphCls] = glyphOf(view.status);
  const statusCls =
    view.status === "failed"
      ? "text-danger"
      : view.status === "question"
        ? "text-accent"
        : "";

  const summary = (
    <>
      <span className={`min-w-0 truncate ${statusCls}`}>
        {titleOf(view)}{statusWord(view.status)}
        {view.task && <span className="text-muted"> · {view.task}</span>}
      </span>
      {expandable &&
        (open ? (
          <ChevronDown className="h-3 w-3 shrink-0" />
        ) : (
          <ChevronRight className="h-3 w-3 shrink-0" />
        ))}
    </>
  );

  return (
    <div
      className="kivai-msg-row group relative flex gap-2.5 px-5 py-3"
      data-role="subagent"
      data-notice-kind={view.kind}
    >
      <span
        className={`kivai-msg-marker w-3 shrink-0 select-none pt-[1px] font-bold leading-relaxed ${glyphCls}`}
        aria-hidden
      >
        {glyph}
      </span>
      <div className="min-w-0 flex-1">
        <div className="flex w-full items-center gap-1.5 text-[12px] text-muted">
          {expandable ? (
            <button
              type="button"
              onClick={() => setOpen(!open)}
              aria-expanded={open}
              className="flex min-w-0 flex-1 cursor-pointer items-center gap-1.5 text-left hover:text-ink"
              data-tip={
                open
                  ? "收起"
                  : `${relay ? "外部任务" : "子 Agent"}的结果。点开看${
                      view.reportPath ? "预览" : "正文"
                    }`
              }
            >
              {summary}
            </button>
          ) : (
            <div className="flex min-w-0 flex-1 items-center gap-1.5 text-left">
              {summary}
            </div>
          )}
          {view.reportPath && (
            <button
              type="button"
              onClick={() => setReportOpen(true)}
              className="shrink-0 cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-accent hover:bg-hover"
              data-tip="在弹窗里看完整报告"
            >
              查看报告
            </button>
          )}
        </div>
        <div className="mt-1 kivai-rule" />

        {open && expandable && (
          <div className="mt-1.5 mb-1 pl-3 text-[12px]">
            {(view.task || view.usage) && (
              <div className="mb-1.5 space-y-0.5 text-[11px] text-muted">
                {view.task && <div className="break-words">任务：{view.task}</div>}
                {view.usage && <div className="break-words">用量：{view.usage}</div>}
              </div>
            )}
            {view.error && (
              <div className="selectable mb-1.5 whitespace-pre-wrap break-words text-danger">
                {view.error}
              </div>
            )}
            {view.preview && (
              <div className="selectable border-l-2 border-line/70 pl-3 leading-relaxed">
                <Markdown text={view.preview} />
              </div>
            )}
            {view.body && (
              <div className="selectable border-l-2 border-line/70 pl-3 leading-relaxed">
                <Markdown text={view.body} />
              </div>
            )}
            {view.reportPath && (
              <div className="mt-1.5 break-all text-[11px] text-muted">
                报告：<code>{view.reportPath}</code>
              </div>
            )}
          </div>
        )}
      </div>

      {reportOpen && view.reportPath && (
        <ReportDialog
          messageId={item.id}
          reportPath={view.reportPath}
          title={view.title}
          onClose={() => setReportOpen(false)}
        />
      )}
    </div>
  );
}
