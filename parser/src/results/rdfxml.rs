//! RDF/XML for CONSTRUCT and DESCRIBE results

use std::fmt;
use std::io::Write;

use super::{ConstructResults, RdfResultsWriter, ResultsError, ResultsResult};
use crate::rdf::{Object, Subject};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

/// Names of the RDF namespace that cannot be used as a predicate
const RESERVED: [&str; 12] = [
    "Description",
    "RDF",
    "ID",
    "about",
    "aboutEach",
    "aboutEachPrefix",
    "bagID",
    "datatype",
    "li",
    "nodeID",
    "parseType",
    "resource",
];

/// Writes RDF/XML (application/rdf+xml)
///
/// RDF/XML has no form for some statements, which are an error: a predicate that does not end in
/// an XML name, and text with characters that XML does not allow.
#[derive(Debug, Default)]
pub struct RdfXmlResultsWriter;

impl RdfResultsWriter for RdfXmlResultsWriter {
    fn write_rdf<W: Write>(&self, results: &ConstructResults, mut writer: W) -> ResultsResult<()> {
        writeln!(writer, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
        writeln!(writer, "<rdf:RDF xmlns:rdf=\"{RDF}\">")?;
        for triples in results.triples.chunk_by(|a, b| a.subject == b.subject) {
            match &triples[0].subject {
                Subject::Iri(iri) => {
                    writeln!(
                        writer,
                        "  <rdf:Description rdf:about=\"{}\">",
                        Xml(iri.as_str())
                    )?;
                }
                Subject::BlankNode(node) => writeln!(
                    writer,
                    "  <rdf:Description rdf:nodeID=\"b{}\">",
                    Xml(node.label())
                )?,
            }
            for triple in triples {
                let (namespace, name) = split_predicate(triple.predicate.as_str())?;
                write!(writer, "    <p:{name} xmlns:p=\"{}\"", Xml(namespace))?;
                match &triple.object {
                    Object::Iri(iri) => {
                        writeln!(writer, " rdf:resource=\"{}\"/>", Xml(iri.as_str()))?;
                    }
                    // A label can start with a digit, which XML does not allow.
                    Object::BlankNode(node) => {
                        writeln!(writer, " rdf:nodeID=\"b{}\"/>", Xml(node.label()))?;
                    }
                    Object::Triple(_) => {
                        return Err(ResultsError::InvalidData(
                            "RDF/XML cannot represent a triple term here. Use Turtle".into(),
                        ))
                    }
                    Object::Literal(literal) => {
                        if !literal.value().chars().all(is_xml) {
                            return Err(ResultsError::InvalidData(
                                "RDF/XML cannot represent a literal with control characters".into(),
                            ));
                        }
                        if let Some(language) = literal.language() {
                            write!(writer, " xml:lang=\"{}\"", Xml(language))?;
                            if let Some(direction) = literal.direction() {
                                write!(
                                    writer,
                                    " rdf:version=\"1.2-basic\" its:version=\"2.0\" \
                                     its:dir=\"{direction}\" \
                                     xmlns:its=\"http://www.w3.org/2005/11/its\""
                                )?;
                            }
                        } else if literal.datatype().as_str() != XSD_STRING {
                            let datatype = literal.datatype();
                            write!(writer, " rdf:datatype=\"{}\"", Xml(datatype.as_str()))?;
                        }
                        writeln!(writer, ">{}</p:{name}>", Xml(literal.value()))?;
                    }
                }
            }
            writeln!(writer, "  </rdf:Description>")?;
        }
        writeln!(writer, "</rdf:RDF>")?;
        Ok(())
    }
}

/// Split a predicate into a namespace and the longest XML name at its end.
fn split_predicate(iri: &str) -> ResultsResult<(&str, &str)> {
    let suffix = iri.rfind(|c| !is_name_char(c)).map_or(iri, |at| &iri[at..]);
    let name = suffix
        .find(is_name_start)
        .map_or("", |start| &suffix[start..]);
    let namespace = &iri[..iri.len() - name.len()];
    // XML does not allow a prefix for its own two namespaces, and RDF/XML none for a namespace
    // that extends the one of RDF.
    let reserved = match namespace {
        RDF => RESERVED.contains(&name),
        "http://www.w3.org/2000/xmlns/" | "http://www.w3.org/XML/1998/namespace" => true,
        _ => namespace.starts_with(RDF),
    };
    if name.is_empty() || reserved {
        return Err(ResultsError::InvalidData(format!(
            "RDF/XML cannot represent the predicate <{iri}>"
        )));
    }
    Ok((namespace, name))
}

/// Text with the characters escaped that have a meaning in XML
struct Xml<'a>(&'a str);

impl fmt::Display for Xml<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest = self.0;
        while let Some(at) = rest.find(['&', '<', '>', '"', '\r']) {
            f.write_str(&rest[..at])?;
            f.write_str(match rest.as_bytes()[at] {
                b'&' => "&amp;",
                b'<' => "&lt;",
                b'>' => "&gt;",
                b'"' => "&quot;",
                _ => "&#13;",
            })?;
            rest = &rest[at + 1..];
        }
        f.write_str(rest)
    }
}

/// Whether XML 1.0 allows the character.
pub(crate) const fn is_xml(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{FFFD}' | '\u{10000}'..)
}

/// Whether the text is an XML name with at most one prefix.
pub(crate) fn is_qualified_name(name: &str) -> bool {
    let (prefix, local) = name.split_once(':').unwrap_or(("_", name));
    [prefix, local]
        .iter()
        .all(|part| part.starts_with(is_name_start) && part.chars().all(is_name_char))
}

/// Whether an XML name without a colon can start with the character.
pub const fn is_name_start(c: char) -> bool {
    matches!(c, 'A'..='Z' | '_' | 'a'..='z'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

/// Whether an XML name without a colon can contain the character.
pub const fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}'
            | '\u{203F}'..='\u{2040}')
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::formats::{parse_ntriples, parse_rdfxml};

    fn write(statements: &str) -> ResultsResult<String> {
        let results = ConstructResults::with_triples(parse_ntriples(statements).unwrap());
        let mut output = Vec::new();
        RdfXmlResultsWriter.write_rdf(&results, &mut output)?;
        Ok(String::from_utf8(output).unwrap())
    }

    #[test]
    fn test_written_statements_can_be_read() {
        let statements = [
            r#"<urn:s> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e.org/T>"#,
            r#"<urn:s> <http://e.org/p> "a <b> & \"c\" ]]> é \t\n\r end ""#,
            r#"<urn:s> <http://e.org/p> "  x  "@en-gb"#,
            r#"<urn:s> <http://e.org/p> """#,
            r#"<urn:s> <http://e.org/ns#p> "<x/>"^^<http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral>"#,
            r#"<urn:s> <urn:p> "1"^^<http://www.w3.org/2001/XMLSchema#integer>"#,
            r#"<urn:s> <http://e.org/a/1p> <http://e.org/?a=1&b='2'>"#,
            r#"<urn:s> <http://www.w3.org/1999/02/22-rdf-syntax-ns#_1> <urn:o>"#,
            r#"<urn:t> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e.org/T/>"#,
            r#"<urn:t> <http://e.org/%C3a> <http://e.org/é>"#,
            r#"<urn:t> <http://e.org/x-1.é> "1""#,
        ];
        let output = write(&(statements.join(" .\n") + " .")).unwrap();
        let read: Vec<_> = parse_rdfxml(&output, None)
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(read, statements.map(|s| format!("{s} .")), "{output}");

        let output = write("_:0a.b <urn:p> _:c .\n_:c <urn:p> _:0a.b .").unwrap();
        let read = parse_rdfxml(&output, None).unwrap();
        assert_eq!(read[0].subject.to_string(), read[1].object.to_string());
        assert_eq!(read[1].subject.to_string(), read[0].object.to_string());
        assert_eq!(parse_rdfxml(&write("").unwrap(), None).unwrap(), []);
    }

    #[test]
    fn test_statements_without_a_form_are_errors() {
        for statement in [
            r#"<urn:s> <http://e.org/p/> <urn:o> ."#,
            r#"<urn:s> <http://e.org/1> <urn:o> ."#,
            r#"<urn:s> <http://www.w3.org/1999/02/22-rdf-syntax-ns#1p> <urn:o> ."#,
            r#"<urn:s> <http://www.w3.org/1999/02/22-rdf-syntax-ns#li> <urn:o> ."#,
            r#"<urn:s> <http://www.w3.org/2000/xmlns/p> <urn:o> ."#,
            r#"<urn:s> <urn:p> "\u0001" ."#,
            r#"<urn:s> <urn:p> "\uFFFF" ."#,
        ] {
            let output = write(statement);
            assert!(output.is_err(), "{output:?}");
        }
    }
}
