import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { FloatChat } from "./components/FloatChat";
import { isFloatWindow } from "./lib/chatBridge";
import "./index.css";

// 同一个前端页面，按地址里的 `?float=1` 分给主窗口或小对话浮窗（用户
// 2026-12-21 定：浮窗是对话界面的简化版，不是另一份应用）。
const Root = isFloatWindow() ? FloatChat : App;

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <ErrorBoundary scope="app">
      <Root />
    </ErrorBoundary>
  </React.StrictMode>,
);
