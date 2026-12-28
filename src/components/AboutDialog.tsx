import { useState } from "react";
import { archLabel, osLabel, webviewVersion, windowsNtVersion } from "../lib/envInfo";
import { XIcon } from "./icons";

/**
 * 「关于 Kivai」。
 *
 * 版本信息分两种来源：Kivai / Tauri / 系统这些由后端 `app_info` 一起带回来，
 * WebView2 只能从 UA 里读（见 `lib/envInfo.ts`）。没有加「检查更新」的状态——
 * 那是另一个菜单项，这里只摆「现在是什么版本」。
 */
export function AboutDialog({
  version,
  tauriVersion,
  os,
  arch,
  onClose,
}: {
  version: string;
  tauriVersion: string;
  os: string;
  arch: string;
  onClose: () => void;
}) {
  const [copied, setCopied] = useState(false);
  const nt = windowsNtVersion();
  const rows: [string, string][] = [
    ["Kivai", `v${version}`],
    ["Tauri", `v${tauriVersion}`],
    ["WebView2", webviewVersion()],
    ["系统", `${osLabel(os)}${nt ? `（NT ${nt}）` : ""} · ${archLabel(arch)}`],
  ];

  async function copy() {
    try {
      await navigator.clipboard.writeText(rows.map(([k, v]) => `${k}: ${v}`).join("\n"));
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    } catch {
      /* 剪贴板不可用就算了 */
    }
  }

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div
        className="dialog-card w-[420px] overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl"
        data-surface="sheet"
      >
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">关于 Kivai</span>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="flex items-center gap-4 px-5 py-5">
          <img
            src="/logo-transparent.png"
            alt=""
            draggable={false}
            className="h-14 w-14 shrink-0"
          />
          <div className="min-w-0">
            <div className="text-base font-semibold tracking-wide">Kivai（开元）</div>
            <div className="mt-0.5 text-[12px] text-muted">AI 对话与桌面操作工具</div>
          </div>
        </div>

        <div className="border-t border-line/60 px-5 py-3">
          {rows.map(([k, v]) => (
            <div key={k} className="flex items-baseline gap-3 py-1 text-[12px]">
              <span className="w-20 shrink-0 text-muted">{k}</span>
              <span className="selectable min-w-0 flex-1 break-all font-mono text-ink">
                {v}
              </span>
            </div>
          ))}
        </div>

        <div className="flex items-center justify-between border-t border-line px-4 py-2.5">
          <button
            onClick={() => void copy()}
            className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent"
            data-tip="把上面几行复制下来，反馈问题的时候一起带上"
          >
            {copied ? "已复制" : "复制版本信息"}
          </button>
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
