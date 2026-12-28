//! 从文件夹或 zip 导入技能（2026-11-23）。
//!
//! 只认两种来源：一个文件夹，或一个 `.zip`。来源里怎么找技能：
//!
//! - 来源根目录就有 `SKILL.md`：整个来源算**一条**技能（zip 用文件名当目录名，
//!   文件夹用文件夹名）；
//! - 否则每个含 `SKILL.md` 的直接子目录各算一条；
//! - 以上都没有、又只有一个子目录时，再往下看一层——从 GitHub 下载的 zip 常常
//!   多包一层 `仓库名-main/`。
//!
//! 导入目标固定是 Kivai 自己的目录：项目 `.kivai/skills/<目录>/`、全局
//! `skills/<目录>/`。`.agents/skills` 是项目自带的资产，不往里写。
//!
//! 先 [`inspect`] 给用户看清单和同名冲突，用户逐条决定跳过/覆盖后再 [`import`]。
//! 覆盖同名的旧技能走 [`skills::archive_dir`]，旧版进 `.archive/`，不直接删。
//! 名称校验、目录边界、热更新代数和技能管理命令共用同一套（[`skills`]）。
//!
//! 安全边界：zip 解开只是放进系统临时目录的一个随机目录，读完/导完立刻删；
//! 解包时逐条检查路径（拒绝 `..`、跳过符号链接和点目录），并限制文件数、总大小，
//! 防止炸弹包把磁盘写满。

use super::skills::{self, SKILL_FILE};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 一个压缩包最多解开这么多文件。技能包是资料，不该有成千上万个文件。
const MAX_ENTRIES: usize = 5000;
/// 解压后的总大小上限（100 MB）。
const MAX_BYTES: u64 = 100 * 1024 * 1024;
/// 一次最多导入这么多条技能。
const MAX_SKILLS: usize = 200;

/// 确认页里的一条技能。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportItem {
    /// 落地后的目录名，也是技能的身份。
    pub dir_name: String,
    /// frontmatter 里的显示名。
    pub name: String,
    pub description: String,
    /// 目标作用域里已经有同目录名的技能。
    pub conflict: bool,
}

/// 看来源时返回的东西：能导入的条目 + 被忽略的条数。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inspection {
    pub items: Vec<ImportItem>,
    /// 有目录但名字不合法或被上限截掉的条数。
    pub ignored: usize,
}

/// 用户逐条决定的一件事：这条要不要覆盖同名技能。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pick {
    pub dir_name: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFailure {
    pub dir_name: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub imported: usize,
    /// 同名冲突、用户选了跳过的。
    pub skipped: Vec<String>,
    pub failed: Vec<ImportFailure>,
}

/// 在来源里找到的一条技能：目录名 + 磁盘上的目录。
struct Found {
    dir_name: String,
    dir: PathBuf,
}

/// 看来源：列出技能、检查目标作用域里的同名冲突。不写任何东西。
pub fn inspect(target_root: &Path, source: &Path) -> Result<Inspection, String> {
    with_source(source, |root, single_name| {
        let mut found = find_skills(root, single_name)?;
        if found.len() > MAX_SKILLS {
            found.truncate(MAX_SKILLS);
        }
        let mut items = Vec::new();
        let mut ignored = 0usize;
        for skill in found {
            if skills::validate_name(&skill.dir_name).is_err() {
                ignored += 1;
                continue;
            }
            let (name, description) = read_frontmatter(&skill.dir, &skill.dir_name);
            items.push(ImportItem {
                conflict: target_root.join(&skill.dir_name).exists(),
                dir_name: skill.dir_name,
                name,
                description,
            });
        }
        if items.is_empty() {
            return Err(if ignored > 0 {
                "找到的技能目录名不合法，没有可导入的技能。".to_string()
            } else {
                format!(
                    "没有找到技能：文件夹或 zip 里需要有 {SKILL_FILE}（根目录一个，或每个技能子目录一个）。"
                )
            });
        }
        Ok(Inspection { items, ignored })
    })
}

/// 按用户的逐条选择导入。每条独立成败：一条失败不影响其它条。
pub fn import(
    target_root: &Path,
    source: &Path,
    picks: &[Pick],
) -> Result<ImportReport, String> {
    if picks.is_empty() {
        return Err("没有选择要导入的技能。".to_string());
    }
    with_source(source, |root, single_name| {
        let found = find_skills(root, single_name)?;
        let mut imported = 0usize;
        let mut skipped = Vec::new();
        let mut failed = Vec::new();
        for pick in picks {
            match import_one(target_root, &found, pick) {
                Ok(true) => imported += 1,
                Ok(false) => skipped.push(pick.dir_name.clone()),
                Err(error) => failed.push(ImportFailure {
                    dir_name: pick.dir_name.clone(),
                    error,
                }),
            }
        }
        if imported > 0 {
            skills::bump_generation();
        }
        Ok(ImportReport {
            imported,
            skipped,
            failed,
        })
    })
}

/// 处理一条。返回 `Ok(false)` 表示同名冲突且用户没选覆盖。
fn import_one(target_root: &Path, found: &[Found], pick: &Pick) -> Result<bool, String> {
    skills::validate_name(&pick.dir_name)?;
    let source = found
        .iter()
        .find(|item| item.dir_name == pick.dir_name)
        .ok_or_else(|| "来源里已经没有这条技能了，刷新后再试。".to_string())?;
    let target = target_root.join(&pick.dir_name);
    // 来源就是目标（比如用户直接选了 `.kivai/skills` 里已有的这条）：
    // 不允许覆盖，否则归档会先把源目录搬走。
    if same_path(&source.dir, &target) {
        return Err("这条技能本来就在目标位置，不需要导入。".to_string());
    }
    if target.exists() {
        if !pick.overwrite {
            return Ok(false);
        }
        if !target.is_dir() {
            return Err("目标位置有个同名文件，不是技能目录，不敢覆盖。".to_string());
        }
        // 旧版整体归档，和采纳草稿覆盖旧版是同一条路。
        skills::archive_dir(target_root, &pick.dir_name)?;
        super::skill_state::clear(target_root, &pick.dir_name);
    }
    fs::create_dir_all(target_root)
        .map_err(|error| format!("建技能目录失败：{error}"))?;
    copy_dir(&source.dir, &target)?;
    Ok(true)
}

/// 读来源。文件夹直接用；zip 解到系统临时目录，用完就删。
fn with_source<T>(
    source: &Path,
    run: impl FnOnce(&Path, Option<&str>) -> Result<T, String>,
) -> Result<T, String> {
    let meta = fs::metadata(source).map_err(|error| {
        format!("读不了来源「{}」：{error}", source.display())
    })?;
    if meta.is_dir() {
        return run(source, None);
    }
    if !is_zip(source) {
        return Err("只支持文件夹或 .zip 压缩包。".to_string());
    }
    let temp = std::env::temp_dir().join(format!(
        "kivai-skill-import-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&temp).map_err(|error| format!("建临时目录失败：{error}"))?;
    let guard = TempDir(temp);
    extract_zip(source, &guard.0)?;
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .filter(|stem| !stem.is_empty());
    run(&guard.0, stem.as_deref())
}

/// 临时目录守卫：不管中间怎么退出都删掉。
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn is_zip(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

/// 在来源目录里找技能。规则见模块文档。
fn find_skills(root: &Path, single_name: Option<&str>) -> Result<Vec<Found>, String> {
    if root.join(SKILL_FILE).is_file() {
        let dir_name = match single_name {
            Some(name) => name.to_string(),
            None => root
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .filter(|name| !name.is_empty())
                .ok_or_else(|| "这个目录不能当技能：它没有自己的名字。".to_string())?,
        };
        return Ok(vec![Found {
            dir_name,
            dir: root.to_path_buf(),
        }]);
    }
    let mut found = collect_children(root);
    if found.is_empty() {
        // 只有一个包装目录时往下看一层（GitHub 的 `<仓库>-main/` 很常见）。
        let wrappers = child_dirs(root);
        if wrappers.len() == 1 {
            found = collect_children(&wrappers[0]);
        }
    }
    Ok(found)
}

/// 直接子目录里含 `SKILL.md` 的都算一条。
fn collect_children(root: &Path) -> Vec<Found> {
    child_dirs(root)
        .into_iter()
        .filter(|dir| dir.join(SKILL_FILE).is_file())
        .filter_map(|dir| {
            let dir_name = dir.file_name()?.to_string_lossy().to_string();
            Some(Found { dir_name, dir })
        })
        .collect()
}

/// 非隐藏子目录，按名字排序（导入顺序稳定）。
fn child_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read
        .flatten()
        .filter(|item| {
            item.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                && !item.file_name().to_string_lossy().starts_with('.')
        })
        .map(|item| item.path())
        .collect();
    dirs.sort();
    dirs
}

fn read_frontmatter(dir: &Path, dir_name: &str) -> (String, String) {
    let text = fs::read(dir.join(SKILL_FILE))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    // 和扫描共用同一份 frontmatter 解析：导入后显示的名字/描述不会和列表不一致。
    skills::frontmatter(&text, dir_name)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// 递归拷一个技能目录。点开头的条目（`.git`、`.state`、`.history` 之类）不拷：
/// 它们是来源那边的账本/版本库，不属于导入的技能。
fn copy_dir(source: &Path, target: &Path) -> Result<(), String> {
    fs::create_dir_all(target)
        .map_err(|error| format!("建技能目录失败：{error}"))?;
    let read = fs::read_dir(source)
        .map_err(|error| format!("读技能目录失败：{error}"))?;
    for item in read.flatten() {
        let name = item.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let from = item.path();
        let to = target.join(&name);
        let kind = item
            .file_type()
            .map_err(|error| format!("读技能文件失败：{error}"))?;
        if kind.is_dir() {
            copy_dir(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to)
                .map_err(|error| format!("复制「{}」失败：{error}", name.to_string_lossy()))?;
        }
        // 符号链接等其它类型不拷。
    }
    Ok(())
}

/// 解 zip 到 `dest`。逐条检查路径、跳过点目录和符号链接，限制文件数与总大小。
fn extract_zip(source: &Path, dest: &Path) -> Result<(), String> {
    let file = fs::File::open(source)
        .map_err(|error| format!("打不开压缩包：{error}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| format!("压缩包读不了：{error}"))?;
    if archive.len() > MAX_ENTRIES {
        return Err(format!(
            "压缩包里的文件太多（{} 个，上限 {MAX_ENTRIES}）。",
            archive.len()
        ));
    }
    let mut total = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("读压缩包条目失败：{error}"))?;
        if entry.is_symlink() {
            continue;
        }
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        // 隐藏目录（`.git` 之类）整支跳过，没必要解出来再被忽略。
        let hidden = rel.components().any(|part| {
            part.as_os_str().to_string_lossy().starts_with('.')
        });
        if hidden {
            continue;
        }
        let out = dest.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out)
                .map_err(|error| format!("解压失败：{error}"))?;
            continue;
        }
        total = total.saturating_add(entry.size());
        if total > MAX_BYTES {
            return Err(format!(
                "压缩包解开后太大（超过 {} MB）。",
                MAX_BYTES / 1024 / 1024
            ));
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("解压失败：{error}"))?;
        }
        let mut writer = fs::File::create(&out)
            .map_err(|error| format!("解压失败：{error}"))?;
        std::io::copy(&mut entry, &mut writer)
            .map_err(|error| format!("解压「{}」失败：{error}", rel.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "kivai-skill-import-test-{tag}-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn target(&self) -> PathBuf {
            self.0.join("target")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn skill(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: \"{description}\"\n---\n\n正文\n")
    }

    #[test]
    fn a_folder_with_one_skill_at_the_root_counts_as_one() {
        let dir = TempDir::new("single");
        dir.write("my-skill/SKILL.md", &skill("my-skill", "单条"));
        let inspection = inspect(&dir.target(), &dir.0.join("my-skill")).unwrap();
        assert_eq!(inspection.items.len(), 1);
        assert_eq!(inspection.items[0].dir_name, "my-skill");
        assert_eq!(inspection.items[0].name, "my-skill");
        assert_eq!(inspection.items[0].description, "单条");
        assert!(!inspection.items[0].conflict);
    }

    #[test]
    fn a_folder_of_skill_folders_lists_each_one() {
        let dir = TempDir::new("multi");
        dir.write("pack/a/SKILL.md", &skill("a", "甲"));
        dir.write("pack/b/SKILL.md", &skill("b", "乙"));
        dir.write("pack/readme.txt", "不是技能");
        let inspection = inspect(&dir.target(), &dir.0.join("pack")).unwrap();
        assert_eq!(
            inspection
                .items
                .iter()
                .map(|item| item.dir_name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn one_wrapper_folder_is_unwrapped() {
        let dir = TempDir::new("wrapped");
        dir.write("outer/repo-main/a/SKILL.md", &skill("a", "甲"));
        dir.write("outer/repo-main/b/SKILL.md", &skill("b", "乙"));
        // 直接选仓库目录：a、b 是它的直接子目录。
        let inspection = inspect(&dir.target(), &dir.0.join("outer/repo-main")).unwrap();
        assert_eq!(inspection.items.len(), 2);
        // 选包着仓库的那一层：只有一个子目录，往下看一层。
        let inspection = inspect(&dir.target(), &dir.0.join("outer")).unwrap();
        assert_eq!(
            inspection
                .items
                .iter()
                .map(|item| item.dir_name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn conflicts_are_flagged_against_the_target_root() {
        let dir = TempDir::new("conflict");
        dir.write("src/a/SKILL.md", &skill("a", "甲"));
        dir.write("target/a/SKILL.md", &skill("a", "旧"));
        let inspection = inspect(&dir.target(), &dir.0.join("src")).unwrap();
        assert!(inspection.items[0].conflict);
    }

    #[test]
    fn import_skips_or_archives_on_conflict() {
        let dir = TempDir::new("import");
        dir.write("src/a/SKILL.md", &skill("a", "新"));
        dir.write("target/a/SKILL.md", &skill("a", "旧"));

        let skipped = import(
            &dir.target(),
            &dir.0.join("src"),
            &[Pick {
                dir_name: "a".into(),
                overwrite: false,
            }],
        )
        .unwrap();
        assert_eq!(skipped.imported, 0);
        assert_eq!(skipped.skipped, ["a"]);
        assert!(skipped.failed.is_empty());

        let overwritten = import(
            &dir.target(),
            &dir.0.join("src"),
            &[Pick {
                dir_name: "a".into(),
                overwrite: true,
            }],
        )
        .unwrap();
        assert_eq!(overwritten.imported, 1);
        assert!(overwritten.failed.is_empty());
        let text = fs::read_to_string(dir.target().join("a/SKILL.md")).unwrap();
        assert!(text.contains("新"));
        // 旧版进了归档
        assert!(
            fs::read_dir(dir.target().join(".archive"))
                .unwrap()
                .flatten()
                .any(|item| item.file_name().to_string_lossy().starts_with("a-"))
        );
    }

    #[test]
    fn importing_copies_support_files_but_not_dot_directories() {
        let dir = TempDir::new("support");
        dir.write("src/a/SKILL.md", &skill("a", "甲"));
        dir.write("src/a/references/guide.md", "资料");
        dir.write("src/a/.git/config", "git");
        let report = import(
            &dir.target(),
            &dir.0.join("src"),
            &[Pick {
                dir_name: "a".into(),
                overwrite: false,
            }],
        )
        .unwrap();
        assert_eq!(report.imported, 1);
        assert!(dir.target().join("a/references/guide.md").is_file());
        assert!(!dir.target().join("a/.git").exists());
    }

    #[test]
    fn zip_sources_are_extracted_and_cleaned_up() {
        let dir = TempDir::new("zip");
        let zip_path = dir.0.join("pack.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("a/SKILL.md", options).unwrap();
            writer.write_all(skill("a", "甲").as_bytes()).unwrap();
            writer.start_file("a/notes.md", options).unwrap();
            writer.write_all(b"notes").unwrap();
            writer.finish().unwrap();
        }
        let inspection = inspect(&dir.target(), &zip_path).unwrap();
        assert_eq!(inspection.items.len(), 1);
        assert_eq!(inspection.items[0].dir_name, "a");

        let report = import(
            &dir.target(),
            &zip_path,
            &[Pick {
                dir_name: "a".into(),
                overwrite: false,
            }],
        )
        .unwrap();
        assert_eq!(report.imported, 1);
        assert!(dir.target().join("a/notes.md").is_file());
    }

    #[test]
    fn a_zip_with_skill_md_at_its_root_uses_the_zip_name() {
        let dir = TempDir::new("zip-root");
        let zip_path = dir.0.join("my-skill.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("SKILL.md", options).unwrap();
            writer.write_all(skill("我的技能", "描述").as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        let inspection = inspect(&dir.target(), &zip_path).unwrap();
        assert_eq!(inspection.items[0].dir_name, "my-skill");
        assert_eq!(inspection.items[0].name, "我的技能");
    }

    #[test]
    fn unsupported_sources_are_rejected() {
        let dir = TempDir::new("reject");
        dir.write("a.md", "只是文件");
        let error = inspect(&dir.target(), &dir.0.join("a.md")).unwrap_err();
        assert!(error.contains("只支持文件夹或 .zip"), "{error}");
    }
}
