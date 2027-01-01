use plc_io::{export_plcopen_xml, import_plcopen_xml};
use plc_ir::{Pou, PouBody, PouKind, PouLanguage, Project, SourceFormat, IR_SCHEMA_VERSION};

#[test]
fn empty_pou_preserves_language_through_plcopen_roundtrip() {
    let cases = [
        ("EmptySfc", PouLanguage::Sfc),
        ("EmptyFbd", PouLanguage::Fbd),
        ("EmptyLd", PouLanguage::Ld),
        ("EmptySt", PouLanguage::St),
        ("EmptyIl", PouLanguage::Il),
    ];
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "EmptyLangs".into(),
        source_format: SourceFormat::PlcopenXml,
        data_types: Vec::new(),
        global_tags: Vec::new(),
        pous: cases
            .iter()
            .map(|(name, lang)| Pou {
                name: (*name).into(),
                kind: PouKind::FunctionBlock,
                language: *lang,
                return_type: None,
                variables: Vec::new(),
                body: PouBody::Empty,
                span: None,
            })
            .collect(),
        warnings: Vec::new(),
    };
    let xml = export_plcopen_xml(&project).expect("export plcopen xml");
    let back = import_plcopen_xml(&xml, "EmptyLangs").expect("reimport plcopen xml");
    for (name, expected_lang) in cases {
        let pou = back
            .pous
            .iter()
            .find(|p| p.name == name)
            .expect("pou preserved");
        assert_eq!(pou.language, expected_lang, "pou={name}, xml={xml}");
    }
}
