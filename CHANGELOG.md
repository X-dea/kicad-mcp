# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2027-01-01

### Added

- **Protocol and IPC client crates (`kicad-ipc-proto`, `kicad-ipc-client`)**:
  - Compiled KiCad 11+ IPC API protobuf wire types (`kiapi.*`), `prost-reflect`
    descriptor pool, strict protobuf JSON codecs, and a verified command
    catalog.
  - Synchronous no-retry NNG `REQ0` IPC client with KiCad 11+ version gating,
    GUI IPC socket attachment, private headless `kicad-cli api-server` lifecycle
    management, and nanometre-exact geometry transforms.
- **MCP server (`kicad-mcp`)**:
  - Local stdio MCP server with 45 standard tools (and 3 opt-in raw IPC tools
    behind `--allow-raw`) for documents and libraries, schematic capture and
    live ERC, schematic/PCB synchronization, PCB layout, routing, octilinear
    differential pairs, copper zones, keepout rule areas, stackup/layer and
    netclass rules, live DRC, native Rust PCB DFM geometry auditing
    (`pcb_audit_geometry`), and schematic/PCB manufacturing exports (SVG, PNG,
    3D renders, PDF, BOM CSV, netlists, Gerbers, Excellon drill, pick-and-place
    CSV, and 3D STEP).
  - Automatic connection mode by default (attaches to a running KiCad 11+ GUI
    IPC socket or falls back to an isolated headless `kicad-cli api-server`),
    explicit `--headless` / `--socket` / `--kicad-cli` overrides, and
    `--read-only` enforcement.
- **Agent skill and distribution**:
  - KiCad agent skill (`skills/kicad`) with workflow, routing/silkscreen review,
    and fabrication release guides, installable via
    `npx skills add X-dea/kicad-mcp --skill kicad` or `kicad-skill.zip`.
  - Automated GitHub Releases (Linux `x64`/`arm64`, Windows `x64`, macOS `arm64`
    binaries, `kicad-skill.zip`, and `SHA256SUMS.txt`) and npm distribution via
    `@xdea/kicad-mcp` with platform binary packages published through npm
    Trusted Publishing.

[Unreleased]: https://github.com/X-dea/kicad-mcp/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/X-dea/kicad-mcp/releases/tag/v0.1.0
