/**
 * 关于 / 反馈对话框共用的运行环境信息。
 *
 * WebView2 的版本只能从渲染进程的 UA 里取：Rust 侧没有稳定、直接的读法，
 * 而 UA 里的 `Edg/x.y.z` 就是 WebView2 的内核版本。系统名和架构由后端
 * （`app_info`）给，比从 UA 里猜可靠。
 */
export function webviewVersion(): string {
  return navigator.userAgent.match(/Edg\/([\d.]+)/)?.[1] ?? "—";
}

/**
 * UA 里的 Windows NT 版本。
 *
 * Win10 和 Win11 都报 `10.0`，所以它只是一个参考值，不能拿来分辨系统版本。
 */
export function windowsNtVersion(): string | null {
  return navigator.userAgent.match(/Windows NT ([\d.]+)/)?.[1] ?? null;
}

export function osLabel(os: string): string {
  if (os === "windows") return "Windows";
  if (os === "macos") return "macOS";
  if (os === "linux") return "Linux";
  return os;
}

export function archLabel(arch: string): string {
  if (arch === "x86_64") return "x64";
  if (arch === "aarch64") return "ARM64";
  return arch;
}
