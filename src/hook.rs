//! 集成包钩子入口:`agentdash hook <event>`(spec §6 修订:二进制直调,零 Python 前置)。
//!
//! stdin JSON 归一为事件,追加到项目的 .agentdash/events.jsonl。
//! 独立验证命令产出 running 和同一范围的暂存槽,在对应宿主及会话 Stop
//! 时折叠。退出码未知记 failed,工具输入和输出正文不落盘。Codex 原生
//! 子智能体事件保留 `agent_id`，其他宿主仍可回放旧格式。
//!
//! events.jsonl 超过 5MB 时轮转为 events.jsonl.1。
//! 验证命令匹配内置六门或 .agentdash/config.json 的用户自定义 argv 前缀;
//! 损坏或越界的自定义配置整体退回内置表。
//!
//! 铁律:自身任何失败(损坏/空 stdin、非对象载荷、IO 错误)一律静默退出 0,
//! 绝不向宿主报错阻塞会话。并发追加经 `.agentdash/.lock` 文件锁自旋
//! (`create_new` 循环,上限重试后按降级铁律退化直接写)保证零丢失;
//! 持有方崩溃残留的超龄陈锁(mtime 超阈值)由后续获取方摘除自愈。

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::hash::Hasher;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value, json};
use siphasher::sip128::{Hasher128, SipHasher24};

/// 摘要字段与 detail 的最大字符数(承 Python 参考实现语义)。
const MAX_SUMMARY: usize = 80;
/// 目录约定(spec §4):`<repo>/.agentdash/` 下的三个文件名。
const LOCK_NAME: &str = ".lock";
const PENDING_NAME: &str = "pending_gate.json";
const EVENTS_NAME: &str = "events.jsonl";
const SCOPE_KEY_NAME: &str = ".scope-key";
/// 轮转落点:`events.jsonl.1`(单代保留,新轮转覆盖旧 .1)。
const EVENTS_ROTATED_NAME: &str = "events.jsonl.1";
/// 轮转阈值(W2-008):events.jsonl 严格超过 5MB 才滚动。
const ROTATE_BYTES: u64 = 5 * 1024 * 1024;
/// 锁自旋参数:上限重试后退化直接写(绝不让宿主 hook 长等待)。
const LOCK_MAX_WAIT: Duration = Duration::from_secs(2);
const LOCK_SLEEP: Duration = Duration::from_millis(2);
/// 陈锁判定阈值:锁文件 mtime 距今超过该值视为持有方崩溃残留(正常持锁临界区
/// 是毫秒级单行写入),可摘除自愈——否则此后每个 hook 都要白等 `LOCK_MAX_WAIT`。
const LOCK_STALE: Duration = Duration::from_secs(10);
/// 用户自定义 gate 配置(W10-003):`.agentdash/config.json`。
const CONFIG_NAME: &str = "config.json";
/// 用户 gate 表上限:条数 32;词数 1..=8;名 `[a-z0-9-_]+` 截 40 字符。
const GATE_MAX_ENTRIES: usize = 32;
const GATE_MAX_WORDS: usize = 8;
const GATE_MAX_NAME_CHARS: usize = 40;
/// 配置文件大小上限(合法 32 条远小于该值;超出视同形状错整表回退——
/// 单 hook 有界工作量,绝不读无界文件)。
const GATE_CONFIG_MAX_BYTES: u64 = 64 * 1024;
/// Antigravity `transcript.jsonl` 尾部读取上限(W14-01):单次最多读末尾 64KB。
const TRANSCRIPT_TAIL_BYTES: u64 = 65_536;

/// hook 子命令入口(W7-001):`agentdash hook [--host <name>] <event>`——旗标
/// 与事件名顺序容忍;`host` 显式传入时盖到本进程产出的每条事件上(多宿主
/// 归属,未传则字段省略,向后兼容)。恒退 0。
#[must_use]
pub fn run(rest: &[String]) -> ExitCode {
    let mut host: Option<String> = None;
    let mut event: Option<String> = None;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == "--host" {
            host = iter.next().cloned().filter(|h| !h.trim().is_empty());
        } else if let Some(value) = arg.strip_prefix("--host=") {
            host = Some(value.to_owned()).filter(|h| !h.trim().is_empty());
        } else if event.is_none() {
            event = Some(arg.clone());
        }
    }
    let host = host.as_deref();
    let agy = is_agy_host(host);
    let cli_event = event
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_ascii_lowercase);
    // 读失败不退出:按空载荷降级,后面 JSON 解析自然跳过
    let mut bytes = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut bytes);
    // 非 UTF-8 字节按 replacement 降级(承 Python 版 stdio errors=replace),保住可解析部分
    let raw = String::from_utf8_lossy(&bytes);
    let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
        if agy {
            emit_agy_stdout(cli_event.as_deref());
        }
        return ExitCode::SUCCESS; // 损坏/空 stdin:静默
    };
    let Some(obj) = payload.as_object() else {
        if agy {
            emit_agy_stdout(cli_event.as_deref());
        }
        return ExitCode::SUCCESS; // 非对象载荷:静默
    };
    let resolved = resolve_event(event.as_deref(), obj);
    match resolved.as_deref() {
        Some("posttooluse") => on_post_tool_use(obj, host),
        Some("posttoolusefailure") => on_post_tool_use_failure(obj, host),
        Some("pretooluse") => on_pre_tool_use(obj, host),
        Some("subagentstart") => on_agent_dispatched(obj, host),
        Some("stop") => on_stop(obj, host),
        Some("subagentstop") => on_subagent_stop(obj, host),
        _ => {} // 未知事件名:静默
    }
    if agy {
        emit_agy_stdout(resolved.as_deref());
    }
    ExitCode::SUCCESS
}

/// Antigravity 宿主判定(W14-01):`--host agy` / `--host antigravity`
/// (trim 后 ASCII 大小写不敏感)。
fn is_agy_host(host: Option<&str>) -> bool {
    host_is(host, "agy") || host_is(host, "antigravity")
}

fn host_is(host: Option<&str>, name: &str) -> bool {
    host.is_some_and(|h| h.trim().eq_ignore_ascii_case(name))
}

/// Antigravity 协议 stdout 回执(W14-01):宿主把 hook stdout 当 JSON 解析,
/// 任何出口(含空/损坏 stdin、非对象 JSON、未知事件)都必须回单行合法 JSON。
fn emit_agy_stdout(resolved_event: Option<&str>) {
    let line = match resolved_event {
        Some("pretooluse") => "{\"decision\":\"allow\"}\n",
        Some("stop" | "subagentstop") => "{\"decision\":\"stop\"}\n",
        _ => "{}\n",
    };
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

/// 宿主归属戳(W7-001):host 显式传入时写入事件,未传字段省略(向后兼容)。
/// `session_id` 自报时写入事件行(ADE 归因);缺席不落字段,与遗留行逐字节同形。
fn stamp(mut event: Value, host: Option<&str>, session: Option<&str>) -> Value {
    if let Some(h) = host {
        event["host"] = Value::String(h.to_owned());
    }
    if let Some(s) = session {
        event["session_id"] = Value::String(s.to_owned());
    }
    event
}

/// 事件名解析:CLI 参数优先(trim + 小写归一),其次载荷 `hook_event_name`,
/// 最后 `tool_name` 防御回退;三者皆无 → 不做任何事。
fn resolve_event(arg: Option<&str>, payload: &Map<String, Value>) -> Option<String> {
    if let Some(name) = arg.map(str::trim).filter(|n| !n.is_empty()) {
        return Some(name.to_ascii_lowercase());
    }
    if let Some(name) = payload
        .get("hook_event_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        return Some(name.to_ascii_lowercase());
    }
    if payload
        .get("tool_name")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty())
    {
        return Some("posttooluse".to_owned());
    }
    None
}

/// 事件目录:载荷 `cwd` 优先,其次 Antigravity `workspacePaths`(W14-01:优先
/// 已含 `.agentdash` 的根,否则取首个非空项),退化进程当前目录。
fn events_dir(payload: &Map<String, Value>, host: Option<&str>) -> PathBuf {
    let base = match payload.get("cwd").and_then(Value::as_str) {
        Some(cwd) if !cwd.trim().is_empty() => PathBuf::from(cwd),
        _ => workspace_base(payload).unwrap_or_else(|| std::env::current_dir().unwrap_or_default()), // 取不到时为相对路径,仍指向进程 cwd
    };
    // Codex can report the shell's actual cwd, including a subdirectory of the
    // repository whose turn hooks use the workspace root.
    if host_is(host, "codex")
        && let Some(root) = base.ancestors().find(|p| p.join(".git").exists())
    {
        return root.join(".agentdash");
    }
    base.join(".agentdash")
}

/// Antigravity `workspacePaths` 多根工作区选取(W14-01;W15-02 增目标路径最长前缀匹配):
/// 1. 若工具调用携带目标路径/目录提示(如 `TargetFile`/`Path`/`Cwd`/`CommandLine` 等),
///    按路径组件边界匹配 `workspacePaths` 中最长前缀的根目录(解决多仓会话串写与嵌套工作区归属);
/// 2. 未命中目标路径(如相对路径 `src/hook.rs`)时,优先首个存在 `.agentdash` 的目录;
/// 3. 否则使用首个非空目录。
fn workspace_base(payload: &Map<String, Value>) -> Option<PathBuf> {
    let items = payload.get("workspacePaths")?.as_array()?;
    let paths: Vec<&str> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if paths.len() > 1 {
        let hints = extract_target_hints(payload);
        let mut best: Option<(&str, usize)> = None;
        for hint in &hints {
            for &root in &paths {
                if let Some(score) = match_workspace_prefix(hint, root)
                    && best.is_none_or(|(_, best_score)| score > best_score)
                {
                    best = Some((root, score));
                }
            }
        }
        if let Some((matched, _)) = best {
            return Some(PathBuf::from(matched));
        }
    }
    if let Some(hit) = paths
        .iter()
        .find(|p| Path::new(p).join(".agentdash").exists())
    {
        return Some(PathBuf::from(hit));
    }
    paths.first().map(PathBuf::from)
}

/// 从载荷 `toolCall.args` 或 `tool_input` 提取用于匹配工作区根的目标路径/命令字符串。
fn extract_target_hints(payload: &Map<String, Value>) -> Vec<&str> {
    let mut hints = Vec::new();
    let args_objs = [
        payload
            .get("toolCall")
            .and_then(Value::as_object)
            .and_then(|tc| tc.get("args"))
            .and_then(Value::as_object),
        payload.get("tool_input").and_then(Value::as_object),
    ];
    for args in args_objs.into_iter().flatten() {
        for key in [
            "Cwd",
            "cwd",
            "DirectoryPath",
            "SearchDirectory",
            "AbsolutePath",
            "TargetFile",
            "Path",
            "SearchPath",
            "file_path",
            "path",
            "CommandLine",
            "command",
            "Prompt",
            "prompt",
        ] {
            if let Some(val) = args
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                hints.push(val);
            }
        }
    }
    if let Some(top_cmd) = payload
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        hints.push(top_cmd);
    }
    hints
}

/// 路径分隔符与大小写归一(剥离 Windows `\\?\` 前缀、统一 `/`、折叠重复 `/`、转 ASCII 小写并去尾 `/`)。
fn norm_path_str(raw: &str) -> String {
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let mut s = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        let mapped = if c == '\\' {
            '/'
        } else {
            c.to_ascii_lowercase()
        };
        if mapped == '/' && s.ends_with('/') {
            continue;
        }
        s.push(mapped);
    }
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_owned();
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

/// 判断 `hint`(文件路径或命令串)是否指向 `root` 工作区下,命中时返回归一化根长度(最长前缀优先)。
fn match_workspace_prefix(hint: &str, root: &str) -> Option<usize> {
    let norm_root = norm_path_str(root);
    if norm_root.is_empty() {
        return None;
    }
    let norm_hint = norm_path_str(hint);
    if norm_root == "/" {
        return norm_hint.starts_with('/').then_some(1);
    }
    if let Some(rest) = norm_hint.strip_prefix(&norm_root)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return Some(norm_root.len());
    }
    // 命令串或 Prompt 内嵌绝对路径:逐处扫描避免前序兄弟前缀目录(如 D:/repo_deps)遮蔽后段真实匹配
    let mut search_from = 0usize;
    while let Some(rel) = norm_hint[search_from..].find(&norm_root) {
        let pos = search_from + rel;
        let before_ok = pos == 0
            || matches!(
                norm_hint.as_bytes()[pos - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'=' | b'(' | b'|' | b';' | b'&'
            );
        let after_idx = pos + norm_root.len();
        let after_ok = after_idx == norm_hint.len()
            || matches!(
                norm_hint.as_bytes()[after_idx],
                b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b';' | b'&' | b'|' | b')'
            );
        if before_ok && after_ok {
            return Some(norm_root.len());
        }
        let step = norm_hint[pos..].chars().next().map_or(1, char::len_utf8);
        search_from = pos + step;
    }
    None
}

/// 会话归属(W11-001;W14-01 补 Antigravity `conversationId` 回退):载荷顶层
/// `session_id` 优先,缺席回退 `conversationId`(trim 后非空);缺席/空白 →
/// `None`(default 池)。
fn session_id_of(payload: &Map<String, Value>) -> Option<&str> {
    ["session_id", "conversationId"].iter().find_map(|key| {
        payload
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

/// PostToolUse:将各宿主的 shell 回执归一,工具参数不落盘。
fn on_post_tool_use(payload: &Map<String, Value>, host: Option<&str>) {
    let dir = events_dir(payload, host);
    let session = session_id_of(payload);
    if let Some(command) = cursor_shell_command(payload) {
        let workdir = shell_workdir(payload, None, host);
        bash_receipt(&dir, command, &workdir, None, None, host, session);
        return;
    }
    if is_agy_host(host)
        && let Some(tc) = payload.get("toolCall").and_then(Value::as_object)
    {
        on_agy_post_tool_call(payload, tc, &dir, host, session);
        return;
    }
    let Some(tool) = nonempty_string(payload, "tool_name") else {
        return;
    };
    let tool = tool.to_ascii_lowercase();
    let input = payload.get("tool_input").and_then(Value::as_object);
    let response = payload.get("tool_response");
    if is_shell_tool(&tool, host) {
        let exit = exit_code(response, host);
        let command = input
            .and_then(|i| nonempty_string(i, "command"))
            .unwrap_or_default();
        let workdir = shell_workdir(payload, input, host);
        bash_receipt(&dir, command, &workdir, exit, None, host, session);
    } else {
        append_tool_event(&dir, &tool, exit_code(response, None), host, session);
    }
}

fn nonempty_string<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn is_shell_tool(tool: &str, host: Option<&str>) -> bool {
    tool.eq_ignore_ascii_case("bash")
        || (host_is(host, "codex") && tool.eq_ignore_ascii_case("exec_command"))
}

/// Codex cwd 已为实际执行目录,其它宿主可在工具参数指定相对于顶层 cwd 的路径。
fn shell_workdir(
    payload: &Map<String, Value>,
    input: Option<&Map<String, Value>>,
    host: Option<&str>,
) -> String {
    let cwd = nonempty_string(payload, "cwd")
        .map(PathBuf::from)
        .or_else(|| workspace_base(payload))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let explicit = if host_is(host, "codex") && nonempty_string(payload, "cwd").is_some() {
        None
    } else {
        input.and_then(|i| {
            ["Cwd", "workdir", "cwd", "DirectoryPath"]
                .iter()
                .find_map(|key| nonempty_string(i, key))
        })
    };
    let workdir = explicit.map_or(cwd.clone(), |path| cwd.join(path));
    workdir.to_string_lossy().into_owned()
}

/// Antigravity 命令退出码优先取顶层 error、结构化回执或匹配 stepIdx 的轨迹。
fn on_agy_post_tool_call(
    payload: &Map<String, Value>,
    tc: &Map<String, Value>,
    dir: &Path,
    host: Option<&str>,
    session: Option<&str>,
) {
    let Some(raw_name) = nonempty_string(tc, "name") else {
        return;
    };
    let tool = raw_name.trim().to_ascii_lowercase();
    let args = tc.get("args").and_then(Value::as_object);
    let top_error = nonempty_string(payload, "error");

    if tool == "run_command" {
        let command = args
            .and_then(|a| {
                nonempty_string(a, "CommandLine").or_else(|| nonempty_string(a, "command"))
            })
            .unwrap_or_default();
        let transcript = nonempty_string(payload, "transcriptPath").map(str::trim);
        let step_idx = payload.get("stepIdx").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str()?.trim().parse::<i64>().ok())
        });
        let deferred = transcript.zip(step_idx);
        let structured = payload
            .get("tool_response")
            .or_else(|| payload.get("result"));
        let exit = if let Some(err) = top_error {
            parse_error_exit_code(err).or(Some(1))
        } else {
            exit_code(structured, host).or_else(|| {
                let (path, step) = deferred?;
                agy_transcript_outcome(path, Some(step)).map(|(code, _)| code)
            })
        };
        let workdir = shell_workdir(payload, args, host);
        bash_receipt(dir, command, &workdir, exit, deferred, host, session);
        return;
    }

    append_tool_event(dir, &tool, top_error.map(|_| 1), host, session);
    if tool == "manage_subagents" && top_error.is_none() {
        on_agy_manage_subagents(dir, host, session, payload, args);
    }
}

/// Cursor 顶层 command 只在原生 afterShellExecution 载荷内表示 shell。
fn cursor_shell_command(payload: &Map<String, Value>) -> Option<&str> {
    if payload.get("hook_event_name").and_then(Value::as_str) != Some("afterShellExecution") {
        return None;
    }
    nonempty_string(payload, "command")
}

/// 只将独立的验证命令记为 gate;工作目录和命令通过不落原文的指纹标识。
fn bash_receipt(
    dir: &Path,
    command: &str,
    workdir: &str,
    exit: Option<i64>,
    deferred_transcript: Option<(&str, i64)>,
    host: Option<&str>,
    session: Option<&str>,
) {
    let custom = load_custom_gates(dir);
    let Some(gate) = gate_name_with(command, &custom) else {
        append_tool_event(dir, "bash", exit, host, session);
        return;
    };
    with_lock(dir, || {
        let scope = scope_digest(dir, &[b"gate", workdir.as_bytes(), command.as_bytes()]);
        let mut slot = json!({
            "gate": gate.as_ref(),
            "exit": exit.filter(|&code| code != 0 || scope.is_some()),
        });
        if let Some(scope) = scope {
            slot["gate_scope"] = json!(scope);
            if exit.is_none()
                && let Some((path, step)) = deferred_transcript
            {
                slot["transcript"] = json!(path);
                slot["step_idx"] = json!(step);
            }
        }
        append_gate_running(dir, &slot, host, session);
        append_pending_slot(dir, &slot, host, session);
    });
}

fn append_gate_running(dir: &Path, slot: &Value, host: Option<&str>, session: Option<&str>) {
    let mut event = json!({
        "ts": ts_now(),
        "kind": "gate",
        "gate": slot["gate"],
        "state": "running",
    });
    if let Some(scope) = slot.get("gate_scope") {
        event["gate_scope"] = scope.clone();
    }
    append_line(dir, &stamp(event, host, session));
}

/// 失败回调只能配对同宿主、同会话、同命令范围的未知结果槽。
fn on_post_tool_use_failure(payload: &Map<String, Value>, host: Option<&str>) {
    let dir = events_dir(payload, host);
    let session = session_id_of(payload);
    let custom = load_custom_gates(&dir);
    let Some((command, input)) = failure_command(payload, host) else {
        return;
    };
    let Some(gate) = gate_name_with(command, &custom) else {
        return;
    };
    let response = payload.get("tool_response");
    let error_text =
        nonempty_string(payload, "error").or_else(|| nonempty_string(payload, "error_message"));
    let exit = exit_code(response, host)
        .filter(|&code| code != 0)
        .or_else(|| error_text.and_then(exit_code_of_error_head))
        .unwrap_or_else(|| {
            if payload.get("is_interrupt").and_then(Value::as_bool) == Some(true) {
                130
            } else {
                1
            }
        });
    let workdir = shell_workdir(payload, input, host);
    with_lock(&dir, || {
        let scope = scope_digest(&dir, &[b"gate", workdir.as_bytes(), command.as_bytes()]);
        if let Some(scope) = scope.as_deref()
            && supersede_pending_slot(&dir, gate.as_ref(), scope, exit, host, session)
        {
            return;
        }
        let mut slot = json!({ "gate": gate.as_ref(), "exit": exit });
        if let Some(scope) = scope {
            slot["gate_scope"] = json!(scope);
        }
        append_gate_running(&dir, &slot, host, session);
        append_pending_slot(&dir, &slot, host, session);
    });
}

fn failure_command<'a>(
    payload: &'a Map<String, Value>,
    host: Option<&str>,
) -> Option<(&'a str, Option<&'a Map<String, Value>>)> {
    if let Some(tool) = nonempty_string(payload, "tool_name")
        && !is_shell_tool(tool, host)
    {
        return None;
    }
    let input = payload.get("tool_input").and_then(Value::as_object);
    if let Some(command) = input.and_then(|i| nonempty_string(i, "command")) {
        return Some((command, input));
    }
    if host_is(host, "cursor") || host.is_none() {
        return nonempty_string(payload, "command").map(|command| (command, None));
    }
    if is_agy_host(host) {
        let tool = payload.get("toolCall").and_then(Value::as_object)?;
        if nonempty_string(tool, "name")?
            .trim()
            .eq_ignore_ascii_case("run_command")
        {
            let args = tool.get("args").and_then(Value::as_object)?;
            let command = nonempty_string(args, "CommandLine")
                .or_else(|| nonempty_string(args, "command"))?;
            return Some((command, Some(args)));
        }
    }
    None
}

/// 无法唯一定位失败回调的对应槽时,调用方单独记录该失败。
fn supersede_pending_slot(
    dir: &Path,
    gate: &str,
    scope: &str,
    exit: i64,
    host: Option<&str>,
    session: Option<&str>,
) -> bool {
    let existing = read_pending_file(dir);
    let mut slots = pending_slots(existing);
    let mut matches = slots.iter_mut().filter(|slot| {
        slot.get("gate").and_then(Value::as_str) == Some(gate)
            && slot.get("gate_scope").and_then(Value::as_str) == Some(scope)
            && slot.get("session").and_then(Value::as_str) == session
            && slot.get("host").and_then(Value::as_str) == host
            && slot.get("exit").and_then(Value::as_i64).is_none()
    });
    let Some(slot) = matches.next() else {
        return false;
    };
    if matches.next().is_some() {
        return false;
    }
    slot["exit"] = json!(exit);
    if let Some(obj) = slot.as_object_mut() {
        obj.remove("transcript");
        obj.remove("step_idx");
    }
    write_pending_slots(dir, &slots)
}

/// 旧宿主通过工具派发事件记录角色。Antigravity 可以用不含任务原文的
/// 指纹把子会话轨迹匹配到正确的派发。
fn on_pre_tool_use(payload: &Map<String, Value>, host: Option<&str>) {
    let tool_call = payload.get("toolCall").and_then(Value::as_object);
    let tool = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .or_else(|| {
            tool_call
                .and_then(|tc| tc.get("name"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase);

    let (who, agy_prompt) = match tool.as_deref() {
        Some("task" | "agent") => {
            let input = payload
                .get("tool_input")
                .and_then(Value::as_object)
                .or_else(|| {
                    tool_call
                        .and_then(|tc| tc.get("args"))
                        .and_then(Value::as_object)
                });
            let who = input
                .and_then(|i| {
                    ["agentType", "subagent_type", "name"]
                        .iter()
                        .find_map(|key| {
                            i.get(*key)
                                .and_then(Value::as_str)
                                .filter(|w| !w.is_empty())
                        })
                })
                .unwrap_or("agent");
            (who, None)
        }
        Some("invoke_subagent") => {
            let args = tool_call
                .and_then(|tc| tc.get("args"))
                .and_then(Value::as_object)
                .or_else(|| payload.get("tool_input").and_then(Value::as_object));
            let who = args
                .and_then(|a| {
                    ["Role", "TypeName"].iter().find_map(|key| {
                        a.get(*key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|w| !w.is_empty())
                    })
                })
                .unwrap_or("agent");
            let task = args
                .and_then(|a| a.get("Prompt"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            (who, task)
        }
        _ => return, // 非 agent 工具:零写入静默
    };

    let mut event = json!({
        "ts": ts_now(),
        "kind": "agent",
        "event": "dispatched",
        "who": clip(who),
    });
    let dir = events_dir(payload, host);
    let session = session_id_of(payload);
    with_lock(&dir, || {
        if is_agy_host(host)
            && let Some(prompt) = agy_prompt
            && let Some(scope) = prompt_scope(&dir, session, prompt)
        {
            event["prompt_scope"] = json!(scope);
        }
        append_line(&dir, &stamp(event, host, session));
    });
}

/// 工具回执只保留工具名、退出码及归属。空摘要保持旧契约字段。
fn append_tool_event(
    dir: &Path,
    tool: &str,
    exit: Option<i64>,
    host: Option<&str>,
    session: Option<&str>,
) {
    with_lock(dir, || {
        append_line(
            dir,
            &stamp(
                json!({
                    "ts": ts_now(),
                    "kind": "tool",
                    "tool": tool,
                    "phase": "end",
                    "exit": exit,
                    "summary": "",
                }),
                host,
                session,
            ),
        );
    });
}

/// Stop:把暂存的**本会话池**在途 gate 逐槽折叠为各自 passed/failed(W11-001:
/// 载荷自报 `session_id` 的槽只由同会话的 Stop 折叠,治并发会话互折退出证据;
/// 无 `session_id` 的槽=default 池,任意 Stop 可折,行为与昔日一致);他会话
/// 槽原位写回暂存,由其归属会话的 Stop 折叠。暂存无论解析成败都消费删除
/// (写回失败按降级铁律整体消费——折叠仍只做一次)。槽缺 `gate` 字段跳过,
/// 不产生幽灵事件。W14-01 起支持延迟补查槽位 `transcript` 与 Antigravity
/// 子会话 `fullyIdle` 完成归并。
#[allow(clippy::too_many_lines)]
fn on_stop(payload: &Map<String, Value>, host: Option<&str>) {
    let primary_dir = events_dir(payload, host);
    let session = session_id_of(payload);
    let agy_fully_idle =
        is_agy_host(host) && payload.get("fullyIdle").and_then(Value::as_bool) == Some(true);
    let mut dirs = vec![primary_dir];
    if payload
        .get("cwd")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
        && let Some(items) = payload.get("workspacePaths").and_then(Value::as_array)
    {
        for root in items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let cand = Path::new(root).join(".agentdash");
            let has_work = cand.join(PENDING_NAME).is_file()
                || (agy_fully_idle && cand.join(EVENTS_NAME).is_file());
            let cand_norm = norm_path_str(&cand.to_string_lossy());
            if has_work
                && !dirs
                    .iter()
                    .any(|d| norm_path_str(&d.to_string_lossy()) == cand_norm)
            {
                dirs.push(cand);
            }
        }
    }
    for dir in dirs {
        with_lock(&dir, || {
            let pending = read_pending_file(&dir);
            let _ = fs::remove_file(dir.join(PENDING_NAME));
            let (folding, foreign): (Vec<Value>, Vec<Value>) = pending_slots(pending)
                .into_iter()
                .partition(|slot| slot_in_context(slot, host, session));
            if !foreign.is_empty() {
                write_pending_slots(&dir, &foreign); // 他会话在途槽原位保留
            }
            for slot in folding {
                let gate = slot.get("gate").and_then(Value::as_str).unwrap_or_default();
                if gate.is_empty() {
                    continue;
                }
                let slot_host = slot
                    .get("host")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let mut exit = slot.get("exit").and_then(Value::as_i64);
                if exit.is_none()
                    && let Some(tp) = slot.get("transcript").and_then(Value::as_str)
                    && let Some((recovered_code, _)) =
                        agy_transcript_outcome(tp, slot.get("step_idx").and_then(Value::as_i64))
                {
                    exit = Some(recovered_code);
                }
                let mut event = json!({
                    "ts": ts_now(),
                    "kind": "gate",
                    "gate": gate,
                    "state": if exit == Some(0) { "passed" } else { "failed" },
                    "exit": exit,
                    "detail": gate_detail(exit),
                });
                if let Some(scope) = slot.get("gate_scope").and_then(Value::as_str) {
                    event["gate_scope"] = json!(scope);
                }
                let slot_session = slot
                    .get("session")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                append_line(&dir, &stamp(event, slot_host, slot_session));
            }
            if agy_fully_idle && let Some(sid) = session {
                maybe_complete_agy_subagent(&dir, host, sid, payload);
            }
        });
    }
}

/// 旧轨迹可以用既存 task 匹配;新 Antigravity 派发只保存 prompt 指纹。
struct ActiveDispatch {
    who: String,
    task: Option<String>,
    prompt_scope: Option<String>,
    dispatcher_sid: Option<String>,
    inferred: bool,
}

/// Antigravity 子会话轨迹首步探测结果。
enum AgySubagentProbe {
    /// 轨迹首步明确为人类顶层会话(`USER_EXPLICIT` / `USER_INPUT`),绝非子智能体。
    TopLevelUser,
    /// 轨迹首步确认子智能体身份(`SYSTEM_MESSAGE` 携带父会话 `sender=` 与初始 `content=`)。
    Subagent {
        parent_sid: Option<String>,
        prompt_head: Option<String>,
    },
    /// 未提供或无法读取轨迹文件(保持无轨迹场景向后兼容)。
    Unknown,
}

/// 有界扫描 `events.jsonl`(≤5MB),重建活跃派发池并判定 `sid` 是否为派发发起方或已完成。
fn scan_active_dispatches(
    dir: &Path,
    host: Option<&str>,
    sid: Option<&str>,
) -> Option<(bool, bool, Vec<ActiveDispatch>)> {
    let events_file = dir.join(EVENTS_NAME);
    let file = private_open_options().read(true).open(events_file).ok()?;
    let file = private_file(file).ok()?;
    if file.metadata().ok()?.len() > ROTATE_BYTES {
        return None;
    }
    let mut content = String::new();
    file.take(ROTATE_BYTES).read_to_string(&mut content).ok()?;
    let mut is_dispatcher = false;
    let mut already_completed = false;
    let mut active: Vec<ActiveDispatch> = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if obj.get("kind").and_then(Value::as_str) != Some("agent")
            || nonempty_string(&obj, "agent_id").is_some()
            || !hosts_compatible(nonempty_string(&obj, "host"), host)
        {
            continue;
        }
        let ev = obj.get("event").and_then(Value::as_str);
        let line_sid = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let who = obj
            .get("who")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty());
        let task = obj
            .get("task")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);

        let prompt_scope = nonempty_string(&obj, "prompt_scope").map(str::to_owned);

        match ev {
            Some("dispatched") => {
                if sid.is_some() && line_sid == sid {
                    is_dispatcher = true;
                }
                if let Some(w) = who {
                    if let Some(entry) = active.iter_mut().find(|d| d.who == w) {
                        entry.task = task;
                        entry.prompt_scope = prompt_scope;
                        entry.dispatcher_sid = line_sid.map(str::to_owned);
                        entry.inferred = false;
                    } else {
                        active.push(ActiveDispatch {
                            who: w.to_owned(),
                            task,
                            prompt_scope,
                            dispatcher_sid: line_sid.map(str::to_owned),
                            inferred: false,
                        });
                    }
                }
            }
            Some("completed") => {
                if sid.is_some() && line_sid == sid {
                    already_completed = true;
                }
                if let Some(w) = who {
                    active.retain(|d| d.who != w);
                } else if let Some(entry) = active.iter_mut().find(|d| !d.inferred) {
                    entry.inferred = true;
                }
            }
            _ => {}
        }
    }
    Some((is_dispatcher, already_completed, active))
}

/// 定位并解析 Antigravity 会话 `sid` 的 `transcript.jsonl` 首步(`step_index == 0`),
/// 区分人类顶层会话与子智能体,并提取父会话 `sender=` 与初始任务摘要前 80 字符。
fn probe_agy_subagent_transcript(sid: &str, payload: &Map<String, Value>) -> AgySubagentProbe {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(3);
    if let Some(tp_raw) = payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let tp = PathBuf::from(tp_raw);
        let caller_sid = session_id_of(payload);
        if caller_sid == Some(sid) || tp_raw.contains(sid) {
            candidates.push(tp.clone());
        }
        // 父会话调 manage_subagents(kill) 时 transcriptPath 指向父会话,可推导兄弟子会话轨迹路径
        if let Some(brain_dir) = tp
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::parent)
        {
            candidates.push(
                brain_dir
                    .join(sid)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl"),
            );
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        candidates.push(
            PathBuf::from(home)
                .join(".gemini")
                .join("antigravity")
                .join("brain")
                .join(sid)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
        );
    }

    let Some(file_path) = candidates.into_iter().find(|p| p.is_file()) else {
        return AgySubagentProbe::Unknown;
    };
    let Ok(file) = File::open(file_path) else {
        return AgySubagentProbe::Unknown;
    };
    let mut buf = Vec::new();
    if file
        .take(TRANSCRIPT_TAIL_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return AgySubagentProbe::Unknown;
    }
    let head = String::from_utf8_lossy(&buf);
    let Some(first_line) = head.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return AgySubagentProbe::Unknown;
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(first_line) else {
        return AgySubagentProbe::Unknown;
    };
    let source = obj.get("source").and_then(Value::as_str);
    let step_type = obj.get("type").and_then(Value::as_str);
    if source == Some("USER_EXPLICIT") || step_type == Some("USER_INPUT") {
        return AgySubagentProbe::TopLevelUser;
    }
    if step_type == Some("SYSTEM_MESSAGE") || source == Some("SYSTEM") {
        let content = obj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (parent_sid, prompt_head) = parse_agy_system_message_meta(content);
        return AgySubagentProbe::Subagent {
            parent_sid,
            prompt_head,
        };
    }
    AgySubagentProbe::Unknown
}

/// 从 Antigravity 子智能体首步 `<SYSTEM_MESSAGE>` 文本提取 `sender=<parent_sid>` 与 `content=<prompt>`。
fn parse_agy_system_message_meta(content: &str) -> (Option<String>, Option<String>) {
    const SENDER_KEY: &str = "sender=";
    const CONTENT_KEY: &str = "content=";
    const END_TAG: &str = "</SYSTEM_MESSAGE>";

    let scope = match content.find("<SYSTEM_MESSAGE>") {
        Some(pos) => &content[pos..],
        None => content,
    };
    let parent_sid = scope.find(SENDER_KEY).and_then(|pos| {
        let after = &scope[pos + SENDER_KEY.len()..];
        let token: String = after.chars().take_while(|c| !c.is_whitespace()).collect();
        (!token.is_empty()).then_some(token)
    });
    let prompt_head = scope.find(CONTENT_KEY).and_then(|pos| {
        let after = &scope[pos + CONTENT_KEY.len()..];
        let body = match after.rfind(END_TAG) {
            Some(end_pos) => &after[..end_pos],
            None => after,
        };
        let trimmed = body.trim();
        (!trimmed.is_empty()).then(|| clip(trimmed))
    });
    (parent_sid, prompt_head)
}

/// 按子智能体首步 `(parent_sid, prompt_head)` 在未闭合派发池中匹配最精确的 `who`。
fn match_active_dispatch_who(
    dir: &Path,
    active: &[ActiveDispatch],
    parent_sid: Option<&str>,
    prompt_head: Option<&str>,
) -> Option<String> {
    if let Some(prompt) = prompt_head {
        let scope = prompt_scope(dir, parent_sid, prompt);
        let matches_prompt = |d: &&ActiveDispatch| {
            !d.inferred
                && (d.task.as_deref() == Some(prompt)
                    || scope
                        .as_ref()
                        .is_some_and(|value| d.prompt_scope.as_ref() == Some(value)))
        };
        if let Some(hit) = active
            .iter()
            .filter(matches_prompt)
            .find(|d| d.dispatcher_sid.as_deref() == parent_sid)
            .or_else(|| active.iter().find(matches_prompt))
        {
            return Some(hit.who.clone());
        }
    }
    if let Some(psid) = parent_sid
        && let Some(hit) = active
            .iter()
            .find(|d| !d.inferred && d.dispatcher_sid.as_deref() == Some(psid))
    {
        return Some(hit.who.clone());
    }
    active.iter().find(|d| !d.inferred).map(|d| d.who.clone())
}

/// Antigravity 子智能体 `Stop` 完成归并(W14-01 + 实名归因):子代理无独立 `SubagentStop`
/// 事件,仅以自身 `conversationId` + `fullyIdle: true` 发 `Stop`。在锁内有界扫描
/// `events.jsonl`(≤5MB),若本会话轨迹首步确认为人类顶层会话则跳过(防历史未闭合派发被误领);
/// 若轨迹首步可解析父会话与任务摘要则精确写入 `who`,无轨迹文件时回退匿名 `completed`。
fn maybe_complete_agy_subagent(
    dir: &Path,
    host: Option<&str>,
    sid: &str,
    payload: &Map<String, Value>,
) {
    let Some((is_dispatcher, already_completed, active)) =
        scan_active_dispatches(dir, host, Some(sid))
    else {
        return;
    };
    let open_dispatches = active.iter().filter(|d| !d.inferred).count();
    if open_dispatches == 0 || is_dispatcher || already_completed {
        return;
    }
    let resolved_who = match probe_agy_subagent_transcript(sid, payload) {
        AgySubagentProbe::TopLevelUser => return,
        AgySubagentProbe::Subagent {
            parent_sid,
            prompt_head,
        } => match_active_dispatch_who(dir, &active, parent_sid.as_deref(), prompt_head.as_deref()),
        AgySubagentProbe::Unknown => None,
    };
    let mut event = json!({
        "ts": ts_now(),
        "kind": "agent",
        "event": "completed",
    });
    if let Some(who) = resolved_who {
        event["who"] = json!(clip(&who));
    }
    append_line(dir, &stamp(event, host, Some(sid)));
}

/// Antigravity `manage_subagents`(`Action: "kill"` / `"kill_all"`)完成收口:
/// 被父会话强杀的子智能体不会再触发自身 `Stop(fullyIdle: true)`,在此处即时补齐其 `completed` 事件。
fn on_agy_manage_subagents(
    dir: &Path,
    host: Option<&str>,
    session: Option<&str>,
    payload: &Map<String, Value>,
    args: Option<&Map<String, Value>>,
) {
    let Some(action) = args
        .and_then(|a| a.get("Action"))
        .and_then(Value::as_str)
        .map(str::trim)
    else {
        return;
    };
    if action.eq_ignore_ascii_case("kill") {
        let Some(ids) = args
            .and_then(|a| a.get("ConversationIds"))
            .and_then(Value::as_array)
        else {
            return;
        };
        with_lock(dir, || {
            let existing = read_pending_file(dir);
            let mut slots = pending_slots(existing);
            let before_len = slots.len();
            for cid in ids
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                maybe_complete_agy_subagent(dir, host, cid, payload);
                slots.retain(|slot| slot.get("session").and_then(Value::as_str) != Some(cid));
            }
            if slots.len() != before_len {
                if slots.is_empty() {
                    let _ = fs::remove_file(dir.join(PENDING_NAME));
                } else {
                    write_pending_slots(dir, &slots);
                }
            }
        });
    } else if action.eq_ignore_ascii_case("kill_all") {
        with_lock(dir, || {
            let Some((_, _, active)) = scan_active_dispatches(dir, host, None) else {
                return;
            };
            for d in active.into_iter().filter(|d| {
                !d.inferred && (session.is_none() || d.dispatcher_sid.as_deref() == session)
            }) {
                append_line(
                    dir,
                    &stamp(
                        json!({
                            "ts": ts_now(),
                            "kind": "agent",
                            "event": "completed",
                            "who": clip(&d.who),
                        }),
                        host,
                        session,
                    ),
                );
            }
        });
    }
}

/// `SubagentStop`:`agent` completed 行;载荷带 `agent_name`/`subagent_type`/`agent_type`/`who`
/// 则直接透传;若宿主 `SubagentStop` 载荷省略代理名但携带与 `PreToolUse` 相同的 `session_id`,
/// 则在锁内从同 `session_id` 未闭合派发池中补齐 `who`。
fn on_subagent_stop(payload: &Map<String, Value>, host: Option<&str>) {
    let agent_id = codex_agent_id(payload, host);
    let explicit_who = ["agent_name", "subagent_type", "agent_type", "who"]
        .iter()
        .find_map(|key| {
            payload
                .get(*key)
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
        })
        .map(clip);
    let dir = events_dir(payload, host);
    let session = session_id_of(payload);
    with_lock(&dir, || {
        let resolved_who = explicit_who.or_else(|| {
            if agent_id.is_some() {
                return None;
            }
            let sid = session?;
            let (_, _, active) = scan_active_dispatches(&dir, host, Some(sid))?;
            active
                .into_iter()
                .find(|d| !d.inferred && d.dispatcher_sid.as_deref() == Some(sid))
                .map(|d| clip(&d.who))
        });
        let mut event = json!({ "ts": ts_now(), "kind": "agent", "event": "completed" });
        if let Some(who) = resolved_who {
            event["who"] = json!(who);
        }
        if let Some(id) = agent_id {
            event["agent_id"] = json!(id);
        }
        append_line(&dir, &stamp(event, host, session));
    });
    // Codex 原生子代理事件携带父会话 ID;该事件不代表父回合结束。
    if !host_is(host, "codex") {
        on_stop(payload, host);
    }
}

/// SubagentStart(codex 等原生事件,W7-001):`agent` dispatched 行。who 取
/// `agent_type`/`agent_name`/`subagent_type`/`who` 首个非空,缺省 `agent`;
/// task 字段不在该载荷契约内,不臆造。
fn on_agent_dispatched(payload: &Map<String, Value>, host: Option<&str>) {
    let who = ["agent_type", "agent_name", "subagent_type", "who"]
        .iter()
        .find_map(|key| {
            payload
                .get(*key)
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
        })
        .unwrap_or("agent");
    let mut event = json!({
        "ts": ts_now(),
        "kind": "agent",
        "event": "dispatched",
        "who": clip(who),
    });
    if let Some(id) = codex_agent_id(payload, host) {
        event["agent_id"] = json!(id);
    }
    let dir = events_dir(payload, host);
    let session = session_id_of(payload);
    with_lock(&dir, || append_line(&dir, &stamp(event, host, session)));
}

fn codex_agent_id<'a>(payload: &'a Map<String, Value>, host: Option<&str>) -> Option<&'a str> {
    if host_is(host, "codex") {
        nonempty_string(payload, "agent_id").map(str::trim)
    } else {
        None
    }
}

/// 文件锁 RAII 守卫:正常返回或栈展开 panic 时若本实例真持有锁,立即摘除 `.lock`。
struct FileLockGuard {
    path: PathBuf,
    held: bool,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if self.held {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 临界区包装:拿到 `.lock`(`create_new` 自旋,陈锁自愈,超时退化)后由
/// [`FileLockGuard`] 托管生命周期并执行 `f`,退出与栈展开 panic 即删锁
/// (仅在自己真持有才删)。持有方崩溃残留的陈锁由获取方摘除自愈;
/// 自愈后仍拿不到时按降级铁律直接写(单行小写入近似原子,常态零丢失由锁保证)。
fn with_lock(dir: &Path, f: impl FnOnce()) {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    if builder.create(dir).is_err() || !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let path = dir.join(LOCK_NAME);
    let held = acquire_lock(&path);
    let _guard = FileLockGuard { path, held };
    f();
}

/// 锁获取:先到先得(`create_new`);被占则自旋等待。锁文件 mtime 超过
/// `LOCK_STALE` 判为陈锁(持有方已崩溃,不会再有人删它)→ 摘除后重抢:
/// 等待前先查一次(陈锁不白等),自旋超时后再兜底一次(等待期间诞生的锁
/// 也可能已超龄)。摘除与获取同走 `create_new` 原子语义——摘后他人先抢到
/// 则按正常占用继续等/退化,可接受。最终拿不到 → false(退化直接写)。
fn acquire_lock(lock_path: &Path) -> bool {
    if is_stale_lock(lock_path) {
        let _ = fs::remove_file(lock_path);
    }
    if spin_for_lock(lock_path) {
        return true;
    }
    if is_stale_lock(lock_path) {
        let _ = fs::remove_file(lock_path);
        return try_create_lock(lock_path);
    }
    false
}

/// 自旋抢锁:`create_new` 循环,`LOCK_SLEEP` 步进,`LOCK_MAX_WAIT` 上限;
/// 超时/异常(目录消失等)→ false。
fn spin_for_lock(lock_path: &Path) -> bool {
    let deadline = Instant::now() + LOCK_MAX_WAIT;
    loop {
        match private_open_options()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(_) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(LOCK_SLEEP);
            }
            Err(_) => return false,
        }
    }
}

/// 单次 `create_new` 抢锁(摘后重抢亦走此原子判定,避免"查后建"竞态)。
fn try_create_lock(lock_path: &Path) -> bool {
    private_open_options()
        .write(true)
        .create_new(true)
        .open(lock_path)
        .is_ok()
}

/// 陈锁判定:锁文件 mtime 距今超过 `LOCK_STALE`。metadata/mtime 取不到
/// (恰被他人摘除)或 mtime 在未来(时钟偏差)→ 非陈锁,照常等待。
fn is_stale_lock(lock_path: &Path) -> bool {
    fs::metadata(lock_path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age >= LOCK_STALE)
}

/// 单行追加:轮转检查后,整行(含换行)拼好一次 `write_all`,锁内调用保证
/// 并发零丢失。
fn append_line(dir: &Path, event: &Value) {
    rotate_if_large(dir);
    let Ok(mut file) = private_open_options()
        .create(true)
        .append(true)
        .open(dir.join(EVENTS_NAME))
        .and_then(private_file)
    else {
        return; // 打不开目标文件:静默
    };
    let mut line = event.to_string();
    line.push('\n');
    let _ = file.write_all(line.as_bytes());
    let _ = file.flush();
}

/// 轮转(W2-008):events.jsonl 严格超过 [`ROTATE_BYTES`] 时滚动为
/// `events.jsonl.1`(单代保留:先摘旧 .1 再 rename,Windows 侧 rename 不
/// 覆盖既有目标)。任何失败静默——轮转缺失只损失历史留存,不阻塞本次追加。
/// 锁内调用,无并发轮转竞态。
fn rotate_if_large(dir: &Path) {
    let path = dir.join(EVENTS_NAME);
    let rotated = dir.join(EVENTS_ROTATED_NAME);
    if let Ok(file) = private_open_options().read(true).open(&rotated) {
        let _ = private_file(file);
    }
    let Ok(file) = private_open_options()
        .read(true)
        .open(&path)
        .and_then(private_file)
    else {
        return;
    };
    if file.metadata().map_or(0, |meta| meta.len()) <= ROTATE_BYTES {
        return;
    }
    drop(file);
    let _ = fs::remove_file(&rotated);
    let _ = fs::rename(&path, &rotated);
}

fn private_open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(not(unix))]
    let _ = &mut options;
    options
}

pub(crate) fn private_file(file: File) -> std::io::Result<File> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o777 != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn read_scope_key(dir: &Path) -> Option<[u8; 16]> {
    let path = dir.join(SCOPE_KEY_NAME);
    match private_open_options().read(true).open(&path) {
        Ok(file) => {
            let file = private_file(file).ok()?;
            if file.metadata().ok()?.len() != 16 {
                return None;
            }
            let mut key = [0; 16];
            (&file).read_exact(&mut key).ok()?;
            Some(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut key = [0; 16];
            getrandom::fill(&mut key).ok()?;
            let mut file = private_open_options()
                .write(true)
                .create_new(true)
                .open(&path)
                .ok()?;
            if file.write_all(&key).is_err() {
                drop(file);
                let _ = fs::remove_file(&path);
                return None;
            }
            Some(key)
        }
        Err(_) => None,
    }
}

fn scope_digest(dir: &Path, fields: &[&[u8]]) -> Option<String> {
    let mut hash = SipHasher24::new_with_key(&read_scope_key(dir)?);
    for field in fields {
        hash.write(&(field.len() as u64).to_le_bytes());
        hash.write(field);
    }
    Some(format!("{:032x}", hash.finish128().as_u128()))
}

fn prompt_scope(dir: &Path, session: Option<&str>, prompt: &str) -> Option<String> {
    scope_digest(
        dir,
        &[
            b"agy-prompt",
            session.unwrap_or_default().as_bytes(),
            clip(prompt).as_bytes(),
        ],
    )
}

fn read_pending_file(dir: &Path) -> Option<Value> {
    let file = private_open_options()
        .read(true)
        .open(dir.join(PENDING_NAME))
        .ok()?;
    serde_json::from_reader(private_file(file).ok()?).ok()
}

/// 暂存归一为槽位数组(W2-008 多槽位):数组原样;旧单对象格式向后兼容,
/// 包一层成单槽;其余(损坏/缺失)视为空——折叠不产生幽灵事件,写入侧
/// 则从当前槽重建。
fn pending_slots(pending: Option<Value>) -> Vec<Value> {
    match pending {
        Some(Value::Array(items)) => items,
        Some(obj @ Value::Object(_)) => vec![obj],
        _ => Vec::new(),
    }
}

/// 池配对谓词(W11-001):槽位无 `session` 字段(遗留格式与 default 池同形)
/// 归任何会话可配——跨会话 default 互折保持昔日行为;有字段则须同会话,
/// 并发会话互不折叠/互不顶替。空白字段视同无字段(防手写脏档成孤儿槽)。
fn slot_in_context(slot: &Value, host: Option<&str>, session: Option<&str>) -> bool {
    if !hosts_compatible(slot.get("host").and_then(Value::as_str), host) {
        return false;
    }
    match slot
        .get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => true,
        Some(own) => Some(own) == session,
    }
}

fn hosts_compatible(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.trim().eq_ignore_ascii_case(b.trim()) || is_agy_host(Some(a)) && is_agy_host(Some(b))
        }
        _ => true,
    }
}

/// 槽位数组整体写回暂存(W11-001:Stop 为他会话保留在途槽;顶替写回同法)。
/// 失败静默——损失的是交接暂存,不损 events.jsonl(降级铁律)。锁内调用。
fn write_pending_slots(dir: &Path, slots: &[Value]) -> bool {
    let Ok(mut file) = private_open_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(PENDING_NAME))
        .and_then(private_file)
    else {
        return false;
    };
    file.set_len(0).is_ok()
        && file
            .write_all(serde_json::to_string(slots).unwrap_or_default().as_bytes())
            .is_ok()
}

/// gate 交接暂存(多槽位):读入既有暂存归一成数组后追加一槽,同刻多个
/// 在途 gate 各占一槽,Stop 时逐槽折叠各自终态。载荷自报 `session_id` 时
/// 槽位记录归属(同会话 Stop 才折叠);未自报不落字段(default 池,与遗留
/// 格式同形,零迁移)。读-并-写同在锁内临界区;暂存失败只损失折叠,不损
/// events.jsonl。
fn append_pending_slot(dir: &Path, slot: &Value, host: Option<&str>, session: Option<&str>) {
    let existing = read_pending_file(dir);
    let mut slots = pending_slots(existing);
    let mut slot = slot.clone();
    if let Some(h) = host {
        slot["host"] = json!(h);
    }
    if let Some(session) = session {
        slot["session"] = json!(session);
    }
    slots.push(slot);
    write_pending_slots(dir, &slots);
}

/// 用户自定义 gate(W10-003):`.agentdash/config.json` 声明的验证门词表条目。
/// `pub(crate)` 字段供 W10-003 性质测试构造(模块挂载后同 crate 可见)。
pub(crate) struct CustomGate {
    pub(crate) name: String,
    pub(crate) words: Vec<String>,
}

/// 读取用户自定义 gate 表(W10-003):文件缺失/损坏/超限/任一形状错 → 空表
/// (即仅内置),零事件零输出(降级铁律);配置按 hook 进程现读,改完即生效,
/// 无需缓存。表上限 32 条、词 1..=8、名截 40,均先于匹配 enforce(有界工作量)。
fn load_custom_gates(dir: &Path) -> Vec<CustomGate> {
    let path = dir.join(CONFIG_NAME);
    if !fs::metadata(&path).is_ok_and(|meta| meta.len() <= GATE_CONFIG_MAX_BYTES) {
        return Vec::new(); // 缺失(含目录不存在)或超大:视同无表/形状错
    }
    parse_custom_gates(&fs::read_to_string(&path).unwrap_or_default()).unwrap_or_default()
}

/// 解析用户 gate 表文本:`gates` 数组,每条 `{"name","words"}`。name 限
/// `[a-z0-9-_]+` 且截 40 字符(长度是归一化,字符集才是裁断);words 1..=8
/// 个非空词;至多 32 条。任一越界 → [`None`] → 调用方整表回退内置。
/// `pub(crate)` 供 W10-003 性质测试(解析面不 panic + 截断不变式)。
#[must_use]
pub(crate) fn parse_custom_gates(text: &str) -> Option<Vec<CustomGate>> {
    let root = serde_json::from_str::<Value>(text).ok()?;
    let entries = root.get("gates")?.as_array()?;
    if entries.len() > GATE_MAX_ENTRIES {
        return None; // 越界:整表回退
    }
    let mut gates = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry.get("name").and_then(Value::as_str)?;
        if name.is_empty()
            || !name
                .chars()
                .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_'))
        {
            return None;
        }
        let words_json = entry.get("words").and_then(Value::as_array)?;
        if words_json.is_empty() || words_json.len() > GATE_MAX_WORDS {
            return None;
        }
        let mut words = Vec::with_capacity(words_json.len());
        for word in words_json {
            words.push(word.as_str().filter(|w| !w.is_empty())?.to_owned());
        }
        gates.push(CustomGate {
            name: name.chars().take(GATE_MAX_NAME_CHARS).collect(),
            words,
        });
    }
    Some(gates)
}

/// 只匹配单个 shell 调用的 argv 前缀。用户表先行。
#[must_use]
pub(crate) fn gate_name_with<'a>(command: &str, custom: &'a [CustomGate]) -> Option<Cow<'a, str>> {
    const BUILT_INS: [(&[&str], &str); 6] = [
        (&["cargo", "test"], "cargo-test"),
        (&["cargo", "clippy"], "cargo-clippy"),
        (&["cargo", "fmt"], "cargo-fmt"),
        (&["go", "test"], "go-test"),
        (&["npm", "test"], "npm-test"),
        (&["gh", "pr", "checks"], "gh-pr-checks"),
    ];

    let args = simple_shell_words(command)?;
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "--version" | "--dry-run"))
        || (has_arg_prefix(&args, &["cargo", "test"])
            && args
                .iter()
                .any(|arg| matches!(arg.as_str(), "--no-run" | "--list")))
        || (has_arg_prefix(&args, &["go", "test"])
            && args
                .iter()
                .any(|arg| arg == "-c" || arg == "-list" || arg.starts_with("-list=")))
    {
        return None;
    }
    for gate in custom {
        if args.starts_with(&gate.words) {
            return Some(Cow::Borrowed(&gate.name));
        }
    }
    BUILT_INS
        .iter()
        .find(|(words, _)| has_arg_prefix(&args, words))
        .map(|(_, name)| Cow::Borrowed(*name))
}

fn has_arg_prefix(args: &[String], words: &[&str]) -> bool {
    args.len() >= words.len() && args.iter().zip(words).all(|(arg, word)| arg == word)
}

/// Keep shell evaluation outside the matcher. Only ordinary argv, including
/// literal quoted words, can be paired with one shell process exit status.
fn simple_shell_words(command: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    for ch in command.trim_end_matches(['\r', '\n']).chars() {
        match quote {
            Some(end) if ch == end => quote = None,
            Some('"') if matches!(ch, '$' | '`' | '\\' | '!') => return None,
            Some(_) if ch.is_control() && ch != '\t' => return None,
            Some(_) => word.push(ch),
            None => match ch {
                ' ' | '\t' if started => {
                    args.push(std::mem::take(&mut word));
                    started = false;
                }
                ' ' | '\t' => {}
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                _ if ch.is_alphanumeric() || "_-./:=,@%+".contains(ch) => {
                    word.push(ch);
                    started = true;
                }
                _ => return None,
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        args.push(word);
    }
    (!args.is_empty()).then_some(args)
}

/// Shell strings can establish an exit code only for the verified DSH bridge
/// format. Codex's string contains command output and omits process status.
fn exit_code(response: Option<&Value>, host: Option<&str>) -> Option<i64> {
    if let Some(text) = response.and_then(Value::as_str) {
        return if host_is(host, "dsh") || host_is(host, "deepseek") {
            dsh_exit_code(text)
        } else {
            None
        };
    }
    let obj = response.and_then(Value::as_object)?;
    if obj.get("interrupted").and_then(Value::as_bool) == Some(true) {
        return Some(130);
    }
    let top = ["exit_code", "exit", "status"]
        .into_iter()
        .filter_map(|key| obj.get(key).and_then(Value::as_i64));
    let metadata = obj.get("metadata").and_then(Value::as_object);
    let nested = ["exit", "exit_code", "exitCode", "status"]
        .into_iter()
        .filter_map(|key| metadata?.get(key).and_then(Value::as_i64));
    let mut codes = top.chain(nested).peekable();
    let explicit = codes.peek().copied();
    codes
        .find(|&code| code != 0)
        .or_else(|| (obj.get("is_error").and_then(Value::as_bool) == Some(true)).then_some(1))
        .or(explicit)
}

fn gate_detail(exit: Option<i64>) -> String {
    exit.map_or_else(
        || "(exit unknown)".to_owned(),
        |code| format!("exit {code}"),
    )
}

/// claude 形制失败事件的退出码线索(W11-002 真机捕获):失败侧载荷**无
/// `tool_response`**,真码在顶层 `error` 串头 —— `Exit code 101` 或
/// `Error: Exit code 101` 前缀,后随合并输出。解析出**非零**码才认:失败事件
/// 在场即非零证据,串头 `Exit code 0`/非数字码视同无码,走调用方默认链(绝不落 0)。
fn exit_code_of_error_head(text: &str) -> Option<i64> {
    let head = text.trim_start();
    let head = head.strip_prefix("Error: ").unwrap_or(head).trim_start();
    let rest = head.strip_prefix("Exit code ")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let code = digits.parse::<i64>().ok()?;
    (code > 0).then_some(code)
}

/// Antigravity `transcript.jsonl` 有界尾部提取(W14-01):定位至末尾最多 64KB,
/// 逆序扫描匹配步号的 GENERIC 行。只读宿主元数据区的状态行;stdout 不作为证据。
pub(crate) fn agy_transcript_outcome(
    transcript_path: &str,
    step_idx: Option<i64>,
) -> Option<(i64, String)> {
    const EXIT_MARKER: &str = "Command exited with code ";
    let step_idx = step_idx?;
    let path = transcript_path.trim();
    if path.is_empty() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(TRANSCRIPT_TAIL_BYTES + 4096)
        .read_to_end(&mut buf)
        .ok()?;
    let tail = String::from_utf8_lossy(&buf);

    for line in tail.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(content) = obj.get("content").and_then(Value::as_str) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("GENERIC")
            || obj.get("step_index").and_then(Value::as_i64) != Some(step_idx)
        {
            continue;
        }
        let Some(status_line) = content
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("Created At: "))
        else {
            continue;
        };
        let Some(code) = status_line.strip_prefix(EXIT_MARKER).and_then(|status| {
            status
                .strip_suffix('.')
                .unwrap_or(status)
                .parse::<i64>()
                .ok()
        }) else {
            continue;
        };
        return Some((code, gate_detail(Some(code))));
    }
    None
}

/// 从顶层 `error` 串提取非零退出码(W14-01):兼容 `Exit code N` 串头、
/// `Command exited with code N`、`exit status N` 等常见格式;无码或 0 返 `None`
/// 由调用方 `.or(Some(1))` 兜底(error 在场绝不落 0)。
fn parse_error_exit_code(err: &str) -> Option<i64> {
    if let Some(code) = exit_code_of_error_head(err) {
        return Some(code);
    }
    let lower = err.to_ascii_lowercase();
    for marker in [
        "command exited with code ",
        "exited with code ",
        "exit code: ",
        "exit code ",
        "exit status ",
    ] {
        if let Some(pos) = lower.find(marker) {
            let after = &lower[pos + marker.len()..];
            let bytes = after.as_bytes();
            let len = bytes
                .iter()
                .enumerate()
                .take_while(|(i, b)| (*i == 0 && **b == b'-') || b.is_ascii_digit())
                .count();
            if len > 0
                && bytes
                    .get(len)
                    .is_none_or(|b| !b.is_ascii_alphabetic() && *b != b'_')
                && let Ok(code) = after[..len].parse::<i64>()
                && code != 0
            {
                return Some(code);
            }
        }
    }
    None
}

fn dsh_exit_code(text: &str) -> Option<i64> {
    let line = text
        .trim_end_matches(['\r', '\n'])
        .lines()
        .next_back()
        .unwrap_or_default();
    if let Some(status) = line.strip_prefix("[exit code: ") {
        return status
            .strip_suffix(']')?
            .parse::<i64>()
            .ok()
            .filter(|&code| code != 0);
    }
    if let Some(signal) = line.strip_prefix("[killed by signal: ") {
        return (!signal.strip_suffix(']')?.is_empty()).then_some(130);
    }
    Some(0)
}

/// 按字符数截断(非字节;承 Python 切片语义)。
fn clip(s: &str) -> String {
    s.chars().take(MAX_SUMMARY).collect()
}

/// 本地 ISO8601 秒级 ts(带时区偏移,如 `2026-09-13T21:00:00+08:00`;spec §4.2)。
/// W3-004 起 impl 上收 `model::ts_now`(与 `generated_at` 同源同格式,发现 9)。
fn ts_now() -> String {
    crate::model::ts_now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn with_lock_removes_lock_file_when_closure_panics() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agentdash-hook-lock-panic-{}-{serial}",
            std::process::id()
        ));
        let dir = root.join(".agentdash");
        let lock = dir.join(LOCK_NAME);

        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_lock(&dir, || {
                assert!(lock.exists(), "临界区内必须已创建并持有 .lock");
                panic!("simulated panic inside hook::with_lock");
            });
        }));

        let lock_remained = lock.exists();
        let _ = fs::remove_dir_all(&root);

        assert!(caught.is_err(), "panic 应正常展开并被 catch_unwind 捕获");
        assert!(
            !lock_remained,
            "f() panic 展开后 RAII Drop 守卫必须立即删除 .lock"
        );
    }
}
