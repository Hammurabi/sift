"""Black-box checks against the isolated Chromium worker. No external sites."""
import json
import socket
import statistics
import sys
import time


ORIGIN = "https://news.example"
USER_AGENT = "SkimBot/0.5"
MAX_LINE = 4 * 1024 * 1024


def render(path, html, resources=None, csp=()):
    """Play the Rust broker. Any unexpected resource request fails the test."""
    pending = dict(resources or {})
    seen = []
    job = dict(url=ORIGIN + "/news/latest", html=html, csp=csp, user_agent=USER_AGENT)
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(18)
        deadline = time.monotonic() + 30
        while True:
            try:
                sock.connect(path)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.2)

        def send(message):
            sock.sendall(json.dumps(message, ensure_ascii=False).encode() + b"\n")

        send(job)
        with sock.makefile("rb") as src:
            while True:
                line = src.readline(MAX_LINE + 1)
                assert line and len(line) <= MAX_LINE and line.endswith(b"\n"), len(line)
                msg = json.loads(line)
                if msg["type"] == "done":
                    assert len(msg["html"].encode()) <= 512 * 1024
                    return msg["html"], seen
                assert msg["type"] == "get", msg
                assert set(msg) == {"type", "url", "kind"}, "unexpected data in resource request"
                assert msg["url"].startswith(ORIGIN + "/"), msg
                assert len(seen) < 8, "exceeded resource request budget"
                key = (msg["kind"], msg["url"][len(ORIGIN):])
                assert key in pending, ("unexpected request", key)
                seen.append(key)
                send(pending.pop(key))


def app(path):
    script = """
        (async () => {
            const story = await (await fetch('/story')).json();
            const xhr = new XMLHttpRequest();
            xhr.open('GET', '/related');
            xhr.onload = () => {
                const link = document.createElement('a');
                link.setAttribute('href', JSON.parse(xhr.responseText).next);
                link.textContent = story.name;
                const robots = document.createElement('meta');
                robots.name = 'robots';
                robots.content = 'noindex, nofollow';
                document.head.appendChild(robots);
                setTimeout(() => document.querySelector('main').replaceChildren(link), 90);
            };
            xhr.send();
        })();
    """
    resources = {
        ("script", "/app.js"): dict(mime="application/javascript", body=script),
        ("fetch", "/story"): dict(mime="application/json", body='{"name":"الطاقة الشمسية"}'),
        ("xhr", "/related"): dict(mime="application/json", body='{"next":"/article/42"}'),
    }
    out, seen = render(path, '<main>Loading</main><script src="/app.js"></script>', resources)
    assert seen == list(resources), seen
    assert "الطاقة الشمسية" in out and 'href="/article/42"' in out, out
    assert 'name="robots"' in out and 'content="noindex, nofollow"' in out, out


def isolation(path):
    probe = """
        document.querySelector('main').textContent =
            [document.cookie || 'empty', localStorage.getItem('mark') || 'empty'].join('/');
    """
    out, _ = render(path, """<main></main><script>
        document.cookie = "mark=ok; path=/";
        localStorage.setItem("mark", "set");
    """ + probe + "</script>")
    assert ">mark=ok/set<" in out, out
    out, _ = render(path, "<main></main><script>" + probe + "</script>")
    assert ">empty/empty<" in out, out


def restrictions(path):
    # Rejected operations must never reach the resource broker. The one
    # admitted GET receives a denial and must reject the fetch promise.
    out, seen = render(path, """
        <main></main>
        <link rel="stylesheet" href="/theme.css"><img src="/photo">
        <iframe src="/frame"></iframe>
        <script src="https://assets.example/unrelated.js"></script>
        <script>
            fetch('https://assets.example/data').catch(() => {});
            fetch('https://news.example:8443/other-port').catch(() => {});
            fetch('/submit', {method: 'POST', body: 'demo'}).catch(() => {});
            fetch('/account', {headers: {Authorization: 'Bearer example'}}).catch(() => {});
            navigator.serviceWorker?.register('/service-worker.js').catch(() => {});
            const link = document.createElement('a');
            link.download = 'sample.txt';
            link.href = '/download';
            link.click();
            fetch('/denied').then(
                () => document.querySelector('main').textContent = 'unexpected',
                () => document.querySelector('main').textContent = 'blocked'
            );
        </script>
    """, {("fetch", "/denied"): {}})
    assert seen == [("fetch", "/denied")] and ">blocked<" in out, (seen, out)
    out, _ = render(path, """<main>original</main><script>
        document.querySelector('main').textContent = 'overwritten';
    </script>""", csp=["script-src 'none'"])
    assert ">original<" in out, out


def budget(path):
    resources = {("fetch", f"/item/{i}"): dict(mime="application/json", body="{}")
                 for i in range(12)}
    out, seen = render(path, """<main></main><script>
        const tasks = Array.from({length:12}, (_, i) => fetch('/item/' + i));
        Promise.allSettled(tasks).then(items => {
            const total = items.filter(x => x.status === 'fulfilled').length;
            document.querySelector('main').textContent = 'received ' + total;
        });
    </script>""", resources)
    assert len(seen) == 8 and ">received 8<" in out, (seen, out)


def measure(path):
    samples = []
    for i in range(5):
        print(f"Starting render sample {i + 1}/5", flush=True)
        start = time.perf_counter()
        out, _ = render(path, """<main></main><script>
            document.querySelector('main').textContent = navigator.userAgent + ' ' + (6 * 7);
        </script>""")
        samples.append((time.perf_counter() - start) * 1000)
        print(f"Finished render sample {i + 1}/5 in {samples[-1]:.1f} ms", flush=True)
        assert f">{USER_AGENT} 42<" in out, out
    print(f"Warm browser, five fresh contexts, median inline render {statistics.median(samples):.1f} ms")


if __name__ == "__main__":
    for check in (app, isolation, restrictions, budget, measure):
        check(sys.argv[1])
        print(f"Passed {check.__name__}", flush=True)
