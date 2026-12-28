//! `kivai_launch_app` —— 按**名字**启动开始菜单里的一个程序。
//!
//! ## 它和 `kivai_open` 是两件事
//!
//! `kivai_open` 打开的是**用户工作目录里的文件**（用那个文件的默认程序），它挡着
//! 一切可执行的东西（`BLOCKED_EXT`）。这个工具走的是另一条路：启动**系统里已经存在
//! 的程序**，而且给出去的不是路径、是名字。
//!
//! 两条路的共同点是「弹一个窗口给用户，模型什么也没看到」——所以这里的返回文本和
//! `opener` 一样，要写明「这一步没有把内容给我看到」。
//!
//! ## 名字可以给，路径不行
//!
//! 名字是**拿去查名单**的（[`launch::resolve`]），查到什么由 [`ToolCtx::apps`] 说了算
//! ——而那份名单是 Kivai 自己扫开始菜单扫出来的绝对路径（见 [`launch`] 模块文档：
//! 裸名字交给系统解析会走工作目录和 PATH，那条路是通的、不能留）。
//!
//! 所以这里对「看着像路径的名字」单独拒一次，而不是让它掉进「找不到」里：模型给了
//! 路径的时候，它想干的事和这个工具能干的事根本不是一件，而一句「找不到」会把它引到
//! 「那我换个名字再试试」上去——用户会看着它一遍遍试。
//!
//! ## 不用确认（2026-10-17 用户放行的一类）
//!
//! 用户 2026-10-17 把「打开应用」整类从确认里拿了出来：启动开始菜单里的成品应用
//! **不再弹框**。它仍然是 `Risk::Execute`，但 `needs_confirmation()` 是 `false`。
//!
//! 放行的只是「**要不要问**」，不是「**能启动什么**」：只认开始菜单的名字、拒绝路径、
//! 拒绝命令解释器和脚本——这三条一条都没动。少了它们，这个工具就会变成一条不问就能
//! 执行任意程序的路，`kivai_run_command` 的确认也就白设了。

use super::opener::shell_open;
use super::{Risk, Tool, ToolCtx, arg_str};
use crate::deep::launch::{self, App};
use crate::deep::paths::display;
use crate::deep::policy::ToolFailure;
use serde_json::{Value, json};

pub struct LaunchApp;

/// 「能启动的是这些…」那句里最多列几个名字。
///
/// 开始菜单能有一两百个快捷方式，全列出来的话那句话比整个回答还长，而模型要做的
/// 只是从那里面挑一个。列不下的时候**明说还有多少个**——不说明的话它以为自己看到了
/// 全部，于是找不到想要的就去猜别的（猜出来的每一个还是要被拒）。
const LIST_NAMES: usize = 40;

impl LaunchApp {
    /// 把模型给的名字解析成一个应用；解析不了就带着**理由**拒绝。
    ///
    /// `run()` 调它。解析用的是调用方扫好的 [`ToolCtx::apps`]——模型给名字，
    /// 路径由 Kivai 自己算（理由见模块文档），不交给系统去猜。
    fn pick<'c>(args: &Value, ctx: &'c ToolCtx<'_>) -> Result<&'c App, ToolFailure> {
        let raw = arg_str(args, "name")?;

        if launch::looks_like_a_path(&raw) {
            return Err(ToolFailure::denied(format!(
                "「{raw}」看着像个路径。这个工具只认**名字**（和开始菜单里那个快捷方式一样\
                 的名字），给路径不行。要打开工作目录里的文件，用 kivai_open。"
            )));
        }

        // 名单里本来就不该有这些（扫的时候就滤掉了），所以对一个**不在名单里**的名字
        // 说「找不到」也是「对」的——但那样答不对题：用户要的就是 cmd，回答得说清
        // 「这一类我不启动」，不然他会以为是自己名字写错了。
        if launch::is_forbidden(&raw) {
            return Err(ToolFailure::denied(format!(
                "「{raw}」是命令解释器 / 脚本那一类，我不启动它——启动它就等于把「跑命令」\
                 这件事从后门放进来了。要看文件内容用 kivai_read_file。"
            )));
        }

        match launch::resolve(ctx.apps, &raw) {
            Some(app) => Ok(app),
            // **`Failed` 而不是 `Denied`**：换个名字（照着下面那份名单换）是能成的，
            // 所以这是一次「改参数再试」而不是「此路不通」。
            None => Err(ToolFailure::failed(format!(
                "没找到叫「{raw}」的程序。{}",
                what_i_can_launch(ctx.apps)
            ))),
        }
    }
}

/// 「我能启动的是这些…」——列不出来的时候也要说清是哪种列不出来。
fn what_i_can_launch(apps: &[App]) -> String {
    if apps.is_empty() {
        return "现在一个能启动的都没有：Kivai 只从你的「开始菜单」里找，那儿没有\
                能用的快捷方式（或者深度AI 还没设工作目录，见工具说明）。"
            .to_string();
    }

    let mut names: Vec<&str> = apps.iter().take(LIST_NAMES).map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    let mut s = format!("我能启动的是这些：{}。", names.join("、"));
    if apps.len() > LIST_NAMES {
        s.push_str(&format!(
            "（一共 {} 个，这里只列了前面 {} 个。）",
            apps.len(),
            LIST_NAMES
        ));
    }
    s.push_str("名字要和上面写的一样（大小写无所谓）。");
    s
}

#[async_trait::async_trait]
impl Tool for LaunchApp {
    fn name(&self) -> &'static str {
        "kivai_launch_app"
    }

    fn group(&self) -> Option<&str> {
        Some("apps")
    }

    fn group_label(&self) -> Option<&str> {
        Some("应用与文件打开")
    }

    fn description(&self) -> &'static str {
        "启动用户电脑上**开始菜单里已有的**程序（弹窗给用户看）。\
         只能给**名字**（开始菜单快捷方式的名字），给路径或启动参数都会被拒；\
         名字对不上时会列出能启动的。\
         ⚠️ 这不会把程序内容给我看到，也控制不了打开的窗口。\
         启动**不走确认**；被拒只有两种原因：名字是路径，或那是命令解释器/脚本\
         （cmd / PowerShell / 批处理），一律不许启动，也**别换个名字硬试**——\
         按理由说，或换一个名字。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "开始菜单里的程序**名字**（如「记事本」「画图」）；\
                                   不要给路径或参数。"
                }
            },
            "required": ["name"]
        })
    }

    /// 2026-10-17 用户定的：打开成品应用这一类直接放行，不弹确认框。
    ///
    /// 它仍然是 `Execute`（下面那一档）——免确认不等于「不做事」，也不等于放宽
    /// 「能启动什么」：路径 / 命令宿主那两道限制在 [`LaunchApp::pick`] 里，一道都没少。
    fn needs_confirmation(&self) -> bool {
        false
    }

    fn risk(&self) -> Risk {
        // 不写磁盘，是让这台电脑跑起一个程序来——所以是 `Execute` 不是 `Write`。
        Risk::Execute
    }

    async fn run(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let app = Self::pick(args, ctx)?;
        let name = app.name.clone();
        let location = display(&app.path);
        let for_spawn = app.path.clone();

        tokio::task::spawn_blocking(move || shell_open(&for_spawn))
            .await
            .map_err(|e| ToolFailure::failed(format!("启动时出错：{e}")))?
            .map_err(ToolFailure::failed)?;

        Ok(format!(
            "已经让系统启动「{name}」了（{location}），用户那边的屏幕上应该打开了这个程序。\n\
             ⚠️ 这一步**没有**把它的任何内容给我看到，我也不知道它打开之后是什么样子、\
             点几下会怎样。要文件内容的话用 kivai_read_file。"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::paths::Workspace;
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "kivai-launcher-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 一份名单（照 `launch::App` 的形状拼，不用真去扫开始菜单）。
    fn apps() -> Vec<App> {
        vec![
            App {
                name: "画图".into(),
                path: PathBuf::from(r"C:\Start\附件\画图.lnk"),
            },
            App {
                name: "记事本".into(),
                path: PathBuf::from(r"C:\Start\记事本.lnk"),
            },
        ]
    }

    fn ctx_of<'a>(
        ws: &'a Workspace,
        apps: &'a [App],
        cancel: CancellationToken,
    ) -> ToolCtx<'a> {
        ToolCtx {
            workspace: Some(ws),
            mode: crate::permission::PermissionMode::Default,
            cancel,
            // 这个工具不备份，空路径只是「不涉及」——不是 fail-closed 的那一处
            // （fail-closed 的是 `apps`：给了空名单，它就什么也启动不了）。
            backup_dir: std::path::Path::new(""),
            apps,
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
        }
        
    }

    /// **启动不再问用户**，但名字仍然要解析成一个真实的应用。
    ///
    /// 2026-10-17 用户把这一类放行了；这条测试钉的是「放行没有顺手放宽能启动什么」：
    /// 解析出来的仍然是开始菜单里那一条绝对路径，不是模型给的字符串。
    #[tokio::test]
    async fn launching_needs_no_confirmation_and_resolves_a_real_app() {
        let tmp = TempDir::new("ask");
        let ws = Workspace::new(&tmp.0).unwrap();
        let list = apps();
        let ctx = ctx_of(&ws, &list, CancellationToken::new());

        assert!(!LaunchApp.needs_confirmation(), "启动成品应用已经放行");

        let picked = LaunchApp::pick(&json!({ "name": "记事本" }), &ctx).unwrap();
        assert_eq!(display(&picked.path), r"C:\Start\记事本.lnk");
    }

    /// 名字对不上时是 `Failed`（换个名字能成），而且**把能启动的列出来**。
    #[tokio::test]
    async fn an_unknown_name_fails_and_lists_what_is_available() {
        let tmp = TempDir::new("unknown");
        let ws = Workspace::new(&tmp.0).unwrap();
        let list = apps();
        let ctx = ctx_of(&ws, &list, CancellationToken::new());

        let e = LaunchApp::pick(&json!({ "name": "计算器" }), &ctx)
            .expect_err("名单里没有它");
        assert!(matches!(e, ToolFailure::Failed(_)), "换名字能成，所以是失败：{e:?}");
        assert!(e.message().contains("计算器"), "{}", e.message());
        assert!(e.message().contains("记事本"), "得把能启动的列出来：{}", e.message());
        assert!(e.message().contains("画图"), "{}", e.message());
    }

    /// 空名单 = 什么也启动不了（fail-closed 的那一处）。
    #[tokio::test]
    async fn an_empty_list_launches_nothing() {
        let tmp = TempDir::new("empty");
        let ws = Workspace::new(&tmp.0).unwrap();
        let ctx = ctx_of(&ws, &[], CancellationToken::new());

        let e = LaunchApp::pick(&json!({ "name": "记事本" }), &ctx)
            .expect_err("名单是空的，什么都启动不了");
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
        assert!(
            e.message().contains("一个能启动的都没有"),
            "得说清是「没得启动」而不是「名字打错了」：{}",
            e.message()
        );
    }

    /// **给路径一律拒**，而且理由是「这里只认名字」，不是「找不到」。
    #[tokio::test]
    async fn a_path_is_refused_as_a_path() {
        let tmp = TempDir::new("path");
        let ws = Workspace::new(&tmp.0).unwrap();
        let list = apps();
        let ctx = ctx_of(&ws, &list, CancellationToken::new());

        for name in [
            r"C:\Windows\System32\notepad.exe",
            r"..\记事本",
            "附件/画图",
        ] {
            let e = LaunchApp::pick(&json!({ "name": name }), &ctx)
                .expect_err("路径不该被当成名字");
            assert!(matches!(e, ToolFailure::Denied(_)), "{name}：{e:?}");
            assert!(
                e.message().contains("只认") && e.message().contains("名字"),
                "要说明这是「只认名字」：{}",
                e.message()
            );
        }
    }

    /// 解释器 / 脚本那一类**单独拒**，理由是「我不做这个」。
    ///
    /// 说成「找不到」是不对的：用户要的就是 cmd，而 cmd 明明在开始菜单里
    /// （扫的时候被滤掉了）——答「找不到」会让他以为是自己名字写错了。
    #[tokio::test]
    async fn interpreters_are_refused_as_interpreters() {
        let tmp = TempDir::new("interp");
        let ws = Workspace::new(&tmp.0).unwrap();
        let list = apps();
        let ctx = ctx_of(&ws, &list, CancellationToken::new());

        for name in ["cmd", "PowerShell", "wscript.lnk", "命令提示符"] {
            let e = LaunchApp::pick(&json!({ "name": name }), &ctx)
                .expect_err("这一类不给启动");
            assert!(matches!(e, ToolFailure::Denied(_)), "{name}：{e:?}");
            assert!(
                e.message().contains("不启动"),
                "得说清是「我不启动它」：{}",
                e.message()
            );
            assert!(
                !e.message().contains("没找到"),
                "这不是「找不到」，别答错题：{}",
                e.message()
            );
        }
    }

    /// **拒绝路径上绝不能走到启动那一步。**
    ///
    /// 这一条数的是「有没有真的去调系统」——上面每个 `pick` 用例都是拒绝路径，
    /// 所以它们一个都不该弹出窗口来。这里显式钉一次 `run`：给个坏名字，
    /// `run` 必须在调 `shell_open` **之前**就失败。
    #[tokio::test]
    async fn a_refused_name_never_reaches_the_system() {
        let tmp = TempDir::new("norun");
        let ws = Workspace::new(&tmp.0).unwrap();
        let ctx = ctx_of(&ws, &[], CancellationToken::new());

        let e = LaunchApp
            .run(&json!({ "name": "记事本" }), &ctx)
            .await
            .expect_err("名单是空的，什么都启动不了");
        assert!(matches!(e, ToolFailure::Failed(_)), "{e:?}");
    }

    /// 参数缺了 / 类型不对，给的是一句人话（不是 panic、也不是空消息）。
    #[tokio::test]
    async fn a_missing_argument_is_a_readable_error() {
        let tmp = TempDir::new("noarg");
        let ws = Workspace::new(&tmp.0).unwrap();
        let list = apps();
        let ctx = ctx_of(&ws, &list, CancellationToken::new());

        let e = LaunchApp::pick(&json!({}), &ctx)
            .expect_err("没给名字");
        assert!(e.message().contains("name"), "{}", e.message());
    }

    /// 说明里必须写清三件事：只认名字、得是开始菜单里的、**看不到内容**。
    ///
    /// 最后一条是 `opener` 那边同样的教训：不说的话模型会调一次
    /// `kivai_launch_app`，然后煞有介事地总结「程序打开了，里面是…」。
    #[test]
    fn the_description_says_what_it_cannot_do() {
        let d = LaunchApp.description();
        assert!(d.contains("名字"), "{d}");
        assert!(d.contains("开始菜单"), "{d}");
        assert!(d.contains("看不到") || d.contains("不会把"), "{d}");
        assert!(d.contains("路径"), "{d}");
    }
}
