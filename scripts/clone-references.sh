#!/usr/bin/env bash
# Shallow-clone the research repositories and record the observed commits.
# Nothing from these repositories is built, installed or executed.
#
#   scripts/clone-references.sh            clone what is missing, rewrite the lock
set -uo pipefail
cd "$(dirname "$0")/.."

export GIT_TERMINAL_PROMPT=0      # a missing repo must fail, not ask for a login
export GIT_LFS_SKIP_SMUDGE=1
JOBS="${JOBS:-6}"
LOCK=docs/reference-lock.tsv
mkdir -p references docs

clone_one() {
  repo="$1"; dest="references/$repo"
  mkdir -p "$(dirname "$dest")"
  if [ -d "$dest/.git" ] || git -c core.hooksPath=/dev/null clone --quiet --depth 1 \
      "https://github.com/$repo.git" "$dest" 2>/dev/null; then
    # A redirect means the project was renamed or moved: record where it went.
    printf '%s\t%s\tOK\n' "$repo" "$(git -C "$dest" rev-parse HEAD)"
  else
    printf '%s\t-\tFAILED\n' "$repo"
  fi
}
export -f clone_one

repos() { grep -v '^$' <<'REPOS'
AliceLJY/telegram-ai-bridge
AliceLJY/tg-bridge-channel
openclaw/openclaw
openclaw/acpx
prassanna-ravishankar/repowire
banteg/takopi
zeroclaw-labs/zeroclaw
sipeed/picoclaw
karpathy/llm-council
qwibitai/nanoclaw
nullclaw/nullclaw
nearai/ironclaw
NousResearch/hermes-agent
rayclaw/rayclaw
hdcola/ccbot
ErnisBadmae/TeleCode
MackDing/CodexClaw
meriler/claudebot
gergomiklos/heyagent
agentclientprotocol/agent-client-protocol
agentclientprotocol/rust-sdk
agentclientprotocol/claude-agent-acp
agentclientprotocol/codex-acp
openai/codex
anomalyco/opencode
strelov1/roy
warren830/agentbridge
openabdev/openab
selesnow/acpgram
Kangmo/openacp
dhairyajoshi/agent-telegram-bridge
Farstax/agent-bridge
galiprandi/acp-connector
petrludwig-collab/Agent2Telegram
google-antigravity/antigravity-cli
teloxide/teloxide
tokio-rs/tokio
rusqlite/rusqlite
celestiaorg/saddler
localtaskrepo/harnessmux
normahq/relay
zwx1127/agent-relay
songsid/AgEnD
kevinArgueta96/open-agent-bridge
jurgen-siegel/rusty-claw
rsclaw-ai/rsclaw
Enderfga/claw-orchestrator
CodeAlive-AI/pragmatic-orchestration
minhphamdonhat/agentville
soumatheusgomes/agentville
omnigent-ai/omnigent
Dicklesworthstone/mcp_agent_mail_rust
modelcontextprotocol/rust-sdk
agentskills/agentskills
REPOS
}

tmp="$(mktemp)"
repos | xargs -P "$JOBS" -I{} bash -c 'clone_one "$1"' _ {} > "$tmp"
{ printf 'repository\tcommit\tstatus\n'; sort -f "$tmp"; } > "$LOCK"
rm -f "$tmp"
awk -F'\t' 'NR>1{n[$3]++} END{for(s in n) print s, n[s]}' "$LOCK"
