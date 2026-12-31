//! Queries whose expected results come from Oxigraph instead of from this repository.
//!
//! To add a case, give the data as `TriG` and the queries. Both engines receive the same
//! text. A known failure excuses its whole case, so such a case has one query only. Leave out a query with more than one correct answer, such as `LIMIT` without a
//! total order, `SAMPLE`, or `GROUP_CONCAT` over different values.
//!
//! Not compared, because the engines differ and `FalkorSemantic` is not wrong:
//!
//! - The text of a computed `xsd:double`. `29.0` and `29` are the same value, and SPARQL
//!   does not choose one. Compare such a value with `=` instead.
//! - The last digits of a decimal division that does not end, such as `85 / 3`. The
//!   precision is up to the implementation.
//! - An aggregate without `GROUP BY` in a subquery inside `GRAPH ?g`. Oxigraph counts the
//!   statements of all graphs together and leaves `?g` unbound, while SPARQL evaluates the
//!   pattern for each graph. The case `groups_and_unions_inside_a_graph_clause` covers it.
//! - A `?` or `*` path from an IRI that is not in the data. SPARQL 1.1 (18.4) says that it
//!   reaches itself, while Oxigraph finds nothing. The case
//!   `a_constant_reaches_itself_without_being_in_the_data` covers it.
//! - The number of rows for a statement that several `FROM` graphs have. SPARQL 1.1 (13.2)
//!   merges the graphs, so it matches once, while Oxigraph finds it in each graph. The case
//!   `merged_graphs_have_each_statement_once` covers it.
//! - `IRI` of a reference with `.` or `..` that has its own authority, such as `//h/a/../b`,
//!   or whose `..` takes out the first segment, such as `g/../h` for the base `urn:x`.
//!   Oxigraph does not follow RFC 3986 (5.2.2 and 5.2.4) for them. The case
//!   `iris_lose_their_dot_segments` covers them.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::reference::expect_agreement;
use falkorsemantic_e2e_tests::suite::{Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    oxigraph_agrees_on_invalid_iris_and_extreme_values,
    oxigraph_agrees_on_the_characters_and_authorities_of_iris,
    oxigraph_agrees_on_constant_and_variable_predicates,
    oxigraph_agrees_on_typed_and_tagged_literals,
    oxigraph_agrees_on_classes,
    oxigraph_agrees_on_blank_nodes,
    oxigraph_agrees_on_collections,
    oxigraph_agrees_on_alternative_paths,
    oxigraph_agrees_on_repeated_paths,
    oxigraph_agrees_on_paths_in_graphs,
    oxigraph_agrees_on_inverse_paths,
    oxigraph_agrees_on_optional_and_unbound_values,
    oxigraph_agrees_on_duplicate_rows,
    oxigraph_agrees_on_named_graphs,
    oxigraph_agrees_on_datasets,
    oxigraph_agrees_on_filters_and_functions,
    oxigraph_agrees_on_relative_iris,
    oxigraph_agrees_on_patterns_and_time_zones,
    oxigraph_agrees_on_arithmetic,
    oxigraph_agrees_on_negation,
    oxigraph_agrees_on_single_statements_in_exists,
    oxigraph_agrees_on_first_matches,
    oxigraph_agrees_on_filters_for_strings,
    oxigraph_agrees_on_negated_operands,
    oxigraph_agrees_on_union_and_values,
    oxigraph_agrees_on_groups_and_subqueries,
    oxigraph_agrees_on_joins_of_subqueries,
    oxigraph_agrees_on_joins_of_groups,
    oxigraph_agrees_on_equal_nodes,
    oxigraph_agrees_on_early_exists,
    oxigraph_agrees_on_numbers_from_text,
    oxigraph_agrees_on_order_and_paging,
    oxigraph_agrees_on_hashes_and_encoded_texts,
];

/// People with the kinds of terms and gaps that queries have to deal with.
const PEOPLE: &str = r#"
    @prefix : <http://example.org/> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
    :alice a :Person , :Admin ; :name "Alice" ; :age 30 ; :height 1.5 ; :knows :bob , :carol ;
        :label "Alice"@en , "Alicia"@es ; :born "1990-05-06T07:08:09Z"^^xsd:dateTime .
    :bob a :Person ; :name "Bob" ; :age 25 ; :height 2.5e0 ; :knows :carol ; :active true ;
        :label "Bob"@en-GB .
    :carol a :Person ; :name "Carol" ; :age 30 ; :active false ; :note "" .
    :acme a :Company ; :name "Acme" ; :employs :alice , :bob ; :code "x"^^:code .
"#;

/// The query with names such as `?_x` for its variables, which are special in FalkorDB
fn with_hidden_names(query: &str) -> String {
    let mut parts = query.split('?');
    let mut renamed = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let is_name = part.starts_with(|c: char| c.is_ascii_alphabetic());
        renamed += if is_name { "?_" } else { "?" };
        renamed += part;
    }
    renamed
}

/// Compare queries over `data`, each with the prefixes `:` and `xsd:`, and each also with other
/// names for its variables.
fn compare(live: &mut Live, data: &str, queries: &[&str]) -> Outcome {
    let queries: Vec<_> = queries
        .iter()
        .flat_map(|query| [(*query).to_owned(), with_hidden_names(query)])
        .map(|query| {
            format!(
                "PREFIX : <http://example.org/> \
                 PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> {query}"
            )
        })
        .collect();
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    expect_agreement(live, data, &queries)
}

fn oxigraph_agrees_on_constant_and_variable_predicates(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT * WHERE { ?s ?p ?o }",
            "SELECT ?s ?name WHERE { ?s :name ?name }",
            "SELECT ?p ?o WHERE { :alice ?p ?o }",
            "SELECT ?s ?p WHERE { ?s ?p :bob }",
            "SELECT ?p WHERE { :alice ?p :bob }",
            "SELECT DISTINCT ?p WHERE { ?s ?p ?o }",
            "SELECT ?a ?p ?b WHERE { ?a ?p ?b . ?b ?p ?c }",
            "SELECT ?a ?c WHERE { ?a :knows/:knows ?c }",
            "SELECT ?s ?o WHERE { ?s :missing ?o }",
            "ASK { :alice :knows :bob }",
            "ASK { :bob :knows :alice }",
            "ASK { :alice ?p :alice }",
        ],
    )
}

fn oxigraph_agrees_on_typed_and_tagged_literals(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s WHERE { ?s :age 30 }",
            "SELECT ?s WHERE { ?s :age \"30\" }",
            "SELECT ?s WHERE { ?s :label \"Alice\"@en }",
            "SELECT ?s WHERE { ?s :label \"Alice\" }",
            "SELECT ?l (LANG(?l) AS ?lang) (DATATYPE(?l) AS ?type) WHERE { ?s ?p ?l FILTER(ISLITERAL(?l)) }",
            "SELECT ?s ?l WHERE { ?s :label ?l FILTER(LANGMATCHES(LANG(?l), \"en\")) }",
            "SELECT ?s ?v WHERE { ?s ?p ?v FILTER(DATATYPE(?v) = xsd:integer) }",
            "SELECT ?s WHERE { ?s :code \"x\"^^:code }",
            "SELECT ?s WHERE { ?s :note \"\" }",
            "ASK { :alice :height 1.5 }",
            "ASK { :alice :height \"1.5\" }",
        ],
    )
}

fn oxigraph_agrees_on_classes(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s WHERE { ?s a :Person }",
            "SELECT ?s ?class WHERE { ?s a ?class }",
            "SELECT ?class WHERE { :alice a ?class }",
            "SELECT ?s WHERE { ?s a :Person , :Admin }",
            "SELECT DISTINCT ?class WHERE { ?s a ?class ; :name ?n }",
            "ASK { :acme a :Person }",
        ],
    )
}

fn oxigraph_agrees_on_hashes_and_encoded_texts(live: &mut Live) -> Outcome {
    let data = format!(
        "{PEOPLE}
         :a :text \"\" , \"a b/c\u{0301}é中😀'\\\"\\\\`\\n$%~-_.\" , \"x\"@en , \"x\" , 7 .
         GRAPH :g {{ :a :text \"only in g\" . }} GRAPH :h {{ :b :text \"only in h\" . }}"
    );
    compare(
        live,
        &data,
        &[
            "SELECT ?t (MD5(?t) AS ?a) (SHA1(?t) AS ?b) (SHA256(?t) AS ?c) WHERE { :a :text ?t }",
            "SELECT ?t (SHA384(?t) AS ?a) (SHA512(STR(?t)) AS ?b) WHERE { :a :text ?t }",
            "SELECT ?t (ENCODE_FOR_URI(?t) AS ?a) WHERE { :a :text ?t }",
            "SELECT ?s WHERE { ?s :name ?n FILTER(SHA1(?n) = SHA1(\"Bob\")) }",
            "SELECT ?s ?o WHERE { ?s :name ?n . ?o :name ?m FILTER(MD5(?n) = MD5(?m)) }",
            "SELECT ?h WHERE { ?s :name ?n BIND(SHA1(MD5(CONCAT(?n, \"x\"))) AS ?h) }",
            "SELECT ?s ?h WHERE { ?s :name ?n OPTIONAL { ?s :age ?a FILTER(MD5(?n) < \"8\") } \
             BIND(COALESCE(MD5(?a), MD5(STR(?a)), \"none\") AS ?h) }",
            "SELECT ?s ?a WHERE { ?s :name ?n OPTIONAL { ?s :age ?a FILTER(MD5(?n) < \"8\") } }",
            "SELECT ?h (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (MD5(STR(?p)) AS ?h)",
            "SELECT (MIN(MD5(?n)) AS ?h) WHERE { ?s :name ?n }",
            "SELECT ?h WHERE { { SELECT (MD5(?n) AS ?h) { ?s :name ?n } } UNION { :a :text ?t BIND(MD5(?t) AS ?h) } }",
            "SELECT ?g ?h WHERE { GRAPH ?g { ?s :text ?t BIND(MD5(?t) AS ?h) } }",
            "SELECT ?h FROM :g WHERE { ?s :text ?t BIND(MD5(?t) AS ?h) }",
            "SELECT ?s WHERE { ?s :name ?n MINUS { ?s :name ?m FILTER(MD5(?m) = MD5(\"Bob\")) } }",
            "SELECT ?h WHERE { :alice :knows+ ?x . ?x :name ?n BIND(MD5(?n) AS ?h) }",
            "SELECT ?h WHERE { ?s :nothing ?n BIND(MD5(?n) AS ?h) }",
            "ASK { ?s :name ?n FILTER(SHA256(?n) = SHA256(\"Carol\")) }",
            "SELECT ?n WHERE { ?s a :Person ; :name ?n } ORDER BY MD5(?n)",
            // The variable is not in scope in these groups, so there is no hash.
            "SELECT * WHERE { ?s :name ?n OPTIONAL { BIND(MD5(?n) AS ?h) } }",
            "SELECT * WHERE { ?s :name ?n GRAPH :g { BIND(MD5(?n) AS ?h) } }",
            "SELECT * WHERE { ?s :name ?n GRAPH ?g { BIND(MD5(?n) AS ?h) } }",
            // But a filter of `OPTIONAL` sees both sides.
            "SELECT * WHERE { ?s :name ?n OPTIONAL { ?t :name ?m FILTER(MD5(?n) < MD5(?m)) } }",
        ],
    )
}

fn oxigraph_agrees_on_blank_nodes(live: &mut Live) -> Outcome {
    compare(
        live,
        "@prefix : <http://example.org/> .
         :a :address [ :city \"Haifa\" ; :zip 1 ] . :b :address [ :city \"Haifa\" ; :zip 2 ] .
         _:x :near _:y . _:y :near _:x . _:z :near _:z .",
        &[
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
            "SELECT ?a ?city WHERE { ?s :address ?a . ?a :city ?city }",
            "SELECT ?s ?zip WHERE { ?s :address [ :city \"Haifa\" ; :zip ?zip ] }",
            "SELECT ?a ?b WHERE { ?a :near ?b . ?b :near ?a }",
            "SELECT ?a WHERE { ?a :near ?a }",
            "SELECT DISTINCT ?a WHERE { { ?a :near ?b } UNION { ?b :near ?a } }",
            "SELECT ?o WHERE { ?s ?p ?o FILTER(ISBLANK(?o)) }",
            "ASK { [] :near [] }",
        ],
    )
}

fn oxigraph_agrees_on_collections(live: &mut Live) -> Outcome {
    compare(
        live,
        "@prefix : <http://example.org/> .
         :l :list ( 1 2 ) , ( :a 'b'@en () ) ; :name 'l' . ( 5 ) :of ( :l ) . :m :list () , ( ( 3 ) 4 ) .",
        &[
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
            "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
             SELECT ?x WHERE { :l :list/rdf:rest*/rdf:first ?x }",
            "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
             SELECT ?l (COUNT(?x) AS ?n) WHERE { ?l :list/rdf:rest*/rdf:first ?x } GROUP BY ?l",
            "SELECT ?x WHERE { ?s ?p ( ?x 4 ) }",
        ],
    )
}

fn oxigraph_agrees_on_alternative_paths(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s ?l WHERE { ?s :label|:name ?l }",
            "SELECT ?x ?y WHERE { ?x (:knows|^:knows)/(:name|:age) ?y }",
            "SELECT ?s ?o WHERE { ?s !(:name|:label|^:knows) ?o }",
            "SELECT ?s ?o WHERE { ?s (:knows|:employs)/(:knows|a) ?o }",
        ],
    )
}
fn oxigraph_agrees_on_repeated_paths(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?x WHERE { :alice :knows+ ?x }",
            "SELECT ?x WHERE { ?x :knows* :carol }",
            "SELECT ?x ?y WHERE { ?x :knows* ?y }",
            "SELECT ?x ?n WHERE { ?x a :Company . ?x (:employs|:knows)+/:name ?n }",
            "SELECT ?x ?n WHERE { ?x a :Person OPTIONAL { ?x :knows+ ?y . ?y :name ?n } }",
            "SELECT ?x WHERE { ?x a :Person FILTER NOT EXISTS { ?x :knows+ :carol } }",
            "SELECT ?x WHERE { ?x (:knows/:knows)? \"Bob\" }",
            "ASK { :nobody :knows* :alice }",
        ],
    )
}
fn oxigraph_agrees_on_paths_in_graphs(live: &mut Live) -> Outcome {
    const LOOPS: &str = "
        @prefix : <http://example.org/> .
        @prefix other: <http://example.com/> .
        :a :p :b . :b :p :c . :c :p :a . :a :q :d . :d other:p :e . :c :r _:x . _:x :p 1 .
        :g { :a :p :d . :d :p :a , :f }
        :h { :c :p :d . :d :q 1 }
    ";
    compare(
        live,
        LOOPS,
        &[
            "SELECT ?x ?y WHERE { ?x :p+ ?y }",
            "SELECT ?x WHERE { ?x :p+ ?x }",
            "SELECT ?x ?y WHERE { ?x (:p/^:p)* ?y }",
            "SELECT ?y WHERE { :a (:p|:q|:r)+ ?y }",
            "SELECT ?y WHERE { :d :p+ ?y }",
            "SELECT ?g ?x ?y WHERE { GRAPH ?g { ?x :p+ ?y } }",
            "SELECT ?g ?x ?y WHERE { GRAPH ?g { ?x :p* ?y } }",
            "SELECT ?x ?y WHERE { ?x :q ?y GRAPH :g { ?y :p* ?x } }",
            "SELECT ?x ?y WHERE { GRAPH :h { ?x (:p|:q)+ ?y } }",
        ],
    )
}
fn oxigraph_agrees_on_inverse_paths(live: &mut Live) -> Outcome {
    compare(live, PEOPLE, &["SELECT ?x WHERE { :carol ^:knows ?x }"])
}

fn oxigraph_agrees_on_optional_and_unbound_values(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s ?a WHERE { ?s :name ?n OPTIONAL { ?s :active ?a } }",
            "SELECT ?s ?a WHERE { ?s :name ?n OPTIONAL { ?s :active ?a } FILTER(!BOUND(?a)) }",
            "SELECT ?s ?k ?n WHERE { ?s a ?c OPTIONAL { ?s :knows ?k OPTIONAL { ?k :note ?n } } }",
            "SELECT ?s ?a ?h WHERE { ?s :age ?g OPTIONAL { ?s :active ?a } OPTIONAL { ?s :height ?h } }",
            "SELECT ?s ?a WHERE { ?s :age ?g OPTIONAL { ?s :active ?a FILTER(?g > 26) } }",
            "SELECT ?s ?x WHERE { ?s :age ?g OPTIONAL { ?s :active ?x } OPTIONAL { ?s :height ?x } }",
            "SELECT ?missing WHERE { :alice :name ?n }",
        ],
    )
}

fn oxigraph_agrees_on_duplicate_rows(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?age WHERE { ?s :age ?age }",
            "SELECT DISTINCT ?age WHERE { ?s :age ?age }",
            "SELECT ?k WHERE { ?s :knows ?k }",
            "SELECT ?s WHERE { ?s :knows ?a . ?s :knows ?b }",
            "SELECT ?s WHERE { { ?s :age 30 } UNION { ?s :age 30 } }",
            "SELECT ?x WHERE { ?s :knows ?k VALUES ?x { 1 1 } }",
        ],
    )
}

fn oxigraph_agrees_on_named_graphs(live: &mut Live) -> Outcome {
    compare(
        live,
        "@prefix : <http://example.org/> .
         :a :p 1 , 2 ; :source :g .
         :g { :a :p 1 . :b :p :a . :g :p 3 }
         :h { :a :p 1 , 4 ; a :T }",
        &[
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
            "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
            "SELECT ?s ?o WHERE { GRAPH :g { ?s :p ?o } }",
            "SELECT ?s WHERE { GRAPH :none { ?s ?p ?o } }",
            "SELECT ?g WHERE { GRAPH ?g { } }",
            "SELECT DISTINCT ?g WHERE { GRAPH ?g { :a :p 1 } }",
            "SELECT ?g ?o WHERE { GRAPH ?g { ?g :p ?o } }",
            "SELECT ?g ?o WHERE { ?s :source ?g GRAPH ?g { ?s :p ?o } }",
            "SELECT ?o ?g WHERE { :a :p ?o OPTIONAL { GRAPH ?g { :a :p ?o } } }",
            "SELECT ?g ?s WHERE { GRAPH ?g { { ?s a :T } UNION { ?s :p :a } } }",
            "ASK { GRAPH :h { :b :p :a } }",
        ],
    )
}

fn oxigraph_agrees_on_datasets(live: &mut Live) -> Outcome {
    const GRAPHS: &str = "
        @prefix : <http://example.org/> .
        :a :p :default .
        :g { :a :p :b , :c . :b :q 1 }
        :h { :a :p :b . :b :p :d ; :q 1 , 2 }
    ";
    compare(
        live,
        GRAPHS,
        &[
            "SELECT * FROM :g WHERE { ?s ?p ?o }",
            "SELECT DISTINCT * FROM :g FROM :h FROM :g WHERE { ?s ?p ?o }",
            "SELECT DISTINCT * FROM :g FROM :h WHERE { ?s :p ?o . ?o :q ?n . ?x :q ?n }",
            "SELECT DISTINCT * FROM :g FROM :h WHERE { :a :p ?o OPTIONAL { ?o :p ?x . ?o :q ?n } }",
            "SELECT * FROM :g FROM :h WHERE { :a :p+ ?o }",
            "SELECT * FROM NAMED :g WHERE { ?s ?p ?o }",
            "SELECT * FROM NAMED :g WHERE { GRAPH ?g { ?s :p ?o } }",
            "SELECT * FROM NAMED :g WHERE { GRAPH :h { ?s :p ?o } }",
            "SELECT * FROM NAMED :g FROM NAMED :h WHERE { GRAPH ?g { ?s :p+ ?o } }",
            "SELECT * FROM NAMED :g WHERE { GRAPH ?g { } }",
            "SELECT * FROM :g WHERE { GRAPH ?g { ?s ?p ?o } }",
            "SELECT * FROM :h FROM NAMED :g WHERE { ?s :q ?n GRAPH ?g { ?x :p ?s } }",
            "SELECT * FROM NAMED :g WHERE { GRAPH :h { ?s :p* ?o } }",
            "SELECT * FROM NAMED :g WHERE { GRAPH :h { ?s :q ?n . ?s :p* ?o } }",
            "ASK FROM :missing { ?s ?p ?o }",
        ],
    )
}
fn oxigraph_agrees_on_filters_and_functions(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s WHERE { ?s :age ?a FILTER(?a > 25 && ?a <= 30) }",
            "SELECT ?s WHERE { ?s :height ?h FILTER(?h < 2) }",
            "SELECT ?s WHERE { ?s :active ?a FILTER(?a) }",
            "SELECT ?s WHERE { ?s ?p ?v FILTER(?v = 30 || ?v = \"Bob\") }",
            "SELECT ?s WHERE { ?s ?p ?v FILTER(?v != 30) }",
            "SELECT ?s ?n WHERE { ?s :name ?n FILTER REGEX(?n, \"^[a-b]\", \"i\") }",
            "SELECT ?s ?n WHERE { ?s :name ?n FILTER(?n IN (\"Bob\", \"Carol\", 1)) }",
            "SELECT ?s (UCASE(?l) AS ?u) (STRLEN(?l) AS ?n) WHERE { ?s :label ?l }",
            "SELECT (CONCAT(?n, \"!\") AS ?c) (SUBSTR(?n, 2, 2) AS ?b) WHERE { ?s :name ?n }",
            "SELECT (STRBEFORE(?n, \"o\") AS ?b) (STRAFTER(?n, \"o\") AS ?a) WHERE { ?s :name ?n }",
            "SELECT (REPLACE(?n, \"[aeiou]\", \"-\") AS ?r) WHERE { ?s :name ?n }",
            "SELECT ?v (ISIRI(?v) AS ?i) (ISLITERAL(?v) AS ?l) (ISNUMERIC(?v) AS ?n)
             WHERE { :alice ?p ?v }",
            "SELECT (YEAR(?d) AS ?y) (MONTH(?d) AS ?m) (SECONDS(?d) AS ?sec) (TZ(?d) AS ?z)
             WHERE { ?s :born ?d }",
            "SELECT ?s (IF(?a > 26, \"old\", \"young\") AS ?x) (COALESCE(?none, ?a) AS ?y)
             WHERE { ?s :age ?a }",
            "SELECT (STR(?s) AS ?x) (IRI(CONCAT(STR(?s), \"/1\")) AS ?y) WHERE { ?s :note ?n }",
        ],
    )
}

fn oxigraph_agrees_on_patterns_and_time_zones(live: &mut Live) -> Outcome {
    let replace = |arguments: &str| {
        format!("SELECT ?t (REPLACE(?t, {arguments}) AS ?r) {{ VALUES ?t {{ {TEXTS} }} }}")
    };
    const TEXTS: &str =
        r#""abcabc" "aXbxa" "" "a.b*c" "é aé"@fr "a\\b$c" "(a)[b]{c}^|?+" 7 "a\nb""#;
    let mut queries: Vec<_> = [
        r#""(a)(b)?", "<$1|$2>""#,
        r#""(a)|(b)", "$2$1$0""#,
        r#""\\b(a)", "[$1]""#,
        r#""(X)", "$1$1", "i""#,
        r#""^(.)(.*)$", "$2$1", "s""#,
        // Oxigraph keeps the backslash of an escaped `$`, which XPath removes.
        r#""z", "$0""#,
        r#""a.b", "-", "q""#,
        r#""A.B", "-", "qi""#,
        r#""\\W", "'", "i""#,
    ]
    .into_iter()
    .map(replace)
    .collect();
    for pattern in ["a.b*c", ".", "a\\\\b$c", "(a)[b]{c}^|?+", "A"] {
        for flags in ["q", "qi"] {
            queries.push(format!(
                "SELECT ?t (REGEX(?t, \"{pattern}\", \"{flags}\") AS ?r) \
                 {{ VALUES ?t {{ {TEXTS} }} }}"
            ));
        }
    }
    // The same pattern as a constant and as a value that differs between the rows.
    for pattern in ["CONCAT(\"^\", STR(?p))", "\"^A\""] {
        for function in ["REGEX(?t, #, \"i\")", "REPLACE(?t, #, \"-\", \"i\")"] {
            let function = function.replace('#', pattern);
            queries.push(format!(
                "SELECT ?t ?p ({function} AS ?r) \
                 {{ VALUES ?t {{ {TEXTS} }} VALUES ?p {{ \"A\" \"[^a]\" }} }}"
            ));
        }
    }
    queries.push(
        "SELECT ?t (TIMEZONE(xsd:dateTime(?t)) AS ?z) { VALUES ?t {
            \"10000-01-01T00:00:00+05:30\" \"-0044-03-15T00:00:00Z\"
            \"2024-01-01T00:00:00Z\" \"2024-01-01T00:00:00\" \"2024-01-01T00:00:00+00:00\"
            \"2024-01-01T00:00:00-08:00\" \"2024-01-01T00:00:00+05:30\"
            \"2024-01-01T00:00:00-00:45\" \"2024-01-01T00:00:00+14:00\" \"x\" } }"
            .into(),
    );
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    compare(live, PEOPLE, &queries)
}

fn oxigraph_agrees_on_relative_iris(live: &mut Live) -> Outcome {
    // The examples of RFC 3986 section 5.4, and others.
    const REFERENCES: &str = "g:h g ./g g/ /g //g ?y g?y #s g#s g?y#s ;x g;x g;x?y#s . ./ .. \
        ../ ../g ../.. ../../ ../../g ../../../g ../../../../g /./g /../g g. .g g.. ..g ./../g \
        ./g/. g/./h g/../h g;x=1/./y g;x=1/../y g?y/./x g?y/../x g#s/./x g#s/../x http:g \
        /a/b/../.. a%20b \u{e9} %zz a|b";
    let values: Vec<_> = REFERENCES
        .split_whitespace()
        .chain([""])
        .map(|reference| format!("\"{reference}\""))
        .collect();
    let queries: Vec<_> = [
        "http://a/b/c/d;p?q",
        "http://a",
        "http://a?q",
        "http://a/b/#f",
        "urn:x:y",
        "file:///a/b",
    ]
    .iter()
    .map(|base| {
        format!(
            "BASE <{base}> SELECT ?r (IRI(?r) AS ?i) {{ VALUES ?r {{ {} }}
             FILTER(?r NOT IN (\"/../g\", \"g/../h\", \"g;x=1/../y\")
                 || !STRSTARTS(STR(<{base}>), \"urn:\")) }}",
            values.join(" ")
        )
    })
    .collect();
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    compare(live, PEOPLE, &queries)
}

fn oxigraph_agrees_on_arithmetic(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s (?a + 1 AS ?x) (?a * 1.5 AS ?y) (?a - 1e0 = 29 AS ?z)
                (DATATYPE(?a - 1e0) AS ?t) WHERE { ?s :age ?a }",
            "SELECT ?s (?a / 4 AS ?x) (-?a AS ?y) WHERE { ?s :age ?a }",
            "SELECT ?s (DATATYPE(?h + 1) AS ?t) (?h + 1 > 3 AS ?x) WHERE { ?s :height ?h }",
            "SELECT ?s (?n + 1 AS ?x) WHERE { ?s :name ?n }",
            "SELECT (?a / 0 AS ?x) WHERE { :bob :age ?a }",
            "SELECT (ABS(-2.5) AS ?a) (CEIL(2.5) AS ?b) (FLOOR(-2.5) AS ?c) (ROUND(2.4) AS ?d) { }",
            "SELECT (xsd:integer(\"7\") AS ?a) (xsd:decimal(2) AS ?b) (xsd:string(1.5) AS ?c)
                (xsd:boolean(\"1\") AS ?d) (xsd:integer(\"x\") AS ?e) { }",
            "SELECT (1 = 1.0 AS ?a) (\"a\" < \"b\" AS ?b) (1 < \"b\" AS ?c) { }",
        ],
    )
}

fn oxigraph_agrees_on_negation(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s WHERE { ?s :name ?n FILTER NOT EXISTS { ?s :knows ?k } }",
            "SELECT ?s WHERE { ?s :name ?n FILTER EXISTS { ?k :knows ?s . ?k :active true } }",
            "SELECT ?s WHERE { ?s :name ?n MINUS { ?s :active ?a } }",
            "SELECT ?s WHERE { ?s :name ?n MINUS { ?x :active ?a } }",
            "SELECT ?s ?k WHERE { ?s :name ?n OPTIONAL { ?s :knows ?k } MINUS { ?k :active true } }",
            "SELECT ?w WHERE { OPTIONAL { ?w :knows :bob } MINUS { ?y :active ?z . ?w :knows ?y } }",
            "SELECT ?s WHERE { ?s :age ?a FILTER NOT EXISTS { ?t :age ?b FILTER(?b < ?a) } }",
        ],
    )
}

/// `EXISTS` and `MINUS` of each kind of statement, at each place that has a condition.
fn oxigraph_agrees_on_single_statements_in_exists(live: &mut Live) -> Outcome {
    let data = r#"
        @prefix : <http://example.org/> .
        @prefix other: <http://example.org/other#> .
        :a a :C ; :p :b , :c , 1 , "x"@en ; :q :b ; :r :a . :b a :D ; :p :a , "y" ; :q 1 .
        :c :p :c ; other:q :a ; :r "y" . _:d a :C , :D ; :p _:e , 1 . _:e :q :d , _:d .
        :f :q :a . << :a :p :b >> :q :c . :g :p << :a :p :b >> .
        GRAPH :g1 { :a :q :c ; :s :b . :b :p :c . :c a :C } GRAPH :g2 { :c :q :c ; :p 1 }
    "#;
    let found = [
        "?s :q ?x",
        "?x :q ?s",
        "?o :q ?x",
        "?x :q ?o",
        "?s :q ?o",
        "?o :p ?s",
        "?s :p ?s",
        "?s :q []",
        "?s a :C",
        "?o a :D",
        "?s a ?x",
        "?s :q 1",
        "?s :q :b",
        "?s :none ?x",
        "?x :q ?x",
        "?s :p ?x, ?x",
        "?s ?x :b",
        "GRAPH :g1 { ?s :q ?x }",
        "GRAPH ?g { ?s :q ?x }",
    ];
    let mut queries = Vec::new();
    for found in found {
        queries.extend([
            format!("SELECT ?s ?o {{ ?s :p ?o FILTER EXISTS {{ {found} }} }}"),
            format!("SELECT ?s ?o {{ ?s :p ?o FILTER NOT EXISTS {{ {found} }} }}"),
            format!("SELECT ?s ?o {{ ?s :p ?o MINUS {{ {found} }} }}"),
        ]);
    }
    for found in &found[..10] {
        for pattern in [
            "?s :p ?o FILTER(NOT EXISTS { # } && NOT EXISTS { ?s :r ?y } && ?s != :c)",
            "?s :p ?o FILTER(EXISTS { # } || ?o = 1)",
            "?s :p ?o FILTER(!(EXISTS { # } && EXISTS { ?s :r ?y }))",
            "?s :p ?o BIND(EXISTS { # } AS ?b)",
            "?s :r ?z OPTIONAL { ?s :p ?o FILTER NOT EXISTS { # } }",
            "?s a ?z OPTIONAL { ?s :p ?o FILTER(?z = :C && EXISTS { # }) }",
            "?s a ?z OPTIONAL { ?s :p ?o } FILTER NOT EXISTS { # }",
            "?s a ?z OPTIONAL { ?s :p ?o } MINUS { # }",
            "{ ?s :p ?o } UNION { ?o :q ?s } FILTER NOT EXISTS { # }",
            "GRAPH ?g { ?s :p ?o FILTER NOT EXISTS { # } }",
            "GRAPH ?g { ?s :p ?o } FILTER NOT EXISTS { # }",
            "{ SELECT DISTINCT ?s { ?s :p ?x } } ?s :p ?o FILTER NOT EXISTS { # }",
            "VALUES ?s { :a :b :zz } FILTER NOT EXISTS { # }",
            "?s :p ?o FILTER EXISTS { ?o :p ?z FILTER NOT EXISTS { # } }",
            "?s :p ?o MINUS { ?o :p ?s FILTER NOT EXISTS { # } }",
            "?s :r?/:p ?o FILTER NOT EXISTS { # }",
        ] {
            queries.push(format!("SELECT * {{ {} }}", pattern.replace('#', found)));
        }
        queries.push(format!(
            "SELECT ?s ?o FROM :g1 FROM :g2 {{ ?s :p ?o FILTER NOT EXISTS {{ {found} }} }}"
        ));
        queries.push(format!(
            "SELECT ?s (COUNT(*) AS ?n) {{ ?s :p ?o FILTER NOT EXISTS {{ {found} }} }} GROUP BY ?s"
        ));
    }
    // Variables with the names of a relationship type or of a property in the condition
    for name in ["type", "predicate", "uri", "q", "other"] {
        for found in ["?s a :C", "?s :q ?x", "?x :q ?o"] {
            for pattern in [
                "?s :p ?o OPTIONAL { ?u :r ?v } ?N :q ?z",
                "?s :p ?o . ?N :q ?z",
                "?s :p ?o . ?z :q ?N . ?y :r ?w",
                "?N :p ?z { SELECT ?s ?o { ?s :p ?o } }",
            ] {
                let pattern = pattern.replace("?N", &format!("?{name}"));
                queries.push(format!(
                    "SELECT * {{ {pattern} FILTER EXISTS {{ {found} }} }}"
                ));
                queries.push(format!("SELECT * {{ {pattern} MINUS {{ {found} }} }}"));
            }
        }
    }
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    compare(live, data, &queries)
}

/// A filter for a string compares the text before the whole term.
fn oxigraph_agrees_on_filters_for_strings(live: &mut Live) -> Outcome {
    let data = r#"
        @prefix : <http://example.org/> .
        @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
        :a :v "x" , "x"@en , "x"@fr , "X" , "x"^^:code , "1" , 1 , "" , "it's \\ \"q\"\n" .
        :b :v "x" , :x , _:b , "y" , "true" , true , "x "  . :c :w "x" , "y" . :d :v "z" .
    "#;
    let filters = [
        r#"?v = "x""#,
        r#""x" = ?v"#,
        r#"?v = "x"@en"#,
        r#"?v = "x"@EN"#,
        r#"?v = "1""#,
        r#"?v = "true""#,
        r#"?v = """#,
        r#"?v = "it's \\ \"q\"\n""#,
        r#"?v = "x" && ?s != :a"#,
        r#"?v = "x" && ?v = "y""#,
        r#"?v = "x" || ?v = "y""#,
        r#"!(?v = "x")"#,
        r#"?v != "x""#,
        r#"COALESCE(?v = "x", true)"#,
    ];
    let mut queries: Vec<_> = filters
        .iter()
        .map(|filter| format!("SELECT * {{ ?s :v ?v FILTER({filter}) }}"))
        .collect();
    queries.extend(
        [
            r#"{ ?s :v ?u OPTIONAL { ?s :w ?v } FILTER(?v = "x") }"#,
            r#"{ ?s :v ?u OPTIONAL { ?s :v ?v FILTER(?v = "x") } }"#,
            r#"{ ?s :v ?u OPTIONAL { ?s :v ?v } FILTER(!BOUND(?v) || ?v = "x") }"#,
            r#"{ ?s :v ?u BIND(STR(?u) AS ?v) FILTER(?v = "x") }"#,
            r#"{ VALUES ?v { "x" "x"@en 1 } ?s :v ?v FILTER(?v = "x") }"#,
            r#"{ { SELECT ?v (COUNT(*) AS ?n) { ?s :v ?v } GROUP BY ?v } FILTER(?v = "x") }"#,
            r#"{ { SELECT ?s (MIN(STR(?u)) AS ?v) { ?s :v ?u } GROUP BY ?s } FILTER(?v = "") }"#,
            r#"{ ?s :v ?u FILTER NOT EXISTS { ?s :v ?v FILTER(?v = "x") } }"#,
            r#"{ ?s ?v ?o FILTER(?v = "x") }"#,
        ]
        .map(|pattern| format!("SELECT * {pattern}")),
    );
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    compare(live, data, &queries)
}

/// `ASK` and `EXISTS` stop at the first solution, which must be one for each row.
fn oxigraph_agrees_on_first_matches(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "ASK { ?s ?p ?o }",
            "ASK { ?s :none ?o }",
            "ASK { ?s :knows ?k . ?k :knows ?l . ?l :active false }",
            "ASK { ?s :knows ?k . ?k :knows ?l FILTER(?s = ?l) }",
            "ASK { { ?s :none ?o } UNION { ?s :knows ?o } }",
            "ASK { { ?s :none ?o } UNION { ?s :never ?o } }",
            "ASK { OPTIONAL { ?s :none ?o } }",
            "ASK { VALUES ?s { :bob :nobody } ?s :knows ?o }",
            "ASK { { SELECT ?s (COUNT(?o) AS ?n) { ?s :knows ?o } GROUP BY ?s } FILTER(?n > 2) }",
            "ASK { ?s :knows ?k MINUS { ?s :active true } MINUS { ?s :height ?h } }",
            "SELECT ?s { ?s :age ?a FILTER EXISTS { ?s ?p ?o } }",
            "SELECT ?s { ?s :age ?a FILTER EXISTS { ?s :knows ?k } }",
            "SELECT ?s (EXISTS { ?s :knows ?k . ?k :knows ?l } AS ?e) { ?s :name ?n }",
            "SELECT ?s { ?s :name ?n FILTER(EXISTS { ?s :knows ?k } && NOT EXISTS { ?k :knows ?s }) }",
            "SELECT ?s { ?s :name ?n FILTER EXISTS { ?s :knows ?k FILTER EXISTS { ?k :knows ?l } } }",
            "SELECT ?s { ?s :name ?n FILTER EXISTS { { ?s :none ?k } UNION { ?s :knows ?k } } }",
            "SELECT ?s { ?s :name ?n FILTER EXISTS { ?s :knows+ ?k . ?k :active false } }",
            "SELECT ?s { ?s :name ?n FILTER NOT EXISTS { ?s :age ?a . ?t :age ?b FILTER(?a > ?b) } }",
        ],
    )
}

fn oxigraph_agrees_on_negated_operands(live: &mut Live) -> Outcome {
    let queries: Vec<_> = ["=", "!=", "<", "<=", ">", ">="]
        .iter()
        .flat_map(|operator| {
            [
                format!("(!?a) {operator} ?b"),
                format!("?a {operator} (!?b)"),
                format!("(!?a) {operator} (!?b)"),
                format!("true {operator} (!(?a = ?b))"),
            ]
        })
        .chain(
            [
                "!(!?a)",
                "!(!?a) = ?b",
                "(!?a) IN (?b, 1)",
                "?a NOT IN (!?b)",
            ]
            .map(str::to_owned),
        )
        .map(|test| {
            format!(
                "SELECT ?a ?b (COALESCE({test}, 'error') AS ?r) \
                 {{ VALUES ?a {{ true false 1 'x' }} VALUES ?b {{ true false 0 }} }}"
            )
        })
        .collect();
    let queries: Vec<_> = queries.iter().map(String::as_str).collect();
    compare(live, "", &queries)
}

fn oxigraph_agrees_on_union_and_values(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?s ?x ?y WHERE { { ?s :active ?x } UNION { ?s :height ?y } }",
            "SELECT ?s ?v WHERE { ?s a :Person { ?s :age ?v } UNION { ?s :name ?v } }",
            "SELECT ?s ?v WHERE { ?s a :Person OPTIONAL { { ?s :note ?v } UNION { ?s :active ?v } } }",
            "SELECT ?s ?age WHERE { VALUES ?s { :alice :acme :nobody } OPTIONAL { ?s :age ?age } }",
            "SELECT ?s ?age WHERE { ?s :age ?age VALUES (?s ?age) { (:bob UNDEF) (UNDEF 30) } }",
            "SELECT ?s ?t WHERE { ?s :age ?a BIND(?a * 2 AS ?t) FILTER(?t > 50) }",
        ],
    )
}

fn oxigraph_agrees_on_groups_and_subqueries(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?class (COUNT(*) AS ?n) WHERE { ?s a ?class } GROUP BY ?class",
            "SELECT (COUNT(?a) AS ?n) (COUNT(DISTINCT ?a) AS ?d) WHERE { ?s a ?c OPTIONAL { ?s :age ?a } }",
            "SELECT (SUM(?a) AS ?s) (AVG(DISTINCT ?a) AS ?v) (MIN(?a) AS ?l) (MAX(?a) AS ?h) WHERE { ?x :age ?a }",
            "SELECT (SUM(?h) = 4 AS ?s) (DATATYPE(SUM(?h)) AS ?t) WHERE { ?x :height ?h }",
            "SELECT (COUNT(*) AS ?n) (SUM(?a) AS ?s) (AVG(?a) AS ?v) WHERE { ?x :missing ?a }",
            "SELECT ?x (COUNT(*) AS ?n) WHERE { ?x :missing ?a } GROUP BY ?x",
            "SELECT ?a (GROUP_CONCAT(?t; SEPARATOR=\"+\") AS ?j)
             WHERE { ?s :age ?a BIND(\"x\" AS ?t) } GROUP BY ?a",
            "SELECT ?a WHERE { ?s :age ?a } GROUP BY ?a HAVING(COUNT(*) > 1)",
            "SELECT ?old (COUNT(*) AS ?n) WHERE { ?s :age ?a } GROUP BY (?a > 26 AS ?old)",
            "SELECT ?s ?n WHERE { ?s :name ?name
                 { SELECT ?s (COUNT(?k) AS ?n) WHERE { ?s :knows ?k } GROUP BY ?s } }",
            "SELECT ?s WHERE { ?s :age ?max { SELECT (MAX(?a) AS ?max) WHERE { ?x :age ?a } } }",
            "SELECT ?n ?a WHERE { ?s :age ?a { SELECT ?s ?n WHERE { ?s :name ?n } ORDER BY ?n LIMIT 2 } }",
        ],
    )
}

/// Text is converted to numbers without the checks for other types.
fn oxigraph_agrees_on_numbers_from_text(live: &mut Live) -> Outcome {
    let data = r#"
        @prefix : <http://example.org/> .
        @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
        :a :v "7683.53"^^:usd , "300"^^:usd , "3e2" , "+.5" , "-2.50"^^xsd:decimal , 1 , "INF"^^xsd:double .
        :b :v "abc" , "" , "1x" , "1 000" , "3e" , "." , "1"@en , true , :iri , "0x10" , "x"^^xsd:integer .
    "#;
    let queries = ["decimal", "double", "float"].map(|name| {
        format!(
            "SELECT * {{ ?s :v ?v BIND(xsd:{name}(STR(?v)) AS ?n) \
             BIND(COALESCE(?n < 1, 'error') AS ?small) \
             BIND(COALESCE(?n = 300, 'error') AS ?equal) \
             BIND(COALESCE(STR(DATATYPE(?n)), 'error') AS ?type) \
             BIND(COALESCE(?n = -2.5, 'error') AS ?negative) \
             BIND(BOUND(?n) AS ?bound) }}"
        )
        .replace(
            "SELECT *",
            "SELECT ?s ?v ?small ?equal ?negative ?type ?bound",
        )
    });
    // The results are compared as numbers, as the text of a double can differ.
    let sums = ["decimal", "double", "float"].map(|name| {
        format!(
            "SELECT ?s (COALESCE(SUM(xsd:{name}(STR(?v))) = 7984.53, 'error') AS ?sum) \
             (COALESCE(ABS(AVG(xsd:{name}(STR(?v))) - 2661.51) < 0.001, 'error') AS ?average) \
             (STR(DATATYPE(SUM(xsd:{name}(STR(?v))))) AS ?type) \
             {{ ?s :v ?v FILTER(?s = :b || STR(?v) IN ('7683.53', '300', '1')) }} GROUP BY ?s"
        )
    });
    let empty = "SELECT (SUM(xsd:double(STR(?v))) AS ?sum) (AVG(xsd:float(STR(?v))) AS ?average) \
                 { ?s :none ?v }";
    let queries: Vec<_> = queries
        .iter()
        .chain(&sums)
        .map(String::as_str)
        .chain([empty])
        .collect();
    compare(live, data, &queries)
}

/// The translation evaluates `EXISTS` before statements that repeat its nodes.
fn oxigraph_agrees_on_early_exists(live: &mut Live) -> Outcome {
    let data = r"
        @prefix : <http://example.org/> .
        :a a :T ; :p :f1 , :f2 ; :min 4 . :b a :T ; :p :f2 . :c a :T . :d :p :f1 . :f2 :p :f3 .
        :o1 :of :a ; :price 5 . :o2 :of :a ; :price 3 . :o3 :of :b ; :price 7 , 5 .
        :o4 :of :c ; :price 1 . :o5 :of :c . :o6 :of :d , :b ; :price 2 .
    ";
    compare(
        live,
        data,
        &[
            "SELECT * { ?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f } }",
            "SELECT * { ?x a :T . ?o :of ?x ; :price ?c FILTER EXISTS { ?x :p ?f } }",
            "SELECT * { ?x a :T . ?o :of ?x ; :price ?c FILTER(NOT EXISTS { ?x :p :f1 } && ?c > 2) }",
            "SELECT * { ?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f . ?x :min ?m FILTER(?m > ?c) } }",
            "SELECT * { ?x a :T . ?o :of ?x ; :price ?c FILTER EXISTS { ?x :min ?m FILTER(?m < ?c) } }",
            "SELECT * { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?o :price 5 } }",
            "SELECT * { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?x :p+ ?f } }",
            "SELECT * { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?x :p ?other } }",
            "SELECT * { ?x a :T . ?o :of ?x . ?u :of ?x FILTER NOT EXISTS { ?x :p :f1 } }",
            "SELECT * { ?o :of ?x . ?u :of ?x FILTER NOT EXISTS { ?x :p :f1 } }",
            "SELECT * { ?t :min ?m . ?o :of ?x . ?u :of ?x FILTER NOT EXISTS { ?x :p :f1 } }",
            "SELECT * { ?t :min ?m . ?o :of ?x . ?u :of ?x . ?v :of ?x FILTER EXISTS { ?x :p :f1 } }",
            "SELECT * { { SELECT ?t { ?t :min ?m } } ?o :of ?x . ?u :of ?x FILTER NOT EXISTS { ?x :p :f1 } }",
            "ASK { ?t :min ?m . ?o :of ?x . ?u :of ?x FILTER NOT EXISTS { ?x :p ?f } }",
            "SELECT * { ?x a :T . [] :of ?x FILTER NOT EXISTS { ?x :p :f1 } }",
            "SELECT * { ?x a :T . ?o ?of ?x FILTER(NOT EXISTS { ?x :p :f1 } && EXISTS { ?o :price ?c }) }",
            "SELECT * { ?x a :T . ?o :of ?x FILTER(NOT EXISTS { ?x :p :f1 } || ?o = :o1) }",
            "SELECT * { { SELECT DISTINCT ?f { ?p a :T ; :p ?f } } ?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f } }",
            "SELECT * { { SELECT DISTINCT ?x { ?x :p ?f } } ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :min ?m } }",
            "SELECT * { { SELECT ?x { ?y a :T OPTIONAL { ?x :min ?m } } } ?o :of ?x FILTER NOT EXISTS { ?x :p :f1 } }",
            "SELECT * { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?x :p ?f } OPTIONAL { ?o :price ?c } }",
            "SELECT * { ?o :price ?c OPTIONAL { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?x :p :f1 } } }",
            "SELECT * { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?x :p ?f FILTER NOT EXISTS { ?o :price ?c FILTER(?c > 6) } } }",
            "SELECT ?f (SUM(?c) AS ?n) { ?p :p ?f . ?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f } } GROUP BY ?f",
            "ASK { ?x a :T . ?o :of ?x FILTER NOT EXISTS { ?x :p ?f } }",
        ],
    )
}

/// The translation finds equal IRIs and blank nodes by their node.
fn oxigraph_agrees_on_equal_nodes(live: &mut Live) -> Outcome {
    let data = r#"
        @prefix : <http://example.org/> .
        :a :p :x , _:b , 1 , 01 , 1.0 , "1" , "x"@en , "x" , true ; :q :y .
        :c :p :x , :y , _:b , 1 , "x"@en , "x"@fr , false ; :q :a , 1e0 .
        :d :r :x , 01 , "x" , _:b ; :q _:b , :d .
        :x :s 5 . _:b :s 6 . :d :s 1 ; :t :d .
    "#;
    compare(
        live,
        data,
        &[
            "SELECT * { :a :p ?a . ?y :p ?b FILTER(?a = ?b) }",
            "SELECT * { ?x :p ?a . :c :p ?b FILTER(?a = ?b) }",
            "SELECT * { ?x :p ?a . ?y :r ?b FILTER(?b = ?a) }",
            "SELECT * { ?x :p ?a . ?y :p ?b FILTER(?a = ?b && ?x != ?y) }",
            "SELECT * { ?x :p ?a . ?y :r ?b FILTER(?a = ?b && isIRI(?b)) }",
            "SELECT * { :a :p ?a . ?b :s ?n FILTER(?a = ?b) }",
            "SELECT * { :a :p ?a . ?y :s ?b . ?y :q ?z FILTER(?b = ?a) }",
            "SELECT * { :a :p ?a . ?b :q ?b FILTER(?a = ?b) }",
            "SELECT * { ?a :q ?z . ?y :t ?b FILTER(?a = ?b) }",
            "SELECT * { [] :p ?a . [] :r ?b FILTER(?a = ?b) }",
            "SELECT * { :a :p ?a . ?y ?p ?b FILTER(?a = ?b && ?p != :r) }",
            "SELECT * { ?x :p ?a . ?y :r ?b . ?z :q ?c FILTER(?a = ?b && ?b = ?c) }",
            "SELECT * { :a :p ?a . ?y :p ?b FILTER(?a = ?b) OPTIONAL { ?b :s ?n } }",
            "SELECT ?b (COUNT(?a) AS ?n) { :a :p ?a . ?y :p ?b FILTER(?a = ?b) } GROUP BY ?b",
            "SELECT ?y ?s { ?y :q ?s { SELECT ?y (COUNT(?b) AS ?n) { :a :p ?a . ?y :p ?b FILTER(?a = ?b) } GROUP BY ?y } }",
            "SELECT DISTINCT ?a ?b { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) }",
            "SELECT * { ?y :q ?z FILTER(?y != :d) { SELECT ?y (COUNT(?b) AS ?n) { :a :p ?a . ?y :p ?b FILTER(?a = ?b) } GROUP BY ?y } }",
            "SELECT ?y { { :a :p ?a . ?y :p ?b FILTER(?a = ?b) } UNION { ?y :t ?b } }",
            "SELECT * { ?y :q ?z MINUS { :a :p ?a . ?y :p ?b FILTER(?a = ?b) } }",
            "ASK { :a :q ?a . ?y :p ?b FILTER(?a = ?b) }",
            "ASK { :d :t ?a . ?y :p ?b FILTER(?a = ?b) }",
        ],
    )
}

/// The translation evaluates the second group for the keys of the first one.
fn oxigraph_agrees_on_joins_of_groups(live: &mut Live) -> Outcome {
    let group = |keys: &str, aggregate: &str, inner: &str, having: &str| {
        format!("{{ SELECT {keys} ({aggregate}) {{ {inner} }} GROUP BY {keys} {having} }}")
    };
    let names = group("?s", "COUNT(?name) AS ?names", "?s :name ?name", "");
    let known = group("?s", "COUNT(?k) AS ?known", "?s :knows ?k", "");
    let knowing = group("?s", "COUNT(*) AS ?knowing", "?k :knows ?s", "");
    let ages = group("?a", "COUNT(*) AS ?n", "?s :age ?a", "");
    let heights = group("?a", "SAMPLE(?s) AS ?one", "?s :height ?a", "");
    let pairs = group(
        "?s ?k",
        "COUNT(*) AS ?pairs",
        "?s :knows ?k . ?k :name ?s2",
        "",
    );
    let older = group(
        "?s",
        "MAX(?a) AS ?max",
        "?s :age ?a FILTER(?a > 25)",
        "HAVING(MAX(?a) > 26)",
    );
    let same_ages = group("?a", "COUNT(?s) AS ?m", "?s :age ?a", "");
    let hidden = "{ SELECT (COUNT(*) AS ?hidden) { ?s :knows ?k } GROUP BY ?s }";
    let path = "?s :knows ?k FILTER EXISTS { ?k :knows+ ?z }";
    let friends = group("?s", "COUNT(?k) AS ?known", path, "");
    let path = "HAVING(EXISTS { ?s :knows+ ?z })";
    let friends_having = group("?s", "COUNT(?k) AS ?known", "?s :knows ?k", path);
    let queries = [
        "SELECT * { { SELECT ?s (COUNT(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(?x) AS ?m) { ?s :knows ?x } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(?m) AS ?n) { ?s :name ?m } GROUP BY ?s } { SELECT ?s (COUNT(?n) AS ?m) { ?s :knows ?n } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (SUM(?n) AS ?t) { ?s :age ?n } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(?x) AS ?t) { ?s :knows ?x FILTER(!BOUND(?n)) } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(?x) AS ?t) { ?s :knows ?x } GROUP BY ?s HAVING(!BOUND(?n)) } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COALESCE(?n, 'none') AS ?t) { ?s :knows ?x } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(?x) AS ?n) { ?s :knows ?x } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (SUM(?x) AS ?bad) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (AVG(?x) AS ?worse) (COUNT(DISTINCT STR(?x)) AS ?g) { ?s :label ?x } GROUP BY ?s } BIND(BOUND(?bad) AS ?b) }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s ?p (COUNT(*) AS ?c) { ?s ?p ?o } GROUP BY ?s ?p } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(DISTINCT ?p) AS ?c) { ?s ?p ?o } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(*) AS ?c) { ?s :knows ?k . ?k :knows ?l } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(*) AS ?c) { ?k :knows ?s . ?k :knows ?l . ?y :employs ?k } GROUP BY ?s } }".to_string(),
        "SELECT * { { SELECT ?s ?k (COUNT(*) AS ?n) { ?s :knows ?k } GROUP BY ?s ?k } { SELECT ?s ?k (COUNT(*) AS ?c) { ?z :employs ?s . ?s :knows ?k } GROUP BY ?s ?k } }".to_string(),
        "SELECT * { { SELECT ?s ?k (COUNT(*) AS ?n) { ?s :knows ?k } GROUP BY ?s ?k } { SELECT ?k ?s (COUNT(*) AS ?c) { ?k :knows ?s } GROUP BY ?s ?k } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(*) AS ?c) { ?s :knows ?x } GROUP BY ?s } ?s :knows ?x . ?x :name ?y FILTER(?c > 1 && ?n = 1) }".to_string(),
        "SELECT * { ?x :employs ?s { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(*) AS ?c) { ?s :knows ?x } GROUP BY ?s } } }".to_string(),
        "SELECT * { { SELECT ?s (SUM(?c + ?n) AS ?t) { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(*) AS ?c) { ?s :knows ?x } GROUP BY ?s } } GROUP BY ?s } ?s :age ?x }".to_string(),
        "SELECT * { ?x :employs ?s OPTIONAL { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (COUNT(*) AS ?c) { ?s :knows ?x } GROUP BY ?s HAVING(COUNT(*) > 1) } } }".to_string(),
        "SELECT * { { SELECT ?s (COUNT(*) AS ?n) { ?s :name ?x } GROUP BY ?s HAVING(COUNT(*) = 1) } { SELECT ?s (COUNT(*) AS ?c) { ?s :knows ?x } GROUP BY ?s } OPTIONAL { ?x :employs ?s } FILTER(!BOUND(?x) || ?n = ?c) }".to_string(),
        "SELECT * { { SELECT ?s (SAMPLE(?x) AS ?n) { ?s :name ?x } GROUP BY ?s } { SELECT ?s (MAX(?x) AS ?m) (MIN(?x) < 3 AS ?l) { ?s ?p ?x FILTER(ISNUMERIC(?x)) } GROUP BY ?s } FILTER(?m > 25 || ?l) }".to_string(),
        format!("SELECT * {{ {names} {known} }}"),
        format!("SELECT * {{ {names} {knowing} {known} }}"),
        format!("SELECT * {{ {names} {older} }}"),
        format!("SELECT * {{ {names} {pairs} }}"),
        format!("SELECT * {{ {pairs} {names} }}"),
        format!("SELECT * {{ {ages} {heights} }}"),
        format!("SELECT * {{ {ages} {same_ages} }}"),
        // Around the second group, only its own variables are bound.
        format!("SELECT * {{ {names} {{ {known} FILTER(BOUND(?names)) }} }}"),
        format!("SELECT * {{ {names} {{ {known} FILTER(!BOUND(?names)) }} }}"),
        format!("SELECT * {{ {names} {{ {known} BIND(:x AS ?iri) }} }}"),
        format!("SELECT * {{ {names} {{ {known} BIND(?known + 1 AS ?more) }} }}"),
        // The key of a group can be hidden, and another variable can have its name.
        format!("SELECT * {{ {names} {{ {hidden} BIND(:bob AS ?s) }} }}"),
        format!("SELECT * {{ {{ {hidden} BIND(:bob AS ?s) }} {names} }}"),
        format!("SELECT * {{ {names} {hidden} }}"),
        format!("SELECT * {{ {names} {friends} }}"),
        format!("SELECT * {{ {names} {friends_having} }}"),
        format!("SELECT * {{ {names} {known} ?s :age ?a FILTER(?known >= ?names) }}"),
        format!("SELECT ?s (?known + ?names AS ?sum) {{ {names} {known} }}"),
        format!("SELECT * {{ ?s :name ?name OPTIONAL {{ {names} {knowing} }} }}"),
        format!("SELECT * {{ ?s :name ?name FILTER NOT EXISTS {{ {names} {known} }} }}"),
        format!("SELECT * {{ ?s :name ?name MINUS {{ {names} {known} }} }}"),
        format!("SELECT * {{ {{ {names} {known} }} UNION {{ {names} {knowing} }} }}"),
    ];
    compare(
        live,
        PEOPLE,
        &queries.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

/// The translation puts the parts of these joins in another order.
fn oxigraph_agrees_on_joins_of_subqueries(live: &mut Live) -> Outcome {
    let ages = "{ SELECT ?s (MAX(?a) AS ?m) { ?s :age ?a } GROUP BY ?s }";
    let same = "{ SELECT ?a (COUNT(?s) AS ?n) { ?s :age ?a } GROUP BY ?a }";
    let pairs =
        "{ SELECT ?s ?a (COUNT(*) AS ?c) { ?s :age ?a OPTIONAL { ?s :knows ?k } } GROUP BY ?s ?a }";
    let known = "{ SELECT ?s ?k { ?s :name ?name OPTIONAL { ?s :knows ?k } } }";
    let queries = [
        format!("SELECT * {{ {ages} {same} {pairs} }}"),
        format!("SELECT * {{ {ages} {same} {pairs} FILTER(?m = ?a && ?c >= ?n) }}"),
        format!("SELECT * {{ {same} {ages} FILTER(?n < 2 || ?m > 26) }}"),
        format!("SELECT * {{ ?s a ?class {ages} FILTER(?m > 26) }}"),
        format!("SELECT * {{ ?s a ?class . ?s :name ?name {ages} {pairs} }}"),
        format!("SELECT * {{ {known} {ages} {pairs} FILTER(!BOUND(?k)) }}"),
        format!("SELECT * {{ {known} ?k :age ?a {ages} FILTER(BOUND(?k) && ?a != ?m) }}"),
        format!("SELECT * {{ {ages} {known} FILTER(EXISTS {{ ?s :knows ?k }} || ?m = 25) }}"),
        format!("SELECT * {{ {ages} VALUES ?m {{ 25 30 }} ?s :name ?name {pairs} }}"),
        format!("SELECT * {{ {ages} ?s :knows/:knows? ?o {pairs} FILTER(?undefined = 1 || ?m > 1) }}"),
        format!("SELECT * {{ ?s :name ?name OPTIONAL {{ {ages} {pairs} FILTER(?m = ?a) }} }}"),
        format!("SELECT * {{ {{ {ages} {pairs} }} UNION {{ {same} {known} FILTER(?n = 1) }} }}"),
        format!("SELECT * {{ {same} {{ SELECT ?a ?s {{ ?s :age ?a }} ORDER BY ?a ?s LIMIT 2 }} {ages} }}"),
    ];
    compare(
        live,
        PEOPLE,
        &queries.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

fn oxigraph_agrees_on_order_and_paging(live: &mut Live) -> Outcome {
    compare(
        live,
        PEOPLE,
        &[
            "SELECT ?n WHERE { ?s :name ?n } ORDER BY ?n",
            "SELECT ?n ?a WHERE { ?s :name ?n ; :age ?a } ORDER BY DESC(?a) ?n",
            "SELECT ?n ?a WHERE { ?s :name ?n OPTIONAL { ?s :active ?a } } ORDER BY ?a ?n",
            "SELECT ?n WHERE { ?s :name ?n } ORDER BY ?n LIMIT 2 OFFSET 1",
            "SELECT DISTINCT ?a WHERE { ?s :age ?a } ORDER BY ?a",
            "SELECT ?n WHERE { ?s :name ?n } ORDER BY STRLEN(?n) DESC(?n)",
            "SELECT ?s WHERE { ?s :height ?h } ORDER BY ?h",
        ],
    )
}

fn oxigraph_agrees_on_invalid_iris_and_extreme_values(live: &mut Live) -> Outcome {
    const REFERENCES: &str = "a[b #a#b 1a:b http://a[b http://h/#a#b //[::1]/x http://[::1]:80/x \
        a?x[y //h //h?a/../b a:b ./a:b //h:8a/x ?a:b %41 //u@h:1/a // /// a//b http://h:80 :: http://[1]/ http://[:::]/ //[1::2::3]/ //[1:2:3:4:5:6:7:8]/ \
        //[1:2:3:4:5:6:7:8:9]/ //[1:2:3:4:5:6:7::]/ //[::ffff:1.2.3.4]/ //[::256.1.1.1]/ //[12345::]/ \
        //[v1.a:b]/ //[v1]/ //[]/";
    let iris = format!(
        "BASE <http://example.org/d/x?q#f> SELECT ?r (IRI(?r) AS ?i) {{ VALUES ?r {{ {} }} }}",
        REFERENCES
            .split_whitespace()
            .map(|reference| format!("\"{reference}\""))
            .collect::<Vec<_>>()
            .join(" ")
    );
    compare(
        live,
        PEOPLE,
        &[
            &iris,
            "SELECT ?v (?v != \"text\" AS ?r) {
                VALUES ?v { \"10000-01-01T00:00:00Z\"^^xsd:dateTime \"-0044-03-15T00:00:00\"^^xsd:dateTime
                    \"12000-02-29T00:00:00Z\"^^xsd:dateTime \"11000-02-29T00:00:00Z\"^^xsd:dateTime
                    \"010000-01-01T00:00:00Z\"^^xsd:dateTime \"999-01-01T00:00:00Z\"^^xsd:dateTime } }",
            "SELECT ?v (xsd:string(?v) AS ?r) {
                VALUES ?v { \"1e999\"^^xsd:double \"-1e999\"^^xsd:double \"1e-999\"^^xsd:double
                    \"INF\"^^xsd:double \"-INF\"^^xsd:double \"NaN\"^^xsd:double } }",
        ],
    )
}

fn oxigraph_agrees_on_the_characters_and_authorities_of_iris(live: &mut Live) -> Outcome {
    const AUTHORITIES: &str = "http://\u{e9}/ http://a@b@c/ http://h:80:90/ http://a:b:c@h/ \
        http://h:x/ http:///a http:a http: urn: urn:a:b mailto:a@b file:///a http://h:/ \
        http://@h/ http://%41/ http://%4/ http://h/%e x:// x:/ x:/a x://a?b http://h/a'b \
        http://\u{e000}/";
    // The first and last characters of the ranges in RFC 3987.
    const CHARACTERS: &str = "\u{7f}\u{80}\u{9f}\u{a0}\u{200e}\u{d7ff}\u{e000}\u{f8ff}\u{f900}\
        \u{fdcf}\u{fdd0}\u{fdef}\u{fdf0}\u{ffef}\u{fff0}\u{ffff}\u{10000}\u{1fffd}\u{1fffe}\
        \u{1ffff}\u{20000}\u{dfffd}\u{dffff}\u{e0000}\u{e0fff}\u{e1000}\u{efffd}\u{effff}\
        \u{f0000}\u{ffffd}\u{ffffe}\u{100000}\u{10fffd}\u{10ffff}";
    let mut iris: Vec<_> = AUTHORITIES.split_whitespace().map(String::from).collect();
    for character in CHARACTERS.chars() {
        for before in ["http://h/", "http://h/?", "http://h/#", "http://h/?a#"] {
            iris.push(format!("{before}{character}"));
        }
    }
    let values: Vec<_> = iris.iter().map(|iri| format!("\"{iri}\"")).collect();
    compare(
        live,
        PEOPLE,
        &[&format!(
            "SELECT ?r (IRI(?r) AS ?i) {{ VALUES ?r {{ {} }} }}",
            values.join(" ")
        )],
    )
}
