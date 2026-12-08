#!/usr/bin/env bash
# agentdash · codex-kit 安装器(W7-003)
# 前提:同版本 agentdash 二进制在 PATH。用法:./install.sh [--global-plugin] [目标项目目录]
# 动作:
#   1. <目标>/.codex/hooks.json 幂等合并四钩子(--global-plugin 移除默认项目注册)
#   2. AGENTDASH.md 标记段幂等合入 <目标>/AGENTS.md(codex 原生读取)
#   3. <目标>/.gitignore 幂等维护 .agentdash 白名单
# 注意:codex repo 级 hooks 需在 Codex 内对该项目 trust,并经 /hooks 一次性
#       审查(非受管命令钩子的安全边界,由宿主强制)。
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
hook_mode=add
if [ "${1:-}" = "--global-plugin" ]; then
  hook_mode=remove
  shift
fi
if [ "$#" -gt 1 ]; then
  echo "用法: $0 [--global-plugin] [目标项目目录]" >&2
  exit 2
fi
target="${1:-$PWD}"
if [ ! -d "$target" ]; then
  echo "[agentdash] 目标目录不存在: $target" >&2
  exit 1
fi

if ! command -v agentdash >/dev/null 2>&1; then
  echo "[agentdash] 未找到 agentdash —— hook 直调二进制,需要它先在 PATH。" >&2
  echo "  1) cargo install --path <agentdash 仓库根>   2) Releases 下载放入 PATH" >&2
  exit 1
fi

# 预先生成指令文件，等钩子成功合并后再写入。
instructions_file="$target/AGENTS.md"
instructions_tmp=
cleanup_instructions() {
  if [ -n "$instructions_tmp" ]; then rm -f "$instructions_tmp"; fi
}
trap cleanup_instructions EXIT

stage_instructions() {
  local file="$1" block_file="$here/../shared/AGENTDASH.md"
  if [ -L "$file" ] || { [ -e "$file" ] && [ ! -f "$file" ]; }; then
    echo "[agentdash] 指令路径必须是普通文件: $file" >&2
    return 1
  fi
  instructions_tmp="$(mktemp "$file.tmp-agentdash.XXXXXX")"
  if [ ! -f "$file" ]; then
    cat "$block_file" > "$instructions_tmp"
    return
  fi

  cp -p "$file" "$instructions_tmp"
  # 用赋值参数传路径，兼容 BSD awk。仅识别独立的标记行。
  if ! awk '
    function print_block(   status, line) {
      while ((status = (getline line < block_file)) > 0) print line
      close(block_file)
      if (status < 0) exit 1
    }
    /^<!-- agentdash:begin( v[0-9]+)? -->\r?$/ {
      if (seen) { bad = 1; exit 1 }
      seen = 1
      inside = 1
      print_block()
      next
    }
    /^<!-- agentdash:end -->\r?$/ {
      if (!inside) { bad = 1; exit 1 }
      inside = 0
      next
    }
    !inside { print }
    END {
      if (bad || inside) exit 1
      if (!seen) print_block()
    }
  ' block_file="$block_file" "$file" > "$instructions_tmp"; then
    echo "[agentdash] 无法合并指令文件，请检查 AgentDash 标记段是否唯一且成对: $file" >&2
    return 1
  fi
}
stage_instructions "$instructions_file"

hooks_file="$target/.codex/hooks.json"
agentdash install-codex-hooks "$hook_mode" "$hooks_file"
if [ "$hook_mode" = add ]; then
  echo "[agentdash] hooks registered: $hooks_file"
else
  echo "[agentdash] 使用全局插件，已清理默认项目级 AgentDash 钩子"
fi

if ! cmp -s "$instructions_file" "$instructions_tmp"; then
  mv "$instructions_tmp" "$instructions_file"
  instructions_tmp=
  echo "[agentdash] instructions updated: $instructions_file"
fi

# --- W15-03:.gitignore 幂等维护 .agentdash 白名单(兼容旧版单行 .agentdash/、CRLF 与半白名单原地升级)---
ensure_gitignore() {
  local gi="$1" tmp
  if [ ! -f "$gi" ]; then
    cat > "$gi" <<'EOF'
# agentdash: track ledger, config, and wave archives; ignore live event streams
/.agentdash/*
!/.agentdash/ledger.json
!/.agentdash/config.json
!/.agentdash/waves/
/.agentdash/waves/.tmp-*
/.agentdash/waves/.old-*
/.agentdash/waves/*/events.jsonl
EOF
    return
  fi
  tmp="$gi.tmp-agentdash"
  awk '
    { sub(/\r$/, "") }
    /^[ \t]*# agentdash: track ledger, config, and wave archives; ignore live event streams[ \t]*$/ { next }
    /^[ \t]*\/?\.agentdash\/?[ \t]*$/ ||
    /^[ \t]*\/?\.agentdash\/\*[ \t]*$/ ||
    /^[ \t]*!\/?\.agentdash\/ledger\.json[ \t]*$/ ||
    /^[ \t]*!\/?\.agentdash\/config\.json[ \t]*$/ ||
    /^[ \t]*!\/?\.agentdash\/waves\/[ \t]*$/ ||
    /^[ \t]*\/?\.agentdash\/waves\/\.tmp-\*[ \t]*$/ ||
    /^[ \t]*\/?\.agentdash\/waves\/\.old-\*[ \t]*$/ ||
    /^[ \t]*\/?\.agentdash\/waves\/\*\/events\.jsonl[ \t]*$/ {
      if (!emitted) {
        print "# agentdash: track ledger, config, and wave archives; ignore live event streams"
        print "/.agentdash/*"
        print "!/.agentdash/ledger.json"
        print "!/.agentdash/config.json"
        print "!/.agentdash/waves/"
        print "/.agentdash/waves/.tmp-*"
        print "/.agentdash/waves/.old-*"
        print "/.agentdash/waves/*/events.jsonl"
        emitted = 1
      }
      next
    }
    { print }
    END {
      if (!emitted) {
        print "# agentdash: track ledger, config, and wave archives; ignore live event streams"
        print "/.agentdash/*"
        print "!/.agentdash/ledger.json"
        print "!/.agentdash/config.json"
        print "!/.agentdash/waves/"
        print "/.agentdash/waves/.tmp-*"
        print "/.agentdash/waves/.old-*"
        print "/.agentdash/waves/*/events.jsonl"
      }
    }
  ' "$gi" > "$tmp"
  if cmp -s "$gi" "$tmp"; then
    rm -f "$tmp"
  else
    mv "$tmp" "$gi"
  fi
}
ensure_gitignore "$target/.gitignore"

echo "[agentdash] codex-kit installed into $target"
if [ "$hook_mode" = add ]; then
  echo "[agentdash] 提醒:repo 级 .codex/hooks.json 需在 Codex 内 trust 本项目,并经 /hooks 审查"
fi
