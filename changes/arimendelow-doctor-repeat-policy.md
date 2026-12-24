`ouro-v2 doctor --tell` still reports new problems and recoveries. Six-hour reminders skip fixes that need a person or have an open owner listed in `fleet.json`. `doctor --all` shows the owner beside the red line. Peer reminders also skip fixes that need a person.

On Macs with auto-login, `doctor --probe` reports what login keychain file dates show about the last restart. It keeps the password check red because dates can't prove an unlock.
