import { useEffect, useState } from "react";
import { api, errText } from "../lib/ipc";
import type { ToolArtifact } from "../types";

/**
 * 助手消息结果区里的视频带，和 `MessageImages` 同一条带。
 *
 * 视频路径来自产出系统登记在这条消息下的交付物（`MessageView` 按路径把
 * 产出记录映射进来），以及正在流式、还没落库的那一轮里模型显式标了交付的
 * artifact。这里只负责渲染，不再按 `deliver` 过滤或做「最后一条」兜底。
 * 播放本身走 Tauri 的 asset 协议（`mediaVideoSrc`），后端只放行校验过的文件，
 * Range 每次最多读 1 MB，所以 300 MB 的成品也能直接拖进度条，不用像音频那样
 * 读成 data URL。
 *
 * `#t=0.1` 让浏览器先解出第一帧当封面，否则 `preload="metadata"` 往往是一块
 * 黑色。编码不支持（某些 MOV/M4V）或文件被移走时 `onError` 会回落成一句提示，
 * 卡片底部的「用默认程序打开」仍然可用。
 *
 * 原生控件里的下载入口用 `controlsList="nodownload"` 去掉：它归 WebView2 管，
 * 不弹保存框、直接丢进系统下载文件夹。要存一份统一走卡片上的「另存为」——
 * 后端弹系统保存框，用户自己选位置和文件名。
 */
export function MessageVideos({ videos }: { videos: ToolArtifact[] }) {
  if (videos.length === 0) return null;

  return (
    <div className="mb-2 flex flex-wrap gap-2">
      {videos.map((video) => (
        <VideoCard key={video.path} video={video} />
      ))}
    </div>
  );
}

function VideoCard({ video }: { video: ToolArtifact }) {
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
      .mediaVideoSrc(video.path)
      .then((url) => {
        if (alive) setSrc(url);
      })
      .catch(() => {
        if (alive) setFailed(true);
      });
    return () => {
      alive = false;
    };
  }, [video.path]);

  async function saveAs() {
    setSaving(true);
    setSaveNote(null);
    try {
      const dest = await api.saveMediaCopy(video.path);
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
        <div className="flex h-24 items-center px-3 text-[11px] text-muted">
          视频不能内嵌预览（格式不支持或文件已移走），可以改用默认程序打开。
        </div>
      ) : src ? (
        <video
          controls
          // 原生控件里的「下载」归 WebView2 管：不弹保存框、直接丢进系统下载
          // 文件夹，文件名也从 asset 地址推出来。统一下面的「另存为」，所以把
          // 原生入口去掉。
          controlsList="nodownload"
          preload="metadata"
          playsInline
          src={`${src}#t=0.1`}
          className="block max-h-72 w-full bg-black"
          onError={() => setFailed(true)}
        />
      ) : (
        <div className="flex h-24 items-center px-3 text-[11px] text-muted">
          正在准备视频…
        </div>
      )}
      <div className="flex items-center gap-2 px-2 py-1 text-[11px] text-muted">
        <span className="min-w-0 flex-1 truncate" data-tip={video.path}>
          {video.label || "视频"}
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
          onClick={() => void api.openMedia(video.path).catch(() => {})}
          className="shrink-0 cursor-pointer rounded border border-line px-1.5 text-[11px] text-accent hover:border-accent hover:opacity-80"
          data-tip={`用默认程序播放：${video.path}`}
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
