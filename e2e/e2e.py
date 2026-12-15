"""End-to-end scenarios: real TheoBot container, real Docker engine, fake Telegram/Kuma."""
import json
import os
import sqlite3
import subprocess
import sys
import time
import urllib.request

TG = "http://127.0.0.1:8081"
SECRET = "e2e-webhook-secret-0123456789abcdef"
DB = "/volume3/docker/theo-bot/data/theobot.sqlite3"
results = []


def sh(*args, check=True):
    r = subprocess.run(args, capture_output=True, text=True)
    if check and r.returncode != 0:
        raise RuntimeError(f"{args}: {r.stderr}")
    return r.stdout.strip()


def tg(path, body=None):
    req = urllib.request.Request(TG + path, data=json.dumps(body).encode() if body is not None else None,
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=10) as r:
        return json.loads(r.read())


def sent():
    return tg("/control/sent")["sent"]


def say(text):
    tg("/control/text", {"text": text})


def press(label):
    return tg("/control/press", {"label": label})


def wait_for(pred, timeout, what):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(1)
    raise AssertionError(f"timeout waiting for {what}")


def new_messages(since):
    return sent()[since:]


def wait_text(since, needle, timeout=120):
    return wait_for(lambda: next((m for m in new_messages(since) if needle in m["text"]), None), timeout, needle)


def version(container):
    return sh("docker", "exec", container, "cat", "/version")


def webhook(container, image, auth=True):
    cid = sh("docker", "inspect", "-f", "{{.Id}}", container)
    digest = "sha256:" + ("%064x" % int(time.time() * 1000))
    payload = {"diun_version": "4.29.0", "hostname": "diun", "status": "update", "provider": "docker",
               "image": image, "digest": digest, "platform": "linux/amd64",
               "metadata": {"ctn_id": cid, "ctn_names": container, "ctn_state": "running",
                            "ctn_command": "sleep 100000"}}
    # Sent from the Diun container over the theo-bot project network, as in production.
    args = ["docker", "exec", "diun", "wget", "-q", "-S", "-O", "-", "--header", "Content-Type: application/json",
            "--post-data", json.dumps(payload)]
    if auth:
        args += ["--header", f"Authorization: Bearer {SECRET}"]
    r = subprocess.run(args + ["http://Theo-Bot:8080/diun"], capture_output=True, text=True)
    return r.stderr


def job_state(project):
    con = sqlite3.connect(f"file:{DB}?mode=ro", uri=True)
    try:
        row = con.execute("SELECT state FROM jobs WHERE project=? ORDER BY rowid DESC LIMIT 1", (project,)).fetchone()
        return row[0] if row else None
    finally:
        con.close()


def check(name, cond, detail=""):
    results.append((name, bool(cond), detail))
    print(("PASS " if cond else "FAIL ") + name + (f" — {detail}" if detail and not cond else ""), flush=True)


def scenario_commands():
    n = len(sent())
    say("/status")
    m = wait_text(n, "Kuma", 20)
    check("/status reads Kuma and volumes", "Homepage" in m["text"] and "SSD app (Vol 3)" in m["text"], m["text"])
    n = len(sent())
    say("app")
    m = wait_text(n, "Container Docker", 20)
    check("/app plain word, protected projects marked",
          "uptime-kuma 🔒" in m["text"] and "theo-bot 🔒" in m["text"] and "homepage" in m["text"], m["text"])
    n = len(sent())
    say("/controlla")
    time.sleep(4)
    check("/controlla stays unknown", len(sent()) == n)


def scenario_auth():
    out = webhook("homepage", "127.0.0.1:5000/homepage:latest", auth=False)
    check("webhook without Bearer is rejected", "401" in out, out)


def scenario_diun_update_and_rollback():
    n = len(sent())
    out = webhook("homepage", "127.0.0.1:5000/homepage:latest")
    check("authenticated webhook accepted", "202" in out, out)
    wait_text(n, "Nuove immagini per homepage", 60)
    time.sleep(15)
    check("no automatic update (former AUTO project)", version("homepage") == "v1")
    n = len(sent())
    press("Aggiorna")
    m = wait_text(n, "homepage: ✅", 180)
    check("update after the owner's button", version("homepage") == "v2", m["text"])
    check("anonymous image volume preserved", sh("docker", "exec", "homepage", "cat", "/cache/s") == "cache-sentinel")
    check("bind data preserved", sh("docker", "exec", "homepage", "cat", "/app/config/s") == "cfg")
    n = len(sent())
    press("Torna indietro")
    m = wait_text(n, "ripristinata", 180)
    check("rollback from the result button", version("homepage") == "v1", m["text"])
    check("image reference unchanged after rollback (Diun continuity)",
          sh("docker", "inspect", "-f", "{{.Config.Image}}", "homepage") == "127.0.0.1:5000/homepage:latest")
    check("anonymous volume preserved after rollback", sh("docker", "exec", "homepage", "cat", "/cache/s") == "cache-sentinel")
    edits = tg("/control/sent")["edits"]
    check("used keyboard removed", len(edits) >= 1)


def scenario_confirm_project():
    n = len(sent())
    webhook("nginx-app", "127.0.0.1:5000/nginx:latest")
    wait_text(n, "Nuove immagini per nginx", 60)
    n = len(sent())
    press("Aggiorna")
    wait_text(n, "Seconda conferma", 30)
    check("critical project needs second confirmation", version("nginx-app") == "v1")
    n = len(sent())
    press("Conferma")
    m = wait_text(n, "nginx: ✅", 180)
    check("critical project updated after confirmation", version("nginx-app") == "v2", m["text"])
    check("named volume data preserved", sh("docker", "exec", "nginx-app", "cat", "/data/s") == "data-sentinel")


def scenario_protected():
    for container, image, project in (("Theo-Bot", os.environ.get("THEOBOT_E2E_IMAGE", "theobot:ci"), "theo-bot"),
                                      ("diun", os.environ.get("THEOBOT_E2E_BASE", "alpine:3.22"), "theo-bot"),
                                      ("nas-bot", os.environ.get("THEOBOT_E2E_BASE", "alpine:3.22"), "uptime-kuma")):
        n = len(sent())
        webhook(container, image)
        m = wait_text(n, f"Nuove immagini per {project}", 60)
        check(f"{container} ({project}) is notification only",
              "fuori da TheoBot" in m["text"] and not m.get("reply_markup"), m["text"])
    n = len(sent())
    say("/aggiorna")
    m = wait_text(n, "Quale progetto", 20)
    labels = [b["text"] for row in (m.get("reply_markup") or {}).get("inline_keyboard", []) for b in row]
    check("protected projects not offered for update",
          "uptime-kuma" not in labels and "theo-bot" not in labels and "homepage" in labels, labels)


def scenario_crash_recovery():
    # Roll homepage back to v1 through /storico, then start a manual update and
    # kill the bot in the middle of it.
    if version("homepage") != "v1":
        n = len(sent())
        say("/storico")
        wait_text(n, "Storico", 20)
        n = len(sent())
        press("⏪ homepage")
        wait_text(n, "ripristinata", 180)
    assert version("homepage") == "v1"
    n = len(sent())
    say("/aggiorna homepage")
    wait_text(n, "Quale progetto", 20)
    press("homepage")
    wait_for(lambda: job_state("homepage") in ("applying", "verifying"), 180, "applying state")
    state = job_state("homepage")
    sh("docker", "kill", "Theo-Bot")
    print(f"     killed Theo-Bot during '{state}'", flush=True)
    time.sleep(2)
    n = len(sent())
    sh("docker", "start", "Theo-Bot")
    m = wait_text(n, "ripristinata", 240)
    check("crash during update: predecessor restored on restart", version("homepage") == "v1", m["text"])
    check("job finished as rolled_back", job_state("homepage") == "rolled_back", job_state("homepage"))


if __name__ == "__main__":
    for name in sys.argv[1:] or ["commands", "auth", "diun_update_and_rollback", "confirm_project",
                                  "protected", "crash_recovery"]:
        try:
            globals()["scenario_" + name]()
        except Exception as e:  # noqa: BLE001
            check(f"scenario {name} completed", False, repr(e))
    failed = [r for r in results if not r[1]]
    print(f"\n{len(results) - len(failed)} passed, {len(failed)} failed")
    sys.exit(1 if failed else 0)
