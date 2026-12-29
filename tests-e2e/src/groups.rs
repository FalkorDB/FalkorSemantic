//! Queries that evaluate a pattern as a whole: aggregates, `GROUP BY`, `HAVING`,
//! subqueries and `UNION` inside another pattern.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select, turtle_triples};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    count_counts_solutions_and_bound_values,
    sum_and_avg_promote_numeric_types,
    integer_sums_are_exact,
    aggregates_of_no_solutions,
    aggregates_of_values_with_an_error,
    distinct_aggregates_compare_terms,
    min_and_max_keep_the_term,
    group_concat_joins_text,
    group_by_expressions_and_unbound_keys,
    having_filters_groups,
    aggregates_sort_and_page_the_result,
    subquery_hides_its_other_variables,
    subquery_applies_its_own_modifiers,
    subquery_joins_with_the_outer_pattern,
    nested_union_joins_with_the_outer_pattern,
    nested_union_inside_other_clauses,
    construct_and_ask_use_groups,
    identical_invalid_numbers_are_equal,
    isolated_patterns_with_several_statements,
    later_patterns_start_at_the_keys_of_groups,
    random_values_of_joined_groups_stay_the_same,
    isolated_patterns_reuse_variable_names,
    integer_sums_at_the_64_bit_limits,
    min_and_max_evaluate_their_argument_once,
    variables_can_have_generated_names,
    groups_and_unions_inside_a_graph_clause,
];

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

const SALES: &str = r#"
    <urn:a> <urn:in> <urn:x> ; <urn:price> 10 ; <urn:tag> "red" .
    <urn:b> <urn:in> <urn:x> ; <urn:price> 20 .
    <urn:c> <urn:in> <urn:y> ; <urn:price> 5 ; <urn:tag> "red" .
"#;

fn typed(value: &str, datatype: &str) -> String {
    format!("\"{value}\"^^<{XSD}{datatype}>")
}

fn int(value: i64) -> String {
    typed(&value.to_string(), "integer")
}

/// Check the single solution of `SELECT <projection> WHERE { <pattern> }`.
fn expect_one(live: &mut Live, projection: &str, pattern: &str, expected: &[&str]) -> Outcome {
    let names: Vec<_> = ["a", "b", "c", "d"][..expected.len()].to_vec();
    live.expect(
        &format!("SELECT {projection} WHERE {{ {pattern} }}"),
        &select(&names, &[expected]),
    )
}

fn count_counts_solutions_and_bound_values(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    expect_one(
        live,
        "(COUNT(*) AS ?a) (COUNT(?t) AS ?b) (COUNT(DISTINCT ?t) AS ?c) (COUNT(DISTINCT *) AS ?d)",
        "?s <urn:price> ?p OPTIONAL { ?s <urn:tag> ?t }",
        &[&int(3), &int(2), &int(1), &int(3)],
    )?;
    live.expect(
        "SELECT ?g (COUNT(?s) AS ?n) WHERE { ?s <urn:in> ?g } GROUP BY ?g",
        &select(&["g", "n"], &[["<urn:x>", &int(2)], ["<urn:y>", &int(1)]]),
    )
}

fn sum_and_avg_promote_numeric_types(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    expect_one(
        live,
        "(SUM(?p) AS ?a) (AVG(?p) AS ?b)",
        "?s <urn:in> <urn:x> ; <urn:price> ?p",
        &[&int(30), &typed("15", "decimal")],
    )?;
    expect_one(
        live,
        "(SUM(?v) AS ?a) (AVG(?v) AS ?b)",
        "VALUES ?v { 1 2.5 }",
        &[&typed("3.5", "decimal"), &typed("1.75", "decimal")],
    )?;
    live.expect(
        "SELECT (DATATYPE(SUM(?v)) AS ?a) (DATATYPE(AVG(?v)) AS ?b) (SUM(?v) = 3 AS ?c)
         WHERE { VALUES ?v { 1 2.0e0 } }",
        &select(
            &["a", "b", "c"],
            &[[
                format!("<{XSD}double>"),
                format!("<{XSD}double>"),
                typed("true", "boolean"),
            ]],
        ),
    )
}

fn integer_sums_are_exact(live: &mut Live) -> Outcome {
    live.create()?;
    for distinct in ["", "DISTINCT "] {
        expect_one(
            live,
            &format!("(SUM({distinct}?v) AS ?a)"),
            "VALUES ?v { 9007199254740993 2 -4294967297 }",
            &[&int(9_007_194_959_773_698)],
        )?;
    }
    Ok(())
}

fn aggregates_of_no_solutions(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    let none = "?s <urn:none> ?v";
    expect_one(
        live,
        "(COUNT(*) AS ?a) (COUNT(?v) AS ?b) (SUM(?v) AS ?c) (AVG(?v) AS ?d)",
        none,
        &[&int(0), &int(0), &int(0), &int(0)],
    )?;
    expect_one(
        live,
        "(SUM(DISTINCT ?v) AS ?a) (AVG(DISTINCT ?v) AS ?b) (GROUP_CONCAT(?v) AS ?c)",
        none,
        &[&int(0), &int(0), "\"\""],
    )?;
    expect_one(
        live,
        "(MIN(?v) AS ?a) (MAX(?v) AS ?b) (SAMPLE(?v) AS ?c)",
        none,
        &["", "", ""],
    )?;
    live.expect(
        "SELECT ?s (COUNT(*) AS ?n) WHERE { ?s <urn:none> ?v } GROUP BY ?s",
        &select::<[&str; 2], &str>(&["s", "n"], &[]),
    )
}

fn aggregates_of_values_with_an_error(live: &mut Live) -> Outcome {
    live.create()?;
    let unbound = "VALUES ?v { 1 UNDEF }";
    for distinct in ["", "DISTINCT "] {
        expect_one(
            live,
            &format!("(SUM({distinct}?v) AS ?a) (AVG({distinct}?v) AS ?b)"),
            unbound,
            &["", ""],
        )?;
        expect_one(
            live,
            &format!("(SUM({distinct}?v) AS ?a) (AVG({distinct}?v) AS ?b)"),
            "VALUES ?v { 1 \"x\" }",
            &["", ""],
        )?;
    }
    expect_one(
        live,
        "(COUNT(?v) AS ?a) (SAMPLE(?v) AS ?b) (GROUP_CONCAT(?v) AS ?c)",
        unbound,
        &[&int(1), &int(1), ""],
    )
}

fn distinct_aggregates_compare_terms(live: &mut Live) -> Outcome {
    live.create()?;
    expect_one(
        live,
        "(COUNT(DISTINCT ?v) AS ?a) (SUM(DISTINCT ?v) AS ?b) (AVG(DISTINCT ?v) AS ?c)",
        "VALUES ?v { 1 1 3 }",
        &[&int(2), &int(4), &typed("2", "decimal")],
    )?;
    expect_one(
        live,
        "(COUNT(DISTINCT ?v) AS ?a)",
        "VALUES ?v { \"x\" \"x\"@en <urn:x> \"x\" }",
        &[&int(3)],
    )
}

fn min_and_max_keep_the_term(live: &mut Live) -> Outcome {
    live.create()?;
    expect_one(
        live,
        "(MIN(?v) AS ?a) (MAX(?v) AS ?b)",
        "VALUES ?v { 10 9 2.5 }",
        &[&typed("2.5", "decimal"), &int(10)],
    )?;
    expect_one(
        live,
        "(MIN(?v) AS ?a) (MAX(?v) AS ?b)",
        "VALUES ?v { \"b\" \"a\" \"c\" }",
        &["\"a\"", "\"c\""],
    )
}

fn group_concat_joins_text(live: &mut Live) -> Outcome {
    live.create()?;
    expect_one(
        live,
        "(GROUP_CONCAT(?v) AS ?a) (GROUP_CONCAT(?v; SEPARATOR=\"', \\\\\") AS ?b)
         (GROUP_CONCAT(DISTINCT ?v; SEPARATOR=\"-\") AS ?c)",
        "VALUES ?v { \"x\" \"x\" }",
        &["\"x x\"", "\"x', \\\\x\"", "\"x\""],
    )?;
    expect_one(
        live,
        "(GROUP_CONCAT(DISTINCT ?v) AS ?a)",
        "VALUES ?v { \"x\" \"x\"@en \"x\"@fr \"x\" }",
        &["\"x x x\""],
    )
}

fn group_by_expressions_and_unbound_keys(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    live.expect(
        "SELECT ?big (SUM(?p) AS ?n) WHERE { ?s <urn:price> ?p } GROUP BY (?p >= 10 AS ?big)",
        &select(
            &["big", "n"],
            &[
                [typed("true", "boolean"), int(30)],
                [typed("false", "boolean"), int(5)],
            ],
        ),
    )?;
    live.expect(
        "SELECT ?t (COUNT(*) AS ?n) (SUM(?p) + 1 AS ?m)
         WHERE { ?s <urn:price> ?p OPTIONAL { ?s <urn:tag> ?t } } GROUP BY ?t",
        &select(
            &["t", "n", "m"],
            &[["\"red\"", &int(2), &int(16)], ["", &int(1), &int(21)]],
        ),
    )
}

fn having_filters_groups(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    live.expect(
        "SELECT ?g WHERE { ?s <urn:in> ?g ; <urn:price> ?p } GROUP BY ?g HAVING (SUM(?p) > 5)",
        &select(&["g"], &[["<urn:x>"]]),
    )?;
    live.expect(
        "SELECT ?g WHERE { ?s <urn:in> ?g } GROUP BY ?g HAVING (COUNT(*) = 1)",
        &select(&["g"], &[["<urn:y>"]]),
    )
}

fn aggregates_sort_and_page_the_result(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    live.expect(
        "SELECT ?g (SUM(?p) AS ?n) WHERE { ?s <urn:in> ?g ; <urn:price> ?p }
         GROUP BY ?g ORDER BY DESC(?n) LIMIT 1",
        &select(&["g", "n"], &[["<urn:x>", &int(30)]]),
    )?;
    live.expect(
        "SELECT ?g WHERE { ?s <urn:in> ?g ; <urn:price> ?p }
         GROUP BY ?g ORDER BY SUM(?p) OFFSET 1",
        &select(&["g"], &[["<urn:x>"]]),
    )
}

fn subquery_hides_its_other_variables(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    // `?p` inside the subquery is another variable than the one outside.
    live.expect(
        "SELECT ?s ?p WHERE { ?s <urn:price> ?p { SELECT ?s WHERE { ?s <urn:in> ?p } } }",
        &select(
            &["s", "p"],
            &[
                ["<urn:a>", &int(10)],
                ["<urn:b>", &int(20)],
                ["<urn:c>", &int(5)],
            ],
        ),
    )?;
    live.expect(
        "SELECT ?p WHERE { BIND(1 AS ?x) { SELECT ?p WHERE { ?s <urn:price> ?p FILTER(BOUND(?x)) } } }",
        &select::<[&str; 1], &str>(&["p"], &[]),
    )
}

fn subquery_applies_its_own_modifiers(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    live.expect(
        "SELECT ?s ?t WHERE {
             { SELECT ?s WHERE { ?s <urn:price> ?p } ORDER BY DESC(?p) LIMIT 2 }
             OPTIONAL { ?s <urn:tag> ?t } }",
        &select(&["s", "t"], &[["<urn:b>", ""], ["<urn:a>", "\"red\""]]),
    )?;
    live.expect(
        "SELECT ?t ?g WHERE { ?g <urn:in> <urn:y> { SELECT DISTINCT ?t WHERE { ?s <urn:tag> ?t } } }",
        &select(&["t", "g"], &[["\"red\"", "<urn:c>"]]),
    )?;
    live.expect(
        "SELECT ?t WHERE { { SELECT DISTINCT ?t WHERE { ?s <urn:price> ?p OPTIONAL { ?s <urn:tag> ?t } }
             ORDER BY ?p LIMIT 1 } }",
        &select(&["t"], &[["\"red\""]]),
    )
}

fn subquery_joins_with_the_outer_pattern(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    live.expect(
        "SELECT ?s WHERE { ?s <urn:in> ?g ; <urn:price> ?p
             { SELECT ?g (MAX(?q) AS ?p) WHERE { ?r <urn:in> ?g ; <urn:price> ?q } GROUP BY ?g } }",
        &select(&["s"], &[["<urn:b>"], ["<urn:c>"]]),
    )?;
    live.expect(
        "SELECT (MAX(?n) AS ?m) WHERE {
             { SELECT ?g (COUNT(*) AS ?n) WHERE { ?s <urn:in> ?g } GROUP BY ?g } }",
        &select(&["m"], &[[int(2)]]),
    )
}

fn nested_union_joins_with_the_outer_pattern(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    live.expect(
        "SELECT ?s ?v WHERE { ?s <urn:in> <urn:x> { ?s <urn:price> ?v } UNION { ?s <urn:tag> ?v } }",
        &select(
            &["s", "v"],
            &[
                ["<urn:a>", &int(10)],
                ["<urn:b>", &int(20)],
                ["<urn:a>", "\"red\""],
            ],
        ),
    )?;
    // A variable of one branch only joins as unbound in the other.
    live.expect(
        "SELECT ?t ?s WHERE { { ?x <urn:in> <urn:y> } UNION { ?s <urn:in> <urn:y> } ?s <urn:tag> ?t }",
        &select(
            &["t", "s"],
            &[
                ["\"red\"", "<urn:a>"],
                ["\"red\"", "<urn:c>"],
                ["\"red\"", "<urn:c>"],
            ],
        ),
    )
}

fn nested_union_inside_other_clauses(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    let union = "{ ?s <urn:tag> \"red\" } UNION { ?s <urn:price> 5 }";
    live.expect(
        &format!("SELECT ?s WHERE {{ ?s <urn:in> ?g MINUS {{ {union} }} }}"),
        &select(&["s"], &[["<urn:b>"]]),
    )?;
    live.expect(
        &format!("SELECT ?s WHERE {{ ?s <urn:in> ?g FILTER EXISTS {{ {union} }} }}"),
        &select(&["s"], &[["<urn:a>"], ["<urn:c>"]]),
    )?;
    live.expect(
        "SELECT ?s ?v WHERE { ?s <urn:in> ?g
             OPTIONAL { { ?s <urn:tag> ?v } UNION { ?s <urn:none> ?v } } }",
        &select(
            &["s", "v"],
            &[
                ["<urn:a>", "\"red\""],
                ["<urn:b>", ""],
                ["<urn:c>", "\"red\""],
            ],
        ),
    )
}

fn construct_and_ask_use_groups(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(live.graph()).arg(
        "CONSTRUCT { ?g <urn:total> ?n } WHERE {
             { SELECT ?g (SUM(?p) AS ?n) WHERE { ?s <urn:in> ?g ; <urn:price> ?p } GROUP BY ?g } }
         ORDER BY ?g",
    );
    let expected = format!(
        "<urn:x> <urn:total> {} . <urn:y> <urn:total> {} .",
        int(30),
        int(5)
    );
    let actual = live.send::<String>(&command)?;
    check_eq(
        "constructed totals",
        &turtle_triples(&expected),
        &turtle_triples(&actual),
    )?;
    live.expect(
        "ASK { { SELECT ?g WHERE { ?s <urn:in> ?g } GROUP BY ?g HAVING (COUNT(*) > 1) } }",
        &ask(true),
    )?;
    live.expect(
        "ASK { { SELECT ?g WHERE { ?s <urn:in> ?g } GROUP BY ?g HAVING (COUNT(*) > 2) } }",
        &ask(false),
    )
}

fn identical_invalid_numbers_are_equal(live: &mut Live) -> Outcome {
    live.create()?;
    let bad = typed("bad", "integer");
    let other = typed("worse", "integer");
    live.expect(&format!("ASK {{ FILTER({bad} = {bad}) }}"), &ask(true))?;
    live.expect(&format!("ASK {{ FILTER({bad} != {bad}) }}"), &ask(false))?;
    live.expect(
        &format!("SELECT ?x WHERE {{ BIND({bad} = {other} AS ?x) }}"),
        &select(&["x"], &[[""]]),
    )
}

/// Another order of the join would make a value for each solution of `VALUES`.
fn random_values_of_joined_groups_stay_the_same(live: &mut Live) -> Outcome {
    live.create()?;
    live.expect(
        "SELECT (COUNT(DISTINCT ?id) AS ?n) (COUNT(*) AS ?all) {
             { BIND(UUID() AS ?id) } { SELECT ?x { VALUES ?x { 0 } } } VALUES ?y { 1 2 } }",
        &select(&["n", "all"], &[[int(1), int(2)]]),
    )
}

/// Patterns after a group find its keys by the ids of their nodes.
fn later_patterns_start_at_the_keys_of_groups(live: &mut Live) -> Outcome {
    live.load(
        "<urn:a> <urn:p> <urn:x>, 1, 'n'@en, _:b . <urn:b> <urn:p> <urn:x>, 1 . <urn:c> <urn:p> 01 .
         <urn:x> <urn:q> <urn:y> . _:b <urn:q> <urn:z> .
         <urn:d> <urn:r> 1 . <urn:e> <urn:r> 'n'@en . <urn:f> <urn:r> 'n' .",
    )?;
    let keys = "{ SELECT ?k (COUNT(?s) AS ?n) { ?s <urn:p> ?k } GROUP BY ?k }";
    live.expect(
        &format!("SELECT ?n ?o {{ {keys} ?k <urn:q> ?o }}"),
        &select(&["n", "o"], &[[&*int(2), "<urn:y>"], [&*int(1), "<urn:z>"]]),
    )?;
    live.expect(
        &format!("SELECT ?t ?n {{ {keys} ?t <urn:r> ?k }}"),
        &select(&["t", "n"], &[["<urn:d>", &*int(2)], ["<urn:e>", &*int(1)]]),
    )?;
    // The groups of 1, 01 and "n"@en have no such statement.
    let without = |filter: &str| format!("SELECT (COUNT(*) AS ?c) {{ {keys} {filter} }}");
    for filter in [
        "FILTER NOT EXISTS { ?k <urn:q> ?o }",
        "MINUS { ?k <urn:q> ?o }",
        "OPTIONAL { ?k <urn:q> ?o } FILTER(!BOUND(?o))",
    ] {
        live.expect(&without(filter), &select(&["c"], &[[int(3)]]))?;
    }
    // An unbound key matches every subject.
    live.expect(
        "SELECT ?n ?o { { SELECT ?k (COUNT(*) AS ?n) { ?s <urn:r> ?v OPTIONAL { ?s <urn:none> ?k } }
             GROUP BY ?k } ?k <urn:q> ?o }",
        &select(&["n", "o"], &[[&*int(3), "<urn:y>"], [&*int(3), "<urn:z>"]]),
    )?;
    // The key goes through a slice, or through a second group.
    let sliced = "SELECT ?k { SELECT ?k (COUNT(*) AS ?n) { ?s <urn:p> ?k } GROUP BY ?k }
         ORDER BY DESC(?n) DESC(isIRI(?k)) LIMIT 1";
    let grouped = "SELECT ?k (SUM(?n) AS ?m) {
         { SELECT ?k ?s (COUNT(*) AS ?n) { ?s <urn:p> ?k } GROUP BY ?k ?s } } GROUP BY ?k";
    for keys in [sliced, grouped] {
        live.expect(
            &format!("SELECT ?k {{ {{ {keys} }} FILTER EXISTS {{ ?k <urn:q> <urn:y> }} }}"),
            &select(&["k"], &[["<urn:x>"]]),
        )?;
    }
    Ok(())
}

/// `FalkorDB` 6.2.0 reads the wrong variables in a subquery that imports only some of
/// the outer ones, from the second statement on.
fn isolated_patterns_with_several_statements(live: &mut Live) -> Outcome {
    live.load(
        "<urn:a> <urn:p> 1 ; <urn:q> 2 . <urn:b> <urn:q> 1 ; <urn:p> <urn:a> .
         <urn:c> <urn:p> <urn:d> .",
    )?;
    live.expect(
        "SELECT ?w WHERE { OPTIONAL { ?w <urn:p> <urn:a> } MINUS { ?y <urn:q> ?z . ?w <urn:p> ?y } }",
        &select::<[&str; 1], &str>(&["w"], &[]),
    )?;
    live.expect(
        "SELECT ?x ?z WHERE { OPTIONAL { ?x <urn:p> <urn:d>
             { ?z <urn:q> ?v MINUS { ?y <urn:p> ?u . ?z <urn:p> ?y } } } }",
        &select(&["x", "z"], &[["<urn:c>", "<urn:a>"]]),
    )
}

fn isolated_patterns_reuse_variable_names(live: &mut Live) -> Outcome {
    live.load(SALES)?;
    for value in ["<urn:a>", "?a"] {
        live.expect(
            &format!(
                "SELECT ?s ?p ?n WHERE {{ VALUES ?a {{ <urn:a> }} BIND({value} AS ?s) ?s <urn:price> ?p
                     {{ SELECT ?s (COUNT(*) AS ?n) WHERE {{ ?s <urn:in> ?p }} GROUP BY ?s }} }}"
            ),
            &select(&["s", "p", "n"], &[["<urn:a>", &int(10), &int(1)]]),
        )?;
    }
    live.expect(
        "SELECT ?s ?p WHERE { BIND(<urn:a> AS ?s) OPTIONAL { OPTIONAL { ?s <urn:price> ?p } } }",
        &select(&["s", "p"], &[["<urn:a>", &int(10)]]),
    )
}

fn integer_sums_at_the_64_bit_limits(live: &mut Live) -> Outcome {
    live.create()?;
    let (max, min) = (i64::MAX, i64::MIN);
    for (values, sum) in [
        (format!("{max}"), int(max)),
        (format!("{min}"), int(min)),
        (format!("{} 1", max - 1), int(max)),
        (format!("{} -1", min + 1), int(min)),
        // The first two do not fit, but the sum does.
        (format!("{max} 5 -7"), int(max - 2)),
        (format!("{min} -5 7"), int(min + 2)),
        (format!("{max} {min}"), int(-1)),
        // Not representable, so an error.
        (format!("{max} 1"), String::new()),
        (format!("{min} -1"), String::new()),
    ] {
        for distinct in ["", "DISTINCT "] {
            expect_one(
                live,
                &format!("(SUM({distinct}?v) AS ?a)"),
                &format!("VALUES ?v {{ {values} }}"),
                &[&sum],
            )?;
        }
    }
    Ok(())
}

fn min_and_max_evaluate_their_argument_once(live: &mut Live) -> Outcome {
    live.create()?;
    // With 60 draws, the least is above and the greatest below one half with p < 1e-17.
    let numbers: Vec<_> = (0..60).map(|n| n.to_string()).collect();
    expect_one(
        live,
        "(MIN(RAND()) < 0.5 AS ?a) (MAX(RAND()) > 0.5 AS ?b)",
        &format!("VALUES ?v {{ {} }}", numbers.join(" ")),
        &[&typed("true", "boolean"), &typed("true", "boolean")],
    )
}

fn variables_can_have_generated_names(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> <urn:b> . <urn:c> <urn:q> 1 .")?;
    for prefix in ["n", "r", "l", "b"] {
        for number in 0..4 {
            let name = format!("{prefix}_{number}");
            live.expect(
                &format!("SELECT ?a ?{name} WHERE {{ ?a <urn:p> <urn:b> . ?{name} <urn:q> 1 }}"),
                &select(&["a", &name], &[["<urn:a>", "<urn:c>"]]),
            )?;
        }
    }
    Ok(())
}

fn groups_and_unions_inside_a_graph_clause(live: &mut Live) -> Outcome {
    live.create()?;
    live.insert(
        "<urn:a> <urn:p> 100 .
         <urn:g> { <urn:a> <urn:p> 1 , 2 ; <urn:q> 3 }
         <urn:h> { <urn:a> <urn:p> 4 . <urn:b> <urn:q> 5 }",
        &["FORMAT", "trig"],
    )?;
    let total = "{ SELECT ?s (SUM(?v) AS ?n) WHERE { ?s <urn:p> ?v } GROUP BY ?s }";
    live.expect(
        &format!("SELECT ?n WHERE {{ GRAPH <urn:g> {{ ?s <urn:q> ?q {total} }} }}"),
        &select(&["n"], &[[int(3)]]),
    )?;
    live.expect(
        &format!("SELECT ?g ?n WHERE {{ GRAPH ?g {{ ?x <urn:q> ?q {total} }} }}"),
        &select(&["g", "n"], &[["<urn:g>", &int(3)], ["<urn:h>", &int(4)]]),
    )?;
    // The subquery outside the clause reads the default graph.
    live.expect(
        &format!("SELECT ?g ?n WHERE {{ GRAPH ?g {{ ?s <urn:q> ?q }} {total} }}"),
        &select(&["g", "n"], &[["<urn:g>", &int(100)]]),
    )?;
    live.expect(
        "SELECT ?g ?v WHERE { GRAPH ?g { ?s ?any ?o { ?s <urn:p> ?v } UNION { ?s <urn:q> ?v }
             FILTER(?o = ?v) } }",
        &select(
            &["g", "v"],
            &[
                ["<urn:g>", &int(1)],
                ["<urn:g>", &int(2)],
                ["<urn:g>", &int(3)],
                ["<urn:h>", &int(4)],
                ["<urn:h>", &int(5)],
            ],
        ),
    )
}
