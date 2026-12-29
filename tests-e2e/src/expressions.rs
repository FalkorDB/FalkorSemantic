//! Expressions and the clauses that evaluate them: `FILTER`, `BIND`, `EXISTS`,
//! `MINUS`, `VALUES`, `OPTIONAL` and `ORDER BY` over stored literals.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    filter_compares_stored_numbers_by_value,
    filter_compares_stored_strings_booleans_and_times,
    constants_compare_like_stored_values,
    filter_equality_follows_rdf_terms,
    filter_uses_the_effective_boolean_value,
    filter_errors_remove_the_solution,
    string_functions_read_stored_literals,
    string_functions_keep_the_language,
    regex_and_replace_use_flags,
    arithmetic_promotes_numeric_types,
    decimal_results_are_valid_decimals,
    numeric_functions_keep_the_type,
    integer_division_and_division_by_zero,
    casts_convert_or_fail,
    date_functions_read_parts,
    bind_result_joins_with_statements,
    exists_uses_the_current_solution,
    exists_inside_an_expression,
    minus_removes_compatible_solutions,
    values_join_before_and_after_a_pattern,
    values_with_undef_joins_any_value,
    optional_with_bind_and_nested_optional,
    optional_filter_sees_both_sides,
    blank_nodes_in_a_query_are_variables,
    empty_group_has_one_solution,
    construct_evaluates_the_same_expressions,
    order_by_sorts_kinds_of_terms,
    order_by_is_exact_beyond_64_bits,
    invalid_date_times_are_errors,
    invalid_numbers_are_errors,
    nan_is_not_equal_to_itself,
    literal_constructors_take_computed_arguments,
    functions_with_an_unbound_argument_are_errors,
    minus_ignores_variables_that_are_unbound,
    optional_binds_a_variable_that_was_unbound,
    exists_binds_a_variable_that_was_unbound,
    values_bind_a_variable_that_was_unbound,
    statements_join_with_a_variable_that_was_unbound,
    subject_and_predicate_join_after_an_unbound_optional,
    minus_evaluates_its_pattern_on_its_own,
    joined_group_evaluates_its_pattern_on_its_own,
    in_compares_with_every_kind_of_term,
    two_statements_can_match_the_same_triple,
    unconnected_statements_see_the_outer_solution,
    graph_variable_is_bound_after_its_pattern,
    constants_and_variables_give_the_same_result,
    nested_optional_evaluates_its_pattern_on_its_own,
    invalid_and_nan_numbers_are_false,
    iri_rejects_text_that_is_not_an_iri,
    end_of_day_is_the_next_midnight,
    casts_of_invalid_booleans_fail,
];

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

const PEOPLE: &str = r#"
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
    <urn:a> <urn:name> "Alice" ; <urn:age> 25 ; <urn:score> 1.5 ; <urn:ok> true ;
        <urn:born> "2001-02-03T04:05:06Z"^^xsd:dateTime .
    <urn:b> <urn:name> "Bob"@en ; <urn:age> 35 ; <urn:score> 1.0e1 ; <urn:ok> false ;
        <urn:born> "2001-02-03T05:05:05+01:00"^^xsd:dateTime ; <urn:knows> <urn:a> .
    <urn:c> <urn:name> "Carol" ; <urn:age> 9 ; <urn:score> "x" ; <urn:knows> <urn:b> .
"#;

/// Write a numeric or other typed literal as an N-Triples term.
fn typed(value: &str, datatype: &str) -> String {
    format!("\"{value}\"^^<{XSD}{datatype}>")
}

/// Check the subjects that a condition on `?s <property> ?v` keeps.
fn expect_kept(live: &mut Live, property: &str, tests: &[(&str, &[&str])]) -> Outcome {
    for (condition, subjects) in tests {
        let rows: Vec<_> = subjects
            .iter()
            .map(|name| [format!("<urn:{name}>")])
            .collect();
        live.expect(
            &format!("SELECT ?s WHERE {{ ?s <urn:{property}> ?v FILTER({condition}) }}"),
            &select(&["s"], &rows),
        )?;
    }
    Ok(())
}

/// Check the term each expression yields, where empty means an error.
fn expect_values(live: &mut Live, tests: &[(&str, String)]) -> Outcome {
    for (expression, expected) in tests {
        live.expect(
            &format!("SELECT ?x WHERE {{ BIND({expression} AS ?x) }}"),
            &select(&["x"], &[[expected]]),
        )?;
    }
    Ok(())
}

fn filter_compares_stored_numbers_by_value(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "age",
        &[
            ("?v > 24", &["a", "b"]),
            ("?v >= 25.0", &["a", "b"]),
            ("?v < 25.5", &["a", "c"]),
            ("?v <= 9", &["c"]),
            ("?v = 25.0", &["a"]),
            ("?v != 25", &["b", "c"]),
            ("?v IN (9, 3.5e1)", &["b", "c"]),
            ("?v NOT IN (9, 35)", &["a"]),
            ("?v + 1 > ?v * 1.02 && ?v - 5 > 4", &["a", "b"]),
        ],
    )?;
    // Mixed numeric types, and a string that is not a number.
    expect_kept(
        live,
        "score",
        &[("?v > 1", &["a", "b"]), ("isNumeric(?v)", &["a", "b"])],
    )
}

/// A constant has a shorter translation than a value whose type is not known.
fn constants_compare_like_stored_values(live: &mut Live) -> Outcome {
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    let mut values: Vec<String> = [
        "<urn:a>",
        "''",
        "'a'",
        "'2007-10-10'",
        "'b'@en",
        "true",
        "10",
        "1.5",
        "'x'^^<urn:type>",
    ]
    .map(String::from)
    .to_vec();
    for date in [
        "2007-10-10",
        "2007-10-10Z",
        "2007-10-10+00:00",
        "2007-10-10-05:00",
        "2007-10-10+14:00",
        "2007-10-11",
        "2007-02-29",
        "2008-02-29",
        "1900-02-29",
        "2007-04-31",
        "12007-10-10",
        "-2007-10-10",
        "0001-01-01",
        "2007-10-10+14:01",
        "2007-10-1٠",
        "2007-10-10+0٠:00",
        "2007-1-1",
        "x",
    ] {
        values.push(format!("'{date}'^^<{XSD}date>"));
    }
    // Rounds to no fraction, but is not valid
    let tiny = format!("2007-10-09T24:00:00.{}1", "0".repeat(324));
    for time in [
        "2007-10-10T00:00:00",
        "2007-10-10T00:00:00Z",
        "2007-10-10T05:00:00+05:00",
        "2007-10-09T19:00:00.000-05:00",
        "2007-10-09T24:00:00",
        "2007-10-09T24:00:01",
        "2007-10-10T00:00:00.25",
        "2007-10-10T00:00:00.",
        "2007-10-10T23:59:60",
        "2007-10-10T00:60:00",
        "2007-10-10T00:00:00+05:60",
        "2007-10-10T00:00",
        "2007-10-10",
        "2007-10-10T00:00:59.999999999999999999Z",
        "2007-10-10T00:01:00Z",
        &tiny,
        "2007-10-10T0٠:00:00",
        "9999-12-31T23:59:59.999Z",
        "12007-10-10T00:00:00",
    ] {
        values.push(format!("'{time}'^^<{XSD}dateTime>"));
    }
    let data: Vec<_> = values
        .iter()
        .map(|value| format!("<urn:s> <urn:v> {value} ."))
        .collect();
    live.load(&data.join("\n"))?;
    live.expect(
        &format!(
            "ASK {{ {{ SELECT (COUNT(*) AS ?n) {{ ?s <urn:v> ?v }} }} FILTER(?n = {}) }}",
            values.len()
        ),
        &ask(true),
    )?;
    for constant in &values {
        for operator in ["<", "<=", ">", ">="] {
            let differs = |a: &str, b: &str| {
                format!("STR(COALESCE({a}, 'error')) != STR(COALESCE({b}, 'error'))")
            };
            live.expect(
                &format!(
                    "SELECT ?v {{ <urn:s> <urn:v> ?v, ?c FILTER(sameTerm(?c, {constant}))
                         FILTER({} || {}) }}",
                    differs(
                        &format!("?v {operator} {constant}"),
                        &format!("?v {operator} ?c")
                    ),
                    differs(
                        &format!("{constant} {operator} ?v"),
                        &format!("?c {operator} ?v")
                    ),
                ),
                &select::<[&str; 1], &str>(&["v"], &[]),
            )?;
        }
    }
    Ok(())
}

fn filter_compares_stored_strings_booleans_and_times(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "name",
        &[
            ("?v = \"Alice\"", &["a"]),
            ("?v > \"Alice\"", &["c"]),
            ("?v < \"B\"", &["a"]),
        ],
    )?;
    expect_kept(live, "ok", &[("?v = true", &["a"]), ("?v < true", &["b"])])?;
    // 05:05:05+01:00 is one second before 04:05:06Z.
    let time = |value: &str| typed(value, "dateTime");
    expect_kept(
        live,
        "born",
        &[
            (&format!("?v < {}", time("2001-02-03T04:05:06Z")), &["b"]),
            (
                &format!("?v = {}", time("2001-02-02T23:05:06-05:00")),
                &["a"],
            ),
            (
                &format!("?v >= {}", time("2000-12-31T24:00:00Z")),
                &["a", "b"],
            ),
        ],
    )
}

fn filter_equality_follows_rdf_terms(live: &mut Live) -> Outcome {
    live.load(
        r#"<urn:a> <urn:p> "x" . <urn:b> <urn:p> "x"@en . <urn:c> <urn:p> <urn:x> .
           <urn:d> <urn:p> "x"^^<urn:type> . <urn:e> <urn:p> 1 ."#,
    )?;
    expect_kept(
        live,
        "p",
        &[
            ("?v = \"x\"", &["a"]),
            ("?v = \"x\"@EN", &["b"]),
            ("?v = <urn:x>", &["c"]),
            ("?v = \"x\"^^<urn:type>", &["d"]),
            // Different values of an unknown datatype are an error, not unequal.
            ("?v != \"x\"", &["b", "c", "e"]),
            ("?v != <urn:x>", &["a", "b", "d", "e"]),
            ("sameTerm(?v, 1)", &["e"]),
            ("sameTerm(?v, 1.0)", &[]),
            ("!sameTerm(?v, \"x\")", &["b", "c", "d", "e"]),
            ("?v = ?s", &[]),
        ],
    )
}

fn filter_uses_the_effective_boolean_value(live: &mut Live) -> Outcome {
    live.load(
        r#"<urn:a> <urn:p> true . <urn:b> <urn:p> false . <urn:c> <urn:p> 0 .
           <urn:d> <urn:p> 0.5 . <urn:e> <urn:p> "" . <urn:f> <urn:p> "false" .
           <urn:g> <urn:p> <urn:x> . <urn:h> <urn:p> "x"^^<urn:type> ."#,
    )?;
    expect_kept(
        live,
        "p",
        &[("?v", &["a", "d", "f"]), ("!?v", &["b", "c", "e"])],
    )
}

fn filter_errors_remove_the_solution(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "age",
        &[
            ("?missing", &[]),
            ("!?missing", &[]),
            ("?missing || ?v > 30", &["b"]),
            ("!(?missing && ?v > 30)", &["a", "c"]),
            ("!BOUND(?missing)", &["a", "b", "c"]),
            ("COALESCE(?missing > 1, ?v < 10)", &["c"]),
            ("CONTAINS(?v, \"5\")", &[]),
            ("CONTAINS(STR(?v), \"5\")", &["a", "b"]),
        ],
    )
}

fn string_functions_read_stored_literals(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "name",
        &[
            ("CONTAINS(?v, \"o\")", &["b", "c"]),
            ("STRSTARTS(?v, \"C\")", &["c"]),
            ("STRENDS(?v, \"e\")", &["a"]),
            ("STRLEN(?v) = 5", &["a", "c"]),
            ("LCASE(STR(?v)) = \"bob\"", &["b"]),
            ("LANG(?v) = \"en\"", &["b"]),
            ("LANGMATCHES(LANG(?v), \"*\")", &["b"]),
            ("LANGMATCHES(LANG(?v), \"EN\")", &["b"]),
            (
                "DATATYPE(?v) = <http://www.w3.org/2001/XMLSchema#string>",
                &["a", "c"],
            ),
        ],
    )?;
    let quoted = |value: &str| format!("\"{value}\"");
    expect_values(
        live,
        &[
            ("SUBSTR(\"motor car\", 6)", quoted(" car")),
            ("SUBSTR(\"metadata\", 4, 3)", quoted("ada")),
            ("SUBSTR(\"12345\", 0, 3)", quoted("12")),
            ("SUBSTR(\"12345\", 1.5, 2.6)", quoted("234")),
            ("STRBEFORE(\"abc\", \"b\")", quoted("a")),
            ("STRAFTER(\"abc\", \"b\")", quoted("c")),
            ("STRAFTER(\"abc\", \"x\")", quoted("")),
            ("STR(<urn:x>)", quoted("urn:x")),
            ("STR(1.50)", quoted("1.50")),
            ("UCASE(1)", String::new()),
        ],
    )
}

fn string_functions_keep_the_language(live: &mut Live) -> Outcome {
    live.create()?;
    expect_values(
        live,
        &[
            ("UCASE(\"ab\"@en)", "\"AB\"@en".into()),
            ("SUBSTR(\"abc\"@en, 2)", "\"bc\"@en".into()),
            ("STRBEFORE(\"abc\"@en, \"b\"@en)", "\"a\"@en".into()),
            ("STRBEFORE(\"abc\"@en, \"b\"@fr)", String::new()),
            ("CONCAT(\"a\"@en, \"b\"@en)", "\"ab\"@en".into()),
            ("CONCAT(\"a\"@en, \"b\")", "\"ab\"".into()),
            ("STRLANG(\"a\", \"en\")", "\"a\"@en".into()),
            ("STRDT(\"1\", <urn:type>)", "\"1\"^^<urn:type>".into()),
        ],
    )
}

fn regex_and_replace_use_flags(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "name",
        &[
            ("REGEX(?v, \"^A\")", &["a"]),
            ("REGEX(?v, \"^[ab]\", \"i\")", &["a", "b"]),
            ("REGEX(?v, \"o\")", &["b", "c"]),
        ],
    )?;
    expect_values(
        live,
        &[
            ("REPLACE(\"abab\", \"B\", \"Z\", \"i\")", "\"aZaZ\"".into()),
            ("REPLACE(\"a.b\", \"[.]\", \"-\")", "\"a-b\"".into()),
            // Captured groups are only supported in a constant, so this is an error.
            (
                "REPLACE(\"ab\", \"(a)\", CONCAT(\"$\", \"1\"))",
                String::new(),
            ),
            (
                "REPLACE(\"ab\", \"a\", CONCAT(\"x\", \"y\"))",
                "\"xyb\"".into(),
            ),
        ],
    )
}

fn arithmetic_promotes_numeric_types(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    let float = "\"1.5\"^^<http://www.w3.org/2001/XMLSchema#float>";
    expect_values(
        live,
        &[
            ("1 + 2", typed("3", "integer")),
            ("1.5 + 1.0", typed("2.5", "decimal")),
            ("2 * 1.5", typed("3", "decimal")),
            (&format!("{float} + 1.0"), typed("2.5", "float")),
            (&format!("{float} * 1e0"), typed("1.5", "double")),
            ("1.5e0 + 1", typed("2.5", "double")),
            ("-(1.5)", typed("-1.5", "decimal")),
            ("1 + \"1\"", String::new()),
        ],
    )?;
    // The types of stored literals are known only when the query runs.
    live.expect(
        "SELECT ?s ?x WHERE { ?s <urn:score> ?v BIND(?v + 1 AS ?x) }",
        &select(
            &["s", "x"],
            &[
                ["<urn:a>".to_string(), typed("2.5", "decimal")],
                ["<urn:b>".to_string(), typed("11.0", "double")],
                ["<urn:c>".to_string(), String::new()],
            ],
        ),
    )
}

fn decimal_results_are_valid_decimals(live: &mut Live) -> Outcome {
    live.create()?;
    expect_values(
        live,
        &[
            ("0.1 + 0.2", typed("0.3", "decimal")),
            ("123456789.5 + 0.25", typed("123456789.75", "decimal")),
            ("0.00000001 * 0.5", typed("0.000000005", "decimal")),
            ("-12345678.5 - 0", typed("-12345678.5", "decimal")),
            ("100000000.0 * 10", typed("1000000000", "decimal")),
            ("0.0 + 0", typed("0", "decimal")),
        ],
    )
}

fn numeric_functions_keep_the_type(live: &mut Live) -> Outcome {
    live.create()?;
    expect_values(
        live,
        &[
            ("ABS(-3)", typed("3", "integer")),
            ("CEIL(1.2)", typed("2", "decimal")),
            ("FLOOR(-1.2)", typed("-2", "decimal")),
            ("ROUND(2.5)", typed("3", "decimal")),
            ("ROUND(-2.5)", typed("-2", "decimal")),
            ("ROUND(7)", typed("7", "integer")),
        ],
    )
}

fn integer_division_and_division_by_zero(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_values(
        live,
        &[
            ("7 / 2", typed("3.5", "decimal")),
            ("1 / 0", String::new()),
            ("1.0 / 0.0", String::new()),
            ("1e0 / 0", typed("INF", "double")),
        ],
    )?;
    expect_kept(live, "age", &[("?v / (?v - 9) > 0", &["a", "b"])])
}

fn casts_convert_or_fail(live: &mut Live) -> Outcome {
    live.create()?;
    let cast = |name: &str, argument: &str| format!("<{XSD}{name}>({argument})");
    for (expression, expected) in [
        (cast("integer", "\"42\""), typed("42", "integer")),
        (cast("integer", "3.9"), typed("3", "integer")),
        (cast("integer", "\"4.2\""), String::new()),
        (
            cast("integer", "\"9007199254740993\""),
            typed("9007199254740993", "integer"),
        ),
        (cast("decimal", "\"1.50\""), typed("1.5", "decimal")),
        (cast("double", "true"), typed("1.0", "double")),
        (cast("boolean", "0"), typed("false", "boolean")),
        (cast("boolean", "\"maybe\""), String::new()),
        (cast("string", "1.50"), "\"1.5\"".to_string()),
    ] {
        expect_values(live, &[(&expression, expected)])?;
    }
    Ok(())
}

fn date_functions_read_parts(live: &mut Live) -> Outcome {
    live.create()?;
    let time = typed("2011-01-10T14:45:13.815-05:00", "dateTime");
    for (function, expected) in [
        ("YEAR", typed("2011", "integer")),
        ("MONTH", typed("1", "integer")),
        ("DAY", typed("10", "integer")),
        ("HOURS", typed("14", "integer")),
        ("MINUTES", typed("45", "integer")),
        ("SECONDS", typed("13.815", "decimal")),
        ("TZ", "\"-05:00\"".to_string()),
    ] {
        expect_values(live, &[(&format!("{function}({time})"), expected)])?;
    }
    // Invalid data is an error of the expression, not of the query.
    expect_values(
        live,
        &[(
            &format!("YEAR({})", typed("never", "dateTime")),
            String::new(),
        )],
    )
}

fn bind_result_joins_with_statements(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s WHERE { BIND(20 + 5 AS ?age) ?s <urn:age> ?age }",
        &select(&["s"], &[["<urn:a>"]]),
    )?;
    live.expect(
        "SELECT ?name WHERE { BIND(IRI(\"urn:c\") AS ?s) ?s <urn:name> ?name }",
        &select(&["name"], &[["\"Carol\""]]),
    )
}

fn exists_uses_the_current_solution(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "age",
        &[
            ("EXISTS { ?s <urn:knows> ?o }", &["b", "c"]),
            ("NOT EXISTS { ?s <urn:knows> ?o }", &["a"]),
            (
                "EXISTS { ?s <urn:knows> ?o . ?o <urn:age> ?w FILTER(?w < ?v) }",
                &["b"],
            ),
            (
                "NOT EXISTS { ?o <urn:knows> ?s FILTER NOT EXISTS { ?o <urn:ok> ?k } }",
                &["a", "c"],
            ),
            ("EXISTS { BIND(25 AS ?v) }", &["a"]),
        ],
    )
}

fn exists_inside_an_expression(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    expect_kept(
        live,
        "age",
        &[("?v < 10 || EXISTS { ?o <urn:knows> ?s }", &["a", "b", "c"])],
    )?;
    live.expect(
        "SELECT ?s ?x WHERE { ?s <urn:age> ?v BIND(EXISTS { ?s <urn:ok> true } AS ?x) }",
        &select(
            &["s", "x"],
            &[
                ["<urn:a>".to_string(), typed("true", "boolean")],
                ["<urn:b>".to_string(), typed("false", "boolean")],
                ["<urn:c>".to_string(), typed("false", "boolean")],
            ],
        ),
    )
}

fn minus_removes_compatible_solutions(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    for (pattern, subjects) in [
        ("MINUS { ?s <urn:knows> ?o }", vec![["<urn:a>"]]),
        (
            "MINUS { ?x <urn:knows> ?y }",
            vec![["<urn:a>"], ["<urn:b>"], ["<urn:c>"]],
        ),
        // A filter inside MINUS does not see variables outside it.
        (
            "MINUS { ?s <urn:knows> ?o FILTER(?v > 1) }",
            vec![["<urn:a>"], ["<urn:b>"], ["<urn:c>"]],
        ),
        ("MINUS { VALUES ?v { 25 9 } }", vec![["<urn:b>"]]),
    ] {
        live.expect(
            &format!("SELECT ?s WHERE {{ ?s <urn:age> ?v {pattern} }}"),
            &select(&["s"], &subjects),
        )?;
    }
    Ok(())
}

fn values_join_before_and_after_a_pattern(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    let expected = select(
        &["s", "v"],
        &[["<urn:a>".to_string(), typed("25", "integer")]],
    );
    for query in [
        "SELECT ?s ?v WHERE { VALUES ?v { 25 \"25\" 26 } ?s <urn:age> ?v }",
        "SELECT ?s ?v WHERE { ?s <urn:age> ?v VALUES ?v { 25 \"25\" 26 } }",
        "SELECT ?s ?v WHERE { ?s <urn:age> ?v VALUES (?s ?v) { (<urn:a> 25) (<urn:b> 25) } }",
        "SELECT ?s ?v WHERE { ?s <urn:age> ?v } VALUES ?s { <urn:a> }",
    ] {
        live.expect(query, &expected)?;
    }
    live.expect("ASK { VALUES ?x { } }", &ask(false))
}

fn values_with_undef_joins_any_value(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s ?o WHERE { VALUES (?s ?o) { (<urn:b> UNDEF) (UNDEF <urn:b>) } ?s <urn:knows> ?o }",
        &select(&["s", "o"], &[["<urn:b>", "<urn:a>"], ["<urn:c>", "<urn:b>"]]),
    )
}

fn optional_with_bind_and_nested_optional(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s ?o ?up ?ok WHERE {
            ?s <urn:age> ?v
            OPTIONAL {
                ?s <urn:knows> ?o . ?o <urn:name> ?n BIND(UCASE(?n) AS ?up)
                OPTIONAL { ?o <urn:ok> ?ok FILTER(?ok) }
            }
        }",
        &select(
            &["s", "o", "up", "ok"],
            &[
                ["<urn:a>", "", "", ""],
                ["<urn:b>", "<urn:a>", "\"ALICE\"", &typed("true", "boolean")],
                ["<urn:c>", "<urn:b>", "\"BOB\"@en", ""],
            ],
        ),
    )
}

fn optional_filter_sees_both_sides(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s ?o WHERE {
            ?s <urn:age> ?v
            OPTIONAL { ?s <urn:knows> ?o . ?o <urn:age> ?w FILTER(?w < ?v) }
        }",
        &select(
            &["s", "o"],
            &[["<urn:a>", ""], ["<urn:b>", "<urn:a>"], ["<urn:c>", ""]],
        ),
    )
}

fn blank_nodes_in_a_query_are_variables(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    live.expect(
        "SELECT ?s ?name WHERE { ?s <urn:knows> [ <urn:name> ?name ] }",
        &select(
            &["s", "name"],
            &[["<urn:b>", "\"Alice\""], ["<urn:c>", "\"Bob\"@en"]],
        ),
    )?;
    live.expect("ASK { _:x <urn:knows> _:y . _:y <urn:age> 25 }", &ask(true))?;
    live.expect("ASK { _:x <urn:knows> _:x }", &ask(false))
}

fn empty_group_has_one_solution(live: &mut Live) -> Outcome {
    live.create()?;
    live.expect("ASK { }", &ask(true))?;
    live.expect("ASK { FILTER(false) }", &ask(false))?;
    live.expect(
        "SELECT ?x WHERE { BIND(1 + 1 AS ?x) }",
        &select(&["x"], &[[typed("2", "integer")]]),
    )
}

fn construct_evaluates_the_same_expressions(live: &mut Live) -> Outcome {
    live.load(PEOPLE)?;
    for (pattern, expected) in [
        (
            "?s <urn:name> ?n FILTER(?n = \"Bob\"@en)",
            "<urn:s> <urn:n> \"Bob\"@en .",
        ),
        (
            "?s <urn:name> ?n FILTER(sameTerm(?n, \"Alice\"))",
            "<urn:s> <urn:n> \"Alice\" .",
        ),
        (
            "?s <urn:name> ?n FILTER NOT EXISTS { ?s <urn:knows> ?o }",
            "<urn:s> <urn:n> \"Alice\" .",
        ),
        (
            "?s <urn:name> ?n VALUES ?s { <urn:c> }",
            "<urn:s> <urn:n> \"Carol\" .",
        ),
    ] {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(format!(
            "CONSTRUCT {{ <urn:s> <urn:n> ?n }} WHERE {{ {pattern} }}"
        ));
        check_eq(pattern, &expected, &live.send::<String>(&command)?.trim())?;
    }
    Ok(())
}

fn order_by_sorts_kinds_of_terms(live: &mut Live) -> Outcome {
    live.load(
        r#"<urn:1> <urn:p> "b" . <urn:2> <urn:p> 10 . <urn:3> <urn:p> 9.5 . <urn:4> <urn:p> <urn:z> .
           <urn:5> <urn:p> _:b . <urn:6> <urn:q> 1 . <urn:7> <urn:p> "a"@en . <urn:8> <urn:p> 1.0e1 ."#,
    )?;
    live.expect_ordered(
        "SELECT ?s WHERE { ?s ?any ?x OPTIONAL { ?s <urn:p> ?v } } ORDER BY ?v ?s",
        &select(
            &["s"],
            &["6", "5", "4", "3", "2", "8", "7", "1"].map(|name| [format!("<urn:{name}>")]),
        ),
    )
}

fn order_by_is_exact_beyond_64_bits(live: &mut Live) -> Outcome {
    // In ascending order. Neighbours round to the same float.
    let values = [
        "-100000000000000000000000000000000000002",
        "-100000000000000000000000000000000000001",
        "-9223372036854775809",
        "-9223372036854775808",
        "9223372036854775807",
        "9223372036854775808",
        "9223372036854775809",
        "99999999999999999999",
        "100000000000000000000",
        "100000000000000000001",
    ];
    let statements: Vec<_> = values
        .iter()
        .rev()
        .map(|value| format!("<urn:s> <urn:p> {value} ."))
        .collect();
    live.load(&statements.join("\n"))?;
    let rows = values.map(|value| [typed(value, "integer")]);
    live.expect_ordered(
        "SELECT ?v WHERE { ?s <urn:p> ?v } ORDER BY ?v",
        &select(&["v"], &rows),
    )
}

fn invalid_date_times_are_errors(live: &mut Live) -> Outcome {
    live.create()?;
    for value in [
        "2011-02-31T00:00:00Z",
        "2011-02-29T00:00:00Z",
        "1900-02-29T00:00:00Z",
        "2011-04-31T00:00:00Z",
        "2011-01-10T24:30:00Z",
        "2011-01-10T00:00:00+99:00",
        "2011-01-10T00:00:00+14:01",
    ] {
        let expression = format!("YEAR({})", typed(value, "dateTime"));
        expect_values(live, &[(&expression, String::new())])?;
    }
    for value in [
        "2012-02-29T00:00:00Z",
        "2000-02-29T24:00:00Z",
        "2011-12-31T23:59:59.5-14:00",
    ] {
        let expression = format!("YEAR({}) > 1999", typed(value, "dateTime"));
        expect_values(live, &[(&expression, typed("true", "boolean"))])?;
    }
    Ok(())
}

fn invalid_numbers_are_errors(live: &mut Live) -> Outcome {
    live.create()?;
    for (value, datatype) in [
        ("1e2", "decimal"),
        ("INF", "decimal"),
        ("NaN", "decimal"),
        ("1.0", "integer"),
        ("x", "double"),
        ("inf", "double"),
    ] {
        let expression = format!("{} + 1", typed(value, datatype));
        expect_values(live, &[(&expression, String::new())])?;
        // The datatype is known only when the query runs.
        live.expect(
            &format!(
                "SELECT ?x WHERE {{ VALUES ?v {{ {} }} BIND(?v + 1 AS ?x) }}",
                typed(value, datatype)
            ),
            &select(&["x"], &[[""]]),
        )?;
    }
    expect_values(
        live,
        &[
            (
                &format!("{} + 1", typed("+.5", "decimal")),
                typed("1.5", "decimal"),
            ),
            ("1e999 + 1", typed("INF", "double")),
            ("-1e999 + 1", typed("-INF", "double")),
        ],
    )
}

fn nan_is_not_equal_to_itself(live: &mut Live) -> Outcome {
    live.create()?;
    let nan = typed("NaN", "double");
    live.expect(
        &format!(
            "SELECT ?e ?n ?s WHERE {{ VALUES ?v {{ {nan} }}
             BIND(?v = ?v AS ?e) BIND(?v != ?v AS ?n) BIND(sameTerm(?v, ?v) AS ?s) }}"
        ),
        &select(
            &["e", "n", "s"],
            &[[
                typed("false", "boolean"),
                typed("true", "boolean"),
                typed("true", "boolean"),
            ]],
        ),
    )
}

fn literal_constructors_take_computed_arguments(live: &mut Live) -> Outcome {
    live.create()?;
    live.expect(
        "SELECT ?x ?y WHERE { VALUES (?dt ?tag) { (<urn:type> \"en\") }
         BIND(STRDT(\"1\", ?dt) AS ?x) BIND(STRLANG(\"a\", ?tag) AS ?y) }",
        &select(&["x", "y"], &[["\"1\"^^<urn:type>", "\"a\"@en"]]),
    )
}

fn functions_with_an_unbound_argument_are_errors(live: &mut Live) -> Outcome {
    live.create()?;
    for expression in [
        "STRLANG(\"a\", ?missing)",
        "STRLANG(\"a\", 1)",
        "STRLANG(\"a\", \"\")",
        "STRDT(\"a\", ?missing)",
        "STRDT(\"a\", \"b\")",
        "REPLACE(\"abc\"@en, ?missing, \"x\")",
        "REPLACE(\"abc\"@en, \"b\", ?missing)",
        "SUBSTR(\"abc\"@en, ?missing)",
        "CONCAT(\"a\"@en, ?missing)",
        "STRBEFORE(\"abc\"@en, ?missing)",
    ] {
        live.expect(
            &format!("SELECT ?x ?b WHERE {{ BIND({expression} AS ?x) BIND(BOUND(?x) AS ?b) }}"),
            &select(&["x", "b"], &[[String::new(), typed("false", "boolean")]]),
        )?;
    }
    Ok(())
}

fn minus_ignores_variables_that_are_unbound(live: &mut Live) -> Outcome {
    live.create()?;
    let one = [[typed("1", "integer")]];
    for right in [
        "VALUES ?x { UNDEF }",
        "VALUES (?x ?y) { (UNDEF 2) }",
        "VALUES ?x { 2 }",
    ] {
        live.expect(
            &format!("SELECT ?x WHERE {{ VALUES ?x {{ 1 }} MINUS {{ {right} }} }}"),
            &select(&["x"], &one),
        )?;
    }
    live.expect(
        "SELECT ?x WHERE { VALUES (?x ?y) { (1 2) } MINUS { VALUES (?x ?y) { (UNDEF 2) } } }",
        &select::<[&str; 1], _>(&["x"], &[]),
    )
}

fn optional_binds_a_variable_that_was_unbound(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> <urn:o> .")?;
    for right in [
        "?s <urn:p> <urn:o>",
        "?s <urn:p> ?o BIND(1 AS ?one)",
        "VALUES ?s { <urn:a> }",
        "BIND(<urn:a> AS ?s)",
    ] {
        live.expect(
            &format!("SELECT ?s WHERE {{ VALUES ?s {{ UNDEF }} OPTIONAL {{ {right} }} }}"),
            &select(&["s"], &[["<urn:a>"]]),
        )?;
    }
    live.expect(
        "SELECT ?s WHERE { VALUES ?s { UNDEF <urn:z> } ?s <urn:p> <urn:o> }",
        &select(&["s"], &[["<urn:a>"]]),
    )
}

fn exists_binds_a_variable_that_was_unbound(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> <urn:o> .")?;
    for right in [
        "BIND(1 AS ?x) FILTER(?x = 1)",
        "VALUES ?x { 1 } FILTER(?x = 1)",
        "?x <urn:p> ?o FILTER(isIRI(?x))",
    ] {
        live.expect(
            &format!("ASK {{ VALUES ?x {{ UNDEF }} FILTER EXISTS {{ {right} }} }}"),
            &ask(true),
        )?;
    }
    Ok(())
}

fn values_bind_a_variable_that_was_unbound(live: &mut Live) -> Outcome {
    live.create()?;
    let one = [[typed("1", "integer")]];
    for query in [
        "SELECT ?x WHERE { VALUES ?x { UNDEF } VALUES ?x { 1 } }",
        "SELECT ?x WHERE { VALUES ?x { 1 } VALUES ?x { UNDEF } }",
        "SELECT ?x WHERE { OPTIONAL { ?s <urn:p> ?x } VALUES ?x { 1 } FILTER(?x = 1) }",
    ] {
        live.expect(query, &select(&["x"], &one))?;
    }
    Ok(())
}

fn statements_join_with_a_variable_that_was_unbound(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> <urn:o> . <urn:b> <urn:q> <urn:p> . <urn:c> <urn:r> <urn:z> .")?;
    for (query, expected) in [
        // A node that no OPTIONAL match bound.
        (
            "SELECT ?x WHERE { <urn:a> <urn:p> ?o OPTIONAL { ?o <urn:none> ?x } ?x <urn:q> ?y }",
            "<urn:b>",
        ),
        // A predicate that no OPTIONAL match bound, as subject and as predicate.
        (
            "SELECT ?x WHERE { <urn:a> <urn:p> ?o OPTIONAL { ?o ?x ?n } ?s <urn:q> ?x }",
            "<urn:p>",
        ),
        (
            "SELECT ?x WHERE { <urn:a> <urn:p> ?o OPTIONAL { ?o <urn:none> ?x } <urn:c> ?x ?y }",
            "<urn:r>",
        ),
        // A binding that a match gave still restricts the statement.
        (
            "SELECT ?x WHERE { <urn:b> <urn:q> ?s OPTIONAL { <urn:a> ?x ?n } ?t <urn:q> ?x }",
            "<urn:p>",
        ),
    ] {
        live.expect(query, &select(&["x"], &[[expected]]))?;
    }
    live.expect(
        "ASK { <urn:c> <urn:r> ?z OPTIONAL { <urn:a> <urn:p> ?x } ?x <urn:q> ?y }",
        &ask(false),
    )
}

fn subject_and_predicate_join_after_an_unbound_optional(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> <urn:o> . <urn:x> <urn:x> <urn:y> .")?;
    live.expect(
        "SELECT ?x WHERE { <urn:a> <urn:p> ?o OPTIONAL { ?o <urn:none> ?x } ?x ?x ?y }",
        &select(&["x"], &[["<urn:x>"]]),
    )
}

fn minus_evaluates_its_pattern_on_its_own(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 . <urn:a> <urn:q> 2 .")?;
    for (query, kept) in [
        // The filter sees that ?x is unbound inside, so the solution is removed.
        (
            "VALUES (?x ?y) { (1 2) } MINUS { VALUES (?x ?y) { (UNDEF 2) } FILTER(!BOUND(?x)) }",
            false,
        ),
        (
            "VALUES (?x ?y) { (1 2) } MINUS { VALUES (?x ?y) { (UNDEF 2) } FILTER(BOUND(?x)) }",
            true,
        ),
        // Inside, ?x is 1, which is not compatible with 3.
        (
            "VALUES (?x ?s) { (3 <urn:a>) } MINUS { ?s <urn:q> ?z OPTIONAL { ?s <urn:p> ?x } }",
            true,
        ),
        (
            "VALUES (?x ?s) { (1 <urn:a>) } MINUS { ?s <urn:q> ?z OPTIONAL { ?s <urn:p> ?x } }",
            false,
        ),
        // The only shared variable is in an OPTIONAL.
        (
            "VALUES ?x { 1 } MINUS { ?s <urn:q> ?z OPTIONAL { ?s <urn:p> ?x } }",
            false,
        ),
        (
            "VALUES ?x { 3 } MINUS { ?s <urn:q> ?z OPTIONAL { ?s <urn:p> ?x } }",
            true,
        ),
        (
            "VALUES ?x { 1 } MINUS { ?s <urn:q> ?z OPTIONAL { ?s <urn:none> ?x } }",
            true,
        ),
    ] {
        live.expect(&format!("ASK {{ {query} }}"), &ask(kept))?;
    }
    Ok(())
}

fn nested_optional_evaluates_its_pattern_on_its_own(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 . <urn:a> <urn:q> 2 .")?;
    let one = typed("1", "integer");
    for right in [
        "VALUES ?y { 1 } OPTIONAL { VALUES ?x { 2 } }",
        "?y <urn:p> 1 OPTIONAL { ?y <urn:q> ?x }",
    ] {
        live.expect(
            &format!("SELECT ?x ?y WHERE {{ VALUES ?x {{ 1 }} OPTIONAL {{ {right} }} }}"),
            &select(&["x", "y"], &[[one.as_str(), ""]]),
        )?;
    }
    live.expect(
        "SELECT ?x ?y WHERE { VALUES ?x { 1 } OPTIONAL { ?y <urn:q> 2 OPTIONAL { ?y <urn:p> ?x } } }",
        &select(&["x", "y"], &[[one.as_str(), "<urn:a>"]]),
    )
}

fn invalid_and_nan_numbers_are_false(live: &mut Live) -> Outcome {
    live.create()?;
    for (value, datatype) in [("1e2", "decimal"), ("x", "integer"), ("NaN", "double")] {
        let value = typed(value, datatype);
        live.expect(
            &format!("ASK {{ VALUES ?v {{ {value} }} FILTER(?v) }}"),
            &ask(false),
        )?;
        live.expect(
            &format!("ASK {{ VALUES ?v {{ {value} }} FILTER(!?v) }}"),
            &ask(true),
        )?;
    }
    live.expect("ASK { VALUES ?v { 1e2 } FILTER(?v) }", &ask(true))
}

fn iri_rejects_text_that_is_not_an_iri(live: &mut Live) -> Outcome {
    live.create()?;
    for text in [
        "urn:%zz",
        "urn:a%4",
        "urn:%",
        "urn:bad value",
        "urn:<a>",
        "urn:a|b",
        "urn:{a}",
        "urn:a^b",
        "urn:a`b",
    ] {
        for query in [
            format!("SELECT ?x WHERE {{ BIND(IRI(\"{text}\") AS ?x) }}"),
            format!("SELECT ?x WHERE {{ VALUES ?t {{ \"{text}\" }} BIND(IRI(?t) AS ?x) }}"),
        ] {
            live.expect(&query, &select(&["x"], &[[""]]))?;
        }
    }
    expect_values(
        live,
        &[("IRI(\"urn:a/b%2F?c=d#e\")", "<urn:a/b%2F?c=d#e>".into())],
    )
}

fn end_of_day_is_the_next_midnight(live: &mut Live) -> Outcome {
    live.create()?;
    for (value, parts) in [
        ("2011-12-31T24:00:00Z", ["2012", "1", "1", "0"]),
        ("2012-02-28T24:00:00", ["2012", "2", "29", "0"]),
        ("2011-02-28T24:00:00.0Z", ["2011", "3", "1", "0"]),
        ("2011-04-30T24:00:00+01:00", ["2011", "5", "1", "0"]),
        ("2011-04-29T24:00:00Z", ["2011", "4", "30", "0"]),
        ("2011-04-29T23:00:00Z", ["2011", "4", "29", "23"]),
    ] {
        let value = typed(value, "dateTime");
        for (function, part) in ["YEAR", "MONTH", "DAY", "HOURS"].iter().zip(parts) {
            expect_values(
                live,
                &[(&format!("{function}({value})"), typed(part, "integer"))],
            )?;
        }
    }
    Ok(())
}

fn casts_of_invalid_booleans_fail(live: &mut Live) -> Outcome {
    live.create()?;
    let maybe = typed("maybe", "boolean");
    let cast = |datatype: &str, value: &str| {
        format!("<http://www.w3.org/2001/XMLSchema#{datatype}>({value})")
    };
    for datatype in ["integer", "decimal", "float", "double"] {
        expect_values(live, &[(&cast(datatype, &maybe), String::new())])?;
    }
    expect_values(
        live,
        &[
            (
                &cast("integer", &typed("-9223372036854775808", "double")),
                typed("-9223372036854775808", "integer"),
            ),
            (
                &cast("integer", &typed("9223372036854775808", "double")),
                String::new(),
            ),
            (&cast("integer", "true"), typed("1", "integer")),
            (&cast("integer", "false"), typed("0", "integer")),
            (
                &cast("boolean", &typed("NaN", "double")),
                typed("false", "boolean"),
            ),
            (&cast("boolean", &typed("x", "integer")), String::new()),
        ],
    )
}

fn joined_group_evaluates_its_pattern_on_its_own(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 . <urn:a> <urn:q> 2 . <urn:b> <urn:q> 1 .")?;
    for (query, holds) in [
        // The group binds ?x to 1 before it joins with 2.
        (
            "<urn:a> <urn:q> ?x { ?y <urn:q> 2 OPTIONAL { ?y <urn:p> ?x } }",
            false,
        ),
        (
            "<urn:b> <urn:q> ?x { ?y <urn:q> 2 OPTIONAL { ?y <urn:p> ?x } }",
            true,
        ),
        // Without a match inside, ?x keeps the value from outside.
        (
            "<urn:a> <urn:q> ?x { ?y <urn:p> 1 OPTIONAL { ?y <urn:no> ?x } } FILTER(?x = 2)",
            true,
        ),
        // An expression sees only the variables of its group.
        (
            "<urn:a> <urn:q> ?x { ?y <urn:p> 1 FILTER(BOUND(?x)) }",
            false,
        ),
        (
            "<urn:a> <urn:q> ?x { ?y <urn:p> 1 FILTER(!BOUND(?x)) }",
            true,
        ),
        // A hidden variable of an inner MINUS or EXISTS is not the outer one.
        (
            "<urn:a> <urn:q> ?x { ?y <urn:p> 1 MINUS { ?y <urn:q> ?z . ?x <urn:p> 1 } }",
            false,
        ),
        (
            "<urn:a> <urn:q> ?x { ?y <urn:p> 1 FILTER EXISTS { ?y <urn:p> ?x } }",
            true,
        ),
        // The condition of an OPTIONAL sees both sides, so here ?x is 2.
        (
            "<urn:a> <urn:q> ?x OPTIONAL { ?y <urn:p> 1 FILTER EXISTS { ?y <urn:p> ?x } } \
             FILTER(BOUND(?y))",
            false,
        ),
    ] {
        live.expect(&format!("ASK {{ {query} }}"), &ask(holds))?;
    }
    live.insert(
        "<urn:a> <urn:p> 1 <urn:g> .\n<urn:a> <urn:q> 2 <urn:g> .\n<urn:a> <urn:q> 2 <urn:h> ."
            .replace("1 <", &format!("{} <", typed("1", "integer")))
            .replace("2 <", &format!("{} <", typed("2", "integer")))
            .as_str(),
        &["FORMAT", "nquads"],
    )
    .map_err(Failure::in_setup)?;
    live.expect(
        "SELECT ?g ?y WHERE { VALUES ?x { 1 } GRAPH ?g { ?s <urn:q> 2 OPTIONAL { ?y <urn:q> 2 \
         OPTIONAL { ?y <urn:p> ?x } } } }",
        &select(
            &["g", "y"],
            &[["<urn:g>", "<urn:a>"], ["<urn:h>", "<urn:a>"]],
        ),
    )
}

fn in_compares_with_every_kind_of_term(live: &mut Live) -> Outcome {
    live.create()?;
    let time = typed("2020-01-01T00:00:00Z", "dateTime");
    let same_time = typed("2020-01-01T01:00:00+01:00", "dateTime");
    let nan = typed("NaN", "double");
    let list = format!("7, 1.5, \"a\", \"b\"@en, true, <urn:a>, {time}, \"c\"^^<urn:d>, {nan}");
    let (yes, no) = (typed("true", "boolean"), typed("false", "boolean"));
    for (value, expected) in [
        ("7.0", &yes),
        ("1.5", &yes),
        ("\"a\"", &yes),
        ("\"b\"@en", &yes),
        ("true", &yes),
        ("<urn:a>", &yes),
        (same_time.as_str(), &yes),
        ("\"c\"^^<urn:d>", &yes),
        ("<urn:b>", &no),
        // Comparing with the item of an unknown datatype is an error.
        ("8", &String::new()),
        (nan.as_str(), &String::new()),
    ] {
        live.expect(
            &format!("SELECT ?x WHERE {{ VALUES ?v {{ {value} }} BIND(?v IN ({list}) AS ?x) }}"),
            &select(&["x"], &[[expected.as_str()]]),
        )?;
    }
    for (expression, expected) in [
        ("8 IN (7, \"a\", true)", &no),
        ("8 NOT IN (7, \"a\", true)", &yes),
        ("8 IN (7, 1/0)", &String::new()),
        ("7 IN (7, 1/0)", &yes),
        ("(3 + 4) IN (1, 7)", &yes),
        ("STRLEN(\"abc\") IN (3, \"a\")", &yes),
        (
            "DATATYPE(1) IN (<urn:a>, <http://www.w3.org/2001/XMLSchema#integer>)",
            &yes,
        ),
    ] {
        expect_values(live, &[(expression, expected.clone())])?;
    }
    Ok(())
}

fn two_statements_can_match_the_same_triple(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:q> 2 . <urn:q> <urn:q> 2 .")?;
    let two = typed("2", "integer");
    let both = [["<urn:a>", two.as_str()], ["<urn:q>", two.as_str()]];
    for pattern in [
        "?x <urn:q> 2 . ?x <urn:q> ?w",
        "?x <urn:q> ?w . ?x ?p ?w",
        "BIND(1 AS ?one) OPTIONAL { ?x <urn:q> 2 . ?x <urn:q> ?w }",
        "?x <urn:q> ?w FILTER EXISTS { ?x <urn:q> 2 . ?x <urn:q> ?z }",
    ] {
        live.expect(
            &format!("SELECT ?x ?w WHERE {{ {pattern} }}"),
            &select(&["x", "w"], &both),
        )?;
    }
    live.expect(
        "SELECT ?x WHERE { ?x ?x ?w . ?x <urn:q> ?w }",
        &select(&["x"], &[["<urn:q>"]]),
    )
}

fn unconnected_statements_see_the_outer_solution(live: &mut Live) -> Outcome {
    live.load(
        "<urn:a> <urn:p> 1 . <urn:a> <urn:q> 2 . <urn:b> <urn:q> 1 . <urn:b> <urn:p> <urn:a> .",
    )?;
    for (query, holds) in [
        (
            "BIND(1 AS ?y) FILTER EXISTS { <urn:b> <urn:p> <urn:a> . ?z <urn:p> ?y }",
            true,
        ),
        (
            "BIND(3 AS ?y) FILTER EXISTS { <urn:b> <urn:p> <urn:a> . ?z <urn:p> ?y }",
            false,
        ),
        ("VALUES ?y { UNDEF 1 } MINUS { <urn:a> <urn:p> ?y }", true),
        (
            "VALUES ?y { 1 } MINUS { ?w <urn:p> ?y . ?w <urn:p> 1 . BIND(?none AS ?x) }",
            false,
        ),
        (
            "OPTIONAL { BIND(<urn:a> AS ?x) } MINUS { ?w <urn:p> ?x }",
            false,
        ),
    ] {
        live.expect(&format!("ASK {{ {query} }}"), &ask(holds))?;
    }
    Ok(())
}

fn graph_variable_is_bound_after_its_pattern(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:q> <urn:k> .")?;
    live.insert(
        "<urn:a> <urn:p> <urn:g> <urn:g> .\n<urn:a> <urn:p> <urn:g> <urn:h> .",
        &["FORMAT", "nquads"],
    )
    .map_err(Failure::in_setup)?;
    for (query, holds) in [
        // Inside, ?g is 2, which is not the name of a graph.
        ("GRAPH ?g { OPTIONAL { VALUES ?g { 2 } } }", false),
        (
            "GRAPH ?g { BIND(1 AS ?y) FILTER EXISTS { ?s <urn:p> ?g } }",
            true,
        ),
        // The group does not see ?y, so ?z is unbound until VALUES binds it.
        (
            "<urn:a> <urn:q> ?y GRAPH <urn:g> { BIND(?y AS ?z) VALUES ?z { <urn:z> } } \
             FILTER(?z = <urn:z>)",
            true,
        ),
    ] {
        live.expect(&format!("ASK {{ {query} }}"), &ask(holds))?;
    }
    live.expect(
        "SELECT ?g WHERE { GRAPH ?g { ?s <urn:p> ?o OPTIONAL { ?s <urn:p> ?g } } }",
        &select(&["g"], &[["<urn:g>"]]),
    )
}

fn constants_and_variables_give_the_same_result(live: &mut Live) -> Outcome {
    live.create()?;
    let (yes, no) = (typed("true", "boolean"), typed("false", "boolean"));
    let (bad, maybe) = (typed("bad", "integer"), typed("maybe", "boolean"));
    for (left, operator, right, expected) in [
        ("\"x\"@en", "=", "\"x\"@fr", &no),
        ("\"x\"@en", "=", "\"x\"", &no),
        ("\"x\"@en", "=", "\"x\"@EN", &yes),
        ("\"x\"@en", "=", bad.as_str(), &no),
        ("\"x\"@en", "!=", maybe.as_str(), &yes),
        ("<urn:a>", "=", bad.as_str(), &no),
        ("1", "=", bad.as_str(), &String::new()),
    ] {
        for query in [
            format!("BIND({left} {operator} {right} AS ?x)"),
            format!("VALUES (?a ?b) {{ ({left} {right}) }} BIND(?a {operator} ?b AS ?x)"),
        ] {
            live.expect(
                &format!("SELECT ?x WHERE {{ {query} }}"),
                &select(&["x"], &[[expected.as_str()]]),
            )?;
        }
    }
    expect_values(live, &[(&format!("<urn:a> NOT IN ({bad})"), yes)])?;
    // A blank graph name is not a datatype.
    live.insert("_:g { <urn:a> <urn:p> <urn:b> . }", &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    live.expect(
        "SELECT ?x WHERE { GRAPH ?g { ?s <urn:p> ?o } BIND(STRDT(\"x\", ?g) AS ?x) }",
        &select(&["x"], &[[""]]),
    )?;
    // The condition of an OPTIONAL can bind an outer variable that was unbound.
    live.expect(
        "SELECT ?y WHERE { VALUES (?x ?z) { (UNDEF 1) } OPTIONAL { VALUES ?z { UNDEF } \
         BIND(2 AS ?y) FILTER EXISTS { VALUES ?x { 1 } FILTER(?x = 1) } } }",
        &select(&["y"], &[[typed("2", "integer")]]),
    )
}
