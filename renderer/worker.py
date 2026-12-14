"""Offline Chromium renderer. One JSON-lines exchange per Unix connection.

The crawler owns every network request. The browser receives synthetic
responses only, inside a separate network namespace without an uplink.
"""
import asyncio
from contextlib import suppress
import json
import os
from pathlib import Path
import socket
import sys
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit

from playwright.async_api import async_playwright


SOCKET = Path("/run/sift-render/worker.sock")
MAX_LINE = 4 * 1024 * 1024
MAX_HTML = 512 * 1024
MAX_REQUESTS = 8
SLOTS = 2
POLICY = (
    "default-src 'none'; script-src 'self' 'unsafe-inline'; "
    "style-src 'unsafe-inline'; connect-src 'self'; base-uri 'self'; "
    "form-action 'none'; frame-src 'none'; worker-src 'none'; "
    "sandbox allow-scripts allow-same-origin"
)
HEADERS = {"cache-control": "no-store", "referrer-policy": "no-referrer",
           "x-content-type-options": "nosniff"}


async def receive(reader):
    line = await reader.readline()
    if not line.endswith(b"\n") or len(line) > MAX_LINE:
        raise ValueError("incomplete or oversized message")
    return json.loads(line.decode("utf-8"))


async def send(writer, message):
    line = json.dumps(message, ensure_ascii=False, separators=(",", ":")).encode() + b"\n"
    if len(line) > MAX_LINE:
        raise ValueError("oversized message")
    writer.write(line)
    await writer.drain()


def origin(url):
    if len(url) > 2048 or not url.isascii() or "\\" in url or any(ord(c) < 33 for c in url):
        raise ValueError("invalid URL")
    u = urlsplit(url)
    if (u.scheme not in ("https", "http") or not u.hostname or u.username is not None
            or u.port not in (None, 443 if u.scheme == "https" else 80)):
        raise ValueError("invalid origin")
    return u.scheme, u.hostname


class Broker:
    """Allow a single initial document, then a small number of anonymous GETs."""

    def __init__(self, job, reader, writer, deadline):
        self.url = job["url"]
        self.origin = origin(self.url)
        self.html = job["html"]
        if len(self.html.encode()) > MAX_HTML:
            raise ValueError("oversized input")
        policies = job["csp"]
        if (not isinstance(policies, list) or
                any(not p.isascii() or "\r" in p or "\n" in p for p in policies)):
            raise ValueError("invalid CSP")
        # Multiple policies intersect. A publisher's restrictions still apply.
        self.policy = ", ".join([POLICY, *policies])
        self.reader, self.writer = reader, writer
        self.deadline = deadline
        self.lock = asyncio.Lock()
        self.requests = self.pending = 0
        self.loaded = self.closed = False

    async def dispatch(self, route):
        """An exception, denial or unrecognized destination always aborts."""
        self.pending += 1
        try:
            async with asyncio.timeout_at(self.deadline):
                if not self.closed and await self.fulfill(route):
                    return
        except Exception:
            pass
        finally:
            self.pending -= 1
        with suppress(Exception):
            await route.abort("blockedbyclient")

    async def fulfill(self, route):
        req = route.request
        if (req.method != "GET" or req.redirected_from or req.frame != self.page.main_frame
                or origin(req.url) != self.origin):
            return False
        kind = req.resource_type
        if not self.loaded:
            if req.url != self.url or kind != "document" or not req.is_navigation_request():
                return False
            self.loaded = True
            await route.fulfill(body=self.html, content_type="text/html; charset=utf-8",
                                headers={**HEADERS, "content-security-policy": self.policy})
            return True
        if (kind not in ("script", "xhr", "fetch") or req.is_navigation_request()
                or self.requests >= MAX_REQUESTS):
            return False
        self.requests += 1
        if {"authorization", "proxy-authorization", "cookie"} & (await req.all_headers()).keys():
            return False

        # Keep the wire protocol strictly alternating. Never forward browser
        # headers, credentials, POST data or a page-selected response type.
        async with self.lock:
            if self.closed:
                return False
            await send(self.writer, {"type": "get", "url": req.url, "kind": kind})
            result = await receive(self.reader)
        mime = result.get("mime", "")
        if kind == "script":
            if mime not in ("application/javascript", "text/javascript"):
                return False
        elif mime != "application/json" and not (
            mime.startswith("application/") and mime.endswith("+json")
            and mime[12:-5].replace("-", "").replace(".", "").isalnum()
        ):
            return False
        await route.fulfill(body=result["body"], content_type=mime + "; charset=utf-8", headers=HEADERS)
        return True


# Run these fixed expressions in a separate JS world so site code cannot
# replace document APIs used to read the DOM. Never interpolate page data.
PROBE = """(() => {
    const s = (document.querySelector('main') || document.body)?.innerText.trim() || '';
    return [s.length, s.slice(-48), document.links.length];
})()"""
SNAPSHOT = """(() => {
    if (document.getElementsByTagName('*').length > 45000) return null;
    const root = document.documentElement.cloneNode(true);
    root.querySelectorAll('script,style,template,iframe,noscript,svg,canvas').forEach(n => n.remove());
    const html = root.outerHTML;
    return html.length <= 524288 ? html : null;
})()"""


async def snapshot(page, broker):
    session = await page.context.new_cdp_session(page)
    frame = (await session.send("Page.getFrameTree"))["frameTree"]["frame"]
    world = await session.send("Page.createIsolatedWorld", {"frameId": frame["id"]})

    async def read(expression):
        result = await session.send("Runtime.evaluate", {
            "expression": expression, "contextId": world["executionContextId"],
            "returnByValue": True, "timeout": 500,
        })
        return result["result"]["value"]

    clock = asyncio.get_running_loop().time
    start = since = clock()
    last = None
    while True:
        sample = await read(PROBE)
        t = clock()
        if broker.pending or sample != last:
            last, since = sample, t
        # Real content can finish quickly. Give empty app shells extra time
        # for delayed requests. Animations must not hold a worker forever.
        if not broker.pending and (t - since >= (0.32 if sample[0] >= 12 else 1.2)
                                   or t - start >= 2.5):
            break
        await asyncio.sleep(0.09)
    broker.closed = True
    html = await read(SNAPSHOT)
    if not html or len(html.encode()) > MAX_HTML or origin(page.url) != broker.origin:
        raise ValueError("invalid snapshot")
    return html


async def render(context, broker):
    async def reject_socket(ws):
        await ws.close()

    async def reject_popup(popup):
        with suppress(Exception):
            await popup.close()

    await context.grant_permissions([])
    await context.route_web_socket("**/*", reject_socket)
    await context.route("**/*", broker.dispatch)
    broker.page = await context.new_page()
    context.on("page", reject_popup)
    await broker.page.goto(broker.url, wait_until="domcontentloaded")
    if not broker.loaded:
        raise ValueError("missing document")
    return await snapshot(broker.page, broker)


async def serve(browser):
    active = 0
    broken = asyncio.Event()
    browser.on("disconnected", lambda *_: broken.set())

    async def accept(reader, writer):
        nonlocal active
        context = broker = None
        reply = {"type": "error"}
        active += 1
        try:
            if active <= SLOTS:
                deadline = asyncio.get_running_loop().time() + 11
                async with asyncio.timeout_at(deadline):
                    job = await receive(reader)
                    broker = Broker(job, reader, writer, deadline)
                    context = await browser.new_context(
                        user_agent=job["user_agent"], accept_downloads=False,
                        service_workers="block", bypass_csp=False,
                    )
                    reply = {"type": "done", "html": await render(context, broker)}
        except Exception:
            # A rejected page or a timeout must not leak its data to logs.
            pass
        finally:
            if broker:
                broker.closed = True
            if context:
                try:
                    async with asyncio.timeout(1):
                        await context.close()
                except Exception:
                    broken.set()
            active -= 1
            with suppress(Exception):
                async with asyncio.timeout(0.5):
                    await send(writer, reply)
            writer.close()

    # Only the dedicated IPC directory is shared with the crawler. Its users
    # can have different UIDs. No HTTP, debugging port or TCP listener.
    server = await asyncio.start_unix_server(accept, path=SOCKET, limit=MAX_LINE, backlog=8)
    SOCKET.chmod(0o666)
    async with server:
        await broken.wait()
    raise RuntimeError("unhealthy browser, restart the isolated worker")


def process_status(path):
    return {name: value.strip() for name, value in
            (line.split(":", 1) for line in (path / "status").read_text().splitlines())}


async def verify_sandbox(browser):
    """Require an actual, separately filtered renderer before exposing IPC."""
    context = await browser.new_context(accept_downloads=False, service_workers="block")
    page = await context.new_page()
    await page.set_content("<main>offline</main>")
    if await page.evaluate("document.querySelector('main').textContent") != "offline":
        raise RuntimeError("Chromium startup check failed")
    session = await browser.new_browser_cdp_session()
    info = await session.send("SystemInfo.getProcessInfo")
    worker = process_status(Path("/proc/self"))
    forbidden = {
        b"--no-sandbox", b"--disable-seccomp-filter-sandbox", b"--disable-namespace-sandbox",
        b"--disable-setuid-sandbox", b"--disable-web-security", b"--single-process",
        b"--disable-site-isolation-trials", b"--remote-debugging-port",
    }
    verified = 0
    # CDP enumerates this browser's children. Never scan the host process list.
    for proc in info["processInfo"]:
        if proc["type"].lower() != "renderer":
            continue
        path = Path("/proc") / str(int(proc["id"]))
        try:
            status = process_status(path)
            if int(status["Uid"].split()[0]) != os.getuid():
                raise RuntimeError("unexpected renderer owner")
            args = (path / "cmdline").read_bytes().replace(b"\0", b" ").split()
        except FileNotFoundError:
            continue  # a spare renderer can exit during the check
        if (b"--type=renderer" not in args or any(a.split(b"=", 1)[0] in forbidden for a in args)
                or status["Seccomp"] != "2" or status["NoNewPrivs"] != "1"
                or int(status["CapEff"], 16) != 0):
            raise RuntimeError("unsafe Chromium renderer")
        # A container-wide seccomp policy alone must not pass the check.
        if ("Seccomp_filters" in worker
                and int(status["Seccomp_filters"]) <= int(worker["Seccomp_filters"])):
            raise RuntimeError("no additional Chromium renderer filter")
        verified += 1
    if not verified:
        raise RuntimeError("no verifiable Chromium renderer")
    await session.detach()
    await context.close()
    print("Verified isolated Chromium renderer and seccomp sandbox", flush=True)


async def main():
    if sys.platform != "linux" or not os.getuid() or not os.geteuid():
        raise RuntimeError("requires an unprivileged Linux user")
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise RuntimeError("requires a private network namespace with loopback only")
    os.umask(0o077)
    for key in ("DEBUG", "PWDEBUG", "NODE_DEBUG", "NODE_OPTIONS", "PW_TEST_CONNECT_WS_ENDPOINT"):
        os.environ.pop(key, None)
    with TemporaryDirectory(dir="/tmp") as home:
        async with async_playwright() as playwright:
            browser = await playwright.chromium.launch(
                executable_path="/usr/bin/chromium", headless=True, chromium_sandbox=True,
                env={"HOME": home, "TMPDIR": "/tmp", "LANG": "C.UTF-8", "PATH": "/usr/bin:/bin"},
                # Playwright's test defaults relax some browser safeguards.
                ignore_default_args=[
                    "--disable-popup-blocking", "--disable-ipc-flooding-protection",
                    "--disable-hang-monitor", "--enable-unsafe-swiftshader",
                    "--unsafely-disable-devtools-self-xss-warnings",
                ],
                args=["--disable-extensions", "--disable-background-networking",
                      "--disable-notifications", "--disable-webgl", "--disable-gpu",
                      "--site-per-process", "--js-flags=--jitless",
                      "--host-resolver-rules=MAP * ~NOTFOUND"],
            )
            async with asyncio.timeout(10):
                await verify_sandbox(browser)
            await serve(browser)


if __name__ == "__main__":
    asyncio.run(main())
