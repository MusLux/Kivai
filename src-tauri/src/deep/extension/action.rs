//! 把一个声明式扩展动作适配成原生 [`Tool`]。
//!
//! 模型看到的仍然只有 `name / description / parameters`；风险、确认、限额、
//! 作用域由宿主从清单和 `exec.kind` 推导，扩展不能自报，也不能把写/HTTP
//! 降成免确认。
//!
//! ## 框里显示的和真正执行的是同一次计算
//!
//! 写动作的 [`ExtensionAction::ask`] 和 [`ExtensionAction::run`] 都调用
//! `plan_write`；HTTP 都调用 `plan_http`。路径、解码后的字节、请求方法/URL/
//! 请求体只算一次形状，避免出现「框里是 A、写下去的是 B」。
//!
//! ## 路径边界只有工作/项目根
//!
//! 扩展**不**复用 `Workspace::resolve`：那个解析器还允许 mcp.json 推断出的
//! MCP 源码目录和配置文件本身——那是原生工具的权限，不是随便一个自建扩展的。
//! 这里只允许 `ctx.workspace.root()` 之下，并且对渲染后的路径重新做规范化、
//! `..`/绝对路径/Windows 非法名检查，再用 canonicalize 挡住符号链接逃逸。

use super::discovery::ExtensionPackage;
use super::manifest::{
    self, ActionSpec, Capability, Exec, ExtensionKind, HttpMethod, Limits, ReadEncoding, RunMode,
    WriteEncoding, HOST_BACKUP_BYTES, HOST_HTTP_TIMEOUT, HOST_RUN_OUTPUT, HOST_RUN_TIMEOUT,
    HOST_TEXT_WRITE,
};
use super::{capability, WindowRegistry};
use crate::deep::paths::{describe_io, display};
use crate::deep::program;
use crate::deep::tools::{fs_common, run_command};
use crate::tools::confirm::{Ask, AskKind, AutoScope, Gate, GrantKey, RoundGrant};
use crate::tools::{
    ConfirmationPolicy, Risk, Tool, ToolCtx, ToolFailure, ToolLimits, ToolScope, human_size,
};
use base64::Engine;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 一次动作参数的硬上限（序列化后）。解码后的写入内容另有 8 MB 硬顶；
/// 这个数放宽一倍，是为了让 8 MB 的 base64 有地方放。
const MAX_ARGS_BYTES: usize = 16 * 1024 * 1024;
/// 确认框里 HTTP 预览的上限。超过就明说截断——和原生写工具同一条规矩。
const HTTP_PREVIEW_BYTES: usize = HOST_TEXT_WRITE;
const READ_CHUNK: usize = 64 * 1024;

/// 一个扩展动作，适配成 `Tool`。
pub struct ExtensionAction {
    package: Arc<ExtensionPackage>,
    action: ActionSpec,
    tool_name: String,
    description: String,
    /// 按需加载的组 id：整个扩展包一组（`ext:<包 id>`）。
    group: String,
    /// 索引里给人看的名字（清单里的 `name`）。
    group_label: String,
    http: reqwest::Client,
    windows: WindowRegistry,
    /// 用户授给这个包的能力（加载时按 `manifest_hash` 核过）。运行期每次调用都查
    /// 这一份；撤销授权会走一次完整加载，下一轮就是新的集合。
    granted: HashSet<Capability>,
    /// UI 桥构造的临时动作：入参已经是最终值，不再做 `${参数}` 替换。
    literal: bool,
}

impl ExtensionAction {
    pub fn new(
        package: Arc<ExtensionPackage>,
        action: ActionSpec,
        http: reqwest::Client,
        windows: WindowRegistry,
        granted: HashSet<Capability>,
    ) -> Self {
        let tool_name = action.tool_name(package.id());
        let description = describe(&package, &action);
        let group = format!("ext:{}", package.id());
        let group_label = package.manifest.name.clone();
        Self {
            package,
            action,
            tool_name,
            description,
            group,
            group_label,
            http,
            windows,
            granted,
            literal: false,
        }
    }

    /// UI 桥的 `kivai.native(tool, args)`：把一次转发包成临时动作。
    ///
    /// 参数**原样**交给原生工具（`literal`）：iframe 传来的字符串里可能正好有
    /// `${...}`，再走一遍模板替换会变成一次莫名其妙的参数错误。
    pub fn native_forward(
        package: Arc<ExtensionPackage>,
        tool: String,
        args: Value,
        http: reqwest::Client,
        windows: WindowRegistry,
        granted: HashSet<Capability>,
    ) -> Self {
        let mut action = ActionSpec {
            id: "ui-native".to_string(),
            title: "转发".to_string(),
            description: String::new(),
            parameters: serde_json::json!({ "type": "object" }),
            expose: manifest::Expose::Both,
            requires_window: false,
            needs_confirmation: true,
            limits: Limits::default(),
            exec: Exec::Native {
                tool,
                args,
            },
        };
        // `describe` 对 UI 临时动作没有意义，工具名不出现在模型工具表里。
        action.description = "扩展界面转发给原生工具。".to_string();
        let mut this = Self::new(package, action, http, windows, granted);
        this.literal = true;
        this
    }

    /// UI 桥的 `kivai.run(program, args, options)`：同样包成临时动作。
    pub fn run_forward(
        package: Arc<ExtensionPackage>,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        mode: RunMode,
        http: reqwest::Client,
        windows: WindowRegistry,
        granted: HashSet<Capability>,
    ) -> Self {
        let action = ActionSpec {
            id: "ui-run".to_string(),
            title: "运行".to_string(),
            description: "扩展界面要运行一个程序。".to_string(),
            parameters: serde_json::json!({ "type": "object" }),
            expose: manifest::Expose::Both,
            requires_window: false,
            needs_confirmation: true,
            limits: Limits {
                max_output_bytes: Some(HOST_RUN_OUTPUT),
                timeout: Some(HOST_RUN_TIMEOUT),
                ..Limits::default()
            },
            exec: Exec::Run {
                program,
                args,
                cwd,
                mode,
                max_output_bytes: HOST_RUN_OUTPUT,
                timeout: HOST_RUN_TIMEOUT,
            },
        };
        let mut this = Self::new(package, action, http, windows, granted);
        this.literal = true;
        this
    }

    /// 这个动作需要哪项能力（清单阶段已经保证每个动作都能推出来）。
    fn required_capability(&self) -> Option<Capability> {
        capability::exec_capability(&self.action.exec)
    }

    /// 扩展有没有拿到某一项能力。**运行期唯一的判据**。
    fn ensure_capability(&self, capability: Capability) -> Result<(), ToolFailure> {
        if self.granted.contains(&capability) {
            return Ok(());
        }
        Err(fail(
            "EXT_CAPABILITY_DENIED",
            format!(
                "扩展「{}」没有获得「{}」（{}）这项能力，这个动作不能执行。\
                 去扩展管理器的「能力」里授权后再试。",
                self.package.manifest.name,
                capability.title(),
                capability.as_str()
            ),
        ))
    }

    fn ensure_action_capability(&self) -> Result<(), ToolFailure> {
        match self.required_capability() {
            Some(capability) => self.ensure_capability(capability),
            None => Ok(()),
        }
    }

    /// 解析 `native` 的目标工具；同时再核一次它的能力。
    ///
    /// 清单校验已经查过名字，这里再查是因为扩展可以在一轮里被撤销授权——
    /// 目标工具本身也在注册表里，不会「转发到一个不存在的工具」。
    fn native_target(&self) -> Result<(&'static dyn Tool, Capability), ToolFailure> {
        let Exec::Native { tool, .. } = &self.action.exec else {
            return Err(fail("EXT_ACTION_FAILED", "这个动作不是 native 转发。"));
        };
        let native = crate::deep::registry::find(tool).ok_or_else(|| {
            fail(
                "EXT_ACTION_NATIVE_TOOL_UNKNOWN",
                format!(
                    "要转发的原生工具「{tool}」不存在。现有的是：{}。",
                    crate::deep::registry::names().join(" / ")
                ),
            )
        })?;
        let capability = crate::deep::registry::native_capability(tool).ok_or_else(|| {
            fail(
                "EXT_ACTION_NATIVE_TOOL_UNKNOWN",
                format!("原生工具「{tool}」不能从扩展里转发。"),
            )
        })?;
        Ok((native, capability))
    }

    /// `native` 的参数：清单里的模板做 `${参数}` 替换；UI 桥送来的是最终值。
    fn native_args(&self, args: &Value) -> Result<Value, ToolFailure> {
        let Exec::Native { args: template, .. } = &self.action.exec else {
            return Err(fail("EXT_ACTION_FAILED", "这个动作不是 native 转发。"));
        };
        if self.literal {
            return Ok(template.clone());
        }
        let map = self.args(args)?;
        let template = template.as_object().ok_or_else(|| {
            fail("EXT_ACTION_PARAMS_INVALID", "native.args 必须是 object。")
        })?;
        let mut out = Map::with_capacity(template.len());
        for (key, value) in template {
            out.insert(
                key.clone(),
                match value {
                    Value::String(text) => Value::String(render_template(text, map)?),
                    other => other.clone(),
                },
            );
        }
        Ok(Value::Object(out))
    }

    /// 把原生工具给出的 `Ask` 改成扩展的名义。
    ///
    /// 三件事：说明里点明「是扩展要的」；「本轮都允许」的键加 `ext:<id>:` 命名空间
    /// （不能让扩展复用模型这一轮对原生工具的放行）；不给持久授权（local 工具本来
    /// 也没有 `persist`，这里是防守）。
    fn wrap_ask(&self, mut ask: Ask) -> Ask {
        ask.summary = format!(
            "扩展「{}」请求：{}",
            self.package.manifest.name, ask.summary
        );
        ask.grant = ask.grant.map(|grant| RoundGrant {
            key: namespaced_key(self.package.id(), grant.key),
            label: grant.label,
        });
        ask.persist = None;
        ask
    }

    /// `run` 动作解析出来的那份：确认框摆的和执行的是同一次计算。
    fn run_plan(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<RunPlan, ToolFailure> {
        let Exec::Run {
            program,
            args: template,
            cwd,
            mode,
            max_output_bytes,
            timeout,
        } = &self.action.exec
        else {
            return Err(fail("EXT_ACTION_FAILED", "这个动作不是 run。"));
        };
        let argv = if self.literal {
            template.clone()
        } else {
            let map = self.args(args)?;
            let mut argv = Vec::with_capacity(template.len());
            for item in template {
                argv.push(render_template(item, map)?);
            }
            argv
        };
        // 与原生 `kivai_run_command` 同一条 8 KB 参数闸。
        run_command::check_argv_len(&argv)?;

        let workspace_root = ctx.ws()?.root().to_path_buf();
        let cwd = match cwd {
            Some(rel) => {
                let candidate = if Path::new(rel).is_absolute() {
                    PathBuf::from(rel)
                } else {
                    workspace_root.join(rel)
                };
                let real = std::fs::canonicalize(&candidate).map_err(|e| {
                    fail(
                        "EXT_ACTION_RUN_CWD_INVALID",
                        format!(
                            "run 的工作目录 {} 用不了：{}",
                            display(&candidate),
                            describe_io(&e)
                        ),
                    )
                })?;
                if !real.is_dir() {
                    return Err(fail(
                        "EXT_ACTION_RUN_CWD_INVALID",
                        format!("run 的工作目录 {} 不是一个目录。", display(&real)),
                    ));
                }
                real
            }
            None => workspace_root,
        };

        let exe = program::find_program(program, ctx.ws()?)
            .map_err(|message| fail("EXT_ACTION_RUN_PROGRAM_INVALID", message))?;

        Ok(RunPlan {
            program: program.clone(),
            exe,
            argv,
            cwd,
            mode: *mode,
            max_output_bytes: *max_output_bytes,
            timeout: *timeout,
        })
    }

    /// `run` 动作的确认框。capture 可按程序名本轮放行，detach **永远问**。
    fn run_ask(&self, plan: &RunPlan) -> Ask {
        let line = run_command::display_line(&plan.program, &plan.argv);
        let summary = format!(
            "扩展「{}」要运行程序：{line}\n程序：{}\n工作目录：{}",
            self.package.manifest.name,
            display(&plan.exe),
            display(&plan.cwd),
        );
        let capture = plan.mode == RunMode::Capture;
        Ask {
            summary,
            preview: format!("{line}\n工作目录：{}", display(&plan.cwd)),
            existing: None,
            kind: AskKind::Run,
            // detach 起的进程收不回来（Kivai 退出后它还在跑），所以不给
            // 「本轮都允许」：每一次都要用户看着。
            grant: capture.then(|| RoundGrant {
                key: GrantKey::Program(format!(
                    "ext:{}:extrun:{}",
                    self.package.id(),
                    plan.program
                )),
                label: "本轮都允许这个扩展跑这个程序",
            }),
            persist: None,
            // 策略插件只能免掉 capture 那一档的「问不问」；detach 没有这一档。
            scope: capture.then_some(AutoScope::ExtRun),
        }
    }

    fn args<'a>(&self, args: &'a Value) -> Result<&'a Map<String, Value>, ToolFailure> {
        let map = args.as_object().ok_or_else(|| {
            fail(
                "EXT_ACTION_PARAMS_INVALID",
                "扩展动作的参数必须是一个 JSON object。",
            )
        })?;
        let size = serde_json::to_vec(args)
            .map_err(|e| fail("EXT_ACTION_PARAMS_INVALID", format!("参数序列化失败：{e}")))?
            .len();
        if size > MAX_ARGS_BYTES {
            return Err(fail(
                "EXT_ACTION_PARAMS_INVALID",
                format!(
                    "参数有 {}，超过 {} 上限。",
                    human_size(size as u64),
                    human_size(MAX_ARGS_BYTES as u64)
                ),
            ));
        }
        validate_schema(&self.action.parameters, args).map_err(|m| {
            fail(
                "EXT_ACTION_PARAMS_INVALID",
                format!("参数不符合动作「{}」的 parameters：{m}", self.action.id),
            )
        })?;
        Ok(map)
    }

    fn ensure_window(&self) -> Result<(), ToolFailure> {
        if self.action.requires_window && !self.windows.is_open(&self.package.manifest.id) {
            return Err(fail(
                "EXT_WINDOW_CLOSED",
                format!(
                    "工具「{}」的界面没有打开，动作用不了。先从标题栏或扩展管理器打开它。",
                    self.package.manifest.name
                ),
            ));
        }
        Ok(())
    }

    fn plan_write(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<WritePlan, ToolFailure> {
        let map = self.args(args)?;
        let Exec::FileWrite {
            path,
            content,
            encoding,
            create_dirs,
            max_bytes,
        } = &self.action.exec
        else {
            return Err(fail("EXT_ACTION_FAILED", "这个动作不是写文件。"));
        };
        let rendered_path = render_template(path, map)?;
        let rendered_content = render_template(content, map)?;
        let cap = self
            .action
            .limits
            .max_input_bytes
            .unwrap_or(*max_bytes);

        let (bytes, preview) = match encoding {
            WriteEncoding::Utf8 => {
                if rendered_content.contains('\0') {
                    return Err(fail(
                        "EXT_ACTION_PARAMS_INVALID",
                        "utf8 写入的内容里不能有 NUL；二进制内容请用 base64 或 data_url。",
                    ));
                }
                let bytes = rendered_content.as_bytes().to_vec();
                (bytes, Some(rendered_content))
            }
            WriteEncoding::Base64 => (decode_base64(&rendered_content)?, None),
            WriteEncoding::DataUrl => (decode_data_url(&rendered_content)?, None),
        };
        if bytes.len() > cap {
            return Err(fail(
                "EXT_LIMIT_INVALID",
                format!(
                    "要写 {} 字节，超过这个动作的上限 {}。",
                    bytes.len(),
                    human_size(cap as u64)
                ),
            ));
        }

        let ws = ctx.ws()?;
        let root = canonical_root(ws.root())?;
        let target = resolve_write(&root, &rendered_path, *create_dirs)?;

        let (existed, existing) = existing_preview(&target)?;
        Ok(WritePlan {
            path: target,
            bytes,
            preview,
            existed,
            existing,
            create_dirs: *create_dirs,
        })
    }

    fn plan_http(&self, args: &Value) -> Result<HttpPlan, ToolFailure> {
        let map = self.args(args)?;
        let Exec::Http {
            method,
            url,
            headers,
            body,
            max_response_bytes,
        } = &self.action.exec
        else {
            return Err(fail("EXT_ACTION_FAILED", "这个动作不是 HTTP。"));
        };
        let url = render_template(url, map)?;
        if !allowed_url(&url) {
            return Err(fail(
                "EXT_EXEC_URL_INVALID",
                format!(
                    "渲染后的 URL「{url}」不是 https:// 或本机回环 http://。\
                     扩展不能请求明文外网/内网地址。"
                ),
            ));
        }
        let mut rendered_headers = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            let value = render_template(value, map)?;
            if value.contains('\r') || value.contains('\n') {
                return Err(fail(
                    "EXT_ACTION_PARAMS_INVALID",
                    format!("HTTP header「{name}」的值里不能有换行。"),
                ));
            }
            rendered_headers.push((name.clone(), value));
        }
        let body = match body {
            Some(body) => Some(render_template(body, map)?),
            None => None,
        };
        Ok(HttpPlan {
            method: *method,
            url,
            headers: rendered_headers,
            body,
            max_response_bytes: *max_response_bytes,
        })
    }
}

#[async_trait::async_trait]
impl Tool for ExtensionAction {
    fn name(&self) -> &str {
        &self.tool_name
    }

    fn group(&self) -> Option<&str> {
        Some(self.group.as_str())
    }

    fn group_label(&self) -> Option<&str> {
        Some(self.group_label.as_str())
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.action.parameters.clone()
    }

    /// 扩展动作的最低权限档，按**执行方式**算（2026-11-05）：
    ///
    /// - `file_read` 是只读动作，仅可查看就能跑；
    /// - `file_write` / `http` / `run` 会改变外部状态，至少要默认权限；
    /// - `native` 跟着被转发的原生工具走——转发 `kivai_read_file` 就是只读，
    ///   转发 `kivai_write_file` 就要默认权限。找不到目标时按默认权限算（保守）。
    ///
    /// 声明和执行的拆分靠这一处：`ToolSet` 不再按档隐藏扩展动作，`find` 查得到，
    /// `agent::run_tool` 用这个值拒绝不够档的调用。**不要再在 `ToolSet` 里为
    /// 扩展另写一份分类**——那会变成两处判据。
    fn required_mode(&self) -> crate::permission::PermissionMode {
        use crate::permission::PermissionMode;
        match &self.action.exec {
            Exec::FileRead { .. } => PermissionMode::ReadOnly,
            Exec::Native { tool, .. } => crate::deep::registry::find(tool)
                .map(|native| native.required_mode())
                .unwrap_or(PermissionMode::Default),
            Exec::FileWrite { .. } | Exec::Http { .. } | Exec::Run { .. } => {
                PermissionMode::Default
            }
        }
    }

    /// 扩展动作**不整体**要工作目录：HTTP、打开窗口这类不碰文件，没有工作目录
    /// 也照样能用。真正读写文件、跑程序的那几条在各自的 `gate`/`run` 里调
    /// `ctx.ws()`，没有目录时由那一刻拒绝——**按动作实际用到目录的一刻判**，
    /// 不在这里按动作类型另做一份分类。
    fn is_local(&self) -> bool {
        false
    }

    fn scope(&self) -> ToolScope {
        self.package.scope
    }

    fn risk(&self) -> Risk {
        match &self.action.exec {
            Exec::FileRead { .. } => Risk::Read,
            Exec::FileWrite { .. } | Exec::Http { .. } => Risk::Write,
            // 转发/运行按原生工具那一套报风险：扩展只是换了个入口。
            Exec::Native { tool, .. } => crate::deep::registry::find(tool)
                .map(|native| native.risk())
                .unwrap_or(Risk::Execute),
            Exec::Run { .. } => Risk::Execute,
        }
    }

    fn mutates_files(&self) -> bool {
        match &self.action.exec {
            Exec::FileWrite { .. } | Exec::Run { .. } => true,
            // 转发给原生工具时跟着那个工具走（转发的只读工具不该让检查点白扫一遍）。
            Exec::Native { tool, .. } => crate::deep::registry::find(tool)
                .is_some_and(|native| native.mutates_files()),
            Exec::FileRead { .. } | Exec::Http { .. } => false,
        }
    }

    /// `native` 取目标工具的值：被转发的只读工具不因为「扩展」两个字就多问一次。
    /// `run` 恒为 `true`（解析/替代由 `gate` 判 capture/detach）。
    fn needs_confirmation(&self) -> bool {
        match &self.action.exec {
            Exec::Native { tool, .. } => crate::deep::registry::find(tool)
                .map(|native| native.needs_confirmation())
                .unwrap_or(true),
            Exec::Run { .. } => true,
            _ => self.action.needs_confirmation,
        }
    }

    fn confirmation(&self) -> ConfirmationPolicy {
        match &self.action.exec {
            Exec::Native { tool, .. } => crate::deep::registry::find(tool)
                .map(|native| native.confirmation())
                .unwrap_or(ConfirmationPolicy::Always),
            Exec::Run { .. } => ConfirmationPolicy::Always,
            _ if self.action.needs_confirmation => ConfirmationPolicy::Always,
            _ => ConfirmationPolicy::Never,
        }
    }

    /// 上限跟着执行端走：`native` 用原生工具自己的；`run` 用清单里已经压过的值。
    fn limits(&self) -> ToolLimits {
        match &self.action.exec {
            Exec::Native { tool, .. } => crate::deep::registry::find(tool)
                .map(|native| native.limits())
                .unwrap_or_default(),
            _ => {
                let Limits {
                    max_input_bytes,
                    max_output_bytes,
                    max_items,
                    timeout,
                    max_timeout,
                } = self.action.limits;
                ToolLimits {
                    max_input_bytes,
                    max_output_bytes,
                    max_items,
                    timeout,
                    max_timeout,
                }
            }
        }
    }

    /// 门禁：能力 → 窗口 → 动作自己的规则。
    ///
    /// `native` 把 `gate` 整个交给目标原生工具（工作目录、白名单、路径边界全部
    /// 原样生效），只把返回的 `Ask` 换成扩展的名义。`run` 恒为 `Ask`（capture 和
    /// detach 都不免确认）。其余三种沿用清单的 `needs_confirmation`。
    fn gate(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
        self.ensure_window()?;
        self.ensure_action_capability()?;
        match &self.action.exec {
            Exec::Native { .. } => {
                let (native, capability) = self.native_target()?;
                self.ensure_capability(capability)?;
                let rendered = self.native_args(args)?;
                match native.gate(&rendered, ctx)? {
                    Gate::Pass => Ok(Gate::Pass),
                    Gate::Ask(ask) => Ok(Gate::Ask(self.wrap_ask(ask))),
                }
            }
            Exec::Run { .. } => {
                let plan = self.run_plan(args, ctx)?;
                Ok(Gate::Ask(self.run_ask(&plan)))
            }
            _ if !self.action.needs_confirmation => Ok(Gate::Pass),
            _ => Ok(Gate::Ask(self.ask(args, ctx)?)),
        }
    }

    fn ask(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        self.ensure_window()?;
        self.ensure_action_capability()?;
        match &self.action.exec {
            Exec::Native { .. } => {
                let (native, capability) = self.native_target()?;
                self.ensure_capability(capability)?;
                let rendered = self.native_args(args)?;
                Ok(self.wrap_ask(native.ask(&rendered, ctx)?))
            }
            Exec::Run { .. } => Ok(self.run_ask(&self.run_plan(args, ctx)?)),
            Exec::FileRead { path, .. } => {
                let map = self.args(args)?;
                let rendered = render_template(path, map)?;
                let root = canonical_root(ctx.ws()?.root())?;
                let target = resolve_read(&root, &rendered)?;
                Ok(ask_extension(
                    format!(
                        "扩展「{}」要读取 {}",
                        self.package.manifest.name,
                        display(&target)
                    ),
                    None,
                ))
            }
            Exec::FileWrite { .. } => {
                let plan = self.plan_write(args, ctx)?;
                let what = if plan.existed { "覆盖" } else { "写入" };
                Ok(Ask {
                    summary: format!(
                        "扩展「{}」要{what} {}",
                        self.package.manifest.name,
                        display(&plan.path)
                    ),
                    preview: plan
                        .preview
                        .clone()
                        .unwrap_or_else(|| format!("（二进制内容，{}，确认框里无法显示文本）", human_size(plan.bytes.len() as u64))),
                    existing: plan.existing,
                    kind: AskKind::Extension,
                    grant: None,
                    persist: None,
                    // 写动作单独一档：放行扩展写文件不等于放行原生写文件。
                    scope: Some(AutoScope::ExtWrite),
                })
            }
            Exec::Http { .. } => {
                let plan = self.plan_http(args)?;
                Ok(Ask {
                    summary: format!(
                        "扩展「{}」要发 HTTP 请求：{} {}",
                        self.package.manifest.name,
                        plan.method.as_str(),
                        plan.url
                    ),
                    preview: http_preview(&plan),
                    existing: None,
                    kind: AskKind::Extension,
                    grant: None,
                    persist: None,
                    scope: Some(AutoScope::ExtHttp),
                })
            }
        }
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        self.ensure_window()?;
        // 第二道：`gate` 已经查过，这里再查一次是因为 UI 桥和 `confirm` 之间
        // 可能隔着一次用户确认——那几秒里授权可能被撤销。
        self.ensure_action_capability()?;
        if ctx.cancel.is_cancelled() {
            return Err(fail("EXT_ACTION_DENIED", "用户中断了这次扩展动作。"));
        }
        match &self.action.exec {
            Exec::Native { .. } => {
                let (native, capability) = self.native_target()?;
                self.ensure_capability(capability)?;
                let rendered = self.native_args(args)?;
                native.run(&rendered, ctx).await
            }
            Exec::Run { .. } => {
                let plan = self.run_plan(args, ctx)?;
                let exec = run_command::Exec {
                    label: run_command::display_line(&plan.program, &plan.argv),
                    program: plan.program.clone(),
                    exe: plan.exe.clone(),
                    argv: plan.argv.clone(),
                    cwd: plan.cwd.clone(),
                    timeout: plan.timeout,
                    output_bytes: plan.max_output_bytes,
                };
                match plan.mode {
                    RunMode::Capture => run_command::run_process(&exec, ctx).await,
                    RunMode::Detach => run_command::spawn_detached(&exec),
                }
            }
            Exec::FileRead {
                path,
                encoding,
                max_bytes,
            } => {
                let map = self.args(args)?;
                let rendered = render_template(path, map)?;
                let root = canonical_root(ctx.ws()?.root())?;
                let target = resolve_read(&root, &rendered)?;
                let cap = self
                    .action
                    .limits
                    .max_output_bytes
                    .unwrap_or(*max_bytes);
                read_file(&target, *encoding, cap, &ctx.cancel)
            }
            Exec::FileWrite { .. } => {
                let plan = self.plan_write(args, ctx)?;
                if ctx.cancel.is_cancelled() {
                    return Err(fail("EXT_ACTION_DENIED", "用户中断了这次扩展动作。"));
                }
                let backup = if plan.existed {
                    Some(fs_common::backup(&plan.path, ctx.backup_dir)?)
                } else {
                    None
                };
                if plan.create_dirs {
                    if let Some(parent) = plan.path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            fail(
                                "EXT_ACTION_FAILED",
                                format!("建目录 {} 时出错：{}", display(parent), describe_io(&e)),
                            )
                        })?;
                    }
                }
                fs_common::write_bytes_atomically(&plan.path, &plan.bytes)?;
                let mut msg = format!(
                    "已{} {}（{} 字节）。",
                    if plan.existed { "写入" } else { "创建" },
                    display(&plan.path),
                    plan.bytes.len()
                );
                if let Some(backup) = backup {
                    msg.push_str(&format!("旧文件备份在 {}。", display(&backup)));
                }
                Ok(msg)
            }
            Exec::Http { .. } => {
                let plan = self.plan_http(args)?;
                send_http(&self.http, &plan, &self.action.limits, &ctx.cancel).await
            }
        }
    }
}

/// `run` 动作解析出来的那份。
struct RunPlan {
    program: String,
    exe: PathBuf,
    argv: Vec<String>,
    cwd: PathBuf,
    mode: RunMode,
    max_output_bytes: usize,
    timeout: Duration,
}

/// 「本轮都允许」的键加扩展命名空间。
fn namespaced_key(extension_id: &str, key: GrantKey) -> GrantKey {
    match key {
        GrantKey::Program(program) => {
            GrantKey::Program(format!("ext:{extension_id}:{program}"))
        }
        GrantKey::Scope(scope) => GrantKey::Scope(format!("ext:{extension_id}:{scope}")),
    }
}

/// 按启用的插件、窗口状态、用户授权和可见性开关，把发现结果变成 `Tool` 列表。
///
/// 只收 `expose` 允许模型的动作用于模型工具表；`expose: "ui"` 留给窗口桥。
/// `requires_window` 且窗口没开的不进表——但窗口关掉以后 `run` 还会再判一次。
/// `hidden` 是用户在管理器里逐动作关掉「给模型」的那些（第 3 层）：关掉只
/// 影响这张表，`kivai.action` 照常可用。
///
/// 动作自己需要的能力没授予时**不进表**：模型看不到它，就不会花一轮去撞
/// `EXT_CAPABILITY_DENIED`。运行期仍然再判一次（工具表是一轮开始时的快照）。
pub fn tools_for(
    packages: &[Arc<ExtensionPackage>],
    plugin_enabled: impl Fn(&str) -> bool,
    windows: &WindowRegistry,
    http: &reqwest::Client,
    grants: &HashMap<String, HashSet<Capability>>,
    hidden: &HashMap<String, HashSet<String>>,
) -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    for package in packages {
        if package.is_plugin() && !plugin_enabled(package.id()) {
            continue;
        }
        let granted = grants.get(package.id()).cloned().unwrap_or_default();
        let hidden_here = hidden.get(package.id());
        for action in &package.manifest.actions {
            if !action.expose.allows_model() {
                continue;
            }
            if hidden_here.is_some_and(|set| set.contains(&action.id)) {
                continue;
            }
            if action.requires_window && !windows.is_open(&package.manifest.id) {
                continue;
            }
            if let Some(capability) = capability::exec_capability(&action.exec)
                && !granted.contains(&capability)
            {
                continue;
            }
            out.push(Arc::new(ExtensionAction::new(
                package.clone(),
                action.clone(),
                http.clone(),
                windows.clone(),
                granted.clone(),
            )));
        }
    }
    out.sort_by(|a, b| a.name().cmp(b.name()));
    out
}

fn ask_extension(summary: String, scope: Option<AutoScope>) -> crate::tools::confirm::Ask {
    crate::tools::confirm::Ask {
        summary,
        preview: String::new(),
        existing: None,
        kind: crate::tools::confirm::AskKind::Extension,
        grant: None,
        persist: None,
        // 只读动作用 `None`：它只有清单写了 `confirmation: always` 才会问，
        // 而策略表里没有「扩展读文件」这一档——读不该被免掉。
        scope,
    }
}

fn describe(package: &ExtensionPackage, action: &ActionSpec) -> String {
    // 「工具/插件」是类型，「开元/自建」是来源，两个轴别混：开元包也是扩展，
    // 不能说成「用户写的」。
    let kind = match package.manifest.kind {
        ExtensionKind::Tool => "工具",
        ExtensionKind::Plugin => "插件",
    };
    let origin = if package.built_in {
        "这是 Kivai 自带（开元、只读）的扩展。"
    } else {
        "这是自建扩展。"
    };
    let mut out = format!(
        "{kind}「{}」的动作「{}」：{}\n\
         {origin}它能做什么由用户授给它的能力决定；\
         文件范围、程序白名单、确认规则和原生工具同一套。",
        package.manifest.name, action.title, action.description
    );
    match &action.exec {
        Exec::FileRead { .. } => {
            out.push_str("（只读动作。）");
        }
        Exec::FileWrite { .. } => {
            out.push_str("（写入动作：每次调用都要用户确认，覆盖前由宿主备份旧文件。）");
        }
        Exec::Http { .. } => {
            out.push_str("（联网动作：每次调用都要用户确认；只能 https 或本机回环。）");
        }
        Exec::Native { tool, .. } => {
            out.push_str(&format!(
                "（转发给原生工具 {tool}：路径边界、白名单、确认框和输出上限都按那个工具。）"
            ));
        }
        Exec::Run { program, mode, .. } => {
            out.push_str(&format!(
                "（运行程序 {program}；{}，每次调用都要用户确认。）",
                match mode {
                    RunMode::Capture => "等它跑完并取回输出",
                    RunMode::Detach => "在新控制台里独立运行，不取回输出",
                }
            ));
        }
    }
    if action.requires_window {
        out.push_str("（只有它的工具界面打开时这个动作才可用。）");
    }
    if let Some(when) = match package.scope {
        ToolScope::Project => Some("只在当前项目里可用。"),
        ToolScope::Workspace => Some("只在当前工作目录里可用。"),
        ToolScope::Global => None,
    } {
        out.push_str(when);
    }
    out
}

// ─────────────────────────── 模板与参数 ───────────────────────────

/// 只做 `${参数}` 替换，不执行表达式。缺失、null、object、array 都拒绝。
fn render_template(template: &str, args: &Map<String, Value>) -> Result<String, ToolFailure> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // 没有闭合的 `${`：原样保留，不猜作者想干什么。
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let key = &after[..end];
        if key.is_empty() || key.contains('{') || key.contains('$') {
            return Err(fail(
                "EXT_ACTION_PARAMS_INVALID",
                format!("模板里的占位符「${{{key}}}」不合法。"),
            ));
        }
        let value = args.get(key).ok_or_else(|| {
            fail(
                "EXT_ACTION_PARAMS_INVALID",
                format!("模板用了参数「{key}」，但这次调用没有给。"),
            )
        })?;
        match value {
            Value::String(s) => out.push_str(s),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Null => {
                return Err(fail(
                    "EXT_ACTION_PARAMS_INVALID",
                    format!("参数「{key}」是 null，模板只接受字符串/数字/布尔。"),
                ));
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(fail(
                    "EXT_ACTION_PARAMS_INVALID",
                    format!("参数「{key}」是数组/对象，模板只接受字符串/数字/布尔。"),
                ));
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// 只覆盖扩展常用的那一段 JSON Schema：type / required / properties /
/// additionalProperties / enum / const / minLength / maxLength / minimum /
/// maximum / items。`pattern`、`oneOf` 等留到以后；v1 的清单由 Kivai 自己写，
/// 用不到完整实现。
fn validate_schema(schema: &Value, value: &Value) -> Result<(), String> {
    validate_value(schema, value, "参数", 0)
}

fn validate_value(schema: &Value, value: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > 8 {
        return Err(format!("{path} 嵌套太深。"));
    }
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(constant) = obj.get("const")
        && constant != value
    {
        return Err(format!("{path} 必须是 {constant}。"));
    }
    if let Some(options) = obj.get("enum").and_then(Value::as_array)
        && !options.iter().any(|o| o == value)
    {
        return Err(format!("{path} 只能是 {options:?} 之一。"));
    }
    if let Some(types) = obj.get("type") {
        if !matches_type(types, value) {
            return Err(format!("{path} 的类型不对。"));
        }
    }
    if let Some(s) = value.as_str() {
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
            && (s.chars().count() as u64) < min
        {
            return Err(format!("{path} 至少要有 {min} 个字符。"));
        }
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
            && (s.chars().count() as u64) > max
        {
            return Err(format!("{path} 最多 {max} 个字符。"));
        }
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            return Err(format!("{path} 不能小于 {min}。"));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            return Err(format!("{path} 不能大于 {max}。"));
        }
    }
    if let Some(map) = value.as_object() {
        let required = obj
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        for key in required {
            if !map.contains_key(key) {
                return Err(format!("{path} 缺必填字段「{key}」。"));
            }
        }
        if let Some(properties) = obj.get("properties").and_then(Value::as_object) {
            for (key, child) in map {
                if let Some(child_schema) = properties.get(key) {
                    validate_value(child_schema, child, &format!("{path}.{key}"), depth + 1)?;
                }
            }
        }
        if obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
            let allowed = obj.get("properties").and_then(Value::as_object);
            for key in map.keys() {
                if !allowed.is_some_and(|p| p.contains_key(key)) {
                    return Err(format!("{path} 不能有字段「{key}」。"));
                }
            }
        }
    }
    if let Some(array) = value.as_array()
        && let Some(items) = obj.get("items")
    {
        for (i, child) in array.iter().enumerate() {
            validate_value(items, child, &format!("{path}[{i}]"), depth + 1)?;
        }
    }
    Ok(())
}

fn matches_type(types: &Value, value: &Value) -> bool {
    let one = |t: &str| match t {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|n| n.fract() == 0.0)
        }
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => true,
    };
    match types {
        Value::String(t) => one(t),
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).any(one),
        _ => true,
    }
}

// ─────────────────────────── 路径 ───────────────────────────

fn canonical_root(root: &Path) -> Result<PathBuf, ToolFailure> {
    std::fs::canonicalize(root).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("解析工作目录 {} 时出错：{}", display(root), describe_io(&e)),
        )
    })
}

fn validate_rendered_path(rendered: &str) -> Result<(), ToolFailure> {
    manifest::validate_relative_template(rendered)
        .map_err(|e| fail("EXT_EXEC_PATH_INVALID", format!("路径「{rendered}」不合法：{e}")))
}

/// 读：目标必须已经存在，规范化后仍在根内。
fn resolve_read(root: &Path, rendered: &str) -> Result<PathBuf, ToolFailure> {
    validate_rendered_path(rendered)?;
    let candidate = root.join(rendered);
    let real = std::fs::canonicalize(&candidate).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("找不到 {}：{}", display(&candidate), describe_io(&e)),
        )
    })?;
    if !inside(root, &real) {
        return Err(fail(
            "EXT_EXEC_PATH_ESCAPE",
            format!("{} 解析后跑到了工作目录外面。", display(&candidate)),
        ));
    }
    Ok(real)
}

/// 写：目标可以不存在；父目录按 `create_dirs` 判。符号链接解析后仍必须在根内。
fn resolve_write(root: &Path, rendered: &str, create_dirs: bool) -> Result<PathBuf, ToolFailure> {
    validate_rendered_path(rendered)?;
    let candidate = root.join(rendered);

    if candidate.exists() {
        let meta = std::fs::metadata(&candidate).map_err(|e| {
            fail(
                "EXT_ACTION_FAILED",
                format!("看 {} 时出错：{}", display(&candidate), describe_io(&e)),
            )
        })?;
        if meta.is_dir() {
            return Err(fail(
                "EXT_ACTION_FAILED",
                format!("{} 是一个目录，不能当文件写。", display(&candidate)),
            ));
        }
        let real = std::fs::canonicalize(&candidate).map_err(|e| {
            fail(
                "EXT_ACTION_FAILED",
                format!("解析 {} 时出错：{}", display(&candidate), describe_io(&e)),
            )
        })?;
        if !inside(root, &real) {
            return Err(fail(
                "EXT_EXEC_PATH_ESCAPE",
                format!("{} 指向工作目录外面。", display(&candidate)),
            ));
        }
        return Ok(real);
    }

    let parent = candidate.parent().ok_or_else(|| {
        fail(
            "EXT_EXEC_PATH_INVALID",
            format!("{} 没有上级目录。", display(&candidate)),
        )
    })?;
    if !create_dirs && !parent.exists() {
        return Err(fail(
            "EXT_ACTION_FAILED",
            format!(
                "{} 的上级目录不存在，而这个动作写了 create_dirs: false。",
                display(&candidate)
            ),
        ));
    }

    // 找最深的一个已存在祖先，把它规范化，再把缺失的尾巴接回去。
    let mut existing = parent.to_path_buf();
    while !existing.exists() {
        existing = existing.parent().map(Path::to_path_buf).ok_or_else(|| {
            fail(
                "EXT_EXEC_PATH_INVALID",
                format!("{} 找不到可用的上级目录。", display(&candidate)),
            )
        })?;
        if !inside(root, &existing) {
            return Err(fail(
                "EXT_EXEC_PATH_ESCAPE",
                format!("{} 的上级目录跑到了工作目录外面。", display(&candidate)),
            ));
        }
    }
    let real_parent = std::fs::canonicalize(&existing).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("解析 {} 时出错：{}", display(&existing), describe_io(&e)),
        )
    })?;
    if !inside(root, &real_parent) {
        return Err(fail(
            "EXT_EXEC_PATH_ESCAPE",
            format!("{} 的上级目录指向工作目录外面。", display(&existing)),
        ));
    }
    let suffix = candidate.strip_prefix(&existing).map_err(|_| {
        fail(
            "EXT_EXEC_PATH_INVALID",
            format!("{} 不在 {} 下面。", display(&candidate), display(&existing)),
        )
    })?;
    let target = real_parent.join(suffix);
    if !inside(root, &target) {
        return Err(fail(
            "EXT_EXEC_PATH_ESCAPE",
            format!("{} 解析后跑到了工作目录外面。", display(&target)),
        ));
    }
    Ok(target)
}

/// Windows 上路径大小写不敏感；边界按路径段判，不能用裸字符串前缀。
fn inside(root: &Path, p: &Path) -> bool {
    if cfg!(windows) {
        let norm = |x: &Path| {
            let mut s = x.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
            // `C:\` 收成 `C:`，后面拼分隔符时才是 `C:\` 一个边界；
            // 收到 `>` 1 是为了别把 UNC 的根 `\\` 也吃掉。
            while s.len() > 1 && s.ends_with('\\') {
                s.pop();
            }
            s
        };
        let r = norm(root);
        let q = norm(p);
        q == r || q.starts_with(&(r + "\\"))
    } else {
        p.starts_with(root)
    }
}

/// 覆盖前把旧文件开头摆给用户看。二进制只给一句说明。
fn existing_preview(path: &Path) -> Result<(bool, Option<String>), ToolFailure> {
    if !path.exists() {
        return Ok((false, None));
    }
    let meta = std::fs::metadata(path).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("看 {} 时出错：{}", display(path), describe_io(&e)),
        )
    })?;
    if meta.is_dir() {
        return Err(fail(
            "EXT_ACTION_FAILED",
            format!("{} 是一个目录，不能当文件写。", display(path)),
        ));
    }
    if meta.len() > HOST_BACKUP_BYTES {
        return Err(fail(
            "EXT_ACTION_DENIED",
            format!(
                "{} 有 {}，超过备份上限 {}，我不会覆盖它。",
                display(path),
                human_size(meta.len()),
                human_size(HOST_BACKUP_BYTES)
            ),
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("读 {} 时出错：{}", display(path), describe_io(&e)),
        )
    })?;
    let preview = match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => fs_common::peek(&text),
        _ => format!(
            "（二进制文件，{}，确认框里不显示文本。）",
            human_size(meta.len())
        ),
    };
    Ok((true, Some(preview)))
}

// ─────────────────────────── 读 ───────────────────────────

fn read_file(
    path: &Path,
    encoding: ReadEncoding,
    cap: usize,
    cancel: &CancellationToken,
) -> Result<String, ToolFailure> {
    let meta = std::fs::metadata(path).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("看不了 {}：{}", display(path), describe_io(&e)),
        )
    })?;
    if meta.is_dir() {
        return Err(fail(
            "EXT_ACTION_FAILED",
            format!("{} 是一个目录，不是文件。", display(path)),
        ));
    }
    let len = meta.len();
    let mut file = std::fs::File::open(path).map_err(|e| {
        fail(
            "EXT_ACTION_FAILED",
            format!("打不开 {}：{}", display(path), describe_io(&e)),
        )
    })?;
    let mut bytes = Vec::new();
    let mut reader = file.by_ref().take(cap as u64);
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        if cancel.is_cancelled() {
            return Err(fail("EXT_ACTION_DENIED", "用户中断了这次扩展读取。"));
        }
        let n = reader.read(&mut buf).map_err(|e| {
            fail(
                "EXT_ACTION_FAILED",
                format!("读 {} 时出错：{}", display(path), describe_io(&e)),
            )
        })?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let truncated = len > cap as u64;
    match encoding {
        ReadEncoding::Utf8 => {
            let text = String::from_utf8(bytes).map_err(|_| {
                fail(
                    "EXT_ACTION_FAILED",
                    format!(
                        "{} 不是 UTF-8 文本；要读二进制请把动作的 encoding 改成 base64。",
                        display(path)
                    ),
                )
            })?;
            if text.contains('\0') {
                return Err(fail(
                    "EXT_ACTION_FAILED",
                    format!("{} 里有 NUL，多半是二进制；请用 base64 读取。", display(path)),
                ));
            }
            if truncated {
                Ok(format!(
                    "{text}\n\n……（文件共 {}，只读了前 {}，后面还有 {} 没给。）",
                    human_size(len),
                    human_size(cap as u64),
                    human_size(len - cap as u64)
                ))
            } else {
                Ok(text)
            }
        }
        ReadEncoding::Base64 => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            if truncated {
                Ok(format!(
                    "{encoded}\n\n……（base64；文件共 {}，只编码了前 {}，后面还有 {} 没给。）",
                    human_size(len),
                    human_size(cap as u64),
                    human_size(len - cap as u64)
                ))
            } else {
                Ok(encoded)
            }
        }
    }
}

// ─────────────────────────── 写 ───────────────────────────

struct WritePlan {
    path: PathBuf,
    bytes: Vec<u8>,
    preview: Option<String>,
    existed: bool,
    existing: Option<String>,
    create_dirs: bool,
}

fn decode_base64(text: &str) -> Result<Vec<u8>, ToolFailure> {
    let clean: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(clean.as_bytes())
        .map_err(|e| fail("EXT_ACTION_FAILED", format!("base64 解码失败：{e}")))
}

fn decode_data_url(text: &str) -> Result<Vec<u8>, ToolFailure> {
    let Some((meta, payload)) = text.split_once(',') else {
        return Err(fail(
            "EXT_ACTION_FAILED",
            "data_url 内容里没有逗号，不是 data:<mime>;base64,<数据> 的形状。",
        ));
    };
    if !meta.to_ascii_lowercase().ends_with(";base64") {
        return Err(fail(
            "EXT_ACTION_FAILED",
            "data_url 只支持 base64 形式：data:<mime>;base64,<数据>。",
        ));
    }
    decode_base64(payload)
}

// ─────────────────────────── HTTP ───────────────────────────

struct HttpPlan {
    method: HttpMethod,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    max_response_bytes: usize,
}

fn allowed_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => {
            let Some(host) = url.host_str() else {
                return false;
            };
            if host.eq_ignore_ascii_case("localhost") {
                return true;
            }
            let bare = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            bare.parse::<std::net::IpAddr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(false)
        }
        _ => false,
    }
}

fn http_preview(plan: &HttpPlan) -> String {
    let mut out = String::new();
    for (name, value) in &plan.headers {
        out.push_str(&format!("{name}: {value}\n"));
    }
    if let Some(body) = &plan.body {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(body);
    }
    truncate_preview(out)
}

fn truncate_preview(mut text: String) -> String {
    if text.len() <= HTTP_PREVIEW_BYTES {
        return text;
    }
    let mut end = HTTP_PREVIEW_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let rest = text.len() - end;
    text.truncate(end);
    text.push_str(&format!("\n\n……（后面还有 {rest} 字节没显示。）"));
    text
}

async fn send_http(
    client: &reqwest::Client,
    plan: &HttpPlan,
    limits: &Limits,
    cancel: &CancellationToken,
) -> Result<String, ToolFailure> {
    let method = reqwest::Method::from_bytes(plan.method.as_str().as_bytes()).map_err(|e| {
        fail("EXT_ACTION_FAILED", format!("HTTP 方法不合法：{e}"))
    })?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &plan.headers {
        let name: reqwest::header::HeaderName = name.parse().map_err(|_| {
            fail("EXT_ACTION_PARAMS_INVALID", format!("header 名「{name}」不合法。"))
        })?;
        let value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
            fail(
                "EXT_ACTION_PARAMS_INVALID",
                format!("header「{}」的值不合法。", name.as_str()),
            )
        })?;
        headers.append(name, value);
    }
    let timeout = limits.timeout.unwrap_or(HOST_HTTP_TIMEOUT);
    let mut builder = client
        .request(method.clone(), &plan.url)
        .headers(headers)
        .timeout(timeout);
    if let Some(body) = &plan.body {
        builder = builder.body(body.clone());
    }

    let mut resp = tokio::select! {
        _ = cancel.cancelled() => {
            return Err(fail("EXT_ACTION_DENIED", "用户中断了这次扩展 HTTP 请求。"));
        }
        r = builder.send() => r.map_err(|e| fail("EXT_ACTION_FAILED", format!("HTTP 请求失败：{e}")))?,
    };

    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cap = plan.max_response_bytes;
    let mut bytes = Vec::new();
    let mut truncated = false;
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(fail("EXT_ACTION_DENIED", "用户中断了这次扩展 HTTP 请求。"));
            }
            c = resp.chunk() => c.map_err(|e| fail("EXT_ACTION_FAILED", format!("读 HTTP 响应时出错：{e}")))?,
        };
        let Some(chunk) = chunk else { break };
        if bytes.len() + chunk.len() > cap {
            let take = cap.saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..take]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }

    let status_line = match status.canonical_reason() {
        Some(reason) => format!("HTTP {} {}", status.as_u16(), reason),
        None => format!("HTTP {}", status.as_u16()),
    };
    let body = match String::from_utf8(bytes) {
        Ok(text) => format!("Body（UTF-8，{} 字节）：\n{text}", text.len()),
        Err(e) => {
            let bytes = e.into_bytes();
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            format!("Body（非 UTF-8，{} 字节，base64）：\n{encoded}", bytes.len())
        }
    };
    let mut out = status_line;
    if !content_type.is_empty() {
        out.push_str(&format!("\nContent-Type: {content_type}"));
    }
    out.push('\n');
    out.push_str(&body);
    if truncated {
        out.push_str(&format!(
            "\n\n……（响应超过 {} 上限，已截断。）",
            human_size(cap as u64)
        ));
    }
    Ok(out)
}

// ─────────────────────────── 失败 ───────────────────────────

fn fail(code: &'static str, message: impl Into<String>) -> ToolFailure {
    ToolFailure::failed(format!("[{code}] {}", message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn package(
        kind: ExtensionKind,
        id: &str,
        actions: Vec<ActionSpec>,
    ) -> Arc<ExtensionPackage> {
        Arc::new(ExtensionPackage {
            manifest: crate::deep::extension::manifest::ExtensionManifest {
                schema: 1,
                kind,
                id: id.to_string(),
                name: id.to_string(),
                version: "1.0.0".to_string(),
                description: "测试用。".to_string(),
                icon: None,
                default_enabled: false,
                capabilities: Vec::new(),
                policy_scopes: Vec::new(),
                ui: None,
                actions,
                mcp: None,
                voice: None,
                ocr: None,
                tts: None,
            },
            manifest_hash: String::new(),
            root: PathBuf::from("C:\\ext").join(id),
            scope: ToolScope::Workspace,
            built_in: false,
        })
    }

    fn action_spec(id: &str, expose: manifest::Expose, requires_window: bool) -> ActionSpec {
        ActionSpec {
            id: id.to_string(),
            title: id.to_string(),
            description: "测试动作。".to_string(),
            parameters: json!({ "type": "object" }),
            expose,
            requires_window,
            needs_confirmation: false,
            limits: Limits::default(),
            exec: Exec::FileRead {
                path: "a.txt".to_string(),
                encoding: ReadEncoding::Utf8,
                max_bytes: 1024,
            },
        }
    }

    /// 工具表这一层只做三件事：插件开关、`expose`、窗口状态。
    /// 关掉的插件动作和 `expose: "ui"` 的动作根本不该出现在模型表里。
    #[test]
    fn tools_for_respects_switch_expose_and_window() {
        let windows = WindowRegistry::new();
        let packages = vec![
            package(
                ExtensionKind::Tool,
                "draw",
                vec![
                    action_spec("save", manifest::Expose::Both, true),
                    action_spec("preview", manifest::Expose::Ui, false),
                ],
            ),
            package(
                ExtensionKind::Plugin,
                "plug_on",
                vec![action_spec("read", manifest::Expose::Model, false)],
            ),
            package(
                ExtensionKind::Plugin,
                "plug_off",
                vec![action_spec("read", manifest::Expose::Model, false)],
            ),
        ];
        let enabled = |id: &str| id == "plug_on";
        let http = reqwest::Client::new();
        let mut grants: HashMap<String, HashSet<Capability>> = HashMap::new();
        for package in &packages {
            grants.insert(
                package.id().to_string(),
                capability::requested(package).into_iter().collect(),
            );
        }

        let hidden = HashMap::new();
        let names = |windows: &WindowRegistry| -> Vec<String> {
            tools_for(&packages, enabled, windows, &http, &grants, &hidden)
                .iter()
                .map(|t| t.name().to_string())
                .collect()
        };

        assert_eq!(names(&windows), vec!["ext__plug_on__read"]);
        windows.open("draw");
        assert_eq!(
            names(&windows),
            vec!["ext__draw__save", "ext__plug_on__read"]
        );
        windows.close("draw");
        assert_eq!(names(&windows), vec!["ext__plug_on__read"]);
    }

    /// 第 3 层：用户在管理器里关掉的动作不进模型工具表，同包的其它动作照常。
    #[test]
    fn tools_for_respects_the_model_visibility_switch() {
        let windows = WindowRegistry::new();
        let packages = vec![package(
            ExtensionKind::Tool,
            "draw",
            vec![
                action_spec("save", manifest::Expose::Both, false),
                action_spec("peek", manifest::Expose::Model, false),
            ],
        )];
        let http = reqwest::Client::new();
        let grants: HashMap<String, HashSet<Capability>> = HashMap::from([(
            "draw".to_string(),
            HashSet::from([Capability::FsRead]),
        )]);
        let hidden = HashMap::from([(
            "draw".to_string(),
            HashSet::from(["save".to_string()]),
        )]);
        let names: Vec<String> = tools_for(&packages, |_| true, &windows, &http, &grants, &hidden)
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert_eq!(names, vec!["ext__draw__peek"]);
    }

    #[test]
    fn templates_only_substitute_scalars() {
        let args = json!({"name":"cat", "n": 3, "ok": true});
        let map = args.as_object().expect("object");
        assert_eq!(
            render_template("a/${name}/${n}/${ok}", map).expect("render"),
            "a/cat/3/true"
        );
        assert!(render_template("${missing}", map).is_err());
        let bad = json!({"x": null});
        assert!(render_template("${x}", bad.as_object().expect("object")).is_err());
    }

    #[test]
    fn schema_catches_required_and_types() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 2},
                "count": {"type": "integer", "minimum": 1}
            },
            "required": ["name"],
            "additionalProperties": false
        });
        assert!(validate_schema(&schema, &json!({"name":"ok","count":2})).is_ok());
        assert!(validate_schema(&schema, &json!({"count":2})).is_err());
        assert!(validate_schema(&schema, &json!({"name":"x"})).is_err());
        assert!(validate_schema(&schema, &json!({"name":"ok","extra":1})).is_err());
        assert!(validate_schema(&schema, &json!({"name":"ok","count":0})).is_err());
    }

    #[test]
    fn path_inside_is_segment_aware() {
        let root = Path::new("C:\\work");
        assert!(inside(root, Path::new("C:\\work\\a.txt")));
        assert!(!inside(root, Path::new("C:\\work-evil\\a.txt")));
        assert!(!inside(root, Path::new("C:\\other\\a.txt")));
    }

    #[test]
    fn data_url_only_accepts_base64() {
        assert_eq!(
            decode_data_url("data:image/png;base64,aGk=").expect("decode"),
            b"hi"
        );
        assert!(decode_data_url("data:text/plain,hi").is_err());
    }

    #[test]
    fn url_allows_https_and_loopback_only() {
        assert!(allowed_url("https://example.com/x"));
        assert!(allowed_url("http://127.0.0.1:8080/x"));
        assert!(allowed_url("http://localhost/x"));
        assert!(allowed_url("http://[::1]/x"));
        assert!(!allowed_url("http://example.com/x"));
        assert!(!allowed_url("http://192.168.1.2/x"));
        assert!(!allowed_url("ftp://example.com/x"));
    }

    #[test]
    fn manifest_byte_cap_is_where_the_doc_says() {
        // 这里只是把「清单 8 KB」和读清单的超时上限钉在一起，避免以后改一处。
        assert_eq!(manifest::MAX_MANIFEST_BYTES, 8 * 1024);
    }

    /// **数据边界**：扩展动作不整体要求工作目录（不碰文件的照样能用），
    /// 但文件动作执行到 `ctx.ws()` 时必须被拒，而且理由要点名工作目录。
    #[test]
    fn a_file_action_without_a_workspace_is_denied_by_its_own_workspace_check() {
        let mut spec = action_spec("read", manifest::Expose::Model, false);
        spec.needs_confirmation = true;
        let action = ExtensionAction::new(
            package(ExtensionKind::Plugin, "plug", Vec::new()),
            spec,
            reqwest::Client::new(),
            WindowRegistry::new(),
            HashSet::from([Capability::FsRead]),
        );
        assert!(!action.is_local(), "扩展动作不整体要求工作目录");

        let ctx = ToolCtx {
            workspace: None,
            mode: crate::permission::PermissionMode::Default,
            cancel: CancellationToken::new(),
            backup_dir: Path::new(""),
            apps: &[],
            outputs: None,
            images: &crate::tools::NO_IMAGES,
            media: None,
            page: None,
            browser: None,
            catalog: None,
            background_tasks: None,
            diffs: None,
            plan: None,
            relay: None,
            read_state: None,
            attachments: None,
            ocr: None,
            audio_asr: None,
        };
        let err = action.gate(&json!({}), &ctx).expect_err("没有工作目录必须拒绝");
        assert!(
            err.to_string().contains("工作目录"),
            "拒绝的理由必须点名工作目录：{err}"
        );
    }

    /// 扩展动作的最低权限档按**执行方式**算（2026-11-05）：
    /// 声明随时可读，执行时由 `run_tool` 按这个值拒绝不够档的调用。
    #[test]
    fn required_mode_follows_the_exec_kind() {
        fn mode_of(exec: Exec) -> crate::permission::PermissionMode {
            let mut spec = action_spec("demo", manifest::Expose::Model, false);
            spec.exec = exec;
            let action = ExtensionAction::new(
                package(ExtensionKind::Plugin, "plug", Vec::new()),
                spec,
                reqwest::Client::new(),
                WindowRegistry::new(),
                HashSet::new(),
            );
            action.required_mode()
        }

        use crate::permission::PermissionMode;

        assert_eq!(
            mode_of(Exec::FileRead {
                path: "a.txt".into(),
                encoding: ReadEncoding::Utf8,
                max_bytes: 1024,
            }),
            PermissionMode::ReadOnly,
            "读动作在仅可查看下就该能跑"
        );
        assert_eq!(
            mode_of(Exec::FileWrite {
                path: "a.txt".into(),
                content: "x".into(),
                encoding: WriteEncoding::Utf8,
                create_dirs: false,
                max_bytes: 1024,
            }),
            PermissionMode::Default,
            "写动作至少要默认权限"
        );
        assert_eq!(
            mode_of(Exec::Http {
                method: HttpMethod::Get,
                url: "https://example.com".into(),
                headers: Vec::new(),
                body: None,
                max_response_bytes: 1024,
            }),
            PermissionMode::Default,
            "HTTP 按写风险算，至少默认权限"
        );
        assert_eq!(
            mode_of(Exec::Run {
                program: "cmd".into(),
                args: Vec::new(),
                cwd: None,
                mode: RunMode::Capture,
                max_output_bytes: 1024,
                timeout: std::time::Duration::from_secs(5),
            }),
            PermissionMode::Default,
            "跑程序至少要默认权限"
        );
        assert_eq!(
            mode_of(Exec::Native {
                tool: "kivai_read_file".into(),
                args: json!({}),
            }),
            PermissionMode::ReadOnly,
            "转发的原生工具是只读的，就跟着只读"
        );
        assert_eq!(
            mode_of(Exec::Native {
                tool: "kivai_write_file".into(),
                args: json!({}),
            }),
            PermissionMode::Default,
            "转发的原生工具要写，就必须默认权限"
        );
        assert_eq!(
            mode_of(Exec::Native {
                tool: "kivai_no_such_tool".into(),
                args: json!({}),
            }),
            PermissionMode::Default,
            "找不到目标时按保守值算"
        );
    }
}
