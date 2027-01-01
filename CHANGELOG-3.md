# Thumbrella Server 3.x changelog

## Development


## 3.0.0 - 2027/01/01

Websocket uploads allow thumbnails from local data

- Uploaded media through /upload urls with websockets
- Remove media `url` from results
- Remove legacy /thumb endpoint alias for /thumb.jpeg
- Use /warm and /check endpoints as descriptive aliases for /health


## Summary of 2.x Changes  2026/10/06 - 2026-12-31

- Office document thumbnails (docx, pages, pptx)
- Html website thumbnails
- Font thumbnails (ttf)
- Improve 3d render quality
- Optimize many formats (avif, jx, webp, and more)
- User defined `key` cachable id for each request
- Add result `pin` for sharable image urls, controlled with $TBR_PIN
- Hot pool of prestarted external processes
- Predefine probed subcommands for cold startup improvement
- Improve result properties consistency and data
- Rename $TBR_ALLOW_LOCAL to $TBR_LOCAL
- Upgrade to ffmpeg 9.1
- Add openapi.json spec
