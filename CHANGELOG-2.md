# Thumbrella Server 2.x changelog

## Development


## 2.7.0 - 2026/12/29

New process hot pool for faster requests on heavy external tools

- Optional hot pool for prestarted processes like blender and playwright
- Upgrade ffmpeg 9.1 and other dependencies

## 2.6.0 - 2026/12/10

Faster document thumbnails and standard api spec

- Slow tier3 tools (blender, soffice) startup parallel with file download
- Optimize pdf render options
- Add openapi.json spec

## 2.5.1 - 2026/11/25

Update for linux build action

## 2.5.0 - 2026/11/25

Support for ttf and odt fonts

- Font thumbnails

## 2.4.9 - 2026/11/21

Cross platform fixes for build actions

## 2.4.8 - 2026/11/21

More tier2 image formats and direct ffmpeg http access

- Promote more formats to native tier2; flv, vp6, hdr, and others
- Fix streaming with internal HttpBuffer
- External Ffmpeg streams larger media directly over http
- Drop stdin on subprocesses
- Increase 3d render resolution

## 2.4.7 - 2026/11/19

Ongoing performance tuning

- Handoff servers get optimistic warmup call
- Fix local MHTML thumbnails stalling until the browser deadline

## 2.4.6 - 2026/11/18

Build flags and action fixes

## 2.4.5 - 2026/11/18

Tier2 gets more image formats

- Proper avif, av1, and jpeg2000 support in tier2

## 2.4.4 - 2026/11/17

Tuning handoffs and build flags

- Build flags to optimize image operations
- Increase external command probe timeout for 'probe' subcommand
- Dispatch webp, jxl, tga to tier2 from tier3 for faster results
- Handoffs tuned behavior and retry on 503

## 2.4.3 - 2026/11/11

Fixes and tuning for caching and web thumbnails

- Improve caching and metadata for html web thumbnails
- Correct default unit for cache size configuration (use mb, not kb)

## 2.4.2 - 2026/11/10

Quick fix for ffmpeg probing problems

- Fix regression in external ffmpeg probe

## 2.4.1 - 2026/11/10

Startup a few seconds faster by simplifying or skipping probe of external tools

- Minimize and parallel external tool probing at starting (saves 5 seconds)
- Allow TBR_PROBE to predefine external tools and avoid startup probe

## 2.4.0 - 2026/11/09

Full support for office and website thumbnails

- Support for MS Office and other document formats
- Support web urls and html thumbnail rendering
- Docker hub container gets more formats, like pdf, jp2, and more

## 2.3.1 - 2026/11/04

Quick fixes for improved 3d geometry thumbnails

- Fixes for abc and gltf/glb renders

## 2.3.0 - 2026/11/04

More cache control and Blender for some 3d geometry formats

- Support geometry renders through Blender in tier3
- Add support for .abc and .blend geometry files
- User defined 'key' for each requested url
- Return key for each request, optionally generated from url
- Cache value of 'uncached' to disable cache per request

## 2.2.0 - 2026/10/28

Improve slowest image formats and add more tier2 formats

- Pdf/document renders inside page count border to avoid cropping edges
- Jpeg2000 reduces wavelet decoding for faster low resolution results, 5x faster
- Promote to tier2; exr, ddr, xbm, xpm, sgi, pxc
- Add tier2 support for; otb, wbmp, icns
- Improve result properties consistency and data

## 2.1.1 - 2026/10/23

Cache updating and freshness handling

- Update cache expirations on 304 responses
- Default freshness ttl is 5 minutes, even with etag or last modified

## 2.1.0 - 2026/10/22

Cleanup reponse urls so clients can match results to requests

- result urls match the request urls, no longer sanitized
- html requests provide a proper document result with placeholder

## 2.0.1 - 2026/10/14

Fix 2.0 regressions around handoffs and fallback behavior

- Fix handoff logic regressions

## 2.0.0 - 2026/10/12

Support for pinned urls and major version for ffmpeg

- Update ffmpeg 9 and other Rust dependencies
- Add `pin` to results with url path for sharable image link
- Use $TBR_PIN to control pinning lifetime, or disable
- Config envvar paths support envvar and tilde expansion
- Placeholder images served as cachable static media
- Rename $TBR_ALLOW_LOCAL to $TBR_LOCAL
- Enable Tower server concurrency limits
- Packaging information for `cargo binstall`

## Summary of 1.x Changes  2026/07/22 - 2026/10/06

- Fix cache freshness and revalidation on updated responses
- Propagate entries across multiple cache backends
- Internal cache entries better track lifetimes
- Cleanup absolute file path logic for Windows
- Cloud cache fixes ttl values to agree with cloud service
- Update ffmpeg 8.1.3 (on linux), rustls, and other indirect dependencies
- Simplify cache configuration strings
- Add 'service' subcommand to generate service configurations
- External processes drop priveledges and use restrictions
- Compiler flags reduce build by 35% (about 9MB smaller on Linux)
- Support pdf, with or without embedded thumbnails
- Add optional 'pages' property for documents
- Add rendered border estimating page count for documents
- Server cli new 'thumb' mode writes thumbnail file
- Server cli new 'result' subcommand replaces the old 'thumb'
- Different view angle for 3d renders for better "front" representation
- Fix regression for files with wrong extension
- Cleanup the media properties for 3d geometries (now empty)
- Simplify User-Agent to 'thumbrella/major.minor'
- TBR_TIER2 and TBR_TIER3 can override server builtin handling
- TBR_CACHE can set `cloud:` with a connect string to cache to cloud service
- Batch size limited to 12 requests
- Streamed intermediates use proper placeholder
- Ensure ThumbResult `source` sets `cache` for cached lookups  /tier1
- Empty ThumbResult `http_status` uses `null` instead of `0`  /tier1
- Full subprocess output shown when `$TBR_LOG=full`  /tier3
