//! 路径白名单：把模型给的路径解析成一个**确实在允许范围里**的真实路径。
//!
//! 这是整棵工具子树里最要紧的一块——**读和写都从这儿过**。只读不等于安全：AI 读一个
//! 文件，把隐私内容念出来同样是泄露；写更直接，落错地方就是往允许范围外面丢文件。
//! 而路径是模型给的，模型可以被文件内容骗（prompt injection）。所以「这个路径在不在
//! 允许范围内」必须由这里说了算，绝不能靠提示词里叮嘱一句。
//!
//! 「允许范围」是两样东西的并集：
//!
//! - 设置里的工作目录（用户自己划的那块地）；
//! - [`Workspace::with_tool_scope`] 加进来的**额外根目录**（从 `mcp.json` 里的本地
//!   脚本推断出来的 MCP 工具源码目录 / 仓库根）和**精确文件**（`mcp.json`）。
//!   精确文件只放行那一个文件本身，不连带它的父目录；
//! - [`Workspace::with_extensions_root`] 加进来的**全局扩展目录**——扩展是全局的，
//!   `/et` / `/ep` 往那儿写包，不跟工作目录/项目走。
//!
//! 额外根、精确文件和全局扩展目录由 `commands.rs` 在门禁 Ready 之后、扫描开始菜单
//! 之前加进来；判定仍然只在 [`Workspace::inside`] 这一处。
//!
//! ## 判定的做法
//!
//! 先 `canonicalize` 拿到**真实**路径，再和同样 `canonicalize` 过的根比前缀。
//! 两步都不能省：
//!
//! - 不 canonicalize 就没法处理 `..` 和符号链接 / junction——`工作目录\..\..\Windows`
//!   在字符串上看不出任何问题；
//! - 比前缀不能用字符串 `starts_with`，那样 `E:\ab` 会被当成 `E:\abc` 的父目录。
//!
//! ## Windows 上的三个坑（都写了测试）
//!
//! 1. **`\\?\` 前缀。** `canonicalize` 在 Windows 上返回 `\\?\C:\...` 这种「扩展长度
//!    路径」。所以根也必须走一遍 `canonicalize`，两边才对得上。这个坑的症状很特别：
//!    **测试全绿、真机上工作目录里任何一个文件都被拒**——因为根是手拼的、没有前缀。
//! 2. **大小写。** Windows 文件系统不区分大小写，`Path` 的比较区分。所以比对前统一
//!    折成小写。这一步不会放宽安全性：不区分大小写的文件系统上，两个只差大小写的
//!    路径本来就是同一个目录，折小写折不出一个「假的在范围内」。
//! 3. **前缀相似的目录。** `E:\ab` 和 `E:\abc`。用 `Path::starts_with`（按**整段**
//!    比，不是按字符比）就不会错。
//!
//! 另外一条不是坑、但会影响「报哪种错」的实情：`PathBuf::join` 在 Windows 上**顺手就
//! 把 `/` 换成 `\`、把 `..` 按字符串折掉**（实测）。所以 `..\..\别处\x.txt` 拼出来的
//! 就已经是「别处」那条真路径，判定报的是 `Outside`（对）。而 `\\?\` 前缀会**关掉**
//! Win32 自己的 `..` 规范化（裸路径 `\\?\C:\a\b\..` 直接 ERROR_INVALID_NAME），所以
//! 千万别把上面那句 `join` 换成手工拼字符串——那样 `..` 会在系统那一步就失败，
//! 报出来变成「找不到路径」，白白丢掉「这是越界」这个更有用的判断。

use crate::error::{fail, KivaiError, Result};
use crate::permission::PermissionMode;
use crate::tools::failure::ToolFailure;
use std::path::{Path, PathBuf};

/// 路径没通过白名单。
///
/// 分「在外面」和「其它」两种是**必须的**，不是为了细致：这两种失败在界面上是
/// 两件事（「我不看那里」vs「我看不了」），回灌给模型也是两种提示（换路径 vs
/// 找找看）。用 `KivaiError` 一句字符串糊过去的话，调用方只能靠匹配文案来分，
/// 那种做法一改文案就悄悄失效。
#[derive(Debug, Clone)]
pub enum PathError {
    /// 白名单之外。参数是用户/模型给的那个原始路径。
    Outside { raw: String },
    /// 扩展包的落点（根下的 `ExtensionTool` / `ExtensionPlugin`），而这一轮
    /// 深度AI 关着——扩展创作属于深度AI，不是基础的文件写入。
    ExtensionOff { path: String },
    /// 扩展包的落点，但这一会话还没读过 `kivai_extension_doc`。不落盘，先读文档。
    ExtensionDocsUnread { path: String },
    /// 公共文档目录：**能读不能写**。即使完全权限也不许改，因为它是随程序
    /// 安装的说明文档，改它等于改模型自己读到的格式说明。
    ReadOnly { path: String },
    /// 其余（不存在、没权限、不是目录…）
    Bad { raw: String, reason: String },
}

impl PathError {
    pub fn message(&self) -> String {
        match self {
            PathError::Outside { raw } => format!(
                "「{raw}」在允许的范围之外（工作目录、MCP 工具源码目录，\
                 以及 mcp.json），我不能看那里。\
                 要让我看别的地方，去设置里把工作目录改成它的上级目录。"
            ),
            // 这不是「越界」，所以不能沿用 `Outside` 那句「去改工作目录」的指路——
            // 改工作目录解决不了它，出口是打开深度AI。
            PathError::ExtensionOff { path } => format!(
                "「{path}」是扩展包的落点，而扩展（工具/插件）属于深度AI。\
                 深度AI 现在关着，我不能在这里写扩展包。要写扩展，请先在\
                 「设置 → 深度设置」打开深度AI。"
            ),
            // 和权限档无关：先读文档再写，不能凭印象编清单。
            PathError::ExtensionDocsUnread { path } => format!(
                "写「{path}」之前要先读扩展文档：调用 `kivai_extension_doc`，\
                 读 `summary` 和 `schema`（新建/改格式时再读 `format`），\
                 照着格式写。读完这次就能写，不用问用户。"
            ),
            // 和「权限不够」分开说：完全权限也改不了，别让用户白切一次权限。
            PathError::ReadOnly { path } => format!(
                "「{path}」是公共文档目录，只能读、不能改。它不是工作目录里的\
                 内容，我也不该改自己读到的格式说明；要改请在项目源码里改，\
                 重新出包后才会更新。"
            ),
            PathError::Bad { raw, reason } => format!("找不到「{raw}」：{reason}"),
        }
    }
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for PathError {}

impl From<PathError> for ToolFailure {
    fn from(e: PathError) -> Self {
        match e {
            // 白名单拦下 = 策略拒绝，**没执行过**
            PathError::Outside { .. }
            | PathError::ExtensionOff { .. }
            | PathError::ReadOnly { .. } => ToolFailure::denied(e.message()),
            // 「先读文档再写」是**可恢复**的失败：模型读完就能继续，不是用户拒绝。
            // 用 `denied` 的话它会把这条当成终态、不再尝试，反而卡死。
            PathError::ExtensionDocsUnread { .. } => ToolFailure::failed(e.message()),
            // 其余是真的去看了、没看成
            PathError::Bad { .. } => ToolFailure::failed(e.message()),
        }
    }
}

impl From<PathError> for KivaiError {
    fn from(e: PathError) -> Self {
        KivaiError::Msg(e.message())
    }
}

/// 一个已解析、已确认存在的工作目录。
///
/// 建这个类型而不是到处传 `&Path`，是为了让「这个路径已经规范化过了」成为类型上的
/// 事实——不然每加一个工具都要重新问一遍「你 canonicalize 了没有」。
#[derive(Clone, Debug)]
pub struct Workspace {
    /// canonicalize 过的根。真机上带 `\\?\` 前缀。
    root: PathBuf,
    /// 折成小写的根，只用来比对
    folded: String,
    /// 额外可读写的根（MCP 工具源码目录 / 仓库根）。已经 canonicalize 过。
    extras: Vec<PathBuf>,
    /// `extras` 折成小写后的副本，只用来比对。和 `extras` **不保证同序**，
    /// 两边都当集合用。
    extras_folded: Vec<String>,
    /// 精确可读写的单个文件（mcp.json）。不需要它在某个根目录里；
    /// 已经 canonicalize（文件不存在时是「已存在的父目录 + 原文件名」）。
    files: Vec<PathBuf>,
    files_folded: Vec<String>,
    /// 只读根（公共文档目录）。读可以进，**写一律拒**，完全权限也一样。
    /// 已经 canonicalize、去掉嵌套后的外层。
    readonly: Vec<PathBuf>,
    readonly_folded: Vec<String>,
    /// 全局扩展目录（`%APPDATA%\com.kivai.app\extensions`）。它一般不在工作目录里，
    /// 但 `/et` / `/ep` 要往这里写包——所以单独记一份：写路径允许一次缺多级目录，
    /// 别处仍然「不替用户建目录」。
    extensions: Option<PathBuf>,
    extensions_folded: Option<String>,
    /// 守卫用：哪一个文件是 mcp.json。`None` 表示这条路不是从 `with_tool_scope`
    /// 出来的（普通工作目录），写守卫不生效。
    mcp_config: Option<PathBuf>,
    /// 这一轮允不允许往根下的 `ExtensionTool` / `ExtensionPlugin` 写扩展包。
    ///
    /// 扩展创作属于深度AI，工作目录本身是基础功能——所以「有没有目录」和
    /// 「能不能写扩展」是两件事。默认允许；`send_message_deep` 在深度AI 关着时
    /// 把它关掉（见 [`Workspace::allow_extension_authoring`]）。
    extension_authoring: bool,
    /// 这个会话有没有读过扩展文档（`kivai_extension_doc`）。`None` = 没接线
    /// （测试、内部调用），硬闸不生效；生产路径必然接上。
    ///
    /// 和 [`Self::extension_authoring`] 分开：那个管「深度AI 开没开」，
    /// 这个管「写之前有没有读过格式文档」。两者都过才允许写扩展包。
    extension_docs_read: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Workspace {
    /// 把用户设的路径变成工作目录。
    ///
    /// 目录不存在直接报错，**不做自动创建**：用户填错一个路径时，报「没这个目录」
    /// 比悄悄建一个空目录好——后者会让 AI 对着一个空目录一本正经地总结，
    /// 而用户以为自己指的是别的地方。
    pub fn new(raw: &Path) -> Result<Self> {
        // 用 `describe_io` 而不是直接把 `io::Error` 显示出来：后者会带上
        // `(os error 2)` 这种尾巴。这句话是**给用户看的**——用户在设置里打错了
        // 一个路径，得到的应该是「没有这个文件或目录」，而不是系统错误码。
        // （`resolve` 那边一直是这么做的，这里是漏掉的一处，被一条测试抓出来过。）
        let root = std::fs::canonicalize(raw).map_err(|e| {
            KivaiError::Msg(format!(
                "工作目录「{}」打不开：{}",
                raw.display(),
                describe_io(&e)
            ))
        })?;
        if !root.is_dir() {
            return fail(format!("「{}」不是一个目录。", raw.display()));
        }
        let folded = fold(&root);
        Ok(Self {
            root,
            folded,
            extras: Vec::new(),
            extras_folded: Vec::new(),
            files: Vec::new(),
            files_folded: Vec::new(),
            readonly: Vec::new(),
            readonly_folded: Vec::new(),
            extensions: None,
            extensions_folded: None,
            mcp_config: None,
            extension_authoring: true,
            extension_docs_read: None,
        })
    }

    /// 在普通工作目录之外，再加一批可读写的根目录和一个精确可写文件（mcp.json）。
    ///
    /// 生产路径在门禁 Ready 之后调用（[`crate::deep::commands::send_message_deep`]），
    /// 参数是 [`crate::deep::mcp::config::tool_roots`] 推断出来的根和 mcp.json 的路径。
    ///
    /// `mcp_config` 是 `Option`：内置 MCP 插件关着时传 `None`，模型连 `mcp.json`
    /// 都看不到——那里面可能有明文密钥和启动命令。
    ///
    /// 这里**再 canonicalize 一次并跳过失效项**：目录可能在「推断」和「真正这一轮」
    /// 之间被删掉；精确文件允许还不存在（配置还没建过），那时取「已存在的父目录 +
    /// 原文件名」。
    ///
    /// 额外根如果就是主根、或者落在主根里面，直接跳过（本来就覆盖了）；如果一个
    /// 额外根包着另一个，只留外面那个（提示词里不重复列）。**主根的上级不跳过**：
    /// 仓库根是 `Kivai`、工作目录是 `Kivai\Test` 时，整个仓库都要在范围内。
    pub fn with_tool_scope(mut self, roots: &[PathBuf], mcp_config: Option<&Path>) -> Self {
        let mut collected: Vec<(PathBuf, String)> = Vec::new();
        for root in roots {
            let Ok(real) = std::fs::canonicalize(root) else {
                continue; // 推断之后被删了：宁可少一个根，不能放行一个解析不了的位置
            };
            if !real.is_dir() {
                continue;
            }
            let folded = fold(&real);
            if Path::new(&folded).starts_with(Path::new(&self.folded)) {
                continue; // 主根自己或主根里面，已经覆盖
            }
            if collected.iter().any(|(_, f)| f == &folded) {
                continue;
            }
            collected.push((real, folded));
        }
        // 先短后长：外层的根排在前面，里面那些在下面被丢掉。
        collected.sort_by_key(|(p, _)| p.components().count());
        for (real, folded) in collected {
            if self
                .extras_folded
                .iter()
                .any(|f| Path::new(&folded).starts_with(Path::new(f)))
            {
                continue;
            }
            self.extras.push(real);
            self.extras_folded.push(folded);
        }

        // 精确文件允许「文件本身还不存在」，但**父目录必须已经存在**：中间那一层
        // 缺了就说明这不是「第一次创建配置文件」，而是打错了一个路径——那种不许
        // 放行（本版不替用户建目录）。
        let exact = |path: &Path| {
            canonicalize_loose(path).filter(|real| real.parent().is_some_and(Path::is_dir))
        };
        if let Some(path) = mcp_config
            && let Some(real) = exact(path)
        {
            self.files.push(real.clone());
            self.files_folded.push(fold(&real));
            self.mcp_config = Some(real);
        }
        self
    }

    /// 加**只读**根，比如随程序安装的公共文档目录。
    ///
    /// 和 [`Workspace::with_tool_scope`] 的额外根相反：这里只放宽**读**，
    /// 写一律拒（[`PathError::ReadOnly`]），完全权限也不允许。文档是模型自己
    /// 读的格式说明，允许它改就等于让它改自己接下来看到的规则。
    ///
    /// 和额外根一样 canonicalize、去重、只留外层：目录可能在构造之后被删掉，
    /// 那时宁可不加，也不放行一个解析不了的位置。
    pub fn with_readonly_roots(mut self, roots: &[PathBuf]) -> Self {
        let mut collected: Vec<(PathBuf, String)> = Vec::new();
        for root in roots {
            let Ok(real) = std::fs::canonicalize(root) else {
                continue;
            };
            if !real.is_dir() {
                continue;
            }
            let folded = fold(&real);
            if collected.iter().any(|(_, f)| f == &folded) {
                continue;
            }
            collected.push((real, folded));
        }
        collected.sort_by_key(|(p, _)| p.components().count());
        for (real, folded) in collected {
            // 已经被外层只读根覆盖。
            if self
                .readonly_folded
                .iter()
                .any(|f| Path::new(&folded).starts_with(Path::new(f)))
            {
                continue;
            }
            // 新的外层根要把已有内层根收掉，避免提示词里列两遍。
            self.readonly
                .retain(|p| !Path::new(&fold(p)).starts_with(Path::new(&folded)));
            self.readonly_folded
                .retain(|f| !Path::new(f).starts_with(Path::new(&folded)));
            self.readonly.push(real);
            self.readonly_folded.push(folded);
        }
        self
    }

    /// 只读根（提示词要告诉模型公共文档在哪）。
    pub fn readonly_roots(&self) -> &[PathBuf] {
        &self.readonly
    }

    /// 加**全局扩展目录**：可读写，而且写的时候允许一次缺多级目录。
    ///
    /// 这是 `/et` / `/ep` 的落点（`<扩展目录>\ExtensionTool\<id>\extension.json`）。
    /// 和工作目录不同——模型写包时那几级目录本来就不存在，每次都要用户先手动建好
    /// 再让模型写，等于把创作命令变成摆设。放宽**只在这个根里面**：
    /// [`Workspace::resolve_for_write_with`] 用 [`Workspace::in_extensions_root`]
    /// 单独判，别处仍然不替用户建目录。
    ///
    /// 目录还不存在时直接不生效——交给启动时的迁移先把它建出来；这里不主动创建，
    /// 和 [`Workspace::new`] 不自动建目录同一条规矩。
    pub fn with_extensions_root(mut self, root: &Path) -> Self {
        let Ok(real) = std::fs::canonicalize(root) else {
            return self;
        };
        if !real.is_dir() {
            return self;
        }
        self.extensions_folded = Some(fold(&real));
        self.extensions = Some(real);
        self
    }

    /// 全局扩展目录；没加过就是 `None`。
    pub fn extensions_root(&self) -> Option<&Path> {
        self.extensions.as_deref()
    }

    /// 「这个**规范化过的**真实路径在不在全局扩展目录里」。
    pub fn in_extensions_root(&self, real: &Path) -> bool {
        let folded = fold(real);
        self.extensions_folded
            .as_deref()
            .is_some_and(|f| Path::new(&folded).starts_with(Path::new(f)))
    }

    /// 规范化后的根（带 `\\?\` 前缀，直接拿去读文件用）
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 额外可读写的根（提示词、测试用）。已经 canonicalize、去重、去嵌套。
    pub fn extra_roots(&self) -> &[PathBuf] {
        &self.extras
    }

    /// `mcp.json` 的路径；`None` 表示这个 Workspace 没有加过工具范围。
    pub fn mcp_config(&self) -> Option<&Path> {
        self.mcp_config.as_deref()
    }

    /// 这一轮允不允许写扩展包。默认允许；深度AI 关着时由命令层关掉。
    ///
    /// 做成构造器而不是在写工具里各判一次：提示词和写入守卫读的是**同一个值**
    /// （`prompt.rs` 据此告诉模型扩展创作关着，`fs_common` 据此拒写），两处说法
    /// 不会分家。
    pub fn allow_extension_authoring(mut self, allow: bool) -> Self {
        self.extension_authoring = allow;
        self
    }

    pub fn extension_authoring_allowed(&self) -> bool {
        self.extension_authoring
    }

    /// 接上这个会话「读过扩展文档」的标记（`AppState::extension_docs_flag`）。
    ///
    /// `kivai_extension_doc` 读到文档后置真，`guard_extension_write` 靠它拦
    /// 「没读就写」。不接（`None`）时硬闸不生效——测试和内部调用不需要它。
    pub fn with_extension_docs_read(
        mut self,
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.extension_docs_read = Some(flag);
        self
    }

    /// 这一会话读过扩展文档没有。没接线时按「已读」处理，别把测试和内部调用
    /// 全堵死；生产路径一定会接。
    pub fn extension_docs_read(&self) -> bool {
        self.extension_docs_read
            .as_ref()
            .is_none_or(|f| f.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// `kivai_extension_doc` 读完调用。没接线时什么也不做。
    pub fn mark_extension_docs_read(&self) {
        if let Some(flag) = &self.extension_docs_read {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `ExtensionTool` / `ExtensionPlugin` 下的写操作守卫。
    ///
    /// 认两处：工作目录根下面的这两个目录（旧版落点，包可能还留着），和全局扩展
    /// 目录整棵（新版落点）。它们出现在别处（比如 `src-tauri/builtin/ExtensionTool`）
    /// 时只是普通源码目录，不受这两条限制。
    ///
    /// 两条判据，顺序不能反：
    /// 1. 深度AI 关着 → `ExtensionOff`（改档就能解决）；
    /// 2. 深度AI 开着、但这个会话没读过文档 → `ExtensionDocsUnread`（先读再写，
    ///    不落盘）。弱模型凭印象编清单时，这一步会把它挡在磁盘外。
    pub fn guard_extension_write(&self, real: &Path) -> std::result::Result<(), PathError> {
        let folded = fold(real);
        let in_legacy = ["extensiontool", "extensionplugin"]
            .iter()
            .any(|dir| Path::new(&folded).starts_with(Path::new(&self.folded).join(dir)));
        if !self.in_extensions_root(real) && !in_legacy {
            return Ok(());
        }
        if !self.extension_authoring {
            return Err(PathError::ExtensionOff {
                path: display(real),
            });
        }
        if !self.extension_docs_read() {
            return Err(PathError::ExtensionDocsUnread {
                path: display(real),
            });
        }
        Ok(())
    }

    /// 把模型给的路径解析成允许范围里的真实路径。
    ///
    /// 相对路径按工作目录解析；绝对路径也允许，但**结果必须落在允许范围里**
    /// （工作目录、额外根、精确文件）——这条是白名单的本体。
    ///
    /// 要求路径**已经存在**（`canonicalize` 的硬性要求）——只读工具正好合身。
    /// 写文件时目标还不存在，那条路走 [`Workspace::resolve_for_write`]。
    pub fn resolve(&self, raw: &str) -> std::result::Result<PathBuf, PathError> {
        self.resolve_with(raw, true)
    }

    /// 和 [`Workspace::resolve`] 一样，但**不检查**目标在不在允许范围里。
    ///
    /// 只有完全权限走这里：路径仍然要规范化、要能解析，`..` 和符号链接仍然由
    /// `canonicalize` 处理，只是不再拿 `inside()` 做包含判定。
    pub fn resolve_anywhere(&self, raw: &str) -> std::result::Result<PathBuf, PathError> {
        self.resolve_with(raw, false)
    }

    /// 按这一轮权限档选择是否限制在工作目录范围里。
    ///
    /// `Full` 之外（包括 `ReadOnly` 和 `Default`）都仍然走包含判定；只有 `Full`
    /// 允许任意位置。这是路径层唯一看权限档的地方，工具只调这一个入口。
    pub fn resolve_scoped(
        &self,
        raw: &str,
        mode: PermissionMode,
    ) -> std::result::Result<PathBuf, PathError> {
        if mode == PermissionMode::Full {
            self.resolve_anywhere(raw)
        } else {
            self.resolve(raw)
        }
    }

    fn resolve_with(
        &self,
        raw: &str,
        contain: bool,
    ) -> std::result::Result<PathBuf, PathError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(PathError::Bad {
                raw: raw.to_string(),
                reason: "没给路径。要么别给路径，要么给一个具体的位置。".into(),
            });
        }

        let candidate = Path::new(raw);
        // 相对路径按工作目录解析。注意这里**不**预先处理 `..`——交给 canonicalize，
        // 它才是能同时处理 `..` 和符号链接的那个。
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };

        let real = std::fs::canonicalize(&joined).map_err(|e| PathError::Bad {
            raw: raw.to_string(),
            reason: describe_io(&e),
        })?;

        if contain && !self.inside(&real) {
            return Err(PathError::Outside {
                raw: raw.to_string(),
            });
        }

        Ok(real)
    }

    /// 把模型给的路径解析成允许范围里的真实路径，**允许最后一段还不存在**。写工具用。
    ///
    /// 和 [`Workspace::resolve`] 只差一条：那个要求路径已经存在。写一个新文件时目标
    /// 当然还不存在，而 `canonicalize` 对不存在的路径无能为力——所以这里改成
    /// 「规范化它**最深的那个已存在的祖先**，再接上剩下的段」。
    ///
    /// 返回值的保证：
    ///
    /// 1. **最终目标**（祖先 + 缺的那几段）在允许范围里——判定和 `resolve` 共用
    ///    [`Workspace::inside`]（只有一份，否则症状是「相对路径能用、绝对路径能越权」）。
    ///    注意判的是「拼完的整条目标」，不是「已存在的祖先」：`mcp.json` 第一次创建时
    ///    父目录不在任何根里，但目标正好是精确文件，所以能写；
    /// 2. 最后一段**原样保留**（那才是要新建的文件名）；
    /// 3. 中间**任何一段**不存在都算 `Bad`——本版不替用户建目录，和 [`Workspace::new`]
    ///    不自动建目录同一条规矩；
    /// 4. 保留的组件里不可能有 `..` 或 `.`：`file_name()` 对这两种返回 `None`，会被
    ///    那条分支直接拦下。
    ///
    /// 返回的可能是**已存在的目录**（比如 `raw` 就是 `sub`）：这里只管「在不在范围内」，
    /// 「是不是文件」是工具层的事，混进来一起判的话，以后每个工具都要重新问一遍。
    ///
    /// 调用方是 `kivai_write_file` 和 `kivai_edit_file`（`deep/tools/fs_*.rs`）——它们的
    /// `ask()` 和 `run()` 都先解析一遍目标，所以这里**可能被问两次**：这不是重复劳动，
    /// 是故意的，两次拿到的必须是同一个路径（`fs_write.rs` 顶上那段讲了这个理由）。
    pub fn resolve_for_write(&self, raw: &str) -> std::result::Result<PathBuf, PathError> {
        self.resolve_for_write_with(raw, true)
    }

    /// 和 [`Workspace::resolve_for_write`] 一样，但**不检查**目标在不在允许范围里。
    ///
    /// 完全权限用。仍然保留写路径的原有约束：只允许最后一段不存在、父目录必须
    /// 已经存在、不能解析的 `..` 仍然拒绝——这里只去掉包含判定，不是放宽成
    /// 「随便给个字符串就建文件」。
    pub fn resolve_for_write_anywhere(
        &self,
        raw: &str,
    ) -> std::result::Result<PathBuf, PathError> {
        self.resolve_for_write_with(raw, false)
    }

    /// 按这一轮权限档选择写路径的范围。`Full` 之外都仍然走包含判定。
    pub fn resolve_for_write_scoped(
        &self,
        raw: &str,
        mode: PermissionMode,
    ) -> std::result::Result<PathBuf, PathError> {
        if mode == PermissionMode::Full {
            self.resolve_for_write_anywhere(raw)
        } else {
            self.resolve_for_write(raw)
        }
    }

    fn resolve_for_write_with(
        &self,
        raw: &str,
        contain: bool,
    ) -> std::result::Result<PathBuf, PathError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(PathError::Bad {
                raw: raw.to_string(),
                reason: "没给路径。要么别给路径，要么给一个具体的位置。".into(),
            });
        }

        let candidate = Path::new(raw);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };

        // 往上找最深的那个已存在的祖先，把途中不存在的段按顺序记下来。
        //
        // 用 `symlink_metadata` 而不是 `metadata`：悬空的链接要当「不存在」处理，
        // 否则接下来那句 canonicalize 会失败，报出来还很难懂。
        let mut missing: Vec<std::ffi::OsString> = Vec::new();
        let mut probe: &Path = &joined;
        let base = loop {
            if std::fs::symlink_metadata(probe).is_ok() {
                break probe.to_path_buf();
            }
            match (probe.file_name(), probe.parent()) {
                (Some(name), Some(up)) => {
                    missing.push(name.to_os_string());
                    probe = up;
                }
                // 走到根还找不到，或者剩的那一段是 `..`（`file_name()` 给 `None`）。
                // 后者看着像「路径里没有文件名」，其实是「我没法解析这个位置」。
                _ => {
                    return Err(PathError::Bad {
                        raw: raw.to_string(),
                        reason: "这个路径我没法解析到工作目录里的一个位置。".into(),
                    })
                }
            }
        };
        missing.reverse();

        let real_base = std::fs::canonicalize(&base).map_err(|e| PathError::Bad {
            raw: raw.to_string(),
            reason: describe_io(&e),
        })?;

        // 拼出最终目标再判。对根目录来说这和「判 real_base」等价；对精确文件来说
        // 这一步才是关键：mcp.json 的父目录不在任何根里，但目标本身就是那个精确文件。
        let mut target = real_base.clone();
        for name in &missing {
            target.push(name);
        }

        // 只读根优先于「在不在范围里」：公共文档即使完全权限也改不了，报
        // 「只读」比报「越界」准确，也不会让用户白切一次权限。
        self.guard_readonly(&target)?;

        // 先判「在不在允许范围里」，再看剩下的段：`..\..\别处\x.txt` 这种报「在外面」
        // 比报「上级目录不存在」准确得多，而两者都是拒绝。
        if contain && !self.inside(&target) {
            return Err(PathError::Outside {
                raw: raw.to_string(),
            });
        }

        if missing.is_empty() {
            // 整条路径都已经存在（覆盖的场景）。此时 `target` 自己就是目标。
            return Ok(target);
        }

        if missing.len() > 1 {
            // 全局扩展目录里例外：`ExtensionTool/<id>/extension.json` 一次缺两级是
            // `/et` 的正常写法，写工具会替它把父目录建出来。范围只限这一个根。
            if self.in_extensions_root(&target) {
                if !real_base.is_dir() {
                    return Err(PathError::Bad {
                        raw: raw.to_string(),
                        reason: format!("「{}」不是一个目录。", display(&real_base)),
                    });
                }
                return Ok(target);
            }
            let dir = missing[0].to_string_lossy().to_string();
            return Err(PathError::Bad {
                raw: raw.to_string(),
                reason: format!("上级目录「{dir}」还不存在，我不能替你建目录。"),
            });
        }
        if !real_base.is_dir() {
            return Err(PathError::Bad {
                raw: raw.to_string(),
                reason: format!("「{}」不是一个目录。", display(&real_base)),
            });
        }

        // `missing` 里只剩一个普通组件（`..`/`.` 进不了 `missing`），目标已经判过
        // 在范围内。直接返回「父目录 + 原文件名」。
        Ok(target)
    }

    /// 写目标落在只读根里就拒。**完全权限也拒**——这不是权限档的问题。
    fn guard_readonly(&self, target: &Path) -> std::result::Result<(), PathError> {
        let folded = fold(target);
        if self
            .readonly_folded
            .iter()
            .any(|f| Path::new(&folded).starts_with(Path::new(f)))
        {
            return Err(PathError::ReadOnly {
                path: display(target),
            });
        }
        Ok(())
    }

    /// 「这个**规范化过的**真实路径在不在允许范围里」——白名单判定的本体。
    ///
    /// 三处判定，缺一不可：
    ///
    /// 1. 主根（工作目录）；
    /// 2. 任一额外根（MCP 工具源码目录 / 仓库根）；
    /// 3. 精确文件：fold 后**全等**——只放行文件自己，不连带父目录。
    ///
    /// ⚠️ 只此一份。`Path::starts_with` 是必须的：按**整段**比，不是按字符比。
    /// 写成 `String::starts_with` 的话 `E:\ab` 会被当成 `E:\abc` 的父目录，
    /// 一条单测当场把这个错抓出来过，别改回去。
    fn inside(&self, real: &Path) -> bool {
        let folded = fold(real);
        if Path::new(&folded).starts_with(Path::new(&self.folded)) {
            return true;
        }
        if self
            .extras_folded
            .iter()
            .any(|f| Path::new(&folded).starts_with(Path::new(f)))
        {
            return true;
        }
        // 只读根只放宽**读**；写路径在 `resolve_for_write_with` 里单独拒。
        if self
            .readonly_folded
            .iter()
            .any(|f| Path::new(&folded).starts_with(Path::new(f)))
        {
            return true;
        }
        // 全局扩展目录：可读可写（`/et` / `/ep` 的落点）。
        if self.in_extensions_root(real) {
            return true;
        }
        self.files_folded.iter().any(|f| f == &folded)
    }

    /// 「这个**原始**路径看起来在允许范围里吗」——给「扫到的那个 `.lnk`」用的。
    ///
    /// 和 [`inside`](Self::inside) 的分工：那个收的是**已经规范化**的真实路径，是白名单
    /// 判定的本体；这个收的是从别处扫来的、没经过 `resolve` 的路径。它**不是**白名单
    /// 的第二套实现——里面用的还是同一个 `inside`，只是把「先规范化」这步包了进来。
    ///
    /// 为什么要有它：启动应用那张名单是从开始菜单扫出来的，那些路径没有经过
    /// `resolve`（它们本来就不在工作目录里，也不该受工作目录限制）。所以要在
    /// **扫完之后**单独问一句「有没有哪一条其实落在 AI 写得进去的那块地里」——
    /// 落在那儿的 `.lnk` 是 AI 写得进去的东西（那里的 .lnk 它能自己造一个），
    /// 而「写一个快捷方式再启动它」正是这个功能唯一要堵的形状。
    ///
    /// 加宽 `inside` 之后，额外根里的 `.lnk` 也会被拒——方向是更严，不是更松。
    ///
    /// 规范化失败时返回 `true`（= 当成「在里面」，拒掉）：这个方向是刻意的。
    /// 判不出来的路径宁可少启动一个程序，也不能让它混过这一关。实际上不可能失败
    /// ——调用方手上那些 `.lnk` 是刚刚读过的。
    pub fn looks_inside(&self, p: &Path) -> bool {
        match std::fs::canonicalize(p) {
            Ok(real) => self.inside(&real),
            Err(_) => true,
        }
    }
}

/// 规范化一条**可能还不存在**的路径：规范化最深的已存在祖先，再接上缺的普通组件。
///
/// 给精确文件用（`mcp.json` 第一次创建时还不存在）。缺的组件里
/// 只要出现 `..` / `.`（`file_name()` 返回 `None`）就返回 `None`——这种路径不该
/// 被当成「同一个文件」。任何一段祖先都找不到也返回 `None`（不替它建目录）。
pub(crate) fn canonicalize_loose(p: &Path) -> Option<PathBuf> {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut probe: &Path = p;
    let base = loop {
        if std::fs::symlink_metadata(probe).is_ok() {
            break probe;
        }
        match (probe.file_name(), probe.parent()) {
            (Some(name), Some(up)) => {
                missing.push(name.to_os_string());
                probe = up;
            }
            _ => return None,
        }
    };
    let mut real = std::fs::canonicalize(base).ok()?;
    for name in missing.into_iter().rev() {
        real.push(name);
    }
    Some(real)
}

/// 两条路径是不是同一个位置（大小写不敏感，兼容还不存在的目标）。
///
/// 守卫用它判断「这次写的是不是 mcp.json」。两边都尽量走
/// [`canonicalize_loose`]，这样符号链接和「父目录已存在、文件还没建」都对得上。
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    match (canonicalize_loose(a), canonicalize_loose(b)) {
        (Some(a), Some(b)) => fold(&a) == fold(&b),
        _ => fold(a) == fold(b),
    }
}

/// 把 IO 错误说成人话。
///
/// 直接把 `io::Error` 显示出来会带上 `(os error 2)` 这种尾巴——那是给开发者看的，
/// 对用户毫无意义，还占掉消息里最显眼的位置。常见的两种（找不到、没权限）单独说，
/// 剩下的照原样带出来：罕见的错误保留原文比换成一句含糊的强。
///
/// `pub(crate)` 是给写工具（`tools::fs_write`）用的：它写失败时要说同一套人话。
/// 各写一份的话，迟早会有那么一处漏掉 `(os error …)`。
pub(crate) fn describe_io(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "没有这个文件或目录".to_string(),
        std::io::ErrorKind::PermissionDenied => "没有权限打开它".to_string(),
        _ => e.to_string(),
    }
}

/// 折成小写，只用于比对。
///
/// Windows 的文件系统不区分大小写而 `Path` 的比较区分，不折的话「工作目录里明明
/// 有 `E:\Proj\a.txt`，模型写 `e:\proj\a.txt`」会被拒。折小写不会放宽安全性，
/// 理由见模块文档第 2 条。
fn fold(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// 去掉 Windows 的 `\\?\` 前缀，给界面和模型看的路径。
///
/// 不处理的话，用户会在工具轨迹里看到 `\\?\E:\workspace\demo` 这种东西——那是
/// `canonicalize` 的实现细节，不该漏到界面上。
pub fn display(p: &Path) -> String {
    let s = p.to_string_lossy();
    let stripped = s
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| s.strip_prefix(r"\\?\").map(str::to_string));
    stripped.unwrap_or_else(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个临时目录，用来当工作目录。用完自己删。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            // 不用 uuid::new_id()，因为测试里要能一眼认出是哪个测试留下的
            let p = std::env::temp_dir().join(format!(
                "kivai-paths-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        /// 在里面建一个文件，返回它的绝对路径
        fn file(&self, rel: &str, body: &str) -> PathBuf {
            let p = self.0.join(rel);
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(&p, body).unwrap();
            p
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 正常的两种写法（相对、绝对）都要能用。
    ///
    /// 这条是**真机形态**的基线：如果它挂了，说明是 `\\?\` 前缀没对齐，而不是
    /// 白名单太严——两者症状一样，但一个要改 canonicalize、一个要改判定。
    #[test]
    fn relative_and_absolute_paths_inside_are_allowed() {
        let tmp = TempDir::new("inside");
        let f = tmp.file("sub/a.txt", "内容");
        let ws = Workspace::new(&tmp.0).unwrap();

        // 相对
        assert_eq!(ws.resolve("sub/a.txt").unwrap(), std::fs::canonicalize(&f).unwrap());
        // 绝对
        assert_eq!(
            ws.resolve(&f.to_string_lossy()).unwrap(),
            std::fs::canonicalize(&f).unwrap()
        );
        // 根自己
        assert!(ws.resolve(".").is_ok());
        // 大小写不同（Windows 上这是同一个文件）
        assert!(ws.resolve("SUB/A.TXT").is_ok(), "Windows 上大小写不该影响判定");
    }

    /// `..` 逃逸：工作目录的上级、上上级，都必须被拒。
    ///
    /// 不 canonicalize 的实现在这条上会**全部放行**——字符串里看不出任何问题。
    #[test]
    fn dotdot_escape_is_rejected() {
        let tmp = TempDir::new("dotdot");
        tmp.dir("inner");
        let ws = Workspace::new(&tmp.0.join("inner")).unwrap();

        for raw in [
            "..",
            "../",
            "..\\",
            "../inner/../../",
            "sub/../../..",
        ] {
            assert!(
                ws.resolve(raw).is_err(),
                "「{raw}」逃出了工作目录，必须被拒"
            );
        }
    }

    /// 前缀相似的目录：`E:\ab` 和 `E:\abc` 是**两个**目录，不是父子。
    ///
    /// 拿字符串 `starts_with` 比前缀的实现会在这里把 `abc` 放进来。用
    /// `Path::starts_with`（按整段比）就不会。
    #[test]
    fn sibling_with_a_shared_prefix_is_rejected() {
        let tmp = TempDir::new("prefix");
        let ws_dir = tmp.dir("ab");
        let sibling = tmp.dir("abc");
        std::fs::write(sibling.join("secret.txt"), "不该被读到").unwrap();
        let ws = Workspace::new(&ws_dir).unwrap();

        assert!(ws.resolve(".").is_ok(), "工作目录自己要看得到");
        assert!(
            ws.resolve(&sibling.join("secret.txt").to_string_lossy()).is_err(),
            "ab 和 abc 是两个目录，abc 里的东西必须被拒"
        );
    }

    /// 符号链接 / junction 指到工作目录外面时必须被拒。
    ///
    /// `canonicalize` 会跟着链接走，所以链接指向哪里，判定就以哪里为准——这正是
    /// 我们要的：白名单管的是**真实位置**，不是路径字符串。
    ///
    /// Windows 上建目录链接需要权限（开发者模式或管理员）。建不出来就跳过，
    /// 并**打印一句说明**——静默跳过会让人以为「这个场景已经验过了」。
    #[test]
    fn symlink_escape_is_rejected() {
        let tmp = TempDir::new("link");
        let ws_dir = tmp.dir("ws");
        let outside = tmp.dir("outside");
        std::fs::write(outside.join("secret.txt"), "不该被读到").unwrap();

        let link = ws_dir.join("link-out");
        if create_dir_link(&outside, &link).is_err() {
            eprintln!(
                "⏭  跳过 symlink_escape_is_rejected：建不出目录链接（Windows 上需要开发者模式或管理员）。\
                 这条要在真机上手工验一次。"
            );
            return;
        }

        let ws = Workspace::new(&ws_dir).unwrap();
        // 从链接里看，`link-out/secret.txt` 名字上完全在工作目录内
        assert!(
            ws.resolve("link-out/secret.txt").is_err(),
            "链接指向工作目录之外，必须被拒（canonicalize 之后才发现得了）"
        );
        // 而链接自己（指向外面的目录）也一样
        assert!(ws.resolve("link-out").is_err());
    }

    /// 不存在的路径要报一句人话，而不是把 `canonicalize` 的原始错误甩出来。
    #[test]
    fn missing_path_gives_a_readable_error() {
        let tmp = TempDir::new("missing");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = ws.resolve("没有这个文件.txt").unwrap_err().to_string();
        assert!(e.contains("没有这个文件.txt"), "错误里要带上用户给的那个名字：{e}");
        assert!(!e.contains("os error"), "不要漏出系统错误码：{e}");
    }

    /// 空路径要有一句明确的提示。
    #[test]
    fn empty_path_is_rejected_clearly() {
        let tmp = TempDir::new("empty");
        let ws = Workspace::new(&tmp.0).unwrap();
        assert!(ws.resolve("").is_err());
        assert!(ws.resolve("   ").is_err());
    }

    /// 工作目录本身不存在时要报错，**不能自动建**。
    ///
    /// 自动建的后果：用户填错一个路径，AI 对着一个空目录一本正经地总结，
    /// 而用户以为自己指的是别的地方。
    #[test]
    fn nonexistent_workspace_is_an_error_not_a_new_dir() {
        let tmp = TempDir::new("nows");
        let missing = tmp.0.join("没建过");
        assert!(Workspace::new(&missing).is_err());
        assert!(!missing.exists(), "不该顺手把它建出来");
    }

    /// 指到一个文件（而不是目录）上要报错。
    #[test]
    fn workspace_pointing_at_a_file_is_rejected() {
        let tmp = TempDir::new("filews");
        let f = tmp.file("a.txt", "x");
        assert!(Workspace::new(&f).is_err());
    }

    /// 界面上的路径不该带 `\\?\` 前缀——那是 canonicalize 的实现细节。
    #[test]
    fn display_strips_the_verbatim_prefix() {
        #[cfg(windows)]
        {
            assert_eq!(display(Path::new(r"\\?\E:\workspace\demo")), r"E:\workspace\demo");
            assert_eq!(display(Path::new(r"\\?\UNC\srv\share\x")), r"\\srv\share\x");
        }
        // 本来就没有前缀的路径要原样返回
        assert_eq!(display(Path::new("relative/x")), "relative/x");
    }

    /// 真机上 `canonicalize` 出来的根**一定**带 `\\?\`。这里把它显式断言出来，
    /// 是为了让「为什么比前缀前两边都要 canonicalize」这件事在代码里留个证据。
    #[cfg(windows)]
    #[test]
    fn canonicalized_root_really_has_the_verbatim_prefix() {
        let tmp = TempDir::new("verbatim");
        let ws = Workspace::new(&tmp.0).unwrap();
        let root = ws.root().to_string_lossy().to_string();
        assert!(
            root.starts_with(r"\\?\"),
            "Windows 上 canonicalize 的结果该带扩展长度前缀，实际：{root}"
        );
        // 而它**还是**能被正确判定（说明两边都走上了同一条路）
        assert!(ws.resolve(".").is_ok());
    }

    /// 写工具的目标**还不存在**是最常见的情形：能解析出来的必须是
    /// 「父目录 + 最后一段原样的文件名」。
    #[test]
    fn a_new_file_inside_resolves_to_its_parent_plus_the_name() {
        let tmp = TempDir::new("newfile");
        let sub = tmp.dir("sub");
        let real_sub = std::fs::canonicalize(&sub).unwrap();
        let ws = Workspace::new(&tmp.0).unwrap();

        // 相对路径
        assert_eq!(ws.resolve_for_write("sub/新的.txt").unwrap(), real_sub.join("新的.txt"));
        // 绝对路径
        assert_eq!(
            ws.resolve_for_write(&sub.join("新的.txt").to_string_lossy()).unwrap(),
            real_sub.join("新的.txt")
        );
        // 根下面直接建一个
        assert_eq!(
            ws.resolve_for_write("a.txt").unwrap(),
            ws.root().join("a.txt")
        );
        // `./` 开头、以及绕一圈又回到原地的写法，指的仍然是工作目录里的那个位置
        assert_eq!(ws.resolve_for_write("./a.txt").unwrap(), ws.root().join("a.txt"));
        assert_eq!(
            ws.resolve_for_write("sub/../新的.txt").unwrap(),
            ws.root().join("新的.txt")
        );
        // 大小写不同的写法是同一个位置（文件名按用户给的写法保留）
        let p = ws.resolve_for_write("SUB/新的.TXT").unwrap();
        assert_eq!(p.parent().unwrap(), real_sub);
        assert_eq!(p.file_name().unwrap().to_string_lossy(), "新的.TXT");
    }

    /// 已经存在的文件也要能解析（B2 的覆盖场景走的就是这一条分支）。
    #[test]
    fn an_existing_file_also_resolves_for_write() {
        let tmp = TempDir::new("existing");
        let f = tmp.file("a.txt", "旧内容");
        let ws = Workspace::new(&tmp.0).unwrap();
        assert_eq!(
            ws.resolve_for_write("a.txt").unwrap(),
            std::fs::canonicalize(&f).unwrap()
        );
    }

    /// 中间那一层不存在要**点名**说清是哪一层，而不是丢一句「找不到路径」。
    ///
    /// 报的必须是「我不能替你建目录」——本版不建目录，和 `Workspace::new` 不自动建
    /// 工作目录是同一条规矩。
    #[test]
    fn a_missing_parent_directory_is_refused_and_named() {
        let tmp = TempDir::new("nodir");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = ws.resolve_for_write("没有这层/x.txt").unwrap_err().to_string();
        assert!(matches!(
            ws.resolve_for_write("没有这层/x.txt"),
            Err(PathError::Bad { .. })
        ));
        assert!(e.contains("没有这层"), "要点名是哪一层不存在：{e}");
        assert!(e.contains("建目录"), "要说清为什么不给写：{e}");
        assert!(!e.contains("os error"), "不要漏出系统错误码：{e}");
        // 而且**什么也没建出来**
        assert!(!tmp.0.join("没有这层").exists(), "判定这一步不许动文件系统");
    }

    /// 全局扩展目录里允许一次缺多级：`ExtensionTool/<id>/extension.json` 是 `/et`
    /// 的正常写法。放宽只在这个根里面——同一个 Workspace 的普通子目录照样要拒。
    #[test]
    fn the_extensions_root_allows_missing_package_folders() {
        let tmp = TempDir::new("extroot");
        let user = tmp.dir("user");
        let ext = std::fs::canonicalize(tmp.dir("user/extensions")).unwrap();
        let ws = Workspace::new(&user).unwrap().with_extensions_root(&ext);
        assert_eq!(ws.extensions_root(), Some(ext.as_path()));

        let target = ext.join("ExtensionTool").join("demo").join("extension.json");
        let got = ws
            .resolve_for_write(&target.to_string_lossy())
            .expect("扩展目录里允许缺多级");
        assert_eq!(got, target);
        assert!(!target.exists(), "判定这一步不许真的去建");

        // 不在扩展根里的多级缺失仍然按原来的规矩拒掉。
        let elsewhere = user.join("普通").join("深").join("x.txt");
        assert!(matches!(
            ws.resolve_for_write(&elsewhere.to_string_lossy()),
            Err(PathError::Bad { .. })
        ));

        // 根外面的路径仍然判 Outside，扩展根没有把整台电脑放开。
        let outside = tmp.dir("outside").join("ExtensionTool/demo/extension.json");
        assert!(matches!(
            ws.resolve_for_write(&outside.to_string_lossy()),
            Err(PathError::Outside { .. })
        ));
    }

    /// 写这条路同样拦得住 `..` 逃逸——这是加写权限之后最要紧的一条。
    ///
    /// 报的是 `Outside` 而不是 `Bad`，因为 `join` 在 Windows 上是**字符串级**地折 `..`
    /// （见模块文档）：拼出来的已经是一条真实存在的「外面」的路径，所以判定抓得住。
    /// 段数比目录还深的（一路 `..` 走出去）会被折到盘根，照样是外面。
    #[test]
    fn dotdot_escape_is_refused_for_writes_too() {
        let tmp = TempDir::new("wdotdot");
        tmp.dir("sub");
        let ws = Workspace::new(&tmp.0).unwrap();

        for raw in [
            "../在外面.txt",
            "sub/../../../../在外面.txt",
            // 比目录层级还深的 `..`：折完落在盘根上
            "../../../../../../../../../../在外面.txt",
        ] {
            assert!(
                matches!(ws.resolve_for_write(raw), Err(PathError::Outside { .. })),
                "「{raw}」逃出了工作目录，必须判成 Outside"
            );
        }

        // 绝对路径指到外面也一样
        let outside = tmp.0.parent().unwrap().join("kivai-paths-别处.txt");
        assert!(matches!(
            ws.resolve_for_write(&outside.to_string_lossy()),
            Err(PathError::Outside { .. })
        ));
        assert!(!outside.exists(), "判定这一步不许真的去写");
    }

    /// 前缀相似的目录在写这条路上同样不能混（`E:\ab` vs `E:\abc`）。
    #[test]
    fn a_sibling_with_a_shared_prefix_is_refused_for_writes_too() {
        let tmp = TempDir::new("wprefix");
        let ws_dir = tmp.dir("ab");
        let sibling = tmp.dir("abc");
        let ws = Workspace::new(&ws_dir).unwrap();

        assert!(ws.resolve_for_write("新.txt").is_ok());
        assert!(
            matches!(
                ws.resolve_for_write(&sibling.join("新.txt").to_string_lossy()),
                Err(PathError::Outside { .. })
            ),
            "ab 和 abc 是两个目录，往 abc 里写必须被拒"
        );
    }

    /// 链接指到工作目录外面时，**往链接里写**也必须被拒。
    ///
    /// 只读那边拒了不算数：写这条路是另一个函数、另一段代码。名字上完全在
    /// 工作目录内（`link-out/新.txt`），只有 canonicalize 过的父目录才揭得穿。
    #[test]
    fn writing_through_a_link_that_points_outside_is_refused() {
        let tmp = TempDir::new("wlink");
        let ws_dir = tmp.dir("ws");
        let outside = tmp.dir("outside");

        let link = ws_dir.join("link-out");
        if create_dir_link(&outside, &link).is_err() {
            eprintln!(
                "⏭  跳过 writing_through_a_link_that_points_outside_is_refused：\
                 建不出目录链接（Windows 上需要开发者模式或管理员）。这条要在真机上手工验一次。"
            );
            return;
        }

        let ws = Workspace::new(&ws_dir).unwrap();
        assert!(matches!(
            ws.resolve_for_write("link-out/新.txt"),
            Err(PathError::Outside { .. })
        ));
    }

    /// 目标是个**目录**时，解析照样成功——「是不是文件」不归这里管。
    ///
    /// 这条是有意钉住职责边界的：路径层只管在不在范围内，工具层才判「能不能写」。
    /// 要是哪天有人把两者混在一起判，这条会红，提醒他把判据留在工具层一处。
    #[test]
    fn a_directory_resolves_for_write_and_is_left_to_the_tool_layer() {
        let tmp = TempDir::new("dirwrite");
        let sub = tmp.dir("sub");
        let ws = Workspace::new(&tmp.0).unwrap();
        assert_eq!(
            ws.resolve_for_write("sub").unwrap(),
            std::fs::canonicalize(&sub).unwrap()
        );
    }

    /// 额外根 + 精确文件：读、写、创建、兄弟文件被拒，一条测试走完。
    #[test]
    fn extra_roots_and_exact_files_widen_the_scope() {
        let tmp = TempDir::new("scope");
        let ws_dir = tmp.dir("ws");
        let repo = tmp.dir("repo");
        let script = tmp.file("repo/mcp/wechat/server.py", "print(1)");
        let data = tmp.dir("data");
        let mcp = tmp.file("data/mcp.json", "{}");
        let sibling = tmp.file("data/other.txt", "不该被读到");

        let ws = Workspace::new(&ws_dir)
            .unwrap()
            .with_tool_scope(&[repo.clone()], Some(&mcp));

        // 额外根被规范化、能读能写
        assert_eq!(ws.extra_roots(), &[std::fs::canonicalize(&repo).unwrap()]);
        assert_eq!(
            ws.resolve(&script.to_string_lossy()).unwrap(),
            std::fs::canonicalize(&script).unwrap()
        );
        assert!(ws
            .resolve_for_write(&repo.join("新文件.txt").to_string_lossy())
            .is_ok());
        assert!(ws.looks_inside(&repo), "额外根里的 .lnk 也必须被当成 AI 写得进去");

        // 精确文件：已有的能读能覆盖
        assert!(ws.resolve(&mcp.to_string_lossy()).is_ok());
        assert!(ws
            .resolve_for_write(&mcp.to_string_lossy())
            .is_ok());
        assert_eq!(
            ws.mcp_config(),
            Some(
                std::fs::canonicalize(&data)
                    .unwrap()
                    .join("mcp.json")
                    .as_path()
            )
        );

        // 同目录的兄弟文件仍被拒（只放行精确的那一个）
        assert!(matches!(
            ws.resolve(&sibling.to_string_lossy()),
            Err(PathError::Outside { .. })
        ));
        assert!(matches!(
            ws.resolve_for_write(&sibling.to_string_lossy()),
            Err(PathError::Outside { .. })
        ));

        // 额外根里的 `..` 逃逸照旧拦得住
        let escape = repo.join("..").join("outside.txt");
        assert!(matches!(
            ws.resolve_for_write(&escape.to_string_lossy()),
            Err(PathError::Outside { .. })
        ));
    }

    /// 没有 `with_tool_scope` 时，行为必须和加宽之前完全一样。
    #[test]
    fn a_plain_workspace_does_not_gain_any_scope() {
        let tmp = TempDir::new("noscope");
        let ws_dir = tmp.dir("ws");
        let outside = tmp.file("outside/a.txt", "x");
        let ws = Workspace::new(&ws_dir).unwrap();

        assert!(ws.extra_roots().is_empty());
        assert!(ws.mcp_config().is_none());
        assert!(matches!(
            ws.resolve(&outside.to_string_lossy()),
            Err(PathError::Outside { .. })
        ));
    }

    /// 嵌套的额外根只留外面那个；主根自己/主根里面的根直接跳过。
    #[test]
    fn nested_extra_roots_collapse_to_the_outer_one() {
        let tmp = TempDir::new("nested");
        let ws_dir = tmp.dir("ws");
        let repo = tmp.dir("repo");
        let inner = tmp.dir("repo/mcp/wechat");
        let inside_ws = tmp.dir("ws/src");
        let data = tmp.dir("data");
        let mcp = data.join("mcp.json");

        let ws = Workspace::new(&ws_dir).unwrap().with_tool_scope(
            &[inner, repo.clone(), inside_ws],
            Some(&mcp),
        );
        assert_eq!(ws.extra_roots(), &[std::fs::canonicalize(&repo).unwrap()]);
    }

    /// 精确文件的父目录都不存在时不放行（不替用户建目录）。
    #[test]
    fn an_exact_file_with_a_missing_parent_is_not_added() {
        let tmp = TempDir::new("noparent");
        let ws_dir = tmp.dir("ws");
        let data = tmp.dir("data");
        let missing = data.join("没有这层").join("mcp.json");

        let ws = Workspace::new(&ws_dir)
            .unwrap()
            .with_tool_scope(&[], Some(&missing));
        assert!(ws.mcp_config().is_none());
        assert!(matches!(
            ws.resolve_for_write(&missing.to_string_lossy()),
            Err(PathError::Bad { .. } | PathError::Outside { .. })
        ));
    }

    /// 内置 MCP 插件关着时，`mcp.json` 完全不进作用域（里面有密钥和启动命令）。
    #[test]
    fn without_the_mcp_plugin_the_config_file_is_not_in_scope() {
        let tmp = TempDir::new("nomcp");
        let ws_dir = tmp.dir("ws");
        let data = tmp.dir("data");
        let mcp = data.join("mcp.json");
        std::fs::write(&mcp, r#"{ "mcpServers": {} }"#).unwrap();

        let ws = Workspace::new(&ws_dir)
            .unwrap()
            .with_tool_scope(&[], None);

        assert!(ws.mcp_config().is_none());
        assert!(
            matches!(
                ws.resolve(&mcp.to_string_lossy()),
                Err(PathError::Outside { .. })
            ),
            "mcp.json 不应该落进允许范围"
        );
    }

    /// 写扩展包之前必须读过 `kivai_extension_doc`：没读就拒，读一次就放行，
    /// 下一轮用同一个会话标记也放行。普通文件不受这条硬闸影响。
    #[test]
    fn extension_writes_need_a_doc_read_first() {
        let tmp = TempDir::new("extension-docs-gate");
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ws = Workspace::new(&tmp.0)
            .unwrap()
            .with_extension_docs_read(flag.clone());
        let pkg = ws.root().join("ExtensionTool").join("demo").join("extension.json");

        let err = ws.guard_extension_write(&pkg).unwrap_err();
        assert!(
            matches!(err, PathError::ExtensionDocsUnread { .. }),
            "没读文档就该拦下：{err:?}"
        );
        assert!(
            err.message().contains("kivai_extension_doc"),
            "报错要告诉它读哪个工具：{err}"
        );

        // 普通工作目录文件不归这条管。
        assert!(ws.guard_extension_write(&ws.root().join("notes.md")).is_ok());

        // 读过一次，这个会话就放行；下一轮的 Workspace 拿同一个标记也放行。
        ws.mark_extension_docs_read();
        assert!(ws.guard_extension_write(&pkg).is_ok());
        let next = Workspace::new(&tmp.0)
            .unwrap()
            .with_extension_docs_read(flag);
        assert!(next.guard_extension_write(&pkg).is_ok());
    }

    /// 深度AI 关着时，根下的扩展包落点不许写；普通文件和别处的同名目录不受影响。
    ///
    /// 「别处」这条边界很重要：`src-tauri/builtin/ExtensionTool` 是开元扩展的源码，
    /// 它只是名字像，不是自建扩展的落点（发现逻辑也只扫根下那一层）。
    #[test]
    fn extension_packages_are_refused_only_when_authoring_is_off() {
        let tmp = TempDir::new("extension-authoring");
        let ws = Workspace::new(&tmp.0).unwrap();
        assert!(ws.extension_authoring_allowed(), "默认允许写扩展包");

        let pkg = ws.root().join("ExtensionTool").join("demo").join("extension.json");
        assert!(ws.guard_extension_write(&pkg).is_ok());

        let off = ws.clone().allow_extension_authoring(false);
        assert!(!off.extension_authoring_allowed());
        for raw in [
            "ExtensionTool/demo/extension.json",
            "ExtensionPlugin/demo/extension.json",
            "extensiontool/demo/ui/index.html", // 大小写不敏感
        ] {
            let path = off.root().join(raw);
            let err = off.guard_extension_write(&path).unwrap_err();
            assert!(
                matches!(err, PathError::ExtensionOff { .. }),
                "{raw} 该按「深度AI 关着」拒掉：{err:?}"
            );
            assert!(err.message().contains("深度AI"), "报错要指到深度AI：{err}");
        }

        // 只是名字像：开元扩展的源码目录不是自建扩展的落点。
        let nested = off
            .root()
            .join("src-tauri")
            .join("builtin")
            .join("ExtensionTool")
            .join("demo");
        assert!(off.guard_extension_write(&nested).is_ok());
        // 普通文件更不受影响。
        assert!(off.guard_extension_write(&off.root().join("README.md")).is_ok());
    }

    /// 精确文件的比较是「同一个文件」，不是「字符串看起来像」。
    #[test]
    fn same_path_handles_missing_files_and_case() {
        let tmp = TempDir::new("same");
        let data = tmp.dir("data");
        let a = data.join("mcp.json");
        let b = data.join("MCP.JSON");
        assert!(same_path(&a, &b), "Windows 上大小写不同是同一个文件");
        assert!(!same_path(&a, &data.join("other.json")));
        assert!(
            same_path(&a, &data.join("..").join("data").join("mcp.json")),
            "绕一圈回到原地的写法指的仍是同一个文件"
        );
    }

    /// 只有完全权限能读到/写到工作目录之外；仅可查看和默认权限都还是老边界。
    ///
    /// 这条钉的是**三档共用一个判据**：路径层只看 `PermissionMode`，不按工具、
    /// 不按 `Risk` 各判一套。默认权限下越界仍然被拒——那是这次改动里最不能
    /// 悄悄放宽的一条。
    /// 公共文档：**能读，不能写**，三档都一样。
    ///
    /// 这是 2026-11-05 用户定的「公共文档默认只读」：模型要能读扩展格式说明，
    /// 但不能改自己读到的规则。完全权限也不能——那不是权限档的问题。
    #[test]
    fn readonly_roots_are_readable_but_never_writable() {
        let tmp = TempDir::new("docs-ro");
        let ws_dir = tmp.dir("ws");
        let docs = tmp.dir("docs");
        let existing = tmp.file("docs/extension-format.md", "# 格式");
        let new_file = docs.join("new.md");
        let ws = Workspace::new(&ws_dir)
            .unwrap()
            .with_readonly_roots(&[docs.clone()]);

        assert!(ws.extra_roots().is_empty(), "只读根不是可写额外根");
        assert_eq!(
            ws.readonly_roots(),
            &[std::fs::canonicalize(&docs).unwrap()]
        );

        for mode in [
            PermissionMode::ReadOnly,
            PermissionMode::Default,
            PermissionMode::Full,
        ] {
            assert_eq!(
                ws.resolve_scoped(&existing.to_string_lossy(), mode).unwrap(),
                std::fs::canonicalize(&existing).unwrap(),
                "{mode:?} 下公共文档必须能读"
            );
            assert!(
                matches!(
                    ws.resolve_for_write_scoped(&existing.to_string_lossy(), mode),
                    Err(PathError::ReadOnly { .. })
                ),
                "{mode:?} 下公共文档不能改"
            );
            assert!(
                matches!(
                    ws.resolve_for_write_scoped(&new_file.to_string_lossy(), mode),
                    Err(PathError::ReadOnly { .. })
                ),
                "{mode:?} 下不能在公共文档里新建文件"
            );
        }
    }

    #[test]
    fn scoped_resolvers_only_allow_outside_paths_in_full_mode() {
        let root = TempDir::new("scoped-root");
        let outside = TempDir::new("scoped-outside");
        let existing = outside.file("a.txt", "内容");
        let new_file = outside.0.join("new.txt");
        let ws = Workspace::new(&root.0).unwrap();

        for mode in [PermissionMode::ReadOnly, PermissionMode::Default] {
            assert!(
                ws.resolve_scoped(&existing.to_string_lossy(), mode).is_err(),
                "{mode:?} 下读到工作目录之外必须被拒"
            );
            assert!(
                ws.resolve_for_write_scoped(&new_file.to_string_lossy(), mode)
                    .is_err(),
                "{mode:?} 下写到工作目录之外必须被拒"
            );
        }

        assert_eq!(
            ws.resolve_scoped(&existing.to_string_lossy(), PermissionMode::Full)
                .unwrap(),
            std::fs::canonicalize(&existing).unwrap()
        );
        assert_eq!(
            ws.resolve_for_write_scoped(&new_file.to_string_lossy(), PermissionMode::Full)
                .unwrap(),
            std::fs::canonicalize(&outside.0).unwrap().join("new.txt"),
            "完全权限下父目录已存在的新文件应当能解析出来"
        );
    }

    /// 完全权限只去掉「包含判定」，**不**去掉路径本身的约束。
    ///
    /// 多层缺失目录、读一个不存在的路径，仍然要失败：这两件事跟权限无关，
    /// 是「这条路径根本说不清指的是什么」。放宽了它们，工具会拿一个猜出来的
    /// 路径去写，备份和确认框显示的也会是另一个东西。
    #[test]
    fn full_mode_still_rejects_paths_it_cannot_resolve() {
        let root = TempDir::new("scoped-strict");
        let outside = TempDir::new("scoped-strict-out");
        let ws = Workspace::new(&root.0).unwrap();

        let too_deep = outside.0.join("a").join("b").join("c.txt");
        assert!(
            ws.resolve_for_write_scoped(&too_deep.to_string_lossy(), PermissionMode::Full)
                .is_err(),
            "缺少多层父目录时不许替用户建"
        );

        let missing = outside.0.join("missing.txt");
        assert!(
            ws.resolve_scoped(&missing.to_string_lossy(), PermissionMode::Full)
                .is_err(),
            "只读解析要求路径已经存在"
        );
    }

    /// 建一个目录链接（Windows 上用 junction，不需要管理员权限，但要经过 cmd）。
    /// 非 Windows 直接用 symlink。
    fn create_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()?;
            if !out.status.success() {
                return Err(std::io::Error::other(format!(
                    "mklink 失败：{}",
                    String::from_utf8_lossy(&out.stderr)
                )));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(target, link)
        }
    }
}
