//! Writes HTML elements as canonical XML, for values of `rdf:XMLLiteral`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::rc::Rc;

use html5ever::{Attribute, QualName};

use super::names::{declaration_cost, Prefixes, DECLARATION};
use super::tree::{Data, Tree};
use crate::results::rdfxml::{is_name_char, is_name_start};

const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";

/// The namespaces that the elements around a node declare in the output, by prefix
type Declared = BTreeMap<String, Rc<str>>;

/// Write what is in a node. Names that XML does not allow are changed as HTML requires:
/// <https://html.spec.whatwg.org/#coercing-an-html-dom-into-an-infoset>
///
/// Each outer element declares all prefixes of the document that are known there. Returns the
/// output and the additional work for declarations in bytes, or `None` if both together are more
/// than `max_size`.
pub fn content(
    tree: &Tree,
    node: usize,
    prefixes: &Rc<Prefixes>,
    max_size: usize,
) -> Option<(String, usize)> {
    let mut output = String::new();
    let mut known = None;
    let mut work = 0;
    let scope = Scope {
        prefixes: Rc::clone(prefixes),
        declared: Rc::default(),
    };
    let mut open = vec![(tree.content(node).iter(), String::new(), scope)];
    loop {
        if output.len() + work > max_size {
            return None;
        }
        let is_outer = open.len() == 1;
        let Some((children, element, scope)) = open.last_mut() else {
            return Some((output, work));
        };
        let Some(child) = children.next() else {
            if !element.is_empty() {
                let _ = write!(output, "</{element}>");
            }
            open.pop();
            continue;
        };
        match &tree.0[*child].data {
            Data::Document => {}
            Data::Text(text) => escape(&mut output, text, false, max_size),
            Data::Comment(text) => {
                output.push_str("<!--");
                let mut chars = text.chars().peekable();
                while let Some(c) = chars.next() {
                    if output.len() > max_size {
                        return None;
                    }
                    output.push(allowed(c));
                    // A comment cannot contain `--` or end with `-`.
                    if c == '-' && chars.peek().is_none_or(|next| *next == '-') {
                        output.push(' ');
                    }
                }
                output.push_str("-->");
            }
            Data::Element { name, attributes } => {
                let known = is_outer.then(|| {
                    &*known.get_or_insert_with(|| {
                        let (all, read) = prefixes.all();
                        work += read;
                        let all = all.into_iter();
                        all.filter(|(prefix, iri)| can_declare(prefix, iri))
                            .map(|(prefix, iri)| (prefix.to_owned(), Rc::clone(iri)))
                            .collect()
                    })
                });
                work += known.map_or(0, |known: &Declared| known.len() * DECLARATION);
                // Each name can have a prefix.
                let names = attributes.iter().map(|a| &a.name).chain([&**name]);
                work += names
                    .map(|name| scope.prefixes.lookup_cost(&name.local))
                    .sum::<usize>();
                work += attributes.iter().map(|a| a.value.len()).sum::<usize>();
                work += declaration_cost(attributes);
                if output.len() + work > max_size {
                    return None;
                }
                let (element, scope, copied) =
                    write_start(&mut output, name, attributes, scope, known, max_size);
                work += copied;
                open.push((tree.content(*child).iter(), element, scope));
            }
        }
    }
}

/// Whether XML allows this declaration
fn can_declare(prefix: &str, namespace: &str) -> bool {
    !["xml", "xmlns", ""].contains(&prefix)
        && coerce(prefix) == prefix
        && !["", XML, XMLNS].contains(&namespace)
}

/// What the elements around a node declare
struct Scope {
    prefixes: Rc<Prefixes>,
    declared: Rc<Declared>,
}

/// Write a start tag. Returns the name of the element in XML, the scope of its content, and the
/// size of the declarations that were copied for it.
fn write_start(
    output: &mut String,
    name: &QualName,
    attributes: &[Attribute],
    scope: &Scope,
    known: Option<&Declared>,
    max_size: usize,
) -> (String, Scope, usize) {
    let prefixes = scope.prefixes.with(attributes);
    let mut used = Declared::new();
    // These have a fixed namespace, so names that only look like them cannot use the prefix.
    for attribute in attributes.iter().filter(|a| &*a.name.ns != XMLNS) {
        if attribute.name.prefix.is_some() {
            qualified(&attribute.name, &prefixes, &mut used);
        }
    }
    let element = qualified(name, &prefixes, &mut used);
    if !element.contains(':') {
        used.insert(String::new(), Rc::from(&*name.ns));
    }
    let mut names = Vec::new();
    for attribute in attributes {
        let local = &*attribute.name.local;
        if &*attribute.name.ns == XMLNS || local == "xmlns" || local.starts_with("xmlns:") {
            continue;
        }
        let name = qualified(&attribute.name, &prefixes, &mut used);
        names.push((name, &attribute.value));
    }
    // The order of attributes depends on their namespaces, which can be long.
    let namespaces: BTreeSet<&str> = used.values().map(|iri| &**iri).chain([XML]).collect();
    let places: HashMap<&str, usize> = namespaces.into_iter().zip(1..).collect();
    let mut places: HashMap<&str, usize> = used
        .iter()
        .map(|(prefix, iri)| (&**prefix, places[&**iri]))
        .chain([("xml", places[XML])])
        .collect();
    places.remove("");
    let mut written = BTreeMap::new();
    for (name, value) in &names {
        let (place, local) = match name.split_once(':') {
            Some((prefix, local)) => (places.get(prefix).copied().unwrap_or_default(), local),
            None => (0, &**name),
        };
        // Two prefixes can stand for the same namespace.
        written.entry((place, local)).or_insert((name, value));
    }
    if !Rc::ptr_eq(&prefixes, &scope.prefixes) {
        for (prefix, namespace) in prefixes.own() {
            if !used.contains_key(prefix) && can_declare(prefix, namespace) {
                used.insert(prefix.clone(), Rc::clone(namespace));
            }
        }
    }
    for (prefix, namespace) in known.into_iter().flatten() {
        if !used.contains_key(prefix) {
            used.insert(prefix.clone(), Rc::clone(namespace));
        }
    }
    let _ = write!(output, "<{element}");
    let mut declared = Rc::clone(&scope.declared);
    let mut copied = 0;
    for (prefix, namespace) in used {
        if declared.get(&prefix) == Some(&namespace) {
            continue;
        }
        let colon = if prefix.is_empty() { "" } else { ":" };
        let _ = write!(output, " xmlns{colon}{prefix}=\"");
        escape(output, &namespace, true, max_size);
        output.push('"');
        // The elements around this one keep their own declarations.
        if Rc::ptr_eq(&declared, &scope.declared) {
            // They share the text of the namespaces.
            let sizes = declared.keys().map(|prefix| prefix.len() + DECLARATION);
            copied = sizes.sum();
        }
        Rc::make_mut(&mut declared).insert(prefix, namespace);
    }
    for (name, value) in written.values() {
        let _ = write!(output, " {name}=\"");
        escape(output, value, true, max_size);
        output.push('"');
    }
    output.push('>');
    (element, Scope { prefixes, declared }, copied)
}

/// The name in XML. A prefix stays if it has a namespace, which goes to `used`.
fn qualified(name: &QualName, prefixes: &Prefixes, used: &mut Declared) -> String {
    if let Some(prefix) = name.prefix.as_ref().filter(|prefix| !prefix.is_empty()) {
        if &**prefix != "xml" {
            used.insert(prefix.to_string(), Rc::from(&*name.ns));
        }
        return format!("{prefix}:{}", coerce(&name.local));
    }
    if let Some((prefix, local)) = name.local.split_once(':') {
        let is_name = |name: &str| coerce(name) == name && !name.is_empty();
        if is_name(prefix) && is_name(local) && prefix != "xmlns" {
            if prefix == "xml" {
                return format!("{prefix}:{local}");
            }
            let namespace = prefixes.get(prefix);
            let namespace = namespace.filter(|iri| !["", XML, XMLNS].contains(&&**iri));
            // An attribute of a foreign element can already use the prefix.
            // Two uses of one declaration are equal without a comparison of the texts.
            let is_free = |iri: &Rc<str>| used.get(prefix).is_none_or(|other| other == iri);
            if let Some(namespace) = namespace.filter(|iri| is_free(iri)) {
                used.insert(prefix.to_owned(), namespace);
                return format!("{prefix}:{local}");
            }
        }
    }
    coerce(&name.local)
}

fn coerce(name: &str) -> String {
    let mut output = String::new();
    for c in name.chars() {
        if is_name_start(c) || !output.is_empty() && is_name_char(c) {
            output.push(c);
        } else {
            let _ = write!(output, "U{:06X}", u32::from(c));
        }
    }
    output
}

const fn allowed(c: char) -> char {
    match c {
        '\t' | '\n' | '\r' | '\u{20}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}' => c,
        _ => '\u{FFFD}',
    }
}

/// Write a text, or the start of it if the output is larger than `max_size` then.
fn escape(output: &mut String, text: &str, is_attribute: bool, max_size: usize) {
    for c in text.chars().map(allowed) {
        if output.len() > max_size {
            return;
        }
        match c {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '\r' => output.push_str("&#xD;"),
            '>' if !is_attribute => output.push_str("&gt;"),
            '"' if is_attribute => output.push_str("&quot;"),
            '\t' if is_attribute => output.push_str("&#x9;"),
            '\n' if is_attribute => output.push_str("&#xA;"),
            c => output.push(c),
        }
    }
}
