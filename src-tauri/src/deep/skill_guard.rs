//! 草稿的写前防线：**敏感信息**和**重复技能**。
//!
//! 两件事都只做确定性判断，不调模型：
//!
//! 1. **敏感信息**——技能正文会进提示词、可能被分享出去，里面不该躺着真实密钥、
//!    令牌、本机用户目录或内网地址。命中就拒收草稿，并让模型换成占位符。错误信息
//!    只说「第几行像什么」，**不回显命中的内容**——否则密钥又跟着错误信息进了对话。
//! 2. **重复**——名字写法、描述或正文和现有技能/待审核草稿几乎一样时，拒收新的
//!    草稿，并告诉模型：是在更新那条就把 name 写成它的目录名，是另一件事就写清楚
//!    区别。只做字面相似（字符二元组 Dice），不做 embedding：Kivai 不绑定模型，
//!    这里不能假设有向量服务。宁可漏判，也不误杀两条只是都用「文件」这个词的技能。
//!
//! 判据只有 [`check`] 一个入口：模型工具在弹确认框**之前**调它（用户看不到注定
//! 失败的框），[`skills::write_draft_with`] 落盘前再调一次（后台评审和其它调用方
//! 也走同一条路）。固定/锁定不在这里判——那是 [`skill_state`] 和草稿工具的职责。
//!
//! 用户自己把 `SKILL.md` 放进技能目录不受这道防线约束：那是用户的东西，拦它
//! 等于替用户管他自己的文件。

use super::skills::{self, Roots, SKILL_FILE};
use std::collections::HashSet;

/// 描述的字符二元组相似度到这个程度，就当「说的是同一件事」。
const DESC_DICE: f64 = 0.85;
/// 正文更高一点：正文长，偶然重合的多；只有几乎整份一样才拦。
const BODY_DICE: f64 = 0.9;
/// 太短的文本不参与相似度判断，否则「安装依赖」和「安装工具」会撞车。
const MIN_DESC_BIGRAMS: usize = 10;
const MIN_BODY_BIGRAMS: usize = 80;
/// 正文只比开头这么多字符：足够认出「同一份」，又不用把 64KB 全读进来。
const BODY_SAMPLE_CHARS: usize = 4000;

/// 草稿写前的唯一判断入口。
pub fn check(
    roots: &Roots,
    name: &str,
    description: &str,
    body: &str,
) -> Result<(), String> {
    scan_secrets(name, description, body)?;
    check_duplicates(roots, name, description, body)
}

// ── 敏感信息 ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeakKind {
    Secret,
    HomePath,
    PrivateAddress,
}

struct Leak {
    kind: LeakKind,
    offset: usize,
}

fn scan_secrets(name: &str, description: &str, body: &str) -> Result<(), String> {
    for (label, text) in [("技能名", name), ("描述", description), ("正文", body)] {
        let Some(leak) = find_leak(text) else {
            continue;
        };
        let place = if label == "正文" {
            format!("正文第 {} 行", line_of(text, leak.offset))
        } else {
            label.to_string()
        };
        let message = match leak.kind {
            LeakKind::Secret => format!(
                "草稿没有写：{place}像真实密钥或令牌。技能说明里不要写真的 key；\
                 换成 <API_KEY> 这类占位符，或者让用户自己填。"
            ),
            LeakKind::HomePath => format!(
                "草稿没有写：{place}有本机用户目录（C:\\Users\\… / /home/…）。\
                 技能要能跨机器用，改成 <项目目录> 或相对路径。"
            ),
            LeakKind::PrivateAddress => format!(
                "草稿没有写：{place}有内网地址（10.x / 172.16-31.x / 192.168.x）。\
                 换成 <LAN_IP> 这类占位符，别把某台机器的地址写死。"
            ),
        };
        return Err(message);
    }
    Ok(())
}

fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

fn find_leak(text: &str) -> Option<Leak> {
    let secret = find_vendor_token(text)
        .or_else(|| find_jwt(text))
        .or_else(|| find_generic_token(text));
    if let Some(offset) = secret {
        return Some(Leak {
            kind: LeakKind::Secret,
            offset,
        });
    }
    if let Some(offset) = find_home_path(text) {
        return Some(Leak {
            kind: LeakKind::HomePath,
            offset,
        });
    }
    find_private_ip(text).map(|offset| Leak {
        kind: LeakKind::PrivateAddress,
        offset,
    })
}

/// 各家服务商的密钥前缀。后面跟足够长的密钥字符才算。
fn find_vendor_token(text: &str) -> Option<usize> {
    // (前缀, 后面至少要有多长的密钥字符)
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-", 20),
        ("sk_live_", 20),
        ("sk_test_", 20),
        ("ghp_", 30),
        ("gho_", 30),
        ("ghu_", 30),
        ("ghs_", 30),
        ("ghr_", 30),
        ("github_pat_", 30),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxa-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
    ];
    for &(prefix, min) in PREFIXES {
        for (offset, _) in text.match_indices(prefix) {
            let run = token_run(&text[offset + prefix.len()..]);
            if run >= min {
                return Some(offset);
            }
        }
    }
    // AWS access key：AKIA + 16 位大写字母/数字。
    for (offset, _) in text.match_indices("AKIA") {
        let rest = &text[offset + 4..];
        if rest
            .chars()
            .take(16)
            .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            .count()
            == 16
        {
            return Some(offset);
        }
    }
    // PEM 私钥头。
    for (offset, _) in text.match_indices("-----BEGIN ") {
        if text[offset..].chars().take(60).collect::<String>().contains("PRIVATE KEY-----") {
            return Some(offset);
        }
    }
    // URL 里带用户名口令：scheme://user:password@host
    if let Some(offset) = find_url_credentials(text) {
        return Some(offset);
    }
    None
}

fn token_run(text: &str) -> usize {
    text.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .count()
}

fn find_jwt(text: &str) -> Option<usize> {
    for (offset, _) in text.match_indices("eyJ") {
        let rest = &text[offset..];
        let run = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .count();
        if run < 60 {
            continue;
        }
        let token: String = rest.chars().take(run).collect();
        // JWT = 三段 base64url；后两段都以 eyJ 开头（JSON 的 `{` 编码后是 eyJ）。
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 3
            && parts[1].starts_with("eyJ")
            && parts[2].chars().count() >= 20
        {
            return Some(offset);
        }
    }
    None
}

/// `api_key: xxxx` / `password = xxxx` 这一类。占位符和明显的示例值放行。
fn find_generic_token(text: &str) -> Option<usize> {
    const WORDS: &[&str] = &[
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "access-token",
        "auth_token",
        "secret",
        "password",
        "passwd",
        "pwd",
    ];
    let lower = text.to_ascii_lowercase();
    for word in WORDS {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(word) {
            let offset = from + pos;
            from = offset + word.len();
            // 左边必须是词边界，别把 "secretKey" 里的 secret 当赋值。
            if offset > 0 && lower.as_bytes()[offset - 1].is_ascii_alphanumeric() {
                continue;
            }
            let rest = &text[offset + word.len()..];
            let rest = rest.trim_start();
            if !(rest.starts_with(':') || rest.starts_with('=')) {
                continue;
            }
            let value = value_after(&rest[1..]);
            if value.len() >= 16 && !is_placeholder(value) {
                return Some(offset);
            }
        }
    }
    None
}

fn value_after(text: &str) -> &str {
    let text = text.trim_start();
    let text = text.trim_start_matches(['"', '\'']);
    let end = text
        .char_indices()
        .find(|&(_, c)| {
            !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '~'))
        })
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    &text[..end]
}

fn is_placeholder(value: &str) -> bool {
    const MARKERS: &[&str] = &[
        "your",
        "example",
        "placeholder",
        "redacted",
        "changeme",
        "change-me",
        "dummy",
        "sample",
        "todo",
        "xxxx",
    ];
    let lower = value.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn find_url_credentials(text: &str) -> Option<usize> {
    let mut search = text;
    let mut base = 0;
    while let Some(pos) = search.find("://") {
        let start = base + pos;
        let after = &text[start + 3..];
        // 用户口令在 authority 里：到第一个 / 或空白之前找 user:pass@
        let end = after
            .find(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(after.len());
        let authority = &after[..end];
        if let Some(at) = authority.find('@') {
            let userinfo = &authority[..at];
            if let Some(colon) = userinfo.find(':') {
                let password = &userinfo[colon + 1..];
                if password.chars().count() >= 6 && !is_placeholder(password) {
                    return Some(start);
                }
            }
        }
        base = start + 3;
        search = &text[base..];
    }
    None
}

fn find_home_path(text: &str) -> Option<usize> {
    const GENERIC: &[&str] = &[
        "public",
        "default",
        "default user",
        "all users",
        "wdagutilityaccount",
        "user",
        "username",
        "<user>",
        "${user}",
    ];
    for needle in ["c:\\users\\", "/users/", "/home/"] {
        let mut from = 0;
        while let Some(pos) = find_ascii_ci(&text[from..], needle) {
            let offset = from + pos;
            from = offset + needle.len();
            let rest = &text[offset + needle.len()..];
            let user: String = rest
                .chars()
                .take_while(|c| {
                    *c != '\\'
                        && *c != '/'
                        && !c.is_whitespace()
                        && *c != '"'
                        && *c != '\''
                        && *c != '`'
                })
                .take(64)
                .collect();
            if user.is_empty() {
                continue;
            }
            let lower = user.to_ascii_lowercase();
            if GENERIC.contains(&lower.as_str()) {
                continue;
            }
            return Some(offset);
        }
    }
    None
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn find_private_ip(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // 只从一段数字/点的开头起算。
        if i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.') {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
            end += 1;
        }
        let candidate = &text[start..end];
        let boundary = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if boundary && is_private_ipv4(candidate) {
            return Some(start);
        }
        i = end.max(i + 1);
    }
    None
}

fn is_private_ipv4(text: &str) -> bool {
    let parts: Vec<u16> = text
        .split('.')
        .map(|part| {
            if part.is_empty() || part.len() > 3 {
                return u16::MAX;
            }
            part.parse().unwrap_or(u16::MAX)
        })
        .collect();
    if parts.len() != 4 || parts.iter().any(|part| *part > 255) {
        return false;
    }
    let (a, b) = (parts[0], parts[1]);
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

// ── 重复 ────────────────────────────────────────────────────────────────

fn check_duplicates(
    roots: &Roots,
    name: &str,
    description: &str,
    body: &str,
) -> Result<(), String> {
    for entry in skills::scan(roots) {
        // 同名（或只差大小写）就是「更新这条」，不是重复。
        if entry.dir_name.eq_ignore_ascii_case(name) {
            continue;
        }
        let other_body = std::fs::read_to_string(entry.dir.join(SKILL_FILE))
            .map(|raw| skills::body_only(&raw))
            .unwrap_or_default();
        if let Some(what) = collide(
            name,
            description,
            body,
            &entry.dir_name,
            &entry.description,
            &other_body,
        ) {
            return Err(duplicate_message(
                "技能",
                &entry.dir_name,
                if entry.origin == skills::Origin::Global {
                    "全局"
                } else {
                    "项目"
                },
                what,
            ));
        }
    }

    for draft in skills::drafts(roots) {
        if draft.dir_name.eq_ignore_ascii_case(name) {
            continue;
        }
        let Some(dir) = skills::draft_dir(roots, draft.origin, &draft.dir_name) else {
            continue;
        };
        let other_body = std::fs::read_to_string(dir.join(SKILL_FILE))
            .map(|raw| skills::body_only(&raw))
            .unwrap_or_default();
        if let Some(what) = collide(
            name,
            description,
            body,
            &draft.dir_name,
            &draft.description,
            &other_body,
        ) {
            return Err(duplicate_message(
                "待审核草稿",
                &draft.dir_name,
                if draft.origin == skills::Origin::Global {
                    "全局"
                } else {
                    "项目"
                },
                what,
            ));
        }
    }
    Ok(())
}

fn collide(
    name: &str,
    description: &str,
    body: &str,
    other_name: &str,
    other_description: &str,
    other_body: &str,
) -> Option<&'static str> {
    if normalized_name(name) == normalized_name(other_name) {
        return Some("名字几乎一样");
    }
    let desc = bigrams(description);
    let other_desc = bigrams(other_description);
    if desc.len() >= MIN_DESC_BIGRAMS
        && other_desc.len() >= MIN_DESC_BIGRAMS
        && dice(&desc, &other_desc) >= DESC_DICE
    {
        return Some("描述几乎一样");
    }
    let body_sample = excerpt(body);
    let other_sample = excerpt(other_body);
    let body_grams = bigrams(&body_sample);
    let other_grams = bigrams(&other_sample);
    if body_grams.len() >= MIN_BODY_BIGRAMS
        && other_grams.len() >= MIN_BODY_BIGRAMS
        && dice(&body_grams, &other_grams) >= BODY_DICE
    {
        return Some("正文几乎一样");
    }
    None
}

fn duplicate_message(
    kind: &str,
    other: &str,
    scope: &str,
    what: &'static str,
) -> String {
    format!(
        "草稿没有写：{kind}「{other}」（{scope}）和这份{what}。\
         如果这次是更新它，name 就用「{other}」；如果是另一件事，\
         把不同之处写清楚并换个名字。"
    )
}

fn normalized_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn excerpt(text: &str) -> String {
    text.chars().take(BODY_SAMPLE_CHARS).collect()
}

fn bigrams(text: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = text
        .chars()
        .filter(|c| !is_noise(*c))
        .flat_map(|c| c.to_lowercase())
        .collect();
    chars.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

fn is_noise(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        || matches!(
            c,
            '，' | '。' | '、' | '：' | '；' | '！' | '？' | '（' | '）' | '【' | '】'
                | '「' | '」' | '『' | '』' | '《' | '》' | '…' | '—' | '·'
        )
}

fn dice(a: &HashSet<(char, char)>, b: &HashSet<(char, char)>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let shared = a.intersection(b).count() as f64;
    2.0 * shared / (a.len() + b.len()) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-skill-guard-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, body: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }

        fn project(&self) -> PathBuf {
            self.0.join("project")
        }

        fn global(&self) -> PathBuf {
            self.0.join("app-data").join("skills")
        }

        fn roots(&self) -> Roots {
            Roots::new(Some(self.project()), self.global())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn skill_file(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: \"{name}\"\ndescription: \"{description}\"\n---\n\n{body}")
    }

    #[test]
    fn vendor_key_is_refused_without_echoing_it() {
        let dir = TempDir::new("vendor");
        let roots = dir.roots();
        let secret = format!("sk-{}", "a1B2c3D4".repeat(5));
        let err = check(&roots, "leak", "说明", &format!("把 key 填进去：{secret}"))
            .unwrap_err();
        assert!(err.contains("密钥"), "{err}");
        assert!(err.contains("第 1 行"), "{err}");
        assert!(!err.contains("a1B2c3D4"), "错误信息不能回显密钥：{err}");
    }

    #[test]
    fn generic_credentials_and_jwt_are_refused() {
        let dir = TempDir::new("generic");
        let roots = dir.roots();
        assert!(check(
            &roots,
            "db",
            "说明",
            "连接串：postgres://admin:sup3rSecret@db.local/app"
        )
        .is_err());
        assert!(check(&roots, "api", "说明", "api_key: 9f8e7d6c5b4a39281706f5e4").is_err());
        assert!(check(
            &roots,
            "jwt",
            "说明",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
        )
        .is_err());
    }

    #[test]
    fn placeholders_pass() {
        let dir = TempDir::new("placeholder");
        let roots = dir.roots();
        check(
            &roots,
            "api",
            "填 <API_KEY> 后调用接口",
            "先在 api_key: your-api-key-here 里替换成自己的 key；\
             password = changeme。示例：sk-xxxx 只是形状。",
        )
        .unwrap();
    }

    #[test]
    fn home_paths_and_lan_ips_are_refused() {
        let dir = TempDir::new("paths");
        let roots = dir.roots();
        assert!(check(&roots, "a", "说明", "目录：C:\\Users\\alice\\proj").is_err());
        assert!(check(&roots, "b", "说明", "目录：/home/bob/proj").is_err());
        assert!(check(&roots, "c", "说明", "连到 192.168.1.20:8080 上").is_err());
        assert!(check(&roots, "d", "说明", "连到 10.1.2.3 上").is_err());
        // 占位符和公网/回环地址放行。
        check(&roots, "e", "说明", "连到 <LAN_IP>，本机用 127.0.0.1").unwrap();
    }

    #[test]
    fn nearly_identical_body_is_refused() {
        let dir = TempDir::new("similar");
        let body = "## 步骤\n\n\
                    1. 先在本地跑完整的单元测试，确认没有引入回归问题。\n\
                    2. 更新版本号，并在变更记录里写清楚这次修了什么。\n\
                    3. 给当前提交打上标签，推送到远端仓库。\n\
                    4. 等待持续集成流水线全部通过。\n\
                    5. 合并到主干分支，然后执行发布脚本。\n\
                    6. 通知值班同事盯十分钟日志，确认没有异常。\n";
        dir.write(
            "project/.agents/skills/release/SKILL.md",
            &skill_file("release", "发布流程", &body),
        );
        let roots = dir.roots();
        let err = check(
            &roots,
            "ship",
            "发布流程",
            &format!("## 步骤（新）\n{body}"),
        )
        .unwrap_err();
        assert!(err.contains("release"), "{err}");
        assert!(err.contains("相似") || err.contains("一样"), "{err}");
    }

    #[test]
    fn name_variants_are_refused_but_updates_are_allowed() {
        let dir = TempDir::new("names");
        dir.write(
            "project/.agents/skills/deploy-web/SKILL.md",
            &skill_file("deploy-web", "发布网页", "步骤 A"),
        );
        let roots = dir.roots();
        let err = check(&roots, "Deploy_Web", "另一件事", "步骤 B").unwrap_err();
        assert!(err.contains("deploy-web"), "{err}");
        // 同名（目录名一致）= 更新，不拦。
        check(&roots, "deploy-web", "发布网页", "步骤 A").unwrap();
    }

    #[test]
    fn different_skills_pass() {
        let dir = TempDir::new("different");
        dir.write(
            "project/.agents/skills/video-cut/SKILL.md",
            &skill_file(
                "video-cut",
                "按镜头切视频并导出片段",
                "用 ffmpeg 按场景检测切开，导出 mp4。",
            ),
        );
        let roots = dir.roots();
        check(
            &roots,
            "git-recover",
            "找回被误删的已提交文件",
            "用 git checkout 从上一个提交恢复，必要时查 reflog。",
        )
        .unwrap();
    }
}
