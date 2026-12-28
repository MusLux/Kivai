import { useEffect, useState } from "react";
import type { ExtensionKind } from "../types";
import { PluginDefaultIcon, ToolDefaultIcon } from "./icons";

/**
 * 工具/插件图标。清单里声明了图标就用包内图片，空值或图片加载失败都回退
 * 默认图标——界面上不允许出现没有图标的扩展。
 *
 * 标题栏和扩展面板共用：工具在标题栏上只画这枚图标，名字走悬停提示。
 */
export function ExtensionGlyph({
  icon,
  kind,
  className = "h-4 w-4",
}: {
  /** 包内图标 data URL；`null` 表示没有可用的图标文件。 */
  icon: string | null;
  kind: ExtensionKind;
  className?: string;
}) {
  const [failed, setFailed] = useState(false);
  useEffect(() => setFailed(false), [icon]);

  if (!icon || failed) {
    const Fallback = kind === "tool" ? ToolDefaultIcon : PluginDefaultIcon;
    return <Fallback className={`${className} shrink-0 text-muted`} />;
  }
  return (
    <img
      src={icon}
      alt=""
      draggable={false}
      onError={() => setFailed(true)}
      className={`${className} shrink-0 rounded-[3px] object-contain`}
    />
  );
}
