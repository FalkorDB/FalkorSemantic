//! The live behavioural suite: every case runs against `FalkorDB` with the
//! module loaded and checks an exact result.
//!
//! ```bash
//! ./scripts/run-e2e-tests.sh
//! ```
//!
//! builds the module, starts a server of its own and runs all cases. "Live
//! behaviour gate" in `CONTRIBUTING.md` says how to add a case, how to change
//! the list of known failures and how to debug against your own server.

// A case that is missing from the lists below would never run.
#![deny(dead_code)]

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select, turtle_triples};
use falkorsemantic_e2e_tests::suite::{self, check_eq, Case, Failure, Live};
use falkorsemantic_e2e_tests::w3c;
use redis::RedisResult;

mod acl;
mod differential;
mod export;
mod expressions;
mod groups;
mod http;
mod import_regressions;
mod infer;
mod known_failures;
mod n3;
mod parallel;
mod persistence;
mod rdfa;
mod remote;
mod required_cases;
mod result_limit;
mod round_trip;
mod service;
mod triple_terms;
mod validate;
mod w3c_expectations;

type Outcome = Result<(), Failure>;

const RDF_TYPE: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
const XSD_INTEGER: &str = "<http://www.w3.org/2001/XMLSchema#integer>";

/// Checks that something is there.
const SMOKE: &[Case] = cases![Smoke:
    test_module_version,
    test_command_exists,
];

const BEHAVIOUR: &[Case] = cases![Behaviour:
    // RDF.PARSE
    test_parse_accepts_all_formats,
    test_parse_rejects_what_insert_rejects,
    test_parse_resolves_iris_with_the_base,
    test_parse_does_not_fetch_contexts,
    test_parse_of_large_data_does_not_block_other_clients,
    test_parse_limits_large_data,
    test_parse_ntriples_data,
    test_parse_with_literal,
    test_parse_with_typed_literal,
    test_parse_with_language_tag,
    test_parse_multiple_triples,
    test_parse_blank_nodes,
    test_parse_no_args_returns_error,
    test_parse_empty_string,
    test_parse_unicode_content,
    test_parse_many_triples,
    test_parse_large_literal,
    test_concurrent_parse_commands,
    // RDF.INSERT
    test_insert_small_dataset,
    test_insert_turtle_format,
    test_insert_turtle_escaped_local_name,
    test_insert_turtle_character_escapes,
    test_insert_turtle_unescaped_slash_is_rejected,
    test_insert_format_autodetect,
    test_insert_with_blank_nodes,
    test_insert_with_language_tags,
    test_insert_atomic,
    test_insert_skolemize_gives_stable_iris,
    test_insert_skolemize_keeps_list_statements,
    test_insert_skolemize_errors_write_nothing,
    test_insert_missing_graph_key,
    test_insert_invalid_format,
    test_bulk_insert_1000_triples,
    test_bulk_insert_10000_triples,
    test_bulk_insert_complex_graph,
    // RDF.NAMESPACES
    test_namespaces_add,
    test_namespaces_add_multiple,
    test_namespaces_list,
    test_namespaces_remove,
    test_namespaces_invalid_prefix,
    test_namespaces_invalid_uri,
    test_namespaces_persistence,
    // RDF.DELETE
    test_delete_specific_triple,
    test_delete_by_subject_wildcard,
    test_delete_by_predicate_wildcard,
    test_delete_by_object_wildcard,
    test_delete_with_orphans,
    test_delete_orphans_only_removes_safe_affected_endpoints,
    test_delete_updates_literal_properties_and_type_labels,
    test_delete_literal_with_language,
    test_delete_typed_literal,
    test_delete_nonexistent_graph,
    test_delete_invalid_pattern,
    test_delete_no_matches,
    // RDF.QUERY
    test_query_inserted_literals_and_variable_predicates,
    test_construct_preserves_terms_and_default_graph,
    test_construct_solution_sequence_and_blank_nodes,
    test_deep_queries_are_errors,
    test_query_addition_filter,
    test_query_multiplication_filter,
    test_query_not_in_filter,
    test_query_substr,
    test_query_concat,
    test_query_replace,
    test_query_lang_filter,
    test_query_is_literal,
    test_query_is_iri,
    test_query_filter_exists,
    test_query_filter_not_exists,
    test_query_bind_ucase,
    test_query_bind_str_function,
    test_query_values_single_variable,
    test_query_values_multi_variable,
];

fn main() -> ExitCode {
    let w3c = match w3c::suite(&w3c_expectations::EXPECTATIONS) {
        Ok(suite) => suite,
        Err(e) => {
            eprintln!("error: cannot read the W3C tests: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cases: Vec<_> = [
        SMOKE,
        BEHAVIOUR,
        n3::CASES,
        rdfa::CASES,
        round_trip::CASES,
        infer::CASES,
        triple_terms::CASES,
        validate::CASES,
        export::CASES,
        expressions::CASES,
        groups::CASES,
        differential::CASES,
        acl::SMOKE,
        acl::BEHAVIOUR,
        http::BEHAVIOUR,
        remote::BEHAVIOUR,
        service::BEHAVIOUR,
        parallel::BEHAVIOUR,
        persistence::BEHAVIOUR,
        result_limit::BEHAVIOUR,
    ]
    .into_iter()
    .chain(import_regressions::GROUPS.iter().copied())
    .flatten()
    .copied()
    .chain(w3c.cases.iter().copied())
    .collect();
    let known = [known_failures::KNOWN_FAILURES, &w3c.known].concat();
    suite::run(&cases, &known, required_cases::NAMES, |verdicts| {
        w3c.check_report(verdicts)
    })
}

// ============================================================================
// Smoke checks
// ============================================================================

fn test_module_version(live: &mut Live) -> Outcome {
    let modules: Vec<std::collections::HashMap<String, redis::Value>> =
        live.send(redis::cmd("MODULE").arg("LIST"))?;
    let text = |value: &str| redis::Value::BulkString(value.into());
    let version = modules
        .iter()
        .find(|m| m.get("name") == Some(&text("falkorsemantic")))
        .and_then(|m| m.get("ver"));
    check_eq("module version", &Some(&redis::Value::Int(1)), &version)
}

fn test_command_exists(live: &mut Live) -> Outcome {
    let info: Vec<Option<Vec<redis::Value>>> =
        live.send(redis::cmd("COMMAND").arg("INFO").arg("RDF.PARSE"))?;
    check_eq(
        "RDF.PARSE is registered",
        &true,
        &matches!(&info[..], [Some(_)]),
    )
}

fn parse_replies_ok(live: &mut Live, data: &str) -> Outcome {
    let reply: String = live.send(redis::cmd("RDF.PARSE").arg(data))?;
    check_eq("reply", &"OK", &reply.as_str())
}

fn parse(live: &mut Live, data: &str, options: &[&str]) -> Result<String, Failure> {
    live.send(redis::cmd("RDF.PARSE").arg(data).arg(options))
}

fn test_parse_accepts_all_formats(live: &mut Live) -> Outcome {
    let keys: i64 = live.send(&redis::cmd("DBSIZE"))?;
    for (format, data) in [
        ("turtle", "@prefix : <urn:> . :s :p 1, 2 ."),
        ("ntriples", "<urn:s> <urn:p> \"o\"@en ."),
        ("nquads", "<urn:s> <urn:p> <urn:o> <urn:g> ."),
        ("trig", "<urn:g> { <urn:s> <urn:p> _:o }"),
        (
            "rdfxml",
            "<rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#' xmlns:e='urn:e:'>
             <rdf:Description rdf:about='urn:s'><e:p>o</e:p></rdf:Description></rdf:RDF>",
        ),
        ("jsonld", "{\"@id\": \"urn:s\", \"urn:p\": 1}"),
        ("n3", "{ <urn:a> <urn:p> ?x } => { ?x <urn:p> <urn:a> } ."),
        (
            "rdfa",
            "<!DOCTYPE html><p about='urn:s' property='urn:p'>o</p>",
        ),
    ] {
        check_eq(
            format,
            &"OK",
            &parse(live, data, &["FORMAT", format])?.as_str(),
        )?;
        if format != "n3" {
            check_eq(
                &format!("detected {format}"),
                &"OK",
                &parse(live, data, &[])?.as_str(),
            )?;
        }
    }
    check_eq("keys", &keys, &live.send(&redis::cmd("DBSIZE"))?)
}

fn test_parse_rejects_what_insert_rejects(live: &mut Live) -> Outcome {
    let keys: i64 = live.send(&redis::cmd("DBSIZE"))?;
    for (data, options) in [
        ("this is not rdf <<<", &[][..]),
        ("<urn:s> <urn:p> <urn:o>", &[]),
        ("@prefix : <urn:> . :s :p \"open .", &["FORMAT", "turtle"]),
        ("<urn:s> <urn:p> 1 .", &["FORMAT", "ntriples"]),
        (
            "<urn:s> <urn:p> <urn:o> <urn:g> <urn:h> .",
            &["FORMAT", "nquads"],
        ),
        ("<urn:g> { <urn:s> <urn:p> }", &["FORMAT", "trig"]),
        ("<rdf:RDF>", &["FORMAT", "rdfxml"]),
        ("{\"@id\": 1}", &["FORMAT", "jsonld"]),
        ("{ <urn:a> <urn:p> ", &["FORMAT", "n3"]),
        ("", &["FORMAT", "unknown"]),
        ("", &["BASE", "relative"]),
        ("", &["OTHER"]),
        // The second line is invalid, and the message has to tell so.
        (
            "<urn:s> <urn:p> <urn:o> .\n<urn:s> <urn:p> .",
            &["FORMAT", "ntriples"],
        ),
    ] {
        let mut errors = Vec::new();
        for command in ["RDF.PARSE", "RDF.INSERT"] {
            let mut command = redis::cmd(command);
            if errors.len() == 1 {
                command.arg(live.graph());
            }
            match live.send::<redis::Value>(command.arg(data).arg(options)) {
                Err(Failure::Wrong(message)) => errors.push(message),
                Err(failure) => return Err(failure),
                Ok(reply) => return Err(Failure::Wrong(format!("{data}: got {reply:?}"))),
            }
        }
        check_eq(data, &errors[1], &errors[0])?;
    }
    live.expect_error(&redis::cmd("RDF.PARSE"))?;
    check_eq("keys", &keys, &live.send(&redis::cmd("DBSIZE"))?)
}

fn test_parse_resolves_iris_with_the_base(live: &mut Live) -> Outcome {
    let data = "<s> <p> <o> .";
    let mut without = redis::cmd("RDF.PARSE");
    live.expect_error(without.arg(data))?;
    let reply = parse(live, data, &["base", "http://example.org/"])?;
    check_eq("reply", &"OK", &reply.as_str())
}

/// Without a key, no permission says that the user may let the server contact another one.
fn test_parse_does_not_fetch_contexts(live: &mut Live) -> Outcome {
    // The server may fetch this one.
    let data = "{\"@context\": \"http://example.org/context/gone\"}";
    match parse(live, data, &["FORMAT", "jsonld"]) {
        Err(Failure::Wrong(message)) => check_eq(
            &message,
            &true,
            &message.contains("does not fetch JSON-LD contexts"),
        ),
        other => Err(Failure::Wrong(format!("expected an error, got {other:?}"))),
    }
}

/// N-Triples of almost the maximum size
fn large_triples() -> String {
    (0..30_000)
        .map(|n| format!("<urn:s{n}> <urn:p{}> \"{n}\" .\n", n % 20))
        .collect()
}

fn test_parse_of_large_data_does_not_block_other_clients(live: &mut Live) -> Outcome {
    let valid = large_triples();
    let invalid = format!("{valid}<urn:s> <urn:p> .");
    // The first replies can come before the server has the data, so there must be several.
    const MIN_PINGS: usize = 5;
    for (data, is_valid) in [(valid, true), (invalid, false)] {
        let mut connection = live.connect()?;
        let start = Instant::now();
        let (reply, longest, pings) = thread::scope(|scope| {
            let check = scope.spawn(move || {
                redis::cmd("RDF.PARSE")
                    .arg(data)
                    .arg(&["FORMAT", "ntriples"])
                    .query::<String>(&mut connection)
            });
            let mut longest = Duration::ZERO;
            let mut pings = 0;
            while !check.is_finished() {
                let start = Instant::now();
                live.send::<String>(&redis::cmd("PING"))?;
                longest = longest.max(start.elapsed());
                pings += 1;
            }
            let reply = check.join().expect("client thread panicked");
            Ok::<_, Failure>((reply, longest, pings))
        })?;
        let all = start.elapsed();
        match reply {
            Ok(reply) if is_valid => check_eq("reply", &"OK", &reply.as_str())?,
            Err(error) if !is_valid && error.to_string().contains("line 30001") => (),
            reply => return Err(Failure::Wrong(format!("valid: {is_valid}, got {reply:?}"))),
        }
        if longest > all / 2 || pings < MIN_PINGS {
            return Err(Failure::Wrong(format!(
                "another client waited {longest:?} of {all:?}, and had {pings} replies"
            )));
        }
    }
    Ok(())
}

fn test_parse_limits_large_data(live: &mut Live) -> Outcome {
    // A transaction needs the result at once.
    let small = "<urn:s> <urn:p> <urn:o> .\n".repeat(600);
    let large = small.repeat(2);
    let script = "return redis.call('RDF.PARSE', ARGV[1])";
    let mut eval = redis::cmd("EVAL");
    let reply: String = live.send(eval.arg(script).arg(0).arg(&small))?;
    check_eq("small data in a script", &"OK", &reply.as_str())?;
    let mut eval = redis::cmd("EVAL");
    live.expect_error(eval.arg(script).arg(0).arg(&large))?;
    check_eq("large data", &"OK", &parse(live, &large, &[])?.as_str())?;
    let mut parse_too_large = redis::cmd("RDF.PARSE");
    let too_large = format!("{small}#{}", "x".repeat(1024 * 1024));
    live.expect_error(parse_too_large.arg(too_large))?;
    // The size of the base IRI counts too.
    let base = format!("urn:{}", "x".repeat(1024 * 1024));
    let mut parse_long_base = redis::cmd("RDF.PARSE");
    live.expect_error(parse_long_base.arg(&small).arg("BASE").arg(base))?;
    // Each number in a list is two statements, which need much more memory than the text.
    let list = format!("<urn:s> <urn:p> ({}) .", "1 ".repeat(500_000));
    for format in ["n3", "turtle"] {
        let mut parse_list = redis::cmd("RDF.PARSE");
        parse_list.arg(&list).arg(&["FORMAT", format]);
        match live.send::<String>(&parse_list) {
            Err(Failure::Wrong(message)) if message.contains("too many statements") => {}
            reply => return Err(Failure::Wrong(format!("{format} list: got {reply:?}"))),
        }
    }

    // Small RDFa with a statement for each pair of a property and an element
    let rdfa = |properties: usize, elements: usize| {
        let properties: String = (0..properties).map(|n| format!("a:{n} ")).collect();
        let elements: String = (0..elements)
            .map(|n| format!("<a about='b:{n}'></a>"))
            .collect();
        format!("<div about='urn:s' rel='{properties}'>{elements}</div>")
    };
    let options = ["FORMAT", "rdfa"];
    let script_with_format = "return redis.call('RDF.PARSE', ARGV[1], 'FORMAT', 'rdfa')";
    for (properties, elements, is_valid_in_script) in [(10, 10, true), (300, 300, false)] {
        let data = rdfa(properties, elements);
        check_eq("RDFa", &"OK", &parse(live, &data, &options)?.as_str())?;
        let mut eval = redis::cmd("EVAL");
        eval.arg(script_with_format).arg(0).arg(&data);
        if is_valid_in_script {
            check_eq(
                "RDFa in a script",
                &"OK",
                &live.send::<String>(&eval)?.as_str(),
            )?;
        } else {
            live.expect_error(&eval)?;
        }
    }
    let mut parse_rdfa = redis::cmd("RDF.PARSE");
    live.expect_error(parse_rdfa.arg(rdfa(500, 450)).arg(&options))?;

    // Turtle that looks like HTML, with terms that are too large for the main thread. The error for
    // the relative IRI needs all of it.
    let html = format!("<html> <urn:{}> {}1 .", "p".repeat(2048), "1, ".repeat(600));
    let mut parse_html = redis::cmd("RDF.PARSE");
    match live.send::<String>(parse_html.arg(&html)) {
        Err(Failure::Wrong(message))
            if message.contains("base IRI") || message.contains("No scheme") => {}
        reply => return Err(Failure::Wrong(format!("relative <html>: got {reply:?}"))),
    }
    let mut parse_html = redis::cmd("RDF.PARSE");
    let options = ["BASE", "http://example.org/"];
    let reply: String = live.send(parse_html.arg(&html).arg(&options))?;
    check_eq("<html> with a base IRI", &"OK", &reply.as_str())?;
    let mut eval = redis::cmd("EVAL");
    live.expect_error(eval.arg(script).arg(0).arg(&html))?;

    // RDF/XML whose names are too large for the main thread
    let xml = format!(
        "<r:RDF xmlns:r='http://www.w3.org/1999/02/22-rdf-syntax-ns#' xmlns:e='urn:e:{}'>\
         <r:Description r:about='urn:s'>{}</r:Description></r:RDF>",
        "p".repeat(4096),
        "<e:p>1</e:p>".repeat(200)
    );
    // JSON-LD that copies its context for each value
    let terms: String = (0..300).map(|n| format!(r#","t{n}":"urn:{n}""#)).collect();
    let values = vec![r#"{"t0":1}"#; 800].join(",");
    let json = format!(
        r#"{{"@context":{{"t":{{"@id":"urn:t","@context":{{}}}}{terms}}},"t":[{values}]}}"#
    );
    let any_format = "return redis.call('RDF.PARSE', ARGV[1], 'FORMAT', ARGV[2])";
    for (format, data) in [("rdfxml", &xml), ("jsonld", &json)] {
        let reply = parse(live, data, &["FORMAT", format])?;
        check_eq(format, &"OK", &reply.as_str())?;
        let mut eval = redis::cmd("EVAL");
        live.expect_error(eval.arg(any_format).arg(0).arg(data).arg(format))?;
    }

    // A small document can refer to a large context.
    let gone = "\"@context\": \"http://example.org/context/gone\"";
    for (data, is_valid) in [
        ("{\"@context\": {\"p\": \"urn:p\"}, \"@id\": \"urn:s\", \"p\": 1}".into(), true),
        // This is only text.
        (
            format!("{{\"@id\": \"urn:s\", \"urn:p\": {{\"@type\": \"@json\", \"@value\": {{{gone}}}}}}}"),
            true,
        ),
        (format!("{{{gone}, \"@id\": \"urn:s\", \"p\": 1}}"), false),
    ] {
        let mut eval = redis::cmd("EVAL");
        let reply = live.send::<String>(eval.arg(script).arg(0).arg(&data));
        match reply {
            Ok(_) if is_valid => (),
            Err(Failure::Wrong(message))
                if !is_valid && message.contains("no JSON-LD contexts") => {}
            reply => return Err(Failure::Wrong(format!("{data}: got {reply:?}"))),
        }
    }

    let data = large_triples();
    let replies = thread::scope(|scope| {
        let clients: Vec<_> = (0..8)
            .map(|_| {
                let mut connection = live.connect()?;
                let data = &data;
                Ok(scope.spawn(move || {
                    redis::cmd("RDF.PARSE")
                        .arg(data)
                        .query::<String>(&mut connection)
                }))
            })
            .collect::<Result<_, Failure>>()?;
        let join = |client: thread::ScopedJoinHandle<'_, _>| client.join().expect("no panic");
        Ok::<Vec<RedisResult<String>>, Failure>(clients.into_iter().map(join).collect())
    })?;
    let accepted = replies.iter().filter(|reply| reply.is_ok()).count();
    let refused = |error: &redis::RedisError| error.to_string().contains("Try again later");
    if accepted == 0 || !replies.iter().all(|r| r.as_ref().err().is_none_or(refused)) {
        return Err(Failure::Wrong(format!("replies: {replies:?}")));
    }
    // The places are free again.
    check_eq("reply", &"OK", &parse(live, &large, &[])?.as_str())
}

fn test_parse_ntriples_data(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        "<http://example.org/subject> <http://example.org/predicate> <http://example.org/object> .",
    )
}

fn test_parse_with_literal(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        r#"<http://example.org/person/1> <http://example.org/name> "John Doe" ."#,
    )
}

fn test_parse_with_typed_literal(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        r#"<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> ."#,
    )
}

fn test_parse_with_language_tag(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        r#"<http://example.org/book/1> <http://example.org/title> "Le Petit Prince"@fr ."#,
    )
}

fn test_parse_multiple_triples(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        r#"<http://example.org/s1> <http://example.org/p> <http://example.org/o1> .
<http://example.org/s2> <http://example.org/p> <http://example.org/o2> .
<http://example.org/s3> <http://example.org/p> "value" ."#,
    )
}

fn test_parse_blank_nodes(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        "_:b1 <http://example.org/p> _:b2 .\n_:b2 <http://example.org/p> <http://example.org/o> .",
    )
}

fn test_parse_no_args_returns_error(live: &mut Live) -> Outcome {
    live.expect_error(&redis::cmd("RDF.PARSE"))
}

fn test_parse_empty_string(live: &mut Live) -> Outcome {
    parse_replies_ok(live, "")
}

fn test_parse_unicode_content(live: &mut Live) -> Outcome {
    parse_replies_ok(
        live,
        r#"<http://example.org/s> <http://example.org/p> "日本語テスト" ."#,
    )
}

fn test_parse_many_triples(live: &mut Live) -> Outcome {
    let triples: String = (0..1000)
        .map(|i| format!("<http://example.org/s{i}> <http://example.org/p> <urn:o{i}> .\n"))
        .collect();
    parse_replies_ok(live, &triples)
}

fn test_parse_large_literal(live: &mut Live) -> Outcome {
    let text = "x".repeat(100_000);
    parse_replies_ok(live, &format!("<urn:s> <urn:p> \"{text}\" ."))
}

fn test_concurrent_parse_commands(live: &mut Live) -> Outcome {
    let clients = (0..10)
        .map(|_| live.connect())
        .collect::<Result<Vec<_>, _>>()?;
    let threads: Vec<_> = clients
        .into_iter()
        .map(|mut client| {
            thread::spawn(move || -> RedisResult<String> {
                redis::cmd("RDF.PARSE")
                    .arg("<urn:s> <urn:p> 1 .")
                    .query(&mut client)
            })
        })
        .collect();
    let replies: Vec<_> = threads.into_iter().map(thread::JoinHandle::join).collect();
    for reply in replies {
        let reply = reply.expect("client thread panicked")?;
        check_eq("reply", &"OK", &reply.as_str())?;
    }
    Ok(())
}

// ============================================================================
// RDF.INSERT
// ============================================================================

fn test_insert_small_dataset(live: &mut Live) -> Outcome {
    let ntriples = r#"<http://example.org/person/1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/1> <http://example.org/name> "Alice" .
<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/2> <http://example.org/name> "Bob" .
<http://example.org/person/2> <http://example.org/knows> <http://example.org/person/1> ."#;
    let counters = live.insert(ntriples, &["FORMAT", "ntriples"])?;
    check_eq("triples, statements, errors", &[6, 2, 0], &counters)?;

    let (alice, bob) = (
        "<http://example.org/person/1>",
        "<http://example.org/person/2>",
    );
    let age = format!("\"30\"^^{XSD_INTEGER}");
    live.expect_statements(&[
        [alice, RDF_TYPE, "<http://example.org/Person>"],
        [alice, "<http://example.org/name>", "\"Alice\""],
        [alice, "<http://example.org/age>", &age],
        [bob, RDF_TYPE, "<http://example.org/Person>"],
        [bob, "<http://example.org/name>", "\"Bob\""],
        [bob, "<http://example.org/knows>", alice],
    ])
}

fn test_insert_turtle_format(live: &mut Live) -> Outcome {
    let turtle = r#"@prefix ex: <http://example.org/> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .

<http://example.org/person/1> rdf:type ex:Person ;
            ex:name "Charlie" ;
            ex:email "charlie@example.org" ."#;
    let counters = live.insert(turtle, &["FORMAT", "turtle"])?;
    check_eq("triples, statements, errors", &[3, 1, 0], &counters)?;

    let charlie = "<http://example.org/person/1>";
    live.expect_statements(&[
        [charlie, RDF_TYPE, "<http://example.org/Person>"],
        [charlie, "<http://example.org/name>", "\"Charlie\""],
        [
            charlie,
            "<http://example.org/email>",
            "\"charlie@example.org\"",
        ],
    ])
}

fn test_insert_turtle_escaped_local_name(live: &mut Live) -> Outcome {
    let turtle = r"@prefix ex: <http://example.org/> . ex:person\/1 ex:knows ex:person\/2 .";
    let counters = live.insert(turtle, &["FORMAT", "turtle"])?;
    check_eq("triples, statements, errors", &[1, 1, 0], &counters)?;
    live.expect_statements(&[[
        "<http://example.org/person/1>",
        "<http://example.org/knows>",
        "<http://example.org/person/2>",
    ]])
}

fn test_insert_turtle_character_escapes(live: &mut Live) -> Outcome {
    let turtle = r#"<urn:\u00e9> <urn:p> "y\u00e9\U0001F600 \b\f\\u00e9" .
                    [ <urn:q> "only a property list" ] ."#;
    let counters = live.insert(turtle, &["FORMAT", "turtle"])?;
    check_eq("triples, statements, errors", &[2, 2, 0], &counters)?;
    live.expect(
        "SELECT ?s ?o { ?s <urn:p> ?o }",
        &select(&["s", "o"], &[["<urn:é>", "\"yé😀 \u{8}\u{c}\\\\u00e9\""]]),
    )?;
    let mut command = redis::cmd("RDF.INSERT");
    command
        .arg(live.graph())
        .arg(r#"<urn:s> <urn:p> "\u00g9" ."#)
        .arg("FORMAT")
        .arg("turtle");
    live.expect_error(&command)
}

/// Turtle allows `/` in a local name only when it is escaped.
fn test_insert_turtle_unescaped_slash_is_rejected(live: &mut Live) -> Outcome {
    let mut command = redis::cmd("RDF.INSERT");
    command
        .arg(live.graph())
        .arg("@prefix ex: <http://example.org/> . ex:person/1 ex:knows ex:b .")
        .arg("FORMAT")
        .arg("turtle");
    live.expect_error(&command)
}

fn test_insert_format_autodetect(live: &mut Live) -> Outcome {
    let ntriples = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";
    let counters = live.insert(ntriples, &[])?;
    check_eq("triples, statements, errors", &[1, 1, 0], &counters)?;
    live.expect_statements(&[[
        "<http://example.org/s>",
        "<http://example.org/p>",
        "<http://example.org/o>",
    ]])
}

fn test_insert_with_blank_nodes(live: &mut Live) -> Outcome {
    let ntriples = r#"_:b1 <http://example.org/name> "Anonymous" .
_:b1 <http://example.org/knows> _:b2 .
_:b2 <http://example.org/name> "Secret Friend" ."#;
    let counters = live.insert(ntriples, &[])?;
    check_eq("triples, statements, errors", &[3, 2, 0], &counters)?;
    live.expect_statements(&[
        ["_:x", "<http://example.org/name>", "\"Anonymous\""],
        ["_:x", "<http://example.org/knows>", "_:y"],
        ["_:y", "<http://example.org/name>", "\"Secret Friend\""],
    ])
}

fn test_insert_with_language_tags(live: &mut Live) -> Outcome {
    let ntriples = r#"<http://example.org/book/1> <http://example.org/title> "The Little Prince"@en .
<http://example.org/book/1> <http://example.org/title> "Le Petit Prince"@fr .
<http://example.org/book/1> <http://example.org/title> "Der kleine Prinz"@de ."#;
    let counters = live.insert(ntriples, &[])?;
    check_eq("triples, statements, errors", &[3, 1, 0], &counters)?;

    let (book, title) = ("<http://example.org/book/1>", "<http://example.org/title>");
    live.expect_statements(&[
        [book, title, "\"The Little Prince\"@en"],
        [book, title, "\"Le Petit Prince\"@fr"],
        [book, title, "\"Der kleine Prinz\"@de"],
    ])
}

fn test_insert_atomic(live: &mut Live) -> Outcome {
    let ntriples = r#"<http://example.org/s1> <http://example.org/p> <http://example.org/o1> .
<http://example.org/s1> <http://example.org/q> "one" ."#;
    let counters = live.insert(ntriples, &["ATOMIC"])?;
    check_eq("triples, statements, errors", &[2, 1, 0], &counters)?;
    live.expect_statements(&[
        [
            "<http://example.org/s1>",
            "<http://example.org/p>",
            "<http://example.org/o1>",
        ],
        [
            "<http://example.org/s1>",
            "<http://example.org/q>",
            "\"one\"",
        ],
    ])
}

const GENID: &str = "https://example.org/.well-known/genid/";

fn test_insert_skolemize_gives_stable_iris(live: &mut Live) -> Outcome {
    let turtle = "_:a <urn:name> 'Alice' ; <urn:address> [ <urn:city> 'Oslo' ] .";
    let relabelled = "_:x <urn:city> 'Oslo' . _:y <urn:address> _:x ; <urn:name> 'Alice' .";
    let trig = format!("{turtle} <urn:g> {{ [] <urn:in> 1 }}");
    live.insert(turtle, &["FORMAT", "turtle", "SKOLEMIZE", GENID])?;
    let all = "SELECT ?s ?p ?o { ?s ?p ?o }";
    let first = live.query(all)?;
    // A repeated statement is stored once, but counts as read.
    let repeated = format!("_:x <urn:city> 'Oslo' . {relabelled}");
    let counts = live.insert(&repeated, &["FORMAT", "turtle", "SKOLEMIZE", GENID])?;
    check_eq("statements read", &4, &counts[0])?;
    live.insert(&trig, &["FORMAT", "trig", "ATOMIC", "SKOLEMIZE", GENID])?;
    live.expect(all, &first)?;
    live.expect(
        "SELECT (COUNT(DISTINCT ?s) AS ?n) { ?s ?p ?o FILTER(isIRI(?s)) }",
        &select(&["n"], &[[format!("\"2\"^^{XSD_INTEGER}")]]),
    )?;
    live.expect(
        "ASK { GRAPH <urn:g> { ?s <urn:in> 1 } FILTER(isIRI(?s)) }",
        &ask(true),
    )?;

    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT WHERE { ?s ?p ?o }")
        .arg(&["DESKOLEMIZE", GENID]);
    let exported: String = live.send(&command)?;
    check_eq("IRIs for blank nodes", &false, &exported.contains(GENID))?;
    let canonical = |turtle: &str| {
        let mut graph: oxrdf::Graph = turtle_triples(turtle)
            .map_err(Failure::Wrong)?
            .into_iter()
            .collect();
        graph.canonicalize(oxrdf::graph::CanonicalizationAlgorithm::Unstable);
        Ok::<_, Failure>(
            graph
                .to_string()
                .lines()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>(),
        )
    };
    check_eq("export", &canonical(turtle)?, &canonical(&exported)?)
}

fn test_insert_skolemize_keeps_list_statements(live: &mut Live) -> Outcome {
    let list = "<urn:s> <urn:p> (1 2 2) .";
    for _ in 0..2 {
        live.insert(list, &["FORMAT", "turtle", "SKOLEMIZE", GENID])?;
    }
    let rdf = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>";
    live.expect(
        &format!("{rdf} SELECT (COUNT(*) AS ?n) {{ <urn:s> <urn:p>/rdf:rest*/rdf:first ?v }}"),
        &select(&["n"], &[[format!("\"3\"^^{XSD_INTEGER}")]]),
    )?;
    live.expect(
        &format!("{rdf} SELECT (COUNT(*) AS ?n) {{ ?s rdf:rest ?o }}"),
        &select(&["n"], &[[format!("\"3\"^^{XSD_INTEGER}")]]),
    )
}

fn test_insert_skolemize_errors_write_nothing(live: &mut Live) -> Outcome {
    live.create()?;
    let cycle = "<urn:s> <urn:p> 1 . _:a <urn:p> _:b . _:b <urn:p> _:a .";
    for (data, base) in [(cycle, GENID), ("[] <urn:p> 1 .", "genid"), ("", "")] {
        let mut command = redis::cmd("RDF.INSERT");
        command
            .arg(live.graph())
            .arg(data)
            .arg(&["FORMAT", "turtle", "SKOLEMIZE", base]);
        live.expect_error(&command)?;
    }
    live.expect("ASK { ?s ?p ?o }", &ask(false))?;
    let mut select = redis::cmd("RDF.QUERY");
    select
        .arg(live.graph())
        .arg("SELECT * { ?s ?p ?o }")
        .arg(&["DESKOLEMIZE", GENID]);
    live.expect_error(&select)
}

fn test_insert_missing_graph_key(live: &mut Live) -> Outcome {
    live.expect_error(&redis::cmd("RDF.INSERT"))
}

fn test_insert_invalid_format(live: &mut Live) -> Outcome {
    let mut command = redis::cmd("RDF.INSERT");
    command
        .arg(live.graph())
        .arg("some data")
        .arg("FORMAT")
        .arg("invalid_format");
    live.expect_error(&command)
}

/// Insert statements as N-Triples and expect exactly them back.
fn insert_many(live: &mut Live, subjects: i64, statements: &[[String; 3]]) -> Outcome {
    let ntriples: String = statements
        .iter()
        .map(|statement| format!("{} .\n", statement.join(" ")))
        .collect();
    let triples = i64::try_from(statements.len()).expect("small test data");
    let counters = live.insert(&ntriples, &[])?;
    check_eq(
        "triples, statements, errors",
        &[triples, subjects, 0],
        &counters,
    )?;
    live.expect_statements(statements)
}

fn test_bulk_insert_1000_triples(live: &mut Live) -> Outcome {
    let statements: Vec<_> = (0..1000)
        .map(|i| {
            [
                format!("<http://example.org/item/{i}>"),
                "<http://example.org/value>".into(),
                format!("\"{}\"", i * 10),
            ]
        })
        .collect();
    insert_many(live, 1000, &statements)
}

fn test_bulk_insert_10000_triples(live: &mut Live) -> Outcome {
    let statements: Vec<_> = (0..10_000)
        .map(|i| {
            [
                format!("<http://example.org/entity/{i}>"),
                RDF_TYPE.into(),
                "<http://example.org/Entity>".into(),
            ]
        })
        .collect();
    insert_many(live, 10_000, &statements)
}

/// 100 people with a type, a name, an age and five acquaintances each.
fn test_bulk_insert_complex_graph(live: &mut Live) -> Outcome {
    let person = |i: usize| format!("<http://example.org/person/{}>", i % 100);
    let mut statements = Vec::new();
    for i in 0..100 {
        let mut add = |predicate: &str, object: String| {
            statements.push([person(i), predicate.to_owned(), object]);
        };
        add(RDF_TYPE, "<http://example.org/Person>".into());
        add("<http://example.org/name>", format!("\"Person {i}\""));
        add(
            "<http://example.org/age>",
            format!("\"{}\"^^{XSD_INTEGER}", 20 + i % 50),
        );
        for j in 1..=5 {
            add("<http://example.org/knows>", person(i + j * 17));
        }
    }
    insert_many(live, 100, &statements)
}

// ============================================================================
// RDF.NAMESPACES
// ============================================================================

fn namespaces_command(live: &Live, args: &[&str]) -> redis::Cmd {
    let mut command = redis::cmd("RDF.NAMESPACES");
    command.arg(live.graph()).arg(args);
    command
}

/// Run a subcommand that changes the mappings and answers OK.
fn change_namespaces(live: &mut Live, args: &[&str]) -> Outcome {
    let command = namespaces_command(live, args);
    let reply: String = live.send(&command)?;
    check_eq("reply", &"OK", &reply.as_str())
}

fn expect_namespaces(live: &mut Live, expected: &[[&str; 2]]) -> Outcome {
    let command = namespaces_command(live, &["LIST"]);
    let mut actual: Vec<Vec<String>> = live.send(&command)?;
    actual.sort();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|n| n.map(str::to_owned).to_vec())
        .collect();
    expected.sort();
    check_eq("namespaces", &expected, &actual)
}

fn test_namespaces_add(live: &mut Live) -> Outcome {
    change_namespaces(live, &["ADD", "ex", "http://example.org/"])?;
    expect_namespaces(live, &[["ex", "http://example.org/"]])
}

fn test_namespaces_add_multiple(live: &mut Live) -> Outcome {
    let namespaces = [
        ["rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"],
        ["rdfs", "http://www.w3.org/2000/01/rdf-schema#"],
        ["xsd", "http://www.w3.org/2001/XMLSchema#"],
        ["foaf", "http://xmlns.com/foaf/0.1/"],
    ];
    for [prefix, uri] in namespaces {
        change_namespaces(live, &["ADD", prefix, uri])?;
    }
    expect_namespaces(live, &namespaces)
}

/// The list is empty at first, and adding a prefix again replaces it.
fn test_namespaces_list(live: &mut Live) -> Outcome {
    expect_namespaces(live, &[])?;
    change_namespaces(live, &["ADD", "ex", "http://example.org/"])?;
    change_namespaces(live, &["ADD", "ex", "http://example.com/"])?;
    expect_namespaces(live, &[["ex", "http://example.com/"]])
}

fn test_namespaces_remove(live: &mut Live) -> Outcome {
    change_namespaces(live, &["ADD", "temp", "http://temp.example.org/"])?;
    change_namespaces(live, &["ADD", "ex", "http://example.org/"])?;
    change_namespaces(live, &["REMOVE", "temp"])?;
    expect_namespaces(live, &[["ex", "http://example.org/"]])
}

fn test_namespaces_invalid_prefix(live: &mut Live) -> Outcome {
    let command = namespaces_command(live, &["ADD", "123prefix", "http://example.org/"]);
    live.expect_error(&command)?;
    expect_namespaces(live, &[])
}

fn test_namespaces_invalid_uri(live: &mut Live) -> Outcome {
    let command = namespaces_command(live, &["ADD", "ex", "not-a-valid-uri"]);
    live.expect_error(&command)?;
    expect_namespaces(live, &[])
}

/// A mapping belongs to the server, not to the connection that added it.
fn test_namespaces_persistence(live: &mut Live) -> Outcome {
    let uri = "http://persistent.example.org/";
    change_namespaces(live, &["ADD", "persistent", uri])?;
    live.reconnect()?;
    expect_namespaces(live, &[["persistent", uri]])
}

// ============================================================================
// RDF.DELETE
// ============================================================================

const ALICE: &str = "<http://example.org/alice>";
const BOB: &str = "<http://example.org/bob>";
const CHARLIE: &str = "<http://example.org/charlie>";
const PERSON: &str = "<http://xmlns.com/foaf/0.1/Person>";
const NAME: &str = "<http://xmlns.com/foaf/0.1/name>";
const AGE: &str = "<http://xmlns.com/foaf/0.1/age>";
const KNOWS: &str = "<http://xmlns.com/foaf/0.1/knows>";

const FRIENDS: [[&str; 3]; 10] = [
    [ALICE, RDF_TYPE, PERSON],
    [ALICE, NAME, "\"Alice\""],
    [ALICE, AGE, "\"30\""],
    [ALICE, KNOWS, BOB],
    [ALICE, KNOWS, CHARLIE],
    [BOB, RDF_TYPE, PERSON],
    [BOB, NAME, "\"Bob\""],
    [BOB, KNOWS, CHARLIE],
    [CHARLIE, RDF_TYPE, PERSON],
    [CHARLIE, NAME, "\"Charlie\""],
];

fn load_friends(live: &mut Live) -> Outcome {
    live.create()?;
    let turtle: String = FRIENDS
        .iter()
        .map(|statement| format!("{} .\n", statement.join(" ")))
        .collect();
    live.load(&turtle)
}

/// Delete a pattern from [`FRIENDS`] and expect exactly the statements it does
/// not match to survive.
fn delete_from_friends(live: &mut Live, pattern: [&str; 3]) -> Outcome {
    load_friends(live)?;
    let (matching, surviving): (Vec<[&str; 3]>, Vec<_>) = FRIENDS.iter().partition(|statement| {
        pattern
            .iter()
            .zip(*statement)
            .all(|(wanted, term)| *wanted == "*" || *wanted == *term)
    });
    let deleted = live.delete(pattern)?;
    check_eq(
        "statements deleted",
        &i64::try_from(matching.len()).expect("small test data"),
        &deleted,
    )?;
    live.expect_statements(&surviving)
}

fn test_delete_specific_triple(live: &mut Live) -> Outcome {
    delete_from_friends(live, [ALICE, AGE, "\"30\""])
}

fn test_delete_by_subject_wildcard(live: &mut Live) -> Outcome {
    delete_from_friends(live, [ALICE, "*", "*"])
}

fn test_delete_by_predicate_wildcard(live: &mut Live) -> Outcome {
    delete_from_friends(live, ["*", KNOWS, "*"])
}

fn test_delete_by_object_wildcard(live: &mut Live) -> Outcome {
    delete_from_friends(live, ["*", "*", CHARLIE])
}

fn test_delete_no_matches(live: &mut Live) -> Outcome {
    let absent = "<http://example.org/nonexistent>";
    delete_from_friends(live, [absent, absent, absent])
}

fn test_delete_with_orphans(live: &mut Live) -> Outcome {
    load_friends(live)?;
    let [statements, _nodes] = live.delete_orphans(["*", "*", "*"], &[])?;
    check_eq("statements deleted", &10, &statements)?;
    live.expect_statements::<[&str; 3], _>(&[])
}

fn expect_count(live: &mut Live, cypher: &str, expected: i64) -> Outcome {
    let rows = live.cypher::<i64>(cypher)?;
    check_eq(cypher, &vec![vec![expected]], &rows)
}

fn test_delete_orphans_only_removes_safe_affected_endpoints(live: &mut Live) -> Outcome {
    const EX_KNOWS: &str = "<http://example.org/knows>";
    const EX_LABEL: &str = "<http://example.org/label>";

    fn expect_deleted(
        live: &mut Live,
        [subject, object]: [&str; 2],
        options: &[&str],
        expected: [i64; 2],
    ) -> Outcome {
        let deleted = live.delete_orphans([subject, EX_KNOWS, object], options)?;
        check_eq(subject, &expected, &deleted)
    }

    live.create()?;
    live.load(
        r#"<urn:a> <http://example.org/knows> <urn:b> .
           <urn:c> <http://example.org/name> "Carol" .
           <urn:typed> a <http://example.org/Person> .
           <urn:typed> <http://example.org/knows> <urn:literal> .
           <urn:literal> <http://example.org/name> "Alice" .
           <urn:base> a <http://example.org/Resource> ;
               <http://example.org/knows> <urn:base-target> .
           <urn:protected> <http://example.org/isBlank> false ;
               <http://example.org/knows> <urn:protected-target> .
           <urn:shared> <http://example.org/knows> <urn:other> ."#,
    )?;
    live.cypher_setup(
        "CREATE (:Application {name:'keep'}), \
         (:Resource {uri:'urn:app', isBlank:false})-[:knows {predicate:'http://example.org/knows'}]->(:Resource {uri:'urn:target', isBlank:false})",
    )?;
    live.load("<urn:app> <http://example.org/knows> <urn:target> .")?;
    live.cypher_setup(
        "MATCH (s:Resource {uri:'urn:shared'})-[r]->(o:Resource {uri:'urn:other'}) \
         SET r.graph = 'urn:g1' \
         CREATE (s)-[:knows {predicate:'http://example.org/knows', graph:'urn:g2'}]->(o)",
    )?;

    let all_nodes = "MATCH (n) RETURN count(n)";
    let initial = live.cypher::<i64>(all_nodes)?;
    expect_deleted(live, ["<urn:missing>", "<urn:b>"], &[], [0, 0])?;
    check_eq(all_nodes, &initial, &live.cypher::<i64>(all_nodes)?)?;
    expect_deleted(live, ["<urn:a>", "<urn:b>"], &[], [1, 2])?;
    expect_deleted(live, ["<urn:typed>", "<urn:literal>"], &[], [1, 0])?;
    expect_deleted(live, ["<urn:app>", "<urn:target>"], &[], [1, 0])?;
    expect_deleted(live, ["<urn:base>", "<urn:base-target>"], &[], [1, 1])?;
    expect_deleted(
        live,
        ["<urn:protected>", "<urn:protected-target>"],
        &[],
        [1, 1],
    )?;
    expect_deleted(
        live,
        ["<urn:shared>", "<urn:other>"],
        &["GRAPH", "urn:g1"],
        [1, 0],
    )?;
    expect_count(
        live,
        "MATCH (n) WHERE (n:Resource AND ((n.uri = 'urn:c' AND n.name = 'Carol') \
         OR (n.uri = 'urn:typed' AND n:Person) \
         OR (n.uri = 'urn:literal' AND n.name = 'Alice') \
         OR n.uri = 'urn:base' OR n.uri = 'urn:protected' \
         OR n.uri = 'urn:app' OR n.uri = 'urn:target' \
         OR n.uri = 'urn:shared' OR n.uri = 'urn:other')) \
         OR (n:Application AND n.name = 'keep') RETURN count(n)",
        10,
    )?;
    expect_count(
        live,
        "MATCH (:Resource {uri:'urn:shared'})-[r]->(:Resource {uri:'urn:other'}) \
         WHERE r.graph = 'urn:g2' RETURN count(r)",
        1,
    )?;

    live.load("<urn:self> <http://example.org/knows> <urn:self> .")?;
    live.cypher_setup(
        "MATCH (s:Resource {uri:'urn:self'}) \
         CREATE (s)-[:name {predicate:'http://example.org/name'}]->(:Literal {value:'test'})",
    )?;
    let deleted = live.delete_orphans(["<urn:self>", "*", "*"], &[])?;
    check_eq("self loop", &[2, 1], &deleted)?;

    live.cypher_setup(
        "CREATE (:Resource:__FalkorSemanticOwned \
                 {uri:'urn:legacy-owned', isBlank:false}) \
             -[:knows {predicate:'http://example.org/knows'}]-> \
             (:Resource {uri:'urn:legacy-target', isBlank:false})",
    )?;
    expect_deleted(
        live,
        ["<urn:legacy-owned>", "<urn:legacy-target>"],
        &[],
        [1, 0],
    )?;

    live.load(
        r#"<urn:literal-one> <http://example.org/label> "shared literal" .
           <urn:literal-two> <http://example.org/label> "shared literal" ."#,
    )?;
    // Each subject has no statement left. The literal goes with the last one.
    for (subject, deleted, remaining) in [
        ("<urn:literal-one>", [1, 1], 1),
        ("<urn:literal-two>", [1, 2], 0),
    ] {
        let actual = live.delete_orphans([subject, EX_LABEL, "\"shared literal\""], &[])?;
        check_eq(subject, &deleted, &actual)?;
        expect_count(
            live,
            "MATCH (n:Literal {value:'shared literal'}) RETURN count(n)",
            remaining,
        )?;
    }
    live.load("<urn:literal-language> <http://example.org/label> \"bonjour\"@fr .")?;
    let deleted =
        live.delete_orphans(["<urn:literal-language>", EX_LABEL, "\"bonjour\"@fr"], &[])?;
    check_eq("literal with a language", &[1, 2], &deleted)?;
    expect_count(
        live,
        "MATCH (n:Literal {value:'bonjour', language:'fr'}) RETURN count(n)",
        0,
    )?;

    live.cypher_setup(
        "CREATE (s:Resource {uri:'urn:literal-guard'}), \
         (s)-[:label {predicate:'http://example.org/label'}]->\
             (:Literal {value:'guard-unowned', datatype:'urn:datatype'}), \
         (s)-[:label {predicate:'http://example.org/label'}]->\
             (:Literal:__FalkorSemanticOwned {value:'guard-extra', datatype:'urn:datatype', \
                 __FalkorSemanticOwned:true, custom:'keep'}), \
         (s)-[:label {predicate:'http://example.org/label'}]->\
             (:Literal:__FalkorSemanticOwned {value:'guard-connected', datatype:'urn:datatype', \
                 __FalkorSemanticOwned:true})-[:custom]->(:Application), \
         (s)-[:label {predicate:'http://example.org/label'}]->\
             (:Literal:__FalkorSemanticOwned {value:'guard-clean', datatype:'urn:datatype', \
                 __FalkorSemanticOwned:true})",
    )?;
    let deleted = live.delete(["<urn:literal-guard>", EX_LABEL, "*"])?;
    check_eq("guarded literals", &4, &deleted)?;
    let survivors = live.cypher::<String>(
        "MATCH (n:Literal) WHERE n.value STARTS WITH 'guard-' RETURN n.value ORDER BY n.value",
    )?;
    let expected = ["guard-connected", "guard-extra", "guard-unowned"];
    check_eq(
        "guarded literals that survive",
        &expected.map(|value| vec![value.to_owned()]).to_vec(),
        &survivors,
    )?;
    expect_count(
        live,
        "MATCH (:Literal {value:'guard-connected'})-[:custom]->(:Application) RETURN count(*)",
        1,
    )?;

    live.cypher_setup(
        "CREATE (:Resource:__FalkorSemanticOwned:__FalkorSemanticPendingOrphanCleanup \
                 {uri:'urn:marker-collision', isBlank:false, \
                  __FalkorSemanticOwned:true, \
                  __FalkorSemanticPendingOrphanCleanup:true})",
    )?;
    expect_deleted(live, ["<urn:missing>", "<urn:b>"], &[], [0, 0])?;
    expect_count(
        live,
        "MATCH (n:Resource {uri:'urn:marker-collision'}) \
         WHERE n.__FalkorSemanticPendingOrphanCleanup = true RETURN count(n)",
        1,
    )
}

fn test_delete_updates_literal_properties_and_type_labels(live: &mut Live) -> Outcome {
    const SUBJECT: &str = "<https://example.org/a>";
    const EX_NAME: &str = "<https://example.org/name>";

    fn expect_deleted(
        live: &mut Live,
        pattern: [&str; 3],
        graph: Option<&str>,
        expected: i64,
    ) -> Outcome {
        let deleted = match graph {
            Some(graph) => live.delete_in(pattern, graph)?,
            None => live.delete(pattern)?,
        };
        check_eq(&pattern.join(" "), &expected, &deleted)
    }

    live.create()?;
    live.load(
        r#"@prefix ex: <https://example.org/> .
           @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
           ex:a a ex:Person, ex:Employee, <urn:other#Employee> ;
               ex:name "Alicia"@es, "Alice"@fr, "Alice"@en ;
               ex:code "42", "42"^^xsd:integer ;
               ex:knows ex:b ."#,
    )?;
    // Exercise deletion of legacy relationships tagged with a graph property.
    live.cypher_setup(
        "MATCH (s:Resource {uri:'https://example.org/a'})-[r]->(o) \
         WHERE (type(r) = 'name' AND o.value IN ['Alice', 'Alicia']) \
            OR (type(r) = 'type' AND o.uri IN ['https://example.org/Employee', 'urn:other#Employee']) \
         SET r.graph = CASE WHEN o.value = 'Alice' OR o.uri = 'https://example.org/Employee' \
                            THEN 'urn:g1' ELSE 'urn:g2' END",
    )?;

    let alice_en = [SUBJECT, EX_NAME, "\"Alice\"@en"];
    expect_deleted(live, alice_en, Some("urn:g2"), 0)?;
    expect_deleted(live, alice_en, Some("urn:g1"), 1)?;
    expect_deleted(live, alice_en, None, 0)?;
    expect_count(
        live,
        "MATCH (:Resource {uri:'https://example.org/a', name:'Alice'}) \
         -[:name {graph:'urn:g1'}]->(:Literal {value:'Alice', language:'fr'}) RETURN count(*)",
        1,
    )?;
    let alice_fr = [SUBJECT, EX_NAME, "\"Alice\"@fr"];
    expect_deleted(live, alice_fr, Some("urn:g1"), 1)?;
    expect_count(
        live,
        "MATCH (s:Resource:Person:Employee {uri:'https://example.org/a', name:'Alicia'}) \
         -[:name {graph:'urn:g2'}]->(:Literal {value:'Alicia', language:'es'}) \
         MATCH (s)-[:knows]->(:Resource {uri:'https://example.org/b'}) RETURN count(*)",
        1,
    )?;

    let person = [SUBJECT, RDF_TYPE, "<https://example.org/Person>"];
    expect_deleted(live, person, None, 1)?;
    let employee = [SUBJECT, "*", "<https://example.org/Employee>"];
    expect_deleted(live, employee, Some("urn:g1"), 1)?;
    expect_count(
        live,
        "MATCH (s:Employee {uri:'https://example.org/a'}) \
         -[:type {graph:'urn:g2'}]->(:Resource {uri:'urn:other#Employee'}) \
         WHERE NOT s:Person RETURN count(*)",
        1,
    )?;
    expect_deleted(live, ["*", RDF_TYPE, "*"], Some("urn:g2"), 1)?;

    let integer = format!("\"42\"^^{XSD_INTEGER}");
    expect_deleted(live, ["*", "*", &integer], None, 1)?;
    expect_count(
        live,
        "MATCH (s:Resource {uri:'https://example.org/a', code:'42'})-[:code]->\
         (:Literal {value:'42', datatype:'http://www.w3.org/2001/XMLSchema#string'}) \
         WHERE NOT s:Person AND NOT s:Employee RETURN count(*)",
        1,
    )?;
    expect_deleted(live, ["*", EX_NAME, "*"], None, 1)?;
    expect_count(
        live,
        "MATCH (s:Resource {uri:'https://example.org/a'}) WHERE s.name IS NULL RETURN count(*)",
        1,
    )?;
    expect_deleted(live, [SUBJECT, "*", "<https://example.org/b>"], None, 1)?;
    live.expect_statements(&[[SUBJECT, "<https://example.org/code>", "\"42\""]])?;

    // Query isolation uses the real named-graph encoding, not the legacy edges above.
    let counters = live.insert(
        "<urn:g2> { <https://example.org/a> a <urn:other#Employee> . }",
        &["FORMAT", "trig"],
    )?;
    check_eq("named type insert", &[1, 1, 0], &counters).map_err(Failure::in_setup)?;
    let mut csv = redis::cmd("RDF.QUERY");
    csv.arg(live.graph())
        .arg("SELECT ?class WHERE { <https://example.org/a> a ?class }")
        .arg("FORMAT")
        .arg("csv");
    let default_types: String = live.send(&csv)?;
    check_eq(
        "default-graph types as CSV",
        &vec!["class"],
        &default_types.lines().collect(),
    )
}

fn test_delete_literal_with_language(live: &mut Live) -> Outcome {
    let (paris, label) = (
        "<http://example.org/paris>",
        "<http://www.w3.org/2000/01/rdf-schema#label>",
    );
    live.create()?;
    live.load(&format!("{paris} {label} \"Paris\"@en, \"Paris\"@fr ."))?;
    let deleted = live.delete([paris, label, "\"Paris\"@en"])?;
    check_eq("statements deleted", &1, &deleted)?;
    live.expect_statements(&[[paris, label, "\"Paris\"@fr"]])
}

fn test_delete_typed_literal(live: &mut Live) -> Outcome {
    live.create()?;
    live.load(
        r#"@prefix ex: <http://example.org/> .
           @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
           ex:product1 ex:price "29.99"^^xsd:decimal ;
                       ex:quantity "100"^^xsd:integer ."#,
    )?;
    let deleted = live.delete([
        "<http://example.org/product1>",
        "<http://example.org/price>",
        "\"29.99\"^^<http://www.w3.org/2001/XMLSchema#decimal>",
    ])?;
    check_eq("statements deleted", &1, &deleted)?;
    live.expect_statements(&[[
        "<http://example.org/product1>",
        "<http://example.org/quantity>",
        &format!("\"100\"^^{XSD_INTEGER}"),
    ]])
}

fn delete_command(live: &Live, pattern: [&str; 3]) -> redis::Cmd {
    let mut command = redis::cmd("RDF.DELETE");
    command.arg(live.graph()).arg(&pattern);
    command
}

fn test_delete_nonexistent_graph(live: &mut Live) -> Outcome {
    let command = delete_command(live, [ALICE, KNOWS, BOB]);
    live.expect_error(&command)
}

fn test_delete_invalid_pattern(live: &mut Live) -> Outcome {
    load_friends(live)?;
    for (subject, predicate) in [
        ("invalid-uri", "<http://example.org/p>"),
        ("\"literal\"", "*"),
        ("*", "_:not-a-predicate"),
        ("*", "\"literal\""),
    ] {
        let command = delete_command(live, [subject, predicate, "*"]);
        live.expect_error(&command)?;
    }
    live.expect_statements(&FRIENDS)
}

// ============================================================================
// RDF.QUERY
// ============================================================================

fn test_construct_preserves_terms_and_default_graph(live: &mut Live) -> Outcome {
    live.create()?;
    check_eq(
        "mixed default and named graph ingestion",
        &[5, 2, 0],
        &live.insert(
            r#"<urn:s> <urn:p> "https://example.org/still-a-literal" .
<urn:s> <urn:p> "Bonjour"@fr .
<urn:s> <urn:p> "01"^^<http://www.w3.org/2001/XMLSchema#integer> .
<urn:s> <urn:p> <did:example:resource> .
<urn:hidden> <urn:p> "named only" <urn:private> .
"#,
            &["FORMAT", "nquads"],
        )?,
    )?;
    let query = "CONSTRUCT WHERE { ?s ?p ?o }";
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(live.graph()).arg(query);
    let turtle: String = live.send(&command)?;
    let mut lines: Vec<_> = turtle.lines().collect();
    lines.sort_unstable();
    check_eq(
        "default Turtle graph",
        &vec![
            r#"<urn:s> <urn:p> "01"^^<http://www.w3.org/2001/XMLSchema#integer> ."#,
            r#"<urn:s> <urn:p> "Bonjour"@fr ."#,
            r#"<urn:s> <urn:p> "https://example.org/still-a-literal" ."#,
            "<urn:s> <urn:p> <did:example:resource> .",
        ],
        &lines,
    )?;
    let json: String = live.send(command.arg(&["FORMAT", "rdf+json"][..]))?;
    let decoded: serde_json::Value = serde_json::from_str(&json)
        .map_err(|err| Failure::Wrong(format!("invalid RDF/JSON: {err}")))?;
    let Some(entries) = decoded["urn:s"]["urn:p"].as_array() else {
        return Err(Failure::Wrong(format!(
            "missing RDF/JSON statements: {json}"
        )));
    };
    let mut actual = entries.clone();
    actual.sort_unstable_by(|a, b| a["value"].as_str().cmp(&b["value"].as_str()));
    check_eq(
        "RDF/JSON term values and metadata",
        &vec![
            serde_json::json!({"datatype":"http://www.w3.org/2001/XMLSchema#integer","type":"literal","value":"01"}),
            serde_json::json!({"lang":"fr","type":"literal","value":"Bonjour"}),
            serde_json::json!({"type":"uri","value":"did:example:resource"}),
            serde_json::json!({"type":"literal","value":"https://example.org/still-a-literal"}),
        ],
        &actual,
    )?;
    check_eq(
        "RDF/JSON default graph subject count",
        &Some(1),
        &decoded.as_object().map(|map| map.len()),
    )?;

    let mut command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT { <urn:a> <urn:p> ?o } WHERE { <urn:hidden> <urn:p> ?o }");
    check_eq(
        "constant-predicate default graph",
        &String::new(),
        &live.send(&command)?,
    )?;

    command = redis::cmd("RDF.QUERY");
    command
        .arg(live.graph())
        .arg("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o FILTER(?missing > 5) }");
    check_eq(
        "unbound comparison produces an empty graph",
        &String::new(),
        &live.send(&command)?,
    )?;

    for (filter, expected) in [
        (
            r#"CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o FILTER(CONTAINS(STR(?missing), "Bonjour")) }"#,
            "",
        ),
        (
            r#"CONSTRUCT { ?s <urn:selected> ?v } WHERE {
                ?s <urn:p> ?o OPTIONAL { ?s <urn:p> ?v FILTER(CONTAINS(STR(?missing), "Bonjour")) }
            }"#,
            "",
        ),
        (
            r#"CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o FILTER(CONTAINS(STR(?o), "Bonjour")) }"#,
            "<urn:s> <urn:p> \"Bonjour\"@fr .\n",
        ),
    ] {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(filter);
        check_eq(
            "STR in CONSTRUCT filter",
            &expected,
            &live.send::<String>(&command)?.as_str(),
        )?;
    }

    for (sparql, args, expected) in [
        (
            query,
            &["FORMAT", "json"][..],
            "Unsupported CONSTRUCT FORMAT",
        ),
        (
            "ASK WHERE { ?s ?p ?o }",
            &["FORMAT", "ttl"][..],
            "only supported for CONSTRUCT",
        ),
    ] {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(sparql).arg(args);
        match live.send::<String>(&command) {
            Err(Failure::Wrong(message)) if message.contains(expected) => {}
            result => return Err(Failure::Wrong(format!("expected {expected}: {result:?}"))),
        }
    }
    Ok(())
}

fn test_deep_queries_are_errors(live: &mut Live) -> Outcome {
    live.create()?;
    for (open, close) in [("(", ")"), ("!(", ")"), ("1 = 1 || ", ""), ("1 + ", "")] {
        for n in [250, 5_000] {
            let sparql = format!("ASK {{ FILTER({}1{}) }}", open.repeat(n), close.repeat(n));
            let mut command = redis::cmd("RDF.QUERY");
            command.arg(live.graph()).arg(sparql);
            // Losing the connection is not a wrong answer but a failed run.
            match live.send::<String>(&command) {
                Err(Failure::Wrong(message)) if message.contains("exceed") => {}
                result => return Err(Failure::Wrong(format!("{open} * {n}: {result:?}"))),
            }
        }
    }
    live.load("<urn:s> <urn:p> <urn:o> .")?;
    live.expect("ASK { ?s ?p ?o }", &ask(true))
}

fn test_construct_solution_sequence_and_blank_nodes(live: &mut Live) -> Outcome {
    fn construct(live: &mut Live, query: &str) -> Result<String, Failure> {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(query);
        live.send(&command)
    }

    live.create()?;
    live.load("<urn:s> <urn:p> 3, 1, 2 ; <urn:b> _:node .")?;
    let turtle = construct(
        live,
        "CONSTRUCT { <urn:s> <urn:fixed> \"yes\"@en } WHERE {}",
    )?;
    check_eq(
        "one empty-pattern solution",
        &"<urn:s> <urn:fixed> \"yes\"@en .\n",
        &turtle.as_str(),
    )?;
    let turtle = construct(
        live,
        "CONSTRUCT { <urn:s> <urn:fixed> \"yes\" } WHERE {} LIMIT 0",
    )?;
    check_eq("zero solutions after LIMIT 0", &"", &turtle.as_str())?;
    let turtle = construct(
        live,
        r#"CONSTRUCT { <urn:s> <urn:label> ?label } WHERE { BIND("bonjour"@fr AS ?label) }"#,
    )?;
    check_eq(
        "standalone BIND preserves the term",
        &"<urn:s> <urn:label> \"bonjour\"@fr .\n",
        &turtle.as_str(),
    )?;
    let turtle = construct(
        live,
        "CONSTRUCT { ?s <urn:selected> ?value ; <urn:omitted> ?unbound } WHERE { ?s <urn:p> ?value } ORDER BY ?value OFFSET 1 LIMIT 1",
    )?;
    check_eq(
        "ordered slice and an unbound template variable",
        &"<urn:s> <urn:selected> \"2\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
        &turtle.as_str(),
    )?;
    let turtle = construct(
        live,
        "CONSTRUCT { ?s <urn:selected> ?value } WHERE { ?s <urn:p> ?value FILTER(?value > 2) }",
    )?;
    check_eq(
        "numeric FILTER compares RDF literal values",
        &"<urn:s> <urn:selected> \"3\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
        &turtle.as_str(),
    )?;
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(live.graph()).arg(
        "CONSTRUCT { _:fresh <urn:link> ?data ; <urn:fixed> \"yes\" . <urn:s> <urn:data> ?data } WHERE { { <urn:s> <urn:b> ?data } UNION { <urn:s> <urn:b> ?data } }",
    ).arg(&["FORMAT", "rdf+json"][..]);
    let json: String = live.send(&command)?;
    let graph: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&json)
        .map_err(|err| Failure::Wrong(format!("invalid RDF/JSON: {err}")))?;
    check_eq(
        "one IRI and two fresh blank node subjects",
        &3,
        &graph.len(),
    )?;
    let data = &graph["urn:s"]["urn:data"][0];
    let Some(data_label) = data["value"]
        .as_str()
        .filter(|label| label.starts_with("_:"))
    else {
        return Err(Failure::Wrong(format!(
            "expected a data blank node: {json}"
        )));
    };
    let data_node = serde_json::json!({"type": "bnode", "value": data_label});
    check_eq(
        "one distinct statement for the IRI subject",
        &serde_json::json!({"urn:data": [data_node]}),
        &graph["urn:s"],
    )?;
    for (subject, predicates) in graph
        .iter()
        .filter(|(subject, _)| subject.as_str() != "urn:s")
    {
        if !subject.starts_with("_:") || subject == data_label {
            return Err(Failure::Wrong(format!(
                "expected a fresh template blank node: {json}"
            )));
        }
        check_eq(
            "each template node has both triples and refers to the same data blank node",
            &serde_json::json!({"urn:fixed": [{"type": "literal", "value": "yes"}], "urn:link": [data_node]}),
            predicates,
        )?;
    }
    Ok(())
}

fn test_query_inserted_literals_and_variable_predicates(live: &mut Live) -> Outcome {
    const EX_ALICE: &str = "<http://example.org/Alice>";
    const EX_BOB: &str = "<http://example.org/Bob>";
    const EX_NAME: &str = "<http://example.org/name>";
    const EX_KNOWS: &str = "<http://example.org/knows>";
    const EX_VALUE: &str = "<http://example.org/value>";
    const EX_TEXT: &str = "<http://example.org/text>";

    /// Check the only column of a query. `ex:` is declared.
    fn expect_column(live: &mut Live, var: &str, pattern: &str, cells: &[&str]) -> Outcome {
        let rows: Vec<_> = cells.iter().map(|cell| [*cell]).collect();
        live.expect(
            &format!("PREFIX ex: <http://example.org/> SELECT {pattern}"),
            &select(&[var], &rows),
        )
    }

    let turtle = r#"@prefix ex: <http://example.org/> .
        ex:Alice ex:name "Alice" .
        ex:Bob ex:name "Bob" .
        ex:Alice ex:knows ex:Bob ."#;
    live.create()?;
    let counters = live.insert(turtle, &["FORMAT", "turtle"])?;
    check_eq("triples, statements, errors", &[3, 2, 0], &counters)?;

    live.expect(
        "SELECT ?subject ?name WHERE { ?subject <http://example.org/name> ?name } LIMIT 10",
        &select(
            &["subject", "name"],
            &[[EX_ALICE, "\"Alice\""], [EX_BOB, "\"Bob\""]],
        ),
    )?;
    let statements = [
        [EX_ALICE, EX_NAME, "\"Alice\""],
        [EX_BOB, EX_NAME, "\"Bob\""],
        [EX_ALICE, EX_KNOWS, EX_BOB],
    ];
    live.expect(
        "SELECT * WHERE { ?s ?p ?o } LIMIT 10",
        &select(&["s", "p", "o"], &statements),
    )?;
    // Inserting the same statements again changes nothing.
    live.load(turtle)?;
    live.expect_statements(&statements)?;

    expect_column(
        live,
        "p",
        "DISTINCT ?p WHERE { ?s ?p ?o }",
        &[EX_NAME, EX_KNOWS],
    )?;
    live.expect(
        "PREFIX ex: <http://example.org/> \
         SELECT ?p ?v WHERE { ex:Alice ?p ex:Bob OPTIONAL { ex:Bob ?p ?v } }",
        &select(&["p", "v"], &[[EX_KNOWS, ""]]),
    )?;
    expect_column(
        live,
        "p",
        r#"?p WHERE { ex:Alice ex:name "Alice" OPTIONAL { ex:Alice ?p ex:Missing }
           OPTIONAL { ex:Alice ?p "Alice" } }"#,
        &[EX_NAME],
    )?;

    // Predicates restricted by VALUES, BIND, UNION and FILTER.
    for (pattern, expected) in [
        (
            "DISTINCT ?p WHERE { ?s ?p ?o VALUES ?p { ex:name } }",
            &[EX_NAME][..],
        ),
        (
            "DISTINCT ?p WHERE { VALUES ?p { ex:name } ?s ?p ?o }",
            &[EX_NAME],
        ),
        (
            r#"DISTINCT ?p WHERE { { ex:Alice ?p "Alice" } UNION { BIND(ex:name AS ?p) } }"#,
            &[EX_NAME],
        ),
        (
            r#"?p WHERE { { ex:Alice ?p "Alice" } UNION { ex:Alice ex:name ?p } }
               ORDER BY DESC(COALESCE(STR(?p), "z")) LIMIT 1"#,
            &[EX_NAME],
        ),
        (
            r#"?p WHERE { ex:Alice ?p "Alice" VALUES ?p { ex:name ex:name } }"#,
            &[EX_NAME, EX_NAME],
        ),
        (
            r#"?p WHERE { BIND("http://example.org/name" AS ?p) ?s ?p ?o }"#,
            &[],
        ),
        (
            "?p WHERE { ?s ?p ?o VALUES ?p { UNDEF ex:name } }",
            &[EX_NAME, EX_NAME, EX_NAME, EX_NAME, EX_KNOWS],
        ),
        (
            r#"DISTINCT ?p WHERE { ?s ?p ?o
               FILTER(?p = ex:name && isIRI(?p) && STR(?p) = "http://example.org/name") }"#,
            &[EX_NAME],
        ),
        (
            "DISTINCT ?p WHERE { BIND(COALESCE(ex:name, ex:knows) AS ?p) ?s ?p ?o }",
            &[EX_NAME],
        ),
    ] {
        expect_column(live, "p", pattern, expected)?;
    }

    // An IRI never equals the literal with the same text.
    for expression in [
        r#"sameTerm(?p, "http://example.org/name")"#,
        r#"?p = "http://example.org/name""#,
        r#"?p IN ("http://example.org/name")"#,
    ] {
        let pattern = format!("?p WHERE {{ ?s ?p ?o FILTER({expression}) }}");
        expect_column(live, "p", &pattern, &[])?;
    }
    for expression in [r#"?p != "x""#, r#"?p NOT IN ("x")"#] {
        let unbound = format!(
            "?s WHERE {{ ?s ex:name ?n OPTIONAL {{ ?s ?p ex:Missing }} FILTER({expression}) }}"
        );
        expect_column(live, "s", &unbound, &[])?;
        let bound = format!("?s WHERE {{ ?s ?p ?n FILTER({expression}) }}");
        expect_column(live, "s", &bound, &[EX_ALICE, EX_ALICE, EX_BOB])?;
    }
    live.expect(
        r#"PREFIX ex: <http://example.org/> SELECT ?s ?x
           WHERE { ?s ex:name ?n OPTIONAL { ?s ex:name ?x VALUES ?x { "Alice" } } }"#,
        &select(&["s", "x"], &[[EX_ALICE, "\"Alice\""], [EX_BOB, ""]]),
    )?;

    let deleted = live.delete([EX_ALICE, EX_NAME, "\"Alice\""])?;
    check_eq("names deleted", &1, &deleted)?;
    expect_column(
        live,
        "name",
        "?name WHERE { ?s ex:name ?name }",
        &["\"Bob\""],
    )?;

    // Literals that differ only in datatype or language.
    live.load(
        r#"@prefix ex: <http://example.org/> .
           ex:Alice ex:value "42", 42, "hello"@EN, "hello"@en, "hello"@fr .
           ex:name ex:name "self" ; ex:label "name" .
           ex:Alice <mailto:predicate@example.org> "mail predicate" ."#,
    )?;
    let integer = format!("\"42\"^^{XSD_INTEGER}");
    let values = "?value WHERE { ex:Alice ex:value ?value }";
    expect_column(
        live,
        "value",
        values,
        &["\"42\"", &integer, "\"hello\"@en", "\"hello\"@fr"],
    )?;
    for clause in [
        r#"VALUES ?value { "42" }"#,
        r#"VALUES (?value ?s) { ("42" UNDEF) }"#,
    ] {
        let pattern = format!("?value WHERE {{ ?s ex:value ?value {clause} }}");
        expect_column(live, "value", &pattern, &["\"42\""])?;
    }
    for (literal, expected) in [
        ("\"42\"", &[EX_ALICE][..]),
        ("42", &[EX_ALICE]),
        ("\"hello\"@en", &[EX_ALICE]),
        ("\"hello\"@fr", &[EX_ALICE]),
        ("\"hello\"@de", &[]),
    ] {
        let pattern = format!("?s WHERE {{ ?s ex:value {literal} }}");
        expect_column(live, "s", &pattern, expected)?;
    }
    for object in ["\"42\"", "\"hello\"@EN"] {
        let deleted = live.delete(["*", EX_VALUE, object])?;
        check_eq(object, &1, &deleted)?;
    }
    expect_column(live, "value", values, &[&integer, "\"hello\"@fr"])?;

    // One variable as predicate and as subject.
    for pattern in [
        "?p ?p \"self\"",
        "?p ex:label \"name\" . ex:Bob ?p \"Bob\"",
        "ex:Bob ?p \"Bob\" . ?p ex:label \"name\"",
        "{ ex:Bob ?p \"Bob\" } UNION { ?p ex:label \"name\" }",
    ] {
        let pattern = format!("DISTINCT ?p WHERE {{ {pattern} }}");
        expect_column(live, "p", &pattern, &[EX_NAME])?;
    }
    expect_column(
        live,
        "p",
        "?p WHERE { ex:Alice ?p \"mail predicate\" }",
        &["<mailto:predicate@example.org>"],
    )?;

    // Characters that need escaping.
    let texts = [r#""a\bb""#, r#""ab""#, r#""a\"b""#, r#""a\\b""#];
    let ntriples: String = texts
        .iter()
        .map(|text| format!("{EX_ALICE} {EX_TEXT} {text} .\n"))
        .collect();
    let counters = live.insert(&ntriples, &["FORMAT", "ntriples"])?;
    check_eq("triples, statements, errors", &[4, 1, 0], &counters)?;
    let all_texts = "?value WHERE { ex:Alice ex:text ?value }";
    expect_column(live, "value", all_texts, &texts)?;
    expect_column(live, "s", r#"?s WHERE { ?s ex:text "a\bb" }"#, &[EX_ALICE])?;
    for object in [r#""a\bb""#, r#""a\"b""#, r#""a\\b""#] {
        let deleted = live.delete(["*", EX_TEXT, object])?;
        check_eq(object, &1, &deleted)?;
    }
    expect_column(live, "value", all_texts, &["\"ab\""])
}

/// Three people with a type, a name and two numbers.
const SCORES: &str = r#"
    @prefix ex: <http://example.org/> .
    <http://example.org/person/1> a ex:Person ; ex:name "Alice" ; ex:age 30 ; ex:score 85 .
    <http://example.org/person/2> a ex:Person ; ex:name "Bob" ; ex:age 25 ; ex:score 92 .
    <http://example.org/person/3> a ex:Person ; ex:name "Charlie" ; ex:age 35 ; ex:score 78 ;
        ex:status "inactive" .
"#;

fn load_scores(live: &mut Live) -> Outcome {
    let counts = live.insert(SCORES, &["FORMAT", "turtle"]);
    check_eq(
        "SCORES fixture counts",
        &[13, 3, 0],
        &counts.map_err(Failure::in_setup)?,
    )
    .map_err(Failure::in_setup)
}

fn test_query_addition_filter(live: &mut Live) -> Outcome {
    load_scores(live)?;
    live.expect(
        "SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            ?s <http://example.org/age> ?age .
            FILTER(?age + 10 > 40)
        }",
        &select(&["name"], &[["\"Charlie\""]]),
    )
}

fn test_query_multiplication_filter(live: &mut Live) -> Outcome {
    load_scores(live)?;
    live.expect(
        "SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            ?s <http://example.org/score> ?score .
            FILTER(?score * 2 > 170)
        }",
        &select(&["name"], &[["\"Bob\""]]),
    )
}

fn test_query_not_in_filter(live: &mut Live) -> Outcome {
    load_scores(live)?;
    live.expect(
        r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER(?name NOT IN ("Alice", "Charlie"))
        }"#,
        &select(&["name"], &[["\"Bob\""]]),
    )
}

/// Three people with a type and a name; two have a label and one an age.
const LABELS: &str = r#"
    @prefix ex: <http://example.org/> .
    <http://example.org/person/1> a ex:Person ; ex:name "Alice Smith" ;
        ex:label "Hello World"@en .
    <http://example.org/person/2> a ex:Person ; ex:name "Bob Jones" ; ex:label "Bonjour"@fr .
    <http://example.org/person/3> a ex:Person ; ex:name "Charlie Brown" ; ex:age 30 .
"#;

/// Filter the names in [`LABELS`] down to Alice's.
fn filter_finds_alice_smith(live: &mut Live, filter: &str) -> Outcome {
    live.load(LABELS)?;
    live.expect(
        &format!("SELECT ?name WHERE {{ ?s <http://example.org/name> ?name FILTER({filter}) }}"),
        &select(&["name"], &[["\"Alice Smith\""]]),
    )
}

fn test_query_substr(live: &mut Live) -> Outcome {
    filter_finds_alice_smith(live, r#"SUBSTR(?name, 1, 5) = "Alice""#)
}

fn test_query_concat(live: &mut Live) -> Outcome {
    filter_finds_alice_smith(live, r#"CONTAINS(CONCAT(?name, "!"), "Smith!")"#)
}

fn test_query_replace(live: &mut Live) -> Outcome {
    filter_finds_alice_smith(
        live,
        r#"REPLACE(?name, "Smith", "Johnson") = "Alice Johnson""#,
    )
}

fn test_query_lang_filter(live: &mut Live) -> Outcome {
    live.load(LABELS)?;
    live.expect(
        r#"SELECT ?label WHERE { ?s <http://example.org/label> ?label FILTER(LANG(?label) = "en") }"#,
        &select(&["label"], &[["\"Hello World\"@en"]]),
    )
}

fn test_query_is_literal(live: &mut Live) -> Outcome {
    live.load(LABELS)?;
    live.expect(
        "SELECT ?o WHERE { ?s ?p ?o FILTER(isLiteral(?o)) }",
        &select(
            &["o"],
            &[
                ["\"Alice Smith\""],
                ["\"Bob Jones\""],
                ["\"Charlie Brown\""],
                ["\"Hello World\"@en"],
                ["\"Bonjour\"@fr"],
                [&format!("\"30\"^^{XSD_INTEGER}")],
            ],
        ),
    )
}

fn test_query_is_iri(live: &mut Live) -> Outcome {
    live.load(LABELS)?;
    live.expect(
        "SELECT ?o WHERE { ?s ?p ?o FILTER(isIRI(?o)) }",
        &select(&["o"], &[["<http://example.org/Person>"]; 3]),
    )
}

/// Three people with a name; Bob has no email address.
const EMAILS: &str = r#"
    @prefix ex: <http://example.org/> .
    <http://example.org/person/1> ex:name "Alice" ; ex:email "alice@example.org" .
    <http://example.org/person/2> ex:name "Bob" .
    <http://example.org/person/3> ex:name "Charlie" ; ex:email "charlie@example.org" .
"#;

fn test_query_filter_exists(live: &mut Live) -> Outcome {
    live.load(EMAILS)?;
    live.expect(
        "SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER EXISTS { ?s <http://example.org/email> ?email }
        }",
        &select(&["name"], &[["\"Alice\""], ["\"Charlie\""]]),
    )
}

fn test_query_filter_not_exists(live: &mut Live) -> Outcome {
    live.load(EMAILS)?;
    live.expect(
        "SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER NOT EXISTS { ?s <http://example.org/email> ?email }
        }",
        &select(&["name"], &[["\"Bob\""]]),
    )
}

fn test_query_bind_ucase(live: &mut Live) -> Outcome {
    load_scores(live)?;
    live.expect(
        "SELECT ?name ?upper WHERE {
            ?s <http://example.org/name> ?name .
            BIND(UCASE(?name) AS ?upper)
        }",
        &select(
            &["name", "upper"],
            &[
                ["\"Alice\"", "\"ALICE\""],
                ["\"Bob\"", "\"BOB\""],
                ["\"Charlie\"", "\"CHARLIE\""],
            ],
        ),
    )
}

fn test_query_bind_str_function(live: &mut Live) -> Outcome {
    live.load(LABELS)?;
    live.expect(
        "SELECT ?s ?text WHERE {
            ?s <http://example.org/label> ?label .
            BIND(STR(?label) AS ?text)
        }",
        &select(
            &["s", "text"],
            &[
                ["<http://example.org/person/1>", "\"Hello World\""],
                ["<http://example.org/person/2>", "\"Bonjour\""],
            ],
        ),
    )
}

fn test_query_values_single_variable(live: &mut Live) -> Outcome {
    load_scores(live)?;
    live.expect(
        "SELECT ?name WHERE {
            VALUES ?s { <http://example.org/person/1> <http://example.org/person/3> }
            ?s <http://example.org/name> ?name .
        }",
        &select(&["name"], &[["\"Alice\""], ["\"Charlie\""]]),
    )
}

fn test_query_values_multi_variable(live: &mut Live) -> Outcome {
    load_scores(live)?;
    live.expect(
        r#"SELECT ?name ?age WHERE {
            VALUES (?name ?age) { ("Alice" 30) ("Charlie" 35) }
            ?s <http://example.org/name> ?name .
            ?s <http://example.org/age> ?age .
        }"#,
        &select(
            &["name", "age"],
            &[
                ["\"Alice\"", &format!("\"30\"^^{XSD_INTEGER}")],
                ["\"Charlie\"", &format!("\"35\"^^{XSD_INTEGER}")],
            ],
        ),
    )
}
