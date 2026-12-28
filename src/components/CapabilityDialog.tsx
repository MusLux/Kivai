import { useEffect, useState } from "react";
import { api, errText } from "../lib/ipc";
import type { CapabilityDetail } from "../types";
import { XIcon } from "./icons";

/**
 * 扩展能力授权框 —— **这个包能用宿主的哪些能力**。
 *
 * ## 授权的是能力，不是某一次动作
 *
 * 清单里的 `capabilities` 和动作推断出来的是**请求**：它想读文件、想跑程序、
 * 想转发给原生工具。真正生效要用户在这里逐项点头，而且清单哈希改过一次，
 * 旧授权就整体作废、重新问一遍（和确认策略同一套生命周期）。
 *
 * ## 它只决定「能不能」，不决定「问不问」
 *
 * 勾上 `fs.write` 只代表这个扩展**允许**写文件；写的时候还弹不弹确认框，
 * 由第 4 层的确认策略和工具自己的判据决定。反过来，确认策略放行得再多，
 * 也越不过这里没勾的能力——两层各管一件事。
 *
 * ## 内置包和用户包同一张表
 *
 * 这里的每一项判据都不看包是不是内置的。内置包在本对话框里一样能授权；
 * 界面不给改的只是「移除 / 换模块」。
 *
 * ## 关闭 = 什么也没发生
 *
 * 取消/点背景/按 Esc 都不写授权、不动开关。一次都没授权过的插件在加载时
 * 会被后端落成关（`capability::disable_without_grant`），所以不存在
 * 「开着但待授权」的半开状态。
 */
export function CapabilityDialog({
  sessionId,
  extensionId,
  onClose,
  onApproved,
}: {
  /** 当前会话：授权本身全局生效，这个只用来按会话算动作能不能执行（数据边界）。 */
  sessionId: string | null;
  extensionId: string;
  onClose: () => void;
  /** 保存成功：把后端算好的新状态回给管理器，并关框。 */
  onApproved: (detail: CapabilityDetail) => void;
}) {
  const [detail, setDetail] = useState<CapabilityDetail | null>(null);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [validity, setValidity] = useState<"always" | "session">("always");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    setError(null);
    api
      .extensionCapabilityStatus(sessionId, extensionId)
      .then((d) => {
        if (!alive) return;
        setDetail(d);
        const grantable = d.requested.filter((c) => c.needsGrant);
        const granted = grantable.filter((c) => c.granted).map((c) => c.id);
        // 已有授权就照它回显；没有就把这个包请求的能力先全部预选，让用户
        // 从这里开始逐项取消，而不是从一张全空的表开始猜。
        setPicked(new Set(granted.length ? granted : grantable.map((c) => c.id)));
        // 只打开看一眼就保存的话，别把「仅本次运行」悄悄升成永久。
        setValidity(d.validity ?? "always");
      })
      .catch((e) => {
        if (alive) setError(errText(e));
      });
    return () => {
      alive = false;
    };
  }, [sessionId, extensionId]);

  function toggle(id: string) {
    setPicked((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  async function save() {
    if (!detail) return;
    if (picked.size === 0) {
      setError("至少要勾一项能力；一项都不勾，这个扩展什么也做不了。");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const next = await api.extensionCapabilityApprove(
        sessionId,
        extensionId,
        detail.requested.filter((c) => picked.has(c.id)).map((c) => c.id),
        validity,
      );
      onApproved(next);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  const grantable = detail?.requested.filter((c) => c.needsGrant) ?? [];
  const legacy = detail?.requested.filter((c) => !c.needsGrant) ?? [];

  return (
    <div
      className="dialog-backdrop fixed inset-0 z-50 flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
    >
      <div className="dialog-card flex max-h-full w-[640px] flex-col overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">
            {detail ? `扩展能力：${detail.name}` : "扩展能力：授权"}
          </span>
          <button
            onClick={onClose}
            disabled={busy}
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink disabled:opacity-50"
            data-tip="取消（按 esc 也可以）"
            aria-label="取消"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto p-4 text-[12px] leading-relaxed">
          <div className="rounded border border-line bg-panel px-2.5 py-2 text-muted">
            勾上的是这个扩展<strong className="text-ink">允许</strong>使用的能力。
            它仍然只决定「能不能」：每次执行时问不问，由确认策略和工具自己的判据决定。
            没勾的能力，用到它的动作会直接拒绝；已经授的能力照常可用。
            <br />
            授权跟着清单走：`extension.json` 改一次，旧授权整体作废，需要重新确认。
          </div>

          {detail?.manifestChanged && (
            <div className="mt-2 rounded border border-danger/50 px-2.5 py-2 text-danger">
              这个扩展的清单改过了，之前的授权已经作废。请重新看一遍下面的能力。
            </div>
          )}

          {error && (
            <div className="mt-2 rounded border border-danger/50 px-2.5 py-2 text-danger">
              {error}
            </div>
          )}

          {!detail && !error && (
            <div className="mt-3 text-muted">正在读取这个扩展的能力…</div>
          )}

          {detail && grantable.length > 0 && (
            <div className="mt-3 space-y-1">
              {grantable.map((c) => {
                const on = picked.has(c.id);
                return (
                  <label
                    key={c.id}
                    className={`flex cursor-pointer items-start gap-2 rounded border px-2.5 py-2 transition-colors ${
                      on
                        ? "border-accent/50 bg-accent-soft/40"
                        : "border-line hover:bg-panel/70"
                    }`}
                  >
                    <input
                      type="checkbox"
                      checked={on}
                      disabled={busy}
                      onChange={() => toggle(c.id)}
                      className="mt-0.5 accent-current"
                    />
                    <span className="min-w-0 flex-1">
                      <span className="flex flex-wrap items-center gap-1.5">
                        <span className="font-medium text-ink">{c.title}</span>
                        <span className="font-mono text-[10px] text-muted">{c.id}</span>
                        {c.declared ? (
                          <span className="rounded border border-line px-1 text-[10px] text-muted">
                            清单声明
                          </span>
                        ) : (
                          <span className="rounded border border-line px-1 text-[10px] text-muted">
                            动作需要
                          </span>
                        )}
                      </span>
                      <span className="mt-0.5 block text-[11px] text-muted">
                        {c.description}
                      </span>
                      {!c.declared && c.inferredBy.length > 0 && (
                        <span className="mt-0.5 block text-[11px] text-muted">
                          由动作「{c.inferredBy.join("」「")}」需要
                        </span>
                      )}
                    </span>
                  </label>
                );
              })}
            </div>
          )}

          {detail && grantable.length === 0 && (
            <div className="mt-3 text-muted">这个扩展没有需要单独授权的能力。</div>
          )}

          {legacy.length > 0 && (
            <div className="mt-3">
              <div className="mb-1 text-[11px] text-muted">由既有机制管理（这里只展示）：</div>
              <div className="space-y-1">
                {legacy.map((c) => (
                  <div
                    key={c.id}
                    className="flex items-start gap-2 rounded border border-line/70 px-2.5 py-1.5 text-muted"
                  >
                    <span className="min-w-0 flex-1">
                      <span className="font-mono text-[10px]">{c.id}</span>
                      <span className="ml-1.5 text-[11px]">{c.title}</span>
                    </span>
                    <span className="shrink-0 text-[10px]">无需授权</span>
                  </div>
                ))}
              </div>
            </div>
          )}

          {detail && grantable.length > 0 && (
            <>
              <div className="mt-4 mb-1 text-[12px] text-muted">授权有效期：</div>
              <div className="space-y-1">
                <label className="flex cursor-pointer items-start gap-2">
                  <input
                    type="radio"
                    name="capability-validity"
                    checked={validity === "always"}
                    disabled={busy}
                    onChange={() => setValidity("always")}
                    className="mt-0.5"
                  />
                  <span>
                    <span className="text-ink">一直有效</span>
                    <span className="ml-1 text-[11px] text-muted">
                      清单再改一次就作废，要重新确认。
                    </span>
                  </span>
                </label>
                <label className="flex cursor-pointer items-start gap-2">
                  <input
                    type="radio"
                    name="capability-validity"
                    checked={validity === "session"}
                    disabled={busy}
                    onChange={() => setValidity("session")}
                    className="mt-0.5"
                  />
                  <span>
                    <span className="text-ink">仅本次运行</span>
                    <span className="ml-1 text-[11px] text-muted">
                      关掉 Kivai 就失效，下次启动要重新确认。
                    </span>
                  </span>
                </label>
              </div>
            </>
          )}
        </div>

        <div className="flex items-center justify-between gap-3 border-t border-line px-4 py-3">
          <span className="text-[11px] leading-relaxed text-muted">
            {picked.size === 0
              ? "至少勾一项，不然这个扩展什么也做不了。"
              : `会授予 ${picked.size} 项能力；没勾的能力，用到它的动作会直接拒绝。`}
          </span>
          <div className="flex shrink-0 gap-2">
            <button
              onClick={onClose}
              disabled={busy}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:opacity-50"
            >
              取消
            </button>
            <button
              onClick={() => void save()}
              disabled={busy || !detail || grantable.length === 0}
              className="cursor-pointer rounded border border-accent bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:opacity-80 disabled:opacity-50"
            >
              {busy ? "保存中…" : "保存并启用"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
