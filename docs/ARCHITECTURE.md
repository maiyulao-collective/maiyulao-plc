# maiyulao-plc Architecture

`maiyulao-plc` is a headless, AI-native PLC core engine written in safe Rust (`AGPL-3.0-only`).

## Data Flow

```text
Inputs:
  PLCopen TC6 XML (.xml)   ──┐
  Rockwell L5X (.L5X)      ──┼──▶ plc-io ──▶ plc-ir (Project + ConversionWarning[])
  Structured Text (.st)    ──┤                      │
  TwinCAT (.TcPOU/.TcGVL)  ──┤                      ├──▶ plc-render (SVG + PNG + layout.json + canonical text)
  Canonical JSON (.json)   ──┘                      ├──▶ plc-lint   (PLC001-007 + call graph + rung diff)
                                                    ├──▶ plc-sim    (bool LD eval + IronPLC CLI adapter)
                                                    └──▶ plc-io     (PLCopen TC6 XML / IR JSON export)
```

All capabilities are exposed through a single binary (`maiyulao-plc`) with:
- Deterministic CLI subcommands (`inspect`, `convert`, `render`, `lint`, `diff`, `sim-probe`, `mcp`)
- Official `rmcp` (v3.17+) stdio MCP server sharing the exact same Rust core types.

## Key Design Decisions

1. **Neutral IR hub**: Avoids N×M vendor converters. Every vendor feature that cannot be represented losslessly emits an explicit `ConversionWarning`.
2. **Dual-layout rendering**:
   - **LD (Ladder Diagram)** uses deterministic power-rail grid placement (series/parallel trees) so rails stay aligned and readable.
   - **FBD / SFC / Call Graphs** use `petgraph` + `rust-sugiyama` layered layout.
   - Rasterization uses `resvg` with a cached `usvg::Options` font database (zero browser / Inkscape runtime).
3. **Optional IronPLC v0.266.0+ integration**: The default Cargo workspace depends only on lightweight `crates.io` crates for fast CI builds. Deep IEC 61131-3 compilation and cyclic VM execution plug in via `plc-sim`'s external CLI adapter (`ironplcc` / `ironplcvm`, MIT).
4. **License compatibility**: Project is `AGPL-3.0-only`; all dependencies are MIT / Apache-2.0 / MPL-2.0 / BSD compatible (avoid GPL-2.0-only).

## Planned Extensions (Phase 2)

- Siemens TIA SimaticML (LAD/FBD XML) adapter via `quick-xml`
- Extended `plc-lint` rule pack (edge-instance reuse, literal div-by-zero, naming profiles, cyclomatic complexity)
- Full `ironplcvm` per-scan stimulus harness & JSON trace assertions in `plc-sim`
- Streamable HTTP MCP transport option alongside `stdio`
