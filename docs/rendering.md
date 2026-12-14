# Selective JavaScript rendering

Skim processes HTML in Rust. If the article is already present, the crawler can discover links and index the page without a browser. If an application serves a thin shell, Skim first looks for content it can read safely without running the application.

Google describes [parsing HTML, rendering and processing the result again](https://developers.google.com/search/docs/crawling-indexing/javascript/javascript-seo-basics). It also describes [filtering resource requests and clearing state between pages](https://developers.google.com/search/docs/crawling-indexing/javascript/fix-search-javascript). SIFT borrows those ideas. It deliberately limits the render queue to selected pages and rejects many resources that a normal browser would load.

## Headless Linux

The worker launches Chromium in headless mode with the GPU disabled. A Linux server needs no desktop session, display server, physical monitor, GPU or remote browser port. The combined deployment uses the Docker Engine and Compose plugin. The host kernel must support unprivileged user namespaces and seccomp for the isolated browser. If these are unavailable, use the native stages. Check the renderer logs for the sandbox verification line after startup.

## Choose a deployment

**Default on Windows and Linux.** Run the native executable or the ordinary Compose file. Both HTML and structured extraction are on. Neither executes site JavaScript. There is no automatic browser download.

**All three stages on Linux containers.** Use a dedicated machine or disposable VM, especially for broad public crawls. From the project root run

```sh
docker compose -f compose.yaml -f compose.render.yaml up -d --build
docker compose -f compose.yaml -f compose.render.yaml ps
docker compose -f compose.yaml -f compose.render.yaml logs --tail 15 renderer
```

Look for a healthy worker and the line `Verified isolated Chromium renderer and seccomp sandbox`. The engine can keep crawling if the browser cannot start. Visit [Index statistics](http://127.0.0.1:8787/) or inspect `/api/stats`. Normal startup contacts the public web. Keep the same Compose project name and data mount to keep using your existing collection. A native Windows executable has no connection to the Linux socket. Windows users can run the entire optional configuration under Linux containers.

To turn rendering back off and keep the database, run

```sh
docker compose -f compose.yaml -f compose.render.yaml down
docker compose up -d
```

**Native Linux engine with a separate worker.** The client uses a Unix socket, so the engine can run outside a container. Supply the absolute path to the isolated worker's socket. The examples below use an existing private IPC mount at `/run/sift-render`. The default Compose named volume does not create this host path.

```sh
sift --dir ./web --render-socket /run/sift-render/worker.sock --render-workers 1
sift --dir ./web crawl --render-socket /run/sift-render/worker.sock --limit 50 https://example.org/
```

Run one command per store at a time. The browser is a separate Linux process with its own isolation requirements. Never run `worker.py` directly under a desktop account, expose the socket to other users, or mount the Docker control socket, secrets, browser profiles, home directory or SIFT data inside the worker.

## Admission and budgets

1. **Initial response.** Rust applies the existing public HTTP(S), DNS pinning, robots, host/IP delays and response-size checks. It extracts text and links. An indexing exclusion takes precedence. A page with at least 240 Unicode characters of extracted body text skips stages two and three.
2. **Structured content.** On shorter pages, parse up to 24 recognized JSON blocks, 256 KiB each and 512 KiB total. The reader follows selected article fields, including JSON-LD graphs, Next.js page properties and Nuxt reference tables. It accepts a few specific whole assignments only when the right side is strict JSON. It limits depth, references and text, skips explicitly restricted fields and does not treat embedded URLs as votes. Longer extracted text can replace the thin body.
3. **Optional rendering.** Remaining thin pages with executable scripts can be rendered when the initial response is UTF-8 HTML up to 512 KiB, with no Content-Disposition header and readable CSP headers. Skim sends the original HTML and publisher CSP to a warm browser over a local socket. It rechecks the returned DOM, combines eligible links, and preserves the most restrictive original and rendered robots directives. A client-side `noindex` can withdraw a page. HTML validators are omitted on script-dependent candidates because data fetched later can change independently.

Automatic mode reserves each origin until processing finishes and immediately returns its native fetch slot when handing off a browser job. Set `SIFT_RENDER_WORKERS=2` in the optional Compose deployment for a second context. The default is one. At most twice that many render jobs are outstanding. The explicit foreground `crawl` command finishes its selected batch before beginning another.

When the queue fills or the browser fails, Skim normally preserves a previously indexed body, drops the temporary HTML and schedules another fetch in roughly 15–19 minutes at the default settings. A matching loading placeholder cannot replace a useful result. Short articles can still change without a browser. Publisher restrictions still apply. Three unproductive renders put the origin on a ten-minute cooldown. This history and the script cache live in memory only. An eligible page becomes searchable through the usual admission, deduplication and ranking pipeline.

| Limit | Policy |
| --- | --- |
| Browser resources | Up to eight same-origin GET requests, each up to 512 KiB after decompression, 2 MiB total |
| Browser requests | JavaScript files and JSON for fetch/XHR only. No redirects, page-supplied headers or credentials |
| Browser time | 11 seconds for a job in the worker, with separate cleanup and IPC deadlines. A stable populated page can finish earlier |
| Output | 512 KiB rendered DOM. Script, style, frame and other inactive subtrees are removed before transfer |
| Script reuse | Up to 8 MiB of script bodies across 128 entries. Explicitly public, fresh responses only, for at most ten minutes. Never cache API data |
| Container | 1 GiB memory, 1.5 CPUs, 128 processes, bounded temporary storage and no published ports |

Sites that depend on third-party CDNs, cross-origin APIs, login state, POST requests, long timers, scrolling, WebAssembly or user interaction may remain incomplete. Pages with long boilerplate can exceed the selection threshold before the real content arrives. Skim does not attempt to solve challenges. The browser stage applies to live HTML, not Common Crawl WET text.

## Safety boundary

Treat every site and the worker's IPC output as untrusted. The shipped deployment combines several independent controls.

- Chromium runs as a non-root user in a separate container with no network interface beyond loopback. The root filesystem is read-only. Docker capabilities are dropped and privilege escalation is disabled. Temporary browser files use memory-backed storage. The only shared volume holds the Unix socket, mounted read-only by SIFT.
- Startup checks for an unprivileged account and a loopback-only network namespace. Before opening the socket, it verifies a real Chromium renderer process with no effective capabilities, no-new-privileges, seccomp filtering and, on supported kernels, an additional filter beyond the container's own.
- Each job creates a fresh context. Browser downloads, extensions, service workers, popups, WebSockets, extra navigations and frames are restricted. Content Security Policy further limits resource use and preserves the publisher's policies. Scripts run with the V8 JIT disabled.
- Rust validates each requested URL independently of the worker. It requires the original origin, the page's robots policy, public DNS results and a pinned network peer. It rejects redirects, attachment responses and unexpected MIME types. Browser output has no administrative interface to the index.
- The worker receives only the target page, its CSP, URL, public crawler identity and approved resource responses. No archive, screenshot or browser profile is retained in the database.

No software sandbox guarantees immunity from a browser or kernel vulnerability. Keep the host, Docker, Playwright and Chromium patched. Rebuild regularly to pick up Debian security updates. On a host that blocks the required Chromium user namespaces, leave the browser off. Never disable Chromium sandboxing or grant privileged container access to work around startup failures.

```sh
docker compose -f compose.yaml -f compose.render.yaml build --pull --no-cache renderer
docker compose -f compose.yaml -f compose.render.yaml up -d renderer
```

See [Playwright's crawler guidance](https://playwright.dev/python/docs/docker), [Chromium's Linux sandbox](https://chromium.googlesource.com/chromium/src/+/main/sandbox/linux/README.md) and [Docker's security overview](https://docs.docker.com/engine/security/). The source and modifications for the seccomp profile are listed in [NOTICE](../renderer/NOTICE).

## Performance

The [0.5 Linux run](https://github.com/Hammurabi/sift/actions/runs/49285707177) used Chromium 156 in a network-isolated container. The release build alternated six rounds of 500 extractions per case, excluding network and database time.

| Synthetic input | Measured result |
| --- | ---: |
| 40 HTML paragraphs and a script tag, native extraction alone | 21,684 pages/s |
| Same HTML, automatic stage selection | 21,826 pages/s |
| Thin shell and Next.js JSON, one article | 56,242 pages/s |
| Inline JS in a warm browser, five fresh contexts | 647.8 ms median per page |

The first two rates were within 1% of one another. The Next.js sample had fewer DOM nodes and represents a different workload. The browser figure includes waiting for the DOM to settle. External resources can add substantial time, especially with per-site delays. These figures measure local processing, not sustained web crawling.

A separate test on that run used a single native fetch slot. The crawler indexed a second site during a render, denied a robots-restricted resource request, made JavaScript-generated text searchable and scheduled a newly generated link. The worker tests exercised same-origin script and JSON loading, downloads, blocked destinations, fresh browser state, CSP and request limits.

To reproduce the extraction test on the current host, use a release build and run

```sh
cargo test --locked --release --lib measure_html_stages -- --ignored --nocapture
```

For the browser checks, the [renderer workflow](../.github/workflows/render.yml) creates a fresh network-isolated worker, uses synthetic HTML and mock resources, and exercises the Rust integration. These checks do not contact third-party sites with a browser. The [runtime counters](api.md) distinguish render outcomes from network jobs and indexed pages.
