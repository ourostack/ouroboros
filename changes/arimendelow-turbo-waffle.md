`ouro-v2` waits for the first voice note or video before downloading the speech model. New bundles share one copy in `~/.ouro-cli/tools/whisper-cpp/models` instead of adding 574 MB each. Existing copies in a bundle or `~/.agentstate` still work and stay where they are.

Voice notes that arrive together share one setup attempt. If the shared model is damaged, the note and `ouro-v2 doctor` tell you which file to move aside rather than promising a transcript that cannot arrive. If a saved note could not be heard while offline, read it again when the connection returns.
