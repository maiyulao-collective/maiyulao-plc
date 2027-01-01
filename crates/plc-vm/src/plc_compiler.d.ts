// maiyulao-plc JS/TS build SDK — single source of truth for the `plc` API
// (returned verbatim by `plc.dts()`). Every call is synchronous; errors are
// thrown as `PlcError` objects. SPDX-License-Identifier: AGPL-3.0-only

type Dialect = "iec_strict" | "siemens_s7" | "rockwell_logix" | "twin_cat3";
type PouKind = "program" | "function" | "function_block";
type Language = "ld" | "fbd" | "sfc" | "st" | "il";
type VarScope = "input" | "output" | "in_out" | "local" | "temp" | "global" | "external" | "constant";
type PlcErrorCode =
  | "INVALID_ARGS" | "IO_ERROR" | "PARSE_ERROR" | "UNSUPPORTED_CONSTRUCT"
  | "DIALECT_SEMANTICS_DIVERGENCE" | "LOSSY_REFUSED" | "BUDGET_EXCEEDED"
  | "VERIFY_FAILED" | "SIM_ASSERT_FAILED" | "SANDBOX_VIOLATION" | "TOOL_UNAVAILABLE";

interface PlcError { name: "PlcError"; code: PlcErrorCode; message: string; path?: string }

interface TagSpec {
  name: string; type: string; scope?: VarScope;
  address?: string; init?: string; comment?: string; retain?: boolean;
}

/** Ladder node as stored in the IR (`id` is assigned when omitted). */
type LdNode =
  | { kind: "contact"; operand: string; contact_kind: "normal" | "negated" | "rising_edge" | "falling_edge"; id?: string }
  | { kind: "coil"; operand: string; coil_kind: "normal" | "negated" | "set" | "reset"; id?: string }
  | { kind: "block"; name: string; instance?: string; inputs: Pin[]; outputs: Pin[]; id?: string }
  | { kind: "series"; items: LdNode[] }
  | { kind: "parallel"; branches: LdNode[] }
  | { kind: "empty" };
interface Pin { pin: string; operand: string }

/**
 * Ladder builders. An array passed where a node is expected means series;
 * `series` of a single node returns that node. The optional `id` pins the
 * node id (assigned as `r<rung>_<n>` when omitted).
 */
interface Ld {
  xic(tag: string, id?: string): LdNode; xio(tag: string, id?: string): LdNode;
  xicp(tag: string, id?: string): LdNode; xicn(tag: string, id?: string): LdNode;
  ote(tag: string, id?: string): LdNode; otn(tag: string, id?: string): LdNode;
  otl(tag: string, id?: string): LdNode; otu(tag: string, id?: string): LdNode;
  series(...nodes: (LdNode | LdNode[])[]): LdNode;
  parallel(...branches: (LdNode | LdNode[])[]): LdNode;
  /** An empty ladder element (kept verbatim, e.g. in dead rungs). */
  empty(): LdNode;
  block(name: string, instance: string | null, pins: Record<string, string>, id?: string): LdNode;
}

/**
 * IEC function blocks as ladder blocks. `pins` maps pin names to operands:
 * ton/tof/tp {IN, PT, Q, ET}; ctu {CU, R, PV, Q, CV}; ctd {CD, LD, PV, Q, CV};
 * rs {S, R1, Q1}; sr {S1, R, Q1}. An unbound IN/CU/CD/S/S1 takes rung power flow.
 * The instance is declared as a local of the block type when missing.
 */
interface Fb {
  ton(instance: string, pins?: Record<string, string>, id?: string): LdNode;
  tof(instance: string, pins?: Record<string, string>, id?: string): LdNode;
  tp(instance: string, pins?: Record<string, string>, id?: string): LdNode;
  ctu(instance: string, pins?: Record<string, string>, id?: string): LdNode;
  ctd(instance: string, pins?: Record<string, string>, id?: string): LdNode;
  rs(instance: string, pins?: Record<string, string>, id?: string): LdNode;
  sr(instance: string, pins?: Record<string, string>, id?: string): LdNode;
}

interface FbdGraph {
  nodes: { id: string; kind: "block" | "variable_read" | "variable_write" | "constant"; label: string; type_name?: string }[];
  edges: { from_node: string; from_pin?: string; to_node: string; to_pin?: string }[];
}
interface SfcChart {
  steps: { id: string; name: string; initial?: boolean; actions?: string[] }[];
  transitions: { id: string; from_step: string; to_step: string; condition: string }[];
}

/** Verbatim POU body, the `PouBody` JSON of the IR. */
type PouBody =
  | { type: "ladder"; value: { number: number; comment?: string | null; root: LdNode; raw_text?: string | null }[] }
  | { type: "fbd"; value: FbdGraph }
  | { type: "sfc"; value: SfcChart }
  | { type: "structured_text"; value: string }
  | { type: "instruction_list"; value: string }
  | { type: "empty" };

/** UDT / alias definition (IR `DataTypeDef`). */
interface DataTypeDef { name: string; base_type: string; fields?: (TagSpecIr)[]; comment?: string | null }
interface TagSpecIr {
  name: string; data_type: string; scope?: VarScope;
  address?: string | null; initial_value?: string | null; comment?: string | null;
}

/** Options of `pou.rungWith`. `autoDeclare: false` skips the implicit FB instance declaration. */
interface RungOpts { number?: number; comment?: string | null; autoDeclare?: boolean }

interface PouSpec { name: string; kind?: PouKind; lang?: Language; returnType?: string; vars?: TagSpec[] }

declare class Pou {
  readonly project: Project; readonly name: string;
  variable(tag: TagSpec): Pou;
  rung(...nodes: (LdNode | LdNode[])[]): Pou;
  rungWithComment(comment: string, ...nodes: (LdNode | LdNode[])[]): Pou;
  /** Rung with an explicit rung number / comment / FB auto-declaration switch. */
  rungWith(opts: RungOpts, ...nodes: (LdNode | LdNode[])[]): Pou;
  fbd(graph: FbdGraph): Pou;
  sfc(chart: SfcChart): Pou;
  st(source: string): Pou;
  il(source: string): Pou;
  /** Set the body verbatim, keeping the POU's declared language. */
  body(body: PouBody): Pou;
}

interface DecompileOpts { emit_comments?: boolean; strict?: boolean }
interface DecompileOutput {
  snapshot_version: string; dialect: Dialect;
  meta: { project: string; source_format: string; semantic_fingerprint: string; snapshot_id: string;
    pou_count: number; global_tag_count: number; data_type_count: number; code_bytes: number; replay: string };
  pous: { name: string; kind: PouKind; language: Language; body: string; builder: string; locals: number;
    rungs: number; dead_rungs: number[]; dangling_pins: number; fb_instances: { name: string; fb_type: string }[] }[];
  tags: { name: string; data_type: string; scope: VarScope; address: string | null; initial_value: string | null; retain: boolean }[];
  /** Replayable builder code: `plc_eval(code)` rebuilds a project with the same semantic fingerprint. */
  code: string;
  loss_report: { fingerprint_exact: boolean; unsupported: { code: PlcErrorCode; path: string; reason: string }[]; not_preserved: string[] };
}

interface SaveOpts { format?: "plc.json" | "xml" | "st"; overwrite?: boolean }
interface SaveResult { path: string; format: string; bytes: number; warnings: unknown[] }

declare class Project {
  constructor(opts: { name: string; dialect?: Dialect });
  readonly id: number; readonly name: string; readonly dialect: Dialect;
  globalTag(tag: TagSpec): Project;
  dataType(def: DataTypeDef): Project;
  pou(spec: PouSpec | string): Pou;
  info(): { name: string; dialect: Dialect; global_tags: string[]; pous: { name: string; kind: PouKind; language: Language; revision: number }[] };
  /** Write `.plc.json` (lossless L0), `.xml` (PLCopen TC6) or `.st` inside the workspace. */
  save(path: string, opts?: SaveOpts): SaveResult;
  /** Same encoders as `save`, returned as text instead of written. */
  export(format: "plc.json" | "xml" | "st"): { format: string; text: string; warnings: unknown[] };
  lint(opts?: { naming?: "none" | "plc_open" | "twin_cat" }): unknown;
  exportSmt(pou: string): string;
  verifyIronPlc(): { available: boolean; passed: boolean | null; detail: string };
  sim(scenario: { pou: string; initial?: Record<string, boolean>; scans: unknown[]; dt_ms?: number }): unknown;
  render(opts?: { pou?: string; textMaxLines?: number }): unknown;
  /** Freeze and decompile into replayable builder code (§5.5). */
  decompile(opts?: DecompileOpts): DecompileOutput;
}

declare const plc: {
  Project: typeof Project;
  ld: Ld;
  fb: Fb;
  open(path: string, opts?: { dialect?: Dialect; strictLossy?: boolean }): Project;
  diff(a: Project, b: Project): unknown;
  help(): string;
  dts(): string;
};
