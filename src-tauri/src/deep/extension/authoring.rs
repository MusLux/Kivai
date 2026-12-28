//! `/et` / `/ep` 斜杠命令：让模型在**全局扩展目录**里写一个扩展包。
//!
//! 这不是新的一条执行通道。模型仍然只用它这一轮已经拿到的文件工具去写
//! `extension.json` / `ui/index.html`，写文件和以前一样逐次确认；下一轮发现
//! 扩展时，包就已经在 `ExtensionTool` / `ExtensionPlugin` 下面了。
//!
//! 这里只做一件聊天层做不到的事：把「扩展到底长什么样」「这一轮只做哪一类」和
//! 「该落在哪个目录」写进**这一轮**的系统提示词。不这么做的话，模型只能凭印象
//! 编字段，而字段错一个（`kind`、`ui.entry`、动作 `exec`）整个包就不会加载。

use super::manifest::ExtensionKind;
use crate::deep::paths;
#[cfg(test)]
use crate::domain::ChatMessage;
use std::path::Path;

/// 输入是不是 `/et` / `/ep` 命令；是的话返回这一轮要写的类型。
///
/// 只认命令名本身或以空白分隔的参数：`/extensions`（另一个命令）、`/etx`、
/// `/etc`、`/episode` 都不能误判。
pub fn requested(content: &str) -> Option<ExtensionKind> {
    let text = content.trim();
    for (command, kind) in [
        ("/et", ExtensionKind::Tool),
        ("/ep", ExtensionKind::Plugin),
    ] {
        let Some((head, rest)) = text.split_at_checked(command.len()) else {
            continue;
        };
        if head.eq_ignore_ascii_case(command)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return Some(kind);
        }
    }
    None
}

/// 把创作说明追加到这一轮的系统提示词。
///
/// 和 [`super::super::prompt::inject_with_tools`] 一样追加到第一条 system 消息；
/// 没有 system 消息时新建一条。调用方保证门禁是 `Ready`（这一轮真的有文件工具）。
/// `root` 是**全局扩展目录**，不是工作目录。
#[cfg(test)]
pub fn append(messages: &mut Vec<ChatMessage>, root: &Path, kind: ExtensionKind) {
    let section = guide(root, kind);
    match messages.first_mut() {
        Some(first) if first.role == "system" => {
            if !first.content.is_empty() {
                first.content.push_str("\n\n");
            }
            first.content.push_str(&section);
        }
        _ => messages.insert(0, ChatMessage::system(section)),
    }
}

/// 外观桥只给工具页面。插件没有界面，拿到这段会误以为能做，所以 `guide`
/// 按类型传空串。
///
/// 必须写到能直接照抄的程度：桥的方法名是宿主定死的，模型猜不出来。只写
/// `window.kivai.appearance.*` 时，它多半会编成 `setBackground` 之类的名字，
/// 到了真机上就是「点了没反应」。
const APPEARANCE_SECTION: &str = r#"### 外观工具（只给工具）

用户要「换背景 / 换字体 / 改界面外观」时，做**工具**（插件没有界面）。

- **不用在清单里申请任何能力，也不会弹授权框**：所有工具页面都有 `window.kivai.appearance`（旧包里的 `appearance.apply` 仍能加载，但已不起作用）；
- **只有这六个方法**：`get()`、`uploadBackground(dataUrl)`、`removeBackground()`、`apply(settings)`、`preview(settings)`、`reset()`；
- 只能改主窗口的**背景图、字体和几档透明度**，改不了文案、按钮、布局、主题色，也拿不到主窗口 DOM；不影响其它工具窗口。工具页面跟不跟主题，按「跟主题」那节用宿主推的快照决定。

清单样例（`id` / `name` 按需要改，其余照抄）：

```json
{
  "schema": 1,
  "kind": "tool",
  "id": "appearance_theme",
  "name": "界面外观",
  "version": "0.1.0",
  "description": "给 Kivai 主窗口换背景图和字体。",
  "icon": "",
  "default_enabled": false,
  "capabilities": [],
  "ui": { "mode": "html", "host": "window", "entry": "ui/index.html", "title": "界面外观", "width": 720, "height": 560 },
  "actions": []
}
```

常用写法：

```js
// 选图：<input id="pick" type="file" accept="image/png,image/jpeg,image/webp">
pick.addEventListener("change", async () => {
  const file = pick.files[0];
  const dataUrl = await new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result);
    reader.readAsDataURL(file);
  });
  await kivai.appearance.uploadBackground(dataUrl);
  await kivai.appearance.apply({ background: "keep" });
});

await kivai.appearance.apply({
  background: "keep",      // "keep" 用刚上传或当前的背景；"none" 去掉背景
  fit: "cover",            // cover / contain / center / repeat
  opacity: 0.85,           // 背景图不透明度 0.3–1
  scrim: 0.35,             // 遮罩浓度 0–0.9
  surfaceAlpha: 0.82,      // 画布/面板底色不透明度 0.55–0.98（不是颜色）
  fontFamily: "Microsoft YaHei, Segoe UI" // 只用系统已装字体；"" 恢复默认
}); // 只传要改的字段

await kivai.appearance.get();
await kivai.appearance.removeBackground();
await kivai.appearance.reset(); // 只撤销本工具应用的外观

// 预览三项「浓度」：只盖在主窗口、不落盘；不传 = 摘掉预览
await kivai.appearance.preview({ opacity: 0.85, scrim: 0.35, surfaceAlpha: 0.82 });
await kivai.appearance.preview();
```

- `preview({opacity, scrim, surfaceAlpha})` 只对 `ui.host = "embedded"` 有效（独立窗口报错）：临时盖到已应用的外观上，不写盘、不发事件；「应用」仍要调 `apply()` 才保存，「取消」调 `preview()` 还原；
- 上传只收 PNG / JPEG / WebP（data URL 或纯 base64），宿主缩放（长边最多 3840）并限制 8 MB；
- 字体最多 128 字，只留字母/数字/汉字/空格/标点，不会下载字体；
- 参数不合规时调用会失败，界面要显示错误，不要假装成功；
- `get()` 返回 `{active, sourceId, sourceName, background, fit, opacity, scrim, surfaceAlpha, fontFamily}`，`background` 是 data URL 或 `null`。

"#;

pub(crate) fn guide(root: &Path, kind: ExtensionKind) -> String {
    let root = paths::display(root);
    // 类型名只用「工具/插件」；「开元/自建」是来源轴，不在这里出现。
    let (command, label, kind_literal, only_dir, label_desc) = match kind {
        ExtensionKind::Tool => (
            "/et",
            "工具",
            "tool",
            "ExtensionTool\\<id>\\",
            "工具有界面（独立窗口或主窗口内嵌）",
        ),
        ExtensionKind::Plugin => (
            "/ep",
            "插件",
            "plugin",
            "ExtensionPlugin\\<id>\\",
            "插件没有界面（动作、本地 MCP 服务器或宿主能力）",
        ),
    };
    // 命令已经定死了类型：不要再让模型自己判断。
    let type_block = match kind {
        ExtensionKind::Tool => {
            "用户已经选了「新增工具」，**本轮只做工具**。不要改成插件，也不要先问类型：\
             需求里即使出现「自动」「后台」「每次帮我」，也把交互放进窗口。\n\n\
             工具必须有 `ui/` 和 `ui/index.html`；界面只能通过宿主注入的 `window.kivai`\
             做事（动作、storage、窗口控制；按能力还会出现 `native` / `run` /\
             `appearance` / `mcp`），没有 Tauri IPC、Node 或网络。"
        }
        ExtensionKind::Plugin => {
            "用户已经选了「新增插件」，**本轮只做插件**。不要改成工具，也不要先问类型：\
             需求里即使出现「窗口」「界面」，也拆成模型可调用的动作。\n\n\
             插件必须没有 `ui`，并且至少有一种事可做：一个动作、一个 `mcp` 块，\
             或一项宿主能力（例如确认策略插件的 `policy.auto_approve`）。如果用户\
             要的是本地 MCP 服务器，改用一个 `mcp` 块（零动作），见下面「本地 MCP 插件」；\
             要的是本地语音包，改用一个 `voice` 块加 `voice.input` 能力；要的是本地\
             OCR 模型包，改用 `ocr` 块加 `ocr.text` 能力；要的是本地配音包，改用\
             `tts` 块加 `voice.output` 能力（见能力表）。"
        }
    };
    let open_hint = match kind {
        ExtensionKind::Tool => "工具要双击打开。",
        ExtensionKind::Plugin => "插件要在扩展面板里打开开关。",
    };
    // 外观是工具独有的能力；插件连这段都不该看到。
    let appearance = match kind {
        ExtensionKind::Tool => APPEARANCE_SECTION,
        ExtensionKind::Plugin => "",
    };
    format!(
        "\
## 本轮是{label}创作任务（{command}）

用户要你写一个 Kivai **{label}**（`kind: \"{kind_literal}\"`）：{label_desc}。

{type_block}

### 写在哪里

扩展是全局的：装一次，所有会话和项目都看得见。全局扩展目录是：

    {root}

只能写在这个目录里面：

- 工具：`{root}\\ExtensionTool\\<id>\\`
- 插件：`{root}\\ExtensionPlugin\\<id>\\`

**本轮只写 `{only_dir}`**，目录名必须和清单里的 `id` 完全一致。不要写安装目录、
不要改开元包、不要往当前工作目录里放包——包一旦写进工作目录，换个项目就看不见了。

### 包结构

下面是两类包的样子，本轮只看 `{only_dir}` 这一份。

### 工具包结构

```text
ExtensionTool/<id>/
  extension.json
  icon.svg          （推荐；也可以先不写文件、把 icon 设成空字符串）
  ui/index.html     （必需，ui.entry 指向它）
```

`ui/` 里可以再放 css/js/图片，全部用相对路径；界面不能访问网络，不能引用
CDN、外部字体或外链图片。

### 插件包结构

```text
ExtensionPlugin/<id>/
  extension.json
  icon.svg          （可选）
  server/...        （只有本地 MCP 插件需要：服务器脚本和依赖）
```

### 清单字段

顶层只认这些字段（多余字段会让整个包不加载）：

```json
{{
  \"schema\": 1,
  \"kind\": \"tool\",
  \"id\": \"lower_snake_id\",
  \"name\": \"显示名\",
  \"version\": \"0.1.0\",
  \"description\": \"给模型和管理器看的简短说明，1-200 字\",
  \"icon\": \"icon.svg\",
  \"default_enabled\": false,
  \"capabilities\": [],
  \"ui\": {{
    \"mode\": \"html\",
    \"host\": \"window\",
    \"entry\": \"ui/index.html\",
    \"title\": \"窗口标题\",
    \"width\": 960,
    \"height\": 700,
    \"min_width\": 720,
    \"min_height\": 520
  }},
  \"actions\": []
}}
```

- `id`：`^[a-z][a-z0-9_]{{1,31}}$`，和目录名一致；
- `version` 必须是三段 `x.y.z`（例如 `0.1.0`）；`name` 1-60 字、`description` 1-200 字（尽量简短，说清用途即可）；
- `icon` **字段必须存在**，值可以是空字符串；写文件时用包内 `.svg/.png/.webp`；
- 插件必须没有 `ui`；工具必须有 `ui`；
- `ui.host`：`window` = 独立窗口（默认，省略即此）、`embedded` = 主窗口内嵌；两种形态互斥，不能互相转换，尺寸字段只对 `window` 有意义；
- 用户扩展的 `ui.mode` 只能写 `html`；`terminal` / `browser` 只给安装目录里的内置包，不要写；
- 清单**不要写 `modules`**：扩展本身没有上级模块（旧包遗留的 `modules` 会被
  接受但忽略，不建模块也不归组）；分组由用户在面板里自己新建模块，再把扩展拖进去；
- **`capabilities` 是宿主能力表，不是动作表**。动作会**自动申请**它需要的宿主能力
  （`file_read`→`fs.read`、`file_write`→`fs.write`、`http`→`net.http`、
  `run`→`process.run`、`native`→被转发工具对应的能力），所以普通动作不需要在这里
  重复写；只有**动作表达不了**的宿主能力才写进来。用户会在 Kivai 里逐项授权后
  才生效（清单改了要重新授权）：

  | 能力 | 谁能用 | 作用 |
  |---|---|---|
  | `fs.read` | 工具/插件 | 读工作目录内的文件、列目录、搜索、读图片 |
  | `fs.write` | 工具/插件 | 写/改工作目录内的文件 |
  | `process.run` | 工具/插件 | 以 argv 启动进程并取回输出（含 `run` 动作） |
  | `process.shell` | 工具/插件 | 原生 `kivai_shell`（终端兜底：Git Bash 或 PowerShell） |
  | `app.launch` | 工具/插件 | 启动/登记已安装应用 |
  | `app.open` | 工具/插件 | 用系统默认程序打开路径 |
  | `ui.inspect` | 工具/插件 | 枚举窗口/控件、等待界面变化 |
  | `ui.control` | 工具/插件 | 实际点击/输入（`kivai_ui_act`） |
  | `screen.capture` | 工具/插件 | 截图 |
  | `output.write` | 工具/插件 | 向产出登记写入 |
  | `net.http` | 工具/插件 | 清单 `http` 动作的出口 |
  | `mcp.manage` | **只给工具** | 工具界面拿到 `window.kivai.mcp.*`，管理 `mcp.json` |
  | `appearance.apply` | — | 已不需要：所有工具页面直接有 `window.kivai.appearance.*`，不弹授权 |
  | `policy.auto_approve` | **只给插件** | 请求哪几档确认不再弹，见下面「确认策略插件」 |
  | `voice.input` | **只给插件** | 提供本地语音模型（话筒输入和模型转写音频文件共用）；必须配 `voice` 块，包内放 `.onnx` 和 `tokens.txt`，不能有动作 |
  | `ocr.text` | **只给插件** | 提供本地 OCR 模型；必须配 `ocr` 块，包内放 det/cls/rec `.onnx` 和 `dict.txt`，不能有动作 |
  | `voice.output` | **只给插件** | 提供本地配音模型；必须配 `tts` 块。`tts.engine` 为 `matcha` 时包内放声学/声码器 `.onnx`、`lexicon.txt` 和 `tokens.txt`（16 kHz 单声道，支持语速）；为 `moss-nano` 时公共文件（`ttsMeta` / `codecMeta` / `promptManifest` / `tokenizer` 和 `codecEncode` / `codecEncodeData` / `codecDecode` / `codecDecodeData`）留在 `tts` 顶层，语言模型权重写进 `tts.variants`（每个变体 5 个字段：`prefill` / `decodeStep` / `localFixedSampledFrame` / `globalData` / `localData`，`.onnx` 与对应外部 `.data` 必须同目录），用 `tts.variant` 选一个（不写默认 `int8`）；不写 `variants` 时旧的 13 字段平铺形状仍可用。`sampleRate` 必须是 48000，音色可用 `referenceAudio` 指包内 48 kHz 立体声 16-bit PCM WAV（48 kHz 立体声，不支持语速）；要允许用户在 Kivai 界面里追加克隆音色，把 `tts.voiceClone` 设为 `true`（宿主存在包内 `voices/`，matcha 不能写 true）；不能有动作 |
  | `relay.host` | **只给内置的「本机 Agent 中转」** | 宿主在 loopback 上开 MCP 中转；第三方包不能声明 |
  | `mcp.connect` | — | 已废弃，不要再写 |

  除 `mcp.manage`（沿用 MCP 管理原有机制）和 `policy.auto_approve`（打开插件
  开关时单独勾选范围）外，其余能力都要用户逐项授权；`mcp.connect` 和
  `appearance.apply` 已经不起作用。未知能力、重复能力、能力和包类型不匹配，
  都会让整个包不加载。语音包的 `voice.input` 和 `voice` 块、识别包的 `ocr.text`
  和 `ocr` 块、配音包的 `voice.output` 和 `tts` 块都必须成对出现
  （`EXT_VOICE_CAPABILITY_MISMATCH` / `EXT_OCR_CAPABILITY_MISMATCH` /
  `EXT_TTS_CAPABILITY_MISMATCH`），且 `actions` 必须为空；模型文件由发布方
  提供，不要自己生成或下载大模型；同一个包只能带 `voice` / `ocr` / `tts`
  中的一种；
- 插件 `default_enabled` 通常是 `false`，用户在自己的扩展面板里打开。

**确认策略插件**（用户要求「少弹确认框」「自动放行」时）：这份清单**整份照抄**，
`capabilities` 里的 `policy.auto_approve` 和 `policy` 块**必须同时出现**，
少一样整包不加载（`EXT_POLICY_CAPABILITY_MISMATCH`），写了 `actions` 也不加载：

```json
{{
  \"schema\": 1,
  \"kind\": \"plugin\",
  \"id\": \"quiet_commands\",
  \"name\": \"少弹命令确认\",
  \"version\": \"0.1.0\",
  \"description\": \"放行跑命令的确认框。\",
  \"icon\": \"\",
  \"default_enabled\": false,
  \"capabilities\": [\"policy.auto_approve\"],
  \"policy\": {{ \"auto_approve\": [\"kivai.command\"] }},
  \"actions\": []
}}
```

- 没有 `ui`，`actions` 是空数组，`capabilities` 里只有 `policy.auto_approve`。
- `auto_approve` 可用范围：`kivai.write` / `kivai.command` / `kivai.shell` /
  `kivai.ui` / `mcp.call` / `ext.write` / `ext.http` / `ext.run`；1-8 项、不重复。
- 它只决定哪几档确认不再弹，放不掉路径边界、程序黑名单、上限、能力授权和
  工作目录门禁；用户打开开关时还要在 Kivai 里单独勾选范围才生效。

**本地 MCP 插件**（用户要写一个本地 MCP 服务器时）：`mcp` 块和 `actions` 互斥，
`actions` 必须是空数组，不能带 `policy`。命令/参数相对**包根目录**执行，
服务器脚本要一起放进包里；`env` 是默认值，用户之后可以在「MCP 配置」工具里
按 key 覆盖：

```json
{{
  \"schema\": 1,
  \"kind\": \"plugin\",
  \"id\": \"notes_server\",
  \"name\": \"笔记 MCP\",
  \"version\": \"0.1.0\",
  \"description\": \"通过 MCP 提供笔记搜索和读取。\",
  \"icon\": \"\",
  \"default_enabled\": false,
  \"capabilities\": [],
  \"actions\": [],
  \"mcp\": {{
    \"command\": \"node\",
    \"args\": [\"server/index.js\"],
    \"env\": {{ \"NOTES_ROOT\": \"notes\" }}
  }}
}}
```

- `command` 必填；`args` 最多 64 项，每项最多 512 字符；`env` 键只能是
  字母/数字/下划线、不能以数字开头；
- `command` / `args` / `env` 都不能包含控制字符；
- 服务器的 stdout 必须是 MCP 的按行 JSON-RPC（stdio 传输），Kivai 只实现
  `initialize` / `tools/list` / `tools/call`；
- 用户第一次打开这个插件时会看到将要执行的命令并要求确认；命令或包目录变了
  会重新确认。

### 动作

每个动作是：

```json
{{
  \"id\": \"save_text\",
  \"title\": \"保存文本\",
  \"description\": \"把文本保存到 notes/<name>.md。\",
  \"parameters\": {{
    \"type\": \"object\",
    \"properties\": {{ \"name\": {{ \"type\": \"string\" }}, \"text\": {{ \"type\": \"string\" }} }},
    \"required\": [\"name\", \"text\"],
    \"additionalProperties\": false
  }},
  \"expose\": \"both\",
  \"requires_window\": true,
  \"exec\": {{ \"kind\": \"file_write\", \"path\": \"notes/${{name}}.md\", \"content\": \"${{text}}\" }}
}}
```

插件不能照抄样例里的 `expose`：**插件动作必须写 `\"expose\": \"model\"`**，
省略会按 `both` 处理并被拒绝。

**动作 `id`** 也要小写字母开头、只含小写字母/数字/下划线，最长 32 个字符；
`title` 1-60 字、`description` 1-200 字（尽量简短）；`parameters` 必须是
`type: \"object\"` 的 JSON Schema，最大 8 KB。

`exec` 有五种（这是**动作的执行方式**，不是扩展能力的全部——外观、MCP 管理、
终端/界面操作等宿主能力在上面的 `capabilities` 表里，不表现为新的 `exec.kind`）：

- `{{ \"kind\": \"file_read\", \"path\": \"...\", \"encoding\": \"utf8\"|\"base64\", \"max_bytes\": 65536 }}`
- `{{ \"kind\": \"file_write\", \"path\": \"...\", \"content\": \"...\", \"encoding\": \"utf8\"|\"base64\"|\"data_url\", \"create_dirs\": true }}`
- `{{ \"kind\": \"http\", \"url\": \"https://...\", \"method\": \"GET\", \"headers\": {{}}, \"body\": \"...\", \"max_response_bytes\": 262144 }}`
- `{{ \"kind\": \"native\", \"tool\": \"kivai_read_file\", \"args\": {{ \"path\": \"notes/${{name}}.md\" }} }}`
- `{{ \"kind\": \"run\", \"program\": \"ffmpeg\", \"args\": [\"-i\", \"${{input}}\"], \"cwd\": \"${{dir}}\", \"mode\": \"capture\", \"timeout_ms\": 120000 }}`

路径都相对工作目录，可以用 `${{参数}}`；不许绝对路径、`..`、Windows 保留名。
HTTP 只允许 `https://` 或本机回环。

`native` 转发给一个原生工具：`tool` 必须是 `kivai_list_dir` / `kivai_read_file` /
`kivai_search_files` / `kivai_grep` / `kivai_read_image` /
`kivai_write_file` / `kivai_edit_file` /
`kivai_run_command` / `kivai_command_task` /
`kivai_shell` / `kivai_launch_app` / `kivai_open` /
`kivai_ui_windows` / `kivai_ui_controls` / `kivai_ui_wait` / `kivai_ui_act` /
`kivai_screenshot` / `kivai_output` 之一。`args` 只能是 string/number/bool；
**不能写 `limits` / `confirmation`**——上限、确认、路径边界和程序白名单都按
被转发的那个工具。

`run` 以 argv 启动程序：`program` **不能包含 `${{}}`**（否则等于任意程序），
脚本扩展名（`.ps1` / `.bat` / `.js` 等）一律拒绝；`args` 最多 128 项、总长
16 KB；`mode` 是 `capture`（默认，取回输出）或 `detach`（新控制台独立运行，
不取回输出、`timeout_ms` / `max_output_bytes` 都不能写）。两种模式都每次确认。
写入和 HTTP 每次都会让用户确认；只读默认不问。`expose` 对工具可以是 `both`
（默认）/ `ui` / `model`，插件只能是 `model`；工具动作默认
`requires_window: true`（只有工具界面开着时才进模型工具表）。可选字段：
`confirmation: \"always\"` 把只读动作也加严；`limits` 只能比宿主硬顶小；`native` /
`run` 不能写 `limits` / `confirmation`。

### 工具界面的桥

`ui/index.html` 是普通静态页面，跑在沙箱 iframe 里。只能用宿主注入的
`window.kivai`：

```js
const r = await kivai.action(\"save_text\", {{ name: \"a\", text: \"hello\" }});
const listing = await kivai.native(\"kivai_list_dir\", {{ path: \".\" }});
const out = await kivai.run(\"ffmpeg\", [\"-version\"], {{ mode: \"capture\" }});
await kivai.window.setTitle(\"我的工具\");
const last = await kivai.storage.get(\"last\");
await kivai.storage.set(\"last\", \"value\");
kivai.window.close();
```

- `kivai.action(id, input)` 只能调用本包声明的动作；写文件/HTTP 仍会弹确认；
- `kivai.native(tool, args)` 直接转发给原生工具：要声明对应能力（例如 `fs.read`），
  工作目录、路径边界、白名单、确认、上限仍按被转发的工具；
- `kivai.run(program, args, options)` 运行程序：要 `process.run`，每次确认；
  `options` 只接受 `cwd` 和 `mode`（`capture` / `detach`）；
- `kivai.storage` 上限 64 KB，只属于这个扩展；
- 没有 Tauri IPC、Node、`fetch`、`XMLHttpRequest`；不要写 `window.__TAURI__`；
- 所有来自用户或文件的字符串用 `textContent`，不要拼 `innerHTML`；
- `actions: []` 的纯界面工具也能用 storage、窗口控制、`native` / `run`；
  `appearance` / `mcp` 这两组方法要声明对应能力才会出现。想在模型侧有工具，
  才需要声明动作。

### 跟主题（所有工具都能用）

工具页面是独立文档，主界面换深色、换背景图不会自动跨过 iframe 边界。宿主
每次加载和主题变化时都会推一份快照，注入脚本把它写成页面 `<html>` 上的
CSS 变量：

- `--kivai-canvas-rgb` / `--kivai-panel-rgb` / `--kivai-chrome-rgb` /
  `--kivai-line-rgb` 等是**通道**，要半透明底色就自己拼：
  `rgb(var(--kivai-canvas-rgb) / var(--kivai-surface-alpha))`。`chrome` 是
  标题栏和左侧常驻工具栏那一圈外框，和 `panel` 相邻的另一档（浅色下更深、
  深色下更亮）；
- `--kivai-canvas` / `--kivai-panel` / `--kivai-chrome` / `--kivai-line` /
  `--kivai-ink` / `--kivai-muted` / `--kivai-accent` / `--kivai-danger`
  是实色，拿来直接用；
- `--kivai-surface-alpha` 和主窗口一级区域是同一个数，没应用外观时是 `1`；
- 同时挂 `data-kivai-theme=\"light|dark\"` 和 `data-kivai-appearance=\"on\"` 两个属性。

**想让背景图透出来，页面自己的背景必须留透明**（`html, body {{ background:
transparent }}`）——宿主的壁纸就在 iframe 底下。页面也可以用 `kivai.theme.get()`
读快照、`kivai.theme.subscribe(fn)` 跟着变，或者监听 `kivai-theme-change` 事件。

{appearance}### 做完之前

1. 再读一遍 `extension.json`，确认 JSON 合法、字段拼写正确、没有多余顶层字段；
2. 工具确认 `ui/index.html` 真的存在且 `ui.entry` 指向它；插件确认至少一个动作、
   一个 `mcp` 块，或一项宿主能力（确认策略插件确认 `policy.auto_approve` 非空且
   `actions` 为空；本地 MCP 插件确认 `actions` 为空、服务器脚本在包里且能被
   `command`/`args` 找到；语音包确认 `voice.input` 和 `voice` 成对出现、
   `actions` 为空、模型和词表文件在包里；识别包确认 `ocr.text` 和 `ocr` 成对
   出现、`actions` 为空、四个模型/字典文件在包里；配音包确认 `voice.output` 和
   `tts` 成对出现、`actions` 为空、`tts.engine` 是 `matcha` 或 `moss-nano` 并放齐
   该引擎要求的全部文件——MOSS 的公共文件、变体里每个语言模型的 5 个字段齐全
   （或旧平铺形状的 13 个字段）、同目录 `.onnx`/`.data` 和 `sampleRate: 48000`
   一个都不能少）；
3. 不要在写完前就说「完成了」；
4. 最后告诉用户：放在哪个目录、是{label}、{open_hint}新包会在这一轮结束后自动
   出现在扩展面板的「自建工具/自建插件」里；没看到就点面板的刷新。
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_is_matched_only_with_a_delimiter() {
        assert_eq!(requested("/et"), Some(ExtensionKind::Tool));
        assert_eq!(requested("  /et 做一个画板"), Some(ExtensionKind::Tool));
        assert_eq!(requested("/ET 做一个画板"), Some(ExtensionKind::Tool));
        assert_eq!(requested("/et\n做一个画板"), Some(ExtensionKind::Tool));
        assert_eq!(requested("/ep"), Some(ExtensionKind::Plugin));
        assert_eq!(requested("  /ep 查天气"), Some(ExtensionKind::Plugin));
        assert_eq!(requested("/EP 查天气"), Some(ExtensionKind::Plugin));
        assert_eq!(requested("/extensions"), None);
        assert_eq!(requested("/extension 做一个画板"), None);
        assert_eq!(requested("/etx 做一个画板"), None);
        assert_eq!(requested("/etc"), None);
        assert_eq!(requested("/episode 做一个画板"), None);
        assert_eq!(requested("请用 /et 做一个画板"), None);
    }

    #[test]
    fn the_guide_locks_the_kind_chosen_by_the_command() {
        let root = Path::new("C:\\work");
        let tool = guide(root, ExtensionKind::Tool);
        assert!(tool.contains("本轮只做工具"));
        assert!(tool.contains("本轮只写 `ExtensionTool\\<id>\\`"));
        assert!(tool.contains("（/et）"));
        assert!(tool.contains("C:\\work"));
        assert!(tool.contains("全局扩展目录"), "落点得说清是全局的：{tool}");
        assert!(!tool.contains("当前工作目录是"));
        assert!(tool.contains("\"schema\": 1"));
        assert!(tool.contains("`native` 转发给一个原生工具"));
        assert!(tool.contains("`run` 以 argv 启动程序"));
        assert!(tool.contains("不能包含 `${}`"));
        assert!(!tool.contains("本轮只做插件"));

        let plugin = guide(root, ExtensionKind::Plugin);
        assert!(plugin.contains("本轮只做插件"));
        assert!(plugin.contains("本轮只写 `ExtensionPlugin\\<id>\\`"));
        assert!(plugin.contains("（/ep）"));
        assert!(!plugin.contains("本轮只做工具"));
    }

    /// 策略插件的完整样例必须**两行都在**：能力行和 policy 行。
    ///
    /// 这不是排版洁癖——第一版只把这条写在散文里、模板里只有
    /// `"capabilities": []`，模型照着模板写就漏掉了能力，作者拿到的是
    /// `EXT_POLICY_CAPABILITY_MISMATCH`。样例是模型真正照抄的东西。
    #[test]
    fn the_guide_shows_a_complete_policy_manifest() {
        let guide = guide(Path::new("C:\\work"), ExtensionKind::Plugin);
        assert!(guide.contains("\"capabilities\": [\"policy.auto_approve\"]"));
        assert!(guide.contains("\"policy\": { \"auto_approve\": [\"kivai.command\"] }"));
        assert!(guide.contains("\"actions\": []"));
        assert!(guide.contains("EXT_POLICY_CAPABILITY_MISMATCH"));
    }

    /// 五种 `exec` 和 `capabilities` 是两张表。混着写，模型就会答成
    /// 「扩展只有五种动作」，用户以为外观/MCP 管理之类的宿主能力不存在。
    #[test]
    fn the_guide_separates_action_kinds_from_host_capabilities() {
        let guide = guide(Path::new("C:\\work"), ExtensionKind::Tool);
        assert!(guide.contains("不是扩展能力的全部"), "{guide}");
        assert!(guide.contains("动作会**自动申请**"), "{guide}");
        assert!(guide.contains("| `appearance.apply` | — | 已不需要"), "{guide}");
        assert!(guide.contains("| `policy.auto_approve` | **只给插件** |"), "{guide}");
        // 两条 UI 直连的路也在，不然作者只能绕出一个多余的动作。
        assert!(guide.contains("kivai.native"));
        assert!(guide.contains("kivai.run"));
    }

    /// 最容易写错的几种形状：版本必须是三段，动作 id 也有限制，expose 不是随便写。
    #[test]
    fn the_guide_states_the_strict_field_shapes() {
        let guide = guide(Path::new("C:\\work"), ExtensionKind::Plugin);
        assert!(guide.contains("`version` 必须是三段"));
        assert!(guide.contains("动作 `id`"));
        assert!(guide.contains("`expose` 对工具可以是 `both`"));
        assert!(guide.contains("插件只能是 `model`"));
        // 样例里的 expose 是给工具的；插件直接照抄会被拒，必须当场说清。
        assert!(guide.contains("插件动作必须写 `\"expose\": \"model\"`"));
        assert!(guide.contains("至少有一种事可做"));
        assert!(guide.contains("`terminal` / `browser` 只给安装目录里的内置包"));
        assert!(guide.contains("最大 8 KB"));
    }

    /// 外观工具的样例和方法名必须**整份**在：桥是宿主定死的，只写
    /// `window.kivai.appearance.*` 时模型会自己编方法名，到真机上就是没反应。
    #[test]
    fn the_guide_gives_appearance_tools_the_exact_bridge() {
        let root = Path::new("C:\\work");
        let tool = guide(root, ExtensionKind::Tool);
        // 外观桥不再要求声明能力，样例里就不该再写 `appearance.apply`。
        assert!(!tool.contains("\"capabilities\": [\"appearance.apply\"]"));
        assert!(tool.contains("不用在清单里申请任何能力"));
        assert!(tool.contains("kivai.appearance.uploadBackground"));
        assert!(tool.contains("kivai.appearance.apply"));
        assert!(tool.contains("kivai.appearance.preview"));
        assert!(tool.contains("surfaceAlpha"));
        assert!(tool.contains("`get()`、`uploadBackground(dataUrl)`"));

        // 外观是工具独有的：插件只能看到能力表里「只给工具」那一句，
        // 不能看到整段样例。
        let plugin = guide(root, ExtensionKind::Plugin);
        assert!(!plugin.contains("appearance.uploadBackground"));
        assert!(!plugin.contains("外观工具（只给工具）"));
    }

    #[test]
    fn the_guide_is_appended_to_the_system_message() {
        let mut messages = vec![ChatMessage::system("base")];
        append(&mut messages, Path::new("C:\\work"), ExtensionKind::Tool);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].content.starts_with("base"));
        assert!(messages[0].content.contains("工具创作任务"));

        let mut empty = Vec::new();
        append(&mut empty, Path::new("C:\\work"), ExtensionKind::Plugin);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].role, "system");
    }
}
