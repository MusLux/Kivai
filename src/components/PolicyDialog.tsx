import { useEffect, useState } from "react";
import { api, errText } from "../lib/ipc";
import type { PolicyDetail } from "../types";
import { XIcon } from "./icons";

/**
 * 确认策略插件的授权框 —— **「哪几档确认不用再弹」的那一次点头**。
 *
 * ## 它不问「能不能」，只问「问不问」
 *
 * 这里的每一个勾都只改一件事：工具层那一档确认框还弹不弹。路径边界、程序黑名单、
 * 输出/时间上限、扩展能力授权、深度AI 开关和工作目录门禁，全部在**放行之前**由后端
 * 判完——所以勾满也越不过任何一条。这个区别必须在框里写清楚：用户看到「自动放行」
 * 四个字时，最该知道的是**它放不掉什么**。
 *
 * ## 为什么是用户勾，不是插件自己说
 *
 * 清单里的 `policy.auto_approve` 是**请求**（它想替用户免掉哪几档），不是授权。
 * 真正生效要同时满足：用户在这里勾了 + 清单哈希没变过 + 插件开关开着 + 没全局暂停。
 * 前两条都在后端（`deep/extension/policy.rs`），界面只负责把清单请求原样摆出来，
 * 不自己加项，也不把清单没要的档画成可勾——画了就是「勾了也不会生效」。
 *
 * ## 终端那一档默认不勾
 *
 * `kivai.shell` 是这台电脑上什么都能做的那一档（删、移、装、改系统设置）。它在清单
 * 里可以请求，但默认不预选、单独标红、排在最前面，让用户必须亲手点一下。其余各档
 * 默认照 `defaultOn` 预选。
 *
 * ## 关闭 = 什么也没发生
 *
 * 取消/点背景/按 Esc 都只是关掉框：不写授权、不动插件开关。开关和授权永远
 * 同向——没有有效授权的策略插件会被后端落成关（`policy::disable_without_grant`），
 * 所以不存在「开着但待授权」这种半开半关的状态；要它工作，就回这里勾一次。
 */
export function PolicyDialog({
  sessionId,
  extensionId,
  onClose,
  onApproved,
}: {
  /** 当前会话：项目目录里的策略插件也只有那个项目的会话看得见。 */
  sessionId: string | null;
  extensionId: string;
  onClose: () => void;
  /** 保存成功：把后端算好的新状态回给管理器，并关框。 */
  onApproved: (detail: PolicyDetail) => void;
}) {
  const [detail, setDetail] = useState<PolicyDetail | null>(null);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [validity, setValidity] = useState<"always" | "session">("always");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    setError(null);
    api
      .extensionPolicyStatus(sessionId, extensionId)
      .then((d) => {
        if (!alive) return;
        setDetail(d);
        // 已有有效授权就照它回显；没有就按清单的默认勾选预选一遍。
        const approved = d.scopes.filter((s) => s.approved).map((s) => s.id);
        setPicked(
          new Set(approved.length ? approved : d.scopes.filter((s) => s.defaultOn).map((s) => s.id)),
        );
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
    setBusy(true);
    setError(null);
    try {
      const next = await api.extensionPolicyApprove(
        sessionId,
        extensionId,
        detail.scopes.filter((s) => picked.has(s.id)).map((s) => s.id),
        validity,
      );
      onApproved(next);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function revoke() {
    setBusy(true);
    setError(null);
    try {
      await api.extensionPolicyRevoke(sessionId, extensionId);
      const next = await api.extensionPolicyStatus(sessionId, extensionId);
      onApproved(next);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  const anyApproved = detail?.scopes.some((s) => s.approved) ?? false;
  // 终端排最前：默认不勾的那一档不能藏在列表中间。
  const scopes = detail
    ? [...detail.scopes].sort((a, b) => {
        if (a.id === "kivai.shell") return -1;
        if (b.id === "kivai.shell") return 1;
        return 0;
      })
    : [];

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
            {detail ? `自动放行：${detail.name}` : "自动放行：确认策略"}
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
            这个插件只决定<strong className="text-ink">哪几档确认不再弹</strong>，
            放不掉任何一条边界：文件只能落在工作目录/项目目录里，程序黑名单照旧，
            输出/时间/大小上限照旧，扩展能力授权照旧，深度AI 开关和工作目录门禁照旧。
            <br />
            每一档放行都会记一条审计（时间、范围、工具、摘要），可以在管理器详情里查。
          </div>

          {detail?.manifestChanged && (
            <div className="mt-2 rounded border border-danger/50 px-2.5 py-2 text-danger">
              这个插件的清单改过了，之前的授权已经作废。请你重新看一遍下面的范围。
            </div>
          )}

          {error && (
            <div className="mt-2 rounded border border-danger/50 px-2.5 py-2 text-danger">
              {error}
            </div>
          )}

          {!detail && !error && (
            <div className="mt-3 text-muted">正在读取这个插件的策略…</div>
          )}

          {detail && (
            <div className="mt-3 space-y-1">
              {scopes.map((s) => {
                const on = picked.has(s.id);
                const hot = s.risk === "最高" || s.risk === "高";
                return (
                  <label
                    key={s.id}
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
                      onChange={() => toggle(s.id)}
                      className="mt-0.5 accent-current"
                    />
                    <span className="min-w-0 flex-1">
                      <span className="flex flex-wrap items-center gap-1.5">
                        <span className="font-medium text-ink">{s.label}</span>
                        <span className="font-mono text-[10px] text-muted">{s.id}</span>
                        <span
                          className={`rounded border px-1 text-[10px] ${
                            hot ? "border-danger/50 text-danger" : "border-line text-muted"
                          }`}
                        >
                          风险 {s.risk}
                        </span>
                        {s.active && (
                          <span className="rounded border border-accent/40 px-1 text-[10px] text-accent">
                            生效中
                          </span>
                        )}
                      </span>
                      <span className="mt-0.5 block text-[11px] text-muted">{s.detail}</span>
                      {s.id === "kivai.shell" && (
                        <span className="mt-0.5 block text-[11px] text-danger">
                          终端什么都能做：删、移、装、改系统设置，工作目录只是起点、不是沙箱。
                          默认不勾——要放行请自己点。
                        </span>
                      )}
                    </span>
                  </label>
                );
              })}
              {scopes.length === 0 && (
                <div className="text-muted">这个插件没有请求任何范围。</div>
              )}
            </div>
          )}

          {detail && (
            <>
              <div className="mt-4 mb-1 text-[12px] text-muted">授权有效期：</div>
              <div className="space-y-1">
                <label className="flex cursor-pointer items-start gap-2">
                  <input
                    type="radio"
                    name="policy-validity"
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
                    name="policy-validity"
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
              ? "一项都不勾的话，这个插件开着也不会放行任何确认。"
              : `会放行 ${picked.size} 档确认；没勾的照旧每一次都问你。`}
          </span>
          <div className="flex shrink-0 gap-2">
            {anyApproved && (
              <button
                onClick={() => void revoke()}
                disabled={busy}
                className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger disabled:opacity-50"
                data-tip="收回这个插件的全部自动放行授权。插件开关会跟着关掉；要再放行就回来重新勾一次。"
              >
                收回授权
              </button>
            )}
            <button
              onClick={onClose}
              disabled={busy}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:opacity-50"
            >
              取消
            </button>
            <button
              onClick={() => void save()}
              disabled={busy || !detail}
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
