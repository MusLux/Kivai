import {
  CheckIcon,
  CircleAlertIcon,
  InfoIcon,
  MicIcon,
  XIcon,
} from "./icons";

/** 输入框上方那条单槽状态行的形态。 */
export type StatusKind =
  | "compacting"
  | "subagent"
  | "voice"
  | "receipt"
  | "hint";

export interface StatusItem {
  id: number;
  kind: StatusKind;
  text: string;
  tone?: "neutral" | "accent" | "danger";
  /** 有值就按这个时间自动消失；`hint` 不带。 */
  ttlMs?: number;
  /** 需要用户照做时给一个动作；点完先清掉这一行。 */
  action?: { label: string; onClick: () => void };
}

/**
 * 输入框正上方的临时状态行。
 *
 * 只承载压缩、子 Agent、回执、语音和操作引导；生成/排队仍在顶部
 * `StatusBar`。一行一个槽位，新的直接替换旧的，不堆叠。
 */
export function StatusLine({
  status,
  onDismiss,
}: {
  status: StatusItem | null;
  onDismiss?: () => void;
}) {
  if (!status) return null;

  const accent =
    status.tone === "accent" ||
    status.kind === "compacting" ||
    status.kind === "subagent";
  const danger = status.tone === "danger";

  let glyph;
  if (status.kind === "receipt") {
    glyph = <CheckIcon className="h-3.5 w-3.5 text-accent" />;
  } else if (status.kind === "voice") {
    glyph = <MicIcon className="h-3.5 w-3.5 text-accent" />;
  } else if (status.kind === "hint") {
    glyph = danger ? (
      <CircleAlertIcon className="h-3.5 w-3.5 text-danger" />
    ) : (
      <InfoIcon className="h-3.5 w-3.5 text-muted" />
    );
  } else {
    glyph = (
      <span
        className={`h-1.5 w-1.5 rounded-full ${
          accent ? "bg-accent animate-pulse motion-reduce:animate-none" : "bg-muted"
        }`}
      />
    );
  }

  const tone = danger
    ? "text-danger"
    : status.kind === "receipt" || status.kind === "hint"
      ? "text-ink"
      : accent || status.kind === "voice"
        ? "text-accent"
        : "text-muted";

  return (
    <div
      className="mx-auto flex w-full max-w-[780px] items-center gap-2 px-1 text-[12px] leading-snug"
      role="status"
      aria-live="polite"
    >
      <span className="flex h-4 w-4 shrink-0 items-center justify-center">
        {glyph}
      </span>
      <span
        className={`min-w-0 flex-1 ${tone} ${
          status.kind === "hint"
            ? "selectable whitespace-pre-wrap break-words"
            : "truncate"
        }`}
      >
        {status.text}
      </span>
      {status.action && (
        <button
          type="button"
          onClick={() => {
            onDismiss?.();
            status.action?.onClick();
          }}
          className="shrink-0 cursor-pointer rounded px-1.5 py-0.5 text-[11px] font-medium text-accent transition-colors hover:bg-accent-soft"
        >
          {status.action.label}
        </button>
      )}
      {status.kind === "hint" && onDismiss && (
        <button
          type="button"
          onClick={onDismiss}
          className="flex h-4 w-4 shrink-0 cursor-pointer items-center justify-center rounded text-muted opacity-70 transition-opacity hover:opacity-100"
          aria-label="关闭提示"
        >
          <XIcon className="h-3 w-3" />
        </button>
      )}
    </div>
  );
}
