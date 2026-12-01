#!/usr/bin/env python3
"""Turns reports sent from the app (via Hook0) into GitHub issues.

Rules, in order:
  * Each Hook0 event is filed once (its id is kept in a hidden marker).
  * A crash already open with the same fingerprint gets a comment instead of a new issue.
  * More than 3 issues in a day from one sender: further reports go into that sender's latest
    issue as comments, so nothing is lost and nobody is blocked.
  * Reports that look like spam (empty, link-stuffed, oversized) are not published; their event
    ids are listed in the run summary so a maintainer can look at them in Hook0. Nobody is banned.
  * Mentions are defused, and no IP address or contact detail is ever published.
"""

import base64
import datetime as dt
import hashlib
import json
import os
import re
import subprocess
import sys
import urllib.request

API = "https://app.hook0.com/api/v1"
TOKEN = os.environ.get("HOOK0_READ_TOKEN", "")
APP = os.environ.get("HOOK0_APP_ID", "")
# Events received before this (ISO 8601) are ignored, e.g. setup checks.
SINCE = os.environ.get("HOOK0_SINCE", "")
REPO = os.environ.get("GITHUB_REPOSITORY", "")
DAILY_PER_SENDER = 3


def hook0(path):
    req = urllib.request.Request(API + path, headers={"Authorization": "Bearer " + TOKEN, "Accept": "application/json", "User-Agent": "otodori-report-filer"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


DRY_RUN = os.environ.get("DRY_RUN") == "1"


def gh(*args, stdin=None):
    if DRY_RUN and args[:2] in (("issue", "create"), ("issue", "comment")):
        print("DRY RUN gh", " ".join(args[:4]), "\n", (stdin or "")[:600])
        return "https://github.com/dry/run/issues/0"
    out = subprocess.run(["gh", *args, "--repo", REPO], check=True, capture_output=True, text=True, input=stdin)
    return out.stdout


def summary(line):
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a") as f:
            f.write(line + "\n")
    print(line)


def defuse(text):
    # No pings, no auto-links to other issues, no HTML.
    text = text.replace("@", "@​").replace("<", "&lt;")
    return re.sub(r"#(\d)", "#​\\1", text)


def looks_like_spam(msg, crash):
    if crash:
        return False
    body = msg.strip()
    # An empty message is fine: one-click reports carry only system details.
    if len(re.findall(r"https?://", body)) > 2:
        return True
    if re.search(r"(.)\1{60,}", body):
        return True
    return False


def main():
    if not TOKEN or not APP:
        summary("HOOK0_READ_TOKEN or HOOK0_APP_ID is not set; nothing to do.")
        return
    events = [
        e for e in hook0(f"/events/?application_id={APP}")
        if e.get("event_type_name") == "otodori.report.submitted" and (not SINCE or e["received_at"] >= SINCE)
    ]
    issues = json.loads(gh("issue", "list", "--label", "from-app", "--state", "all", "--limit", "500", "--json", "number,title,body,comments,state,createdAt"))
    seen = set()
    for i in issues:
        texts = [i["body"]] + [c["body"] for c in i.get("comments", [])]
        for t in texts:
            seen.update(re.findall(r"hook0:([0-9a-f-]{36})", t))

    now = dt.datetime.now(dt.timezone.utc)
    held = []
    for e in sorted(events, key=lambda e: e["received_at"]):
        eid = e["event_id"]
        if eid in seen:
            continue
        detail = hook0(f"/events/{eid}?application_id={APP}")
        try:
            p = json.loads(base64.b64decode(detail["payload"]).decode("utf-8"))
        except Exception:
            held.append(eid)
            continue
        if p.get("kind") not in ("report", "crash"):
            continue  # setup checks and the like
        msg = str(p.get("message", ""))[:4000]
        crash = str(p.get("crash", "") or "")[:6000]
        if looks_like_spam(msg, crash):
            held.append(eid)
            continue
        diag = str(p.get("diagnostics", ""))[:2000]
        sender = hashlib.sha256(str(p.get("install_id") or detail.get("ip", "")).encode()).hexdigest()[:10]
        os_name = str(p.get("os", "")).lower()
        fp = ""
        m = re.search(r"panicked at ([^\s]+:\d+:\d+)", crash)
        if m:
            fp = hashlib.sha1((m.group(1) + str(p.get("version"))).encode()).hexdigest()[:10]

        marker = f"<!-- hook0:{eid} sender:{sender} fp:{fp} -->"
        text = defuse(msg).strip() or "_(no description)_"
        body = f"{text}\n\n**Diagnostics**\n```\n{defuse(diag)}\n```\n"
        if crash:
            body += f"\n**Crash**\n```\n{defuse(crash)}\n```\n"
        body += f"\n_Sent from Otodori's Report a problem._\n{marker}\n"

        # Same crash already open: add to it.
        if fp:
            same = [i for i in issues if i["state"] == "OPEN" and f"fp:{fp}" in i["body"]]
            if same:
                gh("issue", "comment", str(same[0]["number"]), "--body-file", "-", stdin="Seen again.\n\n" + body)
                summary(f"- {eid}: added to #{same[0]['number']} (same crash)")
                continue

        # A busy sender: keep their reports together instead of opening more issues.
        recent = [
            i for i in issues
            if f"sender:{sender}" in i["body"]
            and now - dt.datetime.fromisoformat(i["createdAt"].replace("Z", "+00:00")) < dt.timedelta(days=1)
        ]
        if len(recent) >= DAILY_PER_SENDER:
            latest = max(recent, key=lambda i: i["createdAt"])
            gh("issue", "comment", str(latest["number"]), "--body-file", "-", stdin="Another report from the same person.\n\n" + body)
            summary(f"- {eid}: added to #{latest['number']} (same sender)")
            continue

        first = (msg.strip().splitlines() or [""])[0]
        if crash and m:
            title = "Crash at " + m.group(1)
        else:
            title = (first[:70] + ("…" if len(first) > 70 else "")) or f"Problem report ({p.get('os', '?')}, {p.get('version', '?')})"
        labels = ["from-app", "needs-triage", "crash" if crash else "bug"]
        for key, label in (("mac", "os:macos"), ("win", "os:windows"), ("linux", "os:linux")):
            if key in os_name:
                labels.append(label)
        url = gh("issue", "create", "--title", defuse(title), "--body-file", "-", "--label", ",".join(labels), stdin=body).strip()
        issues.append({"number": url.rsplit("/", 1)[-1], "title": title, "body": body, "comments": [], "state": "OPEN", "createdAt": now.isoformat()})
        summary(f"- {eid}: filed {url}")

    if held:
        summary("\nHeld for review (not published; open them in Hook0): " + ", ".join(held))


if __name__ == "__main__":
    try:
        main()
    except Exception as e:  # never leak payloads into a public log
        print(f"error: {type(e).__name__} {getattr(e, 'code', '')}", file=sys.stderr)
        sys.exit(1)
