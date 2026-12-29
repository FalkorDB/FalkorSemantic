//! Cases for the triple terms of RDF 1.2, `<<( subject predicate object )>>`.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, diff, select, RowOrder, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    triple_terms_are_stored_and_matched,
    triple_terms_keep_every_kind_of_term,
    triple_terms_link_blank_nodes,
    triple_terms_are_written_in_each_format,
    triple_terms_can_be_deleted,
    triple_terms_can_be_updated,
    hidden_parts_of_triple_terms_are_not_counted,
    triple_terms_are_ends_of_paths,
    updates_cannot_nest_triple_terms_without_limit,
    blank_nodes_in_triple_terms_are_new_for_each_solution,
    triple_terms_are_bulk_inserted,
    triple_terms_in_named_graphs_are_separate,
    triple_terms_are_no_subjects_of_inferred_statements,
    base_directions_are_errors,
];

const PREFIX: &str = "PREFIX : <urn:>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";

fn load(live: &mut Live, turtle: &str) -> Outcome {
    live.load(&format!("{PREFIX}{turtle}"))
}

fn expect(live: &mut Live, query: &str, vars: &[&str], rows: &[&[&str]]) -> Outcome {
    live.expect(&format!("{PREFIX}{query}"), &select(vars, rows))
}

fn triple_terms_are_stored_and_matched(live: &mut Live) -> Outcome {
    load(
        live,
        ":ann :says <<( :bob :age 42 )>>, <<( :bob :likes :tea )>> .
         :bob :age 42 {| :source :census |} .
         :note rdf:reifies <<( :ann :says <<( :bob :age 42 )>> )>> .",
    )?;
    let term = "<<( <urn:bob> <urn:age> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> )>>";
    expect(
        live,
        "SELECT ?t { ?t :says <<( :bob :age 42 )>> }",
        &["t"],
        &[&["<urn:ann>"]],
    )?;
    expect(
        live,
        "SELECT ?p ?o { :ann :says <<( :bob ?p ?o )>> FILTER(isIRI(?o)) }",
        &["p", "o"],
        &[&["<urn:likes>", "<urn:tea>"]],
    )?;
    expect(
        live,
        "SELECT ?by ?t ?age { ?note rdf:reifies <<( ?by :says ?t )>> BIND(OBJECT(?t) + 1 AS ?age) }",
        &["by", "t", "age"],
        &[&["<urn:ann>", term, "\"43\"^^<http://www.w3.org/2001/XMLSchema#integer>"]],
    )?;
    expect(
        live,
        "SELECT ?source { :bob :age 42 {| :source ?source |} }",
        &["source"],
        &[&["<urn:census>"]],
    )?;
    // The same variable twice, and one that the rest of the pattern binds
    expect(
        live,
        "SELECT ?x { :ann :says <<( ?x :likes ?x )>> }",
        &["x"],
        &[],
    )?;
    expect(
        live,
        "SELECT ?x { ?x :age 42 . :ann :says <<( ?x :likes :tea )>> }",
        &["x"],
        &[&["<urn:bob>"]],
    )?;
    expect(
        live,
        "SELECT (COUNT(DISTINCT ?t) AS ?n) { ?s ?p ?t FILTER(isTRIPLE(?t)) }",
        &["n"],
        &[&["\"3\"^^<http://www.w3.org/2001/XMLSchema#integer>"]],
    )?;
    // A statement in a triple term is not a statement of the graph.
    live.expect(&format!("{PREFIX}ASK {{ :bob :likes :tea }}"), &ask(false))
}

fn triple_terms_keep_every_kind_of_term(live: &mut Live) -> Outcome {
    let terms = [
        r#""quote \" and \\ and \n )>> <<( ""#,
        r#""'""#,
        r#""""#,
        r#""hallo"@de-at"#,
        r#""1.50"^^<http://www.w3.org/2001/XMLSchema#decimal>"#,
        "<urn:é>",
        r#"<<( <urn:x> <urn:y> "z" )>>"#,
    ];
    for term in terms {
        live.insert(
            &format!("<urn:a> <urn:p> <<( <urn:s> <urn:q> {term} )>> ."),
            &["FORMAT", "ntriples"],
        )?;
    }
    let rows: Vec<Vec<&str>> = terms.iter().map(|term| vec![*term]).collect();
    live.expect(
        "SELECT ?o { <urn:a> <urn:p> <<( <urn:s> <urn:q> ?o )>> }",
        &select(&["o"], &rows),
    )?;
    live.expect(
        "SELECT ?o { <urn:a> <urn:p> ?t BIND(OBJECT(?t) AS ?o) \
         FILTER(sameTerm(?t, TRIPLE(<urn:s>, <urn:q>, ?o))) }",
        &select(&["o"], &rows),
    )?;
    for term in terms {
        live.expect(
            &format!("SELECT ?s {{ ?s <urn:p> <<( <urn:s> <urn:q> {term} )>> }}"),
            &select(&["s"], &[["<urn:a>"]]),
        )?;
    }
    Ok(())
}

fn triple_terms_link_blank_nodes(live: &mut Live) -> Outcome {
    load(
        live,
        "_:x :name 'Ann' . :a :says <<( _:x :knows _:y )>> . _:y :name 'Bob' .",
    )?;
    expect(
        live,
        "SELECT ?x ?y { :a :says <<( ?s :knows ?o )>> . ?s :name ?x . ?o :name ?y }",
        &["x", "y"],
        &[&["\"Ann\"", "\"Bob\""]],
    )
}

fn triple_terms_are_written_in_each_format(live: &mut Live) -> Outcome {
    let term = "<<( <urn:s> <urn:p> \"a\\r\\\"b\\\"\"@en )>>";
    live.insert(
        &format!("<urn:a> <urn:q> {term} ."),
        &["FORMAT", "ntriples"],
    )?;
    let mut run = |query: &str, format: &str| {
        let mut command = redis::cmd("RDF.QUERY");
        command
            .arg(live.graph())
            .arg(query)
            .arg(&["FORMAT", format]);
        live.send::<String>(&command)
    };
    let graph = "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }";
    let turtle = run(graph, "turtle")?;
    let written: Result<Vec<_>, _> = oxttl::TurtleParser::new().for_slice(&turtle).collect();
    let written = written.map_err(|e| Failure::Wrong(format!("{e}: {turtle}")))?;
    let written: Vec<_> = written.iter().map(ToString::to_string).collect();
    check_eq("turtle", &vec![format!("<urn:a> <urn:q> {term}")], &written)?;
    let rows = "SELECT ?o { ?s ?p ?o }";
    let expected = select(&["o"], &[&[term]]);
    for actual in [
        SparqlResults::from_json(&run(rows, "json")?),
        SparqlResults::from_xml(&run(rows, "xml")?),
    ] {
        let actual = actual.map_err(Failure::Wrong)?;
        if let Some(difference) = diff(&expected, &actual, RowOrder::Any) {
            return Err(Failure::Wrong(difference));
        }
    }
    check_eq("tsv", &format!("?o\n{term}\n"), &run(rows, "tsv")?)?;
    match run(graph, "rdf+json") {
        Err(Failure::Wrong(error)) if error.contains("cannot represent a triple term") => Ok(()),
        other => Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    }
}

fn hidden_parts_of_triple_terms_are_not_counted(live: &mut Live) -> Outcome {
    load(
        live,
        ":a :says <<( :s1 :p :o )>>, <<( :s2 :p :o )>> . :b :q 1 . :c :q 1 .",
    )?;
    for (pattern, count) in [
        ("<urn:a> <urn:says> <<( _:x <urn:p> <urn:o> )>>", 1),
        ("<urn:a> <urn:says> <<( ?x <urn:p> <urn:o> )>>", 2),
        ("_:x <urn:q> 1", 1),
        ("?x <urn:q> 1", 2),
    ] {
        let count = format!("\"{count}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
        let query = format!("SELECT (COUNT(DISTINCT *) AS ?n) {{ {pattern} }}");
        live.expect(&query, &select(&["n"], &[&[&count]]))?;
    }
    Ok(())
}

fn triple_terms_are_ends_of_paths(live: &mut Live) -> Outcome {
    // A path without a step connects a term to itself, even if it is not in the graph.
    load(live, ":a :p <<( :s :q 1 )>> .")?;
    let one = "<<( <urn:s> <urn:q> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> )>>";
    let other = "<<( <urn:s> <urn:q> <urn:o> )>>";
    for query in [
        "SELECT ?x { ?x :p* <<( :s :q :o )>> }",
        "SELECT ?x { <<( :s :q :o )>> :p* ?x }",
    ] {
        expect(live, query, &["x"], &[&[other]])?;
    }
    let ends = "SELECT ?x { ?x :p* <<( :s :q 1 )>> }";
    expect(live, ends, &["x"], &[&["<urn:a>"], &[one]])?;
    let with_variable = "SELECT ?x ?o { ?x :p+ <<( :s :q ?o )>> }";
    let number = "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>";
    expect(live, with_variable, &["x", "o"], &[&["<urn:a>", number]])
}

fn updates_cannot_nest_triple_terms_without_limit(live: &mut Live) -> Outcome {
    // Two brackets for each term, as much as a query can have
    let (open, close) = ("<<( <urn:s> <urn:p> ".repeat(31), " )>>".repeat(31));
    let nested = format!("INSERT DATA {{ <urn:a> <urn:q> {open}1{close} }}");
    let update = |live: &mut Live, text: &str| {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(live.graph()).arg(text).arg("CREATE");
        live.send::<redis::Value>(&command)
    };
    update(live, &nested)?;
    let deeper = "DELETE { ?s ?p ?old } INSERT { ?s ?p ?new } WHERE { ?s ?p ?old BIND(TRIPLE(?s, ?p, ?old) AS ?new) }";
    let template = "INSERT { ?s ?p <<( ?s ?p ?old )>> } WHERE { ?s ?p ?old }";
    update(live, deeper)?;
    for text in [deeper, template] {
        match update(live, text) {
            Err(Failure::Wrong(error)) if error.contains("more than 32 levels deep") => {}
            other => {
                return Err(Failure::Wrong(format!(
                    "expected an error for {text}, got {other:?}"
                )))
            }
        }
    }
    // A single operation can put many terms into each other, too.
    let chain: String = (0..140)
        .map(|i| format!("BIND(TRIPLE(<urn:s>, <urn:p>, ?t{i}) AS ?t{}) ", i + 1))
        .collect();
    for (command, text) in [
        (
            "RDF.UPDATE",
            format!("INSERT {{ <urn:a> <urn:b> ?t140 }} WHERE {{ BIND(1 AS ?t0) {chain} }}"),
        ),
        (
            "RDF.QUERY",
            format!("SELECT ?t140 {{ BIND(1 AS ?t0) {chain} }}"),
        ),
    ] {
        let mut command = redis::cmd(command);
        command.arg(live.graph()).arg(text);
        match live.send::<redis::Value>(&command) {
            Err(Failure::Wrong(error)) if error.contains("nested too deep") => {}
            other => return Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
        }
    }
    // Memory counts, and not only the text.
    let (open, close) = ("<<( <a:> <a:> ".repeat(24), " )>>".repeat(24));
    let mut construct = redis::cmd("RDF.QUERY");
    construct.arg(live.graph()).arg(format!(
        "CONSTRUCT {{ ?s <a:> {open}1{close} }} WHERE {{ VALUES ?s {{ {} }} }}",
        (0..9_000).map(|i| format!("<a:{i}> ")).collect::<String>()
    ));
    match live.send::<redis::Value>(&construct) {
        Err(Failure::Wrong(error)) if error.contains("CONSTRUCT exceeds 16 MiB") => {}
        other => return Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    }
    let count = select(
        &["n"],
        &[&["\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"]],
    );
    live.expect("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }", &count)
}

fn blank_nodes_in_triple_terms_are_new_for_each_solution(live: &mut Live) -> Outcome {
    load(live, ":a :p :b .")?;
    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT { <urn:a> <urn:q> <<( _:b <urn:p> 1 )>> } WHERE { VALUES ?x { 1 2 } }")
        .arg(&["FORMAT", "turtle"]);
    let turtle = live.send::<String>(&command)?;
    let statements: Result<Vec<_>, _> = oxttl::TurtleParser::new().for_slice(&turtle).collect();
    let statements = statements.map_err(|e| Failure::Wrong(format!("{e}: {turtle}")))?;
    let mut nodes = std::collections::HashSet::new();
    for statement in &statements {
        check_eq(
            "subject",
            &"<urn:a>".to_owned(),
            &statement.subject.to_string(),
        )?;
        check_eq(
            "predicate",
            &"<urn:q>",
            &statement.predicate.to_string().as_str(),
        )?;
        let oxrdf::Term::Triple(term) = &statement.object else {
            return Err(Failure::Wrong(format!("no triple term: {statement}")));
        };
        check_eq(
            "inner predicate",
            &"<urn:p>",
            &term.predicate.to_string().as_str(),
        )?;
        check_eq(
            "inner object",
            &oxrdf::Literal::from(1).into(),
            &term.object,
        )?;
        if term.subject.is_blank_node() {
            nodes.insert(&term.subject);
        }
    }
    check_eq(
        "statements and new nodes",
        &(2, 2),
        &(statements.len(), nodes.len()),
    )
}

fn triple_terms_can_be_deleted(live: &mut Live) -> Outcome {
    load(
        live,
        ":a :p <<( :s :q 'x' )>>, <<( :s :q 'y' )>>, <<( _:b :q :o )>> .",
    )?;
    let deleted = live.delete(["<urn:a>", "*", "<<( <urn:s> <urn:q> \"x\" )>>"])?;
    check_eq("deleted statements", &1, &deleted)?;
    expect(
        live,
        "SELECT ?o { :a :p <<( :s :q ?o )>> }",
        &["o"],
        &[&["\"y\""]],
    )?;
    // The label that a query returns names the node.
    let rows = live.query(&format!(
        "{PREFIX}SELECT ?t {{ :a :p ?t FILTER(isBlank(SUBJECT(?t))) }}"
    ))?;
    let falkorsemantic_e2e_tests::results::SparqlResults::Select { rows, .. } = rows else {
        return Err(Failure::Wrong("expected rows".into()));
    };
    let term = rows[0][0].as_ref().map(ToString::to_string);
    let deleted = live.delete(["*", "*", &term.unwrap_or_default()])?;
    check_eq("deleted statements with a blank node", &1, &deleted)
}

fn triple_terms_can_be_updated(live: &mut Live) -> Outcome {
    load(live, ":s1 :p :o1 . :s2 :p :o2 .")?;
    live.update(&format!(
        "{PREFIX}INSERT {{ :log :has <<( ?s :p ?o )>> }} WHERE {{ ?s :p ?o }} ;
         DELETE DATA {{ :log :has <<( :s1 :p :o1 )>> }} ;
         INSERT DATA {{ :log :has <<( :a :b <<( :c :d 1 )>> )>> }}"
    ))?;
    expect(
        live,
        "SELECT ?s { :log :has ?t BIND(SUBJECT(?t) AS ?s) }",
        &["s"],
        &[&["<urn:s2>"], &["<urn:a>"]],
    )?;
    live.update(&format!(
        "{PREFIX}DELETE {{ ?l :has ?t }} WHERE {{ ?l :has ?t . FILTER(SUBJECT(?t) = :a) }}"
    ))?;
    live.update(&format!(
        "{PREFIX}DELETE WHERE {{ :log :has <<( ?s :p :o2 )>> }}"
    ))?;
    live.expect(&format!("{PREFIX}ASK {{ :log :has ?t }}"), &ask(false))
}

fn triple_terms_are_bulk_inserted(live: &mut Live) -> Outcome {
    let data = format!(
        "{PREFIX}:a :says <<( _:x :q 1 )>> .\n:b :says <<( _:x :q 1 )>> .\n_:x :name 'X' .\n"
    );
    for batch in [1, 100] {
        live.bulk_insert("ttl", &data, batch)?;
    }
    expect(
        live,
        "SELECT ?who ?name { ?who :says <<( ?x :q 1 )>> . ?x :name ?name }",
        &["who", "name"],
        &[
            &["<urn:a>", "\"X\""],
            &["<urn:a>", "\"X\""],
            &["<urn:b>", "\"X\""],
            &["<urn:b>", "\"X\""],
        ],
    )
}

fn triple_terms_in_named_graphs_are_separate(live: &mut Live) -> Outcome {
    live.insert(
        "<urn:a> <urn:p> <<( <urn:s> <urn:q> <urn:o> )>> <urn:g> .",
        &["FORMAT", "nquads"],
    )?;
    expect(
        live,
        "SELECT ?g ?s { GRAPH ?g { :a :p <<( ?s :q :o )>> } }",
        &["g", "s"],
        &[&["<urn:g>", "<urn:s>"]],
    )?;
    live.expect(&format!("{PREFIX}ASK {{ :a :p ?t }}"), &ask(false))
}

fn triple_terms_are_no_subjects_of_inferred_statements(live: &mut Live) -> Outcome {
    load(
        live,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         PREFIX owl: <http://www.w3.org/2002/07/owl#>
         :says rdfs:range :Claim ; a owl:SymmetricProperty .
         :a :says <<( :s :q :o )>>, :b .",
    )?;
    let mut command = redis::cmd("RDF.INFER");
    command.arg(live.graph()).arg(&["RDFS", "OWL"]);
    // :b a :Claim . :a a :Claim . :b :says :a .
    let [_, inserted]: [i64; 2] = live.send(&command)?;
    check_eq("new statements", &3, &inserted)?;
    live.expect("ASK { ?s ?p ?o FILTER(isTRIPLE(?s)) }", &ask(false))
}

fn base_directions_are_errors(live: &mut Live) -> Outcome {
    load(live, ":a :p :b .")?;
    for (command, text) in [
        ("RDF.INSERT", "<urn:a> <urn:p> \"x\"@en--ltr ."),
        ("RDF.QUERY", "SELECT ('x'@en--ltr AS ?x) {}"),
    ] {
        let mut command = redis::cmd(command);
        command.arg(live.graph()).arg(text);
        match live.send::<redis::Value>(&command) {
            Err(Failure::Wrong(error)) if error.contains("base direction") => {}
            other => return Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
        }
    }
    Ok(())
}
