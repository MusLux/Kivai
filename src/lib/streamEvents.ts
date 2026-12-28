/**
 * 把一轮流事件落到界面状态上的纯逻辑。
 *
 * 从 `App.tsx` 抽出来（2026-12-21，对话浮窗要用同一套）：主窗口和小对话浮窗
 * 各自维护自己的待生成气泡，但「`started`/`textDelta`/`toolCall`/`done`……
 * 这条事件把气泡改成什么样」必须只有一份，不然两边会慢慢长得不一样。
 */

import type { Dispatch, SetStateAction } from "react";
import type {
  CompactionBoundary,
  GenStats,
  PendingMessage,
  PendingSegment,
  StreamEvent,
  ToolAskKind,
  ToolRow,
} from "../types";

/**
 * 一个挂着等用户回答的确认框（`toolConfirm` 事件）。
 *
 * 后端正卡在 await 上等答复，所以这一份 state 就是那一轮唯一的活接口：
 * 它一没（被答复、被 Esc 中断、或者轮次结束），后端要么得到答复、要么得到取消。
 *
 * **刻意不带 `name`（工具名）**：框里给人看的是 `summary` 那句中文
 * （「新建文件：E:\…（1.2 KB，30 行）」），`kivai_write_file` 对用户没有信息量。
 * 哪一档该长什么样由 `kind` 决定（见下一段）。
 *
 * `kind` 是 2026-10-16 加第三档确认时补的，**它是框上唯一的判据**。
 * 在这之前判据是 `existing`：「有没有旧内容」恰好等价于「是不是覆盖」，两档够用。
 * 第三档没有对应的「内容」信号，于是同一个问题就有了两种问法——那种写法
 * 的下一步必然是一处先改，而症状是「框里说新建、落盘时盖掉一个文件」。
 * 现在 `existing` / `preview` 只是**内容**，判据在后端的 `Ask.kind`
 * （`AskKind::wire()` 一处出字符串；现在有 create / overwrite / edit / run / mcp /
 * shell / ui / extension 八档）。
 *
 * `canGrant` / `grantLabel` / `canRemember` 是几个例外：它们不由 `kind` 推，而是
 * 后端算好送过来的（`Ask::grant` / `Ask::persist`），因为它们管的不是「这一档
 * 长什么样」而是「那个按钮点了有没有用、上面写什么」——推错的时候用户会以为
 * 这个框可以无脑点允许。授权期限也不一样：`canGrant` 是本轮，`canRemember` 是跨轮
 * （写进 `mcp.json`）。另有一个不在 `canGrant` 里的全局档「本轮全部允许」，
 * 它不受 `kind` 限制，而且点完之后状态栏会挂着可以收回的标记。
 */
export interface ConfirmAsk {
  id: string;
  kind: ToolAskKind;
  summary: string;
  preview: string;
  existing: string | null;
  canGrant: boolean;
  grantLabel: string | null;
  canRemember: boolean;
}

/** 一轮生成期间前端要记的两件事：有没有吐过正文、有没有失败。 */
export interface TurnMarks {
  /** 这一轮有没有吐出过正文 */
  gotText: boolean;
  /** 收到的失败说明（事件里的，或者 invoke 本身拒了） */
  failure: string | null;
}

/** 把一次工具调用的结局补到那一行上。 */
function patchTool(tools: ToolRow[], id: string, patch: Partial<ToolRow>): ToolRow[] {
  return tools.map((t) => (t.id === id ? { ...t, ...patch } : t));
}

// ── 内容块（segments）的小工具 ──────────────────────────────
//
// 后端按 `block` 发 start/delta/end；这里负责把同一个 block 落到同一个位置上。
// 直接来执行事件的联网预检索工具没有 block，排在所有内容块之前（落库时后端也
// 把它们放在最前面，这样流式和重开界面看到的顺序一致）。

/** 没有 block 的（联网预检索那几条）排在所有内容块之前。 */
function segBlock(s: PendingSegment): number {
  return s.block ?? -1;
}

/** 按 block 插到有序位置上。同 block 的不会重复插（调用方先查过）。 */
function insertSegment(
  segs: PendingSegment[],
  seg: PendingSegment,
): PendingSegment[] {
  const b = segBlock(seg);
  const out = segs.slice();
  let i = out.findIndex((s) => segBlock(s) > b);
  if (i < 0) i = out.length;
  out.splice(i, 0, seg);
  return out;
}

/**
 * 把一段文字生命周期落到对应的块上。
 *
 * `end` 带的是权威全文，直接覆盖累计值——这是唯一一处「以服务端为准」的校正点。
 * 流中途断了也会收到收集层补的 end，所以半截文本不会丢。
 */
function setTextSegment(
  segs: PendingSegment[],
  block: number,
  kind: "text" | "thinking",
  text: string,
  mode: "start" | "delta" | "end",
): PendingSegment[] {
  const i = segs.findIndex((s) => s.block === block && s.kind === kind);
  if (i < 0) {
    const next: PendingSegment =
      mode === "start"
        ? { kind, text: "", block }
        : { kind, text, block };
    return insertSegment(segs, next);
  }
  const cur = segs[i];
  if (cur.kind !== kind) return segs; // 类型守卫，实际走不到
  const nextText =
    mode === "end" ? text : mode === "start" ? cur.text : cur.text + text;
  if (nextText === cur.text) return segs;
  const copy = segs.slice();
  copy[i] = { ...cur, text: nextText };
  return copy;
}

/** 按 block 找工具块；找不到就是 `-1`。 */
function toolSegmentIndex(segs: PendingSegment[], block: number): number {
  return segs.findIndex((s) => s.block === block && s.kind === "tool");
}

/** 把工具块里的 id 换掉（`toolCallStart` 的兜底 id → `toolCallEnd` 的正式 id）。 */
function renameToolSegment(
  segs: PendingSegment[],
  block: number,
  id: string,
): PendingSegment[] {
  const i = toolSegmentIndex(segs, block);
  if (i < 0) return insertSegment(segs, { kind: "tool", id, block });
  const cur = segs[i];
  if (cur.kind !== "tool" || cur.id === id) return segs;
  const copy = segs.slice();
  copy[i] = { ...cur, id };
  return copy;
}

/** 界面上「模型说要调、还没执行」的那一行有没有。 */
function hasToolRow(tools: ToolRow[], id: string): boolean {
  return tools.some((t) => t.id === id);
}

/**
 * 模型说完了要调什么，但工具还没执行。参数收全后 `toolCall` 事件会把它升级成
 * `"running"`——中间这段不能让用户觉得「怎么什么都没有」。
 */
function upsertPreparingTool(
  tools: ToolRow[],
  id: string,
  name: string,
  argumentsText: string,
): ToolRow[] {
  const i = tools.findIndex((t) => t.id === id);
  if (i < 0) {
    return [
      ...tools,
      {
        id,
        name,
        arguments: argumentsText,
        outcome: "preparing",
        summary: "",
        durationMs: 0,
        source: "deep",
      },
    ];
  }
  const copy = tools.slice();
  const cur = copy[i];
  copy[i] = {
    ...cur,
    name: name || cur.name,
    arguments: argumentsText || cur.arguments,
    // 只有还在「准备」时才动结局；已经跑起来/有结局的不要退回准备态。
    outcome: cur.outcome === "preparing" ? "preparing" : cur.outcome,
  };
  return copy;
}

/**
 * 参数收全：按 block 找到那个「准备中」的行，把兜底 id 换成正式 id，参数以
 * 权威全文覆盖。没有旧行（例如 provider 没发 start）就直接建一行。
 */
function finishPreparingTool(
  tools: ToolRow[],
  oldId: string,
  id: string,
  name: string,
  argumentsText: string,
): ToolRow[] {
  const i = tools.findIndex((t) => t.id === oldId);
  if (i < 0) {
    if (hasToolRow(tools, id)) {
      return tools.map((t) =>
        t.id === id
          ? {
              ...t,
              name: name || t.name,
              arguments: argumentsText || t.arguments,
            }
          : t,
      );
    }
    return upsertPreparingTool(tools, id, name, argumentsText);
  }
  const copy = tools.slice();
  copy[i] = {
    ...copy[i],
    id,
    name: name || copy[i].name,
    arguments: argumentsText,
  };
  return copy;
}

/**
 * 一段文字生命周期落到 `PendingMessage` 上。
 *
 * `content` / `thinking` 是给复制和旧代码用的拼接结果，从 `segments` 现算，
 * 保证两者的顺序和文本永远一致（后端落库时也是按 segments 拼的）。
 */
function withTextBlock(
  p: PendingMessage,
  block: number,
  kind: "text" | "thinking",
  text: string,
  mode: "start" | "delta" | "end",
): PendingMessage {
  const segments = setTextSegment(p.segments, block, kind, text, mode);
  const join = (k: "text" | "thinking") =>
    segments
      .filter((s) => s.kind === k)
      .map((s) => (s.kind === "tool" ? "" : s.text))
      .join("\n\n");
  return {
    ...p,
    segments,
    content: join("text"),
    thinking: join("thinking"),
    status: null,
  };
}

/** 一轮刚开始时的待生成气泡（主窗口和对话浮窗共用同一个形状）。 */
export function makePendingMessage(args: {
  model: string | null;
  modelLabel: string | null;
  endpointLabel: string | null;
}): PendingMessage {
  return {
    id: "pending",
    role: "assistant",
    content: "",
    model: args.model,
    endpointLabel: args.endpointLabel,
    modelLabel: args.modelLabel,
    thinking: "",
    segments: [],
    stats: null,
    tools: [],
    round: null,
    // 自动压缩开始时后端会发 `status`，在那之前没有提示。
    status: null,
    streaming: true,
    stopping: false,
    error: null,
    createdAt: Date.now(),
  };
}

/**
 * 把一条流事件落到界面上。
 *
 * **抽出来是因为分支太多了。** 加上深度AI 那些工具事件之后是十个分支，埋在
 * `send()` 中间那段「发送 → 收尾」的逻辑里就没法看了。抽出来之后还有一条额外的好处：
 * 基础对话和深度AI 走的是同一个函数（两条命令的事件流本来就是一整套），
 * 以后加事件只需要改这一处。
 *
 * `marks` 是传进来**改**的而不是返回的：那三个计数是这一轮的账，收尾时要用
 * （见 `send()` 里那段「一个字都没吐出来」的解释）。
 */
export function applyEvent(
  e: StreamEvent,
  marks: TurnMarks,
  setPending: Dispatch<SetStateAction<PendingMessage | null>>,
  setLastStats: (s: GenStats) => void,
  setConfirm: Dispatch<SetStateAction<ConfirmAsk | null>>,
  setQueuedAhead: (ahead: number) => void,
  /**
   * 收到一次压缩边界（已经在后端和摘要同一个事务里落库）。主窗口和浮窗各自
   * 决定要不要更新当前会话的分隔线，所以这里只转发出去。
   */
  onCompaction?: (boundary: CompactionBoundary) => void,
) {
  switch (e.event) {
    case "started":
      setQueuedAhead(0);
      setPending((p) => (p ? { ...p, id: e.data.messageId } : p));
      break;

    case "status":
      // 等待提示（自动压缩、收工前的自动检查）。空串 = 清除，回到「正在思考…」。
      //
      // 自动压缩是在**拿到组锁和全局名额之后**才开始的，所以这条事件一到，
      // 「排队中」就已经结束了。不能等 `started`——那要等压缩和准备都跑完，
      // 长会话压缩几十秒的时长里状态栏会一直说「排队中」。
      setQueuedAhead(0);
      setPending((p) => (p ? { ...p, status: e.data.text || null } : p));
      break;

    case "queued":
      // 还没拿到名额/分组锁。用户消息已经落库，气泡先摆着，等 `started`。
      setQueuedAhead(e.data.ahead);
      break;

    case "compaction":
      // 一次压缩刚成功落库：界面立刻把边界插进时间线，不用等这一轮结束重读。
      onCompaction?.(e.data.boundary);
      break;

    // ── 内容块生命周期 ──
    //
    // 一类三档（start / delta / end），`block` 决定落到哪个位置。`end` 带权威全文，
    // 流中途断了也会收到收集层补的一个，所以半截内容不会丢。

    case "textStart":
      setPending((p) => (p ? withTextBlock(p, e.data.block, "text", "", "start") : p));
      break;

    case "textDelta":
      marks.gotText = true;
      // 正文一出来，发送前的状态提示就该让位——它描述的是「还没开始生成」。
      setPending((p) =>
        p ? withTextBlock(p, e.data.block, "text", e.data.text, "delta") : p,
      );
      break;

    case "textEnd":
      if (e.data.text) marks.gotText = true;
      setPending((p) =>
        p ? withTextBlock(p, e.data.block, "text", e.data.text, "end") : p,
      );
      break;

    case "thinkingStart":
      // 带思考的模型会先吐很久这个，正文才出现。只给界面看，不落进对话历史。
      setPending((p) =>
        p ? withTextBlock(p, e.data.block, "thinking", "", "start") : p,
      );
      break;

    case "thinkingDelta":
      setPending((p) =>
        p ? withTextBlock(p, e.data.block, "thinking", e.data.text, "delta") : p,
      );
      break;

    case "thinkingEnd":
      setPending((p) =>
        p ? withTextBlock(p, e.data.block, "thinking", e.data.text, "end") : p,
      );
      break;

    // ── 模型报出的工具调用内容（还没执行）──

    case "toolCallStart": {
      const { block, id, name } = e.data;
      setPending((p) => {
        if (!p) return p;
        const segments =
          toolSegmentIndex(p.segments, block) >= 0
            ? p.segments
            : insertSegment(p.segments, { kind: "tool", id, block });
        return {
          ...p,
          status: null,
          segments,
          tools: hasToolRow(p.tools, id)
            ? p.tools
            : upsertPreparingTool(p.tools, id, name, ""),
        };
      });
      break;
    }

    case "toolCallDelta": {
      const { block, text } = e.data;
      setPending((p) => {
        if (!p) return p;
        const i = toolSegmentIndex(p.segments, block);
        if (i < 0) return p;
        const seg = p.segments[i];
        if (seg.kind !== "tool") return p;
        const row = p.tools.find((t) => t.id === seg.id);
        // 参数只是给「准备中」那一行展示用；真正执行时以 `toolCall` 的解析值为准。
        return {
          ...p,
          tools: row
            ? patchTool(p.tools, seg.id, { arguments: (row.arguments ?? "") + text })
            : p.tools,
        };
      });
      break;
    }

    case "toolCallEnd": {
      const { block, id, name, arguments: args } = e.data;
      setPending((p) => {
        if (!p) return p;
        const i = toolSegmentIndex(p.segments, block);
        const oldId =
          i >= 0 && p.segments[i].kind === "tool"
            ? (p.segments[i] as { id: string }).id
            : id;
        return {
          ...p,
          segments: renameToolSegment(p.segments, block, id),
          tools: finishPreparingTool(p.tools, oldId, id, name, args),
        };
      });
      break;
    }

    case "done":
      setLastStats(e.data.stats);
      setPending((p) =>
        p
          ? {
              ...p,
              streaming: false,
              stats: e.data.stats,
              // 流结束时还没等到执行的调用（典型是撞了长度上限，参数只流了一半）：
              // 不能再挂着「准备中」转圈，也不能假装它就失败了。
              tools: p.tools.map((t) =>
                t.outcome === "preparing"
                  ? {
                      ...t,
                      outcome: "failed",
                      summary: t.summary || "模型没有执行这次调用（流已结束）",
                    }
                  : t,
              ),
            }
          : p,
      );
      break;

    case "failed":
      marks.failure = e.data.message;
      setPending((p) =>
        p
          ? {
              ...p,
              streaming: false,
              error: e.data.message,
              tools: p.tools.map((t) =>
                t.outcome === "preparing"
                  ? {
                      ...t,
                      outcome: "failed",
                      summary: t.summary || "模型没有执行这次调用（流已结束）",
                    }
                  : t,
              ),
            }
          : p,
      );
      break;

    // ── 下面六条：工具事件。大部分只在深度AI 那条路上出现 ──
    //
    // `toolCall` / `toolResult` 例外：基础对话的联网预检索也会发（`source: web`），
    // 因为那一步同样是「执行之前先说一声」，界面不能让用户对着空白等十几秒。

    case "toolCall":
      // 这条事件是在执行**之前**发的（一次搜索能跑十几秒），所以先插一行「运行中」，
      // 结果回来再补结局。按顺序插到末尾，用户看到的就是它实际干活的顺序。
      //
      // 参数可能是 `null`（模型给的原文不是合法 JSON，解析不出来），那时候显示成
      // 空——轨迹里留着原文，折叠块会把原文打出来。
      setPending((p) => {
        if (!p) return p;
        const args =
          e.data.args == null ? "" : JSON.stringify(e.data.args);
        // 深度AI 那条路：模型先报了调用内容（上面那组 toolCall* 已经建好行和块），
        // 这里只把它从「准备中」升级成「运行中」。基础对话的联网预检索没有那组
        // 事件，直接建行建块——落库时它们也排在所有内容块之前。
        if (hasToolRow(p.tools, e.data.id)) {
          return {
            ...p,
            status: null,
            // 参数不是合法 JSON 时事件里是 null（`args` 上面已经归一成空串）。
            // **不能用它把这一行原有的参数文本冲成 undefined**：那份残缺原文
            // 正是用户唯一能看到的东西，而且在渲染里读 undefined 会把整个界面
            // 带崩（2026-12-02 白屏）。没有解析值就保留 `toolCallEnd` 给的原文。
            tools: patchTool(p.tools, e.data.id, {
              outcome: "running",
              ...(args ? { arguments: args } : {}),
            }),
          };
        }
        return {
          ...p,
          // 工具开始跑了，发送前的状态提示（如果有）已经过时。
          status: null,
          segments: insertSegment(p.segments, {
            kind: "tool",
            id: e.data.id,
            block: p.segments.length,
          }),
          tools: [
            ...p.tools,
            {
              id: e.data.id,
              name: e.data.name,
              arguments: args,
              outcome: "running",
              summary: "",
              durationMs: 0,
              // 是联网还是深度工具。深度AI 关着时界面只显示 `web` 那几条
              // （见 `MessageView` 的过滤），所以流里的这一份也得带上。
              source: e.data.source,
            },
          ],
        };
      });
      break;

    case "toolResult":
      setPending((p) =>
        p
          ? {
              ...p,
              tools: patchTool(p.tools, e.data.id, {
                outcome: e.data.ok ? "ok" : "failed",
                summary: e.data.summary,
                durationMs: e.data.durationMs,
                // 视频/配音的本地路径挂在这一行上，界面据此在消息结果区画视频卡片、
                // 在工具行里放试听。没有产物时是 `undefined`，不写进轨迹，和落库
                // 那份的形状一致。
                artifact: e.data.artifact,
                // 这次调用登记产出时带的路径（kivai_output）：工具行据此放定位图标。
                outputPath: e.data.outputPath,
                // 写工具的改动，界面在那一行下面折叠显示。没有就是 `undefined`。
                diff: e.data.diff,
                // 完整工具输出只给界面展开单步看；老后端不发就不覆盖。
                ...(e.data.output !== undefined
                  ? {
                      output: e.data.output,
                      outputTruncated: e.data.outputTruncated ?? false,
                    }
                  : {}),
              }),
            }
          : p,
      );
      break;

    case "toolProgress":
      // 视频轮询可能要几分钟，没有这条界面看起来就是卡死了。进度按 `id` 贴到
      // **这一条调用**上，不按工具名找——同名的调用可能不止一次。
      setPending((p) =>
        p
          ? {
              ...p,
              tools: patchTool(p.tools, e.data.id, {
                progress: e.data.progress,
                progressNote: e.data.note,
              }),
            }
          : p,
      );
      break;

    case "toolConfirm":
      // 这个工具要动磁盘或者跑命令，后端停在执行之前等用户点头。
      // 两件事一起做：
      //
      // 1. 轨迹里那一行从「运行中」改成「等你确认…」——它其实**还没在跑**，
      //    显示「运行中」会让用户以为一切都自动过去了。
      // 2. 弹框。**在这里关掉是关不掉的**：想脱身只能按 Esc，而那等于中断这一轮
      //    （见下面那条 Esc 链）——后端等的是一个答复，界面不能自己把框收走然后
      //    假装答复过了。
      setPending((p) =>
        p
          ? { ...p, tools: patchTool(p.tools, e.data.id, { outcome: "awaiting" }) }
          : p,
      );
      setConfirm({
        id: e.data.id,
        // 判据原样带下去，前端一个字都不推（见 `ConfirmAsk`）
        kind: e.data.kind,
        summary: e.data.summary,
        preview: e.data.preview,
        // 新建是 `null`、覆盖是一段旧内容、跑命令也是 `null`。原样带下去，
        // **不许**在这儿改成「非空判断」——判据是上面的 `kind`。
        existing: e.data.existing,
        // 这几个也原样带下去：它们是后端算的「那个按钮点了有没有用、上面写什么」，
        // 前端既不推、也不许用 `kind` 重算（推错的话按钮会在那儿但点了没反应）。
        canGrant: e.data.canGrant,
        grantLabel: e.data.grantLabel,
        canRemember: e.data.canRemember,
      });
      break;

    case "toolDenied":
      // 「没执行过」和「执行了但失败」是两件事，界面上要分开（见 `ToolRow`）
      setPending((p) =>
        p
          ? {
              ...p,
              tools: patchTool(p.tools, e.data.id, {
                outcome: "denied",
                summary: e.data.reason,
              }),
            }
          : p,
      );
      break;

    case "toolRound":
      setPending((p) => (p ? { ...p, round: { index: e.data.index } } : p));
      break;
  }
}
