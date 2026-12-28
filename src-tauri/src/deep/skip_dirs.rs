//! 搜索、检查点共用的「不往里走」目录名单。
//!
//! 这些目录的共同点：名字固定、体量大、里面的东西几乎永远不是「看我的工程」
//! 想要的答案。生成物还会挤占文件数/解析数上限，把真正的源码顶掉。
//!
//! **只放生成物和依赖**，不要放可能装源码的目录名（比如 `src`、`lib`、
//! `packages`）：跳过它们的代价是模型看不见项目的一部分，而且没有任何提示。

/// 目录名，小写。调用方按小写比较（Windows 文件名本身不区分大小写）。
pub(crate) const SKIP_DIRS: &[&str] = &[
    // 版本库
    ".git",
    ".hg",
    ".svn",
    // JS / TS
    "node_modules",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".angular",
    ".cache",
    "coverage",
    ".nyc_output",
    // Rust / Java / Kotlin / Gradle
    "target",
    ".gradle",
    // C# / .NET：`bin`、`obj` 是编译产物，`obj` 里还有自动生成的 .cs
    "bin",
    "obj",
    // Python
    ".venv",
    "venv",
    "env",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".tox",
    // 编辑器 / 系统
    ".idea",
    ".vs",
    ".vscode",
    "__MACOSX",
    // 基础设施
    ".terraform",
    // Apple 构建产物
    "Pods",
    "DerivedData",
];

/// 这个目录名要不要整个跳过（大小写不敏感）。
pub(crate) fn skip_dir(name: &str) -> bool {
    SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(name))
}
