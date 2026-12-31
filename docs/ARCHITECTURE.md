# maiyulao-plc Architecture

`maiyulao-plc` is a headless, AI-native PLC core engine written in safe Rust (`AGPL-3.0-only`).

## Data Flow

```text
Inputs:
  PLCopen TC6 XML (.xml: LD / FBD / SFC / ST / IL) ──┐
  Rockwell L5X (.L5X: RLL + ST routines)          ──┼──▶ plc-io ──▶ plc-ir (Project + ConversionWarning[])
  Structured Text (.st / .iec)                    ──┤                      │
  TwinCAT (.TcPOU / .TcGVL / .TcDUT)              ──┤                      ├──▶ plc-render (SVG + PNG + layout.json + canonical text)
  Canonical JSON (.json / .plc.json)              ──┘                      ├──▶ plc-lint   (PLC001-PLC012 + metrics + call graph + rung/variable diff)
                                                                           ├──▶ plc-sim    (multi-scan LD scenarios, ST export, IronPLC CLI adapter)
                                                                           └──▶ plc-io     (IR JSON / PLCopen TC6 XML export)
```

All capabilities are exposed through a single binary (`maiyulao-plc`) with:
- Deterministic CLI subcommands: `inspect`, `convert`, `render`, `lint`, `diff`, `export-st`, `sim-run`, `sim-probe`, `mcp`.
- Official `rmcp` (v3.17+) stdio MCP server with 8 tools sharing the exact same Rust core types:
  `plc_inspect`, `plc_lint`, `plc_diff`, `plc_render`, `plc_convert`, `plc_sim_probe`, `plc_export_st`, `plc_sim_run`.

## Crates

| Crate | Responsibility |
| --- | --- |
| `plc-ir` | Neutral IR (Project / POU / Tag / data types / LD / FBD / SFC / ST / IL), Canonical JSON, canonical rung text, `ConversionWarning`, `Severity`. |
| `plc-io` | Format detection (extension + content header) and importers / exporters. |
| `plc-render` | LD rail-grid SVG, FBD / SFC / call-graph layered SVG, `resvg` PNG, `layout.json` bboxes, canonical text. |
| `plc-lint` | Rules `PLC001`–`PLC012`, per-POU metrics, `petgraph` call-graph / SFC topology checks, rung- and variable-level diff. |
| `plc-sim` | Boolean LD evaluator with edge memory, multi-scan scenario runner, Structured Text exporter, IronPLC probe / `ironplcc check` adapter. |
| `plc-cli` | `maiyulao-plc` CLI + `rmcp` stdio MCP server; end-to-end tests in `crates/plc-cli/tests/e2e.rs`. |

## Import / Export Coverage

- **PLCopen TC6 XML** (import): graphical bodies are lowered by following `localId` / `refLocalId` links. `LD` connection graphs are reduced into series/parallel rung trees with a union-find over electrical nets; `FBD` becomes a block/variable/wire graph; `SFC` becomes steps, transitions and actions. `ST` / `IL` bodies are kept as text. Elements that cannot be mapped emit warnings (e.g. `PLCOPEN_LD_ELEMENT_SKIPPED`, `PLCOPEN_FBD_NEGATION_DROPPED`, `PLCOPEN_SFC_BODIES_SKIPPED`).
- **PLCopen TC6 XML** (export): project header, interface variables, global variables, and `LD` / `ST` POU bodies.
- **Rockwell L5X** (import): `RLL` routines via `l5x::rll` (POUs named `<Program>.<Routine>`), `ST` routines from `<STContent><Line>`; other routine types emit `L5X_ROUTINE_PARTIAL`, unknown or generic-pin instructions emit `L5X_INSTRUCTION_UNKNOWN` / `L5X_INSTRUCTION_GENERIC_PINS`.
- **TwinCAT XML** (import): `.TcPOU` declarations + implementation, `.TcGVL` global lists (`VAR_GLOBAL`, `CONSTANT`, `PERSISTENT`, addresses, initial values, comments), `.TcDUT` data types (`STRUCT`, enums, aliases). Dropped pragmas / qualifiers emit `TWINCAT_*` warnings.
- **Structured Text** (import via `iec61131`, keeping each POU's source verbatim, declarations included; export via `plc-sim`): Ladder rungs are lowered deterministically (`Series` = `AND`, `Parallel` = `OR`, `OTE` = assignment, `OTL` / `OTU` = guarded `IF`, edge contacts = generated `R_TRIG` / `F_TRIG` instances). LD function blocks, FBD, SFC and IL bodies become `(* TODO: unsupported ... *)` comments and each is reported as a warning.

## Lint Rules

| Rule | Severity | Check |
| --- | --- | --- |
| `PLC001` | error | Double non-latch coil on the same tag across rungs |
| `PLC002` | info | Unused local / global tag |
| `PLC003` | error | Undefined tag referenced by a graphical body |
| `PLC004` | warning | Empty POU, rung, FBD graph or textual body |
| `PLC005` | error | Cycle in the POU call graph |
| `PLC006` | info | Non-program POU never called |
| `PLC007` | error / warning | SFC without initial step / unreachable step |
| `PLC008` | error | Literal-zero divisor (`/`, `MOD`, FBD `DIV` / `MOD` `IN2`) |
| `PLC009` | warning | FB instance reused by several LD blocks / `R_TRIG` / `F_TRIG` instance called more than once in ST |
| `PLC010` | warning | SFC dead-end step, constant-`FALSE` trap step, or transition to an unknown step |
| `PLC011` | warning | ST cyclomatic complexity > 15 or Ladder POU with > 50 rungs |
| `PLC012` | info | Undocumented variables, global tags or rungs |

`lint` output also carries `metrics` (rung count, variable count, call in/out degree, cyclomatic complexity) for every POU.

## Simulation

- `run_ld_scenario` executes a JSON scenario (`{pou, initial, scans: [{inputs, expect}]}`) against one Ladder POU: inputs persist across scans, every rung is evaluated left-to-right with real rising/falling-edge memory, and the report contains `passed`, `failed_scan`, `mismatches`, per-scan `traces` and non-fatal `warnings`. Function blocks only pass power through in this Boolean evaluator (reported as a warning).
- `sim-run` exits `1` when an expectation fails and `2` when the scenario cannot run (unknown POU, non-Ladder body, invalid JSON). See `tests/fixtures/motor_seal_in.scenario.json`.

## Key Design Decisions

1. **Neutral IR hub**: Avoids N×M vendor converters. Every vendor feature that cannot be represented losslessly emits an explicit `ConversionWarning`.
2. **Dual-layout rendering**:
   - **LD (Ladder Diagram)** uses deterministic power-rail grid placement (series/parallel trees, adaptive cell widths, function blocks with instance name and pins) so rails stay aligned and readable.
   - **FBD / SFC / Call Graphs** use `petgraph` + `rust-sugiyama` layered layout with polygon arrowheads and condition labels.
   - All three output channels share stable `node_id`s: SVG (`data-id` / `data-tag` / `data-rung` / `data-kind`), `layout.json` bboxes, canonical text (+ optional PNG).
   - Rasterization uses `resvg` with a cached `usvg::Options` font database (zero browser / Inkscape runtime).
3. **Optional IronPLC v0.266.0+ integration**: The default Cargo workspace depends only on lightweight `crates.io` crates for fast CI builds. `probe_ironplc()` really looks for `ironplcc` / `ironplcvm` (or `IRONPLCC_BIN` / `IRONPLCVM_BIN`) and runs `--version`; `export-st --verify-ironplc` runs a real local `ironplcc check` and reports `available: false` when it is not installed — readiness is never hard-coded.
4. **License compatibility**: Project is `AGPL-3.0-only`; all dependencies are MIT / Apache-2.0 / MPL-2.0 / BSD compatible (avoid GPL-2.0-only).

## Testing

- Unit tests live next to each crate's code.
- `crates/plc-cli/tests/e2e.rs` spawns the real binary (`env!("CARGO_BIN_EXE_maiyulao-plc")`) against `tests/fixtures/` and covers `inspect` on every format, the L5X → IR JSON → PLCopen XML chain, `render --png`, `lint`, `diff`, `export-st`, `sim-run`, `sim-probe`, and an MCP stdio `initialize` / `tools/list` handshake.

## Planned Extensions (Phase 2)

- Siemens TIA SimaticML (LAD/FBD XML) adapter via `quick-xml`
- PLCopen TC6 export of FBD / SFC bodies
- Full `ironplcvm` per-scan stimulus harness (timers, counters, ST execution) in `plc-sim`
- Naming-convention lint profiles
- Streamable HTTP MCP transport option alongside `stdio`
