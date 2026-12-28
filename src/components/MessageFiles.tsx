import type { AudioMeta, FileMeta } from "../types";

/** 字节数 → 「1.2 KB」这种。和输入框里附件标签用同一套写法。 */
export function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 ** 2) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 ** 2).toFixed(1)} MB`;
}

/** 毫秒 → 「mm:ss」这种，音频附件标签用。 */
export function fmtClock(durationMs: number): string {
  const total = Math.max(0, Math.floor(durationMs / 1000));
  const m = Math.floor(total / 60);
  const s = total % 60;
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

/**
 * 用户随消息添加的**文本附件**在界面上的样子。
 *
 * 只显示文件名和大小，不展开正文：正文可能是一整个源码文件，摊在对话框里会把
 * 这一轮对话挤得找不着。要看原文，用户自己电脑上就有那份文件——这里只需要
 * 让用户记得「这句话我带了哪些文件」，和助手那条图带是同一个透明度。
 */
export function MessageFiles({ files }: { files: FileMeta[] }) {
  if (files.length === 0) return null;
  return (
    <div className="mb-2 flex max-w-[85%] flex-wrap justify-end gap-1.5">
      {files.map((f) => (
        <span
          key={f.id}
          className="flex min-w-0 items-center gap-1.5 rounded border border-line bg-panel px-2 py-1 text-[11px] text-muted"
          data-tip={
            f.truncated
              ? `${f.name} · ${fmtBytes(f.bytes)}（文件太长，只把前面一部分发给了模型）`
              : `${f.name} · ${fmtBytes(f.bytes)}`
          }
        >
          <span
            className="shrink-0 rounded bg-accent-soft px-1 font-semibold text-accent"
            aria-hidden
          >
            文
          </span>
          <span className="max-w-[200px] truncate text-ink">{f.name}</span>
          <span className="shrink-0">{fmtBytes(f.bytes)}</span>
          {f.truncated && <span className="shrink-0 text-danger/80">已截断</span>}
        </span>
      ))}
    </div>
  );
}

/**
 * 用户随消息添加的**音频附件**在界面上的样子。
 *
 * 和文本附件同一条规格：只显示「音」徽标、文件名和时长，不内嵌播放器——
 * 这里只想让用户记得「这句话我带了哪段音频」。内容由模型用
 * `kivai_transcribe_audio` 转写；能不能听懂是模型自己判断的事。
 */
export function MessageAudioFiles({ audios }: { audios: AudioMeta[] }) {
  if (audios.length === 0) return null;
  return (
    <div className="mb-2 flex max-w-[85%] flex-wrap justify-end gap-1.5">
      {audios.map((a) => (
        <span
          key={a.id}
          className="flex min-w-0 items-center gap-1.5 rounded border border-line bg-panel px-2 py-1 text-[11px] text-muted"
          data-tip={`${a.name} · WAV 音频 · ${fmtClock(a.durationMs)} · ${fmtBytes(a.bytes)}`}
        >
          <span
            className="shrink-0 rounded bg-accent-soft px-1 font-semibold text-accent"
            aria-hidden
          >
            音
          </span>
          <span className="max-w-[200px] truncate text-ink">{a.name}</span>
          <span className="shrink-0">{fmtClock(a.durationMs)}</span>
        </span>
      ))}
    </div>
  );
}
