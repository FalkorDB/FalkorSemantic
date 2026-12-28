//! Writes HTML elements as canonical XML, for values of `rdf:XMLLiteral`

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

use html5ever::{Attribute, QualName};

use super::names::Prefixes;
use super::tree::{Data, Tree};
use crate::results::rdfxml::{is_name_char, is_name_start};

const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";

/// The namespaces that the elements around a node declare in the output, by prefix
type Declared = BTreeMap<String, String>;

/// Write what is in a node. Names that XML does not allow are changed as HTML requires:
/// <https://html.spec.whatwg.org/#coercing-an-html-dom-into-an-infoset>
pub fn content(tree: &Tree, node: usize, prefixes: &Rc<Prefixes>) -> String {
    let mut output = String::new();
    let scope = Scope {
        prefixes: Rc::clone(prefixes),
        declared: Rc::default(),
    };
    let mut open = vec![(tree.0[node].children.iter(), String::new(), scope)];
    while let Some((children, element, scope)) = open.last_mut() {
        let Some(child) = children.next() else {
            if !element.is_empty() {
                let _ = write!(output, "</{element}>");
            }
            open.pop();
            continue;
        };
        match &tree.0[*child].data {
            Data::Document => {}
            Data::Text(text) => escape(&mut output, text, false),
            Data::Comment(text) => {
                let text = text.replace("--", "- -").replace("--", "- -");
                let end = if text.ends_with('-') { " " } else { "" };
                let text: String = text.chars().map(allowed).collect();
                let _ = write!(output, "<!--{text}{end}-->");
            }
            Data::Element { name, attributes } => {
                let (element, scope) = write_start(&mut output, name, attributes, scope);
                open.push((tree.0[*child].children.iter(), element, scope));
            }
        }
    }
    output
}

/// What the elements around a node declare
struct Scope {
    prefixes: Rc<Prefixes>,
    declared: Rc<Declared>,
}

/// Write a start tag. Returns the name of the element in XML and the scope of its content.
fn write_start(
    output: &mut String,
    name: &QualName,
    attributes: &[Attribute],
    scope: &Scope,
) -> (String, Scope) {
    let prefixes = scope.prefixes.with(attributes);
    let mut used = Declared::new();
    let element = qualified(name, &prefixes, &mut used);
    if !element.contains(':') {
        used.insert(String::new(), name.ns.to_string());
    }
    let mut seen = HashSet::new();
    let mut written = BTreeMap::new();
    for attribute in attributes {
        let local = &*attribute.name.local;
        if &*attribute.name.ns == XMLNS || local == "xmlns" || local.starts_with("xmlns:") {
            continue;
        }
        let name = qualified(&attribute.name, &prefixes, &mut used);
        let namespace = match name.split_once(':') {
            Some(("xml", _)) => XML.to_owned(),
            Some((prefix, _)) => used.get(prefix).cloned().unwrap_or_default(),
            None => String::new(),
        };
        let local = name.rsplit(':').next().unwrap_or_default().to_owned();
        // Two prefixes can stand for the same namespace.
        if seen.insert((namespace.clone(), local.clone())) {
            written.insert((namespace, local), (name, &attribute.value));
        }
    }
    let _ = write!(output, "<{element}");
    let mut declared = Rc::clone(&scope.declared);
    for (prefix, namespace) in used {
        if declared.get(&prefix) == Some(&namespace) {
            continue;
        }
        let colon = if prefix.is_empty() { "" } else { ":" };
        let _ = write!(output, " xmlns{colon}{prefix}=\"");
        escape(output, &namespace, true);
        output.push('"');
        Rc::make_mut(&mut declared).insert(prefix, namespace);
    }
    for (name, value) in written.values() {
        let _ = write!(output, " {name}=\"");
        escape(output, value, true);
        output.push('"');
    }
    output.push('>');
    (element, Scope { prefixes, declared })
}

/// The name in XML. A prefix stays if it has a namespace, which goes to `used`.
fn qualified(name: &QualName, prefixes: &Prefixes, used: &mut Declared) -> String {
    if let Some(prefix) = name.prefix.as_ref().filter(|prefix| !prefix.is_empty()) {
        if &**prefix != "xml" {
            used.insert(prefix.to_string(), name.ns.to_string());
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
            let namespace = namespace.filter(|iri| !["", XML, XMLNS].contains(iri));
            // An attribute of a foreign element can already use the prefix.
            let is_free = |iri: &str| used.get(prefix).is_none_or(|other| other == iri);
            if let Some(namespace) = namespace.filter(|iri| is_free(iri)) {
                used.insert(prefix.to_owned(), namespace.to_owned());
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

fn escape(output: &mut String, text: &str, is_attribute: bool) {
    for c in text.chars().map(allowed) {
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
