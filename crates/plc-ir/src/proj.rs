//! `L0 ProjIR`: the only read/write project model (§3.1).
//!
//! * [`FieldValue`] keeps "absent / inherited" distinct from an explicit value
//!   (no `.unwrap_or(0)` default pollution; `FieldValue` has no `unwrap`/`expect`);
//! * [`UnknownAttrBag`] preserves vendor-private nodes verbatim;
//! * every [`ProjPou`] carries a `revision` for incremental freezing.
//!
//! [`ProjIR::from_project`] / [`ProjIR::to_project`] bridge the legacy
//! [`Project`] model; [`ProjIR::into_parts`] / [`ProjIR::from_parts`] make the
//! conversion lossless in both directions.

use crate::dialect::DialectProfile;
use crate::ledger::LossyLedger;
use crate::{
    ConversionWarning, DataTypeDef, Pou, PouBody, PouKind, PouLanguage, Project, SourceFormat,
    SourceSpan, Tag, VarScope, IR_SCHEMA_VERSION,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Tri-state-safe optional attribute: inherited (absent in source) or explicit.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldValue<T> {
    #[default]
    Inherit,
    Explicit(T),
}

impl<T> FieldValue<T> {
    pub fn is_explicit(&self) -> bool {
        matches!(self, Self::Explicit(_))
    }

    pub fn is_inherit(&self) -> bool {
        matches!(self, Self::Inherit)
    }

    /// The explicit value, if any.
    pub fn as_explicit(&self) -> Option<&T> {
        match self {
            Self::Explicit(v) => Some(v),
            Self::Inherit => None,
        }
    }

    /// Resolve against the value inherited from the enclosing scope (the
    /// inheritance source must be explicit — there is no implicit default).
    pub fn resolve<'a>(&'a self, inherited: &'a T) -> &'a T {
        match self {
            Self::Explicit(v) => v,
            Self::Inherit => inherited,
        }
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> FieldValue<U> {
        match self {
            Self::Explicit(v) => FieldValue::Explicit(f(v)),
            Self::Inherit => FieldValue::Inherit,
        }
    }

    pub fn as_ref(&self) -> FieldValue<&T> {
        match self {
            Self::Explicit(v) => FieldValue::Explicit(v),
            Self::Inherit => FieldValue::Inherit,
        }
    }

    /// Lossless bridge to the legacy `Option` representation.
    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Explicit(v) => Some(v),
            Self::Inherit => None,
        }
    }
}

impl<T> From<Option<T>> for FieldValue<T> {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(v) => Self::Explicit(v),
            None => Self::Inherit,
        }
    }
}

/// Verbatim vendor-private node (element, attributes, text, children).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct RawNode {
    pub name: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attrs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<RawNode>,
}

/// Deterministically ordered vendor extension slot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct UnknownAttrBag(pub BTreeMap<String, RawNode>);

impl UnknownAttrBag {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn insert(&mut self, key: impl Into<String>, node: RawNode) -> Option<RawNode> {
        self.0.insert(key.into(), node)
    }

    pub fn get(&self, key: &str) -> Option<&RawNode> {
        self.0.get(key)
    }
}

/// `L0` tag / variable declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjTag {
    pub name: String,
    pub data_type: String,
    #[serde(default)]
    pub scope: VarScope,
    #[serde(default)]
    pub address: FieldValue<String>,
    #[serde(default)]
    pub initial_value: FieldValue<String>,
    #[serde(default)]
    pub comment: FieldValue<String>,
    /// `RETAIN` / S7 DB retain bit / Logix non-volatile; `Inherit` = dialect default.
    #[serde(default)]
    pub retain: FieldValue<bool>,
    #[serde(default, skip_serializing_if = "UnknownAttrBag::is_empty")]
    pub extensions: UnknownAttrBag,
}

impl ProjTag {
    pub fn from_tag(t: &Tag) -> Self {
        Self {
            name: t.name.clone(),
            data_type: t.data_type.clone(),
            scope: t.scope,
            address: t.address.clone().into(),
            initial_value: t.initial_value.clone().into(),
            comment: t.comment.clone().into(),
            retain: FieldValue::Inherit,
            extensions: UnknownAttrBag::default(),
        }
    }

    pub fn to_tag(&self) -> Tag {
        Tag {
            name: self.name.clone(),
            data_type: self.data_type.clone(),
            scope: self.scope,
            address: self.address.clone().into_option(),
            initial_value: self.initial_value.clone().into_option(),
            comment: self.comment.clone().into_option(),
        }
    }

    fn extras(&self) -> TagExtras {
        TagExtras {
            retain: self.retain.clone(),
            extensions: self.extensions.clone(),
        }
    }
}

/// `L0` Program Organization Unit with an edit `revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjPou {
    pub name: String,
    pub kind: PouKind,
    pub language: PouLanguage,
    /// Monotonic edit counter used for incremental freezing (`Arc<SemPou>` reuse).
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub return_type: FieldValue<String>,
    #[serde(default)]
    pub variables: Vec<ProjTag>,
    #[serde(default)]
    pub body: PouBody,
    #[serde(default)]
    pub span: Option<SourceSpan>,
    #[serde(default, skip_serializing_if = "UnknownAttrBag::is_empty")]
    pub extensions: UnknownAttrBag,
}

impl ProjPou {
    pub fn from_pou(p: &Pou) -> Self {
        Self {
            name: p.name.clone(),
            kind: p.kind,
            language: p.language,
            revision: 0,
            return_type: p.return_type.clone().into(),
            variables: p.variables.iter().map(ProjTag::from_tag).collect(),
            body: p.body.clone(),
            span: p.span.clone(),
            extensions: UnknownAttrBag::default(),
        }
    }

    pub fn to_pou(&self) -> Pou {
        Pou {
            name: self.name.clone(),
            kind: self.kind,
            language: self.language,
            return_type: self.return_type.clone().into_option(),
            variables: self.variables.iter().map(ProjTag::to_tag).collect(),
            body: self.body.clone(),
            span: self.span.clone(),
        }
    }
}

/// `L0 ProjIR`: the single writable project model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjIR {
    pub schema_version: String,
    pub name: String,
    pub source_format: SourceFormat,
    pub dialect: DialectProfile,
    #[serde(default)]
    pub data_types: Vec<DataTypeDef>,
    #[serde(default)]
    pub global_tags: Vec<ProjTag>,
    #[serde(default)]
    pub pous: Vec<ProjPou>,
    #[serde(default)]
    pub warnings: Vec<ConversionWarning>,
    #[serde(default)]
    pub ledger: LossyLedger,
    #[serde(default, skip_serializing_if = "UnknownAttrBag::is_empty")]
    pub extensions: UnknownAttrBag,
}

/// `ProjIR` information the legacy [`Project`] cannot carry.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ProjExtras {
    pub dialect: DialectProfile,
    pub ledger: LossyLedger,
    pub extensions: UnknownAttrBag,
    pub global_tags: Vec<TagExtras>,
    pub pous: Vec<PouExtras>,
}

/// Per-tag extras (parallel to the tag list).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct TagExtras {
    pub retain: FieldValue<bool>,
    pub extensions: UnknownAttrBag,
}

/// Per-POU extras (parallel to the POU list).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct PouExtras {
    pub revision: u64,
    pub extensions: UnknownAttrBag,
    pub variables: Vec<TagExtras>,
}

impl ProjIR {
    /// Empty project with an explicit dialect.
    pub fn new(
        name: impl Into<String>,
        source_format: SourceFormat,
        dialect: DialectProfile,
    ) -> Self {
        Self::from_project(&Project::new(name, source_format), dialect)
    }

    /// Lift a legacy [`Project`]; the dialect must be stated explicitly.
    /// `Option` fields become [`FieldValue`] (`None` => `Inherit`), revisions start at `0`.
    pub fn from_project(project: &Project, dialect: DialectProfile) -> Self {
        Self {
            schema_version: project.schema_version.clone(),
            name: project.name.clone(),
            source_format: project.source_format,
            dialect,
            data_types: project.data_types.clone(),
            global_tags: project.global_tags.iter().map(ProjTag::from_tag).collect(),
            pous: project.pous.iter().map(ProjPou::from_pou).collect(),
            warnings: project.warnings.clone(),
            ledger: LossyLedger::default(),
            extensions: UnknownAttrBag::default(),
        }
    }

    /// Project onto the legacy model (`Project -> ProjIR -> Project` is the identity).
    pub fn to_project(&self) -> Project {
        Project {
            schema_version: self.schema_version.clone(),
            name: self.name.clone(),
            source_format: self.source_format,
            data_types: self.data_types.clone(),
            global_tags: self.global_tags.iter().map(ProjTag::to_tag).collect(),
            pous: self.pous.iter().map(ProjPou::to_pou).collect(),
            warnings: self.warnings.clone(),
        }
    }

    /// Split into the legacy project plus every `L0`-only datum (lossless).
    pub fn into_parts(self) -> (Project, ProjExtras) {
        let extras = ProjExtras {
            dialect: self.dialect,
            ledger: self.ledger.clone(),
            extensions: self.extensions.clone(),
            global_tags: self.global_tags.iter().map(ProjTag::extras).collect(),
            pous: self
                .pous
                .iter()
                .map(|p| PouExtras {
                    revision: p.revision,
                    extensions: p.extensions.clone(),
                    variables: p.variables.iter().map(ProjTag::extras).collect(),
                })
                .collect(),
        };
        (self.to_project(), extras)
    }

    /// Inverse of [`ProjIR::into_parts`]. Missing extras (shorter lists) fall back
    /// to `Inherit` / revision `0`, never to invented values.
    pub fn from_parts(project: &Project, extras: &ProjExtras) -> Self {
        let mut ir = Self::from_project(project, extras.dialect);
        ir.ledger = extras.ledger.clone();
        ir.extensions = extras.extensions.clone();
        for (tag, x) in ir.global_tags.iter_mut().zip(&extras.global_tags) {
            tag.retain = x.retain.clone();
            tag.extensions = x.extensions.clone();
        }
        for (pou, x) in ir.pous.iter_mut().zip(&extras.pous) {
            pou.revision = x.revision;
            pou.extensions = x.extensions.clone();
            for (tag, tx) in pou.variables.iter_mut().zip(&x.variables) {
                tag.retain = tx.retain.clone();
                tag.extensions = tx.extensions.clone();
            }
        }
        ir
    }

    /// Mutably edit one POU (case-insensitive name) and bump its `revision`.
    /// Returns `false` when no such POU exists.
    pub fn edit_pou(&mut self, name: &str, edit: impl FnOnce(&mut ProjPou)) -> bool {
        match self
            .pous
            .iter_mut()
            .find(|p| crate::ident::eq_ignore_case(&p.name, name))
        {
            Some(pou) => {
                edit(pou);
                pou.revision = pou.revision.saturating_add(1);
                true
            }
            None => false,
        }
    }

    pub fn is_current_schema(&self) -> bool {
        self.schema_version == IR_SCHEMA_VERSION
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{CoilKind, ContactKind, LdNode, Rung};

    pub(crate) fn sample_project() -> Project {
        let mut p = Project::new("Demo", SourceFormat::PlcopenXml);
        p.global_tags.push(Tag {
            name: "Start".into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: Some("%I0.0".into()),
            initial_value: None,
            comment: Some("start button".into()),
        });
        p.global_tags.push(Tag {
            name: "Motor".into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: None,
            initial_value: Some("FALSE".into()),
            comment: None,
        });
        p.pous.push(Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::Ld,
            return_type: None,
            variables: Vec::new(),
            body: PouBody::Ladder(vec![Rung {
                number: 0,
                comment: None,
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Contact {
                            id: "c1".into(),
                            operand: "Start".into(),
                            contact_kind: ContactKind::Normal,
                        },
                        LdNode::Coil {
                            id: "q1".into(),
                            operand: "Motor".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            }]),
            span: None,
        });
        p.warnings
            .push(ConversionWarning::warn("W1", "pous/Main", "demo"));
        p
    }

    #[test]
    fn project_projir_project_is_identity() {
        let p = sample_project();
        let ir = ProjIR::from_project(&p, DialectProfile::SiemensS7);
        assert_eq!(
            ir.global_tags[0].address,
            FieldValue::Explicit("%I0.0".into())
        );
        assert_eq!(ir.global_tags[0].initial_value, FieldValue::Inherit);
        assert_eq!(ir.pous[0].revision, 0);
        assert_eq!(ir.to_project(), p);
    }

    #[test]
    fn projir_parts_roundtrip_is_lossless() {
        let mut ir = ProjIR::from_project(&sample_project(), DialectProfile::RockwellLogix);
        ir.global_tags[1].retain = FieldValue::Explicit(true);
        ir.global_tags[0].extensions.insert(
            "Rockwell:ExternalAccess",
            RawNode {
                name: "ExternalAccess".into(),
                text: Some("Read/Write".into()),
                ..RawNode::default()
            },
        );
        ir.ledger.record_exact();
        assert!(ir.edit_pou("MAIN", |p| p.body = PouBody::Empty));
        assert!(!ir.edit_pou("Nope", |_| {}));
        assert_eq!(ir.pous[0].revision, 1);
        let (project, extras) = ir.clone().into_parts();
        assert_eq!(ProjIR::from_parts(&project, &extras), ir);
        let json = serde_json::to_string(&ir).unwrap_or_default();
        let back: Result<ProjIR, _> = serde_json::from_str(&json);
        assert!(matches!(back, Ok(ref b) if *b == ir));
    }

    #[test]
    fn field_value_never_invents_defaults() {
        let inherit: FieldValue<u32> = FieldValue::Inherit;
        assert_eq!(inherit.as_explicit(), None);
        assert_eq!(*inherit.resolve(&7), 7);
        assert_eq!(*FieldValue::Explicit(0u32).resolve(&7), 0);
        assert_eq!(
            FieldValue::from(Some(3)).map(|v| v + 1),
            FieldValue::Explicit(4)
        );
        assert_eq!(FieldValue::<u8>::from(None), FieldValue::Inherit);
        let json = serde_json::to_string(&FieldValue::Explicit(0u8)).unwrap_or_default();
        assert_eq!(json, "{\"explicit\":0}");
    }
}
