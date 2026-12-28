//! 兼容层：工具失败与确认关卡已经搬到 [`crate::tools`]。
//!
//! 深度AI 自己不再拥有这两个通用概念。这里保留原来的路径，只是为了让还在用
//! `deep::policy::ToolFailure` / `deep::policy::confirm` 的旧代码（主要是测试）
//! 继续编译；新代码应当直接用 [`crate::tools`]。

#[allow(unused_imports)]
pub use crate::tools::confirm::confirm;
pub use crate::tools::failure::ToolFailure;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Tool, ToolCtx};
    use crate::tools::confirm::{
        AlwaysAllow, AlwaysDeny, Ask, AskKind, Confirmer, Gate, GrantKey, RoundGrant,
    };
    use crate::workspace::Workspace;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 一个只读工具：关卡必须直接放行，**而且连 `ask` 都不该调**。
    struct ReadOnly {
        asked: AtomicUsize,
    }

    /// 一个「需要确认」的工具。两个计数器就是本模块最要紧的两条断言：
    /// 「弹框了吗」（`asked`）和「执行了吗」（`ran`）。
    struct NeedsConfirm {
        asked: AtomicUsize,
        ran: AtomicUsize,
    }

    /// 一个说不清自己要干什么的工具：`needs_confirmation` 是 `true`，但没实现 `ask`，
    /// 于是拿到默认实现（拒绝）。
    struct CannotDescribe;
    impl CannotDescribe {
        fn new() -> Self {
            Self
        }
    }

    /// 一个**按参数决定**要不要问的工具：名字在白名单里就不问，其余照问。
    ///
    /// 这就是 `kivai_run_command` 的形状——白名单落在 [`Tool::gate`]，
    /// 而不是 `needs_confirmation()`（后者拿不到参数）。
    struct AsksUnlessWhitelisted;

    /// 这个假工具「本轮都允许」记在什么下面。
    const CMD_GRANT: &str = "cargo";

    /// 数一下「有没有真的去问用户」。用它测「不该问的时候一次都没问」。
    struct CountingConfirmer {
        asked: AtomicUsize,
    }

    /// 「问不出去」的那种失败（前端没了、事件发不出去）。
    struct BrokenConfirmer;

    fn brief() -> Ask {
        Ask {
            summary: "新建文件：E:\\x\\新.txt（3 B，1 行）".into(),
            preview: "内容".into(),
            existing: None,
            kind: AskKind::Create,
            grant: Some(RoundGrant {
                key: GrantKey::Scope("files".into()),
                label: "本轮都允许所有文件改动",
            }),
            persist: None,
            scope: Some(crate::tools::confirm::AutoScope::KivaiWrite),
        }
    }

    #[async_trait::async_trait]
    impl Tool for ReadOnly {
        fn name(&self) -> &'static str {
            "test_read"
        }
        fn description(&self) -> &'static str {
            "测试用"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn ask(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(brief())
        }
        async fn run(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
            Ok("ok".into())
        }
    }

    #[async_trait::async_trait]
    impl Tool for NeedsConfirm {
        fn name(&self) -> &'static str {
            "test_write"
        }
        fn description(&self) -> &'static str {
            "测试用"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn needs_confirmation(&self) -> bool {
            true
        }
        fn ask(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(brief())
        }
        async fn run(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
            self.ran.fetch_add(1, Ordering::SeqCst);
            Ok("ok".into())
        }
    }

    #[async_trait::async_trait]
    impl Tool for CannotDescribe {
        fn name(&self) -> &'static str {
            "test_mystery"
        }
        fn description(&self) -> &'static str {
            "测试用"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn needs_confirmation(&self) -> bool {
            true
        }
        async fn run(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
            Ok("ok".into())
        }
    }

    #[async_trait::async_trait]
    impl Tool for AsksUnlessWhitelisted {
        fn name(&self) -> &'static str {
            "test_cmd"
        }
        fn description(&self) -> &'static str {
            "测试用"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn needs_confirmation(&self) -> bool {
            true
        }
        /// 这个**测试假工具**的白名单：只有 `cargo` 不问（与真实命令白名单无关）。
        ///
        /// 注意**一次计算**：判白名单的那个名字和摆进框里的那个名字是同一个变量。
        /// 这里拆成两次算的话，「框里写着 cargo、跑起来的是 git」就有了可能——
        /// 而那正是这个框唯一要防的事。
        fn gate(&self, args: &Value, _ctx: &ToolCtx<'_>) -> Result<Gate, ToolFailure> {
            let program = args
                .get("program")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if program == "cargo" {
                return Ok(Gate::Pass);
            }
            Ok(Gate::Ask(Ask {
                summary: format!("运行 {program}"),
                // 跑命令那一档的放行粒度是**程序名**（见 `GrantKey`）：放行 cargo
                // 不含 git。这个假工具照那个形状来，所以下面那条测试测的是真形状。
                grant: Some(RoundGrant {
                    key: GrantKey::Program(CMD_GRANT.to_string()),
                    label: "本轮都允许这个程序",
                }),
                persist: None,
                ..brief()
            }))
        }
        fn ask(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<Ask, ToolFailure> {
            unreachable!("白名单在这一层（`gate`）就判完了，`ask` 不该再被调到")
        }
        async fn run(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
            Ok("ok".into())
        }
    }

    #[async_trait::async_trait]
    impl Confirmer for CountingConfirmer {
        async fn ask(
            &self,
            _tool: &str,
            _brief: &Ask,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<bool, ToolFailure> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }
    }

    #[async_trait::async_trait]
    impl Confirmer for BrokenConfirmer {
        async fn ask(
            &self,
            _tool: &str,
            _brief: &Ask,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<bool, ToolFailure> {
            Err(ToolFailure::failed("前端连接没了"))
        }
    }

    fn workspace() -> (Workspace, std::path::PathBuf) {
        let p = std::env::temp_dir().join(format!(
            "kivai-policy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        (Workspace::new(&p).unwrap(), p)
    }

    fn ctx_of(ws: &Workspace) -> ToolCtx<'_> {
        ToolCtx::reading(ws, tokio_util::sync::CancellationToken::new())
    }

    /// 只读工具不该被关卡挡住——挡了就什么都不能用了。
    ///
    /// 顺带钉住「不该问的一次都别问」：`asked == 0` 说明它连算一下
    /// 「这次要干什么」都没做。只读工具每次都弹框的话，用户很快就会开始无脑点
    /// 允许，而那正是这道闸门失效的样子。
    #[tokio::test]
    async fn read_only_tools_pass_without_being_asked_about() {
        let (ws, dir) = workspace();
        let tool = ReadOnly {
            asked: AtomicUsize::new(0),
        };
        assert!(
            confirm(&tool, &serde_json::json!({}), &ctx_of(&ws), &AlwaysDeny)
                .await
                .is_ok()
        );
        assert_eq!(tool.asked.load(Ordering::SeqCst), 0, "只读工具不该走确认");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// **这一次**要不要问，由工具按参数说了算——白名单就落在这儿。
    ///
    /// 两条断言缺一不可：名单里的那一次**连问都不问**（`asked == 0`：不该被无谓地
    /// 打断，打断多了用户就会开始无脑点允许）；名单外的那一次照旧得他点头
    /// （`asked == 1`，且没点头就是 `Denied`）。只测前一条的话，一个「永远不问」
    /// 的实现在这里照样是绿的。
    #[tokio::test]
    async fn a_tool_can_decide_per_call_whether_to_ask() {
        let (ws, dir) = workspace();
        let tool = AsksUnlessWhitelisted;
        let asker = CountingConfirmer {
            asked: AtomicUsize::new(0),
        };

        // 名单里 → 直接放行
        assert!(
            confirm(
                &tool,
                &serde_json::json!({ "program": "cargo" }),
                &ctx_of(&ws),
                &asker
            )
            .await
            .is_ok()
        );
        assert_eq!(
            asker.asked.load(Ordering::SeqCst),
            0,
            "白名单命中的那一次不该问用户"
        );

        // 名单外 → 要问（`CountingConfirmer` 一律回「不允许」）
        let e = confirm(
            &tool,
            &serde_json::json!({ "program": "git" }),
            &ctx_of(&ws),
            &asker,
        )
        .await
        .expect_err("不在白名单里就该问，用户没允许就不能放行");
        assert!(matches!(e, ToolFailure::Denied(_)), "必须是拒绝：{e:?}");
        assert_eq!(asker.asked.load(Ordering::SeqCst), 1, "名单外的那一次必须问");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// **本模块最要紧的一条**：用户没允许，工具就**一次都没被执行**。
    ///
    /// 「拒了但还是执行了」这种事在界面上完全看不出来（回话里写的是「你没允许」，
    /// 磁盘上却多了个文件），日志里也没有痕迹。所以这里数的不是返回码，是
    /// **`run` 被调了几次**。
    ///
    /// 顺便：这一步必须去问用户（`asked == 1`）——一个不问就拒的写工具是「用不了」，
    /// 而不是「安全」。
    #[tokio::test]
    async fn a_refused_write_never_runs_the_tool() {
        let (ws, dir) = workspace();
        let tool = NeedsConfirm {
            asked: AtomicUsize::new(0),
            ran: AtomicUsize::new(0),
        };
        let e = confirm(&tool, &serde_json::json!({}), &ctx_of(&ws), &AlwaysDeny)
            .await
            .expect_err("用户拒绝了还要放行");

        assert!(matches!(e, ToolFailure::Denied(_)), "必须是拒绝：{e:?}");
        assert!(e.message().contains("没有允许"), "{}", e.message());
        assert_eq!(tool.ran.load(Ordering::SeqCst), 0, "拒绝了却执行了工具");
        assert_eq!(tool.asked.load(Ordering::SeqCst), 1, "该问用户的时候没问");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 用户允许 → 关卡放行。
    ///
    /// 这里 `ran == 0` 是**对的**：关卡只判定「能不能执行」，执行是调用方
    /// （`agent::run_tool`）接着做的事。顺手把这条写出来，免得以后有人以为
    /// `confirm` 会替他把工具跑了。
    #[tokio::test]
    async fn an_allowed_write_passes_the_gate() {
        let (ws, dir) = workspace();
        let tool = NeedsConfirm {
            asked: AtomicUsize::new(0),
            ran: AtomicUsize::new(0),
        };
        assert!(
            confirm(&tool, &serde_json::json!({}), &ctx_of(&ws), &AlwaysAllow)
                .await
                .is_ok()
        );
        assert_eq!(tool.asked.load(Ordering::SeqCst), 1);
        assert_eq!(tool.ran.load(Ordering::SeqCst), 0, "关卡不替调用方跑工具");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// **说不出自己在干什么的工具 = 拒绝，而且不许拿这个去打扰用户。**
    ///
    /// 一个「需要确认」却没实现 `ask` 的工具，能显示给用户的只有一句空话——那样
    /// 的框等于让人盲点允许。默认实现（`Tool::ask` 的错误）就是这道闸门，
    /// 而「问不出口就别弹框」这条在这里数着 `asked == 0`。
    #[tokio::test]
    async fn a_tool_that_cannot_say_what_it_will_do_is_denied_without_asking() {
        let (ws, dir) = workspace();
        let asker = CountingConfirmer {
            asked: AtomicUsize::new(0),
        };
        let e = confirm(
            &CannotDescribe::new(),
            &serde_json::json!({}),
            &ctx_of(&ws),
            &asker,
        )
        .await
        .expect_err("说不清干什么的工具不该放行");

        assert!(matches!(e, ToolFailure::Denied(_)), "必须是拒绝：{e:?}");
        assert!(e.message().contains("test_mystery"), "{}", e.message());
        assert_eq!(
            asker.asked.load(Ordering::SeqCst),
            0,
            "没有可显示的东西就别弹框"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 问不出去（前端没了）→ **`Denied`，不是 `Failed`**。
    ///
    /// 「执行了但没成」在这儿是句谎话：还没轮到执行。把种类写错的代价是模型会去
    /// 「改参数重试」——而重试一百次也还是同一个问不出去的前端。
    #[tokio::test]
    async fn an_asker_that_fails_still_denies_not_fails() {
        let (ws, dir) = workspace();
        let tool = NeedsConfirm {
            asked: AtomicUsize::new(0),
            ran: AtomicUsize::new(0),
        };
        let e = confirm(
            &tool,
            &serde_json::json!({}),
            &ctx_of(&ws),
            &BrokenConfirmer,
        )
        .await
        .expect_err("问不出去就更不能执行");

        assert!(matches!(e, ToolFailure::Denied(_)), "必须是拒绝：{e:?}");
        assert!(e.message().contains("前端连接没了"), "理由要带上：{}", e.message());
        assert_eq!(tool.ran.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 「被拒」和「失败」回灌给模型时必须是**两句不一样的话**：模型看到「不允许」会去
    /// 换一个位置，看到「失败」会去查别的原因。都写成一样的话，它只能瞎猜下一步。
    ///
    /// 措辞本身在 `deep::prompt`（理由见 `ToolFailure` 顶上那段），这里钉的是
    /// **这个区分一路上没有丢**。
    #[test]
    fn denial_and_failure_read_differently() {
        use crate::tools::result;
        let denied = result::tool_denied("t", ToolFailure::denied("在目录外").message());
        let failed = result::tool_error("t", ToolFailure::failed("文件不存在").message());

        assert_ne!(denied, failed);
        assert!(denied.contains(r#"status="denied""#), "实际：{denied}");
        assert!(failed.contains(r#"status="failed""#), "实际：{failed}");
        assert!(denied.contains("在目录外"));
        assert!(failed.contains("文件不存在"));
    }
}
