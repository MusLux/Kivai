/**
 * 主窗口 ↔ 小对话浮窗的跨窗口桥（用户 2026-12-21 定）。
 *
 * 两个窗口是各自独立的 webview，内存里的 state 不共享；要让同一条会话在两边
 * 看着是「关联变化」的，走 Tauri 的全局事件（`emit` 广播、两个窗口都收得到，
 * 靠 `origin` 字段过滤掉自己发的那一份）。
 *
 * 分工：
 * - **主窗口是唯一权威**：新建 / 改名 / 置顶 / 删除会话都由主窗口的函数执行
 *   （那边才有 `blankRef` / `fallbackRef` 这些账），浮窗只发请求、等结果；
 * - **一轮生成由发起窗口主导**：不管是哪边点的发送，事件流都同时广播到另一边，
 *   两边各自把自己的待生成气泡画出来；工具确认框**在哪边发起就在哪边弹**
 *   （浮窗那一轮在浮窗里确认，主窗口只跟着画轨迹行「等你确认…」，不再被叫出来；
 *   用户 2026-12-21 定）；
 * - 主窗口切换会话**不广播**——浮窗停在它自己那条会话上。
 */

import { emit, listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { StreamEvent } from "../types";

/** 与 Rust `chat_float::FLOAT_LABEL` 一致。 */
export const FLOAT_LABEL = "chat-float";
export const MAIN_LABEL = "main";

/** 浮窗已经开着、主窗口又点「在对话浮窗中打开」时，Rust 发给浮窗的切换事件。 */
export const EV_FLOAT_SET_SESSION = "chat-float-set-session";

const EV_PREFIX = "kivai-chat-bridge:";
export const EV_TURN_START = `${EV_PREFIX}turn-start`;
export const EV_TURN_EVENT = `${EV_PREFIX}turn-event`;
export const EV_TURN_END = `${EV_PREFIX}turn-end`;
export const EV_TURN_ABORT = `${EV_PREFIX}turn-abort`;
export const EV_SESSION_OP = `${EV_PREFIX}session-op`;
export const EV_SESSION_OP_RESULT = `${EV_PREFIX}session-op-result`;
export const EV_SESSIONS_CHANGED = `${EV_PREFIX}sessions-changed`;
/** 浮窗报告自己当前停在哪条会话上（主窗口据此保护它占着的空白新会话）。 */
export const EV_FLOAT_SESSION = `${EV_PREFIX}float-session`;
/** 浮窗被关掉了（Rust 在窗口销毁时发给主窗口）。 */
export const EV_FLOAT_CLOSED = `${EV_PREFIX}float-closed`;
/** 一边改了全局深度状态（权限档位 / 深度AI 开关）：另一边重读一次。 */
export const EV_DEEP_CHANGED = `${EV_PREFIX}deep-changed`;
/** 主窗口改了语音设置（提供方 / 协议 / 语音模型等）：浮窗重读一次语音状态。 */
export const EV_VOICE_CHANGED = `${EV_PREFIX}voice-changed`;
/** 浮窗新建项目并挂了会话：主窗口重读项目和会话列表（用户 2026-12-21 定）。 */
export const EV_PROJECTS_CHANGED = `${EV_PREFIX}projects-changed`;
/** 主窗口改了深浅色模式：浮窗跟着换（用户 2026-12-22 定）。 */
export const EV_THEME_CHANGED = `${EV_PREFIX}theme-changed`;
/**
 * 主窗口改了某条会话的模型：浮窗正停在这条会话上时把副本换成新的。
 * 同一条会话只有一个模型（主窗口选），浮窗只跟随，不自己留一份。
 */
export const EV_SESSION_MODEL = `${EV_PREFIX}session-model`;
/**
 * 浮窗里点了「本轮全部允许」（或者送回去失败要撤回）：主窗口同步这条会话的
 * 自动放行徽标（用户 2026-12-21 定）。浮窗自己不放徽标，真正的判据在后端。
 */
export const EV_AUTO_APPROVE = `${EV_PREFIX}auto-approve`;

export interface OriginPayload {
  origin: string;
}

/**
 * 语音录音是全局一份（后端只有一个录音状态）：哪一个窗口开始的那一轮，
 * 识别出来的文字就只该进哪一个窗口的输入框。用 localStorage 记个归属，
 * 两个 webview 同源共享；开始录音前写，事件回调按它过滤。
 */
const VOICE_OWNER_KEY = "kivai.voiceOwner";
export function getVoiceOwner(): string | null {
  try {
    return localStorage.getItem(VOICE_OWNER_KEY);
  } catch {
    return null;
  }
}
export function setVoiceOwner(owner: string | null): void {
  try {
    if (owner) localStorage.setItem(VOICE_OWNER_KEY, owner);
    else localStorage.removeItem(VOICE_OWNER_KEY);
  } catch {
    /* 浏览器预览 */
  }
}

/** 当前窗口是浮窗还是主窗口。 */
export function isFloatWindow(): boolean {
  return new URLSearchParams(window.location.search).get("float") === "1";
}

/** 当前窗口在桥上的身份。 */
export function windowOrigin(): string {
  return isFloatWindow() ? FLOAT_LABEL : MAIN_LABEL;
}

export interface TurnStartPayload {
  origin: string;
  sessionId: string;
  /** 用户这句的原文；`null` = 没有用户消息的轮次（比如计划卡片选择）。 */
  text: string | null;
  model: string | null;
  modelLabel: string | null;
  endpointLabel: string | null;
  createdAt: number;
}

export interface TurnEventPayload {
  origin: string;
  sessionId: string;
  event: StreamEvent;
}

export interface TurnEndPayload {
  origin: string;
  sessionId: string;
}

export interface TurnAbortPayload {
  origin: string;
  sessionId: string;
}

export type SessionOp = "new" | "rename" | "delete" | "pin";

export interface SessionOpPayload {
  origin: string;
  requestId: string;
  op: SessionOp;
  /** 操作对象；`new` 时是发起方当前所在的会话（用来判兜底空会话）。 */
  sessionId: string | null;
  /** `new` 时：新会话要落在哪个项目（null = 未分组）。 */
  projectId?: string | null;
  title?: string;
  pinned?: boolean;
}

export interface SessionOpResultPayload {
  requestId: string;
  ok: boolean;
  error?: string;
  /** `new`：新会话 id；`delete`：主窗口删完当前所在的会话 id（供浮窗切换）。 */
  sessionId?: string | null;
}

export interface SessionsChangedPayload {
  origin: string;
  /** 刚被删掉的会话 id（浮窗正停在这条上时要切走）。 */
  deletedId?: string | null;
  /** 删掉的是主窗口当前会话时，主窗口换去了哪条（浮窗跟着切过去）。 */
  switchTo?: string | null;
}

export interface FloatSessionPayload {
  origin: string;
  /** 浮窗当前显示的会话；还没装进来时是 `null`。 */
  sessionId: string | null;
}

export interface SessionModelPayload {
  origin: string;
  sessionId: string;
  endpointId: string;
  model: string;
}

export interface AutoApprovePayload {
  origin: string;
  sessionId: string;
  /** 后端这条会话的「本轮全部允许」现在是开着还是关着。 */
  on: boolean;
}

export interface ThemeChangedPayload {
  origin: string;
  /** 和 `preferences.ts` 的 `ThemeMode` 一致：深色 / 浅色 / 跟随系统。 */
  mode: "dark" | "light" | "system";
}

/** 广播一条桥事件。没有监听方（比如主窗口没开）也无所谓，失败静默。 */
export function emitBridge<T>(event: string, payload: T): void {
  void emit(event, payload).catch(() => {});
}

/** 订阅一条桥事件（返回取消订阅函数）。 */
export function onBridge<T>(
  event: string,
  handler: (payload: T) => void,
): Promise<UnlistenFn> {
  return listen<T>(event, (e) => handler(e.payload));
}
