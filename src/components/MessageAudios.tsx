import { useEffect, useState } from "react";
import { api, errText } from "../lib/ipc";
import type { ToolArtifact } from "../types";

/**
 * 助手消息结果区里的音频带，和 `MessageImages` / `MessageVideos` 同一条带。
 *
 * 音频路径来自产出系统登记在这条消息下的交付物（`MessageView` 按路径把
 * 产出记录映射进来），以及正在流式、还没落库的那一轮里模型显式标了交付的
 * artifact。这里只负责渲染，不再按 `deliver` 过滤或做「最后一条」兜底。
 * 音频文件不大，挂载时向后端要一份 data URL（后端会再校验「在 media 目录里 +
 * 扩展名是 mp3/wav」；超过 32 MB 会拒绝，卡片回落成一句提示，底部的
 * 「用默认程序打开」仍然可用）。
 */
export function MessageAudios({ audios }: { audios: ToolArtifact[] }) {
  if (audios.length === 0) return null;

  return (
    <div className="mb-2 flex flex-wrap gap-2">
      {audios.map((audio) => (
        <AudioCard key={audio.path} audio={audio} />
      ))}
    </div>
  );
}

function AudioCard({ audio }: { audio: ToolArtifact }) {
  const [src, setSrc] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveNote, setSaveNote] = useState<{ ok: boolean; text: string } | null>(null);

  useEffect(() => {
    let alive = true;
    setSrc(null);
    setFailed(false);
    setSaveNote(null);
    void api
      .mediaAudioData(audio.path)
      .then((url) => {
        if (alive) setSrc(url);
      })
      .catch(() => {
        if (alive) setFailed(true);
      });
    return () => {
      alive = false;
    };
  }, [audio.path]);

  async function saveAs() {
    setSaving(true);
    setSaveNote(null);
    try {
      const dest = await api.saveMediaCopy(audio.path);
      if (dest) setSaveNote({ ok: true, text: `已另存为：${dest}` });
    } catch (e) {
      setSaveNote({ ok: false, text: errText(e) });
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="w-full max-w-md overflow-hidden rounded border border-line bg-panel">
      {failed ? (
        <div className="flex h-16 items-center px-3 text-[11px] text-muted">
          音频太大或已不在媒体目录，不能内嵌播放；可以改用默认程序打开。
        </div>
      ) : src ? (
        <audio
          controls
          controlsList="nodownload"
          preload="metadata"
          src={src}
          className="block w-full px-2 pt-2"
        />
      ) : (
        <div className="flex h-16 items-center px-3 text-[11px] text-muted">
          正在准备音频…
        </div>
      )}
      <div className="flex items-center gap-2 px-2 py-1 text-[11px] text-muted">
        <span className="min-w-0 flex-1 truncate" data-tip={audio.path}>
          {audio.label || "配音"}
        </span>
        <button
          type="button"
          disabled={saving}
          onClick={() => void saveAs()}
          className="shrink-0 cursor-pointer rounded border border-line px-1.5 text-[11px] text-accent hover:border-accent hover:opacity-80 disabled:cursor-default disabled:opacity-50"
          data-tip="弹系统保存框，自己选位置和文件名"
        >
          {saving ? "选择位置…" : "另存为"}
        </button>
        <button
          type="button"
          onClick={() => void api.openMedia(audio.path).catch(() => {})}
          className="shrink-0 cursor-pointer rounded border border-line px-1.5 text-[11px] text-accent hover:border-accent hover:opacity-80"
          data-tip={`用默认程序播放：${audio.path}`}
        >
          用默认程序打开
        </button>
      </div>
      {saveNote && (
        <div
          className={`border-t border-line px-2 py-1 text-[11px] ${
            saveNote.ok ? "text-muted" : "text-danger"
          }`}
        >
          {saveNote.ok ? (
            <span className="block truncate" data-tip={saveNote.text}>
              {saveNote.text}
            </span>
          ) : (
            <span className="block whitespace-pre-wrap break-words">{saveNote.text}</span>
          )}
        </div>
      )}
    </div>
  );
}
