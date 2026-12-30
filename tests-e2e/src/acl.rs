use falkorsemantic_e2e_tests::{
    cases,
    results::{diff, RowOrder, SparqlResults},
    suite::{check_eq, Case, CheckedConnection as Connection, Live},
};
use redis::{ErrorKind, RedisResult, ServerErrorKind};
use sparesults::{QueryResultsFormat, QueryResultsParser, SliceQueryResultsParserOutput};

use super::{Failure, Outcome};

pub const SMOKE: &[Case] = cases![Smoke:
    test_command_key_discovery_and_access_flags,
    test_acl_dryrun_distinguishes_graph_read_and_write_key_permissions,
];

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_delete_requires_namespace_read_permission_for_prefixed_names,
    test_atomic_update_needs_the_permissions_of_an_update,
    test_bulk_insert_denies_missing_graph_query_grant_before_file_access,
    test_query_missing_dataset_does_not_create_a_graph,
    test_graph_list_only_returns_queryable_datasets,
    test_users_can_list_with_read_only_commands,
    test_drop_rejects_denied_cleanup_before_any_mutation,
    test_drop_cleans_a_registered_graph_that_is_already_absent,
    test_insert_preflights_graph_registry_permissions,
    test_update_that_cannot_read_leaves_no_graph,
    test_restricted_users_can_access_only_permitted_dataset_keys,
];

pub(super) struct TestContext<'a, 'server> {
    pub(super) live: &'a Live<'server>,
    conn: Connection,
    acl_users: Vec<String>,
    pub(super) registered_graphs: Vec<String>,
}

impl<'a, 'server> TestContext<'a, 'server> {
    pub(super) fn new(live: &'a Live<'server>) -> Result<Self, super::Failure> {
        Ok(Self {
            live,
            conn: live.connect()?,
            acl_users: Vec::new(),
            registered_graphs: Vec::new(),
        })
    }

    pub(super) fn conn(&mut self) -> &mut Connection {
        &mut self.conn
    }

    fn create_graph(&mut self, graph: &str) -> Outcome {
        redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query::<()>(self.conn())
            .map_err(|error| Failure::from(error).in_setup())?;
        self.registered_graphs.push(graph.to_owned());
        Ok(())
    }

    fn user_connection(&self, username: &str, password: &str) -> Connection {
        let mut conn = self
            .live
            .connect()
            .expect("Failed to connect to the test server");
        redis::cmd("AUTH")
            .arg(username)
            .arg(password)
            .query::<()>(&mut conn)
            .expect("ACL user should authenticate");
        conn
    }

    fn snapshot(&mut self, graph: &str, query: &str) -> Result<SparqlResults, Failure> {
        let json: String = redis::cmd("RDF.QUERY")
            .arg(graph)
            .arg(query)
            .query(self.conn())?;
        SparqlResults::from_json(&json)
            .map_err(|error| Failure::Wrong(format!("invalid SPARQL results for {graph}: {error}")))
    }

    fn expect_unchanged(&mut self, graph: &str, query: &str, before: &SparqlResults) -> Outcome {
        let after = self.snapshot(graph, query)?;
        diff(before, &after, RowOrder::Any).map_or(Ok(()), |mismatch| {
            Err(Failure::Wrong(format!(
                "dataset {graph} changed after a denied operation:\n{mismatch}"
            )))
        })
    }

    fn baseline(&mut self, graph: &str, query: &str) -> Result<SparqlResults, Failure> {
        self.snapshot(graph, query).map_err(Failure::in_setup)
    }
}

impl Drop for TestContext<'_, '_> {
    fn drop(&mut self) {
        self.conn.probe();
        if !self.acl_users.is_empty() {
            let result: RedisResult<()> = redis::cmd("ACL")
                .arg("DELUSER")
                .arg(&self.acl_users)
                .query(&mut self.conn);
            if let Err(error) = result {
                self.live
                    .record_cleanup_error("remove test ACL users", error);
            }
        }
        for graph in &self.registered_graphs {
            let result: RedisResult<()> = redis::cmd("RDF.GRAPH")
                .arg("DROP")
                .arg(graph)
                .query(&mut self.conn);
            if let Err(error) = result {
                self.live
                    .record_cleanup_error(&format!("drop test graph {graph}"), error);
            }
        }
    }
}

fn expect_denied<T>(result: RedisResult<T>, operation: &str) -> Outcome {
    match result {
        Err(error) if error.kind() == ErrorKind::Server(ServerErrorKind::NoPerm) => Ok(()),
        Err(error) => Err(Failure::from(error)),
        Ok(_) => Err(Failure::Wrong(format!("{operation}: expected NOPERM"))),
    }
}

fn command_keys(conn: &mut Connection, command: &str, args: &[&str]) -> RedisResult<Vec<String>> {
    redis::cmd("COMMAND")
        .arg("GETKEYS")
        .arg(command)
        .arg(args)
        .query(conn)
}

fn assert_no_command_keys(conn: &mut Connection, command: &str, args: &[&str]) {
    match command_keys(conn, command, args) {
        Ok(keys) => assert!(
            keys.is_empty(),
            "{command} unexpectedly reported keys: {keys:?}"
        ),
        Err(error) => assert!(
            error
                .to_string()
                .to_ascii_lowercase()
                .contains("no key arguments"),
            "{command} should report no keys: {error}"
        ),
    }
}

fn command_keys_and_flags(
    conn: &mut Connection,
    command: &str,
    args: &[&str],
) -> RedisResult<Vec<(String, Vec<String>)>> {
    redis::cmd("COMMAND")
        .arg("GETKEYSANDFLAGS")
        .arg(command)
        .arg(args)
        .query(conn)
}

fn set_acl_user(
    ctx: &mut TestContext<'_, '_>,
    username: &str,
    password: &str,
    key_pattern: &str,
    commands: &[&str],
) {
    let mut command = redis::cmd("ACL");
    command
        .arg("SETUSER")
        .arg(username)
        .arg("reset")
        .arg("on")
        .arg(format!(">{password}"))
        .arg(key_pattern);
    for acl_command in commands {
        command.arg(acl_command);
    }
    let result: RedisResult<String> = command.query(ctx.conn());
    assert_eq!(result.expect("ACL SETUSER should succeed"), "OK");
    if !ctx.acl_users.iter().any(|user| user == username) {
        ctx.acl_users.push(username.to_string());
    }
}

fn test_command_key_discovery_and_access_flags(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;

    assert_no_command_keys(ctx.conn(), "RDF.PARSE", &["RDF data"]);
    assert_eq!(
        command_keys(
            ctx.conn(),
            "RDF.QUERY",
            &[
                "query_graph",
                "SELECT ?s WHERE { ?s ?p ?o }",
                "FORMAT",
                "json"
            ]
        )
        .unwrap(),
        vec!["query_graph"]
    );
    assert_eq!(
        command_keys(
            ctx.conn(),
            "RDF.INSERT",
            &["insert_graph", "<s> <p> <o> .", "FORMAT", "ntriples"]
        )
        .unwrap(),
        vec!["insert_graph"]
    );
    assert_eq!(
        command_keys(
            ctx.conn(),
            "RDF.BULK_INSERT",
            &["bulk_graph", "/tmp/data.nt", "FORMAT", "ntriples"]
        )
        .unwrap(),
        vec!["bulk_graph"]
    );
    assert_eq!(
        command_keys(
            ctx.conn(),
            "RDF.DELETE",
            &[
                "delete_graph",
                "*",
                "*",
                "*",
                "GRAPH",
                "http://example.org/graph",
                "ORPHANS"
            ]
        )
        .unwrap(),
        vec!["delete_graph"]
    );
    assert_eq!(
        command_keys(ctx.conn(), "RDF.UPDATE", &["update_graph", "CLEAR ALL"]).unwrap(),
        vec!["update_graph"]
    );
    assert_eq!(
        command_keys(ctx.conn(), "RDF.INFER", &["infer_graph", "RDFS"]).unwrap(),
        vec!["infer_graph"]
    );
    for args in [
        &["namespace_graph", "ADD", "ex", "http://example.org/"][..],
        &["namespace_graph", "LIST"],
        &["namespace_graph", "REMOVE", "ex"],
    ] {
        assert_no_command_keys(ctx.conn(), "RDF.NAMESPACES", args);
    }
    for subcommand in ["CREATE", "DROP", "CLEAR"] {
        assert_eq!(
            command_keys(ctx.conn(), "RDF.GRAPH", &[subcommand, "graph_name"]).unwrap(),
            vec!["graph_name"]
        );
    }
    assert_no_command_keys(ctx.conn(), "RDF.GRAPH", &["LIST"]);
    assert_no_command_keys(ctx.conn(), "RDF.GRAPH_RO", &["LIST"]);
    assert_no_command_keys(ctx.conn(), "RDF.NAMESPACES_RO", &["graph", "LIST"]);

    let query_flags = command_keys_and_flags(
        ctx.conn(),
        "RDF.QUERY",
        &[
            "query_graph",
            "SELECT ?s WHERE { ?s ?p ?o }",
            "FORMAT",
            "json",
        ],
    );
    match query_flags {
        Ok(keys) => {
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].0, "query_graph");
            assert!(keys[0].1.iter().any(|flag| flag.eq_ignore_ascii_case("RO")));
            let keys = command_keys_and_flags(
                ctx.conn(),
                "RDF.INSERT",
                &["insert_graph", "<s> <p> <o> .", "FORMAT", "ntriples"],
            )
            .expect("GETKEYSANDFLAGS should support RDF.INSERT");
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].0, "insert_graph");
            assert!(keys[0].1.iter().any(|flag| flag.eq_ignore_ascii_case("RW")));

            for (subcommand, expected) in [
                ("CREATE", &["RW", "access", "update"][..]),
                ("CLEAR", &["RW", "access", "delete"]),
                ("DROP", &["RM", "delete"]),
            ] {
                let keys =
                    command_keys_and_flags(ctx.conn(), "RDF.GRAPH", &[subcommand, "graph_name"])
                        .unwrap();
                assert_eq!(keys.len(), 1);
                assert_eq!(keys[0].0, "graph_name");
                assert_eq!(keys[0].1.len(), expected.len(), "{subcommand}");
                for flag in expected {
                    assert!(keys[0]
                        .1
                        .iter()
                        .any(|actual| actual.eq_ignore_ascii_case(flag)));
                }
            }
        }
        Err(error) => {
            let message = error.to_string().to_ascii_lowercase();
            assert!(
                message.contains("unknown command") || message.contains("unknown subcommand"),
                "unexpected GETKEYSANDFLAGS error: {error}"
            );
        }
    }
    Ok(())
}

fn test_delete_requires_namespace_read_permission_for_prefixed_names(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let graph = format!("acl_delete_namespace_{}", live.run_token());
    let user = format!("acl_delete_writer_{}", live.run_token());
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    ctx.create_graph(&graph)?;
    for (prefix, uri) in [
        ("ex", "https://example.org/"),
        ("urn", "https://example.org/ns/"),
    ] {
        redis::cmd("RDF.NAMESPACES")
            .arg(&graph)
            .arg(["ADD", prefix, uri].as_slice())
            .query::<()>(ctx.conn())
            .unwrap();
    }
    let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(&graph)
        .arg(concat!(
            "<urn:s> <https://example.org/p> <urn:o> .\n",
            "<https://example.org/ns/s> <https://example.org/p> <urn:o> .\n",
            "<https://example.org/ns/http://example.org/value> <https://example.org/p> <urn:o> .\n",
            "<mailto:a@example.org> <https://example.org/p> <urn:o> .",
        ))
        .query(ctx.conn())
        .unwrap();
    assert_eq!(inserted, [4, 4, 0]);

    set_acl_user(
        &mut ctx,
        &user,
        &password,
        &format!("~{graph}"),
        &[
            "+rdf.delete",
            "+sismember",
            "+graph.ro_query",
            "+graph.query",
            "+get",
        ],
    );
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("~rdf:graphs")
        .arg(format!("~rdf:ns:{graph}:mailto"))
        .query::<()>(ctx.conn())
        .unwrap();
    let mut writer = ctx.user_connection(&user, &password);
    let delete = |conn: &mut Connection, subject: &str, predicate: &str| {
        redis::cmd("RDF.DELETE")
            .arg(&graph)
            .arg([subject, predicate, "<urn:o>"].as_slice())
            .query::<i64>(conn)
    };

    const PREDICATE: &str = "<https://example.org/p>";
    for (subject, predicate) in [
        ("<urn:s>", "ex:p"),
        ("urn:s", PREDICATE),
        ("urn:http://example.org/value", PREDICATE),
    ] {
        let denied = delete(&mut writer, subject, predicate).unwrap_err();
        assert_eq!(
            denied.kind(),
            redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
            "{denied}"
        );
    }
    // A registered prefix wins for an authorized bare term. Angle brackets
    // select the exact IRI, and a readable missing mapping allows fallback.
    assert_eq!(delete(ctx.conn(), "urn:s", PREDICATE).unwrap(), 1);
    assert_eq!(
        delete(ctx.conn(), "urn:http://example.org/value", PREDICATE).unwrap(),
        1
    );
    assert_eq!(delete(&mut writer, "<urn:s>", PREDICATE).unwrap(), 1);
    assert_eq!(
        delete(&mut writer, "mailto:a@example.org", PREDICATE).unwrap(),
        1
    );
    Ok(())
}

fn test_acl_dryrun_distinguishes_graph_read_and_write_key_permissions(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let suffix = live.run_token();
    let graph = format!("acl_access_{suffix}");
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    for (access, can_query, can_update, can_drop) in [
        ("R", true, false, false),
        ("W", false, false, true),
        ("RW", true, true, true),
    ] {
        let user = format!("rdf_access_{access}_{suffix}");
        set_acl_user(
            &mut ctx,
            &user,
            &password,
            &format!("%{access}~{graph}"),
            &[
                "+rdf.query",
                "+rdf.insert",
                "+rdf.bulk_insert",
                "+rdf.delete",
                "+rdf.update",
                "+rdf.infer",
                "+rdf.validate",
                "+rdf.export",
                "+rdf.graph",
                "+graph.query",
            ],
        );
        for (command, args, expected) in [
            (
                "RDF.QUERY",
                &[graph.as_str(), "SELECT * WHERE { ?s ?p ?o }"][..],
                can_query,
            ),
            (
                "RDF.INSERT",
                &[&graph, "<urn:s> <urn:p> <urn:o> ."],
                can_update,
            ),
            ("RDF.BULK_INSERT", &[&graph, "fixture.nt"], can_update),
            ("RDF.DELETE", &[&graph, "*", "*", "*"], can_update),
            ("RDF.UPDATE", &[&graph, "CLEAR ALL"], can_update),
            ("RDF.INFER", &[&graph, "OWL"], can_update),
            ("RDF.VALIDATE", &[&graph], can_query),
            ("RDF.EXPORT", &[&graph], can_query),
            ("RDF.GRAPH", &["CREATE", &graph], can_update),
            ("RDF.GRAPH", &["CLEAR", &graph], can_update),
            ("RDF.GRAPH", &["DROP", &graph], can_drop),
            ("GRAPH.QUERY", &[&graph, "RETURN 1"], can_update),
        ] {
            let result: String = redis::cmd("ACL")
                .arg("DRYRUN")
                .arg(&user)
                .arg(command)
                .arg(args)
                .query(ctx.conn())
                .unwrap();
            if expected {
                assert_eq!(result, "OK", "{access} access to {command}");
            } else {
                assert!(
                    result.contains("access the '") && result.contains(&graph),
                    "{access} access to {command}: {result}"
                );
            }
        }
    }
    Ok(())
}

/// The copy that `ATOMIC` works on has another key than the graph.
fn test_atomic_update_needs_the_permissions_of_an_update(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let suffix = live.run_token();
    let graph = format!("acl_atomic_{suffix}");
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    let user = format!("acl_atomic_writer_{suffix}");
    let commands = ["+rdf.update", "+sismember", "+sadd", "+graph.ro_query"];
    let keys = format!("~{graph}");
    set_acl_user(&mut ctx, &user, &password, &keys, &commands);
    let _: () = redis::cmd("ACL")
        .arg(&["SETUSER", &user, "~rdf:graphs"])
        .query(ctx.conn())
        .unwrap();
    let mut writer = ctx.user_connection(&user, &password);
    let mut update = |key: &str| -> RedisResult<Vec<i64>> {
        redis::cmd("RDF.UPDATE")
            .arg(key)
            .arg("DELETE WHERE { ?s ?p ?o } ; INSERT DATA { <urn:s> <urn:p> <urn:o> }")
            .arg("ATOMIC")
            .query(&mut writer)
    };
    let no_permission = redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm);

    let denied = update(&graph).unwrap_err();
    assert_eq!(denied.kind(), no_permission, "{denied}");
    let exists: bool = redis::cmd("EXISTS").arg(&graph).query(ctx.conn()).unwrap();
    assert!(!exists);

    let _: () = redis::cmd("ACL")
        .arg(&["SETUSER", &user, "+graph.query"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(update(&graph).unwrap(), [2, 0, 1]);
    assert_eq!(update(&graph).unwrap(), [2, 1, 1]);
    let denied = update(&format!("{graph}_other")).unwrap_err();
    assert_eq!(denied.kind(), no_permission, "{denied}");
    // Not even a user with all permissions can use the key of a copy.
    let reserved = redis::cmd("RDF.UPDATE")
        .arg(format!("rdf:copy:{graph}"))
        .arg("INSERT DATA { <urn:s> <urn:p> <urn:o> }")
        .query::<Vec<i64>>(ctx.conn())
        .unwrap_err();
    assert!(reserved.to_string().contains("reserved"), "{reserved}");
    Ok(())
}

fn test_bulk_insert_denies_missing_graph_query_grant_before_file_access(
    live: &mut Live,
) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let graph = format!("acl_bulk_{}", live.run_token());
    let user = format!("acl_bulk_writer_{}", live.run_token());
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();

    set_acl_user(
        &mut ctx,
        &user,
        &password,
        &format!("~{graph}"),
        &["+rdf.bulk_insert"],
    );
    let mut writer = ctx.user_connection(&user, &password);
    let denied = redis::cmd("RDF.BULK_INSERT")
        .arg(&graph)
        .arg("unavailable-fixture.nt")
        .query::<Vec<i64>>(&mut writer)
        .unwrap_err();
    assert_eq!(
        denied.kind(),
        redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
        "{denied}"
    );
    assert!(denied.to_string().contains("GRAPH.QUERY"), "{denied}");
    let exists: bool = redis::cmd("EXISTS").arg(&graph).query(ctx.conn()).unwrap();
    assert!(!exists);
    Ok(())
}

fn test_query_missing_dataset_does_not_create_a_graph(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let graph = format!("acl_query_missing_{}", live.run_token());
    let result: RedisResult<String> = redis::cmd("RDF.QUERY")
        .arg(&graph)
        .arg("SELECT * WHERE { ?s ?p ?o }")
        .query(ctx.conn());
    match result {
        Err(error)
            if error
                .to_string()
                .contains("Invalid graph operation on empty key") => {}
        Err(error) => return Err(Failure::from(error)),
        Ok(_) => {
            return Err(Failure::Wrong(
                "query on a missing dataset succeeded".into(),
            ))
        }
    }
    let exists: bool = redis::cmd("EXISTS").arg(&graph).query(ctx.conn()).unwrap();
    assert!(!exists, "a read-only query must not create a dataset");
    Ok(())
}

fn test_graph_list_only_returns_queryable_datasets(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let suffix = live.run_token();
    let visible = format!("acl_list_visible_{suffix}");
    let hidden = format!("acl_list_hidden_{suffix}");
    let user = format!("rdf_list_reader_{suffix}");
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();

    for graph in [&visible, &hidden] {
        ctx.create_graph(graph)?;
        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg("<urn:s> <urn:p> <urn:o> .")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted, [1, 1, 0]);
    }

    set_acl_user(
        &mut ctx,
        &user,
        &password,
        &format!("~{visible}"),
        &["+rdf.graph", "+smembers", "+graph.ro_query", "~rdf:graphs"],
    );
    let mut reader = ctx.user_connection(&user, &password);
    let list = |conn: &mut Connection| {
        redis::cmd("RDF.GRAPH")
            .arg("LIST")
            .query::<Vec<(String, i64)>>(conn)
            .unwrap()
    };
    assert_eq!(list(&mut reader), [(visible.clone(), 2)]);

    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("-graph.ro_query")
        .query::<()>(ctx.conn())
        .unwrap();
    assert!(list(&mut reader).is_empty());
    Ok(())
}

/// Users who can only list do not need a permission for the commands that also write.
fn test_users_can_list_with_read_only_commands(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let suffix = live.run_token();
    let graph = format!("acl_list_only_{suffix}");
    let user = format!("rdf_list_only_{suffix}");
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    ctx.create_graph(&graph)?;
    redis::cmd("RDF.NAMESPACES")
        .arg(&graph)
        .arg(["ADD", "ex", "http://example.org/"].as_slice())
        .query::<()>(ctx.conn())
        .unwrap();
    set_acl_user(
        &mut ctx,
        &user,
        &password,
        &format!("~{graph}"),
        &[
            "+rdf.graph_ro",
            "+rdf.namespaces_ro",
            "+smembers",
            "+graph.ro_query",
            "+scan",
            "+get",
            "%R~rdf:graphs",
            &format!("%R~rdf:ns:{graph}:*"),
        ],
    );
    let mut reader = ctx.user_connection(&user, &password);
    let graphs: Vec<(String, i64)> = redis::cmd("RDF.GRAPH_RO")
        .arg("LIST")
        .query(&mut reader)
        .unwrap();
    assert_eq!(graphs, [(graph.clone(), 0)]);
    let namespaces: Vec<(String, String)> = redis::cmd("RDF.NAMESPACES_RO")
        .arg(&graph)
        .arg("list")
        .query(&mut reader)
        .unwrap();
    assert_eq!(namespaces, [("ex".into(), "http://example.org/".into())]);

    for (command, args) in [
        ("RDF.GRAPH_RO", &["DROP", &graph][..]),
        ("RDF.GRAPH_RO", &["CREATE", "other"]),
        ("RDF.NAMESPACES_RO", &[&graph, "REMOVE", "ex"]),
    ] {
        let error = redis::cmd(command)
            .arg(args)
            .query::<()>(ctx.conn())
            .unwrap_err();
        assert!(error.to_string().contains("only supports LIST"), "{error}");
    }
    for command in ["RDF.GRAPH_RO", "RDF.NAMESPACES_RO"] {
        let error = redis::cmd(command).query::<()>(ctx.conn()).unwrap_err();
        assert!(error.to_string().contains("wrong number"), "{error}");
    }
    Ok(())
}

fn test_drop_rejects_denied_cleanup_before_any_mutation(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let suffix = live.run_token();
    let graph = format!("acl_drop_{suffix}");
    let user = format!("rdf_drop_{suffix}");
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    let triple = "<urn:s> <urn:p> <urn:o> .";
    ctx.create_graph(&graph)?;
    redis::cmd("RDF.INSERT")
        .arg(&graph)
        .arg(triple)
        .query::<()>(ctx.conn())
        .unwrap();
    let namespaces = [
        ("allowed", "urn:allowed:"),
        ("restricted", "urn:restricted:"),
    ];
    for (prefix, iri) in namespaces {
        redis::cmd("RDF.NAMESPACES")
            .arg(&graph)
            .arg(["ADD", prefix, iri].as_slice())
            .query::<()>(ctx.conn())
            .unwrap();
    }

    for (removal_rule, expected_denial) in [("-srem", "SREM"), ("+srem", "DEL")] {
        set_acl_user(
            &mut ctx,
            &user,
            &password,
            &format!("~{graph}"),
            &[
                "+rdf.graph",
                "+sismember",
                "+scan",
                "+graph.delete",
                "+del",
                removal_rule,
                "~rdf:graphs",
                &format!("~rdf:ns:{graph}:allowed"),
            ],
        );
        let mut restricted = ctx.user_connection(&user, &password);
        let error = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(&graph)
            .query::<()>(&mut restricted)
            .unwrap_err();
        assert_eq!(
            error.kind(),
            redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
            "{error}"
        );
        assert!(error.to_string().contains(expected_denial), "{error}");

        let result: String = redis::cmd("RDF.QUERY")
            .arg(&graph)
            .arg(format!("ASK WHERE {{ {triple} }}"))
            .arg(["FORMAT", "xml"].as_slice())
            .query(ctx.conn())
            .unwrap();
        assert!(
            matches!(
                QueryResultsParser::from_format(QueryResultsFormat::Xml)
                    .for_slice(result.as_bytes()),
                Ok(SliceQueryResultsParserOutput::Boolean(true))
            ),
            "DROP must preserve the graph: {result}"
        );
        let registered: bool = redis::cmd("SISMEMBER")
            .arg("rdf:graphs")
            .arg(&graph)
            .query(ctx.conn())
            .unwrap();
        assert!(registered, "DROP must preserve the registry entry");
        for (prefix, iri) in namespaces {
            let stored: String = redis::cmd("GET")
                .arg(format!("rdf:ns:{graph}:{prefix}"))
                .query(ctx.conn())
                .unwrap();
            assert_eq!(stored, iri, "DROP must preserve namespace {prefix}");
        }
    }

    Ok(())
}

fn test_drop_cleans_a_registered_graph_that_is_already_absent(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let graph = format!("acl_stale_graph_{}", live.run_token());
    ctx.create_graph(&graph)?;
    redis::cmd("RDF.NAMESPACES")
        .arg(&graph)
        .arg(["ADD", "ex", "https://example.org/"].as_slice())
        .query::<()>(ctx.conn())
        .unwrap();
    redis::cmd("GRAPH.DELETE")
        .arg(&graph)
        .query::<()>(ctx.conn())
        .unwrap();
    let dropped: String = redis::cmd("RDF.GRAPH")
        .arg("DROP")
        .arg(&graph)
        .query(ctx.conn())
        .unwrap();
    assert_eq!(dropped, "OK");
    ctx.registered_graphs
        .retain(|registered| registered != &graph);

    let namespace_exists: bool = redis::cmd("EXISTS")
        .arg(format!("rdf:ns:{graph}:ex"))
        .query(ctx.conn())
        .unwrap();
    assert!(!namespace_exists);
    let registered: bool = redis::cmd("SISMEMBER")
        .arg("rdf:graphs")
        .arg(&graph)
        .query(ctx.conn())
        .unwrap();
    assert!(!registered);
    Ok(())
}

fn test_insert_preflights_graph_registry_permissions(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let key = format!("acl_insert_registration_preflight_{}", live.run_token());
    let graph = key.as_str();
    let username = format!("rdf_insert_registration_{}", live.run_token());
    let user = username.as_str();
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    set_acl_user(
        &mut ctx,
        user,
        &password,
        &format!("~{graph}"),
        &["+rdf.insert", "+graph.query", "+sismember", "+sadd"],
    );
    let mut writer = ctx.user_connection(user, &password);
    let insert = |conn: &mut Connection| {
        redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg("<urn:s> <urn:p> <urn:o> .")
            .query::<(i64, i64, i64)>(conn)
    };

    for rule in [None, Some("%R~rdf:graphs")] {
        if let Some(rule) = rule {
            redis::cmd("ACL")
                .arg("SETUSER")
                .arg(user)
                .arg(rule)
                .query::<()>(ctx.conn())
                .unwrap();
        }
        expect_denied(
            insert(&mut writer),
            "insert without registry key permission",
        )?;
        assert!(!redis::cmd("EXISTS")
            .arg(graph)
            .query::<bool>(ctx.conn())
            .unwrap());
        assert!(!redis::cmd("SISMEMBER")
            .arg("rdf:graphs")
            .arg(graph)
            .query::<bool>(ctx.conn())
            .unwrap());
    }

    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(user)
        .arg("%W~rdf:graphs")
        .query::<()>(ctx.conn())
        .unwrap();
    let result = insert(&mut writer).unwrap();
    ctx.registered_graphs.push(graph.to_owned());
    assert_eq!(result, (1, 1, 0));
    assert!(redis::cmd("SISMEMBER")
        .arg("rdf:graphs")
        .arg(graph)
        .query::<bool>(ctx.conn())
        .unwrap());

    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(user)
        .arg("-sadd")
        .query::<()>(ctx.conn())
        .unwrap();
    assert_eq!(insert(&mut writer).unwrap(), (1, 1, 0));
    Ok(())
}

fn test_update_that_cannot_read_leaves_no_graph(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let graph = format!("acl_update_unreadable_{}", live.run_token());
    let user = format!("rdf_update_unreadable_{}", live.run_token());
    let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
    set_acl_user(
        &mut ctx,
        &user,
        &password,
        &format!("~{graph}"),
        &[
            "~rdf:graphs",
            "+rdf.update",
            "+graph.query",
            "+sismember",
            "+sadd",
        ],
    );
    let mut writer = ctx.user_connection(&user, &password);
    ctx.registered_graphs.push(graph.clone());
    let result = redis::cmd("RDF.UPDATE")
        .arg(&graph)
        .arg("INSERT { ?s <urn:q> 1 } WHERE { ?s ?p ?o }")
        .query::<redis::Value>(&mut writer);
    let error = result.expect_err("an update without permission to read must fail");
    assert!(error.to_string().contains("NOPERM"), "{error}");
    let exists: bool = redis::cmd("EXISTS").arg(&graph).query(ctx.conn()).unwrap();
    let listed: bool = redis::cmd("SISMEMBER")
        .arg("rdf:graphs")
        .arg(&graph)
        .query(ctx.conn())
        .unwrap();
    check_eq(
        "the graph exists and is listed",
        &(false, false),
        &(exists, listed),
    )
}

fn test_restricted_users_can_access_only_permitted_dataset_keys(live: &mut Live) -> Outcome {
    let mut ctx = TestContext::new(live)?;
    let suffix = live.run_token();
    let readable_graph = format!("acl_readable_{suffix}");
    let unreadable_graph = format!("acl_unreadable_{suffix}");
    let writable_graph = format!("acl_writable_{suffix}");
    let denied_graph = format!("acl_denied_{suffix}");
    let internal_denied_graph = format!("acl_internal_denied_{suffix}");
    let namespace_graph = format!("acl_namespace_{suffix}");
    let reader = format!("rdf_reader_{suffix}");
    let writer = format!("rdf_writer_{suffix}");
    let internal_writer = format!("rdf_internal_writer_{suffix}");
    let namespace_writer = format!("rdf_namespace_writer_{suffix}");
    let password: String = redis::cmd("ACL")
        .arg("GENPASS")
        .query(ctx.conn())
        .expect("ACL GENPASS should return an ephemeral password");
    let password = password.as_str();

    let triples = |subject: &str| {
        format!("<http://example.org/{subject}> <http://example.org/p> \"{subject}\" .")
    };
    for graph in [
        &readable_graph,
        &unreadable_graph,
        &writable_graph,
        &denied_graph,
        &internal_denied_graph,
    ] {
        let result: [i64; 3] = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(triples(graph))
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn())
            .map_err(|error| Failure::from(error).in_setup())?;
        ctx.registered_graphs.push(graph.clone());
        check_eq("ACL setup insert counts", &[1, 1, 0], &result).map_err(Failure::in_setup)?;
    }

    set_acl_user(
        &mut ctx,
        &reader,
        password,
        &format!("~{readable_graph}"),
        &["+rdf.query", "+graph.ro_query"],
    );
    let mut reader_conn = ctx.user_connection(&reader, password);
    let query = "SELECT ?s WHERE { ?s ?p ?o }";
    for sparql in [query, "CONSTRUCT WHERE { ?s ?p ?o }"] {
        let permitted: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&readable_graph)
            .arg(sparql)
            .query(&mut reader_conn);
        assert!(
            permitted.is_ok(),
            "authorized query should succeed: {permitted:?}"
        );
        let denied: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&unreadable_graph)
            .arg(sparql)
            .query(&mut reader_conn);
        expect_denied(denied, "reader queries a forbidden dataset")?;
    }
    let denied_write: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
        .arg(&readable_graph)
        .arg(triples("reader_write_denied"))
        .arg("FORMAT")
        .arg("ntriples")
        .query(&mut reader_conn);
    expect_denied(denied_write, "reader inserts into a readable dataset")?;

    set_acl_user(
        &mut ctx,
        &writer,
        password,
        &format!("~{writable_graph}"),
        &["+rdf.insert", "+graph.query", "+sismember", "%R~rdf:graphs"],
    );
    let mut writer_conn = ctx.user_connection(&writer, password);
    let insert: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(&writable_graph)
        .arg(triples("new"))
        .arg("FORMAT")
        .arg("ntriples")
        .query(&mut writer_conn)
        .expect("authorized insert should succeed");
    assert_eq!(insert, vec![1, 1, 0]);

    let before = ctx.baseline(&denied_graph, query)?;
    let writable_before = ctx.baseline(&writable_graph, query)?;
    let denied_insert: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
        .arg(&denied_graph)
        .arg(triples("should_not_be_added"))
        .arg("FORMAT")
        .arg("ntriples")
        .query(&mut writer_conn);
    expect_denied(denied_insert, "writer inserts into a forbidden dataset")?;
    let denied_read: RedisResult<String> = redis::cmd("RDF.QUERY")
        .arg(&writable_graph)
        .arg(query)
        .query(&mut writer_conn);
    expect_denied(denied_read, "writer queries its writable dataset")?;
    ctx.expect_unchanged(&denied_graph, query, &before)?;
    ctx.expect_unchanged(&writable_graph, query, &writable_before)?;

    set_acl_user(
        &mut ctx,
        &internal_writer,
        password,
        &format!("~{internal_denied_graph}"),
        &["+rdf.insert", "+sismember", "%R~rdf:graphs"],
    );
    let mut internal_writer_conn = ctx.user_connection(&internal_writer, password);
    let internal_before = ctx.baseline(&internal_denied_graph, query)?;
    let denied_internal_insert: RedisResult<Vec<i64>> = redis::cmd("RDF.INSERT")
        .arg(&internal_denied_graph)
        .arg(triples("internal_write_denied"))
        .arg("FORMAT")
        .arg("ntriples")
        .query(&mut internal_writer_conn);
    let denied_stats = denied_internal_insert
        .expect("RDF.INSERT reports internal command errors in its statistics");
    assert_eq!(
        denied_stats,
        vec![1, 0, 1],
        "internal GRAPH.QUERY must honor the caller's command ACL"
    );
    ctx.expect_unchanged(&internal_denied_graph, query, &internal_before)?;

    let internal_key = format!("rdf:ns:{namespace_graph}:ex");
    set_acl_user(
        &mut ctx,
        &namespace_writer,
        password,
        &format!("~{internal_key}"),
        &["+rdf.namespaces", "+exists", "+scan", "+get", "+del"],
    );
    let dryrun: String = redis::cmd("ACL")
        .arg("DRYRUN")
        .arg(&namespace_writer)
        .arg("SET")
        .arg(&internal_key)
        .arg("http://example.org/")
        .query(ctx.conn())
        .expect("ACL DRYRUN should return the permission result");
    assert!(
        dryrun.to_ascii_lowercase().contains("no permissions"),
        "ACL DRYRUN should report the SET permission denial: {dryrun}"
    );
    let mut namespace_conn = ctx.user_connection(&namespace_writer, password);
    let denied_internal_write: RedisResult<String> = redis::cmd("RDF.NAMESPACES")
        .arg(&namespace_graph)
        .arg("ADD")
        .arg("ex")
        .arg("http://example.org/")
        .query(&mut namespace_conn);
    expect_denied(denied_internal_write, "namespace writer invokes denied SET")?;
    let namespaces: RedisResult<Vec<redis::Value>> = redis::cmd("RDF.NAMESPACES")
        .arg(&namespace_graph)
        .arg("LIST")
        .query(ctx.conn());
    assert!(
        namespaces
            .expect("admin namespace list should succeed")
            .is_empty(),
        "a denied internal SET must not leave namespace data behind"
    );

    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&namespace_writer)
        .arg("+set")
        .query::<()>(ctx.conn())
        .unwrap();
    let added: String = redis::cmd("RDF.NAMESPACES")
        .arg(&namespace_graph)
        .arg(["ADD", "ex", "http://example.org/"].as_slice())
        .query(&mut namespace_conn)
        .unwrap();
    assert_eq!(added, "OK");
    let names: Vec<(String, String)> = redis::cmd("RDF.NAMESPACES")
        .arg(&namespace_graph)
        .arg("LIST")
        .query(&mut namespace_conn)
        .unwrap();
    assert_eq!(names, vec![("ex".into(), "http://example.org/".into())]);
    let other_graph = format!("{namespace_graph}:other");
    let denied = redis::cmd("RDF.NAMESPACES")
        .arg(&other_graph)
        .arg(["ADD", "ex", "http://example.org/"].as_slice())
        .query::<()>(&mut namespace_conn)
        .unwrap_err();
    assert_eq!(
        denied.kind(),
        redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
        "{denied}"
    );
    let exists: bool = redis::cmd("EXISTS")
        .arg(format!("rdf:ns:{other_graph}:ex"))
        .query(ctx.conn())
        .unwrap();
    assert!(!exists);
    let removed: String = redis::cmd("RDF.NAMESPACES")
        .arg(&namespace_graph)
        .arg(["REMOVE", "ex"].as_slice())
        .query(&mut namespace_conn)
        .unwrap();
    assert_eq!(removed, "OK");
    Ok(())
}
