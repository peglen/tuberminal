import random
import subprocess
from pathlib import Path

HISTORY = Path.home() / ".local" / "state" / "tuberminal" / "history"


def watched():
    try:
        return HISTORY.read_text().split()
    except OSError:
        return []


def remember(video_id):
    ids = [i for i in watched() if i != video_id] + [video_id]
    HISTORY.parent.mkdir(parents=True, exist_ok=True)
    HISTORY.write_text("\n".join(ids[-200:]))


def source(words):
    """Tell yt-dlp what to list: a search, or a mix from your history."""
    if words != ":random":
        return [f"ytsearch30:{words}"]
    ids = watched()
    if not ids:
        return ["ytsearch20:popular videos"]
    seed = random.choice(ids[-30:])
    return ["--playlist-start", "2", "--playlist-end", "31",
            f"https://www.youtube.com/watch?v={seed}&list=RD{seed}"]


def run_command(command, video):
    if command in (":q", ":quit"):
        raise KeyboardInterrupt
    if not video:
        return
    url = f"https://www.youtube.com/watch?v={video['id']}"
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    if command == ":yank":
        subprocess.run(["xclip", "-selection", "clipboard"], input=url, text=True)
    elif command == ":open":
        subprocess.Popen(["xdg-open", url], start_new_session=True, **quiet)
    elif command == ":audio":
        subprocess.Popen(["mpv", "--no-video", "--force-window=yes", url],
                         stdin=subprocess.DEVNULL, start_new_session=True, **quiet)
