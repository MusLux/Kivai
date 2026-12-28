/**
 * 「这个本地 MCP 插件会启动什么」的确认框。
 *
 * 两处用它：装包前先看一眼命令；第一次打开开关前再确认一次。确认的是
 * **这份命令 + 这个包目录**（后端记的是命令哈希和规范化后的包根），命令改过、
 * 包挪过地方都会重新问。
 *
 * 它不是能力授权框：能力授权管的是「扩展能用宿主的哪些能力」，这里管的是
 * 「用户知不知道马上要跑一个外部程序」。两个都要过，顺序是先确认命令、再授权能力。
 */

import { CircleAlertIcon, XIcon } from "./icons";

export interface McpPreviewData {
  /** 给人看的名字（插件清单里的 `name`）。 */
  name: string;
  command: string;
  args: string[];
  /** 只给键名。值可能是密钥，不往这里送。 */
  envNames: string[];
}

export function McpApprovalDialog({
  title,
  intro,
  preview,
  confirmLabel,
  onCancel,
  onConfirm,
}: {
  title: string;
  intro: string;
  preview: McpPreviewData;
  confirmLabel: string;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const line = [preview.command, ...preview.args].filter(Boolean).join(" ");

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div className="dialog-card w-[560px] rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">{title}</span>
          <button
            onClick={onCancel}
            className="cursor-pointer text-muted hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-4 w-4" />
          </button>
        </div>

        <div className="space-y-3 p-4 text-[12px] leading-relaxed">
          <div>{intro}</div>

          <div className="rounded-md border border-line bg-panel p-3">
            <div className="mb-1 text-muted">「{preview.name}」会在这个包自己的目录里运行：</div>
            <div className="select-all break-all font-mono text-[12px] text-ink">{line || "（没有启动命令）"}</div>
            {preview.envNames.length > 0 && (
              <div className="mt-2 text-muted">
                环境变量：<span className="font-mono">{preview.envNames.join("、")}</span>
              </div>
            )}
          </div>

          <div className="flex items-start gap-2 rounded-md border border-danger/40 bg-danger/10 p-3 text-muted">
            <CircleAlertIcon className="mt-0.5 h-4 w-4 flex-none text-danger" />
            <div>
              这是一个外部程序，它能访问什么、会不会读写文件，Kivai 不知道。命令或包的位置
              变了会重新问一次。
            </div>
          </div>
        </div>

        <div className="flex justify-end gap-2 border-t border-line px-4 py-3">
          <button
            onClick={onCancel}
            className="cursor-pointer rounded-md border border-line px-3 py-1.5 text-[12px] text-muted hover:text-ink"
          >
            取消
          </button>
          <button
            onClick={onConfirm}
            autoFocus
            className="cursor-pointer rounded-md border border-accent bg-accent px-3 py-1.5 text-[12px] font-semibold text-white hover:opacity-90"
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
