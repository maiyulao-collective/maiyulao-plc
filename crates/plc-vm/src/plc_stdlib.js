// maiyulao-plc build SDK preloaded into the sandboxed VM as `globalThis.plc`.
// Declarations: plc_compiler.d.ts (single source of truth). Every host effect
// goes through the `__plc` library, whose only methods are `plc.*` tools.
// SPDX-License-Identifier: AGPL-3.0-only
const plc = (function () {
  function flat(nodes) {
    const out = [];
    for (const n of nodes) {
      if (Array.isArray(n)) { out.push(series(...n)); } else { out.push(n); }
    }
    return out;
  }
  function series(...nodes) {
    const items = flat(nodes);
    return items.length === 1 ? items[0] : { kind: "series", items };
  }
  function parallel(...branches) {
    return { kind: "parallel", branches: flat(branches) };
  }
  function withId(node, id) {
    if (id !== null && id !== undefined) { node.id = String(id); }
    return node;
  }
  const contact = (k) => (tag, id) => withId({ kind: "contact", operand: tag, contact_kind: k }, id);
  const coil = (k) => (tag, id) => withId({ kind: "coil", operand: tag, coil_kind: k }, id);
  function block(name, instance, pins, inNames, id) {
    const inputs = [];
    const outputs = [];
    for (const pin of Object.keys(pins || {})) {
      const binding = { pin, operand: String(pins[pin]) };
      if (inNames.includes(pin)) { inputs.push(binding); } else { outputs.push(binding); }
    }
    const node = { kind: "block", name, inputs, outputs };
    if (instance !== null && instance !== undefined) { node.instance = instance; }
    return withId(node, id);
  }
  const FB_PINS = {
    TON: [["IN", "PT"], ["Q", "ET"]], TOF: [["IN", "PT"], ["Q", "ET"]], TP: [["IN", "PT"], ["Q", "ET"]],
    CTU: [["CU", "R", "PV"], ["Q", "CV"]], CTD: [["CD", "LD", "PV"], ["Q", "CV"]],
    RS: [["S", "R1"], ["Q1"]], SR: [["S1", "R"], ["Q1"]],
  };
  function fbBlock(type) {
    return (instance, pins, id) => {
      const spec = FB_PINS[type];
      for (const pin of Object.keys(pins || {})) {
        if (!spec[0].includes(pin) && !spec[1].includes(pin)) {
          throw new TypeError(type + " has no pin `" + pin + "` (pins: " + spec[0].concat(spec[1]).join(", ") + ")");
        }
      }
      return block(type, instance, pins, spec[0], id);
    };
  }
  const ld = {
    xic: contact("normal"), xio: contact("negated"), xicp: contact("rising_edge"), xicn: contact("falling_edge"),
    ote: coil("normal"), otn: coil("negated"), otl: coil("set"), otu: coil("reset"),
    series, parallel,
    empty: () => ({ kind: "empty" }),
    block: (name, instance, pins, id) => block(name, instance, pins, Object.keys(pins || {}).filter((p) => !/^(Q|Q1|ET|CV|OUT|ENO)$/.test(p)), id),
  };
  const fb = {
    ton: fbBlock("TON"), tof: fbBlock("TOF"), tp: fbBlock("TP"),
    ctu: fbBlock("CTU"), ctd: fbBlock("CTD"), rs: fbBlock("RS"), sr: fbBlock("SR"),
  };

  class Pou {
    constructor(project, name) { this.project = project; this.name = name; }
    variable(tag) { __plc.pou_var({ id: this.project.id, pou: this.name, tag }); return this; }
    rung(...nodes) { return this.rungWith({}, ...nodes); }
    rungWithComment(comment, ...nodes) { return this.rungWith({ comment }, ...nodes); }
    rungWith(opts, ...nodes) {
      const o = opts || {};
      __plc.pou_rung({
        id: this.project.id, pou: this.name, comment: o.comment === undefined ? null : o.comment,
        number: o.number === undefined ? null : o.number,
        autoDeclare: o.autoDeclare === undefined ? true : o.autoDeclare,
        root: series(...nodes),
      });
      return this;
    }
    fbd(graph) { __plc.pou_fbd({ id: this.project.id, pou: this.name, graph }); return this; }
    sfc(chart) { __plc.pou_sfc({ id: this.project.id, pou: this.name, chart }); return this; }
    st(source) { __plc.pou_st({ id: this.project.id, pou: this.name, source }); return this; }
    il(source) { __plc.pou_il({ id: this.project.id, pou: this.name, source }); return this; }
    body(body) { __plc.pou_raw_body({ id: this.project.id, pou: this.name, body }); return this; }
  }

  class Project {
    constructor(opts) {
      const info = (opts && opts.__handle) ? opts.__handle : __plc.project_new(opts || {});
      this.id = info.id; this.name = info.name; this.dialect = info.dialect;
    }
    globalTag(tag) { __plc.global_tag({ id: this.id, tag }); return this; }
    dataType(def) { __plc.data_type({ id: this.id, def }); return this; }
    pou(spec) {
      const s = typeof spec === "string" ? { name: spec } : spec;
      const r = __plc.pou_add({ id: this.id, pou: s });
      return new Pou(this, r.name);
    }
    info() { return __plc.project_info({ id: this.id }); }
    save(path, opts) { return __plc.project_save({ id: this.id, path, opts: opts || {} }); }
    export(format) { return __plc.project_export({ id: this.id, format }); }
    lint(opts) { return __plc.project_lint({ id: this.id, opts: opts || {} }); }
    exportSmt(pou) { return __plc.project_smt({ id: this.id, pou }); }
    verifyIronPlc() { return __plc.project_verify_ironplc({ id: this.id }); }
    sim(scenario) { return __plc.project_sim({ id: this.id, scenario }); }
    render(opts) { return __plc.project_render({ id: this.id, opts: opts || {} }); }
    decompile(opts) { return __plc.project_decompile({ id: this.id, opts: opts || {} }); }
  }

  return {
    Project, ld, fb,
    open: (path, opts) => new Project({ __handle: __plc.project_open({ path, opts: opts || {} }) }),
    diff: (a, b) => __plc.project_diff({ a: a.id, b: b.id }),
    help: () => __plc.help({}),
    dts: () => __plc.dts({}),
  };
})();
globalThis.plc = plc;
