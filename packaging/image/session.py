"""Integration check for a freshly initialized, disposable Seika server."""
import base64
import concurrent.futures
import hashlib
import hmac
import json
import os
from pathlib import Path
import secrets
import struct
import time
import urllib.error
import urllib.request
import urllib.parse
import uuid

PUBLIC = "http://127.0.0.1:" + os.environ["PUBLIC_PORT"] + "/api/v1/"
ADMIN = "http://127.0.0.1:" + os.environ["ADMIN_PORT"] + "/admin/api/v1/"


def request(path, data=None, token=None, *, base=PUBLIC, method=None, status=200):
    req = urllib.request.Request(base + path, method=method)
    if token:
        req.add_header("Authorization", "Bearer " + token)
    if data is not None:
        req.add_header("Content-Type", "application/json")
        req.data = json.dumps(data).encode()
    try:
        with urllib.request.urlopen(req, timeout=15) as response:
            assert response.status == status
            return json.load(response)
    except urllib.error.HTTPError as error:
        if error.code != status:
            raise RuntimeError(f"{path} expected {status}, got {error.code}") from error


def sign_in(base, username, password, register=False):
    data = {"username": username, "password": password, "gender": "other"}
    challenge = request("auth/register" if register else "auth/login", data, base=base)
    secret = base64.b32decode(challenge["totp_secret"])
    digest = hmac.new(secret, struct.pack(">Q", int(time.time()) // 30), hashlib.sha1).digest()
    code = (struct.unpack_from(">I", digest, digest[-1] & 15)[0] & 0x7fffffff) % 1000000
    return request("auth/totp/verify", {"challenge_token": challenge["challenge_token"],
                                       "code": f"{code:06d}"}, base=base)


version = Path("VERSION").read_text().strip()
assert request("health")["version"] == version
channel = "dev" if "-dev." in version else "stable"
with urllib.request.urlopen(f"http://127.0.0.1:{os.environ['ADMIN_PORT']}/", timeout=15) as page:
    html = page.read().decode()
assert f'data-channel="{channel}"' in html
suffix = " dev" if channel == "dev" else ""
assert f"<title>Seika Admin{suffix}</title>" in html

user = sign_in(PUBLIC, "smoke-" + secrets.token_hex(5), secrets.token_hex(18), True)
root = sign_in(ADMIN, "root", os.environ["SEIKA_ROOT_PASSWORD"])["access_token"]
assert request("overview", token=root, base=ADMIN)["version"] == version
session = request("auth/refresh", {"refresh_token": user["refresh_token"]})
token = session["access_token"]
group = request("chats/group", {"name": "Я" * 80, "governance_mode": "owner"}, token)
path = f"chats/{group['id']}/messages"
key = uuid.UUID(int=(int(time.time() * 1000) << 80) | (7 << 76) | (2 << 62) | secrets.randbits(62))
data = {"client_id": str(key), "body": "[box]" + "secret" * 80 + "[/hide]"}
with concurrent.futures.ThreadPoolExecutor(4) as pool:
    records = list(pool.map(lambda _: request(path, data, token), range(4)))
message = records[0]["id"]
assert all(r["id"] == message for r in records)
assert len(request(path, token=token)) == 1
summary = request("chats", token=token)[0]
assert summary["last_message_preview"] == "Hidden" and summary["last_message_is_mine"]
request(path, {"body": "reply", "reply": message}, token)
assert request(path, token=token)[1]["quote"]["text"] == "Hidden"
assert request(path + "?id=" + message, token=token)[0]["id"] == message
peers = [sign_in(PUBLIC, "voter-" + secrets.token_hex(4), secrets.token_hex(18), True)
         for _ in range(2)]
voting = request("chats/group", {"name": "Voting", "governance_mode": "communist",
                                "member_ids": [p["user"]["id"] for p in peers]}, token)
chat = "chats/" + voting["id"]
vote = request(chat + "/votes", {"kind": "change_privacy", "target_private": False}, token)
request(chat + "/leave", {}, token)
for count, peer in enumerate(peers, 1):
    result = request("votes/" + vote["id"] + "/cast", {"approve": True}, peer["access_token"])
    assert result["yes_votes"] == count and result["total_members"] == 2
    assert result["status"] == ("open" if count == 1 else "passed")
with concurrent.futures.ThreadPoolExecutor(4) as pool:
    direct = list(pool.map(lambda _: request("chats/direct", {"peer_user_id": peers[0]["user"]["id"]},
                                             token), range(4)))
assert len({r["id"] for r in direct}) == 1
direct_id = direct[0]["id"]
request(f"chats/{direct_id}/messages", {"body": "Hello"}, token)
for viewer, mine in [(token, True), (peers[0]["access_token"], False)]:
    assert next(c for c in request("chats", token=viewer) if c["id"] == direct_id)["last_message_is_mine"] is mine
# Only advance as far as the message this viewer has seen.
dm = f"chats/{direct_id}"
viewer = peers[0]["access_token"]
first = request(dm + "/messages", token=viewer)[0]
second = request(dm + "/messages", {"body": "Later"}, token)
read = dm + "/read?through="
assert request(read + first["id"], {}, viewer)["at"] == first["created_at"]
assert request(dm, token=viewer)["unread_count"] == 1
request(read + second["id"], {}, viewer)
assert request(read + first["id"], {}, viewer)["at"] == second["created_at"]
assert request(dm, token=viewer)["unread_count"] == 0
assert request(dm + "/messages?before=" + second["id"], token=viewer) == [first]

bot = request("bots", {"name": "Example", "is_private": False}, token)
webhook = "webhooks/bot/" + bot["id"]
payload = {"title": "Forecast", "client_id": str(key)}
with concurrent.futures.ThreadPoolExecutor(4) as pool:
    repeats = list(pool.map(lambda _: request(webhook, payload, bot["api_token"]), range(4)))
post = repeats[0]
assert all(item == post for item in repeats)
bot_messages = "chats/" + bot["dm_chat_id"] + "/messages"
history = request(bot_messages, token=token)
assert len(history) == 1 and history[0]["created_at"] == post["created_at"]
assert history[0]["priority"] == "normal" and not history[0]["bypass_mute"]
assert "critical_push" not in history[0]
post_path = bot_messages + "/" + post["id"]
request(post_path, {"body": "Changed"}, token, method="PATCH", status=403)
reply = request(bot_messages, {"body": "Thanks", "reply": post["id"]}, token)
request(post_path, token=token, method="DELETE")
receipt = request(webhook, payload, bot["api_token"])
assert receipt == {"id": post["id"], "chat": bot["dm_chat_id"], "removed": True}
remaining = request(bot_messages, token=token)
assert [m["id"] for m in remaining] == [reply["id"]]
assert remaining[0]["reply"] == post["id"] and remaining[0].get("quote") is None
assert not {"priority", "collapse", "bypass_mute", "critical_push"}.intersection(remaining[0])

# A local path is opaque data. Only the bot's own private conversation can receive it.
local = {"sign": "Watch", "url": "file:///mnt/nas/%D0%AF%20%5B12%5D.mkv"}
online = {"sign": "Info", "url": "https://example.org/details"}
with_file = {"title": "Ready", "buttons": [local, online]}
for dest in ({}, {"chat": bot["dm_chat_id"]}):
    sent = request(webhook, {**with_file, **dest}, bot["api_token"])
    assert sent["buttons"] == [local, online]
    assert request(bot_messages + "?id=" + sent["id"], token=token)[0]["buttons"] == sent["buttons"]
other_dm = request("bots/" + bot["id"] + "/open", {}, viewer)
request("chats/" + group["id"] + "/bots", {"bot_id": bot["id"]}, token)
for dest in (other_dm["id"], group["id"]):
    request(webhook, {**with_file, "chat": dest}, bot["api_token"], status=403)
    assert request(webhook, {"title": "Info", "chat": dest, "buttons": [online]},
                   bot["api_token"])["buttons"] == [online]
request(webhook, {"title": "Image", "image_url": local["url"]}, bot["api_token"], status=400)


# A muted or silent post may have no queued push. History should still match its live event.
def bot_post(priority):
    sent = request(webhook, {"title": "Forecast", "priority": priority, "collapse": " weather "},
                   bot["api_token"])
    return bot_messages + "?id=" + sent["id"]


silent = bot_post("silent")
assert request(silent, token=token)[0]["priority"] == "silent"
denied = bot_post("critical")
request("bots/" + bot["id"], {"critical_push": True}, token, method="PATCH")
assert request(denied, token=token)[0]["bypass_mute"] is False
allowed = bot_post("critical")
critical = request(allowed, token=token)[0]
assert critical["priority"] == "critical" and critical["collapse"] == "weather"
assert critical["bypass_mute"] is True and request(bot_messages, token=token)[-1] == critical
request("bots/" + bot["id"], {"critical_push": False}, token, method="PATCH")
assert request(allowed, token=token)[0]["bypass_mute"] is False
request("bots/" + bot["id"], token=root, base=ADMIN, method="DELETE")
assert all(r["id"] != bot["dm_chat_id"] for r in request("chats", token=token))
# An insert between pages must not shift older chats off the list.
pages = request("chats", token=root, base=ADMIN)
latest = request("chats?limit=1", token=root, base=ADMIN)[0]
assert latest == pages[0] and len(pages) >= 2
more = urllib.parse.urlencode({"before": latest["created_at"], "before_id": latest["id"]})
request("chats/group", {"name": "New page", "governance_mode": "owner"}, token)
assert request("chats?" + more, token=root, base=ADMIN) == pages[1:]
assert len(request("chats?q=New%20page", token=root, base=ADMIN)) == 1
owner = peers[1]
lost = request("chats/direct", {"peer_user_id": owner["user"]["id"]}, token)
past = "chats/" + lost["id"]
original = request(past + "/messages", {"body": "Keep me"}, token)
bot = request("bots", {"name": "Owned"}, owner["access_token"])
request("users/" + owner["user"]["id"], token=root, base=ADMIN, method="DELETE")
request("chats", token=owner["access_token"], status=401)
assert request(past, token=token)["peer_deleted"]
assert request(past + "/messages", token=token)[0]["id"] == original["id"]
request(past + "/messages", {"body": "No recipient"}, token, status=410)
request(past + "/call/start", {}, token, status=410)
assert all(r["id"] != bot["dm_chat_id"] for r in request("chats", token=root, base=ADMIN))
target = "users/" + user["user"]["id"]
request(target, token=root, base=ADMIN, method="DELETE", status=400)
request(target, {"new_password": secrets.token_hex(18)}, root, base=ADMIN, method="PATCH")
request("chats", token=token, status=401)
request("auth/refresh", {"refresh_token": session["refresh_token"]}, status=401)
print("Session revocation, retries, quotes and owner protection passed")
