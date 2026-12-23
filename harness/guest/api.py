"""What the test of the unit asks of the daemon's API, signed in with the
password. Prints what the test compares; ends with a status of 1 when
the answer is not the one wanted."""
import http.cookiejar
import json
import sys
import time
import urllib.error
import urllib.request

API = "http://127.0.0.1:8080/api/v1"
opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))


def call(method, path, body=None, raw=None):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    headers = {"Content-Type": "application/json"} if body is not None else {}
    request = urllib.request.Request(API + path, data=data, method=method, headers=headers)
    try:
        with opener.open(request, timeout=10) as answer:
            text = answer.read()
            return answer.status, json.loads(text) if text else None
    except urllib.error.HTTPError as error:
        return error.code, None


def signed_in(password):
    return call("POST", "/login", {"password": password})[0] in (200, 204)


def wait_for(state, seconds=60):
    """The one torrent there is, once it is in `state`."""
    end = time.time() + seconds
    while time.time() < end:
        status, torrents = call("GET", "/torrents")
        if status == 200 and len(torrents) == 1 and torrents[0]["state"] == state and not torrents[0]["error"]:
            return torrents[0]
        time.sleep(0.25)
    sys.exit(f"not {state} in {seconds} s: {call('GET', '/torrents')}")


def main():
    command, password, *rest = sys.argv[1:]
    if command == "guarded":  # nothing without signing in, and not with a wrong password
        ok = call("GET", "/torrents")[0] == 401 and not signed_in("not the password, at any length")
        sys.exit(0 if ok and signed_in(password) and call("GET", "/torrents")[0] == 200 else 1)
    if command == "refused":  # the password is not this one
        sys.exit(1 if signed_in(password) else 0)
    if not signed_in(password):
        sys.exit("the password was not taken")
    if command == "fetch":  # TORRENT PEER: the torrent is added and taken whole from the peer
        status, _ = call("POST", "/torrents", raw=open(rest[0], "rb").read())
        if status not in (200, 201):
            sys.exit(f"adding the torrent: {status}")
        torrent = wait_for("downloading", 20)
        call("POST", f"/torrents/{torrent['id']}/peers", {"peers": [rest[1]]})
        wait_for("seeding")
    elif command == "seeding":  # as after a start: there, whole, without having been asked
        wait_for("seeding", 30)
    elif command == "outside":  # DIRECTORY TORRENT: a directory that is not allowed is refused
        status, _ = call("POST", f"/torrents?download_dir={rest[0]}", raw=open(rest[1], "rb").read())
        sys.exit(0 if 400 <= status < 500 else f"answered {status}")
    else:
        sys.exit(f"unknown command {command}")


main()
