import { useState } from "react";
import { errText } from "../lib/ipc";
import { CircleAlertIcon, XIcon } from "./icons";

/**
 * 「确认启用完全权限？」——三档权限里唯一需要用户亲手点头的一次。
 *
 * ## 为什么它必须存在
 *
 * 完全权限去掉两层软门禁：**所有确认框**和**工作目录包含**。选它之后 AI 可以读写
 * 这台电脑上任意位置、跑任意命令、装软件、改系统设置，而**每一步都不会再问**。
 * 它还多一个 `kivai_browser`：只驱动已经打开的浏览器工具（导航、标签页），
 * 不读页面内容、不能点击或输入。这和「默认权限」不是程度差别，是性质差别——
 * 所以不能让它在菜单里点一下就生效。
 *
 * ## 它不改任何状态
 *
 * 勾选、点「启用完全权限」只是把意图交给 `App`，真正写库的是后端
 * `set_permission_mode`（那里还会再核一次「深度AI 开着没有」）。取消 / 点背景 /
 * 按 Esc 都只是关掉框：模式一个字都不动。
 *
 * ## 硬边界没有消失
 *
 * 这里写的是「确认」和「位置范围」两层。程序白名单/黑名单、扩展能力声明、
 * 窗口归属、`permission.allow` 保护、UAC 仍然在，别在文案里把它们说成
 * 「什么都能做」——用户会以为连这些也被放开了。
 */
export function PermissionDialog({
  onCancel,
  onConfirm,
}: {
  onCancel: () => void;
  /** 成功由 `App` 关框；这里只负责在执行期间禁用按钮、把失败显示在框里。 */
  onConfirm: () => Promise<void>;
}) {
  const [understood, setUnderstood] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function confirm() {
    if (!understood || busy) return;
    setBusy(true);
    setError(null);
    try {
      await onConfirm();
    } catch (e) {
      // 失败**不关框**：用户刚勾完「我了解风险」，这时框自己消失、模式又没改成，
      // 他只会以为已经生效了。把原因留在原地，让他决定重试还是取消。
      setError(errText(e));
      setBusy(false);
    }
  }

  return (
    <div
      className="dialog-backdrop fixed inset-0 z-50 flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onCancel();
      }}
    >
      <div className="dialog-card w-[460px] max-w-full overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center gap-2 px-4 pt-4">
          {/* 警告图标在前、标题紧跟在后面，同一行（用户 2026-12-18 定的）；× 靠最右。 */}
          <span className="flex size-9 shrink-0 items-center justify-center rounded-full bg-danger/10 text-danger">
            <CircleAlertIcon className="h-5 w-5" />
          </span>
          <div className="text-[15px] font-semibold text-ink">确认启用完全权限？</div>
          <button
            onClick={onCancel}
            disabled={busy}
            className="ml-auto flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink disabled:opacity-50"
            data-tip="取消（按 esc 也可以）"
            aria-label="取消"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="px-4 pb-4 pt-3 text-[12px] leading-relaxed">
          <p className="text-muted">
            完全权限会大幅减少确认步骤，允许 AI
            <strong className="text-ink">直接执行敏感操作</strong>
            ：读写、创建、删除、移动、覆盖这台电脑上任意位置的文件，运行命令、安装软件、
            更改系统设置，包括 MCP 工具和扩展动作，都<strong className="text-ink">不再弹确认框</strong>。
          </p>
          <p className="mt-2 text-muted">
            还会允许 AI 操作 Kivai 浏览器工具：打开网址、前进/后退/刷新、新建/切换/关闭
            标签页（点击页面元素、输入文字仍然不行）。看页面内容仍然需要你明确要求。
          </p>
          <p className="mt-2 text-muted">
            仅在完全信任当前任务时启用。程序白名单、扩展能力声明、浏览器页面需你明确
            要求、系统 UAC 等硬边界仍然有效。
          </p>

          {error && (
            <div className="mt-2 rounded border border-danger/50 px-2.5 py-2 text-danger">
              {error}
            </div>
          )}

          <label className="mt-3 flex cursor-pointer items-start gap-2 rounded border border-line px-2.5 py-2 transition-colors hover:bg-panel/70">
            <input
              type="checkbox"
              checked={understood}
              disabled={busy}
              onChange={(e) => setUnderstood(e.target.checked)}
              className="mt-0.5"
            />
            <span className="text-ink">我已了解风险，并愿意继续</span>
          </label>
        </div>

        <div className="flex justify-end gap-2 border-t border-line px-4 py-3">
          <button
            onClick={onCancel}
            disabled={busy}
            className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:opacity-50"
          >
            取消
          </button>
          <button
            onClick={() => void confirm()}
            disabled={!understood || busy}
            className="cursor-pointer rounded border border-danger bg-danger px-2.5 py-1 text-[12px] text-canvas hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
          >
            {busy ? "正在启用…" : "启用完全权限"}
          </button>
        </div>
      </div>
    </div>
  );
}
