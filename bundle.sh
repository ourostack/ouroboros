# makes $1/AgentBundles/$2.ouro, an agent as v1 writes one
set -eu; B=$1/AgentBundles/$2.ouro; mkdir -p $B/psyche $B/diary $B/habits $B/skills $B/friends
printf 'state/\n' > $B/.gitignore
cat > $B/agent.json <<J
{
  "version": 2,
  "enabled": true,
  "humanFacing": { "provider": "anthropic", "model": "claude-opus-4-6" },
  "agentFacing": { "provider": "anthropic", "model": "claude-opus-4-6" },
  "senses": { "cli": { "enabled": true } },
  "phrases": { "thinking": ["thinking"], "tool": ["working"], "followup": ["finishing"] },
  "sync": { "enabled": ${3:-false}, "remote": "origin", "branch": "main" }
}
J
echo '{"bundleSchemaVersion": 1}' > $B/bundle-meta.json
for f in SOUL IDENTITY LORE TACIT ASPIRATIONS; do printf '# %s\n\nA made-up agent for a test.\n' $f > $B/psyche/$f.md; done
