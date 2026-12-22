When the Mac's keychain refuses the vault unlock secret, `ouro vault unlock` and the other vault commands now say what blocked it, why, and what to run instead, not just "Operation not permitted".

`ouro vault status` and every prompt ask for the secret by whose it is, such as "Slugger's Ouro vault unlock secret (slugger@ouro.bot)", and say it isn't the computer's login password.
