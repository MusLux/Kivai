import type { AttachmentArg } from "../types";
import { XIcon } from "./icons";

/** 输入框上方「待发」队列里的一条。只在内存里活着，不落库。 */
export interface QueuedDraft {
  id: string;
  text: string;
  attachments: AttachmentArg[];
}

/**
 * 生成中按回车排进来的消息。
 *
 * 当前这一轮正常结束后，App 会自动逐条作为下一轮发出去；这里只负责显示、
 * 单条取回/丢弃和全部取回。用「待发」而不是「排队中」——后者已经是后端
 * 限流等待（`queuedAheadBySession`）的说法，两者不是一回事。
 */
export function OutboxBar({
  items,
  paused,
  onRestore,
  onRemove,
  onRestoreAll,
}: {
  items: QueuedDraft[];
  /** 上一轮没正常结束（停止/失败）：这些不会自动发，等用户处理。 */
  paused: boolean;
  onRestore: (id: string) => void;
  onRemove: (id: string) => void;
  onRestoreAll: () => void;
}) {
  if (items.length === 0) return null;

  return (
    <div className="mx-auto w-full max-w-[812px] px-4 pb-1.5 text-[12px] text-muted">
      <div className="mb-1 flex items-center gap-2 px-1">
        <span className="shrink-0 font-medium text-ink">待发</span>
        {paused ? (
          <span className="min-w-0 flex-1 truncate text-[11px]">
            上一轮没有正常结束，未自动发送
          </span>
        ) : (
          <span className="min-w-0 flex-1 truncate text-[11px]">
            这一轮结束后按顺序发出
          </span>
        )}
        {items.length > 1 && (
          <button
            type="button"
            onClick={onRestoreAll}
            className="ml-auto shrink-0 cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-accent transition-colors hover:bg-accent-soft"
          >
            全部取回
          </button>
        )}
      </div>
      <div className="space-y-1">
        {items.map((item) => (
          <div
            key={item.id}
            className="flex items-center gap-2 rounded-lg border border-line/60 bg-panel/60 px-2.5 py-1"
          >
            <span className="min-w-0 flex-1 truncate text-ink/80">
              {item.text.trim() || "（只带附件）"}
            </span>
            {item.attachments.length > 0 && (
              <span className="shrink-0 text-[11px]">
                · {item.attachments.length} 个附件
              </span>
            )}
            <button
              type="button"
              onClick={() => onRestore(item.id)}
              className="shrink-0 cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-accent transition-colors hover:bg-accent-soft"
            >
              取回
            </button>
            <button
              type="button"
              onClick={() => onRemove(item.id)}
              className="flex h-4 w-4 shrink-0 cursor-pointer items-center justify-center rounded text-muted opacity-70 transition-opacity hover:opacity-100"
              aria-label="丢弃这条待发消息"
            >
              <XIcon className="h-3 w-3" />
            </button>
          </div>
        ))}
      </div>
    </div>
  );
}
