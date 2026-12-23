"""Private stdin/stdout bridge to the upstream Chrome-impersonating client."""

import json
import sys
from urllib.parse import urlsplit

from curl_cffi import requests


def main():
    payload = json.loads(sys.stdin.buffer.read(128 * 1024))
    url = urlsplit(payload["url"])
    if (url.scheme != "https" or url.hostname != "www.nexusmods.com"
            or url.username or url.password or url.port not in (None, 443)
            or payload["method"] not in ("GET", "POST")):
        raise ValueError("Invalid browser request")
    headers = {
        "Cookie": payload["cookie"],
        "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36",
        "Referer": payload["referer"],
        "Origin": "https://www.nexusmods.com",
        "Accept": "application/json, text/javascript, */*; q=0.01",
        "X-Requested-With": "XMLHttpRequest",
        "Accept-Language": "en-US,en;q=0.9",
    }
    with requests.Session(impersonate="chrome124", verify=True) as session:
        response = session.request(
            payload["method"], payload["url"], headers=headers,
            data=payload.get("form"), allow_redirects=False, timeout=25, stream=True,
        )
        try:
            body = bytearray()
            for chunk in response.iter_content(chunk_size=65536):
                if len(body) + len(chunk) > 4 * 1024 * 1024:
                    raise ValueError("Browser response exceeds size limit")
                body.extend(chunk)
            json.dump({
                "status": response.status_code,
                "location": response.headers.get("location"),
                "text": body.decode("utf-8", errors="replace"),
            }, sys.stdout)
        finally:
            response.close()


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # Exception messages may contain session cookies or signed URLs.
        sys.stderr.write("curl_cffi Chrome request failed\n")
        sys.exit(1)
