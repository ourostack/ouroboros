"""Exercise the Windows boot task on a disposable runner without a real account or provider."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from run_lived_in import FIRST_START_SECONDS, MODEL_ID, ModelMock, PROVIDER_TOKEN, Reply


def main(bin_dir: Path) -> None:
    if sys.platform != "win32" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        raise SystemExit("Run the Windows startup gate only on a disposable GitHub Windows runner.")

    # Keep the socket path short and exercise quoting in both task arguments.
    root = Path(tempfile.mkdtemp(prefix="boot ", dir=os.environ["RUNNER_TEMP"]))
    bundle = root / "keeper.ouro"
    (bundle / "psyche").mkdir(parents=True)
    (bundle / "psyche/SOUL.md").write_text("Keep promises.", encoding="utf-8")
    lane = {"provider": "github-copilot", "model": MODEL_ID}
    (bundle / "agent.json").write_text(json.dumps({
        "name": "keeper", "desk": False, "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": True}, "ahp": {"enabled": True}},
    }), encoding="utf-8")
    model = ModelMock(Reply(text="Boot check received.")).start()
    try:
        (root / "provider.json").write_text(json.dumps({
            "token": PROVIDER_TOKEN, "base_url": model.url,
        }), encoding="utf-8")
        subprocess.run([
            # The Windows PowerShell every Windows has, which refuses scripts unless told otherwise.
            "powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", str(Path(__file__).with_suffix(".ps1")),
            "-BinDir", str(bin_dir.resolve()), "-Root", str(root), "-WaitSeconds", str(int(FIRST_START_SECONDS)),
        ], check=True)
        if not model.asked("Check unattended startup"):
            raise RuntimeError("The scheduled daemon did not reach the loopback provider.")
    finally:
        model.stop()
    print("Windows startup: boot trigger registered, demand start verified. No reboot performed.")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
