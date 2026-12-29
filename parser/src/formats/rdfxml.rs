//! RDF/XML Parser
//!
//! Parser for the RDF/XML format. `oxrdfxml` reads the grammar.

use super::common::{Converter, ParseErrorInfo};
use super::xml_literal;
use crate::rdf::{BlankNodeScope, Triple};

/// Parse an RDF/XML document. `base` resolves relative IRIs until the document sets `xml:base`.
///
/// Blank nodes get new labels, so that nodes of two documents stay apart.
pub fn parse_rdfxml(input: &str, base: Option<&str>) -> Result<Vec<Triple>, ParseErrorInfo> {
    let error = |e: &dyn std::fmt::Display| ParseErrorInfo::new(e.to_string());
    let document = input;
    let input = xml_literal::rewrite(document, base)?;
    let mut parser = oxrdfxml::RdfXmlParser::new();
    if let Some(base) = base {
        parser = parser.with_base_iri(base).map_err(|e| error(&e))?;
    }
    let scope = BlankNodeScope::generate();
    let converter = Converter::new(document, |label: &str| scope.map(label));
    parser
        .for_slice(input.as_ref())
        .map(|triple| Ok(converter.triple(triple.map_err(|e| error(&e))?)?))
        .collect()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn document(doctype: &str, body: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>{doctype}<rdf:RDF \
             xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"urn:e:\">\
             {body}</rdf:RDF>"
        )
    }

    #[test]
    fn test_statements_and_terms() {
        let data = document(
            "<!DOCTYPE rdf:RDF [<!ENTITY xsd \"http://www.w3.org/2001/XMLSchema#\">]>",
            "<e:T rdf:about=\"urn:s\"><e:p rdf:datatype=\"&xsd;integer\">1</e:p>\
             <e:q xml:lang=\"en\">a &lt; &#233;</e:q><e:r rdf:resource=\"x\"/>\
             <e:n rdf:nodeID=\"n\"/></e:T>",
        );
        let triples = parse_rdfxml(&data, Some("http://b.org/d")).unwrap();
        let text: Vec<_> = triples.iter().map(ToString::to_string).collect();
        assert_eq!(
            text[..4],
            [
                "<urn:s> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:e:T> .",
                "<urn:s> <urn:e:p> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
                "<urn:s> <urn:e:q> \"a < é\"@en .",
                "<urn:s> <urn:e:r> <http://b.org/x> .",
            ]
        );
        let with_mark = parse_rdfxml(&format!("\u{FEFF}{data}"), Some("http://b.org/d")).unwrap();
        assert_eq!(with_mark[..4], triples[..4]);
        let other = parse_rdfxml(&data, Some("http://b.org/d")).unwrap();
        assert_ne!(triples[4], other[4], "blank nodes of two documents");
    }

    #[test]
    fn test_triple_terms() {
        let term = "<e:T rdf:about=\"urn:a\"><e:p rdf:parseType=\"Triple\">\
             <rdf:Description rdf:about=\"urn:s\"><e:q>1</e:q></rdf:Description></e:p>\
             <e:x rdf:parseType=\"Literal\" rdf:version=\"1.2\" rdf:annotation=\"urn:r\"><b/></e:x></e:T>";
        let data = document("", term);
        let lines = |data: &str| -> Vec<_> {
            let triples = parse_rdfxml(data, None).unwrap();
            triples.iter().skip(1).map(ToString::to_string).collect()
        };
        let with_version = lines(&data.replacen("<rdf:RDF ", "<rdf:RDF rdf:version=\"1.2\" ", 1));
        let xml = "<urn:a> <urn:e:x> \"<b></b>\"^^\
             <http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral>";
        let reifies = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>";
        let mut expected = [
            "<urn:a> <urn:e:p> <<( <urn:s> <urn:e:q> \"1\" )>> .".to_owned(),
            format!("{xml} ."),
            format!("<urn:r> {reifies} <<( {xml} )>> ."),
        ];
        let mut actual = with_version;
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
        // RDF 1.2 ignores a triple term in a document that does not state the version.
        assert!(lines(&data).iter().all(|line| !line.contains("urn:e:p")));
    }

    #[test]
    fn test_nested_triple_terms_are_limited() {
        let nested = |depth: usize, text: &str| {
            let open = "<e:p rdf:parseType='Triple'><rdf:Description rdf:about='urn:s'>";
            let close = "</rdf:Description></e:p>";
            let (open, close) = (open.repeat(depth), close.repeat(depth));
            let body = format!(
                "<rdf:Description rdf:about='urn:a'>{open}<e:q>{text}</e:q>{close}\
                 </rdf:Description>"
            );
            let data = document("", &body);
            data.replacen("<rdf:RDF ", "<rdf:RDF rdf:version=\"1.2\" ", 1)
        };
        assert_eq!(parse_rdfxml(&nested(20, "x"), None).unwrap().len(), 1);
        assert!(parse_rdfxml(&nested(500, &"x".repeat(1_000_000)), None).is_err());
    }

    #[test]
    fn test_entities_cannot_grow_the_document() {
        for (a, b) in [
            ("&a;&a;", "&b;"),
            ("&#38;a;&#38;a;", "&b;"),
            ("&#x26;a;", ""),
        ] {
            let doctype = format!(
                "<!DOCTYPE rdf:RDF [<!ENTITY a \"x\"><!ENTITY b \"{a}\"><!ENTITY c '{b}'>]>"
            );
            let data = document(&doctype, "<e:T e:p=\"&c;\"/>");
            let error = parse_rdfxml(&data, None).unwrap_err().to_string();
            assert!(error.contains("Entity declarations"), "{error}");
        }
        for value in [
            "SYSTEM \"file:///etc/passwd\"",
            "PUBLIC \"p\" \"http://e.org/\"",
        ] {
            let doctype = format!("<!DOCTYPE rdf:RDF [<!ENTITY a {value}>]>");
            assert!(parse_rdfxml(&document(&doctype, "<e:T e:p=\"&a;\"/>"), None).is_err());
        }
    }

    #[test]
    fn test_repeated_entities_are_limited() {
        let data = |entity: usize, uses: usize| {
            let value = "x".repeat(entity);
            let doctype = format!("<!DOCTYPE rdf:RDF [<!ENTITY a \"{value}\">]>");
            document(&doctype, &"<e:T e:p=\"&a;\"/>".repeat(uses))
        };
        // A long entity that is used a few times, and one for a namespace in each statement
        for (entity, uses) in [(30_000, 30), (60, 5_000)] {
            let triples = parse_rdfxml(&data(entity, uses), None).unwrap();
            assert_eq!(triples.len(), 2 * uses);
        }
        let error = parse_rdfxml(&data(60_000, 1_000), None).unwrap_err();
        assert!(error.to_string().contains("expand to more than"), "{error}");
        // Escaped text of a literal is larger.
        let value = ">".repeat(10_000);
        let doctype = format!("<!DOCTYPE rdf:RDF [<!ENTITY a \"{value}\">]>");
        let literal = "<e:T><e:p rdf:parseType=\"Literal\">&a;</e:p></e:T>";
        assert!(parse_rdfxml(&document(&doctype, &literal.repeat(5)), None).is_ok());
        assert!(parse_rdfxml(&document(&doctype, &literal.repeat(19)), None).is_err());
    }

    #[test]
    fn test_repeated_namespaces_and_bases_are_limited() {
        let long = "x".repeat(100_000);
        let entity = format!("<!DOCTYPE rdf:RDF [<!ENTITY x '{long}'>]>");
        for (doctype, start, inner) in [
            ("", format!("xmlns:l='urn:{long}'"), "<l:a><l:b/></l:a>"),
            ("", format!("xmlns:l = \n\"urn:{long}\""), "<l:a l:b=''/>"),
            (&*entity, "xmlns:l='urn:&x;'".into(), "<l:a><l:b/></l:a>"),
            (
                "",
                format!("xml:base='urn://a/{long}'"),
                "<e:a rdf:about=''/>",
            ),
            (
                "",
                format!("xmlns:l='urn:{long}'"),
                "<e:a><e:b rdf:parseType='Literal'><l:c/></e:b></e:a>",
            ),
        ] {
            let data = |uses: usize| {
                let inner = inner.repeat(uses);
                let body =
                    format!("<e:T {start}><e:p rdf:parseType='Collection'>{inner}</e:p></e:T>");
                parse_rdfxml(&document(doctype, &body), None)
            };
            assert!(data(20).is_ok(), "{inner}: {:?}", data(20));
            let error = data(2_000).unwrap_err().to_string();
            assert!(error.contains("Use a shorter one"), "{error}");
        }
    }

    #[test]
    fn test_only_tags_count_as_uses_of_a_namespace() {
        let text = format!("<![CDATA[ xmlns:l=\"{} ]]>", "x".repeat(100_000));
        let properties = "<e:p>a:b=c</e:p>".repeat(2_000);
        let data = document("", &format!("<e:T><e:q>{text}</e:q>{properties}</e:T>"));
        assert_eq!(parse_rdfxml(&data, None).unwrap().len(), 2_002);
    }

    #[test]
    fn test_the_base_iri_of_the_caller_counts() {
        let items = "<rdf:Description rdf:about=''/>".repeat(20_000);
        let list = document(
            "",
            &format!("<e:T><e:p rdf:parseType='Collection'>{items}</e:p></e:T>"),
        );
        assert!(parse_rdfxml(&list, Some("http://e.org/")).is_ok());
        let long = format!("http://e.org/{}", "x".repeat(60_000));
        assert!(parse_rdfxml(&list, Some(&long)).is_err());
        // Nested bases do not add up, because each has to be absolute.
        let relative = document("", "<e:T xml:base='a/'/>");
        assert!(parse_rdfxml(&relative, Some("http://e.org/")).is_err());
    }

    #[test]
    fn test_invalid_documents_are_errors() {
        for data in [
            "<rdf:RDF>",
            "<a/>",
            &document("", "<e:T rdf:about=\"relative\"/>"),
            &document("", "<e:T><e:p>"),
            &document("<!DOCTYPE a><!DOCTYPE a>", ""),
        ] {
            assert!(parse_rdfxml(data, None).is_err(), "{data}");
        }
    }

    #[test]
    fn test_deep_nesting_is_limited() {
        let data = |depth: usize, inner: &str| {
            let body = "<e:T><e:p>".repeat(depth) + inner + &"</e:p></e:T>".repeat(depth);
            parse_rdfxml(&document("", &body), None)
        };
        // The innermost property is an empty string.
        assert_eq!(data(511, "").unwrap().len(), 2 * 511);
        for inner in ["<e:T/>", "<e:T></e:T>"] {
            assert!(data(511, inner).is_ok(), "{inner}");
        }
        for (depth, inner) in [
            (511, "<e:T><e:p/></e:T>"),
            (511, "<e:T><e:p></e:p></e:T>"),
            (100_000, ""),
        ] {
            let error = data(depth, inner).unwrap_err().to_string();
            assert!(error.contains("1024 levels deep"), "{error}");
        }
    }
}
