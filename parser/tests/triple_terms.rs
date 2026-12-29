//! The triple terms of RDF 1.2 in each format

use falkorsemantic_parser::export::{write_jsonld, write_nquads, write_ntriples, write_turtle};
use falkorsemantic_parser::formats::{parse_jsonld, parse_nquads, parse_ntriples, parse_trig};
use falkorsemantic_parser::rdf::serializer::{
    JsonLdSerializer, NQuadsSerializer, NTriplesSerializer, SerializerResult, TripleSerializer,
    TurtleSerializer,
};
use falkorsemantic_parser::rdf::{Object, Quad, Triple};
use falkorsemantic_parser::results::{
    construct_to_rdf_json, construct_to_turtle, select_to_csv, select_to_json, select_to_tsv,
    select_to_xml, Binding, ConstructResults, RdfXmlResultsWriter, SelectResults, Term,
};
use falkorsemantic_parser::TurtleParser;

const TERMS: [&str; 6] = [
    "<<( <urn:s> <urn:p> <urn:o> )>>",
    r#"<<( <urn:s> <urn:p> "a \" \\ \n )>> <<( " )>>"#,
    r#"<<( <urn:s> <urn:p> ""@en-gb )>>"#,
    r#"<<( <urn:s> <urn:p> "01"^^<http://www.w3.org/2001/XMLSchema#integer> )>>"#,
    r#"<<( <urn:s> <urn:p> <<( <urn:s> <urn:p> <<( <urn:é> <urn:p> "x" )>> )>> )>>"#,
    "<<( _:a <urn:p> <<( <urn:s> <urn:p> _:b )>> )>>",
];

fn triple(term: &str) -> Triple {
    let mut triples = parse_ntriples(&format!("<urn:a> <urn:q> {term} .")).unwrap();
    assert_eq!(triples.len(), 1);
    triples.remove(0)
}

fn serialize(mut serializer: impl TripleSerializer, triple: &Triple) -> SerializerResult<String> {
    let mut output = Vec::new();
    serializer.serialize_triples([triple].into_iter(), &mut output)?;
    serializer.finish(&mut output)?;
    Ok(String::from_utf8(output).unwrap())
}

/// A triple with other labels for its blank nodes
fn relabel(mut triple: Triple) -> Triple {
    let mut count = 0;
    triple.for_each_blank_node(&mut |node| {
        count += 1;
        *node = falkorsemantic_parser::rdf::BlankNode::new(format!("n{count}"));
    });
    triple
}

#[test]
fn keys_keep_the_term() {
    for text in TERMS {
        let triple = triple(text);
        let term = triple.object.as_triple().unwrap();
        assert_eq!(Triple::from_term_key(&term.term_key()).as_ref(), Some(term));
    }
    // Graphs store the key, so it must stay the same.
    let term = triple(r#"<<( <urn:s> <urn:p> "a\"\n"@EN )>>"#);
    let term = term.object.as_triple().unwrap();
    assert_eq!(term.term_key(), "<<( <urn:s> <urn:p> \"a\"\n\"@en )>>");
    let term = triple(r#"<<( <urn:s> <urn:p> "a" )>>"#);
    assert_eq!(
        term.object.as_triple().unwrap().term_key(),
        r#"<<( <urn:s> <urn:p> "a"^^<http://www.w3.org/2001/XMLSchema#string> )>>"#
    );
    let deep = |n: usize| {
        let inner = "<<( <s> <p> ".repeat(n) + "<o>" + &" )>>".repeat(n);
        Triple::from_term_key(&inner)
    };
    assert_eq!(deep(32).unwrap().nesting(), 31);
    assert!(deep(128).is_some() && deep(100_000).is_none());
    for text in [
        "",
        "<<(  )>>",
        "<<( <s> <p> )>>",
        "<<( <s> <p> x )>>",
        "<<( s <p> <o> )>>",
    ] {
        assert_eq!(Triple::from_term_key(text), None, "{text}");
    }
}

#[test]
fn written_terms_can_be_read() {
    for text in TERMS {
        let triple = triple(text);
        let expected = relabel(triple.clone());
        let turtle = |text: &str| TurtleParser::new().parse(text).unwrap().remove(0);
        let n_triples = |text: &str| parse_ntriples(text).unwrap().remove(0);
        let quad = |text: &str| parse_nquads(text).unwrap().remove(0).triple;
        let quads = [Quad::in_default_graph(triple.clone())];
        let results = ConstructResults::with_triples(vec![triple.clone()]);
        for read in [
            n_triples(&write_ntriples([&triple]).unwrap()),
            n_triples(&serialize(NTriplesSerializer::new(), &triple).unwrap()),
            quad(&write_nquads(&quads).unwrap()),
            quad(&{
                let mut output = Vec::new();
                NQuadsSerializer::new()
                    .write_quad(&quads[0], &mut output)
                    .unwrap();
                String::from_utf8(output).unwrap()
            }),
            turtle(&write_turtle([&triple]).unwrap()),
            turtle(&serialize(TurtleSerializer::new(), &triple).unwrap()),
            turtle(&construct_to_turtle(&results).unwrap()),
            parse_trig(&write_turtle([&triple]).unwrap())
                .unwrap()
                .remove(0)
                .triple,
        ] {
            assert_eq!(relabel(read), expected);
        }
    }
}

#[test]
fn formats_without_triple_terms_give_an_error() {
    let triple = triple(TERMS[0]);
    let results = ConstructResults::with_triples(vec![triple.clone()]);
    let xml = {
        use falkorsemantic_parser::results::RdfResultsWriter;
        RdfXmlResultsWriter.write_rdf(&results, &mut Vec::new())
    };
    for error in [
        write_jsonld([&triple]).unwrap_err().to_string(),
        serialize(JsonLdSerializer::new(), &triple)
            .unwrap_err()
            .to_string(),
        construct_to_rdf_json(&results).unwrap_err().to_string(),
        xml.unwrap_err().to_string(),
    ] {
        assert!(error.contains("cannot represent a triple term"), "{error}");
    }
}

#[test]
fn results_have_triple_terms() {
    let object = triple(r#"<<( <urn:s> <urn:p> <<( _:b <urn:p> "x"@en )>> )>>"#).object;
    let term = Term::from(object.clone());
    assert_eq!((term.term_type(), term.value()), ("triple", ""));
    assert_eq!(Object::from(term.clone()), object);
    let Object::Triple(outer) = &object else {
        unreachable!()
    };
    let node = outer.blank_nodes()[0].label().to_owned();
    let mut results = SelectResults::with_variables(vec!["t".into()]);
    let mut binding = Binding::new();
    binding.insert("t".into(), term);
    results.add_binding(binding);
    let json = select_to_json(&results).unwrap();
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["t"],
        serde_json::json!({"type": "triple", "value": {
            "subject": {"type": "uri", "value": "urn:s"},
            "predicate": {"type": "uri", "value": "urn:p"},
            "object": {"type": "triple", "value": {
                "subject": {"type": "bnode", "value": node},
                "predicate": {"type": "uri", "value": "urn:p"},
                "object": {"type": "literal", "value": "x", "xml:lang": "en"},
            }},
        }})
    );
    let xml = select_to_xml(&results).unwrap();
    let inner = format!(
        "<triple><subject><bnode>{node}</bnode></subject><predicate><uri>urn:p</uri></predicate>\
         <object><literal xml:lang=\"en\">x</literal></object></triple>"
    );
    assert!(xml.contains(&format!("<object>{inner}</object>")), "{xml}");
    let text = format!("<<( <urn:s> <urn:p> <<( _:{node} <urn:p> \"x\"@en )>> )>>");
    assert_eq!(select_to_tsv(&results).unwrap(), format!("?t\n{text}\n"));
    let quoted = text.replace('"', "\"\"");
    assert_eq!(
        select_to_csv(&results).unwrap(),
        format!("t\n\"{quoted}\"\n")
    );
}

#[test]
fn deep_terms_are_errors() {
    let nested = |depth: usize| {
        let term = "<<( <urn:s> <urn:p> ".repeat(depth) + "<urn:o>" + &" )>>".repeat(depth);
        format!("# )>> <<(\n<urn:a> <urn:q#'> {term} .")
    };
    assert!(parse_ntriples(&nested(32)).is_ok());
    for depth in [34, 100_000] {
        for error in [
            parse_ntriples(&nested(depth)).unwrap_err().to_string(),
            TurtleParser::new()
                .parse(&nested(depth))
                .unwrap_err()
                .to_string(),
            parse_trig(&nested(depth)).unwrap_err().to_string(),
            parse_nquads(&nested(depth)).unwrap_err().to_string(),
        ] {
            assert!(error.contains("nested more than 32 levels"), "{error}");
        }
    }
    // The time to check this is linear, or it would take hours.
    let open = format!("{}{}", "<<(".repeat(33), "<".repeat(1_000_000));
    assert!(TurtleParser::new().parse(&open).is_err());
    // Text is not nesting, and terms one after another are not either.
    let flat = format!("<urn:a> <urn:q> '''{}''' .", "<<( ' \\' ".repeat(100));
    assert_eq!(TurtleParser::new().parse(&flat).unwrap().len(), 1);
    let many = format!("{} .\n", TERMS[0])
        .repeat(100)
        .replace("<<(", "<urn:a> <urn:q> <<(");
    assert_eq!(parse_ntriples(&many).unwrap().len(), 100);
}

#[test]
fn base_directions_are_errors_except_in_jsonld() {
    let error = parse_ntriples(r#"<urn:a> <urn:p> "x"@en--ltr ."#).unwrap_err();
    assert!(error.to_string().contains("base direction"), "{error}");
    let quads = parse_jsonld(
        r#"{"@id": "urn:a", "urn:p": {"@value": "x", "@language": "en", "@direction": "ltr"}}"#,
        None,
        None,
        |_| Err::<String, _>("no contexts".into()),
    )
    .unwrap();
    assert_eq!(quads[0].triple, {
        let text = r#"<urn:a> <urn:p> "x"@en ."#;
        parse_ntriples(text).unwrap().remove(0)
    });
}
