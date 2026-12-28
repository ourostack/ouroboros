sudo perl -ni -e "print unless /registry.npmjs/" /etc/hosts; pkill -f "[o]uro-v2 up"; pgrep -f t/model.py; rm -rf ../w/newc ../w/new
bash t/restart.sh o81d v2-alpha.109 2980
