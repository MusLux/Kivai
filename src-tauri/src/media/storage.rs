//! 媒体文件的落点、目录和边界。
//!
//! 图片、视频、配音都落在文件里，数据库只记路径。这一层负责三件事：
//!
//! 1. **默认目录**：`<媒体根>/images|videos|audio/<会话 id>/`。媒体根可以由
//!    用户在设置里改，改完之后老文件仍按库里的绝对路径读取，不搬家。
//! 2. **用户指定的 `output_dir`**：生成工具在**发付费请求之前**调用
//!    [`check_output_dir`]（只判边界，不建目录），运行前再 [`prepare_output`]
//!    建目录并试写。仅可查看一律拒绝；默认权限只许落在项目目录/工作目录里；
//!    完全权限随便写。路径是文件、写不进去、中途消失时回落到默认目录，
//!    并且**不登记产出**。
//! 3. **删除**：会话删除/清空时只删默认目录里的文件（`external = 0`）；
//!    用户指定位置的文件是产出，永远不跟着会话走。
//!
//! 文件名永远由 Kivai 生成（时间戳 + uuid），`output_dir` 只是目录，不是文件
//! 名；写文件不覆盖已有目标。

use crate::capture::{CapturedImage, SavedImageFiles};
use crate::permission::PermissionMode;
use crate::tools::ToolFailure;
use std::path::{Path, PathBuf};

pub const IMAGES: &str = "images";
pub const VIDEOS: &str = "videos";
pub const AUDIO: &str = "audio";

const TITLE_CHARS: usize = 24;

/// 这一轮媒体写入的权限边界。
///
/// `boundary` 是已 canonicalize 的项目目录/全局工作目录；只对
/// [`PermissionMode::Default`] 生效。`Full` 不检查它，`ReadOnly` 直接拒绝。
#[derive(Clone, Debug, Default)]
pub struct MediaPolicy {
    pub mode: PermissionMode,
    pub boundary: Option<PathBuf>,
}

/// 在发请求之前对 `output_dir` 做出的判断。
#[derive(Clone, Debug)]
pub enum OutputDirCheck {
    /// 没有指定；使用默认媒体目录。
    None,
    /// 路径可用，生成后往这里写。
    Ready { requested: PathBuf, resolved: PathBuf },
    /// 路径本身不可用（是文件、写不进去），仍然生成，但落默认目录且不登记。
    Fallback { requested: PathBuf, reason: String },
}

/// 真正开始生成前准备好的落点。
#[derive(Clone, Debug)]
pub enum PreparedOutput {
    None,
    Ready { resolved: PathBuf },
    Fallback { requested: PathBuf, reason: String },
}

impl PreparedOutput {
    pub fn dir(&self) -> Option<&Path> {
        match self {
            PreparedOutput::Ready { resolved } => Some(resolved),
            _ => None,
        }
    }

    /// 准备阶段就已经决定回落时，带回那句要告诉用户的话。
    pub fn fallback_note(&self) -> Option<FallbackNote> {
        match self {
            PreparedOutput::Fallback { requested, reason } => Some(FallbackNote {
                requested: requested.display().to_string(),
                reason: reason.clone(),
            }),
            _ => None,
        }
    }
}

/// 一次回落发生了什么。`requested` 是用户给的位置（或配置的媒体根），
/// `reason` 是一句能直接给用户看的原因；实际落点由调用方从结果路径里取。
#[derive(Clone, Debug)]
pub struct FallbackNote {
    pub requested: String,
    pub reason: String,
}

/// 生成工具在 `plan()` 里调用：只判边界和路径形状，**不建目录、不写文件**。
///
/// `ReadOnly` 下所有用户指定的路径都拒绝；`Default` 下越界也拒绝。这两种是
/// 「没做」而不是「回落」，工具会直接把下面的话交给模型，让模型告诉用户。
pub fn check_output_dir(
    raw: Option<&str>,
    policy: &MediaPolicy,
) -> Result<OutputDirCheck, ToolFailure> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(OutputDirCheck::None);
    };

    if policy.mode == PermissionMode::ReadOnly {
        return Err(ToolFailure::denied(format!(
            "当前是「仅可查看」权限，用户要求把结果保存到「{raw}」，所以这次没有生成。\
             请直接告诉用户：仅可查看权限不能往任何用户指定的位置写文件；要保存到\
             指定目录，请到「设置 → 深度设置」把权限改成「默认权限」或「完全权限」\
             （完全权限需要打开深度AI），或者不指定目录，让结果保存到默认媒体文件夹。"
        )));
    }

    let base = policy
        .boundary
        .clone()
        .or_else(|| std::env::current_dir().ok());
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        let Some(base) = base else {
            return Err(ToolFailure::denied(format!(
                "「{raw}」是相对路径，但这次对话没有可用的工作目录，无法确定它在哪里。\
                 请告诉用户：先设置工作目录，或者给一个绝对路径。"
            )));
        };
        base.join(raw)
    };

    let resolved = resolve_lenient(&candidate).map_err(|reason| {
        ToolFailure::failed(format!("「{raw}」用不了：{reason}"))
    })?;

    if resolved.existing_file {
        return Ok(OutputDirCheck::Fallback {
            requested: resolved.path.clone(),
            reason: "这个位置已经是一个文件，不是文件夹".into(),
        });
    }

    if policy.mode != PermissionMode::Full {
        let Some(boundary) = &policy.boundary else {
            return Err(ToolFailure::denied(format!(
                "用户要求把结果保存到「{raw}」，但这次对话没有工作目录/项目目录，\
                 默认权限下没有可写入的数据边界，所以这次没有生成。\
                 请直接告诉用户：先在「设置 → 通用设置」里设置工作目录，\
                 或者不指定目录，让结果保存到默认媒体文件夹。"
            )));
        };
        if !path_within(&resolved.path, boundary) {
            return Err(ToolFailure::denied(format!(
                "「{raw}」不在当前项目目录或工作目录里，所以这次没有生成。\
                 请直接告诉用户：默认权限只能把结果写到项目目录或工作目录里面；\
                 要保存到那个位置，请把工作目录改成它的上级目录，或者不指定目录，\
                 让结果保存到默认媒体文件夹。"
            )));
        }
    }

    Ok(OutputDirCheck::Ready {
        requested: resolved.path.clone(),
        resolved: resolved.path,
    })
}

/// 运行前把目录建出来并试写一次。失败**不报错**，转成回落；真正生成照常进行。
pub fn prepare_output(check: &OutputDirCheck) -> PreparedOutput {
    match check {
        OutputDirCheck::None => PreparedOutput::None,
        OutputDirCheck::Fallback { requested, reason } => PreparedOutput::Fallback {
            requested: requested.clone(),
            reason: reason.clone(),
        },
        OutputDirCheck::Ready { requested, resolved } => {
            let fail = |reason: String| PreparedOutput::Fallback {
                requested: requested.clone(),
                reason,
            };
            if let Err(e) = std::fs::create_dir_all(resolved) {
                return fail(format!("建不了这个文件夹：{e}"));
            }
            if !resolved.is_dir() {
                return fail("这个位置不是一个文件夹".into());
            }
            if let Err(e) = probe_writable(resolved) {
                return fail(format!("这个位置写不进去：{e}"));
            }
            PreparedOutput::Ready {
                resolved: resolved.clone(),
            }
        }
    }
}

/// 媒体根可不可用。不可用时回落到内置默认目录，并带回一句要告诉用户的话。
pub fn prepare_media_root(
    configured: &Path,
    fallback: &Path,
) -> Result<(PathBuf, Option<FallbackNote>), ToolFailure> {
    if usable_dir(configured) {
        return Ok((configured.to_path_buf(), None));
    }
    if configured == fallback {
        if usable_dir(fallback) {
            return Ok((fallback.to_path_buf(), None));
        }
        return Err(ToolFailure::failed(format!(
            "媒体保存位置「{}」不可用，内置默认位置也建不起来。",
            configured.display()
        )));
    }
    if !usable_dir(fallback) {
        return Err(ToolFailure::failed(format!(
            "媒体保存位置「{}」不可用，内置默认位置「{}」也建不起来。",
            configured.display(),
            fallback.display()
        )));
    }
    Ok((
        fallback.to_path_buf(),
        Some(FallbackNote {
            requested: configured.display().to_string(),
            reason: "这个媒体保存位置打不开或写不进去".into(),
        }),
    ))
}

/// 设置页保存新媒体根之前走一遍：必须是绝对路径、能建出来、能写进去。
///
/// 返回规范化后的路径。失败的原因直接给用户看（不是给模型）。
pub fn check_new_root(raw: &str) -> std::result::Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("路径是空的。".into());
    }
    if !Path::new(trimmed).is_absolute() {
        return Err("请填绝对路径，比如 D:\\Kivai\\media。".into());
    }
    let resolved = resolve_lenient(Path::new(trimmed))?;
    if resolved.existing_file {
        return Err("这个位置已经是一个文件，不是文件夹。".into());
    }
    std::fs::create_dir_all(&resolved.path)
        .map_err(|e| format!("建不了这个文件夹：{e}"))?;
    probe_writable(&resolved.path).map_err(|e| format!("这个位置写不进去：{e}"))?;
    Ok(resolved.path)
}

/// 默认的图片目录：`<根>/images/<会话 id>`。
pub fn images_dir(root: &Path, session: &str) -> PathBuf {
    root.join(IMAGES).join(crate::media::runtime::safe_component(session))
}

pub fn videos_dir(root: &Path, session: &str) -> PathBuf {
    root.join(VIDEOS).join(crate::media::runtime::safe_component(session))
}

pub fn audio_dir(root: &Path, session: &str) -> PathBuf {
    root.join(AUDIO).join(crate::media::runtime::safe_component(session))
}

/// 时间戳 + uuid 的文件名（不含扩展名）。永远由 Kivai 生成。
pub fn new_file_stem() -> String {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let id = uuid::Uuid::new_v4().to_string();
    format!("{stamp}-{}", &id[..8])
}

/// 从提示词/正文里取一个简短标题。空文本用 `fallback`。
pub fn title_from(raw: &str, fallback: &str) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return fallback.to_string();
    }
    let mut title: String = flat.chars().take(TITLE_CHARS).collect();
    if flat.chars().count() > TITLE_CHARS {
        title.push('…');
    }
    title
}

/// 把一张已经处理好的图写成文件。
///
/// - 模型副本和缩略图**永远**进默认目录（它们要跟着会话走）；
/// - 用户指定目录成功时，原图（没有原图时是模型副本）写到那里，`external=true`；
/// - 用户指定目录失败时，原图回落到默认目录，`external=false`，并返回原因。
pub fn save_image_files(
    configured_root: &Path,
    fallback_root: &Path,
    session: &str,
    image: &CapturedImage,
    output: &PreparedOutput,
    output_title: Option<&str>,
) -> Result<(SavedImageFiles, Option<FallbackNote>), ToolFailure> {
    let (root, mut note) = prepare_media_root(configured_root, fallback_root)?;
    // 用户指定的目录在 `prepare_output` 那一步就没过（建不了、写不进），
    // 这里也要把原因带上；后面的写入失败会覆盖它（更具体）。
    if note.is_none() {
        note = output.fallback_note();
    }
    let dir = images_dir(&root, session);
    std::fs::create_dir_all(&dir).map_err(|e| {
        ToolFailure::failed(format!("建不了图片目录「{}」：{e}", dir.display()))
    })?;

    let stem = new_file_stem();
    let model_ext = mime_ext(image.mime).unwrap_or("bin");
    let model_path = dir.join(format!("{stem}.model.{model_ext}"));
    write_atomic(&model_path, &image.bytes, true).map_err(|e| {
        ToolFailure::failed(format!("写不了图片「{}」：{e}", model_path.display()))
    })?;

    let thumb_path = dir.join(format!("{stem}.thumb.jpg"));
    write_atomic(&thumb_path, &image.thumb, true).map_err(|e| {
        ToolFailure::failed(format!("写不了缩略图「{}」：{e}", thumb_path.display()))
    })?;

    let display_bytes = image
        .original
        .as_ref()
        .map(|o| o.bytes.as_slice())
        .unwrap_or(image.bytes.as_slice());
    let display_mime = image
        .original
        .as_ref()
        .map(|o| o.mime)
        .unwrap_or(image.mime);
    let display_ext = mime_ext(display_mime).unwrap_or("bin");

    let mut external = false;
    let mut display_path: Option<PathBuf> = None;

    if let Some(output_dir) = output.dir() {
        if output_dir.is_dir() {
            let target = output_dir.join(format!("{stem}.{display_ext}"));
            match write_atomic(&target, display_bytes, false) {
                Ok(()) => {
                    external = true;
                    display_path = Some(target);
                }
                Err(e) => {
                    note = Some(FallbackNote {
                        requested: output_dir.display().to_string(),
                        reason: format!("写不进去：{e}"),
                    });
                }
            }
        } else {
            note = Some(FallbackNote {
                requested: output_dir.display().to_string(),
                reason: "生成过程中这个文件夹不见了".into(),
            });
        }
    }

    let display_path = match display_path {
        Some(path) => path,
        None => {
            if image.original.is_some() {
                let path = dir.join(format!("{stem}.{display_ext}"));
                match write_atomic(&path, display_bytes, true) {
                    Ok(()) => path,
                    // 原图写不进去时退回模型副本：图还在，只是查看时小一点。
                    Err(_) => model_path.clone(),
                }
            } else {
                model_path.clone()
            }
        }
    };

    let output_title = if external {
        Some(
            output_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("生成图片")
                .to_string(),
        )
    } else {
        None
    };
    // 用户指定的目录写成功了，媒体根回落的那些话与用户无关（模型副本和缩略图
    // 的路径都已经记进库里）。
    if external {
        note = None;
    }

    Ok((
        SavedImageFiles {
            path: display_path,
            mime: display_mime.to_string(),
            model_path,
            model_mime: image.mime.to_string(),
            thumb_path,
            external,
            output_title,
        },
        note,
    ))
}

/// 截图 / 读图 / 用户附件：没有用户指定目录，全部走默认媒体目录。
pub fn save_captured_default(
    configured_root: &Path,
    fallback_root: &Path,
    session: &str,
    image: &CapturedImage,
) -> Result<SavedImageFiles, ToolFailure> {
    let (files, _note) = save_image_files(
        configured_root,
        fallback_root,
        session,
        image,
        &PreparedOutput::None,
        None,
    )?;
    Ok(files)
}

/// 把模型副本/原图/缩略图的路径删掉。只给默认目录里的文件用。
pub fn remove_files(paths: &[String]) {
    for raw in paths {
        let path = Path::new(raw);
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("[媒体] 删不掉「{raw}」：{e}"),
        }
        if let Some(dir) = path.parent() {
            // 目录里还有别的文件时会失败，这正是想要的；空的会话目录顺手收掉。
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// 启动时清掉旧版布局 `media/<会话 id>/...`（图片 BLOB 由建表迁移清掉）。
///
/// 只动内置默认目录；`images` / `videos` / `audio` 这三个新目录不碰。用户如果
/// 把媒体根改到了别处，旧文件仍在默认目录这里，照删。
pub fn remove_legacy_layout(default_root: &Path) {
    let entries = match std::fs::read_dir(default_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            eprintln!("[媒体] 扫不了旧媒体目录「{}」：{e}", default_root.display());
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if matches!(name.as_str(), IMAGES | VIDEOS | AUDIO) {
            continue;
        }
        let path = entry.path();
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = result {
            eprintln!("[媒体] 删不掉旧媒体「{}」：{e}", path.display());
        }
    }
}

fn mime_ext(mime: &str) -> Option<&'static str> {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" => Some("bmp"),
        _ => None,
    }
}

/// 写文件：先写同目录的 `.part` 再 rename；默认不覆盖已有目标。
fn write_atomic(path: &Path, bytes: &[u8], create_parent: bool) -> std::io::Result<()> {
    if path.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "目标文件已经存在（Kivai 不覆盖文件）",
        ));
    }
    if let Some(dir) = path.parent() {
        if create_parent {
            std::fs::create_dir_all(dir)?;
        } else if !dir.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "目标文件夹不见了",
            ));
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let temp = path.with_file_name(format!(".{name}.{}.part", uuid::Uuid::new_v4()));
    let result = (|| {
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn probe_writable(dir: &Path) -> std::io::Result<()> {
    let probe = dir.join(format!(".kivai-write-test-{}", uuid::Uuid::new_v4()));
    std::fs::write(&probe, b"kivai")?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn usable_dir(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() || !dir.is_dir() {
        return false;
    }
    probe_writable(dir).is_ok()
}

struct ResolvedLenient {
    path: PathBuf,
    existing_file: bool,
}

/// 规范化「最深的已存在祖先」，再接上缺的几段。和 `Workspace::resolve_for_write`
/// 同一个思路，但允许中间缺多级目录（`output_dir` 是目录，不是单个文件名）。
fn resolve_lenient(candidate: &Path) -> std::result::Result<ResolvedLenient, String> {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = candidate;
    loop {
        match std::fs::symlink_metadata(probe) {
            Ok(meta) => {
                let base = std::fs::canonicalize(probe)
                    .map_err(|e| format!("打不开「{}」：{e}", probe.display()))?;
                let existing_file = meta.is_file();
                let mut path = base;
                for part in missing.iter().rev() {
                    path.push(part);
                }
                if existing_file && !missing.is_empty() {
                    return Err("路径里有一段是一个文件，没法当文件夹用".into());
                }
                return Ok(ResolvedLenient {
                    path,
                    existing_file: existing_file && missing.is_empty(),
                });
            }
            Err(_) => match (probe.file_name(), probe.parent()) {
                (Some(name), Some(up)) if !name.is_empty() => {
                    missing.push(name.to_os_string());
                    probe = up;
                }
                _ => return Err("找不到可用的上级目录".into()),
            },
        }
    }
}

/// 规范化后的路径在不在边界里。Windows 上大小写不敏感，比较前折成小写。
fn path_within(path: &Path, boundary: &Path) -> bool {
    let path = fold(path);
    let boundary = fold(boundary);
    Path::new(&path).starts_with(Path::new(&boundary))
}

fn fold(path: &Path) -> String {
    let mut s = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    // `canonicalize()` 回来带 `\\?\` 前缀，边界有时是普通写法；比较前统一去掉。
    if let Some(rest) = s.strip_prefix("\\\\?\\unc\\") {
        s = format!("\\\\{rest}");
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        s = rest.to_string();
    }
    s
}

/// 两个路径是不是同一个位置（忽略大小写和 `\\?\` 前缀）。
pub fn same_path(a: &Path, b: &Path) -> bool {
    fold(a) == fold(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: PermissionMode, boundary: &Path) -> MediaPolicy {
        MediaPolicy {
            mode,
            boundary: Some(boundary.to_path_buf()),
        }
    }

    #[test]
    fn readonly_rejects_every_output_dir() {
        let dir = std::env::temp_dir();
        let err = check_output_dir(
            Some("somewhere"),
            &policy(PermissionMode::ReadOnly, &dir),
        )
        .unwrap_err();
        assert!(err.message().contains("仅可查看"), "{err}");
    }

    #[test]
    fn default_rejects_outside_and_accepts_inside() {
        let base = std::env::temp_dir().join(format!("kivai-media-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let inside = base.join("out");
        let check = check_output_dir(
            Some(inside.to_str().unwrap()),
            &policy(PermissionMode::Default, &base),
        )
        .unwrap();
        assert!(matches!(check, OutputDirCheck::Ready { .. }));

        let outside = std::env::temp_dir().join("kivai-media-outside");
        let err = check_output_dir(
            Some(outside.to_str().unwrap()),
            &policy(PermissionMode::Default, &base),
        )
        .unwrap_err();
        assert!(err.message().contains("不在当前项目目录"), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn full_allows_anywhere() {
        let base = std::env::temp_dir();
        let out = base.join(format!("kivai-media-full-{}", uuid::Uuid::new_v4()));
        let check = check_output_dir(
            Some(out.to_str().unwrap()),
            &policy(PermissionMode::Full, &base),
        )
        .unwrap();
        assert!(matches!(check, OutputDirCheck::Ready { .. }));
    }

    #[test]
    fn title_is_short_and_flat() {
        assert_eq!(title_from("  一只猫\n在窗边  ", "图"), "一只猫 在窗边");
        let long = "字".repeat(TITLE_CHARS + 5);
        assert!(title_from(&long, "图").ends_with('…'));
    }
}
