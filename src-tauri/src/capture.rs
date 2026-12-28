//! 截图与图片编解码。
//!
//! 这一层只做两件事，碰不到数据库、也碰不到 agent：
//!
//! 1. **按窗口截一张图**：目标定位复用 `deep::tools::ui` 的精确匹配
//!    （标题逐字、pid 可选），像素由 Win32 GDI 取；
//! 2. **读一张图片文件**：解码、检查尺寸、必要时缩放，再编码成两家视觉接口都认的
//!    PNG/JPEG。
//!
//! 输出统一是 [`CapturedImage`]：完整图 + 缩略图 + 一行说明。谁拿它去发请求、
//! 谁拿它落库，这里都不管。
//!
//! ## 为什么截图不用 UIA 的 `ElementInfo.hwnd`
//!
//! 那个字符串是为了「给人看/给模型看」拼出来的（`Handle(0x...)`），解析它等于
//! 把显示用的东西当句柄用。这里重新从 `UIElement` 取一次原生句柄，并且在截之前
//! 用 `IsWindow` + pid 复核——窗口关掉之后句柄会被系统复用，不复核就可能截到
//! 另一个进程的窗口。
//!
//! ## 为什么空白检测和前台兜底
//!
//! `PrintWindow(PW_RENDERFULLCONTENT)` 对大多数窗口够了，但少数 GPU 独占渲染的
//! 窗口会返回一张全黑。这时才看 `GetForegroundWindow`：**只有目标本来就在前台**
//! 才从屏幕 DC `BitBlt`（屏幕内容就是它）；不在前台就不截——既不改用户焦点，
//! 也避免把盖在上面的别的窗口当成目标。失败文案会让模型先把窗口切到前台。

use crate::deep::tools::ui::{self, WindowQuery};
use crate::tools::ToolFailure;
use image::{DynamicImage, ImageFormat, RgbImage};
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HGDIOBJ,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
};

/// 发给模型的图，长边最多这么大。
///
/// 和 Claude/GPT 系视觉接口的常见上限同一档：再大既不会多看出细节，又会把
/// base64 撑成几 MB。截图先缩到这个尺寸，读文件时只有超过它才重编码。
pub const MAX_EDGE: u32 = 1568;

/// 界面缩略图的长边。只是让人回看「它看了什么」，不需要清晰到能读小字。
pub const THUMB_EDGE: u32 = 480;

/// 缩略图 JPEG 质量。
const THUMB_QUALITY: u8 = 80;

/// 一次读图片文件的上限（字节）。超过就不解码——解码本身才是占内存的那一步。
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// 解码前的像素数上限，防解压炸弹（一张几百 KB 的 PNG 可以解出几 GB）。
pub const MAX_PIXELS: u64 = 40_000_000;

/// 截图窗口的边长上限。再大不是「看一个窗口」，而且 GDI 位图会一次吃掉几百 MB。
const MAX_WINDOW_EDGE: i32 = 8000;

/// 截图/读图这条路的超时（和 UI 工具同一档）。
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// 这张图是怎么来的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// 标题 + pid 是落库时给人看的身份（截图那一刻复核过）。
    Screenshot { title: String, pid: u32 },
    File,
    /// 用户自己通过输入框加的图（文件选择器 / 拖拽 / 粘贴）。
    ///
    /// 和 `File`（模型用 `kivai_read_image` 读的）分开，是因为它们回放的规矩不同：
    /// `File`/`Screenshot` 只属于它取回的那一轮，下一轮不再发（见 `turn::prepare`）；
    /// 用户加的图是**用户说的话的一部分**，后面追问「这张图里……」得还看得见。
    UserAttachment,
    /// 图像模型生成的图。
    ///
    /// 它**只给用户看、只落库**，不回灌给对话模型：很多对话模型不收图片输入，
    /// 回灌会让整轮 400（正好违背「媒体走不通就继续普通对话」）。下一轮也不会
    /// 自动成为参考图，用户要改它得重新附图。
    Generated,
}

impl ImageSource {
    /// 落 `message_images.source` 的那一列。
    pub fn as_str(&self) -> &'static str {
        match self {
            ImageSource::Screenshot { .. } => "screenshot",
            ImageSource::File => "file",
            ImageSource::UserAttachment => "attachment",
            ImageSource::Generated => "generated",
        }
    }
}

/// 界面查看用的原图。
///
/// 和发给模型的那份分开存：模型接口对长边有上限（[`MAX_EDGE`]），但界面查看
/// 不该被这个上限限制。只有模型副本确实缩过、或者原格式不是 PNG/JPEG 时才有
/// 这一份；[`CapturedImage::original`] 为 `None` 表示“模型副本就是原图”，不必
/// 再存第二份。
#[derive(Debug, Clone)]
pub struct OriginalImage {
    /// 界面直接能显示的 MIME（PNG / JPEG / GIF / WebP / BMP）。
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

/// 一张图落盘之后的三份文件。
///
/// 数据库只存这里的路径和元数据，不再存字节。模型副本和缩略图**永远**在默认
/// 媒体目录（`<媒体根>/images/<会话 id>/`），所以删会话/清空对话时跟着删；
/// 用户指定目录里的那份是产出，`external = true`，不跟着会话走。
#[derive(Debug, Clone)]
pub struct SavedImageFiles {
    /// 界面查看用的那份（原图；没有原图时就是模型副本）。
    pub path: std::path::PathBuf,
    pub mime: String,
    /// 发给模型的副本。
    pub model_path: std::path::PathBuf,
    pub model_mime: String,
    /// 界面列表用的缩略图。
    pub thumb_path: std::path::PathBuf,
    /// `path` 在不在用户指定的目录里。
    pub external: bool,
    /// 登记产出用的标题（只有 `external` 时有）。
    pub output_title: Option<String>,
}

/// 一张已经处理好的图：可以直接进请求、进数据库、进界面。
#[derive(Debug, Clone)]
pub struct CapturedImage {
    pub source: ImageSource,
    /// 「窗口「记事本」（pid 1234，1280×720）」这种一行说明，落库和界面都用它。
    pub caption: String,
    /// 模型副本的 MIME（`image/png` 或 `image/jpeg`）。
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    /// 模型副本（长边不超过 [`MAX_EDGE`]）。
    pub bytes: Vec<u8>,
    /// 界面查看用的原图；`None` = 模型副本本身就是原图。
    pub original: Option<OriginalImage>,
    /// 界面用的缩略图（JPEG）。
    pub thumb: Vec<u8>,
    /// 已经落盘的文件。截图/读图/用户附件在落库时才写盘，这里是 `None`；
    /// 生成图在生成那一刻就写好了（工具要立刻告诉模型到底存在哪儿）。
    pub files: Option<SavedImageFiles>,
}

impl CapturedImage {
    /// 进请求体用的中立形状。base64 在这里算一次：
    /// 同一个 `CapturedImage` 这一轮可能被重发好几轮（每次工具循环都要重发历史），
    /// 所以先转好、别在 `wire_messages` 里反复编码。
    pub fn to_part(&self) -> crate::domain::ImagePart {
        use base64::Engine;
        crate::domain::ImagePart {
            mime: self.mime.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(&self.bytes),
        }
    }
}

/// 截一个窗口。`query` 的语义和 `kivai_ui_*` 完全一样：标题逐字、pid 可选。
pub async fn capture_window(
    query: WindowQuery,
    cancel: CancellationToken,
) -> Result<CapturedImage, ToolFailure> {
    ui::with_ui_value(TIMEOUT, cancel, move |auto, _| capture_with_auto(auto, query)).await
}

fn capture_with_auto(
    auto: &uiautomation::UIAutomation,
    query: WindowQuery,
) -> Result<CapturedImage, ToolFailure> {
    let (element, info) = ui::find_window(auto, &query)?;
    let handle = element.get_native_window_handle().map_err(|e| {
        ToolFailure::failed(format!(
            "找到了窗口「{}」，但拿不到它的原生窗口句柄（{e}）。\
             这个窗口可能刚关掉，先重新列一次窗口。",
            info.title
        ))
    })?;
    let hwnd: HWND = handle.into();

    // 复核：句柄在、pid 没变。窗口关掉之后系统会把同一个句柄发给新窗口，
    // 只认列表那一刻的 pid 才不会被换脸。
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err(ToolFailure::failed(format!(
                "窗口「{}」在截图前关掉了。先重新用 kivai_ui_windows 列一次。",
                info.title
            )));
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != info.pid {
            return Err(ToolFailure::failed(format!(
                "窗口「{}」的进程变了（{} → {}），原来那个窗口可能已经关掉、\
                 句柄被别的窗口接管了。先重新列一次窗口，不要直接重试。",
                info.title, info.pid, pid
            )));
        }
        if IsIconic(hwnd).as_bool() {
            return Err(ToolFailure::failed(format!(
                "窗口「{}」最小化了，截不到画面。先让它恢复（点任务栏或调用 \
                 kivai_ui_act 的 focus_window），再截一次。",
                info.title
            )));
        }
    }

    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut rect).map_err(|e| {
            ToolFailure::failed(format!("读不到窗口「{}」的位置和大小（{e}）。", info.title))
        })?;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 || width > MAX_WINDOW_EDGE || height > MAX_WINDOW_EDGE {
        return Err(ToolFailure::failed(format!(
            "窗口「{}」的大小是 {}×{}，截不了（要求 1～{} 像素）。\
             可能它刚被最小化/关闭，先重新列一次窗口。",
            info.title, width, height, MAX_WINDOW_EDGE
        )));
    }

    let (pixels, used_screen) = unsafe { grab(hwnd, rect, width, height) }.map_err(|why| {
        ToolFailure::failed(format!(
            "窗口「{}」截不到画面：{why}。\
             如果它是 GPU 独占渲染的程序（部分浏览器/播放器/游戏），先把它切到前台\
             再截一次；还不行就告诉用户这个窗口截不了。",
            info.title
        ))
    })?;

    let image = RgbImage::from_raw(width as u32, height as u32, pixels).ok_or_else(|| {
        ToolFailure::failed("截图数据拼不成一张图（内部尺寸对不上），这次没有截到。")
    })?;
    let caption = format!(
        "窗口「{}」（pid {}，{}×{}）{}",
        info.title,
        info.pid,
        width,
        height,
        if used_screen {
            "，从屏幕取景"
        } else {
            ""
        }
    );
    normalize(
        DynamicImage::ImageRgb8(image),
        ImageSource::Screenshot {
            title: info.title,
            pid: info.pid,
        },
        caption,
    )
}

/// 取窗口像素。返回 RGB 缓冲（每像素 3 字节）和「是不是走的屏幕兜底」。
unsafe fn grab(
    hwnd: HWND,
    rect: RECT,
    width: i32,
    height: i32,
) -> std::result::Result<(Vec<u8>, bool), String> {
    struct Dc {
        mem: windows::Win32::Graphics::Gdi::HDC,
        bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
        old: HGDIOBJ,
    }
    impl Drop for Dc {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.mem, self.old);
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                let _ = DeleteDC(self.mem);
            }
        }
    }

    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("拿不到屏幕的设备上下文".into());
        }
        struct ScreenDc(windows::Win32::Graphics::Gdi::HDC);
        impl Drop for ScreenDc {
            fn drop(&mut self) {
                unsafe {
                    ReleaseDC(None, self.0);
                }
            }
        }
        let screen = ScreenDc(screen);

        let mem = CreateCompatibleDC(Some(screen.0));
        if mem.is_invalid() {
            return Err("建不了截图的画布".into());
        }
        let bitmap = CreateCompatibleBitmap(screen.0, width, height);
        if bitmap.is_invalid() {
            let _ = DeleteDC(mem);
            return Err("建不了截图的位图".into());
        }
        let old = SelectObject(mem, HGDIOBJ(bitmap.0));
        let dc = Dc { mem, bitmap, old };

        let first = PrintWindow(hwnd, dc.mem, PRINT_WINDOW_FLAGS(2)); // PW_RENDERFULLCONTENT
        // GetDIBits 要求位图**不在任何 DC 里**（MSDN 明确写了）。先把它换出来，
        // 读像素；走屏幕兜底时再选回去继续画。忘了这一步的表现是每张截图都返回
        // 「读不出位图里的像素」——而且 PrintWindow 显得像成功了。
        SelectObject(dc.mem, dc.old);
        let mut pixels = read_pixels(dc.mem, dc.bitmap, width, height)?;
        if first.as_bool() && !is_blank(&pixels) {
            return Ok((pixels, false));
        }

        // PrintWindow 没给出画面。只有目标本来就在前台时才从屏幕取：
        // 这样既不需要抢焦点，也不会把盖在上面的窗口当成目标。
        if GetForegroundWindow() != hwnd {
            return Err("这个窗口用系统接口取不到画面，而且它现在不在前台".into());
        }
        SelectObject(dc.mem, HGDIOBJ(dc.bitmap.0));
        let blt = BitBlt(
            dc.mem,
            0,
            0,
            width,
            height,
            Some(screen.0),
            rect.left,
            rect.top,
            windows::Win32::Graphics::Gdi::ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
        );
        if blt.is_err() {
            return Err("从屏幕复制画面失败".into());
        }
        SelectObject(dc.mem, dc.old);
        pixels = read_pixels(dc.mem, dc.bitmap, width, height)?;
        if is_blank(&pixels) {
            return Err("从屏幕复制回来也是一张空白图".into());
        }
        Ok((pixels, true))
    }
}

/// 把位图读成 RGB（丢掉 alpha：不少窗口的 alpha 全是 0，留着会被当成全透明）。
unsafe fn read_pixels(
    mem: windows::Win32::Graphics::Gdi::HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    width: i32,
    height: i32,
) -> std::result::Result<Vec<u8>, String> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // 负数 = 从上到下的行序，正好是 image 要的。
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    let lines = unsafe {
        GetDIBits(
            mem,
            bitmap,
            0,
            height as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return Err("读不出位图里的像素".into());
    }
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for px in bgra.chunks_exact(4) {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    Ok(rgb)
}

/// 全黑（PrintWindow 失败时留下的是未初始化的空位图）就当成没截到。
///
/// **只有全黑才算**。一开始这里判的是「所有像素都一样」，但一个纯白的记事本窗口
/// 也是「所有像素都一样」——那会把一次成功的截图白判成失败（还不在前台时就真的
/// 截不到了）。空位图是黑的，纯色窗口是它本来的颜色，这个区别够用。
fn is_blank(rgb: &[u8]) -> bool {
    let Some(first) = rgb.get(..3) else {
        return true;
    };
    rgb.chunks_exact(3).all(|px| px == first) && first.iter().all(|c| *c <= 4)
}

/// 读一张图片文件。`path` 已经过工作目录白名单（调用方用 `Workspace::resolve`）。
pub fn load_image_file(path: &Path) -> Result<CapturedImage, ToolFailure> {
    let meta = std::fs::metadata(path).map_err(|e| {
        ToolFailure::failed(format!("读不到图片「{}」的信息：{e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(ToolFailure::failed(format!(
            "「{}」不是一个文件。",
            path.display()
        )));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "图片「{}」有 {}，超过上限 {}。先缩小它，或者换一张。",
            path.display(),
            crate::tools::human_size(meta.len()),
            crate::tools::human_size(MAX_FILE_BYTES)
        )));
    }

    let bytes = std::fs::read(path)
        .map_err(|e| ToolFailure::failed(format!("读不了「{}」：{e}", path.display())))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    load_image_bytes(&name, bytes)
}

/// 从内存里的字节读一张图（不碰磁盘）。
///
/// 和 [`load_image_file`] 走同一套规则（魔数认格式、像素上限、缩放、缩略图），
/// 只是数据来源不同：输入框粘贴的图没有路径，只能从字节来。
///
/// `bytes` 按值传：PNG/JPEG 且不超尺寸时原样透传，正好省掉一次拷贝。
pub fn load_image_bytes(name: &str, bytes: Vec<u8>) -> Result<CapturedImage, ToolFailure> {
    let reader = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| ToolFailure::failed(format!("认不出「{name}」的图片格式：{e}")))?;
    let format = reader.format().ok_or_else(|| {
        ToolFailure::failed(format!(
            "认不出「{name}」是什么图片格式。支持 PNG / JPEG / GIF / WebP / BMP。"
        ))
    })?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| ToolFailure::failed(format!("读不出「{name}」的尺寸：{e}")))?;
    check_pixels(width, height, name)?;

    let image = image::load_from_memory_with_format(&bytes, format)
        .map_err(|e| ToolFailure::failed(format!("解码「{name}」失败：{e}")))?;

    let caption = if width.max(height) <= MAX_EDGE {
        format!("图片「{name}」（{width}×{height}）")
    } else {
        format!("图片「{name}」（原图 {width}×{height}，已缩小）")
    };
    normalize_file(image, format, bytes, caption)
}

/// 图像模型生成的一张图。
///
/// 和读文件走同一套校验（格式魔数、像素上限、缩放、缩略图），只把来源换成
/// [`ImageSource::Generated`]。生成接口偶尔会用 200 返回一段错误页或空内容，
/// 所以这里**必须**真解码一次，不能看到 url 就当成功。
pub fn from_generated(
    bytes: Vec<u8>,
    caption: impl Into<String>,
) -> Result<CapturedImage, ToolFailure> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ToolFailure::failed(format!(
            "生成的图片有 {}，超过上限 {}。",
            crate::tools::human_size(bytes.len() as u64),
            crate::tools::human_size(MAX_FILE_BYTES)
        )));
    }
    let mut img = load_image_bytes("生成的图片", bytes)?;
    img.source = ImageSource::Generated;
    img.caption = caption.into();
    Ok(img)
}

/// 给文字识别用：解码**原尺寸**的图片（不缩到模型长边上限）。
///
/// 和读图那条路的区别只有一点：OCR 要的是原始像素，缩小会把小字糊掉。魔数、
/// 像素上限（防解压炸弹）和错误文案仍然共用同一条判据。
pub fn decode_image_for_ocr(
    name: &str,
    bytes: &[u8],
) -> Result<image::DynamicImage, ToolFailure> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| ToolFailure::failed(format!("认不出「{name}」的图片格式：{e}")))?;
    let format = reader.format().ok_or_else(|| {
        ToolFailure::failed(format!(
            "认不出「{name}」是什么图片格式。支持 PNG / JPEG / GIF / WebP / BMP。"
        ))
    })?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| ToolFailure::failed(format!("读不出「{name}」的尺寸：{e}")))?;
    check_pixels(width, height, name)?;
    image::load_from_memory_with_format(bytes, format)
        .map_err(|e| ToolFailure::failed(format!("解码「{name}」失败：{e}")))
}

/// 解码前的像素数检查。单独一个函数是为了能离线测边界：造一张 4000 万像素的
/// 真图要几百 MB 内存，而这里要防的恰恰就是那一步。
fn check_pixels(width: u32, height: u32, name: &str) -> Result<(), ToolFailure> {
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ToolFailure::failed(format!(
            "图片「{name}」有 {width}×{height}，像素太多（上限 {} 万像素）。先缩小它再读。",
            MAX_PIXELS / 10_000
        )));
    }
    Ok(())
}

/// 文件图片：PNG/JPEG 且不超尺寸就原样透传（避免重编码掉画质），否则统一转 PNG。
fn normalize_file(
    image: DynamicImage,
    format: ImageFormat,
    original: Vec<u8>,
    caption: String,
) -> Result<CapturedImage, ToolFailure> {
    let (width, height) = (image.width(), image.height());
    let pass_through = matches!(format, ImageFormat::Png | ImageFormat::Jpeg)
        && width.max(height) <= MAX_EDGE;
    // 缩略图在移动 `image` 之前生成——它本来就缩到 480px，用原图还是缩放后的图
    // 结果一样，但先做就不用把 `image` 克隆一份
    let thumb = encode_thumb(&image)?;
    // 查看用的原图：透传时模型副本就是原图，不用另存；否则原文件字节就是
    // 界面能做到的最高分辨率。原格式 WebView2 显示不了（TIFF 等）时，才在
    // 原始分辨率上转一次 PNG——同样不缩小。
    let (bytes, mime, display) = if pass_through {
        let mime = if format == ImageFormat::Png {
            "image/png"
        } else {
            "image/jpeg"
        };
        (original, mime, None)
    } else {
        let display = match web_mime(format) {
            Some(mime) => OriginalImage {
                mime,
                bytes: original,
            },
            None => OriginalImage {
                mime: "image/png",
                bytes: encode_png(&image),
            },
        };
        (
            encode_png(&resize_if_needed(image)),
            "image/png",
            Some(display),
        )
    };
    let (out_w, out_h) = image_dimensions(&bytes, mime)?;
    Ok(CapturedImage {
        source: ImageSource::File,
        caption,
        mime,
        width: out_w,
        height: out_h,
        bytes,
        original: display,
        thumb,
        files: None,
    })
}

/// WebView2 能直接显示的图片格式。别的格式（TIFF 等）要转成 PNG 才能给界面看。
fn web_mime(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        ImageFormat::Bmp => Some("image/bmp"),
        _ => None,
    }
}

/// 截图/新编码的图：缩到 [`MAX_EDGE`]，统一 PNG（截图的字比照片更需要无损）。
fn normalize(
    image: DynamicImage,
    source: ImageSource,
    caption: String,
) -> Result<CapturedImage, ToolFailure> {
    // 查看用的原图必须在缩放之前编码：截图/生成的图之后拿不到原始像素了。
    // 本来就是小图时模型副本就是原图，不必多存一份。
    let original = if image.width().max(image.height()) <= MAX_EDGE {
        None
    } else {
        Some(OriginalImage {
            mime: "image/png",
            bytes: encode_png(&image),
        })
    };
    let image = resize_if_needed(image);
    let (width, height) = (image.width(), image.height());
    let bytes = encode_png(&image);
    let thumb = encode_thumb(&image)?;
    Ok(CapturedImage {
        source,
        caption,
        mime: "image/png",
        width,
        height,
        bytes,
        original,
        thumb,
        files: None,
    })
}

fn resize_if_needed(image: DynamicImage) -> DynamicImage {
    if image.width().max(image.height()) <= MAX_EDGE {
        return image;
    }
    image.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Lanczos3)
}

fn encode_png(image: &DynamicImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    // 这里不会失败：PNG 编码器写进内存里的 Vec 不会出 I/O 错；真出错时给一张
    // 空图还不如让调用方看到「没图」——但空 Vec 会被视觉接口拒掉，所以留个
    // 最小合法 PNG 兜底的成本更高，这里直接 unwrap 风险比「静默空图」小。
    image
        .write_to(&mut out, ImageFormat::Png)
        .expect("PNG 编码到内存不会失败");
    out.into_inner()
}

fn encode_thumb(image: &DynamicImage) -> Result<Vec<u8>, ToolFailure> {
    let thumb = image.thumbnail(THUMB_EDGE, THUMB_EDGE).to_rgb8();
    let mut out = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, THUMB_QUALITY)
        .encode_image(&thumb)
        .map_err(|e| ToolFailure::failed(format!("生成缩略图失败：{e}")))?;
    Ok(out.into_inner())
}

/// 从编码后的字节反读尺寸，保证 `CapturedImage` 的 width/height 和真正发出去的那份
/// 一致（透传路径尤其容易在这里写错成「原图尺寸」）。
fn image_dimensions(bytes: &[u8], _mime: &str) -> Result<(u32, u32), ToolFailure> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| ToolFailure::failed(format!("回读图片尺寸失败：{e}")))?;
    reader
        .into_dimensions()
        .map_err(|e| ToolFailure::failed(format!("回读图片尺寸失败：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn sample(w: u32, h: u32) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 255) as u8, (y % 255) as u8, 80]);
        }
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn resize_keeps_aspect_and_caps_long_edge() {
        let out = resize_if_needed(sample(3200, 1600));
        assert_eq!(out.width(), MAX_EDGE);
        assert_eq!(out.height(), MAX_EDGE / 2);
        // 没超的不动
        let same = resize_if_needed(sample(800, 600));
        assert_eq!((same.width(), same.height()), (800, 600));
    }

    #[test]
    fn thumb_fits_the_box_and_decodes() {
        let thumb = encode_thumb(&sample(3200, 1600)).unwrap();
        let decoded = image::load_from_memory(&thumb).unwrap();
        assert!(decoded.width() <= THUMB_EDGE && decoded.height() <= THUMB_EDGE);
        assert_eq!(decoded.width(), THUMB_EDGE);
    }

    #[test]
    fn blank_detection() {
        // 未初始化的位图是黑的
        assert!(is_blank(&[0, 0, 0, 0, 0, 0]));
        assert!(is_blank(&[3, 2, 1, 3, 2, 1]));
        // 有变化就不是空白
        assert!(!is_blank(&[0, 0, 0, 0, 0, 1]));
        // 纯色但**不是黑色**是合法画面（纯白的记事本窗口就是）
        assert!(!is_blank(&[255, 255, 255, 255, 255, 255]));
        assert!(!is_blank(&[9, 9, 9, 9, 9, 9]));
    }

    #[test]
    fn encoded_png_reports_its_real_size() {
        let img = resize_if_needed(sample(2000, 1000));
        let bytes = encode_png(&img);
        assert_eq!(image_dimensions(&bytes, "image/png").unwrap(), (MAX_EDGE, MAX_EDGE / 2));
    }

    /// 像素预算的边界：刚好等于上限可以，多一个像素就不行。
    #[test]
    fn pixel_budget_is_checked_before_decoding() {
        assert!(check_pixels(8000, 5000, "a.png").is_ok(), "正好 4000 万");
        let e = check_pixels(8000, 5001, "a.png").unwrap_err();
        assert!(e.message().contains("像素太多"), "{}", e.message());
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-capture-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 小 PNG 原样透传：不重编码、尺寸和字节都不变，缩略图能解码。
    #[test]
    fn a_small_png_passes_through_byte_for_byte() {
        let dir = temp_dir("png");
        let path = dir.join("tiny.png");
        sample(120, 80).save(&path).unwrap();
        let original = std::fs::read(&path).unwrap();

        let got = load_image_file(&path).unwrap();
        assert_eq!(got.mime, "image/png");
        assert_eq!((got.width, got.height), (120, 80));
        assert_eq!(got.bytes, original, "不超 1568px 的 PNG 不该重编码");
        assert!(got.original.is_none(), "透传时模型副本就是原图，不必另存一份");
        assert_eq!(got.source, ImageSource::File);
        assert!(got.caption.contains("tiny.png"), "{}", got.caption);

        let thumb = image::load_from_memory(&got.thumb).unwrap();
        assert!(thumb.width() <= THUMB_EDGE && thumb.height() <= THUMB_EDGE);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 生成的图走同一套解码/缩放，但来源必须是 `Generated`：它只给用户看，
    /// 不能悄悄变成「模型看过的图」。
    #[test]
    fn generated_images_are_marked_and_reencoded_like_files() {
        let bytes = encode_png(&sample(3200, 100));
        let got = from_generated(bytes, "生成的图片（测试）").unwrap();
        assert_eq!(got.source, ImageSource::Generated);
        assert_eq!(got.source.as_str(), "generated");
        assert_eq!(got.width, MAX_EDGE);
        assert_eq!(got.caption, "生成的图片（测试）");
        assert_eq!(
            image_dimensions(&got.bytes, got.mime).unwrap(),
            (got.width, got.height)
        );
    }

    /// 200 + 一段错误页也是可能的，必须在解码这一步拒掉。
    #[test]
    fn generated_bytes_must_really_be_an_image() {
        let e = from_generated(b"<html>error</html>".to_vec(), "x").unwrap_err();
        assert!(e.message().contains("认不出"), "{}", e.message());
    }

    #[test]
    fn oversized_generated_bytes_are_refused_before_decoding() {
        let bytes = vec![0u8; MAX_FILE_BYTES as usize + 1];
        let e = from_generated(bytes, "x").unwrap_err();
        assert!(e.message().contains("超过上限"), "{}", e.message());
    }

    /// 超长边的图片：缩到 1568 再编码成 PNG，说明里要写「已缩小」。
    #[test]
    fn a_oversized_image_is_scaled_down() {
        let dir = temp_dir("big");
        let path = dir.join("wide.png");
        sample(3200, 100).save(&path).unwrap();

        let got = load_image_file(&path).unwrap();
        assert_eq!(got.width, MAX_EDGE);
        assert!(got.height < 100, "等比缩小：{}", got.height);
        assert!(got.caption.contains("已缩小"), "{}", got.caption);
        // 缩放后的字节本身得是一张能解码的图，尺寸和报告的一致
        assert_eq!(
            image_dimensions(&got.bytes, got.mime).unwrap(),
            (got.width, got.height)
        );
        // 查看用的原图按原始分辨率另存（浏览器能显示的格式存原字节）
        let original = got.original.as_ref().expect("超长边要给界面留一份原图");
        assert_eq!(original.mime, "image/png");
        assert_eq!(
            image_dimensions(&original.bytes, original.mime).unwrap(),
            (3200, 100)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 不是图片的文件要给一句能照着做的失败，而不是解码 panic。
    #[test]
    fn a_text_file_is_rejected_as_not_an_image() {
        let dir = temp_dir("txt");
        let path = dir.join("notes.txt");
        std::fs::write(&path, "这不是图片").unwrap();
        let e = load_image_file(&path).unwrap_err();
        assert!(e.message().contains("认不出"), "{}", e.message());
        let _ = std::fs::remove_dir_all(dir);
    }
}
