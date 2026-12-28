//! `kivai_write_file` —— 在允许范围里**新建**一个文本文件，或者**覆盖**一个已有的。
//!
//! ## 这是本版唯一会动用户东西的工具
//!
//! 所以它比谁都啰嗦，每一道规矩都写在这儿：
//!
//! 1. **先给用户看，再落盘。** `ask()` 和 `run()` 共用 [`WriteFile::target_of`]——
//!    弹窗里显示的路径和内容，和真正写下去的是**同一份计算**。分开算的话，两者可以
//!    对不上，而「用户看着 A 点了确认、写下去的是 B」这种事在界面上完全看不出来。
//! 2. **新建和覆盖是两档，覆盖那一档会先把旧内容摆给用户看**（开头
//!    [`limits::OVERWRITE_PEEK`]），而且**只覆盖看得懂的文本文件**：二进制、
//!    非 UTF-8、超过 [`limits::BACKUP_BYTES`] 的一律拒（`Denied`，不是失败）。
//!    理由见 `limits::BACKUP_BYTES` 上那两条——一句话是「看不见的东西谈不上确认」。
//! 3. **覆盖之前一定先备份，备份失败就拒绝这次写。** 备份落在 Kivai 自己的数据目录
//!    里（`ctx.backup_dir`），不在用户的工程目录里拉屎。**这一步没有任何例外**：
//!    `ask()` 当时看到的是「新建」也照样在 `run()` 里重判一次——确认框和落盘之间
//!    隔着用户思考的几秒钟，那中间文件可能被别的程序建出来，而那条路上没有任何
//!    备份（见 [`WriteFile::run`] 里那段）。
//! 4. **不建目录。** 中间任何一段不存在就拒，和 `Workspace::new` 不自动建工作目录
//!    是同一条规矩（理由见 [`crate::deep::paths::Workspace::resolve_for_write`]）。
//!    唯一的例外是**全局扩展目录**（`/et` / `/ep` 的落点）：那里允许一次缺多级，
//!    由 [`WriteFile::run`] 替模型建出来。
//! 5. **写盘走临时文件 + `rename`。** 直接 `fs::write` 写到一半失败（盘满、进程被杀）
//!    会留下一个**半截文件**，而它的名字看起来就是「写好了的那个」。
//! 6. **上限 [`limits::WRITE_BYTES`]。** 超了就明说写不了、让它分几次写，**不静默截断**
//!    ——截断的话用户确认的是 A、落盘的是 A 的前半段，而那正是这条闸门存在的意义。
//!
//! ## 为什么要等用户点那一下
//!
//! 因为写文件是**不可逆**的：路径白名单能保证「只在自己家里动」，但保证不了
//! 「动的是用户想要的那个」。模型看错一个文件名、把 `报告.md` 写成 `报告2.md`，
//! 白名单一个字都拦不住。所以最后那一下必须是人点的。

use super::fs_common;
use super::{
    ConfirmationPolicy, Risk, Tool, ToolCtx, ToolLimits, arg_str, arg_text, human_size, limits,
};
use crate::deep::confirm::{Ask, AskKind, AutoScope, Gate, GrantKey, RoundGrant};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use crate::workspace::PathError;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct WriteFile;

/// 一次写入的目标：把「要写什么、写到哪、那儿现在是什么」一次算清。
///
/// 存在的意义就是**只有一份**（见模块文档第 1 条）。字段都是私有的，外面只能通过
/// [`WriteFile::target_of`] 拿——没人能绕过去另拼一个目标。
///
/// `state` **每次算都是新的一次观察**，不是缓存：`ask()` 和 `run()` 各调一次
/// `target_of`，两次之间隔着用户思考的几秒钟，磁盘上什么都有可能变。所以这里存的
/// 是「算的那一刻看到的样子」，落盘之前一定要重看一遍（见 [`WriteFile::run`]）。
struct Target {
    /// 要写进去的完整内容
    content: String,
    /// 目标文件的**绝对路径**（父目录已 canonicalize 过）
    path: PathBuf,
    /// 这个路径**现在**是什么样子
    state: TargetState,
}

/// 目标路径现在的样子。
///
/// 只有两档，因为**第三种可能全被拒了**（是目录 / 是二进制 / 太大 / 不是 UTF-8）：
/// 那几种情形下这个工具没有任何能做的事，所以它们是 `target_of` 的错误，
/// 不是这里的一个变体——摆一个「反正都要报错」的变体，只会让下面每个 `match`
/// 多一条永远走不到的分支。
enum TargetState {
    /// 还不存在——新建
    New,
    /// 已经存在，而且是**能让你看清的文本文件**——可以覆盖
    Exists {
        /// 给用户看的开头一段（超长会带一句「还有多少没显示」，见 [`peek`]）
        head: String,
        /// 完整大小
        size: u64,
        /// 完整行数
        lines: usize,
        /// 完整旧正文。确认框只要开头一段（`head`），但落盘之后要拿它算 diff；
        /// 大小已经被 `read_existing` 封在 8 MB 以内。
        old_text: String,
    },
}

impl WriteFile {
    /// 解析这次写入的目标。`ask()` 和 `run()` 都走这一处。
    fn target_of(args: &Value, ctx: &ToolCtx<'_>) -> Result<Target, ToolFailure> {
        let raw = arg_str(args, "path")?;
        let content = arg_text(args, "content")?;

        // 上限检查放在**解析路径之前**：内容超了的时候，用户该听到的是「太大了」，
        // 不是「路径在工作目录之外」——后者会把它引到「换个路径再试」上去，
        // 而那个方向是错的。
        if content.len() > limits::WRITE_BYTES {
            return Err(ToolFailure::failed(format!(
                "要写的内容有 {}，一次最多写 {}。把内容分成几次写，或者先写个开头。",
                human_size(content.len() as u64),
                human_size(limits::WRITE_BYTES as u64),
            )));
        }

        // 路径判定在这里，且**只在这里**：越界是 `Denied`（压根没执行），
        // 中间目录不存在是 `Failed`（真的去看了、没看成）。
        let path = match ctx.ws()?.resolve_for_write_scoped(&raw, ctx.mode) {
            Ok(path) => path,
            Err(PathError::Bad { raw, reason }) => {
                // 上级目录不存在时，把最近的现有目录列出来：模型下一轮就能照着
                // 改路径，不用先单独调一次 kivai_list_dir 再回来猜。
                let mut message = format!("找不到「{raw}」：{reason}。");
                if let Some(hint) = fs_common::dir_hint(ctx, &raw) {
                    message.push_str(&hint);
                }
                return Err(ToolFailure::failed(message));
            }
            Err(err) => return Err(err.into()),
        };
        let state = Self::inspect(&path)?;
        // 配置文件的守卫在**弹框之前**：用户不该对着一个注定被拒的框点允许。
        // 放在 `inspect` 之后，是为了让「目标是个目录 / 二进制」这类更具体的错误
        // 先报出来，而不是被守卫的「读不了旧配置」盖住。
        fs_common::guard_config_write(ctx, &path, &content)?;
        Ok(Target {
            content,
            path,
            state,
        })
    }

    /// 目标现在是什么样子（新建 / 可覆盖的文本文件），以及**能不能覆盖**。
    ///
    /// 这一次观察同时供两边用：弹窗里那份旧内容（[`TargetState::Exists::head`]）
    /// 和落盘时「要不要备份」的判断。两处不共用的话，会出现「框里说这是新建、
    /// 落盘时却盖掉了一个文件」——而且那次覆盖悄悄没有备份。
    fn inspect(path: &Path) -> Result<TargetState, ToolFailure> {
        if path.is_dir() {
            return Err(ToolFailure::failed(format!(
                "「{}」是一个目录，不是文件。要看它里面有什么请用 kivai_list_dir。",
                display(path)
            )));
        }
        if !path.exists() {
            return Ok(TargetState::New);
        }

        // ── 从这儿开始是覆盖那一档。三道「看不见就不许动」的检查在 `read_existing` 里 ──
        let existing = fs_common::read_existing(path)?;
        let head = fs_common::peek(&existing.text);
        let lines = existing.text.lines().count();
        Ok(TargetState::Exists {
            head,
            size: existing.size,
            lines,
            old_text: existing.text,
        })
    }

    /// 已经算好的目标 → 确认框。`gate` 和 `ask` 共用，两处说法不会分家。
    fn ask_of(t: Target) -> Ask {
        let path = display(&t.path);
        let new_size = human_size(t.content.len() as u64);
        let new_lines = t.content.lines().count();

        let (summary, existing, kind) = match &t.state {
            TargetState::New => (
                format!("新建文件：{path}（{new_size}，{new_lines} 行）"),
                None,
                AskKind::Create,
            ),
            TargetState::Exists {
                size, lines, head, ..
            } => (
                // 大小和行数**两个都报，旧的在前**：用户最需要的是「现在这份多大」，
                // 那是他判断「这次改动是不是大动作」的依据。只报新的大小，一个
                // 30 行的文件被换成 800 行他也看不出差别。
                format!(
                    "覆盖已有文件：{path}\n\
                     它现在是 {}、{lines} 行；写进去的会是 {new_size}、{new_lines} 行。\n\
                     旧内容会先备份一份（放在 Kivai 自己的数据目录里，不动你的工作目录）。",
                    human_size(*size),
                ),
                Some(head.clone()),
                AskKind::Overwrite,
            ),
        };

        Ask {
            summary,
            preview: t.content,
            existing,
            kind,
            // 覆盖和精确替换（`kivai_edit_file`）共用 `files` 这个范围：用户点一次
            // 「本轮都允许所有文件改动」，这一轮里这两类都不再逐个问。新建不经过
            // 确认框，所以 `Create` 这一档只是 `ask()` 还描述得出它，不在 grant 上
            // 单独占一格——三档合并成一次授权，用户 2026-10-21 选的。
            grant: Some(RoundGrant {
                key: GrantKey::Scope("files".to_string()),
                label: "本轮都允许所有文件改动",
            }),
            // 写文件**不给**「总是允许」：跨轮持久放行只给 MCP 工具（见 `Ask::persist`）。
            persist: None,
            // 覆盖和改写归同一档「改文件」。新建不经过这里，也不占一档。
            scope: Some(AutoScope::KivaiWrite),
        }
    }
}

#[async_trait::async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "kivai_write_file"
    }

    fn description(&self) -> &'static str {
        fs_common::file_scope_clause!(
            "写一个文本文件，内容是你给的这一整份：不存在就新建，已存在就**整份覆盖**\
             （没有追加，也不能只改几行）。\
             **新建不弹确认框**，直接写；**覆盖会弹**——框里是路径、全部新内容，还有文件\
             **现在**的开头一段。用户拒绝就这一轮不要重试，也不要说自己写好了。\
             覆盖和 kivai_edit_file 共用「本轮都允许所有文件改动」。",
            "mcp.json 的 permissions.allow 不许工具改，要用户手动编辑。\
             覆盖前**自动备份**，备份失败不写。只对**看得懂的文本文件**开放：二进制、\
             非 UTF-8、超过 8 MB 一律被拒（告诉用户自己处理）；中间目录不存在也拒，\
             只有全局扩展目录会自动建。一次最多写 64 KB。只改一段用 kivai_edit_file。"
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要写的文件（相对工作目录或绝对路径）。上级目录必须\
                                   已存在（全局扩展目录除外，写扩展包时会自动建）。"
                },
                "content": {
                    "type": "string",
                    "description": "完整内容，整份写入；空串表示清空。最多 64 KB。"
                }
            },
            "required": ["path", "content"]
        })
    }

    fn needs_confirmation(&self) -> bool {
        true
    }

    fn risk(&self) -> Risk {
        Risk::Write
    }

    fn mutates_files(&self) -> bool {
        true
    }

    /// 新建文件直接放行，覆盖才问——所以是 `PerCall`，不是 `Always`。
    fn confirmation(&self) -> ConfirmationPolicy {
        ConfirmationPolicy::PerCall
    }

    fn limits(&self) -> ToolLimits {
        ToolLimits {
            // 和确认框能完整显示的上限是同一个数，见 `limits::WRITE_BYTES`。
            max_input_bytes: Some(limits::WRITE_BYTES),
            ..ToolLimits::default()
        }
    }

    /// 这一次要不要问：**新建不问，覆盖问。**
    ///
    /// 用户 2026-10-21 把新建放行了：新文件不存在，写下去不会盖掉任何已有内容，
    /// 所以它不进入确认框。覆盖仍然要问——那是唯一会让人丢掉东西的一档。
    ///
    /// 判据和 `ask()` 用的是**同一次** [`WriteFile::target_of`]：不会出现「gate
    /// 说不问、落盘却没先备份」那种分家（`run()` 里还会按当时的磁盘再判一次）。
    fn gate(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
        let t = Self::target_of(args, ctx)?;
        match &t.state {
            TargetState::New => Ok(Gate::Pass),
            TargetState::Exists { .. } => Ok(Gate::Ask(Self::ask_of(t))),
        }
    }

    /// 摆给用户看的：绝对路径 + 完整内容；覆盖的话，**再加上那个文件现在是什么样**。
    ///
    /// 「能不能覆盖」在这里也判一次，而且**在弹框之前**：摆出一个「要不要写」的框、
    /// 用户点了允许之后再告诉他「不给写」，比一开始就说清楚差得多。`run()` 里那次
    /// 不是重复——确认框和落盘之间隔着用户思考的几秒钟，这中间文件可能被别的程序
    /// 建出来、删掉、或者长大到不许覆盖的体量。
    fn ask(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
        Ok(Self::ask_of(Self::target_of(args, ctx)?))
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let t = Self::target_of(args, ctx)?;

        // 全局扩展目录是唯一「替模型建目录」的地方：`/et` / `/ep` 写
        // `ExtensionTool/<id>/extension.json` 时那两级本来就不存在。别的目录仍然
        // 由 `resolve_for_write` 拒掉（第 4 条规矩）。
        if ctx.ws()?.in_extensions_root(&t.path)
            && let Some(dir) = t.path.parent()
        {
            std::fs::create_dir_all(dir).map_err(|e| {
                ToolFailure::failed(format!(
                    "建扩展包目录「{}」失败：{}",
                    display(dir),
                    crate::deep::paths::describe_io(&e)
                ))
            })?;
        }

        // ── 备份这一步，**只看当下的磁盘** ──
        //
        // 不认 `ask()` 当时看到的是「新建」：确认框和落盘之间隔着用户思考的几秒，
        // 那中间文件可能被别的程序建出来（或模型自己在同一轮里先写过一次）。
        // 只要**此刻**它存在，就一定有东西会被盖掉，那就一定要备份。
        //
        // 反过来的情形（框里说覆盖、此刻文件已经没了）不用特别处理：没有旧东西
        // 可盖，`write_atomically` 就是一次普通的新建，备份也省了。
        let backup = match &t.state {
            TargetState::New => None,
            TargetState::Exists { .. } => {
                Some(fs_common::backup(&t.path, ctx.backup_dir)?)
            }
        };

        // 这里没有取消检查点：一次最多 64 KB，写盘是毫秒级的事，插检查点只是摆设
        // （对比 `fs_read` —— 那边能读 8 MB，必须能中途停）。
        fs_common::write_atomically(&t.path, &t.content)?;
        // 文件被我们写过了：之前读到的正文不再是「没变」。
        ctx.invalidate_read(&t.path);

        // 给人看的 diff：新建时旧的一侧是 `/dev/null`，覆盖时是刚才读到的那一份。
        let old_text = match &t.state {
            TargetState::New => None,
            TargetState::Exists { old_text, .. } => Some(old_text.as_str()),
        };
        fs_common::record_diff(ctx, &t.path, old_text, Some(&t.content));

        let path = display(&t.path);
        let head = format!(
            "{}：{path}\n大小：{}　行数：{}",
            if backup.is_some() {
                "文件已经覆盖"
            } else {
                "文件已经新建"
            },
            human_size(t.content.len() as u64),
            t.content.lines().count(),
        );
        Ok(match backup {
            // 备份的绝对路径要给出来：用户想去把它拿回来时，得有个地方可去。
            //
            // 「这一步没有把内容给我看到」照 `opener.rs` 的写法明说：模型拿到一个
            // 路径很容易顺口说「我看到了里面的内容是……」，而它一个字节都没读过。
            Some(b) => format!(
                "{head}\n旧内容备份在：{}\n\
                 ⚠️ 备份这一步**没有**把文件内容给我看到（我只复制了它）。\
                 写回执已经是结论；后面不依赖文件内容时不用重读，\
                 要抽查就用 kivai_grep 搜关键词，不要凭记忆复述。",
                display(&b)
            ),
            None => format!(
                "{head}\n\
                 （用户在你写之前看过这份内容，也点了允许。写回执已经是结论；\
                 后面不依赖文件内容时不用重读。）"
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::confirm::{AlwaysAllow, AlwaysDeny, Confirmer};
    use crate::deep::paths::Workspace;
    use crate::deep::policy;
    use tokio_util::sync::CancellationToken;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-write-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            p
        }
        fn file(&self, rel: &str, body: &str) -> PathBuf {
            let p = self.0.join(rel);
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(&p, body).unwrap();
            p
        }
        /// 备份目录。**在工作目录外面**（同级的一个兄弟目录）。
        ///
        /// 真实的应用里它更远（`%APPDATA%\com.kivai\app\backups\`），但这里要的只是
        /// 「不在工作目录里」这一点成立——放进工作目录的话，
        /// `no_leftover_temp_file_after_a_successful_write` 那条「工作目录里只该有
        /// 一个文件」就永远立不住了，而那正是能发现「备份落错地方」的断言。
        fn backups(&self) -> PathBuf {
            let name = self
                .0
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            self.0.with_file_name(format!("{name}-backups"))
        }
        /// 备份目录里现在有哪些文件（按名字排序，方便对断言）。
        fn backup_files(&self) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(self.backups())
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default();
            v.sort();
            v
        }
        /// 直接把备份目录**弄成一个建不出来的东西**（在它该在的位置放一个同名文件）,
        /// 用来测「备份失败就不许写」。
        fn break_backups(&self) {
            std::fs::write(self.backups(), "我占着这个位置").unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_dir_all(self.backups());
            // `break_backups` 放的是一个文件，`remove_dir_all` 删不掉它
            let _ = std::fs::remove_file(self.backups());
        }
    }

    /// 这里没有 `ctx_of` 这种缩写：本模块的测试**全部**要过确认关卡，所以直接走
    /// `policy::confirm` + 工具本体那条真路（和 agent 循环里一样的顺序）。
    /// 单测里省掉关卡的话，「拒绝了不会写」这件事就没被验过。
    ///
    /// 收 `&TempDir` 是为了拿到备份目录（见上面 `backups`）；`ws` 单独收，因为
    /// 有几个用例的工作目录不是临时目录本身（比如越界那条用的是里面的子目录）。
    async fn write_with(
        tmp: &TempDir,
        ws: &Workspace,
        args: Value,
        asker: &dyn Confirmer,
    ) -> Result<String, ToolFailure> {
        // 先绑成一个变量：直接写 `&tmp.backups()` 的话，那个临时的 `PathBuf` 在
        // `let ctx` 这一行结束时就析构了，而 `ctx` 还要活到下面两行（E0716）。
        let backups = tmp.backups();
        let ctx = ToolCtx {
            workspace: Some(ws),
            mode: crate::permission::PermissionMode::Default,
            cancel: CancellationToken::new(),
            backup_dir: &backups,
            // 写文件和启动应用是两件事：这条路上没有能启动的东西（fail-closed）。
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
        policy::confirm(&WriteFile, &args, &ctx, asker).await?;
        WriteFile.run(&args, &ctx).await
    }

    /// 同上，但只走到「摆给用户看的那一步」（`ask`）——用来检查框里有什么。
    fn ask_with(tmp: &TempDir, ws: &Workspace, args: &Value) -> Result<Ask, ToolFailure> {
        let backups = tmp.backups();
        let ctx = ToolCtx {
            workspace: Some(ws),
            mode: crate::permission::PermissionMode::Default,
            cancel: CancellationToken::new(),
            backup_dir: &backups,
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
        WriteFile.ask(args, &ctx)
    }

    /// 用户允许之后，内容**一字不差**地落盘。
    ///
    /// 「允许」这个方向必须测：只测「拒绝时不写」的话，那条路本来就不可能写出东西。
    #[tokio::test]
    async fn an_allowed_write_lands_byte_for_byte() {
        let tmp = TempDir::new("ok");
        let ws = Workspace::new(&tmp.0).unwrap();
        // 行首行尾的空白、空行、结尾没有换行——都必须是内容的一部分
        let body = "第一行\n\n   缩进两格的第二行\n末尾不带换行";
        let out = write_with(
            &tmp,
            &ws,
            json!({ "path": "新的.txt", "content": body }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        let got = std::fs::read_to_string(tmp.0.join("新的.txt")).unwrap();
        assert_eq!(got, body, "落盘的内容必须和给出的一模一样");
        assert!(out.contains("新的.txt"), "{out}");
    }

    /// **弹窗里看到的，就是会落盘的那份。**
    ///
    /// 这条是这道闸门的地基：`ask()` 给的 `preview` 和 `run()` 写下去的内容若不是
    /// 同一份，「用户看着 A 点了允许、写下去的是 B」是可能的，而且在界面上完全看
    /// 不出来。所以这里把两者直接对上。
    #[tokio::test]
    async fn what_the_dialog_showed_is_exactly_what_gets_written() {
        let tmp = TempDir::new("preview");
        let ws = Workspace::new(&tmp.0).unwrap();
        let args = json!({ "path": "sub/看板.md", "content": "# 看板\n\n- 一件\n- 两件\n" });
        tmp.dir("sub");

        let brief = ask_with(&tmp, &ws, &args).unwrap();

        // 框里必须给绝对路径，而且要说是「新建」
        assert!(brief.summary.contains("新建"), "{}", brief.summary);
        assert!(
            brief
                .summary
                .contains(&display(&tmp.0.canonicalize().unwrap())),
            "要给绝对路径，用户得能在资源管理器里对上：{}",
            brief.summary
        );
        assert_eq!(brief.kind, AskKind::Create);
        assert!(brief.existing.is_none(), "新建的时候没有「旧内容」这回事");

        let _ = write_with(&tmp, &ws, args.clone(), &AlwaysAllow).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.0.join("sub/看板.md")).unwrap(),
            brief.preview,
            "弹窗里的内容必须逐字节等于落盘的那份"
        );
    }

    /// **新建不经过确认框：一个「谁问都拒」的确认者照样能建出文件。**
    ///
    /// 这是 2026-10-21 放宽后的核心：新建不盖掉任何东西，所以 `gate` 直接
    /// `Pass`。用一个一律拒绝的确认者来测，比数调用次数更能说明「连问都没问」——
    /// 真问了的话 `confirm` 会把它拒掉，文件根本不会出现。
    #[tokio::test]
    async fn a_new_file_is_written_without_asking() {
        let tmp = TempDir::new("new-no-ask");
        let ws = Workspace::new(&tmp.0).unwrap();
        write_with(
            &tmp,
            &ws,
            json!({ "path": "新的.txt", "content": "新建的内容" }),
            &AlwaysDeny,
        )
        .await
        .expect("新建不该被确认关卡拦住");

        assert_eq!(
            std::fs::read_to_string(tmp.0.join("新的.txt")).unwrap(),
            "新建的内容"
        );
        assert!(tmp.backup_files().is_empty(), "新建没有旧东西可备份");
    }

    /// **用户没允许 → 文件一个字都没改。**（覆盖那一档）
    ///
    /// 和上面那条新建的拒绝分开写：两条路上「没允许」发生的时机不同，而覆盖这条
    /// 多一个环节——拒绝时必须连**备份**都没做（一次没批准的写不该在磁盘上留下
    /// 任何痕迹，备份文件也算痕迹）。
    #[tokio::test]
    async fn a_denied_overwrite_changes_nothing_and_backs_up_nothing() {
        let tmp = TempDir::new("deny-over");
        tmp.file("a.txt", "原来的内容");
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "content": "新内容" }),
            &AlwaysDeny,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.0.join("a.txt")).unwrap(),
            "原来的内容",
            "拒绝了却改了文件"
        );
        assert!(
            tmp.backup_files().is_empty(),
            "拒绝了却留下了备份——那是没批准的写留下的痕迹：{:?}",
            tmp.backup_files()
        );
    }

    /// **覆盖：旧内容先备份，备份的路径要在回话里给出来。**
    ///
    /// 备份是这个功能唯一的退路，所以它得真的存在、真的和旧内容一个字不差，
    /// 而且模型得拿到它的路径——用户问「我刚才那份呢」，它才有话可答。
    #[tokio::test]
    async fn an_overwrite_backs_up_the_old_content_first() {
        let tmp = TempDir::new("over");
        let old = "旧的第一行\n旧的第二行\n";
        tmp.file("a.txt", old);
        let ws = Workspace::new(&tmp.0).unwrap();

        let out = write_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "content": "新的内容\n" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.0.join("a.txt")).unwrap(),
            "新的内容\n",
            "覆盖之后文件里该是新的内容"
        );

        let files = tmp.backup_files();
        assert_eq!(files.len(), 1, "该有且只有一份备份：{files:?}");
        // 名字里要有原文件名（用户一眼看得出那是哪个文件的旧版本）
        assert!(files[0].contains("a.txt"), "{files:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.backups().join(&files[0])).unwrap(),
            old,
            "备份的内容必须和旧内容一字不差"
        );
        // 回话里要给绝对路径，而且要明说「我没有看到内容」
        assert!(out.contains("文件已经覆盖"), "{out}");
        assert!(
            out.contains(&display(&tmp.backups().canonicalize().unwrap())),
            "备份路径得是绝对的：{out}"
        );
        assert!(out.contains("没有"), "得说清这一步没读内容：{out}");
    }

    /// **同一秒里覆盖同一个文件两次，两份备份都要在。**
    ///
    /// 名字撞上就互相盖掉的话，第一次备份等于白做——而那正好是用户最需要它的时刻
    /// （他改错了、想回到**上一步**）。
    #[tokio::test]
    async fn two_overwrites_in_the_same_second_keep_two_backups() {
        let tmp = TempDir::new("twice");
        tmp.file("a.txt", "第一版");
        let ws = Workspace::new(&tmp.0).unwrap();

        write_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "content": "第二版" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();
        write_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "content": "第三版" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        let files = tmp.backup_files();
        assert_eq!(files.len(), 2, "两份备份都得留着：{files:?}");
        let mut bodies: Vec<String> = files
            .iter()
            .map(|f| std::fs::read_to_string(tmp.backups().join(f)).unwrap())
            .collect();
        bodies.sort();
        assert_eq!(bodies, vec!["第一版".to_string(), "第二版".to_string()]);
    }

    /// **备份失败 → 拒绝这次写，旧文件一个字节都不动。**
    ///
    /// 这是「备份失败就不许写」那条规矩的落点。造法是让备份目录的位置上躺着一个
    /// **同名文件**（`create_dir_all` 会因此失败），比改权限稳，也不用管当前是不是
    /// 管理员。
    #[tokio::test]
    async fn a_failed_backup_refuses_the_overwrite() {
        let tmp = TempDir::new("nobackup");
        tmp.file("a.txt", "原来的内容");
        tmp.break_backups();
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "content": "新内容" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();

        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("备份"), "得说清是备份没成：{}", e.message());
        assert_eq!(
            std::fs::read_to_string(tmp.0.join("a.txt")).unwrap(),
            "原来的内容",
            "备份没成却把文件改了——那正是这条规矩要防的事"
        );
        // 用户已经在框里看到「旧内容会先备份一份」了，所以这一句也必须是「没成」
        assert!(tmp.backup_files().is_empty());
    }

    /// **框里说「新建」，落盘那一刻文件已经有了 → 照样备份。**
    ///
    /// 这条堵的是确认框和落盘之间那道缝（用户可能盯着框想了十秒，这中间别的程序
    /// 写了那个文件；同一轮里模型自己先写过一次也一样）。见 [`WriteFile::run`]
    /// 那段说明：`run()` 只认**当下的磁盘**，不认 `ask()` 当时看到了什么。
    #[tokio::test]
    async fn a_file_that_appears_after_the_dialog_is_still_backed_up() {
        let tmp = TempDir::new("toctou");
        let ws = Workspace::new(&tmp.0).unwrap();

        // ① 先走一遍「摆框」：这时候盘上没有这个文件，框里会写「新建」
        let brief = ask_with(
            &tmp,
            &ws,
            &json!({ "path": "a.txt", "content": "我的内容" }),
        )
        .unwrap();
        assert_eq!(brief.kind, AskKind::Create, "{}", brief.summary);

        // ② 用户还在看框的时候，文件出现了（别的程序、或者模型上一轮写的）
        tmp.file("a.txt", "它是后来才出现的");

        // ③ 用户点了允许 → 落盘。这一步必须发现「有东西要被我盖掉」，先备份
        let out = write_with(
            &tmp,
            &ws,
            json!({ "path": "a.txt", "content": "我的内容" }),
            &AlwaysAllow,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.0.join("a.txt")).unwrap(),
            "我的内容"
        );
        let files = tmp.backup_files();
        assert_eq!(files.len(), 1, "文件是后来出现的，但它同样会被盖掉：{files:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.backups().join(&files[0])).unwrap(),
            "它是后来才出现的"
        );
        assert!(out.contains("文件已经覆盖"), "{out}");
    }

    /// **覆盖：框里该有旧内容（开头那一段），分类是「覆盖」，而且和修改共用 `files`。**
    ///
    /// 分类字段是闸门的一部分，不是给人看的标签；grant 的 key 则是
    /// 「一次点击放行哪一类」的唯一判据——覆盖和精确替换必须共用同一个 key。
    #[tokio::test]
    async fn an_overwrite_shows_the_old_opening_and_shares_the_files_grant() {
        let tmp = TempDir::new("peek");
        tmp.file("a.txt", "旧的一行\n旧的二行\n");
        let ws = Workspace::new(&tmp.0).unwrap();

        let brief = ask_with(&tmp, &ws, &json!({ "path": "a.txt", "content": "新" })).unwrap();
        assert_eq!(brief.kind, AskKind::Overwrite);
        assert!(
            brief.summary.contains("覆盖"),
            "得说清这次是覆盖：{}",
            brief.summary
        );
        assert!(
            brief.summary.contains("旧"),
            "得说清旧的会备份：{}",
            brief.summary
        );
        let old = brief.existing.expect("覆盖时必须把旧内容摆出来");
        assert!(old.contains("旧的一行"), "旧内容读进来的是这个：{old}");
        assert_eq!(brief.preview, "新", "新的那份还是照旧");
        let grant = brief.grant.expect("覆盖要给「本轮都允许」");
        assert_eq!(grant.key, GrantKey::Scope("files".into()));
        assert_eq!(grant.label, "本轮都允许所有文件改动");
        assert!(brief.persist.is_none(), "写文件不给「总是允许」");
    }

    /// **旧文件太长 → 只给开头，而且明说还有多少没显示。**
    ///
    /// 不明说，用户会以为文件就这么长，然后对着一个看着眼熟的片段点下去。
    #[tokio::test]
    async fn a_long_old_file_is_peeked_and_says_what_is_left_out() {
        let tmp = TempDir::new("longold");
        let body = format!("{}\n尾巴\n", "一二三四五六七八九十".repeat(1000));
        tmp.file("a.txt", &body);
        let ws = Workspace::new(&tmp.0).unwrap();

        let brief = ask_with(&tmp, &ws, &json!({ "path": "a.txt", "content": "新" })).unwrap();
        let old = brief.existing.unwrap();
        assert!(old.len() < body.len(), "不该把整个文件塞进框里");
        assert!(
            old.contains("只显示了开头"),
            "截了就得说：{}",
            &old[old.len().saturating_sub(60)..]
        );
        assert!(
            old.contains("一二三四"),
            "给了的这段要是真内容：{}",
            &old[..40]
        );
        // 而且不能在多字节字符中间切开（切开会是一个乱码方块，正好在最显眼处）
        assert!(
            std::str::from_utf8(old.as_bytes()).is_ok(),
            "切出来的必须是合法的 UTF-8"
        );
    }

    /// **二进制 / 非 UTF-8 的旧文件一律拒绝覆盖。**
    ///
    /// 备份救得了数据，救不了「你没看清就点了确认」——而确认框里显示不出二进制。
    #[tokio::test]
    async fn binary_files_refuse_to_be_overwritten() {
        let tmp = TempDir::new("binary");
        // 一个解不成 UTF-8 的字节串（.exe / .png / .docx 都长这样）
        tmp.file("blob.bin", "");
        std::fs::write(tmp.0.join("blob.bin"), [0xff, 0xfe, 0x00, 0x01, 0x42]).unwrap();
        let ws = Workspace::new(&tmp.0).unwrap();

        // 摆框那一步就该拒：不能让用户对着一个「要不要覆盖」的框点完允许才被告知不给写
        let e = ask_with(&tmp, &ws, &json!({ "path": "blob.bin", "content": "x" }))
            .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("文本"), "{}", e.message());

        // 真跑一遍也一样，而且**一个字节都没动**
        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "blob.bin", "content": "x" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert_eq!(
            std::fs::read(tmp.0.join("blob.bin")).unwrap(),
            vec![0xff, 0xfe, 0x00, 0x01, 0x42]
        );
        assert!(tmp.backup_files().is_empty());
    }

    /// 太大的旧文件（超过 `BACKUP_BYTES`）也拒绝覆盖，并**点名上限**。
    #[tokio::test]
    async fn a_too_big_old_file_refuses_to_be_overwritten() {
        let tmp = TempDir::new("toobig");
        let big = "x".repeat(limits::BACKUP_BYTES as usize + 1);
        tmp.file("big.txt", &big);
        let ws = Workspace::new(&tmp.0).unwrap();

        let e = ask_with(&tmp, &ws, &json!({ "path": "big.txt", "content": "x" })).unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(e.message().contains("8.0 MB"), "得说清上限：{}", e.message());
        assert_eq!(
            std::fs::read_to_string(tmp.0.join("big.txt")).unwrap().len(),
            big.len(),
            "拒绝之后旧文件必须原封不动"
        );
    }

    /// 目标是个目录 → 失败（不是拒绝），并指点去看 `kivai_list_dir`。
    #[tokio::test]
    async fn a_directory_target_points_at_list_dir() {
        let tmp = TempDir::new("dir");
        tmp.dir("sub");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "sub", "content": "x" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("kivai_list_dir"), "{}", e.message());
    }

    /// 中间目录不存在 → 失败，说人话，而且**不建目录**。
    ///
    /// 消息里不许出现 `os error`：那是给开发者看的，用户该看到的是「我不能替你建目录」。
    #[tokio::test]
    async fn a_missing_parent_is_refused_without_creating_it() {
        let tmp = TempDir::new("noparent");
        let ws = Workspace::new(&tmp.0).unwrap();
        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "没有这层/x.txt", "content": "x" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("建目录"), "{}", e.message());
        assert!(!e.message().contains("os error"), "{}", e.message());
        assert!(!tmp.0.join("没有这层").exists(), "不该顺手把目录建出来");
    }

    /// 全局扩展目录里，缺的那几级包目录由**写工具**建出来（`/et` / `/ep` 的落点）。
    ///
    /// 别处仍然不建目录——见上一条。新建文件不问确认，所以这里连 `AlwaysDeny`
    /// 也能写下去；这同时证明「建目录」不是一道新的确认关卡。
    #[tokio::test]
    async fn package_folders_under_the_extensions_root_are_created() {
        let tmp = TempDir::new("extpkg");
        let user = tmp.dir("user");
        let ext = std::fs::canonicalize(tmp.dir("user/extensions")).unwrap();
        let ws = Workspace::new(&user).unwrap().with_extensions_root(&ext);

        let target = ext.join("ExtensionTool").join("demo").join("extension.json");
        write_with(
            &tmp,
            &ws,
            json!({ "path": target.to_string_lossy(), "content": "{\"schema\":1}" }),
            &AlwaysDeny,
        )
        .await
        .expect("扩展包目录该被建出来");

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "{\"schema\":1}"
        );
    }

    /// 路径越界 → **拒绝**（压根没执行），不是失败。
    #[tokio::test]
    async fn escaping_the_workspace_is_denied() {
        let tmp = TempDir::new("escape");
        let inner = tmp.dir("inner");
        let ws = Workspace::new(&inner).unwrap();
        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "../在外面.txt", "content": "x" }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Denied(_)), "{e:?}");
        assert!(!tmp.0.join("在外面.txt").exists(), "越界却写出了文件");
    }

    /// 超过上限要**明说上限**，不能截一段写下去。
    ///
    /// 截断的后果正是这道闸门要防的那件事：用户确认的是 A，落盘的是 A 的前半段。
    #[tokio::test]
    async fn too_much_content_says_the_limit_and_writes_nothing() {
        let tmp = TempDir::new("huge");
        let ws = Workspace::new(&tmp.0).unwrap();
        let big = "x".repeat(limits::WRITE_BYTES + 1);
        let e = write_with(
            &tmp,
            &ws,
            json!({ "path": "大.txt", "content": big }),
            &AlwaysAllow,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(e.message().contains("64"), "要说清上限：{}", e.message());
        assert!(!tmp.0.join("大.txt").exists(), "不该写下去半截");
    }

    /// 空内容是**合法**的（建一个空文件），别把它当成「参数是空的」。
    #[tokio::test]
    async fn an_empty_file_is_a_legal_request() {
        let tmp = TempDir::new("empty");
        let ws = Workspace::new(&tmp.0).unwrap();
        write_with(&tmp, &ws, json!({ "path": "空的.txt", "content": "" }), &AlwaysAllow)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.0.join("空的.txt")).unwrap(),
            "",
            "该建出一个空文件"
        );
    }

    /// 写完工作目录里不该留下临时文件——`rename` 之后那个 `.kivai-…tmp` 不该还在。
    #[tokio::test]
    async fn no_leftover_temp_file_after_a_successful_write() {
        let tmp = TempDir::new("leftover");
        let ws = Workspace::new(&tmp.0).unwrap();
        write_with(&tmp, &ws, json!({ "path": "a.txt", "content": "内容" }), &AlwaysAllow)
            .await
            .unwrap();

        let names: Vec<String> = std::fs::read_dir(&tmp.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["a.txt".to_string()], "实际目录内容：{names:?}");
    }

    /// 缺参数要报得出是哪一个。小模型漏参数是常态，得让它知道自己漏了什么。
    #[tokio::test]
    async fn missing_arguments_name_themselves() {
        let tmp = TempDir::new("noarg");
        let ws = Workspace::new(&tmp.0).unwrap();
        // 少 content
        let e = ask_with(&tmp, &ws, &json!({ "path": "a.txt" })).unwrap_err();
        assert!(e.message().contains("content"), "{}", e.message());
        // 少 path
        let e = ask_with(&tmp, &ws, &json!({ "content": "x" })).unwrap_err();
        assert!(e.message().contains("path"), "{}", e.message());
        // content 类型不对
        let e = ask_with(&tmp, &ws, &json!({ "path": "a.txt", "content": 42 }))
            .unwrap_err();
        assert!(e.message().contains("content"), "{}", e.message());
    }

    /// 写工具必须说清**新建不问、覆盖要问**——模型得知道哪一步会被拦。
    ///
    /// 覆盖和备份这两条也钉在这儿：模型不知道「旧内容会自动备份」就会在用户问
    /// 「我原来那份呢」的时候答不上来，反过来它以为「覆盖很危险」又会绕开用户
    /// 真正要的那个动作。
    #[test]
    fn the_description_says_new_files_skip_confirmation_but_overwrites_do_not() {
        let d = WriteFile.description();
        assert!(WriteFile.needs_confirmation());
        assert!(d.contains("工作目录"), "得说清范围：{d}");
        assert!(d.contains("完全权限"), "完全权限下范围变了，得写清：{d}");
        assert!(d.contains("新建不弹确认框"), "得说清新建不问：{d}");
        assert!(d.contains("覆盖会弹"), "得说清覆盖要问：{d}");
        assert!(d.contains("本轮都允许所有文件改动"), "得说清那个按钮的范围：{d}");
        assert!(d.contains("备份"), "得说清覆盖前会备份：{d}");
        assert!(d.contains("二进制"), "得说清哪一类文件不给覆盖：{d}");
    }
}
