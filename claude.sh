# $1 = v1|v2
set -ux; W=$GITHUB_WORKSPACE; export HOME=$RUNNER_TEMP/home-$1; mkdir -p $HOME/.local/bin; cd $HOME
export AGENT=pebble-$1 NONCE=tangerine$RANDOM PORT=8790 MOCK_LOG=$RUNNER_TEMP/mock.log; touch $MOCK_LOG
ln -s $RUNNER_TEMP/v1/node_modules/.bin/ouro $HOME/.local/bin/ouro
[ $1 = v2 ] && cp $RUNNER_TEMP/v2/* $HOME/.local/bin/
export PATH=$HOME/.local/bin:$RUNNER_TEMP/cc/node_modules/.bin:$PATH
node $W/mock.mjs & sleep 1
if [ $1 = v2 ]; then
  ouro-v2 up --synthetic; AGENT=tryout; pkill -f mock.mjs; AGENT=tryout node $W/mock.mjs & sleep 2; export AGENT=tryout
else
  bash $W/bundle.sh $HOME $AGENT
  docker run -d --name vw -p 127.0.0.1:8222:80 -e SIGNUPS_ALLOWED=true -e I_REALLY_WANT_VOLATILE_STORAGE=true vaultwarden/server:latest; sleep 6
  printf 'Made-up-Secret-4471-zebra' > s.txt; printf 'sk-ant-api03-made-up' > k.txt; chmod 600 s.txt k.txt
  ouro vault create --help | head -30
  ouro vault create --agent $AGENT --email $AGENT@example.com --server http://127.0.0.1:8222 --store plaintext-file --secret-file s.txt </dev/null
  ouro auth --agent $AGENT --provider anthropic --api-key-file k.txt --base-url http://127.0.0.1:8790/agent </dev/null
  timeout 240 ouro up --agent $AGENT </dev/null
fi
ouro status --agent $AGENT | head -40
mkdir -p .claude; echo '{"theme":"dark","hooks":{"Notification":[{"hooks":[{"type":"command","command":"true"}]}]}}' > .claude/settings.json
echo "::group::setup"; ouro setup --tool claude-code --agent $AGENT </dev/null; echo "setup exit $?"; echo "::endgroup::"
cat .claude/settings.json .claude/CLAUDE.md; node -e 'console.log(JSON.stringify(JSON.parse(require("fs").readFileSync(process.env.HOME+"/.claude.json")).mcpServers,null,1))'
export ANTHROPIC_BASE_URL=http://127.0.0.1:8790/cc ANTHROPIC_API_KEY=sk-ant-made-up DISABLE_TELEMETRY=1 DISABLE_AUTOUPDATER=1
claude --version; timeout 90 claude mcp list; timeout 90 claude mcp get ouro-$AGENT
timeout 240 claude -p "Tell the agent this word: $NONCE" --allowedTools "mcp__ouro-${AGENT}__send_message" --output-format stream-json --verbose </dev/null | tee run.jsonl | cut -c1-2500
echo "claude exit ${PIPESTATUS[0]}"
REV=$(echo $NONCE | rev)
echo "=== mock log"; cut -c1-700 $MOCK_LOG
echo "=== verdict"; python3 - <<P
import json
for l in open("run.jsonl"):
  try: o=json.loads(l)
  except: continue
  if o.get("type")=="result": print(o.get("result"))
P
if [ $1 = v1 ]; then grep -q "THE AGENT ANSWERED.*$REV" run.jsonl && echo PASS || echo FAIL; else grep "THE AGENT ANSWERED" run.jsonl | grep -q $NONCE && echo PASS || echo FAIL; fi
ouro setup --tool claude-code --agent $AGENT </dev/null; echo "second setup exit $?"; timeout 60 claude mcp list
[ $1 = v2 ] && ouro-v2 down --agent $AGENT; [ $1 = v1 ] && { ls -R AgentBundles/$AGENT.ouro | head -60; ouro down; }
true
