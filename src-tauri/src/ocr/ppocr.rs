//! PP-OCR mobile 的 ONNX 前端/后处理。
//!
//! 三件套和 PaddleOCR 的 mobile 导出对齐：
//! - **det**（DBNet）：`x` → 概率图；阈值化后按连通域取文本框，再按比例外扩；
//! - **cls**：把每个框缩到 48 高，判断要不要转 180°；
//! - **rec**（CTC）：框缩到 48 高、右侧补零到 320 宽，贪心解码后查字典。
//!
//! 不引入 ndarray/tract：张量直接按 NCHW 平铺成 `Vec<f32>`，和 `sensevoice.rs`
//! 一样复用进程内唯一的 `ort` 环境。模型只在本机跑，图片不落盘、不出网。
//!
//! 这一版只做**轴对齐文本框**：DB 的旋转框统一收回水平矩形，扫描件和截图够用；
//! 大幅倾斜的拍照页识别质量会差一些，属于已知上限。

use crate::deep::extension::manifest::OcrSpec;
use crate::document::PageOcr;
use image::{imageops, DynamicImage, RgbImage};
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 检测阶段的长边上限（PaddleOCR mobile 的默认值）。
const DET_LIMIT: u32 = 960;
/// 概率图阈值：低于它的像素不算文字。
const DET_THRESHOLD: f32 = 0.3;
/// 一个连通域的平均概率低于它就不要了，压掉背景噪声。
const BOX_THRESHOLD: f32 = 0.5;
/// DBNet 的外扩比例：文字概率图通常比字形窄一圈。
const UNCLIP_RATIO: f32 = 1.5;
/// 去掉小于这个尺寸的连通域（像素，检测图坐标）。
const MIN_BOX_PX: u32 = 3;
/// 识别输入高度。
const REC_HEIGHT: u32 = 48;
/// 识别输入宽度。长行会被压到 320 宽，这是 mobile 模型的训练宽度。
const REC_WIDTH: u32 = 320;
/// 方向分类输入高度/宽度。PP-OCRv5 用的 PP-LCNet 文本行方向模型是 80×160，
/// 不是旧版 PP-OCRv2 方向模型的 48×192——写错了输入尺寸会直接推理失败。
const CLS_HEIGHT: u32 = 80;
const CLS_WIDTH: u32 = 160;
/// 一页最多认多少行，防止一张噪点图拖死识别。
const MAX_LINES: usize = 200;
/// 一行识别的平均置信度低于它就丢掉。
const REC_THRESHOLD: f32 = 0.3;

/// 检测模型用 ImageNet 归一化（PaddleOCR det 的默认配置）。
const DET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const DET_STD: [f32; 3] = [0.229, 0.224, 0.225];
/// 方向分类和识别模型用 0.5/0.5（PaddleOCR cls/rec 的默认配置，别和 det 混用）。
const CLS_MEAN: [f32; 3] = [0.5, 0.5, 0.5];
const CLS_STD: [f32; 3] = [0.5, 0.5, 0.5];

/// 一个识别包在宿主里的实例。会话在第一次识别时载入，之后常驻；
/// `Mutex` 同时保证同一份模型不会并发跑推理（CPU 上并发只会互相抢核）。
pub struct PpOcr {
    spec: OcrSpec,
    root: PathBuf,
    sessions: Mutex<Option<Sessions>>,
}

struct Sessions {
    det: Session,
    cls: Session,
    rec: Session,
    det_input: String,
    cls_input: String,
    rec_input: String,
    dict: Vec<String>,
}

impl PpOcr {
    pub fn new(spec: OcrSpec, root: PathBuf) -> Self {
        Self {
            spec,
            root,
            sessions: Mutex::new(None),
        }
    }

    fn sessions(&self) -> Result<std::sync::MutexGuard<'_, Option<Sessions>>, String> {
        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| "识别引擎的内部锁坏了，重启 Kivai 后再试。".to_string())?;
        if guard.is_none() {
            *guard = Some(load_sessions(&self.spec, &self.root)?);
        }
        Ok(guard)
    }
}

impl PageOcr for PpOcr {
    fn recognize(&self, image: &DynamicImage) -> Result<String, String> {
        if image.width() == 0 || image.height() == 0 {
            return Ok(String::new());
        }
        let mut guard = self.sessions()?;
        let sessions = guard.as_mut().expect("刚载入过");
        sessions.recognize(image)
    }
}

impl Sessions {
    fn recognize(&mut self, image: &DynamicImage) -> Result<String, String> {
        let rgb = image.to_rgb8();
        let (orig_w, orig_h) = (rgb.width(), rgb.height());
        let det = preprocess_det(&rgb);
        let (shape, data) = {
            let tensor = Tensor::<f32>::from_array((
                vec![1i64, 3, det.height as i64, det.width as i64],
                det.data,
            ))
            .map_err(|e| format!("构造检测张量失败：{e}"))?;
            let feeds: Vec<(&str, SessionInputValue<'_>)> =
                vec![(self.det_input.as_str(), tensor.into())];
            let outputs = self
                .det
                .run(feeds)
                .map_err(|e| format!("文字检测推理失败：{e}"))?;
            let (shape, values) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("读取文字检测输出失败：{e}"))?;
            (shape.to_vec(), values.to_vec())
        };
        let boxes = det_boxes(
            &data,
            &shape,
            det.width,
            det.height,
            orig_w,
            orig_h,
        )?;
        if boxes.is_empty() {
            return Ok(String::new());
        }

        let rows = group_rows(boxes);
        let mut out: Vec<String> = Vec::new();
        for row in rows {
            let mut parts: Vec<String> = Vec::new();
            for text_box in row {
                let x0 = text_box.x0.floor().max(0.0) as u32;
                let y0 = text_box.y0.floor().max(0.0) as u32;
                let x1 = text_box.x1.ceil().min(orig_w as f32) as u32;
                let y1 = text_box.y1.ceil().min(orig_h as f32) as u32;
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                let mut crop = image.crop_imm(x0, y0, x1 - x0, y1 - y0);
                if self.needs_rotate(&crop)? {
                    crop = crop.rotate180();
                }
                if let Some(text) = self.recognize_line(&crop)? {
                    parts.push(text);
                }
            }
            let line = join_fragments(&parts);
            if !line.is_empty() {
                out.push(line);
                if out.len() >= MAX_LINES {
                    break;
                }
            }
        }
        Ok(out.join("\n"))
    }

    fn needs_rotate(&mut self, crop: &DynamicImage) -> Result<bool, String> {
        let rgb = crop.to_rgb8();
        let (width, height) = (rgb.width(), rgb.height());
        if width == 0 || height == 0 {
            return Ok(false);
        }
        // PaddleOCR 只在明显横长时做方向判断；近似方形的块交给识别阶段。
        if (width as f32 / height as f32) < 1.5 {
            return Ok(false);
        }
        let target_w = ((CLS_HEIGHT as f32 * width as f32 / height as f32).ceil() as u32)
            .clamp(1, CLS_WIDTH);
        let resized = imageops::resize(&rgb, target_w, CLS_HEIGHT, imageops::FilterType::Triangle);
        let mut data = vec![0.0f32; 3 * CLS_WIDTH as usize * CLS_HEIGHT as usize];
        fill_chw(
            &mut data,
            &resized,
            CLS_WIDTH,
            CLS_HEIGHT,
            &CLS_MEAN,
            &CLS_STD,
        );
        let tensor = Tensor::<f32>::from_array((
            vec![1i64, 3, CLS_HEIGHT as i64, CLS_WIDTH as i64],
            data,
        ))
        .map_err(|e| format!("构造方向张量失败：{e}"))?;
        let feeds: Vec<(&str, SessionInputValue<'_>)> =
            vec![(self.cls_input.as_str(), tensor.into())];
        let outputs = self
            .cls
            .run(feeds)
            .map_err(|e| format!("方向分类推理失败：{e}"))?;
        let (shape, values) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("读取方向分类输出失败：{e}"))?;
        if values.len() < 2 {
            return Err(format!("方向分类输出只有 {} 个数：{shape:?}。", values.len()));
        }
        Ok(values[1] > values[0])
    }

    fn recognize_line(&mut self, crop: &DynamicImage) -> Result<Option<String>, String> {
        let rgb = crop.to_rgb8();
        let (width, height) = (rgb.width(), rgb.height());
        if width == 0 || height == 0 {
            return Ok(None);
        }
        let resized_w = ((REC_HEIGHT as f32 * width as f32 / height as f32).ceil() as u32)
            .clamp(1, REC_WIDTH);
        let resized = imageops::resize(
            &rgb,
            resized_w,
            REC_HEIGHT,
            imageops::FilterType::Triangle,
        );
        let mut data = vec![0.0f32; 3 * REC_WIDTH as usize * REC_HEIGHT as usize];
        fill_chw(
            &mut data,
            &resized,
            REC_WIDTH,
            REC_HEIGHT,
            &CLS_MEAN,
            &CLS_STD,
        );
        let tensor = Tensor::<f32>::from_array((
            vec![1i64, 3, REC_HEIGHT as i64, REC_WIDTH as i64],
            data,
        ))
        .map_err(|e| format!("构造识别张量失败：{e}"))?;
        let feeds: Vec<(&str, SessionInputValue<'_>)> =
            vec![(self.rec_input.as_str(), tensor.into())];
        let outputs = self
            .rec
            .run(feeds)
            .map_err(|e| format!("文字识别推理失败：{e}"))?;
        let (shape, logits) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("读取文字识别输出失败：{e}"))?;
        decode_line(shape, logits, &self.dict)
    }
}

fn load_sessions(spec: &OcrSpec, root: &Path) -> Result<Sessions, String> {
    let det_path = root.join(&spec.det);
    let cls_path = root.join(&spec.cls);
    let rec_path = root.join(&spec.rec);
    let dict_path = root.join(&spec.dict);
    verify_sha256(&det_path, spec.det_sha256.as_deref(), "检测模型")?;
    verify_sha256(&cls_path, spec.cls_sha256.as_deref(), "方向模型")?;
    verify_sha256(&rec_path, spec.rec_sha256.as_deref(), "识别模型")?;

    let env = crate::embedding::builtin::voice_environment().map_err(|e| e.to_string())?;
    let det = load_session(env, &det_path, "检测模型")?;
    let cls = load_session(env, &cls_path, "方向模型")?;
    let rec = load_session(env, &rec_path, "识别模型")?;
    let dict = load_dict(&dict_path)?;
    Ok(Sessions {
        det_input: input_name(&det),
        cls_input: input_name(&cls),
        rec_input: input_name(&rec),
        det,
        cls,
        rec,
        dict,
    })
}

fn load_session(
    env: &'static ort::environment::Environment,
    path: &Path,
    label: &str,
) -> Result<Session, String> {
    Session::builder(env)
        .map_err(|e| format!("创建{label}会话失败：{e}"))?
        .with_intra_threads(
            std::thread::available_parallelism()
                .map(|n| (n.get() / 2).clamp(1, 4))
                .unwrap_or(2),
        )
        .map_err(|e| format!("设置{label}线程数失败：{e}"))?
        .commit_from_file(path)
        .map_err(|e| format!("加载{label}失败（{}）：{e}", path.display()))
}

fn input_name(session: &Session) -> String {
    session
        .inputs()
        .first()
        .map(|input| input.name().to_string())
        .unwrap_or_else(|| "x".to_string())
}

fn verify_sha256(path: &Path, expected: Option<&str>, label: &str) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path)
        .map_err(|e| format!("读取{label}失败（{}）：{e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if actual != expected {
        return Err(format!(
            "{label}校验不通过：清单写的是 {expected}，文件实际是 {actual}。\
             模型可能被改动或下载不完整，请重新获取。"
        ));
    }
    Ok(())
}

fn load_dict(path: &Path) -> Result<Vec<String>, String> {
    let content = std::fs::read(path)
        .map_err(|e| format!("读取识别字典失败（{}）：{e}", path.display()))?;
    // 字典通常是 UTF-8，但也见过带 BOM 的导出；只在有 BOM 时按 UTF-8 解。
    let content = String::from_utf8_lossy(&content);
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let mut dict = Vec::new();
    for line in content.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        dict.push(line.to_string());
    }
    if dict.is_empty() {
        return Err("识别字典是空的。".into());
    }
    Ok(dict)
}

struct DetInput {
    data: Vec<f32>,
    width: u32,
    height: u32,
}

fn preprocess_det(rgb: &RgbImage) -> DetInput {
    let (orig_w, orig_h) = (rgb.width(), rgb.height());
    let longest = orig_w.max(orig_h) as f32;
    let ratio = if longest > DET_LIMIT as f32 {
        DET_LIMIT as f32 / longest
    } else {
        1.0
    };
    let mut width = ((orig_w as f32 * ratio).round() as u32).max(32);
    let mut height = ((orig_h as f32 * ratio).round() as u32).max(32);
    width = width.div_ceil(32) * 32;
    height = height.div_ceil(32) * 32;
    // 极端长条图：长边压到 960 后短边至少 32，已经由上面的 max 保证。
    width = width.min(DET_LIMIT.max(32));
    height = height.min(DET_LIMIT.max(32));

    let resized = imageops::resize(rgb, width, height, imageops::FilterType::Triangle);
    let mut data = vec![0.0f32; 3 * width as usize * height as usize];
    fill_chw(&mut data, &resized, width, height, &DET_MEAN, &DET_STD);
    DetInput {
        data,
        width,
        height,
    }
}

/// 把 RGB 图按 NCHW 平铺并归一化。`dst` 的宽高是目标张量的宽高，图只填左上角，
/// 其余位置保持 0（Paddle 在归一化之后补零，对应灰色 127.5）。
///
/// **通道要倒成 BGR**：PP-OCR 的模型是 PaddleOCR 用 OpenCV 读图训练的，张量里
/// 通道 0 是蓝、2 是红；归一化常数也按这个顺序生效（det 的 ImageNet 均值不是
/// 对称的，RGB 顺序会把它套错通道）。`image` 解码出来是 RGB，所以在写入时换序。
fn fill_chw(
    dst: &mut [f32],
    rgb: &RgbImage,
    target_w: u32,
    target_h: u32,
    mean: &[f32; 3],
    std: &[f32; 3],
) {
    let (w, h) = (rgb.width(), rgb.height());
    let plane = target_w as usize * target_h as usize;
    for y in 0..h.min(target_h) {
        for x in 0..w.min(target_w) {
            let pixel = rgb.get_pixel(x, y);
            let index = y as usize * target_w as usize + x as usize;
            for c in 0..3 {
                dst[c * plane + index] =
                    (pixel[2 - c] as f32 / 255.0 - mean[c]) / std[c];
            }
        }
    }
}

/// 概率图 → 文本框。`shape` 用来兼容 `[1,1,H,W]` 和 `[1,H,W]` 两种导出。
fn det_boxes(
    data: &[f32],
    shape: &[i64],
    det_w: u32,
    det_h: u32,
    orig_w: u32,
    orig_h: u32,
) -> Result<Vec<TextBox>, String> {
    if shape.len() < 2 {
        return Err(format!("文字检测输出维度不对：{shape:?}。"));
    }
    let h = shape[shape.len() - 2].max(0) as usize;
    let w = shape[shape.len() - 1].max(0) as usize;
    if h == 0 || w == 0 || data.len() < h * w {
        return Err(format!(
            "文字检测输出长度和维度对不上：{shape:?}，共 {} 个数。",
            data.len()
        ));
    }
    // 多数导出已经在模型里做了 sigmoid；少数给的是 logits，按取值范围兜一下。
    let needs_sigmoid = data
        .iter()
        .take(h * w)
        .any(|value| !(0.0..=1.0).contains(value));
    let prob = |index: usize| -> f32 {
        let value = data[index];
        if needs_sigmoid {
            1.0 / (1.0 + (-value).exp())
        } else {
            value
        }
    };

    let mut mask = vec![0u8; h * w];
    for (index, slot) in mask.iter_mut().enumerate() {
        if prob(index) >= DET_THRESHOLD {
            *slot = 1;
        }
    }

    let mut visited = vec![false; h * w];
    let mut out = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for start in 0..h * w {
        if mask[start] == 0 || visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push(start);
        let (mut min_x, mut min_y, mut max_x, mut max_y) =
            (usize::MAX, usize::MAX, 0usize, 0usize);
        let mut count = 0usize;
        let mut sum = 0.0f32;
        while let Some(index) = stack.pop() {
            let (x, y) = (index % w, index / w);
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            count += 1;
            sum += prob(index);
            // 4 邻域：文字笔画是连着的，8 邻域容易把相邻行粘起来。
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx >= w || ny >= h {
                    continue;
                }
                let next = ny * w + nx;
                if mask[next] == 1 && !visited[next] {
                    visited[next] = true;
                    stack.push(next);
                }
            }
        }
        if count == 0 {
            continue;
        }
        let score = sum / count as f32;
        let bw = (max_x - min_x + 1) as u32;
        let bh = (max_y - min_y + 1) as u32;
        if score < BOX_THRESHOLD || bw < MIN_BOX_PX || bh < MIN_BOX_PX {
            continue;
        }

        // 检测图 → 原图坐标。
        let sx = orig_w as f32 / det_w as f32;
        let sy = orig_h as f32 / det_h as f32;
        let mut x0 = min_x as f32 * sx;
        let mut y0 = min_y as f32 * sy;
        let mut x1 = (max_x + 1) as f32 * sx;
        let mut y1 = (max_y + 1) as f32 * sy;

        // DBNet 外扩：距离 = 面积 × 比例 / 周长。
        let box_w = (x1 - x0).max(1.0);
        let box_h = (y1 - y0).max(1.0);
        let distance = UNCLIP_RATIO * (box_w * box_h) / (2.0 * (box_w + box_h));
        x0 = (x0 - distance).max(0.0);
        y0 = (y0 - distance).max(0.0);
        x1 = (x1 + distance).min(orig_w as f32);
        y1 = (y1 + distance).min(orig_h as f32);
        if x1 - x0 < 2.0 || y1 - y0 < 2.0 {
            continue;
        }
        out.push(TextBox { x0, y0, x1, y1 });
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct TextBox {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl TextBox {
    fn center_y(&self) -> f32 {
        (self.y0 + self.y1) / 2.0
    }

    fn height(&self) -> f32 {
        (self.y1 - self.y0).abs().max(1.0)
    }
}

/// 按纵向位置聚成行，行内按 x 排序。容差取框高的一半，避免同一行文字
/// 因为字形高低被拆成两行。
fn group_rows(mut boxes: Vec<TextBox>) -> Vec<Vec<TextBox>> {
    boxes.sort_by(|a, b| {
        a.center_y()
            .total_cmp(&b.center_y())
            .then(a.x0.total_cmp(&b.x0))
    });
    struct Row {
        sum_y: f32,
        count: usize,
        items: Vec<TextBox>,
    }
    let mut rows: Vec<Row> = Vec::new();
    for text_box in boxes {
        let cy = text_box.center_y();
        let tolerance = text_box.height() * 0.5;
        let found = rows
            .iter_mut()
            .find(|row| (row.sum_y / row.count as f32 - cy).abs() <= tolerance);
        match found {
            Some(row) => {
                row.sum_y += cy;
                row.count += 1;
                row.items.push(text_box);
            }
            None => rows.push(Row {
                sum_y: cy,
                count: 1,
                items: vec![text_box],
            }),
        }
    }
    rows.sort_by(|a, b| (a.sum_y / a.count as f32).total_cmp(&(b.sum_y / b.count as f32)));
    for row in &mut rows {
        row.items.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    }
    rows.into_iter().map(|row| row.items).collect()
}

/// CTC 贪心解码。字典下标 0 是 blank，之后依次对应字典行，最后一项是空格。
///
/// 有些导出在最后一维上给 logits 而不是概率；只有均值明显不在 [0,1] 时才按
/// softmax 算置信度，避免把正常的低概率行误判成 0。
fn decode_line(shape: &[i64], logits: &[f32], dict: &[String]) -> Result<Option<String>, String> {
    if shape.len() < 2 {
        return Err(format!("文字识别输出维度不对：{shape:?}。"));
    }
    let time_steps = shape[shape.len() - 2].max(0) as usize;
    let classes = shape[shape.len() - 1].max(0) as usize;
    if time_steps == 0 || classes == 0 || logits.len() < time_steps * classes {
        return Err(format!(
            "文字识别输出长度和维度对不上：{shape:?}，共 {} 个数。",
            logits.len()
        ));
    }

    let mut text = String::new();
    let mut previous = 0usize;
    let mut confidence = 0.0f32;
    let mut chars = 0usize;
    let mut softmax_needed: Option<bool> = None;
    for step in 0..time_steps {
        let row = &logits[step * classes..(step + 1) * classes];
        let (best, &best_value) = row
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .expect("classes > 0");
        if best != 0 && best != previous {
            let ch = if best <= dict.len() {
                dict[best - 1].clone()
            } else if best == dict.len() + 1 {
                " ".to_string()
            } else {
                String::new()
            };
            if !ch.is_empty() {
                text.push_str(&ch);
                chars += 1;
                let need = *softmax_needed.get_or_insert(!(0.0..=1.0).contains(&best_value));
                confidence += if need {
                    let max = best_value;
                    let sum: f32 = row.iter().map(|value| (value - max).exp()).sum();
                    1.0 / sum
                } else {
                    best_value
                };
            }
        }
        previous = best;
    }
    if chars == 0 {
        return Ok(None);
    }
    if (confidence / chars as f32) < REC_THRESHOLD {
        return Ok(None);
    }
    Ok(Some(text))
}

/// 同一行的碎片拼接：中文之间不加空格，英文/数字之间补一个空格。
fn join_fragments(parts: &[String]) -> String {
    let mut out = String::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let (Some(prev), Some(next)) = (out.chars().last(), part.chars().next()) {
            if !is_cjk(prev) && !is_cjk(next) {
                out.push(' ');
            }
        }
        out.push_str(part);
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
            | 0x3000..=0x303F
            | 0xFF00..=0xFFEF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctc_drops_blanks_and_repeats() {
        // 3 类：blank=0，字典 ["a","b"]；帧 1,1,0,2,2,1 → "aba"
        let dict = vec!["a".to_string(), "b".to_string()];
        let mut logits = Vec::new();
        for token in [1usize, 1, 0, 2, 2, 1] {
            let mut row = vec![0.01f32; 3];
            row[token] = 0.98;
            logits.extend(row);
        }
        let out = decode_line(&[1, 6, 3], &logits, &dict).unwrap();
        assert_eq!(out.as_deref(), Some("aba"));
    }

    #[test]
    fn grouped_rows_read_left_to_right() {
        let boxes = vec![
            TextBox { x0: 100.0, y0: 10.0, x1: 150.0, y1: 30.0 },
            TextBox { x0: 10.0, y0: 11.0, x1: 60.0, y1: 31.0 },
            TextBox { x0: 10.0, y0: 60.0, x1: 60.0, y1: 80.0 },
        ];
        let rows = group_rows(boxes);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].x0, 10.0);
        assert_eq!(rows[0][1].x0, 100.0);
    }

    #[test]
    fn fragments_join_without_spaces_between_cjk() {
        assert_eq!(
            join_fragments(&["你好".into(), "世界".into()]),
            "你好世界"
        );
        assert_eq!(
            join_fragments(&["Hello".into(), "world".into()]),
            "Hello world"
        );
    }

    #[test]
    fn dictionary_loader_keeps_character_lines_and_skips_crlf() {
        let path = std::env::temp_dir().join(format!(
            "kivai-ocr-dict-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::write(&path, "a\r\n中\r\n").expect("write");
        let dict = load_dict(&path).expect("dict");
        assert_eq!(dict, vec!["a".to_string(), "中".to_string()]);
        let _ = std::fs::remove_file(path);
    }
}
