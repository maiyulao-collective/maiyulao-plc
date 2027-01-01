//! Shared `quick-xml` event writer for every exporter (PLCopen TC6, SimaticML, L5X).
//!
//! * characters XML 1.0 cannot carry are scrubbed to U+FFFD and counted;
//! * [`XmlOut::cdata`] splits any `]]>` in the payload across two CDATA
//!   sections, so arbitrary rung / ST text can never terminate a section early;
//! * [`XmlOut::expand_empty`] writes childless elements as `<a></a>` instead of
//!   `<a/>`: the pinned `l5x` validator counts an empty element as one more
//!   nesting level without ever closing it, so large L5X files made of
//!   self-closing tags would trip its depth limit on re-import.

use crate::IoError;
use quick_xml::events::{
    BytesCData, BytesComment, BytesDecl, BytesEnd, BytesStart, BytesText, Event,
};
use quick_xml::Writer;
use std::borrow::Cow;
use std::io::Cursor;

/// Attribute list of one element.
pub(crate) type Attrs<'a> = &'a [(&'a str, &'a str)];

/// Indented XML writer that maps `quick-xml` errors to [`IoError`].
pub(crate) struct XmlOut {
    w: Writer<Cursor<Vec<u8>>>,
    scrubbed: usize,
    expand_empty: bool,
}

impl XmlOut {
    /// Two-space indentation, self-closing empty elements (PLCopen / SimaticML style).
    pub(crate) fn new() -> Self {
        Self {
            w: Writer::new_with_indent(Cursor::new(Vec::new()), ' ', 2),
            scrubbed: 0,
            expand_empty: false,
        }
    }

    /// Write childless elements as `<a></a>` (see the module docs).
    pub(crate) fn expand_empty(mut self, on: bool) -> Self {
        self.expand_empty = on;
        self
    }

    fn clean<'s>(&mut self, s: &'s str) -> Cow<'s, str> {
        if s.chars().all(is_xml_char) {
            return Cow::Borrowed(s);
        }
        Cow::Owned(
            s.chars()
                .map(|c| {
                    if is_xml_char(c) {
                        c
                    } else {
                        self.scrubbed += 1;
                        '\u{fffd}'
                    }
                })
                .collect(),
        )
    }

    fn element(&mut self, name: &str, attrs: Attrs<'_>) -> BytesStart<'static> {
        let mut el = BytesStart::new(name.to_string());
        for (k, v) in attrs {
            let v = self.clean(v).into_owned();
            el.push_attribute((*k, v.as_str()));
        }
        el
    }

    pub(crate) fn event(&mut self, event: Event<'_>) -> Result<(), IoError> {
        self.w
            .write_event(event)
            .map_err(|e| IoError::Xml(e.to_string()))
    }

    /// `<?xml version="1.0" encoding=".." [standalone=".."]?>`.
    pub(crate) fn decl(&mut self, encoding: &str, standalone: Option<&str>) -> Result<(), IoError> {
        self.event(Event::Decl(BytesDecl::new(
            "1.0",
            Some(encoding),
            standalone,
        )))
    }

    /// `<!-- text -->` (`--` is replaced so the comment stays well-formed).
    pub(crate) fn comment(&mut self, text: &str) -> Result<(), IoError> {
        let text = format!(" {} ", self.clean(text).replace("--", "- -"));
        let comment =
            BytesComment::new(&text).map_err(|at| IoError::Xml(format!("comment at {at}")))?;
        self.event(Event::Comment(comment))
    }

    pub(crate) fn start(&mut self, name: &str, attrs: Attrs<'_>) -> Result<(), IoError> {
        let el = self.element(name, attrs);
        self.event(Event::Start(el))
    }

    pub(crate) fn empty(&mut self, name: &str, attrs: Attrs<'_>) -> Result<(), IoError> {
        if self.expand_empty {
            self.start(name, attrs)?;
            // An empty text event keeps the closing tag on the same line.
            self.event(Event::Text(BytesText::new("")))?;
            return self.end(name);
        }
        let el = self.element(name, attrs);
        self.event(Event::Empty(el))
    }

    pub(crate) fn end(&mut self, name: &str) -> Result<(), IoError> {
        self.event(Event::End(BytesEnd::new(name.to_string())))
    }

    pub(crate) fn text(&mut self, text: &str) -> Result<(), IoError> {
        let text = self.clean(text).into_owned();
        self.event(Event::Text(BytesText::new(&text)))
    }

    /// `<![CDATA[..]]>`, split at every `]]>` so the payload stays intact.
    pub(crate) fn cdata(&mut self, text: &str) -> Result<(), IoError> {
        let text = self.clean(text).into_owned();
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("]]>") {
            // `]]` ends this section, `>` opens the next one.
            let (head, tail) = rest.split_at(pos + 2);
            self.event(Event::CData(BytesCData::new(head)))?;
            rest = tail;
        }
        self.event(Event::CData(BytesCData::new(rest)))
    }

    /// `<name attrs>text</name>`.
    pub(crate) fn leaf(&mut self, name: &str, attrs: Attrs<'_>, text: &str) -> Result<(), IoError> {
        self.start(name, attrs)?;
        self.text(text)?;
        self.end(name)
    }

    /// `<name attrs><![CDATA[text]]></name>`.
    pub(crate) fn cdata_leaf(
        &mut self,
        name: &str,
        attrs: Attrs<'_>,
        text: &str,
    ) -> Result<(), IoError> {
        self.start(name, attrs)?;
        self.cdata(text)?;
        self.end(name)
    }

    /// The document and the number of scrubbed characters.
    pub(crate) fn finish(self) -> Result<(String, usize), IoError> {
        let scrubbed = self.scrubbed;
        String::from_utf8(self.w.into_inner().into_inner())
            .map(|s| (s, scrubbed))
            .map_err(|e| IoError::Xml(e.to_string()))
    }
}

/// Characters allowed by the XML 1.0 `Char` production.
pub(crate) fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r')
        || ('\u{20}'..='\u{d7ff}').contains(&c)
        || ('\u{e000}'..='\u{fffd}').contains(&c)
        || c >= '\u{10000}'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(out: XmlOut) -> String {
        match out.finish() {
            Ok((s, _)) => s,
            Err(e) => panic!("finish: {e}"),
        }
    }

    #[test]
    fn cdata_splits_terminator_and_round_trips() -> Result<(), IoError> {
        let mut out = XmlOut::new();
        out.cdata_leaf("T", &[], "a]]>b]]>")?;
        let xml = doc(out);
        assert_eq!(xml, "<T><![CDATA[a]]]]><![CDATA[>b]]]]><![CDATA[>]]></T>");
        let parsed = roxmltree::Document::parse(&xml).map_err(|e| IoError::Xml(e.to_string()))?;
        let text: String = parsed
            .root_element()
            .children()
            .filter_map(|n| n.text())
            .collect();
        assert_eq!(text, "a]]>b]]>");
        Ok(())
    }

    #[test]
    fn expand_empty_never_self_closes_and_scrubs_invalid_chars() -> Result<(), IoError> {
        let mut out = XmlOut::new().expand_empty(true);
        out.start("A", &[])?;
        out.empty("B", &[("x", "1\u{1}")])?;
        out.end("A")?;
        let (xml, scrubbed) = out.finish()?;
        assert_eq!(xml, "<A>\n  <B x=\"1\u{fffd}\"></B>\n</A>");
        assert_eq!(scrubbed, 1);
        let mut compact = XmlOut::new();
        compact.empty("B", &[])?;
        assert_eq!(doc(compact), "<B/>");
        Ok(())
    }
}
