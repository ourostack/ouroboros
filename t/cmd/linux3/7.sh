journalctl --user -u ouro --no-pager -n 3000 -o cat | grep -v "sense inventory\|sense status\|visibility\|runtime metadata\|provider binding\|runtime mode" | grep -n "WARN\|ERROR\|turn\|msg" | cut -c1-700 | tail -45
curl -s http://127.0.0.1:18081/models | head -c 300; cat ../w/model.out | tail -20
