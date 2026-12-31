//! Exact round trips for the areas where the module has given wrong answers:
//! insert RDF, then check what SPARQL returns and what a delete leaves.
//!
//! Each case checks one behaviour, so a known failure cannot hide another.

use std::collections::HashMap;

use std::fmt::Write;
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::endpoints::Response;
use falkorsemantic_e2e_tests::results::{
    ask, diff, select, turtle_triples, RowOrder, SparqlResults,
};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};
use oxrdf::Triple;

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
    // GRAPH patterns (#122)
    graph_variable_is_one_graph_per_solution,
    graph_iri_does_not_join_across_graphs,
    graph_clauses_join_with_the_default_graph,
    graph_variable_joins_with_a_term,
    graph_variable_is_shared_by_two_clauses,
    graph_variable_can_be_a_blank_node,
    graph_scopes_every_statement_position,
    graph_scopes_optional_and_filter,
    graph_starting_with_optional_lists_each_graph,
    empty_graph_pattern_lists_the_named_graphs,
    graph_variable_with_values_and_bind,
    graph_variable_orders_and_unions,
    graph_enumeration_in_optional_and_exists,
    graph_variable_joins_path_endpoints,
    graph_variable_joins_values_inside_the_clause,
    graph_variable_survives_an_unmatched_optional,
    graph_variable_is_unbound_inside_the_clause,
    blank_graph_names_are_the_same_term_as_blank_nodes,
    graph_property_path_stays_in_the_graph,
    property_paths_do_not_list_every_route,
    a_constant_reaches_itself_without_being_in_the_data,
    exists_paths_use_values_outside_the_data,
    casts_use_the_canonical_form,
    blank_nodes_and_now_belong_to_a_solution,
    group_numbers_end_at_the_last_group,
    order_by_has_its_own_blank_node_labels,
    replaced_text_can_start_a_long_path,
    booleans_are_read_in_any_case,
    properties_named_like_literal_fields_do_not_make_a_literal,
    replace_reads_its_pattern_once_and_rejects_empty_matches,
    unknown_values_are_not_unequal,
    paths_are_solved_only_where_needed,
    paths_follow_random_values,
    construct_follows_property_paths,
    construct_reads_named_graphs,
    arrays_follow_their_lists,
    updates_change_statements_and_properties,
    updates_keep_arrays_equal_to_their_lists,
    updates_delete_many_statements_of_one_subject,
    updates_delete_statements_of_many_subjects,
    updates_insert_many_statements_of_one_subject,
    updates_without_new_list_statements_keep_the_array,
    updates_without_new_statements_create_no_graph,
    updates_from_a_missing_graph_empty_the_target,
    updates_limit_the_use_of_templates,
    updates_that_cannot_copy_keep_the_target,
    updates_keep_the_changes_before_a_failed_operation,
    updates_with_an_invalid_operation_change_nothing,
    atomic_updates_change_all_or_nothing,
    updates_give_each_solution_its_own_blank_nodes,
    updates_with_a_graph_keep_the_others_visible,
    collections_are_statements_for_every_import,
    variables_can_have_any_name,
    describe_returns_the_statements_of_resources,
    only_nodes_of_the_default_graph_are_known,
    merged_graphs_have_each_statement_once,
    merged_graphs_share_blank_nodes,
    ntriples_keep_the_labels_of_blank_nodes,
    updates_compute_hashes,
    hashes_of_too_many_bytes_are_an_error,
    known_iris_are_found_in_all_patterns,
    predicates_with_the_same_type_are_different,
    every_import_creates_the_indexes,
    patterns_of_a_named_graph_start_at_the_index,
    named_graphs_with_long_names_are_found,
    clearing_a_named_graph_does_not_read_the_default_graph,
    grouped_writes_leave_the_same_graph,
    writes_of_many_kinds_leave_the_same_graph,
    deletions_restore_the_oldest_value,
    updates_with_one_query_leave_the_same_graph,
    alternating_predicates_need_few_queries,
    imports_wait_for_new_indexes,
    other_clients_work_during_bulk_inserts,
    many_imports_at_the_same_time_work,
    constraints_reject_whole_subjects,
    long_names_can_be_inserted_found_and_deleted,
    texts_of_any_length_are_stored_once,
    updates_find_lists_with_long_labels,
    graphs_of_older_versions_get_keys,
    iris_lose_their_dot_segments,
    dates_of_any_year_have_a_value,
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
    insert_stores_repeated_statements_once,
    rdfxml_is_read_and_written,
    reified_statements_are_queried_and_exported,
    jsonld_is_read_with_configured_contexts,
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
    check_eq("statements and nodes deleted", &[1, 2], &deleted)?;
    // A type, a language tag, a list and an IRI without a local name leave nothing either.
    live.load(
        r#"@prefix e: <http://e.org/> .
           e:s a e:Person ; e:name "A", "B"@en ; e:list ( 1 2 ) ; <urn:x> true ."#,
    )?;
    live.delete_orphans(["*", "*", "*"], &[])?;
    let left = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
    check_eq("nodes left", &vec![vec![0]], &left)?;

    // A node with a statement, or with a label or property of the application, stays.
    for (change, rest, nodes) in [
        (
            "MATCH (n:Resource {uri: 'urn:a'}) SET n.note = 'keep'",
            "",
            1,
        ),
        ("MATCH (n:Resource {uri: 'urn:a'}) SET n:Keep", "", 1),
        (
            "MATCH (n:Resource {uri: 'urn:a'}) SET n.note = null",
            "<urn:a> <http://e.org/age> 3 .",
            2,
        ),
        (
            "MATCH (n:Resource {uri: 'urn:a'}) SET n.note = null",
            "<urn:b> <urn:knows> <urn:a> .",
            2,
        ),
    ] {
        live.load(&format!(r#"<urn:a> <http://e.org/name> "A" . {rest}"#))?;
        live.cypher_setup(change)?;
        live.delete_orphans(["<urn:a>", "<http://e.org/name>", "*"], &[])?;
        let left = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
        check_eq(&format!("{change} {rest}"), &vec![vec![nodes]], &left)?;
        live.cypher_setup("MATCH (n) DETACH DELETE n")?;
    }
    Ok(())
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
// GRAPH patterns (#122)
// ---------------------------------------------------------------------------

/// `urn:a` knows someone in each graph, but only `urn:g1` says who `urn:b` is.
const PEOPLE_GRAPHS: &str = r#"
    <urn:g1> <urn:source> "one" .
    <urn:a> <urn:in> <urn:g2> .
    <urn:a> <urn:knows> <urn:z> .
    <urn:g1> { <urn:a> <urn:knows> <urn:b> . <urn:b> <urn:name> "B" . }
    <urn:g2> { <urn:a> <urn:knows> <urn:c> . <urn:b> <urn:name> "other B" . <urn:c> <urn:age> 3 . }
"#;

fn load_people_graphs(live: &mut Live) -> Outcome {
    live.create()?;
    let [triples, _, errors] = live
        .insert(PEOPLE_GRAPHS, &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    check_eq("triples and errors", &[8, 0], &[triples, errors]).map_err(Failure::in_setup)
}

fn graph_variable_is_one_graph_per_solution(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?g ?name WHERE { GRAPH ?g { <urn:a> <urn:knows> ?o . ?o <urn:name> ?name } }",
        &select(&["g", "name"], &[["<urn:g1>", "\"B\""]]),
    )
}

fn graph_iri_does_not_join_across_graphs(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?o ?name WHERE { GRAPH <urn:g1> { <urn:a> <urn:knows> ?o . ?o <urn:name> ?name } }",
        &select(&["o", "name"], &[["<urn:b>", "\"B\""]]),
    )?;
    live.expect(
        "ASK { GRAPH <urn:g2> { <urn:a> <urn:knows> ?o . ?o <urn:name> ?name } }",
        &ask(false),
    )
}

fn graph_clauses_join_with_the_default_graph(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?x ?y WHERE { ?s <urn:knows> ?x . GRAPH <urn:g1> { ?s <urn:knows> ?y } }",
        &select(&["x", "y"], &[["<urn:z>", "<urn:b>"]]),
    )
}

fn graph_variable_joins_with_a_term(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?g ?o WHERE { ?g <urn:source> ?source . GRAPH ?g { <urn:a> <urn:knows> ?o } }",
        &select(&["g", "o"], &[["<urn:g1>", "<urn:b>"]]),
    )?;
    live.expect(
        "SELECT ?g ?o WHERE { GRAPH ?g { <urn:a> <urn:knows> ?o } <urn:a> <urn:in> ?g }",
        &select(&["g", "o"], &[["<urn:g2>", "<urn:c>"]]),
    )
}

fn graph_variable_is_shared_by_two_clauses(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?g ?o ?name WHERE {
            GRAPH ?g { <urn:a> <urn:knows> ?o }
            GRAPH ?g { <urn:b> <urn:name> ?name }
        }",
        &select(
            &["g", "o", "name"],
            &[
                ["<urn:g1>", "<urn:b>", "\"B\""],
                ["<urn:g2>", "<urn:c>", "\"other B\""],
            ],
        ),
    )
}

fn graph_variable_can_be_a_blank_node(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:s> <urn:p> <urn:o> _:g .\n<urn:s> <urn:p> <urn:o> <urn:g1> .\n",
        &["FORMAT", "nquads"],
    )
    .map_err(Failure::in_setup)?;
    live.expect(
        "SELECT ?g WHERE { GRAPH ?g { ?s ?p ?o } }",
        &select(&["g"], &[["_:b"], ["<urn:g1>"]]),
    )?;
    live.expect(
        "SELECT ?g WHERE { GRAPH ?g { ?s ?p ?o } FILTER(isBlank(?g)) }",
        &select(&["g"], &[["_:b"]]),
    )?;
    live.expect(
        "SELECT ?h WHERE { GRAPH ?g { ?s ?p ?o } FILTER(isIRI(?g)) BIND(?g AS ?h) }",
        &select(&["h"], &[["<urn:g1>"]]),
    )
}

fn graph_scopes_every_statement_position(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:g1> { <urn:g1> <urn:g1> <urn:o> . <urn:x> <urn:p> <urn:g1> . }
         <urn:g2> { <urn:g1> <urn:p> <urn:o> . <urn:x> <urn:g2> <urn:g1> . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    live.expect(
        "SELECT ?g ?o WHERE { GRAPH ?g { ?g ?p ?o } }",
        &select(&["g", "o"], &[["<urn:g1>", "<urn:o>"]]),
    )?;
    live.expect(
        "SELECT ?g ?s WHERE { GRAPH ?g { ?s ?g ?o } }",
        &select(
            &["g", "s"],
            &[["<urn:g1>", "<urn:g1>"], ["<urn:g2>", "<urn:x>"]],
        ),
    )?;
    live.expect(
        "SELECT ?g ?s WHERE { GRAPH ?g { ?s ?p ?g } }",
        &select(&["g", "s"], &[["<urn:g1>", "<urn:x>"]]),
    )
}

fn graph_scopes_optional_and_filter(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?g ?o ?name WHERE {
            GRAPH ?g { <urn:a> <urn:knows> ?o OPTIONAL { ?o <urn:name> ?name } }
        }",
        &select(
            &["g", "o", "name"],
            &[
                ["<urn:g1>", "<urn:b>", "\"B\""],
                ["<urn:g2>", "<urn:c>", ""],
            ],
        ),
    )?;
    live.expect(
        "SELECT ?o WHERE { GRAPH ?g { <urn:a> <urn:knows> ?o } FILTER(?g = <urn:g2>) }",
        &select(&["o"], &[["<urn:c>"]]),
    )
}

fn graph_starting_with_optional_lists_each_graph(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?g ?age WHERE { GRAPH ?g { OPTIONAL { ?s <urn:age> ?age } } }",
        &select(
            &["g", "age"],
            &[
                ["<urn:g1>", ""],
                [
                    "<urn:g2>",
                    "\"3\"^^<http://www.w3.org/2001/XMLSchema#integer>",
                ],
            ],
        ),
    )
}

fn empty_graph_pattern_lists_the_named_graphs(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect(
        "SELECT ?g WHERE { GRAPH ?g { } }",
        &select(&["g"], &[["<urn:g1>"], ["<urn:g2>"]]),
    )?;
    live.expect("ASK { GRAPH <urn:g1> { } }", &ask(true))?;
    live.expect("ASK { GRAPH <urn:absent> { } }", &ask(false))?;
    live.expect(
        "SELECT ?g WHERE { ?g <urn:source> ?source . GRAPH ?g { } }",
        &select(&["g"], &[["<urn:g1>"]]),
    )
}

fn graph_variable_with_values_and_bind(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    let expected = select(&["g", "o"], &[["<urn:g2>", "<urn:c>"]]);
    for query in [
        "SELECT ?g ?o WHERE { VALUES ?g { <urn:g2> } GRAPH ?g { <urn:a> <urn:knows> ?o } }",
        "SELECT ?g ?o WHERE { GRAPH ?g { <urn:a> <urn:knows> ?o } VALUES ?g { <urn:g2> } }",
        "SELECT ?g ?o WHERE { BIND(<urn:g2> AS ?g) GRAPH ?g { <urn:a> <urn:knows> ?o } }",
    ] {
        live.expect(query, &expected)?;
    }
    Ok(())
}

fn graph_variable_orders_and_unions(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    live.expect_ordered(
        "SELECT ?g WHERE { GRAPH ?g { <urn:a> <urn:knows> ?o } } ORDER BY DESC(?g)",
        &select(&["g"], &[["<urn:g2>"], ["<urn:g1>"]]),
    )?;
    live.expect(
        "SELECT ?g ?o WHERE {
            { GRAPH ?g { <urn:a> <urn:knows> ?o } } UNION { <urn:a> <urn:knows> ?o }
        }",
        &select(
            &["g", "o"],
            &[
                ["<urn:g1>", "<urn:b>"],
                ["<urn:g2>", "<urn:c>"],
                ["", "<urn:z>"],
            ],
        ),
    )
}

fn graph_property_path_stays_in_the_graph(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:p> <urn:z> .
         <urn:g1> { <urn:a> <urn:p> <urn:b> . <urn:b> <urn:p> <urn:c> . }
         <urn:g2> { <urn:c> <urn:p> <urn:d> . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    live.expect(
        "SELECT ?o WHERE { GRAPH <urn:g1> { <urn:a> <urn:p>+ ?o } }",
        &select(&["o"], &[["<urn:b>"], ["<urn:c>"]]),
    )?;
    live.expect(
        "SELECT ?g ?o WHERE { GRAPH ?g { <urn:c> <urn:p>+ ?o } }",
        &select(&["g", "o"], &[["<urn:g2>", "<urn:d>"]]),
    )
}

fn property_paths_do_not_list_every_route(live: &mut Live) -> Outcome {
    let number = |n: u32| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    // Each layer doubles the number of routes, up to 2^40.
    let mut data = String::new();
    for layer in 0..40 {
        for (from, to) in [("a", "a"), ("a", "b"), ("b", "a"), ("b", "b")] {
            writeln!(
                data,
                "<urn:{from}{layer}> <urn:p> <urn:{to}{}> .",
                layer + 1
            )
            .unwrap();
        }
    }
    for i in 0..1500 {
        writeln!(data, "<urn:n{i}> <urn:q> <urn:n{}> .", i + 1).unwrap();
    }
    live.load(&data)?;
    live.expect(
        "SELECT (COUNT(?x) AS ?n) WHERE { <urn:a0> <urn:p>+ ?x }",
        &select(&["n"], &[[number(80)]]),
    )?;
    live.expect(
        "SELECT ?x WHERE { ?x <urn:p>* <urn:b40> . <urn:a0> <urn:p> ?x }",
        &select(&["x"], &[["<urn:a1>"], ["<urn:b1>"]]),
    )?;
    live.expect(
        "SELECT (COUNT(?x) AS ?n) WHERE { <urn:n1> <urn:q>+ ?x }",
        &select(&["n"], &[[number(1499)]]),
    )?;
    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("SELECT * WHERE { ?x <urn:q>+ ?y }");
    match live.send::<String>(&command) {
        Err(Failure::Wrong(message)) if message.contains("more than 1000000 pairs") => Ok(()),
        result => Err(Failure::Wrong(format!("expected a limit: {result:?}"))),
    }
}

fn a_constant_reaches_itself_without_being_in_the_data(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:p> <urn:b> . <urn:c> <urn:name> 'c' . <urn:g> { <urn:c> <urn:p> 1 . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    for (path, rows) in [
        ("<urn:x> <urn:p>? ?o", vec!["<urn:x>"]),
        ("?o <urn:p>* 'x'", vec!["\"x\""]),
        ("<urn:x> <urn:p>+ ?o", vec![]),
        // It is a node only in the default graph.
        ("GRAPH <urn:g> { <urn:a> <urn:p>* ?o }", vec!["<urn:a>"]),
        (
            "VALUES ?o { <urn:x> <urn:a> } <urn:x> <urn:p>* ?o",
            vec!["<urn:x>"],
        ),
        // No statement can start at it.
        ("<urn:x> <urn:p>* ?o . ?o <urn:name> ?n", vec![]),
        // A variable takes only nodes of the graph.
        (
            "VALUES ?o { <urn:x> <urn:b> } ?o <urn:p>* ?y",
            vec!["<urn:b>"],
        ),
    ] {
        let rows: Vec<_> = rows.into_iter().map(|row| [row]).collect();
        live.expect(
            &format!("SELECT ?o WHERE {{ {path} }}"),
            &select(&["o"], &rows),
        )?;
    }
    live.expect("ASK { <urn:x> <urn:p>* <urn:x> }", &ask(true))?;
    live.expect("ASK { <urn:x> <urn:p>* <urn:a> }", &ask(false))?;
    // The parts of a sequence meet in a variable, which takes only nodes of the graph.
    live.expect(
        "SELECT ?o WHERE { <urn:x> (<urn:p>?/<urn:q>?)+ ?o }",
        &select::<[&str; 1], _>(&["o"], &[]),
    )?;
    live.expect("ASK { <urn:x> (<urn:p>?/<urn:q>?)+ <urn:x> }", &ask(false))?;
    live.expect("ASK { <urn:a> (<urn:p>?/<urn:q>?)+ <urn:a> }", &ask(true))
}

/// `EXISTS` replaces a variable by its value, so the value acts like a constant.
fn exists_paths_use_values_outside_the_data(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:p> <urn:b> . <urn:g> { <urn:c> <urn:p> 1 . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    for (bind, pattern, expected) in [
        ("BIND(<urn:x> AS ?s)", "?s <urn:p>* ?s", true),
        ("VALUES ?s { <urn:x> }", "?s <urn:p>* ?s", true),
        ("VALUES ?s { <urn:x> }", "?s <urn:p>* ?o", true),
        ("VALUES ?s { <urn:x> }", "?o <urn:p>? ?s", true),
        ("VALUES ?s { <urn:x> }", "?s <urn:p>+ ?o", false),
        (
            "VALUES ?s { <urn:x> }",
            "?s <urn:p>* ?o . ?o <urn:p> ?z",
            false,
        ),
        (
            "VALUES (?s ?o) { (<urn:x> <urn:x>) }",
            "?s <urn:p>* ?o",
            true,
        ),
        (
            "VALUES (?s ?o) { (<urn:x> <urn:y>) }",
            "?s <urn:p>* ?o",
            false,
        ),
        ("VALUES (?s ?o) { (UNDEF <urn:x>) }", "?s <urn:p>* ?o", true),
        // It is a node only in the default graph.
        ("?s <urn:p> ?z", "GRAPH <urn:g> { ?s <urn:p>* ?o }", true),
        ("?s <urn:p> ?z", "GRAPH <urn:g> { ?s <urn:p>+ ?o }", false),
        // Outside `EXISTS`, and for a variable of the pattern itself, it is a join.
        ("", "VALUES ?s { <urn:x> } ?s <urn:p>* ?o", false),
        (
            "VALUES ?s { UNDEF }",
            "VALUES ?s { <urn:x> } ?s <urn:p>* ?o",
            false,
        ),
        (
            "VALUES ?s { <urn:x> UNDEF }",
            "VALUES ?s { <urn:x> } ?s <urn:p>* ?o",
            true,
        ),
    ] {
        live.expect(
            &format!("ASK {{ {bind} FILTER EXISTS {{ {pattern} }} }}"),
            &ask(expected),
        )?;
    }
    Ok(())
}

/// Reading the starts evaluates the random choice again, with another result.
fn paths_follow_random_values(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:p> 1 . <urn:b> <urn:p> 1 .
         <urn:g1> { <urn:a> <urn:p> 1 . } <urn:g2> { <urn:a> <urn:p> 1 . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    for _ in 0..20 {
        for query in [
            "ASK { BIND(IF(RAND() < 0.5, <urn:a>, <urn:b>) AS ?s) ?s <urn:p>+ ?o }",
            "ASK { BIND(IF(RAND() < 0.5, <urn:g1>, <urn:g2>) AS ?g) GRAPH ?g { ?s <urn:p>+ ?o } }",
        ] {
            live.expect(query, &ask(true))?;
        }
    }
    Ok(())
}

fn blank_nodes_and_now_belong_to_a_solution(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 'x' , 'y' .")?;
    for (query, expected) in [
        // The same label means the same node only within a solution.
        ("ASK { BIND(BNODE('l') AS ?a) BIND(BNODE('l') AS ?b) FILTER(SAMETERM(?a, ?b)) }", true),
        ("ASK { BIND(BNODE('l') AS ?a) BIND(BNODE('m') AS ?b) FILTER(SAMETERM(?a, ?b)) }", false),
        ("ASK { BIND(BNODE() AS ?a) BIND(BNODE() AS ?b) FILTER(SAMETERM(?a, ?b)) }", false),
        ("ASK { BIND(BNODE() AS ?a) FILTER(ISBLANK(?a) && ISBLANK(BNODE('l'))) }", true),
        ("ASK { BIND(BNODE(1) AS ?a) FILTER(BOUND(?a)) }", false),
        (
            "ASK { { SELECT (COUNT(DISTINCT ?b) AS ?n)
                     { ?s ?p ?o BIND(BNODE('l') AS ?b) } } FILTER(?n = 2) }",
            true,
        ),
        (
            "ASK { ?s ?p ?o OPTIONAL { ?s ?p ?q BIND(BNODE(?q) AS ?b) }
                   FILTER(SAMETERM(BNODE(?q), ?b)) FILTER(!ISBLANK(?b)) }",
            false,
        ),
        (
            "ASK { ?s ?p ?o OPTIONAL { ?s ?p ?q BIND(BNODE(?q) AS ?b) }
                   FILTER(BOUND(?b) && ISBLANK(?b)) }",
            true,
        ),
        // Each value makes a new solution, also for a label from before.
        (
            "ASK { { SELECT (COUNT(DISTINCT ?b) AS ?n)
                     { BIND(BNODE('l') AS ?a) VALUES ?x { 1 2 } BIND(BNODE('l') AS ?b) } }
                   FILTER(?n = 2) }",
            true,
        ),
        ("ASK { ?s ?p ?o BIND(BNODE('l') AS ?a) BIND(BNODE('m') AS ?b) BIND(BNODE('l') AS ?c)
                FILTER(SAMETERM(?a, ?c) && SAMETERM(?b, BNODE('m')) && !SAMETERM(?a, ?b)) }", true),
        (
            "ASK { { SELECT (COUNT(DISTINCT BNODE('l')) AS ?n)
                     { BIND(BNODE('l') AS ?a) VALUES ?x { 1 2 } } } FILTER(?n = 2) }",
            true,
        ),
        // All uses of NOW in a query have the same value.
        ("ASK { ?s ?p ?o BIND(NOW() AS ?a) FILTER(?a != NOW()) }", false),
        ("ASK { FILTER(NOW() > '2024-01-01T00:00:00Z'^^<http://www.w3.org/2001/XMLSchema#dateTime>) }", true),
    ] {
        live.expect(query, &ask(expected))?;
    }
    Ok(())
}

fn replace_reads_its_pattern_once_and_rejects_empty_matches(live: &mut Live) -> Outcome {
    live.create()?;
    // Characters that the translation uses itself.
    let mark =
        "\u{f8ff}\u{f8fe}0\u{f8ff}\u{f8fe}2\u{f8ff}\u{f8fe}\u{f8fe}01\u{f8ff}3\u{f8ff}\u{f8fe}";
    for (arguments, expected) in [
        (
            format!("\"x{mark}bZ\", \"(b)\", \"[$1]\""),
            format!("\"x{mark}[b]Z\""),
        ),
        ("\"abc\", \"(a*)\", \"$1\"".into(), String::new()),
        ("\"abc\", \"a*\", \"-\"".into(), String::new()),
        ("\"abc\", \"\", \"-\", \"q\"".into(), String::new()),
        ("\"abc\", \"x*\", \"-\", \"i\"".into(), String::new()),
        ("\"abc\", \"(x)?\", \"$1\", \"i\"".into(), String::new()),
        ("\"abc\", \"(x*)b\", \"[$1]\"".into(), "\"a[]c\"".into()),
        ("\"abc\", 7, \"$1\"".into(), String::new()),
        ("\"abc\", ?missing, \"$1\"".into(), String::new()),
        ("\"abc\", \"b\", \"x\"@en, \"q\"".into(), String::new()),
        ("\"abc\", \"b\", \"x\"@en".into(), String::new()),
        ("\"abc\", \"b\"@en, \"x\"".into(), String::new()),
        ("\"abc\", \"b\", ?tagged, \"q\"".into(), String::new()),
        ("\"abc\", \"b\", ?tagged".into(), String::new()),
        ("\"abc\", ?tagged, \"y\"".into(), String::new()),
    ] {
        live.expect(
            &format!("SELECT (REPLACE({arguments}) AS ?r) {{ VALUES ?tagged {{ \"b\"@en }} }}"),
            &select(&["r"], &[[expected.as_str()]]),
        )?;
    }
    live.expect(
        "SELECT (REGEX('abc', ?tagged) AS ?r) (REGEX('abc', 'b', 'i'@en) AS ?q)
                (REPLACE('abc', 'b', 'x', 'i'@en) AS ?p) { VALUES ?tagged { 'b'@en } }",
        &select(&["r", "q", "p"], &[["", "", ""]]),
    )?;
    // An error leaves the variable unbound.
    live.expect(
        "ASK { BIND(REPLACE('abc', ?missing, '$1') AS ?r) FILTER(BOUND(?r)) }",
        &ask(false),
    )?;
    let numbers: Vec<_> = (0..200).map(|number| number.to_string()).collect();
    live.expect(
        &format!(
            "ASK {{ VALUES ?n {{ {} }}
                    BIND(REPLACE(\"ab\", IF(RAND() < 0.5, \"(a)\", \"(b)\"), \"$1$1\") AS ?r)
                    FILTER(!BOUND(?r) || ?r NOT IN (\"aab\", \"abb\")) }}",
            numbers.join(" ")
        ),
        &ask(false),
    )
}

fn order_by_has_its_own_blank_node_labels(live: &mut Live) -> Outcome {
    live.create()?;
    let order = "ORDER BY IF(SAMETERM(?a, BNODE('l')), ?x, -?x)";
    let integer = |n: u8| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    for query in [
        format!("SELECT ?x {{ BIND(BNODE('l') AS ?a) VALUES ?x {{ 1 2 }} }} {order} LIMIT 1"),
        format!(
            "SELECT ?x {{ {{ SELECT ?x {{ BIND(BNODE('l') AS ?a) VALUES ?x {{ 1 2 }} }}
                             {order} LIMIT 1 }} }}"
        ),
    ] {
        live.expect(&query, &select(&["x"], &[[integer(2).as_str()]]))?;
    }
    Ok(())
}

fn replaced_text_can_start_a_long_path(live: &mut Live) -> Outcome {
    // All pairs of this chain are more than a path can have.
    let chain: String = (0..1_500)
        .map(|n| format!("<urn:n{n}> <urn:p> <urn:n{}> .\n", n + 1))
        .collect();
    live.load(&format!("{chain}<urn:s> <urn:v> 'urn:n0' ."))?;
    live.expect(
        "ASK { ?a <urn:v> ?v BIND(IRI(REPLACE(?v, '(n0)', '$1')) AS ?s) ?s <urn:p>+ ?o }",
        &ask(true),
    )
}

fn group_numbers_end_at_the_last_group(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 'abcdefghijkl' .")?;
    let letters = "(.)".repeat(11);
    for (pattern, replacement, expected) in [
        ("(a)", "$12", "\"a2bcdefghijkl\""),
        (letters.as_str(), "$11", "\"kl\""),
        (letters.as_str(), "$110", "\"k0l\""),
        ("(a)", "$2", "\"bcdefghijkl\""),
        ("(a)", "$00001", "\"abcdefghijkl\""),
        ("(a)", "$002", "\"a2bcdefghijkl\""),
        ("(a)", "$00", "\"abcdefghijkl\""),
        (
            "(a)",
            "$99999999999999999999",
            "\"9999999999999999999bcdefghijkl\"",
        ),
        ("(a)", "\\\\$1\\\\\\\\$1", "\"$1\\\\abcdefghijkl\""),
        ("a", "\\\\$", "\"$bcdefghijkl\""),
        ("(a)", "$", ""),
        ("(a)", "\\\\n", ""),
    ] {
        live.expect(
            &format!("SELECT (REPLACE(?o, \"{pattern}\", \"{replacement}\") AS ?r) {{ ?s ?p ?o }}"),
            &select(&["r"], &[[expected]]),
        )?;
    }
    Ok(())
}

/// The same for a constant and for a stored value.
fn casts_use_the_canonical_form(live: &mut Live) -> Outcome {
    let cases = [
        ("007", "integer", Some("7"), Some("7")),
        ("-0", "integer", Some("0"), Some("0")),
        (
            "+12345678901234567890123",
            "integer",
            Some("12345678901234567890123"),
            None,
        ),
        ("+0100.50", "decimal", Some("100.5"), Some("100")),
        ("-.5", "decimal", Some("-0.5"), Some("0")),
        ("-3.99", "decimal", Some("-3.99"), Some("-3")),
        (
            "0.1234567890123456789",
            "decimal",
            Some("0.1234567890123456789"),
            Some("0"),
        ),
        ("1.5e3", "double", Some("1500"), Some("1500")),
        ("-1e6", "double", Some("-1.0E6"), Some("-1000000")),
        ("1234567.5", "double", Some("1.2345675E6"), Some("1234567")),
        ("1.5E300", "double", Some("1.5E300"), None),
        ("0.00001", "double", Some("0.00001"), Some("0")),
        ("0.00000012", "double", Some("1.2E-7"), Some("0")),
        ("-0E0", "double", Some("-0"), Some("0")),
        ("+INF", "double", Some("INF"), None),
        ("NaN", "float", Some("NaN"), None),
        ("-7.875", "float", Some("-7.875"), Some("-7")),
        ("1", "boolean", Some("true"), Some("1")),
        ("x", "integer", None, None),
        ("1e3", "decimal", None, None),
        ("x", "boolean", None, None),
        ("07:00:00", "time", Some("07:00:00"), None),
    ];
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    let mut data = String::new();
    for (i, (text, datatype, ..)) in cases.iter().enumerate() {
        writeln!(data, "<urn:{i}> <urn:p> \"{text}\"^^<{xsd}{datatype}> .").unwrap();
    }
    live.load(&data)?;
    let casts = format!("(<{xsd}string>(?v) AS ?s) (<{xsd}integer>(?v) AS ?i)");
    for (i, (text, datatype, string, integer)) in cases.into_iter().enumerate() {
        let expected = select(
            &["s", "i"],
            &[[
                string.map_or("".into(), |text| format!("\"{text}\"")),
                integer.map_or("".into(), |text| format!("\"{text}\"^^<{xsd}integer>")),
            ]],
        );
        for pattern in [
            format!("<urn:{i}> <urn:p> ?v"),
            format!("VALUES ?v {{ \"{text}\"^^<{xsd}{datatype}> }}"),
        ] {
            live.expect(&format!("SELECT {casts} WHERE {{ {pattern} }}"), &expected)?;
        }
        let constant = casts.replace("?v", &format!("\"{text}\"^^<{xsd}{datatype}>"));
        live.expect(&format!("SELECT {constant} WHERE {{ }}"), &expected)?;
    }
    Ok(())
}

/// `!=` is an error if a value is not known, unless one of the terms equals only itself.
fn unknown_values_are_not_unequal(live: &mut Live) -> Outcome {
    let terms = [
        "'a'",
        "'a'@en",
        "'x'^^<http://www.w3.org/2001/XMLSchema#integer>",
        "'x'^^<http://www.w3.org/2001/XMLSchema#boolean>",
        "'2024-02-30'^^<http://www.w3.org/2001/XMLSchema#date>",
        "'a'^^<urn:other>",
        "<urn:a>",
        "1",
        "true",
        "'2024-02-29'^^<http://www.w3.org/2001/XMLSchema#date>",
    ];
    let known = [
        true, false, false, false, false, false, false, true, true, true,
    ];
    let own = |i: usize| i == 1 || i == 6;
    let mut data = String::new();
    for (i, term) in terms.iter().enumerate() {
        writeln!(data, "<urn:{i}> <urn:p> {term} .").unwrap();
    }
    live.load(&data)?;
    let mut rows = Vec::new();
    for i in 0..terms.len() {
        for j in 0..terms.len() {
            if i != j && (own(i) || own(j) || known[i] && known[j]) {
                rows.push([format!("<urn:{i}>"), format!("<urn:{j}>")]);
            }
        }
    }
    let expected = select(&["a", "b"], &rows);
    live.expect(
        "SELECT ?a ?b WHERE { ?a <urn:p> ?x . ?b <urn:p> ?y FILTER(?x != ?y) }",
        &expected,
    )?;
    live.expect(
        "SELECT ?a ?b WHERE { ?a <urn:p> ?x . ?b <urn:p> ?y FILTER(?x NOT IN (?y)) }",
        &expected,
    )?;
    // Constants take shorter translations.
    for (j, term) in terms.iter().enumerate() {
        let rows: Vec<_> = rows
            .iter()
            .filter(|row| row[1] == format!("<urn:{j}>"))
            .map(|row| [row[0].clone()])
            .collect();
        for filter in [format!("?x != {term}"), format!("?x NOT IN ({term})")] {
            live.expect(
                &format!("SELECT ?a WHERE {{ ?a <urn:p> ?x FILTER({filter}) }}"),
                &select(&["a"], &rows),
            )?;
        }
    }
    Ok(())
}

/// Each of these would exceed the limit if the whole chain were solved.
fn paths_are_solved_only_where_needed(live: &mut Live) -> Outcome {
    live.create()?;
    let mut data = String::from(
        "<urn:small> <urn:selected> true . <urn:n0> <urn:name> 'Ann', 'rand()' .
         <urn:small> { <urn:a> <urn:p> <urn:small> . <urn:small> <urn:p> <urn:b> . }\n",
    );
    for i in 0..1500 {
        writeln!(data, "<urn:n{i}> <urn:p> <urn:n{}> .", i + 1).unwrap();
    }
    data.push_str("<urn:large> {\n");
    for i in 0..1500 {
        writeln!(data, "<urn:n{i}> <urn:p> <urn:n{}> .", i + 1).unwrap();
    }
    data.push('}');
    live.insert(&data, &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    let selected = "?g <urn:selected> true .";
    live.expect(
        &format!("SELECT ?s ?o WHERE {{ {selected} GRAPH ?g {{ ?s <urn:p>+ ?o }} }}"),
        &select(
            &["s", "o"],
            &[
                ["<urn:a>", "<urn:small>"],
                ["<urn:a>", "<urn:b>"],
                ["<urn:small>", "<urn:b>"],
            ],
        ),
    )?;
    live.expect(
        &format!("SELECT ?o WHERE {{ {selected} GRAPH ?g {{ ?g (<urn:p>+/<urn:p>?)+ ?o }} }}"),
        &select(&["o"], &[["<urn:b>"]]),
    )?;
    // The text of a literal is not a call that makes the start unknown.
    live.expect(
        "SELECT (COUNT(?o) AS ?n) WHERE { ?x <urn:name> 'rand()' . ?x <urn:p>+ ?o }",
        &select(
            &["n"],
            &[["\"1500\"^^<http://www.w3.org/2001/XMLSchema#integer>"]],
        ),
    )?;
    let sorted = "?x <urn:name> 'Ann' } ORDER BY EXISTS { ?x <urn:p>+ ?y }";
    let expected = select(&["x"], &[["<urn:n0>"]]);
    live.expect(&format!("SELECT ?x WHERE {{ {sorted}"), &expected)?;
    live.expect(
        &format!("SELECT ?x WHERE {{ {{ SELECT ?x {{ {sorted} LIMIT 1 }} }}"),
        &expected,
    )
}

fn construct_follows_property_paths(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> <urn:b> . <urn:b> <urn:p> <urn:c> . <urn:c> <urn:q> <urn:d> .")?;
    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT { <urn:a> <urn:reaches> ?o } WHERE { <urn:a> <urn:p>*/<urn:q>? ?o }");
    let turtle = live.send::<String>(&command)?;
    // An RDF graph has no order.
    let mut statements: Vec<_> = turtle.lines().collect();
    statements.sort_unstable();
    check_eq(
        "CONSTRUCT from a property path",
        &vec![
            "<urn:a> <urn:reaches> <urn:a> .",
            "<urn:a> <urn:reaches> <urn:b> .",
            "<urn:a> <urn:reaches> <urn:c> .",
            "<urn:a> <urn:reaches> <urn:d> .",
        ],
        &statements,
    )
}

fn iris_lose_their_dot_segments(live: &mut Live) -> Outcome {
    live.create()?;
    // RFC 3986 (5.2.4): the slash after a first segment stays when `..` takes the segment out.
    for (reference, iri) in [
        ("g/../h", "<urn:/h>"),
        ("g/..", "<urn:/>"),
        ("a/b/../../../c", "<urn:/c>"),
        ("./g", "<urn:g>"),
        ("../g/.", "<urn:g/>"),
        ("..", "<urn:>"),
    ] {
        live.expect(
            &format!("BASE <urn:x:y> SELECT (IRI(\"{reference}\") AS ?i) {{}}"),
            &select(&["i"], &[[iri]]),
        )?;
    }
    for (reference, iri) in [
        ("//other/a/../b", "<http://other/b>"),
        ("//h/./", "<http://h/>"),
        ("//u@h:1/a/..?q=../x#/./f", "<http://u@h:1/?q=../x#/./f>"),
    ] {
        live.expect(
            &format!("BASE <http://example.org/d/x> SELECT (IRI(\"{reference}\") AS ?i) {{}}"),
            &select(&["i"], &[[iri]]),
        )?;
    }
    Ok(())
}

fn dates_of_any_year_have_a_value(live: &mut Live) -> Outcome {
    live.create()?;
    for (date, valid) in [
        ("10000-01-01", true),
        ("-0044-03-15Z", true),
        ("2000-02-30", false),
        ("2000-01-01T00:00:00", false),
    ] {
        // Known values of different types are unequal, and others cannot be compared.
        live.expect(
            &format!(
                "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
                 ASK {{ FILTER(COALESCE(\"{date}\"^^xsd:date != 5, false)) }}"
            ),
            &ask(valid),
        )?;
    }
    Ok(())
}

/// SPARQL 1.1 (13) keeps the blank nodes of several `FROM` graphs apart. The module keeps a node that
/// one import shares between graphs on purpose, as documented in the SPARQL reference (#227).
fn merged_graphs_share_blank_nodes(live: &mut Live) -> Outcome {
    live.create()?;
    let [triples, statements, _] = live
        .insert(
            "<urn:g1> { _:b <urn:p> 1 . } <urn:g2> { _:b <urn:q> 2 . }",
            &["FORMAT", "trig"],
        )
        .map_err(Failure::in_setup)?;
    check_eq(
        "triples, any statement executed",
        &(2, true),
        &(triples, statements > 0),
    )
    .map_err(Failure::in_setup)?;
    for query in [
        "ASK { GRAPH <urn:g1> { ?b <urn:p> 1 } }",
        "ASK { GRAPH <urn:g2> { ?b <urn:q> 2 } }",
    ] {
        live.expect(query, &ask(true)).map_err(Failure::in_setup)?;
    }
    live.expect(
        "SELECT (COUNT(DISTINCT ?b) AS ?n) FROM <urn:g1> FROM <urn:g2> { ?b ?p ?o }",
        &select(
            &["n"],
            &[["\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"]],
        ),
    )?;
    live.expect(
        "ASK FROM <urn:g1> FROM <urn:g2> { ?b <urn:p> 1 ; <urn:q> 2 }",
        &ask(true),
    )
}

/// Clients can send one dataset in several N-Triples documents (#246). As Turtle, the same document
/// has new blank nodes.
fn ntriples_keep_the_labels_of_blank_nodes(live: &mut Live) -> Outcome {
    live.create()?;
    let count = |n: usize| {
        let n = format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
        select(&["n"], &[[n]])
    };
    let nodes = "SELECT (COUNT(DISTINCT ?b) AS ?n) { ?b ?p ?o }";
    let first = "_:n <urn:p> \"1\" .\n";
    for data in [first, "_:n <urn:q> \"2\" .\n", first] {
        live.insert(data, &["FORMAT", "ntriples"])?;
    }
    live.expect(nodes, &count(1))?;
    live.expect("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }", &count(2))?;
    // A file, whose batches also share the labels, reaches the same node.
    let file = format!("{first}_:n <urn:r> \"3\" .\n_:n <urn:s> \"4\" .\n");
    for _ in 0..2 {
        let [triples, _, errors, ..] = live.bulk_insert("nt", &file, 1)?;
        check_eq("triples, errors", &[3, 0], &[triples, errors])?;
    }
    live.expect(nodes, &count(1))?;
    live.expect("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }", &count(4))?;
    live.insert(first, &["FORMAT", "turtle"])?;
    live.expect(nodes, &count(2))
}

/// The module computes hashes between two queries, and each operation sees the changes before it.
fn updates_compute_hashes(live: &mut Live) -> Outcome {
    live.create()?;
    let [_, deleted, inserted] = live.update(
        "INSERT DATA { <urn:a> <urn:mbox> \"abc\" } ;
         DELETE { ?s <urn:mbox> ?m } INSERT { ?s <urn:sum> ?h }
         WHERE { ?s <urn:mbox> ?m BIND(SHA1(?m) AS ?h) } ;
         INSERT { ?s <urn:twice> ?h } WHERE { ?s <urn:sum> ?m BIND(MD5(?m) AS ?h) }",
    )?;
    check_eq("deleted, inserted", &[1, 3], &[deleted, inserted])?;
    live.expect_statements(&[
        [
            "<urn:a>",
            "<urn:sum>",
            "\"a9993e364706816aba3e25717850c26c9cd0d89d\"",
        ],
        [
            "<urn:a>",
            "<urn:twice>",
            "\"74076346dee6d87ffe0f2f069dda57bb\"",
        ],
    ])?;
    // `WITH` names the default graph only, so the other graphs are still there.
    live.update(
        "CLEAR ALL ; INSERT DATA { GRAPH <urn:g> { <urn:a> <urn:p> \"abc\" } } ;
         WITH <urn:w> INSERT { ?s <urn:sum> ?h }
         WHERE { GRAPH <urn:g> { ?s <urn:p> ?o } BIND(MD5(?o) AS ?h) }",
    )?;
    live.expect(
        "SELECT ?h { GRAPH <urn:w> { <urn:a> <urn:sum> ?h } }",
        &select(&["h"], &[["\"900150983cd24fb0d6963f7d28e17f72\""]]),
    )
}

/// The texts are too large together, although each is small.
fn hashes_of_too_many_bytes_are_an_error(live: &mut Live) -> Outcome {
    live.create()?;
    live.cypher_setup(
        "WITH reduce(text = 'aaaaaaaaaaaaaaaa', i IN range(1, 16) | text + text) AS text \
         UNWIND range(1, 70) AS i CREATE (:Resource {uri: 'urn:' + i, isBlank: false}) \
         -[:_unnamed {predicate: 'urn:p'}]->(:Literal {value: text + i, \
         datatype: 'http://www.w3.org/2001/XMLSchema#string'})",
    )?;
    let hashes = |limit: usize| {
        format!(
            "SELECT (COUNT(?h) AS ?c) {{ {{ SELECT ?t {{ ?s <urn:p> ?t }} LIMIT {limit} }} \
             BIND(MD5(?t) AS ?h) }}"
        )
    };
    live.expect(&hashes(10), &select(&["c"], &[["10"]]))?;
    let mut query = redis::cmd("RDF.QUERY");
    query.arg(live.graph()).arg(hashes(70));
    match live.send::<redis::Value>(&query) {
        Err(Failure::Wrong(error)) if error.contains("64 MiB") => Ok(()),
        other => Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    }
}

fn known_iris_are_found_in_all_patterns(live: &mut Live) -> Outcome {
    // An index does not find the second one.
    for iri in ["urn:known".to_owned(), format!("urn:{}", "k".repeat(4_096))] {
        live.load(&format!(
            "<urn:a> <urn:p> <{iri}> , <urn:other> . <urn:b> <urn:p> <urn:other> . \
             <{iri}> <urn:q> <{iri}> , \"x\" ."
        ))?;
        let one = select(&["s"], &[["<urn:a>"]]);
        live.expect(&format!("SELECT ?s {{ ?s <urn:p> <{iri}> }}"), &one)?;
        let exists = format!(
            "SELECT ?s {{ ?s <urn:p> <urn:other> FILTER EXISTS {{ ?s <urn:p> <{iri}> }} }}"
        );
        live.expect(&exists, &one)?;
        let minus =
            format!("SELECT ?s {{ ?s <urn:p> <urn:other> MINUS {{ ?s <urn:p> <{iri}> }} }}");
        live.expect(&minus, &select(&["s"], &[["<urn:b>"]]))?;
        let optional = format!(
            "SELECT ?s ?o {{ ?s <urn:p> <urn:other> \
             OPTIONAL {{ ?s <urn:p> <{iri}> . <{iri}> <urn:q> ?o FILTER(isLiteral(?o)) }} }}"
        );
        live.expect(
            &optional,
            &select(&["s", "o"], &[["<urn:a>", "\"x\""], ["<urn:b>", ""]]),
        )?;
        let missing = format!(
            "SELECT ?s ?o {{ ?s <urn:p> <{iri}> OPTIONAL {{ <urn:missing> <urn:q> ?o }} }}"
        );
        live.expect(&missing, &select(&["s", "o"], &[["<urn:a>", ""]]))?;
        for path in [
            format!("<urn:a> <urn:p>/<urn:q>+ ?o . <{iri}> <urn:q>+ ?o"),
            format!("<{iri}> <urn:q>* ?o . ?s <urn:p>+ <{iri}>"),
        ] {
            live.expect(
                &format!("SELECT ?o {{ {path} }}"),
                &select(&["o"], &[[format!("<{iri}>")], ["\"x\"".to_owned()]]),
            )?;
        }
        live.expect(&format!("ASK {{ <{iri}> <urn:q> <{iri}> }}"), &ask(true))?;
        live.expect(&format!("ASK {{ <{iri}> <urn:p> <{iri}> }}"), &ask(false))?;
        live.expect(
            &format!("ASK {{ <urn:missing> <urn:q> <{iri}> }}"),
            &ask(false),
        )?;
        live.update("CLEAR ALL")?;
    }
    Ok(())
}

fn predicates_with_the_same_type_are_different(live: &mut Live) -> Outcome {
    // All of these have the relationship type `a_b`, or `_unnamed` for the last two.
    let predicates = [
        "http://e/1#a-b",
        "http://e/2#a-b",
        "http://e/1#a_b",
        "urn:a",
        "urn:b",
    ];
    let data: String = predicates
        .iter()
        .map(|predicate| format!("<urn:s> <{predicate}> <{predicate}> . "))
        .collect();
    live.load(&data)?;
    for predicate in predicates {
        let object = format!("<{predicate}>");
        live.expect(
            &format!("SELECT ?o {{ ?s <{predicate}> ?o }}"),
            &select(&["o"], &[[object.as_str()]]),
        )?;
    }
    for length in [512, 513] {
        let long = format!("ASK {{ ?s <http://e/1#{}> ?o }}", "n".repeat(length));
        live.expect(&long, &ask(false))?;
    }
    live.expect(
        "SELECT ?o { ?s <http://e/1#a-b>|<urn:b> ?o }",
        &select(&["o"], &[["<http://e/1#a-b>"], ["<urn:b>"]]),
    )
}

/// The indexes of a graph that the module needs, as `label.property`
fn indexes(live: &mut Live) -> Result<Vec<String>, Failure> {
    let rows = live.cypher::<String>(
        "CALL db.indexes() YIELD label, properties, entitytype \
         WHERE entitytype = 'NODE' OR label = 'rdf:named' \
         UNWIND properties AS property WITH label + '.' + property AS name RETURN name ORDER BY name",
    )?;
    Ok(rows.concat())
}

const INDEXES: [&str; 5] = [
    "BlankNode.__FalkorSemanticKey",
    "BlankNode.uri",
    "Literal.__FalkorSemanticKey",
    "Resource.__FalkorSemanticKey",
    "Resource.uri",
];

/// All indexes that the module creates with this version of `FalkorDB`
fn expected_indexes(live: &mut Live) -> Result<Vec<String>, Failure> {
    let of_graphs = is_new_falkordb(live)?.then_some("rdf:named.graph");
    Ok(INDEXES
        .into_iter()
        .chain(of_graphs)
        .map(str::to_owned)
        .collect())
}

/// Without them, the time of an import grows with the size of the graph (#226).
fn every_import_creates_the_indexes(live: &mut Live) -> Outcome {
    let graph = live.graph().to_owned();
    let data = "<urn:a> <urn:p> \"1\" .\n";
    let expected = expected_indexes(live)?;
    let remove = |live: &mut Live| -> Outcome {
        let mut command = redis::cmd("GRAPH.DELETE");
        live.send(command.arg(&graph)).map(|_: redis::Value| ())
    };

    live.create()?;
    check_eq("CREATE", &expected, &indexes(live)?)?;
    // Indexes on relationships with these names do not count.
    remove(live)?;
    live.cypher_setup("CREATE INDEX FOR ()-[r:Literal]-() ON (r.__FalkorSemanticKey)")?;
    live.insert(data, &[])?;
    check_eq("INSERT with another index", &expected, &indexes(live)?)?;
    let mut clear = redis::cmd("RDF.GRAPH");
    let _: redis::Value = live.send(clear.arg("CLEAR").arg(&graph))?;
    check_eq("CLEAR", &expected, &indexes(live)?)?;

    remove(live)?;
    live.insert(data, &[])?;
    check_eq("INSERT", &expected, &indexes(live)?)?;
    remove(live)?;
    live.insert(data, &["ATOMIC"])?;
    check_eq("INSERT ATOMIC", &expected, &indexes(live)?)?;
    remove(live)?;
    live.bulk_insert("nt", data, 1)?;
    check_eq("BULK_INSERT", &expected, &indexes(live)?)?;
    remove(live)?;
    live.update("INSERT DATA { <urn:a> <urn:p> 1 }")?;
    check_eq("UPDATE", &expected, &indexes(live)?)
}

/// Without the index, each query for a named graph reads all named graphs (#338). A pattern with a
/// known node must not use it, as a graph can have millions of statements.
fn patterns_of_a_named_graph_start_at_the_index(live: &mut Live) -> Outcome {
    live.insert(
        "<urn:a> <urn:p> <urn:b> <urn:g> .\n<urn:b> <urn:q> <urn:c> <urn:g> .\n\
         <urn:a> <urn:p> <urn:b> <urn:h> .\n<urn:a> <urn:p> <urn:g> .\n",
        &["FORMAT", "nquads"],
    )?;
    let has_index = is_new_falkordb(live)?;
    // `FalkorDB` builds indexes in the background, and does not use them before they are ready.
    let start = Instant::now();
    loop {
        let states = live.cypher::<String>("CALL db.indexes() YIELD status RETURN status")?;
        if states.concat().iter().all(|state| state == "OPERATIONAL") {
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            return Err(Failure::Broken(format!(
                "the indexes are not ready: {states:?}"
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
    let graph = live.graph().to_owned();
    for (expected, query) in [
        (1, "SELECT * { GRAPH <urn:g> { ?s ?p ?o } }"),
        (
            1,
            "SELECT * { GRAPH <urn:g> { ?s <urn:p> ?o . ?o <urn:q> ?x } }",
        ),
        (
            1,
            "SELECT * FROM <urn:g> FROM <urn:h> { ?s <urn:p> ?o . ?o ?p ?x }",
        ),
        (
            1,
            "SELECT * { GRAPH ?g { ?s ?p ?o } FILTER(?g = <urn:g>) }",
        ),
        (1, "ASK { GRAPH <urn:g> {} }"),
        (0, "SELECT * { GRAPH <urn:g> { <urn:a> ?p ?o } }"),
        (0, "SELECT * { GRAPH <urn:g> { ?s ?p <urn:c> } }"),
        (
            0,
            "SELECT * { GRAPH <urn:g> { ?s ?p ?o . <urn:a> ?q ?s } }",
        ),
        (0, "SELECT * { GRAPH ?g { ?s ?p ?o . <urn:a> ?q ?s } }"),
        (
            0,
            "SELECT * { GRAPH ?g { <urn:a> ?p ?o } FILTER(?g = <urn:g>) }",
        ),
        (
            0,
            "SELECT * FROM <urn:g> FROM <urn:h> { <urn:a> ?p ?o }",
        ),
        (
            0,
            "SELECT * { <urn:a> <urn:p> ?s GRAPH <urn:g> { ?s ?p ?o } }",
        ),
        // Neither the name of the graph nor its property is a variable.
        (
            1,
            "SELECT * { GRAPH <urn:g> { ?s <urn:p> ?o . ?o <urn:q> ?g } }",
        ),
        (
            1,
            "SELECT * { GRAPH <urn:g> { ?s <urn:p> ?o . ?o <urn:q> ?graph } }",
        ),
        // The starts and steps of a path from known nodes. If a named graph is given, two of the
        // three queries only look with the index if it exists.
        (
            2,
            "SELECT * { <urn:a> <urn:p> ?s GRAPH <urn:g> { ?s <urn:q>* ?o } }",
        ),
        (
            2,
            "SELECT * FROM <urn:h> FROM NAMED <urn:g> { <urn:a> <urn:p> ?s GRAPH ?g { ?s <urn:q>* ?o } }",
        ),
        (
            0,
            "SELECT * FROM <urn:g> FROM <urn:h> { <urn:a> <urn:p> ?s . ?s <urn:q>* ?o }",
        ),
        // Each row of the first pattern would need a search.
        (0, "SELECT * { GRAPH <urn:g> { ?s ?p ?o . ?x ?p ?y } }"),
    ] {
        let commands = live.commands_during(|live| live.query(query).map(drop))?;
        let queries = commands
            .iter()
            .filter_map(|command| command.split_once("\"GRAPH.RO_QUERY\" "))
            .filter_map(|(_, rest)| rest.split("\" \"").nth(1))
            .filter(|cypher| cypher.contains("MATCH"));
        // A path has queries for its starts and steps before the main one.
        let mut searches = 0;
        let mut plans = String::new();
        for cypher in queries {
            // `MONITOR` escapes these.
            let cypher = cypher
                .trim_end_matches('"')
                .replace("\\n", "\n")
                .replace("\\\"", "\"");
            let plan: Vec<String> =
                live.send(redis::cmd("GRAPH.EXPLAIN").arg(&graph).arg(&cypher))?;
            let uses = |step: &&String| step.contains("Edge By Index Scan");
            searches += plan.iter().filter(uses).count();
            plans += &format!("{cypher}\n{plan:#?}\n");
        }
        if plans.is_empty() {
            return Err(Failure::Wrong(format!("no query for {query}: {commands:?}")));
        }
        let expected = if has_index { expected } else { 0 };
        check_eq(&format!("{query}\n{plans}"), &expected, &searches)?;
    }
    Ok(())
}

fn named_graphs_with_long_names_are_found(live: &mut Live) -> Outcome {
    let name = |end: &str| format!("urn:{}{end}", "x".repeat(10_000));
    let (long, other) = (name("a"), name("b"));
    live.insert(
        &format!("<urn:s> <urn:p> \"1\" <{long}> .\n<urn:s> <urn:p> \"2\" <{other}> .\n"),
        &["FORMAT", "nquads"],
    )?;
    let one = &select(&["o"], &[["\"1\""]]);
    live.expect(
        &format!("SELECT ?o {{ GRAPH <{long}> {{ ?s ?p ?o }} }}"),
        one,
    )?;
    live.expect(&format!("SELECT ?o FROM <{long}> {{ ?s ?p ?o }}"), one)?;
    let counts = live.update(&format!("DROP GRAPH <{long}>"))?;
    check_eq("deleted statements", &1, &counts[1])?;
    live.expect(
        "SELECT ?o { GRAPH ?g { ?s ?p ?o } }",
        &select(&["o"], &[["\"2\""]]),
    )
}

/// Other clients wait until all of the default graph is read (#338).
fn clearing_a_named_graph_does_not_read_the_default_graph(live: &mut Live) -> Outcome {
    live.create()?;
    let data = "INSERT DATA { <urn:a> <urn:p> 1 GRAPH <urn:g> { <urn:a> <urn:p> 1, 2 } \
                GRAPH <urn:h> { <urn:a> <urn:p> 1 } }";
    let named = "SELECT (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o } }";
    let default = "ASK { <urn:a> <urn:p> 1 }";
    for (update, deleted, left) in [
        ("DROP SILENT GRAPH <urn:none>", 0, 3),
        ("CREATE GRAPH <urn:none>", 0, 3),
        ("DROP GRAPH <urn:g>", 2, 1),
        ("CLEAR NAMED", 3, 0),
    ] {
        live.update("CLEAR ALL")?;
        live.update(data)?;
        let mut counts = [0; 3];
        let commands = live.commands_during(|live| {
            counts = live.update(update)?;
            Ok(())
        })?;
        check_eq(update, &deleted, &counts[1])?;
        for command in commands.iter().filter(|command| command.contains("MATCH")) {
            let is_limited = command.contains("[r:`rdf:named`]");
            check_eq(&format!("{update}: {command}"), &true, &is_limited)?;
        }
        let count = format!("\"{left}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
        live.expect(named, &select(&["n"], &[[&*count]]))?;
        live.expect(default, &ask(true))?;
    }
    // A statement of another type is in the default graph for queries, also with a graph.
    live.update("CLEAR ALL")?;
    live.cypher_setup(
        "CREATE (:Resource {uri: 'urn:a', isBlank: false})\
         -[:p {predicate: 'http://e.org/p', graph: 'urn:g'}]->(:Resource {uri: 'urn:b', isBlank: false})",
    )?;
    let statement = "ASK { <urn:a> <http://e.org/p> <urn:b> }";
    live.update("DROP GRAPH <urn:g> ; CLEAR NAMED")?;
    live.expect(statement, &ask(true))?;
    live.update("CLEAR DEFAULT")?;
    live.expect(statement, &ask(false))
}

/// All labels, properties and relationships
fn stored_graph(live: &mut Live) -> Result<Vec<Vec<String>>, Failure> {
    const ID: &str = "coalesce(X.uri, X.__FalkorSemanticKey)";
    let (node, end) = (ID.replace('X', "n"), ID.replace('X', "o"));
    let mut all = Vec::new();
    for query in [
        format!("MATCH (n) UNWIND labels(n) AS label RETURN {node}, label"),
        format!("MATCH (n) UNWIND keys(n) AS name RETURN {node}, name, toJSON(n[name])"),
        format!(
            "MATCH (n)-[e]->(o) UNWIND keys(e) AS name \
             RETURN {node}, type(e), e.predicate, coalesce(e.graph, ''), name, toJSON(e[name]), {end}"
        ),
        "MATCH ()-[e]->() RETURN 'relationships', toString(count(e))".to_owned(),
    ] {
        all.extend(live.cypher::<String>(&query)?);
    }
    all.sort();
    Ok(all)
}

/// Creates a graph with a constraint, for which each subject has its own transaction.
fn create_with_constraint(live: &mut Live, label: &str) -> Outcome {
    live.cypher_setup("RETURN 1")?;
    live.send(
        redis::cmd("GRAPH.CONSTRAINT")
            .arg("CREATE")
            .arg(live.graph())
            .arg(&["MANDATORY", "NODE", label, "PROPERTIES", "1", "name"]),
    )
    .map(|_: redis::Value| ())
    .map_err(Failure::in_setup)
}

fn remove_graph(live: &mut Live) -> Outcome {
    let graph = live.graph().to_owned();
    live.send(redis::cmd("GRAPH.DELETE").arg(graph))
        .map(|_: redis::Value| ())
}

/// Unlike [`remove_graph`], this also removes it from the list of RDF graphs.
fn drop_graph(live: &mut Live) -> Outcome {
    let graph = live.graph().to_owned();
    live.send(redis::cmd("RDF.GRAPH").arg("DROP").arg(graph))
        .map(|_: redis::Value| ())
}

/// Whether `FalkorDB` has the version 6.4.1 or a newer one. The module then writes all steps with one query,
/// see `can_join` in `rdf_insert.rs`, and has an index on the graphs of statements.
fn is_new_falkordb(live: &mut Live) -> Result<bool, Failure> {
    let modules: Vec<HashMap<String, redis::Value>> =
        live.send(redis::cmd("MODULE").arg("LIST"))?;
    let version = modules.iter().find_map(|module| {
        let name: String = redis::from_redis_value(module.get("name")?.clone()).ok()?;
        let version = redis::from_redis_value::<i64>(module.get("ver")?.clone()).ok()?;
        (name == "graph").then_some(version)
    });
    Ok(version.is_some_and(|version| version >= 60401))
}

/// Import data, and return the number of grouped queries and whether statements for one subject
/// wrote it.
fn writes_of(
    live: &mut Live,
    command: &str,
    format: &str,
    data: &str,
) -> Result<(usize, bool), Failure> {
    let commands = live.commands_during(|live| match command {
        "bulk" => live.bulk_insert(format, data, 1000).map(drop),
        "update" => live.update(data).map(drop),
        _ => {
            let format = if format == "nt" { "ntriples" } else { "nquads" };
            live.insert(data, &["FORMAT", format]).map(drop)
        }
    })?;
    let count = |start: &str| {
        let start = format!("\"{}\" \"{start}", live.graph());
        commands
            .iter()
            .filter(|command| command.contains("\"GRAPH.QUERY\"") && command.contains(&start))
            .count()
    };
    Ok((count("CYPHER rows_"), count("MERGE (s:") > 0))
}

/// `FalkorDB` 6.4 builds indexes in the background, but not while a command has the main thread.
/// Without them, the time of an import grows with the square of its size.
fn imports_wait_for_new_indexes(live: &mut Live) -> Outcome {
    let triples: String = (0..50)
        .map(|index| format!("<urn:s{index}> <urn:p> \"{index}\" .\n"))
        .collect();
    // The server must fetch this context, so another thread does the insert.
    live.endpoints().set(|_| {
        let context = r#"{"@context": {"p": "urn:p"}}"#;
        Response::document("application/ld+json", context)
    });
    let nodes: Vec<String> = (0..50)
        .map(|index| format!(r#"{{"@id": "urn:s{index}", "p": "{index}"}}"#))
        .collect();
    let json_ld = format!(
        r#"{{"@context": "http://example.org/context/many", "@graph": [{}]}}"#,
        nodes.join(",")
    );
    for import in ["bulk", "insert", "remote context"] {
        let commands = live.commands_during(|live| match import {
            "bulk" => live.bulk_insert("nt", &triples, 1000).map(drop),
            "insert" => live.insert(&triples, &["FORMAT", "ntriples"]).map(drop),
            _ => live.insert(&json_ld, &["FORMAT", "jsonld"]).map(drop),
        })?;
        let last = |text: &str| commands.iter().rposition(|command| command.contains(text));
        let first_write = commands
            .iter()
            .position(|command| command.contains("MERGE ("));
        let (created, checked) = (last("CREATE INDEX"), last("RETURN status"));
        if created.is_none() || created >= checked || checked >= first_write {
            return Err(Failure::Wrong(format!(
                "{import}: indexes created at {created:?}, ready at {checked:?}, \
                 first write at {first_write:?}"
            )));
        }
        remove_graph(live)?;
    }
    Ok(())
}

/// Only some of them get a thread, but none may fail.
fn many_imports_at_the_same_time_work(live: &mut Live) -> Outcome {
    const IMPORTS: i64 = 12;
    live.create()?;
    let mut imports = Vec::new();
    for import in 0..IMPORTS {
        let triples: String = (0..500)
            .map(|index| format!("<urn:s{import}/{index}> <urn:p> <urn:o{index}> .\n"))
            .collect();
        let path = live.write_fixture(&format!("many{import}.nt"), &triples)?;
        let mut command = redis::cmd("RDF.BULK_INSERT");
        command.arg(live.graph()).arg(path).arg(&["BATCH", "50"]);
        imports.push((command, live.connect()?));
    }
    // The last one also needs a document, for which the main thread cannot wait.
    live.endpoints().set(|_| {
        let context = r#"{"@context": {"p": "urn:p"}}"#;
        Response::document("application/ld+json", context)
    });
    let json_ld = r#"{"@context": "http://example.org/context/busy", "@id": "urn:j", "p": "j"}"#;
    let path = live.write_fixture("many.jsonld", json_ld)?;
    let mut with_context = redis::cmd("RDF.BULK_INSERT");
    with_context.arg(live.graph()).arg(path);
    let mut connection = live.connect()?;
    std::thread::scope(|scope| {
        let imports: Vec<_> = imports
            .iter_mut()
            .map(|(command, connection)| scope.spawn(|| command.query::<Vec<i64>>(connection)))
            .collect();
        let counts: Vec<i64> = with_context.query(&mut connection)?;
        check_eq("counts with a context", &vec![1, 1, 0, 1, 0], &counts)?;
        for import in imports {
            let counts = import
                .join()
                .map_err(|_| Failure::Broken("the import panicked".into()))??;
            check_eq("counts", &vec![500, 500, 0, 10, 500], &counts)?;
        }
        Ok::<_, Failure>(())
    })?;
    let rows = live.cypher::<i64>("MATCH ()-[e]->() RETURN count(e)")?;
    check_eq("statements", &(IMPORTS * 500 + 1), &rows[0][0])
}

/// The server can answer other clients between two batches.
fn other_clients_work_during_bulk_inserts(live: &mut Live) -> Outcome {
    const TRIPLES: i64 = 5_000;
    let triples: String = (0..TRIPLES)
        .map(|index| format!("<urn:s{index}> <urn:p> <urn:o> .\n"))
        .collect();
    live.create()?;
    let path = live.write_fixture("other_clients.nt", &triples)?;
    let mut import = redis::cmd("RDF.BULK_INSERT");
    import.arg(live.graph()).arg(path).arg(&["BATCH", "100"]);
    let mut connection = live.connect()?;
    let mut partial = 0;
    let counts: Vec<i64> = std::thread::scope(|scope| {
        let import = scope.spawn(move || import.query(&mut connection));
        while !import.is_finished() {
            let rows = live.cypher::<i64>("MATCH ()-[e]->() RETURN count(e)")?;
            partial += i32::from((1..TRIPLES).contains(&rows[0][0]));
        }
        let reply = import
            .join()
            .map_err(|_| Failure::Broken("the import panicked".into()))?;
        reply.map_err(Failure::from)
    })?;
    if counts != [TRIPLES, TRIPLES, 0, 50, TRIPLES] || partial == 0 {
        return Err(Failure::Wrong(format!(
            "the import returned {counts:?}, and {partial} queries saw a part of it"
        )));
    }
    Ok(())
}

/// N-Triples with each kind of term and property
fn varied_triples() -> String {
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let long = "x".repeat(5_000);
    // `FalkorDB` has a limit of 512 bytes.
    let name = "n".repeat(500);
    let longer = "é".repeat(600);
    let mut triples = format!(
        r#"<urn:s> <http://e/1#name> "first" .
<urn:s> <http://e/1#name> "it's \"quoted\" \\ \n\t\u0001 é 😀 $rows" .
<urn:s> <http://e/1#name> "first" .
<urn:s> <http://e/2#name> "other namespace" .
<urn:s> <http://e/1#label> "" .
<urn:s> <http://e/1#label> "a"@EN .
<urn:s> <http://e/1#label> "a"@en .
<urn:s> <http://e/1#label> "a" .
<urn:s> <http://e/1#uri> "reserved" .
<urn:s> <http://e/1#{name}> "{long}" .
<urn:s> <http://e/1#{longer}> "{long}" .
<urn:s> <http://e/1#{longer}> <urn:p> .
<urn:s> <http://e/1#{longer}2> "2" .
<urn:{long}> <urn:p> <urn:{long}> .
<urn:s> <urn:p> <urn:{long}> .
<urn:s> <urn:p> <urn:s> .
<urn:s> <urn:p> _:b .
_:b <urn:p> <urn:s> .
_:b <http://e/1#name> "blank" .
<urn:s> <{RDF}type> <http://e/1#Person> .
<urn:t> <{RDF}type> <http://e/1#Person> .
<urn:t> <{RDF}type> <http://e/1#Resource> .
_:b <{RDF}type> <http://e/1#Some-Class> .
<urn:s> <http://e/1#list> _:l1 .
_:l1 <{RDF}first> "one" .
_:l1 <{RDF}rest> _:l2 .
_:l2 <{RDF}first> "2"^^<{XSD}integer> .
_:l2 <{RDF}rest> <{RDF}nil> .
"#
    );
    // Each type of property, and values that are not of their datatype.
    for (index, (value, datatype)) in [
        ("-010", "integer"),
        ("99999999999999999999", "integer"),
        ("-9223372036854775808", "long"),
        ("1.50", "decimal"),
        ("-1.5E300", "double"),
        ("INF", "double"),
        ("true", "boolean"),
        ("maybe", "boolean"),
        ("2026-02-28", "date"),
        ("2026-02-31", "date"),
        ("2026-02-28T10:00:00", "dateTime"),
    ]
    .iter()
    .enumerate()
    {
        for name in [format!("v{index}"), "shared".to_owned()] {
            triples.push_str(&format!(
                "<urn:v{index}> <http://e/1#{name}> \"{value}\"^^<{XSD}{datatype}> .\n\
                 <urn:all> <http://e/1#{name}> \"{value}\"^^<{XSD}{datatype}> .\n"
            ));
        }
    }
    triples
}

fn grouped_writes_leave_the_same_graph(live: &mut Live) -> Outcome {
    let triples = varied_triples();
    // Statements that are only in named graphs, in both, and in two of them.
    let quads = triples
        .lines()
        .filter(|line| !line.contains("_:"))
        .map(|line| {
            let statement = line.trim_end_matches(" .");
            format!(
                "{line}\n{statement} <urn:g1> .\n{statement} <urn:g2> .\n{statement} <urn:g1> .\n"
            )
        })
        .collect::<String>()
        + "<urn:only> <urn:p> \"named\" <urn:g1> .\n";
    let joins = is_new_falkordb(live)?;
    for (command, format, data) in [
        ("bulk", "nt", &triples),
        ("bulk", "nq", &quads),
        ("insert", "nt", &triples),
        ("insert", "nq", &quads),
    ] {
        let (queries, statements) = writes_of(live, command, format, data)?;
        let expected = match (joins, command) {
            (true, _) => (1, false),
            // This depends on the number of subjects.
            (false, "bulk") => (queries, statements),
            (false, _) => (0, true),
        };
        check_eq(
            &format!("{command} {format}"),
            &expected,
            &(queries, statements),
        )?;
        let grouped = stored_graph(live)?;
        writes_of(live, command, format, data)?;
        check_eq("repeated import", &grouped, &stored_graph(live)?)?;
        remove_graph(live)?;
        create_with_constraint(live, "Unused")?;
        check_eq(
            "statements",
            &(0, true),
            &writes_of(live, command, format, data)?,
        )?;
        check_eq(
            &format!("{command} {format}"),
            &stored_graph(live)?,
            &grouped,
        )?;
        remove_graph(live)?;
    }
    Ok(())
}

fn updates_with_one_query_leave_the_same_graph(live: &mut Live) -> Outcome {
    let triples: String = varied_triples()
        .lines()
        .filter(|line| !line.contains("_:"))
        .map(|line| format!("{line}\n"))
        .collect();
    let named = "<urn:s> <http://e/1#name> \"named\" , \"first\" . <urn:n> <urn:p> <urn:s> .";
    let quads =
        format!("{{ {triples} GRAPH <urn:g1> {{ {named} }} GRAPH <urn:g2> {{ {named} }} }}");
    let joins = is_new_falkordb(live)?;
    for update in [
        format!("INSERT DATA {quads}"),
        format!("INSERT {quads} WHERE {{}}"),
        format!("INSERT DATA {quads} ; DELETE DATA {{ <urn:s> <urn:p> <urn:s> }}"),
    ] {
        let name = update.split('{').next().unwrap_or_default().to_owned();
        let counts = live.update(&update)?;
        let expected = stored_graph(live)?;
        drop_graph(live)?;

        let writes = writes_of(live, "update", "", &update)?;
        check_eq(&name, &(usize::from(joins), !joins), &writes)?;
        check_eq(&name, &expected, &stored_graph(live)?)?;
        drop_graph(live)?;

        create_with_constraint(live, "Unused")?;
        let of_statements = live.update(&update)?;
        check_eq(&format!("{name}counts"), &of_statements, &counts)?;
        check_eq(
            &format!("{name}statements"),
            &stored_graph(live)?,
            &expected,
        )?;
        let writes = writes_of(live, "update", "", &update)?;
        check_eq(&format!("{name}with a constraint"), &(0, true), &writes)?;
        drop_graph(live)?;
    }
    Ok(())
}

/// After a deletion, a property has the value of the oldest statement that is left, also if
/// different steps wrote the statements.
fn deletions_restore_the_oldest_value(live: &mut Live) -> Outcome {
    const DATE: &str = "^^<http://www.w3.org/2001/XMLSchema#date>";
    let values = [
        ("1", "\"a\"".to_owned()),
        ("2", "\"b\"".to_owned()),
        ("1", format!("\"2026-01-01\"{DATE}")),
        ("2", "\"c\"".to_owned()),
        ("1", "\"d\"".to_owned()),
    ];
    // The other subject has the predicates in the other order.
    let data: String =
        std::iter::once("<urn:t> <http://e/2#name> \"x\" .\n".to_owned())
            .chain(values.iter().map(|(namespace, value)| {
                format!("<urn:s> <http://e/{namespace}#name> {value} .\n")
            }))
            .chain(["<urn:t> <http://e/1#name> \"y\" .\n".to_owned()])
            .collect();
    for command in ["bulk", "insert"] {
        live.create()?;
        writes_of(live, command, "nt", &data)?;
        let mut stored = Vec::new();
        // Always delete the statement with the current value, which is the last one at first.
        for (namespace, value) in values.iter().rev().take(1).chain(&values[..4]) {
            let query = "MATCH (s:Resource {uri: 'urn:s'}) RETURN toString(s.name)";
            stored.push(live.cypher::<String>(query)?[0][0].clone());
            live.delete(["<urn:s>", &format!("<http://e/{namespace}#name>"), value])?;
        }
        check_eq(
            command,
            &["d", "a", "b", "2026-01-01", "c"]
                .map(str::to_owned)
                .to_vec(),
            &stored,
        )?;
        drop_graph(live)?;
    }
    Ok(())
}

/// Values that alternate between predicates with the same name need a step each, but one statement
/// has them all.
fn alternating_predicates_need_few_queries(live: &mut Live) -> Outcome {
    let statements = |names: usize| {
        (0..names * 16).map(move |index| {
            let (name, namespace) = (index % names, index / names % 2);
            [
                format!("<http://e/{namespace}#n{name}>"),
                format!("\"{index}\""),
            ]
        })
    };
    for (command, names) in [("bulk", 8), ("bulk", 20), ("insert", 8), ("insert", 20)] {
        let data: String = statements(names)
            .map(|[predicate, object]| format!("<urn:s> {predicate} {object} .\n"))
            .collect();
        let writes = writes_of(live, command, "nt", &data)?;
        check_eq(command, &(0, true), &writes)?;
        live.expect(
            "SELECT ?p ?o { <urn:s> ?p ?o }",
            &select(&["p", "o"], &statements(names).collect::<Vec<_>>()),
        )?;
        remove_graph(live)?;
    }
    Ok(())
}

/// A query with too many steps is slow, so more than 100 steps need several. An insert then
/// uses statements, as each subject must be one transaction.
fn writes_of_many_kinds_leave_the_same_graph(live: &mut Live) -> Outcome {
    let data: String = (0..360)
        .map(|index| format!("<urn:s{index}> <http://e/p{}> \"{index}\" .\n", index % 120))
        .collect();
    let (queries, statements) = writes_of(live, "bulk", "nt", &data)?;
    check_eq("bulk writes", &(true, false), &(queries > 100, statements))?;
    let grouped = stored_graph(live)?;
    remove_graph(live)?;
    let writes = writes_of(live, "insert", "nt", &data)?;
    check_eq("insert writes", &(0, true), &writes)?;
    check_eq("graph", &stored_graph(live)?, &grouped)
}

/// `FalkorDB` accepts names up to 512 bytes, for types of relationships, labels and properties.
fn long_names_can_be_inserted_found_and_deleted(live: &mut Live) -> Outcome {
    const TYPE: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
    for (name, other) in [
        ("n".repeat(512), "m".repeat(512)),
        // The first 512 bytes are the same.
        ("n".repeat(513), format!("{}m", "n".repeat(512))),
        (
            format!("{}é", "n".repeat(511)),
            format!("{}è", "n".repeat(511)),
        ),
        ("é".repeat(2_000), "é".repeat(2_001)),
    ] {
        let (name, other) = (format!("<http://e/{name}>"), format!("<http://e/{other}>"));
        let statements = [
            ["<urn:s>", &name, "\"x\""],
            ["<urn:s>", &name, "\"y\"@en"],
            ["<urn:s>", &name, "<urn:o>"],
            ["<urn:s>", &other, "\"x\""],
            ["<urn:s>", TYPE, &name],
            ["<urn:s>", TYPE, &other],
            ["<urn:s>", "<urn:short>", "<urn:o>"],
        ];
        let data = statements.map(|line| line.join(" ") + " .\n").concat();
        for way in ["insert", "atomic", "bulk", "update"] {
            live.create()?;
            match way {
                "insert" => drop(live.insert(&data, &["FORMAT", "ntriples"])?),
                "atomic" => drop(live.insert(&data, &["FORMAT", "ntriples", "ATOMIC"])?),
                "bulk" => drop(live.bulk_insert("nt", &data, 1000)?),
                _ => drop(live.update(&format!("INSERT DATA {{ {data} }}"))?),
            }
            live.expect_statements(&statements)?;
            let objects = select(&["o"], &[["\"x\""], ["\"y\"@en"], ["<urn:o>"]]);
            live.expect(&format!("SELECT ?o {{ <urn:s> {name} ?o }}"), &objects)?;
            live.expect(
                &format!("SELECT ?s {{ ?s a {other} }}"),
                &select(&["s"], &[["<urn:s>"]]),
            )?;
            check_eq("deleted", &3, &live.delete(["*", &name, "*"])?)?;
            check_eq("deleted type", &1, &live.delete(["<urn:s>", TYPE, &name])?)?;
            live.update(&format!("DELETE DATA {{ <urn:s> {other} \"x\" }}"))?;
            live.expect_statements(&[statements[5], statements[6]])?;
            // Of the names, only the label for the class that is left can remain.
            let names = live.cypher::<String>(
                "MATCH (n:Resource {uri: 'urn:s'}) UNWIND keys(n) + labels(n) AS name \
                 WITH name WHERE NOT name STARTS WITH '__FalkorSemantic' \
                 AND NOT name IN ['uri', 'isBlank', 'Resource'] RETURN name",
            )?;
            check_eq("number of names", &1, &names.len())?;
            check_eq("length of the label", &512, &names[0][0].len())?;
            drop_graph(live)?;
        }
    }
    Ok(())
}

fn insert_counts(live: &mut Live, data: &str) -> Result<Vec<i64>, Failure> {
    let graph = live.graph().to_owned();
    live.send(
        redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(data)
            .arg(&["FORMAT", "ntriples"]),
    )
}

fn constraints_reject_whole_subjects(live: &mut Live) -> Outcome {
    create_with_constraint(live, "Person")?;
    let data =
        "<urn:good> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/#Person> .\n\
                <urn:good> <http://e/#name> \"x\" .\n\
                <urn:bad> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/#Person> .\n\
                <urn:bad> <urn:p> <urn:o> .\n\
                <urn:other> <urn:p> <urn:o> .\n";
    let is_stored = |live: &mut Live| {
        live.expect("ASK { <urn:bad> ?p ?o }", &ask(false))?;
        live.expect(
            "ASK { <urn:good> <http://e/#name> \"x\" . <urn:other> <urn:p> <urn:o> }",
            &ask(true),
        )
    };
    let counts = live.bulk_insert_counts("nt", data, 1000)?;
    check_eq("counts", &vec![5, 2, 1], &counts[..3].to_vec())?;
    is_stored(live)?;
    remove_graph(live)?;
    create_with_constraint(live, "Person")?;
    check_eq("insert counts", &vec![5, 2, 1], &insert_counts(live, data)?)?;
    is_stored(live)
}

/// `FalkorDB` cannot find empty texts and those over 4,096 bytes with an index.
fn texts_of_any_length_are_stored_once(live: &mut Live) -> Outcome {
    live.create()?;
    for length in [4095, 4096, 4097, 9000] {
        let text = "x".repeat(length - 4);
        let (iri, text) = (format!("<urn:{text}>"), format!("\"{text}long\""));
        let data = format!("{iri} <urn:p> {iri} , {text} , {text}@en , \"\" .\n");
        let lines = format!(
            "{iri} <urn:p> {iri} .\n{iri} <urn:p> {text} .\n\
             {iri} <urn:p> {text}@en .\n{iri} <urn:p> \"\" .\n"
        );
        let stored = |live: &mut Live, what: &str| -> Outcome {
            let nodes = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
            let edges = live.cypher::<i64>("MATCH ()-[r]->() RETURN count(r)")?;
            check_eq(
                &format!("{what}, {length} bytes"),
                &(4, 4),
                &(nodes[0][0], edges[0][0]),
            )
        };
        live.load(&data)?;
        live.load(&data)?;
        stored(live, "INSERT")?;
        live.bulk_insert("nt", &lines, 1)?;
        stored(live, "BULK_INSERT")?;
        live.update(&format!("INSERT DATA {{ {data} }}"))?;
        stored(live, "UPDATE")?;

        live.expect(
            &format!("ASK {{ {iri} <urn:p> {iri} , {text} , {text}@en , \"\" }}"),
            &ask(true),
        )?;
        // The IRI is computed, so the server searches for its node.
        let half = length / 2;
        let (first, rest) = iri[1..iri.len() - 1].split_at(half);
        live.expect(
            &format!(
                "ASK {{ {{ SELECT ?s {{ BIND(IRI(CONCAT(\"{first}\", \"{rest}\")) AS ?s) }} }} \
                 ?s <urn:p>* ?o . FILTER(?o = \"\") }}"
            ),
            &ask(true),
        )?;

        let [_, deleted, _] =
            live.update(&format!("DELETE DATA {{ {iri} <urn:p> {iri} , {text} }}"))?;
        check_eq("deleted by UPDATE", &2, &deleted)?;
        let long_text = format!("{text}@en");
        check_eq("DELETE", &1, &live.delete([&iri, "<urn:p>", &long_text])?)?;
        let [deleted, _] = live.delete_orphans([&iri, "<urn:p>", "\"\""], &[])?[..] else {
            return Err(Failure::Wrong("unexpected reply of RDF.DELETE".into()));
        };
        check_eq("DELETE ORPHANS", &1, &deleted)?;
        let nodes = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
        check_eq("nodes left", &0, &nodes[0][0])?;
    }
    Ok(())
}

/// N-Triples can have long labels, which an index cannot find either.
fn updates_find_lists_with_long_labels(live: &mut Live) -> Outcome {
    let node = format!("_:{}", "n".repeat(5_000));
    live.create()?;
    live.insert(
        &format!(
            "<urn:s> <http://e.org/list> {node} .\n\
             {node} <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"a\" .\n\
             {node} <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> \
             <http://www.w3.org/1999/02/22-rdf-syntax-ns#nil> .\n"
        ),
        &["FORMAT", "ntriples"],
    )?;
    let arrays = "MATCH (n:Resource {uri: 'urn:s'}) WHERE n.list IS NOT NULL RETURN count(n)";
    check_eq("arrays", &vec![vec![1]], &live.cypher::<i64>(arrays)?)?;
    live.update(
        "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
         INSERT { ?n rdf:first \"b\" } WHERE { ?n rdf:first \"a\" }",
    )?;
    check_eq("arrays after", &vec![vec![0]], &live.cypher::<i64>(arrays)?)
}

/// Version 0.1.0 stored literals without a key, and graphs had no indexes.
fn graphs_of_older_versions_get_keys(live: &mut Live) -> Outcome {
    let long = "é".repeat(3000);
    let mut data = format!(
        "<urn:a> <urn:p> \"\" , \"{long}\" , \"a\"@en , \"a\" , 1 , <urn:{long}> , _:b .\n\
         <urn:{long}> <urn:p> \"b\" .\n"
    );
    // More nodes than the module reads at once.
    for number in 0..5_500 {
        writeln!(data, "<urn:{number}> <urn:n> \"n{number}\" .").unwrap();
    }
    live.create()?;
    live.bulk_insert("ttl", &data, 200)?;
    let count = |live: &mut Live| -> Result<[i64; 2], Failure> {
        let nodes = live.cypher::<i64>("MATCH (n) WHERE NOT n:BlankNode RETURN count(n)")?;
        let keys = live
            .cypher::<i64>("MATCH (n) WHERE n.__FalkorSemanticKey IS NOT NULL RETURN count(n)")?;
        let edges = live.cypher::<i64>("MATCH ()-[r]->() RETURN count(r)")?;
        // Each import has a new blank node, with one statement.
        let blank = live.cypher::<i64>("MATCH ()-[r]->(:BlankNode) RETURN count(r)")?;
        check_eq("statements", &(6 + 1 + 5_500), &(edges[0][0] - blank[0][0]))?;
        Ok([nodes[0][0], keys[0][0]])
    };
    let nodes = 2 + 6 + 2 * 5_500;
    let keys = 1 + 6 + 5_500;
    check_eq("new graph", &[nodes, keys], &count(live)?)?;

    live.cypher_setup("MATCH (n) SET n.__FalkorSemanticKey = NULL")?;
    let expected = expected_indexes(live)?;
    for index in &expected {
        let (label, property) = index.split_once('.').unwrap();
        let pattern = if label == "rdf:named" {
            "()-[n:`rdf:named`]-()".to_owned()
        } else {
            format!("(n:{label})")
        };
        live.cypher_setup(&format!("DROP INDEX FOR {pattern} ON (n.{property})"))?;
    }
    // The key of the other application's literals does not matter, but they must not be an error.
    live.cypher_setup("CREATE (:Literal {value: 5}), (:Literal)")?;
    check_eq("old graph", &[nodes + 2, 0], &count(live)?)?;
    check_eq("old graph", &Vec::<String>::new(), &indexes(live)?)?;
    live.expect("ASK { <urn:a> <urn:p> \"\" , \"a\"@en , 1 }", &ask(true))?;

    live.bulk_insert("ttl", &data, 200)?;
    check_eq("migrated graph", &[nodes + 2, keys], &count(live)?)?;
    check_eq("migrated graph", &expected, &indexes(live)?)
}

fn merged_graphs_have_each_statement_once(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:p> <urn:default> .
         <urn:g1> { <urn:a> <urn:p> <urn:b> . <urn:b> <urn:q> <urn:c> . }
         <urn:g2> { <urn:a> <urn:p> <urn:b> . <urn:b> <urn:q> <urn:c> , <urn:d> . }
         <urn:g3> { <urn:a> <urn:p> <urn:e> . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    let from = "FROM <urn:g1> FROM <urn:g2>";
    live.expect(
        &format!("SELECT ?o {from} WHERE {{ <urn:a> ?p ?o }}"),
        &select(&["o"], &[["<urn:b>"]]),
    )?;
    live.expect(
        &format!("SELECT ?o ?x {from} WHERE {{ <urn:a> <urn:p> ?o . ?o <urn:q> ?x }}"),
        &select(
            &["o", "x"],
            &[["<urn:b>", "<urn:c>"], ["<urn:b>", "<urn:d>"]],
        ),
    )?;
    live.expect(
        &format!("SELECT ?x {from} WHERE {{ <urn:a> <urn:p> ?o OPTIONAL {{ ?o <urn:q> ?x }} }}"),
        &select(&["x"], &[["<urn:c>"], ["<urn:d>"]]),
    )
}

fn collections_are_statements_for_every_import(live: &mut Live) -> Outcome {
    let data = "@prefix : <http://example.org/> . :l :list ( 1 2 ) .";
    let number = |n: i64| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    live.create()?;
    // Batches of one statement split the list.
    for batch in [None, Some(1), Some(1000)] {
        match batch {
            None => live.insert(data, &[]).map(drop)?,
            Some(batch) => live.bulk_insert("ttl", data, batch).map(drop)?,
        }
        live.expect(
            "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
            &select(&["n"], &[[number(5)]]),
        )?;
        live.expect(
            "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> SELECT ?x WHERE { \
             <http://example.org/l> <http://example.org/list>/rdf:rest*/rdf:first ?x }",
            &select(&["x"], &[[number(1)], [number(2)]]),
        )?;
        live.cypher_setup("MATCH (n) DETACH DELETE n")?;
    }
    Ok(())
}

fn updates_change_statements_and_properties(live: &mut Live) -> Outcome {
    // The key does not exist yet.
    let counts = live.update(
        r#"PREFIX e: <http://e.org/>
           INSERT DATA { e:a e:old 1 , "x"@en ; a e:T . GRAPH e:g { e:a e:old 1 } } ;
           DELETE { ?s e:old ?o } INSERT { ?s e:new ?o } WHERE { ?s e:old ?o }"#,
    )?;
    check_eq("operations, deleted, inserted", &[2, 2, 6], &counts)?;
    live.expect_statements(&[
        [
            "<http://e.org/a>",
            "<http://e.org/new>",
            "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ],
        ["<http://e.org/a>", "<http://e.org/new>", "\"x\"@en"],
        [
            "<http://e.org/a>",
            "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>",
            "<http://e.org/T>",
        ],
    ])?;
    live.expect(
        "ASK { GRAPH <http://e.org/g> { <http://e.org/a> <http://e.org/old> 1 } }",
        &ask(true),
    )?;
    let nodes: Vec<Vec<i64>> = live.cypher(
        "MATCH (n:T {uri: 'http://e.org/a'}) \
         WHERE n.old IS NULL AND n.new IS NOT NULL RETURN count(n)",
    )?;
    check_eq("projected node", &vec![vec![1]], &nodes)?;

    // Statements that are there, or not there, are not counted.
    let counts = live.update(
        "INSERT DATA { <http://e.org/a> <http://e.org/new> 1 } ; \
         DELETE DATA { <http://e.org/a> <http://e.org/new> 2 }",
    )?;
    check_eq("no change", &[2, 0, 0], &counts)?;
    check_eq("clear", &[1, 4, 0], &live.update("CLEAR ALL")?)?;
    let nodes = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
    check_eq("nodes left", &vec![vec![0]], &nodes)
}

fn updates_keep_arrays_equal_to_their_lists(live: &mut Live) -> Outcome {
    const PREFIXES: &str = "PREFIX e: <http://e.org/> \
        PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ";
    let array = "MATCH (n:Resource {uri: 'http://e.org/s'}) RETURN CASE WHEN n.items IS NULL \
                 THEN 'none' ELSE reduce(all = '', x IN n.items | all + x) END";
    for (update, expected) in [
        ("INSERT DATA { e:s e:other 1 }", "ab"),
        (
            "DELETE { ?l rdf:first 'a' } INSERT { ?l rdf:first 'c' } WHERE { ?l rdf:first 'a' }",
            "none",
        ),
        (
            "INSERT { ?l rdf:first 'c' } WHERE { ?l rdf:first 'a' }",
            "none",
        ),
        ("DELETE WHERE { e:s e:items ?l }", "none"),
        ("INSERT { ?l e:note 'c' } WHERE { ?l rdf:first 'a' }", "ab"),
    ] {
        live.update(&format!(
            "{PREFIXES} INSERT DATA {{ e:s e:items ( 'a' 'b' ) ; e:name 's' }}"
        ))?;
        let before = live.cypher::<String>(array)?;
        check_eq("array", &vec![vec!["ab".to_string()]], &before)?;
        live.update(&format!("{PREFIXES} {update}"))?;
        let after = live.cypher::<String>(array)?;
        check_eq(update, &vec![vec![expected.to_string()]], &after)?;
        live.update("CLEAR ALL")?;
    }
    Ok(())
}

/// Predicates and classes with the same local name share a type, a property and a label.
fn updates_delete_statements_of_many_subjects(live: &mut Live) -> Outcome {
    const SUBJECTS: i64 = 2_500;
    let data: String = (0..SUBJECTS)
        .map(|i| {
            format!(
                "<urn:s{i}> <http://a.org/v> {i} ; <http://b.org/v> 'b' ; <urn:x> 'x' ; \
                 <http://a.org/1-2> 1 ; a <http://a.org/C>, <http://b.org/C> . \
                 <urn:g> {{ <urn:s{i}> <http://a.org/v> {i} }}\n"
            )
        })
        .collect();
    live.create()?;
    live.insert(&data, &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    // An old relationship of a named graph
    live.cypher_setup(
        "MATCH (s:Resource {uri: 'urn:s1'}), (o:Resource {uri: 'http://a.org/C'}) \
         CREATE (s)-[:old {predicate: 'http://a.org/old', graph: 'urn:g'}]->(o)",
    )?;
    let node = "MATCH (n:Resource) WHERE n.uri STARTS WITH 'urn:s' RETURN count(n), \
                sum(CASE WHEN n.v = 'b' THEN 1 ELSE 0 END), \
                sum(CASE WHEN n.v IS NOT NULL THEN 1 ELSE 0 END), \
                sum(CASE WHEN n:C THEN 1 ELSE 0 END), \
                sum(CASE WHEN n._1_2 = 1 THEN 1 ELSE 0 END), \
                sum(CASE WHEN n._unnamed = 'x' THEN 1 ELSE 0 END)";
    let all = SUBJECTS;
    for (update, deleted, nodes) in [
        (
            "DELETE WHERE { ?s <http://a.org/v> ?v ; a <http://a.org/C> }",
            2 * all,
            [all, all, all, all, all, all],
        ),
        (
            "DELETE WHERE { ?s <http://b.org/v> ?v ; <http://a.org/1-2> ?w ; a ?c }",
            3 * all,
            [all, 0, 0, 0, 0, all],
        ),
        (
            "DELETE DATA { GRAPH <urn:g> { <urn:s1> <http://a.org/old> <http://a.org/C> } }",
            1,
            [all, 0, 0, 0, 0, all],
        ),
        ("DELETE WHERE { ?s <urn:x> ?x }", all, [all, 0, 0, 0, 0, 0]),
        (
            "DELETE WHERE { GRAPH ?g { ?s ?p ?o } }",
            all,
            [0, 0, 0, 0, 0, 0],
        ),
    ] {
        check_eq(update, &[1, deleted, 0], &live.update(update)?)?;
        let found = live.cypher::<i64>(node)?;
        // The sum of no rows is 0.
        check_eq(update, &vec![nodes.to_vec()], &found)?;
    }
    let left = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
    check_eq("nodes left", &vec![vec![0]], &left)
}

/// Many statements of one subject are found in another way than a few.
fn updates_delete_many_statements_of_one_subject(live: &mut Live) -> Outcome {
    let mut data = String::from("<urn:s> <http://e.org/v> 'keep' .\n<urn:t> <urn:p> 'v1' .\n");
    let mut nodes = Vec::new();
    for i in 0..60 {
        writeln!(
            data,
            "<urn:s> <http://e.org/v> 'v{i}' , 'v{i}'@en , {i} , <urn:v{i}> . \
             <urn:g> {{ <urn:s> <http://e.org/v> 'v{i}' }}"
        )
        .unwrap();
        nodes.push(format!("'v{i}' , 'v{i}'@EN , <urn:v{i}>"));
    }
    live.create()?;
    live.insert(&data, &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    let update = format!(
        "DELETE DATA {{ <urn:s> <http://e.org/v> {} , 'missing' }}",
        nodes.join(" , ")
    );
    let mut command = redis::cmd("RDF.UPDATE");
    command.arg(live.graph()).arg(update);
    let counts: Vec<i64> = live.send(&command)?;
    check_eq("statements of the default graph", &vec![1, 180, 0], &counts)?;
    // The integers, 'keep' and the statement of the other subject are left.
    let count = |n: i64| {
        let n = format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
        select(&["n"], &[[n]])
    };
    live.expect("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }", &count(62))?;
    live.expect(
        "SELECT (COUNT(*) AS ?n) { ?s ?p ?o FILTER(ISNUMERIC(?o)) }",
        &count(60),
    )?;
    live.expect(
        "SELECT (COUNT(*) AS ?n) { GRAPH <urn:g> { ?s ?p ?o } }",
        &count(60),
    )?;

    let mut command = redis::cmd("RDF.UPDATE");
    command
        .arg(live.graph())
        .arg("DELETE WHERE { <urn:s> ?p ?o } ; DELETE WHERE { GRAPH ?g { ?s ?p ?o } }");
    let counts: Vec<i64> = live.send(&command)?;
    check_eq("all statements", &vec![2, 121, 0], &counts)?;
    let left = live.cypher::<i64>("MATCH (n) RETURN count(n)")?;
    check_eq("nodes left", &vec![vec![2]], &left)?;

    // Many predicates, and another application's relationships.
    let data = |range: std::ops::Range<i32>| -> String {
        range
            .map(|i| format!("<urn:m> <urn:p{i}> <urn:o> . "))
            .collect()
    };
    update_counts(live, &format!("INSERT DATA {{ {} }}", data(0..90)))?;
    live.cypher::<i64>(
        "MATCH (s {uri: 'urn:m'}) CREATE (s)-[:App {predicate: 5}]->({a: 1}), \
         (s)-[:App]->({a: 2}) RETURN 1",
    )?;
    let counts = update_counts(live, &format!("DELETE DATA {{ {} }}", data(10..100)))?;
    check_eq("many predicates", &vec![1, 80, 0], &counts)?;
    live.expect("SELECT (COUNT(*) AS ?n) { <urn:m> ?p <urn:o> }", &count(10))?;
    // A resource can have properties with the names that literals use.
    let objects: String = (0..40).map(|i| format!("<urn:r{i}> , ")).collect();
    let statements = format!("<urn:m> <urn:q> {objects} <urn:named>");
    let names = "<urn:named> <http://e.org/language> 'en' ; <http://e.org/datatype> 'd' ; \
                 <http://e.org/value> 'v'";
    update_counts(live, &format!("INSERT DATA {{ {statements} . {names} }}"))?;
    let counts = update_counts(live, &format!("DELETE DATA {{ {statements} . {names} }}"))?;
    check_eq("resource with a language", &vec![1, 44, 0], &counts)?;

    // These ten, and the statement of `<urn:t>`.
    let counts = update_counts(live, "CLEAR ALL")?;
    check_eq("clear", &vec![1, 11, 0], &counts)?;
    let left = live.cypher::<i64>("MATCH ()-[r:App]->() RETURN count(r)")?;
    check_eq("application relationships", &vec![vec![2]], &left)
}

/// A short request must not make the server work or store without a limit.
fn updates_limit_the_use_of_templates(live: &mut Live) -> Outcome {
    let data: String = (0..2_000)
        .map(|i| format!("<urn:s{i}> <urn:p> {i} . "))
        .collect();
    update_counts(live, &format!("INSERT DATA {{ {data} }}"))?;
    // A literal is no subject, so these templates give no statement.
    let templates: String = (0..600).map(|i| format!("?o <urn:q{i}> 1 . ")).collect();
    // The 2,000 values alone have 187 MiB, and the tags 94 MiB. More would block the server for
    // too long for the other cases.
    let large = "x".repeat(96 * 1024);
    let tag = format!("en-x{}", "-abcdefg".repeat(6 * 1024));
    for (update, message) in [
        (
            format!("INSERT {{ {templates} }} WHERE {{ ?s <urn:p> ?o }}"),
            "templates at most 1000000 times",
        ),
        (
            format!("INSERT {{ ?s <urn:q> '{large}'@{tag} }} WHERE {{ ?s <urn:p> ?o }}"),
            "at most 256 MiB",
        ),
    ] {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(live.graph()).arg(update);
        match live.send::<redis::Value>(&command) {
            Err(Failure::Wrong(error)) if error.contains(message) => {}
            other => return Err(Failure::Wrong(format!("expected {message}, got {other:?}"))),
        }
    }
    live.expect("ASK { ?s ?p ?o . FILTER(?p != <urn:p>) }", &ask(false))
}

/// `COPY` and `MOVE` read the source before they empty the target.
fn updates_that_cannot_copy_keep_the_target(live: &mut Live) -> Outcome {
    update_counts(
        live,
        "INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 1 } <urn:d> <urn:p> 1 }",
    )?;
    // Not a term that this module stores, so reading it is an error.
    live.cypher::<i64>(
        "CREATE (:Resource {uri: 'urn:x'})
             -[:`rdf:named` {predicate: 'urn:p', graph: 'urn:damaged'}]->(:Literal {value: 5})
         RETURN 1",
    )?;
    for update in [
        "COPY <urn:damaged> TO <urn:g>",
        "MOVE <urn:damaged> TO <urn:g>",
        "COPY <urn:damaged> TO DEFAULT",
        "MOVE SILENT <urn:damaged> TO DEFAULT",
    ] {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(live.graph()).arg(update);
        live.expect_error(&command)?;
        live.expect(
            "SELECT ?s { GRAPH <urn:g> { ?s ?p ?o } }",
            &select(&["s"], &[["<urn:s>"]]),
        )?;
        live.expect("SELECT ?s { ?s ?p ?o }", &select(&["s"], &[["<urn:d>"]]))?;
    }
    Ok(())
}

fn update_counts(live: &mut Live, update: &str) -> Result<Vec<i64>, Failure> {
    let mut command = redis::cmd("RDF.UPDATE");
    command.arg(live.graph()).arg(update);
    live.send(&command)
}

/// A query for one subject has a limited size, and the limit must not reach the user.
fn updates_insert_many_statements_of_one_subject(live: &mut Live) -> Outcome {
    let data: String = (0..700).map(|i| format!("<urn:o{i}> , ")).collect();
    let update = format!("INSERT DATA {{ <urn:s> <urn:p> {data} (1 2) }}");
    check_eq("data", &vec![1, 0, 705], &update_counts(live, &update)?)?;
    let update = "DELETE { ?s <urn:p> ?o } INSERT { ?s <urn:q> ?o } WHERE { ?s <urn:p> ?o }";
    check_eq("where", &vec![1, 701, 701], &update_counts(live, update)?)?;

    // Blank nodes as objects, and lists, which also become arrays of the subject.
    let nodes: String = (0..600).map(|i| format!("_:n{i} , ")).collect();
    let lists: String = (0..600)
        .map(|i| format!("<http://e.org/l{i}> ({i} 1) ; "))
        .collect();
    let update = format!("INSERT DATA {{ <urn:b> <urn:p> {nodes} 1 ; {lists} <urn:q> 1 }}");
    let inserted = 601 + 600 * 5 + 1;
    check_eq(
        "nodes",
        &vec![1, 0, inserted],
        &update_counts(live, &update)?,
    )?;
    let arrays = "MATCH (s {uri: 'urn:b'}) \
                  RETURN size([k IN keys(s) WHERE typeOf(s[k]) = 'List' AND size(s[k]) = 2])";
    check_eq("arrays", &vec![vec![600]], &live.cypher::<i64>(arrays)?)
}

fn updates_without_new_list_statements_keep_the_array(live: &mut Live) -> Outcome {
    let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    update_counts(live, "INSERT DATA { <urn:s> <http://e.org/v> ( 'a' 'b' ) }")?;
    let array = "MATCH (s {uri: 'urn:s'}) RETURN coalesce(size(s.v), 0)";
    let same = format!("INSERT {{ ?l <{rdf}first> ?v }} WHERE {{ ?l <{rdf}first> ?v }}");
    check_eq("same", &vec![1, 0, 0], &update_counts(live, &same)?)?;
    let stored = live.cypher::<i64>(array)?;
    check_eq("array", &vec![vec![2]], &stored)?;
    let other = format!("INSERT {{ ?l <{rdf}first> 'c' }} WHERE {{ ?l <{rdf}first> 'a' }}");
    check_eq("other", &vec![1, 0, 1], &update_counts(live, &other)?)?;
    let stored = live.cypher::<i64>(array)?;
    check_eq("no array", &vec![vec![0]], &stored)?;
    // Another application's relationship on a list node is no statement.
    live.cypher::<i64>("MATCH (n:BlankNode) CREATE (n)-[:App]->({a: 1}) RETURN 1")?;
    let last = format!(
        "DELETE {{ ?l <{rdf}first> 'b' }} INSERT {{ ?l <{rdf}first> 'd' }} \
         WHERE {{ ?l <{rdf}first> 'b' }}"
    );
    check_eq("last", &vec![1, 1, 1], &update_counts(live, &last)?)
}

fn updates_without_new_statements_create_no_graph(live: &mut Live) -> Outcome {
    let nothing = "INSERT { ?s <urn:q> ?o } WHERE { ?s <urn:p> ?o }";
    check_eq("counts", &vec![1, 0, 0], &update_counts(live, nothing)?)?;
    let mut atomic = redis::cmd("RDF.UPDATE");
    atomic.arg(live.graph()).arg(nothing).arg("ATOMIC");
    let counts: Vec<i64> = live.send(&atomic)?;
    check_eq("atomic counts", &vec![1, 0, 0], &counts)?;
    let graph = live.graph().to_string();
    let exists: bool = live.send(redis::cmd("EXISTS").arg(&graph))?;
    check_eq("key exists", &false, &exists)?;
    let listed: bool = live.send(redis::cmd("SISMEMBER").arg("rdf:graphs").arg(&graph))?;
    check_eq("graph is listed", &false, &listed)?;
    let cleared = "INSERT DATA { <urn:s> <urn:p> 1 } ; CLEAR ALL";
    check_eq("counts", &vec![2, 1, 1], &update_counts(live, cleared)?)?;
    live.expect("ASK { ?s ?p ?o }", &ask(false))
}

/// `COPY` and `MOVE` start with a `DROP` of the target, also if the source has no statements.
fn updates_from_a_missing_graph_empty_the_target(live: &mut Live) -> Outcome {
    let all = "SELECT ?s { GRAPH <urn:g> { ?s ?p ?o } }";
    for (operation, rows) in [("ADD", 1), ("COPY", 0), ("MOVE", 0)] {
        update_counts(live, "INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 1 } }")?;
        update_counts(
            live,
            &format!("{operation} SILENT <urn:missing> TO <urn:g>"),
        )?;
        let expected = [["<urn:s>"]];
        live.expect(all, &select(&["s"], &expected[..rows]))?;
    }
    // A step that does nothing is counted, and another application's data is no named graph.
    live.cypher::<i64>("CREATE ({a: 1})-[:App {graph: 'urn:app'}]->({b: 1}) RETURN 1")?;
    let update = "LOAD SILENT <urn:x> ; CREATE GRAPH <urn:app> ; INSERT DATA { <urn:s> <urn:p> 1 }";
    check_eq("counts", &vec![3, 0, 1], &update_counts(live, update)?)
}

fn updates_keep_the_changes_before_a_failed_operation(live: &mut Live) -> Outcome {
    update_counts(live, "INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 1 } }")?;
    let mut command = redis::cmd("RDF.UPDATE");
    command.arg(live.graph()).arg(
        "INSERT DATA { <urn:before> <urn:p> 1 } ; CREATE GRAPH <urn:g> ;
         INSERT DATA { <urn:after> <urn:p> 1 }",
    );
    match live.send::<redis::Value>(&command) {
        // Clients can rely on the code at the start.
        Err(Failure::Wrong(error))
            if error.contains("PARTIAL") && error.contains("Step 2 of 3 failed, and changes") => {}
        other => return Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    }
    live.expect(
        "SELECT ?s { ?s ?p ?o }",
        &select(&["s"], &[["<urn:before>"]]),
    )
}

fn atomic_updates_change_all_or_nothing(live: &mut Live) -> Outcome {
    let update = |live: &mut Live, update: &str, options: &[&str]| -> Result<Vec<i64>, Failure> {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(live.graph()).arg(update).arg(options);
        live.send(&command)
    };
    let all = "SELECT ?s ?o { ?s <urn:p> ?o }";
    let data = "INSERT DATA { <urn:a> <urn:p> <urn:b> }";
    let many: String = (0..60)
        .map(|i| format!("<urn:s{i}> <urn:q> {i} . "))
        .collect();
    // The last operation is an error, because the graph has statements.
    let failing = format!(
        "DROP DEFAULT ; INSERT DATA {{ {many} GRAPH <urn:g> {{ {many} }} }} ; CREATE GRAPH <urn:g>"
    );
    let copy = format!("rdf:copy:{}", live.graph());
    let key_exists = |live: &mut Live, key: &str| -> Result<bool, Failure> {
        live.send(redis::cmd("EXISTS").arg(key))
    };

    // A failure does not create the graph.
    let failed = update(live, &failing, &["ATOMIC"]);
    check_eq("failed", &true, &failed.is_err())?;
    let graph = live.graph().to_string();
    check_eq("graph created", &false, &key_exists(live, &graph)?)?;

    let counts = update(live, data, &["atomic"])?;
    check_eq("a new graph", &vec![1, 0, 1], &counts)?;
    live.expect(all, &select(&["s", "o"], &[["<urn:a>", "<urn:b>"]]))?;
    let _: i64 = live.send(redis::cmd("EXPIRE").arg(&graph).arg(5_000))?;

    let error = match update(live, &failing, &["ATOMIC"]) {
        Err(Failure::Wrong(error)) => error,
        other => return Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    };
    if !error.contains("3 of 3 failed, and nothing is changed") {
        return Err(Failure::Wrong(error));
    }
    live.expect(all, &select(&["s", "o"], &[["<urn:a>", "<urn:b>"]]))?;
    live.expect("ASK { ?s <urn:q> ?o }", &ask(false))?;

    let replace = "DROP DEFAULT ; INSERT DATA { <urn:c> <urn:p> <urn:d> }";
    let counts = update(live, replace, &["ATOMIC", "TIMEOUT", "5000"])?;
    check_eq("replaced", &vec![2, 1, 1], &counts)?;
    live.expect(all, &select(&["s", "o"], &[["<urn:c>", "<urn:d>"]]))?;
    let expiry: i64 = live.send(redis::cmd("TTL").arg(&graph))?;
    check_eq("expiry time is kept", &true, &(expiry > 4_000))?;
    check_eq("copy left", &false, &key_exists(live, &copy)?)?;

    // Inserting a statement again gives its subject the property value again.
    for (object, options) in [(1, &[][..]), (2, &[]), (1, &["ATOMIC"])] {
        update(
            live,
            &format!("INSERT DATA {{ <urn:x> <http://e.org/v> {object} }}"),
            options,
        )?;
    }
    let mut value = redis::cmd("GRAPH.RO_QUERY");
    value
        .arg(&graph)
        .arg("MATCH (r:Resource {uri: 'urn:x'}) RETURN toString(r.v)");
    let (_, rows, _): (redis::Value, Vec<Vec<String>>, redis::Value) = live.send(&value)?;
    check_eq("property", &vec![vec!["1".to_owned()]], &rows)?;

    // A key of a client with the name of the copy is not touched, and neither is the graph.
    let _: () = live.send(redis::cmd("SET").arg(&copy).arg("mine"))?;
    let result = update(live, data, &["ATOMIC"]);
    let kept: String = live.send(redis::cmd("GET").arg(&copy))?;
    let _: i64 = live.send(redis::cmd("DEL").arg(&copy))?;
    match result {
        Err(Failure::Wrong(error)) if error.contains("is in use") => {}
        other => return Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    }
    check_eq("key of the client", &"mine".to_owned(), &kept)?;
    live.expect(all, &select(&["s", "o"], &[["<urn:c>", "<urn:d>"]]))
}

/// These errors are found before the first operation runs.
fn updates_with_an_invalid_operation_change_nothing(live: &mut Live) -> Outcome {
    live.create()?;
    for later in [
        "LOAD <http://example.org/data.ttl>",
        "INSERT { ?s <urn:p> 1 } WHERE { SERVICE <urn:x> { ?s ?p ?o } }",
        "INSERT DATA { ?s <urn:p> 1 }",
    ] {
        let mut command = redis::cmd("RDF.UPDATE");
        command
            .arg(live.graph())
            .arg(format!("INSERT DATA {{ <urn:s> <urn:p> 1 }} ; {later}"));
        live.expect_error(&command)?;
        live.expect("ASK { ?s ?p ?o }", &ask(false))?;
    }
    live.update("LOAD SILENT <http://example.org/data.ttl> ; CREATE GRAPH <urn:g>")?;
    live.update("INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 1 } }")?;
    let mut create = redis::cmd("RDF.UPDATE");
    create.arg(live.graph()).arg("CREATE GRAPH <urn:g>");
    live.expect_error(&create)?;
    live.update("CREATE SILENT GRAPH <urn:g>").map(drop)
}

fn updates_give_each_solution_its_own_blank_nodes(live: &mut Live) -> Outcome {
    live.create()?;
    live.load("<urn:a> <urn:p> 1 , 2 .")?;
    let counts =
        live.update("INSERT { ?s <urn:q> _:b . _:b <urn:r> <urn:x> } WHERE { ?s <urn:p> ?o }")?;
    check_eq("two nodes", &[1, 0, 4], &counts)?;
    // A stored blank node keeps its identity.
    live.update("DELETE { ?b <urn:r> ?x } INSERT { ?b <urn:t> ?x } WHERE { ?b <urn:r> ?x }")?;
    live.expect(
        "SELECT (COUNT(DISTINCT ?b) AS ?n) WHERE { <urn:a> <urn:q> ?b . ?b <urn:t> <urn:x> }",
        &select(
            &["n"],
            &[["\"2\"^^<http://www.w3.org/2001/XMLSchema#integer>"]],
        ),
    )
}

fn updates_with_a_graph_keep_the_others_visible(live: &mut Live) -> Outcome {
    live.create()?;
    live.update(
        "INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 1 } GRAPH <urn:h> { <urn:s> <urn:p> 2 } }",
    )?;
    // WITH only sets the default graph, while USING gives the whole dataset.
    let modify = "INSERT { ?s <urn:q> ?o } ";
    let pattern = "WHERE { ?s <urn:p> 1 . GRAPH <urn:h> { ?s <urn:p> ?o } }";
    let using = format!("WITH <urn:g> {modify} USING <urn:g> {pattern}");
    check_eq("USING", &[1, 0, 0], &live.update(&using)?)?;
    let with = format!("WITH <urn:g> {modify} {pattern}");
    check_eq("WITH", &[1, 0, 1], &live.update(&with)?)?;
    live.expect("ASK { GRAPH <urn:g> { <urn:s> <urn:q> 2 } }", &ask(true))
}

fn arrays_follow_their_lists(live: &mut Live) -> Outcome {
    const FIRST: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#first>";
    const REST: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#rest>";
    // The array of <urn:s> after a deletion, and the number of statements that are left.
    for (pattern, array, left) in [
        (["<urn:other>", "*", "*"], "abc", 11),
        (["*", "<urn:name>", "*"], "abc", 10),
        (["<urn:s>", "<http://e.org/items>", "*"], "none", 10),
        (["<urn:s>", "*", "*"], "none", 9),
        (["*", FIRST, "\"c\""], "none", 10),
        (["*", FIRST, "\"a\""], "none", 10),
        (["*", FIRST, "\"x\""], "abc", 10),
        (["*", REST, "*"], "none", 7),
        (["*", "*", "\"b\""], "none", 10),
        (["*", "*", "*"], "none", 0),
    ] {
        live.load(
            "<urn:s> <http://e.org/items> ( 'a' 'b' 'c' ) ; <urn:name> 's' .
             <urn:t> <http://e.org/items> ( 'x' ) .",
        )?;
        live.delete(pattern)?;
        let what = format!("{pattern:?}");
        let arrays: Vec<Vec<String>> = live.cypher(
            "MATCH (n:Resource {uri: 'urn:s'}) RETURN CASE WHEN n.items IS NULL THEN 'none' \
             ELSE reduce(all = '', x IN n.items | all + x) END",
        )?;
        check_eq(&what, &vec![vec![array.to_string()]], &arrays)?;
        let count = format!("\"{left}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
        live.expect(
            "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
            &select(&["n"], &[[count]]),
        )?;
        live.cypher_setup("MATCH (n) DETACH DELETE n")?;
    }
    // The property gets the value of a statement that is left, not of another broken list.
    for data in [
        "<urn:s> <http://e.org/items> 'one' .",
        "<urn:s> <http://e.org/items> ( 'x' 'y' ) .",
        "<urn:s> <http://e.org/items> ( 'x' 'z' ) .",
    ] {
        live.load(data)?;
    }
    live.delete(["*", FIRST, "\"x\""])?;
    let value: Vec<Vec<String>> =
        live.cypher("MATCH (n:Resource {uri: 'urn:s'}) RETURN toString(n.items)")?;
    check_eq(
        "value after two lists",
        &vec![vec!["one".to_string()]],
        &value,
    )?;

    // It stays if another list has the same array.
    live.cypher_setup("MATCH (n) DETACH DELETE n")?;
    for item in ["'one'", "( 01 )", "( 1 )"] {
        live.load(&format!("<urn:s> <http://e.org/items> {item} ."))?;
    }
    let size = "MATCH (n:Resource {uri: 'urn:s'}) \
                RETURN CASE WHEN typeof(n.items) = 'List' THEN size(n.items) ELSE -1 END";
    let integer = |text: &str| format!("\"{text}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    for (element, expected) in [(integer("01"), 1), (integer("1"), -1)] {
        live.delete(["*", FIRST, &element])?;
        let found = live.cypher::<i64>(size)?;
        check_eq("array of the other list", &vec![vec![expected]], &found)?;
    }

    // All lists end at one node, whose statements belong to none of them.
    live.load(&format!(
        "<urn:s> <http://e.org/items> ( 'a' 'b' ) .
         <http://www.w3.org/1999/02/22-rdf-syntax-ns#nil> {FIRST} 'outside' ."
    ))?;
    live.delete(["*", FIRST, "\"outside\""])?;
    let found = live.cypher::<i64>(size)?;
    check_eq("array after a change of rdf:nil", &vec![vec![2]], &found)?;

    // A list with more elements than single steps are read for.
    let elements: Vec<_> = (0..1_100).map(|i| format!("'e{i}'")).collect();
    live.load(&format!(
        "<urn:s> <http://e.org/items> ( {} ) .",
        elements.join(" ")
    ))?;
    check_eq("long array", &vec![vec![1_100]], &live.cypher::<i64>(size)?)?;
    live.delete(["*", FIRST, "\"e1099\""])?;
    let found = live.cypher::<i64>(size)?;
    check_eq("oldest value after the long list", &vec![vec![-1]], &found)?;

    // The routes to the head of a list whose nodes have several links are not listed.
    let mut data = String::from("<urn:n0> <urn:p> 'start' . <urn:n60> <urn:p> 'end' .\n");
    for i in 0..60 {
        for (from, to) in [("n", "n"), ("n", "m"), ("m", "n"), ("m", "m")] {
            writeln!(data, "<urn:{from}{i}> {REST} <urn:{to}{}> .", i + 1).unwrap();
        }
    }
    writeln!(data, "<urn:n60> {FIRST} 'x' .").unwrap();
    live.load(&data)?;
    let deleted = live.delete(["<urn:n60>", FIRST, "*"])?;
    check_eq("elements deleted after many routes", &1, &deleted)
}

/// Words of Cypher and names that it only reads with quotes.
fn variables_can_have_any_name(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 'x' ; <urn:q> <urn:a> .")?;
    let words =
        "all and any as asc ascending assert by call case constraint contains count create \
         csv cypher date delete desc descending detach distinct do drop duration else end ends \
         exists explain extract false fieldterminator filter for foreach from id in index infinity \
         is limit load localtime match merge nan node none not null on optional or order point \
         profile rand reduce relationship remove require return scalar set shortestpath single \
         skip start starts then timestamp to true type union unique unwind using when where with \
         xor yield NULL True 1 12a é 名 _ __ x·y 0f6e9bff733512e2101517e5ce22f677";
    for name in words.split_ascii_whitespace() {
        for (clauses, expected) in [
            ("?v ?w 'x'", "<urn:a>"),
            ("?w <urn:p> ?v", "\"x\""),
            ("<urn:a> ?v 'x'", "<urn:p>"),
            ("BIND(<urn:a> AS ?v)", "<urn:a>"),
            ("BIND('x' AS ?v) FILTER(?v = 'x' && BOUND(?v))", "\"x\""),
            ("VALUES ?v { 'x' }", "\"x\""),
            ("{ ?v <urn:p> 'y' } UNION { ?w <urn:q> ?v }", "<urn:a>"),
            ("?w <urn:q> ?w OPTIONAL { ?w <urn:p> ?v }", "\"x\""),
            (
                "?w <urn:p> ?u { SELECT (MAX(?t) AS ?v) { ?t <urn:q> ?v2 } }",
                "<urn:a>",
            ),
            ("{ SELECT ?v { ?v <urn:q>+ ?v } }", "<urn:a>"),
            (
                "?w <urn:p> 'x' FILTER EXISTS { ?w <urn:q> ?v } BIND(?w AS ?v)",
                "<urn:a>",
            ),
        ] {
            let clauses = format!("{clauses} ").replace("?v ", &format!("?{name} "));
            let clauses = clauses.replace("?v)", &format!("?{name})"));
            live.expect(
                &format!("SELECT DISTINCT ?{name} WHERE {{ {clauses}}} ORDER BY ?{name}"),
                &select(&[name], &[[expected]]),
            )?;
        }
    }
    Ok(())
}

/// A path of length zero from a node that is only in a named graph is no solution, even if the
/// same two nodes are connected in both graphs.
fn only_nodes_of_the_default_graph_are_known(live: &mut Live) -> Outcome {
    live.insert(
        "<urn:out> <urn:p> <urn:in> .
         <urn:self> <urn:p> <urn:self> .
         <urn:both1> <urn:p> <urn:both2> .
         <urn:g> { <urn:both1> <urn:p> <urn:both2> . <urn:named1> <urn:p> <urn:named2> .
                   <urn:named3> <urn:p> <urn:named3> . }
         <urn:h> { <urn:both1> <urn:p> <urn:both2> . <urn:both2> <urn:q> <urn:both1> . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    let known = [
        ["<urn:out>"],
        ["<urn:in>"],
        ["<urn:self>"],
        ["<urn:both1>"],
        ["<urn:both2>"],
    ];
    let given = "SELECT ?s { VALUES ?s { <urn:out> <urn:in> <urn:self> <urn:both1> <urn:both2>
                 <urn:named1> <urn:named2> <urn:named3> <urn:none> } ?s <urn:x>* ?s }";
    live.expect(given, &select(&["s"], &known))?;
    // Here, the start is a node that the pattern before has found.
    let starts = "SELECT ?s { GRAPH <urn:g> { ?s <urn:p> ?o } ?s <urn:x>* ?s }";
    live.expect(starts, &select(&["s"], &[["<urn:both1>"]]))?;
    let ends = "SELECT ?s { GRAPH <urn:g> { ?o <urn:p> ?s } ?s <urn:x>* ?s }";
    live.expect(ends, &select(&["s"], &[["<urn:both2>"]]))?;
    // The loop matches both directions.
    let both = "SELECT ?s { ?t <urn:p>|^<urn:p> ?s . ?s <urn:x>* ?s }";
    let rows = [known.as_slice(), &[["<urn:self>"]]].concat();
    live.expect(both, &select(&["s"], &rows))
}

fn describe_returns_the_statements_of_resources(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:name> 'Ann'@en ; <urn:knows> <urn:b> ; <urn:address> _:home .
         _:home <urn:city> 'Paris' ; <urn:geo> _:geo ; <urn:owner> <urn:b> .
         _:geo <urn:lat> 48 ; <urn:of> _:home .
         <urn:b> <urn:name> 'Bob' ; <urn:address> _:other .
         _:other <urn:city> 'Rome' .
         <urn:c> <urn:knows> <urn:a> .
         <urn:g> { <urn:a> <urn:name> 'other graph' . }",
        &["FORMAT", "trig"],
    )
    .map_err(Failure::in_setup)?;
    let ann = [
        "<urn:a> <urn:address> _:home .",
        "<urn:a> <urn:knows> <urn:b> .",
        "<urn:a> <urn:name> \"Ann\"@en .",
        "_:home <urn:city> \"Paris\" .",
        "_:home <urn:geo> _:geo .",
        "_:geo <urn:lat> \"48\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
        "_:geo <urn:of> _:home .",
        "_:home <urn:owner> <urn:b> .",
    ];
    let bob = [
        "<urn:b> <urn:address> _:other .",
        "<urn:b> <urn:name> \"Bob\" .",
        "_:other <urn:city> \"Rome\" .",
    ];
    let both: Vec<_> = ann.into_iter().chain(bob).collect();
    // Blank nodes can have other labels, but must connect the same statements.
    let statements = |turtle: &str| {
        let triples = turtle_triples(turtle)?;
        let rows: Vec<_> = triples
            .iter()
            .map(|triple| {
                [
                    triple.subject.to_string(),
                    triple.predicate.to_string(),
                    triple.object.to_string(),
                ]
            })
            .collect();
        Ok(select(&["s", "p", "o"], &rows))
    };
    // Each solution has both resources, but the choice between them is random.
    let random = "DESCRIBE ?x ?y { BIND(IF(RAND() < 0.5, <urn:a>, <urn:b>) AS ?x)
                  BIND(IF(?x = <urn:a>, <urn:b>, <urn:a>) AS ?y) }";
    let name = "a".repeat(32);
    let named = format!("DESCRIBE ?{name} {{ BIND(<urn:a> AS ?{name}) }}");
    let named_without_solution = format!("{named} LIMIT 0");
    for (query, expected) in [
        ("DESCRIBE <urn:a>", &ann[..]),
        ("DESCRIBE * {}", &[]),
        (&named, &ann),
        (&named_without_solution, &[]),
        (
            "DESCRIBE ?x ?y { <urn:a> <urn:knows> ?x OPTIONAL { ?x <urn:knows> ?y } }",
            &bob,
        ),
        (
            "DESCRIBE ?x ?y ?z { ?x <urn:knows> <urn:b> BIND(<urn:b> AS ?y) }",
            &both,
        ),
        ("DESCRIBE <urn:a> <urn:b> <urn:a>", &both),
        ("DESCRIBE <urn:missing>", &[]),
        ("DESCRIBE ?x { ?x <urn:name> 'Bob' }", &bob),
        ("DESCRIBE ?x <urn:b> { ?x <urn:knows> <urn:b> }", &both),
        (
            "DESCRIBE * { ?x <urn:knows> <urn:b> . ?x <urn:knows> ?y }",
            &both,
        ),
        (
            "DESCRIBE ?x { ?x <urn:name> ?n } ORDER BY DESC(?n) LIMIT 1",
            &bob,
        ),
        ("DESCRIBE ?n { <urn:a> <urn:name> ?n }", &[]),
        (
            "DESCRIBE ?described_object { ?described_object <urn:name> 'Bob' }",
            &bob,
        ),
        (
            "DESCRIBE ?x { VALUES ?x { <urn:b> <urn:missing> UNDEF } }",
            &bob,
        ),
        (
            "DESCRIBE ?x { <urn:b> <urn:address> ?x }",
            &["_:other <urn:city> \"Rome\" ."],
        ),
        (
            "DESCRIBE <urn:a> FROM <urn:g>",
            &["<urn:a> <urn:name> \"other graph\" ."],
        ),
    ]
    .into_iter()
    .chain([(random, &both[..]); 8])
    {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(query);
        let turtle = live.send::<String>(&command)?;
        let actual = statements(&turtle).map_err(Failure::Wrong)?;
        let expected = statements(&expected.join("\n")).map_err(Failure::Broken)?;
        if let Some(text) = diff(&expected, &actual, RowOrder::Any) {
            return Err(Failure::Wrong(format!("{query}\n{text}")));
        }
    }
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(live.graph()).arg("DESCRIBE <urn:c>");
    command.arg(&["FORMAT", "rdf+json"]);
    let json: serde_json::Value = serde_json::from_str(&live.send::<String>(&command)?)
        .map_err(|e| Failure::Wrong(e.to_string()))?;
    check_eq(
        "RDF/JSON of a description",
        &serde_json::json!({ "urn:c": { "urn:knows": [{ "type": "uri", "value": "urn:a" }] } }),
        &json,
    )
}

fn construct_reads_named_graphs(live: &mut Live) -> Outcome {
    load_people_graphs(live)?;
    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT { ?g <urn:says> ?o } WHERE { GRAPH ?g { <urn:a> <urn:knows> ?o } }");
    let turtle = live.send::<String>(&command)?;
    // An RDF graph has no order.
    let mut statements: Vec<_> = turtle.lines().collect();
    statements.sort_unstable();
    check_eq(
        "CONSTRUCT from named graphs",
        &vec![
            "<urn:g1> <urn:says> <urn:b> .",
            "<urn:g2> <urn:says> <urn:c> .",
        ],
        &statements,
    )?;
    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT { ?s <urn:says> ?o } FROM <urn:g2> WHERE { ?s <urn:knows> ?o }");
    check_eq(
        "CONSTRUCT with FROM",
        &"<urn:a> <urn:says> <urn:c> .",
        &live.send::<String>(&command)?.trim(),
    )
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

fn rdfxml_is_read_and_written(live: &mut Live) -> Outcome {
    let data = r#"<?xml version="1.0"?>
<!DOCTYPE rdf:RDF [<!ENTITY xsd "http://www.w3.org/2001/XMLSchema#">]>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://e.org/">
  <e:Person rdf:about="http://e.org/a">
    <e:name xml:lang="en">A &lt; "B"</e:name>
    <e:age rdf:datatype="&xsd;integer">7</e:age>
    <e:knows rdf:resource="http://e.org/b"/>
    <e:note rdf:parseType="Literal">x <e:b z='"'/></e:note>
  </e:Person>
</rdf:RDF>"#;
    let expected = turtle_triples(
        r#"@prefix e: <http://e.org/> .
        @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
        e:a a e:Person ; e:name "A < \"B\""@en ; e:age 7 ; e:knows e:b ;
          e:note "x <e:b xmlns:e=\"http://e.org/\" z=\"&quot;\"></e:b>"^^rdf:XMLLiteral ."#,
    )
    .map_err(Failure::Wrong)?;
    let texts = |triples: &[Triple]| triples.iter().map(ToString::to_string).collect::<Vec<_>>();

    live.create()?;
    let [triples, _, errors] = live.insert(data, &[])?;
    check_eq("detected", &[5, 0], &[triples, errors])?;
    let [triples, _, errors] = live.insert(data, &["FORMAT", "rdfxml"])?;
    check_eq("named", &[5, 0], &[triples, errors])?;
    let [triples, _, errors, ..] = live.bulk_insert("owl", data, 2)?;
    check_eq("file", &[5, 0], &[triples, errors])?;

    let mut query = redis::cmd("RDF.QUERY");
    query
        .arg(live.graph())
        .arg("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }");
    let turtle: String = live.send(&query)?;
    let stored = turtle_triples(&turtle).map_err(Failure::Wrong)?;
    check_eq("stored", &texts(&expected), &texts(&stored))?;
    let xml: String = live.send(query.arg("FORMAT").arg("rdf+xml"))?;
    let mut written: Vec<_> = oxrdfxml::RdfXmlParser::new()
        .for_slice(xml.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| Failure::Wrong(format!("{e}: {xml}")))?;
    written.sort_unstable_by_key(ToString::to_string);
    check_eq("written", &texts(&expected), &texts(&written))?;

    // Entities that use each other could fill the memory.
    let mut bomb = redis::cmd("RDF.INSERT");
    bomb.arg(live.graph()).arg(
        "<?xml version=\"1.0\"?><!DOCTYPE r [<!ENTITY a \"x\"><!ENTITY b \"&a;&a;\">]><r>&b;</r>",
    );
    live.expect_error(&bomb)
}

fn jsonld_is_read_with_configured_contexts(live: &mut Live) -> Outcome {
    live.write_fixture(
        "index.json",
        r#"{"http://e.org/context": "context.jsonld", "http://e.org/up": "../etc/hostname"}"#,
    )?;
    live.write_fixture(
        "context.jsonld",
        r#"{"@context": {"@vocab": "http://e.org/", "knows": {"@type": "@id"}}}"#,
    )?;
    let data = r#"{"@context": "http://e.org/context", "@id": "http://e.org/g",
        "name": {"@value": "A", "@language": "en"},
        "@graph": [{"@id": "http://e.org/a", "@type": "Person", "age": 7,
                    "knows": "http://e.org/b"}]}"#;

    live.create()?;
    let [triples, _, errors] = live.insert(data, &[])?;
    check_eq("detected", &[4, 0], &[triples, errors])?;
    let [triples, _, errors] = live.insert(data, &["FORMAT", "jsonld"])?;
    check_eq("named", &[4, 0], &[triples, errors])?;
    let [triples, _, errors, ..] = live.bulk_insert("jsonld", data, 2)?;
    check_eq("file", &[4, 0], &[triples, errors])?;

    for pattern in [
        "e:g e:name 'A'@en",
        "GRAPH e:g { e:a a e:Person ; e:age 7 ; e:knows e:b }",
    ] {
        let query = format!("PREFIX e: <http://e.org/> ASK {{ {pattern} }}");
        live.expect(&query, &ask(true))?;
    }

    // The server neither fetches contexts that are not allowed nor reads files outside the directory.
    for context in ["http://e.org/other", "http://e.org/up"] {
        let mut insert = redis::cmd("RDF.INSERT");
        insert.arg(live.graph()).arg(format!(
            r#"{{"@context": "{context}", "@id": "urn:s", "urn:p": 1}}"#
        ));
        live.expect_error(&insert)?;
    }
    // Turtle can also start with `[`.
    let [triples, _, errors] = live.insert("[] <urn:p> 1 .", &[])?;
    check_eq("Turtle", &[1, 0], &[triples, errors])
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

fn insert_stores_repeated_statements_once(live: &mut Live) -> Outcome {
    for (subject, options) in [("a", &[][..]), ("b", &["ATOMIC"])] {
        let data = format!("<urn:{subject}> <urn:p> <urn:o>, _:o, 'o' ; a <urn:T> .\n");
        live.insert(&data.repeat(3), options)
            .map_err(Failure::in_setup)?;
        live.expect(
            &format!("SELECT ?p (COUNT(*) AS ?n) {{ <urn:{subject}> ?p ?o }} GROUP BY ?p"),
            &select(
                &["p", "n"],
                &[
                    ["<urn:p>", "3"],
                    ["<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>", "1"],
                ],
            ),
        )?;
    }
    Ok(())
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

fn load_trig(live: &mut Live, data: &str) -> Outcome {
    live.create()?;
    live.insert(data, &["FORMAT", "trig"])
        .map(drop)
        .map_err(Failure::in_setup)
}

const TWO_GRAPHS: &str =
    "<urn:g> { <urn:a> <urn:p> <urn:b> . } <urn:h> { <urn:h> <urn:p> <urn:c> . }
    <urn:g> <urn:source> <urn:x> . <urn:z> <urn:source> <urn:y> .";

fn graph_enumeration_in_optional_and_exists(live: &mut Live) -> Outcome {
    load_trig(live, TWO_GRAPHS)?;
    live.expect(
        "SELECT ?s ?g WHERE { ?s <urn:source> <urn:x> OPTIONAL { GRAPH ?g { } } }",
        &select(
            &["s", "g"],
            &[["<urn:g>", "<urn:g>"], ["<urn:g>", "<urn:h>"]],
        ),
    )?;
    live.expect(
        "SELECT ?g WHERE { ?g <urn:source> ?x FILTER EXISTS { GRAPH ?g { } } }",
        &select(&["g"], &[["<urn:g>"]]),
    )
}

fn graph_variable_joins_path_endpoints(live: &mut Live) -> Outcome {
    load_trig(live, TWO_GRAPHS)?;
    live.expect(
        "SELECT ?g ?o WHERE { GRAPH ?g { ?g <urn:p>+ ?o } }",
        &select(&["g", "o"], &[["<urn:h>", "<urn:c>"]]),
    )
}

fn graph_variable_joins_values_inside_the_clause(live: &mut Live) -> Outcome {
    load_trig(live, TWO_GRAPHS)?;
    let query = |values: &str| {
        format!("SELECT ?g WHERE {{ GRAPH ?g {{ ?s <urn:p> ?o VALUES ?g {{ {values} }} }} }}")
    };
    live.expect(&query(""), &select::<[&str; 1], _>(&["g"], &[]))?;
    live.expect(
        &query("<urn:h> <urn:h> <urn:none>"),
        &select(&["g"], &[["<urn:h>"], ["<urn:h>"]]),
    )
}

fn graph_variable_survives_an_unmatched_optional(live: &mut Live) -> Outcome {
    load_trig(live, TWO_GRAPHS)?;
    live.expect(
        "SELECT ?g ?x WHERE { ?g <urn:source> ?s OPTIONAL { GRAPH ?g { ?x <urn:p> ?y } } }",
        &select(&["g", "x"], &[["<urn:g>", "<urn:a>"], ["<urn:z>", ""]]),
    )
}

fn graph_variable_is_unbound_inside_the_clause(live: &mut Live) -> Outcome {
    load_trig(live, TWO_GRAPHS)?;
    live.expect(
        "SELECT ?g WHERE { GRAPH ?g { ?s <urn:p> ?o FILTER(!BOUND(?g)) } }",
        &select(&["g"], &[["<urn:g>"], ["<urn:h>"]]),
    )?;
    live.expect("ASK { GRAPH ?g { FILTER(BOUND(?g)) } }", &ask(false))
}

fn blank_graph_names_are_the_same_term_as_blank_nodes(live: &mut Live) -> Outcome {
    load_trig(
        live,
        "_:g { <urn:a> <urn:p> <urn:b> . } _:g <urn:source> <urn:x> .",
    )?;
    live.expect(
        "SELECT DISTINCT ?g WHERE { { GRAPH ?g { ?s <urn:p> ?o } } UNION { ?g <urn:source> ?x } }",
        &select(&["g"], &[["_:g"]]),
    )
}

fn properties_named_like_literal_fields_do_not_make_a_literal(live: &mut Live) -> Outcome {
    let other = "http://www.w3.org/2001/XMLSchema#";
    live.load(&format!(
        "@prefix e: <http://e.org/> . e:s e:p e:n , 'v' . \
         e:n e:value 'v' ; e:language 'en' ; e:datatype '{other}string' . \
         e:s e:q e:t , '2020-01-01T00:00:00Z'^^<{other}dateTime> . \
         e:t e:value '2020-01-01T00:00:00Z' ; e:datatype '{other}dateTime' ."
    ))?;
    let node = "<http://e.org/n>";
    for (expression, expected) in [
        ("ISLITERAL(?n)", Some("false")),
        ("ISIRI(?n)", Some("true")),
        ("?n = 'v'", Some("false")),
        ("?n != 'v'", Some("true")),
        ("?n IN ('v')", Some("false")),
        ("?n = ?v", Some("false")),
        ("SAMETERM(?n, ?v)", Some("false")),
        ("STR(?n) = 'http://e.org/n'", Some("true")),
        ("LANG(?n) = 'en'", None),
        ("DATATYPE(?n) = <urn:x>", None),
        ("STRLEN(?n) = 1", None),
        ("?n < 'w'", None),
        ("IF(?n, true, false)", None),
        ("?t = ?d", Some("false")),
        ("?t < ?d", None),
        ("YEAR(?t) = 2020", None),
        ("<http://www.w3.org/2001/XMLSchema#boolean>(?n)", None),
        ("<http://www.w3.org/2001/XMLSchema#dateTime>(?t) = ?d", None),
    ] {
        let expected = expected.map_or_else(String::new, |value| {
            format!("\"{value}\"^^<{other}boolean>")
        });
        live.expect(
            &format!(
                "SELECT ?n ({expression} AS ?r) {{
                    ?s <http://e.org/p> ?n , ?v FILTER(?n = {node} && ISLITERAL(?v))
                    ?s <http://e.org/q> ?t , ?d FILTER(!ISLITERAL(?t) && ISLITERAL(?d)) }}"
            ),
            &select(&["n", "r"], &[[node, expected.as_str()]]),
        )?;
    }
    Ok(())
}

fn booleans_are_read_in_any_case(live: &mut Live) -> Outcome {
    live.create()?;
    let boolean = |value: &str| format!("\"{value}\"^^<http://www.w3.org/2001/XMLSchema#boolean>");
    let (yes, no) = (boolean("true"), boolean("false"));
    live.expect(
        "SELECT (TRUE AS ?a) (fAlSe AS ?b) (\"TRUE \\u00e9\" AS ?c) (<urn:TRUE> AS ?d)
                (COALESCE(TRUE-1, FALSE) AS ?e) {}",
        &select(
            &["a", "b", "c", "d", "e"],
            &[[
                yes.as_str(),
                no.as_str(),
                "\"TRUE \u{e9}\"",
                "<urn:TRUE>",
                no.as_str(),
            ]],
        ),
    )
}

fn reified_statements_are_queried_and_exported(live: &mut Live) -> Outcome {
    const PREFIXES: &str = "PREFIX : <http://example.org/>\n\
        PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";
    // The second statement is described, but not stated.
    let data = format!(
        "{PREFIXES}
        :alice :knows :bob .
        _:s a rdf:Statement ; rdf:subject :alice ; rdf:predicate :knows ; rdf:object :bob ;
            :certainty 0.9 .
        _:t a rdf:Statement ; rdf:subject :alice ; rdf:predicate :age ; rdf:object 42 ;
            :source :web ."
    );
    live.load(&data)?;
    let of_stated = "SELECT ?p ?c {
        ?s ?p ?o . ?x rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o ; :certainty ?c }";
    let decimal = "\"0.9\"^^<http://www.w3.org/2001/XMLSchema#decimal>";
    live.expect(
        &format!("{PREFIXES}{of_stated}"),
        &select(&["p", "c"], &[["<http://example.org/knows>", decimal]]),
    )?;
    live.expect(
        &format!("{PREFIXES}ASK {{ :alice :age ?age }}"),
        &ask(false),
    )?;

    let export: String = live.send(
        redis::cmd("RDF.QUERY")
            .arg(live.graph())
            .arg("CONSTRUCT { ?s ?p ?o } { ?s ?p ?o }"),
    )?;
    let canonical = |turtle: &str| -> Result<_, Failure> {
        let mut graph: oxrdf::Graph = turtle_triples(turtle)
            .map_err(Failure::Wrong)?
            .into_iter()
            .collect();
        graph.canonicalize(oxrdf::graph::CanonicalizationAlgorithm::Unstable);
        Ok(graph)
    };
    check_eq("export", &canonical(&data)?, &canonical(&export)?)
}
