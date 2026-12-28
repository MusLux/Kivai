import { useEffect, useRef } from "react";
import { XIcon } from "./icons";

/**
 * 一条界面提示。
 *
 * **来源决定挂在哪**：技能、子 Agent、记忆、产出这些提示由各自的界面渲染，
 * 不再跑到对话底下的全局横幅里。
 *
 * **性质决定怎么消失**：
 * - `info` 是「做完了」这类回执，几秒后自己走，不给叉——不值得用户动手；
 * - `info + sticky` 是需要用户照做的说明（先打开会话、先选模型……），留着，
 *   等用户看完自己叉掉；
 * - `error` 是出事了，必须留着，由用户叉掉。
 */
export interface NoticeData {
  kind: "error" | "info";
  text: string;
  /** 信息类提示也留住，不自动消失。 */
  sticky?: boolean;
}

const INFO_MS = 3000;

export function Notice({
  notice,
  onDismiss,
  className = "",
}: {
  notice: NoticeData;
  onDismiss: () => void;
  className?: string;
}) {
  const dismiss = useRef(onDismiss);
  dismiss.current = onDismiss;

  const stays = notice.kind === "error" || notice.sticky === true;
  useEffect(() => {
    if (stays) return;
    const timer = window.setTimeout(() => dismiss.current(), INFO_MS);
    return () => window.clearTimeout(timer);
  }, [notice.kind, notice.text, notice.sticky, stays]);

  const tone =
    notice.kind === "error"
      ? "border-danger/40 bg-danger/5 text-danger"
      : "border-accent/40 bg-accent-soft/40 text-ink";

  return (
    <div
      role="status"
      aria-live="polite"
      className={`flex items-start gap-2 rounded-md border px-2.5 py-2 text-[12px] leading-relaxed ${tone} ${className}`}
    >
      <span className="min-w-0 flex-1 selectable whitespace-pre-wrap break-words">
        {notice.text}
      </span>
      {stays && (
        <button
          onClick={onDismiss}
          className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded opacity-70 hover:bg-hover hover:opacity-100"
          data-tip="知道了"
          aria-label="知道了"
        >
          <XIcon className="h-3.5 w-3.5" />
        </button>
      )}
    </div>
  );
}
