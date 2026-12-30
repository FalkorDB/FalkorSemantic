//! JSON-LD Parser
//!
//! Parser for JSON-LD 1.1. `oxjsonld` does the work. It is recursive and copies contexts, so
//! [`Scan`] first checks that a document cannot use much more time or memory than its size
//! suggests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use json_event_parser::{JsonEvent, SliceJsonParser};
use oxiri::{Iri, IriRef};

use oxrdf::{Literal, Term};

use super::common::{
    check_limits, current_limits, expansion_limit, prefixed, reach_limit, with_current_limits,
    Converter, DocumentLimits, ParseErrorInfo,
};
use crate::rdf::Quad;

/// Maximum nesting of arrays and objects. The memory grows with the square of the depth.
const MAX_DEPTH: usize = 128;

/// Maximum number of keys in one context with those that it loads. A chain of terms such as
/// `"a": "b:x", "b": "c:x"` is resolved recursively.
const MAX_CONTEXT_KEYS: usize = 50_000;

/// Stack for each key of a context. A debug build needs the most, less than 12 KiB.
const STACK_PER_KEY: usize = 16 * 1024;

const BASE_STACK: usize = 16 * 1024 * 1024;

/// Maximum number of context keys that are in memory at a time. Each object with a context has
/// its own copy of all terms, with about 900 bytes for each.
const MAX_LIVE_KEYS: usize = 200_000;

/// Maximum number of context keys that are copied while a document is read, which takes a few
/// seconds.
const MAX_COPIED_KEYS: usize = 20_000_000;

/// The bytes of terms that take as long to read as the copy of a key. A caller with a small limit
/// for terms wants a result soon, so this also limits the copies.
const BYTES_PER_COPIED_KEY: usize = 16;

/// How many times longer it takes to use a key of a context that is loaded, compared to a copy
const LOADED_KEY_COPIES: usize = 4;

/// Maximum number of contexts that a document can load.
const MAX_LOADED_CONTEXTS: usize = 64;

/// Maximum number of different IRIs to look up for a document. Texts in JSON literals can look like
/// contexts, so this is higher.
const MAX_LOOKUPS: usize = 10_000;

/// Maximum number of contexts by IRI that one object or term can apply, counting repeated ones and
/// those that a context refers to. `oxjsonld` can keep an error for each.
const MAX_APPLIED_CONTEXTS: usize = 10_000;

/// Maximum size of the contexts to read again for `@import`, which takes less than a second.
const MAX_IMPORTED_TEXT: usize = 64 * 1024 * 1024;

/// How deeply contexts can refer to each other in `oxjsonld`
const MAX_CONTEXT_RECURSION: usize = 8;

/// The JSON document with a context
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextDocument {
    /// Where the document is, if this is not the IRI that was asked for, such as after a redirect.
    /// References to other contexts are relative to this.
    pub iri: Option<String>,
    /// The JSON text
    pub text: String,
}

impl From<String> for ContextDocument {
    fn from(text: String) -> Self {
        Self { iri: None, text }
    }
}

impl ContextDocument {
    fn iri_or<'a>(&'a self, asked: &'a str) -> &'a str {
        self.iri.as_deref().unwrap_or(asked)
    }
}

type Contexts = HashMap<String, Result<ContextDocument, String>>;

/// Parse a JSON-LD document. Blank nodes get `blank_node_prefix` before their label.
///
/// `load` returns the JSON document for the IRI of a context, or the reason why it is not
/// available. It is also called for texts that only look like a context, so an unknown IRI should
/// take little time. Relative IRIs need a `base` or an `@base` in the document. Without one, their
/// statements are left out, as JSON-LD requires.
pub fn parse_jsonld<C: Into<ContextDocument>>(
    input: &str,
    base: Option<&str>,
    blank_node_prefix: Option<&str>,
    load: impl Fn(&str) -> Result<C, String>,
) -> Result<Vec<Quad>, ParseErrorInfo> {
    let mut scan = Scan::default();
    scan.read(input, base)?;
    let contexts = load_contexts(&mut scan, |iri| load(iri).map(Into::into))?;
    let largest = scan.objects.iter().map(|object| object.keys).max();
    let largest = largest.unwrap_or(0) + scan.loaded_keys;
    if largest > MAX_CONTEXT_KEYS {
        return Err(error(format!(
            "A JSON-LD context has {largest} keys, and at most {MAX_CONTEXT_KEYS} are supported"
        )));
    }

    let missing = Arc::new(Mutex::new(None));
    let stack = BASE_STACK + largest * STACK_PER_KEY;
    let parse = || {
        scan.check(input, base)?;
        let first_missing = Arc::clone(&missing);
        let mut parser = oxjsonld::JsonLdParser::new();
        if let Some(base) = base {
            parser = parser.with_base_iri(base).map_err(error)?;
        }
        let parser = parser
            .for_slice(input)
            .with_load_document_callback(move |url, _| {
                let (document, document_url) = match contexts.get(url) {
                    Some(Ok(document)) => (document.text.clone(), document.iri_or(url)),
                    other => {
                        let reason = match other {
                            Some(Err(reason)) => reason,
                            _ => &format!(
                                "it is unknown, or the document has more than \
                                 {MAX_LOADED_CONTEXTS} contexts by IRI"
                            ),
                        };
                        if let Ok(mut missing) = first_missing.lock() {
                            missing.get_or_insert(format!(
                                "The JSON-LD context {url} is not available: {reason}"
                            ));
                        }
                        // An error in a context that another one refers to is a panic in
                        // `oxjsonld` 0.2.8.
                        (r#"{"@context":{}}"#.into(), url)
                    }
                };
                Ok(oxjsonld::JsonLdRemoteDocument {
                    document: document.into_bytes(),
                    document_url: document_url.to_owned(),
                })
            });
        let converter = Converter::new(input, prefixed(blank_node_prefix));
        parser
            .map(|quad| {
                let mut quad = quad.map_err(error)?;
                without_direction(&mut quad.object);
                Ok(converter.quad(quad)?)
            })
            .collect()
    };
    let limits = current_limits();
    let parse = || check_limits(|| with_current_limits(limits, parse));
    // Only the pages of the stack that the parser touches are allocated.
    let result = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("jsonld-parse".into())
            .stack_size(stack)
            .spawn_scoped(scope, parse)
            .map_err(error)?
            .join()
            .map_or_else(
                |_| Err(error("The JSON-LD parser failed")),
                |(result, is_limit_reached)| {
                    if is_limit_reached {
                        reach_limit();
                    }
                    result
                },
            )
    });
    let missing = missing.lock().ok().and_then(|mut missing| missing.take());
    missing.map_or(result, |message| Err(ParseErrorInfo::new(message)))
}

fn error(error: impl std::fmt::Display) -> ParseErrorInfo {
    ParseErrorInfo::new(error.to_string())
}

/// Load all contexts that the document and its contexts refer to.
fn load_contexts(
    scan: &mut Scan,
    load: impl Fn(&str) -> Result<ContextDocument, String>,
) -> Result<Contexts, ParseErrorInfo> {
    let mut contexts = Contexts::new();
    let mut loaded_contexts = 0;
    // The imported contexts that are read, with the base of the context that imports them
    let mut imports = HashSet::new();
    while let Some(reference) = scan.references.pop_front() {
        let Reference {
            owner,
            url,
            import_base,
        } = reference;
        if let Some(context) = contexts.get(&url) {
            scan.forget_reference(owner, context.is_ok());
            if let (Ok(document), Some(base)) = (context, import_base) {
                if base != document.iri_or(&url) && imports.insert((url.clone(), base.clone())) {
                    scan.add_import(&document.text, &url, &base)?;
                }
            }
            continue;
        }
        if loaded_contexts == MAX_LOADED_CONTEXTS || contexts.len() == MAX_LOOKUPS {
            scan.forget_reference(owner, false);
            continue;
        }
        let mut entry = Loaded::default();
        let context = load(&url).and_then(|document| {
            let text = &document.text;
            let mut loaded = Scan::default();
            loaded
                .read(text, Some(document.iri_or(&url)))
                .map_err(|error| error.message)?;
            let is_object = text.trim_ascii_start().starts_with('{');
            if !is_object || !loaded.objects.first().is_some_and(|root| root.has_context) {
                return Err("the document has no @context".into());
            }
            let root = &loaded.objects[0];
            entry.cost = Cost {
                contexts: 1 + root.scoped,
                keys: loaded.context_keys,
                levels: 1 + root.levels,
            };
            scan.loaded_keys += loaded.context_keys;
            for (term, scoped) in loaded.scoped_terms {
                let known = scan.scoped_terms.entry(term).or_default();
                known.contexts += scoped.contexts;
                known.references += scoped.references;
            }
            scan.loaded_text += loaded.context_text;
            scan.loaded_references += loaded.loaded_references;
            scan.has_scoped |= loaded.has_scoped;
            // These come first, so that no text in a literal takes their place.
            for reference in loaded.references.into_iter().rev() {
                entry.references.push(reference.url.clone());
                scan.references.push_front(reference.without_owner());
            }
            entry.own_references = entry.references.len();
            entry.uses_base = loaded.uses_base;
            for (name, values) in loaded.definitions {
                scan.definitions.entry(name).or_default().extend(values);
            }
            Ok(document)
        });
        scan.forget_reference(owner, context.is_ok());
        if context.is_ok() {
            loaded_contexts += 1;
            scan.loaded.insert(url.clone(), entry);
            if import_base.is_some() {
                // Read it again with the other base, now that it is known.
                scan.references.push_front(Reference {
                    owner: None,
                    url: url.clone(),
                    import_base,
                });
            }
        }
        // The text can be in a JSON literal, which has no contexts, so a context that is not
        // available is no error until the parser needs it.
        contexts.insert(url, context);
    }
    Ok(contexts)
}

/// What decides how much time and memory a document needs
#[derive(Default)]
struct Scan {
    /// The objects outside of contexts, in the order in which they start
    objects: Vec<ObjectContext>,
    /// The keys of all contexts in the document, and of those that are loaded
    context_keys: usize,
    loaded_keys: usize,
    /// The number of keys, values and objects outside of contexts, each of which can be expanded
    names: usize,
    /// Whether a term has its own context, which each use of the term adds to the active one
    has_scoped: bool,
    /// The contexts to load
    references: VecDeque<Reference>,
    /// The size of all strings in the contexts of the document and in those that are loaded
    context_text: usize,
    loaded_text: usize,
    /// Whether a reference is relative or an `@import`, whose own references can be relative
    uses_base: bool,
    /// The size of the contexts that are read again for `@import`
    imported_text: usize,
    /// How often the document refers to a context that is loaded
    loaded_references: usize,
    /// The terms that have their own context
    scoped_terms: HashMap<String, ScopedTerm>,
    loaded: HashMap<String, Loaded>,
    /// The strings that define each term
    definitions: HashMap<String, HashSet<String>>,
}

/// The use of a context by its IRI
struct Reference {
    /// The index in [`Scan::objects`] of the object that uses it
    owner: Option<usize>,
    url: String,
    /// For `@import`, the base of the context that imports. The parser puts the imported terms in
    /// that context, so their relative references have this base too.
    import_base: Option<String>,
}

impl Reference {
    fn without_owner(self) -> Self {
        Self {
            owner: None,
            ..self
        }
    }
}

/// What it takes to apply a context once
#[derive(Clone, Copy)]
struct Cost {
    /// The number of contexts, with those that it refers to and those of its terms, which the
    /// parser applies to check them. Each starts with a copy of all active terms.
    contexts: usize,
    keys: usize,
    /// How many of these copies are in memory at a time
    levels: usize,
}

/// What each use of a term with its own context applies
#[derive(Default)]
struct ScopedTerm {
    contexts: usize,
    references: usize,
}

/// A context that is loaded
#[derive(Default)]
struct Loaded {
    /// Without the contexts that it refers to
    cost: Cost,
    /// The IRIs of the contexts that it refers to, as often as it does
    references: Vec<String>,
    /// How many of these have its own IRI as their base. The others are for `@import`.
    own_references: usize,
    /// The others, with the index of the one that they replace
    imported_references: HashSet<(usize, String)>,
    /// Whether another base can change a reference
    uses_base: bool,
}

/// What the parser copies while it reads a document
#[derive(Default)]
struct Copies {
    /// The most context keys that are in memory at a time
    live_keys: usize,
    /// All context keys that are copied
    keys: usize,
    /// The size of the copies of keys and of values of `@id`
    text: usize,
}

/// The `@context` of an object
#[derive(Default)]
struct ObjectContext {
    has_context: bool,
    keys: usize,
    /// The references to contexts that are loaded, and to others
    references: usize,
    missing: usize,
    /// The number of contexts of terms, and how deeply they are nested
    scoped: usize,
    levels: usize,
}

impl Default for Cost {
    /// A context that is not available
    fn default() -> Self {
        Self {
            contexts: 1,
            keys: 0,
            levels: 1,
        }
    }
}

/// An array or object that is not closed
struct Open {
    is_object: bool,
    /// Whether it is a context, a part of one, or a list of contexts
    place: Place,
    /// The index in [`Scan::objects`] of the object that has the context
    owner: usize,
    /// The term that a part of a context defines
    term: String,
    key: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Data,
    Context,
    Definition,
}

/// The terms whose definitions are open, from the outermost one
fn defined_terms(open: &[Open]) -> impl Iterator<Item = &str> {
    let contexts = open.iter().filter(|part| part.place == Place::Context);
    let objects = contexts.filter(|context| context.is_object);
    objects.map(|context| &*context.term)
}

impl Scan {
    /// Read a document. References to contexts are resolved against `base`.
    fn read(&mut self, input: &str, base: Option<&str>) -> Result<(), ParseErrorInfo> {
        let mut parser = SliceJsonParser::new(input.as_bytes());
        let mut open: Vec<Open> = Vec::new();
        loop {
            let event = parser.parse_next().map_err(error)?;
            // Where the event is as a value
            let (place, owner, term) = match open.last() {
                None => (Place::Data, 0, ""),
                Some(parent) => match parent.place {
                    Place::Data if parent.key == "@context" => (Place::Context, parent.owner, ""),
                    // A context can be a list of contexts.
                    Place::Context if !parent.is_object => {
                        (Place::Context, parent.owner, &*parent.term)
                    }
                    Place::Data => (Place::Data, 0, ""),
                    _ if parent.key == "@context" => (Place::Context, parent.owner, &*parent.term),
                    _ => (Place::Definition, parent.owner, &*parent.term),
                },
            };
            let is_item = open.last().is_some_and(|parent| !parent.is_object)
                && !matches!(event, JsonEvent::EndArray);
            // Strings in a list of contexts are references.
            let is_reference = place == Place::Context && matches!(event, JsonEvent::String(_));
            if is_item && place != Place::Data && !is_reference {
                // The parser reads each item of a list again when it uses the context.
                self.context_keys += 1;
                self.objects[owner].keys += 1;
            }
            match event {
                JsonEvent::Eof => return Ok(()),
                JsonEvent::StartObject | JsonEvent::StartArray => {
                    if open.len() == MAX_DEPTH {
                        return Err(error(format!(
                            "JSON-LD documents can have at most {MAX_DEPTH} nested arrays and objects"
                        )));
                    }
                    let is_object = event == JsonEvent::StartObject;
                    let owner = if place == Place::Data && is_object {
                        self.names += 1;
                        self.objects.push(ObjectContext::default());
                        self.objects.len() - 1
                    } else {
                        owner
                    };
                    let term = term.to_owned();
                    open.push(Open {
                        is_object,
                        place,
                        owner,
                        term,
                        key: String::new(),
                    });
                }
                JsonEvent::EndObject | JsonEvent::EndArray => {
                    open.pop();
                }
                JsonEvent::ObjectKey(key) => {
                    let Some(parent) = open.last_mut() else {
                        continue;
                    };
                    let is_context = key == "@context";
                    let place = parent.place;
                    if parent.place == Place::Data {
                        self.names += 1;
                        self.objects[parent.owner].has_context |= is_context;
                    } else {
                        self.context_keys += 1;
                        self.objects[parent.owner].keys += 1;
                        self.context_text += key.len();
                        self.has_scoped |= is_context;
                        if parent.place == Place::Context {
                            parent.term = key.to_string();
                            self.definitions.entry(key.to_string()).or_default();
                        }
                    }
                    let owner = parent.owner;
                    parent.key = key.into_owned();
                    if is_context && place != Place::Data {
                        // The context of a term is also applied with those around it.
                        let mut levels = 0;
                        for term in defined_terms(&open) {
                            let scoped = self.scoped_terms.entry(term.to_owned()).or_default();
                            scoped.contexts += 1;
                            levels += 1;
                        }
                        let object = &mut self.objects[owner];
                        object.scoped += 1;
                        object.levels = object.levels.max(levels);
                    }
                }
                JsonEvent::String(value) => {
                    let is_import = open.last().is_some_and(|parent| {
                        parent.place == Place::Context && parent.key == "@import"
                    });
                    if place == Place::Context || is_import {
                        self.objects[owner].references += 1;
                        self.loaded_references += 1;
                        // The parser does not change an absolute IRI either.
                        let absolute = Iri::parse(value.to_string());
                        self.uses_base |= is_import || absolute.is_err();
                        let iri = absolute.or_else(|error| {
                            let base = Iri::parse(base.ok_or(error)?)?;
                            base.resolve(&IriRef::parse(&*value)?)
                        });
                        // Those of a term count even if they are not loaded, as each use of the
                        // term applies them.
                        let last = usize::from(is_import);
                        let mut is_scoped = false;
                        for term in defined_terms(&open[..open.len() - last]) {
                            let scoped = self.scoped_terms.entry(term.to_owned()).or_default();
                            scoped.references += 1;
                            is_scoped = true;
                        }
                        let owner = (!is_scoped).then_some(owner);
                        // The parser reports invalid ones.
                        let iri = iri.map(|iri| Reference {
                            owner,
                            url: iri.into_inner(),
                            import_base: base.filter(|_| is_import).map(str::to_owned),
                        });
                        self.references.extend(iri);
                    } else if place == Place::Definition {
                        let term = term.to_owned();
                        self.context_text += value.len();
                        let values = self.definitions.entry(term).or_default();
                        values.insert(value.into_owned());
                    } else {
                        self.names += 1;
                    }
                }
                JsonEvent::Number(_) | JsonEvent::Boolean(_) | JsonEvent::Null => {
                    // With contexts of terms, each value can use one.
                    self.names += usize::from(place == Place::Data);
                }
            }
        }
    }

    /// Add the references that a loaded context has when a context with another base imports it.
    fn add_import(&mut self, text: &str, url: &str, base: &str) -> Result<(), ParseErrorInfo> {
        let Some(loaded) = self.loaded.get_mut(url).filter(|loaded| loaded.uses_base) else {
            return Ok(());
        };
        self.imported_text += text.len();
        if self.imported_text > MAX_IMPORTED_TEXT {
            return Err(error(
                "The JSON-LD document uses too many contexts that import a large context",
            ));
        }
        let mut imported = Self::default();
        imported.read(text, Some(base))?;
        for (i, reference) in imported.references.into_iter().rev().enumerate() {
            let own = &loaded.references[..loaded.own_references];
            let is_same = own.get(i) == Some(&reference.url);
            if !is_same
                && loaded
                    .imported_references
                    .insert((i, reference.url.clone()))
            {
                loaded.references.push(reference.url.clone());
                self.loaded_references += 1;
            } else if reference.import_base.is_none() {
                continue;
            }
            self.references.push_front(reference.without_owner());
        }
        Ok(())
    }

    /// Count a reference to a context that is not loaded as an empty context.
    fn forget_reference(&mut self, owner: Option<usize>, is_loaded: bool) {
        if let Some(object) = owner.filter(|_| !is_loaded) {
            self.objects[object].references -= 1;
            self.objects[object].missing += 1;
        }
    }

    /// Check what the document needs, before a parser that has no limits reads it.
    fn check(&self, input: &str, base: Option<&str>) -> Result<(), ParseErrorInfo> {
        let applied = self.application();
        let of_objects = self.objects.iter().map(|object| object.references);
        let of_terms = self.scoped_terms.values().map(|term| term.references);
        let references = of_objects.chain(of_terms).max().unwrap_or(0);
        if references.saturating_mul(applied.contexts) > MAX_APPLIED_CONTEXTS {
            return Err(error(
                "The JSON-LD document or its contexts refer to contexts by IRI too often",
            ));
        }
        let copies = self.copies(input, applied)?;
        if copies.live_keys > MAX_LIVE_KEYS || copies.keys > MAX_COPIED_KEYS {
            return Err(error(
                "The JSON-LD document uses too many or too large contexts. Use one @context for all \
                 objects",
            ));
        }
        let is_slow =
            |limits: DocumentLimits| copies.keys > limits.term_bytes / BYTES_PER_COPIED_KEY;
        if current_limits().is_some_and(is_slow) {
            reach_limit();
            return Err(error("The JSON-LD document copies its contexts too often"));
        }
        let longest = self.longest_iri() + base.map_or(0, str::len);
        // Each key of a context has its full IRI in each copy of the context.
        let keys = (self.context_keys + self.loaded_keys).max(copies.live_keys);
        let names = self.names + keys;
        let size = longest.saturating_mul(names).saturating_add(copies.text);
        let limit = expansion_limit(input);
        if size > limit {
            reach_limit();
            return Err(error(format!(
                "The JSON-LD document can need {size} bytes for its {names} names and values with \
                 full IRIs, and at most {limit} are supported for its size. Use shorter IRIs"
            )));
        }
        Ok(())
    }

    /// The highest cost of a reference to a loaded context
    fn application(&self) -> Cost {
        let mut costs: HashMap<&str, Cost> = HashMap::new();
        // One level more for the references that are too deep, and one for the context of a term
        for _ in 0..MAX_CONTEXT_RECURSION + 2 {
            let cost = |loaded: &Loaded| {
                let mut total = loaded.cost;
                for url in &loaded.references {
                    let cost = costs.get(url.as_str()).copied().unwrap_or_default();
                    total.contexts = total.contexts.saturating_add(cost.contexts);
                    total.keys = total.keys.saturating_add(cost.keys);
                    total.levels = total.levels.max(loaded.cost.levels + cost.levels);
                }
                total
            };
            let next = self.loaded.iter();
            costs = next.map(|(url, loaded)| (&**url, cost(loaded))).collect();
        }
        costs.values().fold(Cost::default(), |most, cost| Cost {
            contexts: most.contexts.max(cost.contexts),
            keys: most.keys.max(cost.keys),
            levels: most.levels.max(cost.levels),
        })
    }

    /// The names that can stand for `@id`, such as `i` in `"id": "@id", "i": "id"`
    fn id_names(&self) -> HashSet<&str> {
        let mut aliases: HashMap<&str, Vec<&str>> = HashMap::new();
        for (name, values) in &self.definitions {
            for value in values {
                aliases.entry(value).or_default().push(name);
            }
        }
        let mut names = HashSet::from(["@id"]);
        let mut open = vec!["@id"];
        while let Some(name) = open.pop() {
            for alias in aliases.remove(name).unwrap_or_default() {
                if names.insert(alias) {
                    open.push(alias);
                }
            }
        }
        names
    }

    /// What the parser copies, if a reference to a context costs up to `applied`
    fn copies(&self, input: &str, applied: Cost) -> Result<Copies, ParseErrorInfo> {
        /// An open array or object outside of contexts
        #[derive(Default)]
        struct Frame {
            active_keys: usize,
            live_keys: usize,
            key_length: usize,
            id_length: usize,
            has_id_key: bool,
            /// [`uses`] of the key, or of the one around an array
            key_uses: usize,
            /// The value of `names` at its start
            names_before: usize,
        }
        let id_names = self.id_names();
        // How often the use of a name copies the active terms
        let uses = |name: &str| {
            self.scoped_terms.get(name).map_or(0, |term| {
                let loaded = term.references.saturating_mul(applied.contexts);
                loaded.saturating_add(term.contexts)
            })
        };
        let levels = self.objects.iter().map(|object| object.levels).max();
        let levels = levels.unwrap_or(0) + applied.levels;
        let mut parser = SliceJsonParser::new(input.as_bytes());
        let mut objects = self.objects.iter();
        let mut open: Vec<Frame> = Vec::new();
        let mut copies = Copies::default();
        let (mut context_depth, mut next_is_context) = (0_usize, false);
        // The length of all keys around the event, and the number of names until now
        let (mut keys_length, mut names) = (0, 0);
        loop {
            let event = parser.parse_next().map_err(error)?;
            let is_context = std::mem::take(&mut next_is_context);
            let mut name_uses = open.last().map_or(0, |frame| frame.key_uses);
            if context_depth > 0 || is_context {
                match event {
                    JsonEvent::StartObject | JsonEvent::StartArray => context_depth += 1,
                    JsonEvent::EndObject | JsonEvent::EndArray => context_depth -= 1,
                    _ => {}
                }
                continue;
            }
            match event {
                JsonEvent::Eof => return Ok(copies),
                JsonEvent::EndObject | JsonEvent::EndArray => {
                    if let Some(frame) = open.pop() {
                        // The subject of all values, or the graph of all statements in it
                        let copied = frame.id_length.saturating_mul(names - frame.names_before);
                        copies.text = copies.text.saturating_add(copied);
                        keys_length -= frame.key_length;
                    }
                    continue;
                }
                JsonEvent::ObjectKey(key) => {
                    next_is_context = key == "@context";
                    if let Some(frame) = open.last_mut() {
                        keys_length = keys_length + key.len() - frame.key_length;
                        frame.key_length = key.len();
                        frame.has_id_key = id_names.contains(&*key);
                        frame.key_uses = uses(&key);
                    }
                }
                JsonEvent::StartObject | JsonEvent::StartArray => {
                    let mut frame = Frame {
                        names_before: names,
                        ..Frame::default()
                    };
                    if let Some(parent) = open.last() {
                        frame.active_keys = parent.active_keys;
                        frame.live_keys = parent.live_keys;
                    }
                    if event == JsonEvent::StartArray {
                        frame.key_uses = name_uses;
                    }
                    let object = (event == JsonEvent::StartObject).then(|| objects.next());
                    if let Some(object) = object.flatten().filter(|object| object.has_context) {
                        let loaded = object.references.saturating_mul(applied.keys);
                        let added = object.keys.saturating_add(loaded);
                        frame.active_keys = frame.active_keys.saturating_add(added);
                        frame.live_keys = frame.live_keys.saturating_add(frame.active_keys);
                        // Each context starts with a copy of the terms until then.
                        let loaded_contexts = object.references.saturating_mul(applied.contexts);
                        let contexts =
                            loaded_contexts.saturating_add(object.scoped + object.missing);
                        let used = (frame.active_keys + 1)
                            .saturating_mul(contexts.max(1))
                            .saturating_add(LOADED_KEY_COPIES.saturating_mul(loaded));
                        copies.keys = copies.keys.saturating_add(used);
                    }
                    if self.has_scoped {
                        // The contexts of a property and of a type
                        let scoped = frame.active_keys.saturating_mul(2);
                        frame.live_keys = frame.live_keys.saturating_add(scoped);
                    }
                    // While a context is applied, those that it uses have their own copies.
                    let nested = frame.active_keys.saturating_mul(levels - 1);
                    let live_keys = frame.live_keys.saturating_add(nested);
                    copies.live_keys = copies.live_keys.max(live_keys);
                    open.push(frame);
                }
                JsonEvent::String(value) => {
                    // It can be a type, and types can have contexts.
                    name_uses = name_uses.saturating_add(uses(&value));
                    if let Some(frame) = open.last_mut().filter(|frame| frame.has_id_key) {
                        frame.id_length = frame.id_length.max(value.len());
                    }
                }
                _ => {}
            }
            names += 1;
            // The predicate of each value
            copies.text = copies.text.saturating_add(keys_length);
            // Other names share the active terms.
            let active = open.last().map_or(0, |frame| frame.active_keys);
            let used = (active + 1).saturating_mul(name_uses);
            copies.keys = copies.keys.saturating_add(used);
        }
    }

    /// An upper bound on the length of the IRIs that the contexts can add to a name
    fn longest_iri(&self) -> usize {
        let mut lengths = HashMap::new();
        let mut longest = 0;
        for name in self.definitions.keys() {
            let Some(length) = self.expanded_length(name, &mut lengths) else {
                // Contexts that define terms by each other in turn can join all their strings.
                return self.context_text + self.loaded_text * self.loaded_references;
            };
            longest = longest.max(length);
        }
        let length = |name: &str| lengths.get(name).copied().flatten().unwrap_or(0);
        longest + length("@vocab") + length("@base")
    }

    /// The length of the longest IRI for a term, or `None` if its definition depends on itself.
    /// The contexts of a document can form a chain of any length, so this is not recursive.
    fn expanded_length<'a>(
        &'a self,
        name: &'a str,
        lengths: &mut HashMap<&'a str, Option<usize>>,
    ) -> Option<usize> {
        let mut open = vec![name];
        while let Some(&name) = open.last() {
            if let Some(Some(_)) = lengths.get(name) {
                open.pop();
                continue;
            }
            // `None` marks the terms whose definitions are being read.
            lengths.insert(name, None);
            let uses = open.len();
            let mut longest = 0;
            for value in self.definitions[name]
                .iter()
                .map(String::as_str)
                .chain([name])
            {
                let prefix = value.split_once(':');
                if prefix.is_none() && !value.is_empty() && matches!(name, "@vocab" | "@base") {
                    if value == name {
                        continue;
                    }
                    // A relative value is added to the one of the context before.
                    return None;
                }
                let prefix = prefix.filter(|(_, rest)| !rest.starts_with("//"));
                let mut length = 0;
                for used in [Some(value), prefix.map(|(prefix, _)| prefix)] {
                    // A term can be its own IRI, such as `"dc:title": "dc:title"`.
                    let Some(used) = used.filter(|used| *used != name) else {
                        continue;
                    };
                    match lengths.get(used) {
                        Some(Some(known)) => length = length.max(*known),
                        Some(None) => return None,
                        None if self.definitions.contains_key(used) => open.push(used),
                        None => {}
                    }
                }
                longest = longest.max(length + value.len());
            }
            // Otherwise, this term is read again after those that it uses.
            if open.len() == uses {
                lengths.insert(name, Some(longest));
                open.pop();
            }
        }
        lengths.get(name).copied().flatten()
    }
}

/// Drop the base direction of a text, as JSON-LD requires without the option `rdfDirection`.
fn without_direction(object: &mut Term) {
    if let Term::Literal(literal) = object {
        if let (Some(_), Some(language)) = (literal.direction(), literal.language()) {
            *literal = Literal::new_language_tagged_literal_unchecked(literal.value(), language);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn parse(document: &str) -> Result<Vec<String>, String> {
        let load = |iri: &str| match iri {
            "http://c.org/a" => Ok(r#"{"@context": ["b", {"p": "v:p"}]}"#.to_owned()),
            "http://c.org/b" => Ok(r#"{"@context": {"v": "http://v.org/"}}"#.to_owned()),
            "http://c.org/missing" => Ok(r#"{"@context": "none"}"#.to_owned()),
            "http://c.org/import" => Ok(r#"{"@context": {"@import": "none"}}"#.to_owned()),
            "http://c.org/syntax" => Ok(r#"{"@context": {}"#.to_owned()),
            "http://c.org/list" => Ok(r#"[{"@context": {}}]"#.to_owned()),
            "http://c.org/empty" => Ok("{}".to_owned()),
            // Each term extends the IRI of the one before.
            "http://c.org/chain" => Ok(format!(
                r#"{{"@context": {{"t0": "http://e.org/", {}}}}}"#,
                many(1_000, |i| format!(
                    r#""t{}": "t{i}:{}/""#,
                    i + 1,
                    "x".repeat(200)
                ))
            )),
            iri if iri.starts_with("http://c.org/many/") => Ok(r#"{"@context": {}}"#.to_owned()),
            _ => Err("not found".to_owned()),
        };
        let quads = parse_jsonld(document, None, Some("x"), load);
        let mut quads: Vec<_> = quads
            .map_err(|error| error.message)?
            .iter()
            .map(ToString::to_string)
            .collect();
        quads.sort_unstable();
        Ok(quads)
    }

    fn many(count: usize, item: impl Fn(usize) -> String) -> String {
        (0..count).map(item).collect::<Vec<_>>().join(",")
    }

    #[test]
    fn test_imports_from_one_folder_count_their_references_once() {
        // Each reference of the imported context counts once, not once for each import.
        let terms: Vec<_> = (0..3)
            .map(|i| format!(r#""t{i}": {{"@id": "urn:t", "@context": "rel"}}"#))
            .collect();
        let imported = format!(r#"{{"@context": {{{}}}}}"#, terms.join(","));
        let load = |url: &str| match url {
            "http://c/b/imported" => Ok(imported.clone()),
            "http://c/a/rel" => Ok(r#"{"@context": {"p": "urn:a"}}"#.to_owned()),
            url if url.starts_with("http://c/a/main") => {
                Ok(r#"{"@context": {"@import": "http://c/b/imported"}}"#.to_owned())
            }
            _ => Err("unknown".to_owned()),
        };
        let contexts: Vec<_> = (0..60)
            .map(|i| format!(r#""http://c/a/main{i}""#))
            .collect();
        let document = format!(
            r#"{{"@context": [{}], "@id": "urn:s", "t0": {{"p": 1}}}}"#,
            contexts.join(",")
        );
        let quads = parse_jsonld(&document, None, None, load).unwrap();
        assert_eq!(quads.len(), 2);
    }

    #[test]
    fn test_references_of_an_import_use_the_base_of_the_importing_context() {
        let load = |url: &str| match url {
            "http://c/a/main" | "http://c/d/main" => {
                Ok(r#"{"@context": {"@import": "http://c/b/imported", "x": "urn:x"}}"#.to_owned())
            }
            "http://c/b/imported" => {
                Ok(r#"{"@context": {"t": {"@id": "urn:t", "@context": "rel"}}}"#.to_owned())
            }
            "http://c/a/rel" => Ok(r#"{"@context": {"p": "urn:a"}}"#.to_owned()),
            "http://c/b/rel" => Ok(r#"{"@context": {"p": "urn:b"}}"#.to_owned()),
            "http://c/d/rel" => Ok(r#"{"@context": {"p": "urn:d"}}"#.to_owned()),
            _ => Err("unknown".to_owned()),
        };
        let object = |context: &str| {
            format!(
                r#"{{"@context": "{context}", "@id": "urn:s", "t": {{"@id": "urn:o", "p": 1}}}}"#
            )
        };
        let (a, b, d) = (
            object("http://c/a/main"),
            object("http://c/b/imported"),
            object("http://c/d/main"),
        );
        for (document, expected) in [
            (a.clone(), vec!["urn:a"]),
            (b.clone(), vec!["urn:b"]),
            (format!("[{a}, {b}, {d}]"), vec!["urn:a", "urn:b", "urn:d"]),
            (format!("[{d}, {b}, {a}]"), vec!["urn:a", "urn:b", "urn:d"]),
        ] {
            let quads = parse_jsonld(&document, None, None, load).unwrap();
            let mut predicates: Vec<_> = quads
                .iter()
                .map(|quad| quad.triple.predicate.as_str())
                .filter(|predicate| *predicate != "urn:t")
                .collect();
            predicates.sort_unstable();
            assert_eq!(predicates, expected, "{document}");
        }
    }

    #[test]
    fn test_references_use_the_final_iri_of_a_context() {
        let document = |iri: Option<&str>, text: &str| ContextDocument {
            iri: iri.map(str::to_owned),
            text: text.to_owned(),
        };
        let load = |url: &str| match url {
            "http://c/old" => Ok(document(
                Some("http://c/v2/new"),
                r#"{"@context": "child"}"#,
            )),
            "http://c/import" => Ok(document(
                Some("http://c/v2/new"),
                r#"{"@context": {"@import": "http://c/imported"}}"#,
            )),
            "http://c/imported" => Ok(document(
                Some("http://c/v3/imported"),
                r#"{"@context": {"p": {"@id": "urn:q", "@context": "child"}}}"#,
            )),
            "http://c/v2/child" => Ok(document(None, r#"{"@context": {"p": "urn:p"}}"#)),
            _ => Err(format!("unexpected {url}")),
        };
        for (context, value, predicate) in [
            ("http://c/old", "1", "urn:p"),
            ("http://c/import", r#"{"@id": "urn:o", "p": 1}"#, "urn:p"),
        ] {
            let json = format!(r#"{{"@context": "{context}", "@id": "urn:s", "p": {value}}}"#);
            let quads = parse_jsonld(&json, None, None, load).unwrap();
            let has = |quad: &Quad| quad.triple.predicate.as_str() == predicate;
            assert!(quads.iter().any(has), "{context}: {quads:?}");
        }
    }

    #[test]
    fn test_statements_and_graphs() {
        let quads = parse(
            r#"{"@context": {"@vocab": "http://v.org/", "id": "@id",
                             "date": {"@type": "http://www.w3.org/2001/XMLSchema#date"}},
                "id": "http://e.org/g",
                "date": "2026-01-02",
                "name": [{"@value": "a", "@language": "en"}, 1],
                "@graph": [{"id": "_:b", "@type": "T"}]}"#,
        )
        .unwrap();
        assert_eq!(quads.len(), 4, "{quads:?}");
        let has = |parts: &[&str]| {
            let is_match = |quad: &&String| parts.iter().all(|part| quad.contains(part));
            assert_eq!(
                quads.iter().filter(is_match).count(),
                1,
                "{parts:?} {quads:?}"
            );
        };
        has(&["_:x_b", "#type>", "<http://v.org/T>", "<http://e.org/g>"]);
        has(&[
            "<http://v.org/date>",
            "\"2026-01-02\"^^<http://www.w3.org/2001/XMLSchema#date>",
        ]);
        has(&["<http://v.org/name>", "\"a\"@en"]);
        has(&["<http://v.org/name>", "#integer>"]);

        // Relative IRIs need a base.
        let relative = r#"{"@id": "a", "urn:p": 1}"#;
        assert!(parse(relative).unwrap().is_empty());
        let quads = parse_jsonld(relative, Some("http://e.org/d"), None, |_| {
            Err::<String, _>(String::new())
        });
        assert_eq!(
            quads.unwrap()[0].triple.subject.to_string(),
            "<http://e.org/a>"
        );
    }

    #[test]
    fn test_contexts_are_loaded() {
        let quads = parse(r#"{"@context": "http://c.org/a", "@id": "urn:s", "p": true}"#);
        assert!(quads.unwrap()[0].contains("<http://v.org/p>"));
        for (context, reason) in [
            ("none", "http://c.org/none is not available: not found"),
            // An error in a context that another one uses is a panic in `oxjsonld`.
            ("missing", "http://c.org/none is not available: not found"),
            ("import", "http://c.org/none is not available: not found"),
            ("syntax", "http://c.org/syntax is not available"),
            ("list", "the document has no @context"),
            ("empty", "the document has no @context"),
        ] {
            let document = format!(r#"{{"@context": "http://c.org/{context}", "urn:p": 1}}"#);
            let error = parse(&document).unwrap_err();
            assert!(error.contains(reason), "{context}: {error}");
        }
        let error = parse(r#"{"@context": "relative", "urn:p": 1}"#).unwrap_err();
        assert!(error.contains("relative"), "{error}");
        let used = |count| {
            let contexts = many(count, |i| format!("\"http://c.org/many/{i}\""));
            parse(&format!(r#"{{"@context": [{contexts}]}}"#))
        };
        assert!(used(64).is_ok());
        let error = used(65).unwrap_err();
        assert!(error.contains("more than 64 contexts"), "{error}");
    }

    #[test]
    fn test_repeated_contexts_are_limited() {
        let read = std::cell::Cell::new(0);
        // Each of the first contexts refers to the next one several times.
        let load = |iri: &str| {
            let (kind, rest) = iri
                .strip_prefix("http://c.org/")
                .unwrap()
                .split_once('/')
                .unwrap();
            let (level, count) = rest.split_once('/').unwrap();
            let (level, count): (usize, usize) = (level.parse().unwrap(), count.parse().unwrap());
            read.set(read.get() + 1);
            let next = match (kind, level) {
                ("invalid", _) => return Ok("{}".to_owned()),
                ("cycle", _) => iri.to_owned(),
                (_, 0) => return Ok(r#"{"@context": {"p": "urn:p"}}"#.to_owned()),
                _ => format!("http://c.org/tree/{}/{count}", level - 1),
            };
            let references = many(count, |_| format!(r#""{next}""#));
            Ok(format!(r#"{{"@context": [{references}]}}"#))
        };
        let parse = |document: &str| parse_jsonld(document, None, None, load);
        let by_iri = |iri: &str| format!(r#"{{"@context": "{iri}", "@id": "urn:s", "p": 1}}"#);

        assert_eq!(parse(&by_iri("http://c.org/tree/3/4")).unwrap().len(), 1);
        for iri in ["http://c.org/tree/6/32", "http://c.org/cycle/0/32"] {
            let error = parse(&by_iri(iri)).unwrap_err().message;
            assert!(error.contains("too often"), "{error}");
        }

        // The context of a term is applied at each use, also if it is not available.
        for iri in ["tree/0/1", "invalid/0/1"] {
            let contexts = many(5_000, |_| format!(r#""http://c.org/{iri}""#));
            let error = parse(&format!(
                r#"{{"@context": {{"t": {{"@id": "urn:t", "@context": [{contexts}]}}}},
                    "@id": "urn:s", "t": [{}]}}"#,
                many(5_000, |i| i.to_string())
            ));
            let error = error.unwrap_err().message;
            assert!(error.contains("too many or too large contexts"), "{error}");
        }

        // The parser applies an empty context for each one that is not available.
        let error = parse(&format!(
            r#"{{"@context": [{{{}}}, {}], "@id": "urn:s", "k0": 1}}"#,
            many(4_000, |i| format!(r#""k{i}": "urn:k""#)),
            many(50_000, |_| r#""http://c.org/invalid/0/1""#.to_owned())
        ));
        let error = error.unwrap_err().message;
        assert!(error.contains("too many or too large contexts"), "{error}");

        // The parser checks the context of a term even if nothing uses the term.
        let scoped = |count| {
            many(count, |i| {
                format!(r#""t{i}": {{"@id": "urn:t{i}", "@context": {{}}}}"#)
            })
        };
        let document = |terms: &str, values: usize| {
            let values = many(values, |i| i.to_string());
            format!(r#"{{"@context": {{{terms}}}, "@id": "urn:s", "t": [{values}]}}"#)
        };
        let within = format!(
            r#""t": {{"@id": "urn:t", "@context": {{{}}}}}"#,
            scoped(300)
        );
        let plain = many(20_000, |i| format!(r#""k{i}": "urn:k""#));
        let nested = (0..50).fold("{}".to_owned(), |context, i| {
            format!(r#"{{"n{i}": {{"@id": "urn:n", "@context": {context}}}}}"#)
        });
        let nested = format!(r#"{plain}, "n": {{"@id": "urn:n", "@context": {nested}}}"#);
        assert!(parse(&document(&scoped(300), 5)).is_ok());
        // Terms without a context share the active ones.
        let terms = format!(r#"{}, "t": "urn:t""#, scoped(300));
        assert_eq!(parse(&document(&terms, 50_000)).unwrap().len(), 50_000);
        assert_eq!(parse(&document(&within, 5)).unwrap().len(), 5);
        for document in [
            document(&scoped(15_000), 1),
            document(&within, 5_000),
            document(&nested, 1),
        ] {
            let error = parse(&document).unwrap_err().message;
            assert!(error.contains("too many or too large contexts"), "{error}");
        }

        // A file that is not a context is read once.
        read.set(0);
        let others = many(500, |i| format!(r#""http://c.org/invalid/{i}/0""#));
        let again = many(500, |_| r#""http://c.org/invalid/0/1""#.to_owned());
        let quads = parse(&format!(
            r#"{{"@id": "urn:s", "urn:p": {{"@type": "@json",
                "@value": {{"@context": [{others}, {again}]}}}}}}"#
        ));
        assert_eq!(quads.unwrap().len(), 1);
        assert_eq!(read.get(), 501);

        // References do not count as keys, as the literal has no contexts.
        let many = many(60_000, |_| r#""http://c.org/invalid/0/1""#.to_owned());
        let quads = parse(&format!(
            r#"{{"@id": "urn:s", "urn:p": {{"@type": "@json", "@value": {{"@context": [{many}]}}}}}}"#
        ));
        assert_eq!(quads.unwrap().len(), 1);
    }

    #[test]
    fn test_a_json_literal_has_no_contexts() {
        let texts = many(1_000, |i| format!("\"http://c.org/{i}\""));
        for value in [
            format!(r#"{{"@type": "@json", "@value": {{"@context": [{texts}]}}}}"#),
            format!(r#"{{"@context": [{texts}]}}"#),
        ] {
            let quads = parse(&format!(
                r#"[{{"@context": {{"json": {{"@id": "urn:json", "@type": "@json"}}}},
                      "@id": "urn:s", "json": {value}}},
                    {{"@context": "http://c.org/a", "@id": "urn:s", "p": 1}}]"#
            ))
            .unwrap();
            assert_eq!(quads.len(), 2);
            assert!(quads.iter().any(|quad| quad.contains("#JSON>")));
            assert!(quads.iter().any(|quad| quad.contains("<http://v.org/p>")));
        }
    }

    #[test]
    fn test_chains_of_terms_are_limited() {
        let error = parse(r#"{"@context": "http://c.org/chain", "urn:p": 1}"#).unwrap_err();
        assert!(error.contains("with full IRIs"), "{error}");
        // The chain has a term in each of many small contexts.
        let siblings = many(100_000, |i| {
            format!(r#"{{"@context": {{"t{i}": "t{}:x"}}}}"#, i + 1)
        });
        let error = parse(&format!("[{siblings}]")).unwrap_err();
        assert!(error.contains("with full IRIs"), "{error}");
    }

    #[test]
    fn test_invalid_documents_are_errors() {
        for document in ["", "{", "{} {}", r#"{"@context": 1}"#, r#"{"@id": 1}"#] {
            assert!(parse(document).is_err(), "{document}");
        }
        assert!(parse("[]").unwrap().is_empty());
    }

    #[test]
    fn test_the_depth_is_limited() {
        let nested =
            |depth: usize| format!("{}1{}", r#"{"urn:p":"#.repeat(depth), "}".repeat(depth));
        assert_eq!(parse(&nested(MAX_DEPTH)).unwrap().len(), MAX_DEPTH);
        assert!(parse(&nested(MAX_DEPTH + 1))
            .unwrap_err()
            .contains("nested"));
        assert!(parse(&"[".repeat(1_000_000))
            .unwrap_err()
            .contains("nested"));
        let terms = r#"{"t":{"@id":"urn:t","@context":"#;
        let scoped = format!("{}{{}}{}", terms.repeat(60), "}}".repeat(60));
        let document = format!(r#"{{"@context":{scoped},"@id":"urn:s","t":1}}"#);
        assert_eq!(parse(&document).unwrap().len(), 1);
    }

    #[test]
    fn test_large_contexts_are_limited() {
        let terms = |count: usize| many(count, |i| format!(r#""t{i}":"urn:t{i}""#));
        // A usual case, and one context for many objects
        let records = many(20_000, |i| {
            format!(r#"{{"@context":{{{}}},"@id":"urn:s{i}","t1":1}}"#, terms(5))
        });
        assert_eq!(parse(&format!("[{records}]")).unwrap().len(), 20_000);
        let objects = many(5_000, |i| format!(r#"{{"@id":"urn:s{i}","t1":1}}"#));
        let one = format!(
            r#"{{"@context":{{{}}},"@graph":[{objects}]}}"#,
            terms(5_000)
        );
        assert_eq!(parse(&one).unwrap().len(), 5_000);

        let start = format!(r#"{{"@context":{{{}}},"urn:p":"#, terms(3_000));
        let nested = format!("{}1{}", start.repeat(12), "}".repeat(12));
        let scoped = format!(
            r#"{{"@context":{{{},"t":{{"@id":"urn:t","@context":{{}}}}}},"t":[{}]}}"#,
            terms(3_000),
            many(9_000, |i| i.to_string())
        );
        for document in [nested, scoped] {
            assert!(parse(&document).unwrap_err().contains("too large contexts"));
        }
        let error = parse(&format!(
            r#"{{"@context":{{{}}}}}"#,
            terms(MAX_CONTEXT_KEYS + 1)
        ));
        assert!(error.unwrap_err().contains("has 50001 keys"));
        // Terms that use each other in turn are resolved recursively.
        let chain = many(1_000, |i| format!(r#""t{i}":"t{}:x""#, i + 1));
        let chain = format!(r#"{{"@context":{{{chain},"t1000":"urn:x"}},"@id":"urn:s","t0":1}}"#);
        assert!(parse(&chain).is_ok(), "{:?}", parse(&chain));
    }

    #[test]
    fn test_repeated_long_names_are_limited() {
        let long = "x".repeat(100_000);
        let values = |count: usize| many(count, |i| i.to_string());
        let names = |count: usize| many(count, |i| format!(r#""p:{i}":1"#));
        let flips = many(2_000, |_| {
            let text = &long[..20];
            format!(
                r#"{{"a":{{"@id":"b:{text}","@prefix":true}}}},{{"b":{{"@id":"a:{text}","@prefix":true}}}}"#
            )
        });
        for document in [
            &|n| format!(r#"{{"@id":"urn:{long}","urn:p":[{}]}}"#, values(n)),
            &|n| {
                format!(
                    r#"{{"@context":{{"i":"@id"}},"urn:p":[{}],"i":"urn:{long}"}}"#,
                    values(n)
                )
            },
            &|n| {
                format!(
                    r#"{{"@context":{{"id":"@id","i":"id"}},"urn:p":[{}],"i":"urn:{long}"}}"#,
                    values(n)
                )
            },
            &|n| {
                format!(
                    r#"{{"@id":"urn:s","urn:{long}":{{"@set":[{}]}}}}"#,
                    values(n)
                )
            },
            &|n| {
                format!(
                    r#"{{"@context":{{"p":"urn:{long}"}},"@id":"urn:s",{}}}"#,
                    names(n)
                )
            },
            &|n| {
                let vocab = format!(r#"{{"@vocab":"{}"}}"#, &long[..50]);
                let vocabs = many(n, |_| vocab.clone());
                format!(
                    r#"{{"@context":[{{"@vocab":"urn:x"}},{vocabs}],"a":[{}]}}"#,
                    values(n)
                )
            },
        ] as [&dyn Fn(usize) -> String; 6]
        {
            assert!(parse(&document(20)).is_ok());
            let error = parse(&document(5_000)).unwrap_err();
            assert!(error.contains("Use shorter IRIs"), "{error}");
        }
        let document = format!(
            r#"{{"@context":[{{"b":"urn:x:","a":"urn:y:"}},{flips}],"@id":"urn:s","a":[{}]}}"#,
            values(2_000)
        );
        assert!(parse(&document).unwrap_err().contains("Use shorter IRIs"));
        // A long text is not repeated.
        let text = format!(
            r#"{{"@id":"urn:s","urn:q":"{long}","urn:p":[{}]}}"#,
            values(5_000)
        );
        assert_eq!(parse(&text).unwrap().len(), 5_001);
    }
}
