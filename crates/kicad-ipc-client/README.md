# kicad-ipc-client

Native synchronous Rust client for the official KiCad IPC API.

## Highlights

- **No-retry REQ0 transport**: Disables NNG's automatic request resend
  (`ResendTime(None)`) and tears down the socket on any transport/protocol
  error so timed-out mutations are never silently replayed.
- **GUI attach & private headless mode**: Attach to a running KiCad editor via
  `KICAD_API_SOCKET` / `KICAD_API_TOKEN` or launch an isolated
  `kicad-cli api-server` subprocess that is automatically cleaned up on drop.
- **Typed & dynamic APIs**: Strongly typed wrappers for documents, items,
  libraries, schematic & board commands, and export jobs, alongside
  `VerifiedCommand` dynamic dispatch validated against the pinned command
  catalog.
- **Exact nanometre geometry**: Lossless integer-nanometre transforms for
  schematic symbol pins and `round()`-accurate footprint moves/rotations across
  all child items.
