#!/usr/bin/env python3
"""Minimal Messenger terminal client on top of the local Synapse (mautrix-meta bridge).

Keys: up/down pick chat, Enter focus input, Enter send, o open image, s save image, r refresh, q quit.
"""
import json, os, subprocess, time, urllib.parse, urllib.request, uuid
from pathlib import Path

from textual import on, work
from textual.app import App, ComposeResult
from textual.containers import Horizontal
from textual.widgets import Footer, Header, Input, ListItem, ListView, Label, RichLog

HS = "http://127.0.0.1:8008"
SESSION = Path.home() / "Library/Application Support/iamb/profiles/messenger/session.json"
DOWNLOADS = Path.home() / "Downloads/messenger"
ME = "@me:localhost"


def load_token() -> str:
    return json.loads(SESSION.read_text())["access_token"]


TOKEN = load_token()


def api(method: str, path: str, body=None, raw=False):
    req = urllib.request.Request(HS + path, method=method)
    req.add_header("Authorization", f"Bearer {TOKEN}")
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req, data=data, timeout=60) as r:
        content = r.read()
        return content if raw else json.loads(content or b"{}")


def room_name(room_id: str) -> str:
    try:
        return api("GET", f"/_matrix/client/v3/rooms/{urllib.parse.quote(room_id)}/state/m.room.name").get("name") or room_id
    except Exception:
        return room_id


def sender_label(sender: str) -> str:
    if sender == ME:
        return "me"
    return sender.split(":")[0].lstrip("@").replace("facebook_", "fb ")


class MessengerTUI(App):
    CSS = """
    Screen { background: #1e1e2e; }
    #chats { width: 28; border: round #585b70; border-title-color: #cdd6f4; padding: 0 1; }
    #chats > ListItem { color: #bac2de; }
    #chats > ListItem.-highlight { background: #313244; color: #cdd6f4; text-style: bold; }
    #right { width: 1fr; }
    #log { height: 1fr; border: round #585b70; border-title-color: #cdd6f4; padding: 0 1; background: #1e1e2e; }
    #input { border: round #89b4fa; margin: 0 0 0 0; }
    Footer { background: #181825; color: #6c7086; }
    """
    BINDINGS = [("q", "quit", "Quit"), ("r", "reload", "Refresh"),
                ("o", "open_img", "Open image"), ("s", "save_img", "Save image")]

    def __init__(self):
        super().__init__()
        self.rooms: dict[str, str] = {}
        self.current: str | None = None
        self.last_events: list[dict] = []
        self.since: str | None = None

    def compose(self) -> ComposeResult:
        with Horizontal():
            yield ListView(id="chats")
            with self._right():
                yield RichLog(id="log", wrap=True, markup=False, highlight=False)
                yield Input(placeholder="Message…  (Enter to send)", id="input")
        yield Footer()

    def _right(self):
        from textual.containers import Vertical
        return Vertical(id="right")

    def on_mount(self):
        self.title = "Messenger"
        self.query_one("#chats").border_title = "Chats"
        self.query_one("#log").border_title = "Messages"
        self.load_rooms()
        self.poll()

    @work(thread=True)
    def load_rooms(self):
        ids = api("GET", "/_matrix/client/v3/joined_rooms")["joined_rooms"]
        rooms = {rid: room_name(rid) for rid in ids}
        self.call_from_thread(self._set_rooms, rooms)

    def _set_rooms(self, rooms):
        self.rooms = dict(sorted(rooms.items(), key=lambda kv: kv[1].lower()))
        lv = self.query_one("#chats", ListView)
        lv.clear()
        for rid, name in self.rooms.items():
            lv.append(ListItem(Label(name), name=rid))

    @on(ListView.Selected, "#chats")
    def pick(self, event: ListView.Selected):
        self.current = event.item.name
        self.show_room(self.current)

    @work(thread=True)
    def show_room(self, room_id: str):
        q = urllib.parse.quote(room_id)
        data = api("GET", f"/_matrix/client/v3/rooms/{q}/messages?dir=b&limit=60")
        events = [e for e in reversed(data.get("chunk", [])) if e.get("type") == "m.room.message"]
        self.last_events = events
        self.call_from_thread(self._render, events)

    def _render(self, events):
        from rich.text import Text
        log = self.query_one("#log", RichLog)
        log.clear()
        palette = ["#f38ba8", "#a6e3a1", "#f9e2af", "#fab387", "#cba6f7", "#94e2d5", "#89dceb"]
        last_day = None
        for i, e in enumerate(events):
            c = e.get("content", {})
            sender = e.get("sender", "")
            who = sender_label(sender)
            when = time.localtime(e.get("origin_server_ts", 0) / 1000)
            day = time.strftime("%A %d %b", when)
            if day != last_day:
                log.write(Text(f"── {day} ──", style="#6c7086", justify="center"))
                last_day = day
            is_me = sender == ME
            color = "#89b4fa" if is_me else palette[sum(map(ord, sender)) % len(palette)]
            kind = c.get("msgtype")
            if kind == "m.image":
                body = Text(f"🖼  {c.get('body', 'image')}  · o open · s save", style="italic #f9e2af")
            elif kind in ("m.file", "m.video", "m.audio"):
                body = Text(f"📎 {c.get('body', kind)}  · s save", style="italic #f9e2af")
            else:
                body = Text(c.get("body", ""), style="#cdd6f4")
            line = Text.assemble(
                (time.strftime("%H:%M ", when), "#6c7086"),
                (who + "  ", f"bold {color}"),
            )
            line.append(body)
            if is_me:
                line.justify = "right"
            log.write(line)

    @on(Input.Submitted, "#input")
    def send(self, event: Input.Submitted):
        text = event.value.strip()
        if not text or not self.current:
            return
        event.input.value = ""
        self.send_message(self.current, text)

    @work(thread=True)
    def send_message(self, room_id: str, text: str):
        q = urllib.parse.quote(room_id)
        api("PUT", f"/_matrix/client/v3/rooms/{q}/send/m.room.message/{uuid.uuid4().hex}",
            {"msgtype": "m.text", "body": text})
        self.call_from_thread(self.show_room, room_id)

    @work(thread=True)
    def poll(self):
        """Long-poll /sync; refresh the open room when something new arrives."""
        while self.is_running:
            try:
                params = {"timeout": "10000"}
                if self.since:
                    params["since"] = self.since
                else:
                    params["filter"] = json.dumps({"room": {"timeline": {"limit": 1}}})
                data = api("GET", "/_matrix/client/v3/sync?" + urllib.parse.urlencode(params))
                first = self.since is None
                self.since = data.get("next_batch")
                if not first and self.current and data.get("rooms", {}).get("join", {}).get(self.current, {}).get("timeline", {}).get("events"):
                    self.call_from_thread(self.show_room, self.current)
            except Exception:
                time.sleep(5)

    def action_reload(self):
        if self.current:
            self.show_room(self.current)

    def _media_event(self):
        imgs = [e for e in self.last_events if e.get("content", {}).get("msgtype") in ("m.image", "m.file", "m.video", "m.audio")]
        return imgs[-1] if imgs else None

    @work(thread=True)
    def _fetch(self, event, then_open: bool):
        url = event["content"].get("url", "")
        if not url.startswith("mxc://"):
            return
        server, mid = url[6:].split("/", 1)
        data = api("GET", f"/_matrix/media/v3/download/{server}/{mid}", raw=True)
        DOWNLOADS.mkdir(parents=True, exist_ok=True)
        name = event["content"].get("body") or f"{mid}.bin"
        path = DOWNLOADS / name
        path.write_bytes(data)
        if then_open:
            subprocess.run(["open", str(path)])
        self.call_from_thread(self.notify, f"Saved {path}")

    def action_open_img(self):
        ev = self._media_event()
        if ev:
            self._fetch(ev, True)
        else:
            self.notify("No image in this chat")

    def action_save_img(self):
        ev = self._media_event()
        if ev:
            self._fetch(ev, False)
        else:
            self.notify("No media in this chat")


if __name__ == "__main__":
    MessengerTUI().run()
