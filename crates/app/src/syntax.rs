//! Grammars the editor adds on top of gpui-kit's built-in languages.

use gpui_kit::component::highlighter::{LanguageConfig, LanguageRegistry};

const XML_HIGHLIGHTS: &str = include_str!("xml_highlights.scm");

pub fn register_languages() {
    LanguageRegistry::singleton().register(
        "xml",
        &LanguageConfig::new(
            "xml",
            tree_sitter_xml::LANGUAGE_XML.into(),
            Vec::new(),
            XML_HIGHLIGHTS,
            "",
            "",
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::XML_HIGHLIGHTS;
    use tree_sitter::{Parser, Query, QueryCursor, StreamingIterator as _};

    #[test]
    fn xml_query_compiles_and_colors_tags_attributes_and_comments() {
        let language: tree_sitter::Language = tree_sitter_xml::LANGUAGE_XML.into();
        let query = Query::new(&language, XML_HIGHLIGHTS).expect("XML highlight query compiles");
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- build config -->
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <name attr='x'>demo &amp; more</name>
  <empty/>
  <![CDATA[ raw <text> ]]>
</project>
"#;
        let mut parser = Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(!tree.root_node().has_error(), "{}", tree.root_node().to_sexp());

        let mut captured = Vec::new();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(&query, tree.root_node(), source.as_bytes());
        while let Some(m) = matches.next() {
            for capture in m.captures {
                let name = query.capture_names()[capture.index as usize];
                let text = &source[capture.node.byte_range()];
                captured.push((name, text));
            }
        }
        for expected in [
            ("keyword", "xml"),
            ("attribute", "version"),
            ("comment", "<!-- build config -->"),
            ("tag", "project"),
            ("tag", "empty"),
            ("attribute", "xmlns"),
            ("string", "\"http://maven.apache.org/POM/4.0.0\""),
            ("attribute", "attr"),
            ("constant", "&amp;"),
            ("text.literal", " raw <text> "),
        ] {
            assert!(captured.contains(&expected), "missing {expected:?} in {captured:?}");
        }
    }
}
