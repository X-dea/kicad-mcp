# kicad-mcp

A native Rust **Model Context Protocol (MCP)** server and reusable **KiCad IPC
API** client workspace for AI-assisted schematic capture, PCB layout,
verification, and manufacturing export.

Unlike legacy `pcbnew`/SWIG wrappers or fragile `.kicad_sch` text-patching
scripts, `kicad-mcp` speaks KiCad's official Protocol Buffers IPC API
(`kiapi.*`) over NNG (including live in-memory ERC/DRC tasks and manufacturing
exports), paired with native Rust PCB DFM geometry auditing.

## Requirements

- **KiCad 11+ (including 11.0 RCs)** — KiCad 10 and earlier builds are rejected
  on connect.
- **Building from source** (only when not using a prebuilt GitHub Release
  binary):
  - Rust nightly toolchain (configured via
    [`rust-toolchain.toml`](rust-toolchain.toml)).
  - `cmake` and a C/C++ compiler toolchain to build `nng-sys`.
  - `protoc` is vendored automatically via `protoc-bin-vendored` (or set
    `PROTOC` to use a system binary).

## Install or Build

Download a prebuilt archive from
[GitHub Releases](https://github.com/X-dea/kicad-mcp/releases) (Linux x86-64,
Windows x86-64, macOS Apple silicon and Intel), or build from source:

```bash
cargo build --release --locked -p kicad-mcp
```

The compiled executable is placed at `target/release/kicad-mcp`
(`target\release\kicad-mcp.exe` on Windows).

## MCP Client Configuration

`kicad-mcp` communicates strictly over local stdio (no HTTP/TCP listener) and
starts in **read-only mode** by default.

- Pass `--allow-writes` to permit mutating schematic/PCB tools.
- Pass `--allow-raw` alongside `--allow-writes` for trusted agents that need
  direct protobuf JSON access via `raw_ipc`.

### Headless Mode (Recommended for Autonomous Agents)

Spawns an isolated `kicad-cli api-server` per MCP session and tears it down
automatically on exit.

**macOS / Linux:**

```json
{
  "mcpServers": {
    "kicad": {
      "command": "/path/to/kicad-mcp",
      "args": [
        "--headless",
        "--kicad-cli",
        "/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli",
        "--allow-writes"
      ]
    }
  }
}
```

**Windows (Cursor / Claude Desktop):**

```json
{
  "mcpServers": {
    "kicad": {
      "command": "C:\\path\\to\\kicad-mcp.exe",
      "args": [
        "--headless",
        "--kicad-cli",
        "C:\\Program Files\\KiCad\\11.0\\bin\\kicad-cli.exe",
        "--allow-writes"
      ]
    }
  }
}
```

When `kicad-cli` is on `PATH` or installed in a standard Windows/macOS location,
`--kicad-cli` can be omitted for automatic discovery.

### Attaching to a Running KiCad GUI

Enable the IPC API in KiCad (**Preferences → Plugins → Enable KiCad API**), omit
`--headless`, and pass `--socket ipc:///path/to/api.sock` (or set
`KICAD_API_SOCKET` and `KICAD_API_TOKEN` in the environment).

### Paths and Headless Exports

- Pass document paths directly to `open_document`. Relative document paths
  resolve against the MCP server's working directory; relative export paths
  resolve against the document's KiCad project directory. Both accept absolute
  paths.
- Headless exports read the saved design from disk. PCB exports and schematic
  SVG/PNG/PDF/BOM exports require a saved file with no pending edits; schematic
  netlist exports call `save_document` automatically.

## Optional KiCad Agent Skill

After configuring the MCP server, install [skills/kicad](skills/kicad) as a
directory into your client's skills directory. The skill guides design edits,
read-only reviews, and fabrication checks.

Try “Review this KiCad board for fabrication readiness without changing it.”

## Capabilities

`kicad-mcp` exposes 45 standard tools (plus 3 raw IPC tools when
`--allow-writes --allow-raw` are both enabled). Tools marked **Write** require
`--allow-writes`. Use MCP `tools/list` to inspect the exact parameter schemas,
defaults, and annotations on a running server.

### Session, Documents & Libraries

| Tool              | Access       | Description                                                                                                                                                                      |
| ----------------- | ------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `status`          | Read         | Connect to KiCad, ping it, and report server version, proto commit, permissions, and open document count.                                                                        |
| `open_document`   | Read / Write | Open an existing `.kicad_sch`/`.kicad_pcb` or create a new one in memory (`create: true` requires `--allow-writes`; never overwrites).                                           |
| `list_documents`  | Read         | List open schematic and PCB documents with their session handles.                                                                                                                |
| `save_document`   | Write        | Save an open document to disk.                                                                                                                                                   |
| `revert_document` | Write        | Revert a document to its last saved state on disk, discarding unsaved edits.                                                                                                     |
| `close_document`  | Read / Write | Close an open document and release its handle (requires `--allow-writes` when attached to a GUI).                                                                                |
| `get_items`       | Read         | Read schematic or PCB items as protobuf JSON, filtered by object `types` or exact `ids`.                                                                                         |
| `update_items`    | Write        | Update items by UUID. Edit PCB fields through their parent footprint. Recheck every target after a failed batch.                                                                 |
| `delete_items`    | Write        | Delete explicitly listed item UUIDs after verifying all exist.                                                                                                                   |
| `load_libraries`  | Read         | Load all configured KiCad libraries in headless mode and wait for completion.                                                                                                    |
| `library_search`  | Read         | Search or list symbols, footprints, or design blocks. Supports `exact: true` (`found`/`missing`), `libraries_only: true` (`{nickname: count}`), and `offset`/`limit` pagination. |

### Schematic Capture

| Tool                    | Access | Description                                                                                                      |
| ----------------------- | ------ | ---------------------------------------------------------------------------------------------------------------- |
| `sch_summary`           | Read   | Summarize sheet hierarchy, placed symbols, wire/label/marker counts, and net names.                              |
| `sch_select_sheet`      | Read   | Create a session handle scoped to a specific hierarchical sheet.                                                 |
| `sch_pins`              | Read   | Read placed symbol pins with exact transformed sheet coordinates, electrical types, and orientations.            |
| `sch_netlist`           | Read   | Read computed nets with sheet paths and `sheets[].pins` in `reference.pin` form (`verbose: true` for raw UUIDs). |
| `sch_place_symbols`     | Write  | Batch-place library symbols with optional fields, rotation, and mirroring.                                       |
| `sch_move_symbols`      | Write  | Batch-move, rotate, mirror, or update fields and Reference/Value placement on symbols.                           |
| `sch_remap_symbol_pins` | Write  | Remap pin numbers, names, and electrical types on a placed symbol instance.                                      |
| `sch_add_wires`         | Write  | Add electrical wire segments or polylines atomically.                                                            |
| `sch_add_labels`        | Write  | Add local, global, or hierarchical net labels atomically.                                                        |
| `sch_add_markers`       | Write  | Add wire junction dots and/or no-connect (`X`) markers atomically.                                               |
| `sch_add_texts`         | Write  | Add free text annotations or headings onto the schematic sheet atomically.                                       |
| `sch_erc`               | Read   | Run live in-memory schematic ERC via KiCad IPC and return structured violations.                                 |
| `sch_update_from_pcb`   | Write  | Back-annotate the schematic from an open PCB in the same project.                                                |
| `sch_export`            | Write  | Export schematic as SVG, PNG, PDF, BOM (CSV), XML netlist, or S-expression netlist.                              |

### PCB Layout, Verification & Manufacturing

| Tool                    | Access | Description                                                                                                              |
| ----------------------- | ------ | ------------------------------------------------------------------------------------------------------------------------ |
| `pcb_summary`           | Read   | Summarize layers, stroke-inclusive outline bounds, footprints, nets, and track/via/zone counts.                          |
| `pcb_pads`              | Read   | Read footprint pad numbers, net names, copper layers, and board coordinates in mm.                                       |
| `pcb_design_rules`      | Read   | Read board DRC constraints, enabled layers, stackup summary, project netclasses, and netclass assignments/patterns.      |
| `pcb_set_design_rules`  | Write  | Update DRC minimum constraints, project netclasses, and netclass assignments/patterns.                                   |
| `pcb_set_layers`        | Write  | Configure copper layer count (`2..=32`) and optionally replace enabled non-copper layers.                                |
| `pcb_update_from_sch`   | Write  | Forward-annotate the PCB directly from an open schematic in the same project (preserves extra footprints by default).    |
| `pcb_place_footprints`  | Write  | Batch-place library footprints onto `BL_F_Cu` or `BL_B_Cu` with optional reference, value, and attributes.               |
| `pcb_move_footprints`   | Write  | Batch-move, rotate (transforming child pads/shapes/fields), adjust Reference/Value silkscreen, or update attributes.     |
| `pcb_flip_items`        | Write  | Flip board items (such as footprints) to the opposite side via KiCad `FlipItems`.                                        |
| `pcb_add_tracks`        | Write  | Route copper track segments or mitered polylines atomically.                                                             |
| `pcb_add_diff_pair`     | Write  | Route an edge-coupled differential pair (optional 45° `miter_mm`), optional pad fan-in/fan-out, and length/skew stats.   |
| `pcb_add_vias`          | Write  | Place through-hole copper vias atomically.                                                                               |
| `pcb_add_zone`          | Write  | Add a copper pour zone (rectangle, polygon, or omit geometry for whole-board pour clipped by KiCad) with thermal relief. |
| `pcb_add_keepout`       | Write  | Add a rectangular or polygonal rule area blocking pours, vias, tracks, pads or footprints.                               |
| `pcb_refill_zones`      | Write  | Refill all copper pour zones on the board and wait for completion.                                                       |
| `pcb_add_board_outline` | Write  | Add a rectangular (optional rounded corners) or polygonal outline on `BL_Edge_Cuts`.                                     |
| `pcb_add_texts`         | Write  | Add silkscreen, fabrication, or copper text labels atomically.                                                           |
| `pcb_drc`               | Read   | Run KiCad DRC and report session library load state. Use `unconnected_only` and `net` to inspect unconnected items.      |
| `pcb_audit_geometry`    | Read   | Audit routing, keepouts, mounting holes, planes, and silkscreen. Set `require_routing: true` to require a track or arc.  |
| `pcb_export`            | Write  | Export SVG, 2D PNG, 3D top/bottom PNG renders, Gerbers, Excellon drill, pick-and-place CSV, or 3D STEP.                  |

### Raw IPC Escape Hatch (`--allow-writes --allow-raw`)

Registered only when both `--allow-writes` and `--allow-raw` are passed.

| Tool           | Access | Description                                                                             |
| -------------- | ------ | --------------------------------------------------------------------------------------- |
| `api_messages` | Read   | Discover pinned KiCad protobuf message and verified IPC command names.                  |
| `api_schema`   | Read   | Inspect a protobuf message's exact fields, enums, oneofs, and verified `response_type`. |
| `raw_ipc`      | Write  | Invoke any verified KiCad IPC command directly using strict protobuf JSON.              |

## Using as a Rust Library

The IPC client and protocol layers have no MCP or async runtime dependencies and
can be used independently:

- [`kicad-ipc-client`](crates/kicad-ipc-client) — synchronous KiCad IPC client,
  headless server manager, and nanometre geometry helpers.
- [`kicad-ipc-proto`](crates/kicad-ipc-proto) — compiled `kiapi::*` protobuf
  types, reflection descriptor pool, and command catalog.

Generate API documentation locally with
`cargo doc --workspace --no-deps --open`.

## Development

See [AGENTS.md](AGENTS.md#architecture-and-dependencies) for the workspace
architecture, repository conventions, and live KiCad test instructions. The
[CI workflow](.github/workflows/ci.yml) defines verification commands and
platform coverage.

## Licensing

- Original Rust source code in this repository is licensed under the
  [GNU Lesser General Public License v3.0 or later](LICENSE)
  (`LGPL-3.0-or-later`), which incorporates the terms of the
  [GNU General Public License v3.0](crates/kicad-ipc-proto/proto/LICENSE.GPLv3).
- `crates/kicad-ipc-proto/proto/` bundles upstream KiCad IPC API `.proto`
  definitions, which retain their upstream licenses (`GPL-3.0-or-later`, with
  selected MIT-licensed library and variant protos).
- Redistributed binaries and crates linking `kicad-ipc-proto` include both
  license texts as `LICENSE` and `LICENSE.GPLv3`.
