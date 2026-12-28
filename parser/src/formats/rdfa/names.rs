//! How values of RDFa attributes become IRIs and blank nodes

use std::collections::HashMap;
use std::fmt::Write;
use std::rc::Rc;

use html5ever::{ns, Attribute};

use crate::results::rdfxml::{is_name_char, is_name_start};

pub const XHV: &str = "http://www.w3.org/1999/xhtml/vocab#";

/// The prefixes that can be used without a declaration, from
/// <https://www.w3.org/2011/rdfa-context/rdfa-1.1>
const INITIAL_PREFIXES: [(&str, &str); 46] = [
    ("as", "https://www.w3.org/ns/activitystreams#"),
    ("cc", "http://creativecommons.org/ns#"),
    ("csvw", "http://www.w3.org/ns/csvw#"),
    ("ctag", "http://commontag.org/ns#"),
    ("dc", "http://purl.org/dc/terms/"),
    ("dc11", "http://purl.org/dc/elements/1.1/"),
    ("dcat", "http://www.w3.org/ns/dcat#"),
    ("dcterms", "http://purl.org/dc/terms/"),
    ("dqv", "http://www.w3.org/ns/dqv#"),
    ("duv", "https://www.w3.org/ns/duv#"),
    ("foaf", "http://xmlns.com/foaf/0.1/"),
    ("gr", "http://purl.org/goodrelations/v1#"),
    ("grddl", "http://www.w3.org/2003/g/data-view#"),
    ("ical", "http://www.w3.org/2002/12/cal/icaltzd#"),
    ("jsonld", "http://www.w3.org/ns/json-ld#"),
    ("ldp", "http://www.w3.org/ns/ldp#"),
    ("ma", "http://www.w3.org/ns/ma-ont#"),
    ("oa", "http://www.w3.org/ns/oa#"),
    ("odrl", "http://www.w3.org/ns/odrl/2/"),
    ("og", "http://ogp.me/ns#"),
    ("org", "http://www.w3.org/ns/org#"),
    ("owl", "http://www.w3.org/2002/07/owl#"),
    ("prov", "http://www.w3.org/ns/prov#"),
    ("qb", "http://purl.org/linked-data/cube#"),
    ("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"),
    ("rdfa", "http://www.w3.org/ns/rdfa#"),
    ("rdfs", "http://www.w3.org/2000/01/rdf-schema#"),
    ("rev", "http://purl.org/stuff/rev#"),
    ("rif", "http://www.w3.org/2007/rif#"),
    ("rr", "http://www.w3.org/ns/r2rml#"),
    ("schema", "http://schema.org/"),
    ("sd", "http://www.w3.org/ns/sparql-service-description#"),
    ("sioc", "http://rdfs.org/sioc/ns#"),
    ("skos", "http://www.w3.org/2004/02/skos/core#"),
    ("skosxl", "http://www.w3.org/2008/05/skos-xl#"),
    ("sosa", "http://www.w3.org/ns/sosa/"),
    ("ssn", "http://www.w3.org/ns/ssn/"),
    ("time", "http://www.w3.org/2006/time#"),
    ("v", "http://rdf.data-vocabulary.org/#"),
    ("vcard", "http://www.w3.org/2006/vcard/ns#"),
    ("void", "http://rdfs.org/ns/void#"),
    ("wdr", "http://www.w3.org/2007/05/powder#"),
    ("wdrs", "http://www.w3.org/2007/05/powder-s#"),
    ("xhv", XHV),
    ("xml", "http://www.w3.org/XML/1998/namespace"),
    ("xsd", "http://www.w3.org/2001/XMLSchema#"),
];

/// The terms that can be used without a vocabulary
const INITIAL_TERMS: [(&str, &str); 3] = [
    (
        "describedby",
        "http://www.w3.org/2007/05/powder-s#describedby",
    ),
    ("license", "http://www.w3.org/1999/xhtml/vocab#license"),
    ("role", "http://www.w3.org/1999/xhtml/vocab#role"),
];

/// What it costs to look for a prefix in the declarations of one element, as a size in bytes
const LOOKUP: usize = 16;

/// What a declaration costs in addition to its text, in bytes
pub const DECLARATION: usize = 128;

/// The most that the declarations in `prefix` need in addition to their text, as a size in bytes
pub fn declaration_cost(attributes: &[Attribute]) -> usize {
    let prefixes = attribute(attributes, "prefix").unwrap_or_default();
    prefixes.split_ascii_whitespace().count().div_ceil(2) * DECLARATION
}

/// The most that a label can grow with [`blank_label`]
pub const LABEL_GROWTH: usize = 4;

/// Whether RDFa allows the name of a prefix, which must be an XML name without a colon
fn is_prefix(name: &str) -> bool {
    name != "_" && name.starts_with(is_name_start) && name.chars().all(is_name_char)
}

/// Whether a text is a language tag, so that all formats can write it
pub fn is_language(tag: &str) -> bool {
    let is_part = |part: &str| {
        (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    };
    let first = tag.split('-').next().unwrap_or_default();
    first.bytes().all(|byte| byte.is_ascii_alphabetic()) && tag.split('-').all(is_part)
}

/// The label of a blank node, which can have any characters in RDFa, with only those that all
/// formats allow. Different labels stay different.
pub fn blank_label(label: &str) -> String {
    let mut safe = String::with_capacity(label.len());
    for character in label.chars() {
        if character.is_ascii_alphanumeric() {
            safe.push(character);
        } else {
            let _ = write!(safe, "_{:x}_", u32::from(character));
        }
    }
    safe
}

/// The prefixes that an element declares, and those of the elements around it
#[derive(Default)]
pub struct Prefixes {
    declared: HashMap<String, Rc<str>>,
    outer: Option<Rc<Self>>,
    /// How many elements around this one have declarations
    depth: usize,
}

impl Prefixes {
    /// Add the declarations of an element.
    pub fn with(self: &Rc<Self>, attributes: &[Attribute]) -> Rc<Self> {
        let mut declared = HashMap::new();
        for attribute in attributes {
            // In SVG and MathML, the names of some declarations are split.
            let name = if attribute.name.ns == ns!(xmlns) {
                Some(&*attribute.name.local).filter(|name| *name != "xmlns")
            } else {
                attribute.name.local.strip_prefix("xmlns:")
            };
            if let Some(name) = name.filter(|name| is_prefix(name)) {
                declared.insert(name.to_lowercase(), attribute.value.trim().into());
            }
        }
        if let Some(prefixes) = attribute(attributes, "prefix") {
            let mut parts = prefixes.split_ascii_whitespace();
            while let Some(part) = parts.next() {
                let Some(name) = part.strip_suffix(':') else {
                    continue;
                };
                let Some(iri) = parts.next() else { break };
                if is_prefix(name) {
                    declared.insert(name.to_lowercase(), iri.into());
                }
            }
        }
        if declared.is_empty() {
            return Rc::clone(self);
        }
        Rc::new(Self {
            declared,
            outer: Some(Rc::clone(self)),
            depth: self.depth + 1,
        })
    }

    /// The most that it can cost to look for the prefix of this name, as a size in bytes. Each
    /// element with declarations reads the whole prefix.
    pub fn lookup_cost(&self, name: &str) -> usize {
        let prefix = name.split_once(':').map_or(0, |(prefix, _)| prefix.len());
        self.depth.saturating_mul(LOOKUP + prefix)
    }

    /// The declarations of the last element that has some
    pub const fn own(&self) -> &HashMap<String, Rc<str>> {
        &self.declared
    }

    /// The declarations of all elements, without the prefixes that need none, and how many
    /// declarations were read for them
    pub fn all(&self) -> (HashMap<&str, &Rc<str>>, usize) {
        let mut all = HashMap::new();
        let mut count = 0;
        let mut scope = Some(self);
        while let Some(prefixes) = scope {
            count += prefixes.declared.len();
            for (prefix, iri) in &prefixes.declared {
                all.entry(&**prefix).or_insert(iri);
            }
            scope = prefixes.outer.as_deref();
        }
        (all, count)
    }

    pub fn get(&self, prefix: &str) -> Option<Rc<str>> {
        let prefix = prefix.to_lowercase();
        let mut scope = Some(self);
        while let Some(prefixes) = scope {
            if let Some(iri) = prefixes.declared.get(&prefix) {
                return Some(Rc::clone(iri));
            }
            scope = prefixes.outer.as_deref();
        }
        let initial = INITIAL_PREFIXES.iter().find(|(name, _)| *name == prefix);
        initial.map(|(_, iri)| Rc::from(*iri))
    }
}

/// The value of an attribute without a namespace
pub fn attribute<'a>(attributes: &'a [Attribute], name: &str) -> Option<&'a str> {
    let mut attributes = attributes.iter();
    let attribute = attributes.find(|a| a.name.ns.is_empty() && &*a.name.local == name)?;
    Some(&attribute.value)
}

/// What a compact IRI stands for
pub enum Curie<'a> {
    Iri(String),
    /// The label of a blank node, which can be empty
    Blank(&'a str),
}

impl<'a> Curie<'a> {
    pub fn read(value: &'a str, prefixes: &Prefixes) -> Option<Self> {
        let (prefix, reference) = value.split_once(':')?;
        if prefix == "_" {
            return Some(Self::Blank(reference));
        }
        if reference.starts_with("//") {
            return None;
        }
        let namespace = if prefix.is_empty() {
            Rc::from(XHV)
        } else {
            prefixes.get(prefix)?
        };
        Some(Self::Iri(format!("{namespace}{reference}")))
    }
}

/// Whether a value is a term, which is a name that can also contain `/`
pub fn is_term(value: &str) -> bool {
    value.starts_with(is_name_start) && value.chars().all(|c| is_name_char(c) || c == '/')
}

pub fn initial_term(term: &str) -> Option<&'static str> {
    // The names differ in more than their case, so the exact one needs no precedence.
    let mut terms = INITIAL_TERMS.iter();
    let found = terms.find(|(name, _)| name.eq_ignore_ascii_case(term));
    found.map(|(_, iri)| *iri)
}
