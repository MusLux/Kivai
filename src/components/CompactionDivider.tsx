import { useState } from "react";
import type { CompactionBoundary } from "../types";

/**
 * 压缩边界：挂在锚点消息下面的一条分隔线。点一下展开**当时那份**摘要。
 *
 * 数据来自后端持久化的 `session_compactions`，不是从当前摘要水位线推出来的：
 * 每次压缩（自动/溢出/手动）都有一条，行内压缩、历史里的旧边界都能显示。
 * 不另起助手消息气泡，也不提供「压缩」按钮——手动入口仍是 `/compress`。
 */
export function CompactionDivider({
  boundary,
}: {
  boundary: CompactionBoundary;
}) {
  const [open, setOpen] = useState(false);
  const partial = boundary.anchorToolRoundSeq !== null;
  const sourceLabel =
    boundary.source === "auto"
      ? "自动压缩"
      : boundary.source === "overflow"
        ? "上下文溢出后压缩"
        : boundary.source === "manual"
          ? "手动压缩"
          : boundary.source === "legacy"
            ? "旧版压缩"
            : "压缩";
  return (
    <div className="my-3">
      <div className="flex items-center gap-2 px-5 text-[11px] text-muted">
        <div className="h-px flex-1 bg-line" />
        <button
          type="button"
          onClick={() => setOpen((v) => !v)}
          className="flex shrink-0 cursor-pointer items-center gap-1.5 rounded-full border border-line bg-panel px-2.5 py-0.5 hover:border-accent hover:text-accent"
          title={`${sourceLabel} · 查看压缩摘要`}
        >
          <span>
            以上 {boundary.coveredCount} 条已压缩
            {partial ? "（含较早执行记录）" : ""}
          </span>
          <span className="text-accent">{open ? "收起" : "查看摘要"}</span>
        </button>
        <div className="h-px flex-1 bg-line" />
      </div>
      {open && (
        <div className="mx-5 mt-2 rounded-md border border-line bg-panel px-3 py-2 text-[12px] leading-relaxed">
          <div className="mb-1 text-[11px] text-muted">
            较早的消息{partial ? "和本轮较早的执行记录" : ""}
            发给模型时由这段摘要代替，原文仍在库里。
            输入 <span className="font-mono text-ink">/uncompress</span>{" "}
            可恢复完整历史。
          </div>
          <div className="max-h-64 selectable overflow-x-hidden overflow-y-auto whitespace-pre-wrap break-words text-ink">
            {boundary.summary}
          </div>
        </div>
      )}
    </div>
  );
}
