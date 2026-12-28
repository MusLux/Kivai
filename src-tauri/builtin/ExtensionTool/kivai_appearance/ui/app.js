const $ = (id) => document.getElementById(id);

/** 后端给「浓度」三项定的默认值，界面上的「默认」按钮也回到这里。 */
const DENSITY_DEFAULTS = { opacity: 0.85, scrim: 0.35, surfaceAlpha: 0.82 };

/**
 * 壁纸在前端就压到位再交给宿主。
 *
 * 宿主最后会把这张图 base64 成 data URL，写进 <html> 的 inline CSS 变量
 * `--kivai-bg-image`；CSS 变量会继承给整棵 DOM 树，几兆的 data URL 会让
 * WebView2 每次样式重算都卡住。所以上传前压到 1920 长边、1.2MB 以内：
 * 整屏壁纸看不出差别，而 base64 只有 ~1.6MB。
 */
const TARGET_EDGE = 1920;
const TARGET_BYTES = 1200 * 1024;
/** 依次尝试的长边；第一档压不到目标就往下缩。 */
const EDGE_STEPS = [1920, 1600, 1280];
/** 同一尺寸下依次降低的编码质量。 */
const QUALITY_STEPS = [0.86, 0.78, 0.7, 0.62, 0.55];

/**
 * 下拉里显示中文名，写成 font-family 的是 value。
 *
 * Kivai 是通用工具，装在别人机器上也可能是同一份清单，所以不按本机裁表：
 * 字族全部列出来，加载时逐个检测（见 resolveFonts），分成「已安装 / 未安装」两组。
 * family 是检测用的字族名，统一用英文名——中文名在非中文 Windows 上解析不出来。
 * 每一条的后备链都留了「Microsoft YaHei」或「SimSun」，中文不会掉到方框。
 */
const FONTS = [
  // ── 中文字体 ──
  { group: "zh", label: "微软雅黑", family: "Microsoft YaHei", value: "Microsoft YaHei, Microsoft YaHei UI, sans-serif" },
  { group: "zh", label: "微软雅黑 Light", family: "Microsoft YaHei Light", value: "Microsoft YaHei Light, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "微软雅黑 UI", family: "Microsoft YaHei UI", value: "Microsoft YaHei UI, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "等线", family: "DengXian", value: "DengXian, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "等线 Light", family: "DengXian Light", value: "DengXian Light, DengXian, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "宋体", family: "SimSun", value: "SimSun, Microsoft YaHei, serif" },
  { group: "zh", label: "新宋体", family: "NSimSun", value: "NSimSun, SimSun, serif" },
  { group: "zh", label: "黑体", family: "SimHei", value: "SimHei, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "楷体", family: "KaiTi", value: "KaiTi, SimSun, serif" },
  { group: "zh", label: "仿宋", family: "FangSong", value: "FangSong, SimSun, serif" },
  { group: "zh", label: "幼圆", family: "YouYuan", value: "YouYuan, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "隶书", family: "LiSu", value: "LiSu, SimSun, serif" },
  { group: "zh", label: "微软正黑体", family: "Microsoft JhengHei", value: "Microsoft JhengHei, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "华文细黑", family: "STXihei", value: "STXihei, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "华文楷体", family: "STKaiti", value: "STKaiti, KaiTi, SimSun, serif" },
  { group: "zh", label: "华文宋体", family: "STSong", value: "STSong, SimSun, serif" },
  { group: "zh", label: "华文中宋", family: "STZhongsong", value: "STZhongsong, SimSun, serif" },
  { group: "zh", label: "华文仿宋", family: "STFangsong", value: "STFangsong, FangSong, SimSun, serif" },
  { group: "zh", label: "华文新魏", family: "STXinwei", value: "STXinwei, KaiTi, SimSun, serif" },
  { group: "zh", label: "华文行楷", family: "STXingkai", value: "STXingkai, KaiTi, SimSun, serif" },
  { group: "zh", label: "华文隶书", family: "STLiti", value: "STLiti, LiSu, SimSun, serif" },
  { group: "zh", label: "华文琥珀", family: "STHupo", value: "STHupo, SimHei, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "华文彩云", family: "STCaiyun", value: "STCaiyun, SimHei, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "方正舒体", family: "FZShuTi", value: "FZShuTi, KaiTi, SimSun, serif" },
  { group: "zh", label: "方正姚体", family: "FZYaoTi", value: "FZYaoTi, SimSun, serif" },
  { group: "zh", label: "思源黑体", family: "Source Han Sans SC", value: "Source Han Sans SC, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "思源宋体", family: "Source Han Serif SC", value: "Source Han Serif SC, SimSun, serif" },
  { group: "zh", label: "Noto Sans SC", family: "Noto Sans SC", value: "Noto Sans SC, Source Han Sans SC, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "Noto Serif SC", family: "Noto Serif SC", value: "Noto Serif SC, Source Han Serif SC, SimSun, serif" },
  { group: "zh", label: "鸿蒙黑体", family: "HarmonyOS Sans SC", value: "HarmonyOS Sans SC, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "小米兰亭", family: "MiSans", value: "MiSans, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "阿里巴巴普惠体", family: "Alibaba PuHuiTi", value: "Alibaba PuHuiTi, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "更纱黑体", family: "Sarasa Gothic SC", value: "Sarasa Gothic SC, Microsoft YaHei, sans-serif" },
  { group: "zh", label: "霞鹜文楷", family: "LXGW WenKai", value: "LXGW WenKai, Microsoft YaHei, sans-serif" },

  // ── 西文与界面字体 ──
  { group: "latin", label: "Segoe UI", family: "Segoe UI", value: "Segoe UI, Microsoft YaHei UI, sans-serif" },
  { group: "latin", label: "Segoe UI Variable", family: "Segoe UI Variable Text", value: "Segoe UI Variable Text, Segoe UI, Microsoft YaHei UI, sans-serif" },
  { group: "latin", label: "Arial", family: "Arial", value: "Arial, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Arial Black", family: "Arial Black", value: "Arial Black, Arial, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Arial Narrow", family: "Arial Narrow", value: "Arial Narrow, Arial, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Tahoma", family: "Tahoma", value: "Tahoma, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Verdana", family: "Verdana", value: "Verdana, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Trebuchet MS", family: "Trebuchet MS", value: "Trebuchet MS, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Calibri", family: "Calibri", value: "Calibri, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Calibri Light", family: "Calibri Light", value: "Calibri Light, Calibri, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Candara", family: "Candara", value: "Candara, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Corbel", family: "Corbel", value: "Corbel, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Bahnschrift", family: "Bahnschrift", value: "Bahnschrift, Segoe UI, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Century Gothic", family: "Century Gothic", value: "Century Gothic, Arial, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Franklin Gothic", family: "Franklin Gothic Medium", value: "Franklin Gothic Medium, Arial Narrow, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Gill Sans MT", family: "Gill Sans MT", value: "Gill Sans MT, Century Gothic, SimSun, sans-serif" },
  { group: "latin", label: "Comic Sans MS", family: "Comic Sans MS", value: "Comic Sans MS, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Impact", family: "Impact", value: "Impact, Arial Black, Microsoft YaHei, sans-serif" },
  { group: "latin", label: "Georgia", family: "Georgia", value: "Georgia, Microsoft YaHei, serif" },
  { group: "latin", label: "Cambria", family: "Cambria", value: "Cambria, Georgia, Microsoft YaHei, serif" },
  { group: "latin", label: "Constantia", family: "Constantia", value: "Constantia, Georgia, Microsoft YaHei, serif" },
  { group: "latin", label: "Palatino Linotype", family: "Palatino Linotype", value: "Palatino Linotype, Georgia, SimSun, serif" },
  { group: "latin", label: "Book Antiqua", family: "Book Antiqua", value: "Book Antiqua, Palatino Linotype, SimSun, serif" },
  { group: "latin", label: "Bookman Old Style", family: "Bookman Old Style", value: "Bookman Old Style, Georgia, SimSun, serif" },
  { group: "latin", label: "Rockwell", family: "Rockwell", value: "Rockwell, Georgia, SimSun, serif" },
  { group: "latin", label: "Garamond", family: "Garamond", value: "Garamond, Georgia, SimSun, serif" },
  { group: "latin", label: "Times New Roman", family: "Times New Roman", value: "Times New Roman, SimSun, serif" },
  { group: "latin", label: "Lucida Bright", family: "Lucida Bright", value: "Lucida Bright, Georgia, SimSun, serif" },
  { group: "latin", label: "Lucida Sans Unicode", family: "Lucida Sans Unicode", value: "Lucida Sans Unicode, Segoe UI, Microsoft YaHei, sans-serif" },

  // ── 等宽字体（只影响英文数字，中文仍走中文字体）──
  { group: "mono", label: "Consolas", family: "Consolas", value: "Consolas, Microsoft YaHei, monospace" },
  { group: "mono", label: "Cascadia Code", family: "Cascadia Code", value: "Cascadia Code, Consolas, Microsoft YaHei, monospace" },
  { group: "mono", label: "Cascadia Mono", family: "Cascadia Mono", value: "Cascadia Mono, Consolas, monospace" },
  { group: "mono", label: "Courier New", family: "Courier New", value: "Courier New, SimSun, monospace" },
  { group: "mono", label: "Lucida Console", family: "Lucida Console", value: "Lucida Console, Consolas, monospace" },
  { group: "mono", label: "Lucida Sans Typewriter", family: "Lucida Sans Typewriter", value: "Lucida Sans Typewriter, Consolas, monospace" },
  { group: "mono", label: "OCR A Extended", family: "OCR A Extended", value: "OCR A Extended, Consolas, monospace" },
  { group: "mono", label: "JetBrains Mono", family: "JetBrains Mono", value: "JetBrains Mono, Consolas, monospace" },
];

const els = {
  pick: $("pick"),
  file: $("file"),
  clearBg: $("clearBg"),
  preview: $("preview"),
  fit: $("fit"),
  densityDefault: $("densityDefault"),
  opacity: $("opacity"),
  opacityVal: $("opacityVal"),
  scrim: $("scrim"),
  scrimVal: $("scrimVal"),
  surface: $("surface"),
  surfaceVal: $("surfaceVal"),
  font: $("font"),
  fontPreview: $("fontPreview"),
  fontNote: $("fontNote"),
  reset: $("reset"),
  status: $("status"),
  closeTool: $("closeTool"),
};

const bridge = window.kivai && window.kivai.appearance;

/** 后端最近一次给我的外观状态（每次写完都会刷新它）。 */
let saved = null;
/** 刚选好、还没上传的图；null 表示这次不动背景图。 */
let draftImage = null;
/** 正有一条写入在路上；同一时刻只让一条 apply 进后端。 */
let saving = false;
/** 写入期间又改了参数：写完再补一次，取最新值。 */
let again = false;

function message(err) {
  return err && err.message ? err.message : String(err);
}

function say(text, kind) {
  els.status.textContent = text;
  if (kind) {
    els.status.dataset.kind = kind;
  } else {
    delete els.status.dataset.kind;
  }
}

function syncOutputs() {
  els.opacityVal.textContent = Number(els.opacity.value).toFixed(2);
  els.scrimVal.textContent = Number(els.scrim.value).toFixed(2);
  els.surfaceVal.textContent = Number(els.surface.value).toFixed(2);
  syncFills();
}

/** 滑块轨道的进度色靠 --t-fill 决定，值一变就同步给 CSS。 */
function syncFills() {
  [els.opacity, els.scrim, els.surface].forEach((el) => {
    if (!el) return;
    const min = Number(el.min);
    const max = Number(el.max);
    const now = Number(el.value);
    const pct = max > min ? ((now - min) / (max - min)) * 100 : 0;
    el.style.setProperty("--t-fill", pct.toFixed(2) + "%");
  });
}

/**
 * 把「浓度」三项推给主窗口做实时预览。
 *
 * 只是盖在主窗口 CSS 变量上的临时值，不写配置。拖动过程中只走这条路：
 * 一次 apply 后端要把背景图完整读两遍、生成两份 base64，跟着每个 input
 * 都触发的话拖一格就卡一下。松手（change）才真正落盘。
 * 独立工具窗口没有主窗口这一层，宿主会拒绝，这里吞掉即可。
 */
function previewDensity() {
  if (!bridge) return;
  void bridge
    .preview({
      opacity: Number(els.opacity.value),
      scrim: Number(els.scrim.value),
      surfaceAlpha: Number(els.surface.value),
    })
    .catch(() => {});
}

/** 摘掉预览，主窗口回到上一次应用过的外观。 */
function clearPreview() {
  if (!bridge) return;
  void bridge.preview().catch(() => {});
}



function showText(text) {
  els.preview.textContent = "";
  const span = document.createElement("span");
  span.className = "muted";
  span.textContent = text;
  els.preview.appendChild(span);
}

function showImage(dataUrl) {
  els.preview.textContent = "";
  const img = document.createElement("img");
  img.src = dataUrl;
  img.alt = "背景图预览";
  els.preview.appendChild(img);
}

/** 只给用户看名字：取第一段字体名，去掉引号和后面的通用族。 */
function prettyFontName(value) {
  const first = String(value || "").split(",")[0].trim().replace(/^["']|["']$/g, "");
  return first || "当前字体";
}

/** 取 font-family 里的第一个字族名，用来跟 FONTS 对上。 */
function firstFamily(value) {
  return prettyFontName(value);
}

/* ── 字体可用性检测 ─────────────────────────────────────
 * 换个机器就换一套字体，写死在列表里没法判断。这里用 canvas 量同一段文字
 * 的宽度：`"某字体", 基准族` 和只用 `基准族` 的宽度一样，说明这个字族不在，
 * 浏览器悄悄回退了。三个基准族各试一遍，任一次量出差别就算装了，能挡掉
 * 一部分字宽恰好相同的巧合。检测不出（拿不到 2d 上下文）就当作装了，
 * 宁可少标一个，也不要误把用户能用的字体灰掉。
 */
const PROBE_TEXT = "汉字测试 A1b0 WQ@#%";
const PROBE_BASES = ["monospace", "sans-serif", "serif"];
const probeCache = new Map();
let probeCtx;
let fontGroups = null;

function measureCtx() {
  if (probeCtx === undefined) {
    try {
      probeCtx = document.createElement("canvas").getContext("2d") || null;
    } catch (err) {
      probeCtx = null;
    }
  }
  return probeCtx;
}

function fontAvailable(family) {
  if (!family) return true;
  if (probeCache.has(family)) return probeCache.get(family);
  const ctx = measureCtx();
  let ok = true;
  if (ctx) {
    ok = PROBE_BASES.some((base) => {
      ctx.font = "64px " + base;
      const plain = ctx.measureText(PROBE_TEXT).width;
      ctx.font = '64px "' + family + '", ' + base;
      return Math.abs(ctx.measureText(PROBE_TEXT).width - plain) > 0.5;
    });
  }
  probeCache.set(family, ok);
  return ok;
}

/** 把 FONTS 分成「本机有 / 本机没有」，只算一次。 */
function resolveFonts() {
  if (fontGroups) return fontGroups;
  const installed = [];
  const missing = [];
  FONTS.forEach((item) => {
    if (!item.family) return;
    (fontAvailable(item.family) ? installed : missing).push(item);
  });
  fontGroups = { installed, missing };
  return fontGroups;
}

/** 下拉里的一句提示 + 预览行，说明当前这个字体在这台机器上到底会不会生效。 */
function updateFontHint() {
  const value = els.font.value || "";
  if (els.fontPreview) els.fontPreview.style.fontFamily = value || "";
  if (!els.fontNote) return;

  const family = firstFamily(value);
  if (!family) {
    const { installed } = resolveFonts();
    els.fontNote.textContent =
      "用 Kivai 自己的界面字体。下拉里只有本机真实可用的 " + installed.length + " 种字体。";
    els.fontNote.dataset.kind = "";
    return;
  }

  const label = (FONTS.find((item) => item.family === family) || {}).label || family;
  if (fontAvailable(family)) {
    els.fontNote.textContent = "「" + label + "」应用后就是上面预览的样子。";
    els.fontNote.dataset.kind = "ok";
  } else {
    els.fontNote.textContent =
      "本机没有「" + label + "」，这是之前保存下来的设置，应用后 Kivai 会用后备字体显示，上面预览就是实际效果。";
    els.fontNote.dataset.kind = "warn";
  }
}

function appendFontGroup(label, items) {
  if (!items.length) return;
  const group = document.createElement("optgroup");
  group.label = label;
  items.forEach((item) => {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    group.appendChild(option);
  });
  els.font.appendChild(group);
}

function fillFonts(current) {
  const value = current || "";
  const { installed } = resolveFonts();
  els.font.textContent = "";

  const none = document.createElement("option");
  none.value = "";
  none.textContent = "系统默认（不指定）";
  els.font.appendChild(none);

  // 只列本机真的装了的：没装的字体选中后浏览器会悄悄回退，界面上看不出区别，
  // 留着它只会让人以为「点了没反应」。分组是为了提示：选了西文字体，
  // 中文那部分仍然会落回中文字体。某组一个都没装就不显示这一组。
  [
    ["zh", "中文字体"],
    ["latin", "西文与界面字体"],
    ["mono", "等宽字体"],
  ].forEach(([key, text]) => {
    const items = installed.filter((item) => (item.group || "latin") === key);
    if (items.length) appendFontGroup(text + "（" + items.length + "）", items);
  });

  // 当前生效的字体不一定还在这个列表里（换过机器、手改过配置、字体被卸了），
  // 那就要补一项显示它：否则 select 找不到对应项会显示成空白，用户不知道
  // 现在用的到底是什么。
  const family = firstFamily(value);
  const usable = family
    ? installed.find((item) => item.family.toLowerCase() === family.toLowerCase())
    : null;
  if (!value) {
    els.font.value = "";
  } else if (usable) {
    els.font.value = usable.value;
  } else {
    const entry = FONTS.find((item) => item.family.toLowerCase() === family.toLowerCase());
    const option = document.createElement("option");
    option.value = value;
    option.textContent =
      (entry ? entry.label : prettyFontName(value)) + "（当前设置，本机未安装）";
    els.font.appendChild(option);
    els.font.value = value;
  }
  updateFontHint();
}

function readAsDataUrl(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result || ""));
    reader.onerror = () => reject(new Error("读不出这张图片"));
    reader.readAsDataURL(file);
  });
}

/** data URL 实际解出来的字节数（base64 每 4 字符 3 字节）。 */
function dataUrlBytes(url) {
  const text = String(url || "");
  const idx = text.indexOf(",");
  if (idx < 0) return 0;
  return Math.floor(((text.length - idx - 1) * 3) / 4);
}

/**
 * 把选中的图压到 TARGET_EDGE / TARGET_BYTES 以内再上传。
 *
 * 原来这里走 `toDataURL("image/png")`：PNG 是无损格式，2560×1440 的壁纸重编码
 * 一遍体积不会降，7MB 的图 base64 之后是 9.3MB，宿主再把它原样塞进 CSS 变量，
 * 主窗口就卡在解码上了。壁纸不需要透明通道，用 WebP（不支持时退 JPEG）能压到
 * 几十分之一，画质在整屏铺满的场景下看不出区别。
 */
function normalize(dataUrl) {
  return new Promise((resolve) => {
    const img = new Image();
    img.onload = () => {
      const edge = Math.max(img.width, img.height);
      // 本来就够小：原样用，不做无谓的重编码。
      if (edge <= TARGET_EDGE && dataUrlBytes(dataUrl) <= TARGET_BYTES) {
        resolve(dataUrl);
        return;
      }

      const probe = document.createElement("canvas");
      const webpOk =
        typeof probe.toDataURL === "function" &&
        probe.toDataURL("image/webp").indexOf("data:image/webp") === 0;
      const type = webpOk ? "image/webp" : "image/jpeg";

      let smallest = "";
      for (const maxEdge of EDGE_STEPS) {
        const scale = Math.min(1, maxEdge / edge);
        const width = Math.max(1, Math.round(img.width * scale));
        const height = Math.max(1, Math.round(img.height * scale));
        const canvas = document.createElement("canvas");
        canvas.width = width;
        canvas.height = height;
        const ctx = canvas.getContext("2d");
        if (!ctx) break;
        if (!webpOk) {
          // JPEG 没有 alpha，透明处会变黑，先铺白再画。
          ctx.fillStyle = "#ffffff";
          ctx.fillRect(0, 0, width, height);
        }
        ctx.drawImage(img, 0, 0, width, height);

        for (const quality of QUALITY_STEPS) {
          const out = canvas.toDataURL(type, quality);
          const size = dataUrlBytes(out);
          if (size <= TARGET_BYTES) {
            resolve(out);
            return;
          }
          if (!smallest || size < dataUrlBytes(smallest)) smallest = out;
        }
      }
      // 压到最小档仍超标：交最小的那份，让后端按它的规则再处理。
      resolve(smallest || dataUrl);
    };
    img.onerror = () => resolve(dataUrl);
    img.src = dataUrl;
  });
}

function numberOr(value, fallback) {
  const n = Number(value);
  return Number.isFinite(n) ? n : fallback;
}

async function loadState() {
  const state = (await bridge.get()) || null;
  saved = state;
  draftImage = null;
  els.file.value = "";

  els.fit.value = (state && state.fit) || "cover";
  els.opacity.value = String(numberOr(state && state.opacity, DENSITY_DEFAULTS.opacity));
  els.scrim.value = String(numberOr(state && state.scrim, DENSITY_DEFAULTS.scrim));
  els.surface.value = String(numberOr(state && state.surfaceAlpha, DENSITY_DEFAULTS.surfaceAlpha));
  syncOutputs();
  fillFonts((state && state.fontFamily) || "");

  if (state && state.background) {
    showImage(state.background);
  } else {
    showText("当前没有背景图");
  }
}

/**
 * 写一次：把界面上的参数交给宿主落盘。
 *
 * 没有「应用」按钮了，界面改完就直接走这里。背景图单独处理：只有刚选过新图
 * 才上传，其余情况一律 "keep"，让后端沿用已经生效的那张——省一次几百 KB 的
 * 上传，也不会把用户原来的图换掉。
 */
async function writeOnce() {
  let swapped = false;
  try {
    let background = "keep";
    if (draftImage) {
      await bridge.uploadBackground(draftImage);
      draftImage = null;
      swapped = true;
    }

    const result = await bridge.apply({
      background,
      fit: els.fit.value,
      opacity: Number(els.opacity.value),
      scrim: Number(els.scrim.value),
      surfaceAlpha: Number(els.surface.value),
      fontFamily: els.font.value || "",
    });

    saved = result && typeof result === "object" ? result : await bridge.get();
    els.file.value = "";
    // 预览不在这里摘：主窗口收到后端广播、拿到新外观之后才撤，避免闪回旧值。

    if (swapped) {
      if (saved && saved.background) {
        showImage(saved.background);
        say("背景图已换到 Kivai（" + Math.round(dataUrlBytes(saved.background) / 1024) + " KB）。", "ok");
      } else {
        showText("当前没有背景图");
        say("背景图已从 Kivai 移除。", "ok");
      }
      return;
    }
    say("已保存到 Kivai。", "ok");
  } catch (err) {
    say("保存失败：" + message(err), "err");
  }
}

/**
 * 串行写入：拖滑块会连着触发好几次，这里只让最后一次的值落地。
 *
 * 写入期间再来改动就只记个标记，等手上这条做完再按最新值补一次，不会把
 * 同样的请求堆成一队。刻意不禁用控件——一禁用滑块就按不住了。
 */
async function flush() {
  if (!bridge) return;
  if (saving) {
    again = true;
    return;
  }
  saving = true;
  try {
    do {
      again = false;
      await writeOnce();
    } while (again);
  } finally {
    saving = false;
  }
}

/** 等手上这条写入结束（移除背景图、恢复默认都要抢同一份配置）。 */
async function waitIdle() {
  while (saving) {
    await new Promise((resolve) => setTimeout(resolve, 60));
  }
}

els.pick.addEventListener("click", () => {
  els.file.click();
});

els.file.addEventListener("change", async () => {
  const file = els.file.files && els.file.files[0];
  if (!file) return;
  try {
    say("正在读取图片…");
    const dataUrl = await readAsDataUrl(file);
    // 压到位再交给宿主：原图直接 base64 写进 CSS 变量会把主窗口拖死。
    draftImage = await normalize(dataUrl);
    showImage(draftImage);
    say(
      "背景图原图 " +
        Math.round(file.size / 1024) +
        " KB，压到 " +
        Math.round(dataUrlBytes(draftImage) / 1024) +
        " KB，正在换上去…"
    );
    await flush();
  } catch (err) {
    els.file.value = "";
    draftImage = null;
    say("选图失败：" + message(err), "err");
  }
});

// 立即从 Kivai 上摘掉背景：没有「应用」按钮了，这一下就是最终结果。
// removeBackground 会顺手把暂存的那份图也清掉，磁盘上不留孤儿文件。
els.clearBg.addEventListener("click", async () => {
  if (!bridge) return;
  try {
    await waitIdle();
    draftImage = null;
    els.file.value = "";
    await bridge.removeBackground();
    saved = (await bridge.get()) || saved;
    showText("当前没有背景图");
    say("已从 Kivai 移除背景图。", "ok");
  } catch (err) {
    say("移除背景图失败：" + message(err), "err");
  }
});

els.densityDefault.addEventListener("click", () => {
  els.opacity.value = String(DENSITY_DEFAULTS.opacity);
  els.scrim.value = String(DENSITY_DEFAULTS.scrim);
  els.surface.value = String(DENSITY_DEFAULTS.surfaceAlpha);
  syncOutputs();
  previewDensity();
  void flush();
});

[els.opacity, els.scrim, els.surface].forEach((el) => {
  el.addEventListener("input", () => {
    syncOutputs();
    // 拖动中只推实时预览，主窗口跟着手变，但不写盘。
    previewDensity();
  });
  // 松手才落盘——这一步就等于「立即生效」，不用再点按钮。
  el.addEventListener("change", () => {
    void flush();
  });
});

els.fit.addEventListener("change", () => {
  void flush();
});

// 换字体：先刷新预览和「本机装没装」的提示，再直接落盘。
els.font.addEventListener("change", () => {
  updateFontHint();
  void flush();
});

els.reset.addEventListener("click", async () => {
  if (!bridge) return;
  try {
    await waitIdle();
    await bridge.reset();
    await loadState();
    say("已恢复默认外观（背景图也一起清掉了）。", "ok");
  } catch (err) {
    say("恢复默认失败：" + message(err), "err");
  }
});

// 页面卸载（关掉主题工具窗口、页面被换走）时顺手摘掉预览。
// 主窗口还会按进程号清一次，这条只是把能早一步的做掉。
window.addEventListener("pagehide", clearPreview);

// 标题行右侧的 ×：走宿主桥关掉这个内嵌工具进程（和 MCP 配置工具同一套）。
els.closeTool?.addEventListener("click", () => {
  if (window.kivai && window.kivai.window) {
    window.kivai.window.close().catch(() => {});
  }
});

if (!bridge) {
  say("没有拿到宿主的外观桥，把「主题」关掉再打开一次试试。", "err");
} else {
  syncOutputs();
  fillFonts("");
  loadState().catch((err) => say("读取当前外观失败：" + message(err), "err"));
}
