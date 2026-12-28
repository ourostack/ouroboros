# chat.sh <copy> <v2> <npm>: one chat's files by read_chat (#3580)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; keys; A=rc$1; bundle $A; B=$HOME/AgentBundles/$A.ouro; cred $A
python3 t/chatdb.py; run ouro up --agent $A | tail -1; T=200 run ouro connect-messages; launchctl list | grep -i 'imsg\|messages' ; ls -la ~/.ouro-cli | head -30
run ouro friend create --name Owner --trust family --agent $A | grep created; F=$(basename $(grep -l '"Owner"' $B/friends/*.json | head -1) .json); run ouro friend link $A --friend $F --provider local --external-id $(id -un) | head -2
python3 t/say.py $A $F hello 'CALL read_chat {}' 'CALL read_chat {"chat":"+12025550141"}' 'CALL read_chat {"chat":"+12025550141","files":"voice_notes"}' 'CALL read_chat {"chat":"+12025550141","files":"all"}' 'CALL read_chat {"chat":"+12025550142","files":"all","limit":1}'
echo "--- files it brought"; find $B/state $HOME/AgentBundles -newer t/chat.sh -type f \( -name '*.m4a' -o -name '*.png' -o -name '*udio*' \) 2>/dev/null | sort -u | head -20; for f in $(find $B/state/media -type f 2>/dev/null | tr ' ' '?' | head -12); do shasum $f | cut -c1-140; done; echo "originals"; find ~/Library/Messages/Attachments -type f -exec shasum {} \; | cut -c1-140
run ouro doctor --agent $A | grep -i -A2 'macos\|messages\|chat'; run ouro stop --agent $A | tail -1; off; which_
