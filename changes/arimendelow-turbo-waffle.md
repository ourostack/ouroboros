The agents on a computer now share one copy of the speech model that hears voice notes, in `~/.ouro-cli/tools/whisper-cpp/models`, instead of downloading 574 MB into each agent's folder. It comes with the first voice note or video, not at the first start. A model already in an agent's folder keeps working and stays where it is.

When an agent opens saved voice notes with `read_chat` before the model is here, it is told at once that the download is on its way and to read them again in a few minutes. `ouro-v2 doctor` no longer calls the model missing before anyone has sent a voice note.
