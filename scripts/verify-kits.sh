#!/usr/bin/env bash
# agentdash · kits 宿主安装体验证一键巡检
# 对 claude-code / codex / opencode / zcode / cursor / deepseek / antigravity 七个 kit,在
# 全新临时目标目录各跑一轮安装体验证:全新安装产物 → 已装钩子命令端到端
# 事件落盘 → 二次安装幂等 → 既有内容保留(用户键/他人钩子/损坏 JSON 备份
# 重建/粘行防护)。
#
# 用法:scripts/verify-kits.sh [--keep]  (--keep 保留临时目录供人工检查)
# 依赖:agentdash 在 PATH(硬前提,缺即整体 FAIL——hook 直调二进制,这正是
#       dogfood 实测踩过的静默失效点,故列为第一断言);jq 可选(缺时 JSON/
#       事件流断言降级 SKIP,与安装器无-jq 降级语义一致)。
# 退出:零 FAIL(允许 SKIP)→ 0;任一 FAIL → 1。
# 注意:巡检的是 PATH 上**已装**的 agentdash——改动 src/ 后先
# `cargo install --path .` 重装再跑,否则新载荷路径会被旧二进制静默跳过。
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
keep=0
[ "${1:-}" = "--keep" ] && keep=1

tmp="$(mktemp -d "${TMPDIR:-/tmp}/agentdash-verify-kits.XXXXXX")"
# Windows(Git Bash/MSYS)归一:mktemp 产出 POSIX 形制(/tmp/...),而 PATH 上
# 的 agentdash 是 Windows 二进制——载荷 cwd 里的 /tmp/... 会被它按当前盘
# 解析成 \tmp\...,探针读取与二进制落盘分家(六宿主事件断言齐 FAIL 的根因)。
# 统一为 mixed 形制(C:/...,bash 与 Windows 二进制两侧通用);无 cygpath 的
# 平台原样(Linux/macOS 不受影响)。
if command -v cygpath >/dev/null 2>&1; then
  tmp="$(cygpath -m "$tmp")"
fi
if [ "$keep" = 1 ]; then
  echo "[verify-kits] --keep:临时目录保留 $tmp"
else
  trap 'rm -rf "$tmp"' EXIT
fi

pass=0; fail=0; skip=0
ok()  { pass=$((pass+1)); printf '  \033[32mPASS\033[0m %s\n' "$1"; }
bad() { fail=$((fail+1)); printf '  \033[31mFAIL\033[0m %s\n' "$1"; }
na()  { skip=$((skip+1)); printf '  \033[33mSKIP\033[0m %s\n' "$1"; }

section() { printf '\n== %s ==\n' "$1"; }

# 断言原语:got == want(字符串比较,数字亦按字符串),失败带实际值
assert() { # name got want
  if [ "$2" = "$3" ]; then ok "$1"; else bad "$1(实际: $2)"; fi
}
assert_f() { # name path
  if [ -e "$2" ]; then ok "$1"; else bad "$1"; fi
}
# JSON 断言(jq -e:表达式真退 0);无 jq 降级 SKIP
assert_jq() { # name file expr
  if [ "$HAVE_JQ" != yes ]; then na "$1(无 jq)"; return; fi
  if jq -e "$3" "$2" >/dev/null 2>&1; then ok "$1"; else bad "$1"; fi
}
# 安装器调用:成功静默,失败把输出缩进打到 stderr 供定位。
# 安装器语义是"装进既有项目目录"(目标目录须已存在,缺失即退 1),
# 探针目录由本巡检负责创建。
run_installer() { # kit target
  local out
  mkdir -p "$2"
  if out=$(bash "$root/kits/$1/install.sh" "$2" 2>&1); then
    return 0
  fi
  printf '%s\n' "$out" | sed 's/^/    /' >&2
  return 1
}
# 指令文件标记段恰一次(begin/end 各 1)
check_instructions() { # name file
  assert "$1 标记段 begin 恰一次" "$(grep -c 'agentdash:begin' "$2" || true)" "1"
  assert "$1 标记段 end 恰一次" "$(grep -c 'agentdash:end' "$2" || true)" "1"
}
check_gitignore() { # target
  assert ".gitignore 含 /.agentdash/* 恰一次" \
    "$(grep -cE '^[[:space:]]*/?\.agentdash/\*[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 放行 ledger.json 恰一次" \
    "$(grep -cE '^[[:space:]]*!/?\.agentdash/ledger\.json[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 放行 config.json 恰一次" \
    "$(grep -cE '^[[:space:]]*!/?\.agentdash/config\.json[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 放行 waves/ 恰一次" \
    "$(grep -cE '^[[:space:]]*!/?\.agentdash/waves/[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 忽略 waves/.tmp-* 恰一次" \
    "$(grep -cE '^[[:space:]]*/?\.agentdash/waves/\.tmp-\*[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 忽略 waves/.old-* 恰一次" \
    "$(grep -cE '^[[:space:]]*/?\.agentdash/waves/\.old-\*[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 忽略 waves/*/events.jsonl 恰一次" \
    "$(grep -cE '^[[:space:]]*/?\.agentdash/waves/\*/events\.jsonl[[:space:]]*$' "$1/.gitignore" || true)" "1"
  assert ".gitignore 无遗留裸 .agentdash/ 目录忽略" \
    "$(grep -cE '^[[:space:]]*/?\.agentdash/?[[:space:]]*$' "$1/.gitignore" || true)" "0"
  if command -v git >/dev/null 2>&1; then
    [ -d "$1/.git" ] || git -C "$1" init -q
    assert "git check-ignore 忽略实时 events.jsonl" \
      "$(git -C "$1" check-ignore -q .agentdash/events.jsonl && echo ignored || echo tracked)" "ignored"
    assert "git check-ignore 忽略归档 waves/W14/events.jsonl" \
      "$(git -C "$1" check-ignore -q .agentdash/waves/W14/events.jsonl && echo ignored || echo tracked)" "ignored"
    assert "git check-ignore 忽略临时 waves/.tmp-W14-1/ledger.json" \
      "$(git -C "$1" check-ignore -q .agentdash/waves/.tmp-W14-1/ledger.json && echo ignored || echo tracked)" "ignored"
    assert "git check-ignore 忽略备份 waves/.old-W14-1/ledger.json" \
      "$(git -C "$1" check-ignore -q .agentdash/waves/.old-W14-1/ledger.json && echo ignored || echo tracked)" "ignored"
    assert "git check-ignore 放行活跃 ledger.json" \
      "$(git -C "$1" check-ignore -q .agentdash/ledger.json && echo ignored || echo tracked)" "tracked"
    assert "git check-ignore 放行归档 waves/index.json" \
      "$(git -C "$1" check-ignore -q .agentdash/waves/index.json && echo ignored || echo tracked)" "tracked"
    assert "git check-ignore 放行归档 waves/W14/ledger.json" \
      "$(git -C "$1" check-ignore -q .agentdash/waves/W14/ledger.json && echo ignored || echo tracked)" "tracked"
    assert "git check-ignore 放行归档 waves/W14/meta.json" \
      "$(git -C "$1" check-ignore -q .agentdash/waves/W14/meta.json && echo ignored || echo tracked)" "tracked"
  fi
}
check_exec_bit() { # kit
  assert "kits/$1/install.sh 可执行位" "$([ -x "$root/kits/$1/install.sh" ] && echo y || echo n)" "y"
}
# 事件落盘探针:把给定载荷喂给"已装钩子命令"(cmd 为空则直调二进制,与
# opencode 插件 spawn 同参),断言 events.jsonl 出 host 归属行。
# 载荷形制两家:claude/zcode 系用 tool_name/tool_input;cursor 系由调用方
# 传 afterShellExecution 形制(与 kits/cursor 安装注册一一对应)。
probe_event() { # host target payload_json [installed_cmd]
  local host="$1" dir="$2" json="$3" cmd="${4:-}"
  local payload="$dir/.agentdash/events.jsonl"
  if [ -n "$cmd" ]; then
    if [ "$HAVE_JQ" != yes ]; then na "[$host] 已装命令端到端事件落盘(无 jq)"; return; fi
    printf '%s' "$json" | sh -c "$cmd"
  else
    printf '%s' "$json" | agentdash hook --host "$host" posttooluse
  fi
  if [ "$HAVE_JQ" = yes ] && jq -e --arg h "$host" '.kind == "tool" and .host == $h' "$payload" >/dev/null 2>&1; then
    ok "[$host] PostToolUse 事件落盘且归属 host=$host"
  else
    bad "[$host] PostToolUse 事件落盘且归属 host=$host"
  fi
}
# claude/zcode 系标准探针载荷(bash 工具,非 gate 命令)
tooluse_payload() { # target
  printf '{"tool_name":"bash","tool_input":{"command":"echo verify-kits-probe"},"cwd":"%s"}' "$1"
}

echo "[verify-kits] 仓库根: $root"
HAVE_JQ=no
command -v jq >/dev/null 2>&1 && HAVE_JQ=yes

section "环境预检"
if command -v agentdash >/dev/null 2>&1; then
  ok "agentdash 在 PATH($(agentdash --version 2>/dev/null || echo '版本未知'))"
else
  bad "agentdash 不在 PATH —— hook 直调二进制,四 kit 全体不可用"
  printf '  修复: cargo install --path %s  然后重跑本巡检\n' "$root"
  exit 1
fi
if [ "$HAVE_JQ" = yes ]; then
  ok "jq 在 PATH($(jq --version))"
else
  na "jq 不在 PATH —— JSON/事件流断言降级 SKIP(安装器自身可无 jq 运行)"
fi
assert_f "共享指令块 kits/shared/AGENTDASH.md" "$root/kits/shared/AGENTDASH.md"

# ---------- claude-code:五钩子 settings.json + CLAUDE.md + skill ----------
section "claude-code kit"
check_exec_bit claude-code
t="$tmp/cc-main"
if run_installer claude-code "$t"; then ok "全新目录安装器退出 0"; else bad "全新目录安装器退出非 0"; fi
assert_f "CLAUDE.md 生成" "$t/CLAUDE.md"
check_instructions "CLAUDE.md" "$t/CLAUDE.md"
assert_f "skill agentdash 就位" "$t/.claude/skills/agentdash/SKILL.md"
assert_f "skill agentdash-setup 就位" "$t/.claude/skills/agentdash-setup/SKILL.md"
assert_f "skill agentdash-orchestrate 就位" "$t/.claude/skills/agentdash-orchestrate/SKILL.md"
check_gitignore "$t"
s="$t/.claude/settings.json"
assert_f "settings.json 生成" "$s"
assert_jq "PostToolUse 注册(--host claude)" "$s" \
  '.hooks.PostToolUse | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host claude posttooluse"))'
assert_jq "PostToolUseFailure 注册(--host claude,W11-002)" "$s" \
  '.hooks.PostToolUseFailure | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host claude posttoolusefailure"))'
assert_jq "PreToolUse matcher=Task|Agent" "$s" \
  '.hooks.PreToolUse | length == 1 and .[0].matcher == "Task|Agent"'
assert_jq "Stop 注册(--host claude)" "$s" \
  '.hooks.Stop | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host claude stop"))'
assert_jq "SubagentStop 注册(--host claude)" "$s" \
  '.hooks.SubagentStop | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host claude subagentstop"))'
if [ "$HAVE_JQ" = yes ]; then
  probe_event claude "$t" "$(tooluse_payload "$t")" "$(jq -r '.hooks.PostToolUse[0].hooks[0].command' "$s")"
else
  na "[claude] 已装命令端到端事件落盘(无 jq)"
fi
if run_installer claude-code "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "CLAUDE.md(二次)" "$t/CLAUDE.md"
assert "settings.json 自家注册不翻倍(5 处)" \
  "$(grep -o 'agentdash hook --host claude' "$s" | wc -l | tr -d ' ')" "5"
# 既有内容保留:用户键 + 用户钩子并入不吞
t="$tmp/cc-preserve"; mkdir -p "$t/.claude"
printf '%s\n' '{"model":"sonnet","hooks":{"PostToolUse":[{"hooks":[{"type":"command","command":"echo user-keep"}]}]}}' \
  > "$t/.claude/settings.json"
if run_installer claude-code "$t"; then ok "preserve 场景安装器退出 0"; else bad "preserve 场景安装器退出非 0"; fi
s="$t/.claude/settings.json"
assert_jq "用户 model 键保留" "$s" '.model == "sonnet"'
assert_jq "用户钩子保留" "$s" '[.hooks.PostToolUse[].hooks[]?.command] | any(. == "echo user-keep")'
assert_jq "自家注册并入(PostToolUse 共 2 条)" "$s" '.hooks.PostToolUse | length == 2'
# 损坏 JSON:备份后重建
t="$tmp/cc-corrupt"; mkdir -p "$t/.claude"; printf '{broken' > "$t/.claude/settings.json"
if run_installer claude-code "$t"; then ok "corrupt 场景安装器退出 0"; else bad "corrupt 场景安装器退出非 0"; fi
assert_f "损坏 JSON 备份 .bak-agentdash" "$t/.claude/settings.json.bak-agentdash"
assert_jq "损坏 JSON 重建为合法注册" "$t/.claude/settings.json" '.hooks.PostToolUse | length == 1'

# ---------- codex:四钩子合并入 hooks.json + AGENTS.md ----------
section "codex kit"
check_exec_bit codex
t="$tmp/cx-main"
if run_installer codex "$t"; then ok "全新目录安装器退出 0"; else bad "全新目录安装器退出非 0"; fi
check_instructions "AGENTS.md" "$t/AGENTS.md"
check_gitignore "$t"
h="$t/.codex/hooks.json"
assert_f ".codex/hooks.json 生成" "$h"
for ev in PostToolUse SubagentStart SubagentStop Stop; do
  assert_jq "$ev 注册(--host codex)" "$h" \
    ".hooks.$ev | length == 1 and (.[0].hooks[0].command | test(\"agentdash hook --host codex\"))"
done
if [ "$HAVE_JQ" = yes ]; then
  probe_event codex "$t" "$(tooluse_payload "$t")" "$(jq -r '.hooks.PostToolUse[0].hooks[0].command' "$h")"
else
  na "[codex] 已装命令端到端事件落盘(无 jq)"
fi
cp "$h" "$tmp/cx-main-hooks.snapshot"
if run_installer codex "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "AGENTS.md(二次)" "$t/AGENTS.md"
assert "二次安装的 hooks.json 字节一致" \
  "$(cmp -s "$h" "$tmp/cx-main-hooks.snapshot" && echo same || echo diff)" "same"
t="$tmp/cx-foreign"; mkdir -p "$t/.codex"
printf '%s\n' '{"hooks":{"PostToolUse":[{"hooks":[{"type":"command","command":"echo user-codex"}]}]}}' \
  > "$t/.codex/hooks.json"
if run_installer codex "$t"; then ok "foreign 场景安装器退出 0"; else bad "foreign 场景安装器退出非 0"; fi
assert_jq "已有用户命令保留并合入项目钩子" "$t/.codex/hooks.json" \
  '.hooks.PostToolUse | length == 2 and .[0].hooks[0].command == "echo user-codex" and .[1].hooks[0].command == "agentdash hook --host codex posttooluse || true"'

t="$tmp/cx-mixed"; mkdir -p "$t/.codex"
h="$t/.codex/hooks.json"
cat > "$t/AGENTS.md" <<'EOF'
Keep this user instruction, including the <!-- agentdash:begin v1 --> example.
<!-- agentdash:begin v0 -->
Old managed instructions.
<!-- agentdash:end -->
Keep this final user instruction.
EOF
printf '.agentdash/\nmy-local-cache/\n' > "$t/.gitignore"
cat > "$h" <<'EOF'
{
  "description": "project hooks",
  "hooks": {
    "PostToolUse": [
      {"matcher": "*", "hooks": [
        {"type": "command", "command": "agentdash hook --host codex posttooluse"},
        {"type": "command", "command": "echo user-post", "timeout": 2}
      ]},
      {"hooks": [{"type": "command", "command": "agentdash hook --host codex posttooluse || true"}]}
    ],
    "SessionStart": [{"matcher": "startup", "hooks": [{"type": "command", "command": "echo user-start"}]}]
  }
}
EOF
if run_installer codex "$t"; then ok "mixed 场景安装器退出 0"; else bad "mixed 场景安装器退出非 0"; fi
assert "用户指令及行内标记示例保留" "$(head -n 1 "$t/AGENTS.md")" \
  'Keep this user instruction, including the <!-- agentdash:begin v1 --> example.'
assert "标记段之后的用户指令保留" "$(tail -n 1 "$t/AGENTS.md")" "Keep this final user instruction."
assert "旧指令块更新为唯一 v1 块" "$(grep -cFx '<!-- agentdash:begin v1 -->' "$t/AGENTS.md" || true)" "1"
assert "已有 .gitignore 用户规则保留" "$(grep -cFx 'my-local-cache/' "$t/.gitignore" || true)" "1"
assert "旧 .gitignore 目录忽略规则升级" "$(grep -cFx '!/.agentdash/ledger.json' "$t/.gitignore" || true)" "1"
assert_jq "顶层元数据和 SessionStart 保留" "$h" \
  '.description == "project hooks" and .hooks.SessionStart[0].hooks[0].command == "echo user-start"'
assert_jq "混合组保留 matcher、用户命令及 timeout，AgentDash 注册去重" "$h" \
  '.hooks.PostToolUse | length == 1 and (.[0] | .matcher == "*" and .hooks == [{"type":"command","command":"agentdash hook --host codex posttooluse || true"},{"type":"command","command":"echo user-post","timeout":2}])'
cp "$h" "$tmp/cx-mixed-hooks.snapshot"
cp "$t/AGENTS.md" "$tmp/cx-mixed-instructions.snapshot"
if run_installer codex "$t"; then ok "mixed 二次安装退出 0"; else bad "mixed 二次安装退出非 0"; fi
assert "混合配置重复安装字节一致" \
  "$(cmp -s "$h" "$tmp/cx-mixed-hooks.snapshot" && echo same || echo diff)" "same"
assert "既有指令重复安装字节一致" \
  "$(cmp -s "$t/AGENTS.md" "$tmp/cx-mixed-instructions.snapshot" && echo same || echo diff)" "same"
if bash "$root/kits/codex/install.sh" --global-plugin "$t"; then
  ok "全局插件模式退出 0"
else
  bad "全局插件模式退出非 0"
fi
assert_jq "全局插件模式保留用户事件并移除默认项目注册" "$h" \
  '.hooks.PostToolUse[0].hooks == [{"type":"command","command":"echo user-post","timeout":2}] and .hooks.SessionStart[0].hooks[0].command == "echo user-start" and .hooks.Stop == []'

t="$tmp/cx-corrupt"; mkdir -p "$t/.codex"
h="$t/.codex/hooks.json"
printf '%s' '{broken' > "$h"
if bash "$root/kits/codex/install.sh" "$t" > "$tmp/cx-corrupt-report" 2>&1; then
  bad "损坏 JSON 场景应拒绝安装"
else
  ok "损坏 JSON 场景拒绝安装"
fi
assert "损坏 JSON 原样保留" "$(cat "$h")" "{broken"
assert "安装失败时 AGENTS.md 未生成" "$([ -e "$t/AGENTS.md" ] && echo y || echo n)" "n"

t="$tmp/cx-invalid-markers"; mkdir -p "$t"
for markers in 'begin' 'end' 'duplicate' 'nested'; do
  case "$markers" in
    begin) marker_lines='<!-- agentdash:begin v1 -->' ;;
    end) marker_lines='<!-- agentdash:end -->' ;;
    duplicate) marker_lines=$'<!-- agentdash:begin v1 -->\n<!-- agentdash:end -->\n<!-- agentdash:begin v1 -->\n<!-- agentdash:end -->' ;;
    nested) marker_lines=$'<!-- agentdash:begin v1 -->\n<!-- agentdash:begin v1 -->\n<!-- agentdash:end -->\n<!-- agentdash:end -->' ;;
  esac
  printf '%s\n' 'Keep the first line.' "$marker_lines" 'Keep the last line.' > "$t/AGENTS.md"
  cp "$t/AGENTS.md" "$tmp/cx-invalid-markers.snapshot"
  if bash "$root/kits/codex/install.sh" "$t" > "$tmp/cx-invalid-markers-report" 2>&1; then
    bad "错误标记段拒绝安装 ($markers)"
  else
    ok "错误标记段拒绝安装 ($markers)"
  fi
  assert "错误标记段的用户指令原样保留 ($markers)" \
    "$(cmp -s "$t/AGENTS.md" "$tmp/cx-invalid-markers.snapshot" && echo same || echo diff)" "same"
done
assert "指令标记校验失败时 hooks.json 未生成" "$([ -e "$t/.codex/hooks.json" ] && echo y || echo n)" "n"

# ---------- opencode:插件直调 + AGENTS.md(粘行防护)----------
section "opencode kit"
check_exec_bit opencode
t="$tmp/oc-main"; mkdir -p "$t"; printf 'legacy notes' > "$t/AGENTS.md"
if run_installer opencode "$t"; then ok "预置 AGENTS.md 目录安装器退出 0"; else bad "预置 AGENTS.md 目录安装器退出非 0"; fi
assert "预置 AGENTS.md 原文保留(粘行防护)" "$(head -n 1 "$t/AGENTS.md")" "legacy notes"
check_instructions "AGENTS.md" "$t/AGENTS.md"
check_gitignore "$t"
assert_f "插件就位" "$t/.opencode/plugins/agentdash.js"
assert "插件与 kit 源一致" \
  "$(cmp -s "$t/.opencode/plugins/agentdash.js" "$root/kits/opencode/plugins/agentdash.js" && echo same || echo diff)" "same"
probe_event opencode "$t" "$(tooluse_payload "$t")"
if run_installer opencode "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "AGENTS.md(二次)" "$t/AGENTS.md"
assert "插件二次安装仍与 kit 源一致" \
  "$(cmp -s "$t/.opencode/plugins/agentdash.js" "$root/kits/opencode/plugins/agentdash.js" && echo same || echo diff)" "same"

# ---------- zcode:四钩子 config.json(enabled 置位)+ AGENTS.md ----------
section "zcode kit"
check_exec_bit zcode
t="$tmp/zc-main"
if run_installer zcode "$t"; then ok "全新目录安装器退出 0"; else bad "全新目录安装器退出非 0"; fi
check_instructions "AGENTS.md" "$t/AGENTS.md"
check_gitignore "$t"
c="$t/.zcode/config.json"
assert_f "config.json 生成" "$c"
assert_jq "hooks.enabled 置位" "$c" '.hooks.enabled == true'
assert_jq "PostToolUse 注册(--host zcode)" "$c" \
  '.hooks.events.PostToolUse | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host zcode posttooluse"))'
assert_jq "PostToolUseFailure 注册(--host zcode)" "$c" \
  '.hooks.events.PostToolUseFailure | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host zcode posttoolusefailure"))'
assert_jq "PreToolUse matcher=Task|Agent" "$c" \
  '.hooks.events.PreToolUse | length == 1 and .[0].matcher == "Task|Agent"'
assert_jq "Stop 注册(--host zcode)" "$c" \
  '.hooks.events.Stop | length == 1 and (.[0].hooks[0].command | test("agentdash hook --host zcode stop"))'
if [ "$HAVE_JQ" = yes ]; then
  probe_event zcode "$t" "$(tooluse_payload "$t")" "$(jq -r '.hooks.events.PostToolUse[0].hooks[0].command' "$c")"
else
  na "[zcode] 已装命令端到端事件落盘(无 jq)"
fi
if run_installer zcode "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "AGENTS.md(二次)" "$t/AGENTS.md"
assert "config.json 自家注册不翻倍(4 处)" \
  "$(grep -o 'agentdash hook --host zcode' "$c" | wc -l | tr -d ' ')" "4"
assert_jq "二次安装 enabled 仍置位" "$c" '.hooks.enabled == true'
# 既有内容保留:用户键 + 用户钩子 + enabled 翻正
t="$tmp/zc-preserve"; mkdir -p "$t/.zcode"
printf '%s\n' '{"model":"k2","hooks":{"enabled":false,"events":{"PostToolUse":[{"hooks":[{"type":"command","command":"echo user-keep"}]}]}}}' \
  > "$t/.zcode/config.json"
if run_installer zcode "$t"; then ok "preserve 场景安装器退出 0"; else bad "preserve 场景安装器退出非 0"; fi
c="$t/.zcode/config.json"
assert_jq "用户 model 键保留" "$c" '.model == "k2"'
assert_jq "enabled 翻正 true" "$c" '.hooks.enabled == true'
assert_jq "用户钩子保留" "$c" '[.hooks.events.PostToolUse[].hooks[]?.command] | any(. == "echo user-keep")'
assert_jq "自家注册并入(PostToolUse 共 2 条)" "$c" '.hooks.events.PostToolUse | length == 2'
# 损坏 JSON:备份后重建(仅含 hooks)
t="$tmp/zc-corrupt"; mkdir -p "$t/.zcode"; printf '{broken' > "$t/.zcode/config.json"
if run_installer zcode "$t"; then ok "corrupt 场景安装器退出 0"; else bad "corrupt 场景安装器退出非 0"; fi
assert_f "损坏 JSON 备份 .bak-agentdash" "$t/.zcode/config.json.bak-agentdash"
assert_jq "损坏 JSON 重建且 enabled 置位" "$t/.zcode/config.json" '.hooks.enabled == true'

# ---------- cursor:五钩子 hooks.json(version 1)+ AGENTS.md ----------
# 载荷形制:afterShellExecution 顶层 command+output,无 tool_name —— 探针
# 用 Cursor 词表,验证二进制归一路径(hook.rs cursor_shell_payload)。
section "cursor kit"
check_exec_bit cursor
t="$tmp/cu-main"
if run_installer cursor "$t"; then ok "全新目录安装器退出 0"; else bad "全新目录安装器退出非 0"; fi
check_instructions "AGENTS.md" "$t/AGENTS.md"
check_gitignore "$t"
h="$t/.cursor/hooks.json"
assert_f "hooks.json 生成" "$h"
assert_jq "version 置 1" "$h" '.version == 1'
for ev in afterShellExecution postToolUseFailure subagentStart subagentStop stop; do
  assert_jq "$ev 注册(--host cursor)" "$h" \
    ".hooks.$ev | length == 1 and (.[0].command | test(\"agentdash hook --host cursor\"))"
done
if [ "$HAVE_JQ" = yes ]; then
  probe_event cursor "$t" \
    "{\"hook_event_name\":\"afterShellExecution\",\"command\":\"echo verify-kits-probe\",\"output\":\"probe-out\",\"cwd\":\"$t\"}" \
    "$(jq -r '.hooks.afterShellExecution[0].command' "$h")"
else
  na "[cursor] 已装命令端到端事件落盘(无 jq)"
fi
if run_installer cursor "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "AGENTS.md(二次)" "$t/AGENTS.md"
assert "hooks.json 自家注册不翻倍(5 处)" \
  "$(grep -o 'agentdash hook --host cursor' "$h" | wc -l | tr -d ' ')" "5"
assert_jq "二次安装 version 仍为 1" "$h" '.version == 1'
# 既有内容保留:用户键 + 用户事件块不吞,version 不回改
t="$tmp/cu-preserve"; mkdir -p "$t/.cursor"
printf '%s\n' '{"version":1,"other":"keep","hooks":{"beforeShellExecution":[{"command":"echo user-keep"}]}}' \
  > "$t/.cursor/hooks.json"
if run_installer cursor "$t"; then ok "preserve 场景安装器退出 0"; else bad "preserve 场景安装器退出非 0"; fi
h="$t/.cursor/hooks.json"
assert_jq "用户 other 键保留" "$h" '.other == "keep"'
assert_jq "用户事件块保留(beforeShellExecution 不吞)" "$h" \
  '[.hooks.beforeShellExecution[].command] | any(. == "echo user-keep")'
assert_jq "自家注册并入(afterShellExecution 恰 1)" "$h" '.hooks.afterShellExecution | length == 1'
# 损坏 JSON:备份后重建(仅含 hooks)
t="$tmp/cu-corrupt"; mkdir -p "$t/.cursor"; printf '{broken' > "$t/.cursor/hooks.json"
if run_installer cursor "$t"; then ok "corrupt 场景安装器退出 0"; else bad "corrupt 场景安装器退出非 0"; fi
assert_f "损坏 JSON 备份 .bak-agentdash" "$t/.cursor/hooks.json.bak-agentdash"
assert_jq "损坏 JSON 重建且 version 置 1" "$t/.cursor/hooks.json" '.version == 1'

# ---------- deepseek:DSH 桥接形制(Claude 形制五钩子)+ AGENTS.md ----------
# 桥消费 Claude Code 形制 hooks.json,命令带 --host deepseek;探针走
# claude 词表载荷,验证桥将消费的同一文件形态。
section "deepseek kit"
check_exec_bit deepseek
t="$tmp/ds-main"
if run_installer deepseek "$t"; then ok "全新目录安装器退出 0"; else bad "全新目录安装器退出非 0"; fi
check_instructions "AGENTS.md" "$t/AGENTS.md"
check_gitignore "$t"
h="$t/.deepseek/agentdash-hooks.json"
assert_f "agentdash-hooks.json 生成" "$h"
for ev in PostToolUse PreToolUse SubagentStart SubagentStop Stop; do
  assert_jq "$ev 注册(--host deepseek)" "$h" \
    ".hooks.$ev | length == 1 and (.[0].hooks[0].command | test(\"agentdash hook --host deepseek\"))"
done
assert_jq "PreToolUse matcher=Task|Agent" "$h" \
  '.hooks.PreToolUse[0].matcher == "Task|Agent"'
if [ "$HAVE_JQ" = yes ]; then
  probe_event deepseek "$t" "$(tooluse_payload "$t")" "$(jq -r '.hooks.PostToolUse[0].hooks[0].command' "$h")"
else
  na "[deepseek] 已装命令端到端事件落盘(无 jq)"
fi
if run_installer deepseek "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "AGENTS.md(二次)" "$t/AGENTS.md"
assert "hooks.json 自家注册不翻倍(5 处)" \
  "$(grep -o 'agentdash hook --host deepseek' "$h" | wc -l | tr -d ' ')" "5"
# 他人内容在场:备份 + 不吞
t="$tmp/ds-foreign"; mkdir -p "$t/.deepseek"
printf '%s\n' '{"hooks":{"PostToolUse":[{"hooks":[{"type":"command","command":"echo user-dsh"}]}]}}' \
  > "$t/.deepseek/agentdash-hooks.json"
if run_installer deepseek "$t"; then ok "foreign 场景安装器退出 0"; else bad "foreign 场景安装器退出非 0"; fi
assert "他人 hooks 文件原样未动" \
  "$(cmp -s "$t/.deepseek/agentdash-hooks.json" "$t/.deepseek/agentdash-hooks.json.bak-agentdash" && echo same || echo diff)" "same"
assert_f "他人内容备份 .bak-agentdash" "$t/.deepseek/agentdash-hooks.json.bak-agentdash"
# 损坏 JSON:grep 形制安装器无从判定归属,按他人内容保守处理(备份 + 不动)
t="$tmp/ds-corrupt"; mkdir -p "$t/.deepseek"; printf '{broken' > "$t/.deepseek/agentdash-hooks.json"
if run_installer deepseek "$t"; then ok "corrupt 场景安装器退出 0"; else bad "corrupt 场景安装器退出非 0"; fi
assert "损坏文件原样未动(保守策略)" \
  "$(cmp -s "$t/.deepseek/agentdash-hooks.json" "$t/.deepseek/agentdash-hooks.json.bak-agentdash" && echo same || echo diff)" "same"

# ---------- antigravity:三钩子 .agents/hooks.json(agentdash 命名空间)+ 三 skill + AGENTS.md ----------
section "antigravity kit"
check_exec_bit antigravity
t="$tmp/ag-main"
if run_installer antigravity "$t"; then ok "全新目录安装器退出 0"; else bad "全新目录安装器退出非 0"; fi
assert_f "AGENTS.md 生成" "$t/AGENTS.md"
check_instructions "AGENTS.md" "$t/AGENTS.md"
check_gitignore "$t"
h="$t/.agents/hooks.json"
assert_f ".agents/hooks.json 生成" "$h"
assert_f "skill agentdash 就位" "$t/.agents/skills/agentdash/SKILL.md"
assert_f "skill agentdash-setup 就位" "$t/.agents/skills/agentdash-setup/SKILL.md"
assert_f "skill agentdash-orchestrate 就位" "$t/.agents/skills/agentdash-orchestrate/SKILL.md"
assert_jq "PreToolUse matcher=invoke_subagent(--host agy)" "$h" \
  '.agentdash.PreToolUse[0].matcher == "invoke_subagent" and (.agentdash.PreToolUse[0].hooks[0].command | test("agentdash hook --host agy pretooluse"))'
assert_jq "PostToolUse matcher=*(--host agy)" "$h" \
  '.agentdash.PostToolUse[0].matcher == "*" and (.agentdash.PostToolUse[0].hooks[0].command | test("agentdash hook --host agy posttooluse"))'
assert_jq "Stop 扁平注册(--host agy)" "$h" \
  '.agentdash.Stop | length == 1 and .[0].command == "agentdash hook --host agy stop"'
if [ "$HAVE_JQ" = yes ]; then
  assert "[agy] pretooluse stdout 回执" \
    "$(printf '{}' | agentdash hook --host agy pretooluse | tr -d '\r')" '{"decision":"allow"}'
  assert "[agy] posttooluse stdout 回执" \
    "$(printf '{}' | agentdash hook --host agy posttooluse | tr -d '\r')" '{}'
  assert "[agy] stop stdout 回执" \
    "$(printf '{}' | agentdash hook --host agy stop | tr -d '\r')" '{"decision":"stop"}'
  ag_cmd="$(jq -r '.agentdash.PostToolUse[0].hooks[0].command // empty' "$h" 2>/dev/null || true)"
  if [ -n "$ag_cmd" ]; then
    printf '{"conversationId":"conv-ag-1","workspacePaths":["%s"],"toolCall":{"name":"run_command","args":{"CommandLine":"echo verify-kits-probe"}}}' "$t" \
      | sh -c "$ag_cmd" >/dev/null
  fi
  assert_jq "[agy] PostToolUse 事件落盘且归属 host=agy & session_id=conv-ag-1" \
    "$t/.agentdash/events.jsonl" \
    '.kind == "tool" and .host == "agy" and .session_id == "conv-ag-1"'
else
  na "[agy] 已装命令端到端事件落盘与 stdout 回执(无 jq)"
fi
if run_installer antigravity "$t"; then ok "二次安装退出 0"; else bad "二次安装退出非 0"; fi
check_instructions "AGENTS.md(二次)" "$t/AGENTS.md"
assert "hooks.json 自家注册不翻倍(3 处)" \
  "$( { grep -o 'agentdash hook --host agy' "$h" 2>/dev/null || true; } | wc -l | tr -d ' ' )" "3"
# 既有内容保留:他方顶层命名空间(other-plugin)不吞 + 自家命名空间并入
t="$tmp/ag-preserve"; mkdir -p "$t/.agents"
printf '%s\n' '{"other-plugin":{"PostToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"echo user-keep"}]}]}}' \
  > "$t/.agents/hooks.json"
if run_installer antigravity "$t"; then ok "preserve 场景安装器退出 0"; else bad "preserve 场景安装器退出非 0"; fi
h="$t/.agents/hooks.json"
assert_jq "他方顶层命名空间保留(other-plugin)" "$h" \
  '.["other-plugin"].PostToolUse[0].hooks[0].command == "echo user-keep"'
assert_jq "自家命名空间并入(agentdash.Stop 恰 1)" "$h" \
  '.agentdash.Stop | length == 1'
# 损坏 JSON:备份后重建
t="$tmp/ag-corrupt"; mkdir -p "$t/.agents"; printf '{broken' > "$t/.agents/hooks.json"
if run_installer antigravity "$t"; then ok "corrupt 场景安装器退出 0"; else bad "corrupt 场景安装器退出非 0"; fi
assert_f "损坏 JSON 备份 .bak-agentdash" "$t/.agents/hooks.json.bak-agentdash"
assert_jq "损坏 JSON 重建为合法注册" "$t/.agents/hooks.json" '.agentdash.Stop | length == 1'

# 本机级全局模式(无参 / --global):写 $HOME/.gemini/AGENTS.md + $HOME/.gemini/config/plugins/agentdash/
ghome="$tmp/ag-global-home"
mkdir -p "$ghome/.gemini"
printf '# user-global-keep\n' > "$ghome/.gemini/AGENTS.md"
if HOME="$ghome" bash "$root/kits/antigravity/install.sh" >/dev/null 2>&1; then
  ok "本机级无参安装退出 0"
else
  bad "本机级无参安装退出非 0"
fi
assert_f "本机全局 ~/.gemini/AGENTS.md 存在" "$ghome/.gemini/AGENTS.md"
check_instructions "本机全局 AGENTS.md" "$ghome/.gemini/AGENTS.md"
assert "本机全局 AGENTS.md 保留用户原有段落" \
  "$(grep -c 'user-global-keep' "$ghome/.gemini/AGENTS.md" || true)" "1"
assert_f "本机全局插件 plugin.json 就位" "$ghome/.gemini/config/plugins/agentdash/plugin.json"
assert_f "本机全局插件 hooks.json 就位" "$ghome/.gemini/config/plugins/agentdash/hooks.json"
assert "本机全局插件不重复携带 rules/AGENTS.md(防双重注入)" \
  "$([ -e "$ghome/.gemini/config/plugins/agentdash/rules/AGENTS.md" ] && echo dup || echo clean)" "clean"
if HOME="$ghome" bash "$root/kits/antigravity/install.sh" --global >/dev/null 2>&1; then
  ok "本机级二次 --global 幂等安装退出 0"
else
  bad "本机级二次 --global 幂等安装退出非 0"
fi
check_instructions "本机全局 AGENTS.md(二次)" "$ghome/.gemini/AGENTS.md"

# 旧版单行 .agentdash/ 迁移为白名单块且二次安装幂等(W15-03)
t="$tmp/gi-legacy"; mkdir -p "$t"
printf 'node_modules/\n.agentdash/\ndist/\n' > "$t/.gitignore"
if run_installer claude-code "$t"; then ok "legacy .gitignore 升级退出 0"; else bad "legacy .gitignore 升级退出非 0"; fi
assert "保留原有 node_modules/" "$(grep -c '^node_modules/$' "$t/.gitignore" || true)" "1"
assert "保留原有 dist/" "$(grep -c '^dist/$' "$t/.gitignore" || true)" "1"
check_gitignore "$t"
if run_installer claude-code "$t"; then ok "legacy .gitignore 二次幂等退出 0"; else bad "legacy .gitignore 二次幂等退出非 0"; fi
check_gitignore "$t"

# CRLF + 旧新共存(.agentdash/ 与 /.agentdash/* 同时存在)去重幂等回归
t="$tmp/gi-crlf-coexist"; mkdir -p "$t"
printf '.agentdash/\r\n/.agentdash/*\r\n!/.agentdash/ledger.json  \r\n' > "$t/.gitignore"
if run_installer claude-code "$t"; then ok "CRLF+共存 .gitignore 修复退出 0"; else bad "CRLF+共存 .gitignore 修复退出非 0"; fi
check_gitignore "$t"
if run_installer claude-code "$t"; then ok "CRLF+共存 .gitignore 二次幂等退出 0"; else bad "CRLF+共存 .gitignore 二次幂等退出非 0"; fi
check_gitignore "$t"

section "汇总"
echo "PASS $pass / FAIL $fail / SKIP $skip(临时目录: $tmp)"
if [ "$fail" -gt 0 ]; then
  echo "[verify-kits] 存在 FAIL,七宿主安装体验证未过"
  exit 1
fi
echo "[verify-kits] 七宿主 kit 安装体验证全部通过"
