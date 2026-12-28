import { useEffect, useRef, useState } from "react";
import { api, errText } from "../lib/ipc";
import type { McpPromptItem, McpPromptList, McpPromptServerList } from "../types";
import { ChevronRightIcon } from "./icons";
import { PanelHelpDialog } from "./PanelHelpDialog";

/** 一台服务器的提示词读取状态。 */
type ServerState = {
  loading: boolean;
  error: string | null;
  data: McpPromptList | null;
};

/**
 * 「＋ → 添加 → MCP 提示词」的选择框。
 *
 * 两段式：打开时只列服务器（读配置，**不连接**）；用户点开某台服务器才连它、
 * 列它的提示词，列完立刻关。这样打开弹窗不会为了列表把所有本地 stdio 服务器
 * 都启动一遍。
 *
 * 读到的列表在本次弹窗内缓存：收起再展开不重连；只有失败过的会在展开时重试。
 * 关掉弹窗就全丢，下次打开重新读配置。
 *
 * 选中一条后把取回的文本交给 `onInsert` 填进输入框。**不自动发送**，也没有
 * 确认框——提示词是用户自己点开的，和附件一样属于明示选择。
 *
 * 弹框壳复用 `PanelHelpDialog`：portal、点击背景关闭、捕获阶段 Esc。那个捕获
 * 阶段会把 Esc 拦在这里，所以输入框那边的「Esc 中断生成」不会跟着触发。
 */
export function McpPromptDialog({
  sessionId,
  onClose,
  onInsert,
}: {
  sessionId: string | null;
  onClose: () => void;
  onInsert: (text: string) => void;
}) {
  const [servers, setServers] = useState<McpPromptServerList | null>(null);
  const [serversError, setServersError] = useState<string | null>(null);
  const [reload, setReload] = useState(0);
  /** 当前展开的服务器（内部名）。同一时间只展开一台。 */
  const [expanded, setExpanded] = useState<string | null>(null);
  /** 每台服务器的提示词，按需读取。 */
  const [perServer, setPerServer] = useState<Record<string, ServerState>>({});
  /** 正在填写参数的那一条；`null` = 列表视图。 */
  const [editing, setEditing] = useState<McpPromptItem | null>(null);
  const [args, setArgs] = useState<Record<string, string>>({});
  const [formError, setFormError] = useState<string | null>(null);
  /** 取提示词本身失败（不是列表读取失败）。 */
  const [requestError, setRequestError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  useEffect(() => {
    if (!sessionId) {
      setServersError("先打开一条会话。");
      setServers(null);
      return;
    }
    let live = true;
    setServers(null);
    setServersError(null);
    setExpanded(null);
    setPerServer({});
    void api
      .listMcpPromptServers(sessionId)
      .then((value) => {
        if (live && alive.current) setServers(value);
      })
      .catch((e) => {
        if (live && alive.current) setServersError(errText(e));
      });
    return () => {
      live = false;
    };
  }, [sessionId, reload]);

  function loadServer(server: string) {
    if (!sessionId) return;
    setPerServer((prev) => ({
      ...prev,
      [server]: { loading: true, error: null, data: null },
    }));
    void api
      .listMcpPrompts(sessionId, server)
      .then((data) => {
        if (!alive.current) return;
        setPerServer((prev) => ({
          ...prev,
          [server]: { loading: false, error: null, data },
        }));
      })
      .catch((e) => {
        if (!alive.current) return;
        setPerServer((prev) => ({
          ...prev,
          [server]: { loading: false, error: errText(e), data: null },
        }));
      });
  }

  function toggleServer(server: string) {
    if (expanded === server) {
      setExpanded(null);
      return;
    }
    setExpanded(server);
    const state = perServer[server];
    // 已经读过就用缓存；失败过的重试一次；正在读的不重复连。
    if (!state || state.error) loadServer(server);
  }

  async function fetchPrompt(item: McpPromptItem, payload: Record<string, string>) {
    if (!sessionId || busy) return;
    setBusy(true);
    setRequestError(null);
    setFormError(null);
    try {
      const got = await api.getMcpPrompt(sessionId, item.server, item.name, payload);
      if (!alive.current) return;
      onInsert(got.text);
    } catch (e) {
      if (alive.current) setRequestError(errText(e));
    } finally {
      if (alive.current) setBusy(false);
    }
  }

  function choose(item: McpPromptItem) {
    setRequestError(null);
    if (item.arguments.length === 0) {
      void fetchPrompt(item, {});
      return;
    }
    setEditing(item);
    setArgs({});
    setFormError(null);
  }

  function submitForm(item: McpPromptItem) {
    const missing = item.arguments
      .filter((a) => a.required && !(args[a.name] ?? "").trim())
      .map((a) => a.name);
    if (missing.length > 0) {
      setFormError(`请填写：${missing.join("、")}`);
      return;
    }
    const payload: Record<string, string> = {};
    for (const a of item.arguments) {
      const value = (args[a.name] ?? "").trim();
      // 可选参数留空时不发空串：有些服务器会把「给了空值」当成真的传了一个参数。
      if (value || a.required) payload[a.name] = value;
    }
    void fetchPrompt(item, payload);
  }

  function backToList() {
    setEditing(null);
    setArgs({});
    setFormError(null);
    setRequestError(null);
  }

  return (
    <PanelHelpDialog title="MCP 提示词" onClose={onClose}>
      {requestError && <ErrorBox>{requestError}</ErrorBox>}

      {editing ? (
        <FormView
          item={editing}
          args={args}
          error={formError}
          busy={busy}
          onArg={(name, value) => setArgs((prev) => ({ ...prev, [name]: value }))}
          onBack={backToList}
          onSubmit={() => submitForm(editing)}
        />
      ) : serversError ? (
        <div className="space-y-2">
          <ErrorBox>{serversError}</ErrorBox>
          <button
            onClick={() => setReload((n) => n + 1)}
            className="cursor-pointer rounded border border-line px-3 py-1.5 text-[12px] hover:border-accent hover:text-accent"
          >
            重试
          </button>
        </div>
      ) : !servers ? (
        <p className="text-muted">正在读取 MCP 服务器…</p>
      ) : (
        <div className="space-y-4">
          {servers.errors.length > 0 && (
            <div className="space-y-1.5">
              <div className="text-[11px] font-medium text-muted">有些服务器配置有问题</div>
              {servers.errors.map((error, i) => (
                <ErrorBox key={i}>{error}</ErrorBox>
              ))}
            </div>
          )}

          {servers.servers.length === 0 ? (
            <p className="text-muted">
              没有可用的 MCP 服务器。本地插件要在扩展面板打开开关，远端服务器要在
              「MCP 配置」里添加并打开它自己的开关。
            </p>
          ) : (
            <div className="space-y-2">
              <p className="text-[11.5px] text-muted">点开服务器才会去读它的提示词。</p>
              {servers.servers.map((server) => {
                const open = expanded === server.server;
                const state = perServer[server.server];
                const loading = open && (!state || state.loading);
                return (
                  <section key={server.server}>
                    <button
                      onClick={() => toggleServer(server.server)}
                      aria-expanded={open}
                      className={`flex w-full cursor-pointer items-center gap-2 rounded border px-3 py-2 text-left transition-colors ${
                        open
                          ? "border-accent/60 bg-panel"
                          : "border-line hover:border-accent/60 hover:bg-panel"
                      }`}
                    >
                      <ChevronRightIcon
                        className={`h-3.5 w-3.5 shrink-0 text-muted transition-transform ${
                          open ? "rotate-90" : ""
                        }`}
                      />
                      <span className="text-[12.5px] font-medium text-ink">
                        {server.serverDisplay}
                      </span>
                      {state?.data && !state.data.supported && (
                        <span className="ml-auto shrink-0 text-[10.5px] text-muted">
                          没有提示词能力
                        </span>
                      )}
                      {state?.data?.supported && (
                        <span className="ml-auto shrink-0 text-[10.5px] text-muted">
                          {state.data.prompts.length} 条
                        </span>
                      )}
                    </button>

                    {open && (
                      <div className="mt-1.5 space-y-1.5 pl-1">
                        {loading && (
                          <p className="text-[11.5px] text-muted">正在读取提示词…</p>
                        )}
                        {state?.error && (
                          <div className="space-y-1.5">
                            <ErrorBox>{state.error}</ErrorBox>
                            <button
                              onClick={() => loadServer(server.server)}
                              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[11.5px] hover:border-accent hover:text-accent"
                            >
                              重试
                            </button>
                          </div>
                        )}
                        {state?.data && !state.data.supported && (
                          <p className="text-[11.5px] text-muted">
                            这台服务器在 initialize 里没有声明 prompts 能力。
                          </p>
                        )}
                        {state?.data?.supported && state.data.prompts.length === 0 && (
                          <p className="text-[11.5px] text-muted">这台服务器没有提示词。</p>
                        )}
                        {state?.data?.prompts.map((item) => (
                          <PromptButton
                            key={`${item.server}/${item.name}`}
                            item={item}
                            disabled={busy}
                            onClick={() => choose(item)}
                          />
                        ))}
                      </div>
                    )}
                  </section>
                );
              })}
            </div>
          )}

          {busy && <p className="text-[11.5px] text-muted">正在取提示词…</p>}
        </div>
      )}
    </PanelHelpDialog>
  );
}

function PromptButton({
  item,
  disabled,
  onClick,
}: {
  item: McpPromptItem;
  disabled: boolean;
  onClick: () => void;
}) {
  return (
    <button
      disabled={disabled}
      onClick={onClick}
      className="w-full cursor-pointer rounded border border-line px-3 py-2 text-left transition-colors hover:border-accent/60 hover:bg-panel disabled:cursor-not-allowed disabled:opacity-50"
    >
      <div className="flex items-baseline gap-2">
        <span className="text-[12.5px] font-medium text-ink">{item.title || item.name}</span>
        {item.title && (
          <span className="font-mono text-[10.5px] text-muted">{item.name}</span>
        )}
        {item.arguments.length > 0 && (
          <span className="ml-auto shrink-0 text-[10.5px] text-muted">
            {item.arguments.length} 个参数
          </span>
        )}
      </div>
      {item.description && (
        <div className="mt-1 text-[11.5px] leading-relaxed text-muted">
          {item.description}
        </div>
      )}
    </button>
  );
}

function FormView({
  item,
  args,
  error,
  busy,
  onArg,
  onBack,
  onSubmit,
}: {
  item: McpPromptItem;
  args: Record<string, string>;
  error: string | null;
  busy: boolean;
  onArg: (name: string, value: string) => void;
  onBack: () => void;
  onSubmit: () => void;
}) {
  return (
    <div className="space-y-3">
      <button
        onClick={onBack}
        disabled={busy}
        className="cursor-pointer text-[11.5px] text-muted hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
      >
        ← 返回列表
      </button>

      <div>
        <div className="text-[13px] font-semibold text-ink">{item.title || item.name}</div>
        <div className="mt-0.5 text-[11px] text-muted">{item.serverDisplay}</div>
        {item.description && (
          <div className="mt-1.5 text-[11.5px] leading-relaxed text-muted">
            {item.description}
          </div>
        )}
      </div>

      {item.arguments.map((arg, index) => (
        <label key={arg.name} className="block">
          <div className="mb-1 flex items-baseline gap-1 text-[11px] text-muted">
            <span className="font-mono text-ink">{arg.name}</span>
            {arg.required && <span className="text-danger">*</span>}
            {arg.description && <span>· {arg.description}</span>}
          </div>
          <div className="rounded border border-line bg-panel px-2.5 py-1.5 focus-within:border-accent">
            <input
              autoFocus={index === 0}
              value={args[arg.name] ?? ""}
              onChange={(e) => onArg(arg.name, e.target.value)}
              disabled={busy}
              className="w-full bg-transparent text-[13px] outline-none disabled:opacity-60"
            />
          </div>
        </label>
      ))}

      {error && <ErrorBox>{error}</ErrorBox>}

      {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）。 */}
      <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
        <button
          onClick={onBack}
          disabled={busy}
          className="cursor-pointer rounded border border-line px-3 py-1.5 text-[12px] hover:bg-panel disabled:cursor-not-allowed disabled:opacity-50"
        >
          取消
        </button>
        <button
          onClick={onSubmit}
          disabled={busy}
          className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
        >
          {busy ? "正在取提示词…" : "插入到输入框"}
        </button>
      </div>
    </div>
  );
}

function ErrorBox({ children }: { children: React.ReactNode }) {
  return (
    <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
      {children}
    </div>
  );
}
