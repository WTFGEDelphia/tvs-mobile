#!/usr/bin/env python3
"""Upload export output to Workers KV and delete stale documents.

Env: CF_ACCOUNT_ID, CF_KV_NAMESPACE_ID, CF_API_TOKEN.
Usage: upload.py <out-dir>
Writes docs/<file> with content-hash etag in KV metadata, plus meta.
Deletes docs/* keys not present in out-dir; any failure exits nonzero
(never silently leave stale adult documents behind).
"""
import hashlib
import json
import os
import sys
import urllib.parse
import urllib.request

API = "https://api.cloudflare.com/client/v4"


def call(method, path, body=None, content_type=None):
    req = urllib.request.Request(f"{API}{path}", method=method, data=body)
    req.add_header("Authorization", f"Bearer {os.environ['CF_API_TOKEN']}")
    if content_type:
        req.add_header("Content-Type", content_type)
    with urllib.request.urlopen(req) as resp:
        return json.load(resp)


def main():
    out = sys.argv[1]
    acct = os.environ["CF_ACCOUNT_ID"]
    ns = os.environ["CF_KV_NAMESPACE_ID"]
    base = f"/accounts/{acct}/storage/kv/namespaces/{ns}"

    # Fail before touching KV if meta is missing (binary older than
    # v0.1.6 produces none); otherwise docs upload then crash,
    # leaving stale documents undeleted.
    meta_path = os.path.join(out, "meta.json")
    if not os.path.exists(meta_path):
        sys.exit("meta.json missing: tvs-mobile >= v0.1.6 required")
    files = sorted(f for f in os.listdir(out) if f != "meta.json")
    for name in files:
        data = open(os.path.join(out, name), "rb").read()
        etag = hashlib.sha256(data).hexdigest()
        boundary = "tvs-boundary"
        body = (
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\n".encode()
            + data
            + f"\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n".encode()
            + json.dumps({"etag": etag}).encode()
            + f"\r\n--{boundary}--\r\n".encode()
        )
        call("PUT", f"{base}/values/{urllib.parse.quote(f'docs/{name}', safe='')}", body,
             f"multipart/form-data; boundary={boundary}")
        print(f"uploaded docs/{name}")

    meta = open(os.path.join(out, "meta.json"), "rb").read()
    call("PUT", f"{base}/values/meta", meta, "application/json")
    print("uploaded meta")

    # Delete stale documents (e.g. adult tier turned off).
    keep = {f"docs/{f}" for f in files}
    cursor = ""
    stale = []
    while True:
        q = f"{base}/keys?prefix=docs/&limit=1000" + (f"&cursor={cursor}" if cursor else "")
        page = call("GET", q)
        stale += [k["name"] for k in page["result"] if k["name"] not in keep]
        cursor = page.get("result_info", {}).get("cursor", "")
        if not cursor:
            break
    for key in stale:
        call("DELETE", f"{base}/values/{urllib.parse.quote(key, safe='')}")
        print(f"deleted stale {key}")


if __name__ == "__main__":
    main()
