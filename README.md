# [Thumbrella](https://thumbrella.dev)

<img src="thumbrella.png" alt="Thumbrella Logo" width="224" height="224" align="right" />

[Thumbrella](https://thumbrella.dev) generates fast, beautiful thumbnails for
online galleries. Supporting 100+ formats: photos, video, documents, websites,
3D, and other media.

Run the server for yourself with one command. The open-source, zero-config 
server comes with all the features and functionality. Then connect with 
[client packages](https://thumbrella.dev/docs/client/) for the browser or any 
of the other supported languages. 

Also check out the [Thumbrella Cloud](https://thumbrella.dev/docs/cloud/) for a
distributed server and caching system. This genuine free tier is built for real
every day projects; get connected in two clicks.

## Quickstart

The easiest way to run the server is from one of the prebuilt release packages.
This can be done through package managers like ``npm`` or ``winget``. The
Docker image from Docker Hub is ready to run out of the box.

```bash
npx @thumbrella/server serve
docker run --rm --name tbr --publish 3114:3114 thumbrella/server
```

The server can be configured through environment variables, like `TBR_PORT=3114`
and `TBR_LOG=full`. Explore the [server documentation](/docs/server/) 
for details on all the features, configurations, and troubleshooting.

## Connect an application

Once a server is running you can connect browsers to it 
[directly from html](https://thumbrella.dev/docs/components/) using the hosted
`tbr.js` with it's custom `<tbr-thumb>` html element.

```html
<script type="module">
  import { tbrSetup } from "https://js.thumbrella.dev/2.0/tbr.js";
  tbrSetup("http://localhost:3114");
</script>

<tbr-thumb src="https://example.com/media/photo.heic"></tbr-thumb>
```

Thumbrella provides [high level client libraries](https://thumbrella.dev/docs/client/)
for **Typescript**, **Python**, and **Rust**. These provide advanced caching, 
streaming, and batched results.

The documentation contains shared information for 
[each of the client libraries](https://thumbrella.dev/docs/client/).
The server can also be comfortably used through 
[direct html](https://thumbrella.dev/docs/http-api/) requests. Each client
library also comes with simple examples to get you started.

* [Javascript examples](https://github.com/thumbrella-dev/clients/tree/main/typescript/examples),
* [Python examples](https://github.com/thumbrella-dev/clients/tree/main/python/examples),
* [Rust examples](https://github.com/thumbrella-dev/clients/tree/main/rust/examples).

## Native local-media uploads

The standalone native server can thumbnail media held by a client without
uploading it in advance. Open a WebSocket to `/upload` and send a JSON text
message:

```json
{"type":"start","size":12345678,"filename":"clip.mp4","mime":"video/mp4","etag":"version-1","modified":1700000000}
```

`size` is required (bytes, including zero). `filename` (or `extension`),
`mime`, `etag` and `modified` are optional. Only the filename extension is
used; paths are never returned or trusted. `modified` accepts an HTTP date
string or Unix seconds/milliseconds. The server replies:

```json
{"type":"ready","url":"http://localhost:3114/upload/<token>/media.mp4","ttl":10}
```

Send that URL as the ordinary `/batch` item's `url` within ten seconds. Use a
stable `key` if multiple temporary upload URLs refer to the same cache identity.
The capability URL can be read without authentication, so do not share it;
the WebSocket itself requires `x-tbr-handshake` when configured. Browsers
that cannot set that header can instead offer a WebSocket subprotocol named
`thumbrella.handshake.<base64url-encoded handshake>`.

The server may send `{"type":"range","id":1,"offset":0,"length":4096}`.
Reply with binary WebSocket messages containing exactly those bytes in order;
several binary messages may make up one range. There is only one outstanding
range per session; it is at most 64 KiB, and the last range is bounded by file
size. A local read failure can be reported as
`{"type":"error","id":1,"message":"file unavailable"}`. The server closes the
socket when the job finishes, expires or fails. Keep it open until then; an
early close can fail rendering. The URL is single-use per thumbnail job, but
multiple HTTP range reads and tier handoffs within that job are allowed.

The broker does not cache media bytes. It supports HTTP `GET`, `HEAD`,
single byte ranges and conditional requests using the optional validators.
This native endpoint is always enabled; Cloudflare integration is separate.

## Development

The Rust project is ready to build with a `cargo build --release`.

Much of Thumbrella's functionality comes from a builtin, static subset of
ffmpeg. This needs to be built ahead of time or referenced by environment
variable. The project provides build time instructions and tooling to do
this for Windows and Linux. Read more details in the 
[build instructions](https://thumbrella.dev/docs/server/#build-yourself).

The server is organized into three tiers of increasing capability:

- `tier1/` — Core data structures and basic format handling. Compiles to WASM
  for Cloudflare Workers deployment. Handles cache, routing, and light decode
  work.
- `tier2/` — Adds formats with native dependencies: video, audio HDR images, SVG
  and TTF/OTF font rendering, and camera raw formats. Links a minimal static
  FFmpeg with no external dependencies. Font thumbnails render an artistic "Tt".
- `tier3/` — The fully functional server. Adds subprocess-based renderers for 3D
  geometry (F3D), USDZ (Blender), office document formats (libreoffice,
  poppler), and others. Available processes are probed at startup and used as
  found.

The [developer documentation](https://thumbrella.dev/docs/development/)
has more details on the architecture, contribution guidelines, and more.

## Cloud

Thumbrella Cloud makes a fully featured Thumbrella server available for
developers to use for free. Register for a free account at
[thumbrella.dev](https://thumbrella.dev/account) with no payment info or
subscriptions.

Even self-hosted users can fall back on Thumbrella Cloud to add support for
complicated file formats and a globally distributed cache for your
application's users. The [cloud documentation](https://thumbrella.dev/docs/cloud/)
has more details on using and configuring Cloud accounts.
