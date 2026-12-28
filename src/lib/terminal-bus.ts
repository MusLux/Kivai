/**
 * 终端输出的唯一入口。
 *
 * 后端按**会话**把 PTY 的字节推过来（`terminal:data`），而 xterm 实例是在 React
 * 里按标签页建的。这里只做两件事：
 *
 * 1. 全局只注册一次监听——主窗口里同时可能有多个终端进程、几十个会话，
 *    每建一个标签页就 `listen` 一次是纯浪费；
 * 2. **会话还没接上界面之前的输出先存着**。`terminal_open` 是异步的，PowerShell
 *    的横幅和第一个提示符会在它返回之前就推过来；不接住的话，用户每开一个新
 *    标签页都先看到一片空白，得敲个回车才出东西。
 *
 * 缓冲按会话记，最多留 256 KB、最多 24 个会话。终端是给人看的滚动内容，不是
 * 需要无损重放的数据流，超了丢最旧的。
 */

import { listen } from "@tauri-apps/api/event";
import type { TerminalDataEvent, TerminalExitEvent } from "../types";

const BUFFER_LIMIT = 256 * 1024;
const SESSION_LIMIT = 24;

export interface TerminalSink {
  data: (bytes: Uint8Array) => void;
  exit: (code: number | null) => void;
}

interface Entry {
  chunks: Uint8Array[];
  bytes: number;
  sinks: Set<TerminalSink>;
  /** 壳已经退出了：之后再接上来的 sink 要立刻收到这个通知。 */
  exit: { code: number | null } | null;
}

const entries = new Map<string, Entry>();

function entryFor(sessionId: string): Entry {
  let entry = entries.get(sessionId);
  if (entry) return entry;
  entry = { chunks: [], bytes: 0, sinks: new Set(), exit: null };
  entries.set(sessionId, entry);
  // 插入顺序就是「第一次见到它」的顺序；超了就丢最旧的、而且没有人在看的那个。
  if (entries.size > SESSION_LIMIT) {
    for (const [id, old] of entries) {
      if (old.sinks.size > 0) continue;
      entries.delete(id);
      if (entries.size <= SESSION_LIMIT) break;
    }
  }
  return entry;
}

function push(sessionId: string, bytes: Uint8Array) {
  const entry = entryFor(sessionId);
  if (entry.sinks.size > 0) {
    for (const sink of entry.sinks) sink.data(bytes);
    return;
  }
  entry.chunks.push(bytes);
  entry.bytes += bytes.length;
  while (entry.bytes > BUFFER_LIMIT && entry.chunks.length > 1) {
    entry.bytes -= entry.chunks.shift()!.length;
  }
}

let started: Promise<void> | null = null;

/**
 * 建监听。**必须在 `terminal_open` 之前 await 一次**：注册是异步的，先开壳再
 * 注册的话那一屏就真丢了。
 */
export function startTerminalBus(): Promise<void> {
  if (started) return started;
  started = (async () => {
    await listen<TerminalDataEvent>("terminal:data", (event) => {
      const { sessionId, data } = event.payload;
      push(sessionId, decodeBase64(data));
    });
    await listen<TerminalExitEvent>("terminal:exit", (event) => {
      const { sessionId, code } = event.payload;
      const entry = entryFor(sessionId);
      entry.exit = { code };
      for (const sink of entry.sinks) sink.exit(code);
      // 退出之后没有新的输出了，缓冲留着也没用。
      entry.chunks = [];
      entry.bytes = 0;
    });
  })().catch((e) => {
    // 注册失败就把 promise 清掉，下次挂载还能再试一次。
    started = null;
    throw e;
  });
  return started;
}

/**
 * 把一个 xterm 实例接到某个会话上：先把攒着的输出补上，再接新的。
 * 返回解除绑定的函数。
 */
export function attachTerminal(
  sessionId: string,
  sink: TerminalSink,
): () => void {
  const entry = entryFor(sessionId);
  for (const chunk of entry.chunks) sink.data(chunk);
  entry.chunks = [];
  entry.bytes = 0;
  entry.sinks.add(sink);
  if (entry.exit) sink.exit(entry.exit.code);
  return () => {
    entry.sinks.delete(sink);
  };
}

/** 标签页关掉之后，别再为它攒缓冲。 */
export function forgetTerminal(sessionId: string) {
  entries.delete(sessionId);
}

function decodeBase64(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/** 用户敲的字节 → base64。分块拼字符串是为了别把参数栈撑爆（粘贴可能很长）。 */
export function encodeBase64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(bin);
}
