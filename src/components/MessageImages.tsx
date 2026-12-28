import { useEffect, useState } from "react";
import { api } from "../lib/ipc";
import type { ImageMeta } from "../types";

/**
 * 助手消息下面那条「这一轮它看了什么」的图带。
 *
 * 图片字节不进消息列表（一张 1568px 的截图有 1～3 MB），这里按需取：
 * 先取缩略图铺一排，点某一张才取完整图原地放大。同一个 id 的结果缓存在模块级
 * Map 里——切会话再切回来不必重新走一遍 IPC。
 */
const thumbs = new Map<string, string>();
const fulls = new Map<string, string>();

/** 缩略图小，留得多；大图一张可能几 MB，只留最近点过的十来张。 */
const THUMB_CACHE = 240;
const FULL_CACHE = 12;

/**
 * 放进缓存并在超限时丢掉最早的那张。没有这一步的话，「一个会话从头翻到尾」
 * 会把每张看过的图都留在内存里，一直涨到关掉窗口为止。
 */
function remember(cache: Map<string, string>, key: string, value: string, max: number) {
  if (!cache.has(key) && cache.size >= max) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(key, value);
}

function ImageCard({ image }: { image: ImageMeta }) {
  // `preview` 只出现在刚发出去、还没从库里回读的用户消息上：那边图还没有 id，
  // 预览就是这一份 data URL。回读之后（消息列表整体替换）走 id 那条路。
  const [thumb, setThumb] = useState<string | null>(
    () => image.preview ?? thumbs.get(image.id) ?? null,
  );
  // 默认收起；点开之后才把 `src` 换成完整图/原图，缩略图只在收起时用。
  const [full, setFull] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    if (thumb || image.preview) return;
    let live = true;
    api
      .imageThumb(image.id)
      .then((url) => {
        remember(thumbs, image.id, url, THUMB_CACHE);
        if (live) setThumb(url);
      })
      .catch(() => {
        if (live) setFailed(true);
      });
    return () => {
      live = false;
    };
  }, [image.id, image.preview, thumb]);

  const toggle = () => {
    if (full) {
      setFull(null);
      return;
    }
    if (image.preview) {
      // 乐观消息还没有 id：完整图是附件带回来的那份（长边已按接口上限缩过）。
      setFull(image.previewFull ?? image.preview);
      return;
    }
    const cached = fulls.get(image.id);
    if (cached) {
      setFull(cached);
      return;
    }
    api
      .imageData(image.id)
      .then((url) => {
        remember(fulls, image.id, url, FULL_CACHE);
        setFull(url);
      })
      .catch(() => setFailed(true));
  };

  if (failed) {
    return (
      <div
        className="flex h-16 items-center rounded border border-line bg-panel px-3 text-[11px] text-muted"
        data-tip={image.caption}
      >
        这张图已经不在了
      </div>
    );
  }

  return (
    <button
      type="button"
      onClick={toggle}
      data-tip={image.caption}
      aria-label={image.caption || "查看图片"}
      className="group/image relative max-w-full cursor-pointer overflow-hidden rounded border border-line bg-panel"
    >
      {thumb ? (
        <img
          src={full ?? thumb}
          alt={image.caption}
          draggable={false}
          className={
            full
              ? "max-h-[70vh] max-w-full object-contain"
              : "max-h-40 max-w-[260px] object-contain transition-opacity group-hover/image:opacity-90"
          }
        />
      ) : (
        <div className="h-24 w-40 animate-pulse bg-panel" />
      )}
      <span className="pointer-events-none absolute bottom-1 left-1 max-w-[90%] truncate rounded bg-black/55 px-1.5 py-0.5 text-[10px] text-white opacity-0 transition-opacity group-hover/image:opacity-100">
        {image.source === "screenshot"
          ? "截图"
          : image.source === "attachment"
            ? "附件"
            : image.source === "generated"
              ? "生成"
              : "图片"}{" "}
        · {image.width}×{image.height}
        {full ? " · 点击收起" : " · 点击看大图"}
      </span>
    </button>
  );
}

export function MessageImages({ images }: { images: ImageMeta[] }) {
  if (images.length === 0) return null;
  return (
    <div className="mb-2 flex flex-wrap gap-2">
      {images.map((image) => (
        <ImageCard key={image.id} image={image} />
      ))}
    </div>
  );
}
