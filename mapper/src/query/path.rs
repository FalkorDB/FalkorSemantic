//! Reachability for the property paths `*`, `+` and `?`.
//!
//! Cypher can only list every route between two nodes, and their number grows
//! exponentially. So the executor reads the single steps of a path, finds the nodes that
//! can be reached here, and gives them to the main query as a parameter.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use super::executor::{CypherResult, CypherValue, QueryError};
use crate::graph::escape_cypher_literal;

/// Most pairs of nodes that the paths of a query can connect. They are held in memory and sent to
/// `FalkorDB` as text.
const MAX_PATH_PAIRS: usize = 1_000_000;
/// Most starts or steps to read for one path.
const MAX_PATH_ROWS: usize = 1_000_000;
/// Queries for the steps of newly reached nodes, before all steps are read at once. A
/// path along a long chain reaches only a few nodes with each.
const MAX_ROUNDS: usize = 1_000;
/// Entries in each inner list of the four-level list that maps a node to those it reaches.
const INDEX_PART: i64 = 64;
/// Ids for each entry of the outermost list.
const INDEX_TOP: i64 = INDEX_PART * INDEX_PART * INDEX_PART;
/// Stands for a constant that is no node of the graph. No node has this id.
pub(super) const MISSING_NODE: i64 = -1;

/// Where a path starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathStarts {
    /// At each node that has a step.
    Any,
    /// At the node of a constant. The query returns a null graph and its id, if it exists.
    Constant(String),
    /// At the nodes of a query that returns graphs and ids.
    Nodes(String),
}

/// A `*`, `+` or `?` path to solve before the main query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathClosure {
    /// Query parameter with the ids that each start reaches.
    pub parameter: String,
    /// Query for the graph, start and end of each step. The graph is null if the path is
    /// matched in one graph only.
    pub steps: String,
    /// The same for the steps from some nodes only, whose ids are in the parameter with
    /// the suffix `_from`. `None` if the steps depend on another path.
    pub steps_from: Option<String>,
    /// Query for the names of the graphs to solve the path in, for a parameter with the
    /// suffix `_graphs`. `None` if nothing restricts them.
    pub graphs: Option<String>,
    /// Where the path starts.
    pub starts: PathStarts,
    /// Whether to follow more than one step.
    pub repeat: bool,
    /// Whether each start also reaches itself without a step.
    pub reflexive: bool,
    /// Whether the parameter maps the name of each graph to its ids.
    pub by_graph: bool,
}

type Steps = HashMap<i64, Vec<i64>>;

fn error(message: &str) -> QueryError {
    QueryError {
        message: message.into(),
        code: Some("PATH_ERROR".into()),
        query: None,
    }
}

/// Read rows of a graph name followed by node ids.
fn rows<const N: usize>(
    result: CypherResult,
) -> impl Iterator<Item = Result<(String, [i64; N]), QueryError>> {
    result.rows.into_iter().map(|row| {
        let mut values = row.into_iter();
        let graph = match values.next() {
            Some(CypherValue::Null) => String::new(),
            Some(CypherValue::String(graph)) => graph,
            _ => return Err(error("Unexpected graph in the steps of a property path")),
        };
        let mut ids = [0; N];
        for id in &mut ids {
            let Some(CypherValue::Integer(value)) = values.next() else {
                return Err(error("Unexpected node in the steps of a property path"));
            };
            *id = value;
        }
        Ok((graph, ids))
    })
}

impl PathClosure {
    /// Solve the path. `run` executes a Cypher query with additional parameters, and
    /// `check` fails when the time for the whole query is over. `pairs` counts the pairs of
    /// nodes that all paths of the query connect. Returns the parameters for later queries.
    pub(super) fn solve(
        &self,
        run: impl Fn(&str, &str) -> Result<CypherResult, QueryError>,
        check: impl Fn() -> Result<(), QueryError>,
        pairs: &mut usize,
    ) -> Result<String, QueryError> {
        // `None` if there are too many rows.
        let try_read = |parameters: &str, query: &str, count: &mut usize| {
            let limit = MAX_PATH_ROWS - *count + 1;
            let result = run(parameters, &format!("{query}\nLIMIT {limit}"))?;
            if result.rows.len() == limit {
                return Ok(None);
            }
            *count += result.rows.len();
            Ok(Some(result))
        };
        let read = |parameters: &str, query: &str, count: &mut usize| {
            try_read(parameters, query, count)?.ok_or_else(|| {
                error(&format!(
                    "A property path needs more than {MAX_PATH_ROWS} statements. Start or end \
                     it at fewer nodes"
                ))
            })
        };
        let mut within = String::new();
        if let Some(query) = &self.graphs {
            let names: Vec<_> = rows::<0>(read("", query, &mut 0)?)
                .map(|row| Ok(format!("'{}'", escape_cypher_literal(&row?.0))))
                .collect::<Result<_, QueryError>>()?;
            within = format!("{}_graphs=[{}] ", self.parameter, names.join(","));
        }
        let mut starts: HashMap<String, Vec<i64>> = HashMap::new();
        if let PathStarts::Constant(query) | PathStarts::Nodes(query) = &self.starts {
            for row in rows(read(&within, query, &mut 0)?) {
                let (graph, [id]) = row?;
                starts.entry(graph).or_default().push(id);
            }
        }
        let mut graphs: HashMap<String, Steps> = HashMap::new();
        let mut count = 0;
        // Read only the steps from nodes that are reached.
        let mut nodes: Vec<i64> = starts.values().flatten().copied().collect();
        let mut asked: HashSet<i64> = HashSet::new();
        let any = self.starts == PathStarts::Any;
        for round in 0.. {
            nodes.retain(|node| asked.insert(*node));
            if nodes.is_empty() && !any {
                break;
            }
            let from = self.steps_from.as_ref().filter(|_| !any);
            let mut all = None;
            if from.is_none() {
                all = Some(read(&within, &self.steps, &mut 0)?);
            } else if round == MAX_ROUNDS {
                // If all are too many, continue with those that are needed.
                all = try_read(&within, &self.steps, &mut 0)?;
            }
            let is_all = all.is_some();
            let found = match (all, from) {
                (Some(all), _) => {
                    graphs.clear();
                    all
                }
                (None, Some(query)) => {
                    let ids = list(&nodes);
                    let parameters = format!("{within}{}_from={ids} ", self.parameter);
                    read(&parameters, query, &mut count)?
                }
                (None, None) => break,
            };
            nodes.clear();
            for row in rows(found) {
                let (graph, [from, to]) = row?;
                let steps = graphs.entry(graph).or_default();
                steps.entry(from).or_default().push(to);
                nodes.push(to);
            }
            if is_all || !self.repeat {
                break;
            }
            check()?;
        }
        check()?;

        if let PathStarts::Constant(_) = self.starts {
            let start = starts.into_values().flatten().next();
            let mut reached = HashMap::new();
            for (graph, steps) in graphs {
                if let Some(start) = start {
                    let ends = self.reach(start, &steps, pairs, &check)?;
                    reached.insert(graph, list(&ends));
                }
            }
            // Without a step, a constant reaches itself even if it is in no graph.
            let alone = if self.reflexive {
                list(&[start.unwrap_or(MISSING_NODE)])
            } else {
                "[]".into()
            };
            if !self.by_graph {
                let ends = reached.remove("").unwrap_or(alone);
                return Ok(format!("{}={ends} ", self.parameter));
            }
            let map = graph_map(reached.into_iter())?;
            return Ok(format!("{0}={map} {0}_alone={alone} ", self.parameter));
        }

        if self.starts == PathStarts::Any {
            for (graph, steps) in &graphs {
                starts.insert(graph.clone(), steps.keys().copied().collect());
            }
        }
        let none = Steps::new();
        let mut indexes = HashMap::new();
        let mut sources = HashMap::new();
        for (graph, mut nodes) in starts {
            nodes.sort_unstable();
            nodes.dedup();
            let steps = graphs.get(&graph).unwrap_or(&none);
            let mut ends = Vec::with_capacity(nodes.len());
            for node in &nodes {
                ends.push((*node, self.reach(*node, steps, pairs, &check)?));
            }
            ends.retain(|(_, reached)| !reached.is_empty());
            let nodes: Vec<_> = ends.iter().map(|(node, _)| *node).collect();
            indexes.insert(graph.clone(), index(&ends));
            sources.insert(graph, list(&nodes));
        }
        let (ends, starts) = if self.by_graph {
            (
                graph_map(indexes.into_iter())?,
                graph_map(sources.into_iter())?,
            )
        } else {
            let only = |values: &mut HashMap<String, String>| {
                values.remove("").unwrap_or_else(|| "[]".into())
            };
            (only(&mut indexes), only(&mut sources))
        };
        Ok(format!("{0}={ends} {0}_starts={starts} ", self.parameter))
    }

    /// The distinct nodes that a node reaches.
    fn reach(
        &self,
        start: i64,
        steps: &Steps,
        pairs: &mut usize,
        check: &impl Fn() -> Result<(), QueryError>,
    ) -> Result<Vec<i64>, QueryError> {
        check()?;
        let mut seen = HashSet::new();
        let mut ends = Vec::new();
        if self.reflexive {
            seen.insert(start);
            ends.push(start);
        }
        let mut next = 0;
        let mut node = Some(start);
        let mut followed: usize = 0;
        while let Some(from) = node {
            for to in steps.get(&from).into_iter().flatten() {
                followed += 1;
                if followed.is_multiple_of(4096) {
                    check()?;
                }
                if seen.insert(*to) {
                    ends.push(*to);
                }
            }
            if !self.repeat {
                break;
            }
            // The start was followed already.
            if ends.get(next) == Some(&start) {
                next += 1;
            }
            node = ends.get(next).copied();
            next += 1;
        }
        *pairs += ends.len();
        if *pairs > MAX_PATH_PAIRS {
            return Err(error(&format!(
                "The property paths connect more than {MAX_PATH_PAIRS} pairs of nodes. Start \
                 or end them at fewer nodes"
            )));
        }
        Ok(ends)
    }
}

fn list(ids: &[i64]) -> String {
    let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
    format!("[{}]", ids.join(","))
}

/// The nodes that each start reaches, in four levels of lists by node id. Ids without an
/// entry cost little, also in a small graph whose nodes have large ids. Looking up a key in
/// a Cypher map would take time in proportion to its size.
fn index(ends: &[(i64, Vec<i64>)]) -> String {
    index_level(ends, INDEX_TOP)
}

/// One list, with an entry for each `unit` ids.
fn index_level(ends: &[(i64, Vec<i64>)], unit: i64) -> String {
    let mut entries = Vec::new();
    for group in ends.chunk_by(|(a, _), (b, _)| a / unit == b / unit) {
        let (node, reached) = &group[0];
        let mut position = node / unit;
        if unit != INDEX_TOP {
            position %= INDEX_PART;
        }
        let position = usize::try_from(position).unwrap_or_default();
        entries.resize(position.max(entries.len()), "[]".into());
        entries.push(if unit == 1 {
            list(reached)
        } else {
            index_level(group, unit / INDEX_PART)
        });
    }
    format!("[{}]", entries.join(","))
}

/// A parameter value for a set of ids, which [`is_in_ids`] reads.
#[must_use]
pub fn id_set(ids: impl IntoIterator<Item = i64>) -> String {
    let mut entries: Vec<_> = ids.into_iter().map(|id| (id, vec![1])).collect();
    entries.sort_unstable();
    entries.dedup();
    index(&entries)
}

/// The Cypher condition that the id of a node or relationship is in an [`id_set`]. It takes
/// the same time for any number of ids, unlike `IN`.
#[must_use]
pub fn is_in_ids(entity: &str, set: &str) -> String {
    format!("size({set}{}) > 0", index_lookup(entity))
}

/// The Cypher that looks up a node in an [`index`].
pub(super) fn index_lookup(node: &str) -> String {
    let mut lookup = format!("[id({node}) / {INDEX_TOP}]");
    let mut unit = INDEX_TOP / INDEX_PART;
    while unit > 0 {
        write!(lookup, "[id({node}) / {unit} % {INDEX_PART}]").unwrap();
        unit /= INDEX_PART;
    }
    lookup
}

fn graph_map(values: impl Iterator<Item = (String, String)>) -> Result<String, QueryError> {
    let mut map = String::from("{");
    for (graph, value) in values {
        if graph.contains(['`', '\0']) {
            return Err(error("A graph name has a character that no IRI can have"));
        }
        let separator = if map.len() > 1 { "," } else { "" };
        write!(map, "{separator}`{graph}`:{value}").map_err(|_| error("Out of memory"))?;
    }
    map.push('}');
    Ok(map)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn closure(starts: PathStarts, repeat: bool, reflexive: bool) -> PathClosure {
        PathClosure {
            parameter: "p".into(),
            steps: "steps".into(),
            steps_from: None,
            graphs: None,
            starts,
            repeat,
            reflexive,
            by_graph: false,
        }
    }

    fn table(rows: &[(&str, &[i64])]) -> CypherResult {
        CypherResult {
            columns: Vec::new(),
            rows: rows
                .iter()
                .map(|(graph, ids)| {
                    let graph = if graph.is_empty() {
                        CypherValue::Null
                    } else {
                        CypherValue::String((*graph).into())
                    };
                    let ids = ids.iter().map(|id| CypherValue::Integer(*id));
                    std::iter::once(graph).chain(ids).collect()
                })
                .collect(),
            stats: None,
        }
    }

    fn solve(
        closure: &PathClosure,
        steps: &[(&str, &[i64])],
        starts: &[(&str, &[i64])],
    ) -> Result<String, QueryError> {
        closure.solve(
            |_, query| {
                let is_steps = query.starts_with("steps");
                Ok(table(if is_steps { steps } else { starts }))
            },
            || Ok(()),
            &mut 0,
        )
    }

    const CYCLE: &[(&str, &[i64])] = &[("", &[0, 1]), ("", &[1, 2]), ("", &[2, 0]), ("", &[2, 3])];

    #[test]
    fn follows_cycles_once() {
        let constant = || PathStarts::Constant("start".into());
        let start: &[(&str, &[i64])] = &[("", &[0])];
        let run = |repeat, reflexive| {
            solve(&closure(constant(), repeat, reflexive), CYCLE, start).unwrap()
        };
        assert_eq!(run(true, false), "p=[1,2,0,3] ");
        assert_eq!(run(true, true), "p=[0,1,2,3] ");
        assert_eq!(run(false, true), "p=[0,1] ");
    }

    #[test]
    fn a_start_with_a_loop_goes_on() {
        let steps: &[(&str, &[i64])] = &[("", &[0, 0]), ("", &[0, 1]), ("", &[1, 2])];
        let path = closure(PathStarts::Constant("start".into()), true, false);
        assert_eq!(solve(&path, steps, &[("", &[0])]).unwrap(), "p=[0,1,2] ");
    }

    #[test]
    fn a_missing_constant_reaches_only_itself() {
        let constant = || PathStarts::Constant("start".into());
        assert_eq!(
            solve(&closure(constant(), true, true), CYCLE, &[]).unwrap(),
            "p=[-1] "
        );
        assert_eq!(
            solve(&closure(constant(), true, false), CYCLE, &[]).unwrap(),
            "p=[] "
        );
    }

    #[test]
    fn indexes_only_the_starts() {
        let any = solve(&closure(PathStarts::Any, true, false), CYCLE, &[]).unwrap();
        assert!(any.ends_with(" p_starts=[0,1,2] "), "{any}");
        let nodes = PathStarts::Nodes("start".into());
        let some = solve(
            &closure(nodes, true, true),
            CYCLE,
            &[("", &[3]), ("", &[1])],
        );
        assert_eq!(
            some.unwrap(),
            "p=[[[[[],[1,2,0,3],[],[3]]]]] p_starts=[1,3] "
        );
    }

    #[test]
    fn index_skips_empty_parts() {
        let at = |text: &str, node: i64| {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            let [a, b, c, d] = [node / 262_144, node / 4096 % 64, node / 64 % 64, node % 64]
                .map(|position| usize::try_from(position).unwrap());
            value[a][b][c][d].clone()
        };
        let nodes = [0, 63, 64, 700, 4095, 4096, 262_143, 262_144, 10_000_000];
        let ends: Vec<_> = nodes.iter().map(|node| (*node, vec![*node])).collect();
        let text = index(&ends);
        for node in nodes {
            assert_eq!(at(&text, node), serde_json::json!([node]));
        }
        assert_eq!(at(&text, 1), serde_json::json!([]));
        assert_eq!(at(&text, 3000), serde_json::Value::Null);
        assert_eq!(index(&[]), "[]");
        // Each named graph has an index, so one start has to be cheap.
        assert!(index(&[(10_000_000, vec![1])]).len() < 700);
        assert_eq!(
            index_lookup("n"),
            "[id(n) / 262144][id(n) / 4096 % 64][id(n) / 64 % 64][id(n) / 1 % 64]"
        );
    }

    #[test]
    fn graphs_do_not_share_steps() {
        let steps: &[(&str, &[i64])] = &[("g", &[0, 1]), ("h", &[1, 2])];
        let mut path = closure(PathStarts::Constant("start".into()), true, true);
        path.by_graph = true;
        let text = solve(&path, steps, &[("", &[0])]).unwrap();
        assert!(
            text.contains("`g`:[0,1]") && text.contains("`h`:[0]"),
            "{text}"
        );
        assert!(text.ends_with(" p_alone=[0] "), "{text}");
        path.starts = PathStarts::Any;
        path.reflexive = false;
        let text = solve(&path, steps, &[]).unwrap();
        assert!(text.contains("`g`:[[[[[1]]]]]"), "{text}");
        assert!(text.contains("`h`:[[[[[],[2]]]]]"), "{text}");
        assert!(solve(&path, &[("a`b", &[0, 1])], &[]).is_err());
    }

    #[test]
    fn reads_only_the_steps_of_reached_nodes() {
        // Answers with a chain, and records the nodes it was asked for.
        let asked = std::cell::RefCell::new(Vec::new());
        let run = |parameters: &str, query: &str| {
            if query.starts_with("start") {
                return Ok(table(&[("", &[0])]));
            }
            asked.borrow_mut().push(parameters.to_string());
            let next = |id: i64| if id < 5000 { Some([id, id + 1]) } else { None };
            let ids = parameters
                .strip_prefix("p_from=[")
                .map_or((0..5000).collect(), |ids| {
                    vec![ids.trim_end_matches("] ").parse().unwrap()]
                });
            let steps: Vec<_> = ids.into_iter().filter_map(next).collect();
            let steps: Vec<(&str, &[i64])> = steps.iter().map(|ids| ("", &ids[..])).collect();
            Ok(table(&steps))
        };
        let mut path = closure(PathStarts::Constant("start".into()), false, false);
        path.steps_from = Some("some steps".into());
        assert_eq!(path.solve(run, || Ok(()), &mut 0).unwrap(), "p=[1] ");
        assert_eq!(asked.take(), ["p_from=[0] "]);

        path.repeat = true;
        let ends = path.solve(run, || Ok(()), &mut 0).unwrap();
        assert!(ends.ends_with(",5000] "));
        let asked = asked.take();
        assert_eq!(asked.len(), MAX_ROUNDS + 1);
        assert_eq!(asked[1], "p_from=[1] ");
        assert_eq!(asked[MAX_ROUNDS], "");
    }

    #[test]
    fn long_chains_do_not_need_all_steps() {
        // All steps are too many, but a chain of 1,500 is not.
        let run = |parameters: &str, query: &str| {
            let result = if query.starts_with("start") {
                table(&[("", &[0])])
            } else if let Some(ids) = parameters.strip_prefix("p_from=[") {
                let id: i64 = ids.trim_end_matches("] ").parse().unwrap();
                let step = [id, id + 1];
                let steps: &[(&str, &[i64])] = &[("", &step)];
                table(if id < 1500 { steps } else { &[] })
            } else {
                let mut all = table(&[("", &[7, 8])]);
                all.rows = vec![all.rows.remove(0); MAX_PATH_ROWS + 1];
                all
            };
            Ok(result)
        };
        let mut path = closure(PathStarts::Constant("start".into()), true, false);
        path.steps_from = Some("some steps".into());
        let ends = path.solve(run, || Ok(()), &mut 0).unwrap();
        assert!(ends.ends_with(",1500] "), "{ends}");
    }

    #[test]
    fn reads_a_limited_number_of_steps() {
        let limits = std::cell::RefCell::new(Vec::new());
        let step: &[(&str, &[i64])] = &[("", &[0, 1])];
        let run = |_: &str, query: &str| {
            limits.borrow_mut().push(query.to_string());
            let mut result = table(step);
            result.rows = vec![result.rows.remove(0); MAX_PATH_ROWS + 1];
            Ok(result)
        };
        let path = closure(PathStarts::Any, true, false);
        let error = path.solve(run, || Ok(()), &mut 0).unwrap_err();
        assert!(error.message.contains("more than 1000000 statements"));
        assert_eq!(limits.take(), ["steps\nLIMIT 1000001"]);
        let mut path = closure(PathStarts::Any, true, true);
        path.graphs = Some("graphs".into());
        assert!(path.solve(run, || Ok(()), &mut 0).is_err());
        assert_eq!(limits.take(), ["graphs\nLIMIT 1000001"]);
    }

    #[test]
    fn stops_at_the_limits() {
        let hub: Vec<[i64; 2]> = (0..1100).flat_map(|i| [[i, 5000], [5000, i]]).collect();
        let steps: Vec<(&str, &[i64])> = hub.iter().map(|ids| ("", &ids[..])).collect();
        let path = closure(PathStarts::Any, true, false);
        let error = solve(&path, &steps, &[]).unwrap_err();
        assert!(error.message.contains("more than 1000000 pairs"), "{error}");
        // All paths of a query share the limit.
        let one = closure(PathStarts::Any, false, false);
        let mut pairs = MAX_PATH_PAIRS - 1;
        let mut step = || one.solve(|_, _| Ok(table(&[("", &[1, 2])])), || Ok(()), &mut pairs);
        assert!(step().is_ok());
        assert!(step().is_err());
        let late = || Err(super::error("late"));
        let error = path
            .solve(|_, _| Ok(table(&steps)), late, &mut 0)
            .unwrap_err();
        assert_eq!(error.message, "late");
        // The time is checked for each start, even if none has a step.
        let left = std::cell::Cell::new(3);
        let soon_late = || {
            left.set(left.get() - 1);
            (left.get() > 0)
                .then_some(())
                .ok_or_else(|| super::error("late"))
        };
        let starts: Vec<(&str, &[i64])> = vec![("", &[1]), ("", &[2]), ("", &[3])];
        let idle = closure(PathStarts::Nodes("starts".into()), true, true);
        let run = |_: &str, query: &str| {
            Ok(table(if query.starts_with("steps") {
                &[]
            } else {
                &starts
            }))
        };
        let error = idle.solve(run, soon_late, &mut 0).unwrap_err();
        assert_eq!((error.message.as_str(), left.get()), ("late", 0));
        let bad = |rows: &[(&str, &[i64])]| solve(&path, rows, &[]).is_err();
        assert!(bad(&[("", &[1])]));
    }
}
