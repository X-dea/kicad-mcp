# kicad-mcp

Local stdio Model Context Protocol (MCP) server exposing KiCad's official IPC
APIs (schematic, PCB, live ERC/DRC, and exports) and native Rust PCB geometry
auditing.

Use MCP `tools/list` to inspect parameter schemas, defaults, and annotations for
the running server. Browse the source for
[session, document, and library tools](src/server.rs),
[schematic tools](src/server/schematic.rs), and [PCB tools](src/server/pcb.rs).
