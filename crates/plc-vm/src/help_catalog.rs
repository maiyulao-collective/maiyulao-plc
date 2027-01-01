//! `plc.help()`: compact layered catalog (`project / build / io / lint / sim / view`),
//! capped at 2 KiB (`docs/ARCHITECTURE_SPEC_V1.md` §5.3). Full signatures live
//! only in `plc_compiler.d.ts` (`plc.dts()`).

/// Upper bound of [`HELP`] in bytes.
pub const HELP_MAX_BYTES: usize = 2048;

/// The catalog text returned by `plc.help()`.
pub const HELP: &str = "\
plc SDK (sync; errors throw {code,message}; full types: plc.dts())
project:
  p = new plc.Project({name, dialect?})  dialect: iec_strict|siemens_s7|rockwell_logix|twin_cat3
  p.info()
build:
  p.globalTag({name,type,scope?,address?,init?,comment?,retain?})
  u = p.pou({name,kind?,lang?,returnType?,vars?})  kind: program|function|function_block
  p.dataType({name,base_type,fields?})
  u.variable(tag)  u.rung(...nodes)  u.rungWithComment(text,...nodes)
  u.rungWith({number?,comment?,autoDeclare?},...nodes)
  u.st(src)  u.il(src)  u.fbd({nodes,edges})  u.sfc({steps,transitions})  u.body(raw)
  plc.ld.xic|xio|xicp|xicn|ote|otn|otl|otu(tag,id?)  plc.ld.series|parallel(...)  plc.ld.empty()
  plc.fb.ton|tof|tp|ctu|ctd|rs|sr(instance,{pin:operand},id?)  ([..] = series)
io (paths relative to the mounted workspace):
  plc.open(path,{dialect?,strictLossy?})  .plc.json/.xml/.L5X/.st/.TcPOU
  p.save(path,{format?,overwrite?})  .plc.json|.xml|.st
  p.export('plc.json'|'xml'|'st') -> {text,warnings}
lint:
  p.lint({naming?})  plc.diff(a,b)  p.exportSmt(pou)  p.verifyIronPlc()
sim:
  p.sim({pou,initial?,scans:[{inputs,expect,dt_ms?}],dt_ms?})
view:
  p.render({pou?,textMaxLines?}) -> svg + layout + text per POU
  p.decompile({strict?}) -> {code,loss_report,...}; plc_eval(code) rebuilds same fingerprint
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_fits_two_kib_and_covers_every_layer() {
        assert!(HELP.len() <= HELP_MAX_BYTES, "{} bytes", HELP.len());
        for layer in ["project:", "build:", "io ", "lint:", "sim:", "view:"] {
            assert!(HELP.contains(layer), "{layer}");
        }
    }
}
