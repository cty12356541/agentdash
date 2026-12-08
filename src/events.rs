//! `events.jsonl` 事件流重放(W1-003)。
//!
//! 一行一 JSON(spec §4.2):`gate` / `agent` / `tool` 三类事件,hook 追加写入。
//! 门按宿主、会话与可选命令范围独立重放。子代理优先按宿主提供的 ID 归并，
//! 旧行在原范围内按名称配对。
//! `ts` 保留原串不做时区运算,乱序容忍 = 后到事件按到达序处理。
//! 残缺行(非合法 JSON / 缺关键字段 / 未知 kind)一律丢弃并收集警告,绝不中断重放。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::SystemTime;

use serde::Deserialize;

use crate::model::rfc3339_to_secs;

/// 无 host 戳事件的归桶键(W11-004 stats):诚实标注"不知道归属",不猜。
pub const UNKNOWN_HOST: &str = "unknown";

/// 门终态折叠计数(W11-004 stats):state passed/failed 的门事件按
/// (门名 × 宿主)各一桶;`unknown` 收 exit 不可知的失败折叠(W4-001 D1 的
/// `(exit unknown)` 路径)——证据缺失不与真失败混计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateFoldTally {
    /// 折叠为 passed 的门事件数。
    pub passed: u64,
    /// 折叠为 failed 且带显式退出码的门事件数。
    pub failed: u64,
    /// 折叠为 failed 但 exit 不可知(null/缺字段)的门事件数。
    pub unknown: u64,
}

/// 验证门终态：同一范围内以后到事件为准。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateState {
    Running,
    Passed {
        detail: String,
    },
    /// `unknown`:折叠无退出码证据(W4-001 D1 的 exit=null 路径)——
    /// 渲染层据此分第三态(W12-009),真失败与无证据视觉可辨。
    Failed {
        detail: String,
        unknown: bool,
    },
}

/// 尚未明确完成的子代理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEntry {
    pub(crate) key: AgentKey,
    pub who: String,
    pub task: Option<String>,
    /// 首次 `dispatched` 事件的 `ts` 原串(缺省为空串)。
    pub first_seen: String,
    /// 首次 `dispatched` 事件的宿主归属(`--host` 盖章;缺省 [`None`])。
    pub host: Option<String>,
    /// W11-003:被无 `who` 的 completed **推断配对**为完成——配对只是 FIFO
    /// 启发,非实测配对,故显式标记供显示层标注(`▶⇢✓ … (inferred)`),
    /// 计数走完成侧不占在跑(显示真相,不是新状态);同 who 再派即复活
    /// 置回 `false`。严格路径(`--no-infer`)恒 `false`。
    pub inferred: bool,
    /// W12-delta A③:被匿名 `completed` 推断配对时的完成 `ts` 原串(缺省/空串为
    /// [`None`]);显示层在 `inferred` 为真时优先取本时刻(缺失回退
    /// [`Self::first_seen`]),同 `who` 再派复活时清回 [`None`]。
    pub completed_at: Option<String>,
}

/// 事件尾容量(W4-002):详情面板只看最近 10 条,超限截旧。
const TAIL_CAP: usize = 10;

/// 事件尾条目(W4-002):已生效 agent/gate 事件的紧凑事实,供详情面板渲染。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailEntry {
    /// 事件类:`agent` / `gate`。
    pub kind: String,
    /// 主体名:agent 为 `who`,gate 为门名。
    pub name: String,
    /// 事件词:gate 取 `state`(running/passed/failed),agent 取 `event`
    /// (dispatched/completed)。
    pub state: String,
    /// `ts` 原串(缺省为空串)。
    pub ts: String,
}

/// 重放产出的模型。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventModel {
    /// 活跃 agent 表,按 `dispatched` 首见序排列。
    pub agents: Vec<AgentEntry>,
    /// 每个门名的汇总状态，未通过的范围优先显示。
    pub gates: HashMap<String, GateState>,
    /// tool 事件计数(仅 `end` 相位计数,按 `tool` 名累加)。
    pub tools: HashMap<String, u64>,
    /// 详情面板事件尾(W4-002):已生效 agent/gate 事件紧凑行,到达序,
    /// 最近 [`TAIL_CAP`] 条(超限截旧);`tool` 事件与残缺行不入尾。
    pub tail: Vec<TailEntry>,
    /// 对账锚(W5-001):最近一次 passed gate 的 `ts` 原串(每次 passed 覆盖,
    /// 全窗有效——不走 tail,容量会滚掉旧门);从未有 passed → [`None`]。
    pub last_gate_passed: Option<String>,
    /// 事件流活动窗 ts 极值(W3-006,纪元秒):全部已知 kind(gate/agent/
    /// tool)事件的可解析 `ts` 最小/最大值;合格窗判定(max > min)收口在
    /// model 侧,这里只存极值事实。
    pub ts_min: Option<u64>,
    pub ts_max: Option<u64>,
    /// 残缺行警告(格式 `line {n}: ...`,行号从 1 起计,空行不计)。
    pub warnings: Vec<String>,
    /// 宿主使用率底账(W11-004 stats):**生效**事件按行上 `host` 戳计数,
    /// 无戳/空白戳归 [`UNKNOWN_HOST`] 桶。生效 = replay 消费的行:gate 合法
    /// 行、agent dispatched/completed 生效行(含推断配对)、tool `end` 相位
    /// 行;残缺行与未知 kind 不计(tools 计数同口径:仅 end 相位)。
    pub host_events: BTreeMap<String, u64>,
    /// 门终态折叠计数(W11-004 stats):(门名, 宿主) → 各态计数。running
    /// 在途行与残缺行不计;failed 折叠按行上 `exit` 证据分流(有码 →
    /// `failed`,无码 → `unknown`)。折叠本身仍由本模型 `gates` 独家产出,
    /// 这里只对折叠产物计数投影,不重算折叠。
    pub gate_folds: BTreeMap<(String, String), GateFoldTally>,
}

/// 同一宿主内的会话。缺失字段归各自的遗留范围。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct EventScope {
    pub(crate) host: Option<String>,
    pub(crate) session: Option<String>,
}

impl EventScope {
    pub(crate) fn new(host: Option<&str>, session: Option<&str>) -> Self {
        Self {
            host: canonical_host(host),
            session: nonempty(session).map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GateKey {
    pub(crate) name: String,
    pub(crate) scope: EventScope,
    pub(crate) command: Option<String>,
}

impl GateKey {
    pub(crate) fn new(name: &str, scope: EventScope, command: Option<&str>) -> Self {
        Self {
            name: name.to_owned(),
            scope,
            command: nonempty(command).map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentKey {
    scope: EventScope,
    name: AgentName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentName {
    Id(String),
    Legacy(String),
}

impl AgentKey {
    pub(crate) fn new(
        scope: EventScope,
        agent_id: Option<&str>,
        who: Option<&str>,
    ) -> Option<Self> {
        let name = if let Some(id) = nonempty(agent_id) {
            AgentName::Id(id.to_owned())
        } else {
            AgentName::Legacy(nonempty(who)?.to_owned())
        };
        Some(Self { scope, name })
    }
}

/// 一行一 JSON 的宽松事件形状:字段类型不符即整行判残缺。
#[derive(Debug, Deserialize)]
pub(crate) struct RawEvent {
    pub(crate) kind: String,
    pub(crate) ts: Option<String>,
    pub(crate) gate: Option<String>,
    pub(crate) state: Option<String>,
    detail: Option<String>,
    pub(crate) event: Option<String>,
    phase: Option<String>,
    task: Option<String>,
    who: Option<String>,
    host: Option<String>,
    tool: Option<String>,
    exit: Option<serde_json::Value>,
    session_id: Option<String>,
    gate_scope: Option<String>,
    agent_id: Option<String>,
}

impl RawEvent {
    fn scope(&self) -> EventScope {
        EventScope::new(self.host.as_deref(), self.session_id.as_deref())
    }

    pub(crate) fn gate_key(&self) -> Option<GateKey> {
        Some(GateKey::new(
            self.gate.as_deref()?,
            self.scope(),
            self.gate_scope.as_deref(),
        ))
    }

    pub(crate) fn agent_key(&self) -> Option<AgentKey> {
        AgentKey::new(self.scope(), self.agent_id.as_deref(), self.who.as_deref())
    }

    fn agent_label(&self) -> Option<&str> {
        nonempty(self.who.as_deref()).or_else(|| nonempty(self.agent_id.as_deref()))
    }

    pub(crate) fn completion_index<'a>(
        &self,
        entries: impl Iterator<Item = (&'a AgentKey, bool)>,
        infer: bool,
    ) -> Option<usize> {
        let scope = self.scope();
        let key = self.agent_key();
        let legacy_agy = scope.host.as_deref() == Some("agy");
        let mut agy_fallback = None;
        let mut agy_ambiguous = false;
        for (index, (entry, inferred)) in entries.enumerate() {
            if let Some(ref key) = key {
                if key == entry {
                    return Some(index);
                }
                // Agy legacy completion rows report the child's session. Only
                // use the name across sessions when it identifies one open row.
                if legacy_agy
                    && !inferred
                    && entry.scope.host == scope.host
                    && matches!(key.name, AgentName::Legacy(_))
                    && entry.name == key.name
                {
                    agy_ambiguous |= agy_fallback.replace(index).is_some();
                }
            } else if infer && !inferred && matches!(entry.name, AgentName::Legacy(_)) {
                if entry.scope == scope {
                    return Some(index);
                }
                if legacy_agy && entry.scope.host == scope.host {
                    agy_fallback.get_or_insert(index);
                }
            }
        }
        agy_fallback.filter(|_| !agy_ambiguous)
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub(crate) fn canonical_host(host: Option<&str>) -> Option<String> {
    let host = nonempty(host)?.to_ascii_lowercase();
    Some(match host.as_str() {
        "antigravity" => "agy".to_owned(),
        "claude-code" => "claude".to_owned(),
        _ => host,
    })
}

/// 重放事件流:按到达序逐行折叠出模型(缺省开启无 who completed 配对
/// 启发,W11-003)。
#[must_use]
pub fn replay(lines: impl Iterator<Item = String>) -> EventModel {
    replay_infer(lines, true)
}

/// [`replay`] 的旗标变体(W11-003):`infer = false` 关闭配对启发,无
/// `who` 的 completed 一律严格丢弃 + 逐行警告(`--no-infer`,与启发落地
/// 前行为逐字节一致);`infer = true` 时配对成功的逐行警告降频为回放
/// 收尾的一条汇总。
#[must_use]
pub fn replay_infer(lines: impl Iterator<Item = String>, infer: bool) -> EventModel {
    let mut model = EventModel::default();
    let mut inferred_pairs = 0usize;
    let mut gate_outcomes = HashMap::new();
    for (idx, line) in lines.enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        // 空行(含文件末尾换行)静默跳过,不算残缺
        if trimmed.is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<RawEvent>(trimmed) else {
            model
                .warnings
                .push(format!("line {line_no}: invalid JSON, line dropped"));
            continue;
        };
        // W3-006:活动窗极值折叠——全部已知 kind(gate/agent/tool)事件的
        // `ts` 都是会话活动证据,即便该行因缺关键字段被按残缺丢弃;ts 缺失
        // 或不可解析、未知 kind 与残缺 JSON 行不参与。这里只存极值事实,
        // 「≥2 条不同 ts」的合格窗判定(max > min)收口在 model 侧。
        if matches!(raw.kind.as_str(), "gate" | "agent" | "tool")
            && let Some(secs) = raw.ts.as_deref().and_then(rfc3339_to_secs)
        {
            model.ts_min = Some(model.ts_min.map_or(secs, |min| min.min(secs)));
            model.ts_max = Some(model.ts_max.map_or(secs, |max| max.max(secs)));
        }
        match raw.kind.as_str() {
            "gate" => apply_gate(&mut model, &mut gate_outcomes, raw, line_no),
            "agent" => apply_agent(&mut model, raw, line_no, infer, &mut inferred_pairs),
            "tool" => apply_tool(&mut model, raw, line_no),
            other => model.warnings.push(format!(
                "line {line_no}: unknown event kind `{other}`, line dropped"
            )),
        }
    }
    model.gates = summarize_gates(gate_outcomes);
    // 警告降频(W11-003;W12-delta A④ 双语化):凡发生推断配对,配对成功的逐行
    // 警告一律不发,回放收尾一条汇总(未配对的逐行警告照常在各自到达位)
    if inferred_pairs > 0 {
        model.warnings.push(inferred_summary_warning(
            inferred_pairs,
            std::env::var("AGENTDASH_LANG").ok().as_deref(),
        ));
    }
    model
}

/// 推断配对汇总警告文案(W12-delta A④):随 `AGENTDASH_LANG` 切换中英双语;
/// 入口收口为 `Option<&str>` 供单测直调(避开并发 `set_var` 竞态,且不引入
/// `crate::lang` 保持集成测试零额外挂载依赖)。
#[must_use]
pub fn inferred_summary_warning(count: usize, lang_code: Option<&str>) -> String {
    match lang_code {
        Some(c) if c.trim().to_ascii_lowercase().starts_with("en") => {
            format!("{count} anonymous completed events paired by inference")
        }
        _ => format!("{count} 个无 who completed 已推断配对"),
    }
}

fn apply_gate(
    model: &mut EventModel,
    outcomes: &mut HashMap<GateKey, (usize, GateState)>,
    raw: RawEvent,
    line_no: usize,
) {
    let Some(key) = raw.gate_key() else {
        model.warnings.push(format!(
            "line {line_no}: gate event with missing `gate`, line dropped"
        ));
        return;
    };
    let gate = key.name.clone();
    let exit = raw.exit.as_ref().and_then(serde_json::Value::as_i64);
    let detail = raw.detail.unwrap_or_default();
    let (label, state) = match (raw.state.as_deref(), exit) {
        (Some("running"), _) => ("running", GateState::Running),
        (Some("passed"), Some(code)) if code != 0 => {
            model.warnings.push(format!(
                "line {line_no}: gate state `passed` conflicts with exit {code}"
            ));
            (
                "failed",
                GateState::Failed {
                    detail: format!("exit {code}"),
                    unknown: false,
                },
            )
        }
        (Some("passed"), None) if raw.exit.is_some() => {
            model.warnings.push(format!(
                "line {line_no}: gate state `passed` has an invalid exit code"
            ));
            (
                "failed",
                GateState::Failed {
                    detail: "(invalid exit code)".to_owned(),
                    unknown: true,
                },
            )
        }
        (Some("passed"), _) => ("passed", GateState::Passed { detail }),
        (Some("failed"), Some(0)) => {
            model.warnings.push(format!(
                "line {line_no}: gate state `failed` conflicts with exit 0"
            ));
            (
                "failed",
                GateState::Failed {
                    detail: "(conflicting exit code)".to_owned(),
                    unknown: true,
                },
            )
        }
        (Some("failed"), _) => (
            "failed",
            GateState::Failed {
                detail,
                unknown: exit.is_none(),
            },
        ),
        _ => {
            model.warnings.push(format!(
                "line {line_no}: gate event with unknown or missing `state`, line dropped"
            ));
            return;
        }
    };
    let ts = raw.ts;
    let host = host_key(raw.host.as_deref());
    *model.host_events.entry(host.clone()).or_default() += 1;
    if label != "running" {
        let tally = model.gate_folds.entry((gate.clone(), host)).or_default();
        match &state {
            GateState::Passed { .. } => tally.passed += 1,
            GateState::Failed { unknown: false, .. } => tally.failed += 1,
            GateState::Failed { unknown: true, .. } => tally.unknown += 1,
            GateState::Running => {}
        }
    }
    outcomes.insert(key, (line_no, state));
    push_tail(
        &mut model.tail,
        "gate",
        gate,
        label,
        ts.clone().unwrap_or_default(),
    );
    // 对账锚(W5-001):最近 passed gate 的 ts(无 ts 的 passed 销毁既有锚——
    // 当前证据说不了谎,也不借旧证)
    if label == "passed" {
        model.last_gate_passed = ts;
    }
}

/// One row per gate. Preserve the most consequential outcome across scopes,
/// and use arrival order to break ties.
fn summarize_gates(outcomes: HashMap<GateKey, (usize, GateState)>) -> HashMap<String, GateState> {
    fn severity(state: &GateState) -> u8 {
        match state {
            GateState::Passed { .. } => 0,
            GateState::Running => 1,
            GateState::Failed { unknown: true, .. } => 2,
            GateState::Failed { unknown: false, .. } => 3,
        }
    }

    let mut summary: HashMap<String, (usize, GateState)> = HashMap::new();
    for (key, (line, state)) in outcomes {
        let current = summary
            .entry(key.name)
            .or_insert_with(|| (line, state.clone()));
        if (severity(&state), line) > (severity(&current.1), current.0) {
            *current = (line, state);
        }
    }
    summary
        .into_iter()
        .map(|(name, (_, state))| (name, state))
        .collect()
}

/// 事件尾追加(W4-002):到达序 push,超 [`TAIL_CAP`] 截最旧。
fn push_tail(tail: &mut Vec<TailEntry>, kind: &str, name: String, state: &str, ts: String) {
    tail.push(TailEntry {
        kind: kind.to_owned(),
        name,
        state: state.to_owned(),
        ts,
    });
    if tail.len() > TAIL_CAP {
        tail.remove(0);
    }
}

fn apply_agent(
    model: &mut EventModel,
    raw: RawEvent,
    line_no: usize,
    infer: bool,
    inferred_pairs: &mut usize,
) {
    let host = host_key(raw.host.as_deref());
    let key = raw.agent_key();
    let warn_missing_who = |warnings: &mut Vec<String>| {
        warnings.push(format!(
            "line {line_no}: agent event with missing `who`, line dropped"
        ));
    };

    match (raw.event.as_deref(), key) {
        (Some("dispatched"), Some(key)) => {
            let who = raw.agent_label().unwrap_or_default().to_owned();
            push_tail(
                &mut model.tail,
                "agent",
                who.clone(),
                "dispatched",
                raw.ts.clone().unwrap_or_default(),
            );
            if let Some(entry) = model.agents.iter_mut().find(|agent| agent.key == key) {
                entry.who = who;
                entry.task = raw.task;
                entry.inferred = false;
                entry.completed_at = None;
            } else {
                model.agents.push(AgentEntry {
                    key,
                    who,
                    task: raw.task,
                    first_seen: raw.ts.unwrap_or_default(),
                    host: raw.host,
                    inferred: false,
                    completed_at: None,
                });
            }
        }
        (Some("completed"), key) => {
            let index = raw.completion_index(
                model
                    .agents
                    .iter()
                    .map(|entry| (&entry.key, entry.inferred)),
                infer,
            );
            let who = match (key, index) {
                (Some(_), Some(index)) => model.agents.remove(index).who,
                (Some(_), None) => raw.agent_label().unwrap_or_default().to_owned(),
                (None, Some(index)) => {
                    let entry = &mut model.agents[index];
                    entry.inferred = true;
                    entry.completed_at = nonempty(raw.ts.as_deref()).map(str::to_owned);
                    *inferred_pairs += 1;
                    entry.who.clone()
                }
                (None, None) => {
                    warn_missing_who(&mut model.warnings);
                    return;
                }
            };
            push_tail(
                &mut model.tail,
                "agent",
                who,
                "completed",
                raw.ts.unwrap_or_default(),
            );
        }
        (_, None) => {
            warn_missing_who(&mut model.warnings);
            return;
        }
        _ => {
            model.warnings.push(format!(
                "line {line_no}: agent event with unknown or missing `event`, line dropped"
            ));
            return;
        }
    }

    *model.host_events.entry(host).or_default() += 1;
}

fn apply_tool(model: &mut EventModel, raw: RawEvent, line_no: usize) {
    let Some(tool) = raw.tool else {
        model.warnings.push(format!(
            "line {line_no}: tool event with missing `tool`, line dropped"
        ));
        return;
    };
    // 计数口径钉死:仅 `end` 相位计数;`start` 相位静默忽略;
    // 缺相 / 未知相按残缺行丢弃 + 警告
    match raw.phase.as_deref() {
        Some("end") => {
            // W11-004 stats:生效 tool 行计入宿主使用率(与 tools 同口径)
            let host = host_key(raw.host.as_deref());
            *model.host_events.entry(host).or_default() += 1;
            let count = model.tools.entry(tool).or_default();
            *count = count.saturating_add(1);
        }
        Some("start") => {}
        _ => model.warnings.push(format!(
            "line {line_no}: tool event with unknown or missing `phase`, line dropped"
        )),
    }
}

/// 宿主键归一(W11-004 stats):行上有非空 `host` 戳即原样作键;缺失/空白
/// 归 [`UNKNOWN_HOST`] 桶(诚实标注,不猜归属)。
fn host_key(host: Option<&str>) -> String {
    match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(host) => host.to_owned(),
        None => UNKNOWN_HOST.to_owned(),
    }
}

/// Snapshot both retained generations in append order. Retry if the rotated
/// file changes during the read, so a concurrent rename cannot hide a generation.
pub(crate) fn read_live_lines(dir: &Path, warnings: &mut Vec<String>) -> (Vec<String>, bool) {
    let rotated = dir.join("events.jsonl.1");
    let current = dir.join("events.jsonl");
    let mut before = generation_stamp(&rotated);
    for attempt in 0..3 {
        let old = fs::read_to_string(&rotated);
        let new = fs::read_to_string(&current);
        let after = generation_stamp(&rotated);
        if before == after || attempt == 2 {
            if before != after {
                warnings.push("event files changed during read".to_owned());
            }
            let (old, old_present) = event_source(old, "events.jsonl.1", warnings);
            let (new, new_present) = event_source(new, "events.jsonl", warnings);
            return (merge_generations(&old, &new), old_present || new_present);
        }
        before = after;
    }
    unreachable!("final read attempt returns")
}

#[derive(PartialEq, Eq)]
struct GenerationStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

fn generation_stamp(path: &Path) -> Option<GenerationStamp> {
    let metadata = fs::metadata(path).ok()?;
    Some(GenerationStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
    })
}

fn event_source(
    result: io::Result<String>,
    label: &str,
    warnings: &mut Vec<String>,
) -> (String, bool) {
    match result {
        Ok(text) => (text, true),
        Err(error) if error.kind() == ErrorKind::NotFound => (String::new(), false),
        Err(error) => {
            warnings.push(format!("{label} unreadable: {error}"));
            (String::new(), true)
        }
    }
}

fn merge_generations(old: &str, new: &str) -> Vec<String> {
    let old_seam: Vec<&str> = old
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(64)
        .collect();
    let new_seam: Vec<(usize, &str)> = new
        .lines()
        .enumerate()
        .map(|(index, line)| (index, line.trim()))
        .filter(|(_, line)| !line.is_empty())
        .take(64)
        .collect();
    let overlap = (1..=old_seam.len().min(new_seam.len()))
        .rev()
        .find(|&count| {
            old_seam[..count]
                .iter()
                .rev()
                .zip(&new_seam[..count])
                .all(|(old, (_, new))| old == new)
        });
    let skip = overlap.map_or(0, |count| new_seam[count - 1].0 + 1);
    old.lines()
        .chain(new.lines().skip(skip))
        .map(str::to_owned)
        .collect()
}
