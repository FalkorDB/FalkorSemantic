//! Live regressions carried forward from the insert, query and import fixes on main.

use falkorsemantic_e2e_tests::{
    cases,
    results::{ask, diff, select, RowOrder, SparqlResults},
    suite::{Case, Live},
};
use redis::RedisResult;

use super::{acl::TestContext, Failure, Outcome};

fn expect_result(
    ctx: &mut TestContext<'_, '_>,
    graph: &str,
    sparql: &str,
    expected: &SparqlResults,
    order: RowOrder,
) -> Outcome {
    let raw: String = redis::cmd("RDF.QUERY")
        .arg(graph)
        .arg(sparql)
        .arg(["TIMEOUT", "5000"].as_slice())
        .query(ctx.conn())?;
    let result = SparqlResults::from_json(&raw).map_err(|error| {
        Failure::Wrong(format!("{sparql}\ninvalid SPARQL result: {error}\n{raw}"))
    })?;
    diff(expected, &result, order).map_or(Ok(()), |mismatch| {
        Err(Failure::Wrong(format!("{sparql}\n{mismatch}")))
    })
}

pub const GROUPS: &[&[Case]] = &[
    registration::CASES,
    named_graph_import::CASES,
    multi_subject_insert::CASES,
    cases![Behaviour:
        test_query_result_decoding_preserves_rdf_types,
        test_insert_preserves_rdf_literal_and_predicate_identity,
    ],
];

mod registration {
    pub(super) const CASES: &[Case] = cases![Behaviour:
        test_insert_registers_graph_for_lifecycle_commands,
        test_insert_does_not_register_empty_or_failed_writes,
        test_insert_rejects_registry_conflicts_before_writing,
    ];

    use super::*;

    const TRIPLE: &str = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";

    fn list_graphs(ctx: &mut TestContext<'_, '_>) -> Vec<(String, i64)> {
        redis::cmd("RDF.GRAPH")
            .arg("LIST")
            .query(ctx.conn())
            .expect("RDF.GRAPH LIST should succeed")
    }

    fn test_insert_registers_graph_for_lifecycle_commands(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_test_insert_graph_*\r\nname", live.run_token());
        let other_graphs = [
            &*format!("{}_test_insert_graph_other\r\nname", live.run_token()),
            &*format!("{graph}:child"),
        ];

        for _ in 0..2 {
            let (parsed, executed, errors): (i64, i64, i64) = redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg(TRIPLE)
                .query(ctx.conn())
                .expect("RDF.INSERT should succeed without RDF.GRAPH CREATE");
            assert_eq!(parsed, 1);
            assert!(executed > 0);
            assert_eq!(errors, 0);
        }

        let graphs = list_graphs(&mut ctx);
        let mut listed = graphs.iter().filter(|(name, _)| name == graph);
        let (listed_name, _) = listed
            .next()
            .expect("LIST should preserve the exact graph key");
        assert!(listed.next().is_none());

        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/s>")
            .arg("<http://example.org/p>")
            .arg("<http://example.org/o>")
            .query(ctx.conn())
            .expect("RDF.DELETE should recognize the inserted graph");
        assert_eq!(deleted, 1);

        for name in [graph].into_iter().chain(other_graphs) {
            redis::cmd("RDF.NAMESPACES")
                .arg(name)
                .arg("ADD")
                .arg("ex")
                .arg("http://example.org/")
                .query::<()>(ctx.conn())
                .expect("RDF.NAMESPACES ADD should succeed");
        }
        let other_data = format!("rdf:ns:{graph}:metadata");
        redis::cmd("HSET")
            .arg(&other_data)
            .arg("field")
            .arg("value")
            .query::<()>(ctx.conn())
            .unwrap();

        let dropped: String = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(listed_name)
            .query(ctx.conn())
            .expect("RDF.GRAPH DROP should recognize the inserted graph");
        assert_eq!(dropped, "OK");
        assert!(!list_graphs(&mut ctx).iter().any(|(name, _)| name == graph));
        assert_eq!(
            redis::cmd("HGET")
                .arg(&other_data)
                .arg("field")
                .query::<String>(ctx.conn())
                .unwrap(),
            "value"
        );
        for name in [graph].into_iter().chain(other_graphs) {
            let exists: bool = redis::cmd("EXISTS")
                .arg(format!("rdf:ns:{name}:ex"))
                .query(ctx.conn())
                .expect("EXISTS should succeed");
            assert_eq!(exists, name != graph, "namespace ownership for {name}");
        }
        redis::cmd("DEL")
            .arg(other_data)
            .arg(&other_graphs.map(|name| format!("rdf:ns:{name}:ex"))[..])
            .query::<()>(ctx.conn())?;
        Ok(())
    }

    fn test_insert_does_not_register_empty_or_failed_writes(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let empty_graph = &*format!("{}_test_empty_insert_graph", live.run_token());
        let failed_graph = &*format!("{}_test_failed_insert_graph", live.run_token());

        let empty: (i64, i64, i64) = redis::cmd("RDF.INSERT")
            .arg(empty_graph)
            .arg("")
            .query(ctx.conn())
            .expect("Empty RDF.INSERT should succeed without writing");
        assert_eq!(empty, (0, 0, 0));

        redis::cmd("SET")
            .arg(failed_graph)
            .arg("not a graph")
            .query::<()>(ctx.conn())
            .expect("Failed to set up a wrong-type key");
        let (parsed, executed, errors): (i64, i64, i64) = redis::cmd("RDF.INSERT")
            .arg(failed_graph)
            .arg(TRIPLE)
            .query(ctx.conn())
            .expect("RDF.INSERT should report the failed graph writes in its statistics");
        assert_eq!(parsed, 1);
        assert_eq!(executed, 0);
        assert!(errors > 0);

        assert!(!list_graphs(&mut ctx)
            .iter()
            .any(|(name, _)| name == empty_graph || name == failed_graph));
        Ok(())
    }

    fn test_insert_rejects_registry_conflicts_before_writing(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        redis::cmd("SELECT")
            .arg(15)
            .query::<()>(ctx.conn())
            .unwrap();
        let reserved = "rdf:graphs";
        let reserved_insert: RedisResult<Vec<i64>> = redis::cmd("RDF.INSERT")
            .arg(reserved)
            .arg(TRIPLE)
            .query(ctx.conn());
        assert!(
            reserved_insert.is_err(),
            "the registry key cannot be a graph"
        );
        assert!(!redis::cmd("EXISTS")
            .arg(reserved)
            .query::<bool>(ctx.conn())
            .unwrap());

        let created: Option<String> = redis::cmd("SET")
            .arg(reserved)
            .arg("wrong registry type")
            .arg("NX")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(created.as_deref(), Some("OK"));
        let graph = &*format!("{}_test_insert_wrong_registry_type", live.run_token());
        let insert: RedisResult<Vec<i64>> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(TRIPLE)
            .query(ctx.conn());
        let graph_exists = redis::cmd("EXISTS")
            .arg(graph)
            .query::<bool>(ctx.conn())
            .unwrap();
        redis::cmd("DEL")
            .arg(reserved)
            .query::<()>(ctx.conn())
            .unwrap();
        assert!(
            insert.is_err(),
            "an invalid registry should reject the insert"
        );
        assert!(
            !graph_exists,
            "registry validation must reject before any graph write"
        );
        Ok(())
    }
}

mod named_graph_import {
    pub(super) const CASES: &[Case] = cases![Behaviour:
        test_insert_preserves_named_graphs,
        test_bulk_preserves_named_graphs_across_batches,
        test_nquads_skip_resumes_only_without_blank_nodes,
        test_default_trig_collections_keep_array_projection,
        test_bulk_trig_keeps_projectable_lists_whole_and_shared_lists_as_triples,
        test_quad_import_scopes_blank_nodes_and_rejects_invalid_datasets,
    ];

    use super::multi_subject_insert::try_bulk;
    use super::*;

    const TRIG: &str = include_str!("../fixtures/named-graphs.trig");
    const NQUADS: &str = include_str!("../fixtures/named-graphs.nq");
    const G1: &str = "http://example.org/g1";
    const G2: &str = "urn:g'2";

    fn register_dataset(ctx: &mut TestContext<'_, '_>, key: &str) {
        redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();
        ctx.registered_graphs.push(key.to_owned());
    }

    fn rows(ctx: &mut TestContext<'_, '_>, key: &str, query: &str) -> Vec<Vec<String>> {
        let reply: Vec<redis::Value> = redis::cmd("GRAPH.RO_QUERY")
            .arg(key)
            .arg(query)
            .query(ctx.conn())
            .unwrap();
        redis::from_redis_value(reply[1].clone()).unwrap()
    }

    fn assert_membership(ctx: &mut TestContext<'_, '_>, key: &str) -> Outcome {
        let statements = "MATCH (s)-[r]->(o) RETURN coalesce(r.graph, ''), \
                          s.uri, r.predicate, coalesce(o.uri, o.value) \
                          ORDER BY coalesce(r.graph, ''), r.predicate";
        let default = [
            "",
            "http://example.org/default",
            "http://example.org/p",
            "default",
        ];
        let named = |graph| {
            [
                [
                    graph,
                    "http://example.org/s",
                    "http://example.org/label",
                    "named",
                ],
                [
                    graph,
                    "http://example.org/s",
                    "http://example.org/p",
                    "http://example.org/o",
                ],
            ]
        };
        let [g1_literal, g1_resource] = named(G1);
        let [g2_literal, g2_resource] = named(G2);
        assert_eq!(
            rows(ctx, key, statements),
            [default, g1_literal, g1_resource, g2_literal, g2_resource]
        );

        expect_result(
            ctx,
            key,
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
            &select(
                &["s", "p", "o"],
                &[[
                    "<http://example.org/default>",
                    "<http://example.org/p>",
                    r#""default""#,
                ]],
            ),
            RowOrder::Any,
        )?;
        let empty = select::<[&str; 1], _>(&["o"], &[]);
        for query in [
            "SELECT ?o WHERE { <http://example.org/s> <http://example.org/p> ?o }",
            "SELECT ?o WHERE { <http://example.org/s> <http://example.org/label> ?o }",
            "SELECT ?o WHERE { <http://example.org/s> <http://example.org/p>+ ?o }",
        ] {
            expect_result(ctx, key, query, &empty, RowOrder::Any)?;
        }
        expect_result(
            ctx,
            key,
            "ASK { ?s <http://example.org/p> <http://example.org/o> }",
            &ask(false),
            RowOrder::Any,
        )?;

        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(&[key, "*", "<http://example.org/p>", "*", "GRAPH", G2][..])
            .query(ctx.conn())
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            rows(ctx, key, statements),
            [default, g1_literal, g1_resource, g2_literal]
        );

        // Legacy default-graph MERGE must not match an existing named edge.
        let result: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(key)
            .arg("<http://example.org/s> <http://example.org/p> <http://example.org/o> .")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(result, [1, 1, 0]);
        assert_eq!(
            rows(
                ctx,
                key,
                "MATCH (:Resource {uri:'http://example.org/s'})-[r:p]->() \
                            RETURN coalesce(r.graph, ''), r.predicate"
            ),
            [["", "http://example.org/p"]]
        );
        Ok(())
    }

    fn test_insert_preserves_named_graphs(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        for (format, fixture) in [("trig", TRIG), ("nquads", NQUADS)] {
            for explicit in [true, false] {
                let key = format!("{}_named_insert_{format}_{explicit}", live.run_token());
                register_dataset(&mut ctx, &key);
                let mut insert = redis::cmd("RDF.INSERT");
                insert.arg(&key).arg(fixture);
                if explicit {
                    insert.arg(&["FORMAT", format, "ATOMIC"][..]);
                }
                for _ in 0..2 {
                    let reply: Vec<i64> = insert.query(ctx.conn()).unwrap();
                    assert_eq!(reply, [6, 6, 0], "{key}");
                }
                assert_membership(&mut ctx, &key)?;
            }
        }
        Ok(())
    }

    fn test_bulk_preserves_named_graphs_across_batches(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        for extension in ["trig", "nq"] {
            for batch_size in [1, 2, 100] {
                let key = format!("{}_named_bulk_{extension}_{batch_size}", live.run_token());
                register_dataset(&mut ctx, &key);
                let fixture = if extension == "trig" { TRIG } else { NQUADS };
                let batch = batch_size.to_string();
                let reply =
                    try_bulk(&mut ctx, &key, fixture, extension, &["BATCH", &batch]).unwrap();
                let batches = (6_usize.div_ceil(batch_size)) as i64;
                assert_eq!(&reply[..4], &[6, 6, 0, batches], "{key}");
                assert_membership(&mut ctx, &key)?;
            }
        }

        let key = &*format!("{}_named_bulk_trig_unsupported_skip", live.run_token());
        let error = try_bulk(&mut ctx, key, TRIG, "trig", &["SKIP", "1"]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires a line-based RDF format"),
            "{error}"
        );
        let exists: i64 = redis::cmd("EXISTS").arg(key).query(ctx.conn()).unwrap();
        assert_eq!(exists, 0);
        Ok(())
    }

    fn test_nquads_skip_resumes_only_without_blank_nodes(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let key = &*format!("{}_named_bulk_nq_skip", live.run_token());
        register_dataset(&mut ctx, key);
        let reply = try_bulk(&mut ctx, key, NQUADS, "nq", &["SKIP", "3"]).unwrap();
        assert_eq!(reply, [3, 3, 0, 1, 6]);
        let graphs = rows(
            &mut ctx,
            key,
            "MATCH ()-[r]->() RETURN r.graph, r.predicate ORDER BY r.graph, r.predicate",
        );
        assert_eq!(
            graphs,
            [
                [G1, "http://example.org/label"],
                [G2, "http://example.org/label"],
                [G2, "http://example.org/p"],
            ]
        );

        // Blank nodes are scoped to one import, so resuming could not reconnect them.
        let key = &*format!("{}_named_bulk_nq_blank_skip", live.run_token());
        let data = "<urn:s> <urn:p> _:b .\n_:b <urn:p> <urn:o> _:g .\n";
        for skip in ["1", "0"] {
            let result = try_bulk(&mut ctx, key, data, "nq", &["SKIP", skip, "BATCH", "1"]);
            if skip == "1" {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("resume N-Quads with SKIP: line 2"),
                    "{error}"
                );
                let exists: i64 = redis::cmd("EXISTS").arg(key).query(ctx.conn()).unwrap();
                assert_eq!(exists, 0);
            } else {
                assert_eq!(result.unwrap(), [2, 2, 0, 2, 2]);
            }
        }
        redis::cmd("GRAPH.DELETE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();
        Ok(())
    }

    fn test_default_trig_collections_keep_array_projection(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let data = "@prefix ex: <http://example.org/> .\n\
                    ex:s ex:items (\"a\" \"b\") .\n\
                    ex:g { ex:t ex:items (\"c\") . }\n";
        let arrays = "MATCH (n:Resource) WHERE n.uri IN ['http://example.org/s', \
                      'http://example.org/t'] RETURN n.uri, CASE WHEN n.items IS NULL THEN '' \
                      ELSE reduce(acc = '', x IN n.items | acc + x + ',') END ORDER BY n.uri";
        let expected = [
            ["http://example.org/s", "a,b,"],
            ["http://example.org/t", ""],
        ];
        for (name, bulk) in [("named_list_insert", false), ("named_list_bulk", true)] {
            let key = &*format!("{}_{name}", live.run_token());
            let reply = if bulk {
                try_bulk(&mut ctx, key, data, "trig", &[]).unwrap()
            } else {
                redis::cmd("RDF.INSERT")
                    .arg(&[key, data, "FORMAT", "trig"][..])
                    .query(ctx.conn())
                    .unwrap()
            };
            assert_eq!(reply[..3], [8, 6, 0], "{key}");
            assert_eq!(rows(&mut ctx, key, arrays), expected, "{key}");
            redis::cmd("GRAPH.DELETE")
                .arg(key)
                .query::<()>(ctx.conn())
                .unwrap();
        }

        // A cyclic default-graph list is kept as plain triples instead of looping forever.
        let key = &*format!("{}_named_cyclic_list", live.run_token());
        let cyclic = "<urn:s> <urn:items> _:a .\n\
                      _:a <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"x\" .\n\
                      _:a <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> _:b .\n\
                      _:b <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"y\" .\n\
                      _:b <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> _:a .\n\
                      <urn:s> <urn:p> <urn:o> <urn:g> .\n";
        let reply: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(&[key, cyclic, "FORMAT", "nquads"][..])
            .query(ctx.conn())
            .unwrap();
        assert_eq!(reply, [6, 4, 0]);
        redis::cmd("GRAPH.DELETE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();
        Ok(())
    }

    /// `BATCH 1` would split a list across batches; bulk TriG keeps a single-reference list whole.
    /// A list with two references stays as triples, so neither reference is lost.
    fn test_bulk_trig_keeps_projectable_lists_whole_and_shared_lists_as_triples(
        live: &mut Live,
    ) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let data = "@prefix ex: <http://example.org/> .\n\
                    ex:s ex:items (\"a\" \"b\") .\n\
                    ex:u ex:p _:h ; ex:q _:h .\n\
                    _:h <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"x\" ;\n\
                        <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> \
                        <http://www.w3.org/1999/02/22-rdf-syntax-ns#nil> .\n";
        let arrays = "MATCH (n:Resource) WHERE n.uri IN ['http://example.org/s', \
                      'http://example.org/u'] RETURN n.uri, CASE WHEN n.items IS NULL THEN '' \
                      ELSE reduce(acc = '', x IN n.items | acc + x + ',') END, \
                      toString(n.p IS NULL AND n.q IS NULL) ORDER BY n.uri";
        let shared = "MATCH (:Resource {uri: 'http://example.org/u'})-[r]->(h:BlankNode) \
                      RETURN r.predicate ORDER BY r.predicate";
        for (name, options) in [
            ("bulk_batch_1", Some(&["BATCH", "1"][..])),
            ("bulk", Some(&[][..])),
            ("insert", None),
        ] {
            let key = &*format!("{}_list_batches_{name}", live.run_token());
            let reply = match options {
                Some(options) => try_bulk(&mut ctx, key, data, "trig", options).unwrap(),
                None => redis::cmd("RDF.INSERT")
                    .arg(&[key, data, "FORMAT", "trig"][..])
                    .query(ctx.conn())
                    .unwrap(),
            };
            assert_eq!((reply[0], reply[2]), (9, 0), "{key}: {reply:?}");
            assert_eq!(
                rows(&mut ctx, key, arrays),
                [
                    ["http://example.org/s", "a,b,", "true"],
                    ["http://example.org/u", "", "true"],
                ],
                "{key}"
            );
            assert_eq!(
                rows(&mut ctx, key, shared),
                [["http://example.org/p"], ["http://example.org/q"]],
                "{key}"
            );
            redis::cmd("GRAPH.DELETE")
                .arg(key)
                .query::<()>(ctx.conn())
                .unwrap();
        }

        // Lists that must stay as RDF structure even when the mapper sees only part of their uses:
        // the other reference in a later batch, a named-graph use, or a later scalar value.
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        let list = format!("_:h <{rdf}first> \"x\" .\n_:h <{rdf}rest> <{rdf}nil> .\n");
        let structure = "MATCH (s:Resource {uri: 'http://example.org/s'}) \
                         OPTIONAL MATCH (s)-[r]->(:BlankNode)-[f]->() \
                         WHERE f.predicate ENDS WITH '#first' \
                         RETURN coalesce(toString(s.p), ''), coalesce(toString(s.items), ''), \
                         toString(count(r))";
        let cases = [
            (
                "split_shared_head",
                format!(
                    "<http://example.org/s> <http://example.org/p> _:h .\n{list}\
                     <http://example.org/s> <http://example.org/q> _:h .\n"
                ),
                Some(&["BATCH", "3"][..]),
                ["", "", "2"],
            ),
            (
                "named_graph_use",
                format!(
                    "<http://example.org/s> <http://example.org/p> _:h .\n{list}\
                     <http://example.org/g> {{ <http://example.org/t> <http://example.org/q> _:h . }}\n"
                ),
                None,
                ["", "", "1"],
            ),
            (
                "later_scalar",
                format!(
                    "<http://example.org/s> <http://example.org/items> _:h .\n\
                     <http://example.org/s> <http://example.org/items> \"later\" .\n{list}"
                ),
                Some(&["BATCH", "2"][..]),
                ["", "later", "1"],
            ),
        ];
        for (name, data, bulk, expected) in cases {
            let key = &*format!("{}_kept_list_{name}", live.run_token());
            let reply = match bulk {
                Some(options) => try_bulk(&mut ctx, key, &data, "trig", options).unwrap(),
                None => redis::cmd("RDF.INSERT")
                    .arg(&[key, data.as_str(), "FORMAT", "trig"][..])
                    .query(ctx.conn())
                    .unwrap(),
            };
            assert_eq!(reply[2], 0, "{key}: {reply:?}");
            assert_eq!(rows(&mut ctx, key, structure), [expected], "{key}");
            redis::cmd("GRAPH.DELETE")
                .arg(key)
                .query::<()>(ctx.conn())
                .unwrap();
        }
        Ok(())
    }

    fn test_quad_import_scopes_blank_nodes_and_rejects_invalid_datasets(
        live: &mut Live,
    ) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let key = &*format!("{}_named_blank_scope", live.run_token());
        let data = "<urn:s> <urn:p> _:b _:g .\n_:b <urn:p> <urn:o> _:g .";
        for _ in 0..2 {
            let reply: Vec<i64> = redis::cmd("RDF.INSERT")
                .arg(&[key, data, "FORMAT", "nquads", "ATOMIC"][..])
                .query(ctx.conn())
                .unwrap();
            assert_eq!(reply, [2, 2, 0]);
        }
        let groups = rows(
            &mut ctx,
            key,
            "MATCH ()-[r]->() RETURN r.graph, toString(count(r))",
        );
        assert_eq!(groups.len(), 2);
        assert_ne!(groups[0][0], groups[1][0]);
        assert!(groups
            .iter()
            .all(|row| row[0].starts_with("_:") && row[1] == "2"));
        redis::cmd("GRAPH.DELETE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();

        let key = &*format!("{}_named_bad_dataset", live.run_token());
        let error = redis::cmd("RDF.INSERT")
            .arg(
                &[
                    key,
                    "<urn:s> <urn:p> <urn:o> .\n<urn:g> { <urn:s> <urn:p>",
                    "FORMAT",
                    "trig",
                ][..],
            )
            .query::<Vec<i64>>(ctx.conn())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("line 2 column 26: Unexpected end"),
            "{error}"
        );
        let exists: i64 = redis::cmd("EXISTS").arg(key).query(ctx.conn()).unwrap();
        assert_eq!(exists, 0);
        Ok(())
    }
}

mod multi_subject_insert {
    pub(super) const CASES: &[Case] = cases![Behaviour:
        test_multi_subject_paths_agree,
        test_multi_subject_keeps_type_and_late_required_property_together,
        test_multi_subject_bulk_parse_errors_and_skip,
        test_multi_subject_turtle_partial_write_and_fresh_graph_recovery,
        test_multi_subject_registers_only_after_execution_succeeds,
        test_multi_subject_atomic_failure_writes_nothing,
        test_multi_subject_bulk_reports_errors_and_committed_batches,
        test_multi_subject_large_input_is_stored_completely,
        test_multi_subject_atomic_size_limit,
    ];

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{thread, time::Duration};

    const EX: &str = "https://example.org/";
    const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

    /// Render triples as N-Triples, which is also valid Turtle.
    fn render<S: AsRef<str>, O: AsRef<str>>(triples: &[(S, &str, O)]) -> String {
        triples
            .iter()
            .map(|(s, p, o)| format!("<{EX}{}> <{p}> <{EX}{}> .\n", s.as_ref(), o.as_ref()))
            .collect()
    }

    fn knows() -> String {
        format!("{EX}knows")
    }

    fn insert(
        ctx: &mut TestContext<'_, '_>,
        graph: &str,
        data: &str,
        atomic: bool,
    ) -> RedisResult<Vec<i64>> {
        let mut cmd = redis::cmd("RDF.INSERT");
        cmd.arg(graph).arg(data);
        if atomic {
            cmd.arg("ATOMIC");
        }
        cmd.query(ctx.conn())
    }

    pub(super) fn try_bulk(
        ctx: &mut TestContext<'_, '_>,
        graph: &str,
        data: &str,
        ext: &str,
        options: &[&str],
    ) -> RedisResult<Vec<i64>> {
        static FIXTURE_ID: AtomicUsize = AtomicUsize::new(0);
        let id = FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-upstream-{id}.{ext}", ctx.live.run_token());
        let path = ctx
            .live
            .write_fixture(&name, data)
            .expect("fixture should be writable");
        redis::cmd("RDF.BULK_INSERT")
            .arg(graph)
            .arg(path)
            .arg(options)
            .query(ctx.conn())
    }

    fn bulk(
        ctx: &mut TestContext<'_, '_>,
        graph: &str,
        data: &str,
        ext: &str,
        options: &[&str],
    ) -> Vec<i64> {
        try_bulk(ctx, graph, data, ext, options).expect("RDF.BULK_INSERT should succeed")
    }

    /// Delete the graph, so that a reused server starts clean.
    fn reset(ctx: &mut TestContext<'_, '_>, graph: &str) {
        let _: RedisResult<redis::Value> = redis::cmd("GRAPH.DELETE").arg(graph).query(ctx.conn());
    }

    /// Run a query that returns one column.
    fn column(ctx: &mut TestContext<'_, '_>, graph: &str, query: &str) -> Vec<String> {
        let (_, rows, _): (redis::Value, Vec<Vec<String>>, redis::Value) =
            redis::cmd("GRAPH.QUERY")
                .arg(graph)
                .arg(query)
                .query(ctx.conn())
                .expect("GRAPH.QUERY should succeed");
        rows.into_iter().flatten().collect()
    }

    fn nodes(ctx: &mut TestContext<'_, '_>, graph: &str) -> Vec<String> {
        column(ctx, graph, "MATCH (n) RETURN n.uri ORDER BY n.uri")
    }

    /// Every relationship in the graph, whatever its type.
    fn edges(ctx: &mut TestContext<'_, '_>, graph: &str) -> Vec<String> {
        column(
            ctx,
            graph,
            "MATCH (a)-[r]->(b) \
             WITH a.uri + ' ' + type(r) + ' ' + r.predicate + ' ' + b.uri AS edge \
             RETURN edge ORDER BY edge",
        )
    }

    /// The `ex:knows` relationship as [`edges`] returns it.
    fn edge(subject: &str, object: &str) -> String {
        format!("{EX}{subject} knows {EX}knows {EX}{object}")
    }

    fn assert_alive(ctx: &mut TestContext<'_, '_>) {
        let pong: String = redis::cmd("PING").query(ctx.conn()).expect("server is up");
        assert_eq!(pong, "PONG");
    }

    fn test_multi_subject_paths_agree(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let ctx = &mut ctx;
        let graph = &*format!("{}_multi_subject_paths", live.run_token());
        let predicate = knows();

        let inputs = [
            ("basic", [("a", "b"), ("c", "d")]),
            ("reversed", [("c", "d"), ("a", "b")]),
            ("shared target", [("a", "b"), ("c", "b")]),
            ("shared target reversed", [("c", "b"), ("a", "b")]),
            ("chained", [("a", "b"), ("b", "c")]),
        ];
        for (name, input) in inputs {
            let data = render(&input.map(|(s, o)| (s, predicate.as_str(), o)));
            let mut expected_nodes: Vec<_> = input
                .iter()
                .flat_map(|(s, o)| [s, o])
                .map(|n| format!("{EX}{n}"))
                .collect();
            expected_nodes.sort();
            expected_nodes.dedup();
            let mut expected_edges = input.map(|(s, o)| edge(s, o));
            expected_edges.sort();

            let mut check =
                |path: &str, load: &dyn Fn(&mut TestContext<'_, '_>) -> Vec<i64>, reply: &[i64]| {
                    reset(ctx, graph);
                    assert_eq!(load(ctx), reply, "{name}, {path}: counters");
                    assert_eq!(nodes(ctx, graph), expected_nodes, "{name}, {path}: nodes");
                    assert_eq!(edges(ctx, graph), expected_edges, "{name}, {path}: edges");
                };
            check(
                "plain",
                &|ctx| insert(ctx, graph, &data, false).unwrap(),
                &[2, 2, 0],
            );
            check(
                "ATOMIC",
                &|ctx| insert(ctx, graph, &data, true).unwrap(),
                &[2, 2, 0],
            );
            for (ext, last_line) in [("nt", 2), ("ttl", 0)] {
                for (batch, batches) in [("1", 2), ("2", 1)] {
                    check(
                        &format!("bulk {ext} BATCH {batch}"),
                        &|ctx| bulk(ctx, graph, &data, ext, &["BATCH", batch]),
                        &[2, 2, 0, batches, last_line],
                    );
                }
            }
        }
        Ok(())
    }

    /// Start an empty graph with a mandatory property on `Bad` nodes.
    fn constrained_graph(ctx: &mut TestContext<'_, '_>, graph: &str) {
        reset(ctx, graph);
        let _: redis::Value = redis::cmd("GRAPH.CONSTRAINT")
            .arg("CREATE")
            .arg(graph)
            .arg(&["MANDATORY", "NODE", "Bad", "PROPERTIES", "1", "required"])
            .query(ctx.conn())
            .expect("GRAPH.CONSTRAINT should succeed");
        let status = "CALL db.constraints() YIELD status RETURN status";
        for _ in 0..100 {
            if column(ctx, graph, status) == ["OPERATIONAL"] {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("constraint did not become operational");
    }

    /// The second subject lacks the required property and fails its write.
    fn failing_input(ctx: &mut TestContext<'_, '_>, graph: &str) -> String {
        constrained_graph(ctx, graph);
        let predicate = knows();
        render(&[
            ("a", predicate.as_str(), "b"),
            ("c", RDF_TYPE, "Bad"),
            ("d", predicate.as_str(), "e"),
        ])
    }

    fn test_multi_subject_keeps_type_and_late_required_property_together(
        live: &mut Live,
    ) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_subject_required_property", live.run_token());
        let predicate = knows();
        let mut triples = vec![("s", RDF_TYPE, "Bad".to_string())];
        triples.extend((0..110).map(|i| ("s", predicate.as_str(), format!("o{i}"))));
        let data = format!("{}<{EX}s> <{EX}required> \"value\" .", render(&triples));
        let query = "MATCH (n:Bad) RETURN n.required";
        for atomic in [false, true] {
            constrained_graph(&mut ctx, graph);
            assert_eq!(insert(&mut ctx, graph, &data, atomic).unwrap(), [112, 1, 0]);
            assert_eq!(column(&mut ctx, graph, query), ["value"]);
        }

        for (ext, last_line) in [("nt", 112), ("ttl", 0)] {
            constrained_graph(&mut ctx, graph);
            assert_eq!(
                bulk(&mut ctx, graph, &data, ext, &[]),
                [112, 1, 0, 1, last_line]
            );
            assert_eq!(column(&mut ctx, graph, query), ["value"]);
            assert_eq!(
                column(&mut ctx, graph, "MATCH (n:Resource) RETURN n.uri").len(),
                112
            );
        }
        Ok(())
    }

    fn test_multi_subject_bulk_parse_errors_and_skip(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_multi_subject_bulk_parse_error", live.run_token());
        let predicate = knows();
        let first = render(&[
            ("a", predicate.as_str(), "b"),
            ("c", predicate.as_str(), "d"),
        ]);
        let last = render(&[("e", predicate.as_str(), "f")]);
        let data = format!("{first}malformed\n{last}");
        for stop in [&["STOPONERROR"][..], &["MAXERRORS", "1"]] {
            reset(&mut ctx, graph);
            assert_eq!(
                bulk(
                    &mut ctx,
                    graph,
                    &data,
                    "nt",
                    &[&["BATCH", "2"], stop].concat()
                ),
                [2, 2, 1, 1, 2]
            );
            assert_eq!(edges(&mut ctx, graph), [edge("a", "b"), edge("c", "d")]);
        }
        reset(&mut ctx, graph);
        let data_with_trailing_comment =
            format!("{data}# trailing comment\n").replace('\n', "\r\n");
        assert_eq!(
            bulk(
                &mut ctx,
                graph,
                &data_with_trailing_comment,
                "nt",
                &["SKIP", "3", "STOPONERROR"]
            ),
            [1, 1, 0, 1, 4]
        );
        assert_eq!(edges(&mut ctx, graph), [edge("e", "f")]);

        for ext in ["ttl", "trig"] {
            reset(&mut ctx, graph);
            assert!(try_bulk(&mut ctx, graph, &data, ext, &[]).is_err());
            assert!(try_bulk(&mut ctx, graph, &first, ext, &["SKIP", "1"]).is_err());
            let exists: bool = redis::cmd("EXISTS").arg(graph).query(ctx.conn()).unwrap();
            assert!(!exists);
        }
        Ok(())
    }

    fn test_multi_subject_turtle_partial_write_and_fresh_graph_recovery(
        live: &mut Live,
    ) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_multi_subject_bulk_partial_blank_node", live.run_token());
        let data = format!("_:worker <{EX}knows> <{EX}target> .\n<{EX}a> <{RDF_TYPE}> <{EX}Bad> .");
        constrained_graph(&mut ctx, graph);
        assert_eq!(bulk(&mut ctx, graph, &data, "ttl", &[]), [2, 1, 1, 0, 0]);
        let blank_nodes = "MATCH (a:BlankNode)-[:knows]->() RETURN a.uri";
        assert_eq!(column(&mut ctx, graph, blank_nodes).len(), 1);

        let fresh = &*format!("{}_multi_subject_bulk_fresh_graph", live.run_token());
        constrained_graph(&mut ctx, fresh);
        let repaired = format!("{data}\n<{EX}a> <{EX}required> \"value\" .");
        assert_eq!(
            bulk(&mut ctx, fresh, &repaired, "ttl", &[]),
            [3, 2, 0, 1, 0]
        );
        assert_eq!(column(&mut ctx, fresh, blank_nodes).len(), 1);
        assert_eq!(
            column(&mut ctx, fresh, "MATCH (n:Bad) RETURN n.required"),
            ["value"]
        );
        Ok(())
    }

    fn test_multi_subject_registers_only_after_execution_succeeds(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!(
            "{}_multi_subject_registry_partial_success",
            live.run_token()
        );
        let data = failing_input(&mut ctx, graph);
        let registered = |ctx: &mut TestContext<'_, '_>| {
            redis::cmd("SISMEMBER")
                .arg("rdf:graphs")
                .arg(graph)
                .query::<bool>(ctx.conn())
                .unwrap()
        };

        assert_eq!(insert(&mut ctx, graph, &data, true).unwrap(), [3, 0, 1]);
        assert!(nodes(&mut ctx, graph).is_empty());
        assert!(!registered(&mut ctx));

        let result = insert(&mut ctx, graph, &data, false).unwrap();
        ctx.registered_graphs.push(graph.to_owned());
        assert_eq!(result, [3, 2, 1]);
        assert_eq!(edges(&mut ctx, graph), [edge("a", "b"), edge("d", "e")]);
        assert!(registered(&mut ctx));
        Ok(())
    }

    fn test_multi_subject_atomic_failure_writes_nothing(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_multi_subject_rollback", live.run_token());
        let data = failing_input(&mut ctx, graph);
        let existing = format!("<{EX}a> <{EX}knows> <{EX}original> .");
        assert_eq!(
            insert(&mut ctx, graph, &existing, false).unwrap(),
            [1, 1, 0]
        );
        assert_eq!(
            column(
                &mut ctx,
                graph,
                &format!("MATCH (n:Resource {{uri: '{EX}a'}}) SET n.name = 'before' RETURN n.name")
            ),
            ["before"]
        );
        let existing_nodes = nodes(&mut ctx, graph);
        let existing_edges = edges(&mut ctx, graph);
        let data = format!("<{EX}a> <{EX}name> \"after\" .\n{data}");

        assert_eq!(insert(&mut ctx, graph, &data, true).unwrap(), [4, 0, 1]);
        assert_eq!(nodes(&mut ctx, graph), existing_nodes);
        assert_eq!(edges(&mut ctx, graph), existing_edges);
        assert_eq!(
            column(
                &mut ctx,
                graph,
                &format!("MATCH (n:Resource {{uri: '{EX}a'}}) RETURN n.name")
            ),
            ["before"]
        );

        constrained_graph(&mut ctx, graph);
        let predicate = knows();
        let mut triples: Vec<_> = (0..110)
            .map(|i| ("s", predicate.as_str(), format!("o{i}")))
            .collect();
        triples.push(("s", RDF_TYPE, "Bad".to_string()));
        assert_eq!(
            insert(&mut ctx, graph, &render(&triples), true).unwrap(),
            [111, 0, 1]
        );
        assert!(nodes(&mut ctx, graph).is_empty());
        assert!(edges(&mut ctx, graph).is_empty());
        Ok(())
    }

    fn test_multi_subject_bulk_reports_errors_and_committed_batches(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_multi_subject_bulk_errors", live.run_token());

        // Later successes count, but never advance the checkpoint past a failed batch.
        for (batch, batches, last_line) in [("1", 2, 1), ("2", 1, 0), ("1000", 0, 0)] {
            for (ext, last_line) in [("nt", last_line), ("ttl", 0)] {
                let data = failing_input(&mut ctx, graph);
                assert_eq!(
                    bulk(&mut ctx, graph, &data, ext, &["BATCH", batch]),
                    [3, 2, 1, batches, last_line],
                    "{ext} BATCH {batch}"
                );
                assert_eq!(edges(&mut ctx, graph), [edge("a", "b"), edge("d", "e")]);
                assert_eq!(nodes(&mut ctx, graph).len(), 4);
            }
        }

        for (ext, reply) in [("nt", [2, 1, 1, 1, 1]), ("ttl", [3, 1, 1, 1, 0])] {
            for stop in [&["STOPONERROR"][..], &["MAXERRORS", "1"]] {
                let data = failing_input(&mut ctx, graph);
                let options = [&["BATCH", "1"], stop].concat();
                assert_eq!(
                    bulk(&mut ctx, graph, &data, ext, &options),
                    reply,
                    "{ext} {stop:?}"
                );
                assert_eq!(edges(&mut ctx, graph), [edge("a", "b")]);
            }
        }
        Ok(())
    }

    /// `count` triples that each have their own subject.
    fn many_subjects(count: usize) -> String {
        let predicate = knows();
        let triples: Vec<_> = (0..count)
            .map(|i| (format!("s{i}"), predicate.as_str(), format!("o{i}")))
            .collect();
        render(&triples)
    }

    fn test_multi_subject_large_input_is_stored_completely(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_multi_subject_large", live.run_token());

        reset(&mut ctx, graph);
        assert_eq!(
            bulk(&mut ctx, graph, &many_subjects(1000), "nt", &[]),
            [1000, 1000, 0, 1, 1000]
        );
        assert_eq!(edges(&mut ctx, graph).len(), 1000);

        let predicate = knows();
        let triples: Vec<_> = (0..1000)
            .map(|i| ("s".to_string(), predicate.as_str(), format!("o{i}")))
            .collect();
        let data = render(&triples);
        reset(&mut ctx, graph);
        assert_eq!(
            bulk(&mut ctx, graph, &data, "nt", &[]),
            [1000, 0, 1000, 0, 0]
        );
        assert!(insert(&mut ctx, graph, &data, false).is_err());
        let exists: bool = redis::cmd("EXISTS").arg(graph).query(ctx.conn()).unwrap();
        assert!(!exists);

        assert_eq!(
            bulk(&mut ctx, graph, &data, "nt", &["BATCH", "100"]),
            [1000, 10, 0, 10, 1000]
        );
        assert_eq!(edges(&mut ctx, graph).len(), 1000);

        assert_alive(&mut ctx);
        Ok(())
    }

    fn test_multi_subject_atomic_size_limit(live: &mut Live) -> Outcome {
        let mut ctx = TestContext::new(live)?;
        let graph = &*format!("{}_multi_subject_atomic_limit", live.run_token());

        reset(&mut ctx, graph);
        assert_eq!(
            insert(&mut ctx, graph, &many_subjects(150), true).unwrap(),
            [150, 150, 0]
        );
        assert_eq!(edges(&mut ctx, graph).len(), 150);

        reset(&mut ctx, graph);
        assert!(insert(&mut ctx, graph, &many_subjects(1000), true).is_err());
        let exists: bool = redis::cmd("EXISTS").arg(graph).query(ctx.conn()).unwrap();
        assert!(!exists, "a refused insert should not create the graph");

        assert_alive(&mut ctx);
        Ok(())
    }
}

fn test_query_result_decoding_preserves_rdf_types(live: &mut Live) -> Outcome {
    use RowOrder::{Any, Exact};

    let mut ctx = TestContext::new(live)?;
    let graph = &*format!("{}_test_query_result_decoding", live.run_token());
    // Blank-node scopes differ per insert, so a reused graph would add bindings.
    let _: RedisResult<redis::Value> = redis::cmd("RDF.GRAPH")
        .arg("DROP")
        .arg(graph)
        .query(ctx.conn());
    let _: RedisResult<redis::Value> = redis::cmd("GRAPH.DELETE").arg(graph).query(ctx.conn());
    let _: String = redis::cmd("RDF.GRAPH")
        .arg("CREATE")
        .arg(graph)
        .query(ctx.conn())
        .unwrap();
    let data = r#"
        <urn:a> <urn:knows> <urn:b> ;
            <urn:word> "word" ;
            <urn:rank> 10, 2 ;
            <urn:blank> _:class ;
            <urn:label> "Bonjour"@fr ;
            <urn:code> "01"^^<http://www.w3.org/2001/XMLSchema#integer> ;
            <https://example.org/value> 42 .
    "#;
    assert_eq!(
        redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(data)
            .arg(&["FORMAT", "turtle"])
            .query::<Vec<i64>>(ctx.conn())
            .unwrap(),
        [8, 1, 0]
    );

    let select_iri = "SELECT ?s ?o WHERE { ?s <urn:knows> ?o }";
    let parsed = falkorsemantic_parser::SparqlParser::new()
        .parse(select_iri)
        .unwrap();
    let cypher = falkorsemantic_mapper::query::SparqlToCypher::new()
        .translate(&parsed)
        .unwrap();
    type CompactRow = Vec<(i64, Vec<redis::Value>)>;
    let (columns, rows, _): (Vec<(i64, String)>, Vec<CompactRow>, redis::Value) =
        redis::cmd("GRAPH.QUERY")
            .arg(graph)
            .arg(cypher.query)
            .arg("--compact")
            .query(ctx.conn())
            .unwrap();
    assert_eq!(columns, [(1, "s".into()), (1, "o".into())]);
    let [row] = rows.as_slice() else {
        panic!("expected one raw FalkorDB row, got {rows:?}");
    };
    assert_eq!(row.len(), 2);
    for ((tag, properties), uri) in row.iter().zip(["urn:a", "urn:b"]) {
        assert_eq!(*tag, 10);
        let value = properties.as_chunks::<2>().0.iter().find_map(|entry| {
            if redis::from_redis_value_ref::<String>(&entry[0])
                .ok()
                .as_deref()
                == Some("uri")
            {
                redis::from_redis_value_ref::<(i64, String)>(&entry[1]).ok()
            } else {
                None
            }
        });
        assert_eq!(value, Some((2, uri.to_string())));
    }

    let mut expect = |sparql: &str, expected: SparqlResults, order| {
        expect_result(&mut ctx, graph, sparql, &expected, order)
    };
    let integer = |value: &str| format!("\"{value}\"^^{}", super::XSD_INTEGER);
    expect(
        select_iri,
        select(&["s", "o"], &[["<urn:a>", "<urn:b>"]]),
        Any,
    )?;
    expect(
        "SELECT ?blank ?repeat ?label ?code ?missing ?decimal ?boolean ?asText WHERE {
            <urn:a> <urn:blank> ?blank, ?repeat ; <urn:label> ?label ; <urn:code> ?code .
            OPTIONAL { <urn:a> <urn:missing> ?missing }
            BIND(2.50 AS ?decimal)
            BIND(1 < 2 AS ?boolean)
            BIND(STR(<urn:word>) AS ?asText)
        }",
        select(
            &[
                "blank", "repeat", "label", "code", "missing", "decimal", "boolean", "asText",
            ],
            &[[
                "_:b",
                "_:b",
                r#""Bonjour"@fr"#,
                &integer("01"),
                "",
                r#""2.50"^^<http://www.w3.org/2001/XMLSchema#decimal>"#,
                r#""true"^^<http://www.w3.org/2001/XMLSchema#boolean>"#,
                r#""urn:word""#,
            ]],
        ),
        Any,
    )?;
    expect("ASK { <urn:a> <urn:knows> <urn:b> }", ask(true), Any)?;
    expect(
        "SELECT ?iri ?text ?node ?fallback ?tagged WHERE {
            <urn:a> <urn:knows> ?o
            OPTIONAL { <urn:a> <urn:missing> ?missing }
            BIND(IF(true, <urn:c>, \"text\") AS ?iri)
            BIND(IF(false, <urn:c>, \"text\") AS ?text)
            BIND(COALESCE(?o, <urn:fallback>) AS ?node)
            BIND(COALESCE(?missing, <urn:fallback>) AS ?fallback)
            BIND(COALESCE(\"a\"@en, \"b\"@fr) AS ?tagged)
        }",
        select(
            &["iri", "text", "node", "fallback", "tagged"],
            &[[
                "<urn:c>",
                r#""text""#,
                "<urn:b>",
                "<urn:fallback>",
                r#""a"@en"#,
            ]],
        ),
        Any,
    )?;

    // Stored, constant and computed forms of one RDF term are not distinct.
    expect(
        "SELECT DISTINCT ?x WHERE { { <urn:a> <urn:word> ?x } UNION { BIND(\"word\" AS ?x) } UNION { BIND(STR(\"word\") AS ?x) } }",
        select(&["x"], &[[r#""word""#]]), Any,
    )?;
    expect(
        "SELECT DISTINCT ?x WHERE { { BIND(<urn:c> AS ?x) } UNION { BIND(IF(true, <urn:c>, \"text\") AS ?x) } }",
        select(&["x"], &[["<urn:c>"]]), Any,
    )?;
    // Sort keys of non-projected variables do not split DISTINCT rows.
    expect(
        "SELECT DISTINCT ?s WHERE { ?s <urn:rank> ?n } ORDER BY ?n",
        select(&["s"], &[["<urn:a>"]]),
        Exact,
    )?;
    expect(
        "SELECT ?x WHERE { ?s <urn:knows> ?o BIND(COALESCE(?o, \"fallback\") AS ?x) } ORDER BY ?x",
        select(&["x"], &[["<urn:b>"]]),
        Exact,
    )?;
    expect(
        "SELECT ?x WHERE { { BIND(\"b\" AS ?x) } UNION { BIND(\"a\" AS ?x) } } ORDER BY STR(?x)",
        select(&["x"], &[[r#""a""#], [r#""b""#]]),
        Exact,
    )?;
    expect(
        "SELECT ?x WHERE { { BIND(\"a\" AS ?x) } UNION { BIND(\"b\" AS ?x) } } ORDER BY DESC(UCASE(?x))",
        select(&["x"], &[[r#""b""#], [r#""a""#]]), Exact,
    )?;
    expect(
        "SELECT ?x WHERE { BIND(2 AS ?x) } ORDER BY (?x + 1)",
        select(&["x"], &[[integer("2")]]),
        Exact,
    )?;
    // Typed numbers order by value, not by their lexical form, and integers stay exact.
    expect(
        "SELECT ?x WHERE { <urn:a> <urn:rank> ?x } ORDER BY ?x",
        select(&["x"], &[[integer("2")], [integer("10")]]),
        Exact,
    )?;
    expect(
        "SELECT ?x WHERE { { BIND(9007199254740993 AS ?x) } UNION { BIND(9007199254740992 AS ?x) } } ORDER BY ?x DESC(STR(?x)) LIMIT 1",
        select(&["x"], &[[integer("9007199254740992")]]), Exact,
    )?;
    // DISTINCT keeps the first complete sort-key tuple of each binding.
    expect(
        "SELECT DISTINCT ?s WHERE {
            { BIND(<urn:a> AS ?s) BIND(1 AS ?n) BIND(100 AS ?m) } UNION
            { BIND(<urn:a> AS ?s) BIND(2 AS ?n) BIND(0 AS ?m) } UNION
            { BIND(<urn:b> AS ?s) BIND(1 AS ?n) BIND(50 AS ?m) }
        } ORDER BY ?n ?m LIMIT 1",
        select(&["s"], &[["<urn:b>"]]),
        Exact,
    )?;
    // A sort variable bound in only some branches is unbound, and sorts first.
    expect(
        "SELECT ?s ?n WHERE { { ?s <urn:rank> ?n } UNION { ?s <urn:word> ?w } } ORDER BY ?n",
        select(
            &["s", "n"],
            &[
                ["<urn:a>", ""],
                ["<urn:a>", &integer("2")],
                ["<urn:a>", &integer("10")],
            ],
        ),
        Exact,
    )
}

fn test_insert_preserves_rdf_literal_and_predicate_identity(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let fixtures = [
        ("https://example.org/name", r#""Alice"@en"#, None),
        ("https://example.org/name", r#""אליס"@he"#, None),
        ("https://other.example/name", r#""Alice Smith""#, None),
        (
            "https://example.org/code",
            "01",
            Some(r#""01"^^<http://www.w3.org/2001/XMLSchema#integer>"#),
        ),
        (
            "https://example.org/code",
            r#""1"^^<http://www.w3.org/2001/XMLSchema#integer>"#,
            None,
        ),
        ("https://example.org/uri", r#""external identifier""#, None),
        ("https://example.org/isBlank", r#""user supplied""#, None),
        ("https://example.org/first-name", r#""hyphen""#, None),
        ("https://example.org/first_name", r#""underscore""#, None),
        (
            "https://example.org/decimal",
            "+0.250",
            Some(r#""+0.250"^^<http://www.w3.org/2001/XMLSchema#decimal>"#),
        ),
        (
            "https://example.org/double",
            "1.E+03",
            Some(r#""1.E+03"^^<http://www.w3.org/2001/XMLSchema#double>"#),
        ),
    ];
    let terms: Vec<_> = fixtures
        .iter()
        .map(|(predicate, lexical, term)| {
            [format!("<{predicate}>"), term.unwrap_or(lexical).into()]
        })
        .collect();
    let expected = select(&["p", "o"], &terms);
    let lines: Vec<_> = fixtures
        .iter()
        .map(|(predicate, lexical, _)| format!("<urn:alice> <{predicate}> {lexical}."))
        .collect();
    let graph = &*format!("{}_test_literal_identity_round_trip", live.run_token());
    let blank_graph = &*format!("{}_test_literal_identity_blank_subject", live.run_token());
    let list_graph = &*format!(
        "{}_test_literal_identity_numeric_collection",
        live.run_token()
    );
    // Start from empty graphs so reruns against a shared server stay independent.
    for name in [graph, blank_graph, list_graph] {
        let _: RedisResult<i64> = redis::cmd("DEL").arg(name).query(ctx.conn());
        ctx.registered_graphs.push(name.to_string());
    }
    let initial: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(graph)
        .arg(lines.join("\n"))
        .arg(&["FORMAT", "turtle"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(initial, [11, 1, 0]);

    let expect_terms = |ctx: &mut TestContext<'_, '_>| {
        expect_result(
            ctx,
            graph,
            "SELECT ?p ?o WHERE { <urn:alice> ?p ?o }",
            &expected,
            RowOrder::Any,
        )
    };
    expect_terms(&mut ctx)?;

    // Repeated writes in reverse order must leave the same RDF statements.
    for line in lines.iter().rev() {
        let reply: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(line)
            .arg(&["FORMAT", "turtle"])
            .query(ctx.conn())
            .unwrap();
        assert_eq!(reply, [1, 1, 0]);
    }
    expect_terms(&mut ctx)?;

    // Check the stored graph directly, independently of the SPARQL translator.
    let count = |ctx: &mut TestContext<'_, '_>, graph: &str, cypher: &str| -> i64 {
        let reply: redis::Value = redis::cmd("GRAPH.QUERY")
            .arg(graph)
            .arg(cypher)
            .query(ctx.conn())
            .unwrap();
        match reply {
            redis::Value::Array(parts) => match &parts[1] {
                redis::Value::Array(rows) => match &rows[..] {
                    [redis::Value::Array(values)] => match values[..] {
                        [redis::Value::Int(n)] => n,
                        ref values => panic!("Unexpected row: {values:?}"),
                    },
                    rows => panic!("Unexpected rows: {rows:?}"),
                },
                rows => panic!("Unexpected rows: {rows:?}"),
            },
            reply => panic!("Unexpected reply: {reply:?}"),
        }
    };
    assert_eq!(
        count(
            &mut ctx,
            graph,
            "MATCH (s:Resource {uri: 'urn:alice'}) WHERE s.isBlank = false RETURN count(s)"
        ),
        1
    );
    assert_eq!(
        count(
            &mut ctx,
            graph,
            "MATCH (:Resource {uri: 'urn:alice'})-[r]->(:Literal) RETURN count(r)"
        ),
        11
    );

    // `uri` and `isBlank` predicates must not overwrite blank-node metadata.
    let reply: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(blank_graph)
        .arg(
            r#"_:b <https://example.org/uri> "external identifier" ;
                   <https://example.org/isBlank> "user supplied" ."#,
        )
        .arg(&["FORMAT", "turtle"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(reply, [2, 1, 0]);
    assert_eq!(
        count(
            &mut ctx,
            blank_graph,
            "MATCH (b:BlankNode)-[r]->(:Literal) \
             WHERE b.isBlank = true AND b.uri STARTS WITH '_:' RETURN count(r)"
        ),
        2
    );

    // Collection members are emitted as native Cypher values, not source spellings
    // (`010` would otherwise be read as octal and `09` rejected).
    let reply: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(list_graph)
        .arg("<urn:list> <https://example.org/items> (010 09 .5 1.E+03) .")
        .arg(&["FORMAT", "turtle"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(reply[2], 0);
    assert_eq!(
        count(
            &mut ctx,
            list_graph,
            "MATCH (s:Resource {uri: 'urn:list'}) \
             WHERE s.items = [10, 9, 0.5, 1000.0] RETURN count(s)"
        ),
        1
    );
    Ok(())
}
