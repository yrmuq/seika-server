"""Integration check for a freshly initialized, disposable Seika server."""
import base64
import concurrent.futures
import hashlib
import hmac
import json
import os
import secrets
import struct
import time
import urllib.error
import urllib.request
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


user = sign_in(PUBLIC, "smoke-" + secrets.token_hex(5), secrets.token_hex(18), True)
root = sign_in(ADMIN, "root", os.environ["SEIKA_ROOT_PASSWORD"])["access_token"]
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
assert request("chats", token=token)[0]["last_message_preview"] == "Hidden"
request(path, {"body": "reply", "reply": message}, token)
assert request(path, token=token)[1]["quote"]["text"] == "Hidden"
assert request(path + "?id=" + message, token=token)[0]["id"] == message
target = "users/" + user["user"]["id"]
request(target, token=root, base=ADMIN, method="DELETE", status=400)
request(target, {"new_password": secrets.token_hex(18)}, root, base=ADMIN, method="PATCH")
request("chats", token=token, status=401)
request("auth/refresh", {"refresh_token": session["refresh_token"]}, status=401)
print("Session revocation, retries, quotes and owner protection passed")
