//! 三档权限模式：仅可查看 / 默认权限 / 完全权限。
//!
//! 这是**全局设置**，不是会话属性：存在 `meta` 表里，重启和开新会话都保持。
//! 初始值（以及读不到/写坏时）是 [`PermissionMode::Default`]。
//!
//! ## 三档各是什么
//!
//! - [`PermissionMode::ReadOnly`]：只能看当前工作目录/项目目录里的文件；
//! - [`PermissionMode::Default`]：在工作目录里读写、打开应用；终端保留，每次确认；
//! - [`PermissionMode::Full`]：可读写本机任意位置，跳过所有工具确认。**只有深度AI
//!   开着时才生效**——关掉深度AI 时调用方必须降级成 Default（见 [`PermissionMode::effective`]）。
//!
//! ## 判据只有一处
//!
//! 工具的**最低档位**由 `Tool::required_mode()` 声明；`ToolSet` 按它过滤模型看到的
//! 工具，`agent::run_tool` 在执行前再核一次。这里只提供「档位比较」和「什么情况下
//! Full 不生效」两个纯函数，不按 `Risk` 或工具名另判一套。
//!
//! ## Full 不绕过硬边界
//!
//! 完全权限去掉的是「确认」和「工作目录包含」这两层软门禁。程序白名单/黑名单、
//! `requires_window`、扩展能力声明、浏览器页面的 `user_asked`、路径规范化、
//! `mcp.json` 的 `permissions.allow` 保护、系统 UAC 都还在工具自己的实现里。

use crate::db;
use crate::error::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

/// `meta` 表里的键。值就是 [`PermissionMode::as_str`] 的字符串。
const MODE_KEY: &str = "permission_mode";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 只能看工作目录/项目目录里的文件。
    ReadOnly,
    /// 工作目录内读写、打开应用；终端每次确认。
    Default,
    /// 本机任意位置、跳过所有工具确认。需要深度AI 开着。
    Full,
}

impl Default for PermissionMode {
    fn default() -> Self {
        Self::Default
    }
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Default => "default",
            Self::Full => "full",
        }
    }

    /// 读设置时用。未知值按 Default 处理：这是用户改不了的自由文本之前留下的
    /// 脏数据，不是一种新权限；默认档和升级前的行为一致。
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "read_only" => Self::ReadOnly,
            "full" => Self::Full,
            _ => Self::Default,
        }
    }

    /// 给人看的名字。运行期拒绝文案要用它，别在工具里各写一份。
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "仅可查看",
            Self::Default => "默认权限",
            Self::Full => "完全权限",
        }
    }

    /// 当前档位能不能执行一个「最低要求」为 `required` 的工具。
    ///
    /// 枚举顺序就是强弱顺序：ReadOnly < Default < Full。
    pub fn allows(self, required: Self) -> bool {
        self >= required
    }

    /// 真正生效的档位。
    ///
    /// Full 只有深度AI 开着时才成立。库里的值可能因为旧版本、手动改库、或
    /// 关开关和选权限两个命令交错而留下 Full；这里在所有读路径上再兜一次底。
    pub fn effective(self, deep_on: bool) -> Self {
        if self == Self::Full && !deep_on {
            Self::Default
        } else {
            self
        }
    }
}

/// 读全局权限模式。读不到/写坏都按 Default。
pub fn load(conn: &Connection) -> PermissionMode {
    db::get_meta(conn, MODE_KEY)
        .ok()
        .flatten()
        .map(|raw| PermissionMode::parse(&raw))
        .unwrap_or_default()
}

pub fn save(conn: &Connection, mode: PermissionMode) -> Result<()> {
    db::set_meta(conn, MODE_KEY, mode.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_strings_round_trip() {
        for mode in [
            PermissionMode::ReadOnly,
            PermissionMode::Default,
            PermissionMode::Full,
        ] {
            assert_eq!(PermissionMode::parse(mode.as_str()), mode);
        }
    }

    #[test]
    fn unknown_values_fall_back_to_default() {
        assert_eq!(PermissionMode::parse(""), PermissionMode::Default);
        assert_eq!(PermissionMode::parse("whatever"), PermissionMode::Default);
        // 大小写不匹配也算未知：线上值只有小写蛇形。
        assert_eq!(PermissionMode::parse("FULL"), PermissionMode::Default);
    }

    #[test]
    fn stronger_modes_allow_weaker_requirements() {
        assert!(PermissionMode::ReadOnly.allows(PermissionMode::ReadOnly));
        assert!(!PermissionMode::ReadOnly.allows(PermissionMode::Default));
        assert!(!PermissionMode::ReadOnly.allows(PermissionMode::Full));

        assert!(PermissionMode::Default.allows(PermissionMode::ReadOnly));
        assert!(PermissionMode::Default.allows(PermissionMode::Default));
        assert!(!PermissionMode::Default.allows(PermissionMode::Full));

        assert!(PermissionMode::Full.allows(PermissionMode::ReadOnly));
        assert!(PermissionMode::Full.allows(PermissionMode::Default));
        assert!(PermissionMode::Full.allows(PermissionMode::Full));
    }

    #[test]
    fn full_needs_deep_ai() {
        assert_eq!(PermissionMode::Full.effective(false), PermissionMode::Default);
        assert_eq!(PermissionMode::Full.effective(true), PermissionMode::Full);
        assert_eq!(PermissionMode::ReadOnly.effective(false), PermissionMode::ReadOnly);
        assert_eq!(PermissionMode::Default.effective(false), PermissionMode::Default);
    }
}
