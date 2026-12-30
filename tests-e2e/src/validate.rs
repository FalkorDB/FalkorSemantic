//! Cases for `RDF.VALIDATE`.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::turtle_triples;
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    validation_reports_a_missing_name,
    validation_reads_stored_terms_lists_and_paths,
    validation_can_read_shapes_from_a_named_graph,
    validation_can_read_data_from_a_named_graph,
    validation_errors_are_clear,
    validation_limits_the_size_of_terms,
];

const PREFIXES: &str = "\
    PREFIX sh: <http://www.w3.org/ns/shacl#>\n\
    PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\n\
    PREFIX : <http://example.org/>\n";

const PERSON: &str = ":PersonShape a sh:NodeShape ; sh:targetClass :Person ;
    sh:property [ sh:path :name ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] .";

fn validate(live: &mut Live, options: &[&str]) -> Result<(i64, i64, String), Failure> {
    let mut command = redis::cmd("RDF.VALIDATE");
    command.arg(live.graph()).arg(options);
    live.send(&command)
}

/// The focus nodes and constraints of the results, sorted
fn findings(report: &str) -> Result<Vec<String>, Failure> {
    let triples = turtle_triples(report).map_err(Failure::Wrong)?;
    let object = |subject: &str, name: &str| {
        let predicate = format!("<http://www.w3.org/ns/shacl#{name}>");
        let mut matching = triples.iter().filter(|triple| {
            triple.subject.to_string() == subject && triple.predicate.to_string() == predicate
        });
        matching.next().map(|triple| triple.object.to_string())
    };
    let results = triples
        .iter()
        .filter(|triple| triple.predicate.as_str() == "http://www.w3.org/ns/shacl#result");
    let mut found: Vec<_> = results
        .map(|triple| {
            let result = triple.object.to_string();
            let short = |name| {
                let text = object(&result, name).unwrap_or_default();
                text.replace("<http://www.w3.org/ns/shacl#", "")
                    .replace("<http://example.org/", ":")
                    .replace("ConstraintComponent", "")
                    .replace('>', "")
            };
            format!(
                "{} {}",
                short("focusNode"),
                short("sourceConstraintComponent")
            )
        })
        .collect();
    found.sort();
    Ok(found)
}

fn validation_reports_a_missing_name(live: &mut Live) -> Outcome {
    let turtle = format!("{PREFIXES}{PERSON} :Ann a :Person ; :name 'Ann' .");
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    let (conforms, results, report) = validate(live, &[])?;
    check_eq("valid data", &(1, 0), &(conforms, results))?;
    check_eq("valid data", &Vec::<String>::new(), &findings(&report)?)?;

    let turtle = format!("{PREFIXES}:Bob a :Person . :Cy a :Person ; :name 'C', 1 .");
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    let (conforms, results, report) = validate(live, &["FORMAT", "turtle"])?;
    check_eq("invalid data", &(0, 3), &(conforms, results))?;
    let expected = vec![":Bob MinCount", ":Cy Datatype", ":Cy MaxCount"];
    check_eq(
        "findings",
        &expected,
        &findings(&report)?.iter().map(|s| &**s).collect(),
    )?;
    let (_, _, xml) = validate(live, &["FORMAT", "rdf+xml"])?;
    check_eq("RDF/XML", &true, &xml.contains("ValidationReport"))
}

fn validation_reads_stored_terms_lists_and_paths(live: &mut Live) -> Outcome {
    let turtle = format!(
        "{PREFIXES}
        :S sh:targetSubjectsOf :size ; sh:property
            [ sh:path :size ; sh:in ( 'S' 'M' ) ],
            [ sh:path ( :part :size ) ; sh:minLength 1 ],
            [ sh:path [ sh:inversePath :part ] ; sh:maxCount 1 ],
            [ sh:path :label ; sh:languageIn ( 'en' ) ; sh:uniqueLang true ] ;
            sh:or ( [ sh:property [ sh:path :part ; sh:minCount 1 ] ]
                    [ sh:property [ sh:path :label ; sh:minCount 1 ] ] ) .
        :a :size 'S' ; :part [ :size '' ; :label 'x'@en ] .
        :b :size 'M' ; :label 'one'@en, 'two'@en, 'drei'@de .
        :c :size 'L' ."
    );
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    let (_, _, report) = validate(live, &[])?;
    let mut found = findings(&report)?;
    // The blank node has an empty size, which is not in the list.
    let blank = found.pop().unwrap_or_default();
    check_eq("blank node", &true, &blank.starts_with("_:"))?;
    check_eq("blank node", &true, &blank.ends_with(" In"))?;
    let expected = vec![
        ":a MinLength",
        ":b LanguageIn",
        ":b UniqueLang",
        ":c In",
        ":c Or",
    ];
    check_eq("findings", &expected, &found.iter().map(|s| &**s).collect())
}

fn validation_can_read_shapes_from_a_named_graph(live: &mut Live) -> Outcome {
    let trig = format!("{PREFIXES} :shapes {{ {PERSON} }} :Bob a :Person .");
    live.insert(&trig, &["FORMAT", "trig"])?;
    let (conforms, results, _) = validate(live, &[])?;
    check_eq("no shapes", &(1, 0), &(conforms, results))?;
    let (_, _, report) = validate(live, &["SHAPES", "http://example.org/shapes"])?;
    check_eq(
        "findings",
        &vec![":Bob MinCount".to_owned()],
        &findings(&report)?,
    )
}

fn validation_can_read_data_from_a_named_graph(live: &mut Live) -> Outcome {
    let shape = |name: &str| {
        format!("[] sh:targetClass :Person ; sh:property [ sh:path :{name} ; sh:minCount 1 ] .")
    };
    let trig = format!(
        "{PREFIXES} {} :Ann a :Person .
         :shapes {{ {} }}
         :data {{ {} :Bob a :Person ; :name 'B' }}
         :other {{ :Cy a :Person }}",
        shape("name"),
        shape("age"),
        shape("size")
    );
    live.insert(&trig, &["FORMAT", "trig"])?;
    let iri = |name: &str| format!("http://example.org/{name}");
    let (data, shapes, other) = (iri("data"), iri("shapes"), iri("other"));
    for (options, expected) in [
        (&[][..], &[":Ann MinCount"][..]),
        // The shapes are in the default graph without `SHAPES`.
        (&["GRAPH", &data], &[]),
        (&["graph", &other], &[":Cy MinCount"]),
        (&["GRAPH", &data, "SHAPES", &shapes], &[":Bob MinCount"]),
        (&["SHAPES", &shapes, "GRAPH", &other], &[":Cy MinCount"]),
        (&["GRAPH", &data, "SHAPES", &data], &[":Bob MinCount"]),
        (&["SHAPES", &data], &[":Ann MinCount"]),
    ] {
        let (conforms, results, report) = validate(live, options)?;
        let expected: Vec<_> = expected.iter().map(|&text| text.to_owned()).collect();
        let name = format!("{options:?}");
        check_eq(&name, &expected, &findings(&report)?)?;
        let count = expected.len() as i64;
        check_eq(&name, &(i64::from(count == 0), count), &(conforms, results))?;
    }
    let mut missing = redis::cmd("RDF.VALIDATE");
    missing.arg(live.graph()).arg("GRAPH").arg(iri("missing"));
    match live.send::<redis::Value>(&missing) {
        Err(error) if format!("{error:?}").contains("has no statements") => Ok(()),
        other => Err(Failure::Wrong(format!("a missing graph: {other:?}"))),
    }
}

fn validation_limits_the_size_of_terms(live: &mut Live) -> Outcome {
    // One node with a long IRI, and many statements about it
    let statements = |length: usize, end: &str| {
        let objects: Vec<_> = (0..80).map(|i| i.to_string()).collect();
        let subject = format!("http://e.org/{}", "x".repeat(length));
        format!(
            "<{subject}> <http://e.org/p> {} . {end}",
            objects.join(", ")
        )
    };
    live.insert(&statements(1000, "_:b <http://e.org/p> 'x'@en ."), &[])?;
    let (conforms, ..) = validate(live, &[])?;
    check_eq("a small graph", &1, &conforms)?;
    let too_large = |live: &mut Live, options: &[&str]| {
        let mut command = redis::cmd("RDF.VALIDATE");
        command.arg(live.graph()).arg(options);
        match live.send::<redis::Value>(&command) {
            Err(failure) if format!("{failure:?}").contains("67108864 characters") => Ok(()),
            other => Err(Failure::Wrong(format!("{other:?}"))),
        }
    };
    // The label of a blank node is a term too, as subject and as object.
    let label = format!("_:{}", "b".repeat(1 << 20));
    let lines: String = (0..34)
        .map(|i| format!("{label} <http://e.org/p{i}> {label} .\n"))
        .collect();
    live.insert(&lines, &["FORMAT", "ntriples"])?;
    too_large(live, &[])?;
    live.cypher_setup("MATCH (n:BlankNode) WHERE size(n.uri) > 1000 DELETE n")?;
    let large = statements(1 << 20, "");
    let named = format!("GRAPH <http://e.org/it's> {{ {large} }}");
    live.insert(&named, &["FORMAT", "trig"])?;
    // Only the graphs that the command reads count.
    let (conforms, ..) = validate(live, &[])?;
    check_eq("a small graph beside a large one", &1, &conforms)?;
    too_large(live, &["SHAPES", "http://e.org/it's"])?;
    live.insert(&large, &[])?;
    too_large(live, &[])
}

fn validation_errors_are_clear(live: &mut Live) -> Outcome {
    let turtle = format!("{PREFIXES} :S sh:targetNode :a ; sh:minCount 1 .");
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    for options in [
        &[][..],
        &["FORMAT", "json"],
        &["FORMAT"],
        &["SHAPES", "x> { } #"],
        // Valid as a query, but not as an IRI
        &["SHAPES", "urn:x> { ?s ?p ?o } } LIMIT 1 #"],
        &["SHAPES", "../a:b"],
        &["GRAPH"],
        &["GRAPH", "x> { } #"],
        &["DEPTH", "1"],
    ] {
        let mut command = redis::cmd("RDF.VALIDATE");
        command.arg(live.graph()).arg(options);
        live.expect_error(&command)?;
    }
    Ok(())
}
