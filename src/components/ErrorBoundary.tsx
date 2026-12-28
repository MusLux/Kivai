import { Component, type ErrorInfo, type ReactNode } from "react";

/**
 * 渲染错误的兜底。
 *
 * 2026-12-02：Agnes 一轮回复里有四次工具调用的参数不是合法 JSON，后端只能把
 * `toolCall.args` 发成 null；前端把那一行的参数写成了 `undefined`，`argSummary`
 * 里 `JSON.parse` 失败后又在 catch 里 `undefined.trim()` 炸了一次。异常落在渲染
 * 路径上，React 又没有兜底，整棵组件树被卸载——主界面直接全白，聊天记录、输入框
 * 全没了，只能重开。
 *
 * 现在有两层：`message` 只包住单条消息（一条坏数据最多坏这一条），`app` 包住
 * 整个界面（其他位置的意外错误至少还能显示原因和重载入口，而不是一片白）。
 */
export class ErrorBoundary extends Component<
  { scope: "app" | "message"; children: ReactNode },
  { error: Error | null }
> {
  state = { error: null as Error | null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    // WebView 没有日志文件，控制台是唯一能留下现场的地方。
    console.error(`[kivai] ${this.props.scope} 渲染出错`, error, info.componentStack);
  }

  render() {
    const { error } = this.state;
    if (!error) return this.props.children;

    if (this.props.scope === "message") {
      return (
        <div className="mx-5 my-2 selectable rounded border border-danger/40 bg-danger/5 px-3 py-2 text-[12px] leading-relaxed text-danger">
          这条消息显示不出来：{error.message}
        </div>
      );
    }

    return (
      <div className="flex h-screen flex-col items-center justify-center gap-3 px-8 text-center">
        <div className="text-[15px] font-medium text-ink">界面遇到了错误</div>
        <div className="max-w-[560px] selectable break-words rounded border border-line bg-panel px-3 py-2 text-left text-[12px] leading-relaxed text-danger">
          {error.message}
        </div>
        <button
          type="button"
          onClick={() => window.location.reload()}
          className="cursor-pointer rounded-md border border-accent bg-accent-soft px-3 py-1.5 text-[12px] text-accent hover:opacity-80"
        >
          重新加载界面
        </button>
        <div className="text-[11px] text-muted">
          聊天记录、设置和文件都还在，不会因为这次错误丢失。
        </div>
      </div>
    );
  }
}
