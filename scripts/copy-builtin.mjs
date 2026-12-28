// 把内置扩展包和发布方配置铺到构建产物旁边。
//
// 安装包里的那份由 tauri.conf.json 的 bundle.resources 负责；这里管的是
// `npm run tauri build` 直接生成的 target/debug/Kivai.exe、target/release/Kivai.exe。
// 两边目录结构必须一样：<exe 所在目录>/ExtensionTool/<id>、
// <exe 所在目录>/ExtensionPlugin/<id>、<exe 所在目录>/builtin-modules.json。
// 发现逻辑只看 exe 的父目录。
import { copyFile, cp, mkdir, rm } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const project = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const source = join(project, "src-tauri", "builtin");
const targets = [
  join(project, "src-tauri", "target", "debug"),
  join(project, "src-tauri", "target", "release"),
];

for (const target of targets) {
  await mkdir(target, { recursive: true });
  for (const category of ["ExtensionTool", "ExtensionPlugin"]) {
    const dest = join(target, category);
    // 先清掉旧副本：源里删掉/改名的内置包不能靠旧文件继续加载。
    await rm(dest, { recursive: true, force: true });
    await cp(join(source, category), dest, { recursive: true });
  }
  // 发布方的内置模块清单改名后放在 exe 旁边；旧副本先删，避免源文件删掉后
  // 构建产物里还残留一份。
  const configDest = join(target, "builtin-modules.json");
  await rm(configDest, { force: true });
  await copyFile(join(source, "modules.json"), configDest);

  // 随包默认标题栏同理：新安装 / 卸载后重装时由 exe 读它播种。
  const titlebarDest = join(target, "builtin-titlebar.json");
  await rm(titlebarDest, { force: true });
  await copyFile(join(source, "titlebar.json"), titlebarDest);
}

console.log("内置扩展已复制到 target/debug 和 target/release。");
