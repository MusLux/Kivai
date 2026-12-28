//! 发现扩展包。
//!
//! 顺序即优先级：外部关联 > 全局扩展目录 > 安装目录。同一个 id 只在优先级
//! 最高的位置生效；低优先级的那份不加载（记在 `shadowed` 里，供管理器提示），
//! 这既让用户能用自己的包覆盖内置包，也避免模型工具表里出现两个
//! `ext__<id>__...`。
//!
//! **扩展是全局的**：工具和插件装一次，所有项目、所有会话都能看见。所以这里
//! 不再扫工作目录或项目目录——那会让「换个工作目录扩展就消失」。用户自己的包
//! 放在数据目录下的 `extensions/`（迁移说明见 `runtime::migrate_workspace_packages`）。
//!
//! 「外部关联」是用户在管理器里从任意目录链进来的包（库里只记路径，不复制）。
//! 它比全局扩展目录/安装目录靠前，因为那是用户显式添加的。
//!
//! 同一个根目录里出现重复 id（比如同名的 `ExtensionTool/x` 和
//! `ExtensionPlugin/x`）是错误：这不是覆盖，是作者写岔了，两份都不加载。
//!
//! 读清单前先看文件大小和 UTF-8。扩展清单是外部输入，不能先 `fs::read` 再
//! 想起来问它多大。

use super::manifest::{self, ExtensionKind, ExtensionManifest};
use super::ExtError;
use crate::tools::ToolScope;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 一个已通过校验的扩展包。
///
/// 内置包和用户包是同一种东西：都来自磁盘上的目录、走同一份清单校验和发现
/// 规则，唯一的区别是安装目录下的包 `built_in = true`，管理器不允许修改。
#[derive(Debug)]
pub struct ExtensionPackage {
    pub manifest: ExtensionManifest,
    /// `extension.json` 原始字节的 SHA-256（小写十六进制）。
    ///
    /// 只用来判「用户授权的那份清单还是不是这一份」。清单改一个字，指纹就变，
    /// 策略授权随之作废、要求重新授权——否则一次「顺手加了个 kivai.shell」
    /// 就等于悄悄提权。
    pub manifest_hash: String,
    /// 包目录（`.../<id>`）。
    pub root: PathBuf,
    /// 由位置推导，不读清单。
    pub scope: ToolScope,
    /// 安装目录下的内置包只读。
    pub built_in: bool,
}

impl ExtensionPackage {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    pub fn is_tool(&self) -> bool {
        self.manifest.kind == ExtensionKind::Tool
    }

    pub fn is_plugin(&self) -> bool {
        self.manifest.kind == ExtensionKind::Plugin
    }

    pub fn action(&self, id: &str) -> Option<&manifest::ActionSpec> {
        self.manifest.actions.iter().find(|a| a.id == id)
    }

    pub fn has_capability(&self, capability: manifest::Capability) -> bool {
        self.manifest.has_capability(capability)
    }
}

/// 发现结果。
#[derive(Debug, Default)]
pub struct Discovery {
    /// 已生效的包，优先级从高到低。
    pub packages: Vec<Arc<ExtensionPackage>>,
    /// 清单/目录错误。带错的那份不加载。
    pub errors: Vec<ExtError>,
    /// 被更高优先级同 id 包覆盖的包（`"id @ path"`），仅用于提示。
    pub shadowed: Vec<String>,
}

struct Source {
    base: PathBuf,
    scope: ToolScope,
    built_in: bool,
}

/// 一条外部关联。`root` 指向包目录本身（里面有 `extension.json`）。
#[derive(Clone, Debug)]
pub struct LinkedExtension {
    pub id: String,
    pub kind: ExtensionKind,
    pub root: PathBuf,
}

/// 扫描扩展。
///
/// - `install_dir`：安装目录（通常 `current_exe` 的父目录）；
/// - `user_root`：全局扩展目录（应用数据目录下的 `extensions/`）；
/// - `linked`：管理器里关联进来的外部包（只记路径，不复制）。
///
/// 两个扫描根都是全局范围：谁也不随工作目录/项目变化。
pub fn discover(
    install_dir: Option<&Path>,
    user_root: Option<&Path>,
    linked: &[LinkedExtension],
) -> Discovery {
    let mut sources = Vec::new();
    let mut seen_roots: Vec<PathBuf> = Vec::new();
    // 用户包在前、安装目录在后：同 id 时用户包覆盖内置包。
    for (root, built_in) in [(user_root, false), (install_dir, true)] {
        let Some(root) = root else { continue };
        let Ok(canon) = std::fs::canonicalize(root) else {
            continue;
        };
        if seen_roots.iter().any(|p| same_path(p, &canon)) {
            continue;
        }
        seen_roots.push(canon.clone());
        sources.push(Source {
            base: canon,
            scope: ToolScope::Global,
            built_in,
        });
    }

    let mut out = Discovery::default();
    let mut loaded: Vec<(String, PathBuf)> = Vec::new();

    // 外部关联最先：用户显式加进来的，压过扫描目录里的同名包。
    add_linked(linked, &mut loaded, &mut out);
    for source in sources {
        scan_source(&source, &mut loaded, &mut out);
    }

    out
}

/// 扫一个扫描根下的 `ExtensionTool` / `ExtensionPlugin`。
fn scan_source(source: &Source, loaded: &mut Vec<(String, PathBuf)>, out: &mut Discovery) {
    let mut in_source: Vec<(String, PathBuf, ExtensionKind)> = Vec::new();
    for (category, kind) in [
        ("ExtensionTool", ExtensionKind::Tool),
        ("ExtensionPlugin", ExtensionKind::Plugin),
    ] {
        scan_category(source, category, kind, &mut in_source, &mut out.errors);
    }
    in_source.sort_by(|a, b| a.0.cmp(&b.0));

    // 同一个根目录里同 id 出现两次：两份都不加载。先数一遍，免得先加载
    // 了第一份、看到第二份时还要回滚。
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (id, _, _) in &in_source {
        *counts.entry(id.clone()).or_default() += 1;
    }
    let mut reported: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (id, path, kind) in in_source {
        // 2026-11-01：`kivai_mcp` 空壳已从发布包里删除。老安装目录里可能还留着
        // 这份文件（NSIS 不清理），这里静默跳过，免得升级后冒出一张空插件卡。
        if source.built_in && id == "kivai_mcp" {
            continue;
        }
        if counts.get(&id).copied().unwrap_or(0) > 1 {
            if reported.insert(id.clone()) {
                out.errors.push(ExtError::new(
                    "EXT_ID_DUPLICATE",
                    format!("同一个目录里有两个 id 都是「{id}」的扩展包（其中有 {}）。两份都不加载。", path.display()),
                ));
            }
            continue;
        }
        if let Some((_, first)) = loaded.iter().find(|(loaded_id, _)| *loaded_id == id) {
            // 同一个物理目录被两个来源扫到（典型：外部关联指到了全局扩展目录里
            // 的 `ExtensionTool/<id>`，随后目录扫描又看见它）。这不是
            // 「被覆盖」，不报——否则管理器会永远提示一条指向自己的覆盖记录。
            if same_path(&path, first) {
                continue;
            }
            out.shadowed
                .push(format!("{id} @ {}（被 {} 覆盖）", path.display(), first.display()));
            continue;
        }
        match load_package(&path, kind, source) {
            Ok(pkg) => {
                loaded.push((id, path));
                out.packages.push(Arc::new(pkg));
            }
            Err(e) => out.errors.push(e),
        }
    }
}

/// 处理外部关联。路径失效只报错，不去别处找同名包——「关联的是哪一个目录」
/// 必须由记录本身说了算。
fn add_linked(
    linked: &[LinkedExtension],
    loaded: &mut Vec<(String, PathBuf)>,
    out: &mut Discovery,
) {
    for link in linked {
        let path = Path::new(&link.root);
        let canon = match std::fs::canonicalize(path) {
            Ok(canon) if canon.is_dir() => canon,
            _ => {
                out.errors.push(ExtError::new(
                    "EXT_LINK_MISSING",
                    format!(
                        "关联的扩展目录不存在：{}（扩展 id「{}」）。可以在管理器里移除这条关联。",
                        path.display(),
                        link.id
                    ),
                ));
                continue;
            }
        };
        // 记录里的 id 必须和目录名一致；不一致说明库被改过，按错误报，不猜。
        let folder = canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if folder != link.id {
            out.errors.push(ExtError::new(
                "EXT_ID_INVALID",
                format!(
                    "关联记录的 id「{}」和目录名「{folder}」不一致：{}",
                    link.id,
                    canon.display()
                ),
            ));
            continue;
        }
        if let Some((_, first)) = loaded.iter().find(|(id, _)| *id == link.id) {
            // 同一条关联记了两遍（或关联目录同时被别的来源扫到）：路径一样就
            // 不是覆盖，静默跳过。
            if same_path(&canon, first) {
                continue;
            }
            out.shadowed.push(format!(
                "{} @ {}（被 {} 覆盖）",
                link.id,
                canon.display(),
                first.display()
            ));
            continue;
        }
        let source = Source {
            base: canon.clone(),
            scope: ToolScope::Global,
            built_in: false,
        };
        match load_package(&canon, link.kind, &source) {
            Ok(pkg) => {
                loaded.push((link.id.clone(), canon));
                out.packages.push(Arc::new(pkg));
            }
            Err(e) => out.errors.push(e),
        }
    }
}

fn scan_category(
    source: &Source,
    category: &str,
    kind: ExtensionKind,
    into: &mut Vec<(String, PathBuf, ExtensionKind)>,
    errors: &mut Vec<ExtError>,
) {
    let dir = source.base.join(category);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            errors.push(ExtError::new(
                "EXT_ID_INVALID",
                format!("{} 下的目录名不是 UTF-8，跳过。", dir.display()),
            ));
            continue;
        };
        if name.starts_with('.') || name.starts_with('_') {
            continue;
        }
        if !manifest::valid_ext_id(&name) {
            errors.push(ExtError::new(
                "EXT_ID_INVALID",
                format!("{} 的目录名「{name}」不是合法扩展 id，跳过。", dir.display()),
            ));
            continue;
        }
        into.push((name, path, kind));
    }
}

fn load_package(path: &Path, kind: ExtensionKind, source: &Source) -> Result<ExtensionPackage, ExtError> {
    let bytes = read_manifest(path)?;
    parse_package(path, &bytes, kind, source.scope, source.built_in)
}

/// 校验一个「任意目录」能不能当作扩展包关联进来。
///
/// 和扫描目录不同，这里没有 `ExtensionTool` / `ExtensionPlugin` 这层目录来
/// 说明种类，所以种类以清单自己的 `kind` 为准；目录名仍必须等于清单 id。
/// 只看包本身，不读也不写别的文件。
pub fn load_standalone(root: &Path) -> Result<ExtensionPackage, ExtError> {
    let canon = std::fs::canonicalize(root).map_err(|e| {
        ExtError::new(
            "EXT_MANIFEST_READ",
            format!("读不到扩展目录 {}：{e}", root.display()),
        )
    })?;
    if !canon.is_dir() {
        return Err(ExtError::new(
            "EXT_MANIFEST_READ",
            format!("{} 不是目录。", canon.display()),
        ));
    }
    let bytes = read_manifest(&canon)?;
    let kind = manifest::declared_kind(&bytes).map_err(|e| {
        ExtError::new(
            e.code,
            format!("{}：{}", canon.join("extension.json").display(), e.message),
        )
    })?;
    parse_package(&canon, &bytes, kind, ToolScope::Global, false)
}

/// 读 `extension.json`：先看大小，再读。清单是外部输入，不能先整份读进来
/// 再想起问它多大。
fn read_manifest(package_root: &Path) -> Result<Vec<u8>, ExtError> {
    let manifest_path = package_root.join("extension.json");
    let meta = std::fs::metadata(&manifest_path).map_err(|e| {
        ExtError::new(
            "EXT_MANIFEST_READ",
            format!("读不到 {}：{e}", manifest_path.display()),
        )
    })?;
    if meta.len() > manifest::MAX_MANIFEST_BYTES {
        return Err(ExtError::new(
            "EXT_MANIFEST_READ",
            format!(
                "{} 有 {} 字节，超过 {} 字节上限。",
                manifest_path.display(),
                meta.len(),
                manifest::MAX_MANIFEST_BYTES
            ),
        ));
    }
    std::fs::read(&manifest_path).map_err(|e| {
        ExtError::new(
            "EXT_MANIFEST_READ",
            format!("读不到 {}：{e}", manifest_path.display()),
        )
    })
}

/// 清单字节的 SHA-256，小写十六进制。
///
/// 手写十六进制而不是 `format!("{:x}")`：后者依赖 sha2 输出类型的 trait 实现，
/// 升级一次 crate 就可能编不过，而这里只需要一个稳定的字符串。
fn manifest_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn parse_package(
    path: &Path,
    bytes: &[u8],
    kind: ExtensionKind,
    scope: ToolScope,
    built_in: bool,
) -> Result<ExtensionPackage, ExtError> {
    let manifest_path = path.join("extension.json");
    let manifest = manifest::parse(bytes, kind, path).map_err(|e| {
        ExtError::new(
            e.code,
            format!("{}：{}", manifest_path.display(), e.message),
        )
    })?;

    // `ui.mode = "terminal" | "browser"` 是唯一一处按「是不是内置包」分流的
    // 运行时判据。
    //
    // 它们不是能力：宿主画的界面不授予包任何对系统的调用（包自己的代码一行都不跑），
    // 提供的是**用户亲手操作的界面**。留给安装目录里的内置包，是因为第三方界面
    // 一旦能预置按键（终端）或预设地址（浏览器），就等于拿到一条静默执行或
    // 静默取数的通道。判定放在这里而不是 `manifest.rs`：只有这一层知道 `built_in`。
    if let Some(ui) = manifest
        .ui
        .as_ref()
        .filter(|ui| ui.mode.is_host_drawn())
        && !built_in
    {
        return Err(ExtError::new(
            "EXT_UI_MODE_RESERVED",
            format!(
                "{}：ui.mode = \"{}\" 只对安装目录里的开元工具开放；\
                 自建扩展不能用这种界面形态。",
                manifest_path.display(),
                ui.mode.as_str()
            ),
        ));
    }

    let folder = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if manifest.id != folder {
        return Err(ExtError::new(
            "EXT_ID_INVALID",
            format!(
                "{} 的清单 id 是「{}」，和目录名「{folder}」不一致。",
                manifest_path.display(),
                manifest.id
            ),
        ));
    }

    Ok(ExtensionPackage {
        manifest,
        manifest_hash: manifest_hash(bytes),
        root: path.to_path_buf(),
        scope,
        built_in,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::new_id;
    use serde_json::{json, Value};
    use std::fs;

    fn root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("kivai-ext-discovery-{tag}-{}", new_id()));
        fs::create_dir_all(&p).expect("create root");
        p
    }

    fn tool_manifest(id: &str) -> Value {
        json!({
            "schema": 1,
            "kind": "tool",
            "id": id,
            "name": id,
            "version": "1.0.0",
            "description": "测试用扩展工具。",
            "icon": "",
            "ui": { "mode": "html", "entry": "ui/index.html", "title": id },
            "actions": []
        })
    }

    fn plugin_manifest(id: &str) -> Value {
        json!({
            "schema": 1,
            "kind": "plugin",
            "id": id,
            "name": id,
            "version": "1.0.0",
            "description": "测试用扩展插件。",
            "icon": "",
            "actions": [{
                "id": "read",
                "title": "读文件",
                "description": "读取一个文本文件。",
                "parameters": { "type": "object", "properties": {} },
                "exec": { "kind": "file_read", "path": "notes.txt" },
                "expose": "model"
            }]
        })
    }

    /// 一个终端形态的工具清单。宿主自己画界面，所以没有 `ui.entry`。
    fn terminal_manifest(id: &str) -> Value {
        json!({
            "schema": 1,
            "kind": "tool",
            "id": id,
            "name": id,
            "version": "1.0.0",
            "description": "测试用终端。",
            "icon": "",
            "ui": { "mode": "terminal", "host": "embedded", "title": id },
            "actions": []
        })
    }

    fn write_package(root: &Path, category: &str, id: &str, manifest: &Value) {
        let pkg = root.join(category).join(id);
        fs::create_dir_all(&pkg).expect("create package");
        fs::write(pkg.join("extension.json"), manifest.to_string()).expect("write manifest");
        if category == "ExtensionTool" {
            fs::create_dir_all(pkg.join("ui")).expect("create ui");
            fs::write(pkg.join("ui/index.html"), "<!doctype html>").expect("write entry");
        }
    }

    /// 一个不在任何扫描根下的包目录（直接就是 `<parent>/<id>`）。
    fn write_standalone(parent: &Path, id: &str, manifest: &Value) -> PathBuf {
        let pkg = parent.join(id);
        fs::create_dir_all(&pkg).expect("create package");
        fs::write(pkg.join("extension.json"), manifest.to_string()).expect("write manifest");
        if manifest["kind"] == "tool" {
            fs::create_dir_all(pkg.join("ui")).expect("create ui");
            fs::write(pkg.join("ui/index.html"), "<!doctype html>").expect("write entry");
        }
        pkg
    }

    fn cleanup(roots: &[&Path]) {
        for root in roots {
            let _ = fs::remove_dir_all(root);
        }
    }

    /// 全局扩展目录 > 安装目录。低优先级那份不加载，但记进 `shadowed`，
    /// 这样管理器能说清「你看到的不是这一份」。
    #[test]
    fn user_packages_shadow_builtin_packages() {
        let install = root("install");
        let user = root("user");
        write_package(&install, "ExtensionTool", "demo", &tool_manifest("demo"));
        write_package(&user, "ExtensionTool", "demo", &tool_manifest("demo"));

        let d = discover(Some(&install), Some(&user), &[]);
        assert!(d.errors.is_empty(), "errors: {:?}", d.errors);
        assert_eq!(d.packages.len(), 1);
        assert_eq!(d.packages[0].scope, ToolScope::Global);
        assert!(!d.packages[0].built_in, "用户包覆盖内置包");
        // 扫描根会先 canonicalize（Windows 上带 `\\?\` 前缀），比较前也折一下。
        let user_canon = fs::canonicalize(&user).expect("canonicalize user root");
        assert!(d.packages[0].root.starts_with(&user_canon));
        assert_eq!(d.shadowed.len(), 1, "安装目录那份被覆盖一次");
        assert!(d.shadowed[0].contains("demo @"), "{:?}", d.shadowed);

        cleanup(&[&install, &user]);
    }

    /// 同一个根里 `ExtensionTool/x` 和 `ExtensionPlugin/x` 撞 id 不是覆盖，是
    /// 作者写岔了：两份都不加载，报一次 `EXT_ID_DUPLICATE`。
    #[test]
    fn duplicate_id_in_one_root_loads_neither() {
        let workspace = root("duplicate");
        write_package(&workspace, "ExtensionTool", "dup", &tool_manifest("dup"));
        write_package(&workspace, "ExtensionPlugin", "dup", &plugin_manifest("dup"));

        let d = discover(None, Some(&workspace), &[]);
        assert!(d.packages.is_empty());
        assert_eq!(d.errors.len(), 1, "同一个 id 只报一次");
        assert_eq!(d.errors[0].code, "EXT_ID_DUPLICATE");
        assert!(d.errors[0].message.contains("dup"));

        cleanup(&[&workspace]);
    }

    /// `ui.mode = "terminal"` 只对安装目录里的内置包开放。
    ///
    /// 这条判据按「包从哪来」分，是本项目里**唯一**一处 `built_in` 参与运行时
    /// 决定的地方（理由写在 `parse_package` 里）：终端由 Kivai 自己画、命令只接
    /// 主窗口，用户包拿到这个形态就等于拿到一个「界面一打开就能静默跑命令」的壳。
    /// 所以根本不让它加载，而不是加载之后再拦。
    #[test]
    fn terminal_mode_is_reserved_for_the_install_directory() {
        let install = root("terminal-builtin");
        let workspace = root("terminal-user");
        write_package(
            &install,
            "ExtensionTool",
            "kivai_probe_terminal",
            &terminal_manifest("kivai_probe_terminal"),
        );
        write_package(
            &workspace,
            "ExtensionTool",
            "user_terminal",
            &terminal_manifest("user_terminal"),
        );

        let d = discover(Some(&install), Some(&workspace), &[]);
        assert_eq!(d.packages.len(), 1, "只有安装目录里那份该加载");
        assert!(d.packages[0].built_in);
        assert_eq!(d.errors.len(), 1, "errors: {:?}", d.errors);
        assert_eq!(d.errors[0].code, "EXT_UI_MODE_RESERVED");
        assert!(d.errors[0].message.contains("user_terminal"));

        cleanup(&[&install, &workspace]);
    }

    /// 清单的 `kind` 必须和所在目录一致；放错目录按 `EXT_KIND` 拒绝，不猜作者
    /// 想放哪边。
    #[test]
    fn manifest_kind_must_match_the_category_folder() {
        let workspace = root("kind");
        write_package(
            &workspace,
            "ExtensionPlugin",
            "draw",
            &tool_manifest("draw"),
        );
        write_package(
            &workspace,
            "ExtensionTool",
            "notes",
            &plugin_manifest("notes"),
        );

        let d = discover(None, Some(&workspace), &[]);
        assert!(d.packages.is_empty());
        let codes: Vec<_> = d.errors.iter().map(|e| e.code).collect();
        assert_eq!(codes, vec!["EXT_KIND", "EXT_KIND"]);

        cleanup(&[&workspace]);
    }

    /// 目录存在但清单读不到：算错误，不算空包。
    #[test]
    fn a_package_without_manifest_is_an_error() {
        let workspace = root("no-manifest");
        fs::create_dir_all(workspace.join("ExtensionTool").join("bare")).expect("bare dir");

        let d = discover(None, Some(&workspace), &[]);
        assert!(d.packages.is_empty());
        assert_eq!(d.errors.len(), 1);
        assert_eq!(d.errors[0].code, "EXT_MANIFEST_READ");

        cleanup(&[&workspace]);
    }

    /// 全局扩展目录和安装目录是同一个目录时只扫一遍，不会自己覆盖自己。
    #[test]
    fn the_same_root_is_scanned_once() {
        let workspace = root("same-root");
        write_package(&workspace, "ExtensionTool", "demo", &tool_manifest("demo"));

        let d = discover(Some(&workspace), Some(&workspace), &[]);
        assert!(d.errors.is_empty(), "errors: {:?}", d.errors);
        assert_eq!(d.packages.len(), 1);
        assert!(d.shadowed.is_empty());

        cleanup(&[&workspace]);
    }

    /// 同一个物理目录被关联和工作目录扫描各看见一次，不是「覆盖」：不重复加载，
    /// 也不该留下一条指向自己的 `shadowed` 提示（管理器会一直显示它）。
    #[test]
    fn the_same_package_found_twice_is_not_shadowed() {
        let workspace = root("self-linked");
        write_package(&workspace, "ExtensionTool", "demo", &tool_manifest("demo"));
        let pkg = workspace.join("ExtensionTool").join("demo");
        let link = LinkedExtension {
            id: "demo".into(),
            kind: ExtensionKind::Tool,
            root: pkg.clone(),
        };

        let d = discover(None, Some(&workspace), &[link.clone(), link]);
        assert!(d.errors.is_empty(), "errors: {:?}", d.errors);
        assert_eq!(d.packages.len(), 1);
        assert!(d.shadowed.is_empty(), "同一目录不该报覆盖：{:?}", d.shadowed);

        cleanup(&[&workspace]);
    }

    /// 外部关联的优先级最高：关联 > 全局扩展目录 > 安装目录。低优先级那份
    /// 不加载，但要留在 `shadowed` 里，管理器才说得清「你看到的不是这一份」。
    #[test]
    fn linked_packages_beat_scanned_roots() {
        let external = root("linked-external");
        let user = root("linked-user");
        let install = root("linked-install");
        let pkg = write_standalone(&external, "demo", &tool_manifest("demo"));
        write_package(&user, "ExtensionTool", "demo", &tool_manifest("demo"));
        write_package(&install, "ExtensionTool", "demo", &tool_manifest("demo"));

        let link = LinkedExtension {
            id: "demo".into(),
            kind: ExtensionKind::Tool,
            root: pkg.clone(),
        };

        let d = discover(Some(&install), Some(&user), &[link]);
        assert!(d.errors.is_empty(), "errors: {:?}", d.errors);
        assert_eq!(d.packages.len(), 1);
        assert_eq!(d.packages[0].scope, ToolScope::Global);
        assert_eq!(
            d.packages[0].root,
            fs::canonicalize(&pkg).expect("canonicalize linked package")
        );
        assert_eq!(d.shadowed.len(), 2, "全局扩展目录和安装目录各被关联包覆盖");

        cleanup(&[&external, &user, &install]);
    }

    /// 关联目录没了：报 `EXT_LINK_MISSING`，不加载，也不去别处找同 id 的包。
    #[test]
    fn a_missing_linked_directory_is_an_error() {
        let gone = std::env::temp_dir().join(format!("kivai-ext-gone-{}", new_id()));
        let link = LinkedExtension {
            id: "demo".into(),
            kind: ExtensionKind::Tool,
            root: gone,
        };
        let d = discover(None, None, &[link]);
        assert!(d.packages.is_empty());
        assert_eq!(d.errors.len(), 1);
        assert_eq!(d.errors[0].code, "EXT_LINK_MISSING");
    }

    /// 随程序发布的内置包必须能被普通发现流程原样读出来——它们不是虚拟包，
    /// 就是安装目录下的一份份磁盘目录。
    #[test]
    fn shipping_builtin_packages_parse_as_ordinary_packages() {
        let builtin = Path::new(env!("CARGO_MANIFEST_DIR")).join("builtin");
        let d = discover(Some(&builtin), None, &[]);
        assert!(d.errors.is_empty(), "errors: {:?}", d.errors);
        assert!(d.packages.iter().all(|p| p.built_in));

        // 2026-11-01：本地 MCP 改成「一台服务器一张插件卡」，内置的空壳插件
        // `kivai_mcp` 已移除。
        assert!(!d.packages.iter().any(|p| p.id() == "kivai_mcp"));

        // 内置包是磁盘上的真实目录，不是编进 exe 的字符串：每个包根都在，
        // 目录名等于清单 id，声明过的图标和界面入口都能在包内找到。
        // 这里不绑定具体 id——随包发布的工具/插件增删是发布方的事。
        assert!(!d.packages.is_empty(), "内置包一个都没加载出来");
        for p in &d.packages {
            assert!(p.root.is_dir(), "{} 的包根不存在", p.id());
            assert_eq!(
                p.root.file_name().and_then(|s| s.to_str()),
                Some(p.id()),
                "{} 的目录名和清单 id 不一致",
                p.id()
            );
            if let Some(icon) = p.manifest.icon.as_deref().filter(|s| !s.is_empty()) {
                assert!(p.root.join(icon).is_file(), "{} 的图标不在包里", p.id());
            }
            // 终端/浏览器界面由宿主自己画，没有包内入口；只有 html 模式才有。
            if let Some(ui) = p
                .manifest
                .ui
                .as_ref()
                .filter(|ui| ui.mode == manifest::UiMode::Html)
            {
                assert!(
                    p.root.join(&ui.entry).is_file(),
                    "{} 的界面入口不在包里",
                    p.id()
                );
            }
        }

        let tool = d
            .packages
            .iter()
            .find(|p| p.id() == "kivai_mcp_config")
            .expect("内置 MCP 配置工具");
        assert!(tool.is_tool());
        assert!(tool.has_capability(manifest::Capability::McpManage));
        // 图标和界面都必须是包里的真实文件，不是编进 exe 的字符串。
        let ui = tool.manifest.ui.as_ref().expect("tool ui");
        assert!(tool.root.join(&ui.entry).is_file());
        let tool_icon = tool.manifest.icon.as_deref().expect("tool icon");
        assert!(tool.root.join(tool_icon).is_file());
    }

    /// 关联任意目录：种类从清单读；目录名仍必须等于清单 id。
    #[test]
    fn standalone_packages_are_validated_by_the_manifest() {
        let external = root("standalone");
        let good = write_standalone(&external, "demo", &tool_manifest("demo"));
        let package = load_standalone(&good).expect("valid standalone package");
        assert_eq!(package.manifest.kind, ExtensionKind::Tool);
        assert_eq!(package.scope, ToolScope::Global);
        assert!(!package.built_in);

        let wrong = write_standalone(&external, "wrong_name", &tool_manifest("demo"));
        let err = load_standalone(&wrong).expect_err("folder name must match id");
        assert_eq!(err.code, "EXT_ID_INVALID");

        cleanup(&[&external]);
    }
}

/// Windows 上路径大小写不敏感；比较时折一下。
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}
