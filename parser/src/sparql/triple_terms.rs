//! Patterns with variables in triple terms, such as `?r rdf:reifies <<( ?s :knows ?o )>>`
//!
//! Graphs store a triple term as one value, so a pattern cannot match a part of it. This puts a
//! variable in its place and takes the parts from its value: `?r rdf:reifies ?t` with
//! `BIND(SUBJECT(?t) AS ?s)`, `BIND(OBJECT(?t) AS ?o)` and
//! `FILTER(isTRIPLE(?t) && sameTerm(PREDICATE(?t), :knows))`.
//!
//! This also replaces the random names that `spargebra` gives to aggregates, to expressions in
//! `GROUP BY` and to the IRIs of `DESCRIBE`. `FalkorDB` only keeps the plan of a query for one with
//! the same text.

use std::collections::{HashMap, HashSet, VecDeque};

use spargebra::algebra::{
    AggregateExpression, Expression, Function, GraphPattern, OrderExpression,
};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern, Variable};
use spargebra::Query;

/// Without the `text` that the user wrote, random names stay, since they could be of the user.
pub(super) fn expand(query: &mut Query, text: Option<&str>) {
    let (Query::Select { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Ask { pattern, .. }
    | Query::Describe { pattern, .. }) = query;
    Expander {
        text,
        variables: 0,
        names: HashMap::new(),
    }
    .pattern(pattern);
}

struct Expander<'a> {
    text: Option<&'a str>,
    /// How many variables are new
    variables: usize,
    /// The new names of variables with a random name
    names: HashMap<Variable, Variable>,
}

impl Expander<'_> {
    fn pattern(&mut self, pattern: &mut GraphPattern) {
        use GraphPattern as GP;
        match pattern {
            GP::Bgp { patterns } => {
                let mut parts = Parts::default();
                for triple in patterns.iter_mut() {
                    self.term(&mut triple.subject, &mut parts);
                    self.term(&mut triple.object, &mut parts);
                }
                if parts.open.is_empty() {
                    return;
                }
                for triple in patterns.iter_mut() {
                    parts.see(&mut triple.subject);
                    if let NamedNodePattern::Variable(variable) = &triple.predicate {
                        parts.known.insert(variable.clone());
                    }
                    parts.see(&mut triple.object);
                }
                self.add_parts(pattern, parts);
            }
            GP::Path {
                subject, object, ..
            } => {
                let mut parts = Parts::default();
                for term in [subject, object] {
                    if matches!(term, TermPattern::Triple(triple) if !is_constant(triple)) {
                        self.replace(term, &mut parts);
                    }
                    parts.see(term);
                }
                if !parts.open.is_empty() {
                    self.add_parts(pattern, parts);
                }
            }
            GP::Join { left, right } | GP::Union { left, right } | GP::Minus { left, right } => {
                self.pattern(left);
                self.pattern(right);
            }
            GP::LeftJoin {
                left,
                right,
                expression,
            } => {
                self.pattern(left);
                self.pattern(right);
                if let Some(expression) = expression {
                    self.expression(expression);
                }
            }
            GP::Filter { expr, inner } => {
                self.expression(expr);
                self.pattern(inner);
            }
            GP::Extend {
                inner,
                variable,
                expression,
            } => {
                self.rename(variable);
                self.expression(expression);
                self.pattern(inner);
            }
            GP::OrderBy { inner, expression } => {
                for order in expression {
                    let (OrderExpression::Asc(expression) | OrderExpression::Desc(expression)) =
                        order;
                    self.expression(expression);
                }
                self.pattern(inner);
            }
            GP::Group {
                inner,
                variables,
                aggregates,
            } => {
                variables.iter_mut().for_each(|name| self.rename(name));
                for (variable, aggregate) in aggregates {
                    self.rename(variable);
                    if let AggregateExpression::FunctionCall { expr, .. } = aggregate {
                        self.expression(expr);
                    }
                }
                self.pattern(inner);
            }
            GP::Project { inner, variables } => {
                variables.iter_mut().for_each(|name| self.rename(name));
                self.pattern(inner);
            }
            GP::Graph { inner, .. }
            | GP::Distinct { inner }
            | GP::Reduced { inner }
            | GP::Slice { inner, .. } => self.pattern(inner),
            // The other endpoint matches the pattern.
            GP::Values { .. } | GP::Service { .. } => {}
        }
    }

    fn expression(&mut self, expression: &mut Expression) {
        use Expression as E;
        match expression {
            E::Exists(pattern) => self.pattern(pattern),
            E::Variable(variable) => self.rename(variable),
            E::NamedNode(_) | E::Literal(_) | E::Bound(_) => {}
            E::Or(a, b)
            | E::And(a, b)
            | E::Equal(a, b)
            | E::SameTerm(a, b)
            | E::Greater(a, b)
            | E::GreaterOrEqual(a, b)
            | E::Less(a, b)
            | E::LessOrEqual(a, b)
            | E::Add(a, b)
            | E::Subtract(a, b)
            | E::Multiply(a, b)
            | E::Divide(a, b) => {
                self.expression(a);
                self.expression(b);
            }
            E::UnaryPlus(a) | E::UnaryMinus(a) | E::Not(a) => self.expression(a),
            E::If(a, b, c) => {
                self.expression(a);
                self.expression(b);
                self.expression(c);
            }
            E::In(a, list) => {
                self.expression(a);
                list.iter_mut().for_each(|item| self.expression(item));
            }
            E::Coalesce(list) | E::FunctionCall(_, list) => {
                list.iter_mut().for_each(|item| self.expression(item));
            }
        }
    }

    /// Give a variable with a random name one that only depends on its place in the query.
    fn rename(&mut self, variable: &mut Variable) {
        let name = variable.as_str();
        // Nearly all random names have so many digits. The others can stay.
        let is_random = name.len() >= 24
            && name.bytes().all(|byte| byte.is_ascii_hexdigit())
            && self.text.is_some_and(|text| !text.contains(name));
        if is_random {
            // Queries cannot have this name, because of its space.
            let next = Variable::new_unchecked(format!("generated {}", self.names.len() + 1));
            *variable = self.names.entry(variable.clone()).or_insert(next).clone();
        }
    }

    /// Replace a term of a triple pattern if it is a triple term with variables.
    fn term(&mut self, term: &mut TermPattern, parts: &mut Parts) {
        if matches!(term, TermPattern::Triple(triple) if !is_constant(triple)) {
            self.replace(term, parts);
        }
    }

    fn replace(&mut self, term: &mut TermPattern, parts: &mut Parts) {
        let variable = self.variable();
        let term = std::mem::replace(term, variable.clone().into());
        if let TermPattern::Triple(triple) = term {
            parts.add_blank_nodes(&triple);
            parts.open.push_back((variable, *triple));
        }
    }

    /// A new variable. Queries cannot have its name, which looks like that of a blank node.
    fn variable(&mut self) -> Variable {
        self.variables += 1;
        Variable::new_unchecked(format!("_:triple term {}", self.variables))
    }

    fn add_parts(&mut self, pattern: &mut GraphPattern, mut parts: Parts) {
        let mut conditions = Vec::new();
        while let Some((variable, triple)) = parts.open.pop_front() {
            use Expression as E;
            let part = |function| E::FunctionCall(function, vec![variable.clone().into()]);
            conditions.push(part(Function::IsTriple));
            for (function, term) in [
                (Function::Subject, triple.subject),
                (Function::Predicate, triple.predicate.into()),
                (Function::Object, triple.object),
            ] {
                let value = part(function);
                let mut term = term;
                self.term(&mut term, &mut parts);
                match variable_of(&term) {
                    Some(name) if parts.known.insert(name.clone()) => {
                        let inner = std::mem::replace(
                            pattern,
                            GraphPattern::Bgp {
                                patterns: Vec::new(),
                            },
                        );
                        *pattern = GraphPattern::Extend {
                            inner: Box::new(inner),
                            variable: name,
                            expression: value,
                        };
                    }
                    Some(name) => {
                        conditions.push(E::SameTerm(Box::new(value), Box::new(name.into())));
                    }
                    None => {
                        let constant = Box::new(constant(term));
                        conditions.push(E::SameTerm(Box::new(value), constant));
                    }
                }
            }
        }
        // Pairs of pairs, since a long chain would be a deep query.
        while conditions.len() > 1 {
            let mut pairs = Vec::new();
            let mut rest = conditions.into_iter();
            while let Some(first) = rest.next() {
                pairs.push(match rest.next() {
                    Some(second) => Expression::And(Box::new(first), Box::new(second)),
                    None => first,
                });
            }
            conditions = pairs;
        }
        if let Some(expr) = conditions.pop() {
            let inner = std::mem::replace(
                pattern,
                GraphPattern::Bgp {
                    patterns: Vec::new(),
                },
            );
            *pattern = GraphPattern::Filter {
                expr,
                inner: Box::new(inner),
            };
        }
    }
}

#[derive(Default)]
struct Parts {
    /// The triple terms to take apart, with the variables for them
    open: VecDeque<(Variable, TriplePattern)>,
    /// The labels of the blank nodes in triple terms, which need variables
    blank: HashSet<String>,
    /// The variables that have a value
    known: HashSet<Variable>,
}

impl Parts {
    /// Remember the variable of a term that stays in the pattern.
    fn see(&mut self, term: &mut TermPattern) {
        if let TermPattern::BlankNode(node) = term {
            if self.blank.contains(node.as_str()) {
                if let Some(variable) = variable_of(term) {
                    *term = variable.into();
                }
            }
        }
        if let TermPattern::Variable(variable) = term {
            self.known.insert(variable.clone());
        }
    }

    fn add_blank_nodes(&mut self, triple: &TriplePattern) {
        for term in [&triple.subject, &triple.object] {
            match term {
                TermPattern::BlankNode(node) => {
                    self.blank.insert(node.as_str().to_owned());
                }
                TermPattern::Triple(inner) => self.add_blank_nodes(inner),
                _ => {}
            }
        }
    }
}

/// The variable of a term. A blank node in a pattern is a variable too, and the query translator
/// uses this name for it.
fn variable_of(term: &TermPattern) -> Option<Variable> {
    match term {
        TermPattern::Variable(variable) => Some(variable.clone()),
        TermPattern::BlankNode(node) => {
            Some(Variable::new_unchecked(format!("_:{}", node.as_str())))
        }
        _ => None,
    }
}

/// Whether a triple term has no variables and no blank nodes
fn is_constant(triple: &TriplePattern) -> bool {
    let is_constant_term = |term: &TermPattern| match term {
        TermPattern::NamedNode(_) | TermPattern::Literal(_) => true,
        TermPattern::Triple(triple) => is_constant(triple),
        TermPattern::Variable(_) | TermPattern::BlankNode(_) => false,
    };
    matches!(triple.predicate, NamedNodePattern::NamedNode(_))
        && is_constant_term(&triple.subject)
        && is_constant_term(&triple.object)
}

fn constant(term: TermPattern) -> Expression {
    match term {
        TermPattern::NamedNode(node) => node.into(),
        TermPattern::Literal(literal) => literal.into(),
        TermPattern::Variable(variable) => variable.into(),
        TermPattern::BlankNode(node) => {
            Variable::new_unchecked(format!("_:{}", node.as_str())).into()
        }
        TermPattern::Triple(triple) => Expression::FunctionCall(
            Function::Triple,
            vec![
                constant(triple.subject),
                triple.predicate.into(),
                constant(triple.object),
            ],
        ),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use spargebra::SparqlParser;

    /// Expect these texts in this order in the expanded pattern.
    fn check(pattern: &str, expected: &[&str]) {
        let mut query = SparqlParser::new()
            .parse_query(&format!("SELECT * {{ {pattern} }}"))
            .unwrap();
        expand(&mut query, None);
        let text = query.to_string().replace("?_:triple term ", "?T");
        let mut rest = &*text;
        for part in expected {
            let Some((_, after)) = rest.split_once(part) else {
                panic!("{part} is missing or not in order: {text}");
            };
            rest = after;
        }
    }

    #[test]
    fn test_constant_terms_stay() {
        let term = "<urn:r> <urn:p> <<( <urn:s> <urn:p> <urn:o> )>> .";
        check(term, &["WHERE {", term, "}"]);
    }

    #[test]
    fn test_variables_get_the_parts() {
        check(
            "?r <urn:p> <<( ?s <urn:q> 1 )>>",
            &[
                "?r <urn:p> ?T1 .",
                "BIND(SUBJECT(?T1) AS ?s)",
                "isTRIPLE(?T1)",
                "sameTerm(PREDICATE(?T1), <urn:q>)",
                "sameTerm(OBJECT(?T1), \"1\"",
            ],
        );
        // A variable that has a value already is compared.
        check(
            "?s <urn:p> <<( ?s ?p ?p )>>",
            &[
                "BIND(PREDICATE(?T1) AS ?p)",
                "sameTerm(SUBJECT(?T1), ?s)",
                "sameTerm(OBJECT(?T1), ?p)",
            ],
        );
        // A blank node is the same one in the rest of the pattern.
        check(
            "?r <urn:p> <<( _:b <urn:q> _:b )>> . _:b <urn:p> 1",
            &[
                "?_:b <urn:p> \"1\"",
                "sameTerm(SUBJECT(?T1), ?_:b)",
                "sameTerm(OBJECT(?T1), ?_:b)",
            ],
        );
        check(
            "?r <urn:p> <<( <urn:s> <urn:q> <<( ?s <urn:q> <urn:o> )>> )>>",
            &[
                "BIND(OBJECT(?T1) AS ?T2)",
                "BIND(SUBJECT(?T2) AS ?s)",
                "isTRIPLE(?T2)",
            ],
        );
    }

    #[test]
    fn test_every_part_of_a_query_is_expanded() {
        let term = "?r <urn:p> <<( ?s <urn:q> 1 )>>";
        let bind = "BIND(SUBJECT(?T1) AS ?s)";
        for pattern in [
            format!("?a ?b ?c OPTIONAL {{ {term} FILTER(?s = ?a) }}"),
            format!("?a ?b ?c MINUS {{ {term} }}"),
            format!("{{ ?a ?b ?c }} UNION {{ {term} }}"),
            format!("GRAPH ?g {{ {term} }}"),
            format!("{{ SELECT DISTINCT ?s {{ {term} }} ORDER BY ?s LIMIT 1 }}"),
            format!("?a ?b ?c FILTER(?a = 1 || !(EXISTS {{ {term} }}))"),
            format!("?a ?b ?c BIND(IF(EXISTS {{ {term} }}, 1, 2) AS ?d)"),
            format!("?a ?b ?c FILTER(COALESCE(?a IN (1, EXISTS {{ {term} }}), false))"),
        ] {
            check(&pattern, &[bind]);
        }
        check(
            "<<( ?s <urn:q> 1 )>> <urn:p>* ?o",
            &["?T1", "<urn:p>", "?o", bind],
        );
    }
}
