import { CircleAlertIcon, XIcon } from "./icons";

/**
 * 输入框上方的单槽错误卡片。
 *
 * 只承载不落进对话的操作失败；中性底，红色只落在图标上，不自动消失。
 */
export function ErrorCard({
  text,
  onDismiss,
}: {
  text: string;
  onDismiss: () => void;
}) {
  return (
    <div
      className="dialog-card mx-auto flex w-full max-w-[780px] items-start gap-2.5 rounded-xl border border-line bg-panel px-3.5 py-2.5 text-[12px] leading-relaxed shadow-lg shadow-black/10"
      role="alert"
      aria-live="assertive"
    >
      <CircleAlertIcon className="mt-0.5 h-4 w-4 shrink-0 text-danger" />
      <span className="min-w-0 flex-1 selectable whitespace-pre-wrap break-words text-ink">
        {text}
      </span>
      <button
        type="button"
        onClick={onDismiss}
        className="mt-0.5 flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted transition-colors hover:bg-hover hover:text-ink"
        aria-label="关闭提示"
      >
        <XIcon className="h-3.5 w-3.5" />
      </button>
    </div>
  );
}
