//! Opens the data of a released version with a new image.
//!
//! ```bash
//! ./scripts/run-upgrade-tests.sh <released version> <new image>
//! ```
//!
//! The released version writes the graphs of `graphs()`. The new image then starts with a copy of
//! only the RDB file, and with a copy of only the append-only file. All cases run after this
//! upgrade, and again after a first write to each graph and a restart. "Upgrade test" in
//! `CONTRIBUTING.md` says how to add an expected difference and what to change for a release.

// A function that no list below has would never run.
#![deny(dead_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use falkorsemantic_e2e_tests::reference::expect_answers;
use falkorsemantic_e2e_tests::server::{image_id, Image, TestRedisServer};
use falkorsemantic_e2e_tests::suite::{
    self, check_eq, with_live, Case, CaseKind, Failure, KnownFailure, Live,
};
use DataFile::{Aof, Rdb};
use Stage::{Upgraded, Written};

type Outcome = Result<(), Failure>;

/// The file that the new version gets.
#[derive(Debug, Clone, Copy, PartialEq)]
enum DataFile {
    Rdb,
    Aof,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    /// The new version has opened the data.
    Upgraded,
    /// It has also written a statement to each graph, and was restarted.
    Written,
}

/// A wrong answer that the upgrade notes describe.
struct ExpectedDifference {
    /// The released version that wrote the data. Other versions ignore the entry.
    from: &'static str,
    files: &'static [DataFile],
    stages: &'static [Stage],
    /// The case, the issues, and the reason with its place in the upgrade notes.
    difference: KnownFailure,
}

/// As in `known_failures.rs`, an entry excuses only a wrong answer, and one whose case passes fails
/// the run.
const EXPECTED_DIFFERENCES: &[ExpectedDifference] = &[
    ExpectedDifference {
        from: "0.1.0",
        files: &[Rdb, Aof],
        stages: &[Upgraded, Written],
        difference: KnownFailure {
            case: "collection",
            issues: &[215],
            reason: "0.1.0 stored simple collections only as arrays \
                     (CHANGELOG.md, 0.2.0, Upgrading from 0.1.0)",
        },
    },
    ExpectedDifference {
        from: "0.1.0",
        files: &[Aof],
        stages: &[Upgraded, Written],
        difference: KnownFailure {
            case: "prefixes",
            issues: &[314],
            reason: "0.1.0 did not write prefixes to the append-only file \
                     (CHANGELOG.md, 0.2.0, Upgrading from 0.1.0)",
        },
    },
    ExpectedDifference {
        from: "0.1.0",
        files: &[Rdb, Aof],
        stages: &[Upgraded, Written],
        difference: KnownFailure {
            case: "statement_given_twice",
            issues: &[],
            reason: "0.1.0 stored a statement each time that an insert had it \
                     (CHANGELOG.md, 0.2.0, Fixed)",
        },
    },
    ExpectedDifference {
        from: "0.1.0",
        files: &[Rdb, Aof],
        stages: &[Upgraded],
        difference: KnownFailure {
            case: "indexes",
            issues: &[226],
            reason: "0.1.0 had no indexes, and the first insert adds them \
                     (CHANGELOG.md, 0.2.0, Upgrading from 0.1.0)",
        },
    },
];

/// A graph of the released version. The case with its name compares what the graph has.
struct Graph {
    name: &'static str,
    trig: String,
    /// A query that this graph is for, in addition to those for all graphs
    query: &'static str,
}

fn graphs() -> Vec<Graph> {
    let graph = |name, trig: &str, query| Graph {
        name,
        trig: trig.to_owned(),
        query,
    };
    let large: String = (0..1500)
        .map(|n| {
            let next = (n + 1) % 1500;
            format!("<urn:s{n}> <urn:n> {n} ; <urn:next> <urn:s{next}> .\n")
        })
        .collect();
    // Longer than FalkorDB can index, so these have keys of their own.
    let long = "é".repeat(3000);
    let long = format!("<urn:a> <urn:p> \"{long}\" , <urn:{long}> .");
    vec![
        graph(
            "numbers",
            r#"<urn:a> <urn:p> 42 , -7 , 1.50 , 1.0E3 , true , "010" ,
                 123456789012345678901234567890 ."#,
            "SELECT ?n { ?s ?p ?n FILTER(?n < 1.6) }",
        ),
        graph(
            "dates",
            r#"@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
               <urn:a> <urn:p> "2026-12-31"^^xsd:date , "12:30:00"^^xsd:time ,
                 "2026-12-31T23:59:59.125+05:30"^^xsd:dateTime ."#,
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
             SELECT ?d { ?s ?p ?d FILTER(?d > '2026-01-01T00:00:00Z'^^xsd:dateTime) }",
        ),
        graph(
            "texts",
            r#"<urn:a> <urn:p> "" , "text" , "text"@en , "Grüße"@de , "مرحبا"@ar , "👩‍👩‍👧‍👦 🎉" ."#,
            "SELECT ?s ?o { { ?s ?p 'Grüße'@de } UNION { ?s ?p '👩‍👩‍👧‍👦 🎉' } }",
        ),
        graph("long_terms", &long, "SELECT ?o { <urn:a> <urn:p> ?o }"),
        graph(
            "blank_nodes",
            r#"<urn:a> a <urn:C> ; <urn:p> _:x , _:y . _:x <urn:q> _:y . _:y <urn:text> "y" ."#,
            "SELECT ?text { <urn:a> <urn:p>/<urn:q>/<urn:text> ?text }",
        ),
        graph(
            "collection",
            "<urn:a> <urn:p> (1 2 3) .",
            "SELECT ?p ?item { <urn:a> <urn:p> ?list . ?list ?p ?item }",
        ),
        graph(
            "statement_given_twice",
            "<urn:a> <urn:p> <urn:b> , <urn:b> .",
            "SELECT (COUNT(*) AS ?count) { <urn:a> <urn:p> <urn:b> }",
        ),
        graph(
            "named_graph",
            "<urn:a> <urn:p> 1 . <urn:g> { <urn:a> <urn:p> 2 . _:x <urn:p> <urn:a> . }",
            "SELECT * { GRAPH <urn:g> { ?s ?p ?o } }",
        ),
        graph("empty_graph", "", "ASK { ?s ?p ?o }"),
        graph(
            "large_graph",
            &large,
            "SELECT ?n { <urn:s7> <urn:next>/<urn:next>/<urn:n> ?n }",
        ),
    ]
}

/// The first write of the new version to each graph. It uses a node that most graphs have.
const NEW_STATEMENT: &str = "<urn:new> <urn:p> <urn:a> .";

/// Graphs whose old statements can be written again. Blank nodes cannot, because each insert adds
/// new ones.
const WRITTEN_AGAIN: [&str; 5] = ["numbers", "dates", "texts", "long_terms", "large_graph"];

/// The graph with the changed prefixes
const GRAPH_WITH_PREFIXES: &str = "numbers";

fn load_old_data(server: &TestRedisServer) -> Outcome {
    for graph in graphs() {
        with_live(server, graph.name, |live| {
            live.create()?;
            if graph.trig.is_empty() {
                return Ok(());
            }
            live.insert(&graph.trig, &["FORMAT", "trig"])?;
            // A deleted statement must not come back.
            live.load("<urn:deleted> <urn:p> <urn:a> .")?;
            check_eq("deleted", &1, &live.delete(["<urn:deleted>", "*", "*"])?)
        })?;
    }
    with_live(server, GRAPH_WITH_PREFIXES, |live| {
        for change in [
            &["ADD", "added", "http://added/"][..],
            &["ADD", "changed", "http://old/"],
            &["ADD", "changed", "http://new/"],
            &["ADD", "removed", "http://removed/"],
            &["REMOVE", "removed"],
        ] {
            let mut command = redis::cmd("RDF.NAMESPACES");
            live.send::<()>(command.arg(live.graph()).arg(change))?;
        }
        Ok(())
    })
}

fn cases(stage: Stage) -> Vec<Case> {
    let case = |name, run: Box<dyn Fn(&mut Live) -> Outcome + Sync>| Case {
        name,
        kind: CaseKind::Behaviour,
        run: Box::leak(run),
    };
    let contents = graphs().into_iter().map(|graph| {
        let name = graph.name;
        let run = move |live: &mut Live| expect_contents(live, &graph, stage);
        case(name, Box::new(run))
    });
    contents
        .chain([
            case(
                "changes",
                Box::new(move |live: &mut Live| expect_changes(live, stage)),
            ),
            case(
                "old_data",
                Box::new(move |live: &mut Live| expect_old_data(live, stage)),
            ),
            case("prefixes", Box::new(expect_prefixes)),
            case("list_of_graphs", Box::new(expect_list_of_graphs)),
            case("indexes", Box::new(expect_indexes)),
            // The last one, because it writes.
            case(
                "written_again",
                Box::new(move |live: &mut Live| expect_no_duplicates(live, stage)),
            ),
        ])
        .collect()
}

/// Compare with the correct answers, because 0.1.0 has wrong ones to many queries.
fn expect_contents(live: &mut Live, graph: &Graph, stage: Stage) -> Outcome {
    let mut trig = graph.trig.clone();
    if stage == Written {
        trig += "\n";
        trig += NEW_STATEMENT;
    }
    let queries = [
        "SELECT * { ?s ?p ?o }",
        "SELECT * { GRAPH ?g { ?s ?p ?o } }",
        "SELECT * { <urn:a> ?p ?o }",
        // The new statement has to use the old node.
        "SELECT * { <urn:new> <urn:p> ?s . ?s ?p ?o }",
        graph.query,
    ];
    expect_answers(live, &trig, &queries)
}

/// The new and the deleted statement of every graph. The case of a graph has them too, but an
/// expected difference excuses all of that case.
fn expect_changes(live: &mut Live, stage: Stage) -> Outcome {
    let statements = if stage == Written { NEW_STATEMENT } else { "" };
    let queries = [
        "SELECT * { <urn:new> ?p ?o }",
        "SELECT * { <urn:deleted> ?p ?o }",
    ];
    for graph in graphs() {
        live.use_graph_of(graph.name);
        expect_answers(live, statements, &queries)?;
    }
    Ok(())
}

/// What 0.1.0 has of the graphs with an expected difference, which would also excuse a loss of it.
fn expect_old_data(live: &mut Live, stage: Stage) -> Outcome {
    live.use_graph_of("statement_given_twice");
    let new = if stage == Written { NEW_STATEMENT } else { "" };
    let statements = format!("<urn:a> <urn:p> <urn:b> .\n{new}");
    expect_answers(live, &statements, &["SELECT DISTINCT * { ?s ?p ?o }"])?;

    // 0.1.0 stored the collection only as this array.
    live.use_graph_of("collection");
    let array =
        live.cypher::<Option<String>>("MATCH (a:Resource {uri: 'urn:a'}) RETURN a._unnamed")?;
    check_eq("array", &vec![vec![Some("[1, 2, 3]".to_owned())]], &array)
}

fn expect_prefixes(live: &mut Live) -> Outcome {
    live.use_graph_of(GRAPH_WITH_PREFIXES);
    let mut command = redis::cmd("RDF.NAMESPACES");
    let mut prefixes: Vec<[String; 2]> = live.send(command.arg(live.graph()).arg("LIST"))?;
    prefixes.sort();
    let expected = [["added", "http://added/"], ["changed", "http://new/"]];
    check_eq(
        "prefixes",
        &expected.map(|p| p.map(str::to_owned)).to_vec(),
        &prefixes,
    )
}

fn expect_list_of_graphs(live: &mut Live) -> Outcome {
    let mut expected = Vec::new();
    for graph in graphs() {
        live.use_graph_of(graph.name);
        expected.push(live.graph().to_owned());
    }
    let listed: Vec<(String, i64)> = live.send(redis::cmd("RDF.GRAPH").arg("LIST"))?;
    let mut listed: Vec<_> = listed.into_iter().map(|(graph, _)| graph).collect();
    expected.sort();
    listed.sort();
    check_eq("graphs", &expected, &listed)
}

fn expect_indexes(live: &mut Live) -> Outcome {
    for graph in graphs() {
        live.use_graph_of(graph.name);
        live.wait_for_indexes()?;
        for (query, step) in [
            ("SELECT * { <urn:a> ?p ?o }", "Node By Index Scan"),
            (
                "SELECT * { GRAPH <urn:g> { ?s ?p ?o } }",
                "Edge By Index Scan",
            ),
        ] {
            let plans = live.plans(query)?.concat();
            if !plans.contains(step) {
                let text = format!("{}: no \"{step}\" for {query}\n{plans}", live.graph());
                return Err(Failure::Wrong(text));
            }
        }
    }
    Ok(())
}

/// The new version has to find the old statements, and must not store them a second time.
fn expect_no_duplicates(live: &mut Live, stage: Stage) -> Outcome {
    for graph in graphs() {
        if WRITTEN_AGAIN.contains(&graph.name) {
            live.use_graph_of(graph.name);
            // The write would hide a loss.
            expect_contents(live, &graph, stage)?;
            live.load(&graph.trig)?;
            expect_contents(live, &graph, stage)?;
        }
    }
    Ok(())
}

/// An upgrade from a released version, with the data of that version.
struct Upgrade {
    from: String,
    to: String,
    /// The data directory of the released version, after a clean stop
    old_data: PathBuf,
    /// Has one directory for each start of a server
    work_dir: tempfile::TempDir,
}

impl Upgrade {
    fn prepare() -> Result<Self, String> {
        let setting = |name| {
            env::var(name)
                .map_err(|_| format!("{name} is not set. Run scripts/run-upgrade-tests.sh"))
        };
        let from = setting("TEST_UPGRADE_FROM")?;
        let to = setting("TEST_UPGRADE_TO")?;
        let old_image = format!("falkordb/falkorsemantic:{from}");
        if image_id(&old_image)? == image_id(&to)? {
            return Err(format!("{to} is the same image as {old_image}"));
        }
        let work_dir = tempfile::tempdir().map_err(|e| format!("no work directory: {e}"))?;
        let upgrade = Self {
            old_data: work_dir.path().join("old"),
            from,
            to,
            work_dir,
        };
        fs::create_dir(&upgrade.old_data).map_err(|e| e.to_string())?;
        let old = TestRedisServer::start_image(&Image {
            name: &old_image,
            data: &upgrade.old_data,
            options: "--appendonly yes",
        })?;
        load_old_data(&old).map_err(|e| format!("cannot write the old data: {e:?}"))?;
        old.stop()?;
        upgrade.check_that_the_commands_have_the_data()?;
        Ok(upgrade)
    }

    /// The append-only file starts with a snapshot, which can have data too. Without the commands
    /// after it, the server must be empty.
    fn check_that_the_commands_have_the_data(&self) -> Result<(), String> {
        let data = self.copy(Aof, &self.old_data)?;
        let empty = || {
            for part in fs::read_dir(data.join("appendonlydir"))? {
                let path = part?.path();
                if path.to_string_lossy().ends_with(".incr.aof") {
                    fs::write(path, "")?;
                }
            }
            Ok(())
        };
        empty().map_err(|e: std::io::Error| format!("cannot empty the commands: {e}"))?;
        let server = self.start_new(Aof, &data)?;
        with_live(&server, "snapshot", |live| {
            let keys: i64 = live.send(&redis::cmd("DBSIZE"))?;
            check_eq("keys", &0, &keys)
        })
        .map_err(|e| {
            format!("the snapshot in the append-only file is not empty, so its commands are not tested: {e:?}")
        })
    }

    /// Start the new version with a copy of this file, and with no other file.
    fn start(&self, file: DataFile, stage: Stage) -> Result<TestRedisServer, String> {
        let data = self.copy(file, &self.old_data)?;
        let server = self.start_new(file, &data)?;
        if stage == Upgraded {
            return Ok(server);
        }
        for graph in graphs() {
            with_live(&server, graph.name, |live| live.load(NEW_STATEMENT))
                .map_err(|e| format!("cannot write to {}: {e:?}", graph.name))?;
        }
        server.stop()?;
        self.start_new(file, &self.copy(file, &data)?)
    }

    fn start_new(&self, file: DataFile, data: &Path) -> Result<TestRedisServer, String> {
        TestRedisServer::start_image(&Image {
            name: &self.to,
            data,
            options: match file {
                Rdb => "--appendonly no",
                Aof => "--appendonly yes",
            },
        })
    }

    /// Copy only this file of a data directory to a new directory.
    fn copy(&self, file: DataFile, from: &Path) -> Result<PathBuf, String> {
        let copy = || {
            let to = tempfile::tempdir_in(&self.work_dir)?.keep();
            match file {
                Rdb => drop(fs::copy(from.join("dump.rdb"), to.join("dump.rdb"))?),
                Aof => {
                    fs::create_dir(to.join("appendonlydir"))?;
                    for part in fs::read_dir(from.join("appendonlydir"))? {
                        let part = part?;
                        fs::copy(part.path(), to.join("appendonlydir").join(part.file_name()))?;
                    }
                }
            }
            Ok(to)
        };
        copy().map_err(|e: std::io::Error| format!("cannot copy the {file:?} data: {e}"))
    }
}

fn main() -> ExitCode {
    if !suite::is_live() {
        return suite::run(&cases(Upgraded), &[], &[], |_| Ok(()));
    }
    let upgrade = match Upgrade::prepare() {
        Ok(upgrade) => upgrade,
        Err(e) => {
            eprintln!("error: no data to upgrade: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut result = ExitCode::SUCCESS;
    for file in [Rdb, Aof] {
        for stage in [Upgraded, Written] {
            println!(
                "\n=== {} to {}: {file:?}, {stage:?} ===",
                upgrade.from, upgrade.to
            );
            let expected: Vec<_> = EXPECTED_DIFFERENCES
                .iter()
                .filter(|entry| entry.from == upgrade.from)
                .filter(|entry| entry.files.contains(&file) && entry.stages.contains(&stage))
                .map(|entry| entry.difference)
                .collect();
            let start = || upgrade.start(file, stage);
            let code = suite::run_on(start, &cases(stage), &expected, &[], |_| Ok(()));
            if code != ExitCode::SUCCESS {
                result = code;
            }
        }
    }
    result
}
