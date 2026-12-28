//! 一轮深度AI 里加载哪些扩展。
//!
//! 顺序：深度AI 开着 → 扫全局扩展目录和安装目录，再并上管理器里关联的外部包 →
//! 读插件开关 → 按窗口状态挑出可给模型的动作用于 `ToolSet`。深度AI 关着时调用方
//! **根本不会调到这**，所以这里不需要再判一次开关；工作目录有没有、是哪个，
//! 都不影响扫到什么。
//!
//! **扩展是全局的**：加载结果和工作目录/项目无关。工作目录只在动作执行时当
//! 数据边界（见 `ToolCtx::ws()`），不决定扩展看不看得见。
//!
//! 发现错误不是致命错误：一个包写坏了，其他包照常加载，错误回给管理器/回复末尾。

use super::action;
use super::builtin_config;
use super::capability;
use super::discovery::{self, Discovery};
use super::manifest::ExtensionKind;
use super::store::{self, LOCKED_MCP_MODULE_NAME};
use super::WindowRegistry;
use crate::deep::mcp::config::{expand, expand_map, McpServerConfig, Transport};
use crate::error::Result;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 安装目录：exe 所在的目录。开元扩展在它下面的 `ExtensionTool` / `ExtensionPlugin`。
pub fn install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// 全局扩展目录：和 `kivai.db` 同级的数据目录下的 `extensions/`。
///
/// 用户写的工具/插件都装在这里，**一处装、处处见**。结构仍是
/// `ExtensionTool/<id>` / `ExtensionPlugin/<id>`，和安装目录里的内置包一样。
pub fn user_extensions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("extensions")
}

/// 随程序安装的**公共文档**目录（`<安装目录>/docs`）。
///
/// 里面有扩展格式说明、schema 和示例。它是给模型读的规则来源，所以：
///
/// - 深度那条路由只读的 `kivai_extension_doc` 按需读，不看权限档；
/// - **不能写**，完全权限也一样（写路径在 `Workspace::guard_readonly` 里拒）。
///
/// 目录不存在时返回 `None`：源码里直接跑、还没出包时本来就没有这份拷贝，
/// 这时 [`super::DECLARATION_NOTE`] 的摘要仍然能答能力边界，只是读不到全文。
pub fn public_docs_dir() -> Option<PathBuf> {
    install_dir()
        .map(|dir| dir.join("docs"))
        .filter(|dir| dir.is_dir())
}

/// 这一轮加载出来的扩展。
pub struct LoadedExtensions {
    pub discovery: Discovery,
    pub tools: Vec<Arc<dyn crate::tools::Tool>>,
    /// 开关打开的插件 id。管理器/提示词用。
    pub enabled_plugins: HashSet<String>,
}

impl LoadedExtensions {
    pub fn error_messages(&self) -> Vec<String> {
        self.discovery
            .errors
            .iter()
            .map(|e| e.to_string())
            .collect()
    }

}

/// 把关联表转成发现层要的形状。坏 kind 直接跳过——那说明库被改过，不该让它
/// 带崩整轮加载。
fn linked_extensions(conn: &Connection) -> Result<Vec<discovery::LinkedExtension>> {
    Ok(store::linked_list(conn)?
        .into_iter()
        .filter_map(|link| {
            let kind = match link.kind.as_str() {
                "tool" => ExtensionKind::Tool,
                "plugin" => ExtensionKind::Plugin,
                _ => return None,
            };
            Some(discovery::LinkedExtension {
                id: link.extension_id,
                kind,
                root: PathBuf::from(link.root),
            })
        })
        .collect())
}

// ─────────────────────── 旧的工作目录包 → 全局扩展目录 ───────────────────────

/// 把旧版本留在工作目录/项目目录里的扩展包**复制**到全局扩展目录。
///
/// 2026-11 之前，`ExtensionTool` / `ExtensionPlugin` 是按工作目录扫描的，所以
/// 同一个包换个项目就看不见。现在扩展是全局的，旧包要归到 `user_extensions_dir`
/// 才能继续出现。这里只复制、不删原目录：用户自己的文件一个字节都不动；全局
/// 目录里已经有同 id 的包时保持原样（不覆盖用户后来改过的那份）。
///
/// 返回需要告诉用户的提示（复制失败等），调用方负责 `eprintln!`；这个函数自己
/// 从不 `?` 到调用方——迁移失败不该拦启动，也不该拦发消息。
///
/// `roots` 是用户会用到的工作目录/项目目录。同一个根只处理一次。
pub fn migrate_workspace_packages(
    conn: &Connection,
    user_root: &Path,
    roots: &[PathBuf],
) -> Vec<String> {
    let mut notes = Vec::new();
    let install = install_dir().and_then(|p| std::fs::canonicalize(p).ok());

    for category in ["ExtensionTool", "ExtensionPlugin"] {
        if let Err(e) = std::fs::create_dir_all(user_root.join(category)) {
            notes.push(format!("建全局扩展目录失败：{e}"));
        }
    }

    let mut seen: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(canon) = std::fs::canonicalize(root) else {
            continue;
        };
        if !canon.is_dir() {
            continue;
        }
        // 全局扩展目录自己、安装目录都不是「工作目录里的旧包」。
        if canon.starts_with(user_root) || install.as_ref().is_some_and(|i| canon.starts_with(i)) {
            continue;
        }
        if seen.iter().any(|p| p == &canon) {
            continue;
        }
        seen.push(canon.clone());

        for (category, kind) in [
            ("ExtensionTool", ExtensionKind::Tool),
            ("ExtensionPlugin", ExtensionKind::Plugin),
        ] {
            let dir = canon.join(category);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let src = entry.path();
                if !src.is_dir() {
                    continue;
                }
                let Some(id) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if id.starts_with('.') || id.starts_with('_') || !super::manifest::valid_ext_id(&id)
                {
                    continue;
                }
                // 只迁「能正常加载」的包：清单坏了的那份留在原地，不把坏包带进全局目录。
                let Ok(package) = discovery::load_standalone(&src) else {
                    continue;
                };
                if package.manifest.kind != kind {
                    continue;
                }
                let dst = user_root.join(category).join(&id);
                if dst.exists() {
                    // 全局目录里已经有一份同 id 的包：以它为准，不覆盖。
                    continue;
                }
                match copy_package_dir(&src, &dst) {
                    Ok(()) => {
                        // 老的外部关联如果正指着工作目录里的这一份，把它改指到
                        // 全局副本，否则下一轮会报「被同 id 的包覆盖」。
                        let src_str = src.to_string_lossy().to_string();
                        let dst_str = dst.to_string_lossy().to_string();
                        if let Err(e) = store::linked_repoint(conn, &id, &src_str, &dst_str) {
                            notes.push(format!("把「{id}」的旧关联改指到全局目录失败：{e}"));
                        }
                    }
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&dst);
                        notes.push(format!(
                            "把「{id}」从 {} 复制到全局扩展目录失败：{e}",
                            crate::deep::paths::display(&src)
                        ));
                    }
                }
            }
        }
    }
    notes
}

/// 复制一个包目录。目标必须不存在；中途失败由调用方把半成品删掉。
fn copy_package_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_package_dir(&entry.path(), &to)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &to)?;
        }
        // 符号链接跳过：不跟着它把包目录外面的东西复制进来。
    }
    Ok(())
}

/// 启动迁移用：扫安装目录、全局扩展目录和关联包，返回声明了 `mcp` 的插件 id。
///
/// 只为了把老的「MCP 全关」状态翻译成「把这些插件关掉」。扩展是全局的，这里
/// 扫到的就是用户之后会看到的全部来源。
pub fn mcp_plugin_ids(conn: &Connection, user_root: Option<&Path>) -> Result<Vec<String>> {
    let linked = linked_extensions(conn)?;
    let discovery = discovery::discover(install_dir().as_deref(), user_root, &linked);
    Ok(discovery
        .packages
        .iter()
        .filter(|package| package.is_plugin() && package.manifest.mcp.is_some())
        .map(|package| package.id().to_string())
        .collect())
}

/// 首次启用确认要绑定的东西：命令哈希 + 包根目录。
///
/// 用规范化后的路径：同一个包经由不同盘符/短路径写法打开，不应该被当成「换了
/// 目录」；反过来，把包挪到别处就必须重新确认。
pub fn mcp_approval_target(
    package: &super::discovery::ExtensionPackage,
) -> Option<(String, String)> {
    let spec = package.manifest.mcp.as_ref()?;
    let root = std::fs::canonicalize(&package.root)
        .unwrap_or_else(|_| package.root.clone())
        .to_string_lossy()
        .to_string();
    Some((spec.command_hash(), root))
}

/// 这个包要不要过首次启用确认。内置包免确认；不声明 `mcp` 的包无关。
pub fn mcp_approval_required(package: &super::discovery::ExtensionPackage) -> bool {
    !package.built_in && package.manifest.mcp.is_some()
}

/// 确认过、而且确认的就是当前这份命令和这个目录。
pub fn mcp_approved(
    conn: &Connection,
    package: &super::discovery::ExtensionPackage,
) -> Result<bool> {
    if !mcp_approval_required(package) {
        return Ok(true);
    }
    let Some((hash, root)) = mcp_approval_target(package) else {
        return Ok(true);
    };
    let Some(approval) = store::mcp_approval_get(conn, package.id())? else {
        return Ok(false);
    };
    Ok(approval.command_hash == hash && approval.package_root == root)
}

/// 打开一个 MCP 插件开关前的检查。
///
/// 三条直接写库的路径（管理器开关、能力授权、策略授权）都要过它：只在运行时
/// 过滤的话，界面会显示「开着」，用户以为它生效了。
pub fn ensure_mcp_enable_allowed(
    conn: &Connection,
    package: &super::discovery::ExtensionPackage,
) -> Result<()> {
    if mcp_approved(conn, package)? {
        return Ok(());
    }
    Err(crate::error::KivaiError::Msg(format!(
        "「{}」第一次打开前要先确认它会启动什么命令。确认入口在扩展面板的这张卡上。",
        package.manifest.name
    )))
}

/// 这一轮要连的本地 MCP 服务器（来自启用、已确认的插件）。
///
/// 构造函数只产出配置，不连接；`Err` 条目交给 pool 报告，一台写坏了不连累别人。
/// `local_env` 是 `mcp.json` 里 `localServers` 的覆盖值。
pub fn mcp_servers(
    conn: &Connection,
    packages: &[Arc<super::discovery::ExtensionPackage>],
    enabled: &HashSet<String>,
    local_env: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<Vec<std::result::Result<McpServerConfig, String>>> {
    let mut out = Vec::new();
    for package in packages {
        if !package.is_plugin()
            || !enabled.contains(package.id())
            || package.manifest.mcp.is_none()
        {
            continue;
        }
        // 运行时再核一次：未确认的插件不产生服务器（`load` 已经把它从
        // `enabled_plugins` 里剔掉，这里是最后一道）。
        if !mcp_approved(conn, package)? {
            continue;
        }
        if let Some(server) = local_server(package, local_env) {
            out.push(server);
        }
    }
    Ok(out)
}

/// 一个 MCP 插件对应的服务器配置（不看开关和确认状态）。
///
/// `None` = 这个包没有声明 `mcp`。配置工具的「测试」和运行时共用这一份构造，
/// 免得两边对相对路径/`cwd`/env 覆盖各算一次、结果对不上。
pub fn local_server(
    package: &super::discovery::ExtensionPackage,
    local_env: &BTreeMap<String, BTreeMap<String, String>>,
) -> Option<std::result::Result<McpServerConfig, String>> {
    let spec = package.manifest.mcp.as_ref()?;
    Some(build_local_server(
        package.id(),
        package.manifest.name.as_str(),
        spec,
        local_env,
        package,
    ))
}

fn build_local_server(
    id: &str,
    shown: &str,
    spec: &super::manifest::McpSpec,
    local_env: &BTreeMap<String, BTreeMap<String, String>>,
    package: &super::discovery::ExtensionPackage,
) -> std::result::Result<McpServerConfig, String> {
    let fail = |what: &str, e: String| format!("MCP 插件「{shown}」的{what}：{e}");

    let command = expand(&spec.command).map_err(|e| fail("command", e))?;
    let args = spec
        .args
        .iter()
        .map(|arg| expand(arg))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| fail("参数", e))?;
    let mut env = spec.env.clone();
    if let Some(overrides) = local_env.get(id) {
        for (key, value) in overrides {
            env.insert(key.clone(), value.clone());
        }
    }
    let env = expand_map(&env, shown, "环境变量").map_err(|e| fail("环境变量", e))?;

    Ok(McpServerConfig {
        // 独立命名空间：不会和用户在 mcp.json 里起的名字撞车，也就不会继承
        // 远端服务器 `permissions.allow` 里同前缀的「总是允许」。
        name: format!("plugin_{id}"),
        display_name: Some(shown.to_string()),
        transport: Transport::Stdio,
        command: Some(command),
        args,
        env,
        url: None,
        headers: BTreeMap::new(),
        cwd: Some(
            std::fs::canonicalize(&package.root).unwrap_or_else(|_| package.root.clone()),
        ),
    })
}

/// 加载一轮。
///
/// `user_root` 是全局扩展目录。**扩展看不看得见只由深度AI 开关决定**，和当前
/// 工作目录/项目无关；工作目录只在动作执行时当数据边界。
pub fn load(
    conn: &Connection,
    user_root: Option<&Path>,
    windows: &WindowRegistry,
    http: &reqwest::Client,
) -> Result<LoadedExtensions> {
    let install = install_dir();
    let linked = linked_extensions(conn)?;
    let mut discovery = discovery::discover(install.as_deref(), user_root, &linked);

    // 用户从管理器里移除过的扫描包不再出现。内置包永远不会被标记。
    let removed = store::removed_ids(conn)?;
    if !removed.is_empty() {
        discovery
            .packages
            .retain(|package| package.built_in || !removed.contains(package.id()));
    }

    // 发布方配置（如果有）决定开元分类里有哪些只读模块。文件缺失/写坏时
    // `load` 返回 None，下面整段退回按包清单分组的旧行为。
    let builtin_config = builtin_config::load(install.as_deref());

    // 默认「未分类」模块总是存在。有发布方配置时，MCP 两个固定模块不再由
    // 这里强行创建——配置里删掉就该真的没有。
    if builtin_config.is_some() {
        store::ensure_default_modules_with(conn, false)?;
    } else {
        store::ensure_default_modules(conn)?;
    }

    // 「MCP（自建）」是固定模块：不管现在有没有 MCP 插件，它都得在，否则用户
    // 装第一个本地 MCP 插件之前会在面板里找不到该看哪儿。建不出来不该带崩整轮
    // 加载（模块表是界面归属，不是运行时权限），所以这里只记一笔，不 `?`。
    if let Err(e) = store::ensure_locked_mcp_module(conn) {
        eprintln!("[扩展] 建「{LOCKED_MCP_MODULE_NAME}」模块失败：{e}");
    }

    // 2026-11-01：内置插件 `kivai_mcp` 已从发布包里删除。老安装目录里的文件
    // 由 NSIS 钩子清理，库里的开关/成员/确认行在这里兜底清掉，免得升级后
    // 面板里还挂着一张没有清单可对应的空插件卡。
    if let Err(e) = store::drop_obsolete_extension(conn, "kivai_mcp") {
        eprintln!("[扩展] 清理旧内置插件 kivai_mcp 的库内状态失败：{e}");
    }

    // 配置生效时，模块的增删改和包归属都在这里一次算好；同步失败就回退旧行为，
    // 不让一份写坏的配置把整轮扩展加载带崩。
    let placements = builtin_config
        .as_ref()
        .and_then(|config| builtin_config::sync(conn, config).ok());

    let mut enabled_plugins = HashSet::new();
    for package in &discovery.packages {
        // 老库按模块名记的归属先迁到模块表。
        let _ = store::migrate_legacy_links(conn, package.id(), package.manifest.kind.as_str());
        if package.built_in {
            // 内置包的模块归属只认发布方清单 `builtin-modules.json`；配置缺失/
            // 写坏时清空归属，包直接挂在开元分类下，不按包内清单建模块。
            let modules = placements
                .as_ref()
                .map(|p| p.modules_for(package.manifest.kind, package.id()))
                .unwrap_or(&[]);
            store::replace_builtin_module_memberships(
                conn,
                package.id(),
                package.manifest.kind.as_str(),
                modules,
            )?;
        } else {
            // 用户包不自带上级模块，也不按清单自动建模块：首次出现直接挂在
            // 自建分类下（默认桶），分组由用户在面板里自己建模块、拖进去。
            if package.is_plugin() && package.manifest.mcp.is_some() {
                // 本地 MCP 插件钉进「MCP（自建）」，不能拖出去。钉不进去只说明
                // 模块满了这类界面问题，不该带崩整轮加载：退回默认模块，下一轮
                // 发现还会再试。
                if let Err(e) = store::pin_mcp_package(conn, package.id()) {
                    eprintln!("[扩展] 把 MCP 插件「{}」钉进固定模块失败：{e}", package.id());
                    store::ensure_user_package_module(
                        conn,
                        package.id(),
                        package.manifest.kind.as_str(),
                    )?;
                }
            } else {
                // 失去 `mcp` 的旧包要从锁定模块里放出来，再落回默认模块。
                if package.is_plugin() {
                    store::unpin_mcp_package(conn, package.id())?;
                }
                // 没有归属的用户包落到默认「未分类」模块。
                store::ensure_user_package_module(
                    conn,
                    package.id(),
                    package.manifest.kind.as_str(),
                )?;
            }
        }
        if package.is_plugin()
            && store::plugin_enabled(conn, package.id(), package.manifest.default_enabled)?
        {
            enabled_plugins.insert(package.id().to_string());
        }
    }

    // 未确认的本地 MCP 插件不生效：面板可以显示「开着」，但这一轮不能有工具。
    // 剔的是 `enabled_plugins` 而不是只过滤服务器列表，否则工具表和提示词会打架。
    for package in &discovery.packages {
        if package.is_plugin()
            && package.manifest.mcp.is_some()
            && !mcp_approved(conn, package)?
        {
            enabled_plugins.remove(package.id());
        }
    }

    // 开着却缺能力的插件落成关：开关和授权必须一致，否则管理器只能显示
    // 「开 + 待授权」。放在拼工具表之前，`enabled_plugins` 就是下一段的输入。
    let _ = capability::disable_without_grant(conn, &discovery.packages, &mut enabled_plugins)?;
    let grants = capability::grants_for(conn, &discovery.packages)?;
    // 第 3 层：用户逐动作关掉「给模型」的那些。界面桥不走这里，照常可用。
    let hidden = super::visibility::hidden_actions(conn)?;

    let tools = action::tools_for(
        &discovery.packages,
        |id| enabled_plugins.contains(id),
        windows,
        http,
        &grants,
        &hidden,
    );

    Ok(LoadedExtensions {
        discovery,
        tools,
        enabled_plugins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use serde_json::json;
    use std::fs;

    /// 一个临时目录：工作目录、库文件、扩展包都放里面，`Drop` 时一起删。
    struct Temp {
        dir: PathBuf,
    }

    impl Temp {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-ext-runtime-{tag}-{}",
                db::new_id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self { dir }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn write_plugin(workspace: &Path, id: &str, default_enabled: bool) {
        write_plugin_at(&workspace.join("ExtensionPlugin"), id, default_enabled);
    }

    /// 测试里的插件动作都是 `file_read`，对应 `fs.read`。先授权再打开开关，
    /// 否则加载时会被 `disable_without_grant` 落成关（这是有意为之的判据）。
    fn grant_fs_read(
        conn: &Connection,
        packages: &[Arc<crate::deep::extension::discovery::ExtensionPackage>],
        id: &str,
    ) {
        let package = packages
            .iter()
            .find(|p| p.id() == id)
            .expect("package for grant");
        crate::deep::extension::capability::save_grant(
            conn,
            package,
            &[crate::deep::extension::manifest::Capability::FsRead],
            "always",
        )
        .expect("grant");
    }

    fn write_plugin_at(parent: &Path, id: &str, default_enabled: bool) {
        let pkg = parent.join(id);
        fs::create_dir_all(&pkg).expect("create package");
        let manifest = json!({
            "schema": 1,
            "kind": "plugin",
            "id": id,
            "name": id,
            "version": "1.0.0",
            "description": "测试用扩展插件。",
            "icon": "",
            "default_enabled": default_enabled,
            "actions": [{
                "id": "read",
                "title": "读文件",
                "description": "读取一个文本文件。",
                "parameters": { "type": "object", "properties": {} },
                "exec": { "kind": "file_read", "path": "notes.txt" },
                "expose": "model"
            }]
        });
        fs::write(pkg.join("extension.json"), manifest.to_string()).expect("write manifest");
    }

    /// 一个本地 MCP 插件：零动作、只有一个 `mcp` 块。
    fn write_mcp_plugin_at(
        parent: &Path,
        id: &str,
        command: &str,
        default_enabled: bool,
    ) {
        let pkg = parent.join(id);
        fs::create_dir_all(&pkg).expect("create package");
        let env: serde_json::Map<String, serde_json::Value> = [
            ("APP_ID".to_string(), json!("default")),
            ("APP_TOKEN".to_string(), json!("")),
        ]
        .into_iter()
        .collect();
        let manifest = json!({
            "schema": 1,
            "kind": "plugin",
            "id": id,
            "name": "微信发送",
            "version": "1.0.0",
            "description": "启动包内的本地 MCP 服务器。",
            "icon": "",
            "default_enabled": default_enabled,
            "actions": [],
            "mcp": {
                "command": command,
                "args": ["server.py"],
                "env": env
            }
        });
        fs::write(pkg.join("extension.json"), manifest.to_string()).expect("write manifest");
    }

    #[test]
    fn an_mcp_plugin_needs_approval_before_it_yields_a_server() {
        let temp = Temp::new("mcp-approval");
        let workspace_dir = temp.dir.join("workspace");
        fs::create_dir_all(&workspace_dir).expect("create workspace");
        write_mcp_plugin_at(
            &workspace_dir.join("ExtensionPlugin"),
            "wechat_send",
            "python",
            true,
        );

        // 扩展是全局的：这里的 `workspace_dir` 当全局扩展目录用，加载本身
        // 不再需要 `Workspace`。
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");
        let windows = WindowRegistry::new();
        let http = reqwest::Client::new();

        let loaded = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        let package = loaded
            .discovery
            .packages
            .iter()
            .find(|p| p.id() == "wechat_send")
            .cloned()
            .expect("package");
        assert!(
            !loaded.enabled_plugins.contains("wechat_send"),
            "没确认过的 MCP 插件不能被当成开着"
        );
        let enabled: HashSet<String> = ["wechat_send".to_string()].into_iter().collect();
        let env = BTreeMap::new();
        assert!(
            mcp_servers(&conn, std::slice::from_ref(&package), &enabled, &env)
                .expect("servers")
                .is_empty(),
            "没确认过就不该产生服务器"
        );
        assert!(ensure_mcp_enable_allowed(&conn, &package).is_err());

        let (hash, root) = mcp_approval_target(&package).expect("target");
        store::mcp_approval_set(&conn, "wechat_send", &hash, &root).expect("approve");
        assert!(ensure_mcp_enable_allowed(&conn, &package).is_ok());

        let mut servers = mcp_servers(&conn, std::slice::from_ref(&package), &enabled, &env)
            .expect("servers");
        assert_eq!(servers.len(), 1);
        let server = servers.remove(0).expect("server");
        assert_eq!(server.name, "plugin_wechat_send");
        assert_eq!(server.shown_name(), "微信发送");
        assert_eq!(
            server.cwd.as_deref(),
            Some(fs::canonicalize(&package.root).expect("canonical").as_path())
        );
        assert_eq!(server.env["APP_ID"], "default");

        // 用户覆盖值压过清单默认值。
        let mut env = BTreeMap::new();
        env.insert(
            "wechat_send".to_string(),
            BTreeMap::from([("APP_ID".to_string(), "mine".to_string())]),
        );
        let server = mcp_servers(&conn, std::slice::from_ref(&package), &enabled, &env)
            .expect("servers")
            .remove(0)
            .expect("server");
        assert_eq!(server.env["APP_ID"], "mine");

        // 关掉插件就不产生服务器。
        assert!(
            mcp_servers(&conn, &[package.clone()], &HashSet::new(), &env)
                .expect("servers")
                .is_empty()
        );

        // 命令改了，旧确认作废。
        write_mcp_plugin_at(
            &workspace_dir.join("ExtensionPlugin"),
            "wechat_send",
            "python3",
            true,
        );
        let loaded = load(&conn, Some(&workspace_dir), &windows, &http).expect("reload");
        let changed = loaded
            .discovery
            .packages
            .iter()
            .find(|p| p.id() == "wechat_send")
            .cloned()
            .expect("package");
        assert!(!mcp_approved(&conn, &changed).expect("approved"), "换命令要重新确认");
        assert!(!loaded.enabled_plugins.contains("wechat_send"));
    }

    /// 插件只有在开关打开时才进工具表；默认归属第一次登记后就以关联表为准。
    /// 这条把 `load` 里的三件事串起来：发现 → 开关 → 动作注册。
    #[test]
    fn a_plugin_action_appears_only_while_its_switch_is_on() {
        let temp = Temp::new("switch");
        let workspace_dir = temp.dir.join("workspace");
        fs::create_dir_all(&workspace_dir).expect("create workspace");
        write_plugin(&workspace_dir, "notes", false);

        // 扩展是全局的：这里的 `workspace_dir` 当全局扩展目录用，加载本身
        // 不再需要 `Workspace`。
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");
        let windows = WindowRegistry::new();
        let http = reqwest::Client::new();
        let names = |loaded: &LoadedExtensions| -> Vec<String> {
            loaded.tools.iter().map(|t| t.name().to_string()).collect()
        };

        let first = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert!(!first.enabled_plugins.contains("notes"), "用户插件默认关着");
        assert!(names(&first).is_empty(), "关着的插件不能注册动作");
        // 插件要有了能力授权才开得起来（第 2 层）。没授权时开关会被落成关。
        grant_fs_read(&conn, &first.discovery.packages, "notes");
        let modules = store::module_list(&conn).expect("modules");
        assert!(
            modules.iter().all(|m| !(m.kind == "plugin" && m.name == "笔记")),
            "用户插件不自带上级模块，不按清单建模块"
        );
        assert_eq!(
            store::module_ids_of(&conn, "notes").expect("members"),
            vec![store::DEFAULT_PLUGIN_MODULE_ID.to_string()],
            "没有归属的用户插件直接落在默认桶（面板二级直挂）"
        );

        store::set_plugin_enabled(&conn, "notes", true).expect("enable");
        let second = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert!(second.enabled_plugins.contains("notes"));
        assert_eq!(names(&second), vec!["ext__notes__read"]);

        store::set_plugin_enabled(&conn, "notes", false).expect("disable");
        let third = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert!(!third.enabled_plugins.contains("notes"));
        assert!(names(&third).is_empty(), "关掉后下一轮立即消失");
    }

    /// 第 3 层：管理器里关掉「给模型」的动作不进工具表，重新打开就回来；
    /// 插件本身的开关不受影响。
    #[test]
    fn the_model_visibility_switch_hides_only_that_action() {
        let temp = Temp::new("visible");
        let workspace_dir = temp.dir.join("workspace");
        fs::create_dir_all(&workspace_dir).expect("create workspace");
        write_plugin(&workspace_dir, "notes", false);

        // 扩展是全局的：这里的 `workspace_dir` 当全局扩展目录用，加载本身
        // 不再需要 `Workspace`。
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");
        let windows = WindowRegistry::new();
        let http = reqwest::Client::new();
        let names = |loaded: &LoadedExtensions| -> Vec<String> {
            loaded.tools.iter().map(|t| t.name().to_string()).collect()
        };

        let first = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        grant_fs_read(&conn, &first.discovery.packages, "notes");
        store::set_plugin_enabled(&conn, "notes", true).expect("enable");
        let shown = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert_eq!(names(&shown), vec!["ext__notes__read"]);

        crate::deep::extension::visibility::set_model_enabled(&conn, "notes", "read", false)
            .expect("hide");
        let hidden = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert!(hidden.enabled_plugins.contains("notes"), "只关可见性，不动插件开关");
        assert!(names(&hidden).is_empty(), "关掉的动作不给模型");

        crate::deep::extension::visibility::set_model_enabled(&conn, "notes", "read", true)
            .expect("show");
        let again = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert_eq!(names(&again), vec!["ext__notes__read"]);
    }

    /// 关联进来的包不在任何扫描根里，也能进工具表；移除关联后下一轮就没它。
    #[test]
    fn a_linked_package_loads_without_a_scan_root() {
        let temp = Temp::new("linked");
        let workspace_dir = temp.dir.join("workspace");
        let external = temp.dir.join("external");
        fs::create_dir_all(&workspace_dir).expect("create workspace");
        fs::create_dir_all(&external).expect("create external");
        write_plugin_at(&external, "notes", false);
        let pkg = external.join("notes");

        // 扩展是全局的：这里的 `workspace_dir` 当全局扩展目录用，加载本身
        // 不再需要 `Workspace`。
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");
        store::linked_add(&conn, "notes", "plugin", &pkg.to_string_lossy()).expect("link");

        let windows = WindowRegistry::new();
        let http = reqwest::Client::new();
        // 关联的包要先发现一次才能拿到清单哈希；授权后再打开开关。
        let discovered = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert!(discovered
            .discovery
            .packages
            .iter()
            .any(|p| p.id() == "notes"));
        grant_fs_read(&conn, &discovered.discovery.packages, "notes");
        store::set_plugin_enabled(&conn, "notes", true).expect("enable");

        let loaded = load(&conn, Some(&workspace_dir), &windows, &http).expect("load");
        assert_eq!(
            loaded
                .tools
                .iter()
                .map(|t| t.name().to_string())
                .collect::<Vec<_>>(),
            vec!["ext__notes__read"]
        );
        let notes_pkg = loaded
            .discovery
            .packages
            .iter()
            .find(|p| p.id() == "notes")
            .expect("关联的包");
        assert_eq!(notes_pkg.scope, crate::tools::ToolScope::Global);
        assert!(!notes_pkg.built_in);

        store::forget_extension(&conn, "notes").expect("remove");
        let after = load(&conn, Some(&workspace_dir), &windows, &http).expect("load after unlink");
        assert!(after.tools.is_empty(), "移除关联后不再加载");
    }

    /// 没有工作目录时扩展照样加载：可见性只看深度AI 开关。
    ///
    /// 关联进来的包本来就不在任何扫描根里；工作目录传 `None` 只是少扫一个目录，
    /// 不能因此一个包都不报——那会把「没选工作目录」变成整个扩展功能的门禁。
    #[test]
    fn linked_packages_load_without_a_workspace() {
        let temp = Temp::new("no-ws");
        let external = temp.dir.join("external");
        fs::create_dir_all(&external).expect("create external");
        write_plugin_at(&external, "notes", false);
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");
        store::linked_add(&conn, "notes", "plugin", &external.join("notes").to_string_lossy())
            .expect("link");

        let windows = WindowRegistry::new();
        let http = reqwest::Client::new();
        let loaded = load(&conn, None, &windows, &http).expect("load without workspace");
        assert!(
            loaded.discovery.packages.iter().any(|p| p.id() == "notes"),
            "工作目录没设时关联包仍然可见"
        );
    }

    /// 旧的工作目录/项目目录里的包会被**复制**进全局扩展目录：原目录一个字节
    /// 都不动，第二次迁移也不会重复复制。
    #[test]
    fn legacy_packages_are_copied_into_the_global_dir() {
        let temp = Temp::new("migrate");
        let legacy = temp.dir.join("legacy");
        fs::create_dir_all(&legacy).expect("create legacy root");
        write_plugin(&legacy, "notes", false);
        let user = temp.dir.join("user");
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");

        let notes = migrate_workspace_packages(&conn, &user, &[legacy.clone()]);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(user.join("ExtensionPlugin/notes/extension.json").is_file());
        assert!(
            legacy.join("ExtensionPlugin/notes/extension.json").is_file(),
            "只复制，不删原目录"
        );

        // 再跑一次：全局那份已经在了，保持原样，不产生第二份。
        let again = migrate_workspace_packages(&conn, &user, &[legacy]);
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(
            fs::read_dir(user.join("ExtensionPlugin")).unwrap().count(),
            1
        );
    }

    /// 扩展只在全局扩展目录（以及安装目录、关联）里找：项目/工作目录里的包不再算数。
    #[test]
    fn packages_outside_the_global_dir_are_not_discovered() {
        let temp = Temp::new("not-global");
        let user_dir = temp.dir.join("user");
        let project_dir = temp.dir.join("project");
        fs::create_dir_all(&user_dir).expect("create user root");
        fs::create_dir_all(&project_dir).expect("create project");
        write_plugin(&project_dir, "only_here", false);
        let conn = db::open(&temp.dir.join("kivai.db")).expect("open db");
        let windows = WindowRegistry::new();
        let http = reqwest::Client::new();

        let before = load(&conn, Some(&user_dir), &windows, &http).expect("load");
        assert!(
            before.discovery.packages.iter().all(|p| p.id() != "only_here"),
            "项目目录里的包不该再被发现"
        );

        // 放进全局扩展目录之后（旧包迁移/头一次写包都会做这一步），同一个包就看得见。
        write_plugin(&user_dir, "only_here", false);
        let after = load(&conn, Some(&user_dir), &windows, &http).expect("load user");
        assert!(after
            .discovery
            .packages
            .iter()
            .any(|p| p.id() == "only_here"));
    }
}
