/**
 * 前端的粗略 token 估算，和 Rust 侧 `tokens::approx_tokens` 同一把尺子。
 *
 * 它只服务「上下文用量」这个展示：真正的硬预算仍由后端按接入点窗口算。
 * 估法保持一致，是为了别让界面上的分类加起来和状态栏里的实测数字差出一个量级。
 */

import type { Message } from "../types";

/** 一张图片在请求里的大致成本，和 Rust 侧 `tokens::IMAGE_TOKENS` 保持一致。 */
const IMAGE_TOKENS = 2_000;

/**
 * 一份文本附件在请求里的大致成本。
 *
 * 后端回放历史时**不会**把附件正文整份发出去（`turn.rs::with_text_attachment_refs`）：
 * 只给一行「附件名 + 原文件大小 + attachment=id」和开头
 * `ATTACHMENT_EXCERPT_CHARS`（500）字。以前这里按 `bytes / 3` 估，一份 750KB
 * 的附件会被算成 25 万 token——会话里只要带过一份大文件，生成中的纯估算就会
 * 顶满整个窗口显示 100%（实测值要等这一轮结束才回来）。500 字按 CJK 一字
 * 一 token 拍，加上引用、截断说明，一封按 600 封顶。
 */
const ATTACHMENT_REPLAY_TOKENS = 600;

/** CJK 按一字一 token，其余按四字符一 token。 */
export function approxTokens(text: string): number {
  let cjk = 0;
  let rest = 0;
  for (const ch of text) {
    if (ch.codePointAt(0)! >= 0x2e80) cjk += 1;
    else rest += 1;
  }
  return cjk + Math.ceil(rest / 4) + 1;
}

export interface ReplayFlags {
  /**
   * 这条消息是不是**最新一条带附件的用户消息**。
   *
   * 只有它的附图会按整图发出去；更早的附图后端只留一行
   * 「（此前的附图：…；图片已省略）」（`turn.rs::with_old_image_notes`），
   * 不再发图本体——所以那些图只能按说明文字估。默认 `true`
   * （拿不准时按整图算，宁可高估）。
   */
  imagesAsBodies?: boolean;
}

/**
 * 一条消息回放给模型时大致占多少 token。
 *
 * 只算**真的会再发出去**的东西：
 * - 正文（`thinking` 只给人看，不回放）；
 * - 用户自己加的图：最新一条带附件的消息按整图算，更早的只留一行说明；
 *   工具截的图属于「那一轮看了什么」，跨轮不回放；
 * - 用户加的文本附件（后端只回放引用 + 开头 500 字，不随原文件大小增长——
 *   见 [`ATTACHMENT_REPLAY_TOKENS`]）。
 */
export function estimateMessageTokens(m: Message, flags: ReplayFlags = {}): number {
  let total = approxTokens(m.content);
  if (m.role !== "user") return total;
  const attached = m.images.filter((img) => img.source === "attachment");
  if (attached.length > 0) {
    // 两种回放都往正文末尾挂一行说明，caption 本身也要算：
    // 最新一条是「（附图：…）」，更早的是「（此前的附图：…；图片已省略）」。
    if (flags.imagesAsBodies === false) {
      total += approxTokens("（此前的附图：") + approxTokens("；图片已省略）");
    } else {
      total += attached.length * IMAGE_TOKENS;
      total += approxTokens("（附图：") + approxTokens("）");
    }
    for (const img of attached) total += approxTokens(img.caption);
  }
  for (const f of m.files) {
    // 短附件整份就是摘录；大附件封顶在引用 + 开头一段。
    total += Math.min(ATTACHMENT_REPLAY_TOKENS, Math.ceil(f.bytes / 3) + 60);
  }
  return total;
}
