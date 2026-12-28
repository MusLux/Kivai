import { useEffect, useRef, useState } from "react";
import { api } from "../lib/ipc";
import type { CheckpointInfo, CheckpointPreview } from "../types";
import { fmtBytes } from "./MessageFiles";

/**
 * 「回滚」：把工作目录退回**某一次工具调用之前**。
 *
 * ## 它回滚的是什么
 *
 * 每次会改文件的工具调用（写/改/跑命令/终端/扩展动作）在**确认之后、
 * 执行之前**，后端会把整个工作目录记一份（`deep::checkpoints`）。所以列表里每一行
 * 代表的是「那一下动手之前」的状态；点「回滚到这份」就是让那一下以及它之后的所有
 * 改动都不算数。
 *
 * **只动文件**：聊天记录、工具轨迹、记忆、计划都不回滚。用户要的是「把代码退回去」，
 * 不是「当这几句话没说过」。
 *
 * ## 为什么要先给预览
 *
 * 回滚会**删掉**检查点之后新出现的文件（那是「退回去」的一部分）。只写一句
 * 「确定吗」的话，用户点下去之前根本不知道会丢什么。所以每选一份都先调
 * `preview_checkpoint`，把新建/覆盖/删除逐条摆出来——**和真正要落的动作是同一次
 * 计算**（后端 `preview` 和 `restore` 共用同一份对比），不是前端自己猜的。
 *
 * 有些文件当时就存不下（超过 8 MB、被锁住读不了），后来又被改了：这类没法还原，
 * 后端会放在 `conflicts` 里，**整次回滚直接拒掉**——悄悄跳过的话，用户会以为
 * 退回去了，其实没有。
 */
export function CheckpointDialog({
  sessionId,
  callIds,
  onClose,
}: {
  sessionId: string;
  /** 这条消息里的工具调用 id；后端按它们筛出相关的检查点。 */
  callIds: string[];
  onClose: () => void;
}) {
  const [items, setItems] = useState<CheckpointInfo[] | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [preview, setPreview] = useState<CheckpointPreview | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [done, setDone] = useState<string | null>(null);
  /** 点「回滚到这份」之后、真正调用之前的那一下确认。 */
  const [confirming, setConfirming] = useState(false);
  /** 用户可能连着点好几份；只认**最后一次**点的那份的预览。 */
  const previewSeq = useRef(0);

  useEffect(() => {
    let alive = true;
    api
      .listCheckpoints(sessionId, callIds)
      .then((list) => {
        if (!alive) return;
        setItems(list);
        if (list.length > 0) void pick(list[0].id);
      })
      .catch((e) => {
        if (alive) setError(msgOf(e));
      });
    return () => {
      alive = false;
    };
    // 这条对话框在打开期间只认第一份参数：它对应的就是这条消息。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function pick(id: string) {
    const seq = ++previewSeq.current;
    setSelected(id);
    setPreview(null);
    setError("");
    setConfirming(false);
    try {
      const p = await api.previewCheckpoint(sessionId, id);
      if (previewSeq.current === seq) setPreview(p);
    } catch (e) {
      if (previewSeq.current === seq) setError(msgOf(e));
    }
  }

  async function restore(id: string) {
    setBusy(true);
    setError("");
    try {
      const text = await api.restoreCheckpoint(sessionId, id);
      setDone(text);
      setConfirming(false);
    } catch (e) {
      setError(msgOf(e));
      setConfirming(false);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      className="dialog-backdrop fixed inset-0 z-50 flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
    >
      <div className="dialog-card flex max-h-full w-[720px] flex-col overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">
            {done ? "已经回滚" : "回滚到某一次调用之前"}
          </span>
          <button
            onClick={onClose}
            className="cursor-pointer text-[12px] text-muted hover:text-ink"
            data-tip="回滚不会在后台继续；关掉就是什么都没做"
          >
            关闭
          </button>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto p-4">
          {done ? (
            <>
              <div className="selectable whitespace-pre-wrap break-words rounded border border-accent/40 bg-accent-soft px-3 py-2 text-[13px] leading-relaxed text-accent">
                {done}
              </div>
              <div className="mt-2 text-[12px] leading-relaxed text-muted">
                工作目录里的文件已经退回去了；聊天记录、工具轨迹、记忆和计划都没有变。
                回滚之前的状态也记了一份，在列表里再点它就能退回来。
              </div>
            </>
          ) : (
            <>
              <div className="mb-2 text-[12px] leading-relaxed text-muted">
                下面每一项都是「它动手改文件**之前**」的那一刻。点一份看会变哪些文件，
                再决定退不退。只动工作目录里的文件，聊天记录和记忆不变。
              </div>

              {items === null && !error && (
                <div className="py-6 text-center text-[12px] text-muted">
                  正在找这条消息的检查点…
                </div>
              )}

              {items !== null && items.length === 0 && (
                <div className="py-6 text-center text-[12px] leading-relaxed text-muted">
                  这条消息里没有可以回滚的改动。
                  <br />
                  只有写过 / 改过文件（或跑过命令、终端）的调用才会留检查点。
                </div>
              )}

              {items !== null && items.length > 0 && (
                <div className="max-h-56 overflow-y-auto rounded border border-line">
                  {items.map((c, i) => (
                    <button
                      key={c.id}
                      onClick={() => void pick(c.id)}
                      className={`flex w-full cursor-pointer items-baseline gap-3 px-2.5 py-1.5 text-left text-[12px] ${
                        i > 0 ? "border-t border-line" : ""
                      } ${
                        selected === c.id
                          ? "bg-accent-soft text-accent"
                          : "hover:bg-panel"
                      }`}
                    >
                      <span className="shrink-0 text-muted">
                        {timeOf(c.createdNs)}
                      </span>
                      <span className="min-w-0 flex-1 truncate">
                        {toolLabel(c.tool)}
                      </span>
                      <span className="shrink-0 text-muted">
                        {c.files} 个文件 · {fmtBytes(c.bytes)}
                      </span>
                    </button>
                  ))}
                </div>
              )}

              {error && (
                <div className="mt-3 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] leading-relaxed text-danger">
                  {error}
                </div>
              )}

              {selected && !preview && !error && (
                <div className="mt-3 text-[12px] text-muted">正在算会变哪些文件…</div>
              )}

              {preview && (
                <div className="mt-3">
                  {preview.conflicts.length > 0 && (
                    <div className="mb-2 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] leading-relaxed text-danger">
                      <div className="font-medium">这份回滚不了：</div>
                      {preview.conflicts.map((c) => (
                        <div key={c} className="mt-0.5">
                          {c}
                        </div>
                      ))}
                      <div className="mt-1 text-muted">
                        当时这些文件就存不下（超过 8 MB 或读不了），现在又变了。
                        先把它们恢复成原样，或者找更早的一份检查点。
                      </div>
                    </div>
                  )}

                  {preview.actions.length === 0 ? (
                    <div className="rounded border border-line bg-panel px-2.5 py-2 text-[12px] leading-relaxed text-muted">
                      工作目录已经和这份检查点一样了，没有要改的。
                    </div>
                  ) : (
                    <>
                      <div className="mb-1 text-[11px] text-muted">
                        回滚会做这些（共 {preview.actions.length} 项，
                        写回 {fmtBytes(preview.totalBytes)}）：
                      </div>
                      <div className="max-h-64 overflow-y-auto rounded border border-line bg-tool font-mono text-[12px] leading-relaxed">
                        {preview.actions.map((a) => (
                          <div
                            key={`${a.kind}:${a.path}`}
                            className="flex items-baseline gap-2 border-b border-line/60 px-2.5 py-1 last:border-b-0"
                          >
                            <span
                              className={`w-10 shrink-0 ${
                                a.kind === "delete"
                                  ? "text-danger"
                                  : a.kind === "create"
                                    ? "text-accent"
                                    : "text-ink"
                              }`}
                            >
                              {a.kind === "delete"
                                ? "删除"
                                : a.kind === "create"
                                  ? "新建"
                                  : "覆盖"}
                            </span>
                            <span className="min-w-0 flex-1 truncate text-ink" data-tip={a.path}>
                              {a.path}
                            </span>
                            <span className="w-16 shrink-0 text-right text-muted">
                              {fmtBytes(a.size)}
                            </span>
                          </div>
                        ))}
                      </div>
                    </>
                  )}
                </div>
              )}
            </>
          )}
        </div>

        {!done && (
          <div className="flex items-center justify-between gap-3 border-t border-line px-4 py-3">
            <span className="text-[11px] leading-relaxed text-muted">
              {confirming
                ? "点下去之后会先给当前状态记一份，再按上面那份清单改回去。"
                : "回滚之前会先把现在的工作目录记一份，退错了还能再退回来。"}
            </span>
            <div className="flex shrink-0 gap-2">
              <button
                onClick={onClose}
                className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger"
              >
                取消
              </button>
              <button
                disabled={
                  busy ||
                  !preview ||
                  preview.conflicts.length > 0 ||
                  preview.actions.length === 0
                }
                onClick={() => {
                  if (!preview) return;
                  if (!confirming) {
                    setConfirming(true);
                    return;
                  }
                  void restore(preview.checkpoint.id);
                }}
                className="cursor-pointer rounded border border-accent bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:opacity-80 disabled:cursor-not-allowed disabled:border-line disabled:bg-transparent disabled:text-muted"
              >
                {busy
                  ? "正在回滚…"
                  : confirming
                    ? "确定，按上面这份改回去"
                    : "回滚到这份"}
              </button>
            </div>
          </div>
        )}

        {done && (
          <div className="flex justify-end border-t border-line px-4 py-3">
            <button
              onClick={onClose}
              className="cursor-pointer rounded border border-accent bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:opacity-80"
            >
              完成
            </button>
          </div>
        )}
      </div>
    </div>
  );
}

function msgOf(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : String(e);
}

function timeOf(ns: number): string {
  const d = new Date(ns / 1e6);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getMonth() + 1}月${d.getDate()}日 ${pad(d.getHours())}:${pad(
    d.getMinutes(),
  )}:${pad(d.getSeconds())}`;
}

/** 后端记的是工具名；这里翻成用户看得懂的动作。 */
function toolLabel(tool: string): string {
  switch (tool) {
    case "kivai_write_file":
      return "写文件之前";
    case "kivai_edit_file":
      return "修改文件之前";
    case "kivai_apply_patch":
      return "批量改动之前";
    case "kivai_run_command":
      return "跑命令之前";
    case "kivai_shell":
      return "终端命令之前";
    case "kivai_skill_draft":
      return "写技能草稿之前";
    default:
      return `${tool} 之前`;
  }
}
