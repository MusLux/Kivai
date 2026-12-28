import { useState } from "react";
import { archLabel, osLabel, webviewVersion } from "../lib/envInfo";
import { XIcon } from "./icons";

/**
 * 「意见反馈」。
 *
 * 现在没有直连的反馈服务器，所以这里不做「发送」——那要么是个假按钮，要么
 * 得悄悄把内容送到某个地方。做成**复制**：用户把遇到的问题写下来，复制出去的
 * 那段会带上版本和系统信息，粘到聊天窗口或邮件里发出去即可。
 *
 * 这一点在框里明说，不然用户会以为点完就发出去了。
 */
export function FeedbackDialog({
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
  const [text, setText] = useState("");
  const [copied, setCopied] = useState(false);
  const ready = text.trim().length > 0;

  async function copy() {
    if (!ready) return;
    const body = [
      "【Kivai 反馈】",
      `版本：${version}（Tauri ${tauriVersion}）`,
      `系统：${osLabel(os)} · ${archLabel(arch)}`,
      `WebView2：${webviewVersion()}`,
      "",
      text.trim(),
    ].join("\n");
    try {
      await navigator.clipboard.writeText(body);
      setCopied(true);
      setTimeout(() => setCopied(false), 1600);
    } catch {
      /* 剪贴板不可用就算了，用户还可以手选文字 */
    }
  }

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div
        className="dialog-card w-[520px] overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl"
        data-surface="sheet"
      >
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">意见反馈</span>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="p-4">
          <div className="mb-2 text-[12px] leading-relaxed text-muted">
            目前没有直连的反馈服务器：写完后点「复制反馈内容」，粘贴到聊天窗口或邮件里
            发给开发者即可。复制出去的内容会带上版本、系统和 WebView2 信息，方便定位问题。
          </div>
          <textarea
            autoFocus
            value={text}
            onChange={(e) => setText(e.target.value)}
            rows={7}
            placeholder="遇到了什么问题？做了什么操作、期望看到什么、实际看到什么。"
            className="selectable w-full resize-none rounded-md border border-line bg-canvas px-3 py-2 text-[13px] leading-relaxed outline-none focus:border-accent"
          />
        </div>

        <div className="flex items-center justify-between border-t border-line px-4 py-2.5">
          <span className="text-[11px] text-muted">{text.trim().length} 字</span>
          <div className="flex items-center gap-2">
            <button
              onClick={onClose}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent"
            >
              取消
            </button>
            <button
              disabled={!ready}
              onClick={() => void copy()}
              className="cursor-pointer rounded border border-accent bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:opacity-80 disabled:cursor-not-allowed disabled:opacity-40"
            >
              {copied ? "已复制" : "复制反馈内容"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
