for l in $(launchctl list | awk '/bot.ouro/{print $3}'); do launchctl bootout gui/501/$l; done; pkill -f "[o]uro-v2 up"
bash t/restart.sh newe v2-2.0.33 3340
