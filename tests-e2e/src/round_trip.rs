//! Exact round trips for the areas where the module has given wrong answers:
//! insert RDF, then check what SPARQL returns and what a delete leaves.
//!
//! Each case checks one behaviour, so a known failure cannot hide another.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, diff, select, RowOrder, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    // Constant and variable predicates (#138)
    constant_predicate_binds_subject_and_object,
    variable_predicate_binds_full_iris,
    reordered_bgp_preserves_predicate_join,
    ask_is_true_for_a_present_statement,
    ask_is_false_for_an_absent_statement,
    // Literals, repeated values and colliding predicates (#174)
    literals_and_colliding_predicates_survive_insertion,
    predicates_that_sanitize_alike_stay_apart,
    typed_literals_keep_their_lexical_forms,
    turtle_number_shorthand_keeps_its_lexical_form,
    deleting_one_colliding_predicate_keeps_the_other,
    // ORPHANS (#175)
    orphans_leaves_unrelated_statements,
    orphans_without_a_match_deletes_nothing,
    orphans_removes_a_subject_with_no_statement_left,
    // Deleting one of several values (#176)
    deleting_one_literal_keeps_its_siblings,
    deleting_one_type_keeps_the_others,
    // Named graphs (#177)
    trig_default_graph_query_sees_only_the_default_graph,
    trig_graph_variable_binds_each_named_graph,
    trig_graph_iri_scopes_the_query,
    trig_absent_graph_is_empty,
    trig_delete_in_one_graph_keeps_the_other,
    nquads_insert_keeps_graphs_apart,
    nquads_bulk_insert_keeps_graphs_apart,
    // Classes that share a local name (#178)
    select_separates_classes_with_one_local_name,
    ask_separates_classes_with_one_local_name,
    ask_rejects_a_class_that_shares_only_the_local_name,
    type_lookup_returns_the_full_class_iri,
    type_joins_with_a_literal,
    // Several subjects per insert (#179)
    insert_keeps_subjects_apart,
    atomic_insert_keeps_subjects_apart,
    atomic_insert_keeps_a_shared_target,
    bulk_turtle_batch_1_keeps_subjects_apart,
    bulk_turtle_batch_2_keeps_subjects_apart,
    bulk_ntriples_batch_1_keeps_subjects_apart,
    bulk_ntriples_batch_2_keeps_subjects_apart,
    // Terms in query results (#180)
    blank_nodes_link_rows,
    language_and_datatype_survive_projection,
    optional_without_a_match_is_unbound,
    lang_and_datatype_functions_project_terms,
    union_keeps_duplicate_rows,
    order_by_iri_with_limit,
    order_by_literal,
    projected_decimal_keeps_its_datatype,
    projected_boolean_keeps_its_datatype,
];

// ---------------------------------------------------------------------------
// Constant and variable predicates (#138)
// ---------------------------------------------------------------------------

const PEOPLE: &str = r#"
    <urn:a> <urn:knows> <urn:b> ; <urn:name> "A" .
    <urn:b> <urn:name> "B" .
"#;

fn reordered_bgp_preserves_predicate_join(live: &mut Live) -> Outcome {
    live.load(
        r#"
            <urn:alice> <urn:knows> <urn:bob> .
            <urn:alice> <urn:likes> <urn:tea> .
            <urn:knows> <urn:label> "Knows" .
            <urn:likes> <urn:label> "Likes" .
            <urn:alice> <urn:matched> <urn:bob> .
        "#,
    )?;
    live.expect(
        "SELECT ?s ?p ?o WHERE {
            ?p <urn:label> ?label .
            ?s ?p ?o .
            <urn:alice> <urn:matched> ?o .
        }",
        &select(
            &["s", "p", "o"],
            &[["<urn:alice>", "<urn:knows>", "<urn:bob>"]],
        ),
    )
}

fn constant_predicate_binds_subject_and_object(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s ?o WHERE { ?s <urn:name> ?o }",
        &select(&["s", "o"], &[["<urn:a>", "\"A\""], ["<urn:b>", "\"B\""]]),
    )
}

fn variable_predicate_binds_full_iris(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?p ?o WHERE { <urn:a> ?p ?o }",
        &select(
            &["p", "o"],
            &[["<urn:knows>", "<urn:b>"], ["<urn:name>", "\"A\""]],
        ),
    )
}

fn ask_is_true_for_a_present_statement(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect("ASK { <urn:a> <urn:knows> <urn:b> }", &ask(true))
}

fn ask_is_false_for_an_absent_statement(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect("ASK { <urn:b> <urn:knows> <urn:a> }", &ask(false))
}

// ---------------------------------------------------------------------------
// Literals, repeated values and colliding predicates (#174)
// ---------------------------------------------------------------------------

fn literals_and_colliding_predicates_survive_insertion(live: &mut Live) -> Outcome {
    live.load(
        r#"@prefix ex: <https://example.org/> .
           @prefix alt: <https://other.example/> .
           ex:alice ex:name "Alice"@en, "אליס"@he ;
                    alt:name "Alice Smith" ;
                    ex:code "01"^^<http://www.w3.org/2001/XMLSchema#integer>,
                            "1"^^<http://www.w3.org/2001/XMLSchema#integer> ;
                    ex:uri "external identifier" ;
                    ex:isBlank "user supplied" ."#,
    )?;
    let alice = "<https://example.org/alice>";
    let code = "<https://example.org/code>";
    live.expect_statements(&[
        [alice, "<https://example.org/name>", "\"Alice\"@en"],
        [alice, "<https://example.org/name>", "\"אליס\"@he"],
        [alice, "<https://other.example/name>", "\"Alice Smith\""],
        [
            alice,
            code,
            "\"01\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ],
        [
            alice,
            code,
            "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ],
        [
            alice,
            "<https://example.org/uri>",
            "\"external identifier\"",
        ],
        [alice, "<https://example.org/isBlank>", "\"user supplied\""],
    ])
}

fn predicates_that_sanitize_alike_stay_apart(live: &mut Live) -> Outcome {
    live.load(
        r#"<urn:a> <https://example.org/first-name> "hyphen" ;
                   <https://example.org/first_name> "underscore" ."#,
    )?;
    live.expect_statements(&[
        ["<urn:a>", "<https://example.org/first-name>", "\"hyphen\""],
        [
            "<urn:a>",
            "<https://example.org/first_name>",
            "\"underscore\"",
        ],
    ])?;
    live.expect(
        "SELECT ?v WHERE { <urn:a> <https://example.org/first-name> ?v }",
        &select(&["v"], &[["\"hyphen\""]]),
    )
}

/// Equal numbers written differently are different literals.
const NUMBERS: [[&str; 1]; 3] = [
    ["\"01\"^^<http://www.w3.org/2001/XMLSchema#integer>"],
    ["\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"],
    ["\"1.0e0\"^^<http://www.w3.org/2001/XMLSchema#double>"],
];

fn typed_literals_keep_their_lexical_forms(live: &mut Live) -> Outcome {
    live.load(&format!(
        "<urn:a> <urn:size> {} .",
        NUMBERS.concat().join(", ")
    ))?;
    live.expect(
        "SELECT ?v WHERE { <urn:a> <urn:size> ?v }",
        &select(&["v"], &NUMBERS),
    )
}

fn turtle_number_shorthand_keeps_its_lexical_form(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:size> 01, 1, 1.0e0 .")?;
    live.expect(
        "SELECT ?v WHERE { <urn:a> <urn:size> ?v }",
        &select(&["v"], &NUMBERS),
    )
}

fn deleting_one_colliding_predicate_keeps_the_other(live: &mut Live) -> Outcome {
    live.create()?;
    live.load(r#"<urn:a> <https://one.example/name> "x" ; <https://two.example/name> "x" ."#)?;
    let deleted = live.delete(["<urn:a>", "<https://one.example/name>", "\"x\""])?;
    check_eq("statements deleted", &1, &deleted)?;
    live.expect_statements(&[["<urn:a>", "<https://two.example/name>", "\"x\""]])
}

// ---------------------------------------------------------------------------
// ORPHANS (#175)
// ---------------------------------------------------------------------------

const UNRELATED: &str = r#"
    <urn:a> <urn:knows> <urn:b> .
    <urn:c> <urn:knows> <urn:d> .
    <urn:e> <urn:name> "E" .
"#;

fn orphans_leaves_unrelated_statements(live: &mut Live) -> Outcome {
    live.create()?;
    live.load(UNRELATED)?;
    let deleted = live.delete_orphans(["<urn:a>", "<urn:knows>", "<urn:b>"], &[])?;
    check_eq("statements and nodes deleted", &[1, 2], &deleted)?;
    live.expect_statements(&[
        ["<urn:c>", "<urn:knows>", "<urn:d>"],
        ["<urn:e>", "<urn:name>", "\"E\""],
    ])
}

fn orphans_without_a_match_deletes_nothing(live: &mut Live) -> Outcome {
    live.create()?;
    live.load(UNRELATED)?;
    let deleted = live.delete_orphans(["<urn:a>", "<urn:knows>", "<urn:d>"], &[])?;
    check_eq("statements and nodes deleted", &[0, 0], &deleted)?;
    live.expect_statements(&[
        ["<urn:a>", "<urn:knows>", "<urn:b>"],
        ["<urn:c>", "<urn:knows>", "<urn:d>"],
        ["<urn:e>", "<urn:name>", "\"E\""],
    ])
}

/// The subject and its literal both lose their only statement.
fn orphans_removes_a_subject_with_no_statement_left(live: &mut Live) -> Outcome {
    live.create()?;
    live.load(r#"<urn:a> <urn:name> "A" ."#)?;
    let deleted = live.delete_orphans(["<urn:a>", "*", "*"], &[])?;
    check_eq("statements and nodes deleted", &[1, 2], &deleted)
}

// ---------------------------------------------------------------------------
// Deleting one of several values (#176)
// ---------------------------------------------------------------------------

fn deleting_one_literal_keeps_its_siblings(live: &mut Live) -> Outcome {
    live.create()?;
    live.load(r#"<urn:a> <urn:name> "A"@en, "A"@fr, "B" ."#)?;
    let deleted = live.delete(["<urn:a>", "<urn:name>", "\"A\"@en"])?;
    check_eq("statements deleted", &1, &deleted)?;
    live.expect_statements(&[
        ["<urn:a>", "<urn:name>", "\"A\"@fr"],
        ["<urn:a>", "<urn:name>", "\"B\""],
    ])
}

fn deleting_one_type_keeps_the_others(live: &mut Live) -> Outcome {
    let rdf_type = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
    live.create()?;
    live.load(
        "<urn:a> a <https://one.example/Person>, <https://two.example/Person>, \
         <https://one.example/Employee> .",
    )?;
    let deleted = live.delete(["<urn:a>", rdf_type, "<https://one.example/Person>"])?;
    check_eq("statements deleted", &1, &deleted)?;
    live.expect_statements(&[
        ["<urn:a>", rdf_type, "<https://two.example/Person>"],
        ["<urn:a>", rdf_type, "<https://one.example/Employee>"],
    ])
}

// ---------------------------------------------------------------------------
// Named graphs (#177)
// ---------------------------------------------------------------------------

/// One statement in two named graphs and another in the default graph.
const TRIG: &str = r#"
    <urn:s> <urn:p> "default" .
    <urn:g1> { <urn:s> <urn:p> <urn:o> . }
    <urn:g2> { <urn:s> <urn:p> <urn:o> . }
"#;

/// The same dataset as [`TRIG`].
const NQUADS: &str = r#"<urn:s> <urn:p> "default" .
<urn:s> <urn:p> <urn:o> <urn:g1> .
<urn:s> <urn:p> <urn:o> <urn:g2> .
"#;

fn insert_trig(live: &mut Live) -> Outcome {
    live.create()?;
    let [triples, _, errors] = live
        .insert(TRIG, &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    check_eq("triples and errors", &[3, 0], &[triples, errors]).map_err(Failure::in_setup)?;
    require_stored_named_graphs(live, &["urn:g1", "urn:g2"])
}

fn require_stored_named_graphs(live: &mut Live, expected: &[&str]) -> Outcome {
    let rows = live
        .cypher::<String>(
            "MATCH (:Resource {uri:'urn:s'})-[r:`rdf:named` {predicate:'urn:p'}]->\
             (:Resource {uri:'urn:o'}) RETURN r.graph ORDER BY r.graph",
        )
        .map_err(Failure::in_setup)?;
    let expected = expected.iter().map(|&iri| vec![iri.to_owned()]).collect();
    check_eq("stored named graphs", &expected, &rows).map_err(Failure::in_setup)
}

fn expect_graph_result(live: &mut Live, query: &str, expected: &SparqlResults) -> Outcome {
    let actual = live.query(query).map_err(Failure::in_setup)?;
    diff(expected, &actual, RowOrder::Any).map_or(Ok(()), |mismatch| {
        Err(Failure::Wrong(format!("{query}\n{mismatch}")))
    })
}

fn expect_both_named_graphs(live: &mut Live) -> Outcome {
    expect_graph_result(
        live,
        "SELECT ?g ?s ?o WHERE { GRAPH ?g { ?s <urn:p> ?o } }",
        &select(
            &["g", "s", "o"],
            &[
                ["<urn:g1>", "<urn:s>", "<urn:o>"],
                ["<urn:g2>", "<urn:s>", "<urn:o>"],
            ],
        ),
    )
}

fn trig_default_graph_query_sees_only_the_default_graph(live: &mut Live) -> Outcome {
    insert_trig(live)?;
    live.expect_statements(&[["<urn:s>", "<urn:p>", "\"default\""]])
}

fn trig_graph_variable_binds_each_named_graph(live: &mut Live) -> Outcome {
    insert_trig(live)?;
    expect_both_named_graphs(live)
}

fn trig_graph_iri_scopes_the_query(live: &mut Live) -> Outcome {
    insert_trig(live)?;
    expect_graph_result(
        live,
        "SELECT ?s ?o WHERE { GRAPH <urn:g1> { ?s <urn:p> ?o } }",
        &select(&["s", "o"], &[["<urn:s>", "<urn:o>"]]),
    )
}

fn trig_absent_graph_is_empty(live: &mut Live) -> Outcome {
    insert_trig(live)?;
    expect_graph_result(live, "ASK { GRAPH <urn:absent> { ?s ?p ?o } }", &ask(false))
}

fn trig_delete_in_one_graph_keeps_the_other(live: &mut Live) -> Outcome {
    insert_trig(live)?;
    let deleted = live
        .delete_in(["<urn:s>", "<urn:p>", "<urn:o>"], "urn:g1")
        .map_err(|error| {
            Failure::Broken(format!("named-graph DELETE returned no count: {error:?}"))
        })?;
    check_eq("statements deleted", &1, &deleted).map_err(Failure::in_setup)?;
    require_stored_named_graphs(live, &["urn:g2"])?;
    expect_graph_result(
        live,
        "SELECT ?g WHERE { GRAPH ?g { <urn:s> <urn:p> <urn:o> } }",
        &select(&["g"], &[["<urn:g2>"]]),
    )
}

fn nquads_insert_keeps_graphs_apart(live: &mut Live) -> Outcome {
    let [triples, _, errors] = live
        .insert(NQUADS, &["FORMAT", "nquads"])
        .map_err(Failure::in_setup)?;
    check_eq("triples and errors", &[3, 0], &[triples, errors]).map_err(Failure::in_setup)?;
    check_nquads_graphs(live)
}

fn nquads_bulk_insert_keeps_graphs_apart(live: &mut Live) -> Outcome {
    let counters = live
        .bulk_insert("nq", NQUADS, 1)
        .map_err(Failure::in_setup)?;
    check_eq("triples parsed", &3, &counters[0]).map_err(Failure::in_setup)?;
    check_nquads_graphs(live)
}

fn check_nquads_graphs(live: &mut Live) -> Outcome {
    require_stored_named_graphs(live, &["urn:g1", "urn:g2"])?;
    live.expect_statements(&[["<urn:s>", "<urn:p>", "\"default\""]])
        .map_err(Failure::in_setup)?;
    expect_both_named_graphs(live)
}

// ---------------------------------------------------------------------------
// Classes that share a local name (#178)
// ---------------------------------------------------------------------------

const TWO_PERSON_CLASSES: &str = r#"
    <urn:a> a <https://one.example/Person> ; <urn:name> "A" .
    <urn:b> a <https://two.example/Person> ; <urn:name> "B" .
"#;

fn select_separates_classes_with_one_local_name(live: &mut Live) -> Outcome {
    live.load(TWO_PERSON_CLASSES)?;
    for (class, subject) in [
        ("<https://one.example/Person>", "<urn:a>"),
        ("<https://two.example/Person>", "<urn:b>"),
    ] {
        live.expect(
            &format!("SELECT ?s WHERE {{ ?s a {class} }}"),
            &select(&["s"], &[[subject]]),
        )?;
    }
    Ok(())
}

fn ask_separates_classes_with_one_local_name(live: &mut Live) -> Outcome {
    live.load(TWO_PERSON_CLASSES)?;
    live.expect("ASK { <urn:a> a <https://one.example/Person> }", &ask(true))?;
    live.expect(
        "ASK { <urn:a> a <https://two.example/Person> }",
        &ask(false),
    )
}

fn ask_rejects_a_class_that_shares_only_the_local_name(live: &mut Live) -> Outcome {
    live.load(TWO_PERSON_CLASSES)?;
    live.expect("ASK { ?s a <https://three.example/Person> }", &ask(false))
}

fn type_lookup_returns_the_full_class_iri(live: &mut Live) -> Outcome {
    live.load(TWO_PERSON_CLASSES)?;
    live.expect(
        "SELECT ?class WHERE { <urn:b> a ?class }",
        &select(&["class"], &[["<https://two.example/Person>"]]),
    )
}

fn type_joins_with_a_literal(live: &mut Live) -> Outcome {
    live.load(TWO_PERSON_CLASSES)?;
    live.expect(
        "SELECT ?name WHERE { ?s a <https://two.example/Person> ; <urn:name> ?name }",
        &select(&["name"], &[["\"B\""]]),
    )
}

// ---------------------------------------------------------------------------
// Several subjects per insert (#179)
// ---------------------------------------------------------------------------

/// Two statements that share no term but the predicate. Valid as Turtle and as
/// N-Triples.
const TWO_SUBJECTS: &str = "<urn:a> <urn:knows> <urn:b> .\n<urn:c> <urn:knows> <urn:d> .\n";

fn expect_two_subjects(live: &mut Live) -> Outcome {
    live.expect_statements(&[
        ["<urn:a>", "<urn:knows>", "<urn:b>"],
        ["<urn:c>", "<urn:knows>", "<urn:d>"],
    ])
}

fn insert_keeps_subjects_apart(live: &mut Live) -> Outcome {
    let counters = live.insert(TWO_SUBJECTS, &["FORMAT", "turtle"])?;
    check_eq("triples, statements, errors", &[2, 2, 0], &counters)?;
    expect_two_subjects(live)
}

fn atomic_insert_keeps_subjects_apart(live: &mut Live) -> Outcome {
    let counters = live.insert(TWO_SUBJECTS, &["FORMAT", "turtle", "ATOMIC"])?;
    check_eq("triples, statements, errors", &[2, 2, 0], &counters)?;
    expect_two_subjects(live)
}

fn atomic_insert_keeps_a_shared_target(live: &mut Live) -> Outcome {
    let data = "<urn:c> <urn:knows> <urn:b> .\n<urn:a> <urn:knows> <urn:b> .";
    let counters = live.insert(data, &["FORMAT", "turtle", "ATOMIC"])?;
    check_eq("triples, statements, errors", &[2, 2, 0], &counters)?;
    live.expect_statements(&[
        ["<urn:a>", "<urn:knows>", "<urn:b>"],
        ["<urn:c>", "<urn:knows>", "<urn:b>"],
    ])
}

fn bulk_keeps_subjects_apart(live: &mut Live, extension: &str, batch: usize) -> Outcome {
    let [triples, statements, errors, _, _] = live.bulk_insert(extension, TWO_SUBJECTS, batch)?;
    check_eq(
        "triples, statements, errors",
        &[2, 2, 0],
        &[triples, statements, errors],
    )?;
    expect_two_subjects(live)
}

fn bulk_turtle_batch_1_keeps_subjects_apart(live: &mut Live) -> Outcome {
    bulk_keeps_subjects_apart(live, "ttl", 1)
}

fn bulk_turtle_batch_2_keeps_subjects_apart(live: &mut Live) -> Outcome {
    bulk_keeps_subjects_apart(live, "ttl", 2)
}

fn bulk_ntriples_batch_1_keeps_subjects_apart(live: &mut Live) -> Outcome {
    bulk_keeps_subjects_apart(live, "nt", 1)
}

fn bulk_ntriples_batch_2_keeps_subjects_apart(live: &mut Live) -> Outcome {
    bulk_keeps_subjects_apart(live, "nt", 2)
}

// ---------------------------------------------------------------------------
// Terms in query results (#180)
// ---------------------------------------------------------------------------

fn blank_nodes_link_rows(live: &mut Live) -> Outcome {
    live.load(r#"_:x <urn:next> _:y . _:y <urn:next> _:z . _:z <urn:name> "end" ."#)?;
    live.expect_statements(&[
        ["_:1", "<urn:next>", "_:2"],
        ["_:2", "<urn:next>", "_:3"],
        ["_:3", "<urn:name>", "\"end\""],
    ])
}

const TERMS: &str = r#"
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
    <urn:a> <urn:v> "plain", "colour"@en-GB, "7"^^xsd:integer, "2026-01-02"^^xsd:date,
                    "x"^^<urn:custom>, <urn:iri> .
"#;

fn language_and_datatype_survive_projection(live: &mut Live) -> Outcome {
    live.load(TERMS)?;
    live.expect(
        "SELECT ?v WHERE { <urn:a> <urn:v> ?v }",
        &select(
            &["v"],
            &[
                ["\"plain\""],
                ["\"colour\"@en-GB"],
                ["\"7\"^^<http://www.w3.org/2001/XMLSchema#integer>"],
                ["\"2026-01-02\"^^<http://www.w3.org/2001/XMLSchema#date>"],
                ["\"x\"^^<urn:custom>"],
                ["<urn:iri>"],
            ],
        ),
    )
}

fn optional_without_a_match_is_unbound(live: &mut Live) -> Outcome {
    live.load(r#"<urn:a> <urn:name> "A" ; <urn:mail> "a@x" . <urn:b> <urn:name> "B" ."#)?;
    live.expect(
        "SELECT ?name ?mail WHERE { ?s <urn:name> ?name OPTIONAL { ?s <urn:mail> ?mail } }",
        &select(&["name", "mail"], &[["\"A\"", "\"a@x\""], ["\"B\"", ""]]),
    )
}

fn lang_and_datatype_functions_project_terms(live: &mut Live) -> Outcome {
    live.load(r#"<urn:a> <urn:label> "chat"@fr ; <urn:age> 7 ."#)?;
    live.expect(
        "SELECT (LANG(?label) AS ?lang) (DATATYPE(?age) AS ?type) \
         WHERE { ?s <urn:label> ?label ; <urn:age> ?age }",
        &select(
            &["lang", "type"],
            &[["\"fr\"", "<http://www.w3.org/2001/XMLSchema#integer>"]],
        ),
    )
}

fn union_keeps_duplicate_rows(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s WHERE { { ?s <urn:name> \"A\" } UNION { ?s <urn:knows> <urn:b> } }",
        &select(&["s"], &[["<urn:a>"], ["<urn:a>"]]),
    )
}

fn order_by_iri_with_limit(live: &mut Live) -> Outcome {
    live.load(r#"<urn:a> <urn:p3> "3" ; <urn:p1> "1" ; <urn:p2> "2" ."#)?;
    live.expect_ordered(
        "SELECT ?p WHERE { <urn:a> ?p ?o } ORDER BY ?p LIMIT 2",
        &select(&["p"], &[["<urn:p1>"], ["<urn:p2>"]]),
    )
}

/// Inserted one by one in reverse, so that insertion order is never the answer.
fn order_by_literal(live: &mut Live) -> Outcome {
    for value in ["c", "b", "a"] {
        live.load(&format!("<urn:{value}> <urn:v> \"{value}\" ."))?;
    }
    live.expect_ordered(
        "SELECT ?v WHERE { ?s <urn:v> ?v } ORDER BY ?v",
        &select(&["v"], &[["\"a\""], ["\"b\""], ["\"c\""]]),
    )
}

fn projected_decimal_keeps_its_datatype(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?v WHERE { <urn:a> <urn:knows> ?o BIND(2.5 AS ?v) }",
        &select(
            &["v"],
            &[["\"2.5\"^^<http://www.w3.org/2001/XMLSchema#decimal>"]],
        ),
    )
}

fn projected_boolean_keeps_its_datatype(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?v WHERE { <urn:a> <urn:knows> ?o BIND(true AS ?v) }",
        &select(
            &["v"],
            &[["\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean>"]],
        ),
    )
}
