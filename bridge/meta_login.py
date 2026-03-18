#!/usr/bin/env python3
"""One-step Messenger login for mautrix-meta.

Run:  python3 bridge/meta_login.py            (paste when asked)
      python3 bridge/meta_login.py --clipboard  (uses the copied cURL)
- Opens (or reuses) a DM with the Facebook bot.
- Starts the `facebook` cookie flow.
- Asks you to paste cookies (JSON or cURL). Input is hidden.
- Sends it as `!fb <cookies>`, shows the bot's reply, then redacts the
  cookie message so it does not stay in the chat history.
"""
import getpass
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

HS = "http://127.0.0.1:8008"
BOT = "@facebookbot:localhost"
HERE = os.path.dirname(os.path.abspath(__file__))
ROOM_FILE = os.path.join(HERE, "meta", "login_room_id")
SESSION = os.path.expanduser(
    "~/Library/Application Support/iamb/profiles/messenger/session.json"
)

opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class LoginError(Exception):
    def __init__(self, msg, code=None):
        super().__init__(msg)
        self.code = code  # HTTP status, if any


def q(s):
    """Percent-encode a room or event id for a URL path."""
    return urllib.parse.quote(s, safe="")


def token():
    try:
        with open(SESSION) as f:
            return json.load(f)["access_token"]
    except (OSError, ValueError, KeyError):
        raise LoginError(f"no Matrix session at {SESSION}; log in once with iamb (profile 'messenger'), see README")


def api(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(HS + path, data=data, method=method)
    req.add_header("Authorization", "Bearer " + token())
    req.add_header("Content-Type", "application/json")
    try:
        with opener.open(req, timeout=20) as r:
            return json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        raise LoginError(f"{method} {path.split('?')[0]}: HTTP {e.code} {e.read()[:200].decode(errors='replace')}", e.code)
    except urllib.error.URLError as e:
        raise LoginError(f"cannot reach Synapse at {HS} ({e.reason}); start ./aio-messenger first")


def send(room, text):
    txn = uuid.uuid4().hex
    path = f"/_matrix/client/v3/rooms/{q(room)}/send/m.room.message/{txn}"
    return api("PUT", path, {"msgtype": "m.text", "body": text})["event_id"]


def recent(room, limit=4):
    path = f"/_matrix/client/v3/rooms/{q(room)}/messages?dir=b&limit={limit}"
    chunk = api("GET", path)["chunk"]
    return [e for e in reversed(chunk) if e.get("type") == "m.room.message"]


def get_room():
    if os.path.exists(ROOM_FILE):
        with open(ROOM_FILE) as f:
            room = f.read().strip()
        if room:
            try:
                recent(room, 1)  # still joined?
                return room
            except LoginError as e:
                if e.code not in (403, 404):
                    raise
                print("Saved login room is gone; making a new one.")
    room = api(
        "POST",
        "/_matrix/client/v3/createRoom",
        {
            "is_direct": True,
            "preset": "trusted_private_chat",
            "invite": [BOT],
            "name": "Messenger login",
        },
    )["room_id"]
    with open(ROOM_FILE, "w") as f:
        f.write(room)
    time.sleep(4)  # give the bot time to join
    return room


def show_new(room, after_ids):
    time.sleep(4)
    for e in recent(room, 6):
        if e["event_id"] in after_ids:
            continue
        print(f"[{e['sender']}] {e['content'].get('body', '')}\n")


def main():
    room = get_room()
    print("Starting facebook cookie flow...")
    seen = {e["event_id"] for e in recent(room, 6)}
    send(room, "!fb login facebook")
    show_new(room, seen)

    if "--clipboard" in sys.argv:
        # Read the cURL straight from the macOS clipboard (never shown on screen).
        raw = subprocess.run(["pbpaste"], capture_output=True, text=True).stdout.strip()
        print("Using clipboard contents.")
    else:
        print("Paste cookies as JSON or cURL, then press Enter (input hidden):")
        raw = getpass.getpass("> ").strip()
    # Join shell line continuations and newlines into one line.
    raw = raw.replace("\\\n", " ").replace("\r", " ").replace("\n", " ").strip()
    if not raw:
        print("Nothing entered. Cancelled.")
        return

    seen = {e["event_id"] for e in recent(room, 6)}
    event_id = send(room, "!fb " + raw)
    # Remove the cookie message from the room history.
    txn = uuid.uuid4().hex
    api(
        "PUT",
        f"/_matrix/client/v3/rooms/{q(room)}/redact/{q(event_id)}/{txn}",
        {"reason": "login cookies"},
    )
    print("Cookies sent and redacted from chat.")
    show_new(room, seen | {event_id})


if __name__ == "__main__":
    try:
        main()
    except LoginError as e:
        sys.exit(f"meta_login: {e}")
    except KeyboardInterrupt:
        sys.exit(130)
