//! 子 Agent 的运行面：把一条定义拉起来跑一次，交回一份摘要。
//!
//! ## 它为什么不是另一个「主对话」
//!
//! 子 Agent 是主模型手里的工具，不是独立的 Supervisor 进程。它：
//!
//! - **没有用户可问**——`FullOnlyConfirmer` 只在生效档位是完全权限时直接放行
//!   （那是用户给这一档的长期授权，和主对话、后台续聊同一条规则），其余档位把
//!   每一次确认都答成「不允许」，所以覆盖已有文件、非白名单命令这类动作在非完全
//!   权限下会直接失败，模型会在工具结果里看到原因；
//! - **不读深度记忆**——system prompt 里只有职责、项目说明和工具清单；产出登记
//!   （`kivai_output`）仍然在禁止项里，但媒体工具写到用户指定目录的文件会自动
//!   登记成产出（和主对话同一条规矩）；
//! - **只能收窄权限**——真正生效的是 `min(主对话当前档, 定义的天花板)`；
//! - **只拿定义里允许的工具**，而且还要是主对话这一轮真有的那些。
//!
//! ## 并发与取消
//!
//! 全局最多 2 条、同一个定义最多 1 条（用户 2026-11-14 定的）。先拿定义闸门再拿
//! 全局闸门，顺序不能反：反过来的话，A 定义的两条会各占一个全局名额再互相等
//! 定义闸门，谁都不放。每次运行有自己的取消令牌，和主对话的 `cancel` 分开——
//! 后台子 Agent 不该因为用户开始下一条主消息就被一起取消。
//!
//! ## 会话
//!
//! 每次运行建一条 `kind='subagent'` 的会话（挂在项目下、由父会话派出），完整对话
//! 和轨迹都落在里面；它不进用户的会话列表。主对话只拿到摘要，完整记录留在库里
//! 备查。

use crate::deep::gate::{self, Access};
use crate::deep::project;
use crate::deep::registry::ToolSet;
use crate::deep::supervisor::defs;
use crate::domain::{GenStats, Protocol, StreamEvent, Subagent, ToolSource};
use crate::error::{fail, Result};
use crate::permission::PermissionMode;
use crate::state::AppState;
use crate::tools::confirm::FullOnlyConfirmer;
use rusqlite::Connection;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tauri::ipc::Channel;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// 内联回退的硬上限（字符）。长结果正常会落成报告文件，只有**写文件失败**
/// 时才把正文直接塞回父对话；那时再按这个上限截断，完整记录仍在子会话里。
///
/// 16000 字足够放下一份代码审查结论或资料整理结果，又不至于把父对话的上下文
/// 一次顶爆。超过时按 75% 头 + 25% 尾截断：结论通常在开头和结尾，中间是过程。
const SUMMARY_MAX_CHARS: usize = 16_000;

/// 主对话这一轮**真有的**工具，和它有没有那几类运行时工具。
///
/// 子 Agent 的 allowlist 是「定义里勾的 ∩ 这里」。`names` 必须是**当前可调用**的
/// 名字（按需加载没加载的组不算），否则子 Agent 会拿到一个父对话自己都调不到的
/// 工具——而子 Agent 没有 `kivai_load`，永远补不上。
#[derive(Clone, Debug, Default)]
pub struct ParentAvailability {
    pub names: BTreeSet<String>,
    pub web: bool,
    pub media: bool,
    pub skill: bool,
}

/// 跑子 Agent 需要的**全部应用级状态**，都是可克隆的把手。
///
/// 为什么不直接拿 `&AppState`：`spawn_subagent` 是模型在一次工具调用里调的，
/// 工具对象活到 `agent::run` 之外，拿不到 Tauri `State` 的 `'static` 引用。
/// 这里只把真正用得上的几样复制出来——数据库、HTTP、联网缓存、媒体目录和
/// 并发闸门。**不要**往里塞需要 `AppHandle` 的东西：子 Agent
/// 不向界面发事件，也不开窗口。
#[derive(Clone)]
pub struct SubagentRuntime {
    db: Arc<Mutex<Connection>>,
    http: reqwest::Client,
    web_cache: Arc<Mutex<crate::web::cache::WebCache>>,
    media_root: PathBuf,
    /// Kivai 数据目录（工具结果文件在这里的 `tool-results/` 下）。
    data_dir: PathBuf,
    /// 内置默认媒体目录：用户配置的位置不可用时落在这里。
    fallback_media_root: PathBuf,
    runs: Arc<Semaphore>,
    definition_runs: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
    backup_dir: PathBuf,
    /// 全局技能根，和主对话看的是同一个目录。
    skills_root: PathBuf,
    /// 本地文字识别引擎，和主对话同一个来源。
    ///
    /// 子 Agent 的确认器只在完全权限下放行，而识别是只读的、本来就不需要确认，
    /// 不受影响；没有可用的识别提供方时是 `None`，工具会照实说「当前没有可用的文字识别」。
    /// 每次派活时解析一次：用户在两次派活之间配好了识别，下一次就带上了。
    ocr: Option<Arc<dyn crate::document::PageOcr>>,
    /// 语音转写后端（`kivai_transcribe_audio` 用），和主对话同一个来源。
    audio_asr: Option<Arc<dyn crate::voice::file_transcribe::AudioFileTranscriber>>,
    /// 本地配音引擎，和主对话同一个来源。
    speech: Arc<crate::speech::SpeechManager>,
    /// 扩展加载需要的全局扩展目录和窗口登记表，和主对话共用。
    extensions_root: PathBuf,
    extension_windows: crate::deep::extension::WindowRegistry,
}

impl SubagentRuntime {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            db: state.db.clone(),
            http: state.http.clone(),
            web_cache: state.web_cache.clone(),
            media_root: state.media_root(),
            data_dir: state.data_dir(),
            fallback_media_root: state.default_media_root(),
            runs: state.subagent_runs.clone(),
            definition_runs: state.subagent_definition_runs.clone(),
            backup_dir: state
                .db_path
                .parent()
                .map(|d| d.join("backups"))
                .unwrap_or_default(),
            skills_root: state.skills_root(),
            // 这里失败只影响子 Agent 里的 OCR 工具，不该让整次派活失败；
            // 引擎本身惰性，解析一次只是一次目录扫描。
            ocr: match crate::ocr::active_service(state) {
                Ok(engine) => engine,
                Err(e) => {
                    eprintln!("[文字识别] 子 Agent 没有拿到识别引擎：{e}");
                    None
                }
            },
            audio_asr: match crate::voice::active_service(state, None) {
                Ok(service) => service,
                Err(e) => {
                    eprintln!("[语音识别] 子 Agent 没有拿到语音转写后端：{e}");
                    None
                }
            },
            speech: state.speech.clone(),
            extensions_root: state.extensions_root(),
            extension_windows: state.extension_windows.clone(),
        }
    }

    /// 给这个子会话构建配音快照（和主对话同一套云端 + 本地提供方收集逻辑）。
    fn speech_hub(
        &self,
        session_id: &str,
    ) -> Result<Option<Arc<crate::speech::registry::SpeechHub>>> {
        let cloud = self.with_db(|conn| Ok(crate::media::settings::speech_profile_detailed(conn)))?;
        let (cloud_provider, _cloud_reason) = crate::speech::registry::cloud_provider(cloud);
        let mut providers = vec![cloud_provider];
        let deep_on = self.with_db(|conn| Ok(crate::deep::enabled(conn)))?;
        if deep_on {
            let (packages, enabled, grants) = self.with_db(|conn| {
                let loaded = crate::deep::extension::runtime::load(
                    conn,
                    Some(&self.extensions_root),
                    &self.extension_windows,
                    &self.http,
                )?;
                let grants = crate::deep::extension::capability::grants_for(
                    conn,
                    &loaded.discovery.packages,
                )?;
                Ok((loaded.discovery.packages, loaded.enabled_plugins, grants))
            })?;
            let (locals, _local_reason) = crate::speech::registry::collect_local_packages(
                &packages, &enabled, &grants,
            );
            providers.extend(locals);
        }
        let config = self.with_db(|conn| crate::speech::config::load(conn))?;
        let _ = session_id;
        Ok(crate::speech::registry::hub_from_providers(
            self.http.clone(),
            self.speech.clone(),
            providers,
            config,
        ))
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self
            .db
            .lock()
            .map_err(|_| crate::error::KivaiError::Msg("数据库锁坏了。".into()))?;
        f(&conn)
    }

    fn definition_slot(&self, definition_id: &str) -> Arc<Semaphore> {
        let mut map = self
            .definition_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(definition_id.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
    }

}

/// 一次派活的输入。生命周期跟着父轮，不跨 `.await` 后还借外面的东西。
pub struct ChildRequest<'a> {
    pub parent_session_id: &'a str,
    /// 子 Agent 定义 id。运行开始时读一次，之后用这份快照。
    pub definition_id: &'a str,
    /// 这一次要它干什么。原样作为子会话的第一条用户消息。
    pub task: &'a str,
    /// 原始任务（不带计划步骤前缀）。子会话标题只用它，避免标题里出现
    /// 「【当前计划步骤】…」这种给子 Agent 看的上下文。
    pub title_task: &'a str,
    /// 父轮用的接入点/模型（定义没指定时继承）。
    pub parent_endpoint: &'a str,
    pub parent_model: &'a str,
    /// 父轮生效的权限档。子 Agent 只能往下收。
    pub parent_mode: PermissionMode,
    pub availability: &'a ParentAvailability,
    /// 这次运行的取消令牌。
    pub cancel: CancellationToken,
}

/// 一次运行的结果。`text` 是子 Agent 的最终正文；父对话拿到的是内联或卡片。
#[derive(Debug, Clone)]
pub struct ChildOutcome {
    /// 子 Agent 的最终正文（完整，未截断）。
    pub text: String,
    /// 长结果落盘后的相对路径；短结果或落盘失败时为 `None`。
    pub report_path: Option<String>,
    /// 失败原因。取消时也会有一个可读的原因。
    pub error: Option<String>,
    pub cancelled: bool,
    /// 已格式化的单行用量：输入/输出 token、工具调用次数、墙钟耗时。
    ///
    /// 父会话回执和报告头直接用它。服务商不报 token 时，至少还有后两项。
    pub usage: String,
}

/// 主对话档位和定义天花板取更窄的那一档，子 Agent 只按它跑。
fn effective_mode(parent: PermissionMode, ceiling: &str) -> PermissionMode {
    std::cmp::min(parent, PermissionMode::parse(ceiling))
}

/// 跑一次子 Agent。**会等并发名额**，调用方应当把它放在不会阻塞界面的位置。
pub async fn run_child(rt: &SubagentRuntime, req: ChildRequest<'_>) -> Result<ChildOutcome> {
    // ① 读定义快照。之后这条定义改了也不影响这一次——用户 2026-11-14 定的
    //    「运行中改配置只影响下一次」。
    let def = rt.with_db(|conn| defs::get(conn, req.definition_id))?;
    let Some(def) = def else {
        return fail("这个子 Agent 不见了。");
    };
    if !def.enabled {
        return fail(format!("子 Agent「{}」已经停用。", def.name));
    }
    if !rt.with_db(|conn| Ok(crate::deep::enabled(conn)))? {
        return fail("深度AI 关着，子 Agent 跑不了。");
    }
    // 归属校验：定义必须**应用**到父会话所在的在建项目。归档项目的会话拿不到
    // 子 Agent 工具（快照那边已经按 `active_id_for_session` 过滤），这里再挡一次
    // 是为了防手改库、旧快照和后台排队期间的归档。
    let Some(parent_project) = rt.with_db(|conn| {
        project::active_id_for_session(conn, req.parent_session_id)
    })? else {
        return fail("子 Agent 只应用到项目；这条主对话不在任何在建项目里（或项目已归档）。");
    };
    let associated = rt.with_db(|conn| defs::is_associated(conn, &def.id, &parent_project))?;
    if !associated {
        return fail(format!(
            "子 Agent「{}」没有应用到这条主对话所在的项目。",
            def.name
        ));
    }

    // ② 并发闸门。先定义、后全局（顺序理由见模块头）。
    let def_slot = rt.definition_slot(&def.id);
    let _def_permit = tokio::select! {
        _ = req.cancel.cancelled() => return fail("子 Agent 在排队时被取消了。"),
        permit = def_slot.acquire_owned() => permit.map_err(|_| {
            crate::error::KivaiError::Msg("子 Agent 的并发闸门坏了。".into())
        })?,
    };
    let global_slot = rt.runs.clone();
    let _global_permit = tokio::select! {
        _ = req.cancel.cancelled() => return fail("子 Agent 在排队时被取消了。"),
        permit = global_slot.acquire_owned() => permit.map_err(|_| {
            crate::error::KivaiError::Msg("子 Agent 的全局并发闸门坏了。".into())
        })?,
    };

    // 报告头里的「开始」从真正拿到运行名额算起，排队等闸门的时间不算。
    let started = SystemTime::now();

    // ③ 有效模型：定义指定了就用它，否则继承父轮。
    let endpoint_id = def
        .endpoint_id
        .clone()
        .unwrap_or_else(|| req.parent_endpoint.to_string());
    let model = def
        .model
        .clone()
        .unwrap_or_else(|| req.parent_model.to_string());

    // ④ 门禁：子会话挂在项目下，工作目录就是项目目录。打不开就不跑——
    //    让模型对着一个不存在的目录「看图说话」比直接报错更糟。
    //    此时还没建子会话，用父会话问同一件事：两者同项目，结果等价；
    //    预检失败也就不会在库里留下一条空会话。
    let access = rt.with_db(|conn| gate::check(conn, Some(req.parent_session_id)))?;
    let Access::Ready(workspace) = access else {
        return fail("子 Agent 的工作目录打不开（项目目录可能被移走或没有权限）。");
    };
    let root = workspace.root().to_path_buf();

    // ⑤ 工具：当前轮可用 ∩ 定义 allowlist − 禁止项。禁止项再挡一次，
    //    不依赖定义层那一道（旧库、手改库都可能有漏网的）。
    let allowed = effective_tools(&def, req.availability);
    let mode = effective_mode(req.parent_mode, &def.mode_ceiling);

    let (protocol, base_url, api_key) = rt
        .with_db(|conn| crate::turn::endpoint_creds(conn, &endpoint_id))?;
    let context_window = rt
        .with_db(|conn| crate::turn::endpoint_context_window(conn, &endpoint_id, &model))?;

    let mut toolset = ToolSet::new(true, Vec::new());

    // 联网：父轮有、定义也允许时才建。运行时用**子 Agent 自己的**取消令牌，
    // 这样它和主对话的停止互不牵连。
    let web_allowed = allowed.contains("kivai_web_search") || allowed.contains("kivai_web_fetch");
    if req.availability.web && web_allowed {
        let chat_local = rt
            .with_db(|conn| {
                Ok(crate::db::get_endpoint(conn, &endpoint_id)?
                    .is_some_and(|e| crate::provider::is_local_base(&e.base_url)))
            })
            .unwrap_or(false);
        let web = Arc::new(crate::web::WebRuntime::from_db(
            rt.db.clone(),
            rt.web_cache.clone(),
            crate::web::ChatCreds {
                llm: crate::web::Llm {
                    protocol,
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    model: model.clone(),
                },
                local: chat_local,
            },
            req.cancel.clone(),
        ));
        toolset = toolset.with_web(crate::web::tools::tools(web));
    }

    // ⑥ 建子会话。放在所有会失败的预检之后：门禁、凭据、窗口任一失败都不留
    //    空会话。标题带上名字和任务开头，方便以后在库里认出是哪一次。
    if req.cancel.is_cancelled() {
        return fail("子 Agent 在启动前被取消了。");
    }
    let title = child_title(&def, req.title_task);
    let session = rt.with_db(|conn| {
        crate::db::create_subagent_session(
            conn,
            &parent_project,
            req.parent_session_id,
            &title,
            Some(&endpoint_id),
            Some(&model),
        )
    })?;
    // 用户这一条任务紧跟着落库：从「建会话」到「有任务」只有一个 DB 调用，
    // 后面即使媒体/技能/提示词装配失败，留下的也是可读的记录，不是空会话。
    if let Err(e) = rt.with_db(|conn| {
        crate::db::append_message(conn, &session.id, "user", req.task, None, None, None)?;
        Ok(())
    }) {
        let cleanup = rt
            .with_db(|conn| crate::db::delete_session_with_cleanup(conn, &session.id))
            .unwrap_or_default();
        crate::tools::archive::remove_result_files(&rt.data_dir, &cleanup.files);
        for sid in cleanup.session_dirs {
            if let Err(err) = crate::tools::archive::remove_session_results(&rt.data_dir, &sid) {
                eprintln!("[归档] 工具结果目录没删干净：{err}");
            }
        }
        return Err(e);
    }

    // 媒体：和主对话同一套配置，运行时挂子会话 id（生成的文件跟着子会话走）。
    if req.availability.media
        && (allowed.contains("kivai_generate_image")
            || allowed.contains("kivai_generate_video")
            || allowed.contains("kivai_generate_speech"))
    {
        let image = rt.with_db(|conn| {
            Ok(crate::media::settings::resolve(
                conn,
                crate::media::settings::MediaRole::Image,
            ))
        })?;
        let video = rt.with_db(|conn| {
            Ok(crate::media::settings::resolve(
                conn,
                crate::media::settings::MediaRole::Video,
            ))
        })?;
        let speech = rt.speech_hub(&session.id)?;
        let media = Arc::new(crate::media::runtime::MediaRuntime::new(
            rt.http.clone(),
            session.id.clone(),
            rt.media_root.clone(),
            rt.fallback_media_root.clone(),
            crate::media::storage::MediaPolicy {
                mode,
                boundary: Some(root.clone()),
            },
            image,
            video,
            speech,
            Vec::new(),
        ));
        toolset = toolset.with_media(crate::media::tools::tools(media));
    }

    // 技能：项目里有 `.agents/skills` / `.kivai/skills`，或者全局目录里有，
    // 才挂。项目同名技能盖掉全局的那条，和主对话一致。
    if req.availability.skill && allowed.contains("kivai_skill") {
        let global = rt.skills_root.clone();
        let skill = crate::deep::tools::skill::SkillTool::discover_cached(Some(&root), &global)
            .or_else(|| crate::deep::tools::skill::SkillTool::discover_cached(None, &global));
        if let Some(skill) = skill {
            // 和主对话读同一份设置：条数上限是全局的，`.agents` 要不要跳过
            // 由项目说明自动决定（同一份 `project_memory` 缓存）。子 Agent
            // 一定挂在项目下，`root` 就是项目目录。
            let max_entries = rt
                .with_db(|conn| Ok(crate::deep::skill_index::max_entries(conn)))
                .unwrap_or(crate::deep::skill_index::DEFAULT_MAX_ENTRIES);
            // 子 Agent 一定挂在项目下：项目记忆照记（进程内只判断一次），
            // `.agents` 索引要不要跳过再看项目里有没有这类技能。
            let docs_reliance = crate::project_memory::relies_on_project_docs(&root);
            let skip_agents = docs_reliance && skill.has_agents_skills();
            let hidden = skip_agents && skill.has_agents_skills();
            toolset = toolset
                .with_skill_index(skill.index(max_entries, skip_agents))
                .with_skill_project_hidden(hidden)
                .with_skills(vec![skill as Arc<dyn crate::tools::Tool>]);
        }
    }

    let toolset = toolset
        .with_mode(mode)
        .restricted_to(allowed.iter().cloned());

    // ⑦ system prompt：职责、项目说明、工具清单。没有深度记忆、没有用户身份。
    let docs = if def.read_project_docs {
        crate::project_docs::load_cached(&root)
    } else {
        None
    };
    let system = system_prompt(&def, &root, mode, &toolset, docs.as_deref());

    // 子会话刚建出来时是默认档位（Auto）；主对话没把用户会话的档位复制给它，
    // 子 Agent 按「不干涉」跑。`max_tokens` 只在 Anthropic 协议下生效。
    let max_tokens = if protocol == Protocol::Anthropic {
        rt.with_db(|conn| crate::turn::endpoint_settings(conn, &endpoint_id))?
            .anthropic
            .max_tokens
    } else {
        None
    };
    let ctx = crate::turn::TurnContext {
        protocol,
        base_url,
        api_key,
        messages: vec![
            crate::domain::ChatMessage::system(system),
            crate::domain::ChatMessage::user(req.task),
        ],
        origins: vec![
            crate::turn::MessageOrigin::System,
            crate::turn::MessageOrigin::Synthetic,
        ],
        anchor_message_id: String::new(),
        prompt: crate::prompt_layout::SystemPrompt::default(),
        summary: None,
        history_note: None,
        // 子 Agent 的提示词整份进 system，没有需要后移的记忆段。
        tail_note: None,
        // 子 Agent 的对话是临时拼的，没有跨轮缓存基准。
        prev_request: None,
        // 临时拼的对话没有历史回放，不存在改写。
        replay_rewrote: false,
        context_window,
        thinking: session.thinking_level,
        max_tokens,
        // 子 Agent 不能再派子 Agent，名单是空的。
        roster_tokens: 0,
        injected_deep: Vec::new(),
        // 子 Agent 不会从计划卡片上收到选择。
        plan_choice: None,
        // 子 Agent 的工具清单在整轮里固定，不需要重拼。
        refresh_prompt: None,
    };

    // 缓存命中：上一次真实请求已经证明这个模型不能聊天，不再撞一遍。
    // 键要在 `ctx` 被 move 进 `agent::run` 之前留一份。
    let (cap_protocol, cap_base_url) = (ctx.protocol, ctx.base_url.clone());
    let cached = crate::chat_capability::failure(&cap_base_url, cap_protocol, &model);
    let cached_hit = cached.is_some();
    // 媒体工具写到用户指定目录的文件在这里攒着，落库时一起登记。
    let outputs = crate::deep::output::OutputBuffer::new();
    let mut outcome = match cached {
        Some(message) => crate::agent::AgentOutcome::cached_failure(message),
        None => {
            let backup_dir = rt.backup_dir.clone();
            // 每次子 Agent 运行各一份读状态：它和父会话不共享上下文，压缩后
            // 重新摆文件内容的判据也不该跨父会话混用。
            let read_state = crate::tools::read_state::ReadState::new();
            let confirmer = FullOnlyConfirmer::new(mode);
            let env = crate::agent::AgentEnv {
                confirmer: &confirmer,
                backup_dir: &backup_dir,
                // 子 Agent 即使处于完全权限能改文件，也还没接回滚检查点：
                // 父会话按消息里的工具调用 id 列检查点，列不到子会话里的调用。
                checkpoints: None,
                background_tasks: None,
                verify: None,
                apps: &[],
                tools: &toolset,
                default_source: ToolSource::Deep,
                outputs: Some(&outputs),
                // 子 Agent 是执行者：计划只读地写在任务说明里，不能改父会话的计划。
                plan: None,
                // 也不能自己再往外派活：中转只给主对话。
                relay: None,
                page: None,
                browser: None,
                mode,
                // 子 Agent 不注册 `kivai_tool_result`；工具轮次也不落库。
                turn_sink: None,
                summary_sink: None,
                read_state: Some(&read_state),
                // 子 Agent 看不见父会话里的附件：它只做被交代的任务。
                attachments: None,
                ocr: rt.ocr.clone(),
                audio_asr: rt.audio_asr.clone(),
            };
            let tx: Channel<StreamEvent> =
                Channel::new(|_body: tauri::ipc::InvokeResponseBody| Ok(()));
            crate::agent::run(
                &rt.http,
                ctx,
                &model,
                Some(&workspace),
                &env,
                &tx,
                req.cancel.clone(),
            )
            .await
        }
    };
    // 墙钟耗时只算到模型跑完为止，不把之后的落库/写报告算进去。
    let finished = SystemTime::now();

    // ⑧ 和主对话共用能力缓存：成功记成功；「这个模型不能聊天」记失败。
    if !cached_hit {
        if outcome.error.is_none() {
            crate::chat_capability::record_success(&cap_base_url, cap_protocol, &model);
        } else if outcome.error_kind == crate::error::FailureKind::ModelUnavailable
            && let Some(msg) = outcome.error.as_deref()
        {
            crate::chat_capability::record_failure(&cap_base_url, cap_protocol, &model, msg);
        }
        // 临时或配置类的失败：不记，下一轮照常再试。
    }

    // ⑨ 完整正文落进子会话；父对话只拿摘要。
    let cancelled = req.cancel.is_cancelled();
    let mut stored = outcome.text.clone();
    if stored.trim().is_empty() {
        if let Some(err) = &outcome.error {
            stored = format!("（子 Agent 没有产出正文：{err}）");
        } else if cancelled {
            stored = "（子 Agent 被取消了。）".to_string();
        }
    }

    // `stored` 被替换/追加过（没有正文时补的解释）时，段落也要带上它，
    // 否则界面按段落渲染会看不到这句说明。
    if stored != outcome.text {
        let tail = stored
            .strip_prefix(outcome.text.as_str())
            .unwrap_or(&stored);
        if !tail.trim().is_empty() {
            match outcome.segments.last_mut() {
                Some(crate::domain::MessageSegment::Text { text }) => text.push_str(tail),
                _ => outcome
                    .segments
                    .push(crate::domain::MessageSegment::Text {
                        text: tail.to_string(),
                    }),
            }
        }
    }
    let saved = rt.with_db(|conn| {
        crate::turn::save_assistant_in(
            conn,
            &session.id,
            Some(&endpoint_id),
            &model,
            &stored,
            Some(&outcome.thinking),
            outcome.stats.as_ref(),
            (!outcome.traces.is_empty()).then_some(outcome.traces.as_slice()),
            (!outcome.segments.is_empty()).then_some(outcome.segments.as_slice()),
            &outcome.images,
            None,
            &rt.media_root,
            &rt.fallback_media_root,
        )
    })?;

    // 媒体工具写到用户指定目录的文件：和主对话同一个出口，自动登记成产出。
    let drafts = outputs.drain();
    if !drafts.is_empty() {
        let message_id = saved.as_ref().map(|m| m.id.clone());
        rt.with_db(|conn| {
            crate::deep::output::persist(conn, &session.id, message_id.as_deref(), &drafts)
        })?;
    }

    let elapsed = finished.duration_since(started).unwrap_or_default();
    let usage = usage_line(outcome.stats.as_ref(), outcome.traces.len(), elapsed);

    let error = if cancelled {
        Some("子 Agent 被取消了。".to_string())
    } else {
        outcome.error.clone()
    };
    let status = if cancelled {
        "已取消"
    } else if error.is_some() {
        "未跑完"
    } else {
        "完成"
    };
    // 父会话可能在子 Agent 跑的时候被删了。别在已经清掉的目录里再长出一份
    // 没人认领的报告；下一次启动清扫也兜得住，但能当场不写更好。
    let parent_alive = rt
        .with_db(|conn| Ok(crate::db::get_session(conn, req.parent_session_id)?.is_some()))
        .unwrap_or(false);
    let report_path = parent_alive
        .then(|| {
            crate::subagent_reports::write(&crate::subagent_reports::Report {
                root: &root,
                parent_session_id: req.parent_session_id,
                child_session_id: &session.id,
                agent_name: &def.name,
                model: &model,
                task: req.task,
                text: &stored,
                status,
                error: error.as_deref(),
                usage: &usage,
                started,
                finished,
            })
        })
        .flatten();

    Ok(ChildOutcome {
        text: stored,
        report_path,
        error,
        cancelled,
        usage,
    })
}

/// 定义里的工具 ∩ 父轮可用工具，再减一遍禁止项。
fn effective_tools(def: &Subagent, availability: &ParentAvailability) -> BTreeSet<String> {
    def.tools
        .iter()
        .filter(|name| availability.names.contains(name.as_str()))
        .filter(|name| !defs::BLOCKED_TOOLS.contains(&name.as_str()))
        .cloned()
        .collect()
}

fn child_title(def: &Subagent, task: &str) -> String {
    let brief: String = task
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(24)
        .collect();
    if brief.is_empty() {
        format!("子 Agent · {}", def.name)
    } else {
        format!("子 Agent · {} · {brief}", def.name)
    }
}

fn system_prompt(
    def: &Subagent,
    root: &Path,
    mode: PermissionMode,
    toolset: &ToolSet,
    docs: Option<&crate::project_docs::ProjectDocs>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "你是 Kivai（开元）里的子 Agent「{}」。\
         你由主对话派出来干一件具体的事：看不到主对话的历史，也没有用户可问。\n\n",
        def.name
    ));
    out.push_str("## 你的职责\n\n");
    out.push_str(&def.purpose);
    out.push_str("\n\n## 工作范围\n\n");
    out.push_str(&format!(
        "- 工作目录：`{}`\n- 权限档：{}（子 Agent 只能收窄，不能超过主对话当前这一档）\n",
        root.display(),
        mode.label()
    ));
    if mode == PermissionMode::Full {
        out.push_str(
            "- 当前是完全权限：需要确认的动作（覆盖已有文件、非白名单命令等）会直接放行，\
             不用停下来等确认；程序黑名单、工具自身的能力边界和路径规范化仍然有效，\
             被拒时换一条路，或者在结论里说明卡在哪。\n",
        );
    } else {
        out.push_str(
            "- 遇到需要用户点头才能做的事（覆盖已有文件、非白名单命令等），工具会直接拒绝。\
             不要反复重试同一个动作；换一条不需要确认的路，或者在结论里说明卡在哪。\n",
        );
    }
    out.push_str("\n");
    out.push_str(&crate::environment::section(Some(root), true));

    let names: Vec<String> = toolset
        .specs()
        .into_iter()
        .map(|s| s.name)
        .collect();
    if names.is_empty() {
        out.push_str("\n## 工具\n\n这一轮没有可用工具。只根据上面的职责、任务和项目说明回答。\n");
    } else {
        out.push_str("\n## 可用工具\n\n");
        out.push_str(&names.join("、"));
        out.push_str(
            "\n\n工具的具体参数以请求里的声明为准。需要读文件就先读，不要猜内容。\n",
        );
    }

    // 技能索引：和主对话同一份清单、同一段文案（项目在前、全局在后）。
    // 项目开关跳过 `.agents` 时也补同一句兜底；清单整个为空则退回 SKILL_ADDON。
    if !toolset.skill_index().is_empty() {
        out.push_str(&crate::deep::prompt::skill_section(
            toolset.skill_index(),
            false,
        ));
        if toolset.skill_project_hidden() {
            out.push_str(&crate::deep::prompt::skill_project_hidden(false));
        }
    } else if toolset.has_skill_tool() {
        out.push_str(&crate::deep::prompt::skill_addon(false));
    }

    out.push_str(
        "\n## 交回什么\n\n\
         完成后用中文交一份能直接给主对话用的结论。默认最后一条回复的开头按下面四项写，\
         短任务允许只写「结论」和「关键文件」，别把细节堆进这四项\
         （主对话通常只看到这段预览）：\n\n\
         - 结论：2–4 行。第一行说完成没有；没做完的，说清做到哪一步、还差什么、为什么。\n\
         - 关键文件：`路径:行号`，最多 5 条。\n\
         - 改动：做了什么，最多 5 条；只读任务写「无改动」。\n\
         - 问题：卡住的、需要主对话决定的；没有写「无」。\n\n\
         **如果「你的职责」里已经指定了专门的交回结构**（比如方案规划的分步方案），\
         就优先按职责里的结构写，不要硬套上面这四项；但仍要说清关键文件、\
         风险和卡住/待决定的问题，第一行仍先给结论。\
         四项（或职责指定的结构）之后可以继续写依据（命令输出、来源等）。\
         不要客套话，不要复述任务。\n",
    );
    if let Some(docs) = docs {
        out.push_str(&crate::project_docs::section(docs));
    }
    out
}

/// 按字符截断，保留头 75% + 尾 25%。
///
/// 用字符而不是字节：中文按字节切会切出半个字，父对话拿到的第一句话就是个乱码。
pub(super) fn clip_summary(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= SUMMARY_MAX_CHARS {
        return text.to_string();
    }
    let head_len = SUMMARY_MAX_CHARS * 3 / 4;
    let tail_len = SUMMARY_MAX_CHARS - head_len;
    let omitted = chars.len() - head_len - tail_len;
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!(
        "{head}\n\n{}\n\n{tail}",
        crate::tool_replay::middle_omitted_marker(omitted)
    )
}

/// 单行用量。token 只有服务商报了才写；工具次数和墙钟耗时永远有。
///
/// 「输入」是本轮所有请求的累计（成本总账），不是上下文占用量——和界面的
/// 「输入 token」口径一致。工具次数包含失败调用。
fn usage_line(stats: Option<&GenStats>, tool_calls: usize, elapsed: Duration) -> String {
    let mut parts: Vec<String> = Vec::new();
    let (input, output) = stats
        .map(|s| (s.prompt_tokens, s.output_tokens))
        .unwrap_or((None, None));
    let mut tokens = String::new();
    if let Some(n) = input {
        tokens.push_str(&format!("输入 {}", fmt_tokens(n)));
    }
    if let Some(n) = output {
        if !tokens.is_empty() {
            tokens.push_str(" / ");
        }
        tokens.push_str(&format!("输出 {}", fmt_tokens(n)));
    }
    if !tokens.is_empty() {
        tokens.push_str(" token");
        parts.push(tokens);
    }
    parts.push(format!("{tool_calls} 次工具调用"));
    parts.push(format!("用时 {}", fmt_duration(elapsed)));
    parts.join(" · ")
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{} 时 {} 分", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{secs} 秒")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::confirm::{Ask, AskKind, Confirmer};

    fn def(tools: &[&str], ceiling: &str) -> Subagent {
        Subagent {
            id: "def-1".into(),
            project_ids: vec!["p-1".into()],
            name: "代码审查".into(),
            purpose: "看改动".into(),
            endpoint_id: None,
            model: None,
            tools: tools.iter().map(|s| s.to_string()).collect(),
            mode_ceiling: ceiling.into(),
            background_ok: false,
            read_project_docs: true,
            enabled: true,
            built_in: false,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn tools_are_intersected_and_blocked_names_are_removed() {
        let d = def(
            &["kivai_read_file", "kivai_shell", "kivai_web_search"],
            "default",
        );
        let avail = ParentAvailability {
            names: [
                "kivai_read_file",
                "kivai_shell",
                "kivai_web_search",
                "kivai_write_file",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            ..Default::default()
        };
        let got = effective_tools(&d, &avail);
        assert!(got.contains("kivai_read_file"));
        assert!(got.contains("kivai_web_search"));
        // 定义层禁止项再挡一次，即使旧库/手改库里漏进来。
        assert!(!got.contains("kivai_shell"));
        // 父轮没有提供的不能凭空出现。
        assert!(!got.contains("kivai_write_file"));
    }

    #[test]
    fn summary_keeps_head_and_tail_and_counts_chars() {
        let text = format!("{}{}", "头".repeat(SUMMARY_MAX_CHARS), "尾".repeat(100));
        let clipped = super::clip_summary(&text);
        assert!(clipped.chars().count() < text.chars().count());
        assert!(clipped.starts_with('头'));
        assert!(clipped.ends_with('尾'));
        assert!(clipped.contains("省略"));
    }

    #[test]
    fn short_summary_is_untouched() {
        assert_eq!(super::clip_summary("结论"), "结论");
    }

    fn ask_brief() -> Ask {
        Ask {
            summary: "改文件".into(),
            preview: "新".into(),
            existing: Some("旧".into()),
            kind: AskKind::Edit,
            grant: None,
            persist: None,
            scope: None,
        }
    }

    /// 完全权限透传：只有子 Agent 生效档位真的是 Full 才放行；其余档位没人可问就拒绝。
    #[tokio::test]
    async fn child_confirmer_only_lets_full_permission_through() {
        let brief = ask_brief();
        let cancel = CancellationToken::new();
        let full = FullOnlyConfirmer::new(PermissionMode::Full);
        assert!(
            full.ask("kivai_edit_file", &brief, &cancel).await.unwrap(),
            "完全权限下子 Agent 的动作不该因为「没人可问」被拒"
        );
        for mode in [PermissionMode::Default, PermissionMode::ReadOnly] {
            let c = FullOnlyConfirmer::new(mode);
            assert!(
                !c.ask("kivai_edit_file", &brief, &cancel).await.unwrap(),
                "{mode:?} 下没有人在屏幕前，不能默认放行"
            );
        }
    }

    /// 定义天花板仍然只收窄：主对话 Full 遇到 read_only / default 天花板时拿不到 Full。
    #[test]
    fn child_mode_is_still_capped_by_definition_ceiling() {
        assert_eq!(
            effective_mode(PermissionMode::Full, "full"),
            PermissionMode::Full
        );
        assert_eq!(
            effective_mode(PermissionMode::Full, "default"),
            PermissionMode::Default
        );
        assert_eq!(
            effective_mode(PermissionMode::Full, "read_only"),
            PermissionMode::ReadOnly
        );
        assert_eq!(
            effective_mode(PermissionMode::Default, "full"),
            PermissionMode::Default
        );
        assert_eq!(
            effective_mode(PermissionMode::ReadOnly, "full"),
            PermissionMode::ReadOnly
        );
    }

    #[test]
    fn usage_line_without_stats_still_reports_tools_and_time() {
        assert_eq!(
            usage_line(None, 3, Duration::from_secs(75)),
            "3 次工具调用 · 用时 1 分 15 秒"
        );
    }

    #[test]
    fn usage_line_formats_tokens_and_omits_missing_side() {
        let both = GenStats {
            prompt_tokens: Some(12_300),
            output_tokens: Some(4_500),
            ..Default::default()
        };
        assert_eq!(
            usage_line(Some(&both), 7, Duration::from_secs(0)),
            "输入 12.3K / 输出 4.5K token · 7 次工具调用 · 用时 0 秒"
        );
        let input_only = GenStats {
            prompt_tokens: Some(999),
            ..Default::default()
        };
        assert_eq!(
            usage_line(Some(&input_only), 0, Duration::from_secs(3600)),
            "输入 999 token · 0 次工具调用 · 用时 1 时 0 分"
        );
    }

    // ── 派活前的拒绝路径 ──
    //
    // 这三条都是**在拿到并发名额之前**返回的：只读一次库、不建子会话、不碰
    // 网络。测的是「谁能派活」这个边界，不是模型怎么答。

    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-subagent-run-{tag}-{}",
                crate::db::new_id()
            ));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            Self(dir.join("kivai.db"))
        }

        /// 临时目录本身，用来放项目目录。跟着 `Drop` 一起删。
        fn root(&self) -> &Path {
            self.0.parent().expect("临时目录")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn workspace(tag: &str) -> (TempDb, AppState) {
        let tmp = TempDb::new(tag);
        let state = AppState::new(tmp.0.clone()).expect("建临时 state");
        (tmp, state)
    }

    fn subagent_session_count(state: &AppState) -> i64 {
        state
            .with_db(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE kind = 'subagent'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    }

    fn draft(name: &str, project_ids: &[&str]) -> crate::domain::SubagentDraft {
        crate::domain::SubagentDraft {
            name: name.into(),
            purpose: "看代码".into(),
            project_ids: project_ids.iter().map(|s| s.to_string()).collect(),
            endpoint_id: None,
            model: None,
            tools: vec!["kivai_read_file".into()],
            mode_ceiling: "default".into(),
            background_ok: false,
            read_project_docs: true,
            enabled: true,
        }
    }

    fn request<'a>(
        parent_session_id: &'a str,
        definition_id: &'a str,
        availability: &'a ParentAvailability,
        cancel: CancellationToken,
    ) -> ChildRequest<'a> {
        ChildRequest {
            parent_session_id,
            definition_id,
            task: "看看这段改动",
            title_task: "看看这段改动",
            parent_endpoint: "ep-1",
            parent_model: "model-1",
            parent_mode: PermissionMode::ReadOnly,
            availability,
            cancel,
        }
    }

    async fn rejection(state: &AppState, session_id: &str, definition_id: &str) -> String {
        let rt = SubagentRuntime::from_state(state);
        let availability = ParentAvailability::default();
        run_child(
            &rt,
            request(
                session_id,
                definition_id,
                &availability,
                CancellationToken::new(),
            ),
        )
        .await
        .expect_err("这一条不该派得出去")
        .to_string()
    }

    /// 未分组会话没有项目：子 Agent 只能应用到项目，不回落全局目录。
    #[tokio::test]
    async fn an_unassigned_session_cannot_spawn_a_subagent() {
        let (_tmp, state) = workspace("unassigned");
        let (session_id, definition_id) = state
            .with_db(|conn| {
                crate::deep::settings::set_enabled(conn, true)?;
                let def = defs::create(conn, draft("审查", &[]))?;
                let session = crate::db::create_session(conn, None, None, None)?;
                Ok((session.id, def.id))
            })
            .unwrap();

        let err = rejection(&state, &session_id, &definition_id).await;
        assert!(err.contains("只应用到项目"), "{err}");
        assert_eq!(subagent_session_count(&state), 0);
    }

    /// 归档项目的会话是只读的：即使定义还关联着这个项目，也不能派活。
    #[tokio::test]
    async fn an_archived_projects_session_cannot_spawn_a_subagent() {
        let (tmp, state) = workspace("archived");
        let project_dir = tmp.root().join("archived");
        std::fs::create_dir_all(&project_dir).unwrap();
        let (session_id, definition_id) = state
            .with_db(|conn| {
                crate::deep::settings::set_enabled(conn, true)?;
                let p = project::create(conn, "项目", &project_dir.to_string_lossy())?;
                let def = defs::create(conn, draft("审查", &[&p.id]))?;
                let session = crate::db::create_session(conn, Some(&p.id), None, None)?;
                project::archive(conn, &p.id)?;
                Ok((session.id, def.id))
            })
            .unwrap();

        let err = rejection(&state, &session_id, &definition_id).await;
        assert!(err.contains("或项目已归档"), "{err}");
        assert_eq!(subagent_session_count(&state), 0);
    }

    /// 定义没应用到这个项目：名字在库里，但对这条主对话不可见。
    #[tokio::test]
    async fn a_definition_not_applied_to_the_parents_project_cannot_spawn() {
        let (tmp, state) = workspace("not-associated");
        let dir_a = tmp.root().join("a");
        let dir_b = tmp.root().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let (session_id, definition_id) = state
            .with_db(|conn| {
                crate::deep::settings::set_enabled(conn, true)?;
                let a = project::create(conn, "A", &dir_a.to_string_lossy())?;
                let b = project::create(conn, "B", &dir_b.to_string_lossy())?;
                let def = defs::create(conn, draft("审查", &[&b.id]))?;
                let session = crate::db::create_session(conn, Some(&a.id), None, None)?;
                Ok((session.id, def.id))
            })
            .unwrap();

        let err = rejection(&state, &session_id, &definition_id).await;
        assert!(err.contains("没有应用到"), "{err}");
        assert_eq!(subagent_session_count(&state), 0);
    }

    /// 项目目录在派活前被删/移走：门禁失败，不能留下空子会话。
    #[tokio::test]
    async fn a_broken_project_directory_leaves_no_subagent_session() {
        let (tmp, state) = workspace("broken-dir");
        let project_dir = tmp.root().join("gone");
        std::fs::create_dir_all(&project_dir).unwrap();
        let (session_id, definition_id) = state
            .with_db(|conn| {
                crate::deep::settings::set_enabled(conn, true)?;
                let p = project::create(conn, "项目", &project_dir.to_string_lossy())?;
                let def = defs::create(conn, draft("审查", &[&p.id]))?;
                let session = crate::db::create_session(conn, Some(&p.id), None, None)?;
                Ok((session.id, def.id))
            })
            .unwrap();
        std::fs::remove_dir_all(&project_dir).unwrap();

        let err = rejection(&state, &session_id, &definition_id).await;
        assert!(err.contains("工作目录打不开"), "{err}");
        assert_eq!(subagent_session_count(&state), 0);
    }

    /// 接入点在派活前被删：凭据读不到，同样不能留下空子会话。
    #[tokio::test]
    async fn a_missing_endpoint_leaves_no_subagent_session() {
        let (tmp, state) = workspace("missing-endpoint");
        let project_dir = tmp.root().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let (session_id, definition_id) = state
            .with_db(|conn| {
                crate::deep::settings::set_enabled(conn, true)?;
                let p = project::create(conn, "项目", &project_dir.to_string_lossy())?;
                let def = defs::create(conn, draft("审查", &[&p.id]))?;
                let session = crate::db::create_session(conn, Some(&p.id), None, None)?;
                Ok((session.id, def.id))
            })
            .unwrap();

        // 默认请求里的 `ep-1` 在库里不存在；定义也没指定 endpoint，于是继承它。
        let err = rejection(&state, &session_id, &definition_id).await;
        assert!(err.contains("AI 模型不见了"), "{err}");
        assert_eq!(subagent_session_count(&state), 0);
    }
}
