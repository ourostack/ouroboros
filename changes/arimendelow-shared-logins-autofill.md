A login an agent shares with its people now works like one they saved themselves: it carries its website, so their password manager offers it there, and a plain name such as "Starlink". `ouro vault share` puts right a copy shared earlier, says when a login has no website, and takes `--website` and `--name`. A name or website a person changed stays theirs, and agents still find the copy by its old name.

An item with a password and other secrets is shared as a login with that password and the rest in hidden fields, instead of JSON in the password slot. `credential_store` takes a `website`.
