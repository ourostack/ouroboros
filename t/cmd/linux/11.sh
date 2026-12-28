sudo perl -ni -e "print unless /registry.npmjs/" /etc/hosts; pkill -f "[o]uro-v2 up";  bash t/restart.sh o81c v2-alpha.109 2980
