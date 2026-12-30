//! N-Quads Serializer
//!
//! Implements the N-Quads format as per:
//! <https://www.w3.org/TR/n-quads>/
//!
//! N-Quads extends N-Triples to support named graphs.

use super::ntriples::NTriplesWriter;
use super::{ExportResult, QuadWriter};
use crate::rdf::{GraphName, Quad, Triple};
use std::io::Write;

/// Writer for N-Quads format
#[derive(Debug, Clone, Default)]
pub struct NQuadsWriter {
    nt_writer: NTriplesWriter,
}

impl NQuadsWriter {
    /// Create a new N-Quads writer
    #[must_use]
    pub fn new() -> Self {
        Self {
            nt_writer: NTriplesWriter::new(),
        }
    }
}

impl QuadWriter for NQuadsWriter {
    fn write_quad<W: Write>(&self, quad: &Quad, writer: &mut W) -> ExportResult<()> {
        self.nt_writer.write_terms(&quad.triple, writer)?;
        if let Some(graph) = &quad.graph {
            write!(writer, " ")?;
            match graph {
                GraphName::Iri(iri) => self.nt_writer.write_iri(iri, writer)?,
                GraphName::BlankNode(node) => self.nt_writer.write_blank_node(node, writer)?,
            }
        }
        writeln!(writer, " .")?;
        Ok(())
    }
}

/// Convenience function to write quads to N-Quads format
pub fn write_nquads<'a, I>(quads: I) -> ExportResult<String>
where
    I: IntoIterator<Item = &'a Quad>,
{
    let mut buf = Vec::new();
    let writer = NQuadsWriter::new();
    writer.write_quads(quads, &mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Streaming writer for N-Quads
pub struct NQuadsStreamWriter<W: Write> {
    writer: W,
    nq_writer: NQuadsWriter,
    count: usize,
}

impl<W: Write> NQuadsStreamWriter<W> {
    /// Create a new streaming N-Quads writer
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            nq_writer: NQuadsWriter::new(),
            count: 0,
        }
    }

    /// Write a single quad
    pub fn write(&mut self, quad: &Quad) -> ExportResult<()> {
        self.nq_writer.write_quad(quad, &mut self.writer)?;
        self.count += 1;
        Ok(())
    }

    /// Write a triple (as a quad in the default graph)
    #[allow(dead_code)]
    pub fn write_triple(&mut self, triple: &Triple) -> ExportResult<()> {
        self.write(&Quad::in_default_graph(triple.clone()))
    }

    /// Get the number of quads written
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Finish writing and return the underlying writer
    #[allow(dead_code)]
    pub fn finish(self) -> W {
        self.writer
    }
}

/// Convenience function for streaming N-Quads export
pub fn write_nquads_streaming<'a, W, I>(writer: W, quads: I) -> ExportResult<usize>
where
    W: Write,
    I: IntoIterator<Item = &'a Quad>,
{
    let mut stream = NQuadsStreamWriter::new(writer);
    for quad in quads {
        stream.write(quad)?;
    }
    Ok(stream.count())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::rdf::{BlankNode, Iri, Literal, Object, Predicate, Subject};

    fn make_quad(s: &str, p: &str, o: &str, g: Option<&str>) -> Quad {
        let triple = Triple::new(
            Subject::Iri(Iri::new_unchecked(s)),
            Predicate::new_unchecked(p),
            Object::Iri(Iri::new_unchecked(o)),
        );
        match g {
            Some(graph) => Quad::in_named_graph(triple, Iri::new_unchecked(graph)),
            None => Quad::in_default_graph(triple),
        }
    }

    /// All entry points write the same, and reading it gives the same quads.
    #[test]
    fn all_writers_keep_the_graphs() {
        use crate::formats::NQuadsReader;

        let read = |text: &str| NQuadsReader::new().parse_all_str(text).unwrap();
        let text = "\
            <urn:s> <urn:p> \"a \\\"b\\\" \\\\ \\n \\t \\u0001 é\" .\n\
            <urn:s> <urn:p> \"a\"@en <urn:g> .\n\
            <urn:s> <urn:p> \"a\"@ar--rtl <urn:g> .\n\
            <urn:s> <urn:p> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> _:g .\n\
            <urn:s> <urn:p> _:shared <urn:g1> .\n\
            _:shared <urn:p> <urn:o> <urn:g2> .\n\
            _:shared <urn:p> <<( <urn:s> <urn:p> _:shared )>> .\n";
        let quads = read(text);
        assert_eq!(quads.len(), 7);
        assert_eq!(quads.iter().filter(|quad| quad.graph.is_some()).count(), 5);

        let writer = NQuadsWriter::new();
        let (mut single, mut several, mut stream) = (Vec::new(), Vec::new(), Vec::new());
        for quad in &quads {
            writer.write_quad(quad, &mut single).unwrap();
        }
        writer.write_quads(&quads, &mut several).unwrap();
        assert_eq!(write_nquads_streaming(&mut stream, &quads).unwrap(), 7);
        let written = write_nquads(&quads).unwrap();
        for bytes in [single, several, stream] {
            assert_eq!(String::from_utf8(bytes).unwrap(), written);
        }

        assert_eq!(read(&written), quads);
    }

    #[test]
    fn test_quad_default_graph() {
        let quad = make_quad(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/o",
            None,
        );
        let nq = write_nquads([&quad]).unwrap();
        assert_eq!(
            nq,
            "<http://example.org/s> <http://example.org/p> <http://example.org/o> .\n"
        );
    }

    #[test]
    fn test_quad_named_graph() {
        let quad = make_quad(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/o",
            Some("http://example.org/graph"),
        );
        let nq = write_nquads([&quad]).unwrap();
        assert_eq!(
            nq,
            "<http://example.org/s> <http://example.org/p> <http://example.org/o> <http://example.org/graph> .\n"
        );
    }

    #[test]
    fn test_quad_blank_node_graph() {
        let triple = Triple::new(
            Subject::Iri(Iri::new_unchecked("http://example.org/s")),
            Predicate::new_unchecked("http://example.org/p"),
            Object::Iri(Iri::new_unchecked("http://example.org/o")),
        );
        let quad = Quad::in_named_graph(triple, BlankNode::new("g1"));
        let nq = write_nquads([&quad]).unwrap();
        assert!(nq.contains("_:g1 ."));
    }

    #[test]
    fn test_quad_with_literal() {
        let triple = Triple::new(
            Subject::Iri(Iri::new_unchecked("http://example.org/s")),
            Predicate::new_unchecked("http://example.org/p"),
            Object::Literal(Literal::with_language("hello", "en").unwrap()),
        );
        let quad = Quad::in_named_graph(triple, Iri::new_unchecked("http://example.org/g"));
        let nq = write_nquads([&quad]).unwrap();
        assert!(nq.contains("\"hello\"@en"));
        assert!(nq.contains("<http://example.org/g>"));
    }

    #[test]
    fn test_multiple_quads() {
        let quads = vec![
            make_quad(
                "http://example.org/s1",
                "http://example.org/p",
                "http://example.org/o1",
                Some("http://example.org/g1"),
            ),
            make_quad(
                "http://example.org/s2",
                "http://example.org/p",
                "http://example.org/o2",
                Some("http://example.org/g2"),
            ),
            make_quad(
                "http://example.org/s3",
                "http://example.org/p",
                "http://example.org/o3",
                None,
            ),
        ];
        let nq = write_nquads(&quads).unwrap();
        let lines: Vec<_> = nq.lines().collect();
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn test_streaming_quads() {
        let quads = vec![
            make_quad(
                "http://example.org/s1",
                "http://example.org/p",
                "http://example.org/o1",
                Some("http://example.org/g"),
            ),
            make_quad(
                "http://example.org/s2",
                "http://example.org/p",
                "http://example.org/o2",
                Some("http://example.org/g"),
            ),
        ];

        let mut buf = Vec::new();
        let count = write_nquads_streaming(&mut buf, &quads).unwrap();

        assert_eq!(count, 2);
    }
}
