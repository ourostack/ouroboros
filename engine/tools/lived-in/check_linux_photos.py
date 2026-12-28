"""Compare the installed Linux package in clean Ubuntu worlds with and without stock FFmpeg."""

import base64
import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import run_lived_in as li


def check_photo(world, program, name, size):
    photo = (li.ENGINE_DIR / "crates/ouro-sense-host/tests/fixtures" / name).read_bytes()
    text = f"Open {name}"
    world.model.add_rule(name, li.when_user_says(text), li.Reply(text="Got it."))
    world.bb.serve_attachment(name, photo, "image/heic")
    world.deliver(name, text, attachments=[{
        "guid": name, "mimeType": "image/heic", "transferName": name, "totalBytes": len(photo),
    }])
    if not world.wait_reply(name, "Got it."):
        raise li.HarnessError(f"no reply for {name}")
    # Check only this message: the preceding turn can also contain an image.
    content = world.model.asked(text)[-1].final_message()["content"]
    images = [part["image_url"]["url"] for part in content
              if isinstance(part, dict) and part.get("type") == "image_url"]
    assert len(images) == 1, f"{name}: got {len(images)} images"
    prefix, data = images[0].split(",", 1)
    assert prefix == "data:image/jpeg;base64", prefix
    jpeg = base64.b64decode(data, validate=True)
    width, height = size
    frame = jpeg.index(b"\xff\xc0")
    actual = (int.from_bytes(jpeg[frame + 7:frame + 9], "big"),
              int.from_bytes(jpeg[frame + 5:frame + 7], "big"))
    assert actual == size, (name, actual, size)
    if name == "four-corners-in-tiles.heic":
        rgb = subprocess.check_output([program, "-v", "error", "-i", "pipe:0", "-frames:v", "1",
                                       "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], input=jpeg)
        assert len(rgb) == width * height * 3
        for x, y, expected in [(5, 5, "001"), (95, 5, "100"), (5, 155, "110"), (95, 155, "010")]:
            offset = (y * width + x) * 3
            color = "".join("1" if n > 127 else "0" for n in rgb[offset:offset + 3])
            assert color == expected, (x, y, color, expected)
    print(name, hashlib.sha256(photo).hexdigest(), actual, "OK", flush=True)


def compare(bin_dir, case):
    version = subprocess.check_output([bin_dir / "ouro-v2", "--version"], text=True).strip()
    print(version, case, flush=True)
    for name in ("ffmpeg", "ffprobe"):
        if case == "stock":
            installed = subprocess.check_output([name, "-version"], text=True).splitlines()[0]
            assert installed.startswith(f"{name} version 6.1."), installed
            print(installed, flush=True)
        else:
            assert not shutil.which(name), f"{name} already installed"
    with li.World("photo", li.Context(bin_dir), stub_ffmpeg=False) as world:
        world.set_agent_setting("desk", False)
        if case == "blocked":
            curl = world.home / ".local/bin/curl"
            curl.write_text("#!/bin/sh\necho 'synthetic download blocked' >&2\nexit 7\n")
            curl.chmod(0o755)
            world.env["PATH"] = str(curl.parent) + os.pathsep + world.env["PATH"]
        world.start()

        def settled():
            _, status = world.control("GET", "/v1/status")
            check = status["senses"].get("photo_setup")
            return check and (check["missing"] is None or check["failure"])

        if not li.wait_until(settled, li.FIRST_START_SECONDS):
            raise li.HarnessError("photo setup did not finish")
        tools = li._doctor(world)["data"]["tools"]
        print(json.dumps(tools), flush=True)
        if case == "blocked":
            assert tools["ok"] is False and tools["fix"]
            assert "synthetic download blocked" in tools["says"] and "iPhone photos" in tools["says"]
            return
        assert tools["ok"] is True and tools["missing"] == []
        program, = (world.home / ".ouro-cli/tools").glob("ffmpeg-*/bin/ffmpeg")
        print(subprocess.check_output([program, "-version"], text=True).splitlines()[0], flush=True)
        check_photo(world, program, "portrait-in-tiles.heic", (700, 1100))
        check_photo(world, program, "four-corners-in-tiles.heic", (100, 160))


if __name__ == "__main__":
    compare(Path(sys.argv[1]).resolve(), sys.argv[2])
