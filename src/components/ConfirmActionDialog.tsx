import { useState, type ReactNode } from "react";
import { errText } from "../lib/ipc";
import { XIcon } from "./icons";

/**
 * 危险操作确认框的统一外壳（会话删除 / 项目归档 / 项目删除共用）。
 *
 * 标题和正文由调用方给，但框体、错误条、按钮位置、忙碌文案只有这一份：
 * 删除会话和删除项目在用户眼里必须是同一套东西，各写一份迟早走样。
 *
 * 用户 2026-11-18 定：会话删除窗口照项目删除窗口的样式来。
 */
export function ConfirmActionDialog({
  title,
  actionLabel,
  busyLabel,
  tone,
  icon,
  onCancel,
  onConfirm,
  children,
}: {
  title: string;
  /** 确认按钮的文字，比如「删除」「归档」。 */
  actionLabel: string;
  /** 请求进行中时按钮上的文字，比如「删除中…」。 */
  busyLabel: string;
  /** danger = 红色主按钮；accent = 强调色主按钮（归档这种可恢复的操作）。 */
  tone: "danger" | "accent";
  /** 确认按钮左侧的图标。 */
  icon: ReactNode;
  onCancel: () => void;
  /** 抛出来的错误显示在框里；成功后由调用方关框。 */
  onConfirm: () => Promise<void>;
  /** 正文：说清楚会发生什么、什么不会发生。 */
  children: ReactNode;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function run() {
    setBusy(true);
    setError(null);
    try {
      await onConfirm();
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div className="dialog-card w-[480px] rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex min-w-0 items-center justify-between border-b border-line px-4 py-3">
          <span className="min-w-0 flex-1 truncate font-semibold" data-tip={title}>
            {title}
          </span>
          <button
            onClick={onCancel}
            className="shrink-0 cursor-pointer text-muted hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-4 w-4" />
          </button>
        </div>

        <div className="space-y-3 p-4 text-[12px] leading-relaxed">
          {children}

          {error && (
            <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
              {error}
            </div>
          )}

          {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）。 */}
          <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
            <button
              onClick={onCancel}
              disabled={busy}
              className="flex cursor-pointer items-center gap-1.5 rounded border border-line px-3 py-1.5 text-[12px] hover:bg-panel disabled:cursor-not-allowed disabled:opacity-50"
            >
              <XIcon className="h-3.5 w-3.5" />
              取消
            </button>
            <button
              onClick={() => void run()}
              disabled={busy}
              className={`flex cursor-pointer items-center gap-1.5 rounded px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50 ${
                tone === "accent" ? "bg-accent" : "bg-danger"
              }`}
            >
              {icon}
              {busy ? busyLabel : actionLabel}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
