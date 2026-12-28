//! 「这一轮模型能看到的全部工具」的抽象。
//!
//! 工具循环不需要知道工具是怎么拼出来的：深度AI 那一轮是本地 + 联网 + 自定义 +
//! MCP 的组合，基础对话那一轮只有联网。两边都实现 [`ToolBox`]，循环只认这一份
//! 名单——**声明、查表、提示词里说的名字必须来自同一份**，分开算就会有「声明里有、
//! 执行时找不到」这种只在真机上才看得见的错。

use super::catalog::ToolCatalog;
use super::Tool;
use crate::domain::ToolSpec;
use std::sync::Arc;

/// 一轮工具清单。对象安全，循环拿 `&dyn ToolBox`。
pub trait ToolBox: Send + Sync {
    /// 这一轮模型一个工具都看不到。
    fn is_empty(&self) -> bool;
    /// 拼成给模型看的声明列表。
    fn specs(&self) -> Vec<ToolSpec>;
    /// 按名字找一个。模型编不存在的名字是常见错误，所以找不到是 `None`。
    fn find(&self, name: &str) -> Option<&dyn Tool>;
    /// 这一轮所有工具的名字（给「编了个名字」时的提示、以及正文痕迹识别用）。
    fn names(&self) -> Vec<String>;

    /// 这个工具现在能不能直接调用。默认全部可以。
    fn is_active(&self, _name: &str) -> bool {
        true
    }

    /// `kivai_load` 用的目录。默认没有。
    fn catalog(&self) -> Option<&dyn ToolCatalog> {
        None
    }
}

/// 一个简单的、运行时拼出来的工具列表。
///
/// 基础对话的 web-only 循环用它；deep 的 [`crate::deep::registry::ToolSet`] 有自己的
/// 本地/自定义/MCP 分组，不经过这里。
pub struct ToolList {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolList {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        Self { tools }
    }
}

impl ToolBox for ToolList {
    fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    fn find(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name().to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolFailure;
    use serde_json::Value;

    struct Fake;

    #[async_trait::async_trait]
    impl Tool for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn description(&self) -> &str {
            "fake"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        async fn run(
            &self,
            _args: &Value,
            _ctx: &crate::tools::ToolCtx<'_>,
        ) -> Result<String, ToolFailure> {
            Ok("ok".into())
        }
    }

    #[test]
    fn a_list_reports_what_it_has() {
        let set = ToolList::new(vec![Arc::new(Fake)]);
        assert!(!set.is_empty());
        assert_eq!(set.names(), vec!["fake"]);
        assert!(set.find("fake").is_some());
        assert!(set.find("nope").is_none());
        assert_eq!(set.specs().len(), 1);
    }
}
