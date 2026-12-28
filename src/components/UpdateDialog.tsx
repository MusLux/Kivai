import { CheckIcon, XIcon } from "./icons";

/**
 * 「检查更新…」。
 *
 * 现在是单机版本：没有更新源，也没有在线检查的接口，所以这里只报「已是最新」，
 * 不假装发了一次请求。以后发布了更新服务，再把这一个框换成真正的检查结果。
 */
export function UpdateDialog({
  version,
  onClose,
}: {
  version: string;
  onClose: () => void;
}) {
  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div
        className="dialog-card w-[360px] overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl"
        data-surface="sheet"
      >
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">检查更新</span>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="flex flex-col items-center gap-2 px-5 py-7">
          <span className="flex h-9 w-9 items-center justify-center rounded-full bg-accent-soft text-accent">
            <CheckIcon className="h-4 w-4" />
          </span>
          <div className="text-[13px] font-medium">已是最新版本</div>
          <div className="text-[12px] text-muted">当前版本 {version}</div>
        </div>

        <div className="flex justify-end border-t border-line px-4 py-2.5">
          <button
            onClick={onClose}
            className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent"
          >
            关闭
          </button>
        </div>
      </div>
    </div>
  );
}
