"""Search YouTube directly, which is much quicker here than going through yt-dlp."""
import json
import re
import subprocess
import threading
import time

URL = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false"
CLIENT = {"clientName": "WEB", "clientVersion": "2.20260101.00.00", "hl": "en"}
SECONDS = {"second": 1, "minute": 60, "hour": 3600, "day": 86400,
           "week": 604800, "month": 2592000, "year": 31536000}


def renderers(node):
    """Find every video in the reply, in the order YouTube lists them."""
    if isinstance(node, dict):
        if "videoRenderer" in node:
            yield node["videoRenderer"]
            return
        node = list(node.values())
    if isinstance(node, list):
        for item in node:
            yield from renderers(item)


def text(node):
    if not node:
        return ""
    return node.get("simpleText") or "".join(r["text"] for r in node.get("runs", []))


def parse(video):
    views = re.sub(r"\D", "", text(video.get("viewCountText")))
    ago = re.search(r"(\d+) (second|minute|hour|day|week|month|year)",
                    text(video.get("publishedTimeText")))
    stamp = time.time() - int(ago[1]) * SECONDS[ago[2]] if ago else 0
    return {"id": video["videoId"], "title": text(video.get("title")),
            "channel": text(video.get("ownerText")),
            "length": text(video.get("lengthText")),
            "views": float(views or 0), "stamp": stamp}


def request(words):
    body = json.dumps({"context": {"client": CLIENT}, "query": words})
    reply = subprocess.run(
        ["curl", "-sf", "--compressed", "--max-time", "8",
         "-H", "Content-Type: application/json", "-d", body, URL],
        capture_output=True, check=True).stdout
    return [parse(v) for v in renderers(json.loads(reply))]


class Job:
    """Behaves enough like a process for the spinner and for cancelling."""
    def __init__(self):
        self.done = False

    def poll(self):
        return 0 if self.done else None

    def terminate(self):
        pass


def direct_search(words, pool, fetch):
    job, found = Job(), []

    def load():
        videos = []
        for _ in range(2):  # one retry if the connection stalls
            try:
                videos = request(words)
                break
            except (OSError, subprocess.CalledProcessError, ValueError, KeyError):
                pass
        for video in videos:
            found.append(video)
            try:
                pool.submit(fetch, video["id"])
            except RuntimeError:  # the results screen was closed
                break
        job.done = True

    threading.Thread(target=load, daemon=True).start()
    return job, found
